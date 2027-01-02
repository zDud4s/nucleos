#!/usr/bin/env bash
# Run every gate this repo treats as its definition of green, for all three stacks.
#
# These commands used to live only in people's shell history, which is how a red suite and an
# AGENTS.md claiming "green" managed to coexist. This script is where they live now, and
# `.github/workflows/ci.yml` calls it rather than repeating them — one definition of green, run in
# two places.
#
# The gate stops at its first red step and names the steps it skipped (owner's call, 2026-10-08).
# Running on used to be the rule, so that one run reported every failure, but 11 of the 12 gates in
# the broker log were red and kept going: one ran a 36-minute test suite after clippy had already
# failed, holding a build slot that every other worktree was waiting for. NUCLEOS_GATE_KEEP_GOING=1
# restores the old behaviour for a run that wants the whole list.
#
# Usage: scripts/gates.sh [core|sidecars|shell|site|tauri|hooks|security|broker|all]   (default: all)
set -uo pipefail

# A gate reads nothing. A daemon started without a console hands down a dead stdin handle, and every
# Python `subprocess` under this script then dies with WinError 6: a false red.
exec </dev/null

failures=""
skipped=""
# Steps the broker never admitted (heavy.py exit 75: the queue wait ran out and the command did not
# run). Not failures: with no real red the gate exits 75 so the daemon requeues the unit.
unadmitted=""

# Every step's output is streamed exactly as it always was AND kept, so that a red step's own last
# lines can be repeated under its name in the closing summary. The daemon hands the node that must
# answer a red gate only the last 4096 bytes of its output (`GATE_OUTPUT_TAIL` in core/src/job.rs),
# and the summary is the one part of the output certain to be inside them. Job 27, 2026-09-14:
# `core: fmt` failed first and `core: test` then printed about a megabyte, so the retry saw
# `core: fmt` only as a name in a list and never rustfmt's diff. Beside an unrelated flaky test it
# decided the red was not its own, left the file unformatted, and the next gate failed on fmt again.
#
# Twelve lines of at most 200 bytes, and no more than 800 bytes per step all told: three red steps
# — every step `core` has — come to about 2.5 KB with their labels, well inside that tail.
summary_lines=12
summary_width=200
summary_bytes=800
# Beside that tail, a step that "could not compile" also gets its first compiler diagnostic
# (`compile_diagnostic`, #820), in its own budget and only once per gate, so the summary stays
# inside the daemon's 4096 bytes.
diag_bytes=700
diag_shown=""

# One file, overwritten by each step: only the step that has just run is ever read back.
captures="$(mktemp -d 2>/dev/null)" || captures=""
trap 'rm -rf "$captures"' EXIT

# Persist a step's whole capture, because the kept tail (and the daemon's 4096 bytes) cannot hold a
# failing test's panic text. Red steps' logs go to `gate-logs/failed/`, the rest to `gate-logs/`, and
# each keeps its own newest 40: a red log must not be rotated away by the green ones that follow it
# (#820), including those pruned by an older gates.sh in another worktree, which only looks at
# `gate-logs/*.log`. Every failure here is swallowed, so a full disk or an odd filesystem can never
# turn a green step red or change an exit code.
#
# While a step runs, its output also goes to `gate-logs/running/` (`start_log`), so a step that hangs
# and is killed still leaves what it printed. `save_log` replaces that file with the one above.
log_path() {
  # log_path <subdir> <label>: sets `logs` (the directory) and `path`, stamped now.
  local home name
  if [ -n "${NUCLEOS_DEV_HOME:-}" ]; then
    home="$NUCLEOS_DEV_HOME"
  elif [ -d /c/nucleos-dev ]; then
    home=/c/nucleos-dev
  else
    home="${TMPDIR:-/tmp}"
  fi
  logs="$home/scratch/gate-logs$1"
  name="$(printf '%s' "$2" | tr -c 'A-Za-z0-9._-' '_')"
  path="$logs/$(date -u +%Y%m%dT%H%M%SZ)-$$-$name.log"
}

