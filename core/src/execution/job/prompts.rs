//! The prompts each node kind is given: spec, plan, replan, implement and review.

use super::*;

/// What the nodes that only LOOK are told about how to look: `Read`, `Grep` and `Glob` run without
/// asking, where a shell loop or pipeline is not recognised by the classifier and stops the node.
pub(super) const LOOK_WITH_THE_READING_TOOLS: &str = "You are running unattended, so anything that needs a person is not answered — it ends this \
     node. Look with Read, Grep and Glob rather than with shell loops or pipelines: they need \
     nobody, and they are what this node has.";

/// What every planning node is told about who owns the history. Stated as what happens, not as a
/// prohibition: an item that commits by hand stalls on an approval nobody will give, and the job's own
/// checkpoint already commits after each green gate.
pub(super) const HISTORY_IS_THE_JOBS: &str = "The job commits the tree itself once an item's gate agrees, so no \
     item should ask anyone to commit, stage or branch — that work is already done for you, and an \
     item that asks for it is skipped rather than done.";

/// The prompt the spec node is given. The node exists because a plan is a QUEUE handed out one item
/// at a time, so a misreading of a vague request is inherited by every item. It is told to keep a
/// precise request short.
pub fn spec_prompt(task: &str, artifacts: &str) -> String {
    format!(
        "You are the SPEC node of an autonomous job. Nothing has been planned yet and no work has \
         started.\n\n\
         The job was asked for in one sentence, at the bottom, and that sentence is everything \
         anybody wrote down. Read the project first — the working tree is the project — and then \
         write down what you understood, so that every node after you works from a considered \
         document instead of from a sentence each of them interprets alone.\n\n\
         {LOOK_WITH_THE_READING_TOOLS}\n\n\
         Write it to {artifacts}/{SPEC_FILE} and change nothing else. Cover, in this order:\n\n\
         - What is being asked, in your own words, including what was implied rather than said.\n\
         - What it touches: the files, modules or surfaces you expect to be involved, and how you \
         know — you have just read the project, so say what you saw rather than what you assume.\n\
         - Done means: what has to be true for this to be finished, written so somebody else could \
         check it without asking you.\n\
         - Not this: what a reasonable reader might think is included and is not. This section is \
         worth more than the other four, because it is the only one that stops the work growing.\n\
         - Decided for you: every question the request did not answer, the answer you chose, and \
         why. Somebody will read this to disagree with you, and that is what it is for.\n\n\
         Do not begin any of the work, and do not write a plan or a list of tasks — the node after \
         you does that, and it reads this file. If the request is already precise, say so and keep \
         this short: a spec that pads a clear request is worse than no spec at all.\n\n\
         The task:\n\n{task}"
    )
}

/// The prompt the plan node is given. The file is the only thing read, never stdout, so a stream
/// truncated mid-write cannot parse into a plausible short queue. The spec is named only when it
/// exists: a node sent to a missing file spends a turn finding out.
pub fn plan_prompt(
    task: &str,
    max_items: usize,
    artifacts: &str,
    graph: Option<&Graph>,
    spec: bool,
) -> String {
    let brief = if spec {
        format!(
            "A spec node has already read the project and written down what it understood, in \
             {artifacts}/{SPEC_FILE}. Read that first and plan from it. The task at the bottom is \
             the sentence it was written from, kept here so you can see what was actually asked; \
             where the two differ, the spec is the considered reading — but its `Decided for you` \
             section is decisions it took on somebody's behalf, not instructions from them.\n\n"
        )
    } else {
        String::new()
    };
    let Some(graph) = graph else {
        return format!(
            "{brief}You are the PLAN node of an autonomous job. Break the task below into at most \
             {max_items} items that can be done one after another, in order, in the same working \
             tree. Prefer fewer, larger items to more, smaller ones.\n\n\
             {HISTORY_IS_THE_JOBS}\n\n\
             Write them to {artifacts}/plan.json and change nothing else:\n\n\
             {{\"items\": [{{\"description\": \"...\", \"files\": [\"path\", \"...\"]}}]}}\n\n\
             \"files\" is optional and best-effort — name the files you expect the item to touch \
             if you know them, and omit the field if you do not. A wrong guess costs more than no \
             guess.\n\n\
             That file is the only thing that is read; anything you print is discarded. If there is \
             no work to do, write {{\"items\": []}} — an empty queue is a legitimate answer and \
             is not a failure. Do not begin any of the work yourself.\n\n\
             The task:\n\n{task}"
        );
    };
    format!(
        "{brief}You are the PLAN node of an autonomous job that a TEAM will carry out. Break the task \
         below into at most {max_items} items. Items that do not depend on each other are worked on \
         AT THE SAME TIME, each in a working tree of its own, so how you split the work decides how \
         much of it can happen at once.\n\n\
         {HISTORY_IS_THE_JOBS}\n\n\
         Write them to {artifacts}/plan.json and change nothing else:\n\n\
         {{\"items\": [{{\"description\": \"...\", \"files\": [\"path\"], \"depends_on\": [], \
         \"agent_id\": \"...\"}}]}}\n\n\
         ALL THREE keys are required on every item, and leaving one out refuses the whole plan.\n\n\
         \"agent_id\": who does the item. {roster} Choose by what each one is for; one of them may \
         take several items, and an item may go to whoever fits it best.\n\n\
         \"files\": every file you expect the item to touch. This is what tells two items apart \
         before either has run — two items naming the same file are never started together. Name \
         too few and their edits collide; name the whole repository and nothing ever runs beside \
         anything.\n\n\
         \"depends_on\": the ordinals of the items this one may not start before, or [] if there \
         are none. Ordinals are counted across the whole job, and THIS ROUND'S ITEMS ARE NUMBERED \
         FROM {first}: the first item you list is ordinal {first}, the second is {second}, and so \
         on. A dependency must point at an EARLIER ordinal than the item naming it — list each \
         item after everything it needs. A plan that points forwards, or in a circle, is refused.\n\n\
         Registry files that many items would touch — a lock file, a module list, a migrations \
         directory — belong in the \"files\" of every item that will edit one. Two items that \
         both add a migration do not conflict in git and break the build together.\n\n\
         That file is the only thing that is read; anything you print is discarded. If there is no \
         work to do, write {{\"items\": []}} — an empty queue is a legitimate answer and is not a \
         failure. Do not begin any of the work yourself.\n\n\
         The task:\n\n{task}",
        roster = graph.introduce(),
        first = graph.first_ordinal,
        second = graph.first_ordinal + 1,
    )
}

