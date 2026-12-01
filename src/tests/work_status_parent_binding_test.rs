//! Parent-binding tests for the boot-resume path (#110).
//!
//! A revived sub-agent session must be recognizable from its status file and
//! the file must carry the spawning session: without that binding the
//! resumed result routes to the surface-less default and vanishes.

use crate::brain::agent::service::work_status::{
    CommandPaths, WorkKind, WorkState, WorkStatus, install_agent_index,
};
use crate::brain::tools::subagent::reconcile::reconcile;
use std::collections::HashMap;
use uuid::Uuid;

fn temp_status_dir(tag: &str) -> std::path::PathBuf {
    // The host must be installed before anything touches `status_dir()`: it is
    // what `host().home()` resolves against, and the reconcile pass below walks
    // it directly rather than through `test_override`.
    super::install_test_host();
    let dir = std::env::temp_dir().join(format!(
        "oc-ws-parent-test-{tag}-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    crate::brain::agent::service::work_status::test_override::set(dir.clone());
    dir
}

fn drop_status_dir(dir: std::path::PathBuf) {
    crate::brain::agent::service::work_status::test_override::clear();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn status_file_carries_parent_and_lookup_finds_child() {
    let dir = temp_status_dir("carry");
    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();

    WorkStatus::new_agent(
        "agent-carry",
        "review lens",
        &child.to_string(),
        "do the review",
        Some(&parent.to_string()),
        None,
    )
    .expect("write status");

    // Round-trip: the parent survives the disk write.
    let status = WorkStatus::read("agent-carry").expect("status exists");
    assert_eq!(
        status.parent_session_id.as_deref(),
        Some(parent.to_string().as_str())
    );
    assert_eq!(status.session_id, child.to_string());
    assert!(!status.state.is_terminal());

    // The resume path's detector: found by child session, non-terminal.
    let found = WorkStatus::find_agent_by_session(&child.to_string()).expect("found");
    assert_eq!(found.id, "agent-carry");
    assert_eq!(
        found.parent_session_id.as_deref(),
        Some(parent.to_string().as_str())
    );

    // Unknown session: no hit, no panic.
    assert!(WorkStatus::find_agent_by_session(&Uuid::new_v4().to_string()).is_none());

    drop_status_dir(dir);
}

#[test]
fn legacy_file_without_parent_deserializes_and_is_skipped_by_nothing() {
    let dir = temp_status_dir("legacy");
    let child = Uuid::new_v4();
    let path = crate::brain::agent::service::work_status::status_path("agent-legacy");
    let body = format!(
        r#"{{"id":"agent-legacy","kind":"agent","session_id":"{child}","label":"old","task":"p","spawned_at":"2026-01-01T00:00:00Z","state":"Running"}}"#
    );
    std::fs::write(&path, body).expect("write legacy file");

    let status = WorkStatus::read("agent-legacy").expect("legacy parses");
    assert!(
        status.parent_session_id.is_none(),
        "legacy file has no parent"
    );
    assert_eq!(status.session_id, child.to_string());
    // Still detected as a revived agent (so its result at least finalizes the
    // file), but with no parent to route to.
    assert!(WorkStatus::find_agent_by_session(&child.to_string()).is_some());

    drop_status_dir(dir);
}

#[test]
fn lookup_skips_commands_and_terminal_agents() {
    let dir = temp_status_dir("skip");
    let child = Uuid::new_v4();

    // A detached command sharing the session id must not look like an agent.
    WorkStatus::new_command(
        "cmd-1",
        &child.to_string(),
        "a command",
        "ls",
        CommandPaths::none(),
    )
    .expect("write command status");
    assert!(WorkStatus::find_agent_by_session(&child.to_string()).is_none());

    // A terminal agent must not look revivable.
    let mut agent = WorkStatus::new_agent(
        "agent-done",
        "finished lens",
        &child.to_string(),
        "task",
        None,
        None,
    )
    .expect("write agent status");
    agent.mark_completed("done".to_string()).expect("finalize");
    assert!(matches!(agent.state, WorkState::Completed));
    assert_eq!(agent.kind, WorkKind::Agent);
    assert!(WorkStatus::find_agent_by_session(&child.to_string()).is_none());

    drop_status_dir(dir);
}

// ── #147: natural-completion writer persists the COMPLETE output ─────

/// The natural completion path must persist the full final text byte-exact
/// in `finish.output_full` — the 200-char head stub is gone.
#[test]
fn natural_completion_persists_full_output_byte_exact() {
    let dir = temp_status_dir("of-natural");
    let report: String = "# LENS REPORT\n\n".to_string()
        + &"finding: detail with enough bulk to exceed any stub cap.\n".repeat(80);
    assert!(
        report.chars().count() > 200,
        "fixture must exceed 200 chars"
    );

    let mut agent = WorkStatus::new_agent(
        "of-natural-1",
        "lens",
        "sess-of-natural",
        "review task",
        None,
        None,
    )
    .expect("write agent status");
    agent.mark_completed(report.clone()).expect("finalize");

    let reread = WorkStatus::read("of-natural-1").expect("status file readable");
    let finish = reread.finish.expect("terminal finish present");
    assert_eq!(
        finish.output_full.as_deref(),
        Some(report.as_str()),
        "persisted output_full must equal the full final output byte-exact"
    );

    let raw = std::fs::read_to_string(dir.join("of-natural-1.json")).expect("raw json");
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(parsed.get("output_summary").is_none());
    drop_status_dir(dir);
}

// ── #848: the resume path resolves from the boot-built index ─────────

/// A resumed session must resolve its run from the index the boot orphan pass
/// built, not by walking the status dir a second time (#848).
///
/// The decoy id sorts FIRST, so the walk returns it and stops. That makes the
/// control below the assertion that actually discriminates: the walk really
/// does pick the decoy, and the index really does override it.
#[test]
fn a_resumed_session_resolves_its_run_without_a_second_directory_walk() {
    let dir = temp_status_dir("indexed");
    let child = Uuid::new_v4().to_string();

    for (id, label) in [("aaa-decoy", "decoy"), ("zzz-indexed", "real")] {
        WorkStatus::new_agent(id, label, &child, "task", None, None).expect("write agent status");
    }

    // Control: with no index for THIS dir, the walk answers — with the decoy.
    assert_eq!(
        WorkStatus::find_agent_by_session(&child).map(|s| s.id),
        Some("aaa-decoy".to_string()),
        "the no-index path is the walk, and it takes the first match"
    );

    install_agent_index(HashMap::from([(child.clone(), "zzz-indexed".to_string())]));

    assert_eq!(
        WorkStatus::find_agent_by_session(&child).map(|s| s.id),
        Some("zzz-indexed".to_string()),
        "the index answers; a second walk would have returned the decoy"
    );

    // A miss is final once the index describes this dir: falling back to the
    // walk on every miss is exactly the cost this index exists to remove.
    let stranger = Uuid::new_v4().to_string();
    WorkStatus::new_agent("zzz-stranger", "unindexed", &stranger, "task", None, None)
        .expect("write agent status");
    assert!(
        WorkStatus::find_agent_by_session(&stranger).is_none(),
        "the index answered and does not know this session"
    );

    drop_status_dir(dir);
}

// ── #1158: the index must cover the state the lookup exists to find ──────

/// A record that is already `Interrupted` when the boot pass runs must still
/// be found by the revive's reverse lookup.
///
/// This is the ordering that was measured live on 2026-12-01, and it is not an
/// exotic one — it is what EVERY boot after a clean shutdown sees:
///
/// 1. `16:46:43` — the shutting-down process stamps the child's record
///    `Interrupted` (`spawn.rs`'s drain: "cut off by daemon shutdown; recorded
///    interrupted").
/// 2. `16:48:27` — the next boot's reconcile pass walks the dir and reports
///    `398 scanned, 0 removed, 0 interrupted`, because an `Interrupted` record
///    is already terminal and the pass only interrupts non-terminal ones.
/// 3. same instant — `install_agent_index` runs, built from those 0 orphans.
/// 4. `16:48:28` — the revive looks the child up and is told
///    "no sub-agent record for session e47882ce-…", for a file on disk.
///
/// The two sets are disjoint on exactly the state revive exists for:
/// `is_terminal()` counts `Interrupted`, and so the orphan pass excludes it,
/// while `find_agent_by_session` deliberately accepts it.
///
/// The test drives the REAL pass rather than hand-building an index, because
/// the defect was in what the pass put in the map — a test that installed its
/// own complete index would assert the fix's shape instead of the behaviour.
#[test]
fn an_already_interrupted_record_survives_the_boot_index() {
    let dir = temp_status_dir("already-interrupted");
    let child = Uuid::new_v4().to_string();

    // Step 1: the shutdown drain's write. `mark_interrupted` is the same writer
    // `spawn.rs` uses, so this is the live record's shape, not an approximation.
    let mut status = WorkStatus::new_agent(
        "agent-cut-off",
        "smoke-hold-notice",
        &child,
        "task",
        None,
        None,
    )
    .expect("write agent status");
    status.mark_running().expect("mark running");
    status.mark_interrupted().expect("stamp interrupted");
    assert_eq!(status.state, WorkState::Interrupted);

    // A DECIDED record in the same directory, so the negative control is
    // exercised by the same pass rather than by an index that never heard of it.
    let decided_session = Uuid::new_v4().to_string();
    let mut done = WorkStatus::new_agent(
        "agent-done",
        "finished lens",
        &decided_session,
        "task",
        None,
        None,
    )
    .expect("write agent status");
    done.mark_completed("done".to_string()).expect("finalize");

    // Steps 2-3: the boot pass walks and installs its index. It has nothing to
    // interrupt — that is the whole point of the reproduction.
    let orphans = reconcile();
    assert!(
        orphans.is_empty(),
        "an already-`Interrupted` record is terminal, so the orphan pass must \
         not re-interrupt it — if this ever fails, the reproduction no longer \
         models the live boot"
    );

    // Step 4: the revive's lookup, against the index the pass just installed.
    // Before #1158 this returned `None`: the index answered for the dir, did
    // not know the session, and a miss is final.
    let found = WorkStatus::find_agent_by_session(&child).expect(
        "a record the pass scanned must be findable by the revive lookup — \
         this is the state boot revive exists to pick up",
    );
    assert_eq!(found.id, "agent-cut-off");
    assert_eq!(found.session_id, child);
    assert!(
        found.is_revivable_agent(),
        "the lookup's own predicate must accept what the index admitted"
    );

    // DISCRIMINATION. What makes the assertion above a statement about the
    // INDEX, rather than about "some lookup found something", is pinned
    // deterministically in
    // `the_boot_index_admits_exactly_what_the_revive_lookup_accepts`
    // (`brain_tools_subagent_reconcile_test`), which asserts the exact index
    // entry each state produces. It cannot be pinned HERE: a lookup that fell
    // back to a directory walk would find this record too, and that fallback is
    // precisely the repair rejected on cost — 2.99 s for the 397 agent files on
    // this host, and `list_all` does not filter by name, so a full walk did not
    // finish inside a 120 s cap. This test is therefore the integration half:
    // the real pass ran, and the real lookup over the index it installed
    // answered.

    // The negative control: the fix must not have widened the set it accepts.
    // `agent-done` was in the directory while the pass walked and reached
    // `Completed`, a DECIDED outcome — reviving it would replay work that
    // already produced its result.
    assert!(
        WorkStatus::find_agent_by_session(&decided_session).is_none(),
        "a completed child must never look revivable, indexed or not"
    );
    assert!(!done.is_revivable_agent());

    drop_status_dir(dir);
}
