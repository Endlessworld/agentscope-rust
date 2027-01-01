//! A durable adapter that runs one `HarnessAgent` invocation per tick.
//!
//! The tick owns the lease, so everything happens inside it: the execution host is opened on
//! the committed facts, the native journal writes under the *same* lease (borrowed, never
//! claimed), the core loop runs, and the adapter settles the turn from what the invocation
//! observed. One tick is one model decision, not one whole turn: `ReActAgent` runs its
//! reasoning/acting loop to completion inside a single invocation, so the adapter stops that
//! loop before the second model call ([`TickBudget`]) and leaves the rest to the next tick.
//!
//! Control is durable, so it is read from the committed turn and never assumed: a cancel is
//! delivered into the invocation as a core `CancelSignal` (the agent ends the run as cancelled
//! instead of the tick dropping a live stream), a pause is a yield that leaves the turn
//! resumable, and the run's native ending is written from that same status. The boundary is the
//! poll: control lands at the next poll while the invocation yields, and a tool that blocks the
//! runtime thread is only stopped once it returns.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentscope_core::agent::{
    AgentExecutionHost, CancelSignal, ExecutionBoundary, Extensions, FinishContinuation,
    RuntimeContext, StreamOptions, CANCEL_SIGNAL_CONTEXT_KEY, EXECUTION_HOST_CONTEXT_KEY,
    EXECUTION_POSITION_CONTEXT_KEY,
};
use agentscope_core::error::{Error, Result as CoreResult};
use agentscope_core::journal::{
    interrupted_model_output, InterruptedOutput, InvocationRecorder, JournalProjection,
    RecorderBaseline, ThreadJournal, RECORDER_CONTEXT_KEY,
};
use agentscope_core::message::{
    ContentBlock, GenerateReason, Msg, MsgRole, TextBlock, ThinkingBlock, ToolResultBlock,
    ToolResultState, ToolUseBlock,
};
use agentscope_core::state::AgentState;
use agentscope_core::tool::{ToolExecutionContext, Toolkit};
use agentscope_durable::harness_adapter::{AdapterCapabilities, HarnessAdapter, HarnessContext};
use agentscope_durable::{
    DurableError, ExecutionResult, ExecutionState, Lease, Result, SessionBackend, ToolCatalog,
    ToolExecution, TurnControl, TurnStatus,
};
use agentscope_harness::HarnessAgent;
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;

use crate::checkpoint::STATE_VERSION;
use crate::native_recovery::{Dispatch, NativeToolRecovery, Replay};
use crate::{AgentScopeExecutionHost, BackendThreadJournal};

/// Model calls one tick may start.
const MODEL_CALLS_PER_TICK: usize = 1;

/// Metadata key naming the model call whose partial output an injected message carries.
///
/// It makes the injection idempotent: a turn that crashes again after resuming finds its own
/// message and does not append a second copy.
const INTERRUPTED_CALL_KEY: &str = "agentscope.interruptedModelCall";

/// What a tick reports when its invocation ended without a reply.
const NO_REPLY: &str = "The invocation produced no reply";

/// The first interval at which a running invocation re-reads the committed frame for control.
///
/// A cancel or pause can arrive while the model call is still streaming, and a provider that
/// never returns would otherwise hold the turn until its lease expires. Polling is the only
/// way to observe the request from inside the call that is blocking.
const STREAM_CONTROL_POLL_MIN: std::time::Duration = std::time::Duration::from_millis(50);

/// The interval the poll backs off to while nothing changes.
///
/// A hung provider produces no events at all, and the poll was the only thing still running: at
/// a fixed 50 ms a single stalled model call kept re-reading the session several times a second
/// for as long as it hung. Backing off to a second while the answer stays the same costs a
/// request at most a second of latency to land, and any event from the stream — or any change in
/// the control answer — returns the poll to the fast interval at once.
const STREAM_CONTROL_POLL_MAX: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a cancelled invocation may take to end on its own before the tick drops it.
///
/// The agent observes the signal at its phase boundaries and inside a streaming model call, so
/// a cancel normally ends the invocation within a poll or two. A tool that blocks where no
/// checkpoint runs cannot be interrupted at all: waiting forever would leave the turn
/// un-terminated, so the tick stops waiting and settles the cancellation itself.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a pause waits for the model call in flight to stop producing chunks before it cuts
/// the stream. A live stream is left alone: the message the client is already rendering has to
/// reach the checkpoint, or the resumed turn would produce it a second time. A provider that
/// stalls after the request has nothing left to preserve, so the tick stops waiting for it.
const PAUSE_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// The synthetic result recorded for a tool call a previous run dispatched but never answered.
const STRANDED_OUTCOME_MESSAGE: &str = "This tool call was dispatched by an earlier attempt of \
     this turn, but that attempt ended before its result was recorded. It was not retried; its \
     outcome is unknown.";

/// Why a retry settles the tool calls the failed attempt left unanswered.
const STRANDED_RECONCILE_REASON: &str = "retry: unsettled tool outcomes of the failed run";

/// Why a turn holding a tool call whose outcome is unknown cannot report success.
const UNKNOWN_OUTCOME: &str = "The turn cannot report success because a tool call of this turn \
     has an unknown outcome: an earlier attempt was interrupted before its result was recorded \
     and it was not re-executed, so its effect may or may not have happened.";

/// Metadata key marking the synthetic notice that names unknown tool outcomes the model has
/// to answer for before the turn may finish. Its value lists the call ids the notice names,
/// which is how the next tick knows the model was shown them.
const UNKNOWN_OUTCOME_NOTICE_KEY: &str = "agentscope.unknownToolOutcomeNotice";

/// Why a recorded call that never left the runtime is concluded `Cancelled` when a turn ends.
const UNDISPATCHED_OUTCOME_MESSAGE: &str =
    "The call was recorded but never dispatched; nothing was executed.";

/// Why a dispatched call with no reported outcome is concluded `Unknown` when a turn ends.
const UNSETTLED_OUTCOME_MESSAGE: &str = "The turn ended before this call reported an outcome; \
     it may or may not have happened.";

/// Runs turns of one harness definition by building the agent that executes them.
///
/// The factory is called once per tick: an invocation runs over the committed state and never
/// carries a previous tick's in-flight state. A host that owns one long-lived agent (ACP) hands
/// the same `Arc` back every time; a host that wants a fresh agent builds one per tick.
pub struct AgentScopeHarnessAdapter {
    build: Arc<dyn Fn() -> Arc<HarnessAgent> + Send + Sync>,
    /// The tools this host exposes; absent keeps every call on the `"local"` executor.
    tool_catalog: Option<Arc<dyn ToolCatalog>>,
    /// Native recovery: replay policies frozen into `tool/dispatch` records.
    native_recovery: Option<Arc<crate::native_recovery::NativeToolRecovery>>,
    /// Prefix of the tool names this adapter answers as delegations (`""` → `delegate`/`fork`).
    delegation_prefix: String,
    /// The committed projection, advanced with the journal.
    ///
    /// The recovery guard runs at the start of every tick. Replaying the whole journal there
    /// just to learn that nothing is stranded made every model decision read the session's
    /// entire history; this view only folds the facts committed since the previous tick, and
    /// doubles as the baseline the recorder opens on (so it does not replay the journal either).
    projection: tokio::sync::Mutex<Option<(agentscope_durable::ThreadKey, JournalProjection)>>,
    /// The turn whose stranded model call was already looked for.
    ///
    /// The scan walks the journal, and a tick of the same turn would otherwise repeat it: the
    /// answer cannot change either, because the call is ended right after it is found.
    interrupted_scan: tokio::sync::Mutex<Option<String>>,
}

impl AgentScopeHarnessAdapter {
    pub fn new(build: impl Fn() -> Arc<HarnessAgent> + Send + Sync + 'static) -> Self {
        Self {
            build: Arc::new(build),
            tool_catalog: None,
            native_recovery: None,
            delegation_prefix: "durable_".to_string(),
            projection: tokio::sync::Mutex::new(None),
            interrupted_scan: tokio::sync::Mutex::new(None),
        }
    }

    /// Routes tool calls through `catalog`: a hit names the executor and its binding digest, a
    /// miss keeps the historical `"local"` executor.
    pub fn with_tool_catalog(mut self, catalog: Arc<dyn ToolCatalog>) -> Self {
        self.tool_catalog = Some(catalog);
        self
    }

    /// Configures native tool recovery: the replay policy frozen into `tool/dispatch` and the
    /// read-only lookup consulted for `Never` dispatches.
    pub fn with_native_tool_recovery(
        mut self,
        recovery: Arc<crate::native_recovery::NativeToolRecovery>,
    ) -> Self {
        self.native_recovery = Some(recovery);
        self
    }

    /// Names the tools this adapter answers as delegations: `<prefix>delegate` and `<prefix>fork`.
    /// The default prefix is `durable_`, so the tools are called `durable_delegate` and
    /// `durable_fork`; an empty prefix restores the bare names for a host that owns them.
    pub fn with_delegation_tools(mut self, prefix: impl Into<String>) -> Self {
        self.delegation_prefix = prefix.into();
        self
    }

    /// Settles the calls a failed attempt left without an outcome.
    ///
    /// The common case is "nothing stranded"; that answer comes from the incremental view.
    /// A non-empty view first offers each stranded call to native recovery: the replay policy
    /// frozen into its `tool/dispatch` decides whether the host may run the call again (`Safe`,
    /// through the agent's toolkit) or must ask the host lookup for evidence (`Never`). Only a
    /// terminal outcome naming the original call is reconciled. Whatever native recovery cannot
    /// answer falls back to the full recovery path, which restores the state and records the
    /// remaining calls as interrupted in one commit (and is followed by a cache reset).
    async fn settle_stranded(
        &self,
        journal: &Arc<BackendThreadJournal>,
        agent: &HarnessAgent,
    ) -> CoreResult<BTreeSet<String>> {
        let log: &dyn ThreadJournal = journal.as_ref();
        let mut cache = self.projection.lock().await;
        if cache
            .as_ref()
            .is_some_and(|(thread, _)| thread == journal.thread())
        {
            if let Some((_, view)) = cache.as_mut() {
                view.catch_up(log).await?;
            }
        } else {
            *cache = Some((
                journal.thread().clone(),
                JournalProjection::read(log).await?,
            ));
        }
        let Some(uncertain) = cache
            .as_ref()
            .filter(|(thread, _)| thread == journal.thread())
            .map(|(_, view)| view.uncertain_tool_calls.clone())
        else {
            return Ok(BTreeSet::new());
        };
        if uncertain.is_empty() {
            return Ok(BTreeSet::new());
        }
        *cache = None;
        let log: Arc<dyn ThreadJournal> = Arc::clone(journal) as Arc<dyn ThreadJournal>;
        let mut settled = BTreeSet::new();
        if let Some(recovery) = &self.native_recovery {
            settled.extend(
                recover_native(
                    &log,
                    recovery,
                    &uncertain,
                    journal.thread(),
                    agent.toolkit(),
                )
                .await?,
            );
        }
        // Whatever native recovery could not answer is recorded as interrupted: never as
        // success, never re-executed.
        if settled.len() < uncertain.len() {
            settled.extend(
                agentscope_core::journal::recovery::settle_uncertain_tool_outcomes(
                    log,
                    STRANDED_OUTCOME_MESSAGE,
                    STRANDED_RECONCILE_REASON,
                )
                .await?,
            );
        }
        Ok(settled)
    }

