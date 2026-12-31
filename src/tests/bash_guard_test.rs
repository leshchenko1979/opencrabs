//! Heavy-command guard (#1127): classification, the refuse-once/obey-repeat
//! state machine, and the regression that keeps it from being dead on arrival.
//!
//! The measured problem: `find /root -name "*.journal"` 15m47s, a `grep -c`
//! over two 300 MB logs hit a 120s timeout, `grep -rn src/ --include=*.rs` 90s,
//! with `/proc/pressure/io` at `avg10=92%`. The native grep/glob tools do the
//! same job under a 30s walk cap, 500k entry cap and pruning; bash does not.
//!
//! Two halves here:
//!
//! * `classify_heavy` is PURE — no state, no async. Most of the coverage lives
//!   there because it is the load-bearing logic and the cheapest to run. The
//!   false-positive cases matter as much as the positives: `gh pr view 1 | grep
//!   foo` is a stdin pipe that is everywhere on this box, and guarding it would
//!   break the guard's own users.
//! * `check_heavy_bash` is the state machine: refuse the first sighting, obey a
//!   byte-for-byte repeat. State is process-wide and keyed by session, so each
//!   stateful test takes a fresh `Uuid::new_v4()` and serializes on
//!   [`ENV_LOCK`] — the kill-switch test mutates a process-global env var, which
//!   would otherwise leak into a sibling test running in parallel.

use crate::brain::tools::bash_guard::{
    HEAVY_BASH_TTL, HeavyKind, check_heavy_bash, check_heavy_bash_at, classify_heavy,
    clear_heavy_bash_state,
};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Serializes the stateful tests in this file. `OC_BASH_GUARD` is
/// process-global, so the kill-switch test must not run while a sibling is
/// asserting a refusal.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── Classification: MUST classify ────────────────────────────────────

#[test]
fn recursive_grep_is_classified() {
    for cmd in [
        "grep -rn foo .",
        "grep -R pattern src/",
        "grep -rni foo .",
        "grep --recursive foo .",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            Some(HeavyKind::RecursiveGrep),
            "must classify as a recursive grep: {cmd}"
        );
    }
}

#[test]
fn name_based_find_is_classified() {
    for cmd in [
        "find . -name '*.rs'",
        "find /root -iname '*.journal'",
        "find . -type f",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            Some(HeavyKind::FindByName),
            "must classify as a name-based find: {cmd}"
        );
    }
}

#[test]
fn recursive_ls_is_classified() {
    for cmd in ["ls -R", "ls --recursive"] {
        assert_eq!(
            classify_heavy(cmd),
            Some(HeavyKind::LsRecursive),
            "must classify as a recursive ls: {cmd}"
        );
    }
}

#[test]
fn absent_fast_search_tools_are_classified() {
    for cmd in [
        "rg foo",
        "fd pattern",
        "fdfind pattern",
        "ag foo",
        "ack foo",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            Some(HeavyKind::MissingFastCli),
            "must classify as a fast CLI that is not installed: {cmd}"
        );
    }
}

#[test]
fn path_prefixed_binary_and_wrappers_are_seen_through() {
    // A path prefix, an env assignment, and the three common wrappers must all
    // resolve to the real command word, or the guard is trivially bypassed.
    for cmd in [
        "/usr/bin/grep -rn x .",
        "sudo grep -rn x .",
        "timeout 30 grep -rn x .",
        "FOO=1 grep -rn x .",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            Some(HeavyKind::RecursiveGrep),
            "must see through the prefix/wrapper to grep: {cmd}"
        );
    }
}

#[test]
fn a_later_segment_is_classified() {
    // `cd /tmp && grep -rn foo .` is exactly as heavy as the grep alone; the
    // walk does not care what preceded it.
    assert_eq!(
        classify_heavy("cd /tmp && grep -rn foo ."),
        Some(HeavyKind::RecursiveGrep)
    );
    assert_eq!(
        classify_heavy("true; find . -name '*.rs'"),
        Some(HeavyKind::FindByName)
    );
}

// ── Classification: MUST NOT classify ────────────────────────────────

#[test]
fn a_grep_reading_stdin_is_never_heavy() {
    // THE critical false-positive guard. `gh pr view 1 | grep foo` is
    // everywhere on this box, including in the very pipelines that feed the
    // agent; refusing it would break the guard's own users.
    for cmd in [
        "gh pr view 1 | grep foo",
        "grep foo",
        "cat app.log | grep -c ERROR",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            None,
            "a non-recursive grep reads stdin or one file: {cmd}"
        );
    }
}

#[test]
fn a_find_the_glob_tool_cannot_express_is_never_heavy() {
    // glob has no mtime/size/owner filter and no way to run an action per hit,
    // so these must pass through untouched — the native alternative does not
    // exist for them.
    for cmd in [
        "find . -mtime -1",
        "find . -name '*.rs' -mtime -7",
        "find . -name '*.tmp' -delete",
        "find . -name '*.rs' -exec wc -l {} ;",
        "find . -size +100M",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            None,
            "not expressible as a glob, must run: {cmd}"
        );
    }
}

