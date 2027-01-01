//! Streaming assembly for the Gemini Interactions adapter.
//!
//! Mirrors `InteractionsStreamingAssembler`: a stateful per-stream assembler
//! that turns stateless Interactions SSE event payloads (`interaction.created`,
//! `step.start`, `step.delta`, `step.stop`, `interaction.status_update`,
//! `interaction.completed`, `error`) into incremental [`ChatResponse`] chunks
//! plus one terminal chunk carrying usage, metadata and finish reason.
//!
//! ## Wire shape (inferred)
//!
//! The event payloads are read straight from the JSON frame (`event_type`
//! discriminated), using the GAOS snake_case field names: `index`, `step`,
//! `delta`, `metadata.total_usage`, `usage`, `step_usage`, `interaction_id`,
//! `status`, `continuation_token`, `interaction`. Step types are `thought`,
//! `model_output`, `function_call`; delta types are `text`, `thought_summary`,
//! `thought_signature`, `arguments`. Unknown event/delta/step types are
//! ignored. Because the JSON is read field-by-field, the Java SDK's
//! "unknown event patched from raw JSON" recovery (missing `id`/`status`) has
//! no Rust counterpart: absent fields are simply treated as blank.

use std::collections::HashMap;
use std::time::Instant;

use serde_json::{json, Map, Value};

use agentscope_core::{
    ChatResponse, ContentBlock, Error, Result, TextBlock, ThinkingBlock, ToolUseBlock,
};

use crate::gemini_interactions::constants::{
    METADATA_THOUGHTS, THOUGHT_SIGNATURE_KEY, THOUGHT_SUMMARY_KEY,
};
use crate::gemini_interactions::errors::from_error_event;
use crate::gemini_interactions::parser::{
    build_metadata, map_finish_reason, parse_from_sse_interaction, serialize_arguments,
    to_chat_usage,
};

fn invalid(message: impl Into<String>) -> Error {
    Error::Model(message.into())
}

fn non_blank_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn field_non_blank<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    non_blank_str(object.get(key))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Thought,
    ModelOutput,
    FunctionCall,
}

#[derive(Debug)]
struct ActiveStep {
    kind: StepKind,
    call_id: Option<String>,
    call_name: Option<String>,
    initial_arguments: Option<Map<String, Value>>,
    summary: String,
    signature: String,
    has_arguments_delta: bool,
}

impl ActiveStep {
    fn thought() -> Self {
        Self {
            kind: StepKind::Thought,
            call_id: None,
            call_name: None,
            initial_arguments: None,
            summary: String::new(),
            signature: String::new(),
            has_arguments_delta: false,
        }
    }

    fn model_output() -> Self {
        Self {
            kind: StepKind::ModelOutput,
            ..Self::thought()
        }
    }

    fn function_call(id: String, name: String, initial_arguments: Map<String, Value>) -> Self {
        Self {
            kind: StepKind::FunctionCall,
            call_id: Some(id),
            call_name: Some(name),
            initial_arguments: Some(initial_arguments),
            ..Self::thought()
        }
    }
}

#[derive(Debug, Default)]
struct StreamingState {
    active_steps: HashMap<i64, ActiveStep>,
    any_step_content_emitted: bool,
    terminal_emitted: bool,
    latest_usage: Option<Value>,
    interaction_id: Option<String>,
    status: Option<String>,
    continuation_token: Option<String>,
    created: Option<String>,
    updated: Option<String>,
    service_tier: Option<String>,
}

impl StreamingState {
    fn merge_interaction_meta(&mut self, interaction: &Value) {
        if let Some(id) = field_non_blank(interaction, "id") {
            self.interaction_id = Some(id.to_string());
        }
        if let Some(status) = field_non_blank(interaction, "status") {
            self.status = Some(status.to_string());
        }
        if let Some(token) = field_non_blank(interaction, "continuation_token") {
            self.continuation_token = Some(token.to_string());
        }
        if let Some(created) = field_non_blank(interaction, "created") {
            self.created = Some(created.to_string());
        }
        if let Some(updated) = field_non_blank(interaction, "updated") {
            self.updated = Some(updated.to_string());
        }
        if let Some(tier) = field_non_blank(interaction, "service_tier") {
            self.service_tier = Some(tier.to_string());
        }
        if let Some(usage) = interaction.get("usage").filter(|usage| !usage.is_null()) {
            self.latest_usage = Some(usage.clone());
        }
    }

