//! Interleaved turn narration is routed into the processing-log block, not
//! delivered inside the final message (#1222).
//!
//! Measured turn: the model emitted ONE content block holding sixteen
//! progress paragraphs followed by a verdict table, with zero tool calls.
//! Because it was a single block, no `IntermediateText` event ever fired, so
//! nothing folded: the log shows `take_folded_final reclaimed nothing (flow
//! ended on empty)` and the whole 2809-char blob shipped as the answer
//! (`sendRichMessage … len=2809`), which is the narration the owner saw as
//! standalone lines in the final message.
//!
//! The fix MOVES the leading narration run into the collapsed flow block and
//! delivers the remainder. It never deletes (#760, #928/#1009): both halves
//! come back from `split_leading_narration` and both reach the reader.
//!
//! Fixtures are synthetic. The narration lines are spelled to the detector's
//! own proven positives (`brain_agent_service_phantom_test`), so these tests
//! exercise the splitter rather than quietly passing because nothing matched.

use crate::channels::telegram::intermediates::split_leading_narration;

/// Three paragraphs the phantom detectors provably recognise, then a report.
const NARRATION_THEN_TABLE: &str = "Let me check the logs and fix the issue.\n\
     \n\
     Let me verify the config before I answer.\n\
     \n\
     Let me dig into this issue.\n\
     \n\
     | # | claim | verified |\n\
     |---|---|---|\n\
     | 20 | tip reads stale ref | yes |\n\
     | 21 | receipt remedy | yes |\n";

// ─── the split fires on the measured shape ───────────────────

#[test]
fn leading_narration_is_split_from_the_deliverable() {
    let (narration, answer) =
        split_leading_narration(NARRATION_THEN_TABLE).expect("the #1222 shape must split");
    assert!(
        narration.contains("Let me check the logs"),
        "the narration run is not in the first half: {narration:?}"
    );
    assert!(
        !narration.contains("| 20 |"),
        "the table leaked into the narration half: {narration:?}"
    );
    assert!(
        answer.starts_with("| # | claim | verified |"),
        "the answer must begin at the report furniture, got {answer:?}"
    );
}

#[test]
fn the_split_loses_no_characters() {
    // MOVE, never DELETE (#760). Both halves together must account for every
    // non-whitespace character of the input, or the fix has quietly become the
    // data loss it exists to avoid.
    let (narration, answer) =
        split_leading_narration(NARRATION_THEN_TABLE).expect("shape must split");
    let squeezed = |s: &str| s.split_whitespace().collect::<String>();
    assert_eq!(
        squeezed(&format!("{narration}{answer}")),
        squeezed(NARRATION_THEN_TABLE),
        "the split dropped or duplicated characters — it must only MOVE them"
    );
}

// ─── shapes the split must leave alone ───────────────────────

#[test]
fn a_single_leading_paragraph_is_a_lede_not_a_run() {
    // One sentence of framing is how answers legitimately open. Moving it into
    // the collapsed block would hide the answer's own first line.
    let text = "Let me check the logs and fix the issue.\n\n\
        The cache keys on the request digest, so two identical requests share \
        one entry. Eviction is LRU with a 512-entry ceiling.";
    assert!(
        split_leading_narration(text).is_none(),
        "a single leading paragraph must not be treated as a narration run"
    );
}

#[test]
fn pure_narration_with_no_answer_does_not_split() {
    // Nothing to deliver means this splitter is the wrong tool: the phantom
    // path owns text that is entirely narration.
    let text = "Let me check the logs and fix the issue.\n\n\
        Let me verify the config before I answer.";
    assert!(
        split_leading_narration(text).is_none(),
        "a message with no deliverable must not split — there is nothing to deliver"
    );
}

