//! Leg 1 of #852 — the persisted agent grant and the progress ledger.
//!
//! Two things are proved here, both about SURVIVING A RESTART:
//!
//! 1. A status record carries the three permission flags it was spawned with.
//!    Without that, a resumed agent is rebuilt from whatever the rebuild path
//!    assumes, and a `read_only` child restored writable is indistinguishable
//!    from a normal resume — the #1173 bug class.
//! 2. The progress ledger is an append-only sibling of the status file that
//!    dies with it.
//!
//! Every test sandboxes through [`isolate`] so nothing here can reach the real
//! `~/.opencrabs/tmp/detached`.

use crate::brain::agent::service::work_status::*;
use crate::brain::tools::subagent::ledger::{self, LedgerEntry, LedgerKind};
use crate::brain::tools::subagent::{ResolvedAgent, SubAgentState};
use crate::brain::tools::subagent_host::progress::{DEFAULT_LIMIT, render};
use std::fs;
use std::time::Duration;
use uuid::Uuid;

/// Point the status dir at a per-test directory under the temp dir.
///
/// The tag is per test, not per file: `test_override` is thread-local but the
/// test runner reuses threads, so a shared tag would let one test read the
/// previous one's files.
fn isolate(tag: &str) {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-852-ledger-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    test_override::set(dir.join("detached"));
}

// ---------------------------------------------------------------------------
// The grant
// ---------------------------------------------------------------------------

#[test]
fn a_legacy_record_without_a_grant_reads_as_the_pre_852_behaviour() {
    // The shape every pre-#852 status file has: no `grant` key at all. It must
    // parse, and it must NOT be read as "no permissions" — a zeroed default
    // would say `allow_nested: false` and silently strip nesting from an agent
    // that had it. The fallback is the behaviour it was actually produced
    // under: no read-only flag, no brain, nesting allowed.
    let legacy = r#"{
        "id": "legacy-1",
        "kind": "agent",
        "session_id": "sess-child",
        "parent_session_id": "sess-parent",
        "label": "old worker",
        "task": "do the thing",
        "spawned_at": "2026-01-01T00:00:00Z",
        "state": "Completed"
    }"#;
    let status: WorkStatus = serde_json::from_str(legacy).expect("legacy record must parse");
    assert!(
        status.grant.is_none(),
        "an absent grant must stay absent — it is not invented"
    );
    let grant = status.effective_grant();
    assert!(!grant.read_only, "a legacy record was not read-only");
    assert!(!grant.include_brain, "a legacy record got no brain");
    assert!(
        grant.allow_nested,
        "a legacy record could nest — defaulting this false would strip a \
         permission the agent actually had"
    );
}

#[test]
fn the_grant_round_trips_through_the_status_file() {
    isolate("grant_roundtrip");
    let grant = AgentGrant::new(true, true, false);
    WorkStatus::new_agent(
        "grant-1",
        "restricted",
        "sess-child",
        "read only please",
        Some("sess-parent"),
        Some(&grant),
    )
    .expect("write status");

    let read_back = WorkStatus::read("grant-1").expect("status exists");
    assert_eq!(
        read_back.grant,
        Some(grant),
        "all three flags must survive the write — read_only alone is not the \
         grant (#1195 adds allow_nested, and losing it hands a worker nesting \
         rights it never had)"
    );
    assert_eq!(read_back.effective_grant(), grant);
}

#[test]
fn a_command_record_carries_no_grant() {
    isolate("command_grant");
    let s = WorkStatus::new_command("cmd-1", "sess-1", "ls", "ls -la", CommandPaths::none())
        .expect("write status");
    assert!(
        s.grant.is_none(),
        "commands have no grant — the field describes a sub-agent's permissions"
    );
    // And the absence is not serialised as `null`: a reader must be able to
    // tell "no grant key" from "grant explicitly empty".
    let raw = fs::read_to_string(status_path("cmd-1")).expect("status file");
    assert!(
        !raw.contains("\"grant\""),
        "an absent grant must not be written as a null key: {raw}"
    );
}

// ---------------------------------------------------------------------------
// The ledger
// ---------------------------------------------------------------------------

#[test]
fn the_ledger_is_a_jsonl_sibling_of_the_status_file() {
    isolate("path");
    assert_eq!(
        progress_path("abc").file_name().unwrap().to_str().unwrap(),
        "abc.progress.jsonl",
        "the extension must be jsonl: cleanup_stale sweeps on extension == \
         \"json\", and a ledger swept on its own schedule would outlive or \
         precede the agent it narrates"
    );
    assert_eq!(progress_path("abc").parent(), status_path("abc").parent());
}

