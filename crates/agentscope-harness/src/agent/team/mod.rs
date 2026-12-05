//! Agent teams coordination, mirroring `io.agentscope.harness.agent.team`.
//!
//! Provides the [`TeamClient`] contract (task board + mailbox coordination),
//! the data model (`TeamTask` / `TeamMessage` / member & spec types),
//! [`TeamContext`] (the calling agent's view of its team) and [`LocalTeamClient`],
//! a single-node implementation using versioned CAS updates.
//!
//! Two deviations from the Java reference are deliberate:
//!
//! * **Mailboxes are cursor-based, not destructive.** `drain_mailbox` advances a
//!   per-member cursor and returns the messages past it, so a message is delivered
//!   to the model exactly once but is not thrown away: `list_messages` can still
//!   read the recent history. Java removes on read (`listMessages` + wakeup hints),
//!   which loses whatever the hint did not carry.
//! * **Team addressing is a `(namespace, team_id)` pair resolved from the caller's
//!   [`TeamContext`].** A `TeamClient` method only takes the scoped key string,
//!   so an in-process store stays one map while a distributed store can key by
//!   namespace without changing this contract.
//!
//! Conflict detection mirrors Java `TeamConflictException`: optimistic concurrent
//! updates that lose the race surface as [`TeamError::Conflict`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use agentscope_core::message::ToolErrorKind;
use chrono::{DateTime, Utc};
use thiserror::Error;

/// Team coordination errors (Java `TeamConflictException` and friends).
#[derive(Debug, Error)]
pub enum TeamError {
    /// Optimistic-concurrency loss: the record changed under us.
    #[error("team conflict on `{key}`: expected version {expected}, actual {actual}")]
    Conflict {
        key: String,
        expected: u64,
        actual: u64,
    },
    #[error("team `{0}` not found")]
    TeamNotFound(String),
    /// A team with this id already exists (`create_team` used to overwrite it silently).
    #[error("team `{0}` already exists")]
    TeamExists(String),
    #[error("task `{0}` not found")]
    TaskNotFound(String),
    #[error("member `{0}` not found")]
    MemberNotFound(String),
    #[error("task `{0}` is blocked by unfinished dependencies: {1:?}")]
    Blocked(String, Vec<String>),
    /// A member tried to message itself (Java: `cannot send a message to yourself;`
    /// `address another roster member`).
    #[error("cannot send a message to yourself; address another roster member")]
    SelfMessage,
    /// The task belongs to somebody else.
    #[error("task `{0}` is owned by another member")]
    TaskOwnedBy(String),
    #[error("task `{0}` is not in progress")]
    TaskNotInProgress(String),
    #[error("task `{0}` is already settled")]
    TaskTerminal(String),
    #[error("task `{0}` has no submitted plan")]
    PlanNotSubmitted(String),
    /// An opt-in completion gate requires the plan to be approved first.
    #[error("task `{0}` has no approved plan")]
    PlanNotApproved(String),
    /// The caller's role may not perform this operation.
    #[error("role {role} may not perform `{operation}`")]
    Forbidden { role: String, operation: String },
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    Other(String),
}

impl TeamError {
    /// Classifies the failure for the tool-result metadata (`ToolErrorKind`).
    ///
    /// Deterministic by construction: every variant is raised by a check in this
    /// module, never guessed from message text.
    pub fn kind(&self) -> ToolErrorKind {
        match self {
            TeamError::Conflict { .. } | TeamError::TeamExists(_) => ToolErrorKind::Conflict,
            TeamError::TeamNotFound(_)
            | TeamError::TaskNotFound(_)
            | TeamError::MemberNotFound(_) => ToolErrorKind::NotFound,
            TeamError::Forbidden { .. } => ToolErrorKind::PermissionDenied,
            TeamError::Blocked(_, _)
            | TeamError::SelfMessage
            | TeamError::TaskOwnedBy(_)
            | TeamError::TaskNotInProgress(_)
            | TeamError::TaskTerminal(_)
            | TeamError::PlanNotSubmitted(_)
            | TeamError::PlanNotApproved(_)
            | TeamError::InvalidArgument(_) => ToolErrorKind::InvalidArgument,
            TeamError::Other(_) => ToolErrorKind::InternalError,
        }
    }
}

pub type TeamResult<T> = std::result::Result<T, TeamError>;

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

/// Role of a member within a team.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TeamRole {
    Lead,
    #[default]
    Member,
}

impl TeamRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            TeamRole::Lead => "LEAD",
            TeamRole::Member => "MEMBER",
        }
    }
}

/// Lifecycle of a team task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TeamTaskStatus {
    #[default]
    Todo,
    InProgress,
    Done,
    Failed,
}

impl TeamTaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TeamTaskStatus::Todo => "TODO",
            TeamTaskStatus::InProgress => "IN_PROGRESS",
            TeamTaskStatus::Done => "DONE",
            TeamTaskStatus::Failed => "FAILED",
        }
    }

    /// `DONE` or `FAILED`: the task can no longer be claimed or settled.
    pub fn is_terminal(&self) -> bool {
        matches!(self, TeamTaskStatus::Done | TeamTaskStatus::Failed)
    }
}

/// Review state of a task plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanState {
    Submitted,
    Approved,
    Rejected,
}

impl PlanState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PlanState::Submitted => "SUBMITTED",
            PlanState::Approved => "APPROVED",
            PlanState::Rejected => "REJECTED",
        }
    }
}

