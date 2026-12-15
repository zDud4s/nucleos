//! Decides when each site becomes due, from its policy and its owner's state.
//!
//! Pure: no I/O and no clock. Times are Unix seconds. This only says whether a site is due; the 10.1
//! safety rules (`reclaim::rules`) decide whether a due site may actually be deleted.

use crate::resources::kinds::{Retention, Since};
use crate::resources::ledger::SiteRow;

/// An owner absent from every table must stay absent this long before its sites are due (10.1 #5).
const MISSING_PROOF_SECS: i64 = 24 * 60 * 60;

/// What is known about the owner of a site.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OwnerState {
    Live,
    Ended {
        at: i64,
    },
    /// No row anywhere; `since` is the first instant the owner was seen absent.
    Missing {
        since: i64,
    },
}

pub struct EvalInput<'a> {
    pub site: &'a SiteRow,
    pub owner: OwnerState,
    pub now: i64,
    pub bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Due {
    NotDue { reclaim_at: Option<i64> },
    Due { why: &'static str },
    Never,
}

/// The instant the site becomes due and the reason, or `None` when nothing time-based applies
/// (live owner, size-only policies). The most restrictive policy wins: a missing owner pushes the
/// instant to at least 24 h after it was first seen absent.
fn due_at(input: &EvalInput) -> Option<(i64, &'static str)> {
    let site = input.site;
    let (base, why) = match site.retention {
        Retention::Never | Retention::Lru { .. } | Retention::Cap { .. } => return None,
        Retention::WithOwner => (owner_end(input.owner)?, "with_owner"),
        Retention::Ttl { after, since } => {
            let after = i64::try_from(after.as_secs()).unwrap_or(i64::MAX);
            let start = match since {
                Since::Created => site.created_at,
                Since::LastUsed => site.last_used_at.unwrap_or(site.created_at),
                Since::OwnerEnded => owner_end(input.owner)?,
            };
            (start.saturating_add(after), "ttl")
        }
    };
    match input.owner {
        OwnerState::Live => None,
        OwnerState::Ended { .. } => Some((base, why)),
        OwnerState::Missing { since } => Some((
            base.max(since.saturating_add(MISSING_PROOF_SECS)),
            "owner_missing",
        )),
    }
}

/// When the owner stopped mattering; `None` while it is live.
fn owner_end(owner: OwnerState) -> Option<i64> {
    match owner {
        OwnerState::Live => None,
        OwnerState::Ended { at } => Some(at),
        OwnerState::Missing { since } => Some(since),
    }
}

pub fn evaluate(input: &EvalInput) -> Due {
    if input.site.retention == Retention::Never {
        return Due::Never;
    }
    if input.site.pinned {
        return Due::NotDue { reclaim_at: None };
    }
    match due_at(input) {
        Some((at, why)) if input.now >= at => Due::Due { why },
        Some((at, _)) => Due::NotDue {
            reclaim_at: Some(at),
        },
        None => Due::NotDue { reclaim_at: None },
    }
}

/// The instant to store in `write_sites.reclaim_at`; `None` for pinned, observed and live sites.
pub fn compute_reclaim_at(input: &EvalInput) -> Option<i64> {
    if input.site.pinned || input.site.retention == Retention::Never {
        return None;
    }
    due_at(input).map(|(at, _)| at)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::resources::kinds::{Evict, SiteKind, SiteState};

    const HOUR: i64 = 3600;

    fn site(retention: Retention) -> SiteRow {
        SiteRow {
            id: 1,
            kind: SiteKind::CargoTargetBranch,
            path: "x".into(),
            volume: "C".into(),
            project_id: None,
            owner_kind: "branch".into(),
            owner_id: Some("leaf".into()),
            created_at: 1_000,
            created_by: "nucleos".into(),
            state: SiteState::Idle,
            last_used_at: None,
            bytes_last: None,
            bytes_peak: None,
            sized_at: None,
            cap_bytes: None,
            retention,
            reclaim_at: None,
            pinned: false,
            held_reason: None,
        }
    }

    fn ttl_owner_end(secs: u64) -> Retention {
        Retention::Ttl {
            after: Duration::from_secs(secs),
            since: Since::OwnerEnded,
        }
    }

    fn eval(site: &SiteRow, owner: OwnerState, now: i64) -> Due {
        evaluate(&EvalInput {
            site,
            owner,
            now,
            bytes: 0,
        })
    }

    #[test]
    fn ttl_since_owner_end_is_due_exactly_at_ttl() {
        let row = site(ttl_owner_end(3600));
        let ended = OwnerState::Ended { at: 10_000 };
        assert_eq!(
            eval(&row, ended, 10_000 + HOUR - 1),
            Due::NotDue {
                reclaim_at: Some(10_000 + HOUR)
            }
        );
        assert_eq!(eval(&row, ended, 10_000 + HOUR), Due::Due { why: "ttl" });
        let with_owner = site(Retention::WithOwner);
        assert_eq!(
            eval(&with_owner, ended, 10_000),
            Due::Due { why: "with_owner" }
        );
    }

    #[test]
    fn live_owner_is_never_due() {
        for retention in [
            ttl_owner_end(0),
            Retention::WithOwner,
            Retention::Ttl {
                after: Duration::from_secs(0),
                since: Since::Created,
            },
        ] {
            let row = site(retention);
            assert_eq!(
                eval(&row, OwnerState::Live, i64::MAX / 2),
                Due::NotDue { reclaim_at: None }
            );
            assert_eq!(
                compute_reclaim_at(&EvalInput {
                    site: &row,
                    owner: OwnerState::Live,
                    now: 0,
                    bytes: 0
                }),
                None
            );
        }
    }

    #[test]
    fn pinned_is_never_due() {
        let mut row = site(ttl_owner_end(0));
        row.pinned = true;
        let ended = OwnerState::Ended { at: 0 };
        assert_eq!(eval(&row, ended, 1 << 40), Due::NotDue { reclaim_at: None });
        assert_eq!(
            compute_reclaim_at(&EvalInput {
                site: &row,
                owner: ended,
                now: 0,
                bytes: 0
            }),
            None
        );
    }

    #[test]
    fn missing_owner_needs_24h_absence() {
        let row = site(ttl_owner_end(3600));
        let missing = OwnerState::Missing { since: 50_000 };
        let day = 24 * HOUR;
        assert_eq!(
            eval(&row, missing, 50_000 + day - 1),
            Due::NotDue {
                reclaim_at: Some(50_000 + day)
            }
        );
        assert_eq!(
            eval(&row, missing, 50_000 + day),
            Due::Due {
                why: "owner_missing"
            }
        );
        // A TTL longer than a day keeps the longer wait.
        let long = site(ttl_owner_end(72 * 3600));
        assert_eq!(
            eval(&long, missing, 50_000 + day),
            Due::NotDue {
                reclaim_at: Some(50_000 + 72 * HOUR)
            }
        );
    }

    #[test]
    fn never_policy_returns_never() {
        let row = site(Retention::Never);
        assert_eq!(eval(&row, OwnerState::Ended { at: 0 }, 1 << 40), Due::Never);
        let cap = site(Retention::Cap {
            bytes: 1,
            evict: Evict::Lru,
        });
        assert_eq!(
            eval(&cap, OwnerState::Ended { at: 0 }, 1 << 40),
            Due::NotDue { reclaim_at: None }
        );
    }
}
