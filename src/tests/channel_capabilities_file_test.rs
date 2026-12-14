//! Channel capabilities detached into a file with a profile override (#1258).
//!
//! The two channel capability blocks used to be raw `&str` consts in
//! `prompt_builder.rs`. The move into `prompts/channel_capabilities.default.md`
//! (parsed with the same marker format as `prompts/brain.default.md`, #1246)
//! is only worth anything if the assembled blocks are provably unchanged, so
//! the sha256 of each body and each assembled block is frozen below from the
//! pre-move consts (`f0bcbacb6`) and never regenerated from the parser it
//! guards.
//!
//! The override legs mirror `src/tests/preamble_parse_test.rs`: a valid
//! override is accepted, an edit is reloaded on the next call via (path,
//! mtime), an unchanged file is served from the cache, and every malformed
//! shape fails open to the compiled default rather than ending a session.

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::brain::channel_capabilities::{compiled_default, load};
use crate::brain::prompt_builder::{
    channel_file_delivery_capabilities, channel_file_delivery_capabilities_for,
    inject_channel_capabilities_for, telegram_channel_capabilities,
    telegram_channel_capabilities_for,
};

/// Body of `TELEGRAM_CHANNEL_CAPABILITIES_BODY` at `f0bcbacb6`, before the move.
const TELEGRAM_BODY_BYTES: usize = 1_558;
const TELEGRAM_BODY_SHA256: &str =
    "c553540459a680e9bd2a245b722a5ae729aea3c616109c82d23d0ac5b8a82265";

/// Body of `CHANNEL_FILE_DELIVERY_BODY` at `f0bcbacb6`, before the move.
const FILE_DELIVERY_BODY_BYTES: usize = 250;
const FILE_DELIVERY_BODY_SHA256: &str =
    "577cc578d51375281e63d9ed806a8afafcaaee698384446cb2205da07a02fb97";

/// Assembled Telegram block at `f0bcbacb6`:
/// `--- TELEGRAM CHANNEL CAPABILITIES ---\n<telegram body>\n<file-delivery body>`.
const TELEGRAM_BLOCK_BYTES: usize = 1_847;
const TELEGRAM_BLOCK_SHA256: &str =
    "bc022747505c437709e42143833cb999fe2569840576cd7c610f975e95e142d7";

/// Assembled generic block at `f0bcbacb6`:
/// `--- CHANNEL FILE DELIVERY ---\n<file-delivery body>`.
const GENERIC_BLOCK_BYTES: usize = 280;
const GENERIC_BLOCK_SHA256: &str =
    "519368b6ec8d5af4a51eb8790ef56e0ecfa0e443967180728e71a607fabfed10";

/// The override cache is process-global and holds ONE entry, so the tests that
/// write it are serialized against each other here (same reason as
/// `preamble_parse_test.rs`'s `OVERRIDE_CACHE_LOCK`).
static OVERRIDE_CACHE_LOCK: Mutex<()> = Mutex::new(());

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A profile home carrying `prompts/channel_capabilities.md` with `body`,
/// stamped at `secs` past the epoch.
fn profile_with(body: &str, secs: u64) -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write_override(dir.path(), body, secs);
    dir
}

fn write_override(home: &Path, body: &str, secs: u64) {
    let prompts = home.join("prompts");
    std::fs::create_dir_all(&prompts).expect("mkdir prompts");
    let path = prompts.join("channel_capabilities.md");
    let mut file = std::fs::File::create(&path).expect("create override");
    file.write_all(body.as_bytes()).expect("write override");
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("stamp mtime");
}

const VALID_OVERRIDE: &str = "\
<!-- section: telegram_capabilities -->
OVERRIDE_TELEGRAM
<!-- /section -->

<!-- section: channel_file_delivery -->
OVERRIDE_DELIVERY
<!-- /section -->
";

// ── Frozen bytes: the move was byte-identical ───────────────────────────────

#[test]
fn compiled_default_bodies_match_the_pre_move_consts() {
    let capabilities = compiled_default();
    let telegram = capabilities.telegram_body();
    let delivery = capabilities.file_delivery_body();

    assert_eq!(telegram.len(), TELEGRAM_BODY_BYTES);
    assert_eq!(sha256_hex(telegram.as_bytes()), TELEGRAM_BODY_SHA256);
    assert_eq!(delivery.len(), FILE_DELIVERY_BODY_BYTES);
    assert_eq!(sha256_hex(delivery.as_bytes()), FILE_DELIVERY_BODY_SHA256);
}

#[test]
fn assembled_blocks_match_the_pre_move_bytes() {
    let telegram = telegram_channel_capabilities();
    assert_eq!(telegram.len(), TELEGRAM_BLOCK_BYTES);
    assert_eq!(sha256_hex(telegram.as_bytes()), TELEGRAM_BLOCK_SHA256);
    assert_eq!(
        telegram,
        format!(
            "--- TELEGRAM CHANNEL CAPABILITIES ---\n{}\n{}",
            compiled_default().telegram_body(),
            compiled_default().file_delivery_body()
        ),
        "the Telegram block must stay marker + telegram body + file-delivery body"
    );

    let generic = channel_file_delivery_capabilities();
    assert_eq!(generic.len(), GENERIC_BLOCK_BYTES);
    assert_eq!(sha256_hex(generic.as_bytes()), GENERIC_BLOCK_SHA256);
    assert_eq!(
        generic,
        format!(
            "--- CHANNEL FILE DELIVERY ---\n{}",
            compiled_default().file_delivery_body()
        ),
        "the generic block must stay marker + file-delivery body"
    );
}

