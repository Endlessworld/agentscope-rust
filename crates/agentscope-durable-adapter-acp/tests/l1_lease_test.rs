//! L1 lease hygiene: the heartbeat renews the lease only while a prompt is running, and a fenced
//! lease stops the run instead of writing on an ownership the host no longer holds (AC-F12).

mod common;

use std::sync::Arc;
use std::time::Duration;

use agentscope_durable::types::TurnStatus;
use agentscope_durable::{ErrorCode, SessionBackend, TickOutcome};
use agentscope_durable_adapter_acp::scripted::{PromptStep, ScriptedPeer};
use common::{adapter, config, ProbeBackend, World};
use serde_json::json;

#[tokio::test]
async fn the_heartbeat_renews_the_lease_while_a_prompt_runs() {
    // AC-F12-1: a prompt that outlives the heartbeat interval renews its lease before it ends.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::Delay(Duration::from_millis(1200)),
        PromptStep::text("slow"),
        PromptStep::finish(),
    ]);
    let probe = ProbeBackend::new();
    let config = config().with_heartbeat_interval(Duration::from_secs(1));
    let world = World::with_backend(
        adapter(config, &peer),
        Arc::clone(&probe) as Arc<dyn SessionBackend>,
    )
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert!(
        probe.renew_count() >= 1,
        "a prompt longer than the heartbeat interval renewed its lease"
    );
}

#[tokio::test]
async fn a_fenced_renew_stops_the_turn_without_writing_again() {
    // AC-F12-2: when renew is refused as fenced, the adapter abandons the prompt instead of
    // committing an ending on a lease it no longer holds.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::Delay(Duration::from_millis(1200)),
        PromptStep::text("late"),
        PromptStep::finish(),
    ]);
    let probe = ProbeBackend::new();
    probe.fence_renew(true);
    let config = config().with_heartbeat_interval(Duration::from_secs(1));
    let world = World::with_backend(
        adapter(config, &peer),
        Arc::clone(&probe) as Arc<dyn SessionBackend>,
    )
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "hi" })).await;

    let error = world
        .runtime
        .tick(&world.thread)
        .await
        .expect_err("a fenced renew aborts the tick");
    assert_eq!(error.code(), ErrorCode::Fenced, "{error}");
    let commits_at_fence = probe.commit_count();
    assert!(
        commits_at_fence >= 1,
        "the dispatch commit landed before the heartbeat"
    );
    assert!(peer.is_closed(), "the fenced run drops its peer");

    let turn = world.turn(&turn_id).await;
    assert!(
        !turn.status.terminal(),
        "a fenced run writes no ending: {:?}",
        turn.status
    );
    assert!(turn.error.is_none(), "{:?}", turn.error);

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        probe.commit_count(),
        commits_at_fence,
        "nothing is committed after the lease was lost"
    );
    assert_eq!(peer.prompt_count(), 1);
}

#[tokio::test]
async fn a_fenced_commit_stops_the_turn_before_the_prompt() {
    // AC-F12-2: a commit refused as fenced aborts the run; nothing is prompted afterwards.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let probe = ProbeBackend::new();
    probe.fence_commit(true);
    let world = World::with_backend(
        adapter(config(), &peer),
        Arc::clone(&probe) as Arc<dyn SessionBackend>,
    )
    .await;
    world.submit("req-1", json!({ "text": "hi" })).await;

    let error = world
        .runtime
        .tick(&world.thread)
        .await
        .expect_err("a fenced commit aborts the tick");
    assert_eq!(error.code(), ErrorCode::Fenced, "{error}");
    assert_eq!(
        peer.prompt_count(),
        0,
        "the prompt is never sent on a lost lease"
    );
    assert!(peer.is_closed());
}

#[tokio::test]
async fn a_finished_turn_stops_renewing_its_lease() {
    // AC-F12-4: heartbeats belong to the running invocation; once the tick settles nothing keeps
    // renewing the lease in the background.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::Delay(Duration::from_millis(1200)),
        PromptStep::finish(),
    ]);
    let probe = ProbeBackend::new();
    let config = config().with_heartbeat_interval(Duration::from_secs(1));
    let world = World::with_backend(
        adapter(config, &peer),
        Arc::clone(&probe) as Arc<dyn SessionBackend>,
    )
    .await;
    world.submit("req-1", json!({ "text": "hi" })).await;

    assert_eq!(world.tick().await, TickOutcome::Settled);
    let renews_after_settle = probe.renew_count();
    assert!(
        renews_after_settle >= 1,
        "the prompt outlived one heartbeat interval"
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        probe.renew_count(),
        renews_after_settle,
        "no background task renews after the tick settled"
    );
}
