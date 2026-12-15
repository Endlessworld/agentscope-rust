//! `A2uiExtension`: builds the catalog and shared state, installs the A2UI tools on the host
//! toolkit and hands out the middleware.

use std::sync::Arc;

use agentscope_core::model::Model;
use agentscope_core::state::AgentStateStore;
use agentscope_core::tool::Toolkit;

use crate::catalog::A2uiCatalog;
use crate::config::A2uiConfig;
use crate::error::A2uiError;
use crate::middleware::A2uiMiddleware;
use crate::render::{A2uiRenderer, ModelResolver};
use crate::state::{A2uiRunStates, A2uiSurfaceRegistry};
use crate::tool::ask_user_question::AskUserQuestionTool;
use crate::tool::install_tool;
use crate::tool::render::A2uiRenderTool;

/// The A2UI capability wiring entry point.
///
/// Build one extension per agent build, install its tools on the host's toolkit
/// (`install(&mut toolkit)`) and attach its middleware (`middleware()`). The middleware and the
/// tools share the same run-state registry and `AgentStateStore`, so one extension instance must
/// serve both calls.
pub struct A2uiExtension {
    config: A2uiConfig,
    catalog: Arc<A2uiCatalog>,
    state_store: Option<Arc<dyn AgentStateStore>>,
    render_model: Option<Arc<dyn Model>>,
    render_model_id: Option<String>,
    model_resolver: Option<ModelResolver>,
    run_states: A2uiRunStates,
}

impl A2uiExtension {
    /// Loads the configured catalog (narrowed to the configured allowlist) — a missing or broken
    /// catalog fails fast here, at the wiring site.
    pub fn new(config: A2uiConfig) -> Result<Self, A2uiError> {
        let catalog = A2uiCatalog::load(Some(config.catalog_resource()), config.catalog_id())?
            .retain_components(config.catalog_components())?;
        Ok(Self {
            config,
            catalog: Arc::new(catalog),
            state_store: None,
            render_model: None,
            render_model_id: None,
            model_resolver: None,
            run_states: A2uiRunStates::new(),
        })
    }

    /// The configuration.
    pub fn config(&self) -> &A2uiConfig {
        &self.config
    }

    /// The loaded catalog.
    pub fn catalog(&self) -> &Arc<A2uiCatalog> {
        &self.catalog
    }

    /// Supplies the `AgentStateStore` that persists the session-scoped surface registry.
    pub fn with_state_store(mut self, store: Arc<dyn AgentStateStore>) -> Self {
        self.state_store = Some(store);
        self
    }

    /// Sets the model backing the render sub-agent (`renderModel`).
    pub fn with_render_model(mut self, model: Arc<dyn Model>) -> Self {
        self.render_model = Some(model);
        self
    }

    /// Sets the render-model id resolved through the model resolver.
    pub fn with_render_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.render_model_id = Some(model_id.into());
        self
    }

    /// Sets the resolver that maps a render-model id to a model.
    pub fn with_model_resolver(mut self, resolver: ModelResolver) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    /// Builds the renderer shared by the middleware and the installed tools.
    pub fn renderer(&self) -> Arc<A2uiRenderer> {
        let mut renderer = A2uiRenderer::new(
            self.config.clone(),
            Arc::clone(&self.catalog),
            A2uiSurfaceRegistry::new(&self.config, self.state_store.clone()),
            self.run_states.clone(),
        );
        if let Some(model) = &self.render_model {
            renderer = renderer.with_render_model(Arc::clone(model));
        }
        if let Some(model_id) = &self.render_model_id {
            renderer = renderer.with_render_model_id(model_id.clone());
        }
        if let Some(resolver) = &self.model_resolver {
            renderer = renderer.with_model_resolver(Arc::clone(resolver));
        }
        Arc::new(renderer)
    }

    /// Builds the middleware for the hosting agent.
    pub fn middleware(&self) -> A2uiMiddleware {
        A2uiMiddleware::new(self.renderer())
    }

    /// Registers `a2ui_render` and `ask_user_question` on the host's toolkit.
    ///
    /// A tool the host already binds under one of these names is left alone (logged, not
    /// overwritten); a previous binding of this capability is replaced so it picks up the fresh
    /// renderer.
    pub fn install(&self, toolkit: &mut Toolkit) {
        let renderer = self.renderer();
        install_tool(
            toolkit,
            Arc::new(A2uiRenderTool::new(
                Arc::clone(&renderer),
                self.config.return_direct(),
            )),
        );
        install_tool(
            toolkit,
            Arc::new(AskUserQuestionTool::new(
                Some(renderer),
                self.config.ask_user_question_a2ui(),
            )),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::A2UI_TOOL_TITLE;
    use agentscope_core::tool::FunctionTool;
    use agentscope_core::ToolResultBlock;
    use serde_json::json;

    #[test]
    fn install_registers_both_tools_and_skips_a_foreign_binding() {
        let extension = A2uiExtension::new(A2uiConfig::defaults()).expect("extension");
        let mut toolkit = Toolkit::new();
        extension.install(&mut toolkit);
        assert!(toolkit.get_tool(crate::envelope::TOOL_RENDER).is_some());
        let ask = toolkit
            .get_tool(crate::envelope::TOOL_ASK_USER_QUESTION)
            .expect("ask_user_question installed");
        // The extension's ask tool is A2UI-capable, so its schema exposes `mode`.
        assert!(ask
            .parameters_schema()
            .pointer("/properties/mode")
            .is_some());

        let foreign = FunctionTool::new(
            crate::envelope::TOOL_RENDER,
            "host render",
            json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("host"))),
        );
        let mut host_toolkit = Toolkit::new();
        host_toolkit.register_tool(Arc::new(foreign));
        extension.install(&mut host_toolkit);
        let bound = host_toolkit
            .get_tool(crate::envelope::TOOL_RENDER)
            .expect("foreign tool stays bound");
        assert_eq!(bound.description(), "host render");
        assert!(host_toolkit
            .get_tool(crate::envelope::TOOL_ASK_USER_QUESTION)
            .is_some());

        // Re-installing replaces our own binding instead of skipping it.
        extension.install(&mut toolkit);
        assert!(
            toolkit
                .get_tool(crate::envelope::TOOL_RENDER)
                .expect("bound")
                .title()
                == Some(A2UI_TOOL_TITLE)
        );
    }
}
