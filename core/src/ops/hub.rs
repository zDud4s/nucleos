//! One reader of `state_transitions` fanned out to every `/ops/live` client, in the mould of
//! `fleet::hub`: its task starts with the first subscriber and is aborted with the last. It sleeps on
//! `Topic::Transitions`. A reader whose channel filled gets a fresh snapshot, so nothing is lost.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nucleos_base::wake::{self, Topic};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::heavy::{self, HeavyCache};
use crate::transition::{self, Transition};

/// The wake fires on write, before the writer commits; one later look picks that row up.
const SETTLE: Duration = Duration::from_millis(100);
/// Catches a commit slower than [`SETTLE`] that no later bump follows.
const FALLBACK: Duration = Duration::from_secs(5);
const CLIENT_CAPACITY: usize = 512;
const BATCH: i64 = 500;
/// A `since` further behind than this is answered with a snapshot instead of a replay.
pub const REPLAY_MAX: i64 = 1_000;

pub type Line = Arc<str>;

pub struct OpsHub {
    pool: SqlitePool,
    heavy: Option<Arc<HeavyCache>>,
    /// Held while the log is read and published, and while a client is given its first lines, so
    /// each client sees every `seq` after those lines exactly once.
    gate: tokio::sync::Mutex<()>,
    /// Never held across an await.
    state: std::sync::Mutex<State>,
}

#[derive(Default)]
struct State {
    clients: Vec<Client>,
    task: Option<JoinHandle<()>>,
    /// The last `seq` the task has published.
    cursor: i64,
    next_id: u64,
}

struct Client {
    id: u64,
    tx: mpsc::Sender<Line>,
    lagged: Arc<AtomicBool>,
    /// The last `seq` this client was already given.
    after: i64,
}

impl OpsHub {
    /// A hub whose snapshots have an empty `machine` stage.
    pub fn new(pool: SqlitePool) -> Arc<Self> {
        Self::build(pool, None)
    }

    /// A hub whose snapshots read the heavy queue through `cache`.
    pub fn with_heavy(pool: SqlitePool, cache: Arc<HeavyCache>) -> Arc<Self> {
        Self::build(pool, Some(cache))
    }

    fn build(pool: SqlitePool, heavy: Option<Arc<HeavyCache>>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            heavy,
            gate: tokio::sync::Mutex::new(()),
            state: std::sync::Mutex::new(State::default()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A new client. Its first lines are the rows after `since`, or a snapshot when there is no
    /// `since` to replay from.
    pub async fn subscribe(self: &Arc<Self>, since: Option<i64>) -> sqlx::Result<Subscription> {
        // Read before the gate: a slow probe must not hold up the other clients.
        let heavy = self.heavy_status().await;
        let _gate = self.gate.lock().await;
        let head: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM state_transitions")
            .fetch_one(&self.pool)
            .await?;
        let replay =
            since.filter(|&since| (0..=head).contains(&since) && head - since <= REPLAY_MAX);
        let (first, after) = match replay {
            Some(since) => {
                let rows = transition::list_since(&self.pool, since, REPLAY_MAX).await?;
                let after = rows.last().map_or(since, |row| row.seq);
                (rows.iter().map(transition_line).collect(), after)
            }
            None => {
                let (line, seq) = self.snapshot_line(heavy.as_ref()).await?;
                (VecDeque::from([line]), seq)
            }
        };

        let (tx, rx) = mpsc::channel(CLIENT_CAPACITY);
        let lagged = Arc::new(AtomicBool::new(false));
        let id = {
            let mut state = self.state();
            if state.task.is_none() {
                state.cursor = head;
                state.task = Some(tokio::spawn(run(self.clone())));
            }
            let id = state.next_id;
            state.next_id += 1;
            state.clients.push(Client {
                id,
                tx,
                lagged: lagged.clone(),
                after,
            });
            id
        };
        Ok(Subscription {
            hub: self.clone(),
            id,
            rx,
            lagged,
            first,
        })
    }

    async fn heavy_status(&self) -> Option<Value> {
        heavy::for_snapshot(self.heavy.as_ref()?).await
    }

    async fn snapshot_line(&self, heavy: Option<&Value>) -> sqlx::Result<(Line, i64)> {
        let snapshot = super::snapshot::collect(&self.pool)
            .await?
            .with_machine(heavy);
        let line = json!({"t": "snapshot", "seq": snapshot.seq, "stages": snapshot.stages});
        Ok((line.to_string().into(), snapshot.seq))
    }

    /// Publishes every row committed since the last look.
    async fn drain(&self) {
        let _gate = self.gate.lock().await;
        loop {
            let cursor = self.state().cursor;
            let rows = match transition::list_since(&self.pool, cursor, BATCH).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(%error, "ops hub: could not read the transitions");
                    return;
                }
            };
            for row in &rows {
                self.publish(row);
            }
            if (rows.len() as i64) < BATCH {
                return;
            }
        }
    }

