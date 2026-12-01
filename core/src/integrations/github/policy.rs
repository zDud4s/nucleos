//! GitHub autonomy policy, runtime configuration and policy digests.

use super::*;

// Direction (not yet taken): `gh` in Bash stops being autonomous and `REFUSED_READ_FLAGS` goes with
// it, because a typed operation has no flags. A needed `gh` line would still be ASKED for as a
// `pending_approval`. This waits on the typed read door consulting the list (today `submit` runs
// every read unasked, so closing Bash now would WIDEN autonomy) and on the catalogue covering what
// people actually type.
//
// Until then a name from the map is not a grant: `Policy::for_project` consumes the map while the
// Bash door is open, and `read_is_autonomous`'s flag check runs AFTER the map, not instead of it.
// The map's refused-flag guard covers flags that change which operation a line is; the rest of
// `REFUSED_READ_FLAGS` (`--limit` above all) bounds HOW MUCH a stranger can say, and
// `ReadOp::effect` leans on it by name. Do not delete that guard early.

/// PURE: the widest policy this codebase can construct — both compiled ceilings, entire.
///
/// It lets "inside the ceiling" be asked the way production asks it, of the same two functions.
pub(super) fn ceiling_policy() -> Policy {
    Policy::from_config(&crate::config::GithubConfig {
        enabled: true,
        autonomous_reads: READ_CEILING
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect(),
        autonomous_actions: ACTION_CEILING
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect(),
    })
}

/// PURE: the READ operations a project may declare, by name.
///
/// Derived from `ReadOp::all()` through `kind()`, with admissibility asked of `ceiling_policy`.
///
/// Matched on the COMMAND each operation builds, not its kind, because `READ_CEILING` is written
/// in `gh` prefixes. That excludes `run_logs` (its argv carries `--log`, refused by
/// `REFUSED_READ_FLAGS`) and `pr_view` (refused by `READ_CEILING`'s own doc).
///
/// Built once: its caller is the decision path.
pub(super) fn declarable_read_ops() -> &'static [&'static str] {
    static KINDS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    KINDS.get_or_init(|| {
        let ceiling = ceiling_policy();
        ReadOp::all()
            .iter()
            .filter(|operation| {
                ceiling.read_is_autonomous(&format!("gh {}", operation.argv().join(" ")))
            })
            .map(|operation| operation.kind())
            .collect()
    })
}

/// PURE: the ACTIONS a project may declare, by name.
///
/// `api_read` is outside `ACTION_CEILING`, so a project cannot declare it.
pub(super) fn declarable_act_ops() -> &'static [&'static str] {
    static KINDS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    KINDS.get_or_init(|| {
        let ceiling = ceiling_policy();
        ActOp::all()
            .iter()
            .filter(|operation| ceiling.action_is_autonomous(operation.kind()))
            .map(|operation| operation.kind())
            .collect()
    })
}

/// Every operation kind a project may declare, reads first and actions after.
///
/// One list of NAMES for the owner, with two halves underneath because each door may only be
/// answered by its own half: `Policy::for_project` narrows against this list, then splits on
/// `declarable_read_ops`.
pub fn declarable_ops() -> Vec<&'static str> {
    declarable_read_ops()
        .iter()
        .chain(declarable_act_ops())
        .copied()
        .collect()
}

/// Where one operation stands against the ceilings.
///
/// `declarable` is the question `declarable_ops` answers, carrying the refused operations too.
pub struct OpStanding {
    /// The typed name, as `op_kind` is written in `project_github_ops` and in the POST body.
    pub kind: &'static str,
    /// Which door this operation goes through: `"read"` or `"action"`.
    ///
    /// A declared READ binds the very next decision (`Policy::for_project` splits stored rows on
    /// `declarable_read_ops`); a declared ACTION is recorded and inert until `submit` is given a
    /// project.
    pub half: &'static str,
    /// Whether a project may declare it. `false` is a fact about this build: the compiled ceilings
    /// do not admit the operation, so no route, file or owner can turn it on.
    pub declarable: bool,
}

/// PURE: every operation this núcleo can build, and whether a project may declare each one.
///
/// The refused operations are included so a picker can state them (`api_read` is outside
/// `ACTION_CEILING` and cannot be switched on by anybody) instead of drawing a dead control.
///
/// Reads first and actions after, as in `Op::all` and `declarable_ops`.
///
/// Not memoised: its only caller is a route a person opens, not the decision path.
pub fn every_op() -> Vec<OpStanding> {
    let declarable = declarable_ops();
    Op::all()
        .iter()
        .map(|operation| OpStanding {
            kind: operation.kind(),
            half: match operation {
                Op::Read(_) => "read",
                Op::Act(_) => "action",
            },
            declarable: declarable.contains(&operation.kind()),
        })
        .collect()
}