/// A plan a worker submitted for its task and the lead's decision on it.
#[derive(Debug, Clone)]
pub struct TeamPlan {
    pub text: String,
    pub state: PlanState,
    pub submitted_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
    pub rejection_reason: Option<String>,
}

/// A task on the shared team board.
#[derive(Debug, Clone)]
pub struct TeamTask {
    pub id: String,
    pub team_id: String,
    pub subject: String,
    pub description: String,
    pub status: TeamTaskStatus,
    pub assignee: Option<String>,
    /// Ids of tasks that must complete before this one can start.
    pub blocked_by: Vec<String>,
    /// `complete_task` result summary, or the `fail_task` reason.
    pub result: Option<String>,
    pub plan: Option<TeamPlan>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Optimistic-concurrency version (incremented on every mutation).
    pub version: u64,
}

impl TeamTask {
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }
}

/// A message in a member's mailbox.
#[derive(Debug, Clone)]
pub struct TeamMessage {
    pub id: String,
    pub team_id: String,
    /// Monotonic per-team sequence. Ordering must not rely on `id`: a string sort
    /// puts `msg-10` before `msg-9` (Java lesson #1).
    pub seq: u64,
    pub from: String,
    /// `None` = broadcast to every member.
    pub to: Option<String>,
    pub content: String,
    pub created_at: DateTime<Utc>,
}

/// One member of a team.
#[derive(Debug, Clone)]
pub struct TeamMemberInfo {
    pub name: String,
    pub role: TeamRole,
    pub active: bool,
    /// Agent definition the member runs (Java `agentRef`), when known.
    pub agent_ref: Option<String>,
}

/// Aggregate view of a team.
#[derive(Debug, Clone, Default)]
pub struct TeamInfo {
    pub id: String,
    pub name: String,
    pub members: Vec<TeamMemberInfo>,
    /// Set by `complete_team`: the lead declared the objective done.
    pub completed: bool,
}

/// Spec used to create a team.
#[derive(Debug, Clone, Default)]
pub struct TeamCreateSpec {
    pub id: String,
    pub name: String,
    /// Members to seed; the first LEAD member becomes the lead.
    pub members: Vec<TeamMemberSpec>,
}

/// Spec for a single member (Java `TeamMemberSpec`).
#[derive(Debug, Clone)]
pub struct TeamMemberSpec {
    pub name: String,
    pub role: TeamRole,
    pub agent_ref: Option<String>,
}

impl TeamMemberSpec {
    pub fn new(name: impl Into<String>, role: TeamRole) -> Self {
        Self {
            name: name.into(),
            role,
            agent_ref: None,
        }
    }

    pub fn with_agent_ref(mut self, agent_ref: impl Into<String>) -> Self {
        self.agent_ref = Some(agent_ref.into());
        self
    }
}

/// Static roster entry carried by [`TeamContext`].
#[derive(Debug, Clone)]
pub struct TeamMemberSnapshot {
    pub name: String,
    pub agent_ref: Option<String>,
    pub status: String,
}

impl TeamMemberSnapshot {
    pub fn new(name: impl Into<String>, status: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            agent_ref: None,
            status: status.into(),
        }
    }
}

/// Recovery material rendered into the team guidance after a restart.
#[derive(Debug, Clone, Default)]
pub struct RecoveryContext {
    pub restart_count: u32,
    pub previous_session_id: Option<String>,
    pub interrupted_task: Option<InterruptedTask>,
    pub completed_tasks: Vec<CompletedTask>,
    pub recent_messages: Vec<RecentMessage>,
}

#[derive(Debug, Clone)]
pub struct InterruptedTask {
    pub id: String,
    pub subject: String,
}

#[derive(Debug, Clone)]
pub struct CompletedTask {
    pub id: String,
    pub subject: String,
    pub result: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RecentMessage {
    pub from: String,
    pub content: String,
}

/// Operations every member may perform.
const MEMBER_OPERATIONS: [&str; 12] = [
    "list_tasks",
    "list_claimable_tasks",
    "create_task",
    "claim_task",
    "unclaim_task",
    "complete_task",
    "fail_task",
    "send_message",
    "broadcast_message",
    "list_messages",
    "list_members",
    "submit_plan",
];

/// Operations only the lead may perform (team administration + review).
const LEAD_ONLY_OPERATIONS: [&str; 6] = [
    "assign_task",
    "spawn_member",
    "shutdown_member",
    "approve_plan",
    "reject_plan",
    "complete_team",
];

/// The calling agent's view of its team (role + what it may do).
#[derive(Debug, Clone, Default)]
pub struct TeamContext {
    pub team_id: Option<String>,
    /// Storage namespace; defaults to [`TeamContext::resolved_namespace`].
    pub namespace: Option<String>,
    /// The team objective, rendered into the guidance.
    pub objective: Option<String>,
    /// This agent's member name on the team (used by `teams_mode` wiring).
    pub member: Option<String>,
    pub role: Option<TeamRole>,
    /// Operation names permitted for this role. An empty vec is **not** "allow
    /// everything": the effective set is derived from the role instead, so a
    /// hand-built context can never silently grant lead powers (Java lesson #9).
    pub available_operations: Vec<String>,
    /// Static roster used when the client cannot be reached.
    pub members: Vec<TeamMemberSnapshot>,
    pub recovery: Option<RecoveryContext>,
}

impl TeamContext {
    /// Builds a context for `member` in `team_id` with the given role.
    pub fn new(team_id: impl Into<String>, member: impl Into<String>, role: TeamRole) -> Self {
        let mut ctx = Self::for_role(&team_id.into(), role);
        ctx.member = Some(member.into());
        ctx
    }

