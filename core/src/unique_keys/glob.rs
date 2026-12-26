//! Minimal glob matcher for `paths`: `*` and `?` stay inside one path segment, `**` spans segments.

/// PURE: whether `path` (either slash style) matches `pattern`.
pub(super) fn matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    let path = path.replace('\\', "/");
    let pat: Vec<&str> = pattern.trim_start_matches("./").split('/').collect();
    let parts: Vec<&str> = path.trim_start_matches("./").split('/').collect();
    segments(&pat, &parts)
}

fn segments(pat: &[&str], parts: &[&str]) -> bool {
    match pat.split_first() {
        None => parts.is_empty(),
        Some((&"**", rest)) => (0..=parts.len()).any(|skip| segments(rest, &parts[skip..])),
        Some((head, rest)) => match parts.split_first() {
            Some((part, tail)) => segment(head.as_bytes(), part.as_bytes()) && segments(rest, tail),
            None => false,
        },
    }
}

fn segment(pat: &[u8], text: &[u8]) -> bool {
    match pat.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| segment(rest, &text[skip..])),
        Some((b'?', rest)) => !text.is_empty() && segment(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && segment(rest, &text[1..]),
    }
}
