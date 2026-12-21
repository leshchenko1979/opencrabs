//! The compaction continuation document has ONE budget, shared by both sides (#1930).
//!
//! Observed 2026-10-04 (ops profile, live): the summariser request was allowed
//! `bounded_output_tokens(65_536, 200_000)` = 40 000 output tokens while the
//! input budget reserved a hard-coded `8_000 + 1_000` = 9 000 for it — a 4.44x
//! disagreement — and no code path trimmed the result. 208 of the 210 live
//! markers written that day exceeded a 3 000-token budget (mean 27.8 KB,
//! max 69.2 KB), and the worst session compacted 59 times in one day.
//!
//! Both sides now derive from the same arithmetic: the DOCUMENT budget
//! (`COMPACTION_SUMMARY_MAX_TOKENS`) plus a reasoning allowance for the request
//! (#1933). This test is the drift guard: it fails if either side re-acquires a
//! literal, which is the one edit that silently restores the 4.44x disagreement.

use crate::brain::agent::context::CompactionScope;
use crate::brain::agent::service::AgentService;
use crate::brain::agent::service::context::{parse_context_manifest, resolve_context_manifest};
use crate::brain::agent::service::request_budget::{
    COMPACTION_SUMMARY_MAX_TOKENS, COMPACTION_SUMMARY_MIN_TOKENS,
    COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS, COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS,
    compaction_document_budget_tokens, compaction_summary_input_reserve,
    compaction_summary_output_tokens, compaction_summary_request_allowance,
    compaction_summary_request_allowance_for, compaction_summary_retry_allowance,
    resolved_compaction_summary_max_tokens,
};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;

/// The input reserve must COVER the output allowance.
///
/// This is the incident inverted: 9 000 reserved against 40 000 allowed.
#[test]
fn the_input_reserve_covers_the_output_allowance() {
    let reserve = compaction_summary_input_reserve(None);
    let allowance = compaction_summary_request_allowance(None) as usize;
    assert!(
        reserve > allowance,
        "input reserve ({reserve}) must exceed the summariser's output allowance \
         ({allowance}): a reserve smaller than the allowance hands the summariser \
         more input than the context window can hold (#1930)"
    );
    // #1933: the request allowance must be LARGER than the document budget, or
    // the reasoning is billed inside the document and truncates it.
    assert!(
        allowance > compaction_summary_output_tokens(None) as usize,
        "the request allowance ({allowance}) must exceed the document budget \
         ({}): equal values are exactly what cut the document at source (#1933)",
        compaction_summary_output_tokens(None)
    );
}

/// The reserve is the request allowance plus prompt headroom, and nothing else.
#[test]
fn the_reserve_is_derived_from_the_one_constant() {
    assert_eq!(
        compaction_summary_output_tokens(None),
        COMPACTION_SUMMARY_MAX_TOKENS,
        "the DOCUMENT budget must BE the shared constant"
    );
    assert_eq!(
        compaction_summary_request_allowance(None),
        COMPACTION_SUMMARY_MAX_TOKENS + COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS,
        "the request allowance must be the document budget plus the reasoning headroom (#1933)"
    );
    let headroom = compaction_summary_input_reserve(None)
        - compaction_summary_request_allowance(None) as usize;
    assert_eq!(
        headroom, 1_000,
        "the reserve must be the request allowance plus the prompt headroom"
    );
}

/// Both call sites reference the shared helpers, and neither has a literal left.
#[test]
fn both_call_sites_derive_from_the_constant() {
    let context_src = include_str!("../brain/agent/service/context.rs");
    let compaction_src = include_str!("../brain/agent/service/compaction.rs");

    assert!(
        context_src.contains("compaction_summary_input_reserve("),
        "context.rs must size the input budget from the shared reserve helper"
    );
    assert!(
        !context_src.contains("8_000usize"),
        "context.rs must not carry a hard-coded output reserve literal (#1930)"
    );
    assert!(
        context_src.contains("compaction_summary_request_allowance("),
        "the manual /compact call site must pass the shared REQUEST allowance (#1933)"
    );
    assert!(
        compaction_src.contains("compaction_summary_request_allowance_for("),
        "the background compaction call site must size the request from the scoped \
         allowance helper (#1014 / #1933)"
    );
    assert!(
        context_src.contains("compaction_document_budget_tokens("),
        "compute_compaction_summary must derive the document budget from input (#1014)"
    );
    // The trim guard still enforces the DOCUMENT budget, not the request
    // allowance: a generous allowance is safe only because the guard trims.
    assert!(
        context_src.contains("compaction_summary_output_tokens("),
        "the trim guard must keep trimming to the DOCUMENT budget (#1933)"
    );
}

/// The rendered directive states the budget AND the order the budget is spent in.
///
/// Naming the size is not enough on its own: a budget with no retention order
/// lets the model spend it on whichever section it writes first, which is how
/// the load-bearing blocks (obligation status, manifest fence) get crowded out.
#[test]
fn the_rendered_directive_states_the_budget_and_the_retention_order() {
    let directive = AgentService::compaction_budget_directive(COMPACTION_SUMMARY_MAX_TOKENS);

    assert!(
        directive.contains(&COMPACTION_SUMMARY_MAX_TOKENS.to_string()),
        "the directive must state the token budget it enforces; got: {directive}"
    );
    assert!(
        directive.contains("context-manifest"),
        "the directive must name the mandatory context-manifest fence as a MUST-keep block"
    );
    assert!(
        directive.contains("FIRST TO GO"),
        "the directive must name what is dropped first when the budget is tight"
    );
    // The blocks a woken agent cannot work without must be named as MUST-keep,
    // not left to the model's judgement of what matters.
    for block in ["section 0", "section 8", "section 7"] {
        assert!(
            directive.contains(block),
            "the directive must name {block} among the MUST-keep blocks; got: {directive}"
        );
    }
}

/// The summariser prompt no longer orders maximum verbosity.
///
/// This is the incident's own wording, and it is what a 27.8 KB mean against a
/// 3 000-token budget was obeying.
#[test]
fn the_prompt_no_longer_orders_maximum_verbosity() {
    let system_prompt = AgentService::compaction_system_prompt();
    assert!(
        !system_prompt.contains("verbose"),
        "the summariser system prompt must not invite verbosity (#1930): {system_prompt}"
    );

    let context_src = include_str!("../brain/agent/service/context.rs");
    assert!(
        !context_src.contains("BE EXHAUSTIVE"),
        "the continuation-document prompt must not order maximum size (#1930)"
    );
    // #929: the prompt body moved to the compiled-in prompt set — check it
    // there too, or this assertion stops measuring the prompt at all.
    let prompt_src = include_str!("../../prompts/compaction.default.toml");
    assert!(
        !prompt_src.contains("BE EXHAUSTIVE"),
        "the continuation-document prompt must not order maximum size (#1930)"
    );
}

// ---------------------------------------------------------------------------
// The post-generation trim guard (#1930, part 2).
//
// The prompt now ASKS for a 3 000-token document. Asking is not enforcing: on
// 2026-10-04 the live markers read a mean of 27 831 B (max 69 154 B, 208 of 210
// over budget), because a 40 000-token output allowance sat against a 9 000
// -token input reserve and nothing trimmed the result. `enforce_summary_budget`
// is that trimmer, and these tests pin its contract.
// ---------------------------------------------------------------------------

