//! The await deadline is anchored when the wait starts.
//!
//! Java commit `bbc292a7a` (#4508): a state poll must not be able to postpone the deadline of
//! `await(...)`, otherwise a busy or blocked backend keeps a waiter alive forever. The fix there
//! was to move the deadline off the polling path; here the property is pinned directly — a wait
//! over a turn that never ends must return after roughly one `timeout`, no matter how many polls
//! fit inside it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::{SessionKey, SessionSpec, ThreadBinding, ThreadKey};
use agentscope_durable::{DurableRuntime, DurableSession, SessionBackend};
use serde_json::{json, Value};

#[tokio::test]
async fn polling_does_not_push_the_await_deadline_backwards() {
    let backend = Arc::new(TxnBackend::in_memory());
    let key = SessionKey::new("ns", "s1").expect("session key");
    backend
        .create(SessionSpec {
            key: key.clone(),
            primary_binding: ThreadBinding::new("stub", "def-1", "state-1").expect("binding"),
            metadata: Value::Null,
        })
        .await
        .expect("create session");
    let thread = ThreadKey::new(key, "main").expect("thread key");
    // Submitted but never ticked: nothing can make this turn terminal during the wait, so the
    // only way the wait can end is its deadline.
    let receipt = backend
        .submit(&thread, "req-1", json!({ "text": "go" }))
        .await
        .expect("submit turn");
    let runtime = Arc::new(DurableRuntime::new(backend.clone(), "owner-a"));
    let handle = DurableSession::shared(runtime, thread).turn_handle(&receipt.turn_id);

    let timeout = Duration::from_millis(200);
    // Twenty polls fit inside one deadline: a deadline restarted by each poll would never expire.
    let poll_interval = Duration::from_millis(10);
    let started = Instant::now();
    let error = handle
        .wait_until_terminal(timeout, poll_interval)
        .await
        .expect_err("a turn that is never ticked cannot end");
    let elapsed = started.elapsed();

    assert!(
        elapsed >= timeout,
        "returned before the deadline: {elapsed:?}"
    );
    assert!(
        elapsed < timeout + Duration::from_millis(400),
        "the deadline slid forward across polls: {elapsed:?}"
    );
    assert!(
        error
            .to_string()
            .contains("did not reach a terminal status"),
        "unexpected error: {error}"
    );
}
