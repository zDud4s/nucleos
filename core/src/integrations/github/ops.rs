//! GitHub operation types, requests, validation and argv construction.

use super::*;

/// A read of GitHub. Never acts, whatever the arguments say.
///
/// The effect is per operation, not per type: some reads return prose somebody wrote, some
/// structure. See `effect()`; `mcp_tools::effect_of_call` consults it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ReadOp {
    RunList {
        repo: Repo,
    },
    RunStatus {
        repo: Repo,
        id: RunId,
    },
    PrList {
        repo: Repo,
    },
    /// `gh workflow list`.
    WorkflowList {
        repo: Repo,
    },
    /// The body of a PR — text somebody wrote, so `ReadsUntrusted`.
    PrView {
        repo: Repo,
        number: PrNumber,
    },
    IssueView {
        repo: Repo,
        number: IssueNumber,
    },
    RunLogs {
        repo: Repo,
        id: RunId,
    },
    /// The patch a pull request proposes, as `gh pr diff` gives it: every changed line, written by
    /// whoever opened the pull request, which anyone with a GitHub account may do.
    ///
    /// Unbounded attacker-authored text, clipped to the LAST 256 KiB by `clip`, so a hostile pull
    /// request can put its payload at the tail. The kind string is the caller's whole interface, so
    /// the name must not under-describe this injection channel (hence not `pr_files`).
    PrDiff {
        repo: Repo,
        number: PrNumber,
    },
    /// The comment thread on a pull request. `PrView` returns the description its author wrote; this
    /// returns everything everybody else wrote underneath it, a wider door into the turn.
    ///
    /// Named `pr_thread`, not `pr_comments`: the `github-ops` refusal lists declarable kinds, and a
    /// near-miss on `pr_comment` (which POSTS under the owner's name) would nudge across the
    /// read/act partition.
    PrThread {
        repo: Repo,
        number: PrNumber,
    },
    /// The checks reported against a ref, as `gh pr checks` gives them: a name, a state and a link
    /// per check.
    ///
    /// The ref is a `Branch`, the same type `ActOp::WorkflowRun` uses, so the guard cannot diverge.
    ChecksForRef {
        repo: Repo,
        r#ref: Branch,
    },
}

/// An operation that changes something on GitHub's servers.
///
/// Every variant is `Acts` by definition. `github_act` takes this type and nothing else, so the
/// barrier meets it by name on both the local and the cloud path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ActOp {
    WorkflowRun {
        repo: Repo,
        workflow: WorkflowName,
        r#ref: Branch,
    },
    RunRerun {
        repo: Repo,
        id: RunId,
    },
    PrCreate {
        repo: Repo,
        title: Title,
        body: Body,
        base: Branch,
        head: Branch,
    },
    PrComment {
        repo: Repo,
        number: PrNumber,
        body: Body,
    },
    IssueClose {
        repo: Repo,
        number: IssueNumber,
    },
    /// `gh api`. It exists because the capability is total; it is **never autonomous**, and
    /// `ACTION_CEILING` does not contain it, so not even the owner's file can turn it on.
    ///
    /// `Vec<String>` and not a line: see the module doc.
    ///
    /// Every caller argument lands after the `--` terminator, so `gh api` gets a path and
    /// positionals and no flags: `-X DELETE` arrives as two positionals and selects no method. No
    /// caller value may ever act as a flag; whoever wants a verb needs a typed variant.
    ///
    /// A read, yet an `ActOp`: the partition is about what the núcleo can VOUCH for, and `ReadOp` is
    /// the closed set whose every argv this module built. An arbitrary REST path is not in it, so it
    /// stays `Acts` (approval-bearing, refused after untrusted text) even though it is a GET.
    ApiRead {
        args: Vec<String>,
    },
}

/// The union `execute` consumes.
///
/// Untagged because both halves are already internally tagged on `op` and their kinds are disjoint
/// — `read_ops_and_act_ops_partition_op` is what keeps that true.
///
/// A caller below the tool boundary inherits no type protection from the partition: `execute`
/// takes this union, so any other caller must justify its own authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Op {
    Read(ReadOp),
    Act(ActOp),
}

