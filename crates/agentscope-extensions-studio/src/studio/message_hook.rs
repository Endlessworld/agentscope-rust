//! Hook for automatically forwarding agent messages to Studio.
//!
//! Java's `StudioMessageHook` implements the (now deprecated) `Hook` interface
//! and intercepts `PostCallEvent`. Rust's core has no `Hook`; the equivalent is
//! a [`Middleware`](agentscope_core::middleware::Middleware) intercepting
//! `on_agent`: after the core event stream completes we forward the final
//! message to Studio as a fire-and-forget side effect. Failures are logged but
//! never interrupt agent execution.
use std::sync::{Arc, Mutex};

use futures::StreamExt;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::event::AgentEvent;
use agentscope_core::message::Msg;
use agentscope_core::middleware::{AgentInput, EventStream, Middleware, Next};

use crate::studio::client::StudioClient;

/// Mutable forwarding state shared by every agent that holds this hook.
#[derive(Default)]
struct HookState {
    active: bool,
    client: Option<Arc<StudioClient>>,
}

/// Middleware that forwards the final output message of each agent invocation
/// to Studio for visualization.
pub struct StudioMessageHook {
    state: Mutex<HookState>,
}

impl StudioMessageHook {
    /// Creates an active hook backed by the given Studio client.
    pub fn new(client: Arc<StudioClient>) -> Self {
        Self {
            state: Mutex::new(HookState {
                active: true,
                client: Some(client),
            }),
        }
    }

    /// Creates a no-op hook (mirrors Java's tolerant handling of a null client).
    pub fn disabled() -> Self {
        Self {
            state: Mutex::new(HookState {
                active: true,
                client: None,
            }),
        }
    }

    /// Points the hook at a new client and re-enables forwarding.
    ///
    /// Mirrors Java `StudioMessageHook#updateClient`: agents that already copied
    /// this hook instance follow the new initialization instead of going stale.
    pub fn update_client(&self, client: Arc<StudioClient>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.client = Some(client);
        state.active = true;
    }

    /// Disables forwarding.
    ///
    /// Mirrors Java `StudioMessageHook#deactivate`: agents that already copied this
    /// hook instance stop forwarding until [`update_client`](Self::update_client).
    pub fn deactivate(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active = false;
        state.client = None;
    }

    /// Snapshot of the forwarding state: `None` when deactivated, `Some(None)` when
    /// active without a client.
    fn current_client(&self) -> Option<Option<Arc<StudioClient>>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active.then(|| state.client.clone())
    }
}

impl Middleware for StudioMessageHook {
    fn on_agent(
        &self,
        _ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        let stream = next(input);
        let client = match self.current_client() {
            None => return stream,
            Some(Some(client)) => client,
            Some(None) => {
                tracing::warn!(
                    "StudioMessageHook has no Studio client; skipping message forwarding"
                );
                return stream;
            }
        };

        // Capture the last assistant/result message as it streams, then forward it
        // once the stream ends. Failures are logged, never propagated.
        let (tx, rx) = tokio::sync::mpsc::channel::<Msg>(1);
        let forwarded = stream.map(move |item| {
            if let Ok(event) = &item {
                if let Some(msg) = final_message(event) {
                    let _ = tx.try_send(msg);
                }
            }
            item
        });

        let client_for_task = client.clone();
        tokio::spawn(async move {
            let mut rx = rx;
            // Keep only the most recent forwarded message.
            let mut last: Option<Msg> = None;
            while let Some(msg) = rx.recv().await {
                last = Some(msg);
            }
            if let Some(msg) = last {
                if let Err(err) = client_for_task.push_message(&msg).await {
                    tracing::error!(error = %err, "failed to push message to Studio");
                }
            }
        });

        Box::pin(forwarded)
    }
}