/// The prompt the replan node is given at the end of a round.
///
/// It is given the archives of earlier rounds, without which it reproposes round 1 and the "dried up"
/// brake never fires. It is told to prefer `done`: running out of rounds costs a full round to discover.
pub struct Unfinished {
    pub ordinal: usize,
    pub description: String,
    /// The tail of what the gate printed rejecting this item, or `None` when nothing gated it.
    pub gate_output: Option<String>,
}

pub fn replan_prompt(
    task: &str,
    round: i64,
    archives: &[String],
    artifacts: &str,
    graph: Option<&Graph>,
    unfinished: &[Unfinished],
) -> String {
    // "Do not repropose any of it" is qualified when something broke. Unqualified it is right about work that LANDED — reproposing a green item wastes
    // a round redoing it. Aimed at an item the gate rejected it is exactly backwards: that item is
    // the one thing the round did not achieve, and the sentence tells the node to leave it alone.
    let leave_alone = if unfinished.is_empty() {
        " Do not repropose any of it."
    } else {
        " Do not repropose the parts of it that LANDED. What did not is listed below, and \
         reproposing that — differently — is the point of this round."
    };
    let history = if archives.is_empty() {
        // Reachable when the archive copy failed, and the honest thing to say is that it is missing.
        // Claiming a file that is not there sends the node looking, and what it finds is nothing.
        "The earlier rounds' plans could not be recovered, so judge from the working tree and its \
         git history alone."
            .to_owned()
    } else {
        format!(
            "What the earlier rounds already tried is in {}.{leave_alone}",
            archives.join(", ")
        )
    };
    // Named, with the gate's own words where a gate spoke. `implement_prompt` already carries the
    // gate output into a RETRY of the same item, because no node ever sees another's
    // session, so a node that cannot see what it broke spends a whole run rediscovering what the gate
    // already printed. The tree is no answer: a red item was reverted, so the branch shows the work as
    // never done.
    let broke = if unfinished.is_empty() {
        String::new()
    } else {
        // Which items get to spend [`REPLAN_GATE_BUDGET`], decided before anything is written. Spent
        // NEWEST-FIRST (the freshest failure is the one this round answers) and rendered oldest-first.
        let mut budget = REPLAN_GATE_BUDGET;
        let mut shown = vec![false; unfinished.len()];
        for (index, item) in unfinished.iter().enumerate().rev() {
            let Some(output) = &item.gate_output else {
                continue;
            };
            // All or nothing per item: half a gate's tail is half a stack trace, and the half that
            // survives a budget cut is the earlier half — the summary line a node needs is the part
            // that would be dropped. An item that does not fit keeps its place in the list and
            // says what it is missing; the walk continues past it so a shorter older failure can still fit.
            if output.len() <= budget {
                budget -= output.len();
                shown[index] = true;
            }
        }
        let mut lines = String::from(
            "\n\nWhat the last round could not finish, and what is known about why:\n\n",
        );
        for (index, item) in unfinished.iter().enumerate() {
            lines.push_str(&format!(
                "- item {}: {}\n",
                item.ordinal + 1,
                item.description
            ));
            match &item.gate_output {
                Some(output) if shown[index] => {
                    lines.push_str(&format!("  the gate said:\n{output}\n"))
                }
                Some(output) => lines.push_str(&format!(
                    "  the gate said {} bytes, not shown: this prompt carries at most {} bytes of \
                     gate output and newer failures took it. The item is listed because it still \
                     decides how the job ends; read the gate's words from this item's own run if \
                     you take it over.\n",
                    output.len(),
                    REPLAN_GATE_BUDGET
                )),
                None => lines.push_str(
                    "  its node ended before any gate looked at it, so nothing measured this one.\n",
                ),
            }
        }
        lines.push_str(
            "\nAn item of yours that takes one of these over says so with \"replaces\": [N], N \
             being the number it has above. The job then judges it by that item instead of by the \
             old failure. Leave \"replaces\" out for new work; a failure nothing takes over still \
             decides how the job ends.\n",
        );
        lines
    };
    let replaces_key = if unfinished.is_empty() {
        ""
    } else {
        ", \"replaces\": []"
    };
    // The graph rules are repeated here word for word rather than referred to, and the reason is
    // that the node reading them is not the node that read them before. A replan writes items into
    // the SAME queue, numbered from wherever that queue left off, so a `depends_on` written to mean
    // "the first item I just listed" names a finished item of round 1 and the plan is refused.
    let (shape, rules) = match graph {
        Some(graph) => (
            ", \"files\": [\"path\"], \"depends_on\": [], \"agent_id\": \"...\"",
            format!(
                "All three extra keys are required on every item you list, and leaving one out \
                 refuses the whole plan. \"files\" is every file you expect the item to touch, and \
                 it is what tells two items apart before either has run. \"depends_on\" is the \
                 ordinals this item may not start before, or [] if there are none — counted across \
                 the WHOLE job, so the items you list now are numbered from {}, and a dependency \
                 must point at an EARLIER ordinal than the item naming it. \"agent_id\" is who \
                 does the item.\n\n\
                 {}\n",
                graph.first_ordinal,
                graph.introduce()
            ),
        ),
        None => ("", String::new()),
    };
    format!(
        "You are the REPLAN node of an autonomous job, at the end of round {round}. The working tree \
         holds everything the job has done so far.\n\n\
         {history}{broke}\n\n\
         Decide whether the task below is finished. Write ONE of these to {artifacts}/plan.json and \
         change nothing else:\n\n\
         {{\"done\": true, \"why\": \"...\"}}\n\
         {{\"items\": [{{\"description\": \"...\"{shape}{replaces_key}}}]}}\n\n\
         {rules}\
         That file is the only thing that is read; anything you print is discarded. Prefer \
         {{\"done\": true}} when the task is met — saying so ends the job in one node, where \
         leaving it to run out of rounds costs a full round of work to discover the same thing. Do \
         not begin any of the work yourself.\n\n\
         {HISTORY_IS_THE_JOBS}\n\n\
         {LOOK_WITH_THE_READING_TOOLS}\n\n\
         The task:\n\n{task}"
    )
}

