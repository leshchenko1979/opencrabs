//! Tests for the shared plan-mode command state machine
//! (`utils::plan_mode`): the Approve validator (golden fixture), the two
//! idle approve paths (first approve, empty-tasks seed retry), the
//! deterministic refusals, `/plan`, `/discard`, `/show-plan`, and the
//! seed window used by the gate and the Building checklist… chrome.

use crate::config::profile::{home_for_profile, with_profile_home_async};
use crate::db::Database;
use crate::services::{ServiceContext, SessionService};
use crate::tui::plan::{ApprovalSource, PlanDocument, PlanStatus, PlanTask, TaskType};
use crate::utils::plan_files::{
    self, PlanModeState, create_design_md, plan_md_path, plan_mode_state, save_plan,
    set_pre_init_editing,
};
use crate::utils::plan_mode::{
    ApproveOutcome, discard, enter_plan_mode, in_seed_window, seed_prompt, show_plan, try_approve,
    validate_for_approve,
};
use uuid::Uuid;

/// The golden session-plan fixture from the plan-mode UX ADR.
const GOLDEN_MD: &str = "# Add session plan Approve gate\n\n\
## Context\n\
- **Problem:** Plan mode has no structured design doc before execution.\n\
- **Target state:** Users Approve a `.md` plan, then checklist runs automatically.\n\
- **Intent:** Ship Track A for TUI and Telegram in v1.\n\n\
## Implementation steps\n\
1. Add Approve validator — implement Rust scan in Phase 6 harness.\n\
2. Wire seed turn — synthetic user message, add_tasks, start.\n\
   - Done when: empty tasks triggers idle retry via /execute (forbidden while turn running).\n";

#[test]
fn seed_prompt_carries_the_done_when_contract() {
    let p = seed_prompt(std::path::Path::new("/tmp/plan.md"));
    assert!(p.contains("Map 'Done when:' bullets to acceptance_criteria when present"));
    assert!(
        p.contains("derive one checkable criterion"),
        "steps without a Done when bullet must not silently seed empty criteria"
    );
    assert!(p.contains("runnable command and their expected outcome"));
}

async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let profile = format!("plan-mode-test-{}", Uuid::new_v4());
    let out = with_profile_home_async(Some(&profile), f).await;
    let home = home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

async fn make_post_init(sid: Uuid, md_body: &str) {
    let plan = PlanDocument::new(sid, "Golden".to_string());
    save_plan(&plan).await.unwrap();
    create_design_md(sid, "Golden").await.unwrap();
    std::fs::write(plan_md_path(sid).await, md_body).unwrap();
}

#[test]
fn validator_accepts_golden_fixture_and_rejects_gaps() {
    assert!(validate_for_approve(GOLDEN_MD).is_ok());
    assert!(validate_for_approve("").is_err(), "empty .md must refuse");
    assert!(
        validate_for_approve("# T\n\n## Context\n- **Problem:** x\n").is_err(),
        "missing labels and steps must refuse"
    );
    // Whitespace-only after a label counts as blank.
    let blank_intent = GOLDEN_MD.replace(
        "- **Intent:** Ship Track A for TUI and Telegram in v1.",
        "- **Intent:**   ",
    );
    assert!(validate_for_approve(&blank_intent).is_err());
    // Strictness locked: any non-empty text passes, even "TBD".
    let tbd = GOLDEN_MD.replace(
        "- **Intent:** Ship Track A for TUI and Telegram in v1.",
        "- **Intent:** TBD",
    );
    assert!(validate_for_approve(&tbd).is_ok());
}

#[tokio::test]
async fn first_approve_transitions_and_returns_seed_turn() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        make_post_init(sid, GOLDEN_MD).await;

        match try_approve(sid, ApprovalSource::User).await {
            ApproveOutcome::SeedTurn { prompt } => {
                assert!(prompt.contains("PLAN APPROVED"));
                assert!(prompt.contains("add_tasks"));
                assert!(prompt.contains(&plan_md_path(sid).await.display().to_string()));
                assert!(prompt.contains("Do NOT edit project files"));
            }
            other => panic!("expected SeedTurn, got {other:?}"),
        }
        let plan = plan_files::load_plan(sid).await.unwrap();
        assert_eq!(plan.status, PlanStatus::Active);
        assert!(
            plan.approved_at.is_some(),
            "user Approve stamps approved_at"
        );
        assert!(
            in_seed_window(sid).await,
            "post-approve, pre-seed = seed window"
        );
    })
    .await;
}

