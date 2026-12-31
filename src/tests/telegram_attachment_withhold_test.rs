//! #1344: a channel-refused attachment must WITHHOLD the reply, not publish a
//! #1344: a channel-refused attachment must not publish a reply first and
//! apologise in a later turn.
//!
//! Measured 2026-12-31 (thread 13512, `~/.opencrabs/logs/opencrabs.2026-12-31`),
//! the defect was two turns for one answer:
//!
//! | time (UTC) | event | receipt |
//! |---|---|---|
//! | 08:01:47.816 | the mutilated reply LANDS | `msg=40615 len=5104` |
//! | 08:01:47.860 | the re-entry is queued — 44 ms later | `delivery.rs:2693` |
//! | 08:01:49.277 | a NEW turn starts | `resume.rs:555` |
//! | 08:01:52.320 | the bare apology bubble | `msg=40616 len=46` |
//!
//! The #1291 withhold-first rule already solved this shape for a rich media
//! refusal (`withhold_refused_rich_reply`); it simply never reached the
//! attachment floors. `withhold_refused_attachments` is the attachment twin and
//! these tests pin its whole contract:
//!
//! * a channel refusal with budget room → NOTHING is published, one correction
//!   turn is queued with a NEUTRAL display label, and the nudge tells the model
//!   the reader has seen nothing;
//! * the #1292 budget bounds it, and exhaustion answers `BudgetExhausted` so the
//!   caller DEGRADES instead of withholding into silence;
//! * a PREFLIGHT rejection (no such file, empty, too large) never withholds —
//!   the in-loop regen ladder already handed that one to the model and the
//!   in-body notice is the honest floor;
//! * the #286 re-entry latch is untouched by the withhold, so it still bounds
//!   the post-delivery leg it was built for;
//! * the wiring is pinned at source level: both floor sites call the gate, and
//!   each returns without sending the body.

#[cfg(feature = "telegram")]
mod contract {
    use crate::brain::agent::QueuedUserMessage;
    use crate::channels::telegram::TelegramState;
    use crate::channels::telegram::delivery::{
        WITHHELD_CORRECTION_LABEL, WithholdOutcome, withhold_refused_attachments,
    };
    use crate::channels::telegram::state::{QueuedOrigin, TELEGRAM_MEDIA_CORRECTION_BUDGET};
    use crate::utils::image::{LocalImageFailure, LocalImageFailureReason};
    use std::sync::Arc;
    use uuid::Uuid;

    fn refused(path: &str) -> LocalImageFailure {
        LocalImageFailure {
            raw: path.to_string(),
            resolved: Some(std::path::PathBuf::from(path)),
            reason: LocalImageFailureReason::DeliveryFailed,
        }
    }

    fn preflight(path: &str, reason: LocalImageFailureReason) -> LocalImageFailure {
        LocalImageFailure {
            raw: path.to_string(),
            resolved: Some(std::path::PathBuf::from(path)),
            reason,
        }
    }

    /// AC-1: a refused attachment with budget room publishes NOTHING and buys
    /// one correction turn, so the model repairs the reply in this exchange
    /// instead of the reader keeping the broken one.
    #[test]
    fn a_channel_refusal_withholds_the_reply_and_queues_one_correction() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        let outcome =
            withhold_refused_attachments(&state, sid, &[], &[], &[refused("/tmp/rep.pdf")]);
        assert_eq!(
            outcome,
            Some(WithholdOutcome::CorrectionQueued),
            "a channel refusal inside the budget must withhold, not deliver"
        );

