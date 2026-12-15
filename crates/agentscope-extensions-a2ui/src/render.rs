//! Shared render pipeline for `a2ui_render` and the render sub-agent's `a2ui_present` tool,
//! mirroring Java `A2uiRenderer`.
//!
//! KV cache deviation from Java (裁定 R4=b): the model-visible tool result is a fixed short
//! prose summary **from the first turn on**, and the full envelope travels in
//! [`agentscope_core::ToolResultBlock::metadata`] under [`METADATA_ENVELOPE`]. Nothing here ever
//! rewrites an already-sent message.

use std::sync::Arc;

use serde_json::{Map, Value};

use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::model::Model;

use crate::catalog::A2uiCatalog;
use crate::config::A2uiConfig;
use crate::envelope::validator::validate_with_data_model;
use crate::envelope::{utils, A2uiEnvelope, MESSAGE_TYPE_CREATE_SURFACE, METADATA_ENVELOPE};
use crate::error::A2uiError;
use crate::render_manager::A2uiRenderManager;
use crate::state::{A2uiRunState, A2uiRunStates, A2uiSurfaceRegistry, RunScope};

/// Advisory note attached when a run that already delivered a surface receives another render
/// request without `force`.
pub const ALREADY_DELIVERED_NOTE: &str = "NO-OP: this call rendered nothing new. This turn already delivered its UI surface and it is still on the user's screen. Do NOT call a2ui_render again — every further call returns this same result and changes nothing on screen. Answer in text and end the turn now. Pass force=true only if the user explicitly asked for a different UI.";

/// Resolver mapping a configured render-model id to the model serving it (Java `ModelRegistry`
/// lookup for the optional `renderModel`).
pub type ModelResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn Model>> + Send + Sync>;

/// The outcome of one accepted render: the envelope, its JSON form and the fixed prose summary.
#[derive(Debug, Clone)]
pub struct RenderedEnvelope {
    envelope: A2uiEnvelope,
    json: String,
    summary: String,
}

impl RenderedEnvelope {
    /// The accepted envelope.
    pub fn envelope(&self) -> &A2uiEnvelope {
        &self.envelope
    }

    /// The envelope's JSON wire form (what UI consumers render).
    pub fn json(&self) -> &str {
        &self.json
    }

    /// The fixed short prose summary shown to the model.
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// The `ToolResultBlock.metadata` payload carrying the full envelope.
    pub fn metadata(&self) -> JsonMap {
        let mut metadata = JsonMap::new();
        let value = serde_json::from_str::<Value>(&self.json)
            .unwrap_or_else(|_| Value::String(self.json.clone()));
        metadata.insert(METADATA_ENVELOPE.to_string(), value);
        metadata
    }

    /// The tool result block: short prose text plus the envelope in metadata (R4=b).
    pub fn tool_result(&self) -> ToolResultBlock {
        ToolResultBlock::success(self.summary.clone()).with_metadata(self.metadata())
    }
}

/// Shared render pipeline for `a2ui_render` and `ask_user_question` (Java `A2uiRenderer`).
#[derive(Clone)]
pub struct A2uiRenderer {
    config: A2uiConfig,
    catalog: Arc<A2uiCatalog>,
    registry: A2uiSurfaceRegistry,
    run_states: A2uiRunStates,
    render_model: Option<Arc<dyn Model>>,
    render_model_id: Option<String>,
    model_resolver: Option<ModelResolver>,
}

impl std::fmt::Debug for A2uiRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2uiRenderer")
            .field("catalog_id", &self.catalog.catalog_id())
            .field("has_render_model", &self.render_model.is_some())
            .field("render_model_id", &self.render_model_id)
            .finish()
    }
}

impl A2uiRenderer {
    /// Creates a renderer without a render model; attach one with [`Self::with_render_model`],
    /// [`Self::with_render_model_id`] + [`Self::with_model_resolver`].
    pub fn new(
        config: A2uiConfig,
        catalog: Arc<A2uiCatalog>,
        registry: A2uiSurfaceRegistry,
        run_states: A2uiRunStates,
    ) -> Self {
        Self {
            config,
            catalog,
            registry,
            run_states,
            render_model: None,
            render_model_id: None,
            model_resolver: None,
        }
    }

    /// Sets the model backing the render sub-agent (`renderModel`).
    pub fn with_render_model(mut self, model: Arc<dyn Model>) -> Self {
        self.render_model = Some(model);
        self
    }

