//! The orchestration layer: one tick, one unit of progress, no background loops.
//!
//! A caller (a scheduler, an HTTP handler, a test) drives the runtime by calling
//! [`DurableRuntime::tick`]. A tick claims the thread's single-writer lease, advances the turn
//! as far as one adapter call allows, and always releases the lease with the delay the backend
//! asked for. Nothing here waits on work that is not already due: the tick model is what lets a
//! long-running local host and an edge host that may sleep share one implementation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, warn};

use crate::error::{DurableError, ErrorCode, Result};
use crate::event_filter::EventStreamOptions;
use crate::executor::{Executor, ExecutorRegistry};
use crate::harness_adapter::{EventSink, HarnessAdapter, HarnessContext};
use crate::job::{JobCommand, JobFilter, JobPage, JobView};
use crate::now_millis;
use crate::session_backend::SessionBackend;
use crate::types::*;

/// Shortest lease the runtime will ask for; a lease below this cannot survive one round trip.
const MIN_LEASE_TTL: Duration = Duration::from_millis(100);

/// Default lease duration when the host does not configure one.
const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(30);

/// Page size while walking a session's threads for a fork.
const SESSION_FORK_PAGE: usize = 100;

/// What one [`DurableRuntime::tick`] achieved. One tick never advances more than one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// Nothing was claimable: the thread is owned by another writer or is not ready yet.
    Idle,
    /// The tick did its unit of work and the turn needs no host input. This covers a terminal
    /// turn as well as one that can simply run again on the next tick.
    Settled,
    /// The turn is blocked on a signal, interaction or deadline; only new input can move it.
    Waiting,
    /// The turn is paused (or pausing) and needs an explicit [`DurableRuntime::resume`].
    Paused,
    /// The tick recorded a failure. `retryable` is the backend's verdict on retrying now, so a
    /// caller can stop rescanning a thread whose retry budget is spent.
    Failed { retryable: bool },
    /// The turn settled as cancelled.
    Cancelled,
}

impl TickOutcome {
    fn for_status(status: TurnStatus) -> Self {
        match status {
            TurnStatus::Succeeded | TurnStatus::Failed => Self::Settled,
            TurnStatus::Cancelled => Self::Cancelled,
            // The queued turn ended without running; nothing is left to run for it.
            TurnStatus::Converted => Self::Settled,
            TurnStatus::Waiting => Self::Waiting,
            TurnStatus::Paused | TurnStatus::Pausing => Self::Paused,
            // Still runnable (or a cancellation is in flight); the next tick picks it up.
            TurnStatus::Queued | TurnStatus::Running | TurnStatus::Cancelling => Self::Settled,
        }
    }
}

/// The result of one adapter call inside a tick, plus the release delay it implies.
struct Step {
    outcome: TickOutcome,
    delay: Duration,
}

impl Step {
    fn settled() -> Self {
        Self {
            outcome: TickOutcome::Settled,
            delay: Duration::ZERO,
        }
    }
}

/// How a failed advance was handled; `Fenced` is never recorded as a turn failure.
enum Recovery {
    Recorded {
        outcome: TickOutcome,
        delay: Duration,
    },
    Fenced(DurableError),
}

/// Drives durable turns one step at a time against a [`SessionBackend`].
/// One turn that a session-wide cancellation accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelTarget {
    pub thread_id: String,
    pub turn_id: String,
    /// The status the turn held when the command was accepted.
    pub status: TurnStatus,
}

/// The aggregate answer of [`DurableRuntime::cancel_active_turns`].
///
/// A repeated `request_id` answers the first sweep: the turns it cancelled are terminal by then,
/// so a fresh scan could no longer name them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveTurnCancellation {
    pub request_id: String,
    /// The thread the sweep was narrowed to, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// When the sweep was accepted, in milliseconds since the epoch.
    pub accepted_at: i64,
    pub targets: Vec<CancelTarget>,
}

pub struct DurableRuntime {
    backend: Arc<dyn SessionBackend>,
    owner: String,
    lease_ttl: Duration,
    executors: Arc<ExecutorRegistry>,
    adapters: Arc<HashMap<String, Arc<dyn HarnessAdapter>>>,
    events: Arc<Mutex<Option<EventSink>>>,
    /// Answers of finished session-wide cancellations, by `<session>:<requestId>`.
    cancellations: Arc<Mutex<HashMap<String, ActiveTurnCancellation>>>,
}

/// A clone shares the sink, the adapters and the executor registry: a host that moves a runtime
/// into another task (or another session object) keeps observing the same live stream.
impl Clone for DurableRuntime {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            owner: self.owner.clone(),
            lease_ttl: self.lease_ttl,
            executors: Arc::clone(&self.executors),
            adapters: Arc::clone(&self.adapters),
            events: Arc::clone(&self.events),
            cancellations: Arc::clone(&self.cancellations),
        }
    }
}

