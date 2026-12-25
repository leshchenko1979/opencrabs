//! Unit coverage for `write_secret_key` — the `no_run` doc example that used
//! to live on `src/config/types/io.rs` had no test of its own, so the `--doc`
//! pass was the only thing compiling it.
//!
//! Three contracts the writer holds, all pinned here against a tempdir home:
//!
//! - the documented call writes `[channels.telegram] token = "123456:ABC..."`
//!   into `keys.toml`;
//! - a pasted value carrying a newline (a URL or junk tail) keeps only its
//!   first token, so no multi-line credential reaches the file;
//! - the stored-key gate (`stored_key::real_key`) is the last line of defence:
//!   a bare `__EXISTING_KEY__` marker or an empty value writes NOTHING and
//!   returns `Ok`, and a marker with a key typed after it writes the typed key
//!   without the marker (the #1075 incident).

use std::path::{Path, PathBuf};

use crate::config::profile::with_home_override;
use crate::config::stored_key::EXISTING_KEY_SENTINEL;
use crate::config::write_secret_key;

/// A tempdir laid out as an `.opencrabs` home, empty of any keys file.
fn temp_home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let opencrabs = dir.path().join(".opencrabs");
    std::fs::create_dir_all(&opencrabs).expect("create .opencrabs");
    (dir, opencrabs)
}

fn keys_content(home: &Path) -> String {
    std::fs::read_to_string(home.join("keys.toml")).expect("keys.toml readable")
}

/// The doc example, verbatim: the case the deleted `no_run` doctest compiled.
#[test]
fn doc_example_writes_the_channel_token_into_keys_toml() {
    let (_temp, home) = temp_home();
    with_home_override(home.clone(), || {
        write_secret_key("channels.telegram", "token", "123456:ABC...")
            .expect("doc example write succeeds");

        let content = keys_content(&home);
        let doc: toml_edit::DocumentMut = content.parse().expect("valid TOML");
        assert_eq!(
            doc["channels"]["telegram"]["token"].as_str(),
            Some("123456:ABC..."),
            "keys.toml carries the documented shape: {content}"
        );
    });
}

/// The sanitiser at `io.rs:350`: everything from the first CR/LF on is dropped,
/// so a pasted `https://…?token=…` or a trailing junk line cannot corrupt the
/// stored key with a multi-line value.
#[test]
fn newline_junk_keeps_only_the_first_token() {
    let (_temp, home) = temp_home();
    with_home_override(home.clone(), || {
        write_secret_key(
            "channels.telegram",
            "token",
            "123456:ABC...\nsecond line of pasted junk",
        )
        .expect("write succeeds");

        let content = keys_content(&home);
        let doc: toml_edit::DocumentMut = content.parse().expect("valid TOML");
        assert_eq!(
            doc["channels"]["telegram"]["token"].as_str(),
            Some("123456:ABC..."),
            "only the first token survives the sanitiser: {content}"
        );
    });
}

/// The bare marker means "leave what is on disk" — and there is nothing on
/// disk, so the gate returns `Ok` without creating the file.
#[test]
fn stored_key_marker_alone_writes_nothing() {
    let (_temp, home) = temp_home();
    with_home_override(home.clone(), || {
        write_secret_key("channels.telegram", "token", EXISTING_KEY_SENTINEL)
            .expect("bare marker is a no-op, not an error");
        assert!(
            !home.join("keys.toml").exists(),
            "the marker must not reach disk: {}",
            home.join("keys.toml").display()
        );
    });
}

/// An empty (or whitespace-only) value is the same no-op: nothing to write.
#[test]
fn empty_value_writes_nothing() {
    let (_temp, home) = temp_home();
    with_home_override(home.clone(), || {
        write_secret_key("channels.telegram", "token", "")
            .expect("empty value is a no-op, not an error");
        write_secret_key("channels.telegram", "token", "   ")
            .expect("whitespace-only value is a no-op, not an error");
        assert!(
            !home.join("keys.toml").exists(),
            "an empty value must not reach disk"
        );
    });
}

/// The #1075 incident: a field seeded with the marker and then typed into holds
/// `__EXISTING_KEY__<typed>`. The writer strips the prefix and stores the key
/// the user actually typed — never the marker glued to its front.
#[test]
fn stored_key_marker_prefix_keeps_the_typed_key() {
    let (_temp, home) = temp_home();
    with_home_override(home.clone(), || {
        write_secret_key(
            "channels.telegram",
            "token",
            &format!("{EXISTING_KEY_SENTINEL}123456:ABC..."),
        )
        .expect("prefixed value writes the typed key");

        let content = keys_content(&home);
        let doc: toml_edit::DocumentMut = content.parse().expect("valid TOML");
        assert_eq!(
            doc["channels"]["telegram"]["token"].as_str(),
            Some("123456:ABC..."),
            "the marker prefix is stripped before the write: {content}"
        );
    });
}
