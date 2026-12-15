//! `a2ui_catalog`: on-demand catalog read tool of the render sub-agent (Java `A2uiCatalogTool`).
//!
//! Mounted only when `A2uiConfig.catalog_in_prompt` is off, in which case the child pays one
//! iteration to load the same guide the SYSTEM prompt would otherwise carry.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext};
use agentscope_core::Result;

use crate::catalog::A2uiCatalog;
use crate::envelope::TOOL_CATALOG;

use super::A2UI_TOOL_TITLE;

/// `a2ui_catalog`: returns the catalog guide.
pub struct A2uiCatalogTool {
    catalog: Arc<A2uiCatalog>,
}

impl A2uiCatalogTool {
    /// Creates the tool around the loaded catalog.
    pub fn new(catalog: Arc<A2uiCatalog>) -> Self {
        Self { catalog }
    }
}

#[async_trait]
impl Tool for A2uiCatalogTool {
    fn name(&self) -> &str {
        TOOL_CATALOG
    }

    fn description(&self) -> &str {
        "Load the A2UI component catalog (component names, props, examples). Call this once before your first a2ui_present submission."
    }

    fn title(&self) -> Option<&str> {
        Some(A2UI_TOOL_TITLE)
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "required": []})
    }

    async fn call(&self, _args: JsonMap, _ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        Ok(ToolResultBlock::success(self.catalog.guide_text()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::ToolResultState;

    #[tokio::test]
    async fn the_catalog_tool_returns_the_loaded_catalog_guide() {
        let catalog = Arc::new(A2uiCatalog::load_basic().expect("basic catalog"));
        let tool = A2uiCatalogTool::new(Arc::clone(&catalog));
        assert_eq!(tool.name(), TOOL_CATALOG);
        assert_eq!(tool.title(), Some(A2UI_TOOL_TITLE));
        assert!(tool.is_read_only());
        let result = tool
            .call(JsonMap::new(), ToolExecutionContext::default())
            .await
            .expect("call");
        assert_eq!(result.final_state(), ToolResultState::Success);
        assert_eq!(result.text_content(), catalog.guide_text());
        assert!(result.text_content().contains("# A2UI Component Catalog"));
    }
}