    /// Role-clipped operation set, always populated.
    pub fn for_role(team_id: &str, role: TeamRole) -> Self {
        let mut ops: Vec<String> = MEMBER_OPERATIONS.iter().map(|s| s.to_string()).collect();
        if role == TeamRole::Lead {
            ops.extend(LEAD_ONLY_OPERATIONS.iter().map(|s| s.to_string()));
        }
        Self {
            team_id: Some(team_id.to_string()),
            namespace: None,
            objective: None,
            member: None,
            role: Some(role),
            available_operations: ops,
            members: Vec::new(),
            recovery: None,
        }
    }

    pub fn with_objective(mut self, objective: impl Into<String>) -> Self {
        self.objective = Some(objective.into());
        self
    }

    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    pub fn with_members(mut self, members: Vec<TeamMemberSnapshot>) -> Self {
        self.members = members;
        self
    }

    pub fn with_recovery(mut self, recovery: RecoveryContext) -> Self {
        self.recovery = Some(recovery);
        self
    }

    /// The team id, when one was configured (`None` for a blank or missing id).
    pub fn resolved_team_id(&self) -> Option<&str> {
        self.team_id
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    /// Storage namespace, `"default"` when unset (Java `resolvedNamespace`).
    pub fn resolved_namespace(&self) -> &str {
        self.namespace
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("default")
    }

    /// Scoped board key: `namespace/team_id`, or just `team_id` for the default
    /// namespace. This is what a [`TeamClient`] is addressed with.
    pub fn scoped_team_id(&self) -> Option<String> {
        let team = self.resolved_team_id()?;
        let ns = self.resolved_namespace();
        Some(if ns == "default" {
            team.to_string()
        } else {
            format!("{ns}/{team}")
        })
    }

    pub fn is_lead(&self) -> bool {
        self.role == Some(TeamRole::Lead)
    }

    /// The effective operation set: the configured one when populated, otherwise
    /// the role default.
    pub fn effective_operations(&self) -> Vec<String> {
        if !self.available_operations.is_empty() {
            return self.available_operations.clone();
        }
        let role = self.role.unwrap_or(TeamRole::Member);
        let mut ops: Vec<String> = MEMBER_OPERATIONS.iter().map(|s| s.to_string()).collect();
        if role == TeamRole::Lead {
            ops.extend(LEAD_ONLY_OPERATIONS.iter().map(|s| s.to_string()));
        }
        ops
    }

    pub fn allows(&self, op: &str) -> bool {
        self.effective_operations().iter().any(|o| o == op)
    }
}

// ---------------------------------------------------------------------------
// Wakeup plumbing
// ---------------------------------------------------------------------------

/// A sink that can wake a teammate session on behalf of a [`TeamClient`].
///
/// `TeamClient` implementations cannot resolve runtime session ids, so they call
/// [`notify_wakeup`], which fans out to every registered sink. Returning `true`
/// means the notice was handed to the session path.
pub trait WakeupSink: Send + Sync {
    fn wake(&self, team_id: &str, member: &str, notice: Option<&str>) -> bool;
}

fn wakeup_sinks() -> &'static Mutex<Vec<Weak<dyn WakeupSink>>> {
    static SINKS: OnceLock<Mutex<Vec<Weak<dyn WakeupSink>>>> = OnceLock::new();
    SINKS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Registers a sink. Holds a weak reference, so a dropped session unregisters
/// itself instead of leaking (Java kept a strong map and needed `unregisterSession`).
pub fn register_wakeup_sink(sink: Weak<dyn WakeupSink>) {
    let mut sinks = wakeup_sinks().lock().unwrap();
    // Drop dead entries and any earlier registration of this same sink (a rebind
    // of the same middleware), then add it back. Keeping the others is the point:
    // several agents may share one team client.
    sinks.retain(|s| s.strong_count() > 0 && !s.ptr_eq(&sink));
    sinks.push(sink);
}

/// Wakes every live sink bound to `team_id`/`member`; returns whether at least
/// one accepted the notice.
pub fn notify_wakeup(team_id: &str, member: &str, notice: Option<&str>) -> bool {
    let sinks: Vec<Arc<dyn WakeupSink>> = {
        let mut guard = wakeup_sinks().lock().unwrap();
        guard.retain(|s| s.strong_count() > 0);
        guard.iter().filter_map(|s| s.upgrade()).collect()
    };
    let mut delivered = false;
    for sink in sinks {
        delivered |= sink.wake(team_id, member, notice);
    }
    delivered
}

/// Wakeup notifications delivered when messages arrive (Java `TeamWakeups`).
#[derive(Clone, Default)]
pub struct TeamWakeups {
    rx: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<TeamMessage>>>>,
}

impl TeamWakeups {
    /// Waits for the next wakeup, or `None` when the channel closed.
    pub async fn recv(&self) -> Option<TeamMessage> {
        let mut guard = self.rx.lock().await;
        let rx = guard.as_mut()?;
        rx.recv().await
    }
}

// ---------------------------------------------------------------------------
// Client contract
// ---------------------------------------------------------------------------

/// Coordination client over a team task board + mailboxes (Java `TeamClient`).
///
/// `team_id` is the **scoped** key from [`TeamContext::scoped_team_id`].
#[allow(clippy::too_many_arguments)]
pub trait TeamClient: Send + Sync {
    /// Creates a team from a spec and returns its info.
    fn create_team(&self, spec: TeamCreateSpec) -> TeamResult<TeamInfo>;

