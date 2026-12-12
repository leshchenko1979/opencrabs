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

// ── #1229: a single segment is a HEAD, and ssh/docker option pairs are preamble ──
//
// Two faults, one row. R1 (`shorten_segment`) keeps the first two words and the
// last one, which is right for `rsync src/ host:/backups/` — the last argument
// there is the payload. A one-segment command is the opposite shape: the head is
// the informative half and the tail is whatever the script ended on, so the same
// rung rendered `docker exec … -20` and `ssh apps … -5`: two noise tokens with
// the whole invocation deleted.
//
// And the head itself was not the command: `ssh -o Key=Value` and
// `docker exec -e VAR=val` put an option PAIR in front of the host / container
// name, so the label read `ssh -o` and `docker exec` and never named the target.

/// The measured shape, scaled to the reported byte count: a docker exec whose
/// payload is a one-liner and whose tail is pipeline noise. R1 turned this into
/// `docker exec … 2h` — two noise tokens with the container, the payload and the
/// flag all deleted.
const FLOW_1229_DOCKER_EXEC: &str = "docker exec -i -e OC_PROFILE=ops ai-antispam-ai-antispam-1 python3 -c 'import json,os,sys,collections; d=json.load(sys.stdin); c=collections.Counter(x[\"kind\"] for x in d); print(c.most_common(5), sys.argv[1], os.getpid(), len(d), sorted(d), sum(d.values()), max(d), min(d))' -- --since 2h | tail -20";

/// The same call one hop out, through ssh. R1 turned this into `ssh apps … -5`.
const FLOW_1229_SSH_WRAP: &str = "ssh apps 'docker exec -i ai-antispam-ai-antispam-1 python3 -c \"import json,os,sys,collections; d=json.load(sys.stdin); c=collections.Counter(x[1] for x in d); print(c.most_common(10), sys.argv[1], len(d), sorted(d), sum(d.values()), max(d), min(d))\" --since 2h | tail -5'";

#[test]
fn a_single_segment_over_the_cap_keeps_its_head_not_its_tail() {
    // The defect in one assertion: R1's `head … tail` shape names neither the
    // target nor the work, and its tail (`-20`) is pipeline noise.
    assert!(
        FLOW_1229_DOCKER_EXEC.len() > BASH_LABEL_CAP,
        "fixture must reach the cap ladder: {} bytes",
        FLOW_1229_DOCKER_EXEC.len()
    );
    let out = bash_flow_label(FLOW_1229_DOCKER_EXEC, BASH_LABEL_CAP);
    assert!(
        out.starts_with("docker exec ai-antispam-ai-antispam-1"),
        "a single segment must be read from its head, got: {out:?}"
    );
    assert!(
        out.contains("python3 -c"),
        "the head must reach the payload's command word, got: {out:?}"
    );
    assert!(
        !out.contains(" … 2h"),
        "the pipeline tail must not be what the row points at, got: {out:?}"
    );
    assert!(
        !out.contains("tail -20"),
        "delivery plumbing is not the work, got: {out:?}"
    );
}

#[test]
fn a_single_segment_ssh_wrap_over_the_cap_keeps_its_host_and_payload() {
    // The second measured shape: the same call one hop out. R1 emitted
    // `ssh apps … -5`, which names neither the host's work nor the container.
    assert!(
        FLOW_1229_SSH_WRAP.len() > BASH_LABEL_CAP,
        "fixture must reach the cap ladder: {} bytes",
        FLOW_1229_SSH_WRAP.len()
    );
    let out = bash_flow_label(FLOW_1229_SSH_WRAP, BASH_LABEL_CAP);
    assert!(
        out.starts_with("ssh apps"),
        "the host must lead the row, got: {out:?}"
    );
    assert!(
        out.contains("ai-antispam-ai-antispam-1"),
        "the container must survive the cut, got: {out:?}"
    );
    assert!(
        !out.contains(" … -5"),
        "the pipeline tail must not be what the row points at, got: {out:?}"
    );
    assert!(out.len() <= BASH_LABEL_CAP, "over the cap: {out:?}");
}