impl ReadOp {
    pub fn kind(&self) -> &'static str {
        match self {
            ReadOp::RunList { .. } => "run_list",
            ReadOp::RunStatus { .. } => "run_status",
            ReadOp::PrList { .. } => "pr_list",
            ReadOp::WorkflowList { .. } => "workflow_list",
            ReadOp::PrView { .. } => "pr_view",
            ReadOp::IssueView { .. } => "issue_view",
            ReadOp::RunLogs { .. } => "run_logs",
            ReadOp::PrDiff { .. } => "pr_diff",
            ReadOp::PrThread { .. } => "pr_thread",
            ReadOp::ChecksForRef { .. } => "checks_for_ref",
        }
    }

    /// What reading this does to the turn.
    ///
    /// Structure (a status, a list of workflow names) is `ReadsOwn`. Prose somebody wrote is
    /// `ReadsUntrusted` and burns the turn's right to act. Grade a new variant against the first
    /// comment in the body, not this shorthand.
    pub fn effect(&self) -> ToolEffect {
        match self {
            // `ReadsOwn` does NOT mean "no stranger wrote any of this": `gh pr list` returns titles,
            // logins and branch names chosen by anyone, and `gh run list`/`view` show a run's
            // display title, which for a `pull_request` run IS the PR title.
            //
            // What separates the arms is how much stranger text can arrive and in what shape.
            // `ReadsOwn` is a narrow tolerance: only short fixed-shape fields (one title, login or
            // branch per row) in a listing `gh` caps at thirty rows and `REFUSED_READ_FLAGS` will
            // not let a caller raise; that cap is half of the grading. `WorkflowList` has no
            // tolerance to spend: workflow files are committer-authored outright.
            ReadOp::RunList { .. }
            | ReadOp::RunStatus { .. }
            | ReadOp::PrList { .. }
            | ReadOp::WorkflowList { .. } => ToolEffect::ReadsOwn,
            // The arm below has no such tolerance: a stranger authors the output WHOLE at an
            // unbounded length (a patch, a thread, a check's summary), with no fixed-shape field or
            // row cap to lean on.
            //
            // `ChecksForRef` looks structural and is not: a check's name, summary and details URL
            // are free text written by whatever produced the check (any GitHub App with
            // `checks:write`, any workflow on a same-repo PR branch). The states are GitHub's; the
            // prose beside them is not.
            //
            // The cost: the turn is latched. The answer is fenced by `fence_untrusted` and
            // `permitted_after_untrusted` refuses every `Acts` tool for the rest of the turn
            // (`github_act` included, local and cloud), so a run that reads the diff cannot then
            // comment on the PR.
            ReadOp::PrView { .. }
            | ReadOp::IssueView { .. }
            | ReadOp::RunLogs { .. }
            | ReadOp::PrDiff { .. }
            | ReadOp::PrThread { .. }
            | ReadOp::ChecksForRef { .. } => ToolEffect::ReadsUntrusted,
        }
    }

    pub fn argv(&self) -> Vec<String> {
        match self {
            ReadOp::RunList { repo } => argv(&["run", "list"], [repo_flag(repo)], &[]),
            ReadOp::RunStatus { repo, id } => {
                argv(&["run", "view"], [repo_flag(repo)], &[id.as_str()])
            }
            ReadOp::PrList { repo } => argv(&["pr", "list"], [repo_flag(repo)], &[]),
            ReadOp::WorkflowList { repo } => argv(&["workflow", "list"], [repo_flag(repo)], &[]),
            ReadOp::PrView { repo, number } => {
                argv(&["pr", "view"], [repo_flag(repo)], &[number.as_str()])
            }
            ReadOp::IssueView { repo, number } => {
                argv(&["issue", "view"], [repo_flag(repo)], &[number.as_str()])
            }
            ReadOp::RunLogs { repo, id } => argv(
                &["run", "view"],
                [repo_flag(repo), "--log".to_owned()],
                &[id.as_str()],
            ),
            ReadOp::PrDiff { repo, number } => {
                argv(&["pr", "diff"], [repo_flag(repo)], &[number.as_str()])
            }
            // `--comments` is a boolean this module writes, like `--log` above: it carries no caller
            // value, so it may be a bare flag ahead of the terminator.
            ReadOp::PrThread { repo, number } => argv(
                &["pr", "view"],
                [repo_flag(repo), "--comments".to_owned()],
                &[number.as_str()],
            ),
            ReadOp::ChecksForRef { repo, r#ref } => {
                argv(&["pr", "checks"], [repo_flag(repo)], &[r#ref.as_str()])
            }
        }
    }

    /// One instance of every variant, for the tests that hold this enum to the tables around it.
    ///
    /// A function, not a `const`: the variants carry `String`s, which the compiler will not promote
    /// to `'static`. The exhaustive `match` below stops compiling when a variant is added, which
    /// prompts the author to extend the list.
    pub fn all() -> Vec<Self> {
        let repo = Repo::new("owner/name").expect("the sample repository is valid");
        let every = vec![
            ReadOp::RunList { repo: repo.clone() },
            ReadOp::RunStatus {
                repo: repo.clone(),
                id: RunId::new("1").expect("the sample run id is valid"),
            },
            ReadOp::PrList { repo: repo.clone() },
            ReadOp::WorkflowList { repo: repo.clone() },
            ReadOp::PrView {
                repo: repo.clone(),
                number: PrNumber::new("1").expect("the sample pr number is valid"),
            },
            ReadOp::IssueView {
                repo: repo.clone(),
                number: IssueNumber::new("1").expect("the sample issue number is valid"),
            },
            ReadOp::RunLogs {
                repo: repo.clone(),
                id: RunId::new("1").expect("the sample run id is valid"),
            },
            ReadOp::PrDiff {
                repo: repo.clone(),
                number: PrNumber::new("1").expect("the sample pr number is valid"),
            },
            ReadOp::PrThread {
                repo: repo.clone(),
                number: PrNumber::new("1").expect("the sample pr number is valid"),
            },
            ReadOp::ChecksForRef {
                repo,
                r#ref: Branch::new("main").expect("the sample ref is valid"),
            },
        ];
        for operation in &every {
            match operation {
                ReadOp::RunList { .. }
                | ReadOp::RunStatus { .. }
                | ReadOp::PrList { .. }
                | ReadOp::WorkflowList { .. }
                | ReadOp::PrView { .. }
                | ReadOp::IssueView { .. }
                | ReadOp::RunLogs { .. }
                | ReadOp::PrDiff { .. }
                | ReadOp::PrThread { .. }
                | ReadOp::ChecksForRef { .. } => {}
            }
        }
        every
    }
}

impl ActOp {
    pub fn kind(&self) -> &'static str {
        match self {
            ActOp::WorkflowRun { .. } => "workflow_run",
            ActOp::RunRerun { .. } => "run_rerun",
            ActOp::PrCreate { .. } => "pr_create",
            ActOp::PrComment { .. } => "pr_comment",
            ActOp::IssueClose { .. } => "issue_close",
            ActOp::ApiRead { .. } => "api_read",
        }
    }

    /// Always `Acts`: a variant here can never be graded down past the untrusted barrier.
    ///
    /// Not called in production (the barrier reads `github_act` by NAME in `TOOL_EFFECTS`); it lets
    /// `every_operation_declares_an_effect` hold the enum to that claim.
    pub fn effect(&self) -> ToolEffect {
        ToolEffect::Acts
    }

    /// The repository this touches, for the sentence a person reads before approving.
    ///
    /// `None` for `ApiRead`: `gh api` names a REST path, which is not a repository.
    pub fn repo(&self) -> Option<&Repo> {
        match self {
            ActOp::WorkflowRun { repo, .. }
            | ActOp::RunRerun { repo, .. }
            | ActOp::PrCreate { repo, .. }
            | ActOp::PrComment { repo, .. }
            | ActOp::IssueClose { repo, .. } => Some(repo),
            ActOp::ApiRead { .. } => None,
        }
    }

    /// One line naming what is being asked for, which the approvals list renders.
    pub fn describe(&self) -> String {
        match self.repo() {
            Some(repo) => format!(
                "a run asked GitHub for {} on {}",
                self.kind(),
                repo.as_str()
            ),
            None => format!("a run asked GitHub for {}", self.kind()),
        }
    }

    pub fn argv(&self) -> Vec<String> {
        match self {
            // The workflow name goes AFTER `--`, so `--ref` must use the `--flag=value` spelling ahead of it.
            ActOp::WorkflowRun {
                repo,
                workflow,
                r#ref,
            } => argv(
                &["workflow", "run"],
                [repo_flag(repo), format!("--ref={}", r#ref.as_str())],
                &[workflow.as_str()],
            ),
            ActOp::RunRerun { repo, id } => {
                argv(&["run", "rerun"], [repo_flag(repo)], &[id.as_str()])
            }
            // No positional at all, so no terminator: every caller value is inside a `--flag=value`,
            // where pflag reads the whole remainder as the value and it cannot become an option.
            ActOp::PrCreate {
                repo,
                title,
                body,
                base,
                head,
            } => argv(
                &["pr", "create"],
                [
                    repo_flag(repo),
                    format!("--title={}", title.as_str()),
                    format!("--body={}", body.as_str()),
                    format!("--base={}", base.as_str()),
                    format!("--head={}", head.as_str()),
                ],
                &[],
            ),
            ActOp::PrComment { repo, number, body } => argv(
                &["pr", "comment"],
                [repo_flag(repo), format!("--body={}", body.as_str())],
                &[number.as_str()],
            ),
            ActOp::IssueClose { repo, number } => {
                argv(&["issue", "close"], [repo_flag(repo)], &[number.as_str()])
            }
            ActOp::ApiRead { args } => {
                let mut built = vec!["api".to_owned(), "--".to_owned()];
                built.extend(args.iter().cloned());
                built
            }
        }
    }

    /// One instance of every variant. Same shape and same reasoning as `ReadOp::all`.
    pub fn all() -> Vec<Self> {
        let repo = Repo::new("owner/name").expect("the sample repository is valid");
        let branch = Branch::new("main").expect("the sample branch is valid");
        let body = Body::new("body").expect("the sample body is valid");
        let every = vec![
            ActOp::WorkflowRun {
                repo: repo.clone(),
                workflow: WorkflowName::new("ci.yml").expect("the sample workflow is valid"),
                r#ref: branch.clone(),
            },
            ActOp::RunRerun {
                repo: repo.clone(),
                id: RunId::new("1").expect("the sample run id is valid"),
            },
            ActOp::PrCreate {
                repo: repo.clone(),
                title: Title::new("title").expect("the sample title is valid"),
                body: body.clone(),
                base: branch.clone(),
                head: branch,
            },
            ActOp::PrComment {
                repo: repo.clone(),
                number: PrNumber::new("1").expect("the sample pr number is valid"),
                body,
            },
            ActOp::IssueClose {
                repo,
                number: IssueNumber::new("1").expect("the sample issue number is valid"),
            },
            ActOp::ApiRead { args: Vec::new() },
        ];
        for operation in &every {
            match operation {
                ActOp::WorkflowRun { .. }
                | ActOp::RunRerun { .. }
                | ActOp::PrCreate { .. }
                | ActOp::PrComment { .. }
                | ActOp::IssueClose { .. }
                | ActOp::ApiRead { .. } => {}
            }
        }
        every
    }
}

impl Op {
    pub fn kind(&self) -> &'static str {
        match self {
            Op::Read(operation) => operation.kind(),
            Op::Act(operation) => operation.kind(),
        }
    }

    // Deliberately NO `Op::effect()`: the barrier asks `tool_effect` BY NAME and `effect_of_call`
    // per call, so a union accessor would answer neither.

    pub fn argv(&self) -> Vec<String> {
        match self {
            Op::Read(operation) => operation.argv(),
            Op::Act(operation) => operation.argv(),
        }
    }

    /// Every operation, as one list of names. `gh_forms` derives the map from this, and the
    /// partition test holds the two halves apart with it.
    pub fn all() -> Vec<Self> {
        ReadOp::all()
            .into_iter()
            .map(Op::Read)
            .chain(ActOp::all().into_iter().map(Op::Act))
            .collect()
    }
}

/// The flat parameters a `github_read` tool call carries.
///
/// Flat rather than the tagged union `ReadOp` serialises to, because the caller is a model reading
/// a tool description. A convenience, never a boundary: `Repo::new` still decides.
#[derive(Debug, Clone, Default)]
pub struct ReadRequest {
    pub operation: String,
    pub repo: String,
    /// A run id for `run_status`/`run_logs`, a PR number for `pr_view`/`pr_diff`/`pr_thread`, an
    /// issue number for `issue_view`, a REF for `checks_for_ref`, nothing for the listings. One
    /// field so the model has a single thing to fill in.
    pub id: Option<String>,
}

/// The flat parameters a `github_act` call carries.
#[derive(Debug, Clone, Default)]
pub struct ActRequest {
    pub operation: String,
    pub repo: Option<String>,
    pub id: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub workflow: Option<String>,
    pub git_ref: Option<String>,
    pub args: Option<Vec<String>>,
}

/// PURE: names the field a caller left out, in the words the caller used for it.
pub(super) fn required(
    value: Option<String>,
    operation: &str,
    field: &str,
) -> Result<String, String> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{operation} needs a {field}"))
}

