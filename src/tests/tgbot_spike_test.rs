//! SPIKE — can tgbot 0.49.0 deserialize our real Telegram update stream
//! without silently losing an update?
//!
//! This is a falsification experiment, not a feature: tgbot is a
//! dev-dependency ONLY and no production code imports it. Every fixture below
//! is deserialized twice — with `serde_json::from_str` and with
//! `serde_json::from_value` — because fork issue #354 turned on exactly that
//! distinction (teloxide's `from_value` path yielded an error kind for
//! everything, so `src/channels/telegram/raw_updates.rs` must use `from_str`).
//!
//! The decisive case is `silent_downgrade_*`: a KNOWN update whose field
//! carries a deviant type. tgbot's `UpdateType` ends in an untagged
//! `Unknown(JsonValue)` arm, and serde_derive compiles a mixed tagged/untagged
//! enum into "ignore any error from the typed arm and fall through to the
//! untagged one". If the typed `message` arm fails to parse, the whole update
//! silently becomes `UpdateType::Unknown` — teloxide's `UpdateKind::Error`
//! swallow wearing tgbot's clothes.

use serde_json::{Value, json};
use tgbot::types::{MessageData, ReplyTo, RichText, Update, UpdateType};

/// A one-word description of what a deserialization attempt produced: the
/// `UpdateType` variant on success, the error text on failure. Nothing else
/// is asserted through this helper — it only makes a red gate readable.
fn outcome_of(res: &Result<Update, String>) -> String {
    match res {
        Err(e) => e.clone(),
        Ok(update) => format!("Ok({})", kind_of(&update.update_type)),
    }
}

fn kind_of(update_type: &UpdateType) -> &'static str {
    match update_type {
        UpdateType::Message(_) => "Message",
        UpdateType::BotStatus(_) => "BotStatus",
        UpdateType::Unknown(_) => "Unknown",
        _ => "OtherTypedVariant",
    }
}

/// Deserialize one fixture BOTH ways (#354 parity).
fn parse_both(fixture: &Value) -> (Result<Update, String>, Result<Update, String>) {
    let text = fixture.to_string();
    let by_str = serde_json::from_str::<Update>(&text).map_err(|e| format!("Err({e})"));
    let by_value =
        serde_json::from_value::<Update>(fixture.clone()).map_err(|e| format!("Err({e})"));
    (by_str, by_value)
}

/// The positive-control vector from the spike brief, verbatim.
fn known_message_update() -> Value {
    json!({
        "update_id": 1,
        "message": {
            "message_id": 10,
            "date": 1700000000,
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi"
        }
    })
}

/// CASE 1 — POSITIVE CONTROL. Without this the spike could not observe a typed
/// outcome at all.
#[test]
fn positive_control_known_message_is_typed_by_both_deserializers() {
    let fixture = known_message_update();
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(
        outcome_of(&by_str),
        "Ok(Message)",
        "from_str must type a known message update"
    );
    assert_eq!(
        outcome_of(&by_value),
        "Ok(Message)",
        "from_value must type a known message update"
    );

    let update = by_str.expect("typed update");
    assert_eq!(update.id, 1, "update_id survives as i64");

    let message = update
        .get_message()
        .expect("UpdateType::Message exposes get_message()");
    assert_eq!(
        message.get_text().map(|t| t.data.as_str()),
        Some("hi"),
        "the text content survives the parse"
    );

    // The `.0` probe. tgbot's `ChatPeerId` is a newtype over `Integer` whose
    // field is PRIVATE (`pub struct ChatPeerId(Integer)`), so the many teloxide
    // `ChatId(x)` / `x.0` sites in our tree have NO tgbot equivalent: the
    // numeric value is reachable only through `From<ChatPeerId> for Integer`
    // or `Display`.
    let chat_id = update.get_chat_id().expect("chat id is present");
    assert_eq!(
        i64::from(chat_id),
        -100123,
        "numeric chat id survives via From<ChatPeerId> for Integer"
    );
    assert_eq!(chat_id.to_string(), "-100123");
}

