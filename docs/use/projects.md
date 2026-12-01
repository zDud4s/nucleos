---
title: Projects
description: How to add a project, read its workspace, follow work from a run to a landed merge, and answer what the work asks of you.
---

A project is a folder that NucleOS knows about. Everything the app does for you, from a single run to a supervised tree of agents, happens inside a project's folder or in a copy of it. This page follows the path from adding a folder to seeing its work land.

## The project list

Open **Projects** in the sidebar. Projects are grouped by what they ask of you:

- **Needs you**: meant to be working but cannot, or waiting on a decision.
- **Working**: nothing is asked of you, but work is in flight.
- **Quiet**: everything else. Switched-off projects are always here.

Each row shows the mode, the project, how much is waiting for review, the gate result, what is in flight, the last run and an **Open** link. A row opens the project's overview. Type in the filter to narrow every group, press `/` to focus it from anywhere, Escape to clear it and Enter to open the one project left.

If the machine has joined a central sync, an **All projects** section lists every project of every machine with the machines that hold it. **Take** moves a project to this machine.

## Adding a project

1. Open **Projects** and press **New project** (or the key N). A dialog opens over the list.
2. **The folder.** Type an absolute path, or press **Browse…**, then press **Look**. Nothing is written yet. Looking only reads the folder.
3. **What is already there.** NucleOS shows the folder, its git state and last commit, and proposes what it found:
   - a **Project id**, which becomes the project's address (lowercase letters, digits and dashes);
   - commands it found in `package.json`, a Makefile or a Cargo config, each with a tick box. Only ticked commands are stored;
   - an existing way of working, which you can adopt, or a workflow from the library to install. **none** is a valid answer.
4. **How much it may do.** Open **Gate command and workflow** to review the command that decides whether the project is green. It starts from the proposal and blank means no gate. Then set the **Open-proposal ceiling**: how many proposals may wait for your review before new work is held. Use the plus and minus buttons, or **No ceiling**.
5. Read **Adding it will:**, the list of writes, then press **Add it, in shadow**.

A new project always starts in shadow: autopilot records what it would do and enforces nothing, until you promote it from the project's page or from [Autopilot](autopilot.md). Each line of the write list is marked as it is done, and if one fails, the list shows where it stopped. Pressing the button again retries from there. When it succeeds, the project's overview opens.

If you close the dialog with progress made, it asks you to **Keep editing** or **Discard**. If the kill switch is engaged, the project and its commands can still be added, but the workflow is left for later.

A link to the dialog can carry a folder path, which fills the field and looks at it at once.

## Leaving a project

Use the **More actions** menu in the project's header. **Remove from NucleOS** takes the project off the list and leaves the folder alone. **Delete this folder** is a separate choice. After removal you land back on the list, with a link to add the project again.

## The workspace

Click a project to open its workspace. Its tabs, in order, with Ctrl+1 to Ctrl+6 (Cmd on a Mac) as shortcuts:

| Tab | What it is for |
|---|---|
| **Overview** | How the project is now, and how it is set up. |
| **Map** | A drawing of the project. |
| **Review** | The changes of one run, to look over before they land. |
| **Workflows** | The project's pipelines. |
| **Permissions** | What the project's autonomous runs may do. |
| **Analytics** | Cost, tokens, gate results and deliveries over time. |

### Overview

The top of the page leads with whatever matters most. If the kill switch is engaged, the budget is holding work, a proposal is waiting for you, a gate failed, a run stopped by itself or the workflow differs from its bundle, one line says so first. Under it are the same sections every time:

- **Readings**: cost, gate and deliveries, with a link to the trends.
- **Occupancy**: the project's worktree slots, drawn as boxes. A taken slot carries what holds it, and a run's slot has a link to review it.
- **Branches**: where the work is and how far each branch is from landing, measured against the branch the project's own folder is standing on, since that is where a landing merges.
- **Setup**: **Workflow**, **Commands**, **Autopilot rules**, **Gate targets**, **Browser origins**, **Automations** and **Test map**.