#[test]
fn a_multi_segment_command_keeps_leading_statements_whole() {
    // #1240: R1 shortens EVERY segment, and for a script the middle of a
    // statement is the statement. R2 built from R0 keeps leading statements
    // readable and counts the rest, so the row still names the work.
    let out = bash_flow_label(
        "cd /tmp/af-flowlabel && git add src/utils/command_label.rs src/utils/tool_context.rs src/tests/command_label_test.rs && git commit -m \"feat(telegram): name the work in bash flow rows via a cap ladder (#1135)\" && git push origin fix/flow-bash-label 2>&1 | tail -5 && git log --oneline -1; echo \"RC=$?\"",
        BASH_LABEL_CAP,
    );
    assert!(
        out.contains("git add src/utils/command_label.rs"),
        "a leading statement must survive WHOLE, got: {out:?}"
    );
    assert!(
        out.contains("more"),
        "the dropped statements must be counted, got: {out:?}"
    );
    assert!(
        !out.contains(" … "),
        "no statement may be shortened once a whole-statement rung fits, got: {out:?}"
    );
    assert!(out.len() <= BASH_LABEL_CAP, "over the cap: {out:?}");
}

/// The command from the report (#1240): ten statements, cap 240.
///
/// The shas are FULL-LENGTH on purpose. The first cut of this fixture used the
/// 9-char abbreviations from the conversation and measured 207 B — under the cap,
/// so `bash_flow_label` returned R0 verbatim and the test passed without ever
/// reaching the rung it exists to exercise. The reported command carried 40-char
/// shas (that is where its ~250 B came from); at 303 B it descends to R2 and the
/// assertions below actually bite.
const FLOW_1240_TEN: &str = "for s in 7095254291234567890abcdef1234567890abcdef 98608ae6b1234567890abcdef1234567890abcdef; do printf '#%s: ' \"$s\"; git merge-base --is-ancestor \"$s\" 16eb0abc01234567890abcdef1234567890abcdef; done; echo; git log --oneline -1 98608ae6b; git log --oneline -1 709525429; echo; ssh mac 'cd ~ && git pull'";

#[test]
fn a_long_script_row_never_guts_every_statement() {
    // The reported row was ten fragments — `git merge-base … 16eb0abc0`,
    // `git log … 709525429` — each with its middle deleted, so the row named
    // none of the work. The invocation is what identifies the statement.
    assert!(
        FLOW_1240_TEN.len() > BASH_LABEL_CAP,
        "fixture must reach the cap ladder: {} bytes",
        FLOW_1240_TEN.len()
    );
    let out = bash_flow_label(FLOW_1240_TEN, BASH_LABEL_CAP);
    assert!(
        !out.contains("git merge-base … "),
        "the statement's argument must not be deleted, got: {out:?}"
    );
    assert!(
        !out.contains("git log … "),
        "the statement's argument must not be deleted, got: {out:?}"
    );
    // Whatever survives must be a WHOLE statement, and the rest counted.
    assert!(
        out.contains("more"),
        "dropped statements must be counted, got: {out:?}"
    );
    assert!(out.len() <= BASH_LABEL_CAP, "over the cap: {out:?}");
}

#[test]
fn an_ssh_option_wall_leaves_the_host_in_the_head() {
    // `-o ConnectTimeout=10 -o BatchMode=yes` is preamble exactly like `timeout
    // 120`: it says how the call was made. Left in, the row read `ssh -o` and
    // the host never appeared.
    let out = bash_flow_label(
        "ssh -o ConnectTimeout=10 -o BatchMode=yes mac 'cd /root/vds-servers && git pull --ff-only && git log --oneline -1'",
        BASH_LABEL_CAP,
    );
    assert!(
        out.starts_with("ssh mac"),
        "the host must follow the verb, got: {out:?}"
    );
    assert!(
        !out.contains("-o "),
        "the option wall must be stripped, got: {out:?}"
    );
}