#[test]
fn a_depth_bounded_find_is_never_heavy() {
    // `-maxdepth` is the bound this guard exists to supply; a find that already
    // carries a shallow one is a directory listing, not a tree scan.
    for cmd in [
        "find . -maxdepth 1 -type f",
        "find src -maxdepth 2 -name '*.rs'",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            None,
            "already depth-bounded, must run: {cmd}"
        );
    }

    // A depth that reaches the bottom of the tree is the unbounded walk wearing
    // a bound's clothing; only a shallow one is a listing.
    assert_eq!(
        classify_heavy("find . -maxdepth 40 -name '*.rs'"),
        Some(HeavyKind::FindByName),
        "a deep -maxdepth does not bound anything"
    );
}

#[test]
fn ordinary_commands_are_never_heavy() {
    for cmd in [
        "ls -la",
        "grep -c ERROR app.log",
        "cat README.md",
        "git status",
        "echo hello",
    ] {
        assert_eq!(classify_heavy(cmd), None, "must not be refused: {cmd}");
    }
}

#[test]
fn a_quoted_string_is_not_a_command_word() {
    // The grep here is data inside a string literal, not something that runs.
    assert_eq!(classify_heavy("echo 'grep -rn foo .'"), None);
    assert_eq!(classify_heavy("echo \"find . -name '*.rs'\""), None);
}

// ── Stateful: refuse once, then obey ─────────────────────────────────

#[test]
fn first_recursive_grep_is_refused_with_native_hint() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();

    let hint = check_heavy_bash(sid, "grep -rn foo .").expect("first sighting must be refused");
    assert!(
        hint.contains("grep(pattern="),
        "the hint must name the native grep replacement concretely, got: {hint}"
    );
    assert!(
        hint.contains("run_code"),
        "the hint must offer the run_code alternative, got: {hint}"
    );
    assert!(
        hint.contains("repeat this exact command"),
        "the hint must state the escape hatch, got: {hint}"
    );
}

#[test]
fn second_identical_call_is_obeyed() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();

    assert!(check_heavy_bash(sid, "grep -rn foo .").is_some());
    assert!(
        check_heavy_bash(sid, "grep -rn foo .").is_none(),
        "a byte-for-byte repeat must be obeyed, not refused twice"
    );
}

#[test]
fn different_command_sharing_a_prefix_is_not_a_repeat() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();

    assert!(check_heavy_bash(sid, "grep -rn foo .").is_some());
    assert!(
        check_heavy_bash(sid, "grep -rn bar .").is_some(),
        "a different pattern is a different command and gets its own hint"
    );
}

#[test]
fn non_heavy_command_is_never_refused() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();

    assert!(check_heavy_bash(sid, "gh pr view 1 | grep foo").is_none());
    assert!(check_heavy_bash(sid, "gh pr view 1 | grep foo").is_none());
}

#[test]
fn refusal_does_not_pollute_recent_failure_state() {
    // THE regression test for the dead-on-arrival defect. `check_recent_failure`
    // runs EARLIER in execute() and refuses "you already ran this and it
    // failed". If this guard recorded its refusal as a failure, the model's
    // second attempt would be swallowed there and the OBEY path could never
    // run — the feature would look alive and be inert.
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();
    let cmd = "grep -rn foo .";

    assert!(
        check_heavy_bash(sid, cmd).is_some(),
        "guard must refuse first"
    );
    assert!(
        crate::brain::tools::bash::check_recent_failure(sid, cmd).is_none(),
        "the guard must not record a failure — that would swallow the repeat"
    );
}

#[test]
fn ttl_expiry_allows_again() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();
    let cmd = "grep -rn foo .";

    // Seed the entry at "now", then ask again just past the TTL as if the hint
    // were stale. `checked_add` keeps this off the panic path — an
    // `Instant + Duration` overflow panics, and a test must not.
    let now = Instant::now();
    assert!(
        check_heavy_bash_at(sid, cmd, now).is_some(),
        "the seed call is itself a first sighting"
    );

    let past_ttl = now
        .checked_add(HEAVY_BASH_TTL + Duration::from_secs(1))
        .expect("a TTL past now must be representable");
    assert!(
        check_heavy_bash_at(sid, cmd, past_ttl).is_some(),
        "an entry older than the TTL must not count as a repeat"
    );

    // And the fresh entry from that call is a repeat one instant later.
    assert!(
        check_heavy_bash_at(sid, cmd, past_ttl).is_none(),
        "the re-seeded entry must still obey a repeat"
    );
}

#[test]
fn kill_switch_allows_heavy_commands() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();

    // SAFETY: ENV_LOCK serializes the process-global env mutation for the
    // guard's lifetime, and the variable is restored before it is released.
    unsafe { std::env::set_var("OC_BASH_GUARD", "0") };
    let refused = check_heavy_bash(sid, "grep -rn foo .");
    unsafe { std::env::remove_var("OC_BASH_GUARD") };

    assert!(
        refused.is_none(),
        "OC_BASH_GUARD=0 must disable the guard entirely"
    );
}

