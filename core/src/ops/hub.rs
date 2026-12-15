//! The single task behind `GET /ops/live`, moulded on the fleet's hub: started by the first
//! subscriber, stopped by the last. It reads `state_transitions` when [`Topic::Transitions`] is
//! bumped and fans the rows out. The messages are documented in `core/src/ops.rs`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Serialize;
use sqlx::SqlitePool;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::snapshot::{self, Snapshot};
use crate::transition::{self, Transition};
use crate::wake::{self, Topic};

/// One encoded message, newline included.
pub(super) type Line = Arc<str>;

/// Most rows a returning client is replayed; further behind, it gets a snapshot.
const REPLAY_LIMIT: i64 = 1000;
/// Most rows read per query while broadcasting.
const BATCH: i64 = 500;
/// Lines a subscriber may leave unread before it is resynced with a snapshot.
const CLIENT_BUFFER: usize = 256;
/// The bump fires before the writer commits.
const COMMIT_GRACE: Duration = Duration::from_millis(50);
/// The safety net for a bump that came too early or a writer that sent none.
const FALLBACK: Duration = Duration::from_secs(5);

#[derive(Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Message<'a> {
    Snapshot(&'a Snapshot),
    Transition {
        seq: i64,
        at: &'a str,
        entity_kind: &'a str,
        entity_id: &'a str,
        from_state: Option<&'a str>,
        to_state: &'a str,
        cause: &'a str,
        run_id: Option<i64>,
    },
}

fn encode(message: &Message<'_>) -> Line {
    let mut line = serde_json::to_string(message).expect("ops messages always serialize");
    line.push('\n');
    line.into()
}

fn encode_transition(row: &Transition) -> Line {
    encode(&Message::Transition {
        seq: row.seq,
        at: &row.at,
        entity_kind: &row.entity_kind,
        entity_id: &row.entity_id,
        from_state: row.from_state.as_deref(),
        to_state: &row.to_state,
        cause: &row.cause,
        run_id: row.run_id,
    })
}

async fn snapshot_line(pool: &SqlitePool, cursor: i64) -> sqlx::Result<Line> {
    let mut snapshot = snapshot::read(pool).await?;
    // The hub's position, not the database's: rows past it are still to be broadcast.
    snapshot.seq = cursor;
    Ok(encode(&Message::Snapshot(&snapshot)))
}

struct Client {
    id: u64,
    tx: mpsc::Sender<Line>,
    lagged: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    clients: Vec<Client>,
    task: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub(super) struct OpsHub {
    /// The last `seq` broadcast. Held while broadcasting and while building a subscriber's first
    /// lines, so no row is missed between the two.
    cursor: tokio::sync::Mutex<i64>,
    state: Mutex<State>,
}

impl OpsHub {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn subscribe(
        self: &Arc<Self>,
        pool: &SqlitePool,
        since: Option<i64>,
    ) -> sqlx::Result<Subscription> {
        let mut cursor = self.cursor.lock().await;
        // Before the reads, so a bump during them is not lost.
        let wake = wake::subscribe(Topic::Transitions);
        if self.state().task.is_none() {
            *cursor = snapshot::latest_seq(pool).await?;
        }
        let first = first_lines(pool, *cursor, since).await?;

        let (tx, rx) = mpsc::channel(CLIENT_BUFFER);
        let lagged = Arc::new(AtomicBool::new(false));
        let mut state = self.state();
        state.next_id += 1;
        let id = state.next_id;
        state.clients.push(Client {
            id,
            tx,
            lagged: lagged.clone(),
        });
        if state.task.is_none() {
            state.task = Some(tokio::spawn(run(self.clone(), pool.clone(), wake)));
        }
        drop(state);
        Ok(Subscription {
            hub: self.clone(),
            pool: pool.clone(),
            id,
            first,
            rx,
            lagged,
        })
    }

