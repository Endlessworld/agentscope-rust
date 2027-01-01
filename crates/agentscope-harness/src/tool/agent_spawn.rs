//! `AgentSpawnTool` — spawns a registered subagent as a background task and returns its
//! addressing handles, plus the `agent_send` / `agent_list` companions for follow-up turns,
//! mirroring `io.agentscope.harness.agent.tool.AgentSpawnTool` (permission scoping,
//! plan-mode propagation, cancel/end; streaming events and remote targets land later).
//!
//! **Neither `agent_spawn` nor `agent_send` blocks the parent turn.** Both submit the run
//! through the [`TaskRepository`] and return a `task_id` immediately; the child's result is
//! delivered back to the parent as a `<system-reminder>` by the subagent middleware, and
//! `task_output` is the explicit way to wait for it.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::agent::{CallableAgent, RuntimeContext};
use agentscope_core::error::Result;
use agentscope_core::event::{AgentEvent, AgentEventType};
use agentscope_core::formatter::render_message_text;
use agentscope_core::message::{JsonMap, Msg, MsgRole, ToolResultBlock};
use agentscope_core::model::Model;
use agentscope_core::tool::{Tool, ToolExecutionContext};
use async_trait::async_trait;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::subagent::manager::DefaultAgentManager;
use crate::agent::subagent::task::background::BackgroundTask;
use crate::agent::subagent::task::repository::TaskRepository;
use crate::agent::subagent::task::spec::TaskRunSpec;
use crate::agent::subagent::task::{
    task_session_key_from_runtime, RemoteSubmitContext, TaskLiveness, TaskResumeSpec, TaskStatus,
};
use crate::agent::subagent::{
    SharedModelSlot, SubagentDeclaration, SubagentSessionRepair, ToolkitProviderSlot,
    SUBAGENT_INSTANCE_KEY,
};

/// How many times a record may be taken over before its resume budget is spent.
///
/// A child that keeps dying for the same reason must not be restarted forever: after the budget
/// the record keeps reporting `Interrupted` for a human to inspect.
const MAX_RESUME_ATTEMPTS: u32 = 3;

/// The prompt a resumed turn is given when the original one already reached the child.
///
/// Replaying the original prompt would duplicate work the child already finished. The child's
/// own journal holds the conversation, so the honest instruction is "continue"; the unknown
/// tool outcomes the interruption left behind were already settled as interrupted by the
/// repair hook and must not be replayed blindly.
const RESUME_PROMPT: &str = "The previous run of this task was interrupted (the process running \
     it restarted, or the conversation was stopped). Continue from where you stopped. Do not \
     repeat work that is already finished in this session. Any tool call whose outcome the \
     interruption left unknown was recorded as interrupted: verify its external effect before \
     running it again.";

/// A child this process re-activated from a record whose run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredSubagent {
    pub agent_id: String,
    pub child_session: String,
    pub task_id: String,
    /// Whether the original prompt was replayed (the run had never reached the child).
    pub replayed_prompt: bool,
}

/// A subagent instance spawned by [`AgentSpawnTool`], addressable via its
/// `agent_key` (and optionally its `label`) for follow-up `agent_send` turns.
pub struct SpawnedAgent {
    pub agent_id: String,
    pub session_id: String,
    pub label: Option<String>,
    pub agent: Arc<dyn CallableAgent>,
    /// Settles a session left unusable by a cancelled turn, when the factory supplies one.
    pub repair: Option<Arc<dyn SubagentSessionRepair>>,
    /// Whether this child's turns pin the parent model.
    ///
    /// A declaration that names its own `model` resolved it through the parent's
    /// `model_resolver`; pinning the parent model on the turn would outrank it (a pinned
    /// instance beats the agent's build-time model), so such a child must not be pinned.
    pins_parent_model: bool,
    /// Set once the child's last background run settled. A finished entry is still addressable
    /// (a follow-up `agent_send` reuses its session) but is the first thing evicted when the
    /// registry reaches its capacity.
    finished: bool,
    /// Serializes the turns of this child.
    ///
    /// Every turn of one child writes the same journal session, whose writer lease is exclusive.
    /// Two turns that overlap therefore made the second opener fail with `journal: Session
    /// already has an active writer` and lose its message. A follow-up turn now queues behind
    /// the running one instead.
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    /// Monotonic use counter, so eviction drops the least recently used finished entry.
    last_used: u64,
}

/// Live-subagent bookkeeping, shared with the children's background tasks.
///
/// The map used to grow without bound: every spawn inserted an `Arc<dyn CallableAgent>` and
/// nothing ever removed it, so a long-lived parent pinned every child (and its toolkit, model
/// and journal handles) until the process exited. The task's completion now marks the entry
/// finished and evicts the least recently used finished entries beyond [`MAX_LIVE_SUBAGENTS`].
#[derive(Default)]
struct LiveRegistry {
    entries: HashMap<String, SpawnedAgent>,
    /// Canonical (lowercased) label → `agent_key`.
    labels: HashMap<String, String>,
    clock: u64,
}

/// How many live subagents one parent keeps addressable before finished ones are evicted.
///
/// Only finished entries are evicted: dropping a running entry would lose the only mapping from
/// its `agent_key` to the agent, while a finished one can still be reached through its task
/// record (`agent_list` reports those).
const MAX_LIVE_SUBAGENTS: usize = 64;

impl LiveRegistry {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn insert(&mut self, key: String, mut spawned: SpawnedAgent) {
        spawned.last_used = self.tick();
        if let Some(label) = &spawned.label {
            self.labels.insert(label.to_lowercase(), key.clone());
        }
        self.entries.insert(key, spawned);
        self.evict_over_capacity();
    }

    /// Marks a child's last run finished and drops the oldest finished entries over capacity.
    fn finish(&mut self, key: &str) {
        let now = self.tick();
        if let Some(entry) = self.entries.get_mut(key) {
            entry.finished = true;
            entry.last_used = now;
        }
        self.evict_over_capacity();
    }

    fn touch(&mut self, key: &str) {
        let now = self.tick();
        if let Some(entry) = self.entries.get_mut(key) {
            entry.finished = false;
            entry.last_used = now;
        }
    }

    fn remove(&mut self, key: &str) -> Option<SpawnedAgent> {
        let removed = self.entries.remove(key)?;
        if let Some(label) = &removed.label {
            let canonical = label.to_lowercase();
            if self.labels.get(&canonical).is_some_and(|k| k == key) {
                self.labels.remove(&canonical);
            }
        }
        Some(removed)
    }

    fn evict_over_capacity(&mut self) {
        if self.entries.len() <= MAX_LIVE_SUBAGENTS {
            return;
        }
        let mut finished: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.finished)
            .map(|(key, entry)| (entry.last_used, key.clone()))
            .collect();
        finished.sort();
        for (_, key) in finished {
            if self.entries.len() <= MAX_LIVE_SUBAGENTS {
                break;
            }
            self.remove(&key);
        }
    }
}

/// One subagent exposed as a user-addressable entry point, mirroring Java
/// `SubagentExposedEvent`.
///
/// `subagent_id` is the addressable handle (`agent_key`), which is exactly what a caller passes
/// to a follow-up `agent_send`; `session_id` is the child's own session, not the parent's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentExposure {
    pub subagent_id: String,
    pub agent_id: String,
    pub session_id: String,
    pub label: Option<String>,
    /// The model the child runs with, when it can name one (`_meta.model`).
    pub model: Option<String>,
    /// The role the parent assigned to the child (`_meta.role`); the registered agent id.
    pub role: Option<String>,
    /// The session that spawned the child, when it is known (a nested spawn names the
    /// intermediate subagent, not the root: a card belongs to the transcript that spawned it).
    pub parent_session: Option<String>,
    /// The prompt the child was spawned with (`_meta.prompt`), shown in the detail panel.
    pub prompt: Option<String>,
}

impl SubagentExposure {
    /// The in-band `SubagentExposed` event carrying these fields (Java property names).
    pub fn into_event(self) -> agentscope_core::event::AgentEvent {
        let mut fields = JsonMap::new();
        fields.insert(
            "subagentId".to_string(),
            serde_json::json!(self.subagent_id),
        );
        fields.insert("agentId".to_string(), serde_json::json!(self.agent_id));
        fields.insert("sessionId".to_string(), serde_json::json!(self.session_id));
        if let Some(label) = self.label {
            fields.insert("label".to_string(), serde_json::json!(label));
        }
        if let Some(model) = self.model {
            fields.insert("model".to_string(), serde_json::json!(model));
        }
        if let Some(role) = self.role {
            fields.insert("role".to_string(), serde_json::json!(role));
        }
        if let Some(parent) = self.parent_session {
            fields.insert("parentSessionId".to_string(), serde_json::json!(parent));
        }
        if let Some(prompt) = self.prompt {
            fields.insert("prompt".to_string(), serde_json::json!(prompt));
        }
        agentscope_core::event::AgentEvent::with_fields(
            agentscope_core::event::AgentEventType::SubagentExposed,
            fields,
        )
    }
}

/// Collects the exposures recorded by [`AgentSpawnTool`].
///
/// The tool runs inside a tool call and has no handle on the agent's event stream, so it records
/// the exposure here and the subagent middleware announces it at the next reasoning step — the
/// same point where a background result becomes a `<system-reminder>`.
#[derive(Clone, Default)]
pub struct SubagentExposureSink {
    pending: Arc<Mutex<Vec<SubagentExposure>>>,
}

impl SubagentExposureSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one exposure for the next step.
    pub fn record(&self, exposure: SubagentExposure) {
        self.pending.lock().unwrap().push(exposure);
    }

    /// Takes everything recorded since the last drain, in spawn order.
    pub fn drain(&self) -> Vec<SubagentExposure> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }
}

/// One frame on the subagent channel: which subagent produced `event`, and which session spawned
/// it.
///
/// The parent is carried rather than inferred: with nested spawns the spawning session is an
/// intermediate subagent, and a host that attributed every frame to the root would render a
/// grandchild's card in the wrong transcript.
pub struct SubagentFrame {
    /// Session that spawned this child (`None` when the root spawned it).
    pub parent_session: Option<String>,
    pub child_session: String,
    pub event: AgentEvent,
}

/// Out-of-band channel carrying [`SubagentFrame`]s for a host that renders subagent progress.
/// Unbounded on purpose: the child runs in a background task and a bounded channel would either
/// block that task or drop its output.
pub type SubagentEventSink = UnboundedSender<SubagentFrame>;

/// Default total wall-clock cap for one child turn (24 h).
///
/// A child that never returns keeps its task `Running` and the parent waits for a result that
/// cannot arrive; the cap turns that into a reported timeout instead of a silent hang. It is a
/// safety fuse for a turn that is *stuck*, not the normal stop condition — a turn that keeps
/// producing events is refreshed by [`DEFAULT_CHILD_TURN_IDLE_TIMEOUT`] instead.
pub const DEFAULT_CHILD_TURN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a child turn may go without producing an event before it is interrupted.
///
/// Every event the child streams refreshes this window, so a subagent that keeps working is
/// never cut at a fixed duration; only a turn that truly stops making progress hits it.
pub const DEFAULT_CHILD_TURN_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// The bounds of one child turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildTurnBudget {
    /// Hard cap on the whole turn; `None` disables any bound.
    pub total: Option<Duration>,
    /// Interrupt the turn after this long without a streamed event.
    pub idle: Duration,
}

impl Default for ChildTurnBudget {
    fn default() -> Self {
        Self {
            total: Some(DEFAULT_CHILD_TURN_TIMEOUT),
            idle: DEFAULT_CHILD_TURN_IDLE_TIMEOUT,
        }
    }
}

/// How long a timed-out turn may take to settle its journal before the timeout is reported.
const CHILD_TURN_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// Configures a freshly created subagent before it starts working.
///
/// The spawn tool owns the child's user-visible identity (`sub-<uuid>`), which the factory that
/// built the child could not know. A host that must route the child's own protocol traffic (a
/// permission prompt belonging to the child session, nested progress) installs a hook instead of
/// threading that id through the whole subagent blueprint.
pub trait SubagentRuntimeHook: Send + Sync {
    /// Called once per spawned subagent, after its id is minted and before its first turn.
    ///
    /// `parent_session` is the spawning session's own id when the spawner is itself a subagent,
    /// `None` when the root session spawned it (a host then knows its own id).
    fn on_child_ready(
        &self,
        parent_session: Option<&str>,
        child_session: &str,
        agent: &Arc<dyn CallableAgent>,
    );
}

/// Spawns registered subagents as tool invocations.
pub struct AgentSpawnTool {
    manager: Arc<DefaultAgentManager>,
    tasks: Option<Arc<dyn TaskRepository>>,
    /// Where freshly exposed subagents are recorded for the in-band `SubagentExposed` event.
    exposure_sink: Option<SubagentExposureSink>,
    /// Out-of-band event channel for a host that renders subagent progress (ACP
    /// `subagent_update`). Every frame is tagged with the child's own session id, so the host
    /// can route child traffic independently of the parent turn — a subagent keeps running after
    /// the parent's prompt has returned.
    event_sink: Option<SubagentEventSink>,
    /// Configures each freshly created child before it starts (permission routing, nesting).
    subagent_hook: Option<Arc<dyn SubagentRuntimeHook>>,
    /// The session this tool's own agent runs under, when that agent is itself a subagent.
    ///
    /// A nested spawn must report the intermediate agent as the new child's parent, and a child
    /// learns its own id only after the host minted it — hence interior mutability.
    host_session: Mutex<Option<String>>,
    /// Empty set = every non-PRIMARY agent may be spawned.
    allowed_agents: HashSet<String>,
    propagate_plan_mode: bool,
    counter: AtomicU64,
    /// Locally spawned background tasks keyed by `session:task_id`, for cancel/end.
    active_local: Arc<Mutex<HashMap<String, Arc<BackgroundTask>>>>,
    /// Live subagents keyed by `agent_key` (`agent:<agent_id>:<uuid>`), plus their labels.
    ///
    /// Shared with each child's background task (an `Arc`) so the task can release its own
    /// entry when it settles; a plain field could not be reached from the detached task.
    live: Arc<Mutex<LiveRegistry>>,
    /// Reads the parent's *current* toolkit at spawn time, so a child sees tools registered
    /// after this agent was built (e.g. MCP servers a host bridges into the live toolkit).
    ///
    /// The slot is shared with the subagent blueprint: this tool writes it, every leaf factory
    /// built from the blueprint reads it at spawn time.
    toolkit_provider: ToolkitProviderSlot,
    /// Reads the parent model at spawn/send time, so every child turn pins the model the
    /// parent is running right now. A child compaction summary then uses the same model
    /// object as the parent instead of the one captured when the child was built.
    model_slot: Option<SharedModelSlot>,
    /// The bounds of one child turn; `total: None` disables them.
    child_budget: ChildTurnBudget,
}

/// Releases a live entry when the child background future ends for any reason.
///
/// `tokio::spawn` drops the future on abort (`task_cancel`, `end_spawn`, parent shutdown), so a
/// statement placed after `run_child_turn` only ever ran on the normal return: the entry stayed
/// `finished = false` forever, could never be evicted, and its label was never released. A
/// `Drop` guard runs on every exit path, including the aborted one.
struct FinishedOnDrop {
    live: Arc<Mutex<LiveRegistry>>,
    key: String,
}

impl Drop for FinishedOnDrop {
    fn drop(&mut self) {
        AgentSpawnTool::mark_finished(self.live.as_ref(), &self.key);
    }
}

