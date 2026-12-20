//! Says which red steps a resolution's gate excused because its merge parents were already red.
//!
//! `inherited::judged_excused` turns a red gate into a pass when every failing step is also failing on the
//! parents, and only logs it. The resolution's `verify_runs` row keeps the raw red output, so a reader
//! of the run record sees a failed gate next to a landed merge with no explanation. This wraps
//! `judged`: it captures the raw outcome of the gate and, when the verdict flips to a pass, records
//! why in the gate's own words (the tree gate's `pre-existing:` wording) in the log with the
//! run id.

use std::sync::{Arc, Mutex};

use super::gate_retry::{GateRequest, GateRunner};
use crate::gate::GateOutcome;

/// The sentence for steps that were red on the parents and so were not blamed on the resolution.
pub(super) fn inherited_note(run_id: i64, steps: &[String]) -> Option<String> {
    if steps.is_empty() {
        return None;
    }
    Some(format!(
        "run {run_id}: pre-existing: red on the merge parents ({}) and not caused by the resolution",
        steps.join(", ")
    ))
}

/// `judged` plus the record of what it excused (also marked in `excused`, so the land can ask for a
/// green gate at the head). The outcome is exactly `judged`'s.
pub(super) async fn judged_recorded(
    runner: GateRunner,
    request: GateRequest,
    excused: super::excused_land::Excused,
) -> GateOutcome {
    let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let spy: GateRunner = {
        let seen = Arc::clone(&seen);
        Arc::new(move |request| {
            let inner = runner(request);
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                let outcome = inner.await;
                if let GateOutcome::Failed { output, .. } = &outcome
                    && let Ok(mut slot) = seen.lock()
                {
                    *slot = Some(output.clone());
                }
                outcome
            })
        })
    };
    let run_id = request.run_id;
    let (outcome, was_excused) = super::inherited::judged_excused(spy, request).await;
    if was_excused {
        excused.mark(run_id);
    }
    if was_excused && matches!(outcome, GateOutcome::Passed) {
        let raw = seen.lock().ok().and_then(|slot| slot.clone());
        let steps: Vec<String> = raw
            .as_deref()
            .and_then(super::inherited::failing_steps)
            .map(|set| set.into_iter().collect())
            .unwrap_or_default();
        if let Some(note) = inherited_note(run_id, &steps) {
            tracing::warn!(run_id, "{note}");
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_names_every_inherited_step() {
        let steps = vec!["shell: test".to_owned(), "core: test".to_owned()];
        let note = inherited_note(7, &steps).expect("note");
        assert!(note.contains("run 7"));
        assert!(note.contains("shell: test, core: test"));
        assert!(note.contains("pre-existing"));
    }

    #[test]
    fn no_steps_means_nothing_to_record() {
        assert_eq!(inherited_note(7, &[]), None);
    }
}
