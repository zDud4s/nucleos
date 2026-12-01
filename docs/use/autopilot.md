---
title: Autopilot
description: How NucleOS works through projects on its own, when it stops to ask you, and which screens let you steer and review it.
---

Autopilot is the part of NucleOS that starts work, supervises it and lands the result without you sitting in front of it. It never acts everywhere at once. You choose, project by project, how much it may do, and every step it takes stays inside a set of brakes you can pull.

## What it does, start to finish

1. **A project is on the roster.** A project appears on the **Autopilot** page once NucleOS has been told where it lives. To let it do anything, the project must be onboarded (you confirm the command that decides whether the project is green), its permission hook must be installed, and for acting it must be a git repository.
2. **Work is picked up.** Work starts from a task you hand over, from a schedule, from a new commit, from triaged mail or from a team trigger. Each of these has its own brake, described below.
3. **A run executes in its own copy of the project.** Every tool call the agent makes passes through a classifier. The classifier says allow, ask a person, or deny. A run that reaches for something outside its permissions stops where it is and files an approval request.
4. **The gate checks the result.** When a run finishes, the project's gate command must pass.
5. **Landing.** The result is merged through a queue that handles every push, merge and rebase one at a time per repository. Work lands on the project's integration branch (master in most projects).
6. **After the merge.** A post-merge gate can re-check the integration branch. If it goes red, NucleOS looks for the culprit and can revert the merge that caused it.

Anything that needs a person ends up in the **Waiting** queue. Autopilot is where you set the rules; Waiting is where you answer.

## How it decides, and when it asks

### Three settings per project

Each project has one of three settings, shown on a switch on the **Autopilot** page:

- **Off**: nothing is ever started in this project.
- **Shadow**: autopilot decides and records what it would have done, and enforces none of it. This record is what earns the third setting.
- **Acting**: autopilot acts on what it decides, within the project's permissions and its limit on open proposals.

Shadow is not "on". Off is not "broken". They are different on purpose.

### Earning the right to act

In shadow, the classifier's decisions appear in **Shadow decisions**. For each one you answer **Allow** or **Block**. Agreeing says the classifier read the action the way you would. Disagreeing says it did not. Both are evidence.

A project is offered for promotion only when the daemon says so. The bar is at least 10 reviewed actions per class with 95% agreement, counted per distinct tool call. Ten reviews of the same command count as one. It also has to show that it holds back: if the classifier allowed everything it ever saw, there is no proof of restraint yet. If you switch to acting before the bar is met, the page warns you and tells you why.

When you do switch, the button names the project ("Let *project* act") and the line under it says how many proposal slots are already in use and that no approval is needed from then on.

### When it asks a person

Autopilot stops and puts something in front of you when:

- a run needs an action outside its permissions (an action approval);
- a rule is about to take effect that would change how jobs run (an exclusion request, below);
- a merge changes protected content (see owner approval below);
- the judge or resolver is only observing, and its answers wait for your review.

What it never asks about: the emergency stop, budget holds and brakes. Those simply prevent work from starting.

## The screens

### Autopilot

Open **Autopilot** in the sidebar. From top to bottom:

- **Banners.** "Emergency stop is engaged" appears when the global kill switch is on, and nothing autonomous starts. "Autonomous work is held by the budget" appears when a spending ceiling holds work, with the spend so far and the ceiling.
- **Project carousel.** One card per project, most urgent first. Pick a project to focus it. The mode switch sits here, together with how many proposals are waiting and the gate sentence.
- **Ledger and Trigger brakes.** Open proposals and the window's spend, then one **Hold**/**Release** button for each trigger source: scheduled rules, repo triggers, e-mail triage and team triggers. Holding a source stops only that source from starting new work.
- **Shadow decisions** and **Scoreboard.** The review queue for the focused project, and a table of agreement per action class. A second table lists enforced decisions, which are not evidence for promotion.
- **Judge and resolve.** A button that opens a side sheet with the Judge, Resolving blocks and Never at the same time panels, plus the judge's verdict review.
- **Jobs in flight.** Every live job, with its round.
- **Records and feed.** A second side sheet.

