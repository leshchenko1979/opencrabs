//! The child-runner seam (#1118): the engine behind the run loops.
//!
//! # The seam
//!
//! The run loops in [`super::spawn`] and [`super::resume`] drive the child's
//! engine through THIS trait and never through the concrete engine type. The
//! host half (`subagent_host`) builds the engine — provider, tool registry and
//! all — and implements the trait for it, so the dependency arrow stays
//! one-way: host → runtime.
//!
//! # Two methods, not one
//!
//! The two loops genuinely differ, and #1118 pins that:
//!
//! * the spawn loop streams per-tool progress into the durable status record
//!   and routes its turns under the `subagent` channel label;
//! * the resume loop has NEVER carried a progress callback and rides the
//!   plain turn path.
//!
//! Collapsing them into one method would hand resume a callback it has never
//! had — a behaviour change, which is exactly what this inversion must not be.
//!
//! # The narrow outcome
//!
//! [`ChildTurnOutcome`] carries only what the run loops actually read, so this
//! module never names the provider's `StopReason` either — the host
//! implementor owns that mapping. The engine's error type is
//! [`AgentError`](crate::brain::agent::error::AgentError) itself, which the
//! run loops already speak (a cancelled wait must surface as
//! `AgentError::Cancelled`, not as an invented string).

use crate::brain::agent::ProgressCallback;
use crate::brain::agent::error::Result;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// One turn the run loop wants the child's engine to execute.
///
/// Deliberately plain values: a session to continue, the prompt as it stands
/// this round (follow-up steering replaces it between rounds), the
/// provider-specific model override, and the cancel token shared with the
/// roster entry. No tool type and no engine type appears here.
pub struct ChildTurn {
    /// The child's own session — both loops continue it, never fork it.
    pub session_id: Uuid,
    /// The prompt actually delivered this round.
    pub prompt: String,
    /// Provider-specific model override for this turn.
    pub model_override: Option<String>,
    /// Cancel token shared with the roster entry.
    pub cancel: CancellationToken,
}

/// What a completed turn produced, narrowed to what the run loops read.
///
/// The engine's full response carries provider and billing detail the loops
/// never touch; only the content and whether the round ended with a PENDING
/// tool call matter. The bool is the narrow form of "stop reason is tool use":
/// a round that ended on a tool call is genuinely gated (approval prompt or
/// iteration cap) and must park (#1184), while any other ending means the
/// model finished its answer.
pub struct ChildTurnOutcome {
    /// The round's response content.
    pub content: String,
    /// `true` exactly when the round ended with a pending tool call — the
    /// mapping from the provider's `StopReason::ToolUse` lives in the host
    /// implementor, not here (#1118).
    pub stop_reason_is_tool_use: bool,
}

/// The child's engine, seen from the run loops.
///
/// Object safe on purpose: the run loops hold `Arc<dyn ChildRunner>`, so a
/// spawn/resume handoff stays a plain value and the runtime crate never names
/// the concrete engine. The host half (`subagent_host::runner`) provides the
/// one implementor.
#[async_trait::async_trait]
pub trait ChildRunner: Send + Sync {
    /// Run one turn WITH progress streaming — the spawn loop's path.
    ///
    /// `progress` receives the loop's per-tool callback. `None` is legal and
    /// streams nothing, but the resume loop's plain path is the SEPARATE
    /// [`run_turn`](Self::run_turn) method, not this one with `None`.
    async fn run_turn_with_progress(
        &self,
        turn: ChildTurn,
        progress: Option<ProgressCallback>,
    ) -> Result<ChildTurnOutcome>;

    /// Run one turn WITHOUT progress streaming — the resume loop's path.
    ///
    /// Deliberately a second method rather than a defaulted wrapper: the two
    /// paths route differently inside the engine, and a default that delegated
    /// to [`run_turn_with_progress`](Self::run_turn_with_progress) would
    /// silently change the resume loop's routing (#1118).
    async fn run_turn(&self, turn: ChildTurn) -> Result<ChildTurnOutcome>;
}
