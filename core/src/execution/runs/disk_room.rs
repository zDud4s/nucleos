//! The free-disk floor a project's volume must clear before another checkout is opened.

/// How little room may be left on a project's volume before this refuses to open another checkout.
/// Five gibibytes by default: a floor rather than a model of what a checkout costs (that is
/// per-project). `NUCLEOS_MIN_FREE_DISK_GB` overrides it and `0` switches it off.
pub(super) const MIN_FREE_DISK_GB: u64 = 5;

/// Whether the volume that would hold this project's worktrees is too full to open another one. A
/// **check** and not a reservation: it reads the volume each time. A reading that fails is not a
/// refusal, so an unanswerable probe does not stop all autonomous work.
pub(super) async fn no_room_on_disk(project_root: &std::path::Path) -> Option<String> {
    let floor = std::env::var("NUCLEOS_MIN_FREE_DISK_GB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(MIN_FREE_DISK_GB)
        .saturating_mul(1024 * 1024 * 1024);
    if floor == 0 {
        return None;
    }

    let root = project_root.to_path_buf();
    let available =
        tokio::task::spawn_blocking(move || crate::health::free_space_for_worktrees(&root))
            .await
            .ok()?
            .ok()?;

    (available < floor).then(|| {
        format!(
            "only {} MiB free where this project's worktrees live, and a new checkout needs at \
             least {} MiB",
            available / (1024 * 1024),
            floor / (1024 * 1024)
        )
    })
}
