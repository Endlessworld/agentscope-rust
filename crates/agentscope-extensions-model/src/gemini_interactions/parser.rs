//! Response parsing for the Gemini Interactions adapter.
//!
//! Mirrors `InteractionsResponseParser`: converts a stateless Interactions
//! response object (or a terminal SSE `interaction`) into an AgentScope
//! [`ChatResponse`]. Steps are read straight from the JSON wire object, so the
//! parser tolerates unknown step types and extra fields instead of failing
//! deserialization (Java relies on the GAOS SDK types for the same effect).

use std::time::Instant;

use serde_json::{json, Map, Value};

use agentscope_core::{
    ChatResponse, ChatUsage, ContentBlock, Error, JsonMap, Result, TextBlock, ThinkingBlock,
    ToolUseBlock,
};

use crate::gemini_interactions::constants::{
    METADATA_CONTINUATION_TOKEN, METADATA_CREATED, METADATA_INTERACTION_ID, METADATA_SERVICE_TIER,
    METADATA_STATUS, METADATA_THOUGHTS, METADATA_UPDATED, THOUGHT_SIGNATURE_KEY,
    THOUGHT_SUMMARY_KEY,
};

/// Marker text used when the interaction object carries no usable payload.
pub(crate) const EMPTY_INTERACTION: &str = "Empty Interaction returned by Gemini Interactions API";

fn invalid(message: impl Into<String>) -> Error {
    Error::Model(message.into())
}