    fn publish(&self, line: Line) {
        self.state()
            .clients
            .retain(|client| match client.tx.try_send(line.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    client.lagged.store(true, Ordering::Release);
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
    }

    async fn broadcast(&self, pool: &SqlitePool) -> sqlx::Result<()> {
        let mut cursor = self.cursor.lock().await;
        loop {
            let rows = transition::list_since(pool, *cursor, BATCH).await?;
            for row in &rows {
                self.publish(encode_transition(row));
                *cursor = row.seq;
            }
            if (rows.len() as i64) < BATCH {
                return Ok(());
            }
        }
    }

    fn unsubscribe(&self, id: u64) {
        let mut state = self.state();
        state.clients.retain(|client| client.id != id);
        if state.clients.is_empty()
            && let Some(task) = state.task.take()
        {
            task.abort();
        }
    }
}

/// The replay after `since`, or a snapshot when there is no `since` or it cannot be honoured.
async fn first_lines(
    pool: &SqlitePool,
    cursor: i64,
    since: Option<i64>,
) -> sqlx::Result<VecDeque<Line>> {
    if let Some(since) = since {
        let oldest: Option<i64> = sqlx::query_scalar("SELECT MIN(seq) FROM state_transitions")
            .fetch_one(pool)
            .await?;
        let known = since >= 0 && since <= cursor && oldest.is_none_or(|seq| since >= seq - 1);
        if known {
            let rows = transition::list_since(pool, since, REPLAY_LIMIT + 1).await?;
            let missed: Vec<_> = rows.iter().filter(|row| row.seq <= cursor).collect();
            if missed.len() as i64 <= REPLAY_LIMIT {
                return Ok(missed.into_iter().map(encode_transition).collect());
            }
        }
    }
    Ok(VecDeque::from([snapshot_line(pool, cursor).await?]))
}

async fn run(hub: Arc<OpsHub>, pool: SqlitePool, mut wake: watch::Receiver<u64>) {
    loop {
        tokio::select! {
            changed = wake.changed() => {
                if changed.is_err() {
                    tokio::time::sleep(FALLBACK).await;
                }
                tokio::time::sleep(COMMIT_GRACE).await;
            }
            _ = tokio::time::sleep(FALLBACK) => {}
        }
        if let Err(error) = hub.broadcast(&pool).await {
            tracing::warn!(%error, "ops: could not read state transitions");
        }
    }
}

pub(super) struct Subscription {
    hub: Arc<OpsHub>,
    pool: SqlitePool,
    id: u64,
    first: VecDeque<Line>,
    rx: mpsc::Receiver<Line>,
    lagged: Arc<AtomicBool>,
}

impl Subscription {
    /// The next line to send. Safe to drop mid-way: a pending resync stays pending.
    pub(super) async fn next(&mut self) -> Option<Line> {
        if let Some(line) = self.first.pop_front() {
            return Some(line);
        }
        if self.lagged.load(Ordering::Acquire) {
            let cursor = self.hub.cursor.lock().await;
            match snapshot_line(&self.pool, *cursor).await {
                Ok(line) => {
                    while self.rx.try_recv().is_ok() {}
                    self.lagged.store(false, Ordering::Release);
                    return Some(line);
                }
                // Ending the stream makes the client reconnect, which resyncs it.
                Err(error) => {
                    tracing::warn!(%error, "ops: resync failed");
                    return None;
                }
            }
        }
        self.rx.recv().await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    async fn record(pool: &SqlitePool, id: i64) -> i64 {
        transition::record(pool, "run", id, None, "running", "start", Some(id))
            .await
            .unwrap()
    }

    async fn next(subscription: &mut Subscription) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), subscription.next())
            .await
            .expect("a line in time")
            .expect("an open stream");
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn a_snapshot_comes_first_and_then_each_new_transition() {
        let pool = crate::testdb::fresh_pool().await;
        let before = record(&pool, 1).await;
        let hub = Arc::new(OpsHub::default());
        let mut subscription = hub.subscribe(&pool, None).await.unwrap();

        let first = next(&mut subscription).await;
        assert_eq!(first["t"], "snapshot");
        assert_eq!(first["seq"], before);
        assert_eq!(first["stages"].as_array().unwrap().len(), 10);

        let after = record(&pool, 2).await;
        let second = next(&mut subscription).await;
        assert_eq!(second["t"], "transition");
        assert_eq!(second["seq"], after);
        assert_eq!(second["entity_id"], "2");
    }

    #[tokio::test]
    async fn a_known_seq_replays_what_was_missed_and_an_unknown_one_gets_a_snapshot() {
        let pool = crate::testdb::fresh_pool().await;
        let first = record(&pool, 1).await;
        let second = record(&pool, 2).await;
        let hub = Arc::new(OpsHub::default());

        let mut resumed = hub.subscribe(&pool, Some(first)).await.unwrap();
        let replayed = next(&mut resumed).await;
        assert_eq!(replayed["t"], "transition");
        assert_eq!(replayed["seq"], second);

        let mut ahead = hub.subscribe(&pool, Some(second + 100)).await.unwrap();
        assert_eq!(next(&mut ahead).await["t"], "snapshot");

        sqlx::query("DELETE FROM state_transitions WHERE seq <= ?")
            .bind(first)
            .execute(&pool)
            .await
            .unwrap();
        let mut pruned = hub.subscribe(&pool, Some(first - 1)).await.unwrap();
        assert_eq!(next(&mut pruned).await["t"], "snapshot");
    }

    #[tokio::test]
    async fn a_lagging_subscriber_is_resynced_with_a_snapshot() {
        let pool = crate::testdb::fresh_pool().await;
        let hub = Arc::new(OpsHub::default());
        let mut subscription = hub.subscribe(&pool, None).await.unwrap();
        next(&mut subscription).await;

        for _ in 0..=CLIENT_BUFFER {
            hub.publish("{}\n".into());
        }
        assert_eq!(next(&mut subscription).await["t"], "snapshot");
        assert!(subscription.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_task_lives_from_the_first_subscriber_to_the_last() {
        let pool = crate::testdb::fresh_pool().await;
        let hub = Arc::new(OpsHub::default());
        assert!(hub.state().task.is_none());

        let one = hub.subscribe(&pool, None).await.unwrap();
        let two = hub.subscribe(&pool, None).await.unwrap();
        assert!(hub.state().task.is_some());
        drop(one);
        assert!(hub.state().task.is_some());
        drop(two);
        assert!(hub.state().task.is_none());
    }
}
