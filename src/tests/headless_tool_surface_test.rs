//! #129 — headless tool-surface honesty (owner-ruled design, issue body).
//!
//! Pins the three layers of the headless gate:
//! (a) the headless registry lacks `session_notify` + `suggest_options`,
//! (b) the interactive registry keeps them,
//! (c) both tools hard-error when invoked with a headless context
//!     (belt-and-braces backstop),
//! (d) the headless preamble is a standalone const and the registry gate
//!     documentation matches the owner ruling C (sub-agents always headless:
//!     both tools in ALWAYS_EXCLUDED).

use crate::brain::tools::Tool;
use crate::brain::tools::catalog;
use crate::brain::tools::error::ToolError;
use crate::brain::tools::registry::ToolRegistry;
use crate::brain::tools::subagent::ALWAYS_EXCLUDED;
use crate::brain::tools::r#trait::ToolExecutionContext;
use crate::brain::tools::{session, subagent, suggest_options::SuggestOptionsTool};
use crate::cli::tool_setup::{HEADLESS_PREAMBLE, register_core_agent_tools};
use crate::config::Config;
use crate::db::Database;
use serde_json::json;
use std::sync::Arc;

async fn build_registry(headless: bool) -> (Arc<ToolRegistry>, ()) {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");
    let config = Config::default();
    let registry = Arc::new(ToolRegistry::new());
    let _m = register_core_agent_tools(&registry, &db, &config, headless);
    (registry, ())
}

/// (a) Headless registry: both interactive-only tools absent.
#[tokio::test]
async fn headless_registry_lacks_session_notify_and_suggest_options() {
    let (registry, _) = build_registry(true).await;
    assert!(
        !registry.has_tool("session_notify"),
        "session_notify must NOT be registered headless (#129): a one-shot \
         process cannot flush a parked notification"
    );
    assert!(
        !registry.has_tool("suggest_options"),
        "suggest_options must NOT be registered headless (#129): it renders \
         nowhere without a TUI/channel handler"
    );
    // Sanity: the core set is still intact on the headless path.
    assert!(
        registry.has_tool("bash") && registry.has_tool("read_file"),
        "core tools must remain registered headless"
    );
}

/// (b) Interactive registry: both tools present.
#[tokio::test]
async fn interactive_registry_keeps_session_notify_and_suggest_options() {
    let (registry, _) = build_registry(false).await;
    assert!(
        registry.has_tool("session_notify"),
        "interactive registry must keep session_notify"
    );
    assert!(
        registry.has_tool("suggest_options"),
        "interactive registry must keep suggest_options"
    );
}

/// (c) Belt-and-braces: both tools hard-error on a headless context.
#[tokio::test]
async fn interactive_only_tools_hard_error_on_headless_context() {
    let mut ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    ctx.headless = true;

    let suggest_err = <SuggestOptionsTool as Tool>::execute(
        &SuggestOptionsTool,
        json!({ "options": ["Go", "Stop"] }),
        &ctx,
    )
    .await
    .expect_err("suggest_options must hard-error headless (#129)");
    assert!(
        matches!(suggest_err, ToolError::Execution(ref m) if m.contains("not available headless")),
        "suggest_options headless error must be a loud ToolError, got: {suggest_err:?}"
    );

    let notify_err = <session::SessionNotifyTool as Tool>::execute(
        &session::SessionNotifyTool,
        json!({ "target_session": uuid::Uuid::new_v4().to_string(), "text": "hi" }),
        &ctx,
    )
    .await
    .expect_err("session_notify must hard-error headless (#129)");
    assert!(
        matches!(notify_err, ToolError::Execution(ref m) if m.contains("not available headless")),
        "session_notify headless error must be a loud ToolError, got: {notify_err:?}"
    );
}

/// (c, cont.) Interactive context: no guard trip — suggest_options proceeds
/// past the headless check (it fails later on missing progress sink or
/// returns a normal verdict, but NEVER with the headless error).
#[tokio::test]
async fn suggest_options_does_not_trip_guard_on_interactive_context() {
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let result = <SuggestOptionsTool as Tool>::execute(
        &SuggestOptionsTool,
        json!({ "options": ["Go"] }),
        &ctx,
    )
    .await;
    match result {
        Err(ToolError::Execution(m)) if m.contains("not available headless") => {
            panic!("headless guard must not fire on an interactive context")
        }
        _ => {} // normal path (verdict or unrelated error) is fine
    }
}