#[tokio::test]
async fn checklist_approve_transitions_without_md_validation() {
    // #573 audit-plan shape: init mode="checklist" authored tasks during
    // Editing, held there by an empty placeholder scaffold `.md`. Approve must
    // succeed on the checklist — the tasks are the deliverable — instead of
    // refusing because the design template is unfilled.
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let mut plan = PlanDocument::new(sid, "Audit".to_string());
        for i in 1..=3 {
            plan.add_task(PlanTask::new(
                i,
                format!("task {i}"),
                "d".to_string(),
                TaskType::Edit,
            ));
        }
        plan.status = PlanStatus::Editing;
        // No `.md` at all: since #1145 checklist init no longer writes the
        // placeholder scaffold — the approval-queue marker is the durable
        // `pending_approval` flag, and approve must still succeed on the
        // checklist, the tasks being the deliverable (#573).
        plan.pending_approval = true;
        save_plan(&plan).await.unwrap();

        assert_eq!(plan_mode_state(sid).await, PlanModeState::PostInitEditing);

        match try_approve(sid, ApprovalSource::User).await {
            ApproveOutcome::SeedTurn { prompt } => {
                assert!(prompt.contains("PLAN APPROVED"));
                assert!(
                    prompt.contains("already defined"),
                    "checklist approval dispatches the start prompt, not the .md seed: {prompt}"
                );
            }
            other => panic!("checklist approve should transition, got {other:?}"),
        }
        let plan = plan_files::load_plan(sid).await.unwrap();
        assert_eq!(plan.status, PlanStatus::Active);
        assert!(plan.approved_at.is_some());
        assert_eq!(plan.tasks.len(), 3, "tasks are preserved, not reseeded");
    })
    .await;
}

