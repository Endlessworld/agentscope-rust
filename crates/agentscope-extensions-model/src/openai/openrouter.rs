//! OpenRouter provider on the OpenAI-compatible Chat Completions wire.
//!
//! Mirrors Java `OpenRouterModelProvider` (`c770ef86f`): registered under the
//! `openrouter` provider id ahead of the catch-all `OpenAiProvider`, uses the
//! context API key else `OPENROUTER_API_KEY`, defaults to
//! `https://openrouter.ai/api/v1` (no base-URL env fallback, like Java) and
//! reuses [`OpenAiChatModel`]. The default `HTTP-Referer` / `X-Title` headers
//! are only filled in when the caller did not supply them (case-insensitive).
//!
//! Java's typed `OpenRouterOptions` (504 lines: `models` / `provider` /
//! `transforms` builder + validation) is **not** ported: Rust options live in
//! `GenerateOptions.additional_body_params` (MODEL-X05), so callers pass those
//! keys directly and `prepare_body` forwards them verbatim.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;

use agentscope_core::error::{Error, Result};
use agentscope_core::model::provider::{ModelCreationContext, ModelProvider};
use agentscope_core::model::Model;

use super::{
    OpenAiChatModel, NATIVE_STRUCTURED_OUTPUT_OPTION, SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
};

/// The `openrouter` provider id.
const PROVIDER_ID: &str = "openrouter";
/// Prefix of an OpenRouter model id (`openrouter:<model>`).
const PREFIX: &str = "openrouter:";
/// Official OpenRouter API endpoint (`OpenRouterModelProvider#DEFAULT_BASE_URL`).
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Environment variable holding the API key.
pub const API_KEY_ENV: &str = "OPENROUTER_API_KEY";
/// Default `HTTP-Referer` header (`OpenRouterModelProvider#DEFAULT_HTTP_REFERER`).
pub const DEFAULT_HTTP_REFERER: &str = "https://github.com/agentscope-ai/agentscope-java";
/// Default `X-Title` header (`OpenRouterModelProvider#DEFAULT_X_TITLE`).
pub const DEFAULT_X_TITLE: &str = "AgentScope Java";

/// Environment variable lookup used to resolve [`API_KEY_ENV`].
type EnvLookup = fn(&str) -> Option<String>;

/// Provider for OpenRouter models through the OpenAI-compatible API.
pub struct OpenRouterProvider {
    env: EnvLookup,
}

impl Default for OpenRouterProvider {
    fn default() -> Self {
        Self {
            env: |key| std::env::var(key).ok(),
        }
    }
}

impl OpenRouterProvider {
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
                "Unsupported OpenRouter model id: {model_id}"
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
        // fallback for OpenRouter.
        let base_url =
            trim_to_null(ctx.base_url.as_deref()).unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let model_name = model_name.to_string();

        ctx.model = model_name;
        ctx.api_key = Some(api_key);
        ctx.base_url = Some(base_url);
        ctx.stream = Some(ctx.stream.unwrap_or(true));
        // Default attribution headers: a caller value in any casing wins.
        insert_default_header(
            &mut ctx.options.additional_headers,
            "HTTP-Referer",
            DEFAULT_HTTP_REFERER,
        );
        insert_default_header(
            &mut ctx.options.additional_headers,
            "X-Title",
            DEFAULT_X_TITLE,
        );
        // Provider knobs: both capability flags are off on OpenRouter and an
        // explicit caller option wins. `from_context` strips them from the
        // request options, so they never reach the wire.
        let params = &mut ctx.options.additional_body_params;
        params
            .entry(NATIVE_STRUCTURED_OUTPUT_OPTION.to_string())
            .or_insert(json!(false));
        params
            .entry(SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION.to_string())
            .or_insert(json!(false));
        OpenAiChatModel::from_context(&ctx)
    }
}

impl ModelProvider for OpenRouterProvider {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn supports(&self, model: &str) -> bool {
        // Prefixed ids only: the catch-all `OpenAiProvider` keeps every bare id
        // (`vendor/model` bare names are not unambiguous).
        model
            .trim()
            .strip_prefix(PREFIX)
            .is_some_and(|rest| !rest.trim().is_empty())
    }

    fn create(&self, ctx: ModelCreationContext) -> Result<Arc<dyn Model>> {
        Ok(Arc::new(self.build(ctx)?))
    }
}

