//! The durable adapter driving a real `HarnessAgent` inside a tick.
//!
//! Every test here goes through `DurableRuntime::tick`, so the adapter is exercised exactly the
//! way a host drives it: the runtime claims the lease, the adapter runs one invocation under that
//! lease and settles the turn, and the runtime releases. Nothing hand-builds the recorder, the
//! execution host or the ending.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::journal::{JournalEvent, ThreadJournal};
use agentscope_core::message::ChatUsage;
use agentscope_core::message::JsonMap;
use agentscope_core::message::{
    ContentBlock, Msg, MsgRole, TextBlock, ToolResultBlock, ToolResultState, ToolUseBlock,
};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
use agentscope_core::state::AgentState;
use agentscope_core::tool::{FunctionTool, Tool, ToolExecutionContext, Toolkit};
use agentscope_durable::backend::TxnBackend;
use agentscope_durable::harness_adapter::settle_turn;
use agentscope_durable::types::*;
use agentscope_durable::{DurableRuntime, Result as DurableResult, SessionBackend, TickOutcome};
use agentscope_durable_adapter_agentscope::{
    AgentScopeHarnessAdapter, BackendThreadJournal, Dispatch, Evidence, EvidenceLookup,
    NativeToolRecovery, FINALIZATION_STARTED, STATE_VERSION,
};
use agentscope_harness::HarnessAgent;
use futures::stream::BoxStream;
use serde_json::{json, Value};

const HARNESS: &str = "durable-host";
const SESSION: &str = "adapter-session";
const TOOL: &str = "mark";
const LEASE: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A scripted model: it counts its calls and decides from the tool results it is shown.
struct ScriptedModel {
    calls: AtomicUsize,
    /// The text of every request it was shown, per call.
    seen: Mutex<Vec<Vec<String>>>,
    /// The tool-call ids to ask for, in order, before answering in text.
    script: Vec<&'static str>,
    /// The first call never answers, so the invocation stays in flight until control arrives.
    hold_first: bool,
    /// How many streams it opened.
    entered: AtomicUsize,
    /// The usage every response reports; zero by default.
    usage: ChatUsage,
}

impl ScriptedModel {
    fn new(script: &[&'static str]) -> Arc<Self> {
        Self::with_usage(script, ChatUsage::default())
    }

    /// A model that bills the given token counts, so the recorded facts can be checked.
    fn with_usage(script: &[&'static str], usage: ChatUsage) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            script: script.to_vec(),
            hold_first: false,
            entered: AtomicUsize::new(0),
            usage,
        })
    }

    /// A model whose first call hangs: only a control request can end that invocation.
    fn held() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            script: Vec::new(),
            hold_first: true,
            entered: AtomicUsize::new(0),
            usage: ChatUsage::default(),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Waits until a model call is in flight, so a control request really lands mid-invocation.
    async fn await_in_flight(&self) {
        for _ in 0..500 {
            if self.entered.load(Ordering::SeqCst) > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the model call never started");
    }

    /// Whether any request carried `text`.
    fn saw(&self, text: &str) -> bool {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .flatten()
            .any(|message| message.contains(text))
    }
}

impl Model for ScriptedModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        _tools: Vec<ToolSchema>,
        _options: GenerateOptions,
    ) -> BoxStream<'_, agentscope_core::error::Result<ChatResponse>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.fetch_add(1, Ordering::SeqCst);
        if self.hold_first && call == 0 {
            // An in-flight provider call that never yields: only the control the tick observes can
            // end the invocation, which is what a cancel and a pause have to interrupt.
            return Box::pin(futures::stream::pending());
        }
        self.seen
            .lock()
            .expect("seen")
            .push(messages.iter().map(seen_text).collect());
        let answered: Vec<String> = messages
            .iter()
            .flat_map(Msg::tool_result_blocks)
            .filter_map(|result| result.id.clone())
            .collect();
        let next = self
            .script
            .iter()
            .find(|id| !answered.iter().any(|seen| seen == *id));
        let response = match next {
            Some(id) => ChatResponse::builder()
                .content(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                    *id,
                    TOOL,
                    JsonMap::new(),
                ))])
                .usage(self.usage)
                .build(),
            None => ChatResponse::builder()
                .content(vec![ContentBlock::Text(TextBlock::new("done"))])
                .usage(self.usage)
                .build(),
        };
        Box::pin(futures::stream::once(async move { Ok(response) }))
    }

    fn model_name(&self) -> &str {
        "scripted"
    }
}

/// Everything a model reads in one message: plain text and the text of every tool result.
fn seen_text(message: &Msg) -> String {
    let mut text = message.text_content();
    for result in message.tool_result_blocks() {
        text.push_str(&result.text_content());
    }
    text
}

