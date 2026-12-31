//! `HarnessAgentRunner` - runs each A2A request on a fresh `HarnessAgent` (Java
//! `HarnessAgentRunner`, #5129).
//!
//! The runner advertises caller-supplied card metadata, builds one agent per task from a
//! closure (Rust's `HarnessAgentBuilder::build(self)` consumes the builder, so the Java
//! reusable builder becomes a factory closure), applies the resolved user/session identity to
//! the agent state, tracks the running task by task id for `stop`, and shuts the per-task
//! agent down when the run finishes, fails or is abandoned.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use agentscope_core::event::AgentEvent;
use agentscope_core::message::Msg;
use agentscope_core::StreamOptions;
use agentscope_extensions_a2a_client::error::A2aError;
use agentscope_harness::agent::HarnessAgent;
use futures::stream::BoxStream;
use futures::StreamExt;

use crate::{AgentRequestOptions, AgentRunner};

/// Builds one fresh [`HarnessAgent`] per A2A task.
///
/// The closure stands in for Java's reusable `HarnessAgent.Builder`; callers rebuild or
/// clone their inputs inside it.
pub struct HarnessAgentRunner {
    name: String,
    description: String,
    build: Arc<dyn Fn() -> Result<HarnessAgent, A2aError> + Send + Sync>,
    running: Arc<Mutex<HashMap<String, RunningTask>>>,
}

impl fmt::Debug for HarnessAgentRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let running = self.running.lock().map(|map| map.len()).unwrap_or(0);
        f.debug_struct("HarnessAgentRunner")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("running", &running)
            .finish()
    }
}

/// One running task: the fresh agent plus the session scope `stop` interrupts.
struct RunningTask {
    agent: Arc<HarnessAgent>,
    session_id: Option<String>,
}

/// Removes the task entry on every exit path and shuts the per-task agent down.
///
/// The shutdown is scheduled on the current Tokio runtime (a `Drop` cannot await); dropping
/// the stream, a stream error and normal completion all reach this guard.
struct TaskGuard {
    running: Arc<Mutex<HashMap<String, RunningTask>>>,
    task_id: String,
    agent: Arc<HarnessAgent>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.running.lock() {
            let owns_entry = map
                .get(&self.task_id)
                .is_some_and(|current| Arc::ptr_eq(&current.agent, &self.agent));
            if owns_entry {
                map.remove(&self.task_id);
            }
        }
        let agent = Arc::clone(&self.agent);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = agent.shutdown().await;
            });
        }
    }
}

impl HarnessAgentRunner {
    /// Creates a runner from the card metadata and a per-task agent factory.
    pub fn new<B>(name: impl Into<String>, description: impl Into<String>, build: B) -> Self
    where
        B: Fn() -> Result<HarnessAgent, A2aError> + Send + Sync + 'static,
    {
        Self {
            name: name.into(),
            description: description.into(),
            build: Arc::new(build),
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The task ids that currently hold a running agent, sorted for stable assertions.
    pub fn running_task_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = match self.running.lock() {
            Ok(map) => map.keys().cloned().collect(),
            Err(_) => Vec::new(),
        };
        ids.sort();
        ids
    }

    /// Registers a fresh agent for `task_id`; a duplicate start is refused.
    ///
    /// A duplicate is detected before building, so a refused request never creates a
    /// throwaway agent (mirrors Java `putIfAbsent` before `builder.build()`).
    fn register(
        &self,
        task_id: &str,
        session_id: Option<String>,
    ) -> Result<Arc<HarnessAgent>, A2aError> {
        if self
            .running
            .lock()
            .map(|map| map.contains_key(task_id))
            .unwrap_or(false)
        {
            return Err(already_started(task_id));
        }
        let agent = Arc::new((self.build)()?);
        let mut map = self
            .running
            .lock()
            .map_err(|_| A2aError::InvalidRequest("running task map is poisoned".to_string()))?;
        if map.contains_key(task_id) {
            return Err(already_started(task_id));
        }
        map.insert(
            task_id.to_string(),
            RunningTask {
                agent: Arc::clone(&agent),
                session_id: session_id.filter(|id| !id.trim().is_empty()),
            },
        );
        Ok(agent)
    }

    fn guard(&self, task_id: &str, agent: &Arc<HarnessAgent>) -> TaskGuard {
        TaskGuard {
            running: Arc::clone(&self.running),
            task_id: task_id.to_string(),
            agent: Arc::clone(agent),
        }
    }

    /// Prepares one run: builds the agent, writes the identity, and hands back the guard.
    fn prepare(
        &self,
        options: &AgentRequestOptions,
        messages: &[Msg],
    ) -> Result<(Arc<HarnessAgent>, TaskGuard), A2aError> {
        let task_id = options
            .task_id()
            .map(str::to_string)
            .ok_or_else(|| A2aError::InvalidRequest("AgentRunner requires a taskId".to_string()))?;
        let agent = self.register(&task_id, session_of(options))?;
        if agent.agent().is_none() && carries_confirm_results(messages) {
            return Err(A2aError::InvalidRequest(
                "The request confirms tool calls of a paused run, but the agent keeps no state \
                 to restore that run from. Configure an agent with state."
                    .to_string(),
            ));
        }
        let guard = self.guard(&task_id, &agent);
        apply_identity(&agent, options);
        Ok((agent, guard))
    }
}

#[async_trait::async_trait]
impl AgentRunner for HarnessAgentRunner {
    fn agent_name(&self) -> String {
        self.name.clone()
    }

