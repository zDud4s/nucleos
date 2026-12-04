//! §spec mapa-do-projeto
//!
//! What a stamp means.
//!
//! The verdict is the owner's, and the one thing in this map that reading the repository cannot
//! produce: structure says what the code does, the junction says which decision it stands under,
//! and neither says whether that is what was wanted. `map/store.rs` keeps the rows and knows no
//! rules; this module keeps the rules and knows no SQL, so the three expiry rules stay three and
//! can be exercised without a table.
//!
//! It also owns the **anchor digest**: both its canonical form and the `git ls-files` call that
//! produces one. Writer and reader must agree on the form byte for byte, or a stamp compares
//! unequal to the very anchor set it was made from, so the producer and the form live together.

use crate::execution::git_exec::run_git;
use crate::map::store::Stamp;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

/// The owner's verdict on one decision.
///
/// Three, and the third is not a convenience: without *mudei de ideias* the map nags forever
/// about something the owner abandoned. Each expires its own way, which is why this is an enum
/// and not a boolean with a note: `Settled` by the anchor digest moving, `Partial` by time (the
/// note rots, not the code), `Withdrawn` never. [`Self::as_str`]/[`Self::from_wire`] are the
/// storage form (what `map_stamps.verdict`'s `CHECK` admits); serde is the JSON form. They agree
/// today by accident, and neither side may lean on that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// *Está como quero.* The only green in the map, and a verdict no model may ever produce.
    /// Stops being true when the anchor code changes, so a decision with no readable anchor
    /// carries a green that can never expire, which must be shown rather than enjoyed.
    Settled,
    /// *A meio, e eu sei.* Amber, and the note is obligatory because the note is the whole of it:
    /// it converts a *didn't know* into a *knew*, which is half the cure. Stops being true by time.
    Partial,
    /// *Mudei de ideias.* The decision is old, not the code. Stays retired, with the document
    /// marked as needing an update, so it stops nagging without vanishing; never expires.
    Withdrawn,
}

impl Verdict {
    /// The storage form: what `map_stamps.verdict` holds, and exactly what its `CHECK` admits.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Partial => "partial",
            Self::Withdrawn => "withdrawn",
        }
    }

    /// The three, and nothing else.
    ///
    /// `Option` rather than a fallback, following [`crate::map::intent::Kind::from_wire`] and not
    /// [`crate::chats::Brain::from_wire`]. A brain nobody can parse has a safe default; a verdict
    /// does not, since guessing one would put words in the owner's mouth. An unreadable stamp is
    /// therefore no stamp, which lands the decision back among the unseen.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "settled" => Some(Self::Settled),
            "partial" => Some(Self::Partial),
            "withdrawn" => Some(Self::Withdrawn),
            _ => None,
        }
    }
}

/// How long an amber note is trusted before the map asks about it again.
///
/// Amber expires by time and nothing else, so this constant is the rule. Too short turns the map
/// into a chore; too long trusts notes that stopped being true. Deliberately not derived from the
/// decision: judging which work rots faster is the owner's.
pub const NOTE_LIFETIME: chrono::Duration = chrono::Duration::days(30);

/// What became of one decision's verdict, read at one instant.
///
/// Five, exhaustive and mutually exclusive: every approved decision has exactly one, so the five
/// counts in [`StampCounts`] must add up to the number of decisions (a property test checks it).
/// This is the verdict axis with expiry applied, not the triager's derived state, so nothing here
/// may borrow the triager's vocabulary; see [`Standing::Lapsed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Standing {
    /// Nobody has stamped this decision.
    ///
    /// Meant to be large and to stay a count, not a queue: the backlog is an honest number that
    /// blocks nothing. A placeholder verdict would make the absence something to interpret.
    Never,
    /// *Está como quero*, and the anchors are as they were.
    Settled {
        stamped_at: String,
        /// Whether this green will ever come back to ask, and — when it will not — which of the
        /// two different reasons it will not.
        ///
        /// Reported, never hidden: a green that never comes back to ask is false confidence, and
        /// the map may carry one but must not let it look like the watched kind.
        watch: Watch,
    },
    /// *A meio, e eu sei*, inside its window. The note is the whole of it.
    Partial { stamped_at: String, note: String },
    /// A stamp that stopped being true, and what stopped it.
    ///
    /// Named `Lapsed`, not `Waiting`: every variant here says what became of something the owner
    /// said, while *waiting* is the triager's word for what deserves attention, and reusing it
    /// would read on screen as the model having decided this.
    Lapsed { stamped_at: String, why: Lapse },
    /// *Mudei de ideias.* The code is fine; the document still claims something the owner abandoned.
    /// Still in the map on purpose: it needs a row somebody still reads, so the document is
    /// marked as needing an update rather than the decision vanishing.
    Withdrawn {
        stamped_at: String,
        note: Option<String>,
    },
}

/// What a settled stamp is standing on: whether it will ever come back to ask, how certain the
/// thing it is watching is, and — when it will never ask — why not.
///
/// A value here may never let an approximate basis wear a certain word. Each has a different
/// cure, so one number covering several would be one its owner cannot act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Watch {
    /// Anchors exist, git tracks them, and a citation names the **document** as well as the section
    /// ([`crate::map::join::Anchor::Declared`]). This stamp expires when they move, and the thing it
    /// is watching is the thing the decision is about. The only certain one.
    ///
    /// It claims *at least one* anchor is certain, not every one: `Declared` is set when any
    /// module names the document, while the anchor set collects every module naming the section.
    Watched,
    /// Anchors exist and git tracks them, but the map matched them by section **number** alone
    /// ([`crate::map::join::Anchor::Ambiguous`]). This stamp will expire — and it may expire because
    /// a file that happens to write the same `§N` about a **different document** changed.
    ///
    /// Without this value a green over a guess and one over a certainty serialise identically.
    /// The blunt name is deliberate: it makes somebody stop and ask.
    Guessed,
    /// No readable module names this decision's section.
    NoAnchor,
    /// Modules name it and git reports none of them.
    ///
    /// Two causes, and nothing here can tell them apart: the path is gitignored (`AGENTS.md` and
    /// `CLAUDE.md` here), or it is a file nobody has run `git add` on yet. The cure is a
    /// `.gitignore` line in the first case and a `git add` in the second.
    Untracked,
    /// This project's folder is not a git repository, so nothing here can ever expire.
    ///
    /// An ordinary case, not a fault, and it still deserves an honest answer. Distinct from
    /// [`Lapse::Unreadable`], which means *I could not look just now* and invites a retry; there
    /// is nothing to retry here.
    NoRepository,
}

/// Why a stamp lapsed, and the diff that shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lapse {
    /// The anchor code moved. Paths, sorted, in the three ways it can have moved.
    ///
    /// Three lists, because they are three different questions: a changed blob asks *is this
    /// still what you wanted?*, a new path asks *did you ever look at this?*, and a gone path
    /// asks *was that deliberate?*.
    Moved {
        changed: Vec<String>,
        added: Vec<String>,
        gone: Vec<String>,
    },
    /// The note aged past [`NOTE_LIFETIME`]. Carries the note, because the note is what expired.
    Stale { note: String },
    /// The comparison this verdict's expiry rule needs could not be made at all.
    ///
    /// Reported rather than resolved either way. Calling it unchanged mints a green nobody
    /// checked; calling it moved nags about code that never budged; *I could not look* is the
    /// only true one. Reached when git would not answer ([`Anchors::Failed`]), when a stamp that
    /// was anchored to blobs now sits in a non-repository, when a settled stamp holds no digest,
    /// or when an amber's `stamped_at` will not parse. A project that never had a repository is
    /// not here: that is [`Watch::NoRepository`].
    Unreadable,
}

