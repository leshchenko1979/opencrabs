//! Layer 3 of the plan-template enforcement design (#155): the 🔍 Review
//! button on the Editing plan card, its isolated rewrite subagent, and the
//! grayed/delta states the card passes through around it.
//!
//! The button exists because a malformed plan body is a *presentation* failure
//! the model can fix if it is told what is wrong — so the design gives the
//! owner a one-tap way to have a fresh, cold-reading agent rewrite the plan
//! rather than discard it. Three properties matter and each is pinned here:
//!
//! 1. The Review button appears on the Editing card and is REPLACED (not
//!    merely disabled) while a review runs, so a second tap cannot start a
//!    concurrent rewrite of the same `.md`.
//! 2. The review worker is spawned with the exact label the spawn path grants
//!    its single write exception on — the two sides must never drift.
//! 3. The result is a one-line delta rendered as the card footer, derived from
//!    the worker's `DELTA:` line, never from the spawn acknowledgement.

use crate::channels::telegram::TelegramState;
use crate::channels::telegram::flow_chrome::PlanKb;
use crate::channels::telegram::plan_card::{
    PLAN_REVIEW_LABEL, PLAN_REVIEW_RUNNING_NOTE, REVIEW_IMPL_LABEL,
    format_plan_review_running_progress, plan_card_with_footer, plan_review_agent_id,
    plan_review_brief, plan_review_delta, plan_review_effective_kb, plan_review_footer_note,
    plan_review_spawn_input, plan_review_was_cancelled, review_impl_brief, review_impl_spawn_input,
};
use uuid::Uuid;

