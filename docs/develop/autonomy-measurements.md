---
title: Autonomy measurements
description: The readings that decide whether the tree-autonomy changes stay, their baselines, and how to take each reading again.
---

These are the readings that decide whether the tree-autonomy changes stay. They also say how to take each reading again. Every script listed here is read-only. Each one reads the daemon database (`%LOCALAPPDATA%/nucleos/NucleOS/data/nucleos.db`, opened read-only) and, where noted, the heavy-work broker log (`~/.nucleos/heavy/log.jsonl`).

The tests for these scripts are in `scripts/metrics_tests/test_metrics_scripts.py`:

```
python scripts/metrics_tests/test_metrics_scripts.py
```

## Trees closed without the owner

`scripts/tree_autonomy_rate.py` gives two numbers:

- **The rate:** tree jobs that ended in the window with no owner answer on any of their decisions, out of all tree jobs that ended. Answers from the driver and the shell count as the owner; `auto_default` and agent answers do not.
- **Blocked and failed nodes:** the nodes of those jobs that ended blocked or failed, out of all their nodes.

Baseline, before delivery:

| Window | Without intervention | Rate |
|---|---|---|
| 7 days | 10 of 22 | 0.45 |
| 30 days | 12 of 24 | 0.50 |

In the same baseline, 0 nodes ended blocked and 17 ended failed, out of 51.

Re-run it 7 days after delivery:

```
python scripts/tree_autonomy_rate.py --days 7
python scripts/tree_autonomy_rate.py --days 30
```

To measure exactly the week after delivery, use `--since <delivery time, ISO>` instead of `--days`. The last line of output is JSON. Record both readings next to the baseline above. The change worked if the 7-day rate is above 0.45 and the blocked+failed share is not above 17/51.

## Leaf self-check A/B

The leaf self-check is switched by the leaf self-check flag of the autonomy section in speed.yaml. When it is on, a leaf runs `cargo check --tests` through the heavy broker before it closes.

The offline replay left at least one class of reds inconclusive (n < 5), so the self-check is judged on a live A/B over 7 days. The criteria were registered before the A/B starts and are not changed afterwards:

1. **Gain:** G >= 3C.
   - G is the number of self-check reds the leaf fixed itself (a later green check from the same leaf), times 57 minutes.
   - C is the self-check wall time (broker queue wait plus run), plus the gate slowdown times the checks that overlapped a gate.
2. **False positives:** at most 1 in 8 treated leaves. A false positive is counted conservatively: a treated leaf whose last self-check was red and that did not close done.
3. **Latency:** the p90 of self-check wall time is at most 10 minutes, and exit 75 (broker timeout) is at most 10% of self-checks.
4. **Gate slowdown:** at most 5% per concurrent check, or not distinguishable from zero (the bootstrap 95% interval holds zero).

A criterion with fewer than 5 samples is inconclusive.

The arms are inferred from the heavy log:

- **Treated:** a leaf (agent `leaf-<node id>`) that ran a self-check.
- **Control:** any other leaf in the same window.

The leaf's outcome comes from the status of its work node in the daemon database.

Re-run it 7 days after the flag goes on:

```
python scripts/tree_autonomy_rate.py self-check-ab --days 7
python scripts/tree_autonomy_rate.py --days 7
```

The self-check-ab subcommand prints the four criteria, a review of the gate and a verdict (keep, off or inconclusive). It always exits 0, and its last line is JSON. It also takes `--log` and `--db` to read another broker log or database, and `--since` instead of `--days`. The gate review compares the window with the previous 7 days:

- the gate's mean broker slot wait (of the `scripts/gates.sh` runs);
- the gate red rate.

**Turn-off rule:** the self-check goes off if any of the following holds:

- the gate's mean slot wait rose more than 10%;
- reds per branch did not fall (the gate red rate is not lower);
- any criterion fails.

To turn it off, the owner sets the leaf self-check flag to false in speed.yaml. An inconclusive verdict extends the A/B by another 7 days.

### The review queries (q30/q31) and the broker log

The first measurement (2026-11-09) used two throwaway queries, `q30` and `q31`, that lived in a temp folder and were never kept. Their two readings are now part of `self-check-ab`, so nothing outside `scripts/` is needed:

- **q30, the gate's slot wait:** `review.mean_wait_slot_s` (wait_slot_s of the `scripts/gates.sh` runs in the broker log), this window against the previous 7 days.
- **q31, reds per branch:** `review.red_rate` (the share of gate runs that exited non-zero), same two windows. The rate is the broker-log proxy for reds per branch.

Both are read together with the heavy log, so the one command above is the whole 7-day review. Procedure:

