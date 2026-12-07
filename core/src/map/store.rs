//! §spec mapa-do-projeto
//!
//! Where the intention layer's rows live.
//!
//! Separate from `map/intent.rs`, which knows no SQL, so the prompt and parse can be tested
//! without a database and this without a model. It holds the SQL of `map_decisions`, `map_stamps`,
//! `map_triage` and `map_anchors`, kept out of `http.rs`.
//!
//! **Three axes, never flattened into one state.** A decision carries what the code says about it
//! (`map_join`), what its owner said (`map_stamps`) and what the triager thought (`map_triage`).
//! Each reader answers about one axis and the caller pairs them, so [`stamps`] and [`judgements`]
//! are two functions returning two shapes.

use crate::chats::Brain;
use crate::map::intent::{Extracted, Kind};
use crate::map::stamp::Verdict;
use crate::map::triage::Judgement;
use serde::{Deserialize, Serialize};

/// A decision as it sits in the table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub id: i64,
    pub spec_slug: String,
    pub section: String,
    pub ordinal: i64,
    pub text: String,
    pub kind: Kind,
    pub brain: String,
    pub extracted_at: String,
    pub approved_at: Option<String>,
}

/// Write one extraction's worth of proposals, all unapproved, and retire the pile the last
/// extraction of this spec left unread.
///
/// One timestamp covers the batch: `UNIQUE (project_id, spec_slug, ordinal, extracted_at)` uses it
/// to keep two extractions of one spec from colliding on ordinal.
///
/// **It retires only what is still pending** (`approved_at IS NULL AND retired_at IS NULL`).
/// Approval is the owner's act and a model must not take it back, and `map_stamps` and
/// `map_triage` point at approved rows without cascading, so retiring one would erase a verdict.
/// Re-extracting after approving can therefore leave two live copies of a line: the extract route
/// must tell the owner, and this function must not choose silently.
pub async fn record(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    spec_slug: &str,
    brain: Brain,
    decisions: &[Extracted],
) -> sqlx::Result<usize> {
    let now = chrono::Utc::now().to_rfc3339();

    // One `UPDATE` before the loop and inside this function, so the retirement cannot drift from
    // the write it guards. Scoped to one spec of one project: another document's pending pile is
    // unaffected by this one being re-read.
    sqlx::query(
        "UPDATE map_decisions SET retired_at = ?
          WHERE project_id = ? AND spec_slug = ?
            AND approved_at IS NULL AND retired_at IS NULL",
    )
    .bind(&now)
    .bind(project_id)
    .bind(spec_slug)
    .execute(pool)
    .await?;

    let mut written = 0;
    for row in decisions {
        sqlx::query(
            "INSERT INTO map_decisions
               (project_id, spec_slug, section, ordinal, text, kind, brain, extracted_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(spec_slug)
        .bind(&row.section)
        .bind(row.ordinal)
        .bind(&row.text)
        .bind(row.kind.as_str())
        .bind(brain.as_str())
        .bind(&now)
        .execute(pool)
        .await?;
        written += 1;
    }
    Ok(written)
}

/// The columns every read of this table selects, named rather than written out at the binding.
///
/// Six of the nine are `TEXT` in one tuple, so a `SELECT` that reordered two of them would still
/// typecheck and the mistake would surface as a decision whose section is somehow the name of a
/// brain. This alias and the `SELECT`s below are one thing written several times; change them
/// together.
type DecisionRow = (
    i64,
    String,
    String,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
);

/// The single place a row becomes a [`Decision`].
///
/// `None` for a `kind` the CHECK should have refused. Dropped rather than defaulted: the same
/// argument `Kind::from_wire` makes, and a row that reaches here unreadable is a row nobody can act
/// on either way.
///
/// `approved_at` is read off the row, not assumed `None`: a caller filtering on it (the junction
/// is built from approved decisions) would otherwise get an empty map for every project.
fn from_row(
    (id, spec_slug, section, ordinal, text, kind, brain, extracted_at, approved_at): DecisionRow,
) -> Option<Decision> {
    Some(Decision {
        id,
        spec_slug,
        section,
        ordinal,
        text,
        kind: Kind::from_wire(&kind)?,
        brain,
        extracted_at,
        approved_at,
    })
}

/// What is waiting for the owner in this project.
///
/// Not approved, not retired, oldest extraction first — a pile read in the order it arrived is a
/// pile that ends, and one ordered by anything else is a pile that never does.
pub async fn pending(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<Vec<Decision>> {
    let rows = sqlx::query_as::<_, DecisionRow>(
        "SELECT id, spec_slug, section, ordinal, text, kind, brain, extracted_at, approved_at
           FROM map_decisions
          WHERE project_id = ? AND approved_at IS NULL AND retired_at IS NULL
          ORDER BY extracted_at, spec_slug, ordinal",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().filter_map(from_row).collect())
}

/// What the owner said yes to, in this project.
///
/// The mirror of [`pending`], and the two must never become one query with a flag: an extraction
/// nobody has approved is a pile apart, counted apart from the real decisions.
///
/// `retired_at IS NULL` excludes exactly one thing: a line the owner rejected when it was proposed.
/// **A withdrawn decision stays here**: `Verdict::Withdrawn` keeps `approved_at` set and
/// `retired_at` NULL, so the map goes on showing a document that claims something its owner
/// abandoned instead of letting it disappear in silence. [`stamps`] repeats this filter so the
/// two readers cannot disagree.
///
/// Ordered `spec_slug, ordinal, id`: `(spec_slug, ordinal)` alone is not a total order, since two
/// extractions of one spec can both hold ordinal 1 and both be approved, and the map must not
/// change shape between two reads.
pub async fn approved(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<Vec<Decision>> {
    let rows = sqlx::query_as::<_, DecisionRow>(
        "SELECT id, spec_slug, section, ordinal, text, kind, brain, extracted_at, approved_at
           FROM map_decisions
          WHERE project_id = ? AND approved_at IS NOT NULL AND retired_at IS NULL
          ORDER BY spec_slug, ordinal, id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().filter_map(from_row).collect())
}

/// Every document this project has decided anything about, whatever is on disk today.
///
/// **The table, not the filesystem, is the register of a project's documents.** `specs_in` answers
/// which files are in the spec folders now; a renamed file keeps its old slug on every approved
/// decision, so a slug list read off the disk would stop telling documents apart. The folder can
/// only add to this list.
///
/// Every row counts, rejected ones too: `evidence` uses the list to refuse a citation naming
/// another document, which wants the widest true list.
pub async fn slugs(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT spec_slug FROM map_decisions WHERE project_id = ? ORDER BY spec_slug",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(|(slug,)| slug).collect())
}

/// The owner's answer to one line, and whether it landed on anything.
///
/// Approving stamps `approved_at`; rejecting stamps `retired_at`, which is what stops the line
/// being proposed for that spec again and is the only record that somebody looked and said no.
///
/// `project_id` is in the `WHERE`, not checked by the caller: the id is a global integer, so the
/// project is all that separates one owner from another's pile. `false` means no row changed (a
/// wrong project, a missing id, or a line already answered), and none of those is a daemon failure.
///
/// `AssertSqlSafe` because `column` is chosen at runtime; it comes only from the `bool`, so it is
/// always one of the two literals. If it ever comes from outside, the queries must separate.
pub async fn decide(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    id: i64,
    approved: bool,
) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let column = if approved {
        "approved_at"
    } else {
        "retired_at"
    };
    let result = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE map_decisions SET {column} = ?
          WHERE id = ? AND project_id = ? AND approved_at IS NULL AND retired_at IS NULL"
    )))
    .bind(&now)
    .bind(id)
    .bind(project_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// One stamp, as it sits in the table.
///
/// No `id` and no `project_id`, deliberately: the current state is the last row so nothing
/// addresses one stamp, and the project is a fact about the decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stamp {
    pub decision_id: i64,
    pub verdict: Verdict,
    pub stamped_at: String,
    /// The anchor code as it stood when this was written, in `map_stamp`'s canonical form.
    ///
    /// Three states, and flattening any two of them is the bug this field exists to prevent.
    /// `None` is *git would not answer* (transient); `Some("")` is *computed, nothing to watch*
    /// (permanent, including a project with no repository); `Some(text)` is the digest. An
    /// `unwrap_or_default()` downstream would turn the first into the second and mint a green
    /// that never expires. Which silence a `Some("")` came from is re-derived on every read, not
    /// stored.
    pub code_digest: Option<String>,
    pub note: Option<String>,
}

/// Append one stamp, and say whether it landed on anything.
///
/// **Never an UPDATE**: re-stamping appends a row, because replacing one would erase the evidence
/// that this decision had once been settled.
///
/// The ownership check is inside the `INSERT ... SELECT`, so a stamp for a decision that is
/// another project's, still pending or retired cannot be constructed. `false` means no row was
/// written; an `Err` is the table refusing the row (a bug in the caller), and is not flattened
/// into `false`.
///
/// `code_digest` is `None` only when git would not answer, and `Some("")` when the anchor set was
/// empty. The table refuses `None` for `settled`, the only verdict the code moving can falsify:
/// a caller with no digest for a green must fail the request (`503`, this machine is unable)
/// rather than store a stamp nothing will expire.
pub async fn stamp(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    decision_id: i64,
    verdict: Verdict,
    code_digest: Option<&str>,
    note: Option<&str>,
) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let result = sqlx::query(
        "INSERT INTO map_stamps (decision_id, verdict, stamped_at, code_digest, note)
         SELECT id, ?, ?, ?, ? FROM map_decisions
          WHERE id = ? AND project_id = ? AND approved_at IS NOT NULL AND retired_at IS NULL",
    )
    .bind(verdict.as_str())
    .bind(&now)
    .bind(code_digest)
    .bind(note)
    .bind(decision_id)
    .bind(project_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The columns every read of `map_stamps` selects, named once for the reason [`DecisionRow`] gives:
/// the verdict and the timestamp are both `String` and the digest and the note are both
/// `Option<String>`, so a `SELECT` that swapped either pair would still typecheck and would surface
/// as a verdict that is somehow an instant, or a note that is somehow a list of blob hashes.
type StampRow = (i64, String, String, Option<String>, Option<String>);

/// The single place a row becomes a [`Stamp`].
///
/// `None` for a verdict this module cannot read, which drops the stamp and so leaves the decision
/// among the ones nobody has looked at. Unreachable while the `CHECK` in `0124` stands, and
/// written anyway because defaulting would put a sentence in the owner's mouth.
fn stamp_from_row(
    (decision_id, verdict, stamped_at, code_digest, note): StampRow,
) -> Option<Stamp> {
    Some(Stamp {
        decision_id,
        verdict: Verdict::from_wire(&verdict)?,
        stamped_at,
        code_digest,
        note,
    })
}

/// The current verdict on each of one project's approved decisions.
///
/// One row per decision at most, and decisions nobody has stamped are simply absent, so the
/// caller pairs this against [`approved`] and counts what is missing.
///
/// The `JOIN` is load-bearing: `map_stamps` has no `project_id`, so it reaches one only through
/// its decision. The `approved_at`/`retired_at` filter repeats [`approved`]'s verbatim so the two
/// readers reconcile.
///
/// The subquery picks a row id, not a maximum timestamp: `stamped_at` is a clock, two stamps can
/// share an instant, and `id DESC` breaks the tie on insertion order.
pub async fn stamps(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<Vec<Stamp>> {
    let rows = sqlx::query_as::<_, StampRow>(
        "SELECT s.decision_id, s.verdict, s.stamped_at, s.code_digest, s.note
           FROM map_stamps s
           JOIN map_decisions d ON d.id = s.decision_id
          WHERE d.project_id = ?
            AND d.approved_at IS NOT NULL
            AND d.retired_at IS NULL
            AND s.id = (SELECT latest.id
                          FROM map_stamps latest
                         WHERE latest.decision_id = s.decision_id
                         ORDER BY latest.stamped_at DESC, latest.id DESC
                         LIMIT 1)
          ORDER BY s.decision_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().filter_map(stamp_from_row).collect())
}

/// How a decision's anchor set came to be written down.
///
/// **Two, and they are not the same claim.** A stamp records whatever the `§` comments produced at
/// the moment of a verdict (guesses about which document a bare `§` meant); the owner pointing at
/// files is a choice. Storing them alike would let a guess be read back as a decision.
///
/// [`Self::as_str`] is the STORAGE form (what `map_anchors.source`'s `CHECK` admits); the derived
/// `Serialize` is the JSON form. They spell alike by accident, not by guarantee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorSource {
    /// Recorded as a side effect of a verdict, from what the comments said at that moment.
    Stamp,
    /// Pointed at deliberately. The only one of the two that is a choice about which files a
    /// decision's code is.
    Owner,
}

impl AnchorSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stamp => "stamp",
            Self::Owner => "owner",
        }
    }

    /// The two, and nothing else.
    ///
    /// `Option` and not a fallback, following [`crate::map::stamp::Verdict::from_wire`] rather than
    /// [`crate::chats::Brain::from_wire`]. Defaulting to `Owner` would invent a deliberate choice
    /// nobody made, and to `Stamp` would demote one somebody did; an unreadable record is no record.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "stamp" => Some(Self::Stamp),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }
}

