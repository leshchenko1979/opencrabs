//! Budget fill: static overhead without anchor, skip overhead with anchor (#context-fill).

use crate::brain::agent::context::AgentContext;
use crate::brain::agent::service::AgentService;
use crate::brain::provider::Message;
use crate::brain::tools::registry::ToolRegistry;
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::{MockProvider, MockTool};
use std::sync::Arc;
use uuid::Uuid;

#[test]
fn budget_token_count_adds_overhead_without_anchor() {
    let session_id = Uuid::new_v4();
    let mut ctx = AgentContext::new(session_id, 200_000);
    ctx.add_message(Message::user("hello".to_string()));
    assert_eq!(ctx.budget_token_count(12_000), ctx.token_count + 12_000);
}

#[test]
fn budget_token_count_ignores_overhead_with_anchor() {
    let session_id = Uuid::new_v4();
    let mut ctx = AgentContext::new(session_id, 200_000);
    ctx.add_message(Message::user("hello".to_string()));
    let local = ctx.token_count;
    ctx.record_provider_reported_tokens(local + 50_000);
    assert_eq!(ctx.budget_token_count(12_000), ctx.effective_token_count());
}

/// #1030: the two 65% gates (spawn an idle consolidation, apply one) must read
/// ONE numerator. `context_usage_pct()` is `effective_token_count() / max_tokens`
/// and drops `static_overhead`, so while un-anchored the spawn gate used to
/// measure a smaller fill than the apply gate for the very same context. This
/// pins the two numbers apart so a future edit cannot quietly re-conflate them.
#[test]
fn budget_usage_pct_counts_overhead_that_context_usage_pct_drops() {
    let session_id = Uuid::new_v4();
    let mut ctx = AgentContext::new(session_id, 100_000);
    ctx.add_message(Message::user("hello".to_string()));
    ctx.token_count = 60_000;

    // The un-anchored window: the apply side counts the static request
    // overhead, `context_usage_pct()` does not.
    assert!(ctx.provider_token_anchor.is_none());
    assert!((ctx.context_usage_pct() - 60.0).abs() < 1e-9);
    assert!((ctx.budget_usage_pct(8_000) - 68.0).abs() < 1e-9);

    // Once the provider has reported, the overhead is already inside its count
    // and the two bases converge — which is why the divergence was a
    // first-turn-only window.
    let local = ctx.token_count;
    ctx.record_provider_reported_tokens(local + 50_000);
    assert!((ctx.budget_usage_pct(8_000) - ctx.context_usage_pct()).abs() < 1e-9);
}

/// A zero window reports 100% from the budget helper, matching the divisor
/// guards at the gate sites instead of producing NaN.
#[test]
fn budget_usage_pct_reports_full_on_a_zero_window() {
    let session_id = Uuid::new_v4();
    let ctx = AgentContext::new(session_id, 0);
    assert_eq!(ctx.budget_usage_pct(0), 100.0);
}

#[tokio::test]
async fn tool_schema_tokens_for_session_counts_sent_tool_schemas() {
    let provider = Arc::new(MockProvider);
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());

    let bare = AgentService::new_for_test(provider.clone(), context.clone())
        .await
        .with_system_brain("Brain.".to_string());

    let session_id = Uuid::new_v4();
    let registry = Arc::new(ToolRegistry::new());
    registry.register(Arc::new(MockTool));
    let mut config = crate::config::Config::default();
    config.agent.approval_policy = "ask".to_string();
    config.agent.lazy_tools = false;
    let with_tools = AgentService::new(provider, context, &config)
        .await
        .with_system_brain("Brain.".to_string())
        .with_tool_registry(registry);
    let base_bare = bare.tool_schema_tokens_for_session(session_id);
    let base_tools = with_tools.tool_schema_tokens_for_session(session_id);

    // #1253: the system brain is NOT in this term. It is already inside
    // `AgentContext::token_count`, so a brain-only service with no tools must
    // report exactly zero — that is what stops the gate charging it twice.
    assert_eq!(
        base_bare, 0,
        "a brain-only service sends no schemas and must report 0, got {base_bare}"
    );
    assert!(
        base_tools > base_bare,
        "session tool schemas ({base_tools}) must exceed brain-only ({base_bare})"
    );
}

/// A tool whose schema is big enough that the two encodings' gap dwarfs the
/// `+ 4` style constants in the arithmetic — the #1063 test needs a schema
/// term, and the brain can no longer supply one (#1253 removed it).
struct BigSchemaTool;

#[async_trait::async_trait]
impl crate::brain::tools::Tool for BigSchemaTool {
    fn name(&self) -> &str {
        "big_schema_tool"
    }

