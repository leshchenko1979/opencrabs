use crate::brain::agent::context::*;
use crate::brain::provider::ContentBlock;
use crate::brain::provider::Message;
use uuid::Uuid;

#[test]
fn test_context_creation() {
    let session_id = Uuid::new_v4();
    let context = AgentContext::new(session_id, 4096);

    assert_eq!(context.session_id, session_id);
    assert_eq!(context.max_tokens, 4096);
    assert_eq!(context.token_count, 0);
    assert!(context.messages.is_empty());
}

#[test]
fn test_add_message() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 4096);

    let message = Message::user("Hello, how are you?");
    context.add_message(message);

    assert_eq!(context.messages.len(), 1);
    assert!(context.token_count > 0);
}

#[test]
fn test_system_brain() {
    let session_id = Uuid::new_v4();
    let context = AgentContext::new(session_id, 4096)
        .with_system_brain("You are a helpful assistant.".to_string());

    assert!(context.system_brain.is_some());
    assert!(context.token_count > 0);
}

#[test]
fn test_token_estimation() {
    let tokens = AgentContext::estimate_tokens("Hello world");
    assert!(tokens > 0);
    assert!(tokens < 10); // Should be around 2-3 tokens
}

#[test]
fn test_would_exceed_limit() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100);

    let message = Message::user("Hello");
    context.add_message(message);

    assert!(!context.would_exceed_limit(10));
    assert!(context.would_exceed_limit(1000));
}

#[test]
fn test_context_usage_pct() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100);

    // Add message that uses ~50 tokens
    let long_text = "a".repeat(200); // ~50 tokens
    let message = Message::user(long_text);
    context.add_message(message);

    let usage = context.context_usage_pct();
    assert!(usage > 0.0 && usage <= 100.0);
}

#[test]
fn test_trim_to_fit() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100);

    // Add several messages with longer text to ensure they exceed limit
    for i in 0..5 {
        let long_text = format!(
            "This is a longer message {} that will use more tokens to ensure we actually need to trim",
            i
        );
        let message = Message::user(long_text);
        context.add_message(message);
    }

    let original_count = context.messages.len();
    context.trim_to_fit(10); // Require 10 tokens space, forcing trimming

    // Should have removed some messages
    assert!(context.messages.len() < original_count);
}

#[test]
fn test_compact_with_summary_keeps_recent() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 10000);

    // Add 10 messages
    for i in 0..10 {
        context.add_message(Message::user(format!("Message {}", i)));
    }
    assert_eq!(context.messages.len(), 10);

    // Use 80% of max_tokens as budget — should keep all short messages
    let budget = (10000.0 * 0.80) as usize;
    context.compact_with_summary("Summary of old messages".to_string(), budget);

    // First message should be the compaction summary
    if let Some(ContentBlock::Text { text }) = context.messages[0].content.first() {
        assert!(text.contains("CONTEXT COMPACTION"));
        assert!(text.contains("Summary of old messages"));
    } else {
        panic!("First message should be a text compaction summary");
    }

    // Last kept message should be Message 9
    if let Some(ContentBlock::Text { text }) = context.messages.last().unwrap().content.first() {
        assert!(text.contains("Message 9"));
    } else {
        panic!("Last message should be Message 9");
    }
}

#[test]
fn test_compact_with_verbatim_tail_charges_the_summary_on_top() {
    // #943: `compact_with_summary` subtracts the summary's size from the
    // budget, so passing a tail budget directly keeps only the 2-message
    // structural floor whenever the summary is bigger than the tail — which it
    // always is, because the summary budget is 3 000 tokens. The wrapper has to
    // add the summary's own size back, and the discriminator is that it keeps
    // far more than the floor.
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 200_000);
    for i in 0..10 {
        context.add_message(Message::user(format!("Message {}", i)));
    }

    // A summary far larger than the 2 000-token tail we ask for.
    let big_summary = "s".repeat(12_000);
    context.compact_with_verbatim_tail(big_summary, 2_000);

    assert!(
        context.messages.len() > 3,
        "the tail collapsed to the 2-message floor because the summary ate the \
         budget: {} messages kept",
        context.messages.len()
    );
    if let Some(ContentBlock::Text { text }) = context.messages[0].content.first() {
        assert!(
            text.contains("CONTEXT COMPACTION"),
            "summary is not the anchor"
        );
    } else {
        panic!("First message should be a text compaction summary");
    }
    if let Some(ContentBlock::Text { text }) = context.messages.last().unwrap().content.first() {
        assert!(
            text.contains("Message 9"),
            "the newest message was not kept: {text}"
        );
    } else {
        panic!("Last message should be text");
    }
}