#[test]
fn a_docker_exec_option_wall_leaves_the_container_in_the_head() {
    // Measured in the issue: dropping `-e`/`--env` pairs takes the 257 B case to
    // 187 B and the container name surfaces in the head-truncated label.
    let out = bash_flow_label("docker exec -i -e FOO=bar container cmd", BASH_LABEL_CAP);
    assert_eq!(
        out, "docker exec container cmd",
        "the container must follow the subcommand, got: {out:?}"
    );
    // Long and short spellings, and the clustered `-it`, are the same class.
    for cmd in [
        "docker exec --env FOO=bar --volume /a:/b --name web container cmd",
        "docker exec -it -u root container sh -c 'ls'",
        "docker run --rm -d --name web nginx:latest",
        "docker logs --tail 20 -f ai-antispam-1",
    ] {
        let out = bash_flow_label(cmd, BASH_LABEL_CAP);
        assert!(
            out.contains("container") || out.contains("nginx") || out.contains("ai-antispam-1"),
            "the container must survive {cmd:?}: {out:?}"
        );
        assert!(
            !out.contains("-e ") && !out.contains("--name ") && !out.contains("--tail "),
            "the option pair survived {cmd:?}: {out:?}"
        );
    }
}

#[test]
fn an_ssh_segment_is_not_stripped_past_its_host() {
    // Only the RUN of leading options goes; the walk stops at the first
    // non-flag token because that token is the host.
    let out = bash_flow_label("ssh mac 'git pull'", BASH_LABEL_CAP);
    assert_eq!(out, "ssh mac 'git pull'");
    // A flag AFTER the host is the remote command's, not ssh's.
    assert_eq!(
        bash_flow_label("ssh mac ls -la -o x", BASH_LABEL_CAP),
        "ssh mac ls -la -o x"
    );
}

#[test]
fn an_option_only_segment_is_returned_unchanged() {
    // A row must never render blank. Nothing but the verb and its options means
    // there is nothing to point at, so the segment is kept whole.
    for cmd in [
        "ssh -o",
        "docker exec -e FOO=bar",
        "docker exec -i",
        "docker exec",
        "ssh --help",
    ] {
        let out = bash_flow_label(cmd, BASH_LABEL_CAP);
        assert_eq!(out, cmd, "an option-only command must stay whole: {out:?}");
        assert!(!out.is_empty(), "the row rendered blank for {cmd:?}");
    }
}

#[test]
fn an_option_value_with_spaces_is_never_cut_through() {
    // The same guard `env A="two words" cmd` carries: a value the whitespace
    // split cannot see whole is left alone rather than half-consumed.
    for cmd in [
        "docker exec -e 'A=two words' container cmd",
        "ssh -o 'ProxyCommand=ssh -W %h:%p bastion' mac 'ls'",
    ] {
        let out = bash_flow_label(cmd, BASH_LABEL_CAP);
        assert!(
            out.contains("two words") || out.contains("%h:%p"),
            "a quoted value must survive whole for {cmd:?}: {out:?}"
        );
    }
}

#[test]
fn the_timeout_strip_still_precedes_the_option_strip() {
    // #1201's wrapper and #1229's option pairs are two strips in sequence, and
    // both must run: `timeout 120 ssh host` needs the wrapper gone BEFORE the
    // option walk can see `ssh` as the verb.
    let out = bash_flow_label("timeout 120 ssh host 'x'", BASH_LABEL_CAP);
    assert_eq!(
        out, "ssh host 'x'",
        "the wrapper must be stripped, then the host kept: {out:?}"
    );
    let out = bash_flow_label("timeout 120 ssh -o BatchMode=yes host 'x'", BASH_LABEL_CAP);
    assert_eq!(
        out, "ssh host 'x'",
        "both strips must compose in one segment: {out:?}"
    );
}

#[test]
fn the_option_strip_does_not_change_the_status_source() {
    // #488 reads the redacted command verbatim, so this display-only strip must
    // not reach that path — the same guard #1201's wrapper strip carries.
    let cmd = "ssh -o ConnectTimeout=10 -o BatchMode=yes mac 'cd /root/vds-servers && git pull --ff-only'";
    let input = serde_json::json!({ "command": cmd });
    let raw = crate::utils::tool_status_source("bash", &input);
    for part in [
        "ssh -o ConnectTimeout=10",
        "-o BatchMode=yes",
        "mac 'cd /root/vds-servers",
    ] {
        assert!(
            raw.contains(part),
            "the status source must keep {part:?} verbatim, got: {raw:?}"
        );
    }
}

