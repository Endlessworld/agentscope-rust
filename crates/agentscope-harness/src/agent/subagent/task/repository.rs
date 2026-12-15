//! Repository for managing background subagent tasks, scoped by session, mirroring
//! `TaskRepository`.

use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use async_trait::async_trait;

use super::background::BackgroundTask;
use super::delivery::TaskDelivery;
use super::spec::TaskRunSpec;
use super::status::TaskStatus;

/// What a completion callback is told once a background task settles (#4102).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCompletion {
    pub task_id: String,
    pub sub_agent_id: String,
    pub session_id: String,
    /// The status the task settled in (`Completed` / `Failed` / `Cancelled`). Callers must
    /// branch on this instead of guessing from [`result`](Self::result): a cancellation still
    /// carries its `[cancelled]` result text.
    pub status: TaskStatus,
    /// The task result: `Some` for a completed task (and the `[cancelled]` marker text for a
    /// cancelled one), `None` for a failed task.
    pub result: Option<String>,
    /// The failure message for a failed task. Automatic notifications never embed it (it can
    /// leak paths or credentials); `task_output`/`task_list` read it from the task record.
    pub error: Option<String>,
    /// Whether the parent should be woken (#4530). `Some(false)` still delivers the result; it
    /// only means "do not start a turn for it right now". `None` leaves the choice to the host,
    /// which keeps the previous always-wake behaviour.
    pub wake: Option<bool>,
}

/// Callback invoked when a task settles in a terminal state (COMPLETED, FAILED or CANCELLED).
pub type TaskCompletionCallback = Arc<dyn Fn(TaskCompletion) + Send + Sync>;

/// Prefix of the completion payload a cancelled task reports.
///
/// Kept for pollers (`task_output` result text); callback consumers must branch on
/// [`TaskCompletion::status`] rather than on this prefix.
pub const CANCELLED_RESULT_PREFIX: &str = "[cancelled] ";

/// What a cancellation attempt actually achieved.
///
/// `Requested` is deliberately distinct from `Terminated`: a local task runs on the blocking
/// pool, which cannot be aborted, so the honest answer is that cancellation was requested and
/// the run may still be unwinding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// No task with that id is tracked for the session.
    NotFound,
    /// The task already reached a terminal state; nothing to cancel.
    AlreadyTerminal(TaskStatus),
    /// Cancellation was delivered; the run may still be finishing.
    Requested,
    /// The task is terminal now (it had already stopped when the cancel landed).
    Terminated,
    /// Cancellation could not be delivered (e.g. the remote endpoint refused it).
    Failed(String),
}

impl CancelOutcome {
    /// Whether a caller should treat this as "found and cancellation attempted".
    pub fn accepted(&self) -> bool {
        matches!(
            self,
            CancelOutcome::Requested
                | CancelOutcome::Terminated
                | CancelOutcome::AlreadyTerminal(_)
        )
    }
}

/// Everything a host needs to hand a stopped subagent turn back to the child.
///
/// Persisted with the task record: the record used to keep only the *result* of a run, which
/// made a crash unrecoverable (there was no way to reconstruct what the run was asked to do).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResumeSpec {
    /// The prompt the turn was given (the raw text, before any plan-mode wrapper).
    pub prompt: String,
    /// The user-facing label the spawn declared, if any.
    pub label: Option<String>,
    /// Whether the run was spawned under plan mode.
    pub plan_mode: bool,
    /// The model the declaration pinned, if any.
    pub model: Option<String>,
    /// Whether a host may resume this record after it stops.
    pub resumable: bool,
}

/// A task record whose run stopped and whose work can be continued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResume {
    pub task_id: String,
    pub agent_id: String,
    /// The child session the live client saw (`sub-<uuid>`), when the record has one.
    pub child_session: Option<String>,
    pub status: TaskStatus,
    pub spec: TaskResumeSpec,
    /// How many times a host already took this record over.
    pub resume_attempts: u32,
    /// The wake policy the original run was submitted with, so a resume does not change whether
    /// its completion starts a turn for the parent.
    pub wake_on_completion: Option<bool>,
}

/// [`RuntimeContext`](agentscope_core::agent::RuntimeContext) `metadata` key for callers that
/// retain execution ownership and collect results themselves; when set to `true` no completion
/// callback is fired for that call. Mirrors Java `TaskRepository#SUPPRESS_COMPLETION_CALLBACK`.
pub const SUPPRESS_COMPLETION_CALLBACK: &str = "harness.suppressTaskCompletionCallback";

/// What a non-terminal task record says about whether any process is still working on it.
///
/// A workspace may be shared by several processes, so "this process holds no handle for it" is
/// not evidence that the task died: the identity of the owner (and its liveness proof) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskLiveness {
    /// Some process — possibly another one — is still running it.
    Owned,
    /// No process can finish it any more: the owner is gone.
    Stranded,
    /// The repository cannot tell (no ownership metadata, or an unknown task).
    Unknown,
}

