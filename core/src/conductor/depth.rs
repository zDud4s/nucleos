//! Structural guards on opening a child node, in place of a fixed depth cap.
//!
//! Depth follows the task's complexity, so what stops a runaway tree is its shape:
//! a child must divide its parent's scope, must not restate an ancestor's goal, and
//! must fit under the tree's node ceiling. [`check_child`] is pure: the caller reads
//! the chain and the total, and acts on the refusal.
//!
//! Two checks stay in `work_nodes` and are not repeated here: containment of the
//! child's paths in the parent's (`check_containment`) and the optional configured
//! `max_depth`.

use std::collections::BTreeSet;

/// What the guards need to know about one ancestor of the node being opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AncestorView {
    pub owned_paths: Vec<String>,
    pub goal: String,
    pub open_children: i64,
}

/// The node being opened, as requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildArgs {
    pub owned_paths: Vec<String>,
    pub goal: String,
}

/// Per-tree limits. Deliberately has no depth field: see the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeLimits {
    /// The most OPEN (planned or running) nodes a tree may hold; closed nodes do not count.
    pub max_nodes: i64,
    /// The most nodes running at once in a tree (R11-BUDGET live admission).
    pub max_live: i64,
}

/// The default [`TreeLimits::max_nodes`].
pub const DEFAULT_MAX_NODES: i64 = 300;
/// The default [`TreeLimits::max_live`].
pub const DEFAULT_MAX_LIVE: i64 = 24;

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_MAX_NODES,
            max_live: DEFAULT_MAX_LIVE,
        }
    }
}

impl TreeLimits {
    /// Best-effort read of `<root>/.nucleos/workflow/speed.yaml`: `max_nodes` and `max_live`, at the
    /// top level or under `nodes:`. A missing file, a parse error, a wrong type or a value below 1
    /// leaves the default. With `max_live_mode: auto` the configured `max_live` is the floor of the
    /// auto value the daemon keeps (`capacity_auto::speed`); `max_nodes` has no mode.
    pub fn load(worktree_root: Option<&std::path::Path>) -> Self {
        let Some(root) = worktree_root else {
            return Self::default();
        };
        match std::fs::read_to_string(root.join(".nucleos/workflow/speed.yaml")) {
            Ok(text) => {
                let mut limits = Self::from_yaml(&text);
                limits.max_live = crate::execution::capacity_auto::speed::max_live_in_mode(
                    &text,
                    &root.to_string_lossy(),
                    limits.max_live,
                );
                limits
            }
            Err(_) => Self::default(),
        }
    }

    /// [`TreeLimits::load`] on the file's text.
    pub fn from_yaml(text: &str) -> Self {
        let mut limits = Self::default();
        let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
            return limits;
        };
        let pick = |key: &str| -> Option<i64> {
            doc.get("nodes")
                .and_then(|nodes| nodes.get(key))
                .or_else(|| doc.get(key))
                .and_then(serde_yaml::Value::as_i64)
                .filter(|value| *value >= 1)
        };
        if let Some(value) = pick("max_nodes") {
            limits.max_nodes = value;
        }
        if let Some(value) = pick("max_live") {
            limits.max_live = value;
        }
        limits
    }
}

/// The tree already runs as many nodes as it may: the child waits. Not a structural fault,
/// so the caller answers "retry later" rather than a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooManyLive;

/// Live admission: `live` is the count of running nodes of the tree.
pub fn check_live(live: i64, limits: &TreeLimits) -> Result<(), TooManyLive> {
    if live >= limits.max_live {
        return Err(TooManyLive);
    }
    Ok(())
}

/// Why a child was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepthRefusal {
    /// The parent already has a child, and this one owns the parent's whole scope.
    SameScopeAsParent,
    /// It would be the parent's only child, on the parent's whole scope: a handoff,
    /// not a split.
    SingleChildChain,
    /// Its goal normalizes to the same text as an ancestor's.
    RepeatedGoal,
    /// The tree is already at its node ceiling.
    TreeNodeCeiling,
}

