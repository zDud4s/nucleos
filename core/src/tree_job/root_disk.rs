//! What the root start does with a refusal the disk alone caused.
//!
//! The root branch is a code layer, so it is charged the seed cost against the free disk like any
//! branch (`budget::check_admission`). A refusal of that kind is the one a freed disk undoes by
//! itself, so it only defers the start (spec A5, criterion 20: low disk defers, never parks): the
//! sweep retries it with the watchdog's backoff for as long as it takes, and the owner is never
//! asked nor the root parked for it. A cap refusal (`max_live_branches_global`, `max_live_vip`, ...:
//! no slot is free) is deferred the same way: the root stays `root_pending` with its reason and
//! starts when a slot opens (spec A2, criterion 20). Another error keeps the generic allowance of
//! tries.

/// Refused starts of a root, for a disk refusal, before the owner is asked: never.
pub(super) const DISK_START_CAP: u64 = u64::MAX;

/// The figures in a disk refusal (`budget::check_admission`'s reason), in GB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DiskRefusal {
    pub free_gb: f64,
    pub cost_gb: f64,
    pub floor_gb: f64,
}

impl DiskRefusal {
    /// The free disk the start needs to be admitted: its cost on top of the floor.
    pub(super) fn needed_gb(&self) -> f64 {
        self.cost_gb + self.floor_gb
    }
}

/// Reads a disk refusal out of a start's error text, which holds
/// `disk: <free> GB free minus <cost> GB cost is below the <floor> GB floor`. `None` for any other
/// error.
pub(super) fn parse_disk_refusal(error: &str) -> Option<DiskRefusal> {
    let rest = &error[error.find("disk: ")? + "disk: ".len()..];
    let (free, rest) = rest.split_once(" GB free minus ")?;
    let (cost, rest) = rest.split_once(" GB cost is below the ")?;
    let (floor, _) = rest.split_once(" GB floor")?;
    Some(DiskRefusal {
        free_gb: free.trim().parse().ok()?,
        cost_gb: cost.trim().parse().ok()?,
        floor_gb: floor.trim().parse().ok()?,
    })
}

/// Whether a start's error text is an admission refusal of any kind (`the branch is not admitted:
/// <reasons>`: a live-leaf cap, held finishers, no free unit, the disk). The live path types this
/// (`root::StartFailure::wait`, from `OpenError::NotAdmitted`); this reads the text only for a
/// record that was already flattened to a string (one written before the typed `wait` mark).
pub(super) fn is_admission_refusal(error: &str) -> bool {
    error.contains("not admitted: ")
}

/// Whether a start step failed only because the database was busy (`storage::is_busy`: SQLite
/// code 5 or a pool timeout). The lock frees by itself, so it is a wait like an admission refusal,
/// decided on the typed error and never on its text.
pub(super) fn is_busy_open(error: &super::open::OpenError) -> bool {
    use super::open::OpenError;
    match error {
        OpenError::Db(error) => crate::storage::is_busy(error),
        OpenError::Store(error) => is_busy_store(error),
        _ => false,
    }
}

/// [`is_busy_open`] for a job-store error.
pub(super) fn is_busy_store(error: &super::store::StoreError) -> bool {
    matches!(error, super::store::StoreError::Db(error) if crate::storage::is_busy(error))
}

/// [`is_busy_open`] for a launch error.
pub(super) fn is_busy_run(error: &super::node_run::NodeRunError) -> bool {
    use super::node_run::NodeRunError;
    match error {
        NodeRunError::Db(error) => crate::storage::is_busy(error),
        NodeRunError::Store(error) => is_busy_store(error),
        _ => false,
    }
}

/// Failed starts allowed before the owner is asked, for this last error.
pub(super) fn start_cap(error: &str, default_cap: u64) -> u64 {
    // A spawn that Windows refuses (`os error 206`/`267`) fails the same way on every try: ask at
    // the first failure instead of repeating it every sweep.
    if super::retry::is_permanent_spawn_error(error) {
        1
    } else if parse_disk_refusal(error).is_some() || is_admission_refusal(error) {
        // Deferred, not capped: the disk frees, or a slot opens, by itself and the start goes on.
        DISK_START_CAP
    } else {
        default_cap
    }
}

