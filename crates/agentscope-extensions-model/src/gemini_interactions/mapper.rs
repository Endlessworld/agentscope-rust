//! Request mapping for the Gemini Interactions adapter.
//!
//! Mirrors `InteractionsRequestMapper`: maps AgentScope [`Msg`] histories,
//! [`ToolSchema`]s and [`GenerateOptions`] into stateless Gemini Interactions
//! API requests (`store=false`, `automatic_continuation=false`), failing fast
//! on unsupported options. Also hosts the Java `InteractionsMultiAgentFormatter`
//! dialogue folding as [`format_multi_agent_steps`].
//!
//! ## Wire shape (inferred)
//!
//! Java builds SDK objects (`CreateModelInteraction`, `Step`, `Content`, ...)
//! whose JSON is produced by the GAOS SDK serialisers. Rust has no such SDK,
//! so the JSON is built by hand using the GAOS snake_case field names
//! (`model`, `store`, `stream`, `input`, `system_instruction`, `tools`,
//! `generation_config`, `response_format`; step `type` values `user_input`,
//! `model_output`, `thought`, `function_call`, `function_result`; content
//! `type` values `text`, `image`, ...). The shapes are pinned by this crate's
//! tests; Java tests only inspect SDK objects, so exact field names for
//! non-`response_format` fields are a Rust-side inference.

use agentscope_core::{
    ContentBlock, Error, GenerateOptions, HintBlock, Msg, MsgRole, Result, ThinkingBlock,
    ToolChoice, ToolResultBlock, ToolResultState, ToolSchema, ToolUseBlock,
};
use serde_json::{json, Map, Value};

use crate::common::is_tool_search_schema;
use crate::gemini_interactions::constants::{
    METADATA_THOUGHTS, THOUGHT_SIGNATURE_KEY, THOUGHT_SUMMARY_KEY,
};
use crate::gemini_interactions::media;

/// Default multi-agent conversation-history prompt (Java
/// `InteractionsMultiAgentFormatter.DEFAULT_CONVERSATION_HISTORY_PROMPT`).
pub const DEFAULT_CONVERSATION_HISTORY_PROMPT: &str =
    "# Conversation History\nThe content between \
    <history></history> contains your conversation history\n";

/// The two outputs of a format pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FormattedSteps {
    /// Joined leading-system text, when non-empty.
    pub system_instruction: Option<String>,
    /// Ordered Interactions `step` objects.
    pub steps: Vec<Value>,
}

/// Maps AgentScope inputs to a stateless Interactions request body.
///
/// `default_stream` is the fallback when `options.stream` is unset; a
/// non-`None` `multi_agent_prompt` switches to the multi-agent formatter
/// (mirroring Java `GeminiInteractionsChatModel`'s optional
/// `InteractionsMultiAgentFormatter`).
#[allow(clippy::too_many_arguments)]
pub fn map_request(
    messages: &[Msg],
    tools: &[ToolSchema],
    options: &GenerateOptions,
    configured_model: &str,
    configured_api_key: &str,
    configured_base_url: &str,
    default_stream: bool,
    multi_agent_prompt: Option<&str>,
) -> Result<Value> {
    let model_name = match options.model_name.as_deref().filter(|name| has_text(name)) {
        Some(name) => name,
        None => configured_model,
    };
    if !has_text(model_name) {
        return Err(invalid("modelName must not be blank"));
    }

    validate_options(options, configured_api_key, configured_base_url)?;
    if messages.is_empty() {
        return Err(invalid("messages must not be null or empty"));
    }

    let stream = options.stream.unwrap_or(default_stream);

    let formatted = match multi_agent_prompt {
        Some(prompt) => format_multi_agent_steps(messages, prompt)?,
        None => format_direct_steps(messages)?,
    };

    if formatted.steps.is_empty() {
        return Err(invalid(
            "Conversation must include at least one non-system input step",
        ));
    }

    let mut body = Map::new();
    body.insert("model".to_string(), json!(model_name));
    body.insert("store".to_string(), json!(false));
    body.insert("stream".to_string(), json!(stream));
    body.insert("input".to_string(), Value::Array(formatted.steps));

    if let Some(system) = formatted
        .system_instruction
        .filter(|system| has_text(system))
    {
        body.insert("system_instruction".to_string(), json!(system));
    }

    if !tools.is_empty() {
        body.insert("tools".to_string(), map_tools(tools)?);
    }

    if let Some(config) = map_generation_config(options)? {
        body.insert("generation_config".to_string(), config);
    }

    if let Some(format) = map_response_format(options.response_format.as_ref())? {
        body.insert("response_format".to_string(), format);
    }

    Ok(Value::Object(body))
}

/// Wraps a request body in the stateless envelope with
/// `automatic_continuation=false` explicitly enforced (Java
/// `wrapStatelessRequest`).
pub fn wrap_stateless_request(body: Value) -> Value {
    json!({
        "body": body,
        "automatic_continuation": false,
    })
}

/// Maps a direct message history to Interactions steps (Java
/// `formatDirectSteps`): leading system messages collapse into a
/// system instruction, any non-text/document blocks they carry become
/// standalone `user_input` steps.
///
/// Errors from media conversion (e.g. an unresolvable MIME type) along with
/// validation failures propagate as [`Error::Model`].
pub fn format_direct_steps(messages: &[Msg]) -> Result<FormattedSteps> {
    let mut system_parts: Vec<String> = Vec::new();
    let mut steps: Vec<Value> = Vec::new();
    let mut index = 0;
    while index < messages.len() && messages[index].role == MsgRole::System {
        append_system_text(&messages[index], &mut system_parts);
        let media = extract_leading_system_media(&messages[index])?;
        if !media.is_empty() {
            steps.push(user_input_step(media));
        }
        index += 1;
    }
    for msg in &messages[index..] {
        steps.extend(map_non_leading_message_steps(msg)?);
    }
    Ok(FormattedSteps {
        system_instruction: join_system_parts(&system_parts),
        steps,
    })
}

