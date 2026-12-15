//! Bridge components connecting subagent task lifecycle to the gateway.
//!
//! - `DefaultSubagentMaterializer`: rebuilds a `GatewayAgent` from a `SubagentRecord`
//!   using the `DefaultAgentManager` factory registry (same-node recovery).
//! - `TaskCompletionBridge`: hooks `WorkspaceTaskRepository` completion callbacks to
//!   enqueue wakeup messages via `MessageBus`, triggering the gateway to re-run idle
//!   sessions and surface delivered task results through the `SubagentsMiddleware`.

use std::sync::Arc;

use agentscope_core::error::Result;
use agentscope_core::message::Msg;
use async_trait::async_trait;

use crate::agent::bus::MessageBus;
use crate::agent::subagent::DefaultAgentManager;

use super::harness_gateway::{GatewayAgent, GatewayTurnContext, SubagentMaterializer};
use crate::agent::subagent::task::{
    TaskCompletion, TaskCompletionCallback, TaskStatus, WorkspaceTaskRepository,
};

// ---------------------------------------------------------------------------
// DefaultSubagentMaterializer
// ---------------------------------------------------------------------------

/// A `SubagentMaterializer` that uses the `DefaultAgentManager` factory registry
/// to rebuild a live `GatewayAgent` from a persisted `SubagentRecord`.
///
/// This is the "same-node recovery" path: when a subagent session is not in the
/// live `exposed_sessions` cache (e.g. after gateway restart), this materializer
/// creates a fresh agent instance from the registered factory.
pub struct DefaultSubagentMaterializer {
    agent_manager: Arc<DefaultAgentManager>,
}

impl DefaultSubagentMaterializer {
    pub fn new(agent_manager: Arc<DefaultAgentManager>) -> Self {
        Self { agent_manager }
    }
}

#[async_trait]
impl SubagentMaterializer for DefaultSubagentMaterializer {
    async fn materialize(
        &self,
        agent_id: &str,
        _session_id: &str,
        rc: &agentscope_core::agent::RuntimeContext,
    ) -> Option<Arc<dyn GatewayAgent>> {
        let factory = self.agent_manager.get_factory(agent_id)?;
        let callable = factory.create(rc);
        Some(Arc::new(CallableAgentBridge(callable)) as Arc<dyn GatewayAgent>)
    }
}

/// Wraps a `CallableAgent` (from `SubagentFactory`) as a `GatewayAgent` (for
/// `HarnessGateway`). The `GatewayTurnContext` carries the caller's cancellation
/// signal, which is forwarded to the agent so a turn can actually be stopped.
pub struct CallableAgentBridge(Arc<dyn agentscope_core::agent::CallableAgent>);

impl CallableAgentBridge {
    /// Wraps `callable` so the gateway can drive it.
    pub fn new(callable: Arc<dyn agentscope_core::agent::CallableAgent>) -> Self {
        Self(callable)
    }
}

#[async_trait]
impl GatewayAgent for CallableAgentBridge {
    async fn call(&self, messages: Vec<Msg>, ctx: &GatewayTurnContext) -> Result<Msg> {
        match &ctx.cancel {
            Some(signal) => self.0.call_with_cancel(messages, signal.clone()).await,
            None => self.0.call(messages).await,
        }
    }
}

// ---------------------------------------------------------------------------
// TaskCompletionBridge
// ---------------------------------------------------------------------------

/// Bridges task completion events to the gateway wakeup mechanism.
///
/// When a `WorkspaceTaskRepository` task reaches a terminal state (COMPLETED or
/// FAILED), the callback fires and enqueues a wakeup message into the
/// `MessageBus`. The `WakeupDispatcher` then triggers a `run_wakeup` on the
/// gateway, which causes the `SubagentsMiddleware` to surface the delivered
/// task results via `<system-reminder>` blocks.
pub struct TaskCompletionBridge {
    message_bus: Arc<dyn MessageBus>,
}

impl TaskCompletionBridge {
    pub fn new(message_bus: Arc<dyn MessageBus>) -> Self {
        Self { message_bus }
    }

