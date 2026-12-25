//! OpenAI-compatible chat model implemented on top of the open-source
//! `async-openai` crate (v0.41, remote crates.io dependency).
//!
//! This is the first **real** provider: `Model::stream` calls
//! `chat().create_stream()` and maps the SSE `delta` chunks into
//! [`agentscope_core::model::ChatResponse`]/[`ContentBlock`]. Because `async-openai`
//! speaks the OpenAI protocol, this single provider also serves any
//! OpenAI-compatible gateway (DeepSeek/Kimi/GLM/Ollama/... ) by overriding the
//! base URL and API key.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Arc;

use serde::Deserialize;

use async_openai::config::{Config as _, OpenAIConfig};
use async_openai::error::OpenAIError;
use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls, ChatCompletionNamedToolChoice,
    ChatCompletionRequestAssistantMessage, ChatCompletionRequestAssistantMessageContent,
    ChatCompletionRequestMessage, ChatCompletionRequestMessageContentPartAudio,
    ChatCompletionRequestMessageContentPartImage, ChatCompletionRequestMessageContentPartText,
    ChatCompletionRequestSystemMessage, ChatCompletionRequestSystemMessageContent,
    ChatCompletionRequestToolMessage, ChatCompletionRequestToolMessageContent,
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
    ChatCompletionRequestUserMessageContentPart, ChatCompletionStreamOptions, ChatCompletionTool,
    ChatCompletionToolChoiceOption, ChatCompletionTools, CompletionUsage,
    CreateChatCompletionRequest, FunctionCall, FunctionName, FunctionObject, ImageDetail, ImageUrl,
    InputAudio, InputAudioFormat, ReasoningEffort, ResponseFormat as OaiResponseFormat,
    ResponseFormatJsonSchema, ToolChoiceOptions,
};
use async_openai::Client;
use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt};

use agentscope_core::error::{Error, Result};
use agentscope_core::formatter::{
    convert_tool_result_to_string, extract_text_content, ResponseFormat,
};
use agentscope_core::message::{
    ChatUsage, ContentBlock, ImageDetail as BlockImageDetail, JsonMap, Msg, MsgRole, Source,
    TextBlock, ThinkingBlock, ToolUseBlock,
};
use agentscope_core::model::catalog::{descriptor_for, ModelDescriptor};
use agentscope_core::model::context_windows::resolve_context_window;
use agentscope_core::model::generate_options::GenerateOptions;
use agentscope_core::model::model::{Model, ModelCapabilities};
use agentscope_core::model::provider::{
    ModelCreationContext, ModelProvider, ModelRegistry, DEFAULT_PROVIDER_ID,
};
use agentscope_core::model::tool_choice::ToolChoice;
use agentscope_core::model::tool_schema::ToolSchema;

use crate::common::error::{ErrorKind, ModelError};
use crate::common::{diagnostics, resolve_capabilities_with, usage, ModelMap};

pub mod compat;
pub mod openrouter;
pub mod reasoning_replay;
pub mod schema_flatten;
pub mod siliconflow;
pub mod volcengine;
pub mod xai;

pub use openrouter::OpenRouterProvider;
pub use siliconflow::SiliconFlowProvider;
pub use volcengine::VolcengineProvider;
pub use xai::XAiProvider;

/// Connection-establishment timeout for the underlying HTTP client.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Idle timeout for streaming responses: if no bytes arrive for this long the
/// connection is treated as dead (e.g. the Wi-Fi dropped) so the call errors
/// out and is retried instead of hanging the agent forever.
///
/// Five minutes on purpose: a reasoning model can stay silent for a long time before its first
/// token, and aborting it early only buys a retry (and a 499 in front of a gateway).
const STREAM_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// TCP keepalive probe interval, so half-open connections are detected.
const TCP_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(30);

/// Builds the HTTP client used for all chat completions.
///
/// A stalled network (or a dropped Wi-Fi link) otherwise leaves the SSE stream
/// pending indefinitely, which freezes the agent and its ACP UI. The connect /
/// read timeouts turn such a stall into a retryable transport error.
fn build_http_client() -> reqwest::Client {
    agentscope_core::tls::ensure_crypto_provider();
    agentscope_core::tls::apply_tls_defaults(reqwest::Client::builder())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(STREAM_READ_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// An OpenAI-compatible chat model backed by `async-openai`.
pub struct OpenAiChatModel {
    client: Client<OpenAIConfig>,
    model_name: String,
    capabilities: ModelCapabilities,
    descriptor: Option<Arc<ModelDescriptor>>,
    /// Whether historical assistant `ThinkingBlock`s must be replayed as the
    /// `reasoning_content` request field. DeepSeek requires this whenever the
    /// request carries tools, or the API returns HTTP 400.
    reasoning_passback: bool,
    /// Model-level default for the JSON-schema `strict` flag, applied only when the
    /// request-level schema leaves `strict` unset. Mirrors Java `strictJsonSchema`.
    strict_json_schema: Option<bool>,
    /// Whether a request-level `ToolChoice::Specific` is honoured. Java enables it
    /// only on the official endpoint (`OpenAIModelProvider#create`); many
    /// OpenAI-compatible gateways accept the field but ignore the forced name.
    supports_tool_choice_specific: bool,
    /// Creation-time options, merged *under* every per-call request.
    ///
    /// Mirrors Java `OpenAIChatModel`: the builder options are merged into the
    /// effective options (`mergeOptions(options, configuredOptions)`), so a
    /// configured `temperature` / `maxTokens` / `responseFormat` /
    /// `additionalBodyParams` / thinking knob reaches the wire even when the
    /// call site only passes the per-request options.
    default_options: GenerateOptions,
}

impl OpenAiChatModel {
    /// Environment variable consulted when no explicit base URL is supplied.
    pub const BASE_URL_ENV: &'static str = "OPENAI_BASE_URL";

    /// Whether the given model id requires `reasoning_content` passback.
    ///
    /// DeepSeek (and its OpenAI-compatible endpoints) hard-require the field to
    /// be echoed back on historical turns when tools are in play. Other
    /// providers ignore it, so this is only enabled for DeepSeek by default.
    pub fn requires_reasoning_passback(model_name: &str) -> bool {
        model_name.to_ascii_lowercase().contains("deepseek")
    }

    /// Overrides the automatic `reasoning_content` passback detection.
    pub fn with_reasoning_passback(mut self, enabled: bool) -> Self {
        self.reasoning_passback = enabled;
        self
    }

    /// Sets the model-level default `strict` flag for JSON-schema structured output.
    /// Only applied when the request-level schema does not specify `strict`.
    pub fn strict_json_schema(mut self, strict: bool) -> Self {
        self.strict_json_schema = Some(strict);
        self
    }

    /// Creates a model from an explicit model id, api key and base URL.
    pub fn new(
        model_name: impl Into<String>,
        api_key: Option<String>,
        base_url: Option<String>,
    ) -> Result<Self> {
        let model_name = model_name.into();
        let base_url_for_catalog = base_url.clone();
        let mut cfg = OpenAIConfig::new();
        if let Some(key) = api_key {
            cfg = cfg.with_api_key(key);
        }
        if let Some(base) = base_url {
            cfg = cfg.with_api_base(base);
        }
        let client = Client::with_config(cfg).with_http_client(build_http_client());
        let descriptor = descriptor_for(None, &model_name, base_url_for_catalog.as_deref());
        let (capabilities, supports_tool_choice_specific) = resolve_model_capabilities(
            &HashMap::new(),
            base_url_for_catalog.as_deref().unwrap_or(OFFICIAL_BASE_URL),
            &model_name,
            descriptor.as_deref(),
        );
        let reasoning_passback = descriptor
            .as_ref()
            .is_some_and(|descriptor| descriptor.interleaved_field.is_some())
            || Self::requires_reasoning_passback(&model_name);
        Ok(Self {
            client,
            capabilities,
            descriptor,
            reasoning_passback,
            strict_json_schema: None,
            supports_tool_choice_specific,
            default_options: GenerateOptions::default(),
            model_name,
        })
    }

    /// Creates a model from a [`ModelCreationContext`].
    pub fn from_context(ctx: &ModelCreationContext) -> Result<Self> {
        let model_name = if ctx.model.is_empty() {
            ctx.options
                .model_name
                .clone()
                .unwrap_or_else(|| "gpt-4o".to_string())
        } else {
            ctx.model.clone()
        };

        let mut cfg = OpenAIConfig::new();
        if let Some(key) = &ctx.api_key {
            cfg = cfg.with_api_key(key);
        }
        // Explicit context value, else `OPENAI_BASE_URL`, else the SDK default.
        let base_url = crate::common::resolve_base_url(
            ctx.base_url.clone(),
            Self::BASE_URL_ENV,
            "https://api.openai.com/v1",
        );
        let base_url_for_catalog = base_url.clone();
        cfg = cfg.with_api_base(base_url);
        // Merge per-request additional headers into the client config.
        for (k, v) in &ctx.options.additional_headers {
            let name = reqwest::header::HeaderName::from_str(k)
                .map_err(|e| Error::Model(format!("invalid header name '{k}': {e}")))?;
            cfg = cfg
                .with_header(name.clone(), v.as_str())
                .map_err(|e| Error::Model(format!("failed to set header '{k}': {e}")))?;
        }
        let client = Client::with_config(cfg).with_http_client(build_http_client());
        let descriptor = ctx.catalog.clone().or_else(|| {
            descriptor_for(
                Some(&ctx.provider_id),
                &model_name,
                Some(&base_url_for_catalog),
            )
        });
        let (capabilities, supports_tool_choice_specific) = resolve_model_capabilities(
            &ctx.options.additional_body_params,
            &base_url_for_catalog,
            &model_name,
            descriptor.as_deref(),
        );
        let reasoning_passback = descriptor
            .as_ref()
            .is_some_and(|descriptor| descriptor.interleaved_field.is_some())
            || Self::requires_reasoning_passback(&model_name);
        let strict_json_schema = ctx
            .options
            .additional_body_params
            .get(STRICT_JSON_SCHEMA_OPTION)
            .and_then(|v| v.as_bool());
        // Creation-time options are merged *under* every per-call request
        // (Java `OpenAIChatModel#doStream0` → `mergeOptions(options, configuredOptions)`).
        // `strictJsonSchema` and the capability flags were already consumed into
        // model-level state above and are provider knobs, not wire fields
        // (MODEL-06 / MODEL-09), so they must not be re-sent through
        // `additional_body_params`.
        let mut default_options = ctx.options.clone();
        for key in [
            STRICT_JSON_SCHEMA_OPTION,
            NATIVE_STRUCTURED_OUTPUT_OPTION,
            NATIVE_STRUCTURED_OUTPUT_WITH_TOOLS_OPTION,
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
            CONTEXT_WINDOW_SIZE_OPTION,
            ENABLE_THINKING_OPTION,
        ] {
            default_options.additional_body_params.remove(key);
        }
        if default_options.stream.is_none() {
            default_options.stream = ctx.stream;
        }
        Ok(Self {
            client,
            capabilities,
            descriptor,
            reasoning_passback,
            strict_json_schema,
            supports_tool_choice_specific,
            default_options,
            model_name,
        })
    }

    /// Sets the creation-time options merged under every request.
    ///
    /// Per-call options always win; this only fills the gaps (mirrors Java's
    /// `OpenAIChatModel.Builder#defaultOptions`).
    pub fn with_default_options(mut self, options: GenerateOptions) -> Self {
        self.default_options = options;
        self
    }

    /// The creation-time options merged under every request.
    pub fn default_options(&self) -> &GenerateOptions {
        &self.default_options
    }

    /// Access the underlying async-openai client (e.g. for retry middleware).
    pub fn client(&self) -> &Client<OpenAIConfig> {
        &self.client
    }

    /// The model id that will reach the wire for a given per-call option set.
    fn effective_model_name(&self, options: &GenerateOptions) -> String {
        options
            .model_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                self.default_options
                    .model_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
            })
            .unwrap_or_else(|| self.model_name.clone())
    }

    /// Effective endpoint fingerprint: the merged per-call base URL (else the
    /// client's configured base), normalized and hashed, plus the optional
    /// custom endpoint path. Mirrors Java
    /// `OpenAIReasoningReplayPolicy#endpointFingerprint(GenerateOptions)`.
    fn endpoint_fingerprint(&self, effective_options: &GenerateOptions) -> Option<String> {
        let base_url = effective_options
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.client.config().api_base());
        reasoning_replay::endpoint_fingerprint(
            Some(base_url),
            effective_options.endpoint_path.as_deref(),
        )
    }

    /// Provenance metadata stamped onto every response chunk of this model
    /// (`_model_provider` / `_model_name` / `_model_endpoint`), mirroring Java
    /// `ChatModelBase#attachProvenance`.
    fn response_provenance(&self, options: &GenerateOptions) -> JsonMap {
        let effective = GenerateOptions::merge_options(options, &self.default_options);
        let model_name = self.effective_model_name(&effective);
        let endpoint = self.endpoint_fingerprint(&effective);
        reasoning_replay::provenance_metadata(
            Some(reasoning_replay::PROVIDER_OPENAI),
            Some(model_name.as_str()),
            endpoint.as_deref(),
        )
    }

    /// Builds the serialized Chat Completions body for one call.
    ///
    /// Creation-time options ([`Self::with_default_options`], populated from
    /// `ModelCreationContext.options`) are merged **under** the per-call options,
    /// exactly like Java's `mergeOptions(options, configuredOptions)`. Extracted
    /// from [`Model::stream`] so the merge can be asserted without a network.
    pub fn prepare_body(
        &self,
        mut messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> (serde_json::Value, bool) {
        let mut options = GenerateOptions::merge_options(&options, &self.default_options);
        if let Some(max_output) = self.descriptor.as_ref().map(|d| d.max_output) {
            if max_output > 0 {
                let max_output = max_output.min(u32::MAX as usize) as u32;
                options.max_tokens = options.max_tokens.map(|value| value.min(max_output));
                options.max_completion_tokens = options
                    .max_completion_tokens
                    .map(|value| value.min(max_output));
            }
        }
        let model_name = self.effective_model_name(&options);
        let target_endpoint = self.endpoint_fingerprint(&options);
        // Request-local isolation for model/endpoint-bound reasoning replay
        // metadata (Java `OpenAIReasoningReplayPolicy#applyOutboundPolicy`):
        // foreign, legacy (untagged) and reset-covered assistant turns lose
        // `reasoning_details` / `thought_signature`, while the portable
        // `reasoning_content` text, content blocks and tool calls survive. The
        // owned `Msg` copies are mutated in place; persisted history is never
        // touched (content blocks are copy-on-write `Arc`s).
        reasoning_replay::gate_request_messages(
            &mut messages,
            &model_name,
            target_endpoint.as_deref(),
        );
        // Vendor-specific body params (e.g. `enable_thinking`) must reach the
        // wire: `CreateChatCompletionRequest` has no extension field, so the
        // typed request is serialized to a JSON object and the extra params
        // are merged in before the BYOT call.
        // `multiAgentFormatter` is a provider-side selector consumed by
        // `build_request`, never a wire field: drop it from the pass-through
        // extras so OpenAI-compatible backends never see it.
        // `strictJsonSchema` is a provider knob, never a wire field: a per-call
        // value overrides the model-level default (MODEL-09) and is then dropped
        // so it cannot leak through `additional_body_params` either.
        let strict_json_schema = options
            .additional_body_params
            .remove(STRICT_JSON_SCHEMA_OPTION)
            .and_then(|value| value.as_bool())
            .or(self.strict_json_schema);
        let mut extra_body = options.additional_body_params.clone();
        extra_body.remove(crate::common::MULTI_AGENT_FORMATTER_KEY);
        // `enableThinking` is a creation-time provider knob (the vendor provider
        // already translated it into `enable_thinking` / `thinking`), so a per-call
        // value has no meaning and is dropped instead of leaking as a wire field.
        extra_body.remove(ENABLE_THINKING_OPTION);
        // `vendorRules` selects the compat vendor rules explicitly (a provider
        // knob such as `siliconflow`): it overrides the model-name inference and
        // never reaches the wire. A non-string value is an explicit unknown
        // override (no rules), never a fallback to name inference.
        let vendor_rules = extra_body
            .remove(VENDOR_RULES_OPTION)
            .map(|value| value.as_str().unwrap_or_default().to_string());
        // `thinking_budget` has no typed field in `async-openai`; Java's
        // `OpenAIRequest#thinkingBudget` sends it as a top-level wire field.
        let thinking_budget = options.thinking_budget;
        // Automatic prompt-cache marking is opt-in per request(`cache_control`).
        let cache_control = options.cache_control;
        // `async-openai` only models the known effort levels; a vendor value it
        // cannot represent is passed through verbatim (Java
        // `OpenAIChatFormatter#applyOptions` sets the string as-is) instead of
        // being silently dropped.
        let unknown_reasoning_effort = options
            .reasoning_effort
            .clone()
            .filter(|value| to_reasoning_effort(value).is_none());
        // Capture the transport mode before `options` is moved into the builder.
        // `None` keeps the historical streaming default.
        let streaming = options.stream.unwrap_or(true);
        let capabilities = resolve_capabilities_with(&model_name, self.descriptor.as_deref());
        let (request, extras) = build_request(
            model_name.clone(),
            messages,
            tools,
            options,
            self.reasoning_passback,
            strict_json_schema,
            Some(capabilities),
        );
        // Serialize eagerly; on failure fall back to the typed request so the
        // call still proceeds (this can only fail on non-string map keys).
        let mut body: serde_json::Value = match serde_json::to_value(&request) {
            Ok(v) => v,
            Err(_) => serde_json::to_value(&request).unwrap_or(serde_json::Value::Null),
        };
        if let Some(budget) = thinking_budget {
            if let Some(object) = body.as_object_mut() {
                object.insert(
                    "thinking_budget".to_string(),
                    serde_json::Value::from(budget),
                );
            }
        }
        if let Some(effort) = unknown_reasoning_effort {
            if let Some(object) = body.as_object_mut() {
                object.insert(
                    "reasoning_effort".to_string(),
                    serde_json::Value::String(effort),
                );
            }
        }
        if !extra_body.is_empty() {
            if let Some(object) = body.as_object_mut() {
                for (key, value) in extra_body {
                    object.insert(key, value);
                }
            }
        }
        // `async-openai` cannot model DeepSeek's `reasoning_content` field, so it
        // is injected into the serialized assistant messages here. The typed
        // conversion is not 1:1 (a tool message may fan out to N wire messages),
        // hence the parallel `reasoning` vector recorded at build time.
        if self.reasoning_passback {
            inject_reasoning_content(&mut body, &extras.reasoning);
        }
        // `reasoning_details` / `thought_signature` round-trip (MODEL-05): the typed
        // `async-openai` messages cannot express either field.
        inject_reasoning_details(&mut body, &extras.reasoning_details);
        inject_tool_signatures(&mut body, &extras.tool_signatures);
        // Prompt caching: message-level metadata directives first, then the
        // automatic policy when the caller opted in.
        apply_cache_control(&mut body, &extras.cache_directives, cache_control);
        // Vendor-specific sanitising (DeepSeek/GLM/Kimi/MiniMax/SiliconFlow). Runs last
        // so it sees both `additional_body_params` and the injected reasoning fields.
        crate::openai::compat::apply_vendor_rules_with(
            &model_name,
            vendor_rules.as_deref(),
            &mut body,
        );
        (body, streaming)
    }

    /// Builds the provider stream for `messages` (`Model::stream` after the media
    /// pre-flight). Kept as an inherent method so the async pre-flight can run
    /// before the request body is serialized.
    fn request_stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, Result<agentscope_core::model::ChatResponse>> {
        let client = self.client.clone();
        if let Some(descriptor) = &self.descriptor {
            if !descriptor.input_modalities.contains("image")
                && messages.iter().any(has_image_block)
            {
                let message = format!(
                    "model '{}' does not accept image input; switch to a vision-capable model",
                    self.model_name
                );
                return futures::stream::once(async move { Err(Error::Model(message)) }).boxed();
            }
        }
        let provenance = self.response_provenance(&options);
        let (body, streaming) = self.prepare_body(messages, tools, options);
        let can_repair = reasoning_replay::has_model_bound_reasoning(&body);
        let repaired_body = reasoning_replay::without_model_bound_reasoning(&body);
        let mut repaired_metadata = provenance.clone();
        repaired_metadata.insert(
            reasoning_replay::REASONING_REPLAY_RESET.to_string(),
            serde_json::Value::Bool(true),
        );
        let primary = request_once(client.clone(), body, streaming);
        let repaired = move || request_once(client, repaired_body, streaming);
        repair_stream_on_reasoning_rejection(
            primary,
            can_repair,
            repaired,
            provenance,
            repaired_metadata,
        )
    }
}