impl ReadOp {
    /// Builds a read from the flat parameters, or says exactly which field is wrong.
    ///
    /// An unknown operation is refused differently from a missing field, so the caller knows what to fix.
    pub fn from_request(request: ReadRequest) -> Result<Self, String> {
        let ReadRequest {
            operation,
            repo,
            id,
        } = request;
        let operation = operation.trim().to_ascii_lowercase();
        let repo = Repo::new(&repo)?;
        match operation.as_str() {
            "run_list" => Ok(ReadOp::RunList { repo }),
            "pr_list" => Ok(ReadOp::PrList { repo }),
            "workflow_list" => Ok(ReadOp::WorkflowList { repo }),
            "run_status" => Ok(ReadOp::RunStatus {
                repo,
                id: RunId::new(&required(id, "run_status", "run id")?)?,
            }),
            "run_logs" => Ok(ReadOp::RunLogs {
                repo,
                id: RunId::new(&required(id, "run_logs", "run id")?)?,
            }),
            "pr_view" => Ok(ReadOp::PrView {
                repo,
                number: PrNumber::new(&required(id, "pr_view", "pull request number")?)?,
            }),
            "issue_view" => Ok(ReadOp::IssueView {
                repo,
                number: IssueNumber::new(&required(id, "issue_view", "issue number")?)?,
            }),
            "pr_diff" => Ok(ReadOp::PrDiff {
                repo,
                number: PrNumber::new(&required(id, "pr_diff", "pull request number")?)?,
            }),
            "pr_thread" => Ok(ReadOp::PrThread {
                repo,
                number: PrNumber::new(&required(id, "pr_thread", "pull request number")?)?,
            }),
            // The one operation whose `id` is not a number; the field stays `id` to keep one thing to fill in.
            "checks_for_ref" => Ok(ReadOp::ChecksForRef {
                repo,
                r#ref: Branch::new(&required(id, "checks_for_ref", "ref")?)?,
            }),
            // Acting operations are named here, not left to the unknown arm: the caller asked the
            // wrong tool and should be told so, not that it misspelled something.
            other if ActOp::all().iter().any(|op| op.kind() == other) => Err(format!(
                "{other} acts, so it belongs to github_act and not to github_read"
            )),
            other => Err(format!("unknown read operation: {other}")),
        }
    }

