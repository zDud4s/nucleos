//! Feed announcements to the primary channel. A port of the feed half of
//! `sidecars/telegram/pipe` (`feedDestination`, `formatFeed`), moved into the daemon: the cursor
//! is a column, the policy is the channel's own, and the send is an outbox row.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use nucleos_base::notify_policy::Policy;
use sqlx::SqlitePool;

use super::category::{category_of, is_feed_only};
use super::policy::{passes, resolved_policy};
use super::{dedup, digest, render};
use crate::channels::outbox::{self, Class, NewAction, Subject};
use crate::channels::strings::{self, Text};
use crate::channels::topics::TopicMap;
use crate::channels::{access, contract, registry, tokens};
use crate::state::AppState;

/// Rows read per query; a longer backlog is walked in further batches of the same pass.
const BATCH: i64 = 200;

type FeedRow = (i64, Option<String>, String, String, Option<String>);

/// The text of a feed line, after the project prefix. A capture request is a question the owner
/// answers, so it goes out as its summary alone; every other kind is rendered (see [`render`]).
fn feed_text(kind: &str, summary: &str, node: Option<&str>, prefix: &str) -> String {
    if kind == crate::capture::FEED_KIND || kind == crate::capture::digest::FEED_KIND {
        format!("{prefix}{summary}")
    } else {
        render::line(kind, summary, node, prefix)
    }
}

/// The title of the node a `node_*` line is about, read in place of the line's generic summary.
/// A failed read leaves the node unnamed rather than holding the line back.
async fn node_title(conn: &mut sqlx::SqliteConnection, row: &FeedRow) -> Option<String> {
    if !row.2.starts_with("node_") {
        return None;
    }
    let id = row.4.as_deref()?.strip_prefix("node:")?;
    sqlx::query_scalar("SELECT title FROM work_nodes WHERE id = ?")
        .bind(id)
        .fetch_optional(conn)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, node = id, "node title unreadable");
            None
        })
}

/// `job:7` on a capture request names the job whose answer the owner is being asked for.
fn capture_subject(kind: &str, subject: Option<&str>) -> Option<Subject> {
    if kind == crate::capture::digest::FEED_KIND {
        return Some(Subject::CaptureDigest(
            subject?.strip_prefix("capture_digest:")?.parse().ok()?,
        ));
    }
    if kind != crate::capture::FEED_KIND {
        return None;
    }
    let id = subject?.strip_prefix("job:")?.parse().ok()?;
    Some(Subject::Capture(id))
}

/// Where one feed line goes: the topic of its category (see [`TopicMap::destination`]), the home
/// conversation for Geral or with no topic. The project is named in front wherever it lands.
/// Returns the conversation and the text.
fn destination(
    row: &FeedRow,
    node: Option<&str>,
    home: &str,
    topics: &TopicMap,
) -> (String, String) {
    let conversation = topics.destination(category_of(&row.2), home).to_owned();
    let prefix = row
        .1
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|project| {
            strings::render(&Text::ProjectPrefix {
                project: project.to_owned(),
            })
        })
        .unwrap_or_default();
    (conversation, feed_text(&row.2, &row.3, node, &prefix))
}

/// Advances the feed cursor of `channel` to at least `to`.
async fn advance_feed_cursor(
    conn: &mut sqlx::SqliteConnection,
    channel: &str,
    to: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE channel_routing_state SET feed_cursor = MAX(feed_cursor, ?) WHERE channel = ?",
    )
    .bind(to)
    .bind(channel)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// With no destination the cursor still moves to the newest line, so nothing bursts out once the
/// destination resolves.
async fn skip_feed(pool: &SqlitePool, channel: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE channel_routing_state \
         SET feed_cursor = MAX(feed_cursor, (SELECT COALESCE(MAX(id), 0) FROM feed)) \
         WHERE channel = ?",
    )
    .bind(channel)
    .execute(pool)
    .await?;
    Ok(())
}

