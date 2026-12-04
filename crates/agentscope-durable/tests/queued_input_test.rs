//! Queued-input controls: editing an unstarted turn's input, moving it to the active turn as a
//! steer, and cancelling every non-terminal turn of a session in one sweep (#4522).

use std::sync::Arc;
use std::time::Duration;

use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::*;
use agentscope_durable::{DurableRuntime, DurableSession, ErrorCode, SessionBackend};
use serde_json::{json, Value};

const TTL: Duration = Duration::from_secs(60);

fn binding() -> ThreadBinding {
    ThreadBinding::new("stub", "def-1", "state-1").expect("binding")
}

async fn fixture() -> (Arc<TxnBackend>, DurableSession, ThreadKey) {
    let backend = Arc::new(TxnBackend::in_memory());
    let key = SessionKey::new("ns", "s1").expect("session key");
    backend
        .create(SessionSpec {
            key: key.clone(),
            primary_binding: binding(),
            metadata: Value::Null,
        })
        .await
        .expect("create session");
    let thread = ThreadKey::new(key, "main").expect("thread key");
    let runtime = DurableRuntime::new(Arc::clone(&backend) as Arc<dyn SessionBackend>, "owner-a");
    (
        backend,
        DurableSession::new(runtime, thread.clone()),
        thread,
    )
}

/// Submits `input` and claims it, so the returned turn is the one a worker holds.
async fn active_turn(
    backend: &TxnBackend,
    session: &DurableSession,
    thread: &ThreadKey,
    request_id: &str,
    input: Value,
) -> (String, Lease) {
    let receipt = session.submit(request_id, input).await.expect("submit");
    let lease = backend
        .claim(thread, "writer-a", TTL)
        .await
        .expect("claim")
        .expect("a claimable turn");
    assert_eq!(lease.turn_id, receipt.turn_id);
    (receipt.turn_id, lease)
}

#[tokio::test]
async fn editing_a_queued_input_is_idempotent_and_checks_the_input_revision() {
    let (_backend, session, _thread) = fixture().await;
    let queued = session
        .submit("req-1", json!({ "text": "first" }))
        .await
        .expect("submit");

    let receipt = session
        .edit_queued_input("edit-1", &queued.turn_id, 0, json!({ "text": "second" }))
        .await
        .expect("edit");
    assert_eq!(receipt.operation, "EDITQUEUED");
    assert_eq!(
        receipt.source_turn_id.as_deref(),
        Some(queued.turn_id.as_str())
    );
    assert_eq!(receipt.input_revision, Some(1));

    // The same request id answers the first edit instead of applying a second one.
    let replay = session
        .edit_queued_input("edit-1", &queued.turn_id, 0, json!({ "text": "second" }))
        .await
        .expect("replay");
    assert_eq!(replay, receipt);

    // A stale revision is a conflict, not a silent overwrite.
    let stale = session
        .edit_queued_input("edit-2", &queued.turn_id, 0, json!({ "text": "third" }))
        .await
        .expect_err("stale revision");
    assert_eq!(stale.code(), ErrorCode::Conflict);

    // The edit really advanced the input revision: the next one must name revision 1.
    let next = session
        .edit_queued_input("edit-3", &queued.turn_id, 1, json!({ "text": "third" }))
        .await
        .expect("second edit at revision 1");
    assert_eq!(next.input_revision, Some(2));
}

#[tokio::test]
async fn a_started_turn_cannot_have_its_input_edited() {
    let (backend, session, thread) = fixture().await;
    let (turn_id, _lease) = active_turn(
        &backend,
        &session,
        &thread,
        "req-1",
        json!({ "text": "go" }),
    )
    .await;
    let started = session
        .edit_queued_input("edit-1", &turn_id, 0, json!({ "text": "late" }))
        .await
        .expect_err("started turn");
    assert_eq!(started.code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn converting_a_queued_input_moves_it_onto_the_active_turn() {
    let (backend, session, thread) = fixture().await;
    let (active_id, lease) = active_turn(
        &backend,
        &session,
        &thread,
        "req-1",
        json!({ "text": "go" }),
    )
    .await;
    let queued = session
        .submit("req-2", json!({ "text": "also cover resume" }))
        .await
        .expect("submit");

    let receipt = session
        .convert_queued_to_steer("convert-1", &queued.turn_id, &active_id, 0)
        .await
        .expect("convert");
    assert_eq!(
        receipt.source_turn_id.as_deref(),
        Some(queued.turn_id.as_str())
    );

    // The queued turn never runs: its input lives on as the active turn's steer.
    let source = session.turn(&queued.turn_id).await.expect("source turn");
    assert_eq!(source.status, TurnStatus::Converted);

    let frame = backend.frame(&lease).await.expect("frame");
    let steer = frame
        .signals
        .iter()
        .find(|signal| signal.key == "input:steer")
        .expect("steer signal");
    assert_eq!(steer.value, json!({ "text": "also cover resume" }));

    // Only the active turn absorbs input, and a turn cannot steer itself.
    let another = session
        .submit("req-3", json!({ "text": "third" }))
        .await
        .expect("submit");
    let not_active = session
        .convert_queued_to_steer("convert-2", &another.turn_id, &queued.turn_id, 0)
        .await
        .expect_err("target is not active");
    assert_eq!(not_active.code(), ErrorCode::Conflict);
    let itself = session
        .convert_queued_to_steer("convert-3", &another.turn_id, &another.turn_id, 0)
        .await
        .expect_err("source is the target");
    assert_eq!(itself.code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn cancelling_active_turns_stops_queued_and_running_turns_and_answers_a_replay() {
    let (backend, session, thread) = fixture().await;
    let (active_id, _lease) = active_turn(
        &backend,
        &session,
        &thread,
        "req-1",
        json!({ "text": "go" }),
    )
    .await;
    let queued = session
        .submit("req-2", json!({ "text": "next" }))
        .await
        .expect("submit");

    let done = session
        .cancel_active_turns("cancel-1", None)
        .await
        .expect("cancel");
    assert_eq!(done.targets.len(), 2);
    let ids: Vec<&str> = done.targets.iter().map(|t| t.turn_id.as_str()).collect();
    assert!(ids.contains(&active_id.as_str()), "{ids:?}");
    assert!(ids.contains(&queued.turn_id.as_str()), "{ids:?}");

    // A replay answers the first sweep: the turns it stopped are terminal by then.
    let replay = session
        .cancel_active_turns("cancel-1", None)
        .await
        .expect("replay");
    assert_eq!(replay, done);

    // A queued turn is terminal (`Cancelled`), so nothing is left to run.
    let queued_view = session.turn(&queued.turn_id).await.expect("turn");
    assert_eq!(queued_view.status, TurnStatus::Cancelled);
}
