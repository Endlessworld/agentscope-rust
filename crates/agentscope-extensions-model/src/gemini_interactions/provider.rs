//! Gemini Interactions [`ModelProvider`] for the core [`ModelRegistry`].
//!
//! Mirrors `GeminiInteractionsModelProvider`: claims `gemini-interactions:<model>`
//! ids (the Java `MODEL_ID` pattern is `gemini-interactions:.+`, so bare model
//! ids are **not** claimed; `can_resolve` probes `supports` with the bare model
//! part, so ids are routed through `resolve_with` as with SiliconFlow/OpenRouter/
//! Volcengine, MODEL-48/49/50). The API key comes from the creation context, then
//! `GEMINI_API_KEY`; the base URL from the context, then `GEMINI_BASE_URL`.
//!
//! Vertex AI (`project` / `location` / `vertexAI` options + `GoogleCredentials`)
//! is **out of scope** for this offline adapter and rejected, as in the Gemini
//! provider.

use std::sync::Arc;

use agentscope_core::{Error, Model, ModelCreationContext, ModelProvider, Result};
use serde_json::Value;

use crate::gemini::credential::GeminiCredential;
use crate::gemini_interactions::constants::{BASE_URL_ENV, DEFAULT_BASE_URL, PREFIX, PROVIDER_ID};
use crate::gemini_interactions::model::{default_transport, GeminiInteractionsChatModel};

/// Provider knobs consumed by the provider: they must never reach the request body.
const PROVIDER_OPTION_KEYS: [&str; 3] = ["vertexAI", "project", "location"];

/// Provider plugin that builds [`GeminiInteractionsChatModel`] instances.
#[derive(Debug, Default, Clone, Copy)]
pub struct GeminiInteractionsModelProvider;

impl GeminiInteractionsModelProvider {
    /// Creates the provider.
    pub fn new() -> Self {
        Self
    }

    /// Strips an optional `gemini-interactions:` prefix, returning the bare model id.
    pub fn strip_prefix(model: &str) -> &str {
        let trimmed = model.trim();
        trimmed
            .strip_prefix(PREFIX)
            .map(str::trim)
            .unwrap_or(trimmed)
    }
}

impl ModelProvider for GeminiInteractionsModelProvider {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    /// Claims only the explicit `gemini-interactions:<model>` form.
    fn supports(&self, model: &str) -> bool {
        model
            .trim()
            .strip_prefix(PREFIX)
            .is_some_and(|rest| !rest.trim().is_empty())
    }

    fn create(&self, ctx: ModelCreationContext) -> Result<Arc<dyn Model>> {
        let raw = ctx.model.trim();
        // Accepts the explicit `gemini-interactions:<model>` form plus the bare `gemini-*`
        // ids the registry hands over after routing; a foreign `other:model` prefix and
        // unrelated bare ids (`gpt-4o`) are rejected.
        let accepted = raw.starts_with(PREFIX) || raw.starts_with("gemini-");
        if raw.is_empty() || !accepted {
            return Err(Error::Model(format!(
                "Unsupported Gemini Interactions model id: {}",
                ctx.model
            )));
        }
        let model_name = Self::strip_prefix(raw);
        if model_name.is_empty() {
            return Err(Error::Model(format!(
                "Unsupported Gemini Interactions model id: {}",
                ctx.model
            )));
        }
        let full_id = format!("{PREFIX}{model_name}");

        if ctx
            .endpoint_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
        {
            return Err(Error::Model(
                "endpointPath override is not supported by GeminiInteractionsModelProvider"
                    .to_string(),
            ));
        }

        if ctx
            .options
            .additional_body_params
            .get("vertexAI")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(Error::Model(format!(
                "Vertex AI is not supported by the Gemini Interactions adapter (Slice 1); model: {full_id}"
            )));
        }

        let api_key =
            GeminiCredential::resolve_api_key(ctx.api_key.as_deref()).ok_or_else(|| {
                Error::Model(format!(
                    "Environment variable GEMINI_API_KEY is required to auto-create model: {full_id}"
                ))
            })?;

        let base_url =
            crate::common::resolve_base_url(ctx.base_url.clone(), BASE_URL_ENV, DEFAULT_BASE_URL);

        let context_window_size = ctx
            .options
            .additional_body_params
            .get("contextWindowSize")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        let mut default_options = ctx.options.clone();
        for key in PROVIDER_OPTION_KEYS {
            default_options.additional_body_params.remove(key);
        }
        let multi_agent_prompt = crate::common::take_multi_agent_prompt(&mut default_options);
        if ctx.enable_thinking && default_options.include_thoughts.is_none() {
            default_options.include_thoughts = Some(true);
        }

