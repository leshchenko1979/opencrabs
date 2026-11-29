//! Sub-Agent Spawning Tools
//!
//! Provides 7 tools for multi-agent orchestration inspired by codex-rs:
//! spawn_agent, wait_agent, send_input, stop_agent, resume_agent, and the
//! #852 progress pair (report_progress for the child, agent_progress for the
//! parent).
//!
//! Each child agent gets a forked context, its own CancellationToken,
//! and runs in a background tokio task. The parent can wait, send input,
//! stop, or resume any child by agent_id.
//!
//! # Surface (#1109)
//!
//! The submodules are crate-private on purpose. The `pub use` list below IS
//! this module's surface: it is what the rest of the crate — and a future
//! extraction of this module into its own crate — is allowed to name. Reaching
//! into `subagent::spawn::foo` or `subagent::manager::Bar` from outside this
//! directory is a regression: add the item to the re-export list instead, so
//! the boundary stays nameable in exactly one place.

pub(crate) mod agent_type;
pub(crate) mod brain;
pub(crate) mod ledger;
pub(crate) mod manager;
pub(crate) mod notify;
pub(crate) mod progress;
pub(crate) mod provider_pair;
pub(crate) mod reconcile;
mod resume;
mod send_input;
pub(crate) mod spawn;
mod stop;
mod wait;
pub(crate) mod worktree;

pub use agent_type::ALWAYS_EXCLUDED;
pub use agent_type::{build_child_registry, build_child_registry_gated, map_deprecated_agent_type};
pub use manager::{DrainOutcome, ResolvedAgent, SubAgent, SubAgentManager, SubAgentState};
pub use notify::SessionNotifyTool;
pub use progress::{AgentProgressTool, ReportProgressTool};
pub use reconcile::reconcile_orphaned_agents;
pub use resume::ResumeAgentTool;
pub use send_input::SendInputTool;
pub use spawn::{SpawnAgentTool, completion_message, live_cap_refusal};
pub use stop::StopAgentTool;
pub use wait::WaitAgentTool;

/// Spawn label for the plan-review worker (#155). Shared by the Telegram plan
/// card (which sends it) and by anything that needs to NAME the worker in a
/// human-readable receipt.
///
/// It is NOT the grant (#1075). The worker's single write exception to the
/// Editing-parent read-only rule travels as the typed `plan_review` flag on
/// the persisted [`AgentGrant`](crate::brain::agent::service::work_status::AgentGrant);
/// deciding a privilege by comparing this model-supplied label against a
/// constant is exactly the defect #1075 fixed.
pub(crate) const PLAN_REVIEW_LABEL: &str = "plan-review";

/// Spawn label for the implementation review worker (#234).
pub(crate) const REVIEW_IMPL_LABEL: &str = "review-implementation";
