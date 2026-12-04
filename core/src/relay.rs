//! Whether one conversation may hand a message to another.
//!
//! Given the chain of conversations a message has already travelled through, root first, may it
//! travel one hop further into `to`? `admits` is PURE (like `team_trigger::closes_a_cycle`): no row
//! is read, because the caller already has the chain.
//!
//! `MAX_RELAY_DEPTH` is the sibling of `team_trigger::MAX_TRIGGER_DEPTH`. Departments need a second,
//! dynamic brake because a trigger fires unattended and `closes_a_cycle` cannot see a chain that
//! leaves the graph and comes back; a relay chain is seen whole in `chain`, so one function carries
//! both checks.
//!
//! Refusals rank themselves. `Itself` and `Cycle` are mutually exclusive by construction (one looks
//! only at the last element, the other at everything before it), and either beats `TooDeep`: a chain
//! that looped back on itself is a wrong chain, and saying so is more useful than its length.

/// How many relays a chain may carry before it is refused for length alone.
///
/// Counts relays, not conversations: a chain of `n` conversations already carries `n - 1` relays
/// (the sending conversation is element one, with no relay behind it yet), so the refusal is
/// `chain.len() > MAX_RELAY_DEPTH`, not `chain.len() >= MAX_RELAY_DEPTH` — a chain of exactly four
/// conversations, three relays deep, is still admitted. Three, the same as
/// `team_trigger::MAX_TRIGGER_DEPTH`: three conversations relaying into each other is a workflow; a
/// fourth hop is the shape of a loop nobody drew.
///
/// A linked pair (a browser agent and its mother, `chats::links`) is held by this same ceiling,
/// which is what makes lifting `Cycle` for it safe: the mother's task to the child is
/// `[M, F]`, the child's answer `[M, F]` -> M, a woken mother's follow-up `[M, F, M]` -> F, and the
/// child's second answer `[M, F, M, F]` -> M is `TooDeep`. At most three hops past the typed turn,
/// so at most two turns of the child and one woken turn of the mother per typed message.
pub const MAX_RELAY_DEPTH: usize = 3;

/// What a proposed relay was decided to be, and why, when it is refused.
///
/// Three refusals and not one boolean, because "no" without a reason is a dead end for whoever
/// reads it back. `Cycle` carries `at` so the reader need not search the whole chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The relay may proceed.
    Ok,
    /// `to` is the conversation already sending — the last element of `chain`.
    Itself,
    /// `to` already appears in `chain`, but not as its last element.
    Cycle { at: String },
    /// Refusing on length alone: `chain.len() > MAX_RELAY_DEPTH`, and `to` closes neither a cycle
    /// nor a relay to itself — those are named specifically, above, because they are the more
    /// useful thing to say when true.
    TooDeep,
}

/// Whether the conversation at the end of `chain` may relay a message into `to`.
///
/// `chain` is root first and INCLUDES the sending conversation, so a turn a person wrote — nothing
/// relayed yet — is the one-element chain `&[origin]`. `admits(&[origin], "B")` is therefore the
/// question "may the conversation a person is in hand this message to B", and a chain of length
/// four already reflects three relays that already happened.
///
/// An empty `chain` answers `Ok`. No caller can produce one, so it gets no `Verdict` of its own;
/// zero relays is not a cycle, not a relay to itself, and not too deep.
///
/// `linked` says that the sender and `to` are a linked pair (`chats::links::are_linked`): a child
/// answering its mother, or a mother asking her child again, revisits a conversation already in
/// the chain by design, so for that pair alone `Cycle` is not decided. `Itself` and `TooDeep` are
/// unchanged, and `MAX_RELAY_DEPTH` is what bounds the back-and-forth (see its doc comment).
pub fn admits(chain: &[&str], to: &str, linked: bool) -> Verdict {
    // `Itself` and `Cycle` are decided before length, even when the chain is also past
    // `MAX_RELAY_DEPTH` (see the second pinned test below).
    if let Some(&last) = chain.last() {
        if to == last {
            return Verdict::Itself;
        }
        for &link in &chain[..chain.len() - 1] {
            if !linked && link == to {
                return Verdict::Cycle {
                    at: link.to_string(),
                };
            }
        }
    }
    if chain.len() > MAX_RELAY_DEPTH {
        return Verdict::TooDeep;
    }
    Verdict::Ok
}

/// The chain `admits` judges, reconstructed for the run at `run_id` rather than carried by a
/// caller who already has it in hand.
///
/// Root first, and INCLUDES `run_id`'s own conversation — the same convention `admits` documents
/// for `chain`, so a chain this function returns can be handed to `admits` unmodified. The walk
/// follows `runs.from_relay_id` to `chat_relays.sending_run_id` to that run's own `from_relay_id`,
/// and so on, stopping at a run whose `from_relay_id` is NULL: by construction (0122) that is a
/// turn a person wrote, not one handed on by another conversation, and every real chain bottoms
/// out there. `chat_relays.depth` is deliberately not read — it is convenience for a human reading
/// the table, not the authority the walk answers to; see 0122's header. The chain is DERIVED, never
/// stored, and this walk is what a caller trusts when it and `depth` could ever disagree.
///
/// **Bounded.** `admits` refuses any relay that would carry a chain past `MAX_RELAY_DEPTH`, so a
/// legitimate chain never exceeds `MAX_RELAY_DEPTH + 1` conversations — the walk's ceiling. A walk
/// that has not reached a person's turn within that many hops is a cycle among the rows or a
/// dangling pointer, and returns `Err`, not the chain gathered so far: a truncated chain is a
/// SHORTER chain, which `admits` reads as safe, so truncating would fail OPEN.
///
/// **An unknown `run_id` answers `RowNotFound`, not an empty chain**, so "no such run" is never
/// confused with "relayed from nothing". Every row the walk expects and does not find surfaces the
/// same way, through `fetch_one`'s own `RowNotFound`.
pub async fn chain_of(pool: &sqlx::SqlitePool, run_id: i64) -> sqlx::Result<Vec<String>> {
    Ok(links_of(pool, run_id)
        .await?
        .into_iter()
        .map(|(_, chat_id)| chat_id)
        .collect())
}

