---
title: Troubleshooting
description: Answers to the failures a NucleOS user meets most often, from an unreachable daemon to a merge waiting on you.
---

This page is organised by symptom. Each answer names the screen where the symptom shows up and
what the app itself says about it. The app calls the daemon the "background service" in its own text;
this page uses both names for the same process.

For the architecture behind these answers see the [overview](../../README.md). For configuration
see [Configuration](configuration.md) and for connected services see [Integrations](integrations.md).

## The daemon

### The window says "daemon unreachable". What now?

The shell asked the daemon and got no answer. The screen says nothing is lost: the shell keeps
asking every few seconds and lets itself back in as soon as the daemon responds. There is nothing to
click. The usual causes are that the daemon was never started, or that it crashed or was stopped.

Start it again:

- On Windows, run `scripts/run-daemon.ps1` from the repository. It runs a copy of the binaries, so
  the running daemon does not lock the files your next build must replace.
- On Linux and macOS, `cargo run -p nucleos-daemon` from the repository root.
- If you enabled autostart on the **System** page, the **Daemon** panel there also holds a restart
  control.

If it starts and dies again, read the log (see [Where are the logs?](#where-are-the-logs)).

### The window says "reachable, not authorised". Why?

The daemon answered and refused this window's credential. The daemon token is rotated when the daemon
restarts, and a window that was open across the restart still holds the old one. Waiting does not
clear it. Restart NucleOS so the shell reads the current token.

The app tests reachability before authorisation: a dead daemon is reported as unreachable even if a
stale token error is also pending, because restarting the app would not fix a process that is not
running.

### A page says "Could not read ...: the background service may be stopped".

That is one panel failing to load, not the whole window. Most pages show this message with a retry
button when their request fails. If the whole window works otherwise, retry once. If several panels
show it, the daemon is struggling: check the **System** page, whose headline sums up the health
readout.

### The health readout says a subsystem is degraded or down. How trustworthy is that?

The readout is bounded: each probe has a short timeout and the whole readout is budgeted at one
second, so a slow machine can report a timeout rather than a measurement. Two limits are worth
knowing:

- A sidecar that is running but wedged reads as healthy, because the daemon watches processes, not
  progress.
- A subsystem that is switched off never drags the overall state down. An optional integration you
  have not configured is not a fault.

## Sidecars

### A sidecar shows as down or restarting.

Open **System** and find the **Sidecars** panel. Each row shows the name, the state, when it started,
how many times it has restarted, and its last output line. A failure, when there is one, appears in
red above that line, with its time. The daemon distinguishes three situations:

- **Running**: the process was started and has not been seen to exit.
- **Restarting**: it ran and died. The daemon waits out a backoff and starts it again, so a
  restart count that keeps climbing means the sidecar dies each time. Read its last output line.
- **Never started**: usually the binary was never built.

For the third case, build the sidecars. The daemon looks for `nucleos-<name>` next to its own
executable, or in the directory named by `NUCLEOS_SIDECAR_DIR` when that is set:

```sh
scripts/build-sidecars.sh
```

Then use the **Restart** button on the sidecar's row. It asks for a second click to confirm.

### The email, web, browser or quota features are empty.

These are separate sidecar processes, each failing on its own. Check the Sidecars panel for that
name first. If the sidecar is running but its feature is not configured, the integration page for it
(see [Integrations](integrations.md)) says what is missing. A failing poller keeps the process alive and logs
the failure, so the last output line on the row is where to look.

### A messaging channel shows "Offline", "Incompatible" or "Not configured".

Each channel card has a Status tile with one of five states:

| State | Meaning |
|---|---|
| Not configured | The channel is missing what it needs to start. |
| Starting | The daemon is waiting for the adapter to say hello. |
| Connected | Connected and delivering. |
| Offline | Not connected right now. The outbox holds what is waiting and delivers it later. |
| Incompatible | The adapter spoke a contract version the daemon refused (`contract_version` conflict, HTTP 409). Update the adapter, then restart it. |

An offline channel can still be chosen as your primary channel, because the outbox keeps what is sent.

## Pairing

### My pairing code expired, or says too many wrong attempts.

The pairing dialog shows the code, a command to send to the bot, and a countdown. It then ends in one
of three ways, each with a **Get a new code** button:

- the code expired;
- there were too many wrong attempts, so the code is not valid any more;
- a newer code replaced this one.

While the dialog waits it shows how many attempts are left. Generate a fresh code and send the
command from the conversation you want to pair. See [Communication](communication.md) for what a
paired conversation can do.

### The dialog shows a code, but the bot never answers.

Two things to check. If the channel card reads Offline, the bot only answers once the adapter is back
online. The code stays valid until it expires, so restart the sidecar from the System page and
send the command again. If the dialog reports that the background service could not be reached for
the pairing status, the daemon is down: see the first section.

## Runs

### A run or a whole tree has stopped moving. Is it stuck?

Often it is waiting for you, and that is not a fault. A tree stops only for decisions that are yours.
Before assuming a hang, check these in order:

1. **The Waiting page.** Questions agents asked, actions held for approval, and git requests all
   collect there. The Home view also counts how many decisions are waiting. Answering wakes the tree
   where it stopped.
2. **The kill switch.** While it is engaged the app shows "kill switch engaged: nothing autonomous
   starts". Releasing it takes two clicks. See [Autopilot](autopilot.md).
3. **The quota brake and spend limits.** See the next section.
4. **The project's autopilot mode.** A project in shadow mode can plan but cannot act, so work
   dispatched to it produces a plan and nothing else. Onboarding must also have installed the
   classifier hook in the project, or autopilot will not act on it. See [Projects](projects.md).

Nodes are daemon runs, so a tree resumes headless after a daemon restart or a dropped connection.
You do not need to relaunch it.

### An agent's command output is cut off. Where is the full text?

Output filtering keeps a run's raw command output on disk, in a directory named after the run id under
`run-output` in the data directory. The condensed output an agent sees ends with a line pointing to the
`full.log` file there. Those directories are cleaned when the run is gone or ended long enough ago.

### An action is held and an agent is waiting. What do I do?

The risk classifier holds risky tool calls as proposals. Open the Waiting page, read the command and why
it was held, and press **Approve** or **Decline**. Nothing happens until you do. A decision that needs
a passkey says so and does nothing until you confirm.

## Merges

### A merge is waiting for my approval.

On the Waiting page, the **Git requests waiting on you** group lists them. Two statuses ask something
of you:

- `awaiting_owner`: the change touches the test map, so approve it to let it land.
- `blocked`: submit the request again.

The page shows "Git queue clear" when nothing needs you.

### A merge is "escalated" because of a conflict.

The merge queue met a conflict it could not carry and escalated it. The row says which branches and
files are involved and who is resolving it. What you should do depends on its next-step line:

- An agent is handed the conflict within a minute, so there is nothing to do yet.
- A resolution run is working on it: nothing to do, unless the row says it waits on your approval
  (`awaiting_approval`), in which case approve it.
- The resolution finished but its gate did not pass, or its worktree is gone: the queue will not
  land it. Open the run, land it by hand, or put the request away if the merge no longer matters.
- The merge was itself a resolution landing and conflicted again: no agent is given it. Resolve it by
  hand, or put it away.

Agents never push; the queue lands one branch at a time. If the main branch goes red after a landing,
the merge is reverted and becomes an incident that launches its own fix tree.

## Cost and quota

### Autonomous work paused and says nothing broke. Is it the quota?

The **System** page has two relevant panels.

**Quota brake.** When the usage of a provider passes either configured level (the "Pause above ..." fields, one of them for the 5 hour window), new autonomous work waits until that window resets. Only that provider's windows count.
The switch is "Enable quota brake", and the levels are the "Pause above ..." fields. The quota notch at
the top of the window shows the same readings. When the quota sidecar cannot be reached, the notch
shows the last known figures and marks them stale rather than implying they are current.

**Spend limits.** "Window limit" and "Hourly limit" are dollar ceilings; an empty field means no
ceiling. The row shows what has been spent against each. A project that keeps stopping at its ceiling needs the limit raised or the window to move on.

Teams carry their own ceilings as well (rounds, parallelism and a dollar budget). See [Teams](teams.md).

### The quota notch shows nothing for a provider.

The quota sidecar only reads a vendor when that vendor's CLI is signed in on this machine. With no CLI
signed in it makes no outbound call and reports the provider as unmeasured. Sign in to the CLI, and the
reading appears.

## Logs

### Where are the logs?

All daemon logs live in a `logs` folder inside the data directory. The data directory is the per-user
local application data folder for NucleOS, unless the `NUCLEOS_DATA_DIR` environment variable points
elsewhere.

| File | What it holds |
|---|---|
| `nucleos-core.log` | The daemon's own log. It rotates by size: older content moves to `.log.1` through `.log.4`. |
| `nucleos-supervisor.log` | The supervisor started by the Windows logon task, kept apart from the daemon's log because two writers would race on the rotation. |
| `run-output/<run id>/full.log` | Raw command output of one run, in the data directory itself. |

The daemon pipes each sidecar's output into its own log, with
standard error at warning level and standard output at info level. Their last line and last failure
also appear on the System page. Set `RUST_LOG` before starting the daemon to change how much it logs.

### How do I check my environment before filing a problem?

Run `scripts/doctor.sh`. It reports each missing tool and how to install it.