#[test]
fn test_compact_with_summary_recalculates_tokens() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 10000);

    // Add many large messages to build up token count
    for i in 0..20 {
        let big_text = format!("Large message {} {}", i, "x".repeat(400));
        context.add_message(Message::user(big_text));
    }

    let tokens_before = context.token_count;
    assert!(tokens_before > 0);

    // Very small budget — should drop most messages
    context.compact_with_summary("Brief summary".to_string(), 500);

    // Token count should be recalculated and less than before
    assert!(context.token_count < tokens_before);
    assert!(context.token_count > 0);
}

#[test]
fn test_compact_with_summary_fewer_messages_than_keep() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 10000);

    // Add only 2 messages — large budget should keep them all
    context.add_message(Message::user("Hello".to_string()));
    context.add_message(Message::user("World".to_string()));

    context.compact_with_summary("Summary".to_string(), 8000);

    // Should have: 1 summary + 2 original = 3
    assert_eq!(context.messages.len(), 3);
}

#[test]
fn test_compact_with_summary_preserves_system_brain_tokens() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 10000)
        .with_system_brain("You are an AI assistant".to_string());

    for i in 0..5 {
        context.add_message(Message::user(format!("Msg {}", i)));
    }

    context.compact_with_summary("Summary".to_string(), 500);

    // Token count should include system brain tokens
    let brain_tokens = AgentContext::estimate_tokens("You are an AI assistant");
    assert!(context.token_count >= brain_tokens);
}

#[test]
fn test_compact_empty_context() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 10000);

    // No messages, compact should still work
    context.compact_with_summary("Summary of nothing".to_string(), 8000);

    // Should have just the summary message
    assert_eq!(context.messages.len(), 1);
}

// ── #1063: the context counts at its model's vocabulary ─────────────────────

/// The same three compound identifiers `brain_tokenizer_test.rs` pins at 16
/// (`cl100k_base`) / 13 (`o200k_base`).
///
/// Duplicated rather than shared: both files are `#[cfg(test)]` modules with no
/// common fixture module, so the counts are re-pinned HERE as well — a drift in
/// either copy turns both red instead of letting the two files quietly disagree.
const MODEL_FIXTURE: &str = "compactionTargetPct backpressureCeilingPct preTruncatePct";

/// A message costs its text plus 4 tokens of role/separator overhead, so the
/// two encodings land at 20 and 17 for the fixture above.
const FIXTURE_CL100K_MESSAGE: usize = 20;
const FIXTURE_O200K_MESSAGE: usize = 17;

/// A model id the shared Claude table resolves, so `uses_o200k` is true.
const CLAUDE_MODEL: &str = "claude-opus-4-7";

/// The numerator half of the compaction gate (#1063): a context that knows it
/// is serving a Claude model counts its messages with `o200k_base`, the
/// vocabulary closest to that provider's own tokenizer. A context that knows
/// nothing keeps the family-blind `cl100k_base` — the pre-#1063 number.
#[test]
fn a_claude_context_counts_a_camel_case_message_with_o200k() {
    let session_id = Uuid::new_v4();

    let mut blind = AgentContext::new(session_id, 200_000);
    blind.add_message(Message::user(MODEL_FIXTURE));
    assert_eq!(
        blind.token_count, FIXTURE_CL100K_MESSAGE,
        "no model: 16 text tokens + 4 overhead"
    );

    let mut claude = AgentContext::new(session_id, 200_000).with_model(CLAUDE_MODEL);
    claude.add_message(Message::user(MODEL_FIXTURE));
    assert_eq!(
        claude.token_count, FIXTURE_O200K_MESSAGE,
        "claude: 13 text tokens + 4 overhead"
    );
}

