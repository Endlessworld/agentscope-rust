//! The Anthropic [`Model`] implementation.
//!
//! Java drives the official Anthropic SDK (`AnthropicOkHttpClient`). Rust has no
//! equivalent core dependency, so this model speaks the Messages wire protocol
//! itself through an injected [`HttpTransport`], keeping the whole adapter
//! offline-testable. This follows option (b) from `MODEL__GAP_TRACKER.md` §4.2
//! (`reqwest` + hand-written DTO/parser, exactly like the ollama/dashscope
//! adapters).

use std::sync::Arc;

use futures::stream::BoxStream;
use futures::StreamExt;

use agentscope_core::model::catalog::{descriptor_for, ModelDescriptor};
use agentscope_core::{ChatResponse, Error, GenerateOptions, Model, Msg, Result, ToolSchema};

use crate::anthropic::converter::{
    apply_cache_control, apply_extra_body_params, build_request_with_server_tools, extra_headers,
    extract_system_message, to_anthropic_messages_with_directives, to_multi_agent_messages,
    ChatFormatOptions,
};
use crate::anthropic::credential::{
    AnthropicAuthMode, ANTHROPIC_VERSION, DEFAULT_BASE_URL, LEGACY_ANTHROPIC_VERSION,
    MESSAGES_ENDPOINT,
};
use crate::anthropic::dto::{
    AnthropicMessageResponse, AnthropicRequest, AnthropicStreamEvent, AnthropicToolEntry,
    SystemPrompt,
};
use crate::anthropic::parser::{parse_message, AnthropicStreamIncrementer};
use crate::anthropic::server_tool::AnthropicServerTool;
use crate::common::{HttpRequestSpec, SharedTransport};

/// Anthropic API version header name.
pub const ANTHROPIC_VERSION_HEADER: &str = "anthropic-version";

/// A chat model backed by the Anthropic Messages API.
pub struct AnthropicChatModel {
    model_name: String,
    auth_mode: AnthropicAuthMode,
    secret: String,
    base_url: String,
    transport: SharedTransport,
    default_options: GenerateOptions,
    stream: bool,
    cache_ttl: Option<String>,
    context_window_size: usize,
    descriptor: Option<Arc<ModelDescriptor>>,
    /// Built-in Anthropic server tools declared alongside the client tools.
    server_tools: Vec<AnthropicServerTool>,
    /// `Some(prompt)` switches to the multi-agent formatter
    /// (`AnthropicMultiAgentFormatter`): agent turns collapse into one
    /// `<history>` user message while tool sequences stay intact.
    multi_agent_prompt: Option<String>,
}

impl AnthropicChatModel {
    /// Creates a model from a resolved auth mode + secret.
    pub fn new(
        model_name: impl Into<String>,
        auth_mode: AnthropicAuthMode,
        secret: impl Into<String>,
        base_url: Option<String>,
        transport: SharedTransport,
    ) -> Self {
        let model_name = model_name.into();
        let configured_base_url = base_url.clone();
        let descriptor = descriptor_for(
            Some("anthropic"),
            &model_name,
            configured_base_url.as_deref(),
        );
        let context_window_size = descriptor
            .as_ref()
            .map(|descriptor| descriptor.context_window)
            .unwrap_or(0);
        Self {
            model_name,
            auth_mode,
            secret: secret.into(),
            base_url: base_url
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            transport,
            default_options: GenerateOptions::default(),
            stream: true,
            cache_ttl: None,
            context_window_size,
            descriptor,
            server_tools: Vec::new(),
            multi_agent_prompt: None,
        }
    }

    /// Creates a model from an API key (the native Anthropic auth scheme).
    pub fn from_api_key(
        model_name: impl Into<String>,
        api_key: impl Into<String>,
        base_url: Option<String>,
        transport: SharedTransport,
    ) -> Self {
        Self::new(
            model_name,
            AnthropicAuthMode::ApiKey,
            api_key,
            base_url,
            transport,
        )
    }

    /// Sets the default options merged under every request.
    pub fn with_default_options(mut self, options: GenerateOptions) -> Self {
        self.default_options = options;
        self
    }

    /// Sets the default streaming mode (overridable per request).
    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    /// Sets the TTL applied to prompt-caching markers (e.g. `"1h"`).
    pub fn with_cache_ttl(mut self, ttl: impl Into<String>) -> Self {
        let ttl = ttl.into();
        self.cache_ttl = if ttl.trim().is_empty() {
            None
        } else {
            Some(ttl)
        };
        self
    }