#[tokio::test]
async fn approve_refuses_invalid_template_without_transition() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        make_post_init(sid, "just prose, no template").await;

        match try_approve(sid, ApprovalSource::User).await {
            ApproveOutcome::Refused(msg) => {
                assert!(
                    msg.contains("Not ready") || msg.contains("not ready"),
                    "got: {msg}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(plan_mode_state(sid).await, PlanModeState::PostInitEditing);
        assert!(
            plan_files::load_plan(sid)
                .await
                .unwrap()
                .approved_at
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
async fn approve_refuses_no_plan_pre_init_and_running_checklist() {
    in_temp_home(async {
        // NoPlan.
        let sid = Uuid::new_v4();
        assert!(matches!(
            try_approve(sid, ApprovalSource::User).await,
            ApproveOutcome::Refused(_)
        ));

        // Pre-init.
        set_pre_init_editing(sid).await.unwrap();
        assert!(matches!(
            try_approve(sid, ApprovalSource::User).await,
            ApproveOutcome::Refused(_)
        ));
        let _ = plan_files::discard_plan(sid).await;

        // Active with a running checklist: /execute is not applicable.
        let mut plan = PlanDocument::new(sid, "Run".to_string());
        let mut t = PlanTask::new(1, "t".to_string(), "d".to_string(), TaskType::Edit);
        t.start();
        plan.add_task(t);
        plan.status = PlanStatus::Active;
        save_plan(&plan).await.unwrap();
        match try_approve(sid, ApprovalSource::User).await {
            ApproveOutcome::Refused(msg) => assert!(msg.contains("already Active"), "got: {msg}"),
            other => panic!("expected Refused, got {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
async fn empty_tasks_seed_retry_redispatches_without_second_approve() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        make_post_init(sid, GOLDEN_MD).await;

        // First approve.
        let first_stamp = match try_approve(sid, ApprovalSource::User).await {
            ApproveOutcome::SeedTurn { .. } => plan_files::load_plan(sid)
                .await
                .unwrap()
                .approved_at
                .unwrap(),
            other => panic!("expected SeedTurn, got {other:?}"),
        };

        // Seed failed (tasks still empty): idle retry re-dispatches the
        // seed turn with no status transition and no re-stamp.
        match try_approve(sid, ApprovalSource::User).await {
            ApproveOutcome::SeedTurn { prompt } => assert!(prompt.contains("add_tasks")),
            other => panic!("expected retry SeedTurn, got {other:?}"),
        }
        let plan = plan_files::load_plan(sid).await.unwrap();
        assert_eq!(plan.status, PlanStatus::Active);
        assert_eq!(plan.approved_at.unwrap(), first_stamp, "no second approve");
    })
    .await;
}

#[tokio::test]
async fn plan_command_sets_durable_pre_init_and_discard_clears() {
    in_temp_home(async {
        let db = Database::connect_in_memory().await.unwrap();
        db.run_migrations().await.unwrap();
        let ctx = ServiceContext::new(db.pool().clone());
        let sid = Uuid::new_v4();
        let reply = enter_plan_mode(sid).await;
        assert!(reply.contains("Plan mode on"), "got: {reply}");
        assert_eq!(plan_mode_state(sid).await, PlanModeState::PreInitEditing);

        // /plan over a live design plan refuses.
        let _ = plan_files::discard_plan(sid).await;
        make_post_init(sid, GOLDEN_MD).await;
        let reply = enter_plan_mode(sid).await;
        assert!(reply.contains("already"), "got: {reply}");

        // /discard deletes both artifacts.
        let reply = discard(sid, &ctx).await.message;
        assert!(reply.contains("discarded"), "got: {reply}");
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
        assert!(!plan_md_path(sid).await.exists(), ".md must be deleted");

        // Pre-init discard clears the flag.
        set_pre_init_editing(sid).await.unwrap();
        let reply = discard(sid, &ctx).await.message;
        assert!(reply.contains("pre-init"), "got: {reply}");
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
    })
    .await;
}

#[tokio::test]
async fn discard_clears_the_plan_goal() {
    in_temp_home(async {
        let db = Database::connect_in_memory().await.unwrap();
        db.run_migrations().await.unwrap();
        let ctx = ServiceContext::new(db.pool().clone());
        let sid = Uuid::new_v4();

        // Post-init Editing plan with a goal set, as a started task with
        // acceptance criteria would leave behind.
        make_post_init(sid, GOLDEN_MD).await;
        crate::brain::goal::GoalManager::new(ctx.clone())
            .set_goal(
                sid,
                "Task 1: t1. Done when: x".to_string(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(
            crate::brain::goal::GoalManager::new(ctx.clone())
                .get_goal(sid)
                .await
                .unwrap()
                .is_some(),
            "goal must be set before discard"
        );

        let reply = discard(sid, &ctx).await.message;
        assert!(reply.contains("discarded"), "got: {reply}");
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
        assert!(
            crate::brain::goal::GoalManager::new(ctx.clone())
                .get_goal(sid)
                .await
                .unwrap()
                .is_none(),
            "discard must clear the goal so no stale chrome lingers"
        );
    })
    .await;
}

/// #889: a discarded plan must leave a line in history — the next turn loads
/// `messages`, and without a row it resumes, re-creates, or re-asks what the
/// user just cancelled.
#[tokio::test]
async fn discard_records_itself_in_history() {
    in_temp_home(async {
        let db = Database::connect_in_memory().await.unwrap();
        db.run_migrations().await.unwrap();
        let ctx = ServiceContext::new(db.pool().clone());
        // #889: the row lands in `messages`, whose `session_id` carries a FK to
        // `sessions`. A real discard always has a session behind it, so the
        // fixture creates one rather than inventing a bare uuid — otherwise the
        // insert fails and the test would be asserting against a broken write.
        let sid = SessionService::new(ctx.clone())
            .create_session(Some("#889 discard history".to_string()))
            .await
            .expect("session row created")
            .id;
        let msgs = crate::services::MessageService::new(ctx.clone());

        // NoPlan: nothing changed, so nothing may be written. `removed` is
        // false here and that is correct — there was nothing to remove, which
        // is a different outcome from a refused removal (#1103).
        let outcome = discard(sid, &ctx).await;
        assert!(
            !outcome.removed,
            "a NoPlan discard removes nothing: {}",
            outcome.message
        );
        assert!(
            msgs.list_messages_for_session(sid)
                .await
                .unwrap()
                .is_empty(),
            "a NoPlan discard changes nothing and must record nothing"
        );

        // Post-init: one row naming the plan and forbidding a resume.
        make_post_init(sid, GOLDEN_MD).await;
        let outcome = discard(sid, &ctx).await;
        assert!(
            outcome.removed,
            "a discard over a healthy store must remove: {}",
            outcome.message
        );
        let rows = msgs.list_messages_for_session(sid).await.unwrap();
        assert_eq!(rows.len(), 1, "exactly one history line per discard");
        let row = &rows[0];
        assert_eq!(
            row.role, "system",
            "the line is a system row, never the user's own words"
        );
        assert!(
            row.content.contains("Plan discarded by the user"),
            "got: {}",
            row.content
        );
        assert!(
            row.content.contains("\"Golden\""),
            "the title must be named: {}",
            row.content
        );
        assert!(
            row.content
                .contains("do not re-ask anything it already settled"),
            "the directive is the point of the row: {}",
            row.content
        );

        // Pre-init: plan mode turned off with no plan behind it.
        set_pre_init_editing(sid).await.unwrap();
        let outcome = discard(sid, &ctx).await;
        assert!(
            outcome.removed,
            "a discard over a healthy store must remove: {}",
            outcome.message
        );
        let rows = msgs.list_messages_for_session(sid).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows[1].content.contains("before any plan was created"),
            "got: {}",
            rows[1].content
        );
    })
    .await;
}

#[tokio::test]
async fn show_plan_reports_each_state() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        assert!(show_plan(sid).await.contains("No active plan"));

        set_pre_init_editing(sid).await.unwrap();
        assert!(show_plan(sid).await.contains("pre-init"));
        let _ = plan_files::discard_plan(sid).await;

        make_post_init(sid, GOLDEN_MD).await;
        let s = show_plan(sid).await;
        assert!(
            s.contains("Editing") && s.contains("Ready to approve"),
            "got: {s}"
        );
        // #540: the design prose itself is surfaced, not just the path, so a
        // chat reviewer with no file access can read the document under review.
        assert!(
            s.contains("Implementation steps")
                && s.contains("Plan mode has no structured design doc"),
            "prose body not surfaced: {s}"
        );

        // Approved but seed not finished: retry guidance.
        assert!(matches!(
            try_approve(sid, ApprovalSource::User).await,
            ApproveOutcome::SeedTurn { .. }
        ));
        let s = show_plan(sid).await;
        assert!(
            s.contains("seed did not finish") || s.contains("empty"),
            "got: {s}"
        );
    })
    .await;
}

#[tokio::test]
async fn show_plan_truncates_long_prose() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        // A valid-but-huge design doc: the golden fixture padded well past the
        // prose cap. #540 must surface the head without blowing Telegram's
        // 4096-char message limit.
        let big = format!(
            "{GOLDEN_MD}{}",
            "\nfiller line to pad the body.".repeat(300)
        );
        make_post_init(sid, &big).await;
        let s = show_plan(sid).await;
        assert!(s.len() < 3600, "prose not truncated: {} chars", s.len());
        assert!(
            s.contains("Add session plan Approve gate"),
            "document head missing: {s}"
        );
    })
    .await;
}

#[tokio::test]
async fn seed_window_closes_when_a_task_starts() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        make_post_init(sid, GOLDEN_MD).await;
        assert!(matches!(
            try_approve(sid, ApprovalSource::User).await,
            ApproveOutcome::SeedTurn { .. }
        ));
        assert!(in_seed_window(sid).await);

        // add_tasks alone (all Pending) keeps the window open.
        let mut plan = plan_files::load_plan(sid).await.unwrap();
        plan.add_task(PlanTask::new(
            1,
            "t1".to_string(),
            "d".to_string(),
            TaskType::Edit,
        ));
        save_plan(&plan).await.unwrap();
        assert!(
            in_seed_window(sid).await,
            "partial seed stays in the window"
        );

        // start closes it.
        let mut plan = plan_files::load_plan(sid).await.unwrap();
        plan.tasks[0].start();
        save_plan(&plan).await.unwrap();
        assert!(!in_seed_window(sid).await);
    })
    .await;
}

