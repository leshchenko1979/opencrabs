//! Command labels must name the command, not the directory (#790, #791).
//!
//! The indicator on the input border shows one command in 28 characters. Every
//! long command starts by entering the working directory, so a label that keeps
//! the `cd` spends the whole field on the one part that never varies.
//!
//! The second failure is worse than truncation: a multi-line command reaching a
//! single-line renderer loses its newlines, and the tail of one line touches
//! the head of the next to form a token that was never typed.
//!
//! Fixtures use a synthetic home path and carry no user identifiers.

use crate::utils::command_label::{
    BASH_LABEL_CAP, bash_flow_label, command_label, shorten_segment,
};

/// The observed shape: enter the directory, then run the real work, separated
/// by a newline rather than `&&`.
const MULTILINE: &str = "cd /Users/dev/srv/rs/opencrabs\necho \"=== --lib (default features) ===\"";

#[test]
fn a_leading_cd_is_dropped() {
    assert_eq!(
        command_label("cd /Users/dev/srv/rs/opencrabs && cargo test -- --list"),
        "cargo test -- --list"
    );
}

#[test]
fn a_newline_separated_cd_is_dropped_too() {
    // The actual bug: `rsplit("&&")` found no separator, so the whole string
    // survived and the label began at `cd `.
    assert_eq!(
        command_label("cd /Users/dev/srv/rs/opencrabs\ncargo test -- --list"),
        "cargo test -- --list"
    );
}

#[test]
fn the_indicator_width_now_shows_the_command() {
    // The regression as the user sees it: at the border's 28 characters the
    // label must have started saying something.
    let label: String = command_label(MULTILINE).chars().take(28).collect();
    assert!(
        label.starts_with("echo"),
        "28 chars of label must name the command, got: {label:?}"
    );
}

#[test]
fn lines_never_fuse_across_a_break() {
    // `opencrabs` + `echo` -> `opencrabsecho` was the reported nonsense token.
    let label = command_label(MULTILINE);
    assert!(
        !label.contains("opencrabsecho"),
        "line break lost, tokens fused: {label:?}"
    );
}

#[test]
fn every_segment_survives() {
    // `rsplit(...).next()` kept only the LAST segment, silently dropping real
    // work from the label.
    assert_eq!(
        command_label("cd /srv/app && cargo build && cargo test"),
        "cargo build; cargo test"
    );
}

#[test]
fn a_trailing_cd_is_kept() {
    // Only LEADING directory changes are noise. One at the end is doing
    // something and dropping it would misdescribe the command.
    assert_eq!(
        command_label("cd /srv/app && make && cd /srv/other"),
        "make; cd /srv/other"
    );
}

#[test]
fn a_separator_inside_quotes_is_not_a_separator() {
    // A naive split would cut this in half and invent a segment.
    assert_eq!(
        command_label("cd /srv/app && echo \"one; two && three\""),
        "echo \"one; two && three\""
    );
}

#[test]
fn a_command_that_is_only_cd_still_renders() {
    // Stripping everything would leave an empty field, which reads as broken.
    assert_eq!(command_label("cd /srv/app"), "cd /srv/app");
}

#[test]
fn whitespace_runs_collapse() {
    // Commands formatted across columns must read as one line.
    assert_eq!(
        command_label("cd /srv/app &&   cargo    test   --all-features"),
        "cargo test --all-features"
    );
}

#[test]
fn an_empty_command_is_empty() {
    // Callers supply their own placeholder rather than getting a fake one.
    assert_eq!(command_label(""), "");
    assert_eq!(command_label("   \n  "), "");
}

#[test]
fn a_plain_command_is_untouched() {
    assert_eq!(
        command_label("cargo clippy --all-features"),
        "cargo clippy --all-features"
    );
}

#[test]
fn semicolon_separated_leading_cd_is_dropped() {
    assert_eq!(command_label("cd /srv/app; cargo test"), "cargo test");
}