/// Why the model saw the replayed outcome of an unknown call: the synthetic result and the
/// acknowledgement of the unknown it carries.
fn assert_unknown_acknowledged(turn: &TurnView, call_id: &str, execution_suffix: &str) {
    assert_eq!(turn.status, TurnStatus::Succeeded, "{turn:?}");
    assert!(
        turn.error.is_none(),
        "an acknowledged unknown is not an error: {:?}",
        turn.error
    );
    let warnings = turn
        .output
        .get("metadata")
        .and_then(|metadata| metadata.get("agentscope_turn_warnings"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        warnings.iter().any(|warning| {
            warning.get("kind").and_then(Value::as_str) == Some("unknown_tool_outcome")
                && warning.get("callId").and_then(Value::as_str) == Some(call_id)
                && warning
                    .get("executionId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.ends_with(execution_suffix))
        }),
        "the ending names the acknowledged unknown call: {warnings:?}"
    );
}

/// A tool with no parameters whose result is the text `ok`.
fn mark_tool() -> Arc<dyn Tool> {
    Arc::new(FunctionTool::new(
        TOOL,
        "marks the call",
        json!({ "type": "object" }),
        Box::new(|_args: JsonMap, _ctx: ToolExecutionContext| Ok(ToolResultBlock::success("ok"))),
    ))
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "agentscope-durable-adapter-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// The factory the adapter calls once per tick, with the tool the agent's toolkit registers
/// chosen by the test.
fn factory_with_tool(
    model: Arc<dyn Model>,
    root: PathBuf,
    max_iters: i32,
    tool: Arc<dyn Tool>,
) -> impl Fn() -> Arc<HarnessAgent> + Send + Sync + 'static {
    move || {
        let toolkit = Toolkit::new();
        toolkit.register_tool(Arc::clone(&tool));
        Arc::new(
            HarnessAgent::builder()
                .name(HARNESS)
                .model(Arc::clone(&model))
                .session_id(SESSION)
                .user_id("alice")
                .max_iters(max_iters)
                .cwd(root.clone())
                .workspace(root.join("workspace"))
                .toolkit(toolkit)
                .disable_compaction()
                .disable_workspace_context()
                .disable_at_path_expansion()
                .disable_memory_hooks()
                .disable_memory_tools()
                .disable_web_tools()
                .disable_shell_tool()
                .disable_subagents()
                .disable_session_persistence()
                .build(),
        )
    }
}

struct Fixture {
    runtime: Arc<DurableRuntime>,
    backend: Arc<TxnBackend>,
    thread: ThreadKey,
    turn_id: String,
    model: Arc<ScriptedModel>,
}

async fn fixture(script: &[&'static str]) -> Fixture {
    fixture_with(script, 6).await
}

async fn fixture_with(script: &[&'static str], max_iters: i32) -> Fixture {
    fixture_of(ScriptedModel::new(script), max_iters).await
}

/// A fixture whose first model call never answers: the tick stays in flight until control.
async fn held_fixture() -> Fixture {
    fixture_of(ScriptedModel::held(), 6).await
}

async fn fixture_of(model: Arc<ScriptedModel>, max_iters: i32) -> Fixture {
    fixture_of_with(model, max_iters, mark_tool(), None).await
}

/// A fixture whose adapter configures native tool recovery and whose toolkit registers `tool`.
async fn fixture_of_with(
    model: Arc<ScriptedModel>,
    max_iters: i32,
    tool: Arc<dyn Tool>,
    recovery: Option<Arc<NativeToolRecovery>>,
) -> Fixture {
    let backend = Arc::new(TxnBackend::in_memory());
    let mut adapter = AgentScopeHarnessAdapter::new(factory_with_tool(
        Arc::clone(&model) as Arc<dyn Model>,
        scratch_dir("agent"),
        max_iters,
        tool,
    ));
    if let Some(recovery) = recovery {
        adapter = adapter.with_native_tool_recovery(recovery);
    }
    let runtime = Arc::new(
        DurableRuntime::new(Arc::clone(&backend) as Arc<dyn SessionBackend>, "runtime")
            .with_adapter(HARNESS, Arc::new(adapter))
            .with_lease_ttl(LEASE),
    );
    let key = SessionKey::new("ns", SESSION).expect("session key");
    runtime
        .ensure_session(SessionSpec {
            key: key.clone(),
            primary_binding: ThreadBinding::new(HARNESS, "def-1", STATE_VERSION).expect("binding"),
            metadata: Value::Null,
        })
        .await
        .expect("session");
    let thread = ThreadKey::new(key, "main").expect("thread key");
    let receipt = runtime
        .submit(&thread, "req-1", json!({ "text": "go" }))
        .await
        .expect("submit");
    Fixture {
        runtime,
        backend,
        thread,
        turn_id: receipt.turn_id,
        model,
    }
}

impl Fixture {
    async fn turn(&self) -> TurnView {
        self.backend
            .turn(&self.thread, &self.turn_id)
            .await
            .expect("turn")
    }

    async fn journal(&self) -> Vec<JournalEvent> {
        let state = self
            .backend
            .thread_state(&self.thread)
            .await
            .expect("state");
        if state.journal_position == 0 {
            return Vec::new();
        }
        self.backend
            .read_journal(&self.thread, 0, state.journal_position as usize)
            .await
            .expect("journal")
            .into_iter()
            .filter_map(|entry| serde_json::from_value::<JournalEvent>(entry).ok())
            .collect()
    }
}

fn reply_text(value: &Value) -> Option<String> {
    serde_json::from_value::<Msg>(value.clone())
        .ok()
        .map(|message| message.text_content())
}

// ---------------------------------------------------------------------------
// One tick, one unit of work
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_tick_makes_exactly_one_model_call() {
    // The model asks for a tool first, so finishing the turn would need a second call.
    let fixture = fixture(&["m1"]).await;

    let outcome = fixture.runtime.tick(&fixture.thread).await.expect("tick");

    assert_eq!(
        outcome,
        TickOutcome::Settled,
        "the tick ran its unit of work"
    );
    assert_eq!(
        fixture.model.calls(),
        1,
        "one tick is one model call, not a whole turn"
    );
    let turn = fixture.turn().await;
    assert_eq!(
        turn.status,
        TurnStatus::Running,
        "the turn still has work the next tick will do"
    );
    assert!(turn.error.is_none(), "a bounded tick records no error");
}

#[tokio::test]
async fn a_model_call_records_its_usage_and_stays_metadata_only() {
    let model = ScriptedModel::with_usage(
        &[],
        ChatUsage::builder()
            .input_tokens(3)
            .output_tokens(5)
            .build(),
    );
    let fixture = fixture_of(model, 6).await;
    fixture.runtime.tick(&fixture.thread).await.expect("tick");

    let calls = fixture
        .backend
        .model_calls(&fixture.thread, &fixture.turn_id, None, 10)
        .await
        .expect("model calls");
    assert_eq!(calls.items.len(), 1, "one call: {:?}", calls.items);
    let call = &calls.items[0];
    assert_eq!(call.model.as_deref(), Some("scripted"));
    assert_eq!(call.purpose.as_deref(), Some("REASONING"));
    assert_eq!(call.status, ModelStatus::Completed);
    assert_eq!(call.observation, ModelObservation::ModelCall);
    let usage = call.usage.as_ref().expect("the call's usage");
    assert_eq!(usage.input_tokens, Some(3));
    assert_eq!(usage.output_tokens, Some(5));
    assert!(call.usage_complete, "the completed call reported usage");
    assert_eq!(call.requests.len(), 1, "one observed provider attempt");
    assert_eq!(call.requests[0].provider, "scripted");
    assert_eq!(call.requests[0].attempt, 1);
    assert_eq!(
        call.requests[0]
            .usage
            .as_ref()
            .and_then(|usage| usage.output_tokens),
        Some(5)
    );

    // The fact is metadata: the request body is never copied into it, so it stays a few hundred
    // bytes instead of the conversation it carried.
    let json = serde_json::to_string(call).expect("serialize the call");
    assert!(!json.contains("messages"), "{json}");
    assert!(!json.contains("\"tools\""), "{json}");
    eprintln!("one model call stores {} bytes: {json}", json.len());
}

#[tokio::test]
async fn the_model_fact_holds_no_request_body_even_when_the_journal_does() {
    // The journal keeps the full request as `request/prepared` (the default `RecordingPolicy`),
    // while the durable fact stays metadata: the body is referenced by the call id, never copied.
    // With `without_request_payloads` the journal drops the body and the fact is unchanged —
    // `model_facts::from_batch` never reads `request/prepared`.
    let model = ScriptedModel::with_usage(
        &[],
        ChatUsage::builder()
            .input_tokens(2)
            .output_tokens(1)
            .build(),
    );
    let fixture = fixture_of(model, 6).await;
    fixture.runtime.tick(&fixture.thread).await.expect("tick");

    let events = fixture.journal().await;
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "request/prepared"),
        "the default policy still records the request in the journal"
    );
    let calls = fixture
        .backend
        .model_calls(&fixture.thread, &fixture.turn_id, None, 10)
        .await
        .expect("model calls");
    assert_eq!(calls.items.len(), 1);
    let call = &calls.items[0];
    let json = serde_json::to_string(call).expect("serialize the call");
    assert!(!json.contains("messages"), "{json}");
    assert!(!json.contains("\"tools\""), "{json}");
    assert!(!json.contains("requestPrepared"), "{json}");
    assert_eq!(
        call.usage.as_ref().and_then(|usage| usage.input_tokens),
        Some(2)
    );
}

#[tokio::test]
async fn a_borrowed_lease_lets_the_tick_write_the_journal() {
    let fixture = fixture(&["m1"]).await;

    let outcome = fixture.runtime.tick(&fixture.thread).await.expect("tick");
    assert_eq!(outcome, TickOutcome::Settled);

    let events = fixture.journal().await;
    assert!(
        !events.is_empty(),
        "the recorder committed under the tick's lease: a claim would have been refused",
    );
    let turn_id = fixture.turn_id.clone();
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "step/start"
                && event.turn_id.as_deref() == Some(&turn_id)),
        "the batch landed in this turn: {events:?}",
    );
    // The tool the model asked for ran, so its result rode the same journal.
    assert!(
        events.iter().any(|event| event.event_type == "tool/result"),
        "the acting phase's tool result is committed",
    );
    // And the checkout really happened in a durable transaction, not only in memory.
    let state = fixture
        .backend
        .thread_state(&fixture.thread)
        .await
        .expect("state");
    assert!(
        state.checkpoint_metadata.is_some(),
        "the state checkpointed"
    );
}

