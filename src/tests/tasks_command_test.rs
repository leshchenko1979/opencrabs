//! `/tasks` — the only surface a user has for a detached run (#808 cue 12).
//!
//! The command reads TWO homes, because a run moves when it ends: a live run
//! exists only in the in-memory manager (no terminal record yet) and a
//! finished one only on disk. These tests pin the renderer's half — the row
//! format, the session filter, the cause line, and the empty case — against a
//! temp status dir so nothing depends on this box's 25k-file `tmp/detached`.
//!
//! The scan itself is deliberately bounded (`want * 8`, min 64) rather than a
//! `list_all()` + parse-everything walk; these tests do not pin the constant,
//! they pin the behaviour that matters: a run belonging to ANOTHER session is
//! never listed, and a record written before #786 still says something true.

use crate::brain::agent::service::work_status::{
    self, CommandExit, CommandPaths, GroupState, RunCause, SignalOrigin, WorkFinish, WorkKind,
    WorkState, WorkStatus,
};
use crate::channels::commands::{TaskRow, render_tasks_rows};

/// A scratch status dir bound to this test's thread. `status_dir()` reads the
/// override, so `new_command`/`finish_command` write here and nowhere else.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "oc-tasks-{tag}-{}",
            uuid::Uuid::new_v4().as_simple()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        work_status::test_override::set(dir.clone());
        super::install_test_host();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        work_status::test_override::clear();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn finished(
    id: &str,
    session: &str,
    label: &str,
    success: bool,
    code: i32,
    cause: RunCause,
    elapsed: f32,
) {
    WorkStatus::new_command(id, session, label, label, CommandPaths::none()).expect("spawn write");
    WorkStatus::finish_command(
        id,
        session,
        label,
        label,
        CommandExit {
            success,
            code,
            cause,
            elapsed_secs: elapsed,
            output_bytes: 12,
        },
    )
    .expect("finish write");
}

/// A record with no `finish.cause` — the shape every status file written by a
/// pre-#786 binary has. Written by hand because `finish_command` always stamps
/// a cause; the point is to prove the reader does not invent one.
fn legacy_record(id: &str, session: &str, label: &str, code: i32) {
    let status = WorkStatus {
        id: id.to_string(),
        kind: WorkKind::Command,
        session_id: session.to_string(),
        parent_session_id: None,
        label: label.to_string(),
        task: label.to_string(),
        spawned_at: "2026-01-01T00:00:00Z".to_string(),
        state: WorkState::Failed,
        progress: None,
        finish: Some(WorkFinish {
            completed_at: "2026-01-01T00:00:05Z".to_string(),
            success: Some(false),
            code: Some(code),
            cause: None,
            elapsed_secs: Some(5.0),
            output_bytes: Some(3),
            error: None,
            output_full: None,
            // #1205: this record predates the field, which is exactly the
            // shape the case under test reads.
            evidence: None,
        }),
        grant: None,
        output_out: None,
        output_err: None,
        pid: None,
        worktree_branch: None,
        worktree_path: None,
        // #1206: a pre-#1206 record carries no cut point.
        worktree_base: None,
        // #1186: the plan this child was delegated, if any. `None` here
        // because this literal is about the field the case under test reads.
        plan_session: None,
    };
    let path = work_status::status_path(id);
    std::fs::write(path, serde_json::to_string_pretty(&status).unwrap()).expect("legacy write");
}

#[test]
fn empty_status_dir_says_so_in_one_line() {
    let _scratch = Scratch::new("empty");
    assert_eq!(
        render_tasks_rows("", "session-a", &[]),
        "no detached runs in this session"
    );
}

#[test]
fn a_finished_row_names_why_it_ended_not_just_the_code() {
    let _scratch = Scratch::new("cause");
    // 137 twice, two different meanings — the whole reason #786 exists.
    finished(
        "run-ceiling",
        "session-a",
        "sleep 4000",
        false,
        137,
        RunCause::Ceiling { limit_secs: 3600 },
        3600.0,
    );
    finished(
        "run-signal",
        "session-a",
        "pytest -q",
        false,
        137,
        RunCause::Signalled {
            signal: 9,
            origin: SignalOrigin::Unknown,
            group: GroupState::Unknown,
        },
        2.0,
    );

    let out = render_tasks_rows("", "session-a", &[]);
    assert!(out.contains("ceiling 3600s"), "got: {out}");
    // Unknown origin: #786's wording, unchanged (#966).
    assert!(out.contains("signal 9 (killed)"), "got: {out}");
    // Two rows, and the header counts them.
    assert!(out.starts_with("## Detached runs (2)"), "got: {out}");
}