    fn publish(&self, row: &Transition) {
        let line = transition_line(row);
        let mut state = self.state();
        state.cursor = row.seq;
        state.clients.retain(|client| {
            if row.seq <= client.after {
                return true;
            }
            match client.tx.try_send(line.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    client.lagged.store(true, Ordering::Release);
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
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

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.state().task.is_some()
    }
}

async fn run(hub: Arc<OpsHub>) {
    // Subscribed before the first drain, so no write falls between the two.
    let mut wake = wake::subscribe(Topic::Transitions);
    loop {
        hub.drain().await;
        let woken = tokio::select! {
            changed = wake.changed() => {
                if changed.is_err() {
                    return;
                }
                true
            }
            () = tokio::time::sleep(FALLBACK) => false,
        };
        if woken {
            hub.drain().await;
            tokio::time::sleep(SETTLE).await;
        }
    }
}

fn transition_line(row: &Transition) -> Line {
    json!({
        "t": "transition",
        "seq": row.seq,
        "entity_kind": row.entity_kind,
        "id": row.entity_id,
        "from": row.from_state,
        "to": row.to_state,
        "cause": row.cause,
        "run_id": row.run_id.map(|id| id.to_string()),
        "at": row.at,
    })
    .to_string()
    .into()
}

pub struct Subscription {
    hub: Arc<OpsHub>,
    id: u64,
    rx: mpsc::Receiver<Line>,
    lagged: Arc<AtomicBool>,
    first: VecDeque<Line>,
}

impl Subscription {
    /// The next line, or `None` when the stream cannot go on and the client should reconnect.
    pub async fn next(&mut self) -> Option<Line> {
        if let Some(line) = self.first.pop_front() {
            return Some(line);
        }
        let line = self.rx.recv().await?;
        if !self.lagged.load(Ordering::Acquire) {
            return Some(line);
        }
        self.fresh_snapshot().await
    }

    async fn fresh_snapshot(&mut self) -> Option<Line> {
        let heavy = self.hub.heavy_status().await;
        let _gate = self.hub.gate.lock().await;
        while self.rx.try_recv().is_ok() {}
        self.lagged.store(false, Ordering::Release);
        match self.hub.snapshot_line(heavy.as_ref()).await {
            Ok((line, seq)) => {
                let mut state = self.hub.state();
                if let Some(client) = state.clients.iter_mut().find(|c| c.id == self.id) {
                    client.after = seq;
                }
                Some(line)
            }
            Err(error) => {
                tracing::warn!(%error, "ops hub: could not resnapshot a lagged client");
                None
            }
        }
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

    async fn record(pool: &SqlitePool, id: i64) -> i64 {
        transition::record(pool, "run", id, None, "running", "start", Some(id))
            .await
            .unwrap()
    }

    async fn next(subscription: &mut Subscription) -> serde_json::Value {
        let line = tokio::time::timeout(Duration::from_secs(20), subscription.next())
            .await
            .expect("a line in time")
            .expect("an open stream");
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn since_replays_the_missed_rows_then_follows_live() {
        let pool = crate::testdb::fresh_pool().await;
        let first = record(&pool, 1).await;
        let second = record(&pool, 2).await;
        let third = record(&pool, 3).await;
        let hub = OpsHub::new(pool.clone());

        let mut subscription = hub.subscribe(Some(first)).await.unwrap();

        for seq in [second, third] {
            let line = next(&mut subscription).await;
            assert_eq!(line["t"], "transition");
            assert_eq!(line["seq"], seq);
        }
        let fourth = record(&pool, 4).await;
        let line = next(&mut subscription).await;
        assert_eq!(line["seq"], fourth);
        assert_eq!(line["id"], "4");
        assert_eq!(line["run_id"], "4");
        assert!(line["from"].is_null());
    }

    #[tokio::test]
    async fn no_since_or_an_unknown_one_starts_with_a_snapshot() {
        let pool = crate::testdb::fresh_pool().await;
        let seq = record(&pool, 1).await;
        let hub = OpsHub::new(pool.clone());

        for since in [None, Some(seq + 50), Some(-1)] {
            let mut subscription = hub.subscribe(since).await.unwrap();
            let line = next(&mut subscription).await;
            assert_eq!(line["t"], "snapshot", "since {since:?}");
            assert_eq!(line["seq"], seq);
            assert!(line["stages"].is_array());
        }
    }

    #[tokio::test]
    async fn the_task_lives_from_the_first_subscriber_to_the_last() {
        let hub = OpsHub::new(crate::testdb::fresh_pool().await);
        assert!(!hub.is_running());

        let one = hub.subscribe(None).await.unwrap();
        let two = hub.subscribe(None).await.unwrap();
        assert!(hub.is_running());
        drop(one);
        assert!(hub.is_running());
        drop(two);
        assert!(!hub.is_running());
    }

    #[tokio::test]
    async fn chat_ask_and_postgate_changes_arrive_as_deltas() {
        let pool = crate::testdb::fresh_pool().await;
        let hub = OpsHub::new(pool.clone());
        let mut subscription = hub.subscribe(None).await.unwrap();
        assert_eq!(next(&mut subscription).await["t"], "snapshot");

        let ask = crate::hooks::Ask {
            id: "a1".to_owned(),
            chat_id: "c1".to_owned(),
            run_id: 1,
            tool: "Bash".to_owned(),
            detail: None,
        };
        crate::hooks::persist_ask(&pool, &ask).await.unwrap();
        let line = next(&mut subscription).await;
        assert_eq!(line["t"], "transition");
        assert_eq!(line["entity_kind"], "chat_ask");
        assert_eq!(line["id"], "a1");

        transition::record(&pool, "postgate", "p", Some("green"), "red", "test", None)
            .await
            .unwrap();
        let line = next(&mut subscription).await;
        assert_eq!(line["entity_kind"], "postgate");
        assert_eq!(line["to"], "red");
    }

    #[tokio::test]
    async fn a_snapshot_line_carries_the_cached_heavy_slots() {
        let cache = Arc::new(HeavyCache::default());
        let status = json!({"locks": [{"hash": "h1", "worktree": "w1", "alive": true}]});
        cache.get(|| std::future::ready(Ok(status))).await.unwrap();
        let hub = OpsHub::with_heavy(crate::testdb::fresh_pool().await, cache);

        let line = next(&mut hub.subscribe(None).await.unwrap()).await;

        let stages = line["stages"].as_array().unwrap();
        let machine = stages.iter().find(|s| s["stage"] == "machine").unwrap();
        assert_eq!(machine["items"][0]["id"], "h1");
    }

    #[tokio::test]
    async fn a_lagged_client_gets_a_fresh_snapshot() {
        let pool = crate::testdb::fresh_pool().await;
        let hub = OpsHub::new(pool.clone());
        let mut subscription = hub.subscribe(None).await.unwrap();
        assert_eq!(next(&mut subscription).await["t"], "snapshot");
        let mut last = 0;
        for id in 0..(CLIENT_CAPACITY as i64 + 2) {
            last = record(&pool, id).await;
        }
        hub.drain().await;

        let line = next(&mut subscription).await;

        assert_eq!(line["t"], "snapshot");
        assert_eq!(line["seq"], last);
    }
}
