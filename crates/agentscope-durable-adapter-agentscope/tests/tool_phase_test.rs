//! Recoverable tool phases: state CAS with the phase decision, signal waits, operation results
//! only applied once, and the result written only when the phase completes.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::message::ToolUseBlock;
use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::*;
use agentscope_durable::{ErrorCode, Result, SessionBackend, ToolBinding};
use agentscope_durable_adapter_agentscope::{
    Decision, DurableTool, StateDefinition, ToolPhaseContext, ToolPhaseRunner,
};
use serde_json::{json, Map, Value};

async fn running() -> (Arc<TxnBackend>, ThreadKey, Lease) {
    let backend = Arc::new(TxnBackend::in_memory());
    let key = SessionKey::new("ns", "s1").expect("session key");
    backend
        .create(SessionSpec {
            key: key.clone(),
            primary_binding: ThreadBinding::new("harness-a", "def-1", "state-1").expect("binding"),
            metadata: Value::Null,
        })
        .await
        .expect("create session");
    let thread = ThreadKey::new(key, "main").expect("thread key");
    backend
        .submit(&thread, "req-1", json!({ "text": "go" }))
        .await
        .expect("submit");
    let lease = backend
        .claim(&thread, "owner-a", Duration::from_secs(60))
        .await
        .expect("claim")
        .expect("a claimable turn");
    (backend, thread, lease)
}

fn parameters() -> Map<String, Value> {
    json!({
        "type": "object",
        "properties": { "value": { "type": "integer" } },
        "required": ["value"]
    })
    .as_object()
    .cloned()
    .expect("schema")
}

/// Declares the parent tool call the phase record belongs to, as the host does before a call
/// becomes a recoverable phase.
async fn seed_call(backend: &TxnBackend, lease: &Lease, value: i64) {
    let frame = backend.frame(lease).await.expect("frame");
    let mut commit = Commit::new("parent-call", frame.turn.revision, TurnStatus::Running);
    commit.tools = vec![
        ToolCall::new("call-1", "local", "job", json!({ "value": value })).expect("tool call"),
    ];
    backend
        .commit(lease, commit)
        .await
        .expect("parent call intent");
}

fn call(value: i64) -> ToolUseBlock {
    let input = json!({ "value": value })
        .as_object()
        .cloned()
        .expect("object input");
    ToolUseBlock::new("call-1", "job", input)
}

async fn snapshot(
    backend: &TxnBackend,
    thread: &ThreadKey,
    names: &[&str],
) -> BTreeMap<String, Option<ThreadStateStored>> {
    let mut states = BTreeMap::new();
    for name in names {
        let stored = backend
            .application_state(thread, name)
            .await
            .expect("application state");
        states.insert((*name).to_string(), stored);
    }
    states
}

