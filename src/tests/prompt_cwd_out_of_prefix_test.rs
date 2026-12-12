//! The working directory is OUT of the cached system prefix (step 5).
//!
//! #703 put the live cwd in the `--- Runtime Info ---` block and patched it per
//! session. That block is inside the provider's cached prefix, so every `/cd`
//! rewrote cached bytes — a cache break bought for a value the model reads far
//! more often than it changes. The value moved to three per-turn carriers
//! instead: the `[Working directory: ...]` marker on the newest user message,
//! the `Working directory (unchanged by this compaction):` line on the
//! compaction notice, and the `cwd=` header on every bash body.
//!
//! These tests pin the MOVE, from both ends: the prompt carries no live path,
//! and the carriers actually carry one. The byte-equality case is the one that
//! matters for the cache — two sessions in different directories must render
//! identical prompt bytes, or the value is still in the prefix under another
//! name.

use std::fs;

use tempfile::TempDir;
use uuid::Uuid;

use crate::brain::agent::service::AgentService;
use crate::brain::agent::service::compaction_prompts::working_directory_notice;
use crate::brain::prompt_builder::{BrainLoader, RuntimeInfo};
use crate::brain::tools::error::collapse_home;

/// Two sessions whose ONLY difference is the working directory must render the
/// same system prompt, byte for byte.
///
/// Both fixture directories are empty, so `push_project_directives` finds
/// nothing in either and contributes nothing — which is what makes this a test
/// of the cwd line and not of the directive scan (that append is step 6's
/// subject, and it is gated on files existing).
#[test]
fn the_system_prompt_is_byte_identical_across_working_directories() {
    let brain_dir = TempDir::new().expect("brain tempdir");
    let one = TempDir::new().expect("dir one");
    let two = TempDir::new().expect("dir two");

    let render = |dir: &std::path::Path| {
        let info = RuntimeInfo {
            model: Some("test-model".to_string()),
            provider: Some("test-provider".to_string()),
            working_directory: Some(collapse_home(dir)),
        };
        let loader = BrainLoader::new(brain_dir.path().to_path_buf());
        loader.build_system_brain(Some(&info), true)
    };

    let a = render(one.path());
    let b = render(two.path());

    // Positive control for the absence assertion below: the block that used to
    // carry the cwd is still rendered, so "no cwd" cannot pass by the whole
    // Runtime Info section having vanished.
    assert!(
        a.contains("--- Runtime Info ---"),
        "the Runtime Info block must still render"
    );
    assert!(
        a.contains("Working directory is per-session and mutable"),
        "the mechanism line must still teach the model how the cwd moves"
    );
    assert!(
        !a.contains(&collapse_home(one.path())),
        "the live cwd must not be interpolated into the cached prefix"
    );
    assert_eq!(
        a, b,
        "two sessions in different directories must render identical prompt \
         bytes — a difference here IS a provider cache break per `/cd`"
    );
}

/// The message tail is where the live value actually lives.
#[tokio::test]
async fn the_newest_user_message_carries_the_live_working_directory() {
    use crate::config::profile::with_home_override_async;
    let home = TempDir::new().expect("home");
    let cwd = TempDir::new().expect("cwd");
    fs::write(home.path().join("USER.md"), "Timezone: UTC+3 (MSK)\n").expect("write USER.md");

    let session_id = Uuid::new_v4();
    let (augmented, _recall) = with_home_override_async(
        home.path().to_path_buf(),
        AgentService::augment_user_message(
            session_id,
            None,
            "hello world",
            Some(home.path()),
            Some(cwd.path()),
        ),
    )
    .await;

    let expected = format!("[Working directory: {}]", collapse_home(cwd.path()));
    assert!(
        augmented.contains(&expected),
        "the user message must carry {expected:?}, got: {augmented:?}"
    );
    // The time marker still leads, so the cwd rides beside it rather than
    // displacing the temporal grounding the turn depends on.
    assert!(
        augmented.starts_with("[Current time: "),
        "the time marker must still lead the turn: {augmented:?}"
    );
    assert!(augmented.contains("hello world"));
}

/// Without a working directory the marker is absent — no empty brackets, no
/// fabricated path.
#[tokio::test]
async fn no_marker_without_a_working_directory() {
    use crate::config::profile::with_home_override_async;
    let home = TempDir::new().expect("home");
    let session_id = Uuid::new_v4();
    let (augmented, _recall) = with_home_override_async(
        home.path().to_path_buf(),
        AgentService::augment_user_message(session_id, None, "hi", None, None),
    )
    .await;

    assert!(
        !augmented.contains("[Working directory:"),
        "an absent cwd must render no marker at all: {augmented:?}"
    );
    assert!(augmented.starts_with("[Current time: "));
}

/// The compaction notice restates the cwd, because the marker-carrying messages
/// may be exactly what the summary replaced.
#[test]
fn the_compaction_notice_restates_the_working_directory() {
    let dir = TempDir::new().expect("cwd tempdir");
    let notice = working_directory_notice(dir.path());
    let expected = format!(
        "Working directory (unchanged by this compaction): {}",
        collapse_home(dir.path())
    );
    assert!(
        notice.contains(&expected),
        "the notice must name the path, got: {notice:?}"
    );
    assert!(
        notice.starts_with('\n'),
        "the notice is appended to a continuation body, so it must separate itself"
    );
}