    /// Sets the reported context window size in tokens.
    pub fn with_context_window_size(mut self, size: usize) -> Self {
        if size > 0 {
            self.context_window_size = size;
        }
        self
    }

    /// The resolved base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Declares Anthropic built-in server tools (web search, code execution, ...).
    ///
    /// Mirrors Java's `AnthropicChatModel.Builder#serverTools(...)`: the tools are
    /// merged into the request `tools` array ahead of the client tools.
    pub fn with_server_tools(mut self, server_tools: Vec<AnthropicServerTool>) -> Self {
        self.server_tools = server_tools;
        self
    }

    /// Switches the adapter to the multi-agent formatter, mirroring Java's
    /// `AnthropicChatModel.Builder#formatter(new AnthropicMultiAgentFormatter(...))`.
    ///
    /// `prompt == None` keeps the plain chat formatter.
    pub fn with_multi_agent_formatter(mut self, prompt: Option<String>) -> Self {
        self.multi_agent_prompt = prompt;
        self
    }

    /// Whether the multi-agent formatter is active.
    pub fn is_multi_agent(&self) -> bool {
        self.multi_agent_prompt.is_some()
    }

    /// The declared server tools.
    pub fn server_tools(&self) -> &[AnthropicServerTool] {
        &self.server_tools
    }

    /// The resolved messages endpoint URL.
    pub fn endpoint_url(&self) -> String {
        format!("{}{}", self.base_url, MESSAGES_ENDPOINT)
    }

    /// Builds the URL + body for a single request.
    ///
    /// Fails when the merged tool set is invalid (duplicate tool names across
    /// client tools and server tools), mirroring Java's fail-fast validation.
    pub fn build_http_request(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: &GenerateOptions,
        stream: bool,
    ) -> Result<HttpRequestSpec> {
        let effective = GenerateOptions::merge_options(options, &self.default_options);
        let fmt = ChatFormatOptions::from_options(&effective, self.cache_ttl.as_deref());
        let headers = extra_headers(&[&self.default_options, options]);
        let version = resolve_anthropic_version(&headers)?;
        let legacy_protocol = version.eq_ignore_ascii_case(LEGACY_ANTHROPIC_VERSION);
        let mut request = build_request_with_server_tools(
            &self.model_name,
            &messages,
            &tools,
            &self.server_tools,
            options,
            &self.default_options,
            &fmt,
            stream,
        )?;
        // Multi-agent formatter: runs of plain agent turns collapse into one
        // `<history>` user message while tool sequences keep their normal
        // conversion (Java `AnthropicMultiAgentFormatter`). The leading system
        // prompt stays in the top-level `system` field, so it is excluded here.
        // Message-level cache directives aligned with the formatted messages (#4555): the
        // multi-agent formatter merges runs into synthetic messages, so they carry no
        // per-message directives. Markers already placed on the system prompt / tools count
        // against Anthropic's four-marker budget.
        let directives = if let Some(prompt) = &self.multi_agent_prompt {
            let conversation = match messages.first() {
                Some(first) if first.role == agentscope_core::MsgRole::System => &messages[1..],
                _ => &messages[..],
            };
            request.messages = to_multi_agent_messages(conversation, prompt, &fmt);
            vec![None; request.messages.len()]
        } else {
            let system_text = extract_system_message(&messages);
            let conversation = match (messages.first(), system_text.as_ref()) {
                (Some(first), Some(_)) if first.role == agentscope_core::MsgRole::System => {
                    &messages[1..]
                }
                _ => &messages[..],
            };
            to_anthropic_messages_with_directives(conversation, &fmt).1
        };
        let reserved = reserved_cache_markers(&request);
        apply_cache_control(&mut request.messages, &directives, &fmt, reserved);

        let mut body = serde_json::to_value(&request).unwrap_or(serde_json::Value::Null);
        // The `2026-10-21` protocol drops the sampling knobs: the Messages API no
        // longer accepts them (Java `816f98ffe` #4504). Only the explicit legacy
        // version keeps sending them. An `additional_body_params` entry is applied
        // afterwards, i.e. an explicit raw wire override still wins.
        if !legacy_protocol {
            if let Some(object) = body.as_object_mut() {
                object.remove("temperature");
                object.remove("top_p");
                object.remove("top_k");
            }
        }
        apply_extra_body_params(&mut body, &[&self.default_options, options]);

        let mut spec = HttpRequestSpec::new(self.endpoint_url(), body)
            .streaming(stream)
            .provider("anthropic")
            .header("content-type", "application/json")
            .header(ANTHROPIC_VERSION_HEADER, version.as_str());
        spec = match self.auth_mode {
            AnthropicAuthMode::ApiKey => spec.header("x-api-key", self.secret.clone()),
            AnthropicAuthMode::AuthToken => {
                spec.header("authorization", format!("Bearer {}", self.secret))
            }
        };
        for (name, value) in headers {
            // Already applied above in its normalised (trimmed) form.
            if name.eq_ignore_ascii_case(ANTHROPIC_VERSION_HEADER) {
                continue;
            }
            spec = spec.header(name, value);
        }
        Ok(spec)
    }
}

