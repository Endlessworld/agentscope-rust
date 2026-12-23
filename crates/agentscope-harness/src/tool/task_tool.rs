//! Background task lifecycle tools, mirroring `TaskTool`: `task_output`,
//! `task_cancel` and `task_list`. All operations are scoped to the parent session
//! id carried in `ToolExecutionContext.runtime` under the `"sessionId"` key.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result;
use agentscope_core::message::{JsonMap, ToolErrorKind, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext, Toolkit};
use async_trait::async_trait;

use crate::agent::subagent::task::{
    task_session_key_from_runtime, BackgroundTask, CancelOutcome, TaskLiveness, TaskRepository,
    TaskStatus,
};

/// Reply status for "the task is terminal already; nothing changed".
const STATUS_UNCHANGED: &str = "unchanged";
/// Reply status for "the run stopped / will report nothing".
const STATUS_CANCELLED: &str = "cancelled";
/// Reply status for "cancellation was delivered; the run may still be unwinding".
const STATUS_CANCEL_REQUESTED: &str = "cancel_requested";

/// Shared core for the three task tools.
pub struct TaskTool {
    repo: Arc<dyn TaskRepository>,
    /// Consecutive `block=false` status checks per session/task.
    ///
    /// The model used to re-poll a Running task every ten seconds for half an hour, producing no
    /// user-visible output while a real prompt waited behind the turn. The provider reminder
    /// ("do not poll") was advisory; this makes the tool itself stop answering the same status.
    polls: Mutex<HashMap<String, StatusPoll>>,
}

#[derive(Clone)]
struct StatusPoll {
    status: String,
    count: u32,
    at: Instant,
}

/// How many identical non-terminal status reads are answered before the tool refuses to poll.
const MAX_RUNNING_STATUS_POLLS: u32 = 3;
/// Polls older than this start the count again (a new turn may legitimately check once).
const STATUS_POLL_WINDOW: Duration = Duration::from_secs(90);

fn poll_key(session: &str, task_id: &str) -> String {
    format!("{session}\u{0}{task_id}")
}

/// Records one non-terminal status read, returning whether it must be refused.
fn note_status_poll(
    polls: &Mutex<HashMap<String, StatusPoll>>,
    session: &str,
    task_id: &str,
    status: &str,
) -> bool {
    let mut polls = polls
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    let entry = polls
        .entry(poll_key(session, task_id))
        .or_insert_with(|| StatusPoll {
            status: status.to_string(),
            count: 0,
            at: now,
        });
    if entry.status != status || now.duration_since(entry.at) > STATUS_POLL_WINDOW {
        entry.status = status.to_string();
        entry.count = 0;
    }
    entry.at = now;
    entry.count += 1;
    entry.count > MAX_RUNNING_STATUS_POLLS
}

impl TaskTool {
    pub fn new(repo: Arc<dyn TaskRepository>) -> Arc<Self> {
        Arc::new(Self {
            repo,
            polls: Mutex::new(HashMap::new()),
        })
    }

    /// Returns true when this status check must be refused: the same task has already reported
    /// the same non-terminal status [`MAX_RUNNING_STATUS_POLLS`] times inside the window.
    fn note_status_poll(&self, session: &str, task_id: &str, status: &str) -> bool {
        note_status_poll(&self.polls, session, task_id, status)
    }

    fn reset_status_poll(&self, session: &str, task_id: &str) {
        self.polls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&poll_key(session, task_id));
    }
    pub fn output_tool(self: &Arc<Self>) -> Arc<TaskOutputTool> {
        Arc::new(TaskOutputTool { tool: self.clone() })
    }
    pub fn cancel_tool(self: &Arc<Self>) -> Arc<TaskCancelTool> {
        Arc::new(TaskCancelTool { tool: self.clone() })
    }
    pub fn list_tool(self: &Arc<Self>) -> Arc<TaskListTool> {
        Arc::new(TaskListTool { tool: self.clone() })
    }

    pub fn register_all(self: &Arc<Self>, toolkit: &Toolkit) {
        toolkit.register_tool(self.output_tool());
        toolkit.register_tool(self.cancel_tool());
        toolkit.register_tool(self.list_tool());
    }
}

/// Reads the parent session id out of the tool execution context.
fn session_from_ctx(ctx: &ToolExecutionContext) -> String {
    task_session_key_from_runtime(&ctx.runtime)
}

