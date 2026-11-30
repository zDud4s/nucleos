---
title: Develop
description: Contribute to NucleOS, release it, and find your way around the code.
---

The repository is a monorepo: the Rust daemon in `core/`, Go sidecars in `sidecars/`, and the
Tauri/React shell in `shell/`. Start with these pages.

- [Contributing](../../CONTRIBUTING.md) — setup, gates and conventions.
- [Releasing](../../RELEASING.md) — how a version is cut and published.
- [Module map](../../core/MODULE_MAP.md) — one row per Rust file under `core/src` and
  `core/crates/*/src`; `scripts/check_invariants.py` keeps it in sync.
- [Core invariants](../../core/AGENTS.md) — the rules `core/` code must keep.
- [Threat model](../../THREAT_MODEL.md) — what NucleOS defends against.
- [Shell](../../shell/README.md) — building and running the UI.
- [Design system](../../shell/DESIGN.md) — the tokens in `shell/src/tokens.css` and how they are used.
