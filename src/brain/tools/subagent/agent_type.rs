//! Sub-agent role data: what a child must never inherit, and how the
//! deprecated typed `agent_type` values resolve.
//!
//! Typed agent roles (`AgentType`) were removed (#1173): a child is now
//! either read-restricted or not, decided solely by the parent's explicit
//! `read_only` grant at spawn time. The old per-type allow-lists and canned
//! system-prompt preambles are gone — a restricted child gets one factual
//! capability line instead of role-play text.
//!
//! This module holds only the DATA and the pure mapping. The registry wiring
//! that applies the read-only strips needs the tool framework (`catalog`,
//! `plan_gate`, `ToolRegistry`, `ToolSearchTool`) and therefore lives on the
//! host side, in `brain::tools::subagent_host::agent_type` (#1111). Keeping the
//! two apart is what lets the runtime stop naming `brain::tools` at all.
//!
//! Deprecated `agent_type` values from the typed API still resolve through
//! [`map_deprecated_agent_type`], which maps each known value to its
//! historical *effective* grant (Explore/Research were read-only; Plan carried
//! bash, so it was write-capable). Unknown values fail closed rather than
//! silently escalating to full write access.

/// Tools that sub-agents must NEVER have access to (prevents recursion / dangerous ops).
///
/// #129 (owner ruling C, 2026-09-07): `session_notify` and `suggest_options`
/// are in this list because a sub-agent IS a headless session — its only
/// user-visible output is the final message relayed by the harness
/// (proven live-fire 2026-09-07; a parked session_notify verdict dies with
/// the one-shot process). Children inherit the parent registry verbatim, so
/// an interactive parent's copies of these tools would leak into the child
/// without this strip.
pub const ALWAYS_EXCLUDED: &[&str] = &[
    "spawn_agent",
    // The three parent-side verbs. A child has no children of its own, so
    // `tell`, `cancel` and `status` could only ever fail — and a tool that can
    // only fail is schema noise on every child request. (`status` also renders
    // the ledger, which a child must not read for a SIBLING; it is scoped by
    // parent session, so a child holding it would see nothing new anyway.)
    "tell",
    "cancel",
    "status",
    "evolve",
    "session_notify",
    "suggest_options",
    // `report_progress` is excluded for a different reason: it is never
    // inherited, only built. Every level of the child-registry build registers a
    // fresh instance, so excluding the name here means the instance a child
    // holds is always the one created at ITS level — one construction site to
    // reason about, rather than an implicit reliance on the tool happening to
    // be stateless.
    "report_progress",
];

/// Resolve a deprecated `agent_type` string to its historical effective grant.
///
/// Returns `Ok(read_only)` where `read_only` reflects what the old typed role
/// actually allowed, or `Err(explanation)` for unrecognized values — failing
/// closed so a typo'd type can never silently become a full-write child.
///
/// Every call site MUST surface the deprecation loudly (warn log + schema-era
/// note in the spawn result); this function intentionally does not log, so
/// tests can assert on call-site behavior.
pub fn map_deprecated_agent_type(raw: &str) -> Result<bool, String> {
    match raw.trim().to_lowercase().as_str() {
        // Historically read-only roles (explore aliases included).
        "explore" | "search" | "find" | "research" | "web" | "lookup" => Ok(true),
        // Historically write-capable roles — note `plan` carried bash, so it
        // was NOT read-only despite its analysis-only description.
        "general" | "plan" | "architect" | "design" | "code" | "implement" | "write" => Ok(false),
        other => Err(format!(
            "Unknown agent_type '{other}'. Typed agent roles were removed \
             (#1173); pass read_only=true/false explicitly instead."
        )),
    }
}