/// Announces the feed lines past the primary's cursor and moves the cursor, in one transaction per
/// batch. Returns how many lines were enqueued (a line the policy mutes still moves the cursor).
pub(super) async fn announce_feed(
    state: &AppState,
    now: DateTime<Utc>,
    primary: &'static str,
    destination_ok: bool,
) -> sqlx::Result<u32> {
    let pool = &state.pool;
    if !destination_ok {
        skip_feed(pool, primary).await?;
        return Ok(0);
    }
    // The state was `Ok` a moment ago; a home removed since then reads as no destination.
    let Some(home) = access::home_conversation(pool, primary).await? else {
        skip_feed(pool, primary).await?;
        return Ok(0);
    };
    let threads = registry::capabilities(state, primary).await.threads;

    let mut policy: Option<Policy> = None;
    let mut topics: Option<TopicMap> = None;
    let mut announced = 0u32;
    loop {
        let cursor: i64 =
            sqlx::query_scalar("SELECT feed_cursor FROM channel_routing_state WHERE channel = ?")
                .bind(primary)
                .fetch_one(pool)
                .await?;
        let rows: Vec<FeedRow> = sqlx::query_as(
            "SELECT id, project_id, kind, summary, subject FROM feed \
             WHERE id > ? ORDER BY id LIMIT ?",
        )
        .bind(cursor)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last().map(|row| row.0) else {
            break;
        };
        // Read only when there are new lines, once per pass.
        if policy.is_none() {
            // Fail open: a policy that cannot be read must not swallow a notification, so the
            // empty policy (everything passes) stands in and the failure is logged.
            policy = Some(
                resolved_policy(pool, Some(primary))
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, primary, "policy unreadable, notifying");
                        Policy {
                            families: Vec::new(),
                            kinds: Vec::new(),
                        }
                    }),
            );
        }
        let policy = policy.as_ref().expect("policy was just loaded");
        // Topics need a channel with threads; the map is loaded once per pass, like the policy.
        if topics.is_none() {
            let loaded = if threads {
                let configured = state
                    .channels
                    .config(primary)
                    .map(|config| config.topics)
                    .unwrap_or_default();
                // Fail open, as the policy does: without topics every line still reaches home.
                TopicMap::load(pool, primary, &configured)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, primary, "topics unreadable, using home");
                        TopicMap::default()
                    })
            } else {
                TopicMap::default()
            };
            topics = Some(loaded);
        }
        let topics = topics.as_ref().expect("topics were just loaded");

        let mut tx = pool.begin().await?;
        let mut batch = HashSet::new();
        for row in rows
            .iter()
            .filter(|row| passes(policy, &row.2) && !is_feed_only(&row.2))
        {
            let node = node_title(&mut tx, row).await;
            let (conversation, text) = destination(row, node.as_deref(), &home, topics);
            // A repeat is consumed unsent: the cursor passes it with the rest of the batch.
            let key = dedup::key(&row.2, row.4.as_deref(), &text);
            if state.channels.recent.contains(primary, &key, now) || !batch.insert(key) {
                continue;
            }
            outbox::enqueue(
                &mut tx,
                &contract::ConversationKey::new(primary, conversation),
                NewAction::Send {
                    reply_to: None,
                    parts: vec![contract::OutPart::Text { text }],
                    buttons: None,
                    silent: false,
                },
                Class::Notification,
                capture_subject(&row.2, row.4.as_deref()),
                now,
            )
            .await?;
        }
        advance_feed_cursor(&mut tx, primary, last).await?;
        tx.commit().await?;
        if !batch.is_empty() {
            outbox::wake(state, primary);
        }
        announced += batch.len() as u32;
        state.channels.recent.record(primary, batch, now);
        if (rows.len() as i64) < BATCH {
            break;
        }
    }
    Ok(announced)
}

const APPROVE_LABEL: &str = "\u{2705} Approve";
const REJECT_LABEL: &str = "\u{274C} Reject";

