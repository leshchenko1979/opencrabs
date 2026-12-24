//! #1301 tests for the shared notify header wire shape
//! (`src/brain/agent/service/notify_header.rs`): the three-line frame, the
//! `reply` vocabulary and the strict-then-tolerant parser.

use crate::brain::agent::service::notify_header::{
    NAME_MAX_CHARS, NotifyHeader, Reply, notify_frame, parse_notify_header, sanitize_name,
};

const SESSION_URL: &str = "oc://profile/ops/session/6c1c9cb9-8243-4def-abe5-d926d0ca8bed";

#[test]
fn reply_vocabulary_parses_tokens_and_defaults_to_no() {
    assert_eq!(Reply::parse("no"), Some(Reply::No));
    assert_eq!(Reply::parse(" sender "), Some(Reply::Sender));
    assert_eq!(Reply::parse("owner"), Some(Reply::Owner));
    assert_eq!(Reply::parse("none"), None);
    assert_eq!(Reply::parse("loud"), None);
    assert_eq!(Reply::default(), Reply::No);
    assert_eq!(Reply::No.token(), None);
    assert_eq!(Reply::Sender.token(), Some("sender"));
    assert!(Reply::VOCABULARY.contains("no | sender | owner"));
}

#[test]
fn frame_without_reply_or_name_is_the_legacy_two_line_shape() {
    let text = notify_frame(SESSION_URL, None, Reply::No, "ping");
    assert_eq!(text, format!("[session-notify from={SESSION_URL}]\n\nping"));
    let (header, rest) = parse_notify_header(&text);
    assert_eq!(
        header,
        Some(NotifyHeader {
            addr: SESSION_URL.to_string(),
            name: None,
            reply: Reply::No,
        })
    );
    assert_eq!(rest, "ping");
}

#[test]
fn frame_with_reply_and_name_emits_three_lines_and_round_trips() {
    let text = notify_frame(SESSION_URL, Some("Ops Lane"), Reply::Sender, "ping");
    assert_eq!(
        text,
        format!(
            "[session-notify from={SESSION_URL}]\n\
             [session-notify-ctx reply=sender name=Ops Lane]\n\
             [session-notify-reply: answer via session_notify to the from= address — not in your channel]\n\
             \nping"
        )
    );
    let (header, rest) = parse_notify_header(&text);
    assert_eq!(
        header,
        Some(NotifyHeader {
            addr: SESSION_URL.to_string(),
            name: Some("Ops Lane".to_string()),
            reply: Reply::Sender,
        })
    );
    assert_eq!(rest, "ping");
}

#[test]
fn name_only_emits_ctx_without_a_reply_token() {
    let text = notify_frame("cli:OpenCrabs", Some("CLI"), Reply::No, "body");
    assert!(
        text.starts_with("[session-notify from=cli:OpenCrabs]\n[session-notify-ctx name=CLI]\n\n"),
        "got: {text}"
    );
    let (header, rest) = parse_notify_header(&text);
    assert_eq!(
        header,
        Some(NotifyHeader {
            addr: "cli:OpenCrabs".to_string(),
            name: Some("CLI".to_string()),
            reply: Reply::No,
        })
    );
    assert_eq!(rest, "body");
}

#[test]
fn owner_reply_carries_its_own_sentence_and_strips_cleanly() {
    let text = notify_frame(SESSION_URL, None, Reply::Owner, "look");
    assert!(text.contains(
        "[session-notify-reply: answer the owner in your own channel/topic — not the sender]"
    ));
    let (header, rest) = parse_notify_header(&text);
    assert_eq!(header.unwrap().reply, Reply::Owner);
    assert_eq!(rest, "look");
}

#[test]
fn sanitize_name_strips_framing_breakers_and_boundaries() {
    assert_eq!(sanitize_name("Ops]Lane\n"), Some("OpsLane".to_string()));
    assert_eq!(sanitize_name("   "), None);
    assert_eq!(sanitize_name(""), None);
    let long = sanitize_name(&"x".repeat(NAME_MAX_CHARS + 10));
    assert_eq!(long.map(|n| n.chars().count()), Some(NAME_MAX_CHARS));
}

#[test]
fn malformed_line_one_drops_the_whole_echo() {
    // No closing bracket.
    let (header, rest) = parse_notify_header("[session-notify from=abc\n\nping");
    assert!(header.is_none());
    assert_eq!(rest, "[session-notify from=abc\n\nping");
    // Not an address at all.
    let (header, rest) = parse_notify_header("[session-notify from=not an addr]\n\nping");
    assert!(header.is_none());
    assert_eq!(rest, "[session-notify from=not an addr]\n\nping");
    // Not a notify frame at all.
    let (header, rest) = parse_notify_header("hello");
    assert!(header.is_none());
    assert_eq!(rest, "hello");
}

#[test]
fn unterminated_ctx_line_is_consumed_as_scaffolding() {
    let text = "[session-notify from=11111111-2222-3333-4444-555555555555]\n[session-notify-ctx reply=sender\n\nping";
    let (header, rest) = parse_notify_header(text);
    let header = header.expect("line 1 is valid");
    // Legacy reading: no reply/name, but the scaffolding never leaks.
    assert_eq!(header.reply, Reply::No);
    assert_eq!(header.name, None);
    assert_eq!(rest, "ping");
}

#[test]
fn unknown_reply_token_falls_back_to_legacy_reading_without_leaking_scaffolding() {
    let text = "[session-notify from=11111111-2222-3333-4444-555555555555]\n[session-notify-ctx reply=loud name=A]\n\nping";
    let (header, rest) = parse_notify_header(text);
    let header = header.expect("line 1 is valid");
    assert_eq!(header.reply, Reply::No);
    assert_eq!(header.name, None);
    assert_eq!(rest, "ping");
}

#[test]
fn parse_accepts_bare_cli_label_and_session_url_addresses() {
    let (h, _) = parse_notify_header("[session-notify from=cli:CLI tooling]\n\nx");
    assert_eq!(h.unwrap().addr, "cli:CLI tooling");
    // An empty cli label is malformed.
    let (h, _) = parse_notify_header("[session-notify from=cli: ]\n\nx");
    assert!(h.is_none());
    // A bare profile endpoint (no session) is not a reply address.
    let (h, rest) = parse_notify_header("[session-notify from=oc://profile/ops]\n\nx");
    assert!(h.is_none());
    assert_eq!(rest, "[session-notify from=oc://profile/ops]\n\nx");
}
