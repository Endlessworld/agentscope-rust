//! L1 interactions: the agent asks, the durable turn waits, a signal answers.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agentscope_durable::types::{Signal, TurnStatus};
use agentscope_durable::{DurableRuntime, TickOutcome};
use agentscope_durable_adapter_acp::scripted::{Call, PromptStep, ScriptedPeer};
use agentscope_durable_adapter_acp::{AcpPeer, PermissionPolicy};
use common::{adapter, adapter_with_factory, config, QueueFactory, World};
use serde_json::{json, Value};

fn allow_options() -> Vec<Value> {
    vec![
        json!({ "optionId": "allow-1", "name": "Allow once", "kind": "allow_once" }),
        json!({ "optionId": "deny-1", "name": "Reject once", "kind": "reject_once" }),
    ]
}

async fn signal(world: &World, turn_id: &str, id: &str, key: &str, value: Value) {
    world
        .runtime
        .signal(
            &world.thread,
            turn_id,
            Signal::new(id, key, value).expect("signal"),
        )
        .await
        .expect("signal");
}

#[tokio::test]
async fn ask_parks_the_turn_until_the_signal_answers_the_permission_request() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::text("done"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::Ask),
        &peer,
    ))
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;

    assert_eq!(world.tick().await, TickOutcome::Waiting);

    let waiting = world.turn(&turn_id).await;
    assert_eq!(waiting.status, TurnStatus::Waiting);
    let key = format!("acp:interaction:{turn_id}:permission:tc-1");
    assert_eq!(waiting.waiting.expect("waiting").key, key);

    let events = world.acp_events().await;
    let types: Vec<&str> = events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect();
    assert_eq!(
        types,
        vec!["acp/prompt.dispatch", "acp/interaction.requested"]
    );
    assert_eq!(events[1].data["kind"], "permission");
    assert_eq!(events[1].data["toolCallId"], "tc-1");
    assert_eq!(events[1].data["options"], json!(allow_options()));
    assert!(events[1].data["deadline"].as_i64().is_some());
    assert!(
        peer.responses().is_empty(),
        "nothing is answered while the turn waits"
    );

    signal(
        &world,
        &turn_id,
        "sig-1",
        &key,
        json!({ "outcome": "selected", "optionId": "allow-1" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    let settled = world.turn(&turn_id).await;
    assert_eq!(settled.status, TurnStatus::Succeeded);
    assert_eq!(
        settled.output["message"],
        json!([{ "type": "text", "text": "done" }])
    );
    assert_eq!(
        peer.prompt_count(),
        1,
        "the parked prompt is answered, not re-sent"
    );
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
        )]
    );
    assert_eq!(
        peer.calls()
            .iter()
            .filter(|call| matches!(call, Call::Initialize(_)))
            .count(),
        1,
        "the parked prompt keeps its peer"
    );

    assert_eq!(
        world.acp_event_types().await,
        vec![
            "acp/prompt.dispatch",
            "acp/interaction.requested",
            "acp/permission.resolved",
            "acp/prompt.completed",
            "acp/message"
        ]
    );
    // The durable turn records that the signal was spent answering this interaction.
    assert!(
        world.events().await.iter().any(|event| {
            event.event_type == "signal.applied" && event.data["signalId"] == "sig-1"
        }),
        "the answer was consumed"
    );
    let resolved = world.acp_events().await.remove(2);
    assert_eq!(resolved.data["policy"], "ask");
    assert_eq!(resolved.data["kind"], "permission");
    assert_eq!(resolved.data["toolCallId"], "tc-1");
    assert_eq!(
        resolved.data["response"],
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
    );
}

#[tokio::test]
async fn a_cancelled_answer_denies_the_permission_and_still_ends_the_turn() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::text("denied"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::Ask),
        &peer,
    ))
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);
    let key = format!("acp:interaction:{turn_id}:permission:tc-1");

    signal(
        &world,
        &turn_id,
        "sig-1",
        &key,
        json!({ "outcome": "cancelled" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "cancelled" } })
        )]
    );
}