/// Closes the child's activity on the host's subagent channel when the future is dropped before
/// it can do so itself.
///
/// `task_cancel` (and `end_spawn`, a session cancel) aborts the background task, which drops the
/// `run_child_turn` future: the trailing `subagent_finished` frame never goes out and the host
/// keeps rendering the child as running (its routing table, card and background-task set never
/// hear that it stopped). The guard sends that frame on every exit path, exactly once: the
/// normal path sends it itself and disarms the guard.
struct SubagentFinishedOnDrop {
    sink: Option<SubagentEventSink>,
    parent_session: Option<String>,
    child_session: String,
    source: String,
    armed: bool,
}

impl SubagentFinishedOnDrop {
    /// Builds the guard for one child turn; with no host sink it is inert.
    fn new(
        sink: &Option<SubagentEventSink>,
        parent_session: &Option<String>,
        child_session: &str,
        source: String,
    ) -> Self {
        Self {
            sink: sink.clone(),
            parent_session: parent_session.clone(),
            child_session: child_session.to_string(),
            source,
            armed: sink.is_some(),
        }
    }

    fn send(&mut self, outcome: &Result<String>, timed_out: bool) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if let Some(events) = &self.sink {
            let _ = events.send(SubagentFrame {
                parent_session: self.parent_session.clone(),
                child_session: self.child_session.clone(),
                event: finished_event(outcome, timed_out).with_source(self.source.clone()),
            });
        }
    }
}

impl Drop for SubagentFinishedOnDrop {
    fn drop(&mut self) {
        // A panic unwinds the future through this guard too; the host must see a failure
        // rather than a cancel.
        let outcome = if std::thread::panicking() {
            Err(agentscope_core::Error::Tool(
                "the subagent turn panicked".to_string(),
            ))
        } else {
            Err(agentscope_core::Error::Cancelled(
                "the subagent task was cancelled".to_string(),
            ))
        };
        self.send(&outcome, false);
    }
}

impl AgentSpawnTool {
    pub fn new(manager: Arc<DefaultAgentManager>) -> Self {
        Self {
            manager,
            tasks: None,
            exposure_sink: None,
            event_sink: None,
            subagent_hook: None,
            host_session: Mutex::new(None),
            allowed_agents: HashSet::new(),
            propagate_plan_mode: true,
            counter: AtomicU64::new(0),
            active_local: Arc::new(Mutex::new(HashMap::new())),
            live: Arc::new(Mutex::new(LiveRegistry::default())),
            toolkit_provider: ToolkitProviderSlot::default(),
            model_slot: None,
            child_budget: ChildTurnBudget::default(),
        }
    }

    /// Overrides the hard cap of one child turn; `None` disables every bound.
    ///
    /// The default is [`DEFAULT_CHILD_TURN_TIMEOUT`] together with
    /// [`DEFAULT_CHILD_TURN_IDLE_TIMEOUT`]: a turn that keeps streaming events is refreshed by
    /// them, so it only stops when it goes idle. An `agent_spawn`/`agent_send` call may override
    /// the cap per turn through `timeout_seconds` (`0` disables the bounds).
    pub fn with_child_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.child_budget.total = timeout;
        self
    }

    /// The budget of one child turn, honouring a per-call `timeout_seconds` override.
    fn child_budget(&self, args: &JsonMap) -> ChildTurnBudget {
        match args.get("timeout_seconds").and_then(|value| value.as_u64()) {
            Some(0) => ChildTurnBudget {
                total: None,
                ..self.child_budget
            },
            Some(seconds) => ChildTurnBudget {
                total: Some(Duration::from_secs(seconds)),
                ..self.child_budget
            },
            None => self.child_budget,
        }
    }

    /// Attaches a task repository so spawns and sends are tracked/cancellable.
    ///
    /// Required: both tools run their work as background tasks, so without a
    /// repository they can neither start a run nor deliver its result back.
    pub fn with_task_repository(mut self, repo: Arc<dyn TaskRepository>) -> Self {
        self.tasks = Some(repo);
        self
    }

    /// The attached task repository, when one was configured.
    pub fn task_repository(&self) -> Option<Arc<dyn TaskRepository>> {
        self.tasks.clone()
    }

    /// Installs the reader of the parent's live toolkit.
    ///
    /// A child is built when it is spawned, but the parent's toolkit keeps growing after the
    /// agent is built (a host bridges MCP servers into it). Reading the toolkit at spawn time
    /// is what lets a child see those tools; the build-time snapshot alone left them invisible.
    pub fn set_toolkit_provider(&self, provider: crate::agent::subagent::ToolkitProvider) {
        self.toolkit_provider.set(provider);
    }

    /// Shares the blueprint's provider slot, so a host that reaches this tool also reaches the
    /// leaf factories materialised from the blueprint.
    pub fn with_toolkit_provider_slot(mut self, slot: ToolkitProviderSlot) -> Self {
        self.toolkit_provider = slot;
        self
    }

    /// Pins the parent model on every child turn this tool starts.
    ///
    /// The slot is read at spawn/send time, so a runtime model switch on the parent reaches
    /// turns that start afterwards. A child compaction summary then uses the same model
    /// object as the parent instead of the one the child was built with.
    pub fn with_model_slot(mut self, slot: SharedModelSlot) -> Self {
        self.model_slot = Some(slot);
        self
    }

    /// Records every spawned subagent into `sink`, so the subagent middleware can emit the
    /// in-band `SubagentExposed` event.
    pub fn with_exposure_sink(mut self, sink: SubagentExposureSink) -> Self {
        self.exposure_sink = Some(sink);
        self
    }

    /// Streams each subagent's execution events to `sink`, tagged with the child's session id.
    ///
    /// This is the out-of-band counterpart of [`Self::with_exposure_sink`]: the exposure tells
    /// the *model* a subagent exists, the event sink lets a *host* render what it is doing.
    pub fn with_event_sink(mut self, sink: SubagentEventSink) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// Configures each freshly created child before its first turn starts.
    pub fn with_subagent_hook(mut self, hook: Arc<dyn SubagentRuntimeHook>) -> Self {
        self.subagent_hook = Some(hook);
        self
    }

    /// Declares the session this tool's agent runs under (set by a host once it knows the id).
    pub fn set_host_session(&self, session: impl Into<String>) {
        *self
            .host_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session.into());
    }

    /// The session this tool's agent runs under, when it is a subagent.
    fn host_session(&self) -> Option<String> {
        self.host_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Restricts spawnable agent ids (permission scoping). Empty = allow all.
    pub fn with_allowed_agents(mut self, allowed: impl IntoIterator<Item = String>) -> Self {
        self.allowed_agents = allowed.into_iter().collect();
        self
    }

    /// Whether the parent's plan mode is propagated into the child prompt.
    pub fn with_plan_propagation(mut self, enabled: bool) -> Self {
        self.propagate_plan_mode = enabled;
        self
    }

    /// Registers the tool into a toolkit.
    pub fn register(toolkit: &agentscope_core::tool::Toolkit, tool: Arc<Self>) {
        toolkit.register_tool(tool);
    }

    fn permitted(&self, agent_id: &str) -> bool {
        self.allowed_agents.is_empty() || self.allowed_agents.contains(agent_id)
    }

    /// Registers a freshly created subagent under a new `agent_key` (and label),
    /// returning `(agent_key, child_session_id)`.
    ///
    /// Test-only: production callers mint the instance id before the agent is built (so the
    /// child's journal is keyed by it) and register through [`Self::register_live_at`].
    #[cfg(test)]
    fn register_live(
        &self,
        agent_id: &str,
        label: Option<&str>,
        agent: Arc<dyn CallableAgent>,
        repair: Option<Arc<dyn SubagentSessionRepair>>,
        pins_parent_model: bool,
    ) -> (String, String) {
        let uuid = uuid::Uuid::new_v4();
        let key = format!("agent:{agent_id}:{uuid}");
        let session_id = format!("sub-{uuid}");
        self.register_live_at(
            key.clone(),
            session_id.clone(),
            agent_id,
            label,
            agent,
            repair,
            pins_parent_model,
        );
        (key, session_id)
    }

    /// Registers an agent under an existing `(agent_key, child_session)` pair.
    ///
    /// Used by `agent_send` when it revives a subagent whose entry died with the previous
    /// process: the transcript still carries the original key, so the rebuilt child must take
    /// that key over instead of minting a new one. A new key would orphan the handle the model
    /// already copied and fork the subagent's card into two.
    #[allow(clippy::too_many_arguments)]
    fn register_live_at(
        &self,
        key: String,
        session_id: String,
        agent_id: &str,
        label: Option<&str>,
        agent: Arc<dyn CallableAgent>,
        repair: Option<Arc<dyn SubagentSessionRepair>>,
        pins_parent_model: bool,
    ) {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key,
                SpawnedAgent {
                    agent_id: agent_id.to_string(),
                    session_id,
                    label: label.map(str::to_string),
                    agent,
                    repair,
                    pins_parent_model,
                    finished: false,
                    last_used: 0,
                    turn_lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
    }

    /// Resolves an `agent_key` from either the explicit key or a `label`.
    fn resolve_key(
        &self,
        agent_key: Option<&str>,
        label: Option<&str>,
    ) -> std::result::Result<String, String> {
        match (agent_key, label) {
            (Some(_), Some(_)) => Err("Error: Provide either agent_key or label, not both.".into()),
            (None, None) => Err("Error: Either agent_key or label is required.".into()),
            (Some(k), None) => Ok(k.trim().to_string()),
            (None, Some(l)) => self
                .live
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .labels
                .get(&l.trim().to_lowercase())
                .cloned()
                .ok_or_else(|| format!("Error: Unknown label: {l}")),
        }
    }

    /// Snapshot of the live subagents as `(agent_key, agent_id, session_id, label)`.
    pub fn live_agents(&self) -> Vec<(String, String, String, Option<String>)> {
        let mut out: Vec<_> = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.agent_id.clone(),
                    v.session_id.clone(),
                    v.label.clone(),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn live_agent(
        &self,
        key: &str,
    ) -> Option<(
        String,
        String,
        Arc<dyn CallableAgent>,
        Option<Arc<dyn SubagentSessionRepair>>,
        bool,
    )> {
        let mut live = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = live.entries.get(key)?;
        let out = (
            entry.agent_id.clone(),
            entry.session_id.clone(),
            Arc::clone(&entry.agent),
            entry.repair.clone(),
            entry.pins_parent_model,
        );
        // A follow-up turn is about to run: the entry is live again, not a finished one that
        // eviction may drop.
        live.touch(key);
        Some(out)
    }

    /// Rebuilds a subagent whose live entry died with a previous process.
    ///
    /// The in-memory registry only holds the agents *this* process spawned, so after a restart
    /// every `agent_key` still present in the transcript resolved to nothing: `agent_send`
    /// answered "Unknown or expired agent_key" and a cancelled (or otherwise finished) subagent
    /// was unreachable even though its task record and its own persisted session were intact.
    ///
    /// The task record is the surviving source of truth: the child is re-materialised from its
    /// declaration and registered under the **same** key and child session id, so the card does
    /// not fork and the child continues the conversation it already had (its session id is
    /// derived from the declaration + parent session, not minted per spawn).
    async fn revive(
        &self,
        key: &str,
        ctx: &ToolExecutionContext,
    ) -> std::result::Result<
        (
            String,
            String,
            Arc<dyn CallableAgent>,
            Option<Arc<dyn SubagentSessionRepair>>,
            bool,
        ),
        String,
    > {
        self.revive_inner(key, ctx, false).await
    }

    /// [`Self::revive`] with the ownership check relaxed for a caller that has already claimed
    /// the record through [`TaskRepository::claim_task`](crate::agent::subagent::task::TaskRepository::claim_task).
    ///
    /// `claimed` skips the liveness refusal: after a claim the record names this process as the
    /// owner, so the lease-based check would call it "still running" and reject the very resume
    /// that claim authorised.
    async fn revive_inner(
        &self,
        key: &str,
        ctx: &ToolExecutionContext,
        claimed: bool,
    ) -> std::result::Result<
        (
            String,
            String,
            Arc<dyn CallableAgent>,
            Option<Arc<dyn SubagentSessionRepair>>,
            bool,
        ),
        String,
    > {
        let unknown = || {
            format!(
                "Error: Unknown or expired agent_key: {key}. Use agent_list to see active \
                 subagents."
            )
        };
        let Some((key_agent_id, child_session)) = parse_agent_key(key) else {
            return Err(unknown());
        };
        let Some(repo) = self.tasks.clone() else {
            return Err(unknown());
        };
        let session = task_session_key_from_runtime(&ctx.runtime);
        let lookup = task_lookup(ctx, &session);
        let Some(record) = repo
            .list_tasks(&lookup, &session, None)
            .await
            .into_iter()
            .find(|task| task.sub_session_id().as_deref() == Some(child_session.as_str()))
        else {
            return Err(unknown());
        };
        // The record's role is authoritative: the key only carries what the transcript kept.
        let agent_id = record.agent_id().to_string();
        if agent_id != key_agent_id {
            return Err(format!(
                "Error: agent_key {key} names '{key_agent_id}' but the recorded task ran \
                 '{agent_id}'; refusing to revive it under a different role."
            ));
        }
        // Never drive a child session another live process is already running: two processes
        // writing one transcript would interleave their turns. A record left behind by a process
        // that died is fair game, which is what makes resuming after a crash work.
        if !record.get_task_status().is_terminal() && !claimed {
            let liveness = repo
                .non_terminal_liveness(&lookup, &session, record.task_id())
                .await;
            if liveness == TaskLiveness::Owned {
                return Err(format!(
                    "Error: subagent '{agent_id}' (agent_key {key}) is still running; wait for it \
                     to finish or cancel it before sending another message."
                ));
            }
        }
        let declaration = self.manager.get_declaration(&agent_id);
        let pins_parent_model = declaration
            .as_ref()
            .map(|decl| {
                decl.model
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .is_none()
            })
            .unwrap_or(true);
        let Some((agent, repair)) = self.manager.create_agent_with_repair_if_present(
            &agent_id,
            &child_runtime(ctx, record.is_described().then_some(child_session.as_str())),
        ) else {
            return Err(format!(
                "Error: subagent '{agent_id}' (agent_key {key}) has a recorded task but is not \
                 registered in this process, so it cannot be revived."
            ));
        };
        self.register_live_at(
            key.to_string(),
            child_session.clone(),
            &agent_id,
            None,
            Arc::clone(&agent),
            repair.clone(),
            pins_parent_model,
        );
        // The host must know the child id again: permission prompts and nested progress are
        // routed by child session, and the previous process' routing died with it.
        if let Some(hook) = &self.subagent_hook {
            let parent = self.host_session();
            hook.on_child_ready(parent.as_deref(), &child_session, &agent);
        }
        Ok((agent_id, child_session, agent, repair, pins_parent_model))
    }

    /// Announces a spawned-or-restored child in-band (Java
    /// `AgentSpawnTool#withSubagentExposedEvent`).
    ///
    /// A restore re-announces the child on purpose: the forwarder's routing table, the client's
    /// card state and OpenIDEA's `openidea_background_tasks` live set all died with the previous
    /// process, and all three are derived from this `Running` frame. Without it a resumed child
    /// would render nowhere and would not hold the process open.
    fn announce_child(
        &self,
        key: &str,
        agent_id: &str,
        child_session: &str,
        label: Option<&str>,
        model: Option<String>,
        parent: Option<&str>,
        prompt: Option<&str>,
    ) {
        let exposure = SubagentExposure {
            subagent_id: key.to_string(),
            agent_id: agent_id.to_string(),
            session_id: child_session.to_string(),
            label: label.map(str::to_string),
            model,
            role: Some(agent_id.to_string()),
            parent_session: parent.map(str::to_string),
            prompt: prompt.map(str::to_string),
        };
        if let Some(sink) = &self.exposure_sink {
            sink.record(exposure.clone());
        }
        // A host rendering subagents reads the out-of-band channel, which has no middleware
        // step to carry the exposure: send it here, before the child's first event.
        if let Some(events) = &self.event_sink {
            let _ = events.send(SubagentFrame {
                parent_session: parent.map(str::to_string),
                child_session: child_session.to_string(),
                event: exposure.into_event(),
            });
        }
    }

    /// Re-activates the subagents whose run stopped without an outcome.
    ///
    /// A background run does not survive its process: a crash, a product hand-off or a stopped
    /// conversation leaves the record (and the child's own journal) behind but nobody driving
    /// it. Every resumable record is claimed, rebuilt and given its next turn — with the same
    /// task id, so a client that reconnects sees the same card continue instead of a new one.
    ///
    /// The prompts differ on purpose: a run that never reached the child (`Pending`) is given
    /// its original prompt, while one that was already working is told to continue. Replaying
    /// the original prompt there would duplicate finished work.
    pub async fn restore_stalled(&self, ctx: &ToolExecutionContext) -> Vec<RestoredSubagent> {
        let Some(repo) = self.tasks.clone() else {
            return Vec::new();
        };
        let session_id = task_session_key_from_runtime(&ctx.runtime);
        let lookup = task_lookup(ctx, &session_id);
        let mut restored = Vec::new();
        for resume in repo.list_resumable(&lookup, &session_id).await {
            if resume.resume_attempts >= MAX_RESUME_ATTEMPTS {
                tracing::warn!(
                    task = %resume.task_id,
                    attempts = resume.resume_attempts,
                    "subagent record exceeded its resume budget; leaving it interrupted"
                );
                continue;
            }
            let Some(child_session) = resume.child_session.clone() else {
                continue;
            };
            // The child session is `sub-<uuid>`; the task key is the same uuid.
            let Some(uuid) = child_session.strip_prefix("sub-") else {
                continue;
            };
            if !repo.claim_task(&lookup, &session_id, &resume.task_id).await {
                // Another live process owns it, or it settled between the read and the claim.
                continue;
            }
            let key = format!("agent:{}:{uuid}", resume.agent_id);
            let Ok((agent_id, child_session, agent, repair, pins_parent_model)) =
                self.revive_inner(&key, ctx, true).await
            else {
                tracing::warn!(
                    task = %resume.task_id,
                    "subagent could not be rebuilt for a resume"
                );
                continue;
            };
            // Re-announce the child before its first event: the previous process' routing
            // table, the client's card and (for OpenIDEA) the `openidea_background_tasks` live
            // set all died with it, and all three are rebuilt from this `Running` frame.
            let parent = self.host_session();
            self.announce_child(
                &key,
                &agent_id,
                &child_session,
                resume.spec.label.as_deref(),
                agent.model_name(),
                parent.as_deref(),
                Some(resume.spec.prompt.as_str()),
            );
            let replayed_prompt = matches!(resume.status, TaskStatus::Pending);
            let prompt = if replayed_prompt {
                resume.spec.prompt.clone()
            } else {
                RESUME_PROMPT.to_string()
            };
            let effective_prompt = self.build_prompt(&prompt, resume.spec.plan_mode);
            let pinned_model = if pins_parent_model {
                self.model_slot.as_ref().and_then(|slot| slot.get())
            } else {
                None
            };
            let child_budget = self.child_budget(&JsonMap::new());
            let events = self.event_sink.clone();
            let live = Arc::clone(&self.live);
            let finished_key = key.clone();
            let turn_lock = self.turn_lock(&key);
            let task_child_session = child_session.clone();
            let host_session = parent.clone();
            // Built before the task is spawned: an abort before its first poll still sends the
            // closing frame (the guard lives inside the future from creation).
            let closing = SubagentFinishedOnDrop::new(
                &events,
                &host_session,
                &task_child_session,
                child_source_path(
                    host_session.as_deref(),
                    agent.agent_id(),
                    &task_child_session,
                ),
            );
            let spec = TaskRunSpec::Adopted {
                future: tokio::spawn(async move {
                    let _release = FinishedOnDrop {
                        live,
                        key: finished_key,
                    };
                    // The child journal has one writer: a resume of a run that is still
                    // unwinding waits instead of failing to open the session.
                    let _serial = match turn_lock {
                        Some(lock) => Some(lock.lock_owned().await),
                        None => None,
                    };
                    let outcome = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                        run_child_turn(
                            agent,
                            repair,
                            effective_prompt,
                            JsonMap::new(),
                            task_child_session,
                            host_session,
                            events,
                            pinned_model,
                            child_budget,
                            Some(closing),
                        ),
                    ))
                    .await;
                    match outcome {
                        Ok(result) => result,
                        Err(panic) => panicked_turn(&panic),
                    }
                }),
                child_session: Some(child_session.clone()),
                wake_on_completion: None,
            }
            // Keep the wake policy the original submission carried: a resume must not turn a
            // "do not wake me" child into one that starts a turn for the parent.
            .with_wake_on_completion(resume.wake_on_completion);
            repo.put_task(&lookup, &resume.task_id, &agent_id, &session_id, spec)
                .await;
            // The description must survive the rewrite: `put_task` starts a fresh record, and
            // without it the next process could not resume this run again.
            repo.describe_task(&lookup, &session_id, &resume.task_id, resume.spec.clone())
                .await;
            restored.push(RestoredSubagent {
                agent_id,
                child_session,
                task_id: resume.task_id,
                replayed_prompt,
            });
        }
        restored
    }

    /// Marks a child's last run finished, releasing it from the registry's eviction budget.
    ///
    /// Called from the child's own background task, which is why the registry is an `Arc`: a
    /// long-lived parent otherwise kept a strong reference to every child it had ever spawned.
    fn mark_finished(live: &Mutex<LiveRegistry>, key: &str) {
        live.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finish(key);
    }

    /// Interrupts every live subagent (parent-level cancel; mirrors a prompt cancellation
    /// reaching the children too). Returns how many were signalled.
    pub fn interrupt_all(&self) -> usize {
        let agents: Vec<Arc<dyn CallableAgent>> = {
            let mut live = self
                .live
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let keys: Vec<String> = live.entries.keys().cloned().collect();
            let mut agents = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(entry) = live.entries.get_mut(&key) {
                    entry.last_used = 0;
                    agents.push(Arc::clone(&entry.agent));
                }
            }
            agents
        };
        for agent in &agents {
            agent.interrupt();
        }
        agents.len()
    }

    /// Interrupts the live subagent that owns `child_session` (a client cancel addressed to the
    /// child's own session id). Returns whether such a subagent is still live.
    ///
    /// Only the agent is interrupted, never its background task: aborting the task would drop
    /// the child's run mid-tool and leave an unknown tool outcome in its journal, which makes
    /// every later `agent_send` to that `agent_key` fail until it is repaired.
    pub fn cancel_subagent(&self, child_session: &str) -> bool {
        let agent = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .values()
            .find(|spawned| spawned.session_id == child_session)
            .map(|spawned| Arc::clone(&spawned.agent));
        match agent {
            Some(agent) => {
                agent.interrupt();
                true
            }
            None => false,
        }
    }

    /// The lock that serializes the turns of `key`, when the child is live.
    fn turn_lock(&self, key: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .get(key)
            .map(|entry| Arc::clone(&entry.turn_lock))
    }

    /// Next background task id for `kind` (`spawn` / `send`).
    fn next_task_id(&self, kind: &str) -> String {
        format!("{kind}-{}", self.counter.fetch_add(1, Ordering::Relaxed))
    }

    /// A label must be unique across the subagents this tool owns.
    fn label_in_use(&self, label: &str) -> bool {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .labels
            .contains_key(&label.to_lowercase())
    }

    /// Cancels a locally spawned background task (`end` semantics). Returns
    /// whether a running task was found and cancelled.
    pub fn end_spawn(&self, session_id: &str, task_id: &str) -> bool {
        let key = format!("{session_id}:{task_id}");
        let task = self
            .active_local
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned();
        match task {
            Some(t) => {
                t.cancel();
                true
            }
            None => false,
        }
    }

    fn build_prompt(&self, prompt: &str, plan_mode_active: bool) -> String {
        if self.propagate_plan_mode && plan_mode_active {
            format!(
                "<plan-mode-note>The parent agent is currently in PLAN MODE. Research and \
                 draft a plan; do not implement.</plan-mode-note>\n\n{prompt}"
            )
        } else {
            prompt.to_string()
        }
    }
}