/// Formats a multi-agent conversation: runs of plain dialogue messages fold
/// into one `<history>` `user_input` step while tool / thought sequences are
/// emitted through the normal per-message mapping (Java
/// `InteractionsMultiAgentFormatter.format`).
///
/// Rust deviation: Java's formatter maps non-leading messages with a null model
/// name; in Rust the error text simply omits it.
pub fn format_multi_agent_steps(messages: &[Msg], prompt: &str) -> Result<FormattedSteps> {
    if messages.is_empty() {
        return Ok(FormattedSteps::default());
    }
    let mut system_parts: Vec<String> = Vec::new();
    let mut steps: Vec<Value> = Vec::new();
    let mut index = 0;
    while index < messages.len() && messages[index].role == MsgRole::System {
        append_system_text(&messages[index], &mut system_parts);
        let media = extract_leading_system_media(&messages[index])?;
        if !media.is_empty() {
            steps.push(user_input_step(media));
        }
        index += 1;
    }

    let mut dialogue: Vec<&Msg> = Vec::new();
    for msg in &messages[index..] {
        if is_tool_or_thought_message(msg) {
            flush_dialogue(&mut steps, &mut dialogue, prompt)?;
            steps.extend(map_non_leading_message_steps(msg)?);
        } else {
            dialogue.push(msg);
        }
    }
    flush_dialogue(&mut steps, &mut dialogue, prompt)?;

    Ok(FormattedSteps {
        system_instruction: join_system_parts(&system_parts),
        steps,
    })
}

fn join_system_parts(parts: &[String]) -> Option<String> {
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn is_tool_or_thought_message(msg: &Msg) -> bool {
    if msg.role == MsgRole::Tool {
        return true;
    }
    msg.content.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Thinking(_) | ContentBlock::ToolUse(_) | ContentBlock::ToolResult(_)
        )
    })
}

fn speaker(msg: &Msg) -> String {
    match msg.name.as_deref().filter(|name| has_text(name)) {
        Some(name) => name.to_string(),
        None => match msg.role {
            MsgRole::User => "USER",
            MsgRole::Assistant => "ASSISTANT",
            MsgRole::System => "SYSTEM",
            MsgRole::Tool => "TOOL",
        }
        .to_string(),
    }
}

fn flush_dialogue(steps: &mut Vec<Value>, dialogue: &mut Vec<&Msg>, prompt: &str) -> Result<()> {
    if dialogue.is_empty() {
        return Ok(());
    }
    let mut history = String::from(prompt);
    history.push_str("<history>\n");
    let mut media_contents: Vec<Value> = Vec::new();

    for msg in dialogue.iter() {
        let allow_native_doc = msg.role == MsgRole::User;
        let mut msg_text = String::new();
        for block in msg.content.iter() {
            if let Some(txt) = extract_text_or_hint(block) {
                if !msg_text.is_empty() {
                    msg_text.push('\n');
                }
                msg_text.push_str(txt);
            } else if let ContentBlock::Document(doc) = block {
                if !allow_native_doc {
                    let rendered = crate::common::document::render(doc);
                    if !rendered.is_empty() {
                        if !msg_text.is_empty() {
                            msg_text.push('\n');
                        }
                        msg_text.push_str(&rendered);
                    }
                } else {
                    media_contents.push(media::to_content(block)?);
                }
            } else {
                media_contents.push(media::to_content(block)?);
            }
        }
        history.push_str(&format!("{}: {}\n", speaker(msg), msg_text));
    }
    history.push_str("</history>");

    let mut contents = Vec::with_capacity(1 + media_contents.len());
    contents.push(text_content(&history));
    contents.extend(media_contents);
    steps.push(user_input_step(contents));
    dialogue.clear();
    Ok(())
}

fn append_system_text(msg: &Msg, parts: &mut Vec<String>) {
    for block in msg.content.iter() {
        if let Some(text) = extract_text_or_hint(block) {
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        } else if let ContentBlock::Document(doc) = block {
            let rendered = crate::common::document::render(doc);
            if !rendered.is_empty() {
                parts.push(rendered);
            }
        }
    }
}

fn extract_leading_system_media(msg: &Msg) -> Result<Vec<Value>> {
    let mut media = Vec::new();
    for block in msg.content.iter() {
        if !matches!(
            block,
            ContentBlock::Text(_) | ContentBlock::Hint(_) | ContentBlock::Document(_)
        ) {
            media.push(media::to_content(block)?);
        }
    }
    Ok(media)
}

fn map_non_leading_message_steps(msg: &Msg) -> Result<Vec<Value>> {
    match msg.role {
        MsgRole::Assistant => map_assistant_steps(msg),
        MsgRole::User | MsgRole::Tool | MsgRole::System => {
            map_user_or_tool_or_mid_system_steps(msg, msg.role)
        }
    }
}

fn map_user_or_tool_or_mid_system_steps(msg: &Msg, role: MsgRole) -> Result<Vec<Value>> {
    let allow_native_document = role == MsgRole::User;
    let mut steps: Vec<Value> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    for block in msg.content.iter() {
        if let ContentBlock::ToolResult(tool_result) = block {
            flush_content_step(&mut steps, &mut pending, StepKind::UserInput);
            steps.push(map_tool_result_step(tool_result)?);
        } else {
            add_content_block(&mut pending, block, allow_native_document)?;
        }
    }
    flush_content_step(&mut steps, &mut pending, StepKind::UserInput);
    Ok(steps)
}