/// The header counts, plus the numbers the panel needs beyond them.
///
/// Required to add up, and a test asserts it: `settled + partial + never + lapsed + withdrawn ==
/// decisions`, as [`crate::map::join::Counts`] must reconcile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StampCounts {
    /// `N carimbadas`.
    pub settled: usize,
    /// `M a meio`.
    pub partial: usize,
    /// Every approved decision carrying no verdict of the owner's, including ones the triager has
    /// flagged. Read [`crate::map::triage::TriageCounts::unseen`] for the header's unseen count;
    /// this stays on the wire as the population `map_triage::reconcile` checks itself against.
    pub never: usize,
    /// Stamps of the owner's that stopped being true: expired stamps only, so not the header's
    /// waiting count. Read [`crate::map::triage::TriageCounts::waiting`] for that (lapsed plus
    /// flagged); this is the number a panel drawing the lapsed pile needs.
    pub lapsed: usize,
    /// Not in the header line. Withdrawn decisions still exist and their documents still lie, so
    /// they are out of the way but not out of sight.
    pub withdrawn: usize,
    /// How many of [`StampCounts::settled`] will expire against an anchor set matched by section
    /// number alone. See [`Watch::Guessed`].
    ///
    /// Deliberately not part of [`StampCounts::unwatched`]: a guessed anchor does expire, and what
    /// is uncertain is whether it expires against the right files.
    pub guessed: usize,
    /// How many of [`StampCounts::settled`] are green over a section no readable module names.
    ///
    /// With `untracked` and `no_repository`, this keeps the settled count honest: it says how many
    /// greens will never come back to ask. Three counts because the cures differ.
    pub no_anchor: usize,
    /// How many of [`StampCounts::settled`] name modules git reports none of.
    ///
    /// See [`Watch::Untracked`], including its second cause.
    pub untracked: usize,
    /// How many of [`StampCounts::settled`] are in a project with no git repository.
    pub no_repository: usize,
    /// The greens that will never come back to ask: `no_anchor + untracked + no_repository`.
    ///
    /// Derived here, not by whoever draws the panel: `core/` owns this map's derivations, and a
    /// second implementation in the shell could drift. A test pins the sum.
    pub unwatched: usize,
    /// Every approved decision, so the five standings above can be asserted to reconcile.
    pub decisions: usize,
}

/// What one reading of the repository knows about one decision's anchor set.
///
/// Three facts only a caller holding both the join and the git call has, passed in so [`standing`]
/// stays pure. None can be recovered from the digest alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchoring<'a> {
    /// This decision's anchor set as it stands now, sliced out of whatever the reading computed.
    pub current: &'a Anchors,
    /// How many readable modules name this decision's section — [`crate::map::join::Anchored::modules`]
    /// `.len()` and nothing else.
    ///
    /// Zero means nothing was asked of git ([`Watch::NoAnchor`]); non-zero with an empty digest
    /// means git reports none of the files ([`Watch::Untracked`]). A count of tracked anchors
    /// would collapse the two.
    pub named: usize,
    /// Whether the join could name the **document**, not merely the section number —
    /// [`crate::map::join::Anchor::Declared`] rather than [`crate::map::join::Anchor::Ambiguous`].
    pub declared: bool,
}

/// What one `git ls-files` over an anchor set came back with.
///
/// Three outcomes: a transient git failure (retry), a non-repository (permanent, nothing to
/// retry) and a digest. Collapsing the first two would tell somebody to retry what can never
/// succeed. An empty [`Anchors::Computed`] is a fact about the decision, not a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchors {
    /// The digest, in [`canonical`] form. Empty means the anchor set was empty or git reports none
    /// of its paths — never that something went wrong.
    Computed(String),
    /// This folder is not a git repository. Permanent, and an ordinary case rather than a fault.
    NoRepository,
    /// Git is here, and would not answer. Transient, and the one of the three worth retrying.
    Failed,
}

/// One decision's standing, at one instant.
///
/// `stamp` is `None` when nobody has stamped the decision; [`Anchoring::current`] carries the
/// other absence, in the states [`Anchors`] names. Neither may be flattened into a default:
/// `unwrap_or_default()` on the digest would compare every real digest against `""` and report
/// every anchor file as gone at once.
///
/// `now` is a parameter and no clock is read. Only amber uses it; a settled stamp's `stamped_at`
/// is never parsed, so a corrupt timestamp cannot make a green rot or a withdrawal return.
pub fn standing(stamp: Option<&Stamp>, anchoring: Anchoring<'_>, now: DateTime<Utc>) -> Standing {
    let Some(stamp) = stamp else {
        return Standing::Never;
    };
    let stamped_at = stamp.stamped_at.clone();

    // Matched on the verdict alone, so the compiler proves the three expiry rules are three; one
    // shared rule would let *a meio* expire by code.
    match stamp.verdict {
        Verdict::Settled => match (stamp.code_digest.as_deref(), anchoring.current) {
            (Some(was), Anchors::Computed(is)) => match moved(was, is) {
                Some(why) => Standing::Lapsed { stamped_at, why },
                // `is` empty here means `was` was too, since nothing moved. That is the green with
                // nothing to watch, and it is the only place `watch` can be anything else.
                None => Standing::Settled {
                    stamped_at,
                    watch: watch(is, anchoring),
                },
            },
            // Stamped in a project with no repository: `''` was stored because nothing could ever
            // move, and it reads back as the stamp that will never come and ask.
            (Some(""), Anchors::NoRepository) => Standing::Settled {
                stamped_at,
                watch: Watch::NoRepository,
            },
            // A stamp that WAS anchored to real blobs in a folder that is no longer a repository:
            // the stamped digest decides, not the current reading. Calling it a settled green with
            // nothing to watch would silently promote a stamp that used to expire into one that
            // never will, over code that may have moved.
            (Some(_), Anchors::NoRepository) => Standing::Lapsed {
                stamped_at,
                why: Lapse::Unreadable,
            },
            (None, _) | (_, Anchors::Failed) => Standing::Lapsed {
                stamped_at,
                why: Lapse::Unreadable,
            },
        },
        Verdict::Partial => {
            // The table's CHECK refuses an amber with no note, so this default is unreachable. If
            // one ever arrives, amber with nothing to say is visibly incomplete, whereas dropping
            // it to green would hide the gap.
            let note = stamp.note.clone().unwrap_or_default();
            let Ok(stamped) = DateTime::parse_from_rfc3339(&stamp.stamped_at) else {
                return Standing::Lapsed {
                    stamped_at,
                    why: Lapse::Unreadable,
                };
            };
            // Strictly greater, so the note is still trusted at the instant the window closes and
            // stops being trusted a moment later. An off-by-one in the other direction nags a day
            // early, every time, forever.
            if now.signed_duration_since(stamped.with_timezone(&Utc)) > NOTE_LIFETIME {
                Standing::Lapsed {
                    stamped_at,
                    why: Lapse::Stale { note },
                }
            } else {
                Standing::Partial { stamped_at, note }
            }
        }
        // A withdrawal leaves only when the decision is taken out of the document, so neither the
        // clock nor the code may move it; the way to guarantee that is to look at neither.
        Verdict::Withdrawn => Standing::Withdrawn {
            stamped_at,
            note: stamp.note.clone(),
        },
    }
}

/// Which of [`Watch`]'s values a green over this digest is standing on.
///
/// A digest with anything in it is being watched, whatever the anchor count says: a decision whose
/// modules are half tracked still expires when the tracked half moves, so it is not unwatched.
fn watch(current: &str, anchoring: Anchoring<'_>) -> Watch {
    match (current.is_empty(), anchoring.named, anchoring.declared) {
        (false, _, true) => Watch::Watched,
        (false, _, false) => Watch::Guessed,
        (true, 0, _) => Watch::NoAnchor,
        (true, _, _) => Watch::Untracked,
    }
}

