//! Windows sandbox accounts: the pool `nucleos-sbx-1..N`, the out-of-pool accounts and the
//! allocation of a pool account to a unit (spec D8.1, §5).
//!
//! Allocation goes over [`UnitStore`], so the tests use a fake and production uses
//! [`SqliteUnitStore`] (the `sandbox_units` repo). Nothing here creates an account: that is
//! `install.rs`. Nothing here parses text: a logon failure arrives as a [`LogonError`] code.

use async_trait::async_trait;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::db::sandbox_units;

/// Prefix of every pool account; the account of slot `i` is `nucleos-sbx-<i>`.
pub const POOL_PREFIX: &str = "nucleos-sbx-";
/// Default number of pool accounts.
pub const DEFAULT_POOL_SIZE: usize = 16;
/// Out-of-pool accounts: not bound to units, each serves one fixed role.
pub const PROBE_ACCOUNT: &str = "nucleos-sbx-probe";
pub const QUEUE_ACCOUNT: &str = "nucleos-sbx-queue";
pub const TRIAGE_ACCOUNT: &str = "nucleos-sbx-triage";
/// How long an account that reported 1909 (locked out) is not tried again.
pub const LOCKOUT_WAIT: Duration = Duration::from_secs(30 * 60);

/// `ERROR_LOGON_FAILURE`.
pub const ERROR_LOGON_FAILURE: u32 = 1326;
/// `ERROR_LOGON_TYPE_NOT_GRANTED`.
pub const ERROR_LOGON_TYPE_NOT_GRANTED: u32 = 1385;
/// `ERROR_ACCOUNT_LOCKED_OUT`.
pub const ERROR_ACCOUNT_LOCKED_OUT: u32 = 1909;

/// Name of the pool account of slot `slot` (1-based).
pub fn pool_account(slot: usize) -> String {
    format!("{POOL_PREFIX}{slot}")
}

/// The pool accounts for a pool of `size`, in slot order.
pub fn pool_accounts(size: usize) -> Vec<String> {
    (1..=size).map(pool_account).collect()
}

/// The out-of-pool accounts, in install order.
pub fn out_of_pool_accounts() -> [&'static str; 3] {
    [PROBE_ACCOUNT, QUEUE_ACCOUNT, TRIAGE_ACCOUNT]
}

/// Why a unit has to wait for an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// Every pool account is held by a unit.
    Slot,
    /// The account is locked out (1909); it is not tried until the lockout wait is over.
    Locked,
}

impl WaitReason {
    /// The wire word of the reason.
    pub fn as_str(self) -> &'static str {
        match self {
            WaitReason::Slot => "slot",
            WaitReason::Locked => "locked",
        }
    }
}

/// A Win32 logon failure as a plain code (`GetLastError` after `LogonUserW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogonError(pub u32);

/// What a logon error means for the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogonClass {
    /// 1385 / 1326: the account is unusable; quarantine it and never retry.
    Quarantine,
    /// 1909: wait without trying.
    Locked,
    /// Any other code: reported as it is, no policy attached.
    Other,
}

impl LogonError {
    pub fn class(self) -> LogonClass {
        match self.0 {
            ERROR_LOGON_TYPE_NOT_GRANTED | ERROR_LOGON_FAILURE => LogonClass::Quarantine,
            ERROR_ACCOUNT_LOCKED_OUT => LogonClass::Locked,
            _ => LogonClass::Other,
        }
    }
}

/// One unit <-> account binding as the allocator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub unit_id: String,
    pub account: String,
    pub quarantined: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The account or the unit is already bound (a concurrent allocation won).
    Conflict,
    Backend(String),
}

/// Where the bindings live.
#[async_trait]
pub trait UnitStore: Send + Sync {
    async fn binding(&self, unit_id: &str) -> Result<Option<Binding>, StoreError>;
    async fn all(&self) -> Result<Vec<Binding>, StoreError>;
    /// Binds the unit to the account; `Conflict` if the account is held by another unit.
    async fn bind(&self, unit_id: &str, account: &str) -> Result<(), StoreError>;
    async fn quarantine(&self, unit_id: &str) -> Result<(), StoreError>;
}

/// Production store: the `sandbox_units` repo.
pub struct SqliteUnitStore(pub SqlitePool);

fn backend(e: sqlx::Error) -> StoreError {
    StoreError::Backend(e.to_string())
}

fn binding_of(row: sandbox_units::UnitBinding) -> Binding {
    Binding {
        quarantined: row.state == sandbox_units::STATE_QUARANTINED,
        unit_id: row.unit_id,
        account: row.account,
    }
}

#[async_trait]
impl UnitStore for SqliteUnitStore {
    async fn binding(&self, unit_id: &str) -> Result<Option<Binding>, StoreError> {
        Ok(sandbox_units::lookup(&self.0, unit_id)
            .await
            .map_err(backend)?
            .map(binding_of))
    }

