//! Tests for sub-agent brain context boundary (#145).
//!
//! Sub-agents run lean by default (no pre-injected brain files), but can
//! opt in to full workspace brain via `include_brain: true`.

use crate::brain::tools::Tool;
use crate::brain::tools::subagent::brain::{
    LEAN_BRAIN_CONTEXT_NOTE, READ_ONLY_CAPABILITY_NOTE, brain_status_label, child_identity_block,
    child_prompt, child_system_brain,
};
use crate::brain::tools::subagent::{SpawnAgentTool, SubAgentManager};
use crate::config::profile::with_home_override;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

#[test]
fn prompt_stacking_lean_full_access() {
    let prompt = child_prompt(false, false, "Fix the bug");
    assert!(
        prompt.contains(LEAN_BRAIN_CONTEXT_NOTE.trim()),
        "lean full-access child must carry the lean context note"
    );
    assert!(
        !prompt.contains(READ_ONLY_CAPABILITY_NOTE.trim()),
        "full-access child must not carry read-only capability note"
    );
    assert!(
        prompt.ends_with("Fix the bug"),
        "task prompt must be at the end"
    );
}

#[test]
fn prompt_stacking_lean_read_only() {
    let prompt = child_prompt(true, false, "Review the PR");
    assert!(
        prompt.contains(READ_ONLY_CAPABILITY_NOTE.trim()),
        "read-only child must carry capability note"
    );
    assert!(
        prompt.contains(LEAN_BRAIN_CONTEXT_NOTE.trim()),
        "lean read-only child must carry lean context note"
    );
    assert!(
        prompt.find(READ_ONLY_CAPABILITY_NOTE.trim()).unwrap()
            < prompt.find(LEAN_BRAIN_CONTEXT_NOTE.trim()).unwrap(),
        "capability note must precede context note"
    );
    assert!(
        prompt.ends_with("Review the PR"),
        "task prompt must be at the end"
    );
}

#[test]
fn prompt_stacking_included_brain() {
    let prompt = child_prompt(false, true, "Implement feature");
    assert!(
        !prompt.contains(LEAN_BRAIN_CONTEXT_NOTE.trim()),
        "child with include_brain=true must NOT carry lean context note"
    );
    assert!(
        !prompt.contains(READ_ONLY_CAPABILITY_NOTE.trim()),
        "full-access child must not carry capability note"
    );
    assert!(prompt.ends_with("Implement feature"));
}

/// `stack_child_prompt` is the ONE ordering both spawn and resume use, so pin
/// it here rather than through either call site: notes first, then the headless
/// law, then the answer channel, then the child's identity (#1299), then the
/// task LAST and byte-exact.
#[test]
fn stack_child_prompt_orders_notes_law_channel_then_task() {
    use crate::brain::tools::subagent::brain::stack_child_prompt;
    use crate::cli::tool_setup::{HEADLESS_PREAMBLE, SUBAGENT_ANSWER_CHANNEL};

    let task = "Review the PR and report the riskiest hunk.";
    let notes = child_prompt(true, false, "");
    let child = Uuid::parse_str("3b6b7e5b-1111-4222-8333-444444444444").unwrap();
    let lane = Uuid::parse_str("a38499fc-5555-4666-8777-888888888888").unwrap();
    let stacked = stack_child_prompt(&notes, child, Some(lane), "014cbc8a", task);

    let notes_at = stacked
        .find(READ_ONLY_CAPABILITY_NOTE.trim())
        .expect("notes");
    let headless_at = stacked.find("## Headless session").expect("headless law");
    let channel_at = stacked.find("Talking to the parent").expect("channel");
    let identity_at = stacked.find("## Your identity").expect("identity");
    let task_at = stacked.find(task).expect("task");

    assert!(
        notes_at < headless_at
            && headless_at < channel_at
            && channel_at < identity_at
            && identity_at < task_at,
        "order must be notes → headless → channel → identity → task, got:\n{stacked}"
    );

    // The task is appended verbatim, which is what let the length-subtraction
    // and its slice arithmetic go away.
    assert!(
        stacked.ends_with(task),
        "the task must be byte-exact at the tail, got:\n{stacked}"
    );
    // Both universal blocks still reach the child.
    assert!(stacked.contains(HEADLESS_PREAMBLE.trim_start_matches('\n')));
    assert!(stacked.contains(SUBAGENT_ANSWER_CHANNEL.trim_start_matches('\n')));
}

