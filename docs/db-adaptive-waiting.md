# Adaptive waiting on the SQLite write path

## Problem

The daemon writes through one dedicated connection (`storage::open`, split layout). When the host
disk saturates, a write holds the lock for seconds and every other writer queues behind it. A fixed
10 s acquire timeout then fails user-facing requests (`pool timed out while waiting for an open
connection`) exactly when the machine is slowest, and periodic pollers keep adding to the queue.

## What exists

`nucleos_base::write_latency` keeps a rolling window (last 256 samples, 120 s by default) of write
latencies. Samples come from the measured write holds (`storage::load`: autocommit writes and
`begin_write` transactions) and from the time `begin_write` spent in the queue.

- `acquire_timeout()` = percentile (p95) x multiplier, clamped to `[min_wait, max_wait]`.
  `begin_write` applies it to the write queue instead of a fixed bound. The pool's own acquire
  timeout is set to `max_wait`, so it is only the outer ceiling.
- `congested()` is true when the percentile reaches `congested_after`. Samples older than the
  window are ignored, so a past stall decays on its own.
- `backoff(base)` returns `base` x 4 while congested.

## Periodic writers

Housekeeping skips a tick while congested (the work is durable and the next tick repeats it):

- session wake listener (`tree_job/session_wake.rs`): skips the scan and lengthens its gaps;
- orphaned concurrency slot sweep in the job drive tick (`execution/job/drive.rs`);
- channel outbox prune (`channels/outbox.rs`).

Not changed: the quota history prune (`quota.rs`, outside this node's paths) can use
`write_latency::congested()` the same way.

## Configuration

Nothing is machine-specific; defaults are in `WriteWaitConfig::default()`, read once from the
environment:

| Variable | Default | Meaning |
|---|---|---|
| `NUCLEOS_DB_WRITE_WAIT_MIN_MS` | 10000 | shortest queue wait |
| `NUCLEOS_DB_WRITE_WAIT_MAX_MS` | 60000 | longest queue wait (never below min) |
| `NUCLEOS_DB_WRITE_WAIT_MULTIPLIER` | 8 | percentile multiplier (>= 1) |
| `NUCLEOS_DB_WRITE_CONGESTED_MS` | 1500 | percentile that counts as congested |
| `NUCLEOS_DB_WRITE_WINDOW_MS` | 120000 | how long a sample counts |

Invalid values are ignored.

## Tests

`write_latency` unit tests simulate a slow writer by recording latencies at a chosen instant (no
sleeps, no database), covering the floor, the ceiling, decay and the config parsing.