impl DurableRuntime {
    pub fn new(backend: Arc<dyn SessionBackend>, owner: impl Into<String>) -> Self {
        Self {
            backend,
            owner: owner.into(),
            lease_ttl: DEFAULT_LEASE_TTL,
            executors: Arc::new(ExecutorRegistry::new(Arc::new(UnconfiguredExecutor))),
            adapters: Arc::new(HashMap::new()),
            events: Arc::new(Mutex::new(None)),
            cancellations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The executor every [`HarnessContext`] carries. Without one, tool dispatch fails as
    /// `UNAVAILABLE` instead of silently producing an effect nobody can recover.
    pub fn with_executor(self, executor: Arc<dyn Executor>) -> Self {
        self.with_executor_named(crate::executor::DEFAULT_EXECUTOR, executor)
    }

    /// Registers an executor under a routing name; `"local"` (the default) also becomes the
    /// executor a call without a binding uses.
    pub fn with_executor_named(self, name: impl Into<String>, executor: Arc<dyn Executor>) -> Self {
        let name = name.into();
        if name == crate::executor::DEFAULT_EXECUTOR {
            self.executors.set_default(Arc::clone(&executor));
        }
        self.executors.register(name, executor);
        self
    }

    /// The named executors this runtime routes to.
    pub fn executors(&self) -> &Arc<ExecutorRegistry> {
        &self.executors
    }

    /// Records a delegation from the leased turn to a child thread.
    pub async fn delegate(
        &self,
        lease: &Lease,
        execution_id: &str,
        request_id: &str,
        target: DelegationTarget,
    ) -> Result<DelegationView> {
        self.backend
            .delegate(lease, execution_id, request_id, target)
            .await
    }

    /// Installs the parent's current checkpoint into `spec`'s thread as a settled baseline.
    pub async fn fork_thread(
        &self,
        parent: &ThreadKey,
        request_id: &str,
        spec: ThreadSpec,
    ) -> Result<ThreadView> {
        crate::delegation::fork_thread(self.backend.as_ref(), parent, request_id, spec).await
    }

    /// Forks a whole session: every thread of `source` is recreated under `target`'s key.
    ///
    /// Each thread keeps its id and binding, so a fork is the same conversation under a new
    /// session identity. A thread whose source never checkpointed has no baseline to copy and is
    /// created empty; failing the whole fork instead would let one unfinished thread spoil a
    /// session that is otherwise forkable. Forking a session onto itself is rejected.
    ///
    /// Idempotent: the target session and its threads are read back when they already exist, so
    /// a retry after a partial failure finishes the remaining threads instead of starting over.
    pub async fn fork_session(
        &self,
        source: &SessionKey,
        request_id: &str,
        target: SessionSpec,
    ) -> Result<SessionView> {
        self.fork_session_at(source, request_id, target, None).await
    }

    /// Forks a session, optionally only up to the main thread's journal position `journal_position`.
    ///
    /// A cut fork restores the newest settled checkpoint at or before the cut and copies only the
    /// journal entries that checkpoint covers. The source session is left untouched.
    pub async fn fork_session_at(
        &self,
        source: &SessionKey,
        request_id: &str,
        target: SessionSpec,
        journal_position: Option<u64>,
    ) -> Result<SessionView> {
        if source == &target.key {
            return Err(DurableError::invalid(
                "A session cannot be forked onto itself",
            ));
        }
        // The source must exist: forking a missing session would create an empty one and hide
        // the caller's mistake.
        self.backend.session(source).await?;
        let view = self.ensure_session(target.clone()).await?;
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .backend
                .threads(source, cursor.as_deref(), SESSION_FORK_PAGE)
                .await?;
            for thread in &page.items {
                let cut = if thread.definition.key.thread_id == "main" {
                    journal_position
                } else {
                    None
                };
                self.fork_thread_into(request_id, &target.key, thread, cut)
                    .await?;
            }
            cursor = page.cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(view)
    }

    /// Copies one source thread under `session`, installing its checkpoint when it has one.
    ///
    /// A thread the target session already owns is kept: `create` makes the primary thread
    /// before any fork runs, and rewriting it would either fail or duplicate the baseline. A
    /// primary thread that carries no checkpoint yet receives the source baseline.
    async fn fork_thread_into(
        &self,
        request_id: &str,
        session: &SessionKey,
        thread: &ThreadView,
        cut: Option<u64>,
    ) -> Result<()> {
        let source_thread = &thread.definition.key;
        let thread_id = source_thread.thread_id.clone();
        let spec = ThreadSpec {
            key: ThreadKey {
                session: session.clone(),
                thread_id: thread_id.clone(),
            },
            binding: thread.definition.binding.clone(),
        };
        let state = self.backend.thread_state(source_thread).await?;
        let Some(metadata) = state.checkpoint_metadata else {
            // No baseline to copy: the empty thread is the fork.
            debug!(
                session = %session.session_id,
                thread = %thread_id,
                "source thread has no checkpoint; forking it empty"
            );
            return self.ensure_thread(spec).await.map(|_| ());
        };
        let exists = match self.backend.thread(&spec.key).await {
            Ok(_) => true,
            Err(error) if error.code() == ErrorCode::NotFound => false,
            Err(error) => return Err(error),
        };
        if exists {
            if self
                .backend
                .thread_state(&spec.key)
                .await?
                .checkpoint_metadata
                .is_some()
            {
                return Ok(());
            }
        } else {
            self.backend.create_thread(spec.clone()).await?;
        }
        let checkpoint = if let Some(limit) = cut {
            match self
                .checkpoint_at_or_before(source_thread, limit)
                .await?
                .filter(|view| view.journal_position == limit)
            {
                Some(view) => view,
                None => {
                    return Err(DurableError::invalid(
                        "No checkpoint covers the requested cursor",
                    ))
                }
            }
        } else {
            let position = metadata.position.parse::<u64>().map_err(|_| {
                DurableError::invalid(format!(
                    "Invalid checkpoint position: {}",
                    metadata.position
                ))
            })?;
            self.backend.checkpoint(source_thread, position).await?
        };
        // The core journal is what a resumed session replays: a fork that copied only the durable
        // checkpoint would restore the engine state but lose the conversation. The copy renumbers
        // `seq` from 1 so the target's positions stay contiguous even when the source compacted
        // away its oldest events.
        let journal_limit = cut.map(|_| checkpoint.journal_position);
        let mut journal: Vec<serde_json::Value> = Vec::new();
        let mut after = 0u64;
        loop {
            let page = self.backend.read_journal(source_thread, after, 128).await?;
            if page.is_empty() {
                break;
            }
            let mut next = after;
            let mut reached_cut = false;
            for mut entry in page {
                // `read_journal` pages by position, not by count: advance the cursor with the
                // source's own `seq` so a journal whose oldest events were compacted away does
                // not hand the same entries back on the next page.
                if let Some(seq) = entry.get("seq").and_then(serde_json::Value::as_u64) {
                    if journal_limit.is_some_and(|limit| seq > limit) {
                        reached_cut = true;
                        break;
                    }
                    next = next.max(seq);
                }
                if let Some(object) = entry.as_object_mut() {
                    object.insert(
                        "seq".to_string(),
                        serde_json::Value::from(journal.len() as u64 + 1),
                    );
                }
                journal.push(entry);
            }
            if reached_cut || next <= after {
                break;
            }
            after = next;
        }
        self.backend
            .restore(Restoration {
                request_id: format!("{request_id}#{thread_id}"),
                expected_position: 0,
                target: spec,
                checkpoint: checkpoint.checkpoint,
                journal,
                resources: Vec::new(),
                policy: None,
            })
            .await?;
        Ok(())
    }

    /// Checks that a cursor position can be rewound to without changing state.
    pub async fn validate_rewind_target(
        &self,
        thread: &ThreadKey,
        journal_position: u64,
    ) -> Result<()> {
        let state = self.backend.thread_state(thread).await?;
        if journal_position > state.journal_position {
            return Err(DurableError::invalid(
                "Cursor is ahead of the thread journal",
            ));
        }
        // Require a checkpoint at the exact cursor position: an older checkpoint would silently
        // truncate journal facts the cursor still covers.
        if self
            .checkpoint_at_or_before(thread, journal_position)
            .await?
            .filter(|view| view.journal_position == journal_position)
            .is_none()
        {
            return Err(DurableError::not_found(
                "No checkpoint covers the requested cursor",
            ));
        }
        Ok(())
    }

    /// Rewinds a thread to the newest settled checkpoint at or before the cursor position.
    ///
    /// The backend truncates the journal and checkpoint history in place; callers must drop any
    /// cached runtime built on the old timeline.
    pub async fn rewind_thread_at(
        &self,
        thread: &ThreadKey,
        request_id: &str,
        journal_position: u64,
    ) -> Result<ThreadView> {
        let state = self.backend.thread_state(thread).await?;
        let checkpoint = self
            .checkpoint_at_or_before(thread, journal_position)
            .await?
            .filter(|view| view.journal_position == journal_position)
            .ok_or_else(|| DurableError::invalid("No checkpoint covers the requested cursor"))?;
        self.backend
            .rewind_thread(
                thread,
                request_id,
                state.journal_position,
                checkpoint.position,
            )
            .await
    }

    /// Best settled checkpoint at or before `limit` in the source thread's journal timeline.
    async fn checkpoint_at_or_before(
        &self,
        thread: &ThreadKey,
        limit: u64,
    ) -> Result<Option<CheckpointView>> {
        let state = self.backend.thread_state(thread).await?;
        let definition = state.definition;
        let branch = state.journal_branch;
        let mut after = 0u64;
        let mut best: Option<(u64, u64)> = None;
        let mut metadata_only = true;
        loop {
            match self.backend.checkpoint_history(thread, after, 100).await {
                Ok(page) if page.is_empty() => break,
                Ok(page) => {
                    let mut next = after;
                    for candidate in page {
                        next = next.max(candidate.position);
                        if candidate.settled
                            && candidate.branch == branch
                            && candidate.metadata.matches(&definition)
                            && candidate.journal_position <= limit
                            && !best
                                .is_some_and(|(_, position)| position >= candidate.journal_position)
                        {
                            best = Some((candidate.position, candidate.journal_position));
                        }
                    }
                    if next <= after {
                        break;
                    }
                    after = next;
                }
                Err(_) => {
                    metadata_only = false;
                    break;
                }
            }
        }
        if metadata_only {
            return match best {
                Some((position, _)) => Ok(Some(self.backend.checkpoint(thread, position).await?)),
                None => Ok(None),
            };
        }
        // Backends without checkpoint_history fall back to inspecting each checkpoint.
        let mut after = 0u64;
        let mut best: Option<CheckpointView> = None;
        loop {
            let positions = self.backend.checkpoints(thread, after, 100).await?;
            if positions.is_empty() {
                break;
            }
            let mut next = after;
            for position in positions {
                next = next.max(position);
                let view = self.backend.checkpoint(thread, position).await?;
                if view.settled
                    && view.branch == branch
                    && view.metadata.matches(&definition)
                    && view.journal_position <= limit
                    && !best
                        .as_ref()
                        .is_some_and(|current| current.journal_position >= view.journal_position)
                {
                    best = Some(view);
                }
            }
            if next <= after {
                break;
            }
            after = next;
        }
        Ok(best)
    }

    /// Idempotent thread creation: an existing thread is read back instead of failing.
    pub async fn ensure_thread(&self, spec: ThreadSpec) -> Result<ThreadView> {
        let key = spec.key.clone();
        match self.backend.create_thread(spec).await {
            Ok(view) => Ok(view),
            Err(error) if error.code() == ErrorCode::Conflict => {
                debug!(thread = %key.thread_id, "thread exists; reading it back");
                self.backend.thread(&key).await
            }
            Err(error) => Err(error),
        }
    }

    /// Registers the adapter for one harness name; a later registration under the same name wins.
    pub fn with_adapter(
        mut self,
        harness: impl Into<String>,
        adapter: Arc<dyn HarnessAdapter>,
    ) -> Self {
        Arc::make_mut(&mut self.adapters).insert(harness.into(), adapter);
        self
    }

    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.lease_ttl = ttl.max(MIN_LEASE_TTL);
        self
    }

    fn adapter(&self, harness: &str) -> Option<Arc<dyn HarnessAdapter>> {
        self.adapters.get(harness).cloned()
    }

    /// Installs the sink a run's events are published to while it is still going.
    ///
    /// The sink belongs to the host, not to a turn: a host that renders a live stream replaces
    /// it per prompt, and a host that polls `events(cursor)` never sets one.
    pub fn set_event_sink(&self, sink: EventSink) {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Some(sink);
        }
    }

