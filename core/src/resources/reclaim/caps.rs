//! Size caps on top of retention: what a kind may occupy per site, per project and in all (7.5).
//!
//! A cap never widens what may be deleted. Eviction only takes sites the pass could already take
//! (due by retention, cleared by `rules::check`), oldest and biggest first, until the total is back
//! under the cap. A breach nothing eligible can fix is logged and recorded.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::rules::Verdict;
use super::{LIST_LIMIT, PassReport, Pending, order};
use crate::resources::config::ResourceConfig;
use crate::resources::kinds::{SiteKind, SiteState};
use crate::resources::ledger::{self, ActionRow, SiteFilter, SiteRow};
use crate::resources::owners::{self, OwnerMap};
use crate::resources::retention::OwnerState;

/// The most all branch cargo targets together may occupy.
const GLOBAL_CARGO_TARGET_CAP: u64 = 120 << 30;
/// Kinds whose breaches are only logged in F0: `gc_pass` keeps deleting run worktrees, and
/// `node_modules` is never deleted for its size.
const WARN_ONLY: [SiteKind; 2] = [SiteKind::WorktreeRun, SiteKind::NodeModules];
const BREACH_ACTION: &str = "cap_breach";
/// A breach that lasts is recorded again after this long, not on every pass.
const BREACH_REPEAT_SECS: i64 = 24 * 60 * 60;

/// Size ceilings in bytes. A kind absent from a map has no cap at that level.
#[derive(Clone, Debug, Default)]
pub struct CapTable {
    pub per_site: HashMap<SiteKind, u64>,
    pub per_project: HashMap<SiteKind, u64>,
    pub global: HashMap<SiteKind, u64>,
}

/// The F0 caps. No setting overrides them yet, so `_cfg` is where one will be read from.
pub fn cap_table(_cfg: &ResourceConfig) -> CapTable {
    let of = |kinds: &[SiteKind]| {
        kinds
            .iter()
            .filter_map(|kind| Some((*kind, kind.default_cap_bytes()?)))
            .collect()
    };
    CapTable {
        per_site: of(&[
            SiteKind::CargoTargetBranch,
            SiteKind::TargetInWorktree,
            SiteKind::NodeModules,
        ]),
        per_project: of(&[SiteKind::WorktreeBranch, SiteKind::WorktreeRun]),
        global: HashMap::from([(SiteKind::CargoTargetBranch, GLOBAL_CARGO_TARGET_CAP)]),
    }
}

/// What one site occupies, as far as the caps care.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteUsage {
    pub id: i64,
    pub kind: SiteKind,
    pub project: Option<String>,
    pub bytes: u64,
}

/// The sites a cap is summed over; declaration order is the order breaches are handled in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapScope {
    Site(i64),
    Project(Option<String>),
    Global,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapBreach {
    pub kind: SiteKind,
    pub scope: CapScope,
    pub bytes: u64,
    pub cap: u64,
}

impl CapBreach {
    fn covers(&self, site: &SiteRow) -> bool {
        site.kind == self.kind
            && match &self.scope {
                CapScope::Site(id) => site.id == *id,
                CapScope::Project(project) => site.project_id == *project,
                CapScope::Global => true,
            }
    }
}

/// Every cap the sites are above: single sites first, then project totals, then global totals.
pub fn over_cap(sites: &[SiteUsage], caps: &CapTable) -> Vec<CapBreach> {
    let mut breaches = Vec::new();
    let mut projects: HashMap<(SiteKind, Option<String>), u64> = HashMap::new();
    let mut kinds: HashMap<SiteKind, u64> = HashMap::new();
    for site in sites {
        if let Some(&cap) = caps.per_site.get(&site.kind)
            && site.bytes > cap
        {
            breaches.push(CapBreach {
                kind: site.kind,
                scope: CapScope::Site(site.id),
                bytes: site.bytes,
                cap,
            });
        }
        let project = projects
            .entry((site.kind, site.project.clone()))
            .or_default();
        *project = project.saturating_add(site.bytes);
        let kind = kinds.entry(site.kind).or_default();
        *kind = kind.saturating_add(site.bytes);
    }
    breaches.extend(projects.into_iter().filter_map(|((kind, project), bytes)| {
        let cap = *caps.per_project.get(&kind)?;
        (bytes > cap).then_some(CapBreach {
            kind,
            scope: CapScope::Project(project),
            bytes,
            cap,
        })
    }));
    breaches.extend(kinds.into_iter().filter_map(|(kind, bytes)| {
        let cap = *caps.global.get(&kind)?;
        (bytes > cap).then_some(CapBreach {
            kind,
            scope: CapScope::Global,
            bytes,
            cap,
        })
    }));
    breaches.sort_by(|a, b| (&a.scope, a.kind.as_str()).cmp(&(&b.scope, b.kind.as_str())));
    breaches
}

