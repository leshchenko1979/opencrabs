//! The mid-run progress nudge for a sub-agent (#1245).
//!
//! `report_progress` is a child's only channel to its parent while it is still
//! working, and measured over seven days on the live box it was called 196
//! times across 92 of 172 spawns — 2.13 calls per child over a whole life. That
//! is one line near the start and then silence, and the silence covers exactly
//! the stretch a parent wants to steer.
//!
//! #984 fixed the PROSE half: the answer channel now carries a cadence clause.
//! That clause fires at the END of a run, which is the least useful moment —
//! the parent is about to receive the result anyway. Nothing nudged the child
//! DURING the run, so this does, on the same mechanism as the delegation nudge
//! (#920): a count the model cannot observe itself, said out loud at the
//! instant it becomes true.
//!
//! These pin the decision and the wording, because the whole failure mode of
//! this mechanism is being either silent when it should fire or noisy when it
//! should not. Fixtures are synthetic and carry no user identifiers.

use crate::brain::agent::service::AgentService;
use crate::brain::agent::service::nudge::{
    PROGRESS_NUDGE_AGAIN_AT, PROGRESS_NUDGE_AT, progress_nudge, progress_nudge_tier,
};
use crate::brain::provider::Provider;
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::subagent_host::ReportProgressTool;
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use std::sync::Arc;

/// The wiring site, pinned as source so a refactor that deletes the injection
/// cannot leave this suite green.
const TOOL_LOOP_SRC: &str = include_str!("../brain/agent/service/tool_loop.rs");

/// The two constructors that build a CHILD's `AgentService` (#1247). Both are
/// pinned because a child is a child whether it was just spawned or resumed by
/// a `tell`, and only one of them being wired is the defect this suite exists
/// to catch: the flag would be set on the spawn path and every resumed child
/// would go silent past the threshold again.
const SPAWN_SRC: &str = include_str!("../brain/tools/subagent_host/spawn.rs");
const RESUME_SRC: &str = include_str!("../brain/tools/subagent_host/resume_run.rs");

