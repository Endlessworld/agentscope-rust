//! Durable + ACP v2: an idle session's background completion wakes the model and the
//! wakeup turn reaches the client through the v2 session bus with its turn-scoped `_meta` and
//! lifecycle snapshots.
#![cfg(all(feature = "acp-v2", feature = "durable"))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v2::schema as v2;
use agent_client_protocol::v2::ConnectionTo;
use agent_client_protocol::{Agent, Channel, Client};
use agentscope_core::message::{ContentBlock as CoreBlock, Msg, TextBlock};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
use agentscope_extensions_acp::config::ModelChoice;
use agentscope_extensions_acp::AcpCodingAgent;
use agentscope_harness::agent::bus::MessageBus;
use agentscope_harness::agent::HarnessAgent;

struct WakeupModel {
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait::async_trait]
impl Model for WakeupModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        _tools: Vec<ToolSchema>,
        _options: GenerateOptions,
    ) -> futures::stream::BoxStream<'_, agentscope_core::error::Result<ChatResponse>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(
            messages
                .iter()
                .map(|message| message.text_content())
                .collect(),
        );
        let text = if call == 0 {
            "first reply"
        } else {
            "wakeup reply"
        };
        Box::pin(futures::stream::once(async move {
            Ok(ChatResponse::builder()
                .content(vec![CoreBlock::Text(TextBlock::new(text))])
                .build())
        }))
    }

    fn model_name(&self) -> &str {
        "wakeup-model"
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "agentscope_acp_v2_wakeup_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// A turn-finished snapshot carries its stop reason; the ready snapshot sent on
/// `session/new` does not and must not be mistaken for the end of a turn.
fn is_turn_idle(update: &v2::SessionUpdate) -> bool {
    matches!(
        update,
        v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(idle)) if idle.stop_reason.is_some()
    )
}

