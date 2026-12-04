//! Bash tool helpers.
//!
//! Moved out of `src/brain/tools/bash.rs`: tests live under `src/tests/`,
//! never inline beside the logic they exercise (#1076).

use crate::brain::tools::bash::*;

#[test]
fn grep_no_match_is_success() {
    // grep exit 1 + empty stderr = no matches found (successful empty search)
    assert!(is_search_no_match("grep foo file.txt", 1, ""));
    assert!(is_search_no_match("grep -r 'pattern' /path", 1, "   \n  "));
}

#[test]
fn grep_real_error_is_failure() {
    // grep exit 2 + stderr = real error (bad regex, missing file, etc.)
    assert!(!is_search_no_match(
        "grep foo file.txt",
        2,
        "grep: file.txt: No such file or directory"
    ));
    assert!(!is_search_no_match(
        "grep [invalid",
        1,
        "grep: invalid regex"
    ));
}

#[test]
fn non_grep_exit_1_is_failure() {
    // Non-grep commands exit 1 = real failure
    assert!(!is_search_no_match("ls /nonexistent", 1, ""));
    assert!(!is_search_no_match("cat missing.txt", 1, ""));
}

#[test]
fn piped_grep_no_match_is_success() {
    // Piped grep with no matches
    assert!(is_search_no_match("cat file.txt | grep foo", 1, ""));
    assert!(is_search_no_match("echo bar | grep baz", 1, ""));
}

#[test]
fn git_grep_no_match_is_success() {
    // git grep with no matches
    assert!(is_search_no_match("git grep 'nonexistent'", 1, ""));
    assert!(is_search_no_match("git grep -i pattern", 1, ""));
}

#[test]
fn rg_no_match_is_success() {
    // ripgrep with no matches
    assert!(is_search_no_match("rg 'pattern'", 1, ""));
    assert!(is_search_no_match("rg --type rust foo", 1, ""));
}

#[test]
fn egrep_fgrep_no_match_is_success() {
    // Extended/fixed grep variants
    assert!(is_search_no_match("egrep 'pattern'", 1, ""));
    assert!(is_search_no_match("fgrep 'literal'", 1, ""));
}

#[test]
fn findstr_no_match_is_success() {
    // Windows findstr: exit 1 + empty stderr = no lines matched, the same
    // contract as grep/rg. Counting it as failure turned every no-match
    // findstr into a phantom bash failure on Windows.
    assert!(is_search_no_match("findstr /i pattern file.txt", 1, ""));
    assert!(is_search_no_match(
        "type log.txt | findstr ERROR",
        1,
        "  \n"
    ));
}

#[test]
fn findstr_real_error_is_failure() {
    // findstr exit 2 or with stderr = genuine error (bad syntax, etc.)
    assert!(!is_search_no_match(
        "findstr /i pattern file.txt",
        2,
        "FINDSTR: Cannot open file.txt"
    ));
    assert!(!is_search_no_match(
        "findstr /f pattern",
        1,
        "FINDSTR: Bad command line"
    ));
}

#[test]
fn grep_as_argument_not_command() {
    // grep as an argument, not the command
    assert!(!is_search_no_match("echo grep", 1, ""));
    assert!(!is_search_no_match("cat file | wc -l", 1, ""));
}

// ---------------------------------------------------------------------------
// #1188: `timeout_secs: 0` is the "hand over immediately" sentinel, never a
// zero-second deadline. A zero-length `tokio::time::timeout` fires before the
// child is polled, so every inline arm reported "timed out after 0s" for a
// command that never ran (measured 2026-12-04T00:59:13Z).
// ---------------------------------------------------------------------------

#[test]
fn zero_timeout_is_immediate_handover_not_a_zero_deadline() {
    assert_eq!(resolve_deadline(Some(0), 120), Deadline::Immediately);
    assert_eq!(resolve_deadline(Some(0), 0), Deadline::Immediately);
}

#[test]
fn positive_timeout_resolves_to_its_own_seconds() {
    assert_eq!(
        resolve_deadline(Some(45), 120),
        Deadline::After(std::time::Duration::from_secs(45))
    );
    // The caller's number wins over the context default.
    assert_eq!(
        resolve_deadline(Some(7), 600),
        Deadline::After(std::time::Duration::from_secs(7))
    );
}

#[test]
fn absent_timeout_uses_the_context_default() {
    assert_eq!(
        resolve_deadline(None, 120),
        Deadline::After(std::time::Duration::from_secs(120))
    );
}

#[test]
fn a_resolved_deadline_is_never_zero() {
    // The whole defect in one assertion: no input can produce a zero-length
    // wait, because a zero-length wait is what killed every inline command.
    for requested in [None, Some(0), Some(1), Some(600), Some(99_999)] {
        for default in [0u64, 1, 120, 600] {
            let deadline = resolve_deadline(requested, default);
            if let Deadline::After(d) = deadline {
                assert!(
                    d.as_secs() >= 1,
                    "resolve_deadline({requested:?}, {default}) produced a zero-length deadline"
                );
            }
        }
    }
}

#[test]
fn the_600s_ceiling_still_applies() {
    assert_eq!(
        resolve_deadline(Some(99_999), 120),
        Deadline::After(std::time::Duration::from_secs(600))
    );
    assert_eq!(
        resolve_deadline(None, 99_999),
        Deadline::After(std::time::Duration::from_secs(600))
    );
}

#[test]
fn deadline_secs_reports_what_messages_quote() {
    assert_eq!(Deadline::Immediately.secs(), 0);
    assert_eq!(
        Deadline::After(std::time::Duration::from_secs(45)).secs(),
        45
    );
}

#[test]
fn an_unhonourable_immediate_request_names_its_reason() {
    // Each exclusion gets its own sentence: "timed out after 0s" named neither
    // the cause nor anything the caller could act on.
    let sudo = immediate_handover_refusal(true, true);
    assert!(sudo.contains("sudo"), "sudo refusal must name sudo: {sudo}");

    let worker = immediate_handover_refusal(false, false);
    assert!(
        worker.contains("allow_nested=false"),
        "worker refusal must name the nesting rule: {worker}"
    );

    let unwired = immediate_handover_refusal(false, true);
    assert!(
        unwired.contains("no background manager"),
        "unwired refusal must name the missing manager: {unwired}"
    );

    // Every refusal tells the caller how to proceed.
    for msg in [sudo, worker, unwired] {
        assert!(
            msg.contains("positive timeout_secs"),
            "refusal must say what to do instead: {msg}"
        );
    }
}
