//! How a feed row reads in the channel: one short line, the category's emoji first. Pure: the
//! producers' summaries in, the message out. The full text stays in the app.

use super::category::{Category, category_of};

/// Longest message, in characters, emoji and project prefix included.
const MAX_CHARS: usize = 140;
/// Longest node name inside a message.
const NAME_MAX_CHARS: usize = 60;
/// What a tree's question keeps even when its prefix has used up the line.
const QUESTION_MIN_CHARS: usize = 40;
/// Splits a `tree_needs_owner` summary into its fixed start and the question.
const WAITING: &str = " is waiting for you: ";

/// The message of one feed row. `project` is the `[name] ` prefix (or empty), placed after the
/// emoji; `node` is the title of the node the row is about, when it is about one.
pub(super) fn line(kind: &str, summary: &str, node: Option<&str>, project: &str) -> String {
    let head = format!("{} {project}", emoji(kind));
    let body = body(kind, summary, node);
    // The cut falls on the question, never on the words that say which tree is asking.
    if kind == "tree_needs_owner"
        && let Some((tree, question)) = body.split_once(WAITING)
    {
        let lead = format!("{head}{tree}{WAITING}");
        let room = MAX_CHARS
            .saturating_sub(lead.chars().count())
            .max(QUESTION_MIN_CHARS);
        return format!("{lead}{}", truncate(question, room));
    }
    truncate(&format!("{head}{body}"), MAX_CHARS)
}

fn emoji(kind: &str) -> &'static str {
    let finished = ["_done", "_completed", "_finished"]
        .iter()
        .any(|suffix| kind.ends_with(suffix));
    match category_of(kind) {
        Category::Geral => "\u{2753}",
        Category::Trabalho if finished => "\u{2705}",
        Category::Trabalho => "\u{25B6}\u{FE0F}",
        Category::Verificacao => "\u{1F50E}",
        Category::Limpeza => "\u{1F9F9}",
        Category::Falhas => "\u{26A0}\u{FE0F}",
        Category::Outros => "\u{2139}\u{FE0F}",
    }
}

/// The words of the message, on one line and not yet cut. A summary in a shape this does not
/// recognise is still said, as it came.
fn body(kind: &str, summary: &str, node: Option<&str>) -> String {
    let flat = flatten(summary);
    match kind {
        "node_done" => node_line(node, "done"),
        "node_failed" => node_line(node, "failed"),
        "node_handoff" => node_line(node, "handed off"),
        "tree_needs_owner" | "worktree_branch_kept" | "postgate_held" => capitalize(&flat),
        "work_tree_pending" => pending(&flat),
        "work_tree_stalled" => stalled(&flat),
        "branch_gc" => branch_gc(&flat),
        "worktree_removed" => worktree_removed(&flat),
        "run_stopped_probing" => match flat.split_once(" was stopped ") {
            Some((_, rest)) => format!("A run was stopped {rest}"),
            None => capitalize(&flat),
        },
        "session_wake_failed" => match flat.split_once(": could not wake the session") {
            Some((tree, _)) => format!("Could not wake the session for tree \u{ab}{tree}\u{bb}"),
            None => "Could not wake the session that launched a tree".to_owned(),
        },
        _ => fallback(kind, summary),
    }
}

/// The kind in words, then the first line of the summary.
fn fallback(kind: &str, summary: &str) -> String {
    let title = capitalize(&flatten(&kind.replace('_', " ")));
    match summary.lines().map(flatten).find(|line| !line.is_empty()) {
        Some(first) => format!("{title}: {first}"),
        None => title,
    }
}

fn node_line(node: Option<&str>, what: &str) -> String {
    let name = node
        .and_then(|title| title.lines().map(flatten).find(|line| !line.is_empty()))
        .map(|name| truncate(&name, NAME_MAX_CHARS));
    match name {
        Some(name) => format!("Node \u{ab}{name}\u{bb} {what}"),
        None => format!("Node {what}"),
    }
}