/// A tight budget for the fixture below: large enough that the must-keep blocks
/// fit, small enough that the bulk sections cannot.
///
/// Sized with margin rather than near the trimmed result: the fixture is
/// ~33.5 KB (~8 300 tokens), the guard trims it to ~1.4 KB (~360 tokens), and
/// the assertion is that it lands UNDER the budget. Pinning the budget at the
/// trimmed size would make the test a coin-flip on the tokenizer's exact ratio
/// (a red gate costs a whole CI cycle); 1 000 still forces every bulk section
/// out, so the guard is exercised exactly as intended.
const TIGHT_BUDGET: usize = 1_000;

/// A document shaped like the real one: small load-bearing blocks, large bulk.
fn oversized_summary() -> String {
    let bulk = |label: &str| {
        format!(
            "## {label}\n{}",
            "the summariser recorded this in great detail, at length, twice over, \
             with file paths, line numbers and quoted code, because it was told to be \
             exhaustive and nothing ever trimmed it. "
                .repeat(30)
        )
    };

    format!(
        "CRITICAL: The context window is at 91% capacity.\n\
         You are creating a COMPREHENSIVE CONTINUATION DOCUMENT.\n\n\
         ## 0. IMMEDIATE TASK (CRITICAL — MOST IMPORTANT SECTION)\n\
         **Obligation status: OPEN**\n\
         CONTINUE THIS TASK: finish the trim guard. Do NOT deviate.\n\n\
         {}\n{}\n{}\n{}\n{}\n{}\n\n\
         ## 7. Recovery Playbook\n\
         Run `git log --oneline -3` and read the plan file.\n\n\
         ## 8. Next Step\n\
         Add the guard, then commit it.\n\n\
         ## 9. Continuation Message\n\
         Picking the guard back up right now.\n\n\
         ## 10. Context Manifest (MANDATORY MACHINE-READABLE BLOCK)\n\
         ```context-manifest\n\
         active_skills:\n  - opencrabs-dev/editor.md\n\
         discard_skills:\n  - meta-factory\n\
         required_tools:\n  - plan\n\
         ```\n",
        bulk("1. Chronological Analysis"),
        bulk("2. Files Modified"),
        bulk("3. User Preferences & Constraints"),
        bulk("4. Errors & Corrections"),
        bulk("5. All User Messages"),
        bulk("6. Pending Tasks"),
    )
}

/// AC2 — a forced compaction under a tight budget keeps the two blocks a woken
/// agent cannot recover from anywhere else: the §0 obligation status and a
/// parseable `context-manifest` fence.
#[test]
fn a_trimmed_document_keeps_its_obligation_status_and_manifest_fence() {
    let oversized = oversized_summary();
    let before = crate::brain::tokenizer::count_tokens(&oversized);
    assert!(
        before > TIGHT_BUDGET,
        "the fixture must actually exceed the tight budget ({before} vs {TIGHT_BUDGET}), \
         or the guard is never exercised and this test proves nothing"
    );

    let trimmed = AgentService::enforce_summary_budget(oversized.clone(), TIGHT_BUDGET);
    let after = crate::brain::tokenizer::count_tokens(&trimmed);

    assert!(
        after < before,
        "the guard must drop content when the document is over budget ({before} -> {after})"
    );
    assert!(
        after <= TIGHT_BUDGET,
        "the trimmed document must fit the budget it was given ({after} > {TIGHT_BUDGET}):\n{trimmed}"
    );
    assert!(
        parse_context_manifest(&trimmed).is_some(),
        "the trimmed document must still carry a parseable context-manifest fence:\n{trimmed}"
    );
    assert!(
        trimmed.to_lowercase().contains("obligation status"),
        "the trimmed document must still carry the §0 obligation-status line:\n{trimmed}"
    );
    // And the bulk really was what went — a guard that keeps everything and
    // merely rewrites whitespace would satisfy none of the above.
    assert!(
        !trimmed.contains("## 1. Chronological Analysis\nthe summariser recorded"),
        "a bulk section's body must be dropped whole, not left in place:\n{trimmed}"
    );
}

/// A document that already fits is returned byte-for-byte: the guard is a
/// no-op on the normal path, so it cannot be blamed for reshaping summaries.
#[test]
fn a_document_within_budget_is_returned_unchanged() {
    let doc = "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n\n\
               ## 10. Context Manifest\n```context-manifest\n\
               active_skills:\n  - opencrabs-dev\n```\n";
    let out = AgentService::enforce_summary_budget(
        doc.to_string(),
        COMPACTION_SUMMARY_MAX_TOKENS as usize,
    );
    assert_eq!(
        out, doc,
        "an under-budget document must pass through untouched"
    );
}

/// The guard ships an over-budget document rather than cut the obligation out.
///
/// When the must-keep blocks alone exceed the budget there is nothing safe to
/// trim: silently deleting §0 would leave the woken agent with no task at all,
/// which is strictly worse than a large document. The guard must WARN and keep
/// them (log line `must-keep sections alone are N tokens`).
#[test]
fn the_guard_keeps_the_obligation_rather_than_trim_it() {
    let doc = format!(
        "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n{}\n\n\
         ## 10. Context Manifest\n```context-manifest\n\
         active_skills:\n  - opencrabs-dev\n```\n",
        "CONTINUE THIS TASK: keep going. ".repeat(400)
    );
    let out = AgentService::enforce_summary_budget(doc, 100);

    assert!(
        out.to_lowercase().contains("obligation status"),
        "the obligation status must survive even when it alone busts the budget"
    );
    assert!(
        parse_context_manifest(&out).is_some(),
        "the manifest fence must survive even when the budget cannot be met"
    );
}

/// The guard runs BEFORE the #482 artifact correction, inside the summariser.
///
/// Order matters: the correction is appended after trimming, so a correction can
/// never be trimmed away — and a correction that was trimmed would be the exact
/// silent-failure mode #482 exists to prevent.
#[test]
fn the_guard_runs_before_the_artifact_correction() {
    let src = include_str!("../brain/agent/service/context.rs");
    let fn_start = src
        .find("pub(super) async fn compute_compaction_summary(")
        .expect("compute_compaction_summary must exist");
    // Scope the search to the FUNCTION BODY. A whole-file `find` cannot tell
    // WHICH call site it found: #934 added a second, legitimate
    // `enforce_summary_budget` call in `finalize_continuation_document`, which
    // is defined ABOVE this function — so the unscoped search returned the
    // decoration guard and then asserted it lived inside the summariser.
    // Measured 2026-11-21: the PR-lane gate went RED on `fb17e4f62` for exactly
    // that reason while the real pair was intact.
    let after = &src[fn_start..];
    let body_end = after
        .find("\n    }\n")
        .expect("compute_compaction_summary must have a body");
    let body = &after[..body_end];

    let guard = body
        .find("Self::enforce_summary_budget(")
        .expect("compute_compaction_summary must call the budget guard (#1930)");
    let correction = body
        .find("Self::flag_unbacked_artifacts(summary, &snapshot_messages)")
        .expect("the #482 artifact correction must still run");
    assert!(
        guard < correction,
        "the budget guard must run BEFORE the #482 artifact correction, so a \
         correction is never trimmed away (#1930)"
    );
}