/// An awaiting phase writes its state with the decision and commits no result until it resumes.
#[tokio::test]
async fn a_phase_waits_for_its_signal_and_writes_state_with_the_decision() {
    let (backend, thread, lease) = running().await;
    let receipt_state = StateDefinition::new("receipt", "1", json!("new")).expect("state");
    let phases = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&phases);
    let handler_state = receipt_state.clone();
    let handler = Arc::new(move |ctx: &mut ToolPhaseContext| -> Result<Decision> {
        seen.lock().expect("phases").push(ctx.phase.clone());
        if ctx.phase == "start" {
            let old = ctx.state(&handler_state)?;
            ctx.write(&handler_state, old.revision, json!("waiting"))?;
            return Decision::await_signal(
                "verify",
                json!("R42"),
                "x.receipt.R42",
                ctx.now + 120_000,
            );
        }
        assert_eq!(ctx.checkpoint, json!("R42"));
        let signal = ctx.signal.as_ref().expect("signal");
        assert_eq!(signal.id, "callback");
        assert!(!ctx.timed_out);
        let old = ctx.state(&handler_state)?;
        ctx.write(&handler_state, old.revision, json!("verified"))?;
        Ok(Decision::complete("verified R42"))
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");

    seed_call(&backend, &lease, 7).await;
    let states = BTreeMap::new();
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("start phase");
    let turn = backend
        .turn(&thread, &lease.turn_id)
        .await
        .expect("turn view");
    assert_eq!(turn.status, TurnStatus::Waiting);
    let graph = backend
        .task_graph(&thread, &lease.turn_id)
        .await
        .expect("task graph");
    let tool_view = graph
        .tools
        .iter()
        .find(|tool| tool.call_id == "call-1")
        .expect("call in graph");
    assert_eq!(tool_view.phase.as_deref(), Some("verify"));
    let waiting = tool_view.waiting.as_ref().expect("waiting condition");
    assert_eq!(waiting["key"], json!("x.receipt.R42"));
    let stored = backend
        .application_state(&thread, "receipt")
        .await
        .expect("state")
        .expect("written");
    assert_eq!(stored.revision, 1);
    assert_eq!(stored.value, json!("waiting"));
    assert_eq!(phases.lock().expect("phases").len(), 1);

    backend
        .signal(
            &thread,
            &lease.turn_id,
            Signal::new("callback", "x.receipt.R42", json!(true)).expect("signal"),
        )
        .await
        .expect("signal");
    let lease = backend
        .claim(&thread, "owner-b", Duration::from_secs(60))
        .await
        .expect("claim")
        .expect("the signalled phase is due");
    let states = snapshot(&backend, &thread, &["receipt"]).await;
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("verify phase");
    let frame = backend.frame(&lease).await.expect("frame");
    assert_eq!(frame.turn.status, TurnStatus::Running);
    assert!(frame.signals.is_empty(), "the signal was consumed");
    let record = frame.tool_phases.get("call-1").expect("phase record");
    let result = record
        .result
        .as_ref()
        .expect("a completed phase writes a result");
    assert_eq!(result["type"], json!("tool_response"));
    assert_eq!(result["error"], json!(false));
    assert_eq!(result["content"][0]["text"], json!("verified R42"));
    assert!(record.waiting.is_none());
    assert!(record.execution_id.is_none());
    let stored = backend
        .application_state(&thread, "receipt")
        .await
        .expect("state")
        .expect("written");
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.value, json!("verified"));
    assert_eq!(phases.lock().expect("phases").len(), 2);
}

/// An expiration resumes the phase with `timedOut` and no signal.
#[tokio::test]
async fn an_await_times_out_when_the_deadline_passes_without_a_signal() {
    let (backend, thread, lease) = running().await;
    let timed_out = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&timed_out);
    let handler = Arc::new(move |ctx: &mut ToolPhaseContext| -> Result<Decision> {
        if ctx.phase == "start" {
            return Decision::await_signal("verify", Value::Null, "x.receipt", ctx.now);
        }
        assert!(ctx.signal.is_none());
        *seen.lock().expect("timed_out") = Some(ctx.timed_out);
        Ok(Decision::complete("late"))
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let states = BTreeMap::new();
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(1), &states)
        .await
        .expect("start phase");
    let turn = backend
        .turn(&thread, &lease.turn_id)
        .await
        .expect("turn view");
    assert_eq!(turn.status, TurnStatus::Waiting);
    let lease = backend
        .claim(&thread, "owner-b", Duration::from_secs(60))
        .await
        .expect("claim")
        .expect("an expired wait is due");
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(1), &states)
        .await
        .expect("verify phase");
    assert_eq!(*timed_out.lock().expect("timed_out"), Some(true));
    let frame = backend.frame(&lease).await.expect("frame");
    let record = frame.tool_phases.get("call-1").expect("phase record");
    assert!(record.result.is_some());
}