/// `<tree>: branch <name> <what happened>`.
fn pending(flat: &str) -> String {
    let Some((_, rest)) = flat.split_once(": branch ") else {
        return capitalize(flat);
    };
    if let Some(name) = rest.strip_suffix(" started automatically, its base is merged") {
        format!("Branch {name} started (base merged)")
    } else if let Some(name) = rest.strip_suffix(" admitted automatically, a slot freed") {
        format!("Branch {name} started (a slot freed)")
    } else {
        format!("Branch {rest}")
    }
}

/// `<tree>: the tree has not moved for N minutes: <why>`.
fn stalled(flat: &str) -> String {
    flat.split_once(": the tree has not moved for ")
        .and_then(|(tree, rest)| {
            let (minutes, _) = rest.split_once(" minutes")?;
            Some(format!(
                "Tree \u{ab}{tree}\u{bb} has not moved for {minutes} minutes"
            ))
        })
        .unwrap_or_else(|| capitalize(flat))
}

/// `removed N branches: a, b, c` keeps the count and drops the names.
fn branch_gc(flat: &str) -> String {
    let counted = flat.strip_prefix("dry-run: ").unwrap_or(flat);
    let Some((what, _names)) = counted.split_once(": ") else {
        return capitalize(flat);
    };
    let words: Vec<&str> = what.split(' ').collect();
    match words.as_slice() {
        ["removed", count, noun] => format!("Removed {count} merged {noun}"),
        ["would", "remove", count, noun] => format!("Dry run: would remove {count} merged {noun}"),
        _ => capitalize(flat),
    }
}

/// A row written with the folder's absolute path names it by its last component.
fn worktree_removed(flat: &str) -> String {
    match flat.strip_prefix("removed worktree ") {
        Some(path) if path.contains(['/', '\\']) => {
            let name = path
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(path);
            format!("Removed the worktree \u{ab}{name}\u{bb}")
        }
        _ => capitalize(flat),
    }
}