    fn description(&self) -> &str {
        "big"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "notes": {
                    "type": "string",
                    "description":
                        "compactionTargetPct backpressureCeilingPct preTruncatePct ".repeat(50),
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<crate::brain::tools::r#trait::ToolCapability> {
        vec![]
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: &crate::brain::tools::ToolExecutionContext,
    ) -> crate::brain::tools::error::Result<crate::brain::tools::ToolResult> {
        Ok(crate::brain::tools::ToolResult::success("ok".to_string()))
    }
}

/// #1063: the static overhead half of the gate's numerator is counted at the
/// session's own model, not with one global cl100k tokenizer.
///
/// Behavioural, through the real function. Since #1253 the static overhead is
/// the schema term alone, so the schema is what this isolates: one registry
/// with one big-schema tool, the same registry for both sessions, and only the
/// session's model differs. A cl100k-only implementation cannot produce the
/// o200k number for the Claude session.
#[tokio::test]
async fn tool_schema_tokens_for_session_counts_at_the_sessions_model() {
    use crate::brain::tokenizer::{count_tokens, count_tokens_for_model};
    use crate::brain::tools::Tool as _;

    const CLAUDE: &str = "claude-opus-4-7";

    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let service_context = ServiceContext::new(db.pool().clone());

    let registry = Arc::new(ToolRegistry::new());
    registry.register(Arc::new(BigSchemaTool));

    let mut config = crate::config::Config::default();
    config.agent.approval_policy = "ask".to_string();
    // lazy_tools would filter the non-core test tool out of the sent set.
    config.agent.lazy_tools = false;
    let service = AgentService::new(Arc::new(MockProvider), service_context, &config)
        .await
        .with_tool_registry(registry);

    let claude_session = Uuid::new_v4();
    let gpt_session = Uuid::new_v4();
    service.set_session_model(claude_session, CLAUDE.to_string());
    service.set_session_model(gpt_session, "gpt-4o".to_string());

    // The exact schemas the request would carry — one tool, so the registry's
    // map ordering cannot vary the serialization.
    let sent = vec![crate::brain::provider::Tool {
        name: "big_schema_tool".to_string(),
        description: "big".to_string(),
        input_schema: BigSchemaTool.input_schema(),
    }];
    let json = serde_json::to_string(&sent).unwrap();

    let claude_schemas = service.tool_schema_tokens_for_session(claude_session);
    let gpt_schemas = service.tool_schema_tokens_for_session(gpt_session);

    assert_eq!(
        gpt_schemas as usize,
        count_tokens(&json),
        "a GPT session must count its schemas with cl100k_base"
    );
    assert_eq!(
        claude_schemas as usize,
        count_tokens_for_model(&json, CLAUDE),
        "a Claude session must count its schemas with o200k_base (#1063)"
    );
    assert!(
        claude_schemas < gpt_schemas,
        "the mechanism, as a number: o200k={claude_schemas}, cl100k={gpt_schemas}"
    );
}

/// #1253, the defect itself: `budget_token_count` charged the system brain
/// twice while the provider anchor was unset — once inside
/// `AgentContext::token_count` (the tool loop adds the brain at turn start)
/// and again inside the static overhead. On the measured session that was
/// 18,643 tokens / 9.32 points of a 200,000-token window.
///
/// Pins the numerator to `messages + brain + schemas`: the brain exactly once.
#[tokio::test]
async fn budget_token_count_does_not_charge_the_brain_twice() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let service_context = ServiceContext::new(db.pool().clone());

    let registry = Arc::new(ToolRegistry::new());
    registry.register(Arc::new(MockTool));
    let mut config = crate::config::Config::default();
    config.agent.approval_policy = "ask".to_string();
    config.agent.lazy_tools = false;
    let service = AgentService::new(Arc::new(MockProvider), service_context, &config)
        .await
        .with_tool_registry(registry);

    let session_id = Uuid::new_v4();
    // Both halves of the numerator must be counted in the same vocabulary
    // (#1063), so the service is told the same model the context was built at.
    service.set_session_model(session_id, "gpt-4o".to_string());
    let brain = "Brain.".to_string();
    let mut ctx = AgentContext::new(session_id, 200_000)
        .with_model("gpt-4o")
        .with_system_brain(brain.clone());
    ctx.add_message(Message::user("hello".to_string()));

    // The brain is already inside token_count, counted once.
    let brain_tokens = AgentContext::estimate_tokens_for(&brain, &ctx.model);
    assert!(
        ctx.token_count > brain_tokens,
        "token_count ({}) must already carry the brain ({brain_tokens}) plus the message",
        ctx.token_count
    );

    assert!(ctx.provider_token_anchor.is_none());
    let overhead = service.static_overhead_for_session(session_id, &ctx);
    let schemas = service.tool_schema_tokens_for_session(session_id) as usize;
    assert!(
        schemas > 0,
        "the registered tool must contribute a schema term"
    );

    assert_eq!(
        overhead, schemas,
        "the static overhead is the schema term alone, never the brain"
    );
    assert_eq!(
        ctx.budget_token_count(overhead),
        ctx.token_count + schemas,
        "the gate numerator is messages + brain + schemas"
    );
    assert_ne!(
        ctx.budget_token_count(overhead),
        ctx.token_count + brain_tokens + schemas,
        "charging the brain a second time is the #1253 defect"
    );

    // Once the provider reports, its count already includes the schemas and
    // the overhead term must drop to zero rather than be added on top.
    let local = ctx.token_count;
    ctx.record_provider_reported_tokens(local + 50_000);
    assert_eq!(
        service.static_overhead_for_session(session_id, &ctx),
        0,
        "an anchored context carries the schemas in the provider's own count"
    );
}