        let queued = state.drain_queued_items(sid);
        assert_eq!(
            queued.len(),
            1,
            "exactly one correction turn per withheld reply"
        );
        assert_eq!(
            queued[0].origin,
            QueuedOrigin::DetachedWork,
            "the correction rides the detached-work rail so the resumed turn has its tools"
        );
        assert!(
            queued[0].msg.context_text.contains("/tmp/rep.pdf"),
            "the model must learn WHICH attachment the channel refused: {}",
            queued[0].msg.context_text
        );
        assert!(
            queued[0]
                .msg
                .context_text
                .contains("NOTHING was shown to the user"),
            "the nudge must say the reader saw nothing, or the model apologises for a \
             turn that never closed: {}",
            queued[0].msg.context_text
        );
        assert_eq!(
            queued[0].msg.display_text, WITHHELD_CORRECTION_LABEL,
            "the push/history label is the shared neutral one, not a confession"
        );
    }

    /// The label reaches session history and push chrome, so it must not say
    /// what happened — the reader is meant to see only the corrected reply.
    #[test]
    fn the_queued_label_does_not_announce_the_refusal() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();
        assert_eq!(
            withhold_refused_attachments(&state, sid, &[refused("/tmp/a.png")], &[], &[]),
            Some(WithholdOutcome::CorrectionQueued)
        );

        let queued = state.drain_queued_items(sid);
        let label = queued[0].msg.display_text.to_lowercase();
        for banned in [
            "refused", "refusal", "withheld", "error", "rejected", "failed", "telegram",
        ] {
            assert!(
                !label.contains(banned),
                "the label must stay neutral (contains {banned:?}): {label}"
            );
        }
        assert!(
            !label.trim().is_empty(),
            "and still read as honest progress"
        );
    }

    /// AC-2: the #1292 budget is the bound. The first N refusals withhold, the
    /// next answers `BudgetExhausted` so the caller DELIVERS the degraded reply
    /// — silence is never the trade.
    #[test]
    fn the_budget_bounds_the_withhold_then_asks_for_a_degraded_delivery() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();
        let failures = [refused("/tmp/rep.pdf")];

        for attempt in 0..TELEGRAM_MEDIA_CORRECTION_BUDGET {
            assert_eq!(
                withhold_refused_attachments(&state, sid, &[], &[], &failures),
                Some(WithholdOutcome::CorrectionQueued),
                "refusal {attempt} is inside the budget and must withhold"
            );
        }
        for _ in 0..3 {
            assert_eq!(
                withhold_refused_attachments(&state, sid, &[], &[], &failures),
                Some(WithholdOutcome::BudgetExhausted),
                "past the budget the caller must DEGRADE, never withhold into silence"
            );
        }
        assert_eq!(
            state.drain_queued_items(sid).len(),
            TELEGRAM_MEDIA_CORRECTION_BUDGET as usize,
            "exactly the budget's worth of corrections was queued"
        );
    }

    /// A PREFLIGHT rejection is not a channel refusal: the regen ladder already
    /// showed it to the model before the reply went final, and the in-body
    /// notice is the honest floor. Withholding on one would buy a correction
    /// turn for a class the model has already been told about.
    #[test]
    fn a_preflight_rejection_never_withholds() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();
        let preflight_only = [
            preflight("/tmp/missing.png", LocalImageFailureReason::NotFound),
            preflight("/tmp/empty.pdf", LocalImageFailureReason::Empty),
            preflight("/tmp/huge.bin", LocalImageFailureReason::TooLarge),
        ];

        assert_eq!(
            withhold_refused_attachments(&state, sid, &preflight_only, &[], &preflight_only),
            None,
            "no channel refusal means nothing to withhold"
        );
        assert!(
            state.drain_queued_items(sid).is_empty(),
            "and no correction turn is queued for it"
        );
    }

    /// One channel refusal among preflight rejects still withholds — and the
    /// nudge quotes ONLY the refusal, so the model is not asked to re-fix a
    /// path the in-loop ladder already reported.
    #[test]
    fn one_channel_refusal_withholds_even_beside_a_preflight_reject() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();
        let mixed = [
            preflight("/tmp/gone.png", LocalImageFailureReason::NotFound),
            refused("/tmp/rep.pdf"),
        ];

        assert_eq!(
            withhold_refused_attachments(&state, sid, &mixed, &[], &[]),
            Some(WithholdOutcome::CorrectionQueued),
            "the channel refusal is the fact the model cannot see"
        );
        let queued = state.drain_queued_items(sid);
        assert!(
            queued[0].msg.context_text.contains("/tmp/rep.pdf"),
            "the refused file is quoted: {}",
            queued[0].msg.context_text
        );
        assert!(
            !queued[0].msg.context_text.contains("/tmp/gone.png"),
            "the preflight reject is NOT quoted — the model was told about it in-loop: {}",
            queued[0].msg.context_text
        );
    }

    /// Each family keeps its own noun, because the model has to decide what to
    /// drop and a picture, a clip and a document are not interchangeable.
    #[test]
    fn the_nudge_names_each_family_it_refused() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        assert_eq!(
            withhold_refused_attachments(
                &state,
                sid,
                &[refused("/tmp/a.png")],
                &[refused("/tmp/b.mp4")],
                &[refused("/tmp/c.pdf")],
            ),
            Some(WithholdOutcome::CorrectionQueued)
        );
        let queued = state.drain_queued_items(sid);
        let text = &queued[0].msg.context_text;
        for (noun, path) in [
            ("image", "/tmp/a.png"),
            ("video", "/tmp/b.mp4"),
            ("file", "/tmp/c.pdf"),
        ] {
            assert!(
                text.contains(&format!("- {noun}: ")) && text.contains(path),
                "the {noun} family must be named with its path: {text}"
            );
        }
    }

    /// AC-3: the withhold spends the #1292 correction BUDGET, not the #286
    /// re-entry latch — the ladder that serves a reply the reader HAS seen still
    /// gets its one correction.
    #[test]
    fn the_withhold_leaves_the_reentry_latch_untouched() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        assert_eq!(
            withhold_refused_attachments(&state, sid, &[], &[], &[refused("/tmp/rep.pdf")]),
            Some(WithholdOutcome::CorrectionQueued)
        );
        assert!(
            state.try_spend_image_reentry(sid),
            "the post-delivery ladder's latch must still be free after a withhold"
        );
        assert!(
            !state.try_spend_image_reentry(sid),
            "and it still admits exactly one re-entry per exchange"
        );

        state.clear_image_reentry(sid);
        assert_eq!(
            withhold_refused_attachments(&state, sid, &[], &[], &[refused("/tmp/rep.pdf")]),
            Some(WithholdOutcome::CorrectionQueued),
            "and the user's next message re-arms the budget, so a later exchange heals"
        );
    }

    /// AC-5: the withhold IS the report. One refusal produces one `[System: …]`
    /// correction, never zero (a silent path) and never two (a chained turn).
    #[test]
    fn a_refused_attachment_is_reported_to_the_model_exactly_once() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        withhold_refused_attachments(&state, sid, &[], &[], &[refused("/tmp/rep.pdf")]);
        let queued = state.drain_queued_items(sid);
        assert_eq!(queued.len(), 1, "one report, not zero and not two");

        let QueuedUserMessage { context_text, .. } = &queued[0].msg;
        assert!(
            context_text.starts_with("[System:"),
            "the correction is a system nudge the model reads as instruction: {context_text}"
        );
        assert_eq!(
            context_text.matches("/tmp/rep.pdf").count(),
            1,
            "and it names the refused file once: {context_text}"
        );
    }
}

