use crate::brain::tools::Tool;
use crate::brain::tools::ToolExecutionContext;
use crate::brain::tools::index_search::*;
use tokio;

#[test]
fn test_tool_metadata() {
    let tool = IndexSearchTool;
    assert_eq!(tool.name(), "index_search");
    assert!(!tool.requires_approval());
}

#[tokio::test]
async fn test_empty_query() {
    let tool = IndexSearchTool;
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let result = tool
        .execute(serde_json::json!({"query": ""}), &ctx)
        .await
        .unwrap();
    assert!(!result.success);
}