    fn merge_status_update(&mut self, event: &Value) {
        if let Some(id) = field_non_blank(event, "interaction_id") {
            self.interaction_id = Some(id.to_string());
        }
        if let Some(status) = field_non_blank(event, "status") {
            self.status = Some(status.to_string());
        }
        if let Some(token) = field_non_blank(event, "continuation_token") {
            self.continuation_token = Some(token.to_string());
        }
        if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
            self.latest_usage = Some(usage.clone());
        }
    }

    /// Emits one content chunk when `blocks` is non-empty.
    fn emit_content_blocks(&mut self, blocks: Vec<ContentBlock>) -> Option<Result<ChatResponse>> {
        if blocks.is_empty() {
            return None;
        }
        self.any_step_content_emitted = true;
        let mut builder = ChatResponse::builder().content(blocks);
        if let Some(id) = &self.interaction_id {
            builder = builder.id(id.clone());
        }
        Some(Ok(builder.build()))
    }
}

/// Accumulates one Interactions SSE stream into [`ChatResponse`] chunks.
#[derive(Debug, Default)]
pub struct InteractionsStreamingAssembler {
    state: StreamingState,
}

impl InteractionsStreamingAssembler {
    /// Creates an empty assembler for a single streaming request.
    pub fn new() -> Self {
        Self::default()
    }

    /// Handles one decoded SSE JSON frame and returns the chunks (or a
    /// terminal error) it produces.
    ///
    /// A terminal failure inside the returned vector stops the stream; callers
    /// should yield the error and stop polling. `model_name` is only kept for
    /// parity with the Java signature (error messages carry no model name).
    pub fn handle_event(
        &mut self,
        event: &Value,
        start_time: Option<Instant>,
        _model_name: &str,
    ) -> Vec<Result<ChatResponse>> {
        let event_type = event.get("event_type").and_then(Value::as_str);
        match event_type {
            Some("interaction.created") => {
                if let Some(interaction) = event.get("interaction").filter(|v| v.is_object()) {
                    self.state.merge_interaction_meta(interaction);
                }
                Vec::new()
            }
            Some("step.start") => self.handle_step_start(event),
            Some("step.delta") => self.handle_step_delta(event),
            Some("step.stop") => self.handle_step_stop(event),
            Some("interaction.status_update") => {
                self.state.merge_status_update(event);
                Vec::new()
            }
            Some("interaction.completed") => self.handle_completed(event, start_time),
            Some("error") => vec![Err(from_error_event(event.get("error")))],
            Some(other) => {
                tracing::debug!("Ignoring unknown Interactions SSE event type: {other}");
                Vec::new()
            }
            None => {
                tracing::debug!("Ignoring Interactions SSE event without event_type");
                Vec::new()
            }
        }
    }

    /// Called when the stream ends without a terminal event: surfaces an error
    /// when the stream stopped in `failed` state and no terminal chunk was
    /// emitted.
    pub fn finish(&mut self) -> Option<Result<ChatResponse>> {
        if !self.state.terminal_emitted
            && self
                .state
                .status
                .as_deref()
                .is_some_and(|status| status.eq_ignore_ascii_case("failed"))
        {
            // One-shot: a second `finish()` must not repeat the same error.
            self.state.terminal_emitted = true;
            return Some(Err(invalid(
                "Gemini Interactions stream ended with status=failed",
            )));
        }
        None
    }