fn runtime_for(session: &str) -> RuntimeContext {
    RuntimeContext::default().with_session_id(session)
}

fn required_str(args: &JsonMap, key: &str) -> Result<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| agentscope_core::Error::Tool(format!("Missing string argument: {key}")))
}

fn format_iso(millis: u64) -> String {
    let secs = (millis / 1000) as i64;
    let nsecs = ((millis % 1000) * 1_000_000) as u32;
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, nsecs);
    dt.map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_task_detail(task: &BackgroundTask) -> String {
    let mut sb = String::new();
    sb.push_str(&format!("task_id: {}\n", task.task_id()));
    if !task.agent_id().is_empty() {
        sb.push_str(&format!("agent_id: {}\n", task.agent_id()));
    }
    sb.push_str(&format!("status: {}\n", task.get_status_string()));
    sb.push_str(&format!("created_at: {}\n", format_iso(task.created_at())));
    if let Some(r) = task.get_result() {
        sb.push_str(&format!("\nResult:\n{r}"));
    } else if let Some(e) = task.get_error() {
        sb.push_str(&format!("\nError:\n{e}"));
    } else if !task.is_completed() {
        sb.push_str("\nTask still running...");
    } else {
        sb.push_str("\nTask completed with no result.");
    }
    sb
}

pub struct TaskOutputTool {
    tool: Arc<TaskTool>,
}

#[async_trait]
impl Tool for TaskOutputTool {
    fn name(&self) -> &str {
        "task_output"
    }

    /// `block=true` waits (up to 600s) for a background task to settle; the
    /// shared 300s tool timeout must not cut that wait short.
    fn is_long_running(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        "Retrieve the output of a background subagent task by task_id. Use block=true (the \
         default) to wait for it. block=false is for a single status check, not for polling a \
         running task: wait for the completion <system-reminder> instead."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "The task_id returned by agent_spawn or agent_send" },
                "block": { "type": "boolean", "description": "Whether to wait for completion (default: true)", "default": true },
                "timeout": { "type": "integer", "description": "Max wait in ms (default 30000, max 600000)", "default": 30000 }
            },
            "required": ["task_id"]
        })
    }
    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let task_id = match required_str(&args, "task_id") {
            Ok(t) => t,
            Err(_) => return Ok(ToolResultBlock::error("task_id is required")),
        };
        let session = session_from_ctx(&ctx);
        let rc = runtime_for(&session);
        let Some(bg) = self.tool.repo.get_task(&rc, &session, &task_id).await else {
            return Ok(ToolResultBlock::error(format!(
                "No background task found with ID: {task_id}. task_output only tracks subagent \
                 tasks (task_ids returned by agent_spawn / agent_send). If this id came from a \
                 'running in background (id=...)' notice, it is an offloaded tool call whose \
                 result is delivered automatically as a notification when it completes; task \
                 tools cannot look it up. A subagent task spawned in an earlier process may \
                 also be missing if its persisted record was lost; task_list() shows what is \
                 still known."
            )));
        };
        bg.update_last_checked_at();
        let should_block = args.get("block").and_then(|v| v.as_bool()).unwrap_or(true);
        let timeout = args
            .get("timeout")
            .and_then(|v| v.as_u64())
            .map(|t| t.min(600_000))
            .unwrap_or(30_000);
        if should_block {
            self.tool.reset_status_poll(&session, &task_id);
        } else if !bg.is_completed() {
            let status = bg.get_status_string();
            if self.tool.note_status_poll(&session, &task_id, &status) {
                return Ok(ToolResultBlock::error(format!(
                    "task '{task_id}' is still {status}; repeated status polling is \
                     disabled. Wait for the completion <system-reminder>, or call task_output \
                     with block=true (timeout up to 600000 ms)."
                )));
            }
        }
        if should_block && !bg.is_completed() {
            let st = bg.get_task_status();
            if st == TaskStatus::Pending || st == TaskStatus::Running {
                // Waiting only makes sense while some process can still finish the task. A record
                // whose owner died would otherwise park this call for the whole timeout and then
                // report a status the caller cannot act on.
                let liveness = self
                    .tool
                    .repo
                    .non_terminal_liveness(&rc, &session, &task_id)
                    .await;
                if liveness == TaskLiveness::Stranded {
                    return Ok(ToolResultBlock::text(format!(
                        "{}\n\nNo process is running this task any more: its owner exited \
                         without finishing it. Use agent_send with the agent_key to resume the \
                         subagent from its recorded context.",
                        format_task_detail(&bg)
                    )));
                }
                // `wait_for_completion` parks the calling thread on a condvar; run it on the
                // blocking pool so this async tool does not starve a runtime worker (and, on a
                // current-thread runtime, does not deadlock against the task it is waiting for).
                let waiter = Arc::clone(&bg);
                let _ =
                    tokio::task::spawn_blocking(move || waiter.wait_for_completion(timeout)).await;
            }
        }
        if bg.is_completed() {
            self.tool.reset_status_poll(&session, &task_id);
        }
        if bg.is_completed() && bg.get_task_status().is_terminal() {
            self.tool.repo.mark_delivered(&rc, &session, &task_id).await;
        }
        Ok(ToolResultBlock::text(format_task_detail(&bg)))
    }
}