// ---------------------------------------------------------------------------
// The borrow is scoped to the tick
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_borrow_ends_with_the_tick() {
    let fixture = fixture(&["m1"]).await;
    let lease = fixture
        .backend
        .claim(&fixture.thread, "runtime", LEASE)
        .await
        .expect("claim")
        .expect("a claimable turn");

    // Inside the borrow the bridge adopts the tick's lease and must not release it.
    let journal = BackendThreadJournal::new(
        Arc::clone(&fixture.backend) as Arc<dyn SessionBackend>,
        fixture.thread.clone(),
    )
    .attach_lease(lease.clone());
    let writer = journal
        .acquire("recorder", LEASE)
        .await
        .expect("borrowed writer");
    assert_eq!(writer.owner, lease.owner);
    assert_eq!(writer.epoch, lease.epoch);
    journal.release(&writer).await.expect("release is a no-op");
    assert!(
        fixture
            .backend
            .claim(&fixture.thread, "other", LEASE)
            .await
            .expect("claim")
            .is_none(),
        "releasing the borrow must not hand the thread to another writer",
    );

    // A bridge that did not borrow still claims, and is still refused while the tick runs.
    let plain = BackendThreadJournal::new(
        Arc::clone(&fixture.backend) as Arc<dyn SessionBackend>,
        fixture.thread.clone(),
    );
    assert!(
        plain.acquire("recorder", LEASE).await.is_err(),
        "claim mode is unchanged by the borrow"
    );

    // After the borrow the bridge claims again: refused while held, accepted once free.
    journal.detach_lease();
    assert!(
        journal.acquire("recorder", LEASE).await.is_err(),
        "the borrow state must not leak past detach"
    );
    fixture
        .backend
        .release(&lease, Duration::ZERO)
        .await
        .expect("release");
    journal
        .acquire("recorder", LEASE)
        .await
        .expect("the freed lease is claimable again");
}