fn map_assistant_steps(msg: &Msg) -> Result<Vec<Value>> {
    let mut steps: Vec<Value> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    for block in msg.content.iter() {
        match block {
            ContentBlock::Thinking(thinking) => {
                flush_content_step(&mut steps, &mut pending, StepKind::ModelOutput);
                steps.extend(map_thinking_steps(thinking));
            }
            ContentBlock::ToolUse(tool_use) => {
                flush_content_step(&mut steps, &mut pending, StepKind::ModelOutput);
                steps.push(map_tool_use_step(tool_use)?);
            }
            other => add_content_block(&mut pending, other, false)?,
        }
    }
    flush_content_step(&mut steps, &mut pending, StepKind::ModelOutput);
    Ok(steps)
}

#[derive(Clone, Copy)]
enum StepKind {
    UserInput,
    ModelOutput,
}

fn flush_content_step(steps: &mut Vec<Value>, pending: &mut Vec<Value>, kind: StepKind) {
    if pending.is_empty() {
        return;
    }
    let step = match kind {
        StepKind::UserInput => user_input_step(std::mem::take(pending)),
        StepKind::ModelOutput => model_output_step(std::mem::take(pending)),
    };
    steps.push(step);
}

fn user_input_step(content: Vec<Value>) -> Value {
    json!({ "type": "user_input", "content": content })
}

fn model_output_step(content: Vec<Value>) -> Value {
    json!({ "type": "model_output", "content": content })
}

fn text_content(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn map_thinking_steps(thinking: &ThinkingBlock) -> Vec<Value> {
    let entries = thinking
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(METADATA_THOUGHTS))
        .and_then(Value::as_array);
    let Some(entries) = entries.filter(|entries| !entries.is_empty()) else {
        if has_text(&thinking.thinking) {
            tracing::debug!(
                "Skipping unsigned ThinkingBlock because the Interactions API requires \
                 ThoughtStep.signature for replay"
            );
        }
        return Vec::new();
    };
    let mut steps = Vec::new();
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let signature = entry
            .get(THOUGHT_SIGNATURE_KEY)
            .and_then(Value::as_str)
            .filter(|signature| has_text(signature));
        let Some(signature) = signature else {
            tracing::debug!("Skipping ThoughtStep entry without signature");
            continue;
        };
        let mut step = Map::new();
        step.insert("type".to_string(), json!("thought"));
        step.insert(THOUGHT_SIGNATURE_KEY.to_string(), json!(signature));
        if let Some(summary) = entry
            .get(THOUGHT_SUMMARY_KEY)
            .and_then(Value::as_str)
            .filter(|summary| !summary.is_empty())
        {
            step.insert("summary".to_string(), json!([text_content(summary)]));
        }
        steps.push(Value::Object(step));
    }
    steps
}

fn map_tool_use_step(block: &ToolUseBlock) -> Result<Value> {
    if !has_text(&block.id) || !has_text(&block.name) {
        return Err(invalid(
            "ToolUseBlock requires non-blank id and name for Interactions API",
        ));
    }
    let arguments = resolve_tool_use_arguments(block)?;
    Ok(json!({
        "type": "function_call",
        "id": block.id,
        "name": block.name,
        "arguments": arguments,
    }))
}

fn resolve_tool_use_arguments(block: &ToolUseBlock) -> Result<Value> {
    if !block.input.is_empty() {
        return Ok(Value::Object(block.input.clone()));
    }
    if let Some(raw) = block.content.as_deref().filter(|raw| has_text(raw)) {
        let parsed: Value = serde_json::from_str(raw).map_err(|e| {
            invalid(format!(
                "Failed to parse ToolUseBlock JSON arguments for tool '{}': {}",
                block.name, e
            ))
        })?;
        return match parsed {
            Value::Object(map) => Ok(Value::Object(map)),
            Value::Null => Ok(Value::Object(Map::new())),
            _ => Err(invalid(format!(
                "Failed to parse ToolUseBlock JSON arguments for tool '{}': expected a JSON object",
                block.name
            ))),
        };
    }
    Ok(Value::Object(Map::new()))
}

fn map_tool_result_step(block: &ToolResultBlock) -> Result<Value> {
    let call_id = block
        .id
        .as_deref()
        .filter(|id| has_text(id))
        .ok_or_else(|| {
            invalid("ToolResultBlock requires non-blank id (call_id) for Interactions API")
        })?;
    let mut step = Map::new();
    step.insert("type".to_string(), json!("function_result"));
    step.insert("call_id".to_string(), json!(call_id));
    step.insert("result".to_string(), map_tool_result_union(block)?);
    if let Some(name) = block.name.as_deref().filter(|name| has_text(name)) {
        step.insert("name".to_string(), json!(name));
    }
    if matches!(
        block.state,
        ToolResultState::Error | ToolResultState::Denied | ToolResultState::Interrupted
    ) {
        step.insert("is_error".to_string(), json!(true));
    }
    Ok(Value::Object(step))
}

fn map_tool_result_union(block: &ToolResultBlock) -> Result<Value> {
    let output = &block.output;
    if output.is_empty() {
        return Ok(json!(""));
    }
    let has_rich_media = output.iter().any(|item| {
        matches!(
            item,
            ContentBlock::Image(_)
                | ContentBlock::Audio(_)
                | ContentBlock::Video(_)
                | ContentBlock::Data(_)
                | ContentBlock::Document(_)
        )
    });
    if !has_rich_media {
        let text = output
            .iter()
            .filter_map(extract_text_or_hint)
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(json!(text));
    }
    let mut subcontents = Vec::with_capacity(output.len());
    for item in output {
        if let Some(text) = extract_text_or_hint(item) {
            subcontents.push(text_content(text));
        } else {
            subcontents.push(media::to_function_result_subcontent(item)?);
        }
    }
    Ok(Value::Array(subcontents))
}

