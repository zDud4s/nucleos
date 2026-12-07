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