#[test]
fn the_measured_1222_turn_splits() {
    // The actual stored content of turn `43c77674` (ship lane), abbreviated to
    // the shape that matters: a run of single-line progress notes ending on a
    // `<<bip-bwoop>>` verdict, then the verdict table and the prose that
    // follows it. This is the turn the defect was measured on, so it is the
    // one fixture that must never be allowed to stop splitting.
    //
    // Note what this fixture pins about the detector: the FIRST paragraph
    // ("HQ says four ... Reading them rather than waiting to be surprised.")
    // is NOT recognised by `has_phantom_tool_intent_no_tools` on its own. A
    // per-paragraph semantic test therefore yields a run of zero here, which
    // is why the shape test is structural and the detector is consulted once
    // over the recombined run.
    const MEASURED: &str = "\
<<bip>> HQ says four `oc-ship` findings are on my surface. Reading them rather than waiting to be surprised.

<<bip>> HQ's banner landed and #363 exists. Reading the `oc-ship` cluster — items 20–27 are on my surface, so I need to know what they claim before toolsmith routes them.

<<bip>> Item 30 exists and its sha is live. Verifying the stale-ref claim at `oc-ship:3649` before I accept it.

<<bip>> Confirmed live defect. Now the rest of the cluster before I pick anything up.

<<bip-bwoop>> All four are mine, and I verified them rather than taking them on report.

| # | claim | verified |
|---|---|---|
| 20 | LEG3 tip reads stale bare `$BASE` | yes |
| 21–26 | rc-1 gate-receipt remedy | yes |

Told HQ: I'm taking 20, 21–26 and 27, and they go in via a worktree on the new rule.

**What now** — nothing blocked on you. Trunk level at `a2a8d85e`, drift clear.
";
    let (narration, answer) =
        split_leading_narration(MEASURED).expect("the measured #1222 turn must split");
    assert!(
        narration.contains("HQ says four"),
        "the narration half lost the opening progress note: {narration:?}"
    );
    assert!(
        !narration.contains("LEG3 tip reads stale"),
        "the verdict table leaked into the narration half: {narration:?}"
    );
    assert!(
        answer.contains("LEG3 tip reads stale") && answer.contains("**What now**"),
        "the answer half must carry the whole deliverable: {answer:?}"
    );
}

#[test]
fn a_report_body_paragraph_is_never_narration() {
    // A table row, a fence, a heading or a quote belongs to the report's body.
    // If any of these counted as narration the split would cut the answer in
    // half, which is worse than the leak it fixes.
    //
    // Asserted as "the furniture always survives in the answer", NOT as "no
    // split" — a body paragraph legitimately ENDS the run, and a test that
    // accepted either outcome would pass on a splitter that ate the table.
    for body in [
        "| a | b |",
        "## Verified",
        "```sh\ncargo test\n```",
        "> quoted verdict line",
        "- a bullet in the answer",
    ] {
        let text = format!(
            "Let me check the logs and fix the issue.\n\n\
             Let me verify the config before I answer.\n\n{body}"
        );
        let answer = match split_leading_narration(&text) {
            Some((_, answer)) => answer,
            None => continue,
        };
        let first = body.lines().next().unwrap();
        assert!(
            answer.contains(first),
            "report furniture `{first}` was cut away as narration: {answer:?}"
        );
    }
}

#[test]
fn an_answer_that_merely_opens_with_framing_keeps_its_body() {
    // The share guard: a long answer that opens with two short framing
    // sentences must not lose them, because they are a small slice of the
    // message. Narration, by contrast, dominates the message it precedes.
    let long_answer = "The audit found three bottlenecks in the telemetry layer, each \
        with a distinct trigger and a distinct fix. Log serialization runs synchronously \
        on the event thread, so a burst of tool output blocks every other writer until \
        the batch flushes. Unbuffered socket writes stall under load, which turns a slow \
        peer into a stalled turn. Timeout handling has no backoff, so a transient \
        provider error retries at full rate and compounds the outage it was meant to \
        ride out. Fixing the first is a buffer, the second a write timeout, the third a \
        capped exponential backoff.";
    let text = format!(
        "Let me check what the audit found.\n\n\
         Let me verify the numbers once more.\n\n{long_answer}"
    );
    assert!(
        split_leading_narration(&text).is_none(),
        "two short framing sentences before a long answer are that answer's lede, not a trace"
    );
}

#[test]
fn a_leading_invisible_comment_does_not_disable_the_split() {
    // Stored rows carry `<!-- phantom_blocked=1 -->` as their first line
    // (#1172). Delivery's `accumulated_text` never includes it, but a resume
    // path that rebuilt the response from stored rows would, and a sentinel
    // paragraph carries a newline — which `is_narration_paragraph` rejects. If
    // that silently zeroed the run, the fix would be inert on exactly the rows
    // that carry a marker, so the splitter skips leading invisible comments
    // instead of tripping on them.
    let with_marker = format!("<!-- phantom_blocked=1 -->\n{NARRATION_THEN_TABLE}");
    let plain = split_leading_narration(NARRATION_THEN_TABLE).expect("base shape must split");
    let marked = split_leading_narration(&with_marker)
        .expect("a leading invisible comment must not disable the split");
    assert_eq!(
        plain.1, marked.1,
        "the answer half must be identical whether or not a sentinel line precedes it"
    );
}