    /// The effect of a read named only by its `kind()`, for `mcp_tools::effect_of_call`.
    ///
    /// Derived from `all()` so it cannot drift from `effect()`. `None` (unknown operation) is turned
    /// into `ReadsUntrusted` by the caller.
    pub fn effect_of_kind(kind: &str) -> Option<ToolEffect> {
        ReadOp::all()
            .into_iter()
            .find(|op| op.kind() == kind)
            .map(|op| op.effect())
    }
}

impl ActOp {
    /// Builds an action from the flat parameters. Same refusal discipline as its reading sibling.
    pub fn from_request(request: ActRequest) -> Result<Self, String> {
        let ActRequest {
            operation,
            repo,
            id,
            title,
            body,
            base,
            head,
            workflow,
            git_ref,
            args,
        } = request;
        let operation = operation.trim().to_ascii_lowercase();
        // `api_read` is settled before the repository: it names none.
        if operation == "api_read" {
            let args = args.unwrap_or_default();
            if args.is_empty() {
                return Err("api_read needs at least an endpoint in args".to_owned());
            }
            return Ok(ActOp::ApiRead { args });
        }
        let repo = Repo::new(&required(repo, &operation, "repository")?)?;
        match operation.as_str() {
            "workflow_run" => Ok(ActOp::WorkflowRun {
                repo,
                workflow: WorkflowName::new(&required(workflow, "workflow_run", "workflow")?)?,
                r#ref: Branch::new(&required(git_ref, "workflow_run", "ref")?)?,
            }),
            "run_rerun" => Ok(ActOp::RunRerun {
                repo,
                id: RunId::new(&required(id, "run_rerun", "run id")?)?,
            }),
            "pr_create" => Ok(ActOp::PrCreate {
                repo,
                title: Title::new(&required(title, "pr_create", "title")?)?,
                body: Body::new(&required(body, "pr_create", "body")?)?,
                base: Branch::new(&required(base, "pr_create", "base branch")?)?,
                head: Branch::new(&required(head, "pr_create", "head branch")?)?,
            }),
            "pr_comment" => Ok(ActOp::PrComment {
                repo,
                number: PrNumber::new(&required(id, "pr_comment", "pull request number")?)?,
                body: Body::new(&required(body, "pr_comment", "body")?)?,
            }),
            "issue_close" => Ok(ActOp::IssueClose {
                repo,
                number: IssueNumber::new(&required(id, "issue_close", "issue number")?)?,
            }),
            other if ReadOp::all().iter().any(|op| op.kind() == other) => Err(format!(
                "{other} only reads, so it belongs to github_read and not to github_act"
            )),
            other => Err(format!("unknown operation: {other}")),
        }
    }
}

