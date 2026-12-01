//! The allowlisted gh command forms and their operation mapping.

use super::*;

/// Prefixes eligible for autonomy. **An allowlist**: what is not in it does not pass, so `gh api`
/// and `gh auth token` are excluded by absence, not by a parallel table of exclusions.
///
/// - `gh api` deletes a repository with the same verb it reads an issue with; no prefix analysis
///   separates the two, so it is never autonomous.
/// - `gh auth token`, `gh auth status`, `gh secret list` and `gh variable list` are reads that
///   print the credential, or its shape, into the agent's context; they are not safe reads.
///
/// **Only reads of STRUCTURAL shape.** `gh pr view` returns a pull request's body, so it exists
/// only as a `ReadOp`, where the effect is tied to it; listed here, Bash would bypass that effect.
pub const READ_CEILING: &[&str] = &[
    "gh run list",
    "gh run view",
    "gh pr list",
    "gh workflow list",
];

/// The `ActOp` kinds eligible for autonomy. `api_read` is outside it and stays outside.
///
/// **`pr_create` is inside, and it publishes under the owner's name on somebody else's server**,
/// which closing the pull request does not unsend. It is admissible because a pull request is a
/// PROPOSAL to a human that merges nothing: the same public, attributable, bounded bargain as
/// `pr_comment` and `issue_close`.
///
/// `api_read` is refused for a different reason: it is an arbitrary REST call, so its blast radius
/// is not bounded by its name. Every other entry names one operation whose worst case can be
/// written down, and `api_read` cannot have that property.
pub const ACTION_CEILING: &[&str] = &[
    "workflow_run",
    "run_rerun",
    "pr_create",
    "pr_comment",
    "issue_close",
];

/// Flags that take autonomy away from a prefix that had it.
///
/// A prefix cannot say "`gh run view` without `--log`", because prefixes do not see flags; without
/// this list `gh pr list --json body` would return the payload `gh pr view` was excluded for. An
/// autonomous read must match a `READ_CEILING` prefix AND carry none of these.
///
/// The first seven change the KIND of thing that comes back. Two need their own reason:
///
/// - `--search` can probe body content by inference (`--search "in:body ..."`), one answer at a
///   time: the same leak, more slowly.
/// - `--limit`: for an injection channel, HOW MANY is the payload (`--limit 1000` is a thousand
///   stranger-chosen titles in a call that marks nothing). It is refused rather than capped because
///   a cap would mean reading a flag's VALUE. **`ReadOp::effect` leans on this entry**: `PrList` is
///   `ReadsOwn` only while `--limit` is refused.
///
/// **Every entry has two spellings:** `-q`, `-t` and `-L` are the short forms of `--jq`,
/// `--template` and `--limit`, and a new entry must add its short form too.
pub const REFUSED_READ_FLAGS: &[&str] = &[
    "--json",
    "-q",
    "--jq",
    "-t",
    "--template",
    "--log",
    "--log-failed",
    "--search",
    "-L",
    "--limit",
    "-S",
];

/// One row of the map below: what a `gh` command line has to say in order to BE one operation.
///
/// Both fields are read off the operation's own `argv()` (see `gh_forms`).
#[derive(Debug)]
pub(super) struct GhForm {
    pub(super) kind: &'static str,
    /// The literal subcommand words, in order: `["run", "view"]`. This module's, never a caller's.
    pub(super) subcommand: Vec<String>,
    /// Valueless flags this module writes for THIS operation only, e.g. the `--log` that makes `gh run view` mean `run_logs`.
    pub(super) switches: Vec<String>,
}

impl GhForm {
    /// PURE: whether the words AFTER `gh` ask for this operation.
    ///
    /// The subcommand is compared case-insensitively and the switches are not, the same split
    /// `read_is_autonomous` makes: `-L` is `gh`'s short `--limit` while `-l` is `--label`.
    ///
    /// **A switch this row does not name does not stop the row from matching:** `gh pr list --json
    /// body` is `pr_list` here. Whether that naming survives such a flag is asked in
    /// `op_kind_of_gh_command`.
    pub(super) fn matches(&self, arguments: &[String]) -> bool {
        let Some(rest) = arguments.get(self.subcommand.len()..) else {
            return false;
        };
        if !self
            .subcommand
            .iter()
            .zip(arguments)
            .all(|(part, word)| word.eq_ignore_ascii_case(part))
        {
            return false;
        }
        // Everything past `--` is a positional, so a `--log` there is not a flag. Unlike this naming,
        // `read_is_autonomous` does NOT stop at the terminator: a refusal errs towards no.
        let flags: Vec<&String> = rest
            .iter()
            .take_while(|word| word.as_str() != "--")
            .collect();
        self.switches
            .iter()
            .all(|switch| flags.iter().any(|word| word_is_flag(word, switch)))
    }
}

/// PURE: the map, derived from the operations instead of written out beside them.
///
/// **Two rules turn an argv into a form, each tested in this file.** A word before the terminator
/// that does not begin with `-` is a subcommand word (`argv` builds subcommand, flags, `--`,
/// positionals). A flag token with no `=` is one of this module's own booleans and says WHICH
/// operation this is; a `--flag=value` carries a caller's string and says nothing.
///
/// **Built once:** the classifier calls it for every Bash tool call, and the function is pure over
/// operations that do not change, so a `OnceLock` avoids rebuilding the argvs per command line.
pub(super) fn gh_forms() -> &'static [GhForm] {
    static FORMS: std::sync::OnceLock<Vec<GhForm>> = std::sync::OnceLock::new();
    FORMS.get_or_init(|| {
        Op::all()
            .iter()
            .map(|op| {
                let mut subcommand = Vec::new();
                let mut switches = Vec::new();
                for word in op.argv() {
                    if word == "--" {
                        break;
                    }
                    match (word.starts_with('-'), word.contains('=')) {
                        (true, false) => switches.push(word),
                        (true, true) => {}
                        (false, _) => subcommand.push(word),
                    }
                }
                GhForm {
                    kind: op.kind(),
                    subcommand,
                    switches,
                }
            })
            .collect()
    })
}

