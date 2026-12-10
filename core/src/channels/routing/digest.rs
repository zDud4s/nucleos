//! Barrier refusals reach the home conversation as one digest, at most once an hour, instead of one
//! message each. The marker (instant and last covered id) sits beside the announce cursors.

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};

use crate::channels::contract;
use crate::channels::outbox::{self, Class, NewAction};
use crate::proposals::Proposal;

/// `5 blocked actions in the last hour (Bash ×4, Edit ×1) — see the app`, the tools by count
/// descending and then by name.
fn digest_text(rows: &[&Proposal]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        *counts
            .entry(row.tool_name.as_deref().unwrap_or("?"))
            .or_default() += 1;
    }
    let mut tools: Vec<(&str, usize)> = counts.into_iter().collect();
    // Stable, so equal counts keep the map's name order.
    tools.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    let tools: Vec<String> = tools
        .iter()
        .map(|(tool, count)| format!("{tool} \u{d7}{count}"))
        .collect();
    let noun = if rows.len() == 1 { "action" } else { "actions" };
    format!(
        "{} blocked {noun} in the last hour ({}) \u{2014} see the app",
        rows.len(),
        tools.join(", ")
    )
}

/// Enqueues the digest of the refusals past the marker when one is due, and moves the marker, in the
/// caller's write transaction: a failed enqueue loses nothing. `cursor` is the proposal cursor from
/// before this pass, which stands in for a marker never set; `hi` is the newest proposal id of the
/// pass. Without a destination the marker moves to `hi`, so nothing bursts out later. Returns how
/// many messages were enqueued.
pub(super) async fn enqueue_digest(
    conn: &mut sqlx::SqliteConnection,
    channel: &'static str,
    home: Option<&str>,
    refused: &[Proposal],
    cursor: i64,
    hi: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<u32> {
    let (sent_at, covered): (Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT refused_digest_at, refused_digest_cursor FROM channel_routing_state \
         WHERE channel = ?",
    )
    .bind(channel)
    .fetch_one(&mut *conn)
    .await?;
    let covered = covered.unwrap_or(cursor);

    let Some(home) = home else {
        sqlx::query("UPDATE channel_routing_state SET refused_digest_cursor = ? WHERE channel = ?")
            .bind(covered.max(hi))
            .bind(channel)
            .execute(&mut *conn)
            .await?;
        return Ok(0);
    };

    let rows: Vec<&Proposal> = refused
        .iter()
        .filter(|p| p.id > covered && p.id <= hi)
        .collect();
    let due = sent_at
        .as_deref()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .is_none_or(|at| now.signed_duration_since(at) >= TimeDelta::hours(1));
    let last = rows.iter().map(|p| p.id).max();
    let Some(last) = last.filter(|_| due) else {
        // Held or nothing new. The fallback is written down before the proposal cursor passes the
        // rows being held.
        sqlx::query("UPDATE channel_routing_state SET refused_digest_cursor = ? WHERE channel = ?")
            .bind(covered)
            .bind(channel)
            .execute(&mut *conn)
            .await?;
        return Ok(0);
    };

    outbox::enqueue(
        &mut *conn,
        &contract::ConversationKey::new(channel, home),
        NewAction::Send {
            reply_to: None,
            parts: vec![contract::OutPart::Text {
                text: digest_text(&rows),
            }],
            buttons: None,
            silent: false,
        },
        Class::Notification,
        None,
        now,
    )
    .await?;
    sqlx::query(
        "UPDATE channel_routing_state SET refused_digest_at = ?, refused_digest_cursor = ? \
         WHERE channel = ?",
    )
    .bind(now.to_rfc3339())
    .bind(last)
    .bind(channel)
    .execute(&mut *conn)
    .await?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use chrono::TimeZone;

    use super::*;
    use crate::channels::registry::ChannelConfig;
    use crate::channels::routing::{self, Wanted};
    use crate::channels::{ChannelsRuntime, testkit};
    use crate::state::AppState;

    const HOME: &str = "-100";

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap() + TimeDelta::minutes(minutes)
    }

    async fn ready() -> AppState {
        let mut state = testkit::state().await;
        let configs = HashMap::from([("telegram", ChannelConfig::default())]);
        state.channels = Arc::new(ChannelsRuntime::with_configs(configs));
        state
            .channels
            .presence
            .set_secrets_present("telegram", Vec::new());
        sqlx::query("UPDATE channels_global SET primary_channel = 'telegram'")
            .execute(&state.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO channel_identities (channel, sender_ref, conversation_ref, \
             conversation_kind, home, created_at) VALUES ('telegram', '42', ?, 'group', 1, 't')",
        )
        .bind(HOME)
        .execute(&state.pool)
        .await
        .unwrap();
        let mut conn = state.pool.acquire().await.unwrap();
        routing::seed(&mut conn, "telegram").await.unwrap();
        drop(conn);
        state
    }

    async fn refuse(state: &AppState, tool: &str) {
        // A run holds at most one pending refusal (migration 0075), so each gets its own.
        let run_id: i64 = sqlx::query_scalar("SELECT COUNT(*) + 1 FROM proposals")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        crate::proposals::create_refused_action(&state.pool, run_id, None, tool, "no", None, None)
            .await
            .unwrap();
    }

    /// One proposals pass at `minutes`; returns how many messages it enqueued.
    async fn pass(state: &AppState, minutes: i64) -> u32 {
        let wanted = Wanted {
            proposals: true,
            ..Wanted::default()
        };
        routing::route_once(state, at(minutes), wanted)
            .await
            .unwrap()
            .proposals
    }

    async fn texts(state: &AppState) -> Vec<String> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT payload FROM channel_outbox ORDER BY id")
                .fetch_all(&state.pool)
                .await
                .unwrap();
        rows.iter()
            .map(|payload| {
                let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
                payload["parts"][0]["text"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn no_new_refusals_send_nothing() {
        let state = ready().await;
        assert_eq!(pass(&state, 0).await, 0);
        assert!(texts(&state).await.is_empty());
        let sent_at: Option<String> =
            sqlx::query_scalar("SELECT refused_digest_at FROM channel_routing_state")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(sent_at, None);
    }

    #[tokio::test]
    async fn one_digest_an_hour_counting_each_tool() {
        let state = ready().await;
        for tool in ["Edit", "Bash", "Bash", "Bash", "Bash"] {
            refuse(&state, tool).await;
        }
        assert_eq!(pass(&state, 0).await, 1);
        let first = "5 blocked actions in the last hour (Bash \u{d7}4, Edit \u{d7}1) \
                     \u{2014} see the app";
        assert_eq!(texts(&state).await, vec![first]);

        // Within the hour new rows are held, not lost.
        refuse(&state, "Write").await;
        assert_eq!(pass(&state, 30).await, 0);
        assert_eq!(texts(&state).await.len(), 1);

        assert_eq!(pass(&state, 60).await, 1);
        assert_eq!(
            texts(&state).await[1],
            "1 blocked action in the last hour (Write \u{d7}1) \u{2014} see the app"
        );

        // After another hour with nothing new, silence.
        assert_eq!(pass(&state, 180).await, 0);
        assert_eq!(texts(&state).await.len(), 2);
    }

    #[tokio::test]
    async fn a_failed_enqueue_keeps_the_rows_for_the_next_pass() {
        let state = ready().await;
        refuse(&state, "Bash").await;
        sqlx::query(
            "CREATE TRIGGER refuse_outbox BEFORE INSERT ON channel_outbox \
             BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let wanted = Wanted {
            proposals: true,
            ..Wanted::default()
        };
        // Whether the loop reports the failure or logs it, nothing may be marked as covered.
        let _ = routing::route_once(&state, at(0), wanted).await;
        sqlx::query("DROP TRIGGER refuse_outbox")
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(pass(&state, 1).await, 1);
    }

    #[tokio::test]
    async fn approvals_are_never_held_by_the_digest() {
        let state = ready().await;
        refuse(&state, "Bash").await;
        assert_eq!(pass(&state, 0).await, 1);
        refuse(&state, "Bash").await;
        crate::proposals::create_action_approval(&state.pool, 1, None, None, "Edit", "why", None)
            .await
            .unwrap();
        assert_eq!(pass(&state, 1).await, 1);
        let (class, payload): (String, String) =
            sqlx::query_as("SELECT class, payload FROM channel_outbox ORDER BY id DESC LIMIT 1")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(class, "approval");
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["buttons"][0].as_array().unwrap().len(), 2);
    }
}
