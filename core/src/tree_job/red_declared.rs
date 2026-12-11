//! The `red_expected` names a leaf's report declared, kept on its branch with the HEAD they were
//! declared for: the gate of that commit may be red on them, the gate of any later commit may not.

use serde_json::{Value, json};

use super::model::Branch;

/// The key of `Branch.extra` that holds `{run, head, names}`.
const KEY: &str = "gate_red_expected";

/// Keeps what the report of node run `run` declared for `head`. A run declares once: the same run
/// seen again at another HEAD keeps the HEAD it was first kept for. A later run replaces the record,
/// and removes it when it declares no name. Answers whether the branch changed.
#[allow(dead_code)] // Its caller needs `verify::red_expected::parse`, which is not in yet (ticket #826).
pub(super) fn declare(branch: &mut Branch, run: &str, names: &[String], head: &str) -> bool {
    let held = branch.extra.get(KEY);
    if held
        .and_then(|held| held.get("run"))
        .and_then(Value::as_str)
        == Some(run)
    {
        return false;
    }
    if names.is_empty() {
        return branch.extra.remove(KEY).is_some();
    }
    branch.extra.insert(
        KEY.to_owned(),
        json!({ "run": run, "head": head, "names": names }),
    );
    true
}

/// The names declared for exactly `head`; empty for any other HEAD or a record that is malformed.
pub(super) fn names_for(branch: &Branch, head: &str) -> Vec<String> {
    let Some(held) = branch
        .extra
        .get(KEY)
        .filter(|held| held.get("head").and_then(Value::as_str) == Some(head))
    else {
        return Vec::new();
    };
    held.get("names")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn names_are_answered_only_for_the_head_they_were_declared_for() {
        let mut branch = Branch::new("b", &[], "l", None);
        assert!(declare(&mut branch, "1", &names(&["a::t"]), "h1"));
        assert_eq!(names_for(&branch, "h1"), names(&["a::t"]));
        assert!(names_for(&branch, "h2").is_empty());
    }

    #[test]
    fn the_same_run_does_not_move_its_declaration_to_a_later_head() {
        let mut branch = Branch::new("b", &[], "l", None);
        declare(&mut branch, "1", &names(&["a::t"]), "h1");
        assert!(!declare(&mut branch, "1", &names(&["a::t"]), "h2"));
        assert!(names_for(&branch, "h2").is_empty());
        assert_eq!(names_for(&branch, "h1"), names(&["a::t"]));
    }

    #[test]
    fn a_later_run_replaces_the_declaration_or_removes_it() {
        let mut branch = Branch::new("b", &[], "l", None);
        declare(&mut branch, "1", &names(&["a::t"]), "h1");
        assert!(declare(&mut branch, "2", &names(&["b::u"]), "h2"));
        assert_eq!(names_for(&branch, "h2"), names(&["b::u"]));
        assert!(names_for(&branch, "h1").is_empty());
        assert!(declare(&mut branch, "3", &[], "h3"));
        assert!(names_for(&branch, "h2").is_empty());
        assert!(!declare(&mut branch, "4", &[], "h4"));
    }
}