    /// The committed projection as a recorder baseline, when it is exactly the journal head.
    ///
    /// Supplying it keeps `InvocationRecorder::open_with` from replaying the whole journal on
    /// every tick; a head that moved in between makes the recorder reject it and fall back to
    /// its own replay, so this is an optimization, never a correctness dependency.
    async fn recorder_baseline(
        &self,
        journal: &Arc<BackendThreadJournal>,
        resumed_turn: bool,
    ) -> Option<RecorderBaseline> {
        let log: &dyn ThreadJournal = journal.as_ref();
        let mut cache = self.projection.lock().await;
        let (thread, view) = cache.as_mut()?;
        if thread != journal.thread() {
            return None;
        }
        if view.catch_up(log).await.is_err() {
            return None;
        }
        // A projection that restored tool outcomes as synthetic messages (`recovered_*`) has
        // messages in `state_json` that no journal fact carries yet. Opening the recorder from
        // such a baseline would count them as already recorded and never write their fact, so
        // the first prefix checkpoint would hash a message the journal cannot rebuild. Fall
        // back to a full replay (transcript = facts only), which emits the fact once.
        if !view.synthetic_message_ids.is_empty() {
            return None;
        }
        let head = log.head().await.ok()?;
        if head.seq != view.as_of_seq || !view.uncertain_tool_calls.is_empty() {
            return None;
        }
        Some(RecorderBaseline {
            seq: view.as_of_seq,
            commit_id: head.commit_id,
            state_json: view.state_json.clone()?,
            uncertain_tool_calls: BTreeSet::new(),
            active_runs: view.active_runs.clone(),
            resumed_turn,
        })
    }
}

/// Settles what native recovery can prove about the calls a failed attempt left unanswered.
///
/// Mirrors Java `AgentScopeAdapter`'s native replay with ruling R6: a `Safe` call is re-run
/// through the agent's toolkit (a missing or external tool is never replayed), a `Never` call is
/// answered only by the host lookup and never re-run. A returned result must be terminal and
/// name the original call before it is reconciled. Every call native recovery cannot prove stays
/// in the uncertain set, for the caller to record as interrupted.
///
async fn recover_native(
    log: &Arc<dyn ThreadJournal>,
    recovery: &NativeToolRecovery,
    uncertain: &BTreeSet<String>,
    thread: &agentscope_durable::ThreadKey,
    toolkit: &Toolkit,
) -> CoreResult<BTreeSet<String>> {
    let as_of = log.head().await?.seq;
    let mut dispatches: BTreeMap<String, Dispatch> = BTreeMap::new();
    // The admitted arguments live in `tool/requested`: the Rust `tool/dispatch` payload names
    // the call and the tool, but carries no arguments of its own.
    let mut requested_calls: BTreeMap<String, ToolUseBlock> = BTreeMap::new();
    for event in log.scan(0, as_of).await? {
        let data = event.data().unwrap_or(Value::Null);
        match event.event_type.as_str() {
            "tool/requested" => {
                let Some(call) = data
                    .get("call")
                    .and_then(|value| serde_json::from_value::<ToolUseBlock>(value.clone()).ok())
                else {
                    continue;
                };
                if uncertain.contains(&call.id) {
                    requested_calls.entry(call.id.clone()).or_insert(call);
                }
            }
            "tool/dispatch" => {
                let id = data
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !uncertain.contains(id) {
                    continue;
                }
                if let Ok(dispatch) = Dispatch::from_event(thread, &event) {
                    // The last dispatch admitted for a call is the one the frozen policy belongs
                    // to; an earlier one is superseded by it.
                    dispatches.insert(dispatch.call.id.clone(), dispatch);
                }
            }
            _ => {}
        }
    }
    let mut settled = BTreeSet::new();
    for (id, mut dispatch) in dispatches {
        // The Rust `tool/dispatch` payload carries no arguments of its own, so the admitted
        // arguments come from the `tool/requested` call that named the same id. A payload that
        // did carry arguments (the Java shape) keeps them.
        if let Some(requested) = requested_calls.get(&id) {
            if dispatch.call.input.is_empty() {
                dispatch.call.input = requested.input.clone();
            }
        }
        let replay_call = dispatch.call.clone();
        let replay: Box<dyn FnOnce(&ToolUseBlock) -> CoreResult<ToolResultBlock> + Send> =
            match dispatch.replay {
                Replay::Safe => {
                    let call = &replay_call;
                    // An external tool runs outside this process: replaying it here would be a
                    // second effect, so it is left to the interrupted fallback.
                    if toolkit.get_tool(&call.name).is_none()
                        || toolkit.is_external_tool(&call.name)
                    {
                        continue;
                    }
                    let result = toolkit
                        .call_tool(
                            call,
                            ToolExecutionContext {
                                tool_call: Some(call.clone()),
                                ..Default::default()
                            },
                        )
                        .await;
                    // A replay that could not produce a result proved nothing: the outcome stays
                    // uncertain and is recorded as interrupted.
                    let Ok(result) = result else { continue };
                    let state = result.completed_state();
                    let result = result
                        .with_id_and_name(&call.id, &call.name)
                        .with_state(state);
                    Box::new(move |_| Ok(result.clone()))
                }
                // A `Never` call is never re-run; the lookup, when the host installed one, is
                // what answers it. The hint is the model's untrusted lookup hint, and this
                // adapter has no recovery tool to take one from.
                Replay::Never => Box::new(|_| {
                    Err(agentscope_core::journal::journal_error(
                        "A Never dispatch must not be replayed",
                    ))
                }),
            };
        if let Some(_reason) = recovery
            .recover_one(Arc::clone(log), &dispatch, "", replay)
            .await?
        {
            settled.insert(id);
        }
    }
    Ok(settled)
}

