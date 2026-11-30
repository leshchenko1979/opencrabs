//! `cancel` — stop a child's work without destroying the child.

use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// Tool that cancels a spawned sub-agent without deleting it.
pub struct CancelTool {
    manager: Arc<SubAgentManager>,
}

impl CancelTool {
    pub fn new(manager: Arc<SubAgentManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for CancelTool {
    fn name(&self) -> &str {
        "cancel"
    }

    fn description(&self) -> &str {
        "Cancel a sub-agent that is still running or parked waiting for input. \
         The agent keeps its id, its status and its ledger — cancelling work is \
         not deleting the agent — so `tell` can continue it later with a new \
         message. An agent that already completed, failed or was cancelled is \
         left untouched and the result says so. Only the caller's OWN children \
         can be cancelled; an id belonging to another session is refused. Use \
         this when a sub-agent's work is no longer needed."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "The ID of the sub-agent to cancel"
                }
            },
            "required": ["agent_id"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    fn requires_approval(&self) -> bool {
        false
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let agent_id = input
            .get("agent_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'agent_id' is required".into()))?;

        // Scope and existence in ONE gate: `resolve` answers only for the
        // caller's own children (#191), and rehydrates a disk-only agent the
        // same way the resume path does. An unknown id and a stranger's id are
        // deliberately indistinguishable — telling them apart would leak the
        // existence of another session's child.
        if self.manager.resolve(agent_id, context.session_id).is_none() {
            return Ok(ToolResult::error(format!(
                "No sub-agent '{agent_id}' belongs to this session. Check the id \
                 with tasks_list; a detached shell command is cancelled by its pgid, \
                 not here."
            )));
        }

        // `cancel()` IS the receipt: it takes the write lock, re-checks the
        // state itself and returns false when nothing was live. Reading the
        // state first and cancelling after would leave a window in which the
        // agent finishes between the two calls and the tool reports a cancel
        // that never happened.
        if self.manager.cancel(agent_id) {
            Ok(ToolResult::success(format!(
                "Sub-agent {agent_id} cancelled."
            )))
        } else {
            Ok(ToolResult::success(format!(
                "Sub-agent {agent_id} was already finished — nothing to cancel."
            )))
        }
    }
}