/// #1933 (head-protect) / budget allocation: the summariser prompt must order
/// the load-bearing blocks BEFORE the prose.
///
/// The reason changed shape with #994. The ordering was introduced against a
/// `MaxTokens` tail cut (measured 2026-10-05: 48 continuation documents stopped
/// at `MaxTokens (output 5500 / reasoning 0)`, and with §10 mandated "At the
/// very end" the cut removed exactly the fence the harness needs). Since #994 a
/// cut document is DISCARDED WHOLE and a truncated-summary notice is welded in
/// its place, so no placement survives a cut — the ordering now exists to keep
/// the document SHORT enough not to be cut at all: the summariser writes
/// sequentially, so the cheap load-bearing blocks go first and consume the
/// budget first, and §1 Chronological Analysis — the longest, most expendable
/// section — goes last and absorbs the squeeze.
///
/// The ordering lives inside the continuation-document body, built in an
/// async fn that needs a provider — so, like the guard-order test above, this
/// reads the text. Since #929 that text is the compiled-in prompt set
/// (`prompts/compaction.default.toml`), which is exactly what the summariser
/// is handed when no profile override is present.
#[test]
fn the_prompt_emits_the_must_keep_blocks_before_the_prose() {
    let src = include_str!("../../prompts/compaction.default.toml");
    let start = src
        .find("body = \"\"\"")
        .expect("the summariser prompt must carry a body template");
    let end = start
        + src[start..]
            .find("\nbudget_directive = ")
            .expect("the body template must close before budget_directive");
    let prompt = &src[start..end];

    let pos = |needle: &str| {
        prompt
            .find(needle)
            .unwrap_or_else(|| panic!("the summariser prompt must contain {needle:?}"))
    };

    let s0 = pos("## 0. IMMEDIATE TASK");
    let manifest = pos("## 10. Context Manifest");
    let s7 = pos("## 7. Recovery Playbook");
    let s8 = pos("## 8. Next Step");
    let s9 = pos("## 9. Continuation Message");
    let s2 = pos("## 2. Files Modified");
    let s3 = pos("## 3. User Preferences");
    let s4 = pos("## 4. Errors");
    let s5 = pos("## 5. All User Messages");
    let s6 = pos("## 6. Pending Tasks");
    let s1 = pos("## 1. Chronological Analysis");

    assert!(s0 < manifest, "§0 (the obligation) must be emitted first");
    assert!(
        manifest < s7 && s7 < s8,
        "the must-keep blocks must be emitted 0 -> manifest -> §7 -> §8 (#1933)"
    );
    // §9 is the message the USER reads on wake, so it belongs with the
    // load-bearing blocks — above the prose, not below it: written first, it
    // spends its budget before the expensive prose can crowd it out.
    assert!(
        s8 < s9,
        "§9 (the continuation message) must be emitted above the prose: it is cheap \
         and load-bearing, so it must be written before the prose spends the budget (#934)"
    );
    assert!(
        s9 < s1 && s9 < s2 && s9 < s3 && s9 < s5 && s9 < s6,
        "§9 must precede every prose section (§1-§6) (#934)"
    );
    assert!(s8 < s1, "§7/§8 must precede the prose (§1-§6) (#1933)");
    assert!(
        manifest < s1,
        "the `context-manifest` fence must be emitted AHEAD of the prose (§1-§6): \
         it is cheap and load-bearing, so it is written before the prose (#1933)"
    );
    // The prose runs in NUMERIC order (§2 -> §3 -> §4 -> §5 -> §6) with §1
    // Chronological Analysis LAST, because §1 is the longest and most
    // expendable section: written last, it is the section that absorbs the
    // budget squeeze when the document runs long (#934, re-justified by #994 —
    // the ordering now keeps the document short enough not to be cut, since a
    // cut discards the whole document).
    assert!(
        s2 < s3 && s3 < s4 && s4 < s5 && s5 < s6 && s6 < s1,
        "the prose must run in numeric order with §1 LAST (§2 -> §3 -> §4 -> §5 -> §6 -> §1), \
         so §1 Chronological Analysis absorbs the budget squeeze (#934)"
    );
    assert!(
        !prompt.contains("At the very end"),
        "§10 must no longer send the manifest to the very end of the document: \
         that is the placement the MaxTokens cut removed (#1933)"
    );
}

/// #934: §9 must survive the structural trimmer by being in the must-keep set.
/// Without that, the trimmer's size-descending order reached §9 second, right
/// after §1, and destroyed the wake-up message while the prose the sessions
/// ranked least important survived. Since #994 this guard is the ONLY thing
/// protecting §9: a cut document is discarded whole, so no position in the
/// prompt can save it.
#[test]
fn the_continuation_message_is_never_trimmed() {
    let doc = concat!(
        "**Obligation status: OPEN**\n\n",
        "## 0. IMMEDIATE TASK\nDo the thing.\n\n",
        "## 7. Recovery Playbook\nUse session_search.\n\n",
        "## 8. Next Step\nRead the file.\n\n",
        "## 9. Continuation Message\n**Beep!** I remember the phantom slugs.\n\n",
        "## 1. Chronological Analysis\n",
    )
    .to_string()
        + &"We walked through a great many tasks in order. ".repeat(400);

    let out = AgentService::enforce_summary_budget(doc, 500);

    assert!(
        out.contains("## 9. Continuation Message") && out.contains("I remember the phantom slugs"),
        "§9 must survive the trim intact: it is the message the user reads first \
         on wake (#934). Got: {out}"
    );
    assert!(
        !out.contains("We walked through a great many tasks"),
        "§1 Chronological Analysis must be the section the cut consumes (#934)"
    );
}