fn opt_str<'a>(args: &'a JsonMap, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// The per-run wake policy from `wake_on_completion`, when the caller set one (#4530).
///
/// `false` still delivers the result to the parent; it only avoids starting an extra turn for
/// it. `None` keeps the host behaviour.
fn wake_on_completion(args: &JsonMap) -> Option<bool> {
    args.get("wake_on_completion")
        .and_then(|value| value.as_bool())
}

/// Metadata of the most recent parent message that carries any.
///
/// A subagent receives the parent's request context, not just its text: tenant/user routing and
/// trace correlation live in the message metadata.
fn parent_message_metadata(ctx: &ToolExecutionContext) -> JsonMap {
    ctx.conversation_history()
        .into_iter()
        .rev()
        .find(|message| !message.metadata().is_empty())
        .map(|message| message.metadata().clone())
        .unwrap_or_default()
}

#[async_trait]
impl Tool for AgentSpawnTool {
    fn name(&self) -> &str {
        "agent_spawn"
    }

    /// A spawn never blocks: the run is submitted as a background task and its result is
    /// delivered back to the parent, so the parent turn continues immediately.
    fn description(&self) -> &str {
        "Spawn a registered subagent with a prompt. The run starts in the background and its \
         reply arrives later as a <system-reminder>; the response carries agent_key / agent_id / \
         session_id / task_id. Pass agent_key verbatim to agent_send for follow-up turns."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "description": "Subagent name to spawn"},
                "prompt": {"type": "string", "description": "Task prompt for the subagent. For coding tasks, also include the `<编码指南>` section from your own system prompt (the coding guidelines, verbatim) so the subagent follows the same rules"},
                "label": {"type": "string", "description": "Optional human-readable name for addressing this subagent via agent_send"},
                "task_id": {"type": "string", "description": "Optional explicit task id for the background run"},
                "timeout_seconds": {"type": "integer", "description": "Optional total wall-clock cap for this child turn, in seconds (default 86400); a turn that streams no event for 600s is interrupted anyway, and 0 disables both bounds"},
                "wake_on_completion": {"type": "boolean", "description": "Optional. false still delivers this run's result to you but does not start an extra turn for it; omit to keep the host behaviour"}
            },
            "required": ["agent", "prompt"]
        })
    }

    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let Some(agent_id) = opt_str(&args, "agent").map(str::to_string) else {
            return Ok(ToolResultBlock::error("Missing string argument: agent"));
        };
        let Some(prompt) = opt_str(&args, "prompt").map(str::to_string) else {
            return Ok(ToolResultBlock::error("Missing string argument: prompt"));
        };
        let label = opt_str(&args, "label")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // Permission scoping + registry presence (PRIMARY-only agents rejected).
        if !self.permitted(&agent_id) {
            return Ok(ToolResultBlock::error(format!(
                "Agent '{agent_id}' is not in the list of spawnable agents."
            )));
        }
        if let Some(l) = &label {
            if self.label_in_use(l) {
                return Ok(ToolResultBlock::error(format!(
                    "Error: Label already in use: {l}"
                )));
            }
        }

        // A declaration carrying a remote URL routes to the agent-protocol transport
        // (Java `runRemoteTask`) instead of an in-process local run.
        let declaration = self.manager.get_declaration(&agent_id);
        // A declaration that names its own model resolved it through `model_resolver` when the
        // child was built; pinning the parent model on the turn would outrank it. Everything
        // else keeps following the parent's runtime model switch.
        let pins_parent_model = declaration
            .as_ref()
            .map(|decl| {
                decl.model
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .is_none()
            })
            .unwrap_or(true);
        let remote = declaration.as_ref().filter(|d| d.is_remote());

        let plan_active = ctx
            .runtime
            .get("plan_mode_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let effective_prompt = self.build_prompt(&prompt, plan_active);
        // `sessionId` is the key every harness tool shares (`TaskTool` reads the
        // same one), so the run lands in the session that queries and delivers it.
        let session_id = task_session_key_from_runtime(&ctx.runtime);

        // A child's journal is per *instance*: mint the id before the agent is built so the
        // factory derives the child session from it. A declaration-derived id would make two
        // children of one declaration share a transcript (one could read and write the other's
        // history), and would make a resume collide with a sibling's writer lease.
        let instance_uuid = uuid::Uuid::new_v4();
        let instance = format!("sub-{instance_uuid}");
        // Local targets are instantiated eagerly so the spawned instance stays
        // addressable via `agent_key`/`label` for later `agent_send` turns.
        let local_agent = if remote.is_none() {
            match self.manager.create_agent_with_repair_if_present(
                &agent_id,
                &child_runtime(&ctx, Some(&instance)),
            ) {
                Some(pair) => Some(pair),
                None => {
                    return Ok(ToolResultBlock::error(format!(
                        "No spawnable subagent named '{agent_id}' is registered."
                    )))
                }
            }
        } else {
            None
        };

        // The run is always a background task: the repository owns execution and the
        // subagent middleware delivers the result back through a `<system-reminder>`.
        let Some(repo) = self.tasks.clone() else {
            return Ok(ToolResultBlock::error(
                "Error: agent_spawn needs a task repository to run the subagent in the \
                 background; the host did not attach one.",
            ));
        };
        let rt = ctx_runtime(&ctx);
        // The default budget keeps a stuck child from leaving the parent waiting forever; `0`
        // is the explicit opt-out for a host that wants the previous unbounded behavior.
        let child_budget = self.child_budget(&args);
        let task_id = opt_str(&args, "task_id")
            .map(str::to_string)
            .unwrap_or_else(|| self.next_task_id("spawn"));

        let mut header = String::new();
        // The spawning message's metadata (tenant, trace id, ...) travels with the child prompt:
        // a subagent that only received the text lost the parent's request context.
        let parent_metadata = parent_message_metadata(&ctx);
        let spec = if let Some(decl) = remote {
            if !parent_metadata.is_empty() {
                // The remote spec only carries `input`, so the metadata cannot be forwarded
                // without inventing a protocol field: say so instead of dropping it silently.
                tracing::warn!(
                    agent = %agent_id,
                    keys = ?parent_metadata.keys().collect::<Vec<_>>(),
                    "remote subagent run has no metadata channel; the parent message metadata \
                     is not forwarded"
                );
            }
            remote_spec(decl, &agent_id, &effective_prompt)
        } else {
            let (exec_agent, repair) = local_agent.expect("local agent");
            let key = format!("agent:{agent_id}:{instance_uuid}");
            let child_session = instance.clone();
            self.register_live_at(
                key.clone(),
                child_session.clone(),
                &agent_id,
                label.as_deref(),
                Arc::clone(&exec_agent),
                repair.clone(),
                pins_parent_model,
            );
            // The child's user-visible id now exists: let the host route its own protocol
            // traffic (permission prompts, nested progress) before it starts.
            let parent = self.host_session();
            if let Some(hook) = &self.subagent_hook {
                hook.on_child_ready(parent.as_deref(), &child_session, &exec_agent);
            }
            // The subagent is now user-addressable, so announce it in-band (Java
            // `AgentSpawnTool#withSubagentExposedEvent`), before the child task is spawned below,
            // so the announcement always precedes the child's first event.
            self.announce_child(
                &key,
                &agent_id,
                &child_session,
                label.as_deref(),
                exec_agent.model_name(),
                parent.as_deref(),
                Some(prompt.as_str()),
            );
            header = format!("{}\n", spawn_header(&key, &agent_id, &child_session));
            let turn_lock = self.turn_lock(&key);
            let live = Arc::clone(&self.live);
            let finished_key = key;
            let event_sink = self.event_sink.clone();
            let task_child_session = child_session.clone();
            // Built before the task is spawned: an abort before its first poll still sends the
            // closing frame (the guard lives inside the future from creation).
            let closing = SubagentFinishedOnDrop::new(
                &event_sink,
                &parent,
                &task_child_session,
                child_source_path(
                    parent.as_deref(),
                    exec_agent.agent_id(),
                    &task_child_session,
                ),
            );
            let pinned_model = if pins_parent_model {
                self.model_slot.as_ref().and_then(|slot| slot.get())
            } else {
                None
            };
            TaskRunSpec::Adopted {
                future: tokio::spawn(async move {
                    // Released on every exit path, including an abort: a cancelled turn drops
                    // this future, and an entry left `finished = false` could never be evicted.
                    let _release = FinishedOnDrop {
                        live: Arc::clone(&live),
                        key: finished_key,
                    };
                    // One child owns one journal session, and its writer lease is exclusive:
                    // a turn that overlapped an earlier one used to fail to open the session.
                    let _serial = match turn_lock {
                        Some(lock) => Some(lock.lock_owned().await),
                        None => None,
                    };
                    run_child_turn(
                        exec_agent,
                        repair,
                        effective_prompt,
                        parent_metadata,
                        task_child_session,
                        parent,
                        event_sink,
                        pinned_model,
                        child_budget,
                        Some(closing),
                    )
                    .await
                }),
                // Persist the live card id: `session/load` replays this exact child instead of
                // inventing a different one from the task id.
                child_session: Some(child_session),
                wake_on_completion: None,
            }
        };

        let spec = spec.with_wake_on_completion(wake_on_completion(&args));
        let bg = repo
            .put_task(&rt, &task_id, &agent_id, &session_id, spec)
            .await;

        // Delivery confirmation: a submission the repository never registered cannot run,
        // so reporting it as "started" would silently lose the subagent's work.
        if repo.get_task(&rt, &session_id, &task_id).await.is_none() {
            return Ok(ToolResultBlock::error(format!(
                "Error: subagent '{agent_id}' was not started: task '{task_id}' was not \
                 registered by the task repository."
            )));
        }

        // Persist what the run was asked to do. The record used to keep only the outcome, so a
        // crash left nothing to rebuild the turn from; this description is what makes a resume
        // possible (and what keeps the resumed card's label).
        repo.describe_task(
            &rt,
            &session_id,
            &task_id,
            TaskResumeSpec {
                prompt,
                label: label.clone(),
                plan_mode: plan_active,
                model: declaration
                    .as_ref()
                    .and_then(|decl| decl.model.clone())
                    .filter(|id| !id.trim().is_empty()),
                resumable: true,
            },
        )
        .await;

        {
            // Drop the handles of tasks that already settled: the map used to keep every
            // spawned/sent task for the parent's whole lifetime.
            let mut active = self
                .active_local
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.retain(|_, task| !task.is_completed());
            active.insert(format!("{session_id}:{task_id}"), bg);
        }

        Ok(ToolResultBlock::text(format!(
            "{header}\ntask_id: {task_id}\nSubagent '{agent_id}' started in the background. Its \
             result is delivered back to you as a <system-reminder>; call \
             task_output('{task_id}') only if you need to wait for it now."
        )))
    }
}

