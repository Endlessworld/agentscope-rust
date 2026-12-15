//! Wire-level projection of parallel tool results.
//!
//! Some protocols carry one `tool_call_id` per tool message, so a canonical
//! `MsgRole::Tool` message holding the results of several parallel tool calls
//! must be fanned out into one message per result before conversion. Mirrors
//! `AbstractBaseFormatter#expandToolResults` in the Java SDK. The expansion only
//! shapes the provider wire form; the canonical history stays untouched.

use std::borrow::Cow;

use agentscope_core::{metadata_keys, ContentBlock, Msg, MsgRole};

/// Projects `messages` onto protocols that carry one tool call ID per message.
///
/// Only a `MsgRole::Tool` message carrying more than one `ToolResultBlock` is
/// expanded: it becomes one copy per result, each copy keeping the original
/// role, id, name, timestamp, usage and metadata. Earlier copies hold exactly
/// one `ToolResultBlock`; the last copy holds the last `ToolResultBlock` plus
/// every non-`ToolResultBlock` block of the original message, kept once and in
/// their original relative order. Every other message — including tool
/// messages with a single result — is left untouched.
///
/// A `_cache_control` directive stays on the **last** copy only: earlier copies
/// carry `_cache_control = false` so automatic cache placement skips them and
/// the cached prefix boundary remains where it was.
///
/// Returns [`Cow::Borrowed`] when no message needs expanding.
pub fn expand_tool_results(messages: &[Msg]) -> Cow<'_, [Msg]> {
    let Some(first) = messages.iter().position(needs_expansion) else {
        return Cow::Borrowed(messages);
    };
    let mut expanded = Vec::with_capacity(messages.len());
    expanded.extend_from_slice(&messages[..first]);
    for message in &messages[first..] {
        if !needs_expansion(message) {
            expanded.push(message.clone());
            continue;
        }
        let result_positions: Vec<usize> = message
            .content
            .iter()
            .enumerate()
            .filter(|(_, block)| matches!(block, ContentBlock::ToolResult(_)))
            .map(|(index, _)| index)
            .collect();
        let last = result_positions.len() - 1;
        let last_position = result_positions[last];
        // The last copy keeps every non-result block once, in its original order around
        // the final result, so blocks such as `Text` are not lost by the fan-out.
        let last_content: Vec<ContentBlock> = message
            .content
            .iter()
            .enumerate()
            .filter(|(index, block)| {
                !matches!(block, ContentBlock::ToolResult(_)) || *index == last_position
            })
            .map(|(_, block)| block.clone())
            .collect();
        // Keep the original cache boundary on the last result only.
        let prefix = (cache_directive(message) == Some(true)).then(|| {
            let mut copy = message.clone();
            copy.metadata.insert(
                metadata_keys::CACHE_CONTROL.to_string(),
                serde_json::Value::Bool(false),
            );
            copy
        });
        for (index, position) in result_positions.into_iter().enumerate() {
            let source = match (&prefix, index == last) {
                (Some(prefix), false) => prefix,
                _ => message,
            };
            let content = if index == last {
                last_content.clone()
            } else {
                vec![message.content[position].clone()]
            };
            expanded.push(source.with_content(content));
        }
    }
    Cow::Owned(expanded)
}

/// Whether `message` is a tool-role message carrying more than one tool result.
fn needs_expansion(message: &Msg) -> bool {
    message.role == MsgRole::Tool && message.tool_result_blocks().count() > 1
}

