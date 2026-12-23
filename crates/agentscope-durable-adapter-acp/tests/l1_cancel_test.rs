//! L1 cancellation: another host asks, the heartbeat delivers, the turn settles cancelled.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agentscope_durable::types::TurnStatus;
use agentscope_durable::{DurableRuntime, TickOutcome};
use agentscope_durable_adapter_acp::scripted::{PromptStep, ScriptedPeer};
use common::{adapter, config, wait_until, World};
use serde_json::json;

/// The host that asks for the cancel. It is another owner, so it never takes the lease away
/// from the host that is still driving the prompt.
fn other_host(world: &World) -> DurableRuntime {
    DurableRuntime::new(Arc::clone(&world.backend), "owner-b")
}

#[tokio::test]
async fn a_host_cancel_reaches_the_agent_and_settles_the_turn_cancelled() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::text("working"),
        PromptStep::AwaitCancel,
        PromptStep::text("stopped"),
        PromptStep::finish(),
    ]);
    let config = config()
        .with_heartbeat_interval(Duration::from_secs(1))
        .with_cancel_grace(Duration::from_secs(5));
    let world = World::new(adapter(config, &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    let host = other_host(&world);

    let (ticked, cancel_request) = tokio::join!(async { world.tick().await }, async {
        wait_until("the prompt to be dispatched", || peer.prompt_count() >= 1).await;
        host.cancel(&world.thread, &turn_id, "cancel-1").await
    });
    cancel_request.expect("cancel request");
    assert_eq!(ticked, TickOutcome::Cancelled);

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Cancelled);
    assert!(turn.cancellation_requested);
    assert_eq!(peer.cancel_count(), 1, "the cancel was sent once");
    assert_eq!(
        peer.prompt_count(),
        1,
        "a cancelled prompt is never re-sent"
    );
    let completed = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/prompt.completed")
        .expect("completed");
    assert_eq!(completed.data["cancelledByHost"], true);
    assert_eq!(completed.data["stopReason"], "end_turn");
}

#[tokio::test]
async fn an_agent_that_ignores_the_cancel_is_dropped_after_the_grace_and_the_turn_settles_cancelled(
) {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::Hang]);
    let config = config()
        .with_heartbeat_interval(Duration::from_secs(1))
        .with_cancel_grace(Duration::from_millis(200));
    let world = World::new(adapter(config, &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;
    let host = other_host(&world);

    let (ticked, cancel_request) = tokio::join!(async { world.tick().await }, async {
        wait_until("the prompt to be dispatched", || peer.prompt_count() >= 1).await;
        host.cancel(&world.thread, &turn_id, "cancel-1").await
    });
    cancel_request.expect("cancel request");
    assert_eq!(
        ticked,
        TickOutcome::Settled,
        "an abandoned prompt hands the turn to the next tick"
    );
    assert!(peer.is_closed(), "the peer is dropped after the grace");
    assert_eq!(peer.cancel_count(), 1);
    let abandoned = world.turn(&turn_id).await;
    assert!(
        !abandoned.status.terminal(),
        "the abandoned cancel is still the runtime's to settle: {:?}",
        abandoned.status
    );

    assert_eq!(world.tick().await, TickOutcome::Cancelled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Cancelled);
}
