use crate::brain::tools::ToolError;
use crate::brain::tools::error::*;

#[test]
fn test_tool_error_display() {
    let err = ToolError::NotFound("test_tool".to_string());
    assert_eq!(err.to_string(), "Tool not found: test_tool");

    let err = ToolError::PermissionDenied("dangerous_operation".to_string());
    assert_eq!(err.to_string(), "Permission denied: dangerous_operation");
}

#[test]
fn test_is_pre_execution_miss() {
    // The tool never ran: name didn't resolve, or args failed validation.
    assert!(ToolError::NotFound("x".into()).is_pre_execution_miss());
    assert!(ToolError::InvalidInput("x".into()).is_pre_execution_miss());
    // The tool ran (or tried) and genuinely errored: real reliability signal.
    assert!(!ToolError::Execution("x".into()).is_pre_execution_miss());
    assert!(!ToolError::PermissionDenied("x".into()).is_pre_execution_miss());
    assert!(!ToolError::ApprovalRequired("x".into()).is_pre_execution_miss());
    assert!(!ToolError::Timeout(5).is_pre_execution_miss());
}

#[test]
fn test_expand_tilde_prefix() {
    let home = dirs::home_dir().expect("home dir required for this test");
    assert_eq!(expand_tilde("~/foo/bar"), home.join("foo/bar"));
    assert_eq!(expand_tilde("~"), home);
}

#[test]
fn test_expand_tilde_passthrough() {
    // Tilde in the middle of a path is NOT a home reference — leave it alone.
    assert_eq!(
        expand_tilde("/tmp/~backup").to_string_lossy(),
        "/tmp/~backup"
    );
    assert_eq!(expand_tilde("foo/bar").to_string_lossy(), "foo/bar");
    assert_eq!(expand_tilde("/abs/path").to_string_lossy(), "/abs/path");
}

#[test]
fn test_resolve_tool_path_tilde_becomes_absolute() {
    // The classic custom-provider bug: model sends `~/.opencrabs/logs`,
    // cwd is `/Users/adolfo/srv/rs/opencrabs`. Before the fix this
    // produced `/Users/adolfo/srv/rs/opencrabs/~/.opencrabs/logs`.
    let cwd = std::path::Path::new("/Users/adolfo/srv/rs/opencrabs");
    let resolved = resolve_tool_path("~/.opencrabs/logs", cwd);
    let home = dirs::home_dir().expect("home dir required");
    assert_eq!(resolved, home.join(".opencrabs/logs"));
    assert!(resolved.is_absolute());
}

#[test]
fn test_resolve_tool_path_relative_joins_cwd() {
    let cwd = std::path::Path::new("/tmp/project");
    assert_eq!(
        resolve_tool_path("src/main.rs", cwd),
        std::path::PathBuf::from("/tmp/project/src/main.rs"),
    );
}

#[test]
fn test_resolve_tool_path_absolute_passthrough() {
    let cwd = std::path::Path::new("/tmp/project");
    assert_eq!(
        resolve_tool_path("/etc/hosts", cwd),
        std::path::PathBuf::from("/etc/hosts"),
    );
}

// ── #1223: a relative path miss names the base it resolved against ──────────
//
// The complaint behind the issue is that a miss said only "File not found:
// /root/x/y.md". A model that wrote `y.md` cannot tell from that whether the
// session base is what it assumed, so it re-emits the same path and misses
// again. Naming the base is the fact that makes the miss self-correcting.

#[test]
fn base_miss_note_names_the_session_base_for_a_relative_path() {
    let base = std::path::Path::new("/tmp");
    let note = base_miss_note("y.md", base).expect("a relative miss must state its base");
    assert!(
        note.contains("/tmp"),
        "the note must name the directory the path resolved against: {note}"
    );
    assert!(
        note.contains("relative"),
        "the note must say the request was relative, not absolute: {note}"
    );
}

#[test]
fn base_miss_note_is_silent_for_an_absolute_path() {
    // The base played no part in an absolute request, so naming it would be
    // noise that pushes the useful part of the error out of view.
    assert_eq!(
        base_miss_note("/etc/hosts", std::path::Path::new("/tmp")),
        None
    );
    assert_eq!(
        base_miss_note("~/notes.md", std::path::Path::new("/tmp")),
        None,
        "a tilde path resolves against home, not the session base"
    );
}

#[test]
fn base_miss_note_shouts_when_the_base_itself_is_missing() {
    // A base that does not exist dooms EVERY relative path in the session, so
    // the wording has to be about the base, not about this one file.
    let note = base_miss_note("y.md", std::path::Path::new("/nonexistent-oc1223-base"))
        .expect("a relative miss always has something to say");
    assert!(
        note.contains("/nonexistent-oc1223-base"),
        "the missing base must be named: {note}"
    );
    assert!(
        note.contains("EVERY relative path"),
        "the note must say the failure is session-wide, not per-file: {note}"
    );
}

#[test]
fn a_relative_file_miss_carries_the_base_note_in_the_error() {
    // End to end through the real validator: the message a tool hands the
    // model must contain the base, not just the resolved absolute path.
    let base = std::path::Path::new("/tmp");
    let err = validate_file_path("oc1223-definitely-absent.md", base)
        .expect_err("a nonexistent file must not validate");
    assert!(err.contains("File not found"), "{err}");
    assert!(
        err.contains("resolved against the session working directory /tmp"),
        "the tool error must name the base: {err}"
    );
}

#[test]
fn an_absolute_file_miss_does_not_mention_the_base() {
    let err = validate_file_path(
        "/nonexistent-oc1223/absent.md",
        std::path::Path::new("/tmp"),
    )
    .expect_err("a nonexistent file must not validate");
    assert!(err.contains("File not found"), "{err}");
    assert!(
        !err.contains("resolved against the session working directory"),
        "an absolute miss must not blame the base: {err}"
    );
}