#[tokio::test]
async fn a_malformed_answer_keeps_the_turn_waiting_instead_of_spending_it() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::text("done"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::Ask),
        &peer,
    ))
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);
    let key = format!("acp:interaction:{turn_id}:permission:tc-1");

    signal(
        &world,
        &turn_id,
        "sig-1",
        &key,
        json!({ "outcome": "maybe" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);

    let still_waiting = world.turn(&turn_id).await;
    assert_eq!(still_waiting.status, TurnStatus::Waiting);
    assert_eq!(still_waiting.waiting.expect("waiting").key, key);
    let types = world.acp_event_types().await;
    assert_eq!(
        types,
        vec![
            "acp/prompt.dispatch",
            "acp/interaction.requested",
            "acp/interaction.invalid"
        ]
    );
    let invalid = world.acp_events().await.remove(2);
    assert_eq!(invalid.data["key"], key.as_str());
    assert!(invalid.data["reason"]
        .as_str()
        .expect("reason")
        .contains("maybe"));
    assert!(peer.responses().is_empty());
    let applied = |events: Vec<agentscope_durable::types::PublicEvent>| -> Vec<String> {
        events
            .into_iter()
            .filter(|event| event.event_type == "signal.applied")
            .map(|event| {
                event.data["signalId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    };
    assert_eq!(
        applied(world.events().await),
        vec!["sig-1".to_string()],
        "the malformed answer was spent, not kept for the next tick"
    );

    signal(
        &world,
        &turn_id,
        "sig-2",
        &key,
        json!({ "outcome": "selected", "optionId": "deny-1" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "selected", "optionId": "deny-1" } })
        )]
    );
    assert_eq!(
        applied(world.events().await),
        vec!["sig-1".to_string(), "sig-2".to_string()]
    );
}

#[tokio::test]
async fn ask_parks_an_elicitation_and_accepts_the_form_answer() {
    let peer = Arc::new(ScriptedPeer::new());
    let schema = json!({
        "type": "object",
        "properties": { "answer": { "type": "string" } }
    });
    peer.push_prompt(vec![
        PromptStep::Elicitation {
            schema: schema.clone(),
        },
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::Ask),
        &peer,
    ))
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "ask me" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);

    let key = format!("acp:interaction:{turn_id}:elicitation:req-1");
    assert_eq!(
        world.turn(&turn_id).await.waiting.expect("waiting").key,
        key
    );
    let requested = world
        .acp_events()
        .await
        .into_iter()
        .find(|event| event.event_type == "acp/interaction.requested")
        .expect("requested");
    assert_eq!(requested.data["kind"], "elicitation");
    assert_eq!(requested.data["options"]["requestedSchema"], schema);

    signal(
        &world,
        &turn_id,
        "sig-1",
        &key,
        json!({ "action": "accept", "content": { "answer": "42" } }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "action": "accept", "content": { "answer": "42" } })
        )]
    );
}

#[tokio::test]
async fn auto_allow_answers_with_the_first_allow_option_without_waiting() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::text("ok"),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::AutoAllow),
        &peer,
    ))
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);

    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
        )]
    );
    assert_eq!(
        world.acp_event_types().await,
        vec![
            "acp/prompt.dispatch",
            "acp/permission.resolved",
            "acp/prompt.completed",
            "acp/message"
        ]
    );
    assert_eq!(world.acp_events().await[1].data["policy"], "auto_allow");
}

