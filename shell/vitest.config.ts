import { defineConfig } from "vitest/config";
import { fileURLToPath } from "node:url";

// Node 25+ ships a built-in Web Storage global. Without `--localstorage-file` its
// `localStorage` getter warns and returns undefined, and being a global accessor it
// shadows the happy-dom/jsdom one, so `localStorage.clear()` threw in ~900 tests on
// Node 26. Turning the built-in off lets the DOM environment define its own storage.
// Guarded because a node that does not know the flag (< 22.4) refuses to start.
const webstorageOff = process.allowedNodeEnvironmentFlags.has("--no-experimental-webstorage")
  ? ["--no-experimental-webstorage"]
  : [];

export default defineConfig({
  /**
   * The third place the `@/` alias has to be spelled out.
   *
   * `tsconfig.json` teaches it to TypeScript, `vite.config.ts` to the bundler,
   * and this file to the test runner — vitest reads its own config and inherits
   * nothing from the other two. Components copied from a registry import by
   * `@/lib/cn`, so without this line every suite that renders one fails to
   * resolve rather than to assert, which reads like a missing file.
   */
  resolve: {
    alias: { "@": fileURLToPath(new URL("./src", import.meta.url)) },
  },
  test: {
    // jsdom, not node: the safety interlocks this app is made of — the two-step
    // confirm, the approval queue, the token handshake — are components, and a
    // node-only runner can test the arithmetic around them but never the click.
    //
    // happy-dom rather than jsdom because it is cheaper to build per file. Measured 2026-10-08
    // on the full suite under the same load: 232s wall with 885s of environment time on jsdom,
    // 186s and 366s on happy-dom. Files that depend on a behaviour only jsdom has (a missing
    // clipboard, layout numbers, attribute types) opt back in with `@vitest-environment jsdom`.
    // Files that render nothing use `@vitest-environment node`.
    environment: "happy-dom",
    include: ["src/**/*.test.{ts,tsx}"],
    setupFiles: ["src/test-setup.ts"],
    // vitest 4's default pool auto-selection fails to collect any suite on
    // vite 7.3 + Node 24 ("failed to find the current suite" / reading
    // 'config' of undefined). Pinning the pool explicitly sidesteps it.
    pool: "forks",
    execArgv: webstorageOff,
    // Nine times the default; the same value as `src/test-setup.ts`, which says
    // how it pairs with the query budget. Insurance, and NOT a diagnosis — the
    // difference matters, because the next person to read this should not think
    // the intermittent failure was understood.
    //
    // What is known: the gate went red on 2026-08-16 in `Runs.test.tsx`, a file
    // nobody had touched, with "Test timed out in 5000ms". The same file on its
    // own, seconds later, passed 11 tests in 4.5s — 0.9s of it inside tests.
    // Nothing about that test is near five seconds when the machine is quiet.
    //
    // What was GUESSED and then failed to reproduce, twice: load. The failing
    // run had a vite dev server up and the suite's jsdom environments cost 258s
    // to build against the usual 196s, which reads exactly like starvation.
    //
    //   - Re-run with a dev server watching the whole project: environments at
    //     769s, three times the contention of the failure. 445 passed.
    //   - Re-run six times with `cargo test -p nucleos-core` running beside it
    //     — the load that DID reproduce the sibling flake in `2db836f`, which
    //     measured 8 failures in 20 that way. 6 of 6 passed, environments up to
    //     434s, transform up to 288s.
    //
    // And none of that was a quiet machine to begin with: this repo is worked
    // in from a dozen worktrees at once, and at the time of the experiment four
    // other sessions were compiling and testing on the same box. So the suite
    // has now survived ~16 contended runs at the old limit without a timeout,
    // and load is not sufficient to explain the one failure that happened.
    //
    // Which means the trigger is still unknown. The next move is to TRAP it
    // rather than chase it — keep the failing run's full log when it next
    // happens — because a one-in-twenty that survives sixteen tries is not
    // going to be cornered by a seventeenth.
    //
    // It was 15s until ticket #536, when a loaded machine went past that too
    // (load again inferred, not reproduced). The margin is kept because it is
    // not paid for unless it is needed: a timeout costs nothing when nothing
    // times out, 45s still fails a test that is genuinely stuck, and a red gate
    // that is not a defect costs more than a slow test — it teaches everyone to
    // re-run rather than to read.
    testTimeout: 45_000,
  },
});
