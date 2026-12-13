//! The brain preamble is a FILE (#1246): its marker format, its refusals, the
//! fail-open contract, and the frozen bytes the move had to preserve.
//!
//! The move from a `concat!` of raw strings to `prompts/brain.default.md` is
//! only worth anything if the assembled bytes are provably unchanged, so the
//! two frozen literals below were captured from `c47fdfa0f` — the commit
//! BEFORE the move — and are never regenerated from the parser they guard. A
//! regenerated guard guards nothing.
//!
//! The refusals matter as much as the happy path: each one is a shape that
//! would otherwise assemble a plausible prompt out of the wrong bytes, and
//! `load` must fall back to the compiled default rather than end the session.

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::brain::preamble::{
    Preamble, PreambleError, brain_preamble, compiled_default, load, parent_agent_preamble,
    preamble_sections,
};

/// The 37 plain bodies joined with `\n\n` at `c47fdfa0f`.
const FROZEN_ASSEMBLED_BYTES: usize = 30_162;
const FROZEN_ASSEMBLED_SHA256: &str =
    "e3259bd6bf1e4a1c7e99945afbf3db3c33dec491ffe396b501c8d380e3b9d4d5";

/// The capability-gated body at `c47fdfa0f`.
const FROZEN_PARENT_AGENT_BYTES: usize = 1_686;
const FROZEN_PARENT_AGENT_SHA256: &str =
    "d67f3e747342794c61d041c36276d2f7f6964b90112e242409e035c4a635cce2";

/// The accepted-override cache is process-global and holds ONE entry, so the
/// tests that write it are serialized against each other here. Without this,
/// two tests running in parallel evict each other's entry and the caching
/// assertion fails on a difference neither test caused (#932 is the same bug
/// class in the learned-model cache). Only a SUCCESSFUL override parse writes
/// the cache, so the fail-open tests — which all resolve to a missing or
/// rejected file — need no lock, and neither does any other test in the tree
/// (every one of them points `load` at a directory with no override).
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

/// A profile home carrying `prompts/brain.md` with `body`, stamped at `secs`
/// past the epoch.
///
/// The mtime is SET rather than left to the filesystem: `load` caches on
/// (path, mtime), so an edit that landed inside the same second as the
/// previous write would be invisible on a coarse-granularity filesystem and
/// the reload test would fail for a reason it is not testing.
fn profile_with(body: &str, secs: u64) -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write_override(dir.path(), body, secs);
    dir
}

fn write_override(home: &Path, body: &str, secs: u64) {
    let prompts = home.join("prompts");
    std::fs::create_dir_all(&prompts).expect("mkdir prompts");
    let path = prompts.join("brain.md");
    let mut file = std::fs::File::create(&path).expect("create override");
    file.write_all(body.as_bytes()).expect("write override");
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("stamp mtime");
}

// ── Frozen bytes: the move was byte-identical ───────────────────────────────

#[test]
fn assembled_preamble_is_byte_identical_to_the_pre_move_literal() {
    let assembled = brain_preamble();
    assert_eq!(
        assembled.len(),
        FROZEN_ASSEMBLED_BYTES,
        "the file-backed preamble is {} bytes, the pre-move literal was {}",
        assembled.len(),
        FROZEN_ASSEMBLED_BYTES
    );
    let got = sha256_hex(assembled.as_bytes());
    assert_eq!(
        got, FROZEN_ASSEMBLED_SHA256,
        "the file-backed preamble drifted from the pre-move literal"
    );
}

#[test]
fn parent_agent_preamble_is_byte_identical_to_the_pre_move_literal() {
    let tail = parent_agent_preamble();
    assert_eq!(
        tail.len(),
        FROZEN_PARENT_AGENT_BYTES,
        "the capability-gated section is {} bytes, the pre-move literal was {}",
        tail.len(),
        FROZEN_PARENT_AGENT_BYTES
    );
    let got = sha256_hex(tail.as_bytes());
    assert_eq!(
        got, FROZEN_PARENT_AGENT_SHA256,
        "the capability-gated section drifted from the pre-move literal"
    );
}

/// The gate is a real exclusion, not a copy: the tail must not also ride in the
/// universal body, or a child would receive a law about a tool it cannot hold.
#[test]
fn the_gated_section_is_excluded_from_the_assembled_body() {
    assert!(
        !brain_preamble().contains("Sub-agents ride the same rails"),
        "the capability-gated body leaked into the universal preamble"
    );
    assert!(
        parent_agent_preamble().contains("Sub-agents ride the same rails"),
        "the capability-gated body is missing from its own accessor"
    );
}

// ── Parse → assemble round trip ────────────────────────────────────────────

#[test]
fn parse_then_assemble_round_trips() {
    let text = "<!-- section: one -->\nALPHA\n<!-- /section -->\n\n\
                <!-- section: two -->\nBETA\nline two\n<!-- /section -->";
    let preamble = Preamble::parse(text).expect("valid text");
    assert_eq!(preamble.assembled(), "ALPHA\n\nBETA\nline two");
    assert_eq!(preamble.sections.len(), 2);
    assert_eq!(preamble.sections[0].name, "one");
    assert_eq!(preamble.sections[1].name, "two");
    assert!(preamble.parent_agent().is_none());
}

