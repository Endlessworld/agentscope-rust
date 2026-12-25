//! SiliconFlow provider on the OpenAI-compatible Chat Completions wire.
//!
//! Mirrors Java `SiliconFlowModelProvider` (`a05c42637`): registered under the
//! `siliconflow` provider id ahead of the catch-all `OpenAiProvider`, uses the
//! context API key else `SILICONFLOW_API_KEY`, defaults to
//! `https://api.siliconflow.cn/v1` (env `SILICONFLOW_BASE_URL` in between) and
//! reuses [`OpenAiChatModel`]. The Java `SiliconFlowFormatter` rules (strip the
//! tool `strict` flag, keep only `max_tokens`) are selected explicitly through
//! the `vendorRules` knob so vendor-looking model names (`deepseek-ai/...`,
//! `Qwen/...`) never trip the model-name based vendor rules.

use std::sync::Arc;

use serde_json::json;

use agentscope_core::error::{Error, Result};
use agentscope_core::model::provider::{ModelCreationContext, ModelProvider};
use agentscope_core::model::Model;

use super::{
    OpenAiChatModel, ENABLE_THINKING_OPTION, NATIVE_STRUCTURED_OUTPUT_OPTION,
    SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION, VENDOR_RULES_OPTION,
};

/// The `siliconflow` provider id.
const PROVIDER_ID: &str = "siliconflow";
/// Prefix of a SiliconFlow model id (`siliconflow:<model>`).
const PREFIX: &str = "siliconflow:";
/// Official SiliconFlow API endpoint (`SiliconFlowModelProvider#DEFAULT_BASE_URL`).
pub const DEFAULT_BASE_URL: &str = "https://api.siliconflow.cn/v1";
/// Environment variable holding the API key.
pub const API_KEY_ENV: &str = "SILICONFLOW_API_KEY";
/// Environment variable overriding [`DEFAULT_BASE_URL`].
pub const BASE_URL_ENV: &str = "SILICONFLOW_BASE_URL";
/// Wire field carrying the thinking toggle (`enable_thinking`).
const ENABLE_THINKING_FIELD: &str = "enable_thinking";
/// Value of the [`VENDOR_RULES_OPTION`] knob selecting the SiliconFlow rules.
const VENDOR_RULES: &str = "siliconflow";

/// Environment variable lookup used to resolve [`API_KEY_ENV`] and [`BASE_URL_ENV`].
type EnvLookup = fn(&str) -> Option<String>;

/// Provider for SiliconFlow models through the OpenAI-compatible API.
pub struct SiliconFlowProvider {
    env: EnvLookup,
}

impl Default for SiliconFlowProvider {
    fn default() -> Self {
        Self {
            env: |key| std::env::var(key).ok(),
        }
    }
}

impl SiliconFlowProvider {
    /// Creates a provider that reads the process environment.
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
                "Unsupported SiliconFlow model id: {model_id}"
            )));
        };
        let api_key = trim_to_null(ctx.api_key.as_deref())
            .or_else(|| trim_to_null((self.env)(API_KEY_ENV).as_deref()))
            .ok_or_else(|| {
                Error::Model(format!(
                    "Environment variable {API_KEY_ENV} is required to auto-create model: {model_id}"
                ))
            })?;
        let base_url = crate::common::resolve_base_url_with(
            ctx.base_url.clone(),
            BASE_URL_ENV,
            DEFAULT_BASE_URL,
            self.env,
        );
        let model_name = model_name.to_string();

        ctx.model = model_name;
        ctx.api_key = Some(api_key);
        ctx.base_url = Some(base_url);
        ctx.stream = Some(ctx.stream.unwrap_or(true));
        let params = &mut ctx.options.additional_body_params;
        // Provider knobs: both capability flags are off on SiliconFlow and an
        // explicit caller option wins. `from_context` strips them (and
        // `enableThinking`) from the request options, so they never reach the
        // wire.
        params
            .entry(NATIVE_STRUCTURED_OUTPUT_OPTION.to_string())
            .or_insert(json!(false));
        params
            .entry(SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string())
            .or_insert(json!(false));
        // Tri-state thinking toggle: the wire field is only written when the
        // caller supplied the knob (`enableThinking`), never by default.
        if let Some(enabled) = params
            .get(ENABLE_THINKING_OPTION)
            .and_then(serde_json::Value::as_bool)
        {
            params
                .entry(ENABLE_THINKING_FIELD.to_string())
                .or_insert(json!(enabled));
        }
        // The SiliconFlow formatter rules are selected explicitly: the model
        // name must not fall into the DeepSeek/Qwen vendor rules. `prepare_body`
        // consumes this knob.
        params
            .entry(VENDOR_RULES_OPTION.to_string())
            .or_insert(json!(VENDOR_RULES));
        Ok(OpenAiChatModel::from_context(&ctx)?.with_reasoning_passback(true))
    }
}

