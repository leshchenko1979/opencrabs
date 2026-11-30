//! Which commands detach (#722) and which only look like they
//! should. A marker in a heredoc body or a quoted argument is data: detaching
//! on it ends the turn on a command that takes milliseconds, and every
//! completion comes back as an injected message that starts another turn.

use crate::utils::long_command::{Detach, classify, is_known_long, timeout_wrapper_cap};

/// The default inline deadline the bash tool applies when the call gives no
/// `timeout_secs`. The wrapper cases read against the same number the tool
/// does, so a change to one without the other fails here.
const DEADLINE: u64 = 120;

fn long_at(command: &str) -> bool {
    is_known_long(command, DEADLINE)
}

#[test]
fn known_long_matches_the_named_cases() {
    assert!(long_at("cargo test --all-features"));
    assert!(long_at("cd ~/proj && cargo build --release"));
    assert!(long_at("npx remotion render Main out/x.mp4"));
    assert!(long_at("gh run watch 12345"));
    // Ordinary quick commands are not backgrounded.
    assert!(!long_at("ls -la"));
    assert!(!long_at("git status"));
    assert!(!long_at("cat README.md"));
}

#[test]
fn markers_in_command_position_still_background() {
    assert!(long_at("cargo test --all-features --lib plan_tool"));
    assert!(long_at("cargo fmt; echo done; cargo clippy --locked"));
    assert!(long_at("W=$(cargo clippy --all-features 2>&1)"));
    assert!(long_at("cargo fmt\ncargo test --lib"));
    assert!(long_at("for f in a b; do cargo test --lib; done"));
    assert!(long_at("time cargo build --release"));
}

#[test]
fn a_marker_that_is_only_mentioned_runs_inline() {
    // Heredoc body: the report names the command, the shell never runs it.
    assert!(!long_at(
        "cat > /tmp/note.md <<'EOF'\nRun cargo test --all-features to verify.\nEOF"
    ));
    // A marker alone on a body line must not read as a command position.
    assert!(!long_at(
        "cat >> src/tests/x.rs <<'RUST'\ncargo test --lib\nRUST"
    ));
    // Quoted grep pattern.
    assert!(!long_at(
        "grep -c -i \"cargo test\\|cargo clippy\" src/tests/x.rs"
    ));
    // Interpreter heredoc whose body inserts the phrase into a source file.
    assert!(!long_at(
        "python3 - <<'PY'\ns = \"cargo clippy --all-features\"\nPY"
    ));
    // An unquoted heredoc body is still a body.
    assert!(!long_at("cat > x <<EOF\ncargo build --release\nEOF"));
    // Echoed text, quoted.
    assert!(!long_at("echo \"cargo build --release\""));
}

#[test]
fn a_here_string_is_not_a_heredoc() {
    // `<<<` feeds a word to stdin; nothing after it opens a body, so a marker
    // on a later line is ordinary shell code again.
    assert!(long_at("cat <<< hello\ncargo test --lib"));
}

#[test]
fn a_timeout_wrapper_does_not_hide_a_long_command() {
    // #1149: the wrapper's duration sits between it and the command, so a
    // last-word check can never see `timeout` itself. The wrapper is parsed.
    assert!(long_at("timeout 1800 cargo test --lib"));
    assert!(long_at("timeout 600 cargo build --release"));
    assert!(long_at("timeout 30m cargo test"));
    assert!(long_at("timeout 2h npm run build"));
    assert!(long_at("timeout infinity cargo test"));
    // Flags that take a value of their own.
    assert!(long_at("timeout -k 5 1800 cargo test"));
    assert!(long_at("timeout -s KILL 900 cargo clippy"));
    assert!(long_at("timeout --kill-after 10 1800 cargo test"));
    // Behind a command boundary, and behind another recognised wrapper.
    assert!(long_at("cd ~/p && timeout 1800 cargo test"));
    assert!(long_at("time timeout 1800 cargo test"));
    assert!(long_at("nohup timeout 1800 cargo test &"));
}

#[test]
fn a_short_capped_wrapper_runs_inline() {
    // A run that finishes inside the deadline needs no detach: spending a turn
    // on it is the waste #722 exists to avoid.
    assert!(matches!(
        classify("timeout 5 cargo test", DEADLINE),
        Detach::WrappedShort { cap: 5, .. }
    ));
    assert!(!long_at("timeout 5 cargo test"));
    assert!(!long_at("timeout 119 cargo test"));
    assert!(long_at("timeout 120 cargo test"));
    // A bare long command elsewhere on the line still detaches.
    assert!(long_at("timeout 5 echo hi; cargo build"));
}

#[test]
fn a_malformed_wrapper_fails_safe_to_inline() {
    assert!(!long_at("timeout cargo test"));
    assert!(!long_at("timeout abc cargo test"));
    assert!(!long_at("timeout --help cargo test"));
    assert_eq!(timeout_wrapper_cap("timeout cargo test"), None);
    assert_eq!(timeout_wrapper_cap("cargo test"), None);
}

#[test]
fn the_wrapper_cap_is_read_for_reporting() {
    assert_eq!(timeout_wrapper_cap("timeout 1800 cargo test"), Some(1800));
    assert_eq!(timeout_wrapper_cap("timeout 30m cargo test"), Some(1800));
    assert_eq!(timeout_wrapper_cap("timeout -k 5 90 cargo test"), Some(90));
    assert_eq!(timeout_wrapper_cap("timeout 1.5 sleep 9"), Some(2));
    // Only at the head of the command: a wrapper after `&&` does not describe
    // the run's overall cap.
    assert_eq!(timeout_wrapper_cap("cd /tmp && timeout 60 sleep 9"), None);
}