/// Which files are one decision's, as somebody wrote them down.
///
/// **The whole point is that this survives the `§` comment being deleted.** Every other anchor in
/// this map is recomputed from the working tree on every read and has no memory; this one is the
/// memory, so a deleted comment becomes a named alarm instead of a silent *declared, no code*.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnchorRecord {
    /// Sorted, deduplicated, forward slashes — the spelling `project_map::structure` produces.
    ///
    /// **Empty is legal and is not the same as absent.** *These files were this decision's and now
    /// none are* is an assertion about code that was genuinely removed; no record at all is no
    /// assertion, and reading the two alike would turn a withdrawal into an oversight.
    pub paths: Vec<String>,
    pub source: AnchorSource,
    pub recorded_at: String,
}

/// The columns every read of `map_anchors` selects, named once for [`DecisionRow`]'s reason: three
/// of the four fields are `String` and a `SELECT` that swapped `source` for `recorded_at` would
/// still typecheck.
type AnchorRow = (i64, String, String, String);

/// Write down which files are one decision's.
///
/// **Canonicalised here and not by the caller**, because the only reader that matters is a set
/// difference and two records of the same set must compare equal. Sorted and deduplicated, so the
/// order a UI listed the paths in cannot change the record.
///
/// The guard is [`stamp`]'s: the decision must belong to this project and be approved and not
/// retired, in the `WHERE` and not in a handler. `false` means no row matched.
pub async fn record_anchor(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    decision_id: i64,
    paths: &[String],
    source: AnchorSource,
) -> sqlx::Result<bool> {
    let canonical: std::collections::BTreeSet<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|path| !path.is_empty())
        .collect();
    let written = canonical.into_iter().collect::<Vec<_>>().join("\n");
    let now = chrono::Utc::now().to_rfc3339();

    let result = sqlx::query(
        "INSERT INTO map_anchors (decision_id, paths, source, recorded_at)
         SELECT id, ?, ?, ? FROM map_decisions
          WHERE id = ? AND project_id = ? AND approved_at IS NOT NULL AND retired_at IS NULL",
    )
    .bind(&written)
    .bind(source.as_str())
    .bind(&now)
    .bind(decision_id)
    .bind(project_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// The current anchor record for each of one project's approved decisions.
///
/// One row per decision at most, and decisions nobody has recorded anything for are simply absent,
/// as in [`stamps`], so the absence is countable.
///
/// The subquery picks a row id, not a maximum timestamp, and the `JOIN` is how `map_anchors` (no
/// `project_id`) reaches a project: both for [`stamps`]' reasons.
pub async fn anchors(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<std::collections::BTreeMap<i64, AnchorRecord>> {
    let rows = sqlx::query_as::<_, AnchorRow>(
        "SELECT a.decision_id, a.paths, a.source, a.recorded_at
           FROM map_anchors a
           JOIN map_decisions d ON d.id = a.decision_id
          WHERE d.project_id = ?
            AND d.approved_at IS NOT NULL
            AND d.retired_at IS NULL
            AND a.id = (SELECT latest.id
                          FROM map_anchors latest
                         WHERE latest.decision_id = a.decision_id
                         ORDER BY latest.recorded_at DESC, latest.id DESC
                         LIMIT 1)
          ORDER BY a.decision_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(decision_id, paths, source, recorded_at)| {
            // A source nobody can read is no record, which is what `AnchorSource::from_wire` argues
            // for. The row stays in the table — it is history — and this read declines to present
            // it as an anchor rather than guessing which of the two claims it was making.
            let source = AnchorSource::from_wire(&source)?;
            Some((
                decision_id,
                AnchorRecord {
                    // `''` is an empty set and not one empty path, which `str::split` would give.
                    paths: paths.lines().map(str::to_owned).collect(),
                    source,
                    recorded_at,
                },
            ))
        })
        .collect())
}

/// One triage judgement, as it sits in the table.
///
/// No `id` and no `project_id`, for the two reasons [`Stamp`] gives: the current answer is the last
/// row, so nothing addresses an individual judgement, and the project is a fact about the decision.
///
/// **`inputs_digest` is on the row and is not compared here.** Staleness needs the digest of the
/// inputs as they are now, which means reading the repository, and this module is kept away from
/// git. [`judgements`] returns the latest row whatever its digest says and whoever holds the
/// current reading compares; dropping stale rows would hide the ones most worth looking at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Judged {
    pub decision_id: i64,
    /// Flagged or silenced, and never a third thing. See [`Judgement`], and `0125`'s CHECK, which is
    /// the copy of that rule a caller cannot go round.
    pub judgement: Judgement,
    /// Why, in the triager's own words. Never empty (the table refuses it): the readable reason
    /// is the only mitigation for a triager that silences what it should have shown.
    pub reason: String,
    /// Which brain answered, as `Brain::as_str` spells it, so a triager that silences too much can
    /// be identified and replaced.
    pub model: String,
    pub computed_at: String,
    /// What the triager looked at, hashed. Compared against a freshly computed digest by whoever has
    /// one; see this struct's own doc for why that comparison does not happen here.
    pub inputs_digest: String,
    /// This sentence was written by the daemon rather than by a model.
    ///
    /// **Not a column, and the one field here that is derived**, in [`judged_from_row`], the only
    /// place a `Judged` is built. [`Self::model`] names the brain that ANSWERED; the sole producer
    /// of a machine-written sentence is [`crate::map::triage::unreadable_flag`], so without this
    /// a client cannot tell a machine's note about a failure from a model's opinion.
    pub machine_written: bool,
}

