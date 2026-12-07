//! §spec mapa-do-projeto
//!
//! The intention layer of a project's map: what a spec decided, one line at a time.
//!
//! Pure: the prompt and the parse take text and return data, so they are testable without a
//! model running. Nothing here knows SQL, HTTP or which model answered; `map/store.rs` holds the
//! rows, `http.rs` the routes, and the caller chooses the runner.
//!
//! A model reads the document and proposes, the owner approves line by line, and nothing reaches
//! the map unapproved. The model compresses and never certifies: it makes a long document small
//! enough that human attention fits again.

use serde::{Deserialize, Serialize};

/// What kind of decision this is, and so what it will one day ask of the owner.
///
/// Two variants on purpose. A third kind (about scope, process or the document itself) can be
/// implemented by no code and asks nothing of anybody, so it is dropped on approval and never
/// stored; a variant would make it a row this table can hold.
///
/// Two wire forms, not interchangeable: `as_str`/`from_wire` are the storage form (`b`, `c`,
/// constrained by the column's CHECK) and serde is the JSON form (`countable`, `character`) the
/// window reads. Tests pin both so neither is renamed into agreement with the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Names a number, a set, or a coverage claim — something that can later be counted and agreed
    /// or disagreed with. Asks the owner nothing while it holds, and reaches them when it breaks.
    Countable,
    /// About character: what a thing is, or is not. No count decides it, so total coverage and the
    /// wrong thing are compatible. This is the kind that only a stamp can answer.
    Character,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Countable => "b",
            Self::Character => "c",
        }
    }

    /// `b` or `c`, and nothing else.
    ///
    /// Returns `None` rather than falling back as [`crate::chats::Brain::from_wire`] does: a
    /// brain nobody chose has a safe default, a decision whose kind nobody could read has none.
    /// Guessing either kind would claim something; dropping the line claims nothing.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "b" => Some(Self::Countable),
            "c" => Some(Self::Character),
            _ => None,
        }
    }
}

/// How much of a document is sent. Beyond this it is cut — at a line boundary where there is one —
/// and the cut is stated.
pub const MAX_SPEC_BYTES: usize = 60_000;

/// The document, cut at a line if it must be, and whether it was.
fn bounded(source: &str) -> (&str, bool) {
    if source.len() <= MAX_SPEC_BYTES {
        return (source, false);
    }
    // Backed off to a character boundary before slicing: these specs are Portuguese, so byte
    // 60_000 often lands inside a `ç`, an `ã` or a `§`, and `&source[..60_000]` would panic
    // instead of truncating.
    let mut ceiling = MAX_SPEC_BYTES;
    while ceiling > 0 && !source.is_char_boundary(ceiling) {
        ceiling -= 1;
    }
    let cut = source[..ceiling].rfind('\n').unwrap_or(ceiling);
    (&source[..cut], true)
}

/// What to ask a model about one spec.
///
/// Each rule has a cost behind it. A model that invents produces an approved line nothing
/// decided, which the owner then owes a stamp on forever. A line with no section can never be
/// anchored to code. The three kinds are spelled out because they decide how much the owner
/// has to read.
///
/// Says nothing about the document's language: decisions must come back in the document's own
/// words, since a translation is a paraphrase the owner cannot check at a glance.
pub fn extraction_prompt(spec_slug: &str, source: &str) -> String {
    let (body, was_cut) = bounded(source);
    let cut_note = if was_cut {
        "\n\n[The document was truncated at a line boundary to fit. Decisions after the cut are \
         not yours to guess at.]"
    } else {
        ""
    };

    format!(
        "You are reading one design document and listing the decisions it fixes.\n\
         \n\
         A decision is something the document SETTLES about the product — a rule that code either \
         follows or does not. Three kinds exist, and only two of them belong in your list.\n\
         \n\
         1. About scope, process, or the document itself. No code can implement it. Example: \"Two \
         specs, and the page comes first.\" LEAVE THESE OUT ENTIRELY.\n\
         2. Names something countable — a number, a set, a coverage claim — so that something could \
         later count the code and agree or disagree. Example: \"agent, command, decision, fan\", \
         which is four kinds and an enum that has four. kind = \"b\".\n\
         3. About character: what a thing IS or IS NOT. No count decides it. Example: \"Code mode is \
         a review surface, not an IDE.\" kind = \"c\".\n\
         \n\
         Rules:\n\
         - One entry per decision. Never merge two into one line.\n\
         - `section` is the heading the decision came from, copied verbatim from the document, \
         including its number. If you cannot point at one heading, leave it out.\n\
         - `text` is ONE sentence saying what was decided, in the document's own language. Not a \
         summary of the section — the decision.\n\
         - Invent nothing. If the document settles four things, return four. An empty list is a \
         valid answer.\n\
         - At most 20 entries, and prefer fewer.\n\
         \n\
         Answer with JSON only, shaped exactly like this and nothing else:\n\
         {{\"decisions\":[{{\"section\":\"...\",\"text\":\"...\",\"kind\":\"b\"}}]}}\n\
         \n\
         The document is `{spec_slug}`:\n\
         \n\
         ----- BEGIN DOCUMENT -----\n\
         {body}\n\
         ----- END DOCUMENT -----{cut_note}"
    )
}