/// Non-blank string value at `key`.
fn non_blank_str<'a>(object: Option<&'a Value>, key: &str) -> Option<&'a str> {
    object
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn as_u64(value: Option<&Value>, key: &str) -> u64 {
    value
        .and_then(|usage| usage.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Parses a non-streaming Interactions response into a [`ChatResponse`].
///
/// `interaction` must be a JSON object; `Value::Null` (or a non-object) yields
/// the empty-interaction error.
pub fn parse(
    interaction: &Value,
    start_time: Option<Instant>,
    _model_name: &str,
) -> Result<ChatResponse> {
    let Some(object) = interaction.as_object() else {
        return Err(invalid(EMPTY_INTERACTION));
    };
    let status = non_blank_str(Some(interaction), "status");
    if status.is_some_and(|status| status.eq_ignore_ascii_case("failed")) {
        return Err(failed_interaction_error(object.get("errors")));
    }
    let steps = object.get("steps").and_then(Value::as_array);
    parse_common(
        non_blank_str(Some(interaction), "id"),
        status,
        steps.map(Vec::as_slice).unwrap_or(&[]),
        non_blank_str(Some(interaction), "output_text"),
        object.get("usage"),
        non_blank_str(Some(interaction), "created"),
        non_blank_str(Some(interaction), "updated"),
        non_blank_str(Some(interaction), "service_tier"),
        non_blank_str(Some(interaction), "continuation_token"),
        start_time,
    )
}

/// Parses the terminal `interaction` carried by a `interaction.completed` SSE
/// event (no `output_text` fallback, mirroring Java `parseFromSseInteraction`).
pub fn parse_from_sse_interaction(
    interaction: &Value,
    start_time: Option<Instant>,
    _model_name: &str,
) -> Result<ChatResponse> {
    let Some(object) = interaction.as_object() else {
        return Err(invalid(EMPTY_INTERACTION));
    };
    let status = non_blank_str(Some(interaction), "status");
    if status.is_some_and(|status| status.eq_ignore_ascii_case("failed")) {
        return Err(invalid(
            "Gemini Interactions stream terminated with status=failed",
        ));
    }
    let steps = object.get("steps").and_then(Value::as_array);
    parse_common(
        non_blank_str(Some(interaction), "id"),
        status,
        steps.map(Vec::as_slice).unwrap_or(&[]),
        None,
        object.get("usage"),
        non_blank_str(Some(interaction), "created"),
        non_blank_str(Some(interaction), "updated"),
        non_blank_str(Some(interaction), "service_tier"),
        non_blank_str(Some(interaction), "continuation_token"),
        start_time,
    )
}

fn failed_interaction_error(errors: Option<&Value>) -> Error {
    let first = errors
        .and_then(Value::as_array)
        .and_then(|errors| errors.first());
    let Some(first) = first else {
        return invalid("Gemini Interaction failed with status=failed");
    };
    let code = non_blank_str(Some(first), "code");
    let message = non_blank_str(Some(first), "message").unwrap_or("Interaction failed");
    let code_part = code.map(|code| format!(" [{code}]")).unwrap_or_default();
    invalid(format!("Gemini Interaction failed{code_part}: {message}"))
}

#[allow(clippy::too_many_arguments)]
fn parse_common(
    id: Option<&str>,
    status: Option<&str>,
    steps: &[Value],
    output_text_fallback: Option<&str>,
    usage: Option<&Value>,
    created: Option<&str>,
    updated: Option<&str>,
    service_tier: Option<&str>,
    continuation_token: Option<&str>,
    start_time: Option<Instant>,
) -> Result<ChatResponse> {
    let mut thinking = String::new();
    let mut thought_entries: Vec<Value> = Vec::new();
    let mut text = String::new();
    let mut tool_calls: Vec<ContentBlock> = Vec::new();
    let mut model_output_error: Option<&Value> = None;

    for step in steps {
        match step.get("type").and_then(Value::as_str) {
            Some("thought") => {
                let mut step_summary = String::new();
                for item in step
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(txt) = non_blank_str(Some(item), "text") {
                            thinking.push_str(txt);
                            step_summary.push_str(txt);
                        }
                    }
                }
                if let Some(signature) = non_blank_str(Some(step), "signature") {
                    let mut entry = Map::new();
                    entry.insert(THOUGHT_SIGNATURE_KEY.to_string(), json!(signature));
                    if !step_summary.is_empty() {
                        entry.insert(THOUGHT_SUMMARY_KEY.to_string(), json!(step_summary));
                    }
                    thought_entries.push(Value::Object(entry));
                }
            }
            Some("model_output") => {
                for item in step
                    .get("content")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(txt) = non_blank_str(Some(item), "text") {
                            text.push_str(txt);
                        }
                    }
                }
                if let Some(error) = step.get("error").filter(|error| error.is_object()) {
                    model_output_error = Some(error);
                }
            }
            Some("function_call") => {
                tool_calls.push(ContentBlock::ToolUse(parse_function_call_step(step)?));
            }
            Some(other) => {
                tracing::debug!("Ignoring unsupported Interaction step type in Slice 1: {other}");
            }
            None => {
                tracing::debug!("Ignoring Interaction step without a type in Slice 1");
            }
        }
    }

    if steps.is_empty() {
        if let Some(fallback) = output_text_fallback {
            text.push_str(fallback);
        }
    }

    if let Some(error) = model_output_error {
        if text.is_empty()
            && tool_calls.is_empty()
            && thinking.is_empty()
            && thought_entries.is_empty()
        {
            let message = non_blank_str(Some(error), "message")
                .map(|message| format!(": {message}"))
                .unwrap_or_default();
            return Err(invalid(format!("ModelOutputStep returned error{message}")));
        }
    }

    let mut content: Vec<ContentBlock> = Vec::new();
    if !thinking.is_empty() || !thought_entries.is_empty() {
        let mut builder = ThinkingBlock::builder().thinking(thinking);
        if !thought_entries.is_empty() {
            let mut metadata = Map::new();
            metadata.insert(METADATA_THOUGHTS.to_string(), Value::Array(thought_entries));
            builder = builder.metadata(metadata);
        }
        content.push(ContentBlock::Thinking(builder.build()));
    }
    if !text.is_empty() {
        content.push(ContentBlock::Text(TextBlock::new(text)));
    }
    content.extend(tool_calls);

    let normalized_id = id.filter(|id| !id.trim().is_empty());
    let metadata = build_metadata(
        normalized_id,
        status,
        created,
        updated,
        service_tier,
        continuation_token,
    );

    let mut builder = ChatResponse::builder()
        .content(content)
        .usage(to_chat_usage(usage, start_time))
        .metadata(metadata);
    if let Some(id) = normalized_id {
        builder = builder.id(id);
    }
    if let Some(finish_reason) = map_finish_reason(status) {
        builder = builder.finish_reason(finish_reason);
    }
    Ok(builder.build())
}