/// The negative control: a model the Claude table does not know keeps the
/// cl100k number, so `uses_o200k` returning `false` is observable in a count
/// and not merely in a predicate.
#[test]
fn a_non_claude_context_keeps_the_cl100k_count() {
    assert!(!crate::brain::tokenizer::uses_o200k("gpt-4o"));

    let mut gpt = AgentContext::new(Uuid::new_v4(), 200_000).with_model("gpt-4o");
    gpt.add_message(Message::user(MODEL_FIXTURE));
    assert_eq!(
        gpt.token_count, FIXTURE_CL100K_MESSAGE,
        "gpt-4o must stay on cl100k_base"
    );
}

/// `with_model` re-derives a total that was counted before the model was
/// known — the `from_db_messages` shape — instead of leaving a cl100k figure
/// on an o200k turn.
#[test]
fn with_model_recounts_what_was_already_counted() {
    let mut context =
        AgentContext::new(Uuid::new_v4(), 200_000).with_system_brain(MODEL_FIXTURE.to_string());
    context.add_message(Message::user(MODEL_FIXTURE));
    assert_eq!(
        context.token_count,
        16 + FIXTURE_CL100K_MESSAGE,
        "brain (16, no overhead) + message (20)"
    );

    let recount = context.with_model(CLAUDE_MODEL);
    assert_eq!(
        recount.token_count,
        13 + FIXTURE_O200K_MESSAGE,
        "brain (13) + message (17) after the recount"
    );
}

/// The static counter is held as a function pointer at three production sites
/// (`.map(AgentContext::estimate_tokens_static)`), so its signature cannot
/// grow a model. The model-aware form is a separate function, and both are
/// pinned here: the pointer keeps the family-blind number, the `_for` form
/// gives the Claude one.
#[test]
fn the_static_counter_stays_a_function_pointer_and_is_family_aware() {
    let pointer: fn(&Message) -> usize = AgentContext::estimate_tokens_static;
    let message = Message::user(MODEL_FIXTURE);

    assert_eq!(
        pointer(&message),
        FIXTURE_CL100K_MESSAGE,
        "the pointer is family-blind by construction"
    );
    assert_eq!(
        AgentContext::estimate_tokens_static_for(&message, CLAUDE_MODEL),
        FIXTURE_O200K_MESSAGE,
        "a site that knows its model must call the _for form"
    );
}

/// The wired production path, not just the primitive: `delta_token_count`
/// feeds the compaction scope decision (`delta` vs consolidate), and it now
/// counts through the context's own model instead of the family-blind form.
#[test]
fn the_compaction_scope_count_is_family_aware() {
    let mut blind = AgentContext::new(Uuid::new_v4(), 200_000);
    blind.add_message(Message::user(MODEL_FIXTURE));
    assert_eq!(blind.delta_token_count(), FIXTURE_CL100K_MESSAGE);

    let mut claude = AgentContext::new(Uuid::new_v4(), 200_000).with_model(CLAUDE_MODEL);
    claude.add_message(Message::user(MODEL_FIXTURE));
    assert_eq!(claude.delta_token_count(), FIXTURE_O200K_MESSAGE);
}

// --- #1324: the pinned current exchange ---

