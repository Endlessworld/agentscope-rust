//! L1 recovery: what a checkpoint left behind by a previous host means.

mod common;

use std::sync::Arc;

use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::{ThreadBinding, TurnStatus};
use agentscope_durable::{HarnessAdapter, TickOutcome};
use agentscope_durable_adapter_acp::config::PromptReplay;
use agentscope_durable_adapter_acp::scripted::{Call, PromptStep, ScriptedPeer};
use common::{adapter, config, World};
use serde_json::json;

#[tokio::test]
async fn a_prompt_left_in_flight_is_refused_and_never_resent() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "prompting",
            "promptKey": format!("{turn_id}:0"),
            "seq": 1
        }))
        .await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert!(
        error.contains("ACP prompt outcome unknown after host crash"),
        "{error}"
    );
    assert!(error.contains(&format!("promptKey={turn_id}:0")), "{error}");
    assert_eq!(
        peer.prompt_count(),
        0,
        "the prompt must never be sent twice"
    );
    assert!(
        peer.calls().is_empty(),
        "a refusal needs no connection at all"
    );
    assert_eq!(world.acp_event_types().await, vec!["acp/recovery.refused"]);
    assert_eq!(world.acp_events().await[0].data["error"], error.as_str());
}

#[tokio::test]
async fn safe_replay_resends_an_idempotent_prompt_on_the_checkpointed_session() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::text("again"), PromptStep::finish()]);
    let config = config()
        .with_prompt_replay(PromptReplay::Safe)
        .with_resume_from_checkpoint(true);
    let world = World::new(adapter(config, &peer)).await;
    let turn_id = world
        .submit("req-1", json!({ "text": "hi", "idempotent": true }))
        .await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "prompting",
            "promptKey": format!("{turn_id}:0"),
            "seq": 2
        }))
        .await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["sessionId"], "ses-old");
    assert_eq!(
        turn.output["message"],
        json!([{ "type": "text", "text": "again" }])
    );
    let calls = peer.calls();
    assert!(calls.iter().any(|call| matches!(
        call,
        Call::LoadSession { session_id, .. } if session_id == "ses-old"
    )));
    assert!(calls
        .iter()
        .all(|call| !matches!(call, Call::NewSession { .. })));
    assert_eq!(peer.prompt_count(), 1);
    // The replayed prompt carries a fresh retry key, so it can never be mistaken for the prompt
    // whose outcome was unknown.
    let retry_key = format!("{turn_id}:0#retry1");
    let dispatched = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/prompt.dispatch")
        .expect("dispatch");
    assert_eq!(dispatched.data["promptKey"], retry_key.as_str());
    let sent_key = calls.iter().find_map(|call| match call {
        Call::Prompt { meta, .. } => Some(meta["durable"]["promptKey"].clone()),
        _ => None,
    });
    assert_eq!(sent_key, Some(serde_json::json!(retry_key)));
}

#[tokio::test]
async fn safe_replay_still_refuses_an_input_that_is_not_declared_idempotent() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let config = config().with_prompt_replay(PromptReplay::Safe);
    let world = World::new(adapter(config, &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "prompting",
            "promptKey": format!("{turn_id}:0"),
            "seq": 1
        }))
        .await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    assert!(turn.error.expect("error").contains("outcome unknown"));
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn an_interaction_left_open_by_a_dead_connection_is_refused_not_guessed() {
    let peer = Arc::new(ScriptedPeer::new());
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    let key = format!("acp:interaction:{turn_id}:permission:tc-1");
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "interacting",
            "pending": {
                "requestId": "req-1",
                "key": key,
                "kind": "permission",
                "toolCallId": "tc-1",
                "deadline": 9_000_000_000_000i64
            },
            "seq": 3
        }))
        .await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert!(
        error.contains("ACP interaction cannot be answered after the connection was lost"),
        "{error}"
    );
    assert!(error.contains(&key), "{error}");
    assert!(
        peer.calls().is_empty(),
        "no guess is ever sent to the agent"
    );
    assert_eq!(
        world.acp_event_types().await,
        vec!["acp/interaction.lost", "acp/recovery.refused"]
    );
    let events = world.acp_events().await;
    assert_eq!(events[0].data["key"], key.as_str());
    assert_eq!(events[1].data["promptKey"], serde_json::Value::Null);
}

#[tokio::test]
async fn a_checkpoint_from_another_profile_is_refused() {
    let peer = Arc::new(ScriptedPeer::new());
    let world = World::new(adapter(config(), &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "other-agent",
            "sessionId": "ses-old",
            "phase": "ready",
            "seq": 1
        }))
        .await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert_eq!(
        error,
        "ACP checkpoint belongs to agent 'other-agent' but this adapter is 'agent-1'"
    );
    assert!(peer.calls().is_empty());
    assert_eq!(world.acp_event_types().await, vec!["acp/recovery.refused"]);
    assert_eq!(world.acp_events().await[0].data["reason"], error.as_str());
}

