//! The subject of a landing commit: English, and saying what changed.
//!
//! A tree with no linked spec is named by its conductor-written title; otherwise the landed work
//! subjects name the commit, then the tree's title or purpose, then `Land <branch>`. A spec title is
//! never used (specs are written in Portuguese), and a candidate with Portuguese letters is skipped.

use std::collections::HashSet;

/// Longest subject, in characters.
const SUBJECT_CAP: usize = 72;
/// The accented vowels and c-cedilla, then a-tilde and o-tilde, lower case and upper case.
const PORTUGUESE_LETTERS: &str = concat!(
    "\u{e3}\u{f5}\u{e7}\u{e1}\u{e9}\u{ed}\u{f3}\u{fa}\u{e2}\u{ea}\u{f4}\u{e0}",
    "\u{c3}\u{d5}\u{c7}\u{c1}\u{c9}\u{cd}\u{d3}\u{da}\u{c2}\u{ca}\u{d4}\u{c0}",
);
/// The commit types a subject may carry.
const TYPES: [&str; 10] = [
    "feat", "fix", "docs", "chore", "refactor", "test", "perf", "build", "ci", "security",
];
/// What a truncated checkpoint title ends with.
const ELLIPSIS: char = '\u{2026}';

/// What the tree whose feature branch is being landed says about itself.
#[derive(Default)]
struct Tree {
    title: Option<String>,
    purpose: Option<String>,
    has_spec: bool,
}

/// A `tree_jobs` title and purpose, and whether a spec is linked to that tree.
type TreeRow = (Option<String>, Option<String>, bool);

/// The subject for landing `branch`, whose work commits are `work`, oldest first.
pub(super) async fn landing_subject(
    pool: Option<&sqlx::SqlitePool>,
    project_id: &str,
    branch: &str,
    work: &[String],
) -> String {
    let tree = match pool {
        Some(pool) => tree_of(pool, project_id, branch).await,
        None => None,
    };
    let subject = choose(tree, branch, work);
    // `git commit-tree` runs no hook, so nothing else would stop a subject the hook refuses.
    if is_conventional(&subject) {
        return subject;
    }
    tracing::warn!(
        branch,
        "landing title is not conventional; using the fallback"
    );
    fallback(branch)
}