    async fn all(&self) -> Result<Vec<Binding>, StoreError> {
        Ok(sandbox_units::list(&self.0)
            .await
            .map_err(backend)?
            .into_iter()
            .map(binding_of)
            .collect())
    }

    async fn bind(&self, unit_id: &str, account: &str) -> Result<(), StoreError> {
        match sandbox_units::bind(&self.0, unit_id, account).await {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(d)) if d.is_unique_violation() => Err(StoreError::Conflict),
            Err(e) => Err(backend(e)),
        }
    }

    async fn quarantine(&self, unit_id: &str) -> Result<(), StoreError> {
        sandbox_units::mark_quarantined(&self.0, unit_id)
            .await
            .map(|_| ())
            .map_err(backend)
    }
}

/// Result of asking for an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allocation {
    Account(String),
    Wait(WaitReason),
    /// The unit's own account is quarantined; it is never retried and never replaced.
    Quarantined(String),
}

/// Result of a logon attempt through [`Accounts::logon`].
#[derive(Debug, PartialEq, Eq)]
pub enum LogonResult<T> {
    Done(T),
    Wait(WaitReason),
    Quarantined(String),
    /// A failure with no policy attached; the caller decides.
    Failed(LogonError),
}

/// The allocator: a pool size, a store and the in-memory lockout book.
pub struct Accounts<S> {
    store: S,
    size: usize,
    gate: tokio::sync::Mutex<()>,
    locked: std::sync::Mutex<HashMap<String, Instant>>,
}

impl<S: UnitStore> Accounts<S> {
    pub fn new(store: S, size: usize) -> Self {
        Self {
            store,
            size,
            gate: tokio::sync::Mutex::new(()),
            locked: Default::default(),
        }
    }