    fn agent_description(&self) -> String {
        self.description.clone()
    }

    async fn stream_events(
        &self,
        request_messages: Vec<Msg>,
        options: AgentRequestOptions,
    ) -> Result<Vec<AgentEvent>, A2aError> {
        let (agent, _guard) = self.prepare(&options, &request_messages)?;
        let mut stream = agent.stream_events(request_messages, StreamOptions::defaults());
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.map_err(A2aError::Core)?);
        }
        Ok(events)
    }

    fn stream_events_incremental(
        &self,
        request_messages: Vec<Msg>,
        options: AgentRequestOptions,
    ) -> Option<BoxStream<'static, Result<AgentEvent, A2aError>>> {
        // Without a task id there is nothing to track, so let the server fall back to the
        // buffered contract, which reports the missing id as an error.
        options.task_id()?;
        match self.prepare(&options, &request_messages) {
            Ok((agent, guard)) => {
                let stream = agent
                    .stream_events(request_messages, StreamOptions::defaults())
                    .map(move |item| {
                        let _ = &guard;
                        item.map_err(A2aError::Core)
                    });
                Some(Box::pin(stream))
            }
            Err(error) => Some(Box::pin(futures::stream::once(async move { Err(error) }))),
        }
    }

    fn stop(&self, task_id: &str) {
        let task = self
            .running
            .lock()
            .ok()
            .and_then(|mut map| map.remove(task_id));
        let Some(task) = task else {
            return;
        };
        match task.session_id.as_deref() {
            Some(session_id) => {
                task.agent.interrupt_session(session_id);
            }
            None => task.agent.interrupt(),
        }
    }
}

/// The error a duplicate start reports, mirroring Java `IllegalStateException`.
fn already_started(task_id: &str) -> A2aError {
    A2aError::InvalidRequest(format!("Agent already exists for taskId: {task_id}"))
}

/// The session scope of one request, or `None` when the caller sent none.
fn session_of(options: &AgentRequestOptions) -> Option<String> {
    options
        .session_id()
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
}

/// Whether any message carries tool confirmation results.
fn carries_confirm_results(messages: &[Msg]) -> bool {
    messages.iter().any(|message| {
        message
            .metadata
            .get(Msg::METADATA_CONFIRM_RESULTS)
            .and_then(|value| value.as_array())
            .is_some_and(|results| !results.is_empty())
    })
}