### Review and Permissions

**Review** opens on what a run changed and how many files it left alone. If several runs hold slots, a picker lets you switch. Two links lead out of it: the run's own page and the queue where its decision waits. Deciding does not happen here. It happens in **Waiting**.

**Permissions** has four tables: GitHub operations, git operations, shell rules and landing targets. They set what this project's autonomous runs may do. Landing targets are the branches a run may merge into.

## From a work item to runs and trees

Work reaches a project in several ways. You can start a run by hand, hand a task to autopilot, let a schedule or a new commit trigger one, or let a tree take it.

### A single run

1. Open **Runs** and press **New run**.
2. Write the **Prompt**. Pick the **Project for this run**, the **Working directory** and the **Account** (**Auto** by default).
3. Switch on **Let me speak to this run after it starts** if you want to steer it.
4. Press **Start run**. A real run asks for a second press, labelled **Start in real mode**.

**Runs** lists work in three groups: **Needs you** (runs awaiting approval), **Moving** and **History**, with filters for status, project and mode. A run's page shows its shape as four stages: prompt, agent, gate and result. When a run fills its context or waits on an approval, it continues as a chain of runs, drawn leg by leg. The page says if the run belongs to a tree or a job. While it runs you can **Cancel run** or, if it is waiting for approval, **Release worktree**. A steerable run has a **Speak to this run** panel.

### A tree

For larger work, NucleOS starts a tree. It is a job with a root run that decides how to split the work, and a set of branches. Each branch gets its own worktree and its own agent. The daemon drives it from there:

- a finished branch passes the project's gate. A red gate sends the branch back to its agent to fix, up to a fixed number of attempts;
- a green branch has the target branch merged in first, and a conflict goes back to the same agent as a resolve-conflict run;
- a green branch is merged through the landing queue, and the whole result is verified at the landing tip. A red result starts the root again to fix the integrated tip;
- a tree with no live run, no open decision and no change for 30 minutes is flagged as stalled and nudged, and then asked about.

To watch trees, open **Fleet**. A tree's nodes hang under their root, and **Pin this tree** keeps one on screen. See [Teams, councils and the fleet](teams.md).

## Following progress and answering

- **Waiting** is the single queue for every decision: action approvals, git requests, team actions and more. The project filter limits it to one project. The sidebar badge counts open proposals.
- When a tree branch parks on a question, NucleOS sends you a notification that a tree needs you, honouring your calendar. The session that launched the tree is also woken when the tree landed, was held or was abandoned, or when a decision has been open for more than 30 seconds. Answer the question in that conversation.
- Some questions have a default. After two hours without an answer, a relaunch with a diagnosis can be applied for you. Questions about budget, product choices and irreversible actions never have one.
- **Feed** records what happened, and **Analytics** shows the trend.

### Resuming

You rarely need to resume anything by hand:

- after you answer a decision, the agent that was parked is started again;
- when the daemon restarts, tree agents that were running are relaunched. A node that keeps relaunching at boot is capped at three, and then you are asked once;
- a run that fills its context continues in a successor run, shown as a chain.

## How finished work lands

1. The run or branch passes the project's gate.
2. The merge goes through the landing queue, one merge at a time per repository, onto the project's integration branch (master in most projects).
3. Some merges stop for you. A merge that changes the test map, or a file an integration step runs, waits in **Waiting** under **Git queue** until you press **Approve** or **Decline**. An approval covers exactly the content you saw, so a branch that changes again asks again.
4. After the merge, the **Delivered** reading and the **Branches** panel update. A post-merge gate can re-check the branch, as described in [Autopilot](autopilot.md).

If a tree landing conflicts with the integration branch, the daemon tries a conflict-resolving run and opens a ticket if that fails. If the work had already reached the integration branch another way, the tree is marked landed without a second merge.

## Where to go next

- [Autopilot](autopilot.md) for modes, brakes and the Waiting queue.
- [Troubleshooting](troubleshooting.md) if a project will not leave shadow or a run will not start.
