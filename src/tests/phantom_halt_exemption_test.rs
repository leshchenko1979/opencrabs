//! Regression coverage for the #541 phantom-kill exemption, as it reads after
//! #1352.
//!
//! Incident (#541): after `suggest_options` surfaced a question, the turn
//! issued one more text-only request so the model could sign off — and the
//! phantom guard killed that sign-off, stripping it from the screen
//! (`StripStreamedContent { bytes: usize::MAX }`). The user's options bubble
//! was left with no closing text.
//!
//! Mechanism: the option surface is a TURN-STRUCTURE fact, while
//! `phantom_eligible` is decided from the iteration's PROSE — and one arm of
//! that disjunction, `has_forward_intent_post_success`, matches a sign-off
//! that narrates what happens next ("pick A or B"). So a turn with thirty
//! completed tool calls still read as phantom-eligible.
//!
//! #1352 changed WHERE that fact comes from: `suggest_options` now stamps its
//! SUCCESS result (`option_surface`), the loop reads
//! `ToolResult::renders_option_surface()` into `option_surface_rendered`, and
//! the turn ENDS on that iteration (the break beside the #1139 park, after the
//! `tool_use`/`tool_result` pair is in context). Before #1352 the flag was
//! sourced from a "halt" that `break`ked the per-tool `for` — which exits
//! nothing for a single-tool batch, so the outer loop iterated, the model was
//! re-entered and re-answered the question (the 5-bubble defect).
//!
//! Consequence, stated plainly: with the turn ending on the rendering
//! iteration, no text-only iteration follows a surface, so the exemption is
//! UNREACHABLE on today's live paths. It is retained — with the comment saying
//! so — because the kill predicate is also the #746 loop bound
//! (`max_tool_iterations == 0`), and a future path that lets a turn continue
//! past a surface must not silently start discarding the sign-off again.
//!
//! These are source sentinels, not behavioural drives: like
//! `phantom_persist_budget_test` and `thinking_loop_fallback_test`, they pin
//! control flow of the 8k-line async fn on its source. The behavioural half
//! lives in `suggest_options_turn_end_test` (termination + the guard's positive
//! control) and the `suggest_options` delivery smoke.
//!
//! Measured before the fix (5 days, 09-24 → 09-28): 218 halts, 115 kills,
//! 30 halts killed within 120 s (14 %), `intent_no_tools` alone in 79 of
//! them — i.e. most kills fired on prose shape with no fabricated claim.

const TOOL_LOOP_SRC: &str = include_str!("../brain/agent/service/tool_loop.rs");