#[test]
fn a_delivery_directive_in_the_run_stops_it_rather_than_being_folded() {
    // The split runs before `extract_react_marker` and before the media walks,
    // so a folded paragraph takes its directive with it and the side effect
    // silently never happens. A reaction-bearing paragraph therefore ends the
    // run. Scoped to the PARAGRAPH: an answer whose LAST paragraph is a bare
    // `<<react:…>>` must still split.
    let react_in_run = "Let me check the logs and fix the issue.\n\n\
         <<react:🔥>> Let me verify the config before I answer.\n\n\
         | # | claim | verified |\n|---|---|---|\n| 20 | tip | yes |\n";
    if let Some((narration, _)) = split_leading_narration(react_in_run) {
        assert!(
            !narration.contains("<<react:"),
            "a reaction directive was folded into the collapsed block — it would never fire"
        );
    }
    // And the common shape — directive trailing the answer — still splits.
    let react_in_answer = "Let me check the logs and fix the issue.\n\n\
         Let me verify the config before I answer.\n\n\
         | # | claim | verified |\n|---|---|---|\n| 20 | tip | yes |\n\n\
         <<react:👍>>";
    let (_, answer) = split_leading_narration(react_in_answer)
        .expect("a trailing reaction directive must not disable the split");
    assert!(
        answer.contains("<<react:👍>>"),
        "the answer's reaction directive must survive in the answer half: {answer:?}"
    );
}

// ─── wiring: delivery must fold the narration, not delete it ──

const DELIVERY_SRC: &str = include_str!("../channels/telegram/delivery.rs");

#[test]
fn delivery_splits_the_final_content_before_any_plane_reads_it() {
    // Both the rich plane and the text plane derive from `response.content`.
    // If the split ran after either walk, the narration would ride one plane
    // and not the other.
    let site = DELIVERY_SRC
        .split("split_leading_narration(&response.content)")
        .nth(1)
        .expect("delivery never splits the final content — #1222 is unwired");
    assert!(
        site.contains("response.content = answer"),
        "the split does not replace the delivered content with the answer"
    );
}

#[test]
fn the_narration_is_folded_into_the_flow_block_not_discarded() {
    // The whole point is MOVE. A fix that dropped the narration would be the
    // #928/#1009 data-loss class again, and this asserts the fold call exists
    // and is fed the split-off text.
    assert!(
        DELIVERY_SRC.contains(
            "append_intermediate_to_flow(bot, chat_id, thread_id, streaming, &narration)"
        ),
        "the split-off narration is never folded into the flow block — it would be lost"
    );
}

#[test]
fn the_fold_lands_after_the_folded_final_reclaims() {
    // Ordering is load-bearing: the reclaim pops a trailing `Text` run as the
    // answer when the final text is empty. Folding before it would let the
    // narration be promoted back into the reply — the leak this fixes.
    let fold = DELIVERY_SRC
        .find("append_intermediate_to_flow(bot, chat_id, thread_id, streaming, &narration)")
        .expect("fold call missing");
    let reclaim = DELIVERY_SRC
        .find("let (text_only, reclaimed_trailer) = if text_only.trim().is_empty()")
        .expect("folded-final reclaim missing");
    assert!(
        fold > reclaim,
        "the narration fold runs BEFORE the folded-final reclaim — it could be popped as the answer"
    );
}

// ─── the trace arm: the measured row that the share guard refused ───

/// The stored content of `channel_messages` id
/// `a12d4258-c201-46a8-a74f-0ec39249ecad` (1999 chars, 19 paragraphs, Telegram
/// message 124217), reproduced verbatim.
///
/// This is the row the share guard refused in production. Its narration run is
/// paragraphs 1..10 and its answer is 11..19, so the run is 425 chars against
/// the answer's 1572 — 21.3% by weight, under the 34% floor — while being 10
/// paragraphs against 9, 52.6% by count. That split is exactly why a single
/// weight threshold is the wrong instrument and why the fix is not a constant
/// swap.
///
/// The six `<>` shells the owner saw are paragraphs 2–7 and 9, i.e. INSIDE the
/// run, so the fold sweeps them out of the answer along with the progress notes.
const MEASURED_ROW_1222: &str = "\
<<bip>> Two claims land on my own records — toolsmith says my `oc-gate` finding is already remediated, which would make my #338 comment stale. Verifying both plus the trunk before I answer.

