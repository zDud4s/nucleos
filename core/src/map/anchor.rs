//! §spec mapa-do-projeto
//!
//! Which document a file's bare `§` numbers name: the question put to a model about one file, the
//! parse of what it answers, and the two facts the arithmetic can add to it.
//!
//! Pure, like `map/intent.rs`: the only thing touched beyond a `&str` is the filesystem, to read the
//! documents. The model is the only judgement in the loop; nothing here scores or ranks documents
//! (section-number overlap ranks by how many headings a document has, not by what the file means),
//! and the prompt never shows the model each document's headings. The one mechanical rejection is
//! that the proposed slug must name a document the project has; the unaccounted sections are
//! reported per file and never gate a proposal. A file's import neighbours are evidence in a second
//! question, never directory proximity, and never a slug written into anybody's verdict.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// One document of the project, reduced to what deciding a file's anchor needs.
///
/// The title is carried because a slug is a filename and a list of them is a list of dates; the
/// title is what makes a document recognisable to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub slug: String,
    pub title: String,
    /// Every numbered heading, normalized by [`crate::map::join::section_number`]. What
    /// [`Verdict::unaccounted`] is measured against; never shown to the model.
    pub sections: BTreeSet<String>,
}

/// One document's card, read off its text.
///
/// Fenced blocks are skipped: a `# 4.1 …` inside a code fence would add a phantom section that
/// silently accounts for a citation nothing accounts for. A document with no numbered headings
/// gets an empty set, which is a real answer: every section proposed under it is unaccounted.
pub fn spec_card(slug: &str, source: &str) -> Spec {
    let mut title = String::new();
    let mut sections = BTreeSet::new();
    let mut fenced = false;

    for line in source.lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || !line.starts_with('#') {
            continue;
        }
        // The first top-level heading and not the first heading of any depth: a document opens
        // with `# NucleOS — Mapa do projeto (design)`, and `## 0. Decisões fixadas` is a section of
        // it rather than a name for it.
        if title.is_empty()
            && let Some(rest) = line.strip_prefix("# ")
        {
            title = rest.trim().to_owned();
        }
        if let Some(number) = crate::map::join::section_number(line) {
            sections.insert(number);
        }
    }

    Spec {
        slug: slug.to_owned(),
        // A document with no `# ` line is named by its file.
        title: if title.is_empty() {
            slug.to_owned()
        } else {
            title
        },
        sections,
    }
}

/// The most a file read for the map may weigh. A source or spec is text a person wrote; anything
/// past this is not one, and reading it whole would put it all in memory for nothing.
const MAX_READ_BYTES: u64 = 1024 * 1024;

/// Reads a file for the map, or nothing: a missing, oversized or non-regular file (a symlink
/// included, since it could point outside the project) is treated exactly like a missing one.
fn read_capped(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_READ_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Every document of a project, read once.
///
/// Reads through [`crate::map::intent::specs_in`] rather than walking folders of its own, so where
/// a project keeps its specs has one answer in this crate. A document that cannot be read is
/// dropped rather than failing the batch: a proposal naming it is then rejected as a document the
/// project does not have, an under-report in the direction this module errs on purpose.
pub fn catalogue(root: &Path) -> Vec<Spec> {
    crate::map::intent::specs_in(root)
        .into_iter()
        .filter_map(|relative| {
            let source = read_capped(&root.join(&relative))?;
            Some(spec_card(
                &crate::map::intent::spec_slug(&relative),
                &source,
            ))
        })
        .collect()
}

/// How much of the text around a citation travels with it, in bytes on each side.
///
/// The unit of evidence is the sentence the citation sits in, and the mark sits near its middle, so
/// the window is symmetric. 300 holds the whole sentence for about 92% of citations; beyond that
/// each extra byte is paid [`MAX_CITED_SECTIONS`] times over and buys little.
pub const CITATION_RADIUS: usize = 300;

/// How many distinct sections of one file are shown to the model.
///
/// A cap on distinct sections and not on citations: a second copy of `§9.1` adds bytes and no
/// information. What the cap leaves out is said out loud in the prompt, so the model never reasons
/// about a file it thinks it has fully seen.
pub const MAX_CITED_SECTIONS: usize = 20;

/// How much of a file's opening comment is sent.
///
/// The single most identifying thing in a file, so it is cut last and generously; most files have
/// no opening comment at all, which is why the citation windows carry the weight.
pub const MAX_DOC_BYTES: usize = 6_000;

/// How much of the model's one-line reason is kept.
///
/// Shorter than `map_triage::MAX_REASON_BYTES`: here the reason is only a note beside a proposal
/// that a human reads as a diff, long enough to say why and no longer.
pub const MAX_WHY_BYTES: usize = 500;

/// How much of an unreadable answer is quoted back into the log.
///
/// Same as `map_triage::MAX_QUOTED_VERDICT`: one slug was asked for, so this is generous for it and
/// mean enough for a model that puts a paragraph of reasoning where the document goes.
const MAX_QUOTED: usize = 120;

/// How many of a file's import neighbours are shown to it when it is asked a second time.
///
/// A cap on evidence and never a filter on the answer, so what it leaves out is said out loud, as
/// [`MAX_CITED_SECTIONS`]'s is. Neighbours are ordered by their own degree, lowest first: a file
/// with four edges is saying something about this one, a router with seventy is not, and a
/// path-sorted truncation would let the alphabet choose the evidence.
pub const MAX_NEIGHBOURS: usize = 12;

/// How much of a neighbour's own sentence travels with its answer.
///
/// Far less than [`MAX_WHY_BYTES`], because it is a sentence about a different file. It stays
/// attached to its slug so a reader can weigh a vocabulary collision a bare slug would hide.
const MAX_NEIGHBOUR_WHY: usize = 160;

/// One section this file cites, with the text around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cited {
    /// The section label, normalized: `7`, `6.4`, `5.3a`.
    pub section: String,
    /// [`CITATION_RADIUS`] bytes each side of the first place the file writes it, with comment
    /// markers and line breaks flattened away.
    pub around: String,
}

/// One file, reduced to what a model needs in order to name its document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub path: String,
    /// The opening comment, flattened and cut to [`MAX_DOC_BYTES`]. Empty for the many files that
    /// have none.
    pub doc: String,
    /// One window per distinct inheriting section, in the order the file writes them, capped at
    /// [`MAX_CITED_SECTIONS`].
    pub cited: Vec<Cited>,
    /// Every section a file-level declaration would govern, sorted; what [`Verdict::unaccounted`]
    /// is computed over. All of them, not just those in [`Self::cited`]: the cap must not quietly
    /// shorten the override list for the files whose overrides matter most.
    pub inheriting: Vec<String>,
    /// Sections whose every citation already names a document of this project (a per-citation
    /// override already written). Excluded from [`Self::inheriting`] unless the file also cites the
    /// section bare somewhere, so the override list never names work already done.
    pub overridden: Vec<String>,
}

impl Question {
    /// How many distinct inheriting sections had no window because of [`MAX_CITED_SECTIONS`].
    pub fn elided(&self) -> usize {
        self.inheriting.len().saturating_sub(self.cited.len())
    }
}

/// One file that shares an import edge with the file being asked about, and what a first pass
/// proposed for it.
///
/// An import edge, never a folder: folder proximity would confirm a wrong answer rather than
/// correct it. Edges are read undirected, since [`crate::map::Structure::imports`] records only one
/// direction and a file would otherwise never see the screen that mounts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Neighbour {
    pub path: String,
    /// The document proposed for it, or `None` when it abstained. Never a slug the project does
    /// not have: [`to_reask`] leaves an unusable answer out entirely, so one
    /// [`Outcome::NoSuchDocument`] cannot spread along an edge.
    pub proposed: Option<String>,
    /// Its own one sentence, clipped to [`MAX_NEIGHBOUR_WHY`].
    pub why: String,
    /// How many files it shares an edge with across the whole graph. Shown to the model because it
    /// separates a sibling (few edges) from a router (many).
    pub degree: usize,
}

/// Everything a file is told about its neighbours, and how much of it was left out.
///
/// The cap and the count of what it dropped travel together, so a model shown 12 of a hub's 75
/// neighbours is told so. [`Default`] means nothing was heard, which is what every first pass hands
/// over.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Neighbourhood {
    /// Exactly what the model is shown, lowest degree first, capped at [`MAX_NEIGHBOURS`]; the
    /// report carries this list so it records the question that was asked.
    pub heard: Vec<Neighbour>,
    /// How many neighbours with a readable answer the cap left out.
    pub elided: usize,
}

impl Neighbourhood {
    /// The block the prompt carries, or nothing at all.
    ///
    /// With no neighbours this returns the empty string, so a first pass emits the prompt
    /// byte-for-byte unchanged; that is load-bearing for comparing runs across passes.
    fn block(&self) -> String {
        if self.heard.is_empty() {
            return String::new();
        }
        let elided = if self.elided > 0 {
            format!(
                ", and {} more it shares an edge with that are not shown",
                self.elided
            )
        } else {
            String::new()
        };
        let rows = self
            .heard
            .iter()
            .map(|neighbour| {
                format!(
                    "  {} ({} edges) — {} — \"{}\"",
                    neighbour.path,
                    neighbour.degree,
                    neighbour.proposed.as_deref().unwrap_or("none"),
                    neighbour.why,
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        format!(
            "\n\
             This file does not sit alone. These are the files it imports, or that import it — an \
             import edge, and never a folder{elided} — with what was proposed for each of them when \
             it was asked this same question on its own, without seeing this file or any of the \
             others:\n\
             {rows}\n\
             \n\
             Read that as evidence and not as an answer. Two readings of it are legitimate and they \
             are different:\n\
             \n\
             - The neighbours agree with each other, and with what this file looks like from the \
             inside. That is corroboration, and it is the strongest thing you have been shown.\n\
             - The neighbours disagree with each other. Then they corroborate nothing, and \"none\" \
             is the answer unless this file itself settles it.\n\
             \n\
             An edge does not mean two files implement the same document. A module that runs git \
             for another slice belongs to the document about git; a router imports much of the \
             project and belongs with none of it. The bracketed number is how many files each \
             neighbour shares an edge with — one with a handful of edges, of which this file is \
             one, is telling you far more than one with seventy.\n\
             \n\
             None of it is more authoritative than the file itself, and none of it obliges you to \
             agree with anybody. Answer the question again with it in front of you.\n"
        )
    }
}

/// Why a file is never put to a model at all.
///
/// Neither is a refusal, so neither is an [`Outcome`] variant: no proposal was made. A run's report
/// counts them apart from the files that were asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    /// Nothing in the file would inherit a declaration — either it cites no numbered section at
    /// all, or every section it cites already names its own document. A header would move no count,
    /// so asking would spend a model call to learn nothing.
    NothingWouldInherit,
    /// The file already declares a document. Carries the slug that won.
    ///
    /// Never re-proposed: a file that already declares something must not be overwritten, as
    /// [`crate::map::join::Declaration::Repeated`] also says.
    AlreadyDeclares(String),
}

/// Everything about one file that a model is shown, and nothing else about it.
///
/// Reads the file's citations through [`crate::map::join::citations`] rather than scanning for `§`
/// itself, so there is one definition of what a citation is.
pub fn question(path: &str, source: &str, specs: &[Spec]) -> Result<Question, Skipped> {
    if let Some(slug) = already_declared(source) {
        return Err(Skipped::AlreadyDeclares(slug));
    }

    let mut inheriting: Vec<String> = Vec::new();
    let mut overridden: Vec<String> = Vec::new();
    for citation in crate::map::join::citations(source) {
        // The file declares nothing — checked above — so `named` here is what the line itself
        // wrote and never an inherited default.
        let has_own_document = citation.named.as_deref().is_some_and(|candidate| {
            specs
                .iter()
                .any(|spec| crate::map::join::names_document(candidate, &spec.slug))
        });
        let bucket = if has_own_document {
            &mut overridden
        } else {
            &mut inheriting
        };
        if !bucket.contains(&citation.section) {
            bucket.push(citation.section);
        }
    }
    // A section written bare in one place and with its document in another is governed by the
    // header, so it belongs to the inheriting set and not to the exempt list. Deciding it here
    // rather than in the loop keeps the answer independent of the order the citations arrive in.
    overridden.retain(|section| !inheriting.contains(section));

    if inheriting.is_empty() {
        return Err(Skipped::NothingWouldInherit);
    }

    let mut cited: Vec<Cited> = Vec::new();
    for (section, at) in marks(source) {
        if cited.len() >= MAX_CITED_SECTIONS {
            break;
        }
        if !inheriting.contains(&section) || cited.iter().any(|shown| shown.section == section) {
            continue;
        }
        cited.push(Cited {
            section,
            around: flattened(window(source, at)),
        });
    }

    Ok(Question {
        path: path.to_owned(),
        doc: crate::map::triage::clipped(&flattened(&opening_comment(source)), MAX_DOC_BYTES),
        cited,
        inheriting,
        overridden,
    })
}

/// The document this file already declared, if it declared one.
///
/// First occurrence wins, which is [`crate::map::join::Declaration`]'s own rule: a declaration is a
/// header at the top, and everything after it is text the file happens to contain.
fn already_declared(source: &str) -> Option<String> {
    match crate::map::join::declaration(source) {
        crate::map::join::Declaration::Absent => None,
        crate::map::join::Declaration::Named(slug) => Some(slug),
        crate::map::join::Declaration::Repeated(slugs) => slugs.into_iter().next(),
    }
}

/// Every `§`-number in the source, in the order the file writes them, with where it wrote them.
///
/// Locates; it does not define: which citations a file has is [`crate::map::join::citations`]'s
/// answer. It uses [`crate::map::join::leading_number`] because `§6.4` and `§6.44` are different
/// citations and a looser search would quote the wrong sentence.
fn marks(source: &str) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for (index, _) in source.match_indices('§') {
        let rest = &source[index + '§'.len_utf8()..];
        if let Some((section, _)) = crate::map::join::leading_number(rest) {
            found.push((section, index));
        }
    }
    found
}

/// [`CITATION_RADIUS`] bytes each side of a mark, snapped outward to character boundaries.
///
/// Snapped rather than sliced: byte 300 can land inside a multi-byte character (`ç`, `ã`, `§`), and
/// `&source[start..end]` would panic there instead of truncating.
fn window(source: &str, at: usize) -> &str {
    let mut start = at.saturating_sub(CITATION_RADIUS);
    while start > 0 && !source.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (at + CITATION_RADIUS).min(source.len());
    while end < source.len() && !source.is_char_boundary(end) {
        end += 1;
    }
    &source[start..end]
}

/// A run of source as one line, with the marks that make it a comment taken off the front.
///
/// Not a parser: it strips whatever leads each line (`//!`, `///`, `//`, `--`, `#`, `*`) because the
/// prompt shows prose; a `#[derive]` losing its `#` costs the model nothing it would use.
fn flattened(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut piece = line.trim();
        for marker in ["//!", "///", "//", "/*", "*/", "--", "*", "#"] {
            if let Some(rest) = piece.strip_prefix(marker) {
                piece = rest.trim();
                break;
            }
        }
        if piece.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(piece);
    }
    out
}

