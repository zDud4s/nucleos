//! The free-space floor a project's volume must have before another checkout is opened on it.

/// How little room may be left on a project's volume before this refuses to open another checkout.
///
/// Five gibibytes by default, and the number is a floor rather than a model of what a checkout
/// costs. A model would have to know the project: this repository's `target/` runs to fifteen
/// gigabytes and a Go project's build cache is a rounding error, and the daemon has no honest way to
/// tell before building. What a floor says is narrower and true — below this, the machine is nearly
/// full and starting another build is how it fills.
///
/// `NUCLEOS_MIN_FREE_DISK_GB` overrides it, and `0` switches it off for somebody who knows their
/// volume better than this does.
const MIN_FREE_DISK_GB: u64 = 5;

/// Whether the volume that would hold this project's worktrees is too full to open another one.
///
/// A **check** and not a reservation, which is the whole of the design. A reservation needs a number
/// for what a checkout will cost, that number is per-project and unknowable in advance, and a model
/// carrying it would age on its own — measured once against one repository and then quietly wrong.
/// This reads the volume each time and answers about now.
///
/// A reading that fails is not a refusal. The primitive is a platform call against an already
/// mounted volume; when it cannot answer, refusing would stop all autonomous work on a machine whose
/// disk is probably fine, and the health probe already reports the same fact where somebody can see
/// it.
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