<>

<>

<>

<>

<>

<>

<<bip>> Trunk is clean and the `oc-gate` claim holds — but my #338 comment is now stale, and that's mine to correct.

<>

<<bip>> Both claims verified on the code, and one of them makes a comment of mine stale.

## Verified

**Toolsmith's `oc-gate` remediation is real.** `:3322` now extracts the wall per job from the annotation stream (`exceeded the maximum execution time of <N>m`), populated into `CANCEL_BUDGET` and consumed at `:3372/:3377`. The flat `sort -n | tail -1` survives only in a heredoc fixture (`:486`) and the comment documenting what replaced it (`:3282`) — neither drives classification. My false-negative table is no longer reachable: HQ's 60→90 bump can't poison a budget that is read per job.

**`#369` is open and assigned**, carrying both facets — no arm-time refusal (the `:792` probe only runs at LEG5) and `shipchain_ensure_detached`'s advice printing `systemd-run --user --scope`, which a system-unit chain cannot run. My read of the old `:2155` is confirmed at its new home in the detach block.

**HQ's locator banner landed** (`89857686b`), and their rule-6 sharpening is the right shape — the clause covered a candidate cause differing between arms, not an unexplained field pair, so the gap was real.

## Corrected

My #338 comment asserted a live cross-surface regression. It was correct when filed and it is now fixed — so the comment needs the resolution line, or the next reader chases a defect that no longer exists. Posting that.

## Trunk

`deployed.sha` == `origin/main`, no chain in flight, no delta. Nothing to ship.

**What now** — nothing blocked on you. `#363`'s `oc-ship` cluster (items 20–27) is my surface but HQ explicitly did not assign it; I'll take it when toolsmith routes it rather than racing their fix child on the same files.";

#[test]
fn the_measured_stored_row_folds_despite_the_share_floor() {
    // The regression this fix exists for: the row is 21.3% narration by WEIGHT,
    // so the share arm refuses it, and every structural guard passes.
    let (narration, answer) = split_leading_narration(MEASURED_ROW_1222)
        .expect("the measured stored row must fold — it is the shape the splitter exists for");
    assert!(
        narration.contains("Two claims land on my own records"),
        "the narration half lost the opening progress note: {narration:?}"
    );
    assert!(
        narration.contains("Both claims verified on the code"),
        "the narration run must extend to the last progress note: {narration:?}"
    );
    assert!(
        answer.starts_with("## Verified"),
        "the answer must open on its heading, got {answer:?}"
    );
    assert!(
        !answer.contains("<<bip>>"),
        "progress notes leaked into the answer half: {answer:?}"
    );
}

#[test]
fn the_measured_row_sheds_every_empty_shell_from_the_answer() {
    // The user-visible symptom. `<>` is what the model emitted where a rich
    // block would have gone; six of them shipped inside the answer. They sit in
    // the narration run, so the fold must take all of them.
    let (narration, answer) =
        split_leading_narration(MEASURED_ROW_1222).expect("the measured row must fold");
    assert!(
        !answer.contains("<>"),
        "an empty shell survived into the delivered answer: {answer:?}"
    );
    assert_eq!(
        narration.matches("<>").count(),
        7,
        "all seven shells belong to the narration run: {narration:?}"
    );
}

#[test]
fn the_measured_row_split_still_loses_no_characters() {
    // MOVE, never DELETE (#760) — the trace arm must not be a licence to drop
    // the trace.
    let (narration, answer) =
        split_leading_narration(MEASURED_ROW_1222).expect("the measured row must fold");
    let squeezed = |s: &str| s.split_whitespace().collect::<String>();
    assert_eq!(
        squeezed(&format!("{narration}{answer}")),
        squeezed(MEASURED_ROW_1222),
        "the trace arm dropped or duplicated characters"
    );
}

// ─── the trace arm must not swallow a legitimate intro-before-heading ───