/// Why a child turn's budget ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnTimeout {
    /// The whole turn hit its hard cap.
    Total,
    /// The turn stopped streaming events for its idle window.
    Idle,
}

/// The result text of a timed-out child turn.
///
/// A normal result, not an error, on purpose: the child was interrupted, but its work is kept
/// and the parent resumes it by sending `继续`.
fn timeout_report(reason: TurnTimeout, total: Duration, idle: Duration) -> String {
    let why = match reason {
        TurnTimeout::Total => format!("it hit its {}s total budget", total.as_secs()),
        TurnTimeout::Idle => format!("it produced no progress for {}s", idle.as_secs()),
    };
    format!(
        "Subagent turn timed out: {why}, so it was interrupted. Everything done so far is kept \
         in the subagent's session; send `继续` (continue) with agent_send to resume it from \
         where it stopped."
    )
}

/// Drives one child turn to completion inside its background task.
///
/// With an event sink attached, the turn streams the child's events to the host while it runs
/// and closes the child's activity with a `subagent_finished` marker; without one it is exactly
/// the previous blocking `call`.
///
/// `budget` bounds the turn: `total` caps the whole run while `idle` is refreshed by every
/// event the child streams, so a subagent that keeps working is never cut at a fixed duration.
/// Running out of either interrupts the child and returns a *normal* result — never an error —
/// because the work done so far is kept and the parent resumes it by sending `继续`.
async fn run_child_turn(
    agent: Arc<dyn CallableAgent>,
    repair: Option<Arc<dyn SubagentSessionRepair>>,
    prompt: String,
    metadata: JsonMap,
    child_session: String,
    parent: Option<String>,
    sink: Option<SubagentEventSink>,
    pinned_model: Option<Arc<dyn Model>>,
    budget: ChildTurnBudget,
    closing: Option<SubagentFinishedOnDrop>,
) -> Result<String> {
    /// How the watchdog stopped: the turn finished, or its budget ran out.
    enum Exit {
        Done(Result<String>),
        Expired(TurnTimeout),
    }

    let mut timed_out = false;
    // The background caller builds the guard before spawning its task, so an abort that lands
    // before this future is first polled (or while it waits for the turn lock) still sends the
    // closing frame. Direct callers (tests) get one built here.
    let mut closing = closing.unwrap_or_else(|| {
        SubagentFinishedOnDrop::new(
            &sink,
            &parent,
            &child_session,
            child_source_path(parent.as_deref(), agent.agent_id(), &child_session),
        )
    });
    // Only a streaming turn reports progress: without a sink there is nothing to refresh the
    // idle window with, so such a turn is bounded by `total` alone.
    let refreshed_by_events = sink.is_some();
    let progress: Arc<tokio::sync::Notify> = Arc::new(tokio::sync::Notify::new());
    let outcome = match budget.total {
        Some(total) => {
            let watchdog = Arc::clone(&agent);
            let settle = repair.clone();
            let work = run_child_turn_work(
                agent,
                repair,
                prompt,
                metadata,
                child_session.clone(),
                parent.clone(),
                sink.clone(),
                Some(Arc::clone(&progress)),
                pinned_model,
            );
            tokio::pin!(work);
            let started = tokio::time::Instant::now();
            let mut last_progress = started;
            let exit = loop {
                let total_deadline = started + total;
                let deadline = if refreshed_by_events {
                    (last_progress + budget.idle).min(total_deadline)
                } else {
                    total_deadline
                };
                if tokio::time::Instant::now() >= deadline {
                    // The `total` cap wins a tie: it is the narrower promise of the two.
                    break Exit::Expired(if deadline == total_deadline {
                        TurnTimeout::Total
                    } else {
                        TurnTimeout::Idle
                    });
                }
                tokio::select! {
                    outcome = &mut work => break Exit::Done(outcome),
                    _ = tokio::time::sleep_until(deadline) => {}
                    _ = progress.notified() => last_progress = tokio::time::Instant::now(),
                }
            };
            match exit {
                Exit::Done(outcome) => outcome,
                Exit::Expired(reason) => {
                    timed_out = true;
                    // Stop the child: a turn nobody waits for must not keep a provider call
                    // running (and billed) in the background.
                    watchdog.interrupt();
                    // The turn may have died mid-tool, which leaves an unknown outcome that
                    // makes every later open of that session fail. Settle it, but never let the
                    // settlement itself hold the report past its grace window.
                    if let Some(repair) = settle {
                        let _ =
                            tokio::time::timeout(CHILD_TURN_TIMEOUT_GRACE, repair.repair()).await;
                    }
                    Ok(timeout_report(reason, total, budget.idle))
                }
            }
        }
        None => {
            run_child_turn_work(
                agent,
                repair,
                prompt,
                metadata,
                child_session.clone(),
                parent.clone(),
                sink.clone(),
                Some(progress),
                pinned_model,
            )
            .await
        }
    };
    closing.send(&outcome, timed_out);
    outcome
}

/// The body of one child turn: run it, settle a journal left stranded by a cancel, and replay
/// the prompt once. [`run_child_turn`] owns the budget and the closing marker.
async fn run_child_turn_work(
    agent: Arc<dyn CallableAgent>,
    repair: Option<Arc<dyn SubagentSessionRepair>>,
    prompt: String,
    metadata: JsonMap,
    child_session: String,
    parent: Option<String>,
    sink: Option<SubagentEventSink>,
    progress: Option<Arc<tokio::sync::Notify>>,
    pinned_model: Option<Arc<dyn Model>>,
) -> Result<String> {
    match child_turn(
        &agent,
        prompt.clone(),
        metadata.clone(),
        &child_session,
        parent.as_deref(),
        sink.as_ref(),
        progress.as_ref(),
        pinned_model.clone(),
    )
    .await
    {
        Ok(text) => Ok(text),
        // A turn cancelled mid-tool leaves an unknown outcome in the journal, which makes every
        // later open of that session fail. Settle it (recording `interrupted`, never success)
        // and replay this prompt once instead of leaving the `agent_key` permanently unusable.
        //
        // A failed repair is an ordinary error result: the host still has to be told the child
        // stopped, so the outcome is folded instead of returned with `?`.
        Err(err) => match repair {
            Some(repair) if is_unreconciled(&err) => match repair.repair().await {
                Ok(_) => {
                    child_turn(
                        &agent,
                        prompt,
                        metadata,
                        &child_session,
                        parent.as_deref(),
                        sink.as_ref(),
                        progress.as_ref(),
                        pinned_model,
                    )
                    .await
                }
                Err(repair_error) => Err(repair_error),
            },
            _ => Err(err),
        },
    }
}

/// Runs one child turn, streaming its events to `sink` when the host asked for them.
async fn child_turn(
    agent: &Arc<dyn CallableAgent>,
    prompt: String,
    metadata: JsonMap,
    child_session: &str,
    parent: Option<&str>,
    sink: Option<&SubagentEventSink>,
    progress: Option<&Arc<tokio::sync::Notify>>,
    pinned_model: Option<Arc<dyn Model>>,
) -> Result<String> {
    let message = if metadata.is_empty() {
        Msg::user(prompt)
    } else {
        // The parent's message metadata (tenant, trace id, ...) is part of the request context
        // the child must run under; sending only the text dropped it.
        Msg::builder()
            .role(MsgRole::User)
            .text_content(prompt)
            .metadata(metadata)
            .build()
    };
    let messages = vec![message];
    // A child turn pins the model the parent is running right now, so the middlewares that
    // resolve their own model (conversation compaction) summarise with the same object as the
    // parent instead of the one captured when the child was built.
    let result = match sink {
        Some(events) => {
            let events = events.clone();
            let refresh = progress.cloned();
            let child = child_session.to_string();
            let parent = parent.map(str::to_string);
            // The child's own events carry the spawned instance, not just its type
            // (Java `buildSourcePath`).
            let source = child_source_path(parent.as_deref(), agent.agent_id(), child_session);
            let forward = Arc::new(move |event: AgentEvent| {
                // Every event is progress: it refreshes the turn's idle window.
                if let Some(progress) = &refresh {
                    progress.notify_one();
                }
                let _ = events.send(SubagentFrame {
                    parent_session: parent.clone(),
                    child_session: child.clone(),
                    event: event.with_source(source.clone()),
                });
            });
            agent
                .call_streaming_with_pinned_model(messages, forward, pinned_model)
                .await
        }
        None => agent.call_with_pinned_model(messages, pinned_model).await,
    };
    result.map(|m| render_message_text(&m, true))
}

/// The marker closing a subagent's activity in the out-of-band channel.
///
/// A `Custom` event rather than a dedicated [`AgentEventType`](agentscope_core::event::AgentEventType)
/// variant: the child's events are replayed to a host that already switches on
/// `fields["kind"]` for other in-band markers (compaction), and a new enum variant would force
/// every exhaustive event match in the workspace to grow a branch for a frame only this channel
/// ever carries.
fn finished_event(outcome: &Result<String>, timed_out: bool) -> AgentEvent {
    let mut fields = JsonMap::new();
    fields.insert("kind".to_string(), serde_json::json!("subagent_finished"));
    let (state, error) = if timed_out {
        // A host can tell a budget expiry from a provider failure without parsing text, and an
        // expired turn is not a failure: the report is a normal result the parent can resume.
        ("timeout", None)
    } else {
        match outcome {
            Ok(_) => ("success", None),
            Err(agentscope_core::Error::Cancelled(_))
            | Err(agentscope_core::Error::Interrupted(_)) => ("cancelled", None),
            Err(error) => ("error", Some(error.to_string())),
        }
    };
    fields.insert("outcome".to_string(), serde_json::json!(state));
    if timed_out {
        // A host can tell a budget expiry from a provider failure without parsing text.
        fields.insert("errorKind".to_string(), serde_json::json!("timeout"));
    }
    if let Some(error) = error {
        fields.insert("error".to_string(), serde_json::json!(error));
    }
    AgentEvent::with_fields(AgentEventType::Custom, fields)
}

/// A panic that escaped a child turn, as the result its parent receives.
///
/// A `tokio` task that panics is dropped silently: the parent would wait for a reply that never
/// comes. On a `panic = "abort"` build the process dies before this can run, which is what the
/// `--profile acp` (unwind) build exists for.
fn panicked_turn(payload: &(dyn std::any::Any + Send)) -> Result<String> {
    let message = if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_string()
    };
    tracing::error!(error = %message, "subagent turn panicked");
    Err(agentscope_core::Error::Agent(format!(
        "subagent turn panicked: {message}"
    )))
}

/// Whether a call was refused because the journal still holds an unknown tool outcome.
fn is_unreconciled(error: &agentscope_core::Error) -> bool {
    matches!(
        error,
        agentscope_core::Error::Journal(message) if message.contains("reconciliation required")
    )
}

/// The identity header every spawn response starts with, mirroring the Java
/// `formatSpawnInfo` block (the model copies `agent_key` verbatim into `agent_send`).
fn spawn_header(key: &str, agent_id: &str, session_id: &str) -> String {
    format!("agent_key: {key}\nagent_id: {agent_id}\nsession_id: {session_id}\nstatus: accepted")
}

/// The `source` path a child's forwarded events carry (Java `buildSourcePath`):
/// `parentSessionId/agentId/subagentSessionId`.
///
/// The child's own session id is the final segment, so two instances of the same subagent type
/// spawned by one parent stay apart. Consumers must treat `source` as one opaque grouping key:
/// the number of segments is not a call hierarchy.
fn child_source_path(parent: Option<&str>, agent_id: &str, child_session: &str) -> String {
    format!("{}/{agent_id}/{child_session}", parent.unwrap_or("main"))
}