/// Inserts a default header unless a header with the same name (any casing)
/// is already present.
fn insert_default_header(headers: &mut HashMap<String, String>, name: &str, value: &str) {
    let present = headers.keys().any(|key| key.eq_ignore_ascii_case(name));
    if !present {
        headers.insert(name.to_string(), value.to_string());
    }
}

/// Strips an optional `openrouter:` prefix and surrounding whitespace.
fn bare_model(model_id: &str) -> Option<&str> {
    let model = model_id.strip_prefix(PREFIX).unwrap_or(model_id).trim();
    (!model.is_empty()).then_some(model)
}

/// Renders a model id in its `openrouter:<model>` form for error messages.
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

    const CLAUDE_ID: &str = "anthropic/claude-3.5-sonnet";

    fn ctx(model: &str) -> ModelCreationContext {
        ModelCreationContext::new("openrouter", model).api_key("ctx-key")
    }

    fn provider() -> OpenRouterProvider {
        OpenRouterProvider::new().with_env(|_| Some("env-key".to_string()))
    }

    #[test]
    fn provider_id_and_supports_claim_only_prefixed_ids() {
        let provider = provider();
        assert_eq!(provider.provider_id(), "openrouter");
        assert!(provider.supports("openrouter:anthropic/claude-3.5-sonnet"));
        assert!(provider.supports(" openrouter:openai/gpt-4o "));
        assert!(!provider.supports("anthropic/claude-3.5-sonnet"));
        assert!(!provider.supports("gpt-4o"));
        assert!(!provider.supports("openrouter:"));
        assert!(!provider.supports("openrouter:   "));
        assert!(!provider.supports("   "));
    }

    #[test]
    fn full_registry_resolves_openrouter_ids_through_this_provider() {
        let registry = crate::assembly::full_registry(
            crate::assembly::ProtocolImplementations::full_capability(),
        );
        // `can_resolve` probes `supports` with the bare model part, which this
        // provider does not claim (MODEL-49); `resolve_with` still routes it.
        assert!(!registry.can_resolve("openrouter:anthropic/claude-3.5-sonnet"));
        let model = registry
            .resolve_with(
                "openrouter:anthropic/claude-3.5-sonnet",
                ModelCreationContext::new("openrouter", CLAUDE_ID).api_key("k"),
            )
            .expect("model");
        assert_eq!(model.model_name(), CLAUDE_ID);
    }

    #[test]
    fn an_empty_model_id_is_rejected() {
        let err = provider()
            .create(ModelCreationContext::new("openrouter", ""))
            .err()
            .expect("empty id must be rejected");
        assert!(
            err.to_string()
                .contains("Unsupported OpenRouter model id: openrouter:"),
            "got {err}"
        );
    }

    #[test]
    fn api_key_comes_from_the_context_then_the_environment() {
        let err = OpenRouterProvider::new()
            .with_env(|_| None)
            .create(ModelCreationContext::new("openrouter", CLAUDE_ID))
            .err()
            .expect("no key anywhere must fail");
        assert!(
            err.to_string().contains(
                "Environment variable OPENROUTER_API_KEY is required to auto-create model: openrouter:anthropic/claude-3.5-sonnet"
            ),
            "got {err}"
        );

        // A blank environment value counts as absent.
        let err = OpenRouterProvider::new()
            .with_env(|_| Some("   ".to_string()))
            .create(ModelCreationContext::new("openrouter", CLAUDE_ID))
            .err()
            .expect("blank env key must fail");
        assert!(err.to_string().contains("OPENROUTER_API_KEY"), "got {err}");

        // A non-blank context key wins and never consults the environment.
        fn panic_env(_key: &str) -> Option<String> {
            panic!("the environment must not be consulted when the context carries a key")
        }
        OpenRouterProvider::new()
            .with_env(panic_env)
            .create(ctx(CLAUDE_ID))
            .expect("context key must suffice");

        // A blank context key falls back to the environment.
        OpenRouterProvider::new()
            .with_env(|_| Some("env-key".to_string()))
            .create(ModelCreationContext::new("openrouter", CLAUDE_ID).api_key("   "))
            .expect("env key must be used");
    }

    #[test]
    fn the_base_url_defaults_without_an_env_fallback() {
        // Even when an `OPENROUTER_BASE_URL`-style env var exists the provider
        // ignores it (Java only reads `context.baseUrl`).
        let model = OpenRouterProvider::new()
            .with_env(|key| Some(format!("https://{key}.test/v1")))
            .build(ctx(CLAUDE_ID))
            .expect("model");
        assert_eq!(model.client().config().api_base(), DEFAULT_BASE_URL);

        let mut explicit = ctx(CLAUDE_ID);
        explicit.base_url = Some("https://explicit.test/v1".to_string());
        let model = provider().build(explicit).expect("model");
        assert_eq!(
            model.client().config().api_base(),
            "https://explicit.test/v1"
        );
    }

    #[test]
    fn default_attribution_headers_are_added_unless_the_caller_supplies_them() {
        let model = provider().build(ctx(CLAUDE_ID)).expect("model");
        let headers = model.client().config().headers();
        assert_eq!(
            headers.get("HTTP-Referer").and_then(|v| v.to_str().ok()),
            Some(DEFAULT_HTTP_REFERER)
        );
        assert_eq!(
            headers.get("X-Title").and_then(|v| v.to_str().ok()),
            Some(DEFAULT_X_TITLE)
        );

        // A caller value in any casing wins and is not duplicated.
        let mut options = GenerateOptions::default();
        options
            .additional_headers
            .insert("x-title".to_string(), "Custom Title".to_string());
        options.additional_headers.insert(
            "http-referer".to_string(),
            "https://caller.test".to_string(),
        );
        let mut custom = ctx(CLAUDE_ID);
        custom.options = options;
        let model = provider().build(custom).expect("model");
        let headers = model.client().config().headers();
        assert_eq!(
            headers.get("X-Title").and_then(|v| v.to_str().ok()),
            Some("Custom Title")
        );
        assert_eq!(
            headers.get("HTTP-Referer").and_then(|v| v.to_str().ok()),
            Some("https://caller.test")
        );
        let attribution = headers
            .keys()
            .filter(|name| {
                name.as_str().eq_ignore_ascii_case("http-referer")
                    || name.as_str().eq_ignore_ascii_case("x-title")
            })
            .count();
        assert_eq!(
            attribution, 2,
            "no duplicate attribution headers: {headers:?}"
        );
    }

    #[test]
    fn capability_knobs_default_off_and_a_caller_option_wins() {
        let model = provider().build(ctx(CLAUDE_ID)).expect("model");
        assert!(!model.supports_native_structured_output());
        assert!(!model.supports_native_structured_output_with_tools());
        assert!(!model.supports_tool_choice_specific());

        let (body, streaming) =
            model.prepare_body(vec![Msg::user("hi")], vec![], GenerateOptions::default());
        assert!(streaming, "streaming is the default");
        for knob in [
            NATIVE_STRUCTURED_OUTPUT_OPTION,
            SUPPORTS_TOOL_CHOICE_SPECIFIC_OPTION,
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
        let mut overridden = ctx(CLAUDE_ID);
        overridden.options = options;
        let model = provider().build(overridden).expect("model");
        assert!(model.supports_native_structured_output());
        assert!(model.supports_tool_choice_specific());
    }

    #[test]
    fn routing_body_params_reach_the_wire_top_level() {
        // `OpenRouterOptions` equivalent: `models` / `provider` / `transforms`
        // are plain `additional_body_params` (MODEL-X05) and win over the
        // generic body fields (top-level key replacement, like Java).
        let mut options = GenerateOptions::default();
        options.additional_body_params.insert(
            "models".to_string(),
            json!(["openai/gpt-4o", "anthropic/claude-3.5-sonnet"]),
        );
        options.additional_body_params.insert(
            "provider".to_string(),
            json!({"order": ["openai"], "allow_fallbacks": false}),
        );
        options
            .additional_body_params
            .insert("transforms".to_string(), json!([]));
        let mut custom = ctx(CLAUDE_ID);
        custom.options = options;
        let model = provider().build(custom).expect("model");
        let (body, _) = model.prepare_body(
            vec![Msg::user("hi")],
            vec![],
            GenerateOptions::builder().temperature(0.2).build(),
        );
        assert_eq!(
            body["models"],
            json!(["openai/gpt-4o", "anthropic/claude-3.5-sonnet"])
        );
        assert_eq!(
            body["provider"],
            json!({"order": ["openai"], "allow_fallbacks": false})
        );
        assert_eq!(body["transforms"], json!([]));
        assert_eq!(body["model"], json!(CLAUDE_ID));
    }

    #[test]
    fn the_stream_flag_defaults_to_true_and_honours_an_explicit_false() {
        let mut ctx = ctx(CLAUDE_ID);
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