/// PURE: assembles a `gh` argv out of three parts that are each safe for a different reason.
///
/// `subcommand` is ours and is literal. `flags` are ours too, and every caller value inside one is
/// in the `--flag=value` spelling, where pflag reads the rest of the token as the value. `trailing`
/// is caller-chosen and positional, so it goes after `--`.
///
/// The terminator is `--`, not git's `--end-of-options`: `gh` is Cobra/pflag, and git's spelling
/// would be passed to the subcommand as one more literal argument.
pub(super) fn argv<const F: usize>(
    subcommand: &[&str],
    flags: [String; F],
    trailing: &[&str],
) -> Vec<String> {
    let mut built: Vec<String> = subcommand.iter().map(|part| (*part).to_owned()).collect();
    built.extend(flags);
    if !trailing.is_empty() {
        built.push("--".to_owned());
        built.extend(trailing.iter().map(|part| (*part).to_owned()));
    }
    built
}

pub(super) fn repo_flag(repo: &Repo) -> String {
    format!("--repo={}", repo.as_str())
}

/// PURE: the whole argv rule for the names that reach a command line as positional words.
///
/// A function shared by two types, since a repository and a branch answer to different
/// authorities and need not stay checked identically.
pub(super) fn argv_safe(value: &str, what: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("a {what} may not be empty"));
    }
    if value.starts_with('-') {
        return Err(format!("a {what} may not start with '-': {value}"));
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!(
            "a {what} may not contain whitespace or control characters: {value}"
        ));
    }
    Ok(value.to_owned())
}

/// PURE: the rule for the identifiers GitHub numbers.
///
/// Digits only, stricter than "not a flag": a non-numeric id would fail anyway, and refusing it
/// here names the problem.
pub(super) fn numeric(value: &str, what: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("a {what} may not be empty"));
    }
    if !value.chars().all(|character| character.is_ascii_digit()) {
        return Err(format!("a {what} must be a number: {value}"));
    }
    Ok(value.to_owned())
}

/// PURE: one line of text a person reads, with a ceiling GitHub also enforces.
///
/// Refused here rather than by the API, so the refusal names the field instead of a bare 422.
pub(super) fn single_line(value: &str, what: &str, ceiling: usize) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("a {what} may not be empty"));
    }
    if value.chars().any(|character| character.is_control()) {
        return Err(format!("a {what} may not contain control characters"));
    }
    if value.chars().count() > ceiling {
        return Err(format!(
            "a {what} may not be longer than {ceiling} characters"
        ));
    }
    Ok(value.to_owned())
}