/// The comment a file opens with, whatever language it is written in.
///
/// The leading run of comment lines, stopping at the first line that is neither a comment nor
/// blank, and at the first blank line once something has been collected. That takes a Rust `//!`
/// block, a TypeScript banner, a Go comment above `package` or a SQL header with no reader per
/// language.
fn opening_comment(source: &str) -> String {
    let mut collected: Vec<&str> = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#!") && collected.is_empty() {
            continue;
        }
        let is_comment = ["//", "/*", "*", "--", "#"]
            .iter()
            .any(|marker| trimmed.starts_with(marker));
        if is_comment {
            collected.push(trimmed);
            continue;
        }
        if trimmed.is_empty() && collected.is_empty() {
            continue;
        }
        break;
    }
    collected.join("\n")
}

/// Which first-pass question this module is asking, for the run's record rather than the file.
///
/// Deliberately not written into the header: it would sit in source comments as provenance no code
/// re-derives. It goes in the run's report and the commit body instead. Bump it when the question
/// materially changed, not when a line was rewrapped.
pub const ANCHOR_PROMPT_VERSION: u32 = 2;

/// Which second question this module asks, of the files a first pass left worth asking again.
///
/// Separate from [`ANCHOR_PROMPT_VERSION`] so that rewording the first pass and rewording the
/// neighbourhood block are different events in the record.
pub const NEIGHBOUR_PROMPT_VERSION: u32 = 1;

/// What to ask a model about one file.
///
/// One question per file. `none` is offered as an equal answer and priced out loud, since a list of
/// documents otherwise tells the model one of them is right; the slug must be copied exactly
/// ([`adjudicate`] compares by equality, so an abbreviation is rejected, not resolved); documents
/// come with titles; their sections are deliberately absent; and what was left out is said.
///
/// With an empty neighbourhood (every first pass) the prompt must stay byte-for-byte the same, so
/// passes remain comparable;
/// [`the_first_pass_prompt_is_the_one_the_baseline_was_measured_with`] holds that. The neighbour
/// block states the edges and each degree and names both readings, corroboration or `none`, but
/// never a vote rule: picking the most common slug would be a mechanical decider.
pub fn anchor_prompt(question: &Question, specs: &[Spec], around: &Neighbourhood) -> String {
    let path = &question.path;
    let doc = if question.doc.is_empty() {
        "(this file has no opening comment)"
    } else {
        &question.doc
    };
    let shown = question.cited.len();
    let elided = question.elided();
    let elided_note = if elided > 0 {
        format!(", and {elided} more it names that are not shown here")
    } else {
        String::new()
    };
    let windows = question
        .cited
        .iter()
        .map(|cited| format!("  §{} — …{}…", cited.section, cited.around))
        .collect::<Vec<_>>()
        .join("\n");
    let documents = specs
        .iter()
        .map(|spec| format!("  {} — {}", spec.slug, spec.title))
        .collect::<Vec<_>>()
        .join("\n");
    let neighbourhood = around.block();

    format!(
        "You are looking at ONE file of this project and answering ONE question: which design \
         document do its bare `§` numbers refer to?\n\
         \n\
         There are two kinds of answer and they are worth exactly the same.\n\
         \n\
         - The slug of one document from the list below, copied EXACTLY as it is written there.\n\
         - \"none\".\n\
         \n\
         Pick the document whose topic matches what the file is about and what the text around \
         its `§` marks talks about. Answer \"none\" only when the file's topic matches NO \
         document, when two documents fit equally well, or when its section numbers plainly come \
         from more than one document. A file that merely mentions a number such as `§2` with no \
         topical link to any document is \"none\". A wrong slug is worse than \"none\", but a \
         clear topical match is not a guess.\n\
         \n\
         ----- BEGIN FILE -----\n\
         Path: {path}\n\
         \n\
         What the file says it is:\n\
         {doc}\n\
         \n\
         Where it names a section ({shown} shown{elided_note}). Each line is the text around the \
         mark, not the whole of it:\n\
         {windows}\n\
         ----- END FILE -----\n\
         {neighbourhood}\
         \n\
         The documents this project has. The slug is the filename and is what you copy; the title \
         is what the document is about:\n\
         \n\
         {documents}\n\
         \n\
         `why` is ONE short sentence saying what in the file told you, or what stopped you telling. \
         Answer with JSON only, shaped exactly like this and nothing else:\n\
         {{\"spec\":\"none\",\"why\":\"...\"}}"
    )
}

/// The shape a local model is sampled into.
///
/// `spec` is a bare string and not an enum of slugs plus `none`: a grammar with nowhere to put
/// *I do not know* makes the model spell it as one of the slugs, a guess indistinguishable from a
/// real proposal. `minLength` on `spec` is the other half of reading an empty document as
/// abstention in [`parse_proposal`]; `none` satisfies it. `why` has no floor, since forcing a
/// sentence yields a filled field and an empty thought.
fn anchor_format() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "spec": {"type": "string", "minLength": 1},
            "why": {"type": "string"}
        },
        "required": ["spec", "why"]
    })
}

/// The standing instruction the cloud arm carries, because it is the only grammar that arm has.
///
/// Passed as `--append-system-prompt`, which the CLI repeats every turn. It restates `none` as well
/// as the shape: demanding only a well-formed field would push a model that wanted to abstain
/// towards the nearest slug.
const ANCHOR_OUTPUT_CONTRACT: &str = "Answer with exactly one JSON object and nothing else: no      preamble, no code fence, no explanation around it. It has exactly two string fields, `spec`      and `why`. `spec` is either a document slug copied EXACTLY from the list you were given, or      the word `none` — never an empty string, never a sentence, never a slug you abbreviated.      `none` is a complete and equal answer, and if you cannot tell then `none` is the answer.";

/// Ask one brain about one file, and hand back exactly what it said.
///
/// The raw text and not a [`Proposal`], because *nobody answered* and *the answer is not a proposal*
/// are different facts a parse here could not both report. An empty `around` means nobody has been
/// heard from yet; a first pass hands over [`Neighbourhood::default`].
///
/// The local arm asks for `temperature: 0` with [`anchor_format`] as a grammar. The cloud arm has
/// neither flag and is constrained by [`ANCHOR_OUTPUT_CONTRACT`] alone, so a run through it is a
/// sample and not a measurement: two runs over an unchanged repository can propose different sets.
pub async fn ask(
    asked: crate::map::intent::Extractor<'_>,
    question: &Question,
    specs: &[Spec],
    around: &Neighbourhood,
) -> std::io::Result<String> {
    let prompt = anchor_prompt(question, specs, around);
    match asked {
        crate::map::intent::Extractor::Cli(runner) => {
            crate::map::intent::ask_once(runner, prompt, "anchor", Some(ANCHOR_OUTPUT_CONTRACT))
                .await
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
                // Zero: the question has one right answer, and sampling would make two runs
                // disagree about which files are safe to annotate. This governs the local arm only.
                serde_json::json!({
                    "num_ctx": crate::models::local_ctx::local_num_ctx(),
                    "temperature": 0
                }),
                Some(anchor_format()),
                false,
            )
            .await
        }
    }
}

/// What a model answered about one file, read but not yet checked against anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The document it named, or `None` when it answered `none`. `None` is an answer, never the
    /// absence of one: a model read the file and declined to place it. A failure to read the answer
    /// is an [`Unreadable`], never a `None`.
    pub spec: Option<String>,
    /// One sentence, for whoever reads the proposal. May be empty: unlike in `map_triage`, a blank
    /// note does not make a well-formed slug worth refusing.
    pub why: String,
}

/// Why a model's answer produced no proposal at all.
///
/// Nothing branches on which one; the names are for the log. A slug the project does not have is
/// not one of these: it is readable, and [`adjudicate`] reports it as [`Outcome::NoSuchDocument`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreadable {
    /// Nothing shaped like an answer came back — prose, an apology, an empty string.
    NotAnAnswer,
    /// The `spec` field was absent or `null` (carrying an empty string), or held something that is
    /// neither a slug nor `none` (quoted). A field holding `""` is an abstention, not this.
    /// Bounded when built, not when printed, so `Debug` cannot reach a whole page.
    NotASlug(String),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnAnswer => write!(formatter, "the answer carried no JSON object at all"),
            Self::NotASlug(said) if said.is_empty() => write!(
                formatter,
                "the answer carried no document field at all, so nothing was proposed"
            ),
            Self::NotASlug(said) => write!(
                formatter,
                "the document was `{said}`, which is neither a slug nor `none`"
            ),
        }
    }
}

#[derive(Deserialize)]
struct RawProposal {
    /// `Option` because `#[serde(default)]` covers an absent key but not an explicit `null`, which
    /// as a `String` would be misreported as [`Unreadable::NotAnAnswer`].
    #[serde(default)]
    spec: Option<String>,
    #[serde(default)]
    why: Option<String>,
}

/// The proposal in a model's answer, or the reason there is none.
///
/// `Result` and never a fallback: defaulting to `none` would pass an unreadable answer off as an
/// abstention, and defaulting to the first slug would confirm a file under whichever document sorts
/// first. The catalogue is deliberately not consulted; [`adjudicate`] does that, so the two
/// failures are counted apart. `none` is case-insensitive, and prose around the JSON is tolerated.
pub fn parse_proposal(answer: &str) -> Result<Proposal, Unreadable> {
    let Some(raw) = crate::map::intent::json_object(answer)
        .and_then(|slice| serde_json::from_str::<RawProposal>(slice).ok())
    else {
        return Err(Unreadable::NotAnAnswer);
    };

    let why = raw.why.unwrap_or_default();
    let why = crate::map::triage::clipped(why.trim(), MAX_WHY_BYTES);

    // An absent or `null` `spec` is not an empty one: the answer lacked the one thing asked for.
    let Some(said) = raw.spec else {
        return Err(Unreadable::NotASlug(String::new()));
    };
    let said = said.trim();
    // An empty string is an abstention (*I do not know* spelled as absence), not unreadable, which
    // would point whoever debugs at the runner.
    if said.is_empty() || said.eq_ignore_ascii_case("none") {
        return Ok(Proposal { spec: None, why });
    }
    if !slug_shaped(said) {
        return Err(Unreadable::NotASlug(crate::map::triage::clipped(
            said, MAX_QUOTED,
        )));
    }
    Ok(Proposal {
        spec: Some(said.to_owned()),
        why,
    })
}

/// Whether a string is shaped like a document slug at all.
///
/// The shape half of `map_join::names_document`'s conditions: lowercase, digits and hyphens in at
/// least two non-empty segments. Whether the document exists is [`adjudicate`]'s half, because a
/// well-formed name for a missing document is a rejection with a reason, not an unreadable answer.
fn slug_shaped(said: &str) -> bool {
    let segments: Vec<&str> = said.split('-').collect();
    segments.len() >= 2
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit())
        })
}

/// What became of one file's proposal.
///
/// Two states annotate ([`Self::Declares`], [`Self::DeclaresWithGaps`]); the other three are ways an
/// asked-about file ends up bare, each fixed somewhere else (prompt, model, runner), so they must
/// never be summed into *not annotated*. There is deliberately no state for refusal by arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The proposal stands, and the named document has a heading for every section the header
    /// would govern. Not a proof the proposal is right, only that the document exists.
    Declares,
    /// The proposal stands, but some sections the header would govern have no heading in the named
    /// document ([`Verdict::unaccounted`]). Annotated all the same: such a citation anchors nothing.
    DeclaresWithGaps,
    /// The model answered `none`. Nothing was refused, because nothing was proposed.
    Abstained,
    /// A well-formed slug naming no document this project has.
    ///
    /// The one mechanical rejection: a document either is in the catalogue or is not.
    /// [`Verdict::unaccounted`] stays empty, since there is no heading list to compare against.
    NoSuchDocument,
    /// Nobody could read the answer. The file is exactly as bare as before anybody asked.
    Unreadable,
}

/// One file's proposal, and the two things the arithmetic can add to it.
///
/// The two section lists are reported, never a gate. Once a file declares document A it stops being
/// evidence for any decision of document B, so a module spanning two documents needs `§N slug`
/// overrides on its exceptional citations; naming them per file keeps that visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    pub file: String,
    /// The slug the model named, kept even when the document does not exist, so a mistyped
    /// proposal stays distinguishable from an abstention.
    pub proposed: Option<String>,
    pub outcome: Outcome,
    /// Sections the header would govern that the named document has no heading for. Non-empty
    /// exactly when [`Outcome::DeclaresWithGaps`].
    pub unaccounted: Vec<String>,
    /// The subset of [`Self::unaccounted`] that some other document of this project does have: the
    /// sections a person can act on by writing `§N other-slug`. A section no document has is a
    /// stale citation and cannot be overridden onto anything.
    pub needs_override: Vec<String>,
    /// The model's one sentence, or for [`Outcome::Unreadable`] the daemon's, marked with
    /// `map_triage::DAEMON_MARK` so a parser's line is never read as a model's opinion.
    pub why: String,
}