    /// Info about a team, if it exists.
    fn team_info(&self, team_id: &str) -> TeamResult<TeamInfo>;

    /// Creates a task on the board (status TODO, unassigned unless `assignee`).
    fn create_task(
        &self,
        team_id: &str,
        subject: &str,
        description: &str,
        blocked_by: Vec<String>,
        assignee: Option<&str>,
    ) -> TeamResult<TeamTask>;

    /// Assigns a task to a member (CAS-guarded on the task version).
    fn assign_task(
        &self,
        team_id: &str,
        task_id: &str,
        assignee: &str,
        expected_version: Option<u64>,
    ) -> TeamResult<TeamTask>;

    /// Claims a task for self (TODO → IN_PROGRESS); fails when blocked or owned
    /// by somebody else. Claiming your own in-progress task is idempotent.
    fn claim_task(&self, team_id: &str, task_id: &str, claimant: &str) -> TeamResult<TeamTask>;

    /// Releases a task back to TODO (IN_PROGRESS → TODO).
    fn unclaim_task(
        &self,
        team_id: &str,
        task_id: &str,
        expected_version: Option<u64>,
    ) -> TeamResult<TeamTask>;

    /// Completes an in-progress task, recording `result`.
    fn complete_task(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        result: &str,
    ) -> TeamResult<TeamTask>;

    /// Marks a task failed, recording `reason`.
    fn fail_task(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        reason: &str,
    ) -> TeamResult<TeamTask>;

    /// Lists all tasks on the board.
    fn list_tasks(&self, team_id: &str) -> TeamResult<Vec<TeamTask>>;

    /// Tasks `member` may claim: open (or already owned by `member`) and unblocked.
    fn list_claimable_tasks(&self, team_id: &str, member: &str) -> TeamResult<Vec<TeamTask>>;

    /// Sends a direct message to a member (delivers a wakeup).
    fn send_message(
        &self,
        team_id: &str,
        from: &str,
        to: &str,
        content: &str,
    ) -> TeamResult<TeamMessage>;

    /// Broadcasts to every active member except `from`.
    fn broadcast_message(
        &self,
        team_id: &str,
        from: &str,
        content: &str,
    ) -> TeamResult<Vec<TeamMessage>>;

    /// Recent messages on the team log, newest last. Non-destructive.
    fn list_messages(&self, team_id: &str, limit: usize) -> TeamResult<Vec<TeamMessage>>;

    /// Drains the member's **unread** mailbox: messages past the member's cursor.
    /// Advancing the cursor is what marks them delivered; nothing is deleted, so
    /// `list_messages` still sees them.
    fn drain_mailbox(&self, team_id: &str, member: &str) -> Vec<TeamMessage>;

    /// Registers a wakeup receiver for a member.
    fn subscribe_wakeups(&self, team_id: &str, member: &str) -> TeamWakeups;

    /// Members of the team.
    fn list_members(&self, team_id: &str) -> TeamResult<Vec<TeamMemberInfo>>;

    /// Adds a member at runtime (lead-only in role clipping).
    fn spawn_member(&self, team_id: &str, spec: TeamMemberSpec) -> TeamResult<TeamMemberInfo>;

    /// Deactivates a member (their mailbox is preserved).
    fn shutdown_member(&self, team_id: &str, member: &str) -> TeamResult<()>;

    /// Submits (or replaces) a plan for a task the member owns.
    fn submit_plan(
        &self,
        team_id: &str,
        task_id: &str,
        member: &str,
        plan: &str,
    ) -> TeamResult<TeamTask>;

    /// Approves a submitted plan (lead-only in role clipping).
    fn approve_plan(&self, team_id: &str, task_id: &str, by: &str) -> TeamResult<TeamTask>;

    /// Rejects a submitted plan (lead-only in role clipping).
    fn reject_plan(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        reason: &str,
    ) -> TeamResult<TeamTask>;

    /// Marks the team completed (lead-only in role clipping). This is a close marker, not a
    /// guarantee that every task is terminal: callers should inspect `list_tasks` (the team
    /// tool reports outstanding ids).
    fn complete_team(&self, team_id: &str) -> TeamResult<TeamInfo>;

    /// Whether any task on the board is still non-terminal. Used by blocking waits
    /// to learn that teammates are still working.
    fn has_outstanding_work(&self, team_id: &str) -> bool {
        self.list_tasks(team_id)
            .map(|tasks| tasks.iter().any(|t| !t.is_terminal()))
            .unwrap_or(false)
    }
}

// ---------------------------------------------------------------------------
// Local implementation (versioned CAS store)
// ---------------------------------------------------------------------------

/// Most recent messages kept on the team log. Mailboxes point at the same
/// messages, so trimming the log never hides an unread one.
const MAX_MESSAGE_LOG: usize = 500;

struct TeamBoard {
    name: String,
    completed: bool,
    members: HashMap<String, TeamMemberInfo>,
    tasks: HashMap<String, TeamTask>,
    mailboxes: HashMap<String, Vec<TeamMessage>>,
    /// Per-member read cursor: the highest delivered message seq.
    cursors: HashMap<String, u64>,
    log: Vec<TeamMessage>,
    next_message_seq: u64,
    next_task_seq: u64,
    wakeups: HashMap<String, Vec<tokio::sync::mpsc::UnboundedSender<TeamMessage>>>,
}

impl TeamBoard {
    fn lead_name(&self) -> Option<String> {
        self.members
            .values()
            .find(|m| m.role == TeamRole::Lead)
            .map(|m| m.name.clone())
    }