    /// Creates a `TaskCompletionCallback` that pushes a `<system-reminder>` hint into the
    /// session inbox and enqueues a wakeup, mirroring Java
    /// `HarnessAgent#wireTaskRepositoryMessageBus`.
    ///
    /// The inbox hint is what makes the result survive a process restart (the queue lives on
    /// the filesystem); the wakeup is what re-runs an idle session right away.
    pub fn callback(&self) -> TaskCompletionCallback {
        let bus = Arc::clone(&self.message_bus);
        Arc::new(move |done: TaskCompletion| {
            let TaskCompletion {
                task_id,
                sub_agent_id,
                session_id,
                status,
                result,
                error: _,
                wake,
            } = done;
            let bus = bus.clone();
            tokio::spawn(async move {
                // A pointer, not the payload: `SubagentsMiddleware` already delivers the
                // full result on the next reasoning step (and stamps `delivered_at` there).
                // Carrying the body here as well made the model read the same long result
                // twice in one request. The hint itself is still what survives a process
                // restart — the queue lives on the filesystem.
                //
                // The settled status decides the wording (#4102): a failed or cancelled run
                // must not be announced as "has completed", and the raw error text never
                // enters the conversation (it stays in the task record for `task_output`).
                let hint = match status {
                    TaskStatus::Completed => format!(
                        "<system-reminder>Background subagent task '{task_id}' has completed. \
                         Its result is delivered on the next step; call \
                         task_output(task_id='{task_id}') only if you need it now.\
                         </system-reminder>"
                    ),
                    TaskStatus::Failed => format!(
                        "<system-reminder>Background subagent task '{task_id}' (agent={sub_agent_id}) \
                         FAILED and produced no result. Error category: execution failure. This is an \
                         execution failure, not a business conclusion; error details are omitted from \
                         notifications because they may contain sensitive data. Use \
                         task_output(task_id='{task_id}', block=false) or task_list() to retrieve the \
                         full task record and error details.\
                         </system-reminder>"
                    ),
                    TaskStatus::Cancelled => format!(
                        "<system-reminder>Background subagent task '{task_id}' (agent={sub_agent_id}) \
                         was CANCELLED and produced no result. Use \
                         task_output(task_id='{task_id}', block=false) or task_list() if you need the \
                         task record.\
                         </system-reminder>"
                    ),
                    other => format!(
                        "<system-reminder>Background subagent task '{task_id}' (agent={sub_agent_id}) \
                         finished in non-terminal state {} — its terminal state could not be \
                         persisted, so task queries may still report it as running. Do not start it \
                         again.\n\nResult:\n\n{}\n\n</system-reminder>",
                        other.as_str(),
                        result.as_deref().unwrap_or("(no output)")
                    ),
                };
                let payload = serde_json::json!({
                    "type": "hint",
                    "id": new_hex(),
                    "hint": hint,
                    "source": "subagent_task",
                    // The task id lets the inbox acknowledge the matching ledger entry once the
                    // hint is in the context (#4530).
                    "taskId": task_id,
                    // The full result is delivered by `SubagentsMiddleware` on the next
                    // reasoning step and the undelivered task record is what survives a
                    // restart. Persisting this pointer in the conversation made every
                    // completed task leave a forever-replayed "delivered next step" note
                    // in the context, so it is a one-shot notification.
                    "persist": false,
                });
                if let Err(e) = bus.inbox_push(&session_id, payload).await {
                    tracing::warn!(task = %task_id, %e, "task completion hint was not pushed");
                }
                // The ledger entry is what makes "not yet confirmed" durable: the hint above
                // is one-shot, this survives until the parent records the result (#4530).
                if let Err(e) = bus
                    .push_background_completion(
                        &session_id,
                        serde_json::json!({
                            "taskId": task_id,
                            "subAgentId": sub_agent_id,
                            "hasResult": result.is_some(),
                            "wake": wake,
                        }),
                    )
                    .await
                {
                    tracing::warn!(task = %task_id, %e, "task completion was not recorded");
                }
                // #4530: a run that asked not to wake still delivers its result; it only
                // avoids starting a turn. `None` keeps the previous always-wake behaviour.
                if wake.unwrap_or(true) {
                    // Enqueue wakeup with session_id so the dispatcher can route to the
                    // correct session. The agent_id is empty (main agent handles delivery).
                    let anonymous = "";
                    if let Err(e) = bus.enqueue_wakeup(anonymous, &session_id, anonymous).await {
                        tracing::warn!(task = %task_id, %e, "task completion wakeup was not enqueued");
                    }
                }
            });
        })
    }
}

