use super::*;

fn k(n: &str) -> (String, String) {
    ("job".into(), n.into())
}

fn granted(rx: &mut oneshot::Receiver<()>) -> bool {
    rx.try_recv().is_ok()
}

#[test]
fn classify_orders_the_four_classes() {
    assert_eq!(classify("fix/x", "g", "land-resolver"), GateClass::Conflict);
    assert_eq!(classify("fix/x", "g", "infra-red"), GateClass::Infra);
    assert_eq!(classify("fix/ticket-9", "g", "a"), GateClass::Ticket);
    assert_eq!(classify("feat/x", "g", "a"), GateClass::Owner);
    assert!(GateClass::Conflict < GateClass::Infra);
    assert!(GateClass::Infra < GateClass::Owner);
    assert!(GateClass::Owner < GateClass::Ticket);
}

#[test]
fn six_ready_branches_only_three_run_and_the_fourth_starts_on_release() {
    let mut q = Queue::new(3);
    let mut rxs: Vec<_> = (0..6)
        .map(|i| q.enqueue(k(&i.to_string()), GateClass::Owner, 0))
        .collect();
    let first = rxs.iter_mut().map(granted).filter(|g| *g).count();
    assert_eq!(first, 3);
    assert_eq!(q.inflight(), 3);
    assert_eq!(q.waiting_keys().len(), 3);
    q.release(1);
    assert_eq!(q.inflight(), 3);
    // try_recv on an already-consumed receiver errs, so only the new grant counts.
    let second = rxs.iter_mut().map(granted).filter(|g| *g).count();
    assert_eq!(second, 1);
}

#[test]
fn waiters_start_by_priority_then_arrival() {
    let mut q = Queue::new(1);
    let mut run = q.enqueue(k("first"), GateClass::Owner, 0);
    assert!(granted(&mut run));
    let mut ticket = q.enqueue(k("ticket"), GateClass::Ticket, 0);
    let mut owner = q.enqueue(k("owner"), GateClass::Owner, 0);
    let mut infra = q.enqueue(k("infra"), GateClass::Infra, 0);
    let mut conflict = q.enqueue(k("conflict"), GateClass::Conflict, 0);
    let mut owner2 = q.enqueue(k("owner2"), GateClass::Owner, 0);
    let mut order = Vec::new();
    for _ in 0..5 {
        q.release(0);
        for (n, rx) in [
            ("ticket", &mut ticket),
            ("owner", &mut owner),
            ("infra", &mut infra),
            ("conflict", &mut conflict),
            ("owner2", &mut owner2),
        ] {
            if granted(rx) {
                order.push(n);
            }
        }
    }
    assert_eq!(order, ["conflict", "infra", "owner", "owner2", "ticket"]);
}

#[test]
fn ageing_lets_an_old_ticket_pass_a_fresh_owner_tree() {
    let mut q = Queue::new(1);
    let mut run = q.enqueue(k("run"), GateClass::Owner, 0);
    assert!(granted(&mut run));
    let mut ticket = q.enqueue(k("ticket"), GateClass::Ticket, 0);
    // The ticket aged two levels (rank 1); a fresh owner tree is rank 2.
    let now = AGE_STEP_SECS * 2;
    let mut owner = q.enqueue(k("owner"), GateClass::Owner, now);
    q.release(now);
    assert!(granted(&mut ticket));
    assert!(!granted(&mut owner));
}

fn ask(q: &mut Queue, n: &str, project: &str, since: u64) -> oneshot::Receiver<()> {
    q.enqueue_as(
        k(n),
        GateClass::Owner,
        Some(project.to_owned()),
        since,
        since,
    )
}

#[test]
fn a_reserved_turn_stays_open_while_others_saturate_the_rest() {
    let mut q = Queue::new(3);
    q.set_reserved(["b".to_owned()], 0);
    let mut a: Vec<_> = (0..4)
        .map(|i| ask(&mut q, &format!("a{i}"), "a", 0))
        .collect();
    assert_eq!(a.iter_mut().map(granted).filter(|g| *g).count(), 2);
    let mut b = ask(&mut q, "b0", "b", 0);
    assert!(granted(&mut b));
    // B's second gate competes like anybody's; its reserve is one turn.
    let mut b_again = ask(&mut q, "b1", "b", 0);
    assert!(!granted(&mut b_again));
    q.release_of(&Some("b".to_owned()), 1);
    assert!(granted(&mut b_again), "the freed reserve is still B's");
}