/// Runs one chat-completions attempt against the provider and maps the wire
/// payload onto [`agentscope_core::model::ChatResponse`].
///
/// Extracted from `request_stream` so the one-shot reasoning-replay repair
/// retry can re-issue the same call with a sanitized body (Java
/// `OpenAIChatModel#executeRequest`).
fn request_once(
    client: Client<OpenAIConfig>,
    body: serde_json::Value,
    streaming: bool,
) -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>> {
    // Non-streaming path. `GenerateOptions::stream == Some(false)` is what
    // OpenAI-compatible backends that do not speak SSE expect (e.g. the
    // Trinity-RFT adapter in Java calls `.stream(false)`); sending
    // `stream: true` there is a protocol mismatch. The whole completion
    // arrives as a single JSON object, so it is mapped to one
    // `ChatResponse` and wrapped in a one-element stream to keep the trait
    // shape unchanged.
    //
    // `create_byot` is used instead of `create` so the response can be
    // decoded into [`OpenAiCompletionResponse`], which (like the streaming
    // chunk type) preserves the non-standard `reasoning_content` field that
    // `CreateChatCompletionResponse` would silently drop.
    if !streaming {
        let response = futures::stream::once(async move {
            let completion = client
                .chat()
                .create_byot::<_, OpenAiCompletionResponse>(body)
                .await
                .map_err(map_openai_error)?;
            completion_to_response(completion)
        });
        return response.boxed();
    }

    // create_stream_byot lets us deserialize each SSE chunk into a custom
    // type that also captures `reasoning_content`, so thinking deltas can be
    // streamed incrementally instead of being swallowed by the default
    // `CreateChatCompletionStreamResponse` (which has no reasoning field).
    let setup = futures::stream::once(async move {
        client
            .chat()
            .create_stream_byot::<_, OpenAiStreamChunk>(body)
            .await
            .map_err(map_openai_error)
    });
    let chunks = setup
        .map_ok(|s| s.map(|item| item.map_err(map_openai_error)))
        .try_flatten()
        .boxed();

    // Yield one incremental `ChatResponse` per SSE chunk: text/thinking
    // deltas are emitted immediately (token-by-token), while tool-call
    // fragments are accumulated and flushed as a single block when the
    // stream ends. This preserves true streaming for consumers that render
    // `TextBlockDelta`/`ThinkingBlockDelta` events as they arrive.
    let stream = futures::stream::unfold((chunks, StreamIncrementer::default()), |state| {
        let (mut chunks, mut acc) = state;
        async move {
            loop {
                match chunks.next().await {
                    Some(Ok(chunk)) => {
                        // An in-band failure frame ends the call with a retryable
                        // error instead of being accumulated.
                        if let Some(err) = chunk_failure(&chunk) {
                            return Some((Err(err), (chunks, acc)));
                        }
                        if let Some(resp) = acc.accumulate(&chunk) {
                            return Some((Ok(resp), (chunks, acc)));
                        }
                        // No incremental content in this chunk; keep polling.
                    }
                    Some(Err(e)) => return Some((Err(e), (chunks, acc))),
                    None => {
                        let final_resp = acc.into_final();
                        match final_resp {
                            Some(resp) => {
                                return Some((resp, (chunks, StreamIncrementer::default())))
                            }
                            None => return None,
                        }
                    }
                }
            }
        }
    });
    Box::pin(stream)
}

/// Stamps model provenance onto each response and, when the request carries
/// model-bound reasoning metadata, retries **once** on a reasoning-replay HTTP
/// 400 rejection that arrives before any response content was emitted.
///
/// Mirrors Java `OpenAIChatModel#doStream0`: the repaired request is a
/// request-local copy with `reasoning_details` / `thought_signature` stripped
/// (message text and `reasoning_content` are preserved), and every response of
/// the repaired attempt is additionally stamped with
/// `_reasoning_replay_reset = true` so later turns proactively strip
/// model-bound metadata before it. Any other error — including unrelated HTTP
/// 400s and errors after output started — propagates unchanged without a retry.
fn repair_stream_on_reasoning_rejection(
    primary: BoxStream<'static, Result<agentscope_core::model::ChatResponse>>,
    can_repair: bool,
    make_repair: impl FnOnce() -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>>
        + Send
        + 'static,
    provenance: JsonMap,
    repaired_metadata: JsonMap,
) -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>> {
    Box::pin(async_stream::stream! {
        let mut emitted = false;
        let mut make_repair = Some(make_repair);
        let mut repaired: Option<BoxStream<'static, Result<agentscope_core::model::ChatResponse>>> =
            None;
        let mut primary = primary;
        while let Some(item) = primary.next().await {
            match item {
                Ok(mut response) => {
                    if !response.content.is_empty() {
                        emitted = true;
                    }
                    reasoning_replay::attach_metadata(&mut response, &provenance);
                    yield Ok(response);
                }
                Err(error) => {
                    if can_repair
                        && !emitted
                        && reasoning_replay::is_reasoning_replay_rejection(&error)
                    {
                        tracing::warn!(
                            error = %error,
                            "model rejected replayed reasoning metadata before first output; \
                             retrying once without model-bound reasoning metadata"
                        );
                        if let Some(make) = make_repair.take() {
                            repaired = Some(make());
                        }
                    } else {
                        yield Err(error);
                    }
                    break;
                }
            }
        }
        if let Some(mut repaired) = repaired {
            while let Some(item) = repaired.next().await {
                yield item.map(|mut response| {
                    reasoning_replay::attach_metadata(&mut response, &repaired_metadata);
                    response
                });
            }
        }
    })
}

#[async_trait::async_trait]
impl Model for OpenAiChatModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, Result<agentscope_core::model::ChatResponse>> {
        // Pre-flight the request's remote media. Providers fetch an image URL
        // themselves and answer an unreachable one with a 400 for the whole call
        // ("Failed to download multimodal content"), which loses the turn; probing
        // first lets an unusable media block degrade to a text placeholder instead.
        let preflight = futures::stream::once(async move {
            let mut messages = messages;
            agentscope_core::formatter::media_utils::degrade_unreachable_media(&mut messages).await;
            (messages, tools, options)
        });
        preflight
            .flat_map(move |(messages, tools, options)| {
                self.request_stream(messages, tools, options)
            })
            .boxed()
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn context_window_size(&self) -> usize {
        self.capabilities.context_window_size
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

    fn supports_native_structured_output(&self) -> bool {
        self.capabilities.native_structured_output
    }

    fn supports_native_structured_output_with_tools(&self) -> bool {
        self.capabilities.native_structured_output_with_tools
    }

    fn supports_tool_choice_specific(&self) -> bool {
        self.supports_tool_choice_specific
    }
}

/// Provider option key carrying the model-level JSON-schema `strict` default.
/// Consumed by [`OpenAiChatModel::from_context`], never sent on the wire.
const STRICT_JSON_SCHEMA_OPTION: &str = "strictJsonSchema";

/// Provider option keys mirroring Java
/// `OpenAIModelProviderSupport#applyAdvancedOptions`. They are provider knobs,
/// never wire fields (the JSON body is built from the typed request).
const NATIVE_STRUCTURED_OUTPUT_OPTION: &str = "nativeStructuredOutput";
const NATIVE_STRUCTURED_OUTPUT_WITH_TOOLS_OPTION: &str = "nativeStructuredOutputWithTools";
const SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION: &str = "supportsToolChoiceSpecific";
const CONTEXT_WINDOW_SIZE_OPTION: &str = "contextWindowSize";

/// Provider option key carrying the tri-state thinking toggle (`bool`). The
/// vendor providers (SiliconFlow / Volcengine) translate it into the wire field
/// they speak; consumed in [`OpenAiChatModel::from_context`], never sent on the
/// wire.
const ENABLE_THINKING_OPTION: &str = "enableThinking";

/// Provider option key naming the compat vendor rules for the request body,
/// overriding the model-name inference. Consumed by
/// [`OpenAiChatModel::prepare_body`], never sent on the wire.
const VENDOR_RULES_OPTION: &str = "vendorRules";

/// Base URL of the official OpenAI endpoint (`OpenAIClient.DEFAULT_BASE_URL_WITH_VERSION`).
const OFFICIAL_BASE_URL: &str = "https://api.openai.com/v1";

/// Resolves the capability flags carried by the creation-time options.
///
/// Defaults mirror Java `OpenAIModelProvider#create` + `OpenAIChatModel.Builder#build`:
/// native structured output is on, its with-tools variant follows it,
/// `ToolChoice::Specific` is honoured only on the official endpoint, and the
/// context window falls back to the catalog lookup.
fn resolve_model_capabilities(
    additional_body_params: &HashMap<String, serde_json::Value>,
    base_url: &str,
    model_name: &str,
    descriptor: Option<&ModelDescriptor>,
) -> (ModelCapabilities, bool) {
    let flag = |key: &str| {
        additional_body_params
            .get(key)
            .and_then(|value| value.as_bool())
    };
    let native_structured_output = flag(NATIVE_STRUCTURED_OUTPUT_OPTION).unwrap_or(true);
    let native_structured_output_with_tools =
        flag(NATIVE_STRUCTURED_OUTPUT_WITH_TOOLS_OPTION).unwrap_or(native_structured_output);
    let context_window_size = additional_body_params
        .get(CONTEXT_WINDOW_SIZE_OPTION)
        .and_then(|value| value.as_u64())
        .filter(|size| *size > 0)
        .map(|size| size as usize)
        .unwrap_or_else(|| {
            descriptor
                .and_then(|descriptor| descriptor.effective_context())
                .unwrap_or_else(|| resolve_context_window(model_name))
        });
    let supports_tool_choice_specific = flag(SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION)
        .unwrap_or_else(|| base_url.trim_end_matches('/') == OFFICIAL_BASE_URL);
    (
        ModelCapabilities::new()
            .context_window_size(context_window_size)
            .native_structured_output(native_structured_output)
            .native_structured_output_with_tools(native_structured_output_with_tools),
        supports_tool_choice_specific,
    )
}

/// Maximum number of `cache_control` markers a provider accepts per request
/// (Java `OpenAIBaseFormatter#MAX_CACHE_MARKERS`).
pub const MAX_CACHE_MARKERS: usize = 4;

/// Wire field carrying a prompt-cache breakpoint marker.
const CACHE_CONTROL_FIELD: &str = "cache_control";

/// Metadata key (bool) marking a response whose text came from `refusal`.
///
/// Refusal text is rendered as ordinary assistant text, so the marker is the only way a
/// host can tell a safety refusal from an answer. Mirrors Java
/// `OpenAIResponseParser.METADATA_REFUSAL`.
pub const METADATA_REFUSAL: &str = "openai.refusal";

/// Response metadata for a refusal-carrying message, `None` otherwise.
fn refusal_metadata(saw_refusal: bool) -> Option<JsonMap> {
    saw_refusal.then(|| {
        let mut metadata = JsonMap::new();
        metadata.insert(METADATA_REFUSAL.to_string(), serde_json::Value::Bool(true));
        metadata
    })
}

/// Provider that registers [`OpenAiChatModel`] under the `openai` provider id.
/// Provider for OpenAI and OpenAI-compatible gateways.
///
/// Beyond constructing [`OpenAiChatModel`] it owns two host-configurable name
/// rules that Java applies *before* the request is built:
///
/// * [`ModelMap`] — chained alias mapping (`gpt-4` → `gpt-4.1`), mirroring the
///   Java `ModelMap`; a cycle is reported instead of looping.
/// * reasoning suffix — `-thinking-4096` / `-high` are stripped from the wire
///   model id and turned into `thinking_budget` / `reasoning_effort`.
#[derive(Debug, Default, Clone)]
pub struct OpenAiProvider {
    model_map: Option<ModelMap>,
    reasoning_suffix: bool,
}

impl OpenAiProvider {
    /// Creates a provider without name rules.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs a model-name mapping table (applied before anything else).
    pub fn with_model_map(mut self, map: ModelMap) -> Self {
        self.model_map = Some(map);
        self
    }

    /// Enables the `-thinking-<n>` / `-<effort>` suffix convention.
    ///
    /// Mirrors Java's reasoning-suffix handling: the suffix never reaches the
    /// wire, it only seeds the per-request thinking knobs.
    pub fn with_reasoning_suffix(mut self, enabled: bool) -> Self {
        self.reasoning_suffix = enabled;
        self
    }

    /// Resolves the mapped model id and strips the reasoning suffix.
    fn normalize_context(&self, mut ctx: ModelCreationContext) -> Result<ModelCreationContext> {
        if let Some(map) = &self.model_map {
            ctx.model = map
                .resolve(&ctx.model)
                .map_err(|error| Error::Model(error.to_string()))?;
        }
        if self.reasoning_suffix {
            let (base, hint) = crate::common::strip_reasoning_suffix(&ctx.model);
            if let Some(hint) = hint {
                ctx.model = base;
                ctx.enable_thinking = true;
                if ctx.options.thinking_budget.is_none() {
                    ctx.options.thinking_budget = hint.budget_tokens;
                }
                if ctx.options.reasoning_effort.is_none() {
                    ctx.options.reasoning_effort = hint.effort;
                }
            }
        }
        Ok(ctx)
    }
}

impl ModelProvider for OpenAiProvider {
    fn provider_id(&self) -> &str {
        DEFAULT_PROVIDER_ID
    }
    fn supports(&self, _model: &str) -> bool {
        // OpenAI-compatible gateway: accepts any model id; the base URL may be
        // redirected to DeepSeek/Kimi/GLM/Ollama etc.
        true
    }
    fn create(&self, ctx: ModelCreationContext) -> Result<Arc<dyn Model>> {
        let ctx = self.normalize_context(ctx)?;
        let model = OpenAiChatModel::from_context(&ctx)?;
        Ok(Arc::new(model))
    }
}

/// Builds a registry pre-populated with the default OpenAI-compatible providers.
///
/// The vendor providers are registered first: `OpenAiProvider` claims any model id, so a
/// prefixed model id naming xAI / SiliconFlow / OpenRouter / Volcengine would otherwise be
/// routed to the OpenAI client (same order as `agentscope_extensions_model::full_registry`).
pub fn default_registry() -> ModelRegistry {
    let mut registry = ModelRegistry::new();
    registry.register(Arc::new(XAiProvider::new()));
    registry.register(Arc::new(SiliconFlowProvider::new()));
    registry.register(Arc::new(OpenRouterProvider::new()));
    registry.register(Arc::new(VolcengineProvider::new()));
    registry.register(Arc::new(OpenAiProvider::new()));
    registry
}

fn map_openai_error(e: OpenAIError) -> Error {
    match e {
        OpenAIError::ApiError(a) => {
            let api = a.api_error;
            ModelError::from_parts(
                "openai",
                a.status_code.as_u16(),
                api.message,
                api.r#type,
                api.code,
            )
            .to_core()
        }
        // Transport failures (connection reset, a dropped Wi-Fi link, a read
        // timeout) must be retryable so the model call is re-established once
        // the network returns instead of hanging or failing the whole turn.
        OpenAIError::Reqwest(e) => {
            let mut err = ModelError::new("openai", 0, e.to_string());
            err.kind = if e.is_timeout() {
                ErrorKind::Timeout
            } else {
                ErrorKind::Network
            };
            err.to_core()
        }
        OpenAIError::StreamError(e) => Error::Http(format!("stream error: {e}")),
        other => Error::Model(format!("{other}")),
    }
}

#[allow(deprecated)] // async-openai marks `seed` deprecated; we keep it for parity.
fn build_request(
    model: String,
    messages: Vec<Msg>,
    tools: Vec<ToolSchema>,
    options: GenerateOptions,
    reasoning_passback: bool,
    strict_json_schema: Option<bool>,
    capabilities: Option<crate::common::ModelCapabilities>,
) -> (CreateChatCompletionRequest, MessageExtras) {
    // Multi-agent formatter: opt-in per call via
    // `additional_body_params["multiAgentFormatter"]` (`true` = default prompt,
    // string = custom prompt), the same selector `ollama` / `dashscope` /
    // `responses` use. Java parity: `OpenAIMultiAgentFormatter` +
    // `OpenAIConversationMerger`. The selector is consumed here so it never
    // reaches the wire.
    let mut options = options;
    let messages = match crate::common::take_multi_agent_prompt(&mut options) {
        Some(prompt) => crate::common::merge_multi_agent_history(messages, &prompt),
        None => messages,
    };

    let request_tools = to_request_tools(tools);
    let has_tools = request_tools.is_some();

    let RequestMessages {
        messages: request_messages,
        reasoning,
        reasoning_details,
        cache_directives,
        tool_signatures,
    } = to_request_messages(messages, reasoning_passback);
    // `None` keeps the historical streaming default (TRAINING/agent loop relies
    // on it); `Some(false)` must reach the wire as a plain non-streaming
    // completion, which also means `stream_options` is meaningless and must be
    // omitted entirely.
    let streaming = options.stream.unwrap_or(true);
    let mut req = CreateChatCompletionRequest {
        model,
        messages: request_messages,
        stream: Some(streaming),
        stream_options: if streaming {
            Some(ChatCompletionStreamOptions {
                include_usage: Some(true),
                include_obfuscation: None,
            })
        } else {
            None
        },
        tools: request_tools,
        ..Default::default()
    };

    // Resolve per-model capabilities so unsupported parameters are never sent
    // (reasoning models 400 on temperature/top_p/penalties/seed; several
    // gateways only accept `max_tokens`, not `max_completion_tokens`).
    let caps = capabilities.unwrap_or_else(|| crate::common::resolve_capabilities(&req.model));
    if !caps.supports_stream_options {
        req.stream_options = None;
    }

    if let Some(tc) = &options.tool_choice {
        if has_tools {
            req.tool_choice = to_tool_choice(tc);
        } else {
            diagnostics::warn(
                "tool_choice_omitted",
                "tool_choice",
                "tool_choice was omitted because the request declares no tools",
            );
        }
    }
    if let Some(t) = options.temperature {
        if caps.supports_sampling {
            req.temperature = Some(t as f32);
        } else {
            diagnostics::info(
                "sampling_unsupported",
                "temperature",
                format!(
                    "model '{}' does not accept temperature; parameter dropped",
                    req.model
                ),
            );
        }
    }
    if let Some(p) = options.top_p {
        if caps.supports_sampling {
            req.top_p = Some(p as f32);
        }
    }
    let max_tokens = options.max_completion_tokens.or(options.max_tokens);
    if let Some(n) = max_tokens {
        if caps.use_max_completion_tokens {
            req.max_completion_tokens = Some(n);
        } else {
            req.max_tokens = Some(n);
        }
    }
    if let Some(f) = options.frequency_penalty {
        if caps.supports_penalties {
            req.frequency_penalty = Some(f as f32);
        }
    }
    if let Some(p) = options.presence_penalty {
        if caps.supports_penalties {
            req.presence_penalty = Some(p as f32);
        }
    }
    if let Some(s) = options.seed {
        if caps.supports_seed {
            req.seed = Some(s);
        }
    }
    if let Some(p) = options.parallel_tool_calls {
        if caps.supports_parallel_tool_calls {
            req.parallel_tool_calls = Some(p);
        }
    }
    if let Some(rc) = options.reasoning_effort.as_deref() {
        req.reasoning_effort = to_reasoning_effort(rc);
    }
    if let Some(rf) = &options.response_format {
        req.response_format = to_response_format(rf, strict_json_schema);
    }
    (
        req,
        MessageExtras {
            reasoning,
            reasoning_details,
            cache_directives,
            tool_signatures,
        },
    )
}

/// Bookkeeping recorded while converting core `Msg`s, addressed by wire index.
struct MessageExtras {
    /// The `reasoning_content` to replay for each wire message.
    reasoning: Vec<Option<String>>,
    /// The `reasoning_details` list to replay for each wire message.
    reasoning_details: Vec<Option<serde_json::Value>>,
    /// The `Msg`-level `cache_control` metadata directive of each wire message.
    cache_directives: Vec<Option<bool>>,
    /// `(tool call id, thought_signature)` pairs to replay on the function call.
    tool_signatures: Vec<(String, String)>,
}

/// The result of converting core [`Msg`]s into OpenAI wire messages.
struct RequestMessages {
    /// The typed messages sent to the provider.
    messages: Vec<ChatCompletionRequestMessage>,
    /// Parallel to `messages`: the `reasoning_content` to replay for each wire
    /// message (only populated for assistant turns when passback is enabled).
    reasoning: Vec<Option<String>>,
    /// Parallel to `messages`: the provider `reasoning_details` list of each
    /// assistant turn (OpenRouter / vLLM / Gemini-via-OpenAI).
    reasoning_details: Vec<Option<serde_json::Value>>,
    /// Parallel to `messages`: the message-level cache directive of each wire
    /// message (`true` = the message asked for a marker, `None` = no explicit
    /// preference, so the automatic policy may still mark it).
    cache_directives: Vec<Option<bool>>,
    /// `(tool call id, thought_signature)` pairs collected from tool-use blocks.
    tool_signatures: Vec<(String, String)>,
}

fn has_image_block(msg: &Msg) -> bool {
    msg.content
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)))
}

/// Reads the `cache_control` metadata directive of a message.
///
/// Mirrors `OpenAIBaseFormatter#cacheControlDirective`: only booleans count, so
/// a missing or malformed value means no explicit preference.
fn metadata_cache_directive(msg: &Msg) -> Option<bool> {
    msg.metadata
        .get(agentscope_core::metadata_keys::CACHE_CONTROL)
        .and_then(|value| value.as_bool())
}

fn text_content_part(text: impl Into<String>) -> ChatCompletionRequestUserMessageContentPart {
    ChatCompletionRequestUserMessageContentPart::Text(ChatCompletionRequestMessageContentPartText {
        text: text.into(),
    })
}

/// Maps an audio media type to the `input_audio.format` value.
///
/// The API only accepts `wav` / `mp3`; Java's `OpenAIConverterUtils#detectAudioFormat`
/// also yields `opus` / `flac`, which the API rejects, so those degrade to a text
/// reference instead of sending an invalid format.
fn audio_format(media_type: &str) -> Option<InputAudioFormat> {
    let media_type = media_type.to_ascii_lowercase();
    if media_type.contains("wav") {
        Some(InputAudioFormat::Wav)
    } else if media_type.contains("mp3") || media_type.contains("mpeg") {
        Some(InputAudioFormat::Mp3)
    } else {
        None
    }
}

