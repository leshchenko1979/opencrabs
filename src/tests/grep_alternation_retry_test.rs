//! #1272: a caller writing `a|b` means alternation, but with `regex` off the
//! whole pattern is escaped and the `|` is a literal — the search silently
//! finds nothing. Measured across 404 real native grep calls: 239 returned no
//! matches, 145 of those carried a `|`.
//!
//! The fix is retry-on-empty, gated to patterns whose only metacharacter is
//! `|`. The gate matters as much as the retry: 42 of the measured patterns
//! carried a doubled escape (`a\\.b|c`) that matches nothing as regex either,
//! 8 were Rust-hostile and would error, and a stray `.` would silently widen
//! `main.rs` into `mainXrs`.

use crate::brain::tools::grep::{GrepTool, alternation_only};
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};
use serde_json::json;
use uuid::Uuid;

fn ctx(dir: &std::path::Path) -> ToolExecutionContext {
    ToolExecutionContext::new(Uuid::new_v4()).with_working_directory(dir.to_path_buf())
}

fn fixture(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("oc-grep-1272-{name}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

async fn run(dir: &std::path::Path, args: serde_json::Value) -> String {
    let result = GrepTool
        .execute(args, &ctx(dir))
        .await
        .expect("grep must not error");
    result.output
}

#[test]
fn alternation_only_accepts_plain_pipes() {
    // The 98-pattern band that the retry exists for.
    for p in ["a|b", "oc-ship-chain|oc-prchecks", "fork_version|cycle+1|x"] {
        // `+` is a metacharacter, so the last one must be rejected.
        let expected = !p.contains('+');
        assert_eq!(alternation_only(p), expected, "gate disagreed on {p:?}");
    }
    assert!(alternation_only("alpha|beta"));
    assert!(alternation_only(" x | y "));
}

#[test]
fn alternation_only_rejects_every_other_metacharacter() {
    // Each of these would silently widen the search or fail to compile.
    for p in [
        r"a\.b|c", // doubled escape — 42 measured patterns look like this
        r"a\.b",   // escaped dot
        "a.b|c",   // bare dot widens
        "(a)|(b)", // group
        "[ab]|c",  // class
        "a{1}|b",  // quantifier braces
        "^a|b$",   // anchors
        "a*|b",    // star
        "a?|b",    // question
        r"a\b|c",  // word boundary
    ] {
        assert!(!alternation_only(p), "gate must reject {p:?}");
    }
}

#[test]
fn alternation_only_rejects_patterns_without_a_pipe() {
    assert!(!alternation_only("plain"));
    assert!(!alternation_only(""));
}

#[tokio::test]
async fn plain_alternation_is_retried_and_reported() {
    let dir = fixture("retry");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();

    // No literal "alpha|beta" exists, so today this is a silent zero.
    let out = run(
        &dir,
        json!({"pattern": "alpha|beta", "path": dir.to_str().unwrap()}),
    )
    .await;

    assert!(out.contains("alpha"), "retry must find alpha: {out}");
    assert!(out.contains("beta"), "retry must find beta: {out}");
    assert!(
        out.contains("retried as regex"),
        "the caller must be told the search was reinterpreted: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_pattern_that_matches_literally_is_never_retried() {
    let dir = fixture("literal-hit");
    // A file that genuinely contains the literal "alpha|beta".
    std::fs::write(dir.join("a.txt"), "alpha|beta\nalpha\nbeta\n").unwrap();

    let out = run(
        &dir,
        json!({"pattern": "alpha|beta", "path": dir.to_str().unwrap()}),
    )
    .await;

    assert!(
        out.contains("alpha|beta"),
        "literal hit must be returned: {out}"
    );
    assert!(
        !out.contains("retried as regex"),
        "a working literal search must not be reinterpreted: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn gated_patterns_keep_the_literal_zero() {
    let dir = fixture("gated");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();

    // `alpha.eta` as regex would match nothing here anyway, but the point is
    // the gate does not retry: the output must stay the literal empty result.
    for pattern in ["(alpha)|(beta)", "alpha|beta$", r"alpha\.|beta"] {
        let out = run(
            &dir,
            json!({"pattern": pattern, "path": dir.to_str().unwrap()}),
        )
        .await;
        assert!(
            !out.contains("retried as regex"),
            "gated pattern {pattern:?} must not retry: {out}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn explicit_regex_is_not_double_retried() {
    let dir = fixture("explicit");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();

    let out = run(
        &dir,
        json!({"pattern": "alpha|beta", "path": dir.to_str().unwrap(), "regex": true}),
    )
    .await;

    assert!(out.contains("alpha"));
    assert!(
        !out.contains("retried as regex"),
        "an explicit regex call must not report a retry: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
