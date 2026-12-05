//! Step 2 + step 6 of the capability-gated preamble: the flag is resolved from
//! the REGISTRY at attach time, and a headless session that holds `spawn_agent`
//! still gets the delegation law.
//!
//! Ordering is the whole point of this file. `channels/factory.rs` calls
//! `with_brain_rebuild` first and attaches the registry afterwards, so a
//! construction-time `has_tool` read would see nothing and gate nothing —
//! silently. These tests drive the same order and assert the flip lands.

use crate::brain::agent::BrainRebuild;
use crate::brain::agent::service::AgentService;
use crate::brain::prompt_builder::BrainLoader;
use crate::brain::tools::registry::ToolRegistry;
use crate::brain::tools::{Tool, ToolExecutionContext, ToolResult};
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

/// A stub whose only job is to make `has_tool("spawn_agent")` true. The real
/// `SpawnAgentTool` would drag a manager and its watchdog into a unit test for
/// no gain: the gate reads the NAME, not the implementation.
struct StubSpawnAgent;

#[async_trait]
impl Tool for StubSpawnAgent {
    fn name(&self) -> &str {
        "spawn_agent"
    }

    fn description(&self) -> &str {
        "stub"
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    fn capabilities(&self) -> Vec<crate::brain::tools::ToolCapability> {
        vec![]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolExecutionContext,
    ) -> crate::brain::tools::Result<ToolResult> {
        Ok(ToolResult::success("stub".to_string()))
    }
}

/// A brain dir with one file whose mtime is well past `UNIX_EPOCH`, so the
/// cache-invalidation path in `set_can_spawn_agent` is observable: with an
/// empty dir `brain_files_mtime()` already returns `UNIX_EPOCH`, which equals
/// the reset value and would mask a missing invalidation.
///
/// The body is a unique token on purpose. Asserting a word like "personality"
/// would pass on the `--- SOUL.md (personality) ---` label alone, i.e. even if
/// the file body never loaded — a vacuous pass on "a disk render happened".
fn brain_dir() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("SOUL.md"), SOUL_BODY).unwrap();
    touch(&dir, 1_000_000_000);
    dir
}

/// Unique to the temp brain, so `contains(SOUL_BODY)` proves the file was read.
const SOUL_BODY: &str = "PROMPT_GATE_SOUL_BODY";

/// Stamp `SOUL.md` with a known mtime, so a render made before this call is
/// stale and the next `render()` reads disk instead of serving the seed.
fn touch(dir: &TempDir, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(dir.path().join("SOUL.md"))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

const TAIL: &str = "Sub-agents ride the same rails";

async fn service(dir: &TempDir) -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let svc = AgentService::new_for_test(Arc::new(MockProvider), context)
        .await
        .with_brain_rebuild(
            BrainLoader::new(dir.path().to_path_buf()),
            None,
            true,
            false,
        );
    // `new_for_test` carries no startup brain, so the seed is the empty string.
    // Make it stale before returning: otherwise the first `render()` returns
    // "" and a `!contains(TAIL)` assertion passes without the gate ever
    // running — a vacuous pass on the very property under test.
    touch(dir, 1_000_000_030);
    svc
}

/// Step 2: `with_tool_registry` resolves the flag, in both directions, on the
/// ordering the channel factory actually uses (rebuild first, registry after).
#[tokio::test]
async fn with_tool_registry_flips_the_flag_both_ways() {
    let dir = brain_dir();

    // Registry WITHOUT spawn_agent → closed.
    let closed = service(&dir)
        .await
        .with_tool_registry(Arc::new(ToolRegistry::new()));
    let closed_render = closed.brain_rebuild().expect("handle").render();
    assert!(
        !closed_render.contains(TAIL),
        "a registry without spawn_agent must gate the tail out, got:\n{closed_render}"
    );

    // Registry WITH spawn_agent → open.
    let registry = ToolRegistry::new();
    registry.register(Arc::new(StubSpawnAgent));
    let open = service(&dir).await.with_tool_registry(Arc::new(registry));
    let open_render = open.brain_rebuild().expect("handle").render();
    assert!(
        open_render.contains(TAIL),
        "a registry holding spawn_agent must render the tail, got:\n{open_render}"
    );
}

/// Step 2's fail-closed default: a handle whose registry has not been attached
/// is closed, never open.
#[tokio::test]
async fn a_handle_without_a_registry_fails_closed() {
    let dir = brain_dir();
    let svc = service(&dir).await;
    let rendered = svc.brain_rebuild().expect("handle").render();
    assert!(
        !rendered.contains(TAIL),
        "no registry ⇒ gate closed (a parent briefly missing delegation law is \
         recoverable; a child told to spawn is not), got:\n{rendered}"
    );
}

