//! Volcengine Ark (Doubao) provider on the OpenAI-compatible Chat Completions
//! wire.
//!
//! Mirrors Java `VolcengineModelProvider` (`a2af5f9a4`): registered under the
//! `volcengine` provider id ahead of the catch-all `OpenAiProvider`, uses the
//! context API key else `VOLCENGINE_API_KEY`, defaults to
//! `https://ark.cn-beijing.volces.com/api/v3` (no base-URL env fallback, like
//! Java) and reuses [`OpenAiChatModel`].
//!
//! Known differences (recorded in `MODEL__GAP_TRACKER.md` MODEL-50): the Java
//! `VolcengineFormatter` rewrites audio parts into Ark's `input_audio.url` /
//! `aac` / `m4a` shapes, converts audio inside tool results and reads local
//! `file:` audio on a request scheduler. None of those are ported here: audio
//! keeps the generic OpenAI mapping (base64 wav/mp3 as `input_audio`, URL /
//! unsupported formats degraded to a text reference, `DataBlock` dropped).

use std::sync::Arc;

use serde_json::json;

use agentscope_core::error::{Error, Result};
use agentscope_core::model::provider::{ModelCreationContext, ModelProvider};
use agentscope_core::model::Model;

use super::{
    OpenAiChatModel, ENABLE_THINKING_OPTION, NATIVE_STRUCTURED_OUTPUT_OPTION,
    SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
};

/// The `volcengine` provider id.
const PROVIDER_ID: &str = "volcengine";
/// Prefix of a Volcengine model id (`volcengine:<model>`).
const PREFIX: &str = "volcengine:";
/// Official Volcengine Ark API endpoint (`VolcengineModelProvider#DEFAULT_BASE_URL`).
pub const DEFAULT_BASE_URL: &str = "https://ark.cn-beijing.volces.com/api/v3";
/// Environment variable holding the API key.
pub const API_KEY_ENV: &str = "VOLCENGINE_API_KEY";
/// Wire field carrying the Ark thinking object (`{"type":"enabled"|"disabled"}`).
const THINKING_FIELD: &str = "thinking";

/// Environment variable lookup used to resolve [`API_KEY_ENV`].
type EnvLookup = fn(&str) -> Option<String>;

/// Provider for Volcengine Ark models through the OpenAI-compatible API.
pub struct VolcengineProvider {
    env: EnvLookup,
}

impl Default for VolcengineProvider {
    fn default() -> Self {
        Self {
            env: |key| std::env::var(key).ok(),
        }
    }
}

impl VolcengineProvider {
    /// Creates a provider that reads [`API_KEY_ENV`] from the process environment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the environment lookup (tests inject a fixed source).
    pub fn with_env(mut self, env: EnvLookup) -> Self {
        self.env = env;
        self
    }

    /// Builds the concrete chat model for `ctx`.
    fn build(&self, mut ctx: ModelCreationContext) -> Result<OpenAiChatModel> {
        let model_id = full_id(&ctx.model);
        let Some(model_name) = bare_model(&ctx.model) else {
            return Err(Error::Model(format!(
                "Unsupported Volcengine model id: {model_id}"
            )));
        };
        let api_key = trim_to_null(ctx.api_key.as_deref())
            .or_else(|| trim_to_null((self.env)(API_KEY_ENV).as_deref()))
            .ok_or_else(|| {
                Error::Model(format!(
                    "Environment variable {API_KEY_ENV} is required to auto-create model: {model_id}"
                ))
            })?;
        // Java: `firstNonBlank(context.baseUrl, DEFAULT_BASE_URL)` - no env
        // fallback for Volcengine.
        let base_url =
            trim_to_null(ctx.base_url.as_deref()).unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let model_name = model_name.to_string();

        ctx.model = model_name;
        ctx.api_key = Some(api_key);
        ctx.base_url = Some(base_url);
        ctx.stream = Some(ctx.stream.unwrap_or(true));
        let params = &mut ctx.options.additional_body_params;
        // Provider knobs: both capability flags are off on Volcengine and an
        // explicit caller option wins. `from_context` strips them (and
        // `enableThinking`) from the request options, so they never reach the
        // wire.
        params
            .entry(NATIVE_STRUCTURED_OUTPUT_OPTION.to_string())
            .or_insert(json!(false));
        params
            .entry(SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string())
            .or_insert(json!(false));
        // Tri-state thinking toggle: only written when the caller supplied the
        // knob (`enableThinking`). A caller-provided `thinking` object wins
        // (Java `mergeOptions(userOptions, defaults)`).
        if let Some(enabled) = params
            .get(ENABLE_THINKING_OPTION)
            .and_then(serde_json::Value::as_bool)
        {
            let thinking_type = if enabled { "enabled" } else { "disabled" };
            params
                .entry(THINKING_FIELD.to_string())
                .or_insert(json!({ "type": thinking_type }));
        }
        Ok(OpenAiChatModel::from_context(&ctx)?.with_reasoning_passback(true))
    }
}