/// One decision, as proposed and not yet approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Extracted {
    /// The heading it came from, verbatim. Without this it can never be joined to code.
    pub section: String,
    /// Its place in the list the owner reads, 1-based. Counts what survived the parse, so the
    /// numbering never has gaps for lines that were malformed.
    pub ordinal: i64,
    pub text: String,
    pub kind: Kind,
}

#[derive(Deserialize)]
struct RawAnswer {
    /// Untyped elements on purpose: a `Vec<RawDecision>` fails the whole array when one element is
    /// not an object (`[{...good...}, 42]`), and an empty list means "this document decided
    /// nothing". A malformed line must cost its own row and no others.
    decisions: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawDecision {
    /// `Option<String>`, because `#[serde(default)]` covers an absent key but not one present as
    /// `null`, and a model told to "leave it out" answers `"section": null` as readily. Typed as
    /// `String`, that single null failed the whole batch and the owner was told the document
    /// decided nothing.
    #[serde(default)]
    section: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

/// The decisions in a model's answer, or none.
///
/// Never fails, on purpose: unparseable JSON, prose around it, a kind nobody can read and a line
/// with no section all mean the same to the owner (this spec produced nothing), so a `Result`
/// would be a longer way of writing an empty list.
///
/// A line missing its section or text, or with a kind other than `b` or `c`, is dropped rather
/// than repaired; the dropped third kind arrives as `"a"` and goes by the same rule.
pub fn parse_extraction(answer: &str) -> Vec<Extracted> {
    let Some(raw) =
        json_object(answer).and_then(|slice| serde_json::from_str::<RawAnswer>(slice).ok())
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for value in raw.decisions {
        // Converted one element at a time, so a line that is not an object costs its own row and
        // not the batch.
        let Ok(row) = serde_json::from_value::<RawDecision>(value) else {
            continue;
        };
        let section = row.section.unwrap_or_default();
        let text = row.text.unwrap_or_default();
        let kind_wire = row.kind.unwrap_or_default();
        let section = section.trim();
        let text = text.trim();
        if section.is_empty() || text.is_empty() {
            continue;
        }
        let Some(kind) = Kind::from_wire(kind_wire.trim()) else {
            continue;
        };
        out.push(Extracted {
            section: section.to_owned(),
            ordinal: out.len() as i64 + 1,
            text: text.to_owned(),
            kind,
        });
    }
    out
}

/// The outermost `{...}` in a string, or nothing.
///
/// Models wrap JSON in prose and in fences, most of them at least sometimes. Refusing those answers
/// would send the owner back to press the button again for a reason that was never theirs.
pub fn json_object(answer: &str) -> Option<&str> {
    let start = answer.find('{')?;
    let end = answer.rfind('}')?;
    (end > start).then(|| &answer[start..=end])
}

/// The shape a local model is sampled into.
///
/// A grammar the sampler enforces, which the CLI path has no equivalent of: there the shape is
/// asked for in the prompt and checked afterwards by [`parse_extraction`]. Both arms end at that
/// same parse, so a constrained answer is likelier to be well-formed but not trusted more.
fn extraction_format() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "decisions": {
                "type": "array",
                "maxItems": 20,
                "items": {
                    "type": "object",
                    "properties": {
                        "section": {"type": "string", "minLength": 1},
                        "text": {"type": "string", "minLength": 1},
                        "kind": {"type": "string", "enum": ["a", "b", "c"]}
                    },
                    "required": ["section", "text", "kind"]
                }
            }
        },
        "required": ["decisions"]
    })
}

/// How many `assistant` events one question may emit before the daemon stops reading.
const MAX_ANSWER_TURNS: i64 = 4;