/// Newlines and runs of spaces become one space.
fn flatten(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// At most `max` characters, the last one an ellipsis when something was cut.
fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}\u{2026}", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "[nucleos] ";

    #[test]
    fn tree_needs_owner_names_the_tree_and_asks() {
        assert_eq!(
            line(
                "tree_needs_owner",
                "tree \u{ab}topics\u{bb} is waiting for you: merge it?",
                None,
                ""
            ),
            "\u{2753} Tree \u{ab}topics\u{bb} is waiting for you: merge it?"
        );
    }

    #[test]
    fn work_tree_pending_says_which_branch_started() {
        let say = |summary| line("work_tree_pending", summary, None, P);
        assert_eq!(
            say("Topics: branch X started automatically, its base is merged"),
            "\u{25B6}\u{FE0F} [nucleos] Branch X started (base merged)"
        );
        assert_eq!(
            say("Topics: branch X admitted automatically, a slot freed"),
            "\u{25B6}\u{FE0F} [nucleos] Branch X started (a slot freed)"
        );
        assert_eq!(
            say("Topics: branch X could not start, no disk"),
            "\u{25B6}\u{FE0F} [nucleos] Branch X could not start, no disk"
        );
    }

    #[test]
    fn work_tree_stalled_says_for_how_long() {
        assert_eq!(
            line(
                "work_tree_stalled",
                "Topics: the tree has not moved for 31 minutes: nothing runs and nobody is asked",
                None,
                P
            ),
            "\u{26A0}\u{FE0F} [nucleos] Tree \u{ab}Topics\u{bb} has not moved for 31 minutes"
        );
    }

    #[test]
    fn node_lines_name_the_node() {
        assert_eq!(
            line("node_done", "Node done.", Some("fix-test-map"), P),
            "\u{2705} [nucleos] Node \u{ab}fix-test-map\u{bb} done"
        );
        assert_eq!(
            line("node_failed", "Node failed.", Some("fix-test-map"), P),
            "\u{26A0}\u{FE0F} [nucleos] Node \u{ab}fix-test-map\u{bb} failed"
        );
        assert_eq!(
            line("node_done", "Node done.", None, ""),
            "\u{2705} Node done"
        );
    }

    #[test]
    fn branch_gc_keeps_the_count_and_drops_the_names() {
        assert_eq!(
            line("branch_gc", "removed 3 branches: a, b, c", None, P),
            "\u{1F9F9} [nucleos] Removed 3 merged branches"
        );
        assert_eq!(
            line("branch_gc", "dry-run: would remove 1 branch: a", None, ""),
            "\u{1F9F9} Dry run: would remove 1 merged branch"
        );
    }

    #[test]
    fn worktree_removed_never_shows_an_absolute_path() {
        assert_eq!(
            line("worktree_removed", "removed the worktree x", None, ""),
            "\u{1F9F9} Removed the worktree x"
        );
        assert_eq!(
            line("worktree_removed", r"removed worktree C:\work\x", None, ""),
            "\u{1F9F9} Removed the worktree \u{ab}x\u{bb}"
        );
    }

    #[test]
    fn worktree_branch_kept_names_the_branch() {
        assert_eq!(
            line(
                "worktree_branch_kept",
                "kept the unmerged branch x",
                None,
                ""
            ),
            "\u{1F9F9} Kept the unmerged branch x"
        );
    }

    #[test]
    fn postgate_held_says_why() {
        assert_eq!(
            line(
                "postgate_held",
                "post-merge gate on main held for its minimum interval",
                None,
                ""
            ),
            "\u{1F50E} Post-merge gate on main held for its minimum interval"
        );
    }

    #[test]
    fn run_stopped_probing_drops_the_run_id() {
        assert_eq!(
            line(
                "run_stopped_probing",
                "run 4812 was stopped after 5 denied actions (last: Bash)",
                None,
                ""
            ),
            "\u{2139}\u{FE0F} A run was stopped after 5 denied actions (last: Bash)"
        );
    }

    #[test]
    fn session_wake_failed_names_the_tree_and_never_an_id() {
        assert_eq!(
            line(
                "session_wake_failed",
                "X: could not wake the session that launched the tree",
                None,
                ""
            ),
            "\u{26A0}\u{FE0F} Could not wake the session for tree \u{ab}X\u{bb}"
        );
        assert_eq!(
            line(
                "session_wake_failed",
                "could not wake session 1b2c-3d about tree 9f8e: gone",
                None,
                ""
            ),
            "\u{26A0}\u{FE0F} Could not wake the session that launched a tree"
        );
    }

    #[test]
    fn an_unknown_kind_is_put_in_words_with_the_first_line() {
        assert_eq!(
            line("never_heard_of_it", "\nfirst line\nsecond", None, P),
            "\u{2139}\u{FE0F} [nucleos] Never heard of it: first line"
        );
        assert_eq!(
            line("never_heard_of_it", "", None, ""),
            "\u{2139}\u{FE0F} Never heard of it"
        );
    }

    #[test]
    fn newlines_collapse_into_one_line() {
        assert_eq!(
            line("worktree_branch_kept", "kept\n\n  the\r\nbranch", None, ""),
            "\u{1F9F9} Kept the branch"
        );
    }

    #[test]
    fn a_long_message_is_cut_to_the_ceiling() {
        let text = line("postgate_held", &"word ".repeat(400), None, P);
        assert!(text.chars().count() <= MAX_CHARS, "{text}");
        assert!(text.ends_with('\u{2026}'), "{text}");
        assert!(text.starts_with("\u{1F50E} [nucleos] Word"), "{text}");
    }

    #[test]
    fn a_long_question_is_cut_and_its_lead_kept() {
        let lead = "tree \u{ab}topics\u{bb} is waiting for you: ";
        let text = line(
            "tree_needs_owner",
            &format!("{lead}should I {}", "wait ".repeat(80)),
            None,
            P,
        );
        assert!(
            text.starts_with(
                "\u{2753} [nucleos] Tree \u{ab}topics\u{bb} is waiting for you: should I"
            ),
            "{text}"
        );
        assert!(text.chars().count() <= MAX_CHARS, "{text}");
        assert!(text.ends_with('\u{2026}'), "{text}");

        // A name that fills the line still leaves some of the question.
        let long = format!("tree {} is waiting for you: merge it?", "n".repeat(140));
        assert!(line("tree_needs_owner", &long, None, "").ends_with("for you: merge it?"));
    }
}
