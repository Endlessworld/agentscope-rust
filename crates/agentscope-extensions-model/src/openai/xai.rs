//! xAI (Grok) provider on the OpenAI-compatible Chat Completions wire.
//!
//! Mirrors Java `XAIModelProvider` (`4ce52319a`): registered under the `xai`
//! provider id ahead of the catch-all `OpenAiProvider`, uses the context API
//! key else `XAI_API_KEY`, defaults to the official `https://api.x.ai/v1`
//! endpoint and reuses [`OpenAiChatModel`].

use std::sync::Arc;

use agentscope_core::error::{Error, Result};
use agentscope_core::model::provider::{ModelCreationContext, ModelProvider};
use agentscope_core::model::Model;

use super::{
    OpenAiChatModel, NATIVE_STRUCTURED_OUTPUT_OPTION, SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
};

/// The `xai` provider id.
const PROVIDER_ID: &str = "xai";
/// Prefix of an xAI model id (`xai:<model>`).
const PREFIX: &str = "xai:";
/// Official xAI API endpoint (`XAIModelProvider#DEFAULT_BASE_URL`).
pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
/// Environment variable holding the API key.
pub const API_KEY_ENV: &str = "XAI_API_KEY";

/// Environment variable lookup used to resolve [`API_KEY_ENV`].
type EnvLookup = fn(&str) -> Option<String>;

/// Provider for xAI / Grok models through the OpenAI-compatible API.
pub struct XAiProvider {
    env: EnvLookup,
}

impl Default for XAiProvider {
    fn default() -> Self {
        Self {
            env: |key| std::env::var(key).ok(),
        }
    }
}

impl XAiProvider {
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
        let claimed = bare_model(&ctx.model).filter(|model| model.starts_with("grok"));
        let Some(model_name) = claimed else {
            return Err(Error::Model(format!(
                "Unsupported xAI model id: {model_id}"
            )));
        };
        let api_key = trim_to_null(ctx.api_key.as_deref())
            .or_else(|| trim_to_null((self.env)(API_KEY_ENV).as_deref()))
            .ok_or_else(|| {
                Error::Model(format!(
                    "Environment variable {API_KEY_ENV} is required to auto-create model: {model_id}"
                ))
            })?;
        let base_url =
            trim_to_null(ctx.base_url.as_deref()).unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let official = base_url.trim_end_matches('/') == DEFAULT_BASE_URL;
        let model_name = model_name.to_string();

        ctx.model = model_name;
        ctx.api_key = Some(api_key);
        ctx.base_url = Some(base_url);
        ctx.stream = Some(ctx.stream.unwrap_or(true));
        // Provider knobs: defaults follow the official endpoint (`official`),
        // and an explicit caller option wins. `from_context` strips both from
        // the request options, so they never reach the wire.
        let params = &mut ctx.options.additional_body_params;
        params
            .entry(NATIVE_STRUCTURED_OUTPUT_OPTION.to_string())
            .or_insert(serde_json::Value::Bool(official));
        params
            .entry(SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string())
            .or_insert(serde_json::Value::Bool(official));
        OpenAiChatModel::from_context(&ctx)
    }
}

impl ModelProvider for XAiProvider {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn supports(&self, model: &str) -> bool {
        // Bare Grok ids only: the catch-all `OpenAiProvider` keeps every other
        // bare id. An already-prefixed id is accepted too so `supports` matches
        // the Java provider contract when called directly.
        bare_model(model).is_some_and(|model| model.starts_with("grok"))
    }

    fn create(&self, ctx: ModelCreationContext) -> Result<Arc<dyn Model>> {
        Ok(Arc::new(self.build(ctx)?))
    }
}

/// Strips an optional `xai:` prefix and surrounding whitespace.
fn bare_model(model_id: &str) -> Option<&str> {
    let model = model_id.strip_prefix(PREFIX).unwrap_or(model_id).trim();
    (!model.is_empty()).then_some(model)
}

