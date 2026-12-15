//! `#[tool]` 宏生成的工具可以注册进 harness 的 `Toolkit` 并被真实执行路径调用（CORE-14 接线）。

use std::sync::Arc;

use agentscope_core::message::{JsonMap, ToolResultState};
use agentscope_core::tool::{ToolExecutionContext, Toolkit};
use agentscope_harness::tool;
use serde_json::json;

/// 把数值加一。
#[tool(description = "把数值加一")]
async fn bump(value: i64) -> String {
    tokio::task::yield_now().await;
    format!("{}", value + 1)
}

/// 把数值翻倍。
#[tool]
fn double(value: i64) -> String {
    format!("{}", value * 2)
}

fn args(value: serde_json::Value) -> JsonMap {
    value.as_object().expect("object arguments").clone()
}

#[test]
fn macro_generated_tools_register_on_the_harness_toolkit() {
    let toolkit = Toolkit::new();
    toolkit.register_tool(Arc::new(bump_tool()));
    toolkit.register_tool(Arc::new(double_tool()));

    let bump = toolkit.get_tool("bump").expect("bump is registered");
    assert_eq!(bump.description(), "把数值加一");
    assert_eq!(
        bump.parameters_schema()["properties"]["value"]["type"],
        json!("integer")
    );
    assert_eq!(bump.parameters_schema()["required"], json!(["value"]));
    assert!(toolkit.get_tool("double").is_some());
}

#[tokio::test]
async fn an_async_macro_tool_runs_through_the_toolkit() {
    let toolkit = Toolkit::new();
    toolkit.register_tool(Arc::new(bump_tool()));
    toolkit.register_tool(Arc::new(double_tool()));

    let bump = toolkit.get_tool("bump").expect("bump is registered");
    let result = bump
        .call(args(json!({"value": 41})), ToolExecutionContext::default())
        .await
        .expect("a macro tool call returns a result");
    assert_eq!(result.final_state(), ToolResultState::Success);
    assert_eq!(result.text_content(), "42");

    let double = toolkit.get_tool("double").expect("double is registered");
    let result = double
        .call(args(json!({"value": 21})), ToolExecutionContext::default())
        .await
        .expect("a macro tool call returns a result");
    assert_eq!(result.final_state(), ToolResultState::Success);
    assert_eq!(result.text_content(), "42");
}
