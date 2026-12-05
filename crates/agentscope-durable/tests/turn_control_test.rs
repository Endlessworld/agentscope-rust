//! Turn control regressions: cancellation outranks pause/resume, and a resumed turn
//! must not enter `Waiting` without a real wake witness (F-01/F-02).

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
async fn pausing_a_cancelling_turn_is_a_conflict() {
    let (backend, session, thread) = fixture().await;
    let (turn_id, _lease) = active_turn(
        &backend,
        &session,
        &thread,
        "req-1",
        json!({ "text": "go" }),
    )
    .await;

    session.cancel(&turn_id, "cancel-1").await.expect("cancel");
    let turn = backend.turn(&thread, &turn_id).await.expect("turn");
    assert_eq!(turn.status, TurnStatus::Cancelling);

    let error = session
        .runtime()
        .pause(session.thread(), &turn_id, "pause-1")
        .await
        .expect_err("cancel must outrank pause");
    assert_eq!(error.code(), ErrorCode::Conflict);

    let turn = backend.turn(&thread, &turn_id).await.expect("turn");
    assert_eq!(turn.status, TurnStatus::Cancelling);
    assert!(turn.cancellation_requested);
}

#[tokio::test]
async fn a_cancelling_turn_cannot_be_resumed() {
    let (backend, session, thread) = fixture().await;
    let (turn_id, lease) = active_turn(
        &backend,
        &session,
        &thread,
        "req-1",
        json!({ "text": "go" }),
    )
    .await;

    session.cancel(&turn_id, "cancel-1").await.expect("cancel");
    backend
        .release(&lease, Duration::ZERO)
        .await
        .expect("release");

    let error = session
        .resume(&turn_id, "resume-1")
        .await
        .expect_err("a cancelling turn is not paused");
    assert_eq!(error.code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn resuming_with_a_pending_tool_stays_running() {
    let (backend, session, thread) = fixture().await;
    let (turn_id, lease) = active_turn(
        &backend,
        &session,
        &thread,
        "req-1",
        json!({ "text": "go" }),
    )
    .await;

    // A dispatched tool with no `waiting` condition: the turn is not waiting on anything
    // the commit path would accept, so resume must keep it Running.
    let mut commit = Commit::new("c1", 0, TurnStatus::Running);
    commit.tools.push(
        ToolCall::new("call-1", "local", "echo", json!({ "text": "hi" })).expect("tool call"),
    );
    backend.commit(&lease, commit).await.expect("commit");

    let paused = session
        .runtime()
        .pause(session.thread(), &turn_id, "pause-1")
        .await
        .expect("pause");
    assert_eq!(paused.status, TurnStatus::Pausing);
    backend
        .release(&lease, Duration::ZERO)
        .await
        .expect("release");

    let paused = backend.turn(&thread, &turn_id).await.expect("turn");
    assert_eq!(paused.status, TurnStatus::Paused);

    let resumed = session.resume(&turn_id, "resume-1").await.expect("resume");
    assert_eq!(
        resumed.status,
        TurnStatus::Running,
        "a pending tool alone is not a wake witness"
    );
}