/// `AudioBlock` -> `input_audio` part (base64 sources only; URL audio is not
/// accepted by the API and is sent as a text reference, like Java).
fn audio_content_part(source: &Source) -> ChatCompletionRequestUserMessageContentPart {
    match source {
        Source::Base64(audio) if !audio.data.is_empty() => match audio_format(&audio.media_type) {
            Some(format) => ChatCompletionRequestUserMessageContentPart::InputAudio(
                ChatCompletionRequestMessageContentPartAudio {
                    input_audio: InputAudio {
                        data: audio.data.clone(),
                        format,
                    },
                },
            ),
            None => {
                diagnostics::warn(
                    "audio_unsupported_format",
                    "input_audio",
                    format!(
                        "audio media type '{}' is not accepted by the provider; sent as text",
                        audio.media_type
                    ),
                );
                text_content_part(format!(
                    "[Audio - unsupported format: {}]",
                    audio.media_type
                ))
            }
        },
        Source::Base64(_) => text_content_part("[Audio - data missing]"),
        Source::Url(url) if !url.url.is_empty() => {
            diagnostics::warn(
                "audio_url_not_inlined",
                "input_audio",
                "URL-based audio cannot be inlined by input_audio; sent as a text reference",
            );
            text_content_part(format!("[Audio URL: {}]", url.url))
        }
        Source::Url(_) => text_content_part("[Audio URL - missing]"),
        Source::FileId(file) => text_content_part(format!(
            "[Audio - unsupported source: fileid://{}]",
            file.file_id
        )),
    }
}

/// `VideoBlock` -> text reference.
///
/// `async-openai` 0.41 has no `video_url` content part, so the block is degraded
/// to a text reference instead of being dropped silently. Java sends a
/// `video_url` part; the wire difference is recorded in `MODEL__GAP_TRACKER.md`.
fn video_content_part(source: &Source) -> ChatCompletionRequestUserMessageContentPart {
    let reference = match source {
        Source::Url(url) => url.url.clone(),
        Source::Base64(video) if !video.data.is_empty() => {
            format!("data:{};base64,{}", video.media_type, video.data)
        }
        Source::Base64(_) => String::new(),
        Source::FileId(file) => format!("fileid://{}", file.file_id),
    };
    diagnostics::warn(
        "video_not_inlined",
        "video_url",
        "the provider DTO cannot express a video_url part; the video is sent as a text reference",
    );
    if reference.is_empty() {
        text_content_part("[Video - source missing]")
    } else {
        text_content_part(format!("[Video URL: {reference}]"))
    }
}

fn user_message_content(msg: &Msg) -> ChatCompletionRequestUserMessageContent {
    let mut parts = Vec::new();
    // `true` once a non-text block contributed a part: Java's
    // `OpenAIMessageConverter#convertUserMessage` switches to the content-part
    // array exactly when the message carries media (`hasMediaContent`).
    let mut multipart = false;
    for block in msg.content.iter() {
        match block {
            ContentBlock::Text(text) if !text.text.is_empty() => {
                parts.push(text_content_part(text.text.clone()));
            }
            ContentBlock::Image(image) => {
                multipart = true;
                let url = match &image.source {
                    Source::Url(source) => source.url.clone(),
                    Source::Base64(source) => {
                        format!("data:{};base64,{}", source.media_type, source.data)
                    }
                    Source::FileId(source) => {
                        diagnostics::warn(
                            "unsupported_media_type",
                            "content.image",
                            format!(
                                "image source 'fileid://{}' cannot be inlined; sent as a text placeholder",
                                source.file_id
                            ),
                        );
                        parts.push(text_content_part(format!(
                            "[Image - unsupported source: fileid://{}]",
                            source.file_id
                        )));
                        continue;
                    }
                };
                parts.push(ChatCompletionRequestUserMessageContentPart::ImageUrl(
                    ChatCompletionRequestMessageContentPartImage {
                        image_url: ImageUrl {
                            url,
                            // MODEL-17: the caller's `detail` reaches the wire;
                            // `None` keeps the provider default (field omitted).
                            detail: image.detail.map(|detail| match detail {
                                BlockImageDetail::Low => ImageDetail::Low,
                                BlockImageDetail::High => ImageDetail::High,
                                BlockImageDetail::Auto => ImageDetail::Auto,
                            }),
                        },
                    },
                ));
            }
            ContentBlock::Video(video) => {
                multipart = true;
                parts.push(video_content_part(&video.source));
            }
            ContentBlock::Audio(audio) => {
                multipart = true;
                parts.push(audio_content_part(&audio.source));
            }
            // Documents cannot travel as OpenAI content parts: keep the attachment
            // visible as a one-line reference instead of dropping it.
            ContentBlock::Document(document) => {
                multipart = true;
                parts.push(text_content_part(crate::common::document::render(document)));
            }
            _ => {}
        }
    }
    if multipart {
        ChatCompletionRequestUserMessageContent::Array(parts)
    } else {
        ChatCompletionRequestUserMessageContent::Text(extract_text_content(msg))
    }
}

fn to_request_messages(messages: Vec<Msg>, reasoning_passback: bool) -> RequestMessages {
    let mut out = Vec::new();
    let mut reasoning = Vec::new();
    let mut reasoning_details = Vec::new();
    let mut cache_directives = Vec::new();
    let mut tool_signatures = Vec::new();
    // OpenAI carries one `tool_call_id` per tool message: a tool-role message
    // holding the results of parallel tool calls is fanned out first, keeping a
    // `_cache_control` directive on the last copy only. The canonical history
    // keeps its single multi-result message.
    let expanded = crate::common::expand_tool_results(&messages);
    for msg in expanded.iter() {
        let cache_directive = metadata_cache_directive(&msg);
        match msg.role {
            MsgRole::System => {
                out.push(ChatCompletionRequestMessage::System(
                    ChatCompletionRequestSystemMessage {
                        content: ChatCompletionRequestSystemMessageContent::Text(
                            extract_text_content(&msg),
                        ),
                        name: None,
                    },
                ));
                reasoning.push(None);
                reasoning_details.push(None);
                cache_directives.push(cache_directive);
            }
            MsgRole::User => {
                out.push(ChatCompletionRequestMessage::User(
                    ChatCompletionRequestUserMessage {
                        content: user_message_content(&msg),
                        name: None,
                    },
                ));
                // Keep `reasoning` 1:1 with the wire messages: the injection step
                // addresses assistant reasoning by message index, so a missing
                // entry here shifts every later assistant turn and drops its
                // `reasoning_content`.
                reasoning.push(None);
                reasoning_details.push(None);
                cache_directives.push(cache_directive);
            }
            MsgRole::Assistant => {
                let text = extract_text_content(&msg);
                let mut tool_calls = Vec::new();
                for tu in msg.tool_use_blocks() {
                    let args = serde_json::to_string(&tu.input).unwrap_or_default();
                    // A provider tool signature (OpenRouter / Gemini-via-OpenAI)
                    // must be echoed back on the same function call, otherwise
                    // the follow-up turn is rejected.
                    if let Some(signature) = tu
                        .metadata
                        .get(ToolUseBlock::METADATA_THOUGHT_SIGNATURE)
                        .and_then(|value| value.as_str())
                        .filter(|signature| !signature.is_empty())
                    {
                        tool_signatures.push((tu.id.clone(), signature.to_string()));
                    }
                    tool_calls.push(ChatCompletionMessageToolCalls::Function(
                        ChatCompletionMessageToolCall {
                            id: tu.id.clone(),
                            function: FunctionCall {
                                name: tu.name.clone(),
                                arguments: args,
                            },
                        },
                    ));
                }
                // Reasoning models (Qwen3, etc.) may yield assistant messages with only
                // thinking blocks (or whose tool_calls were pruned), leaving no text and no
                // tool_calls. Strict OpenAI-compatible APIs reject such a message with
                // "content or tool_calls must be set". Always send `content`, using "" as the
                // fallback �?mirrors Java OpenAIMessageConverter.convertAssistantMessage.
                let content = Some(ChatCompletionRequestAssistantMessageContent::Text(
                    crate::common::document::append(&text, &msg),
                ));
                out.push(ChatCompletionRequestMessage::Assistant(
                    ChatCompletionRequestAssistantMessage {
                        content,
                        tool_calls: if tool_calls.is_empty() {
                            None
                        } else {
                            Some(tool_calls)
                        },
                        ..Default::default()
                    },
                ));
                // DeepSeek requires the assistant turn's reasoning to be echoed
                // back as `reasoning_content`; other providers ignore it. The
                // field must be present (empty string is fine) on *every*
                // assistant turn: a plain-text or synthesized assistant message
                // that omits the key entirely is rejected with HTTP 400 whenever
                // tools are in play.
                reasoning.push(if reasoning_passback {
                    Some(reasoning_text(&msg).unwrap_or_default())
                } else {
                    None
                });
                reasoning_details.push(reasoning_details_of(&msg));
                cache_directives.push(cache_directive);
            }
            MsgRole::Tool => {
                for tr in msg.tool_result_blocks() {
                    // Documents inside a tool result already render as references here.
                    let text = convert_tool_result_to_string(&tr.output);
                    if let Some(id) = &tr.id {
                        out.push(ChatCompletionRequestMessage::Tool(
                            ChatCompletionRequestToolMessage {
                                content: ChatCompletionRequestToolMessageContent::Text(text),
                                tool_call_id: id.clone(),
                            },
                        ));
                        reasoning.push(None);
                        reasoning_details.push(None);
                        cache_directives.push(cache_directive);
                    }
                }
            }
        }
    }
    RequestMessages {
        messages: out,
        reasoning,
        reasoning_details,
        cache_directives,
        tool_signatures,
    }
}