    fn require_member(&self, name: &str) -> TeamResult<()> {
        if self.members.contains_key(name) {
            Ok(())
        } else {
            Err(TeamError::MemberNotFound(name.to_string()))
        }
    }

    /// Appends one message: log, recipient mailbox, wakeup subscribers.
    fn deliver(&mut self, mut msg: TeamMessage) {
        self.next_message_seq += 1;
        msg.seq = self.next_message_seq;
        self.log.push(msg.clone());
        if self.log.len() > MAX_MESSAGE_LOG {
            let excess = self.log.len() - MAX_MESSAGE_LOG;
            self.log.drain(0..excess);
        }
        if let Some(to) = msg.to.clone() {
            self.mailboxes
                .entry(to.clone())
                .or_default()
                .push(msg.clone());
            // Every subscriber of the member gets the wakeup: the map used to key one sender
            // per member name, so a second subscriber replaced the first and its `recv()`
            // returned `None` immediately. A closed subscriber is dropped, not kept forever.
            if let Some(senders) = self.wakeups.get_mut(&to) {
                senders.retain(|tx| tx.send(msg.clone()).is_ok());
            }
        }
    }

    fn active_recipients(&self, from: &str) -> Vec<String> {
        self.members
            .values()
            .filter(|m| m.active && m.name != from)
            .map(|m| m.name.clone())
            .collect()
    }
}

/// Single-node [`TeamClient`] with per-task versioned CAS updates.
pub struct LocalTeamClient {
    boards: Mutex<HashMap<String, Arc<Mutex<TeamBoard>>>>,
    /// Opt-in: when true, `complete_task` requires an `Approved` plan. The default is false,
    /// which keeps the Java-compatible advisory plan workflow.
    require_plan_approval: bool,
}

impl LocalTeamClient {
    pub fn new() -> Self {
        Self {
            boards: Mutex::new(HashMap::new()),
            require_plan_approval: false,
        }
    }

    /// Requires `complete_task` to see an approved plan. Opt-in; the default keeps the
    /// Java-compatible advisory plan workflow.
    pub fn with_plan_approval_gate(mut self, required: bool) -> Self {
        self.require_plan_approval = required;
        self
    }

    /// Runs `f` with exclusive access to the team board, mapping a missing
    /// team to [`TeamError::TeamNotFound`].
    fn with_board<T>(
        &self,
        team_id: &str,
        f: impl FnOnce(&mut TeamBoard) -> TeamResult<T>,
    ) -> TeamResult<T> {
        let entry = self
            .boards
            .lock()
            .unwrap()
            .get(team_id)
            .cloned()
            .ok_or_else(|| TeamError::TeamNotFound(team_id.to_string()))?;
        let mut board = entry.lock().unwrap();
        f(&mut board)
    }

    /// CAS update of a task under the board lock; bumps version + timestamp.
    fn cas_update<F>(
        &self,
        team_id: &str,
        task_id: &str,
        expected_version: Option<u64>,
        mutate: F,
    ) -> TeamResult<TeamTask>
    where
        F: FnOnce(&mut TeamTask) -> TeamResult<()>,
    {
        self.with_board(team_id, |board| {
            let task = board
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| TeamError::TaskNotFound(task_id.to_string()))?;
            if let Some(expected) = expected_version {
                if task.version != expected {
                    return Err(TeamError::Conflict {
                        key: format!("{team_id}/{task_id}"),
                        expected,
                        actual: task.version,
                    });
                }
            }
            mutate(task)?;
            task.version += 1;
            task.updated_at = Utc::now();
            Ok(task.clone())
        })
    }

    /// Tasks whose `blocked_by` dependencies are not all DONE.
    fn blocked_dependencies(board: &TeamBoard, task: &TeamTask) -> Vec<String> {
        task.blocked_by
            .iter()
            .filter(|dep| {
                board
                    .tasks
                    .get(*dep)
                    .map(|d| d.status != TeamTaskStatus::Done)
                    .unwrap_or(true)
            })
            .cloned()
            .collect()
    }
}

impl Default for LocalTeamClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamClient for LocalTeamClient {
    fn create_team(&self, spec: TeamCreateSpec) -> TeamResult<TeamInfo> {
        let mut board = TeamBoard {
            name: spec.name.clone(),
            completed: false,
            members: HashMap::new(),
            tasks: HashMap::new(),
            mailboxes: HashMap::new(),
            cursors: HashMap::new(),
            log: Vec::new(),
            next_message_seq: 0,
            next_task_seq: 0,
            wakeups: HashMap::new(),
        };
        let mut members: Vec<TeamMemberInfo> = spec
            .members
            .iter()
            .map(|m| TeamMemberInfo {
                name: m.name.clone(),
                role: m.role,
                active: true,
                agent_ref: m.agent_ref.clone(),
            })
            .collect();
        members.sort_by(|a, b| a.name.cmp(&b.name));
        for m in &members {
            board.members.insert(m.name.clone(), m.clone());
        }
        let info = TeamInfo {
            id: spec.id.clone(),
            name: spec.name.clone(),
            members,
            completed: false,
        };
        // Two teams used to share one id: `insert` replaced the previous board, so every task
        // and member of the first team silently disappeared. Refuse instead.
        let mut boards = self.boards.lock().unwrap();
        if boards.contains_key(&spec.id) {
            return Err(TeamError::TeamExists(spec.id));
        }
        boards.insert(spec.id, Arc::new(Mutex::new(board)));
        Ok(info)
    }

