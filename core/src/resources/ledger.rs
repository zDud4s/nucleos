//! The write-site ledger in `nucleos.db`: rows, filters and the queries over them.

use crate::resources::kinds::{Retention, SiteKind, SiteState};

/// One `write_sites` row. Times are Unix seconds.
#[derive(Clone, PartialEq, Debug, serde::Serialize)]
pub struct SiteRow {
    pub id: i64,
    pub kind: SiteKind,
    pub path: String,
    pub volume: String,
    pub project_id: Option<String>,
    pub owner_kind: String,
    pub owner_id: Option<String>,
    pub created_at: i64,
    pub created_by: String,
    pub state: SiteState,
    pub last_used_at: Option<i64>,
    pub bytes_last: Option<i64>,
    pub bytes_peak: Option<i64>,
    pub sized_at: Option<i64>,
    pub cap_bytes: Option<i64>,
    pub retention: Retention,
    pub reclaim_at: Option<i64>,
    pub pinned: bool,
    pub held_reason: Option<String>,
}

/// Which rows a listing returns; `None` matches everything.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct SiteFilter {
    pub kind: Option<SiteKind>,
    pub project: Option<String>,
    pub state: Option<SiteState>,
}
