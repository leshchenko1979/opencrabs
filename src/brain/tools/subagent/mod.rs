//! Sub-Agent RUNTIME
//!
//! The roster ([`SubAgentManager`]), the durable work-status records, the
//! progress ledger, boot reconciliation, the worktree isolation and the
//! spawn/resume run loops. Each child gets a forked context, its own
//! CancellationToken, and runs in a background tokio task that the parent can
//! wait on, steer, stop or resume by agent_id.
//!
//! # This module does not know what a tool is (#1111)
//!
//! The eight `Tool` impls that expose this runtime to a model — `spawn_agent`,
//! `wait_agent`, `send_input`, `stop_agent`, `resume_agent`, `session_notify`
//! and the #852 progress pair — live in
//! [`subagent_host`](super::subagent_host), one level up. They are the
//! adapters; this is the machinery. Nothing in this directory names the tool
//! framework, which is what makes it extractable into its own crate. The
//! child's engine crosses into the run loops behind the [`ChildRunner`] seam
//! (#1118): the host half builds the engine and implements the trait, so the
//! concrete engine type is named on the host side only — the last upward
//! arrow, now trait-shaped.
//!
//! The split is enforced by a grep: no path under this directory may name the
//! tool framework outside `#[cfg(test)]`. That grep is the acceptance criterion
//! for #1111, and it is why the host adapters — not the runtime — carry every
//! `Tool`, `ToolResult`, `ToolRegistry` and `plan_gate` reference.
//!
//! # Surface (#1109)
//!
//! The `pub use` list below IS this module's surface: it is what the rest of
//! the crate — the host adapters above it, and a future extraction of this
//! module into its own crate — is allowed to name. Production code outside this
//! directory reaches items ONLY through that list.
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
pub(crate) mod ledger;
pub(crate) mod manager;
pub(crate) mod progress;
pub(crate) mod provider_pair;
pub(crate) mod reconcile;
pub(crate) mod resume;
pub(crate) mod runner;
pub(crate) mod spawn;
pub(crate) mod worktree;

pub use agent_type::{ALWAYS_EXCLUDED, map_deprecated_agent_type};
pub use manager::{DrainOutcome, ResolvedAgent, SubAgent, SubAgentManager, SubAgentState};
pub use provider_pair::{ChildPair, ProviderSource, child_pair};
pub use reconcile::reconcile_orphaned_agents;
pub use resume::{ResumeRun, start_resume};
pub use runner::{ChildRunner, ChildTurn, ChildTurnOutcome};
pub use spawn::{completion_message, live_cap_refusal};
// Internal helper: `pub(crate)` visibility means it cannot ride the `pub use`
// surface (E0364). It is re-exported at crate scope only, which is what
// `child_watchdog` needs to render a progress line.
pub(crate) use progress::snapshot_line;
// The same E0364 rule again: the silence clock's activity signal is a
// `pub(crate)` item, so it rides a `pub(crate) use` rather than the `pub use`
// surface. `child_watchdog` names it from here instead of reaching into the
// module, which is what keeps the surface list the only production path.
pub(crate) use progress::{Activity, activity_of};
// Same reason, and the same E0364 rule: `pub(crate)` cannot ride `pub use`.
// The host half reaches `resolve_child_dir` through its own module path, so
// this alias exists for the integration tests that drive it directly.
#[cfg(test)]
pub(crate) use resume::resolve_child_dir;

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

// ── Test-only re-exports of the host adapters ───────────────────────────────
//
// The integration tests under `src/tests/` were written against this module's
// pre-split surface, and the split must not churn seventeen test files for a
// rename. These aliases keep the paths they already use (`subagent::SpawnAgentTool`,
// `subagent::build_child_registry`, `subagent::notify::*`, …) resolving without
// putting a `#[cfg(test)]`-invisible production arrow from the runtime up to
// the adapters. Compiling without `cfg(test)` — the crate that ships, and the
// future runtime crate — never sees them.
#[cfg(test)]
pub(crate) use super::subagent_host::{
    AgentProgressTool, ReportProgressTool, ResumeAgentTool, SendInputTool, SessionNotifyTool,
    SpawnAgentTool, StopAgentTool, WaitAgentTool, brain, build_child_registry,
    build_child_registry_gated, notify,
};