prune_logs() {
  # Newest first by name (the UTC stamp leads), so everything past the 40th goes.
  ( ls -1 "$1"/*.log 2>/dev/null | sort -r | tail -n +41 | while IFS= read -r old; do rm -f "$old"; done ) 2>/dev/null || true
}

start_log() {
  # start_log <label>: sets `live` to the file the step's output is teed into, or /dev/null.
  local logs path
  live=/dev/null
  log_path /running "$1"
  { mkdir -p "$logs" && : >"$path"; } 2>/dev/null || return 0
  live="$path"
  prune_logs "$logs"
}

save_log() {
  # save_log <label> <capture> <status>
  local label="$1" capture="$2" status="$3" sub="" logs path
  [ "$capture" = /dev/null ] && return 0
  [ "$status" -ne 0 ] && [ "$status" -ne 75 ] && sub=/failed
  log_path "$sub" "$label"
  {
    mkdir -p "$logs" && cp "$capture" "$path"
  } 2>/dev/null || return 0
  [ "${live:-/dev/null}" != /dev/null ] && rm -f "$live" 2>/dev/null
  prune_logs "$logs"
  [ "$status" -ne 0 ] && printf 'full log: %s\n' "$path"
  return 0
}

vitest_only_start_timeouts() {
  # vitest_only_start_timeouts <capture>: true only when a red vitest run's output shows nothing
  # wrong but workers that did not start or answer in time: no failed test or file, and every
  # unhandled error is one of the pool's own timeouts. It matches vitest 4's report with the colour
  # codes removed, and anything it does not recognise (or a report cut short) answers false.
  # It never decides a verdict: `run` only uses it to run the suite a second time.
  LC_ALL=C awk '
    function close_block() {
      if (open && (head == "" || (wrapper && !cause))) bad = 1
      open = 0
    }
    BEGIN { timeout = "(\\[vitest-pool\\]: Timeout starting [A-Za-z]+ runner\\.|\\[vitest-pool-runner\\]: Timeout waiting for worker to respond)$" }
    { gsub(/\r/, ""); gsub(/\033\[[0-9;]*m/, "") }
    /⎯/ {
      title = $0
      gsub(/⎯/, "", title); gsub(/^ +| +$/, "", title)
      if (title ~ /^(Failed Suites|Failed Tests|Unhandled Rejection|Source Errors|Startup Error)/) bad = 1
      if (title == "Unhandled Errors") { section = 1 }
      else if (section) {
        close_block()
        if (title == "") section = 0
        else if (title == "Unhandled Error") { open = 1; head = ""; wrapper = 0; cause = 0; blocks++ }
        else bad = 1
      }
      next
    }
    /^ +Test Files  / { files++; if ($0 ~ /failed/) bad = 1 }
    /^ +Tests  / { tests++; if ($0 ~ /failed/) bad = 1 }
    /^ +Errors  +[0-9]+ errors?/ { counted = $2 + 0 }
    /^Vitest caught [0-9]+ unhandled errors? / { caught = $3 + 0 }
    open && head == "" && $0 !~ /^[[:space:]]*$/ {
      head = $0
      if ($0 ~ /^Error: \[vitest-pool\]: Failed to start [A-Za-z]+ worker for test files .*\.$/) wrapper = 1
      else if ($0 !~ ("^Error: " timeout)) bad = 1
      next
    }
    open && /^Caused by: / { if ($0 ~ ("^Caused by: Error: " timeout)) cause = 1; else bad = 1 }
    END {
      close_block()
      exit !(!bad && files && tests && caught > 0 && counted == caught && blocks == caught)
    }' "$1" 2>/dev/null
}

nextest_only_spawn_enoent() {
  # nextest_only_spawn_enoent <capture>: true only when a red nextest run's output shows nothing
  # wrong but test executables that could not be spawned because the file was gone (os error 2,
  # ticket #694: the exe existed at list time and not at spawn time): at least one such spawn
  # error, no other os error, no test that failed, timed out or crashed, no compile error, and a
  # summary line whose only red count is the exec failures. Anything it does not recognise, or a
  # report cut short, answers false. It never decides a verdict: `run` only uses it to run the step
  # a second time.
  LC_ALL=C awk '
    { gsub(/\r/, ""); gsub(/\033\[[0-9;]*m/, "") }
    /error spawning child process/ { spawn++ }
    /\(os error [0-9]+\)/ { if ($0 ~ /\(os error 2\)/) enoent++; else bad = 1 }
    /^ *(error(\[E[0-9]+\])?: could not compile|error\[E[0-9]+\])/ { bad = 1 }
    /^ *[A-Z][A-Z0-9 -]*[A-Z0-9] +\[ *[>0-9.:]+s\]/ {
      tok = $0
      sub(/^ */, "", tok); sub(/ *\[.*$/, "", tok)
      if (tok !~ /^(START|PASS|SLOW|SKIP|LEAK|EXECFAIL|EXEC FAIL)$/) bad = 1
    }
    /^ *Summary +\[/ {
      summaries++
      line = $0
      gsub(/[0-9]+ (exec failed|failed to start)/, "", line)
      if (line ~ /[0-9]+ (failed|timed out|flaky|signaled|leaky)/) bad = 1
      if ($0 !~ /[0-9]+ (exec failed|failed to start)/) bad = 1
    }
    END { exit !(!bad && spawn > 0 && enoent > 0 && summaries == 1) }' "$1" 2>/dev/null
}

spawn_enoent_diagnosis() {
  # spawn_enoent_diagnosis <capture>: say which target dir and executables were involved and
  # whether they exist now, so a recurrence of #694 can be traced. Never fails.
  local capture="$1" tdir="${NUCLEOS_TARGET_DIR:-}" path n=0
  printf 'diagnosis: target dir: %s\n' "${tdir:-unset (cargo default)}"
  if [ -n "$tdir" ]; then
    for path in "$tdir" "$tdir/debug" "$tdir/debug/deps"; do
      if [ -e "$path" ]; then printf 'diagnosis:   exists:  %s\n' "$path"; else printf 'diagnosis:   MISSING: %s\n' "$path"; fi
    done
  fi
  while IFS= read -r path; do
    [ "$n" -ge 5 ] && break
    n=$((n + 1))
    if [ -e "$path" ]; then printf 'diagnosis:   executable exists now: %s\n' "$path"; else printf 'diagnosis:   executable MISSING now: %s\n' "$path"; fi
  done < <(grep -Eo '[^ "'\''=]*[Dd]ebug[/\\]deps[/\\][^ "'\'']+\.exe|[^ "'\''=]*debug/deps/[^ "'\'']+' "$capture" 2>/dev/null | sort -u)
  [ "$n" -eq 0 ] && printf 'diagnosis:   the output names no executable path\n'
  return 0
}

cargo_only_sccache_transport() {
  # cargo_only_sccache_transport <capture>: true only when a cargo step "could not compile" and the
  # output shows nothing wrong but sccache losing its server (#820, #805, #64): at least one sccache
  # line naming a transport or server fault, no `error[E....]`, no source-located error, and no
  # `error` line other than cargo's and nextest's own "it failed" ones. Anything it does not
  # recognise answers false, so a real compile error is never retried. It never decides a verdict:
  # `run` only uses it to run the step a second time.
  LC_ALL=C awk '
    { gsub(/\r/, ""); gsub(/\033\[[0-9;]*m/, ""); low = tolower($0) }
    /could not compile/ { compile = 1; if ($0 ~ /previous (error|warning)/) bad = 1 }
    /error\[E[0-9]+\]/ { bad = 1 }
    /\.rs:[0-9]+:[0-9]+: *(fatal )?error/ { bad = 1 }
    /^error/ && !/^error: could not compile / && !/^error: command .* exited with / && !/^error: test run failed/ { bad = 1 }
    low ~ /^[ \t]*sccache: / && low ~ /error reading compile response|failed to read response header|data to or (receive data )?from server|(connect|connecting) to server|server startup failed|timed out waiting for server|os error (10053|10054|10061)/ { transport = 1 }
    END { exit !(compile && transport && !bad) }' "$1" 2>/dev/null
}

run() {
  # run <label> <dir> <command...>
  local label="$1" dir="$2" capture=/dev/null live=/dev/null status started retried="" workers diag rerun="" listed kept
  shift 2
  [ -n "$captures" ] && capture="$captures/step"
  printf '\n=== %s ===\n' "$label"
  # A step the broker never admitted stops the gate even under KEEP_GOING: the machine is saturated,
  # so every later heavy step would wait out its own queue timeout too. Exit 75 early instead.
  # One exception (NUCLEOS_GATE_NO_FAIL_FAST=1): `core: invariants` red on failing tests alone does not
  # skip `core: test`, so one gate reports the failures of both. A compile error still skips it.
  # The declared unique keys collide (e.g. a duplicate migration version, which makes every DB test
  # panic): under KEEP_GOING too the suite is not worth a broker slot.
  if [ "$label" = "core: test" ] && [ -n "${unique_keys_red:-}" ]; then
    printf 'skip %s: core: cheap check: unique keys failed (two files claim one key)\n' "$label"
    skipped="$skipped  $label"$'\n'
    return 0
  fi
  if [ -n "$unadmitted" ] || { [ -n "$failures" ] && [ "${NUCLEOS_GATE_KEEP_GOING:-0}" != 1 ] \
      && ! { [ "$label" = "core: test" ] && [ -n "${invariants_tests_red:-}" ]; }; }; then
    printf 'skip %s\n' "$label"
    skipped="$skipped  $label"$'\n'
    return 0
  fi
  # The trusted gates.sh (see `gate_trusted_root`) may name a script this branch predates. One the
  # branch's own gates.sh never mentions is not there to run; one it does mention stays red.
  if [ -n "${gate_trusted_root:-}" ]; then
    local arg
    for arg in "$@"; do
      case "$arg" in scripts/*) ;; *) continue ;; esac
      if [ ! -e "$dir/$arg" ] && ! grep -qF -- "$arg" "$repo_root/scripts/gates.sh"; then
        printf 'not in this branch, step not run: %s\n' "$arg"
        return 0
      fi
    done
  fi
  # stderr joins stdout on its way into `tee`, because the kept lines need both in the order they
  # were printed: rustfmt's diff goes to one and cargo's `error:` to the other. The daemon already
  # reads the two as one stream. The cost: a step that leaves a background process holding its
  # output now holds the gate until that process lets go, since `tee` waits for every writer.
  # A heavy cargo subcommand takes a build slot (see `slot_run`; check|clippy pass through it
  # without one). It is decided HERE and not written on each gate line, because the classifier
  # test reads those lines as plain commands.
  # The same goes for the other heavy steps (tsc, npm test, go test/vet): they reach the machine-wide
  # broker through `heavy_run`, which falls back to today's behaviour when no broker is present.
  if [ "$1" = cargo ]; then
    case "$2" in build|check|clippy|test|nextest|run|doc) set -- heavy_run "$@" ;; esac
  elif [ "$1" = npx ] && [ "$2" = tsc ]; then
    set -- heavy_run "$@"
  elif [ "$1" = npx ] && [ "$2" = vitest ]; then
    set -- heavy_run "$@"
  elif [ "$1" = npm ] && [ "$2" = test ]; then
    set -- heavy_run "$@"
  elif [ "$1" = go ]; then
    case "$2" in test|vet) set -- heavy_run "$@" ;; esac
  fi
  started="$SECONDS"
  [ "$capture" != /dev/null ] && start_log "$label"
  ( cd "$dir" && "$@" ) 2>&1 | tee "$capture" "$live"
  status="${PIPESTATUS[0]}"
  # heavy.py's failed-first may have re-run only the tests that failed last time. A tree gate
  # (NUCLEOS_GATE_NO_FAIL_FAST=1) must not go green on that: the step runs again in full and that
  # verdict is taken. The retries below then judge the full run. A red narrowed run stays red.
  if [ "${NUCLEOS_GATE_NO_FAIL_FAST:-}" = 1 ] && [ "$status" -eq 0 ] \
      && grep -q 'heavy: PARTIAL pass' "$capture" 2>/dev/null; then
    rerun="only the previously failing tests had re-run (PARTIAL pass)"
    save_log "$label partial pass" "$capture" "$status"
    printf '\nfull run %s: %s; running the whole step\n' "$label" "$rerun"
    ( cd "$dir" && NUCLEOS_HEAVY_FULL=1 && export NUCLEOS_HEAVY_FULL && "$@" ) 2>&1 | tee "$capture"
    status="${PIPESTATUS[0]}"
  fi
  # A loaded machine can leave `shell: test` red with every test passing, because a fork did not
  # start within vitest's own time limit. Then, and only then, the whole suite runs once more with
  # fewer workers and that second status is the verdict. NUCLEOS_HEAVY_FULL=1 keeps the broker from
  # narrowing the second run to a subset.
  if [ "$label" = "shell: test" ] && [ "$status" -ne 0 ] && [ "$status" -ne 75 ] \
      && vitest_only_start_timeouts "$capture"; then
    workers=2
    [ "${VITEST_MAX_WORKERS:-}" = 1 ] && workers=1
    retried="the first run exited $status on vitest worker start/response timeouts only"
    save_log "$label first try" "$capture" "$status"
    printf '\nretry %s: %s; running the suite once more with VITEST_MAX_WORKERS=%s\n' "$label" "$retried" "$workers"
    start_log "$label"
    ( cd "$dir" && export VITEST_MAX_WORKERS="$workers" NUCLEOS_HEAVY_FULL=1 && "$@" ) 2>&1 | tee "$capture" "$live"
    status="${PIPESTATUS[0]}"
  fi
  # Ticket #694: a test executable that vanished between nextest's list and its spawn leaves the
  # step red with no test failed. Then, and only then, say what was involved and run the step once
  # more; that second status is the verdict.
  if { [ "$label" = "core: test" ] || [ "$label" = "core: invariants" ]; } \
      && [ "$status" -ne 0 ] && [ "$status" -ne 75 ] && nextest_only_spawn_enoent "$capture"; then
    retried="the first run exited $status on test executables that could not be spawned (os error 2) only"
    save_log "$label first try" "$capture" "$status"
    spawn_enoent_diagnosis "$capture"
    printf '\nretry %s: %s; running the step once more\n' "$label" "$retried"
    start_log "$label"
    ( cd "$dir" && NUCLEOS_HEAVY_FULL=1 && export NUCLEOS_HEAVY_FULL && "$@" ) 2>&1 | tee "$capture" "$live"
    status="${PIPESTATUS[0]}"
  fi
  # Ticket #820: a compile that failed only because sccache dropped it says nothing about the
  # source. Then, and only then, a cargo core step runs once more; that second status is the verdict.
  if [ -z "$retried" ] && [ "$status" -ne 0 ] && [ "$status" -ne 75 ] \
      && { [ "$label" = "core: check" ] || [ "$label" = "core: clippy" ] || [ "$label" = "core: invariants" ] || [ "$label" = "core: test" ]; } \
      && cargo_only_sccache_transport "$capture"; then
    retried="the first run exited $status on sccache transport/server errors only, with no compiler diagnostic"
    save_log "$label first try" "$capture" "$status"
    printf '\nretry %s: %s; running the step once more\n' "$label" "$retried"
    start_log "$label"
    ( cd "$dir" && NUCLEOS_HEAVY_FULL=1 && export NUCLEOS_HEAVY_FULL && "$@" ) 2>&1 | tee "$capture" "$live"
    status="${PIPESTATUS[0]}"
  fi
  # Exit 4 is nextest's "no tests to run". In the fast tier a filter may match only slow tests.
  if [ "$label" = "core: test" ] && [ "$status" -eq 4 ] && filter_only_slow; then
    status=0
    printf 'note %s: the filter matches only slow-tier tests, which the integration layer runs; nothing to run here\n' "$label"
  fi
  slow_tests "$label" "$capture"
  tier_report "$label" "$capture"
  save_log "$label" "$capture" "$status"
  if [ "$status" -eq 0 ]; then
    printf 'ok   %s\n' "$label"
    # heavy.py re-ran only the tests that failed last time (its stderr line is in the output
    # above); say so here too, so a narrowed pass is never read as a green suite.
    if grep -q 'heavy: PARTIAL pass' "$capture" 2>/dev/null; then
      printf 'note %s: PARTIAL pass, only the previously failing tests re-ran (NUCLEOS_HEAVY_FULL=1 forces a full run)\n' "$label"
    fi
  elif [ "$status" -eq 75 ]; then
    printf 'NOT RUN %s (broker queue timeout)\n' "$label"
    unadmitted="$unadmitted  $label"$'\n'
  else
    printf 'FAIL %s\n' "$label"
    diag=""
    [ -z "$diag_shown" ] && diag="$(compile_diagnostic "$capture")"
    [ -n "$diag" ] && diag_shown=1 && diag="$diag"$'\n'
    # NUCLEOS_GATE_NO_FAIL_FAST=1: a test step names its failed tests. Only a mark goes in here;
    # `print_summary` writes the list, once it knows what else has to fit in the daemon's tail.
    listed=""
    if [ "${NUCLEOS_GATE_NO_FAIL_FAST:-}" = 1 ] && [ -n "$captures" ]; then
      case "$label" in
        *test|"core: invariants")
          failed_n=$((${failed_n:-0} + 1))
          failed_tests "$capture" > "$captures/failed.$failed_n"
          if [ -s "$captures/failed.$failed_n" ]; then
            listed=$'\001'"failed:$failed_n"$'\n'
            if [ "$label" = "core: invariants" ] && ! grep -q 'could not compile' "$capture"; then
              invariants_tests_red=1
            fi
          fi ;;
      esac
    fi
    # Beside a list, a shorter tail: the names are the evidence and the two share the daemon's bytes.
    if [ -n "$listed" ]; then
      kept="$(summary_lines=4; summary_bytes=300; kept_lines "$capture")"
    else
      kept="$(kept_lines "$capture")"
    fi
    failures="$failures  $label"$'\n'"$listed$diag$kept"$'\n'
  fi
  # Repeated under the verdict: the retry line itself is a whole suite's output further up.
  [ -n "$retried" ] && printf 'note %s: this verdict is from a retry; %s\n' "$label" "$retried"
  [ -n "$rerun" ] && printf 'note %s: this verdict is from a full run; %s\n' "$label" "$rerun"
  # Measurement hook: how long each step took, so a slow gate can be pinned on a step.
  printf 'elapsed %s: %ss\n' "$label" "$((SECONDS - started))"
}

# Per-run knobs for the cargo steps. All optional; unset leaves the command as it always was.
#   NUCLEOS_TARGET_DIR          the verify executor's warm target dir (`warm:` in nucleos.tests.yaml).
#                               Passed as `--target-dir`, NOT as CARGO_TARGET_DIR: cargo hands its
#                               environment to rustc and sccache hashes every CARGO_* variable into
#                               its key, so a per-worktree path in the env means ~0% hits across
#                               worktrees (see scripts/heavy.py `with_target_dir`). Ignored on a
#                               tree branch: the pool slot is used instead (gate_use_target_pool).
#   NUCLEOS_GATES_USE_TARGET_POOL `0`/`false` keeps NUCLEOS_TARGET_DIR on tree branches too (G4).
#   NUCLEOS_GATE_TIER           `fast` or `all`: which core tests the nextest steps run
#                               (gate_pick_tier; an integration checkout runs all regardless).
#   NUCLEOS_GATE_JOBS          cargo `-j` (build parallelism).
#   NUCLEOS_GATE_TEST_THREADS   `--test-threads` for nextest / the libtest binaries.
#   NUCLEOS_GATE_NO_FAIL_FAST   `1` (the daemon, on tree branch gates and fix-loop re-gates) reports
#                               many failures in one gate: nextest core steps run with
#                               `--max-fail=$NUCLEOS_GATE_MAX_FAIL` (default 50; `all` or `0` is
#                               `--no-fail-fast`), libtest with `--no-fail-fast` (unset: nextest
#                               `--max-fail=1`, libtest cargo's own fail-fast), `core: test` still
#                               runs after `core: invariants` failed on tests, a PARTIAL
#                               (failed-first) pass is re-run in full, and the summary names the
#                               failed tests.
#   NUCLEOS_GATE_MAX_FAIL       the nextest failure cap under NO_FAIL_FAST (see above).
#   NUCLEOS_GATE_SKIP_CLIPPY    `1` skips the `core: clippy` step. Only the verify executor sets it,
#                               on a test unit whose check unit passed for the same tree
#                               (core/src/verify/skip_clippy.rs); every other caller keeps clippy.
#   NUCLEOS_GATE_LIGHT          `1` runs `core: check` (cargo check) instead of `core: clippy`. Only
#                               the verify executor sets it, on a tree's light leaf
#                               (core/src/verify/gate_crates.rs); its green is partial.
#   NUCLEOS_GATE_WIRING_INLINE  `0`/`false` restores the separate `core: invariants` test_wiring
#                               pre-step (a second build); default folds it into `core: test` (G9).
# gate_build_args [kinds] (comma list of check|build|test, default check) picks the seed donor's kind;
# it sets `gate_args` (flags for a compiling subcommand), gate_threads sets `gate_tt`.
# gate_seed_target: a cold warm target dir (no `debug/` yet) gets the registry crates' fingerprints
# and artifacts from a recent sibling (scripts/gate_seed.py), so ~290 dependencies do not recompile
# in every new worktree. Once per gate, fail-open, NUCLEOS_GATE_SEED=0 turns it off.
gate_seed_target() {
  [ -n "${NUCLEOS_TARGET_DIR:-}" ] || return 0
  [ -z "${gate_seed_done:-}" ] || return 0
  gate_seed_done=1
  [ "${NUCLEOS_GATE_SEED:-}" != 0 ] || return 0
  local seed_py
  if [ "${OS:-}" = Windows_NT ]; then seed_py="${NUCLEOS_HEAVY_PYTHON:-python}"; else seed_py="${NUCLEOS_HEAVY_PYTHON:-python3}"; fi
  local seed="$repo_root/scripts/gate_seed.py"
  [ -z "${gate_trusted_root:-}" ] || seed="$gates_dir/gate_seed.py"
  "$seed_py" "$seed" "$NUCLEOS_TARGET_DIR" "${1:-check}" || true
  return 0
}

# gate_use_target_pool: a gate on a tree branch (`tree/...`) names no target dir, so heavy.py leases
# it one of the pool's NUCLEOS_HEAVY_TARGET_SLOTS dirs by affinity (the slot this worktree built in
# last, so it stays warm) instead of a cold per-tree `warm/<hash>` dir (spec gates-sob-carga G4).
# NUCLEOS_GATES_USE_TARGET_POOL=0/false keeps NUCLEOS_TARGET_DIR; NUCLEOS_GATE_BRANCH overrides the
# branch git reports (tests).
gate_use_target_pool() {
  case "${NUCLEOS_GATES_USE_TARGET_POOL:-1}" in 0|false) return 1 ;; esac
  local b="${NUCLEOS_GATE_BRANCH:-}"
  [ -n "$b" ] || b="$(git symbolic-ref --short -q HEAD 2>/dev/null || true)"
  case "$b" in tree/*) return 0 ;; esac
  return 1
}

# gate_integration_tree <toplevel>: one of the daemon's integration-layer checkouts, the post-merge
# gate tree (.nucleos/worktrees/postgate-<project>) or the merge queue's (.nucleos/worktrees/integration-*).
gate_integration_tree() {
  case "$1" in
    */.nucleos/worktrees/postgate-*|*/.nucleos/worktrees/integration-*|*/.nucleos-trees/*/postgate-*|*/.nucleos-trees/*/integration-*) return 0 ;;
  esac
  return 1
}

# gate_pick_tier <toplevel>: prints the test tier of this gate, `fast` or `all` (.config/nextest.toml).
# An integration checkout runs all, whatever the environment says; then NUCLEOS_GATE_TIER, where an
# unknown value means all; then a tree branch runs fast; everything else runs all.
gate_pick_tier() {
  if gate_integration_tree "$1"; then echo all; return 0; fi
  case "${NUCLEOS_GATE_TIER:-}" in
    fast|all) echo "$NUCLEOS_GATE_TIER"; return 0 ;;
    "") ;;
    *) echo all; return 0 ;;
  esac
  local b="${NUCLEOS_GATE_BRANCH:-}"
  [ -n "$b" ] || b="$(git symbolic-ref --short -q HEAD 2>/dev/null || true)"
  case "$b" in
    tree/*) echo fast ;;
    *) echo all ;;
  esac
}

# filter_only_slow: true when a fast-tier `--filter` run had nothing to run only because every test
# the filter matches is in the slow tier. A filter that matches no test at all stays false, so it
# stays red. Any failure to list is false too. NUCLEOS_HEAVY_FULL=1: the lists must be real output,
# never a replayed exit code.
filter_only_slow() {
  [ "${gate_tier:-}" = fast ] && [ -n "${gate_filter:-}" ] || return 1
  local td=(${gate_config[@]+"${gate_config[@]}"}) i fast whole line='^nucleos-[^ ]+ [^ ]+$'
  # `list` takes the target dir of the run but not its `-j`.
  for ((i = 0; i < ${#gate_args[@]}; i++)); do
    [ "${gate_args[i]}" = --target-dir ] && td+=(--target-dir "${gate_args[i+1]}")
  done
  fast="$(NUCLEOS_HEAVY_FULL=1; export NUCLEOS_HEAVY_FULL; heavy_run cargo nextest list ${td[@]+"${td[@]}"} ${gate_pkgs[@]+"${gate_pkgs[@]}"} -Pfast -E "$gate_filter" --message-format oneline 2>/dev/null)" || return 1
  if printf '%s\n' "$fast" | tr -d '\r' | grep -qE "$line"; then return 1; fi
  whole="$(NUCLEOS_HEAVY_FULL=1; export NUCLEOS_HEAVY_FULL; heavy_run cargo nextest list ${td[@]+"${td[@]}"} ${gate_pkgs[@]+"${gate_pkgs[@]}"} -Pfast --ignore-default-filter -E "$gate_filter" --message-format oneline 2>/dev/null)" || return 1
  printf '%s\n' "$whole" | tr -d '\r' | grep -qE "$line"
}

# tier_report <label> <capture>: in the fast tier, name the tests that ran over the per-test budget
# (.config/test-tiers.toml). Report only: it never changes a status, and moving a test to the slow
# tier is a reviewed edit of .config/nextest.toml.
tier_report() {
  [ "$1" = "core: test" ] && [ "${gate_tier:-}" = fast ] && [ -s "$2" ] || return 0
  local py
  if [ "${OS:-}" = Windows_NT ]; then py="${NUCLEOS_HEAVY_PYTHON:-python}"; else py="${NUCLEOS_HEAVY_PYTHON:-python3}"; fi
  "$py" "$(dirname "${BASH_SOURCE[0]}")/test_tiers.py" over-budget "$2" 2>/dev/null || true
}

gate_build_args() {
  gate_args=()
  if [ -n "${NUCLEOS_TREE_TARGET_DIR:-}" ]; then
    # A tree's own gate, whatever its branch: heavy.py builds it incrementally in that dir, which
    # a --target-dir or a seed here would override.
    [ -n "${gate_pool_said:-}" ] || echo "core: target dir from the tree (incremental)"
    gate_pool_said=1
  elif gate_use_target_pool; then
    [ -n "${gate_pool_said:-}" ] || echo "core: target dir from the heavy.py pool (tree branch, G4)"
    gate_pool_said=1
  else
    gate_seed_target "${1:-}"
    [ -n "${NUCLEOS_TARGET_DIR:-}" ] && gate_args+=(--target-dir "$NUCLEOS_TARGET_DIR")
  fi
  [ -n "${NUCLEOS_GATE_JOBS:-}" ] && gate_args+=(-j "$NUCLEOS_GATE_JOBS")
  return 0
}

# gate_tauri_target sets `tauri_td` (flags) so the shell/src-tauri steps build into ONE shared
# directory outside every worktree, not each worktree's own ~4.5 GB `shell/src-tauri/target`
# (measured 2026-12-05: ~20 worktrees held ~90 GB). `--target-dir` beats the crate's own
# `.cargo/config.toml` target-dir. Concurrent builds are safe: the toolchain takes its file lock on
# the target dir ("Blocking waiting for file lock on build directory"), so two gates queue instead
# of corrupting each other, and the crate's own artifacts are keyed by its path, so worktrees do not
# reuse each other's. NUCLEOS_SHELL_TARGET_DIR overrides the location; NUCLEOS_DEV_HOME is the dev home.
gate_tauri_target() {
  local d="${NUCLEOS_SHELL_TARGET_DIR:-}"
  if [ -z "$d" ]; then
    if [ -n "${NUCLEOS_DEV_HOME:-}" ]; then d="$NUCLEOS_DEV_HOME/cargo-target-shell"
    elif [ "${OS:-}" = Windows_NT ]; then d="C:/nucleos-dev/cargo-target-shell"
    else d="${TMPDIR:-/tmp}/nucleos-cargo-target-shell"; fi
  fi
  tauri_td=(--target-dir "$d")
}

gate_threads() {
  # gate_threads <nextest|libtest>
  gate_tt=()
  local n="${NUCLEOS_GATE_TEST_THREADS:-}"
  # Unset: sized from the measured cores per busy test slot and the broker suite cap (floor 2),
  # see gate_threads.py; its stderr line says how. Empty on any failure.
  if [ -z "$n" ] && [ "$1" = nextest ]; then
    n="$(python "$(dirname "${BASH_SOURCE[0]}")/gate_threads.py" || true)"
    case "$n" in ''|*[!0-9]*) n="" ;; esac
  fi
  [ -z "$n" ] && return 0
  if [ "$1" = nextest ]; then
    gate_tt=(--test-threads "$n")
  else
    gate_tt=(-- --test-threads "$n")
  fi
}

slow_tests() {
  # slow_tests <label> <capture>: the SLOW lines of the core test step go to a file next to the
  # gate logs and the first few are printed, so they reach the kept tail. Never changes a status.
  local logs path slow
  [ "$1" = "core: test" ] || return 0
  [ -s "$2" ] || return 0
  slow="$(grep -E '^ *SLOW ' "$2" 2>/dev/null | sort -u)" || true
  [ -n "$slow" ] || return 0
  log_path "" "$1 slow"
  path="${path%.log}.txt"
  { mkdir -p "$logs" && printf '%s\n' "$slow" > "$path"; } 2>/dev/null || path="(not saved)"
  printf 'slow tests (over the slow-timeout period), %s in all, full list %s:\n' "$(printf '%s\n' "$slow" | wc -l)" "$path"
  printf '%s\n' "$slow" | head -n 15
}

gate_core_tests() {
  # gate_core_tests <nextest|libtest>: the `core: invariants` and `core: test` steps.
  # NUCLEOS_GATE_WIRING_INLINE (gates.wiring_inline, default on; `0`/`false`/`no`/`off` turns it
  # off): the test_wiring::* guards already run inside the full test run (nucleos-daemon is in every
  # gate package set), so the separate pre-step is dropped and the tree builds once, not twice.
  local inline=1
  case "${NUCLEOS_GATE_WIRING_INLINE:-1}" in 0|false|no|off) inline=0 ;; esac
  if [ "$1" = nextest ]; then
    if [ "${NUCLEOS_GATE_NO_FAIL_FAST:-}" != 1 ]; then gate_ff=--max-fail=1
    else
      case "${NUCLEOS_GATE_MAX_FAIL:-50}" in
        all|0) gate_ff=--no-fail-fast ;;
        *[!0-9]*|"") gate_ff=--max-fail=50 ;;
        *) gate_ff="--max-fail=${NUCLEOS_GATE_MAX_FAIL:-50}" ;;
      esac
    fi
    # The fast tier is a nextest profile, spelled `-Pfast`: it is in the argv, so the broker's result
    # cache keys the tiers apart, and heavy.py does not take it for a cargo `--profile`.
    gate_prof=(${gate_config[@]+"${gate_config[@]}"})
    [ "${gate_tier:-}" = fast ] && gate_prof+=(-Pfast)
    [ "$inline" = 1 ] || run "core: invariants" . cargo nextest run ${gate_args[@]+"${gate_args[@]}"} ${gate_prof[@]+"${gate_prof[@]}"} -p nucleos-daemon "$gate_ff" -E 'test(/^test_wiring::/)' ${gate_tt[@]+"${gate_tt[@]}"}
    # A filter that matches no test in the selected crates leaves nextest with "no tests to run" and a
    # non-zero exit, on purpose: a filtered gate must not pass by running nothing.
    gate_expr=()
    [ -n "${gate_filter:-}" ] && gate_expr=(-E "$gate_filter")
    run "core: test"   . cargo nextest run ${gate_args[@]+"${gate_args[@]}"} ${gate_prof[@]+"${gate_prof[@]}"} ${gate_pkgs[@]+"${gate_pkgs[@]}"} "$gate_ff" ${gate_expr[@]+"${gate_expr[@]}"} ${gate_tt[@]+"${gate_tt[@]}"}
  else
    # libtest has no filter expressions: the selected crates run whole, a superset of the filter.
    [ -n "${gate_filter:-}" ] && echo "core: no cargo-nextest, so the filter is ignored and the selected crates run whole"
    [ "${gate_tier:-}" = fast ] && echo "core: no cargo-nextest, so the test tier is ignored and every test runs"
    # Unset, no flag: cargo's own fail-fast. The flag goes before `gate_tt`, which opens `--`.
    gate_ff_lt=()
    [ "${NUCLEOS_GATE_NO_FAIL_FAST:-}" = 1 ] && gate_ff_lt=(--no-fail-fast)
    [ "$inline" = 1 ] || run "core: invariants" . cargo test ${gate_args[@]+"${gate_args[@]}"} -p nucleos-daemon ${gate_ff_lt[@]+"${gate_ff_lt[@]}"} test_wiring:: ${gate_tt[@]+"${gate_tt[@]}"}
    run "core: test"   . cargo test ${gate_args[@]+"${gate_args[@]}"} ${gate_pkgs[@]+"${gate_pkgs[@]}"} ${gate_ff_lt[@]+"${gate_ff_lt[@]}"} ${gate_tt[@]+"${gate_tt[@]}"}
  fi
}

kept_lines() {
  # kept_lines <capture>: the last non-blank lines of a step's output, indented to sit under its
  # label. Blank lines go before counting, so twelve lines are twelve lines of evidence. Counted in
  # bytes (LC_ALL=C) because the budget is the daemon's and it counts bytes; a character cut in half
  # at the width comes out as one U+FFFD from the daemon's lossy decoding, not as an error.
  # Ticket #667: `node --test` prints the failing test names far above the tail, so the whole
  # capture is scanned for `✖ name` (spec reporter) and `not ok N - name` (TAP) lines. At most
  # five of them go first, inside the same line and byte budget; the tail takes what is left.
  # Output with no such lines (cargo, rustfmt, vitest...) is summarised exactly as before.
  LC_ALL=C awk \
    -v lines="$summary_lines" -v width="$summary_width" -v budget="$summary_bytes" '
      { gsub(/\r/, ""); if ($0 !~ /[^[:space:]]/) next; kept[++n] = substr($0, 1, width) }
      { plain = $0; gsub(/\033\[[0-9;]*m/, "", plain); name = ""
        if (plain ~ /^[ \t]*\342\234\226 /) {
          name = plain; sub(/^[ \t]*\342\234\226 +/, "", name); mark = "\342\234\226 "
        } else if (plain ~ /^[ \t]*not ok [0-9]+/) {
          name = plain; sub(/^[ \t]*not ok [0-9]+ *-? */, "", name); mark = "not ok "
        }
        sub(/ +\([0-9.]+m?s\)$/, "", name)
        if (name != "" && name != "failing tests:" && !(name in seen) && nn < 5) {
          seen[name] = 1; names[++nn] = substr(mark name, 1, width)
        }
      }
      END {
        if (n == 0) { print "      (no output)"; exit }
        for (i = 1; i <= nn; i++) {
          used += length(names[i]) + 7
          if (used > budget / 2) { nn = i - 1; used -= length(names[i]) + 7; break }
        }
        room = lines - nn
        first = n + 1
        for (i = n; i >= 1 && n - i < room; i--) {
          used += length(kept[i]) + 7
          if (used > budget) break
          first = i
        }
        for (i = 1; i <= nn; i++) print "      " names[i]
        for (i = first; i <= n; i++) print "      " kept[i]
      }' "$1" 2>/dev/null
}

