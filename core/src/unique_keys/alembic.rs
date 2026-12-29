//! Minimal Alembic reader: the `revision` and `down_revision` assignments of one migration file.

/// What one file declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub id: String,
    /// Parents; empty for the root (`None`), two or more for a merge revision.
    pub down: Vec<String>,
}

/// PURE: reads `revision = "x"` / `down_revision = ("a", "b")` (type annotations allowed). A file
/// with no `revision` line is not a revision.
pub fn parse(text: &str) -> Option<Revision> {
    let mut id = None;
    let mut down = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rhs) = assignment(line, "down_revision") {
            down = quoted(rhs);
        } else if let Some(rhs) = assignment(line, "revision") {
            id = quoted(rhs).into_iter().next();
        }
    }
    Some(Revision { id: id?, down })
}

/// The right-hand side of `name [: type] = rhs`.
pub(super) fn assignment<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(name)?.trim_start();
    let rest = match rest.strip_prefix(':') {
        Some(typed) => typed.split_once('=')?.1,
        None => rest.strip_prefix('=')?,
    };
    (!rest.starts_with('=')).then_some(rest)
}

/// Every single- or double-quoted string of `rhs`, up to a trailing comment.
fn quoted(rhs: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = rhs.chars();
    while let Some(c) = chars.next() {
        match c {
            '#' => break,
            '\'' | '"' => out.push(chars.by_ref().take_while(|&d| d != c).collect()),
            _ => {}
        }
    }
    out
}

/// PURE: the heads of a revision set: ids no other revision lists as a parent, sorted.
pub fn heads(revisions: &[Revision]) -> Vec<String> {
    let mut heads: Vec<String> = revisions
        .iter()
        .filter(|r| !revisions.iter().any(|o| o.down.contains(&r.id)))
        .map(|r| r.id.clone())
        .collect();
    heads.sort();
    heads.dedup();
    heads
}
