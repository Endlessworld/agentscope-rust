//! The Gemini Interactions [`Model`] implementation.
//!
//! Mirrors `GeminiInteractionsChatModel`: a stateless adapter for the Gemini
//! Interactions API (`POST {base_url}/v1/interactions`) that hardcodes
//! `store=false` and `automatic_continuation=false`, sending the full formatted
//! history on every request. Java drives the `google-genai` SDK; Rust speaks the
//! REST wire protocol through an injected [`HttpTransport`] (as with the rest of
//! this crate), so the adapter is fully offline-testable.

use std::sync::Arc;
use std::time::Instant;

use futures::stream::BoxStream;
use futures::StreamExt;

use agentscope_core::model::catalog::{descriptor_for, ModelDescriptor};
use agentscope_core::model::context_windows::resolve_context_window;
use agentscope_core::{ChatResponse, Error, GenerateOptions, Model, Msg, Result, ToolSchema};
use serde_json::Value;

use crate::common::{HttpRequestSpec, SharedTransport};
use crate::gemini_interactions::constants::{
    interactions_url, API_KEY_HEADER, DEFAULT_BASE_URL, PROVIDER_ID,
};
use crate::gemini_interactions::errors;
use crate::gemini_interactions::mapper::{map_request, wrap_stateless_request};
use crate::gemini_interactions::parser::{self, EMPTY_INTERACTION};
use crate::gemini_interactions::streaming::InteractionsStreamingAssembler;

/// A chat model backed by the stateless Gemini Interactions API.
pub struct GeminiInteractionsChatModel {
    model_name: String,
    api_key: String,
    base_url: String,
    transport: SharedTransport,
    default_options: GenerateOptions,
    stream: bool,
    context_window_size: usize,
    descriptor: Option<Arc<ModelDescriptor>>,
    /// `Some(prompt)` switches to the multi-agent formatter
    /// (`InteractionsMultiAgentFormatter`).
    multi_agent_prompt: Option<String>,
}