/// PURE: which operation a `gh` command line asks for, or `None` for a line no operation builds.
///
/// One list of operation NAMES governs both doors (Bash `gh` prefixes and `github_read`/`ActOp`
/// kinds) only if something can say which name a command line spells; this says it.
///
/// **It is not a prefix table.** `gh run view` serves two operations graded apart (`run_status` is
/// `ReadsOwn`, `run_logs` is `ReadsUntrusted`), separated by the flag `--log`; `gh pr view` likewise
/// splits `pr_view` from `pr_thread` by `--comments`. A prefix table would be wrong about one of
/// each pair.
///
/// **A third spelling needs the guard below:** `--log-failed` returns a stranger's log text but no
/// `ReadOp` builds it, so no form names it; the guard reads `REFUSED_READ_FLAGS` so a line with it
/// is not named `run_status`.
///
/// **An allowlist by construction:** `ReadOp` and `ActOp` are closed sets, so `gh auth token` and
/// `gh secret list` fall outside by absence.
///
/// **`Policy::read_is_autonomous` is the caller**, after its own refused-flag check; a name from
/// this map is not a grant, and the guard is narrower than the constant it reads.
pub fn op_kind_of_gh_command(command: &str) -> Option<&'static str> {
    let words = crate::governance::classifier::shell_words(command);
    let (program, arguments) = words.split_first()?;
    if !program.eq_ignore_ascii_case("gh") {
        return None;
    }
    let mut matched: Vec<&GhForm> = gh_forms()
        .iter()
        .filter(|form| form.matches(arguments))
        .collect();
    // Longest subcommand first, then most switches accounted for: `gh run view --log 1` matches both
    // rows of the pair, and the row naming `--log` is the one meant.
    matched.sort_by_key(|form| (form.subcommand.len(), form.switches.len()));
    let best = matched.pop()?;
    let rank = (best.subcommand.len(), best.switches.len());
    if matched
        .last()
        .is_some_and(|next| (next.subcommand.len(), next.switches.len()) == rank)
    {
        // Two operations one line could equally be: none today (`no_two_operations_wear_the_same_gh_form`),
        // and a guess would be worse than no answer, since callers decide autonomy with this map.
        return None;
    }
    // A flag that changes WHAT COMES BACK that the winning form does not itself name means this map
    // cannot honestly name the line either (`--log-failed` is the case; see the third paragraph above).
    //
    // The form's OWN switches are exempt, so `run_logs` stays nameable by its defining `--log`.
    //
    // Scanned across the whole line, terminator included, where `matches` stops at it: refusing to
    // name an operation errs towards no.
    let carries_a_flag_of_another_operation = REFUSED_READ_FLAGS.iter().any(|flag| {
        !best.switches.iter().any(|switch| switch == flag)
            && arguments.iter().any(|word| word_is_flag(word, flag))
    });
    if carries_a_flag_of_another_operation {
        return None;
    }
    Some(best.kind)
}

/// PURE: whether this word is `flag`, in either spelling pflag accepts for it.
///
/// One rule shared by `read_is_autonomous` (to take autonomy away) and `GhForm` (to tell operations
/// apart), so the two cannot disagree. Equality alone would let `--json=body` through.
pub(super) fn word_is_flag(word: &str, flag: &str) -> bool {
    // A short flag takes its value glued on (`-L1000`, `-qEXPR`, `-S"x"`): pflag reads everything
    // after the letter as the value, so the word is still that flag.
    let short = flag.len() == 2 && flag.starts_with('-') && !flag.starts_with("--");
    word == flag
        || word.starts_with(&format!("{flag}="))
        || (short && word.starts_with(flag))
        || (short && in_a_bundled_group(word, flag.as_bytes()[1]))
}

/// Short flags `gh` reads a VALUE after, in every subcommand that has them: the rest of a bundled
/// group is the value (`-lLabel` is `--label Label`).
///
/// Deliberately short: a letter that takes a value in one subcommand and not another (`-s` is
/// `--state` to `pr list` and `--squash` to `pr merge`) is left out, so the scan reads past it.
/// Reading one flag too many only ever refuses more.
const VALUE_TAKING_SHORT_FLAGS: &[u8] = b"qtLSRlABHb";

/// PURE: whether `letter` appears as a flag inside a bundled short-flag group (`-dL5`), the way
/// pflag reads one: letters left to right, each a flag, until one that takes a value swallows the
/// rest of the word.
///
/// Needed so `gh pr list -dL5` (`--draft` and `--limit 5` in one word) cannot pass
/// `REFUSED_READ_FLAGS`.
fn in_a_bundled_group(word: &str, letter: u8) -> bool {
    let Some(group) = word.strip_prefix('-') else {
        return false;
    };
    if group.starts_with('-') {
        return false;
    }
    for &character in group.as_bytes() {
        if character == letter {
            return true;
        }
        if VALUE_TAKING_SHORT_FLAGS.contains(&character) {
            return false;
        }
    }
    false
}
