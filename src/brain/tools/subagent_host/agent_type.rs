//! Sub-agent tool-registry construction — the HOST half of the role wiring.
//!
//! Building a child's registry is a tool-framework job: it needs
//! [`ToolRegistry`], `catalog` and `plan_gate`, and it must RE-BIND
//! [`ToolSearchTool`]. None of those may cross into the sub-agent runtime, so
//! this lives above it (#1111). The pure data it depends on —
//! [`ALWAYS_EXCLUDED`] and `map_deprecated_agent_type` — stays in
//! [`subagent::agent_type`](crate::brain::tools::subagent::agent_type).
//!
//! A restricted child gets its tool set from
//! [`restrict_registry_to_read_only`](crate::brain::tools::plan_gate::restrict_registry_to_read_only)
//! (#649).

use crate::brain::agent::service::work_status::AgentGrant;
use crate::brain::tools::catalog;
use crate::brain::tools::plan_gate;
use crate::brain::tools::registry::ToolRegistry;
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::subagent::agent_type::ALWAYS_EXCLUDED;
use crate::brain::tools::subagent_host::progress::ReportProgressTool;
use crate::brain::tools::tool_search::ToolSearchTool;
use std::sync::Arc;
use uuid::Uuid;

/// Build the child registry a sub-agent actually runs with (#1075, #1079).
///
/// ONE constructor for both registry-build sites — a fresh spawn and a child
/// started again by `tell`. Both defects this closes were the same shape: a
/// site that re-derived one of the two restrictions and forgot the other.
///
/// - The spawn path applied the #649 Editing-parent strip but recorded a grant
///   built from the caller's `read_only` alone, so the strip was invisible to
///   the resume path (#1079).
/// - The resume path then rebuilt from that grant alone, so a spawn-time strip
///   vanished on resume (#1079).
///
/// Order is load-bearing and matches the documented precedence: the base
/// child registry, then the caller's `read_only` grant, then the
/// Editing-parent strip. The two strips are idempotent (both driven by the
/// same `read_only` hint), so stacking them can only narrow, never widen.
///
/// `governing_session` is whose plan state decides the second strip — the
/// spawning session, or on resume the child's recorded parent — NOT the
/// child's own session, which is fresh and resolves to `NoPlan`.
///
/// `is_plan_review_worker` is the typed #155 exception. It is a parameter of
/// type `bool` fed from a deliberate grant field, never a comparison against
/// the model-authored `label`.
pub async fn build_child_registry_gated(
    parent: &ToolRegistry,
    manager: &Arc<SubAgentManager>,
    governing_session: Uuid,
    grant: &AgentGrant,
    is_plan_review_worker: bool,
) -> Arc<ToolRegistry> {
    let child = build_child_registry(parent, manager);

    // The caller's explicit grant (#1173): a read-only child stays read-only
    // for its whole life, every resume included.
    if grant.read_only {
        plan_gate::restrict_registry_to_read_only(&child);
        tracing::info!(
            "Child registry restricted to read-only: the spawn granted \
             read_only=true (#1173)"
        );
    }

    // #649: a child of a Plan-mode Editing parent must be read-only. The child
    // runs under a fresh session that resolves to NoPlan, so the per-call plan
    // gate never fires for it — this registry strip is the only thing standing
    // between it and the parent's write-freeze.
    if plan_gate::editing_parent_strips(governing_session, is_plan_review_worker).await {
        plan_gate::restrict_registry_to_read_only(&child);
        tracing::info!(
            "Child registry restricted to read-only: the governing session \
             {governing_session} is in Plan-mode Editing (#649)"
        );
    }

    child
}

/// Build a child registry from the parent's, minus recursive/dangerous tools.
///
/// This is the FULL-access child baseline. Callers do NOT use this directly to
/// build a child's registry any more (#1075, #1079) — they call
/// [`build_child_registry_gated`], which applies the caller's `read_only` grant
/// and the Editing-parent strip on top of this baseline in one place.
///
/// Returns an [`Arc`] because callers hand the registry to `AgentService`
/// wrapped anyway — and because [`ToolSearchTool`] must be RE-BOUND to this
/// child Arc (#1210): the parent's search-tool instance captured the parent's
/// registry at construction. Copying that instance here made a child's
/// `tool_search` activate schemas in the PARENT's registry under the child's
/// session id, while the child's request builder read active tools from its
/// OWN registry — so a discovered tool's schema never rode on the child's
/// next request, and well-behaved models looped re-searching forever instead
/// of emitting calls for undeclared tools (observed live on two models across
/// two providers; see upstream #1210). Re-binding per level also keeps the
/// fix correct for nested spawns: each generation's search tool points at
/// its own registry.
pub fn build_child_registry(
    parent: &ToolRegistry,
    manager: &Arc<SubAgentManager>,
) -> Arc<ToolRegistry> {
    let child = Arc::new(ToolRegistry::new());

    for name in parent.list_tools() {
        if ALWAYS_EXCLUDED.contains(&name.as_str()) {
            continue;
        }

        if name == catalog::TOOL_SEARCH_NAME {
            // Fresh instance bound to THIS registry, so the child's searches
            // land where the child's requests read (#1210).
            // Bound WEAKLY: the registry owns this tool, so handing it a
            // strong Arc back closes a registry -> tool -> registry cycle and
            // the child registry is never freed. One leaked registry per
            // spawn is a steep price for the rebinding.
            child.register(Arc::new(ToolSearchTool::new(&child)));
            continue;
        }

        if let Some(tool) = parent.get(&name) {
            child.register(tool);
        }
    }

    // #852: the child's own channel back to the parent. Registered AFTER the
    // copy loop and never inherited from the parent, because the tool resolves
    // its agent id from the calling session — a copy taken from an ancestor's
    // registry would bind a grandchild's reports to the child's ledger.
    child.register(Arc::new(ReportProgressTool::new(manager.clone())));

    child
}
