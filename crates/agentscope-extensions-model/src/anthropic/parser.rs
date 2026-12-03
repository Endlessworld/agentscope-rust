//! Parses Anthropic Messages responses into AgentScope [`ChatResponse`]s.
//!
//! Mirrors `AnthropicResponseParser` (non-streaming `parseMessage` + streaming
//! event handling) and adds an incremental stream accumulator that emits
//! text/thinking deltas immediately while buffering tool-call fragments.

use std::collections::BTreeMap;

use agentscope_core::{
    ChatResponse, ChatUsage, ContentBlock, JsonMap, TextBlock, ThinkingBlock, ToolCallState,
    ToolResultBlock, ToolResultState, ToolUseBlock,
};

use super::dto::{
    AnthropicContentBlock, AnthropicMessageResponse, AnthropicServerToolResultBlock,
    AnthropicStreamEvent, AnthropicUsage,
};

/// Placeholder tool name used for streamed argument fragments that arrive
/// without name/id metadata (same sentinel as the Java `__fragment__`).
pub const FRAGMENT_PLACEHOLDER: &str = "__fragment__";

/// Metadata key preserving the raw Anthropic server-tool result block so a later
/// turn can echo it back without reconstructing provider-only fields.
/// Mirrors Java `AnthropicServerToolHelper.RESULT_METADATA`.
pub const METADATA_SERVER_TOOL_RESULT: &str = "anthropicServerToolResult";

/// Metadata key preserving the extended-thinking `signature`.
///
/// Anthropic requires a signed `thinking` block to be replayed verbatim when the
/// history contains thinking followed by tool use, so the signature is kept on
/// the `ThinkingBlock` and turned back into a `thinking` content block by the
/// converter (MODEL-18, a hardening addition — Java replays thinking as text).
pub const METADATA_THINKING_SIGNATURE: &str = "anthropicThinkingSignature";

fn usage_of(usage: &AnthropicUsage) -> ChatUsage {
    ChatUsage {
        input_tokens: usage.total_input(),
        output_tokens: usage.output_tokens,
        cached_tokens: usage.cached(),
        cache_creation_tokens: usage.cache_creation_input_tokens.unwrap_or(0),
        reasoning_tokens: usage.reasoning(),
        ..Default::default()
    }
}

/// Converts request-side content blocks back into AgentScope blocks.
///
/// The Anthropic response reuses the request content-block shape, so the same
/// DTO covers both directions. Block order is thinking → text → tool use,
/// matching [`ChatResponse`] consumers.
pub fn blocks_of(content: &[AnthropicContentBlock]) -> Vec<ContentBlock> {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    for block in content {
        match block {
            AnthropicContentBlock::Text(t) => {
                if !t.text.is_empty() {
                    blocks.push(ContentBlock::Text(TextBlock::new(t.text.clone())));
                }
            }
            AnthropicContentBlock::ToolUse(t) => {
                let raw = serde_json::Value::Object(t.input.clone()).to_string();
                let mut tool = ToolUseBlock::new(t.id.clone(), t.name.clone(), t.input.clone());
                tool.content = Some(raw);
                blocks.push(ContentBlock::ToolUse(tool));
            }
            // Images never appear in a response.
            AnthropicContentBlock::Image(_)
            | AnthropicContentBlock::Document(_)
            | AnthropicContentBlock::ToolResult(_) => {}
            AnthropicContentBlock::Thinking(t) => {
                if !t.thinking.is_empty() {
                    let mut thinking = ThinkingBlock::new(t.thinking.clone());
                    // Keep the signature so the block can be replayed as a
                    // `thinking` input block on the next turn (MODEL-18).
                    if let Some(signature) = t.signature.as_ref().filter(|s| !s.is_empty()) {
                        let mut metadata = JsonMap::new();
                        metadata.insert(
                            METADATA_THINKING_SIGNATURE.to_string(),
                            serde_json::json!(signature),
                        );
                        thinking.metadata = Some(metadata);
                    }
                    blocks.push(ContentBlock::Thinking(thinking));
                }
            }
            AnthropicContentBlock::ServerToolUse(t) => {
                if t.name.is_empty() {
                    continue;
                }
                let raw = serde_json::Value::Object(t.input.clone()).to_string();
                let mut tool = ToolUseBlock::new(t.id.clone(), t.name.clone(), t.input.clone());
                tool.content = Some(raw);
                tool.state = ToolCallState::Finished;
                tool.metadata.insert(
                    ToolUseBlock::METADATA_SERVER_TOOL.to_string(),
                    serde_json::json!(true),
                );
                blocks.push(ContentBlock::ToolUse(tool));
            }
            // Provider-executed tool results, one wire type per server tool.
            AnthropicContentBlock::WebSearchToolResult(r) => blocks.push(ContentBlock::ToolResult(
                server_tool_result_block(r, "web_search", block),
            )),
            AnthropicContentBlock::WebFetchToolResult(r) => blocks.push(ContentBlock::ToolResult(
                server_tool_result_block(r, "web_fetch", block),
            )),
            AnthropicContentBlock::CodeExecutionToolResult(r) => blocks.push(
                ContentBlock::ToolResult(server_tool_result_block(r, "code_execution", block)),
            ),
            AnthropicContentBlock::BashCodeExecutionToolResult(r) => blocks.push(
                ContentBlock::ToolResult(server_tool_result_block(r, "bash_code_execution", block)),
            ),
            AnthropicContentBlock::TextEditorCodeExecutionToolResult(r) => {
                blocks.push(ContentBlock::ToolResult(server_tool_result_block(
                    r,
                    "text_editor_code_execution",
                    block,
                )))
            }
            AnthropicContentBlock::ToolSearchToolResult(r) => blocks.push(
                ContentBlock::ToolResult(server_tool_result_block(r, "tool_search", block)),
            ),
        }
    }
    blocks
}

