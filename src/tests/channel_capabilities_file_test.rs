//! Channel capabilities detached into a file with a profile override (#1258).
//!
//! The Telegram capability block used to be a raw `&str` const in
//! `prompt_builder.rs`. The move into `prompts/channel_capabilities.default.md`
//! (parsed with the same marker format as `prompts/brain.default.md`, #1246)
//! is only worth anything if the assembled block is provably unchanged, so the
//! sha256 of the body and the assembled block is frozen below from the
//! pre-move consts (`f0bcbacb6`) and never regenerated from the parser it
//! guards.
//!
//! The `telegram_capabilities` body was then edited on the owner's order
//! (2026-12-14): the image-includes line dropped its "alt text is not shown"
//! claim and its rich-plane wording, mermaid lost the diagram-type list,
//! local-file-links shrank to its first sentence plus the absolute-path rule,
//! and tables/glyphs stopped saying "rich". That edit is recorded as a
//! DECLARED EDIT naming the step — the pre-move hashes stay as the historical
//! record and are never re-frozen, exactly like `preamble_parse_test.rs`.
//!
//! Then #1260 removed the shared `channel_file_delivery` section and the
//! generic block that carried it: the file now holds ONE section, the loader
//! requires only `telegram_capabilities`, and the Telegram block no longer
//! appends the delivery body. The removed section's pre-move pin stays below as
//! the historical record and is named in [`REMOVED_SECTIONS`], mirroring
//! `preamble_parse_test.rs`'s `OWNER_REMOVED_SECTIONS`.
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

use crate::brain::channel_capabilities::{DEFAULT_CHANNEL_CAPABILITIES_MD, compiled_default, load};
use crate::brain::prompt_builder::{
    inject_channel_capabilities_for, telegram_channel_capabilities,
    telegram_channel_capabilities_for,
};

/// Body of `TELEGRAM_CHANNEL_CAPABILITIES_BODY` at `f0bcbacb6`, before the
/// move — the historical record, never edited.
const PRE_MOVE_TELEGRAM_BODY_BYTES: usize = 1_558;
const PRE_MOVE_TELEGRAM_BODY_SHA256: &str =
    "c553540459a680e9bd2a245b722a5ae729aea3c616109c82d23d0ac5b8a82265";

/// The declared edit to the `telegram_capabilities` body: the owner's text
/// edit of 2026-12-14 (image-includes/mermaid/local-file-links/tables/glyphs
/// reworded; see the module docs), carrying #1321's two added facts — the
/// mermaid LABEL rule (previously emitted only by the render-failure nudge)
/// and reply-is-the-delivery. A body matching neither the pre-move hash
/// nor this declaration fails the guard, and a stale declaration (still equal
/// to the pre-move value) fails it too.
const TELEGRAM_BODY_DECLARED_EDIT_SHA256: &str =
    "c3a4801d05757714472ed18904a415825a9d284c0efdb20e13bf9c0f74ba3ca0";
const TELEGRAM_BODY_DECLARED_EDIT_BYTES: usize = 1049;
const TELEGRAM_BODY_DECLARED_EDIT: &str =
    "owner text edit 2026-12-14 + #1321 mermaid-label and reply-is-the-delivery";

/// Body of `CHANNEL_FILE_DELIVERY_BODY` at `f0bcbacb6` — the historical record
/// of the section #1260 REMOVED. Kept, never re-frozen, and guarded below to be
/// genuinely gone from the compiled default.
const PRE_MOVE_FILE_DELIVERY_BODY_BYTES: usize = 250;
const PRE_MOVE_FILE_DELIVERY_BODY_SHA256: &str =
    "577cc578d51375281e63d9ed806a8afafcaaee698384446cb2205da07a02fb97";

/// Sections the owner ordered removed: `channel_file_delivery`, and with it
/// the whole generic block (#1260). The pre-move pin above stays as a record of
/// what `f0bcbacb6` contained, not a description of today.
const REMOVED_SECTIONS: &[&str] = &["channel_file_delivery"];

/// Assembled Telegram block at `f0bcbacb6`:
/// `--- TELEGRAM CHANNEL CAPABILITIES ---\n<telegram body>\n<file-delivery body>`.
/// Historical record; the current expectation is the declared edit below.
const PRE_MOVE_TELEGRAM_BLOCK_BYTES: usize = 1_847;
const PRE_MOVE_TELEGRAM_BLOCK_SHA256: &str =
    "bc022747505c437709e42143833cb999fe2569840576cd7c610f975e95e142d7";

