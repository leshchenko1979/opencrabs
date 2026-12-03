//! Tests for the plan-change broadcast channel (#1182).
//!
//! The channel is what makes a delegated child's mutation reach the parent's
//! card: the child never touches a Telegram turn loop, so without an event the
//! card the user is watching stays frozen at whatever state it had when the
//! child started, while the plan underneath it moves.
//!
//! Two properties are load-bearing and both are asserted here:
//!
//! 1. **Every real change is announced, exactly where every save funnels
//!    through** — `save_plan` and the removal path. Announcing at the verb layer
//!    instead would mean each verb has to remember to do it, and the one that
//!    forgets is the one nobody tests.
//! 2. **A no-op announces nothing.** A save that would write identical bytes
//!    publishes no event, so a redundant mutation costs no card repaint. Without
//!    this a fan-out of children turns one plan into a stream of identical
//!    events and a storm of edits.
//!
//! The broadcast is process-global, so tests running in parallel share one
//! channel. Every assertion therefore filters on its own freshly-generated
//! session id rather than counting the events it happens to receive.

use crate::tui::plan::{PlanDocument, PlanTask, TaskType};
use crate::utils::plan_files::{
    PlanChangeKind, PlanChanged, discard_plan, mutate_plan, save_plan, subscribe_plan_changes,
};

/// Run `f` under a throwaway profile home so plan files never touch the real
/// `~/.opencrabs/agents/session/`.
async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    use crate::config::profile::{home_for_profile, with_profile_home_async};
    let profile = format!("plan-change-test-{}", uuid::Uuid::new_v4());
    let out = with_profile_home_async(Some(&profile), f).await;
    let home = home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

/// Every event already queued for `session`, in arrival order.
///
/// Draining rather than awaiting is what keeps a test of an ABSENT event from
/// hanging. `Lagged` is stepped over: it means this receiver lost events, and
/// for an assertion filtered by session that is the same as "not mine" — the
/// capacity is 64 and the whole test binary shares it.
fn drain_for(
    rx: &mut tokio::sync::broadcast::Receiver<PlanChanged>,
    session: uuid::Uuid,
) -> Vec<PlanChangeKind> {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut kinds = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(e) if e.session == session => kinds.push(e.kind),
            Ok(_) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            Err(TryRecvError::Lagged(_)) => {}
        }
    }
    kinds
}

/// A two-task plan, written through the real save path.
async fn seeded_plan(session: uuid::Uuid) -> PlanDocument {
    let mut plan = PlanDocument::new(session, "Channel test".to_string());
    plan.add_task(PlanTask::new(
        1,
        "first".to_string(),
        String::new(),
        TaskType::Other("test".to_string()),
    ));
    plan.add_task(PlanTask::new(
        2,
        "second".to_string(),
        String::new(),
        TaskType::Other("test".to_string()),
    ));
    save_plan(&plan).await.expect("seed plan");
    plan
}

/// One mutation ⇒ one `Saved` event, naming the session whose plan moved.
///
/// The session in the event is the plan's OWNER, not the writer. That is the
/// whole point for a delegated child: it mutates the parent's plan from its own
/// session, and the parent's card is the one that must repaint.
#[tokio::test]
async fn a_mutation_publishes_one_saved_event_for_the_owner() {
    in_temp_home(async {
        let session = uuid::Uuid::new_v4();
        seeded_plan(session).await;
        let mut rx = subscribe_plan_changes();
        // Anything published before this point is not ours to assert on.
        let _ = drain_for(&mut rx, session);

        mutate_plan(session, |plan| {
            plan.as_mut().expect("plan exists").title = "renamed".to_string();
            Ok(())
        })
        .await
        .expect("mutate");

        assert_eq!(
            drain_for(&mut rx, session),
            vec![PlanChangeKind::Saved],
            "one mutation must announce itself exactly once — a card watcher \
             spends an API call per event, so a duplicate is a wasted edit and \
             a missing one is a frozen card"
        );
    })
    .await;
}

/// A save whose bytes match the file already on disk publishes nothing.
///
/// This is the half that keeps a fan-out cheap. Without it, every redundant
/// save wakes every card watcher to re-render a card that cannot have changed —
/// one plan, many children, a storm of edits that all land the same pixels. The
/// signature gate downstream would absorb the API cost, but the event should
/// never be published at all.
#[tokio::test]
async fn an_identical_save_publishes_nothing() {
    in_temp_home(async {
        let session = uuid::Uuid::new_v4();
        let plan = seeded_plan(session).await;
        let mut rx = subscribe_plan_changes();
        // The seed itself published; start counting from here.
        let _ = drain_for(&mut rx, session);

        save_plan(&plan)
            .await
            .expect("a re-save of identical bytes must succeed");

        assert!(
            drain_for(&mut rx, session).is_empty(),
            "an unchanged plan must publish no event: a fan-out of children \
             saving identical state would otherwise repaint the card once per \
             child for no change at all"
        );
    })
    .await;
}

/// Removing a plan announces a removal, not a repaint.
///
/// The distinction is not cosmetic: a `Saved` for a plan that no longer exists
/// sends the watcher looking for a card to refresh from a file that is gone.
#[tokio::test]
async fn a_plan_removal_publishes_removed() {
    in_temp_home(async {
        let session = uuid::Uuid::new_v4();
        seeded_plan(session).await;
        let mut rx = subscribe_plan_changes();
        let _ = drain_for(&mut rx, session);

        assert!(discard_plan(session).await, "discard must run");

        assert!(
            drain_for(&mut rx, session).contains(&PlanChangeKind::Removed),
            "a removed plan must announce Removed so the watcher drops the card \
             instead of repainting it from a file that no longer exists"
        );
    })
    .await;
}

/// A late subscriber is handed no backlog.
///
/// A broadcast is not a queue, which is exactly why `plan_watch::spawn` renders
/// unconditionally before its first `recv`: a mutation landing between boot and
/// subscription would otherwise be invisible until the next one.
#[tokio::test]
async fn a_late_subscriber_gets_no_backlog() {
    in_temp_home(async {
        let session = uuid::Uuid::new_v4();
        seeded_plan(session).await;

        let mut rx = subscribe_plan_changes();
        assert!(
            drain_for(&mut rx, session).is_empty(),
            "the seed save predates this subscription and must not be replayed"
        );
    })
    .await;
}