#[test]
fn a_single_segment_label_is_a_true_prefix_of_the_command() {
    // The property that separates this rung from R1: every word the label shows
    // is the command's own, in the command's own order. R1's `head … tail` splices
    // the first two words onto the last one, so its tail is a word from the END;
    // here the cut is honest, and a label that had to drop words says so with the
    // marker.
    let out = bash_flow_label(FLOW_1229_DOCKER_EXEC, BASH_LABEL_CAP);
    let shown = out.trim_end_matches('…').trim_end();
    let words: Vec<&str> = shown.split_whitespace().collect();
    assert!(
        words.len() >= 3,
        "the head must carry more than a verb, got: {out:?}"
    );
    // The words must appear in the command, in this order (the option pairs the
    // preamble strip removed are skipped over, everything shown is the
    // command's own).
    let mut rest = FLOW_1229_DOCKER_EXEC;
    for w in &words {
        match rest.find(w) {
            Some(i) => rest = &rest[i + w.len()..],
            None => panic!("label word {w:?} is not in the command, in order: {out:?}"),
        }
    }
    assert!(
        !out.contains(" … "),
        "a single segment must not splice a head onto a tail, got: {out:?}"
    );
    assert!(
        out.ends_with('…'),
        "a head that had to cut must mark the cut, got: {out:?}"
    );
    // And a single segment that FITS is returned whole, with no marker to
    // suggest words were dropped when none were.
    let short = bash_flow_label("docker exec -i -e FOO=bar container cmd", BASH_LABEL_CAP);
    assert!(
        !short.ends_with('…'),
        "a label that fits must not be marked as cut, got: {short:?}"
    );
}

/// The shape #1229's discriminator missed: a wrapped invocation that is ONE
/// STATEMENT AMONG SEVERAL (#1230).
///
/// `bash_flow_label` chose the head bias with `r0.len() == 1`, so adding a
/// second statement routed every wrapped segment back through
/// `shorten_segment`'s tail bias. A four-statement probe rendered as
/// `echo "=== … >240B; ssh mac … -1; docker exec … print(sorted(d)[:5])` —
/// each statement collapsed independently, the same defect wearing a different
/// command shape.
const FLOW_1230_MULTI: &str = "echo \"=== OVER 240B: where R1 collapses ===\"; ssh mac 'cd /root/vds-servers && git log --oneline -1 && git status --short | head -3' ; echo \"=== single-segment ===\"; docker exec -i ai-antispam-ai-antispam-1 python3 -c 'import json,os,sys; d=json.load(sys.stdin); print(sorted(d)[:5], len(d), sum(d.values()))' | tail -5";

#[test]
fn a_wrapped_statement_inside_a_multi_segment_command_keeps_its_head() {
    assert!(
        FLOW_1230_MULTI.len() > BASH_LABEL_CAP,
        "fixture must reach the cap ladder: {} bytes",
        FLOW_1230_MULTI.len()
    );
    let out = bash_flow_label(FLOW_1230_MULTI, BASH_LABEL_CAP);
    // The ssh statement must name its host, not end on a pipeline fragment.
    assert!(
        out.contains("ssh mac"),
        "the wrapped ssh statement must keep its host, got: {out:?}"
    );
    assert!(
        !out.contains("ssh mac … -1") && !out.contains("ssh mac … -3"),
        "the wrapped statement must not be read from its tail, got: {out:?}"
    );
    // And the docker statement must name its container, not its payload's tail.
    assert!(
        !out.contains(" … print(sorted(d)[:5])"),
        "the wrapped statement must not point at its payload's tail, got: {out:?}"
    );
    assert!(out.len() <= BASH_LABEL_CAP, "over the cap: {out:?}");
}

#[test]
fn a_positional_multi_segment_command_keeps_the_tail_bias() {
    // The rung that is RIGHT for `rsync src/ host:/dst` must not become
    // collateral damage: the last argument is the identifying one there.
    let out = shorten_segment(
        "rsync -av --delete --exclude node_modules --exclude target src/ host:/backups/",
    );
    assert!(
        out.ends_with("/backups/"),
        "a positional invocation must still point at its last argument, got: {out:?}"
    );
    assert!(
        out.starts_with("rsync -av"),
        "its head must still be the verb and first flag, got: {out:?}"
    );
}