    /// Sets the render-model id resolved through [`Self::with_model_resolver`].
    pub fn with_render_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.render_model_id = Some(model_id.into());
        self
    }

    /// Sets the resolver that maps a render-model id to a model.
    pub fn with_model_resolver(mut self, resolver: ModelResolver) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    /// The configuration this renderer runs with.
    pub fn config(&self) -> &A2uiConfig {
        &self.config
    }

    /// The catalog this renderer renders against.
    pub fn catalog(&self) -> &Arc<A2uiCatalog> {
        &self.catalog
    }

    /// The shared per-run holder registry.
    pub fn run_states(&self) -> &A2uiRunStates {
        &self.run_states
    }

    /// Resolves the model serving the render sub-agent: an explicitly configured model wins, then
    /// the configured `render_model_id` through the resolver; otherwise an error.
    pub fn resolve_render_model(&self) -> Result<Arc<dyn Model>, A2uiError> {
        if let Some(model) = &self.render_model {
            return Ok(Arc::clone(model));
        }
        if let Some(model_id) = self.render_model_id.as_deref() {
            if let Some(resolver) = &self.model_resolver {
                if let Some(model) = resolver(model_id) {
                    return Ok(model);
                }
            }
            return Err(A2uiError::Render(format!(
                "no render model available: render model id \"{model_id}\" could not be resolved"
            )));
        }
        Err(A2uiError::Render(
            "no render model available: pass one to the A2UI extension or configure a render model id with a resolver".to_string(),
        ))
    }

    /// Runs the render sub-agent for the natural-language intent; the child's accepted submission
    /// already went through [`Self::render_envelope`], so the returned envelope is final.
    ///
    /// Idempotent per run: once the run has delivered a surface, a repeated request returns that
    /// same envelope (with an advisory note) instead of paying for another render, unless `force`.
    pub async fn render_from_intent(
        self: Arc<Self>,
        scope: &RunScope,
        run: &Arc<A2uiRunState>,
        description: &str,
        context: Option<&str>,
        force: bool,
    ) -> Result<RenderedEnvelope, A2uiError> {
        if !force {
            if let Some(delivered) = run.delivered_envelope() {
                return Ok(already_delivered(&delivered));
            }
        }
        let model = self.resolve_render_model()?;
        let manager = A2uiRenderManager::new(
            self.config.clone(),
            Arc::clone(&self.catalog),
            Arc::clone(&self),
            model,
        );
        manager
            .generate(scope, Arc::clone(run), description, context)
            .await
    }

    /// Validates a submitted component tree, resolves the surface and builds the envelope.
    ///
    /// `data_model` is the initial data model; on a surface this run already created it travels
    /// as a separate `updateDataModel` message (the only operation that can carry one).
    pub async fn render_envelope(
        &self,
        scope: &RunScope,
        run: &A2uiRunState,
        components: Vec<Map<String, Value>>,
        data_model: Option<Map<String, Value>>,
    ) -> Result<RenderedEnvelope, A2uiError> {
        // Only a fresh surface carries the whole model; an update may send just the changed part,
        // and checking pointers against a partial model would reject legitimate bindings.
        let checkable = if run.surface_id().is_none() {
            data_model.as_ref()
        } else {
            None
        };
        let errors = validate_with_data_model(
            &components,
            &self.catalog,
            self.config.max_components(),
            checkable,
        );
        if !errors.is_empty() {
            return Err(A2uiError::Validation(errors.join("\n")));
        }
        let owned = self.with_catalog_ids(components);
        let surface = self.registry.resolve_or_create(scope, run).await;
        let envelope = if surface.newly_created() {
            A2uiEnvelope::create_surface(
                surface.surface_id(),
                self.catalog.catalog_id(),
                &owned,
                data_model.as_ref(),
            )
        } else {
            A2uiEnvelope::update_components(surface.surface_id(), &owned, data_model.as_ref())
        };
        let json = utils::to_json(&envelope).map_err(|error| {
            A2uiError::Render(format!("failed to serialize the A2UI envelope: {error}"))
        })?;
        run.delivered(surface.surface_id(), &json);
        Ok(RenderedEnvelope {
            summary: describe(&envelope),
            json,
            envelope,
        })
    }

    /// Stamps the owning catalog onto components that come from a catalog other than the surface
    /// default (the protocol's per-component override). A `catalogId` the submission already
    /// carries is left alone.
    fn with_catalog_ids(&self, components: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
        let default_id = self.catalog.catalog_id();
        components
            .into_iter()
            .map(|mut component| {
                let Some(name) = component.get("component").and_then(Value::as_str) else {
                    return component;
                };
                let Some(owner) = self.catalog.catalog_id_of(name) else {
                    return component;
                };
                if owner == default_id || component.contains_key("catalogId") {
                    return component;
                }
                component.insert("catalogId".to_string(), Value::String(owner.to_string()));
                component
            })
            .collect()
    }
}

/// The fixed short prose summary of an envelope (Java `A2uiRenderer#describe`).
fn describe(envelope: &A2uiEnvelope) -> String {
    let components = envelope.components();
    let mut names: Vec<String> = Vec::new();
    for component in &components {
        let name = match component.get("component") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => "null".to_string(),
        };
        if !names.contains(&name) {
            names.push(name);
            if names.len() == 12 {
                break;
            }
        }
    }
    let mut text = String::new();
    match envelope.note().filter(|note| !note.trim().is_empty()) {
        Some(note) => {
            text.push_str(note);
            text.push_str(" Unchanged surface ");
        }
        None if envelope.message_type() == Some(MESSAGE_TYPE_CREATE_SURFACE) => {
            text.push_str("Displayed a new A2UI surface ");
        }
        None => text.push_str("Updated the A2UI surface "),
    }
    text.push_str(envelope.surface_id().unwrap_or(""));
    text.push_str(&format!(
        " ({} components: {}). It is on the user's screen: do not restate it, and reuse the same surface for later changes to this UI.",
        components.len(),
        names.join(", ")
    ));
    text
}

/// The result of a repeated `a2ui_render` in a run that already delivered its surface.
fn already_delivered(delivered: &str) -> RenderedEnvelope {
    match utils::extract_envelope(delivered) {
        Some(envelope) => {
            let noted = envelope.with_note(ALREADY_DELIVERED_NOTE);
            match utils::to_json(&noted) {
                Ok(json) => RenderedEnvelope {
                    summary: describe(&noted),
                    json,
                    envelope: noted,
                },
                Err(_) => RenderedEnvelope {
                    summary: describe(&noted),
                    json: delivered.to_string(),
                    envelope: noted,
                },
            }
        }
        None => RenderedEnvelope {
            envelope: A2uiEnvelope::new(Vec::new()),
            json: delivered.to_string(),
            summary: "The A2UI surface was already delivered in this turn.".to_string(),
        },
    }
}