/// #1324: the current exchange is pinned OUTSIDE the tail budget.
///
/// The specimen this reproduces: a long assistant report, then several tool
/// results and a user message. The two sides are the whole test — today's code
/// keeps the tool noise and loses the report, so asserting on the report's own
/// first and last bytes is the discriminator.
#[test]
fn test_1324_the_last_assistant_message_survives_the_tail_budget() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100_000);

    context.add_message(Message::user("an old question from earlier in the session"));
    // The report. ~16 000 chars ≈ 4 000 tokens, twice the 2 000-token tail.
    let report_body = "r".repeat(16_000);
    let report = format!("HEAD-OF-REPORT {report_body} TAIL-OF-REPORT 341877dc pushed");
    context.add_message(Message::assistant(report));

    // Mid-turn rows that followed it — the largest messages in the window, and
    // the reason the report fell out of the tail.
    for i in 0..6 {
        context.add_message(Message::user(format!(
            "tool output {i} {}",
            "t".repeat(6_000)
        )));
    }
    context.add_message(Message::user("go"));

    let production_tail = context.verbatim_tail_tokens();
    context.compact_with_verbatim_tail("SUMMARY".to_string(), production_tail);

    let kept: String = context
        .messages
        .iter()
        .filter_map(|m| match m.content.first() {
            Some(ContentBlock::Text { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        kept.contains("HEAD-OF-REPORT"),
        "#1324: the report's first bytes were evicted; kept {} messages",
        context.messages.len()
    );
    assert!(
        kept.contains("TAIL-OF-REPORT 341877dc pushed"),
        "#1324: the report's last bytes — the part that carries the outcome — were evicted"
    );
    assert!(
        kept.contains("go"),
        "#1324: the user message that opened the continuation was dropped"
    );
}

/// #1324: `keep_token_budget == 0` is the clean-compaction contract and the pin
/// must not quietly defeat it — several callers rely on the window being
/// replaced by the marker alone.
#[test]
fn test_1324_the_pin_does_not_defeat_a_clean_compaction() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100_000);
    context.add_message(Message::user("earlier"));
    context.add_message(Message::assistant("a report that must NOT be pinned"));

    context.compact_with_summary("SUMMARY".to_string(), 0);

    assert_eq!(
        context.messages.len(),
        1,
        "keep_token_budget 0 must still keep nothing but the marker"
    );
}

/// #1324: the ceiling. A pinned region above half the window must be abandoned,
/// and the marker must SAY SO — a silent fallback is the failure mode this test
/// exists to prevent.
#[test]
fn test_1324_an_oversized_exchange_is_abandoned_and_the_marker_says_so() {
    let session_id = Uuid::new_v4();
    let window = 10_000; // ceiling is window/2 = 5 000 tokens
    let mut context = AgentContext::new(session_id, window);
    context.add_message(Message::user("earlier"));
    // ~80 000 chars ≈ 20 000 tokens, far above the ceiling.
    context.add_message(Message::assistant("x".repeat(80_000)));

    context.compact_with_verbatim_tail("SUMMARY".to_string(), 500);

    let marker = match context.messages[0].content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text marker, got {other:?}"),
    };
    assert!(
        marker.contains("#1324"),
        "the marker must name the abandonment; got: {marker}"
    );
    assert!(
        marker.contains("ceiling"),
        "the marker must name the ceiling it exceeded"
    );
}

/// #1324: the kept slice must never begin with a tool_result whose tool_use was
/// cut — the pin moves the start BACKWARD to an assistant message, so it cannot
/// introduce that shape, and this pins the invariant.
#[test]
fn test_1324_the_kept_slice_never_begins_with_an_orphaned_tool_result() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100_000);
    context.add_message(Message::user("earlier"));
    context.add_message(Message::assistant("report"));
    for i in 0..4 {
        context.add_message(Message::user(format!("result {i}")));
    }

    context.compact_with_verbatim_tail("SUMMARY".to_string(), 100);

    // Message 0 is the marker; whatever follows must not open with a result
    // orphaned by the cut.
    assert!(context.messages.len() > 1);
    let first_kept = context
        .messages
        .get(1)
        .and_then(|m| m.content.first())
        .and_then(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        !first_kept.starts_with("result "),
        "#1324: the kept slice opened with a tool_result, which the provider rejects"
    );
}

// --- #1324 delta arm: the pin must reach the DELTA path ---