#[tokio::test]
async fn auto_deny_picks_the_reject_option_and_cancels_when_none_is_offered() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::permission(
            "tc-2",
            vec![json!({ "optionId": "only-allow", "name": "Allow", "kind": "allow_once" })],
        ),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::AutoDeny),
        &peer,
    ))
    .await;
    let turn_id = world
        .submit("req-1", json!({ "text": "run two tools" }))
        .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);

    assert_eq!(
        peer.responses(),
        vec![
            (
                "req-1".to_string(),
                json!({ "outcome": { "outcome": "selected", "optionId": "deny-1" } })
            ),
            (
                "req-2".to_string(),
                json!({ "outcome": { "outcome": "cancelled" } })
            )
        ]
    );
    let resolved: Vec<Value> = world
        .acp_events()
        .await
        .into_iter()
        .filter(|event| event.event_type == "acp/permission.resolved")
        .map(|event| event.data)
        .collect();
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0]["policy"], "auto_deny");
    assert_eq!(
        resolved[1]["response"],
        json!({ "outcome": { "outcome": "cancelled" } })
    );
}

#[tokio::test]
async fn auto_policies_answer_an_elicitation_with_decline_or_cancel() {
    for (policy, expected) in [
        (PermissionPolicy::AutoAllow, json!({ "action": "decline" })),
        (PermissionPolicy::AutoDeny, json!({ "action": "cancel" })),
    ] {
        let peer = Arc::new(ScriptedPeer::new());
        peer.push_prompt(vec![
            PromptStep::Elicitation {
                schema: json!({ "type": "object" }),
            },
            PromptStep::finish(),
        ]);
        let world = World::new(adapter(config().with_permission(policy), &peer)).await;
        world.submit("req-1", json!({ "text": "ask" })).await;
        assert_eq!(world.tick().await, TickOutcome::Settled);
        assert_eq!(peer.responses(), vec![("req-1".to_string(), expected)]);
    }
}

#[tokio::test]
async fn a_signal_for_another_key_is_consumed_and_the_turn_keeps_waiting() {
    // AC-F6 (stray signal): a signal for a key nobody waits on is consumed and reported, and the
    // parked interaction stays exactly as it was.
    //
    // The interact timeout is zero so the durable scheduler re-claims the waiting turn at once:
    // `ready_at` otherwise schedules an unsatisfied wait at its deadline.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::text("done"),
        PromptStep::finish(),
    ]);
    let config = config()
        .with_permission(PermissionPolicy::Ask)
        .with_interact_timeout(Duration::ZERO);
    let world = World::new(adapter(config, &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);
    let parked = world.turn(&turn_id).await;
    let key = format!("acp:interaction:{turn_id}:permission:tc-1");
    let waiting = parked.waiting.expect("waiting");
    assert_eq!(waiting.key, key);

    signal(&world, &turn_id, "sig-wrong", "another:key", json!("x")).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);

    let still = world.turn(&turn_id).await;
    assert_eq!(still.status, TurnStatus::Waiting);
    let after = still.waiting.expect("still waiting");
    assert_eq!(after.key, key);
    assert_eq!(
        after.deadline, waiting.deadline,
        "re-parking keeps the same interaction deadline"
    );
    let invalid: Vec<Value> = world
        .acp_events()
        .await
        .into_iter()
        .filter(|event| event.event_type == "acp/interaction.invalid")
        .map(|event| event.data)
        .collect();
    assert_eq!(invalid.len(), 1);
    assert_eq!(invalid[0]["key"], key.as_str());
    assert_eq!(invalid[0]["signalId"], "sig-wrong");
    let reason = invalid[0]["reason"].as_str().expect("reason");
    assert!(
        reason.contains("does not match the pending interaction"),
        "{reason}"
    );
    assert!(reason.contains("another:key"), "{reason}");
    assert!(
        world.events().await.iter().any(|event| {
            event.event_type == "signal.applied" && event.data["signalId"] == "sig-wrong"
        }),
        "the stray signal was consumed"
    );
    assert!(peer.responses().is_empty());

    signal(
        &world,
        &turn_id,
        "sig-2",
        &key,
        json!({ "outcome": "selected", "optionId": "allow-1" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&turn_id).await.status, TurnStatus::Succeeded);
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
        )]
    );
}