/// Read one file's answer against the project's documents.
///
/// Takes the parse's `Result` rather than a `Proposal`, so every file asked about produces exactly
/// one verdict; a file vanishing from the report would look like the map forgot it. Rejects on one
/// thing only: the document must be in the catalogue. Everything else is reported, never decisive.
pub fn adjudicate(
    question: &Question,
    answer: Result<Proposal, Unreadable>,
    specs: &[Spec],
) -> Verdict {
    let mut verdict = Verdict {
        file: question.path.clone(),
        proposed: None,
        outcome: Outcome::Abstained,
        unaccounted: Vec::new(),
        needs_override: Vec::new(),
        why: String::new(),
    };

    let proposal = match answer {
        Err(why) => {
            verdict.outcome = Outcome::Unreadable;
            verdict.why = crate::map::triage::clipped(
                &format!(
                    "{} the answer could not be read, so nobody has proposed a document for this \
                     file — {why}.",
                    crate::map::triage::DAEMON_MARK
                ),
                MAX_WHY_BYTES,
            );
            return verdict;
        }
        Ok(proposal) => proposal,
    };

    verdict.why = proposal.why;
    let Some(said) = proposal.spec else {
        verdict.outcome = Outcome::Abstained;
        return verdict;
    };
    verdict.proposed = Some(said.clone());

    // Equality, not `names_document`'s looser contiguous-run rule: the model was asked to copy a
    // slug, and resolving an abbreviation from a substring would be a scorer by another name.
    let Some(spec) = specs.iter().find(|spec| spec.slug == said) else {
        verdict.outcome = Outcome::NoSuchDocument;
        return verdict;
    };

    let unaccounted: Vec<String> = question
        .inheriting
        .iter()
        .filter(|section| !spec.sections.contains(*section))
        .cloned()
        .collect();
    if unaccounted.is_empty() {
        verdict.outcome = Outcome::Declares;
        return verdict;
    }

    verdict.needs_override = unaccounted
        .iter()
        .filter(|section| {
            specs
                .iter()
                .any(|other| other.slug != spec.slug && other.sections.contains(*section))
        })
        .cloned()
        .collect();
    verdict.unaccounted = unaccounted;
    // Reported, not refused: a citation inheriting a document with no such heading anchors nothing
    // when the join looks for it.
    verdict.outcome = Outcome::DeclaresWithGaps;
    verdict
}

/// What a whole run came to, with the ways of ending up bare kept apart.
///
/// There is deliberately no total of the two annotating counts: a field holding
/// `declares + declares_with_gaps` would be the one everyone quotes, and the gaps would stop being
/// read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct AnchorCounts {
    pub files: usize,
    pub declares: usize,
    pub declares_with_gaps: usize,
    pub abstained: usize,
    pub no_such_document: usize,
    pub unreadable: usize,
    /// Files carrying at least one unaccounted section that some other document does have: the
    /// files that need overrides written by hand whatever any sweep does.
    pub needing_overrides: usize,
}

/// The numbers a run reports, counted rather than promised.
pub fn tally(verdicts: &[Verdict]) -> AnchorCounts {
    let mut counts = AnchorCounts {
        files: verdicts.len(),
        ..AnchorCounts::default()
    };
    for verdict in verdicts {
        match verdict.outcome {
            Outcome::Declares => counts.declares += 1,
            Outcome::DeclaresWithGaps => counts.declares_with_gaps += 1,
            Outcome::Abstained => counts.abstained += 1,
            Outcome::NoSuchDocument => counts.no_such_document += 1,
            Outcome::Unreadable => counts.unreadable += 1,
        }
        if !verdict.needs_override.is_empty() {
            counts.needing_overrides += 1;
        }
    }
    counts
}

/// What one pass over a project's citing files came to, with the three ways a file leaves it
/// kept apart.
///
/// Every file handed in comes back in exactly one of the three lists, so a file whose run died
/// never vanishes from the report.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sweep {
    /// One per file that was actually asked about — including the ones nobody could read an
    /// answer for, which arrive as [`Outcome::Unreadable`].
    pub verdicts: Vec<Verdict>,
    /// The files that were never a question, with which of [`Skipped`]'s two reasons applied.
    pub skipped: Vec<(String, Skipped)>,
    /// The files whose model run never finished (a failed CLI, a rate limit, no network), with
    /// what the runner said. Not an [`Outcome::Unreadable`], which means somebody answered and
    /// nobody could read it; folding the two would blame a model for a question never asked.
    pub failed: Vec<(String, String)>,
}

/// Ask one brain about every file in a list, and keep what each answer came to.
///
/// Sequential on purpose: how many model calls run at once is the caller's spending decision, so a
/// caller wanting lanes shards the list and calls this once per shard. A file that cannot be read
/// is read as empty, inherits nothing, and comes back as [`Skipped::NothingWouldInherit`] rather
/// than as a failure.
pub async fn sweep(
    asked: crate::map::intent::Extractor<'_>,
    root: &Path,
    files: &[String],
    specs: &[Spec],
) -> Sweep {
    let mut swept = Sweep::default();
    for path in files {
        put(
            asked,
            root,
            path,
            specs,
            &Neighbourhood::default(),
            &mut swept,
        )
        .await;
    }
    swept
}

/// Put one file's question, and file what came back in whichever of the three lists it belongs to.
///
/// Shared by [`sweep`] and [`reask`] so that reading, skipping and filing a file has one answer;
/// the passes differ only in which files they walk and what they show each.
async fn put(
    asked: crate::map::intent::Extractor<'_>,
    root: &Path,
    path: &str,
    specs: &[Spec],
    around: &Neighbourhood,
    into: &mut Sweep,
) {
    let source = read_capped(&root.join(path)).unwrap_or_default();
    let about = match question(path, &source, specs) {
        Ok(about) => about,
        Err(why) => {
            into.skipped.push((path.to_owned(), why));
            return;
        }
    };
    match ask(asked, &about, specs, around).await {
        Err(error) => into.failed.push((path.to_owned(), error.to_string())),
        Ok(answer) => {
            into.verdicts
                .push(adjudicate(&about, parse_proposal(&answer), specs));
        }
    }
}

/// Why a file is worth a second question.
///
/// Two facts about a first pass, neither a judgement about the answer. They are recorded apart
/// because they fail differently: many [`Self::Silent`] means the prompt or model cannot read the
/// files, many [`Self::Alone`] means neighbourhoods do not agree with themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaskReason {
    /// The file named a document, and no neighbour that named one named that.
    Alone,
    /// The file named nothing usable — it abstained, it named a document this project does not
    /// have, or nobody could read it — and at least one neighbour did name one.
    Silent,
}

/// One file's second question, and exactly what it is shown when it is asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reask {
    pub file: String,
    pub reason: ReaskReason,
    pub around: Neighbourhood,
}

/// Which files a first pass leaves worth asking again, and what each of them is shown.
///
/// Pure, so the import signal is checkable without a model. A file is asked again only when it has
/// at least one neighbour that named a document, and either it named nothing usable
/// ([`ReaskReason::Silent`]) or no such neighbour named the same document
/// ([`ReaskReason::Alone`]). A neighbourhood that says nothing never triggers one, otherwise this
/// becomes a best-of-two; one agreeing neighbour is enough to leave a file alone.
///
/// One round over a frozen first pass: neighbours are shown their first-pass answers, never second
/// ones, since feeding answers back would be label propagation. This only builds questions; the
/// model still answers and nothing here changes a verdict.
pub fn to_reask(swept: &Sweep, imports: &[crate::map::Import]) -> Vec<Reask> {
    let mut edges: std::collections::BTreeMap<&str, BTreeSet<&str>> =
        std::collections::BTreeMap::new();
    for import in imports {
        // A self-edge is a file corroborating itself, which is worth nothing.
        if import.from == import.to {
            continue;
        }
        edges
            .entry(import.from.as_str())
            .or_default()
            .insert(import.to.as_str());
        edges
            .entry(import.to.as_str())
            .or_default()
            .insert(import.from.as_str());
    }

    let answered: std::collections::BTreeMap<&str, &Verdict> = swept
        .verdicts
        .iter()
        .map(|verdict| (verdict.file.as_str(), verdict))
        .collect();

    let mut again = Vec::new();
    for verdict in &swept.verdicts {
        let Some(adjacent) = edges.get(verdict.file.as_str()) else {
            continue;
        };
        let mut heard: Vec<Neighbour> = adjacent
            .iter()
            .filter_map(|path| {
                let neighbour = answered.get(*path)?;
                let proposed = match neighbour.outcome {
                    Outcome::Declares | Outcome::DeclaresWithGaps => neighbour.proposed.clone(),
                    // An abstention is shown but is not agreement; the trigger below counts it as none.
                    Outcome::Abstained => None,
                    // A neighbour with a rejected slug or an unreadable answer is left out entirely,
                    // so a slug the catalogue rejects is not copied along an edge.
                    Outcome::NoSuchDocument | Outcome::Unreadable => return None,
                };
                Some(Neighbour {
                    path: (*path).to_owned(),
                    proposed,
                    why: crate::map::triage::clipped(&neighbour.why, MAX_NEIGHBOUR_WHY),
                    degree: edges.get(*path).map_or(0, BTreeSet::len),
                })
            })
            .collect();

        // Nothing was heard, so a second call would only be a second sample of the same question.
        if !heard.iter().any(|neighbour| neighbour.proposed.is_some()) {
            continue;
        }

        let reason = match verdict.outcome {
            Outcome::Declares | Outcome::DeclaresWithGaps => {
                let mine = verdict.proposed.as_deref();
                if heard
                    .iter()
                    .any(|neighbour| neighbour.proposed.as_deref() == mine)
                {
                    continue;
                }
                ReaskReason::Alone
            }
            Outcome::Abstained | Outcome::NoSuchDocument | Outcome::Unreadable => {
                ReaskReason::Silent
            }
        };

        // Lowest degree first (see [`MAX_NEIGHBOURS`]) so the cap drops routers, not the last folder.
        heard.sort_by(|left, right| (left.degree, &left.path).cmp(&(right.degree, &right.path)));
        let elided = heard.len().saturating_sub(MAX_NEIGHBOURS);
        heard.truncate(MAX_NEIGHBOURS);
        again.push(Reask {
            file: verdict.file.clone(),
            reason,
            around: Neighbourhood { heard, elided },
        });
    }
    again
}

/// Ask the second round, and keep what each answer came to.
///
/// [`sweep`]'s twin, sequential for the same reason: concurrency is the caller's spending decision.
/// A file whose question stopped being one between the passes comes back in [`Sweep::skipped`],
/// where [`settle`] leaves its first answer standing.
pub async fn reask(
    asked: crate::map::intent::Extractor<'_>,
    root: &Path,
    again: &[Reask],
    specs: &[Spec],
) -> Sweep {
    let mut swept = Sweep::default();
    for one in again {
        put(asked, root, &one.file, specs, &one.around, &mut swept).await;
    }
    swept
}

/// The first pass with the second pass's answers in place of the ones it replaced.
///
/// A second answer replaces a first; a second pass that did not happen changes nothing. Only the
/// second pass's verdicts are taken, never its [`Sweep::failed`] or [`Sweep::skipped`], so a failed
/// re-ask cannot delete a good first answer and the three lists still partition the files handed in.
pub fn settle(first: Sweep, second: Sweep) -> Sweep {
    let mut settled = first;
    for verdict in second.verdicts {
        match settled
            .verdicts
            .iter_mut()
            .find(|standing| standing.file == verdict.file)
        {
            Some(standing) => *standing = verdict,
            // A caller-built list can answer a file the first pass has no verdict for; keep it.
            None => settled.verdicts.push(verdict),
        }
    }
    settled
        .verdicts
        .sort_by(|left, right| left.file.cmp(&right.file));
    settled
}
#[cfg(test)]
mod tests {
    use crate::map::store::AnchorRecord;
    use std::collections::BTreeMap;

    /// A project with no recorded anchors, so a test is about what the comments say alone.
    fn unrecorded() -> BTreeMap<i64, AnchorRecord> {
        BTreeMap::new()
    }
    use super::*;

    #[test]
    fn a_file_over_the_cap_or_behind_a_link_reads_as_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let small = dir.path().join("small.rs");
        std::fs::write(&small, "fn a() {}").unwrap();
        assert_eq!(read_capped(&small).as_deref(), Some("fn a() {}"));

        let big = dir.path().join("big.rs");
        std::fs::write(&big, vec![b'a'; MAX_READ_BYTES as usize + 1]).unwrap();
        assert_eq!(read_capped(&big), None);
        assert_eq!(read_capped(&dir.path().join("absent.rs")), None);

