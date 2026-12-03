//! §spec modulo-de-github
//!
//! The GitHub pillar: total capability, autonomy by list.
//!
//! Three independent pieces: `ReadOp`/`ActOp` are what was asked for, as data; `Policy` answers
//! whether it runs without asking; `execute` answers how.
//!
//! **The `ReadOp`/`ActOp` partition is a security boundary.** `permitted_after_untrusted`
//! (`mcp_tools.rs`) reads the effect table by NAME and never calls `effect_of_call`; a single tool
//! would have to be `ReadsOwn`, letting a turn that read a stranger's words write to GitHub. An
//! operation that acts goes in `ActOp` or nowhere (`read_ops_and_act_ops_partition_op` enforces it).
//!
//! Requests are typed, never command strings: parsing shell is the surface `classifier.rs` keeps
//! closed, so the daemon builds every argv itself. `ActOp::ApiRead` carries `Vec<String>`, not a
//! line, because the escape-hatch variant is where a command string would undo this.

use crate::mcp_tools::ToolEffect;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use self::gh_map::word_is_flag;
use self::ops::{argv_safe, numeric, single_line};

/// Validating `Deserialize` for every node type: the check must hold on every route in (MCP flat
/// parameters, a raw `POST /github/requests` body, a proposal payload read back). A checked
/// constructor covers only the first, letting `{"op":"pr_view","repo":"--upload-pack=x"}` through.
macro_rules! validating_deserialize {
    ($($type:ty),+ $(,)?) => {
        $(
            impl<'de> Deserialize<'de> for $type {
                fn deserialize<D: serde::Deserializer<'de>>(
                    deserializer: D,
                ) -> Result<Self, D::Error> {
                    <$type>::new(&String::deserialize(deserializer)?)
                        .map_err(serde::de::Error::custom)
                }
            }
        )+
    };
}

mod ci_ops;
mod exec;
mod gh_map;
mod ops;
mod policy;
mod types;

pub use self::ci_ops::{CiError, CiGh, CommitSha, FailedJob, RealCiGh, RunState, RunSummary};
pub use self::exec::*;
pub use self::gh_map::*;
pub use self::ops::*;
pub use self::policy::*;
pub use self::types::*;