/// What `enforce_caps` did about one site or one breach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapAction {
    Evicted {
        path: PathBuf,
        bytes_freed: u64,
    },
    /// The dry-run form of `Evicted`: nothing was touched.
    WouldEvict {
        path: PathBuf,
        bytes: u64,
    },
    Failed {
        path: PathBuf,
        error: String,
    },
    /// Still over the cap with nothing eligible left; recorded as `cap_breach`.
    Breach(CapBreach),
    /// Over the cap, only logged: a warn-only kind, or one live site above its own cap.
    Warn(CapBreach),
}

fn bytes_of(site: &SiteRow) -> u64 {
    site.bytes_last.map_or(0, |b| u64::try_from(b).unwrap_or(0))
}

/// Every site still on disk of a kind that has a cap.
async fn capped_sites(pool: &SqlitePool, caps: &CapTable) -> sqlx::Result<Vec<SiteRow>> {
    let kinds: HashSet<SiteKind> = caps
        .per_site
        .keys()
        .chain(caps.per_project.keys())
        .chain(caps.global.keys())
        .copied()
        .collect();
    let mut sites = Vec::new();
    for kind in kinds {
        let filter = SiteFilter {
            kind: Some(kind),
            ..SiteFilter::default()
        };
        let rows = ledger::list(pool, &filter, LIST_LIMIT).await?;
        sites.extend(rows.into_iter().filter(|row| row.state != SiteState::Gone));
    }
    Ok(sites)
}