/// The prompt one implement node is given: the item and the queue, never how an earlier node reasoned.
///
/// `files`, `gate_output` (the tail of what the gate printed for a PREVIOUS attempt) and `persona` are
/// appended or prepended only when present, so a job without them gets the same prompt as ever.
/// `gate_output` is what makes a retry a retry, since no node sees another's session.
pub fn implement_prompt(
    description: &str,
    ordinal: usize,
    total: usize,
    artifacts: &str,
    files: &[String],
    gate_output: Option<&str>,
    persona: Option<&str>,
) -> String {
    // Prepended and not woven in, so a job with no team is handed the brief it has always been
    // handed, byte for byte. It goes FIRST because it is who is reading, and everything after it is
    // what they are reading about — the order `team.rs`'s `specialist_prompt` already uses.
    let mut prompt = persona.unwrap_or_default().to_owned();
    prompt.push_str(&format!(
        "You are item {} of {total} in an autonomous job. The working tree already holds the work \
         of the earlier items; this is the only one you do.\n\n\
         {description}\n\n\
         The full queue is in {artifacts}/plan.json for context. Do not start another item and do \
         not edit that file. Your work is verified by the daemon after you finish, so leave the \
         tree building, and do not run the whole suite yourself. While you work, check your change \
         with the verify tool: kind test (or check for a quick compile), scope own, and files set \
         to the paths you changed. It runs only the tests those files select, and answers within \
         seconds with the result or a ticket. An unfinished ticket is not yours to wait on: the \
         daemon verifies your files after you finish, so never poll verify_status, and do not \
         start the same check again. If the project \
         has no test map, own runs nothing and says so; then run the narrowest test that tells you \
         your change works. If you hand part of this item to subagents, tell each one to call \
         verify with scope own and the files it changed. A command of yours that prints nothing \
         for long is taken for a hang, and it ends this item. \
         Leave it UNCOMMITTED: the job commits for you once the gate agrees, and committing by hand \
         stops this item to ask permission for something already arranged.",
        ordinal + 1
    ));
    if !files.is_empty() {
        // Told where to begin, and told in the same breath that beginning is all it is. A list
        // written before any of the earlier items ran cannot know what they moved, so a node that
        // reads it as the edge of its work stops halfway and leaves the tree half-changed.
        prompt.push_str(&format!(
            "\n\nThe plan expected this item to touch {}. Start there, and treat that list as \
             possibly incomplete or wrong — it was guessed before any of the work was done. Edit \
             whatever the item actually needs.",
            files.join(", ")
        ));
    }
    if let Some(output) = gate_output {
        // Told as what happened rather than as a rule, because it IS what happened: this item was
        // attempted, the tree was measured, and the measurement is below. A node given a policy
        // about gates would argue with it; a node given the verdict on its own work fixes it.
        prompt.push_str(&format!(
            "\n\nThis item has been attempted before. That attempt finished, the project's gate ran \
             over the tree, and the gate said no — this is the tail of what it printed:\n\n{output}\n\n\
             The work that attempt left is still in the tree: nothing was undone, so you are \
             continuing it rather than starting again. Make the gate agree: the tail says which \
             step went red, so re-run that step, not the whole gate."
        ));
    }
    prompt
}