/// The `/tasks` regression (#808): the label was `SD=…; SID=…`, i.e. a shell
/// preamble that ate all 60 characters and named no command at all.
#[test]
fn a_leading_assignment_preamble_is_dropped() {
    assert_eq!(
        command_label("SD=/tmp/detached; SID=abc123; grep -c foo out.txt"),
        "grep -c foo out.txt"
    );
    assert_eq!(
        command_label("DB=prod cargo test --lib"),
        // Assigning AND running is one word: dropping it would rename the command.
        "DB=prod cargo test --lib"
    );
}

#[test]
fn a_quoted_assignment_value_is_still_a_preamble() {
    assert_eq!(
        command_label("GREETING=\"two words\" FOO=1; pytest -q"),
        "pytest -q"
    );
}

#[test]
fn an_assignment_that_runs_something_is_kept() {
    // A substitution is work: hiding it describes a different command.
    assert_eq!(
        command_label("STAMP=$(date -u) ; echo hi"),
        "STAMP=$(date -u); echo hi"
    );
    assert_eq!(command_label("X=`whoami`; id"), "X=`whoami`; id");
}

#[test]
fn an_assignment_after_the_command_is_preserved() {
    assert_eq!(command_label("cargo test FOO=bar"), "cargo test FOO=bar");
    assert_eq!(
        command_label("cd /srv && MODE=fast pytest -q"),
        "MODE=fast pytest -q"
    );
}

// ── bash_flow_label: the channel cap ladder (#1135) ──
//
// The flow card used to middle-truncate the RAW command to 80 bytes, and
// `truncate_middle` keeps BOTH ends — so the invariant `cd <path>` survived at
// the head and the pipeline noise `| tail -40` at the tail, while every
// argument that named the work was deleted. The ladder drops the delivery, then
// shortens, then counts, then clips — in that order, re-checking the cap at
// every rung. Length assertions below are `.len()` (BYTES) on purpose: `…` is 3
// bytes and a Cyrillic path is 2 bytes per char, so a char count would let a
// label far over the cap pass.

/// The observed #909 shape: enter a directory, run the real work from an
/// absolute path under the skills tree, then plumbing and an exit echo.
const FLOW_909: &str = "cd /tmp/af-something && ~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools/harvest/oc-prchecks fix/x --wait 2400 2>&1 | tail -40; echo \"RC=$?\"";

#[test]
fn flow_label_names_the_work_and_drops_the_preamble() {
    let out = bash_flow_label(FLOW_909, BASH_LABEL_CAP);
    assert!(
        out.contains("oc-prchecks"),
        "the label must name the tool being run, got: {out:?}"
    );
    assert!(
        out.contains("--wait 2400"),
        "the argument that identifies the call must survive, got: {out:?}"
    );
    assert!(
        !out.contains("cd "),
        "the invariant preamble must not win the row, got: {out:?}"
    );
    assert!(
        !out.contains("tail -40"),
        "delivery plumbing is not the work, got: {out:?}"
    );
    assert!(
        !out.contains("RC="),
        "the exit echo restates the tool result, got: {out:?}"
    );
}

#[test]
fn flow_label_returns_a_short_command_whole() {
    // R0 must not touch what already fits: shortening a readable command would
    // be a regression dressed up as a cap.
    assert_eq!(
        bash_flow_label("cargo test --lib", BASH_LABEL_CAP),
        "cargo test --lib"
    );
}

