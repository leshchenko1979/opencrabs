//! Regression pins for #1184 (sub-agent natural completion).
//!
//! Before the fix, both agent loops (`spawn`, `resume`) parked every round end
//! in `AwaitingInput` regardless of why the round ended. Since v0.3.81 nothing
//! ever delivered fire-and-forget results: the agent finished its work in
//! minutes and then sat as phantom-"Running" forever, because `push_result`
//! only fires on terminal states.
//!
//! #1204 merged those two loops into `child_run::spawn_child_run`, so there is
//! now ONE site to pin rather than two. The pins below are retargeted, not
//! relaxed: the same guard, the same single park, still asserted — only the
//! file that owns them moved.
//!
//! The fix: a round whose `stop_reason` is not `ToolUse` means the model
//! finished its answer, so the loop breaks to the completion tail
//! (`mark_completed` -> push). Only genuinely gated rounds (approval prompt,
//! iteration cap) keep the parking behavior.
//!
//! These are source-shape pins (house style): they assert the guard exists
//! in both loops, so deleting either one fails loudly instead of silently
//! resurrecting the phantom-Running bug.

use std::path::Path;

/// The ONE run loop (#1204). It used to be two entries — `spawn.rs` and
/// `resume.rs` — and the whole point of the merge is that a guard added here
/// reaches a resumed child too, so there is nothing left to keep in step.
const SITES: [(&str, &str); 1] = [("child_run.rs", "src/brain/tools/subagent/child_run.rs")];

fn repo_path(rel: &str) -> String {
    // Tests run from the crate root; fall back to the manifest parent for
    // workspace layouts.
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    p.to_string_lossy().into_owned()
}

#[test]
fn every_agent_loop_guards_round_end_with_natural_completion() {
    for (name, rel) in SITES {
        let src = std::fs::read_to_string(repo_path(rel))
            .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"));

        assert!(
            src.contains("Natural completion (#1184)"),
            "{name}: natural-completion guard comment missing - the \
             phantom-Running regression (#1184) may be back"
        );
        // (#1118): the loops no longer name the provider's StopReason — the
        // host impl of ChildRunner maps it to `stop_reason_is_tool_use`. The
        // gate itself is the bool negation, asserted below in its if form;
        // the mapping's fidelity is pinned separately (see
        // the_child_runner_impl_maps_stop_reason_to_the_tool_use_flag).
        assert!(
            src.contains("!response.stop_reason_is_tool_use"),
            "{name}: ToolUse stop-reason gate missing"
        );
    }
}

/// (#1118) The `StopReason::ToolUse` comparison moved from the two loops into
/// the host impl of `ChildRunner`. Pin it there, or the trait boundary could
/// silently invert the flag and swap "completed" with "parked" in both loops.
///
/// #1204 collapsed the seam to ONE method, so there is exactly one comparison
/// to make — a second one would be a second mapping to keep in step, which is
/// the shape this merge exists to delete.
#[test]
fn the_child_runner_impl_maps_stop_reason_to_the_tool_use_flag() {
    let src = std::fs::read_to_string(repo_path("src/brain/tools/subagent_host/runner.rs"))
        .unwrap_or_else(|e| panic!("cannot read runner.rs: {e}"));
    let hits = src
        .matches("response.stop_reason == Some(StopReason::ToolUse)")
        .count();
    assert_eq!(
        hits, 1,
        "the ONE ChildRunner method must map ToolUse, found {hits} comparisons \
         — a missing mapping would park every round that completed, and a \
         second one would be a second mapping to keep in step (#1204)"
    );
}

#[test]
fn parking_is_now_the_exception_not_the_default() {
    // Each loop must still park ONCE (for genuinely gated rounds), but the
    // park can no longer be the unconditional first response to a round end.
    for (name, rel) in SITES {
        let src = std::fs::read_to_string(repo_path(rel))
            .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"));

        let parks = src
            .matches("record::mark_awaiting_input(&task_manager, &agent_id_clone)")
            .count();
        assert_eq!(
            parks, 1,
            "{name}: expected exactly 1 gated parking site, found {parks}"
        );

        // The guard must textually precede the park inside the same Ok arm.
        let guard = src
            .find("Natural completion (#1184)")
            .expect("{name}: guard not found");
        let park = src
            .find("record::mark_awaiting_input(&task_manager, &agent_id_clone)")
            .expect("{name}: park not found");
        assert!(
            guard < park,
            "{name}: natural-completion guard must come before the park call"
        );
    }
}

// #1197: the resume completion path must HONOR mark_completed's no-waiter
// contract by delivering the result to the parent — spawn already did; resume
// discarded the bool and left parents un-woken.
//
// #1204: both paths now deliver from the ONE loop, so the pin follows the
// delivery to `child_run.rs` instead of checking each adapter for a copy. The
// failure push is the one place the two still differ by DESIGN — a resumed
// child used to report nothing at all — so both forms stay asserted here.
#[test]
fn resumed_agents_deliver_results_to_parent() {
    let loop_src = include_str!("../brain/tools/subagent/child_run.rs");
    // (#1198 DRY): completion delivers through the shared manager helper
    assert!(
        loop_src.contains("complete_and_deliver("),
        "the run loop must deliver through complete_and_deliver (#1197/#1198)"
    );
    // The failure arm pushes explicitly: `complete_and_deliver` owns the
    // success path, and a failed child has no output to deliver.
    assert!(
        loop_src.contains("push_result("),
        "the run loop must push a failure to the parent session (#1204)"
    );
    let manager_src = include_str!("../brain/tools/subagent/manager.rs");
    assert!(
        manager_src.contains("pub fn get_parent_session_id")
            && manager_src.contains("pub fn get_label"),
        "manager must expose delivery-identity getters for non-spawn paths (#1197)"
    );
}
