//! Tools contributed by the A2UI extension: the host-facing `a2ui_render` and
//! `ask_user_question`, plus the tools of the render sub-agent (`a2ui_present` and
//! `a2ui_catalog`), which are public so hosts and tests can wire them directly.

use std::sync::Arc;

use agentscope_core::tool::{Tool, Toolkit};

pub mod ask_user_question;
pub mod catalog;
pub mod present;
pub mod render;

pub use ask_user_question::AskUserQuestionTool;
pub use catalog::A2uiCatalogTool;
pub use present::{A2uiPresentTool, EnvelopeSink, RejectionSink};
pub use render::A2uiRenderTool;

/// Marker returned by [`agentscope_core::tool::Tool::title`] on every tool this crate installs.
///
/// Used by [`crate::A2uiExtension::install`] and [`crate::ClarificationMiddleware::install`] to
/// tell a previous binding of this capability (which is replaced) from a foreign host tool under
/// the same name (which is left alone).
pub const A2UI_TOOL_TITLE: &str = "A2UI";

/// Registers an A2UI tool on the host toolkit unless a foreign tool already owns the name.
///
/// Mirrors Java `A2uiMiddleware#installUnlessTaken`: a previous binding of this capability
/// (recognised by its [`A2UI_TOOL_TITLE`] marker) is replaced so it picks up the fresh
/// renderer; any other tool under the name is logged and left untouched.
pub(crate) fn install_tool(toolkit: &mut Toolkit, tool: Arc<dyn Tool>) {
    let name = tool.name().to_string();
    if let Some(existing) = toolkit.get_tool(&name) {
        if existing.title() != Some(A2UI_TOOL_TITLE) {
            tracing::warn!(
                tool = %name,
                "Skip A2UI tool: the toolkit already binds a foreign tool under that name"
            );
            return;
        }
    }
    toolkit.register_tool(tool);
}
