---
title: Use
description: Install and run NucleOS, reach it remotely, and check platform support.
---

NucleOS is a desktop app: you write a spec, and it runs coding agents against it, verifies the
work and lands it on your branch. The pieces are a Rust daemon (`core/`), Go sidecars
(`sidecars/`) and a Tauri/React shell (`shell/`).

- [Overview](../../README.md) — what NucleOS does and how to get started.
- [Remote access](../../REMOTE_ACCESS.md) — reach your desktop from a phone or another machine
  through the gateway in `sidecars/remote/`.
- [Platform support](../../PLATFORM_SUPPORT.md) — what works on Windows, Linux and macOS.

For the security model behind remote access, see the [threat model](../develop/threat-model.md).
