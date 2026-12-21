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
async fn plain_alternation_matches_without_a_retry() {
    let dir = fixture("switch");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();

    // No literal "alpha|beta" exists. A switch-up-front finds both halves in
    // ONE scan — no second pass, so no retry note (#1272).
    let out = run(
        &dir,
        json!({"pattern": "alpha|beta", "path": dir.to_str().unwrap()}),
    )
    .await;

    assert!(out.contains("alpha"), "alternation must find alpha: {out}");
    assert!(out.contains("beta"), "alternation must find beta: {out}");
    assert!(
        !out.contains("gamma"),
        "alternation must not match the third line: {out}"
    );
    assert!(
        !out.contains("retried"),
        "there is no retry to report: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_file_containing_the_literal_pipe_still_matches() {
    let dir = fixture("literal-pipe");
    // A file that genuinely contains the literal "alpha|beta". Alternation
    // still matches that line (it contains "alpha"), so nothing is lost — but
    // the search now means alternation, which is the documented contract.
    std::fs::write(dir.join("a.txt"), "alpha|beta\n").unwrap();

    let out = run(
        &dir,
        json!({"pattern": "alpha|beta", "path": dir.to_str().unwrap()}),
    )
    .await;

    assert!(
        out.contains("alpha|beta"),
        "the literal-pipe line must still be found: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn gated_patterns_keep_the_literal_zero() {
    let dir = fixture("gated");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();

    // These carry metacharacters beyond `|`, so they stay literal — and a
    // literal search for them finds nothing.
    for pattern in ["(alpha)|(beta)", "alpha|beta$", r"alpha\.|beta"] {
        let out = run(
            &dir,
            json!({"pattern": pattern, "path": dir.to_str().unwrap()}),
        )
        .await;
        assert!(
            out.contains("No matches found"),
            "gated pattern {pattern:?} must stay literal: {out}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn explicit_regex_is_unchanged() {
    let dir = fixture("explicit");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();

    let out = run(
        &dir,
        json!({"pattern": "alpha|beta", "path": dir.to_str().unwrap(), "regex": true}),
    )
    .await;

    assert!(out.contains("alpha"));
    assert!(out.contains("beta"));
}