#[test]
fn a_newline_in_the_text_cannot_split_one_entry_into_two() {
    // The whole point of sanitising: the ledger is line-oriented, and a raw
    // newline produces a truncated entry followed by a line that is not JSON.
    // A reader skipping malformed lines would lose the rest of the message
    // with nothing to show for it.
    isolate("newline");
    ledger::append(
        "nl-1",
        &LedgerEntry::new(LedgerKind::Note, "first line\nsecond line\r\n\tthird"),
    );

    let raw = fs::read_to_string(progress_path("nl-1")).expect("ledger written");
    assert_eq!(
        raw.lines().count(),
        1,
        "one entry is one line, whatever the text contains: {raw}"
    );
    let entries = ledger::read("nl-1", 10);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].text, "first line second line   third",
        "newlines and tabs become spaces, and the text is trimmed"
    );
}

#[test]
fn overlong_text_is_truncated_rather_than_dropped() {
    isolate("truncate");
    let long = "x".repeat(1000);
    ledger::append("tr-1", &LedgerEntry::new(LedgerKind::Note, long));

    let entries = ledger::read("tr-1", 10);
    assert_eq!(entries.len(), 1, "a long entry is still one entry");
    assert!(
        entries[0].text.chars().count() <= 401,
        "capped at 400 chars plus the ellipsis, got {}",
        entries[0].text.chars().count()
    );
    assert!(
        entries[0].text.ends_with('…'),
        "a cut must be visible as a cut"
    );
}

#[test]
fn a_torn_final_line_does_not_hide_the_history_before_it() {
    // A crash mid-write leaves half a line. The entries before it are real and
    // must survive; only the torn line is dropped.
    isolate("torn");
    ledger::append("torn-1", &LedgerEntry::new(LedgerKind::Note, "kept one"));
    ledger::append("torn-1", &LedgerEntry::new(LedgerKind::Note, "kept two"));
    let mut raw = fs::read_to_string(progress_path("torn-1")).unwrap();
    raw.push_str("{\"ts\":\"2026-11-15T00:00:00Z\",\"kind\":\"no");
    fs::write(progress_path("torn-1"), raw).unwrap();

    let entries = ledger::read("torn-1", 10);
    assert_eq!(
        entries.len(),
        2,
        "both complete entries survive the torn tail, got {entries:?}"
    );
    assert_eq!(entries[1].text, "kept two");
}

#[test]
fn read_returns_the_tail_in_chronological_order() {
    isolate("tail");
    for i in 0..10 {
        ledger::append(
            "tail-1",
            &LedgerEntry::new(LedgerKind::Note, format!("step {i}")),
        );
    }
    let entries = ledger::read("tail-1", 3);
    assert_eq!(entries.len(), 3, "limit takes the last N, not the first N");
    assert_eq!(entries[0].text, "step 7");
    assert_eq!(entries[2].text, "step 9", "oldest first");
}

#[test]
fn an_absent_ledger_is_an_empty_history_not_an_error() {
    isolate("absent");
    assert!(ledger::read("never-existed", 10).is_empty());
    assert!(ledger::is_empty("never-existed"));
}

/// #1145: the silence watchdog asks for the newest entry on EVERY tick, for
/// every live child. `read` slurps and parses the whole file, which would turn
/// a 60 s timer into an O(history) scan on a chatty child, so the watchdog uses
/// this bounded tail read instead.
#[test]
fn tail_last_returns_the_newest_entry() {
    isolate("tail_last");
    for i in 0..5 {
        ledger::append(
            "tail-last-1",
            &LedgerEntry::new(LedgerKind::Note, format!("step {i}")),
        );
    }
    let last = ledger::tail_last("tail-last-1").expect("the newest entry");
    assert_eq!(last.text, "step 4", "the LAST line, not the first");
    assert!(
        ledger::tail_last("tail-last-absent").is_none(),
        "an absent ledger is None, not an error"
    );
}

