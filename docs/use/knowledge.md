---
title: Knowledge
description: How the Brain screen, the Files folder and the distiller turn your notes and your agents' work into lessons you can read, approve and revoke.
---

# Knowledge

NucleOS keeps two kinds of written material, and keeps them apart on purpose.

- **Notes** are yours. You write them in the **Brain** screen, and no agent reads a note until you teach it.
- **Lessons** are what the agents are taught. Some come from your notes, most are proposed by the distiller after it reads finished work. A lesson only reaches an agent's prompt after you approve it.

A third place, **Files**, is a managed folder you arrange by hand.

## Brain

Open **Operate** → **Brain**. The header shows a tally: how many notes, how many lessons are in force, and what is waiting on you (questions, and lessons or tools to approve). A figure that has not loaded is a dash, never a zero. A **View** switch offers three layouts: **List**, **Graph** and **Areas**. The app remembers the last one you chose.

### Capturing a note

Above the list sits a box with the hint "Write it down…". Write a fact, a reminder or a loose end and press **Save** (Ctrl+Enter, or Cmd+Return on a Mac). The box clears only after the daemon has answered, so a refused note is still there to send again. In the graph view the same box is behind the **Capture** tool button.

### List view

One list holds notes, lessons and questions together, ordered by what needs attention. A search box covers notes, knowledge and questions. Pick a row and its panel opens beside the list; **Close** or Escape returns to the queue.

With nothing open, the side column is the queue of what is asked of you:

- **Questions for you.** Requests from the distiller, answered right in the row. See "Questions" below.
- **Lessons to approve.** Proposed lessons grouped for review. For each you choose where it applies (**Approve into** a project, team or agent, with the id) and press **Approve** or **Refuse**. Nothing reaches a prompt until you approve it, and a refusal stays on the record.
- **Tools to approve.** Requested tools, approved for a team or refused. None is callable until you approve it.
- **About you.** What the agents hold about you and about every project. Revoke any of it with **Revert**; it stays on the record and does not come back.

A **This week** review lists notes written, notes with no links, and old notes resurfaced to revisit.

### A note's panel

A note panel shows its text (editable), its links out and links in, its history and a local graph of its neighbourhood at depth 1 or 2. You can remove a link. To turn a note into a lesson use **Make it a lesson**: choose a kind (memory, prompt, skill or subagent), optionally a title, and press **Teach the agent**. The lesson is proposed, not applied; it waits for your approval in the Brain.

A lesson panel shows the lesson as the agents see it, with its decisions, the notes that point at it and its local graph. An active lesson has **Revert**; a proposed one has **Approve** and **Refuse**.

### Graph view

The graph draws notes, lessons and projects as nodes. Tool buttons on the canvas open **Capture**, **This week** and **Filters**. Selecting a node opens its panel in a drawer. A **Themes** button, shown when themes exist, opens a sheet listing proposed and accepted themes.

### Areas view

Areas group principles by subject. Choose an area (or add one with **New area**) to see its rows in two groups:

- **On trial.** A trial principle is shown to the agent for a while. It is kept if the exam shows a gain, and retired if not.
- **Permanent.** Rows that passed, ordered by how often they were shown.

The page shows when an area was last studied and whether a study is running now. On a row you can **Keep** a trial principle early or **Remove** one, and open **Details** and **Evidence**.

## How knowledge is made

### Distilling

The distiller is a durable queue plus a worker that turns finished work into project-scoped lessons. A queue row is added for a reason. The reasons in the code include: a job landed or failed, a gate recovered, a blocking review, a run that ran out of budget, a team run that ended, a tree that landed or failed, a branch that landed or recovered, one calendar week, a batch of exchanges from one chat, and an answer you gave.

Under **System** → **Machine** → **Brain** you control it:

