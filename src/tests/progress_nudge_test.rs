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

use crate::brain::agent::service::nudge::{
    PROGRESS_NUDGE_AGAIN_AT, PROGRESS_NUDGE_AT, progress_nudge, progress_nudge_tier,
};

/// The wiring site, pinned as source so a refactor that deletes the injection
/// cannot leave this suite green.
const TOOL_LOOP_SRC: &str = include_str!("../brain/agent/service/tool_loop.rs");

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
    // The reset itself lives in the loop (a `report_progress` in the completed
    // batch zeroes both `tools_since_report` and the fired tier). What the pure
    // decision must do with the post-reset state is what this pins: at zero,
    // nothing fires — the child is not asked to report work it just reported.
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
        TOOL_LOOP_SRC.contains("let mut tools_since_report: usize = 0;"),
        "the counter must be declared at turn scope, not per-iteration"
    );
    assert!(
        TOOL_LOOP_SRC.contains("let mut progress_nudge_tier_fired: u8 = 0;"),
        "the tier budget must be declared at turn scope so each tier fires once"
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
        TOOL_LOOP_SRC.contains("super::nudge::progress_nudge_tier("),
        "the loop must call the tier decision rather than re-deriving it inline"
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
    let deleg = TOOL_LOOP_SRC
        .find("if !is_subagent && self.tool_registry.has_tool(\"spawn_agent\")")
        .expect("the delegation guard must still be there");
    let child_arm = TOOL_LOOP_SRC
        .find("} else if is_subagent && self.tool_registry.has_tool(\"report_progress\")")
        .expect("the progress nudge must be the `else if` of the delegation branch");
    assert!(
        child_arm > deleg,
        "the progress arm must FOLLOW the delegation guard it completes"
    );
    // And it must gate on `is_subagent`, so a root session takes neither arm.
    assert!(
        TOOL_LOOP_SRC[child_arm..].starts_with("} else if is_subagent"),
        "the child arm must be conditioned on `is_subagent`"
    );
}