/// The prompt the review node is given. Its opinion is advisory: the deterministic gate holds
/// ship/no-ship. `council_file` says whether a council synthesis exists, because a prompt naming a missing
/// file fails by omission; it is named as ADVICE, never a verdict. `task` lets the review check the diff
/// against what was asked, not only against the queue. `spec` is a bool for the same reason as in `plan_prompt`.
pub fn review_prompt(
    task: &str,
    base: Option<&str>,
    artifacts: &str,
    spec: bool,
    council_file: bool,
) -> String {
    let diff = match base {
        Some(sha) => {
            format!("Run `git diff {sha}..HEAD` — that is the whole of what this job changed.")
        }
        // No recorded base: it could not be read when the job started. Asking for the branch's own
        // commits is worse than naming a sha and better than reviewing a guess.
        None => "Run `git log --oneline` to find the commits this job made on the current branch, \
                 and review their combined diff."
            .to_owned(),
    };
    let council = if council_file {
        format!(
            "\n\nA panel of models was asked about this task before you started, and its synthesis \
             is in {artifacts}/{COUNCIL_FILE}. Read it as ADVICE and nothing more: the panel never \
             saw this branch, it deliberated on the task, and the verdict on the tree is the \
             project's gate rather than anyone's opinion. Where it disagrees with what you find in \
             the diff, the diff is what is real."
        )
    } else {
        String::new()
    };
    // Named with the sections that decide, and not only as a file: `Done means` and `Not this` are
    // the two a diff can break while satisfying every item of the queue, and `Not this` is the one
    // the job-27 plan walked straight through.
    let brief = if spec {
        format!(
            " A spec node read the project before anything was planned and wrote down what the \
             task means, in {artifacts}/{SPEC_FILE}. Read its `Done means` and `Not this` \
             sections: they say what finished looks like and what the work must not become, and \
             a diff can satisfy every item of the queue and still break either."
        )
    } else {
        String::new()
    };
    let against = if spec {
        "the task, the spec"
    } else {
        "the task"
    };
    format!(
        "You are the REVIEW node of an autonomous job. Every change on this branch was written by \
         other sessions whose reasoning you cannot see, and you are not going to be shown it. \
         Judge the diff, not the intent.\n\n\
         {diff}\n\n\
         The queue those changes were meant to satisfy is in {artifacts}/plan.json. That queue was \
         written by a node too, and it can be wrong.{brief}\n\n\
         Report what is wrong and what is missing, judged against {against} and the queue. Where \
         the diff — or the queue item it follows — departs from what the task asks for or rules \
         out, say so, and say whether the fault is the queue's: a diff that does exactly what a \
         wrong item said is not a diff with nothing wrong in it. Nothing else. Change no files.\
         {council}\n\n\
         {LOOK_WITH_THE_READING_TOOLS}\n\n\
         The task, exactly as it was asked:\n\n{task}"
    )
}