1. Note the time the flag went on. Wait 7 days.
2. Run `python scripts/tree_autonomy_rate.py self-check-ab --since <that time, ISO>`. The output is the four criteria, the review line and the verdict.
3. `off`: set the flag to false. `keep`: leave it on. `inconclusive` (fewer than 5 samples in any class): extend the A/B by 7 days and run it again.

## Broker limits a leaf meets

- **At most 2 leaf checks in flight:** `heavy.py` counts brokers whose `--agent` starts with `leaf-` (NUCLEOS_HEAVY_CAP_MAX, default 2) so one target slot stays free for the gate. A third leaf waits for a place, then exits 75 with the message "nothing was compiled - try again". The leaf closes without the check and records that in its report.
- **Exit 75 and the Bash timeout:** the daemon sets `BASH_DEFAULT_TIMEOUT_MS=600000` and `BASH_MAX_TIMEOUT_MS=720000` for its child runs. With no `--wait-max` and no NUCLEOS_HEAVY_WAIT_MAX, `heavy.py` now ends its wait 30 s before the Bash default timeout (570 s) with exit 75, so the answer arrives before the Bash tool kills the call. Without that variable the wait is unbounded as before.
- **Exit 76:** the stall watchdog fires after 600 s without CPU, inside the 720 s Bash maximum, so its thread dump is written before the Bash tool could kill the call.

## Leaf initial context

The leaf prompt was trimmed so a leaf starts with less context. The measure is the context tokens at a leaf run's first usage report:

| Sample | Median | n |
|---|---|---|
| Before (leaf runs 2026-10-29 .. 2026-11-10) | 35 050 | 489 |
| First reading after (since 2026-11-11T06:00) | 38 075 | 34 |

The first reading after is +8.6%, on a small sample. Re-measure it with `scripts/leaf_initial_context.py`:

```
python scripts/leaf_initial_context.py
```

The defaults compare the before window with everything since the cut. Use `--cut`, `--from` and `--before-until` to move the windows.

## Formatting before the gate (audit)

- **At `node_close`:** the daemon formats the Rust the node owns before the gate (`core/src/tree_job/autofmt.rs`, called from the tree driver). It skips the docs layer.
- **A red that is only formatting:** a red gate whose only failing steps are formatting is healed by the formatter, then re-gated. This covers `cargo fmt` for core and gofmt for the sidecars.
- **A blocked leaf:** a leaf blocked only on the formatter gets the same treatment.
- **Cap:** formatter runs per node are capped.
- **Prettier:** the gate (`scripts/gates.sh`) has no prettier step, so prettier is not run.

The module map and file-size checks have a fallback that needs no compile: `scripts/check_invariants.py`. It mirrors the Rust tests the_module_map_matches_the_files_on_disk and no_core_file_holds_more_code_than_its_ceiling, and `scripts/test-check-invariants.py` holds the fixture tests for that parity.

`scripts/fix_module_map.py` adds a row for every unmapped Rust file:

- a moved file's row follows it to the new path, keeping its description;
- a new file gets a TODO row;
- stale rows are reported, not deleted.

## Dev anomalies calibration

`python scripts/dev_anomalies.py replay --since 30d` on the real heavy log (2026-12-14), alerts per signal. Before: 124. After: 23.

| Signal | Before | After |
| --- | --- | --- |
| build_drift | 56 | 3 |
| test_slow | 20 | 16 |
| flaky | 45 | 0 |
| contention | 2 | 3 |
| stall | 1 | 1 |
| **Total** | **124** | **23** |

Changes, cumulative and in the order measured (build_drift / test_slow / flaky / contention / stall):

| Step | Total | bd / ts / fl / co / st |
| --- | --- | --- |
| Baseline | 124 | 56 / 20 / 45 / 2 / 1 |
| Script runners (the gate) leave the build-drift and slow-test signals; their baselines split compiled vs warm; firing samples held out of the baseline; contention reads wait_token_s | 245 | 152 / 43 / 45 / 4 / 1 |
| Entry must also clear 1.25 x the series p90 | 150 | 63 / 38 / 45 / 3 / 1 |
| A test/file filter marks the series `filtered`; hold applies only to a firing streak | 72 | 10 / 13 / 45 / 3 / 1 |
| The flaky red-then-green pair is informational only | 27 | 10 / 13 / 0 / 3 / 1 |
| Run-up samples of a streak held too (pending list), flushed when it ends | 40 | 18 / 18 / 0 / 3 / 1 |
| p90 factor 1.25 to 1.5 | 31 | 11 / 16 / 0 / 3 / 1 |
| Build drift only on runs that compiled | 23 | 3 / 16 / 0 / 3 / 1 |