/// (d) Preamble content + sub-agent surface law.
#[test]
fn headless_preamble_names_the_final_message_law() {
    assert!(
        HEADLESS_PREAMBLE.contains("HEADLESS"),
        "preamble must identify the surface"
    );
    assert!(
        HEADLESS_PREAMBLE.to_lowercase().contains("final message"),
        "preamble must carry the final-message self-containedness law"
    );
    // AGENTS.md was deliberately NOT touched (owner design): the preamble is
    // the ONLY vehicle for the headless-scoped rule.
    assert!(
        HEADLESS_PREAMBLE.contains("session_notify")
            && HEADLESS_PREAMBLE.contains("suggest_options"),
        "preamble must warn the model off the two unavailable tools"
    );
}

/// Owner ruling C: sub-agents are ALWAYS headless — both tools sit in
/// ALWAYS_EXCLUDED, so build_child_registry strips them even from an
/// interactive parent's registry.
#[test]
fn child_registry_strips_interactive_only_tools() {
    assert!(
        ALWAYS_EXCLUDED.contains(&"session_notify"),
        "session_notify must be in ALWAYS_EXCLUDED (ruling C)"
    );
    assert!(
        ALWAYS_EXCLUDED.contains(&"suggest_options"),
        "suggest_options must be in ALWAYS_EXCLUDED (ruling C)"
    );

    // Simulate an interactive parent registry carrying both tools.
    let parent = ToolRegistry::new();
    parent.register(Arc::new(session::SessionNotifyTool));
    parent.register(Arc::new(SuggestOptionsTool));
    let mgr = Arc::new(subagent::SubAgentManager::new());
    let child = subagent::build_child_registry(&parent, &mgr);
    assert!(
        !child.has_tool("session_notify") && !child.has_tool("suggest_options"),
        "child registry must strip interactive-only tools regardless of parent surface"
    );
}

/// (a, v0.4.98 owner ruling) The headless lazy-catalog ROSTER must not
/// advertise the interactive-only pair: the registry gate removes them, so a
/// roster that still names them promises a capability the surface lacks.
///
/// 2026-12-03: BOTH names are CORE now (`session_notify` by the owner order
/// "Task list and session notify must be in the core tool set",
/// `suggest_options` long before it), so neither appears in an inventory group
/// and the roster lists neither on ANY surface. The headless exclusion that
/// matters is the REGISTRATION gate in `tool_setup.rs`, pinned by
/// `headless_registry_lacks_session_notify_and_suggest_options` above. What
/// this test still pins is that no roster mentions either name — the roster is
/// names-only for EXTENDED tools, and a core name leaking into it would be the
/// contradiction `tool_inventory_names_are_extended_not_core` rejects.
#[test]
fn headless_roster_excludes_interactive_only_tools() {
    let headless = catalog::tool_access_prompt(true);
    assert!(
        !headless.contains("session_notify"),
        "headless roster must not advertise session_notify (v0.4.98 ruling a)"
    );
    assert!(
        !headless.contains("suggest_options"),
        "headless roster must not advertise suggest_options (v0.4.98 ruling a)"
    );
    // Sanity: the filter must not gut the roster — a real headless-reachable
    // tool still shows.
    //
    // #1137 made `tell`/`cancel`/`status` CORE, and 2026-12-03 did the same to
    // `session_notify`, so the `agents` inventory group has no members left and
    // was removed. Nothing from that surface can prove the roster is not
    // gutted, so pin it with surviving groups instead.
    assert!(
        headless.contains("cron_manage") && headless.contains("browser_navigate"),
        "headless roster must still carry real extended tools from other groups"
    );
    assert!(
        !headless.contains("tell") && !headless.contains("status") && !headless.contains("cancel"),
        "the agents verbs are CORE now (#1137): core schemas ship, so no roster \
         advertises them on any surface. Roster:\n{headless}"
    );

    // The roster only prints EXTENDED groups, and both tools are CORE now, so
    // the interactive roster must NOT name either one. (It used to carry
    // `session_notify` verbatim; the 2026-12-03 owner order promoted it to
    // CORE_TOOLS and it left the inventory with the now-empty `agents` group.)
    let interactive = catalog::tool_access_prompt(false);
    assert!(
        !interactive.contains("session_notify"),
        "session_notify is CORE now (2026-12-03 owner order), so no roster names \
         it on either surface — its headless exclusion is a REGISTRATION gate, \
         not a roster filter. Roster:\n{interactive}"
    );
    // Pin the structural truth instead of a string the roster never contained.
    assert!(
        catalog::CORE_TOOLS.contains(&"suggest_options")
            && catalog::CORE_TOOLS.contains(&"session_notify"),
        "both interactive-only tools are CORE and therefore absent from every roster"
    );
}