/// Builds the remote agent-protocol run spec for a remote subagent declaration, mirroring
/// Java `runRemoteTask`'s submission context (streaming/detail/attributes).
fn remote_spec(decl: &SubagentDeclaration, agent_id: &str, input: &str) -> TaskRunSpec {
    let mut builder = RemoteSubmitContext::builder()
        .stream(decl.is_remote_streaming())
        .detail(decl.remote_stream_detail_or_default().wire_value());
    if let Some(attrs) = &decl.remote_context_attributes {
        builder = builder.attributes(attrs.clone());
    }
    TaskRunSpec::Remote {
        base_url: decl.url.clone().unwrap_or_default(),
        headers: decl.headers.clone(),
        agent_id: agent_id.to_string(),
        input: input.to_string(),
        context: Some(builder.build()),
        wake_on_completion: None,
    }
}

/// Splits an `agent_key` (`agent:<agent_id>:<uuid>`) into its agent id and child session id.
///
/// `None` for anything that is not the exact shape [`AgentSpawnTool::register_live`] mints: a
/// key that cannot be attributed to a child session cannot be revived from its task record.
fn parse_agent_key(key: &str) -> Option<(&str, String)> {
    let rest = key.trim().strip_prefix("agent:")?;
    let (agent_id, uuid) = rest.rsplit_once(':')?;
    if agent_id.is_empty() {
        return None;
    }
    // The child session id is built from the uuid, so a malformed one names a session that
    // can never exist: reject it instead of scanning the task list for it.
    let uuid = uuid::Uuid::parse_str(uuid).ok()?;
    Some((agent_id, format!("sub-{uuid}")))
}

/// Rebuilds the RuntimeContext a child factory is materialised under.
///
/// The identity fields are lifted out of the runtime map, not just copied along with it:
/// `RuntimeContext::session_id` reads its own field, and `derive_child_session_id` builds the
/// child's session id from it. Copying only the map left that derivation falling back to the
/// bare declaration name, so every child of one declaration shared a single session — a
/// follow-up turn could then read (and write) another child's transcript.
fn ctx_runtime(ctx: &ToolExecutionContext) -> agentscope_core::agent::RuntimeContext {
    let mut rt = agentscope_core::agent::RuntimeContext::default();
    for (k, v) in &ctx.runtime {
        rt.metadata.insert(k.clone(), v.clone());
    }
    if let Some(session_id) = runtime_str(&ctx.runtime, "sessionId") {
        rt.session_id = Some(session_id.to_string());
    }
    if let Some(user_id) = runtime_str(&ctx.runtime, "userId") {
        rt.user_id = Some(user_id.to_string());
    }
    rt
}

/// Rebuilds the [`RuntimeContext`] a child is materialised under, naming its instance.
///
/// The instance id is what makes the child's journal per instance (`sub-<uuid>`). Pass `None`
/// only for records written before the description existed: those children journal under the
/// declaration-derived id and must keep doing so, or a rebuilt child would open a fresh
/// journal and lose the conversation it already had.
fn child_runtime(
    ctx: &ToolExecutionContext,
    instance: Option<&str>,
) -> agentscope_core::agent::RuntimeContext {
    let mut rt = ctx_runtime(ctx);
    if let Some(instance) = instance {
        rt.metadata.insert(
            SUBAGENT_INSTANCE_KEY.to_string(),
            serde_json::json!(instance),
        );
    } else {
        // A legacy child (a record without a description) must never inherit an instance id
        // from its parent's runtime map: it would journal under the parent's instance session.
        rt.metadata.remove(SUBAGENT_INSTANCE_KEY);
    }
    rt
}

/// The context the task repository must be queried under.
///
/// The record was written from this call's runtime (user + session), and a store-backed
/// filesystem namespaces by both: a lookup built from the session id alone would answer from
/// the default domain, find no record, and write a second one in the wrong namespace.
fn task_lookup(ctx: &ToolExecutionContext, session: &str) -> RuntimeContext {
    let mut rt = ctx_runtime(ctx);
    rt.session_id = Some(session.to_string());
    rt
}

/// A non-blank string entry of the tool runtime map.
fn runtime_str<'a>(runtime: &'a JsonMap, key: &str) -> Option<&'a str> {
    runtime
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Sends a follow-up message to a subagent previously spawned by [`AgentSpawnTool`].
pub struct AgentSendTool {
    spawn: Arc<AgentSpawnTool>,
}

impl AgentSendTool {
    pub fn new(spawn: Arc<AgentSpawnTool>) -> Self {
        Self { spawn }
    }
}

#[async_trait]
impl Tool for AgentSendTool {
    fn name(&self) -> &str {
        "agent_send"
    }

    /// A send never blocks: the message is handed to the subagent as a background task
    /// and the reply is delivered back to the parent afterwards.
    fn description(&self) -> &str {
        "Send a follow-up message to a previously spawned subagent, addressed by the \
         agent_key copied verbatim from agent_spawn's output (or by its label). The message \
         is delivered immediately as a background task and the reply arrives later as a \
         <system-reminder>."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent_key": {"type": "string", "description": "Full agent_key value from agent_spawn's output (starts with 'agent:')"},
                "label": {"type": "string", "description": "Label set at spawn time (mutually exclusive with agent_key)"},
                "message": {"type": "string", "description": "Follow-up message for the subagent"},
                "timeout_seconds": {"type": "integer", "description": "Optional total wall-clock cap for this child turn, in seconds (default 86400); a turn that streams no event for 600s is interrupted anyway, and 0 disables both bounds"},
                "wake_on_completion": {"type": "boolean", "description": "Optional. false still delivers this turn's reply to you but does not start an extra turn for it; omit to keep the host behaviour"}
            },
            "required": ["message"]
        })
    }

    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let Some(message) = opt_str(&args, "message").map(str::to_string) else {
            return Ok(ToolResultBlock::error("Missing string argument: message"));
        };
        if message.trim().is_empty() {
            return Ok(ToolResultBlock::error(
                "Error: message must not be empty; there is nothing to deliver.",
            ));
        }
        let key = match self
            .spawn
            .resolve_key(opt_str(&args, "agent_key"), opt_str(&args, "label"))
        {
            Ok(k) => k,
            Err(e) => return Ok(ToolResultBlock::error(e)),
        };
        // A key this process never minted may still be a real subagent: its entry died with the
        // previous process (or was evicted), while the task record and the child's own persisted
        // session survived. Rebuild it instead of answering "Unknown or expired agent_key".
        let resolved = match self.spawn.live_agent(&key) {
            Some(found) => Ok(found),
            None => self.spawn.revive(&key, &ctx).await,
        };
        let (agent_id, child_session, agent, repair, pins_parent_model) = match resolved {
            Ok(found) => found,
            Err(error) => return Ok(ToolResultBlock::error(error)),
        };
        let Some(repo) = self.spawn.task_repository() else {
            return Ok(ToolResultBlock::error(
                "Error: agent_send needs a task repository to run the subagent turn in the \
                 background; the host did not attach one.",
            ));
        };

        let rt = ctx_runtime(&ctx);
        let session_id = task_session_key_from_runtime(&ctx.runtime);
        let child_budget = self.spawn.child_budget(&args);
        let task_id = self.spawn.next_task_id("send");
        let child_for_record = child_session.clone();
        let metadata = parent_message_metadata(&ctx);
        let pinned_model = if pins_parent_model {
            self.spawn.model_slot.as_ref().and_then(|slot| slot.get())
        } else {
            None
        };
        let host_session = self.spawn.host_session();
        let events = self.spawn.event_sink.clone();
        let spec_prompt = message.clone();
        let live = Arc::clone(&self.spawn.live);
        let finished_key = key.clone();
        let turn_lock = self.spawn.turn_lock(&key);
        // Built before the task is spawned: an abort before its first poll, or while it waits
        // for the turn lock, still sends the closing frame.
        let closing = SubagentFinishedOnDrop::new(
            &events,
            &host_session,
            &child_session,
            child_source_path(host_session.as_deref(), agent.agent_id(), &child_session),
        );
        let spec = TaskRunSpec::Adopted {
            future: tokio::spawn(async move {
                // A follow-up turn reuses the entry (so `touch` cleared `finished`); release
                // it again when this turn ends, including when it is aborted.
                let _release = FinishedOnDrop {
                    live,
                    key: finished_key,
                };
                // One child owns one journal session, and its writer lease is exclusive: a
                // message that arrived while the previous turn was still running used to
                // fail to open the session instead of waiting for it.
                let _serial = match turn_lock {
                    Some(lock) => Some(lock.lock_owned().await),
                    None => None,
                };
                // See the spawn path: a panicking child turn must reach the parent as an error,
                // not as a task that vanishes.
                let outcome =
                    futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run_child_turn(
                        agent,
                        repair,
                        message,
                        metadata,
                        child_session,
                        host_session,
                        events,
                        pinned_model,
                        child_budget,
                        Some(closing),
                    )))
                    .await;
                match outcome {
                    Ok(result) => result,
                    Err(panic) => panicked_turn(&panic),
                }
            }),
            child_session: Some(child_for_record),
            wake_on_completion: None,
        }
        .with_wake_on_completion(wake_on_completion(&args));
        repo.put_task(&rt, &task_id, &agent_id, &session_id, spec)
            .await;

        // Delivery confirmation: the message counts as delivered only once the repository
        // registered the run. Otherwise the caller would believe the subagent got it while
        // nothing is scheduled and nothing will ever be delivered back.
        if repo.get_task(&rt, &session_id, &task_id).await.is_none() {
            return Ok(ToolResultBlock::error(format!(
                "Error: the message was not delivered to '{key}': task '{task_id}' was not \
                 registered by the task repository."
            )));
        }

        // A follow-up turn is resumable too: the process can die mid-turn as well.
        repo.describe_task(
            &rt,
            &session_id,
            &task_id,
            TaskResumeSpec {
                prompt: spec_prompt,
                label: None,
                plan_mode: false,
                model: None,
                resumable: true,
            },
        )
        .await;

        Ok(ToolResultBlock::text(format!(
            "agent_key: {key}\nagent_id: {agent_id}\nstatus: delivered\ntask_id: {task_id}\n\
             The subagent is handling the message in the background; its reply is delivered \
             back to you as a <system-reminder>. Call task_output('{task_id}') only if you \
             need to wait for it now."
        )))
    }
}

/// Lists the subagents spawned in this process, with their addressing handles.
pub struct AgentListTool {
    spawn: Arc<AgentSpawnTool>,
}

impl AgentListTool {
    pub fn new(spawn: Arc<AgentSpawnTool>) -> Self {
        Self { spawn }
    }
}

#[async_trait]
impl Tool for AgentListTool {
    fn name(&self) -> &str {
        "agent_list"
    }

