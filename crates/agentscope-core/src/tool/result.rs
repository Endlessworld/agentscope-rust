//! Tool result conversion and tool-result message building.
//! Mirrors `io.agentscope.core.tool.{ToolResultConverter, DefaultToolResultConverter, ToolResultMessageBuilder}`.
use crate::message::{
    ContentBlock, Msg, MsgBuilder, MsgRole, ToolResultBlock, ToolResultState, ToolUseBlock,
};

/// Converts a raw tool return value into a [`ToolResultBlock`].
///
/// Custom implementations can override how results are serialized, filtered or
/// compressed before being presented to the model.
pub trait ToolResultConverter: Send + Sync {
    /// Convert a tool call result (may be `None`) into a [`ToolResultBlock`].
    fn convert(&self, result: Option<&serde_json::Value>) -> ToolResultBlock;
}

/// Default converter: `null` -> `"null"`, strings pass through, everything else
/// is compact-JSON serialized.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultToolResultConverter;

/// Content-block type tags recognized when a tool returns structured content.
///
/// `tool_result` is deliberately absent: a nested result block cannot be paired with the
/// call that produced it, so such values keep the JSON-text path.
const CONTENT_BLOCK_TYPES: [&str; 9] = [
    "text", "thinking", "image", "audio", "video", "tool_use", "hint", "data", "document",
];

/// Whether `value` looks like a single content block.
fn is_content_block(value: &serde_json::Value) -> bool {
    value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|tag| CONTENT_BLOCK_TYPES.contains(&tag))
}

impl ToolResultConverter for DefaultToolResultConverter {
    fn convert(&self, result: Option<&serde_json::Value>) -> ToolResultBlock {
        match result {
            None | Some(serde_json::Value::Null) => ToolResultBlock::text("null"),
            Some(serde_json::Value::String(s)) => ToolResultBlock::text(s.clone()),
            // A tool that returns content blocks keeps them structured instead of being
            // stringified into a JSON blob the model has to re-parse (Java #4299).
            Some(serde_json::Value::Array(items))
                if !items.is_empty() && items.iter().all(is_content_block) =>
            {
                let blocks: Vec<ContentBlock> = items
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
                if blocks.len() == items.len() {
                    return structured_result(blocks);
                }
                let text = serde_json::to_string(&serde_json::Value::Array(items.clone()))
                    .unwrap_or_default();
                ToolResultBlock::text(text)
            }
            Some(v) if is_content_block(v) => match serde_json::from_value(v.clone()) {
                Ok(block) => structured_result(vec![block]),
                Err(_) => ToolResultBlock::text(v.to_string()),
            },
            Some(v) => {
                let text = serde_json::to_string(v).unwrap_or_else(|_| v.to_string());
                ToolResultBlock::text(text)
            }
        }
    }
}

fn structured_result(output: Vec<ContentBlock>) -> ToolResultBlock {
    ToolResultBlock {
        id: None,
        name: None,
        output,
        metadata: Default::default(),
        state: ToolResultState::Success,
    }
}

/// Builds a `tool`-role [`Msg`] from a [`ToolResultBlock`] and its original call.
///
/// Mirrors `ToolResultMessageBuilder.buildToolResultMsg`: the result is keyed by the
/// original call's id/name and the message is named after the producing agent.
pub struct ToolResultMessageBuilder;

impl ToolResultMessageBuilder {
    /// Build a tool result message from a result and the original tool call.
    pub fn build_tool_result_msg(
        result: &ToolResultBlock,
        original_call: &ToolUseBlock,
        agent_name: &str,
    ) -> Msg {
        let result_with_id = result.with_id_and_name(&original_call.id, &original_call.name);
        MsgBuilder::new()
            .name(agent_name)
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result_with_id)])
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(block: &ToolResultBlock) -> String {
        match block.output.first() {
            Some(ContentBlock::Text(t)) => t.text.clone(),
            other => panic!("expected a single text block, got {other:?}"),
        }
    }

    #[test]
    fn array_of_content_blocks_stays_structured() {
        let value = serde_json::json!([
            {"type": "text", "text": "hello"},
            {"type": "text", "text": "world"},
        ]);
        let block = DefaultToolResultConverter.convert(Some(&value));
        assert_eq!(block.output.len(), 2);
        assert_eq!(block.state, ToolResultState::Success);
        assert!(block
            .output
            .iter()
            .all(|b| matches!(b, ContentBlock::Text(_))));
    }

    #[test]
    fn single_content_block_is_wrapped() {
        let value = serde_json::json!({"type": "text", "text": "hi"});
        let block = DefaultToolResultConverter.convert(Some(&value));
        assert_eq!(block.output.len(), 1);
        assert_eq!(text_of(&block), "hi");
    }

    #[test]
    fn plain_json_array_is_still_stringified() {
        let value = serde_json::json!([1, 2, 3]);
        let block = DefaultToolResultConverter.convert(Some(&value));
        assert_eq!(block.output.len(), 1);
        assert_eq!(text_of(&block), "[1,2,3]");
    }

    #[test]
    fn nested_tool_result_is_not_wrapped() {
        let value = serde_json::json!({"type": "tool_result", "output": []});
        let block = DefaultToolResultConverter.convert(Some(&value));
        assert_eq!(block.output.len(), 1);
        assert!(text_of(&block).contains("tool_result"));
    }

    #[test]
    fn string_and_null_keep_their_previous_shapes() {
        let string = serde_json::json!("plain");
        assert_eq!(
            text_of(&DefaultToolResultConverter.convert(Some(&string))),
            "plain"
        );
        assert_eq!(text_of(&DefaultToolResultConverter.convert(None)), "null");
    }
}