#[tokio::test]
async fn editing_reminder_and_plan_state_block_follow_state() {
    use crate::brain::agent::service::{format_editing_reminder, plan_state_block};
    in_temp_home(async {
        let sid = Uuid::new_v4();
        // NoPlan: no summary block.
        assert!(plan_state_block(sid, None).await.is_none());

        // Pre-init: reminder and block teach init mode='design', never start.
        set_pre_init_editing(sid).await.unwrap();
        let block = plan_state_block(sid, None).await.unwrap();
        assert!(block.contains("Pre-init") && block.contains("mode='design'"));
        assert!(block.contains("read-only shell commands"));
        let reminder = format_editing_reminder(None);
        assert_eq!(block, reminder);
        assert!(reminder.contains("plan init") && !reminder.contains("operation=\"start\""));
        let _ = plan_files::discard_plan(sid).await;

        // Post-init: both carry the absolute .md path and forbid start.
        make_post_init(sid, GOLDEN_MD).await;
        let md = plan_md_path(sid).await.display().to_string();
        let block = plan_state_block(sid, None).await.unwrap();
        assert!(block.contains(&md) && block.contains("start/complete checklist tasks"));
        let reminder = format_editing_reminder(Some(plan_md_path(sid).await));
        assert_eq!(block, reminder);
        assert!(reminder.contains(&md));
        assert!(reminder.contains("Problem, Target state, Intent"));
        assert!(reminder.contains("## Implementation steps"));
        assert!(reminder.contains("what could break"));
        assert!(reminder.contains("how each step is verified"));
        assert!(reminder.contains("Do not run shell commands"));
        assert!(reminder.contains("paste the plan in chat"));

        // Active: block names the checklist and says plan start.
        assert!(matches!(
            try_approve(sid, ApprovalSource::User).await,
            ApproveOutcome::SeedTurn { .. }
        ));
        let block = plan_state_block(sid, None).await.unwrap();
        assert!(block.contains("Active checklist") && block.contains("plan start"));
    })
    .await;
}