// ---------------------------------------------------------------------------
// A paused tick is a yield
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_paused_tick_yields_and_the_next_one_finishes_the_turn() {
    let fixture = fixture(&["m1"]).await;

    let first = fixture.runtime.tick(&fixture.thread).await.expect("tick");
    assert_eq!(first, TickOutcome::Settled, "a yield is not a failure");
    let paused = fixture.turn().await;
    assert_eq!(paused.status, TurnStatus::Running);
    assert!(
        paused.error.is_none(),
        "a yield records no error: {paused:?}"
    );
    assert_eq!(fixture.model.calls(), 1);

    let second = fixture.runtime.tick(&fixture.thread).await.expect("tick");
    assert_eq!(second, TickOutcome::Settled);
    let settled = fixture.turn().await;
    assert_eq!(
        settled.status,
        TurnStatus::Succeeded,
        "the next tick continued and settled: {settled:?}"
    );
    assert_eq!(reply_text(&settled.output).as_deref(), Some("done"));
    assert_eq!(fixture.model.calls(), 2);
}

// ---------------------------------------------------------------------------
// End to end: a multi-round turn across ticks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_turn_runs_across_ticks_on_its_committed_conversation() {
    let fixture = fixture(&["m1", "m2"]).await;

    let mut outcomes = Vec::new();
    for _ in 0..5 {
        let outcome = fixture.runtime.tick(&fixture.thread).await.expect("tick");
        outcomes.push(outcome);
        if fixture.turn().await.status.terminal() {
            break;
        }
    }

    assert_eq!(
        outcomes.len(),
        3,
        "one tick per model decision, then one that settles: {outcomes:?}"
    );
    assert_eq!(fixture.model.calls(), 3, "no model call was repeated");
    let turn = fixture.turn().await;
    assert_eq!(turn.status, TurnStatus::Succeeded, "{turn:?}");
    assert_eq!(reply_text(&turn.output).as_deref(), Some("done"));

    // The conversation the last tick ran on came from the committed checkpoint: without it the
    // model would have seen no tool results and asked for the same calls again.
    let events = fixture.journal().await;
    let answers = events
        .iter()
        .filter(|event| event.event_type == "tool/result")
        .count();
    assert_eq!(answers, 2, "both tool rounds are in the journal");
    let reply = events
        .iter()
        .filter(|event| event.event_type == FINALIZATION_STARTED)
        .filter_map(|event| event.data().ok())
        .filter_map(|data| data.get("result").cloned())
        .filter_map(|value| reply_text(&value))
        .last();
    assert_eq!(
        reply.as_deref(),
        Some("done"),
        "the reply is in the journal: {events:?}"
    );
}

#[tokio::test]
async fn a_second_turn_on_the_thread_gets_its_own_input() {
    let fixture = fixture(&["m1"]).await;
    for _ in 0..5 {
        if fixture.turn().await.status.terminal() {
            break;
        }
        fixture.runtime.tick(&fixture.thread).await.expect("tick");
    }

    // A new prompt on the same thread: it carries its own input, even though the thread already
    // has a checkpoint from the turn before it.
    let receipt = fixture
        .runtime
        .submit(&fixture.thread, "req-2", json!({ "text": "again" }))
        .await
        .expect("submit");
    let mut ticks = 0;
    loop {
        assert!(ticks < 5, "the second turn must settle");
        ticks += 1;
        fixture.runtime.tick(&fixture.thread).await.expect("tick");
        let turn = fixture
            .backend
            .turn(&fixture.thread, &receipt.turn_id)
            .await
            .expect("turn");
        if turn.status.terminal() {
            assert_eq!(turn.status, TurnStatus::Succeeded);
            break;
        }
    }
    assert!(
        fixture.model.saw("again"),
        "the second turn's input reached the model"
    );
}

#[tokio::test]
async fn the_iteration_budget_carries_across_ticks() {
    // Two iterations of budget, two tool rounds: the pause has to leave the *opened* iteration
    // as the position, or the second tick restarts the budget and the turn needs a third.
    let fixture = fixture_with(&["m1", "m2"], 2).await;

    fixture.runtime.tick(&fixture.thread).await.expect("tick");
    assert_eq!(fixture.model.calls(), 1);
    let outcome = fixture.runtime.tick(&fixture.thread).await.expect("tick");
    assert_eq!(outcome, TickOutcome::Settled);
    assert_eq!(
        fixture.model.calls(),
        3,
        "the second tick spends the second iteration, then asks for one closing summary (#4272)"
    );
    assert_eq!(fixture.turn().await.status, TurnStatus::Succeeded);
}

