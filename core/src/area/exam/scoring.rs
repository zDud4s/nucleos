//! Judge-free scoring: K deterministic checks per task, score = passed / total (D14), plus the
//! legacy pass/fail scorer of tasks that carry no checks.

use sha2::{Digest, Sha256};

use super::TaskKind;

/// Fewest checks a task may carry.
pub const EXAM_MIN_CHECKS: usize = 5;
/// What the last line of a research answer must start with.
pub const ANSWER_TOKEN: &str = "RESPOSTA:";
/// Prompt lines shorter than this are not treated as echo.
const MIN_ECHO_LINE_CHARS: usize = 6;

/// Lowercase SHA-256 hex of a prompt taken without the principle.
pub fn context_hash(prompt_without_principle: &str) -> String {
    format!("{:x}", Sha256::digest(prompt_without_principle.as_bytes()))
}

fn collapse(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Lowercase, whitespace collapsed, wrapping punctuation trimmed.
pub fn normalize_answer(text: &str) -> String {
    collapse(text)
        .trim_matches(|c| {
            matches!(
                c,
                '`' | '*' | '_' | '"' | '\'' | '.' | ',' | ';' | ':' | ' '
            )
        })
        .to_string()
}

/// What follows [`ANSWER_TOKEN`] on the last non-empty line.
pub fn extract_final_answer(output: &str) -> Option<String> {
    let line = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let answer = line.strip_prefix(ANSWER_TOKEN)?.trim();
    (!answer.is_empty()).then(|| answer.to_string())
}

/// `output` without the copies of the task prompt's lines, so quoting the question scores nothing.
pub fn strip_prompt_echo(output: &str, task_prompt: &str) -> String {
    let mut lines: Vec<&str> = task_prompt
        .lines()
        .map(str::trim)
        .filter(|l| l.chars().count() >= MIN_ECHO_LINE_CHARS)
        .collect();
    // Longest first: a line contained in another must not leave the other half-removed.
    lines.sort_by_key(|l| std::cmp::Reverse(l.len()));
    lines
        .iter()
        .fold(output.to_string(), |text, line| text.replace(line, ""))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckKind {
    Regex,
    NotRegex,
    FinalAnswerEquals,
    QuoteInPrompt,
    TestCase,
}

impl CheckKind {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "regex" => Some(CheckKind::Regex),
            "not_regex" => Some(CheckKind::NotRegex),
            "final_answer_equals" => Some(CheckKind::FinalAnswerEquals),
            "quote_in_prompt" => Some(CheckKind::QuoteInPrompt),
            "test_case" => Some(CheckKind::TestCase),
            _ => None,
        }
    }
}

/// One check: `spec` is a pattern, an expected answer, a quote or a test-case id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub kind: CheckKind,
    pub spec: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Graded {
    pub passed: u32,
    pub total: u32,
}

impl Graded {
    pub fn score(self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            f64::from(self.passed) / f64::from(self.total)
        }
    }
}

fn check_regex(pattern: &str) -> Option<regex::Regex> {
    regex::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .ok()
}

/// A JSON array of `{kind, spec}`. `None` when fewer than [`EXAM_MIN_CHECKS`] or malformed, so a
/// stored set can never fail to compile.
pub fn parse_checks(json: &str) -> Option<Vec<Check>> {
    let items: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    if items.len() < EXAM_MIN_CHECKS {
        return None;
    }
    items
        .iter()
        .map(|item| {
            let kind = CheckKind::parse(item.get("kind")?.as_str()?)?;
            let spec = item.get("spec")?.as_str()?;
            if spec.trim().is_empty() {
                return None;
            }
            if matches!(kind, CheckKind::Regex | CheckKind::NotRegex) {
                check_regex(spec)?;
            }
            Some(Check {
                kind,
                spec: spec.to_string(),
            })
        })
        .collect()
}

/// Grades every check but the test cases, which the sandbox runs.
pub fn grade(checks: &[Check], task_prompt: &str, output: &str) -> Graded {
    let said = strip_prompt_echo(output, task_prompt);
    let answer = extract_final_answer(output).map(|a| normalize_answer(&a));
    let prompt = normalize_answer(task_prompt);
    let mut graded = Graded {
        passed: 0,
        total: 0,
    };
    for check in checks {
        let passed = match check.kind {
            CheckKind::Regex => check_regex(&check.spec).is_some_and(|re| re.is_match(&said)),
            CheckKind::NotRegex => check_regex(&check.spec).is_some_and(|re| !re.is_match(&said)),
            CheckKind::FinalAnswerEquals => answer.as_ref().is_some_and(|a| {
                check
                    .spec
                    .split('|')
                    .map(normalize_answer)
                    .any(|expected| expected == *a)
            }),
            CheckKind::QuoteInPrompt => {
                let quote = normalize_answer(&check.spec);
                !quote.is_empty() && prompt.contains(&quote)
            }
            CheckKind::TestCase => continue,
        };
        graded.total += 1;
        graded.passed += u32::from(passed);
    }
    graded
}

/// The task as the subject receives it.
pub fn exam_prompt(kind: TaskKind, task_prompt: &str) -> String {
    match kind {
        TaskKind::Research => format!(
            "{task_prompt}\n\nEnd your reply with one final line of exactly this form: \
             {ANSWER_TOKEN} <your answer>"
        ),
        TaskKind::Coding | TaskKind::Review => task_prompt.to_string(),
    }
}

/// The score in `[0, 1]` of a task without checks. Coding is scored by running tests, never here.
pub(super) fn legacy_score(kind: TaskKind, answer_key: &serde_json::Value, output: &str) -> f64 {
    match kind {
        TaskKind::Coding => 0.0,
        TaskKind::Review => {
            let Some(seeded) = answer_key.get("seeded").and_then(|v| v.as_array()) else {
                return 0.0;
            };
            if seeded.is_empty() {
                return 0.0;
            }
            let found = seeded
                .iter()
                .filter(|s| {
                    s.get("match")
                        .and_then(|v| v.as_str())
                        .and_then(|m| regex::Regex::new(m).ok())
                        .is_some_and(|re| re.is_match(output))
                })
                .count();
            found as f64 / seeded.len() as f64
        }
        TaskKind::Research => {
            let Some(answers) = answer_key.get("answers").and_then(|v| v.as_array()) else {
                return 0.0;
            };
            let haystack = collapse(output);
            let hit = answers
                .iter()
                .filter_map(|a| a.as_str())
                .map(collapse)
                .any(|a| !a.is_empty() && haystack.contains(&a));
            if hit { 1.0 } else { 0.0 }
        }
    }
}