Deciding proposals does not happen on this page. The queue is the one place for that, and this page links to it.

### Judge

Open **Autopilot** → **Judge and resolve** → **Judge**. The judge is a model that gets one chance to decide a tool call the classifier left open in an autonomous run. Its modes are:

- **Turn off**: no model is asked.
- **Watch in shadow**: the model is asked and its answer is recorded, but it changes nothing.
- **Let it act**: the judge may approve commands.

Turning the watch on sends the project's commands and their output to an outside service (TypeSafe), so it asks in a dialog first. **Let it act** also asks, and names a risk you accept: a judge fooled by text the agent read can still approve a command that runs code the agent wrote in the workspace. Enforcing is closed until the judge has been reviewed against a person enough times, and **Judge verdicts** is the queue where you do that review.

### Resolve

**Resolving blocks** sits beside the Judge. When a run is hard-refused, parked, or fails its gate, the resolver asks the same service what should happen next and writes the answer down.

- **Observe how blocks would be resolved** turns it on. It asks first, because it sends refused commands and the end of the gate output off your computer. Observing changes nothing a run does.
- **Blocks to review** lists each recorded block with the run, the raw command or gate output, and the questions it was asked (off task, needed, avoidable, fixable). You pick the outcome you think was right.
- **Let the resolver decide** is closed until the project is acting and the resolver has cleared its bar. It names the risks: a run may be stopped or told to carry on with work half done, and a failed gate may be continued once on its own.

A hard refusal is never run, whatever the resolver says.

### Exclusions

Open **Autopilot** → **Judge and resolve** → **Never at the same time**. An exclusion is a rule that two jobs of the same project never run together: the higher-numbered job waits while the lower one holds a slot.

- The list shows each rule in force and a **Lift** button, which takes effect at once.
- To add one, pick a job and then a partner under **Never at the same time as**, and press **Ask**. Both must be live jobs of one project.

Asking writes no rule. It files a request under **Keep jobs apart?** in **Waiting**, and the rule exists only after you approve it there. Lifting is immediate because it only loosens things.

### Records

Open **Autopilot** → **Records and feed**. Nothing here waits on you.

- **Skipped items**: work a job put down overnight. Each has the reason it gave, and you can put it away.
- **Refused actions**: what the injection barrier refused, with its reasoning.
- The live feed of events follows.

## Decisions and approvals

Waiting is the single queue for every decision. Relevant sections are **Action approvals**, **Keep jobs apart?** and **Git queue**. Each item shows what is being asked and why, with an approve and a reject button that asks for a second click.

- **Action approvals**: a run stopped at something outside its permissions. Approving lets the run resume. An approval authorizes the next matching tool call once, not every future one.
- **Keep jobs apart?**: approving writes the exclusion rule.
- **Git queue**: escalated or blocked requests are for reading, and you can put them away. The merges waiting for you are listed separately.

### Owner approval of protected merges

A merge into the integration branch pauses and waits for you when it changes the test map, or a file that an integration step runs. The reason is shown on the request, for example "this merge changes … which an integration step runs; it lands once the owner approves it".

In **Waiting** → **Git queue**, you can choose **Approve** or **Decline**. An approval covers exactly the content you saw: if the branch changes again, it asks again. Merges that undo one of these wait the same way. Only the owner reaches these routes, not other keys.

## What you see while it runs

- **Waiting** lists the items that need you.
- **Jobs in flight** shows each live job and its round.
- **Shadow decisions** fill up as shadow runs make calls.
- The banners above show when something is holding work.
- The feed in **Records and feed** shows daemon events as they happen.

## The brakes

From the widest to the narrowest:

- **Emergency stop.** The kill switch in the app frame, visible on every page. While it is engaged, nothing autonomous starts.
- **Budget.** A ceiling per day, week or month. When it is reached the banner says which ceiling and how much has been spent.
- **Trigger brakes.** One per source of work, as above.
- **Project setting.** Off stops a single project.
- **Proposal limit.** Each acting project has a ceiling on open proposals.

See [Projects](projects.md) for onboarding a project and [Troubleshooting](troubleshooting.md) if a project will not leave shadow.