/// Resolves the `anthropic-version` header from the layered option headers.
///
/// Later layers win (`options` overrides the model defaults) and the name is
/// matched case-insensitively. A blank value is rejected before any request is
/// sent, mirroring Java's fail-fast validation.
fn resolve_anthropic_version(headers: &[(String, String)]) -> Result<String> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(ANTHROPIC_VERSION_HEADER))
        .map(|(_, value)| value.trim());
    match value {
        Some("") => Err(Error::Model(
            "anthropic-version header must not be blank".to_string(),
        )),
        Some(value) => Ok(value.to_string()),
        None => Ok(ANTHROPIC_VERSION.to_string()),
    }
}

/// Builds a model error from an Anthropic error envelope.
///
/// Anthropic reports the trace id at the envelope top level (`request_id`) and
/// may add an `error.code`; `ModelError` has no dedicated request-id slot, so it
/// is folded into the message (Java `816f98ffe` #4504 surfaces both).
fn anthropic_error(
    message: String,
    kind: String,
    code: Option<String>,
    request_id: Option<&str>,
) -> Error {
    let message = match request_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("{message} (request_id={id})"),
        None => message,
    };
    crate::common::error::ModelError::from_parts("anthropic", 0, message, Some(kind), code)
        .to_core()
}

impl Model for AnthropicChatModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, Result<ChatResponse>> {
        let options = crate::common::clamp_max_tokens(options, self.max_output_tokens());
        let stream_enabled = options.stream.unwrap_or(self.stream);
        Box::pin(async_stream::stream! {
            let spec = match self.build_http_request(messages, tools, &options, stream_enabled) {
                Ok(spec) => spec,
                Err(e) => {
                    yield Err(e);
                    return;
                }
            };
            if stream_enabled {
                let mut frames = self.transport.post_json_stream(spec);
                let mut incrementer = AnthropicStreamIncrementer::new();
                while let Some(frame) = frames.next().await {
                    let value = match frame {
                        Ok(value) => value,
                        Err(e) => {
                            yield Err(e);
                            return;
                        }
                    };
                    let request_id = value
                        .get("request_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let code = value
                        .pointer("/error/code")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let event: AnthropicStreamEvent = match serde_json::from_value(value) {
                        Ok(event) => event,
                        Err(e) => {
                            yield Err(Error::from(e));
                            return;
                        }
                    };
                    if let Some(error) = &event.error {
                        yield Err(anthropic_error(
                            error.message.clone(),
                            error.kind.clone(),
                            code,
                            request_id.as_deref(),
                        ));
                        return;
                    }
                    if let Some(chunk) = incrementer.accumulate(&event) {
                        yield Ok(chunk);
                    }
                }
                if let Some(tail) = incrementer.into_final() {
                    yield Ok(tail);
                }
            } else {
                match self.transport.post_json(spec).await {
                    Ok(value) => {
                        let request_id = value
                            .get("request_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let code = value
                            .pointer("/error/code")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        match serde_json::from_value::<AnthropicMessageResponse>(value) {
                            Ok(response) => {
                                if let Some(error) = &response.error {
                                    yield Err(anthropic_error(
                                        error.message.clone(),
                                        error.kind.clone(),
                                        code,
                                        request_id.as_deref(),
                                    ));
                                } else {
                                    yield Ok(parse_message(&response));
                                }
                            }
                            Err(e) => yield Err(Error::from(e)),
                        }
                    }
                    Err(e) => yield Err(e),
                }
            }
        })
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    /// Anthropic loads deferred definitions through `tool_search` and returns
    /// matches as `tool_reference` blocks, i.e. `ToolSearchMode::Deferred`
    /// (Java: `AnthropicChatModel#getToolSearchMode`).
    fn tool_search_mode(&self) -> agentscope_core::ToolSearchMode {
        agentscope_core::ToolSearchMode::Deferred
    }

    fn supports_native_structured_output(&self) -> bool {
        false
    }

    fn context_window_size(&self) -> usize {
        self.context_window_size
    }

    fn max_output_tokens(&self) -> usize {
        self.descriptor
            .as_ref()
            .map(|descriptor| descriptor.max_output)
            .unwrap_or(0)
    }

    fn descriptor(&self) -> Option<&ModelDescriptor> {
        self.descriptor.as_deref()
    }
}

/// A transport factory so callers can construct models without referencing
/// `reqwest` directly.
pub fn default_transport() -> SharedTransport {
    Arc::new(crate::common::ReqwestTransport::new())
}

/// Counts cache markers already placed outside the message list (the system prompt and tool
/// declarations), so automatic message placement respects Anthropic's four-marker budget.
fn reserved_cache_markers(request: &AnthropicRequest) -> usize {
    let system = match &request.system {
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .iter()
            .filter(|block| block.cache_control.is_some())
            .count(),
        _ => 0,
    };
    let tools = request
        .tools
        .as_ref()
        .map(|tools| {
            tools
                .iter()
                .filter(|entry| match entry {
                    AnthropicToolEntry::Client(tool) => tool.cache_control.is_some(),
                    AnthropicToolEntry::Server(_) => false,
                })
                .count()
        })
        .unwrap_or(0);
    system + tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::MemoryTransport;
    use agentscope_core::{ContentBlock, JsonMap, ToolChoice};

    fn model_with(transport: MemoryTransport, name: &str) -> AnthropicChatModel {
        AnthropicChatModel::from_api_key(name, "sk-ant-test", None, Arc::new(transport))
    }

    async fn collect(
        model: &AnthropicChatModel,
        options: GenerateOptions,
    ) -> Vec<Result<ChatResponse>> {
        model
            .stream(vec![Msg::user("hi")], Vec::new(), options)
            .collect()
            .await
    }

    #[tokio::test]
    async fn non_streaming_request_targets_messages_endpoint() {
        let transport = MemoryTransport::with_response(serde_json::json!({
            "id": "msg_1",
            "content": [{ "type": "text", "text": "Hi there" }],
            "usage": { "input_tokens": 4, "output_tokens": 7 },
            "stop_reason": "end_turn"
        }));
        let model = model_with(transport.clone(), "claude-sonnet-4-5-20250929");
        let out = collect(
            &model,
            GenerateOptions {
                stream: Some(false),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(out.len(), 1);
        let response = out[0].as_ref().unwrap();
        assert!(matches!(&response.content[0], ContentBlock::Text(t) if t.text == "Hi there"));
        assert_eq!(response.usage.output_tokens, 7);
        assert_eq!(response.finish_reason.as_deref(), Some("end_turn"));

        let spec = transport.last_request().unwrap();
        assert_eq!(spec.url, "https://api.anthropic.com/v1/messages");
        assert!(!spec.stream);
        assert_eq!(
            spec.body["model"],
            serde_json::json!("claude-sonnet-4-5-20250929")
        );
        assert_eq!(spec.body["max_tokens"], serde_json::json!(4096));
        assert!(spec
            .headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "sk-ant-test"));
        assert!(spec
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("anthropic-version") && v == "2026-10-21"));
    }

    #[tokio::test]
    async fn bearer_token_uses_authorization_header() {
        let transport =
            MemoryTransport::with_response(serde_json::json!({ "id": "m", "content": [] }));
        let model = AnthropicChatModel::new(
            "claude",
            AnthropicAuthMode::AuthToken,
            "tok-123",
            Some("https://gateway.test".into()),
            Arc::new(transport.clone()),
        );
        let _ = collect(
            &model,
            GenerateOptions {
                stream: Some(false),
                ..Default::default()
            },
        )
        .await;

        let spec = transport.last_request().unwrap();
        assert_eq!(spec.url, "https://gateway.test/v1/messages");
        assert!(spec
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer tok-123"));
        assert!(!spec.headers.iter().any(|(k, _)| k == "x-api-key"));
    }

    #[tokio::test]
    async fn streaming_yields_incremental_chunks_then_finalizes_usage() {
        let transport = MemoryTransport::with_stream(vec![
            serde_json::json!({
                "type": "message_start",
                "message": { "id": "msg_2", "usage": { "input_tokens": 3, "cache_read_input_tokens": 1 } }
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "Hel" }
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "lo" }
            }),
            serde_json::json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": { "output_tokens": 5 }
            }),
        ]);
        let model = model_with(transport.clone(), "claude");
        let out = collect(&model, GenerateOptions::default()).await;

