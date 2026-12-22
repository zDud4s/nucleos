//! The tip gate beside an open red (`side_gate`): a tip that lands while a red is investigated is
//! gated and, when green, published, without waiting for the bisect and without being taken back
//! by it.

use super::tests::{
    GATE_ON, REVERT_OFF, commit_file, count, fixture, incident, red_until_probe, step_of,
    tick_until,
};
use super::*;

/// The gate slots a project holds right now: the tip gate and the investigation's probe.
async fn held(f: &super::tests::Fixture) -> (State, usize) {
    let state = verify_postgate::load(&f.pool, "alpha")
        .await
        .unwrap()
        .unwrap();
    let slots = usize::from(state.running_sha.is_some()) + usize::from(state.probe_sha.is_some());
    (state, slots)
}

#[tokio::test]
async fn a_tip_that_lands_during_a_red_is_gated_beside_the_investigation() {
    let f = fixture(Some(GATE_ON)).await;
    // A red on the current tip, waiting for its recheck. No executor: nothing finishes.
    assert!(
        verify_postgate::start(&f.pool, "alpha", "main", &f.tip, None)
            .await
            .unwrap()
    );
    assert!(
        verify_postgate::finish_red(&f.pool, "alpha", &f.tip, &["gate_command".to_owned()])
            .await
            .unwrap()
    );
    let step = step_of(&f).await.expect("a pass for alpha");
    assert!(
        matches!(&step, Step::Recheck { sha, .. } if *sha == f.tip),
        "the red is rechecked at its own sha: {step:?}"
    );
    assert_eq!(count(&f.pool, "verify_requests").await, 1);

    // A merge lands meanwhile: its gate starts now, beside the recheck.
    let newer = commit_file(&f.root, "b.txt", "b\n", "newer");
    let step = step_of(&f).await.expect("a pass for alpha");
    assert!(
        matches!(&step, Step::Started { sha, .. } if *sha == newer),
        "the new tip is gated while the red is open: {step:?}"
    );
    let (state, slots) = held(&f).await;
    assert_eq!(state.running_sha.as_deref(), Some(newer.as_str()));
    assert_eq!(state.red_sha.as_deref(), Some(f.tip.as_str()));
    assert!(state.red_phase.is_some(), "the investigation goes on");
    assert_eq!(slots, 2, "the investigation and one tip gate");
    assert_eq!(count(&f.pool, "verify_requests").await, 2);

    // Further ticks start nothing more, however many tips land.
    commit_file(&f.root, "c.txt", "c\n", "newest");
    for _ in 0..3 {
        let step = step_of(&f).await.expect("a pass for alpha");
        assert!(
            !matches!(step, Step::Started { .. }),
            "no third gate while two are held: {step:?}"
        );
        let (state, slots) = held(&f).await;
        assert!(slots <= 2);
        assert_eq!(state.running_sha.as_deref(), Some(newer.as_str()));
    }
    assert_eq!(count(&f.pool, "verify_requests").await, 2);
}

#[tokio::test]
async fn a_held_tip_gate_leaves_the_tick_to_the_red_investigation() {
    let f = fixture(Some(
        "gate_command: \"git --version\"\ngate_after_land: true\n\
         postgate_min_interval_mins: 120\n",
    ))
    .await;
    assert!(
        verify_postgate::start(&f.pool, "alpha", "main", &f.tip, None)
            .await
            .unwrap()
    );
    assert!(
        verify_postgate::finish_red(&f.pool, "alpha", &f.tip, &["gate_command".to_owned()])
            .await
            .unwrap()
    );
    // A newer tip needs a gate, but the interval since the last start holds it back.
    commit_file(&f.root, "b.txt", "b\n", "newer");
    let step = step_of(&f).await.expect("a pass for alpha");
    assert!(
        matches!(&step, Step::Recheck { sha, .. } if *sha == f.tip),
        "the hold must not starve the red investigation: {step:?}"
    );
    let (state, _) = held(&f).await;
    assert_eq!(state.running_sha, None, "no tip gate started");
}

#[tokio::test]
async fn the_tip_gate_never_adds_a_second_unit_to_the_investigation() {
    let f = fixture(Some(GATE_ON)).await;
    assert!(
        verify_postgate::start(&f.pool, "alpha", "main", &f.tip, None)
            .await
            .unwrap()
    );
    assert!(
        verify_postgate::finish_red(&f.pool, "alpha", &f.tip, &["gate_command".to_owned()])
            .await
            .unwrap()
    );
    let newer = commit_file(&f.root, "b.txt", "b\n", "newer");
    assert!(
        verify_postgate::start_beside_red(&f.pool, "alpha", "main", &newer)
            .await
            .unwrap()
    );
    assert!(
        !verify_postgate::start_beside_red(&f.pool, "alpha", "main", &f.tip)
            .await
            .unwrap(),
        "the gate slot is taken: a second tip gate is refused"
    );
    assert!(
        !verify_postgate::start(&f.pool, "alpha", "main", &f.tip, None)
            .await
            .unwrap(),
        "a batch gate still waits for the red"
    );
}