/// Regression (#934, re-justified by #994): the shipped prompt writes its
/// sections `0 -> 10 -> 7 -> 8 -> 9 -> 2 -> 3 -> 4 -> 5 -> 6 -> 1`.
///
/// Two properties, neither of which the rest of the suite pins on its own:
///
/// 1. **§1 Chronological Analysis is the FINAL section.** #934 scrambled the
///    prose to `2 -> 4 -> 6 -> 5 -> 3 -> 1` so that a `MaxTokens` tail cut would
///    eat §1 first. #994 removed that threat at the root — a cut document is
///    DISCARDED whole and a notice is welded in its place — so nothing survives
///    by position. What survives is BUDGET ALLOCATION: the summariser writes
///    sequentially, so the section written last is the one squeezed when the
///    document runs long, and that must be §1. The prose above it should be in
///    its natural numeric order rather than #934's scramble.
/// 2. **§9 is in the trimmer's must-keep SET, not merely written early.** With
///    #994 the set is the only thing standing between §9 and the trimmer, so it
///    is asserted behaviourally: a document in the new order, with §9 the
///    smallest block and §1 the largest, must lose §1 and keep §9.
#[test]
fn the_prompt_writes_section_one_last_and_section_nine_is_never_trimmed() {
    let src = include_str!("../../prompts/compaction.default.toml");
    let open = "body = \"\"\"";
    let body_start = src
        .find(open)
        .expect("the summariser prompt must carry a body template")
        + open.len();
    let body_end = body_start
        + src[body_start..]
            .find("\nbudget_directive = ")
            .expect("the body template must close before budget_directive");
    let body = &src[body_start..body_end];

    let expected = [
        "## 0. IMMEDIATE TASK",
        "## 10. Context Manifest",
        "## 7. Recovery Playbook",
        "## 8. Next Step",
        "## 9. Continuation Message",
        "## 2. Files Modified",
        "## 3. User Preferences",
        "## 4. Errors",
        "## 5. All User Messages",
        "## 6. Pending Tasks",
        "## 1. Chronological Analysis",
    ];
    let mut found: Vec<(usize, &str)> = expected
        .iter()
        .map(|heading| {
            let at = body
                .find(heading)
                .unwrap_or_else(|| panic!("the summariser prompt must contain {heading:?}"));
            (at, *heading)
        })
        .collect();
    found.sort_by_key(|(at, _)| *at);
    let emitted: Vec<&str> = found.iter().map(|(_, heading)| *heading).collect();

    assert_eq!(
        emitted,
        expected.to_vec(),
        "the prompt must emit 0 -> 10 -> 7 -> 8 -> 9 -> 2 -> 3 -> 4 -> 5 -> 6 -> 1: the cheap \
         load-bearing blocks first (they spend the budget first), the prose in numeric order, \
         and §1 Chronological Analysis LAST so it absorbs the squeeze (#934, #994)"
    );
    assert_eq!(
        emitted.last(),
        Some(&"## 1. Chronological Analysis"),
        "§1 Chronological Analysis must be the FINAL section — written last, it is the \
         longest and most expendable block, so it is the one the budget squeeze hits (#934)"
    );

    let doc = concat!(
        "**Obligation status: OPEN**\n\n",
        "## 0. IMMEDIATE TASK\nDo the thing.\n\n",
        "## 7. Recovery Playbook\nUse session_search.\n\n",
        "## 8. Next Step\nRead the file.\n\n",
        "## 9. Continuation Message\n**Beep!** Section nine still remembers.\n\n",
        "## 2. Files Modified\n",
    )
    .to_string()
        + &"prompts/compaction.default.toml was edited in place. ".repeat(200)
        + "\n\n## 3. User Preferences\nNumeric order.\n\n"
        + "## 4. Errors\nNone.\n\n"
        + "## 5. All User Messages\nOne.\n\n"
        + "## 6. Pending Tasks\nShip it.\n\n"
        + "## 1. Chronological Analysis\n"
        + &"We walked through a great many tasks in order. ".repeat(400);

    let out = AgentService::enforce_summary_budget(doc, TIGHT_BUDGET);

    assert!(
        out.contains("## 9. Continuation Message") && out.contains("Section nine still remembers"),
        "§9 must survive the trim: since #994 the must-keep set is the ONLY thing keeping the \
         wake-up message alive, so a §9 that falls out of it is silently destroyed. Got: {out}"
    );
    assert!(
        !out.contains("We walked through a great many tasks"),
        "§1 Chronological Analysis must be the section the trim consumes (#934). Got: {out}"
    );
}

/// #934: harness decoration must survive the trimmer even when it is appended
/// AFTER a trimmable section.
///
/// The plan block, the live roster and the documents list are all UNNUMBERED
/// `##` headings. Splitting the document only on `## N.` absorbed them into the
/// span of whichever numbered section preceded them, so stubbing that section
/// destroyed them — the trimmer reaching exactly what its own contract calls
/// unreachable. Production masked the bug because its last numbered section is
/// the manifest (§10, must-keep); this fixture ends on a trimmable §1.
#[test]
fn harness_decoration_survives_a_trim_that_ends_on_a_trimmable_section() {
    let doc = concat!(
        "**Obligation status: OPEN**\n\n",
        "## 0. IMMEDIATE TASK\nDo the thing.\n\n",
        "## 9. Continuation Message\n**Beep!** Still here.\n\n",
        "## 1. Chronological Analysis\n",
    )
    .to_string()
        + &"We walked through a great many tasks in order. ".repeat(400)
        + "\n## PLAN STATE (harness)\nSTATUS: ACTIVE\n\n\
           ## Documents read pre-compaction\n- /tmp/law.md (12 lines)\n";

    let out = AgentService::enforce_summary_budget(doc, 500);

    assert!(
        !out.contains("We walked through a great many tasks"),
        "the trimmable §1 must be the section the cut consumes (#934). Got: {out}"
    );
    assert!(
        out.contains("## PLAN STATE (harness)") && out.contains("STATUS: ACTIVE"),
        "the plan block is harness decoration and must never be trimmed (#934). Got: {out}"
    );
    assert!(
        out.contains("## Documents read pre-compaction") && out.contains("/tmp/law.md"),
        "the documents list is harness decoration and must never be trimmed (#934). Got: {out}"
    );
}

