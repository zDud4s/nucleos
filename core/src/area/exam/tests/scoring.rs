//! The graded scorer: K deterministic checks per task, score = passed / total.

use super::*;

const PROMPT: &str = "Review this function.\nresult = eval(user_input)\nx = 1";

fn check(kind: CheckKind, spec: &str) -> Check {
    Check {
        kind,
        spec: spec.to_string(),
    }
}

fn checks_json(kind: &str, n: usize) -> String {
    let items: Vec<_> = (0..n).map(|_| json!({"kind": kind, "spec": "x"})).collect();
    serde_json::Value::Array(items).to_string()
}

#[test]
fn graded_score_is_passed_over_total() {
    let graded = |passed, total| Graded { passed, total }.score();
    assert_eq!(graded(3, 5), 3.0 / 5.0);
    assert_eq!(graded(0, 5), 0.0);
    assert_eq!(graded(5, 5), 1.0);
    assert_eq!(graded(0, 0), 0.0);
}

#[test]
fn parse_checks_needs_at_least_five_well_formed_checks() {
    assert_eq!(parse_checks(&checks_json("regex", 5)).unwrap().len(), 5);
    assert_eq!(parse_checks(&checks_json("regex", 4)), None);
    for kind in [
        "regex",
        "not_regex",
        "final_answer_equals",
        "quote_in_prompt",
        "test_case",
    ] {
        assert!(parse_checks(&checks_json(kind, 5)).is_some(), "{kind}");
    }
    assert_eq!(parse_checks(&checks_json("judge", 5)), None);
    assert_eq!(parse_checks("not json"), None);
    for (kind, spec) in [("regex", ""), ("regex", "("), ("not_regex", "(")] {
        let mut items: Vec<_> = (0..4).map(|_| json!({"kind":"regex","spec":"x"})).collect();
        items.push(json!({"kind": kind, "spec": spec}));
        let text = serde_json::Value::Array(items).to_string();
        assert_eq!(parse_checks(&text), None, "{kind} {spec:?}");
    }
}

#[test]
fn final_answer_is_the_last_line_with_the_token() {
    let last = |text| extract_final_answer(text);
    assert_eq!(last("blah\nRESPOSTA: Paris\n\n").as_deref(), Some("Paris"));
    assert_eq!(last("RESPOSTA: Paris\nthanks"), None);
    assert_eq!(last("no token"), None);
    assert_eq!(last("RESPOSTA:"), None);
    assert_eq!(last("RESPOSTA: **Paris**").as_deref(), Some("**Paris**"));
}

#[test]
fn normalize_answer_ignores_case_space_and_wrapping_punctuation() {
    assert_eq!(normalize_answer("`Paris`."), "paris");
    assert_eq!(normalize_answer("**Paris**"), "paris");
    assert_eq!(normalize_answer("  \"A   B\" "), "a b");
}

#[test]
fn a_regex_check_passes_when_the_pattern_matches_and_a_not_regex_when_it_does_not() {
    let checks = [
        check(CheckKind::Regex, "alpha"),
        check(CheckKind::Regex, "beta"),
        check(CheckKind::Regex, "gamma"),
        check(CheckKind::NotRegex, "delta"),
        check(CheckKind::NotRegex, "epsilon"),
    ];
    assert_eq!(
        grade(&checks, "p", "ALPHA beta epsilon gamma"),
        Graded {
            passed: 4,
            total: 5
        }
    );
}

#[test]
fn final_answer_check_is_exact_after_normalisation() {
    let one = |spec: &str, out: &str| {
        grade(&[check(CheckKind::FinalAnswerEquals, spec)], "p", out).passed
    };
    assert_eq!(one("The Author", "thinking\nRESPOSTA: the author"), 1);
    assert_eq!(
        one("The Author", "x\nRESPOSTA: The Author, Someone Else"),
        0
    );
    assert_eq!(one("The Author", "the author"), 0);
    assert_eq!(one("Paris|paris france", "RESPOSTA: Paris France"), 1);
    assert_eq!(one("Paris|paris france", "RESPOSTA: Paris, France"), 0);
}

#[test]
fn quote_check_matches_the_task_prompt_after_normalisation() {
    let one = |quote: &str| {
        let checks = [check(CheckKind::QuoteInPrompt, quote)];
        grade(&checks, "THE   author wrote IT", "").passed
    };
    assert_eq!(one("the author wrote it"), 1);
    assert_eq!(one("somebody else wrote it"), 0);
}

#[test]
fn review_echoed_prompt_code_does_not_match() {
    let checks = [
        check(CheckKind::Regex, r"eval\("),
        check(CheckKind::Regex, "arbitrary code"),
    ];
    let echo = "result = eval(user_input)";
    assert_eq!(grade(&checks, PROMPT, echo).passed, 0);
    let explained = format!("{echo}\nThis allows arbitrary code execution.");
    assert_eq!(grade(&checks, PROMPT, &explained).passed, 1);
}

#[test]
fn strip_prompt_echo_removes_long_prompt_lines_only() {
    let out = strip_prompt_echo("result = eval(user_input) and x = 1", PROMPT);
    assert!(!out.contains("eval"));
    assert!(out.contains("x = 1"));
}

#[test]
fn grading_is_always_a_fraction_with_the_check_count_as_denominator() {
    let checks: Vec<Check> = (1..=5)
        .map(|i| check(CheckKind::Regex, &format!("ok-{i}")))
        .collect();
    for out in ["", "ok-1 ok-2", "ok-1 ok-2 ok-3 ok-4 ok-5", "!!! garbage"] {
        let g = grade(&checks, "p", out);
        assert_eq!(g.total, 5);
        assert!(g.passed <= 5);
        assert!((0.0..=1.0).contains(&g.score()));
    }
}

#[tokio::test]
async fn coding_checks_come_from_the_sandbox_totals() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    let checks = checks_json("test_case", 5);
    let out = "```python\nprint(1)\n```";
    let run = async |exec: FakeExec| {
        score_task(TaskKind::Coding, &key, out, "p", Some(&checks), &exec).await
    };
    assert_eq!(
        run(FakeExec::replying("{\"passed\":3,\"total\":5}")).await,
        Scored::Graded(Graded {
            passed: 3,
            total: 5
        })
    );
    assert!(matches!(
        run(FakeExec::replying("{\"passed\":3,\"total\":4}")).await,
        Scored::Infra(_)
    ));
    assert!(matches!(
        run(FakeExec::unavailable()).await,
        Scored::Infra(_)
    ));
}

#[test]
fn context_hash_is_stable_hex_and_input_sensitive() {
    let a = context_hash("a");
    assert_eq!(a, context_hash("a"));
    assert_ne!(a, context_hash("b"));
    assert_eq!(a.len(), 64);
    assert!(a.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
}

#[test]
fn answer_convention_is_appended_to_research_tasks_only() {
    let research = exam_prompt(TaskKind::Research, "Q");
    assert!(research.starts_with("Q"));
    assert!(research.contains(ANSWER_TOKEN));
    assert_eq!(research, exam_prompt(TaskKind::Research, "Q"));
    assert_eq!(exam_prompt(TaskKind::Review, "Q"), "Q");
    assert_eq!(exam_prompt(TaskKind::Coding, "Q"), "Q");
}