/// Who is being asked, which is the whole of the owner's choice.
///
/// Two arms, because `OllamaRunner` is the triage runner wearing the `CommandRunner` trait: it
/// imposes a `{id, class, summary}` grammar on every prompt, so an extraction sent through it
/// would come back a triage array and parse to nothing. The local brain is therefore asked at the
/// loopback endpoint directly, through [`crate::execution::runner::ollama_chat`].
// Copy because it is four references, and `map_triage::ask` is called once per decision in a
// loop, so the owner's choice should not have to be rebuilt for every question.
#[derive(Clone, Copy)]
pub enum Extractor<'a> {
    /// The agent CLI, through the trait every runner implements.
    Cli(&'a dyn crate::execution::runner::CommandRunner),
    /// The model on this machine, asked where it lives.
    Loopback {
        client: &'a reqwest::Client,
        base_url: &'a str,
        model: &'a str,
    },
}

/// Ask one brain about one spec.
///
/// The brain is the parameter and the owner's choice, never a fallback or a heuristic. Both arms
/// end at the same [`parse_extraction`], so neither is trusted more for the shape it returned.
///
/// An empty list and an error are different answers and never collapse: empty means a model read
/// the document and found nothing, an error means nobody read anything.
pub async fn extract(
    asked: Extractor<'_>,
    spec_slug: &str,
    source: &str,
) -> std::io::Result<Vec<Extracted>> {
    let answer = match asked {
        Extractor::Cli(runner) => {
            // No standing instruction: this is shipped behaviour, and the one place a grammar
            // would help it — `extraction_format` — the local arm already has.
            ask_once(
                runner,
                extraction_prompt(spec_slug, source),
                "extraction",
                None,
            )
            .await?
        }
        Extractor::Loopback {
            client,
            base_url,
            model,
        } => {
            // Straight to the same parse the other arm ends at, with no `extract_reply` on the way:
            // there is no stream to unwrap here, because `ollama_chat` returns `message.content`,
            // which is the model's words and nothing else.
            let source = crate::models::local_ctx::fit_text(source, 2048);
            crate::execution::runner::ollama_chat(
                client,
                base_url,
                model,
                &extraction_prompt(spec_slug, &source),
                serde_json::json!({"num_ctx": crate::models::local_ctx::local_num_ctx(), "temperature": 0}),
                Some(extraction_format()),
                false,
            )
            .await?
        }
    };
    Ok(parse_extraction(&answer))
}

/// Ask the agent CLI one question, with no tools, and hand back what it said.
///
/// A run that failed is an `Err`, never an answer: the CLI runner reports most failures (policy
/// contradiction, deadline, turn ceiling, dead stream) as `Ok` with a non-zero code, and reading
/// one as an empty answer would say "this spec decided nothing" when nobody finished reading.
/// `what` names the run in the failure, and `stderr` travels with it.
///
/// `standing` is the only lever for an answer shape on this path, since the CLI has no schema
/// flag: an instruction the CLI repeats every turn. `None` leaves the run unchanged.
pub async fn ask_once(
    runner: &dyn crate::execution::runner::CommandRunner,
    prompt: String,
    what: &str,
    standing: Option<&str>,
) -> std::io::Result<String> {
    ask_once_with_model(runner, prompt, what, standing, None).await
}