/// Generates a UUID without dashes, matching the Java side.
fn new_hex() -> String {
    uuid::Uuid::new_v4().to_string().replace('-', "")
}

/// Wires the `TaskCompletionBridge` into a `WorkspaceTaskRepository` and
/// `MessageBus` pair. Call this during gateway bootstrap to connect task
/// completions to the wakeup dispatch loop.
pub async fn wire_task_completion(
    repo: &WorkspaceTaskRepository,
    message_bus: Arc<dyn MessageBus>,
) {
    let bridge = TaskCompletionBridge::new(message_bus);
    repo.set_completion_callback(bridge.callback());
}

/// Convenience: creates a `TaskCompletionBridge` and returns the callback for
/// use with any `TaskRepository` that supports `set_completion_callback`.
pub fn create_completion_callback(message_bus: Arc<dyn MessageBus>) -> TaskCompletionCallback {
    TaskCompletionBridge::new(message_bus).callback()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::bus::WorkspaceMessageBus;
    use crate::agent::subagent::{SubagentDeclaration, SubagentEntry, SubagentFactory};
    use crate::filesystem::{Filesystem, LocalFilesystem};
    use agentscope_core::agent::{Agent, CallableAgent};
    use agentscope_core::formatter::JsonSchema;
    use agentscope_core::state::AgentState;
    use agentscope_core::tool::Toolkit;

    struct DummyAgent {
        id: String,
        toolkit: Toolkit,
    }

    #[async_trait]
    impl CallableAgent for DummyAgent {
        async fn call(&self, _messages: Vec<Msg>) -> Result<Msg> {
            Ok(Msg::assistant(format!("dummy reply from {}", self.id)))
        }
        async fn call_with_schema(&self, _messages: Vec<Msg>, _schema: JsonSchema) -> Result<Msg> {
            Ok(Msg::assistant("{}"))
        }
    }

    impl Agent for DummyAgent {
        fn agent_id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.id
        }
        fn description(&self) -> &str {
            "dummy subagent"
        }
        fn interrupt(&self) {}
        fn agent_state(&self) -> AgentState {
            AgentState::default()
        }
        fn toolkit(&self) -> &Toolkit {
            &self.toolkit
        }
    }

    struct DummyFactory;
    impl SubagentFactory for DummyFactory {
        fn create(
            &self,
            _parent_rc: &agentscope_core::agent::RuntimeContext,
        ) -> Arc<dyn agentscope_core::agent::CallableAgent> {
            Arc::new(DummyAgent {
                id: "coder".to_string(),
                toolkit: Toolkit::default(),
            })
        }
    }

    use super::super::subagent::SubagentRecord;

    #[tokio::test]
    async fn materializer_creates_agent_from_factory() {
        let entries = vec![SubagentEntry::new(
            "coder",
            "A coding agent",
            Arc::new(DummyFactory) as Arc<dyn SubagentFactory>,
        )
        .with_declaration(SubagentDeclaration::new(
            "coder",
            "A coding agent",
            "Do coding",
        ))];
        let manager = Arc::new(DefaultAgentManager::new(&entries));
        let mat = DefaultSubagentMaterializer::new(manager);

        let record = SubagentRecord::new("sub-1", "coder", "sess-1", None, None, None);
        let agent = mat
            .materialize(
                &record.agent_id,
                &record.session_id,
                &agentscope_core::agent::RuntimeContext::default(),
            )
            .await;
        assert!(agent.is_some());

        let agent = agent.unwrap();
        let reply = agent
            .call(
                vec![Msg::user("hello")],
                &GatewayTurnContext {
                    session_id: "sess-1".into(),
                    gate_key: "k".into(),
                    msg_context: super::super::msg_context::MsgContext::default_context(),
                    user_id: None,
                    outbound: None,
                    cancel: None,
                },
            )
            .await
            .unwrap();
        assert!(reply.text_content().contains("dummy reply from coder"));
    }

    #[tokio::test]
    async fn materializer_returns_none_for_unknown_agent() {
        let manager = Arc::new(DefaultAgentManager::new(&[]));
        let mat = DefaultSubagentMaterializer::new(manager);
        assert!(mat
            .materialize(
                "nonexistent",
                "sess-1",
                &agentscope_core::agent::RuntimeContext::default()
            )
            .await
            .is_none());
    }

    #[tokio::test]
    async fn task_completion_bridge_enqueues_wakeup() {
        let dir = std::env::temp_dir().join(format!("task_bridge_test_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
        let bus: Arc<dyn MessageBus> = Arc::new(WorkspaceMessageBus::new(fs.clone(), "/bus"));

        let bridge = TaskCompletionBridge::new(bus.clone());
        let cb = bridge.callback();
        cb(TaskCompletion {
            task_id: "task-42".to_string(),
            sub_agent_id: "sub-1".to_string(),
            session_id: "sess-99".to_string(),
            status: TaskStatus::Completed,
            result: Some("result text".to_string()),
            error: None,
            wake: None,
        });

        // Give the spawned task time to complete
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Verify the callback ran without panicking. In WorkspaceMessageBus Mode D,
        // publish() is a no-op (subscribe is polling-based), so we cannot directly
        // observe the signal on the channel. Instead, use queue_drain to check the
        // wakeup was enqueued into the filesystem-backed queue.
        let entries = bus
            .queue_drain(crate::agent::bus::WAKEUPS_KEY, 10)
            .await
            .unwrap();
        assert!(
            !entries.is_empty(),
            "Expected at least one wakeup entry in the queue"
        );
        // Verify the payload structure
        let payload = &entries[0].payload;
        assert_eq!(payload["sessionId"].as_str(), Some("sess-99"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn the_hint_points_at_the_result_instead_of_copying_it() {
        let dir = std::env::temp_dir().join(format!(
            "task_bridge_hint_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
        let bus: Arc<dyn MessageBus> = Arc::new(WorkspaceMessageBus::new(fs.clone(), "/bus"));

        let cb = TaskCompletionBridge::new(bus.clone()).callback();
        cb(TaskCompletion {
            task_id: "task-42".to_string(),
            sub_agent_id: "sub-1".to_string(),
            session_id: "sess-99".to_string(),
            status: TaskStatus::Completed,
            result: Some("result text".to_string()),
            error: None,
            wake: None,
        });
        cb(TaskCompletion {
            task_id: "task-43".to_string(),
            sub_agent_id: "sub-1".to_string(),
            session_id: "sess-99".to_string(),
            status: TaskStatus::Failed,
            result: None,
            error: Some("secret-token=/var/run/credentials".to_string()),
            wake: None,
        });
        cb(TaskCompletion {
            task_id: "task-44".to_string(),
            sub_agent_id: "sub-2".to_string(),
            session_id: "sess-99".to_string(),
            status: TaskStatus::Cancelled,
            result: Some("[cancelled] the subagent task was cancelled".to_string()),
            error: None,
            wake: None,
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let entries = bus.inbox_drain("sess-99", 10).await.unwrap();
        assert_eq!(entries.len(), 3, "one hint per completion");

        let completed = entries[0].payload["hint"].as_str().unwrap();
        assert!(completed.contains("task-42"));
        assert!(completed.contains("task_output"));
        assert!(
            !completed.contains("result text"),
            "the hint must not duplicate the result body: {completed}"
        );
        assert_eq!(
            entries[0].payload["persist"],
            serde_json::json!(false),
            "the completion pointer must not be replayed from the context"
        );

        let failed = entries[1].payload["hint"].as_str().unwrap();
        assert!(failed.contains("task-43"));
        assert!(failed.contains("FAILED"));
        assert!(failed.contains("execution failure"));
        assert!(
            !failed.contains("has completed"),
            "a failed task must not be announced as completed: {failed}"
        );
        assert!(
            !failed.contains("secret-token"),
            "automatic notifications must not embed the raw error text: {failed}"
        );

        let cancelled = entries[2].payload["hint"].as_str().unwrap();
        assert!(cancelled.contains("task-44"));
        assert!(cancelled.contains("CANCELLED"));
        assert!(
            !cancelled.contains("has completed"),
            "a cancelled task must not be announced as completed: {cancelled}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