#[test]
fn flow_label_never_exceeds_the_cap_in_bytes() {
    // The cap is an invariant of every rung, not a final clip applied to one
    // shape — so a table of real commands, each reaching a different rung,
    // must all come back within budget.
    let commands: [String; 10] = [
        // R0 — fits as-is.
        "cargo test --lib".to_string(),
        // R0 — path compression pays for the arguments.
        FLOW_909.to_string(),
        "cd ~/opencrabs && cargo clippy --all-features --all-targets 2>&1 | tail -60".to_string(),
        "~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools/oc-fmt src/utils/command_label.rs src/utils/tool_context.rs".to_string(),
        "~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools/harvest/oc-prchecks fix/flow-bash-label --test-threads 2 --wait 2700".to_string(),
        "cd /tmp/af-flowlabel && cargo fmt --all && cargo clippy --all-features --all-targets 2>&1 | tail -80 && cargo test --all-features --lib 2>&1 | tail -200 && cargo build --release 2>&1 | tail -20; echo \"RC=$?\"".to_string(),
        // R1 — one segment of many arguments, middle dropped.
        "cd /tmp/af-flowlabel && git add src/utils/command_label.rs src/utils/tool_context.rs src/tests/command_label_test.rs && git commit -m \"feat(telegram): name the work in bash flow rows via a cap ladder (#1135)\" && git push origin fix/flow-bash-label 2>&1 | tail -5 && git log --oneline -1; echo \"RC=$?\"".to_string(),
        // R2 — leading segments kept, the rest counted.
        "cd /tmp/af-flowlabel && cargo test --lib module_00 --all-features -- --nocapture && cargo test --lib module_01 --all-features -- --nocapture && cargo test --lib module_02 --all-features -- --nocapture && cargo test --lib module_03 --all-features -- --nocapture && cargo test --lib module_04 --all-features -- --nocapture && cargo test --lib module_05 --all-features -- --nocapture && cargo test --lib module_06 --all-features -- --nocapture && cargo test --lib module_07 --all-features -- --nocapture && cargo test --lib module_08 --all-features -- --nocapture && cargo test --lib module_09 --all-features -- --nocapture".to_string(),
        // R3 — a single token longer than the whole cap.
        "x".repeat(400),
        // Cyrillic: 2 bytes per char, so a char-based budget would pass a
        // label that is twice the cap in bytes.
        "cd /tmp/af-кириллица-очень-длинный-путь-к-рабочей-директории && grep -rn \"привет-мир\" src/ | head -20 && echo \"готово\"".to_string(),
    ];
    for cmd in &commands {
        let out = bash_flow_label(cmd, BASH_LABEL_CAP);
        assert!(
            out.len() <= BASH_LABEL_CAP,
            "label is {} bytes, over the {BASH_LABEL_CAP}-byte cap: {out:?} (from {cmd:?})",
            out.len()
        );
        assert!(!out.is_empty(), "a label must never be empty: {cmd:?}");
    }
}

#[test]
fn flow_label_compresses_known_roots_only() {
    // `/tmp/af-` is a fleet root; `/tmp/after` merely shares its first letters
    // and must survive verbatim — a path the user cannot read back is a
    // different path. The skills tree is the longest prefix, so it wins.
    let out = bash_flow_label(
        "ls -la /tmp/after && ~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools/harvest/oc-prchecks --wait 60",
        BASH_LABEL_CAP,
    );
    assert!(
        out.contains("/tmp/after"),
        "an unrelated path must not be rewritten, got: {out:?}"
    );
    assert!(
        out.contains("T/harvest"),
        "the skills tree must compress to `T`, got: {out:?}"
    );
}

#[test]
fn flow_label_falls_back_to_a_clip_when_one_segment_exceeds_the_cap() {
    // R3: a single segment too long to shorten still has to render, and still
    // inside the cap. It must not come back empty (a blank row reads as broken)
    // and must not come back whole.
    let long = "x".repeat(400);
    let out = bash_flow_label(&long, BASH_LABEL_CAP);
    assert!(!out.is_empty(), "R3 must never return an empty label");
    assert!(
        out.len() <= BASH_LABEL_CAP,
        "R3 returned {} bytes, over the {BASH_LABEL_CAP}-byte cap",
        out.len()
    );
}

