<div align="center">

<img src="shell/src-tauri/icons/128x128@2x.png" alt="NucleOS" width="112" height="112">

# NucleOS

**Write the spec. NucleOS runs the agents, verifies the work and lands it. It only wakes you for the decisions that are yours.**

[![CI](https://img.shields.io/github/actions/workflow/status/zDud4s/nucleos/ci.yml?branch=master&label=gates)](https://github.com/zDud4s/nucleos/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Platforms](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-lightgrey)
![Status](https://img.shields.io/badge/status-pre--release-orange)

[How it works](#how-it-works) ·
[Why not just the agent CLI?](#why-not-just-the-agent-cli) ·
[Architecture](#architecture) ·
[Getting started](#getting-started) ·
[Development](#development) ·
[Security](#security) ·
[License](#license)

</div>

---

NucleOS is a local daemon for coding-agent CLIs. It turns a spec into a tree of
[Claude Code](https://docs.claude.com/en/docs/claude-code), [Codex](https://github.com/openai/codex)
or local-model ([Ollama](https://ollama.com)) agents, each working in its own git worktree, and the tree
survives restarts and dropped connections. A verification gate and a single merge queue land every
branch. Red gates, flaky failures and conflicts are handled by the daemon; only product, cost and
irreversible calls reach you, in the app, on Telegram or in your terminal.

> [!IMPORTANT]
> NucleOS is **pre-release software**. No release has been published yet (the release workflow and
> install scripts are described in [`RELEASING.md`](RELEASING.md)), so for now you build from
> source, and interfaces may change between commits. Windows is the primary platform; every commit
> is also built and tested on Linux and macOS in CI.

## How it works

1. **Write a spec.** You answer a spec session one question at a time until the design is pinned down.
   NucleOS keeps the answers as the spec the agents work from.
2. **Launch it.** `spec_finish` closes the session and `tree_launch` starts the tree (both are daemon
   tools your agent session calls). NucleOS creates the root node and the worktree it works in.
3. **A tree of agents works in parallel.** Each node decides for itself whether to execute or to split
   into children, and every node runs in its own git worktree. Nodes are daemon runs, so the tree
   resumes headless after a restart or a dropped connection.
4. **The verify gate runs.** When a node finishes, the scoped checks for what it touched run in the
   daemon, not in the agent. A red gate is retried once before anyone is asked.
5. **The merge queue lands it.** One branch at a time reaches `master`; agents never push. If `master`
   goes red, the merge is reverted and becomes an incident that launches its own fix tree.
6. **What is yours reaches you.** Owner decisions (product, cost, irreversible calls) and risky
   actions held for approval go to the app, Telegram or your terminal. Everything else keeps going.
   Answering wakes the tree where it stopped.

### In the app

The **Fleet** view shows every agent across your projects, live.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/fleet-dark.png">
    <img src=".github/readme/fleet-light.png" width="800" alt="The Fleet view with two demo projects. One shows an orchestrate-tdd run with finished children collapsed and two running executors, one on Claude Code and one on Codex with a type error in its output. The other shows chats, one waiting for the owner, and a nightly triage job running on a local Ollama model.">
  </picture>
</p>

**Waiting** is where decisions queue up: held tool calls, team actions, recruitment, contact merges and the git queue.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/waiting-dark.png">
    <img src=".github/readme/waiting-light.png" width="800" alt="The Waiting page showing 11 items waiting on a decision. The first section lists action approvals, each with the reason it was held, the exact command, recent commands from the run, and Approve, Decline (run continues) and Decline (stop run) buttons.">
  </picture>
</p>

**Autopilot** sets, per project, whether NucleOS stays off, watches in shadow mode or acts, and shows the brakes and the daily spend.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/autopilot-dark.png">
    <img src=".github/readme/autopilot-light.png" width="800" alt="The Autopilot page for the project bravo, with the Let it act mode selected, a stack of project cards, a daily spend bar at 4.10 of 5.00 dollars, Hold buttons for each trigger type and a running job.">
  </picture>
</p>

*Screenshots use the shell's preview mode with a fictional demo project.*

## Why not just the agent CLI?

| Capability | What NucleOS adds |
|---|---|
| **Durable agent trees** | Adaptive depth: a node executes or splits. Nodes are daemon runs and resume headless after a restart. |
| **Gate and merge queue in the daemon** | Agents never push. A red `master` is reverted and becomes an incident. The resolver retries a failed gate before asking a person. A risk classifier holds risky tool calls as proposals; in shadow mode a project only proposes and never acts. |
| **Decisions as a queue** | The tree stops only for owner calls. Everything waiting on you lands in one place to approve, reject or answer. |
| **Accounts and cost** | A multi-account pool per provider, quota-aware pause and resume, a model chosen per task, spend budgets and a kill switch. |
| **The agent lives on the tower** | Sessions are hosted by the daemon. Use them from a phone or laptop over Tailscale, with voice dictation. See [`REMOTE_ACCESS.md`](REMOTE_ACCESS.md). |

NucleOS is built with itself: its own specs run as agent trees and land through its own gate and
merge queue, so every feature above is exercised daily on this repository.

## Architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/architecture-dark.svg">
    <img src=".github/readme/architecture-light.svg" width="736" alt="Architecture diagram. The shell (Tauri v2 + React, a thin client that holds no state) talks HTTP and WebSocket over localhost with a bearer token to nucleos-core (Rust: scheduler, runs, classifier, git queue), the only writer of the SQLite database. nucleos-core spawns agent runners (Claude Code, Codex, local via Ollama), one per run, each in its own git worktree, and supervises the Go sidecars: email, web, browser, quota, remote and telegram (channel adapter).">
  </picture>
</p>

**Design invariants**

- Only the daemon writes the database. Sidecars never open it.
- Secrets are kept in the OS credential store (currently the Windows Credential Manager), never in
  plain files.
- The local API binds to localhost and requires a bearer token.
- Each integration is its own process and fails on its own.

The daemon is a Cargo workspace: `core/` plus the `nucleos-base`, `nucleos-app`, `nucleos-http` and `nucleos-daemon`
crates under `core/crates/`. The `nucleos-daemon` package builds the `nucleos-core` executable.

The module map and extension points are in [`core/MODULE_MAP.md`](core/MODULE_MAP.md) and
[`core/AGENTS.md`](core/AGENTS.md). The threat model is in [`THREAT_MODEL.md`](THREAT_MODEL.md).

## Getting started

### Prerequisites

| Tool | Version |
|---|---|
| Rust | Pinned in [`rust-toolchain.toml`](rust-toolchain.toml); installed by rustup |
| Go | 1.26 |
| Node.js | Current LTS |
| Python | 3.x, with `pyyaml` and `pytest` for the `hooks` gate: `python -m pip install pyyaml==6.0.3 pytest==9.2.0` (the CI pins) |
| Chromium-family browser | Chrome, Chromium or Edge for the `shell: csp` gate (on macOS, in `/Applications`), or set `NUCLEOS_CSP_BROWSER` to its executable |
| An agent runner | At least one: `claude` (Claude Code) or `codex` on `PATH` and logged in, or a local model served by Ollama |
| Tauri v2 | Platform prerequisites from [v2.tauri.app](https://v2.tauri.app/start/prerequisites/) |

Run `scripts/doctor.sh` to check your environment. It reports each missing tool and how to install
it. It also warns when `rustc` is not the version pinned in `rust-toolchain.toml`, which happens
when another Rust (for example Homebrew's) comes before `~/.cargo/bin` on `PATH`; put
`~/.cargo/bin` first.

<details>
<summary><strong>macOS notes</strong></summary>

- Known and left as is: `paths_equal` (`core/src/execution/worktree.rs`) compares paths
  case-sensitively off Windows, while APFS is case-insensitive by default.
- `scripts/gate-diff.sh` needs bash 4 or newer and macOS ships 3.2: `brew install bash`.

</details>

<details>
<summary><strong>Windows notes</strong></summary>

- Run the scripts from **Git Bash**. On many machines the `bash` on `PATH` is WSL, which does not
  have this toolchain.
- The tested Rust host is GNU: `rustup set default-host x86_64-pc-windows-gnu`.
- Install the Rust toolchain on a path without spaces. A space in the profile path breaks the GNU
  linker.

</details>

### Build and run

```sh
git clone https://github.com/zDud4s/nucleos.git
cd nucleos

# Daemon and sidecars
cargo build -p nucleos-daemon
scripts/build-sidecars.sh
cargo run -p nucleos-daemon
```

In a second terminal:

```sh
cd shell
npm install
npm run tauri dev
```

On Windows, use `powershell -File scripts/run-daemon.ps1` instead of `cargo run`. It runs a copy of
the binaries, so the running daemon does not lock the files your next build needs to replace.

### Add a project

Open **Projects** in the shell and add a repository. Onboarding installs the classifier hook in the
project; for Claude Code that means its `.claude/settings.json`. Until the project is onboarded,
autopilot will not act on it.

## Repository layout

| Path | Contents |
|---|---|
| [`core/`](core) | The daemon, `nucleos-core` (Rust), and its crates under `core/crates/` |
| [`core/hooks/`](core/hooks) | Source of the classifier hook, compiled into the daemon |
| [`sidecars/`](sidecars) | One Go module per integration |
| [`shell/`](shell) | Desktop client (Tauri + React) |
| [`scripts/`](scripts) | Quality gates, diagnostics, build and install helpers |

## Development

`scripts/gates.sh` defines what green means, and CI runs the same script:

```sh
scripts/gates.sh            # everything
scripts/gates.sh core       # one target: core | sidecars | shell | tauri | hooks | security | broker
```

What works on each operating system is tracked in [`PLATFORM_SUPPORT.md`](PLATFORM_SUPPORT.md).
Read [`CONTRIBUTING.md`](CONTRIBUTING.md) before opening a pull request.

## Security

Please do not report vulnerabilities in public issues. Use a
[private security advisory](https://github.com/zDud4s/nucleos/security/advisories/new) instead.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

The fonts bundled in [`shell/src/assets/fonts/`](shell/src/assets/fonts) are distributed under the
SIL Open Font License 1.1. Each licence file sits next to its font.