/// Tally standings into the header counts.
///
/// The caller must hand this every approved decision, including [`Standing::Never`] ones, because
/// `decisions` is `standings.len()` and the reconciliation is checked against it.
pub fn counts(standings: &[Standing]) -> StampCounts {
    let mut counts = StampCounts {
        settled: 0,
        partial: 0,
        never: 0,
        lapsed: 0,
        withdrawn: 0,
        guessed: 0,
        no_anchor: 0,
        untracked: 0,
        no_repository: 0,
        unwatched: 0,
        decisions: standings.len(),
    };
    for standing in standings {
        match standing {
            Standing::Never => counts.never += 1,
            Standing::Settled { watch, .. } => {
                counts.settled += 1;
                // `unwatched` is incremented beside each of its three parts rather than summed at
                // the bottom, so the field and the parts are written by one pass over one match and
                // cannot fall out of step with each other. A test pins the sum regardless.
                match watch {
                    Watch::Watched => {}
                    Watch::Guessed => counts.guessed += 1,
                    Watch::NoAnchor => {
                        counts.no_anchor += 1;
                        counts.unwatched += 1;
                    }
                    Watch::Untracked => {
                        counts.untracked += 1;
                        counts.unwatched += 1;
                    }
                    Watch::NoRepository => {
                        counts.no_repository += 1;
                        counts.unwatched += 1;
                    }
                }
            }
            Standing::Partial { .. } => counts.partial += 1,
            Standing::Lapsed { .. } => counts.lapsed += 1,
            Standing::Withdrawn { .. } => counts.withdrawn += 1,
        }
    }
    counts
}

/// The canonical text of an anchor set: one line per file, `<blob-sha> <path>`, sorted by path,
/// joined with `\n`, no trailing newline.
pub fn canonical<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let sorted: BTreeMap<&str, &str> = entries.into_iter().collect();
    sorted
        .into_iter()
        .map(|(path, blob)| format!("{blob} {path}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A digest read back as `path -> blob sha`.
///
/// The inverse of [`canonical`], and tested as one: a form only the writer agrees with is a stamp
/// that lapses against itself.
///
/// A line with no space is dropped rather than guessed at, since an empty-path entry would put a
/// phantom into `gone` on the next read. The empty digest parses to an empty map: *computed, and
/// there is nothing to watch*.
pub fn parse(digest: &str) -> BTreeMap<String, String> {
    digest
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(blob, path)| (path.to_owned(), blob.to_owned()))
        .collect()
}

/// What moved between the stamped anchor set and the current one, or `None` when nothing did.
///
/// Compared as sets, not strings: a byte difference no file difference explains (a digest that
/// reached the table by another route) would lapse a stamp with an empty diff beside it. All three
/// lists come out sorted by path, so the diff is stable between readings.
fn moved(stamped: &str, current: &str) -> Option<Lapse> {
    let was = parse(stamped);
    let is = parse(current);

    let mut changed = Vec::new();
    let mut gone = Vec::new();
    for (path, blob) in &was {
        match is.get(path) {
            Some(current_blob) if current_blob == blob => {}
            Some(_) => changed.push(path.clone()),
            None => gone.push(path.clone()),
        }
    }
    let added: Vec<String> = is
        .keys()
        .filter(|path| !was.contains_key(*path))
        .cloned()
        .collect();

    if changed.is_empty() && added.is_empty() && gone.is_empty() {
        None
    } else {
        Some(Lapse::Moved {
            changed,
            added,
            gone,
        })
    }
}

/// How long one `git ls-files` is given before the answer becomes *I could not look*.
///
/// Its own constant, not [`crate::execution::git_exec::OPERATION_TIMEOUT`], which budgets a whole
/// queued VCS operation. This is one read of an index git has already built, on a route called
/// every time the map opens with a person waiting, so a hang must surface as `Lapse::Unreadable`
/// within seconds, far above the tens of milliseconds a real read takes.
#[cfg(not(any(test, feature = "testkit")))]
const LS_FILES_TIMEOUT: Duration = Duration::from_secs(5);

/// Tests only bound a hang; `testkit` as well as `cfg(test)` because the binary crate's `http.rs`
/// tests compile this library without `cfg(test)` (ticket #176).
#[cfg(any(test, feature = "testkit"))]
const LS_FILES_TIMEOUT: Duration = Duration::from_secs(600);

/// The fixed argv every call carries, before the anchor paths.
///
/// `--literal-pathspecs`, because a pathspec is not a path: `core/src/map[1].rs` is a filename to
/// an editor and a glob to git, and a glob would fingerprint files nobody anchored. `-z`, because
/// otherwise git C-quotes any path with a byte above `0x7F`, which would match no decision and
/// silently become an empty anchor; it gives up escaping of newline paths, which [`canonical`]
/// cannot represent and [`ls_files_entry`] refuses. `--` last, so an anchor called `-s` is a file.
const LS_FILES_ARGV: [&str; 5] = ["--literal-pathspecs", "ls-files", "-s", "-z", "--"];

/// What Windows will accept in one command line: the `CreateProcessW` cap of 32 767 characters.
///
/// Exceeding it fails with `os error 206` before git runs, which would make every anchored
/// decision report *I could not look* at once and send whoever chases it to git. Applied on every
/// platform: a `cfg` would be a second code path exercised on neither development machine.
const COMMAND_LINE_CEILING: usize = 32_767;

/// Held back from [`COMMAND_LINE_CEILING`], so [`argv_cost`] never has to be exact.
///
/// The estimate does not model the backslash-doubling Rust's argv escaping applies before a quote;
/// this room absorbs that, trading one extra process now and then for never crashing.
const COMMAND_LINE_HEADROOM: usize = 512;

/// What one argument costs on the command line, over-counted on purpose.
///
/// Its length, one separating space, and the two quotes Rust's escaping wraps around an argument
/// containing one. Over-counts by two for the ordinary path, and never under-counts.
fn argv_cost(argument: &str) -> usize {
    argument.len() + 3
}

/// The anchor paths split into runs that each fit inside one command line.
///
/// Split by characters, not by a count of paths, because paths are not one length. The fixed cost
/// is computed from `root`, since `git -C <root>` spends the project's own path on every command
/// line. A path too long to fit even alone still gets its own chunk: it fails at the spawn and
/// takes the digest to `Failed`, which is honest, where dropping it would report the anchor gone.
fn chunked<'a>(root: &Path, paths: &'a [String]) -> Vec<Vec<&'a str>> {
    let fixed = "git".len()
        + argv_cost("-C")
        + argv_cost(&root.to_string_lossy())
        + LS_FILES_ARGV.iter().copied().map(argv_cost).sum::<usize>();
    let budget = COMMAND_LINE_CEILING.saturating_sub(COMMAND_LINE_HEADROOM + fixed);

    let mut chunks: Vec<Vec<&'a str>> = Vec::new();
    let mut spent = 0;
    for path in paths {
        let cost = argv_cost(path);
        match chunks.last_mut() {
            Some(chunk) if spent + cost <= budget => {
                chunk.push(path.as_str());
                spent += cost;
            }
            _ => {
                chunks.push(vec![path.as_str()]);
                spent = cost;
            }
        }
    }
    chunks
}

/// One `<mode> <blob> <stage>\t<path>` record from `git ls-files -s -z`, or `None` when it is not
/// one.
fn ls_files_entry(record: &str) -> Option<(u8, &str, &str)> {
    let (meta, path) = record.split_once('\t')?;
    let fields: Vec<&str> = meta.split(' ').collect();
    let [_mode, blob, stage] = fields.as_slice() else {
        return None;
    };
    if path.is_empty() || path.contains('\n') || path.contains('\r') {
        return None;
    }
    Some((stage.parse().ok()?, blob, path))
}

