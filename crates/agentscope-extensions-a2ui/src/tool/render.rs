//! `a2ui_render`: the hosting agent's single UI entry, mirroring Java `A2uiRenderTool`.
//!
//! KV cache deviation from Java (裁定 R4=b): the tool result text is a fixed short prose summary
//! from the first turn; the accepted envelope travels in `ToolResultBlock.metadata` under
//! [`METADATA_ENVELOPE`].

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext};
use agentscope_core::Result;

use crate::envelope::TOOL_RENDER;
use crate::error::A2uiError;
use crate::render::A2uiRenderer;
use crate::state::RunScope;

use super::A2UI_TOOL_TITLE;

const DESCRIPTION: &str = "Render (create or update) a structured A2UI surface from a natural-language description; a dedicated render agent generates the component tree. Put the UI spec in `description` and any data it must show in `context`. This is the only UI entry — never hand-write A2UI JSON in reply text, and after a successful call do not restate the UI in words.";

/// `a2ui_render(description, context, force)`.
pub struct A2uiRenderTool {
    renderer: Arc<A2uiRenderer>,
    return_direct: bool,
}

impl A2uiRenderTool {
    /// Creates the tool backed by `renderer`; `return_direct` marks a successful render as the
    /// turn's closing answer (Java `AgentTool.isReturnDirect`).
    pub fn new(renderer: Arc<A2uiRenderer>, return_direct: bool) -> Self {
        Self {
            renderer,
            return_direct,
        }
    }

    /// The renderer this tool calls.
    pub fn renderer(&self) -> &Arc<A2uiRenderer> {
        &self.renderer
    }
}