fn add_content_block(
    target: &mut Vec<Value>,
    block: &ContentBlock,
    allow_native_document: bool,
) -> Result<()> {
    match block {
        ContentBlock::Text(text) => {
            target.push(text_content(&text.text));
        }
        ContentBlock::Hint(hint) => {
            if let Some(text) = hint.hint.as_deref() {
                target.push(text_content(text));
            }
        }
        ContentBlock::Document(doc) if !allow_native_document => {
            let rendered = crate::common::document::render(doc);
            target.push(text_content(&rendered));
        }
        other => target.push(media::to_content(other)?),
    }
    Ok(())
}

fn extract_text_or_hint(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Text(text) => Some(&text.text),
        ContentBlock::Hint(HintBlock { hint, .. }) => hint.as_deref(),
        _ => None,
    }
}

fn map_tools(tools: &[ToolSchema]) -> Result<Value> {
    let mut mapped = Vec::with_capacity(tools.len());
    for schema in tools {
        if is_tool_search_schema(schema) || schema.defer_loading == Some(true) {
            return Err(invalid(format!(
                "ToolSearch and deferLoading are not supported in stateless Slice 1 (tool: {})",
                schema.name
            )));
        }
        if !has_text(&schema.name) {
            return Err(invalid("ToolSchema name must not be blank"));
        }
        let mut function = Map::new();
        function.insert("type".to_string(), json!("function"));
        function.insert("name".to_string(), json!(schema.name));
        function.insert("description".to_string(), json!(schema.description));
        function.insert(
            "parameters".to_string(),
            Value::Object(schema.parameters.clone()),
        );
        mapped.push(Value::Object(function));
    }
    Ok(Value::Array(mapped))
}

fn map_generation_config(options: &GenerateOptions) -> Result<Option<Value>> {
    let mut config = Map::new();
    if let Some(temperature) = options.temperature {
        config.insert("temperature".to_string(), json!(temperature));
    }
    if let Some(top_p) = options.top_p {
        config.insert("top_p".to_string(), json!(top_p));
    }
    if let Some(max_tokens) = options.max_tokens {
        config.insert("max_output_tokens".to_string(), json!(max_tokens));
    }
    if let Some(seed) = options.seed {
        if seed < i32::MIN as i64 || seed > i32::MAX as i64 {
            return Err(invalid(format!(
                "seed must fit within signed 32-bit integer range: {seed}"
            )));
        }
        config.insert("seed".to_string(), json!(seed as i32));
    }
    if let Some(effort) = options.reasoning_effort.as_deref().filter(|e| has_text(e)) {
        config.insert("thinking_level".to_string(), map_thinking_level(effort)?);
    }
    if let Some(include_thoughts) = options.include_thoughts {
        config.insert(
            "thinking_summaries".to_string(),
            json!(if include_thoughts { "auto" } else { "none" }),
        );
    }
    if let Some(choice) = &options.tool_choice {
        config.insert("tool_choice".to_string(), map_tool_choice(choice)?);
    }
    if config.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Object(config)))
    }
}

fn map_thinking_level(reasoning_effort: &str) -> Result<Value> {
    let normalized = reasoning_effort.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "minimal" | "low" | "medium" | "high" | "xhigh" => Ok(json!(normalized)),
        _ => Err(invalid(format!(
            "Unsupported reasoningEffort '{reasoning_effort}'; expected one of: minimal, low, medium, high, xhigh"
        ))),
    }
}

fn map_tool_choice(tool_choice: &ToolChoice) -> Result<Value> {
    match tool_choice {
        ToolChoice::Auto => Ok(json!({ "tool_choice_type": "auto" })),
        ToolChoice::None => Ok(json!({ "tool_choice_type": "none" })),
        ToolChoice::Required => Ok(json!({ "tool_choice_type": "any" })),
        ToolChoice::Specific { tool_name } => Ok(json!({
            "tool_choice_config": {
                "allowed_tools": {
                    "mode": "any",
                    "tools": [tool_name],
                },
            },
        })),
    }
}

fn map_response_format(
    response_format: Option<&agentscope_core::ResponseFormat>,
) -> Result<Option<Value>> {
    let Some(response_format) = response_format else {
        return Ok(None);
    };
    let format_type = response_format.format_type.as_str();
    if !has_text(format_type) || format_type.eq_ignore_ascii_case("text") {
        return Ok(None);
    }
    if format_type.eq_ignore_ascii_case("json_object") {
        return Ok(Some(json!({
            "type": "text",
            "mime_type": "application/json",
        })));
    }
    if format_type.eq_ignore_ascii_case("json_schema") {
        let schema = response_format.json_schema.as_ref().ok_or_else(|| {
            invalid(
                "ResponseFormat 'json_schema' requires a non-null JsonSchema with schema definition",
            )
        })?;
        return Ok(Some(json!({
            "type": "text",
            "mime_type": "application/json",
            "schema": schema.schema,
        })));
    }
    Err(invalid(format!(
        "Unsupported ResponseFormat type: {format_type}"
    )))
}

