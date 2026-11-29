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
//! The `pub use` list below IS this module's surface: it is what the rest of
//! the crate — and a future extraction of this module into its own crate — is
//! allowed to name. Production code outside this directory reaches items ONLY
//! through that list.
//!
//! The submodules are `pub(crate)`, not private. That is deliberate and is the
//! weakest visibility the crate's own tests permit: the integration tests under
//! `src/tests/` exercise internals directly (`spawn::push_result`,
//! `ledger::append`, `progress::snapshot_line`), and demoting them to plain
//! `mod` would force ~40 internals into the public re-export list instead —
//! widening the surface to close it. So the compiler enforces "no module is
//! `pub`", and the rule "production code names the surface, not the internals"
//! is enforced by review and by the re-export list staying the only path
//! production uses.
//!
//! When this module becomes its own crate, those `pub(crate)` reaches are
//! exactly what the compiler will report — one pass, at the moment the boundary
//! becomes real.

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
// Internal helper: `pub(crate)` visibility means it cannot ride the `pub use`
// surface (E0364). It is re-exported at crate scope only, which is what
// `child_watchdog` needs to render a progress line.
pub(crate) use progress::snapshot_line;
pub use reconcile::reconcile_orphaned_agents;
pub use resume::ResumeAgentTool;
// #1108: the resume directory choice is a pure function, re-exported so its
// three cases are testable without a provider, a service context or a live
// session. One function, not the module — `resume` stays private.
#[cfg(test)]
pub(crate) use resume::resolve_child_dir;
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
