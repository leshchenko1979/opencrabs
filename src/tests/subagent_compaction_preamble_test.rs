//! Regression (#936): sub-agent IDs survive context compaction.
//!
//! Compaction replaces the conversation with a summary. The summary carried the
//! `spawn_agent` call but not the returned agent id in any form the model could
//! use, so after compaction it could no longer `wait_agent`, `send_input`,
//! `resume_agent` or `stop_agent`. The children ran to completion and their
//! results were never collected.
//!
//! The fix appends a table of still-alive agents to the summary. These tests
//! pin what belongs in it — and, just as importantly, what must not.
//!
//! #1233 added two properties, both pinned below: the block is scoped to the
//! session that owns the children (the manager is process-global), and a child
//! that finished before compaction is named rather than silently absent.

use crate::brain::tools::subagent::{SubAgent, SubAgentManager, SubAgentState};
use uuid::Uuid;

/// An agent owned by `parent`. The child's OWN session id is deliberately
/// random and unrelated: it is not what attribution keys on (#1233).
fn agent_of(parent: Uuid, id: &str, label: &str, state: SubAgentState) -> SubAgent {
    SubAgent {
        state,
        input_tx: None,
        ..SubAgent::new(id.to_string(), label.to_string(), Uuid::new_v4(), parent)
    }
}

#[test]
fn no_agents_means_no_block_at_all() {
    // Every compaction on every session would otherwise carry a dead heading.
    let mgr = SubAgentManager::new();
    assert!(mgr.format_running_for_compaction(Uuid::new_v4()).is_none());
}

#[test]
fn a_running_agent_is_listed_with_the_id_the_tools_need() {
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "abc12345",
        "research-foo",
        SubAgentState::Running,
    ));

    let block = mgr
        .format_running_for_compaction(parent)
        .expect("a running agent must produce a block");
    assert!(
        block.contains("abc12345"),
        "the id is the whole point — without it the tools cannot be called:\n{block}"
    );
    assert!(block.contains("research-foo"), "{block}");
    assert!(block.contains("running"), "{block}");
}

#[test]
fn an_agent_awaiting_input_is_listed_too() {
    // This is the state that most needs surfacing: it is blocked ON the parent,
    // so losing its id strands it permanently.
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "def45678",
        "needs-answer",
        SubAgentState::AwaitingInput,
    ));

    let block = mgr
        .format_running_for_compaction(parent)
        .expect("must be listed");
    assert!(block.contains("def45678"), "{block}");
    assert!(block.contains("awaiting input"), "{block}");
}

#[test]
fn a_foreign_sessions_children_are_never_listed() {
    // #1233. The manager is process-global — one instance wired into every
    // channel agent — so before the parent filter every lane on the box
    // received every other lane's children, under a "Do NOT spawn duplicates"
    // instruction that could only ever be true for one reader.
    let mgr = SubAgentManager::new();
    let mine = Uuid::new_v4();
    let theirs = Uuid::new_v4();
    mgr.insert(agent_of(
        mine,
        "mine0001",
        "my-child",
        SubAgentState::Running,
    ));
    mgr.insert(agent_of(
        theirs,
        "theirs01",
        "their-child",
        SubAgentState::Running,
    ));

    let block = mgr
        .format_running_for_compaction(mine)
        .expect("one is mine");
    assert!(block.contains("mine0001"), "{block}");
    assert!(
        !block.contains("theirs01"),
        "another session's child must never appear — a lane cannot tell, \
         cancel or de-duplicate work it never started:\n{block}"
    );

    // The other side of the same predicate: the foreign session sees only its
    // own. A one-sided test would pass on a block that lists nothing at all.
    let theirs_block = mgr
        .format_running_for_compaction(theirs)
        .expect("one is theirs");
    assert!(theirs_block.contains("theirs01"), "{theirs_block}");
    assert!(!theirs_block.contains("mine0001"), "{theirs_block}");
}

#[test]
fn a_session_with_no_children_of_its_own_gets_no_block() {
    // The strongest form of the scope: children exist, none are mine, so the
    // block is absent rather than foreign. This is the exact shape four lanes
    // reported — a roster of work they had never started.
    let mgr = SubAgentManager::new();
    mgr.insert(agent_of(
        Uuid::new_v4(),
        "theirs01",
        "their-child",
        SubAgentState::Running,
    ));

    assert!(
        mgr.format_running_for_compaction(Uuid::new_v4()).is_none(),
        "a lane with no children must get no roster at all"
    );
}