- **Distiller model** chooses which model reads the work: **Cloud** (the agent CLI), **Local** (this machine's model) or **OpenRouter** (hosted). Until you choose, it is cloud. The distiller reads the setting on its next pass. If you pick a model this machine cannot serve, the queue waits instead of falling back to the cloud.
- **Ingest** switches choose whether **Conversations** and **Calendar** are read (both on by default). **Past conversations** lets you ask once for chats from before you switched it on to be read, a few chats a day, up to 40 exchanges per chat.
- **Answer window (days)** and **Digest hour** control questions (below). 0 turns capture questions off, and the window is at most 30 days.

### Questions

When a job failed, a run was exhausted or a review blocked, the distiller can ask you what happened instead of guessing. The question appears under **Questions for you** in the Brain, is announced in the Feed. Answer it in the row. A daily digest goes out at the hour you set.

### Embedding

Knowledge rows and notes are embedded so related items can be found by similarity. Embeddings are always local, through Ollama: no project text goes to a hosted service for this. Under **System** → **Machine** → **Brain**, **Embedding model** is a text field. Type the name of an Ollama embedding model you have already pulled and press **Save**. It is applied at once, and rows embedded by the previous model are re-embedded in the background. When a briefing is assembled, similarity has two seconds to answer; past that, the briefing is built without it.

### Consolidating

A consolidation pass runs every six hours, starting at the first retention tick after launch. It works from gate histories and existing lessons, and never creates a lesson from a count alone. It:

- reinforces a row that already has a cause when the same gate failure repeats;
- merges exact duplicates into the oldest row;
- expires rows nobody reconfirms, and ends trials that ran out;
- promotes a measurement seen across three projects to a machine-wide lesson.

In the Brain, **Measured, by generator** summarises what was measured.

## Files

Open **Pillars** → **Files**. This is one managed folder, and nothing outside it is reachable from here. Names in it can come from outside (for example an attachment's name) and are later read by an agent, so every operation goes through one path check.

You can:

- browse folders in the tree and breadcrumbs, and search by name;
- make a folder, rename, move, cut and paste;
- upload with the **Upload** button, or drag files in from the desktop. Any file that is refused is named, in one note;
- open a file in the application your OS uses for its kind, **Download a copy**, **Copy full path** or **Show in folder**;
- select several entries with the keyboard and delete them together.

Deleting does not destroy anything. The entry moves to a trash beside the folder, where it stays for 30 days, and an undo is offered at once. A folder with something in it asks for one extra confirmation. If the folder cannot be opened, the page shows its location and nothing else is drawn until that clears.

## What you can see and edit

| You can | Where |
| --- | --- |
| Write, edit and link notes | **Brain** |
| Turn a note into a lesson | A note panel, **Make it a lesson** |
| Approve or refuse lessons and tools | **Brain** side queue |
| Revoke a lesson | **Revert** on the row or in **About you** |
| Choose the distiller and embedding model | **System** → **Machine** → **Brain** |
| Arrange files | **Files** |

## Lessons shared between machines

When the machines of a team are joined to a central, what one person confirms serves everybody on the same project:

- **What is shared.** Lessons of a project that somebody approved or kept. A lesson still **on trial** stays on its machine until it is confirmed. Lessons about a person, an agent, a team or the whole machine never leave, and neither do episodes and notes.
- **What is held back.** A lesson that holds a secret, names a home folder or is too long is not sent.
- **How it arrives.** It is in force on the other machines at once, filed in the project's folder, and the agents see that it was confirmed on another machine.
- **Taking it back.** Reverting a lesson on the machine that shared it withdraws it everywhere, unless another machine shares the same one. Reverting a received copy only removes it on that machine, for good.

The project's memory and decisions travel too. A fact already recorded is not written twice, a fact has at most 400 characters and no path of a home folder, and its topic must be in the project's vocabulary when `memory.md` declares one. If you edited `memory.md` or `decisions.md` by hand on a machine that does not hold the project, your version is kept beside it as `memory.unmerged.md` or `decisions.unmerged.md`.

For how agents act on approved lessons, see [Projects](projects.md) and [Teams](teams.md). Settings reference lives in [Configuration](configuration.md). The chats the distiller reads are described in [Communication](communication.md).
