//! The message a checkpoint commit carries: item, verdict, run, tree and a recognisable trailer.

/// What a checkpoint commit needs to say about itself: which item, which run, which tree, and
/// whether a gate agreed with it.
#[derive(Debug, Clone)]
pub struct CheckpointContext {
    pub id: String,
    pub title: String,
    pub run_id: Option<i64>,
    pub tree_id: Option<String>,
    /// `true` when a gate agreed with the commit; `false` for an item no gate measured.
    pub gated: bool,
}

/// The trailer every checkpoint commit ends with. `is_checkpoint_message` reads it.
const CHECKPOINT_TRAILER_KEY: &str = "Nucleos-Checkpoint:";
/// Subjects checkpoints carried before the trailer existed; history still holds them.
const LEGACY_CHECKPOINT_SUBJECTS: [&str; 2] = [
    "nucleos: checkpoint a gate agreed with",
    "nucleos: checkpoint an item no gate measured",
];
const CHECKPOINT_TITLE_CHARS: usize = 60;

fn checkpoint_trailer(gated: bool) -> String {
    format!(
        "{CHECKPOINT_TRAILER_KEY} {}",
        if gated { "gated" } else { "ungated" }
    )
}

fn checkpoint_verdict(gated: bool) -> &'static str {
    if gated {
        "a gate agreed with this"
    } else {
        "no gate measured this"
    }
}

/// The message used when the caller has no item to name (`checkpoint`'s own).
pub(super) fn fallback_checkpoint_message(gated: bool) -> String {
    format!(
        "nucleos: checkpoint\n\nVerdict: {}\n\n{}",
        checkpoint_verdict(gated),
        checkpoint_trailer(gated)
    )
}

/// `nucleos(<id>): <title>` subject, then verdict, run and tree lines, then the trailer.
pub fn checkpoint_message(ctx: &CheckpointContext) -> String {
    let flat = scrub_local_paths(&ctx.title.split_whitespace().collect::<Vec<_>>().join(" "));
    let title = if flat.chars().count() > CHECKPOINT_TITLE_CHARS {
        let cut: String = flat.chars().take(CHECKPOINT_TITLE_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        flat
    };
    let mut msg = format!("nucleos({}): {title}\n\n", ctx.id);
    msg.push_str(&format!("Verdict: {}\n", checkpoint_verdict(ctx.gated)));
    if let Some(run) = ctx.run_id {
        msg.push_str(&format!("Run: {run}\n"));
    }
    if let Some(tree) = &ctx.tree_id {
        msg.push_str(&format!("Tree: {tree}\n"));
    }
    msg.push('\n');
    msg.push_str(&checkpoint_trailer(ctx.gated));
    msg
}

/// Whether a path of the owner's machine starts at `chars[i]`: a drive path (`C:/`, `C:\\`), a
/// Git-bash drive path (`/c/Users/`), `/Users/`, `/home/` or `~/`. The caller checks the boundary.
fn local_path_starts(chars: &[char], i: usize) -> bool {
    let rest: String = chars[i..].iter().take(16).collect();
    let lower = rest.to_ascii_lowercase();
    let mut it = rest.chars();
    let drive = matches!(
        (it.next(), it.next(), it.next()),
        (Some(d), Some(':'), Some('/' | '\\')) if d.is_ascii_alphabetic()
    );
    let bash_drive = lower.len() > 3
        && lower.starts_with('/')
        && lower.as_bytes()[1].is_ascii_alphabetic()
        && ["/users/", "/projects/", "/nucleos-dev/"]
            .iter()
            .any(|p| lower[2..].starts_with(p));
    drive
        || bash_drive
        || lower.starts_with("/users/")
        || lower.starts_with("/home/")
        || lower.starts_with("~/")
}

/// Replaces every absolute local path in `text` with `<path>`, keeping a final file name that has
/// an extension (`<path>/spec-design.md`). A path runs to whitespace or a closing quote, bracket or
/// backtick; trailing `.,;:` stay outside it. URLs are left alone.
pub fn scrub_local_paths(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let boundary =
            i == 0 || !(chars[i - 1].is_alphanumeric() || "/\\.:_-".contains(chars[i - 1]));
        if !boundary || !local_path_starts(&chars, i) {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut end = i;
        while end < chars.len() && !chars[end].is_whitespace() && !")]}>\"'`".contains(chars[end]) {
            end += 1;
        }
        while end > i && ".,;:".contains(chars[end - 1]) {
            end -= 1;
        }
        let token: String = chars[i..end].iter().collect();
        out.push_str("<path>");
        if let Some(name) = token.rsplit(['/', '\\']).next()
            && name.len() < token.len()
            && name.contains('.')
            && !name.starts_with('.')
        {
            out.push('/');
            out.push_str(name);
        }
        i = end;
    }
    out
}

/// Whether a commit message is a checkpoint: it ends in the trailer, or is one of the old subjects.
pub fn is_checkpoint_message(msg: &str) -> bool {
    let trimmed = msg.trim();
    if let Some(last) = trimmed.lines().last()
        && let Some(value) = last.trim().strip_prefix(CHECKPOINT_TRAILER_KEY)
        && matches!(value.trim(), "gated" | "ungated")
    {
        return true;
    }
    trimmed
        .lines()
        .next()
        .is_some_and(|subject| LEGACY_CHECKPOINT_SUBJECTS.contains(&subject.trim()))
}

#[cfg(test)]
mod scrub_tests {
    use super::*;

    #[test]
    fn drive_paths_become_a_placeholder() {
        assert_eq!(
            scrub_local_paths(
                "Implement the spec C:/Users/someone/.nucleos/specs/2026-12-14-foo-design.md now"
            ),
            "Implement the spec <path>/2026-12-14-foo-design.md now"
        );
        assert_eq!(
            scrub_local_paths("see C:\\Users\\x\\y and go"),
            "see <path> and go"
        );
        assert_eq!(
            scrub_local_paths("log (C:/nucleos-dev/scratch/a.log)."),
            "log (<path>/a.log)."
        );
    }

    #[test]
    fn unix_and_bash_paths_become_a_placeholder() {
        assert_eq!(
            scrub_local_paths("at /c/Users/x/f.txt, then"),
            "at <path>/f.txt, then"
        );
        assert_eq!(scrub_local_paths("in /Users/x/code"), "in <path>");
        assert_eq!(scrub_local_paths("in `/home/x/code`"), "in `<path>`");
        assert_eq!(
            scrub_local_paths("cfg ~/.nucleos/a.toml"),
            "cfg <path>/a.toml"
        );
    }

    #[test]
    fn text_without_a_local_path_is_unchanged() {
        for text in [
            "add the parser",
            "touch core/src/a.rs and scripts/b.sh",
            "see https://github.com/org/repo/blob/master/README.md",
            "http://localhost:3000/x and a:b",
        ] {
            assert_eq!(scrub_local_paths(text), text);
        }
    }

    #[test]
    fn checkpoint_subject_carries_no_local_path() {
        let ctx = CheckpointContext {
            id: "9".into(),
            title: "heavy-wiring: Implement phase 5 of C:/Users/someone/.nucleos/specs/x.md".into(),
            run_id: None,
            tree_id: None,
            gated: true,
        };
        let msg = checkpoint_message(&ctx);
        assert!(!msg.contains("Users"), "{msg}");
        assert!(msg.starts_with("nucleos(9): heavy-wiring: Implement phase 5 of <path>/x.md"));
    }
}
