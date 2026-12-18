//! `nucleos-core --push [<ref>]`: verify a frozen commit locally, self-fix, then fast-forward push it.
//!
//! The pipeline (all decisions live in [`engine`], all side effects behind [`env::PushEnv`], so the
//! tests run it against a fake and never touch git, python, the daemon or the network):
//!
//! 1. FREEZE: the ref is resolved to a SHA once and checked out in a dedicated worktree on branch
//!    `push/<short>`; commits that land on the ref afterwards are not part of this push.
//! 2. VERIFY: `scripts/push_gates.py` plans and runs the gates for that SHA (it retries a load flake
//!    once by itself).
//! 3. SELF-FIX: on a red, a fix run works in the frozen worktree with the failing log; at most
//!    [`engine::MAX_FIX_ROUNDS`] rounds, then nothing is pushed and ONE owner decision is raised.
//! 4. PUSH: the verified tip goes to `origin/master`, fast-forward only, never forced. If origin
//!    moved and the tip is not a descendant, it re-freezes on the new combination once.
//! 5. RETURN FIXES: the `push/<short>` branch lands in local master through the normal VCS queue.
//! 6. STATUS: one-line events plus the final verdict, written by [`status`] and read by `--push-status`.
//!
//! `crate::push_cli` is the thin entry point `cli::run_subcommand` calls.

pub mod args;
pub mod daemon;
pub mod engine;
pub mod env;
pub mod git;
pub mod real;
pub mod status;