#[test]
fn flow_label_clips_a_cyrillic_overflow_by_bytes_not_chars() {
    // 305 bytes / 155 chars: a chars-based budget would see a string under the
    // cap and hand back all 305 bytes. Only a byte budget keeps the row inside
    // it, and `…` (3 bytes) has to be paid for from the same budget.
    let cmd = format!("echo {}", "я".repeat(150));
    assert!(
        cmd.len() > BASH_LABEL_CAP && cmd.chars().count() < BASH_LABEL_CAP,
        "fixture must overflow in bytes but not in chars: {} bytes, {} chars",
        cmd.len(),
        cmd.chars().count()
    );
    let out = bash_flow_label(&cmd, BASH_LABEL_CAP);
    assert!(!out.is_empty(), "R3 must never return an empty label");
    assert!(
        out.len() <= BASH_LABEL_CAP,
        "R3 returned {} bytes for a Cyrillic overflow, over the {BASH_LABEL_CAP}-byte cap",
        out.len()
    );
}

#[test]
fn flow_label_drops_a_header_echo() {
    // The reported shape: the only segment with length left was the narration,
    // so the row read `echo "--- push ---"` and named nothing the call did.
    let cmd = "cd /tmp/x && git push origin main 2>&1 | tail -5 && git log --oneline -1; echo \"--- push ---\"";
    let out = bash_flow_label(cmd, BASH_LABEL_CAP);
    assert!(
        !out.contains("--- push ---"),
        "a header echo must not win the label, got: {out:?}"
    );
    assert!(
        out.contains("git push origin main"),
        "the work must survive the header echo, got: {out:?}"
    );
}

#[test]
fn flow_label_drops_a_named_exit_echo() {
    // `RC_GATE=$?` slipped through the old bare-`RC` residue check, so the
    // spelling that this fleet actually uses was the one that survived.
    for payload in ["RC=$?", "RC_GATE=$?", "exit=$?", "code=$?", "$?"] {
        let cmd = format!("cd /tmp/x && grep -c foo out.txt; echo \"{payload}\"");
        let out = bash_flow_label(&cmd, BASH_LABEL_CAP);
        assert!(
            !out.contains("echo"),
            "exit echo {payload:?} must be dropped, got: {out:?}"
        );
        assert!(
            out.contains("grep -c foo out.txt"),
            "the work must survive {payload:?}, got: {out:?}"
        );
    }
}

#[test]
fn flow_label_keeps_an_echo_that_writes() {
    // Not narration: by the time `strip_plumbing` runs, `/dev/null` suffixes are
    // already gone, so a remaining `>` points at a real file and the echo is a
    // file operation whose target names the work.
    let out = bash_flow_label("cd /tmp/x && echo done > /tmp/stamp.txt", BASH_LABEL_CAP);
    assert!(
        out.contains("stamp.txt"),
        "a redirect target must survive, got: {out:?}"
    );
}

#[test]
fn flow_label_keeps_an_echo_that_substitutes() {
    // `echo "$(cat f)"` can be the only place that value appears.
    let out = bash_flow_label("cd /tmp/x && echo \"$(cat results.txt)\"", BASH_LABEL_CAP);
    assert!(
        out.contains("results.txt"),
        "a command substitution must survive, got: {out:?}"
    );
}

#[test]
fn the_tui_label_still_keeps_a_header_echo() {
    // Deliberate divergence: a TUI row has a wide field and a separator an
    // operator may want; a flow row has one line and needs the work. If these
    // two ever agree here, one of them has drifted.
    assert_eq!(
        command_label("cd /srv && make && echo \"--- build done ---\""),
        "make; echo \"--- build done ---\""
    );
}

#[test]
fn flow_label_of_a_command_that_is_all_plumbing_is_not_empty() {
    // `strip_plumbing` returns `None` for every segment here, so R0 has nothing
    // left and the ladder falls back to the raw segments. An all-plumbing
    // command must still render a row rather than a blank.
    let out = bash_flow_label("true; echo \"RC=$?\"", BASH_LABEL_CAP);
    assert!(
        !out.is_empty(),
        "an all-plumbing command must still render a non-empty label"
    );
    assert!(
        out.len() <= BASH_LABEL_CAP,
        "all-plumbing fallback is {} bytes, over the cap",
        out.len()
    );
}