#[test]
fn finished_agents_are_not_reported_as_running() {
    // Listing a dead agent under "still running" invites the model to wait on
    // something that will never report, which is its own hang.
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "done0001",
        "completed-one",
        SubAgentState::Completed,
    ));
    mgr.insert(agent_of(
        parent,
        "done0002",
        "cancelled-one",
        SubAgentState::Cancelled,
    ));
    mgr.insert(agent_of(
        parent,
        "done0003",
        "failed-one",
        SubAgentState::Failed("boom".into()),
    ));

    let block = mgr.format_running_for_compaction(parent).expect("block");
    assert!(
        !block.contains("## Running Sub-Agents"),
        "nothing is running, so there is no running section:\n{block}"
    );
    assert!(block.contains("## Finished Sub-Agents"), "{block}");
    assert!(block.contains("done0001"), "{block}");
    assert!(block.contains("completed"), "{block}");
}

#[test]
fn a_child_that_finished_before_compaction_is_named() {
    // #1233 (b). The roster listed only live children, so "finished while I was
    // compacted" and "never existed" read identically — a lane reconstructed
    // its child's outcome from `git log` because no row survived. Terminal
    // agents are never reaped, so the id is still there to report.
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "finishe1",
        "already-done",
        SubAgentState::Completed,
    ));

    let block = mgr
        .format_running_for_compaction(parent)
        .expect("a finished child is worth a row");
    assert!(
        block.contains("finishe1"),
        "the id must survive the summary:\n{block}"
    );
    assert!(
        block.contains("continues it") || block.contains("NOT gone"),
        "the reader must be told a finished child is still reachable:\n{block}"
    );
}

#[test]
fn a_mixed_roster_separates_live_from_finished() {
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "live0001",
        "still-going",
        SubAgentState::Running,
    ));
    mgr.insert(agent_of(
        parent,
        "dead0001",
        "already-done",
        SubAgentState::Completed,
    ));

    let block = mgr
        .format_running_for_compaction(parent)
        .expect("one is alive");
    let running = block
        .split("## Finished Sub-Agents")
        .next()
        .expect("running section");
    assert!(
        running.contains("live0001"),
        "the live child belongs in the running section:\n{block}"
    );
    assert!(
        !running.contains("dead0001"),
        "a finished child must not be reported as running:\n{block}"
    );
    assert!(
        block.contains("dead0001"),
        "and it must still be named somewhere:\n{block}"
    );
}

#[test]
fn every_live_agent_gets_a_row() {
    // A turn can spawn several; losing any one of them is the reported bug.
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    for n in 0..3 {
        mgr.insert(agent_of(
            parent,
            &format!("id00000{n}"),
            &format!("worker-{n}"),
            SubAgentState::Running,
        ));
    }

    let block = mgr
        .format_running_for_compaction(parent)
        .expect("three alive");
    for n in 0..3 {
        assert!(
            block.contains(&format!("id00000{n}")),
            "missing {n}:\n{block}"
        );
    }
    let rows = block.lines().filter(|l| l.contains("| `id")).count();
    assert_eq!(rows, 3, "one row per live agent:\n{block}");
}

#[test]
fn the_block_names_the_tools_the_ids_are_for() {
    // The table alone does not tell the model what to do with it, and the whole
    // failure was the model not resuming its children.
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "abc12345",
        "research-foo",
        SubAgentState::Running,
    ));

    let block = mgr.format_running_for_compaction(parent).expect("block");
    for tool in ["`tell`", "`cancel`", "`status`"] {
        assert!(block.contains(tool), "must mention {tool}:\n{block}");
    }
    assert!(
        block.to_lowercase().contains("duplicate"),
        "must warn against re-spawning what is already running:\n{block}"
    );
}

#[test]
fn the_block_states_its_own_scope() {
    // #1233 (b), the stated-scope half: the block used to read as an inventory
    // of everything ever spawned. It is a snapshot, and saying so is what turns
    // an absence into a fact the reader can act on.
    let mgr = SubAgentManager::new();
    let parent = Uuid::new_v4();
    mgr.insert(agent_of(
        parent,
        "abc12345",
        "research-foo",
        SubAgentState::Running,
    ));

    let block = mgr.format_running_for_compaction(parent).expect("block");
    assert!(
        block.contains("snapshot"),
        "the block must not read as a complete inventory:\n{block}"
    );
    assert!(
        block.contains("YOURS"),
        "ownership must be stated, not implied:\n{block}"
    );
}
