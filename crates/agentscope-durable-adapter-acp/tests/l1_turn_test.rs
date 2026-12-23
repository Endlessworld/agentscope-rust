//! L1 happy paths: one durable turn is one ACP `session/prompt`.

mod common;

use std::sync::Arc;

use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::{ThreadBinding, TurnStatus};
use agentscope_durable::{HarnessAdapter, TickOutcome};
use agentscope_durable_adapter_acp::scripted::{Call, PromptStep, ScriptedPeer};
use common::{adapter, config, World};
use serde_json::json;

#[tokio::test]
async fn one_turn_is_one_prompt_and_the_reply_is_the_turn_output() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![
        PromptStep::text("Hello"),
        PromptStep::text(" world"),
        PromptStep::finish_with_usage("end_turn", json!({ "inputTokens": 3, "outputTokens": 4 })),
    ]);
    let world = World::new(adapter(config(), &peer)).await;

    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["sessionId"], "ses-1");
    assert_eq!(turn.output["stopReason"], "end_turn");
    assert_eq!(
        turn.output["message"],
        json!([{ "type": "text", "text": "Hello world" }])
    );
    assert_eq!(
        turn.output["usage"],
        json!({ "inputTokens": 3, "outputTokens": 4 })
    );

    let calls = peer.calls();
    assert!(matches!(&calls[0], Call::Initialize(_)));
    assert!(matches!(&calls[1], Call::NewSession { .. }));
    match &calls[2] {
        Call::Prompt {
            session_id,
            blocks,
            meta,
        } => {
            assert_eq!(session_id, "ses-1");
            assert_eq!(blocks, &vec![json!({ "type": "text", "text": "hi" })]);
            assert_eq!(meta["durable"]["turnId"], turn_id.as_str());
        }
        other => panic!("expected a prompt, got {other:?}"),
    }
    assert!(matches!(calls.last(), Some(Call::Close)));

    let events = world.acp_events().await;
    let types: Vec<&str> = events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect();
    assert_eq!(
        types,
        vec![
            "acp/prompt.dispatch",
            "acp/usage",
            "acp/prompt.completed",
            "acp/message"
        ]
    );
    assert_eq!(
        events[1].data["usage"],
        json!({ "inputTokens": 3, "outputTokens": 4 })
    );
    assert!(events.iter().all(|event| event.turn_id == turn_id));
    let dispatched = events[0].data["promptKey"].as_str().expect("prompt key");
    assert!(dispatched.starts_with(&turn_id), "{dispatched}");
}

#[tokio::test]
async fn boundary_updates_are_committed_and_streaming_chunks_are_not() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::Update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc1",
            "title": "Read a file",
            "kind": "read"
        })),
        PromptStep::Update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc1",
            "status": "in_progress"
        })),
        PromptStep::Update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc1",
            "status": "completed"
        })),
        PromptStep::Update(json!({ "sessionUpdate": "plan", "entries": [] })),
        PromptStep::text("streamed"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "go" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    assert_eq!(
        world.acp_event_types().await,
        vec![
            "acp/prompt.dispatch",
            "acp/tool_call",
            "acp/tool_call.update",
            "acp/plan",
            "acp/prompt.completed",
            "acp/message"
        ]
    );
    let events = world.acp_events().await;
    assert_eq!(events[0].data["sessionId"], "ses-1");
    assert_eq!(events[1].data["toolCallId"], "tc1");
    assert_eq!(events[2].data["status"], "completed");
    assert_eq!(
        world.turn(&turn_id).await.output["message"],
        json!([{ "type": "text", "text": "streamed" }])
    );
}