#[async_trait]
impl HarnessAdapter for AgentScopeHarnessAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            state_version: STATE_VERSION.to_string(),
            recovery_boundary: true,
            event_delivery: true,
        }
    }

    fn harness_type(&self) -> &'static str {
        crate::checkpoint::HARNESS_TYPE
    }

    /// A sandboxed tool runs outside this process: its handle is local, its effect is not.
    fn external_tools(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &HarnessContext) -> Result<()> {
        let lease = &ctx.lease;
        let backend = Arc::clone(&ctx.backend);
        // The journal writes under the lease this tick already holds; it must not claim.
        let journal = Arc::new({
            let mut journal = BackendThreadJournal::new(Arc::clone(&backend), lease.thread.clone())
                .attach_lease(lease.clone());
            if let Some(catalog) = &self.tool_catalog {
                journal = journal.with_catalog(Arc::clone(catalog));
            }
            if let Some(recovery) = &self.native_recovery {
                journal = journal.with_native_recovery(Arc::clone(recovery));
            }
            journal
        });
        // A retry runs over the journal the attempt that just failed left behind, and the
        // recorder refuses to open one that holds a dispatched call without a result. Nothing is
        // dispatched by this invocation yet, so such a call belonged to a run that already
        // ended: native recovery gets the first chance to settle it (a `Safe` call is replayed
        // through the agent's toolkit, a `Never` call is answered by the host lookup), and what
        // it cannot answer is recorded as interrupted (never as success, never re-executed),
        // which is what lets the retry run at all.
        //
        // The agent is built before the settlement because a safe replay runs through its
        // toolkit; the factory is called once per tick and the agent carries no host state yet.
        let agent = (self.build)();
        let stranded = self
            .settle_stranded(&journal, &agent)
            .await
            .map_err(|error| {
                DurableError::invalid(format!(
                    "The tool calls the failed attempt left unanswered cannot be settled: {error}"
                ))
            })?;
        if !stranded.is_empty() {
            tracing::warn!(
                calls = ?stranded,
                "settled the tool calls of the failed attempt before the retry"
            );
        }

        // Opened after the settlement, so the committed state this tick continues already carries
        // the interrupted results instead of the pending calls they replace.
        let mut host = AgentScopeExecutionHost::open(
            Arc::clone(&backend),
            lease.thread.clone(),
            lease.clone(),
            invocation_id(lease),
        )
        .await
        .map_err(convert)?;
        if let Some(catalog) = &self.tool_catalog {
            host = host.with_catalog(Arc::clone(catalog));
        }
        let host = Arc::new(host);

        // A previous attempt of this turn may have died mid-answer. Its partial output was
        // already on the client's screen, and the checkpoint was written before the call, so
        // replaying from it would generate a different answer; the partial text goes back into
        // the context and the run asks the model again (#4218).
        let interrupted = if host.turn_started() {
            let mut scanned = self.interrupted_scan.lock().await;
            if scanned.as_deref() == Some(lease.turn_id.as_str()) {
                None
            } else {
                let log: &dyn ThreadJournal = journal.as_ref();
                let found = interrupted_model_output(log).await.map_err(convert)?;
                *scanned = Some(lease.turn_id.clone());
                found
            }
        } else {
            None
        };

        // A delegate/fork call is answered by the durable backend itself: the child thread and
        // the parent link are recorded before the agent runs, so core sees a settled result and
        // never executes the tool locally.
        let delegated = run_delegations(
            backend.as_ref(),
            lease,
            host.state(),
            self.tool_catalog.as_deref(),
            &self.delegation_prefix,
        )
        .await?;
        let delegated_frame;
        let frame: &agentscope_durable::Frame = if delegated {
            delegated_frame = backend.frame(lease).await?;
            &delegated_frame
        } else {
            &ctx.frame
        };

        // The committed state *is* the conversation this tick continues. Without seeding it the
        // resumed invocation would ask the model about an empty history and repeat work the
        // previous tick already committed.
        // Tool calls whose unknown outcome this invocation's model has been (or is about to
        // be) shown: the synthetic answers folded in below, an explicit notice from an
        // earlier tick, and any result block already committed as interrupted. An unknown
        // outcome the model never saw must not end the turn: the next tick shows it first.
        let mut seen_unknown_calls: Option<BTreeSet<String>> = None;
        if let (Some(committed), Some(react)) = (host.state(), agent.agent()) {
            let mut state = committed.clone();
            // A committed tool result whose batch carried no state event leaves the checkpoint
            // showing the call as still unanswered (see the helper); answering it here is what
            // keeps the resumed run from executing the same effect a second time.
            answer_known_tool_results(&mut state, &frame.tools);
            if let Some(interrupted) = &interrupted {
                resume_interrupted_output(&mut state, interrupted);
            }
            seen_unknown_calls = Some(unknown_outcomes_seen(&state));
            *react
                .state_handle()
                .lock()
                .map_err(|_| DurableError::invalid("agent state lock poisoned"))? = state;
        }

        let baseline = self.recorder_baseline(&journal, host.turn_started()).await;
        let journal_log = Arc::clone(&journal) as Arc<dyn ThreadJournal>;
        let opened = match baseline {
            Some(baseline) => {
                InvocationRecorder::open_with_run_and_baseline(
                    journal_log,
                    Some(&lease.turn_id),
                    &invocation_id(lease),
                    None,
                    baseline,
                )
                .await
            }
            None => {
                InvocationRecorder::open_with(
                    journal_log,
                    Some(&lease.turn_id),
                    &invocation_id(lease),
                    None,
                )
                .await
            }
        };
        let recorder = Arc::new(opened.map_err(convert)?);
        // The call that never ended is still `Running` in the durable turn. Record its ending as
        // a failure (never a completion) so a later reader does not wait for an outcome that can
        // no longer arrive, and so the next recovery no longer treats it as unfinished.
        if let Some(interrupted) = &interrupted {
            let mut payload = serde_json::json!({
                "modelCallId": interrupted.call_id,
                "status": "failed",
                "errorType": "interrupted",
            });
            // The same facts a normal ending carries, when the journal kept them: a reader that
            // groups endings by model or purpose should not see a nameless one.
            if let Some(object) = payload.as_object_mut() {
                if !interrupted.model.is_empty() {
                    object.insert("model".to_string(), interrupted.model.clone().into());
                }
                if !interrupted.purpose.is_empty() {
                    object.insert("purpose".to_string(), interrupted.purpose.clone().into());
                }
            }
            recorder
                .record("model/end", &payload)
                .await
                .map_err(convert)?;
        }

        let budget = Arc::new(TickBudget::new(Arc::clone(&host)));
        let mut extensions = Extensions::new();
        extensions.insert_arc(RECORDER_CONTEXT_KEY, Arc::clone(&recorder));
        extensions.insert(
            EXECUTION_HOST_CONTEXT_KEY,
            Arc::clone(&budget) as Arc<dyn AgentExecutionHost>,
        );
        extensions.insert(EXECUTION_POSITION_CONTEXT_KEY, host.position());
        // The durable turn is the authority on control; the agent only knows this signal. It is
        // installed before the invocation starts, and a cancel observed below is delivered
        // through it, so the agent ends the run as cancelled itself instead of the tick dropping
        // a stream mid-run.
        let cancel = CancelSignal::new();
        extensions.insert(CANCEL_SIGNAL_CONTEXT_KEY, cancel.clone());

        // Only the first invocation of a turn carries the input; a turn that already ran has it
        // in the committed state, and re-feeding it would duplicate the user message.
        let messages = if host.turn_started() {
            Vec::new()
        } else {
            input_messages(ctx.input())?
        };

        let mut stream =
            agent.stream_events_with_extensions(messages, StreamOptions::default(), extensions);
        let mut reply: Option<Msg> = None;
        let mut failure: Option<String> = None;
        let mut yielded = false;
        // The invocation itself can end as cancelled: the host turns a cancel request into
        // `Error::Cancelled` at its next phase boundary. That is an ending this tick observed,
        // not a fact to re-derive from the frame — the turn must not be resumed after it.
        let mut invocation_cancelled = false;
        let mut drain = false;
        // A model call may never return (a provider streaming nothing, a hung socket). The only
        // place a cancel can be noticed then is here: poll the committed control facts while
        // waiting and hand the request to the invocation, so the request stops it instead of
        // waiting out the stream. A pause is different: it is a yield, and the turn stays
        // runnable. The poll backs off while its answer stays the same — an idle stream must not
        // cost a read per interval for as long as the provider hangs — and returns to the fast
        // interval as soon as anything moves.
        let mut poll_delay = STREAM_CONTROL_POLL_MIN;
        let mut poll_at = tokio::time::Instant::now() + poll_delay;
        let mut observed: Option<TurnControl> = None;
        let mut cancel_deadline: Option<tokio::time::Instant> = None;
        let mut last_item_at = tokio::time::Instant::now();
        loop {
            let item = tokio::select! {
                item = stream.next() => item,
                _ = tokio::time::sleep_until(poll_at) => {
                    let control = ctx.backend.control_state(lease).await?;
                    poll_delay = if observed == Some(control) {
                        (poll_delay * 2).min(STREAM_CONTROL_POLL_MAX)
                    } else {
                        STREAM_CONTROL_POLL_MIN
                    };
                    observed = Some(control);
                    // Waiting out a cancel is not idle time: the grace deadline has to be noticed
                    // on time, so the fast interval stays while one is running.
                    if cancel.is_cancelled() {
                        poll_delay = STREAM_CONTROL_POLL_MIN;
                    }
                    poll_at = tokio::time::Instant::now() + poll_delay;
                    if control.cancellation_requested {
                        // Deliver the request into the invocation: the agent checks the signal at
                        // its phase boundaries and while a model call streams, so it ends the run
                        // as cancelled on its own and everything it committed stays consistent.
                        if !cancel.is_cancelled() {
                            cancel.cancel();
                            cancel_deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                        } else if cancel_deadline
                            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                        {
                            // The invocation is stuck where no checkpoint runs (a tool blocking
                            // on I/O). Stop waiting and let the ending below terminate the turn;
                            // the stuck effect itself is the executor's to cancel.
                            break;
                        }
                        continue;
                    }
                    if control.status == TurnStatus::Pausing {
                        if last_item_at.elapsed() >= PAUSE_GRACE {
                            // A dispatched effect that has not produced its result yet is still
                            // running inside this invocation. Yielding here would leave it
                            // dispatched without a result: the pause itself would turn the
                            // outcome Unknown. Let the effect finish first (its result resets
                            // `last_item_at`) and pause at the next boundary instead. The
                            // frame is re-read at most once per grace, never per poll.
                            let in_flight = match ctx.backend.frame(lease).await {
                                Ok(frame) => has_dispatched_in_flight(&frame),
                                Err(_) => false,
                            };
                            if in_flight {
                                last_item_at = tokio::time::Instant::now();
                            } else {
                                yielded = true;
                                break;
                            }
                        }
                        // A pause yields at the next boundary, never through a live model response:
                        // cutting the stream here would drop the assistant message the user is
                        // already watching — it never reaches the checkpoint, so the resumed run
                        // would produce it a second time. Only a stream that stopped producing
                        // chunks is cut loose.
                        continue;
                    }
                    continue;
                }
            };
            let Some(item) = item else { break };
            // Anything the stream produces means it is alive: ask again at the fast interval.
            last_item_at = tokio::time::Instant::now();
            poll_delay = STREAM_CONTROL_POLL_MIN;
            poll_at = tokio::time::Instant::now() + poll_delay;
            match item {
                Ok(event) => {
                    if let agentscope_core::event::AgentEvent::AgentResult(data) = &event {
                        reply = data
                            .fields
                            .get("reply")
                            .and_then(|value| serde_json::from_value(value.clone()).ok());
                    }
                    if let Ok(value) = serde_json::to_value(&event) {
                        ctx.publish(&value);
                    }
                }
                // The signal did its job: a cancelled run is an ending, not a failure, and the
                // reason is carried by the error itself instead of being inferred later from
                // the frame.
                Err(Error::Cancelled(_)) => {
                    invocation_cancelled = true;
                    break;
                }
                // A pause is the tick's yield, not a failure: the turn stays runnable and the
                // next tick continues from the step the loop had already opened.
                Err(Error::HostPaused) => {
                    yielded = true;
                    drain = true;
                    break;
                }
                // An interruption is a yield too, not a failure: the run stopped where a
                // resume can continue it, so the turn keeps its position and the next tick
                // carries on. Settling it here would turn a host's own interrupt into a
                // refusal on the client.
                Err(Error::Interrupted(_)) => {
                    yielded = true;
                    drain = true;
                    break;
                }
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            }
        }
        if drain {
            // A pause is reported through the same stream that carries the events, so whatever
            // the invocation produced just before it (a tool result that finished, a block end)
            // may still be buffered. Drain it before handing the turn back: a host rendering a
            // live stream must not see a tool call stuck at `InProgress` because the tick ended
            // a moment too early.
            while let Some(item) = stream.next().await {
                if let Ok(event) = item {
                    if let Ok(value) = serde_json::to_value(&event) {
                        ctx.publish(&value);
                    }
                }
            }
        }
        drop(stream);
        // A reconciled interruption is a *normal* reply carrying the interrupted reason: the run
        // stopped without failing, and the state already has the recovery message appended. The
        // turn keeps its position so the next tick continues it; settling here would answer the
        // prompt with the recovery text.
        let interrupted = reply
            .as_ref()
            .is_some_and(|reply| reply.generate_reason() == GenerateReason::Interrupted);
        // Control asked while this invocation ran is only *observed* here: a terminal status can
        // be written by the writer that holds the turn and by nobody else, so leaving it to the
        // next claimant would keep a cancelled turn `Cancelling` forever.
        //
        // A call the journal reported as *deferred* (the offload placeholder) left this turn for
        // a background runner: its record says `PENDING`, which blocks every terminal status,
        // and nothing in the turn can confirm the effect. Ask the executor what became of it
        // before reading the frame, so a finished effect can be applied and an unknowable one
        // ends the turn honestly instead of parking it.
        let frame = resolve_offloaded_effects(ctx).await?;
        let cancelled = frame.turn.cancellation_requested || invocation_cancelled;
        let paused = frame.turn.status == TurnStatus::Pausing || yielded || interrupted;
        // A turn that is about to end cannot keep an effect in flight: a terminal commit is
        // refused while any tool record is unsettled, and that refusal ("External operations
        // are not settled") used to fail the whole turn and stop the conversation until the
        // user sent another message. Whatever no executor could confirm is concluded here so
        // the ending is written and the conversation keeps going.
        let frame = if cancelled || paused {
            frame
        } else {
            conclude_unsettled_effects(ctx, frame).await?
        };

        // Unknown outcomes are not a reason to refuse a finished answer when the model has
        // seen them: the turn reports success with warnings naming the calls. An outcome the
        // model was never shown (an offloaded effect that turned `Unknown` after the answer)
        // yields instead: the state carries a notice naming the calls and the next tick lets
        // the model answer for them (retry what is safe, or tell the user what is unconfirmed).
        let unknown_tools: Vec<&ToolExecution> = if cancelled || paused {
            Vec::new()
        } else {
            frame
                .tools
                .iter()
                .filter(|tool| {
                    tool.result.as_ref().map(|result| result.state) == Some(ExecutionState::Unknown)
                })
                .collect()
        };
        let mut warnings: Vec<Value> = Vec::new();
        let mut acknowledged: Vec<String> = Vec::new();
        let mut unseen_tools: Vec<&ToolExecution> = Vec::new();
        let mut awaiting_unknown = false;
        if failure.is_none() && !unknown_tools.is_empty() {
            match &seen_unknown_calls {
                Some(seen) => {
                    unseen_tools = unknown_tools
                        .iter()
                        .copied()
                        .filter(|tool| !seen.contains(&tool.request.call.call_id))
                        .collect();
                    if unseen_tools.is_empty() {
                        if reply.is_some() {
                            for tool in &unknown_tools {
                                acknowledged.push(tool.request.execution_id.clone());
                                warnings.push(tool_warning(tool));
                            }
                        }
                    } else {
                        awaiting_unknown = true;
                    }
                }
                // No native state to show anything to a model: keep the old honest refusal.
                None => {
                    let calls: Vec<&str> = unknown_tools
                        .iter()
                        .map(|tool| tool.request.execution_id.as_str())
                        .collect();
                    failure = Some(format!("{UNKNOWN_OUTCOME} Calls: {}.", calls.join(", ")));
                }
            }
        }

        // Commit what the invocation recorded but did not flush — the step it opened just before
        // the pause — and seal the run. The next tick resumes from the committed position, not a
        // buffered one.
        let mut state = agent
            .agent()
            .and_then(|react| react.state_handle().lock().ok().map(|state| state.clone()));
        if awaiting_unknown {
            match state.as_mut() {
                // A pending tool call gets its synthetic answer folded in by the next tick; a
                // notice there would sit between a tool call and its answer. A finished reply
                // has no pending call, so the notice is what puts the unknown in front of the
                // model.
                Some(state) if crate::tool_facts::pending_calls(state).is_empty() => {
                    append_unknown_outcome_notice(state, &unseen_tools);
                }
                Some(_) => {}
                None => {
                    // Without native state nothing can carry the notice into the next tick:
                    // keep the honest failure instead of parking the turn forever.
                    awaiting_unknown = false;
                    let calls: Vec<&str> = unknown_tools
                        .iter()
                        .map(|tool| tool.request.execution_id.as_str())
                        .collect();
                    failure = Some(format!("{UNKNOWN_OUTCOME} Calls: {}.", calls.join(", ")));
                }
            }
        }
        if !warnings.is_empty() {
            if let Some(message) = reply.as_mut() {
                message.metadata.insert(
                    agentscope_durable::TURN_WARNINGS_KEY.to_string(),
                    serde_json::json!(warnings),
                );
            }
        }
        // Close the native run with the status this invocation really reached: a host renders
        // the journal, and a run it never sees ending is indistinguishable from one that hung.
        // The recorder does not write these facts on its own (only a call that owns its recorder
        // does), so the tick that supplies it has to.
        let (status, detail) = if cancelled {
            ("cancelled", None)
        } else if paused || awaiting_unknown {
            ("suspended", None)
        } else if let Some(message) = failure.as_deref() {
            ("failed", Some(message))
        } else if let Some(reply) = reply.as_ref() {
            recorder.result(Some(reply)).map_err(convert)?;
            ("completed", None)
        } else {
            ("failed", Some(NO_REPLY))
        };
        match state {
            Some(state) => recorder
                .finish_with_error(&state, status, detail)
                .await
                .map_err(convert)?,
            // Without a native state there is nothing to snapshot; still flush what the run
            // recorded so the next tick's position is committed.
            None => {
                recorder.flush().await.map_err(convert)?;
                recorder.close().await;
            }
        }
        // The recorder owns the lease heartbeat; stopping it also leaves the borrowed lease in
        // place for the runtime that handed it over.
        journal.detach_lease();

        if cancelled {
            // The turn is being stopped while effects are still in flight. A cancelled turn can
            // only be written once its effects are settled, and the executor is the one that
            // knows whether one finished before the request landed.
            let frame = ctx.backend.frame(&ctx.lease).await?;
            settle_cancelled_effects(ctx, &frame).await;
            return self
                .settle(ctx, TurnStatus::Cancelled, Value::Null, None)
                .await;
        }
        // A pause is the runtime's to complete when the lease is handed back; settling the reply
        // here would overwrite the pause the host asked for.
        if paused || awaiting_unknown {
            return Ok(());
        }
        if let Some(message) = failure {
            return self
                .settle(ctx, TurnStatus::Failed, Value::Null, Some(message))
                .await;
        }
        let reply = reply.ok_or_else(|| DurableError::invalid(NO_REPLY))?;
        let output = serde_json::to_value(&reply)?;
        if acknowledged.is_empty() {
            self.settle(ctx, TurnStatus::Succeeded, output, None).await
        } else {
            agentscope_durable::harness_adapter::settle_turn_acknowledging(
                ctx.backend.as_ref(),
                &ctx.lease,
                TurnStatus::Succeeded,
                output,
                None,
                acknowledged,
            )
            .await
        }
    }
}