#[test]
fn the_wrapper_predicate_names_the_shapes_that_lead_with_a_target() {
    // Every arm of `is_wrapped_invocation`, exercised through the public labeler
    // so the predicate is not merely asserted in isolation: each of these heads
    // must survive an over-cap command.
    for command in [
        "ssh mac 'cd /root/vds-servers && git log --oneline -1 && git status --short && git diff --stat HEAD~3 | tail -20 && echo done-here && systemctl is-active opencrabs-ops opencrabs-family && uptime && free -m | head -3 && df -h / | tail -1 && echo end'",
        "docker exec -i ai-antispam-ai-antispam-1 python3 -c 'import json,sys,os; d=json.load(sys.stdin); print(sorted(d)[:5], len(d), sum(d.values()), max(d), min(d), os.environ.get(1), os.getcwd(), os.listdir(2), sorted(d.items())[:3], os.getpid())'",
        "bash -c 'cd /root/vds-servers && git log --oneline -1 && git status --short && git diff --stat HEAD~3 && echo finished-now && systemctl is-active opencrabs-ops && uptime && free -m | head -3 && df -h / | tail -1 && echo all-done && hostname'",
    ] {
        assert!(
            command.len() > BASH_LABEL_CAP,
            "fixture must reach the cap ladder: {} bytes in {command:?}",
            command.len()
        );
        let out = bash_flow_label(command, BASH_LABEL_CAP);
        let head = command
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            out.starts_with(&head),
            "the head {head:?} must lead the row, got: {out:?}"
        );
        assert!(out.len() <= BASH_LABEL_CAP, "over the cap: {out:?}");
    }
}

#[test]
fn a_wrapped_statement_is_marked_only_when_words_were_dropped() {
    // `always_mark == false` on this rung: a label showing every word must not
    // claim a cut, or the marker stops meaning anything.
    let short = bash_flow_label("ssh mac uptime", BASH_LABEL_CAP);
    assert_eq!(
        short, "ssh mac uptime",
        "a label that fits is returned whole"
    );
    assert!(
        !short.ends_with('…'),
        "a label that fits must not be marked as cut, got: {short:?}"
    );
}

// ── #1232: the head cut must not drop the payload's last word ───────────────

/// The row from the report: a wrapped ssh payload ending `-----"'`.
///
/// The tail loop discarded any word holding no alphanumeric, and a payload's
/// final word is routinely closing dashes plus the quotes that closed it — so
/// real content went with the syntax, and the row ended mid-payload with no
/// marker because the trimmed length was what the marker test compared against.
const FLOW_1232_TAIL: &str = "ssh mac 'cd ~ && git log --oneline -1 && echo \"----- second leg -----\" && ls -la | head -3 && echo \"----- third leg -----\"'";

#[test]
fn a_head_cut_keeps_the_payloads_last_word_minus_its_quotes() {
    let out = bash_flow_label(FLOW_1232_TAIL, BASH_LABEL_CAP);
    assert!(
        out.contains("third leg"),
        "the payload's last words must survive the cut, got: {out:?}"
    );
    assert!(
        out.ends_with("-----") || out.ends_with('…'),
        "the closing dashes are content, not syntax, so the label ends on them \
         or on a marker — never on a bare quote: {out:?}"
    );
    assert!(
        !out.ends_with('\'') && !out.ends_with('"'),
        "a label must never end on the quote that closed the payload: {out:?}"
    );
}

#[test]
fn a_head_cut_that_drops_nothing_carries_no_marker() {
    // This payload fits the 160-byte head budget whole, so nothing is cut and
    // the marker would be a lie.
    let out = bash_flow_label(FLOW_1232_TAIL, BASH_LABEL_CAP);
    assert!(
        !out.ends_with('…'),
        "nothing was dropped, so nothing may be marked: {out:?}"
    );
}