impl ModelProvider for SiliconFlowProvider {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn supports(&self, model: &str) -> bool {
        // Prefixed ids only: the catch-all `OpenAiProvider` keeps every bare id
        // (SiliconFlow model names such as `Qwen/Qwen3-8B` have no usable bare
        // prefix).
        model
            .trim()
            .strip_prefix(PREFIX)
            .is_some_and(|rest| !rest.trim().is_empty())
    }

    fn create(&self, ctx: ModelCreationContext) -> Result<Arc<dyn Model>> {
        Ok(Arc::new(self.build(ctx)?))
    }
}

/// Strips an optional `siliconflow:` prefix and surrounding whitespace.
fn bare_model(model_id: &str) -> Option<&str> {
    let model = model_id.strip_prefix(PREFIX).unwrap_or(model_id).trim();
    (!model.is_empty()).then_some(model)
}

/// Renders a model id in its `siliconflow:<model>` form for error messages.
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
    use agentscope_core::model::tool_schema::ToolSchema;
    use async_openai::config::Config as _;

    fn ctx(model: &str) -> ModelCreationContext {
        ModelCreationContext::new("siliconflow", model).api_key("ctx-key")
    }

    fn provider() -> SiliconFlowProvider {
        SiliconFlowProvider::new().with_env(|_| Some("env-key".to_string()))
    }

    fn assistant_with_thinking(thinking: &str) -> Msg {
        Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(ThinkingBlock::new(thinking)),
                ContentBlock::Text(TextBlock::new("answer")),
            ])
            .build()
    }

    #[test]
    fn provider_id_and_supports_claim_only_prefixed_ids() {
        let provider = provider();
        assert_eq!(provider.provider_id(), "siliconflow");
        assert!(provider.supports("siliconflow:Qwen/Qwen3-8B"));
        assert!(provider.supports(" siliconflow:deepseek-ai/DeepSeek-V3 "));
        assert!(!provider.supports("Qwen/Qwen3-8B"));
        assert!(!provider.supports("gpt-4o"));
        assert!(!provider.supports("siliconflow:"));
        assert!(!provider.supports("siliconflow:   "));
        assert!(!provider.supports("   "));
    }

    #[test]
    fn full_registry_resolves_siliconflow_ids_through_this_provider() {
        let registry = crate::assembly::full_registry(
            crate::assembly::ProtocolImplementations::full_capability(),
        );
        // `can_resolve` probes `supports` with the bare model part, which this
        // provider does not claim (MODEL-48); `resolve_with` still routes it.
        assert!(!registry.can_resolve("siliconflow:Qwen/Qwen3-8B"));
        let model = registry
            .resolve_with(
                "siliconflow:Qwen/Qwen3-8B",
                ModelCreationContext::new("siliconflow", "Qwen/Qwen3-8B").api_key("k"),
            )
            .expect("model");
        assert_eq!(model.model_name(), "Qwen/Qwen3-8B");
    }

    #[test]
    fn an_empty_model_id_is_rejected() {
        let err = provider()
            .create(ModelCreationContext::new("siliconflow", ""))
            .err()
            .expect("empty id must be rejected");
        assert!(
            err.to_string()
                .contains("Unsupported SiliconFlow model id: siliconflow:"),
            "got {err}"
        );

        let err = provider()
            .create(ModelCreationContext::new("siliconflow", "siliconflow:  "))
            .err()
            .expect("blank model must be rejected");
        assert!(
            err.to_string()
                .contains("Unsupported SiliconFlow model id: siliconflow:"),
            "got {err}"
        );
    }

    #[test]
    fn api_key_comes_from_the_context_then_the_environment() {
        let err = SiliconFlowProvider::new()
            .with_env(|_| None)
            .create(ModelCreationContext::new("siliconflow", "Qwen/Qwen3-8B"))
            .err()
            .expect("no key anywhere must fail");
        assert!(
            err.to_string().contains(
                "Environment variable SILICONFLOW_API_KEY is required to auto-create model: siliconflow:Qwen/Qwen3-8B"
            ),
            "got {err}"
        );

        // A blank environment value counts as absent.
        let err = SiliconFlowProvider::new()
            .with_env(|_| Some("   ".to_string()))
            .create(ModelCreationContext::new("siliconflow", "Qwen/Qwen3-8B"))
            .err()
            .expect("blank env key must fail");
        assert!(err.to_string().contains("SILICONFLOW_API_KEY"), "got {err}");

        // A non-blank context key wins and never consults the environment for the key
        // (the base URL still resolves through `SILICONFLOW_BASE_URL` when absent).
        fn panic_on_key_env(key: &str) -> Option<String> {
            if key == API_KEY_ENV {
                panic!("the environment must not be consulted when the context carries a key");
            }
            None
        }
        SiliconFlowProvider::new()
            .with_env(panic_on_key_env)
            .create(ctx("Qwen/Qwen3-8B"))
            .expect("context key must suffice");

        // A blank context key falls back to the environment.
        SiliconFlowProvider::new()
            .with_env(|_| Some("env-key".to_string()))
            .create(ModelCreationContext::new("siliconflow", "Qwen/Qwen3-8B").api_key("   "))
            .expect("env key must be used");
    }

    #[test]
    fn the_base_url_falls_back_to_the_environment_then_the_default() {
        let model = SiliconFlowProvider::new()
            .with_env(|_| None)
            .build(ctx("Qwen/Qwen3-8B"))
            .expect("model");
        assert_eq!(model.client().config().api_base(), DEFAULT_BASE_URL);

        let model = SiliconFlowProvider::new()
            .with_env(|key| (key == BASE_URL_ENV).then(|| "https://gateway.test/v1".to_string()))
            .build(ctx("Qwen/Qwen3-8B"))
            .expect("model");
        assert_eq!(
            model.client().config().api_base(),
            "https://gateway.test/v1"
        );

        let mut explicit = ctx("Qwen/Qwen3-8B");
        explicit.base_url = Some("https://explicit.test/v1".to_string());
        let model = SiliconFlowProvider::new()
            .with_env(|key| (key == BASE_URL_ENV).then(|| "https://gateway.test/v1".to_string()))
            .build(explicit)
            .expect("model");
        assert_eq!(
            model.client().config().api_base(),
            "https://explicit.test/v1"
        );
    }

    #[test]
    fn capability_knobs_default_off_and_a_caller_option_wins() {
        let model = provider().build(ctx("Qwen/Qwen3-8B")).expect("model");
        assert!(!model.supports_native_structured_output());
        assert!(!model.supports_native_structured_output_with_tools());
        assert!(!model.supports_tool_choice_specific());

        let (body, streaming) =
            model.prepare_body(vec![Msg::user("hi")], vec![], GenerateOptions::default());
        assert!(streaming, "streaming is the default");
        for knob in [
            NATIVE_STRUCTURED_OUTPUT_OPTION,
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
            VENDOR_RULES_OPTION,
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
        let mut overridden = ctx("Qwen/Qwen3-8B");
        overridden.options = options;
        let model = provider().build(overridden).expect("model");
        assert!(model.supports_native_structured_output());
        assert!(model.supports_tool_choice_specific());
    }

    #[test]
    fn the_formatter_rules_shape_the_request_body() {
        let mut creation = ctx("meta-llama/Llama-3.3-70B-Instruct");
        creation
            .options
            .additional_body_params
            .insert(ENABLE_THINKING_OPTION.to_string(), json!(true));
        let model = provider().build(creation).expect("model");
        let tools = vec![ToolSchema::new("get_weather", "weather").strict(true)];
        let mut options = GenerateOptions::default();
        options.max_completion_tokens = Some(128);
        let (body, _) = model.prepare_body(
            vec![Msg::user("hi"), assistant_with_thinking("step 1")],
            tools,
            options,
        );
        // Only `max_tokens` is sent (moved over from `max_completion_tokens`).
        assert_eq!(body["max_tokens"], json!(128), "{body}");
        assert!(body.get("max_completion_tokens").is_none(), "{body}");
        // The tool `strict` flag is stripped.
        assert!(
            body["tools"][0]["function"].get("strict").is_none(),
            "{body}"
        );
        // The assistant thinking block is replayed as `reasoning_content`.
        assert_eq!(body["messages"][1]["reasoning_content"], json!("step 1"));
        // The tri-state knob writes `enable_thinking` and never leaks itself.
        assert_eq!(body["enable_thinking"], json!(true));
        assert!(body.get(ENABLE_THINKING_OPTION).is_none(), "{body}");
        assert!(body.get(VENDOR_RULES_OPTION).is_none(), "{body}");
    }

    #[test]
    fn vendor_looking_model_names_keep_the_siliconflow_rules() {
        // `deepseek-ai/DeepSeek-V3` must not fall into the DeepSeek vendor
        // rules (which would backfill `reasoning_content` on assistant turns).
        let model = provider()
            .build(ctx("deepseek-ai/DeepSeek-V3"))
            .expect("model");
        let mut options = GenerateOptions::default();
        options.max_completion_tokens = Some(64);
        let (body, _) = model.prepare_body(vec![Msg::user("hi")], vec![], options);
        assert_eq!(body["max_tokens"], json!(64), "{body}");
        assert!(body.get("max_completion_tokens").is_none(), "{body}");
        assert!(body.get(VENDOR_RULES_OPTION).is_none(), "{body}");
    }

    #[test]
    fn per_call_knobs_are_consumed_instead_of_leaking_onto_the_wire() {
        let model = provider()
            .build(ctx("deepseek-ai/DeepSeek-V3"))
            .expect("model");
        let tools = vec![ToolSchema::new("get_weather", "weather").strict(true)];

        // A per-call `enableThinking` is not translated at call time, so it is
        // dropped instead of sent as a top-level wire field; the creation-time
        // SiliconFlow rules still run.
        let mut options = GenerateOptions::default();
        options
            .additional_body_params
            .insert(ENABLE_THINKING_OPTION.to_string(), json!(true));
        let (body, _) = model.prepare_body(vec![Msg::user("hi")], tools.clone(), options);
        assert!(body.get(ENABLE_THINKING_OPTION).is_none(), "{body}");
        assert!(
            body["tools"][0]["function"].get("strict").is_none(),
            "{body}"
        );

        // A non-string `vendorRules` override is an explicit unknown override and
        // disables the rules; it never falls back to the name-based DeepSeek rules.
        let mut options = GenerateOptions::default();
        options
            .additional_body_params
            .insert(VENDOR_RULES_OPTION.to_string(), json!(123));
        let (body, _) = model.prepare_body(vec![Msg::user("hi")], tools, options);
        assert!(body.get(VENDOR_RULES_OPTION).is_none(), "{body}");
        assert_eq!(
            body["tools"][0]["function"]["strict"],
            json!(true),
            "a non-string override must not fall back to name inference: {body}"
        );
    }

    #[test]
    fn the_stream_flag_defaults_to_true_and_honours_an_explicit_false() {
        let mut ctx = ctx("Qwen/Qwen3-8B");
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