validating_deserialize!(
    Repo,
    Branch,
    WorkflowName,
    Title,
    Body,
    RunId,
    PrNumber,
    IssueNumber,
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GithubConfig, load_github_config};

    /// Goes through the real loader, so "absent" is genuinely an absent file.
    fn policy_from(text: Option<&str>) -> Policy {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("github.yaml");
        if let Some(text) = text {
            std::fs::write(&path, text).expect("the sample config should be writable");
        }
        Policy::from_config(&load_github_config(&path))
    }

    fn repo() -> Repo {
        Repo::new("owner/name").expect("owner/name is a repository")
    }

    /// A pillar the owner switched off: `execute` refuses before spawning or touching the Credential Manager.
    fn switched_off() -> GithubRuntime {
        GithubRuntime {
            enabled: false,
            ..GithubRuntime::default()
        }
    }

    /// A runtime pointed at a stub program instead of `gh`.
    ///
    /// **These spawn `echo`, `false` and `yes` as PROGRAMS**, so on Windows they need Git's
    /// `usr/bin` on PATH (else `program not found`). `gh` is not on every machine, and the
    /// credential and the 120-second deadline are `spawn_gh` arguments so a suite can stub them.
    fn pointed_at(program: &str) -> GithubRuntime {
        GithubRuntime {
            enabled: true,
            configured: true,
            binary: program.to_owned(),
            policy: Policy::empty(),
        }
    }

    fn a_comment(body: &str) -> Op {
        Op::Act(ActOp::PrComment {
            repo: repo(),
            number: PrNumber::new("42").expect("42 is a number"),
            body: Body::new(body).expect("the sample body is valid"),
        })
    }

    /// No shell on the path. `echo` prints the argv it was handed; the body carries `;`, `$(...)` and
    /// `&&`, and must come back as one argument with all three intact.
    #[tokio::test]
    async fn the_argv_is_built_and_never_interpreted() {
        let dangerous = "a; rm -rf / $(whoami) && echo pwned";
        let outcome = spawn_gh(
            &pointed_at("echo"),
            &a_comment(dangerous),
            "unused",
            Duration::from_secs(30),
        )
        .await
        .expect("echo runs");

        assert_eq!(outcome.exit_code, Some(0));
        // The whole argv, exactly, on ONE line: a shell would have put a second command's output on a
        // second line, so comparing the whole output against the whole argv is the exact check.
        assert_eq!(
            outcome.stdout.trim_end(),
            format!("pr comment --repo=owner/name --body={dangerous} -- 42"),
        );
    }

    /// **The credential never touches the command line** (argv is readable by any local process).
    ///
    /// The token is deliberately NOT token-shaped: `redact.rs` would catch a `ghp_...` and the test
    /// would pass even if it had been in the argv.
    #[tokio::test]
    async fn the_token_goes_by_environment_and_never_as_an_argument() {
        let token = "plainly-not-token-shaped-9876543210";
        let outcome = spawn_gh(
            &pointed_at("echo"),
            &a_comment("an ordinary comment"),
            token,
            Duration::from_secs(30),
        )
        .await
        .expect("echo runs");

        assert!(
            !outcome.stdout.contains(token),
            "the token reached the argv"
        );
        assert!(!outcome.output_tail.contains(token));
    }

    /// A credential that comes back out of the CLI's own diagnostics is redacted.
    #[tokio::test]
    async fn a_credential_in_the_output_comes_back_redacted() {
        let leaked = format!("ghp_{}", "a1B2c3D4e5".repeat(4)); // 40 chars after the prefix
        let outcome = spawn_gh(
            &pointed_at("echo"),
            &a_comment(&leaked),
            "unused",
            Duration::from_secs(30),
        )
        .await
        .expect("echo runs");

        assert!(!outcome.stdout.contains(&leaked), "{}", outcome.stdout);
        assert!(
            outcome.stdout.contains("[SECRET:github]"),
            "{}",
            outcome.stdout
        );
    }

    /// A non-zero exit is an ANSWER, not an error. Nothing retries: a retried `PrComment` that failed
    /// halfway posts twice, and halfway cannot be told from not-at-all.
    #[tokio::test]
    async fn a_non_zero_exit_comes_back_rather_than_failing() {
        let outcome = spawn_gh(
            &pointed_at("false"),
            &a_comment("a comment"),
            "unused",
            Duration::from_secs(30),
        )
        .await
        .expect("a failing command still produced a result");

        assert_eq!(outcome.exit_code, Some(1));
        assert_eq!(outcome.kind, "pr_comment");
    }

    /// The deadline, against a program that never ends. `yes` repeats forever, so this also drives
    /// the output cap. The deadline is `spawn_gh`'s argument so a suite need not wait two minutes.
    ///
    /// **`ApiRead` and not `PrList`**: `yes` runs getopt, so `yes pr list --repo=o/r` exits 1 with
    /// "unknown option". `ApiRead` puts every caller value after `--`, the one argv shape carrying
    /// no option, which a stub can receive.
    #[tokio::test]
    async fn a_command_that_never_ends_dies_on_the_deadline() {
        let refused = spawn_gh(
            &pointed_at("yes"),
            &Op::Act(ActOp::ApiRead {
                args: vec!["forever".to_owned()],
            }),
            "unused",
            Duration::from_millis(300),
        )
        .await;

        assert_eq!(refused, Err(Failure::TimedOut));
    }

    /// A machine without `gh` cannot do this; that is reported as missing CLI, not a fault.
    #[tokio::test]
    async fn a_binary_that_is_not_there_is_missing_and_not_an_error() {
        let refused = spawn_gh(
            &pointed_at("nucleos-gh-that-is-not-installed"),
            &Op::Read(ReadOp::PrList { repo: repo() }),
            "unused",
            Duration::from_secs(30),
        )
        .await;

        assert_eq!(refused, Err(Failure::MissingCli));
    }

    /// The cap keeps the END of a long stream (where a failing log's error is).
    ///
    /// Uses `drain` not `spawn_gh`: identical lines from `yes` cannot tell a kept head from a kept
    /// tail; numbered lines can.
    #[tokio::test]
    async fn a_stream_past_the_cap_keeps_its_end_and_not_its_beginning() {
        let mut source: Vec<u8> = Vec::new();
        let mut n = 0_u64;
        while source.len() < MAX_OUTPUT_BYTES * 3 {
            source.extend_from_slice(format!("line {n}\n").as_bytes());
            n += 1;
        }
        let ultima = format!("line {}\n", n - 1);

        let buffer = Arc::new(Mutex::new(Vec::new()));
        drain(&source[..], buffer.clone()).await;
        let guardado = buffer.lock().expect("the buffer is not poisoned");

        let texto = String::from_utf8_lossy(&guardado);
        assert!(
            texto.ends_with(&ultima),
            "the end of the stream is missing; it ends with {:?}",
            &texto[texto.len().saturating_sub(40)..]
        );
        assert!(
            !texto.contains("line 0\n"),
            "the beginning was kept instead of the end"
        );
        assert!(
            guardado.len() > MAX_OUTPUT_BYTES,
            "nothing was kept beyond the cap, so `clip` would not report a cut"
        );
        assert!(
            guardado.len() <= MAX_OUTPUT_BYTES * 2,
            "the sliding window did not bound memory: {} bytes",
            guardado.len()
        );
    }

    /// The override mirrors `NUCLEOS_CLAUDE_BIN`; the default must stay `gh`.
    #[test]
    fn the_default_binary_is_gh() {
        assert_eq!(GithubRuntime::default().binary, "gh");
    }

    /// `ReadOp` and `ActOp` cover `Op` with no overlap and no hole.
    #[test]
    fn read_ops_and_act_ops_partition_op() {
        let reads: Vec<&str> = ReadOp::all().iter().map(|op| op.kind()).collect();
        let acts: Vec<&str> = ActOp::all().iter().map(|op| op.kind()).collect();

        for kind in &reads {
            assert!(
                !acts.contains(kind),
                "{kind} is on both sides of the partition"
            );
        }
        let mut all: Vec<&str> = reads.iter().chain(acts.iter()).copied().collect();
        all.sort_unstable();
        let mut every: Vec<&str> = Op::all().iter().map(|op| op.kind()).collect();
        every.sort_unstable();
        assert_eq!(all, every, "an operation of `Op` belongs to neither half");
    }

    /// No read acts and no act fails to (the effects table is checked).
    #[test]
    fn every_operation_declares_an_effect() {
        for op in ReadOp::all() {
            assert!(
                matches!(
                    op.effect(),
                    ToolEffect::ReadsOwn | ToolEffect::ReadsUntrusted
                ),
                "{} is a read and may not act",
                op.kind()
            );
        }
        for op in ActOp::all() {
            assert_eq!(op.effect(), ToolEffect::Acts, "{} acts", op.kind());
        }
    }

    /// The six reads that carry a stranger's words are marked; the four structural ones are not.
    ///
    /// Written out rather than derived, on purpose: a test reading back the `match` would agree with
    /// it. A new variant defaults to `ReadsOwn`, so grading a stranger's text as structure fails here.
    #[test]
    fn prose_is_untrusted_and_structure_is_not() {
        for op in ReadOp::all() {
            let expected = match op.kind() {
                "pr_view" | "issue_view" | "run_logs" | "pr_diff" | "pr_thread"
                | "checks_for_ref" => ToolEffect::ReadsUntrusted,
                _ => ToolEffect::ReadsOwn,
            };
            assert_eq!(op.effect(), expected, "{}", op.kind());
        }
    }

    /// The three reads of a stranger's words, each in the shape its grading claims.
    ///
    /// Asserts the argv too (the grading is a claim ABOUT the argv), and the effect through
    /// `effect_of_kind`, the route `mcp_tools::effect_of_call` takes to latch the turn.
    #[test]
    fn the_three_reads_that_carry_a_strangers_words_say_so() {
        let number = PrNumber::new("42").expect("42 is a pull request number");
        let expected: [(ReadOp, Vec<&str>); 3] = [
            (
                ReadOp::PrDiff {
                    repo: repo(),
                    number: number.clone(),
                },
                vec!["pr", "diff", "--repo=owner/name", "--", "42"],
            ),
            (
                ReadOp::PrThread {
                    repo: repo(),
                    number,
                },
                vec!["pr", "view", "--repo=owner/name", "--comments", "--", "42"],
            ),
            (
                ReadOp::ChecksForRef {
                    repo: repo(),
                    r#ref: Branch::new("main").expect("main is a ref"),
                },
                vec!["pr", "checks", "--repo=owner/name", "--", "main"],
            ),
        ];

        for (op, argv) in expected {
            assert_eq!(op.argv(), argv, "{}", op.kind());
            assert_eq!(op.effect(), ToolEffect::ReadsUntrusted, "{}", op.kind());
            assert_eq!(
                ReadOp::effect_of_kind(op.kind()),
                Some(ToolEffect::ReadsUntrusted),
                "{} has to be untrusted on the route effect_of_call takes",
                op.kind()
            );
            // A read is a read: the partition does not bend for the grading.
            assert!(!ActOp::all().iter().any(|act| act.kind() == op.kind()));
        }

        // Reading and posting sit on different sides of the partition; each tool points the other's
        // kind to the right place instead of answering "unknown operation".
        assert!(
            ReadOp::from_request(ReadRequest {
                operation: "pr_comment".to_owned(),
                repo: "owner/name".to_owned(),
                id: Some("42".to_owned()),
            })
            .expect_err("pr_comment acts")
            .contains("github_act"),
            "posting a comment is sent to the acting tool"
        );
        assert!(
            ActOp::from_request(ActRequest {
                operation: "pr_thread".to_owned(),
                repo: Some("owner/name".to_owned()),
                id: Some("42".to_owned()),
                ..ActRequest::default()
            })
            .expect_err("pr_thread only reads")
            .contains("github_read"),
            "reading the thread is sent to the reading tool"
        );

        // And the withdrawn names are gone rather than aliased.
        for withdrawn in ["pr_files", "pr_comments"] {
            assert!(
                ReadOp::from_request(ReadRequest {
                    operation: withdrawn.to_owned(),
                    repo: "owner/name".to_owned(),
                    id: Some("42".to_owned()),
                })
                .expect_err("a withdrawn name is not an operation")
                .contains("unknown read operation"),
                "{withdrawn} may not still resolve"
            );
        }
    }

    /// None of the three is declarable: `READ_CEILING` holds only structural reads, and these return
    /// a stranger's text. They are reachable like `pr_view`: a run asks, and the turn loses its right
    /// to act.
    #[test]
    fn a_stranger_carrying_read_is_reachable_and_not_declarable() {
        let widest = Policy::from_config(&crate::config::GithubConfig {
            enabled: true,
            autonomous_reads: READ_CEILING
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
            autonomous_actions: Vec::new(),
        });
        for op in ReadOp::all()
            .into_iter()
            .filter(|op| op.effect() == ToolEffect::ReadsUntrusted)
        {
            assert!(
                !widest.read_is_autonomous(&format!("gh {}", op.argv().join(" "))),
                "{} returns a stranger's words and may not be autonomous",
                op.kind()
            );
        }
    }

    /// `ApiRead` carries argv, never a command line.
    #[test]
    fn api_read_carries_separate_arguments_and_never_a_line() {
        let op = ActOp::ApiRead {
            args: vec!["repos/o/r".into(), "-X".into(), "GET".into()],
        };
        assert_eq!(op.argv(), vec!["api", "--", "repos/o/r", "-X", "GET"]);
    }

    /// Every caller value is behind `--` or inside a `--flag=value`; never a bare `--flag value` pair.
    ///
    /// The exceptions are the module's own valueless BOOLEANS, named one by one so adding a flag
    /// that DOES take a value fails here.
    #[test]
    fn no_caller_value_reaches_argv_where_it_could_act_as_a_flag() {
        const OUR_OWN_BOOLEANS: &[&str] = &["--log", "--comments"];
        for op in Op::all() {
            let argv = op.argv();
            let terminator = argv.iter().position(|part| part == "--");
            for (index, part) in argv.iter().enumerate() {
                if terminator.is_some_and(|at| index > at) {
                    continue;
                }
                assert!(
                    !part.starts_with("--")
                        || part.contains('=')
                        || OUR_OWN_BOOLEANS.contains(&part.as_str())
                        || part == "--",
                    "{} puts {part} on the command line as a bare flag",
                    op.kind()
                );
            }
        }
    }

    /// The `--` terminator is present only with a positional to protect; a stray one on `gh pr
    /// create` would be an empty positional.
    #[test]
    fn the_terminator_appears_exactly_where_a_positional_does() {
        let with = ActOp::RunRerun {
            repo: repo(),
            id: RunId::new("7").expect("7 is a run id"),
        };
        assert_eq!(
            with.argv(),
            vec!["run", "rerun", "--repo=owner/name", "--", "7"]
        );

        let without = ReadOp::PrList { repo: repo() };
        assert_eq!(without.argv(), vec!["pr", "list", "--repo=owner/name"]);
    }

    /// `--ref` is built as `--ref=value` BEFORE the terminator, since the workflow name is positional.
    #[test]
    fn a_flag_that_precedes_a_positional_is_written_as_flag_equals_value() {
        let op = ActOp::WorkflowRun {
            repo: repo(),
            workflow: WorkflowName::new("CI Build").expect("CI Build is a workflow name"),
            r#ref: Branch::new("main").expect("main is a branch"),
        };
        assert_eq!(
            op.argv(),
            vec![
                "workflow",
                "run",
                "--repo=owner/name",
                "--ref=main",
                "--",
                "CI Build",
            ]
        );
    }

    /// The node types refuse what could act as an option.
    #[test]
    fn a_node_type_refuses_a_value_that_could_act_as_an_option() {
        assert!(Repo::new("--upload-pack=x").is_err());
        assert!(Repo::new("name").is_err(), "a repository is owner/name");
        assert!(Repo::new("a/b/c").is_err());
        assert!(Branch::new("--delete").is_err());
        assert!(Branch::new("").is_err());
        assert!(WorkflowName::new("-x").is_err());
        assert!(RunId::new("12; rm -rf /").is_err());
        assert!(PrNumber::new("-1").is_err());
        assert!(IssueNumber::new("").is_err());

        assert!(Repo::new("owner/name").is_ok());
        assert!(WorkflowName::new("CI Build").is_ok());
        assert!(Body::new("a body\nwith lines").is_ok());
        assert!(Body::new("a body with a \u{1b} in it").is_err());
    }

    /// Every spelling git writes for a GitHub `origin` reaches the same `owner/name`.
    ///
    /// A table of spellings: HTTPS, scp-like `git@github.com:owner/name.git`, explicit `ssh://`, each
    /// with and without the `.git` suffix or a trailing slash.
    #[test]
    fn every_spelling_of_a_github_remote_names_the_same_repository() {
        for url in [
            "https://github.com/owner/name.git",
            "https://github.com/owner/name",
            "https://github.com/owner/name/",
            "https://user@github.com/owner/name.git",
            "git@github.com:owner/name.git",
            "git@github.com:owner/name",
            "ssh://git@github.com/owner/name.git",
            "git://github.com/owner/name.git",
            "  https://github.com/owner/name.git  ",
            // Host names are case-insensitive.
            "https://GitHub.com/owner/name.git",
        ] {
            assert_eq!(
                Repo::from_remote_url(url).map(|repo| repo.as_str().to_owned()),
                Some("owner/name".to_owned()),
                "{url} names owner/name"
            );
        }
    }

    /// A remote this cannot read is `None`, not an error: each of these is an ordinary remote
    /// (`ProjectRepo::NotGithub` carries the URL), and refusing would make a GitLab project look broken.
    #[test]
    fn a_remote_that_is_not_a_github_repository_names_nothing() {
        for url in [
            "https://gitlab.com/owner/name.git",
            "git@gitlab.com:owner/name.git",
            // An Enterprise host is not the one this `gh` is pointed at.
            "https://github.example.com/owner/name.git",
            "https://notgithub.com/owner/name.git",
            // A local remote: a folder, or a Windows drive letter a naive `:` split reads as a host.
            "C:/Projects/nucleos",
            "/srv/git/name.git",
            // GitHub, naming no repository or too much of one; `Repo::new` decides.
            "https://github.com/owner",
            "https://github.com/owner/name/tree/master",
            "https://github.com",
            "",
        ] {
            assert_eq!(
                Repo::from_remote_url(url),
                None,
                "{url} names no repository"
            );
        }
    }

    /// The validating `Deserialize` covers the raw route, not just the constructor.
    #[test]
    fn deserializing_an_op_validates_every_node_it_carries() {
        let good: ReadOp = serde_json::from_value(serde_json::json!({
            "op": "pr_view", "repo": "owner/name", "number": "42"
        }))
        .expect("a well formed read deserializes");
        assert_eq!(good.kind(), "pr_view");

        let bad = serde_json::from_value::<ReadOp>(serde_json::json!({
            "op": "pr_view", "repo": "--upload-pack=x", "number": "42"
        }));
        assert!(bad.is_err(), "a dashed repository may not deserialize");
    }

    /// These two fields have no default: absence is a refusal.
    #[test]
    fn a_github_yaml_that_is_absent_unreadable_or_malformed_is_autonomous_in_nothing() {
        for text in [
            None,
            Some("{{{ this is not yaml"),
            Some("autonomous_reads: this is not a list\n"),
            Some(""),
        ] {
            let policy = policy_from(text);
            assert!(policy.autonomous_reads().is_empty(), "{text:?}");
            assert!(policy.autonomous_actions().is_empty(), "{text:?}");
            assert!(!policy.read_is_autonomous("gh run list"), "{text:?}");
            assert!(!policy.action_is_autonomous("pr_comment"), "{text:?}");
        }
    }

    /// A missing file leaves the pillar CAPABLE, not switched off (unlike the web and browser
    /// pillars): nothing is autonomous, everything can still be asked for.
    #[test]
    fn a_missing_file_withholds_autonomy_and_not_capability() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let config = load_github_config(&directory.path().join("nothing-here.yaml"));
        assert!(
            config.enabled,
            "an absent file may not switch the pillar off"
        );
        assert!(config.autonomous_reads.is_empty());
        assert!(config.autonomous_actions.is_empty());
    }

    /// The file may narrow the ceiling, never widen it.
    #[test]
    fn the_file_may_narrow_the_ceiling_and_never_widens_it() {
        let policy = policy_from(Some(
            "autonomous_reads:\n  - gh run list\n  - gh auth token\n\
             autonomous_actions:\n  - pr_comment\n  - api_read\n",
        ));
        assert_eq!(policy.autonomous_reads(), ["gh run list"]);
        assert_eq!(policy.autonomous_actions(), ["pr_comment"]);
        assert!(policy.read_is_autonomous("gh run list"));
        assert!(!policy.read_is_autonomous("gh auth token"));
        assert!(policy.action_is_autonomous("pr_comment"));
        assert!(!policy.action_is_autonomous("api_read"));
    }

    /// The two that never pass, with the file explicitly asking for the opposite.
    #[test]
    fn gh_api_and_gh_auth_token_are_never_autonomous() {
        let policy = policy_from(Some(
            "autonomous_reads:\n  - gh auth token\n  - gh auth status\n  - gh secret list\n  \
             - gh variable list\nautonomous_actions:\n  - api_read\n",
        ));
        assert!(policy.autonomous_reads().is_empty());
        assert!(policy.autonomous_actions().is_empty());
    }

    /// A read that returns prose is not in the ceiling, so the file cannot turn it on.
    #[test]
    fn a_read_that_returns_prose_is_not_in_the_read_ceiling() {
        for prose in ["gh pr view", "gh issue view", "gh run download"] {
            assert!(
                !READ_CEILING.contains(&prose),
                "{prose} returns a stranger's words and may not be eligible for autonomy"
            );
        }
        let policy = policy_from(Some(
            "autonomous_reads:\n  - gh pr view\n  - gh issue view\n",
        ));
        assert!(policy.autonomous_reads().is_empty());
    }

    /// **The central test.** The prefix matches and autonomy must fall anyway: a structural read can
    /// turn into prose without changing subcommand.
    #[test]
    fn a_refused_flag_takes_autonomy_from_a_prefix_that_had_it() {
        let policy = policy_from(Some("autonomous_reads:\n  - gh run view\n  - gh pr list\n"));

        assert!(policy.read_is_autonomous("gh run view 123"));
        assert!(policy.read_is_autonomous("gh pr list --state open"));
        assert!(policy.read_is_autonomous("gh pr list --author octocat"));

        for command in [
            "gh run view 123 --log",
            "gh run view 123 --log-failed",
            "gh pr list --json body",
            // pflag accepts `=`, and equality alone would let this one through.
            "gh pr list --json=body",
            // The short form of `--jq`.
            "gh pr list -q .[].body",
            "gh pr list --template {{.body}}",
            "gh pr list -t {{.body}}",
            "gh pr list --search 'in:body secret'",
            // For an injection channel, how many is the payload.
            "gh pr list --limit 1000",
            "gh pr list --limit=1000",
            // An alias of a refused flag.
            "gh pr list -L 1000",
        ] {
            assert!(
                !policy.read_is_autonomous(command),
                "{command} should have lost its autonomy"
            );
        }
    }

    /// pflag reads everything after a short flag's letter as its value, so `-L1000` IS `-L 1000`.
    #[test]
    fn a_short_flag_with_its_value_glued_on_is_still_that_flag() {
        let policy = policy_from(Some(
            "autonomous_reads:
  - gh pr list
",
        ));
        for command in [
            "gh pr list -L1000",
            "gh pr list -qEXPR",
            "gh pr list -t{{.body}}",
            "gh pr list -S 'in:body x'",
            "gh pr list -Sin:body",
        ] {
            assert!(
                !policy.read_is_autonomous(command),
                "{command} should have lost its autonomy"
            );
        }
        assert!(policy.read_is_autonomous("gh pr list -l bug"));
    }

    /// pflag also bundles short flags: `-dL5` is `--draft --limit 5`, so a refused letter behind a
    /// valueless one is still that flag. Behind a flag that takes a value it is part of the value.
    #[test]
    fn a_short_flag_bundled_behind_another_is_still_that_flag() {
        let policy = policy_from(Some("autonomous_reads:\n  - gh pr list\n"));
        for command in [
            "gh pr list -dL5",
            "gh pr list -dqEXPR",
            "gh pr list -wt{{.body}}",
        ] {
            assert!(
                !policy.read_is_autonomous(command),
                "{command} should have lost its autonomy"
            );
        }
        assert!(policy.read_is_autonomous("gh pr list -lLabel"));
        assert!(policy.read_is_autonomous("gh pr list -d"));
    }

    /// `-L` is `--limit` and `-l` is `--label`, so the comparison is case-sensitive on the raw command.
    #[test]
    fn the_flag_comparison_is_case_sensitive_because_gh_is() {
        let policy = policy_from(Some("autonomous_reads:\n  - gh pr list\n"));
        assert!(!policy.read_is_autonomous("gh pr list -L 1000"));
        assert!(policy.read_is_autonomous("gh pr list -l bug"));
    }

    /// A prefix is a prefix of WORDS: `gh run listen` is not `gh run list`.
    #[test]
    fn a_prefix_matches_whole_words_and_not_a_string() {
        let policy = policy_from(Some("autonomous_reads:\n  - gh run list\n"));
        assert!(policy.read_is_autonomous("gh run list"));
        assert!(policy.read_is_autonomous("gh run list --branch main"));
        assert!(!policy.read_is_autonomous("gh run listen"));
        assert!(!policy.read_is_autonomous("gh runlist"));
    }

    /// A pillar the owner switched off is autonomous in nothing, same as an empty list.
    #[test]
    fn enabled_false_collapses_both_lists() {
        let config = GithubConfig {
            enabled: false,
            autonomous_reads: vec!["gh run list".to_owned()],
            autonomous_actions: vec!["pr_comment".to_owned()],
        };
        let policy = Policy::from_config(&config);
        assert!(policy.autonomous_reads().is_empty());
        assert!(policy.autonomous_actions().is_empty());
        assert_eq!(
            policy.digest(),
            Policy::empty().digest(),
            "a switched-off pillar and an empty pair of lists are the same effective policy"
        );
    }

    /// The digest tracks the effective policy and nothing else: a comment, the order of the entries,
    /// and a line the ceiling drops all leave it alone.
    #[test]
    fn the_digest_changes_with_the_effective_policy_and_not_with_a_comment() {
        let base = policy_from(Some("autonomous_reads:\n  - gh run list\n  - gh pr list\n"));
        let commented = policy_from(Some(
            "# the owner's notes\nautonomous_reads:\n  - gh pr list\n  - gh run list\n",
        ));
        let dropped = policy_from(Some(
            "autonomous_reads:\n  - gh run list\n  - gh pr list\n  - gh api\n",
        ));
        let different = policy_from(Some("autonomous_reads:\n  - gh run list\n"));

        assert_eq!(base.digest(), commented.digest());
        assert_eq!(base.digest(), dropped.digest());
        assert_ne!(base.digest(), different.digest());
        assert_ne!(base.digest(), Policy::empty().digest());
        assert_eq!(base.digest().len(), 16);
    }

    /// **The digest's OUTPUT, pinned to literals, because what it labels is already on disk.**
    ///
    /// `policy_digest` is a column in `shadow_decisions`, so a change that renumbers it orphans the
    /// history: `shadow_readiness` counts distinct digests per action class and would report one
    /// class spanning two policies, restarting `READINESS_MIN_REVIEWED` progress. Relative
    /// assertions cannot catch that, and a recomputation would agree with any `digest_of`.
    ///
    /// The third assertion guards the conditional in `digest_of`: an empty overlay must not hash
    /// `\nread_ops=`. The fourth pins that a named overlay writes its suffix.
    #[tokio::test]
    async fn the_digest_of_a_known_policy_is_a_known_string() {
        let pool = test_pool().await;

        // `v1\nreads=\nactions=` — the label a machine with no autonomy has always carried.
        assert_eq!(Policy::empty().digest(), "ef64af62014226ae");

        let machine = policy_from(Some(
            "autonomous_reads:\n  - gh run list\n\
             autonomous_actions:\n  - pr_comment\n",
        ));
        // `v1\nreads=gh run list\nactions=pr_comment`
        assert_eq!(machine.digest(), "9cef55bb486b8280");

        // A project that declared nothing carries the machine's own label (claim about stored rows).
        assert_eq!(
            machine.for_project(&pool, "alpha").await.digest(),
            "9cef55bb486b8280"
        );
        assert_eq!(
            Policy::empty().for_project(&pool, "alpha").await.digest(),
            "ef64af62014226ae"
        );

        // And a project that declared something gets a label of its own, suffix and all:
        // `v1\nreads=gh run list\nactions=pr_comment\nread_ops=pr_list`
        crate::project::policy::declare_github_op(&pool, "alpha", "pr_list")
            .await
            .unwrap();
        assert_eq!(
            machine.for_project(&pool, "alpha").await.digest(),
            "edcfd3d2f1212aab"
        );
    }

    /// Four failures, four distinct messages (as `health.rs` keeps `NotRunning` apart from `Missing`).
    #[test]
    fn every_failure_has_a_category_of_its_own() {
        use crate::health::FailureCategory;
        assert_eq!(
            Failure::NotConfigured.category(),
            FailureCategory::NotConfigured
        );
        assert_eq!(Failure::MissingCli.category(), FailureCategory::Missing);
        assert_eq!(
            Failure::MissingToken.category(),
            FailureCategory::PermissionDenied,
            "a missing credential may not read like a broken repository"
        );
        assert_eq!(Failure::TimedOut.category(), FailureCategory::Timeout);
        for failure in [
            Failure::NotConfigured,
            Failure::MissingCli,
            Failure::MissingToken,
            Failure::TimedOut,
        ] {
            assert!(!failure.to_string().is_empty());
        }
    }

    /// A switched-off pillar is refused before spawning or touching the Credential Manager.
    #[tokio::test]
    async fn a_switched_off_pillar_executes_nothing() {
        let op = Op::Read(ReadOp::PrList { repo: repo() });
        let runtime = switched_off();
        assert_eq!(execute(&runtime, &op).await, Err(Failure::NotConfigured));
    }

    /// The tail survives (a failing log's error is there) and the cut lands on a character boundary.
    #[test]
    fn clipping_keeps_the_tail_and_never_splits_a_character() {
        let short = "a short answer";
        assert_eq!(clip(short), short);

        let long = "\u{e1}".repeat(MAX_OUTPUT_BYTES);
        let clipped = clip(&long);
        assert!(clipped.starts_with("[... clipped"));
        assert!(clipped.ends_with('\u{e1}'));
        assert!(!clipped.contains('\u{fffd}'));
    }

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_shared_pool().await
    }

    fn runtime_with(actions: &[&str]) -> GithubRuntime {
        GithubRuntime::from_config(
            &GithubConfig {
                enabled: true,
                autonomous_reads: Vec::new(),
                autonomous_actions: actions.iter().map(|entry| (*entry).to_owned()).collect(),
            },
            true,
            // Never spawned here; a name nothing installs makes an accidental spawn fail as
            // `MissingCli` instead of reaching a real `gh`.
            "nucleos-gh-never-spawned-here".to_owned(),
        )
    }

    /// A caller that asks the wrong tool is told where the operation lives, not "unknown operation".
    #[test]
    fn from_request_says_which_tool_an_operation_belongs_to() {
        let asked_read_for_an_action = ReadOp::from_request(ReadRequest {
            operation: "pr_comment".to_owned(),
            repo: "owner/name".to_owned(),
            id: Some("1".to_owned()),
        });
        assert!(
            asked_read_for_an_action
                .unwrap_err()
                .contains("belongs to github_act")
        );

        let asked_act_for_a_read = ActOp::from_request(ActRequest {
            operation: "pr_view".to_owned(),
            repo: Some("owner/name".to_owned()),
            id: Some("1".to_owned()),
            ..ActRequest::default()
        });
        assert!(
            asked_act_for_a_read
                .unwrap_err()
                .contains("belongs to github_read")
        );

        let nonsense = ReadOp::from_request(ReadRequest {
            operation: "frobnicate".to_owned(),
            repo: "owner/name".to_owned(),
            id: None,
        });
        assert!(nonsense.unwrap_err().contains("unknown read operation"));
    }

    /// A missing field names itself; `api_read` is settled before the repository, as it names none.
    #[test]
    fn from_request_names_the_field_it_is_missing() {
        let missing = ActOp::from_request(ActRequest {
            operation: "pr_comment".to_owned(),
            repo: Some("owner/name".to_owned()),
            id: Some("1".to_owned()),
            ..ActRequest::default()
        });
        assert!(missing.unwrap_err().contains("body"));

        let api_read = ActOp::from_request(ActRequest {
            operation: "api_read".to_owned(),
            args: Some(vec!["repos/o/r".to_owned()]),
            ..ActRequest::default()
        });
        assert_eq!(
            api_read.expect("api_read needs no repository").kind(),
            "api_read"
        );
    }

    /// `effect_of_kind` and `effect()` give one answer.
    #[test]
    fn the_effect_of_a_kind_is_the_effect_of_the_operation() {
        for op in ReadOp::all() {
            assert_eq!(ReadOp::effect_of_kind(op.kind()), Some(op.effect()));
        }
        assert_eq!(ReadOp::effect_of_kind("pr_comment"), None);
        assert_eq!(ReadOp::effect_of_kind(""), None);
    }

    /// **Off the list is not refused: it is filed as a proposal, and the turn carries on.**
    #[tokio::test]
    async fn an_action_off_the_list_is_filed_and_never_refused() {
        let pool = test_pool().await;
        let runtime = runtime_with(&["run_rerun"]);
        let op = Op::Act(ActOp::PrComment {
            repo: repo(),
            number: PrNumber::new("42").expect("42 is a number"),
            body: Body::new("a comment").expect("a body"),
        });

        let submitted = submit(&pool, &runtime, op).await.expect("filing succeeds");
        let Submitted::Filed { proposal_id, kind } = submitted else {
            panic!("an operation off the list must be filed, never run");
        };
        assert_eq!(kind, "pr_comment");

        let proposal = crate::proposals::get(&pool, proposal_id)
            .await
            .expect("the proposal is readable")
            .expect("the proposal exists");
        assert_eq!(proposal.kind, "github-action");
        assert_eq!(proposal.status, "pending");
        assert_eq!(
            proposal.tool_name.as_deref(),
            Some("pr_comment"),
            "the column the approvals list renders has to say what is being agreed to"
        );
    }

    /// A read never files, whatever the action list says: reads are limited by effect, not autonomy.
    #[tokio::test]
    async fn a_read_never_becomes_a_proposal() {
        let pool = test_pool().await;
        // Switched off, so `execute` refuses before spawning (no `gh` needed); the refusal proves the
        // read took the executing branch, not the filing one.
        let runtime = switched_off();
        let op = Op::Read(ReadOp::PrView {
            repo: repo(),
            number: PrNumber::new("42").expect("42 is a number"),
        });
        assert_eq!(
            submit(&pool, &runtime, op).await,
            Err(Failure::NotConfigured)
        );
        // Counted straight from the table: `list_pending` filters `kind = 'action-approval'`.
        let filed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM proposals WHERE kind = 'github-action'")
                .fetch_one(&pool)
                .await
                .expect("the table is readable");
        assert_eq!(filed, 0, "a read may never become a proposal");
    }

    /// **The claim comes before the run.** A second approval racing the first loses at the
    /// compare-and-set, so one comment is never posted twice.
    ///
    /// The pillar is switched off so `gh` is never spawned; the ORDER of the two writes is under
    /// test: the row is `approved` with nothing published, and the note says so.
    #[tokio::test]
    async fn approving_claims_the_proposal_before_running_it() {
        let pool = test_pool().await;
        let op = Op::Act(ActOp::PrComment {
            repo: repo(),
            number: PrNumber::new("42").expect("42 is a number"),
            body: Body::new("a comment").expect("a body"),
        });
        let Submitted::Filed { proposal_id, .. } = submit(&pool, &runtime_with(&[]), op)
            .await
            .expect("filing succeeds")
        else {
            panic!("it should have been filed");
        };

        let off = switched_off();
        let ran = approve_proposed_operation(&pool, &off, proposal_id).await;
        assert!(
            matches!(ran, Err(DecisionError::Failed(Failure::NotConfigured))),
            "the operation could not run, and that is what the caller is told"
        );

        let proposal = crate::proposals::get(&pool, proposal_id)
            .await
            .expect("the proposal is readable")
            .expect("the proposal exists");
        assert_eq!(
            proposal.status, "approved",
            "the claim is what stops a second approval posting the same comment again"
        );

        assert!(
            matches!(
                approve_proposed_operation(&pool, &off, proposal_id).await,
                Err(DecisionError::NotPending)
            ),
            "a second approval must lose at the status check"
        );
    }

    /// A proposal whose payload is not an operation is refused by the same validating `Deserialize`,
    /// so a hand-edited row cannot put a dashed string on a command line.
    #[tokio::test]
    async fn a_proposal_carrying_no_usable_operation_is_refused() {
        let pool = test_pool().await;
        for payload in [
            "not json at all",
            r#"{"op":"pr_comment","repo":"--upload-pack=x","number":"1","body":"hi"}"#,
            r#"{"op":"no_such_operation"}"#,
        ] {
            let proposal_id =
                crate::proposals::create_github_action(&pool, "pr_comment", "why", payload)
                    .await
                    .expect("the proposal is written");
            assert!(
                matches!(
                    approve_proposed_operation(&pool, &runtime_with(&[]), proposal_id).await,
                    Err(DecisionError::Malformed)
                ),
                "{payload}"
            );
        }
    }

    /// Every `ACTION_CEILING` entry names a kind some `ActOp` has.
    #[test]
    fn every_action_ceiling_entry_names_a_real_operation() {
        let kinds: Vec<&str> = ActOp::all().iter().map(|op| op.kind()).collect();
        for entry in ACTION_CEILING {
            assert!(kinds.contains(entry), "{entry} is not an ActOp kind");
        }
        assert!(
            !ACTION_CEILING.contains(&"api_read"),
            "`api_read` is never eligible for autonomy"
        );
    }

    /// A `Policy` TOLD to allow `api_read` by every route that can build one still refuses, on the
    /// reading side too (refused as an action but admitted as a command would be the same
    /// capability through the other door).
    ///
    /// `Policy` has three constructors (`empty`, `from_config`, `for_project`); only the last two can
    /// be told anything, so adding a constructor must come back here.
    ///
    /// **Route three is the sharpest.** A `project_github_ops` row reaches `read_is_autonomous`
    /// through `op_kind_of_gh_command`, which DOES name `gh api …` as `api_read`. What refuses it is
    /// `for_project` narrowing stored rows against `declarable_ops` on the way OUT; without that an
    /// out-of-band row would let `gh api -X DELETE` run in Bash unasked.
    #[tokio::test]
    async fn api_read_is_never_autonomous_by_any_route_that_can_ask_for_it() {
        // Route one: the owner's `~/.nucleos/github.yaml`, with entries the ceilings DO admit beside
        // it, proving the narrowing did not just drop the whole file.
        let owner = policy_from(Some(
            "autonomous_reads:\n  - gh api\n  - gh run list\n\
             autonomous_actions:\n  - api_read\n  - pr_create\n",
        ));
        assert_eq!(owner.autonomous_actions(), ["pr_create"]);
        assert_eq!(owner.autonomous_reads(), ["gh run list"]);

        // Route two: a `GithubConfig` built from the ceilings themselves, the widest policy
        // constructible and the one `http::declarable_github_ops` asks; a project cannot declare
        // what it refuses.
        let widest = Policy::from_config(&crate::config::GithubConfig {
            enabled: true,
            autonomous_reads: READ_CEILING
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
            autonomous_actions: ACTION_CEILING
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
        });
        assert!(
            widest
                .autonomous_actions()
                .contains(&"pr_create".to_owned())
        );

        // Route three: a project's own table, written past the validating route, over the two widest
        // machine policies.
        let pool = test_pool().await;
        for kind in ["api_read", "run_list", "pr_create"] {
            sqlx::query(
                "INSERT INTO project_github_ops (project_id, op_kind, created_at)
                 VALUES ('alpha', ?, datetime('now'))",
            )
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap();
        }
        let declared = widest.for_project(&pool, "alpha").await;
        let declared_over_nothing = Policy::empty().for_project(&pool, "alpha").await;
        // The kept rows prove the narrowing dropped one entry, not the whole table.
        assert!(declared_over_nothing.read_is_autonomous("gh run list -R owner/name"));
        assert!(declared_over_nothing.action_is_autonomous("pr_create"));

        for policy in [
            Policy::empty(),
            Policy::default(),
            owner,
            widest,
            declared,
            declared_over_nothing,
        ] {
            assert!(
                !policy.action_is_autonomous("api_read"),
                "api_read is never an autonomous action"
            );
            // Nor through the reading side: `ApiRead`'s argv matches no `READ_CEILING` prefix.
            let argv = ActOp::ApiRead {
                args: vec!["repos/owner/name".to_owned()],
            }
            .argv();
            assert!(!policy.read_is_autonomous(&format!("gh {}", argv.join(" "))));
            assert!(!policy.read_is_autonomous("gh api repos/owner/name"));
            // The line the map WOULD name `api_read`.
            assert!(!policy.read_is_autonomous("gh api -X DELETE repos/owner/name"));
        }
        // A fact about the map, not any policy: the map names this line, and the name is not a grant.
        assert_eq!(
            op_kind_of_gh_command("gh api repos/owner/name"),
            Some("api_read"),
            "the map names it; the ceiling is what refuses it"
        );
    }

    /// A project that declared nothing IS the machine default, value for value.
    ///
    /// Equality over the whole `Policy` (all lists and the `digest`, which labels live scoreboard
    /// rows), checked for a default with entries as well as an empty one.
    #[tokio::test]
    async fn a_project_that_declared_nothing_is_the_machine_default_exactly() {
        let pool = test_pool().await;
        let owner = policy_from(Some(
            "autonomous_reads:\n  - gh run list\n\
             autonomous_actions:\n  - pr_comment\n",
        ));
        for machine in [Policy::empty(), Policy::default(), owner] {
            let for_project = machine.for_project(&pool, "alpha").await;
            assert_eq!(
                for_project, machine,
                "a project with no rows is the machine default and not a copy of it"
            );
            assert_eq!(for_project.digest(), machine.digest());
        }
    }

    /// An operation this project declared runs without asking HERE and nowhere else. The machine
    /// default is empty, so only the project's own row can produce the `true`.
    #[tokio::test]
    async fn a_declared_operation_runs_without_asking_in_this_project_and_in_no_other() {
        let pool = test_pool().await;
        crate::project::policy::declare_github_op(&pool, "alpha", "run_list")
            .await
            .unwrap();
        crate::project::policy::declare_github_op(&pool, "alpha", "pr_comment")
            .await
            .unwrap();

        let machine = Policy::empty();
        let alpha = machine.for_project(&pool, "alpha").await;
        let beta = machine.for_project(&pool, "beta").await;

        assert!(alpha.read_is_autonomous("gh run list -R owner/name"));
        assert!(alpha.action_is_autonomous("pr_comment"));

        assert!(!beta.read_is_autonomous("gh run list -R owner/name"));
        assert!(!beta.action_is_autonomous("pr_comment"));
        assert!(!machine.read_is_autonomous("gh run list -R owner/name"));
        assert!(!machine.action_is_autonomous("pr_comment"));

        // A different effective policy gets a different label.
        assert_ne!(alpha.digest(), machine.digest());
        assert_eq!(beta.digest(), machine.digest());
    }

    /// A project ADDS to the machine default and keeps every grant the owner's file gave the machine.
    #[tokio::test]
    async fn a_projects_declaration_adds_to_the_machine_default_and_never_replaces_it() {
        let pool = test_pool().await;
        crate::project::policy::declare_github_op(&pool, "alpha", "pr_list")
            .await
            .unwrap();

        let machine = policy_from(Some(
            "autonomous_reads:\n  - gh run list\n\
             autonomous_actions:\n  - pr_comment\n",
        ));
        let alpha = machine.for_project(&pool, "alpha").await;

        // The project's own row, granted.
        assert!(alpha.read_is_autonomous("gh pr list -R owner/name"));
        // And the machine's two, still standing (both false under a replacement reading).
        assert!(alpha.read_is_autonomous("gh run list -R owner/name"));
        assert!(alpha.action_is_autonomous("pr_comment"));
    }

    /// The ceiling applies on the way OUT of the table too.
    ///
    /// Every row here is one `POST /projects/{id}/github-ops` would refuse, written straight into
    /// the table (as a pre-narrowing or out-of-band row). `run_logs` and `pr_view` are real
    /// `ReadOp`s the map names; `pr_view` is stopped only by being outside `READ_CEILING`.
    #[tokio::test]
    async fn a_row_outside_the_ceiling_grants_nothing_however_it_got_there() {
        let pool = test_pool().await;
        for kind in ["run_logs", "pr_view", "issue_view", "pr_diff", "api_read"] {
            sqlx::query(
                "INSERT INTO project_github_ops (project_id, op_kind, created_at)
                 VALUES ('alpha', ?, datetime('now'))",
            )
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap();
        }
        let alpha = Policy::empty().for_project(&pool, "alpha").await;

        for command in [
            "gh run view --log 1 -R owner/name",
            "gh pr view 7 -R owner/name",
            "gh issue view 7 -R owner/name",
            "gh pr diff 7 -R owner/name",
            "gh api repos/owner/name",
        ] {
            assert!(
                !alpha.read_is_autonomous(command),
                "{command:?} is outside the ceiling whatever the table says"
            );
        }
        // And the whole overlay is inert, digest included: five refused rows are no rows.
        assert_eq!(alpha, Policy::empty());
    }

    /// A declared ACTION does not open the reading door in Bash.
    ///
    /// `op_kind_of_gh_command` names `gh pr comment` and the project declared `pr_comment`, so only
    /// `read_ops` holding no action keeps that line from running unattended. This is the per-project
    /// twin of "no action is ever autonomous in Bash" in
    /// `the_map_names_an_operation_and_does_not_yet_make_the_two_doors_agree`, where it holds
    /// because no `ACTION_CEILING` kind has a `READ_CEILING` prefix; here only the partition does.
    #[tokio::test]
    async fn a_declared_action_never_becomes_an_autonomous_bash_line() {
        let pool = test_pool().await;
        for kind in declarable_act_ops() {
            crate::project::policy::declare_github_op(&pool, "alpha", kind)
                .await
                .unwrap();
        }
        let alpha = Policy::empty().for_project(&pool, "alpha").await;

        for op in ActOp::all() {
            let line = format!("gh {}", op.argv().join(" "));
            assert!(
                !alpha.read_is_autonomous(&line),
                "{line:?} acts, and no declaration makes an action an autonomous read"
            );
        }
        // Spelled by hand so the assertion survives a change to `PrComment`'s argv.
        assert!(!alpha.read_is_autonomous("gh pr comment 7 --body hello -R owner/name"));
        // ...while the typed door answers yes, so the line above is the partition, not spelling.
        assert!(alpha.action_is_autonomous("pr_comment"));
    }

    /// **A name from the map is not a grant.** The refused flags bind the named door as they bind
    /// the prefix one, and run BEFORE it.
    ///
    /// `--log`/`--log-failed` change WHICH operation a line is (the map guards those). The rest of
    /// `REFUSED_READ_FLAGS` change the SHAPE (`--json`, `--jq`) or amount (`--limit`) of the output:
    /// `PrList` is graded `ReadsOwn` only because a stranger reaches it through thirty short fields,
    /// so `gh pr list --limit 1000` must not pass as an unmarked call.
    #[tokio::test]
    async fn a_declared_name_does_not_survive_a_flag_that_changes_what_comes_back() {
        let pool = test_pool().await;
        for kind in ["run_status", "pr_list", "run_list"] {
            crate::project::policy::declare_github_op(&pool, "alpha", kind)
                .await
                .unwrap();
        }
        let alpha = Policy::empty().for_project(&pool, "alpha").await;

        // The plain forms run, so there is something to take away below.
        assert!(alpha.read_is_autonomous("gh run view 1 -R owner/name"));
        assert!(alpha.read_is_autonomous("gh pr list -R owner/name"));

        for refused in [
            "gh run view --log 1 -R owner/name",
            "gh run view --log-failed 1 -R owner/name",
            "gh pr list --limit 1000 -R owner/name",
            "gh pr list -L 1000 -R owner/name",
            "gh pr list --json body -R owner/name",
            "gh pr list --jq .[] -R owner/name",
            "gh run list --search in:body -R owner/name",
        ] {
            assert!(
                !alpha.read_is_autonomous(refused),
                "{refused:?} carries a flag that changes what comes back"
            );
        }
    }

    /// A pillar the owner switched off stays off, whatever a project declared.
    ///
    /// `Policy::from_config` collapses a disabled pillar to `empty()`, so layering cannot tell "off"
    /// from "granted nothing"; `GithubRuntime::policy_for_project` is where the switch is read.
    #[tokio::test]
    async fn a_switched_off_pillar_stays_off_whatever_the_project_declared() {
        let pool = test_pool().await;
        crate::project::policy::declare_github_op(&pool, "alpha", "run_list")
            .await
            .unwrap();

        let off = GithubRuntime {
            enabled: false,
            ..GithubRuntime::default()
        };
        let policy = off.policy_for_project(&pool, "alpha").await;
        assert_eq!(policy, Policy::empty());
        assert!(!policy.read_is_autonomous("gh run list -R owner/name"));

        // The same row through a pillar that is on.
        let on = GithubRuntime::default();
        assert!(
            on.policy_for_project(&pool, "alpha")
                .await
                .read_is_autonomous("gh run list -R owner/name"),
            "the row is a real grant; the switch is what withheld it above"
        );
    }

    /// `pr_create` is inside the ceiling; every other route to it is unchanged.
    ///
    /// A pull request is a proposal a human still acts on, so it sits beside `pr_comment`, not
    /// `api_read`. The file may still narrow it away: the ceiling decides what MAY be autonomous.
    #[test]
    fn opening_a_pull_request_is_inside_the_ceiling_and_still_the_owners_choice() {
        assert!(ACTION_CEILING.contains(&"pr_create"));

        let asked = policy_from(Some("autonomous_actions:\n  - pr_create\n"));
        assert!(asked.action_is_autonomous("pr_create"));

        let did_not_ask = policy_from(Some("autonomous_actions:\n  - pr_comment\n"));
        assert!(
            !did_not_ask.action_is_autonomous("pr_create"),
            "a ceiling entry the file does not name grants nothing"
        );
    }

    /// Every `READ_CEILING` prefix is built by some `ReadOp`: a prefix the typed path cannot ask for
    /// reads as a permission and permits nothing. The direction is ceiling to operation only; a
    /// `ReadOp` outside the ceiling is ordinary (`pr_view`, deliberately).
    #[test]
    fn every_read_ceiling_prefix_is_built_by_a_real_operation() {
        let commands: Vec<String> = ReadOp::all()
            .iter()
            .map(|op| format!("gh {}", op.argv().join(" ")))
            .collect();
        for prefix in READ_CEILING {
            assert!(
                commands
                    .iter()
                    .any(|command| command.starts_with(&format!("{prefix} "))),
                "{prefix} is in the ceiling and no ReadOp builds it"
            );
        }
    }

    /// The `gh` line an operation builds, as somebody would have typed it into Bash.
    fn gh_line(op: &Op) -> String {
        format!("gh {}", op.argv().join(" "))
    }

    /// The only test that catches the map drifting from the operations.
    ///
    /// One list of NAMES governs both doors only if a name picks the SAME operation in each. Enable
    /// exactly one kind, then ask about every operation twice: the typed way (is this the enabled
    /// kind?) and the Bash way (does the map name this command line as the enabled kind?). The
    /// answers must match for all sixteen operations.
    ///
    /// The pair `gh run view` serves (and `gh pr view`) is the trap: a map naming both halves
    /// `run_status` would say yes to `run_logs`'s line while the typed door said no. A loop, not a
    /// case list, so a new operation cannot be forgotten.
    ///
    /// It does NOT prove the two doors behave alike today; the test below measures that.
    #[test]
    fn one_name_picks_out_the_same_operation_at_both_doors() {
        let operations = Op::all();
        for enabled in operations.iter().map(Op::kind) {
            for op in &operations {
                let line = gh_line(op);
                let typed_door = op.kind() == enabled;
                let bash_door = op_kind_of_gh_command(&line) == Some(enabled);
                assert_eq!(
                    typed_door,
                    bash_door,
                    "with {enabled} enabled, the typed door says {typed_door} about {} and the map \
                     reads {line:?} as {:?}",
                    op.kind(),
                    op_kind_of_gh_command(&line)
                );
            }
        }
    }

    /// What the map does not do: the map names an operation but does not change who runs it.
    /// Under the WIDEST policy a `~/.nucleos/github.yaml` can express (both ceilings, whole), the two
    /// doors still differ on eleven of the sixteen operations, and this pins which. Reads run typed
    /// whatever the list says (`submit` never files a proposal for a READ), and no action is
    /// autonomous in Bash because no `ACTION_CEILING` kind has a `READ_CEILING` prefix.
    ///
    /// The second half measures the per-project case: the project list widens the BASH door by
    /// name, but `submit` (the typed door) reads `runtime.policy`, the machine default, because
    /// `POST /github/requests` carries no project. So the same eleven still disagree.
    ///
    /// **The second arm is a REMINDER, not a tripwire:** its closure hardcodes
    /// `widest.action_is_autonomous(...)` and never calls `submit`, so wiring `submit` to a project
    /// changes nothing here until that closure is edited.
    #[tokio::test]
    async fn the_map_names_an_operation_and_does_not_yet_make_the_two_doors_agree() {
        let widest = Policy::from_config(&crate::config::GithubConfig {
            enabled: true,
            autonomous_reads: READ_CEILING
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
            autonomous_actions: ACTION_CEILING
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
        });
        let operations = Op::all();

        let in_bash: Vec<&str> = operations
            .iter()
            .filter(|op| widest.read_is_autonomous(&gh_line(op)))
            .map(Op::kind)
            .collect();
        assert_eq!(
            in_bash,
            ["run_list", "run_status", "pr_list", "workflow_list"],
            "the Bash door is the four structural reads and nothing else"
        );

        // The typed door for the same sixteen, as `submit` decides it.
        let typed = |op: &Op| match op {
            Op::Read(_) => true,
            Op::Act(act) => widest.action_is_autonomous(act.kind()),
        };
        let disagreeing: Vec<&str> = operations
            .iter()
            .filter(|op| typed(op) != widest.read_is_autonomous(&gh_line(op)))
            .map(Op::kind)
            .collect();
        assert_eq!(
            disagreeing,
            [
                // Reads the ceiling refuses (stranger's words), and `run_logs`, admitted by prefix
                // but taken back by `--log`.
                "pr_view",
                "issue_view",
                "run_logs",
                "pr_diff",
                "pr_thread",
                "checks_for_ref",
                // Every action inside `ACTION_CEILING`: autonomous typed, never autonomous in Bash.
                "workflow_run",
                "run_rerun",
                "pr_create",
                "pr_comment",
                "issue_close",
            ],
            "eleven of sixteen, and `api_read` agrees only because both doors refuse it"
        );

        // The same square for a project that declared everything it MAY declare, over the widest
        // machine policy. Same eleven, because `for_project` reaches only the Bash door.
        let pool = test_pool().await;
        for kind in declarable_ops() {
            crate::project::policy::declare_github_op(&pool, "alpha", kind)
                .await
                .unwrap();
        }
        let declared = widest.for_project(&pool, "alpha").await;
        let typed_for_project = |op: &Op| match op {
            // **Change this line when `submit` learns which project it acts for:** `widest` is
            // deliberate because `submit` reads `runtime.policy`; swap it for `declared` then.
            Op::Read(_) => true,
            Op::Act(act) => widest.action_is_autonomous(act.kind()),
        };
        let still_disagreeing: Vec<&str> = operations
            .iter()
            .filter(|op| typed_for_project(op) != declared.read_is_autonomous(&gh_line(op)))
            .map(Op::kind)
            .collect();
        assert_eq!(
            still_disagreeing, disagreeing,
            "declaring everything a project may declare moves the Bash door and not the typed one"
        );
    }

    /// The pair that makes the map a map and not a prefix table, typed as a person would.
    #[test]
    fn one_subcommand_two_operations_and_a_flag_between_them() {
        assert_eq!(op_kind_of_gh_command("gh run view 123"), Some("run_status"));
        assert_eq!(
            op_kind_of_gh_command("gh run view --log 123"),
            Some("run_logs")
        );
        // The flag after the positional, where a person puts it.
        assert_eq!(
            op_kind_of_gh_command("gh run view 123 --log"),
            Some("run_logs")
        );
        // pflag's other spelling for a boolean, which `REFUSED_READ_FLAGS` also handles.
        assert_eq!(
            op_kind_of_gh_command("gh run view 123 --log=true"),
            Some("run_logs")
        );
        assert_eq!(op_kind_of_gh_command("gh pr view 7"), Some("pr_view"));
        assert_eq!(
            op_kind_of_gh_command("gh pr view --comments 7"),
            Some("pr_thread")
        );

        // A flag carrying a caller's value names nothing and takes nothing away, in either spelling.
        assert_eq!(
            op_kind_of_gh_command("gh run view -R owner/name 123"),
            Some("run_status")
        );
        assert_eq!(
            op_kind_of_gh_command("gh run view --repo=owner/name 123"),
            Some("run_status")
        );
        // Case-sensitive like `read_is_autonomous`: `gh` would not read `--LOG` as `--log`.
        assert_eq!(
            op_kind_of_gh_command("gh run view --LOG 123"),
            Some("run_status")
        );
        // Past the terminator it is a positional, not a flag.
        assert_eq!(
            op_kind_of_gh_command("gh run view -- 123"),
            Some("run_status")
        );
    }

    /// The map is an allowlist over a closed set; everything else is nameless, including the four
    /// reads `READ_CEILING`'s doc refuses by name.
    #[test]
    fn a_command_no_operation_builds_has_no_name() {
        for command in [
            "gh auth token",
            "gh auth status",
            "gh secret list",
            "gh variable list",
            "gh run download 1",
            // A whole-word compare.
            "gh run listen",
            "gh runlist",
            "gh",
            "git status",
            "",
        ] {
            assert_eq!(op_kind_of_gh_command(command), None, "{command:?}");
        }
    }

    /// **A flag that changes what comes back changes which operation it is.**
    ///
    /// No `ReadOp` builds `--log-failed`, so without the guard `gh run view --log-failed 1` would be
    /// named `run_status` (`ReadsOwn`, declarable) while returning a failed step's log, a stranger's
    /// words. The map reads `REFUSED_READ_FLAGS` (the flags that change the KIND of thing returned)
    /// instead of a second list, and answers `None`: a guess is worse than no answer for autonomy.
    #[test]
    fn a_flag_that_changes_what_comes_back_takes_the_name_away() {
        for command in [
            // The flag the guard exists for, in all three spellings.
            "gh run view --log-failed 1",
            "gh run view 1 --log-failed",
            "gh run view --log-failed=true 1",
            // The rest of the constant, on the prefixes the ceiling does admit.
            "gh run view --jq .jobs 1",
            "gh pr list --json body",
            "gh pr list --limit 1000",
            "gh pr list -L 1000",
            "gh pr list --search in:body secret",
            "gh pr list -t {{.body}}",
        ] {
            assert_eq!(op_kind_of_gh_command(command), None, "{command:?}");
        }

        // `--log` is on the constant too, but `run_logs` exists to carry it, so it is exempt.
        assert_eq!(
            op_kind_of_gh_command("gh run view --log 1"),
            Some("run_logs")
        );
        // `--comments` is not on the constant, so the other pair is untouched.
        assert_eq!(
            op_kind_of_gh_command("gh pr view --comments 7"),
            Some("pr_thread")
        );
        // A flag that only chooses WHICH takes nothing away; `-l` is `--label`, `-L` is `--limit`.
        for (command, kind) in [
            ("gh pr list --state open", "pr_list"),
            ("gh pr list --author octocat", "pr_list"),
            ("gh pr list -l bug", "pr_list"),
            ("gh run list --branch main", "run_list"),
        ] {
            assert_eq!(op_kind_of_gh_command(command), Some(kind), "{command:?}");
        }
    }

    /// Makes "the most switches accounted for" a safe tie-break: inside one subcommand no two
    /// operations carry the same number of switches.
    ///
    /// It rules out same-shape ties only. Forms whose subcommands differ in length (`gh api` beside
    /// `gh api graphql`) can both match and are skipped by the `continue`; the sort's first key is
    /// the subcommand length, so the more specific form wins.
    #[test]
    fn no_two_operations_wear_the_same_gh_form() {
        let forms = gh_forms();
        assert_eq!(forms.len(), Op::all().len(), "one form per operation");
        for (index, one) in forms.iter().enumerate() {
            for other in &forms[index + 1..] {
                if one.subcommand != other.subcommand {
                    continue;
                }
                assert_ne!(
                    one.switches.len(),
                    other.switches.len(),
                    "{} and {} share `gh {}` and nothing tells them apart",
                    one.kind,
                    other.kind,
                    one.subcommand.join(" ")
                );
            }
        }
    }

    /// A structural operation matching a ceiling prefix.
    #[test]
    fn workflow_list_is_a_structural_read_the_ceiling_already_admitted() {
        let op = ReadOp::WorkflowList { repo: repo() };
        assert_eq!(op.kind(), "workflow_list");
        assert_eq!(op.effect(), ToolEffect::ReadsOwn);
        assert_eq!(op.argv(), vec!["workflow", "list", "--repo=owner/name"]);

        // A typed operation reaches the prefix.
        assert!(READ_CEILING.contains(&"gh workflow list"));
        let policy = policy_from(Some("autonomous_reads:\n  - gh workflow list\n"));
        assert!(policy.read_is_autonomous(&format!("gh {}", op.argv().join(" "))));

        // And it is buildable from the flat parameters.
        assert_eq!(
            ReadOp::from_request(ReadRequest {
                operation: "workflow_list".to_owned(),
                repo: "owner/name".to_owned(),
                id: None,
            }),
            Ok(op)
        );
    }
}
