---
title: Teams, councils and the fleet
description: How to work with several agents at once, from standing teams and councils to the live fleet view and the analytics behind them.
---

One agent answers one request. When you want several agents at once, NucleOS offers three shapes of group work and two screens to watch them:

- **Teams** are standing units with a director and a roster. You hand them tasks.
- **Council** asks several models the same question and has a chair write one answer.
- **Fleet** shows everything that is working right now as a tree.
- **Analytics** shows what all of it cost and delivered over time.

All four are in the sidebar. Teams and Council sit under **Work**, Fleet and Analytics under **Operate**. Decisions that any of them need from you appear in **Waiting** (see [Autopilot](autopilot.md)).

## Teams

Open **Teams** to see every team on one screen.

### The console

The headline says how many teams are at work and how many have something waiting. Below it:

- **In flight** lists tasks that are running now, each with what it has spent so far. It appears only when something runs.
- The table has one row per team. Columns are **Team**, **Staff**, **At work**, a waiting count, **On its own** and **Pulse**. Click a column heading to sort. A team with no staff is marked, because it cannot start a task.
- **On its own** shows what the team may do without asking you: one mark per kind of action, plus whether a routine is armed.
- **Pulse** is a small bar chart of the days on which the team had runs.
- **Who works where** is a matrix of agents against teams.

Counts of waiting items are upper bounds, so the screen says "waiting" and never an exact number.

### Creating a team

1. Open **Teams** and press **New team** (or the key N).
2. Fill in a name, say what the team is for, and choose a director.
3. Press **Create team**.

The button stays disabled until all three are set, and a line beside it says what is missing. Creating a team opens its page, called the bench.

### The bench

Click a team to open its bench. The header shows the team's state (working, waiting or idle) and its mission. When decisions are open, a button says how many and takes you to the right tab. The bench has five tabs, and the tab you are on is kept in the address.

**Work.** Type a request under **Ask this team for something** and press **Start task** (Ctrl+Enter also sends it). Tasks are listed under **In flight** and **Finished**. Click one to open its run page.

**Decisions.** Two lists:

- **Actions it wants to take.** Only actions the team may do after asking you queue here. Actions granted as "does it" happen on their own and never appear.
- **Specialists it asked for.** A director that finds a gap in its roster files a request. You can edit the name, speciality, prompt, engine and model before approving. Saying not now leaves nothing behind, and the team may ask again.

**Roster.** A chart of who is on the team, drawn from the team's roster and runs. If no director is set, **Choose a Director** takes you to the Charter.

**Routines.** Rules that start the team's tasks without you. A rule has a name and a source: **On a schedule**, **After another team finishes** or **When an email is triaged**. Writing a rule does not arm it. Arm it afterwards, and you can disable, duplicate or delete it.

**Charter.** The one place that edits the team. It has these sections:

- **Identity**: name and mission.
- **Leadership**: the director.
- **Staff**: the members.
- **Powers**: for each kind of action, **Does it** (acts alone), **Asks first** (drafts and waits for your OK) or **Asks you** (cannot act, you do it).
- **Limits**: tasks running at the same time, actions waiting for your OK, rounds per task and specialists working in parallel. The first two cap the whole team. The others cap each single task.

Saving replaces the whole charter. If somebody else changes the team while you edit, a banner offers to take their version, reload, keep editing or save anyway. Deleting the team is at the foot of the page.

### A team run

Open a task from **Work** or from **In flight** to reach the run page.

- The title is the request. The badge shows the run's state, and the info mark beside it carries the outcome in the daemon's own words. A dot shows the page is live while the run is.
- **Cancel** ends a live run. It is a hold-to-confirm button, because it stops work in progress. When the run has ended, the same slot offers **Delete run**, which deletes the record and its folder.
- The top of the left column shows what is happening now. **Activity** lists rounds newest first, with each round's items and the agent that took them. Click an agent to open that agent's own run.
- **Facts** gives the team, where the run came from (you, a routine or a parent run), the chain it belongs to, the current round, the cost and the director.
- **Members** lists the agents that took part, each with the state of its newest item. **Actions** lists the actions the run proposed.

## Council

Use **Council** for a question that deserves more than one opinion.

### Convening

1. Open **Council**. The page is a courtroom: a lectern for the question, up to eight seats and a bench for the chair.
2. Type the question. Click a seat or the bench to pick which agent or model sits there.
3. Set the number of rounds on the line of phases at the bottom. The limit comes from the daemon.
4. Press **Convene**.

The helper on the page explains the method: each seat answers on its own, ranks the others blind, and the chair writes one answer. The default panel comes from your council configuration file.

If the daemon refuses, its own sentence is shown, for instance that no roster is configured or that a budget limit is reached.

### Rounds

A council moves through an opening answer from every seat, then critique rounds in which seats rank and review each other's anonymised answers, then the chair's verdict. While it runs, the facts strip shows **State**, **Now** (for example "round 1 · critique"), **Rounds**, **Chair** and when it was **Convened**. The chairs show who is thinking, speaking or has spoken. The side panel follows whoever speaks until you click a chair to pin it, and **Follow live** returns to the live view. The line of phases lets you go back and see how the room stood at each one.

If a round changes no seat's answer, the council stops early and says so.

**Show case record** opens the full deliberation. It has one tab for **Answers** and one per round, a column for each seat, and a chart of how rankings moved between rounds. Abstentions are marked as such.

### The synthesis

The chair's answer is the result. When the chair's output could be read, the synthesis shows the answer, its confidence with the reason, how far the ballots agreed, and cards for **Consensus**, **Disagreements** (by seat), the minority view and what is still open. If the chair wrote text that could not be read that way, it is shown as written with a warning. If the chair failed, the error is shown, and the seats' answers still stand.

**Stop council** ends a running council. **Ask again** returns to the courtroom with the same question, panel and rounds filled in. Earlier councils are listed on the Council page, deliberating ones first, with **View all** for the rest.

## Fleet

**Fleet** answers "what is working right now". Every chat session, daemon job and run that is active or waiting for you is a root. The subagents and delegated workers under it are its children, whatever engine runs them.

The toolbar has:

- a project filter ("All projects" by default);
- **Active only** (A), which hides finished nodes and trees with nothing alive in them;
- **Follow** (L), which keeps the newest activity in view;
- **Fit** (F), which fits every node on screen;
- the house's slots, as pips, and a connection indicator that reads live, connecting or reconnecting.

Click a node to highlight its path to the root. A node's footer offers the full transcript, the run page, a stop button that asks to confirm, and **Pin this tree**. Finished children are grouped, and the group opens on click. The transcript opens in a side panel.

If nothing is running, the page says so and links to **Runs**. If a filter hides everything, **Show all projects** clears it.

## Analytics

**Analytics** shows trends across every project. A project's own page has the same view scoped to that project, under its **Analytics** tab.

- Choose a window of 7, 30 or 90 days. The window and section are kept in the address, so a link shows what you were reading.
- **Summary** has headline figures for spend, runs, deliveries and tokens, charts per day, the most expensive sessions and quota use.
- **Pipeline** follows work through the gate and the landing queue.
- **Development time** shows time spent.
- **Context fit** appears only on the global page.

When you use more than one machine, a machine filter narrows the figures. Deliveries are counted on this machine only.

## Where to go next

- [Autopilot](autopilot.md) explains the modes and the Waiting queue that team decisions land in.
- [Projects](projects.md) covers how work reaches runs and trees.