#[test]
fn reserves_never_take_every_turn() {
    let mut q = Queue::new(3);
    q.set_reserved(["d", "c", "b"].map(str::to_owned), 0);
    // Only b and c, the lowest ids, hold a turn: one is left for a project with no reserve.
    let mut a = ask(&mut q, "a", "a", 0);
    assert!(granted(&mut a));
    let mut d = ask(&mut q, "d", "d", 0);
    assert!(!granted(&mut d));

    let mut alone = Queue::new(1);
    alone.set_reserved(["b".to_owned()], 0);
    let mut only = ask(&mut alone, "a", "a", 0);
    assert!(granted(&mut only));
}

#[test]
fn a_re_queued_wait_keeps_its_age() {
    let mut q = Queue::new(1);
    let mut run = q.enqueue(k("run"), GateClass::Owner, 100);
    assert!(granted(&mut run));
    let mut newer = ask(&mut q, "newer", "a", 100);
    let mut older = ask(&mut q, "older", "a", 50);
    q.release(100);
    assert!(granted(&mut older));
    assert!(!granted(&mut newer));
}

fn claim(n: &str, project: &str) -> Claim {
    Claim {
        key: ("off-turn".to_owned(), n.to_owned()),
        class: GateClass::Owner,
        project: Some(project.to_owned()),
        since: now_secs(),
    }
}

#[tokio::test]
async fn gates_waiting_on_their_tickets_do_not_hold_back_another_project() {
    // Hang guard only: before the turn was given up, the last gate never started.
    let guard = std::time::Duration::from_secs(60);
    let (end_tickets, tickets) = tokio::sync::watch::channel(false);
    let (submitted, mut submissions) = tokio::sync::mpsc::unbounded_channel();
    let gates: Vec<_> = (0..DEFAULT_MAX_INFLIGHT)
        .map(|i| {
            let (mut tickets, submitted) = (tickets.clone(), submitted.clone());
            tokio::spawn(with_turn(claim(&format!("a{i}"), "a"), async move {
                off_turn(async {
                    let _ = submitted.send(());
                    let _ = tickets.wait_for(|ended| *ended).await;
                })
                .await;
                retake_turn().await;
            }))
        })
        .collect();
    for _ in 0..DEFAULT_MAX_INFLIGHT {
        tokio::time::timeout(guard, submissions.recv())
            .await
            .expect("A's gates submitted");
    }

    tokio::time::timeout(guard, with_turn(claim("b", "b"), async {}))
        .await
        .expect("B's gate got a turn while A's tickets ran");

    end_tickets.send(true).unwrap();
    for gate in gates {
        tokio::time::timeout(guard, gate)
            .await
            .expect("A's gate took its turn back")
            .unwrap();
    }
}

#[test]
fn a_dropped_waiter_takes_no_slot() {
    let mut q = Queue::new(1);
    let mut run = q.enqueue(k("run"), GateClass::Owner, 0);
    assert!(granted(&mut run));
    let gone = q.enqueue(k("gone"), GateClass::Conflict, 0);
    drop(gone);
    let mut next = q.enqueue(k("next"), GateClass::Ticket, 0);
    q.release(0);
    assert!(granted(&mut next));
    assert_eq!(q.inflight(), 1);
}

#[test]
fn a_granted_turn_abandoned_before_pickup_is_given_back() {
    let mut q = Queue::new(1);
    let mut run = q.enqueue(k("run"), GateClass::Owner, 0);
    assert!(granted(&mut run));
    let mut gone = q.enqueue(k("gone"), GateClass::Owner, 0);
    q.release(0);
    // `gone` holds the turn now but its task is dropped before it ever reads the grant.
    q.abandon(&k("gone"), &None, &mut gone, 0);
    assert_eq!(q.inflight(), 0);
}