/// Whether `message` explicitly requests caching via its `CACHE_CONTROL` metadata.
fn cache_directive(message: &Msg) -> Option<bool> {
    message
        .metadata
        .get(metadata_keys::CACHE_CONTROL)
        .and_then(|value| value.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::{TextBlock, ToolResultBlock};

    fn results_message(results: Vec<ToolResultBlock>, metadata: Option<&str>) -> Msg {
        let mut builder = Msg::builder()
            .name("worker")
            .role(MsgRole::Tool)
            .content(results.into_iter().map(ContentBlock::ToolResult).collect());
        if let Some(directive) = metadata {
            builder = builder.metadata_entry(
                metadata_keys::CACHE_CONTROL,
                serde_json::json!(directive == "true"),
            );
        }
        builder.build()
    }

    fn text_result(id: &str, text: &str) -> ToolResultBlock {
        ToolResultBlock::new(id, "lookup", vec![ContentBlock::Text(TextBlock::new(text))])
    }

    #[test]
    fn single_result_messages_are_borrowed_untouched() {
        let messages = vec![
            Msg::user("hi"),
            results_message(vec![text_result("call_1", "a")], None),
        ];
        let expanded = expand_tool_results(&messages);
        assert!(matches!(expanded, Cow::Borrowed(_)));
        assert_eq!(expanded.as_ref(), messages.as_slice());
    }

    #[test]
    fn parallel_results_become_one_message_each_with_cache_on_the_last() {
        let mut message = results_message(
            vec![text_result("call_1", "a"), text_result("call_2", "b")],
            Some("true"),
        );
        message.id = "msg-1".to_string();
        let messages = vec![Msg::user("hi"), message];
        let expanded = expand_tool_results(&messages);
        assert_eq!(expanded.len(), 3);
        assert_eq!(expanded[0].role, MsgRole::User);
        for (index, (id, text)) in [("call_1", "a"), ("call_2", "b")].into_iter().enumerate() {
            let split = &expanded[index + 1];
            assert_eq!(split.role, MsgRole::Tool);
            assert_eq!(split.id, "msg-1");
            assert_eq!(split.name.as_deref(), Some("worker"));
            assert_eq!(split.content.len(), 1);
            let Some(ContentBlock::ToolResult(result)) = split.content.first() else {
                panic!("expected a tool result block");
            };
            assert_eq!(result.id.as_deref(), Some(id));
            assert_eq!(
                agentscope_core::convert_tool_result_to_string(&result.output),
                text
            );
            let directive = split
                .metadata
                .get(metadata_keys::CACHE_CONTROL)
                .and_then(|value| value.as_bool());
            if index == 0 {
                assert_eq!(directive, Some(false));
            } else {
                assert_eq!(directive, Some(true));
            }
        }
        // The canonical history is left intact.
        assert_eq!(messages[1].content.len(), 2);
    }

    #[test]
    fn non_result_blocks_stay_once_on_the_last_copy() {
        let mut message = Msg::builder()
            .role(MsgRole::Tool)
            .name("worker")
            .content(vec![
                ContentBlock::Text(TextBlock::new("note")),
                ContentBlock::ToolResult(text_result("call_1", "a")),
                ContentBlock::ToolResult(text_result("call_2", "b")),
            ])
            .metadata_entry(metadata_keys::CACHE_CONTROL, serde_json::json!(true))
            .build();
        message.id = "msg-1".to_string();
        let messages = vec![message];
        let expanded = expand_tool_results(&messages);
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0].content.len(), 1);
        let Some(ContentBlock::ToolResult(first)) = expanded[0].content.first() else {
            panic!("expected a tool result block");
        };
        assert_eq!(first.id.as_deref(), Some("call_1"));
        assert_eq!(expanded[1].content.len(), 2);
        assert!(matches!(&expanded[1].content[0], ContentBlock::Text(t) if t.text == "note"));
        let Some(ContentBlock::ToolResult(second)) = expanded[1].content.get(1) else {
            panic!("expected a tool result block");
        };
        assert_eq!(second.id.as_deref(), Some("call_2"));
        let text_count = expanded
            .iter()
            .flat_map(|msg| msg.content.iter())
            .filter(|block| matches!(block, ContentBlock::Text(_)))
            .count();
        assert_eq!(text_count, 1);
        assert_eq!(
            expanded[0].metadata.get(metadata_keys::CACHE_CONTROL),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            expanded[1].metadata.get(metadata_keys::CACHE_CONTROL),
            Some(&serde_json::json!(true))
        );
    }
}