fn parse_function_call_step(step: &Value) -> Result<ToolUseBlock> {
    let call_id = non_blank_str(Some(step), "id");
    let name = non_blank_str(Some(step), "name");
    let (Some(call_id), Some(name)) = (call_id, name) else {
        return Err(invalid(
            "FunctionCallStep missing required non-blank id or name",
        ));
    };
    let args = step
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let json_args = serialize_arguments(&args)?;
    Ok(ToolUseBlock::builder()
        .id(call_id)
        .name(name)
        .input(args)
        .content(json_args)
        .build())
}

/// Serialises `FunctionCallStep.arguments` as one JSON object text.
pub fn serialize_arguments(args: &Map<String, Value>) -> Result<String> {
    serde_json::to_string(&Value::Object(args.clone())).map_err(|e| {
        invalid(format!(
            "Failed to serialize FunctionCallStep arguments: {e}"
        ))
    })
}

/// Converts an Interactions `usage` object into a [`ChatUsage`].
///
/// Guards against double-counting when the backend reports aggregated
/// `total_tokens` alongside token subsets: if `total_tokens` equals
/// `total_input_tokens + total_output_tokens`, the subsets are reported as-is;
/// otherwise tool-use tokens join the input side and thought tokens join the
/// output side. `None` (or a non-object value) yields the zero default.
pub fn to_chat_usage(usage: Option<&Value>, start_time: Option<Instant>) -> ChatUsage {
    let Some(usage) = usage.filter(|usage| usage.is_object()) else {
        return ChatUsage::default();
    };
    let cached = as_u64(Some(usage), "total_cached_tokens");
    let reasoning = as_u64(Some(usage), "total_thought_tokens");
    let tool_use = as_u64(Some(usage), "total_tool_use_tokens");
    let raw_input = as_u64(Some(usage), "total_input_tokens");
    let raw_output = as_u64(Some(usage), "total_output_tokens");
    let raw_total = as_u64(Some(usage), "total_tokens");

    let (input_tokens, output_tokens) = if raw_total > 0 && raw_input + raw_output == raw_total {
        (raw_input, raw_output)
    } else {
        (raw_input + tool_use, raw_output + reasoning)
    };
    let elapsed_seconds = start_time
        .map(|start| start.elapsed().as_secs_f64())
        .unwrap_or(0.0);

    ChatUsage::builder()
        .input_tokens(input_tokens)
        .output_tokens(output_tokens)
        .cached_tokens(cached)
        .reasoning_tokens(reasoning)
        .tool_use_prompt_tokens(tool_use)
        .time(elapsed_seconds)
        .build()
}

/// Maps an Interactions status value to AgentScope's normalized finish reason.
pub fn map_finish_reason(status: Option<&str>) -> Option<String> {
    let status = status?.trim();
    if status.is_empty() {
        return None;
    }
    let normalized = status.to_ascii_lowercase();
    let mapped = match normalized.as_str() {
        "completed" => "completed",
        "requires_action" => "requires_action",
        "cancelled" => "cancelled",
        "incomplete" | "budget_exceeded" | "requires_continuation" => "max_tokens",
        "failed" => "error",
        other => other,
    };
    Some(mapped.to_string())
}