    fn description(&self) -> &str {
        "List the subagents currently spawned by this agent, with the agent_key/label \
         needed to address them via agent_send."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}, "required": []})
    }

    async fn call(&self, _args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let agents = self.spawn.live_agents();
        let session = task_session_key_from_runtime(&ctx.runtime);
        // The in-memory map only knows agents spawned by *this* process. A restart used to make
        // this tool answer "No subagents spawned yet" even when the task records (and their
        // results) were still on disk, which sent the model into a duplicate spawn.
        let recorded = match self.spawn.task_repository() {
            Some(repo) => {
                let rc = RuntimeContext::default().with_session_id(&session);
                repo.list_tasks(&rc, &session, None).await
            }
            None => Vec::new(),
        };
        let live_sessions: HashSet<String> = agents
            .iter()
            .map(|(_, _, session_id, _)| session_id.clone())
            .collect();
        let mut sb = String::new();
        if !agents.is_empty() {
            sb.push_str(&format!("{} spawned subagent(s):\n", agents.len()));
            for (key, agent_id, session_id, label) in agents {
                sb.push_str(&format!(
                    "- agent_key: {key}  agent_id: {agent_id}  session_id: {session_id}"
                ));
                if let Some(l) = label {
                    sb.push_str(&format!("  label: {l}"));
                }
                sb.push('\n');
            }
        }
        let recovered: Vec<_> = recorded
            .iter()
            .filter(|task| {
                task.sub_session_id()
                    .is_some_and(|child| !live_sessions.contains(child.as_str()))
            })
            .collect();
        if !recovered.is_empty() {
            if !sb.is_empty() {
                sb.push('\n');
            }
            sb.push_str("Recorded background tasks (recovered after a restart):\n");
            for task in recovered {
                let child = task.sub_session_id().unwrap_or_default();
                let uuid = child.strip_prefix("sub-").unwrap_or(child.as_str());
                let execution = match task.get_task_status() {
                    TaskStatus::Interrupted => "interrupted (resumable)",
                    TaskStatus::Cancelled => "cancelled (execution may still be unwinding)",
                    TaskStatus::Completed | TaskStatus::Failed => "finished",
                    TaskStatus::Pending | TaskStatus::Running => "still running",
                };
                sb.push_str(&format!(
                    "- agent_key: agent:{}:{uuid}  agent_id: {}  session_id: {child}  \
                     task_id: {}  status: {} (execution: {execution})\n",
                    task.agent_id(),
                    task.agent_id(),
                    task.task_id(),
                    task.get_status_string()
                ));
            }
        }
        if sb.is_empty() {
            sb.push_str("No subagents spawned yet and no recorded background tasks.");
        }
        Ok(ToolResultBlock::text(sb.trim_end().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use agentscope_core::agent::{Agent, RuntimeContext};
    use agentscope_core::formatter::JsonSchema;
    use agentscope_core::model::{ChatResponse, GenerateOptions, ToolSchema};
    use agentscope_core::state::AgentState;
    use agentscope_core::tool::Toolkit;

    /// #680: the child prompt carries the parent message's metadata (tenant, trace id, ...).
    ///
    /// Sending only the text dropped the request context the child is supposed to run under.
    #[test]
    fn the_parent_message_metadata_is_carried_into_the_child_prompt() {
        let mut metadata = JsonMap::new();
        metadata.insert("tenant".to_string(), serde_json::json!("acme"));
        metadata.insert("trace_id".to_string(), serde_json::json!("t-1"));
        let history = vec![
            Msg::user("earlier"),
            Msg::builder()
                .role(MsgRole::User)
                .text_content("delegate this")
                .metadata(metadata)
                .build(),
        ];
        let mut ctx = agentscope_core::tool::ToolExecutionContext::default();
        ctx.runtime.insert(
            agentscope_core::tool::CONVERSATION_HISTORY_KEY.to_string(),
            serde_json::to_value(&history).unwrap(),
        );

        let captured = parent_message_metadata(&ctx);
        assert_eq!(captured.get("tenant"), Some(&serde_json::json!("acme")));
        assert_eq!(captured.get("trace_id"), Some(&serde_json::json!("t-1")));
    }

    /// A child whose first turn is refused because the journal still holds an unknown tool
    /// outcome (what an aborted turn leaves behind).
    struct UnreconciledOnce {
        calls: AtomicUsize,
        toolkit: Toolkit,
    }

    #[async_trait]
    impl Agent for UnreconciledOnce {
        fn agent_id(&self) -> &str {
            "child"
        }
        fn name(&self) -> &str {
            "child"
        }
        fn description(&self) -> &str {
            "child"
        }
        fn interrupt(&self) {}
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.toolkit
        }
    }

    #[async_trait]
    impl CallableAgent for UnreconciledOnce {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(agentscope_core::Error::Journal(
                    "journal: Explicit reconciliation required for unknown tool outcomes: \
                     {\"call-1\"}"
                        .into(),
                ))
            } else {
                Ok(Msg::assistant("recovered"))
            }
        }
        async fn call_with_schema(&self, messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            self.call(messages).await
        }
    }

    /// Counts repair invocations so the test can see the hook actually ran.
    struct CountingRepair(Arc<AtomicUsize>);

    impl SubagentSessionRepair for CountingRepair {
        fn repair(&self) -> futures::future::BoxFuture<'_, Result<bool>> {
            let count = Arc::clone(&self.0);
            Box::pin(async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            })
        }
    }

    #[tokio::test]
    async fn a_cancelled_session_is_repaired_and_the_prompt_replayed() {
        // Regression: a cancelled subagent turn leaves an unknown tool outcome in its journal.
        // Every later `agent_send` to that `agent_key` then failed with "reconciliation
        // required", so the subagent was permanently unusable.
        let repairs = Arc::new(AtomicUsize::new(0));
        let agent: Arc<dyn CallableAgent> = Arc::new(UnreconciledOnce {
            calls: AtomicUsize::new(0),
            toolkit: Toolkit::new(),
        });

        let out = run_child_turn(
            agent,
            Some(Arc::new(CountingRepair(Arc::clone(&repairs)))),
            "go".to_string(),
            JsonMap::new(),
            "sub-test".to_string(),
            None,
            None,
            None,
            ChildTurnBudget::default(),
            None,
        )
        .await
        .expect("the replayed turn must succeed");

        assert_eq!(out, "recovered");
        assert_eq!(repairs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unrelated_failure_is_not_papered_over_by_a_repair() {
        struct AlwaysFails(Toolkit);

        #[async_trait]
        impl Agent for AlwaysFails {
            fn agent_id(&self) -> &str {
                "child"
            }
            fn name(&self) -> &str {
                "child"
            }
            fn description(&self) -> &str {
                "child"
            }
            fn interrupt(&self) {}
            fn agent_state(&self) -> AgentState {
                AgentState::default()
            }
            fn toolkit(&self) -> &Toolkit {
                &self.0
            }
        }

        #[async_trait]
        impl CallableAgent for AlwaysFails {
            async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
                Err(agentscope_core::Error::Agent("boom".into()))
            }
            async fn call_with_schema(
                &self,
                messages: Vec<Msg>,
                _schema: JsonSchema,
            ) -> Result<Msg> {
                self.call(messages).await
            }
        }

        let repairs = Arc::new(AtomicUsize::new(0));
        let agent: Arc<dyn CallableAgent> = Arc::new(AlwaysFails(Toolkit::new()));
        let err = run_child_turn(
            agent,
            Some(Arc::new(CountingRepair(Arc::clone(&repairs)))),
            "go".to_string(),
            JsonMap::new(),
            "sub-test".to_string(),
            None,
            None,
            None,
            ChildTurnBudget::default(),
            None,
        )
        .await
        .expect_err("a non-journal failure must propagate");

        assert!(err.to_string().contains("boom"), "{err}");
        assert_eq!(repairs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_child_whose_ended_turn_left_a_dispatch_unanswered_is_spawned_again() {
        // Regression: the child's journal holds a `tool/dispatch` with no result and the turn
        // that owned it already ended (a cancel stopped the acting phase). The recorder refuses
        // to open such a session, and the repair hook used to decline because no turn was open,
        // so every later spawn/send to that key came back as
        // "journal: Explicit reconciliation required for unknown tool outcomes".
        use agentscope_core::journal::{
            InMemoryThreadJournalStore, JournalEvent, ThreadJournalStore,
        };
        use agentscope_core::message::{ContentBlock, TextBlock};
        use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};

        use crate::agent::subagent::materialize::HarnessSessionRepair;
        use crate::agent::HarnessAgent;

        struct StubModel;

        #[async_trait]
        impl Model for StubModel {
            fn stream(
                &self,
                _messages: Vec<Msg>,
                _tools: Vec<ToolSchema>,
                _options: GenerateOptions,
            ) -> futures::stream::BoxStream<'_, Result<ChatResponse>> {
                Box::pin(futures::stream::once(async {
                    Ok(ChatResponse::builder()
                        .content(vec![ContentBlock::Text(TextBlock::new("ok"))])
                        .build())
                }))
            }

            fn model_name(&self) -> &str {
                "stub"
            }
        }

        let dir =
            std::env::temp_dir().join(format!("agentscope_spawn_stranded_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store: Arc<dyn ThreadJournalStore> = Arc::new(InMemoryThreadJournalStore::new());
        let child = Arc::new(
            HarnessAgent::builder()
                .name("child")
                .model(Arc::new(StubModel) as Arc<dyn Model>)
                .cwd(dir.clone())
                .workspace(dir.join("ws"))
                .session_log_store(Arc::clone(&store))
                .max_iters(2)
                .build(),
        );
        let log = child
            .session_log(&RuntimeContext::new())
            .await
            .expect("journal");
        let state = AgentState::builder().build();
        let facts: Vec<JournalEvent> = vec![
            JournalEvent::new(
                "e1",
                1,
                0,
                "state/checkpoint",
                None,
                None,
                true,
                serde_json::json!({ "stateJson": state.to_json().unwrap() }).to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e2",
                2,
                0,
                "run/start",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                "{}".to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e3",
                3,
                0,
                "tool/dispatch",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                r#"{"toolCallId":"call-1"}"#.to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e4",
                4,
                0,
                "turn/cancelled",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                r#"{"status":"cancelled"}"#.to_string(),
            )
            .unwrap(),
        ];
        let writer = log
            .acquire("run-0", std::time::Duration::from_secs(30))
            .await
            .unwrap();
        log.commit(&writer, "seed", 0, &facts).await.unwrap();
        log.release(&writer).await.unwrap();

        let repair = HarnessSessionRepair::for_agent(Arc::clone(&child));
        let out = run_child_turn(
            Arc::clone(&child) as Arc<dyn CallableAgent>,
            Some(repair),
            "go".to_string(),
            JsonMap::new(),
            "sub-test".to_string(),
            None,
            None,
            None,
            ChildTurnBudget::default(),
            None,
        )
        .await
        .expect("the spawn path settles the leftover outcome instead of reporting it");

        assert_eq!(out, "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A child that reports progress through the sink it is handed, like a real agent.
    struct StreamingChild {
        streaming_calls: Arc<AtomicUsize>,
        plain_calls: Arc<AtomicUsize>,
        toolkit: Toolkit,
    }

    #[async_trait]
    impl Agent for StreamingChild {
        fn agent_id(&self) -> &str {
            "child"
        }
        fn name(&self) -> &str {
            "child"
        }
        fn description(&self) -> &str {
            "child"
        }
        fn interrupt(&self) {}
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.toolkit
        }
    }

    #[async_trait]
    impl CallableAgent for StreamingChild {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            self.plain_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Msg::assistant("done"))
        }
        async fn call_streaming(
            &self,
            _messages: Vec<Msg>,
            sink: Arc<dyn Fn(AgentEvent) + Send + Sync>,
        ) -> Result<Msg> {
            self.streaming_calls.fetch_add(1, Ordering::SeqCst);
            let mut fields = JsonMap::new();
            fields.insert("delta".to_string(), serde_json::json!("working"));
            sink(AgentEvent::with_fields(
                AgentEventType::TextBlockDelta,
                fields,
            ));
            Ok(Msg::assistant("done"))
        }
        async fn call_with_schema(&self, messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            self.call(messages).await
        }
    }

    fn streaming_child(
        streaming_calls: Arc<AtomicUsize>,
        plain_calls: Arc<AtomicUsize>,
    ) -> Arc<dyn CallableAgent> {
        Arc::new(StreamingChild {
            streaming_calls,
            plain_calls,
            toolkit: Toolkit::new(),
        })
    }

    #[test]
    fn a_child_source_path_names_the_spawned_instance() {
        // Java `buildSourcePath`: the final segment is the child's own session, so two
        // instances of one subagent type under one parent keep distinct sources.
        assert_eq!(
            child_source_path(Some("sess-1"), "researcher", "sub-a"),
            "sess-1/researcher/sub-a"
        );
        assert_ne!(
            child_source_path(Some("sess-1"), "researcher", "sub-a"),
            child_source_path(Some("sess-1"), "researcher", "sub-b")
        );
        // A root host that never named its session still gets a stable two-segment prefix.
        assert_eq!(
            child_source_path(None, "researcher", "sub-a"),
            "main/researcher/sub-a"
        );
    }

    #[tokio::test]
    async fn a_child_turn_streams_its_events_and_closes_them_with_a_finished_marker() {
        // Without the out-of-band channel a host can only see the child's final reply: the
        // whole point of the sink is that the child's progress arrives while it runs.
        let streaming_calls = Arc::new(AtomicUsize::new(0));
        let plain_calls = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let out = run_child_turn(
            streaming_child(Arc::clone(&streaming_calls), Arc::clone(&plain_calls)),
            None,
            "go".to_string(),
            JsonMap::new(),
            "sub-1".to_string(),
            Some("sub-parent".to_string()),
            Some(tx),
            None,
            ChildTurnBudget::default(),
            None,
        )
        .await
        .expect("the child turn succeeds");

        assert_eq!(out, "done");
        assert_eq!(streaming_calls.load(Ordering::SeqCst), 1);
        assert_eq!(plain_calls.load(Ordering::SeqCst), 0);

        let first = rx.recv().await.expect("the child's event");
        assert_eq!(first.child_session, "sub-1");
        // The spawning session travels with every frame: with nested spawns it is an
        // intermediate subagent, not the root the host heard from first.
        assert_eq!(first.parent_session.as_deref(), Some("sub-parent"));
        assert_eq!(first.event.event_type(), AgentEventType::TextBlockDelta);
        // The frame's event names the spawned instance, not just its type, so two children of
        // one type under one parent do not group together.
        assert_eq!(
            first.event.source(),
            Some("sub-parent/child/sub-1"),
            "a child event must carry its instance source"
        );

        // Every turn ends with a terminal marker: a host that only saw the announcement would
        // otherwise show the child as running forever.
        let last = rx.recv().await.expect("the terminal marker");
        assert_eq!(last.child_session, "sub-1");
        assert_eq!(last.parent_session.as_deref(), Some("sub-parent"));
        assert_eq!(
            last.event.source(),
            Some("sub-parent/child/sub-1"),
            "the closing marker carries the same instance source"
        );
        assert_eq!(last.event.event_type(), AgentEventType::Custom);
        let fields = &last.event.data().fields;
        assert_eq!(
            fields.get("kind").and_then(|v| v.as_str()),
            Some("subagent_finished")
        );
        assert_eq!(
            fields.get("outcome").and_then(|v| v.as_str()),
            Some("success")
        );
        assert!(rx.recv().await.is_none(), "nothing follows the marker");
    }

    /// A model that only names itself: the pinned-model test never streams from it.
    struct NamedTestModel(&'static str);

    impl Model for NamedTestModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<'_, Result<ChatResponse>> {
            Box::pin(futures::stream::empty())
        }

        fn model_name(&self) -> &str {
            self.0
        }

        fn context_window_size(&self) -> usize {
            128_000
        }
    }

    /// A child that only answers a pinned turn, so a fallback to the plain call is visible.
    struct PinnedChild {
        pinned: Arc<Mutex<Vec<String>>>,
        toolkit: Toolkit,
    }

    #[async_trait]
    impl Agent for PinnedChild {
        fn agent_id(&self) -> &str {
            "pinned-child"
        }
        fn name(&self) -> &str {
            "pinned-child"
        }
        fn description(&self) -> &str {
            "pinned child"
        }
        fn interrupt(&self) {}
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.toolkit
        }
    }

    #[async_trait]
    impl CallableAgent for PinnedChild {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            panic!("a pinned child turn must not fall back to the unpinned call");
        }

        async fn call_with_pinned_model(
            &self,
            _messages: Vec<Msg>,
            model: Option<Arc<dyn Model>>,
        ) -> Result<Msg> {
            if let Some(model) = model {
                self.pinned
                    .lock()
                    .unwrap()
                    .push(model.model_name().to_string());
            }
            Ok(Msg::assistant("pinned"))
        }

        async fn call_with_schema(&self, _messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            Ok(Msg::assistant("schema"))
        }
    }

    /// A child turn pins the model the parent is running right now, so a child compaction
    /// summary uses the same model object as the parent instead of the build-time one.
    #[tokio::test]
    async fn a_child_turn_pins_the_model_it_was_given() {
        let pinned = Arc::new(Mutex::new(Vec::<String>::new()));
        let child = Arc::new(PinnedChild {
            pinned: Arc::clone(&pinned),
            toolkit: Toolkit::new(),
        }) as Arc<dyn CallableAgent>;
        let model: Arc<dyn Model> = Arc::new(NamedTestModel("parent-model"));
        let out = child_turn(
            &child,
            "go".to_string(),
            JsonMap::new(),
            "sub-pinned",
            None,
            None,
            None,
            Some(model),
        )
        .await
        .expect("a pinned turn succeeds");
        assert_eq!(out, "pinned");
        assert_eq!(pinned.lock().unwrap().as_slice(), ["parent-model"]);
    }

    /// A cancelled child turn drops its future instead of returning through `run_child_turn`,
    /// so the registry release has to live in a `Drop` guard: an entry left `finished = false`
    /// could never be evicted and its label would never be released.
    #[tokio::test]
    async fn dropping_a_child_future_releases_its_registry_slot() {
        let live = Arc::new(Mutex::new(LiveRegistry::default()));
        let agent: Arc<dyn CallableAgent> = Arc::new(StreamingChild {
            streaming_calls: Arc::new(AtomicUsize::new(0)),
            plain_calls: Arc::new(AtomicUsize::new(0)),
            toolkit: Toolkit::new(),
        });
        live.lock().unwrap().insert(
            "agent:coder:1".to_string(),
            SpawnedAgent {
                agent_id: "coder".to_string(),
                session_id: "sub-1".to_string(),
                label: Some("worker".to_string()),
                agent,
                repair: None,
                pins_parent_model: true,
                finished: false,
                last_used: 0,
                turn_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        );

        // What `tokio::spawn` does on abort: the future is dropped, never polled to completion.
        drop(FinishedOnDrop {
            live: Arc::clone(&live),
            key: "agent:coder:1".to_string(),
        });

        let registry = live.lock().unwrap();
        assert!(registry.entries["agent:coder:1"].finished);
        // The label keeps addressing a finished entry (a follow-up `agent_send` revives it);
        // it is released when the entry is evicted.
        assert_eq!(
            registry.labels.get("worker").map(String::as_str),
            Some("agent:coder:1")
        );
    }

    #[tokio::test]
    async fn a_child_turn_without_a_sink_keeps_the_blocking_call() {
        let streaming_calls = Arc::new(AtomicUsize::new(0));
        let plain_calls = Arc::new(AtomicUsize::new(0));
        let out = run_child_turn(
            streaming_child(Arc::clone(&streaming_calls), Arc::clone(&plain_calls)),
            None,
            "go".to_string(),
            JsonMap::new(),
            "sub-1".to_string(),
            None,
            None,
            None,
            ChildTurnBudget::default(),
            None,
        )
        .await
        .expect("the child turn succeeds");
        assert_eq!(out, "done");
        assert_eq!(plain_calls.load(Ordering::SeqCst), 1);
        assert_eq!(streaming_calls.load(Ordering::SeqCst), 0);
    }

    /// A child whose turn never returns, recording how often it was interrupted.
    struct HangingChild(Toolkit, Arc<AtomicUsize>);

    #[async_trait]
    impl Agent for HangingChild {
        fn agent_id(&self) -> &str {
            "hang"
        }
        fn name(&self) -> &str {
            "hang"
        }
        fn description(&self) -> &str {
            "hang"
        }
        fn interrupt(&self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.0
        }
    }

    #[async_trait]
    impl CallableAgent for HangingChild {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            futures::future::pending::<()>().await;
            unreachable!("a hanging child never returns")
        }
        async fn call_with_schema(&self, messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            self.call(messages).await
        }
    }

    #[tokio::test]
    async fn a_child_turn_past_its_budget_is_interrupted_and_reported() {
        // Regression: a child that never returns kept its task `Running` forever, and the
        // parent waited for a result that could never arrive. The report is a *normal* result:
        // the parent resumes the child instead of treating its work as lost.
        let interrupted = Arc::new(AtomicUsize::new(0));
        let agent: Arc<dyn CallableAgent> =
            Arc::new(HangingChild(Toolkit::new(), Arc::clone(&interrupted)));
        let report = run_child_turn(
            agent,
            None,
            "go".to_string(),
            JsonMap::new(),
            "sub-hang".to_string(),
            None,
            None,
            None,
            ChildTurnBudget {
                total: Some(Duration::from_millis(50)),
                idle: DEFAULT_CHILD_TURN_IDLE_TIMEOUT,
            },
            None,
        )
        .await
        .expect("a turn past its budget is reported, not raised as an error");
        assert!(report.contains("timed out"), "{report}");
        assert!(report.contains("继续"), "{report}");
        assert_eq!(
            interrupted.load(Ordering::SeqCst),
            1,
            "the timed-out child must be interrupted"
        );
    }

    #[test]
    fn a_timed_out_child_is_marked_as_a_timeout() {
        let event = finished_event(&Err(agentscope_core::Error::Tool("budget".into())), true);
        assert_eq!(
            event.data().fields["errorKind"],
            serde_json::json!("timeout")
        );
        assert_eq!(event.data().fields["outcome"], serde_json::json!("timeout"));

        let normal = finished_event(&Ok("done".to_string()), false);
        assert!(normal.data().fields.get("errorKind").is_none());
        assert_eq!(
            normal.data().fields["outcome"],
            serde_json::json!("success")
        );
    }

    /// A child that keeps streaming an event every `step` and only then returns.
    struct PacedChild {
        toolkit: Toolkit,
        steps: usize,
        step: Duration,
        interrupted: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Agent for PacedChild {
        fn agent_id(&self) -> &str {
            "paced"
        }
        fn name(&self) -> &str {
            "paced"
        }
        fn description(&self) -> &str {
            "paced"
        }
        fn interrupt(&self) {
            self.interrupted.fetch_add(1, Ordering::SeqCst);
        }
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.toolkit
        }
    }

    #[async_trait]
    impl CallableAgent for PacedChild {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            Ok(Msg::assistant("done"))
        }
        async fn call_streaming(
            &self,
            _messages: Vec<Msg>,
            sink: Arc<dyn Fn(AgentEvent) + Send + Sync>,
        ) -> Result<Msg> {
            for step in 0..self.steps {
                tokio::time::sleep(self.step).await;
                let mut fields = JsonMap::new();
                fields.insert("delta".to_string(), serde_json::json!(step));
                sink(AgentEvent::with_fields(
                    AgentEventType::TextBlockDelta,
                    fields,
                ));
            }
            Ok(Msg::assistant("done"))
        }
        async fn call_with_schema(&self, messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            self.call(messages).await
        }
    }

    #[tokio::test]
    async fn a_child_turn_that_keeps_streaming_events_is_not_cut_at_a_fixed_duration() {
        // Regression: the old budget capped the *whole* turn, so a subagent that was working
        // normally was interrupted mid-task. Progress must refresh the idle window instead.
        let interrupted = Arc::new(AtomicUsize::new(0));
        let agent: Arc<dyn CallableAgent> = Arc::new(PacedChild {
            toolkit: Toolkit::new(),
            steps: 6,
            step: Duration::from_millis(20),
            interrupted: Arc::clone(&interrupted),
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let out = run_child_turn(
            agent,
            None,
            "go".to_string(),
            JsonMap::new(),
            "sub-paced".to_string(),
            None,
            Some(tx),
            None,
            ChildTurnBudget {
                total: Some(Duration::from_secs(30)),
                idle: Duration::from_millis(100),
            },
            None,
        )
        .await
        .expect("a progressing turn succeeds");

        assert_eq!(out, "done");
        assert_eq!(
            interrupted.load(Ordering::SeqCst),
            0,
            "progress must refresh the budget"
        );
    }

    #[tokio::test]
    async fn a_silent_child_is_interrupted_by_its_idle_window() {
        // The idle window is what stops a stuck child now: it streams nothing, so its window is
        // never refreshed even though the total cap is far away.
        let interrupted = Arc::new(AtomicUsize::new(0));
        let agent: Arc<dyn CallableAgent> =
            Arc::new(HangingChild(Toolkit::new(), Arc::clone(&interrupted)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let report = run_child_turn(
            agent,
            None,
            "go".to_string(),
            JsonMap::new(),
            "sub-idle".to_string(),
            None,
            Some(tx),
            None,
            ChildTurnBudget {
                total: Some(Duration::from_secs(30)),
                idle: Duration::from_millis(50),
            },
            None,
        )
        .await
        .expect("an expired turn is a normal result");

        assert!(report.contains("no progress"), "{report}");
        assert!(report.contains("继续"), "{report}");
        assert_eq!(interrupted.load(Ordering::SeqCst), 1);
    }

    /// A child that only records being interrupted.
    struct Interruptible(Toolkit, Arc<AtomicUsize>);

    #[async_trait]
    impl Agent for Interruptible {
        fn agent_id(&self) -> &str {
            "child"
        }
        fn name(&self) -> &str {
            "child"
        }
        fn description(&self) -> &str {
            "child"
        }
        fn interrupt(&self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.0
        }
    }

    #[async_trait]
    impl CallableAgent for Interruptible {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            Ok(Msg::assistant("idle"))
        }
        async fn call_with_schema(&self, messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            self.call(messages).await
        }
    }

    #[test]
    fn the_live_registry_evicts_finished_subagents_and_keeps_running_ones() {
        // Regression: every spawn inserted into `live` and nothing ever removed it, so a
        // long-lived parent kept a strong reference to every child it had ever spawned.
        let mut live = LiveRegistry::default();
        for i in 0..(MAX_LIVE_SUBAGENTS + 4) {
            let key = format!("agent:explorer:{i}");
            live.insert(
                key.clone(),
                SpawnedAgent {
                    agent_id: "explorer".into(),
                    session_id: format!("sub-{i}"),
                    label: Some(format!("label-{i}")),
                    agent: Arc::new(EchoChild(Toolkit::new())),
                    repair: None,
                    pins_parent_model: true,
                    finished: false,
                    last_used: 0,
                    turn_lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
            live.finish(&key);
        }
        assert_eq!(
            live.entries.len(),
            MAX_LIVE_SUBAGENTS,
            "finished entries are evicted once the registry is over capacity"
        );
        assert!(!live.entries.contains_key("agent:explorer:0"));
        assert!(
            live.labels.get("label-0").is_none(),
            "an evicted entry must not leave a dangling label"
        );

        // A still-running child is never evicted: its `agent_key` is the only handle to it.
        live.insert(
            "agent:explorer:running".into(),
            SpawnedAgent {
                agent_id: "explorer".into(),
                session_id: "sub-running".into(),
                label: None,
                agent: Arc::new(EchoChild(Toolkit::new())),
                repair: None,
                pins_parent_model: true,
                finished: false,
                last_used: 0,
                turn_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        );
        for i in 0..(MAX_LIVE_SUBAGENTS + 4) {
            let key = format!("agent:explorer:late-{i}");
            live.insert(
                key.clone(),
                SpawnedAgent {
                    agent_id: "explorer".into(),
                    session_id: format!("sub-late-{i}"),
                    label: None,
                    agent: Arc::new(EchoChild(Toolkit::new())),
                    repair: None,
                    pins_parent_model: true,
                    finished: false,
                    last_used: 0,
                    turn_lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
            live.finish(&key);
        }
        assert!(
            live.entries.contains_key("agent:explorer:running"),
            "a running subagent must survive eviction"
        );
    }

    #[test]
    fn a_finished_entry_that_gets_a_send_is_not_evicted() {
        // `agent_send` resolves a finished `agent_key` and revives it: the entry must stop
        // being the oldest eviction candidate, or the follow-up turn loses its handle while it
        // is running.
        let mut live = LiveRegistry::default();
        for i in 0..MAX_LIVE_SUBAGENTS {
            let key = format!("agent:explorer:{i}");
            live.insert(
                key.clone(),
                SpawnedAgent {
                    agent_id: "explorer".into(),
                    session_id: format!("sub-{i}"),
                    label: None,
                    agent: Arc::new(EchoChild(Toolkit::new())),
                    repair: None,
                    pins_parent_model: true,
                    finished: false,
                    last_used: 0,
                    turn_lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
            live.finish(&key);
        }
        let reused = "agent:explorer:0";
        live.touch(reused);

        let extra = "agent:explorer:extra";
        live.insert(
            extra.to_string(),
            SpawnedAgent {
                agent_id: "explorer".into(),
                session_id: "sub-extra".into(),
                label: None,
                agent: Arc::new(EchoChild(Toolkit::new())),
                repair: None,
                pins_parent_model: true,
                finished: false,
                last_used: 0,
                turn_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        );
        live.finish(extra);

        assert!(
            live.entries.contains_key(reused),
            "a revived entry survives eviction"
        );
        assert_eq!(live.entries.len(), MAX_LIVE_SUBAGENTS);
        assert!(
            !live.entries.contains_key("agent:explorer:1"),
            "the entry that was untouched since its last run goes instead"
        );
    }

    #[tokio::test]
    async fn a_child_receives_the_parent_message_metadata() {
        // agent-as-tool used to send `Msg::user(prompt)` only, dropping tenant/trace metadata
        // the parent ran under.
        struct RecordingChild {
            toolkit: Toolkit,
            seen: Arc<Mutex<Vec<JsonMap>>>,
        }

        #[async_trait]
        impl Agent for RecordingChild {
            fn agent_id(&self) -> &str {
                "child"
            }
            fn name(&self) -> &str {
                "child"
            }
            fn description(&self) -> &str {
                "child"
            }
            fn interrupt(&self) {}
            fn agent_state(&self) -> AgentState {
                AgentState::default()
            }
            fn toolkit(&self) -> &Toolkit {
                &self.toolkit
            }
        }

        #[async_trait]
        impl CallableAgent for RecordingChild {
            async fn call(&self, messages: Vec<Msg>) -> Result<Msg> {
                self.seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .extend(messages.iter().map(|m| m.metadata().clone()));
                Ok(Msg::assistant("ok"))
            }
            async fn call_with_schema(
                &self,
                messages: Vec<Msg>,
                _schema: JsonSchema,
            ) -> Result<Msg> {
                self.call(messages).await
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let agent: Arc<dyn CallableAgent> = Arc::new(RecordingChild {
            toolkit: Toolkit::new(),
            seen: Arc::clone(&seen),
        });
        let mut metadata = JsonMap::new();
        metadata.insert("tenant".to_string(), serde_json::json!("acme"));
        child_turn(
            &agent,
            "go".to_string(),
            metadata,
            "sub-meta",
            None,
            None,
            None,
            None,
        )
        .await
        .expect("the child turn succeeds");
        let seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            seen[0].get("tenant").and_then(|v| v.as_str()),
            Some("acme"),
            "the child prompt must carry the parent's metadata"
        );
    }

    #[test]
    fn a_child_session_cancel_reaches_that_subagent_only() {
        // A client cancels a child by naming the *child's* session id, which is not a
        // registered ACP session: the spawn tool is the only thing that can map it to a live
        // agent, and it must not touch a sibling.
        let manager = Arc::new(DefaultAgentManager::new(&[]));
        let tool = AgentSpawnTool::new(manager);
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let (_, child) = tool.register_live(
            "explorer",
            None,
            Arc::new(Interruptible(Toolkit::new(), Arc::clone(&first))),
            None,
            true,
        );
        tool.register_live(
            "explorer",
            None,
            Arc::new(Interruptible(Toolkit::new(), Arc::clone(&second))),
            None,
            true,
        );

        assert!(tool.cancel_subagent(&child));
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 0);

        // A child that is not live (already gone) reports "nothing to cancel" instead of
        // interrupting an unrelated agent.
        assert!(!tool.cancel_subagent("sub-unknown"));
        assert_eq!(second.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn remote_spec_maps_declaration_fields() {
        let mut decl = SubagentDeclaration::new("coder", "desc", "prompt");
        decl.url = Some("http://remote:8080".into());
        decl.headers.insert("X-Auth".into(), "tok".into());
        decl.remote_streaming = Some(false);
        decl.remote_context_attributes = Some(
            [("workspace".to_string(), serde_json::json!("proj"))]
                .into_iter()
                .collect(),
        );

        let spec = remote_spec(&decl, "coder", "do it");
        match spec {
            TaskRunSpec::Remote {
                base_url,
                headers,
                agent_id,
                input,
                context,
                ..
            } => {
                assert_eq!(base_url, "http://remote:8080");
                assert_eq!(headers.get("X-Auth").map(String::as_str), Some("tok"));
                assert_eq!(agent_id, "coder");
                assert_eq!(input, "do it");
                let ctx = context.expect("context");
                assert!(!ctx.stream);
                assert_eq!(ctx.detail, "full");
                assert_eq!(
                    ctx.attributes.get("workspace"),
                    Some(&serde_json::json!("proj"))
                );
            }
            _ => panic!("expected remote spec"),
        }
    }

    #[test]
    fn remote_spec_defaults_streaming_and_detail() {
        let mut decl = SubagentDeclaration::new("coder", "desc", "prompt");
        decl.url = Some("http://remote:8080".into());
        let spec = remote_spec(&decl, "coder", "do it");
        match spec {
            TaskRunSpec::Remote { context, .. } => {
                let ctx = context.expect("context");
                assert!(ctx.stream);
                assert_eq!(ctx.detail, "full");
            }
            _ => panic!("expected remote spec"),
        }
    }

    /// Child stub for the exposure test: the spawn handshake only needs a callable agent.
    struct EchoChild(Toolkit);

    #[async_trait]
    impl Agent for EchoChild {
        fn agent_id(&self) -> &str {
            "researcher"
        }
        fn name(&self) -> &str {
            "researcher"
        }
        fn description(&self) -> &str {
            "researcher"
        }
        fn interrupt(&self) {}
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.0
        }
    }

    #[async_trait]
    impl CallableAgent for EchoChild {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            Ok(Msg::assistant("child reply"))
        }
        async fn call_with_schema(&self, messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            self.call(messages).await
        }
    }

    struct EchoFactory;

    impl crate::agent::subagent::SubagentFactory for EchoFactory {
        fn create(&self, _rc: &agentscope_core::agent::RuntimeContext) -> Arc<dyn CallableAgent> {
            Arc::new(EchoChild(Toolkit::new()))
        }
    }

    fn echo_entry() -> crate::agent::subagent::SubagentEntry {
        use crate::agent::subagent::{SubagentEntry, SubagentMode};
        let mut entry = SubagentEntry::new("researcher", "sub", Arc::new(EchoFactory));
        entry = entry.with_declaration(SubagentDeclaration {
            name: "researcher".to_string(),
            mode: SubagentMode::Subagent,
            ..SubagentDeclaration::new("researcher", "sub", "")
        });
        entry
    }

    #[tokio::test]
    async fn a_spawned_subagent_is_announced_as_a_subagent_exposed_event() {
        // Regression: Java announces a newly exposed subagent in-band
        // (`AgentSpawnTool#withSubagentExposedEvent`); without it a UI never learns the
        // `agent_key` needed for follow-up `agent_send` turns.
        let dir = std::env::temp_dir().join(format!("as_exposed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs: Arc<dyn crate::filesystem::Filesystem> =
            Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let repo: Arc<dyn TaskRepository> = Arc::new(
            crate::agent::subagent::task::WorkspaceTaskRepository::new(fs, "parent"),
        );

        let sink = SubagentExposureSink::new();
        let tool = AgentSpawnTool::new(Arc::new(DefaultAgentManager::new(&[echo_entry()])))
            .with_task_repository(repo)
            .with_exposure_sink(sink.clone());

        let mut args = JsonMap::new();
        args.insert("agent".to_string(), serde_json::json!("researcher"));
        args.insert("prompt".to_string(), serde_json::json!("hi"));
        args.insert("label".to_string(), serde_json::json!("alpha"));
        let out = tool
            .call(args, ToolExecutionContext::default())
            .await
            .expect("call ok")
            .text_content();
        assert!(out.contains("task_id: "), "spawn failed: {out}");

        // The middleware drains the sink at the next reasoning step.
        let events =
            crate::agent::middleware::subagents::take_subagent_exposed_events(&Some(sink.clone()));
        assert_eq!(
            events.len(),
            1,
            "one spawn must announce exactly one exposure"
        );
        let event = events.into_iter().next().expect("event").expect("ok event");
        assert_eq!(
            event.event_type(),
            agentscope_core::event::AgentEventType::SubagentExposed
        );
        let fields = &event.data().fields;
        assert_eq!(
            fields.get("agentId").and_then(|v| v.as_str()),
            Some("researcher")
        );
        assert_eq!(fields.get("label").and_then(|v| v.as_str()), Some("alpha"));
        let subagent_id = fields
            .get("subagentId")
            .and_then(|v| v.as_str())
            .expect("subagentId");
        assert!(
            subagent_id.starts_with("agent:researcher:"),
            "{subagent_id}"
        );
        assert_eq!(
            fields
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::is_empty),
            Some(false)
        );

        // One-shot: the same announcement must not be replayed on the next step.
        assert!(
            crate::agent::middleware::subagents::take_subagent_exposed_events(&Some(sink))
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_list_reports_a_task_record_after_a_restart() {
        // The live map is empty in a fresh process. `agent_list` used to answer "No subagents
        // spawned yet" even though the task record (and its result) was on disk.
        let dir = std::env::temp_dir().join(format!("asr_agent_list_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs: Arc<dyn crate::filesystem::Filesystem> =
            Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let ctx = RuntimeContext::default().with_session_id("sess");
        let repo = Arc::new(crate::agent::subagent::task::WorkspaceTaskRepository::new(
            fs,
            "agentscope-coding-agent",
        ));
        let child = tokio::spawn(async { Ok("recorded result".to_string()) });
        repo.put_task(
            &ctx,
            "task-1",
            "general-purpose",
            "sess",
            TaskRunSpec::Adopted {
                future: child,
                child_session: Some("sub-11111111-2222-3333-4444-555555555555".to_string()),
                wake_on_completion: None,
            },
        )
        .await;
        let direct = repo.list_tasks(&ctx, "sess", None).await;
        assert_eq!(direct.len(), 1, "the repository must still see the record");

        let spawn = Arc::new(
            AgentSpawnTool::new(Arc::new(DefaultAgentManager::new(&[])))
                .with_task_repository(Arc::clone(&repo) as Arc<dyn TaskRepository>),
        );
        let tool = AgentListTool::new(spawn);
        let mut tool_ctx = ToolExecutionContext::default();
        tool_ctx
            .runtime
            .insert("sessionId".to_string(), serde_json::json!("sess"));
        let result = tool
            .call(JsonMap::new(), tool_ctx)
            .await
            .expect("agent_list");
        let text = result.text_content();
        assert!(text.contains("Recorded background tasks"), "{text}");
        assert!(text.contains("task-1"), "{text}");
        assert!(
            text.contains("sub-11111111-2222-3333-4444-555555555555"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_child_runtime_carries_the_parent_session_and_user_ids() {
        // Regression: only the JSON map was copied, so `RuntimeContext::session_id()` stayed
        // `None` and `derive_child_session_id` fell back to the bare declaration name — every
        // child of one declaration then shared a single session.
        let mut ctx = ToolExecutionContext::default();
        ctx.runtime
            .insert("sessionId".to_string(), serde_json::json!("sess-1"));
        ctx.runtime
            .insert("userId".to_string(), serde_json::json!("alice"));
        let rt = ctx_runtime(&ctx);
        assert_eq!(rt.session_id(), Some("sess-1"));
        assert_eq!(rt.user_id(), Some("alice"));
        // A blank id is "absent", not an empty namespace segment.
        let mut blank = ToolExecutionContext::default();
        blank
            .runtime
            .insert("sessionId".to_string(), serde_json::json!("  "));
        assert_eq!(ctx_runtime(&blank).session_id(), None);
    }

    #[test]
    fn an_agent_key_is_split_into_its_agent_id_and_child_session() {
        let key = "agent:general-purpose:8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        assert_eq!(
            parse_agent_key(key),
            Some((
                "general-purpose",
                "sub-8c153eaf-ed6c-4511-ba9e-bc2ede9624da".to_string()
            ))
        );
        // Anything that cannot name a child session must not be looked up at all.
        assert_eq!(parse_agent_key("general-purpose"), None);
        assert_eq!(parse_agent_key("agent:general-purpose:not-a-uuid"), None);
        assert_eq!(
            parse_agent_key("agent::8c153eaf-ed6c-4511-ba9e-bc2ede9624da"),
            None
        );
    }

    #[tokio::test]
    async fn agent_send_revives_a_subagent_recorded_by_a_previous_process() {
        // Regression: the in-memory registry is empty after a restart, so `agent_send` answered
        // "Unknown or expired agent_key" for every key the transcript still carried — a
        // cancelled subagent could never be woken again, even though its task record and its
        // own persisted session were intact.
        let dir = std::env::temp_dir().join(format!("asr_revive_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs: Arc<dyn crate::filesystem::Filesystem> =
            Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let repo = Arc::new(crate::agent::subagent::task::WorkspaceTaskRepository::new(
            Arc::clone(&fs),
            "parent",
        ));
        const UUID: &str = "8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        const CHILD: &str = "sub-8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        // What a crashed process leaves behind: a record naming an owner whose liveness file is
        // gone, and no future in this process driving it. `put_task` would model the wrong thing
        // (an owner that is alive right here).
        let mut record =
            crate::agent::subagent::task::TaskRecord::new("task-1", "researcher", "parent", "sess");
        record.status = crate::agent::subagent::task::TaskStatus::Running;
        record.sub_session_id = Some(CHILD.to_string());
        record.owner_instance_id = Some("crashed-instance".to_string());
        let mut records = std::collections::BTreeMap::new();
        records.insert("task-1".to_string(), record);
        fs.write(
            &RuntimeContext::default(),
            "agents/parent/tasks/sess.json",
            &serde_json::to_string(&records).unwrap(),
        )
        .await
        .unwrap();

        let spawn = Arc::new(
            AgentSpawnTool::new(Arc::new(DefaultAgentManager::new(&[echo_entry()])))
                .with_task_repository(Arc::clone(&repo) as Arc<dyn TaskRepository>),
        );
        assert!(
            spawn.live_agents().is_empty(),
            "the fresh process must not know the child yet"
        );
        let tool = AgentSendTool::new(Arc::clone(&spawn));
        let mut tool_ctx = ToolExecutionContext::default();
        tool_ctx
            .runtime
            .insert("sessionId".to_string(), serde_json::json!("sess"));
        let mut args = JsonMap::new();
        args.insert(
            "agent_key".to_string(),
            serde_json::json!(format!("agent:researcher:{UUID}")),
        );
        args.insert("message".to_string(), serde_json::json!("继续"));
        let text = tool
            .call(args, tool_ctx)
            .await
            .expect("agent_send")
            .text_content();
        assert!(text.contains("status: delivered"), "{text}");

        // The rebuilt child took the recorded key over: a new key would orphan the handle the
        // model already copied and fork the card into two.
        let live = spawn.live_agents();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!(live[0].0, format!("agent:researcher:{UUID}"));
        assert_eq!(live[0].2, CHILD);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_send_still_rejects_a_key_no_process_ever_recorded() {
        let dir = std::env::temp_dir().join(format!("asr_unknown_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs: Arc<dyn crate::filesystem::Filesystem> =
            Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let repo: Arc<dyn TaskRepository> = Arc::new(
            crate::agent::subagent::task::WorkspaceTaskRepository::new(fs, "parent"),
        );
        let spawn = Arc::new(
            AgentSpawnTool::new(Arc::new(DefaultAgentManager::new(&[echo_entry()])))
                .with_task_repository(repo),
        );
        let tool = AgentSendTool::new(spawn);
        let mut tool_ctx = ToolExecutionContext::default();
        tool_ctx
            .runtime
            .insert("sessionId".to_string(), serde_json::json!("sess"));
        let mut args = JsonMap::new();
        args.insert(
            "agent_key".to_string(),
            serde_json::json!("agent:researcher:11111111-2222-3333-4444-555555555555"),
        );
        args.insert("message".to_string(), serde_json::json!("hi"));
        let text = tool
            .call(args, tool_ctx)
            .await
            .expect("agent_send")
            .text_content();
        assert!(text.contains("Unknown or expired agent_key"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_send_refuses_while_a_live_run_still_owns_the_task() {
        // Two processes (or two runs) must never drive one child transcript: a non-terminal
        // record whose owner is alive has to be refused instead of revived underneath it.
        let dir = std::env::temp_dir().join(format!("asr_live_owner_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs: Arc<dyn crate::filesystem::Filesystem> =
            Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let ctx = RuntimeContext::default().with_session_id("sess");
        let repo = Arc::new(crate::agent::subagent::task::WorkspaceTaskRepository::new(
            fs, "parent",
        ));
        const UUID: &str = "8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        const CHILD: &str = "sub-8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        let child = tokio::spawn(async {
            std::future::pending::<()>().await;
            Ok("never".to_string())
        });
        repo.put_task(
            &ctx,
            "task-1",
            "researcher",
            "sess",
            TaskRunSpec::Adopted {
                future: child,
                child_session: Some(CHILD.to_string()),
                wake_on_completion: None,
            },
        )
        .await;

        let spawn = Arc::new(
            AgentSpawnTool::new(Arc::new(DefaultAgentManager::new(&[echo_entry()])))
                .with_task_repository(Arc::clone(&repo) as Arc<dyn TaskRepository>),
        );
        let tool = AgentSendTool::new(spawn);
        let mut tool_ctx = ToolExecutionContext::default();
        tool_ctx
            .runtime
            .insert("sessionId".to_string(), serde_json::json!("sess"));
        let mut args = JsonMap::new();
        args.insert(
            "agent_key".to_string(),
            serde_json::json!(format!("agent:researcher:{UUID}")),
        );
        args.insert("message".to_string(), serde_json::json!("继续"));
        let text = tool
            .call(args, tool_ctx)
            .await
            .expect("agent_send")
            .text_content();
        assert!(text.contains("still running"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_child_session_is_derived_from_the_instance_id() {
        use crate::agent::subagent::{derive_child_session_id, SubagentDeclaration};
        let mut ctx = ToolExecutionContext::default();
        ctx.runtime
            .insert("sessionId".to_string(), serde_json::json!("sess-1"));
        let decl = SubagentDeclaration::new("researcher", "sub", "");
        // Legacy form: the declaration and its parent name the journal. Two children of one
        // declaration would share it, which is why the spawn path mints an instance id.
        assert_eq!(
            derive_child_session_id(&decl, &ctx_runtime(&ctx)),
            "researcher@sess-1"
        );
        let first = child_runtime(&ctx, Some("sub-1111"));
        let second = child_runtime(&ctx, Some("sub-2222"));
        assert_eq!(derive_child_session_id(&decl, &first), "sub-1111");
        assert_eq!(derive_child_session_id(&decl, &second), "sub-2222");
    }

    #[tokio::test]
    async fn a_crashed_subagent_turn_is_restored_after_a_restart() {
        // Scenario: the client is force-killed mid-turn (a product update) and restarts. The
        // task record and the child's own journal survive; nothing is driving the run any more.
        // A restore must pick the record up, rebuild the child under the *same* instance id and
        // continue it under the *same* task id, so the reconnected client sees one card
        // continue instead of a new one starting over.
        let dir = std::env::temp_dir().join(format!("asr_restore_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs: Arc<dyn crate::filesystem::Filesystem> =
            Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let repo = Arc::new(crate::agent::subagent::task::WorkspaceTaskRepository::new(
            Arc::clone(&fs),
            "parent",
        ));
        const UUID: &str = "8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        const CHILD: &str = "sub-8c153eaf-ed6c-4511-ba9e-bc2ede9624da";
        let mut record =
            crate::agent::subagent::task::TaskRecord::new("task-1", "researcher", "parent", "sess");
        record.status = crate::agent::subagent::task::TaskStatus::Running;
        record.sub_session_id = Some(CHILD.to_string());
        record.owner_instance_id = Some("crashed-instance".to_string());
        record.resumable = true;
        record.prompt = Some("inspect the parser".to_string());
        let mut records = std::collections::BTreeMap::new();
        records.insert("task-1".to_string(), record);
        fs.write(
            &RuntimeContext::default(),
            "agents/parent/tasks/sess.json",
            &serde_json::to_string(&records).unwrap(),
        )
        .await
        .unwrap();

        let tool = AgentSpawnTool::new(Arc::new(DefaultAgentManager::new(&[echo_entry()])))
            .with_task_repository(Arc::clone(&repo) as Arc<dyn TaskRepository>);
        let mut ctx = ToolExecutionContext::default();
        ctx.runtime
            .insert("sessionId".to_string(), serde_json::json!("sess"));

        let restored = tool.restore_stalled(&ctx).await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].task_id, "task-1");
        assert_eq!(restored[0].child_session, CHILD);
        // The turn had already reached the child, so it is told to continue instead of replaying
        // a prompt that would duplicate finished work.
        assert!(!restored[0].replayed_prompt);

        // The run really started and settled under the same record.
        let lookup = RuntimeContext::default().with_session_id("sess");
        let mut status = None;
        for _ in 0..100 {
            status = repo
                .get_task(&lookup, "sess", "task-1")
                .await
                .map(|task| task.get_task_status());
            if status == Some(crate::agent::subagent::task::TaskStatus::Completed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            status,
            Some(crate::agent::subagent::task::TaskStatus::Completed)
        );
        // A second restore finds nothing: the run this process owns must not start twice.
        assert!(tool.restore_stalled(&ctx).await.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