/// Writes the per-call identity into the embedded agent state before the run starts.
fn apply_identity(agent: &HarnessAgent, options: &AgentRequestOptions) {
    let Some(embedded) = agent.agent() else {
        return;
    };
    let handle = embedded.state_handle();
    let Ok(mut state) = handle.lock() else {
        return;
    };
    if let Some(user_id) = options.user_id().filter(|id| !id.trim().is_empty()) {
        state.user_id = Some(user_id.to_string());
    }
    if let Some(session_id) = options.session_id().filter(|id| !id.trim().is_empty()) {
        state.session_id = session_id.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agentscope_core::message::{ChatUsage, ContentBlock, TextBlock};
    use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};

    struct StubModel {
        reply: String,
    }

    impl Model for StubModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, agentscope_core::Result<ChatResponse>> {
            let response = ChatResponse::builder()
                .id("stub-response")
                .content(vec![ContentBlock::Text(TextBlock::new(self.reply.clone()))])
                .usage(ChatUsage::default())
                .finish_reason("stop")
                .build();
            Box::pin(futures::stream::iter(vec![Ok(response)]))
        }

        fn model_name(&self) -> &str {
            "stub-model"
        }
    }

    fn temp_workspace(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "agentscope_a2a_harness_runner_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn build_agent(workspace: &std::path::Path) -> HarnessAgent {
        HarnessAgent::builder()
            .name("support")
            .description("Customer support")
            .model(Arc::new(StubModel {
                reply: "Done".to_string(),
            }))
            .cwd(workspace.to_path_buf())
            .workspace(workspace.join("workspace"))
            .disable_web_tools()
            .build()
    }

    fn options(task_id: &str, user_id: &str, session_id: &str) -> AgentRequestOptions {
        AgentRequestOptions::new()
            .with_task_id(task_id)
            .with_user_id(user_id)
            .with_session_id(session_id)
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Runtime::new().unwrap()
    }

    #[test]
    fn card_metadata_is_advertised_without_building_an_agent() {
        let builds = Arc::new(AtomicUsize::new(0));
        let runner = HarnessAgentRunner::new("support", "Customer support", {
            let builds = builds.clone();
            move || {
                builds.fetch_add(1, Ordering::SeqCst);
                Err(A2aError::Transport("must not build".to_string()))
            }
        });
        assert_eq!(AgentRunner::agent_name(&runner), "support");
        assert_eq!(AgentRunner::agent_description(&runner), "Customer support");
        assert_eq!(builds.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_request_streams_the_harness_agent_result() {
        let workspace = temp_workspace("streams");
        let runner = HarnessAgentRunner::new("support", "Customer support", {
            let workspace = workspace.clone();
            move || Ok(build_agent(&workspace))
        });
        let events = rt()
            .block_on(runner.stream_events(
                vec![Msg::user("hello")],
                options("task-1", "alice", "session-1"),
            ))
            .expect("the real harness agent streams");
        assert!(!events.is_empty(), "the run emitted agent events");
        assert!(runner.running_task_ids().is_empty());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn a_missing_task_id_is_rejected() {
        let workspace = temp_workspace("missing_id");
        let runner = HarnessAgentRunner::new("support", "Customer support", {
            let workspace = workspace.clone();
            move || Ok(build_agent(&workspace))
        });
        let error = rt()
            .block_on(runner.stream_events(vec![Msg::user("go")], AgentRequestOptions::new()))
            .unwrap_err();
        assert!(matches!(error, A2aError::InvalidRequest(_)), "{error:?}");
        assert!(runner.running_task_ids().is_empty());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn a_duplicate_task_id_is_refused_before_building() {
        let workspace = temp_workspace("duplicate");
        let builds = Arc::new(AtomicUsize::new(0));
        let runner = HarnessAgentRunner::new("support", "Customer support", {
            let workspace = workspace.clone();
            let builds = builds.clone();
            move || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok(build_agent(&workspace))
            }
        });
        // Register then refuse a second start for the same id without building again.
        let (_, guard) = runner
            .prepare(&options("task-1", "alice", "s1"), &[Msg::user("go")])
            .expect("first start registers");
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        let error = match runner.prepare(&options("task-1", "bob", "s2"), &[Msg::user("go")]) {
            Ok(_) => panic!("a duplicate task id must be refused"),
            Err(error) => error,
        };
        assert!(matches!(error, A2aError::InvalidRequest(_)), "{error:?}");
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "no throwaway agent is built"
        );
        drop(guard);
        assert!(runner.running_task_ids().is_empty());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn the_request_identity_reaches_the_agent_state() {
        let workspace = temp_workspace("identity");
        let runner = HarnessAgentRunner::new("support", "Customer support", {
            let workspace = workspace.clone();
            move || Ok(build_agent(&workspace))
        });
        let (agent, guard) = runner
            .prepare(&options("task-1", "alice", "session-1"), &[Msg::user("go")])
            .expect("prepare");
        let state = agent.agent().expect("embedded agent").state_handle();
        let (user_id, session_id) = {
            let guard = state.lock().unwrap();
            (guard.user_id.clone(), guard.session_id.clone())
        };
        assert_eq!(user_id.as_deref(), Some("alice"));
        assert_eq!(session_id, "session-1");
        drop(guard);
        assert!(runner.running_task_ids().is_empty());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn stop_clears_the_task_entry() {
        let workspace = temp_workspace("stop");
        let runner = HarnessAgentRunner::new("support", "Customer support", {
            let workspace = workspace.clone();
            move || Ok(build_agent(&workspace))
        });
        let (_, guard) = runner
            .prepare(&options("task-1", "alice", "session-1"), &[Msg::user("go")])
            .expect("prepare");
        assert_eq!(runner.running_task_ids(), vec!["task-1"]);
        runner.stop("task-1");
        assert!(runner.running_task_ids().is_empty());
        drop(guard);
        assert!(runner.running_task_ids().is_empty());
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
