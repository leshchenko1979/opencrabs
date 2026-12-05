//! Tests for sub-agent brain context boundary (#145).
//!
//! Sub-agents run lean by default (no pre-injected brain files), but can
//! opt in to full workspace brain via `include_brain: true`.

use crate::brain::tools::Tool;
use crate::brain::tools::subagent::brain::{
    LEAN_BRAIN_CONTEXT_NOTE, READ_ONLY_CAPABILITY_NOTE, brain_status_label, child_prompt,
    child_system_brain,
};
use crate::brain::tools::subagent::{SpawnAgentTool, SubAgentManager};
use crate::config::profile::with_home_override;
use std::fs;
use std::sync::Arc;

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
/// law, then the answer channel, then the task LAST and byte-exact.
#[test]
fn stack_child_prompt_orders_notes_law_channel_then_task() {
    use crate::brain::tools::subagent::brain::stack_child_prompt;
    use crate::cli::tool_setup::{HEADLESS_PREAMBLE, SUBAGENT_ANSWER_CHANNEL};

    let task = "Review the PR and report the riskiest hunk.";
    let notes = child_prompt(true, false, "");
    let stacked = stack_child_prompt(&notes, task);

    let notes_at = stacked
        .find(READ_ONLY_CAPABILITY_NOTE.trim())
        .expect("notes");
    let headless_at = stacked.find("## Headless session").expect("headless law");
    let channel_at = stacked.find("Talking to the parent").expect("channel");
    let task_at = stacked.find(task).expect("task");

    assert!(
        notes_at < headless_at && headless_at < channel_at && channel_at < task_at,
        "order must be notes → headless → channel → task, got:\n{stacked}"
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
    let resumed = stack_child_prompt(&notes, "continue");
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