The first step grew the count: splitting and holding made series smaller and stricter before the p90 floor and the filter marker removed the mixed populations.

Why each change:

- **Gate runner out of the build-drift and slow-test signals:** one long mixed series (median 12 s to 500 s, p90 4300 s). The gate red-share signal covers the gate.
- **Compiled vs warm, build drift only when compiled:** a run that compiled nothing has no build to drift; its cpu_s is test time. The 7 warm alerts had a median of 1 s against 5000 s runs.
- **p90 floor (1.5x):** series are heavy-tailed (p10 to p90 spans 10x). Without it the replay gives 57 alerts (29 build, 23 test). The MAD floor of 10% does not see the tail; the series' own p90 does. 2.0 would give 21 but is closer to hiding real regressions.
- **`filtered` marker:** `npx vitest run <file>` takes seconds, the whole suite minutes, and both were one series.
- **Hold out of the baseline:** without it a permanent regression is the new normal after ~15 runs. Samples that judge Firing wait in a pending list: if the signal goes Quiet they join the baseline (an excursion that ended), and past 30 held samples the level is accepted as normal. On this log it adds 8 alerts (15 without it), all test_slow/build excursions that last several runs. No permanent regression occurs in these 30 days, so its benefit is not shown here, only its cost.
- **Flaky pair informational:** src_state is the commit, so red then green on one commit is the ordinary fail-first loop. Asking for 3, 6, 10 or 20 different commits a week still gave 12, 7, 3 and 0 alerts. The pair is kept for `report`/`explain`; the flaky-name rule (runner retries, tests_flaky_names) speaks. The log has no names yet (slice 1 is recent), so flaky is 0 until they accrue.
- **Contention:** the wait was read from `wait_slot_s + wait_lock_s`, but the exit-75 runs wait in the token queue (wait_token_s, 540 s each). With the right field the p50 is real. The exit-75 burst rule stays: the 2 hours it fires in (60 of 138 and 14 of 49 runs timed out after 540 s) are real contention even when the p50 is 0. The message now says how many runs timed out.

Not justified: the test_slow alerts on the full nextest series (11 of 16) still have medians that move 3x between weeks (the suite grew); a per-test duration would separate that, and the spec leaves it out of v1.

### Replay re-measured (2026-12-15)

`python scripts/dev_anomalies.py replay --since 30d` over the real log, run by the conductor (exit 0), before the fix below: 24 alerts in 30 d, on 14 days. By detector: test_slow 18, build_drift 3, contention 3, stall 1; the gate red share, failed nodes and free disk signals did not fire. Overall at most 1 alert/day, but 2 on 2026-11-24, 12-04, 12-10 and 3 on 11-25 and 12-06 (bursts of one hour or one incident, not a steady load).

Thresholds: kept as they are (below ~1 alert/day on average; the spec'd engine parameters are unchanged).

One real finding: several test_slow alerts compared against a median of 1 s for `warm:` series (x2620, x1740, x3134). The warm baseline includes runs that did no testing (cache hit / no-op), so any real test run looks like a huge regression. Fix (small, inside `dev_anomalies.py`): `_drift` treats a baseline whose median is below `DRIFT_MIN_MEDIAN_S` = 30 s as Undecidable (it does not fire and does not reset a streak; the sample still joins the baseline). It applies to build_drift and test_slow; the entry rule already needs median + 30 s, so a baseline under 30 s is where the ratio carries no meaning. Test: `test_test_slow_ignores_near_zero_baseline`. The post-fix replay was not re-run in this node (the hook refuses it); the expected effect is only fewer test_slow alerts (the 3 warm ones at least), so the total stays below the measured 24.

Also checked: heavy.sccache_delta writes `sccache_hits`, `sccache_misses`, `sccache_noncacheable`; the build-drift and cold-cache signals read exactly `sccache_hits`/`sccache_misses`.

### Gate red share, failed nodes and free disk (slice 5)

`replay --since 30d` on the real log, before and after adding the gate red-share, failed-node and free-disk signals: 23 alerts both times (3 build_drift, 3 contention, 1 stall, 16 test_slow); the three new signals added none, so no calibration was needed. Their windows are evaluated once at replay time (7 d vs the previous 7 d), so replay shows only the current state: gate red share quiet (57% vs 48%), failed nodes quiet (8% vs 28%), free disk quiet (393 GiB free). Not justified: the gate red-share signal counts every gate outside the main checkout, including the post-gate integration trees, and a history of its alerts and of the failed-node alerts cannot be replayed until `tick` has run for a few weeks.
