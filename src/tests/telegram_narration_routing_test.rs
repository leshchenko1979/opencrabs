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