pub struct TaskCancelTool {
    tool: Arc<TaskTool>,
}

#[async_trait]
impl Tool for TaskCancelTool {
    fn name(&self) -> &str {
        "task_cancel"
    }
    fn description(&self) -> &str {
        "Cancel a running background task. No effect on already-completed tasks."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "task_id": { "type": "string", "description": "The task_id to cancel" } },
            "required": ["task_id"]
        })
    }
    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let task_id = match required_str(&args, "task_id") {
            Ok(t) => t,
            Err(_) => return Ok(ToolResultBlock::error("task_id is required")),
        };
        let session = session_from_ctx(&ctx);
        let rc = runtime_for(&session);
        // `request_cancel` reports what actually happened. The tool used to answer
        // "Cancellation requested successfully" unconditionally: a missing task, an already
        // finished one and a refused remote cancel all read as success.
        let outcome = self.tool.repo.request_cancel(&rc, &session, &task_id).await;
        let (status, note) = match &outcome {
            CancelOutcome::NotFound => {
                return Ok(ToolResultBlock::error(format!(
                    "No background task found with ID: {task_id}. task_cancel only tracks \
                     subagent tasks; an offloaded tool call ('running in background (id=...)' \
                     notice) is not a task and cannot be cancelled here. A subagent task record \
                     may also have been lost after a restart; nothing is left to cancel."
                )))
            }
            CancelOutcome::AlreadyTerminal(status) => (
                STATUS_UNCHANGED,
                format!(
                    "Task is already in a terminal state ({}), so nothing was cancelled.",
                    status.as_str().to_lowercase()
                ),
            ),
            CancelOutcome::Terminated => (
                STATUS_CANCELLED,
                "The task stopped; no result will be reported.".to_string(),
            ),
            CancelOutcome::Requested => (
                STATUS_CANCEL_REQUESTED,
                "Cancellation was delivered. Local blocking work cannot be aborted, so the \
                 execution may still be unwinding."
                    .to_string(),
            ),
            CancelOutcome::Failed(error) => {
                return Ok(ToolResultBlock::error(format!(
                    "task '{task_id}' could not be cancelled: {error}. It may still be \
                     running remotely."
                )))
            }
        };
        Ok(ToolResultBlock::text(format!(
            "task_id: {task_id}\nstatus: {status}\n{note}"
        )))
    }
}

pub struct TaskListTool {
    tool: Arc<TaskTool>,
}

