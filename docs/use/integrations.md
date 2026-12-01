---
title: Integrations
description: How to connect the email, Telegram, web, browser and quota sidecars, what agents can do with them and where they stop.
---

NucleOS reaches the outside world through small Go sidecars under `sidecars/`. The daemon starts each
one only when its pillar is switched on, hands it its credentials, and does all the deciding itself:
the sidecars fetch, relay and render, and keep no state of their own. Every pillar that touches the
network ships switched off, so nothing connects until you say so.

For reaching your desktop from a phone or another machine, see [Remote access](../../REMOTE_ACCESS.md).
For the full list of settings keys mentioned below, see [Configuration](configuration.md).

## Where to set things up

Three screens carry nearly everything on this page.

- **System, Channels** lists every channel and running configuration: Telegram, Email, Voice and
  Calendar. Selecting one shows its status, its settings form and, for a channel, pairing and identities.
- **System, Machine** lists one settings document per pillar (`email`, `web`, `browser` and the rest).
  A dot beside a document is filled once it has been written; a second dot per credential is filled
  once that credential is stored.
- **System, Health** shows each sidecar with its state, its last output and its last failure.

Credentials are never part of a settings document. On the Machine and Channels screens each credential is
a row with a paste field, a **Forget** action and a tip saying what it unlocks. Stored values are not
shown back. Changes to the Email, Voice and Calendar documents apply when the daemon restarts.

## Telegram

**What it does.** Connects a Telegram bot to NucleOS, so you can message the app from your phone, get
notifications and answer questions that agents have parked.

**Credentials.** A bot token, stored as the credential `telegram-token`. Without it the Telegram sidecar
does not start.

**Setup.**

1. Create a bot in Telegram and copy its token.
2. Open System, Channels and select Telegram. Paste the token into the token row and save it.
3. Restart the sidecar from the channel's detail if it does not come up by itself.
4. Pair a conversation: choose to pair, and the app shows a code and a command of the form `/pair <code>`.
   Send that command to the bot in the conversation you want to link. The dialog counts down the code's
   lifetime and reports when it is paired. A code expires, is replaced by a newer one, and stops working
   after too many wrong attempts; ask for a new one if so.
5. If several channels exist, mark one as primary. Without a primary channel, notifications show only in the
   app, and a primary without a home conversation needs either a pairing or a chosen home.

**What agents and you can do.** Paired conversations can chat with the assistant and use short commands such
as /budget, /proposals, /proj, /mail, /inbox, /cancel and `/kill on` or `/kill off`. A running
turn's acknowledgement message is edited with the live text while it works. This is the `stream_edits`
setting of the Telegram channel document, on by default. The same document maps each project to a
conversation (`projects`).

**Limits.** Only paired identities are served. Media is capped at 20 MiB per file. Chat turns arriving
through Telegram are answered by the cloud CLI unless you name a local model for them (see
`local_assistant_model` in [Configuration](configuration.md)).

## Email

**What it does.** Reads one IMAP mailbox, triages each new message into a class (such as urgent or
action), keeps a queue you can read in the **Mail** page, and posts a daily digest. It can also send
through your own submission server.

**Credentials.** An IMAP host, username and an app password. The password is the credential
`email-imap-password`; without it the email sidecar does not start, whatever the settings say. Use an app
password where your provider offers one.

**Setup.**

1. Open System, Channels and select Email.
2. In the **Account** card fill in `host`, `username`, `mailbox` (default `INBOX`) and optionally
   `sent_mailbox`. Paste the password into its row in the same card.
3. In the **Behaviour** card switch `enabled` on and adjust the polling and retention values.
4. Fill `smtp_host` if you want outgoing mail; the document's `smtp_port` defaults to 465 (implicit TLS).
5. Restart the daemon. The header shows two separate badges: enabled, and armed. An enabled but unarmed mailbox
   keeps its retention while triage is held.

The detail also shows the sync position (UID validity and last UID) once the fetcher has read the mailbox.

| Setting | Default | Meaning |
|---|---|---|
| `port` | 993 | IMAP port |
| `poll_interval_secs` | 300 | Seconds between fetches |
| `digest_hour_utc` | 7 | Hour of the daily digest, 0 to 21 |
| `retain_bodies_days` | 14 | How long a classified message keeps its body |
| `notify_classes` | `["urgent"]` | Triage classes worth interrupting you for; an empty list notifies about nothing |

**What agents can do.** Agents read the queue with `get_email_queue` and `get_email`, and a triage run
classifies messages with `triage_email`. Message text is treated as untrusted: a turn that has read mail is
restricted in what it may then do. The Mail page offers a search box and a filter bar (All, For you and the
other classes), with counts.