        #[cfg(unix)]
        {
            let link = dir.path().join("link.rs");
            std::os::unix::fs::symlink(&small, &link).unwrap();
            assert_eq!(read_capped(&link), None);
        }
    }

    /// Two real documents of this repository, since the one rejection is a check against documents
    /// that exist.
    const MAP: &str = "2026-08-24-mapa-do-projeto-design";
    const WORKSPACE: &str = "2026-08-22-workspace-de-projeto-design";

    /// The slug the `§spec` fixtures below name; not a document this repository has. The map walks
    /// this file, and `map_join::declaration` is not a parser, so a complete declaration written
    /// as a literal here would be read as a declaration of this file and move the junction's counts.
    const FIXTURE: &str = "documento-de-fixture";

    fn spec(slug: &str, title: &str, sections: &[&str]) -> Spec {
        Spec {
            slug: slug.to_owned(),
            title: title.to_owned(),
            sections: sections.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// A stand-in catalogue of the two documents the map concerns, with the sections each has.
    fn specs() -> Vec<Spec> {
        vec![
            spec(
                MAP,
                "NucleOS — Mapa do projeto (design)",
                &["1", "4.1", "5.1", "8", "9.2"],
            ),
            spec(
                WORKSPACE,
                "NucleOS — Workspace de projeto (design)",
                &["1", "6.4", "7"],
            ),
        ]
    }

    fn asked(path: &str, source: &str) -> Question {
        question(path, source, &specs()).expect("this fixture should be worth asking about")
    }

    fn answered(question: &Question, said: &str) -> Verdict {
        adjudicate(question, parse_proposal(said), &specs())
    }

    #[test]
    fn a_section_the_proposed_document_lacks_is_reported_and_is_never_a_refusal() {
        // A file legitimately cites sections its own document lacks (cross-references, fixture
        // numbers, other documents quoted in prose), so a missing heading is reported, never a
        // refusal; a citation inheriting a document with no such heading anchors nothing.
        let file = asked(
            "core/src/map/join.rs",
            "//! The junction. §8 asks a citation to name its document, and §6.4 of the workspace              document is the example it uses.
",
        );

        let verdict = answered(
            &file,
            &format!("{{\"spec\":\"{MAP}\",\"why\":\"the module comment is about the map\"}}"),
        );

        assert_eq!(verdict.outcome, Outcome::DeclaresWithGaps);
        assert_ne!(
            verdict.outcome,
            Outcome::NoSuchDocument,
            "the document exists; only a heading is missing, which is a different fact"
        );
        assert_eq!(verdict.unaccounted, ["6.4"]);
        assert_eq!(
            verdict.needs_override,
            ["6.4"],
            "the workspace document has it, so a person can write the override"
        );
        assert_eq!(
            verdict.proposed.as_deref(),
            Some(MAP),
            "and the header goes in, which is the whole of the correction"
        );
    }

    #[test]
    fn a_section_the_declared_document_lacks_anchors_nothing_and_a_section_it_has_is_the_danger() {
        // Run against the real join: a missing section is harmless, a section the declared document
        // does have is the danger, and nothing in this module can see the second.
        use crate::map::join::{Anchor, citations, join};
        use crate::map::store::Decision;
        use crate::map::{Module, Reader};

        let slugs = vec![MAP.to_owned(), WORKSPACE.to_owned()];
        let decided = |id: i64, slug: &str, section: &str| Decision {
            id,
            spec_slug: slug.to_owned(),
            section: section.to_owned(),
            ordinal: id,
            text: format!("decision {id}"),
            kind: crate::map::intent::Kind::Character,
            brain: "local".to_owned(),
            extracted_at: "2026-08-24T00:00:00Z".to_owned(),
            approved_at: Some("2026-08-24T01:00:00Z".to_owned()),
        };
        let reading = |path: &str, source: &str| Module {
            path: path.to_owned(),
            reader: Reader::Rust,
            declares: crate::map::cites_section(source),
            cites: citations(source).into_iter().collect(),
            spec: crate::map::join::declared_document(source),
            tested: false,
        };

        // Harmless case: the file declares the map document and writes a bare §6.4, which the map
        // document lacks. The join looks for §6.4 of the map document and finds nothing, so
        // nothing is confirmed before or after.
        let elsewhere = [decided(1, WORKSPACE, "### 6.4 Quatro tipos")];
        let declaring = [reading(
            "core/src/map/join.rs",
            &format!(
                "//! §spec {MAP}
/// and §6.4, bare.
"
            ),
        )];
        let bare = [reading(
            "core/src/map/join.rs",
            "/// and §6.4, bare.
",
        )];

        let after = join(&elsewhere, &declaring, &[], &slugs, &unrecorded());
        let before = join(&elsewhere, &bare, &[], &slugs, &unrecorded());

        assert_eq!(
            after.counts.declared, 0,
            "no false confirmation is possible"
        );
        assert_eq!(before.counts.declared, 0);
        // The decision moves from `Ambiguous` to `Silent`, because the file said out loud that it
        // meant another document: a correction, not damage.
        assert_eq!(before.counts.ambiguous, 1);
        assert_eq!(after.counts.silent, 1);
        assert_eq!(after.counts.ambiguous, 0);

        // Dangerous case: the file declares the map document and writes a bare §1 meant for another
        // document. The map document has a §1 with an approved decision, so the header manufactures
        // a wrong `Anchor::Declared`, the one state the map presents as confirmed.
        let shared = [decided(2, MAP, "## 1. O problema")];
        let danger = [reading(
            "core/src/x.rs",
            &format!(
                "//! §spec {MAP}
/// and §1, bare.
"
            ),
        )];
        let honest = [reading(
            "core/src/x.rs",
            "/// and §1, bare.
",
        )];

        assert_eq!(
            join(&shared, &danger, &[], &slugs, &unrecorded())
                .counts
                .declared,
            1
        );
        assert_eq!(
            join(&shared, &honest, &[], &slugs, &unrecorded())
                .counts
                .declared,
            0
        );
        assert_eq!(
            join(&shared, &honest, &[], &slugs, &unrecorded()).decisions[0].anchor,
            Anchor::Ambiguous
        );

        // On that very file the arithmetic returns a clean bill: it cannot tell a right header from
        // a wrong one, so it must not decide.
        let asked_about = asked(
            "core/src/x.rs",
            "/// and §1, bare.
",
        );
        let verdict = answered(
            &asked_about,
            &format!("{{\"spec\":\"{MAP}\",\"why\":\"confidently wrong\"}}"),
        );
        assert_eq!(verdict.outcome, Outcome::Declares);
        assert!(verdict.unaccounted.is_empty());
    }

    #[test]
    fn a_proposal_the_model_declined_to_make_is_an_abstention_and_not_a_rejection() {
        // *The model did not know* and *the model was wrong* are different facts, fixed in
        // different places, so they are never added together.
        let file = asked("core/src/gate.rs", "// the gate, and §7 governs it.\n");

        let verdict = answered(
            &file,
            "{\"spec\":\"none\",\"why\":\"two documents fit this file as well as each other\"}",
        );

        assert_eq!(verdict.outcome, Outcome::Abstained);
        assert_eq!(verdict.proposed, None);
        assert!(
            verdict.unaccounted.is_empty() && verdict.needs_override.is_empty(),
            "nothing was measured, because nothing was proposed"
        );
        assert_eq!(
            verdict.why,
            "two documents fit this file as well as each other"
        );

        // `None` and `NONE` are capitalisations of `none`, not third answers.
        assert_eq!(
            parse_proposal("{\"spec\":\"NONE\",\"why\":\"\"}")
                .expect("a capitalisation is still an abstention")
                .spec,
            None
        );
    }

    #[test]
    fn a_proposal_naming_a_spec_this_project_does_not_have_is_vetoed_without_asking_anything() {
        // With no such document there is nothing to compare against, so the lists stay empty
        // rather than reporting every cited section as missing.
        let file = asked(
            "core/src/workflows/graph.rs",
            "// four kinds, decided by whoever runs the node — §6.4, and §7 beside it.\n",
        );

        let verdict = answered(
            &file,
            &format!("{{\"spec\":\"{FIXTURE}\",\"why\":\"a typo\"}}"),
        );

        assert_eq!(verdict.outcome, Outcome::NoSuchDocument);
        assert_eq!(verdict.proposed.as_deref(), Some(FIXTURE));
        assert!(
            verdict.unaccounted.is_empty(),
            "there is no heading list to be absent from"
        );
        assert!(
            verdict.needs_override.is_empty(),
            "an override list here would be an instruction to name a document nobody has"
        );
    }

    #[test]
    fn an_answer_that_is_neither_a_known_slug_nor_none_is_a_parse_failure() {
        // Never a silent fallback: neither `none` (an unread answer passed off as a decline) nor the
        // first slug (a file confirmed under whichever document sorts first).
        for said in [
            "{\"spec\":\"I think it is the map document\",\"why\":\"\"}",
            "{\"spec\":\"mapa\",\"why\":\"a single word is an English word until proven otherwise\"}",
            "{\"why\":\"the field is not there at all\"}",
            "{\"spec\":null,\"why\":\"an explicit null is the same silence\"}",
            "I could not tell which document this is.",
        ] {
            assert!(
                parse_proposal(said).is_err(),
                "read as a proposal rather than refused: {said}"
            );
        }

        let file = asked("core/src/x.rs", "// §1 alone.\n");
        let verdict = adjudicate(
            &file,
            parse_proposal("{\"spec\":\"the map one\",\"why\":\"\"}"),
            &specs(),
        );

        assert_eq!(verdict.outcome, Outcome::Unreadable);
        assert_ne!(verdict.outcome, Outcome::Abstained);
        assert_eq!(
            verdict.proposed, None,
            "and never the first slug in the list"
        );
        assert!(
            verdict.why.starts_with(crate::map::triage::DAEMON_MARK),
            "a sentence a parser wrote must never be read as a model's opinion"
        );

        // The two failures are named apart: one points at the runner, the other at the prompt.
        assert_eq!(parse_proposal("nothing here"), Err(Unreadable::NotAnAnswer));
        assert_eq!(
            parse_proposal("{\"spec\":\"mapa\",\"why\":\"\"}"),
            Err(Unreadable::NotASlug("mapa".to_owned()))
        );
    }

    #[test]
    fn a_large_document_is_neither_preferred_nor_penalised_for_its_size() {
        // Nothing here ranks: the small document (the right answer) comes back with nothing
        // unaccounted for, and the 59-section document a scorer would prefer is still annotated and
        // carries the one section it cannot account for.
        let numbers: Vec<String> = (1..=59).map(|n| n.to_string()).collect();
        let every: Vec<&str> = numbers.iter().map(String::as_str).collect();
        let catalogue = vec![
            spec(MAP, "the large one", &every),
            spec(WORKSPACE, "the small one", &["1", "6.4", "7"]),
        ];
        let file = question(
            "core/src/workflows/graph.rs",
            "// four kinds, decided by whoever runs the node — §6.4, and §7 beside it.
",
            &catalogue,
        )
        .expect("worth asking about");

        let small = adjudicate(
            &file,
            parse_proposal(&format!(
                "{{\"spec\":\"{WORKSPACE}\",\"why\":\"the four kinds are its §6.4\"}}"
            )),
            &catalogue,
        );

        assert_eq!(small.outcome, Outcome::Declares);
        assert!(small.unaccounted.is_empty());

        let large = adjudicate(
            &file,
            parse_proposal(&format!(
                "{{\"spec\":\"{MAP}\",\"why\":\"it contains nearly every section there is\"}}"
            )),
            &catalogue,
        );

        assert_eq!(
            large.outcome,
            Outcome::DeclaresWithGaps,
            "annotated, with §6.4 named as the thing it cannot account for"
        );
        assert_eq!(large.unaccounted, ["6.4"]);
        assert_eq!(large.needs_override, ["6.4"]);
    }

    #[test]
    fn the_sections_a_proposal_cannot_account_for_come_back_as_the_override_list() {
        // Two sections the proposed document lacks, and they differ: `§6.4` exists in another
        // document, so an override can name it; `§42` exists nowhere (stale or never a citation),
        // so no override can. Both go unaccounted for and only one is actionable.
        let file = asked(
            "core/src/map/join.rs",
            "//! §8, and the §6.4 example, and §42 which nothing has.\n",
        );

        let verdict = answered(
            &file,
            &format!("{{\"spec\":\"{MAP}\",\"why\":\"this module is the junction\"}}"),
        );

        assert_eq!(verdict.outcome, Outcome::DeclaresWithGaps);
        assert_eq!(verdict.unaccounted, ["42", "6.4"]);
        assert_eq!(verdict.needs_override, ["6.4"]);
        assert_eq!(tally(&[verdict]).needing_overrides, 1);
    }

    #[test]
    fn a_citation_that_already_names_its_own_document_stays_off_the_override_list() {
        // `map/join.rs` writes `§6.4 workspace-de-projeto`, a per-citation override already in
        // place. `citations` makes the header the default and the line the override, so that
        // citation is never governed by the header and must not be listed as work to do.
        let file = asked(
            "core/src/map/join.rs",
            &format!(
                "//! The junction. §8 here, and §6.4 {WORKSPACE} in a fixture.
"
            ),
        );

        assert_eq!(file.inheriting, ["8"]);
        assert_eq!(file.overridden, ["6.4"]);
        let verdict = answered(
            &file,
            &format!("{{\"spec\":\"{MAP}\",\"why\":\"the junction\"}}"),
        );
        assert_eq!(verdict.outcome, Outcome::Declares);
        assert!(verdict.needs_override.is_empty());

        // And a file that ALSO writes the section bare has one for the header to govern, so it
        // A section also written bare has a citation for the header to govern, so it belongs on the
        // list: the exclusion depends on every citation of the section, not the luckiest one.
        let mixed = asked(
            "core/src/map/join.rs",
            &format!(
                "//! The junction. §8 here, §6.4 {WORKSPACE} in a fixture, and a bare §6.4 in the                  prose.
"
            ),
        );

        assert_eq!(mixed.inheriting, ["6.4", "8"]);
        assert!(mixed.overridden.is_empty());
        let verdict = answered(
            &mixed,
            &format!("{{\"spec\":\"{MAP}\",\"why\":\"the junction\"}}"),
        );
        assert_eq!(verdict.outcome, Outcome::DeclaresWithGaps);
        assert_eq!(verdict.needs_override, ["6.4"]);
    }

    #[test]
    fn the_prompt_names_every_spec_slug_with_its_title_and_offers_none_as_plainly_as_a_slug() {
        let file = asked(
            "core/src/map/join.rs",
            "//! The junction between what a document decided and what the code implements. §8, \
             and §6.4 beside it.\n",
        );

        let prompt = anchor_prompt(&file, &specs(), &Neighbourhood::default());

        for spec in specs() {
            assert!(
                prompt.contains(&spec.slug),
                "a model cannot copy a slug it was never shown: {}",
                spec.slug
            );
            assert!(
                prompt.contains(&spec.title),
                "a list of forty slugs is a list of dates: {}",
                spec.title
            );
        }

        // The file itself, or the model is answering about nothing.
        assert!(prompt.contains("core/src/map/join.rs"));
        assert!(prompt.contains("The junction between what a document decided"));
        assert!(prompt.contains("§8"));
        assert!(prompt.contains("§6.4"));

        // Abstention offered first, priced out loud, and repeated where the doubt actually arises.
        // A prompt that lists forty documents and asks which one it is has already told the model
        // that one of them is the answer.
        assert!(
            prompt.contains("There are two kinds of answer and they are worth exactly the same")
        );
        assert!(prompt.contains("Answer \"none\" only when the file's topic matches NO document"));
        assert!(prompt.contains("a clear topical match is not a guess"));
        // An "abstain whenever you are not sure" paragraph makes a model abstain on answerable files.
        assert!(!prompt.contains("If you are not sure"));
        assert!(!prompt.contains("whenever you cannot tell"));

        // §4.1 is a section of the map document this file does not cite; the prompt must never list
        // what each document contains, since that would hand the model a scorer.
        assert!(
            !prompt.contains("4.1"),
            "the documents' heading lists are read after the answer and are never shown"
        );
    }

    // -----------------------------------------------------------------------------------------
    // The import signal: which edges are evidence, who is asked again, and what they are shown.

    /// A neighbour that placed a file, spelled the way a real verdict is.
    fn placed(file: &str, slug: &str) -> Verdict {
        Verdict {
            file: file.to_owned(),
            proposed: Some(slug.to_owned()),
            outcome: Outcome::Declares,
            unaccounted: Vec::new(),
            needs_override: Vec::new(),
            why: format!("the module comment is about {slug}"),
        }
    }

    /// A neighbour that read the file and declined to place it.
    fn declined(file: &str) -> Verdict {
        Verdict {
            file: file.to_owned(),
            proposed: None,
            outcome: Outcome::Abstained,
            unaccounted: Vec::new(),
            needs_override: Vec::new(),
            why: "two documents fit equally".to_owned(),
        }
    }

    fn edge(from: &str, to: &str) -> crate::map::Import {
        crate::map::Import {
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    fn swept(verdicts: Vec<Verdict>) -> Sweep {
        Sweep {
            verdicts,
            ..Sweep::default()
        }
    }

    fn asked_again<'a>(again: &'a [Reask], file: &str) -> Option<&'a Reask> {
        again.iter().find(|one| one.file == file)
    }

    #[test]
    fn the_first_pass_prompt_is_the_one_the_baseline_was_measured_with() {
        // With an empty neighbourhood the prompt must not drift by a word, or a first pass could
        // not be compared with a second.
        let file = asked("core/src/map/join.rs", "//! The junction. §8 governs it.\n");

        let bare = anchor_prompt(&file, &specs(), &Neighbourhood::default());
        for phrase in [
            "This file does not sit alone",
            "import edge, and never a folder",
            " edges) — ",
        ] {
            assert!(
                !bare.contains(phrase),
                "a first pass has heard from nobody and must not mention neighbours: {phrase}"
            );
        }

        let around = Neighbourhood {
            heard: vec![Neighbour {
                path: "core/src/map/store.rs".to_owned(),
                proposed: Some(MAP.to_owned()),
                why: "the module comment is about the map".to_owned(),
                degree: 8,
            }],
            elided: 0,
        };
        let told = anchor_prompt(&file, &specs(), &around);

        let seam = bare
            .find("----- END FILE -----")
            .expect("the file block ends");
        assert_eq!(
            bare[..seam],
            told[..seam],
            "the block is added after the file's own evidence and never woven through it"
        );
        assert!(told.contains("This file does not sit alone"));
        // Everything the first pass said is still said, abstention included: adding evidence must
        // not drop the paragraph that prices `none`.
        assert!(told.contains("Answer \"none\" only when the file's topic matches NO document"));
        assert!(told.contains("a clear topical match is not a guess"));
    }

    #[test]
    fn a_neighbourhood_is_evidence_in_the_prompt_and_never_a_vote_to_be_counted() {
        let file = asked(
            "shell/src/project/TriagePanel.tsx",
            "// TriagePanel. §8 says which document a citation names.\n",
        );
        let around = Neighbourhood {
            heard: vec![
                Neighbour {
                    path: "shell/src/project/ModeMap.tsx".to_owned(),
                    proposed: Some(MAP.to_owned()),
                    why: "the module comment names the map mode".to_owned(),
                    degree: 8,
                },
                Neighbour {
                    path: "shell/src/data/project-map.ts".to_owned(),
                    proposed: None,
                    why: "two documents fit equally".to_owned(),
                    degree: 10,
                },
            ],
            elided: 3,
        };

        let prompt = anchor_prompt(&file, &specs(), &around);

        // It shows the path, the answer, the sentence behind it, and the degree, which separates a
        // screen that mounts this file from a router that imports half the project.
        assert!(prompt.contains("shell/src/project/ModeMap.tsx (8 edges)"));
        assert!(prompt.contains("the module comment names the map mode"));
        assert!(prompt.contains("shell/src/data/project-map.ts (10 edges) — none"));
        assert!(
            prompt.contains("3 more it shares an edge with that are not shown"),
            "a model shown some of a neighbourhood and not told so is reasoning about a \
             neighbourhood it believes it has seen whole"
        );

        // The prompt offers corroboration and abstention and no counting rule: a vote over
        // neighbours would be a mechanical decider.
        for tally in ["majority", "most of", "the most common", "vote"] {
            assert!(
                !prompt.contains(tally),
                "the graph is evidence in the prompt and never a decider: {tally}"
            );
        }
        assert!(
            prompt.contains(
                "The neighbours disagree with each other. Then they corroborate nothing, and \
                 \"none\" is the answer unless this file itself settles it."
            ),
            "a file whose neighbours disagree has to find `none` EASIER, not harder — the last \
             change that made abstention harder roughly doubled the wrong slugs"
        );
        assert!(prompt.contains("An edge does not mean two files implement the same document"));
    }

    #[test]
    fn an_import_edge_is_read_in_both_directions() {
        // `Structure::imports` records only `ModeMap.tsx -> TriagePanel.tsx`; read one-way, a file
        // would see the modules it uses and never the screen that mounts it, so edges are undirected.
        let first = swept(vec![
            placed("shell/src/project/TriagePanel.tsx", WORKSPACE),
            placed("shell/src/project/ModeMap.tsx", MAP),
        ]);
        let edges = [edge(
            "shell/src/project/ModeMap.tsx",
            "shell/src/project/TriagePanel.tsx",
        )];

        let again = to_reask(&first, &edges);

        let triage_panel = asked_again(&again, "shell/src/project/TriagePanel.tsx")
            .expect("the file the edge points AT has heard from the file it points FROM");
        assert_eq!(triage_panel.reason, ReaskReason::Alone);
        assert_eq!(triage_panel.around.heard.len(), 1);
        assert_eq!(
            triage_panel.around.heard[0].path,
            "shell/src/project/ModeMap.tsx"
        );
        // Both ends of a disagreement are asked again; picking the suspect one would decide the answer.
        assert!(asked_again(&again, "shell/src/project/ModeMap.tsx").is_some());
    }

    #[test]
    fn one_neighbour_agreeing_is_enough_to_leave_a_file_alone() {
        // One agreeing neighbour is enough to leave a file alone. *Any neighbour disagrees* would
        // fire on nearly everything, since cross-document edges are ordinary, and invite right
        // answers to be reconsidered.
        let first = swept(vec![
            placed("core/src/git_exec.rs", WORKSPACE),
            placed("core/src/vcs.rs", WORKSPACE),
            placed("core/src/map/recency.rs", MAP),
            placed("core/src/map/stamp.rs", MAP),
        ]);
        let edges = [
            edge("core/src/vcs.rs", "core/src/git_exec.rs"),
            edge("core/src/map/recency.rs", "core/src/git_exec.rs"),
            edge("core/src/map/stamp.rs", "core/src/git_exec.rs"),
        ];

        let again = to_reask(&first, &edges);

        assert!(
            asked_again(&again, "core/src/git_exec.rs").is_none(),
            "two of its three neighbours read a different document and one read the same one; the \
             one is the corroboration"
        );
        // The two map modules disagree with git_exec and nobody else, so both are asked again.
        assert!(asked_again(&again, "core/src/map/recency.rs").is_some());
    }

    #[test]
    fn a_file_with_nothing_new_to_hear_is_never_asked_a_second_time() {
        // A neighbourhood that says nothing never triggers a re-ask: a second call with no new
        // evidence is just a second sample, which would make this a best-of-two.
        let alone = swept(vec![declined("shell/src/canvas/workflow-model.ts")]);
        assert!(
            to_reask(&alone, &[]).is_empty(),
            "no edges at all, so there is nothing to show it"
        );

        let deaf = swept(vec![
            declined("shell/src/canvas/workflow-model.ts"),
            declined("shell/src/canvas/WorkflowCanvas.tsx"),
        ]);
        let edges = [edge(
            "shell/src/canvas/WorkflowCanvas.tsx",
            "shell/src/canvas/workflow-model.ts",
        )];
        assert!(
            to_reask(&deaf, &edges).is_empty(),
            "its one neighbour abstained too, so a second call would buy a re-sample and nothing \
             else"
        );

        // A neighbour that was never asked about has no answer, so a file whose neighbours were all
        // unasked is never re-asked however it answered.
        let unasked = swept(vec![declined("shell/src/canvas/workflow-model.ts")]);
        assert!(to_reask(&unasked, &edges).is_empty());
    }

    #[test]
    fn a_neighbour_whose_answer_was_unusable_never_enters_a_neighbourhood() {
        // Two unusable answers are left out of the neighbourhood: a rejected slug would spread along
        // an edge, and an unreadable answer is a parse failure, not somebody's reading.
        let first = swept(vec![
            placed("core/src/map/join.rs", WORKSPACE),
            Verdict {
                proposed: Some("2026-01-01-nao-existe-design".to_owned()),
                outcome: Outcome::NoSuchDocument,
                ..placed("core/src/map/store.rs", MAP)
            },
            Verdict {
                proposed: None,
                outcome: Outcome::Unreadable,
                why: format!("{} nobody could read it", crate::map::triage::DAEMON_MARK),
                ..placed("core/src/map/stamp.rs", MAP)
            },
            declined("core/src/map/intent.rs"),
            placed("core/src/map/triage.rs", MAP),
        ]);
        let edges = [
            edge("core/src/map/join.rs", "core/src/map/store.rs"),
            edge("core/src/map/join.rs", "core/src/map/stamp.rs"),
            edge("core/src/map/join.rs", "core/src/map/intent.rs"),
            edge("core/src/map/join.rs", "core/src/map/triage.rs"),
        ];

        let again = to_reask(&first, &edges);
        let junction = asked_again(&again, "core/src/map/join.rs").expect("it is alone");

        let shown: Vec<&str> = junction
            .around
            .heard
            .iter()
            .map(|neighbour| neighbour.path.as_str())
            .collect();
        assert_eq!(shown, ["core/src/map/intent.rs", "core/src/map/triage.rs"]);
        assert!(
            !junction
                .around
                .heard
                .iter()
                .any(|neighbour| neighbour.why.contains(crate::map::triage::DAEMON_MARK)),
            "a sentence this daemon wrote must never be shown as a neighbour's reading"
        );
    }

    #[test]
    fn a_file_that_named_nothing_usable_is_asked_again_for_a_different_reason() {
        // Which rule fired is recorded, since `Silent` and `Alone` fail differently.
        let first = swept(vec![
            declined("shell/src/canvas/map-model.ts"),
            placed("shell/src/project/ModeMap.tsx", MAP),
        ]);
        let edges = [edge(
            "shell/src/project/ModeMap.tsx",
            "shell/src/canvas/map-model.ts",
        )];

        let again = to_reask(&first, &edges);
        let model = asked_again(&again, "shell/src/canvas/map-model.ts").expect("it heard someone");

        assert_eq!(model.reason, ReaskReason::Silent);
        assert!(
            asked_again(&again, "shell/src/project/ModeMap.tsx").is_none(),
            "an abstaining neighbour is not a disagreement, so the file that answered is left \
             exactly where it was"
        );
    }

    #[test]
    fn the_cap_drops_routers_rather_than_whichever_folder_sorts_last() {
        // Degree order drops the file with seventy edges and keeps the one with four; path order
        // would let the alphabet choose the evidence.
        let subject = "core/src/subject.rs";
        let mut verdicts = vec![placed(subject, WORKSPACE)];
        let mut edges = Vec::new();
        for index in 0..MAX_NEIGHBOURS + 1 {
            let neighbour = format!("core/src/n{index:02}.rs");
            verdicts.push(placed(&neighbour, MAP));
            edges.push(edge(subject, &neighbour));
            // Padding gives the neighbours different degrees; padding files are never asked about.
            for pad in 0..index {
                edges.push(edge(
                    &neighbour,
                    &format!("core/src/pad{index:02}_{pad}.rs"),
                ));
            }
        }

        let again = to_reask(&swept(verdicts), &edges);
        let subject = asked_again(&again, subject).expect("it disagrees with all thirteen");

        assert_eq!(subject.around.heard.len(), MAX_NEIGHBOURS);
        assert_eq!(subject.around.elided, 1);
        assert_eq!(subject.around.heard[0].path, "core/src/n00.rs");
        assert_eq!(subject.around.heard[0].degree, 1);
        assert!(
            !subject
                .around
                .heard
                .iter()
                .any(|neighbour| neighbour.path == "core/src/n12.rs"),
            "the file with the most edges is the one the cap drops"
        );
    }

    #[test]
    fn a_second_answer_replaces_a_first_and_a_second_pass_that_never_landed_replaces_nothing() {
        // A failed re-ask must never leave a file worse off than no re-ask: folding the second
        // pass's failures in would delete a good first answer, and the three lists must still
        // partition the files the first pass was handed.
        let first = swept(vec![
            placed("shell/src/project/TriagePanel.tsx", WORKSPACE),
            placed("shell/src/project/StampsPanel.tsx", WORKSPACE),
        ]);
        let second = Sweep {
            verdicts: vec![placed("shell/src/project/TriagePanel.tsx", MAP)],
            failed: vec![(
                "shell/src/project/StampsPanel.tsx".to_owned(),
                "the CLI exited 1".to_owned(),
            )],
            ..Sweep::default()
        };

        let settled = settle(first, second);

        assert_eq!(settled.verdicts.len(), 2);
        assert_eq!(
            settled.verdicts[1].proposed.as_deref(),
            Some(MAP),
            "the second reading of TriagePanel.tsx stands"
        );
        assert_eq!(
            settled.verdicts[0].proposed.as_deref(),
            Some(WORKSPACE),
            "StampsPanel.tsx's second call never landed, so its first answer is untouched"
        );
        assert!(
            settled.failed.is_empty(),
            "a file with a standing verdict must not also appear as a failure, or the three lists \
             stop partitioning anything"
        );
    }

    #[test]
    fn this_module_declares_the_map_spec_and_no_fixture_has_added_a_second() {
        // A second complete declaration written as a plain literal anywhere in this file would put
        // this module under that document. The fixtures interpolate for that reason, and this
        // asserts they still do.
        let me = include_str!("anchor.rs");

        assert_eq!(
            crate::map::join::declaration(me),
            crate::map::join::Declaration::Named("mapa-do-projeto".to_owned()),
            "a fixture in this file has spelled a declaration out, so this module declares twice              and only the first of the two is a header"
        );

        // Independent second defence: the fixture slug is not a document this project has, so a
        // declaration that escaped the first would still be refused.
        assert!(
            specs()
                .iter()
                .all(|spec| !crate::map::join::names_document(FIXTURE, &spec.slug))
        );
    }

    #[test]
    fn a_file_that_already_declares_is_never_asked_anything() {
        // A file that already declares a document is not a question: asking would invite a second
        // header contradicting the first.
        let source = format!("//! §spec {FIXTURE}\n/// and §6.4 below it.\n");

        assert_eq!(
            question("core/src/workflows/graph.rs", &source, &specs()),
            Err(Skipped::AlreadyDeclares(FIXTURE.to_owned()))
        );
    }

    #[test]
    fn a_file_with_nothing_to_inherit_a_declaration_is_not_worth_a_question() {
        // Two ways to have nothing to gain: cite no section, or carry a document on every citation.
        // The header would move no count, so asking would spend a model call to learn nothing.
        assert_eq!(
            question(
                "core/src/workflows/graph.rs",
                &format!("//! §6.4 {WORKSPACE} — the four kinds.\n"),
                &specs()
            ),
            Err(Skipped::NothingWouldInherit)
        );
        assert_eq!(
            question(
                "shell/src/ui/Meter.tsx",
                "// a meter, and nothing claims it\n",
                &specs()
            ),
            Err(Skipped::NothingWouldInherit)
        );
    }

    #[test]
    fn the_window_around_a_citation_is_bounded_and_never_splits_a_character() {
        // The window is the sentence around the mark, not the whole file. Slicing at byte 300
        // inside an `ã` would panic rather than truncate, so it snaps to a char boundary.
        let padding = "ã".repeat(2_000);
        let source = format!("//! {padding} — §7 — {padding}\n");

        let file = asked("core/src/voice.rs", &source);

        let shown = &file.cited[0].around;
        assert!(source.len() > 4_000);
        assert!(
            shown.len() <= 2 * CITATION_RADIUS + 4,
            "the window is bounded: {} bytes",
            shown.len()
        );
        assert!(
            shown.contains("§7"),
            "the mark the window was cut around has to be inside it"
        );
    }

    #[test]
    fn a_file_naming_more_sections_than_the_prompt_shows_says_how_many_it_left_out() {
        // A model shown 20 of 33 sections without being told is reasoning about a file it believes
        // it has seen whole, so the cap is announced.
        let mut source = String::from("//! a file that names a great many sections.\n");
        for number in 1..=25 {
            source.push_str(&format!("// section §{number} is named here.\n"));
        }

        let file = asked("core/src/http.rs", &source);

        assert_eq!(file.inheriting.len(), 25);
        assert_eq!(file.cited.len(), MAX_CITED_SECTIONS);
        assert_eq!(file.elided(), 5);
        assert!(
            anchor_prompt(&file, &specs(), &Neighbourhood::default())
                .contains("5 more it names that are not shown here")
        );
    }

    #[test]
    fn a_document_s_card_reads_its_title_its_numbers_and_not_a_heading_inside_a_fence() {
        // A `#` inside a fenced block would add a phantom section that silently accounts for a
        // citation nothing accounts for, shortening the override list by entries somebody needed.
        let source = "# NucleOS — Mapa do projeto (design)\n\n\
                      ## 0. Decisões fixadas\n\n\
                      ### 4.1 Três tipos\n\n\
                      ## Contrato\n\n\
                      ```rust\n\
                      # 9.9 a heading of nothing\n\
                      ```\n\n\
                      ## 13. Riscos\n";

        let card = spec_card(MAP, source);

        assert_eq!(card.title, "NucleOS — Mapa do projeto (design)");
        assert_eq!(
            card.sections.iter().cloned().collect::<Vec<_>>(),
            ["0", "13", "4.1"],
            "`## Contrato` carries no number and is not a section anything could cite"
        );
        assert!(!card.sections.contains("9.9"));

        // A document with no top-level heading is named by its file.
        assert_eq!(spec_card(MAP, "## 1. Alfa\n").title, MAP);
    }

    /// A runner with one canned answer, `map_intent`'s own fixture spelled the same way.
    fn fake_answering(stdout: &str) -> crate::execution::runner::FakeCommandRunner {
        crate::execution::runner::FakeCommandRunner {
            canned: std::sync::Mutex::new(Some(crate::execution::runner::RunOutcome {
                exit_code: 0,
                stdout: stdout.to_owned(),
                stderr: String::new(),
                session_id: None,
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cache_creation_tokens: None,
                num_turns: None,
                compacted: false,
                model_requested: false,
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_loopback_anchor_question_carries_the_shared_num_ctx() {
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
        let file = asked("core/src/gate.rs", "// the gate, and §7 governs it.\n");

        ask(
            crate::map::intent::Extractor::Loopback {
                client: &client,
                base_url: &base_url,
                model: "qwen2",
            },
            &file,
            &specs(),
            &Neighbourhood::default(),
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

    #[tokio::test]
    async fn a_run_that_nobody_finished_is_an_error_and_never_a_file_the_model_declined() {
        // `map_intent::ask_once` reports most CLI failures as `Ok` with a non-zero code; falling
        // through to a parse yields `Unreadable`, which is honest. What must never happen is that a
        // failed run becomes an abstention.
        let file = asked("core/src/gate.rs", "// the gate, and §7 governs it.\n");
        let failing = crate::execution::runner::FakeCommandRunner {
            fail_times: std::sync::Mutex::new(1),
            ..Default::default()
        };

        assert!(
            ask(
                crate::map::intent::Extractor::Cli(&failing),
                &file,
                &specs(),
                &Neighbourhood::default()
            )
            .await
            .is_err()
        );

        // Ordinary path: the prompt reaches the runner, and a reader that could edit the repository
        // is not used.
        let runner = fake_answering(&format!("{{\"spec\":\"{MAP}\",\"why\":\"the junction\"}}"));
        let said = ask(
            crate::map::intent::Extractor::Cli(&runner),
            &file,
            &specs(),
            &Neighbourhood::default(),
        )
        .await
        .expect("the runner answered");

        assert_eq!(
            parse_proposal(&said).expect("a proposal").spec.as_deref(),
            Some(MAP)
        );
        assert!(
            runner
                .last_prompt
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|prompt| prompt.contains("core/src/gate.rs"))
        );
        assert_eq!(
            *runner.last_tool_policy.lock().unwrap(),
            Some(crate::execution::runner::ToolPolicy::None)
        );
    }

    #[test]
    fn the_grammar_leaves_the_model_somewhere_to_put_not_knowing() {
        // Not `enum: [<every slug>, "none"]`: a grammar with nowhere to put *I do not know* makes
        // the model spell it as a slug, so `Unreadable::NotASlug` must stay reachable.
        let format = anchor_format();

        assert_eq!(format["properties"]["spec"]["type"], "string");
        assert!(
            format["properties"]["spec"].get("enum").is_none(),
            "a constrained sampler would manufacture the guess rather than prevent it"
        );
        assert!(
            format["properties"]["why"].get("minLength").is_none(),
            "a sentence forced out of a model that had nothing to say is a filled field and an \
             empty thought"
        );
        // `minLength` is no contradiction of that: `none` satisfies it, so no slug is forced out of
        // a model that has none. It stops only the empty string, an abstention nobody could read.
        assert_eq!(format["properties"]["spec"]["minLength"], 1);
    }

    #[test]
    fn an_empty_document_is_the_abstention_it_is_and_not_an_answer_nobody_could_read() {
        // `""` is *I do not know* spelled as absence: counted as `Unreadable` it would point
        // whoever debugs at a runner that worked, so it parses as an abstention.
        assert_eq!(
            parse_proposal("{\"spec\":\"\",\"why\":\"two documents fit equally\"}"),
            Ok(Proposal {
                spec: None,
                why: "two documents fit equally".to_owned(),
            })
        );

        let file = asked("core/src/x.rs", "// §1 alone.\n");
        let verdict = adjudicate(
            &file,
            parse_proposal("{\"spec\":\"\",\"why\":\"cannot tell\"}"),
            &specs(),
        );
        assert_eq!(verdict.outcome, Outcome::Abstained);
        assert_ne!(verdict.outcome, Outcome::Unreadable);
        assert!(
            !verdict.why.starts_with(crate::map::triage::DAEMON_MARK),
            "the model said this, so it must not be marked as a sentence a parser wrote"
        );

        // Boundary: an absent or `null` document stays unreadable, since reading it as an
        // abstention would credit a judgement nobody made.
        assert_eq!(
            parse_proposal("{\"why\":\"no document field at all\"}"),
            Err(Unreadable::NotASlug(String::new()))
        );
    }

    #[tokio::test]
    async fn the_cloud_arm_carries_the_only_grammar_that_runner_has() {
        // The local arm gets `anchor_format()` and `temperature: 0`; the CLI has a flag for
        // neither, so its one lever is the standing instruction. Asserted on what the runner was
        // handed.
        let runner = fake_answering("{\"spec\":\"none\",\"why\":\"cannot tell\"}");
        let file = asked("core/src/x.rs", "// §1 alone.\n");

        let _ = ask(
            crate::map::intent::Extractor::Cli(&runner),
            &file,
            &specs(),
            &Neighbourhood::default(),
        )
        .await
        .expect("the fake answers");

        let standing = runner
            .last_append_system_prompt
            .lock()
            .unwrap()
            .clone()
            .expect("a run was made");
        assert_eq!(standing.as_deref(), Some(ANCHOR_OUTPUT_CONTRACT));
        // It must keep saying abstention is free, or a model that wanted to abstain reaches for the
        // nearest slug to fill the field.
        assert!(ANCHOR_OUTPUT_CONTRACT.contains("`none` is a complete and equal answer"));
    }

    #[test]
    fn the_catalogue_is_read_from_where_this_project_keeps_its_documents() {
        // Through `specs_in`, never a walk of its own, so where a project keeps its specs has one
        // answer in this crate.
        let root = std::env::temp_dir().join(format!("nucleos-anchor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("docs/specs")).expect("scratch");
        std::fs::write(
            root.join("docs/specs/2026-01-01-alfa-design.md"),
            "# Alfa (design)\n\n## 3. Beta\n",
        )
        .expect("write");

        let catalogue = catalogue(&root);

        assert_eq!(catalogue.len(), 1);
        assert_eq!(catalogue[0].slug, "2026-01-01-alfa-design");
        assert_eq!(catalogue[0].title, "Alfa (design)");
        assert!(catalogue[0].sections.contains("3"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_five_outcomes_are_counted_apart_and_never_summed() {
        // Two of the five outcomes annotate and three do not, each fixed in a different place.
        // Neither a *not annotated* total nor an annotated total exists, so the gaps stay read.
        let mixed = asked(
            "core/src/map/join.rs",
            "//! §8 and §6.4 together.
",
        );
        let clean = asked(
            "core/src/map/store.rs",
            "//! §9.2, and the shape it keeps.
",
        );
        let proposal = |slug: &str| format!("{{\"spec\":\"{slug}\",\"why\":\"a reason\"}}");

        let counts = tally(&[
            answered(&clean, &proposal(MAP)),
            answered(&mixed, &proposal(MAP)),
            answered(&mixed, &proposal(FIXTURE)),
            answered(&mixed, "{\"spec\":\"none\",\"why\":\"cannot tell\"}"),
            answered(&mixed, "an apology, and no JSON"),
        ]);

        assert_eq!(
            counts,
            AnchorCounts {
                files: 5,
                declares: 1,
                declares_with_gaps: 1,
                abstained: 1,
                no_such_document: 1,
                unreadable: 1,
                needing_overrides: 1,
            }
        );
    }

    #[test]
    fn exposes_current_anchor_prompt_version() {
        // Pinned like `map_triage`'s prompt version: bumping it must be a deliberate, narrated act.

        assert_eq!(ANCHOR_PROMPT_VERSION, 2);

        // The second question is versioned separately so a run can say which of the two moved.
        assert_eq!(NEIGHBOUR_PROMPT_VERSION, 1);
    }
    /// A scratch tree, keyed by process the way `project_map`'s own fixtures are keyed.
    fn scratch(name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("nucleos-sweep-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch");
        root
    }

    fn write(root: &std::path::Path, relative: &str, body: &str) {
        let full = root.join(relative);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
        std::fs::write(full, body).expect("write");
    }

    /// A scratch project holding exactly one document, named by [`FIXTURE`].
    ///
    /// The slug is fictional, for the reason `FIXTURE` gives: this file's own text is walked by
    /// the map, and a fixture naming a real document would be counted as a citation of it.
    fn one_document_project(name: &str) -> std::path::PathBuf {
        let root = scratch(name);
        write(
            &root,
            &format!("docs/specs/{FIXTURE}.md"),
            "# Documento de fixture\n\n## 7. Sete\n",
        );
        root
    }

    #[tokio::test]
    async fn a_sweep_puts_every_file_it_was_handed_into_exactly_one_of_its_three_lists() {
        // A file that was never a question, one whose run died and one the model declined are
        // three different facts, so each lands in exactly one list.
        let root = one_document_project("three-lists");
        write(&root, "core/src/asked.rs", "//! what §7 asks for\n");
        // Nothing would inherit: the one citation already names its own document.
        write(
            &root,
            "core/src/settled.rs",
            &format!("//! §7 {FIXTURE} — already said\n"),
        );
        let files = [
            "core/src/asked.rs".to_owned(),
            "core/src/settled.rs".to_owned(),
            // Not on disk at all, which reads as an empty file and therefore as nothing to inherit.
            "core/src/vanished.rs".to_owned(),
        ];
        let specs = catalogue(&root);
        let runner = fake_answering(&format!(
            "{{\"spec\":\"{FIXTURE}\",\"why\":\"the module comment names it\"}}"
        ));

        let swept = sweep(
            crate::map::intent::Extractor::Cli(&runner),
            &root,
            &files,
            &specs,
        )
        .await;

        assert_eq!(swept.verdicts.len(), 1);
        assert_eq!(swept.verdicts[0].file, "core/src/asked.rs");
        assert_eq!(swept.verdicts[0].outcome, Outcome::Declares);
        assert_eq!(
            swept.skipped,
            vec![
                (
                    "core/src/settled.rs".to_owned(),
                    Skipped::NothingWouldInherit
                ),
                (
                    "core/src/vanished.rs".to_owned(),
                    Skipped::NothingWouldInherit
                ),
            ],
            "a file this walk could not open names no section it could see, which is nobody's \
             model failing"
        );
        assert!(swept.failed.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_run_that_never_happened_is_kept_apart_from_an_answer_nobody_could_read() {
        // *The CLI exited non-zero* points at the machine and *the model put a paragraph where the
        // slug goes* points at the prompt; reporting both as `Outcome::Unreadable` would blame a
        // model for a question nobody asked.
        let root = one_document_project("failed-run");
        write(&root, "core/src/asked.rs", "//! what §7 asks for\n");
        let files = ["core/src/asked.rs".to_owned()];
        let specs = catalogue(&root);
        // `fail_times` is a countdown, and one call is all this sweep makes.
        let runner = crate::execution::runner::FakeCommandRunner {
            fail_times: std::sync::Mutex::new(1),
            ..Default::default()
        };

        let swept = sweep(
            crate::map::intent::Extractor::Cli(&runner),
            &root,
            &files,
            &specs,
        )
        .await;

        assert!(swept.verdicts.is_empty(), "nobody was asked anything");
        assert!(
            swept.skipped.is_empty(),
            "and it was a perfectly good question"
        );
        assert_eq!(swept.failed.len(), 1);
        assert_eq!(swept.failed[0].0, "core/src/asked.rs");

        let _ = std::fs::remove_dir_all(&root);
    }

    // -----------------------------------------------------------------------------------------
    // The harness: this module's caller, and the ground truth it is judged against.

    /// File/document pairs whose right answer was written down before any model ran.
    ///
    /// With no mechanical veto on a proposed document, this table is the only check on whether a
    /// proposal is right, and it is worth something only because it predates every run. Never
    /// edit a pair to match a model's answer.
    const GROUND_TRUTH: &[(&str, &str)] = &[
        (
            "core/src/integrations/email.rs",
            "2026-07-28-email-pillar-design",
        ),
        ("core/src/browser.rs", "2026-08-15-pilar-de-browser-design"),
        (
            "core/crates/nucleos-base/src/browser_policy.rs",
            "2026-08-15-pilar-de-browser-design",
        ),
        (
            "core/src/browser/wheel.rs",
            "2026-08-15-pilar-de-browser-design",
        ),
        (
            "core/src/integrations/web.rs",
            "2026-08-01-pilar-de-web-design",
        ),
        (
            "core/crates/nucleos-base/src/web_client.rs",
            "2026-08-01-pilar-de-web-design",
        ),
        ("core/src/execution/vcs.rs", "2026-08-02-fila-vcs-design"),
        (
            "core/src/execution/git_exec.rs",
            "2026-08-02-fila-vcs-design",
        ),
        (
            "core/src/integrations/github.rs",
            "2026-08-19-modulo-de-github-design",
        ),
        (
            "core/src/execution/job.rs",
            "2026-07-29-autopilot-job-graph-design",
        ),
        (
            "core/src/map/intent.rs",
            "2026-08-24-mapa-do-projeto-design",
        ),
        ("core/src/map/store.rs", "2026-08-24-mapa-do-projeto-design"),
        ("core/src/map/stamp.rs", "2026-08-24-mapa-do-projeto-design"),
        (
            "shell/src/project/TriagePanel.tsx",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "shell/src/project/JunctionPanel.tsx",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "shell/src/project/StampsPanel.tsx",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "shell/src/project/ModeMap.tsx",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "shell/src/canvas/map-model.ts",
            "2026-08-24-mapa-do-projeto-design",
        ),
        ("core/src/map/join.rs", "2026-08-24-mapa-do-projeto-design"),
        (
            "core/src/map/recency.rs",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "core/src/map/anchor.rs",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "core/src/map/triage.rs",
            "2026-08-24-mapa-do-projeto-design",
        ),
        ("core/src/map.rs", "2026-08-24-mapa-do-projeto-design"),
        (
            "shell/src/data/project-map.ts",
            "2026-08-24-mapa-do-projeto-design",
        ),
        (
            "core/src/workflows/graph.rs",
            "2026-08-24-motor-de-workflows-design",
        ),
        (
            "core/src/workflows.rs",
            "2026-08-24-motor-de-workflows-design",
        ),
        (
            "shell/src/canvas/workflow-model.ts",
            "2026-08-24-motor-de-workflows-design",
        ),
    ];

    #[test]
    fn the_ground_truth_names_only_pairs_this_project_can_be_asked_about() {
        // Runs in the ordinary suite, unlike the harness runs below: it costs nothing to check.
        assert_eq!(GROUND_TRUTH.len(), 27);

        let root = repository_root();
        let specs = catalogue(&root);

        // A worktree or fresh clone may not carry the spec corpus; that is a fact about the
        // checkout, not about this table, so the check is skipped.
        let slugs: BTreeSet<&str> = specs.iter().map(|spec| spec.slug.as_str()).collect();
        if !GROUND_TRUTH.iter().any(|(_, slug)| slugs.contains(slug)) {
            eprintln!(
                "skipped: {} holds none of the {} documents this table scores against, so there is \
                 nothing here to check it with. The map reads specs from `docs/specs/` and \
                 `docs/superpowers/specs/` only; put the corpus there to run this.",
                root.display(),
                GROUND_TRUTH.len()
            );
            return;
        }
        for (file, slug) in GROUND_TRUTH {
            assert!(
                slugs.contains(slug),
                "the ground truth scores {file} against {slug}, which this project does not have"
            );
            let source = std::fs::read_to_string(root.join(file))
                .unwrap_or_else(|_| panic!("the ground truth names {file}, not in this checkout"));
            match question(file, &source, &specs) {
                Ok(_) => {}
                // A file already decided by hand is not a defect in this table: `question` refuses
                // it, so no run scores it, but the pair must still agree with the declaration.
                Err(Skipped::AlreadyDeclares(declared)) => assert!(
                    crate::map::join::names_document(&declared, slug),
                    "{file} declares {declared}, and the ground truth written before any run says \
                     it is {slug} — one of the two is wrong and the table is the older of them"
                ),
                Err(Skipped::NothingWouldInherit) => panic!(
                    "the ground truth names {file}, which no run can score: it has nothing that \
                     would inherit a declaration, so it is never put to a model at all"
                ),
            }
        }
    }

    /// The repository this measurement is about.
    ///
    /// Derived from the crate, not the working directory: `cargo test` runs with the crate as its
    /// cwd, and a harness answering about `core/` alone would sweep only part of the repository.
    /// `NUCLEOS_ANCHOR_ROOT` overrides it.
    fn repository_root() -> std::path::PathBuf {
        std::env::var("NUCLEOS_ANCHOR_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    // `core/crates/nucleos-app`: three levels below the repository.
                    .ancestors()
                    .nth(3)
                    .expect("the crate sits inside the repository")
                    .to_path_buf()
            })
    }

    /// A cloud brain, one per lane.
    ///
    /// One runner per lane rather than one shared: the struct is three strings, and a lane whose
    /// future owns everything it borrows is a lane that can be spawned.
    fn brain() -> crate::execution::runner::ClaudeCliRunner {
        crate::execution::runner::ClaudeCliRunner {
            model: std::env::var("NUCLEOS_ANCHOR_MODEL").unwrap_or_else(|_| "sonnet".to_owned()),
            plan_model: None,
            review_model: None,
            resolve_model: None,
            resolve_effort: None,
        }
    }

    /// How many model calls a run keeps in flight.
    ///
    /// A spending decision, and therefore not [`sweep`]'s. Eight suits a cloud CLI; a local brain
    /// would want one. `NUCLEOS_ANCHOR_LANES` overrides it.
    fn lanes() -> usize {
        std::env::var("NUCLEOS_ANCHOR_LANES")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|lanes| *lanes > 0)
            .unwrap_or(8)
    }

    /// Shard the list across lanes, sweep each lane, and put the answers back into one order.
    ///
    /// Strided rather than chunked: the list is sorted by path, so a contiguous chunk is a
    /// contiguous folder and one lane would draw every large file beside another.
    async fn sweep_in_lanes(root: &std::path::Path, files: &[String], specs: &[Spec]) -> Sweep {
        let lanes = lanes();
        let mut running = tokio::task::JoinSet::new();
        for lane in 0..lanes {
            let root = root.to_path_buf();
            let specs = specs.to_vec();
            let mine: Vec<String> = files.iter().skip(lane).step_by(lanes).cloned().collect();
            running.spawn(async move {
                let runner = brain();
                sweep(
                    crate::map::intent::Extractor::Cli(&runner),
                    &root,
                    &mine,
                    &specs,
                )
                .await
            });
        }

        gathered(running).await
    }

    /// The second round, sharded the same way and put back into the same order.
    ///
    /// Strided over [`to_reask`]'s output, for [`sweep_in_lanes`]'s reason.
    async fn reask_in_lanes(root: &std::path::Path, again: &[Reask], specs: &[Spec]) -> Sweep {
        let lanes = lanes();
        let mut running = tokio::task::JoinSet::new();
        for lane in 0..lanes {
            let root = root.to_path_buf();
            let specs = specs.to_vec();
            let mine: Vec<Reask> = again.iter().skip(lane).step_by(lanes).cloned().collect();
            running.spawn(async move {
                let runner = brain();
                reask(
                    crate::map::intent::Extractor::Cli(&runner),
                    &root,
                    &mine,
                    &specs,
                )
                .await
            });
        }
        gathered(running).await
    }

    /// Join every lane and put the answers back into one order.
    ///
    /// Sorted by file, because the report is read as a diff and an order the scheduler chose
    /// changes between two runs over an unchanged repository.
    async fn gathered(mut running: tokio::task::JoinSet<Sweep>) -> Sweep {
        let mut whole = Sweep::default();
        while let Some(lane) = running.join_next().await {
            let lane = lane.expect("a lane panicked");
            whole.verdicts.extend(lane.verdicts);
            whole.skipped.extend(lane.skipped);
            whole.failed.extend(lane.failed);
        }
        whole
            .verdicts
            .sort_by(|left, right| left.file.cmp(&right.file));
        whole.skipped.sort_by(|left, right| left.0.cmp(&right.0));
        whole.failed.sort_by(|left, right| left.0.cmp(&right.0));
        whole
    }

    /// Where a run writes itself down, and it refuses to start without one.
    ///
    /// No default path, deliberately: a measurement that quietly wrote its report somewhere is a
    /// measurement whose stale copy somebody reads six months later.
    fn report_path() -> std::path::PathBuf {
        std::path::PathBuf::from(
            std::env::var("NUCLEOS_ANCHOR_OUT")
                .expect("NUCLEOS_ANCHOR_OUT must name where the proposal is written"),
        )
    }

    /// One verdict as the report carries it.
    fn row(verdict: &Verdict) -> serde_json::Value {
        serde_json::json!({
            "file": verdict.file,
            "proposed": verdict.proposed,
            "outcome": verdict.outcome,
            "unaccounted": verdict.unaccounted,
            "needs_override": verdict.needs_override,
            "why": verdict.why,
        })
    }

    /// The header every report carries, so a header found to be wrong in six months is traceable to
    /// the question that produced it.
    fn provenance(swept: &Sweep, files: usize) -> serde_json::Value {
        let counts = tally(&swept.verdicts);
        let sections: usize = swept
            .verdicts
            .iter()
            .map(|verdict| verdict.needs_override.len())
            .sum();
        serde_json::json!({
            "anchor_prompt_version": ANCHOR_PROMPT_VERSION,
            "neighbour_prompt_version": NEIGHBOUR_PROMPT_VERSION,
            "max_neighbours": MAX_NEIGHBOURS,
            "run_at": chrono::Utc::now().to_rfc3339(),
            "model": brain().model,
            "lanes": lanes(),
            "root": repository_root().to_string_lossy(),
            "files_walked": files,
            "counts": counts,
            "skipped": swept.skipped.len(),
            "failed": swept.failed.len(),
            "override_backlog": {"files": counts.needing_overrides, "sections": sections},
        })
    }

    /// The report's two lists of files nobody proposed anything for, shaped for JSON.
    ///
    /// Named apart in the file as they are named apart in [`Sweep`], because collapsing them is
    /// exactly what that type exists to prevent.
    fn unasked(swept: &Sweep) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        (
            swept
                .skipped
                .iter()
                .map(|(file, why)| serde_json::json!({"file": file, "why": format!("{why:?}")}))
                .collect(),
            swept
                .failed
                .iter()
                .map(|(file, error)| serde_json::json!({"file": file, "error": error}))
                .collect(),
        )
    }

    /// Score the pairs whose answer was known before any model ran.
    ///
    /// A separate run from the sweep, not a step inside it: the sweep is only worth running once
    /// this passes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "spawns the real Claude CLI once per file and spends money; run with --include-ignored"]
    async fn the_ground_truth_is_scored_before_any_sweep_is_run() {
        let root = repository_root();
        let specs = catalogue(&root);
        let structure = crate::map::structure(&root).expect("the walk reads this tree");
        let files: Vec<String> = GROUND_TRUTH
            .iter()
            .map(|(file, _)| (*file).to_owned())
            .collect();

        let first = sweep_in_lanes(&root, &files, &specs).await;
        let again = to_reask(&first, &structure.imports);
        let second = reask_in_lanes(&root, &again, &specs).await;
        let swept = settle(first.clone(), second.clone());

        let (before, wrong_before, _) = scored(&first);
        let (hits, wrong, pairs) = scored(&swept);

        for (file, expected) in GROUND_TRUTH {
            let verdict = standing(&swept, file);
            let proposed = verdict.and_then(|verdict| verdict.proposed.as_deref());
            if proposed != Some(*expected) {
                println!(
                    "MISS {file}\n  expected {expected}\n  proposed {}\n  because  {}",
                    proposed.unwrap_or("(nothing)"),
                    verdict.map_or("(this file was never asked about)", |verdict| verdict
                        .why
                        .as_str()),
                );
            }
        }

        // What the second pass actually did to each file it touched, printed rather than summed.
        // A pass that fixed three answers and broke two is not a pass that fixed one.
        let moved: Vec<serde_json::Value> = again
            .iter()
            .map(|one| {
                let was = standing(&first, &one.file).and_then(|verdict| verdict.proposed.clone());
                let now = standing(&swept, &one.file).and_then(|verdict| verdict.proposed.clone());
                let truth = GROUND_TRUTH
                    .iter()
                    .find(|(file, _)| *file == one.file)
                    .map(|(_, slug)| *slug);
                println!(
                    "REASK {} ({:?}, {} neighbours)\n  was {}\n  now {}\n  truth {}",
                    one.file,
                    one.reason,
                    one.around.heard.len(),
                    was.as_deref().unwrap_or("(none)"),
                    now.as_deref().unwrap_or("(none)"),
                    truth.unwrap_or("(not in the table)"),
                );
                serde_json::json!({
                    "file": one.file,
                    "reason": one.reason,
                    "neighbours": one.around,
                    "first": was,
                    "settled": now,
                    "truth": truth,
                })
            })
            .collect();

        let (skipped, failed) = unasked(&first);
        let (_, failed_again) = unasked(&second);
        let report = serde_json::json!({
            "provenance": provenance(&swept, files.len()),
            "hit_rate": {"hits": hits, "of": GROUND_TRUTH.len(), "wrong_slugs": wrong},
            "first_pass": {
                "hits": before,
                "of": GROUND_TRUTH.len(),
                "wrong_slugs": wrong_before,
                "counts": tally(&first.verdicts),
            },
            "reasked": moved,
            "pairs": pairs,
            "skipped": skipped,
            "failed": failed,
            "second_pass_failed": failed_again,
        });
        std::fs::write(
            report_path(),
            serde_json::to_string_pretty(&report).expect("the report serialises"),
        )
        .expect("the report is written");

        println!(
            "ground truth: {hits}/{} settled, {before}/{} on the first pass alone; wrong slugs \
             {wrong} settled against {wrong_before} first; {} files asked a second time",
            GROUND_TRUTH.len(),
            GROUND_TRUTH.len(),
            again.len(),
        );
        assert_eq!(
            hits,
            GROUND_TRUTH.len(),
            "anything short of the whole table stops the sweep and reports the misses BY NAME — \
             the lines above are that report"
        );
    }

    /// One file's standing verdict in a sweep, or nothing if it never got one.
    fn standing<'a>(swept: &'a Sweep, file: &str) -> Option<&'a Verdict> {
        swept.verdicts.iter().find(|verdict| verdict.file == file)
    }

    /// A sweep against [`GROUND_TRUTH`]: how many it got right, how many wrong slugs it produced,
    /// and the row-per-pair the report carries.
    fn scored(swept: &Sweep) -> (usize, usize, Vec<serde_json::Value>) {
        let mut hits = 0usize;
        let mut wrong = 0usize;
        let mut pairs = Vec::new();
        for (file, expected) in GROUND_TRUTH {
            let verdict = standing(swept, file);
            let proposed = verdict.and_then(|verdict| verdict.proposed.as_deref());
            let hit = proposed == Some(*expected);
            if hit {
                hits += 1;
            } else if proposed.is_some() {
                wrong += 1;
            }
            pairs.push(serde_json::json!({
                "file": file,
                "expected": expected,
                "hit": hit,
                "verdict": verdict.map(row),
            }));
        }
        (hits, wrong, pairs)
    }

    /// Every `#`-headed line of every document this project has, as a decision nobody approved.
    ///
    /// A stand-in, named as one: it measures the join without an approved intention layer.
    fn pseudo_decisions(root: &Path) -> Vec<crate::map::store::Decision> {
        let mut decisions = Vec::new();
        for relative in crate::map::intent::specs_in(root) {
            let Ok(source) = std::fs::read_to_string(root.join(&relative)) else {
                continue;
            };
            let slug = crate::map::intent::spec_slug(&relative);
            // `starts_with` on the untrimmed line: an indented `#` is inside a code block in
            // Markdown, so it is not a heading.
            for line in source.lines().filter(|line| line.starts_with('#')) {
                decisions.push(crate::map::store::Decision {
                    id: decisions.len() as i64 + 1,
                    spec_slug: slug.clone(),
                    // The heading verbatim, because that is what an approved decision carries:
                    // `Anchored::section` is the string the owner said yes to, and the number is an
                    // internal step `join` takes off it.
                    section: line.trim().to_owned(),
                    ordinal: decisions.len() as i64 + 1,
                    text: line.trim().to_owned(),
                    kind: crate::map::intent::Kind::Character,
                    brain: "stand-in".to_owned(),
                    extracted_at: "2026-08-24T00:00:00Z".to_owned(),
                    approved_at: Some("2026-08-24T00:00:00Z".to_owned()),
                });
            }
        }
        decisions
    }

    /// Print the join's scoreboard, measured through the stand-in above.
    ///
    /// It lives here, not in `join`'s tests, because it asserts nothing: it is a run's record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "reads a whole real repository and shells out to git; run with --include-ignored"]
    async fn the_scoreboard_is_measured_through_the_stand_in_intention_layer() {
        let root = repository_root();
        let decisions = pseudo_decisions(&root);
        let slugs: Vec<String> = crate::map::intent::specs_in(&root)
            .iter()
            .map(|relative| crate::map::intent::spec_slug(relative))
            .collect();
        let structure = crate::map::structure(&root).expect("the walk reads this tree");

        let mut junction = crate::map::join::join(
            &decisions,
            &structure.modules,
            &structure.foreign,
            &slugs,
            &unrecorded(),
        );
        let walked = crate::map::recency::walk(&root).await;
        let recency = crate::map::recency::order(&mut junction.decisions, &walked);

        let moved: BTreeSet<i64> = recency
            .ages
            .values()
            .filter_map(|age| match age {
                crate::map::recency::Age::Moved { at } => Some(*at),
                _ => None,
            })
            .collect();

        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "intention_layer": {
                    "kind": "stand-in: every `#`-headed line of every document specs_in finds",
                    "documents": slugs.len(),
                    "pseudo_decisions": decisions.len(),
                },
                "counts": junction.counts,
                "unclaimed": junction.unclaimed.len(),
                "unmatched": junction.unmatched.len(),
                "recency": {
                    "window_commits": recency.window,
                    "decisions_inside_the_window": recency
                        .ages
                        .values()
                        .filter(|age| matches!(age, crate::map::recency::Age::Moved { .. }))
                        .count(),
                    "distinct_timestamps": moved.len(),
                },
            }))
            .expect("the scoreboard serialises")
        );
    }
    /// Ask about every file this map reads a `§` out of, and write the proposal down.
    ///
    /// Only run this once the ground-truth run above has passed. Nothing enforces that: the two
    /// are separate runs against a repository that changes between them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "spawns the real Claude CLI once per file and spends money; run with --include-ignored"]
    async fn the_repository_is_swept_and_the_proposal_is_written_down() {
        let root = repository_root();
        let specs = catalogue(&root);
        let structure = crate::map::structure(&root).expect("the walk reads this tree");
        let files = crate::map::citing_files(&root).expect("the walk reads this tree");

        let first = sweep_in_lanes(&root, &files, &specs).await;
        let again = to_reask(&first, &structure.imports);
        let second = reask_in_lanes(&root, &again, &specs).await;
        let swept = settle(first.clone(), second.clone());

        let (skipped, failed) = unasked(&first);
        let (_, failed_again) = unasked(&second);
        let report = serde_json::json!({
            "provenance": provenance(&swept, files.len()),
            "caveats": caveats(),
            "summary": summary(&swept, &first, &again, skipped.len(), failed.len(), failed_again.len()),
            "files": swept
                .verdicts
                .iter()
                .map(|verdict| proposal_row(verdict, &first, &again))
                .collect::<Vec<_>>(),
            "abstained": bare(&swept, Outcome::Abstained),
            "no_such_document": bare(&swept, Outcome::NoSuchDocument),
            "unreadable": bare(&swept, Outcome::Unreadable),
            "override_backlog": backlog(&swept),
            "neighbour_cap_bound": capped(&again),
            "reasked": again,
            "skipped": skipped,
            "failed": failed,
            "second_pass_failed": failed_again,
        });
        std::fs::write(
            report_path(),
            serde_json::to_string_pretty(&report).expect("the report serialises"),
        )
        .expect("the report is written");

        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "provenance": report["provenance"],
                "summary": report["summary"],
            }))
            .expect("the header serialises")
        );
        assert_eq!(
            swept.verdicts.len() + swept.skipped.len() + swept.failed.len(),
            files.len(),
            "every file handed in has to come back in exactly one of the three lists"
        );
    }

    /// One file as the proposal carries it: the answer, and which question produced it.
    ///
    /// Every row says which pass settled it, because the two groups do not deserve the same
    /// confidence: a file asked again has a first answer that was doubted.
    fn proposal_row(verdict: &Verdict, first: &Sweep, again: &[Reask]) -> serde_json::Value {
        let mut carried = row(verdict);
        let was = again
            .iter()
            .find(|one| one.file == verdict.file)
            .and(standing(first, &verdict.file));
        let object = carried.as_object_mut().expect("a row is an object");
        match was {
            None => {
                object.insert("settled_by".into(), "first_pass".into());
            }
            Some(before) => {
                let changed = before.proposed != verdict.proposed;
                object.insert(
                    "settled_by".into(),
                    if changed {
                        "neighbourhood_changed_it"
                    } else {
                        "neighbourhood_confirmed_it"
                    }
                    .into(),
                );
                object.insert(
                    "first_pass_proposed".into(),
                    serde_json::to_value(&before.proposed).expect("a slug serialises"),
                );
                object.insert(
                    "first_pass_why".into(),
                    serde_json::Value::String(before.why.clone()),
                );
            }
        }
        carried
    }

    /// The files that end up bare with one particular outcome, by name and with the sentence that
    /// left them there.
    fn bare(swept: &Sweep, outcome: Outcome) -> Vec<serde_json::Value> {
        swept
            .verdicts
            .iter()
            .filter(|verdict| verdict.outcome == outcome)
            .map(|verdict| {
                serde_json::json!({
                    "file": verdict.file,
                    "proposed": verdict.proposed,
                    "why": verdict.why,
                })
            })
            .collect()
    }

    /// The sections somebody has to write a `§N slug` on by hand, per file, worst first.
    ///
    /// Built from [`Verdict::needs_override`], not [`Verdict::unaccounted`]: a section no document
    /// has cannot be overridden onto anything, so listing it would send somebody on a dead errand.
    fn backlog(swept: &Sweep) -> Vec<serde_json::Value> {
        let mut rows: Vec<&Verdict> = swept
            .verdicts
            .iter()
            .filter(|verdict| !verdict.needs_override.is_empty())
            .collect();
        rows.sort_by(|left, right| {
            right
                .needs_override
                .len()
                .cmp(&left.needs_override.len())
                .then_with(|| left.file.cmp(&right.file))
        });
        rows.into_iter()
            .map(|verdict| {
                serde_json::json!({
                    "file": verdict.file,
                    "sections": verdict.needs_override,
                    "count": verdict.needs_override.len(),
                    "unaccounted": verdict.unaccounted,
                })
            })
            .collect()
    }

    /// Every file where [`MAX_NEIGHBOURS`] actually bound, with what it showed and what it dropped.
    ///
    /// A list rather than a number, so each file the cap cut can be inspected by name.
    fn capped(again: &[Reask]) -> Vec<serde_json::Value> {
        again
            .iter()
            .filter(|one| one.around.elided > 0)
            .map(|one| {
                serde_json::json!({
                    "file": one.file,
                    "shown": one.around.heard.len(),
                    "elided": one.around.elided,
                    "of": one.around.heard.len() + one.around.elided,
                })
            })
            .collect()
    }

    /// The block a reader can decide from without opening the per-file data.
    ///
    /// Unlike [`AnchorCounts`], this also totals the two annotating counts, but it keeps them
    /// apart too so the gaps stay visible.
    fn summary(
        swept: &Sweep,
        first: &Sweep,
        again: &[Reask],
        skipped: usize,
        failed: usize,
        failed_again: usize,
    ) -> serde_json::Value {
        let counts = tally(&swept.verdicts);
        let sections: usize = swept
            .verdicts
            .iter()
            .map(|verdict| verdict.needs_override.len())
            .sum();
        let changed = again
            .iter()
            .filter(|one| {
                standing(first, &one.file).map(|before| &before.proposed)
                    != standing(swept, &one.file).map(|now| &now.proposed)
            })
            .count();
        serde_json::json!({
            "would_annotate": counts.declares + counts.declares_with_gaps,
            "of_which_clean": counts.declares,
            "of_which_with_unaccounted_sections": counts.declares_with_gaps,
            "left_bare": {
                "total": counts.abstained
                    + counts.no_such_document
                    + counts.unreadable
                    + skipped
                    + failed,
                "abstained": counts.abstained,
                "no_such_document": counts.no_such_document,
                "unreadable": counts.unreadable,
                "never_asked": skipped,
                "run_never_finished": failed,
            },
            "settled_by": {
                "first_pass_alone": counts.files.saturating_sub(again.len()),
                "asked_a_second_time": again.len(),
                "of_which_the_neighbourhood_changed": changed,
                "second_pass_never_finished": failed_again,
            },
            "override_backlog": {"files": counts.needing_overrides, "sections": sections},
            "neighbour_cap": {
                "max_neighbours": MAX_NEIGHBOURS,
                "bound_on_files": again.iter().filter(|one| one.around.elided > 0).count(),
            },
            "model_calls": {"first_pass": counts.files, "second_pass": again.len()},
        })
    }

    /// What this proposal is not, written into the proposal itself.
    ///
    /// Written into the report because it is the file somebody opens months later; each entry is
    /// a live doubt about the evidence beside it.
    fn caveats() -> serde_json::Value {
        serde_json::json!({
            "this_is_one_sample_and_not_the_answer":
                "The cloud arm samples: it has no temperature control and no grammar, only a \
                 standing instruction. Which files got a second question also depends on what the \
                 first pass happened to answer, so the mechanism is a function of the repository \
                 AND the first sample. A second run of this sweep would propose a different set. \
                 Nothing here is a measurement of this repository; it is one reading of it.",
            "the_gate_measured_a_thinner_signal_than_this_run_uses":
                "The 28-pair gate scored 27, 27 and 28 of 28, agreeing on 26. It shows a file only \
                 the neighbours that were themselves asked about, and inside 28 files most \
                 neighbourhoods are nearly empty — a since-removed module had six neighbours in this \
                 repository and none inside the gate, and it was one of the two files the gate \
                 missed. This sweep gives every module its real neighbourhood, so its accuracy is \
                 PLAUSIBLY better than 26 of 28. That is an expectation and not a measurement: \
                 nothing has scored the sweep, and nothing can without a ground truth of its own.",
            "the_ground_truth_itself_may_be_wrong_about_map_join":
                "In one gate run `core/src/map/join.rs` abstained through both passes, arguing that \
                 a module ABOUT citations writes its §-marks as examples of the mechanism rather \
                 than as references to a document. That reading is defensible, and the \
                 ground-truth table calls the entry certain. If the table is wrong about one of \
                 its 28 then the denominator every number here leans on is itself in question. \
                 Only the owner can settle it.",
            "zero_regressions_is_fourteen_events":
                "Across three gate runs the second pass was asked 14 times, changed 8 answers, and \
                 every one of the 8 moved to the right document with none moving the other way. \
                 Five of the 14 were the `Alone` trigger firing on files that were right and \
                 lonely — `github.rs` and `job.rs`, shown a neighbourhood that disagreed with a \
                 correct answer. They held. Five events is thin evidence that showing a right \
                 answer a hostile neighbourhood is safe, and thin evidence that survived is still \
                 thin evidence.",
            "the_neighbour_cap_does_real_work_here_for_the_first_time":
                "MAX_NEIGHBOURS never bound in any gate run: the largest neighbourhood among the \
                 28 was seven. Its degree ordering — drop the routers, keep the file with four \
                 edges — is argued from the graph's shape and held by a unit test, and this sweep \
                 is the first time it has run against a real hub. `neighbour_cap_bound` below is \
                 that record.",
            "nothing_here_has_been_applied":
                "This file is a proposal. No source file's citations were touched by the run that \
                 wrote it, and applying it is a separate decision with a separate review.",
        })
    }
}