        assert_eq!(out.len(), 3);
        assert!(
            matches!(&out[0].as_ref().unwrap().content[0], ContentBlock::Text(t) if t.text == "Hel")
        );
        assert!(
            matches!(&out[1].as_ref().unwrap().content[0], ContentBlock::Text(t) if t.text == "lo")
        );
        let tail = out[2].as_ref().unwrap();
        assert_eq!(tail.usage.output_tokens, 5);
        assert_eq!(tail.usage.input_tokens, 4);
        assert_eq!(tail.finish_reason.as_deref(), Some("end_turn"));
        assert!(transport.last_request().unwrap().stream);
    }

    #[tokio::test]
    async fn error_payload_surfaces_as_model_error() {
        let transport = MemoryTransport::with_response(serde_json::json!({
            "type": "error",
            "error": {
                "type": "authentication_error",
                "message": "bad key",
                "code": "invalid_api_key"
            },
            "request_id": "req_123"
        }));
        let model = model_with(transport, "claude");
        let out = collect(
            &model,
            GenerateOptions {
                stream: Some(false),
                ..Default::default()
            },
        )
        .await;
        let err = out[0].as_ref().unwrap_err().to_string();
        assert!(
            err.contains("authentication_error"),
            "unexpected error: {err}"
        );
        assert!(err.contains("bad key"), "unexpected error: {err}");
        assert!(
            err.contains("code=invalid_api_key"),
            "unexpected error: {err}"
        );
        assert!(
            err.contains("request_id=req_123"),
            "unexpected error: {err}"
        );
    }

    fn anthropic_version_headers(spec: &HttpRequestSpec) -> Vec<&str> {
        spec.headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(ANTHROPIC_VERSION_HEADER))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    #[test]
    fn new_protocol_defaults_to_2026_10_21_and_drops_sampling() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        );
        let options = GenerateOptions {
            temperature: Some(0.3),
            top_p: Some(0.9),
            top_k: Some(5),
            ..Default::default()
        };
        let spec = model
            .build_http_request(vec![Msg::user("hi")], Vec::new(), &options, false)
            .unwrap();
        assert_eq!(anthropic_version_headers(&spec), vec!["2026-10-21"]);
        assert!(spec.body.get("temperature").is_none());
        assert!(spec.body.get("top_p").is_none());
        assert!(spec.body.get("top_k").is_none());
    }

    #[test]
    fn legacy_version_is_opt_in_and_keeps_sampling() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        );
        let options = GenerateOptions {
            temperature: Some(0.3),
            top_p: Some(0.9),
            top_k: Some(5),
            additional_headers: [("anthropic-version".to_string(), "2023-06-01".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let spec = model
            .build_http_request(vec![Msg::user("hi")], Vec::new(), &options, false)
            .unwrap();
        assert_eq!(anthropic_version_headers(&spec), vec!["2023-06-01"]);
        assert_eq!(spec.body["temperature"], serde_json::json!(0.3));
        assert_eq!(spec.body["top_p"], serde_json::json!(0.9));
        assert_eq!(spec.body["top_k"], serde_json::json!(5));
    }

    #[test]
    fn version_header_override_is_case_insensitive_and_not_duplicated() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        );
        let options = GenerateOptions {
            additional_headers: [("Anthropic-Version".to_string(), "2023-06-01".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let spec = model
            .build_http_request(vec![Msg::user("hi")], Vec::new(), &options, false)
            .unwrap();
        assert_eq!(anthropic_version_headers(&spec), vec!["2023-06-01"]);
    }

    #[test]
    fn blank_version_header_is_rejected_before_sending() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        );
        let options = GenerateOptions {
            additional_headers: [("anthropic-version".to_string(), "   ".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let err = model
            .build_http_request(vec![Msg::user("hi")], Vec::new(), &options, false)
            .unwrap_err();
        assert!(
            err.to_string().contains("anthropic-version"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn tool_and_thinking_branches_reach_the_body() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        );
        let options = GenerateOptions {
            tool_choice: Some(ToolChoice::Required),
            thinking_budget: Some(2048),
            ..Default::default()
        };
        let tools = vec![ToolSchema::new("f", "desc").parameters(
            serde_json::json!({"type": "object"})
                .as_object()
                .unwrap()
                .clone(),
        )];
        let spec = model
            .build_http_request(vec![Msg::user("hi")], tools, &options, true)
            .unwrap();
        assert_eq!(spec.body["thinking"]["type"], serde_json::json!("enabled"));
        assert_eq!(
            spec.body["thinking"]["budget_tokens"],
            serde_json::json!(2048)
        );
        assert_eq!(spec.body["tool_choice"]["type"], serde_json::json!("any"));
        assert_eq!(spec.body["tools"][0]["name"], serde_json::json!("f"));
        assert_eq!(
            spec.body["tools"][0]["input_schema"]["type"],
            serde_json::json!("object")
        );
        let _ = JsonMap::new();
    }

    #[test]
    fn multi_agent_formatter_merges_agent_turns_into_history() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_multi_agent_formatter(Some("HISTORY PROMPT".to_string()));
        assert!(model.is_multi_agent());
        let messages = vec![
            Msg::system("be brief"),
            Msg::builder().name("alice").text_content("hello").build(),
            Msg::builder().name("bob").text_content("hi there").build(),
        ];
        let spec = model
            .build_http_request(messages, Vec::new(), &GenerateOptions::default(), false)
            .unwrap();

        // The system prompt still goes through the top-level field (plain string
        // form without cache markers), never a wire message.
        assert_eq!(spec.body["system"], serde_json::json!("be brief"));
        let messages = spec.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "agent turns must collapse: {messages:?}");
        let text = messages[0]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("HISTORY PROMPT<history>"), "{text}");
        assert!(text.contains("alice: hello"), "{text}");
        assert!(text.contains("bob: hi there"), "{text}");
        assert!(text.ends_with("</history>"), "{text}");
    }

    #[test]
    fn cache_control_marks_system_and_last_message_and_ttl_is_applied() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_cache_ttl("1h");
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let messages = vec![Msg::system("be brief"), Msg::user("hi")];
        let spec = model
            .build_http_request(messages, Vec::new(), &options, false)
            .unwrap();
        assert_eq!(
            spec.body["system"][0]["cache_control"]["ttl"],
            serde_json::json!("1h")
        );
        assert_eq!(
            spec.body["messages"][0]["content"][0]["cache_control"]["type"],
            serde_json::json!("ephemeral")
        );
    }

    #[test]
    fn capabilities_are_reported() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_context_window_size(200_000);
        assert_eq!(model.model_name(), "claude");
        assert_eq!(model.context_window_size(), 200_000);
        assert!(!model.supports_native_structured_output());
        assert_eq!(model.base_url(), "https://api.anthropic.com");
    }

    #[test]
    fn server_tools_are_merged_into_the_request_body() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_server_tools(vec![AnthropicServerTool::web_search(
            Some(3),
            Some(vec!["docs.anthropic.com".to_string()]),
            None,
        )]);
        assert_eq!(model.server_tools().len(), 1);

        let spec = model
            .build_http_request(
                vec![Msg::user("hi")],
                Vec::new(),
                &GenerateOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            spec.body["tools"][0]["type"],
            serde_json::json!("web_search_20250305")
        );
        assert_eq!(spec.body["tools"][0]["max_uses"], serde_json::json!(3));
    }

    #[test]
    fn duplicate_server_and_client_tool_names_fail_fast() {
        let model = AnthropicChatModel::from_api_key(
            "claude",
            "sk",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_server_tools(vec![AnthropicServerTool::web_search(None, None, None)]);
        let tools = vec![ToolSchema::new("web_search", "conflict")];
        let err = model
            .build_http_request(
                vec![Msg::user("hi")],
                tools,
                &GenerateOptions::default(),
                false,
            )
            .unwrap_err();
        assert!(err.to_string().contains("duplicate tool name"), "{err}");
    }
}