/// Asks the executor what became of the calls this turn handed off to a background runner.
///
/// The offload placeholder is recorded as a non-terminal result (`SUSPENDED` in the journal,
/// `PENDING` on the turn), so the effect left the turn while its record still says "in flight".
/// Such a record blocks every terminal status, and no part of the turn can confirm the effect
/// itself, so the executor is the only authority on it: its answer is accepted as the result
/// (`SUCCEEDED`/`FAILED` end the turn with what really happened; an answer the executor cannot
/// give is recorded as `UNKNOWN`, which keeps the turn from claiming success it cannot prove).
/// The frame is re-read only when a result was accepted.
///
/// Whether a tool this turn dispatched is still running inside the invocation.
///
/// A tool only gets `attempted` when its dispatch was committed, and a result only once the
/// effect reported one, so `attempted && result.is_none()` is the effect a pause would
/// otherwise abandon mid-flight. A deferred (offloaded) call already carries its placeholder
/// result and is settled through its executor instead.
fn has_dispatched_in_flight(frame: &agentscope_durable::Frame) -> bool {
    frame
        .tools
        .iter()
        .any(|tool| tool.dispatch_attempted && tool.result.is_none())
}

async fn resolve_offloaded_effects(ctx: &HarnessContext) -> Result<agentscope_durable::Frame> {
    let mut frame = ctx.backend.frame(&ctx.lease).await?;
    let deferred: Vec<agentscope_durable::ExecutionRequest> = frame
        .tools
        .iter()
        .filter(|tool| {
            tool.result.as_ref().map(|result| result.state) == Some(ExecutionState::Pending)
        })
        .map(|tool| tool.request.clone())
        .collect();
    if deferred.is_empty() {
        return Ok(frame);
    }
    // Nothing registered can be re-queried, and every pending call has a registered executor:
    // there is no answer to collect, so skip the walk over the thread's tool history.
    if !ctx.executors.supports_lookup_by_execution_id()
        && deferred
            .iter()
            .all(|request| ctx.executors.resolve(&request.call.executor).is_some())
    {
        return Ok(frame);
    }
    let mut accepted = false;
    for request in deferred {
        let Some(executor) = ctx.executors.resolve(&request.call.executor) else {
            // A call bound to an executor this host never registered cannot be answered; the
            // effect is unknown, never a success the host cannot prove.
            let result = ExecutionResult::unknown(format!(
                "No executor is registered under `{}`",
                request.call.executor
            ));
            ctx.backend
                .accept_result(&ctx.lease.thread, &request.execution_id, result)
                .await?;
            accepted = true;
            continue;
        };
        if !executor.capabilities().lookup_by_execution_id {
            continue;
        }
        let result = match executor.query(&request).await {
            Ok(result) => result,
            Err(error) => {
                // An executor that cannot answer is the same case as one that answers nothing:
                // the effect stays unknown rather than being claimed either way.
                tracing::warn!(
                    execution = %request.execution_id,
                    %error,
                    "the executor could not report an offloaded effect"
                );
                ExecutionResult::unknown(format!(
                    "The executor did not report the outcome of this call: {error}"
                ))
            }
        };
        if matches!(
            result.state,
            ExecutionState::Pending | ExecutionState::Running
        ) {
            // Still running: the answer is not in yet, and a terminal status cannot be written.
            continue;
        }
        ctx.backend
            .accept_result(&ctx.lease.thread, &request.execution_id, result)
            .await?;
        accepted = true;
    }
    if accepted {
        frame = ctx.backend.frame(&ctx.lease).await?;
    }
    Ok(frame)
}