#[test]
fn a_bare_quote_tail_is_still_dropped() {
    // The #1201 case the loop exists for: a segment whose last word is nothing
    // but the closing quote. That word goes, and the label ends on content.
    let out = shorten_segment("timeout 120 ssh host run-the-thing '");
    assert!(
        !out.ends_with('\'') && !out.ends_with('"'),
        "a bare closing quote must not end the label: {out:?}"
    );
    assert!(
        tail_token(&out).chars().any(char::is_alphanumeric),
        "the label must end on something that names work: {out:?}"
    );
}

// ── #1232: R0 is where the row FINISHES, so the trim must reach it too ──────
//
// The rung that fixed #1201 lives inside `head_truncate_with`, which only runs
// when a label has to be CUT. The reported command fits the 240-byte cap whole
// (one 123-byte segment), so no rung below R0 ever ran and the closing `'` that
// ended the payload argument was rendered into the row verbatim — the exact
// shape the issue complains about, on the one path the fix did not cover.
//
// The rule, and why it is not a blanket trim: inside a WRAPPED invocation the
// trailing quote is the closer of the payload argument, not part of it. But
// `-50'` and `pull'` are real argument text wearing a closer, and `echo "hi"`
// legitimately ends on `"` — that quote is content. So a tail is trimmed only
// when, with its quotes off, what remains is non-empty and carries no letter or
// digit: `-----"'` is punctuation wearing syntax, and the punctuation is what
// the row must end on.

/// The reported row, past the point where the payload's own closing dashes sit.
const FLOW_1232_WRAPPED_TAIL: &str = "ssh mac 'cd ~ && git log --oneline -1 && echo \"----- second leg -----\" && ls -la | head -3 && echo \"----- third leg -----\"'";

#[test]
fn a_wrapped_payload_tail_renders_its_dashes_not_the_quote_that_closed_it() {
    // The acceptance line in one assertion pair: the dashes are CONTENT, the
    // quotes are SYNTAX. The row ends on the former with the latter removed.
    let out = bash_flow_label(FLOW_1232_WRAPPED_TAIL, BASH_LABEL_CAP);
    assert!(
        out.ends_with("-----"),
        "the payload's closing dashes must be what the row ends on, got: {out:?}"
    );
    assert!(
        !out.ends_with('\'') && !out.ends_with('"'),
        "the quote that closed the payload is syntax and must not end the row: {out:?}"
    );
    // Nothing was cut to achieve this — the trim removes three bytes of syntax,
    // it does not drop a word — so the marker would still be a lie.
    assert!(
        !out.ends_with('…'),
        "no words were dropped, so nothing may be marked: {out:?}"
    );
    assert!(
        out.contains("third leg"),
        "the payload's last words must still be there, got: {out:?}"
    );
}

#[test]
fn a_wrapped_tail_trim_keeps_an_argument_that_names_something() {
    // The guard that keeps this from being a blanket trim. Each tail here is a
    // real argument (or a bracket / redirect that is part of one) whose closing
    // quote is the only syntax on it — the argument stays exactly as written.
    for (cmd, want) in [
        // A quoted payload whose last word is ordinary text.
        ("ssh mac 'git pull'", "ssh mac 'git pull'"),
        // Punctuation, but carrying digits: `-50` is a real argument.
        (
            "ssh mac 'docker logs --since 2h --tail -50'",
            "ssh mac 'docker logs --since 2h --tail -50'",
        ),
        // A redirect is part of the argument, never something to cut.
        ("ssh mac 'ls 2>&1'", "ssh mac 'ls 2>&1'"),
        // `)` and `]` are argument text, which is why the trim only knows quotes.
        (
            "python3 -c 'print(sys.argv)'",
            "python3 -c 'print(sys.argv)'",
        ),
    ] {
        assert_eq!(
            bash_flow_label(cmd, BASH_LABEL_CAP),
            want,
            "a wrapped tail that names something must be left whole: {cmd:?}"
        );
    }
}