/// The child's builder chain, sliced out of its constructor file.
///
/// Slicing the REGION — from the `AgentService::new(` call to the
/// `system_brain` hand-off that ends the chain — is the whole point. A test
/// that only asserted `src.contains(".with_child_session(true)")` would stay
/// green if the call were moved out of the chain: into a branch that is never
/// taken, a helper nobody calls, or a doc comment. That is the same class of
/// blindness that let #1247 ship, where the predicate was textually perfect and
/// structurally dead. The flag has to be ON the chain that builds the child.
fn child_builder_chain(src: &'static str) -> &'static str {
    let start = src
        .find("crate::brain::agent::AgentService::new(")
        .expect("the child's service construction must still be here");
    let rest = &src[start..];
    let end = rest
        .find("if let Some(brain) = system_brain")
        .expect("the child's builder chain must still end at the system-brain hand-off");
    &rest[..end]
}

/// The production state machine, so a batch sequence is replayed through the
/// SAME arithmetic the loop runs — not a transcription of it. A copy would pass
/// while the loop did something else, which is the shape of blindness #1247 is
/// about.
type NudgeState = crate::brain::agent::service::nudge::ProgressNudgeState;

#[test]
fn the_thresholds_sit_at_fifteen_and_thirty() {
    // The two counts the issue names. A `const` block for the ordering
    // invariant, because both sides are constants: the relationship is then a
    // BUILD failure rather than a test failure. The message carries no
    // interpolation because formatted panics are not const-evaluable.
    assert_eq!(PROGRESS_NUDGE_AT, 15);
    assert_eq!(PROGRESS_NUDGE_AGAIN_AT, 30);
    const {
        assert!(
            PROGRESS_NUDGE_AGAIN_AT > PROGRESS_NUDGE_AT,
            "the firm tier must sit above the threshold tier"
        )
    };
}

#[test]
fn a_child_below_the_threshold_is_not_nudged() {
    assert_eq!(progress_nudge_tier(0, 0), 0);
    assert_eq!(progress_nudge_tier(1, 0), 0);
    assert_eq!(progress_nudge_tier(14, 0), 0);
}

#[test]
fn the_threshold_nudge_fires_once_at_fifteen() {
    assert_eq!(progress_nudge_tier(15, 0), 1);
    // Already fired: the same run must not be told again on call 16, or 29.
    assert_eq!(progress_nudge_tier(16, 1), 1);
    assert_eq!(progress_nudge_tier(29, 1), 1);
}

#[test]
fn the_firm_nudge_escalates_once_and_never_repeats() {
    assert_eq!(progress_nudge_tier(30, 1), 2);
    // And never again after that, however long the run stays silent — the
    // counter keeps climbing, the tier does not. This is what keeps a 200-call
    // child from receiving 170 identical messages.
    assert_eq!(progress_nudge_tier(31, 2), 2);
    assert_eq!(progress_nudge_tier(400, 2), 2);
}

#[test]
fn a_report_resets_the_count_so_reported_work_is_not_nagged_again() {
    // The reset itself lives in `ProgressNudgeState::advance` (a
    // `report_progress` in the completed batch zeroes both the count and the
    // fired tier). What the pure decision must do with the post-reset state is
    // what this pins: at zero, nothing fires — the child is not asked to report
    // work it just reported.
    assert_eq!(progress_nudge_tier(0, 0), 0);
    // And the tier budget resets with the count, so a LATER silence in the same
    // run earns both tiers afresh rather than being silenced by the earlier one.
    assert_eq!(progress_nudge_tier(15, 0), 1);
    assert_eq!(progress_nudge_tier(30, 1), 2);
}

#[test]
fn the_threshold_nudge_names_the_count_and_what_the_parent_can_see() {
    let nudge = progress_nudge(15, 1);
    assert!(
        nudge.contains("15 tool calls since your last report_progress"),
        "the nudge must name the count the model cannot see: {nudge}"
    );
    assert!(
        nudge.contains("report_progress"),
        "the nudge must name the tool, not gesture at reporting: {nudge}"
    );
    assert!(
        nudge.contains("parent can only see your ledger"),
        "the nudge must state what the parent can and cannot observe: {nudge}"
    );
}

#[test]
fn the_firm_nudge_is_distinguishable_and_also_names_the_count() {
    let soft = progress_nudge(15, 1);
    let firm = progress_nudge(30, 2);
    assert_ne!(soft, firm, "the two tiers must not read identically");
    assert!(
        firm.contains("30 tool calls since your last report_progress"),
        "the firm nudge must name the real count: {firm}"
    );
}

#[test]
fn the_firm_nudge_carries_the_escape_hatch() {
    // Without it the nudge becomes a loop: a child that genuinely finished is
    // told to report, calls the tool to comply, and is nudged again. Real
    // completion has to have an exit that is not a pointless tool call. This
    // asserts the shared `FINISHED_ESCAPE` wording actually reached the string
    // rather than being dropped in a format! rewrite.
    let firm = progress_nudge(30, 2);
    assert!(
        firm.contains("If the work is genuinely done and you have already reported it"),
        "the firm tier must carry the completion escape hatch: {firm}"
    );
    assert!(
        firm.contains("do not run extra tool calls to re-verify it"),
        "the escape hatch must forbid the compliance call, not just permit stopping: {firm}"
    );
}

#[test]
fn both_tiers_are_framed_as_system_messages() {
    // Matches every other mid-turn correction in this module: an unmarked
    // instruction reads as the user speaking, which is a different authority.
    for tier in [1u8, 2u8] {
        let nudge = progress_nudge(20, tier);
        assert!(
            nudge.starts_with("[System:"),
            "tier {tier} must be framed as a system message: {nudge}"
        );
        assert!(nudge.ends_with(']'), "tier {tier} must be closed: {nudge}");
    }
}

#[test]
fn the_nudge_is_wired_into_the_child_arm_of_the_turn_loop() {
    // Every test above exercises a pure function, so none of them fails if the
    // injection is deleted from `tool_loop.rs` — the mechanism would be dead
    // behind a green suite. So pin the wiring itself, one assertion per guard,
    // so removing any single one of them fails this test.
    assert!(
        TOOL_LOOP_SRC
            .contains("let mut progress_state = super::nudge::ProgressNudgeState::default();"),
        "the state must be declared at turn scope, not per-iteration, and must be the \
         production state machine rather than an inline pair of counters"
    );
    assert!(
        TOOL_LOOP_SRC.contains("name == \"report_progress\""),
        "a report in the batch must be detected BEFORE dispatch, because the \
         parallel path consumes `tool_uses`"
    );
    assert!(
        TOOL_LOOP_SRC.contains("self.tool_registry.has_tool(\"report_progress\")"),
        "a child without the tool must not be told to call a tool it cannot see"
    );
    assert!(
        TOOL_LOOP_SRC.contains("progress_state.advance(batch_tool_calls, reported_this_batch)"),
        "the loop must delegate the per-batch arithmetic to the state machine, so the \
         tests that replay batch sequences exercise the code the loop actually runs"
    );
    assert!(
        TOOL_LOOP_SRC.contains("super::nudge::progress_nudge("),
        "the loop must inject the nudge text"
    );
    assert!(
        TOOL_LOOP_SRC.contains("target: \"progress\""),
        "the nudge must log on its own target so the cadence is measurable"
    );
}

#[test]
fn the_injection_is_the_else_of_the_delegation_branch() {
    // The one structural claim of #1245: a child is exactly the session the
    // delegation branch SKIPS, so the progress nudge has to be that missing
    // `else` — not a second, independent `if`, which could fire on a root
    // session and break the acceptance clause that a root receives nothing.
    //
    // #1247 amended the GATE, not the structure: the arm is still the `else`
    // of the delegation guard, and the guard itself is untouched, so a root
    // still takes the delegation branch exactly as before. What changed is
    // that the arm now reads the builder's declared `child_session` flag
    // instead of `is_subagent`, which was computed by probing
    // `self.subagent_manager` — `None` inside a child's own service, which is
    // why this arm was unreachable in every child that ever ran.
    let deleg = TOOL_LOOP_SRC
        .find("if !is_subagent && self.tool_registry.has_tool(\"spawn_agent\")")
        .expect("the delegation guard must still be there, unchanged, for roots");
    let child_arm = TOOL_LOOP_SRC
        .find("} else if is_child_session && self.tool_registry.has_tool(\"report_progress\")")
        .expect(
            "the progress arm must be the `else if` of the delegation branch, gated on the \
             declared `child_session` flag — not on a manager probe (#1247)",
        );
    assert!(
        child_arm > deleg,
        "the progress arm must FOLLOW the delegation guard it completes"
    );
    // The flag has to come from the builder. Without this line the arm could
    // be reading a local that a future refactor re-derives from the manager,
    // which is the exact predicate #1247 removed.
    assert!(
        TOOL_LOOP_SRC.contains("let is_child_session = self.child_session;"),
        "the child predicate must be the builder's declared flag, read straight off the \
         service — never inferred from `subagent_manager`, which is `None` in a child"
    );
}

#[test]
fn a_child_builder_chain_declares_itself_a_child() {
    // The defect #1247 records, tested at the class it belongs to. The predicate
    // in the loop was textually perfect and structurally dead, because the fact
    // it read (`subagent_manager`) is `None` in the process that mattered. A
    // source-text test cannot see an `Option` that is `None`, so it stayed
    // green over an unreachable arm.
    //
    // What is testable is the CONSTRUCTOR-TIME fact: the chain that builds a
    // child must declare the child. Assert on the sliced chain, not on the
    // file, so a call that drifts out of the chain fails this test.
    for (name, src) in [("spawn.rs", SPAWN_SRC), ("resume_run.rs", RESUME_SRC)] {
        let chain = child_builder_chain(src);
        assert!(
            chain.contains(".with_child_session(true)"),
            "{name}: the child's builder chain must call `.with_child_session(true)`. \
             Removing it makes the #1245 progress nudge unreachable again — the arm would \
             read `self.child_session`, which stays `false` for every child, and no test of \
             the pure functions would notice. Chain was:\n{chain}"
        );
    }
}

#[test]
fn the_child_builder_chain_slice_actually_covers_the_flag() {
    // A slicing helper that silently returns an empty region would make the
    // test above vacuous — the same "a guard that cannot fail is decoration"
    // shape. Pin that the region really spans the chain: it must contain the
    // headless stamp (set at the same site, known-present) and must NOT contain
    // the `system_brain` hand-off that terminates it.
    for (name, src) in [("spawn.rs", SPAWN_SRC), ("resume_run.rs", RESUME_SRC)] {
        let chain = child_builder_chain(src);
        assert!(
            chain.contains(".with_headless(true)"),
            "{name}: the slice must cover the builder chain (no `with_headless` found)"
        );
        assert!(
            !chain.contains("if let Some(brain) = system_brain"),
            "{name}: the slice must stop at the chain's end"
        );
        assert!(
            chain.len() > 200,
            "{name}: a {}-byte slice cannot be the whole builder chain",
            chain.len()
        );
    }
}

#[tokio::test]
async fn a_child_service_reports_itself_as_a_child_and_a_root_does_not() {
    // The flag has to survive the builder, not merely be passed to it. This
    // drives the real `AgentService` through the real accessor, so a future
    // change that drops the field from the struct literal (leaving the setter
    // writing to nothing) fails here.
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);

    let root = AgentService::new_for_test(provider.clone(), context.clone()).await;
    assert!(
        !root.is_child_session(),
        "a service built with no child stamp is a ROOT — the default must fail closed, \
         because a root that believes it is a child would be nudged to report to a parent \
         it does not have"
    );

    let child = AgentService::new_for_test(provider, context)
        .await
        .with_child_session(true);
    assert!(
        child.is_child_session(),
        "`.with_child_session(true)` must be observable on the built service"
    );
}

