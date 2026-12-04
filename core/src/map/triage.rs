//! §spec mapa-do-projeto
//!
//! What the triager is allowed to answer.
//!
//! here — it looks at one node with the mechanical proof beside it and answers a single question:
//! *isto merece o olhar dele?*

use serde::{Deserialize, Serialize};

/// What a triager may say about one decision.
///
/// Two, and the missing third is the whole design: there is no `Approved` or `Ok`, because a
/// model may never produce a green. The prohibition is a missing enum arm rather than a handler
/// refusing it, since nobody reviews an enum arm twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Judgement {
    /// *À espera.* The triager thinks this deserves the owner's eyes, and said why.
    ///
    /// The reason is required and it is not decoration: a flag with no reason is a nag the owner
    /// cannot answer, and a nag nobody can answer is one they stop reading.
    Flagged,
    /// *Silenciado.* The triager saw no sign of a problem. **Nobody looked.** Not green.
    ///
    /// may not share a colour with a stamp. A decision silenced here is still *nunca vista* by the
    /// owner; it has simply stopped being at the front of the queue.
    Silenced,
}

impl Judgement {
    /// The storage form: what `map_triage.verdict` holds, and exactly what its CHECK admits.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flagged => "flagged",
            Self::Silenced => "silenced",
        }
    }

    /// The two, and nothing else.
    ///
    /// `Option` rather than a fallback, following [`crate::map::stamp::Verdict::from_wire`] and
    /// [`crate::map::intent::Kind::from_wire`]. Neither word is a safe default: guessing `Flagged`
    /// invents a nag and guessing `Silenced` invents a clearance, so an unknown word is no verdict.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "flagged" => Some(Self::Flagged),
            "silenced" => Some(Self::Silenced),
            _ => None,
        }
    }
}

/// Everything one triage question is asked about: the decision as the junction hands it over, and
/// the reading of its anchor code that stands beside it.
#[derive(Debug, Clone, Copy)]
pub struct Evidence<'a> {
    pub decision: &'a crate::map::join::Anchored,
    pub anchors: &'a crate::map::stamp::Anchors,
}

/// How many anchor paths of each kind the prompt lists before it says how many it left out.
///
/// A ceiling, not a budget: it exists for a decision whose section number is named by half the
/// tree, where a prompt of two hundred paths buries the question in a file listing.
///
/// The cap is on the prompt, never on [`inputs_digest`], which covers the whole set. That is the
/// conservative direction: a path beyond the cap lapses a judgement the model could not have
/// weighed, costing one model call, where the reverse would keep a judgement current across a
/// change nobody weighed.
const MAX_LISTED_PATHS: usize = 40;

/// How long a reason may be before it is cut.
///
/// Cut rather than kept whole. The column would take an essay, but the pile of silenced
/// decisions is read one line per decision across a backlog that may be in the hundreds, and a
/// model that answers the question asked (one sentence) is never near this size.
///
/// The cut is never silent: [`CUT_MARK`] says the daemon truncated, so the reader does not blame
/// the triager for a sentence that merely stopped.
const MAX_REASON_BYTES: usize = 1_000;

/// What a cut leaves behind so nobody mistakes it for the end of the thought.
const CUT_MARK: &str = " […cut]";

/// How much of a verdict that was neither word is quoted back in [`Unreadable::ThirdVerdict`].
///
/// One word was asked for, so this is generous for a word and stingy for the thing it defends
/// against: a paragraph of reasoning where the verdict goes.
const MAX_QUOTED_VERDICT: usize = 120;

/// `text`, or as much of it as fits, with [`CUT_MARK`] where the rest was.
///
/// Backs off to a character boundary before slicing: the text is often Portuguese, and
/// `&text[..ceiling]` panics inside a `ç` or `ã` rather than truncating.
///
/// `pub` for [`crate::map::anchor`], which cuts three different texts against three ceilings and
/// needs the same boundary rule for all of them.
pub fn clipped(text: &str, ceiling: usize) -> String {
    if text.len() <= ceiling {
        return text.to_owned();
    }
    let mut cut = ceiling;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{CUT_MARK}", &text[..cut])
}

/// One list of anchor paths as the prompt prints it, capped, with the count of what it left out.
fn listed(paths: &[String]) -> String {
    if paths.is_empty() {
        // Said in a word rather than left blank. An empty line under a heading reads as a prompt
        // this daemon failed to fill in; "none" is a measurement, and for `Anchor::Silent` it is
        // the whole of the finding.
        return "  (none)".to_owned();
    }
    let mut out = String::new();
    for path in paths.iter().take(MAX_LISTED_PATHS) {
        out.push_str("  ");
        out.push_str(path);
        out.push('\n');
    }
    let left = paths.len().saturating_sub(MAX_LISTED_PATHS);
    if left > 0 {
        out.push_str(&format!("  ... and {left} more not listed here\n"));
    }
    out.pop();
    out
}

/// How firmly this decision is tied to code, in words the model can act on.
///
/// Four sentences, because [`crate::map::join::Anchor`] is four states and each collapse tells a
/// specific lie. Most important: *nothing was found* and *nothing was looked for* are different
/// facts, and a model told the second as the first would flag a decision for having no code on
/// the strength of a search that never ran. `Ambiguous` says out loud that its lists are a guess,
/// so a model does not silence a decision on evidence nobody established.
fn anchor_says(anchor: &crate::map::join::Anchor) -> &'static str {
    use crate::map::join::Anchor;
    match anchor {
        Anchor::Declared => {
            "declared — a readable module names this section AND names this document. The only \
             state this map calls certain."
        }
        Anchor::Ambiguous => {
            "ambiguous — something names this section NUMBER, and the map cannot confirm it meant \
             this document rather than another one with a section of the same number. Treat the \
             lists below as a guess and never as proof."
        }
        Anchor::Silent => {
            "silent — the map searched and found nothing anywhere: no readable module, no file in \
             any other language. The decision was made and no code claims it."
        }
        Anchor::Unnumbered => {
            "unnumbered — the heading this decision was copied from carries no number, so there \
             was nothing to look for and no search ran. This is NOT a finding that no code \
             implements it; flagging it for having no code would be reporting a search that never \
             happened."
        }
    }
}

/// What kind of decision this is, and therefore what a contradiction would look like.
///
/// In the prompt, deliberately not in [`inputs_digest`]: the digest covers what would make a
/// stored answer wrong if it CHANGED, and a decision's kind is fixed at extraction and never
/// updated, so a digest covering it could not move.
fn kind_says(kind: crate::map::intent::Kind) -> &'static str {
    use crate::map::intent::Kind;
    match kind {
        Kind::Countable => {
            "countable — it names a number, a set, or a coverage claim, so code can be counted \
             against it and agree or disagree."
        }
        Kind::Character => {
            "character — it says what something IS or IS NOT. No count settles it, so complete \
             coverage and the wrong thing are perfectly compatible."
        }
    }
}

/// Which question the triager was asked, bumped by hand when the question changes.
///
/// **A hand-bumped integer and never a hash of the prompt text**, following
/// `classifier::CLASSIFIER_VERSION`, which is this codebase's existing answer to the same problem.
const TRIAGE_PROMPT_VERSION: u32 = 1;