/// `chain_of` with each conversation's run beside it, root first — the walk itself. The root's run
/// is the turn a person wrote, which is what a chain's spend is counted from.
async fn links_of(pool: &sqlx::SqlitePool, run_id: i64) -> sqlx::Result<Vec<(i64, String)>> {
    // The honest ceiling, not an arbitrary one: `MAX_RELAY_DEPTH + 1` conversations is the longest
    // chain `admits` could ever have let get written, so needing one more hop than that means the
    // data is wrong, not merely large — see the doc comment above.
    const CEILING: usize = MAX_RELAY_DEPTH + 1;

    let mut chain = Vec::new();
    let mut current_run_id = run_id;

    loop {
        if chain.len() >= CEILING {
            return Err(sqlx::Error::Protocol(format!(
                "chat relay chain for run {run_id} did not reach a person's turn within \
                 {CEILING} conversations — refusing it rather than returning a chain truncated to \
                 look shorter than it is"
            )));
        }

        let (chat_id, from_relay_id): (String, Option<i64>) =
            sqlx::query_as("SELECT chat_id, from_relay_id FROM runs WHERE id = ?")
                .bind(current_run_id)
                .fetch_one(pool)
                .await?;
        chain.push((current_run_id, chat_id));

        let Some(relay_id) = from_relay_id else {
            break;
        };
        current_run_id = sqlx::query_scalar("SELECT sending_run_id FROM chat_relays WHERE id = ?")
            .bind(relay_id)
            .fetch_one(pool)
            .await?;
    }

    chain.reverse();
    Ok(chain)
}

/// Why `admit` refused to write a relay.
///
/// One variant per cause, each carrying whatever it takes to name itself, so a reader need not
/// re-walk the gate to learn which brake caught it.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// `to_chat_id` names no live conversation — never created, or archived. The two are not told
    /// apart on purpose: everything that reads `chats` treats an archived row as gone
    /// (`archived_at IS NULL`).
    NoSuchDestination { to_chat_id: String },
    /// The sending turn's `origin` is remote (`Origin::is_remote`: any channel). Named on its own
    /// so the boundary does not depend on what else happens to be configured.
    RemoteOrigin,
    /// The chain itself refuses the hop. Carried whole: `Verdict` already names the causes, and
    /// repeating them here would be a second definition free to drift from `admits`.
    Chain(Verdict),
    /// The chain this hop would extend has already spent its ceiling
    /// (`autopilot_global.relay_chain_limit_usd`). Both figures are carried so a chain that ran
    /// away can be told from a ceiling set too low.
    ChainOverBudget { spent_usd: f64, limit_usd: f64 },
    /// `attention::owner_is_present` answered false for `now`.
    OwnerAway,
    /// A read or write this gate depends on failed outright — sqlx itself broke, not a verdict
    /// about the relay. `step` names which one without parsing `error`; `error` keeps sqlx's own
    /// message.
    ///
    /// **Not the same fact as `NoSuchDestination`.** That means the lookup SUCCEEDED and found
    /// nothing; this means the lookup failed and the answer is unknown. Collapsing the two would
    /// let an infrastructure failure read as an ordinary refusal (the same distinction
    /// `attention::owner_is_present` draws, failing closed on a broken read).
    ///
    /// **The write reaches this variant for a different reason than the reads.** A failed INSERT
    /// means the gate had ALREADY decided to admit and failed to record it; because
    /// `runs.from_relay_id` goes on to point at that row, an unrecorded relay is a dangling pointer
    /// `chain_of` cannot walk. Refusing is still correct: the caller must never be handed an id that
    /// names no row.
    Unreadable { step: &'static str, error: String },
}

impl Refusal {
    /// The word `http::chat_turns::relay_refusal_response` answers this refusal with, for callers
    /// that record a refusal rather than answer an HTTP request with it (a browser agent's reply
    /// that could not be delivered, `chat_link_deliveries.reason`).
    pub fn slug(&self) -> &'static str {
        match self {
            Refusal::NoSuchDestination { .. } => "no_such_destination",
            Refusal::RemoteOrigin => "remote_origin",
            Refusal::Chain(Verdict::Itself) => "relay_to_self",
            Refusal::Chain(Verdict::Cycle { .. }) => "relay_cycle",
            Refusal::Chain(Verdict::TooDeep) => "relay_too_deep",
            Refusal::Chain(Verdict::Ok) => "internal",
            Refusal::ChainOverBudget { .. } => "relay_chain_over_budget",
            Refusal::OwnerAway => "owner_away",
            Refusal::Unreadable { .. } => "internal",
        }
    }
}