/// Concatenates the thinking blocks of a message into the provider's
/// `reasoning_content` string, or `None` when the message has no thinking.
fn reasoning_text(msg: &Msg) -> Option<String> {
    let text = msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking(t) => Some(t.thinking.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// The provider `reasoning_details` list recorded on a message's thinking
/// block, or `None` when the message carries none.
fn reasoning_details_of(msg: &Msg) -> Option<serde_json::Value> {
    msg.content.iter().find_map(|block| match block {
        ContentBlock::Thinking(thinking) => thinking
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(ThinkingBlock::METADATA_REASONING_DETAILS))
            .cloned(),
        _ => None,
    })
}

/// Injects the per-message `reasoning_content` into the serialized request body
/// (`body["messages"][i]["reasoning_content"] = ...`).
///
/// `Some("")` (an assistant turn without thinking) is written as an empty
/// string rather than skipped: DeepSeek rejects requests whose assistant turns
/// omit the key, so the field must always be present when passback is enabled.
/// Messages that are not assistant turns carry `None` and are left untouched.
fn inject_reasoning_content(body: &mut serde_json::Value, reasoning: &[Option<String>]) {
    let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for (i, entry) in reasoning.iter().enumerate() {
        let Some(text) = entry.as_deref() else {
            continue;
        };
        if let Some(object) = messages.get_mut(i).and_then(|m| m.as_object_mut()) {
            object.insert(
                "reasoning_content".to_string(),
                serde_json::Value::String(text.to_string()),
            );
        }
    }
}

/// Injects the per-message `reasoning_details` list into the serialized request
/// body (`body["messages"][i]["reasoning_details"] = [...]`).
///
/// Replayed regardless of `reasoning_passback`: only gateways that emit the list
/// (OpenRouter / vLLM / Gemini-via-OpenAI) ever see it, and losing it breaks
/// their thinking round-trip.
fn inject_reasoning_details(body: &mut serde_json::Value, details: &[Option<serde_json::Value>]) {
    let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for (i, entry) in details.iter().enumerate() {
        let Some(details) = entry else {
            continue;
        };
        if let Some(object) = messages.get_mut(i).and_then(|m| m.as_object_mut()) {
            object.insert(
                "reasoning_details".to_string(),
                request_reasoning_details(details),
            );
        }
    }
}

/// Copies a provider `reasoning_details` list for a request, dropping the
/// streaming `index` of every detail.
///
/// Strict OpenAI-compatible endpoints reject a replayed streaming index in the
/// message history, while the block order and the supported payload fields
/// (`id` / `type` / `data` / `text` / `format`) must survive. The metadata keeps
/// the index: only the request copy is stripped.
fn request_reasoning_details(details: &serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Array(items) = details else {
        return details.clone();
    };
    serde_json::Value::Array(
        items
            .iter()
            .map(|item| match item {
                serde_json::Value::Object(object) if object.contains_key("index") => {
                    let mut object = object.clone();
                    object.remove("index");
                    serde_json::Value::Object(object)
                }
                other => other.clone(),
            })
            .collect(),
    )
}

/// Replays provider tool signatures on the matching function calls
/// (`body["messages"][i]["tool_calls"][j]["function"]["thought_signature"]`).
///
/// `async-openai`'s `FunctionCall` has no such field, and the typed conversion is
/// not 1:1, so the pairs are matched by call id.
fn inject_tool_signatures(body: &mut serde_json::Value, signatures: &[(String, String)]) {
    if signatures.is_empty() {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for message in messages.iter_mut() {
        let Some(tool_calls) = message.get_mut("tool_calls").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for call in tool_calls.iter_mut() {
            let Some(id) = call.get("id").and_then(|id| id.as_str()) else {
                continue;
            };
            let Some((_, signature)) = signatures.iter().find(|(call_id, _)| call_id == id) else {
                continue;
            };
            if let Some(function) = call.get_mut("function").and_then(|f| f.as_object_mut()) {
                function.insert(
                    "thought_signature".to_string(),
                    serde_json::Value::String(signature.clone()),
                );
            }
        }
    }
}

/// Applies prompt-cache markers to the serialized request body.
///
/// Two passes, mirroring Java `OpenAIMessageConverter#applyCacheControlFromMetadata`
/// followed by `OpenAIBaseFormatter#applyAutomaticCacheControl`:
///
/// 1. a message whose metadata asked for caching (`_cache_control = true`) always
///    gets a marker, regardless of the request-level option;
/// 2. when the caller opted in (`GenerateOptions::cache_control == Some(true)`)
///    the final message and every system message without an explicit directive
///    are marked too, capped at [`MAX_CACHE_MARKERS`] markers per request.
fn apply_cache_control(
    body: &mut serde_json::Value,
    directives: &[Option<bool>],
    automatic: Option<bool>,
) {
    let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for (index, directive) in directives.iter().enumerate() {
        if *directive != Some(true) {
            continue;
        }
        if let Some(message) = messages.get_mut(index) {
            set_cache_control_on_content(message);
        }
    }
    if automatic != Some(true) || messages.is_empty() {
        return;
    }
    let mut marker_count = count_cache_markers(messages);
    if marker_count > MAX_CACHE_MARKERS {
        diagnostics::warn(
            "cache_markers_over_limit",
            CACHE_CONTROL_FIELD,
            format!(
                "request already carries {marker_count} cache markers; the provider only uses the last {MAX_CACHE_MARKERS}, so automatic markers are skipped"
            ),
        );
        return;
    }
    // Walk backwards from the tail: system messages, messages with no cacheable content and
    // messages explicitly marked `_cache_control = false` (e.g. the harness's trailing
    // projections) are skipped, and an explicit `true` stops the walk because the breakpoint
    // already sits there. Otherwise the last durable message is marked so the cached prefix
    // stays reusable across turns (#4555).
    let mut candidates: Vec<usize> = Vec::new();
    for index in (0..messages.len()).rev() {
        let message = &messages[index];
        if message.get("role").and_then(|role| role.as_str()) == Some("system") {
            continue;
        }
        if !has_cacheable_content(message) {
            continue;
        }
        match directives.get(index).copied().flatten() {
            Some(true) => break,
            Some(false) => continue,
            None => {
                candidates.push(index);
                break;
            }
        }
    }
    for (index, message) in messages.iter().enumerate() {
        if message.get("role").and_then(|role| role.as_str()) == Some("system")
            && has_cacheable_content(message)
        {
            candidates.push(index);
        }
    }
    for index in candidates {
        if marker_count >= MAX_CACHE_MARKERS {
            break;
        }
        if directives.get(index).copied().flatten().is_some() {
            continue;
        }
        if message_has_cache_marker(&messages[index]) {
            continue;
        }
        set_cache_control_on_content(&mut messages[index]);
        marker_count += 1;
    }
}

/// Places a `cache_control` marker on the final content part of a wire message,
/// converting string content into a single text part when required.
///
/// Mirrors `OpenAIBaseFormatter#setCacheControlOnContent`: an existing marker is
/// preserved (never overwritten).
fn set_cache_control_on_content(message: &mut serde_json::Value) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    match object.get_mut("content") {
        Some(serde_json::Value::String(text)) => {
            // An empty string has no cacheable content: do not turn it into a marked part.
            if text.is_empty() {
                return;
            }
            let mut part = serde_json::json!({ "type": "text", "text": text.clone() });
            if let Some(part_object) = part.as_object_mut() {
                part_object.insert(CACHE_CONTROL_FIELD.to_string(), ephemeral_cache_control());
            }
            *object.get_mut("content").expect("content") = serde_json::Value::Array(vec![part]);
        }
        Some(serde_json::Value::Array(parts)) => {
            let Some(part) = parts.iter_mut().rev().find(|part| part_is_cacheable(part)) else {
                return;
            };
            if !has_cache_marker(part) {
                if let Some(part_object) = part.as_object_mut() {
                    part_object.insert(CACHE_CONTROL_FIELD.to_string(), ephemeral_cache_control());
                }
            }
        }
        _ => {}
    }
}

/// A content part can carry `cache_control` unless it is an empty text part.
fn part_is_cacheable(part: &serde_json::Value) -> bool {
    match part.get("text") {
        None => true,
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// Whether a serialized message carries anything a cache marker could attach to.
fn has_cacheable_content(message: &serde_json::Value) -> bool {
    match message.get("content") {
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        Some(serde_json::Value::Array(parts)) => parts.iter().rev().any(part_is_cacheable),
        _ => false,
    }
}

fn ephemeral_cache_control() -> serde_json::Value {
    serde_json::json!({ "type": "ephemeral" })
}

fn has_cache_marker(part: &serde_json::Value) -> bool {
    part.get(CACHE_CONTROL_FIELD)
        .is_some_and(|value| !value.is_null())
}

fn message_has_cache_marker(message: &serde_json::Value) -> bool {
    message
        .get("content")
        .and_then(|content| content.as_array())
        .is_some_and(|parts| parts.iter().any(has_cache_marker))
}

/// Counts the content parts already carrying a marker.
fn count_cache_markers(messages: &[serde_json::Value]) -> usize {
    messages
        .iter()
        .filter_map(|message| message.get("content").and_then(|c| c.as_array()))
        .flatten()
        .filter(|part| has_cache_marker(part))
        .count()
}

fn to_request_tools(tools: Vec<ToolSchema>) -> Option<Vec<ChatCompletionTools>> {
    if tools.is_empty() {
        return None;
    }
    Some(
        tools
            .into_iter()
            .map(|t| {
                let parameters = if t.parameters.is_empty() {
                    None
                } else {
                    // Inline local `$ref`/`$defs` before sending: many OpenAI-compatible
                    // endpoints reject or misread shared-type definition blocks (#4728).
                    Some(schema_flatten::flatten(&serde_json::Value::Object(
                        t.parameters,
                    )))
                };
                let description = if t.description.is_empty() {
                    None
                } else {
                    Some(t.description)
                };
                ChatCompletionTools::Function(ChatCompletionTool {
                    function: FunctionObject {
                        name: t.name,
                        description,
                        parameters,
                        strict: t.strict,
                    },
                })
            })
            .collect(),
    )
}

fn to_tool_choice(tc: &ToolChoice) -> Option<ChatCompletionToolChoiceOption> {
    match tc {
        ToolChoice::Auto => Some(ChatCompletionToolChoiceOption::Mode(
            ToolChoiceOptions::Auto,
        )),
        ToolChoice::None => Some(ChatCompletionToolChoiceOption::Mode(
            ToolChoiceOptions::None,
        )),
        ToolChoice::Required => Some(ChatCompletionToolChoiceOption::Mode(
            ToolChoiceOptions::Required,
        )),
        ToolChoice::Specific { tool_name } => Some(ChatCompletionToolChoiceOption::Function(
            ChatCompletionNamedToolChoice {
                function: FunctionName {
                    name: tool_name.clone(),
                },
            },
        )),
    }
}

fn to_reasoning_effort(s: &str) -> Option<ReasoningEffort> {
    match s.trim().to_ascii_lowercase().as_str() {
        "none" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" | "x-high" => Some(ReasoningEffort::Xhigh),
        _ => None,
    }
}

fn to_response_format(
    rf: &ResponseFormat,
    strict_default: Option<bool>,
) -> Option<OaiResponseFormat> {
    match rf.format_type.as_str() {
        "json_object" => Some(OaiResponseFormat::JsonObject),
        "json_schema" => {
            let js = rf.json_schema.as_ref()?;
            let name = js
                .name
                .clone()
                .unwrap_or_else(|| "output_schema".to_string());
            // A schema-level `strict` always wins; the model-level default only fills
            // the gap when the request schema leaves it unset (Java `applyStrictJsonSchemaDefault`).
            let strict = js.strict.or(strict_default);
            Some(OaiResponseFormat::JsonSchema {
                json_schema: ResponseFormatJsonSchema {
                    name,
                    schema: serde_json::Value::Object(js.schema.clone()),
                    strict,
                    // MODEL-17: the schema description is forwarded verbatim.
                    description: js.description.clone(),
                },
            })
        }
        _ => None,
    }
}

/// A partial tool call accumulated from streamed fragments keyed by `index`.
#[derive(Default)]
struct ToolCallFragment {
    id: String,
    name: String,
    arguments: String,
    /// OpenRouter / Gemini-via-OpenAI tool signature (`thought_signature`).
    thought_signature: Option<String>,
}

impl ToolCallFragment {
    /// Keeps the first non-empty call id. A provider that repeats the id on
    /// every fragment must not have it overwritten by a later blank one, and a
    /// stray different id is not a reason to lose the call's identity.
    fn merge_id(&mut self, id: &str) {
        if self.id.is_empty() && !id.trim().is_empty() {
            self.id = id.to_string();
        }
    }

    /// Merges one streamed name fragment.
    ///
    /// Providers send the name once, but some gateways repeat a cumulative
    /// snapshot on every fragment and others split the name itself (`get_`,
    /// `weather`). A blank fragment after the name — seen on gateways that emit
    /// `"name": ""` on argument continuations — must not erase it (#1237).
    fn merge_name(&mut self, name: &str) {
        if name.trim().is_empty() {
            return;
        }
        if self.name.is_empty() {
            self.name = name.to_string();
        } else if self.name == name {
            // Repeated full name.
        } else if name.starts_with(&self.name) {
            // Cumulative snapshot: the new fragment carries the prefix plus more.
            self.name = name.to_string();
        } else if self.name.starts_with(name) {
            // A shorter/older snapshot of a name we already have in full.
        } else if self.arguments.is_empty() {
            // The provider streams the name itself in pieces.
            self.name.push_str(name);
        }
    }
}

/// Borrows a non-blank field, treating whitespace-only values as absent.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

/// Stand-in id for a tool call the provider delivered without one (#4167).
///
/// Gateways that drop `id` used to leave the block with an empty id: the
/// assistant tool call and its tool result then could not be paired, and replaying
/// the conversation sends `tool_call_id: ""`, which OpenAI rejects. The value is
/// generated once, when the accumulated call is flushed, so the streaming events
/// and the persisted message carry the same id.
fn synthetic_tool_call_id() -> String {
    format!("tool_call_{}", uuid::Uuid::new_v4().simple())
}

/// Returns the provider's call id, or a stand-in when the provider omitted it.
fn resolve_tool_call_id(id: &str) -> String {
    if id.trim().is_empty() {
        synthetic_tool_call_id()
    } else {
        id.to_string()
    }
}

/// A single SSE chunk from an OpenAI-compatible streaming response, decoded with
/// an extra `reasoning_content` field so thinking deltas (e.g. DeepSeek/O1) can
/// be surfaced incrementally. Serde ignores any other unknown fields.
#[derive(Debug, Deserialize)]
struct OpenAiStreamChunk {
    #[serde(default)]
    id: String,
    #[serde(default)]
    choices: Vec<OpenAiStreamChoice>,
    #[serde(default)]
    usage: Option<CompletionUsage>,
    /// In-band failure frame (a bare `{"error": {...}}`), sent by a relay that
    /// already answered `200 OK` and therefore cannot change the status code.
    #[serde(default)]
    error: Option<OpenAiChoiceError>,
}

#[derive(Debug, Deserialize)]
struct OpenAiStreamChoice {
    #[serde(default)]
    delta: OpenAiStreamDelta,
    /// Kept as the raw string on purpose: relays report values the OpenAI schema
    /// does not define (`error`, `sensitive`, ...), and decoding into the strict
    /// `FinishReason` enum failed the whole chunk (and with it the turn) on them.
    #[serde(default)]
    finish_reason: Option<String>,
    /// The relay's own failure object, in OpenRouter's mid-stream shape where the
    /// cause sits beside `"finish_reason": "error"`.
    #[serde(default)]
    error: Option<OpenAiChoiceError>,
}

/// An error object attached to a relayed response instead of an HTTP status.
///
/// OpenRouter documents the mid-stream shape as
/// `{"code": 502, "message": "...", "metadata": {"error_type": "provider_unavailable"}}`;
/// plain error frames carry the same object at the top level. `code` is a number
/// when the relay kept the upstream status and a string (`rate_limit_exceeded`)
/// when it only has the symbolic code.
#[derive(Debug, Deserialize, Default)]
struct OpenAiChoiceError {
    #[serde(default)]
    code: Option<serde_json::Value>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default, alias = "error_type")]
    r#type: Option<String>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

impl OpenAiChoiceError {
    /// HTTP status the relay attached, when it kept one.
    fn status(&self) -> Option<u16> {
        match self.code.as_ref()? {
            serde_json::Value::Number(value) => value.as_u64().and_then(|v| u16::try_from(v).ok()),
            serde_json::Value::String(value) => value.trim().parse().ok(),
            _ => None,
        }
    }

    /// Symbolic code (`rate_limit_exceeded`, `provider_unavailable`, ...).
    fn code_text(&self) -> Option<String> {
        match self.code.as_ref()? {
            serde_json::Value::String(value) => Some(value.clone()),
            other => Some(other.to_string()),
        }
    }

    /// Provider error type, from the object itself or its metadata.
    fn error_type(&self) -> Option<String> {
        non_empty(self.r#type.as_deref())
            .map(str::to_string)
            .or_else(|| {
                self.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("error_type"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
    }

    fn text(&self) -> String {
        non_empty(self.message.as_deref())
            .map(str::to_string)
            .unwrap_or_else(|| "the provider reported an error".to_string())
    }
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiStreamDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    /// OpenRouter / vLLM / Gemini-via-OpenAI reasoning detail objects.
    #[serde(default)]
    reasoning_details: Option<serde_json::Value>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiToolCallChunk>>,
}

/// A streamed tool-call fragment.
///
/// `async-openai`'s chunk type drops `thought_signature`, which OpenRouter /
/// Gemini-via-OpenAI send on the function object; it is captured here so it can
/// be replayed (MODEL-05).
#[derive(Debug, Deserialize, Default)]
struct OpenAiToolCallChunk {
    /// Slot this fragment belongs to. Optional: a provider that streams a single
    /// call (or a gateway that simply never sends `index`) omits it, and a
    /// `#[serde(default)] u32` then dropped *every* fragment into slot 0, so two
    /// calls' arguments were concatenated into `{...}{...}`.
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<OpenAiFunctionChunk>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiFunctionChunk {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
    #[serde(default, alias = "thoughtSignature")]
    thought_signature: Option<String>,
}

impl OpenAiStreamDelta {
    /// Reasoning text carried by this chunk, from either the OpenAI-style
    /// `reasoning_content` field (DeepSeek/O1) or the `reasoning` field used by
    /// some gateways (e.g. opencode zen). Whichever is present wins.
    fn reasoning_text(&self) -> Option<&str> {
        reasoning_text_from(self.reasoning_content.as_deref(), self.reasoning.as_deref())
    }
}

/// Shared reasoning-field resolution for both streaming deltas and
/// non-streaming completions: prefers `reasoning_content` (DeepSeek/O1) and
/// falls back to `reasoning` (some OpenAI-compatible gateways). Empty strings
/// are treated as absent so a present-but-blank field does not emit an empty
/// thinking block.
fn reasoning_text_from<'a>(
    reasoning_content: Option<&'a str>,
    reasoning: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(r) = reasoning_content {
        if !r.is_empty() {
            return Some(r);
        }
    }
    if let Some(r) = reasoning {
        if !r.is_empty() {
            return Some(r);
        }
    }
    None
}

/// Maps OpenAI completion usage onto the core [`ChatUsage`]. Shared by the
/// streaming accumulator and the non-streaming mapper so the two paths cannot
/// drift (`cached_tokens` / `reasoning_tokens` are subsets of `input_tokens` /
/// `output_tokens` when reported). Completions has no prompt-cache-write
/// concept, so `cache_creation_tokens` stays 0.
fn usage_from_completion(usage: &CompletionUsage) -> ChatUsage {
    ChatUsage {
        input_tokens: usage.prompt_tokens as u64,
        output_tokens: usage.completion_tokens as u64,
        cached_tokens: usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0) as u64,
        reasoning_tokens: usage
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0) as u64,
        ..Default::default()
    }
}

/// Builds a [`ToolUseBlock`] from a fully-assembled tool call.
///
/// When the arguments never formed a JSON object (invalid JSON, a bare string, or
/// two calls concatenated) the raw text is kept in `content` **and** the block is
/// flagged with [`ToolUseBlock::METADATA_MALFORMED_ARGUMENTS`], so the acting phase
/// refuses it instead of running the tool with `{}` and losing the error. An empty
/// `{}` argument object is a valid no-argument call and is not flagged.
///
/// `thought_signature` (OpenRouter / Gemini-via-OpenAI) is persisted under
/// [`ToolUseBlock::METADATA_THOUGHT_SIGNATURE`] so later turns can replay it.
fn tool_use_block(
    id: String,
    name: String,
    arguments: &str,
    thought_signature: Option<String>,
) -> ToolUseBlock {
    let input = parse_arguments(arguments);
    let mut tool_use = ToolUseBlock::new(id, name, input);
    if !arguments.trim().is_empty() && !is_json_object(arguments) {
        tool_use.content = Some(arguments.to_string());
        tool_use.metadata.insert(
            ToolUseBlock::METADATA_MALFORMED_ARGUMENTS.to_string(),
            serde_json::json!(true),
        );
    }
    if let Some(signature) = thought_signature.filter(|signature| !signature.is_empty()) {
        tool_use.metadata.insert(
            ToolUseBlock::METADATA_THOUGHT_SIGNATURE.to_string(),
            serde_json::Value::String(signature),
        );
    }
    tool_use
}

/// Builds a thinking block from a reasoning text and/or `reasoning_details`.
///
/// Mirrors Java's `OpenAIResponseParser` (thinking first: `reasoning_content` +
/// `reasoning_details`): the text is the model's visible reasoning, while the
/// details list is preserved verbatim under
/// [`ThinkingBlock::METADATA_REASONING_DETAILS`] for replay.
fn thinking_block(
    text: Option<&str>,
    details: Option<&serde_json::Value>,
) -> Option<ThinkingBlock> {
    let text = text.filter(|text| !text.is_empty());
    let details = details.filter(|details| !details.is_null());
    if text.is_none() && details.is_none() {
        return None;
    }
    let mut block = ThinkingBlock::new(text.unwrap_or_default());
    if let Some(details) = details {
        block.metadata.get_or_insert_with(JsonMap::new).insert(
            ThinkingBlock::METADATA_REASONING_DETAILS.to_string(),
            details.clone(),
        );
    }
    Some(block)
}

/// Incremental stream decoder: emits one [`ChatResponse`] per SSE chunk for
/// text/thinking deltas (true token-by-token streaming) while accumulating
/// tool-call fragments, usage and finish reason across chunks. The accumulated
/// tool calls / usage are flushed as a single final [`ChatResponse`] when the
/// underlying stream ends.
#[derive(Default)]
struct StreamIncrementer {
    id: String,
    tool_calls: BTreeMap<u32, ToolCallFragment>,
    /// Slot of the fragment currently being streamed, so an `index`-less
    /// continuation fragment lands on its own call instead of slot 0.
    last_tool_index: Option<u32>,
    usage: Option<ChatUsage>,
    finish_reason: Option<String>,
    /// Whether any chunk delivered text/thinking content. It is what tells an empty stream
    /// apart from one that was cut off after producing output (#4469).
    saw_increment: bool,
    /// Whether any chunk carried `delta.refusal`. A refusal is rendered as text, so without
    /// this flag neither the caller nor a host could tell a refusal from an ordinary answer.
    saw_refusal: bool,
}

impl StreamIncrementer {
    /// Resolves the accumulation slot of one streamed fragment.
    ///
    /// With an explicit `index` the slot is the provider's. Without one, the
    /// fragment is merged into the call currently being streamed when it can
    /// still complete it — an id-only fragment after a name, a name-only
    /// fragment after an id, arguments, or a repeated/cumulative name. Only a
    /// fragment that cannot belong to the current call (a different id, or a
    /// different name on a call that already has both) opens a new slot. This is
    /// the same "merge into the owning call" contract the DashScope and
    /// Anthropic accumulators implement.
    fn tool_call_slot(&mut self, chunk: &OpenAiToolCallChunk) -> u32 {
        if let Some(index) = chunk.index {
            self.last_tool_index = Some(index);
            return index;
        }
        let id = non_empty(chunk.id.as_deref());
        let name = non_empty(
            chunk
                .function
                .as_ref()
                .and_then(|function| function.name.as_deref()),
        );
        // A repeated id identifies its call even when fragments arrive out of
        // order and the provider never sends an index.
        if let Some(id) = id {
            if let Some(slot) = self
                .tool_calls
                .iter()
                .find_map(|(slot, fragment)| (fragment.id == id).then_some(*slot))
            {
                self.last_tool_index = Some(slot);
                return slot;
            }
        }
        // Merge into the call being streamed when this fragment can complete it.
        // The checks are deliberately asymmetric: a name-less continuation must
        // not take a *different* id (that is a new call), while a late name may
        // still land on a call that already streamed its id and arguments.
        if let Some(last) = self.last_tool_index {
            if let Some(fragment) = self.tool_calls.get(&last) {
                let merge = match (id, name) {
                    // The matching-id case returned above, so an id here is new.
                    (Some(_), Some(name)) => {
                        fragment.id.is_empty()
                            && (fragment.name.is_empty() || fragment.name == name)
                    }
                    (Some(_), None) => fragment.id.is_empty(),
                    (None, Some(name)) => {
                        // A fragment that still has no arguments cannot be the
                        // continuation of a different, already-started call.
                        fragment.name.is_empty()
                            || fragment.name == name
                            || fragment.arguments.is_empty()
                    }
                    (None, None) => true,
                };
                if merge {
                    return last;
                }
            }
        }
        if id.is_some() || name.is_some() {
            let next = self
                .tool_calls
                .keys()
                .next_back()
                .map(|last| last + 1)
                .unwrap_or(0);
            self.last_tool_index = Some(next);
            return next;
        }
        self.last_tool_index.unwrap_or(0)
    }
    /// Consumes one chunk, returning a `ChatResponse` carrying only the
    /// incremental text/thinking content of this chunk (or `None` when the chunk
    /// carries no incremental content, e.g. an empty usage-only chunk).
    fn accumulate(
        &mut self,
        chunk: &OpenAiStreamChunk,
    ) -> Option<agentscope_core::model::ChatResponse> {
        if self.id.is_empty() && !chunk.id.is_empty() {
            self.id = chunk.id.clone();
        }
        let mut blocks: Vec<ContentBlock> = Vec::new();
        for choice in &chunk.choices {
            let delta = &choice.delta;
            if let Some(content) = &delta.content {
                if !content.is_empty() {
                    blocks.push(ContentBlock::Text(TextBlock::new(content.clone())));
                }
            }
            if let Some(thinking) =
                thinking_block(delta.reasoning_text(), delta.reasoning_details.as_ref())
            {
                blocks.push(ContentBlock::Thinking(thinking));
            }
            if let Some(refusal) = &delta.refusal {
                if !refusal.is_empty() {
                    blocks.push(ContentBlock::Text(TextBlock::new(refusal.clone())));
                    self.saw_refusal = true;
                }
            }
            if let Some(tool_calls) = &delta.tool_calls {
                for tc in tool_calls {
                    let slot = self.tool_call_slot(tc);
                    let frag = self.tool_calls.entry(slot).or_default();
                    if let Some(id) = &tc.id {
                        frag.merge_id(id);
                    }
                    if let Some(function) = &tc.function {
                        if let Some(name) = &function.name {
                            frag.merge_name(name);
                        }
                        if let Some(args) = &function.arguments {
                            frag.arguments.push_str(args);
                        }
                        if let Some(signature) = &function.thought_signature {
                            frag.thought_signature = Some(signature.clone());
                        }
                    }
                }
            }
            if let Some(reason) = &choice.finish_reason {
                if !is_known_finish_reason(reason) {
                    tracing::warn!(
                        finish_reason = %reason,
                        "non-standard finish reason; the response is treated as a normal stop"
                    );
                }
                self.finish_reason = Some(reason.clone());
            }
        }
        if let Some(usage) = &chunk.usage {
            let incoming = usage_from_completion(usage);
            self.usage = Some(usage::merge_non_zero(
                &self.usage.unwrap_or_default(),
                &incoming,
            ));
        }
        if blocks.is_empty() {
            None
        } else {
            self.saw_increment = true;
            Some(agentscope_core::model::ChatResponse::new(
                self.id.clone(),
                blocks,
                ChatUsage::default(),
                None,
                None,
            ))
        }
    }

    /// Flushes the accumulated tool calls, usage and finish reason into a final
    /// [`ChatResponse`]. Returns `None` when nothing was accumulated.
    ///
    /// A tool call whose name never arrived is an error rather than a nameless
    /// [`ToolUseBlock`]: the acting phase would only report `Tool not found: `
    /// much later, and the streaming `null` name is a provider bug worth naming
    /// (#1237).
    fn into_final(self) -> Option<Result<agentscope_core::model::ChatResponse>> {
        // A stream that already delivered text to the caller and then ended without naming how
        // it finished was cut off upstream: a proxy closing the SSE body mid-answer is otherwise
        // indistinguishable from a completed call, so the truncated answer would be persisted and
        // never retried (#4469). A stream that only accumulated tool-call fragments is left to
        // the existing flush (a call without a name is its own error), a usage-only tail is a
        // legitimate ending for some providers, and a stream that produced nothing is a no-op.
        if self.saw_increment && self.finish_reason.is_none() && self.usage.is_none() {
            return Some(Err(truncated_stream()));
        }
        let mut blocks: Vec<ContentBlock> = Vec::new();
        for fragment in self.tool_calls.values() {
            if fragment.name.trim().is_empty() {
                return Some(Err(agentscope_core::Error::Model(format!(
                    "the model streamed a tool call without a name (id {:?}, arguments {:?}); \
                     the call cannot be dispatched",
                    fragment.id, fragment.arguments
                ))));
            }
            blocks.push(ContentBlock::ToolUse(tool_use_block(
                resolve_tool_call_id(&fragment.id),
                fragment.name.clone(),
                &fragment.arguments,
                fragment.thought_signature.clone(),
            )));
        }
        if blocks.is_empty() && self.usage.is_none() {
            return None;
        }
        Some(Ok(agentscope_core::model::ChatResponse::new(
            self.id,
            blocks,
            self.usage.unwrap_or_default(),
            refusal_metadata(self.saw_refusal),
            self.finish_reason,
        )))
    }
}

/// The finish reasons the OpenAI schema defines. Anything else (`error`,
/// `sensitive`, ...) is a provider extension: it is carried through verbatim and
/// only logged, so a silently different termination is at least visible.
fn is_known_finish_reason(reason: &str) -> bool {
    matches!(
        reason.to_ascii_lowercase().as_str(),
        "stop" | "length" | "tool_calls" | "content_filter" | "function_call"
    )
}

/// The in-band failure carried by one choice, if any.
fn choice_failure(error: Option<&OpenAiChoiceError>, finish_reason: Option<&str>) -> Option<Error> {
    if let Some(error) = error {
        return Some(in_band_error(error));
    }
    finish_reason
        .is_some_and(|reason| reason.eq_ignore_ascii_case("error"))
        .then(bare_error_finish_reason)
}

/// The in-band failure carried by one streamed chunk, if any.
///
/// Relays that already sent `200 OK` cannot change the status code, so a failed
/// generation arrives as an error object (top level or inside the choice) or as
/// a bare `"finish_reason": "error"`. Surfacing it here turns the call into a
/// normal retryable model failure instead of accumulating half an answer.
fn chunk_failure(chunk: &OpenAiStreamChunk) -> Option<Error> {
    if let Some(error) = &chunk.error {
        return Some(in_band_error(error));
    }
    chunk
        .choices
        .iter()
        .find_map(|choice| choice_failure(choice.error.as_ref(), choice.finish_reason.as_deref()))
}

/// Maps an in-band error object onto the core error the agent loop retries on.
///
/// The real status travels inside the payload, so retry decisions follow it: a
/// relayed 429/499/5xx retries, a relayed 4xx does not. Without a status the named
/// cause still decides (`invalid_request_error` stays permanent); an unrecognised
/// cause is a mid-stream upstream loss and is retried like a dropped connection.
fn in_band_error(error: &OpenAiChoiceError) -> Error {
    let message = error.text();
    match error.status() {
        Some(status) => ModelError::from_parts(
            "openai",
            status,
            message,
            error.error_type(),
            error.code_text(),
        )
        .to_core(),
        None => {
            let mut err =
                ModelError::from_parts("openai", 0, message, error.error_type(), error.code_text());
            if matches!(err.kind, ErrorKind::Unknown) {
                err.kind = ErrorKind::Network;
            }
            err.to_core()
        }
    }
}

/// A bare `"finish_reason": "error"` without an error object: the relay lost the
/// upstream mid-stream. Treated as a dropped connection so the call is retried.
fn bare_error_finish_reason() -> Error {
    let mut err = ModelError::new(
        "openai",
        0,
        "the model stream ended with finish_reason 'error'",
    );
    err.kind = ErrorKind::Network;
    err.log();
    err.to_core()
}

/// A stream that delivered output and then closed without a `finish_reason`: the upstream
/// connection was cut mid-answer. Treated like a dropped connection so the call is retried.
fn truncated_stream() -> Error {
    let mut err = ModelError::new("openai", 0, "the model stream ended before a finish_reason");
    err.kind = ErrorKind::Network;
    err.log();
    err.to_core()
}

fn parse_arguments(args: &str) -> JsonMap {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Whether `args` parses as a JSON object (an empty `{}` included).
fn is_json_object(args: &str) -> bool {
    matches!(
        serde_json::from_str::<serde_json::Value>(args),
        Ok(serde_json::Value::Object(_))
    )
}

/// A single non-streaming chat completion (`stream: false`).
///
/// Decoded with the extra `reasoning_content` / `reasoning` fields that the
/// stock `CreateChatCompletionResponse` cannot represent, so the non-streaming
/// path surfaces thinking exactly like the streaming path does.
#[derive(Debug, Deserialize)]
struct OpenAiCompletionResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    choices: Vec<OpenAiCompletionChoice>,
    #[serde(default)]
    usage: Option<CompletionUsage>,
    /// Top-level in-band failure object (see [`OpenAiChoiceError`]).
    #[serde(default)]
    error: Option<OpenAiChoiceError>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiCompletionChoice {
    #[serde(default)]
    message: OpenAiCompletionMessage,
    #[serde(default)]
    finish_reason: Option<String>,
    #[serde(default)]
    error: Option<OpenAiChoiceError>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiCompletionMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    reasoning_details: Option<serde_json::Value>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiCompletionToolCall>>,
}

/// A non-streaming tool call decoded with the extra `thought_signature` field.
#[derive(Debug, Deserialize, Default)]
struct OpenAiCompletionToolCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: OpenAiCompletionFunction,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiCompletionFunction {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
    #[serde(default, alias = "thoughtSignature")]
    thought_signature: Option<String>,
}

/// Maps a non-streaming completion onto the core [`ChatResponse`].
///
/// Field mapping intentionally mirrors [`StreamIncrementer`]: thinking first,
/// then text, then refusal (rendered as text, as on the streaming path), then
/// tool calls. The first choice wins — the agent loop never requests `n > 1`.
/// Custom (non-function) tool calls are skipped because core only models
/// function tools; they are rare and not used by any supported backend.
fn completion_to_response(
    response: OpenAiCompletionResponse,
) -> Result<agentscope_core::model::ChatResponse> {
    if let Some(error) = &response.error {
        return Err(in_band_error(error));
    }
    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut saw_refusal = false;
    for choice in &response.choices {
        if let Some(err) = choice_failure(choice.error.as_ref(), choice.finish_reason.as_deref()) {
            return Err(err);
        }
        let message = &choice.message;
        if let Some(thinking) = thinking_block(
            reasoning_text_from(
                message.reasoning_content.as_deref(),
                message.reasoning.as_deref(),
            ),
            message.reasoning_details.as_ref(),
        ) {
            blocks.push(ContentBlock::Thinking(thinking));
        }
        if let Some(content) = &message.content {
            if !content.is_empty() {
                blocks.push(ContentBlock::Text(TextBlock::new(content.clone())));
            }
        }
        if let Some(refusal) = &message.refusal {
            if !refusal.is_empty() {
                blocks.push(ContentBlock::Text(TextBlock::new(refusal.clone())));
                saw_refusal = true;
            }
        }
        for call in message.tool_calls.iter().flatten() {
            blocks.push(ContentBlock::ToolUse(tool_use_block(
                resolve_tool_call_id(&call.id),
                call.function.name.clone(),
                &call.function.arguments,
                call.function.thought_signature.clone(),
            )));
        }
        if let Some(reason) = &choice.finish_reason {
            if !is_known_finish_reason(reason) {
                tracing::warn!(
                    finish_reason = %reason,
                    "non-standard finish reason; the response is treated as a normal stop"
                );
            }
            finish_reason = Some(reason.clone());
        }
    }
    let usage = response
        .usage
        .as_ref()
        .map(usage_from_completion)
        .unwrap_or_default();
    Ok(agentscope_core::model::ChatResponse::new(
        response.id,
        blocks,
        usage,
        refusal_metadata(saw_refusal),
        finish_reason,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::{
        Base64Source, ContentBlock, ImageBlock, Msg, MsgRole, TextBlock, ToolResultBlock,
        ToolUseBlock,
    };

    fn sample_msg() -> Msg {
        Msg::builder()
            .role(MsgRole::User)
            .text_content("hello")
            .build()
    }

    #[test]
    fn user_message_converts_to_user_role() {
        let msgs = to_request_messages(vec![sample_msg()], false).messages;
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            ChatCompletionRequestMessage::User(u) => {
                let text = match &u.content {
                    ChatCompletionRequestUserMessageContent::Text(t) => t.clone(),
                    _ => String::new(),
                };
                assert_eq!(text, "hello");
            }
            _ => panic!("expected user message"),
        }
    }

    #[test]
    fn user_image_becomes_data_url_part() {
        let msg = Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("look")),
            ContentBlock::Image(ImageBlock::new(agentscope_core::message::Source::Base64(
                Base64Source::new("image/png", "iVBORw0KGgo="),
            ))),
        ]);
        let (req, _) = build_request(
            "gpt-4o".into(),
            vec![msg],
            vec![],
            GenerateOptions::default(),
            false,
            None,
            None,
        );
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["messages"][0]["content"][0]["text"], "look");
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
    }

    #[test]
    fn multi_agent_formatter_merges_agent_turns_into_one_history_message() {
        // Java `OpenAIMultiAgentFormatter` / `OpenAIConversationMerger`: every
        // run of plain agent messages collapses into one `<history>` user
        // message (only the first run carries the prompt), while system messages
        // and tool sequences keep their ordinary mapping. The selector itself
        // must never reach the wire.
        let named = |text: &str, name: &str| {
            Msg::builder()
                .role(MsgRole::Assistant)
                .name(name)
                .text_content(text)
                .build()
        };
        let messages = vec![
            Msg::system("be helpful"),
            named("hello", "Alice"),
            named("hi there", "Bob"),
            Msg::tool("call-1", "search", "42"),
            named("done", "Alice"),
        ];
        let mut options = GenerateOptions::default();
        options.additional_body_params.insert(
            crate::common::MULTI_AGENT_FORMATTER_KEY.to_string(),
            serde_json::json!(true),
        );

        let (req, _) = build_request(
            "gpt-4o".into(),
            messages,
            vec![],
            options,
            false,
            None,
            None,
        );
        let body = serde_json::to_value(&req).unwrap();
        let wire = body["messages"].as_array().expect("messages array");

        assert_eq!(
            wire[0]["role"], "system",
            "system stays individual: {body:?}"
        );
        let first_history = wire[1]["content"].as_str().expect("history text");
        assert!(
            first_history.starts_with(crate::common::DEFAULT_CONVERSATION_HISTORY_PROMPT),
            "the first agent group carries the prompt: {first_history:?}"
        );
        assert!(first_history.contains("Alice: hello"));
        assert!(first_history.contains("Bob: hi there"));
        assert!(first_history.contains(crate::common::HISTORY_START_TAG));
        assert!(first_history.contains(crate::common::HISTORY_END_TAG));

        let last = wire.last().expect("last message");
        assert_eq!(last["role"], "user");
        let last_text = last["content"].as_str().unwrap_or_default();
        assert!(
            last_text.contains("Alice: done"),
            "the run after the tool sequence merges as well: {body:?}"
        );
        assert!(
            !last_text.contains(crate::common::DEFAULT_CONVERSATION_HISTORY_PROMPT),
            "only the first agent group carries the prompt"
        );
        assert!(
            !body.to_string().contains("multiAgentFormatter"),
            "the selector leaked into the body: {body:?}"
        );
    }

    #[test]
    #[allow(deprecated)]
    fn reasoning_model_drops_unsupported_sampling_params() {
        let options = GenerateOptions {
            temperature: Some(0.7),
            top_p: Some(0.9),
            frequency_penalty: Some(0.1),
            seed: Some(7),
            max_tokens: Some(100),
            ..Default::default()
        };
        let (req, _) = build_request(
            "o3-mini".into(),
            vec![sample_msg()],
            vec![],
            options,
            false,
            None,
            None,
        );
        assert!(req.temperature.is_none(), "o3 rejects temperature");
        assert!(req.top_p.is_none(), "o3 rejects top_p");
        assert!(req.frequency_penalty.is_none(), "o3 rejects penalties");
        assert!(req.seed.is_none(), "o3 rejects seed");
        assert_eq!(req.max_completion_tokens, Some(100));
        assert!(req.max_tokens.is_none());
    }

    #[test]
    #[allow(deprecated)]
    fn compatible_gateway_uses_legacy_max_tokens() {
        let options = GenerateOptions {
            max_tokens: Some(64),
            temperature: Some(0.2),
            ..Default::default()
        };
        let (req, _) = build_request(
            "deepseek-chat".into(),
            vec![sample_msg()],
            vec![],
            options,
            false,
            None,
            None,
        );
        assert_eq!(req.max_tokens, Some(64));
        assert!(req.max_completion_tokens.is_none());
        assert_eq!(req.temperature, Some(0.2), "deepseek accepts temperature");
    }

    #[test]
    fn creation_time_options_reach_the_request_body() {
        // MODEL-02: `ModelCreationContext.options` must be merged *under* each
        // request (Java `mergeOptions(options, configuredOptions)`), otherwise the
        // builder-configured knobs (and the reasoning suffix that seeds
        // `thinking_budget`) never reach the wire.
        let mut defaults = GenerateOptions::builder()
            .temperature(0.3)
            .max_tokens(128)
            .thinking_budget(1024)
            .build();
        defaults
            .additional_body_params
            .insert("enable_thinking".to_string(), serde_json::json!(true));
        defaults.additional_body_params.insert(
            STRICT_JSON_SCHEMA_OPTION.to_string(),
            serde_json::json!(true),
        );
        let ctx = ModelCreationContext::new("openai", "gateway-chat")
            .api_key("sk-test")
            .base_url("https://example.test/v1")
            .options(defaults);
        let model = OpenAiChatModel::from_context(&ctx).expect("model");

        let (body, streaming) =
            model.prepare_body(vec![sample_msg()], vec![], GenerateOptions::default());
        assert!(streaming, "the historical streaming default is kept");
        let temperature = body["temperature"].as_f64().expect("temperature");
        assert!((temperature - 0.3).abs() < 1e-6, "body: {body:?}");
        assert_eq!(body["max_completion_tokens"], serde_json::json!(128));
        assert_eq!(body["thinking_budget"], serde_json::json!(1024));
        assert_eq!(body["enable_thinking"], serde_json::json!(true));
        assert!(
            body.get(STRICT_JSON_SCHEMA_OPTION).is_none(),
            "provider knob leaked into the wire body: {body:?}"
        );
    }

    #[test]
    fn provider_capability_defaults_match_java() {
        // MODEL-06: Java `OpenAIModelProvider#create` defaults — native structured
        // output on, its with-tools variant following it, and `ToolChoice::Specific`
        // only on the official endpoint.
        let gateway = OpenAiChatModel::from_context(
            &ModelCreationContext::new("openai", "gpt-4o")
                .api_key("sk-test")
                .base_url("https://example.test/v1"),
        )
        .expect("model");
        assert!(gateway.supports_native_structured_output());
        assert!(gateway.supports_native_structured_output_with_tools());
        assert!(
            !gateway.supports_tool_choice_specific(),
            "a third-party gateway accepts `tool_choice` but ignores the forced name"
        );

        let official = OpenAiChatModel::from_context(
            &ModelCreationContext::new("openai", "gpt-4o")
                .api_key("sk-test")
                .base_url("https://api.openai.com/v1"),
        )
        .expect("model");
        assert!(official.supports_tool_choice_specific());
    }

    #[test]
    fn capability_options_override_the_defaults() {
        let mut options = GenerateOptions::default();
        for (key, value) in [
            (NATIVE_STRUCTURED_OUTPUT_OPTION, serde_json::json!(false)),
            (
                NATIVE_STRUCTURED_OUTPUT_WITH_TOOLS_OPTION,
                serde_json::json!(true),
            ),
            (
                SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
                serde_json::json!(true),
            ),
            (CONTEXT_WINDOW_SIZE_OPTION, serde_json::json!(32000)),
        ] {
            options
                .additional_body_params
                .insert(key.to_string(), value);
        }
        let model = OpenAiChatModel::from_context(
            &ModelCreationContext::new("openai", "gateway-chat")
                .api_key("sk-test")
                .base_url("https://example.test/v1")
                .options(options),
        )
        .expect("model");
        assert!(!model.supports_native_structured_output());
        assert!(model.supports_native_structured_output_with_tools());
        assert!(model.supports_tool_choice_specific());
        assert_eq!(model.context_window_size(), 32000);

        // The knobs are provider-side only: they never reach the wire body.
        let (body, _) = model.prepare_body(vec![sample_msg()], vec![], GenerateOptions::default());
        assert!(
            body.get(NATIVE_STRUCTURED_OUTPUT_OPTION).is_none(),
            "{body:?}"
        );
        assert!(body.get(CONTEXT_WINDOW_SIZE_OPTION).is_none(), "{body:?}");
    }

    #[test]
    fn unknown_reasoning_effort_is_passed_through_verbatim() {
        // MODEL-17: `async-openai`'s enum only covers the documented levels. A
        // vendor value it cannot model must still reach the wire (Java sets the
        // configured string as-is) instead of being dropped.
        let ctx = ModelCreationContext::new("openai", "gateway-chat").api_key("sk-test");
        let model = OpenAiChatModel::from_context(&ctx).expect("model");
        let per_call = GenerateOptions::builder().reasoning_effort("ultra").build();
        let (body, _) = model.prepare_body(vec![sample_msg()], vec![], per_call);
        assert_eq!(body["reasoning_effort"], serde_json::json!("ultra"));

        // Known levels keep going through the typed field.
        let per_call = GenerateOptions::builder().reasoning_effort("high").build();
        let (body, _) = model.prepare_body(vec![sample_msg()], vec![], per_call);
        assert_eq!(body["reasoning_effort"], serde_json::json!("high"));
    }

    #[test]
    fn per_call_options_win_over_creation_defaults() {
        let ctx = ModelCreationContext::new("openai", "gateway-chat")
            .api_key("sk-test")
            .options(GenerateOptions::builder().temperature(0.9).build());
        let model = OpenAiChatModel::from_context(&ctx).expect("model");
        let per_call = GenerateOptions::builder().temperature(0.1).build();
        let (body, _) = model.prepare_body(vec![sample_msg()], vec![], per_call);
        let temperature = body["temperature"].as_f64().expect("temperature");
        assert!((temperature - 0.1).abs() < 1e-6, "body: {body:?}");
    }

    #[test]
    fn usage_merges_across_chunks_without_zero_clobber() {
        let chunk =
            |json: serde_json::Value| serde_json::from_value::<OpenAiStreamChunk>(json).unwrap();
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "x", "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 0, "total_tokens": 10}
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "x", "choices": [],
            "usage": {"prompt_tokens": 0, "completion_tokens": 5, "total_tokens": 5}
        })));
        let final_resp = inc
            .into_final()
            .expect("final response")
            .expect("ok response");
        assert_eq!(final_resp.usage.input_tokens, 10);
        assert_eq!(final_resp.usage.output_tokens, 5);
    }

    #[test]
    fn a_stream_cut_off_after_output_is_a_retryable_error() {
        let chunk =
            |json: serde_json::Value| serde_json::from_value::<OpenAiStreamChunk>(json).unwrap();
        let mut inc = StreamIncrementer::default();
        assert!(inc
            .accumulate(&chunk(serde_json::json!({
                "id": "x",
                "choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]
            })))
            .is_some());
        let error = inc
            .into_final()
            .expect("a final answer")
            .expect_err("a stream without a finish_reason is cut off");
        assert!(
            error.is_retryable(),
            "a truncated stream must be retried: {error}"
        );
    }

    #[test]
    fn a_stream_with_a_usage_only_tail_is_accepted() {
        let chunk =
            |json: serde_json::Value| serde_json::from_value::<OpenAiStreamChunk>(json).unwrap();
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "x",
            "choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "x", "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        })));
        let final_resp = inc
            .into_final()
            .expect("final response")
            .expect("a usage tail is a legitimate ending");
        assert_eq!(final_resp.usage.total_tokens(), 3);
    }

    #[test]
    fn an_empty_stream_stays_a_no_op() {
        assert!(StreamIncrementer::default().into_final().is_none());
    }

    #[test]
    fn a_refusal_is_kept_as_text_and_marked() {
        // Refusal-only responses carry `content: null`; dropping the refusal made the whole
        // answer disappear.
        let response: OpenAiCompletionResponse = serde_json::from_value(serde_json::json!({
            "id": "x",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": null, "refusal": "I can't help with that."},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
        let parsed = completion_to_response(response).expect("parsed");
        assert_eq!(parsed.content.len(), 1);
        match &parsed.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "I can't help with that."),
            other => panic!("expected refusal text, got {other:?}"),
        }
        assert_eq!(
            parsed
                .metadata
                .get(METADATA_REFUSAL)
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn a_streamed_refusal_is_kept_as_text_and_marked() {
        let chunk =
            |json: serde_json::Value| serde_json::from_value::<OpenAiStreamChunk>(json).unwrap();
        let mut inc = StreamIncrementer::default();
        // Text (a refusal included) is delivered as increments; only tool calls, usage and
        // finish reason are flushed into the final response.
        let first = inc
            .accumulate(&chunk(serde_json::json!({
                "id": "x",
                "choices": [{"index": 0, "delta": {"refusal": "I can't "}, "finish_reason": null}]
            })))
            .expect("an incremental refusal");
        assert_eq!(first.content.len(), 1);
        let second = inc
            .accumulate(&chunk(serde_json::json!({
                "id": "x",
                "choices": [{"index": 0, "delta": {"refusal": "help with that."}, "finish_reason": "stop"}]
            })))
            .expect("the rest of the refusal");
        let text = |response: &agentscope_core::model::ChatResponse| -> String {
            response
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(text(&first), "I can't ");
        assert_eq!(text(&second), "help with that.");

        // A usage-only tail is what makes the final flush carry metadata.
        inc.accumulate(&chunk(serde_json::json!({
            "id": "x", "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        })));
        let final_resp = inc.into_final().expect("final response").expect("ok");
        assert_eq!(
            final_resp
                .metadata
                .get(METADATA_REFUSAL)
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn an_ordinary_answer_carries_no_refusal_marker() {
        let response: OpenAiCompletionResponse = serde_json::from_value(serde_json::json!({
            "id": "x",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "sunny"},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
        let parsed = completion_to_response(response).expect("parsed");
        assert!(parsed.metadata.get(METADATA_REFUSAL).is_none());
    }

    #[test]
    fn assistant_tool_calls_round_trip() {
        let input: JsonMap = serde_json::from_str(r#"{"city":"Beijing"}"#).unwrap();
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                "call_1",
                "get_weather",
                input,
            ))])
            .build();
        let msgs = to_request_messages(vec![msg], false).messages;
        match &msgs[0] {
            ChatCompletionRequestMessage::Assistant(a) => {
                let calls = a.tool_calls.as_ref().unwrap();
                assert_eq!(calls.len(), 1);
            }
            _ => panic!("expected assistant message"),
        }
    }

    #[test]
    fn assistant_without_text_or_tool_calls_still_has_content() {
        // Only a thinking block: extract_text_content yields "", so tool_calls is None.
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::Thinking(ThinkingBlock::new("hmm"))])
            .build();
        let msgs = to_request_messages(vec![msg], false).messages;
        let json = serde_json::to_value(&msgs[0]).unwrap();
        assert_eq!(json["role"], "assistant");
        assert_eq!(json["content"], "");
        assert!(json.get("tool_calls").is_none());
    }

    #[test]
    fn assistant_with_only_tool_calls_still_has_content() {
        let input: JsonMap = serde_json::from_str(r#"{"city":"Beijing"}"#).unwrap();
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                "call_1",
                "get_weather",
                input,
            ))])
            .build();
        let msgs = to_request_messages(vec![msg], false).messages;
        let json = serde_json::to_value(&msgs[0]).unwrap();
        assert_eq!(json["content"], "");
        assert_eq!(json["tool_calls"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn reasoning_passback_replays_thinking_as_reasoning_content() {
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(ThinkingBlock::new("step 1")),
                ContentBlock::Text(TextBlock::new("answer")),
            ])
            .build();
        let RequestMessages {
            messages,
            reasoning,
            ..
        } = to_request_messages(vec![msg], true);
        let mut body = serde_json::json!({ "messages": messages });
        inject_reasoning_content(&mut body, &reasoning);
        assert_eq!(body["messages"][0]["reasoning_content"], "step 1");
        assert_eq!(body["messages"][0]["content"], "answer");
    }

    #[test]
    fn reasoning_passback_disabled_omits_field() {
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(ThinkingBlock::new("step 1")),
                ContentBlock::Text(TextBlock::new("answer")),
            ])
            .build();
        let RequestMessages {
            messages,
            reasoning,
            ..
        } = to_request_messages(vec![msg], false);
        let mut body = serde_json::json!({ "messages": messages });
        inject_reasoning_content(&mut body, &reasoning);
        assert!(body["messages"][0].get("reasoning_content").is_none());
    }

    #[test]
    fn reasoning_passback_backfills_empty_string_without_thinking() {
        // A plain-text assistant turn (no ThinkingBlock) must still carry the
        // `reasoning_content` key as an empty string, otherwise DeepSeek rejects
        // the request with HTTP 400 when tools are in play.
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::Text(TextBlock::new("answer"))])
            .build();
        let RequestMessages {
            messages,
            reasoning,
            ..
        } = to_request_messages(vec![msg], true);
        let mut body = serde_json::json!({ "messages": messages });
        inject_reasoning_content(&mut body, &reasoning);
        assert_eq!(body["messages"][0]["reasoning_content"], "");
        assert_eq!(body["messages"][0]["content"], "answer");
    }

    #[test]
    fn reasoning_passback_keeps_non_empty_thinking_verbatim() {
        let msg = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(ThinkingBlock::new("step 1")),
                ContentBlock::Text(TextBlock::new("answer")),
            ])
            .build();
        let RequestMessages {
            messages,
            reasoning,
            ..
        } = to_request_messages(vec![msg], true);
        let mut body = serde_json::json!({ "messages": messages });
        inject_reasoning_content(&mut body, &reasoning);
        assert_eq!(body["messages"][0]["reasoning_content"], "step 1");
    }

    #[test]
    fn two_tool_results_in_one_message_become_two_tool_messages() {
        // A parallel tool batch arrives as one `MsgRole::Tool` message holding
        // several `ToolResultBlock`s; every `tool_call_id` must reach the wire
        // and the cache boundary stays on the last split result only.
        let tool = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![
                ContentBlock::ToolResult(ToolResultBlock::new(
                    "call_1",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("sunny"))],
                )),
                ContentBlock::ToolResult(ToolResultBlock::new(
                    "call_2",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("rainy"))],
                )),
            ])
            .metadata_entry("_cache_control", serde_json::json!(true))
            .build();
        let RequestMessages {
            messages,
            cache_directives,
            ..
        } = to_request_messages(vec![tool], false);
        let ids = messages
            .iter()
            .map(|message| match message {
                ChatCompletionRequestMessage::Tool(tool) => tool.tool_call_id.clone(),
                other => panic!("expected a tool message, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["call_1".to_string(), "call_2".to_string()]);
        assert_eq!(cache_directives, vec![Some(false), Some(true)]);
        // A single-result tool message is passed through untouched.
        let single = to_request_messages(vec![Msg::tool("call_1", "get_weather", "sunny")], false);
        assert_eq!(single.messages.len(), 1);
        assert_eq!(single.cache_directives, vec![None]);
    }

    #[test]
    fn reasoning_passback_stays_aligned_when_tool_message_fans_out() {
        let assistant = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::Thinking(ThinkingBlock::new("why"))])
            .build();
        let tool = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![
                ContentBlock::ToolResult(ToolResultBlock::new(
                    "call_1",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("a"))],
                )),
                ContentBlock::ToolResult(ToolResultBlock::new(
                    "call_2",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("b"))],
                )),
            ])
            .build();
        let RequestMessages {
            messages,
            reasoning,
            ..
        } = to_request_messages(vec![assistant, tool], true);
        assert_eq!(messages.len(), 3);
        assert_eq!(reasoning.len(), 3);
        assert_eq!(reasoning[0].as_deref(), Some("why"));
        assert!(reasoning[1].is_none());
        assert!(reasoning[2].is_none());
    }

    #[test]
    fn reasoning_passback_stays_aligned_across_user_turns() {
        // A user turn produces a wire message too, so the parallel `reasoning`
        // vector must be extended for it as well. Otherwise every later
        // assistant turn is shifted by one and its `reasoning_content` lands on
        // the preceding user message, leaving the assistant turn without the
        // field — DeepSeek then answers HTTP 400 ("The reasoning_content in the
        // thinking mode must be passed back to the API").
        let user = Msg::builder()
            .role(MsgRole::User)
            .content(vec![ContentBlock::Text(TextBlock::new("hi"))])
            .build();
        let assistant = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(ThinkingBlock::new("why")),
                ContentBlock::Text(TextBlock::new("hello")),
            ])
            .build();
        let RequestMessages {
            messages,
            reasoning,
            ..
        } = to_request_messages(vec![user, assistant], true);
        assert_eq!(messages.len(), 2);
        assert_eq!(reasoning.len(), messages.len(), "reasoning must stay 1:1");
        let mut body = serde_json::json!({ "messages": messages });
        inject_reasoning_content(&mut body, &reasoning);
        assert!(body["messages"][0].get("reasoning_content").is_none());
        assert_eq!(body["messages"][1]["reasoning_content"], "why");
    }

    #[test]
    fn deepseek_models_require_reasoning_passback() {
        assert!(OpenAiChatModel::requires_reasoning_passback(
            "opencode-go/deepseek-v4.1-flash"
        ));
        assert!(OpenAiChatModel::requires_reasoning_passback(
            "DeepSeek-Chat"
        ));
        assert!(!OpenAiChatModel::requires_reasoning_passback("gpt-4o"));
    }

    #[test]
    fn tool_message_uses_result_id() {
        let tr = ToolResultBlock::new(
            "call_9",
            "get_weather",
            vec![ContentBlock::Text(TextBlock::new("sunny"))],
        );
        let msg = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(tr)])
            .build();
        let msgs = to_request_messages(vec![msg], false).messages;
        match &msgs[0] {
            ChatCompletionRequestMessage::Tool(t) => assert_eq!(t.tool_call_id, "call_9"),
            _ => panic!("expected tool message"),
        }
    }

    #[test]
    fn empty_tools_yield_none() {
        assert!(to_request_tools(vec![]).is_none());
    }

    #[test]
    fn tool_parameters_inline_local_refs_before_sending() {
        // Shared-type definition blocks are inlined (and dropped) so compatible endpoints
        // receive a self-contained schema (#4728).
        let parameters = serde_json::json!({
            "type": "object",
            "properties": { "city": { "$ref": "#/$defs/City" } },
            "$defs": { "City": { "type": "string", "description": "city name" } }
        });
        let schema = ToolSchema::new("get_weather", "weather")
            .parameters(parameters.as_object().expect("parameters object").clone());
        let tools = to_request_tools(vec![schema]).expect("tool list");
        let value = serde_json::to_value(&tools[0]).expect("tool json");
        assert_eq!(
            value["function"]["parameters"]["properties"]["city"]["type"],
            serde_json::json!("string"),
            "{value}"
        );
        assert_eq!(
            value["function"]["parameters"]["properties"]["city"]["description"],
            serde_json::json!("city name")
        );
        assert!(
            value["function"]["parameters"].get("$defs").is_none(),
            "definition blocks must be dropped: {value}"
        );
    }

    #[test]
    fn tool_choice_specific_maps_to_function() {
        let choice = ToolChoice::specific("get_weather");
        let mapped = to_tool_choice(&choice).unwrap();
        assert!(matches!(
            mapped,
            ChatCompletionToolChoiceOption::Function(_)
        ));
    }

    #[test]
    fn reasoning_effort_mapping() {
        assert_eq!(to_reasoning_effort("high"), Some(ReasoningEffort::High));
        assert_eq!(to_reasoning_effort("x-high"), Some(ReasoningEffort::Xhigh));
        assert_eq!(to_reasoning_effort("nope"), None);
    }

    #[test]
    fn parse_arguments_object_and_garbage() {
        assert!(parse_arguments(r#"{"a":1}"#).contains_key("a"));
        assert!(parse_arguments("not json").is_empty());
    }

    #[test]
    fn stream_incrementer_emits_text_and_thinking_deltas() {
        let mut inc = StreamIncrementer::default();
        // Chunk 1: only reasoning_content (thinking delta).
        let chunk1 = OpenAiStreamChunk {
            id: "r1".into(),
            choices: vec![OpenAiStreamChoice {
                delta: OpenAiStreamDelta {
                    content: None,
                    reasoning_content: Some("let me think".into()),
                    reasoning: None,
                    reasoning_details: None,
                    refusal: None,
                    tool_calls: None,
                },
                finish_reason: None,
                error: None,
            }],
            usage: None,
            error: None,
        };
        let r1 = inc.accumulate(&chunk1).expect("thinking delta emitted");
        assert!(matches!(
            &r1.content[0],
            ContentBlock::Thinking(t) if t.thinking == "let me think"
        ));

        // Chunk 2: only content (text delta).
        let chunk2 = OpenAiStreamChunk {
            id: "r1".into(),
            choices: vec![OpenAiStreamChoice {
                delta: OpenAiStreamDelta {
                    content: Some("hello".into()),
                    reasoning_content: None,
                    reasoning: None,
                    reasoning_details: None,
                    refusal: None,
                    tool_calls: None,
                },
                finish_reason: None,
                error: None,
            }],
            usage: None,
            error: None,
        };
        let r2 = inc.accumulate(&chunk2).expect("text delta emitted");
        assert!(matches!(
            &r2.content[0],
            ContentBlock::Text(t) if t.text == "hello"
        ));

        // Content was emitted and the stream then ended without a finish_reason: it was cut
        // off, so the verdict is an error instead of a silent empty flush (#4469).
        assert!(inc.into_final().expect("a verdict").is_err());
    }

    #[test]
    fn stream_incrementer_flushes_tool_calls_and_usage_at_end() {
        let mut inc = StreamIncrementer::default();
        // Tool-call fragment arrives split across two chunks.
        let frag1 = OpenAiStreamChunk {
            id: "r2".into(),
            choices: vec![OpenAiStreamChoice {
                delta: OpenAiStreamDelta {
                    content: None,
                    reasoning_content: None,
                    reasoning: None,
                    reasoning_details: None,
                    refusal: None,
                    tool_calls: Some(vec![OpenAiToolCallChunk {
                        index: Some(0),
                        id: Some("call_1".into()),
                        function: Some(OpenAiFunctionChunk {
                            name: Some("get_weather".into()),
                            arguments: Some(r#"{"city":"Bei"#.into()),
                            thought_signature: None,
                        }),
                    }]),
                },
                finish_reason: None,
                error: None,
            }],
            usage: None,
            error: None,
        };
        assert!(inc.accumulate(&frag1).is_none());
        let frag2 = OpenAiStreamChunk {
            id: "r2".into(),
            choices: vec![OpenAiStreamChoice {
                delta: OpenAiStreamDelta {
                    content: None,
                    reasoning_content: None,
                    reasoning: None,
                    reasoning_details: None,
                    refusal: None,
                    tool_calls: Some(vec![OpenAiToolCallChunk {
                        index: Some(0),
                        id: None,
                        function: Some(OpenAiFunctionChunk {
                            name: None,
                            arguments: Some(r#"jing"}"#.into()),
                            thought_signature: None,
                        }),
                    }]),
                },
                finish_reason: Some("tool_calls".to_string()),
                error: None,
            }],
            usage: None,
            error: None,
        };
        assert!(inc.accumulate(&frag2).is_none());

        let final_resp = inc
            .into_final()
            .expect("tool call flushed")
            .expect("ok response");
        let tool = match &final_resp.content[0] {
            ContentBlock::ToolUse(t) => t,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "get_weather");
        assert_eq!(
            tool.input.get("city").and_then(|v| v.as_str()),
            Some("Beijing")
        );
        assert_eq!(final_resp.finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn index_less_streamed_tool_calls_are_accumulated_separately() {
        // A provider that omits `index` used to drop every fragment into slot 0,
        // so two calls' arguments were concatenated into `{...}{...}`, the parse
        // failed, and the tools ran with `{}`.
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r3",
            "choices": [{"delta": {"tool_calls": [{
                "id": "call_a",
                "function": {"name": "first", "arguments": "{\"a\":"}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r3",
            "choices": [{"delta": {"tool_calls": [{
                "function": {"arguments": "1}"}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r3",
            "choices": [{"delta": {"tool_calls": [{
                "id": "call_b",
                "function": {"name": "second", "arguments": "{\"b\":2}"}
            }]}}]
        })));

        let final_resp = inc
            .into_final()
            .expect("tool calls flushed")
            .expect("ok response");
        let calls: Vec<(&str, &str)> = final_resp
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse(tool) => {
                    Some((tool.name.as_str(), tool.content.as_deref().unwrap_or("")))
                }
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 2, "each call keeps its own slot: {calls:?}");
        let first = match &final_resp.content[0] {
            ContentBlock::ToolUse(tool) => tool,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(first.name, "first");
        assert_eq!(first.input.get("a").and_then(|v| v.as_i64()), Some(1));
        assert!(!first.has_malformed_arguments());
        let second = match &final_resp.content[1] {
            ContentBlock::ToolUse(tool) => tool,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(second.name, "second");
        assert_eq!(second.input.get("b").and_then(|v| v.as_i64()), Some(2));
    }

    #[test]
    fn a_later_blank_name_fragment_does_not_erase_the_streamed_name() {
        // Some gateways send `"name": ""` on every argument continuation
        // instead of omitting the field. Replacing the accumulated name with
        // that blank fragment turned a valid call into the #1237 failure.
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-empty-name",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "function": {"name": "task_output", "arguments": ""}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-empty-name",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "function": {"name": "", "arguments": "{\"a\":1}"}
            }]}}]
        })));

        let final_resp = inc
            .into_final()
            .expect("tool call flushed")
            .expect("the blank name must not fail the call");
        let tool = match &final_resp.content[0] {
            ContentBlock::ToolUse(tool) => tool,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "task_output");
        assert_eq!(tool.input.get("a").and_then(|v| v.as_i64()), Some(1));
    }

    #[test]
    fn a_late_name_fragment_joins_its_index_less_call() {
        // Native DeepSeek streams id → arguments → name? at least some gateways
        // split the opening fragment in ways that put the name after the id and
        // arguments. Without an index, the old "name opens a new slot" rule
        // stranded the id + arguments in a nameless call.
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-late-name",
            "choices": [{"delta": {"tool_calls": [{
                "id": "call_1",
                "function": {"arguments": "{\"task_id\":"}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-late-name",
            "choices": [{"delta": {"tool_calls": [{
                "function": {"name": "task_output", "arguments": "\"spawn-56\"}"}
            }]}}]
        })));

        let final_resp = inc
            .into_final()
            .expect("tool call flushed")
            .expect("ok response");
        assert_eq!(final_resp.content.len(), 1);
        let tool = match &final_resp.content[0] {
            ContentBlock::ToolUse(tool) => tool,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "task_output");
        assert_eq!(
            tool.input.get("task_id").and_then(|v| v.as_str()),
            Some("spawn-56")
        );
    }

    #[test]
    fn a_late_id_fragment_joins_its_index_less_call() {
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-late-id",
            "choices": [{"delta": {"tool_calls": [{
                "function": {"name": "task_output", "arguments": ""}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-late-id",
            "choices": [{"delta": {"tool_calls": [{
                "id": "call_1",
                "function": {"arguments": "{\"task_id\":\"spawn-56\"}"}
            }]}}]
        })));

        let final_resp = inc
            .into_final()
            .expect("tool call flushed")
            .expect("ok response");
        assert_eq!(final_resp.content.len(), 1);
        let tool = match &final_resp.content[0] {
            ContentBlock::ToolUse(tool) => tool,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "task_output");
        assert_eq!(
            tool.input.get("task_id").and_then(|v| v.as_str()),
            Some("spawn-56")
        );
    }

    #[test]
    fn split_and_repeated_name_fragments_are_merged() {
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        for (name, arguments) in [("task_", ""), ("output", ""), ("task_output", "{}")] {
            inc.accumulate(&chunk(serde_json::json!({
                "id": "r-split-name",
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "function": {"name": name, "arguments": arguments}
                }]}}]
            })));
        }

        let final_resp = inc
            .into_final()
            .expect("tool call flushed")
            .expect("ok response");
        let tool = match &final_resp.content[0] {
            ContentBlock::ToolUse(tool) => tool,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(tool.name, "task_output");
    }

    #[test]
    fn a_streamed_tool_call_without_a_name_fails_the_stream() {
        // A provider that sends `name: null` (or a gateway that drops the field) used to
        // produce a nameless block, so the acting phase reported `Tool not found: ` long
        // after the model call (#1237). The failure now names the real cause.
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r4",
            "choices": [{"delta": {"tool_calls": [{
                "id": "call_nameless",
                "function": {"name": null, "arguments": "{\"a\":1}"}
            }]}}]
        })));

        let error = inc
            .into_final()
            .expect("a flushed response")
            .expect_err("a nameless call cannot be dispatched");
        let text = error.to_string();
        assert!(text.contains("without a name"), "{text}");
        assert!(text.contains("call_nameless"), "{text}");
    }

    #[test]
    fn a_streamed_tool_call_without_an_id_gets_a_stand_in() {
        // #4167: a gateway that drops `id` used to leave the block with an empty id, so the
        // call could not be paired with its result and a replay sent `tool_call_id: ""`.
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-no-id",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "function": {"name": "get_weather", "arguments": "{}"}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-no-id",
            "choices": [{"delta": {"tool_calls": [{
                "index": 1,
                "function": {"name": "get_time", "arguments": "{}"}
            }]}}]
        })));

        let final_resp = inc
            .into_final()
            .expect("tool calls flushed")
            .expect("ok response");
        let ids: Vec<&str> = final_resp
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolUse(tool) => tool.id.as_str(),
                other => panic!("expected ToolUse, got {other:?}"),
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(
            ids.iter().all(|id| id.starts_with("tool_call_")),
            "stand-in ids expected, got {ids:?}"
        );
        assert_ne!(ids[0], ids[1], "two calls must not share a stand-in id");
    }

    #[test]
    fn a_chunk_that_ends_one_call_and_starts_the_next_keeps_their_ids() {
        // #4502: one chunk may carry the tail arguments of call A and the head of call B.
        // The tail must land on A, not on the call the accumulator has moved on to.
        let chunk = |value: serde_json::Value| -> OpenAiStreamChunk {
            serde_json::from_value(value).expect("valid chunk")
        };
        let mut inc = StreamIncrementer::default();
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-mixed",
            "choices": [{"delta": {"tool_calls": [{
                "id": "call_a",
                "function": {"name": "get_weather", "arguments": "{\"city\":"}
            }]}}]
        })));
        inc.accumulate(&chunk(serde_json::json!({
            "id": "r-mixed",
            "choices": [{"delta": {"tool_calls": [
                {"function": {"arguments": "\"Paris\"}"}},
                {"id": "call_b", "function": {"name": "get_time", "arguments": "{}"}}
            ]}}]
        })));

        let final_resp = inc
            .into_final()
            .expect("tool calls flushed")
            .expect("ok response");
        assert_eq!(final_resp.content.len(), 2, "A and B are two calls");
        let (a, b) = match (&final_resp.content[0], &final_resp.content[1]) {
            (ContentBlock::ToolUse(a), ContentBlock::ToolUse(b)) => (a, b),
            other => panic!("expected two ToolUse blocks, got {other:?}"),
        };
        assert_eq!(a.id, "call_a");
        assert_eq!(
            a.input.get("city").and_then(|v| v.as_str()),
            Some("Paris"),
            "A's tail arguments must stay with A"
        );
        assert_eq!(b.id, "call_b");
        assert_eq!(b.name, "get_time");
    }

    #[test]
    fn unparseable_arguments_are_flagged_instead_of_running_with_empty_arguments() {
        // `parse_arguments` silently returned an empty map, so the tool ran with
        // `{}` and no error surfaced anywhere.
        let block = tool_use_block(
            "call_1".into(),
            "get_weather".into(),
            r#"{"city":"Bei"#,
            None,
        );
        assert!(block.input.is_empty());
        assert_eq!(block.content.as_deref(), Some(r#"{"city":"Bei"#));
        assert!(
            block.has_malformed_arguments(),
            "must not execute with {{}}"
        );

        // A valid empty object is a legitimate no-argument call.
        let no_args = tool_use_block("call_2".into(), "ping".into(), "{}", None);
        assert!(no_args.input.is_empty());
        assert!(!no_args.has_malformed_arguments());
        assert!(no_args.content.is_none());
    }

    #[test]
    fn reasoning_details_and_thought_signature_round_trip() {
        // MODEL-05: OpenRouter / vLLM / Gemini-via-OpenAI send `reasoning_details`
        // and a per-call `thought_signature`; both must survive into the core
        // blocks and be replayed on the next request.
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "id": "x",
            "choices": [{
                "delta": {
                    "reasoning": "step",
                    "reasoning_details": [{"type": "reasoning.text", "text": "step"}],
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Beijing\"}",
                            "thought_signature": "sig-1"
                        }
                    }]
                }
            }]
        }))
        .unwrap();
        let mut inc = StreamIncrementer::default();
        let delta = inc.accumulate(&chunk).expect("reasoning delta");
        let thinking = match &delta.content[0] {
            ContentBlock::Thinking(thinking) => thinking.clone(),
            other => panic!("expected Thinking, got {other:?}"),
        };
        assert_eq!(thinking.thinking, "step");
        assert_eq!(
            thinking.metadata.as_ref().unwrap()[ThinkingBlock::METADATA_REASONING_DETAILS],
            serde_json::json!([{"type": "reasoning.text", "text": "step"}])
        );
        // A completion names how it ended; without a finish_reason the stream counts as cut off.
        let _ = inc.accumulate(
            &serde_json::from_value::<OpenAiStreamChunk>(serde_json::json!({
                "id": "x",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            }))
            .expect("finish chunk"),
        );
        let final_resp = inc
            .into_final()
            .expect("tool call flushed")
            .expect("ok response");
        let tool = match &final_resp.content[0] {
            ContentBlock::ToolUse(tool) => tool.clone(),
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(
            tool.metadata[ToolUseBlock::METADATA_THOUGHT_SIGNATURE],
            serde_json::json!("sig-1")
        );

        let base_url = "https://gateway.invalid/v1";
        let ctx = ModelCreationContext::new("openai", "gateway-chat")
            .api_key("sk-test")
            .base_url(base_url);
        let model = OpenAiChatModel::from_context(&ctx).expect("model");
        // Model-bound reasoning metadata is only replayed back to the same
        // model + endpoint (provenance stamped on the response).
        let assistant = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(thinking),
                ContentBlock::ToolUse(tool),
            ])
            .metadata(reasoning_replay::provenance_metadata(
                Some(reasoning_replay::PROVIDER_OPENAI),
                Some("gateway-chat"),
                reasoning_replay::endpoint_fingerprint(Some(base_url), None).as_deref(),
            ))
            .build();
        let (body, _) = model.prepare_body(
            vec![Msg::user("hi"), assistant],
            vec![],
            GenerateOptions::default(),
        );
        assert_eq!(
            body["messages"][1]["reasoning_details"][0]["type"],
            serde_json::json!("reasoning.text")
        );
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["thought_signature"],
            serde_json::json!("sig-1")
        );
    }

    #[test]
    fn replayed_reasoning_details_drop_the_streaming_index() {
        // Strict OpenAI-compatible endpoints reject a replayed streaming
        // `reasoning_details[].index`; the metadata keeps it, the request copy
        // must not.
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "id": "x",
            "choices": [{
                "delta": {
                    "reasoning_details": [
                        {"type": "reasoning.text", "id": "rs_0", "index": 0, "text": "first"},
                        {"type": "reasoning.text", "id": "rs_1", "index": 1, "text": "second"}
                    ]
                }
            }]
        }))
        .unwrap();
        let mut inc = StreamIncrementer::default();
        let delta = inc.accumulate(&chunk).expect("reasoning delta");
        let thinking = match &delta.content[0] {
            ContentBlock::Thinking(thinking) => thinking.clone(),
            other => panic!("expected Thinking, got {other:?}"),
        };

        let base_url = "https://gateway.invalid/v1";
        let ctx = ModelCreationContext::new("openai", "gateway-chat")
            .api_key("sk-test")
            .base_url(base_url);
        let model = OpenAiChatModel::from_context(&ctx).expect("model");
        let assistant = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::Thinking(thinking.clone())])
            .metadata(reasoning_replay::provenance_metadata(
                Some(reasoning_replay::PROVIDER_OPENAI),
                Some("gateway-chat"),
                reasoning_replay::endpoint_fingerprint(Some(base_url), None).as_deref(),
            ))
            .build();
        let (body, _) = model.prepare_body(
            vec![Msg::user("hi"), assistant],
            vec![],
            GenerateOptions::default(),
        );
        let replay = body["messages"][1]["reasoning_details"].as_array().unwrap();
        assert_eq!(replay.len(), 2);
        for detail in replay {
            assert!(detail.get("index").is_none(), "index replayed: {body}");
        }
        // Supported payload fields and block order survive.
        assert_eq!(replay[0]["text"], serde_json::json!("first"));
        assert_eq!(replay[1]["id"], serde_json::json!("rs_1"));
        assert_eq!(replay[0]["type"], serde_json::json!("reasoning.text"));
        // The recorded block still carries the index for streaming / persistence.
        assert_eq!(
            thinking.metadata.as_ref().unwrap()[ThinkingBlock::METADATA_REASONING_DETAILS][1]
                ["index"],
            serde_json::json!(1)
        );
    }

    fn assistant_with_provenance(model: &str, base_url: &str, details: serde_json::Value) -> Msg {
        let mut thinking = ThinkingBlock::new("step 1 thinking");
        thinking.metadata.get_or_insert_with(JsonMap::new).insert(
            ThinkingBlock::METADATA_REASONING_DETAILS.to_string(),
            details,
        );
        let mut tool = ToolUseBlock::new("call_1", "lookup", JsonMap::new());
        tool.input.insert("q".to_string(), serde_json::json!("a"));
        tool.metadata.insert(
            ToolUseBlock::METADATA_THOUGHT_SIGNATURE.to_string(),
            serde_json::json!("sig-minimax"),
        );
        Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(thinking),
                ContentBlock::Text(TextBlock::new("minimax answer")),
                ContentBlock::ToolUse(tool),
            ])
            .metadata(reasoning_replay::provenance_metadata(
                Some(reasoning_replay::PROVIDER_OPENAI),
                Some(model),
                reasoning_replay::endpoint_fingerprint(Some(base_url), None).as_deref(),
            ))
            .build()
    }

    fn gateway_model(model: &str, base_url: &str) -> OpenAiChatModel {
        OpenAiChatModel::new(
            model,
            Some("test-key".to_string()),
            Some(base_url.to_string()),
        )
        .expect("model")
        .with_reasoning_passback(true)
    }

    fn text_chat_response(text: &str) -> agentscope_core::model::ChatResponse {
        agentscope_core::model::ChatResponse::new(
            "resp",
            vec![ContentBlock::Text(TextBlock::new(text))],
            ChatUsage::default(),
            None,
            Some("stop".to_string()),
        )
    }

    #[test]
    fn cross_model_reasoning_metadata_is_isolated_per_model_endpoint_and_provenance() {
        let base_url = "https://gateway.example/v1";
        let details = serde_json::json!([{
            "id": "reasoning-text-1",
            "type": "reasoning.text",
            "format": "MiniMax-response-v1",
            "index": 0,
            "text": "step 1 thinking"
        }]);
        let history = assistant_with_provenance("MiniMax-M3", base_url, details);
        let persisted = history.clone();

        // 1. Cross-model replay on the same gateway: model-bound metadata is
        // stripped while portable reasoning_content / content / tool_calls stay.
        let kimi = gateway_model("kimi-k2.8-preview", base_url);
        let (body, _) = kimi.prepare_body(
            vec![Msg::user("start"), history.clone(), Msg::user("follow up")],
            vec![],
            GenerateOptions::default(),
        );
        let assistant = &body["messages"][1];
        assert!(
            assistant.get("reasoning_details").is_none(),
            "foreign reasoning_details must be stripped: {body}"
        );
        assert!(assistant["tool_calls"][0]["function"]
            .get("thought_signature")
            .is_none());
        assert_eq!(
            assistant["reasoning_content"],
            serde_json::json!("step 1 thinking")
        );
        assert_eq!(assistant["content"], serde_json::json!("minimax answer"));
        assert_eq!(
            assistant["tool_calls"][0]["function"]["name"],
            serde_json::json!("lookup")
        );
        // The persisted message was not mutated by the request-local gating.
        assert_eq!(history, persisted);

        // 2. Same model + same endpoint (trailing-slash variation): preserved,
        // without the streaming index.
        let same = gateway_model("MiniMax-M3", "https://gateway.example/v1/");
        let (body, _) = same.prepare_body(
            vec![Msg::user("start"), history.clone(), Msg::user("continue")],
            vec![],
            GenerateOptions::default(),
        );
        let assistant = &body["messages"][1];
        assert_eq!(
            assistant["reasoning_details"][0]["type"],
            serde_json::json!("reasoning.text")
        );
        assert!(assistant["reasoning_details"][0].get("index").is_none());
        assert_eq!(
            assistant["tool_calls"][0]["function"]["thought_signature"],
            serde_json::json!("sig-minimax")
        );

        // 3. Same model name on a different endpoint: stripped.
        let moved = gateway_model("MiniMax-M3", "https://gateway-b.example/v1");
        let (body, _) = moved.prepare_body(
            vec![Msg::user("start"), history, Msg::user("switch host")],
            vec![],
            GenerateOptions::default(),
        );
        let assistant = &body["messages"][1];
        assert!(assistant.get("reasoning_details").is_none());
        assert!(assistant["tool_calls"][0]["function"]
            .get("thought_signature")
            .is_none());
        assert_eq!(
            assistant["reasoning_content"],
            serde_json::json!("step 1 thinking")
        );
    }

    #[test]
    fn legacy_untagged_history_and_invalid_reasoning_detail_types_are_not_replayed() {
        let base_url = "https://gateway.example/v1";
        let kimi = gateway_model("kimi-k2.8-preview", base_url);

        let mut thinking = ThinkingBlock::new("legacy thinking");
        thinking.metadata.get_or_insert_with(JsonMap::new).insert(
            ThinkingBlock::METADATA_REASONING_DETAILS.to_string(),
            serde_json::json!([{
                "id": "reasoning-text-1",
                "type": "reasoning.text",
                "text": "legacy thinking"
            }]),
        );
        let mut tool = ToolUseBlock::new("call_legacy", "lookup", JsonMap::new());
        tool.metadata.insert(
            ToolUseBlock::METADATA_THOUGHT_SIGNATURE.to_string(),
            serde_json::json!("sig-legacy"),
        );
        let legacy = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(thinking),
                ContentBlock::Text(TextBlock::new("legacy reply")),
                ContentBlock::ToolUse(tool),
            ])
            .build();
        assert!(!reasoning_replay::has_provenance(&legacy));
        let (body, _) = kimi.prepare_body(
            vec![Msg::user("hi"), legacy],
            vec![],
            GenerateOptions::default(),
        );
        let assistant = &body["messages"][1];
        assert!(assistant.get("reasoning_details").is_none());
        assert!(assistant["tool_calls"][0]["function"]
            .get("thought_signature")
            .is_none());
        assert_eq!(
            assistant["reasoning_content"],
            serde_json::json!("legacy thinking")
        );
        assert_eq!(assistant["content"], serde_json::json!("legacy reply"));

        // Same model/endpoint carrying a malformed detail type is stripped too.
        let bad_type = assistant_with_provenance(
            "kimi-k2.8-preview",
            base_url,
            serde_json::json!([{
                "id": "rs_bad",
                "type": "text",
                "text": "bad type thinking"
            }]),
        );
        let (body, _) = kimi.prepare_body(
            vec![Msg::user("hi"), bad_type],
            vec![],
            GenerateOptions::default(),
        );
        let assistant = &body["messages"][1];
        assert!(assistant.get("reasoning_details").is_none());
        assert!(assistant["tool_calls"][0]["function"]
            .get("thought_signature")
            .is_none());
        assert_eq!(
            assistant["reasoning_content"],
            serde_json::json!("step 1 thinking")
        );
    }

    #[test]
    fn reset_marker_strips_model_bound_reasoning_before_the_boundary() {
        let base_url = "https://gateway.example/v1";
        let kimi = gateway_model("kimi-k2.8-preview", base_url);
        let prior = assistant_with_provenance(
            "kimi-k2.8-preview",
            base_url,
            serde_json::json!([{
                "id": "rs_1",
                "type": "reasoning.text",
                "text": "step 1 thinking"
            }]),
        );
        let mut repaired = assistant_with_provenance(
            "kimi-k2.8-preview",
            base_url,
            serde_json::json!([{
                "id": "rs_2",
                "type": "reasoning.text",
                "index": 0,
                "text": "repaired thought"
            }]),
        );
        // Distinct call ids: signatures are injected per call id across the body, so a shared
        // id would (in this synthetic test only) leak the repaired turn's signature onto the
        // earlier turn.
        for block in repaired.content_mut().iter_mut() {
            if let ContentBlock::ToolUse(tool) = block {
                tool.id = "call_2".to_string();
            }
        }
        repaired.metadata.insert(
            reasoning_replay::REASONING_REPLAY_RESET.to_string(),
            serde_json::json!(true),
        );
        let (body, _) = kimi.prepare_body(
            vec![
                Msg::user("q1"),
                prior,
                Msg::user("q2"),
                repaired,
                Msg::user("q3"),
            ],
            vec![],
            GenerateOptions::default(),
        );
        let before_reset = &body["messages"][1];
        assert!(before_reset.get("reasoning_details").is_none());
        assert!(before_reset["tool_calls"][0]["function"]
            .get("thought_signature")
            .is_none());
        assert_eq!(
            before_reset["reasoning_content"],
            serde_json::json!("step 1 thinking")
        );
        let after_reset = &body["messages"][3];
        assert_eq!(
            after_reset["reasoning_details"][0]["id"],
            serde_json::json!("rs_2")
        );
        assert!(after_reset["reasoning_details"][0].get("index").is_none());
    }

    #[test]
    fn response_provenance_records_provider_model_and_endpoint() {
        let base_url = "https://gateway.invalid/v1";
        let model = OpenAiChatModel::new(
            "MiniMax-M3",
            Some("test-key".to_string()),
            Some(base_url.to_string()),
        )
        .expect("model");
        let provenance = model.response_provenance(&GenerateOptions::default());
        assert_eq!(
            provenance[reasoning_replay::MODEL_PROVIDER],
            serde_json::json!("openai")
        );
        assert_eq!(
            provenance[reasoning_replay::MODEL_NAME],
            serde_json::json!("MiniMax-M3")
        );
        assert_eq!(
            provenance[reasoning_replay::MODEL_ENDPOINT],
            serde_json::json!(reasoning_replay::endpoint_fingerprint(Some(base_url), None).unwrap())
        );
        // A per-call model override changes the stamped model name.
        let override_options = GenerateOptions {
            model_name: Some("kimi-k2.8-preview".to_string()),
            ..Default::default()
        };
        let provenance = model.response_provenance(&override_options);
        assert_eq!(
            provenance[reasoning_replay::MODEL_NAME],
            serde_json::json!("kimi-k2.8-preview")
        );
        // A custom endpoint path participates in the endpoint fingerprint.
        let path_options = GenerateOptions {
            endpoint_path: Some("/custom/chat".to_string()),
            ..Default::default()
        };
        let provenance = model.response_provenance(&path_options);
        assert_eq!(
            provenance[reasoning_replay::MODEL_ENDPOINT],
            serde_json::json!(reasoning_replay::endpoint_fingerprint(
                Some(base_url),
                Some("/custom/chat")
            )
            .unwrap())
        );
    }

    #[test]
    fn reasoning_replay_rejection_retries_once_with_reset_marker() {
        use futures::StreamExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let provenance = reasoning_replay::provenance_metadata(
            Some(reasoning_replay::PROVIDER_OPENAI),
            Some("kimi-k2.8-preview"),
            reasoning_replay::endpoint_fingerprint(Some("https://gateway.example/v1"), None)
                .as_deref(),
        );
        let mut repaired_metadata = provenance.clone();
        repaired_metadata.insert(
            reasoning_replay::REASONING_REPLAY_RESET.to_string(),
            serde_json::json!(true),
        );
        let rejection = Error::http_status(
            400,
            "[openai] the reasoning_details at position 1 entry 0 has an invalid type \
             (kind=invalid_request_error)",
        );
        let repair_calls = Arc::new(AtomicUsize::new(0));
        let calls = repair_calls.clone();
        let primary: BoxStream<'static, Result<agentscope_core::model::ChatResponse>> =
            futures::stream::iter(vec![Err(rejection)]).boxed();
        let stream = repair_stream_on_reasoning_rejection(
            primary,
            true,
            move || -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>> {
                calls.fetch_add(1, Ordering::SeqCst);
                futures::stream::once(async { Ok(text_chat_response("repaired answer")) }).boxed()
            },
            provenance,
            repaired_metadata,
        );
        let items: Vec<_> = futures::executor::block_on(stream.collect::<Vec<_>>());
        assert_eq!(
            repair_calls.load(Ordering::SeqCst),
            1,
            "the repair retry happens exactly once"
        );
        assert_eq!(items.len(), 1);
        let response = items[0].as_ref().expect("repaired response");
        assert_eq!(response.content.len(), 1);
        assert_eq!(
            response.metadata[reasoning_replay::MODEL_PROVIDER],
            serde_json::json!("openai")
        );
        assert_eq!(
            response.metadata[reasoning_replay::MODEL_NAME],
            serde_json::json!("kimi-k2.8-preview")
        );
        assert_eq!(
            response.metadata[reasoning_replay::REASONING_REPLAY_RESET],
            serde_json::json!(true)
        );
    }

    #[test]
    fn unrelated_or_post_output_errors_are_not_repaired() {
        use futures::StreamExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let provenance = reasoning_replay::provenance_metadata(
            Some(reasoning_replay::PROVIDER_OPENAI),
            Some("kimi-k2.8-preview"),
            None,
        );
        let repaired_metadata = provenance.clone();
        let repair_calls = Arc::new(AtomicUsize::new(0));

        // 1. Unrelated HTTP 400 is forwarded untouched and never retried.
        let calls = repair_calls.clone();
        let primary: BoxStream<'static, Result<agentscope_core::model::ChatResponse>> =
            futures::stream::iter(vec![Err(Error::http_status(
                400,
                "max_tokens must be positive",
            ))])
            .boxed();
        let stream = repair_stream_on_reasoning_rejection(
            primary,
            true,
            move || -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>> {
                calls.fetch_add(1, Ordering::SeqCst);
                futures::stream::empty::<Result<agentscope_core::model::ChatResponse>>().boxed()
            },
            provenance.clone(),
            repaired_metadata.clone(),
        );
        let items: Vec<_> = futures::executor::block_on(stream.collect::<Vec<_>>());
        assert_eq!(repair_calls.load(Ordering::SeqCst), 0);
        assert_eq!(items.len(), 1);
        let error = items[0].as_ref().expect_err("400 propagates");
        assert_eq!(error.http_status_code(), Some(400));

        // 2. A reasoning 400 after output was already emitted is not repaired.
        let calls = repair_calls.clone();
        let primary: BoxStream<'static, Result<agentscope_core::model::ChatResponse>> =
            futures::stream::iter(vec![
                Ok(text_chat_response("partial output")),
                Err(Error::http_status(400, "reasoning_details rejected")),
            ])
            .boxed();
        let stream = repair_stream_on_reasoning_rejection(
            primary,
            true,
            move || -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>> {
                calls.fetch_add(1, Ordering::SeqCst);
                futures::stream::empty::<Result<agentscope_core::model::ChatResponse>>().boxed()
            },
            provenance.clone(),
            repaired_metadata.clone(),
        );
        let items: Vec<_> = futures::executor::block_on(stream.collect::<Vec<_>>());
        assert_eq!(repair_calls.load(Ordering::SeqCst), 0);
        assert_eq!(items.len(), 2);
        let first = items[0].as_ref().expect("first chunk");
        assert_eq!(
            first.metadata[reasoning_replay::MODEL_PROVIDER],
            serde_json::json!("openai")
        );
        assert!(first
            .metadata
            .get(reasoning_replay::REASONING_REPLAY_RESET)
            .is_none());
        assert!(items[1].is_err());

        // 3. Without model-bound metadata in the request no retry is attempted.
        let calls = repair_calls.clone();
        let primary: BoxStream<'static, Result<agentscope_core::model::ChatResponse>> =
            futures::stream::iter(vec![Err(Error::http_status(
                400,
                "reasoning_details rejected",
            ))])
            .boxed();
        let stream = repair_stream_on_reasoning_rejection(
            primary,
            false,
            move || -> BoxStream<'static, Result<agentscope_core::model::ChatResponse>> {
                calls.fetch_add(1, Ordering::SeqCst);
                futures::stream::empty::<Result<agentscope_core::model::ChatResponse>>().boxed()
            },
            provenance,
            repaired_metadata,
        );
        let items: Vec<_> = futures::executor::block_on(stream.collect::<Vec<_>>());
        assert_eq!(repair_calls.load(Ordering::SeqCst), 0);
        assert_eq!(items.len(), 1);
        assert!(items[0].is_err());
    }

    #[test]
    fn repair_retry_body_only_strips_model_bound_reasoning() {
        let base_url = "https://gateway.example/v1";
        let kimi = gateway_model("kimi-k2.8-preview", base_url);
        let history = assistant_with_provenance(
            "kimi-k2.8-preview",
            base_url,
            serde_json::json!([{
                "id": "rs_1",
                "type": "reasoning.text",
                "text": "prior thought"
            }]),
        );
        let (body, _) = kimi.prepare_body(
            vec![Msg::user("q1"), history, Msg::user("q2")],
            vec![],
            GenerateOptions::default(),
        );
        assert!(reasoning_replay::has_model_bound_reasoning(&body));

        let repaired = reasoning_replay::without_model_bound_reasoning(&body);
        assert!(!reasoning_replay::has_model_bound_reasoning(&repaired));
        let assistant = &repaired["messages"][1];
        assert!(assistant.get("reasoning_details").is_none());
        assert!(assistant["tool_calls"][0]["function"]
            .get("thought_signature")
            .is_none());
        assert_eq!(
            assistant["reasoning_content"],
            serde_json::json!("step 1 thinking")
        );
        assert_eq!(assistant["content"], serde_json::json!("minimax answer"));
        // Everything outside the model-bound reasoning metadata is identical.
        assert_eq!(repaired["model"], body["model"]);
        assert_eq!(repaired["messages"][0], body["messages"][0]);
        assert_eq!(repaired["messages"][2], body["messages"][2]);
        assert_eq!(
            assistant["tool_calls"][0]["id"],
            body["messages"][1]["tool_calls"][0]["id"]
        );
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            body["messages"][1]["tool_calls"][0]["function"]["arguments"]
        );
    }

    #[test]
    fn documents_become_text_references_instead_of_being_dropped() {
        let document = agentscope_core::DocumentBlock::builder()
            .source(Source::Url(agentscope_core::URLSource::new(
                "https://example.com/report.pdf",
            )))
            .name("report.pdf")
            .mime_type("application/pdf")
            .build();
        let ctx = ModelCreationContext::new("openai", "gateway-chat").api_key("sk-test");
        let model = OpenAiChatModel::from_context(&ctx).expect("model");
        let (body, _) = model.prepare_body(
            vec![
                Msg::user_blocks(vec![
                    ContentBlock::Text(TextBlock::new("read this")),
                    ContentBlock::Document(document.clone()),
                ]),
                Msg::builder()
                    .role(MsgRole::Assistant)
                    .content(vec![ContentBlock::Document(document)])
                    .build(),
            ],
            vec![],
            GenerateOptions::default(),
        );
        let reference =
            "[document: report.pdf, application/pdf, url: https://example.com/report.pdf]";
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2, "{body}");
        assert_eq!(parts[1]["text"], serde_json::json!(reference));
        assert_eq!(body["messages"][1]["content"], serde_json::json!(reference));
    }

    fn json_schema_response_format(strict: Option<bool>) -> ResponseFormat {
        let mut schema = serde_json::Map::new();
        schema.insert("type".into(), serde_json::json!("object"));
        ResponseFormat {
            format_type: "json_schema".into(),
            json_schema: Some(agentscope_core::formatter::JsonSchema {
                name: Some("person".into()),
                schema,
                strict,
                description: None,
            }),
        }
    }

    #[test]
    fn strict_json_schema_default_applied_when_request_unset() {
        let rf = json_schema_response_format(None);
        let out = to_response_format(&rf, Some(true)).expect("json_schema format");
        match out {
            OaiResponseFormat::JsonSchema { json_schema } => {
                assert_eq!(json_schema.strict, Some(true));
            }
            other => panic!("expected JsonSchema, got {other:?}"),
        }
    }

    #[test]
    fn schema_level_strict_wins_over_model_default() {
        let rf = json_schema_response_format(Some(false));
        let out = to_response_format(&rf, Some(true)).expect("json_schema format");
        match out {
            OaiResponseFormat::JsonSchema { json_schema } => {
                assert_eq!(json_schema.strict, Some(false));
            }
            other => panic!("expected JsonSchema, got {other:?}"),
        }
    }

    #[test]
    fn strict_omitted_when_neither_request_nor_model_sets_it() {
        let rf = json_schema_response_format(None);
        let out = to_response_format(&rf, None).expect("json_schema format");
        match out {
            OaiResponseFormat::JsonSchema { json_schema } => {
                assert_eq!(json_schema.strict, None);
            }
            other => panic!("expected JsonSchema, got {other:?}"),
        }
    }

    #[test]
    fn json_schema_description_reaches_the_request_body() {
        // MODEL-17: Java keeps the schema description (Java `JsonSchema.description`);
        // dropping it silently loses caller intent.
        let mut rf = json_schema_response_format(None);
        rf.json_schema.as_mut().expect("schema").description = Some("a person".into());
        let model = cache_capable_model();
        let options = GenerateOptions::builder().response_format(rf).build();
        let (body, _) = model.prepare_body(vec![sample_msg()], vec![], options);
        assert_eq!(
            body["response_format"]["json_schema"]["description"],
            serde_json::json!("a person")
        );
    }

    #[test]
    fn image_detail_reaches_the_image_url_part() {
        // MODEL-17: `ImageBlock.detail` maps onto `image_url.detail`; an unset
        // detail leaves the field out so the provider default applies.
        for (detail, expected) in [
            (
                Some(agentscope_core::message::ImageDetail::Low),
                Some("low"),
            ),
            (
                Some(agentscope_core::message::ImageDetail::High),
                Some("high"),
            ),
            (
                Some(agentscope_core::message::ImageDetail::Auto),
                Some("auto"),
            ),
            (None, None),
        ] {
            let mut image = ImageBlock::new(Source::Url(agentscope_core::message::URLSource::new(
                "https://example.test/cat.png",
            )));
            image.detail = detail;
            let (req, _) = build_request(
                "gpt-4o".into(),
                vec![Msg::user_blocks(vec![ContentBlock::Image(image)])],
                vec![],
                GenerateOptions::default(),
                false,
                None,
                None,
            );
            let body = serde_json::to_value(&req).unwrap();
            let part = &body["messages"][0]["content"][0]["image_url"];
            assert_eq!(part["url"], "https://example.test/cat.png");
            match expected {
                Some(expected) => assert_eq!(part["detail"], serde_json::json!(expected)),
                None => assert!(
                    part.get("detail").is_none(),
                    "detail must be omitted when unset: {part:?}"
                ),
            }
        }
    }

    #[test]
    fn non_stream_request_sets_stream_false_and_omits_stream_options() {
        // TRAINING §4.3 #6: a backend that requires a plain JSON completion
        // (e.g. Trinity-RFT, Java `TrinityModelAdapter.stream(false)`) must not
        // receive `stream: true` nor the streaming-only `stream_options`.
        let options = GenerateOptions {
            stream: Some(false),
            ..Default::default()
        };
        let (req, _) = build_request(
            "gpt-4o".into(),
            vec![sample_msg()],
            vec![],
            options,
            false,
            None,
            None,
        );
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["stream"], serde_json::json!(false));
        assert!(
            body.get("stream_options").is_none(),
            "stream_options must be omitted for a non-streaming request, got {body:?}"
        );
    }

    #[test]
    fn non_stream_completion_maps_text_tool_calls_usage_and_reasoning() {
        // A pure JSON completion (the shape returned when `stream=false`) must
        // map onto ChatResponse without any SSE machinery.
        let raw = serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1_700_000_000u64,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "checking the weather",
                    "reasoning_content": "need to call the tool",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Beijing\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": { "cached_tokens": 4 }
            }
        });
        let response: OpenAiCompletionResponse =
            serde_json::from_value(raw).expect("completion decodes");
        let mapped = completion_to_response(response).expect("completion maps");

        assert_eq!(mapped.id, "chatcmpl-1");
        assert_eq!(mapped.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(mapped.usage.input_tokens, 10);
        assert_eq!(mapped.usage.output_tokens, 5);
        assert_eq!(mapped.usage.cached_tokens, 4);
        assert!(
            matches!(&mapped.content[0], ContentBlock::Thinking(t) if t.thinking == "need to call the tool"),
            "thinking block expected, got {:?}",
            mapped.content
        );
        assert!(
            matches!(&mapped.content[1], ContentBlock::Text(t) if t.text == "checking the weather"),
            "text block expected, got {:?}",
            mapped.content
        );
        let tool = match &mapped.content[2] {
            ContentBlock::ToolUse(t) => t,
            other => panic!("expected ToolUse, got {other:?}"),
        };
        assert_eq!(tool.id, "call_1");
        assert_eq!(tool.name, "get_weather");
        assert_eq!(
            tool.input.get("city").and_then(|v| v.as_str()),
            Some("Beijing")
        );
    }

    #[test]
    fn default_options_keep_streaming_request() {
        // Regression guard: `None` (the historical default) must still produce
        // an SSE request with usage reporting, so existing callers are
        // unaffected by the new non-streaming branch.
        let (req, _) = build_request(
            "gpt-4o".into(),
            vec![sample_msg()],
            vec![],
            GenerateOptions::default(),
            false,
            None,
            None,
        );
        assert_eq!(req.stream, Some(true));
        assert_eq!(
            req.stream_options.as_ref().and_then(|o| o.include_usage),
            Some(true)
        );
    }

    fn context(model: &str) -> ModelCreationContext {
        let mut ctx = ModelCreationContext::new("openai", model);
        ctx.api_key = Some("test-key".to_string());
        ctx.base_url = Some("https://example.invalid/v1".to_string());
        ctx
    }

    #[test]
    fn provider_applies_the_model_map_before_creating_the_model() {
        let mut map = ModelMap::default();
        map.insert("fast", "gpt-4.1");
        map.insert("gpt-4.1", "gpt-4.1-2026-01-01");
        let provider = OpenAiProvider::new().with_model_map(map);
        let model = provider.create(context("fast")).unwrap();
        // Chained resolution: fast -> gpt-4.1 -> gpt-4.1-2026-01-01.
        assert_eq!(model.model_name(), "gpt-4.1-2026-01-01");
    }

    #[test]
    fn provider_reports_model_map_cycles_instead_of_looping() {
        let mut map = ModelMap::default();
        map.insert("a", "b");
        map.insert("b", "a");
        let provider = OpenAiProvider::new().with_model_map(map);
        let err = match provider.create(context("a")) {
            Ok(_) => panic!("expected a cycle error"),
            Err(error) => error,
        };
        assert!(err.to_string().contains("cycle"), "got {err}");
    }

    #[test]
    fn provider_strips_the_reasoning_suffix_and_seeds_the_thinking_knobs() {
        let provider = OpenAiProvider::new().with_reasoning_suffix(true);
        let model = provider.create(context("gpt-4o-thinking-4096")).unwrap();
        assert_eq!(model.model_name(), "gpt-4o");

        let model = provider.create(context("gpt-4o-high")).unwrap();
        assert_eq!(model.model_name(), "gpt-4o");

        // Without the opt-in the name goes through untouched.
        let model = OpenAiProvider::new()
            .create(context("gpt-4o-high"))
            .unwrap();
        assert_eq!(model.model_name(), "gpt-4o-high");
    }

    fn cache_capable_model() -> OpenAiChatModel {
        OpenAiChatModel::new("gpt-4o", Some("sk-test".to_string()), None).expect("model")
    }

    fn audio_message_block(media_type: &str, data: &str) -> Msg {
        Msg::user_blocks(vec![ContentBlock::Audio(agentscope_core::AudioBlock::new(
            Source::Base64(Base64Source::new(media_type, data)),
        ))])
    }

    #[test]
    fn user_audio_becomes_input_audio_part() {
        // MODEL-04: `AudioBlock` used to be dropped silently. Base64 wav/mp3
        // audio maps onto the `input_audio` content part (Java
        // `OpenAIMessageConverter#convertContentBlocks`).
        let (req, _) = build_request(
            "gpt-4o".into(),
            vec![audio_message_block("audio/wav", "UklGRg==")],
            vec![],
            GenerateOptions::default(),
            false,
            None,
            None,
        );
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["messages"][0]["content"][0]["type"], "input_audio");
        assert_eq!(
            body["messages"][0]["content"][0]["input_audio"]["format"],
            "wav"
        );
        assert_eq!(
            body["messages"][0]["content"][0]["input_audio"]["data"],
            "UklGRg=="
        );
    }

    #[test]
    fn unsupported_audio_format_degrades_to_a_text_reference() {
        // `opus` / `flac` are not accepted by `input_audio`, so the block must
        // be visible as text instead of being dropped or sent as a bad format.
        let (req, _) = build_request(
            "gpt-4o".into(),
            vec![audio_message_block("audio/opus", "T3B1cw==")],
            vec![],
            GenerateOptions::default(),
            false,
            None,
            None,
        );
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["messages"][0]["content"][0]["type"], "text");
        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "[Audio - unsupported format: audio/opus]"
        );
    }

    #[test]
    fn user_video_block_reaches_the_wire() {
        // MODEL-04: `VideoBlock` used to hit the catch-all arm.
        // `async-openai` cannot express a `video_url` part, so the video is
        // degraded to a text reference instead of being dropped.
        let msg = Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("watch")),
            ContentBlock::Video(agentscope_core::VideoBlock::new(Source::Url(
                agentscope_core::URLSource::new("https://example.test/clip.mp4"),
            ))),
        ]);
        let (req, _) = build_request(
            "gpt-4o".into(),
            vec![msg],
            vec![],
            GenerateOptions::default(),
            false,
            None,
            None,
        );
        let body = serde_json::to_value(&req).unwrap();
        let parts = body["messages"][0]["content"]
            .as_array()
            .expect("media blocks switch the message to the content-part array");
        assert_eq!(
            parts[1]["text"], "[Video URL: https://example.test/clip.mp4]",
            "video must surface as a text reference: {body:?}"
        );
    }

    #[test]
    fn per_call_strict_json_schema_sets_the_default_without_leaking() {
        // MODEL-09: a per-call `strictJsonSchema` knob is a provider option, not
        // a wire field, exactly like the creation-time one.
        let mut options = GenerateOptions {
            response_format: Some(json_schema_response_format(None)),
            ..Default::default()
        };
        options.additional_body_params.insert(
            STRICT_JSON_SCHEMA_OPTION.to_string(),
            serde_json::json!(true),
        );
        let (body, _) = cache_capable_model().prepare_body(vec![sample_msg()], vec![], options);
        assert_eq!(
            body["response_format"]["json_schema"]["strict"],
            serde_json::json!(true),
            "per-call knob must seed the schema default: {body:?}"
        );
        assert!(
            body.get(STRICT_JSON_SCHEMA_OPTION).is_none(),
            "provider knob leaked into the wire body: {body:?}"
        );
    }

    #[test]
    fn automatic_cache_control_marks_system_and_last_message() {
        // MODEL-03: `cache_control: true` mirrors Java
        // `OpenAIBaseFormatter#applyAutomaticCacheControl` — the final message
        // and every system message receive an ephemeral marker.
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let messages = vec![
            Msg::system("be helpful"),
            Msg::user("hello"),
            Msg::assistant("hi"),
        ];
        let (body, _) = cache_capable_model().prepare_body(messages, vec![], options);
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(
            wire[0]["content"][0]["cache_control"]["type"], "ephemeral",
            "system message must be marked: {body:?}"
        );
        assert_eq!(
            wire[2]["content"][0]["cache_control"]["type"], "ephemeral",
            "last message must be marked: {body:?}"
        );
        assert_eq!(
            wire[1]["content"],
            serde_json::json!("hello"),
            "an unmarked middle message keeps its plain string content: {body:?}"
        );
    }

    #[test]
    fn automatic_cache_control_skips_a_false_projection_and_lands_on_durable_history() {
        // The harness marks transient tail projections `_cache_control = false`; the
        // automatic breakpoint must land on the durable message before them (#4555).
        let projection = Msg::builder()
            .role(MsgRole::User)
            .text_content("runtime projection")
            .metadata_entry(
                agentscope_core::metadata_keys::CACHE_CONTROL,
                serde_json::json!(false),
            )
            .build();
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let (body, _) = cache_capable_model().prepare_body(
            vec![Msg::system("be helpful"), Msg::user("hello"), projection],
            vec![],
            options,
        );
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(
            wire[1]["content"][0]["cache_control"]["type"], "ephemeral",
            "the durable message must carry the breakpoint: {body:?}"
        );
        assert_eq!(
            wire[2]["content"],
            serde_json::json!("runtime projection"),
            "the trailing projection must stay unmarked: {body:?}"
        );
    }

    #[test]
    fn automatic_cache_control_skips_an_empty_text_message() {
        let empty = Msg::builder().role(MsgRole::User).text_content("").build();
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let (body, _) =
            cache_capable_model().prepare_body(vec![Msg::user("hello"), empty], vec![], options);
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(
            wire[0]["content"][0]["cache_control"]["type"], "ephemeral",
            "a message with no cacheable content is skipped: {body:?}"
        );
    }

    #[test]
    fn explicit_metadata_cache_control_is_honored_without_the_option() {
        // Java `OpenAIMessageConverter#applyCacheControlFromMetadata`: a message
        // that asks for caching via `_cache_control` is marked even when the
        // request-level `cache_control` option is unset.
        let marked = Msg::builder()
            .role(MsgRole::User)
            .text_content("remember this")
            .metadata_entry(
                agentscope_core::metadata_keys::CACHE_CONTROL,
                serde_json::json!(true),
            )
            .build();
        let (body, _) = cache_capable_model().prepare_body(
            vec![Msg::system("be helpful"), marked],
            vec![],
            GenerateOptions::default(),
        );
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(
            wire[1]["content"][0]["cache_control"]["type"], "ephemeral",
            "metadata directive must mark the message: {body:?}"
        );
        assert_eq!(
            wire[0]["content"],
            serde_json::json!("be helpful"),
            "without the option the system message stays unmarked: {body:?}"
        );
    }

    #[test]
    fn cache_markers_above_the_cap_skip_automatic_marking() {
        // Above `MAX_CACHE_MARKERS` explicit markers the provider only honours
        // the last N, so Java warns and adds no automatic marker at all.
        let marked = |text: &str| {
            Msg::builder()
                .role(MsgRole::Assistant)
                .text_content(text)
                .metadata_entry(
                    agentscope_core::metadata_keys::CACHE_CONTROL,
                    serde_json::json!(true),
                )
                .build()
        };
        let mut messages: Vec<Msg> = (0..5).map(|i| marked(&format!("turn {i}"))).collect();
        messages.push(Msg::user("fresh question"));
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let (body, _) = cache_capable_model().prepare_body(messages, vec![], options);
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(
            wire.last().expect("last")["content"],
            serde_json::json!("fresh question"),
            "automatic marking must be skipped above the cap: {body:?}"
        );
    }

    #[test]
    fn a_bare_error_finish_reason_is_a_retryable_failure() {
        // OpenRouter and the relays that copy it report a mid-stream failure as
        // `finish_reason: "error"` on an HTTP 200 stream. Decoding that into the
        // strict `FinishReason` enum used to fail the whole chunk with a serde
        // error; it must instead surface a retryable failure.
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "error"}]
        }))
        .expect("an unknown finish reason must not fail the chunk");
        let error = chunk_failure(&chunk).expect("the frame is a failure");
        assert!(error.is_retryable(), "the call must be retried: {error}");
        assert!(
            error.to_string().contains("finish_reason 'error'"),
            "the message must say what happened: {error}"
        );
        assert!(error.http_status_code().is_none(), "{error:?}");
    }

    #[test]
    fn a_nested_502_is_retried_and_a_nested_400_is_not() {
        // OpenRouter puts the real cause beside `finish_reason`: 502 for a broken
        // upstream, a 4xx when the request itself is the problem. The retry decision
        // must follow that code, not the fact that the stream started with 200.
        let failure = |code: u16| {
            let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": "partial output"},
                    "finish_reason": "error",
                    "error": {
                        "code": code,
                        "message": "Provider disconnected mid-stream",
                        "metadata": {"error_type": "provider_unavailable"}
                    }
                }]
            }))
            .expect("error object decodes");
            chunk_failure(&chunk).expect("the frame is a failure")
        };

        let upstream = failure(502);
        assert_eq!(upstream.http_status_code(), Some(502));
        assert!(upstream.is_retryable(), "{upstream}");

        let bad_request = failure(400);
        assert_eq!(bad_request.http_status_code(), Some(400));
        assert!(!bad_request.is_retryable(), "{bad_request}");
    }

    #[test]
    fn a_top_level_error_frame_is_a_failure() {
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "error": {
                "code": 429,
                "message": "Rate limit exceeded",
                "type": "rate_limit_error"
            }
        }))
        .expect("error frame decodes");
        let error = chunk_failure(&chunk).expect("the frame is a failure");
        assert_eq!(error.http_status_code(), Some(429));
        assert!(error.is_retryable(), "{error}");
    }

    #[test]
    fn a_statusless_named_permanent_cause_is_not_retried() {
        // Without a status the named cause still decides: a relayed request error
        // would fail identically on a replay, so it must not burn the retry budget.
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "error",
                "error": {"message": "bad tool schema", "type": "invalid_request_error"}
            }]
        }))
        .expect("error object decodes");
        let error = chunk_failure(&chunk).expect("the frame is a failure");
        assert!(!error.is_retryable(), "{error}");
    }

    #[test]
    fn a_statusless_error_object_is_retried() {
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "error",
                "error": {"message": "upstream vanished"}
            }]
        }))
        .expect("error object decodes");
        let error = chunk_failure(&chunk).expect("the frame is a failure");
        assert!(error.is_retryable(), "{error}");
    }

    #[test]
    fn a_non_standard_finish_reason_does_not_break_the_stream() {
        // Zhipu reports `finish_reason: "sensitive"` when its content filter fires.
        // The chunk must still decode and the reason must reach the final response
        // verbatim, so the turn is neither aborted nor silently rewritten to stop.
        let chunk: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "id": "r9",
            "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "sensitive"}]
        }))
        .expect("an unknown finish reason must not fail the chunk");
        assert!(chunk_failure(&chunk).is_none(), "not a failure frame");

        let mut inc = StreamIncrementer::default();
        let first = inc.accumulate(&chunk).expect("text delta");
        assert!(matches!(&first.content[0], ContentBlock::Text(t) if t.text == "hi"));

        let tail: OpenAiStreamChunk = serde_json::from_value(serde_json::json!({
            "id": "r9",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "function": {"name": "lookup", "arguments": "{}"}
                }]},
                "finish_reason": "sensitive"
            }]
        }))
        .expect("chunk decodes");
        inc.accumulate(&tail);
        let final_resp = inc.into_final().expect("final response").expect("ok");
        assert_eq!(final_resp.finish_reason.as_deref(), Some("sensitive"));
    }

    #[test]
    fn a_non_streaming_error_object_is_reported_not_returned_as_content() {
        let response: OpenAiCompletionResponse = serde_json::from_value(serde_json::json!({
            "id": "chatcmpl-err",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "partial output"},
                "finish_reason": "error",
                "error": {"code": 503, "message": "Provider unavailable"}
            }]
        }))
        .expect("completion decodes");
        let error = match completion_to_response(response) {
            Ok(_) => panic!("a failed generation must not become a reply"),
            Err(error) => error,
        };
        assert_eq!(error.http_status_code(), Some(503));
        assert!(error.is_retryable(), "{error}");
    }

    #[test]
    fn default_registry_routes_bare_grok_ids_to_xai_before_the_openai_catch_all() {
        let registry = default_registry();
        assert_eq!(
            registry.len(),
            5,
            "xai + siliconflow + openrouter + volcengine + openai"
        );
        // An empty base provider id skips the `provider:model` split, so resolution walks the
        // registry in registration order. `OpenAiProvider` claims every model id and builds
        // without a key; `XAiProvider` requires `XAI_API_KEY`, so the key error proves xai came
        // first (an openai fallback would resolve successfully instead).
        let saved = std::env::var("XAI_API_KEY").ok();
        std::env::remove_var("XAI_API_KEY");
        let resolved = registry.resolve_with("grok-4", ModelCreationContext::new("", "grok-4"));
        if let Some(value) = saved {
            std::env::set_var("XAI_API_KEY", value);
        }
        let error = resolved.err().expect(
            "the xai provider must claim a bare grok id first: the openai catch-all builds without a key",
        );
        assert!(
            error.to_string().contains("XAI_API_KEY"),
            "the xai provider's key error proves it claimed the id: {error}"
        );
    }
}