/// Normalizes a goal for comparison: lowercase, whitespace runs collapsed to one
/// space, trimmed.
pub fn goal_fingerprint(goal: &str) -> String {
    goal.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Decides whether a child may open. `chain` is root first, so the direct parent is
/// its last element; an empty chain means a root. The first refusal wins: ceiling,
/// then scope, then goal.
pub fn check_child(
    chain: &[AncestorView],
    args: &ChildArgs,
    tree_total: i64,
    limits: &TreeLimits,
) -> Result<(), DepthRefusal> {
    if tree_total >= limits.max_nodes {
        return Err(DepthRefusal::TreeNodeCeiling);
    }

    // A child with no paths owns nothing, so it cannot fail to divide its parent.
    let same_scope_parent = chain.last().filter(|parent| {
        !args.owned_paths.is_empty() && path_set(&args.owned_paths) == path_set(&parent.owned_paths)
    });
    if let Some(parent) = same_scope_parent {
        return Err(if parent.open_children >= 1 {
            DepthRefusal::SameScopeAsParent
        } else {
            DepthRefusal::SingleChildChain
        });
    }

    let fingerprint = goal_fingerprint(&args.goal);
    if chain
        .iter()
        .any(|ancestor| goal_fingerprint(&ancestor.goal) == fingerprint)
    {
        return Err(DepthRefusal::RepeatedGoal);
    }

    Ok(())
}

/// A path list as a set: order and duplicates do not change a scope.
fn path_set(paths: &[String]) -> BTreeSet<&str> {
    paths.iter().map(String::as_str).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn ancestor(owned: &[&str], goal: &str, open_children: i64) -> AncestorView {
        AncestorView {
            owned_paths: paths(owned),
            goal: goal.to_string(),
            open_children,
        }
    }

    fn child(owned: &[&str], goal: &str) -> ChildArgs {
        ChildArgs {
            owned_paths: paths(owned),
            goal: goal.to_string(),
        }
    }

    /// `size` distinct paths; a smaller size is a strict subset of a larger one.
    fn scope_of(size: usize) -> Vec<String> {
        (0..size).map(|index| format!("src/f{index}.rs")).collect()
    }

    /// Root first, every level a strict subset of the one above and with its own
    /// goal. The last level still owns two paths, so a smaller child fits under it.
    fn shrinking_chain(levels: usize) -> Vec<AncestorView> {
        (0..levels)
            .map(|level| AncestorView {
                owned_paths: scope_of(levels + 1 - level),
                goal: format!("goal of level {level}"),
                open_children: 0,
            })
            .collect()
    }

    #[test]
    fn child_with_same_owned_paths_as_parent_is_refused() {
        // G1: the parent already has a child, and this one divides nothing.
        for open_children in [1, 2] {
            let chain = [ancestor(
                &["src/a.rs", "src/b.rs"],
                "split the module",
                open_children,
            )];
            let args = child(&["src/a.rs", "src/b.rs"], "write the parser");

            assert_eq!(
                check_child(&chain, &args, 2, &TreeLimits::default()),
                Err(DepthRefusal::SameScopeAsParent),
                "open_children = {open_children}"
            );
        }
    }

    #[test]
    fn single_child_with_same_scope_is_refused_as_chain() {
        // G2: it would be the parent's only child, on the parent's whole scope:
        // that is a handoff, not a split.
        let chain = [ancestor(&["src/a.rs", "src/b.rs"], "split the module", 0)];
        let args = child(&["src/a.rs", "src/b.rs"], "write the parser");

        assert_eq!(
            check_child(&chain, &args, 1, &TreeLimits::default()),
            Err(DepthRefusal::SingleChildChain)
        );
    }

    #[test]
    fn goal_fingerprint_equal_to_an_ancestor_is_refused() {
        // The match is on the root, not the direct parent, and the scope still
        // shrinks: only the goal can refuse this child.
        let chain = [
            ancestor(
                &["src/a.rs", "src/b.rs", "src/c.rs"],
                "Split the billing module",
                1,
            ),
            ancestor(&["src/a.rs", "src/b.rs"], "Extract the invoice parser", 1),
        ];
        let args = child(&["src/a.rs"], "  split the   BILLING module\n");

        assert_eq!(
            check_child(&chain, &args, 3, &TreeLimits::default()),
            Err(DepthRefusal::RepeatedGoal)
        );
    }

    #[test]
    fn goal_fingerprint_ignores_case_and_whitespace() {
        let expected = goal_fingerprint("fix the bug");

        assert_eq!(goal_fingerprint("FIX The bUg"), expected, "case");
        assert_eq!(goal_fingerprint("  fix the bug \n"), expected, "trim");
        assert_eq!(goal_fingerprint("fix   the\t\r\n bug"), expected, "runs");
        assert_ne!(goal_fingerprint("fix the build"), expected, "other goal");
    }

    #[test]
    fn total_node_ceiling_refuses_at_300() {
        let limits = TreeLimits::default();
        assert_eq!(limits.max_nodes, 300);

        // Scope and goal are both acceptable: only the total can refuse.
        let chain = [ancestor(&["src/a.rs", "src/b.rs"], "split the module", 1)];
        let args = child(&["src/a.rs"], "write the parser");

        assert_eq!(check_child(&chain, &args, 299, &limits), Ok(()));
        assert_eq!(
            check_child(&chain, &args, 300, &limits),
            Err(DepthRefusal::TreeNodeCeiling)
        );
        assert_eq!(
            check_child(&chain, &args, 301, &limits),
            Err(DepthRefusal::TreeNodeCeiling)
        );
        // The ceiling also holds for a root, which has no chain to check.
        assert_eq!(
            check_child(&[], &args, 300, &limits),
            Err(DepthRefusal::TreeNodeCeiling)
        );
        // The limit is the configured one, not a constant.
        assert_eq!(
            check_child(
                &chain,
                &args,
                5,
                &TreeLimits {
                    max_nodes: 5,
                    ..TreeLimits::default()
                }
            ),
            Err(DepthRefusal::TreeNodeCeiling)
        );
    }

    #[test]
    fn live_admission_refuses_at_the_live_limit() {
        let limits = TreeLimits {
            max_live: 3,
            ..TreeLimits::default()
        };
        assert_eq!(check_live(0, &limits), Ok(()));
        assert_eq!(check_live(2, &limits), Ok(()));
        assert_eq!(check_live(3, &limits), Err(TooManyLive));
        assert_eq!(check_live(10, &limits), Err(TooManyLive));
        assert_eq!(DEFAULT_MAX_LIVE, TreeLimits::default().max_live);
    }

    #[test]
    fn tree_limits_follow_the_configured_speed_yaml() {
        let limits = TreeLimits::from_yaml("nodes:\n  max_nodes: 7\n  max_live: 2\n");
        assert_eq!(limits.max_nodes, 7);
        assert_eq!(limits.max_live, 2);
        let chain = [ancestor(&["src/a.rs", "src/b.rs"], "split the module", 1)];
        let args = child(&["src/a.rs"], "write the parser");
        assert_eq!(check_child(&chain, &args, 6, &limits), Ok(()));
        assert_eq!(
            check_child(&chain, &args, 7, &limits),
            Err(DepthRefusal::TreeNodeCeiling)
        );
        // Top-level keys work; unconfigured, zero, wrong type or bad YAML keep the defaults.
        let top = TreeLimits::from_yaml("max_live: 5\n");
        assert_eq!(top.max_live, 5);
        assert_eq!(top.max_nodes, DEFAULT_MAX_NODES);
        for text in [
            "",
            "nodes:\n  max_nodes: 0\n",
            "max_live: many\n",
            "nodes: [oops",
        ] {
            assert_eq!(
                TreeLimits::from_yaml(text),
                TreeLimits::default(),
                "{text:?}"
            );
        }
        assert_eq!(TreeLimits::load(None), TreeLimits::default());
    }

    #[test]
    fn no_depth_cap_by_default() {
        // Exhaustive destructuring: a depth field added to the limits breaks this
        // test, since the configured `max_depth` stays in `work_nodes`.
        let TreeLimits {
            max_nodes,
            max_live,
        } = TreeLimits::default();
        let limits = TreeLimits {
            max_nodes,
            max_live,
        };

        let chain = shrinking_chain(50);
        assert_eq!(chain.len(), 50);
        let args = ChildArgs {
            owned_paths: scope_of(1),
            goal: "goal of the new child".to_string(),
        };

        assert_eq!(check_child(&chain, &args, 51, &limits), Ok(()));
    }

    #[test]
    fn nested_split_ten_levels_with_shrinking_scope_is_allowed() {
        // Opens the tree from the root down: each level is checked as a child of
        // the levels above it.
        let levels = shrinking_chain(10);

        for (depth, level) in levels.iter().enumerate() {
            let args = ChildArgs {
                owned_paths: level.owned_paths.clone(),
                goal: level.goal.clone(),
            };

            assert_eq!(
                check_child(
                    &levels[..depth],
                    &args,
                    depth as i64,
                    &TreeLimits::default()
                ),
                Ok(()),
                "depth = {depth}"
            );
        }
    }

    #[test]
    fn same_scope_ignores_order_and_duplicates() {
        let limits = TreeLimits::default();
        let chain = [ancestor(&["src/a.rs", "src/b.rs"], "split the module", 1)];

        assert_eq!(
            check_child(
                &chain,
                &child(&["src/b.rs", "src/a.rs"], "write the parser"),
                2,
                &limits
            ),
            Err(DepthRefusal::SameScopeAsParent),
            "order"
        );
        assert_eq!(
            check_child(
                &chain,
                &child(&["src/b.rs", "src/a.rs", "src/b.rs"], "write the parser"),
                2,
                &limits
            ),
            Err(DepthRefusal::SameScopeAsParent),
            "duplicates in the child"
        );

        let duplicated_parent = [ancestor(
            &["src/a.rs", "src/a.rs", "src/b.rs"],
            "split the module",
            0,
        )];
        assert_eq!(
            check_child(
                &duplicated_parent,
                &child(&["src/b.rs", "src/a.rs"], "write the parser"),
                1,
                &limits
            ),
            Err(DepthRefusal::SingleChildChain),
            "duplicates in the parent"
        );

        // As long as the parent's list, but a smaller set: it does shrink.
        assert_eq!(
            check_child(
                &chain,
                &child(&["src/a.rs", "src/a.rs"], "write the parser"),
                2,
                &limits
            ),
            Ok(()),
            "same length, smaller set"
        );
    }

    #[test]
    fn child_without_paths_is_not_refused_on_scope() {
        // A read-only child divides nothing but owns nothing either, even when
        // its parent's set is just as empty.
        let limits = TreeLimits::default();
        let args = child(&[], "review the parser");

        for open_children in [0, 1] {
            let empty_parent = [ancestor(&[], "split the module", open_children)];
            assert_eq!(
                check_child(&empty_parent, &args, 2, &limits),
                Ok(()),
                "empty parent, open_children = {open_children}"
            );

            let parent = [ancestor(&["src/a.rs"], "split the module", open_children)];
            assert_eq!(
                check_child(&parent, &args, 2, &limits),
                Ok(()),
                "parent with paths, open_children = {open_children}"
            );
        }
    }

    #[test]
    fn empty_chain_is_allowed_below_the_ceiling() {
        let limits = TreeLimits::default();

        assert_eq!(
            check_child(&[], &child(&["src/a.rs"], "split the module"), 0, &limits),
            Ok(())
        );
        assert_eq!(
            check_child(&[], &child(&[], "survey the module"), 0, &limits),
            Ok(())
        );
        assert_eq!(
            check_child(&[], &child(&["src/a.rs"], "split the module"), 299, &limits),
            Ok(())
        );
    }

    #[test]
    fn smaller_scope_with_new_goal_is_allowed() {
        let args = child(&["src/a.rs"], "write the parser");

        for open_children in [0, 1] {
            let chain = [ancestor(
                &["src/a.rs", "src/b.rs"],
                "split the module",
                open_children,
            )];

            assert_eq!(
                check_child(&chain, &args, 2, &TreeLimits::default()),
                Ok(()),
                "open_children = {open_children}"
            );
        }
    }
}