// ── Override: loaded, reloaded on mtime, cached ─────────────────────────────

#[test]
fn override_is_loaded_for_both_blocks() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(VALID_OVERRIDE, 1_000_000_000);

    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        "--- TELEGRAM CHANNEL CAPABILITIES ---\nOVERRIDE_TELEGRAM\nOVERRIDE_DELIVERY"
    );
    assert_eq!(
        channel_file_delivery_capabilities_for(dir.path()),
        "--- CHANNEL FILE DELIVERY ---\nOVERRIDE_DELIVERY"
    );

    // The zero-arg public functions keep serving the compiled default.
    assert_eq!(
        telegram_channel_capabilities(),
        format!(
            "--- TELEGRAM CHANNEL CAPABILITIES ---\n{}\n{}",
            compiled_default().telegram_body(),
            compiled_default().file_delivery_body()
        )
    );
    assert_eq!(
        channel_file_delivery_capabilities(),
        format!(
            "--- CHANNEL FILE DELIVERY ---\n{}",
            compiled_default().file_delivery_body()
        )
    );
}

#[test]
fn edited_override_is_reloaded_on_the_next_call() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(VALID_OVERRIDE, 1_000_000_000);
    assert!(telegram_channel_capabilities_for(dir.path()).contains("OVERRIDE_TELEGRAM"));

    write_override(
        dir.path(),
        "\
<!-- section: telegram_capabilities -->
SECOND_TELEGRAM
<!-- /section -->
<!-- section: channel_file_delivery -->
SECOND_DELIVERY
<!-- /section -->
",
        1_000_000_100,
    );
    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        "--- TELEGRAM CHANNEL CAPABILITIES ---\nSECOND_TELEGRAM\nSECOND_DELIVERY",
        "the edited override was not reloaded — the cache is keyed on (path, mtime)"
    );
    assert_eq!(
        channel_file_delivery_capabilities_for(dir.path()),
        "--- CHANNEL FILE DELIVERY ---\nSECOND_DELIVERY"
    );
}

#[test]
fn unchanged_override_is_cached() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(VALID_OVERRIDE, 1_000_000_000);
    let first = load(dir.path());
    let second = load(dir.path());
    assert!(
        std::ptr::eq(first, second),
        "an unchanged override was re-parsed instead of served from the cache"
    );
}

// ── Fail open: a broken override must never end a session ──────────────────

#[test]
fn missing_override_falls_open_to_the_compiled_default() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().expect("tempdir");
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "a missing override must serve the compiled default itself"
    );
    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        telegram_channel_capabilities()
    );
}

#[test]
fn malformed_override_falls_open_to_the_compiled_default() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: telegram_capabilities -->\nno close",
        1_000_000_000,
    );
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an unparsable override must serve the compiled default"
    );
    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        telegram_channel_capabilities()
    );
}

#[test]
fn duplicate_section_override_falls_open_to_the_compiled_default() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "\
<!-- section: telegram_capabilities -->
A
<!-- /section -->
<!-- section: telegram_capabilities -->
B
<!-- /section -->
<!-- section: channel_file_delivery -->
C
<!-- /section -->
",
        1_000_000_000,
    );
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "a duplicate section must serve the compiled default"
    );
}

#[test]
fn override_missing_a_required_section_falls_open_to_the_compiled_default() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "\
<!-- section: telegram_capabilities -->
ONLY_TELEGRAM
<!-- /section -->
",
        1_000_000_000,
    );
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an override without `channel_file_delivery` must serve the compiled default"
    );
    assert_eq!(
        channel_file_delivery_capabilities_for(dir.path()),
        channel_file_delivery_capabilities()
    );
}

#[test]
fn empty_override_falls_open_to_the_compiled_default() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with("", 1_000_000_000);
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an override with no sections must serve the compiled default"
    );
}

// ── Injection honours the override, per channel ────────────────────────────

#[test]
fn injection_honours_the_profile_override() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(VALID_OVERRIDE, 1_000_000_000);
    let brain = "You are OpenCrabs.\n\n--- Runtime Info ---\n";

    let telegram = inject_channel_capabilities_for(brain, true, true, Some(dir.path()));
    assert!(
        telegram.contains(
            "--- TELEGRAM CHANNEL CAPABILITIES ---\nOVERRIDE_TELEGRAM\nOVERRIDE_DELIVERY"
        )
    );
    assert!(telegram.contains("--- Runtime Info ---"));

    let generic = inject_channel_capabilities_for(brain, false, true, Some(dir.path()));
    assert!(generic.contains("--- CHANNEL FILE DELIVERY ---\nOVERRIDE_DELIVERY"));
    assert!(!generic.contains("TELEGRAM CHANNEL CAPABILITIES"));

    // No profile home wired → compiled default.
    let unbound = inject_channel_capabilities_for(brain, false, false, Some(dir.path()));
    assert_eq!(unbound, brain);
    let no_home = inject_channel_capabilities_for(brain, true, true, None);
    assert_eq!(no_home, inject_channel_capabilities_for_default(brain));
}

fn inject_channel_capabilities_for_default(brain: &str) -> String {
    crate::brain::prompt_builder::inject_channel_capabilities(brain, true, true)
}