fn validate_options(
    options: &GenerateOptions,
    configured_api_key: &str,
    configured_base_url: &str,
) -> Result<()> {
    if !options.additional_body_params.is_empty() {
        let mut keys: Vec<&str> = options
            .additional_body_params
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        return Err(invalid(format!(
            "additionalBodyParams are not supported in stateless Slice 1 (found keys: [{}])",
            keys.join(", ")
        )));
    }
    if let Some(api_key) = options.api_key.as_deref().filter(|key| has_text(key)) {
        if api_key != configured_api_key {
            return Err(invalid(
                "Per-request apiKey override is not supported on GeminiInteractionsChatModel",
            ));
        }
    }
    if let Some(base_url) = options.base_url.as_deref().filter(|url| has_text(url)) {
        if base_url != configured_base_url {
            return Err(invalid(
                "Per-request baseUrl override is not supported on GeminiInteractionsChatModel",
            ));
        }
    }
    if options.endpoint_path.as_deref().is_some_and(has_text) {
        return Err(invalid(
            "endpointPath override is not supported on GeminiInteractionsChatModel",
        ));
    }
    if !options.additional_headers.is_empty() {
        return Err(invalid(
            "Per-request additionalHeaders are not supported on GeminiInteractionsChatModel",
        ));
    }
    if !options.additional_query_params.is_empty() {
        return Err(invalid(
            "Per-request additionalQueryParams are not supported on GeminiInteractionsChatModel",
        ));
    }
    reject_unsupported(options.top_k.is_some(), "topK")?;
    reject_unsupported(options.frequency_penalty.is_some(), "frequencyPenalty")?;
    reject_unsupported(options.presence_penalty.is_some(), "presencePenalty")?;
    reject_unsupported(options.thinking_budget.is_some(), "thinkingBudget")?;
    reject_unsupported(options.cache_control.is_some(), "cacheControl")?;
    reject_unsupported(options.parallel_tool_calls.is_some(), "parallelToolCalls")?;
    reject_unsupported(
        options.max_completion_tokens.is_some(),
        "maxCompletionTokens",
    )?;
    Ok(())
}

fn reject_unsupported(present: bool, option_name: &str) -> Result<()> {
    if present {
        return Err(invalid(format!(
            "GenerateOptions.{option_name} is not supported by Gemini Interactions API Slice 1"
        )));
    }
    Ok(())
}

/// Request-validation failure: non-retryable [`Error::Model`].
pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Model(message.into())
}

