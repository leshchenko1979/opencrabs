//! Tests for recovering a quoted excerpt of a RICH message (#1310).
//!
//! Bot API 10.4 (2026-11-09) added `TextQuote.rich_texts`: a quote chosen
//! from a rich message arrives with an EMPTY `text` and the excerpt in
//! `rich_texts` (an Array of RichText). teloxide-core 0.13.0 predates the
//! field, so its typed `TextQuote` drops it — the handler recovers it from
//! the raw payload the raw-aware listener (#354) stashed.
//!
//! Fixtures mirror the live Bot API shapes: `rich_texts` members are bare
//! strings or `{"type": "bold", "text": <RichText>}` objects joining to plain
//! text; `quote` sits top-level on the incoming Message, with the nested
//! `reply_to_message.quote` placement also accepted as a fallback.

use crate::channels::telegram::raw_updates::{stash_raw_message, take_raw_message};
use crate::channels::telegram::rich_decode::decode_quote_rich_texts;
use serde_json::json;

#[test]
fn rich_quote_recovers_excerpt_when_typed_text_is_empty() {
    // Field shape from the incident: empty `text`, populated `rich_texts`.
    // Per `ReplyParameters.quote_rich_texts` each array element is a
    // SEPARATE quoted text of the rich message (paragraph, heading, table
    // cell, ...), and inline runs live in a NESTED array inside one element
    // (RichText is "a String, an Array of RichText, or a typed object").
    let raw = json!({
        "message_id": 500,
        "message_thread_id": 7,
        "quote": {
            "text": "",
            "rich_texts": [
                ["Smoke passed — ", { "type": "bold", "text": "all 12 checks green" }],
                "second quoted paragraph"
            ],
            "position": 0,
            "is_manual": true
        }
    });
    assert_eq!(
        decode_quote_rich_texts(&raw).as_deref(),
        Some("Smoke passed — all 12 checks green\nsecond quoted paragraph")
    );
}

#[test]
fn rich_quote_accepts_nested_reply_to_message_quote() {
    // Fallback placement: quote nested inside reply_to_message.
    let raw = json!({
        "message_id": 501,
        "reply_to_message": {
            "message_id": 480,
            "quote": {
                "text": "",
                "rich_texts": [
                    ["Stage", { "type": "bold", "text": "Status" }],
                    "build ok"
                ]
            }
        }
    });
    assert_eq!(
        decode_quote_rich_texts(&raw).as_deref(),
        Some("StageStatus\nbuild ok")
    );
}

#[test]
fn quote_with_empty_text_and_no_rich_texts_is_not_fabricated() {
    // Control: no rich_texts → nothing to recover, must stay None rather
    // than inventing an excerpt from the surrounding message.
    let raw = json!({
        "message_id": 502,
        "quote": { "text": "", "position": 3, "is_manual": true },
        "reply_to_message": { "message_id": 480, "text": "the original body" }
    });
    assert_eq!(decode_quote_rich_texts(&raw), None);
}

#[test]
fn quote_with_empty_rich_texts_array_is_not_fabricated() {
    let raw = json!({
        "message_id": 503,
        "quote": { "text": "", "rich_texts": [] }
    });
    assert_eq!(decode_quote_rich_texts(&raw), None);
}

#[test]
fn plain_text_quote_is_left_to_the_typed_path() {
    // A classic plain-text quote (typed `text` present, no rich_texts): the
    // typed model already carries the excerpt, so the decoder yields None and
    // the handler's recovered_quote stays None — the typed text wins.
    let raw = json!({
        "message_id": 504,
        "quote": { "text": "highlighted bit", "position": 5, "is_manual": true },
        "reply_to_message": { "message_id": 480, "text": "some highlighted bit here" }
    });
    assert_eq!(decode_quote_rich_texts(&raw), None);
}

#[test]
fn raw_stash_take_is_one_shot() {
    // The quote path consumes the stash entry; the stash must hand the raw
    // payload over exactly once and then be empty for that key.
    let chat_id = 9_100_001i64;
    let message_id = 600i32;
    stash_raw_message(
        chat_id,
        message_id,
        json!({ "message_id": message_id, "quote": { "rich_texts": ["x"] } }),
    );
    let first = take_raw_message(chat_id, message_id);
    assert!(
        first.is_some(),
        "stashed raw payload must be retrievable once"
    );
    assert!(take_raw_message(chat_id, message_id).is_none());
}