#[test]
fn status_source_keeps_the_comment_the_hint_cannot() {
    // `tool_status_source` is the `#`-comment extractor's input (#482/#488) and
    // the bash early-return in `tool_context_hint` must not reach it: the hint
    // is capped and shortened, the status source is the redacted command
    // verbatim. A comment on the last line of a long command is the case that
    // distinguishes them — the hint has dropped or mangled it by then.
    let cmd = "cd /tmp/af-flowlabel && cargo fmt --all && cargo clippy --all-features --all-targets 2>&1 | tail -80 && cargo test --all-features --lib 2>&1 | tail -200 && cargo build --release 2>&1 | tail -20\n# --- Step two: commit ---\ngit commit -am fix --no-verify";
    let input = serde_json::json!({ "command": cmd });

    let raw = crate::utils::tool_status_source("bash", &input);
    assert!(
        raw.contains("# --- Step two: commit ---"),
        "the status source must keep the comment verbatim, got: {raw:?}"
    );
    assert!(
        raw.contains("git commit -am fix --no-verify"),
        "the status source must not be shortened, got: {raw:?}"
    );

    // And the display hint really is a different string: capped, and shorter.
    let hint = crate::utils::tool_context_hint("bash", &input);
    assert!(hint.len() <= BASH_LABEL_CAP);
    assert_ne!(
        hint, raw,
        "the hint and the status source must not collapse into one path"
    );
}

// ── #1201: the `timeout` wrapper and a closing quote must not eat the row ──
//
// Two faults, one row. `timeout 120 ssh host '…'` is ONE segment (the wrapper
// shares the segment with the command it wraps), so a `skip_while` over
// segments cannot drop it: `label_segments` needs a per-segment prefix strip.
// And `shorten_segment` took `words.last()` verbatim, which for a quoted
// payload is the closing quote — so R1 emitted `timeout 120 … '`, the wrapper
// plus punctuation with the whole command deleted.

/// The exact shape from the report (2026-12-07): a harness-wrapped ssh call
/// whose payload is quoted, so the segment's last word is the closing quote.
const FLOW_TIMEOUT_SSH: &str =
    "timeout 120 ssh agents-old 'docker logs miidas-manager --since 2h | tail -50'";

/// The last whitespace-separated token of a label, or "" for an empty one.
fn tail_token(label: &str) -> &str {
    label.split_whitespace().next_back().unwrap_or("")
}

#[test]
fn flow_label_drops_a_timeout_wrapper() {
    let out = bash_flow_label(FLOW_TIMEOUT_SSH, BASH_LABEL_CAP);
    assert!(
        !out.starts_with("timeout"),
        "the wrapper must not lead the row, got: {out:?}"
    );
    assert!(
        out.contains("ssh agents-old"),
        "the command under the wrapper must survive, got: {out:?}"
    );
    // The reported tail was a bare quote: `timeout 120 … "'"`.
    assert_ne!(
        tail_token(&out),
        "'",
        "the row must not end on a bare quote, got: {out:?}"
    );
    assert!(
        tail_token(&out).chars().any(char::is_alphanumeric),
        "the tail must be a recognizable token, got: {out:?}"
    );
}