/// The question put to the owner past the cap.
pub(super) fn question(job_id: &str, attempts: u64, error: &str) -> String {
    match parse_disk_refusal(error) {
        Some(refusal) => format!(
            "The root of tree job {job_id} did not start after {attempts} tries: the disk is too \
             full. It has {:.1} GB free and the start needs {:.1} GB free ({:.1} GB for the branch \
             plus the {:.1} GB floor), so free about {:.1} GB and answer to try again, or say how \
             the job should go on.",
            refusal.free_gb,
            refusal.needed_gb(),
            refusal.cost_gb,
            refusal.floor_gb,
            (refusal.needed_gb() - refusal.free_gb).max(0.0),
        ),
        None => format!(
            "The root of tree job {job_id} did not start after {attempts} tries (last error: \
             {error}). Fix the cause and answer to try again, or say how the job should go on."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFUSAL: &str = "the branch is not admitted: disk: 14.8 GB free minus 8.0 GB cost is \
                           below the 15.0 GB floor";

    #[test]
    fn a_disk_refusal_is_read_with_its_three_figures() {
        let refusal = parse_disk_refusal(REFUSAL).expect("a disk refusal");
        assert_eq!(
            refusal,
            DiskRefusal {
                free_gb: 14.8,
                cost_gb: 8.0,
                floor_gb: 15.0
            }
        );
        assert_eq!(refusal.needed_gb(), 23.0);
    }

    #[test]
    fn another_error_is_not_a_disk_refusal() {
        assert_eq!(parse_disk_refusal("no such repository"), None);
        assert_eq!(parse_disk_refusal("disk: lots"), None);
    }

    #[test]
    fn a_disk_refusal_defers_and_never_asks_the_owner() {
        for default_cap in [1, 5] {
            assert_eq!(start_cap(REFUSAL, default_cap), u64::MAX, "never exhausted");
        }
        assert_eq!(start_cap("no such repository", 5), 5);
    }

    #[test]
    fn an_admission_refusal_never_asks_the_owner() {
        let texts = [
            "the branch is not admitted: max_live_branches_global: 9 leaves are live in the \
             project, the limit is 8",
            "the branch is not admitted: max_live_vip: 9 leaves are live in the project, the \
             limit is 8",
            "the branch is not admitted: a conflict resolution is waiting for a slot; new \
             branches wait",
            "the branch is not admitted: no free slot: all 8 admission units are held",
            "the branch is not admitted: disk: 1.0 GB free minus 8.0 GB cost is below the 15.0 GB \
             floor; max_live_branches: 4 branches are live, the limit is 4",
        ];
        for text in texts {
            assert!(is_admission_refusal(text), "{text}");
            for default_cap in [1, 5] {
                assert_eq!(start_cap(text, default_cap), DISK_START_CAP, "{text}");
            }
        }
    }

    #[test]
    fn another_error_keeps_the_default_cap() {
        assert!(!is_admission_refusal("max_live_vip: 9 leaves are live"));
        assert_eq!(start_cap("git failed: not a repository", 5), 5);
        assert_eq!(
            start_cap("the branch is not admitted: units 8/8", 5),
            DISK_START_CAP,
            "any admission refusal is a wait"
        );
    }

    #[test]
    fn a_permanent_spawn_error_asks_the_owner_at_the_first_failure() {
        let long = "failed to spawn claude: The filename or extension is too long. (os error 206)";
        let bad_dir = "failed to spawn claude: The directory name is invalid. (os error 267)";
        assert_eq!(start_cap(long, 5), 1);
        assert_eq!(start_cap(bad_dir, 5), 1);
        assert_eq!(start_cap("failed to spawn claude: busy", 5), 5);
    }

    #[test]
    fn the_question_for_a_disk_refusal_says_how_much_disk_is_needed() {
        let text = question("job-1", 2, REFUSAL);
        assert!(text.contains("23.0 GB free"), "{text}");
        assert!(text.contains("free about 8.2 GB"), "{text}");
        assert!(text.contains("job-1"));
    }

    #[test]
    fn the_question_for_another_error_names_the_error() {
        let text = question("job-1", 5, "no such repository");
        assert!(text.contains("last error: no such repository"), "{text}");
    }

    #[test]
    fn a_busy_database_is_a_wait_and_another_error_is_not() {
        use super::super::open::OpenError;
        use super::super::store::StoreError;
        assert!(is_busy_open(&OpenError::Db(sqlx::Error::PoolTimedOut)));
        assert!(is_busy_open(&OpenError::Store(StoreError::Db(
            sqlx::Error::PoolTimedOut
        ))));
        assert!(is_busy_store(&StoreError::Db(sqlx::Error::PoolTimedOut)));
        assert!(is_busy_run(&super::super::node_run::NodeRunError::Db(
            sqlx::Error::PoolTimedOut
        )));
        assert!(!is_busy_open(&OpenError::Db(sqlx::Error::RowNotFound)));
        assert!(!is_busy_open(&OpenError::Git("database is locked".into())));
    }
}