/// What runs without asking.
///
/// Built from `~/.nucleos/github.yaml` at startup as the MACHINE default, and immutable once built:
/// no I/O after construction, so `classifier::classify` takes it by reference and stays pure. No
/// hot reload: a run must not be able to change its own policy.
///
/// A project's own policy is a second value: `for_project` reads `project_github_ops` and returns
/// a NEW `Policy` with the project's operations laid over the machine default, built for one
/// decision and thrown away (read at the moment of the decision, no cache).
///
/// Every list is an intersection with a compiled ceiling, never a union: configuration (the file
/// or a database row) chooses inside what the code fixes, and neither may be the only thing between
/// an autonomous run and `gh api -X DELETE`.
///
/// It answers WHETHER, never HOW: `execute` builds the argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// The machine's autonomous reads, as `gh` PREFIXES, narrowed to `READ_CEILING`.
    pub(super) reads: Vec<String>,
    /// This project's autonomous reads, as operation NAMES, narrowed to `declarable_read_ops`.
    ///
    /// Separate from `reads`: a name can tell `run_status` from `run_logs`, a prefix cannot.
    /// `op_kind_of_gh_command` turns a command line into something this list can be asked about.
    ///
    /// Only READS: a declared `pr_comment` never lets `gh pr comment` through the reading door.
    pub(super) read_ops: Vec<String>,
    /// Autonomous actions, by kind, narrowed to `ACTION_CEILING`. The machine's and the project's
    /// in ONE list, because for actions the two vocabularies already agree: both are kinds.
    pub(super) actions: Vec<String>,
    pub(super) digest: String,
}

impl Policy {
    /// Autonomous in nothing — what an absent, unreadable or malformed file produces.
    pub fn empty() -> Self {
        Self {
            reads: Vec::new(),
            read_ops: Vec::new(),
            actions: Vec::new(),
            digest: digest_of(&[], &[], &[]),
        }
    }

    /// Narrows the owner's two lists to the two ceilings.
    ///
    /// An entry outside a ceiling is **dropped with a warning**: not silent (the owner would hold a
    /// policy other than the one they wrote) and not fatal (a typo may not take the daemon down).
    /// The rest of the file stays valid.
    ///
    /// `enabled: false` collapses both lists rather than being a third state. A project's rows must
    /// not undo that: `GithubRuntime::policy_for_project` is where the switch is read.
    ///
    /// This is the MACHINE default: it declares no `read_ops`, which is a project's alone.
    pub fn from_config(config: &crate::config::GithubConfig) -> Self {
        if !config.enabled {
            return Self::empty();
        }
        let reads = narrow(&config.autonomous_reads, READ_CEILING, "read");
        let actions = narrow(&config.autonomous_actions, ACTION_CEILING, "action");
        let digest = digest_of(&reads, &[], &actions);
        Self {
            reads,
            read_ops: Vec::new(),
            actions,
            digest,
        }
    }