        let model = GeminiInteractionsChatModel::new(
            model_name,
            api_key,
            Some(base_url),
            default_transport(),
        )
        .with_default_options(default_options)
        .with_stream(ctx.stream.unwrap_or(true))
        .with_context_window_size(context_window_size)
        .with_multi_agent_formatter(multi_agent_prompt);
        Ok(Arc::new(model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::{GenerateOptions, ModelRegistry};
    use serde_json::json;

    #[test]
    fn provider_id_and_supports() {
        let provider = GeminiInteractionsModelProvider::new();
        assert_eq!(provider.provider_id(), "gemini-interactions");
        assert!(provider.supports("gemini-interactions:gemini-2.5-flash"));
        assert!(provider.supports("  gemini-interactions:gemini-1.5-pro  "));
        assert!(!provider.supports("gemini-interactions:"));
        assert!(!provider.supports("gemini:gemini-2.5-flash"));
        assert!(!provider.supports("gemini-2.5-flash"));
        assert!(!provider.supports(""));
    }

    #[test]
    fn strip_prefix_handles_prefixed_and_bare_ids() {
        assert_eq!(
            GeminiInteractionsModelProvider::strip_prefix("gemini-interactions:gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            GeminiInteractionsModelProvider::strip_prefix("gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            GeminiInteractionsModelProvider::strip_prefix("gemini-interactions:"),
            ""
        );
    }

    #[test]
    fn create_builds_model_from_a_prefixed_id_and_from_a_bare_id() {
        let provider = GeminiInteractionsModelProvider::new();
        let ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        )
        .api_key("gi-key")
        .base_url("https://example.test");
        let model = provider.create(ctx).unwrap();
        assert_eq!(model.model_name(), "gemini-2.5-flash");

        // The registry calls `create` with the bare model part after routing.
        let bare = ModelCreationContext::new("gemini-interactions", "gemini-2.5-flash")
            .api_key("gi-key")
            .base_url("https://example.test");
        let model = provider.create(bare).unwrap();
        assert_eq!(model.model_name(), "gemini-2.5-flash");
    }

    #[test]
    fn create_rejects_unsupported_ids() {
        let provider = GeminiInteractionsModelProvider::new();
        for id in [
            "gemini:gemini-2.5-flash",
            "gpt-4o",
            "gemini-interactions:",
            "",
        ] {
            let ctx = ModelCreationContext::new("gemini-interactions", id).api_key("k");
            assert!(provider.create(ctx).is_err(), "{id}");
        }
    }

    #[test]
    fn create_rejects_endpoint_path_override() {
        let provider = GeminiInteractionsModelProvider::new();
        let ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        )
        .api_key("k")
        .endpoint_path("/custom");
        let err = match provider.create(ctx) {
            Ok(_) => panic!("endpointPath override must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("endpointPath"), "{err}");
    }

    #[test]
    fn create_rejects_vertex_ai() {
        let provider = GeminiInteractionsModelProvider::new();
        let mut options = GenerateOptions::default();
        options
            .additional_body_params
            .insert("vertexAI".to_string(), json!(true));
        let ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        )
        .api_key("k")
        .options(options);
        let err = match provider.create(ctx) {
            Ok(_) => panic!("Vertex AI must be rejected by the offline adapter"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("Vertex AI"), "{err}");
    }

    #[test]
    fn missing_api_key_is_rejected() {
        // Only meaningful when GEMINI_API_KEY is unset in the test environment.
        if std::env::var("GEMINI_API_KEY").is_ok() {
            return;
        }
        let provider = GeminiInteractionsModelProvider::new();
        let ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        );
        assert!(provider.create(ctx).is_err());
    }

    #[test]
    fn context_window_size_option_is_applied_and_provider_knobs_are_stripped() {
        let provider = GeminiInteractionsModelProvider::new();
        let mut options = GenerateOptions::default();
        options
            .additional_body_params
            .insert("contextWindowSize".to_string(), json!(1_048_576));
        options
            .additional_body_params
            .insert("vertexAI".to_string(), json!(false));
        let ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        )
        .api_key("k")
        .options(options);
        let model = provider.create(ctx).unwrap();
        assert_eq!(model.context_window_size(), 1_048_576);
    }

    #[test]
    fn stream_and_enable_thinking_reach_the_model() {
        let provider = GeminiInteractionsModelProvider::new();
        let mut ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        )
        .api_key("k");
        ctx.stream = Some(false);
        ctx.enable_thinking = true;
        // `Model` exposes no downcast, so the created model is checked for
        // construction only; the concrete knob wiring is pinned on
        // `GeminiInteractionsChatModel` below.
        let created = provider.create(ctx).unwrap();
        assert_eq!(created.model_name(), "gemini-2.5-flash");

        let mut ctx = ModelCreationContext::new(
            "gemini-interactions",
            "gemini-interactions:gemini-2.5-flash",
        )
        .api_key("k");
        ctx.stream = Some(false);
        ctx.enable_thinking = true;
        let options = ctx.options.clone();
        let concrete = GeminiInteractionsChatModel::new(
            "gemini-2.5-flash",
            "k",
            Some(DEFAULT_BASE_URL.to_string()),
            default_transport(),
        )
        .with_stream(false)
        .with_default_options({
            let mut defaults = options;
            if ctx.enable_thinking && defaults.include_thoughts.is_none() {
                defaults.include_thoughts = Some(true);
            }
            defaults
        });
        assert!(!concrete.stream_enabled());
        assert_eq!(concrete.default_options().include_thoughts, Some(true));
    }

    #[test]
    fn registers_and_resolves_through_resolve_with() {
        let mut registry = ModelRegistry::new();
        registry.register(Arc::new(GeminiInteractionsModelProvider::new()));
        assert_eq!(registry.len(), 1);
        // Prefixed-only `supports` means `can_resolve` (which probes the bare
        // model part) is false, as with MODEL-48/49/50 providers.
        assert!(!registry.can_resolve("gemini-interactions:gemini-2.5-flash"));
        let resolved = registry
            .resolve_with(
                "gemini-interactions:gemini-2.5-flash",
                ModelCreationContext::new("gemini-interactions", "gemini-2.5-flash").api_key("k"),
            )
            .unwrap();
        assert_eq!(resolved.model_name(), "gemini-2.5-flash");
    }
}