/// #934: the budget must bound the WHOLE document, decoration included.
///
/// `compute_compaction_summary` enforces the budget on the model's output, but
/// the plan block, the live sub-agent roster and the documents list are
/// appended by the CALLER, after that guard has already returned. So a
/// summary that fits the budget became an over-budget document the moment it
/// was decorated, and the overrun grew with the roster. This pins the fix: a
/// near-budget summary plus decoration lands back under the budget, and the
/// decoration itself survives because it is must-keep.
#[tokio::test]
async fn finalize_bounds_the_decorated_document() {
    let budget =
        crate::brain::agent::service::request_budget::compaction_summary_output_tokens(None)
            as usize;

    // Enough decoration to matter: each document contributes a path line.
    // Enough decoration to matter: each document contributes a path line. The
    // count is BOUNDED, because the documents block is must-keep (#831) and the
    // guard cannot trim it away — with enough documents the must-keep floor
    // alone exceeds the budget and the guard correctly refuses, warning
    // "must-keep sections alone are N tokens". That is a real limitation, not a
    // defect, so this fixture must keep decoration small enough to fit inside
    // the headroom the trim is expected to recover.
    let dir = std::env::temp_dir().join(format!("oc934-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let sid = uuid::Uuid::new_v4();
    for i in 0..8 {
        let path = dir.join(format!(
            "document-with-a-long-name-{i:02}-for-budget-pressure.md"
        ));
        std::fs::write(&path, "line\n".repeat(5)).unwrap();
        crate::brain::tools::read_state::mark_document_read(sid, &path);
    }

    // A summary that fits on its own, with a fat trimmable §1. The body is
    // grown against the REAL tokenizer so the fixture lands just under the
    // budget without guessing at chars-per-token.
    let base = concat!(
        "**Obligation status: OPEN**\n\n",
        "## 0. IMMEDIATE TASK\nDo the thing.\n\n",
        "## 7. Recovery Playbook\nUse session_search.\n\n",
        "## 8. Next Step\nRead the file.\n\n",
        "## 9. Continuation Message\n**Beep!** Still here.\n\n",
        "## 1. Chronological Analysis\n",
    )
    .to_string();
    let mut summary = base;
    while crate::brain::tokenizer::count_tokens(&summary) < budget - 120 {
        summary.push_str("A great many tasks were walked through in order. ");
    }

    let undecorated = crate::brain::tokenizer::count_tokens(&summary);
    assert!(
        undecorated <= budget,
        "the fixture must FIT the budget before decoration, else it proves nothing: {undecorated} > {budget}"
    );

    let decorated = {
        let opts = crate::brain::agent::service::context::CompactionDecorateOpts {
            session_id: sid,
            plan_session: None,
            harness: Default::default(),
            tail_messages: None,
        };
        AgentService::decorate_compaction_summary(summary.clone(), &opts).await
    };
    let decorated_tokens = crate::brain::tokenizer::count_tokens(&decorated);
    assert!(
        decorated_tokens > budget,
        "the fixture must be pushed OVER budget by decoration, else it proves nothing: \
         {decorated_tokens} <= {budget}"
    );

    let out = {
        let opts = crate::brain::agent::service::context::CompactionDecorateOpts {
            session_id: sid,
            plan_session: None,
            harness: Default::default(),
            tail_messages: None,
        };
        AgentService::finalize_continuation_document(summary, &opts, budget as u32).await
    };
    let final_tokens = crate::brain::tokenizer::count_tokens(&out);

    assert!(
        final_tokens <= budget,
        "the decorated document must land back under the budget (#934): {final_tokens} > {budget}"
    );
    assert!(
        out.contains("## Documents read pre-compaction"),
        "decoration is must-keep and must survive the trim (#934). Got: {out}"
    );
    assert!(
        out.contains("Still here"),
        "§9 must survive the trim (#934). Got: {out}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// #934: both compaction paths must decorate THROUGH the budget guard. A call
/// site that goes back to bare `decorate_compaction_summary` silently restores
/// the unbudgeted overrun, and no runtime test of the guard would notice.
#[test]
fn both_compaction_paths_bound_the_decorated_document() {
    let context_src = include_str!("../brain/agent/service/context.rs");
    let background_src = include_str!("../brain/agent/service/compaction.rs");

    // Whitespace-insensitive, because rustfmt breaks the call across lines as
    // soon as the argument list grows — and a literal needle then reports "not
    // called" for a call site that is plainly there. Measured: this test went
    // RED on its own commit `5a843faa5` for exactly that reason, while
    // `context.rs:803` held the call in multi-line form.
    fn squeeze(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    assert!(
        squeeze(context_src).contains("Self::gate_finalized_continuation_document("),
        "the synchronous `/compact` path must finalise through the budget guard (#934, #1018)"
    );
    assert!(
        squeeze(background_src).contains("Self::gate_finalized_continuation_document("),
        "the background compaction path must finalise through the budget guard (#934, #1018)"
    );
    // The guard must live in finalize, not merely exist somewhere.
    let finalize_at = context_src
        .find("pub(crate) async fn finalize_continuation_document(")
        .expect("finalize_continuation_document must exist (#934)");
    let after = &context_src[finalize_at..];
    let body_end = after.find("\n    }\n").expect("finalize must have a body");
    assert!(
        after[..body_end].contains("enforce_summary_budget("),
        "finalize must call enforce_summary_budget on the DECORATED document (#934)"
    );
}

/// #1069 — the head-cut path must GATE its document, never weld it in.
///
/// It was the one summariser path calling `finalize_continuation_document`
/// directly, so a thin document — no §0, no manifest — became the summary of
/// the span it replaced, and nothing downstream could tell. The other two paths
/// gate; this keeps the third from drifting back.
#[test]
fn head_cut_path_gates_its_document() {
    let src = include_str!("../brain/agent/service/context.rs");
    let start = src
        .find("pub(super) async fn compact_head_chunk(")
        .expect("compact_head_chunk must exist (#996)");
    let rest = &src[start..];
    let end = rest
        .find("\n    }\n")
        .expect("compact_head_chunk must have a body");
    let body: String = rest[..end].chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        body.contains("Self::gate_finalized_continuation_document("),
        "the head-cut path must gate its document (#1069)"
    );
    assert!(
        !body.contains("Self::finalize_continuation_document("),
        "the head-cut path still welds an ungated document in (#1069)"
    );
}

// ---------------------------------------------------------------------------
// The soak test (#1930, step 5) — the gate that would have caught #474.
//
// #474 was a compaction SPIRAL: each continuation document was fed back into
// the next summarisation request, so the document grew round over round
// (measured max 146 KB on 2026-09-21). #1649 (delta scoping) stopped the
// growth, but nothing capped the SIZE: the 2026-10-04 live read is a mean of
// 27 831 B, max 69 154 B, 208 of 210 markers over the ~11.7 KB target. This
// test drives five rounds and pins both properties at once.
//
// It is a RUNTIME falsifier, not merely a compile one: the raw rounds are
// asserted to be over budget, so a build without the guard (where the raw
// document would be the output) fails the boundedness assertion — not just
// the build.
// ---------------------------------------------------------------------------

/// Round `n`'s raw continuation document — the spiral's shape: every round
/// larger than the last, and every one far over budget.
fn summary_of_round(round: usize) -> String {
    let repeats = 200 + round * 200;
    let bulk = "the summariser recorded this in great detail, at length, twice over, \
                with file paths, line numbers and quoted code. "
        .repeat(repeats);
    format!(
        "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n\
         CONTINUE THIS TASK: keep going.\n\n\
         ## 1. Chronological Analysis\n{bulk}\n\n\
         ## 2. Files Modified\n{bulk}\n\n\
         ## 7. Recovery Playbook\nRun `git log --oneline -3`.\n\n\
         ## 8. Next Step\nCommit the guard.\n\n\
         ## 10. Context Manifest\n```context-manifest\n\
         active_skills:\n  - opencrabs-dev/editor.md\n```\n"
    )
}

#[test]
fn five_forced_compactions_stay_bounded() {
    let budget = COMPACTION_SUMMARY_MAX_TOKENS as usize;
    let ceiling = budget + budget / 10; // budget x 1.1

    let mut raw_sizes = Vec::new();
    let mut out_sizes = Vec::new();

    for round in 0..5 {
        let raw = summary_of_round(round);
        let raw_tokens = crate::brain::tokenizer::count_tokens(&raw);

        // The pre-fix reality: the raw document is over budget in every round.
        // If this stops holding, the fixture has gone slack and the guard would
        // be a no-op on it — the test would prove nothing.
        assert!(
            raw_tokens > budget,
            "round {round}: the raw document must exceed the budget \
             ({raw_tokens} vs {budget}), or the guard is never exercised"
        );

        let out = AgentService::enforce_summary_budget(raw, budget);
        let out_tokens = crate::brain::tokenizer::count_tokens(&out);

        assert!(
            out_tokens <= ceiling,
            "round {round}: the guarded document must fit budget x1.1 \
             ({out_tokens} > {ceiling}) — this is the #474 spiral, uncapped"
        );

        raw_sizes.push(raw_tokens);
        out_sizes.push(out_tokens);
    }

    // The spiral's shape, asserted on the INPUT side: the raw rounds grow.
    for w in raw_sizes.windows(2) {
        assert!(
            w[1] > w[0],
            "the fixture's raw rounds must grow round over round: {raw_sizes:?}"
        );
    }

    // ...and the property the fix exists to provide: the OUTPUT series does not
    // grow. Pre-fix this is exactly `raw_sizes` (the guard is absent, so the raw
    // document is the output), which grows monotonically — so this assertion is
    // what fails on the base commit.
    assert!(
        !out_sizes.windows(2).all(|w| w[1] > w[0]),
        "the guarded series must not grow monotonically round over round \
         (pre-fix it did: {out_sizes:?})"
    );
    assert!(
        out_sizes.iter().all(|&s| s <= ceiling),
        "every guarded round must be bounded ({out_sizes:?} vs ceiling {ceiling})"
    );
}

// ---------------------------------------------------------------------------
// Visibility (#1933): a SHORT document can still be INCOMPLETE.
//
// The guard used to return early when `before <= budget`, so the one failure
// that removes the load-bearing blocks — a summariser cut at source
// (`stop_reason = MaxTokens`) — was exactly the one it never inspected. The
// first real compaction on the live box after #1930 shipped wrote a 4 134-byte
// marker with no `context-manifest` fence at all: under budget, and unseen.
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct EventCapture {
    events: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

impl EventCapture {
    fn warns(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(level, _)| level == "WARN")
            .map(|(_, message)| message.clone())
            .collect()
    }
}

impl<S: tracing::Subscriber> Layer<S> for EventCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        self.events.lock().unwrap().push((
            event.metadata().level().to_string(),
            visitor.message.unwrap_or_default(),
        ));
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

/// A fence-less document that FITS the budget must still WARN.
///
/// This is the live regression inverted: the marker that lost its fence was
/// under budget, so the old guard returned without looking.
#[test]
fn an_under_budget_document_without_a_fence_warns() {
    let doc = "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n\
               CONTINUE THIS TASK: it was cut before the manifest was written.\n";
    let tokens = crate::brain::tokenizer::count_tokens(doc);
    assert!(
        tokens <= COMPACTION_SUMMARY_MAX_TOKENS as usize,
        "the fixture must fit the budget ({tokens} > {}), or it takes the trim \
         path and proves nothing about the early return (#1933)",
        COMPACTION_SUMMARY_MAX_TOKENS
    );

    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let out = tracing::subscriber::with_default(subscriber, || {
        AgentService::enforce_summary_budget(
            doc.to_string(),
            COMPACTION_SUMMARY_MAX_TOKENS as usize,
        )
    });

    assert_eq!(
        out, doc,
        "an under-budget document is still returned unchanged"
    );
    let warns = capture.warns();
    assert!(
        warns.iter().any(|m| m.contains("context-manifest")),
        "a fence-less under-budget document must WARN (#1933); captured: {warns:?}"
    );
}

/// A complete under-budget document stays silent: the new check must not turn
/// every normal compaction into a warning.
#[test]
fn a_complete_under_budget_document_does_not_warn() {
    let doc = "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n\
               CONTINUE THIS TASK: keep going.\n\n\
               ## 10. Context Manifest\n```context-manifest\n\
               active_skills:\n  - opencrabs-dev\n```\n";
    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let _out = tracing::subscriber::with_default(subscriber, || {
        AgentService::enforce_summary_budget(
            doc.to_string(),
            COMPACTION_SUMMARY_MAX_TOKENS as usize,
        )
    });

    assert!(
        capture.warns().is_empty(),
        "a complete under-budget document must not warn; captured: {:?}",
        capture.warns()
    );
}

/// A `MaxTokens` stop is a truncated document, whatever its token count reads.
#[test]
fn a_maxtokens_stop_warns_that_the_document_is_truncated() {
    let usage = crate::brain::provider::TokenUsage {
        output_tokens: 3_000,
        reasoning_tokens: 1_842,
        ..Default::default()
    };

    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    tracing::subscriber::with_default(subscriber, || {
        AgentService::warn_if_summary_truncated(
            Some(crate::brain::provider::StopReason::MaxTokens),
            &usage,
        );
    });

    let warns = capture.warns();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("MaxTokens") && m.contains("#1933")),
        "a MaxTokens stop must WARN that the document is truncated (#1933); captured: {warns:?}"
    );
}

/// A normal end-of-turn stop is not a truncation and must not warn.
#[test]
fn an_endturn_stop_does_not_warn() {
    let usage = crate::brain::provider::TokenUsage::default();
    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    tracing::subscriber::with_default(subscriber, || {
        AgentService::warn_if_summary_truncated(
            Some(crate::brain::provider::StopReason::EndTurn),
            &usage,
        );
    });

    assert!(
        capture.warns().is_empty(),
        "an EndTurn stop is not a truncation; captured: {:?}",
        capture.warns()
    );
}

// ---------------------------------------------------------------------------
// #1933 (head-protect, end to end): the ordering the prompt mandates is what
// decides whether the manifest fence survives a naive TAIL cut. The pair below
// is the discriminating test — the same content, the same cut, opposite
// outcomes — because a fixture that only restates the new order could never
// fail. Since #994 the binary DISCARDS a cut document outright, so this pair
// now documents the ordering's original contract rather than the live failure
// mode; the fence-before-prose placement it pins is still the mandated one.
// ---------------------------------------------------------------------------

/// A large continuation document in the MANDATED order: §0, the §10 manifest
/// fence, §7, §8, §9, then the bulk prose with §1 last. Small head, large tail.
fn head_protected_document() -> String {
    let prose = |label: &str| {
        format!(
            "## {label}\n{}\n\n",
            "the summariser recorded this at length. ".repeat(200)
        )
    };
    format!(
        "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n\
         CONTINUE THIS TASK: keep going.\n\n\
         ## 10. Context Manifest\n```context-manifest\n\
         active_skills:\n  - opencrabs-dev\n```\n\n\
         ## 7. Recovery Playbook\nRun `git log --oneline -3`.\n\n\
         ## 8. Next Step\nCommit the guard.\n\n\
         ## 9. Continuation Message\nPicking it back up.\n\n\
         {}{}{}{}{}{}",
        prose("2. Files Modified"),
        prose("3. User Preferences & Constraints"),
        prose("4. Errors & Corrections"),
        prose("5. All User Messages"),
        prose("6. Pending Tasks"),
        prose("1. Chronological Analysis"),
    )
}

/// The SAME content in the PRE-FIX order: §10 "at the very end". The control
/// arm — a tail cut must be able to remove the fence here, or the test above
/// discriminates nothing. Deliberately left in the old shape: it is the
/// negative arm, and its whole job is to be the placement that loses.
fn manifest_last_document() -> String {
    let prose = |label: &str| {
        format!(
            "## {label}\n{}\n\n",
            "the summariser recorded this at length. ".repeat(200)
        )
    };
    format!(
        "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\n\
         CONTINUE THIS TASK: keep going.\n\n\
         ## 7. Recovery Playbook\nRun `git log --oneline -3`.\n\n\
         ## 8. Next Step\nCommit the guard.\n\n\
         {}{}{}{}{}{}\
         ## 9. Continuation Message\nPicking it back up.\n\n\
         ## 10. Context Manifest\n```context-manifest\n\
         active_skills:\n  - opencrabs-dev\n```\n",
        prose("1. Chronological Analysis"),
        prose("2. Files Modified"),
        prose("3. User Preferences & Constraints"),
        prose("4. Errors & Corrections"),
        prose("5. All User Messages"),
        prose("6. Pending Tasks"),
    )
}

/// A tail cut — the `MaxTokens` failure — keeps the manifest fence only when
/// the head is protected. Both arms take the identical cut.
#[test]
fn a_maxtokens_cut_keeps_the_manifest_only_when_the_head_is_protected() {
    let head = head_protected_document();
    let old = manifest_last_document();
    // Both fixtures are the same size, so a cut at the same FRACTION is the
    // same cut in bytes: whatever the model wrote last is what is lost.
    let cut = |d: &str| d[..d.len() / 2].to_string();

    let cut_head = cut(&head);
    let cut_old = cut(&old);

    assert!(
        parse_context_manifest(&cut_head).is_some(),
        "a tail cut of a head-protected document must still carry the \
         context-manifest fence (#1933)"
    );
    assert!(
        cut_head.to_lowercase().contains("obligation status"),
        "§0 (the obligation) must survive the same cut (#1933)"
    );
    // The control: the pre-fix ordering loses the fence to the SAME cut. If
    // this ever stops holding, the fixture has gone slack and the assertion
    // above proves nothing about the ordering.
    assert!(
        parse_context_manifest(&cut_old).is_none(),
        "the control arm (manifest last) must LOSE the fence to the same cut, \
         or this test cannot distinguish the two orderings"
    );
}

/// (b) A document with no fence resolves to the default manifest AND warns,
/// naming the `required_tools` it could not derive.
#[test]
fn resolve_context_manifest_warns_and_defaults_on_a_missing_fence() {
    let doc = "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\nno fence here\n";

    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let manifest = tracing::subscriber::with_default(subscriber, || resolve_context_manifest(doc));

    assert!(
        manifest.active_skills.is_empty() && manifest.discard_skills.is_empty(),
        "the fallback must be keep-all-active: discard none, re-activate none"
    );
    assert!(
        manifest.required_tools.is_empty(),
        "required_tools is not derivable from a document that never carried the fence"
    );
    let warns = capture.warns();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("context-manifest") && m.contains("required_tools")),
        "the substitution must WARN and name the empty required_tools (#1933); \
         captured: {warns:?}"
    );
}