#[tokio::test]
async fn a_ready_checkpoint_reattaches_and_a_refused_turn_leaves_the_thread_usable() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let config = config().with_resume_from_checkpoint(true);
    let world = World::new(adapter(config, &peer)).await;

    // A crashed host left a live session but no prompt in flight: the next turn reattaches.
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "ready",
            "seq": 4
        }))
        .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert!(!peer
        .calls()
        .iter()
        .any(|call| matches!(call, Call::NewSession { .. })));
    assert!(peer.calls().iter().any(|call| matches!(
        call,
        Call::Prompt { session_id, .. } if session_id == "ses-old"
    )));
}

#[tokio::test]
async fn an_agent_drift_resets_the_checkpoint_so_the_next_turn_starts_clean() {
    // F4: a checkpoint frozen under another agent identity is refused, and the refusal also resets
    // the stored checkpoint so the following turn opens a fresh session.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config().with_resume_from_checkpoint(true), &peer)).await;

    let first = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "other-agent",
            "sessionId": "ses-old",
            "phase": "ready",
            "seq": 1
        }))
        .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    let refused = world.turn(&first).await;
    assert_eq!(refused.status, TurnStatus::Failed);
    assert_eq!(
        refused.error.expect("error"),
        "ACP checkpoint belongs to agent 'other-agent' but this adapter is 'agent-1'"
    );
    assert_eq!(world.acp_event_types().await, vec!["acp/recovery.refused"]);
    assert_eq!(peer.prompt_count(), 0);

    let second = world.submit("req-2", json!({ "text": "again" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&second).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["sessionId"], "ses-1");
    let calls = peer.calls();
    assert!(calls
        .iter()
        .any(|call| matches!(call, Call::NewSession { .. })));
    assert!(calls.iter().all(|call| !matches!(
        call,
        Call::LoadSession { session_id, .. } if session_id == "ses-old"
    )));
    assert!(calls.iter().all(|call| !matches!(
        call,
        Call::Prompt { session_id, .. } if session_id == "ses-old"
    )));
}

#[tokio::test]
async fn a_refused_prompting_checkpoint_leaves_the_next_turn_working() {
    // AC-F4-5: after a refusal the thread is usable again; the next turn opens a new session and
    // records the replacement.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-new");
    peer.push_prompt(vec![PromptStep::finish()]);
    let world = World::new(adapter(config(), &peer)).await;

    let first = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "prompting",
            "promptKey": format!("{first}:0"),
            "seq": 1
        }))
        .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&first).await.status, TurnStatus::Failed);
    assert_eq!(peer.prompt_count(), 0);

    let second = world.submit("req-2", json!({ "text": "again" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&second).await;
    assert_eq!(turn.status, TurnStatus::Succeeded);
    assert_eq!(turn.output["sessionId"], "ses-new");
    let replaced = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/session.replaced")
        .expect("session.replaced");
    assert_eq!(replaced.data["oldSessionId"], "ses-old");
    assert_eq!(replaced.data["newSessionId"], "ses-new");
    assert_eq!(
        replaced.data["reason"],
        "resume_from_checkpoint is disabled"
    );
    assert!(peer
        .calls()
        .iter()
        .any(|call| matches!(call, Call::NewSession { .. })));
}

#[tokio::test]
async fn a_resumed_session_that_cannot_be_loaded_fails_the_turn() {
    // AC-F9-4: a checkpoint naming a session the agent no longer knows fails the turn with the
    // agent's reason; nothing is prompted and no new session is silently created.
    let peer = Arc::new(ScriptedPeer::new());
    peer.fail_load_session("no such session");
    let config = config().with_resume_from_checkpoint(true);
    let world = World::new(adapter(config, &peer)).await;

    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    world
        .seed_checkpoint(json!({
            "v": 1,
            "agent": "agent-1",
            "sessionId": "ses-old",
            "phase": "ready",
            "seq": 2
        }))
        .await;
    assert_eq!(world.tick().await, TickOutcome::Failed { retryable: false });
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    assert!(turn.error.expect("error").contains("no such session"));
    let calls = peer.calls();
    assert!(calls.iter().any(|call| matches!(
        call,
        Call::LoadSession { session_id, .. } if session_id == "ses-old"
    )));
    assert!(calls
        .iter()
        .all(|call| !matches!(call, Call::NewSession { .. })));
    assert_eq!(peer.prompt_count(), 0);
}

#[tokio::test]
async fn a_binding_with_another_state_version_is_not_refused_by_the_durable_runtime() {
    // AC-F4-4 expects `tick` to answer INCOMPATIBLE and never connect the peer when the session
    // was created with `state_version = "acp-adapter/0"`. The durable runtime does not compare
    // `AdapterCapabilities::state_version` with the thread binding today (`CheckpointMetadata::
    // verify` is not on the claim path), so the adapter is still reached and the turn settles.
    // This test pins today's observation next to the adapter's own contract; once the runtime
    // gains the check, the expectation flips to `Err(ErrorCode::Incompatible)` with an empty
    // `peer.calls()`.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let adapter = adapter(config(), &peer);
    assert_eq!(adapter.capabilities().state_version, "acp-adapter/1");
    let binding = ThreadBinding::new("acp:agent-1", "acp/1", "acp-adapter/0").expect("binding");
    let world = World::with_binding(adapter, Arc::new(TxnBackend::in_memory()), binding).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(peer.prompt_count(), 1);
}