    /// This project's policy: the machine default with the project's declared operations laid over
    /// it.
    ///
    /// It ADDS to the machine default and does not replace it: `project_github_ops` holds only
    /// operations switched ON (presence IS the grant), so it has no words to withdraw a
    /// machine-wide grant. A project that declared nothing yields a value equal to the machine
    /// default.
    ///
    /// Narrowed on the way out although the POST route validated on the way in: a row stored before
    /// a ceiling was narrowed, or written out of band, would otherwise be a live grant (`api_read`
    /// would name `gh api -X DELETE` through the map). A row outside the ceiling is dropped with a
    /// warning and the rest stay valid.
    ///
    /// The acting half reaches nothing yet: `action_is_autonomous` has one production caller,
    /// `submit`, which reads the machine default, and `POST /github/requests` carries no project
    /// (naming one in the body would be a CLAIM the caller makes about itself). Merged anyway so
    /// `digest` states the effective policy. Consequence: a declared action moves the digest while
    /// changing no verdict, so `shadow_readiness` counts one more distinct digest for that project.
    ///
    /// PRIVATE: `GithubRuntime::policy_for_project` is the only way in and reads the `enabled`
    /// switch; a `pub` constructor would let a caller lay project rows onto a policy a switched-off
    /// pillar had collapsed to `empty()`.
    pub(super) async fn for_project(&self, pool: &sqlx::SqlitePool, project_id: &str) -> Self {
        // The SWALLOWING reader: an unreadable table yields no operations, i.e. the machine default
        // and strictly FEWER operations running unasked. The shell `deny` needs the `Result` reader
        // instead, since an empty list there would lose a written refusal.
        let declared = crate::project::policy::github_ops(pool, project_id).await;
        // One narrowing against the whole declarable set, so a row that is in neither half warns
        // once and by name...
        let kept = narrow(&declared, &declarable_ops(), "project operation");
        // ...and then the partition, so each door holds only what it may answer for.
        //
        // A `partition` is exact only because of the `narrow` above: `declarable_ops` is the two
        // disjoint halves concatenated (`read_ops_and_act_ops_partition_op`), so afterwards "not a
        // read" and "an action" are the same set. Without `narrow`, `api_read` would fall into the
        // acting half and be autonomous there.
        let (read_ops, acted): (Vec<String>, Vec<String>) = kept
            .into_iter()
            .partition(|kind| declarable_read_ops().contains(&kind.as_str()));
        let mut actions = self.actions.clone();
        actions.extend(acted);
        actions.sort();
        actions.dedup();
        let digest = digest_of(&self.reads, &read_ops, &actions);
        Self {
            reads: self.reads.clone(),
            read_ops,
            actions,
            digest,
        }
    }

    /// The effective lists, for the tests that assert what the ceilings let through. Production
    /// asks the two questions below instead, which is why these carry the allow.
    pub fn autonomous_reads(&self) -> &[String] {
        &self.reads
    }

    pub fn autonomous_actions(&self) -> &[String] {
        &self.actions
    }

    /// A short, stable fingerprint of the EFFECTIVE policy — already narrowed, sorted and
    /// deduplicated. `CLASSIFIER_VERSION` goes on meaning *the code*; this means *the configuration*.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Whether this shell command runs without asking.
    ///
    /// The raw command, not a normalized one: `normalize_command` lowercases, and `-L` is `gh`'s
    /// short `--limit` while `-l` is `--label`. Tokenized with `classifier::shell_words`, which
    /// strips quotes, so `--search 'in:body x'` is two tokens and the flag is seen. A refused flag
    /// is matched by `word_is_flag`.
    ///
    /// This decides the lists and the flags and nothing else: single-command, redirect and
    /// separator checks are `classifier.rs`'s guards, applied before this.
    ///
    /// Two doors, one flag check, and the ORDER is the safety argument: the machine's list is asked
    /// by prefix and the project's by name, but `REFUSED_READ_FLAGS` runs before either. The
    /// guard in `op_kind_of_gh_command` only covers flags that change WHICH operation a line is
    /// (so `--log-failed` cannot be named `run_status`); the rest, `--limit` above all, bounds HOW
    /// MUCH a stranger can say, and `ReadOp::effect` leans on it (`PrList` is `ReadsOwn` because a
    /// stranger reaches only thirty short fields). A mapped name must not skip this check.
    pub fn read_is_autonomous(&self, command: &str) -> bool {
        if self.reads.is_empty() && self.read_ops.is_empty() {
            return false;
        }
        let words = crate::governance::classifier::shell_words(command);
        if words.iter().any(|word| {
            REFUSED_READ_FLAGS
                .iter()
                .any(|flag| word_is_flag(word, flag))
        }) {
            return false;
        }
        let normalized = words.join(" ").to_ascii_lowercase();
        if self
            .reads
            .iter()
            .any(|prefix| normalized == *prefix || normalized.starts_with(&format!("{prefix} ")))
        {
            return true;
        }
        // The named door. `read_ops` holds no action, so this cannot answer for one.
        //
        // Skipped when there is no name to ask about (EVERY machine policy): this runs per segment
        // of every shell line a hook sees, and `op_kind_of_gh_command` tokenizes the segment again.
        if self.read_ops.is_empty() {
            return false;
        }
        op_kind_of_gh_command(command).is_some_and(|kind| self.read_ops.iter().any(|op| op == kind))
    }

    /// Whether an operation of this `kind()` is executed without asking. Everything else becomes a
    /// proposal a person approves, and the turn carries on either way.
    ///
    /// One list for both authors: machine-granted and project-declared actions share a vocabulary,
    /// so `for_project` merges them.
    pub fn action_is_autonomous(&self, kind: &str) -> bool {
        self.actions.iter().any(|allowed| allowed == kind)
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::empty()
    }
}

