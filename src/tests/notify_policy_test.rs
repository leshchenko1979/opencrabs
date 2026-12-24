//! Tests for the v2 notify delivery policy sender-label validation.
//!
//! Extracted from an inline `#[cfg(test)]` block in
//! `src/brain/agent/service/notify_policy.rs`; project policy
//! (CONTRIBUTING.md) requires all tests under `src/tests/`.

use crate::brain::agent::service::notify_policy::{SENDER_LABEL_MAX_CHARS, validate_sender_label};

#[test]
fn sender_label_rejects_framing_breakers_and_overlong() {
    assert!(validate_sender_label("ok label").is_ok());
    let brk = validate_sender_label("bad]label").unwrap_err();
    assert!(brk.contains("must not contain"), "got: {brk}");
    let nl = validate_sender_label("bad\nlabel").unwrap_err();
    assert!(nl.contains("must not contain"), "got: {nl}");
    let long = validate_sender_label("x".repeat(SENDER_LABEL_MAX_CHARS + 1).as_str()).unwrap_err();
    assert!(long.contains("at most"), "got: {long}");
    assert!(validate_sender_label("x".repeat(SENDER_LABEL_MAX_CHARS).as_str()).is_ok());
}

// ── #1301: rsvp vocabulary, frame line and wire builder ─────────────────

use crate::brain::agent::service::notify_policy::{
    Rsvp, notify_context_text, parse_rsvp, rsvp_line, rsvp_token, strip_rsvp_line, validate_rsvp,
};

#[test]
fn parse_rsvp_defaults_to_none_and_names_the_vocabulary() {
    assert_eq!(parse_rsvp(None).unwrap(), Rsvp::None);
    assert_eq!(parse_rsvp(Some("")).unwrap(), Rsvp::None);
    assert_eq!(parse_rsvp(Some("none")).unwrap(), Rsvp::None);
    assert_eq!(parse_rsvp(Some("sender")).unwrap(), Rsvp::Sender);
    assert_eq!(parse_rsvp(Some(" owner ")).unwrap(), Rsvp::Owner);
    let err = parse_rsvp(Some("loud")).unwrap_err();
    assert!(err.contains("none | sender | owner"), "{err}");
    assert_eq!(rsvp_token(Rsvp::Sender), "sender");
}

#[test]
fn rsvp_sender_needs_a_session_mailbox() {
    assert!(validate_rsvp(Rsvp::Sender, true).is_ok());
    let err = validate_rsvp(Rsvp::Sender, false).unwrap_err();
    assert!(err.contains("no mailbox"), "{err}");
    // owner/none need no sender session at all.
    assert!(validate_rsvp(Rsvp::Owner, false).is_ok());
    assert!(validate_rsvp(Rsvp::None, false).is_ok());
}

#[test]
fn rsvp_rides_a_frame_line_under_the_header_never_inside_brackets() {
    let text = notify_context_text(
        "oc://profile/ops/session/6c1c9cb9-8243-4def-abe5-d926d0ca8bed",
        Rsvp::Sender,
        "ping",
    );
    assert!(
        text.starts_with(
            "[session-notify from=oc://profile/ops/session/6c1c9cb9-8243-4def-abe5-d926d0ca8bed]\nrsvp: sender\n\nping"
        ),
        "got: {text}"
    );
    // Default: no rsvp line at all — a pre-#1301 wire form is unchanged.
    let plain = notify_context_text("u", Rsvp::None, "ping");
    assert_eq!(plain, "[session-notify from=u]\n\nping");
    assert_eq!(rsvp_line(Rsvp::None), None);
    // The echo side strips the frame line back off.
    assert_eq!(strip_rsvp_line("rsvp: sender\n\nping"), "ping");
    assert_eq!(strip_rsvp_line("rsvp: owner\nping"), "ping");
    assert_eq!(strip_rsvp_line("ping"), "ping");
    // Unrecognised shapes pass through untouched.
    assert_eq!(strip_rsvp_line("rsvp: loudly\nping"), "rsvp: loudly\nping");
}