/// Builds the AgentScope result block for a provider-executed tool, keeping the
/// raw wire payload so it can be replayed verbatim on the next turn.
fn server_tool_result_block(
    result: &AnthropicServerToolResultBlock,
    name: &str,
    raw: &AnthropicContentBlock,
) -> ToolResultBlock {
    let mut metadata = JsonMap::new();
    metadata.insert(
        ToolResultBlock::METADATA_SERVER_TOOL.to_string(),
        serde_json::json!(true),
    );
    // Keep the whole wire block so a later turn can echo it back unchanged.
    if let Ok(value) = serde_json::to_value(raw) {
        metadata.insert(METADATA_SERVER_TOOL_RESULT.to_string(), value);
    }
    let mut state = ToolResultState::Success;
    let mut output = Vec::new();

    if let Some(content) = &result.content {
        if let Some(error_code) = content.get("error_code").and_then(|v| v.as_str()) {
            state = ToolResultState::Error;
            output.push(ContentBlock::Text(TextBlock::new(format!(
                "[ERROR] {name} failed: {error_code}"
            ))));
        } else if name == "web_search" {
            if let Some(items) = content.as_array() {
                for item in items {
                    let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                    let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    output.push(ContentBlock::Text(TextBlock::new(format!(
                        "{title} ({url})"
                    ))));
                }
            }
        }
        if output.is_empty() {
            output.push(ContentBlock::Text(TextBlock::new(content.to_string())));
        }
    }

    ToolResultBlock {
        id: Some(result.tool_use_id.clone()),
        name: Some(name.to_string()),
        output,
        metadata,
        state,
    }
}

/// Parses a non-streaming `Message` response.
///
/// Citations attached to a text block become response metadata under
/// [`METADATA_CITATIONS`]: the block index they point at is its position in the
/// response content, matching `AnthropicResponseParser#parseMessage`.
pub fn parse_message(response: &AnthropicMessageResponse) -> ChatResponse {
    let blocks = blocks_of(&response.content);
    let mut citations: Vec<serde_json::Value> = Vec::new();
    for (index, block) in response.content.iter().enumerate() {
        if let AnthropicContentBlock::Text(text) = block {
            if let Some(list) = &text.citations {
                citations.extend(super::citation::to_metadata(list, index));
            }
        }
    }
    ChatResponse::new(
        response.id.clone(),
        blocks,
        usage_of(&response.usage),
        super::citation::metadata(citations),
        response.stop_reason.clone(),
    )
}