/// The blob hashes git already computed for one decision's anchor files, in [`canonical`] form.
///
/// The hashes are free, because git computed them when the files were staged. `paths` are
/// repository-relative and come back spelled as they went in; the map route slices one call's
/// answer per decision by matching them.
///
/// An empty `paths` never asks git: `ls-files -s -z --` with nothing after `--` lists the whole
/// repository, which would fingerprint a decision with no anchor against every file. One call is
/// made per command line's worth of paths ([`chunked`]) and merged; a failed chunk fails the whole
/// digest, since a partial one would report the missing anchors as `gone`. The lowest stage wins:
/// stage 0 when the index is settled, the merge base during a conflict, so the digest holds still
/// through a merge and moves when it lands. Failures are logged, since an unseen transient failure
/// cannot be told from a permanent one.
pub async fn digest(root: &Path, paths: &[String]) -> Anchors {
    if paths.is_empty() {
        return Anchors::Computed(String::new());
    }

    let mut lowest: BTreeMap<String, (u8, String)> = BTreeMap::new();
    for chunk in chunked(root, paths) {
        let mut argv: Vec<&OsStr> = LS_FILES_ARGV.iter().map(|arg| OsStr::new(*arg)).collect();
        argv.extend(chunk.iter().map(|path| OsStr::new(*path)));

        let answer = match run_git(root, &argv, LS_FILES_TIMEOUT).await {
            Ok(answer) if answer.succeeded() => answer,
            Ok(answer) => {
                tracing::warn!(
                    root = %root.display(),
                    anchors = chunk.len(),
                    exit = ?answer.exit_code,
                    tail = %answer.output_tail.trim(),
                    "git would not list the anchor blobs, so this anchor set has no digest"
                );
                return why_not(root).await;
            }
            Err(reason) => {
                tracing::warn!(
                    root = %root.display(),
                    anchors = chunk.len(),
                    %reason,
                    "could not run git to list the anchor blobs, so this anchor set has no digest"
                );
                return why_not(root).await;
            }
        };

        for record in answer
            .stdout
            .split('\0')
            .filter(|record| !record.is_empty())
        {
            let Some((stage, blob, path)) = ls_files_entry(record) else {
                tracing::warn!(
                    root = %root.display(),
                    record,
                    "git printed something this cannot read as an index entry, so this anchor set has no digest"
                );
                // Not `why_not`: git ran and answered, so the repository is there; what failed is
                // this module's reading of the answer, which is [`Anchors::Failed`].
                return Anchors::Failed;
            };
            match lowest.get(path) {
                Some((held, _)) if *held <= stage => {}
                _ => {
                    lowest.insert(path.to_owned(), (stage, blob.to_owned()));
                }
            }
        }
    }

    // `canonical` sorts on the way out, so merging the chunks is safe in any order.
    Anchors::Computed(canonical(
        lowest
            .iter()
            .map(|(path, (_, blob))| (path.as_str(), blob.as_str())),
    ))
}