    fn event_sink(&self) -> Option<EventSink> {
        self.events.lock().ok().and_then(|slot| slot.clone())
    }

    /// The backend the runtime drives, for a façade that reads views the runtime does not expose.
    pub fn backend(&self) -> &Arc<dyn SessionBackend> {
        &self.backend
    }

    // ---- identity ----

    /// Idempotent session creation: an existing session is read back instead of failing.
    pub async fn ensure_session(&self, spec: SessionSpec) -> Result<SessionView> {
        let key = spec.key.clone();
        match self.backend.create(spec).await {
            Ok(view) => Ok(view),
            Err(error) if error.code() == ErrorCode::Conflict => {
                debug!(session = %key.session_id, "session exists; reading it back");
                self.backend.session(&key).await
            }
            Err(error) => Err(error),
        }
    }

    pub async fn create_thread(&self, spec: ThreadSpec) -> Result<ThreadView> {
        self.backend.create_thread(spec).await
    }

    pub async fn close_session(&self, key: &SessionKey) -> Result<SessionView> {
        self.backend.close_session(key).await
    }

    pub async fn close_thread(&self, key: &ThreadKey) -> Result<ThreadView> {
        self.backend.close_thread(key).await
    }

    pub async fn submit(
        &self,
        thread: &ThreadKey,
        request_id: &str,
        input: Value,
    ) -> Result<TurnReceipt> {
        self.backend.submit(thread, request_id, input).await
    }

    // ---- the tick ----

    /// Advances one thread by at most one step and never waits for work that is not due.
    ///
    /// The lease is released on every path, with the delay the backend asked for; a lost lease
    /// (`FENCED`) is propagated without writing any turn state, because another writer owns the
    /// turn now and recording a failure would corrupt its recovery budget.
    pub async fn tick(&self, thread: &ThreadKey) -> Result<TickOutcome> {
        let lease = match self
            .backend
            .claim(thread, &self.owner, self.lease_ttl)
            .await?
        {
            Some(lease) => lease,
            None => return Ok(TickOutcome::Idle),
        };
        let (result, delay) = match self.advance(&lease).await {
            Ok(step) => (Ok(step.outcome), step.delay),
            Err(error) => match self.recover(&lease, &error).await {
                Recovery::Recorded { outcome, delay } => (Ok(outcome), delay),
                Recovery::Fenced(error) => (Err(error), Duration::ZERO),
            },
        };
        self.release(&lease, delay).await;
        result
    }

    /// Runs one tick per ready thread, serially. A thread that cannot even be claimed or framed
    /// is reported as a failure and does not abort the rest of the scan.
    pub async fn scan(
        &self,
        selectors: &[HarnessSelector],
        limit: usize,
    ) -> Result<Vec<TickOutcome>> {
        self.scan_with(selectors, limit, 1).await
    }