    fn team_info(&self, team_id: &str) -> TeamResult<TeamInfo> {
        self.with_board(team_id, |board| {
            let mut members: Vec<TeamMemberInfo> = board.members.values().cloned().collect();
            members.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(TeamInfo {
                id: team_id.to_string(),
                name: board.name.clone(),
                members,
                completed: board.completed,
            })
        })
    }

    fn create_task(
        &self,
        team_id: &str,
        subject: &str,
        description: &str,
        blocked_by: Vec<String>,
        assignee: Option<&str>,
    ) -> TeamResult<TeamTask> {
        let mut task = None;
        self.with_board(team_id, |board| {
            if let Some(assignee) = assignee {
                board.require_member(assignee)?;
            }
            let now = Utc::now();
            board.next_task_seq += 1;
            let created = TeamTask {
                id: format!("task-{}", board.next_task_seq),
                team_id: team_id.to_string(),
                subject: subject.to_string(),
                description: description.to_string(),
                status: TeamTaskStatus::Todo,
                assignee: assignee.map(str::to_string),
                blocked_by,
                result: None,
                plan: None,
                created_at: now,
                updated_at: now,
                version: 1,
            };
            board.tasks.insert(created.id.clone(), created.clone());
            task = Some(created);
            Ok(())
        })?;
        let task = task.expect("create_task always assigns");
        if let Some(assignee) = &task.assignee {
            notify_wakeup(
                team_id,
                assignee,
                Some(&format!(
                    "Task `{}` assigned to you: {}",
                    task.id, task.subject
                )),
            );
        }
        Ok(task)
    }

    fn assign_task(
        &self,
        team_id: &str,
        task_id: &str,
        assignee: &str,
        expected_version: Option<u64>,
    ) -> TeamResult<TeamTask> {
        self.with_board(team_id, |board| board.require_member(assignee))?;
        let task = self.cas_update(team_id, task_id, expected_version, |t| {
            if t.is_terminal() {
                return Err(TeamError::TaskTerminal(t.id.clone()));
            }
            t.assignee = Some(assignee.to_string());
            Ok(())
        })?;
        notify_wakeup(
            team_id,
            assignee,
            Some(&format!(
                "Task `{}` assigned to you: {}",
                task.id, task.subject
            )),
        );
        Ok(task)
    }

    fn claim_task(&self, team_id: &str, task_id: &str, claimant: &str) -> TeamResult<TeamTask> {
        self.with_board(team_id, |board| {
            board.require_member(claimant)?;
            let task = board
                .tasks
                .get(task_id)
                .ok_or_else(|| TeamError::TaskNotFound(task_id.to_string()))?;
            if task.is_terminal() {
                return Err(TeamError::TaskTerminal(task_id.to_string()));
            }
            // Claiming your own in-progress task is a no-op, not a conflict: an
            // agent that retries the call must not be told it lost a race with itself.
            if task.status == TeamTaskStatus::InProgress
                && task.assignee.as_deref() == Some(claimant)
            {
                return Ok(task.clone());
            }
            if let Some(owner) = &task.assignee {
                if owner != claimant {
                    return Err(TeamError::TaskOwnedBy(task_id.to_string()));
                }
            }
            let blocked = Self::blocked_dependencies(board, task);
            if !blocked.is_empty() {
                return Err(TeamError::Blocked(task_id.to_string(), blocked));
            }
            let task = board
                .tasks
                .get_mut(task_id)
                .expect("checked above under the same lock");
            task.assignee = Some(claimant.to_string());
            task.status = TeamTaskStatus::InProgress;
            task.version += 1;
            task.updated_at = Utc::now();
            Ok(task.clone())
        })
    }

    fn unclaim_task(
        &self,
        team_id: &str,
        task_id: &str,
        expected_version: Option<u64>,
    ) -> TeamResult<TeamTask> {
        self.cas_update(team_id, task_id, expected_version, |t| {
            if t.status != TeamTaskStatus::InProgress {
                return Err(TeamError::TaskNotInProgress(t.id.clone()));
            }
            t.status = TeamTaskStatus::Todo;
            t.assignee = None;
            Ok(())
        })
    }

    fn complete_task(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        result: &str,
    ) -> TeamResult<TeamTask> {
        let require_plan = self.require_plan_approval;
        let task = self.cas_update(team_id, task_id, None, |t| {
            if t.is_terminal() {
                return Err(TeamError::TaskTerminal(t.id.clone()));
            }
            if t.status != TeamTaskStatus::InProgress {
                return Err(TeamError::TaskNotInProgress(t.id.clone()));
            }
            if require_plan && t.plan.as_ref().map(|plan| plan.state) != Some(PlanState::Approved) {
                return Err(TeamError::PlanNotApproved(t.id.clone()));
            }
            t.status = TeamTaskStatus::Done;
            t.result = Some(result.to_string());
            t.assignee.get_or_insert_with(|| by.to_string());
            Ok(())
        })?;
        self.notify_settlement(team_id, &task, "completed");
        Ok(task)
    }