#[tokio::test]
async fn plan_recovery_derives_from_state() {
    use crate::brain::agent::service::compaction_prompts::PlanRecovery;
    in_temp_home(async {
        let sid = Uuid::new_v4();
        assert_eq!(PlanRecovery::for_session(sid).await, PlanRecovery::NoPlan);
        set_pre_init_editing(sid).await.unwrap();
        assert_eq!(PlanRecovery::for_session(sid).await, PlanRecovery::Editing);
        let _ = plan_files::discard_plan(sid).await;
        make_post_init(sid, GOLDEN_MD).await;
        assert_eq!(PlanRecovery::for_session(sid).await, PlanRecovery::Editing);
        assert!(matches!(
            try_approve(sid, ApprovalSource::User).await,
            ApproveOutcome::SeedTurn { .. }
        ));
        assert_eq!(PlanRecovery::for_session(sid).await, PlanRecovery::Active);
    })
    .await;
}

// ── #1182: compaction decoration for a delegated child ────────────────────

/// A delegated child resolves the PARENT's plan in the compaction block: its
/// own session has no plan at all, so without `plan_session` the child would
/// compact into a summary that says nothing about the checklist it is
/// executing. The delegate's own sentence must be the one rendered.
#[tokio::test]
async fn plan_state_block_resolves_the_parent_plan_for_a_delegate() {
    use crate::brain::agent::service::plan_state_block;
    use crate::tui::plan::DelegatedExecutor;

    in_temp_home(async {
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        // A live two-row checklist on the PARENT session.
        let mut plan = PlanDocument::new(parent, "Delegated plan".to_string());
        for (i, title) in ["wire auth", "build form"].iter().enumerate() {
            plan.add_task(PlanTask::new(
                i + 1,
                title.to_string(),
                String::new(),
                TaskType::Edit,
            ));
        }
        plan.status = PlanStatus::Active;
        plan.approved_at = Some(chrono::Utc::now());
        plan.approval_source = Some(ApprovalSource::User);
        plan.delegated_to = Some(DelegatedExecutor::new(child));
        save_plan(&plan).await.unwrap();

        // The child alone has no plan.
        assert!(
            plan_state_block(child, None).await.is_none(),
            "the child's own session must have no plan of its own"
        );

        // Resolving the parent's plan gives the checklist AND the delegate's
        // own reading of the delegation.
        let block = plan_state_block(child, Some(parent))
            .await
            .expect("a delegate must see the plan it owns");
        assert!(
            block.contains("Delegated plan"),
            "the parent's plan title must appear:\n{block}"
        );
        assert!(
            block.contains("Task #1: wire auth") && block.contains("Task #2: build form"),
            "every row must be re-derived live:\n{block}"
        );
        assert!(
            block.contains("YOU own this checklist"),
            "the DELEGATE must read its own sentence, not the owner's:\n{block}"
        );

        // The OWNER reading the same plan gets the lockout sentence instead.
        let owner_block = plan_state_block(parent, None)
            .await
            .expect("the owner must see its plan");
        assert!(
            owner_block.contains(&child.to_string()),
            "the owner must be told which child holds the plan:\n{owner_block}"
        );
        assert!(
            !owner_block.contains("YOU own this checklist"),
            "the owner must not be told it owns a delegated checklist:\n{owner_block}"
        );
    })
    .await;
}