/// (c) A document cut at source is VISIBLE: the `MaxTokens` stop surfaces the
/// existing truncation WARN, and the head-protected fence still parses after
/// the trim — degradation reported, payload intact.
#[test]
fn a_cut_document_surfaces_the_truncation_warn_and_keeps_its_fence() {
    let doc = head_protected_document();
    let cut = doc[..doc.len() / 2].to_string();

    let usage = crate::brain::provider::TokenUsage {
        output_tokens: 5_500,
        reasoning_tokens: 0,
        ..Default::default()
    };

    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let out = tracing::subscriber::with_default(subscriber, || {
        AgentService::warn_if_summary_truncated(
            Some(crate::brain::provider::StopReason::MaxTokens),
            &usage,
        );
        AgentService::enforce_summary_budget(cut.clone(), COMPACTION_SUMMARY_MAX_TOKENS as usize)
    });

    let warns = capture.warns();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("MaxTokens") && m.contains("#1933")),
        "a document cut at source must surface the truncation WARN (#1933); \
         captured: {warns:?}"
    );
    assert!(
        parse_context_manifest(&out).is_some(),
        "the head-protected fence must survive both the cut and the trim:\n{out}"
    );
}
/// #1269 defect 4: the head-cut summariser resolves the compaction pin.
///
/// `compact_head_chunk` read `provider_for_session` and issued the request
/// with the caller's session model, so a session running `auto` sent the
/// summariser through the gateway's router: the model is chosen AFTER the
/// request is built, the per-family off-spelling in
/// `reasoning_disable::wire_for_disabled` was resolved for `"auto"`, matched
/// no family, and every sync attempt went out on a profile that HAS the pin
/// set as `provider="llm-gateway" model="auto"`. The manual and background
/// paths already call `compaction_summariser_for_session`.
#[test]
fn the_head_cut_resolves_the_summariser_pin_and_a_scoped_allowance() {
    let src = include_str!("../brain/agent/service/context.rs");
    let start = src
        .find("pub(super) async fn compact_head_chunk(")
        .expect("compact_head_chunk must exist (#996)");
    let rest = &src[start..];
    let end = rest
        .find("\n    }\n")
        .expect("compact_head_chunk must have a body");
    let body = &rest[..end];

    assert!(
        body.contains("compaction_summariser_for_session("),
        "the head-cut path must resolve the compaction summariser pin (#1269)"
    );
    assert!(
        !body.contains("provider_for_session("),
        "the head-cut path must not take the session provider unpinned (#1269)"
    );
    assert!(
        body.contains("compaction_summary_request_allowance_for("),
        "the head-cut request allowance must be derived from the chunk's own input (#1269)"
    );
    assert!(
        !body.contains("compaction_summary_request_allowance("),
        "the flat document-budget-plus-headroom allowance is the wrong number for a chunk (#1269)"
    );
}