/// Whether a string has non-whitespace content (Java `hasText`).
pub(crate) fn has_text(value: &str) -> bool {
    !value.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::{
        Base64Source, ChatUsage, ImageBlock, JsonSchema, ResponseFormat, Source, TextBlock,
        URLSource,
    };

    const MODEL: &str = "gemini-2.5-flash";

    fn user_msg(text: &str) -> Msg {
        Msg::user(text)
    }

    fn map_plain(messages: &[Msg], tools: &[ToolSchema], options: &GenerateOptions) -> Value {
        map_request(
            messages,
            tools,
            options,
            MODEL,
            "key-1",
            "https://example.com",
            true,
            None,
        )
        .unwrap()
    }

    fn rejects(messages: &[Msg], options: &GenerateOptions, expected: &str) {
        let err = map_request(
            messages,
            &[],
            options,
            MODEL,
            "key-1",
            "https://example.com",
            true,
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(expected),
            "expected {expected:?} in {err}"
        );
        assert!(
            !err.is_retryable(),
            "validation error must not be retryable: {err}"
        );
    }

    #[test]
    fn maps_stateless_flags_and_generation_config() {
        let options = GenerateOptions::builder()
            .model_name("gemini-2.5-pro")
            .stream(false)
            .temperature(0.25)
            .top_p(0.9)
            .max_tokens(2048)
            .seed(42)
            .reasoning_effort("HIGH")
            .include_thoughts(true)
            .tool_choice(ToolChoice::Specific {
                tool_name: "lookup".to_string(),
            })
            .build();
        let tool = ToolSchema::new("lookup", "Lookup record").parameters(
            json!({"type": "object", "properties": {"q": {"type": "string"}}})
                .as_object()
                .cloned()
                .unwrap(),
        );

        let body = map_plain(&[user_msg("hello")], &[tool], &options);
        let wrapped = wrap_stateless_request(body.clone());
        assert_eq!(wrapped["automatic_continuation"], json!(false));
        assert_eq!(wrapped["body"], body);

        assert_eq!(body["store"], json!(false));
        assert_eq!(body["stream"], json!(false));
        assert_eq!(body["model"], json!("gemini-2.5-pro"));

        let cfg = &body["generation_config"];
        assert_eq!(cfg["temperature"], json!(0.25));
        assert_eq!(cfg["top_p"], json!(0.9));
        assert_eq!(cfg["max_output_tokens"], json!(2048));
        assert_eq!(cfg["seed"], json!(42));
        assert_eq!(cfg["thinking_level"], json!("high"));
        assert_eq!(cfg["thinking_summaries"], json!("auto"));
        let allowed = &cfg["tool_choice"]["tool_choice_config"]["allowed_tools"];
        assert_eq!(allowed["mode"], json!("any"));
        assert_eq!(allowed["tools"], json!(["lookup"]));

        let function = &body["tools"][0];
        assert_eq!(function["type"], json!("function"));
        assert_eq!(function["name"], json!("lookup"));
        assert_eq!(function["description"], json!("Lookup record"));
        assert_eq!(function["parameters"]["type"], json!("object"));
    }

    #[test]
    fn maps_all_reasoning_efforts_and_tool_choices() {
        for effort in ["minimal", "low", "medium", "high", "xhigh"] {
            let options = GenerateOptions::builder()
                .reasoning_effort(effort)
                .include_thoughts(false)
                .build();
            let body = map_plain(&[user_msg("hi")], &[], &options);
            assert_eq!(body["generation_config"]["thinking_level"], json!(effort));
            assert_eq!(
                body["generation_config"]["thinking_summaries"],
                json!("none")
            );
        }

        for (choice, expected) in [
            (ToolChoice::Auto, json!("auto")),
            (ToolChoice::None, json!("none")),
            (ToolChoice::Required, json!("any")),
        ] {
            let options = GenerateOptions::builder().tool_choice(choice).build();
            let body = map_plain(&[user_msg("hi")], &[], &options);
            assert_eq!(
                body["generation_config"]["tool_choice"]["tool_choice_type"],
                expected
            );
        }
    }

    #[test]
    fn structured_output_uses_the_response_format_wire_shape() {
        let schema = JsonSchema::new(
            "Answer",
            json!({
                "type": "object",
                "properties": {"answer": {"type": "string"}},
                "required": ["answer"]
            })
            .as_object()
            .cloned()
            .unwrap(),
        );
        let options = GenerateOptions::builder()
            .response_format(ResponseFormat::json_schema(schema))
            .build();
        let body = map_plain(&[user_msg("extract")], &[], &options);
        assert!(!body.as_object().unwrap().contains_key("response_mime_type"));
        let rf = &body["response_format"];
        assert_eq!(rf["type"], json!("text"));
        assert_eq!(rf["mime_type"], json!("application/json"));
        assert_eq!(rf["schema"]["type"], json!("object"));
        assert_eq!(
            rf["schema"]["properties"]["answer"]["type"],
            json!("string")
        );

        let json_object = GenerateOptions::builder()
            .response_format(ResponseFormat::json_object())
            .build();
        let body = map_plain(&[user_msg("json")], &[], &json_object);
        assert_eq!(
            body["response_format"]["mime_type"],
            json!("application/json")
        );
        assert!(body["response_format"].get("schema").is_none());

        let text = GenerateOptions::builder()
            .response_format(ResponseFormat::text())
            .build();
        let body = map_plain(&[user_msg("text")], &[], &text);
        assert!(body.get("response_format").is_none());

        let bogus = GenerateOptions::builder()
            .response_format(ResponseFormat::builder().format_type("yaml").build())
            .build();
        rejects(
            &[user_msg("x")],
            &bogus,
            "Unsupported ResponseFormat type: yaml",
        );
    }

    #[test]
    fn leading_and_mid_conversation_system_messages() {
        let leading_sys = Msg::system("System rule 1");
        let leading_sys2 = Msg::system("System rule 2");
        let user1 = Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("Question")),
            ContentBlock::Image(ImageBlock::new(Source::Base64(Base64Source::new(
                "image/png",
                "aGVsbG8=",
            )))),
        ]);
        let mid_sys = Msg::system("Injected reminder");
        let user2 = user_msg("Next question");
        let options = GenerateOptions::default();
        let body = map_request(
            &[leading_sys, leading_sys2, user1, mid_sys, user2],
            &[],
            &options,
            MODEL,
            "",
            "",
            false,
            None,
        )
        .unwrap();

        assert_eq!(
            body["system_instruction"],
            json!("System rule 1\n\nSystem rule 2")
        );
        let steps = body["input"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["type"], json!("user_input"));
        assert_eq!(steps[0]["content"][1]["type"], json!("image"));
        assert_eq!(steps[1]["type"], json!("user_input"));
        assert_eq!(steps[1]["content"][0]["text"], json!("Injected reminder"));
        assert_eq!(steps[2]["type"], json!("user_input"));
        assert_eq!(steps[2]["content"][0]["text"], json!("Next question"));
    }

    #[test]
    fn thinking_signature_tool_use_and_multimodal_tool_result_round_trip() {
        let thinking = ThinkingBlock::builder()
            .thinking("summarized thought")
            .metadata(
                json!({
                    METADATA_THOUGHTS: [
                        {"signature": "sig_1", "summary": "Checking "},
                        {"signature": "sig_only"},
                        {"summary": "missing signature"},
                        "not-an-object"
                    ]
                })
                .as_object()
                .cloned()
                .unwrap(),
            )
            .build();
        let assistant = Msg::assistant_blocks(vec![
            ContentBlock::Thinking(thinking),
            ContentBlock::Text(TextBlock::new("Tokyo is the answer.")),
            ContentBlock::ToolUse(
                ToolUseBlock::builder()
                    .id("call_1")
                    .name("get_weather")
                    .input(json!({"city": "Tokyo"}).as_object().cloned().unwrap())
                    .build(),
            ),
            ContentBlock::ToolUse(
                ToolUseBlock::builder()
                    .id("call_2")
                    .name("get_time")
                    .content("{\"tz\":\"UTC\"}")
                    .build(),
            ),
        ]);
        let tool = Msg::tool_blocks(vec![
            ToolResultBlock::builder()
                .id("call_1")
                .name("get_weather")
                .outputs(vec![
                    ContentBlock::Text(TextBlock::new("sunny")),
                    ContentBlock::Image(ImageBlock::new(Source::Base64(Base64Source::new(
                        "image/png",
                        "cG5n",
                    )))),
                ])
                .state(ToolResultState::Success)
                .build(),
            ToolResultBlock::builder()
                .id("call_2")
                .name("get_time")
                .output(ContentBlock::Text(TextBlock::new("timeout")))
                .state(ToolResultState::Error)
                .build(),
        ]);

        let body = map_plain(
            &[user_msg("Weather?"), assistant, tool],
            &[],
            &GenerateOptions::default(),
        );
        let steps = body["input"].as_array().unwrap();

        // user_input, thought(sig_1), thought(sig_only), model_output(text), function_call x2, function_result x2
        assert_eq!(steps.len(), 8);
        assert_eq!(steps[0]["type"], json!("user_input"));
        assert_eq!(steps[1]["type"], json!("thought"));
        assert_eq!(steps[1]["signature"], json!("sig_1"));
        assert_eq!(
            steps[1]["summary"],
            json!([{"type": "text", "text": "Checking "}])
        );
        assert_eq!(steps[2]["signature"], json!("sig_only"));
        assert!(steps[2].get("summary").is_none());
        assert_eq!(steps[3]["type"], json!("model_output"));
        assert_eq!(
            steps[3]["content"][0]["text"],
            json!("Tokyo is the answer.")
        );
        assert_eq!(steps[4]["type"], json!("function_call"));
        assert_eq!(steps[4]["id"], json!("call_1"));
        assert_eq!(steps[4]["arguments"]["city"], json!("Tokyo"));
        assert_eq!(steps[5]["id"], json!("call_2"));
        assert_eq!(steps[5]["arguments"], json!({"tz": "UTC"}));
        assert_eq!(steps[6]["type"], json!("function_result"));
        assert_eq!(steps[6]["call_id"], json!("call_1"));
        assert_eq!(steps[6]["name"], json!("get_weather"));
        let parts = steps[6]["result"].as_array().unwrap();
        assert_eq!(parts[0], json!({"type": "text", "text": "sunny"}));
        assert_eq!(parts[1]["type"], json!("image"));
        assert_eq!(parts[1]["mime_type"], json!("image/png"));
        assert_eq!(steps[7]["call_id"], json!("call_2"));
        assert_eq!(steps[7]["is_error"], json!(true));
        assert_eq!(steps[7]["result"], json!("timeout"));
    }

    #[test]
    fn unsigned_thinking_and_empty_output_are_handled() {
        let assistant = Msg::assistant_blocks(vec![
            ContentBlock::Thinking(ThinkingBlock::new("unsigned thought")),
            ContentBlock::Text(TextBlock::new("ok")),
        ]);
        let tool = Msg::tool_blocks(vec![ToolResultBlock::builder().id("c1").build()]);
        let body = map_plain(
            &[user_msg("hi"), assistant, tool],
            &[],
            &GenerateOptions::default(),
        );
        let steps = body["input"].as_array().unwrap();
        // user_input, model_output, function_result (unsigned thought dropped)
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[1]["type"], json!("model_output"));
        assert_eq!(steps[2]["result"], json!(""));
        assert!(steps[2].get("is_error").is_none());
    }

    #[test]
    fn fail_fast_rejections_for_stateful_params_and_unsupported_options() {
        let messages = [user_msg("hi")];

        let mut body = GenerateOptions::default();
        body.additional_body_params
            .insert("foo".to_string(), json!(1));
        rejects(&messages, &body, "additionalBodyParams");
        rejects(&messages, &body, "foo");

        rejects(
            &messages,
            &GenerateOptions::builder().api_key("override-key").build(),
            "apiKey",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().base_url("https://other").build(),
            "baseUrl",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().endpoint_path("/custom").build(),
            "endpointPath",
        );
        let mut headers = GenerateOptions::default();
        headers
            .additional_headers
            .insert("x-extra".to_string(), "1".to_string());
        rejects(&messages, &headers, "additionalHeaders");
        let mut query = GenerateOptions::default();
        query
            .additional_query_params
            .insert("alt".to_string(), "sse".to_string());
        rejects(&messages, &query, "additionalQueryParams");

        rejects(
            &messages,
            &GenerateOptions::builder().top_k(20).build(),
            "GenerateOptions.topK",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().frequency_penalty(0.5).build(),
            "GenerateOptions.frequencyPenalty",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().presence_penalty(0.5).build(),
            "GenerateOptions.presencePenalty",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().thinking_budget(1024).build(),
            "GenerateOptions.thinkingBudget",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().cache_control(true).build(),
            "GenerateOptions.cacheControl",
        );
        rejects(
            &messages,
            &GenerateOptions::builder().parallel_tool_calls(true).build(),
            "GenerateOptions.parallelToolCalls",
        );
        rejects(
            &messages,
            &GenerateOptions::builder()
                .max_completion_tokens(100)
                .build(),
            "GenerateOptions.maxCompletionTokens",
        );

        // Matching overrides are accepted (they equal the configured values).
        let matching = GenerateOptions::builder()
            .api_key("key-1")
            .base_url("https://example.com")
            .build();
        assert!(map_request(
            &messages,
            &[],
            &matching,
            MODEL,
            "key-1",
            "https://example.com",
            true,
            None
        )
        .is_ok());
    }

    #[test]
    fn rejects_blank_model_empty_messages_bad_seed_and_bad_effort() {
        let opts = GenerateOptions::default();
        let err = map_request(&[user_msg("hi")], &[], &opts, "  ", "", "", true, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("modelName must not be blank"));

        let err = map_request(&[], &[], &opts, MODEL, "", "", true, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("messages must not be null or empty"));

        rejects(
            &[user_msg("hi")],
            &GenerateOptions::builder()
                .seed(i64::from(i32::MAX) + 1)
                .build(),
            "seed must fit within signed 32-bit integer range",
        );
        rejects(
            &[user_msg("hi")],
            &GenerateOptions::builder()
                .reasoning_effort("extreme")
                .build(),
            "Unsupported reasoningEffort 'extreme'",
        );
    }

    #[test]
    fn only_system_messages_are_rejected() {
        let err = map_request(
            &[Msg::system("rules only")],
            &[],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("at least one non-system input step"));
    }

    #[test]
    fn rejects_tool_search_deferred_tools_and_blank_names() {
        let mut deferred = ToolSchema::new("deferred", "d");
        deferred.defer_loading = Some(true);
        let err = map_request(
            &[user_msg("hi")],
            &[deferred],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ToolSearch and deferLoading are not supported"));

        let blank = ToolSchema::new("  ", "d");
        let err = map_request(
            &[user_msg("hi")],
            &[blank],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ToolSchema name must not be blank"));

        let search = crate::common::tool_search_schema("search tools");
        let err = map_request(
            &[user_msg("hi")],
            &[search],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ToolSearch and deferLoading"));
    }

    #[test]
    fn rejects_tool_use_and_tool_result_without_ids_and_bad_arguments() {
        let no_id = Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
            "",
            "f",
            Map::new(),
        ))]);
        let err = map_request(
            &[user_msg("hi"), no_id],
            &[],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ToolUseBlock requires non-blank id and name"));

        let bad_json = Msg::assistant_blocks(vec![ContentBlock::ToolUse(
            ToolUseBlock::builder()
                .id("c1")
                .name("f")
                .content("{not-json")
                .build(),
        )]);
        let err = map_request(
            &[user_msg("hi"), bad_json],
            &[],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Failed to parse ToolUseBlock JSON arguments for tool 'f'"));

        let result_no_id = Msg::tool_blocks(vec![ToolResultBlock::of(ContentBlock::Text(
            TextBlock::new("x"),
        ))]);
        let err = map_request(
            &[user_msg("hi"), result_no_id],
            &[],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ToolResultBlock requires non-blank id (call_id)"));
    }

    #[test]
    fn multi_agent_formatter_folds_dialogue_and_keeps_tool_sequences() {
        let msg = |role: MsgRole, name: Option<&str>, text: &str| {
            let mut m = Msg::text(role, text);
            m.name = name.map(str::to_string);
            m
        };
        let messages = vec![
            Msg::system("You are a judge"),
            msg(MsgRole::User, Some("alice"), "Hi"),
            msg(MsgRole::Assistant, Some("bob"), "Hello"),
            msg(MsgRole::Assistant, None, "How can I help?"),
            Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                "c1",
                "lookup",
                Map::new(),
            ))]),
            Msg::tool_blocks(vec![ToolResultBlock::builder()
                .id("c1")
                .name("lookup")
                .output(ContentBlock::Text(TextBlock::new("found")))
                .build()]),
            msg(MsgRole::Assistant, None, "Done"),
        ];
        let formatted =
            format_multi_agent_steps(&messages, DEFAULT_CONVERSATION_HISTORY_PROMPT).unwrap();
        assert_eq!(
            formatted.system_instruction.as_deref(),
            Some("You are a judge")
        );
        let steps = formatted.steps;
        // history(alice,bob,assistant), function_call, function_result, history(Done)
        assert_eq!(steps.len(), 4);
        let history = steps[0]["content"][0]["text"].as_str().unwrap();
        assert!(history.starts_with("# Conversation History\n"));
        assert!(history.contains("<history>\n"));
        assert!(history.contains("alice: Hi\n"));
        assert!(history.contains("bob: Hello\n"));
        assert!(history.contains("ASSISTANT: How can I help?\n"));
        assert!(history.ends_with("</history>"));
        assert!(!history.contains("Done"));
        assert_eq!(steps[1]["type"], json!("function_call"));
        assert_eq!(steps[2]["type"], json!("function_result"));
        let tail = steps[3]["content"][0]["text"].as_str().unwrap();
        assert!(tail.contains("ASSISTANT: Done\n"));

        // Through map_request: the formatter is selected by the prompt option.
        let body = map_request(
            &messages,
            &[],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            true,
            Some(DEFAULT_CONVERSATION_HISTORY_PROMPT),
        )
        .unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn leading_system_media_spills_over_into_a_user_input_step() {
        // A System message carrying media cannot be built through the public constructor
        // (`Msg::new` rejects non-text system blocks); `with_content` reproduces the shape a
        // deserialized message can carry.
        let sys = Msg::system("rules").with_content(vec![
            ContentBlock::Text(TextBlock::new("rules")),
            ContentBlock::Image(ImageBlock::new(Source::Url(URLSource::new(
                "https://example.com/a.png",
            )))),
        ]);
        let body = map_plain(&[sys, user_msg("hi")], &[], &GenerateOptions::default());
        assert_eq!(body["system_instruction"], json!("rules"));
        let steps = body["input"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["type"], json!("user_input"));
        assert_eq!(steps[0]["content"][0]["type"], json!("image"));
    }

    #[test]
    fn non_user_documents_are_rendered_as_text_and_user_documents_stay_native() {
        let doc = agentscope_core::DocumentBlock::builder()
            .source(Source::Url(URLSource::new(
                "https://example.com/report.pdf",
            )))
            .name("report.pdf")
            .mime_type("application/pdf")
            .build();
        let user = Msg::user_blocks(vec![ContentBlock::Document(doc.clone())]);
        let assistant = Msg::assistant_blocks(vec![ContentBlock::Document(doc)]);
        let body = map_plain(&[user, assistant], &[], &GenerateOptions::default());
        let steps = body["input"].as_array().unwrap();
        assert_eq!(steps[0]["content"][0]["type"], json!("document"));
        assert_eq!(
            steps[0]["content"][0]["mime_type"],
            json!("application/pdf")
        );
        assert_eq!(steps[1]["type"], json!("model_output"));
        assert!(steps[1]["content"][0]["type"] == "text");
        assert!(steps[1]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[document: report.pdf"));
    }

    #[test]
    fn hint_blocks_map_to_text_and_none_hints_are_skipped() {
        // USER messages reject Hint blocks in the public constructor; `with_content` yields
        // the shape a deserialized message can carry.
        let msg = Msg::user("placeholder").with_content(vec![
            ContentBlock::Hint(HintBlock::builder().hint("hint text").build()),
            ContentBlock::Hint(HintBlock::builder().build()),
        ]);
        let body = map_plain(&[msg], &[], &GenerateOptions::default());
        let steps = body["input"].as_array().unwrap();
        assert_eq!(steps.len(), 1);
        let content = steps[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], json!("hint text"));
    }

    #[test]
    fn stream_falls_back_to_the_default_when_unset() {
        let body = map_request(
            &[user_msg("hi")],
            &[],
            &GenerateOptions::default(),
            MODEL,
            "",
            "",
            false,
            None,
        )
        .unwrap();
        assert_eq!(body["stream"], json!(false));
        assert_eq!(body["input"][0]["content"][0]["text"], json!("hi"));
        // empty maps never carry optional sections
        assert!(body.get("system_instruction").is_none());
        assert!(body.get("tools").is_none());
        assert!(body.get("generation_config").is_none());
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn unused_import_guard_for_chat_usage() {
        // ChatUsage is referenced by the parser tests through the core crate; keep the
        // import list honest here without adding another dependency.
        let _usage = ChatUsage::default();
    }
}
