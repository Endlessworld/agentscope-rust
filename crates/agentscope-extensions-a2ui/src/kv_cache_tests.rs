//! KV cache regression suite (D4,裁定 R4=b).
//!
//! The repository's highest constraint (`AGENTS.md`): a middleware must never change the prefix
//! of an already-sent request. Java's `A2uiMiddleware#onReasoning` rewrote already-sent
//! `a2ui_render` tool results into prose on later turns; Rust produces the short prose from the
//! first turn and carries the full envelope in `ToolResultBlock.metadata`, so every request is
//! the previous one plus a tail addition.

use std::sync::Arc;

use serde_json::json;

use agentscope_core::agent::ReActAgent;
use agentscope_core::message::{ContentBlock, Msg};
use agentscope_core::middleware::{ExtensionPoint, Middleware, MiddlewareChain};
use agentscope_core::model::Model;
use agentscope_core::state::InMemoryAgentStateStore;
use agentscope_core::tool::Toolkit;

use crate::config::A2uiConfig;
use crate::envelope::{utils, MESSAGE_TYPE_CREATE_SURFACE, METADATA_ENVELOPE, TOOL_RENDER};
use crate::extension::A2uiExtension;
use crate::test_support::ScriptedModel;

/// Provider-visible bytes of one message: role plus content blocks. Framework-local fields such
/// as the message id and timestamp are excluded: the per-call system message is rebuilt with a
/// fresh id/timestamp on every `agent.call` and they never reach the provider.
fn prompt_bytes(message: &Msg) -> Vec<u8> {
    format!(
        "{:?}|{}",
        message.role(),
        serde_json::to_string(message.content()).expect("serialize content")
    )
    .into_bytes()
}

/// Asserts the earlier request's provider-visible prompt is a byte-identical prefix of the later
/// request's (the exact property a provider's longest-common-token-prefix cache relies on).
fn assert_prompt_prefix(earlier: &[Msg], later: &[Msg], label: &str) {
    assert!(
        earlier.len() <= later.len(),
        "{label}: the later request must extend the earlier one"
    );
    for (index, message) in earlier.iter().enumerate() {
        let before = prompt_bytes(message);
        let after = prompt_bytes(&later[index]);
        assert_eq!(
            before,
            after,
            "{label}: message {index} changed between requests\n before: {}\n after: {}",
            String::from_utf8_lossy(&before),
            String::from_utf8_lossy(&after)
        );
    }
}

/// Asserts two requests recorded inside the same `agent.call` carry byte-identical messages at
/// the same positions, including every serialized field (id, metadata, content).
fn assert_message_bytes_identical(earlier: &[Msg], later: &[Msg], label: &str) {
    assert!(
        earlier.len() <= later.len(),
        "{label}: the later request must extend the earlier one"
    );
    for (index, message) in earlier.iter().enumerate() {
        let before = serde_json::to_string(message).expect("serialize");
        let after = serde_json::to_string(&later[index]).expect("serialize");
        assert_eq!(
            before.as_bytes(),
            after.as_bytes(),
            "{label}: message {index} changed between requests:\n before: {before}\n after: {after}"
        );
    }
}

fn render_script(text: &str) -> Vec<Vec<ContentBlock>> {
    vec![
        ScriptedModel::tool_call(
            "p",
            "a2ui_present",
            json!({"components": [{"id": "root", "component": "Text", "text": text}]}),
        ),
        ScriptedModel::text("done"),
    ]
}