    fn fail_task(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        reason: &str,
    ) -> TeamResult<TeamTask> {
        let task = self.cas_update(team_id, task_id, None, |t| {
            if t.is_terminal() {
                return Err(TeamError::TaskTerminal(t.id.clone()));
            }
            t.status = TeamTaskStatus::Failed;
            t.result = Some(reason.to_string());
            t.assignee.get_or_insert_with(|| by.to_string());
            Ok(())
        })?;
        self.notify_settlement(team_id, &task, "failed");
        Ok(task)
    }

    fn list_tasks(&self, team_id: &str) -> TeamResult<Vec<TeamTask>> {
        self.with_board(team_id, |board| {
            let mut tasks: Vec<TeamTask> = board.tasks.values().cloned().collect();
            tasks.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
            Ok(tasks)
        })
    }

    fn list_claimable_tasks(&self, team_id: &str, member: &str) -> TeamResult<Vec<TeamTask>> {
        self.with_board(team_id, |board| {
            let mut tasks: Vec<TeamTask> = board
                .tasks
                .values()
                .filter(|t| {
                    if t.is_terminal() {
                        return false;
                    }
                    let mine_or_open = match t.assignee.as_deref() {
                        None | Some("") => true,
                        Some(owner) => owner == member,
                    };
                    mine_or_open && Self::blocked_dependencies(board, t).is_empty()
                })
                .cloned()
                .collect();
            tasks.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
            Ok(tasks)
        })
    }

    fn send_message(
        &self,
        team_id: &str,
        from: &str,
        to: &str,
        content: &str,
    ) -> TeamResult<TeamMessage> {
        let msg = self.with_board(team_id, |board| {
            if from == to {
                return Err(TeamError::SelfMessage);
            }
            board.require_member(to)?;
            let mut msg = TeamMessage {
                id: String::new(),
                team_id: team_id.to_string(),
                seq: 0,
                from: from.to_string(),
                to: Some(to.to_string()),
                content: content.to_string(),
                created_at: Utc::now(),
            };
            board.deliver(msg.clone());
            msg = board
                .log
                .last()
                .cloned()
                .expect("deliver always appends a log entry");
            Ok(msg)
        })?;
        notify_wakeup(team_id, to, Some(content));
        Ok(msg)
    }

    fn broadcast_message(
        &self,
        team_id: &str,
        from: &str,
        content: &str,
    ) -> TeamResult<Vec<TeamMessage>> {
        let (sent, recipients) = self.with_board(team_id, |board| {
            let recipients = board.active_recipients(from);
            let mut sent = Vec::with_capacity(recipients.len());
            for to in &recipients {
                board.deliver(TeamMessage {
                    id: String::new(),
                    team_id: team_id.to_string(),
                    seq: 0,
                    from: from.to_string(),
                    to: Some(to.clone()),
                    content: content.to_string(),
                    created_at: Utc::now(),
                });
                sent.push(
                    board
                        .log
                        .last()
                        .cloned()
                        .expect("deliver always appends a log entry"),
                );
            }
            Ok((sent, recipients))
        })?;
        for to in &recipients {
            notify_wakeup(team_id, to, Some(content));
        }
        Ok(sent)
    }

    fn list_messages(&self, team_id: &str, limit: usize) -> TeamResult<Vec<TeamMessage>> {
        let limit = limit.clamp(1, MAX_MESSAGE_LOG);
        self.with_board(team_id, |board| {
            let start = board.log.len().saturating_sub(limit);
            Ok(board.log[start..].to_vec())
        })
    }

    fn drain_mailbox(&self, team_id: &str, member: &str) -> Vec<TeamMessage> {
        self.with_board(team_id, |board| {
            let cursor = board.cursors.get(member).copied().unwrap_or(0);
            let pending: Vec<TeamMessage> = board
                .mailboxes
                .get(member)
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|m| m.seq > cursor)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if let Some(last) = pending.last() {
                board.cursors.insert(member.to_string(), last.seq);
            }
            Ok(pending)
        })
        .unwrap_or_default()
    }

    fn subscribe_wakeups(&self, team_id: &str, member: &str) -> TeamWakeups {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = self.with_board(team_id, |board| {
            board
                .wakeups
                .entry(member.to_string())
                .or_default()
                .push(tx);
            Ok(())
        });
        TeamWakeups {
            rx: Arc::new(tokio::sync::Mutex::new(Some(rx))),
        }
    }

    fn list_members(&self, team_id: &str) -> TeamResult<Vec<TeamMemberInfo>> {
        self.with_board(team_id, |board| {
            let mut members: Vec<TeamMemberInfo> = board.members.values().cloned().collect();
            members.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(members)
        })
    }