/// Step 1's cache contract: flipping the capability invalidates a render made
/// under the old value, so the warm path cannot serve stale text.
#[tokio::test]
async fn flipping_the_flag_invalidates_the_cached_render() {
    let dir = brain_dir();
    let mut rebuild = BrainRebuild::new(
        BrainLoader::new(dir.path().to_path_buf()),
        None,
        true,
        false,
        "SEED".to_string(),
        None,
        false,
    );

    // Force a disk render first (the seed is served until a file changes).
    touch(&dir, 1_000_000_060);
    let closed = rebuild.render();
    assert!(closed.contains(SOUL_BODY));
    assert!(!closed.contains(TAIL), "flag is false at construction");

    // Flip true. If the cache were not dropped, the warm path would return the
    // closed render verbatim and the flip would be invisible.
    rebuild.set_can_spawn_agent(true);
    let opened = rebuild.render();
    assert!(
        opened.contains(TAIL),
        "set_can_spawn_agent must invalidate the cached render, got:\n{opened}"
    );

    // And back off again.
    rebuild.set_can_spawn_agent(false);
    let reclosed = rebuild.render();
    assert!(
        !reclosed.contains(TAIL),
        "flipping back must drop the tail, got:\n{reclosed}"
    );
}

/// Step 6: `headless` is a DIFFERENT gate. A cron session is headless yet may
/// hold `spawn_agent`, so the delegation law must still reach it. The gate keys
/// on the tool, never on `headless`.
///
/// That `register_core_agent_tools(headless = true)` really does yield
/// `spawn_agent` is pinned by the end-to-end test at the bottom of this file,
/// and next door in
/// `cron_tool_registry_test::headless_registration_still_yields_spawn_agent`.
/// The stub is used HERE so the pure gate logic is readable without a real
/// registration in the way; the end-to-end test pays the registration cost
/// once, deliberately.
#[tokio::test]
async fn headless_with_spawn_agent_still_gets_the_delegation_law() {
    let dir = brain_dir();
    let registry = ToolRegistry::new();
    registry.register(Arc::new(StubSpawnAgent));

    let svc = service(&dir)
        .await
        .with_tool_registry(Arc::new(registry))
        .with_headless(true);

    let rendered = svc.brain_rebuild().expect("handle").render();
    assert!(
        rendered.contains(TAIL),
        "a headless session holding spawn_agent is still a spawning parent, \
         got:\n{rendered}"
    );
    assert!(
        rendered.contains("never a longer timeout"),
        "the delegation rule, not only the roster paragraph, must reach it"
    );
}

/// The mirror: a headless session WITHOUT the tool gets no tail, so the gate is
/// really the registry and not "not headless".
#[tokio::test]
async fn headless_without_spawn_agent_gets_no_delegation_law() {
    let dir = brain_dir();
    let svc = service(&dir)
        .await
        .with_tool_registry(Arc::new(ToolRegistry::new()))
        .with_headless(true);
    let rendered = svc.brain_rebuild().expect("handle").render();
    assert!(!rendered.contains(TAIL), "got:\n{rendered}");
}

/// Step 6, end to end and with NO stub: a registry built by the real
/// `register_core_agent_tools(headless = true)`, resolved through the real
/// `with_tool_registry`, rendered by the real builder.
///
/// The stub tests above prove the BOOL gates the paragraph — that is step 3.
/// This one proves the thing step 6 exists for: that a headless session really
/// does hold `spawn_agent`, so the premise feeding the gate is true, and that
/// the delegation law therefore reaches a cron session. Both halves in one
/// function on purpose: the registration and the render are one claim, and
/// splitting them is how a later change to either half goes unnoticed.
///
/// This is the leg that reddens if someone moves `SpawnAgentTool` inside a
/// `!headless` block. Nothing else in the tree would: the preamble would just
/// silently lose the delegation law for every cron session.
#[tokio::test]
async fn a_real_headless_registry_carries_the_delegation_law_end_to_end() {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");
    let config = crate::config::Config::default();

    let registry = Arc::new(ToolRegistry::new());
    let _manager = crate::cli::tool_setup::register_core_agent_tools(&registry, &db, &config, true);

    // The premise the gate reads. `spawn_agent` is registered OUTSIDE both
    // `!headless` blocks, so a cron job is still a spawning parent.
    assert!(
        registry.has_tool("spawn_agent"),
        "headless registration must still yield spawn_agent"
    );
    // And the interactive-only pair really was filtered, which proves the
    // `true` above reached the filter instead of being ignored — without this
    // the test would pass against a registration that took no headless flag.
    assert!(
        !registry.has_tool("session_notify"),
        "headless must still exclude the interactive-only tools"
    );

    // Now the real builder path: `with_tool_registry` is where
    // `set_can_spawn_agent(has_tool(..))` is reached.
    let dir = brain_dir();
    let svc = service(&dir).await.with_tool_registry(registry);
    let rendered = svc.brain_rebuild().expect("handle").render();

    assert!(
        rendered.contains(TAIL),
        "a headless session holding spawn_agent must be shown the delegation \
         law — this is the regression step 6 exists to catch, got:\n{rendered}"
    );
}
