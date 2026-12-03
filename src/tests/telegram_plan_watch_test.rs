//! Burst collapsing for the Telegram plan-card watcher (#1182).
//!
//! A single user-visible plan change does not arrive as one event. `plan start`
//! can save twice (InProgress before a spawn, then the verdict), and a fan-out
//! saves once per child. Each event would cost the watcher an API call to land
//! the same final card, so the watcher collapses a burst to one action per
//! session.
//!
//! Two rules, and the second one is the one that bites:
//!
//! - first arrival fixes the POSITION, so a session is touched once per burst;
//! - the LAST event decides the KIND. A burst can end in a removal — a delegated
//!   child finishing the last row retires the plan, publishing `Saved` then
//!   `Removed` — and repainting on the first event would resurrect a card whose
//!   plan file no longer exists.
//!
//! The function is split out of `apply` precisely so this is testable without a
//! bot, a chat, or a live plan card.

use crate::channels::telegram::plan_watch::dedupe_sessions;
use crate::utils::plan_files::{PlanChangeKind, PlanChanged};
use uuid::Uuid;

fn ev(session: Uuid, kind: PlanChangeKind) -> PlanChanged {
    PlanChanged { session, kind }
}

/// Three saves for one session cost one action, and the last kind wins.
#[test]
fn a_burst_collapses_to_the_last_kind_per_session() {
    let s = Uuid::new_v4();
    let burst = [
        ev(s, PlanChangeKind::Saved),
        ev(s, PlanChangeKind::Saved),
        ev(s, PlanChangeKind::Removed),
    ];

    let out = dedupe_sessions(&burst);

    assert_eq!(out.len(), 1, "a burst must collapse to one action: {out:?}");
    assert_eq!(out[0].session, s);
    assert_eq!(
        out[0].kind,
        PlanChangeKind::Removed,
        "the burst ended in a removal, so the card must be dropped — repainting \
         it would resurrect a plan the file no longer backs"
    );
}

/// A burst that stays a save keeps the save, even with several of them.
#[test]
fn a_save_only_burst_stays_a_save() {
    let s = Uuid::new_v4();
    let burst = [
        ev(s, PlanChangeKind::Saved),
        ev(s, PlanChangeKind::Saved),
        ev(s, PlanChangeKind::Saved),
    ];

    let out = dedupe_sessions(&burst);

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].kind, PlanChangeKind::Saved);
}

/// Distinct sessions keep their own action and their arrival order — a fan-out
/// of children touches several cards, and one child's removal must not silence
/// another child's save.
#[test]
fn distinct_sessions_keep_their_own_kind_and_order() {
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let burst = [
        ev(a, PlanChangeKind::Saved),
        ev(b, PlanChangeKind::Saved),
        ev(a, PlanChangeKind::Removed),
        ev(c, PlanChangeKind::Saved),
    ];

    let out = dedupe_sessions(&burst);

    assert_eq!(
        out.iter().map(|e| e.session).collect::<Vec<_>>(),
        vec![a, b, c],
        "first arrival fixes the position of each session: {out:?}"
    );
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            PlanChangeKind::Removed,
            PlanChangeKind::Saved,
            PlanChangeKind::Saved
        ],
        "each session's own last kind must win independently: {out:?}"
    );
}

/// An empty burst is empty — the drain can legitimately find nothing.
#[test]
fn an_empty_burst_yields_nothing() {
    assert!(dedupe_sessions(&[]).is_empty());
}
