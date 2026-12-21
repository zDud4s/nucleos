//! The subject of a landing commit: English, and saying what changed.
//!
//! Every subject is `type(scope): summary`; a subject it derives takes the scope of the area most of
//! the landed paths are in (`scope_of`).
//!
//! A tree with no linked spec is named by its conductor-written title; otherwise the landed work
//! subjects name the commit, then the tree's title or purpose, then a ticket-number or `update <scope>`
//! fallback. A spec title is never used (specs are written in Portuguese). A candidate with Portuguese
//! letters, one naming a branch, spec date or sha (`names_a_ref`), or one starting `merge ` is skipped.

use std::collections::{BTreeMap, HashSet};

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
/// The scope of a landing that changes no path at all.
const DEFAULT_SCOPE: &str = "repo";
/// The first path segment of a branch name: a word with one of these before a `/` names a ref.
const REF_PREFIXES: [&str; 9] = [
    "spec", "fix", "feat", "tree", "ticket", "chore", "refactor", "release", "hotfix",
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

/// The subject for landing `branch`, whose own work commits are `work`, oldest first, and whose
/// landing changes `paths`.
pub(super) async fn landing_subject(
    pool: Option<&sqlx::SqlitePool>,
    project_id: &str,
    branch: &str,
    work: &[String],
    paths: &[String],
) -> String {
    let scope = scope_of(paths);
    let tree = match pool {
        Some(pool) => tree_of(pool, project_id, branch).await,
        None => None,
    };
    let subject = choose(tree, branch, work, &scope);
    // `git commit-tree` runs no hook, so nothing else would stop a subject the hook refuses.
    if is_acceptable_subject(&subject) {
        return subject;
    }
    tracing::warn!(
        branch,
        "landing title is not acceptable; using the fallback"
    );
    fallback(branch, None, &scope)
}

/// Whether `text` is a subject the daemon may write: conventional, naming no ref (`names_a_ref`) and
/// not describing a merge (a conflict-resolution title says how the work went, not what changed).
fn is_acceptable_subject(text: &str) -> bool {
    is_conventional(text)
        && !names_a_ref(text)
        && !text
            .split_once(": ")
            .is_some_and(|(_, summary)| summary.starts_with("merge "))
}

/// Whether `text` names a branch or ref (`spec/...`, `fix/...`, `tree-...-1`, `ticket-7-...`), a spec
/// date slug (`YYYY-MM-DD`) or a sha-like hex token: none of them says what changed.
pub(super) fn names_a_ref(text: &str) -> bool {
    has_date_slug(text) || text.split_whitespace().any(is_ref_token)
}

/// Whether `text` holds `20YY-MM-DD` as digits.
fn has_date_slug(text: &str) -> bool {
    text.as_bytes().windows(10).any(|w| {
        w[..2] == *b"20"
            && w[2].is_ascii_digit()
            && w[3].is_ascii_digit()
            && w[4] == b'-'
            && w[5..7].iter().all(u8::is_ascii_digit)
            && w[7] == b'-'
            && w[8..10].iter().all(u8::is_ascii_digit)
    })
}

/// Whether one whitespace-separated word is a branch ref, a tree or ticket slug, or a sha.
fn is_ref_token(word: &str) -> bool {
    let word = word
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    if let Some((prefix, rest)) = word.split_once('/')
        && !rest.is_empty()
        && REF_PREFIXES.contains(&prefix)
    {
        return true;
    }
    let ticket_slug = word
        .strip_prefix("ticket-")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    let tree_slug = word.starts_with("tree-") && word.chars().any(|c| c.is_ascii_digit());
    let sha = (7..=40).contains(&word.len())
        && word.chars().all(|c| c.is_ascii_hexdigit())
        && word.chars().any(|c| c.is_ascii_digit())
        && word.chars().any(|c| c.is_ascii_alphabetic());
    ticket_slug || tree_slug || sha
}

/// Whether `line` is a work subject the daemon itself wrote as a last resort (`<type>(<scope>): land
/// <slug>`).
fn is_daemon_fallback(line: &str) -> bool {
    line.split_once(": ").is_some_and(|(head, summary)| {
        is_head(head) && summary.strip_prefix("land ").is_some_and(is_slug)
    })
}

/// Whether a work subject says nothing about the change: it names a ref or is a daemon fallback.
pub(super) fn says_nothing(line: &str) -> bool {
    names_a_ref(line) || is_daemon_fallback(line.trim())
}

/// The scope a derived subject takes: the area most of `paths` are in, the alphabetically first on a
/// tie, `repo` for no path. An area is `core/src/<module>` (a module file's stem), `sidecars/<name>`,
/// else the top-level directory (`shell`, `scripts`, `docs`, ...) or a root file's stem.
pub(super) fn scope_of(paths: &[String]) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for area in paths.iter().filter_map(|path| area_of(path)) {
        *counts.entry(area).or_default() += 1;
    }
    // `BTreeMap` iterates in key order and `max_by_key` keeps the last maximum, so walk it reversed.
    counts
        .into_iter()
        .rev()
        .max_by_key(|(_, count)| *count)
        .map_or_else(|| DEFAULT_SCOPE.to_owned(), |(area, _)| area)
}

