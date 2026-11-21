//! The tree view of a root's nodes: the ordered read and its markdown rendering (`View::Brief`
//! held to `BRIEF_MAX_CHARS`, `View::Full` whole).

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use sqlx::SqlitePool;

use super::{BRIEF_MAX_CHARS, Node, NodeError, NodeRow, TRUNCATION_MARKER};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Brief,
    Full,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TreeNode {
    pub id: String,
    pub parent_id: Option<String>,
    pub depth: i64,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub summary: Option<String>,
    pub owned_paths: Vec<String>,
    pub pointers: Vec<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tree {
    pub root_id: String,
    pub goal: String,
    pub status: String,
    /// The root's own decisions.
    pub decisions: Vec<String>,
    pub nodes: Vec<TreeNode>,
    /// The markdown rendering; bounded by `BRIEF_MAX_CHARS` for `View::Brief`.
    pub text: String,
}

/// Every node of the tree under `root_id`, depth first, siblings oldest first.
async fn ordered_nodes(pool: &SqlitePool, root_id: &str) -> Result<Vec<Node>, NodeError> {
    let rows: Vec<NodeRow> = sqlx::query_as(select_nodes!(
        "WHERE root_id = ? ORDER BY created_at, rowid"
    ))
    .bind(root_id)
    .fetch_all(pool)
    .await?;
    let all: Vec<Node> = rows.into_iter().map(Node::from).collect();
    let mut children: HashMap<Option<String>, Vec<usize>> = HashMap::new();
    for (index, node) in all.iter().enumerate() {
        children
            .entry(node.parent_id.clone())
            .or_default()
            .push(index);
    }
    let mut ordered = Vec::with_capacity(all.len());
    let mut stack: Vec<usize> = children
        .get(&None::<String>)
        .map(|roots| roots.iter().rev().copied().collect())
        .unwrap_or_default();
    while let Some(index) = stack.pop() {
        ordered.push(all[index].clone());
        if let Some(kids) = children.get(&Some(all[index].id.clone())) {
            stack.extend(kids.iter().rev().copied());
        }
    }
    Ok(ordered)
}

/// The tree under `root_id`, with its markdown rendering.
pub async fn tree(pool: &SqlitePool, root_id: &str, view: View) -> Result<Tree, NodeError> {
    let nodes = ordered_nodes(pool, root_id).await?;
    let root = nodes
        .iter()
        .find(|node| node.id == root_id && node.parent_id.is_none())
        .ok_or(NodeError::NotFound)?;
    let text = render(&nodes, view);
    Ok(Tree {
        root_id: root.id.clone(),
        goal: root.goal.clone(),
        status: root.status.clone(),
        decisions: root.decisions.clone(),
        nodes: nodes
            .iter()
            .map(|node| TreeNode {
                id: node.id.clone(),
                parent_id: node.parent_id.clone(),
                depth: node.depth,
                kind: node.kind.clone(),
                title: node.title.clone(),
                status: node.status.clone(),
                summary: node.summary.clone(),
                owned_paths: node.owned_paths.clone(),
                pointers: node.pointers.clone(),
                updated_at: node.updated_at.clone(),
            })
            .collect(),
        text,
    })
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

/// **Pure.** Markdown for a tree given depth first with the root at index 0.
///
/// `View::Full` is rendered whole. `View::Brief` is held to `BRIEF_MAX_CHARS` by shedding, in
/// order: the summaries of `done` nodes (oldest closed first), then the `done` nodes' lines
/// (oldest closed first), and as a last resort a hard cut that ends in a truncation marker.
pub fn render(nodes: &[Node], view: View) -> String {
    let none = HashSet::new();
    let full = render_with(nodes, &none, &none);
    if view == View::Full || full.chars().count() <= BRIEF_MAX_CHARS {
        return full;
    }
    let mut done: Vec<&Node> = nodes.iter().filter(|node| node.status == "done").collect();
    done.sort_by(|a, b| a.closed_at.cmp(&b.closed_at));

    let mut no_summary: HashSet<String> = HashSet::new();
    for node in &done {
        no_summary.insert(node.id.clone());
        let text = render_with(nodes, &no_summary, &none);
        if text.chars().count() <= BRIEF_MAX_CHARS {
            return text;
        }
    }
    let mut hidden: HashSet<String> = HashSet::new();
    for node in &done {
        hidden.insert(node.id.clone());
        let text = render_with(nodes, &no_summary, &hidden);
        if text.chars().count() <= BRIEF_MAX_CHARS {
            return text;
        }
    }
    let text = render_with(nodes, &no_summary, &hidden);
    let keep = BRIEF_MAX_CHARS - TRUNCATION_MARKER.chars().count();
    let mut cut: String = text.chars().take(keep).collect();
    cut.push_str(TRUNCATION_MARKER);
    cut
}

fn render_with(nodes: &[Node], no_summary: &HashSet<String>, hidden: &HashSet<String>) -> String {
    let Some(root) = nodes.first() else {
        return String::new();
    };
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", root.title));
    out.push_str(&format!("Goal: {}\n", root.goal));
    out.push_str(&format!("Status: {}\n\n", root.status));

    out.push_str("## Decisions\n\n");
    let mut any = false;
    for node in nodes {
        for decision in &node.decisions {
            any = true;
            if node.parent_id.is_none() {
                out.push_str(&format!("- {decision}\n"));
            } else {
                out.push_str(&format!("- {}: {decision}\n", node.title));
            }
        }
    }
    if !any {
        out.push_str("(none)\n");
    }

    out.push_str("\n## Nodes\n\n");
    for node in nodes.iter().filter(|node| !hidden.contains(&node.id)) {
        let indent = "  ".repeat(usize::try_from(node.depth).unwrap_or(0));
        out.push_str(&format!(
            "{indent}- [{}] {} ({}, {})\n",
            node.status, node.title, node.kind, node.id
        ));
        if !no_summary.contains(&node.id)
            && let Some(summary) = node.summary.as_deref().filter(|s| !s.is_empty())
        {
            for line in summary.lines() {
                out.push_str(&format!("{indent}  {line}\n"));
            }
        }
    }

    out.push_str("\n## Next\n\n");
    let mut open = false;
    for node in nodes {
        if matches!(
            node.status.as_str(),
            "planned" | "running" | "blocked" | "handoff"
        ) {
            open = true;
            out.push_str(&format!(
                "- [{}] {} ({})\n",
                node.status, node.title, node.id
            ));
        }
    }
    if !open {
        out.push_str("(nothing open)\n");
    }
    out
}