/// A header comment above the first section is ignored, and the body is taken
/// verbatim — exactly one boundary newline stripped at each end, nothing else.
#[test]
fn prose_outside_the_markers_is_ignored_and_bodies_stay_verbatim() {
    let text = "<!-- provenance: this line is not a section -->\n\
                <!-- section: body -->\n  indented\n\nblank line above\n<!-- /section -->\n";
    let preamble = Preamble::parse(text).expect("valid text");
    assert_eq!(preamble.assembled(), "  indented\n\nblank line above");
}

#[test]
fn a_gated_section_is_served_separately_from_the_assembly() {
    let text = "<!-- section: plain -->\nPLAIN\n<!-- /section -->\n\
                <!-- section: tail capability-gated -->\nTAIL\n<!-- /section -->";
    let preamble = Preamble::parse(text).expect("valid text");
    assert_eq!(preamble.assembled(), "PLAIN");
    assert_eq!(preamble.parent_agent(), Some("TAIL"));
    assert_eq!(
        preamble.sections.len(),
        1,
        "the gated section is not in the table"
    );
}

// ── Refusals ───────────────────────────────────────────────────────────────

#[test]
fn refuses_a_text_with_no_sections() {
    assert_eq!(
        Preamble::parse("just prose, no markers").err(),
        Some(PreambleError::NoSections)
    );
    assert_eq!(Preamble::parse("").err(), Some(PreambleError::NoSections));
}

#[test]
fn refuses_a_duplicate_section_name() {
    let text = "<!-- section: dup -->\nA\n<!-- /section -->\n\
                <!-- section: dup -->\nB\n<!-- /section -->";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::DuplicateSection {
            name: "dup".to_string()
        })
    );
}

#[test]
fn refuses_an_unclosed_marker() {
    let text = "<!-- section: open -->\nA\n\nno close follows";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::UnclosedSection {
            name: "open".to_string()
        })
    );
}

#[test]
fn refuses_two_capability_gated_sections() {
    let text = "<!-- section: a capability-gated -->\nA\n<!-- /section -->\n\
                <!-- section: b capability-gated -->\nB\n<!-- /section -->";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::MultipleGated {
            name: "b".to_string()
        })
    );
}

#[test]
fn refuses_an_unknown_marker_attribute() {
    let text = "<!-- section: a sometimes -->\nA\n<!-- /section -->";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::UnknownAttribute {
            attribute: "sometimes".to_string()
        })
    );
}

/// A close with no open above it is a refusal, not a silent skip: the body it
/// would have ended belongs to whatever marker came before, and guessing is how
/// a marker-stripping loader eats content.
#[test]
fn refuses_a_close_with_no_open() {
    assert_eq!(
        Preamble::parse("<!-- /section -->").err(),
        Some(PreambleError::StrayClose)
    );
}

// ── Fail open: a broken override must never end a session ──────────────────

#[test]
fn load_falls_open_when_the_override_is_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "a missing override must serve the compiled default itself"
    );
}

#[test]
fn load_falls_open_when_the_override_is_malformed() {
    let dir = profile_with("<!-- section: broken -->\nno close", 1_000_000_000);
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an unparsable override must serve the compiled default"
    );
}

#[test]
fn load_falls_open_when_the_override_is_empty() {
    let dir = profile_with("", 1_000_000_000);
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an override with no sections must serve the compiled default"
    );
}

/// The positive control for the three legs above: a VALID override is accepted,
/// so their `compiled_default()` result is a fallback and not the only outcome
/// this function can produce.
#[test]
fn load_accepts_a_valid_override() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: only -->\nOVERRIDE_BODY\n<!-- /section -->",
        1_000_000_000,
    );
    let loaded = load(dir.path());
    assert_eq!(loaded.assembled(), "OVERRIDE_BODY");
    assert!(!std::ptr::eq(loaded, compiled_default()));
}

// ── mtime reload ───────────────────────────────────────────────────────────

/// An edit to the override must be observed on the NEXT call, without a
/// restart — the same contract `AGENTS.md` has had since #213.
#[test]
fn an_edited_override_is_reloaded_on_the_next_call() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: only -->\nFIRST_BYTES\n<!-- /section -->",
        1_000_000_000,
    );
    assert_eq!(load(dir.path()).assembled(), "FIRST_BYTES");

    write_override(
        dir.path(),
        "<!-- section: only -->\nSECOND_BYTES\n<!-- /section -->",
        1_000_000_100,
    );
    assert_eq!(
        load(dir.path()).assembled(),
        "SECOND_BYTES",
        "the edited override was not reloaded — the cache is keyed on (path, mtime)"
    );
}

/// And an unchanged override is served from the cache: same pointer, no second
/// parse. This is what keeps the warm path to one `stat`.
#[test]
fn an_unchanged_override_is_cached() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: only -->\nCACHED_BODY\n<!-- /section -->",
        1_000_000_000,
    );
    let first = load(dir.path());
    let second = load(dir.path());
    assert!(
        std::ptr::eq(first, second),
        "an unchanged override was re-parsed instead of served from the cache"
    );
}

// ── The compiled default's own shape ──────────────────────────────────────

#[test]
fn the_compiled_default_has_37_plain_sections_and_one_gated_tail() {
    assert_eq!(
        preamble_sections().len(),
        37,
        "the plain section table must hold the 37 sections the assembly joins"
    );
    assert!(
        !preamble_sections().iter().any(|s| s.name == "parent_agent"),
        "the capability-gated section must not be in the plain table"
    );
    let joined = preamble_sections()
        .iter()
        .map(|s| s.body)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(
        joined,
        brain_preamble(),
        "the section table no longer assembles into the preamble"
    );
}