/// The area one repository path belongs to, as a valid scope; `None` when it has no usable name.
fn area_of(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let stem = |name: &str| {
        name.split('.')
            .find(|piece| !piece.is_empty())
            .map(str::to_owned)
    };
    let raw = match parts.as_slice() {
        ["core", "src", module, _, ..] | ["sidecars", module, _, ..] => (*module).to_owned(),
        ["core", "src", file] => stem(file)?,
        [top, ..] => stem(top)?,
        [] => return None,
    };
    let scope: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if is_scope_char(c) { c } else { '-' })
        .collect();
    let scope = scope.trim_matches(['-', '.', '/']);
    (!scope.is_empty()).then(|| scope.to_owned())
}

fn is_scope_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || "._/-".contains(c)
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

fn choose(tree: Option<Tree>, branch: &str, work: &[String], scope: &str) -> String {
    let tree = tree.unwrap_or_default();
    // Without a tree `title` is `None`, so only a real spec-less tree is named here.
    let own_title = tree.title.as_deref().filter(|_| !tree.has_spec);
    // A feat/fix work subject beats a plain title: a ticket title is a sentence, often cut short.
    from_work(work, true, scope)
        .or_else(|| own_title.and_then(|title| english(title, "", scope)))
        .or_else(|| from_work(work, false, scope))
        .or_else(|| {
            [&tree.title, &tree.purpose]
                .into_iter()
                .flatten()
                .find_map(|text| english(text, "", scope))
        })
        .unwrap_or_else(|| fallback(branch, tree.title.as_deref(), scope))
}