impl ModelProvider for VolcengineProvider {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn supports(&self, model: &str) -> bool {
        // Prefixed ids only: the catch-all `OpenAiProvider` keeps every bare id
        // (Ark ids such as `doubao-seed-1-6-250615` / `ep-2024...` are not
        // claimed by name).
        model
            .trim()
            .strip_prefix(PREFIX)
            .is_some_and(|rest| !rest.trim().is_empty())
    }

    fn create(&self, ctx: ModelCreationContext) -> Result<Arc<dyn Model>> {
        Ok(Arc::new(self.build(ctx)?))
    }
}

/// Strips an optional `volcengine:` prefix and surrounding whitespace.
fn bare_model(model_id: &str) -> Option<&str> {
    let model = model_id.strip_prefix(PREFIX).unwrap_or(model_id).trim();
    (!model.is_empty()).then_some(model)
}

/// Renders a model id in its `volcengine:<model>` form for error messages.
fn full_id(model_id: &str) -> String {
    let model = model_id.trim();
    if model.starts_with(PREFIX) {
        model.to_string()
    } else {
        format!("{PREFIX}{model}")
    }
}

fn trim_to_null(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    use agentscope_core::message::{ContentBlock, Msg, MsgRole, TextBlock, ThinkingBlock};
    use agentscope_core::model::generate_options::GenerateOptions;
    use async_openai::config::Config as _;

    const ARK_ID: &str = "doubao-seed-1-6-250615";

    fn ctx(model: &str) -> ModelCreationContext {
        ModelCreationContext::new("volcengine", model).api_key("ctx-key")
    }

    fn provider() -> VolcengineProvider {
        VolcengineProvider::new().with_env(|_| Some("env-key".to_string()))
    }

    fn with_enable_thinking(enabled: bool) -> GenerateOptions {
        let mut options = GenerateOptions::default();
        options
            .additional_body_params
            .insert(ENABLE_THINKING_OPTION.to_string(), json!(enabled));
        options
    }

    fn body_for(options: GenerateOptions, messages: Vec<Msg>) -> serde_json::Value {
        let mut custom = ctx(ARK_ID);
        custom.options = options;
        let model = provider().build(custom).expect("model");
        let (body, _) = model.prepare_body(messages, vec![], GenerateOptions::default());
        body
    }

    #[test]
    fn provider_id_and_supports_claim_only_prefixed_ids() {
        let provider = provider();
        assert_eq!(provider.provider_id(), "volcengine");
        assert!(provider.supports("volcengine:doubao-seed-1-6-250615"));
        assert!(provider.supports(" volcengine:ep-2024-01-01 "));
        assert!(!provider.supports("doubao-seed-1-6-250615"));
        assert!(!provider.supports("gpt-4o"));
        assert!(!provider.supports("volcengine:"));
        assert!(!provider.supports("volcengine:   "));
        assert!(!provider.supports("   "));
    }

    #[test]
    fn full_registry_resolves_volcengine_ids_through_this_provider() {
        let registry = crate::assembly::full_registry(
            crate::assembly::ProtocolImplementations::full_capability(),
        );
        // `can_resolve` probes `supports` with the bare model part, which this
        // provider does not claim (MODEL-50); `resolve_with` still routes it.
        assert!(!registry.can_resolve("volcengine:doubao-seed-1-6-250615"));
        let model = registry
            .resolve_with(
                "volcengine:doubao-seed-1-6-250615",
                ModelCreationContext::new("volcengine", ARK_ID).api_key("k"),
            )
            .expect("model");
        assert_eq!(model.model_name(), ARK_ID);
    }

    #[test]
    fn an_empty_model_id_is_rejected() {
        let err = provider()
            .create(ModelCreationContext::new("volcengine", ""))
            .err()
            .expect("empty id must be rejected");
        assert!(
            err.to_string()
                .contains("Unsupported Volcengine model id: volcengine:"),
            "got {err}"
        );
    }

    #[test]
    fn api_key_comes_from_the_context_then_the_environment() {
        let err = VolcengineProvider::new()
            .with_env(|_| None)
            .create(ModelCreationContext::new("volcengine", ARK_ID))
            .err()
            .expect("no key anywhere must fail");
        assert!(
            err.to_string().contains(
                "Environment variable VOLCENGINE_API_KEY is required to auto-create model: volcengine:doubao-seed-1-6-250615"
            ),
            "got {err}"
        );

        // A blank environment value counts as absent.
        let err = VolcengineProvider::new()
            .with_env(|_| Some("   ".to_string()))
            .create(ModelCreationContext::new("volcengine", ARK_ID))
            .err()
            .expect("blank env key must fail");
        assert!(err.to_string().contains("VOLCENGINE_API_KEY"), "got {err}");

        // A non-blank context key wins and never consults the environment.
        fn panic_env(_key: &str) -> Option<String> {
            panic!("the environment must not be consulted when the context carries a key")
        }
        VolcengineProvider::new()
            .with_env(panic_env)
            .create(ctx(ARK_ID))
            .expect("context key must suffice");

        // A blank context key falls back to the environment.
        VolcengineProvider::new()
            .with_env(|_| Some("env-key".to_string()))
            .create(ModelCreationContext::new("volcengine", ARK_ID).api_key("   "))
            .expect("env key must be used");
    }

    #[test]
    fn the_base_url_defaults_without_an_env_fallback() {
        // Even when a `VOLCENGINE_BASE_URL`-style env var exists the provider
        // ignores it (Java only reads `context.baseUrl`).
        let model = VolcengineProvider::new()
            .with_env(|key| {
                (key == "VOLCENGINE_BASE_URL").then(|| "https://env.test/v3".to_string())
            })
            .build(ctx(ARK_ID))
            .expect("model");
        assert_eq!(model.client().config().api_base(), DEFAULT_BASE_URL);

        let mut explicit = ctx(ARK_ID);
        explicit.base_url = Some("https://explicit.test/api/v3".to_string());
        let model = provider().build(explicit).expect("model");
        assert_eq!(
            model.client().config().api_base(),
            "https://explicit.test/api/v3"
        );
    }

    #[test]
    fn capability_knobs_default_off_and_a_caller_option_wins() {
        let model = provider().build(ctx(ARK_ID)).expect("model");
        assert!(!model.supports_native_structured_output());
        assert!(!model.supports_native_structured_output_with_tools());
        assert!(!model.supports_tool_choice_specific());

        let (body, streaming) =
            model.prepare_body(vec![Msg::user("hi")], vec![], GenerateOptions::default());
        assert!(streaming, "streaming is the default");
        for knob in [
            NATIVE_STRUCTURED_OUTPUT_OPTION,
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
            ENABLE_THINKING_OPTION,
        ] {
            assert!(
                body.get(knob).is_none(),
                "provider knob '{knob}' leaked onto the wire: {body}"
            );
        }

        let mut options = GenerateOptions::default();
        options
            .additional_body_params
            .insert(NATIVE_STRUCTURED_OUTPUT_OPTION.to_string(), json!(true));
        options.additional_body_params.insert(
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string(),
            json!(true),
        );
        let mut overridden = ctx(ARK_ID);
        overridden.options = options;
        let model = provider().build(overridden).expect("model");
        assert!(model.supports_native_structured_output());
        assert!(model.supports_tool_choice_specific());
    }

    #[test]
    fn the_enable_thinking_knob_writes_the_ark_thinking_object() {
        let body = body_for(with_enable_thinking(true), vec![Msg::user("hi")]);
        assert_eq!(body["thinking"], json!({"type": "enabled"}), "{body}");
        assert!(body.get(ENABLE_THINKING_OPTION).is_none(), "{body}");

        let body = body_for(with_enable_thinking(false), vec![Msg::user("hi")]);
        assert_eq!(body["thinking"], json!({"type": "disabled"}), "{body}");

        // Without the knob no `thinking` field is sent at all.
        let body = body_for(GenerateOptions::default(), vec![Msg::user("hi")]);
        assert!(body.get("thinking").is_none(), "{body}");
    }

    #[test]
    fn a_caller_thinking_object_wins_over_the_knob() {
        let mut options = with_enable_thinking(true);
        options
            .additional_body_params
            .insert("thinking".to_string(), json!({"type": "auto"}));
        let body = body_for(options, vec![Msg::user("hi")]);
        assert_eq!(body["thinking"], json!({"type": "auto"}), "{body}");
    }

    #[test]
    fn assistant_thinking_is_replayed_as_reasoning_content() {
        let assistant = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(ThinkingBlock::new("step 1")),
                ContentBlock::Thinking(ThinkingBlock::new("step 2")),
                ContentBlock::Text(TextBlock::new("answer")),
            ])
            .build();
        let mut options = GenerateOptions::default();
        options.reasoning_effort = Some("ultra".to_string());
        let body = body_for(options, vec![Msg::user("hi"), assistant]);
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            json!("step 1\nstep 2"),
            "{body}"
        );
        // An unknown reasoning effort is passed through verbatim.
        assert_eq!(body["reasoning_effort"], json!("ultra"), "{body}");
    }

    #[test]
    fn the_stream_flag_defaults_to_true_and_honours_an_explicit_false() {
        let mut ctx = ctx(ARK_ID);
        ctx.stream = Some(false);
        let model = provider().build(ctx).expect("model");
        let (_, streaming) =
            model.prepare_body(vec![Msg::user("hi")], vec![], GenerateOptions::default());
        assert!(
            !streaming,
            "an explicit stream=false must reach the request"
        );
    }
}