/// Repository for managing background subagent tasks, scoped by session. All operations are
/// scoped to a `session_id` so that tasks from different parent sessions are isolated.
#[async_trait]
pub trait TaskRepository: Send + Sync {
    /// Retrieve a background task by session and task id, or `None` if not found.
    async fn get_task(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        task_id: &str,
    ) -> Option<Arc<BackgroundTask>>;

    /// Submit a new background task according to `TaskRunSpec`.
    async fn put_task(
        &self,
        ctx: &RuntimeContext,
        task_id: &str,
        sub_agent_id: &str,
        session_id: &str,
        spec: TaskRunSpec,
    ) -> Arc<BackgroundTask>;

    /// Remove a task from the repository.
    async fn remove_task(&self, ctx: &RuntimeContext, session_id: &str, task_id: &str);

    /// Clear all tasks across all sessions.
    fn clear(&self);

    /// List all tracked tasks for the given session, optionally filtered by status.
    async fn list_tasks(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        filter: Option<TaskStatus>,
    ) -> Vec<Arc<BackgroundTask>>;

    /// Cancel a running task. Returns true if the task was found and cancellation attempted.
    ///
    /// Kept for callers that only need the boolean; [`Self::request_cancel`] reports what the
    /// attempt actually achieved (a failed remote cancel used to answer `true` here).
    async fn cancel_task(&self, ctx: &RuntimeContext, session_id: &str, task_id: &str) -> bool {
        self.request_cancel(ctx, session_id, task_id)
            .await
            .accepted()
    }

    /// Cancel every task that belongs to `session_id` and is still live.
    ///
    /// A cancelled parent used to stop alone: its children kept running (and billing) with
    /// nobody to receive their result. Returns how many tasks were signalled.
    async fn cancel_session_tasks(&self, ctx: &RuntimeContext, session_id: &str) -> usize {
        let mut signalled = 0;
        for task in self.list_tasks(ctx, session_id, None).await {
            if task.get_task_status().is_terminal() {
                continue;
            }
            if self
                .request_cancel(ctx, session_id, task.task_id())
                .await
                .accepted()
            {
                signalled += 1;
            }
        }
        signalled
    }

    /// Cancel a running task and report the exact outcome.
    ///
    /// The default implementation preserves the pull-only behaviour of repositories that only
    /// implement [`Self::cancel_task`].
    async fn request_cancel(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        task_id: &str,
    ) -> CancelOutcome {
        match self.get_task(ctx, session_id, task_id).await {
            None => CancelOutcome::NotFound,
            Some(task) if task.get_task_status().is_terminal() => {
                CancelOutcome::AlreadyTerminal(task.get_task_status())
            }
            Some(task) => {
                task.cancel();
                if task.is_execution_finished() {
                    CancelOutcome::Terminated
                } else {
                    CancelOutcome::Requested
                }
            }
        }
    }

    /// What a non-terminal record says about its owner, when the repository can tell.
    ///
    /// A caller that may resume a task (a follow-up `agent_send` in a fresh process) must not
    /// drive the same session twice, and a caller that waits must not wait for a task nobody runs.
    async fn non_terminal_liveness(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        task_id: &str,
    ) -> TaskLiveness {
        let _ = (ctx, session_id, task_id);
        TaskLiveness::Unknown
    }

    /// Settles the tasks of `session_id` that no live process will ever finish.
    ///
    /// A host calls this when it takes over a workspace (a `session/load` in a fresh process), so
    /// a record left `Running` by a previous process becomes terminal and can be replayed and
    /// delivered. Returns how many records were settled. The default settles nothing: a
    /// repository that cannot tell an owner from a stranger must not guess.
    async fn settle_stranded(&self, ctx: &RuntimeContext, session_id: &str) -> usize {
        let _ = (ctx, session_id);
        0
    }

    // ---------------------------------------------------------------------
    // Resume API. A subagent turn is worth continuing across a crash or a process hand-off;
    // these let a host find the records that stopped, take one over, and re-run it.
    // ---------------------------------------------------------------------

    /// Persists what the record's latest run was asked to do.
    ///
    /// Called after [`Self::put_task`] on every spawn / send / resume, so a later process can
    /// rebuild the turn instead of only seeing its (missing) result. Increments the record's
    /// `turn_seq`.
    async fn describe_task(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        task_id: &str,
        spec: TaskResumeSpec,
    ) {
        let _ = (ctx, session_id, task_id, spec);
    }

    /// Lists the records a host may resume: non-terminal, marked resumable, and carrying a
    /// prompt. Records another live process owns are excluded.
    async fn list_resumable(&self, ctx: &RuntimeContext, session_id: &str) -> Vec<TaskResume> {
        let _ = (ctx, session_id);
        Vec::new()
    }