/// The assembled Telegram block after the owner's 2026-12-14 text edit,
/// #1260's removal of the appended file-delivery body and #1321's two added
/// facts: marker + telegram body, nothing else.
const TELEGRAM_BLOCK_DECLARED_EDIT_BYTES: usize = 1087;
const TELEGRAM_BLOCK_DECLARED_EDIT_SHA256: &str =
    "766ff02d123a45dd41711cbe075080361bca387649a024ff1cb253082331efbe";
const TELEGRAM_BLOCK_DECLARED_EDIT: &str =
    "owner text edit 2026-12-14 + #1260 file-delivery removal + #1321";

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
";

// ── Frozen bytes: the move was byte-identical ───────────────────────────────

#[test]
fn compiled_default_body_matches_the_pre_move_const_or_a_declared_edit() {
    let capabilities = compiled_default();
    let telegram = capabilities.telegram_body();

    // The `telegram_capabilities` body matches its declared edit (and must
    // NOT still equal the pre-move bytes — a stale declaration fails here).
    let telegram_sha = sha256_hex(telegram.as_bytes());
    assert_ne!(
        telegram_sha, PRE_MOVE_TELEGRAM_BODY_SHA256,
        "the `telegram_capabilities` body still hashes to the pre-move value; \
         the declaration for {TELEGRAM_BODY_DECLARED_EDIT} is stale"
    );
    assert_ne!(
        telegram.len(),
        PRE_MOVE_TELEGRAM_BODY_BYTES,
        "the `telegram_capabilities` body still has the pre-move length; \
         the declaration for {TELEGRAM_BODY_DECLARED_EDIT} is stale"
    );
    assert_eq!(
        telegram_sha, TELEGRAM_BODY_DECLARED_EDIT_SHA256,
        "the `telegram_capabilities` body matches neither the pre-move hash \
         ({PRE_MOVE_TELEGRAM_BODY_SHA256}) nor its declaration \
         ({TELEGRAM_BODY_DECLARED_EDIT_SHA256}, {TELEGRAM_BODY_DECLARED_EDIT})"
    );
    assert_eq!(telegram.len(), TELEGRAM_BODY_DECLARED_EDIT_BYTES);
}

#[test]
fn assembled_block_matches_the_pre_move_bytes_or_a_declared_edit() {
    let telegram = telegram_channel_capabilities();
    let telegram_sha = sha256_hex(telegram.as_bytes());
    assert_ne!(
        telegram_sha, PRE_MOVE_TELEGRAM_BLOCK_SHA256,
        "the assembled Telegram block still hashes to the pre-move value; \
         the declaration for {TELEGRAM_BLOCK_DECLARED_EDIT} is stale"
    );
    assert_ne!(
        telegram.len(),
        PRE_MOVE_TELEGRAM_BLOCK_BYTES,
        "the assembled Telegram block still has the pre-move length; the \
         declaration for {TELEGRAM_BLOCK_DECLARED_EDIT} is stale"
    );
    assert_eq!(
        telegram_sha, TELEGRAM_BLOCK_DECLARED_EDIT_SHA256,
        "the assembled Telegram block matches neither the pre-move hash \
         ({PRE_MOVE_TELEGRAM_BLOCK_SHA256}) nor its declaration \
         ({TELEGRAM_BLOCK_DECLARED_EDIT_SHA256}, {TELEGRAM_BLOCK_DECLARED_EDIT})"
    );
    assert_eq!(telegram.len(), TELEGRAM_BLOCK_DECLARED_EDIT_BYTES);
    assert_eq!(
        telegram,
        format!(
            "--- TELEGRAM CHANNEL CAPABILITIES ---\n{}",
            compiled_default().telegram_body()
        ),
        "the Telegram block must stay marker + telegram body — #1260 removed \
         the appended file-delivery body"
    );
}

// ── #1260: the generic section is gone ──────────────────────────────────────