    /// Runs one tick per ready thread, up to `parallelism` at a time.
    ///
    /// `parallelism == 1` is the serial scan. Above one, ticks are awaited in batches and the
    /// outcomes are collected in ready order. Parallelism is an explicit choice, not a throughput
    /// promise: a store with a single writer still serialises the claims, and the gain is on
    /// stores sharded by thread.
    pub async fn scan_with(
        &self,
        selectors: &[HarnessSelector],
        limit: usize,
        parallelism: usize,
    ) -> Result<Vec<TickOutcome>> {
        let ready = self.backend.ready(selectors, limit).await?;
        let mut outcomes = Vec::with_capacity(ready.len());
        if parallelism <= 1 {
            for spec in ready {
                let result = self.tick(&spec.key).await;
                outcomes.push(Self::outcome_of(&spec.key, result));
            }
            return Ok(outcomes);
        }
        for batch in ready.chunks(parallelism) {
            let ticks = batch.iter().map(|spec| self.tick(&spec.key));
            for (spec, result) in batch.iter().zip(futures::future::join_all(ticks).await) {
                outcomes.push(Self::outcome_of(&spec.key, result));
            }
        }
        Ok(outcomes)
    }

    /// The outcome a scan reports for one tick.
    fn outcome_of(thread: &ThreadKey, result: Result<TickOutcome>) -> TickOutcome {
        match result {
            Ok(outcome) => outcome,
            Err(error) => {
                if error.code() == ErrorCode::Fenced {
                    debug!(error = %error, "durable scan lost a lease");
                } else {
                    warn!(error = %error, thread = %thread.thread_id, "durable scan step failed");
                }
                TickOutcome::Failed {
                    retryable: retryable(error.code()),
                }
            }
        }
    }

    /// One adapter call, fenced by `lease`. No status is ever forced here: the adapter commits
    /// the transitions it observes and the backend decides whether the turn is settled.
    async fn advance(&self, lease: &Lease) -> Result<Step> {
        let frame = self.backend.frame(lease).await?;
        if frame.turn.status.terminal() {
            return Ok(Step::settled());
        }
        // A turn nobody is executing cannot observe its own cancel: a waiting or paused turn has
        // no invocation, and the tick loop of a host hands it back instead of spinning on it.
        // Starting an invocation just to have it cancel itself spends a model call and still
        // leaves the turn `CANCELLING` if that call never returns, so the cancellation is
        // settled here — the state a host asked for, at the cost of one commit.
        if frame.turn.cancellation_requested {
            self.settle_abandoned_cancel(lease, &frame).await?;
            return Ok(Step {
                outcome: TickOutcome::Cancelled,
                delay: Duration::ZERO,
            });
        }
        let run = self
            .backend
            .prepare_run(lease, &run_request_id(lease))
            .await?;
        debug!(run = %run.run_id, turn = %lease.turn_id, "durable invocation prepared");
        let Some(adapter) = self.adapter(frame.definition.harness()) else {
            let message = format!(
                "no adapter is registered for harness `{}`",
                frame.definition.harness()
            );
            warn!(%message, thread = %lease.thread.thread_id);
            let failure = Failure::new(false, message, RecoveryPolicy::defaults());
            if let Err(error) = self.backend.record_failure(lease, failure).await {
                warn!(error = %error, "cannot record the missing-adapter failure");
            }
            return Ok(Step {
                outcome: TickOutcome::Failed { retryable: false },
                delay: Duration::ZERO,
            });
        };
        let context = HarnessContext {
            definition: frame.definition.clone(),
            frame,
            backend: Arc::clone(&self.backend),
            executor: self.executors.default_executor(),
            executors: Arc::clone(&self.executors),
            lease: lease.clone(),
            events: self.event_sink(),
        };
        adapter.execute(&context).await?;
        let turn = self.backend.turn(&lease.thread, &lease.turn_id).await?;
        Ok(Step {
            outcome: TickOutcome::for_status(turn.status),
            delay: Duration::ZERO,
        })
    }