/// #1324: the delta arm was measured failing in the field (smoke, 2026-12-31):
/// marker rowid 80264, session 3734af31, last assistant row 80251 — the
/// 158 554-char daily-cycle report — and the fingerprint the report ended on
/// (`**What now/next:** next cycle 2027-01-01 05:26 MSK.`) was gone from the
/// 11 865-char marker, with 2 boundary rows kept and no verbatim exchange at
/// all.
///
/// The pin lived only in `compact_with_banner`, and this arm short-circuited to
/// `truncate(idx + 1)` whenever a prior marker existed — which is every delta
/// pass after the first. So a second compaction lost the current exchange even
/// though a first one kept it.
#[test]
fn test_1324_the_pin_reaches_the_delta_arm() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100_000);

    context.add_message(Message::user("first task"));
    // A prior marker, so the NEXT compaction takes the delta arm.
    context.compact_with_verbatim_tail("FIRST-SUMMARY".to_string(), 0);

    context.add_message(Message::user("carry on"));
    // The report — ~16 000 chars, far past any tail budget.
    let report_body = "r".repeat(16_000);
    context.add_message(Message::assistant(format!(
        "REPORT-HEAD {report_body} **What now/next:** next cycle 2027-01-01 05:26 MSK."
    )));
    // Mid-turn rows after it: the largest messages in the window.
    for i in 0..6 {
        context.add_message(Message::user(format!(
            "tool output {i} {}",
            "t".repeat(6_000)
        )));
    }

    context.compact_with_delta_summary("DELTA-SUMMARY".to_string());

    let kept: String = context
        .messages
        .iter()
        .filter_map(|m| match m.content.first() {
            Some(ContentBlock::Text { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        kept.contains("REPORT-HEAD"),
        "#1324: the delta arm dropped the report's head; kept {} messages",
        context.messages.len()
    );
    assert!(
        kept.contains("next cycle 2027-01-01 05:26 MSK"),
        "#1324: the delta arm dropped the report's last line — the field fingerprint"
    );
    assert!(
        kept.contains("DELTA-SUMMARY"),
        "#1324: the delta marker itself was lost"
    );
}

/// #1324: a delta pass with NO assistant message in the region keeps its old
/// behaviour — the frozen segments stand, the delta is dropped, and the marker
/// is the only new row.
#[test]
fn test_1324_a_delta_with_no_assistant_message_still_drops_the_delta() {
    let session_id = Uuid::new_v4();
    let mut context = AgentContext::new(session_id, 100_000);
    context.add_message(Message::user("first task"));
    context.compact_with_verbatim_tail("FIRST-SUMMARY".to_string(), 0);
    context.add_message(Message::user("just a user line"));

    let len_before = context.messages.len();
    context.compact_with_delta_summary("DELTA-SUMMARY".to_string());

    assert!(
        context.messages.len() < len_before + 1,
        "#1324: nothing to pin, so the delta must still be dropped"
    );
    assert_eq!(
        context.messages.len(),
        2,
        "#1324: the prior marker + the new delta marker is the whole window"
    );
}

/// #1324: the delta ceiling is charged against the region the arm actually
/// destroys — never the frozen segments above the marker, which it keeps
/// unconditionally.
#[test]
fn test_1324_the_delta_pin_ceiling_excludes_the_frozen_segments() {
    let session_id = Uuid::new_v4();
    let window = 20_000; // ceiling = 10 000 tokens
    let mut context = AgentContext::new(session_id, window);
    context.add_message(Message::user("first task"));
    // A big frozen segment: ~60 000 chars ≈ 15 000 tokens, above the ceiling
    // on its own. If the ceiling charged it, NO delta pin could ever stand.
    context.compact_with_verbatim_tail(format!("FIRST-SUMMARY {}", "s".repeat(60_000)), 0);
    context.add_message(Message::user("carry on"));
    context.add_message(Message::assistant("SMALL-REPORT-TO-PIN"));

    context.compact_with_delta_summary("DELTA-SUMMARY".to_string());

    let kept: String = context
        .messages
        .iter()
        .filter_map(|m| match m.content.first() {
            Some(ContentBlock::Text { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        kept.contains("SMALL-REPORT-TO-PIN"),
        "#1324: a frozen segment charged against the delta ceiling killed a pin it must not see"
    );
    assert!(
        !kept.contains("#1324"),
        "#1324: no abandonment marker may be emitted when the pin fits"
    );
}
