//! Input validation for the whole-plan delegation keys on `spawn_agent`
//! (#1182).
//!
//! `delegate_plan` is a GRANT: it is what turns a child's plan tool from a
//! refusal into a checklist pen. So the two keys have to be validated as a
//! PAIR, and validated BEFORE anything is created. A grant that silently
//! degraded into a plain worker would leave a child believing it owns a plan it
//! cannot touch, and a plan believing it is being driven while nobody holds it.
//! Both failures are silent, which is why the refusals are named and why these
//! tests exist.
//!
//! Every call here returns during input validation — before session creation,
//! the worktree cut and the spawn task — so no profile home, no manager slot
//! and no child are involved.

use crate::brain::tools::Tool;
use crate::brain::tools::ToolRegistry;
use crate::brain::tools::subagent::SpawnAgentTool;
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::r#trait::ToolExecutionContext;
use std::sync::Arc;

fn tool() -> SpawnAgentTool {
    SpawnAgentTool::new(
        Arc::new(SubAgentManager::new()),
        Arc::new(ToolRegistry::new()),
    )
}

/// The refusal text, from whichever half of `ToolResult` carries it.
fn refusal(result: &crate::brain::tools::ToolResult) -> String {
    format!(
        "{}|{}",
        result.output,
        result.error.clone().unwrap_or_default()
    )
}

/// `delegate_plan` with no `plan_session` is refused, and the refusal names
/// BOTH keys and the remedy — a model handed "invalid input" with no remedy
/// just retries the same call.
#[tokio::test]
async fn delegate_plan_without_a_plan_session_is_refused() {
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let result = tool()
        .execute(
            serde_json::json!({ "prompt": "drive the plan", "delegate_plan": true }),
            &ctx,
        )
        .await
        .expect("a validation refusal is a ToolResult, not a ToolError");

    assert!(
        !result.success,
        "a delegation with no plan to delegate must be refused"
    );
    let blob = refusal(&result);
    assert!(
        blob.contains("'plan_session'"),
        "the refusal must name the missing key: {blob}"
    );
    assert!(
        blob.contains("'delegate_plan'"),
        "the refusal must name the key that was set: {blob}"
    );
    assert!(
        blob.contains("drop `delegate_plan`") || blob.contains("drop 'delegate_plan'"),
        "the refusal must name the way out (spawn a plain worker instead): {blob}"
    );
}

/// A non-boolean `delegate_plan` is a hard error, not a default. The caller
/// asked for a specific grant; a type mistake must not hand it a different one.
#[tokio::test]
async fn a_non_boolean_delegate_plan_is_refused() {
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let plan_sid = uuid::Uuid::new_v4();
    let result = tool()
        .execute(
            serde_json::json!({
                "prompt": "drive the plan",
                "plan_session": plan_sid.to_string(),
                "delegate_plan": "yes please"
            }),
            &ctx,
        )
        .await
        .expect("a validation refusal is a ToolResult, not a ToolError");

    assert!(!result.success, "a string is not a delegation grant");
    let blob = refusal(&result);
    assert!(
        blob.contains("must be a boolean"),
        "the refusal must say what type was expected: {blob}"
    );
}

/// A malformed `plan_session` is a hard error too. Falling back to the child's
/// own session would let the worker run against an empty plan and report
/// success on nothing.
#[tokio::test]
async fn a_malformed_plan_session_is_refused() {
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let out = tool()
        .execute(
            serde_json::json!({
                "prompt": "drive the plan",
                "plan_session": "not-a-uuid",
                "delegate_plan": true
            }),
            &ctx,
        )
        .await;

    let blob = match out {
        Ok(result) => {
            assert!(
                !result.success,
                "a malformed plan session must not reach the spawn: {result:?}"
            );
            refusal(&result)
        }
        Err(e) => e.to_string(),
    };
    assert!(
        blob.contains("plan_session"),
        "the refusal must name the offending key: {blob}"
    );
}
