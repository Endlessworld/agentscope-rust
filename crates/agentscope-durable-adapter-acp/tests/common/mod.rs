//! Shared offline fixtures: an in-memory transactional backend, a scripted ACP peer and a world
//! with one session and one thread. No process, no network, no model.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_durable::backend::TxnBackend;
use agentscope_durable::types::*;
use agentscope_durable::{
    BackendCapabilities, DurableError, DurableRuntime, Result as DurableResult, SessionBackend,
    TickOutcome,
};
use agentscope_durable_adapter_acp::scripted::ScriptedPeer;
use agentscope_durable_adapter_acp::{
    AcpAdapterConfig, AcpAgentExecutor, AcpAgentProfile, AcpHarnessAdapter, AcpPeer, PeerFactory,
    STATE_VERSION,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::time::timeout;

/// Generous next to a scripted peer; only a test that deadlocks can miss it.
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// A peer factory that hands out the same scripted peer on every connect.
pub struct FixedFactory(pub Arc<ScriptedPeer>);

#[async_trait]
impl PeerFactory for FixedFactory {
    async fn connect(&self) -> DurableResult<Arc<dyn AcpPeer>> {
        Ok(self.0.clone() as Arc<dyn AcpPeer>)
    }
}

pub fn profile() -> AcpAgentProfile {
    AcpAgentProfile::new("agent-1", ["acp-agent"]).expect("profile")
}

pub fn config() -> AcpAdapterConfig {
    AcpAdapterConfig::new(profile()).expect("config")
}

pub fn adapter(config: AcpAdapterConfig, peer: &Arc<ScriptedPeer>) -> Arc<AcpHarnessAdapter> {
    adapter_with_factory(config, Arc::new(FixedFactory(Arc::clone(peer))))
}

pub fn adapter_with_factory(
    config: AcpAdapterConfig,
    factory: Arc<dyn PeerFactory>,
) -> Arc<AcpHarnessAdapter> {
    Arc::new(AcpHarnessAdapter::with_peer_factory(config, factory).expect("adapter"))
}

pub fn executor(peer: &Arc<ScriptedPeer>) -> AcpAgentExecutor {
    AcpAgentExecutor::with_peer_factory(profile(), Arc::new(FixedFactory(Arc::clone(peer))))
        .expect("executor")
}

/// A peer factory that hands out one scripted peer per connect, in the order it was given them.
pub struct QueueFactory {
    peers: Mutex<VecDeque<Arc<ScriptedPeer>>>,
}

impl QueueFactory {
    pub fn new(peers: Vec<Arc<ScriptedPeer>>) -> Arc<Self> {
        Arc::new(Self {
            peers: Mutex::new(peers.into()),
        })
    }
}

#[async_trait]
impl PeerFactory for QueueFactory {
    async fn connect(&self) -> DurableResult<Arc<dyn AcpPeer>> {
        self.peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .map(|peer| peer as Arc<dyn AcpPeer>)
            .ok_or_else(|| DurableError::unavailable("no scripted peer queued"))
    }
}

/// Waits for a condition another task is expected to make true; panics with `what` on timeout.
pub async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// One world: an in-memory backend, a session bound to the adapter's harness and the thread.
pub struct World {
    pub backend: Arc<dyn SessionBackend>,
    pub runtime: DurableRuntime,
    pub thread: ThreadKey,
    pub session: SessionKey,
    pub harness: String,
}

impl World {
    pub async fn new(adapter: Arc<AcpHarnessAdapter>) -> Self {
        Self::with_backend(adapter, Arc::new(TxnBackend::in_memory())).await
    }

    /// Like [`World::new`], over a caller-supplied backend (a probe, or the same store as another host).
    pub async fn with_backend(
        adapter: Arc<AcpHarnessAdapter>,
        backend: Arc<dyn SessionBackend>,
    ) -> Self {
        let harness = adapter.harness_name();
        let definition_version = adapter.config().definition_version.clone();
        let binding =
            ThreadBinding::new(harness, definition_version, STATE_VERSION).expect("binding");
        Self::with_binding(adapter, backend, binding).await
    }

    /// Like [`World::with_backend`], but the session is bound to `binding`; the adapter is still
    /// registered under its own harness name, so a binding naming another harness is not served.
    pub async fn with_binding(
        adapter: Arc<AcpHarnessAdapter>,
        backend: Arc<dyn SessionBackend>,
        binding: ThreadBinding,
    ) -> Self {
        let registered_as = adapter.harness_name();
        Self::with_registration(adapter, backend, &registered_as, binding).await
    }

    /// Like [`World::with_binding`], but the adapter is registered under `registered_as`, which
    /// may differ from `adapter.harness_name()` (a host may name the harness itself).
    pub async fn with_registration(
        adapter: Arc<AcpHarnessAdapter>,
        backend: Arc<dyn SessionBackend>,
        registered_as: &str,
        binding: ThreadBinding,
    ) -> Self {
        let harness = registered_as.to_string();
        let session = SessionKey::new("ns", "s1").expect("session key");
        let runtime = DurableRuntime::new(Arc::clone(&backend), "owner-a")
            .with_adapter(harness.clone(), adapter);
        runtime
            .ensure_session(SessionSpec {
                key: session.clone(),
                primary_binding: binding,
                metadata: Value::Null,
            })
            .await
            .expect("session");
        let thread = ThreadKey::new(session.clone(), "main").expect("thread key");
        Self {
            backend,
            runtime,
            thread,
            session,
            harness,
        }
    }

    pub async fn submit(&self, request_id: &str, input: Value) -> String {
        self.runtime
            .submit(&self.thread, request_id, input)
            .await
            .expect("submit")
            .turn_id
    }

    pub async fn tick(&self) -> TickOutcome {
        timeout(STEP_TIMEOUT, self.runtime.tick(&self.thread))
            .await
            .expect("tick timed out")
            .expect("tick failed")
    }

    pub async fn turn(&self, turn_id: &str) -> TurnView {
        self.runtime
            .turn(&self.thread, turn_id)
            .await
            .expect("turn")
    }

    pub async fn events(&self) -> Vec<PublicEvent> {
        self.runtime
            .events(&self.session, None, 500)
            .await
            .expect("events")
            .events
    }

    /// Only the events this crate committed.
    pub async fn acp_events(&self) -> Vec<PublicEvent> {
        self.events()
            .await
            .into_iter()
            .filter(|event| event.event_type.starts_with("acp/"))
            .collect()
    }

    pub async fn acp_event_types(&self) -> Vec<String> {
        self.acp_events()
            .await
            .into_iter()
            .map(|event| event.event_type)
            .collect()
    }

    /// Commits a checkpoint on behalf of a writer that then "crashed": the turn stays running.
    pub async fn seed_checkpoint(&self, checkpoint: Value) {
        let lease = self
            .backend
            .claim(&self.thread, "crashed-host", Duration::from_secs(60))
            .await
            .expect("claim")
            .expect("claimable");
        let turn = self
            .backend
            .turn(&self.thread, &lease.turn_id)
            .await
            .expect("turn");
        let mut commit = Commit::new(
            format!("seed:{}", turn.revision),
            turn.revision,
            TurnStatus::Running,
        );
        commit.checkpoint = checkpoint;
        self.backend
            .commit(&lease, commit)
            .await
            .expect("seed commit");
        self.backend
            .release(&lease, Duration::ZERO)
            .await
            .expect("release");
    }
}

/// A transactional backend that counts lease renewals and commits and can make either fail as
/// if the lease had been taken away (AC-F12: fencing and a silent heartbeat).
pub struct ProbeBackend {
    inner: Arc<TxnBackend>,
    renews: AtomicUsize,
    commits: AtomicUsize,
    fence_renew: AtomicBool,
    fence_commit: AtomicBool,
}

impl ProbeBackend {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(TxnBackend::in_memory()),
            renews: AtomicUsize::new(0),
            commits: AtomicUsize::new(0),
            fence_renew: AtomicBool::new(false),
            fence_commit: AtomicBool::new(false),
        })
    }

    pub fn fence_renew(&self, fenced: bool) {
        self.fence_renew.store(fenced, Ordering::SeqCst);
    }

    pub fn fence_commit(&self, fenced: bool) {
        self.fence_commit.store(fenced, Ordering::SeqCst);
    }

    pub fn renew_count(&self) -> usize {
        self.renews.load(Ordering::SeqCst)
    }

    pub fn commit_count(&self) -> usize {
        self.commits.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SessionBackend for ProbeBackend {
    fn capabilities(&self) -> BackendCapabilities {
        self.inner.capabilities()
    }

    async fn create(&self, spec: SessionSpec) -> DurableResult<SessionView> {
        self.inner.create(spec).await
    }

    async fn session(&self, key: &SessionKey) -> DurableResult<SessionView> {
        self.inner.session(key).await
    }

    async fn close_session(&self, key: &SessionKey) -> DurableResult<SessionView> {
        self.inner.close_session(key).await
    }

    async fn create_thread(&self, spec: ThreadSpec) -> DurableResult<ThreadView> {
        self.inner.create_thread(spec).await
    }

    async fn thread(&self, key: &ThreadKey) -> DurableResult<ThreadView> {
        self.inner.thread(key).await
    }

    async fn close_thread(&self, key: &ThreadKey) -> DurableResult<ThreadView> {
        self.inner.close_thread(key).await
    }

    async fn thread_state(&self, key: &ThreadKey) -> DurableResult<ThreadStateView> {
        self.inner.thread_state(key).await
    }

    async fn threads(
        &self,
        session: &SessionKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<ThreadPage> {
        self.inner.threads(session, cursor, limit).await
    }

    async fn submit(
        &self,
        thread: &ThreadKey,
        request_id: &str,
        input: Value,
    ) -> DurableResult<TurnReceipt> {
        self.inner.submit(thread, request_id, input).await
    }

    async fn admission(
        &self,
        session: &SessionKey,
        request_id: &str,
    ) -> DurableResult<Option<TurnReceipt>> {
        self.inner.admission(session, request_id).await
    }

    async fn turn(&self, thread: &ThreadKey, turn_id: &str) -> DurableResult<TurnView> {
        self.inner.turn(thread, turn_id).await
    }

    async fn turns(
        &self,
        thread: &ThreadKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<TurnPage> {
        self.inner.turns(thread, cursor, limit).await
    }

    async fn history(
        &self,
        thread: &ThreadKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<HistoryPage> {
        self.inner.history(thread, cursor, limit).await
    }

    async fn control(
        &self,
        thread: &ThreadKey,
        command: ControlCommand,
    ) -> DurableResult<CommandReceipt> {
        self.inner.control(thread, command).await
    }

    async fn signal(&self, thread: &ThreadKey, turn_id: &str, signal: Signal) -> DurableResult<()> {
        self.inner.signal(thread, turn_id, signal).await
    }

    async fn claim(
        &self,
        thread: &ThreadKey,
        owner: &str,
        ttl: Duration,
    ) -> DurableResult<Option<Lease>> {
        self.inner.claim(thread, owner, ttl).await
    }

    async fn renew(&self, lease: &Lease, ttl: Duration) -> DurableResult<()> {
        self.renews.fetch_add(1, Ordering::SeqCst);
        if self.fence_renew.load(Ordering::SeqCst) {
            return Err(DurableError::fenced("probe: renew fenced"));
        }
        self.inner.renew(lease, ttl).await
    }

    async fn release(&self, lease: &Lease, delay: Duration) -> DurableResult<()> {
        self.inner.release(lease, delay).await
    }

    async fn frame(&self, lease: &Lease) -> DurableResult<Frame> {
        self.inner.frame(lease).await
    }

    async fn control_state(&self, lease: &Lease) -> DurableResult<TurnControl> {
        self.inner.control_state(lease).await
    }

    async fn record_failure(&self, lease: &Lease, failure: Failure) -> DurableResult<RecoveryView> {
        self.inner.record_failure(lease, failure).await
    }

    async fn commit(&self, lease: &Lease, commit: Commit) -> DurableResult<CommitReceipt> {
        self.commits.fetch_add(1, Ordering::SeqCst);
        if self.fence_commit.load(Ordering::SeqCst) {
            return Err(DurableError::fenced("probe: commit fenced"));
        }
        self.inner.commit(lease, commit).await
    }

    async fn receipt(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        commit_id: &str,
    ) -> DurableResult<Option<CommitReceipt>> {
        self.inner.receipt(thread, turn_id, commit_id).await
    }

    async fn prepare_run(&self, lease: &Lease, request_id: &str) -> DurableResult<RunView> {
        self.inner.prepare_run(lease, request_id).await
    }

    async fn run(&self, thread: &ThreadKey, turn_id: &str, run_id: &str) -> DurableResult<RunView> {
        self.inner.run(thread, turn_id, run_id).await
    }

    async fn runs(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<RunPage> {
        self.inner.runs(thread, turn_id, cursor, limit).await
    }

    async fn steps(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        run_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<StepPage> {
        self.inner
            .steps(thread, turn_id, run_id, cursor, limit)
            .await
    }

    async fn model_calls(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<ModelCallPage> {
        self.inner.model_calls(thread, turn_id, cursor, limit).await
    }

    async fn journal(&self, lease: &Lease, after: u64, limit: usize) -> DurableResult<Vec<Value>> {
        self.inner.journal(lease, after, limit).await
    }

    async fn read_journal(
        &self,
        thread: &ThreadKey,
        after: u64,
        limit: usize,
    ) -> DurableResult<Vec<Value>> {
        self.inner.read_journal(thread, after, limit).await
    }

    async fn execution(
        &self,
        thread: &ThreadKey,
        execution_id: &str,
    ) -> DurableResult<ToolExecution> {
        self.inner.execution(thread, execution_id).await
    }

    async fn begin_dispatch(
        &self,
        lease: &Lease,
        execution_id: &str,
    ) -> DurableResult<ToolExecution> {
        self.inner.begin_dispatch(lease, execution_id).await
    }

    async fn accept_result(
        &self,
        thread: &ThreadKey,
        execution_id: &str,
        result: ExecutionResult,
    ) -> DurableResult<ToolExecution> {
        self.inner.accept_result(thread, execution_id, result).await
    }

    async fn ready(
        &self,
        selectors: &[HarnessSelector],
        limit: usize,
    ) -> DurableResult<Vec<ThreadSpec>> {
        self.inner.ready(selectors, limit).await
    }

    async fn checkpoints(
        &self,
        thread: &ThreadKey,
        after: u64,
        limit: usize,
    ) -> DurableResult<Vec<u64>> {
        self.inner.checkpoints(thread, after, limit).await
    }

    async fn checkpoint(&self, thread: &ThreadKey, position: u64) -> DurableResult<CheckpointView> {
        self.inner.checkpoint(thread, position).await
    }

    async fn events(
        &self,
        session: &SessionKey,
        cursor: Option<&str>,
        limit: usize,
    ) -> DurableResult<EventPage> {
        self.inner.events(session, cursor, limit).await
    }

    async fn snapshot(&self, session: &SessionKey) -> DurableResult<Snapshot> {
        self.inner.snapshot(session).await
    }
}