/// Append one triage judgement, and say whether it landed on anything.
///
/// **Never an UPDATE**: a silencing is only auditable while the row proving it stays, so replacing
/// the previous judgement would delete the evidence.
///
/// The ownership check is inside the `INSERT ... SELECT`, with [`approved`]'s filter verbatim, so a
/// judgement on a decision that is another project's, still pending or retired cannot be written:
/// the triager must never pass judgement on a line the owner has not approved.
///
/// `model` and `inputs_digest` are `&str`, not typed, because the model that answered need not be
/// the brain; the table refuses blank values. `false` means no row was written (as in [`stamp`]);
/// an `Err` is the table refusing the row, a bug in the caller.
pub async fn triage(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    decision_id: i64,
    judgement: Judgement,
    reason: &str,
    model: &str,
    inputs_digest: &str,
) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let result = sqlx::query(
        "INSERT INTO map_triage (decision_id, verdict, reason, model, computed_at, inputs_digest)
         SELECT id, ?, ?, ?, ?, ? FROM map_decisions
          WHERE id = ? AND project_id = ? AND approved_at IS NOT NULL AND retired_at IS NULL",
    )
    .bind(judgement.as_str())
    .bind(reason)
    .bind(model)
    .bind(&now)
    .bind(inputs_digest)
    .bind(decision_id)
    .bind(project_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The columns every read of `map_triage` selects, named once for the reason [`DecisionRow`] gives,
/// and with more cause here than either table above it: four of the six are `String`, so a `SELECT`
/// that swapped any pair of them would still typecheck and surface as a silenced pile whose reasons
/// are all the same timestamp, or whose model is somehow a hash.
type JudgedRow = (i64, String, String, String, String, String);

/// The single place a row becomes a [`Judged`].
///
/// `None` for a verdict this module cannot read, which drops the judgement and so leaves the
/// decision *not looked at*. Unreachable while `0125`'s CHECK stands, and written anyway: silencing
/// an unreadable row would clear a decision from the owner's queue on a parse failure, and
/// flagging it would raise an alarm with no explanation.
fn judged_from_row(
    (decision_id, verdict, reason, model, computed_at, inputs_digest): JudgedRow,
) -> Option<Judged> {
    Some(Judged {
        decision_id,
        judgement: Judgement::from_wire(&verdict)?,
        // Read before `reason` is moved, and read HERE rather than by whoever draws the pile.
        // `crate::map::triage::written_by_the_daemon` is the one owner of the test and this is the
        // one place a row becomes a `Judged`, so the two facts a reader needs about a sentence —
        // what it says and whose it is — cannot arrive separately.
        machine_written: crate::map::triage::written_by_the_daemon(&reason),
        reason,
        model,
        computed_at,
        inputs_digest,
    })
}

/// The latest judgement per decision, for one project's approved decisions.
///
/// Decisions the triager has never looked at are simply absent, as unstamped ones are from
/// [`stamps`], so the caller pairs this against [`approved`] and counts what is missing.
///
/// **Returned whether or not the judgement is still current**: see [`Judged`] for why staleness is
/// not decided here. The subquery picks a row id, not a maximum timestamp, and the tie-break
/// matters more than for stamps: a run judges a whole batch in one instant, so equal
/// `computed_at` is the ordinary case, and `MAX` would flip a verdict between refreshes.
///
/// This is the reader of *what is true now*; [`silencings`] reads *what happened*.
pub async fn judgements(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<Vec<Judged>> {
    let rows = sqlx::query_as::<_, JudgedRow>(
        "SELECT t.decision_id, t.verdict, t.reason, t.model, t.computed_at, t.inputs_digest
           FROM map_triage t
           JOIN map_decisions d ON d.id = t.decision_id
          WHERE d.project_id = ?
            AND d.approved_at IS NOT NULL
            AND d.retired_at IS NULL
            AND t.id = (SELECT latest.id
                          FROM map_triage latest
                         WHERE latest.decision_id = t.decision_id
                         ORDER BY latest.computed_at DESC, latest.id DESC
                         LIMIT 1)
          ORDER BY t.decision_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().filter_map(judged_from_row).collect())
}

/// One silencing, with the decision it was about.
///
/// **Carries the decision's own words and not merely its id**, because the pile is read by somebody
/// who does not have the map open beside it. There is no `inputs_digest`: this records what the
/// triager did, and staleness is a question about now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Silencing {
    pub decision_id: i64,
    pub spec_slug: String,
    pub section: String,
    pub text: String,
    /// Why the triager silenced it, in its own words. Never empty — `0125` refuses it.
    pub reason: String,
    /// Which brain or model answered, so a triager that silences too much can be identified.
    pub model: String,
    pub computed_at: String,
    /// The decision has since been retired — the owner said no, or a later extraction superseded it.
    ///
    /// **On the row rather than filtered out of the query**, which is the whole point of [`silencings`]
    /// not repeating [`approved`]'s `retired_at IS NULL`. An audit of the triager does not care
    /// whether the decision survived, and hiding the silencing would delete the evidence.
    pub retired: bool,
}

/// When this project's triager last answered anything, or `None` if it never has.
///
/// **The one question the other three readers of this table cannot answer, and the panel was
/// reduced to guessing at it.** [`judgements`] returns what still describes the map and
/// [`silencings`] the silences; a run whose answers have all gone stale leaves both empty, which
/// would look like a project nobody ever ran.
///
/// Unfiltered by staleness and standing, because the question is whether a run HAPPENED.
/// `approved_at IS NOT NULL` is kept (a judgement on an unapproved decision is a defect) and
/// `retired_at` is not, as in [`silencings`].
///
/// `MAX` over an empty set is one row holding NULL, so this is a `fetch_one` of an `Option`:
/// `fetch_optional` would make *no such project* and *never run* the same answer.
pub async fn last_triaged(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<Option<String>> {
    let (when,): (Option<String>,) = sqlx::query_as(
        "SELECT MAX(t.computed_at)
           FROM map_triage t
           JOIN map_decisions d ON d.id = t.decision_id
          WHERE d.project_id = ?
            AND d.approved_at IS NOT NULL",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;

    Ok(when)
}

/// How many silencings one read of the silenced pile carries.
///
/// `map_triage` is append-only and grows with every triage run (up to `MAX_TRIAGE_BATCH` = 20
/// rows), and the window reads this on every open of the map mode, so the read side needs a bound.
/// Two hundred is ten saturated runs of history, well over the currently silenced set, at roughly
/// 80 KB. The cap does not hide itself: [`SilencedPile::total`] counts the uncapped set.
pub const SILENCED_PAGE: usize = 200;

/// The silenced pile as one read of it: the newest rows, and how many there are altogether.
///
/// **The total is the count of the uncapped set and never `rows.len()`.** That is the point of
/// returning a struct rather than a `Vec`: a capped list whose length is the only number reads
/// as the whole pile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SilencedPile {
    /// The newest [`SILENCED_PAGE`] of them, newest first.
    pub rows: Vec<Silencing>,
    /// Every silencing on record for this project, including the ones the cap left out.
    pub total: usize,
}

/// Every silencing this project's triager has ever written, newest first.
///
/// **Every row and not the latest judgement per decision, which is the difference from
/// [`judgements`]**: a decision silenced last week and flagged today still has a silencing in the
/// pile.
///
/// **`retired_at` is deliberately NOT in the `WHERE`, and `approved_at IS NOT NULL` is.** A
/// retired decision's silencing is still something the triager did (the row carries
/// [`Silencing::retired`]); a judgement on an unapproved decision is a defect, not a record.
///
/// The verdict is compared against [`Judgement::Silenced`]'s storage form so the word has one
/// owner. Newest first, tie-broken by `id DESC` and not `decision_id`: a sweep writes a batch in
/// one instant, and decision order would interleave two runs.
pub async fn silencings(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<SilencedPile> {
    // `COUNT(*) OVER ()` rather than a second `SELECT COUNT(*)`, because a window function is
    // evaluated before `LIMIT` and inside the same statement: the total and the rows are then one
    // answer about one instant. Two statements would let a run land between them and report a
    // remainder that was never true.
    let rows = sqlx::query_as::<_, SilencingRow>(
        "SELECT t.decision_id, d.spec_slug, d.section, d.text, t.reason, t.model, t.computed_at,
                CASE WHEN d.retired_at IS NULL THEN 0 ELSE 1 END,
                COUNT(*) OVER ()
           FROM map_triage t
           JOIN map_decisions d ON d.id = t.decision_id
          WHERE d.project_id = ?
            AND d.approved_at IS NOT NULL
            AND t.verdict = ?
          ORDER BY t.computed_at DESC, t.id DESC
          LIMIT ?",
    )
    .bind(project_id)
    .bind(Judgement::Silenced.as_str())
    .bind(SILENCED_PAGE as i64)
    .fetch_all(pool)
    .await?;

    // No rows means no silencings, so the one case where the window function has nowhere to put the
    // total is also the one case where the total is knowable without it.
    let total = rows.first().map_or(0, |row| row.8.max(0) as usize);

    Ok(SilencedPile {
        rows: rows
            .into_iter()
            .map(
                |(
                    decision_id,
                    spec_slug,
                    section,
                    text,
                    reason,
                    model,
                    computed_at,
                    retired,
                    _,
                )| {
                    Silencing {
                        decision_id,
                        spec_slug,
                        section,
                        text,
                        reason,
                        model,
                        computed_at,
                        retired: retired != 0,
                    }
                },
            )
            .collect(),
        total,
    })
}

/// The columns [`silencings`] selects, named once for [`JudgedRow`]'s reason and with the same
/// hazard: six of the nine are `String`, so a `SELECT` that swapped any pair would still typecheck
/// and surface as a pile whose reasons are all section headings.
type SilencingRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
);

/// The frozen layering of one project: every module's layer and every import edge at the moment
/// of the freeze. Empty when [`freeze_layers`] has not run yet.
pub async fn layer_baseline(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<crate::map::layers::Baseline> {
    let modules: Vec<(String, i64)> =
        sqlx::query_as("SELECT path, layer FROM map_layer_modules WHERE project_id = ?")
            .bind(project_id)
            .fetch_all(pool)
            .await?;
    let edges: Vec<(String, String)> =
        sqlx::query_as("SELECT from_path, to_path FROM map_layer_imports WHERE project_id = ?")
            .bind(project_id)
            .fetch_all(pool)
            .await?;

    Ok(crate::map::layers::Baseline {
        layers: modules
            .into_iter()
            .map(|(path, layer)| (path, layer.max(0) as u32))
            .collect(),
        imports: edges.into_iter().collect(),
    })
}

/// Freezes a project's baseline, once. `false` — and nothing written — when any module row exists:
/// the baseline is a portrait of the moment it was taken. Rows and the existence check share one
/// transaction, so two first reads cannot both freeze.
pub async fn freeze_layers(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    layers: &std::collections::BTreeMap<String, u32>,
    imports: &[crate::map::Import],
) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let (held,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM map_layer_modules WHERE project_id = ?")
            .bind(project_id)
            .fetch_one(&mut *tx)
            .await?;
    if held > 0 {
        return Ok(false);
    }

    let now = chrono::Utc::now().to_rfc3339();
    for (path, layer) in layers {
        sqlx::query(
            "INSERT OR IGNORE INTO map_layer_modules (project_id, path, layer, frozen_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(path)
        .bind(i64::from(*layer))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    for import in imports {
        sqlx::query(
            "INSERT OR IGNORE INTO map_layer_imports (project_id, from_path, to_path)
             VALUES (?, ?, ?)",
        )
        .bind(project_id)
        .bind(&import.from)
        .bind(&import.to)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Replaces a project's frozen baseline with a new one, in one transaction: the owner accepting
/// today's graph. [`freeze_layers`] refuses when a baseline exists, and that is right for the
/// automatic first read; this is the deliberate counterpart. The owner's moves in
/// `map_layer_overrides` are not touched, they are decisions and not part of the portrait.
pub async fn refreeze_layers(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    layers: &std::collections::BTreeMap<String, u32>,
    imports: &[crate::map::Import],
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM map_layer_modules WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM map_layer_imports WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut *tx)
        .await?;

    let now = chrono::Utc::now().to_rfc3339();
    for (path, layer) in layers {
        sqlx::query(
            "INSERT OR IGNORE INTO map_layer_modules (project_id, path, layer, frozen_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(path)
        .bind(i64::from(*layer))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    for import in imports {
        sqlx::query(
            "INSERT OR IGNORE INTO map_layer_imports (project_id, from_path, to_path)
             VALUES (?, ?, ?)",
        )
        .bind(project_id)
        .bind(&import.from)
        .bind(&import.to)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The owner's layer moves for one project, by path.
pub async fn layer_overrides(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<std::collections::BTreeMap<String, u32>> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT path, layer FROM map_layer_overrides WHERE project_id = ?")
            .bind(project_id)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(path, layer)| (path, layer.max(0) as u32))
        .collect())
}

/// Moves a module to a layer (`Some`, replacing an earlier move) or takes the move back (`None`).
pub async fn set_layer_override(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    path: &str,
    layer: Option<u32>,
) -> sqlx::Result<()> {
    match layer {
        Some(layer) => {
            sqlx::query(
                "INSERT INTO map_layer_overrides (project_id, path, layer, set_at)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(project_id, path) DO UPDATE SET layer = excluded.layer,
                                                              set_at = excluded.set_at",
            )
            .bind(project_id)
            .bind(path)
            .bind(i64::from(layer))
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM map_layer_overrides WHERE project_id = ? AND path = ?")
                .bind(project_id)
                .bind(path)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::intent::{Extracted, Kind};

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn two_decisions() -> Vec<Extracted> {
        vec![
            Extracted {
                section: "## 1. Alfa".to_owned(),
                ordinal: 1,
                text: "Alfa.".to_owned(),
                kind: Kind::Countable,
            },
            Extracted {
                section: "## 2. Beta".to_owned(),
                ordinal: 2,
                text: "Beta.".to_owned(),
                kind: Kind::Character,
            },
        ]
    }

    /// A record comes back canonical, whatever order it was handed in.
    ///
    /// Sorted and deduplicated by the writer and not by the caller, because the only reader that
    /// matters is a set difference: two records of the same set must compare equal.
    #[tokio::test]
    async fn a_record_comes_back_canonical_whatever_order_it_arrived_in() {
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        assert!(
            record_anchor(
                &pool,
                "alpha",
                id,
                &[
                    "core/src/b.rs".to_owned(),
                    "core/src/a.rs".to_owned(),
                    "core/src/b.rs".to_owned(),
                ],
                AnchorSource::Owner,
            )
            .await
            .unwrap()
        );

        let held = anchors(&pool, "alpha").await.unwrap();
        let record = held.get(&id).expect("the decision has a record");
        assert_eq!(record.paths, ["core/src/a.rs", "core/src/b.rs"]);
        assert_eq!(record.source, AnchorSource::Owner);
    }

    /// The latest record is the one the map anchors to, and earlier ones stay as history.
    ///
    /// Asserted through the reader rather than by counting rows alone, because the property that
    /// matters is which set the map anchors to.
    #[tokio::test]
    async fn the_latest_record_is_the_one_the_map_anchors_to() {
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        record_anchor(
            &pool,
            "alpha",
            id,
            &["core/src/a.rs".to_owned()],
            AnchorSource::Stamp,
        )
        .await
        .unwrap();
        record_anchor(
            &pool,
            "alpha",
            id,
            &["core/src/b.rs".to_owned()],
            AnchorSource::Owner,
        )
        .await
        .unwrap();

        let held = anchors(&pool, "alpha").await.unwrap();
        assert_eq!(held[&id].paths, ["core/src/b.rs"]);
        assert_eq!(held[&id].source, AnchorSource::Owner);

        let rows: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM map_anchors WHERE decision_id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            rows.0, 2,
            "the first record is history, not something to overwrite"
        );
    }

    /// **An empty record is an assertion and never an absence**, and the two must not read alike.
    ///
    /// *These files were this decision's and now none are* is what somebody says about code they
    /// genuinely removed. *Nobody has written anything down* is the day-one state of every decision.
    #[tokio::test]
    async fn an_empty_record_is_an_assertion_and_not_an_absence() {
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        assert!(!anchors(&pool, "alpha").await.unwrap().contains_key(&id));

        record_anchor(&pool, "alpha", id, &[], AnchorSource::Owner)
            .await
            .unwrap();

        let held = anchors(&pool, "alpha").await.unwrap();
        let record = held.get(&id).expect("an empty record is still a record");
        assert!(record.paths.is_empty());
    }

    /// One project cannot write down anchors for another's decision.
    ///
    /// The guard is in the `WHERE` and not in the handler, and this test keeps it there.
    #[tokio::test]
    async fn a_neighbours_decision_is_not_ours_to_anchor() {
        let pool = test_pool().await;
        let mine = an_approved_decision(&pool, "alpha").await;

        assert!(
            !record_anchor(
                &pool,
                "beta",
                mine,
                &["core/src/a.rs".to_owned()],
                AnchorSource::Owner
            )
            .await
            .unwrap()
        );
        assert!(anchors(&pool, "alpha").await.unwrap().is_empty());
    }

    /// A decision nobody approved cannot be anchored either.
    ///
    /// [`stamp`]'s filter verbatim: a line still waiting in the pile is not in the map, and
    /// anchoring it would put a file on a map that does not contain it.
    #[tokio::test]
    async fn a_line_nobody_has_answered_yet_cannot_be_anchored() {
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap()[0].id;

        assert!(
            !record_anchor(
                &pool,
                "alpha",
                waiting,
                &["core/src/a.rs".to_owned()],
                AnchorSource::Owner,
            )
            .await
            .unwrap()
        );
    }

    /// The two, and nothing else.
    ///
    /// **A unit test and not a round trip through the table, because the `CHECK` makes the round
    /// trip unreachable**: `source` admits exactly `'stamp'` and `'owner'`.
    #[test]
    fn a_source_nobody_can_read_is_not_guessed_at() {
        assert_eq!(AnchorSource::from_wire("stamp"), Some(AnchorSource::Stamp));
        assert_eq!(AnchorSource::from_wire("owner"), Some(AnchorSource::Owner));
        assert_eq!(AnchorSource::from_wire("Owner"), None);
        assert_eq!(AnchorSource::from_wire(""), None);
        assert_eq!(AnchorSource::from_wire("whatever"), None);
    }

    /// One of `two_decisions`, approved — the only state a stamp is allowed to land on.
    async fn an_approved_decision(pool: &sqlx::SqlitePool, project_id: &str) -> i64 {
        record(pool, project_id, "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let id = pending(pool, project_id).await.unwrap()[0].id;
        assert!(decide(pool, project_id, id, true).await.unwrap());
        id
    }

    /// Every verdict ever stamped on one decision, oldest first, straight off the table.
    ///
    /// [`stamps`] deliberately answers with the last one only, so the history it is hiding can be
    /// asserted from nowhere else.
    async fn every_stamp(pool: &sqlx::SqlitePool, decision_id: i64) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT verdict FROM map_stamps WHERE decision_id = ? ORDER BY id",
        )
        .bind(decision_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn retired_texts(pool: &sqlx::SqlitePool, project_id: &str) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT text FROM map_decisions
              WHERE project_id = ? AND retired_at IS NOT NULL
              ORDER BY ordinal",
        )
        .bind(project_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_second_extraction_supersedes_the_pile_nobody_had_read() {
        // Re-extracting a spec retires the previous unread pile, or approving the second list
        // would put two copies of every line into the map.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        assert_eq!(pending(&pool, "alpha").await.unwrap().len(), 2);

        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();

        let waiting = pending(&pool, "alpha").await.unwrap();
        assert_eq!(
            waiting.len(),
            2,
            "the owner reads one list per spec, not one per time it was read"
        );
        assert_eq!(
            retired_texts(&pool, "alpha").await,
            vec!["Alfa.".to_owned(), "Beta.".to_owned()],
            "superseded rather than deleted — a row that is gone cannot say it was once proposed"
        );
    }

    #[tokio::test]
    async fn a_second_extraction_leaves_an_approved_decision_alone() {
        // The half that must never be "tidied up" into the half above: an approved row is the
        // owner's act, and its stamps and judgements would vanish with it (no cascade).
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;
        assert!(
            stamp(&pool, "alpha", id, Verdict::Settled, Some("aaa a.rs"), None)
                .await
                .unwrap()
        );

        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();

        let live: Vec<i64> = approved(&pool, "alpha")
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(
            live,
            vec![id],
            "the approved decision is still in the map the stamp was made against"
        );
        assert_eq!(
            stamps(&pool, "alpha").await.unwrap().len(),
            1,
            "and its stamp is still reachable, which is what retiring it would have broken"
        );
        // The line still waiting when the re-read happened IS superseded; this test is about the
        // approved row, not about weakening that rule.
        assert_eq!(
            retired_texts(&pool, "alpha").await,
            vec!["Beta.".to_owned()]
        );
    }

    #[tokio::test]
    async fn superseding_is_scoped_to_one_spec_and_one_project() {
        // Re-reading one document leaves another document's pile alone, and another project's too:
        // `map_decisions.id` is a global integer, so the project is all that separates two owners.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        record(&pool, "alpha", "outra", Brain::Local, &two_decisions())
            .await
            .unwrap();
        record(&pool, "beta", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();

        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();

        assert_eq!(
            retired_texts(&pool, "alpha").await,
            vec!["Alfa.".to_owned(), "Beta.".to_owned()],
            "only the spec that was re-read loses its unread pile"
        );
        assert_eq!(
            pending(&pool, "alpha").await.unwrap().len(),
            4,
            "the other spec's two are untouched, beside this spec's fresh two"
        );
        assert!(
            retired_texts(&pool, "beta").await.is_empty(),
            "another project's identically named spec is not this project's business"
        );
    }

    #[tokio::test]
    async fn an_extraction_lands_as_a_pile_nobody_has_read() {
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();

        let waiting = pending(&pool, "alpha").await.unwrap();
        assert_eq!(waiting.len(), 2);
        assert!(waiting[0].approved_at.is_none(), "nothing arrives approved");
        assert_eq!(
            waiting[0].ordinal, 1,
            "in the order the owner will read them"
        );
    }

    #[tokio::test]
    async fn approving_one_line_leaves_the_others_where_they_were() {
        // The list is approved line by line, never in one gesture.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap();

        assert!(decide(&pool, "alpha", waiting[0].id, true).await.unwrap());

        let left = pending(&pool, "alpha").await.unwrap();
        assert_eq!(left.len(), 1, "the approved one has left the pile");
        assert_eq!(left[0].ordinal, 2);
    }

    #[tokio::test]
    async fn an_approved_decision_comes_back_and_a_pending_one_does_not() {
        // The two readers are mirrors, and the pile the owner has not read must never be counted
        // as decisions.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        assert!(
            approved(&pool, "alpha").await.unwrap().is_empty(),
            "nothing arrives approved"
        );

        let waiting = pending(&pool, "alpha").await.unwrap();
        assert!(decide(&pool, "alpha", waiting[0].id, true).await.unwrap());

        let said_yes = approved(&pool, "alpha").await.unwrap();
        assert_eq!(said_yes.len(), 1);
        assert_eq!(said_yes[0].ordinal, 1);
        assert_eq!(
            pending(&pool, "alpha").await.unwrap().len(),
            1,
            "the other line is still waiting to be read"
        );
    }

    #[tokio::test]
    async fn a_rejected_decision_never_comes_back() {
        // A `no` is retired rather than deleted, so the row is still there and must be invisible
        // to both readers: it is not waiting to be answered and it is not part of the map.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap();

        assert!(decide(&pool, "alpha", waiting[0].id, false).await.unwrap());
        assert!(decide(&pool, "alpha", waiting[1].id, true).await.unwrap());

        // Both halves asserted: a reader that answered nothing would satisfy the absence alone,
        // and the failure guarded against is a `WHERE` that keeps every answered line.
        let said_yes = approved(&pool, "alpha").await.unwrap();
        assert_eq!(said_yes.len(), 1, "the yes landed and the no did not");
        assert_eq!(said_yes[0].text, "Beta.");
        assert_eq!(
            retired_texts(&pool, "alpha").await,
            vec!["Alfa.".to_string()]
        );
    }

    #[tokio::test]
    async fn another_project_s_approvals_are_not_mine() {
        // A reader owes the same guarantee as `decide`: the id is a global integer, so the
        // project is all that separates one owner's decisions from another's.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let id = pending(&pool, "alpha").await.unwrap()[0].id;
        assert!(decide(&pool, "alpha", id, true).await.unwrap());

        assert_eq!(approved(&pool, "alpha").await.unwrap().len(), 1);
        assert!(approved(&pool, "beta").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_approved_decision_carries_the_moment_it_was_approved() {
        // `from_row` must read `approved_at` off the row: a hardcoded `None` is true of `pending`
        // and a lie for `approved`, and a caller filtering on it would see an empty map.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap();
        assert!(waiting[0].approved_at.is_none(), "nothing arrives approved");

        assert!(decide(&pool, "alpha", waiting[0].id, true).await.unwrap());

        let said_yes = approved(&pool, "alpha").await.unwrap();
        let moment = said_yes[0]
            .approved_at
            .as_deref()
            .expect("the moment the owner said yes");
        assert!(
            chrono::DateTime::parse_from_rfc3339(moment).is_ok(),
            "an instant the owner can be shown, not whatever a default would have been: {moment}"
        );
        assert!(
            pending(&pool, "alpha")
                .await
                .unwrap()
                .iter()
                .all(|row| row.approved_at.is_none()),
            "and the pile still answers None, now because the row says so"
        );
    }

    #[tokio::test]
    async fn a_rejected_line_is_retired_and_never_proposed_for_that_spec_again() {
        // Retired, not deleted: a row that is gone cannot say that somebody once looked at it and
        // said no, and the line must not be proposed for that spec again.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap();

        assert!(decide(&pool, "alpha", waiting[0].id, false).await.unwrap());

        assert_eq!(pending(&pool, "alpha").await.unwrap().len(), 1);
        assert_eq!(
            retired_texts(&pool, "alpha").await,
            vec!["Alfa.".to_string()]
        );
    }

    #[tokio::test]
    async fn one_projects_pile_is_never_another_projects() {
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        assert!(pending(&pool, "beta").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn answering_a_line_of_another_project_answers_nothing() {
        // The id is a global integer, so the project is all that separates one project's pile from
        // another's; the check lives in the query, not the HTTP handler.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let id = pending(&pool, "alpha").await.unwrap()[0].id;

        assert!(!decide(&pool, "beta", id, true).await.unwrap());
        assert_eq!(pending(&pool, "alpha").await.unwrap().len(), 2, "untouched");
    }

    #[tokio::test]
    async fn a_line_already_answered_is_not_answered_twice() {
        // Two clicks on the same row, or a stale list in a window somebody left open. The second
        // must change nothing and must say it changed nothing.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let id = pending(&pool, "alpha").await.unwrap()[0].id;

        assert!(decide(&pool, "alpha", id, true).await.unwrap());
        assert!(!decide(&pool, "alpha", id, false).await.unwrap());
        assert!(
            retired_texts(&pool, "alpha").await.is_empty(),
            "the approval stands"
        );
    }

    #[tokio::test]
    async fn re_stamping_adds_a_row_and_the_last_one_is_what_is_read() {
        // Re-stamping appends: overwriting would erase the proof that this decision had once been
        // settled. Both halves are asserted, because a table that kept everything and a reader
        // that returned everything would each fail one of them.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        assert!(
            stamp(
                &pool,
                "alpha",
                id,
                Verdict::Settled,
                Some("a1b2 core/src/x.rs"),
                None
            )
            .await
            .unwrap()
        );
        assert!(
            stamp(&pool, "alpha", id, Verdict::Withdrawn, None, None)
                .await
                .unwrap()
        );

        assert_eq!(
            every_stamp(&pool, id).await,
            vec!["settled".to_string(), "withdrawn".to_string()],
            "the settled one is still there to be shown"
        );
        let latest = stamps(&pool, "alpha").await.unwrap();
        assert_eq!(
            latest.len(),
            1,
            "one answer per decision, not one per stamp"
        );
        assert_eq!(latest[0].verdict, Verdict::Withdrawn);

        // The tie: this row is given the previous timestamp, as two stamps inside one clock tick
        // would have (`stamp` reads `Utc::now()` itself, so it cannot collide on purpose). Without
        // the `id DESC` tie-break the winner would be whichever row SQLite reached first.
        let when = latest[0].stamped_at.clone();
        sqlx::query(
            "INSERT INTO map_stamps (decision_id, verdict, stamped_at, code_digest, note)
             VALUES (?, 'settled', ?, '', NULL)",
        )
        .bind(id)
        .bind(&when)
        .execute(&pool)
        .await
        .unwrap();

        let latest = stamps(&pool, "alpha").await.unwrap();
        assert_eq!(
            latest[0].verdict,
            Verdict::Settled,
            "of two stamps sharing an instant, the one written later is the current one"
        );
    }

    #[tokio::test]
    async fn an_amber_stamp_without_a_note_is_refused_by_the_table() {
        // The note is worth more than the colour, so an amber without one is a row that should
        // not exist; the CHECK refuses it rather than a handler remembering to.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        // A tab is whitespace too, and bare `trim` in SQLite strips spaces and nothing else, so
        // the CHECK in `0124` names the characters it must actually see through.
        for note in [None, Some(""), Some("   "), Some("\t"), Some("\n \r")] {
            assert!(
                stamp(&pool, "alpha", id, Verdict::Partial, None, note)
                    .await
                    .is_err(),
                "amber carrying {note:?} for a note"
            );
        }
        assert!(
            every_stamp(&pool, id).await.is_empty(),
            "and none of the three left a row behind"
        );
    }

    #[tokio::test]
    async fn a_settled_stamp_needs_no_note_and_neither_does_a_withdrawal() {
        // The note is obligatory on amber and optional on the others; demanding one everywhere
        // would make the cheapest verdict, a single click, cost a sentence.
        let pool = test_pool().await;
        let alfa = an_approved_decision(&pool, "alpha").await;
        let beta = pending(&pool, "alpha").await.unwrap()[0].id;
        assert!(decide(&pool, "alpha", beta, true).await.unwrap());

        assert!(
            stamp(
                &pool,
                "alpha",
                alfa,
                Verdict::Settled,
                Some("a1b2 core/src/x.rs"),
                None
            )
            .await
            .unwrap()
        );
        assert!(
            stamp(&pool, "alpha", beta, Verdict::Withdrawn, None, None)
                .await
                .unwrap()
        );

        let latest = stamps(&pool, "alpha").await.unwrap();
        assert_eq!(latest.len(), 2);
        assert!(
            latest.iter().all(|row| row.note.is_none()),
            "a note nobody wrote comes back as None and not as an empty sentence"
        );

        // An optional note is still stored when given: the owner may say what changed.
        assert!(
            stamp(
                &pool,
                "alpha",
                beta,
                Verdict::Withdrawn,
                None,
                Some("o spec está velho")
            )
            .await
            .unwrap()
        );
        let latest = stamps(&pool, "alpha").await.unwrap();
        assert_eq!(
            latest
                .iter()
                .find(|row| row.decision_id == beta)
                .expect("the withdrawn decision")
                .note
                .as_deref(),
            Some("o spec está velho")
        );
    }

    #[tokio::test]
    async fn one_project_s_stamps_never_reach_another_project_s_map() {
        // `map_stamps` has no `project_id`; it reaches one only through `decision_id`, so the
        // JOIN is all that separates two owners' piles, for both the reader and the writer.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;
        assert!(
            stamp(
                &pool,
                "alpha",
                id,
                Verdict::Settled,
                Some("a1b2 core/src/x.rs"),
                None
            )
            .await
            .unwrap()
        );

        assert_eq!(stamps(&pool, "alpha").await.unwrap().len(), 1);
        assert!(stamps(&pool, "beta").await.unwrap().is_empty());

        assert!(
            !stamp(&pool, "beta", id, Verdict::Withdrawn, None, None)
                .await
                .unwrap(),
            "and a stamp aimed at another project's decision lands nowhere"
        );
        assert_eq!(every_stamp(&pool, id).await, vec!["settled".to_string()]);
    }

    #[tokio::test]
    async fn a_decision_nobody_approved_cannot_be_stamped() {
        // The other two clauses of the same `WHERE`. A stamp on a line still waiting would be a
        // verdict on something the owner never agreed exists, and on a retired one a verdict on a
        // decision somebody explicitly stood down.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap();

        assert!(
            !stamp(
                &pool,
                "alpha",
                waiting[0].id,
                Verdict::Settled,
                Some(""),
                None
            )
            .await
            .unwrap(),
            "a line still waiting to be read"
        );
        assert!(decide(&pool, "alpha", waiting[1].id, false).await.unwrap());
        assert!(
            !stamp(
                &pool,
                "alpha",
                waiting[1].id,
                Verdict::Settled,
                Some(""),
                None
            )
            .await
            .unwrap(),
            "a line the owner said no to"
        );
        assert!(
            !stamp(&pool, "alpha", 9_999, Verdict::Settled, Some(""), None)
                .await
                .unwrap(),
            "an id that names nothing at all"
        );
        assert!(stamps(&pool, "alpha").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_settled_stamp_whose_digest_could_not_be_computed_is_refused_by_the_table() {
        // A green recorded while `git` did not answer is anchored to nothing anybody can compare
        // against, so nothing would ever expire it.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        assert!(
            stamp(&pool, "alpha", id, Verdict::Settled, None, None)
                .await
                .is_err()
        );
        assert!(
            every_stamp(&pool, id).await.is_empty(),
            "and it left no row behind"
        );

        // The same green with a digest that was computed and came back empty is allowed: it is a
        // true fact about a decision with no readable anchor.
        assert!(
            stamp(&pool, "alpha", id, Verdict::Settled, Some(""), None)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn an_amber_stamp_records_no_digest_without_complaint() {
        // Partial and withdrawn stamps never need a digest, so the CHECK must not demand one: the
        // constraint is narrow on purpose, and this is the half that says so.
        let pool = test_pool().await;
        let alfa = an_approved_decision(&pool, "alpha").await;
        let beta = pending(&pool, "alpha").await.unwrap()[0].id;
        assert!(decide(&pool, "alpha", beta, true).await.unwrap());

        assert!(
            stamp(
                &pool,
                "alpha",
                alfa,
                Verdict::Partial,
                None,
                Some("falta o resto")
            )
            .await
            .unwrap()
        );
        assert!(
            stamp(&pool, "alpha", beta, Verdict::Withdrawn, None, None)
                .await
                .unwrap()
        );
        assert_eq!(stamps(&pool, "alpha").await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_digest_that_came_back_empty_is_not_one_nobody_could_read() {
        // `Some("")` means computed, and the decision has no readable anchor: permanent, so the
        // stamp never expires. `None` means this daemon could not compute one: transient.
        let pool = test_pool().await;
        let empty = an_approved_decision(&pool, "alpha").await;
        let unknown = pending(&pool, "alpha").await.unwrap()[0].id;
        assert!(decide(&pool, "alpha", unknown, true).await.unwrap());

        assert!(
            stamp(&pool, "alpha", empty, Verdict::Settled, Some(""), None)
                .await
                .unwrap()
        );
        assert!(
            stamp(&pool, "alpha", unknown, Verdict::Withdrawn, None, None)
                .await
                .unwrap()
        );

        let latest = stamps(&pool, "alpha").await.unwrap();
        let digest_of = |id: i64| {
            latest
                .iter()
                .find(|row| row.decision_id == id)
                .expect("a stamp for this decision")
                .code_digest
                .clone()
        };
        assert_eq!(
            digest_of(empty),
            Some(String::new()),
            "computed, and there was nothing readable to watch"
        );
        assert_eq!(digest_of(unknown), None, "nobody could compute one");
    }

    /// Every judgement ever recorded on one decision, oldest first, straight off the table.
    ///
    /// [`judgements`] answers with the last one only, so the history is asserted through this.
    async fn every_judgement(pool: &sqlx::SqlitePool, decision_id: i64) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT verdict FROM map_triage WHERE decision_id = ? ORDER BY id",
        )
        .bind(decision_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// One judgement written past [`triage`] and straight at the table.
    ///
    /// [`Judgement`] has two variants, so only a raw insert can probe what the CHECK refuses.
    async fn raw_triage(
        pool: &sqlx::SqlitePool,
        decision_id: i64,
        verdict: &str,
        reason: &str,
    ) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
        sqlx::query(
            "INSERT INTO map_triage
               (decision_id, verdict, reason, model, computed_at, inputs_digest)
             VALUES (?, ?, ?, 'local', '2026-08-26T08:00:00+00:00', 'e3b0c442')",
        )
        .bind(decision_id)
        .bind(verdict)
        .bind(reason)
        .execute(pool)
        .await
    }

    #[tokio::test]
    async fn a_triage_verdict_the_model_is_not_allowed_to_reach_is_refused_by_the_table() {
        // A prohibition written only in a comment, a handler and a Rust enum has three ways
        // round it; the column CHECK survives a caller who uses none of them.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        // The list includes `settled`, the word that turns something green, which a caller using
        // `map_stamps`' vocabulary would write.
        for verdict in ["approved", "settled", "partial", "withdrawn", "FLAGGED", ""] {
            assert!(
                raw_triage(&pool, id, verdict, "porque sim").await.is_err(),
                "the table admitted {verdict:?}"
            );
        }
        assert!(
            every_judgement(&pool, id).await.is_empty(),
            "and not one of the six left a row behind"
        );

        for verdict in ["flagged", "silenced"] {
            assert!(
                raw_triage(&pool, id, verdict, "porque sim").await.is_ok(),
                "{verdict:?} is one of the two it is allowed to reach"
            );
        }
        assert_eq!(
            every_judgement(&pool, id).await,
            vec!["flagged".to_string(), "silenced".to_string()]
        );
    }

    #[tokio::test]
    async fn a_silencing_with_no_reason_is_refused() {
        // A triager that silences what it should not is a bug, and it is fixable only if the
        // reason is on record; a silence with nothing to read removes that, one row at a time.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        for judgement in [Judgement::Silenced, Judgement::Flagged] {
            for reason in ["", "   ", "\t", "\n \r"] {
                assert!(
                    triage(&pool, "alpha", id, judgement, reason, "local", "e3b0c442")
                        .await
                        .is_err(),
                    "{judgement:?} carrying {reason:?} for a reason"
                );
            }
        }
        assert!(
            every_judgement(&pool, id).await.is_empty(),
            "and none of the eight left a row behind"
        );
    }

    #[tokio::test]
    async fn a_judgement_that_names_no_model_or_looked_at_nothing_is_refused() {
        // A judgement that cannot say which brain made it is a pile nobody can act on, because
        // the repair for a triager that silences too much is to stop using it.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        for blank in ["", "   ", "\t"] {
            assert!(
                triage(
                    &pool,
                    "alpha",
                    id,
                    Judgement::Flagged,
                    "porque sim",
                    blank,
                    "e3b0c442"
                )
                .await
                .is_err(),
                "a judgement whose model is {blank:?}"
            );
            assert!(
                triage(
                    &pool,
                    "alpha",
                    id,
                    Judgement::Flagged,
                    "porque sim",
                    "local",
                    blank
                )
                .await
                .is_err(),
                "a judgement whose inputs_digest is {blank:?}"
            );
        }
        assert!(every_judgement(&pool, id).await.is_empty());
    }

    #[tokio::test]
    async fn re_triaging_adds_a_row_and_the_last_one_is_read() {
        // Append-only, as `map_stamps` is: a triager that silenced something it should have shown
        // is a bug, and the row recording that is the evidence for fixing it.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Flagged,
                "o tipo B deixou de bater com o código",
                "local",
                "d1"
            )
            .await
            .unwrap()
        );
        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Silenced,
                "nada mexeu desde a extracção",
                "local",
                "d2"
            )
            .await
            .unwrap()
        );

        assert_eq!(
            every_judgement(&pool, id).await,
            vec!["flagged".to_string(), "silenced".to_string()],
            "the flag it later took back is still there to be found"
        );
        let latest = judgements(&pool, "alpha").await.unwrap();
        assert_eq!(
            latest.len(),
            1,
            "one answer per decision, not one per judgement"
        );
        assert_eq!(latest[0].judgement, Judgement::Silenced);
        assert_eq!(latest[0].reason, "nada mexeu desde a extracção");
        assert_eq!(latest[0].model, "local");
        assert_eq!(latest[0].inputs_digest, "d2");

        // The tie: this row gets the previous timestamp, as two judgements inside one clock tick
        // would, and a triage run sweeps a whole pile in a batch so collisions are ordinary.
        // Without the `id DESC` tie-break the winner would be arbitrary.
        let when = latest[0].computed_at.clone();
        sqlx::query(
            "INSERT INTO map_triage
               (decision_id, verdict, reason, model, computed_at, inputs_digest)
             VALUES (?, 'flagged', 'e voltou a não bater', 'local', ?, 'd3')",
        )
        .bind(id)
        .bind(&when)
        .execute(&pool)
        .await
        .unwrap();

        let latest = judgements(&pool, "alpha").await.unwrap();
        assert_eq!(
            latest[0].judgement,
            Judgement::Flagged,
            "of two judgements sharing an instant, the one written later is the current one"
        );
    }

    #[tokio::test]
    async fn a_judgement_whose_inputs_moved_still_comes_back_for_the_caller_to_judge() {
        // Deciding a judgement is stale needs the inputs' digest as they are now, which means
        // reading the repository; this module stays away from that, so the row comes back
        // whatever its digest and the caller judges.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Silenced,
                "nada de estranho",
                "local",
                "as it was"
            )
            .await
            .unwrap()
        );

        let latest = judgements(&pool, "alpha").await.unwrap();
        assert_eq!(
            latest[0].inputs_digest, "as it was",
            "the row says what it looked at, and says nothing about whether that is still true"
        );
    }

    #[tokio::test]
    async fn one_project_s_triage_never_reaches_another_project_s_map() {
        // `map_triage` has no `project_id`; it reaches one only through `decision_id`, so the
        // JOIN is all that separates two owners' piles, for both the reader and the writer.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;
        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Flagged,
                "vale o olhar",
                "local",
                "d1"
            )
            .await
            .unwrap()
        );

        assert_eq!(judgements(&pool, "alpha").await.unwrap().len(), 1);
        assert!(judgements(&pool, "beta").await.unwrap().is_empty());

        assert!(
            !triage(
                &pool,
                "beta",
                id,
                Judgement::Silenced,
                "nada de estranho",
                "local",
                "d2"
            )
            .await
            .unwrap(),
            "and a judgement aimed at another project's decision lands nowhere"
        );
        assert_eq!(
            every_judgement(&pool, id).await,
            vec!["flagged".to_string()]
        );
    }

    #[tokio::test]
    async fn a_decision_nobody_approved_cannot_be_triaged() {
        // The other two clauses of the same `WHERE`. Triaging a line still waiting would have the
        // model judge something the owner never agreed exists, and a retired one something
        // somebody stood down.
        let pool = test_pool().await;
        record(&pool, "alpha", "design", Brain::Local, &two_decisions())
            .await
            .unwrap();
        let waiting = pending(&pool, "alpha").await.unwrap();

        assert!(
            !triage(
                &pool,
                "alpha",
                waiting[0].id,
                Judgement::Flagged,
                "vale o olhar",
                "local",
                "d1"
            )
            .await
            .unwrap(),
            "a line still waiting to be read"
        );
        assert!(decide(&pool, "alpha", waiting[1].id, false).await.unwrap());
        assert!(
            !triage(
                &pool,
                "alpha",
                waiting[1].id,
                Judgement::Silenced,
                "nada de estranho",
                "local",
                "d1"
            )
            .await
            .unwrap(),
            "a line the owner said no to"
        );
        assert!(
            !triage(
                &pool,
                "alpha",
                9_999,
                Judgement::Flagged,
                "vale o olhar",
                "local",
                "d1"
            )
            .await
            .unwrap(),
            "an id that names nothing at all"
        );
        assert!(judgements(&pool, "alpha").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn every_silencing_is_in_the_pile_and_not_only_the_latest_judgement() {
        // The pile reads every silencing, not one per decision: a decision silenced last week and
        // flagged today must still show last week's silencing, which append-only storage keeps.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;
        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Silenced,
                "nada de estranho na primeira leitura",
                "local",
                "d1"
            )
            .await
            .unwrap()
        );
        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Silenced,
                "continua a não me saltar nada à vista",
                "cloud",
                "d2"
            )
            .await
            .unwrap()
        );
        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Flagged,
                "afinal isto merece o teu olhar",
                "cloud",
                "d3"
            )
            .await
            .unwrap()
        );

        let pile = silencings(&pool, "alpha").await.unwrap().rows;

        assert_eq!(
            pile.len(),
            2,
            "both silencings survive the flag that overturned them: {pile:?}"
        );
        assert_eq!(
            judgements(&pool, "alpha").await.unwrap()[0].judgement,
            Judgement::Flagged,
            "and the map's own reader still answers with the latest, which is the pair's whole \
             point"
        );
        // Newest first, tie-broken by insertion order — a sweep silences a batch inside one
        // instant, so `computed_at` alone decides almost nothing and the last press is what
        // somebody opens this to read.
        assert_eq!(pile[0].reason, "continua a não me saltar nada à vista");
        assert_eq!(pile[0].model, "cloud");
        assert_eq!(pile[1].reason, "nada de estranho na primeira leitura");
        assert_eq!(pile[1].model, "local");
        // The decision's own words travel with each row, or the pile is only a list of ids.
        assert_eq!(pile[0].text, two_decisions()[0].text);
        assert_eq!(pile[0].section, two_decisions()[0].section);
        assert_eq!(pile[0].spec_slug, "design");
        assert!(!pile[0].retired);

        // A flag is not a silencing, and nothing here widens the pile into the whole table.
        assert!(pile.iter().all(|row| !row.reason.contains("merece")));
        assert!(silencings(&pool, "beta").await.unwrap().rows.is_empty());
    }

    #[tokio::test]
    async fn the_silenced_pile_is_capped_and_still_says_how_big_it_is() {
        // The pile grows by up to a batch per triage run and is read every time the map opens, so
        // an uncapped read grows without bound; the cap is admissible only because the total is
        // reported alongside it.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;

        let written = SILENCED_PAGE + 7;
        for n in 0..written {
            assert!(
                triage(
                    &pool,
                    "alpha",
                    id,
                    Judgement::Silenced,
                    &format!("silenciamento {n}"),
                    "cloud",
                    "d1",
                )
                .await
                .unwrap()
            );
        }

        let pile = silencings(&pool, "alpha").await.unwrap();

        assert_eq!(pile.rows.len(), SILENCED_PAGE, "the cap is the cap");
        assert_eq!(
            pile.total, written,
            "and the number it was cut from is on the answer, or the reader has no way to learn              that anything was cut at all"
        );
        // The cap drops the oldest: the newest rows are what somebody reads to see what the
        // triager did lately, and cutting the other end would leave only old history.
        assert_eq!(
            pile.rows[0].reason,
            format!("silenciamento {}", written - 1)
        );
        assert!(
            pile.rows.iter().all(|row| row.reason != "silenciamento 0"),
            "the oldest is what the cap spends, and it is the one the total speaks for"
        );
    }

    #[tokio::test]
    async fn a_reason_the_daemon_wrote_comes_back_marked_and_a_model_s_does_not() {
        // `model` names the brain that answered, even when nobody could read the answer.
        // `map_triage::unreadable_flag` records that as a flag, so `reason` is sometimes the
        // daemon's note about a model, and a reader given both under one name would be misled.
        let pool = test_pool().await;
        let mine = an_approved_decision(&pool, "alpha").await;
        let theirs = pending(&pool, "alpha").await.unwrap()[0].id;
        assert!(decide(&pool, "alpha", theirs, true).await.unwrap());

        assert!(
            triage(
                &pool,
                "alpha",
                mine,
                Judgement::Flagged,
                &format!(
                    "{} o modelo respondeu e ninguém conseguiu ler",
                    crate::map::triage::DAEMON_MARK
                ),
                "cloud",
                "d1",
            )
            .await
            .unwrap()
        );
        assert!(
            triage(
                &pool,
                "alpha",
                theirs,
                Judgement::Flagged,
                "isto contradiz o que o módulo faz",
                "cloud",
                "d2",
            )
            .await
            .unwrap()
        );

        let read = judgements(&pool, "alpha").await.unwrap();
        let mark = |decision_id: i64| {
            read.iter()
                .find(|row| row.decision_id == decision_id)
                .expect("both judgements come back")
                .machine_written
        };

        assert!(
            mark(mine),
            "a sentence opening the daemon's mark is the daemon's"
        );
        assert!(
            !mark(theirs),
            "and everything else is the model's, or the mark means nothing"
        );
    }

    #[tokio::test]
    async fn a_project_nobody_triaged_has_no_last_run_and_one_that_was_has_one() {
        // The question is whether a run happened, which neither other reader can answer: a run
        // whose answers later went stale comes back empty from both, like a project never run.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;
        let _ = an_approved_decision(&pool, "beta").await;

        assert!(
            last_triaged(&pool, "alpha").await.unwrap().is_none(),
            "never run is a real answer and it is this one"
        );

        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Flagged,
                "vale o olhar",
                "cloud",
                "d1"
            )
            .await
            .unwrap()
        );

        let when = last_triaged(&pool, "alpha")
            .await
            .unwrap()
            .expect("a run happened");
        assert!(!when.is_empty());
        assert!(
            last_triaged(&pool, "beta").await.unwrap().is_none(),
            "and it reaches one project only, through the JOIN that is the whole isolation"
        );

        // Unfiltered by standing and retirement, because the run still happened; filtering would
        // make `None` mean "nothing it said still stands", which the counts already carry.
        sqlx::query("UPDATE map_decisions SET retired_at = ? WHERE id = ?")
            .bind("2026-08-26T12:00:00+00:00")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            last_triaged(&pool, "alpha").await.unwrap().as_deref(),
            Some(when.as_str()),
            "retiring the decision does not un-run the triager"
        );
        assert!(
            judgements(&pool, "alpha").await.unwrap().is_empty(),
            "while the map's own reader drops it, which is the asymmetry stated from the other side"
        );
    }

    #[tokio::test]
    async fn a_silencing_survives_the_decision_being_retired() {
        // `retired_at` is deliberately absent from this reader's `WHERE`, the one clause it does
        // not copy from [`approved`]: a silencing of a decision later retired is still something
        // the triager did.
        let pool = test_pool().await;
        let id = an_approved_decision(&pool, "alpha").await;
        assert!(
            triage(
                &pool,
                "alpha",
                id,
                Judgement::Silenced,
                "nada de estranho",
                "local",
                "d1"
            )
            .await
            .unwrap()
        );

        sqlx::query("UPDATE map_decisions SET retired_at = ? WHERE id = ?")
            .bind("2026-08-26T12:00:00+00:00")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();

        let pile = silencings(&pool, "alpha").await.unwrap().rows;

        assert_eq!(pile.len(), 1, "{pile:?}");
        assert_eq!(pile[0].reason, "nada de estranho");
        // Reported, not hidden: the pile says the decision is gone while still showing what was
        // said about it.
        assert!(
            pile[0].retired,
            "a reader that could not tell would present a withdrawn decision as a live one"
        );
        // And the map's own reader drops it, which is the asymmetry stated from the other side: a
        // retired decision is not in the map, so it has no standing there to be counted against.
        assert!(judgements(&pool, "alpha").await.unwrap().is_empty());
    }

    /// The baseline freezes once per project; the second freeze is a no-op that says so.
    #[tokio::test]
    async fn layers_freeze_once_and_a_second_freeze_changes_nothing() {
        let pool = test_pool().await;
        let layers = std::collections::BTreeMap::from([
            ("a.rs".to_string(), 1u32),
            ("b.rs".to_string(), 0u32),
        ]);
        let imports = vec![crate::map::Import {
            from: "a.rs".to_string(),
            to: "b.rs".to_string(),
        }];

        assert!(
            layer_baseline(&pool, "alpha")
                .await
                .unwrap()
                .layers
                .is_empty()
        );
        assert!(
            freeze_layers(&pool, "alpha", &layers, &imports)
                .await
                .unwrap()
        );

        let frozen = layer_baseline(&pool, "alpha").await.unwrap();
        assert_eq!(frozen.layers, layers);
        assert!(
            frozen
                .imports
                .contains(&("a.rs".to_string(), "b.rs".to_string()))
        );

        // A second freeze with a different tree writes nothing: the baseline is a portrait of
        // the moment it was taken.
        let other = std::collections::BTreeMap::from([("z.rs".to_string(), 5u32)]);
        assert!(!freeze_layers(&pool, "alpha", &other, &[]).await.unwrap());
        assert_eq!(layer_baseline(&pool, "alpha").await.unwrap(), frozen);

        // Another project is untouched by the first one's freeze.
        assert!(
            layer_baseline(&pool, "beta")
                .await
                .unwrap()
                .layers
                .is_empty()
        );
    }

    /// A re-freeze replaces the baseline and leaves the owner's moves alone.
    #[tokio::test]
    async fn a_refreeze_replaces_the_baseline_and_keeps_the_overrides() {
        let pool = test_pool().await;
        let first = std::collections::BTreeMap::from([("a.rs".to_string(), 1u32)]);
        let imports = vec![crate::map::Import {
            from: "a.rs".to_string(),
            to: "b.rs".to_string(),
        }];
        freeze_layers(&pool, "alpha", &first, &imports)
            .await
            .unwrap();
        set_layer_override(&pool, "alpha", "a.rs", Some(4))
            .await
            .unwrap();

        let second = std::collections::BTreeMap::from([
            ("a.rs".to_string(), 2u32),
            ("c.rs".to_string(), 0u32),
        ]);
        refreeze_layers(&pool, "alpha", &second, &[]).await.unwrap();

        let baseline = layer_baseline(&pool, "alpha").await.unwrap();
        assert_eq!(baseline.layers, second);
        assert!(baseline.imports.is_empty(), "{baseline:?}");
        assert_eq!(layer_overrides(&pool, "alpha").await.unwrap()["a.rs"], 4);

        // Another project is untouched.
        assert!(
            layer_baseline(&pool, "beta")
                .await
                .unwrap()
                .layers
                .is_empty()
        );
    }

    /// An override is stored, a second set replaces it, and a clear removes it.
    #[tokio::test]
    async fn a_layer_override_is_stored_replaced_and_cleared() {
        let pool = test_pool().await;
        assert!(layer_overrides(&pool, "alpha").await.unwrap().is_empty());

        set_layer_override(&pool, "alpha", "a.rs", Some(3))
            .await
            .unwrap();
        assert_eq!(layer_overrides(&pool, "alpha").await.unwrap()["a.rs"], 3);

        set_layer_override(&pool, "alpha", "a.rs", Some(8))
            .await
            .unwrap();
        let held = layer_overrides(&pool, "alpha").await.unwrap();
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(held["a.rs"], 8);

        set_layer_override(&pool, "alpha", "a.rs", None)
            .await
            .unwrap();
        assert!(layer_overrides(&pool, "alpha").await.unwrap().is_empty());
    }
}
