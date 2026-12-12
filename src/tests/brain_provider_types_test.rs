use crate::brain::provider::LLMRequest;
use crate::brain::provider::Message;
use crate::brain::provider::Role;
use crate::brain::provider::types::*;

#[test]
fn test_message_creation() {
    let user_msg = Message::user("Hello");
    assert_eq!(user_msg.role, Role::User);
    assert_eq!(user_msg.content.len(), 1);

    let assistant_msg = Message::assistant("Hi there");
    assert_eq!(assistant_msg.role, Role::Assistant);
}

#[test]
fn test_llm_request_builder() {
    let request = LLMRequest::new("claude-3-sonnet-20240229", vec![Message::user("Test")])
        .with_system("You are helpful")
        .with_temperature(0.7)
        .with_max_tokens(1000)
        .with_streaming();

    assert_eq!(request.model, "claude-3-sonnet-20240229");
    assert!(request.system.is_some());
    assert_eq!(request.temperature, Some(0.7));
    assert_eq!(request.max_tokens, Some(1000));
    assert!(request.stream);
}

#[test]
fn test_token_usage() {
    let usage = TokenUsage {
        input_tokens: 100,
        output_tokens: 200,
        ..Default::default()
    };
    assert_eq!(usage.total(), 300);
}

/// `LLMRequest::for_session` is the ONE place a request acquires its session
/// identity. The three fields it stamps are the ones a mid-turn rebuild must
/// not lose: a request without the cwd sends proxy-aware providers nothing to
/// forward, and one without the session id makes a CLI provider open a fresh
/// conversation for a retry. `new` keeps them unset on purpose — that is what
/// makes the two constructors distinguishable.
#[test]
fn test_for_session_stamps_identity_that_new_leaves_unset() {
    let session_id = uuid::Uuid::new_v4();
    let cwd = std::path::Path::new("/tmp/for-session-cwd");

    let stamped = LLMRequest::for_session(
        "some-model",
        vec![Message::user("hi")],
        session_id,
        cwd,
        1234,
    );
    assert_eq!(
        stamped.working_directory.as_deref(),
        Some("/tmp/for-session-cwd")
    );
    assert_eq!(stamped.session_id, Some(session_id));
    assert_eq!(stamped.max_tokens, Some(1234));
    assert_eq!(stamped.model, "some-model");
    assert_eq!(stamped.messages.len(), 1);

    let bare = LLMRequest::new("some-model", vec![Message::user("hi")]);
    assert_eq!(bare.working_directory, None);
    assert_eq!(bare.session_id, None);
    assert_eq!(bare.max_tokens, None);
}

/// The constructor takes a path, not a string: a caller cannot pass an already
/// lossy conversion, so every site renders the cwd the same way.
#[test]
fn test_for_session_renders_path_like_every_other_site() {
    let path = std::path::PathBuf::from("/tmp/a path with spaces/and ünicode");
    let request =
        LLMRequest::for_session("m", vec![Message::user("x")], uuid::Uuid::nil(), &path, 1);
    assert_eq!(
        request.working_directory.as_deref(),
        Some(path.to_string_lossy().as_ref())
    );
}
