//! Message delivery into a live child — the runtime half of `tell`.
//!
//! This used to be the `send_input` tool. That verb was retired in the
//! 2026-11-30 surface collapse: a parent now says `tell` and does not have to
//! know whether the child is running, parked or finished. The state match that
//! used to live here — including the refusal that made a parent choose between
//! two verbs — is now one function returning a marker instead of an error.
//!
//! [`deliver_to_child`] does the one thing this half can do: push text down the
//! child's steering channel. When the child is not live it returns the marker
//! [`RESUME_NEEDED`], and the caller (`tell`) decides to start it again.

use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::{SubAgentManager, SubAgentState};
use crate::brain::tools::r#trait::ToolResult;
use uuid::Uuid;

/// Marker carried in a successful [`ToolResult`] when the child cannot receive
/// text because its turn has ended. The caller must start it again instead.
///
/// A marker rather than an error: the retired verb returned an error here with
/// a hint telling the parent to use a second verb, and the whole point of the
/// collapse is that the parent should not have to pick one.
pub(crate) const RESUME_NEEDED: &str = "RESUME_NEEDED";

/// Deliver `text` to the child `agent_id`, on behalf of `caller_session_id`.
///
/// Returns [`RESUME_NEEDED`] as the result's output when the child is terminal
/// but resumable — the caller starts it again with the same text as its prompt.
pub(crate) fn deliver_to_child(
    manager: &SubAgentManager,
    agent_id: &str,
    text: &str,
    caller_session_id: Uuid,
) -> Result<ToolResult> {
    // #1107: ownership gate, BEFORE the state match — the same one the resume
    // path applies, and the one every other per-session verb already applies
    // through `resolve`. Without it any session holding a child's id could
    // inject text into it: the id is the only capability this path ever
    // checked, and ids travel — they are echoed into parent receipts, plan
    // cards and transcripts.
    //
    // Deliberately ahead of the state match: a stranger's id must miss
    // *whatever* the child's state is, or the refusal leaks that the id exists
    // and what it is doing. The caller's own `Interrupted` child stays
    // reachable, because `resolve` rehydrates it from its status file.
    //
    // One message for both "no such id" and "not yours", matching the resume
    // path: distinguishing them would answer the question the gate exists to
    // refuse.
    if manager.resolve(agent_id, caller_session_id).is_none() {
        return Ok(ToolResult::error(format!(
            "no agent {agent_id} belongs to this session (after a restart an \
             agent is reachable only by its full id)"
        )));
    }

    match manager.get_state(agent_id) {
        None => {
            return Ok(ToolResult::error(format!(
                "No sub-agent found with id: {}",
                agent_id
            )));
        }
        // AwaitingInput is the intended target — the sub-agent paused at a
        // round boundary and is literally waiting for this call. Running also
        // accepts (a mid-round message queues up).
        Some(SubAgentState::Running) | Some(SubAgentState::AwaitingInput) => {}
        // A finished turn is not a refusal any more. The caller starts the
        // child again with this text; the marker says so without naming a verb.
        Some(state) if state.is_resumable() => {
            return Ok(ToolResult::success(RESUME_NEEDED.to_string()));
        }
        Some(state) => {
            return Ok(ToolResult::error(format!(
                "Sub-agent {} is in state {} and cannot receive input.",
                agent_id,
                state.label()
            )));
        }
    }

    // Send via the input channel
    if let Some(tx) = manager.get_input_tx(agent_id) {
        tx.send(text.to_string()).map_err(|_| {
            ToolError::Execution(format!(
                "Failed to send input to sub-agent {} — channel closed",
                agent_id
            ))
        })?;

        Ok(ToolResult::success(format!(
            "Input sent to sub-agent {}:\n{}",
            agent_id, text
        )))
    } else {
        Ok(ToolResult::error(format!(
            "Sub-agent {} has no input channel (may have finished)",
            agent_id
        )))
    }
}