/// Concludes every effect the turn still holds in flight so its ending can be written.
///
/// A terminal commit is refused while a tool record is unsettled: a `PENDING`/`RUNNING`
/// result no executor could confirm, an intent that never left the runtime, or a dispatch
/// without a result. That refusal used to fail the whole turn with `External operations are
/// not settled`, and the conversation stopped until the user sent another message. What is
/// left is concluded here instead: a call that was never dispatched is `Cancelled` (nothing
/// ran), a dispatched call whose outcome is unknown is `Unknown` (it may or may not have
/// happened), which the ordinary unknown-outcome path then reports to the model.
async fn conclude_unsettled_effects(
    ctx: &HarnessContext,
    frame: agentscope_durable::Frame,
) -> Result<agentscope_durable::Frame> {
    let mut accepted = false;
    for tool in frame.tools.iter() {
        if tool
            .result
            .as_ref()
            .is_some_and(|result| result.state.concluded())
        {
            continue;
        }
        let result = if tool.dispatch_attempted {
            ExecutionResult::unknown(UNSETTLED_OUTCOME_MESSAGE)
        } else {
            ExecutionResult {
                state: ExecutionState::Cancelled,
                handle: None,
                result: Value::Null,
                error: Some(UNDISPATCHED_OUTCOME_MESSAGE.to_string()),
            }
        };
        match ctx
            .backend
            .accept_result(&ctx.lease.thread, &tool.request.execution_id, result)
            .await
        {
            Ok(_) => accepted = true,
            // Losing the race to another writer is not a reason to fail the ending.
            Err(error) => tracing::debug!(
                execution = %tool.request.execution_id,
                %error,
                "cannot conclude the unsettled effect"
            ),
        }
    }
    if accepted {
        ctx.backend.frame(&ctx.lease).await
    } else {
        Ok(frame)
    }
}

/// Settles the effects a cancelled turn still holds in flight.
///
/// A terminal status is refused while any effect is unsettled, and a turn stopped by a cancel
/// has no invocation left to finish them. The executor is asked first — an effect that finished
/// before the request landed is a fact worth keeping — and whatever is still in flight is
/// recorded as cancelled: the turn's own record says the host stopped waiting, while the
/// background runner keeps going and delivers its result as a notification.
async fn settle_cancelled_effects(ctx: &HarnessContext, frame: &agentscope_durable::Frame) {
    for tool in frame.tools.iter().filter(|tool| {
        !tool
            .result
            .as_ref()
            .is_some_and(|result| result.state.concluded())
    }) {
        let mut confirmed = None;
        if let Some(executor) = ctx.executors.resolve(&tool.request.call.executor) {
            if executor.capabilities().lookup_by_execution_id {
                if let Ok(answered) = executor.query(&tool.request).await {
                    // Only an answer that really happened is worth keeping; "cannot tell" is
                    // what the cancel itself resolves.
                    if answered.state.terminal() {
                        confirmed = Some(answered);
                    }
                }
            }
        }
        let result = confirmed.unwrap_or(ExecutionResult {
            state: ExecutionState::Cancelled,
            handle: tool
                .result
                .as_ref()
                .and_then(|result| result.handle.clone()),
            result: Value::Null,
            error: Some("The turn was cancelled before the effect reported".to_string()),
        });
        if let Err(error) = ctx
            .backend
            .accept_result(&ctx.lease.thread, &tool.request.execution_id, result)
            .await
        {
            // Losing the race to another writer is not a reason to fail the ending.
            tracing::debug!(
                execution = %tool.request.execution_id,
                %error,
                "cannot record the cancelled effect"
            );
        }
    }
}

/// Answers the delegate/fork calls a turn is about to run.
///
/// The call is recorded exactly like a local tool (intent, dispatch, result), but the effect is
/// the durable backend's: it creates the child thread and admits its first turn. The result is
/// committed here, before the agent starts, so core sees a settled call and never runs it.
pub(crate) async fn run_delegations(
    backend: &dyn SessionBackend,
    lease: &Lease,
    state: Option<&AgentState>,
    catalog: Option<&dyn ToolCatalog>,
    prefix: &str,
) -> Result<bool> {
    let Some(state) = state else {
        return Ok(false);
    };
    let calls = crate::tool_facts::pending_calls_where(state, |call| {
        delegation_kind(&call.name, prefix).is_some() && delegation_shape(call)
    });
    if calls.is_empty() {
        return Ok(false);
    }

    let frame = backend.frame(lease).await?;
    let mut intents = Vec::with_capacity(calls.len());
    for call in &calls {
        intents.push(crate::tool_facts::tool_call(call, catalog).map_err(convert)?);
    }
    let mut commit = agentscope_durable::Commit::new(
        format!("delegation:{}:{}", lease.turn_id, frame.turn.revision),
        frame.turn.revision,
        TurnStatus::Running,
    );
    commit.tools = intents;
    backend.commit(lease, commit).await?;

    for call in &calls {
        let execution_id = crate::tool_facts::execution_id(&lease.turn_id, &call.id);
        backend.begin_dispatch(lease, &execution_id).await?;
        let result = match delegate_once(backend, lease, call, &execution_id, prefix).await {
            Ok(outcome) => ExecutionResult::succeeded(outcome),
            // A delegation that cannot be recorded must not fall through to the local tool: the
            // failure is the call's outcome, and the turn keeps a durable record of it.
            Err(error) => ExecutionResult {
                state: ExecutionState::Failed,
                handle: None,
                result: Value::Null,
                error: Some(error.to_string()),
            },
        };
        backend
            .accept_result(&lease.thread, &execution_id, result)
            .await?;
    }
    Ok(true)
}

fn delegation_kind<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    match name.strip_prefix(prefix)? {
        "delegate" => Some("delegate"),
        "fork" => Some("fork"),
        _ => None,
    }
}

/// Whether the call carries the arguments a delegation needs. A same-named local tool whose
/// input does not look like a delegation is left to the local executor instead of being
/// recorded as a failed delegation.
fn delegation_shape(call: &ToolUseBlock) -> bool {
    call.input.get("agent").and_then(Value::as_str).is_some()
        && call
            .input
            .get("definition")
            .and_then(Value::as_str)
            .is_some()
}

async fn delegate_once(
    backend: &dyn SessionBackend,
    lease: &Lease,
    call: &ToolUseBlock,
    request_id: &str,
    prefix: &str,
) -> Result<Value> {
    let arguments = serde_json::to_value(&call.input).map_err(|error| {
        DurableError::invalid(format!("Cannot decode delegation arguments: {error}"))
    })?;
    let thread_id = arguments
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| agentscope_durable::child_thread_id(&lease.thread, request_id));
    let harness = arguments
        .get("agent")
        .and_then(Value::as_str)
        .ok_or_else(|| DurableError::invalid("A delegation requires `agent`"))?;
    let definition = arguments
        .get("definition")
        .and_then(Value::as_str)
        .ok_or_else(|| DurableError::invalid("A delegation requires `definition`"))?;
    let binding = agentscope_durable::ThreadBinding::new(harness, definition, STATE_VERSION)?;
    let key = agentscope_durable::ThreadKey::new(lease.thread.session.clone(), thread_id)?;
    let child = agentscope_durable::ThreadSpec { key, binding };
    let input = arguments.get("input").cloned().unwrap_or(Value::Null);
    match delegation_kind(&call.name, prefix) {
        Some("fork") => {
            let view =
                agentscope_durable::fork_thread(backend, &lease.thread, request_id, child).await?;
            Ok(serde_json::json!({ "threadId": view.definition.key.thread_id }))
        }
        Some("delegate") => {
            let executor = agentscope_durable::DelegationExecutor::new(backend, lease);
            let view = executor
                .delegate(
                    request_id,
                    request_id,
                    agentscope_durable::DelegationTarget::new(child, input),
                )
                .await?;
            let link = view
                .child
                .ok_or_else(|| DurableError::invalid("The delegation created no child"))?;
            Ok(serde_json::json!({
                "threadId": link.thread.thread_id,
                "turnId": link.turn_id
            }))
        }
        _ => Err(DurableError::invalid("Not a delegation tool")),
    }
}

/// Puts the partial output of a model call that never ended back into the context.
///
/// The checkpoint the run resumes from was written before the call, so replaying it would
/// regenerate the answer from scratch and discard the text the client already rendered. The
/// partial output therefore becomes the assistant message that call was producing, and the run
/// asks the model again with its own partial answer in context (#4218).
fn resume_interrupted_output(state: &mut AgentState, output: &InterruptedOutput) {
    let already_injected = state.context().iter().any(|msg| {
        msg.metadata()
            .get(INTERRUPTED_CALL_KEY)
            .and_then(Value::as_str)
            == Some(output.call_id.as_str())
    });
    if already_injected {
        return;
    }
    let mut blocks: Vec<ContentBlock> = Vec::new();
    if !output.thinking.is_empty() {
        blocks.push(ContentBlock::Thinking(ThinkingBlock::new(
            output.thinking.clone(),
        )));
    }
    if !output.text.is_empty() {
        blocks.push(ContentBlock::Text(TextBlock::new(output.text.clone())));
    }
    if blocks.is_empty() {
        return;
    }
    let message = Msg::builder()
        .role(MsgRole::Assistant)
        .content(blocks)
        .metadata_entry(INTERRUPTED_CALL_KEY, Value::String(output.call_id.clone()))
        .build();
    state.context_mut().push(message);
}

/// Answers the tool calls the turn already holds a result for.
///
/// The journal and the checkpoint are written by different commits: a batch that records
/// `tool/result` and no state event keeps the previous checkpoint
/// (`BackendThreadJournal`), so the committed context still shows the call as unanswered while
/// its effect is already committed on the turn. Core decides what to act on from the state
/// alone, and a repeated dispatch record is deduplicated without stopping the local side effect
/// — so the resumed run would execute that tool a second time. Folding the known results back
/// in before the invocation starts is what prevents the duplicate.
fn answer_known_tool_results(state: &mut AgentState, tools: &[ToolExecution]) {
    let pending = crate::tool_facts::pending_calls(state);
    if pending.is_empty() {
        return;
    }
    let mut blocks: Vec<ContentBlock> = Vec::new();
    for call in pending {
        let Some(tool) = tools
            .iter()
            .find(|tool| tool.request.call.call_id == call.id)
        else {
            continue;
        };
        let Some(result) = &tool.result else { continue };
        if !result.state.concluded() {
            continue;
        }
        blocks.push(tool_result_block(&call, result));
    }
    if blocks.is_empty() {
        return;
    }
    state
        .context_mut()
        .push(Msg::builder().role(MsgRole::Tool).content(blocks).build());
}