/// The tail window is what keeps the per-tick cost flat, so it must still be
/// correct when the history is far longer than the window: a long ledger, and a
/// torn final line (the expected shape after a crash mid-write), both have to
/// yield the newest COMPLETE entry.
#[test]
fn tail_last_survives_a_long_history_and_a_torn_final_line() {
    isolate("tail_long");
    // ~300 chars each, 60 entries: comfortably past the 8 KiB tail window, so
    // the answer can only come from the window and not from a whole-file read.
    let filler = "x".repeat(300);
    for i in 0..60 {
        ledger::append(
            "tail-last-2",
            &LedgerEntry::new(LedgerKind::Note, format!("{i} {filler}")),
        );
    }
    let mut raw = fs::read_to_string(progress_path("tail-last-2")).expect("ledger");
    assert!(
        raw.len() as u64 > 8 * 1024,
        "fixture precondition: the history must exceed the tail window, got {} bytes",
        raw.len()
    );
    raw.push_str("{\"ts\":\"2026-11-15T00:00:00Z\",\"kind\":\"no");
    fs::write(progress_path("tail-last-2"), raw).expect("rewrite with a torn tail");

    let last = ledger::tail_last("tail-last-2").expect("newest complete entry");
    assert!(
        last.text.starts_with("59 "),
        "the newest complete entry wins over the torn tail, got {:?}",
        &last.text[..last.text.len().min(20)]
    );
}

/// #1145: the watchdog's clock must also move on a status-snapshot restamp,
/// which the spawn loop writes on EVERY tool call — that is the signal that
/// makes a long single round visible at all.
#[test]
fn the_snapshot_stamp_is_the_newest_activity_when_it_is_newer_than_the_ledger() {
    isolate("activity_snapshot");
    ledger::append(
        "act-1",
        &LedgerEntry {
            ts: "2026-01-01T00:00:00Z".to_string(),
            kind: LedgerKind::Note,
            text: "long ago".to_string(),
        },
    );
    let mut status =
        WorkStatus::new_agent("act-1", "worker", "sess", "task", None, None).expect("status");
    status
        .update_progress_tool_count(3, 7, Some("grep".to_string()), None)
        .expect("snapshot");

    let activity = crate::brain::tools::subagent::activity_of("act-1");
    let at = activity.at.expect("an activity instant");
    assert!(
        at > chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
        "the tool-call snapshot must outrank an older ledger line"
    );
    assert_eq!(
        activity.source,
        Some("tool-call snapshot"),
        "and the notice must be able to say which signal it measured"
    );

    // With no record at all there is no activity: that is the truth for a
    // brand-new child, and the reason the watchdog falls back to `spawned_at`.
    assert!(
        crate::brain::tools::subagent::activity_of("never-1")
            .at
            .is_none(),
        "nothing recorded is None, not a made-up instant"
    );
}

#[test]
fn the_ledger_dies_with_its_status_record() {
    // A ledger has no lifetime of its own, and the stale sweep never sees a
    // `.jsonl` — so if the record's deletion does not take the ledger with it,
    // the file accumulates forever.
    isolate("paired_delete");
    let mut s = WorkStatus::new_agent("gone-1", "old", "sess", "task", None, None).unwrap();
    s.mark_completed("done".into()).unwrap();
    ledger::append(
        "gone-1",
        &LedgerEntry::new(LedgerKind::Note, "did the thing"),
    );
    assert!(
        progress_path("gone-1").exists(),
        "fixture must have a ledger"
    );

    let old_ts = chrono::Utc::now()
        .checked_sub_signed(chrono::Duration::days(8))
        .unwrap()
        .to_rfc3339();
    let raw = fs::read_to_string(status_path("gone-1")).unwrap();
    let mut parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    parsed["finish"]["completed_at"] = serde_json::json!(old_ts);
    fs::write(
        status_path("gone-1"),
        serde_json::to_string(&parsed).unwrap(),
    )
    .unwrap();

    cleanup_stale(StaleWindows::uniform(Duration::from_secs(7 * 86400))).expect("sweep");
    // Since #1142 the record is MOVED into the archive, not destroyed, so the
    // live file is gone while the id still resolves through the archive. The
    // ledger, however, is NOT resolved through the archive — `progress_path`
    // is a plain live-dir join — so it must leave the live directory with the
    // record it narrates. Asserting `!status_path(..).exists()` here would be
    // false by design: `status_path` walks the archive after the live dir.
    assert!(
        !status_dir().join("gone-1.json").exists(),
        "fixture precondition: the status record leaves the LIVE directory"
    );
    assert!(
        !progress_path("gone-1").exists(),
        "the ledger must be moved/removed with the record it narrates"
    );
}

#[test]
fn a_live_agents_ledger_is_never_swept() {
    // Control for the test above: the sweep must not touch a ledger whose
    // record is still live, or a running agent's history vanishes mid-run.
    isolate("paired_keep");
    WorkStatus::new_agent("live-1", "busy", "sess", "task", None, None).unwrap();
    ledger::append("live-1", &LedgerEntry::new(LedgerKind::Note, "working"));

    cleanup_stale(StaleWindows::uniform(Duration::from_secs(7 * 86400))).expect("sweep");
    assert!(status_path("live-1").exists(), "a live record stays");
    assert!(
        progress_path("live-1").exists(),
        "and so does the history it is still writing"
    );
}