    /// The account of `unit_id`: its existing one, else the first free pool account. A unit
    /// keeps its account for its whole life, and a held or quarantined account is never given
    /// to another unit.
    pub async fn acquire(&self, unit_id: &str) -> Result<Allocation, StoreError> {
        let _one_at_a_time = self.gate.lock().await;
        if let Some(own) = self.store.binding(unit_id).await? {
            return Ok(if own.quarantined {
                Allocation::Quarantined(own.account)
            } else {
                Allocation::Account(own.account)
            });
        }
        let held: Vec<String> = self
            .store
            .all()
            .await?
            .into_iter()
            .map(|b| b.account)
            .collect();
        for account in pool_accounts(self.size) {
            if held.contains(&account) {
                continue;
            }
            match self.store.bind(unit_id, &account).await {
                Ok(()) => return Ok(Allocation::Account(account)),
                Err(StoreError::Conflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(Allocation::Wait(WaitReason::Slot))
    }

    /// Runs `attempt` (the real logon) as the unit's account, and applies the error policy:
    /// 1385/1326 quarantine the account for good, 1909 waits and the account is not tried again
    /// until [`LOCKOUT_WAIT`] has passed, anything else is returned as it is.
    pub async fn logon<T>(
        &self,
        unit_id: &str,
        now: Instant,
        attempt: impl FnOnce(&str) -> Result<T, LogonError>,
    ) -> Result<LogonResult<T>, StoreError> {
        let account = match self.acquire(unit_id).await? {
            Allocation::Account(a) => a,
            Allocation::Wait(why) => return Ok(LogonResult::Wait(why)),
            Allocation::Quarantined(a) => return Ok(LogonResult::Quarantined(a)),
        };
        if let Some(since) = self.locked.lock().unwrap().get(&account).copied()
            && now.saturating_duration_since(since) < LOCKOUT_WAIT
        {
            return Ok(LogonResult::Wait(WaitReason::Locked));
        }
        match attempt(&account) {
            Ok(v) => {
                self.locked.lock().unwrap().remove(&account);
                Ok(LogonResult::Done(v))
            }
            Err(e) => match e.class() {
                LogonClass::Quarantine => {
                    self.store.quarantine(unit_id).await?;
                    Ok(LogonResult::Quarantined(account))
                }
                LogonClass::Locked => {
                    self.locked.lock().unwrap().insert(account, now);
                    Ok(LogonResult::Wait(WaitReason::Locked))
                }
                LogonClass::Other => Ok(LogonResult::Failed(e)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeStore {
        rows: Mutex<Vec<Binding>>,
    }

    #[async_trait]
    impl UnitStore for FakeStore {
        async fn binding(&self, unit_id: &str) -> Result<Option<Binding>, StoreError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|b| b.unit_id == unit_id)
                .cloned())
        }
        async fn all(&self) -> Result<Vec<Binding>, StoreError> {
            Ok(self.rows.lock().unwrap().clone())
        }
        async fn bind(&self, unit_id: &str, account: &str) -> Result<(), StoreError> {
            let mut rows = self.rows.lock().unwrap();
            if rows
                .iter()
                .any(|b| b.account == account || b.unit_id == unit_id)
            {
                return Err(StoreError::Conflict);
            }
            rows.push(Binding {
                unit_id: unit_id.into(),
                account: account.into(),
                quarantined: false,
            });
            Ok(())
        }
        async fn quarantine(&self, unit_id: &str) -> Result<(), StoreError> {
            for b in self.rows.lock().unwrap().iter_mut() {
                if b.unit_id == unit_id {
                    b.quarantined = true;
                }
            }
            Ok(())
        }
    }

    fn pool(size: usize) -> Accounts<FakeStore> {
        Accounts::new(FakeStore::default(), size)
    }

    #[tokio::test]
    async fn a_unit_keeps_its_account_for_its_whole_life() {
        let accounts = pool(4);
        let first = accounts.acquire("u1").await.unwrap();
        assert_eq!(first, Allocation::Account(pool_account(1)));
        accounts.acquire("u2").await.unwrap();
        for _ in 0..3 {
            assert_eq!(accounts.acquire("u1").await.unwrap(), first);
        }
    }

    #[tokio::test]
    async fn two_live_units_never_share_an_account() {
        let accounts = pool(3);
        let mut seen = Vec::new();
        for unit in ["a", "b", "c"] {
            match accounts.acquire(unit).await.unwrap() {
                Allocation::Account(acct) => {
                    assert!(!seen.contains(&acct), "{acct} given twice");
                    seen.push(acct);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(seen.len(), 3);
    }

    #[tokio::test]
    async fn an_exhausted_pool_returns_wait_reason_slot() {
        let accounts = pool(2);
        accounts.acquire("a").await.unwrap();
        accounts.acquire("b").await.unwrap();
        let out = accounts.acquire("c").await.unwrap();
        assert_eq!(out, Allocation::Wait(WaitReason::Slot));
        assert_eq!(WaitReason::Slot.as_str(), "slot");
    }

    #[tokio::test]
    async fn error_1385_quarantines_and_never_retries() {
        let accounts = pool(2);
        let now = Instant::now();
        for code in [ERROR_LOGON_TYPE_NOT_GRANTED, ERROR_LOGON_FAILURE] {
            let accounts = pool(2);
            let out = accounts
                .logon("u", now, |_| Err::<(), _>(LogonError(code)))
                .await
                .unwrap();
            assert_eq!(out, LogonResult::Quarantined(pool_account(1)));
        }
        let first = accounts
            .logon("u", now, |_| Err::<(), _>(LogonError(1385)))
            .await
            .unwrap();
        assert_eq!(first, LogonResult::Quarantined(pool_account(1)));
        let mut tried = false;
        let again = accounts
            .logon("u", now, |_| {
                tried = true;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(again, LogonResult::Quarantined(pool_account(1)));
        assert!(!tried, "a quarantined account must never be tried again");
        // And it is not handed to another unit either.
        assert_eq!(
            accounts.acquire("other").await.unwrap(),
            Allocation::Account(pool_account(2))
        );
        assert_eq!(
            accounts.acquire("third").await.unwrap(),
            Allocation::Wait(WaitReason::Slot)
        );
    }

    #[tokio::test]
    async fn error_1909_waits_without_trying() {
        let accounts = pool(2);
        let now = Instant::now();
        let first = accounts
            .logon("u", now, |_| {
                Err::<(), _>(LogonError(ERROR_ACCOUNT_LOCKED_OUT))
            })
            .await
            .unwrap();
        assert_eq!(first, LogonResult::Wait(WaitReason::Locked));
        let mut tried = false;
        let again = accounts
            .logon("u", now + Duration::from_secs(60), |_| {
                tried = true;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(again, LogonResult::Wait(WaitReason::Locked));
        assert!(
            !tried,
            "a locked-out account must not be tried during the wait"
        );
        // The account is not quarantined: after the wait it is tried again.
        let later = accounts
            .logon("u", now + LOCKOUT_WAIT, |_| Ok(7))
            .await
            .unwrap();
        assert_eq!(later, LogonResult::Done(7));
    }

    #[tokio::test]
    async fn the_sqlite_store_serves_the_same_allocation() {
        let db = crate::testdb::fresh_shared_pool().await;
        let accounts = Accounts::new(SqliteUnitStore(db), 1);
        assert_eq!(
            accounts.acquire("a").await.unwrap(),
            Allocation::Account(pool_account(1))
        );
        assert_eq!(
            accounts.acquire("b").await.unwrap(),
            Allocation::Wait(WaitReason::Slot)
        );
    }
}