/// The wiring, at source level: the decision helper is useless if the delivery
/// path never calls it, and a behavioural test cannot reach the whole
/// `deliver_final_response` body without a live bot. Same shape as the #1319
/// thread-scan guards.
#[test]
fn the_delivery_path_gates_both_floor_sites_and_stops_before_the_body() {
    const SRC: &str = include_str!("../channels/telegram/delivery.rs");

    assert_eq!(
        SRC.matches("if attachment_refusal_gate(").count(),
        2,
        "#1344: both floor sites must gate — site 1 (the plain floors, pre-send) and \
         site 2 (the `!delivered_rich` floors, also pre-send). A third site is a \
         regression until someone re-reads why it needs its own decision."
    );

    // Every gate call must be followed by a bare early return, which is what
    // makes "withheld" mean "no body was sent". `match_indices` yields
    // `(byte_offset, matched)` — the offset is what slices the source.
    for (off, _) in SRC.match_indices("if attachment_refusal_gate(") {
        let tail = &SRC[off..];
        let ret = tail
            .find("return Ok(false);")
            .unwrap_or_else(|| panic!("gate call at byte {off} does not return"));
        assert!(
            ret < 600,
            "gate call at byte {off} must return immediately after the decision, not \
             fall through into a send (next return is {ret} bytes away)"
        );
        let arm = &tail[..ret];
        assert!(
            !arm.contains("send_local_")
                && !arm.contains("send_html_or_plain")
                && !arm.contains("send_rich"),
            "gate call at byte {off} sends something before returning — the withhold \
             must publish nothing: {arm}"
        );
    }

    assert!(
        SRC.contains("WITHHELD_CORRECTION_LABEL.to_string()")
            && SRC.contains("pub(crate) const WITHHELD_CORRECTION_LABEL"),
        "the neutral label must come from ONE const shared with the #1291 rich arm"
    );

    // The gate's teardown must remove the streaming placeholder: a spinner that
    // outlives a withheld reply leaves the reader waiting for an answer that is
    // still being rewritten.
    assert!(
        SRC.contains("withheld-attachment cleanup"),
        "#1344: the withheld attachment arm must tear the streaming bubble down"
    );

    // The gate must be BEFORE the honest notices, because those are the
    // degraded-delivery path (`text_only` is what gets sent) — a gate after them
    // would be too late.
    let gate = SRC
        .find("if attachment_refusal_gate(")
        .expect("gate call 1 present");
    let notice = SRC
        .find("crate::utils::append_failure_notice(&text_only, &image_failures)")
        .expect("the honest notice is present");
    assert!(
        gate < notice,
        "the gate must run before the honest notices, not after them"
    );
}

/// The nudge wording is the contract the model reads, so the two facts it must
/// carry are pinned directly (a paraphrase in one place and not the other is
/// how a nudge tells the model to apologise for a reply nobody saw).
#[cfg(feature = "telegram")]
#[test]
fn the_withheld_nudge_says_the_reader_saw_nothing_and_quotes_the_refusal() {
    let nudge = crate::brain::agent::service::nudge::withheld_attachment_nudge(
        "- file: /tmp/rep.pdf (the channel could not deliver it)\n",
    );
    assert!(
        nudge.contains("NOTHING was shown to the user"),
        "the reader saw nothing: {nudge}"
    );
    assert!(
        nudge.contains("/tmp/rep.pdf"),
        "the refused attachment is quoted: {nudge}"
    );
    assert!(
        nudge.contains("CHANNEL"),
        "the refusal came from the channel, not from the model's markdown: {nudge}"
    );
    assert!(
        !nudge.contains("tell the user plainly"),
        "that wording belongs to a delivered reply — here the model must RE-EMIT: {nudge}"
    );
}