failed_tests() {
  # failed_tests <capture>: one `<file><TAB><test>` line per failed test, from nextest, libtest, go,
  # vitest and `node --test` output. <file> is where the test panicked (or was reported), else its
  # module path. A test nextest saw pass on a retry (FLAKY) is not a failure.
  LC_ALL=C awk '
      function add(key, group, name) {
        if (key in at) return
        at[key] = ++n; keys[n] = key; file[n] = group; test[n] = name
      }
      { gsub(/\r/, ""); gsub(/\033\[[0-9;]*m/, "") }
      match($0, /thread \047[^\047]*\047( \([0-9]+\))? panicked at /) {
        where = substr($0, RSTART + RLENGTH); name = substr($0, RSTART + 8)
        sub(/\047.*/, "", name); sub(/.*\047, /, "", where)
        if (sub(/:[0-9]+:[0-9]+:?$/, "", where) && !(name in panic)) {
          gsub(/\\/, "/", where); panic[name] = where
        }
      }
      match($0, /^[ \t]*(TRY [0-9]+ )?(FAIL|FAIL \+ LEAK|TIMEOUT|LEAK-FAIL|EXECFAIL|EXEC-FAIL|ABORT|SIG[A-Z]+|FLAKY|PASS|LEAK)([ \t]+[0-9]+\/[0-9]+)?[ \t]+\[[^]]*\][ \t]+(\([ \t]*[0-9]+\/[0-9]+\)[ \t]+)?/) {
        rest = substr($0, RLENGTH + 1)
        head = substr($0, 1, RLENGTH); sub(/\[.*/, "", head)
        if (split(rest, field, " ") == 2) {
          key = field[1] " " field[2]
          if (head ~ /FLAKY|PASS/ || (head ~ /LEAK/ && head !~ /FAIL/)) passed[key] = 1
          else { add(key, "", field[2]); if (key in at) bin[at[key]] = field[1] }
        }
        next
      }
      /^test .* \.\.\. FAILED/ {
        name = substr($0, 6); sub(/ \.\.\. FAILED.*/, "", name); sub(/ - should panic$/, "", name)
        if (match(name, /\.rs - /)) add(name, substr(name, 1, RSTART + 2), substr(name, RSTART + 6))
        else add(name, "", name)
        next
      }
      /^[ \t]*--- FAIL: / {
        name = $0; sub(/^[ \t]*--- FAIL: /, "", name); sub(/ \(.*/, "", name)
        add("go " (++go), "", name); gofile = at["go " go]; gopending[gofile] = 1
        next
      }
      gofile && /^[ \t]+[^ \t:]+\.go:[0-9]+:/ {
        where = $1; sub(/:.*/, "", where); file[gofile] = where; gofile = 0
        next
      }
      /^FAIL[ \t]+[^ \t]+/ {
        for (i in gopending) if (file[i] == "") file[i] = $2
        split("", gopending); gofile = 0
        next
      }
      /^ +FAIL +[^ []/ {
        where = $0; sub(/^ +FAIL +/, "", where); sub(/^\|[^|]*\| +/, "", where)
        if (split(where, field, " ") && field[1] ~ /\.[cm]?[jt]sx?$/) {
          name = where
          if (!sub(/^[^ ]+ > /, "", name)) name = "(suite failed)"
          add("js " where, field[1], name)
        }
        next
      }
      /^[ \t]*test at .+:[0-9]+:[0-9]+$/ {
        nodefile = $0; sub(/^[ \t]*test at /, "", nodefile); sub(/:[0-9]+:[0-9]+$/, "", nodefile)
        gsub(/\\/, "/", nodefile)
        next
      }
      nodefile != "" && /^[ \t]*\342\234\226 / {
        name = $0; sub(/^[ \t]*\342\234\226 +/, "", name); sub(/ +\([0-9.]+m?s\)$/, "", name)
        add("node " nodefile " " name, nodefile, name); nodefile = ""
      }
      END {
        for (i = 1; i <= n; i++) {
          if (keys[i] in passed) continue
          group = file[i]; name = test[i]
          if (group == "" && (name in panic)) group = panic[name]
          if (group == "" && match(name, /.*::/)) {
            group = substr(name, 1, RLENGTH - 2); name = substr(name, RLENGTH + 1)
          }
          if (group == "") group = (i in bin) ? bin[i] : "(crate root)"
          gsub(/\t/, " ", name)
          print group "\t" name
        }
      }' "$1" 2>/dev/null
}

failed_list() {
  # failed_list <tsv from failed_tests> <bytes>: the summary's evidence lines for those tests, at
  # most 30 named and grouped by file, in at most <bytes>. The total is always given; names are cut
  # from the left (a test's own name is at the end), harder and harder, before any is left out.
  LC_ALL=C awk -F '\t' -v budget="$2" '
      function cut(s, w) { return length(s) <= w ? s : "..." substr(s, length(s) - w + 4) }
      { file[NR] = $1; test[NR] = $2 }
      END {
        want = NR < 30 ? NR : 30
        head = "      failed tests: " NR
        split("120 70 40 24", caps, " ")
        for (c = 1; c <= 4; c++) {
          # 60 bytes are held back for the "not named" line.
          used = length(head) + 61; named = 0; groups = 0
          split("", line)
          split("", slot)
          for (i = 1; i <= want; i++) {
            group = cut(file[i], caps[c] < 60 ? 60 : caps[c]); name = cut(test[i], caps[c] + 0)
            cost = (group in slot) ? length(name) + 2 : length(group) + length(name) + 12
            if (used + cost > budget) break
            used += cost; named++
            if (group in slot) line[slot[group]] = line[slot[group]] ", " name
            else { slot[group] = ++groups; line[groups] = "      in " group ": " name }
          }
          if (named == want) break
        }
        print head
        for (g = 1; g <= groups; g++) print line[g]
        if (NR > named) print "      ... and " (NR - named) " more failed tests not named"
      }' "$1" 2>/dev/null
}

compile_diagnostic() {
  # compile_diagnostic <capture>: for output that says "could not compile", the reason, which cargo
  # prints far above the tail (#820): the first two `error` blocks (six lines each) and up to four
  # cause lines (sccache errors, os errors, a rustc that died). At most $diag_bytes, indented like
  # the tail it goes above; cause lines may take half of it, the blocks get the rest. A long line
  # keeps both ends, because an exit code is at the end. Prints nothing for any other output.
  LC_ALL=C awk -v budget="$diag_bytes" -v width="$summary_width" '
      function cut(s) {
        if (length(s) <= width) return s
        return substr(s, 1, width - 65) " ... " substr(s, length(s) - 59)
      }
      { gsub(/\r/, ""); gsub(/\033\[[0-9;]*m/, ""); low = tolower($0) }
      /could not compile/ { compile = 1 }
      (low ~ /sccache: .*(error|caused by|fail)/ || /\(os error [0-9]+\)/ || /LLVM ERROR|memory allocation of [0-9]+ bytes failed|process didn.t exit successfully/) {
        line = cut($0)
        if (!(line in seen) && nc < 4) { seen[line] = 1; cause[++nc] = line }
        inblock = 0
        next
      }
      /^[ \t]*$/ || /^(warning|error)/ { inblock = 0 }
      (/^error(\[E[0-9]+\])?: / || /\.rs:[0-9]+:[0-9]+: *(fatal )?error/) && !/^error: (could not compile|command |test run failed)/ {
        if (blocks < 2) { blocks++; inblock = 1; size = 0 }
      }
      inblock && size < 6 { size++; body[++nb] = cut($0) }
      END {
        if (!compile) exit
        for (i = 1; i <= nc; i++) {
          if (used + length(cause[i]) + 7 > budget / 2) break
          used += length(cause[i]) + 7; causes = i
        }
        for (i = 1; i <= nb; i++) {
          if (used + length(body[i]) + 7 > budget) break
          used += length(body[i]) + 7
          print "      " body[i]
        }
        for (i = 1; i <= causes; i++) print "      " cause[i]
      }' "$1" 2>/dev/null
}

fill_failed_lists() {
  # Put each failed-test list where `run` left its mark. The daemon keeps the last 4096 bytes and
  # core reads the summary from its `gates FAILED:` line, so the lists share what the rest of the
  # summary leaves of 3900.
  local LC_ALL=C i mark rest room share list left=0
  [ "${failed_n:-0}" -gt 0 ] || return 0
  rest="$failures$unadmitted$skipped"
  # 120: the section headings of print_summary.
  room=$((3900 - ${#rest} - 120))
  for ((i = 1; i <= failed_n; i++)); do [ -s "$captures/failed.$i" ] && left=$((left + 1)); done
  for ((i = 1; i <= failed_n; i++)); do
    mark=$'\001'"failed:$i"$'\n'
    case "$failures" in *"$mark"*) ;; *) continue ;; esac
    share=$((room / left))
    [ "$share" -ge 300 ] || share=300
    list="$(failed_list "$captures/failed.$i" "$share")"$'\n'
    failures="${failures%%"$mark"*}$list${failures#*"$mark"}"
    room=$((room - ${#list}))
    left=$((left - 1))
  done
}

print_summary() {
  if [ -n "$failures" ]; then
    fill_failed_lists
    printf '\ngates FAILED:\n%s' "$failures" >&2
    # After the evidence, so it stays inside the daemon's 4096-byte tail with it.
    [ -n "$unadmitted" ] && printf '\nnot run (broker queue timeout):\n%s' "$unadmitted" >&2
    [ -n "$skipped" ] && printf '\nnot run, after the first red step:\n%s' "$skipped" >&2
    return 1
  fi
  if [ -n "$unadmitted" ]; then
    # No real red, but part of the gate never ran: 75 tells the verify executor to requeue the unit.
    printf '\ngates NOT RUN (broker queue timeout, exit 75):\n%s' "$unadmitted" >&2
    [ -n "$skipped" ] && printf '\nnot run, after the queue timeout:\n%s' "$skipped" >&2
    return 75
  fi
  printf '\nall gates green.\n'
}

# Build slots: at most NUCLEOS_BUILD_SLOTS (default 2) heavy cargo builds at once, machine-wide.
# Every session builds nucleos-core in its own CARGO_TARGET_DIR, so nothing else serialises them: on
# 2026-10-01 nine full builds ran together, saturating the CPU and filling the disk. `flock` is not
# guaranteed under Git bash, so the lock is portable: one file per holder, `held/<pid>`, and a slot
# whose pid no longer answers `kill -0` is reaped by the next acquirer (a SIGKILLed holder cannot
# clean up after itself). A short-lived `mkdir` mutex makes reap-count-claim one atomic step.
#
# `cargo check` and `cargo clippy` are free: `slot_run` runs them directly, without a slot.
#
# The logic lives HERE and not in a file this one sources, for the tamper-check reason below;
# scripts/build-slot.sh is a thin wrapper that sources this file and calls `slot_run`.
#
#   NUCLEOS_BUILD_SLOTS_DIR      absolute; default $HOME/.nucleos/build-slots
#   NUCLEOS_BUILD_SLOTS          integer; default 2; 0 = bypass (run the command directly)
#   NUCLEOS_BUILD_SLOT_TIMEOUT   seconds to wait for a slot; default 1800; then exit 75
#   NUCLEOS_BUILD_SLOT_HELD      set by a holder; a nested call under it takes no second slot
_slot_file=""

slot_release() {
  [ -n "$_slot_file" ] && rm -f "$_slot_file"
  _slot_file=""
}

_slot_holders() {
  # One "<pid> <cwd>" per live holder, for the waiting message.
  local f
  for f in "$1"/held/*; do
    [ -f "$f" ] || continue
    printf ' %s %s' "$(basename "$f")" "$(sed -n 3p "$f")"
  done
}

_self_pid() {
  # Sets _pid to the pid of the CURRENT (sub)shell, which is what $BASHPID means. macOS ships bash
  # 3.2, which has no BASHPID, and `set -u` made the first read of it end the gate there. The
  # fallback relies on `exec`: the command substitution's subshell becomes sh, so sh's parent is
  # the shell that asked.
  if [ -n "${BASHPID:-}" ]; then
    _pid="$BASHPID"
  else
    _pid="$(exec sh -c 'echo "$PPID"')"
  fi
}

_slot_try() {
  # _slot_try <dir> <n> <command...>: one attempt, under the mutex. 0 = slot claimed.
  local dir="$1" n="$2" f pid count=0 got=1
  shift 2
  if ! mkdir "$dir/.mutex" 2>/dev/null; then
    pid="$(cat "$dir/.mutex/pid" 2>/dev/null)"
    if { [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; } \
      || [ -n "$(find "$dir/.mutex" -maxdepth 0 -mmin +1 2>/dev/null)" ]; then
      # Break it under a breaker lock: two callers that both judged it stale must not both
      # delete it, or the second removes the first's fresh mutex and both hold it.
      mkdir "$dir/.mutex.break" 2>/dev/null || {
        [ -n "$(find "$dir/.mutex.break" -maxdepth 0 -mmin +1 2>/dev/null)" ] && rm -rf "$dir/.mutex.break"
        return 1
      }
      pid="$(cat "$dir/.mutex/pid" 2>/dev/null)"
      if { [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; }         || [ -n "$(find "$dir/.mutex" -maxdepth 0 -mmin +1 2>/dev/null)" ]; then
        rm -rf "$dir/.mutex"
      fi
      mkdir "$dir/.mutex" 2>/dev/null; got=$?
      rm -rf "$dir/.mutex.break"
      [ "$got" -eq 0 ] || return 1
      got=1
    else
      return 1
    fi
  fi
  _self_pid
  printf '%s\n' "$_pid" > "$dir/.mutex/pid"
  for f in "$dir"/held/*; do
    [ -f "$f" ] || continue
    pid="$(basename "$f")"
    if kill -0 "$pid" 2>/dev/null; then
      count=$((count + 1))
    else
      rm -f "$f"
      echo "build-slot: reaped slot of dead pid $pid" >&2
    fi
  done
  if [ "$count" -lt "$n" ]; then
    printf '%s\n%s\n%s\n%s\n' "$_pid" "$(date +%s)" "$(pwd)" "$*" > "$dir/held/$_pid"
    _slot_file="$dir/held/$_pid"
    got=0
  fi
  rm -rf "$dir/.mutex"
  return "$got"
}

heavy_broker() {
  # heavy_broker <main>: true when <main> has the broker (both files) AND this machine runs it.
  # The files are tracked, so their presence alone would switch it on in CI and in every fresh
  # clone; the machine opts in by having the broker's state dir (created by its first run here,
  # ${NUCLEOS_HEAVY_DIR:-~/.nucleos/heavy}) or by setting NUCLEOS_HEAVY=1.
  [ -f "$1/scripts/heavy.py" ] && [ -f "$1/scripts/heavy_classify.py" ] || return 1
  [ "${NUCLEOS_HEAVY:-}" = 1 ] && return 0
  [ -d "${NUCLEOS_HEAVY_DIR:-${HOME:-/nonexistent}/.nucleos/heavy}" ]
}

# This file's directory, resolved once when it is read: steps run in subdirectories (`run` cds into
# shell/, sidecars/...), where a relative BASH_SOURCE no longer leads here.
gates_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && { pwd -W 2>/dev/null || pwd; })"

heavy_entry() {
  # heavy_entry <main>: the heavy.py to run. <main>'s, unless it predates the single broker and this
  # checkout's copy forwards to master's staged one (`_staged_broker`): the main checkout is the
  # owner's and can sit on a branch from before that, which kept every gate on an old broker. An
  # explicit NUCLEOS_HEAVY_MAIN is taken as it is. The path is one the native python can open.
  local own=""
  if [ -z "${NUCLEOS_HEAVY_MAIN:-}" ] && ! grep -q _staged_broker "$1/scripts/heavy.py" 2>/dev/null; then
    own="$gates_dir/heavy.py"
    grep -q _staged_broker "$own" 2>/dev/null || own=""
  fi
  printf '%s\n' "${own:-$1/scripts/heavy.py}"
}

heavy_run() {
  # heavy_run <command...>: hand the command to the machine-wide broker (<main>/scripts/heavy.py)
  # when the main checkout has one; otherwise fall back to the build slot (cargo) or run it plainly.
  # NUCLEOS_HEAVY_MAIN overrides the main checkout, NUCLEOS_HEAVY_PYTHON the interpreter. See
  # heavy_broker for when the broker counts: a CI run or a fresh clone keeps the old behaviour.
  local main py
  main="${NUCLEOS_HEAVY_MAIN:-$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")}"
  if [ "${OS:-}" = Windows_NT ]; then py="${NUCLEOS_HEAVY_PYTHON:-python}"; else py="${NUCLEOS_HEAVY_PYTHON:-python3}"; fi
  if heavy_broker "$main"; then
    "$py" "$(heavy_entry "$main")" -- "$@"
  elif [ "$1" = cargo ] || [ -n "${heavy_slot_any:-}" ]; then
    # build-slot.sh sets heavy_slot_any: whatever it is asked to run takes a slot, as before.
    slot_run "$@"
  else
    "$@"
  fi
}

slot_run() {
  # slot_run <command...>: run it while holding one of N build slots. Never `exec`s: the holder pid
  # must outlive the command, because that pid is what proves the slot is still in use.
  local dir="${NUCLEOS_BUILD_SLOTS_DIR:-${HOME:-}/.nucleos/build-slots}"
  local n="${NUCLEOS_BUILD_SLOTS:-2}" timeout="${NUCLEOS_BUILD_SLOT_TIMEOUT:-1800}"
  local waited=0 child="" status
  # `cargo check` and `cargo clippy` never take a slot. Measured 2026-10-02: a 15s clippy waited 49
  # minutes behind two other sessions' long suites. With sccache they are cheap; the slot exists to
  # protect the heavy build and test steps, not these.
  if [ "$1" = cargo ]; then
    case "$2" in check|clippy) "$@"; return $? ;; esac
  fi
  case "$n" in
    ''|*[!0-9]*) echo "build-slot: NUCLEOS_BUILD_SLOTS must be a non-negative integer, got '$n'" >&2; return 2 ;;
  esac
  case "$timeout" in
    ''|*[!0-9]*) echo "build-slot: NUCLEOS_BUILD_SLOT_TIMEOUT must be a non-negative integer, got '$timeout'" >&2; return 2 ;;
  esac
  case "$dir" in
    /?*|[A-Za-z]:[/\\]?*) ;;
    *) echo "build-slot: NUCLEOS_BUILD_SLOTS_DIR must be an absolute path, got '$dir'" >&2; return 2 ;;
  esac
  if [ "$n" -eq 0 ] || [ -n "${NUCLEOS_BUILD_SLOT_HELD:-}" ]; then
    "$@"
    return $?
  fi
  mkdir -p "$dir/held" || return 2
  until _slot_try "$dir" "$n" "$@"; do
    if [ "$waited" -ge "$timeout" ]; then
      echo "build-slot: gave up after ${timeout}s; held by:$(_slot_holders "$dir")" >&2
      return 75
    fi
    if [ $((waited % 60)) -eq 0 ]; then
      echo "build-slot: waiting for a build slot ($n of $n held:$(_slot_holders "$dir"))" >&2
    fi
    sleep 1
    waited=$((waited + 1))
  done
  _self_pid
  export NUCLEOS_BUILD_SLOT_HELD="$_pid"
  trap slot_release EXIT
  # The command runs in the background and is waited on: bash defers a trap until a FOREGROUND
  # child ends, so a TERM would otherwise leave the slot held for as long as the build ran.
  # `<&0` keeps stdin, which a bare `&` would replace with /dev/null.
  trap 'kill "$child" 2>/dev/null; slot_release; exit 130' INT
  trap 'kill "$child" 2>/dev/null; slot_release; exit 143' TERM
  "$@" <&0 &
  child=$!
  wait "$child"
  status=$?
  slot_release
  trap - EXIT INT TERM
  return "$status"
}

# Whether a gate area holds the worktree for its whole run (`heavy.py hold-worktree`, below). Only
# the areas that build Rust do: the hold pins the cargo target slot, and holding it for an area that
# never compiles only queues that area behind whoever else holds the worktree.
#   core, tauri  run the Rust build/clippy/test steps.
#   sidecars     runs only gofmt, go vet and go test.
#   shell        runs tsc -b, vitest and scripts/csp-gate.mjs (vite into its own shell/dist-csp-gate,
#                no Rust build; the `os error 32` gotcha belongs to the `tauri` area).
#   hooks        runs hermetic python tests on temp dirs.
#   security     runs the advisory audit (reads Cargo.lock, builds nothing) and gitleaks.
#   broker       drives brokers of its own.
# Their heavy steps still reach the broker one by one (`heavy_run`), which admits them against the
# machine budget and takes no worktree lock for a non-Rust command. Why it matters: on 2026-11-01 the
# daemon started core/hooks/shell/sidecars at once in the main checkout, and hooks, shell and
# sidecars waited ~25 min behind core on an idle machine.
gate_holds_worktree() {
  case "$1" in
    core|tauri|sandbox|all) return 0 ;;
    *) return 1 ;;
  esac
}

# gate_site: builds and tests the docs site. Part of `shell`, and alone as `site`, which is what a
# change to the documentation needs: seconds, where the whole `shell` area takes minutes.
gate_site() {
  # A run worktree gets shell/node_modules through a junction but nothing provides site's, so
  # install them here when missing; only a failed install is red.
  if [ ! -d site/node_modules ]; then
    echo "site/node_modules missing — running npm ci in site/" >&2
    if ! (cd site && npm ci --prefer-offline --no-audit --no-fund) >&2; then
      failures="$failures  site: deps not installed"$'\n'
      return 0
    fi
  fi
  run "site: build"      site npm run build
  run "site: test"       site npm test
}

# The declared unique keys (`unique_keys` in .nucleos/workflow/project.json) over this checkout's
# files: the generic detector of `core/src/unique_keys`, in Python so it answers before any cargo
# step compiles. `graph` sets need the Rust parser and are left to the daemon's checks. A config
# that cannot be read checks nothing.
unique_keys_check() {
  # unique_keys_check <python>
  "$1" - <<'PY'
import json, os, re, subprocess, sys


def segment(pattern, text):
    body = "".join("[^/]*" if c == "*" else "[^/]" if c == "?" else re.escape(c) for c in pattern)
    return re.fullmatch(body, text) is not None


def segments(pattern, parts):
    if not pattern:
        return not parts
    if pattern[0] == "**":
        return any(segments(pattern[1:], parts[skip:]) for skip in range(len(parts) + 1))
    return bool(parts) and segment(pattern[0], parts[0]) and segments(pattern[1:], parts[1:])


def covers(entry, path):
    return any(segments(g.replace("\\", "/").removeprefix("./").split("/"), path.split("/"))
               for g in entry["paths"])


def recipe(entry):
    if entry["kind"] == "timestamp":
        return "timestamp ids: regenerate the id of the newer file with the tool's generator; nothing is renumbered"
    if entry.get("tool", "unknown") == "unknown":
        return "unknown tool: open a decision for the owner; nothing is renumbered"
    return ("sequential: renumber only files never applied anywhere (not on the base branch, any tag "
            "or a declared environment); otherwise open a decision")


def collisions(entry, files):
    numeric = entry["compare"] == "numeric"
    by_key = {}
    for path in files:
        if covers(entry, path):
            found = re.search(entry["key"], path.rsplit("/", 1)[-1])
            if found and found.group(1) is not None:
                key = found.group(1)
                if numeric and key.isdigit():
                    key = str(int(key))
                by_key.setdefault(key, []).append(path)
    out = []
    if entry["kind"] == "sequential" and numeric:
        numbers = sorted((int(k), v[0]) for k, v in by_key.items() if k.isdigit())
        for (a, first), (b, second) in zip(numbers, numbers[1:]):
            if b > a + 1:
                missing = [str(n) for n in range(a + 1, b)] if b - a <= 100 else [f"{a + 1}..{b - 1}"]
                out += [("key missing (gap)", n, [first, second]) for n in missing]
    out += [("key repeated", k, v) for k, v in sorted(by_key.items()) if len(v) > 1]
    return out


try:
    with open(".nucleos/workflow/project.json", encoding="utf-8") as handle:
        declared = json.load(handle).get("unique_keys") or []
    if not declared:
        sys.exit(0)
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        check=True, stdout=subprocess.PIPE,
    ).stdout.decode("utf-8", "replace")
    files = sorted({p for p in listed.split("\0") if p and os.path.isfile(p)})
    red = []
    for entry in declared:
        if entry["kind"] != "graph":
            red += [f"unique_keys `{entry['name']}`: {what} `{key}` in {', '.join(paths)}. "
                    f"Recipe: {recipe(entry)}" for what, key, paths in collisions(entry, files)]
except (OSError, ValueError, KeyError, TypeError, IndexError, re.error, subprocess.CalledProcessError) as error:
    print(f"unique keys not checked: {error}")
    sys.exit(0)
for line in red:
    print(line)
sys.exit(1 if red else 0)
PY
}

# Sourced rather than run: stop here, with the functions above defined and no gate started. That is
# how scripts/test-gates-summary.py drives them with fake steps. They live in this file and not in
# one it sources because the daemon's tamper check (`worktree_scripts` in core/src/gate.rs) compares
# only the files the gate command names — a sourced helper would be the one part of the gate a run
# could rewrite unseen, and it would be the part that decides between `ok` and `FAIL`.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

# Only the daemon's final safety-net trees run the full suite unconditionally: the post-merge gate
# tree (.nucleos/worktrees/postgate-<project>) and the merge queue's (.nucleos/worktrees/integration-*).
# There, tell the broker not to narrow a test command to the previously failed tests
# (scripts/heavy_failfirst.py). In an agent's own worktree a re-run after a failure should run only
# the failed tests: that is the waste failed-first exists to cut. A caller-set NUCLEOS_HEAVY_FULL
# wins either way. Failures are still recorded in every tree.
if [ -z "${NUCLEOS_HEAVY_FULL+x}" ]; then
  gate_top="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
  # Spelled out, not `gate_integration_tree`: scripts/heavy_tests/test_heavy_failfirst.py runs this
  # block on its own. Keep the two lists of paths equal.
  case "$gate_top" in
    */.nucleos/worktrees/postgate-*|*/.nucleos/worktrees/integration-*|*/.nucleos-trees/*/postgate-*|*/.nucleos-trees/*/integration-*) export NUCLEOS_HEAVY_FULL=1 ;;
  esac
fi

# G6 (gates.skip_known_red): the gate's own broker runs replay a known red of an unchanged tree
# instead of re-running it (scripts/heavy_cache.py). Only gates opt in: a NUCLEOS_HEAVY_* name, so a
# broker test under the gate, which strips those from its env, keeps the plain broker behaviour.
# NUCLEOS_GATES_SKIP_KNOWN_RED=0 turns it off.
export NUCLEOS_HEAVY_KNOWN_RED=1

target="${1:-all}"
case "$target" in
  core|sidecars|shell|site|tauri|hooks|security|broker|sandbox|all) ;;
  *) echo "usage: $0 [core|sidecars|shell|site|tauri|hooks|security|broker|sandbox|all] [--filter <nextest expr>]" >&2; exit 2 ;;
esac

# `core --filter <expr>`: a branch gate whose changes all sit in a module the test map filters
# (nucleos.tests.yaml `filters`). fmt, clippy and the invariants run exactly as for a whole core
# gate; only the test step is narrowed, to nextest's `-E <expr>` over the selected crates. It is
# never a measurement of the whole suite, which is why the daemon records no tree for it. Any other
# target refuses it rather than ignoring it, so a filtered run can not be mistaken for a whole one.
gate_filter=""
if [ "${2:-}" = --filter ]; then
  gate_filter="${3:-}"
  if [ "$target" != core ] || [ -z "$gate_filter" ] || [ $# -gt 3 ]; then
    echo "usage: $0 core --filter <nextest expr>" >&2; exit 2
  fi
elif [ $# -gt 1 ]; then
  echo "usage: $0 [core|sidecars|shell|site|tauri|hooks|security|broker|sandbox|all] [--filter <nextest expr>]" >&2; exit 2
fi

# NUCLEOS_GATE_REPO_ROOT (gate_trusted_env.sh): this is the project root's gates.sh, gating a
# branch's worktree. Unset at once, so no test and no nested gate inherits it. The nextest config
# comes from beside this script too: a branch may predate a profile.
gate_trusted_root="${NUCLEOS_GATE_REPO_ROOT:-}"
unset NUCLEOS_GATE_REPO_ROOT
gate_config=()
if [ -n "$gate_trusted_root" ]; then
  repo_root="$(cd "$gate_trusted_root" && pwd)" || exit 2
  if [ -f "${gates_dir%/scripts}/.config/nextest.toml" ]; then
    # One word with `=`: heavy_failfirst.py would take a separate path for a test name filter.
    gate_config=(--config-file="${gates_dir%/scripts}/.config/nextest.toml")
  fi
else
  repo_root="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$repo_root"

# The whole gate is one broker session (`heavy.py hold-worktree`), so the cargo target slot its
# first cargo step leases stays its own until the gate ends. Each step is a separate broker run, and
# between clippy and test another worktree used to take the slot; the gate's next step then rebuilt
# the crate from clean, at a median of 453s against 202s on a slot that had not changed hands
# (broker log, 2026-10-03..08). Skipped when a session already holds this run (the test selector
# opens one), when the broker is off, and where there is no broker (CI, a fresh clone).
# Only the areas that build Rust hold one, see gate_holds_worktree.
if [ -z "${NUCLEOS_HEAVY_HELD:-}" ] && [ "${NUCLEOS_HEAVY:-}" != 0 ] && gate_holds_worktree "$target"; then
  heavy_main="${NUCLEOS_HEAVY_MAIN:-$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")}"
  if [ "${OS:-}" = Windows_NT ]; then heavy_py="${NUCLEOS_HEAVY_PYTHON:-python}"; else heavy_py="${NUCLEOS_HEAVY_PYTHON:-python3}"; fi
  if heavy_broker "$heavy_main"; then
    # The broker is a native program: under Git bash `$BASH` is `/usr/bin/bash`, which it cannot open.
    heavy_bash="$BASH"
    command -v cygpath >/dev/null 2>&1 && heavy_bash="$(cygpath -m "$BASH")"
    gate_self="$repo_root/scripts/gates.sh"
    if [ -n "$gate_trusted_root" ]; then
      gate_self="$gates_dir/gates.sh"
      export NUCLEOS_GATE_REPO_ROOT="$repo_root"
    fi
    exec "$heavy_py" "$(heavy_entry "$heavy_main")" hold-worktree -- "$heavy_bash" "$gate_self" "$target" ${gate_filter:+--filter "$gate_filter"}
  fi
fi

# Said before the suite runs, not after. The worktree tests assert a space-free checkout path and
# produce ~25 failures when they don't get one — failures whose text points at the tests, so the
# path never comes up unless something names it.
case "$repo_root" in
  *\ *) echo "warning: repo path contains a space ($repo_root) — the worktree tests will fail on it" >&2 ;;
esac

# The test tier, decided after the exec above so the held session decides it from the same inputs.
# The variable is then dropped: the decision is this gate's, and a test or a gate started by one
# must not inherit it.
gate_tier="$(gate_pick_tier "$(git rev-parse --show-toplevel 2>/dev/null || pwd)")"
unset NUCLEOS_GATE_TIER
if [ "$target" = core ] || [ "$target" = all ]; then
  if [ "$gate_tier" = fast ]; then
    echo "gate tier: fast (slow tests are left to the integration layer, .config/nextest.toml)"
  else
    echo "gate tier: all (fast and slow tests)"
  fi
fi

gofmt_gate() {
  # Runs in whatever directory `run` cd'd into. `gofmt -l` lists unformatted files and still
  # exits 0, so the listing itself is the verdict.
  local unformatted
  unformatted="$(gofmt -l .)" || return 1
  [ -z "$unformatted" ] && return 0
  echo "gofmt would rewrite:" >&2
  printf '%s\n' "$unformatted" >&2
  # Every file at once almost always means CRLF, not formatting: gofmt counts a CR as part of the
  # line. .gitattributes pins *.go to LF, but a checkout taken before that landed keeps the CRs.
  echo "hint: if that is every file, re-checkout — .gitattributes pins *.go to LF" >&2
  return 1
}

if [ "$target" = core ] || [ "$target" = all ]; then
  # Which workspace crates clippy and the tests cover. By default all four. scripts/gate-diff.sh
  # narrows it through NUCLEOS_GATE_CRATES (space-separated package names) to the crates a diff
  # touched plus everything that depends on them (nucleos-base <- nucleos-core <- nucleos-app <-
  # nucleos-http <- nucleos-daemon), so a change to an app module does not test the 160k lines of nucleos-core.
  # A name outside the four is a caller's mistake, and the safe answer to it is the whole set.
  gate_crates_all="nucleos-base nucleos-core nucleos-app nucleos-http nucleos-daemon"
  gate_crates="$gate_crates_all"
  # `none` is gate-diff.sh's docs-only diff: the cheap repo checks, no cargo step.
  if [ "${NUCLEOS_GATE_CRATES:-}" = none ]; then
    gate_crates=none
  elif [ -n "${NUCLEOS_GATE_CRATES:-}" ]; then
    gate_bad=""
    for c in $NUCLEOS_GATE_CRATES; do
      case " $gate_crates_all " in *" $c "*) ;; *) gate_bad="$gate_bad $c" ;; esac
    done
    if [ -n "$gate_bad" ]; then
      echo "warning: NUCLEOS_GATE_CRATES names unknown crate(s):$gate_bad — gating all four" >&2
    else
      # Canonical order, duplicates dropped.
      gate_crates=""
      for c in $gate_crates_all; do
        case " $NUCLEOS_GATE_CRATES " in *" $c "*) gate_crates="$gate_crates${gate_crates:+ }$c" ;; esac
      done
    fi
  fi
  gate_pkgs=()
  for c in $gate_crates; do gate_pkgs+=(-p "$c"); done
  # Clippy names no package for the whole set, exactly as before the narrowing: the workspace is it.
  # One `run "core: clippy"` line either way, because test-build-slot.py counts them and the
  # classifier test in core/src/governance/classifier.rs reads each one as a command.
  gate_clippy_pkgs=()
  if [ "$gate_crates" != "$gate_crates_all" ]; then
    gate_clippy_pkgs=("${gate_pkgs[@]}")
    echo "core: gating only $gate_crates"
  fi

  # Cheap repo checks first: pure Python, about a second each, and a red one (an over-long
  # MODULE_MAP row, a comment that narrates history) would otherwise be found only after the
  # half-hour cargo steps. A red one stops the group here: `run` skips every later step, so cargo
  # never starts. NUCLEOS_GATE_KEEP_GOING=1 still runs the rest. The hooks group skips the two
  # checks when this pre-step already ran them (`cheap_checks_done`). No python: nothing here, and
  # the hooks group reports it.
  cheap_checks_done=""
  cheap_py=""
  for candidate in python3 python; do
    if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "" >/dev/null 2>&1; then
      cheap_py="$candidate"
      break
    fi
  done
  if [ -n "$cheap_py" ]; then
    # First of all: a key collision fails in seconds and nothing expensive starts.
    run "core: cheap check: unique keys" . unique_keys_check "$cheap_py"
    [ -n "$failures" ] && [ -z "${failures##*unique keys*}" ] && unique_keys_red=1
    run "core: cheap check: repo invariants" . "$cheap_py" scripts/check_invariants.py
    run "core: cheap check: comment history" . "$cheap_py" scripts/comment_history.py
    cheap_checks_done=1
    if [ -n "$failures" ] && [ "${NUCLEOS_GATE_KEEP_GOING:-0}" != 1 ]; then
      printf 'fail fast: cheap repo check red, so no cargo step starts\n' >&2
      [ -z "${failures##*unique keys*}" ] && printf 'fail fast: unique keys\n' >&2
      [ -z "${failures##*invariants*}" ] && printf 'fail fast: repo invariants\n' >&2
      [ -z "${failures##*comment history*}" ] && printf 'fail fast: comment history\n' >&2
    fi
  fi

  # Closed after the test step. Without python no check ran, so a docs-only gate is red, not empty.
  if [ "$gate_crates" = none ]; then
    [ -n "$cheap_py" ] || run "core: cheap checks need python" . false
  else
  run "core: fmt"    . cargo fmt --all -- --check
  # `cargo fmt` compiles nothing and takes no --target-dir, so it needs no flag.
  gate_build_args check,test
  # NUCLEOS_GATE_SKIP_CLIPPY=1: the verify executor sets it on a test unit whose group's check unit
  # (the same clippy) already passed for this very tree; running it again costs ~6.5 minutes twice.
  # NUCLEOS_GATE_LIGHT=1: a light leaf's gate, its only compile step before the selected tests.
  if [ "${NUCLEOS_GATE_LIGHT:-}" = 1 ]; then
    run "core: check" . cargo check ${gate_args[@]+"${gate_args[@]}"} ${gate_clippy_pkgs[@]+"${gate_clippy_pkgs[@]}"} --all-targets
  elif [ "${NUCLEOS_GATE_SKIP_CLIPPY:-}" = 1 ]; then
    echo "core: clippy skipped: the check unit already passed for this tree"
  else
    run "core: clippy" . cargo clippy ${gate_args[@]+"${gate_args[@]}"} ${gate_clippy_pkgs[@]+"${gate_clippy_pkgs[@]}"} --all-targets -- -D warnings
  fi
  # Every target (lib, bin, tests/): `--lib` alone would skip the binary's tests. And every
  # selected workspace crate under core/ (all four unless NUCLEOS_GATE_CRATES narrowed it, see
  # above): `-p nucleos-core` alone would skip the modules moved down to core/crates/nucleos-base,
  # the ones moved up to core/crates/nucleos-app, the HTTP layer (core/crates/nucleos-http) and the
  # daemon binary (core/crates/nucleos-daemon).
  # A narrowed set always keeps every crate above the changed one, so what it leaves out are crates
  # that do not compile the change. The file-reading guards that read every crate's sources at run
  # time (core/tests/file_size.rs, module_map.rs, no_legacy_telegram.rs, routes_still_used.rs) are
  # compiled into nucleos-daemon's unit tests (core/src/main.rs), the one crate every narrowed set
  # keeps, so no core diff skips them; the gap of their nucleos-core days is closed.
  #
  # cargo-nextest when it is installed: one process per test, scheduled across every core. Measured
  # 2026-10-07 on master, both under the same load: `cargo test` ran the suite in ~37 min (median
  # of the broker log), nextest in 15.5 min — libtest's binaries run one after another and each
  # waits for its slowest test.
  #
  # Fail fast: `--max-fail=1` stops the run at the first test that fails for good. nextest counts a
  # failure only after the `retries` of .config/nextest.toml are spent, so a flake that passes on
  # its retry does not stop the run. NUCLEOS_GATE_NO_FAIL_FAST=1 (the daemon sets it on tree gates)
  # widens that to `--max-fail=${NUCLEOS_GATE_MAX_FAIL:-50}`: one fix round sees up to 50 failures, and
  # a systemic break (a duplicate migration number fails every DB test, each retried) stops early
  # instead of holding the broker for hours. NUCLEOS_GATE_MAX_FAIL=all (or 0) restores `--no-fail-fast`.
  #
  # Invariants first: the static guards (file_size, module_map, no_legacy_telegram,
  # routes_still_used, engine_names, migration_numbers, context_files_are_generated) are compiled
  # into nucleos-daemon's unit tests by core/src/test_wiring.rs, as `test_wiring::*`. They read
  # sources, run in seconds, and a red ceiling would otherwise wait out the whole suite. The
  # filter names the module, so a new guard wired there is picked up with no edit here, and an
  # empty match makes nextest exit non-zero ("no tests to run"): the pre-step cannot pass vacuously.
  # Without nextest (CI, a fresh machine) the gate is what it was, plus the same pre-step.
  #
  # Windows: test processes use <dev home>\scratch\test-tmp (Defender-excluded), not %TEMP%. TMPDIR is
  # for Git's MSYS tools. Same dir as `space_free_tempdir` (core/src/execution/git_exec.rs).
  case "$(uname -s 2>/dev/null)" in MINGW*|MSYS*|CYGWIN*)
    test_tmp="${NUCLEOS_DEV_HOME:-C:/nucleos-dev}/scratch/test-tmp"
    if mkdir -p "$test_tmp" 2>/dev/null && test_tmp="$(cd "$test_tmp" && pwd -W 2>/dev/null)" && [ -n "$test_tmp" ]; then
      export TEMP="$test_tmp" TMP="$test_tmp" TMPDIR="$test_tmp" NUCLEOS_TEST_TMP_SET=1
    fi ;;
  esac
  if cargo nextest --version >/dev/null 2>&1; then
    gate_threads nextest
    gate_core_tests nextest
  else
    gate_threads libtest
    gate_core_tests libtest
  fi
  fi # gate_crates != none
fi

if [ "$target" = sidecars ] || [ "$target" = all ]; then
  # Discovered, not listed, so adding a sidecar doesn't mean remembering to edit this file.
  for gomod in "$repo_root"/sidecars/*/go.mod; do
    [ -e "$gomod" ] || continue
    dir="$(dirname "$gomod")"
    name="$(basename "$dir")"
    run "sidecars/$name: gofmt" "$dir" gofmt_gate
    run "sidecars/$name: vet"   "$dir" go vet ./...
    # -race because these are the system's concurrent parts: pollers, long-polling update loops,
    # and a notifier goroutine sharing state with them.
    run "sidecars/$name: test"  "$dir" go test -race ./...
  done
  # Shared Go libraries the sidecars depend on (sidecars/lib/*), gated the same way.
  for gomod in "$repo_root"/sidecars/lib/*/go.mod; do
    [ -e "$gomod" ] || continue
    dir="$(dirname "$gomod")"
    name="lib/$(basename "$dir")"
    run "sidecars/$name: gofmt" "$dir" gofmt_gate
    run "sidecars/$name: vet"   "$dir" go vet ./...
    run "sidecars/$name: test"  "$dir" go test -race ./...
  done
fi

if [ "$target" = shell ] || [ "$target" = all ]; then
  if [ ! -d shell/node_modules ]; then
    echo "shell/node_modules missing — run (cd shell && npm ci) first" >&2
    failures="$failures  shell: deps not installed"$'\n'
  else
    # `tsc -b`, not `tsc --noEmit`: the project uses references, and `-b --noEmit` is rejected
    # outright ("referenced project may not disable emit").
    run "shell: typecheck" shell npx tsc -b
    # Cap vitest's fork count for the gate. Its default is cores-1 (31 forks on a 32-core box) and
    # every test file starts a fresh fork. Beside cargo builds that oversubscribes the CPU until a
    # fork cannot report "started" within vitest's hard-coded 60s START_TIMEOUT (in its cli-api
    # chunk, not a config option), which surfaces as "[vitest-pool]: Failed to start forks worker"
    # although every test passes. A quarter of the cores, clamped to 2..8, avoids that.
    # VITEST_MAX_WORKERS is vitest's own override; an exported value wins. Local `npm test` keeps
    # the default. On a loaded enough machine the cap is not enough, so `run` retries `shell: test`
    # once with two workers when those timeouts are the only errors (`vitest_only_start_timeouts`).
    if [ -z "${VITEST_MAX_WORKERS:-}" ]; then
      # macOS has no `nproc` (coreutils is not in the base system); `sysctl -n hw.ncpu` is its own
      # count. Windows Git Bash and Linux keep `nproc`, then NUMBER_OF_PROCESSORS, then 4.
      cores="$(nproc 2>/dev/null || { [ "$(uname -s 2>/dev/null)" = Darwin ] && sysctl -n hw.ncpu 2>/dev/null; } || echo "${NUMBER_OF_PROCESSORS:-4}")"
      w=$((cores / 4)); [ "$w" -lt 2 ] && w=2; [ "$w" -gt 8 ] && w=8
      export VITEST_MAX_WORKERS="$w"
    fi
    # In a worktree `shell/node_modules` is usually a junction to the main checkout's. Vitest then
    # loads itself a second time through the junction's real path and every file fails with "failed
    # to find the current suite". Run it from the directory that really owns node_modules, pointing
    # `--root` back at this tree's shell/. A real node_modules keeps plain `npm test`.
    shell_main="$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")"
    if [ -d "$shell_main/shell/node_modules" ] && [ shell/node_modules -ef "$shell_main/shell/node_modules" ] \
        && [ "$(cd shell && pwd -P)" != "$(cd "$shell_main/shell" && pwd -P)" ]; then
      run "shell: test"      "$shell_main/shell" npx vitest run --root "$(cd shell && pwd -P)" ${NUCLEOS_GATE_VITEST_ARGS:-}
    else
      run "shell: test"      shell npm test
    fi
    # The docs site (site/) is built and tested here, so a broken site is red. It stays inside
    # `shell`: a tree that never touches the shell and has no site/node_modules is unaffected.
    run "shell: stage docs" shell node --test scripts/stage-docs.test.mjs
    gate_site
    # The one property no test runner can check, because a Content-Security-Policy is enforced by
    # the engine and jsdom does not enforce one. It matters here more than it would elsewhere:
    # `tauri.conf.json` carries a permissive `devCsp` alongside the strict `csp`, so a dependency
    # that injects a <style> works every day in `tauri dev` and is refused the first time somebody
    # installs a build. Three of this app's surfaces were in exactly that state when this gate
    # first ran. Builds its own bundle (~30s) rather than trusting one on disk.
    run "shell: csp"       . node scripts/csp-gate.mjs
    # Promotion stub (spec R9.5), off: enable once `phone-check --report` is stable and tier 1/2 are
    # clean. --ci fails open without a browser; then add scripts/phone-check.mjs to the shell reads:.
    # if [ "${NUCLEOS_PHONE_GATE:-0}" = 1 ]; then run "shell: phone" . node scripts/phone-check.mjs --ci; fi
  fi
fi

if [ "$target" = site ]; then
  gate_site
fi

if [ "$target" = tauri ] || [ "$target" = all ]; then
  # shell/src-tauri is deliberately excluded from the cargo workspace (see the root Cargo.toml),
  # which means the root `cargo fmt --all`, `cargo clippy --all-targets` and `cargo test
  # -p nucleos-core` every one of them miss it. Until these three lines existed its Rust side was
  # compiled only as a side effect of `npm run tauri build`, and its tests were never run at all --
  # so a test written there was code nobody executed.
  #
  # Guarded on shell/dist because `tauri::generate_context!()` embeds the built frontend at COMPILE
  # time: without it the crate does not compile, and the gate would report a Rust failure for a
  # missing frontend. shell/dist is gitignored, so a fresh clone or worktree has none: the gate builds
  # it here (`npm ci` first if node_modules is absent) and only a failed build is a failure.
  # Whether the branch touches shell/ at all is decided upstream: scripts/gate-diff.sh selects the
  # tauri target only for such a diff.
  if [ ! -d shell/dist ]; then
    if [ ! -d shell/node_modules ]; then
      run "shell/src-tauri: npm ci" shell npm ci
    fi
    # Fail-open: without site/node_modules the docs are simply not bundled (`npm run build` stages
    # them when site/dist exists).
    if [ -d site/node_modules ]; then
      run "site: build (for tauri)" site npm run build
    fi
    run "shell/src-tauri: frontend build" shell npm run build
    if [ ! -d shell/dist ] && [ -z "$failures" ]; then
      failures="$failures  shell/src-tauri: frontend build failed"$'\n'
    fi
  fi
  gate_tauri_target
  if [ -d shell/dist ]; then
    run "shell/src-tauri: fmt"    shell/src-tauri cargo fmt --all -- --check
    run "shell/src-tauri: clippy" shell/src-tauri cargo clippy "${tauri_td[@]}" --all-targets -- -D warnings
    run "shell/src-tauri: test"   shell/src-tauri cargo test "${tauri_td[@]}"
  fi
  # The voice pillar's Rust side (voice.rs, voice_capture.rs, dictation.rs): its decisions are pure
  # and tested, so this one has to run wherever the crate can compile -- including a checkout with
  # no shell/node_modules and so no shell/dist. `generate_context!()` only needs `frontendDist` to
  # be a directory, so without a built frontend it is pointed at the tracked icons folder for this
  # run alone (tauri-build reads TAURI_CONFIG as a merge patch); a built one is used as it is.
  if [ -d shell/dist ]; then
    run "shell/src-tauri: voice test" . cargo test "${tauri_td[@]}" --manifest-path shell/src-tauri/Cargo.toml
  else
    TAURI_CONFIG='{"build":{"frontendDist":"icons"}}' \
      run "shell/src-tauri: voice test" . cargo test "${tauri_td[@]}" --manifest-path shell/src-tauri/Cargo.toml
  fi
fi

# The Python this repo ships. In `all`, unlike `security`, because it is offline and hermetic and
# because being outside the everyday command is exactly how it went uncovered.
#
# `core/hooks/ask_daemon.py` is not a helper script: `core/src/autopilot.rs` and `core/src/triage.rs`
# both `include_str!` it (`.claude/hooks/ask_daemon.py` is a byte copy the tests hold equal), so it
# is compiled INTO the daemon, and its filter decides whether a git operation a person
# types is refused and sent to the queue. It shipped with a hole that a `cd` walked through — the
# filter read only the first two tokens of the command — and nothing here would have noticed,
# because nothing here ran it. Found by accident, in use.
if [ "$target" = hooks ] || [ "$target" = all ]; then
  # `python3` first: it is the name on CI images and on Linux, while Windows installs generally
  # answer to `python`.
  #
  # RUN, don't locate. Windows ships an App Execution Alias at
  # `AppData/Local/Microsoft/WindowsApps/python3` that is not an interpreter: it prints "Python was
  # not found" and exits 49. `command -v` finds it, so a check that only looks for the name picks
  # the stub over the real Python installed beside it and the whole leg fails with a message about
  # the Microsoft Store. Measured on this machine, first run of this gate.
  py=""
  for candidate in python3 python; do
    if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "" >/dev/null 2>&1; then
      py="$candidate"
      break
    fi
  done
  if [ -z "$py" ]; then
    echo "python missing — the hook filter and eval approver need it (scripts/doctor.sh reports this)" >&2
    failures="$failures  hooks: python not installed"$'\n'
  else
    run "hooks: filter"   . "$py" scripts/test-hook-filter.py
    run "hooks: ask_daemon roles" . "$py" core/hooks/test_ask_daemon_roles.py
    run "hooks: ask_daemon utf8" . "$py" core/hooks/test_ask_daemon_utf8.py
    run "hooks: conductor" . "$py" scripts/test-conductor-hook.py
    run "hooks: agent model" . "$py" scripts/test-agent-model-hook.py
    run "hooks: generated context" . "$py" scripts/test-generated-context-hook.py
    run "gates: summary"  . "$py" scripts/test-gates-summary.py
    run "gates: own target" . "$py" scripts/test-own-cargo-target.py
    run "docs: refs tests"  . "$py" scripts/test-docs-refs.py
    run "docs: refs"        . "$py" scripts/docs_refs.py
    run "comments: history tests" . "$py" scripts/test-comment-history.py
    if [ -z "${cheap_checks_done:-}" ]; then run "comments: history" . "$py" scripts/comment_history.py; fi
    run "gates: warm seed" . "$py" scripts/test-gate-seed.py
    run "gates: build slot" . "$py" scripts/test-build-slot.py
    run "gates: sandbox group" . "$py" scripts/tests/test_gates_sandbox_group.py
    run "gates: test tiers" . "$py" scripts/tests/test_test_tiers.py
    run "gates: diff scope" . "$py" scripts/tests/test_gate_diff_scope.py
    run "gates: trusted scripts" . "$py" scripts/tests/test_gate_trusted.py
    run "daemon: from copy" . "$py" scripts/test-run-daemon.py
    # Hermetic like its neighbours: the network is behind one seam the test swaps out, so this
    # runs green on a machine with no route to OpenRouter at all.
    run "models: refresh"   . "$py" scripts/test-refresh-models.py
    run "git: worktree sync" . "$py" scripts/test-post-checkout.py
    run "migrate: ai layout" . "$py" scripts/test-migrate-ai-layout.py
    # One version for shell, core and sidecars: every manifest must agree with VERSION.
    run "release: versions" . "$py" scripts/bump-version.py --check
    run "git: reference-transaction" . "$py" scripts/test-reference-transaction.py
    run "release: bump"     . "$py" scripts/test-bump-version.py
    run "release: manifest" . "$py" scripts/test-release-manifest.py
    run "release: install"  . "$py" scripts/test-install-scripts.py
    run "repo: invariants"  . "$py" scripts/test-check-invariants.py
    # The checkout itself, not just the checker's unit tests: a duplicate, unsorted or dangling
    # module map row fails here before it reaches master.
    if [ -z "${cheap_checks_done:-}" ]; then run "repo: invariants (checkout)" . "$py" scripts/check_invariants.py; fi
    run "repo: module map fix" . "$py" scripts/test-fix-module-map.py
    # The published pages carry no spec reference; core/MODULE_MAP.md is one of them and a change
    # to it selects this group. Needs only node and git (the manifest has no dependencies), so it
    # runs without site/node_modules; a machine without node skips it, the shell group still runs it.
    if command -v node >/dev/null 2>&1; then
      run "site: spec refs" . node --test site/tests/spec-refs.test.mjs
    else
      echo "node missing — skipping site: spec refs (the shell group runs it)" >&2
    fi
    run "repo: begin guard" . "$py" scripts/test_begin_invariants.py
    run "repo: db health" . "$py" -m unittest discover -s scripts/db_health_tests -p 'test_*.py'
    run "db: measure" . "$py" scripts/tests/test_db_measure.py
    run "hooks: ask_daemon wait cap" . "$py" core/hooks/test_ask_daemon_nowaitmax.py
    run "hooks: claims context" . "$py" core/hooks/tests/test_claims_context.py
    run "hooks: push permission" . "$py" core/hooks/tests/test_push_permission.py
    run "hooks: node gate routes" . "$py" -m pytest -q -p no:cacheprovider core/hooks/tests/test_node_gate_routes.py
    run "git: commit-msg" . "$py" scripts/test-commit-msg.py
    run "git: precommit hook" . "$py" scripts/tests/test_precommit_hook.py
    run "repo: module map check" . "$py" scripts/tests/test_module_map_check.py
    run "repo: decision watch" . "$py" scripts/tests/test_decision_watch.py
    run "gates: wiring inline" . "$py" scripts/tests/test_gates_wiring_inline.py
    run "gates: comment-only diff" . "$py" scripts/test_comment_only_diff.py
    # A test file nothing runs asserts nothing: this fails on a tracked one that no gate reaches.
    run "repo: tests wired tests" . "$py" scripts/test-tests-wired.py
    run "repo: tests wired" . "$py" scripts/check_tests_wired.py
    # The scripts of the bundled `nucleos-dev` workflow, which the daemon packages and every
    # project's controller runs from its library copy. Their tests used to run only from a
    # catalog outside the tree, which a fresh clone does not have.
    for bundle_test in core/assets/nucleos-dev/scripts/test_*.py; do
      case "${bundle_test##*/}" in
        # Bare test functions with no runner of their own: run as scripts they assert nothing.
        test_tree_plan.py|test_tree_packet.py) run "workflow: $(basename "$bundle_test" .py)" . "$py" -m pytest -q -p no:cacheprovider "$bundle_test" ;;
        *) run "workflow: $(basename "$bundle_test" .py)" . "$py" "$bundle_test" ;;
      esac
    done
    # The route index freshness gate: self-test plus the real http.rs vs. index comparison.
    run "workflow: route index" . "$py" scripts/test-route-index-gate.py
  fi
fi

# The stack targets are offline and hermetic; these are neither. `cargo audit` fetches RustSec's
# advisory database, and both need tools the other gates do not, so putting them in `all` would make
# the everyday local command need network access and two extra installs.
if [ "$target" = security ]; then
  if ! command -v cargo-audit >/dev/null 2>&1; then
    echo "cargo-audit missing — run cargo install cargo-audit --locked first" >&2
    failures="$failures  security: cargo-audit not installed"$'\n'
  else
    # Advisories the project has consciously accepted, one `--ignore <ID>` per entry. Kept short on
    # purpose: a silent ignore hides a real finding, so every ID added here needs a reason beside it.
    # TODO(controller): after a real `cargo audit` run, list the RUSTSEC ids of the unmaintained
    # gtk3-family crates (pulled in by tauri/wry on Linux) here, each with a one-line reason and a
    # revisit date. Do not guess ids.
    audit_ignore=(
      # RUSTSEC-2026-0459: libsqlite3-sys 0.37.0 bundles a C SQLite with CVE-2026-119375 (medium,
      # 6.8); fixed in libsqlite3-sys >=0.39.0. Not fixable yet: it arrives only through sqlx 0.9.0,
      # whose sqlx-sqlite caps libsqlite3-sys at <0.38 (sqlx main widens that to <0.40, unreleased).
      # Accepted for now: exploiting it needs the app to open an attacker-written .db together with
      # a -wal of a different page size, and NucleOS opens only databases it created itself.
      # Remove once sqlx releases a version allowing libsqlite3-sys >=0.39; review by 2026-12-09.
      RUSTSEC-2026-0459
      # RUSTSEC-2026-0724: zbus 5.18.0, a message with an unknown header field can cut a program off
      # from D-Bus (medium, 5.5); fixed in zbus >=6.9.0. Not fixable with stable releases: the shell
      # lock gets zbus 5 from tauri-plugin-notification and tauri-plugin-opener (latest stable and
      # alpha both pin ^5), and the core lock from keyring 4.x (only keyring 5.0.0-alpha moves to
      # zbus 6). zbus is built only on Linux/BSD targets, never on Windows. Accepted by the owner
      # 2026-12-28; remove once tauri plugins and keyring ship stable zbus 6; review by 2027-01-31.
      RUSTSEC-2026-0724
    )
    audit_args=()
    for id in ${audit_ignore[@]+"${audit_ignore[@]}"}; do audit_args+=(--ignore "$id"); done
    run "security: deps" . cargo audit ${audit_args[@]+"${audit_args[@]}"}
    # shell/src-tauri is outside the workspace (see Cargo.toml `exclude`) and has its own
    # Cargo.lock, which the workspace audit above never reads.
    run "security: deps (shell/src-tauri)" . cargo audit --file shell/src-tauri/Cargo.lock ${audit_args[@]+"${audit_args[@]}"}
  fi

  # Known-vulnerable Go dependencies, per module (sidecars/* and sidecars/lib/*), reachability-aware.
  if ! command -v govulncheck >/dev/null 2>&1; then
    echo "govulncheck missing — run go install golang.org/x/vuln/cmd/govulncheck@v1.9.0 first" >&2
    failures="$failures  security: govulncheck not installed"$'\n'
  else
    for gomod in "$repo_root"/sidecars/*/go.mod "$repo_root"/sidecars/lib/*/go.mod; do
      [ -e "$gomod" ] || continue
      dir="$(dirname "$gomod")"
      run "security: govulncheck ${dir#"$repo_root"/}" "$dir" govulncheck ./...
    done
  fi

  # Production dependencies of the shell only: dev tooling does not ship.
  if ! command -v npm >/dev/null 2>&1; then
    echo "npm missing — install Node to audit the shell's JavaScript dependencies" >&2
    failures="$failures  security: npm not installed"$'\n'
  else
    run "security: npm audit (shell)" shell npm audit --audit-level=high --omit=dev
  fi

  if ! command -v gitleaks >/dev/null 2>&1; then
    echo "gitleaks missing — run go install github.com/zricethezav/gitleaks/v8@v8.30.0 first" >&2
    failures="$failures  security: gitleaks not installed"$'\n'
  else
    # Never print a detected secret into a CI log: `--redact` is part of this gate's contract.
    run "security: secrets" . gitleaks detect --redact --no-banner
  fi
fi

# The build broker's own tests (scripts/heavy.py, its hook and its watch screens). Not in `all`:
# they take about six minutes, almost all of it real waiting on queues, locks and child processes,
# and they cover a tool only the owner's machine runs; CI runs this target on its own Windows leg.
if [ "$target" = broker ]; then
  py=""
  for candidate in python3 python; do
    if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "" >/dev/null 2>&1; then
      py="$candidate"
      break
    fi
  done
  if [ -z "$py" ]; then
    echo "python missing — the broker tests need it (scripts/doctor.sh reports this)" >&2
    failures="$failures  broker: python not installed"$'\n'
  else
    # NUCLEOS_HEAVY_LOCAL: the code under test is this checkout's broker, not master's staged one.
    # NUCLEOS_DEV_ANOMALIES=0: unittest does not load conftest.py, and a detached anomaly tick
    # spawned by a test's broker run writes into (and holds files open in) that test's temp dir.
    NUCLEOS_HEAVY_LOCAL=1 NUCLEOS_DEV_ANOMALIES=0 run "broker: tests" . "$py" scripts/heavy_tests/run_bounded.py -s scripts/heavy_tests -p 'test_*.py'
    # G6 (known red replayed per source state) lives in heavy_cache.py; its tests sit in
    # test-gate-seed.py (hooks: "gates: warm seed"), outside the discovery above, so a change to
    # heavy_cache.py alone still runs them here.
    # NUCLEOS_TREE_TARGET_DIR= (empty is unset): a tree's gate must not hand its own target dir
    # to the broker runs these tests make.
    NUCLEOS_TREE_TARGET_DIR= NUCLEOS_HEAVY_LOCAL=1 NUCLEOS_DEV_ANOMALIES=0 run "broker: red verdict" . "$py" scripts/test-gate-seed.py RedVerdictTests
    NUCLEOS_TREE_TARGET_DIR= NUCLEOS_HEAVY_LOCAL=1 NUCLEOS_DEV_ANOMALIES=0 run "broker: heavy logs" . "$py" scripts/tests/test_heavy_logs.py
    NUCLEOS_TREE_TARGET_DIR= NUCLEOS_HEAVY_LOCAL=1 NUCLEOS_DEV_ANOMALIES=0 run "broker: heavy loadtest" . "$py" scripts/tests/test_heavy_loadtest.py
  fi
fi

# The sandbox group, opt-in (`bash scripts/gates.sh sandbox`): the daemon's `--sandbox-probe`, then
# the `#[ignore]` tests that need the installed Windows sandbox account (and, for the install test,
# an elevated shell). Not in `all`: both log on as a real OS account. A machine without the install
# FAILS at the probe ("sandbox: not installed"): never a silent skip and never a pass. The account
# tests run only after a green probe, even under NUCLEOS_GATE_KEEP_GOING=1, and the probe is never
# retried: a bad logon is attempted once per run, or the account locks. The tests run
# ignored-only. The selector
# is by module, so win::install::tests::install_then_uninstall_leaves_no_account_group_or_filter
# is picked up when it lands. Serial, fail-fast and `--retries 0` on the command line (the profile's
# default of one retry would repeat a failed logon, which counts against the account's lockout).
if [ "$target" = sandbox ]; then
  case "$(uname -s 2>/dev/null)" in
    MINGW*|MSYS*|CYGWIN*) ;;
    *)
      echo "sandbox: the Windows sandbox tests need Windows: not run" >&2
      failures="$failures  sandbox: not Windows, nothing ran"$'\n'
      print_summary
      exit "$?" ;;
  esac
  gate_build_args build
  run "sandbox: probe" . cargo run ${gate_args[@]+"${gate_args[@]}"} -p nucleos-daemon --bin nucleos-core -- --sandbox-probe
  if [ -n "$failures" ] || [ -n "$unadmitted" ]; then
    # Not left to `run`: its keep-going mode would still start them.
    printf 'skip sandbox: test (the probe did not pass)\n'
    skipped="$skipped  sandbox: test"$'\n'
  else
    if [ -z "${NUCLEOS_SANDBOX_TEST_USER:-}" ] || [ -z "${NUCLEOS_SANDBOX_TEST_PASSWORD:-}" ] || [ -z "${NUCLEOS_SANDBOX_TEST_SID:-}" ]; then
      echo "sandbox: account not installed (NUCLEOS_SANDBOX_TEST_USER / _PASSWORD / _SID unset): the account tests will fail" >&2
    fi
    sandbox_filter='test(/^sandbox::win::launch::tests::/) | test(/^sandbox::win::install::tests::/)'
    if cargo nextest --version >/dev/null 2>&1; then
      run "sandbox: test" . cargo nextest run ${gate_args[@]+"${gate_args[@]}"} -p nucleos-core --run-ignored ignored-only --max-fail=1 --test-threads 1 --retries 0 -E "$sandbox_filter"
    else
      run "sandbox: test" . cargo test ${gate_args[@]+"${gate_args[@]}"} -p nucleos-core --lib sandbox::win:: -- --ignored --test-threads 1
    fi
  fi
fi

print_summary
exit "$?"
