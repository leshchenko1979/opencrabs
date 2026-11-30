//! Leg for #921 — one vocabulary across every surface that teaches a session
//! how to talk to a sub-agent.
//!
//! The defect was not one wrong string, it was six surfaces disagreeing. Two of
//! them taught the exact anti-pattern the rest of the system forbids: the
//! parent-side progress reader said "For the final result use wait_agent" (rule
//! 26 and the wait tool's own description said the opposite), and
//! `report_progress` said "wait to be resumed" when a park had become reachable
//! by the send verb.
//!
//! The behavioural half is `cancel` (then `stop_agent`): it reported "cancelled"
//! for an agent that had already finished, claiming an action that never
//! happened. That is testable, so it is tested rather than pinned as source.
//!
//! 2026-11-30 surface collapse: five verbs became four. `send_input` and
//! `resume_agent` are one verb, `tell`; `wait_agent` and the parent-side
//! progress reader are `status`; `stop_agent` is `cancel`. The single-vocabulary
//! assertion this file exists for is now literally true rather than
//! approximately so — there is one verb to name, and the tests below fail if a
//! retired name creeps back into any surface a session reads.
//!
//! Each test names the mutant it kills.

use crate::brain::tools::Tool;
use crate::brain::tools::ToolExecutionContext;
use crate::brain::tools::subagent::{CancelTool, SubAgent, SubAgentManager, SubAgentState};
use std::sync::Arc;
use uuid::Uuid;

