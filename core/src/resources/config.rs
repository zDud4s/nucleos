//! Resource manager settings: spec defaults, environment overrides and the F0 and F1 flags.

use std::time::Duration;

const GIB: u64 = 1 << 30;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResourceConfig {
    /// Governs distribution and pressure actions only; it gates none of the flags below.
    pub enabled: bool,
    pub ledger: bool,
    pub retention: bool,
    pub caches_relocate: bool,
    /// Probes, time series and their routes (F1); independent of `enabled` and `ledger`.
    pub telemetry: bool,
    pub run_floor_gb: u64,
    pub floor_gb: u64,
    pub reclaim_min_age: Duration,
    pub pool_target_disk_gb: u64,
    pub pool_slot_cap_gb: u64,
    pub sccache_cap_gb: u64,
    pub worktree_run_retention: Duration,
}

impl ResourceConfig {
    pub fn defaults() -> Self {
        Self {
            enabled: false,
            ledger: true,
            retention: true,
            caches_relocate: true,
            telemetry: true,
            run_floor_gb: 5,
            floor_gb: 15,
            reclaim_min_age: Duration::from_secs(10 * 60),
            pool_target_disk_gb: 60,
            pool_slot_cap_gb: 30,
            sccache_cap_gb: 20,
            worktree_run_retention: Duration::from_secs(72 * 60 * 60),
        }
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// `from_env` over any variable source, so tests never mutate the process environment.
    fn from_lookup(var: impl Fn(&str) -> Option<String>) -> Self {
        let mut cfg = Self::defaults();
        let number = |name: &str| var(name).and_then(|v| v.trim().parse::<u64>().ok());
        let on = |name: &str| var(name).is_none_or(|v| v.trim() != "0");
        if let Some(gb) = number("NUCLEOS_MIN_FREE_DISK_GB") {
            cfg.run_floor_gb = gb;
        }
        if let Some(hours) = number("NUCLEOS_WORKTREE_RETENTION_HOURS") {
            cfg.worktree_run_retention = Duration::from_secs(hours.saturating_mul(60 * 60));
        }
        cfg.ledger = on("NUCLEOS_RESOURCES_LEDGER");
        cfg.retention = on("NUCLEOS_RESOURCES_RETENTION");
        cfg.caches_relocate = on("NUCLEOS_RESOURCES_CACHES_RELOCATE");
        cfg.telemetry = on("NUCLEOS_RESOURCES_TELEMETRY");
        cfg
    }

    pub fn ledger_on(&self) -> bool {
        self.ledger
    }

    pub fn retention_on(&self) -> bool {
        self.retention
    }

    pub fn relocate_on(&self) -> bool {
        self.caches_relocate
    }

    pub fn telemetry_on(&self) -> bool {
        self.telemetry
    }

    /// Free bytes a volume must keep before a run starts; zero means no floor.
    pub fn run_floor_bytes(&self) -> u64 {
        self.run_floor_gb.saturating_mul(GIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let cfg = ResourceConfig::defaults();
        assert!(!cfg.enabled);
        assert_eq!(cfg.floor_gb, 15);
        assert_eq!(cfg.run_floor_gb, 5);
        assert_eq!(cfg.reclaim_min_age, Duration::from_secs(600));
        assert_eq!(cfg.pool_target_disk_gb, 60);
        assert_eq!(cfg.pool_slot_cap_gb, 30);
        assert_eq!(cfg.sccache_cap_gb, 20);
        assert_eq!(cfg.worktree_run_retention, Duration::from_secs(72 * 3600));
    }

    #[test]
    fn disabling_enabled_leaves_ledger_retention_relocation_on() {
        let cfg = ResourceConfig {
            enabled: false,
            ..ResourceConfig::defaults()
        };
        assert!(cfg.ledger_on() && cfg.retention_on() && cfg.relocate_on());
    }

    #[test]
    fn telemetry_is_on_by_default_and_needs_neither_enabled_nor_ledger() {
        assert!(ResourceConfig::defaults().telemetry_on());
        let cfg = ResourceConfig::from_lookup(|name| {
            (name == "NUCLEOS_RESOURCES_LEDGER").then(|| "0".to_string())
        });
        assert!(!cfg.enabled && !cfg.ledger_on() && cfg.telemetry_on());
    }

    #[test]
    fn env_zero_turns_only_telemetry_off() {
        let cfg = ResourceConfig::from_lookup(|name| {
            (name == "NUCLEOS_RESOURCES_TELEMETRY").then(|| "0".to_string())
        });
        assert!(!cfg.telemetry_on());
        assert!(cfg.ledger_on() && cfg.retention_on() && cfg.relocate_on());
    }

    #[test]
    fn env_zero_disables_run_floor() {
        let cfg = ResourceConfig::from_lookup(|name| {
            (name == "NUCLEOS_MIN_FREE_DISK_GB").then(|| "0".to_string())
        });
        assert_eq!(cfg.run_floor_bytes(), 0);
        assert!(cfg.ledger_on() && cfg.retention_on() && cfg.relocate_on());
    }
}