/// The `let kill = …;` region, extracted exactly as
/// `phantom_structured_report_test::the_kill_still_requires_a_fired_branch_and_budget`
/// extracts it. Both tests must agree on the anchor or one of them is
/// reading a different site than it thinks.
fn kill_region() -> String {
    TOOL_LOOP_SRC
        .split("let kill =")
        .nth(1)
        .expect("the kill gate must exist")
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn kill_region_is_unique_in_the_loop() {
    // The sentinels anchor on `let kill =`. A second occurrence would make
    // every one of them read the wrong site while still passing.
    assert_eq!(
        TOOL_LOOP_SRC.matches("let kill =").count(),
        1,
        "exactly one kill predicate expected — a second would mis-anchor the sentinels"
    );
}

#[test]
fn kill_region_carries_the_option_surface_exemption() {
    // The #541 arm itself. It must be NEGATED: a positive
    // `option_surface_rendered` would invert the fix and kill only the
    // post-surface sign-off, which is the opposite of the intent.
    let region = kill_region();
    assert!(
        region.contains("!option_surface_rendered"),
        "the kill must be suppressed when an option surface rendered (#541)"
    );
    assert!(
        !region.contains("&& option_surface_rendered"),
        "the surface arm must be negated — a positive conjunct inverts #541"
    );
}

#[test]
fn surface_flag_is_read_at_the_kill_not_only_at_the_log_line() {
    // The #541 defect was not a missing flag: it was a flag read only where
    // it could not act. The prior read lives inside `if !phantom_eligible`
    // and the kill requires `phantom_eligible`, so they are mutually
    // exclusive. Pin that a read now exists on the kill side, which is the
    // side that discards the iteration.
    let region = kill_region();
    assert!(
        region.contains("option_surface_rendered"),
        "the kill predicate must consult the surface flag — the log-line read alone \
         could never fire on the iteration it was written for (#541)"
    );
    let kill_pos = TOOL_LOOP_SRC
        .find("let kill =")
        .expect("kill predicate must exist");
    let log_read = TOOL_LOOP_SRC
        .find("if option_surface_rendered {")
        .expect("the #31 log-line read must still exist");
    assert_ne!(
        kill_pos, log_read,
        "the #31 log-line read and the #541 kill read must be distinct sites"
    );
}

#[test]
fn surface_flag_is_declared_before_the_iteration_loop_opens() {
    assert!(
        TOOL_LOOP_SRC.contains("let mut option_surface_rendered = false;"),
        "the flag must be declared and false-initialised at turn scope (#31)"
    );
    let decl = TOOL_LOOP_SRC
        .find("let mut option_surface_rendered = false;")
        .expect("declaration must exist");
    // Anchor on the FIRST statement inside the iteration loop, not on some
    // other prologue variable: a decl that merely precedes `iteration_text`
    // can still sit inside the loop body, which resets the flag every
    // iteration and makes the completing iteration never see it. That is the
    // exact failure this test exists to prevent, and the weaker proxy was
    // blind to it (caught by neuter-testing this file).
    let loop_entry = TOOL_LOOP_SRC
        .find("let iter_is_truncation_continue = current_iter_is_truncation_continue;")
        .expect("loop-entry marker must exist");
    assert!(
        decl < loop_entry,
        "the flag must be declared BEFORE the iteration loop opens, or it resets \
         every iteration and the exemption never sees the surface (#541)"
    );
}

#[test]
fn the_flag_is_set_from_the_result_stamp_at_both_execution_paths() {
    // #1352: the fact is "the option surface RENDERED", which only the RESULT
    // knows — a refused set returns `ToolResult::error` and shows nothing. The
    // loop must read it from the stamp, at both execution paths (approval-gated
    // and direct), and must never set it off the tool NAME (the old
    // `halts_turn` shape, which could not tell a refusal from a render).
    let sets = TOOL_LOOP_SRC
        .matches("option_surface_rendered = true;")
        .count();
    assert!(
        sets >= 2,
        "both execution paths must record a rendered surface (#1352); found {sets}"
    );
    assert!(
        TOOL_LOOP_SRC.contains("if result.renders_option_surface() {"),
        "the flag must be sourced from the result's stamp, not from a tool-name \
         lookup (#1352)"
    );
    assert!(
        !TOOL_LOOP_SRC.contains("halts_turn"),
        "`halts_turn` is gone — it was a static per-tool property and the loop \
         could not tell a refused option set from a rendered one (#1352)"
    );
}

#[test]
fn the_turn_ends_on_the_surface_renders_instead_of_a_per_tool_break() {
    // The defect: the halt's `break` sat inside the per-tool `for`, so a
    // single-tool batch exited nothing and the outer `loop` re-entered the
    // model. The termination must now be a `break` at the post-results
    // boundary — after `context.add_message(tool_result_msg)`, so the
    // assistant `tool_use` and its `tool_result` are a complete pair.
    let add_msg = TOOL_LOOP_SRC
        .find("context.add_message(tool_result_msg);")
        .expect("the tool_results message must be added to context");
    let term = TOOL_LOOP_SRC
        .find("if option_surface_rendered {\n                tracing::info!(\n                    \"🛑 Turn ends on the iteration that rendered the option surface")
        .expect("the #1352 turn-ending break must exist");
    assert!(
        term > add_msg,
        "the turn must end AFTER the tool_results message is in context — breaking \
         earlier orphans the `tool_use` (#1352)"
    );
    // Walk forward from the branch header rather than slicing a fixed byte
    // count: `TOOL_LOOP_SRC[term..term + 600]` would panic at runtime if that
    // offset ever landed inside a multi-byte char (the anchor itself carries
    // 🛑 and em dashes, so the region is dense with them).
    let tail = &TOOL_LOOP_SRC[term..];
    let break_at = tail
        .find("break;")
        .expect("the #1352 branch must actually break the turn loop");
    assert!(
        break_at < 600,
        "the #1352 break must sit inside its own branch, not later in the loop \
         (found {break_at} bytes after the branch header)"
    );
}

#[test]
fn phantom_eligible_itself_is_not_surface_gated() {
    // The fix gates the KILL, not eligibility. Gating eligibility would
    // disarm the loop's termination mechanism: `max_tool_iterations` is 0
    // (unlimited) by design and the phantom block is the safety net (#746).
    let anchor = "let phantom_eligible = !is_cli_provider";
    let pos = TOOL_LOOP_SRC
        .find(anchor)
        .expect("phantom_eligible definition must exist");
    // Clamp the window end to a char boundary: a fixed byte offset can land
    // inside a multi-byte char and panic the slice at runtime.
    let mut end = (pos + 2500).min(TOOL_LOOP_SRC.len());
    while !TOOL_LOOP_SRC.is_char_boundary(end) {
        end -= 1;
    }
    let window = &TOOL_LOOP_SRC[pos..end];
    assert!(
        !window.contains("option_surface_rendered"),
        "do NOT gate phantom_eligible on the surface flag — that disarms the loop's \
         termination bound (max_tool_iterations == 0, #746)"
    );
}

#[test]
fn exemption_does_not_touch_the_suppression_or_roll_paths() {
    // #1506's structured-report suppression and the roll/exhausted path are
    // separate arms of the same block. #541 must not disturb either: the
    // suppression still skips the budget, and the roll guard still exists.
    assert!(
        TOOL_LOOP_SRC.contains("if kill && structured_report"),
        "the #1506 suppression branch must still key off the kill predicate"
    );
    assert!(
        TOOL_LOOP_SRC.contains("if phantom_rolls < MAX_PHANTOM_ROLLS"),
        "the roll guard must survive (#1172 ceiling arithmetic depends on it)"
    );
}