/// `text` followed by `suffix`, within the cap; `None` when `text` has Portuguese letters.
fn english(text: &str, suffix: &str, scope: &str) -> Option<String> {
    if text.chars().any(|c| PORTUGUESE_LETTERS.contains(c)) || names_a_ref(text) {
        return None;
    }
    let room = SUBJECT_CAP.saturating_sub(suffix.chars().count());
    let conventional = conventional(text, scope);
    let mut short = cut(&conventional, room).trim_end_matches(['.', ' ']);
    let hard: String;
    if !is_conventional(short) {
        // A boundary left only the type: cut by characters instead.
        hard = conventional.chars().take(room).collect();
        short = hard.trim_end_matches(['.', ' ']);
    }
    let subject = format!("{short}{suffix}");
    is_acceptable_subject(&subject).then_some(subject)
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

/// Whether `head` is `<type>(<scope>)!?` with a known type and a `[a-z0-9._/-]+` scope.
fn is_head(head: &str) -> bool {
    let head = head.strip_suffix('!').unwrap_or(head);
    let Some((kind, scope)) = head.split_once('(') else {
        return false;
    };
    TYPES.contains(&kind)
        && scope
            .strip_suffix(')')
            .is_some_and(|scope| !scope.is_empty() && scope.chars().all(is_scope_char))
}

/// `head` (a bare `<type>!?`) with `scope` added, or `None` when it is not a known type.
fn scoped_head(head: &str, scope: &str) -> Option<String> {
    let (kind, bang) = match head.strip_suffix('!') {
        Some(kind) => (kind, "!"),
        None => (head, ""),
    };
    TYPES
        .contains(&kind)
        .then(|| format!("{kind}({scope}){bang}"))
}

/// Whether `text` is a subject `.githooks/commit-msg` accepts: `<type>(<scope>)!?: <summary>`, the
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

/// `text` as a conventional subject: kept when it already is one, else typed from its leading verb and
/// given `scope`. A bare `fix:` head gains the scope; a `Fix ticket #N:` prefix is dropped and the
/// subject becomes `fix(scope): ...`.
fn conventional(text: &str, scope: &str) -> String {
    let text = text.trim().trim_end_matches('.').trim_end();
    if is_conventional(text) {
        return text.to_owned();
    }
    // A valid head over a capitalised summary: the hook wants the summary lower-case.
    if let Some((head, summary)) = text.split_once(": ")
        && !summary.trim().is_empty()
    {
        let summary = lower_first_word(summary.trim());
        if is_head(head) {
            return format!("{head}: {summary}");
        }
        if let Some(head) = scoped_head(head, scope) {
            return format!("{head}: {summary}");
        }
    }
    if let Some(rest) = ticket_prefix_rest(text)
        && !rest.trim().is_empty()
    {
        return format!("fix({scope}): {}", lower_first_word(rest.trim()));
    }
    let verb = text.split_whitespace().next().unwrap_or_default();
    format!(
        "{}({scope}): {}",
        type_of_verb(verb),
        lower_first_word(text)
    )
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

/// The `N` of a `ticket-N` segment of a branch name.
fn branch_ticket(branch: &str) -> Option<u64> {
    let lower = branch.to_ascii_lowercase();
    let at = lower.find("ticket-")? + "ticket-".len();
    let digits: String = lower[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The last resort, taken whatever the branch is called, and never naming it. A ticket number from
/// the tree title or the branch gives `fix(scope): resolve ticket #N`; a conflict-resolution tree
/// (its title is `merge X into Y conflicts ...`) gives `fix(scope): resolve the merge conflict of
/// ticket #N`; with no ticket it is `chore(scope): update scope`.
fn fallback(branch: &str, title: Option<&str>, scope: &str) -> String {
    let ticket = title
        .and_then(ticket_number)
        .or_else(|| branch_ticket(branch));
    let conflict = title.is_some_and(|title| {
        let lower = title.to_ascii_lowercase();
        lower.contains("merge ") && lower.contains("conflict")
    });
    let subject = match ticket {
        Some(number) if conflict => {
            format!("fix({scope}): resolve the merge conflict of ticket #{number}")
        }
        Some(number) => format!("fix({scope}): resolve ticket #{number}"),
        None => format!("chore({scope}): update {scope}"),
    };
    subject.chars().take(SUBJECT_CAP).collect()
}

/// The first `feat`/`fix` work subject, else (unless `typed_only`) the first one, counting the others.
fn from_work(work: &[String], typed_only: bool, scope: &str) -> Option<String> {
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
    english(chosen, &suffix, scope)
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
        || lower.starts_with("chore: merge ")
        || says_nothing(text);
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

    /// The scope the direct `choose` / `conventional` tests use.
    const S: &str = "core";

    fn work(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| (*line).to_owned()).collect()
    }

    /// Two paths in `tree_job` and one in `shell`: the scope is `tree_job`.
    fn paths() -> Vec<String> {
        work(&[
            "core/src/tree_job/update.rs",
            "core/src/tree_job/mod.rs",
            "shell/src/a.tsx",
        ])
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
        let subject = landing_subject(
            Some(&pool),
            "alpha",
            "feat/x",
            &work(&["feat: add a"]),
            &paths(),
        )
        .await;
        assert_eq!(subject, "feat(tree_job): add a");
        let empty =
            landing_subject(Some(&pool), "alpha", "feat/x", &work(&["wip"]), &paths()).await;
        assert_eq!(empty, "chore(tree_job): tree title");
    }

    #[tokio::test]
    async fn a_tree_without_a_spec_uses_its_title() {
        let pool = crate::testdb::fresh_pool().await;
        tree(&pool, "Name landings in English\nsecond line").await;
        let subject =
            landing_subject(Some(&pool), "alpha", "feat/x", &work(&["wip"]), &paths()).await;
        assert_eq!(subject, "chore(tree_job): name landings in English");
        // A feat/fix work subject outranks the title.
        let typed = landing_subject(
            Some(&pool),
            "alpha",
            "feat/x",
            &work(&["feat: add a"]),
            &paths(),
        )
        .await;
        assert_eq!(typed, "feat(tree_job): add a");
    }

    #[test]
    fn a_fix_ticket_prefix_without_hash_is_dropped() {
        for (text, want) in [
            (
                "Fix ticket 1074: test_real_hooks: commit blocked by conventional-commit",
                "fix(core): test_real_hooks: commit blocked by conventional-commit",
            ),
            (
                "Fix ticket 1060: Slot-count test still expects 4; phase 4 makes the",
                "fix(core): slot-count test still expects 4; phase 4 makes the",
            ),
            ("Fix ticket # 7 : Cap rows.", "fix(core): cap rows"),
            ("fix ticket #7: Cap rows", "fix(core): cap rows"),
        ] {
            assert_eq!(conventional(text, S), want, "{text}");
        }
        assert_eq!(conventional("Fix ticketing", S), "fix(core): fix ticketing");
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
                choose(Some(titled(title)), "fix/x", &fixed, S),
                "fix(shell): drop the duplicate /operation detail route",
                "{title}"
            );
        }
        // Without a typed work subject the title still names the commit.
        assert_eq!(
            choose(
                Some(titled("Make master green again (ticket 906)")),
                "fix/x",
                &work(&["tidy"]),
                S
            ),
            "chore(core): make master green again (ticket 906)"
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
            choose(None, "fix/x", &listed, S),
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
            choose(Some(portuguese()), "fix/x", &work(&["add a"]), S),
            "feat(core): add a"
        );
        assert_eq!(
            choose(Some(portuguese()), "fix/x", &work(&[accented]), S),
            "chore(core): name the landing"
        );
        assert_eq!(
            choose(None, "fix/x", &work(&[accented]), S),
            "chore(core): update core"
        );
    }

    #[test]
    fn the_subject_is_capped_on_a_word_boundary_keeping_the_count() {
        let long = "word ".repeat(30);
        let subject = choose(None, "fix/x", &work(&[&long, "other"]), S);
        assert_eq!(
            subject,
            format!("chore(core): {} (+1 more)", ["word"; 10].join(" "))
        );
        assert!(subject.chars().count() <= SUBJECT_CAP);
        // Characters, not bytes, and a single long word is cut by characters.
        let dashes = "\u{2014}".repeat(SUBJECT_CAP);
        let cut_dashes = choose(None, "fix/x", &work(&[&dashes]), S);
        assert_eq!(
            cut_dashes,
            format!("chore(core): {}", "\u{2014}".repeat(59))
        );
        let branch = "a".repeat(100);
        assert_eq!(choose(None, &branch, &[], S), "chore(core): update core");
    }

    #[test]
    fn a_ticket_title_becomes_a_fix_subject_and_names_its_number() {
        let line =
            "Fix ticket #1044: stop the gate hanging on unit tests when the resolver gave up.";
        let subject = choose(None, "fix/x", &work(&[line]), S);
        assert_eq!(
            subject,
            "fix(core): stop the gate hanging on unit tests when the resolver gave up"
        );
        assert_eq!(ticket_number(line), Some(1044));
        // A conflict-resolution title names a ref and a merge: it falls to the ticket-number form.
        let merge = "Fix ticket #1044: merge master into fix/gate-unit-hang conflicts and the resolver gave up.";
        assert_eq!(
            choose(None, "fix/x", &work(&[merge]), S),
            "chore(core): update core"
        );
        assert_eq!(ticket_number("no mention"), None);
    }

    #[test]
    fn a_non_conventional_candidate_is_typed_from_its_leading_verb() {
        for (text, want) in [
            ("Fix the parser.", "fix(core): fix the parser"),
            ("Add a retry", "feat(core): add a retry"),
            ("Cap MODULE_MAP rows", "chore(core): cap MODULE_MAP rows"),
            ("Remove the old path", "refactor(core): remove the old path"),
            ("Let the leaf close", "feat(core): let the leaf close"),
            ("Fix ticket #7: Cap rows.", "fix(core): cap rows"),
            ("feat(core): add a", "feat(core): add a"),
            ("feat(shell): Add a", "feat(shell): add a"),
            ("fix: add a", "fix(core): add a"),
            ("fix!: drop it.", "fix(core)!: drop it"),
            ("Feature: x", "chore(core): feature: x"),
            ("API cleanup", "chore(core): API cleanup"),
        ] {
            assert_eq!(conventional(text, S), want, "{text}");
        }
        assert!(is_conventional("security(core): close a hole"));
        assert!(!is_conventional("nucleos(9): fix: a"));
        assert!(!is_conventional("fix:"));
        assert!(!is_conventional("fix: add a"));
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
            // the scope is required
            "fix: parser edge case",
            "feat!: drop the old installer",
            "chore: merge master into fix/x",
        ];
        let long = format!("fix(core): {}", "x".repeat(70));
        let at_cap = format!("fix(core): {}", "x".repeat(SUBJECT_CAP - 11));
        let over_cap = format!("fix(core): {}", "x".repeat(SUBJECT_CAP - 10));
        let accepted = [
            "fix(core): parser edge case",
            "fix(core): stop repeated tree notifications flooding channels",
            "feat(scripts)!: drop the old installer",
            "chore(hooks): touch core/src/x.rs and scripts/install-hooks.sh",
            "chore(tree): merge master into fix/x",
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
        let subject = choose(None, "fix/x", &work(&[long]), S);
        assert_eq!(subject, "fix(core): fix the parser; then rework the lexer");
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
                let subject = landing_subject(None, "p", "tree/x/y", &work, &[]).await;
                assert!(is_conventional(&subject), "{title}: {subject}");
            }
            let tree = Tree {
                title: Some(title.to_owned()),
                purpose: None,
                has_spec: false,
            };
            let subject = choose(Some(tree), "tree/x/y", &[], S);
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
            let subject = choose(None, "tree/a/b", &work(&[line, "second"]), S);
            assert!(is_conventional(&subject), "{subject}");
            assert!(subject.chars().count() <= SUBJECT_CAP, "{subject}");
            assert!(!subject.ends_with('.'), "{subject}");
        }
    }

    #[test]
    fn the_scope_is_the_most_common_area_of_the_changed_paths() {
        let scope = |paths: &[&str]| scope_of(&work(paths));
        assert_eq!(scope(&[]), "repo");
        assert_eq!(
            scope(&[
                "core/src/tree_job/update.rs",
                "core/src/tree_job/a/b.rs",
                "shell/a.ts"
            ]),
            "tree_job"
        );
        assert_eq!(scope(&["core/src/lib.rs", "core/Cargo.toml"]), "core");
        assert_eq!(
            scope(&["sidecars/email/main.go", "sidecars/email/go.mod"]),
            "email"
        );
        assert_eq!(
            scope(&["shell/src/a.tsx", "scripts/a.py", "scripts/b.py"]),
            "scripts"
        );
        // A tie goes to the alphabetically first area.
        assert_eq!(scope(&["shell/a.ts", "scripts/a.py"]), "scripts");
        assert_eq!(scope(&[".githooks/commit-msg", "CLAUDE.md"]), "claude");
        assert_eq!(scope(&[".githooks/commit-msg"]), "githooks");
        assert!(is_head(&format!(
            "fix({})",
            scope_of(&work(&["Weird Dir/x"]))
        )));
    }

    #[tokio::test]
    async fn a_scope_is_required_and_every_derived_subject_has_one() {
        assert!(!is_head("fix"));
        assert!(!is_head("fix!"));
        assert!(is_head("fix(core)!"));
        assert!(!is_conventional("fix: parser edge case"));
        assert!(!is_conventional("chore: land x"));
        let paths = paths();
        for lines in [
            work(&["Fix ticket #7: Cap rows."]),
            work(&["fix: bare head", "tidy"]),
            work(&["Add a retry"]),
            work(&["wip"]),
            Vec::new(),
        ] {
            let subject = landing_subject(None, "p", "tree/x/y", &lines, &paths).await;
            assert!(is_conventional(&subject), "{lines:?}: {subject}");
            assert!(subject.contains("(tree_job)"), "{lines:?}: {subject}");
        }
        // The fallback carries a scope too.
        assert_eq!(
            fallback("fix/x", None, "shell"),
            "chore(shell): update shell"
        );
    }

    /// The exact inputs of the master commit 3914536d1.
    const TICKET_TITLE: &str = "Fix ticket #1130: merge spec/2026-12-14-trigger-de-decisoes-design into master conflicts and the resolver gave up";
    const OLD_FALLBACK: &str = "chore(core): land tree-ticket-1130-1-resolve-trigger-merge";

    #[test]
    fn a_conflict_ticket_landing_names_the_ticket_never_a_slug() {
        let tree = Tree {
            title: Some(TICKET_TITLE.to_owned()),
            purpose: None,
            has_spec: false,
        };
        let subject = choose(Some(tree), "fix/ticket-1130", &work(&[OLD_FALLBACK]), S);
        assert_eq!(
            subject,
            "fix(core): resolve the merge conflict of ticket #1130"
        );
        for slug in ["spec/", "2026", "tree-", "land "] {
            assert!(!subject.contains(slug), "{subject}");
        }
        assert!(is_acceptable_subject(&subject));
    }

    #[tokio::test]
    async fn the_landing_subject_and_body_of_a_conflict_ticket_hold_no_slug() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state, \
             manifest, created_at, updated_at, title, purpose) VALUES ('t1', 'n1', 'alpha', \
             'fix/ticket-1130', 'goal', 'done', '{}', 'now', 'now', ?, NULL)",
        )
        .bind(TICKET_TITLE)
        .execute(&pool)
        .await
        .expect("tree");
        let lines = work(&[OLD_FALLBACK]);
        let subject = landing_subject(Some(&pool), "alpha", "fix/ticket-1130", &lines, &[]).await;
        assert_eq!(
            subject,
            "fix(repo): resolve the merge conflict of ticket #1130"
        );
        let message =
            crate::execution::git_exec::landing_message(&subject, &lines, "fix/ticket-1130", "abc");
        assert!(!message.contains("- "), "{message}");
        assert!(!message.contains("tree-ticket"), "{message}");
    }

    #[test]
    fn a_work_line_naming_a_ref_is_skipped_for_the_next_good_one() {
        let lines = work(&[
            "feat(core): wire feat/x into the router",
            "fix(api): answer 404",
        ]);
        assert_eq!(choose(None, "fix/x", &lines, S), "fix(api): answer 404");
        assert_eq!(clean(OLD_FALLBACK), None);
        assert_eq!(clean("fix(core): merge fix/x into master"), None);
        assert_eq!(clean("fix(core): land tidy"), None);
        assert!(names_a_ref("see 0123abc4def in the log"));
        assert!(names_a_ref("follow-up of 2026-12-14"));
        assert!(!names_a_ref("tree-shaking and core/src/x.rs and and/or"));
        assert!(!is_acceptable_subject(
            "fix(core): merge master into a branch"
        ));
    }

    #[test]
    fn the_fallback_never_names_the_branch() {
        for (branch, title, want) in [
            ("fix/ticket-7", None, "fix(core): resolve ticket #7"),
            (
                "tree/x",
                Some("Fix ticket #9: Cap rows"),
                "fix(core): resolve ticket #9",
            ),
            ("spec/2026-12-14-a", None, "chore(core): update core"),
            (
                "tree/x",
                Some("Fix ticket #9: merge a into b conflicts"),
                "fix(core): resolve the merge conflict of ticket #9",
            ),
        ] {
            let subject = fallback(branch, title, S);
            assert_eq!(subject, want);
            assert!(subject.chars().count() <= SUBJECT_CAP);
            assert!(is_acceptable_subject(&subject));
        }
    }
}
