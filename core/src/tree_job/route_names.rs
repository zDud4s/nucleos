//! The HTTP routes a branch's goal and prompt name, written one way (`/runs/{}/diff`), and whether
//! the daemon on a revision already serves one.
//!
//! Both readings lean the same way: what is not clearly a route is not one, and a route that may be
//! served is served. Either mistake then only leaves a start unordered.

use std::collections::BTreeSet;

/// Every route in `text`, parameters written `{}`. A route has at least two segments, the first a
/// literal, so a slash command (`/goal`) or a lone word is not one.
pub(super) fn named(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut found = BTreeSet::new();
    let mut at = 0;
    while at < chars.len() {
        let opens = chars[at] == '/'
            && (at == 0 || chars[at - 1].is_whitespace() || "\"'`([,".contains(chars[at - 1]));
        if !opens {
            at += 1;
            continue;
        }
        let (segments, end) = segments_at(&chars, at);
        at = end.max(at + 1);
        // What follows may show the token was cut short: a file name, a glob, a partial segment.
        let cut = match chars.get(end) {
            Some('.') => chars.get(end + 1).is_some_and(|c| c.is_alphanumeric()),
            // A `/` that goes on into something no segment can be (`/**`).
            Some('/') => chars
                .get(end + 1)
                .is_some_and(|c| !c.is_whitespace() && !"\"'`)],.;:?#".contains(*c)),
            Some(c) => c.is_alphanumeric() || "*{}<$\\".contains(*c),
            None => false,
        };
        if !cut && segments.len() >= 2 && segments[0] != "{}" {
            found.insert(format!("/{}", segments.join("/")));
        }
    }
    found
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// The segments of the path that starts with the `/` at `at`, and where it stops.
fn segments_at(chars: &[char], mut at: usize) -> (Vec<String>, usize) {
    let mut segments = Vec::new();
    while chars.get(at) == Some(&'/') {
        let start = at + 1;
        let Some((segment, end)) = segment_at(chars, start) else {
            break;
        };
        segments.push(segment);
        at = end;
    }
    (segments, at)
}

/// One segment: a literal, or a parameter (`{id}`, `${id}`, `:id`, `<id>`) as `{}`.
fn segment_at(chars: &[char], start: usize) -> Option<(String, usize)> {
    let closed = |from: usize, close: char| {
        let length = chars
            .get(from..)?
            .iter()
            .position(|c| *c == close || *c == '/' || *c == '\n')?;
        (chars[from + length] == close).then(|| ("{}".to_owned(), from + length + 1))
    };
    let run = |from: usize| from + chars[from..].iter().take_while(|c| word(**c)).count();
    match (chars.get(start)?, chars.get(start + 1)) {
        ('{', _) => closed(start + 1, '}'),
        ('$', Some('{')) => closed(start + 2, '}'),
        ('<', _) => closed(start + 1, '>'),
        (':', _) => {
            let end = run(start + 1);
            (end > start + 1).then(|| ("{}".to_owned(), end))
        }
        _ => {
            let end = run(start);
            (end > start).then(|| (chars[start..end].iter().collect(), end))
        }
    }
}

/// Whether `route` (from [`named`]) is a string literal of `core/src` on `revision`, its parameters
/// spelled `{id}` or `:id`. Anything git cannot answer counts as served.
pub(super) async fn served(root: &str, revision: &str, route: &str) -> bool {
    let parameter = r#"(\{[^}/"]*\}|:[A-Za-z0-9_]+)"#;
    // A segment of `named` holds word characters only, so nothing else needs escaping.
    let pattern = format!("\"{}/?\"", route.replace("{}", parameter));
    let status = tokio::process::Command::new("git")
        .args(["-c", "core.fsmonitor=", "-C", root])
        .args([
            "grep", "-q", "-E", "-e", &pattern, revision, "--", "core/src",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    // `git grep` ends with 1 when nothing matched.
    !matches!(status, Ok(status) if status.code() == Some(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> Vec<String> {
        named(text).into_iter().collect()
    }

    #[test]
    fn every_spelling_of_a_parameter_is_written_one_way() {
        for text in [
            "GET /runs/{id}/diff.",
            "call `/runs/${run.id}/diff`",
            "(/runs/:id/diff)",
            "\"/runs/<id>/diff?full=1\"",
            "add /runs/{}/diff:",
        ] {
            assert_eq!(all(text), ["/runs/{}/diff"], "{text}");
        }
    }

    #[test]
    fn what_is_not_clearly_a_route_is_not_one() {
        for text in [
            "run /compact now",
            "read/write and and/or",
            "edit /core/src/a.rs",
            "owns /shell/src/**",
            "the </div> tag",
            "/{id}/diff",
        ] {
            assert!(all(text).is_empty(), "{text}: {:?}", all(text));
        }
    }
}