/// The real production path (#1201): `tool_context_hint` is what the flow row
/// renders, and it was the surface the owner saw `timeout 120 … "'"` on. Testing
/// `bash_flow_label` alone would leave the hint's own arm uncovered.
#[test]
fn the_flow_hint_row_names_the_work_not_the_wrapper() {
    let input = serde_json::json!({ "command": FLOW_TIMEOUT_SSH });
    let hint = crate::utils::tool_context_hint("bash", &input);
    assert!(
        !hint.starts_with("timeout"),
        "the row must not open with the harness, got: {hint:?}"
    );
    assert!(
        hint.contains("ssh agents-old"),
        "the row must name the wrapped command, got: {hint:?}"
    );
    // R0 keeps the command verbatim, so its tail may be `-50'` — that is the
    // real argument. What must never appear is a tail that is NOTHING BUT the
    // quote, which is what R1 used to emit.
    assert_ne!(
        tail_token(&hint),
        "'",
        "the row ends on a bare quote: {hint:?}"
    );
    assert_ne!(
        tail_token(&hint),
        "\"",
        "the row ends on a bare quote: {hint:?}"
    );
    assert!(
        tail_token(&hint).chars().any(char::is_alphanumeric),
        "the row's tail must name an argument, got: {hint:?}"
    );
}

#[test]
fn flow_label_r1_keeps_an_alphanumeric_tail_not_the_quote() {
    // Force R1 by capping below the R0 length: this is the rung that produced
    // `timeout 120 … '`. Both faults are exercised at once — the wrapper is
    // gone from the head and the tail is the argument, not the quote.
    let out = bash_flow_label(FLOW_TIMEOUT_SSH, 40);
    assert!(
        out.starts_with("ssh agents-old"),
        "R1 must lead with the wrapped command, got: {out:?}"
    );
    assert!(
        !out.contains("timeout"),
        "the wrapper must be stripped before R1 runs, got: {out:?}"
    );
    assert!(
        !out.ends_with('\'') && !out.ends_with('"'),
        "R1 must not end on a quote, got: {out:?}"
    );
    assert!(
        tail_token(&out).chars().any(char::is_alphanumeric),
        "R1's tail must name an argument, got: {out:?}"
    );
    assert!(out.len() <= 40, "R1 exceeded its cap: {out:?}");
}

#[test]
fn every_wrapper_in_a_run_is_stripped() {
    // `nohup nice -n 5 timeout 90 …` is four words of harness before the work,
    // and each is a wrapper in its own right. Stripping only the outermost one
    // would leave `nice -n 5 …` and still hide the command.
    let out = bash_flow_label(
        "nohup nice -n 5 timeout 90 python3 -c \"print(1)\"",
        BASH_LABEL_CAP,
    );
    assert!(
        out.starts_with("python3"),
        "every wrapper must be stripped, got: {out:?}"
    );
    for wrapper in ["nohup", "nice", "timeout"] {
        assert!(
            !out.contains(wrapper),
            "wrapper {wrapper:?} survived: {out:?}"
        );
    }
}

#[test]
fn a_wrapper_with_flags_and_a_unit_duration_is_stripped() {
    // `-k 5` takes a value, `--signal=TERM` carries it inline, and `5m` is a
    // duration with a unit suffix. A strip that only understood `timeout <n>`
    // would leave all three in the row.
    for cmd in [
        "timeout -k 5 120 cargo test --lib --all-features",
        "timeout --signal=TERM 90s cargo test --lib --all-features",
        "timeout -s KILL 1.5m cargo test --lib --all-features",
        "nice -5 cargo test --lib --all-features",
        "env RUST_LOG=debug RUST_BACKTRACE=1 cargo test --lib --all-features",
    ] {
        let out = command_label(cmd);
        assert!(
            out.starts_with("cargo test"),
            "wrapper survived in {cmd:?}: {out:?}"
        );
    }
}

#[test]
fn a_segment_that_is_only_a_wrapper_still_renders() {
    // Stripping this leaves nothing at all, and a blank row reads as broken.
    // The wrapper is the whole command, so it stays as itself.
    for cmd in ["timeout 120", "nohup", "nice -n 5", "env FOO=1"] {
        let out = bash_flow_label(cmd, BASH_LABEL_CAP);
        assert!(
            !out.is_empty(),
            "a wrapper-only command rendered blank: {cmd:?}"
        );
        let tui = command_label(cmd);
        assert!(!tui.is_empty(), "the TUI label rendered blank: {cmd:?}");
    }
    assert_eq!(
        bash_flow_label("timeout 120", BASH_LABEL_CAP),
        "timeout 120"
    );
}

