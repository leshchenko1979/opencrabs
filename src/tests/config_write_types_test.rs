//! End-to-end coverage for recursive `Config::write_key` / `write_key_json`
//! value handling (leshchenko1979/opencrabs#87, #1093): arrays-of-tables and
//! objects survive as real TOML structures, never silently dropped or
//! stringified; arrays may mix a bare string with an inline table, which is
//! exactly what `memory.extra_paths` documents (#1051); `null` is a hard
//! error raised BEFORE the file is touched, so config.toml keeps its exact
//! bytes.
//!
//! Ported standalone for the upstream contribution: the fork's twin coverage
//! lives in `config_write_existing_section_test.rs` (fork-only write-guard
//! feature, shipped separately).

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::config::profile::with_home_override;

/// A tempdir laid out as an `.opencrabs` home holding a seeded config.toml
/// with a real `[memory]` section.
fn seeded_home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let opencrabs = dir.path().join(".opencrabs");
    std::fs::create_dir_all(&opencrabs).expect("create .opencrabs");
    std::fs::write(
        opencrabs.join("config.toml"),
        "[memory]\nvector_enabled = false\n",
    )
    .expect("write config");
    std::fs::write(opencrabs.join("keys.toml"), b"").expect("write keys");
    (dir, opencrabs)
}

fn config_content(home: &Path) -> String {
    std::fs::read_to_string(home.join("config.toml")).expect("config.toml readable")
}

/// The #87 incident case: `extra_paths` is an array-of-tables. The old
/// write_key dropped non-scalar array elements silently (the file ended up
/// with `extra_paths = []`); now each object survives as an inline table and
/// `Config::load()` sees the real path/pattern pair.
#[test]
fn array_of_tables_round_trips_the_87_incident_case() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let written = Config::write_key(
            "memory",
            "extra_paths",
            r#"[{"path": "/root/opencrabs/src", "pattern": "**/*.rs"}]"#,
        )
        .expect("array-of-tables writes");
        assert!(
            written.contains("path = \"/root/opencrabs/src\""),
            "echo shows the object actually written: {written}"
        );

        let doc: toml_edit::DocumentMut = config_content(&home).parse().expect("valid TOML");
        let arr = doc["memory"]["extra_paths"]
            .as_array()
            .expect("array written");
        assert_eq!(arr.len(), 1);
        let entry = arr
            .get(0)
            .and_then(|v| v.as_inline_table())
            .expect("array-of-tables element is an inline table");
        assert_eq!(
            entry.get("path").and_then(|v| v.as_str()),
            Some("/root/opencrabs/src")
        );
        assert_eq!(
            entry.get("pattern").and_then(|v| v.as_str()),
            Some("**/*.rs")
        );

        let cfg = Config::load().expect("config still loads after the write");
        let paths = &cfg.memory.extra_paths;
        assert_eq!(paths.len(), 1);
        match &paths[0] {
            crate::config::ExtraPath::WithPattern { path, pattern } => {
                assert_eq!(path, "/root/opencrabs/src");
                assert_eq!(pattern, "**/*.rs");
            }
            other => panic!("expected WithPattern entry, got {other:?}"),
        }
    });
}

/// Object-shaped input becomes a real inline table, never a string literal
/// (the old `{...}` coerce-to-string behaviour, #87). Uses struct-known
/// fields (`url`, `model`) so the schema guard passes — `provider` is not an
/// `EmbeddingConfig` field.
#[test]
fn object_input_writes_an_inline_table() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let written = Config::write_key(
            "memory",
            "embedding",
            r#"{"url": "https://api.openai.com/v1", "model": "text-embedding-3-small"}"#,
        )
        .expect("object writes");
        assert!(
            written.contains("model = \"text-embedding-3-small\""),
            "{written}"
        );

        let doc: toml_edit::DocumentMut = config_content(&home).parse().expect("valid TOML");
        let tbl = doc["memory"]["embedding"]
            .as_inline_table()
            .expect("object written as inline table");
        assert_eq!(
            tbl.get("url").and_then(|v| v.as_str()),
            Some("https://api.openai.com/v1")
        );
        assert_eq!(
            tbl.get("model").and_then(|v| v.as_str()),
            Some("text-embedding-3-small")
        );
    });
}

/// Scalar control: the plain integer path still lands as a real TOML integer.
#[test]
fn scalar_control_round_trips() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let written =
            Config::write_key("memory", "sweep_interval_secs", "300").expect("integer writes");
        assert_eq!(written, "300");

        let doc: toml_edit::DocumentMut = config_content(&home).parse().expect("valid TOML");
        assert_eq!(doc["memory"]["sweep_interval_secs"].as_integer(), Some(300));
    });
}

/// `null` has no TOML representation — a hard error BEFORE the file is
/// touched: the conversion fails inside write_key, write_item never runs,
/// and config.toml keeps its exact bytes.
#[test]
fn null_value_is_a_hard_error_and_file_untouched() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let err = Config::write_key("memory", "extra_paths", "[null]")
            .expect_err("null must be a hard error");
        assert!(!err.to_string().is_empty(), "error carries a message");
        assert!(err.to_string().contains("null"), "{}", err);
        assert_eq!(
            config_content(&home),
            "[memory]\nvector_enabled = false\n",
            "failed write must leave the file byte-identical"
        );
    });
}