/// Why the `ls-files` above did not answer: because there is no repository, or because git would
/// not.
async fn why_not(root: &Path) -> Anchors {
    let argv: Vec<&OsStr> = ["rev-parse", "--git-dir"].iter().map(OsStr::new).collect();
    match run_git(root, &argv, LS_FILES_TIMEOUT).await {
        Ok(answer) if answer.succeeded() => Anchors::Failed,
        Ok(_) => Anchors::NoRepository,
        Err(reason) => {
            tracing::warn!(
                root = %root.display(),
                %reason,
                "git would not run at all, so whether this folder is a repository is unknown"
            );
            Anchors::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use std::process::Command;

    /// The instant every stamp below was made, in the shape `map_store::stamp` actually writes —
    /// `chrono::Utc::now().to_rfc3339()`, which spells the offset `+00:00` rather than `Z`.
    const STAMPED_AT: &str = "2026-08-26T08:00:00+00:00";

    /// Plausible git blob hashes, and one real one. `EMPTY_BLOB` is the sha1 git gives a file with
    /// no bytes in it, which is the only value that can put *a file whose content hashes to
    /// nothing* next to *no file at all* and ask whether this module tells them apart.
    const BLOB_A: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567";
    const BLOB_B: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const BLOB_C: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    fn stamp_of(verdict: Verdict, code_digest: Option<&str>, note: Option<&str>) -> Stamp {
        Stamp {
            decision_id: 7,
            verdict,
            stamped_at: STAMPED_AT.to_owned(),
            code_digest: code_digest.map(str::to_owned),
            note: note.map(str::to_owned),
        }
    }

    /// An anchor set in canonical form, built by hand from literal pairs.
    ///
    /// Named apart from the module's own [`digest`]: this one states an expectation and that one
    /// asks git.
    fn hand_digest(entries: &[(&str, &str)]) -> String {
        canonical(entries.iter().copied())
    }

    /// `STAMPED_AT` plus an offset. The only clock these tests have, because the module has none.
    fn at(offset: Duration) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(STAMPED_AT)
            .expect("the tests' own instant parses")
            .with_timezone(&Utc)
            + offset
    }

    fn settled(watch: Watch) -> Standing {
        Standing::Settled {
            stamped_at: STAMPED_AT.to_owned(),
            watch,
        }
    }

    /// A digest this reading computed, as [`Anchors`] carries it.
    fn computed(digest: &str) -> Anchors {
        Anchors::Computed(digest.to_owned())
    }

    /// A reading whose anchor set the map matched by section **number** alone.
    ///
    /// The default the tests below reach for, since number-only matching is the common case.
    fn guessing(current: &Anchors, named: usize) -> Anchoring<'_> {
        Anchoring {
            current,
            named,
            declared: false,
        }
    }

    /// A reading whose citation named the document as well as the section.
    fn certain(current: &Anchors, named: usize) -> Anchoring<'_> {
        Anchoring {
            current,
            named,
            declared: true,
        }
    }

    fn lapsed(why: Lapse) -> Standing {
        Standing::Lapsed {
            stamped_at: STAMPED_AT.to_owned(),
            why,
        }
    }

    /// Named apart from the module's own `moved`: this one builds the expectation, that one
    /// computes the answer, and a shared name would read as comparing a function with itself.
    fn moved_to(changed: &[&str], added: &[&str], gone: &[&str]) -> Lapse {
        let owned = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        Lapse::Moved {
            changed: owned(changed),
            added: owned(added),
            gone: owned(gone),
        }
    }

    /// The five standings always reconcile with the number of decisions.
    ///
    /// Over a generated mix, not one hand-built case: every verdict against every state of the
    /// stamped digest and of the current one, at several instants either side of the window.
    #[test]
    fn the_five_standings_always_add_up_to_every_decision() {
        let one = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);
        let two = hand_digest(&[
            ("core/src/map/join.rs", BLOB_B),
            ("core/src/http.rs", BLOB_C),
        ]);
        let three = hand_digest(&[("core/src/map/store.rs", BLOB_C)]);

        let digests = [None, Some(""), Some(one.as_str()), Some(two.as_str())];
        // Every state a reading can be in, including the two that used to be one value.
        let currents = [
            Anchors::Failed,
            Anchors::NoRepository,
            computed(""),
            computed(&one),
            computed(&two),
            computed(&three),
        ];
        let notes = [None, Some("falta migrar as páginas de pilar")];
        let verdicts = [Verdict::Settled, Verdict::Partial, Verdict::Withdrawn];
        let clocks = [
            Duration::zero(),
            Duration::seconds(1),
            NOTE_LIFETIME,
            NOTE_LIFETIME + Duration::seconds(1),
            Duration::days(4000),
        ];
        // Both sides of each distinction `Watch` exists for: a decision no readable module names
        // against one whose modules are real, and a citation that named its document against one
        // matched by number alone.
        let anchor_counts = [0, 2];
        let certainties = [false, true];

        let mut every = Vec::new();
        for current in &currents {
            for clock in clocks {
                for named in anchor_counts {
                    for declared in certainties {
                        let anchoring = Anchoring {
                            current,
                            named,
                            declared,
                        };
                        every.push(standing(None, anchoring, at(clock)));
                        for verdict in verdicts {
                            for stamped in digests {
                                for note in notes {
                                    let stamp = stamp_of(verdict, stamped, note);
                                    every.push(standing(Some(&stamp), anchoring, at(clock)));
                                }
                            }
                        }
                    }
                }
            }
        }

        let tally = counts(&every);
        assert_eq!(tally.decisions, every.len());
        assert_eq!(
            tally.settled + tally.partial + tally.never + tally.lapsed + tally.withdrawn,
            tally.decisions,
            "the five standings must cover every decision exactly once: {tally:?}"
        );

        // `unwatched` is derived, so this assertion is what makes it safe to publish.
        assert_eq!(
            tally.unwatched,
            tally.no_anchor + tally.untracked + tally.no_repository,
            "unwatched is exactly its three parts and nothing else: {tally:?}"
        );
        assert!(
            tally.unwatched + tally.guessed <= tally.settled,
            "every one of these is a green, so they cannot outnumber the greens: {tally:?}"
        );

        // A property nothing exercises is a property nobody proved. Each of the five standings, both
        // certainties a watched green can rest on, and all three silences have to actually occur in
        // the mix above or the assertions are vacuous.
        assert!(tally.never > 0, "{tally:?}");
        assert!(tally.settled > 0, "{tally:?}");
        assert!(tally.partial > 0, "{tally:?}");
        assert!(tally.lapsed > 0, "{tally:?}");
        assert!(tally.withdrawn > 0, "{tally:?}");
        assert!(tally.guessed > 0, "{tally:?}");
        assert!(tally.no_anchor > 0, "{tally:?}");
        assert!(tally.untracked > 0, "{tally:?}");
        assert!(tally.no_repository > 0, "{tally:?}");
    }

    #[test]
    fn a_settled_stamp_survives_its_anchors_being_unchanged() {
        let anchors = hand_digest(&[
            ("core/src/map/join.rs", BLOB_A),
            ("core/src/map/store.rs", BLOB_B),
        ]);
        let stamp = stamp_of(Verdict::Settled, Some(&anchors), None);

        // Eleven years on: time is not an input to this rule.
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&computed(&anchors), 2),
                at(Duration::days(4000))
            ),
            settled(Watch::Watched)
        );
    }

    #[test]
    fn a_settled_stamp_lapses_when_one_anchor_blob_changes_and_says_which() {
        let was = hand_digest(&[
            ("core/src/map/join.rs", BLOB_A),
            ("core/src/map/store.rs", BLOB_B),
        ]);
        let now = hand_digest(&[
            ("core/src/map/join.rs", BLOB_A),
            ("core/src/map/store.rs", BLOB_C),
        ]);
        let stamp = stamp_of(Verdict::Settled, Some(&was), None);

        // hash of it. Naming the one file that moved — and not the one that did not — is that
        // promise being kept.
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&computed(&now), 2),
                at(Duration::zero())
            ),
            lapsed(moved_to(&["core/src/map/store.rs"], &[], &[]))
        );
    }

    #[test]
    fn a_settled_stamp_lapses_when_an_anchor_appears_or_disappears() {
        let was = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);
        let grown = hand_digest(&[
            ("core/src/map/join.rs", BLOB_A),
            ("core/src/map/store.rs", BLOB_B),
        ]);
        let stamp = stamp_of(Verdict::Settled, Some(&was), None);

        // A new file citing the section is as much a change as an edit to an old one — arguably
        // more, because it is code nobody weighed when the stamp was made.
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&computed(&grown), 2),
                at(Duration::zero())
            ),
            lapsed(moved_to(&[], &["core/src/map/store.rs"], &[]))
        );

        let grown_stamp = stamp_of(Verdict::Settled, Some(&grown), None);
        assert_eq!(
            standing(
                Some(&grown_stamp),
                certain(&computed(&was), 2),
                at(Duration::zero())
            ),
            lapsed(moved_to(&[], &[], &["core/src/map/store.rs"]))
        );

        // read once a slug makes a module declare against it. The green was given over code that
        // did not exist, so it has to come back and ask.
        let unwatched = stamp_of(Verdict::Settled, Some(""), None);
        assert_eq!(
            standing(
                Some(&unwatched),
                certain(&computed(&was), 1),
                at(Duration::zero())
            ),
            lapsed(moved_to(&[], &["core/src/map/join.rs"], &[]))
        );
    }

    /// The three silences a green can stand on, told apart by the inputs that can tell them apart.
    ///
    /// None is a bug and none is hidden: a green with nothing to watch can be common, so each
    /// silence must say which one it is.
    #[test]
    fn a_green_with_nothing_to_watch_says_which_of_the_three_silences_it_is() {
        let stamp = stamp_of(Verdict::Settled, Some(""), None);
        let nothing = computed("");

        assert_eq!(
            standing(Some(&stamp), guessing(&nothing, 0), at(Duration::zero())),
            settled(Watch::NoAnchor)
        );
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&nothing, 0),
                at(Duration::days(4000))
            ),
            settled(Watch::NoAnchor),
            "nothing to watch means nothing time can do to it either"
        );

        // Named by decisions but gitignored (`AGENTS.md`, `CLAUDE.md`): git answers with silence.
        assert_eq!(
            standing(Some(&stamp), guessing(&nothing, 2), at(Duration::zero())),
            settled(Watch::Untracked)
        );
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&nothing, 2),
                at(Duration::days(4000))
            ),
            settled(Watch::Untracked)
        );

        // No repository at all: nothing can ever move, and `Watch::NoRepository` keeps it from
        // reading as one of the two defects above or as `Lapse::Unreadable`, whose advice is
        // *try again* when there is nothing to retry.
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&Anchors::NoRepository, 2),
                at(Duration::zero())
            ),
            settled(Watch::NoRepository)
        );

        // And a digest with anything in it is watched however many modules were named, because the
        // tracked half really does expire when it moves.
        let anchored = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);
        let half = stamp_of(Verdict::Settled, Some(&anchored), None);
        assert_eq!(
            standing(
                Some(&half),
                certain(&computed(&anchored), 2),
                at(Duration::zero())
            ),
            settled(Watch::Watched)
        );
    }

    /// A green that expires against files matched by section number alone says so.
    ///
    /// `Watch::Watched` and `Watch::Guessed` are the same stamp over the same files, expiring on
    /// the same event; only what the green claims differs.
    #[test]
    fn a_green_watching_files_matched_by_number_alone_says_it_is_a_guess() {
        let anchored = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);
        let stamp = stamp_of(Verdict::Settled, Some(&anchored), None);
        let current = computed(&anchored);

        assert_eq!(
            standing(Some(&stamp), guessing(&current, 1), at(Duration::zero())),
            settled(Watch::Guessed)
        );
        assert_eq!(
            standing(Some(&stamp), certain(&current, 1), at(Duration::zero())),
            settled(Watch::Watched),
            "the same stamp over the same file, once a citation names the document"
        );

        // The certainty changes what the green CLAIMS and never when it expires: both lapse on the
        // same move, and a guessed anchor that stops being a guess must not lapse for that reason
        // alone.
        let moved_on = computed(&hand_digest(&[("core/src/map/join.rs", BLOB_B)]));
        for anchoring in [guessing(&moved_on, 1), certain(&moved_on, 1)] {
            assert_eq!(
                standing(Some(&stamp), anchoring, at(Duration::zero())),
                lapsed(moved_to(&["core/src/map/join.rs"], &[], &[]))
            );
        }

        // And the silences are silent whichever way the citation went: there is no such thing as a
        // certainly-absent anchor.
        let nothing = computed("");
        for anchoring in [guessing(&nothing, 0), certain(&nothing, 0)] {
            assert_eq!(
                standing(
                    Some(&stamp_of(Verdict::Settled, Some(""), None)),
                    anchoring,
                    at(Duration::zero())
                ),
                settled(Watch::NoAnchor)
            );
        }
    }

    #[test]
    fn a_settled_stamp_that_cannot_be_compared_says_so_rather_than_guessing_either_way() {
        let anchors = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);

        // Git is there and would not answer. Unchanged would be a green nobody checked; moved would
        // nag over nothing; *I could not look* is the only one of the three that is true.
        let stamp = stamp_of(Verdict::Settled, Some(&anchors), None);
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&Anchors::Failed, 1),
                at(Duration::zero())
            ),
            lapsed(Lapse::Unreadable)
        );

        // A stamp that WAS anchored, in a folder that is no longer a repository. Not
        // `Watch::NoRepository`: that is for a stamp made when there was nothing to watch, and
        // saying it here would silently promote a green that used to expire into one that never
        // will. The stamped digest decides.
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&Anchors::NoRepository, 1),
                at(Duration::zero())
            ),
            lapsed(Lapse::Unreadable)
        );

        // The same answer when the stamp holds no digest. The table's CHECK refuses such a row, but
        // reading it as a green with nothing to watch would promote a transient *git was
        // unreadable* to a permanent *there is nothing to watch*.
        let undigested = stamp_of(Verdict::Settled, None, None);
        assert_eq!(
            standing(
                Some(&undigested),
                certain(&computed(&anchors), 1),
                at(Duration::zero())
            ),
            lapsed(Lapse::Unreadable)
        );

        // The anchor count is deliberately zero, which would otherwise say `Watch::NoAnchor`: a
        // failed digest outranks it, because *I could not look* is a fact about this instant and
        // *there is nothing to watch* is a claim about the decision.
        let unwatched = stamp_of(Verdict::Settled, Some(""), None);
        assert_eq!(
            standing(
                Some(&unwatched),
                guessing(&Anchors::Failed, 0),
                at(Duration::zero())
            ),
            lapsed(Lapse::Unreadable)
        );
    }

    #[test]
    fn an_amber_stamp_ignores_its_anchors_moving_entirely() {
        // moving teaches you nothing. Only the note rots.
        let note = "falta migrar as páginas de pilar";
        let was = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);
        let stamp = stamp_of(Verdict::Partial, Some(&was), Some(note));
        let amber = Standing::Partial {
            stamped_at: STAMPED_AT.to_owned(),
            note: note.to_owned(),
        };

        let elsewhere = hand_digest(&[("sidecars/web/main.go", BLOB_C)]);
        // Every state a reading can be in, including the two that are not failures at all: amber
        // never looks at any of them.
        for current in [
            computed(&elsewhere),
            computed(""),
            Anchors::Failed,
            Anchors::NoRepository,
        ] {
            assert_eq!(
                standing(Some(&stamp), guessing(&current, 1), at(Duration::zero())),
                amber,
                "{current:?}"
            );
        }
    }

    #[test]
    fn an_amber_stamp_lapses_on_the_day_after_its_window_and_not_before() {
        let note = "falta migrar as páginas de pilar";
        let stamp = stamp_of(Verdict::Partial, None, Some(note));
        let amber = Standing::Partial {
            stamped_at: STAMPED_AT.to_owned(),
            note: note.to_owned(),
        };
        let stale = lapsed(Lapse::Stale {
            note: note.to_owned(),
        });

        // Both sides of the boundary, because an off-by-one here nags a day early forever, and the
        // window is stated against the constant so the two cannot drift apart.
        let unread = Anchors::Failed;
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&unread, 1),
                at(NOTE_LIFETIME - Duration::seconds(1))
            ),
            amber
        );
        assert_eq!(
            standing(Some(&stamp), guessing(&unread, 1), at(NOTE_LIFETIME)),
            amber
        );
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&unread, 1),
                at(NOTE_LIFETIME + Duration::seconds(1))
            ),
            stale
        );
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&unread, 1),
                at(NOTE_LIFETIME + Duration::days(1))
            ),
            stale
        );

        // The number is argued in `NOTE_LIFETIME`'s doc comment, and it is written down twice on
        // purpose: changing it is changing the feature, not tuning a knob, so it should cost a
        // failing test and a reader who goes and reads the argument.
        assert_eq!(NOTE_LIFETIME.num_days(), 30);
    }

    #[test]
    fn a_withdrawal_never_lapses_however_far_the_clock_or_the_code_moves() {
        let note = Some("o §4 vai ser reescrito");
        let was = hand_digest(&[("core/src/map/join.rs", BLOB_A)]);
        let stamp = stamp_of(Verdict::Withdrawn, Some(&was), note);
        let withdrawn = Standing::Withdrawn {
            stamped_at: STAMPED_AT.to_owned(),
            note: note.map(str::to_owned),
        };

        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&computed(&was), 1),
                at(Duration::zero())
            ),
            withdrawn
        );
        assert_eq!(
            standing(
                Some(&stamp),
                guessing(&computed(&hand_digest(&[("core/src/http.rs", BLOB_C)])), 1),
                at(Duration::days(4000))
            ),
            withdrawn
        );
        for current in [Anchors::Failed, Anchors::NoRepository] {
            assert_eq!(
                standing(
                    Some(&stamp),
                    guessing(&current, 1),
                    at(Duration::days(4000))
                ),
                withdrawn,
                "{current:?}"
            );
        }

        // The one that has to hold for the third verdict to mean anything: it waits for the
        // document, and nothing this module can measure is allowed to move it.
        let bare = stamp_of(Verdict::Withdrawn, None, None);
        assert_eq!(
            standing(
                Some(&bare),
                guessing(&Anchors::Failed, 0),
                at(Duration::days(4000))
            ),
            Standing::Withdrawn {
                stamped_at: STAMPED_AT.to_owned(),
                note: None,
            }
        );
    }

    #[test]
    fn the_digest_of_no_files_is_not_the_digest_of_a_file_that_hashes_to_nothing() {
        // `''` means *no anchor*, and it must never collide with *an anchor whose content is
        // empty*. If it did, a decision anchored to one empty file would carry a green with nothing
        // to watch, and one that never comes back to ask.
        let nothing = canonical(std::iter::empty());
        let empty_file = hand_digest(&[("core/src/placeholder.rs", EMPTY_BLOB)]);

        assert_eq!(nothing, "");
        assert_ne!(empty_file, nothing);

        let stamp = stamp_of(Verdict::Settled, Some(&nothing), None);
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&computed(&empty_file), 1),
                at(Duration::zero())
            ),
            lapsed(moved_to(&[], &["core/src/placeholder.rs"], &[]))
        );
        assert_eq!(
            standing(
                Some(&stamp_of(Verdict::Settled, Some(&empty_file), None)),
                certain(&computed(&empty_file), 1),
                at(Duration::zero())
            ),
            settled(Watch::Watched)
        );
    }

    #[test]
    fn the_digest_is_stable_under_the_order_the_paths_arrive_in() {
        // Sorted by path, so the same anchor set stamped twice compares equal. Without it a stamp
        // lapses because a directory walk came back in a different order — a false alarm, and false
        // alarms cost exactly the trust this feature is trying to build.
        let entries = [
            ("core/src/map/store.rs", BLOB_B),
            ("core/src/http.rs", BLOB_C),
            ("core/src/map/join.rs", BLOB_A),
        ];
        let forwards = canonical(entries.iter().copied());
        let backwards = canonical(entries.iter().rev().copied());

        assert_eq!(forwards, backwards);
        assert_eq!(
            forwards,
            format!(
                "{BLOB_C} core/src/http.rs\n{BLOB_A} core/src/map/join.rs\n{BLOB_B} core/src/map/store.rs"
            )
        );

        let stamp = stamp_of(Verdict::Settled, Some(&forwards), None);
        assert_eq!(
            standing(
                Some(&stamp),
                certain(&computed(&backwards), 3),
                at(Duration::zero())
            ),
            settled(Watch::Watched)
        );
    }

    #[test]
    fn the_canonical_form_and_its_parse_are_inverses() {
        // The pair must round-trip or a stamp compares unequal to the anchor set it was made from.
        // The path with a space is the case the field order exists for: the hash is fixed-width
        // and first, so everything after the first space is the path and no quoting is needed.
        let entries = [
            ("shell/src/project/Modo Mapa.tsx", BLOB_A),
            ("core/src/map/join.rs", BLOB_B),
        ];
        let text = canonical(entries.iter().copied());
        let read = parse(&text);

        assert_eq!(read.len(), 2);
        assert_eq!(
            read.get("shell/src/project/Modo Mapa.tsx")
                .map(String::as_str),
            Some(BLOB_A)
        );
        assert_eq!(
            canonical(
                read.iter()
                    .map(|(path, blob)| (path.as_str(), blob.as_str()))
            ),
            text
        );

        // The empty digest is a real value and not a missing one: *computed, and there is nothing
        // to watch*.
        assert!(parse("").is_empty());
    }

    /// A directory in the **system** temp folder, deleted when it drops.
    ///
    /// Not `git_exec::space_free_tempdir`, which builds its directory under this checkout: a folder
    /// inside the checkout is inside a git repository, which would defeat the not-a-repository test.
    fn scratch(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir()
            .expect("create a temporary directory")
    }

    /// A git command isolated from the machine it runs on: no system or global config (no
    /// `fsmonitor`, hooks, `gc` or template directory of whoever runs the suite), a fixed identity
    /// and commit date from the environment, so the fixture needs no `git config` spawns and two
    /// runs make the same commit ids.
    fn isolated_git(dir: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "gc.auto=0",
                "-c",
                "commit.gpgsign=false",
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-gitconfig"))
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@x")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@x")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        command
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let status = isolated_git(dir)
            .args(args)
            .status()
            .expect("git should start");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// What one git command printed, for the assertions that check this module's answer against a
    /// **second, independent** computation of the same hash rather than against its own output.
    fn git_says(dir: &Path, args: &[&str]) -> String {
        let output = isolated_git(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// An empty repository with a deterministic identity and no line-ending rewriting.
    ///
    /// `core.autocrlf false`, as in `git_exec::initialize_repo`: it is `true` in the system config
    /// of a default Windows install, which would change the blob hash of a file.
    fn repository(prefix: &str) -> tempfile::TempDir {
        let dir = scratch(prefix);
        git_in(dir.path(), &["init", "-q"]);
        // The repository-local config, written directly: three `git config` spawns saved per fixture,
        // and the digest under test (which runs git with the ambient environment) still sees it.
        let config = dir.path().join(".git").join("config");
        let mut text = std::fs::read_to_string(&config).expect("read the new repository's config");
        text.push_str("[user]\n\temail = test@x\n\tname = test\n[core]\n\tautocrlf = false\n");
        std::fs::write(&config, text).expect("write the repository's config");
        dir
    }

    fn write(root: &Path, path: &str, contents: &str) {
        let file = root.join(path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("create the file's directory");
        }
        std::fs::write(file, contents).expect("write the file");
    }

    fn commit(root: &Path, message: &str) {
        git_in(root, &["add", "-A"]);
        git_in(root, &["commit", "-q", "-m", message]);
    }

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    /// The digest git computed, for the tests whose subject is the text rather than the failure.
    ///
    /// It panics on either failure rather than returning an `Option`, so a fixture that silently
    /// stopped being a repository fails loudly instead of reading as an empty anchor set.
    async fn digest_text(root: &Path, paths: &[String]) -> String {
        match digest(root, paths).await {
            Anchors::Computed(text) => text,
            other => panic!("a repository can be read, and this one answered {other:?}"),
        }
    }

    /// A directory name and file count that put the argument list just over the ceiling: 500 paths
    /// of 81 characters is about 42 000 characters against [`COMMAND_LINE_CEILING`]'s 32 767, which
    /// forces exactly two chunks, enough to test the merge.
    const CHUNKED_DIR: &str = "anchors/a-directory-name-long-enough-to-make-one-command-line-hurt";
    const CHUNKED_FILES: usize = 500;

    /// A repository holding more anchor paths than one `git ls-files` can be handed.
    fn many_anchors(prefix: &str) -> (tempfile::TempDir, Vec<String>) {
        let repo = repository(prefix);
        let paths: Vec<String> = (0..CHUNKED_FILES)
            .map(|which| format!("{CHUNKED_DIR}/anchor-{which:04}.rs"))
            .collect();
        for (which, path) in paths.iter().enumerate() {
            write(repo.path(), path, &format!("//! §7 — anchor {which}\n"));
        }
        commit(repo.path(), "many anchors");
        (repo, paths)
    }

    #[tokio::test]
    async fn the_digest_names_every_anchor_and_its_blob() {
        let repo = repository("nucleos-digest-anchors-");
        let root = repo.path();
        write(root, "core/src/map/join.rs", "//! §7 junction\n");
        write(root, "core/src/map/store.rs", "//! §7 rows\n");
        write(root, "core/src/unrelated.rs", "//! nothing to do with it\n");
        commit(root, "seed");

        let anchors = owned(&["core/src/map/join.rs", "core/src/map/store.rs"]);
        let text = digest_text(root, &anchors).await;
        let read = parse(&text);

        // Checked against a SECOND computation of the same hash rather than against a sha copied out
        // of this function's own output: `git hash-object` hashes the bytes on disk and `ls-files -s`
        // reports what the index holds, and the two agreeing is what says the digest names the file
        // it claims to rather than merely being stable.
        assert_eq!(read.len(), 2, "{text}");
        for anchor in &anchors {
            assert_eq!(
                read.get(anchor).map(String::as_str),
                Some(git_says(root, &["hash-object", anchor]).as_str()),
                "{anchor} in {text}"
            );
        }

        // The pathspec is a scope and not a suggestion. A digest that quietly carried every file in
        // the repository would satisfy every assertion above and lapse on the next commit to
        // anything at all.
        assert!(!read.contains_key("core/src/unrelated.rs"), "{text}");
    }

    #[tokio::test]
    async fn an_empty_anchor_list_never_calls_git_and_is_not_the_whole_repository() {
        let repo = repository("nucleos-digest-empty-");
        let root = repo.path();
        write(root, "a.rs", "//! one\n");
        write(root, "b.rs", "//! two\n");
        commit(root, "seed");

        // `git ls-files -s -z --` with nothing after the `--` lists the WHOLE repository (two
        // entries here). A decision with no anchor would be fingerprinted against every file and
        // lapse on the next commit to any of them.
        assert_eq!(git_says(root, &["ls-files"]).lines().count(), 2);
        assert_eq!(digest(root, &[]).await, computed(""));

        // Proof git was never asked: a non-repository is the one input that makes a git call
        // fail, yet the answer is still `Computed("")` rather than `NoRepository`. If the empty
        // list ever reaches the spawn, this line turns red.
        let outside = scratch("nucleos-digest-empty-outside-");
        assert_eq!(digest(outside.path(), &[]).await, computed(""));
    }

    /// An untracked anchor contributes no entry at all; the absence is the answer.
    ///
    /// A placeholder (an all-zero sha, or the on-disk hash) would claim git had seen the file, so
    /// the stamp would compare against something that never existed in the index.
    #[tokio::test]
    async fn a_path_git_does_not_track_is_absent_rather_than_guessed_at() {
        let repo = repository("nucleos-digest-untracked-");
        let root = repo.path();
        write(root, "tracked.rs", "//! §7 committed\n");
        commit(root, "seed");
        write(root, "untracked.rs", "//! §7 written and never staged\n");

        let text = digest_text(root, &owned(&["tracked.rs", "untracked.rs"])).await;
        let read = parse(&text);
        assert_eq!(read.len(), 1, "{text}");
        assert!(read.contains_key("tracked.rs"), "{text}");
        assert!(!read.contains_key("untracked.rs"), "{text}");

        // A path that does not exist on disk at all is the same fact from the other side, and git
        // says so the same way: exit 0 and no record. It is NOT an error, so it must not become one.
        assert_eq!(
            digest(root, &owned(&["tracked.rs", "never/existed.rs"])).await,
            computed(&text)
        );

        // A decision anchored to nothing git tracks: `Computed("")`, which is *computed, and there
        // is nothing to watch*, and is a different answer from both failures. Collapsing any of the
        // three is the bug the whole enum exists to prevent.
        assert_eq!(digest(root, &owned(&["untracked.rs"])).await, computed(""));
    }

    #[tokio::test]
    async fn a_folder_that_is_not_a_repository_says_so_rather_than_reporting_a_failure() {
        // Every wrong answer here is quiet. `Computed("")` would say *nothing to watch*, and mint a
        // green over anchors nobody checked if a repository ever appeared; `Failed` would say
        // *retry* about a fact that can never change.
        let outside = scratch("nucleos-digest-not-a-repo-");
        write(outside.path(), "core/src/map/join.rs", "//! §7\n");
        let anchors = owned(&["core/src/map/join.rs"]);

        assert_eq!(
            digest(outside.path(), &anchors).await,
            Anchors::NoRepository
        );

        // And a root that is not there at all, which is how a project folder somebody moved arrives.
        // git starts, fails to change directory and exits 128, so the probe answers the same way —
        // there is no repository reachable at that path, which is true. The map route never meets
        // this case: the structure walk answers 404 for a missing folder long before the digest.
        assert_eq!(
            digest(&outside.path().join("gone"), &anchors).await,
            Anchors::NoRepository
        );
    }

    /// A repository that is there and will not answer is not a folder that has no repository.
    ///
    /// The fixture is a real corrupt index: `git ls-files -s` exits 128 with *index file smaller
    /// than expected* while `rev-parse --git-dir`, the probe, does not read the index and succeeds.
    #[tokio::test]
    async fn a_repository_whose_index_will_not_read_is_a_failure_and_not_a_missing_repository() {
        let repo = repository("nucleos-digest-broken-index-");
        let root = repo.path();
        write(root, "a.rs", "//! §7\n");
        commit(root, "seed");
        let anchors = owned(&["a.rs"]);
        assert_eq!(
            digest(root, &anchors).await,
            computed(&digest_text(root, &anchors).await)
        );

        std::fs::write(root.join(".git/index"), "not an index").expect("overwrite the index");

        // The fixture has to actually break the call it names, or the test is vacuous — and it has
        // to leave the probe working, or it is testing the wrong branch.
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["ls-files", "-s"])
                .status()
                .expect("git should start")
                .success(),
            "the corrupt index must actually stop `ls-files`"
        );
        assert_eq!(git_says(root, &["rev-parse", "--git-dir"]), ".git");

        assert_eq!(digest(root, &anchors).await, Anchors::Failed);
    }

    #[tokio::test]
    async fn an_anchor_list_far_longer_than_a_command_line_still_gets_one_digest() {
        let (repo, paths) = many_anchors("nucleos-digest-chunked-");
        let root = repo.path();

        // The fixture has to actually be over the ceiling, or this test quietly stops testing what
        // it names the day somebody shortens the directory name. Asserted against the same measured
        // constant the implementation chunks by, so the two cannot drift apart in silence.
        let argv: usize = paths.iter().map(|path| argv_cost(path)).sum();
        assert!(
            argv > COMMAND_LINE_CEILING,
            "the fixture fits in one command line at {argv} characters, so it exercises nothing"
        );
        assert!(chunked(root, &paths).len() > 1, "one chunk is not a merge");

        let text = digest_text(root, &paths).await;
        let read = parse(&text);

        // Every one of them, and not merely the right count: a chunk silently lost would be a stamp
        // that lapses reporting hundreds of files gone.
        assert_eq!(read.len(), paths.len(), "{} of {}", read.len(), paths.len());
        for path in &paths {
            assert!(read.contains_key(path), "{path} is missing from the digest");
        }

        // One from each end, checked against a second computation, so this is a digest and not a
        // list of paths with something plausible beside them.
        for path in [&paths[0], &paths[CHUNKED_FILES - 1]] {
            assert_eq!(
                read.get(path).map(String::as_str),
                Some(git_says(root, &["hash-object", path]).as_str()),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn the_result_is_path_sorted_however_the_chunks_came_back() {
        let (repo, mut paths) = many_anchors("nucleos-digest-sorted-");
        let root = repo.path();
        paths.reverse();
        assert!(
            chunked(root, &paths).len() > 1,
            "the merge across chunks is the point of this test"
        );

        let text = digest_text(root, &paths).await;
        let named: Vec<&str> = text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(_, path)| path)
            .collect();
        let mut sorted = named.clone();
        sorted.sort_unstable();
        assert_eq!(named.len(), CHUNKED_FILES);
        assert_eq!(named, sorted, "the digest must come out path-sorted");

        // The same anchor set handed over the other way round must be the same text, byte for byte.
        // A digest that depended on the order a caller happened to assemble its paths in would lapse
        // a stamp over nothing — and a false alarm costs exactly the trust this feature is trying to
        // earn.
        paths.reverse();
        assert_eq!(digest(root, &paths).await, computed(&text));
    }

    #[tokio::test]
    async fn an_anchor_in_an_unresolved_merge_reports_the_state_both_sides_started_from() {
        // `git ls-files -s` prints three records (stages 1, 2, 3, no stage 0) for a path in an
        // unresolved merge; `canonical` leaves de-duplication to the caller, since collapsing to
        // whichever arrived last would depend on git's output order.
        let repo = repository("nucleos-digest-conflict-");
        let root = repo.path();
        write(root, "a.rs", "//! §7 as both branches found it\n");
        write(root, "b.rs", "//! §7 untouched by either\n");
        commit(root, "base");
        let base_blob = git_says(root, &["rev-parse", "HEAD:a.rs"]);

        git_in(root, &["checkout", "-q", "-b", "theirs"]);
        write(root, "a.rs", "//! §7 their edit\n");
        commit(root, "theirs");
        git_in(root, &["checkout", "-q", "-"]);
        write(root, "a.rs", "//! §7 our edit\n");
        commit(root, "ours");

        // Expected to fail, so it goes through `Command` directly rather than `git_in`, which
        // asserts success — and the failure is asserted, because a fixture that quietly merged
        // cleanly would leave this test green and vacuous.
        let merge = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["merge", "theirs"])
            .output()
            .expect("git should start");
        assert!(
            !merge.status.success(),
            "the fixture must actually conflict"
        );

        let text = digest_text(root, &owned(&["a.rs", "b.rs"])).await;
        let read = parse(&text);

        assert_eq!(
            read.len(),
            2,
            "one entry per path, not one per stage: {text}"
        );
        assert_eq!(
            read.get("a.rs").map(String::as_str),
            Some(base_blob.as_str())
        );
        assert_eq!(
            read.get("b.rs").map(String::as_str),
            Some(git_says(root, &["hash-object", "b.rs"]).as_str())
        );
    }

    #[test]
    fn a_record_git_did_not_print_is_refused_rather_than_half_read() {
        // The shape, so the parse is pinned to what git actually emits and not to what this module
        // hopes it does. Copied from a live run against this repository.
        assert_eq!(
            ls_files_entry(
                "100644 c7af70690e31a98812b6f83ec58d77be288e0440 0\tcore/src/map/join.rs"
            ),
            Some((
                0,
                "c7af70690e31a98812b6f83ec58d77be288e0440",
                "core/src/map/join.rs"
            ))
        );

        // A path with a space in it survives, because the tab is what separates the fields and a
        // space is only ever inside the path.
        assert_eq!(
            ls_files_entry(
                "100644 0a1b2c3d4e5f60718293a4b5c6d7e8f901234567 2\tshell/src/Modo Mapa.tsx"
            )
            .map(|(stage, _, path)| (stage, path)),
            Some((2, "shell/src/Modo Mapa.tsx"))
        );

        // And the four ways a record is not one. Each returns `None`, which the caller turns into
        // `None` for the whole digest rather than into a digest with a hole in it.
        assert_eq!(ls_files_entry("100644 abc 0 core/src/map/join.rs"), None);
        assert_eq!(ls_files_entry("100644 abc\tcore/src/map/join.rs"), None);
        assert_eq!(ls_files_entry("100644 abc x\tcore/src/map/join.rs"), None);
        assert_eq!(ls_files_entry("100644 abc 0\t"), None);

        // The one `-z` let back in, and the reason this guard exists: a path holding a newline parses
        // perfectly and would then split `canonical`'s output into two lines, desynchronising every
        // entry after it. Windows cannot make such a filename; a Linux project can.
        assert_eq!(ls_files_entry("100644 abc 0\tcore/src/two\nlines.rs"), None);
        assert_eq!(ls_files_entry("100644 abc 0\tcore/src/carriage\r.rs"), None);
    }
}