#[test]
fn a_wrapper_word_inside_the_command_is_not_a_wrapper() {
    // Only a LEADING wrapper is preamble. `cargo test timeout` runs cargo, and
    // `timeout` there is an argument — stripping it would rename the command.
    assert_eq!(command_label("cargo test timeout"), "cargo test timeout");
    assert_eq!(
        command_label("grep -n timeout src/lib.rs"),
        "grep -n timeout src/lib.rs"
    );
    // `timeout` with no duration is not wrapping anything: `timeout --help`
    // asks for help, so nothing may be dropped.
    assert_eq!(command_label("timeout --help"), "timeout --help");
}

#[test]
fn shorten_segment_never_tails_on_punctuation() {
    // The R1 defect in isolation. Every one of these ends in punctuation, and
    // every one has a recognizable word before it, so the tail must be that
    // word rather than the quote.
    // Every case carries MORE THAN THREE words on purpose: `shorten_segment`
    // hands a segment of three words or fewer back whole, which is the right
    // call — nothing was shortened, so nothing was replaced by a quote.
    let cases: [&str; 5] = [
        "timeout 120 ssh agents-old 'docker logs miidas-manager'",
        "bash -c \"cargo test --lib --all-features\"",
        "sh -c 'git log --oneline -1'",
        "python3 -c \"print('done')\" --verbose",
        "docker exec api sh -c \"ls -la /srv\"",
    ];
    for seg in cases {
        let out = shorten_segment(seg);
        assert!(
            !out.ends_with('\'') && !out.ends_with('"'),
            "shorten_segment ended on a quote for {seg:?}: {out:?}"
        );
        assert!(
            tail_token(&out).chars().any(char::is_alphanumeric),
            "shorten_segment's tail names nothing for {seg:?}: {out:?}"
        );
    }
}

#[test]
fn shorten_segment_head_truncates_when_no_word_names_anything() {
    // Nothing after the head carries a letter or a digit, so `head … tail` has
    // no tail to point at. The cut is shown for what it is instead of claiming
    // an argument exists and then showing a quote.
    let out = shorten_segment("foo bar -- | ' )");
    assert!(
        !out.ends_with('\'') && !out.ends_with('"'),
        "a punctuation-only tail must not become the label's end: {out:?}"
    );
    assert!(
        out.ends_with('…'),
        "a head-truncated segment must mark its cut: {out:?}"
    );
}

#[test]
fn shorten_segment_still_keeps_the_head_and_a_duplicate_guard() {
    // The behaviour the rung was built for is unchanged: head words, an
    // ellipsis, the identifying argument.
    assert_eq!(
        shorten_segment("cargo test --lib --all-features --no-fail-fast"),
        "cargo test … --no-fail-fast"
    );
    // A tail that repeats one of the head words would show the same token twice
    // and hide the middle, so the segment is left whole.
    assert_eq!(
        shorten_segment("git push origin git"),
        "git push origin git"
    );
}

#[test]
fn the_timeout_strip_does_not_change_the_status_source() {
    // #488 reads `#` comments out of the redacted command verbatim. The wrapper
    // strip is display-only and must not reach that path.
    let cmd = "timeout 120 ssh agents-old 'docker logs miidas-manager --since 2h' 2>&1\n# --- step two ---\ngit log --oneline -1";
    let input = serde_json::json!({ "command": cmd });
    let raw = crate::utils::tool_status_source("bash", &input);
    assert!(
        raw.contains("timeout 120 ssh agents-old"),
        "the status source must stay verbatim, got: {raw:?}"
    );
    assert!(
        raw.contains("# --- step two ---"),
        "the status source must keep the comment, got: {raw:?}"
    );
}