/// An operation result is applied into the next phase decision, and only a `Complete` decision
/// writes the phase result.
#[tokio::test]
async fn a_phase_operation_is_applied_before_the_phase_continues() {
    let (backend, thread, lease) = running().await;
    backend.prepare_run(&lease, "run-1").await.expect("run");
    let billing = ToolBinding::new("billing", "a".repeat(64));
    let executions = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&executions);
    let handler = Arc::new(move |ctx: &mut ToolPhaseContext| -> Result<Decision> {
        seen.lock().expect("executions").push(ctx.execution.clone());
        match ctx.phase.as_str() {
            "start" => Decision::call(
                "awaiting",
                json!({ "step": 1 }),
                "pay",
                "pay",
                json!({ "amount": 5 }),
            ),
            "awaiting" => Decision::next("settle", json!({ "step": 2 })),
            _ => Ok(Decision::complete("paid")),
        }
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let tool = tool.with_operation("pay", billing).expect("operation");
    let states = BTreeMap::new();

    seed_call(&backend, &lease, 7).await;
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("start phase");
    let turn = backend
        .turn(&thread, &lease.turn_id)
        .await
        .expect("turn view");
    assert_eq!(turn.status, TurnStatus::Waiting);
    let graph = backend
        .task_graph(&thread, &lease.turn_id)
        .await
        .expect("task graph");
    let parent = graph
        .tools
        .iter()
        .find(|tool| tool.call_id == "call-1")
        .expect("parent call in graph");
    assert_eq!(parent.phase.as_deref(), Some("awaiting"));
    let child = graph
        .tools
        .iter()
        .find(|tool| tool.parent_call_id.as_deref() == Some("call-1"))
        .expect("child operation intent");
    assert!(child.call_id.starts_with("phase-op:"));
    assert_eq!(child.name.as_deref(), Some("pay"));
    let execution_id = child.execution_id.clone().expect("phase execution intent");
    let operation = backend
        .execution(&thread, &execution_id)
        .await
        .expect("child operation");
    assert_eq!(operation.request.call.executor, "billing");
    assert_eq!(operation.request.call.name, "pay");
    let digest = "a".repeat(64);
    assert_eq!(
        operation.request.call.binding.as_deref(),
        Some(digest.as_str())
    );
    assert!(operation.result.is_none());

    let lease = backend
        .claim(&thread, "owner-b", Duration::from_secs(60))
        .await
        .expect("claim")
        .expect("the waiting phase is due");
    backend
        .begin_dispatch(&lease, &execution_id)
        .await
        .expect("dispatch operation");
    backend
        .accept_result(
            &thread,
            &execution_id,
            ExecutionResult::succeeded(json!({ "paid": true })),
        )
        .await
        .expect("operation result");
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("continue phase");
    let frame = backend.frame(&lease).await.expect("frame");
    assert_eq!(frame.turn.status, TurnStatus::Running);
    let record = frame.tool_phases.get("call-1").expect("phase record");
    assert_eq!(record.phase, "settle");
    assert_eq!(record.checkpoint, json!({ "step": 2 }));
    assert!(
        record.result.is_none(),
        "a continued phase still writes no result"
    );
    assert!(record.execution_id.is_none());
    let child = frame
        .tools
        .iter()
        .find(|tool| tool.request.execution_id == execution_id)
        .expect("child operation intent");
    assert!(child.applied, "the operation result was applied");

    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("complete phase");
    let frame = backend.frame(&lease).await.expect("frame");
    let record = frame.tool_phases.get("call-1").expect("phase record");
    let result = record.result.as_ref().expect("completed phase result");
    assert_eq!(result["error"], json!(false));
    assert_eq!(result["content"][0]["text"], json!("paid"));
    let seen = executions.lock().expect("executions");
    assert_eq!(seen.len(), 3);
    assert!(seen[0].is_none());
    let applied = seen[1]
        .as_ref()
        .expect("operation result in the next phase");
    assert_eq!(applied.state, ExecutionState::Succeeded);
    assert!(seen[2].is_none());
}

/// An `Await` may only park on an application signal key.
#[tokio::test]
async fn an_await_only_accepts_an_application_signal_key() {
    let error = Decision::await_signal("verify", Value::Null, "continue", 0)
        .expect_err("an internal key is not an application signal");
    assert_eq!(error.code(), ErrorCode::Invalid);

    let (backend, _thread, lease) = running().await;
    let handler = Arc::new(|_ctx: &mut ToolPhaseContext| -> Result<Decision> {
        Ok(Decision::Await {
            phase: "verify".to_string(),
            checkpoint: Value::Null,
            waiting: WaitCondition {
                key: "continue".to_string(),
                deadline: 0,
            },
        })
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let error = ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(1), &BTreeMap::new())
        .await
        .expect_err("an internal key is rejected before the commit");
    assert_eq!(error.code(), ErrorCode::Invalid);
}

/// Invalid arguments fail the phase without invoking the handler.
#[tokio::test]
async fn invalid_arguments_fail_the_phase_without_calling_the_handler() {
    let (backend, _thread, lease) = running().await;
    let called = Arc::new(Mutex::new(false));
    let seen = Arc::clone(&called);
    let handler = Arc::new(move |_ctx: &mut ToolPhaseContext| -> Result<Decision> {
        *seen.lock().expect("called") = true;
        Ok(Decision::complete("ok"))
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let input = json!({}).as_object().cloned().expect("empty object input");
    let call = ToolUseBlock::new("call-1", "job", input);
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call, &BTreeMap::new())
        .await
        .expect("failed phase completes");
    assert!(!*called.lock().expect("called"));
    let frame = backend.frame(&lease).await.expect("frame");
    let record = frame.tool_phases.get("call-1").expect("phase record");
    let result = record.result.as_ref().expect("failure response");
    assert_eq!(result["error"], json!(true));
    let content = result["content"][0]["text"].as_str().expect("failure text");
    assert!(!content.is_empty());
}

/// A state written under another definition version is refused when read.
#[tokio::test]
async fn a_state_definition_version_change_is_incompatible() {
    let (backend, thread, lease) = running().await;
    let write = StateWrite {
        name: "receipt".to_string(),
        version: "2".to_string(),
        expected_revision: 0,
        value: json!("verified"),
    };
    let frame = backend.frame(&lease).await.expect("frame");
    let mut commit = Commit::new("seed-state", frame.turn.revision, TurnStatus::Running);
    commit.phase_changes = Some(PhaseChanges {
        tools: BTreeMap::new(),
        state: vec![write],
    });
    backend.commit(&lease, commit).await.expect("seed state");
    let states = snapshot(&backend, &thread, &["receipt"]).await;

    let definition = StateDefinition::new("receipt", "1", json!("new")).expect("state");
    let handler = Arc::new(move |ctx: &mut ToolPhaseContext| -> Result<Decision> {
        ctx.state(&definition)?;
        Ok(Decision::complete("ok"))
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let error = ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(1), &states)
        .await
        .expect_err("changed state definition");
    assert_eq!(error.code(), ErrorCode::Incompatible);
}

/// An `UNKNOWN` operation result is a business outcome handed to the handler, not a reason to
/// wait forever: the handler decides how the phase finishes.
#[tokio::test]
async fn an_unknown_operation_result_is_handed_to_the_handler_and_completes_the_phase() {
    let (backend, thread, lease) = running().await;
    backend.prepare_run(&lease, "run-1").await.expect("run");
    let billing = ToolBinding::new("billing", "a".repeat(64));
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&outcomes);
    let handler = Arc::new(move |ctx: &mut ToolPhaseContext| -> Result<Decision> {
        seen.lock().expect("outcomes").push(ctx.execution.clone());
        match ctx.phase.as_str() {
            "start" => Decision::call(
                "awaiting",
                json!({ "step": 1 }),
                "pay",
                "pay",
                json!({ "amount": 5 }),
            ),
            "awaiting" => {
                let execution = ctx.execution.as_ref().expect("operation result");
                assert_eq!(execution.state, ExecutionState::Unknown);
                assert_eq!(execution.error.as_deref(), Some("payment outcome lost"));
                Ok(Decision::fail("payment outcome unknown"))
            }
            _ => Ok(Decision::complete("unexpected")),
        }
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let tool = tool.with_operation("pay", billing).expect("operation");
    let states = BTreeMap::new();

    seed_call(&backend, &lease, 7).await;
    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("start phase");
    let graph = backend
        .task_graph(&thread, &lease.turn_id)
        .await
        .expect("task graph");
    let child = graph
        .tools
        .iter()
        .find(|tool| tool.parent_call_id.as_deref() == Some("call-1"))
        .expect("child operation intent");
    let execution_id = child.execution_id.clone().expect("phase execution intent");

    let lease = backend
        .claim(&thread, "owner-b", Duration::from_secs(60))
        .await
        .expect("claim")
        .expect("the waiting phase is due");
    backend
        .begin_dispatch(&lease, &execution_id)
        .await
        .expect("dispatch operation");
    backend
        .accept_result(
            &thread,
            &execution_id,
            ExecutionResult::unknown("payment outcome lost"),
        )
        .await
        .expect("unknown result");

    ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(7), &states)
        .await
        .expect("unknown result handed to the handler");
    let frame = backend.frame(&lease).await.expect("frame");
    let record = frame.tool_phases.get("call-1").expect("phase record");
    let result = record.result.as_ref().expect("completed phase result");
    assert_eq!(result["error"], json!(true));
    assert_eq!(
        result["content"][0]["text"],
        json!("payment outcome unknown")
    );
    assert!(record.waiting.is_none());
    assert!(record.execution_id.is_none());
    let child = frame
        .tools
        .iter()
        .find(|tool| tool.request.execution_id == execution_id)
        .expect("child operation intent");
    assert!(child.applied, "the unknown operation was applied once");
    let seen = outcomes.lock().expect("outcomes");
    assert_eq!(seen.len(), 2);
    assert!(seen[0].is_none());
    assert_eq!(
        seen[1].as_ref().expect("operation result").state,
        ExecutionState::Unknown
    );
}

/// Gives the waiting turn its writer back: a commit that parks a turn as `Waiting` releases its
/// lease, so a host that re-advances a recorded wait needs the turn owned again for the frame read.
fn restore_ownership(backend: &TxnBackend, lease: &Lease) {
    use agentscope_durable::store::{RecordStore, Txn};
    let scope = lease.thread.session.storage_key();
    backend
        .store()
        .transaction(&scope, &mut |txn: &mut dyn Txn| -> Result<()> {
            let expires_at = txn.now() + 60_000;
            for part in txn.keys("turn:", None, 16)? {
                let Some(mut turn) = txn.get(&part)? else {
                    continue;
                };
                if turn.get("turn_id").and_then(Value::as_str) != Some(lease.turn_id.as_str()) {
                    continue;
                }
                turn["owner"] = json!(lease.owner.as_str());
                turn["expires_at"] = json!(expires_at);
                txn.put(&part, Some(turn))?;
            }
            Ok(())
        })
        .expect("restore ownership");
}

/// A wait the frame already carries is not restated by another advance: repeated ticks must not
/// advance the revision forever.
#[tokio::test]
async fn an_already_recorded_wait_is_not_restated_on_another_advance() {
    let (backend, thread, lease) = running().await;
    let calls = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&calls);
    let handler = Arc::new(move |ctx: &mut ToolPhaseContext| -> Result<Decision> {
        *seen.lock().expect("calls") += 1;
        if ctx.phase == "start" {
            return Decision::await_signal("verify", Value::Null, "x.receipt", 0);
        }
        Ok(Decision::complete("late"))
    });
    let tool = DurableTool::define("job", "1", parameters(), handler).expect("tool");
    let states = BTreeMap::new();
    let first = ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(1), &states)
        .await
        .expect("start phase")
        .expect("a waiting commit is written");
    let turn = backend
        .turn(&thread, &lease.turn_id)
        .await
        .expect("turn view");
    assert_eq!(turn.status, TurnStatus::Waiting);
    assert_eq!(
        turn.waiting.as_ref().map(|waiting| waiting.key.as_str()),
        Some("x.receipt")
    );

    restore_ownership(&backend, &lease);
    let second = ToolPhaseRunner::advance(&*backend, &lease, &tool, &call(1), &states)
        .await
        .expect("repeat advance");
    assert!(
        second.is_none(),
        "an already recorded wait writes no commit"
    );
    let turn = backend
        .turn(&thread, &lease.turn_id)
        .await
        .expect("turn view");
    assert_eq!(turn.revision, first.revision);
    assert_eq!(*calls.lock().expect("calls"), 1, "the handler ran once");
}