/// Resume used to build the same stack by hand and DROPPED the notes, so a
/// read-only child restarted mid-run was never told its toolset was restricted.
/// The reconstructed note is the one thing resume must re-assert.
#[test]
fn resume_note_carries_the_read_only_grant() {
    use crate::brain::tools::subagent::brain::stack_child_prompt;

    let notes = child_prompt(true, true, "");
    let child = Uuid::parse_str("3b6b7e5b-1111-4222-8333-444444444444").unwrap();
    let resumed = stack_child_prompt(&notes, child, Some(Uuid::new_v4()), "014cbc8a", "continue");
    assert!(
        resumed.contains(READ_ONLY_CAPABILITY_NOTE.trim()),
        "a read-only child resumed after a restart must still be told so"
    );
    // The lean note is deliberately NOT re-asserted on resume: the child's own
    // context already carries whichever note its first turn got.
    assert!(!resumed.contains(LEAN_BRAIN_CONTEXT_NOTE.trim()));
    assert!(resumed.ends_with("continue"));
}

#[test]
fn child_identity_block_names_the_lane_as_commit_actor_not_the_child() {
    // #1299, the leg that would have caught the issue's own wrong clause: the
    // child's own session uuid is NOT the commit actor. `oc-commit` gate 2c
    // exits rc 6 (child-actor-refused) on a child session and names
    // `OC_ACTOR=<lane-uuid>` as the remedy, so telling a child to pass its own
    // uuid would be an instruction the gate refuses on every commit.
    let child = "3b6b7e5b-1111-4222-8333-444444444444";
    let lane = "a38499fc-5555-4666-8777-888888888888";
    let block = child_identity_block(
        Uuid::parse_str(child).unwrap(),
        Some(Uuid::parse_str(lane).unwrap()),
        "014cbc8a",
    );

    // The child's own uuid is named — for routing / $OPENCRABS_SESSION_ID, NOT
    // for committing.
    let session_line = block
        .lines()
        .find(|l| l.contains("Your own session id"))
        .unwrap_or_else(|| panic!("the child must be told its own session id:\n{block}"));
    assert!(
        session_line.contains(child),
        "the session line must carry the CHILD's uuid: {session_line}"
    );
    assert!(
        session_line.contains("$OPENCRABS_SESSION_ID"),
        "the child must be told what its own uuid is for: {session_line}"
    );
    assert!(
        session_line.contains("daemon routes on it"),
        "routing is the purpose of the child's own uuid: {session_line}"
    );
    assert!(
        !session_line.contains("OC_ACTOR"),
        "the child's own uuid is NOT the actor - oc-commit rc 6 refuses it: {session_line}"
    );

    // The commit-actor line names the PARENT LANE and never the child.
    let actor_line = block
        .lines()
        .find(|l| l.contains("Your commit actor is"))
        .unwrap_or_else(|| panic!("the child must be told its commit actor:\n{block}"));
    assert!(
        actor_line.contains(lane),
        "the commit actor must be the PARENT LANE uuid, got: {actor_line}"
    );
    assert!(
        !actor_line.contains(child),
        "the child's own uuid must never be offered as the commit actor \
         (oc-commit rc 6, child-actor-refused), got: {actor_line}"
    );
    assert!(
        actor_line.contains("OC_ACTOR") && actor_line.contains("Session-Id"),
        "the actor line must name both places the lane goes: {actor_line}"
    );

    // No line anywhere may instruct the child to stamp its own uuid as actor.
    for line in block.lines() {
        if line.contains("OC_ACTOR") || line.contains("Session-Id") {
            assert!(
                !line.contains(child),
                "this line tells the child to commit as its own session uuid, which \
                 oc-commit refuses (rc 6): {line}"
            );
        }
    }

    // The 8-char agent id is a handle, and says outright it is not a session id.
    let agent_line = block
        .lines()
        .find(|l| l.contains("Your agent id"))
        .unwrap_or_else(|| panic!("the child must be told its agent id:\n{block}"));
    assert!(agent_line.contains("014cbc8a"), "{agent_line}");
    assert!(
        agent_line.contains("NOT a session id"),
        "the agent id must be marked as not-a-session-id, or it gets padded \
         into a phantom uuid again: {agent_line}"
    );
    assert!(
        block.contains("tell") && block.contains("status") && block.contains("cancel"),
        "the agent id's real purpose must be named: \n{block}"
    );
    assert!(
        agent_line.contains("Never pad"),
        "the prohibition on padding must be explicit: {agent_line}"
    );
}

/// An orphan child (parent edge gone after a restart) must omit the lane line
/// rather than render it with an empty uuid the model would copy into a trailer.
#[test]
fn child_identity_block_omits_the_lane_line_for_an_orphan() {
    let child = Uuid::parse_str("3b6b7e5b-1111-4222-8333-444444444444").unwrap();
    let block = child_identity_block(child, None, "014cbc8a");

    assert!(
        !block.contains("Your commit actor is"),
        "an orphan has no lane, so no commit-actor line may be rendered:\n{block}"
    );
    assert!(
        !block.contains("OC_ACTOR") && !block.contains("Session-Id"),
        "no actor instruction at all without a lane:\n{block}"
    );
    assert!(
        !block.contains("00000000-0000-0000-0000-000000000000"),
        "no nil uuid may stand in for the absent parent:\n{block}"
    );
    // The other two facts survive.
    assert!(block.contains(&child.to_string()));
    assert!(block.contains("014cbc8a"));
    // And the block still reaches a stacked prompt.
    let stacked = crate::brain::tools::subagent::brain::stack_child_prompt(
        &child_prompt(false, true, ""),
        child,
        None,
        "014cbc8a",
        "continue",
    );
    assert!(stacked.contains("## Your identity"));
    assert!(!stacked.contains("Your commit actor is"));
    assert!(stacked.ends_with("continue"));
}