/// The adapter is registered by harness name, which is what `advance` looks up.
#[tokio::test]
async fn a_thread_without_an_adapter_is_a_non_retryable_failure() -> DurableResult<()> {
    let backend = Arc::new(TxnBackend::in_memory());
    let runtime = DurableRuntime::new(Arc::clone(&backend) as Arc<dyn SessionBackend>, "runtime");
    let key = SessionKey::new("ns", SESSION).expect("session key");
    runtime
        .ensure_session(SessionSpec {
            key: key.clone(),
            primary_binding: ThreadBinding::new(HARNESS, "def-1", STATE_VERSION).expect("binding"),
            metadata: Value::Null,
        })
        .await?;
    let thread = ThreadKey::new(key, "main").expect("thread key");
    runtime
        .submit(&thread, "req-1", json!({ "text": "go" }))
        .await?;
    assert_eq!(
        runtime.tick(&thread).await?,
        TickOutcome::Failed { retryable: false }
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Control: cancel and pause are different endings
// ---------------------------------------------------------------------------

/// Runs one tick on its own task, so a control request can land while it is in flight.
fn spawn_tick(fixture: &Fixture) -> tokio::task::JoinHandle<DurableResult<TickOutcome>> {
    let runtime = Arc::clone(&fixture.runtime);
    let thread = fixture.thread.clone();
    tokio::spawn(async move { runtime.tick(&thread).await })
}

/// The status a `run/end` fact carries, as a host reads it.
fn run_status(event: &JournalEvent) -> Option<String> {
    event
        .data()
        .ok()?
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The status of the last run that ended in this journal.
fn last_run_status(events: &[JournalEvent]) -> Option<String> {
    events
        .iter()
        .filter(|event| event.event_type == "run/end")
        .filter_map(run_status)
        .last()
}

/// A second runtime, as a host that asks another process's tick to stop: it never shares the
/// writer's owner, so its `cancel` observes the turn instead of re-entering the lease.
fn controller(fixture: &Fixture) -> DurableRuntime {
    DurableRuntime::new(
        Arc::clone(&fixture.backend) as Arc<dyn SessionBackend>,
        "control",
    )
}

#[tokio::test]
async fn a_cancel_before_the_invocation_runs_costs_no_model_call() {
    let fixture = fixture(&["m1"]).await;
    fixture
        .runtime
        .cancel(&fixture.thread, &fixture.turn_id, "cancel-1")
        .await
        .expect("cancel");

    let outcome = fixture.runtime.tick(&fixture.thread).await.expect("tick");

    assert_eq!(outcome, TickOutcome::Idle, "a cancelled turn is not run");
    assert_eq!(fixture.model.calls(), 0, "cancelling spends no model call");
    let turn = fixture.turn().await;
    assert_eq!(turn.status, TurnStatus::Cancelled);
    assert!(
        turn.error.is_none(),
        "a cancellation is an ending, not a failure: {turn:?}"
    );
}

#[tokio::test]
async fn a_cancel_inside_the_invocation_ends_the_tick_as_cancelled() {
    // The model never answers: only the cancel the tick observes can end the invocation.
    let fixture = held_fixture().await;
    let tick = spawn_tick(&fixture);
    fixture.model.await_in_flight().await;

    controller(&fixture)
        .cancel(&fixture.thread, &fixture.turn_id, "cancel-1")
        .await
        .expect("cancel");

    let outcome = tokio::time::timeout(Duration::from_secs(10), tick)
        .await
        .expect("a cancel must end the tick, not leave the caller waiting")
        .expect("tick task")
        .expect("tick");

    assert_eq!(
        outcome,
        TickOutcome::Cancelled,
        "the cancellation must reach the agent, not surface as a refusal or a failure"
    );
    assert_ne!(outcome, TickOutcome::Paused, "a cancel is not a pause");
    assert_eq!(
        fixture.model.calls(),
        1,
        "the in-flight call was not repeated"
    );
    let turn = fixture.turn().await;
    assert_eq!(turn.status, TurnStatus::Cancelled);
    assert!(
        turn.error.is_none(),
        "a cancellation is an ending, not a failure: {turn:?}"
    );
    // The native journal is what a host renders: a run it never sees ending looks like a hang,
    // and one that ends `failed` is read as a refusal.
    let events = fixture.journal().await;
    assert_eq!(
        last_run_status(&events).as_deref(),
        Some("cancelled"),
        "the native run must end as cancelled: {events:?}"
    );
    assert!(
        !events.iter().any(|event| event.event_type == "turn/failed"),
        "a cancellation is not a failed turn: {events:?}"
    );
}

#[tokio::test]
async fn a_pause_inside_the_invocation_is_paused_and_resumable() {
    let fixture = held_fixture().await;
    let tick = spawn_tick(&fixture);
    fixture.model.await_in_flight().await;

    let requested = controller(&fixture)
        .pause(&fixture.thread, &fixture.turn_id, "pause-1")
        .await
        .expect("pause");
    assert_eq!(
        requested.status,
        TurnStatus::Pausing,
        "a live writer only sees the request"
    );

    let outcome = tokio::time::timeout(Duration::from_secs(10), tick)
        .await
        .expect("a pause must end the tick, not leave the caller waiting")
        .expect("tick task")
        .expect("tick");

    assert_eq!(
        outcome,
        TickOutcome::Paused,
        "a pause is a yield the host resumes, not a cancellation"
    );
    assert_ne!(
        outcome,
        TickOutcome::Cancelled,
        "a pause must never be reported as a cancellation"
    );
    let paused = fixture.turn().await;
    assert_eq!(paused.status, TurnStatus::Paused);
    assert!(
        !paused.status.terminal() && paused.error.is_none(),
        "a paused turn is resumable and records no error: {paused:?}"
    );
    let events = fixture.journal().await;
    assert!(
        events.iter().any(|event| event.event_type == "run/end"
            && run_status(event).as_deref() == Some("suspended")),
        "the paused run ends as suspended, not cancelled: {events:?}"
    );

    // The turn continues where it stopped: the next tick spends a fresh model call and settles.
    let resumed = fixture
        .runtime
        .resume(&fixture.thread, &fixture.turn_id, "resume-1")
        .await
        .expect("resume");
    assert_eq!(resumed.status, TurnStatus::Running);
    let again = tokio::time::timeout(
        Duration::from_secs(10),
        fixture.runtime.tick(&fixture.thread),
    )
    .await
    .expect("the resumed tick must not hang")
    .expect("tick");
    assert_eq!(again, TickOutcome::Settled);
    let settled = fixture.turn().await;
    assert_eq!(settled.status, TurnStatus::Succeeded, "{settled:?}");
    assert_eq!(reply_text(&settled.output).as_deref(), Some("done"));
    assert_eq!(fixture.model.calls(), 2, "the pause was not a replay");
}

#[tokio::test]
async fn a_cancelled_turn_is_terminal_and_repeating_the_settle_is_a_no_op() {
    let fixture = fixture(&[]).await;
    // A writer holds the turn, so the cancel is a request it has to observe.
    let lease = fixture
        .backend
        .claim(&fixture.thread, "writer-a", LEASE)
        .await
        .expect("claim")
        .expect("a claimable turn");
    fixture
        .runtime
        .cancel(&fixture.thread, &fixture.turn_id, "cancel-1")
        .await
        .expect("cancel");
    assert_eq!(
        fixture.turn().await.status,
        TurnStatus::Cancelling,
        "only the writer that holds the turn may terminate it"
    );

    for attempt in 1..=2 {
        settle_turn(
            fixture.backend.as_ref(),
            &lease,
            TurnStatus::Cancelled,
            Value::Null,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("settle #{attempt} must be idempotent: {error}"));
    }

    let settled = fixture.turn().await;
    assert_eq!(settled.status, TurnStatus::Cancelled);
    assert!(settled.error.is_none(), "{settled:?}");
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.runtime.tick(&fixture.thread),
    )
    .await
    .expect("a settled turn must not keep a caller waiting")
    .expect("tick");
    assert_eq!(outcome, TickOutcome::Idle, "a cancelled turn is never run");
    assert_eq!(fixture.model.calls(), 0);
    assert_eq!(fixture.turn().await.status, TurnStatus::Cancelled);
}

// ---------------------------------------------------------------------------
// A retry runs over the journal the failed attempt left behind
// ---------------------------------------------------------------------------

/// The conversation the stranded attempt left behind: one user turn and the assistant message
/// that asked for `call_ids`. A reconciliation result only realigns with the assistant's
/// `tool_use`, so a seed without it would make the retry ask the model to call the tool again.
fn stranded_state(call_ids: &[&str]) -> AgentState {
    let mut state = AgentState::default();
    state.context_mut().push(Msg::text(MsgRole::User, "go"));
    let blocks: Vec<ContentBlock> = call_ids
        .iter()
        .map(|id| ContentBlock::ToolUse(ToolUseBlock::new(*id, TOOL, JsonMap::new())))
        .collect();
    state.context_mut().push(
        Msg::builder()
            .role(MsgRole::Assistant)
            .content(blocks)
            .build(),
    );
    state
}

/// Seeds a turn whose previous attempt dispatched `m1` and died before recording its result.
///
/// That is the state a transient store failure leaves: the batch holding the dispatch landed,
/// the batch holding the outcome did not. The journal goes through the bridge the recorder
/// itself writes with, so the uncertainty is exactly the one a later open refuses.
async fn strand_a_dispatched_tool(fixture: &Fixture) {
    let lease = fixture
        .backend
        .claim(&fixture.thread, "runtime", LEASE)
        .await
        .expect("claim")
        .expect("a claimable turn");
    let journal = BackendThreadJournal::new(
        Arc::clone(&fixture.backend) as Arc<dyn SessionBackend>,
        fixture.thread.clone(),
    )
    .attach_lease(lease.clone());
    let writer = journal
        .acquire("seed", LEASE)
        .await
        .expect("the tick's lease is adopted");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    let state = stranded_state(&["m1"]);

    let checkpoint = JournalEvent::from_payload(
        "seed-checkpoint",
        1,
        now,
        "state/checkpoint",
        None,
        Some(fixture.turn_id.clone()),
        true,
        &json!({ "stateJson": state.to_json().expect("state json") }),
    )
    .expect("checkpoint event");
    let requested = JournalEvent::from_payload(
        "seed-request",
        2,
        now,
        "tool/requested",
        None,
        Some(fixture.turn_id.clone()),
        true,
        &json!({ "call": ToolUseBlock::new("m1", TOOL, JsonMap::new()) }),
    )
    .expect("request event");
    journal
        .commit(&writer, "seed-1", 0, &[checkpoint, requested])
        .await
        .expect("the state and the tool intent are committed");

    let dispatch = JournalEvent::from_payload(
        "seed-dispatch",
        3,
        now,
        "tool/dispatch",
        None,
        Some(fixture.turn_id.clone()),
        true,
        &json!({ "toolCallId": "m1" }),
    )
    .expect("dispatch event");
    journal
        .commit(&writer, "seed-2", 2, &[dispatch])
        .await
        .expect("the dispatch lands without its result");

    // The attempt then failed the way a transient store error fails: retryable, ownership
    // released so the retry can claim the turn again.
    fixture
        .backend
        .record_failure(
            &lease,
            Failure::new(true, "transient store failure", RecoveryPolicy::defaults()),
        )
        .await
        .expect("record the retryable failure");
}

/// A retry has to settle what the failed attempt left unanswered before it can run at all.
///
/// The recorder refuses to open a journal holding a dispatched call without a result, so the
/// retry records that outcome as interrupted — never as success, never re-executed — and runs.
/// The model then sees the unknown outcome in its context: its reply is settled as success that
/// names the unconfirmed call as a warning, instead of claiming the effect happened or dying
/// on the recorder. It stops instead of looping.
#[tokio::test]
async fn a_retry_settles_the_tool_call_the_failed_attempt_left_unanswered() {
    let fixture = fixture_of(ScriptedModel::new(&[]), 6).await;
    strand_a_dispatched_tool(&fixture).await;

    let mut ticks = 0;
    let turn = loop {
        fixture.runtime.tick(&fixture.thread).await.expect("tick");
        ticks += 1;
        let turn = fixture.turn().await;
        if turn.status.terminal() {
            break turn;
        }
        assert!(
            ticks < 40,
            "the retry must settle instead of looping: {turn:?}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    };

    assert_unknown_acknowledged(&turn, "m1", ":m1");
    assert!(
        fixture.model.calls() >= 1,
        "the retry really ran the invocation"
    );

    // The call the failed attempt left behind is settled as interrupted, not as a success and
    // not by running it again.
    let settled: Vec<ToolResultBlock> = fixture
        .journal()
        .await
        .iter()
        .filter(|event| event.event_type == "tool/result")
        .filter_map(|event| event.data().ok())
        .filter_map(|data| data.get("message").cloned())
        .filter_map(|message| serde_json::from_value::<Msg>(message).ok())
        .flat_map(|message| {
            message
                .tool_result_blocks()
                .cloned()
                .collect::<Vec<ToolResultBlock>>()
        })
        .collect();
    assert_eq!(settled.len(), 1, "one synthetic outcome: {settled:?}");
    assert_eq!(settled[0].state, ToolResultState::Interrupted);
    assert_eq!(settled[0].id.as_deref(), Some("m1"));
}

// ---------------------------------------------------------------------------
// Native tool recovery
// ---------------------------------------------------------------------------

fn mark_calls() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

/// A `mark` tool that counts how often it ran and answers `ok`.
fn counting_mark_tool(calls: &Arc<AtomicUsize>) -> Arc<dyn Tool> {
    let calls = Arc::clone(calls);
    Arc::new(FunctionTool::new(
        TOOL,
        "marks the call",
        json!({ "type": "object" }),
        Box::new(move |_args: JsonMap, _ctx: ToolExecutionContext| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResultBlock::success("ok"))
        }),
    ))
}

/// The payloads of every journal event of one type.
async fn journal_elements(fixture: &Fixture, event_type: &str) -> Vec<Value> {
    fixture
        .journal()
        .await
        .into_iter()
        .filter(|event| event.event_type == event_type)
        .filter_map(|event| event.data().ok())
        .collect()
}

async fn journal_tool_results(fixture: &Fixture) -> Vec<ToolResultBlock> {
    journal_elements(fixture, "tool/result")
        .await
        .into_iter()
        .filter_map(|data| data.get("message").cloned())
        .filter_map(|message| serde_json::from_value::<Msg>(message).ok())
        .flat_map(|message| {
            message
                .tool_result_blocks()
                .cloned()
                .collect::<Vec<ToolResultBlock>>()
        })
        .collect()
}

async fn journal_recovery_reasons(fixture: &Fixture) -> Vec<String> {
    journal_elements(fixture, "recovery/applied")
        .await
        .into_iter()
        .filter_map(|data| {
            data.get("reason")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

async fn drive_to_terminal(fixture: &Fixture) -> TurnView {
    let mut ticks = 0;
    loop {
        fixture.runtime.tick(&fixture.thread).await.expect("tick");
        ticks += 1;
        let turn = fixture.turn().await;
        if turn.status.terminal() {
            return turn;
        }
        assert!(
            ticks < 40,
            "the turn must settle instead of looping: {turn:?}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// A lookup that counts every question it is asked and answers with fixed evidence.
struct RecordingLookup {
    calls: AtomicUsize,
    evidence: Option<Evidence>,
}

impl EvidenceLookup for RecordingLookup {
    fn verify(&self, _dispatch: &Dispatch, _hint: &str) -> Option<Evidence> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.evidence.clone()
    }
}

fn evidence(call_id: &str, tool: &str) -> Evidence {
    Evidence::new(
        "ledger-7",
        ToolResultBlock::new(
            call_id,
            tool,
            vec![ContentBlock::Text(TextBlock::new("verified"))],
        )
        .with_state(ToolResultState::Success),
    )
    .expect("evidence")
}

fn ledger_lookup() -> Arc<RecordingLookup> {
    Arc::new(RecordingLookup {
        calls: AtomicUsize::new(0),
        evidence: Some(evidence("m1", TOOL)),
    })
}

/// Seeds a turn whose previous attempt dispatched tool calls without results.
///
/// `calls` gives each dispatched call id and the `tool/dispatch` payload fields beside the id.
async fn strand_dispatched_calls(fixture: &Fixture, calls: &[(&str, Value)]) {
    let lease = fixture
        .backend
        .claim(&fixture.thread, "runtime", LEASE)
        .await
        .expect("claim")
        .expect("a claimable turn");
    let journal = BackendThreadJournal::new(
        Arc::clone(&fixture.backend) as Arc<dyn SessionBackend>,
        fixture.thread.clone(),
    )
    .attach_lease(lease.clone());
    let writer = journal
        .acquire("seed", LEASE)
        .await
        .expect("the tick's lease is adopted");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    let call_ids: Vec<&str> = calls.iter().map(|(id, _)| *id).collect();
    let state = stranded_state(&call_ids);

    let mut seq = 0u64;
    let mut events = Vec::new();
    seq += 1;
    events.push(
        JournalEvent::from_payload(
            "seed-checkpoint",
            seq,
            now,
            "state/checkpoint",
            None,
            Some(fixture.turn_id.clone()),
            true,
            &json!({ "stateJson": state.to_json().expect("state json") }),
        )
        .expect("checkpoint event"),
    );
    for (index, (call_id, _fields)) in calls.iter().enumerate() {
        seq += 1;
        events.push(
            JournalEvent::from_payload(
                &format!("seed-request-{index}"),
                seq,
                now,
                "tool/requested",
                None,
                Some(fixture.turn_id.clone()),
                true,
                &json!({ "call": ToolUseBlock::new(*call_id, TOOL, JsonMap::new()) }),
            )
            .expect("request event"),
        );
    }
    journal
        .commit(&writer, "seed-1", 0, &events)
        .await
        .expect("the state and the tool intents are committed");

    let mut dispatches = Vec::new();
    for (index, (call_id, fields)) in calls.iter().enumerate() {
        seq += 1;
        let mut payload = json!({ "toolCallId": *call_id, "toolName": TOOL });
        if let Some(object) = fields.as_object() {
            for (key, value) in object {
                payload[key] = value.clone();
            }
        }
        dispatches.push(
            JournalEvent::from_payload(
                &format!("seed-dispatch-{index}"),
                seq,
                now,
                "tool/dispatch",
                None,
                Some(fixture.turn_id.clone()),
                true,
                &payload,
            )
            .expect("dispatch event"),
        );
    }
    let expected = seq - dispatches.len() as u64;
    journal
        .commit(&writer, "seed-2", expected, &dispatches)
        .await
        .expect("the dispatches land without their results");

    // The attempt then failed the way a transient store error fails: retryable, ownership
    // released so the retry can claim the turn again.
    fixture
        .backend
        .record_failure(
            &lease,
            Failure::new(true, "transient store failure", RecoveryPolicy::defaults()),
        )
        .await
        .expect("record the retryable failure");
}

/// A safe dispatch replays the tool through the agent toolkit and reconciles its result, so the
/// retry continues the turn as if the result had been recorded.
#[tokio::test]
async fn a_safe_dispatch_is_replayed_and_reconciled_before_the_retry_runs() {
    let calls = mark_calls();
    let fixture = fixture_of_with(
        ScriptedModel::new(&["m1"]),
        6,
        counting_mark_tool(&calls),
        Some(Arc::new(NativeToolRecovery::new())),
    )
    .await;
    strand_dispatched_calls(&fixture, &[("m1", json!({ "replay": "safe" }))]).await;

    let turn = drive_to_terminal(&fixture).await;

    assert_eq!(turn.status, TurnStatus::Succeeded, "{turn:?}");
    assert_eq!(
        journal_recovery_reasons(&fixture).await,
        vec!["safe replay m1".to_string()]
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the stranded call was replayed exactly once"
    );
    let results = journal_tool_results(&fixture).await;
    assert!(
        results
            .iter()
            .any(|result| result.id.as_deref() == Some("m1")
                && result.state == ToolResultState::Success),
        "the replayed outcome is recorded as a success: {results:?}"
    );
    assert!(fixture.model.saw("ok"), "the model saw the replayed result");
}

/// A never dispatch is answered by the host lookup, never re-executed by the adapter.
#[tokio::test]
async fn a_never_dispatch_reconciles_the_lookup_evidence_without_replaying() {
    let calls = mark_calls();
    let lookup = ledger_lookup();
    let fixture = fixture_of_with(
        ScriptedModel::new(&[]),
        6,
        counting_mark_tool(&calls),
        Some(Arc::new(
            NativeToolRecovery::new().with_lookup(Arc::clone(&lookup) as Arc<dyn EvidenceLookup>),
        )),
    )
    .await;
    strand_dispatched_calls(&fixture, &[("m1", json!({ "replay": "never" }))]).await;

    let turn = drive_to_terminal(&fixture).await;

    assert_eq!(turn.status, TurnStatus::Succeeded, "{turn:?}");
    assert_eq!(
        journal_recovery_reasons(&fixture).await,
        vec!["verified m1 ledger-7".to_string()]
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a never call is not replayed"
    );
    assert_eq!(lookup.calls.load(Ordering::SeqCst), 1);
    let results = journal_tool_results(&fixture).await;
    assert!(
        results
            .iter()
            .any(|result| result.id.as_deref() == Some("m1")
                && result.state == ToolResultState::Success
                && result.text_content() == "verified"),
        "the verified outcome is recorded: {results:?}"
    );
}

/// Without evidence a never dispatch is recorded as interrupted, exactly like a call no recovery
/// could prove anything about, and the turn only settles because the model acknowledged it.
#[tokio::test]
async fn a_never_dispatch_without_evidence_stays_unknown_and_never_replays() {
    let calls = mark_calls();
    let lookup: Arc<RecordingLookup> = Arc::new(RecordingLookup {
        calls: AtomicUsize::new(0),
        evidence: None,
    });
    let fixture = fixture_of_with(
        ScriptedModel::new(&[]),
        6,
        counting_mark_tool(&calls),
        Some(Arc::new(
            NativeToolRecovery::new().with_lookup(Arc::clone(&lookup) as Arc<dyn EvidenceLookup>),
        )),
    )
    .await;
    strand_dispatched_calls(&fixture, &[("m1", json!({ "replay": "never" }))]).await;

    let turn = drive_to_terminal(&fixture).await;

    assert_unknown_acknowledged(&turn, "m1", ":m1");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a never call is never replayed"
    );
    assert_eq!(lookup.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        journal_recovery_reasons(&fixture).await,
        vec![format!("retry: unsettled tool outcomes of the failed run")]
    );
    let results = journal_tool_results(&fixture).await;
    assert_eq!(results.len(), 1, "one interrupted outcome: {results:?}");
    assert_eq!(results[0].state, ToolResultState::Interrupted);
}

/// A mixed batch reconciles the safe call and records the unresolved call as interrupted in the
/// same settled turn; the safe replay runs once and the turn can still finish.
#[tokio::test]
async fn a_mixed_batch_replays_the_safe_call_and_interrupts_the_unproven_one() {
    let calls = mark_calls();
    let fixture = fixture_of_with(
        ScriptedModel::new(&[]),
        6,
        counting_mark_tool(&calls),
        Some(Arc::new(NativeToolRecovery::new())),
    )
    .await;
    strand_dispatched_calls(
        &fixture,
        &[
            ("m1", json!({ "replay": "safe" })),
            ("m2", json!({ "replay": "never" })),
        ],
    )
    .await;

    let _turn = drive_to_terminal(&fixture).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the safe call of the batch was replayed"
    );
    let reasons = journal_recovery_reasons(&fixture).await;
    assert!(
        reasons.contains(&"safe replay m1".to_string()),
        "the safe call was reconciled by replay: {reasons:?}"
    );
    assert!(
        reasons.contains(&"retry: unsettled tool outcomes of the failed run".to_string()),
        "the unproven call fell back to interrupted: {reasons:?}"
    );
    let results = journal_tool_results(&fixture).await;
    assert!(
        results
            .iter()
            .any(|result| result.id.as_deref() == Some("m1")
                && result.state == ToolResultState::Success),
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .any(|result| result.id.as_deref() == Some("m2")
                && result.state == ToolResultState::Interrupted),
        "{results:?}"
    );
}