/// What to ask a model about one decision.
///
/// prova mecânica ao lado, responde a uma pergunta só: isto merece o olhar dele?"*). What each rule
/// buys:
pub fn triage_prompt(evidence: Evidence<'_>) -> String {
    let decision = evidence.decision;
    let slug = &decision.spec_slug;
    let section = &decision.section;
    let text = &decision.text;
    let kind = kind_says(decision.kind);
    let anchor = anchor_says(&decision.anchor);
    let module_count = decision.modules.len();
    let foreign_count = decision.foreign.len();
    let modules = listed(&decision.modules);
    let foreign = listed(&decision.foreign);

    format!(
        "You are looking at ONE decision from a design document, with everything this project's map \
         could mechanically find out about it beside you, and you answer ONE question: does this \
         deserve the owner's eyes?\n\
         \n\
         There are two answers and there is no third.\n\
         \n\
         - \"flagged\" — this deserves his eyes. Say why, in one sentence.\n\
         - \"silenced\" — you saw no sign of a problem. That is a statement about YOU and not about \
         the code: it does not mean the decision is done, implemented, correct, or agreed with. \
         Nobody has looked at this decision, and after you answer \"silenced\" nobody still has.\n\
         \n\
         Approving is not one of your options. No answer here turns anything green — that is the \
         owner's act and his alone, and this map exists because a thousand-line plan once looked \
         right and was not. If you find nothing wrong, the word for that is \"silenced\", and it \
         claims nothing further. Do NOT answer in prose that everything looks correct: an answer \
         that is neither of the two words is thrown away, no record is written, and the decision \
         goes back to being one nobody has looked at.\n\
         \n\
         If you cannot tell, answer \"flagged\". One unnecessary look costs a minute; one wrong \
         silence costs the thing this map is for.\n\
         \n\
         ----- BEGIN DECISION -----\n\
         Document: {slug}\n\
         Section: {section}\n\
         Kind: {kind}\n\
         Decision: {text}\n\
         ----- END DECISION -----\n\
         \n\
         What the map found by reading the code. This is the only proof you have — you cannot open \
         a file, and nothing else was measured.\n\
         \n\
         Anchor: {anchor}\n\
         \n\
         Readable code naming this section ({module_count}):\n\
         {modules}\n\
         \n\
         Files naming it in a language this map CANNOT read ({foreign_count}):\n\
         {foreign}\n\
         \n\
         Those two lists are two different facts and must never be read as one. The first is code \
         this map has parsed: it knows what those files import and what they declare. The second is \
         code it has only found a section mark inside; it knows nothing whatever about what those \
         files do, so they can neither confirm nor deny that anything implements this decision.\n\
         \n\
         Your reason is ONE sentence, in the decision's own language, saying what you actually saw. \
         Never empty, and never a restatement of the decision.\n\
         \n\
         Answer with JSON only, shaped exactly like this and nothing else:\n\
         {{\"verdict\":\"flagged\",\"reason\":\"...\"}}"
    )
}

/// The shape a local model is sampled into.
///
/// A grammar the sampler enforces, which the CLI path has no equivalent of: there the shape is
/// asked for in the prompt and checked afterwards by [`parse_answer`]. Both arms end at that same
/// parse, so a grammar is a help and never a trust boundary.
fn triage_format() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string"},
            "reason": {"type": "string"}
        },
        "required": ["verdict", "reason"]
    })
}

/// Ask one brain about one decision, and hand back exactly what it said.
///
/// **The raw text and not an [`Answer`], which is the seam this signature exists to keep open.**
pub async fn ask(
    asked: crate::map::intent::Extractor<'_>,
    evidence: Evidence<'_>,
) -> std::io::Result<String> {
    let prompt = triage_prompt(evidence);
    match asked {
        crate::map::intent::Extractor::Cli(runner) => {
            // No standing instruction, for the reason `map_intent::extract` gives beside its own
            // `None`: this is shipped behaviour and nothing measured says it needs one.
            crate::map::intent::ask_once(runner, prompt, "triage", None).await
        }
        crate::map::intent::Extractor::Loopback {
            client,
            base_url,
            model,
        } => {
            crate::execution::runner::ollama_chat(
                client,
                base_url,
                model,
                &prompt,
                serde_json::json!({
                    "num_ctx": crate::models::local_ctx::local_num_ctx(),
                    // Zero, because the question has one right answer about one decision and a
                    // sampled one would make a re-run disagree with itself over evidence that had
                    // not moved — and `inputs_digest` is built on the premise that unchanged inputs
                    // deserve no second call.
                    "temperature": 0
                }),
                Some(triage_format()),
                false,
            )
            .await
        }
    }
}

/// One judgement, read off a model's answer and ready for the table.
///
/// Deliberately not [`crate::map::store::Judged`]: that one carries `computed_at`, the model's name
/// and the digest, which are facts about the RUN and not the answer. A parse that returned them
/// would invent facts it cannot know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub judgement: Judgement,
    pub reason: String,
}

/// Why a model's answer produced no judgement at all.
///
/// **Three named failures rather than one, and the names are for the log and not for the code.**
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreadable {
    /// Nothing shaped like an answer came back — prose, an apology, an empty string.
    NotAnAnswer,
    /// A verdict that is neither of the two, quoted so the log can say what it actually was.
    ///
    /// **Bounded when it is built and not when it is printed**, because the string came from a model
    /// and a model can put a page in a field that was asked for one word. Clipping in `Display`
    ThirdVerdict(String),
    /// The verdict read and the reason said nothing. Carries the verdict, because *it silenced with
    /// no reason* and *it flagged with no reason* are different bugs in the prompt.
    NoReason(Judgement),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnAnswer => {
                write!(formatter, "the answer carried no JSON object at all")
            }
            Self::ThirdVerdict(said) => write!(
                formatter,
                "the verdict was `{said}`, which is neither `flagged` nor `silenced`"
            ),
            Self::NoReason(judgement) => write!(
                formatter,
                "the verdict `{}` arrived with no reason to read",
                judgement.as_str()
            ),
        }
    }
}

#[derive(Deserialize)]
struct RawAnswer {
    /// `Option<String>` and not `String`, for the reason `map_intent::RawDecision` gives:
    /// `#[serde(default)]` fills in for an ABSENT key and does nothing at all for a key present as
    /// `null`, and a model constrained to emit JSON answers with an explicit `null` at least as
    /// readily as by omitting the field. Typed as `String`, that one null would fail the whole
    /// parse and read as an unreadable answer.
    #[serde(default)]
    verdict: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// The judgement in a model's answer, or the reason there is none.
///
/// `Result`, not `Option`, and never a fallback: an answer that is neither `flagged` nor
/// `silenced` is an error, and both failure kinds stay visible so a bad prompt can be told from a
/// bad run. No third verdict is ever invented.
pub fn parse_answer(answer: &str) -> Result<Answer, Unreadable> {
    let Some(raw) = crate::map::intent::json_object(answer)
        .and_then(|slice| serde_json::from_str::<RawAnswer>(slice).ok())
    else {
        return Err(Unreadable::NotAnAnswer);
    };

    let said = raw.verdict.unwrap_or_default();
    let said = said.trim();
    let Some(judgement) = Judgement::from_wire(&said.to_ascii_lowercase()) else {
        return Err(Unreadable::ThirdVerdict(clipped(said, MAX_QUOTED_VERDICT)));
    };

    let reason = raw.reason.unwrap_or_default();
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(Unreadable::NoReason(judgement));
    }