// ── #1327: the guard refused bounded writes and non-walking flags ────

#[test]
fn a_heredoc_write_is_never_refused_for_its_payload() {
    // The sharpest defect in #1327: the body of a heredoc is TEXT BEING
    // WRITTEN, never a command the shell runs. A bug report ABOUT this guard
    // quotes `grep -rIl`, and refusing it blocked the report's own filing.
    let cmd = concat!(
        "cat > /tmp/report.md <<'EOF'\n",
        "grep -rIl \"usage\" \"$D\" | wc -l\n",
        "find / -name x\n",
        "EOF"
    );
    assert_eq!(
        classify_heavy(cmd),
        None,
        "a heredoc write must not be refused for text it writes: {cmd}"
    );

    // Bash's own quit-runbook pair, the measured case from the issue.
    let cmd = concat!(
        "cat > /tmp/a.md <<'PROSE'\n",
        "grep -rIl \"usage\" \"$D\" | wc -l\n",
        "find / -name x\nPROSE\n"
    );
    assert_eq!(classify_heavy(cmd), None);
}

#[test]
fn a_command_around_a_heredoc_still_classifies() {
    // Blanking bodies must not blind the guard to the command line that opens
    // one — a walk on the same line keeps its verdict.
    let cmd = "grep -rn foo . && cat > /tmp/x.md <<'EOF'\nunrelated body\nEOF";
    assert_eq!(
        classify_heavy(cmd),
        Some(HeavyKind::RecursiveGrep),
        "the command on either side of the heredoc still counts"
    );
}

#[test]
fn a_grep_option_argument_is_not_a_recursive_flag() {
    // `grep -er x FILE` is `-e r`, the pattern "r": a single-file grep with no
    // recursion at all. Matching an `r` ANYWHERE in the cluster refused it.
    for cmd in [
        "grep -er x /tmp/a.txt",
        "grep -fRe pattern /tmp/a.txt",
        "ls -I foo /tmp",
    ] {
        assert_eq!(
            classify_heavy(cmd),
            None,
            "a value-taking option's argument is not a flag: {cmd}"
        );
    }

    // …and the genuine recursive spellings are still caught.
    for cmd in [
        "grep -rn foo .",
        "grep -Re pattern .",
        "grep -Rni foo .",
        "ls -R /tmp",
        "ls -laR /tmp",
        "ls --recursive /tmp",
    ] {
        assert!(
            classify_heavy(cmd).is_some(),
            "the recursive form must still classify: {cmd}"
        );
    }
}

#[test]
fn the_refusal_puts_the_repeat_sentence_first() {
    // The one instruction that needs no new information must be the first
    // paragraph — a lane that stops reading at the wall must already have it.
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();
    let hint = check_heavy_bash(sid, "grep -rn foo .").expect("first sighting refused");

    let repeat_at = hint
        .find("repeat this exact command")
        .expect("the escape hatch must be stated");
    let native_at = hint
        .find("native tool")
        .expect("the native alternative must be stated");
    assert!(
        repeat_at < native_at,
        "the repeat sentence must precede the rewrite-it alternatives, got: {hint}"
    );
    assert!(
        hint.find("Already bounded?").is_some(),
        "the first paragraph must read as permission, not a last resort: {hint}"
    );
}

#[test]
fn the_hint_names_a_file_pattern_free_native_grep() {
    // Fleet `oc-*` tools carry no extension, so a hinted
    // `file_pattern=\"*.rs\"` cannot express the target — the hint has to say
    // that the filter is optional.
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();
    let hint = check_heavy_bash(sid, "grep -rn foo .").expect("first sighting refused");
    assert!(
        hint.contains("file_pattern") && hint.contains("optional"),
        "the hint must say file_pattern is optional: {hint}"
    );
}

/// NEGATIVE CONTROL for #1327. The fix must not cost the guard its job: a
/// genuinely unbounded walk over the tree is STILL refused, first sighting.
#[test]
fn an_unbounded_walk_is_still_refused() {
    let _guard = lock();
    clear_heavy_bash_state();
    let sid = Uuid::new_v4();

    for cmd in [
        "find /root -name '*.journal'",
        "grep -r foo /etc",
        "grep -rn foo .",
        "ls -R /root",
        "find $D -name 'oc-*'",
    ] {
        clear_heavy_bash_state();
        assert!(
            check_heavy_bash(sid, cmd).is_some(),
            "an unbounded walk must still be refused: {cmd}"
        );
        assert!(
            classify_heavy(cmd).is_some(),
            "and classify_heavy must still say so: {cmd}"
        );
    }

    // And a bounded / depth-bounded compound is NOT refused, which is the
    // shape the issue reported: the grep leg fired, the -maxdepth leg did not.
    clear_heavy_bash_state();
    assert_eq!(
        classify_heavy("find \"$D\" -maxdepth 2 -type f -name 'oc-*' | wc -l"),
        None,
        "a shallow -maxdepth find leg is bounded by construction"
    );
}
