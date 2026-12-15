//! `ClarificationMiddleware`: the SDK's built-in HITL clarification capability, mirroring Java
//! `ClarificationMiddleware` (spec §9, v1.10).
//!
//! Attach it to the agent to give it the `ask_user_question` tool, independent of any A2UI
//! toggle. It registers the *plain* flavour of the tool (`enable_a2ui=false`): the tool validates
//! the structured questions and suspends with the canonical `{"questions":[…]}` JSON, which a
//! frontend renders as a native plain-text question card — no catalog, renderer or A2UI runtime
//! involved.
//!
//! Rust deviation (same as [`crate::A2uiExtension`]): core `Middleware` has no tool-install seam,
//! so the tool is registered on the host toolkit through [`ClarificationMiddleware::install`]
//! instead of a framework callback. When both this middleware and [`crate::A2uiExtension`] are
//! wired, mount exactly one: `install` replaces a previous binding of this capability's ask tool
//! (so whichever installs last wins), while a foreign tool under the name is left alone.

use std::sync::Arc;

use agentscope_core::middleware::{ExtensionPoint, Middleware};
use agentscope_core::tool::Toolkit;

use crate::tool::ask_user_question::AskUserQuestionTool;
use crate::tool::install_tool;

/// The built-in HITL clarification capability as a pass-through middleware.
///
/// It overrides no hook: like Java `ClarificationMiddleware` (a `MiddlewareBase` with only
/// `installTools`), its whole contribution is the plain `ask_user_question` tool install.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClarificationMiddleware;

impl ClarificationMiddleware {
    /// Creates the middleware.
    pub fn new() -> Self {
        Self
    }

    /// Registers the plain `ask_user_question` tool on the host toolkit.
    ///
    /// A previous binding of this capability's ask tool is replaced with the plain flavour
    /// (Java `ClarificationMiddleware#installTools`); a foreign tool occupying the name is
    /// logged and left untouched.
    pub fn install(&self, toolkit: &mut Toolkit) {
        install_tool(toolkit, Arc::new(AskUserQuestionTool::new(None, false)));
    }
}

impl Middleware for ClarificationMiddleware {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::A2uiConfig;
    use crate::envelope::{TOOL_ASK_USER_QUESTION, TOOL_CATALOG, TOOL_PRESENT, TOOL_RENDER};
    use crate::extension::A2uiExtension;
    use crate::test_support::args;
    use agentscope_core::message::ToolResultBlock;
    use agentscope_core::tool::{FunctionTool, ToolExecutionContext};
    use agentscope_core::Error;
    use serde_json::json;

    #[tokio::test]
    async fn it_registers_only_the_plain_ask_tool() {
        let middleware = ClarificationMiddleware::new();
        let mut toolkit = Toolkit::new();
        middleware.install(&mut toolkit);
        let ask = toolkit
            .get_tool(TOOL_ASK_USER_QUESTION)
            .expect("ask_user_question installed");
        assert!(ask
            .parameters_schema()
            .pointer("/properties/mode")
            .is_none());
        assert!(ask.description().contains("plain-text question card"));
        assert!(toolkit.get_tool(TOOL_RENDER).is_none());
        assert!(toolkit.get_tool(TOOL_PRESENT).is_none());
        assert!(toolkit.get_tool(TOOL_CATALOG).is_none());

        let error = ask
            .call(
                args(json!({
                    "questions": [
                        {"id": "q1", "question": "Pick one", "type": "select", "options": ["a", "b"]}
                    ]
                })),
                ToolExecutionContext::default(),
            )
            .await
            .expect_err("plain mode suspends");
        match error {
            Error::ToolSuspended(payload) => {
                assert!(payload.starts_with("{\"questions\":"), "{payload}");
                assert!(!payload.contains("createSurface"), "{payload}");
            }
            other => panic!("expected a tool suspension, got {other}"),
        }
    }

    #[test]
    fn it_replaces_a_prior_a2ui_ask_tool_but_keeps_a_foreign_one() {
        let extension =
            A2uiExtension::new(A2uiConfig::builder().ask_user_question_a2ui(true).build())
                .expect("extension");
        let mut toolkit = Toolkit::new();
        extension.install(&mut toolkit);
        assert!(toolkit
            .get_tool(TOOL_ASK_USER_QUESTION)
            .expect("a2ui ask tool")
            .parameters_schema()
            .pointer("/properties/mode")
            .is_some());

        ClarificationMiddleware::new().install(&mut toolkit);
        let ask = toolkit
            .get_tool(TOOL_ASK_USER_QUESTION)
            .expect("plain ask tool");
        assert!(ask
            .parameters_schema()
            .pointer("/properties/mode")
            .is_none());

        // A foreign host tool under the same name is never overwritten.
        let foreign = FunctionTool::new(
            TOOL_ASK_USER_QUESTION,
            "host-owned ask",
            json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("host"))),
        );
        let mut host_toolkit = Toolkit::new();
        host_toolkit.register_tool(Arc::new(foreign));
        ClarificationMiddleware::new().install(&mut host_toolkit);
        assert_eq!(
            host_toolkit
                .get_tool(TOOL_ASK_USER_QUESTION)
                .expect("foreign tool stays bound")
                .description(),
            "host-owned ask"
        );
    }

    #[test]
    fn it_participates_in_no_extension_point() {
        let middleware = ClarificationMiddleware::default();
        assert!(middleware.active_points().is_empty());
    }
}