#[tokio::test]
async fn a_usage_update_is_committed_once_even_when_the_ending_repeats_it() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::Update(json!({ "sessionUpdate": "usage_update", "used": 10, "size": 100 })),
        PromptStep::text("done"),
        PromptStep::finish_with_usage("end_turn", json!({ "inputTokens": 1 })),
    ]);
    let world = World::new(adapter(config(), &peer)).await;
    world.submit("req-1", json!({ "text": "go" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let types = world.acp_event_types().await;
    assert_eq!(types.iter().filter(|kind| *kind == "acp/usage").count(), 1);
    let events = world.acp_events().await;
    let usage = events
        .iter()
        .find(|event| event.event_type == "acp/usage")
        .expect("usage");
    assert_eq!(
        usage.data,
        json!({ "stopReason": "end_turn", "usage": { "inputTokens": 1 } })
    );
    let completed = events
        .into_iter()
        .find(|event| event.event_type == "acp/prompt.completed")
        .expect("completed");
    assert_eq!(completed.data["usage"], json!({ "inputTokens": 1 }));
}

#[tokio::test]
async fn a_second_turn_continues_the_same_session_when_resume_is_enabled() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![PromptStep::text("first"), PromptStep::finish()]);
    peer.push_prompt(vec![PromptStep::text("second"), PromptStep::finish()]);
    let world = World::new(adapter(config().with_resume_from_checkpoint(true), &peer)).await;

    let first = world.submit("req-1", json!({ "text": "one" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&first).await.status, TurnStatus::Succeeded);

    let second = world.submit("req-2", json!({ "text": "two" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&second).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["sessionId"], "ses-1");
    assert_eq!(
        turn.output["message"],
        json!([{ "type": "text", "text": "second" }])
    );

    let prompts: Vec<String> = peer
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Prompt { session_id, .. } => Some(session_id),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, vec!["ses-1", "ses-1"]);
    assert!(peer.calls().iter().any(|call| matches!(
        call,
        Call::LoadSession { session_id, .. } if session_id == "ses-1"
    )));
    assert!(!world
        .acp_event_types()
        .await
        .contains(&"acp/session.replaced".to_string()));
}

#[tokio::test]
async fn a_new_session_replaces_the_old_one_when_resume_is_disabled() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_session_id("ses-2");
    peer.push_prompt(vec![PromptStep::finish()]);
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config(), &peer)).await;

    world.submit("req-1", json!({ "text": "one" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    let second = world.submit("req-2", json!({ "text": "two" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let turn = world.turn(&second).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["sessionId"], "ses-2");
    let replaced = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/session.replaced")
        .expect("session.replaced");
    assert_eq!(replaced.data["oldSessionId"], "ses-1");
    assert_eq!(replaced.data["newSessionId"], "ses-2");
    assert_eq!(
        replaced.data["reason"],
        "resume_from_checkpoint is disabled"
    );
}

#[tokio::test]
async fn an_agent_without_session_load_gets_a_new_session_and_the_replacement_is_recorded() {
    let peer = Arc::new(ScriptedPeer::new().with_capabilities(
        agentscope_durable_adapter_acp::AgentCapabilities {
            load_session: false,
            ..Default::default()
        },
    ));
    peer.push_session_id("ses-1");
    peer.push_session_id("ses-2");
    peer.push_prompt(vec![PromptStep::finish()]);
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config().with_resume_from_checkpoint(true), &peer)).await;

    world.submit("req-1", json!({ "text": "one" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    world.submit("req-2", json!({ "text": "two" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let replaced = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/session.replaced")
        .expect("session.replaced");
    assert_eq!(
        replaced.data["reason"],
        "agent does not support session/load"
    );
    assert!(!peer
        .calls()
        .iter()
        .any(|call| matches!(call, Call::LoadSession { .. })));
}

#[tokio::test]
async fn the_configured_mode_is_selected_right_after_the_session_exists() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config().with_mode("code"), &peer)).await;
    world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let calls = peer.calls();
    let mode_at = calls
        .iter()
        .position(|call| matches!(call, Call::SetMode { .. }))
        .expect("set_mode");
    let prompt_at = calls
        .iter()
        .position(|call| matches!(call, Call::Prompt { .. }))
        .expect("prompt");
    assert!(mode_at < prompt_at);
    assert!(matches!(
        &calls[mode_at],
        Call::SetMode { session_id, mode_id } if session_id == "ses-1" && mode_id == "code"
    ));
}

#[tokio::test]
async fn prompt_content_blocks_travel_verbatim() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config(), &peer)).await;
    let blocks = json!([
        { "type": "text", "text": "look at this" },
        { "type": "image", "data": "AAAA", "mimeType": "image/png" }
    ]);
    world.submit("req-1", json!({ "prompt": blocks })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let prompt = peer
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::Prompt { blocks, .. } => Some(blocks),
            _ => None,
        })
        .expect("prompt");
    assert_eq!(json!(prompt), blocks);
}

#[tokio::test]
async fn a_refusal_fails_the_turn_with_the_reason() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish_with("refusal")]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    assert!(turn.error.expect("error").contains("refusal"));
}