/// Rebuilds the native result block a durable result was derived from.
fn tool_result_block(call: &ToolUseBlock, result: &ExecutionResult) -> ContentBlock {
    let content = serde_json::from_value::<Vec<ContentBlock>>(result.result.clone())
        .ok()
        .filter(|blocks| !blocks.is_empty())
        .unwrap_or_else(|| {
            vec![ContentBlock::Text(TextBlock::new(
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "The tool ran in an earlier attempt.".to_string()),
            ))]
        });
    let state = match result.state {
        ExecutionState::Succeeded => ToolResultState::Success,
        ExecutionState::Failed => ToolResultState::Error,
        ExecutionState::Cancelled => ToolResultState::Denied,
        // Unknown and the in-flight states are never applied; an answer they cannot give is an
        // interruption, which is what keeps core from running the call again.
        _ => ToolResultState::Interrupted,
    };
    ContentBlock::ToolResult(ToolResultBlock::new(&call.id, &call.name, content).with_state(state))
}

/// Call ids of unknown tool outcomes the model has been (or is about to be) shown.
///
/// A committed tool result block in the `Interrupted` state is exactly what `result_of` maps
/// to `Unknown`: having one in context means the model saw the outcome's uncertainty. The
/// synthetic notice appended when an unknown first appears names its calls in metadata, so a
/// tick where the model was told about outcomes with no committed result block (an offloaded
/// effect that resolved to `Unknown` after the reply) sees them as shown too.
fn unknown_outcomes_seen(state: &AgentState) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    for message in state.context() {
        for block in message.tool_result_blocks() {
            if block.state == ToolResultState::Interrupted {
                if let Some(call_id) = &block.id {
                    seen.insert(call_id.clone());
                }
            }
        }
        if let Some(Value::Array(named)) = message.metadata().get(UNKNOWN_OUTCOME_NOTICE_KEY) {
            seen.extend(named.iter().filter_map(Value::as_str).map(str::to_string));
        }
    }
    seen
}