fn render_tool_results(messages: &[Msg]) -> Vec<&agentscope_core::message::ToolResultBlock> {
    messages
        .iter()
        .flat_map(|message| message.content().iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) if result.name.as_deref() == Some(TOOL_RENDER) => {
                Some(result)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_sent_history_prefix_stays_byte_identical_across_a2ui_renders_and_turns() {
    let host_model = Arc::new(ScriptedModel::named(
        "host-model",
        vec![
            ScriptedModel::tool_call("r1", TOOL_RENDER, json!({"description": "show hi"})),
            ScriptedModel::text("first done"),
            ScriptedModel::tool_call("r2", TOOL_RENDER, json!({"description": "show bye"})),
            ScriptedModel::text("second done"),
        ],
    ));
    let mut steps = render_script("Hi");
    steps.extend(render_script("Bye"));
    let render_model: Arc<dyn Model> = Arc::new(ScriptedModel::named("render-model", steps));

    let extension = A2uiExtension::new(A2uiConfig::defaults())
        .expect("extension")
        .with_state_store(Arc::new(InMemoryAgentStateStore::new()))
        .with_render_model(render_model);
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

    let first = agent
        .call(vec![Msg::user("show hi")])
        .await
        .expect("first call");
    assert_eq!(first.text_content(), "first done");
    let second = agent
        .call(vec![Msg::user("show bye")])
        .await
        .expect("second call");
    assert_eq!(second.text_content(), "second done");

    let seen = host_model.seen();
    assert_eq!(seen.len(), 4, "two reasoning steps per turn");
    // Within a call every serialized message byte stays identical between requests: request 0
    // is a full-message prefix of request 1, request 2 of request 3.
    assert_message_bytes_identical(&seen[0], &seen[1], "request 0 -> 1");
    assert_message_bytes_identical(&seen[2], &seen[3], "request 2 -> 3");
    // Across the turn boundary the provider-visible prompt is a byte-identical prefix: the
    // only difference in position 0 is the framework-local id/timestamp that `Msg::system`
    // mints per call; the system prompt text itself is byte-identical.
    assert_prompt_prefix(&seen[0], &seen[1], "request 0 -> 1");
    assert_prompt_prefix(&seen[1], &seen[2], "request 1 -> 2");
    assert_prompt_prefix(&seen[2], &seen[3], "request 2 -> 3");
    // Transitive check: the very first request is still a prefix of the last one, so no
    // middleware rewrote history in between.
    assert_prompt_prefix(&seen[0], &seen[3], "request 0 -> 3");
    for (index, message) in seen[1].iter().enumerate().skip(1) {
        let before = serde_json::to_string(message).expect("serialize");
        let after = serde_json::to_string(&seen[2][index]).expect("serialize");
        assert_eq!(
            before.as_bytes(),
            after.as_bytes(),
            "cross-turn message {index} changed between requests"
        );
    }

    // The system prompt text is identical across turns.
    assert!(
        seen[0][0].text_content().contains("## A2UI structured UI"),
        "{}",
        seen[0][0].text_content()
    );
    let system0 = seen[0][0].text_content();
    for (index, request) in seen.iter().enumerate() {
        assert_eq!(
            request[0].text_content().as_bytes(),
            system0.as_bytes(),
            "request {index}: system prompt changed"
        );
    }

    // The envelope only ever travels in tool-result metadata; the model-visible text is the
    // fixed short prose from the first turn on (no Java-style onReasoning rewrite).
    for (index, request) in seen.iter().enumerate() {
        for result in render_tool_results(request) {
            let text = result.text_content();
            assert!(
                text.starts_with("Displayed a new A2UI surface s-"),
                "request {index}: {text}"
            );
            assert!(
                !text.contains("createSurface")
                    && !text.contains("\"messages\"")
                    && !text.contains(METADATA_ENVELOPE),
                "request {index}: envelope leaked into the model-visible text: {text}"
            );
            let metadata = result
                .metadata
                .get(METADATA_ENVELOPE)
                .expect("envelope in metadata");
            let envelope = utils::extract_envelope(&metadata.to_string()).expect("valid envelope");
            assert_eq!(envelope.message_type(), Some(MESSAGE_TYPE_CREATE_SURFACE));
        }
    }

    // The persisted context keeps the full envelope in metadata for UI consumers.
    let state = agent.state_handle();
    let guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let persisted = render_tool_results(guard.context());
    assert_eq!(persisted.len(), 2, "one render result per turn");
    for result in persisted {
        let text = result.text_content();
        assert!(
            !text.contains("createSurface"),
            "the persisted model-visible text leaks the envelope: {text}"
        );
        let metadata = result
            .metadata
            .get(METADATA_ENVELOPE)
            .expect("persisted metadata carries the envelope");
        let envelope = utils::extract_envelope(&metadata.to_string()).expect("valid envelope");
        assert_eq!(envelope.components().len(), 1);
    }
}

#[test]
fn the_a2ui_middleware_declares_no_reasoning_hook() {
    let extension = A2uiExtension::new(A2uiConfig::defaults()).expect("extension");
    let middleware = extension.middleware();
    let points = middleware.active_points();
    assert_eq!(
        points,
        vec![ExtensionPoint::OnAgent, ExtensionPoint::OnSystemPrompt],
        "history rewriting hooks must stay inactive"
    );
    assert!(!points.contains(&ExtensionPoint::OnReasoning));
    assert!(!points.contains(&ExtensionPoint::OnModelCall));
    assert!(!points.contains(&ExtensionPoint::OnActing));
}
