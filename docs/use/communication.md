---
title: Communication
description: A tour of the Chats, Channels, Mail, Voice, Feed, Contacts and Calendar screens and how each one connects to your agents.
---

# Communication

NucleOS talks to you, and to the outside world on your behalf, through a handful of screens. Most are in the **Pillars** group of the sidebar (Mail, Contacts, Calendar, Voice, Web, Files). **Chats** is in **Work**, **Feed** is in **Operate**, and **Channels** is a tab of **System**.

Setting up an email account, Telegram or a voice engine is covered in [Integrations](integrations.md). This page assumes the connection exists and describes what you do with it.

## Chats

**Chats** is where you talk to an agent directly. It is a two-column page: the list of conversations on one side, the open conversation (transcript and message box) on the other.

With nothing open, the page is a front door: a greeting, a machine picker, and one message box. Typing there and sending opens a new conversation. Every turn is a billed run, so a conversation is only ever archived, never deleted, and every turn stays readable.

Things you do here:

- **Start a conversation.** Write in the front-door box, optionally choosing the machine, the model and the effort ("how hard it thinks"). A conversation needs a project; if you have none picked, the first message waits and the project picker opens.
- **Continue one.** Open a row in the list. The transcript opens at its end and follows new output until you scroll up.
- **Steer a conversation.** The menu on the conversation's head holds its settings, moving the chat to another project, renaming, and archiving. Archive asks twice before it acts.
- **Attach context.** Pictures can be attached to a message, and the message box can dictate with the microphone. Slash commands work in the box.
- **Review what it did.** Changed files appear under the transcript, and a question the agent asked is shown in the transcript until you answer it.
- **Hand a turn on.** Any turn can be forwarded as a message to another conversation.
- **Pick up an editor session.** Conversations started in your code editor are listed too, and you can continue one here. Opening one costs nothing until you say something.
- **Continue in a terminal.** The conversation menu offers this when you would rather finish the work in a terminal.

How it connects to agents: a chat is a direct line to one agent session. It uses the same project, tools and approvals as the rest of the app, so anything it wants to do that needs your consent shows up in **Waiting**. Finished conversations also feed the knowledge side, see [Knowledge](knowledge.md).

## Channels

Open **System** → **Channels**. The left list holds every messaging channel the app was built with, plus the running configurations for Email, Voice and Calendar. Each channel shows a state badge: not configured, starting, connected, offline or incompatible. An offline channel keeps what is waiting in its outbox.

Select a channel to see its detail:

- Status, outbox and drops, as tiles.
- Who is paired where, and the projects attached to the channel.
- The capabilities the channel lacks.
- Actions to pair it and restart its adapter.

One channel is the **primary** one. Notifications go there by default. The list header warns when routing is broken: there is no primary channel, the primary is not configured, or it has no home conversation. Without a working primary, a parked question or a long turn shows up only inside the app.

The **System** → **Notifications** tab decides which kinds of notification reach the messaging channels. You edit the whole policy and press save; nothing is sent per toggle.

## Mail

**Mail** is the inbound queue. NucleOS reads your mailbox through its email adapter, and a local triage pass sorts each message into a class. The classes that matter to you are **urgent** and **action**; the **For you** filter shows exactly those. Quieter classes (including noise) sit behind **All**.

On the page:

1. The header has one action, **Triage**, with a tooltip: "Sort every message that has no class yet". If triage declines (nothing waiting, a batch already running, the pillar not enabled), the reason appears as a sentence beside the button. That is an answer, not an error.
2. One line summarises the queue, including whether anything is reading it at all.
3. The search box matches sender, subject or summary. The class filter narrows the list. A search can be widened to reach further back.
4. Each message is one line. A message with no class yet is shown differently from one triage read and dismissed.

Open a message to see its details (from, sender, received, class), the body, attachments, and what triage made of it, including the model's reading and any override. From there you can:

- **Reply.** Write the subject and text and press **Send** (Ctrl+Enter arms it). If no sending account is set up, Send says so.
- **Pin or mute the sender.** This is a standing decision about the address, and covers every message from them. Pinned mail keeps being surfaced in full; muted mail stops being surfaced. The class, by contrast, is about that one message.
- **Requeue for triage.** Not offered when retention already pruned the body.