#[tokio::test]
async fn a_cancelled_stop_reason_ends_the_turn_cancelled() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish_with("cancelled")]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Cancelled);

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Cancelled);
    assert_eq!(turn.output["stopReason"], "cancelled");
}

#[tokio::test]
async fn a_broken_prompt_stream_fails_the_turn_as_an_unknown_outcome() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::text("partial"),
        PromptStep::Fail("connection reset".to_string()),
    ]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert!(error.contains("ACP prompt outcome unknown"), "{error}");
    assert!(error.contains("connection reset"), "{error}");
    assert_eq!(
        world.acp_event_types().await,
        vec!["acp/prompt.dispatch", "acp/recovery.refused"]
    );
}

#[tokio::test]
async fn input_without_a_prompt_is_a_failed_turn_and_never_connects() {
    for (input, expected) in [
        (json!({}), "ACP turn input must be"),
        (json!({ "text": "" }), "`text` must not be empty"),
        (json!({ "text": "   " }), "`text` must not be empty"),
        (json!({ "prompt": [] }), "`prompt` must not be empty"),
        (json!([]), "ACP turn input must be"),
        (json!({ "prompt": "  " }), "`prompt` must not be empty"),
        (
            json!({ "text": "hi", "idempotent": "yes" }),
            "`idempotent` must be a boolean",
        ),
    ] {
        let peer = Arc::new(ScriptedPeer::new());
        let world = World::new(adapter(config(), &peer)).await;
        let turn_id = world.submit("req-1", input.clone()).await;
        assert_eq!(world.tick().await, TickOutcome::Failed { retryable: false });
        let turn = world.turn(&turn_id).await;
        assert_eq!(turn.status, TurnStatus::Failed);
        let error = turn.error.expect("error");
        assert!(
            error.contains(expected),
            "{input}: expected `{expected}` in {error}"
        );
        assert!(peer.calls().is_empty(), "no connection for rejected input");
    }
}

#[tokio::test]
async fn capabilities_declare_the_honest_adapter_contract() {
    // AC-F3-3: the adapter names its own state version, delivers events live, and claims a
    // recovery boundary only when resume_from_checkpoint was asked for.
    let peer = Arc::new(ScriptedPeer::new());
    let conservative = adapter(config(), &peer);
    let capabilities = conservative.capabilities();
    assert_eq!(capabilities.state_version, "acp-adapter/1");
    assert!(capabilities.event_delivery);
    assert!(!capabilities.recovery_boundary);
    assert_eq!(HarnessAdapter::harness_type(&*conservative), "acp");
    assert!(HarnessAdapter::external_tools(&*conservative));

    let resuming = adapter(config().with_resume_from_checkpoint(true), &peer);
    assert!(resuming.capabilities().recovery_boundary);
    assert_eq!(resuming.capabilities().state_version, "acp-adapter/1");
}

#[tokio::test]
async fn a_failed_initialize_is_a_failed_turn_with_the_reason() {
    // AC-F3-6: an agent that rejects the handshake fails the turn with its reason; no session is
    // asked for and nothing is prompted.
    let peer = Arc::new(ScriptedPeer::new());
    peer.fail_initialize("initialize rejected");
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Failed { retryable: false });
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert!(error.contains("initialize rejected"), "{error}");
    assert_eq!(peer.prompt_count(), 0);
    assert!(!peer
        .calls()
        .iter()
        .any(|call| matches!(call, Call::NewSession { .. })));
}

