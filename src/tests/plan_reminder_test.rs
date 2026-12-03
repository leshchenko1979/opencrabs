//! Tests for the pinned plan reminder (discussion #177): the active plan's
//! incomplete tasks are re-injected at the end of the prompt each turn so the
//! model doesn't forget it's mid-plan in a long conversation.
//!
//! Lifecycle-engine rule: only an Active checklist is reminded. Editing
//! plans (pre-init flag or design prose) get no execution nagging: telling
//! an Editing session to `plan start` would corrupt the design track.

use crate::brain::agent::service::format_plan_reminder_for;
use crate::tui::plan::{PlanDocument, PlanStatus, PlanTask, TaskStatus, TaskType};
use uuid::Uuid;

fn plan_with(status: PlanStatus, tasks: Vec<(&str, TaskStatus)>) -> PlanDocument {
    let mut p = PlanDocument::new(Uuid::new_v4(), "Ship login flow".to_string());
    p.status = status;
    for (i, (title, st)) in tasks.into_iter().enumerate() {
        let mut t = PlanTask::new(i, title.to_string(), String::new(), TaskType::Edit);
        t.status = st;
        p.add_task(t);
    }
    p
}

#[test]
fn active_plan_with_incomplete_tasks_is_reminded() {
    let plan = plan_with(
        PlanStatus::Active,
        vec![
            ("wire auth service", TaskStatus::Completed),
            ("build login form", TaskStatus::InProgress),
            ("add tests", TaskStatus::Pending),
        ],
    );
    let out = format_plan_reminder_for(&plan, None).expect("should remind for an in-flight plan");
    assert!(out.contains("ACTIVE PLAN REMINDER"));
    assert!(out.contains("1/3 done"));
    assert!(
        out.contains("→ Task 1: build login form"),
        "in-progress task must be flagged with its order + title, got: {out}"
    );
    assert!(
        out.contains("☐ Task 2: add tests"),
        "pending task must be listed with its order + title, got: {out}"
    );
    // Completed tasks are not listed.
    assert!(!out.contains("wire auth service"));
}

#[test]
fn editing_plan_is_not_reminded() {
    // An Editing plan (design prose, checklist not live) must not nag.
    let plan = plan_with(PlanStatus::Editing, vec![("x", TaskStatus::Pending)]);
    assert!(format_plan_reminder_for(&plan, None).is_none());
}

#[test]
fn pre_init_sidecar_is_not_reminded() {
    // The durable pre-init flag must never trigger checklist nagging, even
    // if a stray status/tasks combination sneaks onto the sidecar.
    let mut plan = plan_with(PlanStatus::Active, vec![("x", TaskStatus::Pending)]);
    plan.pre_init_editing = true;
    assert!(format_plan_reminder_for(&plan, None).is_none());
}

#[test]
fn legacy_editing_statuses_map_to_editing_and_are_not_reminded() {
    // Legacy "Draft" / "PendingApproval" / "Rejected" strings deserialize
    // to Editing, which never nags.
    for legacy in ["Draft", "PendingApproval", "Rejected"] {
        let status: PlanStatus = serde_json::from_str(&format!("\"{legacy}\"")).unwrap();
        assert_eq!(status, PlanStatus::Editing, "{legacy} must map to Editing");
        let plan = plan_with(status, vec![("x", TaskStatus::Pending)]);
        assert!(format_plan_reminder_for(&plan, None).is_none());
    }
}

#[test]
fn fully_resolved_plan_is_not_reminded() {
    // All tasks done or skipped → nothing left, no reminder.
    let plan = plan_with(
        PlanStatus::Active,
        vec![("a", TaskStatus::Completed), ("b", TaskStatus::Skipped)],
    );
    assert!(format_plan_reminder_for(&plan, None).is_none());
}

#[test]
fn legacy_active_statuses_map_to_active_and_are_reminded() {
    for legacy in ["Approved", "InProgress"] {
        let status: PlanStatus = serde_json::from_str(&format!("\"{legacy}\"")).unwrap();
        assert_eq!(status, PlanStatus::Active, "{legacy} must map to Active");
        let plan = plan_with(status, vec![("only task", TaskStatus::Pending)]);
        assert!(format_plan_reminder_for(&plan, None).is_some());
    }
}

// ── #1182: the delegation line has two readers ────────────────────────────

/// A delegated plan renders the LOCKOUT sentence to its owner and the
/// "this is YOURS" sentence to the delegate. Rendering the owner's version to
/// the child would tell the worker to stop driving the plan it was spawned to
/// drive — so the reader, not the plan, picks the sentence.
#[test]
fn delegation_line_reads_differently_for_owner_and_delegate() {
    use crate::brain::agent::service::format_plan_reminder_for;
    use crate::tui::plan::DelegatedExecutor;

    let delegate = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let mut plan = plan_with(PlanStatus::Active, vec![("only task", TaskStatus::Pending)]);
    plan.delegated_to = Some(DelegatedExecutor::new(delegate));

    // The OWNER: named holder, named consequence, named way out.
    let owner_view = format_plan_reminder_for(&plan, Some(owner)).expect("owner must be reminded");
    assert!(
        owner_view.contains(&delegate.to_string()),
        "the owner must be told WHICH session holds the plan, got: {owner_view}"
    );
    assert!(
        owner_view.contains("will be refused"),
        "the owner must be told its transitions are refused, got: {owner_view}"
    );
    assert!(
        !owner_view.contains("YOU OWN this checklist"),
        "the owner must not be told it owns the delegated checklist, got: {owner_view}"
    );

    // The DELEGATE: the opposite sentence, and no lockout warning.
    let delegate_view =
        format_plan_reminder_for(&plan, Some(delegate)).expect("delegate must be reminded");
    assert!(
        delegate_view.contains("YOU OWN this checklist"),
        "the delegate must be told the checklist is its pen, got: {delegate_view}"
    );
    assert!(
        !delegate_view.contains("will be refused"),
        "the delegate must NOT be told its own transitions are refused, got: {delegate_view}"
    );

    // No delegation → neither sentence: the reminder is byte-identical to the
    // pre-#1182 rendering, which is what keeps every other session unaffected.
    let plain = plan_with(PlanStatus::Active, vec![("only task", TaskStatus::Pending)]);
    let plain_view = format_plan_reminder_for(&plain, Some(owner)).expect("reminder");
    assert!(!plain_view.contains("DELEGATED"));
    assert!(!plain_view.contains("YOU OWN this checklist"));
    assert!(!plain_view.contains("Delegat"));
    assert_eq!(
        plain_view,
        format_plan_reminder_for(&plain, None).expect("reminder"),
        "a non-delegated reminder must be identical for every reader"
    );
}

/// The owner's view must survive the plan being delegated by a session it has
/// never heard of (the `None` reader is the pure/unit caller), and must not
/// silently claim ownership in that case either.
#[test]
fn delegation_line_defaults_to_the_owner_sentence() {
    use crate::brain::agent::service::format_plan_reminder_for;
    use crate::tui::plan::DelegatedExecutor;

    let mut plan = plan_with(PlanStatus::Active, vec![("only task", TaskStatus::Pending)]);
    plan.delegated_to = Some(DelegatedExecutor::new(Uuid::new_v4()));
    let view = format_plan_reminder_for(&plan, None).expect("reminder");
    assert!(
        view.contains("DELEGATED"),
        "an unknown reader must get the owner's lockout sentence, got: {view}"
    );
}