#[tokio::test]
async fn a_green_beside_the_red_is_published_and_the_bisect_still_names_the_culprit() {
    let f = fixture(Some(REVERT_OFF)).await;
    let (c3, c4) = red_until_probe(&f).await;
    let state = verify_postgate::load(&f.pool, "alpha")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.red_sha.as_deref(), Some(c4.as_str()));

    // The fix lands while the bisect is still going.
    let c5 = commit_file(&f.root, "a.txt", "good\n", "c5 fixes the gate");
    let mut gated_during_the_bisect = false;
    let mut green_seen = false;
    // `Verdict` is not `Clone`: keep the culprit it names, which is all this test reads.
    let mut reported: Option<Option<String>> = None;
    let mut patience =
        crate::testdb::Patience::new(Duration::from_secs(30), Duration::from_secs(300));
    while reported.is_none() {
        let step = step_of(&f).await.expect("a pass for alpha");
        let (state, slots) = held(&f).await;
        assert!(
            slots <= 2,
            "never more than the investigation plus one tip gate: {state:?}"
        );
        match &step {
            Step::Started { sha, .. } if *sha == c5 => {
                assert!(
                    state.red_phase.is_some() && reported.is_none(),
                    "c5 is gated before the bisect has finished"
                );
                gated_during_the_bisect = true;
            }
            Step::Green(sha) if *sha == c5 => {
                green_seen = true;
                assert_eq!(state.last_green_sha.as_deref(), Some(c5.as_str()));
            }
            Step::Reported { verdict, .. } => {
                reported = Some(match verdict {
                    Verdict::Culprit { sha, .. } => Some(sha.clone()),
                    _ => None,
                });
            }
            _ => {}
        }
        let marker = format!("{step:?} {slots}");
        assert!(
            !patience.expired(&marker),
            "the investigation did not finish; last seen: {}",
            patience.last()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(gated_during_the_bisect, "c5 was gated beside the red");
    assert!(green_seen, "c5's green was published");
    assert!(
        reported == Some(Some(c3.clone())),
        "the bisect still names c3: {reported:?}"
    );

    // The report did not take the green back, and it left the project green.
    let state = verify_postgate::load(&f.pool, "alpha")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.last_green_sha.as_deref(), Some(c5.as_str()));
    assert_eq!(state.culprit_sha.as_deref(), Some(c3.as_str()));
    assert!(state.red_groups.is_empty());
    assert_eq!(
        state.reported_sha, None,
        "a superseded red does not make the project red again"
    );
    // The incident closed with the green; a later pass opens nothing.
    let _ = step_of(&f).await;
    assert!(incident(&f).await.is_none(), "the green closed master-red");
    assert!(!state.revert_pending(), "nothing is reverted");
}

#[tokio::test]
async fn a_tip_gate_that_goes_red_leaves_the_investigation_alone() {
    let f = fixture(Some(REVERT_OFF)).await;
    let (c3, _c4) = red_until_probe(&f).await;
    // Another broken commit lands: its gate is red too, and is dropped without a verdict.
    let c5 = commit_file(&f.root, "a.txt", "worse\n", "c5 still broken");
    let step = tick_until(
        &f,
        |s| matches!(s, Step::Abandoned { sha, .. } if *sha == c5),
    )
    .await;
    let Step::Abandoned { reason, .. } = step else {
        unreachable!()
    };
    assert!(reason.contains("investigation"), "{reason}");
    let (state, _) = held(&f).await;
    assert_eq!(state.running_sha, None);
    assert_eq!(
        state.last_green_sha.as_deref().map(str::len),
        Some(40),
        "the last green is the one before the red"
    );

    // The bisect still ends with its culprit.
    let step = tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
    assert!(
        matches!(
            &step,
            Step::Reported { verdict: Verdict::Culprit { sha, .. }, .. } if *sha == c3
        ),
        "{step:?}"
    );
}

/// A paused project yields no pass and starts nothing; the next tick after the pause is lifted
/// finds it again.
#[tokio::test]
async fn a_paused_project_yields_no_postgate_pass() {
    let f = fixture(Some(GATE_ON)).await;
    crate::governance::project_pause::set_paused(&f.pool, "alpha", None)
        .await
        .unwrap();

    assert!(super::tick(&f.ex).await.is_empty());
    assert_eq!(count(&f.pool, "verify_requests").await, 0);
    assert_eq!(count(&f.pool, "verify_runs").await, 0);

    crate::governance::project_pause::clear_paused(&f.pool, "alpha")
        .await
        .unwrap();
    assert!(step_of(&f).await.is_some());
}