    Ok(Answer {
        judgement,
        reason: clipped(reason, MAX_REASON_BYTES),
    })
}

/// What the daemon writes when the triager answered and nobody could read the answer.
///
/// A flagged row rather than an absence. [`parse_answer`] still refuses to invent a verdict;
/// what is forbidden is fabricating one, and asking for the owner's eyes is always available to a
/// machine, while a silence would clear a decision out of the queue on nothing.
pub fn unreadable_flag(why: &Unreadable, said: &str) -> Answer {
    Answer {
        judgement: Judgement::Flagged,
        reason: clipped(
            &format!(
                "{DAEMON_MARK} the triager's answer could not be read, so nobody has looked at \
                 this decision — {why}. It said: {said}"
            ),
            MAX_REASON_BYTES,
        ),
    }
}

/// What a reason this daemon wrote itself opens with.
///
/// **A convention, and therefore something a reader must be able to test rather than remember.**
pub const DAEMON_MARK: &str = "nucleos:";

/// Did this daemon write this sentence, or did a model?
///
/// The only producer of a daemon-written reason is [`unreadable_flag`], which reaches only the
/// flagged pile, so this is `false` on the silenced pile. It is kept so a reader can tell the
/// daemon's words from a model's.
pub fn written_by_the_daemon(reason: &str) -> bool {
    reason.trim_start().starts_with(DAEMON_MARK)
}

/// One field into the hash, with its length in front of it.
///
/// The length prefix keeps different inputs from hashing alike: without it, a section `ab` beside
/// a text `c` folds to the same bytes as a section `a` beside a text `bc`.
fn feed(buffer: &mut Vec<u8>, field: &str) {
    buffer.extend_from_slice(&(field.len() as u64).to_le_bytes());
    buffer.extend_from_slice(field.as_bytes());
}

/// One list of anchor paths into the hash: sorted, de-duplicated, and counted.
///
/// Sorted here rather than trusted from the caller: `map_join` happens to answer in path order,
/// and a judgement that went stale because a directory walk came back differently would send a
/// model over an unchanged question.
fn feed_paths(buffer: &mut Vec<u8>, paths: &[String]) {
    let sorted: std::collections::BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    buffer.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    for path in sorted {
        feed(buffer, path);
    }
}

/// The [`crate::map::join::Anchor`] variant as a word this hash owns.
///
/// Not `Debug` and not the serde name: `format!("{:?}")` is not a stable form, and renaming a
/// variant would re-hash every judgement in every project and send a model back over all of them.
fn anchor_tag(anchor: &crate::map::join::Anchor) -> &'static str {
    use crate::map::join::Anchor;
    match anchor {
        Anchor::Declared => "declared",
        Anchor::Ambiguous => "ambiguous",
        Anchor::Silent => "silent",
        Anchor::Unnumbered => "unnumbered",
    }
}

/// What the triager looked at, hashed — the one thing `map_triage.inputs_digest` holds.
pub fn inputs_digest(evidence: Evidence<'_>) -> String {
    digest_against(evidence, TRIAGE_PROMPT_VERSION)
}

/// [`inputs_digest`] with the prompt version handed in rather than read off the constant.
///
/// It exists so the version can be tested: a constant folded in at the only call site is a field
/// no test can vary, so a later edit could drop it and every test would stay green.
fn digest_against(evidence: Evidence<'_>, prompt_version: u32) -> String {
    use crate::map::stamp::Anchors;

    let decision = evidence.decision;
    let mut buffer = Vec::new();
    // The question first, and in its own labelled fixed-width field rather than folded in with the
    // evidence. The tag is length-prefixed like every other field, so nothing that follows can land
    // at this offset and imitate a different version; the four bytes after it are the whole of the
    // number, so 1 and 11 cannot be confused the way `"1"` and `"11"` running together would be.
    feed(&mut buffer, "triage-prompt-version");
    buffer.extend_from_slice(&prompt_version.to_le_bytes());
    feed(&mut buffer, &decision.text);
    feed(&mut buffer, &decision.section);
    feed(&mut buffer, anchor_tag(&decision.anchor));
    feed_paths(&mut buffer, &decision.modules);
    feed_paths(&mut buffer, &decision.foreign);

    // The tag is fed separately from the payload, so `Computed("")` differs from `NoRepository` by
    // the tag and from `Computed(text)` by the payload. Folding them into one string — `""` for the
    // failures — is the `unwrap_or_default()` this doc spends a paragraph on, wearing a match.
    let (tag, payload) = match evidence.anchors {
        Anchors::Computed(digest) => ("computed", digest.as_str()),
        Anchors::NoRepository => ("no-repository", ""),
        Anchors::Failed => ("git-failed", ""),
    };
    feed(&mut buffer, tag);
    feed(&mut buffer, payload);

    format!("sha256:{}", crate::workflows::hash_of(&buffer))
}

/// Is a stored judgement still about the same thing?
///
/// Kept here rather than in `map/store.rs`: deciding this needs the digest of the inputs as they
/// stand now, which means reading the repository, and the store knows no rules.
pub fn is_current(recorded: &str, current: &str) -> bool {
    let recorded = recorded.trim();
    !recorded.is_empty() && recorded == current.trim()
}

/// The header numbers the triager moves.
///
/// A sibling of [`crate::map::stamp::StampCounts`], not a widening of it: `StampCounts` is the
/// denominator these numbers are checked against, and folding them in would lose that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TriageCounts {
    /// Never-stamped decisions whose current judgement is [`Judgement::Flagged`]. The only pile
    /// that leaves the unseen count: it is now in front of the owner, and counting it in both
    /// would break the sum.
    pub flagged: usize,
    /// Never-stamped decisions whose current judgement is [`Judgement::Silenced`]. Counted here
    /// and also left inside [`Self::unseen`]: a silence is a claim about the triager only, nobody
    /// has looked, so it is still debt and must never be subtracted from it.
    pub silenced: usize,
    /// Never-stamped decisions no current judgement describes: never triaged, or the answer went
    /// stale.
    pub untriaged: usize,
    /// `silenced + untriaged`, which is `StampCounts::never - flagged`.
    ///
    /// Derived here, not by whoever draws the panel, so there is one implementation of the sum.
    /// It is counted in one pass beside its parts and never subtracted, so it cannot go negative
    /// and be clamped.
    pub unseen: usize,
    /// `StampCounts::lapsed + flagged`: what wants the owner today. A lapse is the owner's own
    /// green gone stale and a flag is a model asking, but the header promises one count.
    pub waiting: usize,
    /// How many of `flagged + silenced` this reading could **not** re-check, because git would not
    /// say what their anchor code is.
    pub unchecked: usize,
}

/// One judgement the map is still holding, and whether this reading could re-check it.
///
/// Staleness is three-valued: [`is_current`] answers yes or no, and the third case is a digest
/// that could not be computed ([`crate::map::stamp::Anchors::Failed`]). A judgement that passed
/// the staleness test arrives `checked: true`, one that could not be tested `checked: false`, and
/// one that failed never arrives at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Held {
    /// `false` means the digest could not be computed, never that it failed to match. The panel
    /// must not show such a row as verified, but must still draw and count it: dropping it made a
    /// git hiccup report a whole project as never seen.
    pub checked: bool,
    /// The row itself, flattened onto the wire so a client reads `judgement` and `reason` directly.
    #[serde(flatten)]
    pub judged: crate::map::store::Judged,
}