#[test]
fn a_child_silent_for_thirty_calls_is_nudged_at_fifteen_and_again_at_thirty() {
    // Acceptance 1, at the granularity the loop actually works in: batches.
    // Thirty single-call batches. Exactly one nudge per tier — never one per
    // iteration, which is what would make a long child unlivable — and the
    // nudges land on call 15 and call 30.
    let mut state = NudgeState::default();
    let mut fired_at: Vec<(usize, u8)> = Vec::new();
    for n in 1..=30 {
        let tier = state.advance(1, false);
        if tier > 0 {
            fired_at.push((n, tier));
        }
    }
    assert_eq!(
        fired_at,
        vec![(15, 1), (30, 2)],
        "a child running 30 silent calls must be nudged exactly at 15 and at 30"
    );
    // And nothing after: 200 more calls earn no further message, however long
    // the silence runs. `advance` answers 0 for a batch that earned no NEW
    // tier, so the loop injects nothing and only the counter climbs.
    for _ in 0..200 {
        assert_eq!(
            state.advance(1, false),
            0,
            "the tier must not escalate past 2, and a fired tier must not repeat"
        );
    }
    assert_eq!(
        state.since_report, 230,
        "the counter keeps counting regardless"
    );
    assert_eq!(state.fired, 2, "the fired tier stays at the top tier");
}

