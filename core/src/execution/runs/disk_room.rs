//! The free-disk floor a project's volume must clear before another checkout is opened.

use crate::resources::config::ResourceConfig;

/// How little room may be left on a project's volume before this refuses to open another checkout,
/// in bytes. It is the resource config's `run_floor_gb` (five gibibytes by default: a floor rather
/// than a model of what a checkout costs). `NUCLEOS_MIN_FREE_DISK_GB` overrides it and `0` switches
/// it off. Read on every call, so a changed environment takes effect at the next check.
fn floor_bytes() -> u64 {
    ResourceConfig::from_env().run_floor_bytes()
}

/// Whether the volume that would hold this project's worktrees is too full to open another one. A
/// **check** and not a reservation: it reads the volume each time. A reading that fails is not a
/// refusal, so an unanswerable probe does not stop all autonomous work.
pub(super) async fn no_room_on_disk(project_root: &std::path::Path) -> Option<String> {
    let floor = floor_bytes();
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

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const VAR: &str = "NUCLEOS_MIN_FREE_DISK_GB";

    /// Sets (or clears) the floor variable and puts back what stood before when dropped. Hold it
    /// under `test_env_lock`, which every test touching this variable takes.
    struct FloorEnv(Option<std::ffi::OsString>);

    impl FloorEnv {
        fn set(value: Option<&str>) -> Self {
            let previous = std::env::var_os(VAR);
            unsafe {
                match value {
                    Some(value) => std::env::set_var(VAR, value),
                    None => std::env::remove_var(VAR),
                }
            }
            Self(previous)
        }
    }

    impl Drop for FloorEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var(VAR, value),
                    None => std::env::remove_var(VAR),
                }
            }
        }
    }

    #[test]
    fn floor_comes_from_resource_config_default_5_gb() {
        let _lock = crate::execution::worktree::test_env_lock();
        let _env = FloorEnv::set(None);
        assert_eq!(floor_bytes(), ResourceConfig::defaults().run_floor_bytes());
        assert_eq!(floor_bytes(), 5 * GIB);
    }

    /// Synchronous on purpose: the env lock must cover the check, and a std `MutexGuard` held
    /// across an `.await` in an async test is refused by clippy (`await_holding_lock`).
    #[test]
    fn env_zero_disables_the_floor() {
        let _lock = crate::execution::worktree::test_env_lock();
        let _env = FloorEnv::set(Some("0"));
        assert_eq!(floor_bytes(), 0);
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        assert_eq!(runtime.block_on(no_room_on_disk(dir.path())), None);
    }

    #[test]
    fn env_override_wins() {
        let _lock = crate::execution::worktree::test_env_lock();
        let _env = FloorEnv::set(Some("7"));
        assert_eq!(floor_bytes(), 7 * GIB);
    }
}