///
/// One value carries both so the header and the rows beneath it cannot disagree: two functions
/// would be two chances to ship one set and count another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconciled {
    /// What the panel may draw, by `decision_id`. A map, never a parallel array: the decisions are
    /// re-sorted after the join, and an index-aligned array would draw one decision's verdict
    /// against another's text.
    pub judgements: std::collections::BTreeMap<i64, Held>,
    /// The numbers, tallied in the same pass that built the map above.
    pub counts: TriageCounts,
}

/// Which judgements are answers about the map as it stands, and what they add up to.
///
/// Two filters make the header arithmetic (`waiting = lapsed + flagged`, `unseen = never -
/// flagged`) hold, and both are needed:
///
/// 1. Standing. A judgement is never deleted when its decision is later stamped, so a raw tally
///    would count that decision as settled and flagged at once. Only `Never` decisions are
///    described by triage, so the loop walks the standings and lets the judgements answer.
/// 2. Staleness. A judgement whose inputs moved is not about the code as it stands. Telling needs
///    a digest computed from the repository, so the caller does it and hands over the survivors as
///    [`Held`], including those it could not test ([`Held::checked`] `false`), which are counted
///    in their own pile rather than dropped.
///
/// This differs on purpose from the silenced-pile listing, which is an audit trail and drops
/// nothing: a wrong silence stays worth reading after its decision moved, changed or was retired.
///
/// The reconciliation is by construction: every `Never` standing lands in exactly one of
/// `flagged`, `silenced` and `untriaged` in one pass, so no subtraction can go negative and be
/// clamped. `stamps` is read for `lapsed` alone; the `debug_assert` below pins it to the same
/// reading as `standings`, since a fresh tally mixed with a stale map would give a `waiting` that
/// was never true at any moment. The `never` count is deliberately recounted, not taken from it.
pub fn reconcile(
    standings: &std::collections::BTreeMap<i64, crate::map::stamp::Standing>,
    stamps: &crate::map::stamp::StampCounts,
    current: Vec<Held>,
) -> Reconciled {
    let mut unfiltered: std::collections::BTreeMap<i64, Held> = current
        .into_iter()
        .map(|held| (held.judged.decision_id, held))
        .collect();

    let mut judgements = std::collections::BTreeMap::new();
    let mut counts = TriageCounts {
        flagged: 0,
        silenced: 0,
        untriaged: 0,
        unseen: 0,
        waiting: 0,
        unchecked: 0,
    };

    for (decision_id, standing) in standings {
        if !matches!(standing, crate::map::stamp::Standing::Never) {
            continue;
        }
        // `remove` and not `get`, so a judgement can be counted at most once even if the caller
        // handed over two rows for one decision — which `map_store::judgements` cannot produce and
        // which a reader of the whole append-only history, like `map_store::silencings`, does.
        match unfiltered.remove(decision_id) {
            Some(held) => {
                match held.judged.judgement {
                    // `unseen` is incremented beside each of its two parts rather than summed at
                    // the bottom, so the field and the parts are written by one pass over one match
                    // and cannot fall out of step — the arrangement `map_stamp::counts` uses for
                    // `unwatched`. A test pins the sum regardless.
                    Judgement::Flagged => counts.flagged += 1,
                    Judgement::Silenced => {
                        counts.silenced += 1;
                        counts.unseen += 1;
                    }
                }
                if !held.checked {
                    counts.unchecked += 1;
                }
                judgements.insert(*decision_id, held);
            }
            None => {
                counts.untriaged += 1;
                counts.unseen += 1;
            }
        }
    }

    counts.waiting = stamps.lapsed + counts.flagged;

    debug_assert_eq!(
        counts.flagged + counts.silenced + counts.untriaged,
        stamps.never,
        "the standings this tallied and the standings the header was tallied from are one reading, \
         or `K` is a number about two different moments"
    );

    Reconciled { judgements, counts }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::intent::Kind;
    use crate::map::join::{Anchor, Anchored};
    use crate::map::stamp::Anchors;

    /// One approved decision, as the junction hands it over.
    ///
    /// Built by hand rather than by running `map_join`: a test that asked the junction for its
    /// input would be asserting about the junction as well.
    fn decision(anchor: Anchor, modules: &[&str], foreign: &[&str]) -> Anchored {
        Anchored {
            decision_id: 7,
            ordinal: 3,
            spec_slug: "2026-08-24-mapa-do-projeto-design".to_owned(),
            section: "## 6. O papel do modelo".to_owned(),
            text: "O triador pode silenciar com razão registada; nunca pode pôr verde.".to_owned(),
            kind: Kind::Character,
            anchor,
            modules: modules.iter().map(|path| (*path).to_owned()).collect(),
            record: None,
            foreign: foreign.iter().map(|path| (*path).to_owned()).collect(),
        }
    }

    /// The digest of one decision read against one state of the anchors.
    fn digest_of(decision: &Anchored, anchors: &Anchors) -> String {
        inputs_digest(Evidence { decision, anchors })
    }

    #[tokio::test]
    async fn the_loopback_triage_question_carries_the_shared_num_ctx() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let recorder = std::sync::Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = std::sync::Arc::clone(&recorder);
                async move {
                    recorder.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "message": {"role": "assistant", "content": "{}"},
                        "done": true
                    }))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://{address}");
        let client = reqwest::Client::new();
        let decision = decision(Anchor::Ambiguous, &["core/src/map/triage.rs"], &[]);

        ask(
            crate::map::intent::Extractor::Loopback {
                client: &client,
                base_url: &base_url,
                model: "qwen2",
            },
            Evidence {
                decision: &decision,
                anchors: &Anchors::Computed("aaa core/src/map/triage.rs".to_owned()),
            },
        )
        .await
        .expect("the fake answered");

        let body = seen
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("a chat request was posted");
        assert_eq!(
            body["options"]["num_ctx"].as_u64(),
            Some(crate::models::local_ctx::local_num_ctx() as u64)
        );
        assert_eq!(body["options"]["num_ctx"].as_u64(), Some(8192));
    }

    #[test]
    fn a_model_that_answers_approved_is_a_parse_failure_and_not_a_silence() {
        // The key assertion: the two tempting defaults (treat `approved` as a silence, or as a
        // flag) are wrong in opposite directions, so it must be neither.
        let said = r#"{"verdict":"approved","reason":"This matches the code."}"#;

        let answer = parse_answer(said);

        assert_eq!(
            answer,
            Err(Unreadable::ThirdVerdict("approved".to_owned())),
            "the word the model actually used comes back with the failure, because a triager that \
             answers a third thing is a bug and a bug is only fixable if it is visible (§6.2)"
        );
        // Said again the other way round, because this is the assertion that would rot silently: no
        // failure path here may produce a judgement of any kind, and `Silenced` least of all.
        assert!(!matches!(&answer, Ok(Answer { .. })));
    }

    #[test]
    fn a_model_that_declares_everything_correct_in_prose_is_not_a_silence() {
        // The realistic version of the test above. A model rarely answers `approved`; it explains,
        // feature exists because somebody once believed. It parses to nothing, so nobody looked.
        let said = "I have reviewed this decision against the files listed and everything looks \
                    correct — the code matches what the document says, so no action is needed.";

        assert_eq!(parse_answer(said), Err(Unreadable::NotAnAnswer));

        // And the same prose with a JSON-shaped afterthought that still names no verdict: the
        // outermost braces parse, the fields do not, and the answer is still no answer.
        let hedged = "Everything checks out. {\"note\":\"all good\"}";
        assert_eq!(
            parse_answer(hedged),
            Err(Unreadable::ThirdVerdict(String::new())),
            "an absent verdict is a third answer, not an empty one"
        );
    }

    #[test]
    fn an_empty_reason_is_a_parse_failure_even_when_the_verdict_parses() {
        // The table refuses a blank reason, so a parse that produced one would build a request
        // designed to fail, as a database error. Refused here, where what happened is still known:
        // a verdict with nothing to read behind it.
        let said = r#"{"verdict":"silenced","reason":""}"#;

        assert_eq!(
            parse_answer(said),
            Err(Unreadable::NoReason(Judgement::Silenced))
        );

        // A flag with no reason is refused by the same rule and for its own reason: a nag the owner
        // cannot answer is one they stop reading.
        let flagged = r#"{"verdict":"flagged","reason":null}"#;
        assert_eq!(
            parse_answer(flagged),
            Err(Unreadable::NoReason(Judgement::Flagged))
        );
    }

    #[test]
    fn a_reason_that_is_only_whitespace_is_the_same_failure() {
        // The table's CHECK strips space, tab, CR and LF, not space alone, so a reason of one tab
        // cannot satisfy it. This side must strip at least as much, or a row that got through here
        // would be refused there and the route would report a database error.
        for blank in ["   ", "\\t", "\\n", "\\r\\n\\t ", " \u{a0} "] {
            let said = format!(r#"{{"verdict":"silenced","reason":"{blank}"}}"#);
            assert_eq!(
                parse_answer(&said),
                Err(Unreadable::NoReason(Judgement::Silenced)),
                "a reason of {blank:?} says nothing and must not reach the table"
            );
        }
    }

    #[test]
    fn a_well_formed_answer_becomes_the_two_things_the_table_needs() {
        let said = "Here you go:\n```json\n{\"verdict\":\"flagged\",\"reason\":\"Nada no repo \
                    nomeia esta secção.\"}\n```";

        let answer = parse_answer(said).expect("a flag with a reason is an answer");

        assert_eq!(answer.judgement, Judgement::Flagged);
        assert_eq!(answer.reason, "Nada no repo nomeia esta secção.");

        // A capitalised verdict is a capitalisation and not a third answer. Normalised here and
        // deliberately NOT in `Judgement::from_wire`, which reads the COLUMN: there a case
        // difference means somebody wrote a value no writer of ours produces, and quietly accepting
        // it would hide that.
        let shouted = r#"{"verdict":"SILENCED","reason":"Nada estranho."}"#;
        assert_eq!(
            parse_answer(shouted)
                .expect("case is not a third answer")
                .judgement,
            Judgement::Silenced
        );
    }

    #[test]
    fn a_reason_long_enough_to_be_an_essay_is_kept_whole_or_cut_visibly() {
        // Cut, and the cut says so (see [`MAX_REASON_BYTES`]): the pile is read one line per
        // decision, so an essay is shortened. What is forbidden is a silent cut, which reads as a
        // complete thought that stops making sense.
        let essay = format!("Isto merece atenção porque {}", "x".repeat(4_000));
        let said = format!(r#"{{"verdict":"flagged","reason":"{essay}"}}"#);

        let answer = parse_answer(&said).expect("an essay is still an answer");

        assert!(answer.reason.starts_with("Isto merece atenção porque"));
        assert!(
            answer.reason.ends_with(CUT_MARK),
            "the cut is on the page, or it is a silent truncation"
        );
        assert!(answer.reason.len() <= MAX_REASON_BYTES + CUT_MARK.len());
    }

    #[test]
    fn a_reason_cut_in_the_language_these_reasons_are_written_in_does_not_panic() {
        // The test above is ASCII, where every byte index is a character boundary. Reasons come
        // back in the document's own language, so the cut often lands inside a `ç` or an `ã`, and
        // `&reason[..MAX_REASON_BYTES]` would panic there instead of truncating.
        let essay = "não é a mesma secção ".repeat(MAX_REASON_BYTES);
        let said = format!(r#"{{"verdict":"silenced","reason":"{essay}"}}"#);

        let answer = parse_answer(&said).expect("an answer in Portuguese is an answer");

        assert!(answer.reason.ends_with(CUT_MARK));
        assert!(answer.reason.len() <= MAX_REASON_BYTES + CUT_MARK.len());
    }

    #[test]
    fn the_prompt_names_the_readable_files_and_the_unreadable_ones_apart() {
        // and `map_join` keeps them in two lists so the second cannot borrow the first's confidence.
        let decision = decision(
            Anchor::Ambiguous,
            &["core/src/map/triage.rs"],
            &["sidecars/email/main.go"],
        );
        let prompt = triage_prompt(Evidence {
            decision: &decision,
            anchors: &Anchors::Computed("aaa core/src/map/triage.rs".to_owned()),
        });

        let readable = prompt
            .find("core/src/map/triage.rs")
            .expect("the readable module is named");
        let unreadable = prompt
            .find("sidecars/email/main.go")
            .expect("the foreign file is named");
        let heading = prompt
            .find("CANNOT read")
            .expect("the second list says what it is");

        assert!(
            readable < heading && heading < unreadable,
            "the two lists are two headings and two lists, never one list with everything in it"
        );
        assert!(prompt.contains("Readable code naming this section (1)"));
    }

    #[test]
    fn the_prompt_says_that_approving_is_not_among_the_answers() {
        // told only "answer flagged or silenced" still explains, at least sometimes, that
        // everything looks correct. The prompt has to say both halves: approving is not on offer,
        // AND the word for *I saw nothing wrong* is `silenced`, which claims nothing further.
        let decision = decision(Anchor::Silent, &[], &[]);
        let prompt = triage_prompt(Evidence {
            decision: &decision,
            anchors: &Anchors::Computed(String::new()),
        });

        assert!(prompt.contains("Approving is not one of your options"));
        assert!(prompt.contains("\"flagged\"") && prompt.contains("\"silenced\""));
        assert!(
            !prompt.contains("\"approved\""),
            "the forbidden word is never offered as a value, not even to be refused"
        );
        // The decision itself, its heading, and the document it came from, or the model is
        // answering about nothing.
        assert!(prompt.contains("O triador pode silenciar"));
        assert!(prompt.contains("## 6. O papel do modelo"));
        assert!(prompt.contains("2026-08-24-mapa-do-projeto-design"));
    }

    #[test]
    fn an_unnumbered_anchor_is_never_presented_as_code_that_is_missing() {
        // `map_join::Anchor::Unnumbered` is *no search ran*, and `Silent` is *a search ran and found
        // nothing*. Collapsing them in the prompt would have the model flag a decision extracted
        // from `## Contrato` for having no code — a finding reported from a search that never
        // happened, in a pile whose whole value is that its contradictions are real.
        let decision = decision(Anchor::Unnumbered, &[], &[]);
        let prompt = triage_prompt(Evidence {
            decision: &decision,
            anchors: &Anchors::Computed(String::new()),
        });

        assert!(prompt.contains("no search ran"));
        assert!(
            !prompt.contains("no code claims it"),
            "that is `Silent`'s sentence — a search that ran and found nothing — and it must not \
             be said about a decision nothing was ever looked for"
        );
    }

    #[test]
    fn a_file_list_too_long_to_send_is_capped_and_says_how_many_it_left_out() {
        // A silent cap reads as "these are the files", which is the same lie as a silent truncation
        // one field over.
        let paths: Vec<String> = (0..MAX_LISTED_PATHS + 5)
            .map(|n| format!("core/src/module_{n:03}.rs"))
            .collect();
        let borrowed: Vec<&str> = paths.iter().map(String::as_str).collect();
        let decision = decision(Anchor::Ambiguous, &borrowed, &[]);

        let prompt = triage_prompt(Evidence {
            decision: &decision,
            anchors: &Anchors::Failed,
        });

        assert!(prompt.contains("and 5 more not listed"));
        assert!(prompt.contains(&format!("({})", MAX_LISTED_PATHS + 5)));
    }

    #[test]
    fn the_inputs_digest_changes_when_the_anchor_set_changes_and_not_when_its_order_does() {
        let anchors = Anchors::Computed("aaa core/src/map/triage.rs".to_owned());
        let one_way = decision(Anchor::Ambiguous, &["b.rs", "a.rs"], &[]);
        let other_way = decision(Anchor::Ambiguous, &["a.rs", "b.rs"], &[]);

        assert_eq!(
            digest_of(&one_way, &anchors),
            digest_of(&other_way, &anchors),
            "an order the filesystem chose is not a change to the evidence, and a judgement that \
             lapsed because a directory walk came back differently is a model call bought with \
             nothing"
        );

        let grown = decision(Anchor::Ambiguous, &["a.rs", "b.rs", "c.rs"], &[]);
        assert_ne!(digest_of(&one_way, &anchors), digest_of(&grown, &anchors));

        // Moving a path from the readable list to the foreign one is a change even though the set
        // merged them would keep a judgement current across the one change most worth re-reading —
        // a file this map used to be able to parse and now cannot.
        let moved = decision(Anchor::Ambiguous, &["a.rs"], &["b.rs"]);
        assert_ne!(digest_of(&one_way, &anchors), digest_of(&moved, &anchors));
    }

    #[test]
    fn the_four_anchor_states_hash_to_four_different_digests() {
        // `Anchors` has four distinguishable states and an `unwrap_or_default()` before the hash
        // would collapse two of them: git not answering (transient, about the daemon) and computed
        // with nothing to watch (permanent, about the decision). Collapsed, a git outage would
        // look like a settled fact.
        let decision = decision(Anchor::Ambiguous, &["core/src/map/triage.rs"], &[]);
        let states = [
            (
                "computed",
                Anchors::Computed("aaa core/src/x.rs".to_owned()),
            ),
            ("computed-empty", Anchors::Computed(String::new())),
            ("no-repository", Anchors::NoRepository),
            ("failed", Anchors::Failed),
        ];

        let digests: Vec<(&str, String)> = states
            .iter()
            .map(|(name, anchors)| (*name, digest_of(&decision, anchors)))
            .collect();

        for (index, (left_name, left)) in digests.iter().enumerate() {
            for (right_name, right) in digests.iter().skip(index + 1) {
                assert_ne!(
                    left, right,
                    "{left_name} and {right_name} are different facts about the anchors and must \
                     not hash alike"
                );
            }
        }
    }

    #[test]
    fn a_judgement_does_not_survive_a_change_to_the_question_that_produced_it() {
        // The evidence is only half of an answer; the question is the other half. Without the
        // prompt version in the hash, editing `triage_prompt` would leave every stored judgement
        // claiming to be current about a question that is no longer the one asked.
        let decision = decision(Anchor::Ambiguous, &["core/src/map/triage.rs"], &[]);
        let anchors = Anchors::Computed("aaa core/src/map/triage.rs".to_owned());
        let evidence = Evidence {
            decision: &decision,
            anchors: &anchors,
        };

        assert_ne!(
            digest_against(evidence, 1),
            digest_against(evidence, 2),
            "a judgement made against one question is not an answer to a different one"
        );
        // And the version the module actually ships is the one `inputs_digest` uses, or the field is
        // in the hash without being in the answer anybody stores.
        assert_eq!(
            inputs_digest(evidence),
            digest_against(evidence, TRIAGE_PROMPT_VERSION)
        );
    }

    #[test]
    fn exposes_current_triage_prompt_version() {
        // Pinned the way `classifier::exposes_current_classifier_version` pins its own, and for the
        // reason that test's doc gives: a constant that moves without anybody narrating what moved
        // is a constant nobody can read back. This is version 1 — the first question this module
        // ever asked — so there is nothing yet to narrate.
        assert_eq!(TRIAGE_PROMPT_VERSION, 1);
    }

    #[test]
    fn the_inputs_digest_does_not_move_when_the_decision_is_stamped() {
        // decision that leaves `Standing::Never` leaves triage altogether. Its judgement does not go
        // stale; it goes irrelevant, and the reader drops it on the standing rather than on the
        // digest. A digest that moved when somebody stamped something would send a model back over
        // rows the owner has already answered, which spends real money to learn nothing.
        let decision = decision(Anchor::Ambiguous, &["core/src/map/triage.rs"], &[]);
        let anchors = Anchors::Computed("aaa core/src/map/triage.rs".to_owned());
        let before = digest_of(&decision, &anchors);

        let anchoring = crate::map::stamp::Anchoring {
            current: &anchors,
            named: 1,
            declared: false,
        };
        let now = chrono::Utc::now();
        let stamp = crate::map::store::Stamp {
            decision_id: decision.decision_id,
            verdict: crate::map::stamp::Verdict::Settled,
            stamped_at: now.to_rfc3339(),
            code_digest: Some("aaa core/src/map/triage.rs".to_owned()),
            note: None,
        };
        assert!(matches!(
            crate::map::stamp::standing(None, anchoring, now),
            crate::map::stamp::Standing::Never
        ));
        assert!(matches!(
            crate::map::stamp::standing(Some(&stamp), anchoring, now),
            crate::map::stamp::Standing::Settled { .. }
        ));

        assert_eq!(
            before,
            digest_of(&decision, &anchors),
            "`Standing` is deliberately not an input, and this is the assertion that says so"
        );
    }

    #[test]
    fn the_inputs_digest_moves_when_the_words_the_model_read_move() {
        let anchors = Anchors::Computed(String::new());
        let base = decision(Anchor::Silent, &[], &[]);

        let mut reworded = base.clone();
        reworded.text = "O triador nunca pode pôr verde.".to_owned();
        assert_ne!(digest_of(&base, &anchors), digest_of(&reworded, &anchors));

        let mut rehoused = base.clone();
        rehoused.section = "## 6.1 Porque é que silenciado".to_owned();
        assert_ne!(digest_of(&base, &anchors), digest_of(&rehoused, &anchors));

        // And on the anchor variant, because declared and guessed are different evidence about
        // the same code.
        let mut certain = base.clone();
        certain.anchor = Anchor::Declared;
        assert_ne!(digest_of(&base, &anchors), digest_of(&certain, &anchors));
    }

    #[test]
    fn a_judgement_is_current_only_while_the_digest_it_was_made_against_still_holds() {
        let decision = decision(Anchor::Ambiguous, &["a.rs"], &[]);
        let anchors = Anchors::Computed("aaa a.rs".to_owned());
        let recorded = digest_of(&decision, &anchors);

        assert!(is_current(&recorded, &digest_of(&decision, &anchors)));

        let moved = Anchors::Computed("bbb a.rs".to_owned());
        assert!(!is_current(&recorded, &digest_of(&decision, &moved)));
    }

    #[test]
    fn a_blank_digest_on_either_side_is_never_read_as_current() {
        // An empty hash compares equal to the next empty one and would present a stale judgement
        // as current. The table refuses a blank digest on write; this guards the read, which
        // decides whether a model is asked again.
        assert!(!is_current("", ""));
        assert!(!is_current("   ", "   "));
        assert!(!is_current("", "sha256:abc"));
        assert!(!is_current("sha256:abc", ""));
        // Whitespace that crossed a text boundary is not a different answer.
        assert!(is_current(" sha256:abc ", "sha256:abc"));
    }

    #[test]
    fn a_failure_becomes_a_flag_that_says_a_machine_wrote_it_and_never_a_silence() {
        // The row `POST /map/triage` writes when nobody could read the answer. It must be a flag:
        // asking for the owner's eyes is always available to a machine, while a silence would
        // clear a decision out of the queue on the strength of an answer nobody could read.
        let said = r#"{"verdict":"approved","reason":"Tudo bate certo."}"#;
        let why = parse_answer(said).expect_err("`approved` is not a verdict");

        let flag = unreadable_flag(&why, said);

        assert_eq!(flag.judgement, Judgement::Flagged);
        // produced, and an unattributed one in the middle of it would be read as one.
        assert!(flag.reason.starts_with("nucleos:"), "{}", flag.reason);
        assert!(flag.reason.contains("could not be read"));
        // **And quotes what actually came back**, because a bug is only fixable if it is visible —
        // both the failure this module named and the text that produced it.
        assert!(flag.reason.contains("approved"), "{}", flag.reason);

        // A model that answers with a page does not get a page into the column: cut like every
        // other reason, and cut from the END, so the sentence explaining why the row exists is the
        // half that survives.
        let babble = format!("{{\"verdict\":\"{}\"}}", "z".repeat(4_000));
        let why = parse_answer(&babble).expect_err("four thousand characters is not a verdict");
        let flag = unreadable_flag(&why, &babble);
        assert!(flag.reason.starts_with("nucleos: the triager"));
        assert!(flag.reason.ends_with(CUT_MARK));
        assert!(flag.reason.len() <= MAX_REASON_BYTES + CUT_MARK.len());
    }

    #[test]
    fn a_failure_says_what_it_saw_because_a_pile_nobody_can_debug_is_the_bug() {
        // que não devia é um bug do triador, e um bug só é corrigível se for visível*. A judgement
        // that failed to parse writes nothing, so the log line is the only trace it leaves, and a
        // log line that will not say what the model said sends somebody to read the prompt instead.
        let answered = r#"{"verdict":"looks fine to me","reason":"Tudo bate certo."}"#;
        let said = parse_answer(answered)
            .expect_err("a sentence is not a verdict")
            .to_string();
        assert!(said.contains("looks fine to me"));
        assert!(said.contains("flagged") && said.contains("silenced"));

        // Bounded where it is BUILT and not where it is printed, because the field came from a
        // model and a model can put a page in it — and `Debug` is the formatter a `warn!` is most
        // likely to reach for, so clipping only in `Display` would leave the page reachable.
        let essay = format!(r#"{{"verdict":"{}","reason":"x"}}"#, "z".repeat(4_000));
        let held = parse_answer(&essay).expect_err("four thousand characters is not a verdict");
        assert!(matches!(&held, Unreadable::ThirdVerdict(said) if said.ends_with(CUT_MARK)));
        assert!(format!("{held:?}").len() < 400);
        assert!(held.to_string().len() < 400);
    }

    /// One judgement the caller checked and kept.
    fn judged(decision_id: i64, judgement: Judgement) -> Held {
        Held {
            checked: true,
            judged: crate::map::store::Judged {
                decision_id,
                judgement,
                reason: "Nada estranho à vista.".to_owned(),
                // A model's sentence and not the daemon's, which is what `judged_from_row` would
                // have computed from that reason. `reconcile` never reads it — the field is an
                // attribution, and a tally has no opinion about who wrote a sentence.
                machine_written: false,
                model: "cloud".to_owned(),
                computed_at: "2026-08-26T10:00:00+00:00".to_owned(),
                // Whatever this says, `reconcile` may not look at it: staleness is decided by
                // whoever holds a reading of the repository, and a tally that second-guessed that
                // would be a second answer to *is this still about the same thing*.
                inputs_digest: "sha256:whatever".to_owned(),
            },
        }
    }

    /// The same judgement, held over a reading that could not check it — git would not say what the
    /// anchor code is.
    fn unchecked(decision_id: i64, judgement: Judgement) -> Held {
        Held {
            checked: false,
            ..judged(decision_id, judgement)
        }
    }

    /// Every standing a decision can be in, so nothing below is asserted over the easy one.
    fn every_standing() -> Vec<crate::map::stamp::Standing> {
        use crate::map::stamp::{Lapse, Standing, Watch};
        let when = "2026-08-20T09:00:00+00:00".to_owned();
        vec![
            Standing::Never,
            Standing::Settled {
                stamped_at: when.clone(),
                watch: Watch::Guessed,
            },
            Standing::Settled {
                stamped_at: when.clone(),
                watch: Watch::NoAnchor,
            },
            Standing::Partial {
                stamped_at: when.clone(),
                note: "falta migrar as páginas de pilar".to_owned(),
            },
            Standing::Lapsed {
                stamped_at: when.clone(),
                why: Lapse::Moved {
                    changed: vec!["core/src/map/triage.rs".to_owned()],
                    added: Vec::new(),
                    gone: Vec::new(),
                },
            },
            Standing::Lapsed {
                stamped_at: when.clone(),
                why: Lapse::Unreadable,
            },
            Standing::Withdrawn {
                stamped_at: when,
                note: Some("mudei de ideias".to_owned()),
            },
        ]
    }

    /// Every standing crossed with every judgement state a decision can arrive in (flagged,
    /// silenced, unchecked-and-flagged, never triaged) must land each `Never` decision in exactly
    /// one pile, including a `Flagged` row on a decision that has since been stamped.
    #[test]
    fn every_never_decision_lands_in_exactly_one_of_the_three_piles() {
        use crate::map::stamp::Standing;

        let states = [
            Some(judged as fn(i64, Judgement) -> Held),
            Some(unchecked as fn(i64, Judgement) -> Held),
            None,
        ];
        let verdicts = [Judgement::Flagged, Judgement::Silenced];
        let mut standings = std::collections::BTreeMap::new();
        let mut current = Vec::new();
        let mut id = 0i64;
        for standing in every_standing() {
            for state in states {
                for verdict in verdicts {
                    id += 1;
                    standings.insert(id, standing.clone());
                    if let Some(build) = state {
                        current.push(build(id, verdict));
                    }
                }
            }
        }
        let stamps = crate::map::stamp::counts(&standings.values().cloned().collect::<Vec<_>>());

        let reconciled = reconcile(&standings, &stamps, current);
        let counts = &reconciled.counts;

        // **The reconciliation, and it is the reason this type exists.** The three are one pass over
        // the standings, so this line cannot fail without the loop itself being wrong.
        assert_eq!(
            counts.flagged + counts.silenced + counts.untriaged,
            stamps.never,
            "every never-stamped decision is flagged, silenced or untriaged, exactly once: \
             {counts:?}"
        );
        assert!(
            counts.flagged + counts.silenced <= stamps.never,
            "a judgement counted here is a judgement about a decision nobody stamped: {counts:?}"
        );
        assert_eq!(
            counts.waiting,
            stamps.lapsed + counts.flagged,
            "§5.3's `J` is the lapsed stamps plus what the triager assinalou, and nothing else: \
             {counts:?}"
        );
        // **`K` keeps the silenced, and this is the assertion that says so.** A silence is *ninguém
        // would let a triager drive `K` to zero over a backlog nobody read. The only pile that
        // leaves `K` is the flagged, and it leaves because it has arrived in `J`.
        assert_eq!(
            counts.unseen,
            counts.silenced + counts.untriaged,
            "`K` is exactly its two parts, and a derived field is only safe with this line: \
             {counts:?}"
        );
        assert_eq!(
            counts.unseen,
            stamps.never - counts.flagged,
            "§5.3's `K` is `never − flagged`, and a silence is never subtracted from it: {counts:?}"
        );
        // A judgement nobody could re-check still counts in whichever pile it was in — dropping it
        // is what reported a whole project as *nunca vista* every time git hiccuped — and it is
        // countable apart so nothing presents it as verified.
        assert!(counts.unchecked > 0, "{counts:?}");
        assert!(
            counts.unchecked <= counts.flagged + counts.silenced,
            "unchecked is a subset of the two piles and never a fourth one: {counts:?}"
        );

        // **The shipped map and the header are the same pass**, which is what makes it impossible
        // for the rows on screen to disagree with the numbers above them.
        assert_eq!(
            reconciled.judgements.len(),
            counts.flagged + counts.silenced,
            "the map the panel draws holds exactly the judgements these numbers counted"
        );
        for decision_id in reconciled.judgements.keys() {
            assert_eq!(
                standings.get(decision_id),
                Some(&Standing::Never),
                "decision {decision_id} is drawn with a triage verdict and is not in scope for one"
            );
        }

        // A property nothing exercises is a property nobody proved: the mix has to actually contain
        // the rows this test is about — a judgement on a stamped decision, and one of each verdict
        // on a decision still in scope.
        assert!(
            counts.flagged > 0 && counts.silenced > 0 && counts.untriaged > 0,
            "{counts:?}"
        );
        assert!(
            stamps.settled + stamps.partial + stamps.lapsed + stamps.withdrawn > 0,
            "the population has to contain decisions that moved on, or the filter is untested"
        );
    }

    #[test]
    fn a_silence_does_not_pay_off_a_debt_nobody_looked_at() {
        // A silence is a claim about the triager only, so a silenced decision is still one the
        // owner has never given a verdict on. Subtracting it would manufacture false confidence
        // on the one line that exists to be uncomfortable.
        use crate::map::stamp::Standing;
        let standings =
            std::collections::BTreeMap::from([(1, Standing::Never), (2, Standing::Never)]);
        let stamps = crate::map::stamp::counts(&standings.values().cloned().collect::<Vec<_>>());

        let all_silent = reconcile(
            &standings,
            &stamps,
            vec![
                judged(1, Judgement::Silenced),
                judged(2, Judgement::Silenced),
            ],
        );

        assert_eq!(
            all_silent.counts.unseen, 2,
            "a silenced decision is one nobody looked at, so it stays in `K`: {:?}",
            all_silent.counts
        );
        assert_eq!(
            all_silent.counts.unseen, stamps.never,
            "silencing the whole backlog moved `K` by nothing at all"
        );
        assert_eq!(
            all_silent.counts.waiting, 0,
            "and it bought the one thing it is supposed to buy: nothing is in `J`"
        );

        // The contrast, so the test cannot pass by `unseen` simply never moving: a FLAG does leave
        // `K`, because it has arrived in `J` and counting it in both would break the sum.
        let one_flagged = reconcile(
            &standings,
            &stamps,
            vec![
                judged(1, Judgement::Flagged),
                judged(2, Judgement::Silenced),
            ],
        );

        assert_eq!(one_flagged.counts.unseen, 1, "{:?}", one_flagged.counts);
        assert_eq!(one_flagged.counts.waiting, 1, "{:?}", one_flagged.counts);
    }

    #[test]
    fn a_judgement_nobody_could_re_check_is_kept_and_counted_and_marked() {
        // The third value of the staleness test: `Anchors::Failed` means the digest could not be
        // computed, which is neither "still stands" nor "expired", and it is the state every
        // judgement is in for the length of a git outage. Dropping them would empty the map.
        use crate::map::stamp::Standing;
        let standings =
            std::collections::BTreeMap::from([(1, Standing::Never), (2, Standing::Never)]);
        let stamps = crate::map::stamp::counts(&standings.values().cloned().collect::<Vec<_>>());

        let reconciled = reconcile(
            &standings,
            &stamps,
            vec![
                unchecked(1, Judgement::Flagged),
                unchecked(2, Judgement::Silenced),
            ],
        );

        // Counted where they already were, so the header does not move because git hiccuped.
        assert_eq!(reconciled.counts.flagged, 1, "{:?}", reconciled.counts);
        assert_eq!(reconciled.counts.silenced, 1, "{:?}", reconciled.counts);
        assert_eq!(
            reconciled.counts.untriaged, 0,
            "an unverifiable answer is not the same fact as no answer: {:?}",
            reconciled.counts
        );
        assert_eq!(reconciled.counts.waiting, 1, "{:?}", reconciled.counts);

        // And marked, on the row and in a number, so nothing presents them as verified against the
        // code as it stands.
        assert_eq!(reconciled.counts.unchecked, 2, "{:?}", reconciled.counts);
        assert!(
            reconciled.judgements.values().all(|held| !held.checked),
            "the panel has to be able to say WHICH rows could not be re-checked, not merely how \
             many"
        );
    }

    #[test]
    fn a_judgement_about_a_decision_somebody_stamped_is_dropped_and_not_merely_uncounted() {
        // The single-case reading of the property above: the map the panel draws must lose the row
        // too. A tally that dropped the number but shipped the judgement would put "silenced" on a
        // decision the owner has already stamped.
        use crate::map::stamp::{Standing, Watch};
        let standings = std::collections::BTreeMap::from([
            (
                1,
                Standing::Settled {
                    stamped_at: "2026-08-25T09:00:00+00:00".to_owned(),
                    watch: Watch::Guessed,
                },
            ),
            (2, Standing::Never),
        ]);
        let stamps = crate::map::stamp::counts(&standings.values().cloned().collect::<Vec<_>>());

        let reconciled = reconcile(
            &standings,
            &stamps,
            vec![
                judged(1, Judgement::Flagged),
                judged(2, Judgement::Silenced),
            ],
        );

        assert_eq!(reconciled.counts.flagged, 0, "{:?}", reconciled.counts);
        assert_eq!(reconciled.counts.silenced, 1, "{:?}", reconciled.counts);
        assert_eq!(reconciled.counts.unseen, 1, "{:?}", reconciled.counts);
        assert_eq!(
            reconciled.judgements.keys().copied().collect::<Vec<_>>(),
            vec![2],
            "the stamped decision's judgement is not on the wire either"
        );
        // And `J` does not grow by a flag about a decision that already has the owner's answer.
        assert_eq!(reconciled.counts.waiting, stamps.lapsed);
    }
}
