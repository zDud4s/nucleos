//! Which spellings of `--push` exist, and what ref they name. One predicate for the guard in `cli`
//! and the parser, for the reason `is_land_flag` is one.

/// The ref pushed when none is named.
pub const DEFAULT_REF: &str = "master";

pub const USAGE: &str = "\
usage: nucleos-core --push [<ref>]      (default ref: master)
       nucleos-core --push-status

Freezes <ref> at its current commit, verifies it with scripts/push_gates.py in a dedicated worktree,
fixes reds with up to 3 fix runs, then pushes the verified tip to origin/master fast-forward only
(never --force). Fixes land in local master through the VCS queue. --push-status prints the
progress events and the final verdict of the last push.
";

pub fn is_push_flag(arg: &str) -> bool {
    arg == "--push" || arg.starts_with("--push=")
}

pub fn is_status_flag(arg: &str) -> bool {
    arg == "--push-status"
}

/// A ref that cannot be read as an option, a range, a revision expression or a refspec.
pub fn valid_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && !value.starts_with(['-', '/'])
        && !value.contains("..")
        && !value.ends_with(['.', '/'])
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
}

/// The ref named by `--push <ref>` or `--push=<ref>`; the default when none follows. A following
/// token that starts with `-` is another flag, not a ref.
pub fn ref_from(args: &[String]) -> Result<String, String> {
    let Some(at) = args.iter().position(|a| is_push_flag(a)) else {
        return Err("no --push flag".into());
    };
    let value = if let Some(v) = args[at].strip_prefix("--push=") {
        Some(v.to_owned())
    } else {
        args.get(at + 1).filter(|n| !n.starts_with('-')).cloned()
    };
    match value {
        None => Ok(DEFAULT_REF.to_owned()),
        Some(v) if valid_ref(&v) => Ok(v),
        Some(v) => Err(format!("not a usable ref: {v:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn bare_push_means_master() {
        assert_eq!(ref_from(&a(&["x", "--push"])).unwrap(), "master");
        assert_eq!(ref_from(&a(&["x", "--push", "--other"])).unwrap(), "master");
    }

    #[test]
    fn both_spellings_name_a_ref() {
        assert_eq!(ref_from(&a(&["x", "--push", "feat/a"])).unwrap(), "feat/a");
        assert_eq!(ref_from(&a(&["x", "--push=feat/a"])).unwrap(), "feat/a");
    }

    #[test]
    fn hostile_refs_are_refused() {
        for bad in ["a..b", "-f", "a b", "a:b", "+a", "a;b", "", "a/"] {
            assert!(
                ref_from(&a(&["x", &format!("--push={bad}")])).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn status_flag_is_not_a_push_flag() {
        assert!(!is_push_flag("--push-status"));
        assert!(is_status_flag("--push-status"));
    }
}