/// The pillar as the daemon holds it: whether the owner switched it on, and what runs without
/// asking. Resolved once at startup and read-only afterwards, like `WebRuntime` and
/// `BrowserRuntime` beside it in `AppState`.
///
/// `enabled` is kept although `Policy` collapses to empty when false, because `health.rs` reports a
/// switched-off pillar as `NotConfigured` and an empty list as working as intended.
///
/// `Default` is what an ABSENT `~/.nucleos/github.yaml` produces: on, and autonomous in nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRuntime {
    pub enabled: bool,
    /// Whether `~/.nucleos/github.yaml` EXISTS. Not whether it says anything useful.
    ///
    /// `enabled` defaults to true, so it cannot answer "did anybody ask for this pillar", which
    /// `health.rs` needs to avoid reporting a fault on machines that never heard of GitHub. Writing
    /// the file is the opt-in; its contents are the autonomy.
    pub configured: bool,
    /// The `gh` executable, resolved once at startup from `NUCLEOS_GH_BIN`.
    ///
    /// Overridable because on Windows a CLI installed through npm is a `.cmd` shim that Rust's
    /// `Command` cannot spawn by name, and `health.rs::binary_candidate` refuses `.cmd` candidates
    /// too (the machine would report `Missing`).
    ///
    /// Held here, not read from the environment per call: a run cannot change what the daemon
    /// spawns, and tests can pass a stub without mutating process-global state (`unsafe` in
    /// Rust 2024 and racy).
    pub binary: String,
    pub policy: Policy,
}

impl Default for GithubRuntime {
    fn default() -> Self {
        Self {
            enabled: true,
            configured: false,
            binary: "gh".to_owned(),
            policy: Policy::empty(),
        }
    }
}

impl GithubRuntime {
    /// `configured` is passed in because this module does no I/O; `main.rs` knows the path it read.
    pub fn from_config(
        config: &crate::config::GithubConfig,
        configured: bool,
        binary: String,
    ) -> Self {
        Self {
            enabled: config.enabled,
            configured,
            binary,
            policy: Policy::from_config(config),
        }
    }

    /// The policy a decision about THIS project is taken under: the machine default with the
    /// project's declared operations laid over it.
    ///
    /// The door the daemon uses, and the one place the switch is read. `Policy::for_project` knows
    /// nothing about `enabled`: a switched-off pillar and empty lists are the same value, so
    /// layering onto it would let a project's row turn back on a pillar the owner switched off.
    pub async fn policy_for_project(&self, pool: &sqlx::SqlitePool, project_id: &str) -> Policy {
        if !self.enabled {
            return Policy::empty();
        }
        self.policy.for_project(pool, project_id).await
    }
}

/// PURE: one list intersected with its ceiling, sorted and deduplicated, warning about each entry it
/// had to drop.
///
/// Shared by the owner's file and a project's rows, hence the warning says "config", not "file".
pub(super) fn narrow(asked: &[String], ceiling: &[&str], what: &str) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for entry in asked {
        let entry = entry.trim();
        if ceiling.contains(&entry) {
            kept.push(entry.to_owned());
        } else {
            tracing::warn!(
                entry = %entry,
                kind = %what,
                "github config: outside the compiled ceiling; dropped, and it will keep asking"
            );
        }
    }
    kept.sort();
    kept.dedup();
    kept
}

/// PURE: FNV-1a over the effective policy, rendered as sixteen hex characters.
///
/// Not cryptographic: it labels a scoreboard row (different effective policies get different
/// labels, one policy the same label everywhere) and the hashed text is the owner's own narrowed
/// config.
///
/// Hand-written because `DefaultHasher`'s algorithm may change between Rust releases, which would
/// silently renumber every digest. FNV-1a is fixed and needs no dependency.
///
/// The input is the effective policy, NOT the file, so comment edits and reordering do not break
/// the scoreboard; a switched-off pillar and empty lists hash alike.
///
/// `read_ops` is written only when there IS one: a project that declared nothing must carry the
/// machine's label, and an appended empty field would renumber every recorded digest (and make
/// `shadow::shadow_readiness` warn about one action class spanning two policies). Declared ACTIONS
/// merge into `actions`, which was always written.
pub(super) fn digest_of(reads: &[String], read_ops: &[String], actions: &[String]) -> String {
    let mut text = format!(
        "v1\nreads={}\nactions={}",
        reads.join(","),
        actions.join(",")
    );
    if !read_ops.is_empty() {
        text.push_str(&format!("\nread_ops={}", read_ops.join(",")));
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}