/// The newest tree on `branch`. An unanswerable query reads as no tree: the work then names it.
async fn tree_of(pool: &sqlx::SqlitePool, project_id: &str, branch: &str) -> Option<Tree> {
    let found: Result<Option<TreeRow>, sqlx::Error> = sqlx::query_as(
        "SELECT t.title, t.purpose, EXISTS(SELECT 1 FROM specs s WHERE s.tree_id = t.id \
         AND s.project_id = t.project_id) \
         FROM tree_jobs t WHERE t.project_id = ? AND t.feature_branch = ? \
         ORDER BY t.rowid DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(branch)
    .fetch_optional(pool)
    .await;
    found.ok().flatten().map(|(title, purpose, has_spec)| Tree {
        title: first_line(title),
        purpose: first_line(purpose),
        has_spec,
    })
}

fn first_line(text: Option<String>) -> Option<String> {
    text?
        .lines()
        .next()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
}

fn choose(tree: Option<Tree>, branch: &str, work: &[String]) -> String {
    let tree = tree.unwrap_or_default();
    // Without a tree `title` is `None`, so only a real spec-less tree is named here.
    let own_title = tree.title.as_deref().filter(|_| !tree.has_spec);
    // A feat/fix work subject beats a plain title: a ticket title is a sentence, often cut short.
    from_work(work, true)
        .or_else(|| own_title.and_then(|title| english(title, "")))
        .or_else(|| from_work(work, false))
        .or_else(|| {
            [&tree.title, &tree.purpose]
                .into_iter()
                .flatten()
                .find_map(|text| english(text, ""))
        })
        .unwrap_or_else(|| fallback(branch))
}

/// `text` followed by `suffix`, within the cap; `None` when `text` has Portuguese letters.
fn english(text: &str, suffix: &str) -> Option<String> {
    if text.chars().any(|c| PORTUGUESE_LETTERS.contains(c)) {
        return None;
    }
    let room = SUBJECT_CAP.saturating_sub(suffix.chars().count());
    let conventional = conventional(text);
    let mut short = cut(&conventional, room).trim_end_matches(['.', ' ']);
    let hard: String;
    if !is_conventional(short) {
        // A boundary left only the type: cut by characters instead.
        hard = conventional.chars().take(room).collect();
        short = hard.trim_end_matches(['.', ' ']);
    }
    Some(format!("{short}{suffix}"))
}

/// The `N` of a `ticket #N` mention in `text`, wherever it stands in the line.
pub(super) fn ticket_number(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let at = lower.find("ticket #")? + "ticket #".len();
    let digits: String = lower[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Whether `head` is `<type>(<scope>)?!?` with a known type and a `[a-z0-9._/-]+` scope.
fn is_head(head: &str) -> bool {
    let head = head.strip_suffix('!').unwrap_or(head);
    let (kind, scope_ok) = match head.split_once('(') {
        Some((kind, scope)) => (
            kind,
            scope.strip_suffix(')').is_some_and(|scope| {
                !scope.is_empty()
                    && scope
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._/-".contains(c))
            }),
        ),
        None => (head, true),
    };
    scope_ok && TYPES.contains(&kind)
}

/// Whether `text` is a subject `.githooks/commit-msg` accepts: `<type>(<scope>)?!?: <summary>`, the
/// summary starting with a non-space, not with an upper-case letter, no trailing period, at most
/// `SUBJECT_CAP` characters. Keep it equal to the hook (`scripts/install-hooks.sh`, `conv_re`).
fn is_conventional(text: &str) -> bool {
    let Some((head, summary)) = text.split_once(": ") else {
        return false;
    };
    is_head(head)
        && summary
            .chars()
            .next()
            .is_some_and(|c| c != ' ' && !c.is_ascii_uppercase())
        && !text.ends_with('.')
        && text.chars().count() <= SUBJECT_CAP
}

/// The type a leading verb suggests; `chore` when it suggests none.
fn type_of_verb(verb: &str) -> &'static str {
    match verb.to_ascii_lowercase().as_str() {
        "fix" | "fixes" | "fixed" | "repair" | "resolve" | "correct" | "stop" | "prevent" => "fix",
        "add" | "let" | "allow" | "support" | "introduce" | "implement" | "enable" | "create"
        | "teach" | "show" => "feat",
        "remove" | "drop" | "delete" | "rename" | "move" | "rework" | "extract" | "split"
        | "simplify" | "refactor" | "replace" | "unify" => "refactor",
        "document" | "doc" | "docs" => "docs",
        "test" | "tests" => "test",
        "speed" | "optimize" | "optimise" => "perf",
        _ => "chore",
    }
}

/// `text` lower-cased on its first word, unless that word has capitals past its first letter
/// (`API`, `SQLite`), which are names.
fn lower_first_word(text: &str) -> String {
    let word_end = text.find(char::is_whitespace).unwrap_or(text.len());
    let word = &text[..word_end];
    if word.chars().skip(1).any(char::is_uppercase) {
        return text.to_owned();
    }
    format!("{}{}", word.to_lowercase(), &text[word_end..])
}

/// `text` as a conventional subject: kept when it already is one, else typed from its leading verb.
/// A `Fix ticket #N:` prefix is dropped and the subject becomes `fix: ...`.
fn conventional(text: &str) -> String {
    let text = text.trim().trim_end_matches('.').trim_end();
    if is_conventional(text) {
        return text.to_owned();
    }
    // A valid head over a capitalised summary: the hook wants the summary lower-case.
    if let Some((head, summary)) = text.split_once(": ")
        && is_head(head)
        && !summary.trim().is_empty()
    {
        return format!("{head}: {}", lower_first_word(summary.trim()));
    }
    if let Some(rest) = ticket_prefix_rest(text)
        && !rest.trim().is_empty()
    {
        return format!("fix: {}", lower_first_word(rest.trim()));
    }
    let verb = text.split_whitespace().next().unwrap_or_default();
    format!("{}: {}", type_of_verb(verb), lower_first_word(text))
}

/// What follows a `Fix ticket [#]N:` prefix (the `#` and spaces optional), or `None` without one.
fn ticket_prefix_rest(text: &str) -> Option<&str> {
    let head = text.get(.."fix ticket".len())?;
    if !head.eq_ignore_ascii_case("fix ticket") {
        return None;
    }
    let after = text["fix ticket".len()..].trim_start();
    let after = after.strip_prefix('#').unwrap_or(after).trim_start();
    let digits = after.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    after[digits..].trim_start().strip_prefix(':')
}

/// At most `room` characters of `text`, ending on a clause boundary (`;`, `,`, ` - `) in the second
/// half of the room when there is one, else on a word boundary when there is one.
fn cut(text: &str, room: usize) -> &str {
    let Some((end, next)) = text.char_indices().nth(room) else {
        return text;
    };
    let head = &text[..end];
    let floor = text.char_indices().nth(room / 2).map_or(0, |(at, _)| at);
    let clause = [head.rfind(';'), head.rfind(','), head.rfind(" - ")]
        .into_iter()
        .flatten()
        .max();
    if let Some(at) = clause.filter(|at| *at >= floor) {
        let clause_head = head[..at].trim_end();
        if is_conventional(clause_head) {
            return clause_head;
        }
    }
    if next.is_whitespace() {
        return head.trim_end();
    }
    match head.rsplit_once(char::is_whitespace) {
        Some((words, _)) if !words.trim_end().is_empty() => words.trim_end(),
        _ => head,
    }
}

/// The last resort, taken whatever the branch is called. A branch name is one word, so it is cut by
/// characters: a word boundary would leave only `Land`.
fn fallback(branch: &str) -> String {
    let slug: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("chore: land {}", slug.trim_matches('-'))
        .chars()
        .take(SUBJECT_CAP)
        .collect()
}

/// The first `feat`/`fix` work subject, else (unless `typed_only`) the first one, counting the others.
fn from_work(work: &[String], typed_only: bool) -> Option<String> {
    let mut seen = HashSet::new();
    let lines: Vec<&str> = work
        .iter()
        .filter_map(|line| clean(line))
        .filter(|line| seen.insert(*line))
        .collect();
    let chosen = lines
        .iter()
        .find(|line| {
            ["fix(", "feat(", "fix:", "feat:"]
                .iter()
                .any(|kind| line.starts_with(kind))
        })
        .or_else(|| lines.first().filter(|_| !typed_only))?;
    let suffix = match lines.len() - 1 {
        0 => String::new(),
        more => format!(" (+{more} more)"),
    };
    english(chosen, &suffix)
}

/// A work subject without its checkpoint prefix, or `None` when it says nothing about the change.
fn clean(line: &str) -> Option<&str> {
    let mut text = line.trim();
    if let Some((_, rest)) = text
        .strip_prefix("nucleos(")
        .and_then(|rest| rest.split_once("): "))
    {
        text = match rest.split_once(": ") {
            Some((slug, after)) if is_slug(slug) => after,
            _ => rest,
        };
    }
    let text = text.trim().trim_end_matches(ELLIPSIS).trim_end();
    let lower = text.to_ascii_lowercase();
    let fixup = matches!(
        lower.as_str(),
        "" | "nucleos: autoformat"
            | "nucleos: autoformat resolution"
            | "checkpoint"
            | "wip"
            | "fmt"
    ) || lower.starts_with("merge ")
        || lower.starts_with("chore: merge ");
    (!fixup).then_some(text)
}

/// A node's name; `fix` and `feat` are commit types and stay.
fn is_slug(text: &str) -> bool {
    !matches!(text, "" | "fix" | "feat")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| (*line).to_owned()).collect()
    }

    async fn tree(pool: &sqlx::SqlitePool, title: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state, \
             manifest, created_at, updated_at, title, purpose) VALUES ('t1', 'n1', 'alpha', \
             'feat/x', 'goal', 'done', '{}', 'now', 'now', ?, 'Purpose of the tree')",
        )
        .bind(title)
        .execute(pool)
        .await
        .expect("tree");
    }

    #[tokio::test]
    async fn a_spec_tree_gets_the_work_subject_never_the_spec_title() {
        let pool = crate::testdb::fresh_pool().await;
        tree(&pool, "Tree title").await;
        sqlx::query(
            "INSERT INTO specs (id, project_id, path, title, content_sha, tree_id, created_at, \
             updated_at) VALUES ('s1', 'alpha', 'a.md', 'Spec title', 'sha', 't1', 'now', 'now')",
        )
        .execute(&pool)
        .await
        .expect("spec");
        let subject =
            landing_subject(Some(&pool), "alpha", "feat/x", &work(&["feat: add a"])).await;
        assert_eq!(subject, "feat: add a");
        let empty = landing_subject(Some(&pool), "alpha", "feat/x", &work(&["wip"])).await;
        assert_eq!(empty, "chore: tree title");
    }

    #[tokio::test]
    async fn a_tree_without_a_spec_uses_its_title() {
        let pool = crate::testdb::fresh_pool().await;
        tree(&pool, "Name landings in English\nsecond line").await;
        let subject = landing_subject(Some(&pool), "alpha", "feat/x", &work(&["wip"])).await;
        assert_eq!(subject, "chore: name landings in English");
        // A feat/fix work subject outranks the title.
        let typed = landing_subject(Some(&pool), "alpha", "feat/x", &work(&["feat: add a"])).await;
        assert_eq!(typed, "feat: add a");
    }

    #[test]
    fn a_fix_ticket_prefix_without_hash_is_dropped() {
        for (text, want) in [
            (
                "Fix ticket 1074: test_real_hooks: commit blocked by conventional-commit",
                "fix: test_real_hooks: commit blocked by conventional-commit",
            ),
            (
                "Fix ticket 1060: Slot-count test still expects 4; phase 4 makes the",
                "fix: slot-count test still expects 4; phase 4 makes the",
            ),
            ("Fix ticket # 7 : Cap rows.", "fix: cap rows"),
            ("fix ticket #7: Cap rows", "fix: cap rows"),
        ] {
            assert_eq!(conventional(text), want, "{text}");
        }
        assert_eq!(conventional("Fix ticketing"), "fix: fix ticketing");
    }

    #[test]
    fn a_conventional_work_subject_beats_a_plain_goal_title() {
        let titled = |title: &str| Tree {
            title: Some(title.to_owned()),
            purpose: None,
            has_spec: false,
        };
        let fixed = work(&["fix(shell): drop the duplicate /operation detail route"]);
        for title in [
            "Make master green again (ticket 906)",
            "Fix ticket 1060: Slot-count test still expects 4; phase 4 makes the",
            "Fix ticket 1074: test_real_hooks: commit blocked by conventional-commit",
        ] {
            assert_eq!(
                choose(Some(titled(title)), "fix/x", &fixed),
                "fix(shell): drop the duplicate /operation detail route",
                "{title}"
            );
        }
        // Without a typed work subject the title still names the commit.
        assert_eq!(
            choose(
                Some(titled("Make master green again (ticket 906)")),
                "fix/x",
                &work(&["tidy"])
            ),
            "chore: make master green again (ticket 906)"
        );
    }

    #[test]
    fn a_branch_without_a_tree_takes_the_first_feat_or_fix_and_counts_the_rest() {
        let listed = work(&[
            "tidy the module",
            "nucleos(0c41f608-99bb): api: fix(api): answer 404",
            "nucleos: autoformat",
            "add a test",
        ]);
        assert_eq!(
            choose(None, "fix/x", &listed),
            "fix(api): answer 404 (+2 more)"
        );
    }

    #[test]
    fn a_checkpoint_prefix_and_slug_are_cleaned() {
        assert_eq!(
            clean("nucleos(0c41f608-99bb): slug: Fix ticket #5: x\u{2026}"),
            Some("Fix ticket #5: x")
        );
        assert_eq!(clean("nucleos(9): fix: a"), Some("fix: a"));
        assert_eq!(clean("docs: a"), Some("docs: a"));
        assert_eq!(clean("nucleos(9): slug: checkpoint"), None);
        assert_eq!(clean("Merge branch 'master'"), None);
    }

    #[test]
    fn a_portuguese_candidate_falls_through() {
        let portuguese = || Tree {
            title: Some("Corre\u{e7}\u{e3}o do t\u{ed}tulo".to_owned()),
            purpose: Some("Name the landing".to_owned()),
            has_spec: false,
        };
        let accented = "\u{cd}ndice novo";
        assert_eq!(
            choose(Some(portuguese()), "fix/x", &work(&["add a"])),
            "feat: add a"
        );
        assert_eq!(
            choose(Some(portuguese()), "fix/x", &work(&[accented])),
            "chore: name the landing"
        );
        assert_eq!(
            choose(None, "fix/x", &work(&[accented])),
            "chore: land fix-x"
        );
    }

    #[test]
    fn the_subject_is_capped_on_a_word_boundary_keeping_the_count() {
        let long = "word ".repeat(30);
        let subject = choose(None, "fix/x", &work(&[&long, "other"]));
        assert_eq!(
            subject,
            format!("chore: {} (+1 more)", ["word"; 11].join(" "))
        );
        assert!(subject.chars().count() <= SUBJECT_CAP);
        // Characters, not bytes, and a single long word is cut by characters.
        let dashes = "\u{2014}".repeat(SUBJECT_CAP);
        let cut_dashes = choose(None, "fix/x", &work(&[&dashes]));
        assert_eq!(cut_dashes, format!("chore: {}", "\u{2014}".repeat(65)));
        let branch = "a".repeat(100);
        assert_eq!(choose(None, &branch, &[]).chars().count(), SUBJECT_CAP);
    }

    #[test]
    fn a_ticket_title_becomes_a_fix_subject_and_names_its_number() {
        let line = "Fix ticket #1044: merge master into fix/gate-unit-hang conflicts and the resolver gave up.";
        let subject = choose(None, "fix/x", &work(&[line]));
        assert_eq!(
            subject,
            "fix: merge master into fix/gate-unit-hang conflicts and the resolver"
        );
        assert_eq!(ticket_number(line), Some(1044));
        assert_eq!(ticket_number("no mention"), None);
    }

    #[test]
    fn a_non_conventional_candidate_is_typed_from_its_leading_verb() {
        for (text, want) in [
            ("Fix the parser.", "fix: fix the parser"),
            ("Add a retry", "feat: add a retry"),
            ("Cap MODULE_MAP rows", "chore: cap MODULE_MAP rows"),
            ("Remove the old path", "refactor: remove the old path"),
            ("Let the leaf close", "feat: let the leaf close"),
            ("Fix ticket #7: Cap rows.", "fix: cap rows"),
            ("feat(core): add a", "feat(core): add a"),
            ("fix!: drop it.", "fix!: drop it"),
            ("Feature: x", "chore: feature: x"),
            ("API cleanup", "chore: API cleanup"),
        ] {
            assert_eq!(conventional(text), want, "{text}");
        }
        assert!(is_conventional("security(core): close a hole"));
        assert!(!is_conventional("nucleos(9): fix: a"));
        assert!(!is_conventional("fix:"));
    }

    /// Mirrors `scripts/test-commit-msg.py` (REFUSED / ACCEPTED subjects): one criterion for the hook
    /// and for `is_conventional`.
    #[test]
    fn is_conventional_agrees_with_the_commit_msg_hook() {
        let refused = [
            "Fix ticket 1044: merge master into fix/gate-unit-hang and the resolver gave up",
            "Cap MODULE_MAP rows at 300 characters and trim the long ones",
            "fix(core): stop the flood.",
            "fix(core): Stop the flood",
            "wip(core): stop the flood",
            "fix:no space",
            "fix(Core): bad scope case",
            "fix:  two spaces",
            "fix(): empty scope",
            "Make master green again (ticket 906)",
        ];
        let long = format!("fix(core): {}", "x".repeat(70));
        let at_cap = format!("fix: {}", "x".repeat(SUBJECT_CAP - 5));
        let over_cap = format!("fix: {}", "x".repeat(SUBJECT_CAP - 4));
        let accepted = [
            "fix: parser edge case",
            "fix(core): stop repeated tree notifications flooding channels",
            "feat(scripts)!: drop the old installer",
            "chore: touch core/src/execution/worktree.rs and scripts/install-hooks.sh",
            "chore: merge master into fix/x",
            "fix(a.b_c/d-1)!: scoped",
            &at_cap,
        ];
        for text in refused
            .iter()
            .copied()
            .chain([long.as_str(), over_cap.as_str()])
        {
            assert!(!is_conventional(text), "should refuse: {text}");
        }
        for text in accepted {
            assert!(is_conventional(text), "should accept: {text}");
        }
    }

    #[test]
    fn a_cut_prefers_a_clause_boundary_over_a_dangling_clause() {
        let long = "Fix the parser; then rework the lexer, and also the thing that goes on and on";
        let subject = choose(None, "fix/x", &work(&[long]));
        assert_eq!(subject, "fix: fix the parser; then rework the lexer");
        assert!(is_conventional(&subject));
    }

    #[tokio::test]
    async fn every_landing_subject_is_conventional() {
        for (title, line) in [
            (
                "Fix ticket 1074: test_real_hooks: commit blocked by conventional-commit",
                "Fix ticket 1074: test_real_hooks: commit blocked by conventional-commit",
            ),
            (
                "Fix ticket 1060: Slot-count test still expects 4; phase 4 makes the",
                "Fix ticket 1060: Slot-count test still expects 4; phase 4 makes the",
            ),
            (
                "Make master green again (ticket 906)",
                "Make master green again (ticket 906)",
            ),
        ] {
            for work in [work(&[line]), work(&[line, "second"]), Vec::new()] {
                let subject = landing_subject(None, "p", "tree/x/y", &work).await;
                assert!(is_conventional(&subject), "{title}: {subject}");
            }
            let tree = Tree {
                title: Some(title.to_owned()),
                purpose: None,
                has_spec: false,
            };
            let subject = choose(Some(tree), "tree/x/y", &[]);
            assert!(is_conventional(&subject), "{title}: {subject}");
        }
    }

    #[test]
    fn every_chosen_subject_is_conventional_and_capped() {
        for line in [
            "Fix ticket #1044: merge master into a branch whose conflicts the resolver gave up on entirely",
            "Rework Waiting into one item queue with diff, answer and review routes",
            "tidy",
        ] {
            let subject = choose(None, "tree/a/b", &work(&[line, "second"]));
            assert!(is_conventional(&subject), "{subject}");
            assert!(subject.chars().count() <= SUBJECT_CAP, "{subject}");
            assert!(!subject.ends_with('.'), "{subject}");
        }
    }
}