    fn handle_step_start(&mut self, event: &Value) -> Vec<Result<ChatResponse>> {
        let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
        let Some(step) = event.get("step").filter(|step| step.is_object()) else {
            return Vec::new();
        };
        let mut chunks: Vec<ContentBlock> = Vec::new();
        match step.get("type").and_then(Value::as_str) {
            Some("thought") => {
                let mut active = ActiveStep::thought();
                for item in step
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(txt) = field_non_blank(item, "text") {
                            active.summary.push_str(txt);
                            chunks.push(ContentBlock::Thinking(ThinkingBlock::new(txt)));
                        }
                    }
                }
                if let Some(sig) = field_non_blank(step, "signature") {
                    active.signature.push_str(sig);
                }
                self.state.active_steps.insert(index, active);
            }
            Some("model_output") => {
                self.state
                    .active_steps
                    .insert(index, ActiveStep::model_output());
                for item in step
                    .get("content")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(txt) = field_non_blank(item, "text") {
                            chunks.push(ContentBlock::Text(TextBlock::new(txt)));
                        }
                    }
                }
            }
            Some("function_call") => {
                let call_id = field_non_blank(step, "id");
                let name = field_non_blank(step, "name");
                let (Some(call_id), Some(name)) = (call_id, name) else {
                    return vec![Err(invalid(
                        "Streaming FunctionCallStep missing required non-blank id or name",
                    ))];
                };
                let initial_args = step
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                self.state.active_steps.insert(
                    index,
                    ActiveStep::function_call(call_id.to_string(), name.to_string(), initial_args),
                );
            }
            other => {
                tracing::debug!(
                    "Ignoring unsupported streaming StepStart type in Slice 1: {other:?}"
                );
            }
        }
        self.state.emit_content_blocks(chunks).into_iter().collect()
    }

    fn handle_step_delta(&mut self, event: &Value) -> Vec<Result<ChatResponse>> {
        if let Some(usage) = event
            .get("metadata")
            .and_then(|metadata| metadata.get("total_usage"))
            .filter(|usage| !usage.is_null())
        {
            self.state.latest_usage = Some(usage.clone());
        }
        let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
        let Some(delta) = event.get("delta").filter(|delta| delta.is_object()) else {
            return Vec::new();
        };
        let mut chunks: Vec<ContentBlock> = Vec::new();
        match delta.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(txt) = field_non_blank(delta, "text") {
                    chunks.push(ContentBlock::Text(TextBlock::new(txt)));
                }
            }
            Some("thought_summary") => {
                let text = delta
                    .get("content")
                    .filter(|content| content.get("type").and_then(Value::as_str) == Some("text"))
                    .and_then(|content| field_non_blank(content, "text"));
                if let Some(txt) = text {
                    let active = self
                        .state
                        .active_steps
                        .entry(index)
                        .or_insert_with(ActiveStep::thought);
                    active.summary.push_str(txt);
                    chunks.push(ContentBlock::Thinking(ThinkingBlock::new(txt)));
                }
            }
            Some("thought_signature") => {
                if let Some(sig) = field_non_blank(delta, "signature") {
                    let active = self
                        .state
                        .active_steps
                        .entry(index)
                        .or_insert_with(ActiveStep::thought);
                    active.signature.push_str(sig);
                }
            }
            Some("arguments") => {
                if let Some(active) = self.state.active_steps.get_mut(&index) {
                    if active.kind == StepKind::FunctionCall {
                        active.has_arguments_delta = true;
                        let arg_chunk =
                            delta.get("arguments").and_then(Value::as_str).unwrap_or("");
                        chunks.push(ContentBlock::ToolUse(
                            ToolUseBlock::builder()
                                .id(active.call_id.clone().unwrap_or_default())
                                .name(active.call_name.clone().unwrap_or_default())
                                .input(Map::new())
                                .content(arg_chunk)
                                .build(),
                        ));
                    }
                }
            }
            other => {
                tracing::debug!("Ignoring unknown/server StepDelta type in Slice 1: {other:?}");
            }
        }
        self.state.emit_content_blocks(chunks).into_iter().collect()
    }

    fn handle_step_stop(&mut self, event: &Value) -> Vec<Result<ChatResponse>> {
        if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
            self.state.latest_usage = Some(usage.clone());
        } else if self.state.latest_usage.is_none() {
            if let Some(usage) = event.get("step_usage").filter(|usage| !usage.is_null()) {
                self.state.latest_usage = Some(usage.clone());
            }
        }
        let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
        let Some(active) = self.state.active_steps.remove(&index) else {
            return Vec::new();
        };
        let mut chunks: Vec<ContentBlock> = Vec::new();
        if active.kind == StepKind::FunctionCall && !active.has_arguments_delta {
            let args = active.initial_arguments.unwrap_or_default();
            match serialize_arguments(&args) {
                Ok(json_args) => chunks.push(ContentBlock::ToolUse(
                    ToolUseBlock::builder()
                        .id(active.call_id.unwrap_or_default())
                        .name(active.call_name.unwrap_or_default())
                        .input(args)
                        .content(json_args)
                        .build(),
                )),
                Err(e) => return vec![Err(e)],
            }
        } else if active.kind == StepKind::Thought && !active.signature.trim().is_empty() {
            let mut entry = Map::new();
            entry.insert(THOUGHT_SIGNATURE_KEY.to_string(), json!(active.signature));
            if !active.summary.is_empty() {
                entry.insert(THOUGHT_SUMMARY_KEY.to_string(), json!(active.summary));
            }
            let mut metadata = Map::new();
            metadata.insert(
                METADATA_THOUGHTS.to_string(),
                Value::Array(vec![Value::Object(entry)]),
            );
            chunks.push(ContentBlock::Thinking(
                ThinkingBlock::builder()
                    .thinking("")
                    .metadata(metadata)
                    .build(),
            ));
        }
        self.state.emit_content_blocks(chunks).into_iter().collect()
    }

    fn handle_completed(
        &mut self,
        event: &Value,
        start_time: Option<Instant>,
    ) -> Vec<Result<ChatResponse>> {
        let interaction = event.get("interaction").filter(|value| value.is_object());
        if let Some(interaction) = interaction {
            self.state.merge_interaction_meta(interaction);
        }
        if self
            .state
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("failed"))
        {
            return vec![Err(invalid(
                "Gemini Interactions stream completed with status=failed",
            ))];
        }
        self.state.terminal_emitted = true;

        let has_steps = interaction
            .and_then(|interaction| interaction.get("steps"))
            .and_then(Value::as_array)
            .is_some_and(|steps| !steps.is_empty());
        if !self.state.any_step_content_emitted {
            if let Some(interaction) = interaction.filter(|_| has_steps) {
                return vec![parse_from_sse_interaction(interaction, start_time, "")];
            }
        }

        let metadata = build_metadata(
            self.state.interaction_id.as_deref(),
            self.state.status.as_deref(),
            self.state.created.as_deref(),
            self.state.updated.as_deref(),
            self.state.service_tier.as_deref(),
            self.state.continuation_token.as_deref(),
        );
        let mut builder = ChatResponse::builder()
            .content(Vec::new())
            .usage(to_chat_usage(self.state.latest_usage.as_ref(), start_time))
            .metadata(metadata);
        if let Some(id) = self.state.interaction_id.as_deref() {
            builder = builder.id(id);
        }
        if let Some(finish_reason) = map_finish_reason(self.state.status.as_deref()) {
            builder = builder.finish_reason(finish_reason);
        }
        vec![Ok(builder.build())]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::indicates_output_limit;
    use serde_json::json;

    const MODEL: &str = "gemini-2.5-flash";

    fn text_of(response: &ChatResponse) -> String {
        response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    #[test]
    fn assembles_full_seven_event_stream_with_empty_id_and_usage_guard() {
        let frames = vec![
            json!({"event_type": "interaction.created", "interaction": {"id": "", "status": "in_progress"}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_summary", "content": {"type": "text", "text": "Thinking..."}}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_signature", "signature": "sig_stream"}}),
            json!({"event_type": "step.stop", "index": 0, "step_usage": {"total_input_tokens": 10, "total_output_tokens": 5, "total_tokens": 15}}),
            json!({"event_type": "step.start", "index": 1, "step": {"type": "model_output"}}),
            json!({"event_type": "step.delta", "index": 1, "delta": {"type": "text", "text": "Hello "}}),
            json!({"event_type": "step.delta", "index": 1, "delta": {"type": "text", "text": "world!"}}),
            json!({"event_type": "step.stop", "index": 1,
                "usage": {"total_input_tokens": 20, "total_output_tokens": 12, "total_thought_tokens": 4, "total_tokens": 32},
                "step_usage": {"total_input_tokens": 10, "total_output_tokens": 5, "total_tokens": 15}}),
            json!({"event_type": "step.start", "index": 2, "step": {"type": "function_call", "id": "call_1", "name": "lookup", "arguments": {}}}),
            json!({"event_type": "step.delta", "index": 2, "delta": {"type": "arguments", "arguments": "{\"q\":\"ai\"}"}}),
            json!({"event_type": "step.stop", "index": 2,
                "usage": {"total_input_tokens": 20, "total_output_tokens": 12, "total_thought_tokens": 4, "total_tokens": 32}}),
            json!({"event_type": "interaction.status_update", "interaction_id": "", "status": "requires_action",
                "usage": {"total_input_tokens": 20, "total_output_tokens": 12, "total_thought_tokens": 4, "total_tokens": 32}}),
            json!({"event_type": "interaction.completed", "interaction": {"id": "", "status": "requires_action",
                "usage": {"total_input_tokens": 50, "total_output_tokens": 30, "total_thought_tokens": 10, "total_tool_use_tokens": 5, "total_cached_tokens": 8}}}),
        ];
        let mut assembler = InteractionsStreamingAssembler::new();
        let mut out: Vec<ChatResponse> = Vec::new();
        for frame in &frames {
            for result in assembler.handle_event(frame, Some(Instant::now()), MODEL) {
                out.push(result.unwrap());
            }
        }
        assert!(assembler.finish().is_none());

        let terminal = out.last().unwrap();
        assert!(!terminal
            .metadata
            .contains_key(crate::gemini_interactions::constants::METADATA_INTERACTION_ID));
        assert_eq!(terminal.finish_reason.as_deref(), Some("requires_action"));
        assert_eq!(terminal.usage.input_tokens, 55);
        assert_eq!(terminal.usage.output_tokens, 40);
        assert_eq!(terminal.usage.cached_tokens, 8);

        let mut thinking_text = String::new();
        let mut signature: Option<String> = None;
        let mut text = String::new();
        let mut arg_content = String::new();
        let mut sole_tool = None;
        for response in &out {
            for block in &response.content {
                match block {
                    ContentBlock::Thinking(thinking) => {
                        thinking_text.push_str(&thinking.thinking);
                        if let Some(entry) = thinking
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get(METADATA_THOUGHTS))
                            .and_then(|v| v.as_array())
                            .and_then(|entries| entries.first())
                        {
                            signature = entry[THOUGHT_SIGNATURE_KEY].as_str().map(str::to_string);
                        }
                    }
                    ContentBlock::Text(t) => text.push_str(&t.text),
                    ContentBlock::ToolUse(tool) => {
                        sole_tool = Some(tool.clone());
                        arg_content.push_str(tool.content.as_deref().unwrap_or(""));
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(thinking_text, "Thinking...");
        assert_eq!(signature.as_deref(), Some("sig_stream"));
        assert_eq!(text, "Hello world!");
        assert_eq!(arg_content, "{\"q\":\"ai\"}");
        let tool = sole_tool.unwrap();
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "lookup");
    }

    #[test]
    fn zero_arg_tool_and_summary_less_signature_thought_emitted_on_step_stop() {
        let frames = vec![
            json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_signature", "signature": "sig_no_summary"}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "step.start", "index": 1, "step": {"type": "function_call", "id": "call_zero", "name": "get_time", "arguments": {}}}),
            json!({"event_type": "step.stop", "index": 1}),
            json!({"event_type": "interaction.completed", "interaction": {"id": "ix_zero", "status": "requires_action"}}),
        ];
        let mut assembler = InteractionsStreamingAssembler::new();
        let mut blocks: Vec<ContentBlock> = Vec::new();
        for frame in &frames {
            for result in assembler.handle_event(frame, Some(Instant::now()), MODEL) {
                blocks.extend(result.unwrap().content);
            }
        }
        let thinking = blocks.iter().find_map(|block| match block {
            ContentBlock::Thinking(thinking) => Some(thinking),
            _ => None,
        });
        let thinking = thinking.expect("thinking block");
        assert_eq!(thinking.thinking, "");
        let entries = thinking.metadata.as_ref().unwrap()[METADATA_THOUGHTS]
            .as_array()
            .unwrap();
        assert_eq!(entries[0][THOUGHT_SIGNATURE_KEY], json!("sig_no_summary"));
        assert!(entries[0].get(THOUGHT_SUMMARY_KEY).is_none());

        let tool = blocks
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse(tool) => Some(tool),
                _ => None,
            })
            .expect("tool use block");
        assert_eq!(tool.id, "call_zero");
        assert_eq!(tool.name, "get_time");
        assert!(tool.input.is_empty());
        assert_eq!(tool.content.as_deref(), Some("{}"));
    }

    #[test]
    fn requires_continuation_and_continuation_token_metadata() {
        let frames = vec![
            json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "Long output..."}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "interaction.status_update", "interaction_id": "ix_cont", "status": "requires_continuation", "continuation_token": "ct_123"}),
            json!({"event_type": "interaction.completed", "interaction": {"id": "ix_cont", "status": "requires_continuation", "continuation_token": "ct_123"}}),
        ];
        let mut assembler = InteractionsStreamingAssembler::new();
        let mut out = Vec::new();
        for frame in &frames {
            out.extend(assembler.handle_event(frame, Some(Instant::now()), MODEL));
        }
        let terminal = out.last().unwrap().as_ref().unwrap();
        assert_eq!(terminal.finish_reason.as_deref(), Some("max_tokens"));
        assert!(indicates_output_limit(
            terminal.finish_reason.as_deref(),
            Some(&terminal.metadata)
        ));
        assert_eq!(
            terminal.metadata[crate::gemini_interactions::constants::METADATA_CONTINUATION_TOKEN],
            json!("ct_123")
        );
    }

    #[test]
    fn error_event_translates_to_non_retryable_error() {
        let mut assembler = InteractionsStreamingAssembler::new();
        let out = assembler.handle_event(
            &json!({"event_type": "error", "error": {"code": "invalid_argument", "message": "malformed request"}}),
            Some(Instant::now()),
            MODEL,
        );
        assert_eq!(out.len(), 1);
        let err = out[0].as_ref().unwrap_err();
        assert!(!err.is_retryable());
        let text = err.to_string();
        assert!(text.contains("invalid_argument"), "{text}");
        assert!(text.contains("malformed request"), "{text}");
    }

    #[test]
    fn missing_id_and_status_are_lenient_and_custom_events_are_ignored() {
        let frames = vec![
            json!({"event_type": "interaction.created", "interaction": {"id": ""}}),
            json!({"event_type": "future.custom_event", "payload": {}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "ok"}}),
            json!({"event_type": "interaction.completed", "interaction": {"id": "ix_1"}}),
        ];
        let mut assembler = InteractionsStreamingAssembler::new();
        let mut out = Vec::new();
        for frame in &frames {
            out.extend(assembler.handle_event(frame, Some(Instant::now()), MODEL));
        }
        assert_eq!(out.len(), 2);
        assert_eq!(text_of(out[0].as_ref().unwrap()), "ok");
        let terminal = out[1].as_ref().unwrap();
        // Missing status is tolerated (Java's SDK would fail deserialization).
        assert!(terminal.finish_reason.is_none());
        assert_eq!(
            terminal.metadata[crate::gemini_interactions::constants::METADATA_INTERACTION_ID],
            json!("ix_1")
        );
    }

    #[test]
    fn failed_completed_event_and_unterminated_failed_stream_are_errors() {
        let mut assembler = InteractionsStreamingAssembler::new();
        let out = assembler.handle_event(
            &json!({"event_type": "interaction.completed", "interaction": {"id": "ix", "status": "failed"}}),
            Some(Instant::now()),
            MODEL,
        );
        let text = out[0].as_ref().unwrap_err().to_string();
        assert!(
            text.contains("Gemini Interactions stream completed with status=failed"),
            "{text}"
        );

        let mut assembler = InteractionsStreamingAssembler::new();
        assembler.handle_event(
            &json!({"event_type": "interaction.status_update", "status": "failed"}),
            Some(Instant::now()),
            MODEL,
        );
        let err = assembler.finish().unwrap().unwrap_err();
        assert!(err
            .to_string()
            .contains("Gemini Interactions stream ended with status=failed"));
        assert!(assembler.finish().is_none());
    }

    #[test]
    fn completed_interaction_steps_fallback_when_no_step_content_was_emitted() {
        let frames = vec![
            json!({"event_type": "interaction.created", "interaction": {"id": "ix_fb", "status": "in_progress"}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            json!({"event_type": "interaction.completed", "interaction": {
                "id": "ix_fb", "status": "completed",
                "steps": [{"type": "model_output", "content": [{"type": "text", "text": "from steps"}]}],
                "usage": {"total_input_tokens": 10, "total_output_tokens": 4, "total_tokens": 14}
            }}),
        ];
        let mut assembler = InteractionsStreamingAssembler::new();
        let mut out = Vec::new();
        for frame in &frames {
            out.extend(assembler.handle_event(frame, Some(Instant::now()), MODEL));
        }
        assert_eq!(out.len(), 1);
        let response = out[0].as_ref().unwrap();
        assert_eq!(text_of(response), "from steps");
        assert_eq!(response.finish_reason.as_deref(), Some("completed"));
        assert_eq!(response.usage.input_tokens, 10);
        assert_eq!(response.usage.output_tokens, 4);
    }

    #[test]
    fn step_start_content_emits_immediately_and_model_output_step_stop_emits_nothing() {
        let mut assembler = InteractionsStreamingAssembler::new();
        let frames = vec![
            json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output", "content": [{"type": "text", "text": "A"}]}}),
            json!({"event_type": "step.start", "index": 1, "step": {"type": "thought", "summary": [{"type": "text", "text": "T"}], "signature": "sig"}}),
            json!({"event_type": "step.stop", "index": 1}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "step.stop", "index": 99}),
            json!({"event_type": "step.start", "index": 2, "step": {"type": "function_call", "id": "c", "name": " "}}),
            json!({"event_type": "step.start", "index": 3, "step": {"type": "future_step"}}),
            json!({}),
        ];
        let mut outputs = Vec::new();
        for frame in &frames {
            outputs.push(assembler.handle_event(frame, Some(Instant::now()), MODEL));
        }
        // index 0 step.start: one text chunk.
        assert_eq!(outputs[0].len(), 1);
        assert_eq!(text_of(outputs[0][0].as_ref().unwrap()), "A");
        // index 1 thought start: one thinking chunk.
        assert!(matches!(
            &outputs[1][0].as_ref().unwrap().content[0],
            ContentBlock::Thinking(t) if t.thinking == "T"
        ));
        // step.stop on thought with signature: signature-only thinking block.
        assert!(matches!(
            &outputs[2][0].as_ref().unwrap().content[0],
            ContentBlock::Thinking(t) if t.thinking == "" && t.metadata.is_some()
        ));
        assert!(outputs[3].is_empty());
        assert!(outputs[4].is_empty());
        let err = outputs[5][0].as_ref().unwrap_err().to_string();
        assert!(
            err.contains("Streaming FunctionCallStep missing required non-blank id or name"),
            "{err}"
        );
        assert!(outputs[6].is_empty());
        assert!(outputs[7].is_empty());
    }
}
