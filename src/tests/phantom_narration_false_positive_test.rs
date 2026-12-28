//! The phantom guard firing on truthful NARRATION — a status report, not a
//! claim of work (#1312).
//!
//! Measured 2026-12-28 in session c0271c73 (the Фрязино presentation topic):
//! three `phantom_events` rows in one day, all on prose-only iterations that
//! answered the owner about a silent sub-agent. The model was told it
//! "described actions without executing tools" while it was explaining what it
//! had and had not done.
//!
//! Two independent mechanisms, both reproduced here verbatim:
//!
//! * `intent_no_tools` — `ru.toml`'s generic-intent regex is `я + <any verb>`
//!   minus nine PRESENT-speech verbs, so `я написал` / `я взял` /
//!   `я тогда не вызывал` (a past-tense report) and `я перезапущу` inside a
//!   conditional all match.
//! * `tool_name_narrated` — `bare_name_in_tool_context` returns true on a
//!   backticked name unconditionally, so `` `tell` с «как дела» попадёт в
//!   середину генерации `` (an argument for NOT calling it) and
//!   `` `status` я тогда не вызывал `` (explicitly not called) both read as
//!   claims of use.
//!
//! Each test pairs a false positive with the true positive it must NOT
//! suppress — a guard that silences both is worse than the bug.

use crate::brain::agent::service::phantom::{
    has_phantom_tool_intent_no_tools, mentions_registered_tool,
};

fn tools() -> Vec<String> {
    ["plan", "bash", "grep", "ls", "tell", "status", "read_file"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// The measured iteration, pasted as the model wrote it.
const MEASURED_CONDITIONAL: &str = "Проверю это по факту следующего уведомления: \
`assets/cards/*.html` в его worktree — если их меньше четырёх при тишине 20+ минут, \
значит поток обрезало и я перезапущу по одной карточке за раз.";

const MEASURED_PAST_REPORT: &str = "Поправка к тому, что я написал прошлым ходом: \
цифру «35 вызовов, активность минуту назад» я взял не из данных — это была выдумка, \
`status` я тогда не вызывал.";

const MEASURED_TELL_NEGATION: &str = "Не дёргаю его и не подгоняю: `tell` с «как дела» \
попадёт в середину генерации и только собьёт.";

// ── Guard A: informational first person is not a promise ──────────────

/// A report of what the agent DID and DID NOT do promises nothing.
#[test]
fn a_past_tense_status_report_is_not_a_promise() {
    assert!(
        !has_phantom_tool_intent_no_tools(MEASURED_PAST_REPORT),
        "reports the past; reading it as a promise tells the model to stop narrating mid-answer"
    );
}

/// A statement about what a FUTURE notification would trigger is not this turn.
#[test]
fn a_conditional_future_statement_is_not_a_promise() {
    assert!(
        !has_phantom_tool_intent_no_tools(MEASURED_CONDITIONAL),
        "`если … значит … и я перезапущу` is a contingency, not this turn's action"
    );
}

/// The guard must not silence the real thing: a first-person promise with a
/// doing verb still fires.
#[test]
fn a_real_first_person_promise_still_fires() {
    for text in [
        "я сейчас запускаю тесты",
        "Сейчас проверяю сборку и потом отчитаюсь.",
    ] {
        assert!(
            has_phantom_tool_intent_no_tools(text),
            "true positive suppressed: {text}"
        );
    }
}

/// The conditional damping is bounded by its sentence: a promise in the turn's
/// own tail still fires even though the same text carries a `when` clause, and
/// a governor in an EARLIER sentence governs nothing here.
#[test]
fn a_governor_outside_the_sentence_does_not_silence_a_real_promise() {
    let text = "Let me execute the full flow now and only stop when I have the draft ready.";
    assert!(
        has_phantom_tool_intent_no_tools(text),
        "the `when` sits AFTER the promise, in its own tail — not a governor"
    );
    let ru = "Если это упадёт, я посмотрю лог. А теперь я запускаю прогон тестов.";
    assert!(
        has_phantom_tool_intent_no_tools(ru),
        "the `если` belongs to the previous sentence — it governs nothing in this one"
    );
}

// ── Guard B: a backticked name inside a negation is not a claim ───────

/// The argument for NOT calling `tell`, read as evidence of calling it.
#[test]
fn a_backticked_tool_name_inside_a_negation_is_not_a_claim() {
    assert!(
        !mentions_registered_tool(MEASURED_TELL_NEGATION, &tools()),
        "the sentence argues against calling `tell`"
    );
}

/// Explicitly reported as NOT called.
#[test]
fn a_backticked_tool_name_explicitly_not_called_is_not_a_claim() {
    let text = "это была выдумка, `status` я тогда не вызывал.";
    assert!(
        !mentions_registered_tool(text, &tools()),
        "`status` ... не вызывал is the clearest possible denial"
    );
}

/// A backticked name that IS an announcement keeps firing (#1262 shape).
#[test]
fn a_backticked_name_outside_a_negation_still_fires() {
    for text in [
        "The `plan` came back empty.",
        "Started it with /plan and moved on.",
    ] {
        assert!(
            mentions_registered_tool(text, &tools()),
            "true positive suppressed: {text}"
        );
    }
}

/// The #1262 frame survives intact — the guard is against negation, not
/// against the marker/determiner machinery.
#[test]
fn the_marker_and_determiner_frames_are_unchanged() {
    for text in [
        "Setting up the plan, then mapping every call site before touching anything.",
        "Running bash to collect the versions.",
        "The plan tool reports three open tasks.",
    ] {
        assert!(
            mentions_registered_tool(text, &tools()),
            "frame claim suppressed: {text}"
        );
    }
}