/// Puts the unknown calls a final reply did not see in front of the model.
///
/// The turn yields instead of settling: the next tick resumes from this state, sees the
/// notice, and answers for the unconfirmed calls — retrying what is safe or telling the user
/// what is still unknown. The synthetic marker keeps renderers from showing it as a user
/// message.
fn append_unknown_outcome_notice(state: &mut AgentState, unknown: &[&ToolExecution]) {
    if unknown.is_empty() {
        return;
    }
    let calls: BTreeSet<&str> = unknown
        .iter()
        .map(|tool| tool.request.call.call_id.as_str())
        .collect();
    let already = state.context().iter().any(|message| {
        message
            .metadata()
            .get(UNKNOWN_OUTCOME_NOTICE_KEY)
            .and_then(Value::as_array)
            .is_some_and(|named| {
                let named: BTreeSet<&str> = named.iter().filter_map(Value::as_str).collect();
                calls.is_subset(&named)
            })
    });
    if already {
        return;
    }
    let listed = unknown
        .iter()
        .map(|tool| {
            format!(
                "- {} (callId: {}, executionId: {})",
                tool.request.call.name, tool.request.call.call_id, tool.request.execution_id
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!(
        "[system note] 以下工具调用的执行结果未能确认（可能已执行，也可能没有执行），请先不要假设它们成功或失败：\n{listed}\n在给出最终答复前：对确认安全、幂等的操作可以重试；否则请直接告诉用户哪些调用结果未确认、建议如何核实，避免重复执行可能有副作用的操作。"
    );
    let message = Msg::builder()
        .role(MsgRole::User)
        .content(vec![ContentBlock::Text(TextBlock::new(text))])
        .metadata_entry(Msg::METADATA_SYNTHETIC, Value::Bool(true))
        .metadata_entry(UNKNOWN_OUTCOME_NOTICE_KEY, serde_json::json!(calls))
        .build();
    state.context_mut().push(message);
}

/// The warning a settled reply carries for one unknown tool outcome.
fn tool_warning(tool: &ToolExecution) -> Value {
    let mut warning = serde_json::json!({
        "kind": "unknown_tool_outcome",
        "callId": tool.request.call.call_id,
        "toolName": tool.request.call.name,
        "executionId": tool.request.execution_id,
    });
    if let Some(error) = tool
        .result
        .as_ref()
        .and_then(|result| result.error.as_deref())
        .filter(|error| !error.is_empty())
    {
        warning["message"] = Value::String(error.to_string());
    }
    warning
}

/// The identity of the invocation this tick owns.
///
/// It is deterministic per lease (one run per claim), which is what the execution host needs to
/// name its finalization fact: a replay of the same lease deduplicates instead of writing twice.
fn invocation_id(lease: &Lease) -> String {
    format!("invoke:{}:{}", lease.turn_id, lease.epoch)
}

/// Stops the core loop once the tick's one model call is spent.
///
/// The loop reports a `Model` boundary immediately before every model call, so the second one is
/// where the tick yields. Pausing *there* (rather than at the next reasoning boundary) is what
/// keeps the iteration budget advancing: the loop has already opened the new step, so the
/// committed position names the iteration the next tick resumes at instead of repeating one.
struct TickBudget {
    inner: Arc<AgentScopeExecutionHost>,
    model_calls: AtomicUsize,
}

impl TickBudget {
    fn new(inner: Arc<AgentScopeExecutionHost>) -> Self {
        Self {
            inner,
            model_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl AgentExecutionHost for TickBudget {
    async fn before_boundary(
        &self,
        boundary: ExecutionBoundary,
        context: &RuntimeContext,
        state: &mut AgentState,
    ) -> CoreResult<()> {
        // The host still runs every boundary: a cancelled or re-fenced turn pauses here anyway,
        // and the acting boundary is what logs a call before it runs.
        self.inner.before_boundary(boundary, context, state).await?;
        if boundary == ExecutionBoundary::Model
            && self.model_calls.fetch_add(1, Ordering::SeqCst) >= MODEL_CALLS_PER_TICK
        {
            // A pause, not a failure: the turn stays runnable and the next tick continues.
            return Err(Error::HostPaused);
        }
        Ok(())
    }

    fn resume_result(&self) -> Option<Msg> {
        self.inner.resume_result()
    }

    async fn finish<'a>(
        &'a self,
        context: &RuntimeContext,
        result: &Msg,
        continuation: FinishContinuation<'a>,
    ) -> CoreResult<()> {
        self.inner.finish(context, result, continuation).await
    }
}

/// Maps the turn's admitted input to the messages this invocation runs with.
///
/// `null` is a wakeup (no prompt), a string is user text, and an object is either a serialized
/// `Msg` (it has a `role`) or `{ "text": ... }` — the shape `DurableSession::submit` callers
/// already use.
fn input_messages(input: &Value) -> Result<Vec<Msg>> {
    match input {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![Msg::user(text.clone())]),
        Value::Object(map) => {
            if map.contains_key("role") {
                Ok(vec![serde_json::from_value::<Msg>(input.clone())?])
            } else if let Some(text) = map.get("text").and_then(Value::as_str) {
                Ok(vec![Msg::user(text)])
            } else {
                Err(DurableError::invalid(
                    "The turn input carries neither a message nor text",
                ))
            }
        }
        other => Err(DurableError::invalid(format!(
            "The turn input is not a message: {other}"
        ))),
    }
}

fn convert(error: Error) -> DurableError {
    DurableError::invalid(format!("{error}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use agentscope_core::journal::InterruptedOutput;
    use agentscope_core::message::{
        ContentBlock, Msg, MsgRole, TextBlock, ToolResultState, ToolUseBlock,
    };
    use agentscope_core::state::AgentState;
    use agentscope_durable::backend::TxnBackend;
    use agentscope_durable::executor::{Executor, ExecutorCapabilities, ExecutorRegistry};
    use agentscope_durable::harness_adapter::{settle_turn, settle_turn_acknowledging};
    use agentscope_durable::types::*;
    use agentscope_durable::{ExecutionState, Result, SessionBackend};
    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::{
        answer_known_tool_results, append_unknown_outcome_notice, conclude_unsettled_effects,
        has_dispatched_in_flight, resolve_offloaded_effects, resume_interrupted_output,
        run_delegations, settle_cancelled_effects, unknown_outcomes_seen, HarnessContext,
        INTERRUPTED_CALL_KEY, STATE_VERSION,
    };

    fn state_with_tool_call(call_id: &str) -> AgentState {
        let mut state = AgentState::default();
        state.context_mut().push(Msg::text(MsgRole::User, "run it"));
        let input = json!({ "cmd": "ls" })
            .as_object()
            .cloned()
            .expect("object input");
        let call = ToolUseBlock::new(call_id, "shell_execute", input);
        state.context_mut().push(
            Msg::builder()
                .role(MsgRole::Assistant)
                .content(vec![ContentBlock::ToolUse(call)])
                .build(),
        );
        state
    }

    fn state_with_delegate_call(call_id: &str) -> AgentState {
        let mut state = AgentState::default();
        state
            .context_mut()
            .push(Msg::text(MsgRole::User, "delegate it"));
        let input = json!({
            "threadId": "child-1",
            "agent": "sub",
            "definition": "def-2",
            "input": { "task": "go" }
        })
        .as_object()
        .cloned()
        .expect("object input");
        let call = ToolUseBlock::new(call_id, "delegate", input);
        state.context_mut().push(
            Msg::builder()
                .role(MsgRole::Assistant)
                .content(vec![ContentBlock::ToolUse(call)])
                .build(),
        );
        state
    }

    #[tokio::test]
    async fn a_delegate_call_without_the_shape_is_left_to_the_local_tool() {
        let (backend, lease) = bare_turn().await;
        let mut state = AgentState::default();
        state
            .context_mut()
            .push(Msg::text(MsgRole::User, "delegate it"));
        let input = json!({ "task": "go" })
            .as_object()
            .cloned()
            .expect("object input");
        let call = ToolUseBlock::new("call-1", "delegate", input);
        state.context_mut().push(
            Msg::builder()
                .role(MsgRole::Assistant)
                .content(vec![ContentBlock::ToolUse(call)])
                .build(),
        );
        assert!(
            !run_delegations(backend.as_ref(), &lease, Some(&state), None, "")
                .await
                .expect("delegate")
        );
        assert!(backend.frame(&lease).await.expect("frame").tools.is_empty());
    }

    #[test]
    fn the_default_delegation_prefix_is_namespaced() {
        let adapter = super::AgentScopeHarnessAdapter::new(|| panic!("never builds"));
        assert_eq!(adapter.delegation_prefix, "durable_");
    }

    #[test]
    fn an_interrupted_model_call_is_put_back_once() {
        let mut state = AgentState::default();
        let output = InterruptedOutput {
            call_id: "call-1".to_string(),
            text: "partial answer".to_string(),
            thinking: "step".to_string(),
            model: String::new(),
            purpose: String::new(),
        };

        resume_interrupted_output(&mut state, &output);
        assert_eq!(state.context().len(), 1);
        let message = &state.context()[0];
        assert_eq!(message.role(), MsgRole::Assistant);
        assert!(matches!(message.content()[0], ContentBlock::Thinking(_)));
        assert!(matches!(message.content()[1], ContentBlock::Text(_)));
        assert_eq!(
            message
                .metadata()
                .get(INTERRUPTED_CALL_KEY)
                .and_then(Value::as_str),
            Some("call-1")
        );

        // A second resume of the same call must not append a second copy: the marker is what
        // keeps a crash after a resume from flooding the context.
        resume_interrupted_output(&mut state, &output);
        assert_eq!(state.context().len(), 1);
    }

    /// A turn with no tool facts yet: the delegation path records its own intent.
    async fn bare_turn() -> (Arc<TxnBackend>, Lease) {
        let backend = Arc::new(TxnBackend::in_memory());
        let key = SessionKey::new("ns", "session").expect("session key");
        backend
            .create(SessionSpec {
                key: key.clone(),
                primary_binding: ThreadBinding::new("harness-a", "def-1", STATE_VERSION)
                    .expect("binding"),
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
            .claim(&thread, "owner-a", Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("a claimable turn");
        backend.prepare_run(&lease, "req-1").await.expect("run");
        (backend, lease)
    }

    #[tokio::test]
    async fn a_delegate_call_is_settled_before_the_agent_runs() {
        let (backend, lease) = bare_turn().await;
        let state = state_with_delegate_call("call-1");
        assert!(
            run_delegations(backend.as_ref(), &lease, Some(&state), None, "")
                .await
                .expect("delegate")
        );

        let frame = backend.frame(&lease).await.expect("frame");
        assert_eq!(frame.tools.len(), 1, "the intent is recorded exactly once");
        let tool = &frame.tools[0];
        assert_eq!(
            tool.result.as_ref().map(|result| result.state),
            Some(ExecutionState::Succeeded)
        );
        let link = tool
            .delegation
            .as_ref()
            .expect("the parent link is recorded");
        assert_eq!(link.thread.thread_id, "child-1");
        backend
            .thread(&link.thread)
            .await
            .expect("the child thread exists");
    }

    #[tokio::test]
    async fn a_delegate_call_answers_the_same_child_twice() {
        let (backend, lease) = bare_turn().await;
        let state = state_with_delegate_call("call-1");
        run_delegations(backend.as_ref(), &lease, Some(&state), None, "")
            .await
            .expect("first delegate");
        let first = backend.frame(&lease).await.expect("frame").tools[0]
            .delegation
            .clone()
            .expect("link");

        run_delegations(backend.as_ref(), &lease, Some(&state), None, "")
            .await
            .expect("replayed delegate");
        let second = backend.frame(&lease).await.expect("frame").tools[0]
            .delegation
            .clone()
            .expect("link");
        assert_eq!(second, first, "a replayed call keeps its child");
    }

    fn execution(call_id: &str, state: ExecutionState) -> ToolExecution {
        let thread = ThreadKey::new(
            SessionKey::new("ns", "session").expect("session key"),
            "main",
        )
        .expect("thread key");
        let call =
            ToolCall::new(call_id, "local", "shell_execute", json!({ "cmd": "ls" })).expect("call");
        let request = ExecutionRequest::new(format!("turn-1:{call_id}"), thread, "turn-1", call)
            .expect("execution request");
        ToolExecution {
            request,
            dispatch_attempted: true,
            result: Some(ExecutionResult {
                state,
                handle: None,
                result: json!([{ "type": "text", "text": "listed" }]),
                error: None,
            }),
            applied: false,
            applied_at: None,
            delegation: None,
        }
    }

    /// The stale-checkpoint case: the journal holds a result the checkpoint does not.
    #[test]
    fn a_committed_result_answers_a_call_the_checkpoint_still_shows_as_pending() {
        let mut state = state_with_tool_call("call-1");
        assert_eq!(
            crate::tool_facts::pending_calls(&state).len(),
            1,
            "the fixture starts with the call unanswered"
        );

        answer_known_tool_results(
            &mut state,
            &[execution("call-1", ExecutionState::Succeeded)],
        );

        assert!(
            crate::tool_facts::pending_calls(&state).is_empty(),
            "the call must be answered, or core would run it a second time"
        );
        let answers: Vec<&ContentBlock> = state
            .context()
            .iter()
            .flat_map(|message| message.content().iter())
            .filter(|block| matches!(block, ContentBlock::ToolResult(_)))
            .collect();
        assert_eq!(answers.len(), 1);
        let ContentBlock::ToolResult(result) = answers[0] else {
            unreachable!("filtered above")
        };
        assert_eq!(result.id.as_deref(), Some("call-1"));
        assert_eq!(result.state, ToolResultState::Success);
        assert_eq!(
            result.output,
            vec![ContentBlock::Text(TextBlock::new("listed"))]
        );
    }

    #[test]
    fn a_call_without_a_committed_result_stays_pending() {
        let mut state = state_with_tool_call("call-1");
        let mut pending = execution("call-2", ExecutionState::Succeeded);
        pending.request.call.call_id = "call-2".to_string();
        answer_known_tool_results(&mut state, &[pending]);
        assert_eq!(
            crate::tool_facts::pending_calls(&state).len(),
            1,
            "a result of a different call must not answer this one"
        );
    }

    /// An offloaded call: the placeholder result is `PENDING`, which blocks every terminal
    /// status until the executor says what became of the effect.
    async fn offloaded_turn(state: ExecutionState) -> (Arc<TxnBackend>, Lease) {
        offloaded_turn_with(state, "local").await
    }

    async fn offloaded_turn_with(
        state: ExecutionState,
        executor: &str,
    ) -> (Arc<TxnBackend>, Lease) {
        let backend = Arc::new(TxnBackend::in_memory());
        let key = SessionKey::new("ns", "session").expect("session key");
        backend
            .create(SessionSpec {
                key: key.clone(),
                primary_binding: ThreadBinding::new("harness-a", "def-1", STATE_VERSION)
                    .expect("binding"),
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
            .claim(&thread, "owner-a", Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("a claimable turn");
        backend.prepare_run(&lease, "req-1").await.expect("run");
        let frame = backend.frame(&lease).await.expect("frame");
        let call = ToolCall::new("call-1", executor, "shell_execute", json!({ "cmd": "ls" }))
            .expect("call");
        let mut intent = Commit::new("intent", frame.turn.revision, TurnStatus::Running);
        // A result may only be applied together with the native state that observed it.
        intent.checkpoint = crate::checkpoint::encode(&AgentState::default()).expect("checkpoint");
        intent.tools = vec![call];
        backend.commit(&lease, intent).await.expect("tool intent");
        let execution_id = format!("{}:call-1", lease.turn_id);
        backend
            .begin_dispatch(&lease, &execution_id)
            .await
            .expect("dispatch");
        backend
            .accept_result(
                &thread,
                &execution_id,
                ExecutionResult {
                    state,
                    handle: None,
                    result: Value::Null,
                    error: None,
                },
            )
            .await
            .expect("placeholder result");
        (backend, lease)
    }

    /// Answers with a fixed result, like a host whose lookup knows the effect's fate.
    struct FixedExecutor {
        answer: ExecutionResult,
        lookups: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Executor for FixedExecutor {
        fn capabilities(&self) -> ExecutorCapabilities {
            ExecutorCapabilities {
                lookup_by_execution_id: true,
                idempotent_start: false,
                cancellation: false,
            }
        }

        async fn start(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
            Ok(ExecutionResult::unknown("not dispatched here"))
        }

        async fn query(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
            self.lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.answer.clone())
        }
    }

    async fn context(
        backend: &Arc<TxnBackend>,
        lease: &Lease,
        executor: Arc<dyn Executor>,
    ) -> HarnessContext {
        let frame = backend.frame(lease).await.expect("frame");
        HarnessContext {
            definition: frame.definition.clone(),
            frame,
            backend: Arc::clone(backend) as Arc<dyn SessionBackend>,
            executor: Arc::clone(&executor),
            executors: Arc::new(ExecutorRegistry::new(executor)),
            lease: lease.clone(),
            events: None,
        }
    }

    #[tokio::test]
    async fn an_offloaded_call_routes_by_its_executor_name() {
        let (backend, lease) = offloaded_turn_with(ExecutionState::Pending, "remote").await;
        let default = Arc::new(FixedExecutor {
            answer: ExecutionResult::unknown("this host does not own the call"),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let remote = Arc::new(FixedExecutor {
            answer: ExecutionResult::succeeded(json!({ "ok": true })),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let registry = ExecutorRegistry::new(Arc::clone(&default) as Arc<dyn Executor>);
        registry.register("remote", Arc::clone(&remote) as Arc<dyn Executor>);

        let mut ctx = context(&backend, &lease, default.clone()).await;
        ctx.executors = Arc::new(registry);
        let frame = resolve_offloaded_effects(&ctx).await.expect("resolve");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Succeeded)
        );
        assert_eq!(remote.lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(default.lookups.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unregistered_executor_leaves_the_effect_unknown() {
        let (backend, lease) = offloaded_turn_with(ExecutionState::Pending, "ghost").await;
        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::succeeded(json!(null)),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = resolve_offloaded_effects(&ctx).await.expect("resolve");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Unknown),
            "a host that never registered the executor cannot answer for it"
        );
        assert_eq!(
            executor.lookups.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the default executor is not asked to stand in for a named one"
        );
    }

    #[tokio::test]
    async fn a_finished_offload_lets_the_turn_report_success() {
        let (backend, lease) = offloaded_turn(ExecutionState::Pending).await;
        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::succeeded(json!({ "background": true })),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = resolve_offloaded_effects(&ctx).await.expect("resolve");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Succeeded),
            "the executor's answer is the turn's record of the effect"
        );

        settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Succeeded,
            json!({ "reply": "done" }),
            None,
        )
        .await
        .expect("settle");
        let turn = backend
            .turn(&lease.thread, &lease.turn_id)
            .await
            .expect("turn");
        assert_eq!(turn.status, TurnStatus::Succeeded);
    }

    #[tokio::test]
    async fn an_offload_nothing_can_confirm_ends_the_turn_instead_of_parking_it() {
        let (backend, lease) = offloaded_turn(ExecutionState::Pending).await;
        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::unknown("the background tool has not reported yet"),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = resolve_offloaded_effects(&ctx).await.expect("resolve");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Unknown)
        );

        // The turn cannot claim an effect nobody confirmed...
        let refused = settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Succeeded,
            json!({ "reply": "done" }),
            None,
        )
        .await;
        assert_eq!(
            refused.expect_err("unknown outcome").code(),
            agentscope_durable::ErrorCode::Invalid
        );

        // ...and it is not left waiting for an answer: the ending names the unknown call.
        settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Failed,
            Value::Null,
            Some("a tool call has an unknown outcome".to_string()),
        )
        .await
        .expect("failed ending");
        let turn = backend
            .turn(&lease.thread, &lease.turn_id)
            .await
            .expect("turn");
        assert_eq!(turn.status, TurnStatus::Failed);
    }

    #[tokio::test]
    async fn an_executor_that_cannot_look_up_leaves_the_record_alone() {
        let (backend, lease) = offloaded_turn(ExecutionState::Pending).await;
        struct NoLookup;
        #[async_trait]
        impl Executor for NoLookup {
            async fn start(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
                Ok(ExecutionResult::unknown("no executor"))
            }
        }
        let ctx = context(&backend, &lease, Arc::new(NoLookup) as Arc<dyn Executor>).await;
        let frame = resolve_offloaded_effects(&ctx).await.expect("resolve");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Pending),
            "without a lookup the turn keeps the deferral instead of guessing"
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_settles_the_effects_it_left_in_flight() {
        let (backend, lease) = offloaded_turn(ExecutionState::Pending).await;
        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::unknown("the background tool has not reported yet"),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = ctx.backend.frame(&lease).await.expect("frame");
        settle_cancelled_effects(&ctx, &frame).await;

        let frame = ctx.backend.frame(&lease).await.expect("frame");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Cancelled),
            "an effect nothing could confirm is recorded as cancelled with the turn"
        );
        // A cancelled turn can only be written once its effects are settled, so this is what
        // makes the cancellation reach the client at all.
        settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Cancelled,
            Value::Null,
            None,
        )
        .await
        .expect("cancelled ending");
        let turn = backend
            .turn(&lease.thread, &lease.turn_id)
            .await
            .expect("turn");
        assert_eq!(turn.status, TurnStatus::Cancelled);
    }

    #[tokio::test]
    async fn an_intent_that_never_left_the_runtime_is_concluded_cancelled() {
        let (backend, lease) = bare_turn().await;
        let frame = backend.frame(&lease).await.expect("frame");
        let call = ToolCall::new("call-1", "local", "shell_execute", json!({ "cmd": "ls" }))
            .expect("call");
        let mut intent = Commit::new("intent", frame.turn.revision, TurnStatus::Running);
        intent.checkpoint = crate::checkpoint::encode(&AgentState::default()).expect("checkpoint");
        intent.tools = vec![call];
        backend.commit(&lease, intent).await.expect("tool intent");

        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::unknown("not dispatched here"),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = conclude_unsettled_effects(&ctx, ctx.frame.clone())
            .await
            .expect("conclude");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Cancelled),
            "an intent that never left the runtime is cancelled"
        );
        settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Succeeded,
            json!({ "reply": "done" }),
            None,
        )
        .await
        .expect("the ending is written");
    }

    #[tokio::test]
    async fn a_dispatched_call_without_result_is_concluded_unknown() {
        let (backend, lease) = bare_turn().await;
        let frame = backend.frame(&lease).await.expect("frame");
        let call = ToolCall::new("call-1", "local", "shell_execute", json!({ "cmd": "ls" }))
            .expect("call");
        let mut intent = Commit::new("intent", frame.turn.revision, TurnStatus::Running);
        intent.checkpoint = crate::checkpoint::encode(&AgentState::default()).expect("checkpoint");
        intent.tools = vec![call];
        backend.commit(&lease, intent).await.expect("tool intent");
        let execution_id = format!("{}:call-1", lease.turn_id);
        backend
            .begin_dispatch(&lease, &execution_id)
            .await
            .expect("dispatch");

        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::unknown("no answer"),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = conclude_unsettled_effects(&ctx, ctx.frame.clone())
            .await
            .expect("conclude");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Unknown),
            "a dispatched call that never reported its outcome is unknown"
        );
        settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Failed,
            Value::Null,
            Some("the invocation failed".to_string()),
        )
        .await
        .expect("the failed ending is written");
    }

    #[tokio::test]
    async fn a_still_running_offload_is_concluded_unknown() {
        let (backend, lease) = offloaded_turn(ExecutionState::Pending).await;
        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult {
                state: ExecutionState::Pending,
                handle: None,
                result: Value::Null,
                error: None,
            },
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = resolve_offloaded_effects(&ctx).await.expect("resolve");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Pending),
            "an executor that still reports it running leaves the placeholder"
        );
        let frame = conclude_unsettled_effects(&ctx, frame)
            .await
            .expect("conclude");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Unknown),
            "a still-running effect is concluded unknown rather than blocking the ending"
        );
        settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Failed,
            Value::Null,
            Some("the invocation failed".to_string()),
        )
        .await
        .expect("the failed ending is written");
    }

    #[tokio::test]
    async fn an_effect_that_finished_before_the_cancel_keeps_its_real_outcome() {
        let (backend, lease) = offloaded_turn(ExecutionState::Pending).await;
        let executor = Arc::new(FixedExecutor {
            answer: ExecutionResult::succeeded(json!({ "background": true })),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctx = context(&backend, &lease, Arc::clone(&executor) as Arc<dyn Executor>).await;
        let frame = ctx.backend.frame(&lease).await.expect("frame");
        settle_cancelled_effects(&ctx, &frame).await;

        let frame = ctx.backend.frame(&lease).await.expect("frame");
        assert_eq!(
            frame.tools[0].result.as_ref().map(|result| result.state),
            Some(ExecutionState::Succeeded),
            "a cancel must not rewrite an effect that already happened"
        );
    }

    #[test]
    fn a_synthetic_interrupted_result_counts_as_a_seen_unknown() {
        let mut state = state_with_tool_call("call-1");
        assert!(unknown_outcomes_seen(&state).is_empty());
        answer_known_tool_results(&mut state, &[execution("call-1", ExecutionState::Unknown)]);
        assert!(unknown_outcomes_seen(&state).contains("call-1"));
    }

    #[test]
    fn the_unknown_notice_is_added_once_and_marks_the_call_seen() {
        let mut state = state_with_tool_call("call-1");
        let tool = execution("call-1", ExecutionState::Unknown);
        append_unknown_outcome_notice(&mut state, &[&tool]);
        let context_len = state.context().len();
        append_unknown_outcome_notice(&mut state, &[&tool]);
        assert_eq!(state.context().len(), context_len, "notice is not repeated");
        assert!(unknown_outcomes_seen(&state).contains("call-1"));
    }

    #[tokio::test]
    async fn an_acknowledged_unknown_settles_the_turn_as_success() {
        let (backend, lease) = offloaded_turn(ExecutionState::Unknown).await;
        let execution_id = backend.frame(&lease).await.expect("frame").tools[0]
            .request
            .execution_id
            .clone();
        let output = json!({ "reply": "done, but one tool result is unconfirmed" });

        // Without the acknowledgement the same ending stays refused: an unknown outcome only
        // counts as seen when the ending names it.
        let refused = settle_turn(
            backend.as_ref(),
            &lease,
            TurnStatus::Succeeded,
            output.clone(),
            None,
        )
        .await;
        assert_eq!(
            refused.expect_err("unacknowledged unknown").code(),
            agentscope_durable::ErrorCode::Invalid
        );

        settle_turn_acknowledging(
            backend.as_ref(),
            &lease,
            TurnStatus::Succeeded,
            output,
            None,
            vec![execution_id],
        )
        .await
        .expect("acknowledged ending");
        let turn = backend
            .turn(&lease.thread, &lease.turn_id)
            .await
            .expect("turn");
        assert_eq!(turn.status, TurnStatus::Succeeded);
    }

    #[tokio::test]
    async fn acknowledging_a_tool_with_a_known_outcome_is_refused() {
        let (backend, lease) = offloaded_turn(ExecutionState::Failed).await;
        let execution_id = backend.frame(&lease).await.expect("frame").tools[0]
            .request
            .execution_id
            .clone();
        let refused = settle_turn_acknowledging(
            backend.as_ref(),
            &lease,
            TurnStatus::Succeeded,
            json!({ "reply": "done" }),
            None,
            vec![execution_id],
        )
        .await;
        assert_eq!(
            refused
                .expect_err("known outcome cannot be acknowledged")
                .code(),
            agentscope_durable::ErrorCode::Invalid
        );
    }

    #[tokio::test]
    async fn an_offloaded_call_is_in_flight_until_its_result_is_recorded() {
        let backend = Arc::new(TxnBackend::in_memory());
        let key = SessionKey::new("ns", "session").expect("session key");
        backend
            .create(SessionSpec {
                key: key.clone(),
                primary_binding: ThreadBinding::new("harness-a", "def-1", STATE_VERSION)
                    .expect("binding"),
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
            .claim(&thread, "owner-a", Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("a claimable turn");
        backend.prepare_run(&lease, "req-1").await.expect("run");
        let frame = backend.frame(&lease).await.expect("frame");
        let call = ToolCall::new("call-1", "local", "shell_execute", json!({ "cmd": "ls" }))
            .expect("call");
        let mut intent = Commit::new("intent", frame.turn.revision, TurnStatus::Running);
        intent.checkpoint = crate::checkpoint::encode(&AgentState::default()).expect("checkpoint");
        intent.tools = vec![call];
        backend.commit(&lease, intent).await.expect("tool intent");
        let execution_id = format!("{}:call-1", lease.turn_id);
        backend
            .begin_dispatch(&lease, &execution_id)
            .await
            .expect("dispatch");

        let frame = backend.frame(&lease).await.expect("frame");
        assert!(
            has_dispatched_in_flight(&frame),
            "a dispatched call without a result is still in flight"
        );
        backend
            .accept_result(
                &thread,
                &execution_id,
                ExecutionResult::succeeded(json!("done")),
            )
            .await
            .expect("result");
        let frame = backend.frame(&lease).await.expect("frame");
        assert!(
            !has_dispatched_in_flight(&frame),
            "the recorded result ends the in-flight wait"
        );
    }
}