#[test]
fn the_threshold_is_reached_by_batch_size_not_only_by_batch_count() {
    // The loop adds `tool_uses.len()` per batch, so a child that emits six
    // calls per round reaches 15 on its third round. Pinning this stops a
    // future rewrite from counting ROUNDS (which would make a parallel-heavy
    // child look three times quieter than it is).
    let mut state = NudgeState::default();
    assert_eq!(state.advance(6, false), 0, "6 calls is below the threshold");
    assert_eq!(
        state.advance(6, false),
        0,
        "12 calls is below the threshold"
    );
    assert_eq!(
        state.advance(6, false),
        1,
        "18 calls crosses 15 — tier 1 fires"
    );
    assert_eq!(
        state.advance(6, false),
        0,
        "24 calls: tier 1 already fired, so this batch emits nothing"
    );
    assert_eq!(
        state.advance(6, false),
        2,
        "30 calls crosses 30 — tier 2 fires"
    );
}

#[test]
fn a_report_in_the_batch_resets_both_the_counter_and_the_tier() {
    // Acceptance 4. The reset is for the WHOLE batch: the report's own call is
    // not counted as unreported work, and the tier budget restarts so a LATER
    // silence in the same run earns both tiers afresh.
    let mut state = NudgeState::default();
    for _ in 0..14 {
        assert_eq!(state.advance(1, false), 0);
    }
    assert_eq!(state.since_report, 14);
    // A batch that contains a report: counter and tier both zero, nothing fires.
    assert_eq!(state.advance(3, true), 0, "a report must silence the nudge");
    assert_eq!(
        state.since_report, 0,
        "the counter must reset for the whole batch — the report's own call is not \
         unreported work"
    );
    assert_eq!(
        state.fired, 0,
        "the tier budget must reset with the counter"
    );

    // A later silence earns tier 1 again at 15 and tier 2 at 30.
    for _ in 0..14 {
        assert_eq!(state.advance(1, false), 0);
    }
    assert_eq!(
        state.advance(1, false),
        1,
        "tier 1 must fire again after a report"
    );
    for _ in 0..14 {
        assert_eq!(state.advance(1, false), 0);
    }
    assert_eq!(
        state.advance(1, false),
        2,
        "tier 2 must be reachable after a report, 30 calls on from it"
    );
}