// ---------------------------------------------------------------------------
// #1275 — the document budget is CONFIG (`[agent] compaction_summary_max_tokens`),
// not a compile-time constant.
//
// Measured 2026-12-21 (ops profile, 24 summariser attempt-end rows): the highest
// HEALTHY success read 2 989 `summary_tokens` and the three cuts read 3 071 /
// 3 088 / 3 095 — every cut landed just ABOVE the old 3 000-token wall, and the
// #1269 re-ask asked again at `max_tokens 3000`, i.e. at the same wall, so it cut
// again. A document whose natural length is ~3 100 tokens could never finish at
// 3 000, however many times it was re-asked.
// ---------------------------------------------------------------------------

/// A configured budget above the floor is honoured by EVERY derived number.
///
/// The point of the change is not "a bigger constant": it is that one setting
/// feeds the document budget, the request allowance, the prompt's
/// `{summary_budget_tokens}`, the trim guard, the retry allowance and the input
/// reserve. A value that moves some of them and not others is the 4.44x
/// disagreement of #1930 in a new coat.
#[test]
fn a_configured_budget_moves_every_derived_number() {
    let configured = Some(9_000u32);

    assert_eq!(
        resolved_compaction_summary_max_tokens(configured),
        9_000,
        "a value at or above the floor is used verbatim (#1275)"
    );
    assert_eq!(
        compaction_summary_output_tokens(configured),
        9_000,
        "the trim guard's DOCUMENT budget must be the configured value (#1275)"
    );
    assert_eq!(
        compaction_summary_request_allowance(configured),
        9_000 + COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS,
        "the request allowance must be the configured budget plus the reasoning \
         headroom (#1933 / #1275)"
    );
    assert_eq!(
        compaction_summary_input_reserve(configured),
        9_000 + COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS as usize + 1_000,
        "the input reserve must derive from the configured allowance, so the \
         reserve still COVERS the allowance (#1930 / #1275)"
    );
    assert_eq!(
        compaction_document_budget_tokens(CompactionScope::FullWindow, 100_000, configured),
        9_000,
        "a full-window pass is capped at the configured budget (#1275)"
    );
    assert_eq!(
        compaction_summary_request_allowance_for(CompactionScope::FullWindow, 100_000, configured),
        9_000 + COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS,
        "the scoped allowance must derive from the configured budget (#1275)"
    );
    // A delta scope clamps to the SAME cap: 25% of 20 000 is 5 000, which the
    // configured 9 000 allows where the old 3 000 constant would have clamped it.
    assert_eq!(
        compaction_document_budget_tokens(CompactionScope::DeltaSinceMarker, 20_000, configured),
        5_000,
        "a delta pass under the configured cap keeps its 25% share (#1014 / #1275)"
    );
    // And one ABOVE the cap clamps to the configured value, not to 3 000.
    assert_eq!(
        compaction_document_budget_tokens(CompactionScope::DeltaSinceMarker, 80_000, configured),
        9_000,
        "a delta pass over the cap clamps to the CONFIGURED budget (#1275)"
    );
}