/// `memory.extra_paths` is `#[serde(untagged)]` over a bare string OR an
/// inline table, and the shipped README example uses both in one array
/// (#1051). The reader this crate uses accepts that shape — see
/// `config_memory_external_test::mixed_forms_parse_together` — so the writer
/// refusing it was the only thing standing between the tool and a documented
/// config value (#1093).
#[test]
fn mixed_array_forms_write_as_a_real_array() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let written = Config::write_key(
            "memory",
            "extra_paths",
            r#"["~/notes", {"path": "/srv/docs", "pattern": "**/*.py"}]"#,
        )
        .expect("mixed string+table array writes");
        assert!(written.contains("~/notes"), "{written}");

        let doc: toml_edit::DocumentMut = config_content(&home).parse().expect("valid TOML");
        let arr = doc["memory"]["extra_paths"]
            .as_array()
            .expect("array written, not a string");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr.get(0).and_then(|v| v.as_str()), Some("~/notes"));
        let tbl = arr
            .get(1)
            .and_then(|v| v.as_inline_table())
            .expect("second element is an inline table");
        assert_eq!(tbl.get("path").and_then(|v| v.as_str()), Some("/srv/docs"));
        assert_eq!(tbl.get("pattern").and_then(|v| v.as_str()), Some("**/*.py"));

        // The real consumer: the untagged enum parses both forms out of one
        // array, which is the whole reason the homogeneity rule was wrong here.
        let cfg = Config::load().expect("config still loads");
        assert_eq!(cfg.memory.extra_paths.len(), 2);
        assert!(matches!(
            cfg.memory.extra_paths[0],
            crate::config::ExtraPath::Simple(_)
        ));
        assert!(matches!(
            cfg.memory.extra_paths[1],
            crate::config::ExtraPath::WithPattern { .. }
        ));
    });
}

/// The #1093 headline case, through the STRUCTURED entry point: the caller
/// holds a real JSON array (as the tool receives it from a model), so no
/// string is ever built and no quoting can go wrong. Every element survives
/// as its own TOML type — bare strings stay strings, objects become inline
/// tables — in one array.
#[test]
fn structured_array_of_tables_round_trips_through_the_file() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let written = Config::write_key_json(
            "memory",
            "extra_paths",
            &serde_json::json!([
                "skills",
                { "path": "skills", "pattern": "**/*.py" },
                { "path": "/root/opencrabs/src", "pattern": "**/*.rs" }
            ]),
        )
        .expect("structured array-of-tables writes");

        // The echo is TOML of what landed, not the JSON that was passed in.
        assert!(written.starts_with('['), "echo is a TOML array: {written}");
        assert!(
            written.contains("path = \"skills\""),
            "echo renders the inline table: {written}"
        );

        let doc: toml_edit::DocumentMut = config_content(&home).parse().expect("valid TOML");
        let arr = doc["memory"]["extra_paths"]
            .as_array()
            .expect("array written, not a string");
        assert_eq!(arr.len(), 3, "all three entries kept: {arr:?}");
        assert_eq!(arr.get(0).and_then(|v| v.as_str()), Some("skills"));
        assert_eq!(
            arr.get(1)
                .and_then(|v| v.as_inline_table())
                .and_then(|t| t.get("pattern"))
                .and_then(|v| v.as_str()),
            Some("**/*.py")
        );

        // And the live consumer sees the three entries in order.
        let cfg = Config::load().expect("config still loads");
        let paths = &cfg.memory.extra_paths;
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0].path(), "skills");
        assert_eq!(paths[0].pattern(), "**/*.md");
        assert_eq!(paths[1].pattern(), "**/*.py");
        assert_eq!(paths[2].path(), "/root/opencrabs/src");
        assert_eq!(paths[2].pattern(), "**/*.rs");
    });
}

/// Structured scalars keep their types too — a JSON number is not silently
/// stringified into a TOML string, which would break the typed field.
#[test]
fn structured_scalar_keeps_its_type() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let written =
            Config::write_key_json("memory", "sweep_interval_secs", &serde_json::json!(45))
                .expect("structured integer writes");
        assert_eq!(written, "45");

        let doc: toml_edit::DocumentMut = config_content(&home).parse().expect("valid TOML");
        assert_eq!(doc["memory"]["sweep_interval_secs"].as_integer(), Some(45));
    });
}

/// `null` is still refused through the structured entry point, and before
/// the file is touched — TOML has no null, so there is nothing to write.
#[test]
fn structured_null_is_a_hard_error_and_file_untouched() {
    let (_temp, home) = seeded_home();
    with_home_override(home.clone(), || {
        let err = Config::write_key_json("memory", "extra_paths", &serde_json::Value::Null)
            .expect_err("null must be a hard error");
        assert!(err.to_string().contains("null"), "{}", err);
        assert_eq!(
            config_content(&home),
            "[memory]\nvector_enabled = false\n",
            "failed write must leave the file byte-identical"
        );
    });
}