impl GeminiInteractionsChatModel {
    /// Creates a model with the given name, API key and optional base URL.
    pub fn new(
        model_name: impl Into<String>,
        api_key: impl Into<String>,
        base_url: Option<String>,
        transport: SharedTransport,
    ) -> Self {
        let model_name = model_name.into();
        let configured_base_url = base_url.clone();
        let base_url = configured_base_url
            .clone()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let descriptor =
            descriptor_for(Some("gemini"), &model_name, configured_base_url.as_deref());
        let context_window_size = descriptor
            .as_ref()
            .map(|descriptor| descriptor.context_window)
            .unwrap_or_else(|| resolve_context_window(&model_name));
        Self {
            model_name,
            api_key: api_key.into(),
            base_url,
            transport,
            default_options: GenerateOptions::default(),
            stream: true,
            context_window_size,
            descriptor,
            multi_agent_prompt: None,
        }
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

    /// Sets the reported context window size in tokens.
    pub fn with_context_window_size(mut self, size: usize) -> Self {
        if size > 0 {
            self.context_window_size = size;
        }
        self
    }

    /// Switches the adapter to the multi-agent formatter (`prompt == None` keeps
    /// the plain chat formatter).
    pub fn with_multi_agent_formatter(mut self, prompt: Option<String>) -> Self {
        self.multi_agent_prompt = prompt;
        self
    }

    /// Whether the multi-agent formatter is active.
    pub fn is_multi_agent(&self) -> bool {
        self.multi_agent_prompt.is_some()
    }

    /// The resolved base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Whether streaming is the default for this model.
    pub fn stream_enabled(&self) -> bool {
        self.stream
    }

    /// The default options merged under every request.
    pub fn default_options(&self) -> &GenerateOptions {
        &self.default_options
    }

    /// Builds the URL + stateless envelope body for a single request.
    ///
    /// `options` take precedence over the model's `default_options`. Validation
    /// failures (unsupported stateful fields, blank model, ...) come back as
    /// [`Error::Model`].
    pub fn build_http_request(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: &GenerateOptions,
        stream: bool,
    ) -> Result<HttpRequestSpec> {
        let merged = GenerateOptions::merge_options(options, &self.default_options);
        let body = map_request(
            &messages,
            &tools,
            &merged,
            &self.model_name,
            &self.api_key,
            &self.base_url,
            self.stream,
            self.multi_agent_prompt.as_deref(),
        )?;
        Ok(HttpRequestSpec::new(
            interactions_url(&self.base_url),
            wrap_stateless_request(body),
        )
        .streaming(stream)
        .provider(PROVIDER_ID)
        .header("content-type", "application/json")
        .header(API_KEY_HEADER, self.api_key.clone()))
    }
}

/// Unwraps the `interaction` payload of a non-streaming `CreateInteractionResponse`.
fn unwrap_interaction(value: &Value) -> Result<Value> {
    let Some(object) = value.as_object() else {
        return Ok(value.clone());
    };
    if let Some(interaction) = object.get("interaction") {
        return if interaction.is_object() {
            Ok(interaction.clone())
        } else {
            Err(Error::Model(EMPTY_INTERACTION.to_string()))
        };
    }
    if let Some(error) = object.get("error").filter(|error| error.is_object()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Gemini Interactions request failed");
        let code = error.get("code").and_then(Value::as_str);
        return Err(errors::http_error(0, message, code, false));
    }
    Ok(value.clone())
}

impl Model for GeminiInteractionsChatModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, Result<ChatResponse>> {
        let options = crate::common::clamp_max_tokens(options, self.max_output_tokens());
        let effective = GenerateOptions::merge_options(&options, &self.default_options);
        let stream_enabled = effective.stream.unwrap_or(self.stream);
        let effective_model = effective
            .model_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&self.model_name)
            .to_string();
        Box::pin(async_stream::stream! {
            let spec = match self.build_http_request(messages, tools, &options, stream_enabled) {
                Ok(spec) => spec,
                Err(e) => {
                    yield Err(e);
                    return;
                }
            };
            let start_time = Some(Instant::now());
            if stream_enabled {
                let mut frames = self.transport.post_json_stream(spec);
                let mut assembler = InteractionsStreamingAssembler::new();
                while let Some(frame) = frames.next().await {
                    let value = match frame {
                        Ok(value) => value,
                        Err(e) => {
                            yield Err(e);
                            return;
                        }
                    };
                    for result in assembler.handle_event(&value, start_time, &effective_model) {
                        match result {
                            Ok(chunk) => yield Ok(chunk),
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                }
                if let Some(result) = assembler.finish() {
                    yield result;
                }
            } else {
                match self.transport.post_json(spec).await {
                    Ok(value) => match unwrap_interaction(&value)
                        .and_then(|interaction| parser::parse(&interaction, start_time, &effective_model))
                    {
                        Ok(response) => yield Ok(response),
                        Err(e) => yield Err(e),
                    },
                    Err(e) => yield Err(e),
                }
            }
        })
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn supports_native_structured_output(&self) -> bool {
        true
    }

    fn supports_native_structured_output_with_tools(&self) -> bool {
        true
    }

    fn supports_tool_choice_specific(&self) -> bool {
        true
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::MemoryTransport;
    use crate::gemini_interactions::constants::METADATA_INTERACTION_ID;
    use agentscope_core::ContentBlock;
    use serde_json::json;

    fn model_with(transport: MemoryTransport, name: &str) -> GeminiInteractionsChatModel {
        GeminiInteractionsChatModel::new(name, "gm-test", None, Arc::new(transport))
    }

    async fn collect(
        model: &GeminiInteractionsChatModel,
        options: GenerateOptions,
    ) -> Vec<Result<ChatResponse>> {
        model
            .stream(vec![Msg::user("hi")], Vec::new(), options)
            .collect()
            .await
    }

    #[tokio::test]
    async fn non_streaming_request_targets_the_stateless_interactions_endpoint() {
        let transport = MemoryTransport::with_response(json!({
            "interaction": {
                "id": "ix_u1",
                "status": "completed",
                "steps": [{"type": "model_output", "content": [{"type": "text", "text": "ok"}]}]
            }
        }));
        let model = model_with(transport.clone(), "gemini-2.5-flash");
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
        assert!(matches!(&response.content[0], ContentBlock::Text(t) if t.text == "ok"));
        assert_eq!(response.id, "ix_u1");
        assert_eq!(response.finish_reason.as_deref(), Some("completed"));

        let spec = transport.last_request().unwrap();
        assert_eq!(
            spec.url,
            "https://generativelanguage.googleapis.com/v1/interactions"
        );
        assert!(!spec.stream);
        assert_eq!(spec.body["automatic_continuation"], json!(false));
        assert_eq!(spec.body["body"]["store"], json!(false));
        assert_eq!(spec.body["body"]["stream"], json!(false));
        assert_eq!(spec.body["body"]["model"], json!("gemini-2.5-flash"));
        assert_eq!(spec.body["body"]["input"][0]["type"], json!("user_input"));
        assert!(spec
            .headers
            .iter()
            .any(|(name, value)| name == "x-goog-api-key" && value == "gm-test"));
    }

    #[tokio::test]
    async fn streaming_assembles_chunks_and_terminal_usage() {
        let transport = MemoryTransport::with_stream(vec![
            json!({"event_type": "interaction.created", "interaction": {"id": "ix_s1", "status": "in_progress"}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "streamed"}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "interaction.completed", "interaction": {"id": "ix_s1", "status": "completed",
                "usage": {"total_input_tokens": 10, "total_output_tokens": 4, "total_tokens": 14}}}),
        ]);
        let model = model_with(transport.clone(), "gemini-2.5-flash");
        let out = collect(&model, GenerateOptions::default()).await;

        assert_eq!(out.len(), 2);
        assert!(matches!(
            &out[0].as_ref().unwrap().content[0],
            ContentBlock::Text(t) if t.text == "streamed"
        ));
        let terminal = out[1].as_ref().unwrap();
        assert_eq!(terminal.finish_reason.as_deref(), Some("completed"));
        assert_eq!(terminal.usage.input_tokens, 10);
        assert_eq!(terminal.usage.output_tokens, 4);
        assert_eq!(terminal.metadata[METADATA_INTERACTION_ID], json!("ix_s1"));

        let spec = transport.last_request().unwrap();
        assert!(spec.stream);
        assert_eq!(spec.body["body"]["stream"], json!(true));
    }

    #[tokio::test]
    async fn failed_interaction_surfaces_as_model_error() {
        let transport = MemoryTransport::with_response(json!({
            "interaction": {"status": "failed", "errors": [{"code": "safety_block", "message": "Blocked"}]}
        }));
        let model = model_with(transport, "gemini-2.5-flash");
        let out = collect(
            &model,
            GenerateOptions {
                stream: Some(false),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(out.len(), 1);
        let err = out[0].as_ref().unwrap_err().to_string();
        assert!(err.contains("safety_block"), "unexpected error: {err}");
        assert!(err.contains("Blocked"), "unexpected error: {err}");
    }

    #[test]
    fn base_url_override_and_full_endpoint_are_respected() {
        let transport = MemoryTransport::default();
        let messages = vec![Msg::user("hi")];
        let proxy = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            Some("https://proxy.test".into()),
            Arc::new(transport.clone()),
        );
        assert_eq!(proxy.base_url(), "https://proxy.test");
        let spec = proxy
            .build_http_request(
                messages.clone(),
                Vec::new(),
                &GenerateOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(spec.url, "https://proxy.test/v1/interactions");

        let full = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            Some("https://proxy.test/v1/interactions".into()),
            Arc::new(transport),
        );
        let spec = full
            .build_http_request(messages, Vec::new(), &GenerateOptions::default(), false)
            .unwrap();
        assert_eq!(spec.url, "https://proxy.test/v1/interactions");
    }

    #[test]
    fn default_options_are_merged_under_request_options() {
        let model = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_default_options(GenerateOptions::builder().temperature(0.1).build());
        let spec = model
            .build_http_request(
                vec![Msg::user("hi")],
                Vec::new(),
                &GenerateOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            spec.body["body"]["generation_config"]["temperature"],
            json!(0.1)
        );

        let overridden = model
            .build_http_request(
                vec![Msg::user("hi")],
                Vec::new(),
                &GenerateOptions {
                    temperature: Some(0.9),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(
            overridden.body["body"]["generation_config"]["temperature"],
            json!(0.9)
        );
        assert_eq!(model.default_options().temperature, Some(0.1));
    }

    #[tokio::test]
    async fn unsupported_options_fail_before_any_transport_call() {
        let transport =
            MemoryTransport::with_response(json!({"interaction": {"status": "completed"}}));
        let model = model_with(transport.clone(), "gemini-2.5-flash");
        let out = collect(
            &model,
            GenerateOptions {
                stream: Some(false),
                top_k: Some(5),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(out.len(), 1);
        let err = out[0].as_ref().unwrap_err().to_string();
        assert!(err.contains("topK"), "unexpected error: {err}");
        assert!(transport.last_request().is_none());
    }

    #[test]
    fn capability_flags_and_reported_window() {
        let model = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            None,
            Arc::new(MemoryTransport::default()),
        )
        .with_context_window_size(4096);
        assert_eq!(model.model_name(), "gemini-2.5-flash");
        assert!(model.supports_native_structured_output());
        assert!(model.supports_native_structured_output_with_tools());
        assert!(model.supports_tool_choice_specific());
        assert_eq!(model.context_window_size(), 4096);
        assert!(model.stream_enabled());
        assert!(!model.is_multi_agent());
    }

    #[tokio::test]
    async fn multi_agent_formatter_is_selected_by_with_multi_agent_formatter() {
        let transport = MemoryTransport::with_response(json!({
            "interaction": {"status": "completed", "steps": [{"type": "model_output", "content": [{"type": "text", "text": "fine"}]}]}
        }));
        let model = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            None,
            Arc::new(transport.clone()),
        )
        .with_multi_agent_formatter(Some(
            crate::gemini_interactions::mapper::DEFAULT_CONVERSATION_HISTORY_PROMPT.to_string(),
        ));
        assert!(model.is_multi_agent());
        let spec = model
            .build_http_request(
                vec![Msg::user("hi")],
                Vec::new(),
                &GenerateOptions::default(),
                false,
            )
            .unwrap();
        let text = spec.body["body"]["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            text.contains("<history>"),
            "unexpected history text: {text}"
        );
    }

    #[test]
    fn blank_base_url_falls_back_to_the_default_endpoint() {
        let model = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            Some("   ".into()),
            Arc::new(MemoryTransport::default()),
        );
        assert_eq!(model.base_url(), DEFAULT_BASE_URL);
        assert!(model.context_window_size() > 0);
    }
}