/// Extracts a forwardable final message from an agent event.
///
/// Mirrors Java's `PostCallEvent#getFinalMessage`: the `AGENT_RESULT` payload.
///
/// The core writes the final reply under `fields["reply"]`
/// (`react_agent.rs`: `data.fields.insert("reply", ...)`). Reading `"message"`
/// here made `final_message()` always `None`, so Studio forwarding never fired.
/// `"message"` is still accepted as a fallback for third-party producers.
fn final_message(event: &AgentEvent) -> Option<Msg> {
    match event {
        AgentEvent::AgentResult(data) | AgentEvent::AgentEnd(data) => data
            .fields
            .get("reply")
            .or_else(|| data.fields.get("message"))
            .and_then(|v| serde_json::from_value::<Msg>(v.clone()).ok()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use agentscope_core::event::EventData;
    use agentscope_core::middleware::MiddlewareChain;

    use crate::studio::http::testing::{Outcome, ScriptedTransport};

    fn result_with(fields: &[(&str, serde_json::Value)]) -> AgentEvent {
        let mut data = EventData::default();
        for (k, v) in fields {
            data.fields.insert((*k).to_string(), v.clone());
        }
        AgentEvent::AgentResult(data)
    }

    /// The key the core actually writes must be the one we read.
    #[test]
    fn reads_reply_key_written_by_core() {
        let msg = Msg::assistant("hello");
        let event = result_with(&[("reply", serde_json::json!(msg))]);
        let extracted = final_message(&event).expect("reply should be extracted");
        assert_eq!(extracted, msg);
    }

    /// Legacy/third-party producers using `message` keep working.
    #[test]
    fn falls_back_to_message_key() {
        let msg = Msg::assistant("legacy");
        let event = result_with(&[("message", serde_json::json!(msg))]);
        assert_eq!(final_message(&event), Some(msg));
    }

    #[test]
    fn non_result_events_yield_none() {
        assert!(final_message(&AgentEvent::AgentStart(EventData::default())).is_none());
    }

    /// A `Model` that answers with one text block so a real agent run completes.
    struct AnsweringModel;

    #[async_trait::async_trait]
    impl agentscope_core::model::Model for AnsweringModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<agentscope_core::model::ToolSchema>,
            _options: agentscope_core::model::GenerateOptions,
        ) -> futures::stream::BoxStream<
            '_,
            agentscope_core::error::Result<agentscope_core::model::ChatResponse>,
        > {
            let response = agentscope_core::model::ChatResponse::builder()
                .id("resp-hook")
                .content(vec![agentscope_core::message::ContentBlock::Text(
                    agentscope_core::message::TextBlock::new("hello"),
                )])
                .finish_reason("stop")
                .build();
            Box::pin(futures::stream::iter(vec![Ok(response)]))
        }

        fn model_name(&self) -> &str {
            "gpt-4o-mini"
        }
    }

    fn client_over(transport: Arc<ScriptedTransport>) -> Arc<StudioClient> {
        Arc::new(StudioClient::with_transport(
            crate::studio::config::StudioConfig::builder()
                .studio_url("http://127.0.0.1:3000")
                .run_id("run-hook")
                .max_retries(0)
                .build(),
            transport,
        ))
    }

    async fn run_agent_with_hook(hook: Arc<StudioMessageHook>) {
        let mut chain = MiddlewareChain::new();
        chain.add_arc(hook);
        let agent = agentscope_core::agent::ReActAgent::builder()
            .name("forwarding-agent")
            .model(Arc::new(AnsweringModel))
            .middleware_chain(chain)
            .build()
            .expect("agent builds");
        agent
            .call(vec![Msg::user("hi")])
            .await
            .expect("call succeeds");
    }

    async fn wait_for_requests(transport: &ScriptedTransport, expected: usize) {
        for _ in 0..100 {
            if transport.attempt_count() >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "expected {expected} Studio requests, saw {}",
            transport.attempt_count()
        );
    }

    #[tokio::test]
    async fn an_active_hook_forwards_the_final_message() {
        let transport = Arc::new(ScriptedTransport::always(Outcome::ok(200, "")));
        let hook = Arc::new(StudioMessageHook::new(client_over(transport.clone())));
        run_agent_with_hook(hook).await;
        wait_for_requests(&transport, 1).await;
    }

    #[tokio::test]
    async fn deactivate_stops_forwarding_for_holders_of_the_same_hook() {
        let transport = Arc::new(ScriptedTransport::always(Outcome::ok(200, "")));
        let hook = Arc::new(StudioMessageHook::new(client_over(transport.clone())));
        hook.deactivate();
        run_agent_with_hook(hook).await;
        // Give the hook's detached push task time to run before asserting nothing was sent.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            transport.attempt_count(),
            0,
            "a deactivated hook must not forward"
        );
    }

    #[tokio::test]
    async fn update_client_switches_the_hook_to_the_new_client() {
        let old_transport = Arc::new(ScriptedTransport::always(Outcome::ok(200, "")));
        let new_transport = Arc::new(ScriptedTransport::always(Outcome::ok(200, "")));
        let hook = Arc::new(StudioMessageHook::new(client_over(old_transport.clone())));
        hook.deactivate();
        hook.update_client(client_over(new_transport.clone()));

        run_agent_with_hook(hook).await;
        wait_for_requests(&new_transport, 1).await;
        assert_eq!(new_transport.attempt_count(), 1);
        assert_eq!(old_transport.attempt_count(), 0);
    }
}