**Limits.** One mailbox. The sidecar writes nothing to the mailbox. Outgoing mail is plain text with no
attachments and no HTML. Message bodies are deleted after `retain_bodies_days`.

## Web

**What it does.** Reads pages and searches the internet on behalf of agents. It is the only process that
fetches a URL someone else chose, and it keeps no cache; archived pages live in the daemon's database.

**Credentials.** A search provider key, stored as `web-search-api-key`, for the default `brave` provider.
For `searxng`, no key is needed; set `searxng_url` instead.

**Setup.**

1. Open System, Machine and the `web` document.
2. Switch `enabled` on. Choose `provider` (`brave` or `searxng`) and paste the key, or give the SearXNG URL.
3. Optionally list `trusted_hosts`: hosts whose extracted text may reach an agent as written, and only when
   you asked. The list is empty by default.
4. The **Web** page then has an address bar that reads an address or searches, an archive of everything
   read, and a record of how each page was fetched, including the trust rule that applied.

| Setting | Default |
|---|---|
| `fetch_timeout_seconds` | 20 |
| `max_page_bytes` | 2000000 |
| `retain_pages_days` | 30 |
| `pillar_search_enabled` | false |

**What agents can do.** `web_read` fetches a page and `web_search` searches. `pillar_search_enabled` is a
separate switch for searches an agent starts on its own with nobody watching, because the query leaves your
machine.

**Limits.** Without a search key, search fails. Pages beyond `max_page_bytes` are cut.

## Browser

**What it does.** Drives a real browser so agents can open sites, look at them and act. Sessions appear as
tabs in the **Web** page; a tab an agent drives is marked, and you can take the wheel or give it back.

**Credentials.** None are stored for the pillar. Logins live in browser profiles, and the list of sites an
agent may use is never written into a settings file: it grows only when you finish a login yourself.

**Setup.**

1. Open System, Machine and the `browser` document; switch `enabled` on.
2. The browser panel needs the Microsoft WebView2 Runtime on Windows. Without it the page tells you to
   install it and restart the app.
3. To let agents open a local dev server, add its origin to `local_origins` in the project's browser
   settings, for example `http://localhost:5173`. Only http or https on `localhost`, `127.0.0.1` or `[::1]`
   with an explicit port is accepted.
4. Under Web, Sessions you can open a window, take the wheel to log in yourself, and give it back. When a
   window you handed over closes, the app asks **Keep these?**: you grant read on the whole navigation chain
   (and optionally form submission on the final site) or none of it.
5. **Site grants** lists what each project may use and lets you revoke a grant, stop submissions or forget a
   profile.

| Setting | Default |
|---|---|
| `max_sessions` | 2 |
| `max_profiles` | 20 |
| `load_timeout_seconds` | 30 |
| `cache_size_mb` | 100 |
| `disk_budget_mb` | 3000 |

**What agents can do.** Browser tools include `browser_open`, `browser_look`, `browser_snapshot`,
`browser_act`, `browser_tabs`, `browser_handoff`, `browser_agent` and `browser_close`.

**Limits.** At most `max_sessions` live tabs, because they compete with a local model for the same
graphics card. Above `max_profiles` the sidecar refuses and names one to forget. The sidecar listens on
loopback only.

## Quota

**What it does.** Reads how much of each assistant subscription's usage window you have used, and shows it
in the notch at the top of the window and on the Accounts screen. It exists because the daemon itself does
not open connections off the machine.

**Credentials.** None to enter. It reads each vendor tool's own sign-in where that tool left it, for the
length of one request, and never stores it.

| Provider | Source | If it is unreadable |
|---|---|---|
| Claude | The vendor's usage endpoint, using Claude Code's token | Reported as unmeasured; sign in again in Claude Code |
| Codex | The newest rate-limit reading in Codex's own session files; no network | Reported as unmeasured |
| Gemini | The Code Assist usage endpoint, using Gemini CLI's token | Left out entirely when you never signed in |

**Setup.** Sign in to the assistant's own CLI. In System, Machine, the **Quota notch** panel has one switch
per subscription to hide or show it in the notch; this is a preference of the app, not of the daemon.
The **quota brake** in System, Limits uses the reading: see [Configuration](configuration.md).

**Limits.** A Codex figure is accurate as of the last time you ran Codex. Subscriptions never signed in on
this machine are not listed. Figures come from vendor endpoints that are not formally documented, so they
degrade to unmeasured rather than show a wrong number.

## Other sidecars

The `remote` sidecar is the gateway described in [Remote access](../../REMOTE_ACCESS.md). The `echo`
sidecar is a minimal test fixture, and `sidecars/lib/channelkit` is the shared library that Telegram is built on.
All of them show on System, Health, where an unhealthy one reports its last failure and offers a copy of its
output.