Message bodies are untrusted third-party text and are held only as long as triage needs them. The account, mailbox and sync position are settings under **System**, not on this page. Mail has no badge in the sidebar on purpose: an urgent message raises a line in the **Feed** and in notifications instead.

## Contacts

**Contacts** lists one row per address that has written to you. Each card shows the name (or "no name recorded"), the address, how many messages came in, when it was last seen, and tags:

- **urgent** for a pinned sender and **noise** for a muted one.
- **replied** when you have ever written back to the address.
- **merged** when the address is known to be the same person as another.

Pin and mute toggles on the card set the same standing decision you can set from a message.

The **Identity questions** section appears when two addresses look like one person. For each pair you answer **Yes, one person** or **No, different people**. Yes merges them, and you can undo a merge per address under **People**. No is permanent: the pair is never suggested again. If the two addresses carry standing decisions that disagree, approving is refused until you settle one of them. These questions go through the same approval path as the items in **Waiting**.

## Calendar

**Calendar** shows a month or a week, with **Today** and period arrows. Clicking a day (or an hour in the week view) opens a sheet for that day. The grid only selects. The sheet is where you act:

- Read the occurrences on the day.
- Draft an event. It starts on the day you selected, and in the week view at the hour you clicked.
- Move an occurrence by dragging it. Dragging never replaces typing an exact time in the sheet, which is also the way to do it without a mouse.

Two details come from how the calendar is used by the rest of the system. A day with 23 or 25 hours (a daylight-saving change) is flagged. And the calendar is what decides whether you look busy: while you do, notifications are held back. The **Held notifications** panel lists what was held and what was released. If the calendar cannot be read, you count as free, so nothing is held by mistake.

## Voice

**Voice** is a full-screen room with an orb and sand animation that reacts to the conversation phase (listening, hearing, thinking, speaking). It has two separate ways of using your voice:

- **Spoken conversation.** A dock button starts a back-and-forth with an agent: your turn goes in as it was heard and the answer comes back aloud. It uses one dedicated chat named "Voice", reused every time, so a session that hears nothing does not leave a new billed conversation behind.
- **Capture.** A **dictation** is pasted into whatever application has focus. A **memo** is saved as a note. Both use global hotkeys, and the page reports a conflict if a hotkey could not be registered. If nothing was heard (muted microphone, wrong input), the page says so rather than showing success.

The **Archive** drawer holds your memos, your dictations and the voice configuration. You can delete memos. Dictations have no delete and expire by retention. If voice is not armed (not enabled, or no speech-to-text command set), the room explains this instead of offering a button that cannot work. Setup is in [Integrations](integrations.md).

## Feed

**Feed** is the record of everything the daemon did. A feed entry is a notification: there is no separate toast channel. The page answers "is everything fine since I looked?" first, with a verdict line under the title naming the window and how many lines went wrong, were held or ask for you.

Below that:

- **Trace.** One row per job, run or council on its lane, with a bar from its first line to its last, and a replay that walks the window back. Selecting a row opens its own lines.
- **Record.** Every line grouped by day, routine lines folded, every exception a full row. Some lines link onward, for example to **Autopilot** or **Mail**.

Pick the window with **Since you looked**, **24 h** or **7 days**. The search box and kind, project and date filters live in the address, so a filtered view can be reloaded or shared. Any search freezes the live updates, because you are asking about the past, and the page says so. What you have seen is stored by the daemon: it moves when you leave the page.

## How these screens reach your agents

- **Chats and Voice** put you in direct conversation with an agent.
- **Mail and Contacts** decide what is surfaced to you: triage classifies each message, and your pin and mute decisions apply to every message from a sender. An urgent message raises a line in the Feed.
- **Calendar** decides when notifications reach you, by holding some back while you look busy.
- **Channels** carry notifications and questions out of the app, and your answers back in.
- **Feed** shows what the agents did, and where a line needs you it links to the screen where you decide.

For the screens where agents wait for your decision, see **Waiting**. For what agents learn from all this, see [Knowledge](knowledge.md). If a channel stays offline, start with [Troubleshooting](troubleshooting.md).