/// Pending approvals past `proposal_cursor`, oldest first. `hi` bounds the read so the cursor can
/// move to it without skipping a row that landed after the list was read.
async fn new_proposals(
    pool: &SqlitePool,
    cursor: i64,
    hi: i64,
) -> sqlx::Result<Vec<crate::proposals::Proposal>> {
    let mut rows = crate::proposals::list_pending(pool).await?;
    rows.retain(|p| p.id > cursor && p.id <= hi);
    rows.sort_by_key(|p| p.id);
    Ok(rows)
}

/// Announces pending approvals past the primary's cursor, each with its buttons, and the barrier
/// refusals as an hourly digest (see [`digest`]), moving the cursors in one transaction: the tokens
/// of the buttons are issued beside the `enqueue` that shows them. Without a destination the
/// cursors still move, so nothing bursts out once one resolves.
pub(super) async fn announce_proposals(
    state: &AppState,
    now: DateTime<Utc>,
    primary: &'static str,
    destination_ok: bool,
) -> sqlx::Result<u32> {
    let pool = &state.pool;
    let hi: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM proposals")
        .fetch_one(pool)
        .await?;
    let cursor: i64 =
        sqlx::query_scalar("SELECT proposal_cursor FROM channel_routing_state WHERE channel = ?")
            .bind(primary)
            .fetch_one(pool)
            .await?;
    // No early return with nothing past the cursor: a held digest can come due on any pass.
    let home = if destination_ok {
        access::home_conversation(pool, primary).await?
    } else {
        None
    };
    let (rows, refused) = match home {
        Some(_) => (
            new_proposals(pool, cursor, hi).await?,
            crate::proposals::list_refused_actions(pool).await?,
        ),
        None => (Vec::new(), Vec::new()),
    };

    let mut tx = crate::storage::begin_write(pool).await?;
    let mut announced = 0u32;
    if let Some(home) = &home {
        let key = contract::ConversationKey::new(primary, home.clone());
        for proposal in &rows {
            let text = strings::render_proposals(std::slice::from_ref(proposal));
            let approve = tokens::issue(
                &mut tx,
                &key,
                tokens::TokenAction::Approve,
                proposal.id,
                now,
            )
            .await?;
            let reject =
                tokens::issue(&mut tx, &key, tokens::TokenAction::Reject, proposal.id, now).await?;
            let row = vec![
                contract::Button {
                    label: APPROVE_LABEL.to_owned(),
                    token: approve,
                },
                contract::Button {
                    label: REJECT_LABEL.to_owned(),
                    token: reject,
                },
            ];
            outbox::enqueue(
                &mut tx,
                &key,
                NewAction::Send {
                    reply_to: None,
                    parts: vec![contract::OutPart::Text { text }],
                    buttons: Some(vec![row]),
                    silent: false,
                },
                Class::Approval,
                Some(Subject::Proposal(proposal.id)),
                now,
            )
            .await?;
            announced += 1;
        }
    }
    announced +=
        digest::enqueue_digest(&mut tx, primary, home.as_deref(), &refused, cursor, hi, now)
            .await?;
    sqlx::query(
        "UPDATE channel_routing_state SET proposal_cursor = MAX(proposal_cursor, ?) \
         WHERE channel = ?",
    )
    .bind(hi)
    .bind(primary)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if announced > 0 {
        outbox::wake(state, primary);
    }
    Ok(announced)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use chrono::{SecondsFormat, TimeZone};
    use nucleos_base::notify_policy::Rule;

    use super::*;
    use crate::channels::registry::ChannelConfig;
    use crate::channels::routing::{self, Wanted};
    use crate::channels::{ChannelsRuntime, testkit};

    const HOME: &str = "-100";

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap()
    }

    /// A state whose primary is `telegram`, configured, with a home and a seeded routing row.
    /// `projects` is the channel's project map; `threads` the capability its hello declared.
    async fn ready(threads: bool, projects: &[(&str, &str)], with_home: bool) -> AppState {
        let mut state = testkit::state().await;
        let map: BTreeMap<String, String> = projects
            .iter()
            .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
            .collect();
        let mut configs = HashMap::new();
        configs.insert(
            "telegram",
            ChannelConfig {
                doctrine: None,
                projects: map,
                stream_edits: None,
                ..Default::default()
            },
        );
        state.channels = Arc::new(ChannelsRuntime::with_configs(configs));
        state
            .channels
            .presence
            .set_secrets_present("telegram", Vec::new());
        if threads {
            let capabilities = contract::Capabilities {
                threads: true,
                ..Default::default()
            };
            registry::record_hello(
                &state,
                "telegram",
                &contract::Hello {
                    kind: "telegram".into(),
                    version: contract::CONTRACT_VERSION.into(),
                    capabilities,
                },
                now(),
            )
            .await
            .unwrap();
        }
        sqlx::query("UPDATE channels_global SET primary_channel = 'telegram'")
            .execute(&state.pool)
            .await
            .unwrap();
        if with_home {
            sqlx::query(
                "INSERT INTO channel_identities (channel, sender_ref, conversation_ref, \
                 conversation_kind, home, created_at) VALUES ('telegram', '42', ?, 'group', 1, 't')",
            )
            .bind(HOME)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        let mut conn = state.pool.acquire().await.unwrap();
        routing::seed(&mut conn, "telegram").await.unwrap();
        drop(conn);
        state
    }

    async fn line(
        state: &AppState,
        project: Option<&str>,
        kind: &str,
        summary: &str,
        subject: Option<&nucleos_base::feed::Subject>,
    ) -> i64 {
        nucleos_base::feed::append(&state.pool, project, kind, summary, None, subject)
            .await
            .unwrap()
    }

    fn feed_only() -> Wanted {
        Wanted {
            feed: true,
            ..Wanted::default()
        }
    }

    type SentRow = (String, String, String, Option<String>, Option<String>);

    /// `(conversation, text, class, subject, expires_at)` of every outbox row, oldest first.
    async fn sent(state: &AppState) -> Vec<SentRow> {
        let rows: Vec<SentRow> = sqlx::query_as(
            "SELECT conversation, payload, class, subject, expires_at \
             FROM channel_outbox ORDER BY id",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(conversation, payload, class, subject, expires)| {
                let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
                let text = payload["parts"][0]["text"].as_str().unwrap().to_owned();
                (conversation, text, class, subject, expires)
            })
            .collect()
    }

    async fn feed_cursor(state: &AppState) -> i64 {
        sqlx::query_scalar(
            "SELECT feed_cursor FROM channel_routing_state WHERE channel = 'telegram'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    fn proposals_only() -> Wanted {
        Wanted {
            proposals: true,
            ..Wanted::default()
        }
    }

    async fn proposal_cursor(state: &AppState) -> i64 {
        sqlx::query_scalar(
            "SELECT proposal_cursor FROM channel_routing_state WHERE channel = 'telegram'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn route_proposal_enqueues_buttons_with_tokens_in_one_tx() {
        let state = ready(false, &[], true).await;
        let id = crate::proposals::create_action_approval(
            &state.pool,
            1,
            None,
            None,
            "Bash",
            "needs a shell",
            None,
        )
        .await
        .unwrap();
        let report = routing::route_once(&state, now(), proposals_only())
            .await
            .unwrap();
        assert_eq!(report.proposals, 1);
        assert_eq!(proposal_cursor(&state).await, id);

        let (conversation, payload, class, subject): (String, String, String, Option<String>) =
            sqlx::query_as("SELECT conversation, payload, class, subject FROM channel_outbox")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(conversation, HOME);
        assert_eq!(class, "approval");
        assert_eq!(subject, Some(format!("proposal:{id}")));
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert!(
            payload["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Bash")
        );
        let row = payload["buttons"][0].as_array().unwrap();
        assert_eq!(row.len(), 2);
        let approve = row[0]["token"].as_str().unwrap();
        let reject = row[1]["token"].as_str().unwrap();

        let tokens: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT token, action, conversation, proposal_id FROM channel_action_tokens \
             ORDER BY action",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert_eq!(tokens.len(), 2);
        assert_eq!(
            tokens[0],
            (approve.to_owned(), "approve".into(), HOME.into(), id)
        );
        assert_eq!(
            tokens[1],
            (reject.to_owned(), "reject".into(), HOME.into(), id)
        );

        // Nothing new: no second announcement.
        let again = routing::route_once(&state, now(), proposals_only())
            .await
            .unwrap();
        assert_eq!(again.proposals, 0);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_outbox")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn route_refused_action_has_no_buttons() {
        let state = ready(false, &[], true).await;
        let id = crate::proposals::create_refused_action(
            &state.pool,
            1,
            None,
            "Bash",
            "barrier said no",
            None,
            None,
        )
        .await
        .unwrap();
        let report = routing::route_once(&state, now(), proposals_only())
            .await
            .unwrap();
        assert_eq!(report.proposals, 1);
        assert_eq!(proposal_cursor(&state).await, id);
        let (payload, class): (String, String) =
            sqlx::query_as("SELECT payload, class FROM channel_outbox")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert!(payload["buttons"].is_null());
        assert_eq!(class, "notification");
        let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_action_tokens")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(tokens, 0);
    }

    #[tokio::test]
    async fn route_proposal_without_destination_advances_the_cursor_and_sends_nothing() {
        let state = ready(false, &[], false).await;
        let id = crate::proposals::create_action_approval(
            &state.pool,
            1,
            None,
            None,
            "Bash",
            "why",
            None,
        )
        .await
        .unwrap();
        let report = routing::route_once(&state, now(), proposals_only())
            .await
            .unwrap();
        assert_eq!(report.proposals, 0);
        assert!(sent(&state).await.is_empty());
        assert_eq!(proposal_cursor(&state).await, id);
    }

    #[tokio::test]
    async fn route_feed_announces_summary_kind_to_primary_home() {
        let state = ready(false, &[], true).await;
        let id = line(&state, None, "job_done", "built", None).await;
        let report = routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        assert_eq!(report.feed, 1);
        let rows = sent(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, HOME);
        assert_eq!(rows[0].1, "\u{2705} Job done: built");
        assert_eq!(rows[0].2, "notification");
        assert_eq!(feed_cursor(&state).await, id);

        // Nothing new: nothing more is sent.
        let again = routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        assert_eq!(again.feed, 0);
        assert_eq!(sent(&state).await.len(), 1);
    }

    const ALL_TOPICS: [(&str, &str); 5] = [
        ("trabalho", "-100:1"),
        ("verificacao", "-100:2"),
        ("limpeza", "-100:3"),
        ("falhas", "-100:4"),
        ("outros", "-100:5"),
    ];

    /// Replaces the channel's configured topics, keeping the rest of its document.
    fn set_topics(state: &AppState, topics: &[(&str, &str)]) {
        let mut configs = state.channels.configs.write().unwrap();
        configs.get_mut("telegram").unwrap().topics = topics
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
    }

    /// Routes the feed once and returns `(conversation, text)` of every outbox row.
    async fn routed(state: &AppState) -> Vec<(String, String)> {
        routing::route_once(state, now(), feed_only())
            .await
            .unwrap();
        sent(state)
            .await
            .into_iter()
            .map(|row| (row.0, row.1))
            .collect()
    }

    fn pair(conversation: &str, text: &str) -> (String, String) {
        (conversation.to_owned(), text.to_owned())
    }

    #[tokio::test]
    async fn route_feed_geral_kinds_stay_home_with_every_topic_configured() {
        let state = ready(true, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        for kind in [
            "tree_needs_owner",
            "account_needs_login",
            "account_pinned_blocked",
            "decision_triage_item",
        ] {
            line(&state, None, kind, "x", None).await;
        }
        let rows = routed(&state).await;
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|row| row.0 == HOME), "{rows:?}");
    }

    #[tokio::test]
    async fn route_feed_goes_to_the_category_topic_with_the_project_prefix() {
        let state = ready(true, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        line(&state, None, "worktree_gate_held", "a", None).await;
        line(&state, None, "session_wake_failed", "b", None).await;
        line(&state, None, "verify_wake_refused", "c", None).await;
        line(&state, Some("alpha"), "node_done", "d", None).await;
        line(&state, None, "never_heard_of_it", "e", None).await;
        line(&state, None, crate::capture::digest::FEED_KIND, "f", None).await;
        line(&state, Some("alpha"), "tree_needs_owner", "g", None).await;
        let rows = routed(&state).await;
        assert_eq!(
            rows,
            vec![
                pair("-100:3", "\u{1F9F9} Worktree gate held: a"),
                pair(
                    "-100:4",
                    "\u{26A0}\u{FE0F} Could not wake the session that launched a tree"
                ),
                pair("-100:2", "\u{1F50E} Verify wake refused: c"),
                pair("-100:1", "\u{2705} [alpha] Node done"),
                pair("-100:5", "\u{2139}\u{FE0F} Never heard of it: e"),
                pair("-100:5", "f"),
                pair(HOME, "\u{2753} [alpha] G"),
            ]
        );
    }

    #[tokio::test]
    async fn route_feed_without_a_category_topic_falls_back_to_outros_then_home() {
        let state = ready(true, &[], true).await;
        set_topics(&state, &[("outros", "-100:5")]);
        line(&state, Some("alpha"), "node_done", "a", None).await;
        assert_eq!(
            routed(&state).await,
            vec![pair("-100:5", "\u{2705} [alpha] Node done")]
        );

        let state = ready(true, &[], true).await;
        line(&state, Some("alpha"), "node_done", "a", None).await;
        assert_eq!(
            routed(&state).await,
            vec![pair(HOME, "\u{2705} [alpha] Node done")]
        );
    }

    #[tokio::test]
    async fn route_feed_ignores_topics_on_a_channel_without_threads() {
        let state = ready(false, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        line(&state, Some("alpha"), "node_done", "a", None).await;
        assert_eq!(
            routed(&state).await,
            vec![pair(HOME, "\u{2705} [alpha] Node done")]
        );
    }

    #[tokio::test]
    async fn route_feed_projects_map_no_longer_decides_the_destination() {
        let state = ready(true, &[("alpha", "-100:9")], true).await;
        line(&state, Some("alpha"), "job_done", "a", None).await;
        assert_eq!(
            routed(&state).await,
            vec![pair(HOME, "\u{2705} [alpha] Job done: a")]
        );
    }

    #[tokio::test]
    async fn route_feed_muted_kind_reaches_no_topic_and_the_cursor_advances() {
        let state = ready(true, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        let muted = Policy {
            families: Vec::new(),
            kinds: vec![Rule {
                selector: "node_done".into(),
                enabled: false,
            }],
        };
        routing::put_channel_policy(&state.pool, "telegram", &muted, now())
            .await
            .unwrap();
        let last = line(&state, Some("alpha"), "node_done", "quiet", None).await;
        assert!(routed(&state).await.is_empty());
        assert_eq!(feed_cursor(&state).await, last);
    }

    #[tokio::test]
    async fn route_feed_cleanup_noise_is_never_sent_but_the_cursor_advances() {
        let state = ready(true, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        line(&state, None, "worktree_removed", "a", None).await;
        line(&state, None, "branch_gc", "removed 1 branch: x", None).await;
        line(&state, None, "worktree_branch_kept", "kept b", None).await;
        let last = line(&state, Some("alpha"), "node_done", "d", None).await;
        assert_eq!(routed(&state).await.len(), 1);
        assert_eq!(feed_cursor(&state).await, last);

        let state = ready(true, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        line(&state, None, "worktree_removed", "a", None).await;
        let last = line(&state, None, "branch_gc", "removed 1 branch: x", None).await;
        assert!(routed(&state).await.is_empty());
        assert_eq!(feed_cursor(&state).await, last);
    }

    #[tokio::test]
    async fn route_proposals_go_home_even_with_topics_configured() {
        let state = ready(true, &[], true).await;
        set_topics(&state, &ALL_TOPICS);
        crate::proposals::create_action_approval(&state.pool, 1, None, None, "Bash", "why", None)
            .await
            .unwrap();
        crate::proposals::create_refused_action(&state.pool, 1, None, "Bash", "no", None, None)
            .await
            .unwrap();
        let report = routing::route_once(&state, now(), proposals_only())
            .await
            .unwrap();
        assert_eq!(report.proposals, 2);
        let rows = sent(&state).await;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.0 == HOME), "{rows:?}");
    }

    #[tokio::test]
    async fn route_capture_requested_has_capture_subject() {
        let state = ready(false, &[], true).await;
        line(
            &state,
            None,
            crate::capture::FEED_KIND,
            "Job 7 failed. What now?",
            Some(&nucleos_base::feed::Subject::Job(7)),
        )
        .await;
        routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        let rows = sent(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "Job 7 failed. What now?");
        assert_eq!(rows[0].3.as_deref(), Some("capture:7"));
    }

    #[tokio::test]
    async fn route_capture_digest_has_digest_subject_and_no_type_prefix() {
        let state = ready(false, &[], true).await;
        line(
            &state,
            None,
            crate::capture::digest::FEED_KIND,
            "2 questions today.",
            Some(&nucleos_base::feed::Subject::CaptureDigest(3)),
        )
        .await;
        routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        let rows = sent(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "2 questions today.");
        assert_eq!(rows[0].3.as_deref(), Some("capture_digest:3"));
    }

    #[tokio::test]
    async fn route_respects_the_channel_policy() {
        let state = ready(false, &[], true).await;
        let muted = Policy {
            families: Vec::new(),
            kinds: vec![Rule {
                selector: "job_done".into(),
                enabled: false,
            }],
        };
        routing::put_channel_policy(&state.pool, "telegram", &muted, now())
            .await
            .unwrap();
        line(&state, None, "job_done", "quiet", None).await;
        let last = line(&state, None, "job_failed", "loud", None).await;
        let report = routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        assert_eq!(report.feed, 1);
        let rows = sent(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "\u{26A0}\u{FE0F} Job failed: loud");
        // The muted line still moved the cursor.
        assert_eq!(feed_cursor(&state).await, last);
    }

    #[tokio::test]
    async fn an_unreadable_policy_fails_open_and_still_notifies() {
        let state = ready(false, &[], true).await;
        sqlx::query("DROP TABLE channel_notify_policy")
            .execute(&state.pool)
            .await
            .unwrap();
        line(&state, None, "job_done", "still sent", None).await;
        let report = routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        assert_eq!(report.feed, 1);
        let rows = sent(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "\u{2705} Job done: still sent");
    }

    #[tokio::test]
    async fn route_without_destination_advances_cursors_and_enqueues_nothing() {
        let state = ready(false, &[], false).await;
        let last = line(&state, None, "job_done", "x", None).await;
        let report = routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        assert_eq!(report, routing::RouteReport::default());
        assert!(sent(&state).await.is_empty());
        assert_eq!(feed_cursor(&state).await, last);

        // With no primary at all nothing is enqueued either.
        sqlx::query("UPDATE channels_global SET primary_channel = NULL")
            .execute(&state.pool)
            .await
            .unwrap();
        line(&state, None, "job_done", "y", None).await;
        routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        assert!(sent(&state).await.is_empty());
    }

    /// One feed pass `minutes` after [`now`]; returns how many lines it enqueued.
    async fn pass(state: &AppState, minutes: i64) -> u32 {
        let at = now() + chrono::TimeDelta::minutes(minutes);
        routing::route_once(state, at, feed_only())
            .await
            .unwrap()
            .feed
    }

    #[tokio::test]
    async fn a_repeat_within_ten_minutes_is_consumed_unsent() {
        let state = ready(false, &[], true).await;
        let job = nucleos_base::feed::Subject::Job(7);
        line(&state, None, "job_done", "built", Some(&job)).await;
        // The same kind and subject in the same batch, in other words.
        line(&state, None, "job_done", "built again", Some(&job)).await;
        assert_eq!(pass(&state, 0).await, 1);

        let last = line(&state, None, "job_done", "built", Some(&job)).await;
        assert_eq!(pass(&state, 9).await, 0);
        assert_eq!(feed_cursor(&state).await, last);
        assert_eq!(sent(&state).await.len(), 1);

        // Past the window of the one that was sent.
        line(&state, None, "job_done", "built", Some(&job)).await;
        assert_eq!(pass(&state, 10).await, 1);
        assert_eq!(sent(&state).await.len(), 2);
    }

    #[tokio::test]
    async fn another_subject_or_another_text_is_not_a_repeat() {
        let state = ready(false, &[], true).await;
        for job in [7, 8] {
            let job = nucleos_base::feed::Subject::Job(job);
            line(&state, None, "job_done", "built", Some(&job)).await;
        }
        assert_eq!(pass(&state, 0).await, 2);

        // With no subject the rendered text decides, project included.
        line(&state, None, "job_done", "built", None).await;
        line(&state, None, "job_done", "shipped", None).await;
        line(&state, Some("alpha"), "job_done", "built", None).await;
        line(&state, None, "job_done", "built", None).await;
        assert_eq!(pass(&state, 1).await, 3);
    }

    #[tokio::test]
    async fn a_node_line_is_named_from_its_node() {
        let state = ready(false, &[], true).await;
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, created_at, \
             updated_at) VALUES ('n1', 'n1', 0, 'root', 'fix-test-map', 'g', 'done', 't', 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO feed (project_id, kind, summary, subject, created_at) \
             VALUES ('nucleos', 'node_done', 'Node done.', 'node:n1', 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        assert_eq!(pass(&state, 0).await, 1);
        assert_eq!(
            sent(&state).await[0].1,
            "\u{2705} [nucleos] Node \u{ab}fix-test-map\u{bb} done"
        );
    }

    #[tokio::test]
    async fn route_notification_ttl_is_24h_and_approvals_have_none() {
        let state = ready(false, &[], true).await;
        line(&state, None, "job_done", "x", None).await;
        routing::route_once(&state, now(), feed_only())
            .await
            .unwrap();
        let rows = sent(&state).await;
        let expected =
            (now() + routing::NOTIFICATION_TTL).to_rfc3339_opts(SecondsFormat::Secs, true);
        assert_eq!(rows[0].4.as_deref(), Some(expected.as_str()));

        // An approval request is enqueued with the same call and never expires by TTL.
        let mut conn = state.pool.acquire().await.unwrap();
        outbox::enqueue(
            &mut conn,
            &contract::ConversationKey::new("telegram", HOME),
            NewAction::Send {
                reply_to: None,
                parts: vec![contract::OutPart::Text {
                    text: "approve?".into(),
                }],
                buttons: None,
                silent: false,
            },
            Class::Approval,
            Some(Subject::Proposal(1)),
            now(),
        )
        .await
        .unwrap();
        drop(conn);
        let rows = sent(&state).await;
        assert_eq!(rows[1].2, "approval");
        assert_eq!(rows[1].4, None);
    }
}