#[async_trait]
impl Tool for A2uiRenderTool {
    fn name(&self) -> &str {
        TOOL_RENDER
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn title(&self) -> Option<&str> {
        Some(A2UI_TOOL_TITLE)
    }

    fn is_return_direct(&self) -> bool {
        self.return_direct
    }

    /// One render at a time: the per-run idempotency check and the surface state update must not
    /// race between two parallel calls of the same batch.
    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "Natural-language spec of the UI to render: purpose, sections, fields and the data to show. The render model only sees this text, so be complete."
                },
                "context": {
                    "type": "string",
                    "description": "Optional supporting data the UI must display (records, numbers, prior answers)."
                },
                "force": {
                    "type": "boolean",
                    "description": "Set true only when the user explicitly asked for a different UI; by default a turn renders at most one surface and a repeated call returns the delivered one."
                }
            },
            "required": ["description"]
        })
    }

    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let Some(description) = args
            .get("description")
            .and_then(Value::as_str)
            .filter(|description| !description.trim().is_empty())
        else {
            return Ok(ToolResultBlock::error(
                "`description` must be a non-blank natural-language UI spec.",
            ));
        };
        let context = args.get("context").and_then(Value::as_str);
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let scope = RunScope::from_runtime(&ctx.runtime);
        let run = self.renderer.run_states().install(&scope.key());
        match Arc::clone(&self.renderer)
            .render_from_intent(&scope, &run, description, context, force)
            .await
        {
            Ok(rendered) => Ok(rendered.tool_result()),
            Err(A2uiError::Validation(message)) => {
                Ok(ToolResultBlock::error(format!("Invalid A2UI: {message}")))
            }
            Err(error) => Ok(ToolResultBlock::error(format!(
                "A2UI render failed: {error}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::A2uiConfig;
    use crate::envelope::{
        utils, MESSAGE_TYPE_CREATE_SURFACE, MESSAGE_TYPE_UPDATE_COMPONENTS, METADATA_ENVELOPE,
        TOOL_RENDER,
    };
    use crate::extension::A2uiExtension;
    use crate::middleware::A2uiMiddleware;
    use crate::test_support::{args, tool_context, ScriptedModel};
    use agentscope_core::agent::{ReActAgent, RuntimeContext};
    use agentscope_core::message::{ContentBlock, GenerateReason, Msg, ToolResultState};
    use agentscope_core::middleware::{AgentInput, EventStream, Middleware, MiddlewareChain};
    use agentscope_core::model::Model;
    use agentscope_core::tool::Toolkit;
    use agentscope_core::AgentEvent;

    /// Runs the middleware's `on_agent` for `session_id`, which installs a fresh run holder — the
    /// same thing the agent loop does at the start of every call.
    fn begin_run(middleware: &A2uiMiddleware, session_id: &str) -> EventStream {
        let ctx = RuntimeContext::new().with_session_id(session_id);
        middleware.on_agent(
            &ctx,
            AgentInput::new(Vec::new()),
            Box::new(|_input| {
                Box::pin(futures::stream::empty::<agentscope_core::Result<AgentEvent>>())
            }),
        )
    }

    fn metadata_envelope(result: &ToolResultBlock) -> crate::envelope::A2uiEnvelope {
        let value = result
            .metadata
            .get(METADATA_ENVELOPE)
            .expect("envelope in metadata");
        utils::extract_envelope(&value.to_string()).expect("metadata carries a valid envelope")
    }

    fn render_model(steps: Vec<Vec<ContentBlock>>) -> Arc<ScriptedModel> {
        Arc::new(ScriptedModel::new(steps))
    }

    fn extension_with_model(model: Arc<ScriptedModel>) -> A2uiExtension {
        A2uiExtension::new(A2uiConfig::defaults())
            .expect("extension")
            .with_render_model(model as Arc<dyn Model>)
    }

    #[tokio::test]
    async fn the_render_tool_returns_fixed_prose_and_carries_the_envelope_in_metadata() {
        let model = render_model(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "Hello"}]}),
            ),
            ScriptedModel::text("done"),
        ]);
        let extension = extension_with_model(model);
        let renderer = extension.renderer();
        let middleware = A2uiMiddleware::new(Arc::clone(&renderer));
        let _stream = begin_run(&middleware, "sess-prose");
        let tool = A2uiRenderTool::new(renderer, false);
        let result = tool
            .call(
                args(json!({"description": "show hello"})),
                tool_context("sess-prose", None),
            )
            .await
            .expect("call");

        assert_eq!(result.final_state(), ToolResultState::Success);
        let text = result.text_content();
        assert!(
            text.starts_with("Displayed a new A2UI surface s-"),
            "{text}"
        );
        assert!(text.contains("(1 components: Text)"), "{text}");
        assert!(
            !text.contains("createSurface") && !text.contains("\"messages\""),
            "the envelope must never reach the model-visible text: {text}"
        );
        let envelope = metadata_envelope(&result);
        assert_eq!(envelope.message_type(), Some(MESSAGE_TYPE_CREATE_SURFACE));
        assert_eq!(envelope.components().len(), 1);
        assert_eq!(envelope.components()[0].get("text"), Some(&json!("Hello")));
        assert!(envelope.note().is_none());
    }

    #[tokio::test]
    async fn a_repeated_render_in_one_run_returns_the_delivered_surface() {
        let model = render_model(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "Hello"}]}),
            ),
            ScriptedModel::text("done"),
            ScriptedModel::text("this step must not be consumed"),
        ]);
        let extension = extension_with_model(Arc::clone(&model));
        let renderer = extension.renderer();
        let middleware = A2uiMiddleware::new(Arc::clone(&renderer));
        let _stream = begin_run(&middleware, "sess-idem");
        let tool = A2uiRenderTool::new(renderer, false);
        let ctx = tool_context("sess-idem", None);

        let first = tool
            .call(args(json!({"description": "show hello"})), ctx.clone())
            .await
            .expect("first render");
        assert_eq!(first.final_state(), ToolResultState::Success);
        assert!(first
            .text_content()
            .starts_with("Displayed a new A2UI surface s-"));

        let second = tool
            .call(
                args(json!({"description": "show hello again"})),
                ctx.clone(),
            )
            .await
            .expect("repeated render");
        let second_text = second.text_content();
        assert!(
            second_text.starts_with("NO-OP: this call rendered nothing new."),
            "{second_text}"
        );
        assert!(
            second_text.contains("Unchanged surface s-"),
            "{second_text}"
        );
        assert!(!second_text.contains("createSurface"), "{second_text}");
        assert!(!second_text.contains("\"messages\""), "{second_text}");

        let first_envelope = metadata_envelope(&first);
        let second_envelope = metadata_envelope(&second);
        assert!(second_envelope.note().is_some());
        assert_eq!(second_envelope.surface_id(), first_envelope.surface_id());
        assert_eq!(
            second_envelope.message_type(),
            Some(MESSAGE_TYPE_CREATE_SURFACE)
        );
        // The idempotent repeat did not pay for another render.
        assert_eq!(model.seen().len(), 2);
    }

    #[tokio::test]
    async fn force_renders_again_in_the_same_run() {
        let model = render_model(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "V1"}]}),
            ),
            ScriptedModel::text("done"),
            ScriptedModel::tool_call(
                "p2",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "V2"}]}),
            ),
            ScriptedModel::text("done"),
        ]);
        let extension = extension_with_model(Arc::clone(&model));
        let renderer = extension.renderer();
        let middleware = A2uiMiddleware::new(Arc::clone(&renderer));
        let _stream = begin_run(&middleware, "sess-force");
        let tool = A2uiRenderTool::new(renderer, false);
        let ctx = tool_context("sess-force", None);

        let first = tool
            .call(args(json!({"description": "first"})), ctx.clone())
            .await
            .expect("first render");
        let second = tool
            .call(
                args(json!({"description": "again", "force": true})),
                ctx.clone(),
            )
            .await
            .expect("forced render");

        assert!(second
            .text_content()
            .starts_with("Updated the A2UI surface s-"));
        let first_envelope = metadata_envelope(&first);
        let second_envelope = metadata_envelope(&second);
        assert_eq!(
            second_envelope.message_type(),
            Some(MESSAGE_TYPE_UPDATE_COMPONENTS)
        );
        assert_eq!(second_envelope.surface_id(), first_envelope.surface_id());
        assert_eq!(
            second_envelope.components()[0].get("text"),
            Some(&json!("V2"))
        );
        assert!(second_envelope.note().is_none());
        assert_eq!(model.seen().len(), 4);
    }

    #[tokio::test]
    async fn a_new_run_starts_a_new_surface() {
        let model = render_model(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "V1"}]}),
            ),
            ScriptedModel::text("done"),
            ScriptedModel::tool_call(
                "p2",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "V2"}]}),
            ),
            ScriptedModel::text("done"),
        ]);
        let extension = extension_with_model(model).with_state_store(Arc::new(
            agentscope_core::state::InMemoryAgentStateStore::new(),
        ));
        let renderer = extension.renderer();
        let middleware = A2uiMiddleware::new(Arc::clone(&renderer));
        let _stream = begin_run(&middleware, "sess-runs");
        let tool = A2uiRenderTool::new(renderer, false);
        let ctx = tool_context("sess-runs", None);

        let first = tool
            .call(args(json!({"description": "first"})), ctx.clone())
            .await
            .expect("first run");

        // A new agent call starts a fresh run holder for the same session.
        let _stream = begin_run(&middleware, "sess-runs");
        let second = tool
            .call(args(json!({"description": "second"})), ctx.clone())
            .await
            .expect("second run");

        let first_envelope = metadata_envelope(&first);
        let second_envelope = metadata_envelope(&second);
        assert_eq!(
            second_envelope.message_type(),
            Some(MESSAGE_TYPE_CREATE_SURFACE)
        );
        assert_ne!(second_envelope.surface_id(), first_envelope.surface_id());
    }

    #[tokio::test]
    async fn a_blank_description_is_rejected_without_rendering() {
        let model = render_model(vec![]);
        let extension = extension_with_model(Arc::clone(&model));
        let tool = A2uiRenderTool::new(extension.renderer(), false);
        let result = tool
            .call(
                args(json!({"description": "   "})),
                tool_context("sess-blank", None),
            )
            .await
            .expect("error result");
        assert_eq!(result.final_state(), ToolResultState::Error);
        assert!(result
            .text_content()
            .contains("`description` must be a non-blank"));
        assert!(model.seen().is_empty());
        let missing = tool
            .call(args(json!({})), tool_context("sess-blank", None))
            .await
            .expect("error result");
        assert_eq!(missing.final_state(), ToolResultState::Error);
    }

    #[tokio::test]
    async fn return_direct_turns_the_summary_into_the_closing_answer_and_keeps_the_envelope_in_metadata(
    ) {
        let host_model = Arc::new(ScriptedModel::named(
            "host-model",
            vec![
                ScriptedModel::tool_call("r1", TOOL_RENDER, json!({"description": "show hello"})),
                ScriptedModel::text("this follow-up must not be needed"),
            ],
        ));
        let model = render_model(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "Hello"}]}),
            ),
            ScriptedModel::text("done"),
        ]);
        let extension = A2uiExtension::new(A2uiConfig::builder().return_direct(true).build())
            .expect("extension")
            .with_render_model(model as Arc<dyn Model>);
        let mut toolkit = Toolkit::new();
        extension.install(&mut toolkit);
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(extension.middleware()));
        let agent = ReActAgent::builder()
            .name("host")
            .model(Arc::clone(&host_model) as Arc<dyn Model>)
            .toolkit(toolkit)
            .todo_tool(false)
            .middleware_chain(chain)
            .max_iters(4)
            .build()
            .expect("agent");

        let reply = agent
            .call(vec![Msg::user("show hello")])
            .await
            .expect("call");
        assert_eq!(reply.generate_reason(), GenerateReason::ToolReturnDirect);
        let text = reply.text_content();
        assert!(
            text.starts_with("Displayed a new A2UI surface s-"),
            "{text}"
        );
        assert!(!text.contains("createSurface"), "{text}");
        assert!(!text.contains("\"messages\""), "{text}");
        // returnDirect short-circuits the follow-up model call.
        assert_eq!(host_model.seen().len(), 1);

        // The persisted tool result keeps the full envelope in metadata for UI consumers.
        let state = agent.state_handle();
        let guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let envelope_value = guard
            .context()
            .iter()
            .flat_map(|message| message.content().iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult(result) => result.metadata.get(METADATA_ENVELOPE).cloned(),
                _ => None,
            })
            .expect("the tool result metadata carries the envelope");
        let envelope =
            utils::extract_envelope(&envelope_value.to_string()).expect("valid envelope");
        assert_eq!(envelope.components()[0].get("text"), Some(&json!("Hello")));
    }
}