    fn spawn_member(&self, team_id: &str, spec: TeamMemberSpec) -> TeamResult<TeamMemberInfo> {
        self.with_board(team_id, |board| {
            if board.members.contains_key(&spec.name) {
                return Err(TeamError::TeamExists(spec.name));
            }
            let info = TeamMemberInfo {
                name: spec.name.clone(),
                role: spec.role,
                active: true,
                agent_ref: spec.agent_ref,
            };
            board.members.insert(spec.name, info.clone());
            Ok(info)
        })
    }

    fn shutdown_member(&self, team_id: &str, member: &str) -> TeamResult<()> {
        self.with_board(team_id, |board| {
            let m = board
                .members
                .get_mut(member)
                .ok_or_else(|| TeamError::MemberNotFound(member.to_string()))?;
            m.active = false;
            board.wakeups.remove(member);
            Ok(())
        })
    }

    fn submit_plan(
        &self,
        team_id: &str,
        task_id: &str,
        member: &str,
        plan: &str,
    ) -> TeamResult<TeamTask> {
        if plan.trim().is_empty() {
            return Err(TeamError::InvalidArgument(
                "plan must not be blank".to_string(),
            ));
        }
        let task = self.cas_update(team_id, task_id, None, |t| {
            if t.is_terminal() {
                return Err(TeamError::TaskTerminal(t.id.clone()));
            }
            if let Some(owner) = &t.assignee {
                if owner != member {
                    return Err(TeamError::TaskOwnedBy(t.id.clone()));
                }
            } else {
                t.assignee = Some(member.to_string());
            }
            t.plan = Some(TeamPlan {
                text: plan.to_string(),
                state: PlanState::Submitted,
                submitted_at: Utc::now(),
                decided_at: None,
                decided_by: None,
                rejection_reason: None,
            });
            Ok(())
        })?;
        if let Some(lead) = self.with_board(team_id, |b| Ok(b.lead_name()))? {
            notify_wakeup(
                team_id,
                &lead,
                Some(&format!(
                    "{} submitted a plan for task `{}`: {plan}",
                    member, task.id
                )),
            );
        }
        Ok(task)
    }

    fn approve_plan(&self, team_id: &str, task_id: &str, by: &str) -> TeamResult<TeamTask> {
        self.decide_plan(team_id, task_id, by, PlanState::Approved, None)
    }

    fn reject_plan(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        reason: &str,
    ) -> TeamResult<TeamTask> {
        self.decide_plan(team_id, task_id, by, PlanState::Rejected, Some(reason))
    }

    fn complete_team(&self, team_id: &str) -> TeamResult<TeamInfo> {
        self.with_board(team_id, |board| {
            board.completed = true;
            let mut members: Vec<TeamMemberInfo> = board.members.values().cloned().collect();
            members.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(TeamInfo {
                id: team_id.to_string(),
                name: board.name.clone(),
                members,
                completed: true,
            })
        })
    }
}

impl LocalTeamClient {
    fn notify_settlement(&self, team_id: &str, task: &TeamTask, verb: &str) {
        let Ok(lead) = self.with_board(team_id, |board| Ok(board.lead_name())) else {
            return;
        };
        let Some(lead) = lead else { return };
        if task.assignee.as_deref() == Some(lead.as_str()) {
            return;
        }
        let detail = task.result.clone().unwrap_or_default();
        let notice = if detail.is_empty() {
            format!("Task `{}` {verb}: {}", task.id, task.subject)
        } else {
            format!("Task `{}` {verb}: {}\n{detail}", task.id, task.subject)
        };
        notify_wakeup(team_id, &lead, Some(&notice));
    }

    fn decide_plan(
        &self,
        team_id: &str,
        task_id: &str,
        by: &str,
        state: PlanState,
        reason: Option<&str>,
    ) -> TeamResult<TeamTask> {
        // Defense in depth: the tool layer already clips lead-only operations, but a host that
        // calls `TeamClient` directly must not be able to self-approve a plan.
        let role = self.with_board(team_id, |board| {
            board
                .members
                .get(by)
                .map(|member| member.role)
                .ok_or_else(|| TeamError::MemberNotFound(by.to_string()))
        })?;
        if role != TeamRole::Lead {
            return Err(TeamError::Forbidden {
                role: format!("{role:?}"),
                operation: match state {
                    PlanState::Approved => "approve_plan",
                    PlanState::Rejected => "reject_plan",
                    PlanState::Submitted => "decide_plan",
                }
                .to_string(),
            });
        }
        let task = self.cas_update(team_id, task_id, None, |t| {
            let plan = t
                .plan
                .as_mut()
                .ok_or_else(|| TeamError::PlanNotSubmitted(t.id.clone()))?;
            if plan.state != PlanState::Submitted {
                return Err(TeamError::InvalidArgument(format!(
                    "plan for task `{}` was already {}",
                    t.id,
                    plan.state.as_str().to_ascii_lowercase()
                )));
            }
            plan.state = state;
            plan.decided_at = Some(Utc::now());
            plan.decided_by = Some(by.to_string());
            plan.rejection_reason = reason.map(str::to_string);
            Ok(())
        })?;
        if let Some(owner) = task.assignee.clone() {
            let notice = match state {
                PlanState::Approved => format!("Your plan for task `{}` was approved", task.id),
                PlanState::Rejected => format!(
                    "Your plan for task `{}` was rejected: {}",
                    task.id,
                    reason.unwrap_or("no reason given")
                ),
                PlanState::Submitted => String::new(),
            };
            notify_wakeup(team_id, &owner, Some(&notice));
        }
        Ok(task)
    }
}