/// Builds the response metadata map (`gemini.interactions.*` keys), omitting
/// absent or blank values.
pub fn build_metadata(
    id: Option<&str>,
    status: Option<&str>,
    created: Option<&str>,
    updated: Option<&str>,
    service_tier: Option<&str>,
    continuation_token: Option<&str>,
) -> JsonMap {
    let mut metadata = JsonMap::new();
    for (key, value) in [
        (METADATA_INTERACTION_ID, id),
        (METADATA_STATUS, status),
        (METADATA_CREATED, created),
        (METADATA_UPDATED, updated),
        (METADATA_SERVICE_TIER, service_tier),
        (METADATA_CONTINUATION_TOKEN, continuation_token),
    ] {
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            metadata.insert(key.to_string(), json!(value));
        }
    }
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::indicates_output_limit;
    use serde_json::json;

    #[test]
    fn parses_thinking_text_tool_use_and_metadata_in_order() {
        let interaction = json!({
            "id": "ix_123",
            "status": "requires_action",
            "created": "2026-11-30T00:00:00Z",
            "updated": "2026-11-30T00:00:01Z",
            "service_tier": "standard",
            "steps": [
                {"type": "thought", "signature": "sig_1", "summary": [{"type": "text", "text": "Checking "}]},
                {"type": "thought", "signature": "sig_2", "summary": [{"type": "text", "text": "weather."}]},
                {"type": "model_output", "content": [{"type": "text", "text": "Calling "}, {"type": "text", "text": "tool."}]},
                {"type": "function_call", "id": "call_1", "name": "get_weather", "arguments": {"city": "Paris"}}
            ],
            "usage": {
                "total_input_tokens": 100,
                "total_tool_use_tokens": 25,
                "total_output_tokens": 40,
                "total_thought_tokens": 15,
                "total_cached_tokens": 10
            }
        });

        let response = parse(&interaction, Some(Instant::now()), "gemini-2.5-flash").unwrap();

        assert_eq!(response.id, "ix_123");
        assert_eq!(response.finish_reason.as_deref(), Some("requires_action"));
        assert_eq!(response.metadata[METADATA_INTERACTION_ID], json!("ix_123"));
        assert_eq!(response.metadata[METADATA_STATUS], json!("requires_action"));
        assert_eq!(response.metadata[METADATA_SERVICE_TIER], json!("standard"));
        assert_eq!(
            response.metadata[METADATA_CREATED],
            json!("2026-11-30T00:00:00Z")
        );

        assert_eq!(response.content.len(), 3);
        let ContentBlock::Thinking(thinking) = &response.content[0] else {
            panic!("expected thinking block");
        };
        assert_eq!(thinking.thinking, "Checking weather.");
        let thoughts = thinking.metadata.as_ref().unwrap()[METADATA_THOUGHTS]
            .as_array()
            .unwrap();
        assert_eq!(thoughts.len(), 2);
        assert_eq!(thoughts[0][THOUGHT_SIGNATURE_KEY], json!("sig_1"));
        assert_eq!(thoughts[0][THOUGHT_SUMMARY_KEY], json!("Checking "));
        assert_eq!(thoughts[1][THOUGHT_SIGNATURE_KEY], json!("sig_2"));
        assert_eq!(thoughts[1][THOUGHT_SUMMARY_KEY], json!("weather."));

        let ContentBlock::Text(text) = &response.content[1] else {
            panic!("expected text block");
        };
        assert_eq!(text.text, "Calling tool.");

        let ContentBlock::ToolUse(tool) = &response.content[2] else {
            panic!("expected tool use block");
        };
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "get_weather");
        assert_eq!(tool.input["city"], json!("Paris"));
        assert_eq!(tool.content.as_deref(), Some("{\"city\":\"Paris\"}"));

        assert_eq!(response.usage.input_tokens, 125);
        assert_eq!(response.usage.output_tokens, 55);
        assert_eq!(response.usage.cached_tokens, 10);
        assert_eq!(response.usage.reasoning_tokens, 15);
        assert_eq!(response.usage.tool_use_prompt_tokens, 25);
    }

    #[test]
    fn summary_less_signature_only_thought_and_usage_double_count_guard() {
        let interaction = json!({
            "id": "",
            "status": "requires_continuation",
            "continuation_token": "tok_abc",
            "steps": [
                {"type": "thought", "signature": "sig_only"},
                {"type": "model_output", "content": [{"type": "text", "text": "Partial..."}]}
            ],
            "usage": {
                "total_input_tokens": 125,
                "total_tool_use_tokens": 25,
                "total_output_tokens": 55,
                "total_thought_tokens": 15,
                "total_tokens": 180
            }
        });

        let response = parse(&interaction, Some(Instant::now()), "gemini-2.5-flash").unwrap();

        assert!(!response.id.is_empty());
        assert!(!response.metadata.contains_key(METADATA_INTERACTION_ID));
        assert_eq!(response.finish_reason.as_deref(), Some("max_tokens"));
        assert!(indicates_output_limit(
            response.finish_reason.as_deref(),
            Some(&response.metadata)
        ));
        assert_eq!(
            response.metadata[METADATA_CONTINUATION_TOKEN],
            json!("tok_abc")
        );

        let ContentBlock::Thinking(thinking) = &response.content[0] else {
            panic!("expected thinking block");
        };
        assert_eq!(thinking.thinking, "");
        let thoughts = thinking.metadata.as_ref().unwrap()[METADATA_THOUGHTS]
            .as_array()
            .unwrap();
        assert_eq!(thoughts[0][THOUGHT_SIGNATURE_KEY], json!("sig_only"));
        assert!(thoughts[0].get(THOUGHT_SUMMARY_KEY).is_none());

        assert_eq!(response.usage.input_tokens, 125);
        assert_eq!(response.usage.output_tokens, 55);
        assert_eq!(response.usage.total_tokens(), 180);
    }

    #[test]
    fn output_text_fallback_and_failed_interaction_error() {
        let fallback = json!({"status": "completed", "output_text": "Fallback text"});
        let response = parse(&fallback, Some(Instant::now()), "gemini-2.5-flash").unwrap();
        assert!(matches!(
            &response.content[0],
            ContentBlock::Text(text) if text.text == "Fallback text"
        ));
        assert_eq!(response.finish_reason.as_deref(), Some("completed"));

        let failed = json!({
            "status": "failed",
            "errors": [{"code": "safety_block", "message": "Blocked by safety filter"}]
        });
        let err = parse(&failed, Some(Instant::now()), "gemini-2.5-flash").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("safety_block"), "unexpected error: {text}");
        assert!(
            text.contains("Blocked by safety filter"),
            "unexpected error: {text}"
        );
        assert!(!err.is_retryable());
    }

    #[test]
    fn failed_errors_without_code_and_missing_errors_are_reported() {
        let no_code = json!({"status": "failed", "errors": [{"message": "boom"}]});
        let text = parse(&no_code, None, "m").unwrap_err().to_string();
        assert!(text.contains("Gemini Interaction failed: boom"), "{text}");

        let no_errors = json!({"status": "failed"});
        let text = parse(&no_errors, None, "m").unwrap_err().to_string();
        assert!(
            text.contains("Gemini Interaction failed with status=failed"),
            "{text}"
        );

        let default_message = json!({"status": "failed", "errors": [{"code": "c"}]});
        let text = parse(&default_message, None, "m").unwrap_err().to_string();
        assert!(text.contains("[c]: Interaction failed"), "{text}");
    }

    #[test]
    fn null_interaction_is_rejected() {
        let err = parse(&Value::Null, None, "m").unwrap_err().to_string();
        assert!(err.contains("Empty Interaction returned by Gemini Interactions API"));
    }

    #[test]
    fn unknown_step_types_and_fields_are_ignored_and_missing_status_has_no_finish_reason() {
        let interaction = json!({
            "id": "ix_9",
            "future_field": {"x": 1},
            "steps": [
                {"type": "tool_call", "anything": true},
                {"anything": "no type"},
                {"type": "model_output", "content": [{"type": "image", "mime_type": "image/png"}, {"type": "text", "text": "ok"}]}
            ]
        });
        let response = parse(&interaction, None, "m").unwrap();
        assert!(response.finish_reason.is_none());
        assert_eq!(response.content.len(), 1);
        assert!(matches!(&response.content[0], ContentBlock::Text(t) if t.text == "ok"));
        assert!(!response.metadata.contains_key(METADATA_STATUS));
        assert_eq!(response.usage.total_tokens(), 0);
        assert_eq!(response.usage.time, 0.0);
    }

    #[test]
    fn model_output_error_surfaces_only_when_nothing_else_was_produced() {
        let error_only = json!({
            "status": "completed",
            "steps": [{"type": "model_output", "content": [], "error": {"code": "c", "message": "bad step"}}]
        });
        let text = parse(&error_only, None, "m").unwrap_err().to_string();
        assert!(
            text.contains("ModelOutputStep returned error: bad step"),
            "{text}"
        );

        let with_text = json!({
            "status": "completed",
            "steps": [{"type": "model_output", "content": [{"type": "text", "text": "still here"}], "error": {"message": "bad step"}}]
        });
        let response = parse(&with_text, None, "m").unwrap();
        assert!(matches!(&response.content[0], ContentBlock::Text(t) if t.text == "still here"));
    }

    #[test]
    fn function_call_requires_non_blank_id_and_name_and_defaults_arguments() {
        let no_id = json!({"steps": [{"type": "function_call", "name": "f"}]});
        let text = parse(&no_id, None, "m").unwrap_err().to_string();
        assert!(
            text.contains("FunctionCallStep missing required non-blank id or name"),
            "{text}"
        );

        let blank_name = json!({"steps": [{"type": "function_call", "id": "c", "name": " "}]});
        assert!(parse(&blank_name, None, "m").is_err());

        let no_args = json!({"steps": [{"type": "function_call", "id": "c", "name": "f"}]});
        let response = parse(&no_args, None, "m").unwrap();
        let ContentBlock::ToolUse(tool) = &response.content[0] else {
            panic!("expected tool use block");
        };
        assert!(tool.input.is_empty());
        assert_eq!(tool.content.as_deref(), Some("{}"));
    }

    #[test]
    fn finish_reason_mapping_and_metadata_helpers() {
        assert_eq!(
            map_finish_reason(Some("COMPLETED")).as_deref(),
            Some("completed")
        );
        assert_eq!(
            map_finish_reason(Some("incomplete")).as_deref(),
            Some("max_tokens")
        );
        assert_eq!(
            map_finish_reason(Some("budget_exceeded")).as_deref(),
            Some("max_tokens")
        );
        assert_eq!(
            map_finish_reason(Some("cancelled")).as_deref(),
            Some("cancelled")
        );
        assert_eq!(map_finish_reason(Some("failed")).as_deref(), Some("error"));
        assert_eq!(
            map_finish_reason(Some("future_status")).as_deref(),
            Some("future_status")
        );
        assert_eq!(map_finish_reason(Some("  ")), None);
        assert_eq!(map_finish_reason(None), None);

        let metadata = build_metadata(
            Some("id_1"),
            Some("completed"),
            None,
            Some(" "),
            Some("standard"),
            Some("tok"),
        );
        assert_eq!(metadata[METADATA_INTERACTION_ID], json!("id_1"));
        assert!(metadata.contains_key(METADATA_SERVICE_TIER));
        assert!(!metadata.contains_key(METADATA_CREATED));
        assert!(!metadata.contains_key(METADATA_UPDATED));
        assert_eq!(metadata[METADATA_CONTINUATION_TOKEN], json!("tok"));
    }

    #[test]
    fn sse_interaction_parsing_rejects_failed_and_has_no_output_text_fallback() {
        let failed = json!({"status": "failed"});
        let text = parse_from_sse_interaction(&failed, None, "m")
            .unwrap_err()
            .to_string();
        assert!(
            text.contains("Gemini Interactions stream terminated with status=failed"),
            "{text}"
        );

        let fallback = json!({"status": "completed", "output_text": "ignored"});
        let response = parse_from_sse_interaction(&fallback, None, "m").unwrap();
        assert!(response.content.is_empty());
        assert_eq!(response.finish_reason.as_deref(), Some("completed"));

        let with_steps = json!({
            "id": "ix_sse",
            "status": "completed",
            "steps": [{"type": "model_output", "content": [{"type": "text", "text": "from steps"}]}],
            "usage": {"total_input_tokens": 3, "total_output_tokens": 4}
        });
        let response = parse_from_sse_interaction(&with_steps, None, "m").unwrap();
        assert_eq!(response.id, "ix_sse");
        assert!(matches!(&response.content[0], ContentBlock::Text(t) if t.text == "from steps"));
        assert_eq!(response.usage.input_tokens, 3);
        assert_eq!(response.usage.output_tokens, 4);
    }
}
