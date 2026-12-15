//! `A2uiMiddleware`: plain-middleware wiring for the A2UI capability, mirroring Java
//! `A2uiMiddleware`.
//!
//! Deviation from Java (裁定 R4=b, KV cache constraint): there is **no** `on_reasoning` hook.
//! Java rewrote already-sent `a2ui_render` tool results into short prose on later turns, which
//! changes the request prefix and invalidates the provider prompt cache. Rust produces the short
//! prose from the first turn and carries the envelope in tool-result metadata instead.

use std::sync::Arc;

use async_trait::async_trait;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::middleware::{AgentInput, EventStream, ExtensionPoint, Middleware, Next};

use crate::render::A2uiRenderer;
use crate::state::RunScope;

/// Static constraints appended to the hosting agent's system prompt (Java `SYSTEM_PROMPT_APPEND`).
pub const SYSTEM_PROMPT_APPEND: &str = "\n\n## A2UI structured UI\n- Show structured UI with `a2ui_render` — it is the only UI entry; it creates or updates the surface from your request. Never hand-write A2UI envelope JSON in reply text.\n- The tool takes a natural-language `description` of the UI (plus optional `context` data it must show); a dedicated render agent builds the component tree — you never handle components or props yourself.\n- `surfaceId` is managed by the system: never generate, guess, or modify it.\n- Once `a2ui_render` succeeds, the surface is on screen: end your turn there instead of restating it in words.\n- Collect user input with `ask_user_question` instead of plain-text follow-up questions.\n";

/// The A2UI capability as a single plain middleware.
///
/// * `on_agent` installs a fresh per-run [`crate::A2uiRunState`] holder for the call's scope.
/// * `on_system_prompt` appends a construction-time constant only (the static block plus the
///   wiring-time `preference_block`), so repeated calls produce byte-identical output.
/// * It deliberately does not touch `on_reasoning`: history is never rewritten.
pub struct A2uiMiddleware {
    renderer: Arc<A2uiRenderer>,
    append: String,
}

impl A2uiMiddleware {
    /// Creates the middleware around the shared renderer (see [`crate::A2uiExtension::middleware`]).
    pub fn new(renderer: Arc<A2uiRenderer>) -> Self {
        let append = format!(
            "{SYSTEM_PROMPT_APPEND}{}",
            renderer.config().preference_block()
        );
        Self { renderer, append }
    }

    /// The renderer shared with the installed tools.
    pub fn renderer(&self) -> &Arc<A2uiRenderer> {
        &self.renderer
    }

    /// The static block this middleware appends to every system prompt.
    pub fn system_prompt_append(&self) -> &str {
        &self.append
    }
}

#[async_trait]
impl Middleware for A2uiMiddleware {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnAgent, ExtensionPoint::OnSystemPrompt]
    }

    fn on_agent(
        &self,
        ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        let scope = RunScope::from_context(ctx);
        self.renderer.run_states().begin(&scope.key());
        next(input)
    }

    async fn on_system_prompt(&self, _ctx: &RuntimeContext, current_prompt: String) -> String {
        format!("{current_prompt}{}", self.append)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::A2uiConfig;
    use crate::extension::A2uiExtension;
    use crate::test_support::ScriptedModel;
    use agentscope_core::agent::ReActAgent;
    use agentscope_core::message::{Msg, ToolResultBlock};
    use agentscope_core::middleware::MiddlewareChain;
    use agentscope_core::model::Model;
    use agentscope_core::tool::{FunctionTool, Toolkit};
    use serde_json::json;

    #[tokio::test]
    async fn the_system_prompt_append_is_byte_identical_across_calls() {
        let extension = A2uiExtension::new(
            A2uiConfig::builder()
                .append_preference("Use dark mode")
                .build(),
        )
        .expect("extension");
        let middleware = extension.middleware();
        let ctx = RuntimeContext::new();
        let dynamic: &dyn Middleware = &middleware;
        let first = dynamic
            .on_system_prompt(&ctx, "base prompt".to_string())
            .await;
        let second = dynamic
            .on_system_prompt(&ctx, "base prompt".to_string())
            .await;
        assert_eq!(first.as_bytes(), second.as_bytes());
        assert_eq!(first, second);
        assert!(first.starts_with("base prompt"), "{first}");
        assert!(first.contains("## A2UI structured UI"), "{first}");
        assert!(first.contains("Use dark mode"), "{first}");
        assert!(
            first.ends_with(&middleware.system_prompt_append().to_string()),
            "the append is the construction-time constant"
        );
    }

    #[tokio::test]
    async fn the_middleware_never_rewrites_previous_messages() {
        let host_model = Arc::new(ScriptedModel::named(
            "host-model",
            vec![
                ScriptedModel::tool_call("c1", "echo", json!({})),
                ScriptedModel::text("done"),
            ],
        ));
        let extension = A2uiExtension::new(A2uiConfig::defaults()).expect("extension");
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(extension.middleware()));
        let toolkit = Toolkit::new();
        toolkit.register_tool(Arc::new(FunctionTool::new(
            "echo",
            "echoes its input",
            json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("echoed"))),
        )));
        let agent = ReActAgent::builder()
            .name("host")
            .model(Arc::clone(&host_model) as Arc<dyn Model>)
            .toolkit(toolkit)
            .todo_tool(false)
            .middleware_chain(chain)
            .max_iters(4)
            .build()
            .expect("agent");
        let reply = agent.call(vec![Msg::user("hi")]).await.expect("call");
        assert_eq!(reply.text_content(), "done");

        let seen = host_model.seen();
        assert_eq!(seen.len(), 2);
        let second = serde_json::to_value(&seen[1]).expect("serialize");
        for (index, message) in seen[0].iter().enumerate() {
            assert_eq!(
                serde_json::to_value(message).expect("serialize"),
                second[index],
                "message {index} changed between two requests"
            );
        }
        assert!(
            seen[1].len() > seen[0].len(),
            "the tool round may only append to the tail"
        );
    }
}