/// The exact rows Telegram would receive, as `(text, callback_data)` pairs.
fn rows(kb: PlanKb) -> Vec<Vec<(String, String)>> {
    let Some(markup) = kb.keyboard() else {
        return Vec::new();
    };
    let value = serde_json::to_value(markup).expect("keyboard must serialize");
    value["inline_keyboard"]
        .as_array()
        .expect("inline_keyboard is an array")
        .iter()
        .map(|row| {
            row.as_array()
                .expect("row is an array")
                .iter()
                .map(|b| {
                    (
                        b["text"].as_str().unwrap_or_default().to_string(),
                        b["callback_data"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .collect()
}

#[test]
fn editing_card_offers_review_approve_discard() {
    let rows = rows(PlanKb::ApproveDiscard);
    assert_eq!(rows.len(), 2, "the Editing card carries two button rows");
    assert_eq!(
        rows[0],
        vec![("✅ Approve plan".to_string(), "plan:ok".to_string())],
        "Row 1 carries Approve plan"
    );
    assert_eq!(
        rows[1],
        vec![
            ("🔍 Review plan".to_string(), "plan:review".to_string()),
            ("🗑️ Discard".to_string(), "plan:no".to_string()),
        ],
        "Row 2 carries Review and Discard"
    );
}

#[test]
fn reviewing_card_disables_approve_and_review_with_noop() {
    let rows = rows(PlanKb::ReviewingApproveDiscard);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        vec![("⏳ Approve plan".to_string(), "plan:noop".to_string())],
        "Approve plan is disabled with plan:noop while review runs"
    );
    assert_eq!(
        rows[1],
        vec![
            ("⏳ Reviewing plan…".to_string(), "plan:noop".to_string()),
            ("🗑️ Discard".to_string(), "plan:no".to_string()),
        ],
        "while a review runs the Review slot becomes a no-op ack, and Discard stays live"
    );
}

#[test]
fn running_review_disables_approve_and_review_leaves_discard_live() {
    let reviewing = rows(PlanKb::ReviewingApproveDiscard);
    assert_eq!(reviewing[0][0].1, "plan:noop", "Approve is disabled");
    assert_eq!(reviewing[1][0].1, "plan:noop", "Review is disabled");
    assert_eq!(reviewing[1][1].1, "plan:no", "Discard stays live");
}

#[test]
fn effective_keyboard_grays_only_the_editing_card() {
    assert_eq!(
        plan_review_effective_kb(PlanKb::ApproveDiscard, true),
        PlanKb::ReviewingApproveDiscard
    );
    assert_eq!(
        plan_review_effective_kb(PlanKb::ApproveDiscard, false),
        PlanKb::ApproveDiscard
    );
    // Any other card shape is passed through untouched: a review can only be
    // started from the Editing card, so graying anything else would be a
    // rendering lie.
    for kb in [PlanKb::None, PlanKb::DiscardOnly] {
        assert_eq!(plan_review_effective_kb(kb, true), kb);
        assert_eq!(plan_review_effective_kb(kb, false), kb);
    }
}

#[test]
fn footer_explains_a_running_review() {
    let note = plan_review_footer_note(PlanKb::ReviewingApproveDiscard, true, None, None)
        .expect("running review has a footer");
    assert_eq!(note, PLAN_REVIEW_RUNNING_NOTE);
    assert!(
        note.contains("Review"),
        "the footer must name the feature the owner just triggered"
    );
}

#[test]
fn footer_shows_the_last_delta_once_the_review_finishes() {
    let delta = "✨ Review: fixed 2 inline labels".to_string();
    assert_eq!(
        plan_review_footer_note(PlanKb::ApproveDiscard, false, None, Some(delta.clone())),
        Some(delta),
        "a finished review's delta stays on the card until the next one"
    );
}

#[test]
fn no_footer_without_a_review_or_a_delta() {
    assert_eq!(
        plan_review_footer_note(PlanKb::ApproveDiscard, false, None, None),
        None
    );
    // A blank delta is not a delta: rendering an empty footer would add a
    // stray blank line to every card.
    assert_eq!(
        plan_review_footer_note(PlanKb::ApproveDiscard, false, None, Some("   ".to_string())),
        None
    );
    assert_eq!(
        plan_review_footer_note(PlanKb::ApproveDiscard, false, None, Some(String::new())),
        None
    );
}

#[test]
fn running_review_footer_wins_over_a_stale_delta() {
    let note = plan_review_footer_note(
        PlanKb::ReviewingApproveDiscard,
        true,
        None,
        Some("✨ Review: old result".to_string()),
    )
    .expect("a running review always has a footer");
    assert_eq!(note, PLAN_REVIEW_RUNNING_NOTE);
}

#[test]
fn running_review_footer_shows_live_progress_note() {
    let progress_note = "🔍 Review subagent running (turn 3 · read_file)…".to_string();
    let note = plan_review_footer_note(
        PlanKb::ReviewingApproveDiscard,
        true,
        Some(progress_note.clone()),
        Some("✨ Review: old result".to_string()),
    )
    .expect("a running review with progress note renders that note");
    assert_eq!(note, progress_note);
}

#[test]
fn format_progress_snapshot_handles_various_states() {
    assert_eq!(
        format_plan_review_running_progress(None, None, None),
        PLAN_REVIEW_RUNNING_NOTE
    );

    let p_zero = crate::brain::agent::service::work_status::ProgressSnapshot {
        iteration: 0,
        tool_count: 0,
        last_tool: Some("read_file".to_string()),
        last_event: None,
        updated_at: None,
    };
    assert_eq!(
        format_plan_review_running_progress(Some(&p_zero), None, None),
        PLAN_REVIEW_RUNNING_NOTE
    );

    let p_tool = crate::brain::agent::service::work_status::ProgressSnapshot {
        iteration: 1,
        tool_count: 4,
        last_tool: Some("read_file".to_string()),
        last_event: None,
        updated_at: None,
    };
    assert_eq!(
        format_plan_review_running_progress(Some(&p_tool), None, None),
        "🔍 Review subagent running (🛠 4 · read_file)…"
    );

    assert_eq!(
        format_plan_review_running_progress(Some(&p_tool), None, Some("PLAN_REVIEW.md")),
        "🔍 Review subagent running (PLAN_REVIEW.md · 🛠 4 · read_file)…"
    );

    let p_notool = crate::brain::agent::service::work_status::ProgressSnapshot {
        iteration: 1,
        tool_count: 2,
        last_tool: None,
        last_event: None,
        updated_at: None,
    };
    assert_eq!(
        format_plan_review_running_progress(Some(&p_notool), None, None),
        "🔍 Review subagent running (🛠 2)…"
    );
}

#[test]
fn progress_note_carries_the_flow_footer_clock() {
    // Owner order 2026-09-12 (#155): the review note gets a wall clock in the
    // SAME shape the flow chrome footer uses — `45s` under a minute, then
    // `1 min 30s` — so the two never drift into different time formats. The
    // boundary matters: the whole point is that a 90-second review reads
    // `1 min 30s`, not `90s` and not `1m`.
    use crate::brain::agent::service::work_status::ProgressSnapshot;
    let p = ProgressSnapshot {
        iteration: 1,
        tool_count: 4,
        last_tool: Some("read_file".to_string()),
        last_event: None,
        updated_at: None,
    };
    assert_eq!(
        format_plan_review_running_progress(Some(&p), Some(45), None),
        "🔍 Review subagent running (🛠 4 · read_file · 45s)…"
    );
    assert_eq!(
        format_plan_review_running_progress(Some(&p), Some(60), None),
        "🔍 Review subagent running (🛠 4 · read_file · 1 min 0s)…",
        "60s is the first minute-form reading — same boundary as the flow footer"
    );
    assert_eq!(
        format_plan_review_running_progress(Some(&p), Some(90), Some("profile/CODE.md")),
        "🔍 Review subagent running (profile/CODE.md · 🛠 4 · read_file · 1 min 30s)…"
    );
    // No elapsed (an unparseable spawn stamp) DROPS the segment; it must never
    // print a placeholder clock that reads like a real one.
    assert_eq!(
        format_plan_review_running_progress(Some(&p), None, None),
        "🔍 Review subagent running (🛠 4 · read_file)…"
    );
    // A tool-less tick still clocks — the count is optional, the time is not.
    let p_notool = ProgressSnapshot {
        iteration: 1,
        tool_count: 2,
        last_tool: None,
        last_event: None,
        updated_at: None,
    };
    assert_eq!(
        format_plan_review_running_progress(Some(&p_notool), Some(7), None),
        "🔍 Review subagent running (🛠 2 · 7s)…"
    );
}

/// #186 D1 — the clock must render even when there is no progress snapshot.
///
/// `WorkStatus.progress` is written at ROUND END, so a review's entire first
/// round reads `progress: None` — precisely the stretch where the owner has
/// nothing else to watch. The formatter used to early-return the bare note in
/// that case, silently discarding `elapsed_secs`: the live clock was dropped
/// exactly when it was needed, and the card sat on the plain "running" line
/// until the round ended.
#[test]
fn review_clock_renders_without_a_progress_snapshot() {
    assert_eq!(
        format_plan_review_running_progress(None, Some(45), None),
        "🔍 Review subagent running (45s)…",
        "a review whose progress has not been written yet still shows its clock"
    );
    assert_eq!(
        format_plan_review_running_progress(None, Some(90), None),
        "🔍 Review subagent running (1 min 30s)…",
        "the ungated clock keeps the flow footer's minute form"
    );
    // With neither a snapshot nor a clock there is genuinely nothing to say —
    // the bare note is still the floor.
    assert_eq!(
        format_plan_review_running_progress(None, None, None),
        PLAN_REVIEW_RUNNING_NOTE
    );
    // A zero-progress snapshot is the same "no tool news" case: its TOOL
    // segment stays suppressed (that is what the `iteration == 0 &&
    // tool_count == 0` guard is for), but the clock is independent of it.
    let p_zero = crate::brain::agent::service::work_status::ProgressSnapshot {
        iteration: 0,
        tool_count: 0,
        last_tool: Some("read_file".to_string()),
        last_event: None,
        updated_at: None,
    };
    assert_eq!(
        format_plan_review_running_progress(Some(&p_zero), Some(12), None),
        "🔍 Review subagent running (12s)…"
    );
}

#[test]
fn review_clock_anchors_on_the_spawn_stamp() {
    // The clock reads the child's OWN spawn stamp, so a review that started
    // three minutes ago reads three minutes even if the reader only just
    // looked — an anchor taken when the reader arrives would reset the clock on
    // every card refresh. Both failure paths must yield NO clock: an
    // unparseable stamp, and a stamp in the future (clock skew). The future
    // case matters most — a negative elapsed must never reach the renderer,
    // where it would print an absurd multi-million-minute reading.
    //
    // Built as struct literals on purpose: `WorkStatus::new_agent` WRITES a
    // status file, and a test must never touch the live status dir.
    use crate::brain::agent::service::work_status::{WorkKind, WorkState, WorkStatus};
    let base = WorkStatus {
        id: "clock-test".to_string(),
        kind: WorkKind::Agent,
        session_id: "session".to_string(),
        parent_session_id: None,
        label: "plan review".to_string(),
        task: "review".to_string(),
        spawned_at: chrono::Utc::now().to_rfc3339(),
        state: WorkState::Running,
        progress: None,
        finish: None,
        grant: None,
        output_out: None,
        output_err: None,
        pid: None,
        worktree_branch: None,
        worktree_path: None,
        // #1206: no tree was cut for this hand-built record.
        worktree_base: None,
        // #1186: the plan this child was delegated, if any. `None` here
        // because this literal is about the field the case under test reads.
        plan_session: None,
    };
    assert_eq!(
        base.elapsed_secs(),
        Some(0),
        "a just-spawned item reads 0s, never a negative wrap"
    );

    let unparseable = WorkStatus {
        spawned_at: "not-a-timestamp".to_string(),
        ..base.clone()
    };
    assert_eq!(
        unparseable.elapsed_secs(),
        None,
        "an unparseable stamp drops the clock instead of faking one"
    );

    let future = WorkStatus {
        spawned_at: "2099-01-01T00:00:00+00:00".to_string(),
        ..base.clone()
    };
    assert_eq!(
        future.elapsed_secs(),
        None,
        "a future stamp (clock skew) drops the clock, never wraps negative"
    );

    let past = WorkStatus {
        spawned_at: "2020-01-01T00:00:00+00:00".to_string(),
        ..base
    };
    assert!(
        past.elapsed_secs().is_some_and(|s| s > 0),
        "a past stamp yields a real, positive elapsed time"
    );
}

#[test]
fn footer_never_bleeds_onto_a_non_editing_card() {
    // One renderer draws every plan card shape. A delta or a "reviewing…" note
    // on the Active checklist card (or on no card at all) would describe a
    // plan state that no longer exists — the same stale-chrome family the
    // goal-scoping filter fixed.
    for kb in [PlanKb::None, PlanKb::DiscardOnly] {
        assert_eq!(
            plan_review_footer_note(kb, false, None, Some("✨ Review: stale".to_string())),
            None,
            "a finished review's delta must not outlive the Editing card"
        );
        assert_eq!(
            plan_review_footer_note(kb, true, None, None),
            None,
            "a running review cannot be showing on a card that offers no \
             Review button"
        );
    }
}

#[test]
fn footer_is_appended_to_the_body_it_decorates() {
    let body = "✍️ **Editing plan**".to_string();
    let with = plan_card_with_footer(body.clone(), Some("✨ Review: done"), false);
    assert!(
        with.starts_with(&body),
        "the card body is preserved verbatim"
    );
    assert!(with.ends_with("✨ Review: done"));
    assert!(
        with.contains("\n\n"),
        "the footer is separated from the body, never glued onto the last line"
    );
    // No footer, or a blank one, leaves the body byte-identical — which is
    // what keeps the card's change-signature stable when nothing changed.
    assert_eq!(plan_card_with_footer(body.clone(), None, false), body);
    assert_eq!(plan_card_with_footer(body.clone(), Some("  "), false), body);
    assert_eq!(plan_card_with_footer(body.clone(), Some(""), false), body);
}

#[test]
fn rich_footer_rides_as_sub_but_classic_stays_plain() {
    // Owner order 2026-09-12 (#155): the review footer renders as `<sub>`
    // small text in the rich dialect, the same shape the flow chrome footer
    // already uses. The classic HTML arm must NOT wrap: classic Telegram HTML
    // has no `<sub>` and rejects the tag outright, which would 400 the whole
    // card edit rather than merely its footnote.
    let body = "✍️ **Editing plan**".to_string();
    let note = "🔍 Review subagent running (🛠 4 · read_file)…";

    let rich = plan_card_with_footer(body.clone(), Some(note), true);
    assert_eq!(rich, format!("{body}\n\n<sub>{note}</sub>"));
    assert!(
        rich.ends_with("</sub>"),
        "the rich footnote closes its <sub>"
    );

    let classic = plan_card_with_footer(body.clone(), Some(note), false);
    assert_eq!(classic, format!("{body}\n\n{note}"));
    assert!(
        !classic.contains("<sub>"),
        "classic HTML has no <sub>; emitting it 400s the card edit"
    );

    // The blank/no-footer contract is dialect-independent: nothing to decorate
    // means the body comes back byte-identical either way.
    assert_eq!(plan_card_with_footer(body.clone(), None, true), body);
    assert_eq!(plan_card_with_footer(body.clone(), Some("   "), true), body);
}

#[test]
fn review_worker_is_spawned_under_the_label_the_write_grant_keys_on() {
    let input = plan_review_spawn_input("review the plan".to_string());

    assert_eq!(
        input["label"].as_str(),
        Some(PLAN_REVIEW_LABEL),
        "the worker's label is its human-readable name in receipts; the GRANT \
         no longer hangs on it (#1075), so drift here is cosmetic, not a \
         silent strip of the worker's only job"
    );
    assert_eq!(
        PLAN_REVIEW_LABEL,
        crate::brain::tools::subagent::PLAN_REVIEW_LABEL,
        "the card and the spawn path must read one constant, not two copies"
    );
    assert!(
        input.get("plan_review").is_none(),
        "the worker's write privilege must NOT be a `spawn_agent` input key \
         (#1075): that schema is model-authored, so a model could mint the \
         Editing-parent exception by emitting it. The privilege travels on the \
         trusted execution context (`plan_review_worker`), stamped by the \
         Review button's own code path"
    );
    assert!(
        input.get("plan_session").is_none(),
        "the worker's plan target is DERIVED from the trusted context, not passed \
         as a `spawn_agent` input key (#1319). The caller stamps \
         `ctx.plan_session_override = Some(session_id)`; that plus \
         `spawn_agent`'s own `plan_session_override.unwrap_or(session_id)` is \
         what makes the worker rewrite the PARENT's plan. A session id in this \
         map would be a model-authored route to another session's plan"
    );
    assert_eq!(
        input["read_only"].as_bool(),
        Some(false),
        "rewriting the plan `.md` is the worker's entire purpose"
    );
    assert_eq!(
        input["include_brain"].as_bool(),
        Some(true),
        "review worker inherits profile brain context"
    );
    assert_eq!(input["prompt"].as_str(), Some("review the plan"));
}

#[test]
fn review_worker_id_is_read_from_the_spawn_acknowledgement() {
    let ack = "Spawned sub-agent 'plan-review' with id: abc-123\n\
               Session: 00000000-0000-0000-0000-000000000000\n\
               Access: read-write\n\
               Brain: none\n\
               Prompt: review the plan";
    assert_eq!(plan_review_agent_id(ack).as_deref(), Some("abc-123"));
}

#[test]
fn a_spawn_output_without_an_id_yields_no_worker_id() {
    // The card must not fabricate an id: a missing id means the poll cannot
    // start, and the caller reports that rather than hanging grayed forever.
    assert_eq!(plan_review_agent_id("spawn failed: no manager"), None);
    assert_eq!(plan_review_agent_id("with id: "), None);
    assert_eq!(plan_review_agent_id(""), None);
}

#[test]
fn delta_comes_from_the_workers_marked_summary_line() {
    let report = "I read the plan and rewrote it.\n\
                  Fixed two labels that sat on their own line.\n\
                  \n\
                  DELTA: moved 2 labels inline; no task text changed";
    assert_eq!(
        plan_review_delta(Some(report)),
        "✨ Review: moved 2 labels inline; no task text changed"
    );
}

#[test]
fn structured_report_parses_summary_open_questions_and_delta() {
    let report = "### Analysis\n\
                  Verified codebase ground truth.\n\
                  \n\
                  SUMMARY:\n\
                  - Verified src/channels/telegram/flow_chrome.rs carries PlanKb.\n\
                  - Resolved concurrency lock in TelegramState.\n\
                  \n\
                  OPEN_QUESTIONS:\n\
                  1. Should we support custom timeouts for long review runs?\n\
                  2. Do we need a dedicated log topic for review audits?\n\
                  \n\
                  DELTA: Hardened concurrency locks and added 2-row layout";

    let parsed = crate::channels::telegram::plan_card::parse_plan_review_report(Some(report));
    assert_eq!(
        parsed.card_delta,
        "✨ Review: Hardened concurrency locks and added 2-row layout"
    );
    assert_eq!(parsed.open_questions.len(), 2);
    assert_eq!(
        parsed.open_questions[0],
        "Should we support custom timeouts for long review runs?"
    );
    assert_eq!(
        parsed.open_questions[1],
        "Do we need a dedicated log topic for review audits?"
    );
    assert!(parsed.full_summary.is_some());
    assert!(
        parsed
            .full_summary
            .unwrap()
            .contains("Verified src/channels/telegram/flow_chrome.rs")
    );
}

#[test]
fn structured_report_parses_markdown_heading_prefixes() {
    let report = "### Analysis\n\
                  Verified codebase ground truth.\n\
                  \n\
                  ### SUMMARY:\n\
                  - Verified src/channels/telegram/flow_chrome.rs carries PlanKb.\n\
                  - Resolved concurrency lock in TelegramState.\n\
                  \n\
                  ### OPEN_QUESTIONS:\n\
                  1. Should we support custom timeouts for long review runs?\n\
                  2. Do we need a dedicated log topic for review audits?\n\
                  \n\
                  ### DELTA:\n\
                  Hardened concurrency locks and added 2-row layout";

    let parsed = crate::channels::telegram::plan_card::parse_plan_review_report(Some(report));
    assert_eq!(
        parsed.card_delta,
        "✨ Review: Hardened concurrency locks and added 2-row layout"
    );
    assert_eq!(parsed.open_questions.len(), 2);
    assert_eq!(
        parsed.open_questions[0],
        "Should we support custom timeouts for long review runs?"
    );
    assert_eq!(
        parsed.open_questions[1],
        "Do we need a dedicated log topic for review audits?"
    );
    assert!(parsed.full_summary.is_some());
    assert!(
        parsed
            .full_summary
            .unwrap()
            .contains("Verified src/channels/telegram/flow_chrome.rs")
    );
}

#[test]
fn structured_report_parses_bold_and_space_variants() {
    let report = "**SUMMARY**\n\
                  * Pinned fallback candidates.\n\
                  * Synchronized channel names.\n\
                  \n\
                  **OPEN QUESTIONS:**\n\
                  - What is the default quota ratio?\n\
                  \n\
                  **DELTA:**\n\
                  Updated plan with diverse fallbacks";

    let parsed = crate::channels::telegram::plan_card::parse_plan_review_report(Some(report));
    assert_eq!(
        parsed.card_delta,
        "✨ Review: Updated plan with diverse fallbacks"
    );
    assert_eq!(parsed.open_questions.len(), 1);
    assert_eq!(parsed.open_questions[0], "What is the default quota ratio?");
    assert!(parsed.full_summary.is_some());
    assert!(
        parsed
            .full_summary
            .unwrap()
            .contains("Pinned fallback candidates.")
    );
}

#[test]
fn structured_report_parses_blockquoted_delta_and_multiline_headings() {
    let report = "### Analysis\n\
                  Audited deployment topology.\n\
                  \n\
                  ### SUMMARY:\n\
                  - Verified PostgreSQL 16 on traefik-public.\n\
                  - Audited candidate route ranking.\n\
                  \n\
                  ### OPEN_QUESTIONS:\n\
                  - None.\n\
                  \n\
                  ### DELTA:\n\
                  > Upgraded the New-API migration plan in-place with exact PostgreSQL 16 connection specs";

    let parsed = crate::channels::telegram::plan_card::parse_plan_review_report(Some(report));
    assert_eq!(
        parsed.card_delta,
        "✨ Review: Upgraded the New-API migration plan in-place with exact PostgreSQL 16 connection specs"
    );
    assert_eq!(parsed.open_questions.len(), 1);
    assert_eq!(parsed.open_questions[0], "None.");
    assert!(parsed.full_summary.is_some());
    assert!(
        parsed
            .full_summary
            .unwrap()
            .contains("Verified PostgreSQL 16 on traefik-public.")
    );
}

#[test]
fn delta_is_the_last_marked_line_when_several_are_present() {
    let report = "DELTA: first guess\n\
                  some analysis\n\
                  DELTA: the real summary";
    assert_eq!(
        plan_review_delta(Some(report)),
        "✨ Review: the real summary"
    );
}

#[test]
fn delta_never_echoes_the_spawn_acknowledgement() {
    // The defect this pins: taking the last line of the spawn ack made the
    // card read "✨ Review: Prompt: You are an automated plan structure…".
    let ack = "Spawned sub-agent 'plan-review' with id: abc-123\n\
               Session: 00000000-0000-0000-0000-000000000000\n\
               Access: read-write\n\
               Brain: none\n\
               Prompt: You are an automated plan structure reviewer.";
    let delta = plan_review_delta(Some(ack));
    assert!(
        !delta.contains("Spawned sub-agent"),
        "the spawn acknowledgement is not a review result"
    );
    assert!(
        !delta.contains("Prompt:"),
        "the worker's own prompt must never be shown as its finding"
    );
}

#[test]
fn missing_or_unmarked_report_still_produces_a_visible_delta() {
    assert_eq!(
        plan_review_delta(None),
        "✨ Review finished but returned no report."
    );
    let unmarked = "I checked the plan and it was already fine.";
    let delta = plan_review_delta(Some(unmarked));
    assert!(delta.starts_with("✨ Review"), "the footer always speaks");
    assert!(
        !delta.contains(unmarked),
        "an unmarked report is summarised, not pasted whole into the card"
    );
}

#[test]
fn a_long_delta_is_truncated_to_fit_the_card() {
    let long = "x".repeat(500);
    let report = format!("DELTA: {long}");
    let delta = plan_review_delta(Some(&report));
    assert!(
        delta.chars().count() < 500,
        "the footer is one line on a phone screen, not a paragraph"
    );
    assert!(
        delta.ends_with('…') || delta.ends_with("..."),
        "a truncated delta must show that it was truncated"
    );
}

#[tokio::test]
async fn review_cancel_request_is_one_shot_and_survives_a_missing_id() {
    // #155 D1: a discard can land while the review is still inside
    // `spawn_agent` setup, before it can publish its child id. There is no id
    // to cancel in that window, so the discard records its intent instead and
    // the review consumes it at publish time. Two properties make that safe,
    // and both are pinned here.
    let state = TelegramState::new();
    let session = Uuid::new_v4();

    // Nothing requested → nothing to honour. A stray `take` must not read as a
    // cancel, or every review would stop the instant it started.
    assert!(!state.take_plan_review_cancel(session).await);

    // The window itself: the request is visible with NO child id published —
    // the exact state a mid-startup discard leaves behind.
    assert!(state.plan_review_child(session).await.is_none());
    state.request_plan_review_cancel(session).await;
    assert!(
        state.take_plan_review_cancel(session).await,
        "a discard during startup must be visible at publish time"
    );

    // One-shot: `take` REMOVES, so a request belongs to exactly one review. If
    // it merely read, this stale flag would stop the owner's NEXT review.
    assert!(
        !state.take_plan_review_cancel(session).await,
        "the request must be consumed, never left to stop a later review"
    );

    // Sessions are independent: one session's cancel never touches another's.
    let other = Uuid::new_v4();
    state.request_plan_review_cancel(session).await;
    assert!(!state.take_plan_review_cancel(other).await);
    assert!(state.take_plan_review_cancel(session).await);

    // Why the discard handler gates the request on `is_plan_reviewing`: a
    // request that no review ever consumes LIES IN WAIT. If a discard recorded
    // one with no review in flight, the next review the owner starts would read
    // it at publish time and stop itself immediately — a dead button. This
    // assertion is the hazard, not the desired behaviour.
    let later = Uuid::new_v4();
    state.request_plan_review_cancel(later).await;
    assert!(
        state.take_plan_review_cancel(later).await,
        "an ungated request survives its discard — hence the is_plan_reviewing gate"
    );
}

/// #186 — a cancelled review must not deliver a findings card.
///
/// The owner's Discard does stop the review, but the terminal-state match still
/// produced a report and the delivery block below it sent that report
/// unconditionally — so the topic received a 92-byte `🔍 Plan Review Findings`
/// card reading "⚠️ Review was cancelled." after every discard. This predicate
/// is the gate the delivery now sits behind.
#[test]
fn cancelled_review_is_not_delivered_as_findings() {
    use crate::brain::tools::subagent::SubAgentState;

    // The one state that means "the owner cancelled": suppressed.
    assert!(
        plan_review_was_cancelled(Some(&SubAgentState::Cancelled)),
        "a cancelled review has no findings to report"
    );

    // Every other state still reports. A failure or a pause is news the owner
    // needs; silence there would hide a broken review instead of a dead one.
    for state in [
        SubAgentState::Completed,
        SubAgentState::Failed("boom".to_string()),
        SubAgentState::AwaitingInput,
        SubAgentState::Running,
    ] {
        assert!(
            !plan_review_was_cancelled(Some(&state)),
            "{state:?} must still deliver its findings"
        );
    }

    // A worker that vanished is not a cancellation — it reports the disappearance.
    assert!(
        !plan_review_was_cancelled(None),
        "a missing worker reports 'its worker disappeared', not silence"
    );
}

/// #234 — Completed plan card review keyboard and subagent contracts.
#[test]
fn completed_review_card_keyboard_structure() {
    // 1. CompletedReview has a single button offering "🔍 Review implementation" -> "plan:review_impl"
    let r_impl = rows(PlanKb::CompletedReview);
    assert_eq!(
        r_impl,
        vec![vec![(
            "🔍 Review implementation".to_string(),
            "plan:review_impl".to_string()
        )]],
        "CompletedReview must carry a single '🔍 Review implementation' button"
    );

    // 2. CompletedReviewing has a single button indicating "⏳ Reviewing implementation…" -> "plan:noop_impl"
    let r_reviewing = rows(PlanKb::CompletedReviewing);
    assert_eq!(
        r_reviewing,
        vec![vec![(
            "⏳ Reviewing implementation…".to_string(),
            "plan:noop_impl".to_string()
        )]],
        "CompletedReviewing must carry a single '⏳ Reviewing implementation…' no-op button"
    );
}

#[test]
fn review_impl_spawn_input_sets_read_only_and_correct_label() {
    let brief = "Test implementation review brief".to_string();
    let input = review_impl_spawn_input(brief.clone());

    assert!(
        input.get("plan_session").is_none(),
        "the plan target is derived from the caller's context, never typed into \
         the spawn input (#1319) — `ctx.plan_session_override = Some(session_id)` \
         is stamped by the caller beside the spawn"
    );
    assert_eq!(input["prompt"].as_str().unwrap(), brief);
    assert_eq!(
        input["read_only"].as_bool(),
        Some(true),
        "Implementation review worker MUST be read-only"
    );
    assert_eq!(
        input["include_brain"].as_bool(),
        Some(true),
        "Implementation review worker inherits profile brain context"
    );
    assert_eq!(
        input["label"].as_str().unwrap(),
        REVIEW_IMPL_LABEL,
        "Implementation review worker must use the canonical label"
    );
}

#[test]
fn review_impl_brief_contains_structured_adversarial_prompt() {
    let brief = review_impl_brief(
        "Feature #234 Title",
        "- [x] 1. First task\n- [x] 2. Second task",
        Some(std::path::Path::new("/tmp/test_plan.md")),
        Some("Always require tempdir for test isolation."),
    );

    assert!(brief.contains("Title: Feature #234 Title"));
    assert!(brief.contains("Checklist & Deliverables:"));
    assert!(brief.contains("- [x] 1. First task"));
    assert!(brief.contains("adversarial software implementation audit"));
    assert!(brief.contains("Archived Plan File: /tmp/test_plan.md"));
    assert!(brief.contains("### STEP 1: CONTEXT & ACCEPTANCE CRITERIA"));
    assert!(brief.contains("index_search"));
    assert!(brief.contains("scope=\"rules\""));
    assert!(brief.contains("scope=\"files\""));
    assert!(brief.contains("### STEP 2: CODE & ARCHITECTURE AUDIT"));
    assert!(brief.contains("### CUSTOM REVIEW STANDARDS & CONVENTIONS"));
    assert!(brief.contains("Always require tempdir for test isolation."));
    assert!(brief.contains("### STEP 3: TEST & ACCEPTANCE VERIFICATION"));
    assert!(brief.contains("### STEP 4: STRUCTURED REPORT"));
    assert!(brief.contains("## Implementation Audit Report: <Title>"));
}

#[test]
fn plan_review_brief_contains_index_search_and_custom_instructions() {
    let brief = plan_review_brief(
        std::path::Path::new("/tmp/test_plan.md"),
        Some("Ensure all network calls have timeouts."),
    );

    assert!(brief.contains("adversarial software architecture and plan review agent"));
    assert!(brief.contains("File: /tmp/test_plan.md"));
    assert!(brief.contains("index_search"));
    assert!(brief.contains("scope=\"rules\""));
    assert!(brief.contains("scope=\"files\""));
    assert!(brief.contains("### CUSTOM REVIEW STANDARDS & CONVENTIONS"));
    assert!(brief.contains("Ensure all network calls have timeouts."));
    assert!(brief.contains("### STEP 4: REWRITE THE PLAN IN PLACE"));
    assert!(brief.contains("### STEP 5: STRUCTURED REPORT"));
}

/// #287 — Stuck reviewing buttons (`plan:noop` and `plan:noop_impl`) map to interactive keyboards
/// (`PlanKb::ApproveDiscard` and `PlanKb::CompletedReview`) when review is not running.
#[test]
fn interrupted_review_restores_interactive_markup() {
    // 1. plan:noop_impl -> PlanKb::CompletedReview carries "plan:review_impl"
    let completed = rows(PlanKb::CompletedReview);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0][0].1, "plan:review_impl");

    // 2. plan:noop -> PlanKb::ApproveDiscard carries "plan:ok", "plan:review", "plan:no"
    let editing = rows(PlanKb::ApproveDiscard);
    assert_eq!(editing.len(), 2);
    assert_eq!(editing[0][0].1, "plan:ok");
    assert_eq!(editing[1][0].1, "plan:review");
    assert_eq!(editing[1][1].1, "plan:no");
}

#[tokio::test]
async fn is_plan_reviewing_defaults_false_and_cleans_up_across_interruption() {
    let state = TelegramState::new();
    let session = Uuid::new_v4();

    // Default across boot / restart is false
    assert!(!state.is_plan_reviewing(session).await);

    // Setting true simulates in-flight review
    state.set_plan_reviewing(session, true).await;
    assert!(state.is_plan_reviewing(session).await);

    // Resetting false simulates completion or recovery cleanup
    state.set_plan_reviewing(session, false).await;
    assert!(!state.is_plan_reviewing(session).await);
}