    /// Takes ownership of one record so this process is the one that resumes it.
    ///
    /// Returns `false` when the record is terminal, not resumable, already running here, or
    /// owned by another process that is still alive. On success the owner is stamped and
    /// `resume_attempts` is incremented.
    async fn claim_task(&self, ctx: &RuntimeContext, session_id: &str, task_id: &str) -> bool {
        let _ = (ctx, session_id, task_id);
        false
    }

    /// Cancels a running task while keeping its work resumable.
    ///
    /// This is the turn/session-level stop (a process hand-off, a stopped conversation), not
    /// the explicit discard of [`Self::request_cancel`]: the record settles as
    /// [`TaskStatus::Interrupted`] instead of `Cancelled`, and a later host may resume it.
    async fn request_interrupt(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        task_id: &str,
    ) -> CancelOutcome {
        match self.get_task(ctx, session_id, task_id).await {
            None => CancelOutcome::NotFound,
            Some(task) if task.get_task_status().is_terminal() => {
                CancelOutcome::AlreadyTerminal(task.get_task_status())
            }
            Some(task) => {
                task.mark_resumable();
                task.cancel();
                if task.is_execution_finished() {
                    CancelOutcome::Terminated
                } else {
                    CancelOutcome::Requested
                }
            }
        }
    }

    /// Interrupts every live task of `session_id`, keeping each one resumable.
    ///
    /// A cancelled conversation used to take its children down with it irreversibly: the next
    /// process found only `Cancelled` records and had to start the work over.
    async fn interrupt_session_tasks(&self, ctx: &RuntimeContext, session_id: &str) -> usize {
        let mut signalled = 0;
        for task in self.list_tasks(ctx, session_id, None).await {
            if task.get_task_status().is_terminal() {
                continue;
            }
            if self
                .request_interrupt(ctx, session_id, task.task_id())
                .await
                .accepted()
            {
                signalled += 1;
            }
        }
        signalled
    }

    // ---------------------------------------------------------------------
    // Phase B-3 — push delivery API. Defaults preserve pull-only semantics for
    // in-memory repositories.
    // ---------------------------------------------------------------------
    /// Returns terminal-state tasks whose completions have not yet been pushed back.
    async fn find_pending_deliveries(
        &self,
        ctx: &RuntimeContext,
        _session_id: &str,
    ) -> Vec<TaskDelivery> {
        let _ = ctx;
        Vec::new()
    }

    /// Stamps the given task as delivered so it does not get pushed again.
    async fn mark_delivered(&self, ctx: &RuntimeContext, session_id: &str, task_id: &str) {
        let _ = (ctx, session_id, task_id);
    }

    /// Whether the given task has already been delivered to the parent agent.
    async fn is_delivered(&self, ctx: &RuntimeContext, session_id: &str, task_id: &str) -> bool {
        let _ = (ctx, session_id, task_id);
        false
    }

    /// Lists the session tasks together with their delivery state in one pass.
    ///
    /// The summary builder needs both, and asking [`Self::is_delivered`] once per task makes a
    /// store that re-reads its record file answer with N+1 full reads before every model step
    /// (Java #4463). A persistent repository overrides this to answer from a single read; the
    /// default keeps the per-task behaviour so in-memory repositories stay compatible.
    async fn list_tasks_with_delivery(
        &self,
        ctx: &RuntimeContext,
        session_id: &str,
        filter: Option<TaskStatus>,
    ) -> Vec<(Arc<BackgroundTask>, bool)> {
        let mut out = Vec::new();
        for task in self.list_tasks(ctx, session_id, filter).await {
            let delivered = self.is_delivered(ctx, session_id, task.task_id()).await;
            out.push((task, delivered));
        }
        out
    }

    // ---------------------------------------------------------------------
    // Lifecycle. Persistent repositories override both; the defaults preserve the
    // behaviour of in-memory repositories that have nothing to release.
    // ---------------------------------------------------------------------

    /// Registers a callback invoked when any task reaches a terminal state (COMPLETED or
    /// FAILED). Only one callback is supported; a second call replaces the previous one.
    ///
    /// Synchronous like Java's `setCompletionCallback`: `HarnessAgent::build` wires it while
    /// assembling the agent, which is not an async context.
    fn set_completion_callback(&self, _callback: TaskCompletionCallback) {}

    /// Releases background maintenance resources (heartbeat / orphan sweeper).
    async fn shutdown(&self) {}

    /// Persists live in-memory task handles before the process goes away.
    ///
    /// A background task runs in this process even when its record write failed; flushing it at
    /// shutdown is the last chance to keep its result discoverable after a restart. The default
    /// is a no-op for repositories without a local overlay.
    async fn flush_live(&self) {}
}