/// Waits for the next idle snapshot at or after `from` and returns its index.
async fn wait_for_idle_from(
    notifications: &Arc<Mutex<Vec<v2::UpdateSessionNotification>>>,
    from: usize,
    timeout: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        {
            let seen = notifications.lock().unwrap();
            if let Some(index) =
                seen.iter()
                    .enumerate()
                    .skip(from)
                    .find_map(|(index, notification)| {
                        is_turn_idle(&notification.update).then_some(index)
                    })
            {
                return index;
            }
            if tokio::time::Instant::now() >= deadline {
                let updates: Vec<String> = seen
                    .iter()
                    .map(|notification| format!("{:?}", notification.update))
                    .collect();
                panic!("timed out waiting for an idle state update, saw {updates:?}");
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn chunk_text(update: &v2::SessionUpdate) -> Option<String> {
    match update {
        v2::SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            v2::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        },
        _ => None,
    }
}

#[tokio::test]
async fn a_background_completion_wakes_a_v2_session_through_the_bus_with_its_turn_id() {
    let root = temp_root("wakeup");
    let (agent_channel, client_channel) = Channel::duplex();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let bus_slot: Arc<Mutex<Option<Arc<dyn MessageBus>>>> = Arc::new(Mutex::new(None));
    let model = Arc::new(WakeupModel {
        calls: Arc::clone(&calls),
        seen: Arc::clone(&seen),
    });
    let factory_root = root.clone();
    let factory_slot = Arc::clone(&bus_slot);
    let factory = move |_cwd: PathBuf, session_id: &str| {
        let agent = HarnessAgent::builder()
            .name("acp-v2-wakeup-test")
            .model(Arc::clone(&model) as Arc<dyn Model>)
            .session_id(session_id)
            .cwd(factory_root.clone())
            .workspace(factory_root.join(".agentscope").join("workspace"))
            .disable_memory_hooks()
            .max_iters(3)
            .build();
        if let Some(bus) = agent.message_bus() {
            *factory_slot.lock().unwrap() = Some(Arc::clone(bus));
        }
        agent
    };
    let agent = AcpCodingAgent::builder()
        .model_factory(factory)
        .models(vec![ModelChoice {
            id: "stub".to_string(),
            name: "Stub".to_string(),
            provider: None,
            catalog_key: None,
            base_url: None,
        }])
        .build()
        .expect("build AcpCodingAgent");
    let agent_task = tokio::spawn(async move { agent.run_with_transport(agent_channel).await });

    let notifications: Arc<Mutex<Vec<v2::UpdateSessionNotification>>> =
        Arc::new(Mutex::new(Vec::new()));
    let collected = Arc::clone(&notifications);
    let client_root = root.clone();

    Client
        .v2()
        .on_receive_notification(
            async move |notification: v2::UpdateSessionNotification, _cx| {
                collected.lock().unwrap().push(notification);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            client_channel,
            |connection: ConnectionTo<Agent>| async move {
                connection
                    .send_request(v2::InitializeRequest::new(
                        ProtocolVersion::V2,
                        v2::Implementation::new("v2-wakeup-client", "0.0.0"),
                    ))
                    .block_task()
                    .await?;
                let new = connection
                    .send_request(v2::NewSessionRequest::new(client_root.clone()))
                    .block_task()
                    .await?;
                let session_id = new.session_id.clone();
                connection
                    .send_request(v2::PromptRequest::new(
                        session_id.clone(),
                        vec![v2::ContentBlock::Text(v2::TextContent::new("hello"))],
                    ))
                    .block_task()
                    .await?;
                let first_idle = wait_for_idle_from(&notifications, 0, Duration::from_secs(30)).await;
                {
                    let seen_notifications = notifications.lock().unwrap();
                    assert!(
                        seen_notifications[..=first_idle]
                            .iter()
                            .filter_map(|notification| chunk_text(&notification.update))
                            .any(|text| text == "first reply"),
                        "the foreground turn must stream its reply before the wakeup"
                    );
                }

                let bus = bus_slot
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("the session factory bound a message bus");
                bus.inbox_push(
                    &session_id.to_string(),
                    serde_json::json!({
                        "type": "hint",
                        "id": "bg-1",
                        "hint": "<system-notification>Tool 'execute' running in background has completed. Result: woke</system-notification>",
                        "source": "tool_output",
                    }),
                )
                .await
                .expect("push background hint");
                bus.enqueue_wakeup("user", &session_id.to_string(), "agent")
                    .await
                    .expect("enqueue wakeup");

                let second_idle =
                    wait_for_idle_from(&notifications, first_idle + 1, Duration::from_secs(30))
                        .await;
                let wakeup: Vec<v2::UpdateSessionNotification> = {
                    let seen_notifications = notifications.lock().unwrap();
                    seen_notifications[first_idle + 1..=second_idle].to_vec()
                };

                let reply = wakeup
                    .iter()
                    .find(|notification| {
                        chunk_text(&notification.update).as_deref() == Some("wakeup reply")
                    })
                    .expect("the wakeup turn's reply must stream after the background hint");
                let turn_id = reply
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("turnId"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                assert!(
                    !turn_id.is_empty(),
                    "wakeup updates must carry _meta.turnId so the client files them in a turn"
                );
                assert!(
                    wakeup.iter().any(|notification| matches!(
                        notification.update,
                        v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
                    )),
                    "a wakeup turn must report running before streaming"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 2);
                let seen_calls = seen.lock().unwrap();
                assert!(
                    seen_calls[1]
                        .iter()
                        .any(|text| text.contains("background has completed. Result: woke")),
                    "the wakeup turn must receive the background hint in its model input, got {:?}",
                    seen_calls[1]
                );
                Ok::<(), agent_client_protocol::Error>(())
            },
        )
        .await
        .expect("v2 wakeup client");

    agent_task.abort();
    let _ = std::fs::remove_dir_all(&root);
}