/// A registry holding the real `report_progress`, so "the arm's registry term"
/// is exercised against the tool the arm actually names rather than a stub.
/// Returned as an `Arc` because the service takes one and the test needs to
/// read it back afterwards (the service's own field is not public).
fn registry_with_report_progress() -> Arc<crate::brain::tools::registry::ToolRegistry> {
    let registry = crate::brain::tools::registry::ToolRegistry::new();
    registry.register(Arc::new(ReportProgressTool::new(Arc::new(
        SubAgentManager::new(),
    ))));
    Arc::new(registry)
}

#[tokio::test]
async fn a_root_session_holding_report_progress_is_still_not_a_child() {
    // Acceptance 2. A root CAN hold `report_progress` — the tool sits on the
    // core roster, and a root that also spawns children has it in reach. So
    // "holds the tool" is not what keeps a root quiet; the flag is. This builds
    // a root with the real tool in its registry and asserts the arm's FIRST
    // term is still false, which is all the loop needs to skip the arm.
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);

    let registry = registry_with_report_progress();
    assert!(
        registry.has_tool("report_progress"),
        "the fixture must actually hold the tool, or this test proves nothing about the flag"
    );
    let root = AgentService::new_for_test(provider, context)
        .await
        .with_tool_registry(registry);

    assert!(
        !root.is_child_session(),
        "a root holding `report_progress` is still a root: the progress arm is gated on \
         `is_child_session`, so it must never fire here"
    );
}

#[tokio::test]
async fn a_child_without_report_progress_in_its_registry_is_never_nudged() {
    // Acceptance 3. The registry guard is untouched by #1247 and still holds.
    // A child can lose the tool (a stripped grant, lazy discovery), and the
    // arm's `&& self.tool_registry.has_tool("report_progress")` is what stops
    // the nudge telling it to call something it cannot see.
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);

    let empty = Arc::new(crate::brain::tools::registry::ToolRegistry::new());
    assert!(
        !empty.has_tool("report_progress"),
        "the stripped fixture must really lack the tool"
    );
    let stripped = AgentService::new_for_test(provider.clone(), context.clone())
        .await
        .with_child_session(true)
        .with_tool_registry(empty);
    assert!(
        stripped.is_child_session(),
        "the fixture must be a child, or the missing tool is not what this test measures"
    );

    // The positive control: same child, tool present — so the pair discriminates
    // on the registry and not on some other property of the fixture.
    let armed_registry = registry_with_report_progress();
    assert!(
        armed_registry.has_tool("report_progress"),
        "the armed fixture must hold the tool"
    );
    let armed = AgentService::new_for_test(provider, context)
        .await
        .with_child_session(true)
        .with_tool_registry(armed_registry);
    assert!(
        armed.is_child_session(),
        "a child holding the tool must satisfy BOTH terms of the arm"
    );

    // And the source still gates on the registry, so the fixtures above
    // describe the real code rather than an intention.
    assert!(
        TOOL_LOOP_SRC.contains(
            "} else if is_child_session && self.tool_registry.has_tool(\"report_progress\")"
        ),
        "the registry guard must sit beside the child flag, not replace it"
    );
}