/// [`ask_once`] with the model named by the caller (`--model <alias or id>`); `None` keeps the
/// runner's own, which is what `ask_once` has always done.
pub async fn ask_once_with_model(
    runner: &dyn crate::execution::runner::CommandRunner,
    prompt: String,
    what: &str,
    standing: Option<&str>,
    model: Option<&str>,
) -> std::io::Result<String> {
    // Every field is spelled out because `RunRequest` deliberately has no `Default`: a flag added
    // later must not silently inherit a value nobody chose.
    let request = crate::execution::runner::RunRequest {
        prompt,
        // Nothing to reach, so nothing to carry: a key handed to a run with no door for it is a
        // key leaked for no reason.
        env: Vec::new(),
        cwd: crate::sandbox::empty_dir::unique_empty_run_dir("map-intent"),
        permission: crate::execution::runner::Permission::Default,
        resume_session_id: None,
        mcp_config: None,
        mcp_job: None,
        mcp_team_run: None,
        // No tools at all: the policy leaves no tool a run could call.
        tool_policy: crate::execution::runner::ToolPolicy::None,
        progress_timeout: None,
        // Asks once, but the ceiling counts events, not questions, so "once" is not `1`. See
        // [`MAX_ANSWER_TURNS`].
        max_turns: Some(MAX_ANSWER_TURNS),
        session_id: None,
        fork_session: false,
        // Nobody is watching this stream; the answer is read once, whole, at the end.
        include_partial_messages: false,
        images: Vec::new(),
        // Not because anything steers this (`messages` is `None`) but because it keeps the prompt
        // off the command line: `cli_args` otherwise pushes it as an argument, and Windows caps a
        // command line at 32 767 characters while [`MAX_SPEC_BYTES`] lets a document reach 60 000,
        // failing with os error 206.
        steerable: true,
        // Nothing to govern: the policy above leaves no tool for a classifier to judge a call to.
        classifier_governs_tools: false,
        messages: None,
        request_tx: None,
        // The strict default: reading a document is not a reason to open a connector to it.
        mcp_servers: Vec::new(),
        // `None` keeps whatever the runner was built with: the owner chose a brain by choosing the
        // runner, not by a model string only one of the two would honour.
        model: model.map(str::to_owned),
        effort: None,
        fallback_model: Vec::new(),
        add_dirs: Vec::new(),
        max_budget_usd: None,
        agents: Vec::new(),
        // Appended, never substituted. The caller's, since the shape an answer must take is a fact
        // about the question and not about the run.
        append_system_prompt: standing.map(str::to_owned),
        // Empty: `ToolPolicy::None` already denies every built-in, and naming some here would
        // read as though the rest were allowed.
        denied_tools: Vec::new(),
        schema_diet: Vec::new(),
        session_name: None,
        context_window: None,
        // Only ever read beside an `mcp_config`, and there is none.
        allowed_mcp_tools: None,
        background_tasks: false,
    };

    // Throwaways: this reads neither. The receiver is bound rather than dropped so a closed
    // channel never depends on how the runners handle a failed session-id send.
    let (session_tx, _session_rx) = tokio::sync::mpsc::unbounded_channel();
    let transcript = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

    let outcome = runner.run_prompt(request, session_tx, transcript).await?;

    // A non-zero code is the CLI's ordinary way of reporting a failure; it must not be read as an
    // answer.
    if outcome.exit_code != 0 {
        return Err(std::io::Error::other(format!(
            "the {what} run failed with exit code {}: {}",
            outcome.exit_code,
            outcome.stderr.trim()
        )));
    }

    // The CLI and a plain-text runner do not answer in the same shape, and this is the seam where
    // that shows. `ClaudeCliRunner` puts the whole `--output-format stream-json` transcript into
    // `stdout`, one event per line, with the answer inside the final `result`. Handed that stream,
    // a parse of the first `{` to the last `}` of the whole thing deserialises nothing, so every
    // cloud answer would read as "decided nothing". `extract_reply` unwraps the final `result`
    // and returns `None` for plain text, which then passes through untouched.
    Ok(crate::execution::runner::extract_reply(&outcome.stdout).unwrap_or(outcome.stdout))
}

use std::path::Path;

/// Where a project might keep its design documents, in the order they are looked for.
///
/// Probed rather than configured or detected: a setting would be one more thing to fill in before
/// the map says anything, and a content detector would call a long README a spec. A project
/// matching none of these gets the "no specs found" answer instead of a wrong one.
///
/// No AI workflow's own folder is listed: NucleOS reads no workflow's working material.
const SPEC_FOLDERS: &[&str] = &["docs/specs", "docs/superpowers/specs"];

/// Every spec of a project, by path from the root, sorted.
///
/// Sorted rather than in filesystem order, which can change between two reads for no visible
/// reason.
pub fn specs_in(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for folder in SPEC_FOLDERS {
        let Ok(entries) = std::fs::read_dir(root.join(folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".md") || name.starts_with('.') {
                continue;
            }
            found.push(format!("{folder}/{name}"));
        }
    }
    found.sort();
    found
}