/// Renders a model id in its `xai:<model>` form for error messages.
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

    use agentscope_core::message::Msg;
    use agentscope_core::model::generate_options::GenerateOptions;
    use async_openai::config::Config as _;

    fn ctx(model: &str) -> ModelCreationContext {
        ModelCreationContext::new("xai", model).api_key("ctx-key")
    }

    fn provider() -> XAiProvider {
        XAiProvider::new().with_env(|_| Some("env-key".to_string()))
    }

    #[test]
    fn provider_id_and_supports_claim_only_grok_ids() {
        let provider = provider();
        assert_eq!(provider.provider_id(), "xai");
        assert!(provider.supports("grok-4.7"));
        assert!(provider.supports("xai:grok-4.7"));
        assert!(provider.supports(" grok-4.7 "));
        assert!(!provider.supports("gpt-4o"));
        assert!(!provider.supports("deepseek-chat"));
        assert!(!provider.supports("xai:"));
        assert!(!provider.supports("   "));
    }

    #[test]
    fn full_registry_resolves_xai_ids_through_this_provider() {
        let registry = crate::assembly::full_registry(
            crate::assembly::ProtocolImplementations::full_capability(),
        );
        assert!(registry.can_resolve("xai:grok-4.7"));
        assert!(registry.can_resolve("grok-4.7"));
        let model = registry
            .resolve_with(
                "xai:grok-4.7",
                ModelCreationContext::new("xai", "grok-4.7").api_key("k"),
            )
            .expect("model");
        assert_eq!(model.model_name(), "grok-4.7");
    }

    #[test]
    fn an_empty_or_non_grok_model_id_is_rejected() {
        let err = provider()
            .create(ModelCreationContext::new("xai", ""))
            .err()
            .expect("empty id must be rejected");
        assert!(
            err.to_string().contains("Unsupported xAI model id: xai:"),
            "got {err}"
        );

        let err = provider()
            .create(ctx("gpt-4o"))
            .err()
            .expect("non-grok id must be rejected");
        assert!(
            err.to_string()
                .contains("Unsupported xAI model id: xai:gpt-4o"),
            "got {err}"
        );
    }

    #[test]
    fn api_key_comes_from_the_context_then_the_environment() {
        let err = XAiProvider::new()
            .with_env(|_| None)
            .create(ModelCreationContext::new("xai", "grok-4.7"))
            .err()
            .expect("no key anywhere must fail");
        assert!(
            err.to_string().contains(
                "Environment variable XAI_API_KEY is required to auto-create model: xai:grok-4.7"
            ),
            "got {err}"
        );

        // A blank environment value counts as absent.
        let err = XAiProvider::new()
            .with_env(|_| Some("   ".to_string()))
            .create(ModelCreationContext::new("xai", "grok-4.7"))
            .err()
            .expect("blank env key must fail");
        assert!(err.to_string().contains("XAI_API_KEY"), "got {err}");

        // A non-blank context key wins and never consults the environment.
        fn panic_env(_key: &str) -> Option<String> {
            panic!("the environment must not be consulted when the context carries a key")
        }
        XAiProvider::new()
            .with_env(panic_env)
            .create(ctx("grok-4.7"))
            .expect("context key must suffice");

        // A blank context key falls back to the environment.
        XAiProvider::new()
            .with_env(|_| Some("env-key".to_string()))
            .create(ModelCreationContext::new("xai", "grok-4.7").api_key("   "))
            .expect("env key must be used");
    }

    #[test]
    fn the_official_endpoint_defaults_and_capabilities() {
        let model = provider().build(ctx("grok-4.7")).expect("model");
        assert_eq!(model.client().config().api_base(), DEFAULT_BASE_URL);
        assert_eq!(model.model_name(), "grok-4.7");
        assert_eq!(model.context_window_size(), 500_000);
        assert!(model.supports_native_structured_output());
        assert!(model.supports_native_structured_output_with_tools());
        assert!(model.supports_tool_choice_specific());

        let (body, streaming) =
            model.prepare_body(vec![Msg::user("hi")], vec![], GenerateOptions::default());
        assert!(streaming, "streaming is the default");
        assert_eq!(body["model"], serde_json::json!("grok-4.7"));
        assert_eq!(body["messages"][0]["role"], serde_json::json!("user"));
        for knob in [
            NATIVE_STRUCTURED_OUTPUT_OPTION,
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
        ] {
            assert!(
                body.get(knob).is_none(),
                "provider knob '{knob}' leaked onto the wire: {body}"
            );
        }
    }

    #[test]
    fn a_custom_base_url_turns_the_official_capabilities_off() {
        let mut custom = ctx("grok-4.7");
        custom.base_url = Some("https://gateway.test/v1".to_string());
        let model = provider().build(custom).expect("model");
        assert_eq!(
            model.client().config().api_base(),
            "https://gateway.test/v1"
        );
        assert!(!model.supports_native_structured_output());
        assert!(!model.supports_native_structured_output_with_tools());
        assert!(!model.supports_tool_choice_specific());

        // Trailing slashes still identify the official endpoint.
        let mut official = ctx("grok-4.7");
        official.base_url = Some(format!("{DEFAULT_BASE_URL}//"));
        let model = provider().build(official).expect("model");
        assert!(model.supports_native_structured_output());
        assert!(model.supports_tool_choice_specific());
    }

    #[test]
    fn explicit_capability_options_override_the_endpoint_defaults() {
        let mut options = GenerateOptions::default();
        options.additional_body_params.insert(
            NATIVE_STRUCTURED_OUTPUT_OPTION.to_string(),
            serde_json::json!(true),
        );
        options.additional_body_params.insert(
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string(),
            serde_json::json!(false),
        );
        let mut custom = ctx("grok-4.7");
        custom.base_url = Some("https://gateway.test/v1".to_string());
        custom.options = options;
        let model = provider().build(custom).expect("model");
        assert!(model.supports_native_structured_output());
        assert!(model.supports_native_structured_output_with_tools());
        assert!(!model.supports_tool_choice_specific());

        let mut options = GenerateOptions::default();
        options.additional_body_params.insert(
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string(),
            serde_json::json!(false),
        );
        let mut official = ctx("grok-4.7");
        official.options = options;
        let model = provider().build(official).expect("model");
        assert!(!model.supports_tool_choice_specific());

        let (body, _) =
            model.prepare_body(vec![Msg::user("hi")], vec![], GenerateOptions::default());
        for knob in [
            NATIVE_STRUCTURED_OUTPUT_OPTION,
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
        ] {
            assert!(
                body.get(knob).is_none(),
                "provider knob '{knob}' leaked onto the wire: {body}"
            );
        }
    }

    #[test]
    fn the_stream_flag_defaults_to_true_and_honours_an_explicit_false() {
        let mut ctx = ctx("grok-4.7");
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
