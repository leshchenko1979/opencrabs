//! The system channel's volatile set is CLOSED (step 6).
//!
//! Providers cache the **prefix** of a request, and the system channel is the
//! first block in it. Every per-turn append welded onto that channel re-bills
//! the whole cached prefix — the working directory did it (#703, evicted in
//! step 5), and the recently-accessed paths did it until step 6 moved them onto
//! the message tail.
//!
//! `cache_impact.rs` documents the permitted exceptions but had no guard, so
//! the set could grow back one convenience append at a time. These tests are
//! that guard: assembling the brain twice from identical inputs must be byte
//! equal, and the two appends that moved must not reappear in the system
//! channel.

use tempfile::TempDir;

use crate::brain::agent::service::AgentService;
use crate::brain::prompt_builder::{BrainLoader, RuntimeInfo};

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        model: Some("test-model".to_string()),
        provider: Some("test-provider".to_string()),
        working_directory: Some("~/srv/rs/opencrabs".to_string()),
    }
}

/// Two assemblies from IDENTICAL inputs must produce identical bytes.
///
/// This is the determinism half: a `HashMap` walked in iteration order, a
/// clock read inside the render, or a counter that advances per build would all
/// break the provider cache every turn without changing a single brain file.
#[test]
fn the_system_channel_is_byte_identical_across_identical_assemblies() {
    let brain_dir = TempDir::new().expect("brain tempdir");
    let loader = BrainLoader::new(brain_dir.path().to_path_buf());

    let first = loader.build_core_brain(Some(&runtime_info()), true);
    let second = loader.build_core_brain(Some(&runtime_info()), true);

    // Positive control: the render must actually carry content, or equality is
    // the equality of two empty strings.
    assert!(
        first.contains("--- Runtime Info ---"),
        "the render must carry the Runtime Info block"
    );
    assert!(
        first.len() > 1_000,
        "the render must carry the brain, got {} bytes",
        first.len()
    );
    assert_eq!(first, second, "the system channel must be deterministic");
}

/// The recently-accessed path section must never re-enter the system channel.
///
/// The positive control is the note function itself: it still emits the section
/// for the same input, so a zero hit in the brain is an absence of the APPEND,
/// not of the machinery.
#[test]
fn recent_paths_ride_the_message_tail_and_never_the_system_channel() {
    let brain_dir = TempDir::new().expect("brain tempdir");
    let loader = BrainLoader::new(brain_dir.path().to_path_buf());
    let brain = loader.build_core_brain(Some(&runtime_info()), true);

    let recent = vec!["~/srv/rs/opencrabs/src/main.rs".to_string()];
    let note = AgentService::recent_paths_note(&recent, &[])
        .expect("positive control: the note still renders for this input");
    assert!(note.contains("Recently accessed in this project"));

    assert!(
        !brain.contains("Recently accessed in this project"),
        "the recent-paths section belongs on the message tail, not in the cached prefix"
    );
    assert!(
        !brain.contains("~/srv/rs/opencrabs/src/main.rs"),
        "a path from the store must not appear in the system channel"
    );
}