#[tokio::test]
async fn a_steer_signal_on_a_waiting_turn_fails_the_turn_and_is_not_consumed() {
    // D4: steering is not something an ACP prompt can accept; a steer signal fails the turn
    // loudly, and because the adapter refuses before consuming anything the signal is not
    // recorded as applied.
    //
    // As above, a zero interact timeout lets the scheduler re-claim the waiting turn at once.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::finish(),
    ]);
    let config = config()
        .with_permission(PermissionPolicy::Ask)
        .with_interact_timeout(Duration::ZERO);
    let world = World::new(adapter(config, &peer)).await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);

    signal(
        &world,
        &turn_id,
        "sig-steer",
        "input:steer",
        json!({ "text": "more" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Failed { retryable: false });

    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    assert_eq!(
        turn.error.expect("error"),
        "ACP prompts cannot be steered while in flight; submit a new turn instead"
    );
    assert!(peer.responses().is_empty());
    assert!(
        !world
            .events()
            .await
            .iter()
            .any(|event| event.event_type == "signal.applied"),
        "the refused steer signal is not consumed"
    );
    assert!(!world
        .acp_event_types()
        .await
        .iter()
        .any(|kind| kind == "acp/interaction.invalid"));
}

#[tokio::test]
async fn a_disconnected_peer_fails_a_waiting_turn_as_interaction_lost() {
    // F6: when the connection that owns the parked interaction is gone, answering it fails the
    // turn as a lost interaction instead of guessing or hanging.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::finish(),
    ]);
    let world = World::new(adapter(
        config().with_permission(PermissionPolicy::Ask),
        &peer,
    ))
    .await;
    let turn_id = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);
    let key = format!("acp:interaction:{turn_id}:permission:tc-1");

    peer.close().await.expect("close the parked peer");
    assert!(peer.is_closed());

    signal(
        &world,
        &turn_id,
        "sig-1",
        &key,
        json!({ "outcome": "selected", "optionId": "allow-1" }),
    )
    .await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    let turn = world.turn(&turn_id).await;
    assert_eq!(turn.status, TurnStatus::Failed);
    let error = turn.error.expect("error");
    assert!(
        error.contains("could not be answered"),
        "a lost connection is reported as an unanswered interaction: {error}"
    );
    assert!(peer.responses().is_empty());
    assert!(world
        .acp_event_types()
        .await
        .iter()
        .any(|kind| kind == "acp/interaction.lost"));
}

#[tokio::test]
async fn reaping_a_settled_parking_turn_closes_its_peer() {
    // A peer parked behind a turn that was ended by another host must be closed and never reused
    // for the next turn.
    let parked_peer = Arc::new(ScriptedPeer::new());
    parked_peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::finish(),
    ]);
    let next_peer = Arc::new(ScriptedPeer::new());
    next_peer.push_prompt(vec![PromptStep::finish()]);
    let factory = QueueFactory::new(vec![Arc::clone(&parked_peer), Arc::clone(&next_peer)]);
    let config = config().with_permission(PermissionPolicy::Ask);
    let world = World::new(adapter_with_factory(config, factory)).await;

    let parked_turn = world.submit("req-1", json!({ "text": "run a tool" })).await;
    assert_eq!(world.tick().await, TickOutcome::Waiting);

    let other_host = DurableRuntime::new(Arc::clone(&world.backend), "owner-b");
    other_host
        .cancel(&world.thread, &parked_turn, "cancel-1")
        .await
        .expect("cancel request");
    assert_eq!(world.tick().await, TickOutcome::Cancelled);
    assert_eq!(world.turn(&parked_turn).await.status, TurnStatus::Cancelled);

    let next_turn = world.submit("req-2", json!({ "text": "next" })).await;
    assert_eq!(world.tick().await, TickOutcome::Settled);
    assert_eq!(world.turn(&next_turn).await.status, TurnStatus::Succeeded);
    assert!(
        parked_peer.is_closed(),
        "the peer of the abandoned interaction was reaped"
    );
    assert_eq!(next_peer.prompt_count(), 1);
    assert_eq!(parked_peer.prompt_count(), 1);
}
