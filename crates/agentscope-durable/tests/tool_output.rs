//! A tool's accepted output is read back in byte pages.

use std::time::Duration;

use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::{
    Commit, ExecutionResult, Lease, SessionKey, SessionSpec, ThreadBinding, ThreadKey, ToolCall,
    TurnStatus,
};
use agentscope_durable::{ErrorCode, SessionBackend};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::json;

const OUTPUT: &str = "the tool wrote this text, twice: the tool wrote this text";

/// One thread with a dispatched execution whose result has been accepted.
async fn settled(result: ExecutionResult) -> (TxnBackend, ThreadKey, String, String) {
    let backend = TxnBackend::in_memory();
    let session = SessionKey::new("ns", "s1").expect("session key");
    backend
        .create(SessionSpec {
            key: session.clone(),
            primary_binding: ThreadBinding::new("harness", "def-1", "state-1").expect("binding"),
            metadata: json!({}),
        })
        .await
        .expect("create");
    let thread = ThreadKey::new(session, "main").expect("thread key");
    backend
        .submit(&thread, "req-1", json!({}))
        .await
        .expect("submit");
    let lease: Lease = backend
        .claim(&thread, "owner", Duration::from_secs(30))
        .await
        .expect("claim")
        .expect("a claimable turn");
    backend.prepare_run(&lease, "req-1").await.expect("run");
    let turn_id = lease.turn_id.clone();
    let call = ToolCall::new("call-1", "local", "shell", json!({})).expect("call");
    let execution_id = call.execution_id(&turn_id);
    let revision = backend.frame(&lease).await.expect("frame").turn.revision;
    let mut commit = Commit::new("intent", revision, TurnStatus::Running);
    commit.tools = vec![call];
    backend.commit(&lease, commit).await.expect("commit");
    backend
        .begin_dispatch(&lease, &execution_id)
        .await
        .expect("dispatch");
    backend
        .accept_result(&thread, &execution_id, result)
        .await
        .expect("result");
    (backend, thread, turn_id, execution_id)
}

fn text(value: &str) -> ExecutionResult {
    ExecutionResult::succeeded(json!(value))
}

#[tokio::test]
async fn pages_in_order_reproduce_the_output() {
    let (backend, thread, turn_id, execution_id) = settled(text(OUTPUT)).await;
    let mut assembled = Vec::new();
    let mut offset = 0;
    loop {
        let page = backend
            .tool_output(&thread, &turn_id, &execution_id, offset, 16)
            .await
            .expect("page");
        assert_eq!(page.offset, offset);
        assert_eq!(page.size, OUTPUT.len() as u64);
        assert_eq!(page.gap, None);
        assert!(
            page.next_offset > offset,
            "a page advances or the read ends"
        );
        assembled.extend(STANDARD.decode(&page.data).expect("base64"));
        offset = page.next_offset;
        if page.terminal {
            break;
        }
    }
    assert_eq!(assembled, OUTPUT.as_bytes());
    assert_eq!(offset, OUTPUT.len() as u64);
}

#[tokio::test]
async fn the_page_at_the_end_is_empty_and_terminal() {
    let (backend, thread, turn_id, execution_id) = settled(text(OUTPUT)).await;
    let size = OUTPUT.len() as u64;
    let page = backend
        .tool_output(&thread, &turn_id, &execution_id, size, 16)
        .await
        .expect("page");
    assert_eq!(page.offset, size);
    assert_eq!(page.next_offset, size);
    assert_eq!(page.size, size);
    assert!(page.data.is_empty());
    assert!(page.terminal);
}

#[tokio::test]
async fn an_offset_past_the_end_is_refused() {
    let (backend, thread, turn_id, execution_id) = settled(text(OUTPUT)).await;
    let error = backend
        .tool_output(
            &thread,
            &turn_id,
            &execution_id,
            OUTPUT.len() as u64 + 1,
            16,
        )
        .await
        .expect_err("a skipped page is not the end of the stream");
    assert_eq!(error.code(), ErrorCode::Invalid);
}

#[tokio::test]
async fn one_page_never_exceeds_the_backend_cap() {
    let long = "x".repeat(70_000);
    let (backend, thread, turn_id, execution_id) = settled(text(&long)).await;
    let page = backend
        .tool_output(&thread, &turn_id, &execution_id, 0, usize::MAX)
        .await
        .expect("page");
    assert_eq!(page.next_offset, 64 * 1024);
    assert_eq!(page.size, 70_000);
    assert!(!page.terminal);
}

#[tokio::test]
async fn a_json_result_is_served_as_its_json_text() {
    let (backend, thread, turn_id, execution_id) =
        settled(ExecutionResult::succeeded(json!({"a": 1}))).await;
    let page = backend
        .tool_output(&thread, &turn_id, &execution_id, 0, 1024)
        .await
        .expect("page");
    assert_eq!(
        STANDARD.decode(&page.data).expect("base64"),
        b"{\"a\":1}".to_vec()
    );
    assert!(page.terminal);
}

#[tokio::test]
async fn a_page_serializes_as_the_contract_page() {
    let (backend, thread, turn_id, execution_id) = settled(text(OUTPUT)).await;
    let page = backend
        .tool_output(&thread, &turn_id, &execution_id, 0, 16)
        .await
        .expect("page");
    let wire = serde_json::to_value(&page).expect("json");
    agentscope_durable::protocol::validate("outputPage", &wire).expect("outputPage");
    agentscope_durable::protocol::validate(
        "backend_toolOutputResponse",
        &json!({ "version": "durable.v1", "result": wire }),
    )
    .expect("backend_toolOutputResponse");
    agentscope_durable::protocol::validate(
        "toolOutputView",
        &json!({
            "nextOffset": page.next_offset,
            "sealed": page.terminal,
            "hasGaps": page.gap.is_some(),
        }),
    )
    .expect("toolOutputView");
}

#[tokio::test]
async fn an_unknown_execution_is_not_found() {
    let (backend, thread, turn_id, _) = settled(text(OUTPUT)).await;
    let error = backend
        .tool_output(&thread, &turn_id, "main:nope", 0, 16)
        .await
        .expect_err("no record, no page");
    assert_eq!(error.code(), ErrorCode::NotFound);
}

#[tokio::test]
async fn the_turn_must_own_the_execution() {
    let (backend, thread, _, execution_id) = settled(text(OUTPUT)).await;
    let error = backend
        .tool_output(&thread, "another-turn", &execution_id, 0, 16)
        .await
        .expect_err("an execution belongs to one turn");
    assert_eq!(error.code(), ErrorCode::NotFound);
}

#[tokio::test]
async fn an_execution_without_a_result_has_no_output_yet() {
    let (backend, thread, turn_id, execution_id) = settled(text(OUTPUT)).await;
    // A second execution with an intent but no accepted result: the stream is open at zero.
    let call = ToolCall::new("call-2", "local", "shell", json!({})).expect("call");
    let second = call.execution_id(&turn_id);
    let lease = backend
        .claim(&thread, "owner", Duration::from_secs(30))
        .await
        .expect("claim")
        .expect("a claimable turn");
    let revision = backend.frame(&lease).await.expect("frame").turn.revision;
    let mut commit = Commit::new("intent-2", revision, TurnStatus::Running);
    commit.tools = vec![call];
    backend.commit(&lease, commit).await.expect("commit");
    let page = backend
        .tool_output(&thread, &turn_id, &second, 0, 16)
        .await
        .expect("an open stream answers an empty page");
    assert_eq!((page.offset, page.next_offset, page.size), (0, 0, 0));
    assert!(!page.terminal);
    let _ = execution_id;
}