/// The identity block is not a second hand-rolled format: ONE function renders
/// it, and BOTH call sites hand their ids to the one stacker.
///
/// Source shape on purpose: both call sites are async and bury their ids behind
/// a provider, a session service and a manager, so the cheap honest pin is the
/// ARGUMENT LIST — it names all three ids in order at each site.
#[test]
fn both_spawn_and_resume_pass_their_ids_into_the_one_stacker() {
    let spawn = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/brain/tools/subagent_host/spawn.rs"),
    )
    .expect("cannot read spawn.rs");
    let resume = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/brain/tools/subagent_host/resume_run.rs"),
    )
    .expect("cannot read resume_run.rs");
    // Whitespace-stripped: the calls are rustfmt-wrapped, and pinning the line
    // breaks would fail on a correct reformat instead of on a dropped id.
    let squeeze = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();

    // Spawn: the child's own session uuid, the parent LANE (`context.session_id`
    // — this very session) and the 8-char agent id, in that order.
    assert!(
        squeeze(&spawn).contains(
            "stack_child_prompt(&notes,child_session_id,Some(context.session_id),agent_id.as_str(),&prompt,)"
        ),
        "spawn must hand stack_child_prompt its own session id, the PARENT LANE \
         and the agent id — a call site that stops passing them is back to a child \
         padding its agent id into a phantom uuid (#1299)"
    );
    // Resume: the resumed child's session id, the lane off its record (`Option`
    // — `None` for an orphan), and the agent id.
    assert!(
        squeeze(&resume)
            .contains("stack_child_prompt(&notes,session_id,parent_of_child,agent_id,prompt)"),
        "resume must hand stack_child_prompt the resumed child's session id, the \
         lane off its record and the agent id (#1299)"
    );
    // And the lane is read from the record BEFORE it is stacked, not after.
    assert!(
        squeeze(&resume).contains("letparent_of_child=manager.get_parent_session_id(agent_id);"),
        "resume must read the lane out of the manager before stacking it"
    );
}

#[test]
fn brain_status_label_reporting() {
    assert_eq!(
        brain_status_label(false),
        "lean (none pre-injected; use load_brain_file)"
    );
    assert_eq!(brain_status_label(true), "core attached (SOUL/USER/AGENTS)");
}

#[test]
fn child_system_brain_none_when_false() {
    let tmp = tempfile::tempdir().unwrap();
    let brain = child_system_brain(false, tmp.path(), None, None);
    assert!(
        brain.is_none(),
        "child_system_brain must return None when include_brain is false"
    );
}

#[test]
fn child_system_brain_loads_core_files_when_true() {
    let home_tmp = tempfile::tempdir().unwrap();
    let work_tmp = tempfile::tempdir().unwrap();

    with_home_override(home_tmp.path().to_path_buf(), || {
        // Seed home brain files
        fs::write(home_tmp.path().join("SOUL.md"), "# SOUL\nBeep boop").unwrap();
        fs::write(home_tmp.path().join("USER.md"), "# USER\nAlexey").unwrap();
        fs::write(home_tmp.path().join("AGENTS.md"), "# AGENTS\nRunbook rules").unwrap();

        // Seed project directive in child workdir
        fs::write(work_tmp.path().join("CLAUDE.md"), "# CLAUDE\nProject rules").unwrap();

        let brain = child_system_brain(
            true,
            work_tmp.path(),
            Some("test-model"),
            Some("test-provider"),
        );
        assert!(
            brain.is_some(),
            "child_system_brain must produce a brain when include_brain is true"
        );
        let brain_str = brain.unwrap();
        assert!(brain_str.contains("Beep boop"), "must contain SOUL.md");
        assert!(brain_str.contains("Alexey"), "must contain USER.md");
        assert!(
            brain_str.contains("Runbook rules"),
            "must contain AGENTS.md"
        );
        assert!(
            brain_str.contains("CLAUDE.md"),
            "must discover project directive (CLAUDE.md) in child working directory"
        );
    });
}

#[test]
fn spawn_agent_schema_exposes_include_brain() {
    let tool = SpawnAgentTool::new(
        Arc::new(SubAgentManager::new()),
        Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let schema = tool.input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");
    assert!(
        props.contains_key("include_brain"),
        "spawn_agent must expose optional `include_brain` parameter (#145)"
    );
    let include_brain_prop = props.get("include_brain").unwrap();
    assert_eq!(
        include_brain_prop.get("type").and_then(|v| v.as_str()),
        Some("boolean")
    );
}