#[test]
fn removed_file_delivery_section_is_gone_from_the_compiled_default() {
    let text = DEFAULT_CHANNEL_CAPABILITIES_MD;

    for name in REMOVED_SECTIONS {
        assert!(
            !text.contains(&format!("<!-- section: {name} -->")),
            "`{name}` is listed in REMOVED_SECTIONS but is still in the compiled default"
        );
        assert!(
            !text.contains(&format!("## {name}")),
            "`{name}` is listed in REMOVED_SECTIONS but its heading is still in the \
             compiled default"
        );
    }

    // The removed body was 250 B / 577cc578… at `f0bcbacb6`; its first words
    // must not survive anywhere in the file either, so a partial resurrection
    // (the line without its markers) fails here too.
    assert_eq!(PRE_MOVE_FILE_DELIVERY_BODY_BYTES, 250);
    assert!(PRE_MOVE_FILE_DELIVERY_BODY_SHA256.starts_with("577cc578"));
    assert!(
        !text.contains("Report/research files"),
        "the #1773 directive body was removed with the section (#1260)"
    );
    assert!(
        !text.contains("attach the file to this channel"),
        "the #1773 directive body was removed with the section (#1260)"
    );

    // The parsed body carries no nested markers: the file holds one section and
    // the parser must not have been fed a second one.
    let capabilities = compiled_default();
    assert!(
        !capabilities.telegram_body().contains("<!-- section:"),
        "the parsed body must not carry a nested section marker"
    );
    assert!(
        !capabilities.telegram_body().contains("<!-- /section -->"),
        "the parsed body must not carry a nested closing marker"
    );
}

// ── Override: loaded, reloaded on mtime, cached ─────────────────────────────

#[test]
fn override_is_loaded() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(VALID_OVERRIDE, 1_000_000_000);

    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        "--- TELEGRAM CHANNEL CAPABILITIES ---\nOVERRIDE_TELEGRAM"
    );

    // The zero-arg public function keeps serving the compiled default.
    assert_eq!(
        telegram_channel_capabilities(),
        format!(
            "--- TELEGRAM CHANNEL CAPABILITIES ---\n{}",
            compiled_default().telegram_body()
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
",
        1_000_000_100,
    );
    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        "--- TELEGRAM CHANNEL CAPABILITIES ---\nSECOND_TELEGRAM",
        "the edited override was not reloaded — the cache is keyed on (path, mtime)"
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
fn override_missing_the_required_section_falls_open_to_the_compiled_default() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // #1260: `telegram_capabilities` is the ONLY required section now, so a
    // file carrying just the (removed) `channel_file_delivery` section must be
    // refused — it has no Telegram body to assemble a block from.
    let dir = profile_with(
        "\
<!-- section: channel_file_delivery -->
ONLY_DELIVERY
<!-- /section -->
",
        1_000_000_000,
    );
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an override without `telegram_capabilities` must serve the compiled default"
    );
    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        telegram_channel_capabilities()
    );
}

#[test]
fn override_carrying_the_removed_section_still_loads() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // A profile that still carries the pre-#1260 two-section override must keep
    // working: the leftover section is simply unused, not a refusal. Pinned so
    // the removal does not break overrides already on disk.
    let dir = profile_with(
        "\
<!-- section: telegram_capabilities -->
KEPT_TELEGRAM
<!-- /section -->

<!-- section: channel_file_delivery -->
STALE_DELIVERY
<!-- /section -->
",
        1_000_000_000,
    );
    assert_eq!(
        telegram_channel_capabilities_for(dir.path()),
        "--- TELEGRAM CHANNEL CAPABILITIES ---\nKEPT_TELEGRAM",
        "an override with a leftover `channel_file_delivery` section must load and \
         ignore that section"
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

    let telegram = inject_channel_capabilities_for(brain, true, Some(dir.path()));
    assert!(telegram.contains("--- TELEGRAM CHANNEL CAPABILITIES ---\nOVERRIDE_TELEGRAM"));
    assert!(telegram.contains("--- Runtime Info ---"));

    // #1260: a session that is NOT Telegram-bound gets no block at all — the
    // generic file-delivery block and its `channel_bound` branch are gone.
    let not_telegram = inject_channel_capabilities_for(brain, false, Some(dir.path()));
    assert_eq!(not_telegram, brain);

    // No profile home wired → compiled default.
    let no_home = inject_channel_capabilities_for(brain, true, None);
    assert_eq!(no_home, inject_channel_capabilities_for_default(brain));
}

fn inject_channel_capabilities_for_default(brain: &str) -> String {
    crate::brain::prompt_builder::inject_channel_capabilities(brain, true)
}