    /// Ends a cancelled turn that no invocation is running.
    ///
    /// A cancellation only *requests* an end: the writer that owns the turn writes it, and a
    /// turn a host already handed back (waiting on an external effect, or paused) has no such
    /// writer. The effects still recorded as in flight belong to the turn being stopped, so they
    /// are settled first — the executor is asked what became of them, and one that is still in
    /// flight is recorded as cancelled — which is what lets the terminal commit pass the
    /// "unsettled effects" invariant.
    async fn settle_abandoned_cancel(&self, lease: &Lease, frame: &Frame) -> Result<()> {
        let executor = self.executors.default_executor();
        let lookup = executor.capabilities().lookup_by_execution_id;
        for tool in frame.tools.iter().filter(|tool| !settled_effect(tool)) {
            let mut confirmed = None;
            if lookup {
                if let Ok(answered) = executor.query(&tool.request).await {
                    // Only an answer that really happened is worth keeping; "cannot tell" is
                    // what the cancel itself resolves.
                    if answered.state.terminal() {
                        confirmed = Some(answered);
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
            if let Err(error) = self
                .backend
                .accept_result(&lease.thread, &tool.request.execution_id, result)
                .await
            {
                // Losing the race to another writer is not a reason to fail the ending.
                debug!(execution = %tool.request.execution_id, %error, "cannot record the cancelled effect");
            }
        }
        crate::harness_adapter::settle_turn(
            self.backend.as_ref(),
            lease,
            TurnStatus::Cancelled,
            Value::Null,
            None,
        )
        .await
    }

    /// Turns an advance failure into a recorded failure plus the release delay it implies.
    async fn recover(&self, lease: &Lease, error: &DurableError) -> Recovery {
        if error.code() == ErrorCode::Fenced {
            debug!(error = %error, "durable tick lost the lease; not recording a failure");
            return Recovery::Fenced(error.clone());
        }
        let retryable = retryable(error.code());
        let failure = Failure::new(retryable, error.message(), RecoveryPolicy::defaults());
        match self.backend.record_failure(lease, failure).await {
            Ok(view) => Recovery::Recorded {
                outcome: TickOutcome::Failed {
                    retryable: view.retry_allowed(),
                },
                delay: backoff(&view),
            },
            Err(record_error) if record_error.code() == ErrorCode::Fenced => {
                Recovery::Fenced(record_error)
            }
            Err(record_error) => {
                warn!(error = %record_error, cause = %error, "cannot record the failure");
                Recovery::Recorded {
                    outcome: TickOutcome::Failed { retryable },
                    delay: Duration::ZERO,
                }
            }
        }
    }

    /// Every tick path releases through here, so no branch can leak the writer slot.
    async fn release(&self, lease: &Lease, delay: Duration) {
        if let Err(error) = self.backend.release(lease, delay).await {
            if error.code() == ErrorCode::Fenced {
                debug!(error = %error, turn = %lease.turn_id, "stale lease released");
            } else {
                warn!(error = %error, turn = %lease.turn_id, "lease release failed");
            }
        }
    }

    /// Convenience for a host that only wants to nudge one thread.
    pub async fn resume_turn(&self, thread: &ThreadKey) -> Result<TickOutcome> {
        self.tick(thread).await
    }

    // ---- control ----

    /// Requests cancellation durably, then asks the executor to stop outstanding effects.
    pub async fn cancel(&self, thread: &ThreadKey, turn_id: &str, request_id: &str) -> Result<()> {
        let turn = self.backend.turn(thread, turn_id).await?;
        // A turn that never started holds no effect this process could still be running. Looking
        // for one would claim the *next* unfinished turn (the claim bumps its epoch and marks it
        // running), so removing or cancelling a queued turn would start the one behind it.
        let started = turn.status != TurnStatus::Queued;
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind: ControlKind::Cancel,
                    target: None,
                    value: Value::Null,
                    expected_revision: turn.revision,
                },
            )
            .await?;
        if started {
            self.cancel_effects(thread, turn_id).await;
        }
        Ok(())
    }

    /// Applies one control command to a job's child turn and answers the job as it now stands.
    ///
    /// The command identity carries the replay: the same request id answers the recorded
    /// receipt, and a cancel derived from the job (see [`JobCommand::cancel`]) is therefore
    /// idempotent. A command that names a turn other than the job's child is a `NOT_FOUND`.
    ///
    /// Only the durable intent is recorded here. A job's turn is executed by whichever worker
    /// owns its child thread and observes the command at its next boundary; claiming that
    /// thread here would fence the worker actually running the job.
    pub async fn command_job(&self, session: &SessionKey, command: JobCommand) -> Result<JobView> {
        self.backend.command_job(session, command).await
    }

    /// Requests cancellation of a job's child turn and answers the job as it now stands.
    ///
    /// Idempotent: the command identity is derived from the job, so a repeat is a replay of the
    /// first request, and a cancel that arrives after the child turn settled answers the settled
    /// job instead of an error.
    pub async fn cancel_job(&self, session: &SessionKey, job_id: &str) -> Result<JobView> {
        self.command_job(session, JobCommand::cancel(job_id)?).await
    }

    /// Best-effort external cancellation: the durable intent is already recorded, so nothing
    /// here may fail the command. An executor that cannot cancel answers `UNKNOWN`.
    async fn cancel_effects(&self, thread: &ThreadKey, turn_id: &str) {
        let lease = match self
            .backend
            .claim(thread, &self.owner, self.lease_ttl)
            .await
        {
            Ok(Some(lease)) => lease,
            Ok(None) => return,
            Err(error) => {
                debug!(error = %error, "cannot observe outstanding effects for cancellation");
                return;
            }
        };
        if lease.turn_id == turn_id {
            let executor = self.executors.default_executor();
            match self.backend.frame(&lease).await {
                Ok(frame) => {
                    for tool in frame.tools.iter().filter(|tool| !settled_effect(tool)) {
                        if let Err(error) = executor.cancel(&tool.request).await {
                            debug!(error = %error, "executor refused the cancellation");
                        }
                    }
                }
                Err(error) => debug!(error = %error, "cannot read effects to cancel"),
            }
        }
        self.release(&lease, Duration::ZERO).await;
    }

    /// Requests a durable pause; observe `Paused` before assuming the invocation has stopped.
    pub async fn pause(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request_id: &str,
    ) -> Result<TurnView> {
        let turn = self.backend.turn(thread, turn_id).await?;
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind: ControlKind::Pause,
                    target: None,
                    value: Value::Null,
                    expected_revision: turn.revision,
                },
            )
            .await?;
        self.backend.turn(thread, turn_id).await
    }

    /// Interrupts the invocation and leaves the turn resumable.
    ///
    /// This is the host-facing "abandon": unlike [`Self::cancel`], which ends the turn as
    /// `Cancelled`, a suspend keeps the position, the checkpoint and the tool records, because
    /// `Paused` is not terminal and [`Self::resume`] continues the same turn. A live writer
    /// observes `Pausing` at its next boundary and hands the slot back, which completes the
    /// pause; the turn of a writer that is already gone is completed here.
    pub async fn suspend(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request_id: &str,
    ) -> Result<TurnView> {
        let mut view = self.pause(thread, turn_id, request_id).await?;
        if view.status == TurnStatus::Pausing {
            if let Some(lease) = self
                .backend
                .claim(thread, &self.owner, self.lease_ttl)
                .await?
            {
                let ours = lease.turn_id == turn_id;
                self.release(&lease, Duration::ZERO).await;
                if ours {
                    view = self.backend.turn(thread, turn_id).await?;
                }
            }
        }
        Ok(view)
    }

    /// Continues an observed `Paused` turn; a changed pause revision is a `CONFLICT`.
    pub async fn resume(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request_id: &str,
    ) -> Result<TurnView> {
        let turn = self.backend.turn(thread, turn_id).await?;
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind: ControlKind::Resume,
                    target: None,
                    value: Value::Null,
                    expected_revision: turn.revision,
                },
            )
            .await?;
        self.backend.turn(thread, turn_id).await
    }

    /// Folds a steer message into the turn a writer is executing.
    pub async fn steer(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request_id: &str,
        text: impl Into<String>,
    ) -> Result<CommandReceipt> {
        self.input_adjustment(thread, turn_id, request_id, ControlKind::Steer, text.into())
            .await
    }

    /// Folds an inject message into the turn a writer is executing.
    ///
    /// The durable layer delivers steer and inject the same way (one blended message at the next
    /// reasoning boundary); only the signal key and the accepted event tell them apart. See
    /// `docs/migrations/DURABLE_MIGRATION_PLAN.md` M4-b for the difference this leaves to the host.
    pub async fn inject(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request_id: &str,
        text: impl Into<String>,
    ) -> Result<CommandReceipt> {
        self.input_adjustment(
            thread,
            turn_id,
            request_id,
            ControlKind::Inject,
            text.into(),
        )
        .await
    }

    async fn input_adjustment(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request_id: &str,
        kind: ControlKind,
        text: String,
    ) -> Result<CommandReceipt> {
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind,
                    target: None,
                    value: Value::String(text),
                    expected_revision: 0,
                },
            )
            .await
    }

    pub async fn signal(&self, thread: &ThreadKey, turn_id: &str, signal: Signal) -> Result<()> {
        self.backend.signal(thread, turn_id, signal).await
    }

    pub async fn withdraw(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        signal_id: &str,
        request_id: &str,
    ) -> Result<()> {
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind: ControlKind::Withdraw,
                    target: Some(signal_id.to_string()),
                    value: Value::Null,
                    expected_revision: 0,
                },
            )
            .await?;
        Ok(())
    }

    /// Rewrites the input of a turn no worker has started yet.
    ///
    /// The revision is the *input* revision, not the turn revision: a host that read the input
    /// must not overwrite an edit it has not seen.
    pub async fn edit_queued_input(
        &self,
        thread: &ThreadKey,
        request_id: &str,
        turn_id: &str,
        expected_input_revision: u64,
        input: Value,
    ) -> Result<CommandReceipt> {
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind: ControlKind::EditQueued,
                    target: None,
                    value: input,
                    expected_revision: expected_input_revision,
                },
            )
            .await
    }

    /// Moves a queued turn's input onto the active turn as a steer and ends the source turn.
    ///
    /// The target must be the active turn: a steer is folded in before the target's next
    /// reasoning boundary, which only a turn a worker is executing reaches.
    pub async fn convert_queued_to_steer(
        &self,
        thread: &ThreadKey,
        request_id: &str,
        source_turn_id: &str,
        target_turn_id: &str,
        expected_input_revision: u64,
    ) -> Result<CommandReceipt> {
        self.backend
            .control(
                thread,
                ControlCommand {
                    turn_id: source_turn_id.to_string(),
                    request_id: request_id.to_string(),
                    kind: ControlKind::SteerQueued,
                    target: Some(target_turn_id.to_string()),
                    value: Value::Null,
                    expected_revision: expected_input_revision,
                },
            )
            .await
    }

    /// Cancels every non-terminal turn of a session's threads.
    ///
    /// `scope` narrows the sweep to one thread id; `None` sweeps every thread the session owns.
    /// Queued turns are included: leaving one behind would start it after the sweep. The same
    /// `request_id` answers the first sweep, because the turns it cancelled are terminal by then
    /// and a second scan could not name them again.
    pub async fn cancel_active_turns(
        &self,
        session: &SessionKey,
        request_id: &str,
        scope: Option<&str>,
    ) -> Result<ActiveTurnCancellation> {
        let cache_key = format!("{}:{}", session.storage_key(), request_id);
        if let Some(recorded) = self
            .cancellations
            .lock()
            .ok()
            .and_then(|cache| cache.get(&cache_key).cloned())
        {
            return Ok(recorded);
        }
        let mut targets = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .backend
                .threads(session, cursor.as_deref(), SESSION_FORK_PAGE)
                .await?;
            for thread in &page.items {
                let thread_key = thread.definition.key.clone();
                if scope.is_some_and(|wanted| wanted != thread_key.thread_id) {
                    continue;
                }
                self.cancel_thread_turns(&thread_key, request_id, &mut targets)
                    .await?;
            }
            cursor = page.cursor;
            if cursor.is_none() {
                break;
            }
        }
        let recorded = ActiveTurnCancellation {
            request_id: request_id.to_string(),
            scope: scope.map(str::to_string),
            accepted_at: now_millis(),
            targets,
        };
        if let Ok(mut cache) = self.cancellations.lock() {
            cache.insert(cache_key, recorded.clone());
        }
        Ok(recorded)
    }

    /// Walks one thread's turns and cancels each unfinished one.
    async fn cancel_thread_turns(
        &self,
        thread: &ThreadKey,
        request_id: &str,
        targets: &mut Vec<CancelTarget>,
    ) -> Result<()> {
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .backend
                .turns(thread, cursor.as_deref(), SESSION_FORK_PAGE)
                .await?;
            for turn in page.items.iter().filter(|turn| !turn.status.terminal()) {
                // One sweep id still has to name each command it issues; the derived identity is
                // stable, so a retried sweep replays the recorded receipt instead of duplicating.
                let command_id = format!("{request_id}:{}", turn.turn_id);
                self.cancel(thread, &turn.turn_id, &command_id).await?;
                targets.push(CancelTarget {
                    thread_id: thread.thread_id.clone(),
                    turn_id: turn.turn_id.clone(),
                    status: turn.status,
                });
            }
            cursor = page.cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(())
    }

    // ---- observation ----

    pub async fn turn(&self, thread: &ThreadKey, turn_id: &str) -> Result<TurnView> {
        self.backend.turn(thread, turn_id).await
    }

    pub async fn turns(
        &self,
        thread: &ThreadKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<TurnPage> {
        self.backend.turns(thread, cursor, limit).await
    }

    /// One delegated child turn, addressed by the id its delegation record carries.
    pub async fn job(&self, session: &SessionKey, job_id: &str) -> Result<JobView> {
        self.backend.job(session, job_id).await
    }

    /// The session's jobs, filtered and paged in delegation record order.
    pub async fn list_jobs(
        &self,
        session: &SessionKey,
        filter: &JobFilter,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<JobPage> {
        self.backend.jobs(session, filter, cursor, limit).await
    }

    pub async fn history(
        &self,
        thread: &ThreadKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<HistoryPage> {
        self.backend.history(thread, cursor, limit).await
    }

    pub async fn events(
        &self,
        session: &SessionKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<EventPage> {
        self.backend.events(session, cursor, limit).await
    }

    pub async fn events_with(
        &self,
        session: &SessionKey,
        cursor: Option<&str>,
        limit: usize,
        options: EventStreamOptions,
    ) -> Result<EventPage> {
        self.backend
            .events_with(session, cursor, limit, options)
            .await
    }

    pub async fn snapshot(&self, session: &SessionKey) -> Result<Snapshot> {
        self.backend.snapshot(session).await
    }
}

/// Invocation identity of one lease: stable across a re-entered tick, distinct per epoch.
fn run_request_id(lease: &Lease) -> String {
    format!("invoke:{}:{}", lease.turn_id, lease.epoch)
}

/// Transient codes may be retried; everything else is a decision the caller must see.
fn retryable(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Unavailable | ErrorCode::Conflict)
}

/// Release delay the backend asked for, measured from now so the lease is not held meanwhile.
fn backoff(view: &RecoveryView) -> Duration {
    match view.retry_at {
        Some(retry_at) if view.retry_allowed() => {
            let wait = retry_at.saturating_sub(now_millis()).max(0);
            Duration::from_millis(wait as u64)
        }
        _ => Duration::ZERO,
    }
}

fn settled_effect(tool: &ToolExecution) -> bool {
    tool.result
        .as_ref()
        .is_some_and(|result| result.state.concluded())
}

/// The executor a runtime carries when the host configured none.
struct UnconfiguredExecutor;

#[async_trait]
impl Executor for UnconfiguredExecutor {
    async fn start(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
        Err(DurableError::unavailable("no executor is configured"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::harness_adapter::AdapterCapabilities;

    #[test]
    fn transient_codes_are_the_only_retryable_ones() {
        assert!(retryable(ErrorCode::Unavailable));
        assert!(retryable(ErrorCode::Conflict));
        for code in [
            ErrorCode::Invalid,
            ErrorCode::Incompatible,
            ErrorCode::Fenced,
            ErrorCode::NotFound,
            ErrorCode::CursorExpired,
        ] {
            assert!(!retryable(code), "{code:?} must not be retried");
        }
    }

    #[test]
    fn invocation_identity_is_stable_per_lease() -> Result<()> {
        let thread = thread_key()?;
        let mut lease = lease(&thread);
        let first = run_request_id(&lease);
        assert_eq!(first, run_request_id(&lease));
        assert!(first.contains(&lease.turn_id));
        lease.epoch += 1;
        assert_ne!(first, run_request_id(&lease));
        Ok(())
    }

    #[test]
    fn status_maps_to_the_caller_facing_outcome() {
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Succeeded),
            TickOutcome::Settled
        );
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Failed),
            TickOutcome::Settled
        );
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Cancelled),
            TickOutcome::Cancelled
        );
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Waiting),
            TickOutcome::Waiting
        );
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Paused),
            TickOutcome::Paused
        );
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Pausing),
            TickOutcome::Paused
        );
        assert_eq!(
            TickOutcome::for_status(TurnStatus::Running),
            TickOutcome::Settled
        );
    }

    #[tokio::test]
    async fn an_unowned_thread_is_idle() -> Result<()> {
        let thread = thread_key()?;
        let backend = Arc::new(RecordingBackend::new(
            None,
            frame(&thread, "stub", TurnStatus::Running)?,
        ));
        let runtime = runtime(&backend).with_adapter("stub", Arc::new(StubAdapter::ok()));
        assert_eq!(runtime.tick(&thread).await?, TickOutcome::Idle);
        assert!(backend.snapshot().releases.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_adapter_fails_without_retrying() -> Result<()> {
        let thread = thread_key()?;
        let backend = Arc::new(RecordingBackend::new(
            Some(lease(&thread)),
            frame(&thread, "ghost", TurnStatus::Running)?,
        ));
        let runtime = runtime(&backend).with_adapter("stub", Arc::new(StubAdapter::ok()));
        assert_eq!(
            runtime.tick(&thread).await?,
            TickOutcome::Failed { retryable: false }
        );
        let recorded = backend.snapshot();
        assert_eq!(recorded.failures.len(), 1);
        assert!(!recorded.failures[0].retryable);
        assert_eq!(recorded.releases.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn losing_the_lease_is_not_a_turn_failure() -> Result<()> {
        let thread = thread_key()?;
        let backend = Arc::new(RecordingBackend::new(
            Some(lease(&thread)),
            frame(&thread, "stub", TurnStatus::Running)?,
        ));
        let runtime = runtime(&backend)
            .with_adapter("stub", Arc::new(StubAdapter::failing(ErrorCode::Fenced)));
        let error = match runtime.tick(&thread).await {
            Err(error) => error,
            Ok(outcome) => return Err(DurableError::invalid(format!("unexpected {outcome:?}"))),
        };
        assert_eq!(error.code(), ErrorCode::Fenced);
        let recorded = backend.snapshot();
        assert!(recorded.failures.is_empty());
        assert_eq!(recorded.releases.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_normal_return_settles_and_prepares_one_invocation() -> Result<()> {
        let thread = thread_key()?;
        let lease = lease(&thread);
        let backend = Arc::new(RecordingBackend::new(
            Some(lease.clone()),
            frame(&thread, "stub", TurnStatus::Running)?,
        ));
        let runtime = runtime(&backend).with_adapter("stub", Arc::new(StubAdapter::ok()));
        assert_eq!(runtime.tick(&thread).await?, TickOutcome::Settled);
        let recorded = backend.snapshot();
        assert_eq!(recorded.prepared, vec![run_request_id(&lease)]);
        assert_eq!(recorded.releases, vec![(lease.epoch, 0)]);
        assert!(recorded.failures.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn the_last_registration_of_a_harness_wins() -> Result<()> {
        let thread = thread_key()?;
        let backend = Arc::new(RecordingBackend::new(
            Some(lease(&thread)),
            frame(&thread, "stub", TurnStatus::Running)?,
        ));
        let first = Arc::new(StubAdapter::ok());
        let second = Arc::new(StubAdapter::ok());
        let first_adapter = as_adapter(Arc::clone(&first));
        let second_adapter = as_adapter(Arc::clone(&second));
        let runtime = runtime(&backend)
            .with_adapter("stub", first_adapter)
            .with_adapter("stub", second_adapter);
        runtime.tick(&thread).await?;
        assert_eq!(first.calls.load(Ordering::SeqCst), 0);
        assert_eq!(second.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    fn runtime(backend: &Arc<RecordingBackend>) -> DurableRuntime {
        DurableRuntime::new(as_backend(Arc::clone(backend)), "test-owner")
    }

    fn as_backend(backend: Arc<RecordingBackend>) -> Arc<dyn SessionBackend> {
        backend
    }

    fn as_adapter(adapter: Arc<StubAdapter>) -> Arc<dyn HarnessAdapter> {
        adapter
    }

    fn thread_key() -> Result<ThreadKey> {
        ThreadKey::new(SessionKey::new("ns", "session")?, "thread")
    }

    fn lease(thread: &ThreadKey) -> Lease {
        Lease {
            thread: thread.clone(),
            turn_id: "turn-1".to_string(),
            owner: "test-owner".to_string(),
            epoch: 7,
            expires_at: 0,
        }
    }

    fn frame(thread: &ThreadKey, harness: &str, status: TurnStatus) -> Result<Frame> {
        Ok(Frame {
            definition: ThreadSpec {
                key: thread.clone(),
                binding: ThreadBinding::new(harness, "definition-1", "state-1")?,
            },
            turn: TurnView {
                thread: thread.clone(),
                turn_id: "turn-1".to_string(),
                status,
                revision: 3,
                cancellation_requested: false,
                output: Value::Null,
                error: None,
                waiting: None,
                recovery: None,
                parent: None,
            },
            input: Value::Null,
            checkpoint: Value::Null,
            checkpoint_metadata: None,
            tools: Vec::new(),
            signals: Vec::new(),
            tool_phases: Default::default(),
            now: 0,
        })
    }

    struct StubAdapter {
        fail: Option<ErrorCode>,
        calls: AtomicUsize,
    }

    impl StubAdapter {
        fn ok() -> Self {
            Self {
                fail: None,
                calls: AtomicUsize::new(0),
            }
        }

        fn failing(code: ErrorCode) -> Self {
            Self {
                fail: Some(code),
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl HarnessAdapter for StubAdapter {
        fn capabilities(&self) -> AdapterCapabilities {
            AdapterCapabilities {
                state_version: "state-1".to_string(),
                recovery_boundary: true,
                event_delivery: false,
            }
        }

        async fn execute(&self, _ctx: &HarnessContext) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.fail {
                Some(code) => Err(DurableError::new(code, "adapter failure")),
                None => Ok(()),
            }
        }
    }

    /// Only the tick path is real; every other call asserts it was not used.
    struct RecordingBackend {
        lease: Option<Lease>,
        frame: Frame,
        recorded: Mutex<Recorded>,
    }

    #[derive(Default)]
    struct Recorded {
        failures: Vec<Failure>,
        prepared: Vec<String>,
        releases: Vec<(u64, u64)>,
    }

    impl RecordingBackend {
        fn new(lease: Option<Lease>, frame: Frame) -> Self {
            Self {
                lease,
                frame,
                recorded: Mutex::new(Recorded::default()),
            }
        }

        fn snapshot(&self) -> Recorded {
            match self.recorded.lock() {
                Ok(recorded) => Recorded {
                    failures: recorded.failures.clone(),
                    prepared: recorded.prepared.clone(),
                    releases: recorded.releases.clone(),
                },
                Err(_) => Recorded::default(),
            }
        }
    }

    #[async_trait]
    impl SessionBackend for RecordingBackend {
        fn capabilities(&self) -> crate::session_backend::BackendCapabilities {
            crate::session_backend::BackendCapabilities::default()
        }

        async fn create(&self, _spec: SessionSpec) -> Result<SessionView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn session(&self, _key: &SessionKey) -> Result<SessionView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn close_session(&self, _key: &SessionKey) -> Result<SessionView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn create_thread(&self, _spec: ThreadSpec) -> Result<ThreadView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn thread(&self, _key: &ThreadKey) -> Result<ThreadView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn close_thread(&self, _key: &ThreadKey) -> Result<ThreadView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn threads(
            &self,
            _session: &SessionKey,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<ThreadPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn submit(
            &self,
            _thread: &ThreadKey,
            _request_id: &str,
            _input: Value,
        ) -> Result<TurnReceipt> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn admission(
            &self,
            _session: &SessionKey,
            _request_id: &str,
        ) -> Result<Option<TurnReceipt>> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn turn(&self, _thread: &ThreadKey, _turn_id: &str) -> Result<TurnView> {
            Ok(self.frame.turn.clone())
        }

        async fn turns(
            &self,
            _thread: &ThreadKey,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<TurnPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn history(
            &self,
            _thread: &ThreadKey,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<HistoryPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn model_calls(
            &self,
            _thread: &ThreadKey,
            _turn_id: &str,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<ModelCallPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn control(
            &self,
            _thread: &ThreadKey,
            _command: ControlCommand,
        ) -> Result<CommandReceipt> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn signal(&self, _thread: &ThreadKey, _turn_id: &str, _signal: Signal) -> Result<()> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn claim(
            &self,
            _thread: &ThreadKey,
            _owner: &str,
            _ttl: Duration,
        ) -> Result<Option<Lease>> {
            Ok(self.lease.clone())
        }

        async fn renew(&self, _lease: &Lease, _ttl: Duration) -> Result<()> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn release(&self, lease: &Lease, delay: Duration) -> Result<()> {
            if let Ok(mut recorded) = self.recorded.lock() {
                recorded
                    .releases
                    .push((lease.epoch, delay.as_millis() as u64));
            }
            Ok(())
        }

        async fn frame(&self, _lease: &Lease) -> Result<Frame> {
            Ok(self.frame.clone())
        }

        async fn record_failure(&self, _lease: &Lease, failure: Failure) -> Result<RecoveryView> {
            let retryable = failure.retryable;
            if let Ok(mut recorded) = self.recorded.lock() {
                recorded.failures.push(failure);
            }
            Ok(RecoveryView {
                failures: 1,
                policy: RecoveryPolicy::defaults(),
                retryable,
                retry_at: None,
                message: "recorded".to_string(),
            })
        }

        async fn commit(&self, _lease: &Lease, _commit: Commit) -> Result<CommitReceipt> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn receipt(
            &self,
            _thread: &ThreadKey,
            _turn_id: &str,
            _commit_id: &str,
        ) -> Result<Option<CommitReceipt>> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn prepare_run(&self, lease: &Lease, request_id: &str) -> Result<RunView> {
            if let Ok(mut recorded) = self.recorded.lock() {
                recorded.prepared.push(request_id.to_string());
            }
            Ok(RunView {
                thread: lease.thread.clone(),
                turn_id: lease.turn_id.clone(),
                run_id: "run-1".to_string(),
                request_id: request_id.to_string(),
                owner: lease.owner.clone(),
                epoch: lease.epoch,
                previous_run_id: None,
                status: RunStatus::Prepared,
                prepared_at: 0,
                started_at: None,
                ended_at: None,
                outcome: None,
                reason: None,
            })
        }

        async fn run(&self, _thread: &ThreadKey, _turn_id: &str, _run_id: &str) -> Result<RunView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn runs(
            &self,
            _thread: &ThreadKey,
            _turn_id: &str,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<RunPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn steps(
            &self,
            _thread: &ThreadKey,
            _turn_id: &str,
            _run_id: &str,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<StepPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn journal(&self, _lease: &Lease, _after: u64, _limit: usize) -> Result<Vec<Value>> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn read_journal(
            &self,
            _thread: &ThreadKey,
            _after: u64,
            _limit: usize,
        ) -> Result<Vec<Value>> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn thread_state(&self, _key: &ThreadKey) -> Result<ThreadStateView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn execution(
            &self,
            _thread: &ThreadKey,
            _execution_id: &str,
        ) -> Result<ToolExecution> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn begin_dispatch(
            &self,
            _lease: &Lease,
            _execution_id: &str,
        ) -> Result<ToolExecution> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn accept_result(
            &self,
            _thread: &ThreadKey,
            _execution_id: &str,
            _result: ExecutionResult,
        ) -> Result<ToolExecution> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn ready(
            &self,
            _selectors: &[HarnessSelector],
            _limit: usize,
        ) -> Result<Vec<ThreadSpec>> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn checkpoints(
            &self,
            _thread: &ThreadKey,
            _after: u64,
            _limit: usize,
        ) -> Result<Vec<u64>> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn checkpoint(&self, _thread: &ThreadKey, _position: u64) -> Result<CheckpointView> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn events(
            &self,
            _session: &SessionKey,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<EventPage> {
            Err(DurableError::unavailable("not used in this test"))
        }

        async fn snapshot(&self, _session: &SessionKey) -> Result<Snapshot> {
            Err(DurableError::unavailable("not used in this test"))
        }
    }
}