#[test]
fn a_tail_quote_is_never_trimmed_outside_a_wrapped_invocation() {
    // `echo "hi"` ends on a `"` that IS the content. Only a wrapped invocation's
    // trailing quote is the closer of a payload argument, so the trim is gated
    // on that shape and every one of these comes back byte-identical.
    for cmd in [
        "echo \"hi\"",
        "grep -n \"----- done -----\" src/lib.rs",
        "printf '%s\\n' \"-----\"",
        // A payload tail on a NON-wrapped verb: the quotes are still the
        // caller's syntax, but the rule is keyed on the invocation shape, so
        // this rung leaves it alone rather than guessing.
        "cat \"-----\"",
    ] {
        assert_eq!(
            bash_flow_label(cmd, BASH_LABEL_CAP),
            cmd,
            "a non-wrapped segment must keep its trailing quote: {cmd:?}"
        );
    }
    // And mid-label quotes are never touched, at any rung.
    assert_eq!(
        bash_flow_label("echo \"a; b\"", BASH_LABEL_CAP),
        "echo \"a; b\"",
        "a quote inside the label is data and must survive"
    );
}

#[test]
fn a_wrapped_tail_that_is_nothing_but_quotes_never_renders_blank() {
    // Trimming must never empty a segment: a blank row reads as broken. These
    // tails are all syntax, so they are returned unchanged.
    for cmd in ["ssh '", "ssh mac ''", "ssh mac '''", "docker exec c '"] {
        let out = bash_flow_label(cmd, BASH_LABEL_CAP);
        assert!(
            !out.trim().is_empty(),
            "a quote-only tail must not render a blank row: {cmd:?}"
        );
    }
}

#[test]
fn a_wrapped_label_that_drops_words_still_carries_the_marker() {
    // The other half of the acceptance list: when the head cut really does drop
    // words, the marker has to be there. This payload is 262 bytes — over the
    // cap — so R0 cannot answer and the wrapped rung cuts it.
    let cmd = "ssh mac 'cd ~ && git log --oneline -1 && echo \"----- second leg -----\" && ls -la | head -3 && echo \"----- third leg -----\" && systemctl is-active opencrabs-ops opencrabs-family && uptime && free -m | head -3 && df -h / | tail -1 && echo \"----- fourth leg -----\"'";
    assert!(
        cmd.len() > BASH_LABEL_CAP,
        "fixture must reach the cap ladder: {} bytes",
        cmd.len()
    );
    let out = bash_flow_label(cmd, BASH_LABEL_CAP);
    assert!(
        out.ends_with('…'),
        "words were dropped, so the cut must be marked: {out:?}"
    );
    assert!(
        !out.ends_with('\'') && !out.ends_with('"'),
        "the marker must be the last glyph, not a stray quote: {out:?}"
    );
    assert!(out.len() <= BASH_LABEL_CAP, "over the cap: {out:?}");
}

#[test]
fn the_wrapped_tail_trim_never_ends_the_row_on_a_quote_at_any_cap() {
    // The property the issue is really about, swept across every rung: for the
    // reported command, NO cap in the plausible range may produce a row ending
    // on the quote that closed the payload.
    for cap in [40usize, 60, 80, 100, 120, 160, 200, BASH_LABEL_CAP] {
        let out = bash_flow_label(FLOW_1232_WRAPPED_TAIL, cap);
        assert!(
            !out.is_empty(),
            "cap {cap}: the ladder must never return an empty label"
        );
        assert!(
            !out.ends_with('\'') && !out.ends_with('"'),
            "cap {cap}: the row ends on the payload's closing quote: {out:?}"
        );
        assert!(
            out.len() <= cap,
            "cap {cap}: label is {} bytes: {out:?}",
            out.len()
        );
    }
}

#[test]
fn the_wrapped_tail_trim_does_not_change_the_status_source() {
    // #488 reads the redacted command verbatim to find `#` comments, so this
    // display-only trim must not reach that path — the same guard #1201's
    // wrapper strip and #1229's option strip both carry.
    let cmd = "ssh mac 'cd /root/vds-servers && git log --oneline -1 && echo \"----- done -----\"'";
    let input = serde_json::json!({ "command": cmd });
    let raw = crate::utils::tool_status_source("bash", &input);
    assert!(
        raw.ends_with("-----\"'"),
        "the status source must stay verbatim, got: {raw:?}"
    );
    assert_eq!(raw, cmd, "the status source must be the command unchanged");
}
