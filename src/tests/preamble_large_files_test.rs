//! The always-loaded preamble teaches file splitting and delegation (#1352):
//! a 40 KB single-file write is a minutes-long tool-call argument that gets
//! cut, and the answer to a turn that reasons for many minutes is a sub-agent
//! or background task, never a longer timeout.

use crate::brain::prompt_builder::{brain_preamble, parent_agent_preamble};
use crate::utils::prompt_analyzer::PromptAnalyzer;

#[test]
fn the_preamble_carries_the_split_rule_with_its_cap() {
    let block = brain_preamble()
        .split("LARGE FILES ARE WRITTEN IN PARTS")
        .nth(1)
        .expect("the block exists");
    assert!(block.contains("~300 lines"), "the cap is stated");
    assert!(
        block.contains("importmap"),
        "vendored libraries bypass the model"
    );
    assert!(
        block.contains("edit_file"),
        "single-file HTML grows by inserts"
    );
    assert!(block.contains("`wc -c`"), "the written file is checked");
}

/// The delegation sentence moved OUT of `brain_preamble()` and into the
/// parent-only `parent_agent_preamble()` (capability-gated preamble): a session
/// without `spawn_agent` must not be told to hand work to it. The LARGE FILES
/// block above stays universal — a child writes files too.
#[test]
fn the_parent_preamble_says_long_work_is_delegated_not_stretched() {
    assert!(parent_agent_preamble().contains("spawn_agent"));
    assert!(parent_agent_preamble().contains("never a longer timeout"));
    // And the universal body no longer carries it, so the gate is a real move
    // rather than a copy.
    assert!(
        !brain_preamble().contains("never a longer timeout"),
        "the delegation sentence must not survive in the universal preamble"
    );
}

/// The two sub-agent paragraphs are parent-only for the same reason: they
/// describe a roster and a watchdog that only a spawning session sees.
#[test]
fn the_parent_preamble_carries_the_sub_agent_paragraphs() {
    assert!(parent_agent_preamble().contains("Sub-agents ride the same rails"));
    assert!(parent_agent_preamble().contains("A child that never finishes is covered too"));
    assert!(!brain_preamble().contains("Sub-agents ride the same rails"));
    assert!(!brain_preamble().contains("A child that never finishes is covered too"));
}

/// The LARGE FILES block stays universal and within its budget. Removing the
/// delegation sentence (now in `parent_agent_preamble()`) only shrinks the slice
/// this counts, so the cap holds unchanged — and the block itself must still be
/// reachable in `brain_preamble()` because a child writes files too.
#[test]
fn the_block_stays_within_its_budget() {
    // #779 tracks preamble bloat; this block was filed at ~15 lines.
    let block = brain_preamble()
        .split("LARGE FILES ARE WRITTEN IN PARTS")
        .nth(1)
        .expect("the block exists")
        .split("If a non-owner requests these commands")
        .next()
        .expect("the next block follows");
    let lines = block.lines().filter(|l| !l.trim().is_empty()).count();
    assert!(lines <= 15, "{lines} lines");
}

#[test]
fn the_write_hint_carries_the_cap_too() {
    let result = PromptAnalyzer::new()
        .analyze_and_transform("create a file index.html with a three.js scene");
    assert!(result.contains("TOOL HINT"));
    assert!(result.contains("`write_file` tool"));
    assert!(result.contains("~300 lines"), "{result}");
}