/// A three-paragraph prose intro that ARGUES, then a three-section report.
///
/// This is the shape the parent's risk question names: a legitimate answer whose
/// opening prose runs several paragraphs before its first heading. It clears the
/// run floor (3), opens on an ATX heading with three sections, and its run is
/// 48.6% of the message — so every guard except DENSITY admits it. Its intro
/// paragraphs are as long as the report's (ratio 191%), which is what refuses it.
const INTRO_PROSE_THEN_REPORT: &str = "\
The cache race was the first thing I looked at, and it turned out to be a read-modify-write window that opens whenever two writers land inside the same eviction sweep.

The timeout handling was already correct, so I left it alone rather than churning a file that did not need the change and would only add review surface.

The retry storm was the third issue and the one that actually caused the incident, because a transient provider error retried at full rate.

## Evidence

The cache now takes a write lock across the eviction sweep, so a reader cannot observe a half-evicted table.

## Retry

The retry path carries a capped exponential backoff, seeded from the provider's retry-after header.

## Logging

The gap is closed at the sweep boundary, so the next occurrence leaves a trace.";

#[test]
fn an_intro_that_argues_before_its_heading_is_not_folded() {
    // THE RISK, asserted. A paragraph-count share would fold this at 48.6%; the
    // density leg refuses it because its intro paragraphs are report-weight, not
    // progress-note-weight.
    assert!(
        split_leading_narration(INTRO_PROSE_THEN_REPORT).is_none(),
        "a legitimate prose intro before a headed report was folded into the \
         collapsed block — the density leg is not doing its job"
    );
}

#[test]
fn a_report_that_does_not_outweigh_the_run_is_not_folded() {
    // The dominance leg, isolated. Everything else admits this text: three
    // narration-shaped paragraphs, an answer that opens on an ATX heading and
    // carries two sections, and a density ratio well under the ceiling. What
    // refuses it is that the report carries only 2.2x the run's characters,
    // under the 2.5x floor — the deliverable is not clearly the message here.
    let text = "\
Two claims land on my records.

The trunk reads clean.

The finding still holds.

## Verified

The remediation is real and the code confirms it at the annotation stream.

## Corrected

The comment needs a resolution line so the next reader does not chase it.";
    assert!(
        split_leading_narration(text).is_none(),
        "a report that does not out-weigh its preamble must not be folded: {text:?}"
    );
}

#[test]
fn a_single_section_answer_is_never_reached_by_the_trace_arm() {
    // "Intro prose, then `## Details`" is the commonest legitimate shape. The
    // trace arm needs two ATX sections precisely so this cannot be folded, and
    // the share arm cannot reach it because the run is a small slice.
    let text = "\
Fixed the cache race.

Handled the timeout.

Added the backoff.

## Details

The cache now takes a write lock across the eviction sweep, so a reader cannot observe a half-evicted table. The retry path carries a capped exponential backoff seeded from the provider's retry-after header.";
    assert!(
        split_leading_narration(text).is_none(),
        "a single-section answer must never be folded by the trace arm: {text:?}"
    );
}

#[test]
fn the_trace_arm_keeps_the_share_arm_behaviour() {
    // The share arm is untouched, so every shape it folded before still folds.
    // Pinned on the plain weight-dominant shape rather than on the constant.
    let (narration, answer) = split_leading_narration(NARRATION_THEN_TABLE)
        .expect("the weight-dominant shape must still split");
    assert!(narration.contains("Let me check the logs"));
    assert!(answer.contains("| 20 |"));
}

#[test]
fn a_bullet_inside_the_run_does_not_blind_the_semantic_leg() {
    // `is_narration_paragraph` admits `• ` and `3. ` (its furniture list names
    // only `1. ` and `2. `), but `is_structural_line` treats them as structural
    // and `prose_lead_in` stops there — so a single bullet can hide everything
    // below it from the detector. `run_reads_as_trace` re-reads with the markers
    // stripped, which makes `prose_lead_in` fall through to the whole run.
    //
    // The signal here sits BELOW the bullet, so only the de-furnished reading
    // can see it.
    let text = "\
Two claims land on my own records.

• trunk reads clean against origin/main

Both claims verified on the code.

| # | claim | verified |
|---|---|---|
| 20 | tip reads stale ref | yes |
| 21 | receipt remedy | yes |
| 22 | chain in flight | no |";
    assert!(
        split_leading_narration(text).is_some(),
        "a bullet inside the run truncated the semantic window and blinded the split"
    );
}