/// Accumulates streamed Anthropic events.
///
/// * `content_block_delta` / `text_delta` and `thinking_delta` are yielded
///   immediately as incremental [`ChatResponse`]s.
/// * `signature_delta` fragments are concatenated per block index and yielded as
///   an empty-text thinking chunk carrying the signature metadata (MODEL-18).
/// * `content_block_start` registers an in-flight tool call (by stream index).
/// * `input_json_delta` appends to that tool call's raw argument buffer.
/// * `message_start` / `message_delta` update the accumulated usage; the tool
///   calls, usage and stop reason are flushed by [`Self::into_final`].
#[derive(Default)]
pub struct AnthropicStreamIncrementer {
    id: Option<String>,
    /// In-flight tool calls, keyed by their `content_block` stream index.
    tool_calls: BTreeMap<usize, ToolUseBlock>,
    position: BTreeMap<usize, usize>,
    /// Accumulated `signature_delta` fragments, keyed by `content_block` index.
    thinking_signatures: BTreeMap<usize, String>,
    /// Citations accumulated from `citations_delta` events. They travel with the
    /// terminal response metadata; individual text deltas stay text-only.
    citations: Vec<serde_json::Value>,
    usage: Option<ChatUsage>,
    stop_reason: Option<String>,
}

impl AnthropicStreamIncrementer {
    /// Creates an empty incrementer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes one event, returning an incremental response when the event
    /// carries new text/thinking content.
    pub fn accumulate(&mut self, event: &AnthropicStreamEvent) -> Option<ChatResponse> {
        if self.id.is_none() {
            self.id = event
                .message
                .as_ref()
                .map(|m| m.id.clone())
                .filter(|s| !s.is_empty());
        }

        // Usage is reported on message_start (prompt tokens) and again on
        // message_delta (cumulative output tokens). Merge rather than overwrite:
        // message_delta carries no input counts, so overwriting would drop them.
        if let Some(message) = &event.message {
            if event.event_type == "message_start" {
                self.usage = Some(usage_of(&message.usage));
            }
        }
        if let Some(usage) = &event.usage {
            let update = usage_of(usage);
            let mut merged = self.usage.unwrap_or_default();
            merged.output_tokens = update.output_tokens;
            if update.input_tokens > 0 {
                merged.input_tokens = update.input_tokens;
                merged.cached_tokens = update.cached_tokens;
            }
            if update.reasoning_tokens > 0 {
                merged.reasoning_tokens = update.reasoning_tokens;
            }
            merged.time = update.time;
            self.usage = Some(merged);
        }

        let mut blocks: Vec<ContentBlock> = Vec::new();
        match event.event_type.as_str() {
            "content_block_start" => {
                if let Some(AnthropicContentBlock::ToolUse(t)) = &event.content_block {
                    let index = event.index.unwrap_or(self.tool_calls.len());
                    // A provider that omits the id must still get a stable one (#4167),
                    // and the index-based stand-in matches `fragment_tool`.
                    let id = if t.id.trim().is_empty() {
                        format!("tool_call_{index}")
                    } else {
                        t.id.clone()
                    };
                    let mut tool = ToolUseBlock::new(id, t.name.clone(), JsonMap::new());
                    tool.content = Some(String::new());
                    self.tool_calls.insert(index, tool);
                }
            }
            "content_block_delta" => {
                if let Some(delta) = &event.delta {
                    if let Some(text) = delta.text.as_ref().filter(|s| !s.is_empty()) {
                        blocks.push(ContentBlock::Text(TextBlock::new(text.clone())));
                    }
                    if let Some(thinking) = delta.thinking.as_ref().filter(|s| !s.is_empty()) {
                        blocks.push(ContentBlock::Thinking(ThinkingBlock::new(thinking.clone())));
                    }
                    // The signature arrives in fragments after the thinking text; keep the
                    // cumulative value so the consumer's last-wins metadata merge yields the
                    // full signature instead of the final fragment alone.
                    if let Some(fragment) = delta.signature.as_ref().filter(|s| !s.is_empty()) {
                        let signature = self
                            .thinking_signatures
                            .entry(event.index.unwrap_or(0))
                            .or_default();
                        signature.push_str(fragment);
                        let mut thinking = ThinkingBlock::new("");
                        let mut metadata = JsonMap::new();
                        metadata.insert(
                            METADATA_THINKING_SIGNATURE.to_string(),
                            serde_json::json!(signature),
                        );
                        thinking.metadata = Some(metadata);
                        blocks.push(ContentBlock::Thinking(thinking));
                    }
                    if let Some(partial) = delta.partial_json.as_ref().filter(|s| !s.is_empty()) {
                        let index = event.index.unwrap_or(0);
                        let tool = self
                            .tool_calls
                            .entry(index)
                            .or_insert_with(|| fragment_tool(index));
                        let buffer = tool.content.get_or_insert_with(String::new);
                        buffer.push_str(partial);
                    }
                    if let Some(citation) = &delta.citation {
                        self.citations.extend(super::citation::to_metadata(
                            std::slice::from_ref(citation),
                            event.index.unwrap_or(0),
                        ));
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = &event.delta {
                    if let Some(reason) = &delta.stop_reason {
                        self.stop_reason = Some(reason.clone());
                    }
                }
            }
            _ => {}
        }

        if blocks.is_empty() {
            None
        } else {
            Some(ChatResponse::new(
                self.id.clone().unwrap_or_default(),
                blocks,
                ChatUsage::default(),
                None,
                None,
            ))
        }
    }

    /// Flushes buffered tool calls / usage / stop reason at the end of the stream.
    pub fn into_final(mut self) -> Option<ChatResponse> {
        if self.tool_calls.is_empty()
            && self.usage.is_none()
            && self.stop_reason.is_none()
            && self.citations.is_empty()
        {
            return None;
        }
        // Assign ordinal positions in stream-index order.
        for (ordinal, index) in self.tool_calls.keys().copied().enumerate() {
            self.position.insert(index, ordinal);
        }
        let content: Vec<ContentBlock> = self
            .tool_calls
            .into_iter()
            .map(|(_, mut tool)| {
                tool.input = parse_partial_json(tool.content.as_deref());
                ContentBlock::ToolUse(tool)
            })
            .collect();
        Some(ChatResponse::new(
            self.id.unwrap_or_default(),
            content,
            self.usage.unwrap_or_default(),
            super::citation::metadata(self.citations),
            self.stop_reason,
        ))
    }
}

fn fragment_tool(index: usize) -> ToolUseBlock {
    ToolUseBlock::new(
        format!("tool_call_{index}"),
        FRAGMENT_PLACEHOLDER,
        JsonMap::new(),
    )
}

/// Best-effort parse of a streamed tool-call argument buffer.
fn parse_partial_json(raw: Option<&str>) -> JsonMap {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return JsonMap::new();
    };
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(value: serde_json::Value) -> AnthropicMessageResponse {
        serde_json::from_value(value).unwrap()
    }

    fn event(value: serde_json::Value) -> AnthropicStreamEvent {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn citations_of_a_non_streaming_reply_become_response_metadata() {
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg_c",
            "content": [
                { "type": "text", "text": "grounded" },
                {
                    "type": "text",
                    "text": "quoted",
                    "citations": [
                        {
                            "type": "page_location",
                            "cited_text": "quoted",
                            "document_index": 0,
                            "document_title": "report.pdf",
                            "start_page_number": 2,
                            "end_page_number": 3
                        },
                        { "type": "search_result_location", "cited_text": "ignored" }
                    ]
                }
            ],
            "usage": { "input_tokens": 10, "output_tokens": 4 },
            "stop_reason": "end_turn"
        })));
        let citations = &parsed.metadata[crate::anthropic::citation::METADATA_CITATIONS];
        let entries = citations.as_array().expect("citation list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["type"], serde_json::json!("page_location"));
        assert_eq!(entries[0]["block_index"], serde_json::json!(1));
        assert_eq!(entries[0]["document_index"], serde_json::json!(0));
        assert_eq!(entries[0]["start_page_number"], serde_json::json!(2));
        assert_eq!(
            entries[0]["document_title"],
            serde_json::json!("report.pdf")
        );
    }

    #[test]
    fn a_reply_without_citations_carries_no_metadata() {
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg_p",
            "content": [{ "type": "text", "text": "plain" }],
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })));
        assert!(!parsed
            .metadata
            .contains_key(crate::anthropic::citation::METADATA_CITATIONS));
    }

    #[test]
    fn streamed_citation_deltas_travel_with_the_terminal_response() {
        let mut incrementer = AnthropicStreamIncrementer::new();
        incrementer.accumulate(&event(serde_json::json!({
            "type": "message_start",
            "message": { "id": "msg_s", "content": [], "usage": { "input_tokens": 5, "output_tokens": 0 } }
        })));
        incrementer.accumulate(&event(serde_json::json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "text", "text": "" }
        })));
        let delta = incrementer.accumulate(&event(serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {
                "type": "citations_delta",
                "citation": {
                    "type": "char_location",
                    "cited_text": "abc",
                    "document_index": 0,
                    "start_char_index": 1,
                    "end_char_index": 4
                }
            }
        })));
        // The individual delta stays text-only.
        assert!(delta.is_none());
        let final_response = incrementer.into_final().expect("terminal response");
        let entries = final_response.metadata[crate::anthropic::citation::METADATA_CITATIONS]
            .as_array()
            .expect("citation list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["type"], serde_json::json!("char_location"));
        assert_eq!(entries[0]["block_index"], serde_json::json!(1));
        assert_eq!(entries[0]["start_char_index"], serde_json::json!(1));
        assert_eq!(entries[0]["end_char_index"], serde_json::json!(4));
    }

    #[test]
    fn parses_text_and_tool_use_in_order() {
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg_1",
            "content": [
                { "type": "text", "text": "checking" },
                { "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": { "city": "Paris" } }
            ],
            "usage": { "input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 3 },
            "stop_reason": "tool_use"
        })));
        assert_eq!(parsed.id, "msg_1");
        assert_eq!(parsed.usage.input_tokens, 13);
        assert_eq!(parsed.usage.output_tokens, 4);
        assert_eq!(parsed.usage.cached_tokens, 3);
        assert_eq!(parsed.finish_reason.as_deref(), Some("tool_use"));
        assert!(matches!(&parsed.content[0], ContentBlock::Text(t) if t.text == "checking"));
        match &parsed.content[1] {
            ContentBlock::ToolUse(t) => {
                assert_eq!(t.id, "toolu_1");
                assert_eq!(t.name, "get_weather");
                assert_eq!(t.input.get("city"), Some(&serde_json::json!("Paris")));
                assert_eq!(t.content.as_deref(), Some("{\"city\":\"Paris\"}"));
            }
            other => panic!("expected tool use, got {other:?}"),
        }
    }

    #[test]
    fn usage_carries_extended_thinking_tokens() {
        // Java `AnthropicResponseParser` reads `output_tokens_details.thinking_tokens`
        // into `ChatUsage.reasoning_tokens` (MODEL-11).
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg_t",
            "content": [
                { "type": "text", "text": "done" }
            ],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 40,
                "output_tokens_details": { "thinking_tokens": 32 }
            },
            "stop_reason": "end_turn"
        })));
        assert_eq!(parsed.usage.output_tokens, 40);
        assert_eq!(parsed.usage.reasoning_tokens, 32);
    }

    #[test]
    fn parses_server_tool_use_and_web_search_result() {
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg_s",
            "content": [
                { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "rust" } },
                { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [
                    { "type": "web_search_result", "title": "Rust", "url": "https://rust-lang.org" }
                ] }
            ],
            "stop_reason": "end_turn"
        })));
        match &parsed.content[0] {
            ContentBlock::ToolUse(t) => {
                assert_eq!(t.id, "srvtoolu_1");
                assert_eq!(t.name, "web_search");
                assert!(t.is_server_tool());
                assert_eq!(t.state, ToolCallState::Finished);
            }
            other => panic!("expected server tool use, got {other:?}"),
        }
        match &parsed.content[1] {
            ContentBlock::ToolResult(r) => {
                assert_eq!(r.id.as_deref(), Some("srvtoolu_1"));
                assert_eq!(r.name.as_deref(), Some("web_search"));
                assert!(r.is_server_tool());
                assert_eq!(r.state, ToolResultState::Success);
                assert!(r.metadata.contains_key(METADATA_SERVER_TOOL_RESULT));
            }
            other => panic!("expected server tool result, got {other:?}"),
        }
    }

    #[test]
    fn server_tool_error_result_maps_to_error_state() {
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg_s",
            "content": [
                { "type": "code_execution_tool_result", "tool_use_id": "srvtoolu_2",
                  "content": { "error_code": "unavailable" } }
            ]
        })));
        match &parsed.content[0] {
            ContentBlock::ToolResult(r) => {
                assert_eq!(r.name.as_deref(), Some("code_execution"));
                assert_eq!(r.state, ToolResultState::Error);
            }
            other => panic!("expected server tool result, got {other:?}"),
        }
    }

    #[test]
    fn empty_text_blocks_are_skipped() {
        let parsed = parse_message(&response(serde_json::json!({
            "id": "msg",
            "content": [{ "type": "text", "text": "" }]
        })));
        assert!(parsed.content.is_empty());
    }

    #[test]
    fn stream_text_deltas_are_incremental() {
        let mut inc = AnthropicStreamIncrementer::new();
        let start = event(serde_json::json!({
            "type": "message_start",
            "message": { "id": "msg_9", "usage": { "input_tokens": 5, "cache_read_input_tokens": 1 } }
        }));
        assert!(inc.accumulate(&start).is_none());

        let a = event(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "Hel" }
        }));
        let b = event(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "lo" }
        }));
        let first = inc.accumulate(&a).unwrap();
        assert_eq!(first.id, "msg_9");
        assert!(matches!(&first.content[0], ContentBlock::Text(t) if t.text == "Hel"));
        assert!(
            matches!(&inc.accumulate(&b).unwrap().content[0], ContentBlock::Text(t) if t.text == "lo")
        );

        let final_response = inc.into_final().unwrap();
        assert_eq!(final_response.usage.input_tokens, 6);
    }

    #[test]
    fn stream_collects_tool_use_argument_fragments() {
        let mut inc = AnthropicStreamIncrementer::new();
        let start = event(serde_json::json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "tool_use", "id": "toolu_7", "name": "get_weather", "input": {} }
        }));
        assert!(inc.accumulate(&start).is_none());

        for partial in ["{\"ci", "ty\":\"P", "aris\"}"] {
            let delta = event(serde_json::json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": { "type": "input_json_delta", "partial_json": partial }
            }));
            assert!(inc.accumulate(&delta).is_none());
        }

        let end = event(serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "tool_use" },
            "usage": { "output_tokens": 9 }
        }));
        assert!(inc.accumulate(&end).is_none());

        let final_response = inc.into_final().unwrap();
        assert_eq!(final_response.finish_reason.as_deref(), Some("tool_use"));
        assert_eq!(final_response.usage.output_tokens, 9);
        match &final_response.content[0] {
            ContentBlock::ToolUse(t) => {
                assert_eq!(t.name, "get_weather");
                assert_eq!(t.input.get("city"), Some(&serde_json::json!("Paris")));
            }
            other => panic!("expected tool use, got {other:?}"),
        }
    }

    #[test]
    fn stream_thinking_delta_is_emitted() {
        let mut inc = AnthropicStreamIncrementer::new();
        let delta = event(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "thinking_delta", "thinking": "hmm" }
        }));
        let out = inc.accumulate(&delta).unwrap();
        assert!(matches!(&out.content[0], ContentBlock::Thinking(t) if t.thinking == "hmm"));
    }

    fn thinking_delta(index: usize, thinking: &str) -> AnthropicStreamEvent {
        event(serde_json::json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "thinking_delta", "thinking": thinking }
        }))
    }

    fn signature_delta(index: usize, signature: &str) -> AnthropicStreamEvent {
        event(serde_json::json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "signature_delta", "signature": signature }
        }))
    }

    /// Returns the emitted thinking text and its signature metadata, if any.
    fn thinking_of(chunk: ChatResponse) -> (String, Option<String>) {
        let block = chunk
            .content
            .into_iter()
            .find_map(|block| match block {
                ContentBlock::Thinking(t) => Some(t),
                _ => None,
            })
            .expect("expected an incremental thinking block");
        let signature = block
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(METADATA_THINKING_SIGNATURE))
            .and_then(|value| value.as_str().map(str::to_string));
        (block.thinking, signature)
    }

    #[test]
    fn stream_signature_delta_fragments_are_concatenated() {
        let mut inc = AnthropicStreamIncrementer::new();
        assert_eq!(
            thinking_of(inc.accumulate(&thinking_delta(0, "hmm")).unwrap()),
            ("hmm".to_string(), None)
        );
        // The signature streams in fragments after the thinking text; each chunk carries
        // the cumulative value so the consumer's last-wins merge keeps all of it.
        assert_eq!(
            thinking_of(inc.accumulate(&signature_delta(0, "sig-")).unwrap()),
            (String::new(), Some("sig-".to_string()))
        );
        assert_eq!(
            thinking_of(inc.accumulate(&signature_delta(0, "abc")).unwrap()),
            (String::new(), Some("sig-abc".to_string()))
        );
    }

    #[test]
    fn stream_signature_lands_on_the_thinking_block_only() {
        let mut inc = AnthropicStreamIncrementer::new();
        assert_eq!(
            thinking_of(inc.accumulate(&thinking_delta(0, "hmm")).unwrap()),
            ("hmm".to_string(), None)
        );
        assert_eq!(
            thinking_of(inc.accumulate(&signature_delta(0, "sig")).unwrap()),
            (String::new(), Some("sig".to_string()))
        );
        let text = event(serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": { "type": "text_delta", "text": "hi" }
        }));
        let chunk = inc.accumulate(&text).unwrap();
        assert_eq!(chunk.content.len(), 1);
        assert!(matches!(&chunk.content[0], ContentBlock::Text(t) if t.text == "hi"));
    }

    #[test]
    fn stream_signature_fragments_are_scoped_per_content_block() {
        let mut inc = AnthropicStreamIncrementer::new();
        inc.accumulate(&signature_delta(0, "aa"));
        inc.accumulate(&signature_delta(1, "bb"));
        assert_eq!(
            thinking_of(inc.accumulate(&signature_delta(0, "cc")).unwrap()),
            (String::new(), Some("aacc".to_string()))
        );
    }

    #[test]
    fn stream_thinking_without_signature_delta_keeps_metadata_empty() {
        let mut inc = AnthropicStreamIncrementer::new();
        let (text, signature) = thinking_of(inc.accumulate(&thinking_delta(0, "hmm")).unwrap());
        assert_eq!(text, "hmm");
        assert_eq!(signature, None);
        assert!(inc.into_final().is_none());
    }

    #[test]
    fn stream_without_metadata_flushes_nothing() {
        let mut inc = AnthropicStreamIncrementer::new();
        let ping = event(serde_json::json!({ "type": "ping" }));
        assert!(inc.accumulate(&ping).is_none());
        assert!(inc.into_final().is_none());
    }

    #[test]
    fn malformed_tool_arguments_keep_raw_content_for_the_core_to_reject() {
        // The provider keeps the accumulated fragments verbatim: the core accumulator
        // inspects `content`, refuses to execute the call, and marks it malformed
        // (Java `ToolCallsAccumulator`). The provider must not silently turn invalid
        // JSON into an execurable empty argument map.
        let mut inc = AnthropicStreamIncrementer::new();
        let delta = event(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "input_json_delta", "partial_json": "{\"broken" }
        }));
        inc.accumulate(&delta);
        let final_response = inc.into_final().unwrap();
        match &final_response.content[0] {
            ContentBlock::ToolUse(t) => {
                assert_eq!(t.name, FRAGMENT_PLACEHOLDER);
                assert!(t.input.is_empty());
                assert_eq!(
                    t.content.as_deref(),
                    Some("{\"broken"),
                    "malformed raw arguments must survive so the core can reject them"
                );
            }
            other => panic!("expected tool use, got {other:?}"),
        }
    }

    #[test]
    fn usage_defaults_to_zero_when_absent() {
        let parsed = parse_message(&response(serde_json::json!({ "id": "m", "content": [] })));
        assert_eq!(parsed.usage, ChatUsage::default());
        assert!(parsed.finish_reason.is_none());
    }
}
