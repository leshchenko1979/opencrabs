//! `tell` — the single verb for talking to a child, whatever state it is in.
//!
//! Before the 2026-11-30 surface collapse a parent had to inspect the child's
//! state and choose between two verbs: one for a live child and one for a
//! finished one. Both are gone; `tell` covers both, so there is no state
//! precondition for the model to get wrong.

use super::deliver::{RESUME_NEEDED, deliver_to_child};
use super::resolve::{resolve_agent_id, unknown_agent_message};
use super::resume_run::resume_child;
use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// Tool that delivers a message to a sub-agent, starting it again if its turn
/// has ended.
pub struct TellTool {
    manager: Arc<SubAgentManager>,
    parent_registry: Arc<crate::brain::tools::ToolRegistry>,
}

impl TellTool {
    pub fn new(
        manager: Arc<SubAgentManager>,
        parent_registry: Arc<crate::brain::tools::ToolRegistry>,
    ) -> Self {
        Self {
            manager,
            parent_registry,
        }
    }
}

#[async_trait]
impl Tool for TellTool {
    fn name(&self) -> &str {
        "tell"
    }

    fn description(&self) -> &str {
        "Deliver a message to a sub-agent — running, parked, or finished. \
         A running or parked child receives it at its next tool iteration. \
         A finished child is STARTED AGAIN with this text as its new prompt, \
         continuing in its own context, so you never re-explain what it already \
         knows. There is no separate resume verb: whatever state the child is \
         in, this is the call. Only the caller's OWN children can be told; an \
         id belonging to another session is refused.\n\n         Continuation has a RETENTION BOUND: a finished child's record is kept \
         for the configured retention window (7 days by default) and then aged \
         out. Past that window the id can no longer be resolved and the child \
         cannot be started again — so continue a finished child promptly rather \
         than leaving it idle for weeks. If a child you expected is gone, the \
         refusal says so; re-spawn rather than retrying.\n\n         Model routing for a restarted child follows the same rule as \
         `spawn_agent`: the per-call `provider` / `model` arguments win, then \
         the user's config.toml `[agent]` keys `subagent_provider` / \
         `subagent_model`, then the parent session's provider."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "The sub-agent's id, or a unique id prefix, or its label"
                },
                "text": {
                    "type": "string",
                    "description": "The message. For a finished child this is the prompt it is resumed with."
                },
                "provider": {
                    "type": "string",
                    "description": "Optional provider override, used only when the child is finished and gets started again."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override, used only when the child is finished and gets started again."
                }
            },
            "required": ["agent_id", "text"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::SystemModification]
    }

    fn requires_approval(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let raw_agent_id = input
            .get("agent_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'agent_id' is required".into()))?;

        let text = input
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'text' is required".into()))?;

        let provider = input.get("provider").and_then(|v| v.as_str());
        let model = input.get("model").and_then(|v| v.as_str());

        // Resolve generously: exact id, unique id prefix, or unique label, all
        // scoped to the caller's own children (#191).
        let agent_id = match resolve_agent_id(&self.manager, raw_agent_id, context.session_id) {
            Some(id) => id,
            None => {
                return Ok(ToolResult::error(unknown_agent_message(
                    &self.manager,
                    raw_agent_id,
                    context.session_id,
                )));
            }
        };

        let delivered = deliver_to_child(&self.manager, &agent_id, text, context.session_id)?;

        // The child's turn has ended: start it again with the same text as its
        // prompt. This is the branch that used to be a second tool.
        if delivered.success && delivered.output == RESUME_NEEDED {
            return resume_child(
                &self.manager,
                &self.parent_registry,
                &agent_id,
                text,
                provider,
                model,
                context,
            )
            .await;
        }

        Ok(delivered)
    }
}