#[tokio::test]
async fn fifty_text_chunks_are_previewed_but_one_message_is_committed() {
    // AC-F5-1: every streaming chunk reaches the host sink, while the journal and the turn
    // output carry one merged message.
    let peer = Arc::new(ScriptedPeer::new());
    let mut steps: Vec<PromptStep> = (0..50).map(|_| PromptStep::text("c")).collect();
    steps.push(PromptStep::finish());
    peer.push_prompt(steps);
    let world = World::new(adapter(config(), &peer)).await;

    let previews: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::new(Default::default());
    let sink_frames = Arc::clone(&previews);
    world
        .runtime
        .set_event_sink(Arc::new(move |frame: &serde_json::Value| {
            sink_frames
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(frame.clone());
        }));

    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let frames = previews
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(frames.len(), 50);
    for frame in &frames {
        assert_eq!(frame["type"], "acp/update");
        assert_eq!(frame["data"]["sessionUpdate"], "agent_message_chunk");
    }

    assert_eq!(
        world.acp_event_types().await,
        vec!["acp/prompt.dispatch", "acp/prompt.completed", "acp/message"]
    );
    let merged = json!([{ "type": "text", "text": "c".repeat(50) }]);
    let events = world.acp_events().await;
    let message = events
        .iter()
        .find(|event| event.event_type == "acp/message")
        .expect("message");
    assert_eq!(message.data["role"], "agent");
    assert_eq!(message.data["content"], merged);
    assert_eq!(world.turn(&turn_id).await.output["message"], merged);
}