/// Brings every capped kind back under its cap as far as retention and the safety rules allow.
/// `bytes_last` is what is counted. With `dry_run` nothing is deleted or recorded.
pub async fn enforce_caps(
    pool: &SqlitePool,
    cfg: &ResourceConfig,
    caps: &CapTable,
    dev_home: &Path,
    now: i64,
    dry_run: bool,
) -> sqlx::Result<Vec<CapAction>> {
    let sites = capped_sites(pool, caps).await?;
    let usage: Vec<SiteUsage> = sites
        .iter()
        .map(|site| SiteUsage {
            id: site.id,
            kind: site.kind,
            project: site.project_id.clone(),
            bytes: bytes_of(site),
        })
        .collect();
    let breaches = over_cap(&usage, caps);
    let mut actions = Vec::new();
    if breaches.is_empty() {
        return Ok(actions);
    }
    let owners = owners::load_branch_owners(pool, now).await?;
    // A site can sit under several caps: one gone stops counting, one held is not judged twice.
    let mut gone = HashSet::new();
    let mut held = HashSet::new();
    for mut breach in breaches {
        let scope: Vec<&SiteRow> = sites
            .iter()
            .filter(|site| !gone.contains(&site.id) && breach.covers(site))
            .collect();
        breach.bytes = scope
            .iter()
            .fold(0, |total: u64, site| total.saturating_add(bytes_of(site)));
        if breach.bytes <= breach.cap {
            continue;
        }
        if !WARN_ONLY.contains(&breach.kind) {
            let mut due = Vec::new();
            for site in &scope {
                if site.state == SiteState::Reclaiming || held.contains(&site.id) {
                    continue;
                }
                let site = (*site).clone();
                if let Some(pending) =
                    super::evaluate_site(pool, &owners, site, now, dry_run).await?
                {
                    due.push(pending);
                }
            }
            let candidates = due.iter().map(|p| super::candidate_of(p, now)).collect();
            for candidate in order::order(candidates) {
                if breach.bytes <= breach.cap {
                    break;
                }
                let Some(pending) = due.iter().find(|p| p.site.id == candidate.id) else {
                    continue;
                };
                let action = evict(pool, cfg, dev_home, pending, now, dry_run).await?;
                let taken = matches!(
                    action,
                    Some(CapAction::Evicted { .. } | CapAction::WouldEvict { .. })
                );
                // A path that was already missing stops counting too.
                let missing = std::fs::symlink_metadata(&pending.site.path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                if taken || missing {
                    gone.insert(candidate.id);
                    breach.bytes = breach.bytes.saturating_sub(candidate.bytes);
                } else {
                    held.insert(candidate.id);
                }
                actions.extend(action);
            }
        }
        if breach.bytes > breach.cap {
            actions.push(report_breach(pool, &owners, &scope, breach, now, dry_run).await?);
        }
    }
    Ok(actions)
}

/// Takes one due site through the pass's own path; `None` when the safety rules held it.
async fn evict(
    pool: &SqlitePool,
    cfg: &ResourceConfig,
    dev_home: &Path,
    pending: &Pending,
    now: i64,
    dry_run: bool,
) -> sqlx::Result<Option<CapAction>> {
    let path = PathBuf::from(&pending.site.path);
    if dry_run {
        let verdict = super::verdict_of(cfg, dev_home, pending, now).await;
        return Ok(
            (verdict == Verdict::Delete).then_some(CapAction::WouldEvict {
                path,
                bytes: pending.bytes,
            }),
        );
    }
    let mut report = PassReport::default();
    super::reclaim_one(pool, cfg, dev_home, pending, now, &mut report).await?;
    if let Some((path, error)) = report.failed.pop() {
        return Ok(Some(CapAction::Failed { path, error }));
    }
    Ok(report.deleted.pop().map(|path| CapAction::Evicted {
        path,
        bytes_freed: report.bytes_freed,
    }))
}

/// The instant a breach of this target was last recorded.
async fn last_breach_at(pool: &SqlitePool, target: &str) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar("SELECT MAX(at) FROM resource_actions WHERE action = ?1 AND target = ?2")
        .bind(BREACH_ACTION)
        .bind(target)
        .fetch_one(pool)
        .await
}

/// Logs a breach that stays and, unless it is warn-only, records it.
async fn report_breach(
    pool: &SqlitePool,
    owners: &OwnerMap,
    scope: &[&SiteRow],
    breach: CapBreach,
    now: i64,
    dry_run: bool,
) -> sqlx::Result<CapAction> {
    let kind = breach.kind.as_str();
    let (target, project_id, live_site) = match &breach.scope {
        CapScope::Site(_) => match scope.first() {
            Some(site) => {
                let (owner, _) = super::owner_of(pool, owners, site).await?;
                (
                    site.path.clone(),
                    site.project_id.clone(),
                    owner == OwnerState::Live,
                )
            }
            None => (kind.to_owned(), None, false),
        },
        CapScope::Project(project) => (
            format!("{kind}:project:{}", project.as_deref().unwrap_or("-")),
            project.clone(),
            false,
        ),
        CapScope::Global => (format!("{kind}:global"), None, false),
    };
    if live_site || WARN_ONLY.contains(&breach.kind) {
        tracing::warn!(%target, bytes = breach.bytes, cap = breach.cap, "resources: over cap");
        return Ok(CapAction::Warn(breach));
    }
    let recorded = last_breach_at(pool, &target).await?;
    let fresh = recorded.is_some_and(|at| now.saturating_sub(at) < BREACH_REPEAT_SECS);
    if !dry_run && !fresh {
        tracing::warn!(
            %target,
            bytes = breach.bytes,
            cap = breach.cap,
            "resources: over cap with nothing eligible to reclaim"
        );
        ledger::record_action(
            pool,
            &ActionRow {
                at: now,
                resource: "disk".to_owned(),
                action: BREACH_ACTION.to_owned(),
                target: Some(target),
                project_id,
                permission: Some("retention".to_owned()),
                outcome: Some("breach".to_owned()),
                reason: Some(format!(
                    "{} bytes over a cap of {}",
                    breach.bytes, breach.cap
                )),
                ..ActionRow::default()
            },
        )
        .await?;
    }
    Ok(CapAction::Breach(breach))
}
