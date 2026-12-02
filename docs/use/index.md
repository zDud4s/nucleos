---
title: Use
description: What NucleOS is, how to reach it remotely, and which platforms it supports.
---

NucleOS is a desktop app: you write a spec, and it runs coding agents against it, verifies the
work and lands it. The pieces are a Rust daemon (`core/`), Go sidecars
(`sidecars/`) and a Tauri/React shell (`shell/`).

- [Overview](../../README.md) — what NucleOS does and how to get started.
- [Projects](projects.md) — add a project and follow work from a run to a landed merge.
- [Autopilot](autopilot.md) — how NucleOS works on its own and when it asks you.
- [Teams, councils and the fleet](teams.md) — work with several agents at once.
- [Communication](communication.md) — Chats, Channels, Mail, Voice, Feed, Contacts and Calendar.
- [Knowledge](knowledge.md) — the Brain screen, Files and the distiller.
- [Integrations](integrations.md) — email, Telegram, web, browser and quota sidecars.
- [Configuration](configuration.md) — settings, accounts, budgets and per-project documents.
- [Remote access](../../REMOTE_ACCESS.md) — reach your desktop from a phone or another machine
  through the gateway in `sidecars/remote/`.
- [Platform support](../../PLATFORM_SUPPORT.md) — what works on Windows, Linux and macOS.
- [Troubleshooting](troubleshooting.md) — fixes for the failures users meet most often.

For the security model behind remote access, see the [threat model](../../THREAT_MODEL.md).