#[async_trait]
impl Tool for TaskListTool {
    fn name(&self) -> &str {
        "task_list"
    }
    fn description(&self) -> &str {
        "List background tasks and their current statuses for this session, optionally filtered by status. Use this to recover task IDs after compaction."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "status_filter": { "type": "string", "description": "Filter by status: running, completed, failed, cancelled, or pending if the repository exposes it. Use all or omit for all tasks.", "default": null }
            },
            "required": []
        })
    }
    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let filter = args.get("status_filter").and_then(|v| v.as_str());
        let filter = match TaskStatus::parse_filter(filter) {
            Ok(filter) => filter,
            Err(message) => {
                return Ok(
                    ToolResultBlock::error(format!("status: invalid_request\n{message}"))
                        .with_error_kind(ToolErrorKind::InvalidArgument, Some("status_filter")),
                )
            }
        };
        let session = session_from_ctx(&ctx);
        let rc = runtime_for(&session);
        let tasks = self.tool.repo.list_tasks(&rc, &session, filter).await;
        if tasks.is_empty() {
            let filter_desc = filter
                .map(|f| format!(" with status '{}'", f.as_str().to_lowercase()))
                .unwrap_or_default();
            return Ok(ToolResultBlock::text(format!(
                "No background tasks tracked{filter_desc}. A task spawned in an earlier process \
                 may be missing if its record could not be persisted; agent_list shows subagents \
                 that are currently live."
            )));
        }
        let mut sb = format!("{} tracked task(s):\n", tasks.len());
        for t in &tasks {
            sb.push_str(&format!("- task_id: {}", t.task_id()));
            if !t.agent_id().is_empty() {
                sb.push_str(&format!("  agent: {}", t.agent_id()));
            }
            sb.push_str(&format!(
                "  status: {}",
                t.get_task_status().as_str().to_lowercase()
            ));
            sb.push_str(&format!("  created: {}\n", format_iso(t.created_at())));
        }
        Ok(ToolResultBlock::text(sb.trim().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::subagent::task::TaskRunSpec;

    struct NoTasksRepository;

    #[async_trait]
    impl TaskRepository for NoTasksRepository {
        async fn get_task(
            &self,
            _ctx: &RuntimeContext,
            _session_id: &str,
            _task_id: &str,
        ) -> Option<Arc<BackgroundTask>> {
            None
        }

        async fn put_task(
            &self,
            _ctx: &RuntimeContext,
            _task_id: &str,
            _sub_agent_id: &str,
            _session_id: &str,
            _spec: TaskRunSpec,
        ) -> Arc<BackgroundTask> {
            unreachable!("task_list never writes tasks")
        }

        async fn remove_task(&self, _ctx: &RuntimeContext, _session_id: &str, _task_id: &str) {}

        fn clear(&self) {}

        async fn list_tasks(
            &self,
            _ctx: &RuntimeContext,
            _session_id: &str,
            _filter: Option<TaskStatus>,
        ) -> Vec<Arc<BackgroundTask>> {
            Vec::new()
        }
    }

    #[test]
    fn repeated_running_polls_are_refused_after_the_limit() {
        let polls = Mutex::new(HashMap::new());
        assert!(!note_status_poll(&polls, "s", "t", "Running"));
        assert!(!note_status_poll(&polls, "s", "t", "Running"));
        assert!(!note_status_poll(&polls, "s", "t", "Running"));
        assert!(
            note_status_poll(&polls, "s", "t", "Running"),
            "the fourth identical status read must be refused"
        );
        // A different task, a different status, or a reset starts a fresh budget.
        assert!(!note_status_poll(&polls, "s", "other", "Running"));
        assert!(!note_status_poll(&polls, "s", "t", "Pending"));
        polls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        assert!(!note_status_poll(&polls, "s", "t", "Running"));
    }

    #[tokio::test]
    async fn task_list_rejects_an_unknown_status_filter() {
        let tool = TaskTool::new(Arc::new(NoTasksRepository)).list_tool();
        let mut args = JsonMap::new();
        args.insert(
            "status_filter".to_string(),
            serde_json::Value::String("runing".to_string()),
        );
        let result = tool
            .call(args, ToolExecutionContext::default())
            .await
            .expect("an invalid filter is a tool error, not a call failure");
        let text = result.text_content();
        assert!(
            text.contains("status: invalid_request"),
            "unexpected error text: {text}"
        );
        assert!(
            text.contains("Unknown task status filter: runing"),
            "unexpected error text: {text}"
        );
        assert_eq!(
            result
                .metadata
                .get(agentscope_core::message::ToolErrorMetadata::ERROR_KIND)
                .and_then(|v| v.as_str()),
            Some("invalid_argument"),
            "the invalid filter must carry a machine-readable error kind"
        );
    }

    #[tokio::test]
    async fn task_list_accepts_case_insensitive_and_all_filters() {
        let tool = TaskTool::new(Arc::new(NoTasksRepository)).list_tool();
        for value in [" RUNNING ", "all", "ALL"] {
            let mut args = JsonMap::new();
            args.insert(
                "status_filter".to_string(),
                serde_json::Value::String(value.to_string()),
            );
            let result = tool
                .call(args, ToolExecutionContext::default())
                .await
                .expect("known filters must not fail");
            assert!(
                result
                    .text_content()
                    .contains("No background tasks tracked"),
                "filter {value:?} must be accepted: {}",
                result.text_content()
            );
        }
    }
}