/// The replayed invariant brief rides into every compaction, and it is
/// UNNUMBERED on purpose: `is_must_keep_section` protects `None | 0 | 7 | 8 |
/// 9 | 10`, so an unnumbered `##` block survives the budget trimmer while a
/// numbered one would be cuttable. Absent brief ⇒ nothing appended.
#[tokio::test]
async fn compaction_replays_the_delegation_brief_verbatim() {
    use crate::brain::agent::service::context::CompactionDecorateOpts;

    in_temp_home(async {
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        let mut plan = PlanDocument::new(parent, "Briefed plan".to_string());
        plan.add_task(PlanTask::new(
            1,
            "the only row".to_string(),
            String::new(),
            TaskType::Edit,
        ));
        plan.status = PlanStatus::Active;
        plan.approved_at = Some(chrono::Utc::now());
        plan.approval_source = Some(ApprovalSource::User);
        plan.delegated_to = Some(crate::tui::plan::DelegatedExecutor::new(child));
        save_plan(&plan).await.unwrap();

        let opts = |plan_session: Option<Uuid>| CompactionDecorateOpts {
            session_id: child,
            plan_session,
            harness: Default::default(),
            tail_messages: None,
        };

        // No brief on disk ⇒ no brief block: the "absent ⇒ append nothing"
        // contract, which is what keeps every non-delegated compaction
        // byte-identical.
        let plain = crate::brain::agent::service::AgentService::decorate_compaction_summary(
            "SUMMARY".to_string(),
            &opts(Some(parent)),
        )
        .await;
        assert!(
            !plain.contains("Delegated plan brief"),
            "no brief file must mean no brief block:\n{plain}"
        );

        // With a brief, the invariant half is replayed VERBATIM and ahead of
        // the live checklist.
        plan_files::write_plan_brief(parent, "RULES AND WORKING DIRECTORY")
            .await
            .unwrap();
        let first = crate::brain::agent::service::AgentService::decorate_compaction_summary(
            "SUMMARY ONE".to_string(),
            &opts(Some(parent)),
        )
        .await;
        assert!(
            first.contains("## Delegated plan brief (harness, verbatim)"),
            "the brief block must be present:\n{first}"
        );
        assert!(
            first.contains("RULES AND WORKING DIRECTORY"),
            "the brief must be replayed verbatim, not paraphrased:\n{first}"
        );
        let brief_at = first.find("Delegated plan brief").unwrap();
        let checklist_at = first.find("PLAN STATE").unwrap();
        assert!(
            brief_at < checklist_at,
            "the invariant brief must precede the live checklist:\n{first}"
        );
        assert!(
            first.contains("Task #1: the only row"),
            "the live checklist must ride along with the brief:\n{first}"
        );

        // The child does its work, then compacts a SECOND time. The frozen
        // half must be byte-identical (it describes the delegation, which has
        // not changed) while the live half reports the new status — which is
        // the whole reason the two halves have separate provenances.
        plan_files::mutate_plan(parent, |p| {
            let plan = p.as_mut().ok_or("plan gone")?;
            plan.tasks[0].start();
            plan.tasks[0].complete(Some("row finished between compactions".to_string()));
            Ok(())
        })
        .await
        .expect("mutate plan");

        let second = crate::brain::agent::service::AgentService::decorate_compaction_summary(
            "SUMMARY TWO".to_string(),
            &opts(Some(parent)),
        )
        .await;
        let brief_of = |doc: &str| {
            let start = doc.find("## Delegated plan brief").expect("brief block");
            let end = doc[start..]
                .find("\n\n## ")
                .map(|off| start + off)
                .unwrap_or(doc.len());
            doc[start..end].to_string()
        };
        assert_eq!(
            brief_of(&first),
            brief_of(&second),
            "the invariant half must survive a second compaction byte-identically"
        );
        assert!(
            !first.contains("(1/1 done)") && second.contains("(1/1 done)"),
            "the live checklist must follow the status change, not the frozen \
             brief:\nfirst={first}\n\nsecond={second}"
        );

        // A session with no plan and no delegation gains none of this: the
        // decoration contract is "absent ⇒ append nothing", which is what keeps
        // every ordinary session's compaction output unchanged.
        let untouched = crate::brain::agent::service::AgentService::decorate_compaction_summary(
            "SUMMARY".to_string(),
            &CompactionDecorateOpts {
                session_id: Uuid::new_v4(),
                plan_session: None,
                harness: Default::default(),
                tail_messages: None,
            },
        )
        .await;
        assert!(
            untouched.starts_with("SUMMARY"),
            "decoration must only ever append:\n{untouched}"
        );
        assert!(
            !untouched.contains("Delegated plan brief") && !untouched.contains("PLAN STATE"),
            "a session with no plan and no delegation must gain no plan block:\n{untouched}"
        );
    })
    .await;
}