/// CASE 2 — unknown update TYPE must land in `UpdateType::Unknown` with its
/// payload INTACT (not nulled, not dropped).
#[test]
fn unknown_update_type_lands_in_unknown_with_payload_intact() {
    let fixture = json!({
        "update_id": 2,
        "some_future_update": { "foo": 1 }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(
        outcome_of(&by_str),
        "Ok(Unknown)",
        "from_str: an unknown update type must be UpdateType::Unknown, not an Err"
    );
    assert_eq!(
        outcome_of(&by_value),
        "Ok(Unknown)",
        "from_value: an unknown update type must be UpdateType::Unknown, not an Err"
    );

    for res in [&by_str, &by_value] {
        let update = res.as_ref().expect("typed update");
        match &update.update_type {
            UpdateType::Unknown(payload) => assert_eq!(
                payload,
                &json!({ "some_future_update": { "foo": 1 } }),
                "the unknown payload must survive verbatim"
            ),
            other => panic!("expected UpdateType::Unknown(..), got {other:?}"),
        }
    }
}

/// The Bot API 10.4 `rich_texts` array from the #1307 incident: each member is
/// one SEPARATE quoted text of the rich message (joined with `\n` by our
/// decoder); inline runs live in a NESTED array inside one member.
fn rich_texts() -> Value {
    json!([
        ["Smoke passed — ", { "type": "bold", "text": "all 12 checks green" }],
        "second quoted paragraph"
    ])
}

/// CASE 3 — the #1307 case in a new coat. A known `message` update whose
/// `quote` carries `rich_texts` must still type as Message (NOT Unknown), and
/// the question is whether tgbot's own `TextQuote::rich_texts` field holds the
/// content.
#[test]
fn rich_texts_quote_still_types_as_message() {
    // Official Message shape: `quote` is a TOP-LEVEL field beside
    // `reply_to_message` (see rich_decode.rs's doc comment), and the typed
    // `text` is empty when the quote was chosen from a rich message.
    let fixture = json!({
        "update_id": 3,
        "message": {
            "message_id": 12,
            "date": 1700000001,
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi",
            "quote": {
                "text": "",
                "rich_texts": rich_texts(),
                "position": 0,
                "is_manual": true
            }
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(
        outcome_of(&by_str),
        "Ok(Message)",
        "from_str: a quote carrying rich_texts must not downgrade the update"
    );
    assert_eq!(
        outcome_of(&by_value),
        "Ok(Message)",
        "from_value: a quote carrying rich_texts must not downgrade the update"
    );

    let update = by_str.expect("typed update");
    let message = update.get_message().expect("Message variant");
    let quote = message.quote.as_ref().expect("Message.quote is Some");
    assert_eq!(quote.position, 0);
    assert_eq!(quote.is_manual, Some(true));
    assert_eq!(quote.text.data, "", "the typed text is empty as sent");

    let texts = quote
        .rich_texts
        .as_ref()
        .expect("TextQuote::rich_texts exists and is populated");
    assert_eq!(
        texts.len(),
        2,
        "both quoted texts survive, not just the first"
    );
    assert!(
        matches!(texts.first(), Some(RichText::Array(_))),
        "the inline-run member is a nested array of runs, got {:?}",
        texts.first()
    );
    assert!(
        matches!(texts.get(1), Some(RichText::PlainText(s)) if s.as_str() == "second quoted paragraph"),
        "the plain member survives verbatim, got {:?}",
        texts.get(1)
    );
}

/// CASE 3b — the nested placement (`reply_to_message.quote`), which the brief
/// names and our decoder accepts as a fallback. Both levels must parse.
#[test]
fn nested_reply_to_message_quote_with_rich_texts_still_types_as_message() {
    let fixture = json!({
        "update_id": 4,
        "message": {
            "message_id": 13,
            "date": 1700000002,
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi",
            "reply_to_message": {
                "message_id": 11,
                "date": 1700000000,
                "chat": { "id": -100123, "type": "supergroup", "title": "T" },
                "from": { "id": 1, "is_bot": false, "first_name": "A" },
                "text": "hi",
                "quote": {
                    "text": "",
                    "rich_texts": rich_texts(),
                    "position": 0,
                    "is_manual": true
                }
            }
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(outcome_of(&by_str), "Ok(Message)");
    assert_eq!(outcome_of(&by_value), "Ok(Message)");

    let update = by_str.expect("typed update");
    let message = update.get_message().expect("Message variant");
    assert!(
        message.quote.is_none(),
        "the outer message carries no quote of its own"
    );
    match message.reply_to.as_ref() {
        Some(ReplyTo::Message(inner)) => {
            let inner_quote = inner
                .quote
                .as_ref()
                .expect("the nested quote is on the reply_to_message");
            assert_eq!(
                inner_quote.rich_texts.as_ref().map(Vec::len),
                Some(2),
                "the nested rich_texts array survives too"
            );
        }
        other => panic!("expected ReplyTo::Message(..), got {other:?}"),
    }
}

/// CASE 4 — THE DECISIVE ONE. A KNOWN `message` update whose `chat.id` carries
/// a deviant type (a string, the legal shape of a public channel's
/// `@username`). Three possible outcomes: typed Message, hard Err, or SILENT
/// fall into `Unknown`. This asserts the observed outcome so the gate proves
/// which one it is.
#[test]
fn silent_downgrade_chat_id_as_username_string_becomes_unknown() {
    let fixture = json!({
        "update_id": 5,
        "message": {
            "message_id": 14,
            "date": 1700000003,
            "chat": {
                "id": "@channel",
                "type": "channel",
                "title": "C",
                "username": "@channel"
            },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi"
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    // If this assertion fails the outcome was NOT the silent downgrade, and
    // the printed value says exactly what it was instead.
    assert_eq!(
        outcome_of(&by_str),
        "Ok(Unknown)",
        "from_str outcome for a message with a deviant chat.id"
    );
    assert_eq!(
        outcome_of(&by_value),
        "Ok(Unknown)",
        "from_value outcome for a message with a deviant chat.id"
    );

    for res in [&by_str, &by_value] {
        let update = res.as_ref().expect("the parse does NOT fail loudly");
        // The #354 signature: the update is a `message` on the wire, but every
        // typed accessor is now empty.
        assert!(
            update.get_message().is_none(),
            "silent downgrade: get_message() is None for a real message update"
        );
        assert!(
            update.get_chat_id().is_none(),
            "silent downgrade: get_chat_id() is None for a real message update"
        );
        match &update.update_type {
            UpdateType::Unknown(payload) => {
                // The BYTES survive even though the typed parse does not:
                // `enum_untagged::deserialize` buffers the whole input into
                // `__content` BEFORE the tagged attempt runs and gives that
                // attempt a borrowed `ContentRefDeserializer`
                // (serde_derive de/enum_untagged.rs:46-49), so the failed
                // typed arm cannot consume the payload.
                assert_eq!(
                    payload.pointer("/message/chat/id"),
                    Some(&json!("@channel")),
                    "the deviant field survives verbatim inside the Unknown payload: {payload}"
                );
                assert_eq!(
                    payload.pointer("/message/text"),
                    Some(&json!("hi")),
                    "the message text survives inside the Unknown payload: {payload}"
                );
            }
            other => panic!("expected UpdateType::Unknown(..), got {other:?}"),
        }
    }
}

/// CASE 4b — the same silent downgrade, reached through a REAL forward-looking
/// payload: a rich-text element whose `type` tgbot does not model. Nothing is
/// malformed; Telegram simply added a rich-text style. The typed arm fails and
/// the entire update becomes Unknown.
#[test]
fn silent_downgrade_unknown_rich_text_element_type_becomes_unknown() {
    let fixture = json!({
        "update_id": 6,
        "message": {
            "message_id": 15,
            "date": 1700000004,
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi",
            "quote": {
                "text": "",
                "rich_texts": [ { "type": "sparkle", "text": "x" } ],
                "position": 0,
                "is_manual": true
            }
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(
        outcome_of(&by_str),
        "Ok(Unknown)",
        "from_str outcome for an unmodelled rich-text element type"
    );
    assert_eq!(
        outcome_of(&by_value),
        "Ok(Unknown)",
        "from_value outcome for an unmodelled rich-text element type"
    );

    for res in [&by_str, &by_value] {
        let update = res.as_ref().expect("the parse does NOT fail loudly");
        assert!(update.get_message().is_none());
        match &update.update_type {
            UpdateType::Unknown(payload) => assert_eq!(
                payload.pointer("/message/quote/rich_texts/0/type"),
                Some(&json!("sparkle")),
                "the unmodelled element survives inside the Unknown payload: {payload}"
            ),
            other => panic!("expected UpdateType::Unknown(..), got {other:?}"),
        }
    }
}

/// CASE 4e — the byte-level question the raw-stash design turns on: when a
/// KNOWN update silently downgrades to `Unknown`, does the tag-STILL carry the
/// update's JSON?
///
/// It does. `enum_untagged::deserialize` buffers the whole input into
/// `__content` before the tagged attempt runs and hands that attempt a
/// borrowed `ContentRefDeserializer` (serde_derive de/enum_untagged.rs:46-49),
/// so the failed typed arm cannot consume the payload — the untagged
/// `Unknown(JsonValue)` arm still reads the original object. A downgrade is
/// therefore NOT a byte loss; it is purely a loss of TYPE.
#[test]
fn unknown_fallback_keeps_the_bytes_of_a_failed_known_update() {
    let fixture = json!({
        "update_id": 11,
        "message": {
            "message_id": 18,
            "date": 1700000008,
            "chat": {
                "id": "@channel",
                "type": "channel",
                "title": "C",
                "username": "@channel"
            },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi"
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    for res in [&by_str, &by_value] {
        let update = res.as_ref().expect("the parse does NOT fail loudly");
        match &update.update_type {
            UpdateType::Unknown(payload) => {
                let kept = payload.to_string();
                assert_eq!(
                    payload.pointer("/message/chat/id"),
                    Some(&json!("@channel")),
                    "the Unknown payload kept: {kept}"
                );
                assert_eq!(
                    payload.pointer("/message/message_id"),
                    Some(&json!(18)),
                    "the Unknown payload kept: {kept}"
                );
            }
            other => panic!("expected UpdateType::Unknown(..), got {other:?}"),
        }
    }
}

/// CASE 4c — the OTHER failure mode, and it is not `Unknown`: inside a KNOWN
/// message, an unmodelled content field is silently DROPPED while the update
/// still types as Message. This is exactly teloxide's `#354` content loss.
#[test]
fn unknown_content_field_in_known_message_is_silently_dropped() {
    let fixture = json!({
        "update_id": 7,
        "message": {
            "message_id": 16,
            "date": 1700000005,
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "text": "hi",
            "future_content": { "foo": 1 }
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(outcome_of(&by_str), "Ok(Message)");
    assert_eq!(outcome_of(&by_value), "Ok(Message)");

    let update = by_str.expect("typed update");
    let message = update.get_message().expect("Message variant");
    assert!(
        matches!(&message.data, MessageData::Text(text) if text.data == "hi"),
        "the modelled content still types, got {:?}",
        message.data
    );

    // Nothing in the typed model can reach `future_content`: re-serializing
    // the parsed update proves the field was discarded at the parse boundary.
    let reserialized = serde_json::to_value(&update).expect("the parsed update serializes");
    assert!(
        reserialized.pointer("/message/future_content").is_none(),
        "unknown content field must be gone after a typed round trip: {reserialized}"
    );
}

/// CASE 4d — contrast with 4c: when a message carries ONLY unmodelled content,
/// tgbot keeps it verbatim as `MessageData::Unknown(JsonValue)` instead of
/// dropping it. That is the arm that makes the migrate-able parts of our
/// raw-stash handler viable — but it does NOT rescue 4c.
#[test]
fn unmodelled_message_content_is_kept_as_message_data_unknown() {
    let fixture = json!({
        "update_id": 8,
        "message": {
            "message_id": 17,
            "date": 1700000006,
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "future_content": { "foo": 1 }
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(outcome_of(&by_str), "Ok(Message)");
    assert_eq!(outcome_of(&by_value), "Ok(Message)");

    let update = by_str.expect("typed update");
    let message = update.get_message().expect("Message variant");
    assert!(message.get_text().is_none(), "no text in this message");
    match &message.data {
        MessageData::Unknown(payload) => assert_eq!(
            payload.pointer("/future_content"),
            Some(&json!({ "foo": 1 })),
            "the unmodelled content is preserved verbatim, got {payload}"
        ),
        other => panic!("expected MessageData::Unknown(..), got {other:?}"),
    }
}

/// CASE 5 — a renamed variant: `my_chat_member` is a per-variant
/// `#[serde(rename = "my_chat_member")]` on `UpdateType::BotStatus` under
/// `rename_all = "snake_case"`. If the rename were broken this would land in
/// Unknown (and the control below would still look green).
#[test]
fn my_chat_member_renamed_variant_deserializes() {
    let fixture = json!({
        "update_id": 9,
        "my_chat_member": {
            "chat": { "id": -100123, "type": "supergroup", "title": "T" },
            "date": 1700000007,
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
            "old_chat_member": {
                "status": "left",
                "user": { "id": 2, "is_bot": true, "first_name": "B" }
            },
            "new_chat_member": {
                "status": "member",
                "user": { "id": 2, "is_bot": true, "first_name": "B" }
            }
        }
    });
    let (by_str, by_value) = parse_both(&fixture);

    assert_eq!(
        outcome_of(&by_str),
        "Ok(BotStatus)",
        "from_str: my_chat_member must reach UpdateType::BotStatus"
    );
    assert_eq!(
        outcome_of(&by_value),
        "Ok(BotStatus)",
        "from_value: my_chat_member must reach UpdateType::BotStatus"
    );

    let update = by_str.expect("typed update");
    assert!(
        update.get_chat_id().is_some(),
        "the renames compose with the chat accessor"
    );
}