fn source(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The names that no longer exist. A surface that still teaches one of these
/// sends the model after a tool the registry does not have — a guaranteed
/// "Tool not found" in the middle of a run.
const RETIRED: &[&str] = &[
    "send_input",
    "resume_agent",
    "wait_agent",
    "stop_agent",
    "agent_progress",
];

/// Kills the mutant that drops the verbs from the spawn receipt.
///
/// The description teaches `tell` / `status` / `report_progress`, but a model
/// reads the description BEFORE the call and the receipt AFTER it — so a receipt
/// without the verbs is silent at the one moment the agent id first exists.
#[test]
fn the_spawn_receipt_names_the_verbs_beside_the_id() {
    let src = source("src/brain/tools/subagent_host/spawn.rs");

    for needed in [
        "Talk to it:",
        "`tell {}`",
        "`status {}`",
        "it wakes you with its result when it finishes",
    ] {
        assert!(
            src.contains(needed),
            "spawn receipt must name {needed:?} beside the id (#921)"
        );
    }
    for retired in RETIRED {
        assert!(
            !src.contains(retired),
            "the spawn receipt must not teach the retired verb `{retired}` — the model \
             would call it and get `Tool not found` (#921, 2026-11-30 collapse)"
        );
    }
}

/// Kills the mutant that reorders the receipt so the parseable ack is no longer
/// first: `plan_card` extracts the child id by splitting on `with id: ` and
/// taking the next token (#155), and that only works while the ack leads.
#[test]
fn the_spawn_receipt_still_opens_with_the_parseable_ack() {
    let src = source("src/brain/tools/subagent_host/spawn.rs");
    assert!(
        src.contains(r#""Spawned sub-agent '{}' with id: {}\nSession: {}"#),
        "the receipt must still open with the ack `plan_card` parses (#155, #921)"
    );

    // And the parser tolerates the extra line: a real string in the shipped
    // shape must still yield the id, not the appended prose.
    let receipt = "Spawned sub-agent 'plan-review' with id: abc-123\n\
                   Session: 11111111-2222-3333-4444-555555555555\n\
                   Talk to it: `tell abc-123` steers it.\n\
                   Prompt: review the card";
    assert_eq!(
        crate::channels::telegram::plan_card::plan_review_agent_id(receipt).as_deref(),
        Some("abc-123"),
        "appending the verbs must not break child-id extraction"
    );
}

/// Kills the mutant that leaves the child believing `report_progress` is only
/// an escape hatch. Routine `note` progress was taught nowhere, which is why the
/// tool had 8 calls all-time and essentially all of them blockers.
#[test]
fn the_child_is_told_to_record_routine_progress_too() {
    let channel = crate::cli::tool_setup::SUBAGENT_ANSWER_CHANNEL;

    assert!(
        channel.contains("note"),
        "the child's brief must name routine `note` progress (#921)"
    );
    assert!(
        channel.contains("status"),
        "the child must know the parent reads it with `status` without \
         interrupting it (#921)"
    );
    assert!(
        channel.contains("END YOUR TURN"),
        "the parking instruction must survive the rewrite (#859)"
    );
}

/// The #984/#921 split is GONE: there is one verb. `tell` reaches a child whose
/// turn ended (`Completed`) and a child whose round is gated by an approval
/// prompt or the iteration cap (`AwaitingInput`) — the state match lives in
/// `deliver.rs`, not in the model's head. The brief must say so in one sentence,
/// or a parent re-derives the retired two-verb rule and stalls on a park it
/// cannot name a verb for.
#[test]
fn the_child_is_told_one_verb_reaches_every_parked_state() {
    let channel = crate::cli::tool_setup::SUBAGENT_ANSWER_CHANNEL;

    assert!(
        channel.contains("`tell`"),
        "the parked child must be told the answer arrives as `tell` (#921)"
    );
    assert!(
        channel.contains("There is one verb"),
        "the brief must state outright that there is ONE verb: the whole point of \
         the collapse is that a parent never has to inspect the state before \
         choosing (#921, #984)"
    );
    assert!(
        channel.contains("iteration cap"),
        "the brief must name the gated-round case, or a parent reads `tell` as \
         applying only to a finished turn (#984)"
    );
    for retired in ["send_input", "resume_agent", "wait to be resumed"] {
        assert!(
            !channel.contains(retired),
            "`{retired}` names a reply path that no longer exists (#921)"
        );
    }
}

/// Kills the mutant that reinstates the blocking-wait contradiction on the read
/// path — the one string that directly opposed rule 26 and the read tool's own
/// description.
///
/// The old assertion lived on the parent-side progress reader. That file's
/// `render` is now called BY `status`, so the sentence it pinned moved with the
/// verb: `status` is where a parent is told how completion actually arrives.
#[test]
fn status_does_not_send_the_reader_to_a_blocking_wait() {
    let status = source("src/brain/tools/subagent_host/status.rs");
    let progress = source("src/brain/tools/subagent_host/progress.rs");

    for src in [&status, &progress] {
        assert!(
            !src.contains("For the final result use wait_agent"),
            "nothing may prescribe the blocking wait (#921, rule 26)"
        );
    }
    assert!(
        status.contains("its completion arrives as a fresh turn"),
        "status must state the real read-back: completion arrives as a new turn (#921)"
    );
    assert!(
        !progress.contains("wait_agent"),
        "the ledger renderer must not name the retired wait verb: `status` is the \
         read now, and a comment pointing at `wait_agent` is a dead end for the \
         next reader (#921)"
    );
}

/// Kills the mutant that describes `tell` as a "running sub-agent" channel only.
/// A parked child is the intended target, and the description is what tells the
/// parent so.
#[test]
fn tell_describes_the_parked_and_finished_cases() {
    let src = source("src/brain/tools/subagent_host/tell.rs");

    assert!(
        src.contains("parked"),
        "tell must name the parked (AwaitingInput) case (#921)"
    );
    assert!(
        src.contains("finished"),
        "tell must say a finished child is started again — that is the capability \
         `resume_agent` used to carry on its own (#921)"
    );
    for retired in RETIRED {
        assert!(
            !src.contains(retired),
            "tell must not point at the retired verb `{retired}`: it is now the \
             only verb, so a pointer to another one is a dead end (#921)"
        );
    }
}

/// Behavioural: an agent that already finished must NOT be reported as
/// cancelled. Before #921 this returned "Sub-agent X cancelled." for an agent
/// whose work had completed, which reads to the caller as "I stopped live
/// work".
#[tokio::test]
async fn cancel_reports_an_already_finished_agent_honestly() {
    let manager = Arc::new(SubAgentManager::new());
    // Fixed parent, not a random one: `cancel` resolves only the caller's OWN
    // children (#924), so a random parent makes this a stranger's agent and the
    // call is refused before the wording is ever reached.
    let parent = Uuid::from_u128(0x921);
    let mut agent = SubAgent::new("done-1", "worker", Uuid::new_v4(), parent);
    agent.state = SubAgentState::Completed;
    manager.insert(agent);

    let tool = CancelTool::new(manager.clone());
    let result = tool
        .execute(
            serde_json::json!({ "agent_id": "done-1" }),
            &ToolExecutionContext::new(parent),
        )
        .await
        .expect("cancel executes");

    let text = result.output;
    assert!(
        text.contains("already finished"),
        "must say nothing was cancelled, got: {text}"
    );
    assert!(
        !text.contains("cancelled."),
        "must not claim a cancel that did not happen, got: {text}"
    );
    // Still tracked: cancelling never deletes the record (#924).
    assert!(
        manager.exists("done-1"),
        "an already-finished agent must stay tracked"
    );
}

/// Behavioural control for the above: a genuinely live agent must still be
/// cancelled, or the honest wording would have been bought by breaking the
/// tool's actual job.
#[tokio::test]
async fn cancel_still_stops_a_running_agent() {
    let manager = Arc::new(SubAgentManager::new());
    let parent = Uuid::from_u128(0x921);
    let agent = SubAgent::new("live-1", "worker", Uuid::new_v4(), parent);
    let token = agent.cancel_token.clone();
    manager.insert(agent);

    let tool = CancelTool::new(manager.clone());
    let result = tool
        .execute(
            serde_json::json!({ "agent_id": "live-1" }),
            &ToolExecutionContext::new(parent),
        )
        .await
        .expect("cancel executes");

    let text = result.output;
    assert!(
        text.contains("cancelled"),
        "a running agent must be reported cancelled, got: {text}"
    );
    assert!(
        !text.contains("already finished"),
        "a running agent is not already finished, got: {text}"
    );
    assert!(token.is_cancelled(), "the cancel token must actually fire");
    assert_eq!(
        manager.get_state("live-1"),
        Some(SubAgentState::Cancelled),
        "the state must record the deliberate cancel"
    );
}

/// Behavioural: a child owned by ANOTHER session is refused (#924). Before the
/// ownership gate any caller could cancel any agent whose id it could name — the
/// manager is process-global, so "whose id it could name" meant "any agent on
/// the box".
#[tokio::test]
async fn cancel_refuses_another_sessions_child() {
    let manager = Arc::new(SubAgentManager::new());
    let owner = Uuid::from_u128(0x9240);
    let stranger = Uuid::from_u128(0x9241);
    let agent = SubAgent::new("owned-1", "worker", Uuid::new_v4(), owner);
    let token = agent.cancel_token.clone();
    manager.insert(agent);

    let tool = CancelTool::new(manager.clone());
    let result = tool
        .execute(
            serde_json::json!({ "agent_id": "owned-1" }),
            &ToolExecutionContext::new(stranger),
        )
        .await
        .expect("cancel executes");

    assert!(!result.success, "a stranger's cancel must not succeed");
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("belongs to this session"),
        "the refusal must name the ownership boundary, got: {:?}",
        result.error
    );
    // The behaviour that matters, not the string: the refused call changed
    // nothing at all.
    assert!(
        !token.is_cancelled(),
        "a refused cancel must not fire the cancel token"
    );
    assert_eq!(
        manager.get_state("owned-1"),
        Some(SubAgentState::Running),
        "a refused cancel must leave the agent running"
    );
    assert!(
        manager.exists("owned-1"),
        "a refused cancel must not delete the record"
    );
}
