//! The `machine` filter of `devtime/findings`. Individual findings are not replicated (only the
//! per-day counts in `$.day_rows.findings` are), so a list for another machine has no items.

use sqlx::SqlitePool;

/// Whether `machine` names a machine other than this one. `None`, a blank id and this machine's own
/// id are no filter, as in `devtime_overview`.
pub(super) async fn is_foreign(pool: &SqlitePool, machine: Option<&str>) -> sqlx::Result<bool> {
    let Some(machine) = machine.map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(false);
    };
    let own = crate::machine_id::get_or_create(pool).await?;
    Ok(machine != own)
}