#[tokio::test]
async fn every_committed_event_uses_the_acp_namespace() {
    // AC-F5-3: everything this adapter commits lives under `acp/` and never borrows a reserved
    // runtime namespace.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::Update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc1",
            "title": "Run a command",
            "kind": "execute"
        })),
        PromptStep::Update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc1",
            "status": "completed"
        })),
        PromptStep::Update(json!({ "sessionUpdate": "usage_update", "used": 1, "size": 10 })),
        PromptStep::text("ok"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(config(), &peer)).await;
    world.submit("req-1", json!({ "text": "go" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let reserved = ["session.", "thread.", "run.", "step.", "turn.", "signal."];
    let acp_events = world.acp_events().await;
    assert_eq!(acp_events.len(), 6);
    for event in &acp_events {
        assert!(event.event_type.starts_with("acp/"), "{}", event.event_type);
        assert!(
            !reserved
                .iter()
                .any(|prefix| event.event_type.starts_with(prefix)),
            "{}",
            event.event_type
        );
    }
    let all = world.events().await;
    assert!(
        all.len() > acp_events.len(),
        "the runtime's own events share the log"
    );
    assert_eq!(
        all.iter()
            .filter(|event| event.event_type.starts_with("acp/"))
            .count(),
        acp_events.len()
    );
}

#[tokio::test]
async fn a_prompt_without_usage_has_no_usage_field_and_no_usage_event() {
    // AC-F8-2: no usage from the agent means no usage event and no usage field in the output.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::text("hi"), PromptStep::finish()]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let turn = world.turn(&turn_id).await;
    assert!(turn.output.get("usage").is_none(), "{}", turn.output);
    assert_eq!(
        world.acp_event_types().await,
        vec!["acp/prompt.dispatch", "acp/prompt.completed", "acp/message"]
    );
    let completed = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/prompt.completed")
        .expect("completed");
    assert!(
        completed.data["usage"].is_null(),
        "no reported usage is committed as no value, never as a made-up object: {}",
        completed.data
    );
}

#[tokio::test]
async fn the_last_usage_update_is_the_only_usage_event_when_the_prompt_reports_none() {
    // AC-F8-3: without a prompt result usage, the last `usage_update` is committed once, as-is.
    let peer = Arc::new(ScriptedPeer::new());
    let first = json!({ "sessionUpdate": "usage_update", "used": 5, "size": 100 });
    let last = json!({ "sessionUpdate": "usage_update", "used": 9, "size": 100 });
    peer.push_prompt(vec![
        PromptStep::Update(first),
        PromptStep::Update(last.clone()),
        PromptStep::text("done"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "go" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let events = world.acp_events().await;
    let usage_events: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "acp/usage")
        .collect();
    assert_eq!(usage_events.len(), 1);
    assert_eq!(usage_events[0].data, last);
    assert_eq!(
        world.acp_event_types().await,
        vec![
            "acp/prompt.dispatch",
            "acp/usage",
            "acp/prompt.completed",
            "acp/message"
        ]
    );
    assert!(world.turn(&turn_id).await.output.get("usage").is_none());
}

#[tokio::test]
async fn a_multi_turn_conversation_creates_once_then_loads_twice() {
    // F9: with resume enabled, the first turn creates the session and every later turn reattaches
    // to the same one instead of starting over.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    for _ in 0..3 {
        peer.push_prompt(vec![PromptStep::text("ok"), PromptStep::finish()]);
    }
    let world = World::new(adapter(config().with_resume_from_checkpoint(true), &peer)).await;
    for (index, request_id) in ["req-1", "req-2", "req-3"].into_iter().enumerate() {
        let turn_id = world
            .submit(request_id, json!({ "text": format!("turn {index}") }))
            .await;
        assert_eq!(world.tick().await, TickOutcome::Settled);
        let turn = world.turn(&turn_id).await;
        assert_eq!(turn.status, TurnStatus::Succeeded);
        assert_eq!(turn.output["sessionId"], "ses-1");
    }

    let calls = peer.calls();
    let created = calls
        .iter()
        .filter(|call| matches!(call, Call::NewSession { .. }))
        .count();
    let loaded: Vec<String> = calls
        .iter()
        .filter_map(|call| match call {
            Call::LoadSession { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(created, 1);
    assert_eq!(loaded, vec!["ses-1".to_string(), "ses-1".to_string()]);
    assert_eq!(peer.prompt_count(), 3);
}

#[tokio::test]
async fn a_prompt_string_is_accepted_as_one_text_block() {
    // AC-F2: `{ "prompt": "..." }` is shorthand for a single text block.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "prompt": "hello" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);

    let blocks = peer
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::Prompt { blocks, .. } => Some(blocks),
            _ => None,
        })
        .expect("prompt");
    assert_eq!(blocks, vec![json!({ "type": "text", "text": "hello" })]);
}

#[tokio::test]
async fn a_max_tokens_stop_reason_still_succeeds() {
    // F2: only `refusal` fails and `cancelled` cancels; every other stop reason succeeds.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::text("cut off"),
        PromptStep::finish_with("max_tokens"),
    ]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["stopReason"], "max_tokens");
}

#[tokio::test]
async fn a_normal_run_never_forks_or_rewinds() {
    // AC-F9-5: the adapter never navigates the agent's session history on its own.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config().with_resume_from_checkpoint(true), &peer)).await;
    world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let calls = peer.calls();
    assert!(calls
        .iter()
        .all(|call| !matches!(call, Call::Fork { .. } | Call::Rewind { .. })));
}

#[tokio::test]
async fn a_session_with_an_unregistered_harness_fails_without_panicking() {
    // AC-F11-1: a binding naming a harness nobody registered fails the turn with a clear reason
    // instead of panicking or quietly using another adapter.
    let peer = Arc::new(ScriptedPeer::new());
    let binding = ThreadBinding::new("acp:nobody", "acp/1", "acp-adapter/1").expect("binding");
    let world = World::with_binding(
        adapter(config(), &peer),
        Arc::new(TxnBackend::in_memory()),
        binding,
    )
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Failed { retryable: false });
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert!(
        error.contains("no adapter is registered for harness `acp:nobody`"),
        "{error}"
    );
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn the_default_harness_name_acp_can_be_registered() {
    // AC-F11-2: a host may register the adapter under the plain `acp` harness name.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let binding = ThreadBinding::new("acp", "acp/1", "acp-adapter/1").expect("binding");
    let world = World::with_registration(
        adapter(config(), &peer),
        Arc::new(TxnBackend::in_memory()),
        "acp",
        binding,
    )
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(peer.prompt_count(), 1);
}