/// What a spec is called: its filename without the extension.
///
/// Named by the file and not the path, so two projects keeping specs in different folders give
/// the same name to the same document; the slug is what the owner reads and a decision row carries.
pub fn spec_slug(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".md").unwrap_or(file).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_map_intent_question_starts_in_an_empty_folder_of_its_own() {
        let dir = crate::sandbox::empty_dir::unique_empty_run_dir("map-intent")
            .expect("the folder should be made");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert_ne!(Some(dir.clone()), std::env::current_dir().ok());
        crate::sandbox::empty_dir::remove_run_dir(&dir);
    }

    /// A toy tree, so no test depends on the shape of the real repository.
    fn scratch(name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("nucleos-intent-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch");
        root
    }

    fn write(root: &std::path::Path, rel: &str, body: &str) {
        let full = root.join(rel);
        fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
        fs::write(full, body).expect("write");
    }

    #[test]
    fn a_kind_survives_the_round_trip_through_the_wire() {
        assert_eq!(Kind::from_wire("b"), Some(Kind::Countable));
        assert_eq!(Kind::from_wire("c"), Some(Kind::Character));
        assert_eq!(Kind::Countable.as_str(), "b");
        assert_eq!(Kind::Character.as_str(), "c");
    }

    #[test]
    fn the_kind_that_is_not_about_the_product_has_no_wire_form_at_all() {
        // The decision kind about scope, process or the document itself is dropped at extraction
        // and never stored, so there is deliberately no `Kind` for it: a variant would be a row
        // this table can hold, and it must not be able to.
        assert_eq!(Kind::from_wire("a"), None);
        assert_eq!(Kind::from_wire(""), None);
        assert_eq!(Kind::from_wire("countable"), None);
    }

    #[test]
    fn the_storage_form_and_the_json_form_are_different_and_both_are_pinned() {
        // Two forms on purpose — the column holds `b`/`c` under a CHECK, the window reads
        // `countable`/`character`. Pinned here because nothing else compares them, and a rename
        // on either side would otherwise be found by whichever consumer broke first.
        assert_eq!(
            serde_json::to_string(&Kind::Countable).unwrap(),
            "\"countable\""
        );
        assert_eq!(
            serde_json::to_string(&Kind::Character).unwrap(),
            "\"character\""
        );
        assert_eq!(
            serde_json::from_str::<Kind>("\"character\"").unwrap(),
            Kind::Character
        );
        // The storage form is NOT the JSON form, and this is the assertion that says so.
        assert!(serde_json::from_str::<Kind>("\"b\"").is_err());
    }

    #[test]
    fn the_prompt_carries_the_document_and_says_what_a_decision_is() {
        let prompt = extraction_prompt("2026-08-22-workspace-de-projeto-design", "## 1. Alfa\n");

        // The document itself, or the model is answering about nothing.
        assert!(prompt.contains("## 1. Alfa"));
        // The slug, so a model that answers about the wrong file is visibly answering about it.
        assert!(prompt.contains("2026-08-22-workspace-de-projeto-design"));
        // The three kinds, which are what make the list cheap to approve.
        assert!(prompt.contains("scope, process, or the document itself"));
        assert!(prompt.contains(r#""b""#));
        assert!(prompt.contains(r#""c""#));
    }

    #[test]
    fn the_prompt_refuses_the_two_failures_that_would_cost_the_most() {
        let prompt = extraction_prompt("slug", "body");

        // Inventing is the failure that makes the map worse than no map: an approved line that
        // nothing decided becomes a decision the owner then owes a stamp on forever.
        assert!(prompt.to_lowercase().contains("invent"));
        // A line with no section can never be anchored to code, so it would sit in the list
        // forever being neither true nor false.
        assert!(prompt.contains("leave it out"));
    }

    #[test]
    fn a_document_too_long_to_send_is_cut_at_a_line_and_says_so() {
        // Not a silent truncation: a model handed half a document with no notice answers
        // confidently about a document that does not exist.
        let long = "x".repeat(MAX_SPEC_BYTES + 500);
        let prompt = extraction_prompt("slug", &long);
        assert!(prompt.contains("truncated"));
        assert!(prompt.len() < long.len() + 4_000);
    }

    #[test]
    fn a_long_document_in_the_language_these_specs_are_written_in_does_not_panic() {
        // The test above uses ASCII, where every byte index is a character boundary. These specs
        // are Portuguese, and `&source[..60_000]` panics when byte 60_000 lands inside a `ã`.
        let long = "çã§x".repeat(MAX_SPEC_BYTES);
        let prompt = extraction_prompt("slug", &long);
        assert!(prompt.contains("truncated"));
        assert!(prompt.len() < long.len());
    }

    #[test]
    fn the_answer_becomes_one_row_per_decision_in_the_order_it_came() {
        let answer = r###"{"decisions":[
            {"section":"## 2. Onde vive","text":"Quarto modo no workspace.","kind":"c"},
            {"section":"## 7. O carimbo","text":"Tres veredictos.","kind":"b"}
        ]}"###;

        let found = parse_extraction(answer);

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].section, "## 2. Onde vive");
        assert_eq!(found[0].kind, Kind::Character);
        assert_eq!(
            found[0].ordinal, 1,
            "ordinals are 1-based and are the reading order"
        );
        assert_eq!(found[1].ordinal, 2);
    }

    #[test]
    fn a_model_that_wraps_its_json_in_prose_is_still_understood() {
        // Every model does this at least sometimes, and refusing the answer would send the owner
        // back to press the button again for a reason that is not theirs.
        let answer = "Sure! Here is the list:\n```json\n{\"decisions\":[{\"section\":\"§1\",\
                      \"text\":\"Alfa.\",\"kind\":\"b\"}]}\n```\nHope that helps.";
        assert_eq!(parse_extraction(answer).len(), 1);
    }

    #[test]
    fn a_line_missing_what_anchors_it_is_dropped_rather_than_kept_half_useful() {
        // A decision with no section can never be joined to code, and one with no text says
        // nothing. Both would sit in the approval list forever being neither true nor false.
        let answer = r#"{"decisions":[
            {"section":"","text":"Alfa.","kind":"b"},
            {"section":"§1","text":"   ","kind":"b"},
            {"section":"§2","text":"Beta.","kind":"a"},
            {"section":"§3","text":"Gama.","kind":"c"}
        ]}"#;

        let found = parse_extraction(answer);

        assert_eq!(found.len(), 1, "only the last one is whole");
        assert_eq!(found[0].text, "Gama.");
        assert_eq!(
            found[0].ordinal, 1,
            "the ordinal counts what survived, not what was proposed"
        );
    }

    #[test]
    fn an_answer_that_is_not_json_at_all_is_no_decisions_and_never_a_panic() {
        assert!(parse_extraction("I could not read that document.").is_empty());
        assert!(parse_extraction("").is_empty());
    }

    #[test]
    fn the_specs_of_a_project_are_found_where_projects_actually_keep_them() {
        let root = scratch("specs");
        write(&root, ".ai/specs/2026-08-22-alfa-design.md", "# Alfa");
        write(&root, "docs/specs/2026-08-22-delta-design.md", "# Delta");
        write(&root, "docs/specs/beta.md", "# Beta");
        write(&root, "docs/superpowers/specs/gama.md", "# Gama");
        write(&root, "docs/specs/notes.txt", "not a spec");
        write(&root, "README.md", "not a spec either");

        let found = specs_in(&root);

        assert_eq!(
            found,
            vec![
                "docs/specs/2026-08-22-delta-design.md".to_string(),
                "docs/specs/beta.md".to_string(),
                "docs/superpowers/specs/gama.md".to_string(),
            ],
            "sorted, so two reads of an unchanged project agree, and `.ai/specs` is not read"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_with_nowhere_to_keep_specs_says_so_by_returning_none() {
        // A project with no specs shows its structure and says what is missing; an empty list is
        // the input to that, not an error.
        let root = scratch("nospecs");
        write(&root, "src/main.rs", "fn main() {}");

        assert!(specs_in(&root).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_spec_is_named_by_its_file_and_not_by_where_it_sits() {
        // The slug is what the owner sees and what a decision row carries. Two projects keeping
        // specs in different folders must produce the same name for the same document.
        assert_eq!(spec_slug("docs/specs/beta.md"), "beta");
        assert_eq!(
            spec_slug("docs/superpowers/specs/2026-08-22-alfa-design.md"),
            "2026-08-22-alfa-design"
        );
        assert_eq!(spec_slug("beta.md"), "beta");
    }

    #[test]
    fn a_null_field_costs_its_own_line_and_never_the_whole_batch() {
        // `#[serde(default)]` covers an absent key but not one present as `null`, and a model told
        // to "leave it out" answers `null` as readily. Typed as `String` this cost the whole
        // batch, and an empty list is this module's word for "the document decided nothing", so
        // the two must never be the same answer.
        let answer = r###"{"decisions":[
            {"section":"## 1. Alfa","text":"Alfa.","kind":"b"},
            {"section":null,"text":"Beta.","kind":"c"},
            {"section":"## 3. Gama","text":"Gama.","kind":null}
        ]}"###;

        let found = parse_extraction(answer);

        assert_eq!(
            found.len(),
            1,
            "the whole line survives; the two half-formed ones do not"
        );
        assert_eq!(found[0].text, "Alfa.");
    }

    #[test]
    fn a_line_that_is_not_even_an_object_costs_its_own_line_too() {
        let answer = r###"{"decisions":[42,{"section":"## 1. Alfa","text":"Alfa.","kind":"b"},"nonsense"]}"###;

        let found = parse_extraction(answer);

        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].ordinal, 1,
            "the ordinal counts what survived, not what was proposed"
        );
    }

    /// A runner that answers with exactly this stdout and records what it was handed.
    ///
    /// The canned outcome is spelled out rather than defaulted, because `FakeCommandRunner` with
    /// `canned: None` answers a `result` event (`"fake output"`), and a test of what this module
    /// makes of an answer must decide what the answer was.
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

    /// A runner whose launch fails — nobody read anything, as opposed to reading and finding none.
    ///
    /// `fail_times` is a countdown, so `1` fails the first call and would let a second through.
    /// One call is all this makes, and a larger number would be a retry budget it does not have.
    fn fake_failing() -> crate::execution::runner::FakeCommandRunner {
        crate::execution::runner::FakeCommandRunner {
            fail_times: std::sync::Mutex::new(1),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_decisions_of_a_spec_come_back_from_whichever_brain_was_asked() {
        let runner =
            fake_answering(r#"{"decisions":[{"section":"§1","text":"Alfa.","kind":"c"}]}"#);

        let found = extract(Extractor::Cli(&runner), "slug", "## §1\nbody")
            .await
            .expect("extract");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "Alfa.");
    }

    #[tokio::test]
    async fn a_model_that_says_nothing_useful_is_an_empty_list_and_not_an_error() {
        // The owner pressed a button: "this spec produced nothing, press again or pick another
        // brain" is a sentence; a 500 is not.
        let runner = fake_answering("I am unable to help with that.");
        assert!(
            extract(Extractor::Cli(&runner), "slug", "body")
                .await
                .expect("extract")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_runner_that_fails_is_reported_rather_than_read_as_an_empty_spec() {
        // These two must never collapse. An empty list means the model read it and found nothing;
        // a failure means nobody read anything, and telling the owner the first when the second
        // happened is exactly the false confidence this whole feature exists to cure.
        let runner = fake_failing();
        assert!(
            extract(Extractor::Cli(&runner), "slug", "body")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_document_reaches_the_model_and_the_model_gets_no_tools() {
        // Two properties in one assertion because both are about what the runner was HANDED, which
        // is the only place either can be observed. A reader that could edit the repository is not
        // reading it.
        let runner = fake_answering(r#"{"decisions":[]}"#);
        let _ = extract(Extractor::Cli(&runner), "the-slug", "## 1. Alfa\n")
            .await
            .expect("extract");

        let prompt = runner
            .last_prompt
            .lock()
            .unwrap()
            .clone()
            .expect("a prompt was sent");
        assert!(prompt.contains("## 1. Alfa"));
        assert!(prompt.contains("the-slug"));
        assert_eq!(
            *runner.last_tool_policy.lock().unwrap(),
            Some(crate::execution::runner::ToolPolicy::None)
        );
    }

    #[tokio::test]
    async fn the_cloud_brain_answers_in_events_and_its_answer_is_still_found() {
        // `ClaudeCliRunner` returns the whole `stream-json` transcript as `stdout`, one event per
        // line. `parse_extraction` reads first-`{`-to-last-`}` of whatever it is given, so on that
        // stream it would return an empty list: every cloud extraction would say "this spec
        // decided nothing" while the model had answered in full.
        let runner = fake_answering(
            r#"{"type":"system","subtype":"init","session_id":"s"}
{"type":"result","subtype":"success","result":"{\"decisions\":[{\"section\":\"§1\",\"text\":\"Alfa.\",\"kind\":\"b\"}]}"}"#,
        );

        let found = extract(Extractor::Cli(&runner), "slug", "body")
            .await
            .expect("extract");

        assert_eq!(
            found.len(),
            1,
            "the answer lives inside the final `result` event"
        );
        assert_eq!(found[0].text, "Alfa.");
    }

    #[tokio::test]
    async fn a_cli_run_that_ended_badly_is_an_error_and_not_a_document_that_decided_nothing() {
        // The CLI runner reports most failures (a contradicted tool policy, a progress deadline,
        // a turn ceiling, a stream that died mid-transcript) as `Ok` with a non-zero code. Each
        // would parse to an empty list: the same collapse as above, through the other door.
        let runner = fake_answering("");
        *runner.canned.lock().unwrap() = Some(crate::execution::runner::RunOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "nucleos: stream failed after launch".to_string(),
            session_id: None,
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            num_turns: None,
            compacted: false,
            model_requested: false,
        });

        let failed = extract(Extractor::Cli(&runner), "slug", "body").await;

        let error = failed
            .expect_err("a non-zero exit is a failure")
            .to_string();
        // The stderr travels with it, because "the run failed" and "the stream died after launch"
        // are different things to find in a log.
        assert!(error.contains("stream failed after launch"), "got: {error}");
    }

    #[test]
    fn the_turn_ceiling_lets_the_answer_arrive() {
        // Asserted against the runner's own pure functions: no fake can observe this, since
        // `FakeCommandRunner` records `max_turns` but enforces no ceiling, so a value that
        // strangles every real run would ship green.
        let assistant =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"x"}]}}"#;
        let mut turns = crate::execution::runner::TurnCounter::default();
        turns.line(assistant);
        let after_one_answer = turns.count();
        assert_eq!(after_one_answer, 1);

        assert!(
            crate::execution::runner::over_turn_ceiling(after_one_answer, Some(1)),
            "Some(1) stops the stream on the first answer, before the result event"
        );
        assert!(
            !crate::execution::runner::over_turn_ceiling(after_one_answer, Some(MAX_ANSWER_TURNS)),
            "the ceiling this asks for lets one answer finish"
        );
        // A `turn.completed` beside the `assistant` is already two events for one answer, which is
        // why the margin is not two either.
        turns.line(r#"{"type":"turn.completed"}"#);
        let after_completion = turns.count();
        assert_eq!(after_completion, 2);
        assert!(!crate::execution::runner::over_turn_ceiling(
            after_completion,
            Some(MAX_ANSWER_TURNS)
        ));
    }

    /// A loopback Ollama, answering with this and keeping every body it was posted.
    ///
    /// Copied from `runner.rs`'s `ollama_runner_capturing`, which is `#[cfg(test)]` there and so
    /// unreachable from here. Its `/api/show` route is left out on purpose: `ollama_chat` posts
    /// straight to `/api/chat`, and a route nothing calls would read as a step this path takes.
    async fn loopback_answering(
        answer: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let recorder = std::sync::Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = std::sync::Arc::clone(&recorder);
                async move {
                    recorder.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "response": answer,
                        "message": {"role": "assistant", "content": answer},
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
        (format!("http://{address}"), seen)
    }

    #[tokio::test]
    async fn the_local_brain_is_asked_where_it_lives_and_not_through_the_triage_runner() {
        let (base_url, seen) =
            loopback_answering(r#"{"decisions":[{"section":"§1","text":"Alfa.","kind":"b"}]}"#)
                .await;
        let client = reqwest::Client::new();

        let found = extract(
            Extractor::Loopback {
                client: &client,
                base_url: &base_url,
                model: "qwen2",
            },
            "slug",
            "## §1\nbody",
        )
        .await
        .expect("extract");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "Alfa.");

        let body = seen
            .lock()
            .unwrap()
            .iter()
            .find(|body| body.get("format").is_some())
            .cloned()
            .expect("a chat request carrying a grammar was posted");
        // THE assertion of this test. `OllamaRunner` would have sampled this into
        // `{id, class, summary}` — the triage grammar it imposes on every prompt — and the answer
        // would have parsed to nothing. That this body carries `decisions` is the proof the
        // extraction did not go through it.
        assert!(
            body["format"]["properties"]["decisions"].is_object(),
            "the grammar is the extraction's, not triage's: {body}"
        );
        assert!(
            body["format"]["properties"]["decisions"]["items"]["properties"]["kind"]["enum"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "a")),
            "type A is offered so the model has somewhere to put one, and dropped at the parse"
        );
    }

    /// Posts `source` through the Loopback arm and returns the one body the fake Ollama saw.
    async fn extraction_body_for(source: &str) -> serde_json::Value {
        let (base_url, seen) = loopback_answering(r#"{"decisions":[]}"#).await;
        let client = reqwest::Client::new();
        extract(
            Extractor::Loopback {
                client: &client,
                base_url: &base_url,
                model: "qwen2",
            },
            "slug",
            source,
        )
        .await
        .expect("extract");
        seen.lock()
            .unwrap()
            .first()
            .cloned()
            .expect("a chat request was posted")
    }

    #[tokio::test]
    async fn the_loopback_extraction_carries_the_shared_num_ctx() {
        let body = extraction_body_for("## §1\nbody").await;
        assert_eq!(
            body["options"]["num_ctx"].as_u64(),
            Some(crate::models::local_ctx::local_num_ctx() as u64)
        );
        assert_eq!(body["options"]["num_ctx"].as_u64(), Some(8192));
    }

    #[tokio::test]
    async fn the_loopback_extraction_truncates_a_source_larger_than_the_local_window() {
        let source = format!("## §1\n{}", "word ".repeat(12_000));
        let body = extraction_body_for(&source).await;
        let prompt = body["messages"][0]["content"]
            .as_str()
            .expect("prompt text");
        assert!(prompt.contains("[truncated to fit"));
        assert!(prompt.len() < source.len());
    }

    #[tokio::test]
    async fn the_loopback_extraction_sends_a_small_source_unchanged() {
        let body = extraction_body_for("## §1\nbody").await;
        let prompt = body["messages"][0]["content"]
            .as_str()
            .expect("prompt text");
        assert!(prompt.contains("## §1\nbody"));
        assert!(!prompt.contains("[truncated to fit"));
    }
}