// ---------------------------------------------------------------------------
// The window is announced (#1359)
// ---------------------------------------------------------------------------

/// A view of a live child for the `render` tests below.
///
/// `render` reads only `id`, `state` and `spawned_at` off the view, so every
/// case starts from the SAME fixture and any difference between two renders is
/// the ledger's and nothing else's.
fn resolved(id: &str) -> ResolvedAgent {
    ResolvedAgent {
        id: id.to_string(),
        label: "worker".to_string(),
        task: String::new(),
        worktree_branch: None,
        worktree_path: None,
        session_id: Uuid::new_v4(),
        parent_session_id: Uuid::new_v4(),
        read_only: false,
        include_brain: false,
        allow_nested: true,
        plan_review: false,
        state: SubAgentState::Running,
        spawned_at: chrono::Utc::now().to_rfc3339(),
    }
}

/// Fill a ledger with `n` entries (`step 0` … `step n-1`).
fn fill(id: &str, n: usize) {
    for i in 0..n {
        ledger::append(id, &LedgerEntry::new(LedgerKind::Note, format!("step {i}")));
    }
}

/// #1359: a ledger longer than the window must SAY that it is a window.
///
/// The defect: `ledger::read` collected every entry and returned only the tail,
/// throwing away the `entries.len()` it had just computed, so the render had no
/// total to compare against. `status` has no `limit` parameter either — it
/// passes `DEFAULT_LIMIT` unconditionally — so a child that wrote 63 entries and
/// one that wrote exactly 20 rendered the same shape: the last 20 lines, ending
/// cleanly, with no "of M". A parent reading that concludes the history is
/// complete, and that a child went quiet at the last line it can see.
///
/// The note must live IN THE RETURNED STRING: `build_tool_result_content(
/// success, error, output)` takes no metadata, so an announcement parked in
/// `with_metadata` is unreachable by the model (same law as #1356).
#[test]
fn a_ledger_longer_than_the_window_announces_what_it_does_not_show() {
    isolate("window_announced");
    let omitted = 43;
    fill("long-1", DEFAULT_LIMIT + omitted);
    let out = render(&resolved("long-1"), DEFAULT_LIMIT);
    let total = DEFAULT_LIMIT + omitted;

    assert!(
        out.contains(&format!(
            "showing the last {DEFAULT_LIMIT} of {total} entries"
        )),
        "the window must state BOTH sides of the ratio — how many it shows and \
         how many the ledger holds, got:\n{out}"
    );
    assert!(
        out.contains(&format!(
            "the {omitted} older entries before this window are not shown"
        )),
        "the omitted count is the number a parent acts on, got:\n{out}"
    );
    // Phrased as a WINDOW, not a truncation: the ledger is append-only and this
    // is its tail, so nothing was lost and there is nothing to recover. Calling
    // it a truncation would send a parent hunting for a backup of data that is
    // intact on disk. (And `ledger.rs`'s own `sanitize` legitimately uses the
    // word "truncated" for the 400-char text cap, so the guard is on the note.)
    let note = out
        .lines()
        .find(|l| l.contains("showing the last"))
        .expect("a window note line");
    assert!(
        !note.contains("truncat"),
        "the note describes a tail, never a truncation: {note:?}"
    );
    assert!(
        note.contains("nothing was lost"),
        "and it must say so out loud, not leave the reader to infer it: {note:?}"
    );
    // Its own line, never one more ledger row: entries start with an `HH:MM:SS`
    // clock column, and a note that began with one would be read as history.
    assert!(
        note.starts_with("… (window:"),
        "the note opens as a parenthetical, not as an entry: {note:?}"
    );
    assert_eq!(
        out.lines().count(),
        1 + 1 + DEFAULT_LIMIT,
        "header, note and entry lines — the note displaces no entry, got:\n{out}"
    );
}