#[test]
fn another_sessions_runs_are_never_listed() {
    let _scratch = Scratch::new("scope");
    finished(
        "run-mine",
        "session-a",
        "cargo build",
        true,
        0,
        RunCause::Ordinary,
        4.0,
    );
    finished(
        "run-theirs",
        "session-b",
        "rm -rf /tmp/x",
        true,
        0,
        RunCause::Ordinary,
        4.0,
    );

    let out = render_tasks_rows("", "session-a", &[]);
    assert!(out.contains("cargo build"), "got: {out}");
    assert!(
        !out.contains("rm -rf"),
        "a foreign session's command text must not leak: {out}"
    );
    assert!(out.starts_with("## Detached runs (1)"), "got: {out}");
}

#[test]
fn a_live_run_is_listed_once_even_though_it_is_also_on_disk() {
    let _scratch = Scratch::new("live");
    finished(
        "run-live",
        "session-a",
        "sleep 30",
        true,
        0,
        RunCause::Ordinary,
        1.0,
    );
    let live = vec![(
        "run-live".to_string(),
        TaskRow {
            command: "`sleep 30`".to_string(),
            time: "12s".to_string(),
            outcome: "\u{25b6}\u{fe0f} running".to_string(),
        },
    )];

    let out = render_tasks_rows("", "session-a", &live);
    // The live row is the one shown, and the disk arm skips the same id.
    assert!(
        out.contains("| `sleep 30` | 12s | \u{25b6}\u{fe0f} running |"),
        "got: {out}"
    );
    assert!(out.starts_with("## Detached runs (1)"), "got: {out}");
}

#[test]
fn a_pre_786_record_falls_back_to_the_code_instead_of_claiming_ordinary() {
    let _scratch = Scratch::new("legacy");
    legacy_record("run-legacy", "session-a", "make test", 7);

    let out = render_tasks_rows("", "session-a", &[]);
    assert!(out.contains("exit 7"), "got: {out}");
    assert!(
        !out.contains("ceiling") && !out.contains("signal"),
        "a missing cause must not be invented: {out}"
    );
}

#[test]
fn the_row_cap_clamps_and_never_panics_on_junk_args() {
    let _scratch = Scratch::new("args");
    // Non-numeric, zero and huge all resolve to a usable bound rather than an
    // error: this is a command a user types, not an API.
    for args in ["", "abc", "0", "99999"] {
        let out = render_tasks_rows(args, "session-a", &[]);
        assert_eq!(out, "no detached runs in this session", "args={args:?}");
    }
}

/// #810: the rows are a GFM table, not a wall of wrapped lines. The header and
/// the delimiter are asserted literally because they are the whole difference
/// between a grid and a paragraph of pipes.
#[test]
fn rows_render_as_a_table_with_a_header_and_a_delimiter() {
    let _scratch = Scratch::new("table");
    finished(
        "run-a",
        "session-a",
        "cargo test --all-features",
        true,
        0,
        RunCause::Ordinary,
        4.0,
    );

    let out = render_tasks_rows("", "session-a", &[]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "## Detached runs (1)");
    assert_eq!(
        lines[1], "",
        "the blank line keeps the table from reading as a paragraph"
    );
    assert_eq!(lines[2], "| command | time | outcome |");
    assert_eq!(lines[3], "|---|---|---|");
    assert_eq!(lines[4], "| `cargo test --all-features` | 4s | \u{2705} |");
}

/// A shell pipe must never split a cell. The table parser splits on `|` BEFORE
/// any escape is honoured, so a label carrying one would silently lose its
/// columns — the row would render as two broken rows, not as one wide one.
#[test]
fn a_pipe_in_the_command_cannot_split_the_row() {
    let _scratch = Scratch::new("pipe");
    finished(
        "run-pipe",
        "session-a",
        "grep -c foo | wc -l",
        true,
        0,
        RunCause::Ordinary,
        2.0,
    );

    let out = render_tasks_rows("", "session-a", &[]);
    let row = out
        .lines()
        .find(|l| l.starts_with("| `grep"))
        .expect("the row is present");
    assert_eq!(
        row.matches('|').count(),
        4,
        "one boundary per column edge, no more: {row:?}"
    );
    assert!(
        row.contains('\u{2502}'),
        "the pipe survives as a bar rather than vanishing: {row:?}"
    );
}