/// The gate: whether a message may travel from `from_chat_id`, sent by the turn `sending_run_id`,
/// on into `to_chat_id` — and, if so, the id of the `chat_relays` row recording that it did.
///
/// Five brakes, checked in the order below, each cheaper or more specific than the next: existence,
/// then origin, then the chain, then the chain's spend, then attention. Only the first that refuses
/// is reported.
///
/// **The house budget is not checked here; the chain's own ceiling is.** Every relay-born run
/// already counts against the house ceiling in `budget.rs`. The chain ceiling is a different fact —
/// what ONE chain started from one typed turn may spend — and exists because a relayed turn can
/// hold a shell. The arithmetic is `budget.rs`'s (`relay_chain_spend`); only the question is asked
/// here.
///
/// **`depth`, on the row this writes, is `chain.len()` — the chain as it stood before this hop.**
/// The first relay out of a person's turn is written with `depth = 1`. Nothing trusts it;
/// `chain_of` re-derives the true chain on every read, so the column is only a courtesy to a person
/// skimming the table.
///
/// **`body` is written so the `chat_relays` row records what was relayed, not just that something
/// was.** It is passed in rather than read from the destination's turn: a queued relay has no turn
/// yet, and one refused downstream never gets one. Not truncated, not redacted: it is the same
/// words as `runs.prompt` on the receiving turn, and shortening them would make the two disagree.
pub async fn admit(
    pool: &sqlx::SqlitePool,
    from_chat_id: &str,
    to_chat_id: &str,
    sending_run_id: i64,
    origin: crate::assistant_types::Origin,
    body: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<i64, Refusal> {
    // Cheapest and least specific first. Reusing `chats::brain_of` keeps one definition of "still
    // there". A failure here is `Unreadable`, not `NoSuchDestination` (see that variant's doc).
    let destination_lives = crate::chats::brain_of(pool, to_chat_id)
        .await
        .map_err(|error| Refusal::Unreadable {
            step: "destination lookup",
            error: error.to_string(),
        })?
        .is_some();
    if !destination_lives {
        return Err(Refusal::NoSuchDestination {
            to_chat_id: to_chat_id.to_string(),
        });
    }

    // Refused on its own line, not left to fall out of some other brake: a boundary that holds only
    // because no cheaper rule happened to catch a remote turn would move with the configuration.
    if origin.is_remote() {
        return Err(Refusal::RemoteOrigin);
    }

    // A failing walk is the SECURITY case `chain_of` names: a malformed chain not walkable within
    // `MAX_RELAY_DEPTH + 1` hops, or a `sending_run_id` that names no row. Cannot read the chain →
    // closed: `Unreadable`, not a panic and not `Ok`, which would pass an unverifiable chain.
    let links = links_of(pool, sending_run_id)
        .await
        .map_err(|error| Refusal::Unreadable {
            step: "chain walk",
            error: error.to_string(),
        })?;
    let chain_refs: Vec<&str> = links.iter().map(|(_, chat_id)| chat_id.as_str()).collect();
    // A linked pair may hand messages back and forth; only `Cycle` is lifted for it, and only for
    // an ACTIVE link in either direction. A failed read fails closed, like the walk above.
    let linked = crate::chats::links::are_linked(pool, from_chat_id, to_chat_id)
        .await
        .map_err(|error| Refusal::Unreadable {
            step: "link lookup",
            error: error.to_string(),
        })?;
    let verdict = admits(&chain_refs, to_chat_id, linked);
    if verdict != Verdict::Ok {
        return Err(Refusal::Chain(verdict));
    }

    // After the chain, because it needs the chain's root — the turn a person wrote. `links_of`
    // never returns an empty walk for a run that exists.
    chain_has_room(pool, links[0].0, now).await?;

    // `owner_is_present`, deliberately, and not `attention_permits_new_run`: the latter defers
    // whenever ANY project-less run is in flight, and the turn sending this relay IS one, so it
    // would refuse every relay.
    if !crate::attention::owner_is_present(pool, now).await {
        return Err(Refusal::OwnerAway);
    }

    // Every brake has passed: this INSERT records a decision already made. A failure still answers
    // `Unreadable` (see that variant's doc for why it differs from a failed read).
    let depth = links.len() as i64;
    let relay_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO chat_relays (from_chat_id, to_chat_id, sending_run_id, body, depth, created_at)
         VALUES (?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(from_chat_id)
    .bind(to_chat_id)
    .bind(sending_run_id)
    .bind(body)
    .bind(depth)
    .bind(now.to_rfc3339())
    .fetch_one(pool)
    .await
    .map_err(|error| Refusal::Unreadable {
        step: "relay write",
        error: error.to_string(),
    })?;
    Ok(relay_id)
}

/// Records that `relay_id` became `run_id` — the mirror of `runs.from_relay_id`, written from the
/// other side once the receiving turn exists.
///
/// **Auditing only.** No caller may treat an `Err` as a failed turn: the property this module
/// protects — a chain is always reconstructible, hence boundable — hangs entirely on
/// `runs.from_relay_id`, written in the same INSERT that creates the run; `chain_of` never reads
/// this column. A failed write only loses "did this relay land, and where": log a warning, do not
/// undo a started turn.
///
/// A second statement, necessarily: the run's id does not exist until the run is inserted, and
/// `admit` wrote the relay row first. So `delivered_to_run_id` NULL is an ordinary state (not yet
/// claimed, still queued, or dropped by a drain that found a brake engaged), not a defect.
pub async fn mark_delivered(
    pool: &sqlx::SqlitePool,
    relay_id: i64,
    run_id: i64,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE chat_relays SET delivered_to_run_id = ? WHERE id = ?")
        .bind(run_id)
        .bind(relay_id)
        .execute(pool)
        .await
        .map(|_| ())
}

/// Whether the chain started by the typed turn `root_run_id` may spend on one more hop.
///
/// Asked twice for every relay: by `admit` as the hop is written, and again by the queue's drain
/// right before a relay that had to wait is spent — the same reason the drain re-asks presence. A
/// read that fails refuses: the ceiling is a brake, and a brake that cannot be read is engaged.
/// Spend at or over the ceiling refuses; a turn already running is never stopped by it, which is
/// the rule of every other spend brake in this codebase.
pub async fn chain_has_room(
    pool: &sqlx::SqlitePool,
    root_run_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), Refusal> {
    let unreadable = |error: sqlx::Error| Refusal::Unreadable {
        step: "chain spend",
        error: error.to_string(),
    };
    let limit_usd = crate::governance::budget::load_relay_chain_limit(pool)
        .await
        .map_err(unreadable)?;
    let spent_usd = crate::governance::budget::relay_chain_spend(pool, root_run_id, now)
        .await
        .map_err(unreadable)?;
    if spent_usd >= limit_usd {
        return Err(Refusal::ChainOverBudget {
            spent_usd,
            limit_usd,
        });
    }
    Ok(())
}

/// The root of the chain `relay_id` travelled on: the typed turn every hop descends from.
pub async fn root_of_relay(pool: &sqlx::SqlitePool, relay_id: i64) -> sqlx::Result<i64> {
    let sending_run_id: i64 =
        sqlx::query_scalar("SELECT sending_run_id FROM chat_relays WHERE id = ?")
            .bind(relay_id)
            .fetch_one(pool)
            .await?;
    Ok(links_of(pool, sending_run_id).await?[0].0)
}

/// How a turn came to be, as far as the tools it may hold are concerned — the fourth input of
/// `assistant::tool_policy_for`.
///
/// Three values and not "relayed or not", because a relayed turn gets the shell only behind two
/// brakes this type carries: it is the FIRST hop out of a turn a person wrote, and the conversation
/// that sent it read nothing untrusted. The third brake, the chain's spend, is `chain_has_room` and
/// refuses the relay itself rather than shrinking its tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handover {
    /// No relay: a person wrote this turn, or Telegram carried it in.
    Typed,
    /// One hop out of a typed turn, from a conversation that read no third-party text.
    FirstHop,
    /// Every other relayed turn — deeper than one hop, sent by a conversation that read untrusted
    /// text, or one whose relay could not be read. It keeps `McpOnly`.
    Withheld,
}

/// The `Handover` of a turn about to start, carrying `relay_id` (or none).
///
/// **One hop.** The sending run has no `from_relay_id` of its own exactly when a person wrote it,
/// so the relay is the first of its chain. A deeper turn could pass on words that a relayed turn
/// with a shell composed, which is the loop the brake exists to cut.
///
/// **Nothing untrusted behind the words.** The sender is tainted when its own run, or any run of the
/// same session, read third-party text: a live process carries what earlier turns of its session
/// read, and a session that read it is never resumed (`assistant::get_session`), so the session is
/// the whole reach of the taint. The sending run's own flag is read as it stands NOW, which can
/// include text read after the message was sent — over-refusing, the safe direction.
///
/// Fails closed: a relay, or a sending run, that cannot be read is `Withheld`.
pub async fn handover_of(pool: &sqlx::SqlitePool, relay_id: Option<i64>) -> Handover {
    let Some(relay_id) = relay_id else {
        return Handover::Typed;
    };
    let row: sqlx::Result<Option<Option<i64>>> = sqlx::query_scalar(
        "SELECT s.from_relay_id
           FROM chat_relays c
           JOIN runs s ON s.id = c.sending_run_id
          WHERE c.id = ?",
    )
    .bind(relay_id)
    .fetch_optional(pool)
    .await;
    match row {
        Ok(Some(None)) => {
            if sender_read_untrusted(pool, relay_id).await {
                Handover::Withheld
            } else {
                Handover::FirstHop
            }
        }
        Ok(_) => Handover::Withheld,
        Err(error) => {
            tracing::warn!(%error, relay_id, "a relayed turn's chain could not be read; it keeps McpOnly");
            Handover::Withheld
        }
    }
}

/// Whether the conversation that sent `relay_id` has third-party text behind the words: its sending
/// run, or any run of that run's session, read untrusted context. The reach is `handover_of`'s, and
/// for its reason — a live process carries what every earlier turn of its session read.
///
/// Two readers, one question. `handover_of` uses it to withhold the shell; `send_message_inner` and
/// `spawn_local_turn` use it to mark the run the relay starts `read_untrusted` before it is spawned.
/// The second is what keeps the taint from being laundered by one hop: a turn whose prompt IS a
/// tainted sender's words holds that text exactly as if it had read it, so left clean it would leave
/// a resumable session behind (`turn.rs` resumes any session whose run reads clean), and the next
/// typed turn would resume web text with full tools — and a relay out of that session would read
/// clean to `handover_of` in turn. Marked, the taint travels the chain hop by hop.
///
/// Fails closed: a relay, a sending run, or a session that cannot be read answers `true`.
pub async fn sender_read_untrusted(pool: &sqlx::SqlitePool, relay_id: i64) -> bool {
    let row: sqlx::Result<Option<i64>> = sqlx::query_scalar(
        "SELECT (SELECT COALESCE(MAX(r.read_untrusted), 1) FROM runs r
                  WHERE r.id = s.id
                     OR (s.session_id IS NOT NULL AND r.session_id = s.session_id))
           FROM chat_relays c
           JOIN runs s ON s.id = c.sending_run_id
          WHERE c.id = ?",
    )
    .bind(relay_id)
    .fetch_optional(pool)
    .await;
    match row {
        Ok(Some(0)) => false,
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, relay_id, "a relay's sender could not be read; it counts as tainted");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant_types::Origin;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    /// Finding the runs a relay produced (`runs.from_relay_id = ?`) is an index search, not a scan
    /// of `runs`. Fails if a table rebuild drops the index.
    #[tokio::test]
    async fn runs_born_of_a_relay_are_found_by_index() {
        let pool = test_pool().await;
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as("EXPLAIN QUERY PLAN SELECT id FROM runs WHERE from_relay_id = ?")
                .bind(1_i64)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            plan.iter().any(|row| row.3.contains("idx_runs_from_relay")),
            "runs.from_relay_id lookup must use idx_runs_from_relay: {plan:?}"
        );
    }

    /// Pins every case the semantics distinguish: the plain grant, relaying to itself, a cycle
    /// closing at two depths, and the `TooDeep` boundary on both sides.
    #[test]
    fn a_table_of_relay_decisions_matches_the_pinned_verdicts() {
        for (chain, to, expected, why) in [
            (
                vec!["A"],
                "B",
                Verdict::Ok,
                "a first relay, nothing behind it yet",
            ),
            (
                vec!["A"],
                "A",
                Verdict::Itself,
                "the sending conversation is also the target",
            ),
            (
                vec!["A", "B"],
                "A",
                Verdict::Cycle {
                    at: "A".to_string(),
                },
                "closes on the root of a two-conversation chain",
            ),
            (
                vec!["A", "B", "C"],
                "B",
                Verdict::Cycle {
                    at: "B".to_string(),
                },
                "closes partway through a three-conversation chain, not at the root",
            ),
            (
                vec!["A", "B", "C"],
                "D",
                Verdict::Ok,
                "three conversations is two relays already spent, still within MAX_RELAY_DEPTH",
            ),
            (
                vec!["A", "B", "C", "D"],
                "E",
                Verdict::TooDeep,
                "a fourth relay exceeds MAX_RELAY_DEPTH and closes nothing",
            ),
        ] {
            assert_eq!(admits(&chain, to, false), expected, "{why}");
        }
    }

    /// `Cycle` outranks `TooDeep` when a chain is both: naming where it closes is more useful.
    #[test]
    fn a_cycle_is_named_even_in_a_chain_that_is_also_too_deep() {
        assert_eq!(
            admits(&["A", "B", "C", "D"], "B", false),
            Verdict::Cycle {
                at: "B".to_string()
            }
        );
    }

    /// Builds the worked example from 0122's header by hand — a person's turn in A, relayed to B,
    /// relayed on to C — and checks that `chain_of` walks back to exactly that, root first. The
    /// second assertion is the base case rather than an afterthought: a chain of one IS what "a
    /// person wrote this, nothing relayed yet" looks like, and a walk that mishandled it would
    /// either loop forever or return nothing for the turn every real chain eventually reaches.
    #[tokio::test]
    async fn a_chain_is_walked_back_to_the_turn_a_person_wrote() {
        let pool = test_pool().await;

        let run_1 = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id)
             VALUES ('hello', 'completed', '2026-08-22T00:00:00Z', 'A')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let relay_1 = sqlx::query(
            "INSERT INTO chat_relays (from_chat_id, to_chat_id, sending_run_id, body, depth, created_at)
             VALUES ('A', 'B', ?, 'onward to B', 1, '2026-08-22T00:00:01Z')",
        )
        .bind(run_1)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let run_2 = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id, from_relay_id)
             VALUES ('hello', 'completed', '2026-08-22T00:00:02Z', 'B', ?)",
        )
        .bind(relay_1)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let relay_2 = sqlx::query(
            "INSERT INTO chat_relays (from_chat_id, to_chat_id, sending_run_id, body, depth, created_at)
             VALUES ('B', 'C', ?, 'onward to C', 2, '2026-08-22T00:00:03Z')",
        )
        .bind(run_2)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let run_3 = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id, from_relay_id)
             VALUES ('hello', 'completed', '2026-08-22T00:00:04Z', 'C', ?)",
        )
        .bind(relay_2)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let chain = chain_of(&pool, run_3)
            .await
            .expect("walk the three-hop chain");
        assert_eq!(
            chain,
            vec!["A".to_string(), "B".to_string(), "C".to_string()],
            "root first, ending in the conversation run_3 actually belongs to"
        );

        let root_chain = chain_of(&pool, run_1)
            .await
            .expect("walk the root's own chain");
        assert_eq!(
            root_chain,
            vec!["A".to_string()],
            "a chain of one is the terminating case: a turn a person wrote, nothing relayed yet"
        );
    }

    // -- admit -----------------------------------------------------------------------------
    //
    // Every test below sets up every OTHER brake to be one `admit` would clear, and varies only
    // the one under test — so a refusal in a test proves that specific brake caught it, not that
    // some brake or other did.

    fn timestamp(value: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    /// A conversation `admit` can see. `archived` drives the same "gone" reading `chats::brain_of`
    /// gives an archived row — see `Refusal::NoSuchDestination`.
    async fn seed_chat(pool: &sqlx::SqlitePool, chat_id: &str, archived: bool) {
        sqlx::query(
            "INSERT INTO chats (chat_id, brain, created_at, archived_at) VALUES (?, 'cloud', '2026-08-22T00:00:00Z', ?)",
        )
        .bind(chat_id)
        .bind(archived.then_some("2026-08-22T00:00:00Z"))
        .execute(pool)
        .await
        .unwrap();
    }

    /// Marks the owner present, globally, right now — the one row `attention::owner_is_present`
    /// reads. Omitting this call is how a test drives the away case: absence alone already answers
    /// false, by that function's own fail-closed design.
    async fn seed_owner_present(pool: &sqlx::SqlitePool, now: chrono::DateTime<chrono::Utc>) {
        sqlx::query(
            "INSERT INTO attention_heartbeats (scope, project_id, last_seen_at) VALUES ('global', '', ?)",
        )
        .bind(now.to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    /// Writes a person's turn in `chat_ids[0]`, then one relay per remaining element of
    /// `chat_ids`, and hands back the id of the run at the end of it — ready to be passed to
    /// `admit` as `sending_run_id`. The chain `chain_of` would walk back from that run is
    /// `chat_ids` itself, root first, which is exactly the shape every test below needs and does
    /// not want to build by hand a second time.
    async fn seed_chain(pool: &sqlx::SqlitePool, chat_ids: &[&str]) -> i64 {
        let mut run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id) VALUES ('hello', 'completed', '2026-08-22T00:00:00Z', ?)",
        )
        .bind(chat_ids[0])
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();

        for pair in chat_ids.windows(2) {
            let (from, to) = (pair[0], pair[1]);
            let relay_id = sqlx::query(
                "INSERT INTO chat_relays (from_chat_id, to_chat_id, sending_run_id, body, depth, created_at)
                 VALUES (?, ?, ?, 'onward', 1, '2026-08-22T00:00:00Z')",
            )
            .bind(from)
            .bind(to)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();

            run_id = sqlx::query(
                "INSERT INTO runs (prompt, status, created_at, chat_id, from_relay_id)
                 VALUES ('hello', 'completed', '2026-08-22T00:00:00Z', ?, ?)",
            )
            .bind(to)
            .bind(relay_id)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
        }

        run_id
    }

    /// Archived reads as absent, and the refusal repeats the chat id rather than leaving a reader
    /// to guess which conversation the gate meant.
    #[tokio::test]
    async fn an_archived_conversation_does_not_receive_relays() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_chat(&pool, "Z", true).await;
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A"]).await;

        let refusal = admit(&pool, "A", "Z", run_id, Origin::Shell, "relayed words", now)
            .await
            .expect_err("an archived destination must be refused");
        assert_eq!(
            refusal,
            Refusal::NoSuchDestination {
                to_chat_id: "Z".to_string()
            }
        );
    }

    /// Never having existed is indistinguishable from having been archived — both are "no live row
    /// in `chats`" — and `admit` refuses both the same way.
    #[tokio::test]
    async fn a_relay_to_a_conversation_that_was_never_created_is_refused() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A"]).await;

        let refusal = admit(
            &pool,
            "A",
            "ghost",
            run_id,
            Origin::Shell,
            "relayed words",
            now,
        )
        .await
        .expect_err("a destination that was never created must be refused");
        assert_eq!(
            refusal,
            Refusal::NoSuchDestination {
                to_chat_id: "ghost".to_string()
            }
        );
    }

    /// Refused outright, even with a live destination, an admitting chain and a present owner —
    /// this brake does not wait to be reached by elimination, see the header on `Refusal::RemoteOrigin`.
    #[tokio::test]
    async fn a_turn_from_a_remote_channel_may_not_relay_even_when_everything_else_would_allow_it() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_chat(&pool, "B", false).await;
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A"]).await;

        let refusal = admit(
            &pool,
            "A",
            "B",
            run_id,
            Origin::Channel("telegram"),
            "relayed words",
            now,
        )
        .await
        .expect_err("a remote-origin turn must be refused");
        assert_eq!(refusal, Refusal::RemoteOrigin);
    }

    /// A channel-origin turn is remote exactly like Telegram; a Shell turn on the same chats is not.
    #[tokio::test]
    async fn channel_origin_may_not_relay_but_shell_may() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_chat(&pool, "B", false).await;
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A"]).await;

        let refusal = admit(
            &pool,
            "A",
            "B",
            run_id,
            Origin::Channel("telegram"),
            "relayed words",
            now,
        )
        .await
        .expect_err("a channel-origin turn must be refused");
        assert_eq!(refusal, Refusal::RemoteOrigin);

        admit(&pool, "A", "B", run_id, Origin::Shell, "relayed words", now)
            .await
            .expect("a Shell turn is not remote and must pass");
    }

    /// A chain of `["A", "B"]` relaying back into `"A"` closes a cycle at the root, and the
    /// refusal names `"A"` rather than making its reader re-walk the chain to find where.
    #[tokio::test]
    async fn a_relay_that_would_close_a_cycle_is_refused_and_names_where_it_closes() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_chat(&pool, "B", false).await;
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A", "B"]).await;

        let refusal = admit(&pool, "B", "A", run_id, Origin::Shell, "relayed words", now)
            .await
            .expect_err("relaying back to the root must be refused as a cycle");
        assert_eq!(
            refusal,
            Refusal::Chain(Verdict::Cycle {
                at: "A".to_string()
            })
        );
    }

    /// `["A", "B", "C", "D"]` is already three relays deep — `MAX_RELAY_DEPTH` — so a fourth, to
    /// `"E"`, is refused for length alone: it closes nothing, it is simply one hop too many.
    #[tokio::test]
    async fn a_chain_already_at_max_relay_depth_is_refused_as_too_deep() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        for chat_id in ["A", "B", "C", "D", "E"] {
            seed_chat(&pool, chat_id, false).await;
        }
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A", "B", "C", "D"]).await;

        let refusal = admit(&pool, "D", "E", run_id, Origin::Shell, "relayed words", now)
            .await
            .expect_err("a fourth relay must be refused for length alone");
        assert_eq!(refusal, Refusal::Chain(Verdict::TooDeep));
    }

    /// A `sending_run_id` naming no row is exactly `chain_of`'s own documented `RowNotFound` case —
    /// its doc comment calls this walk's ceiling the SECURITY case the whole gate exists for, and a
    /// malformed or unreadable chain must read back as `Closed`, per the design table, not as a
    /// panic that takes down the request handler around it. No chain is seeded on purpose: this
    /// `run_id` is never written anywhere, so `chain_of` cannot find even its first row.
    #[tokio::test]
    async fn a_chain_that_cannot_be_read_refuses_rather_than_crashing() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "B", false).await;
        seed_owner_present(&pool, now).await;

        let refusal = admit(
            &pool,
            "A",
            "B",
            999_999,
            Origin::Shell,
            "relayed words",
            now,
        )
        .await
        .expect_err("a chain that cannot be read must be refused, not panic");
        match refusal {
            Refusal::Unreadable { step, .. } => assert_eq!(step, "chain walk"),
            other => panic!("expected Refusal::Unreadable naming the chain walk, got {other:?}"),
        }
    }

    /// No heartbeat row at all — `owner_is_present`'s own fail-closed default — refuses the relay
    /// even though the destination, origin and chain would all otherwise allow it.
    #[tokio::test]
    async fn an_absent_owner_refuses_the_relay() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_chat(&pool, "B", false).await;
        let run_id = seed_chain(&pool, &["A"]).await;

        let refusal = admit(&pool, "A", "B", run_id, Origin::Shell, "relayed words", now)
            .await
            .expect_err("an away owner must refuse the relay");
        assert_eq!(refusal, Refusal::OwnerAway);
    }

    /// Every brake clear: the happy path writes the `chat_relays` row rather than merely promising
    /// to, and the id `admit` hands back is the id of that exact row.
    #[tokio::test]
    async fn a_relay_that_clears_every_brake_writes_its_row_and_returns_its_id() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "A", false).await;
        seed_chat(&pool, "B", false).await;
        seed_owner_present(&pool, now).await;
        let run_id = seed_chain(&pool, &["A"]).await;

        let relay_id = admit(&pool, "A", "B", run_id, Origin::Shell, "relayed words", now)
            .await
            .expect("every brake is clear; the relay must be admitted");

        let (from_chat_id, to_chat_id, sending_run_id, body, delivered): (
            String,
            String,
            i64,
            String,
            Option<i64>,
        ) = sqlx::query_as(
            "SELECT from_chat_id, to_chat_id, sending_run_id, body, delivered_to_run_id
               FROM chat_relays WHERE id = ?",
        )
        .bind(relay_id)
        .fetch_one(&pool)
        .await
        .expect("admit must actually have written the row it claims to have written");

        assert_eq!(from_chat_id, "A");
        assert_eq!(to_chat_id, "B");
        assert_eq!(sending_run_id, run_id);
        // The words, and not the empty string this column held on every row until `admit` was given
        // something to write there. A table that records a relay happened and not what it said is
        // an audit trail with its one interesting column blank.
        assert_eq!(body, "relayed words");
        // Undelivered at this point, and that is the correct answer rather than a missing one:
        // `admit` decides and records the hop, and `relay::mark_delivered` stamps this from the
        // other side once a run exists to name. Pinned so the two never collapse into one write.
        assert_eq!(delivered, None);
    }

    /// The relay the run at `run_id` was delivered on — the id a turn carries into `handover_of`.
    async fn relay_of(pool: &sqlx::SqlitePool, run_id: i64) -> i64 {
        sqlx::query_scalar("SELECT from_relay_id FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn set_cost(pool: &sqlx::SqlitePool, run_id: i64, cost_usd: f64) {
        sqlx::query("UPDATE runs SET cost_usd = ? WHERE id = ?")
            .bind(cost_usd)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The first two brakes on a relayed turn's shell, one row each: a typed turn, the first
    /// hop out of it, a second hop, a first hop whose sender read untrusted text, one whose sender's
    /// SESSION did in an earlier turn, and a relay that names no row.
    #[tokio::test]
    async fn only_a_first_hop_from_a_clean_sender_is_handed_over_with_its_tools() {
        let pool = test_pool().await;
        assert_eq!(handover_of(&pool, None).await, Handover::Typed);

        let first = seed_chain(&pool, &["A", "B"]).await;
        assert_eq!(
            handover_of(&pool, Some(relay_of(&pool, first).await)).await,
            Handover::FirstHop
        );

        let second = seed_chain(&pool, &["C", "D", "E"]).await;
        assert_eq!(
            handover_of(&pool, Some(relay_of(&pool, second).await)).await,
            Handover::Withheld,
            "a turn a relayed turn composed is past the first hop"
        );

        let tainted = seed_chain(&pool, &["F", "G"]).await;
        let relay = relay_of(&pool, tainted).await;
        sqlx::query(
            "UPDATE runs SET read_untrusted = 1
              WHERE id = (SELECT sending_run_id FROM chat_relays WHERE id = ?)",
        )
        .bind(relay)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(handover_of(&pool, Some(relay)).await, Handover::Withheld);

        // The sender's own row is clean; an earlier turn of the same session read a mail body.
        let session = seed_chain(&pool, &["H", "I"]).await;
        let relay = relay_of(&pool, session).await;
        sqlx::query(
            "UPDATE runs SET session_id = 'shared'
              WHERE id = (SELECT sending_run_id FROM chat_relays WHERE id = ?)",
        )
        .bind(relay)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id, session_id, read_untrusted)
             VALUES ('read the mail', 'completed', '2026-08-22T00:00:00Z', 'H', 'shared', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(handover_of(&pool, Some(relay)).await, Handover::Withheld);

        assert_eq!(handover_of(&pool, Some(9_999)).await, Handover::Withheld);
    }

    /// The taint `send_message_inner` carries onto a relay-born run: a clean sender is clean, a
    /// sender whose own row or whose session read untrusted text is not, and a relay that names no
    /// row fails closed. Depth is not taint — a clean second hop is still clean here.
    #[tokio::test]
    async fn a_relays_sender_is_tainted_by_its_own_row_or_its_session_and_by_nothing_else() {
        let pool = test_pool().await;

        let clean = seed_chain(&pool, &["A", "B"]).await;
        assert!(!sender_read_untrusted(&pool, relay_of(&pool, clean).await).await);
        let deep = seed_chain(&pool, &["C", "D", "E"]).await;
        assert!(!sender_read_untrusted(&pool, relay_of(&pool, deep).await).await);

        let tainted = seed_chain(&pool, &["F", "G"]).await;
        let relay = relay_of(&pool, tainted).await;
        sqlx::query(
            "UPDATE runs SET read_untrusted = 1
              WHERE id = (SELECT sending_run_id FROM chat_relays WHERE id = ?)",
        )
        .bind(relay)
        .execute(&pool)
        .await
        .unwrap();
        assert!(sender_read_untrusted(&pool, relay).await);

        let session = seed_chain(&pool, &["H", "I"]).await;
        let relay = relay_of(&pool, session).await;
        sqlx::query(
            "UPDATE runs SET session_id = 'shared-taint'
              WHERE id = (SELECT sending_run_id FROM chat_relays WHERE id = ?)",
        )
        .bind(relay)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id, session_id, read_untrusted)
             VALUES ('read the page', 'completed', '2026-08-22T00:00:00Z', 'H', 'shared-taint', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(sender_read_untrusted(&pool, relay).await);

        assert!(sender_read_untrusted(&pool, 9_999).await);
    }

    /// The third brake: a chain that has spent its ceiling is refused another hop, and both figures
    /// travel with the refusal. Raising the ceiling lets the same hop through.
    #[tokio::test]
    async fn a_chain_that_has_spent_its_ceiling_is_refused_another_hop() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        for chat in ["A", "B", "C"] {
            seed_chat(&pool, chat, false).await;
        }
        seed_owner_present(&pool, now).await;
        let sending = seed_chain(&pool, &["A", "B"]).await;
        set_cost(&pool, sending, 5.0).await;

        assert_eq!(
            admit(&pool, "B", "C", sending, Origin::Shell, "onward", now).await,
            Err(Refusal::ChainOverBudget {
                spent_usd: 5.0,
                limit_usd: 5.0
            })
        );

        crate::governance::budget::set_relay_chain_limit(&pool, 10.0)
            .await
            .unwrap();
        assert!(
            admit(&pool, "B", "C", sending, Origin::Shell, "onward", now)
                .await
                .is_ok()
        );
    }

    /// What a chain spent is counted from its root DOWN, so a fan-out counts every branch — a walk
    /// up from the sending run would see only its own line. The typed root itself is not counted.
    #[tokio::test]
    async fn a_chain_counts_every_branch_and_not_the_turn_a_person_typed() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        let to_b = seed_chain(&pool, &["A", "B"]).await;
        let root: i64 = sqlx::query_scalar(
            "SELECT sending_run_id FROM chat_relays WHERE id = (SELECT from_relay_id FROM runs WHERE id = ?)",
        )
        .bind(to_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        let relay_c = sqlx::query(
            "INSERT INTO chat_relays (from_chat_id, to_chat_id, sending_run_id, body, depth, created_at)
             VALUES ('A', 'C', ?, 'onward', 1, '2026-08-22T00:00:00Z')",
        )
        .bind(root)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let to_c = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, chat_id, from_relay_id)
             VALUES ('hello', 'completed', '2026-08-22T00:00:00Z', 'C', ?)",
        )
        .bind(relay_c)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        set_cost(&pool, root, 100.0).await;
        set_cost(&pool, to_b, 3.0).await;
        set_cost(&pool, to_c, 3.0).await;

        let spent = crate::governance::budget::relay_chain_spend(&pool, root, now)
            .await
            .unwrap();
        assert_eq!(spent, 6.0);
        assert_eq!(root_of_relay(&pool, relay_c).await.unwrap(), root);
        assert!(matches!(
            chain_has_room(&pool, root, now).await,
            Err(Refusal::ChainOverBudget { .. })
        ));
    }

    // -- linked pairs ---------------------------------------------------------------
    //
    // A browser agent and its mother hand messages back and forth, revisiting a conversation already
    // in the chain, which would be a `Cycle`. The linked exception lifts only that; the self relay
    // and the depth limit stay.

    /// The child answers the mother (`[M, F]` -> M), and the woken mother
    /// asks the child again (`[M, F, M]` -> F). Both are admitted because the pair is linked.
    #[test]
    fn a_linked_pair_may_hop_back_to_a_conversation_already_in_the_chain() {
        assert_eq!(
            admits(&["M", "F"], "M", true),
            Verdict::Ok,
            "the child's answer reaches its mother"
        );
        assert_eq!(
            admits(&["M", "F", "M"], "F", true),
            Verdict::Ok,
            "the woken mother may ask her child once more"
        );
    }

    /// The exception belongs to the link, not to the hop: the same chain without a link is the
    /// cycle it always was.
    #[test]
    fn the_same_hop_without_a_link_is_still_a_cycle() {
        assert_eq!(
            admits(&["M", "F"], "M", false),
            Verdict::Cycle {
                at: "M".to_string()
            }
        );
    }

    /// A link never lets a conversation relay to itself, and never lets a chain grow past
    /// `MAX_RELAY_DEPTH`: the child's second answer is `TooDeep`.
    #[test]
    fn a_link_lifts_neither_the_self_relay_nor_the_depth_limit() {
        assert_eq!(admits(&["M", "F"], "F", true), Verdict::Itself);
        assert_eq!(admits(&["M", "F", "M", "F"], "M", true), Verdict::TooDeep);
    }

    /// A link lifts only the cycle: a linked pair whose chain spent its ceiling is still refused.
    #[tokio::test]
    async fn a_linked_pair_is_still_refused_once_its_chain_spent_the_ceiling() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "M", false).await;
        seed_chat(&pool, "F", false).await;
        seed_owner_present(&pool, now).await;
        crate::chats::links::open(&pool, "F", Some("M"), "browser", None)
            .await
            .expect("link the child to its mother");
        let sending = seed_chain(&pool, &["M", "F"]).await;
        set_cost(&pool, sending, 5.0).await;

        assert_eq!(
            admit(&pool, "F", "M", sending, Origin::Shell, "answer", now).await,
            Err(Refusal::ChainOverBudget {
                spent_usd: 5.0,
                limit_usd: 5.0
            })
        );
    }

    /// `admit` reads the link itself, in either direction: a mother whose child is linked to her
    /// may send it a message, and the child may answer. Once the link is closed both hops are the
    /// plain cycles they would be between any two conversations.
    #[tokio::test]
    async fn admit_treats_an_active_link_as_linked_in_both_directions() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "M", false).await;
        seed_chat(&pool, "F", false).await;
        seed_owner_present(&pool, now).await;
        crate::chats::links::open(&pool, "F", Some("M"), "browser", None)
            .await
            .expect("link the child to its mother");

        let mother_turn = seed_chain(&pool, &["M", "F", "M"]).await;
        admit(
            &pool,
            "M",
            "F",
            mother_turn,
            Origin::Shell,
            "one more thing",
            now,
        )
        .await
        .expect("mother -> child is admitted for a linked pair");

        let child_turn = seed_chain(&pool, &["M", "F"]).await;
        admit(
            &pool,
            "F",
            "M",
            child_turn,
            Origin::Shell,
            "the answer",
            now,
        )
        .await
        .expect("child -> mother is admitted for a linked pair");

        crate::chats::links::unlink(&pool, "F")
            .await
            .expect("close the link");

        assert_eq!(
            admit(
                &pool,
                "M",
                "F",
                mother_turn,
                Origin::Shell,
                "one more thing",
                now
            )
            .await,
            Err(Refusal::Chain(Verdict::Cycle {
                at: "F".to_string()
            })),
            "an unlinked mother -> child hop is a cycle again"
        );
        assert_eq!(
            admit(
                &pool,
                "F",
                "M",
                child_turn,
                Origin::Shell,
                "the answer",
                now
            )
            .await,
            Err(Refusal::Chain(Verdict::Cycle {
                at: "M".to_string()
            })),
            "an unlinked child -> mother hop is a cycle again"
        );
    }

    /// The ceiling counted: the child's SECOND answer travels on `[M, F, M, F]`, four
    /// conversations, and is refused for length even though the pair is linked.
    #[tokio::test]
    async fn the_second_reply_of_a_linked_child_is_too_deep() {
        let pool = test_pool().await;
        let now = timestamp("2026-08-22T00:00:00Z");
        seed_chat(&pool, "M", false).await;
        seed_chat(&pool, "F", false).await;
        seed_owner_present(&pool, now).await;
        crate::chats::links::open(&pool, "F", Some("M"), "browser", None)
            .await
            .expect("link the child to its mother");

        let child_turn = seed_chain(&pool, &["M", "F", "M", "F"]).await;
        assert_eq!(
            admit(
                &pool,
                "F",
                "M",
                child_turn,
                Origin::Shell,
                "the second answer",
                now
            )
            .await,
            Err(Refusal::Chain(Verdict::TooDeep))
        );
    }

    /// `Refusal::slug` speaks the same words `/relay` answers with (`relay_refusal_response`), so
    /// a delivery recorded for the panel and a refusal returned over HTTP never disagree.
    #[test]
    fn refusal_slugs_match_the_http_vocabulary() {
        for (refusal, slug) in [
            (
                Refusal::NoSuchDestination {
                    to_chat_id: "X".to_string(),
                },
                "no_such_destination",
            ),
            (Refusal::RemoteOrigin, "remote_origin"),
            (Refusal::Chain(Verdict::Itself), "relay_to_self"),
            (
                Refusal::Chain(Verdict::Cycle {
                    at: "X".to_string(),
                }),
                "relay_cycle",
            ),
            (Refusal::Chain(Verdict::TooDeep), "relay_too_deep"),
            (Refusal::Chain(Verdict::Ok), "internal"),
            (
                Refusal::ChainOverBudget {
                    spent_usd: 6.0,
                    limit_usd: 5.0,
                },
                "relay_chain_over_budget",
            ),
            (Refusal::OwnerAway, "owner_away"),
            (
                Refusal::Unreadable {
                    step: "chain walk",
                    error: "broken".to_string(),
                },
                "internal",
            ),
        ] {
            assert_eq!(refusal.slug(), slug, "{refusal:?}");
        }
    }
}