/// The shipped default is the measured one: 6 000, above every observed cut.
#[test]
fn the_shipped_default_budget_clears_the_measured_cuts() {
    assert_eq!(
        COMPACTION_SUMMARY_MAX_TOKENS, 6_000,
        "the default moved 3 000 -> 6 000 on the 2026-12-21 measurement (#1275)"
    );
    for cut in [3_071u32, 3_088, 3_095] {
        assert!(
            COMPACTION_SUMMARY_MAX_TOKENS > cut,
            "a document that naturally ends at {cut} tokens — the observed cuts of \
             2026-12-21 — must FIT the default budget, or it cuts forever (#1275)"
        );
    }
    // The default is also what a None (key absent) resolves to, so an install
    // that never writes the key gets the measured value, not a stale constant.
    assert_eq!(
        resolved_compaction_summary_max_tokens(None),
        COMPACTION_SUMMARY_MAX_TOKENS
    );
}

/// A below-floor value is a misconfiguration: it degrades to the default AND
/// says so, so the operator meets it in the log, not in a truncated document.
#[test]
fn a_below_floor_budget_falls_back_to_the_default_and_warns() {
    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());

    let resolved = tracing::subscriber::with_default(subscriber, || {
        resolved_compaction_summary_max_tokens(Some(COMPACTION_SUMMARY_MIN_TOKENS - 1))
    });

    assert_eq!(
        resolved, COMPACTION_SUMMARY_MAX_TOKENS,
        "a below-floor budget must degrade to the shipped default, never to the \
         destructive end of the range (#1275)"
    );
    let warns = capture.warns();
    assert!(
        warns.iter().any(|m| m.contains("#1275")),
        "the fallback must WARN, naming the issue and the floor (#1275); captured: {warns:?}"
    );
}

/// The same-model re-ask carries the document budget PLUS a finishing margin.
///
/// This is defect 2 of the issue: the #1269 re-ask was sized at exactly the
/// document budget, so a document one token over the budget could never finish
/// on the retry — measured 2026-12-21 the re-ask went out at `max_tokens 3000`
/// and cut at 3 071 tokens.
#[test]
fn the_retry_allowance_adds_the_finishing_margin_to_the_budget() {
    let budget = COMPACTION_SUMMARY_MAX_TOKENS;
    let retry = compaction_summary_retry_allowance(budget);

    assert_eq!(
        retry,
        budget + COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS,
        "the re-ask must be the document budget plus the finishing margin (#1275)"
    );
    assert!(
        retry > budget,
        "a re-ask at the budget exactly is the measured defect this replaces: it \
         cannot finish a document that overruns the budget (#1269 / #1275)"
    );
    // Strictly below the FIRST attempt's allowance: the retry asks the same
    // provider for LESS than the allowance that already produced a cut, so it
    // can never be a strictly harder ask than the attempt it retries.
    assert!(
        retry < compaction_summary_request_allowance(None),
        "the re-ask ({retry}) must stay below the first attempt's allowance ({}): \
         a re-ask larger than the request that cut is the wrong direction (#1275)",
        compaction_summary_request_allowance(None)
    );
    // The margin is deliberately an order of magnitude above the largest
    // measured overshoot (95 tokens) and below the reasoning headroom. Pinned
    // at COMPILE time: two constants, so a runtime assert is a constant-value
    // assertion clippy rejects under `-D warnings` (#1275).
    const {
        assert!(
            COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS
                < COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS,
            "the finishing margin must stay BELOW the reasoning headroom, or the re-ask \
             would exceed the first attempt's allowance (#1275)"
        );
    }
    // A configured budget moves the retry with it — it is a function of the
    // budget, never of the constant.
    assert_eq!(
        compaction_summary_retry_allowance(9_000),
        9_000 + COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS,
        "the re-ask must derive from the CONFIGURED budget (#1275)"
    );
}

/// Both compaction paths carry the configured setting into the document-size
/// decisions, and neither sizes a document from the compile-time constant.
#[test]
fn both_paths_read_the_configured_budget_off_the_service() {
    let context_src = include_str!("../brain/agent/service/context.rs");
    let compaction_src = include_str!("../brain/agent/service/compaction.rs");

    for (name, src) in [
        ("context.rs", context_src),
        ("compaction.rs", compaction_src),
    ] {
        assert!(
            src.contains("self.compaction_summary_max_tokens"),
            "{name} must read the configured document budget off the service (#1275)"
        );
        assert!(
            !src.contains("COMPACTION_SUMMARY_MAX_TOKENS"),
            "{name} must not size a document from the compile-time constant: an \
             install that configures the budget would have this path disagree with \
             the others (#1275)"
        );
    }
    // The retry goes through the finishing-margin helper, never through a bare
    // `with_max_tokens(document_budget)`.
    assert!(
        context_src.contains("compaction_summary_retry_allowance("),
        "the same-model re-ask must be sized by the retry helper (#1275)"
    );
    assert!(
        context_src.contains("configured_summary_budget"),
        "compute_compaction_summary must take the configured budget, so the prompt's \
         {{summary_budget_tokens}} and the trim guard read the same number (#1275)"
    );
}

/// The prompt's `{summary_budget_tokens}` is the configured number, not 3 000.
#[test]
fn the_rendered_directive_states_a_configured_budget() {
    let directive = AgentService::compaction_budget_directive(6_000);
    assert!(
        directive.contains("6000") || directive.contains("6 000") || directive.contains("6,000"),
        "the directive must state the configured budget it enforces (#1275); got: {directive}"
    );
    let small = AgentService::compaction_budget_directive(1_500);
    assert!(
        small.contains("1500") || small.contains("1 500") || small.contains("1,500"),
        "the directive must follow the configured value, not a constant (#1275); got: {small}"
    );
    assert!(
        !directive.contains("3000") && !directive.contains("3 000") && !directive.contains("3,000"),
        "the rendered directive must not still state the retired 3 000 default (#1275); \
         got: {directive}"
    );
}
