//! The child-runner seam (#1118): the engine behind the run loop.
//!
//! # The seam
//!
//! The run loop in [`super::child_run`] drives the child's engine through THIS
//! trait and never through the concrete engine type. The host half
//! (`subagent_host`) builds the engine — provider, tool registry and all — and
//! implements the trait for it, so the dependency arrow stays one-way:
//! host → runtime.
//!
//! # One method, and why it used to be two
//!
//! #1118 declared TWO methods — `run_turn_with_progress` for the spawn loop and
//! `run_turn` for the resume loop — deliberately, to keep that inversion
//! behaviour-preserving: the resume loop had never carried a progress callback,
//! and handing it one as a side effect of a refactor is exactly the sort of
//! silent change an inversion must not make.
//!
//! That was the right call at the time and the wrong thing to keep. #1145
//! measured the consequence: with no progress callback, a RESUMED child's tool
//! calls never stamped its status record, so the silence watchdog reported the
//! child's AGE as idle time (child `5b8e6584`: 126 tool calls, three
//! `quiet for 20m` notices, while it was writing files the whole time). The
//! "difference" the two methods preserved was not a behaviour worth preserving
//! — it was the defect. #1204 merged the two loops into [`super::child_run`]
//! and collapsed the seam with them: ONE method, and the callback is no longer
//! optional because every path now has one.
//!
//! # The narrow outcome
//!
//! [`ChildTurnOutcome`] carries only what the run loop actually reads, so this
//! module never names the provider's `StopReason` either — the host
//! implementor owns that mapping. The engine's error type is
//! [`AgentError`](crate::brain::agent::error::AgentError) itself, which the run
//! loop already speaks (a cancelled wait must surface as `AgentError::Cancelled`,
//! not as an invented string).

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
    /// The engine's own record that this turn ended in FAILURE even though it
    /// returned `Ok` (#1340). `None` = the round really finished.
    ///
    /// This is what makes an empty `content` diagnosable. Without it the run
    /// loop could only see an empty string, and an empty string is ALSO what a
    /// genuinely gated round looks like — so it could neither fail a broken
    /// turn nor stay quiet on a parked one. The engine knows which it was; this
    /// field is how it says so.
    pub failure: Option<String>,
}

/// The child's engine, seen from the run loop.
///
/// Object safe on purpose: the run loop holds `Arc<dyn ChildRunner>`, so a
/// spawn/resume handoff stays a plain value and the runtime crate never names
/// the concrete engine. The host half (`subagent_host::runner`) provides the
/// one implementor.
#[async_trait::async_trait]
pub trait ChildRunner: Send + Sync {
    /// Run one turn, streaming per-tool progress to `progress`.
    ///
    /// The callback is NOT optional (#1204). It was, for the resume path, and
    /// that is the whole of #1204: a resumed child's tool calls never reached
    /// its status record, so #1145's watchdog counted the child's AGE as idle
    /// time and told its parent it had gone quiet while it was working.
    ///
    /// Both entry paths now drive this one method, so the progress stamp is
    /// inherited by construction rather than remembered per loop.
    async fn run_turn_with_progress(
        &self,
        turn: ChildTurn,
        progress: ProgressCallback,
    ) -> Result<ChildTurnOutcome>;
}
