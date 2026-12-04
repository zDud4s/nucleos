//! Keeps a project's `memory.md` and `decisions.md` (in the state dir) inside a token budget, in
//! code rather than prose (spec 2026-11-08-workflow-auto-afinacao-design, section 4 and phase 3).
//!
//! **Budget.** Per file, in estimated tokens (`plan::estimate_tokens`, 4 bytes a token). The value
//! is a declared parameter the caller reads and passes in (`run::resolve_budget`); this module
//! knows no parameter key. With nothing declared it is `DEFAULT_BUDGET_TOKENS` (2000).
//!
//! **What leaves.** A file is split into entries (`## ` sections, or top-level bullets when there
//! is no `## `). The preamble and any entry holding `<!-- pin -->` never leave. The rest leave
//! lowest score first until the file fits, ties broken by file position (older first).
//!
//! **"Earns its place" signal.** Per entry, a reference count plus the time of the last reference
//! (`usage::UsageTable`, kept in `memory-usage.json`). Briefs, recall and runs call
//! `UsageTable::record(key_of(first line), now)` when they surface an entry. The score is
//! `refs * 0.5^(days since last use / 30)`: a reference a month old counts half, an entry nothing
//! ever referenced scores 0 and leaves first. The key hashes only the first line, so editing an
//! entry's body keeps its history.
//!
//! **Safety.** Removed entries are appended to `memory-archive.md` (each under a
//! `<!-- archived vN at <time> from <file> -->` header, N numbering the compaction) BEFORE the live
//! file shrinks, and every write is atomic, so a crash can duplicate an entry but never lose one.
//! Nothing is ever deleted: `run::restore` moves entries back (all, one version, or one entry).
//! A state dir inside a git work tree is refused, so tracked files are never touched.
//!
//! Wiring: a daemon tick calls `run::tick(state_dir, resolve_budget(declared), now)`.

pub mod plan;
pub mod run;
pub mod usage;