/// Negative control. A history that FITS the window renders byte-identically to
/// before this change — a note on a complete history is noise the model learns
/// to ignore, and it would rewrite the bytes of every short-ledger render
/// already in someone's transcript.
#[test]
fn a_complete_history_renders_with_no_window_note() {
    isolate("window_absent");
    fill("short-1", DEFAULT_LIMIT);
    let at_window = render(&resolved("short-1"), DEFAULT_LIMIT);

    assert!(
        !at_window.contains("window"),
        "a complete history must carry no announcement, got:\n{at_window}"
    );
    assert!(
        !at_window.contains("nothing was lost"),
        "no note at all, got:\n{at_window}"
    );
    // The strongest form of the control: the render BODY — everything below the
    // header line, which alone carries `elapsed_label` and so the clock — is a
    // pure function of the entries it emits. A window wide enough to hold the
    // whole history must therefore produce the SAME BYTES as the window that
    // exactly holds it. If the note had leaked into either path, or if it were
    // being emitted on a complete history, these two would differ.
    let wider = render(&resolved("short-1"), DEFAULT_LIMIT * 4);
    let body = |s: &str| s.split_once('\n').expect("the header line").1.to_string();
    assert_eq!(
        body(&at_window),
        body(&wider),
        "an exact-fit window and a wider one must render the same entries"
    );
    assert_eq!(
        body(&at_window).lines().count(),
        DEFAULT_LIMIT,
        "exactly the entry lines and not one more, got:\n{at_window}"
    );
}

/// Compatibility control: `read` is a thin wrapper over `read_page`, and the
/// tail it returns is byte-for-byte what it returned before the pair existed.
///
/// This is what keeps the five existing callers — `child_watchdog.rs:610`/`:671`
/// (which ask for 1 and 5 entries and read liveness, not history), the
/// `snapshot_line` read, and `render` itself — unchanged by the fix.
#[test]
fn read_returns_the_same_tail_as_before_the_total_existed() {
    isolate("read_wrapper");
    fill("wrap-1", 10);

    let entries = ledger::read("wrap-1", 3);
    let (paged, total) = ledger::read_page("wrap-1", 3);

    assert_eq!(total, 10, "the total is the whole ledger, not the window");
    assert_eq!(
        entries.len(),
        3,
        "the wrapper still returns a window of `limit`, not the total"
    );
    let texts: Vec<&str> = entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(
        texts,
        vec!["step 7", "step 8", "step 9"],
        "the last three, oldest first — the exact tail the old `read` built"
    );
    assert_eq!(
        texts,
        paged.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
        "and the wrapper is transparent: .0 is the very slice it used to build"
    );

    // A window wider than the history reports a total equal to what it showed,
    // which is what lets the render tell "complete" from "windowed".
    let (all, total_all) = ledger::read_page("wrap-1", 50);
    assert_eq!((all.len(), total_all), (10, 10));
    // And an absent ledger is an empty history with a zero total, not an error.
    // (`LedgerEntry` carries no `PartialEq`, so the pair is asserted in parts.)
    let (none, none_total) = ledger::read_page("never-existed", 5);
    assert!(none.is_empty(), "an absent ledger has no entries");
    assert_eq!(
        none_total, 0,
        "and a total of zero, not a limit-shaped guess"
    );
}

/// The #1066 snapshot block stays coherent beside the note (#1359).
///
/// The entries say what the child HAS done, the snapshot says whether it is
/// still doing anything, and the note says how much of the history is not
/// printed. Three different things, so three distinguishable shapes: the note
/// must not read as one more entry AND must not be swallowed into — or push
/// aside — the liveness line's own blank-line-separated block.
#[test]
fn the_window_note_and_the_liveness_snapshot_stay_separate_lines() {
    isolate("window_and_snapshot");
    fill("both-1", DEFAULT_LIMIT + 5);

    // A live snapshot on the same record, written the way the child's loop
    // writes it.
    let mut status = WorkStatus::new_agent("both-1", "worker", "sess", "do the thing", None, None)
        .expect("status");
    status
        .update_progress_tool_count(7, 23, Some("bash".to_string()), Some("running".to_string()))
        .expect("snapshot");

    let out = render(&resolved("both-1"), DEFAULT_LIMIT);
    let lines: Vec<&str> = out.lines().collect();
    let note_at = lines
        .iter()
        .position(|l| l.contains("showing the last"))
        .expect("the window note");
    let snap_at = lines
        .iter()
        .position(|l| l.starts_with("last activity "))
        .expect("the liveness line");

    assert!(
        note_at < snap_at,
        "the note belongs to the ledger, above the snapshot block, got:\n{out}"
    );
    assert!(
        lines[snap_at - 1].is_empty(),
        "the snapshot still opens after its own blank line — the note must not \
         become its preamble, got:\n{out}"
    );
    assert!(
        !lines[snap_at].contains("window"),
        "the liveness line is untouched, got: {:?}",
        lines[snap_at]
    );
    // The #960 trap guard, extended: the snapshot must not claim an empty ledger
    // under entries that are visibly there.
    assert!(
        !out.contains("no ledger entries"),
        "the snapshot must not contradict the entries above it, got:\n{out}"
    );
}
