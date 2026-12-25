//! Bounded incomplete-task continuation guard (Java `#5021` / `8d5d5b6e4`).
//!
//! Ports the twelve scenarios of `ReActAgentIncompleteTaskContinuationTest` through the
//! public `ReActAgent` API. Rust has no `RuntimeContext` handed to tool bodies, so the
//! "suppression from inside a tool" case is covered through an `OnActing` middleware, which
//! receives the same derived context a tool call runs under.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentscope_core::agent::react_agent::suppress_incomplete_task_continuation;
use agentscope_core::agent::{
    Agent, ReActAgent, RunControl, RuntimeContext, RUN_CONTROL_CONTEXT_KEY,
};
use agentscope_core::event::{AgentEvent, AgentEventType, EventData};
use agentscope_core::formatter::JsonSchema;
use agentscope_core::message::{ContentBlock, JsonMap, Msg, MsgRole, TextBlock, ToolUseBlock};
use agentscope_core::metadata_keys;
use agentscope_core::middleware::{
    ActingInput, AgentInput, EventStream, ExtensionPoint, Middleware, MiddlewareChain,
    ModelCallInput, Next, ReasoningInput,
};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolChoice, ToolSchema};
use agentscope_core::state::{AgentState, Task, TaskContextState, TaskState};
use agentscope_core::tool::{FunctionTool, Tool, ToolExecutionContext, Toolkit};
use agentscope_core::ToolResultBlock;
use futures::stream::BoxStream;
use futures::StreamExt;

const REMINDER_KIND: &str = "incomplete_task_continuation";

#[derive(Clone, Default)]
struct RequestRecord {
    tools: Vec<ToolSchema>,
    tool_choice: Option<ToolChoice>,
    messages: Vec<Msg>,
}

/// A model that pops queued responses (falling back to "done") and records every request.
struct ScriptedModel {
    responses: Mutex<VecDeque<ChatResponse>>,
    requests: Mutex<Vec<RequestRecord>>,
    native_structured: bool,
}

impl ScriptedModel {
    fn new(responses: Vec<ChatResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            native_structured: false,
        }
    }

    fn with_native_structured(mut self) -> Self {
        self.native_structured = true;
        self
    }

    fn requests(&self) -> Vec<RequestRecord> {
        self.requests.lock().unwrap().clone()
    }
}

impl Model for ScriptedModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, agentscope_core::Result<ChatResponse>> {
        self.requests.lock().unwrap().push(RequestRecord {
            tools,
            tool_choice: options.tool_choice,
            messages,
        });
        let response = {
            let mut queue = self.responses.lock().unwrap();
            queue.pop_front().unwrap_or_else(|| text_response("done"))
        };
        Box::pin(futures::stream::once(async move { Ok(response) }))
    }

    fn model_name(&self) -> &str {
        "scripted"
    }

    fn supports_native_structured_output(&self) -> bool {
        self.native_structured
    }
}

fn text_response(text: &str) -> ChatResponse {
    ChatResponse::builder()
        .content(vec![ContentBlock::Text(TextBlock::new(text))])
        .build()
}

fn refusal_response(text: &str) -> ChatResponse {
    let mut metadata = JsonMap::new();
    metadata.insert("openai.refusal".to_string(), serde_json::Value::Bool(true));
    ChatResponse::builder()
        .content(vec![ContentBlock::Text(TextBlock::new(text))])
        .metadata(metadata)
        .build()
}

fn tool_use_response(id: &str, name: &str, input: JsonMap) -> ChatResponse {
    ChatResponse::builder()
        .content(vec![ContentBlock::ToolUse(ToolUseBlock::new(
            id, name, input,
        ))])
        .build()
}

fn todo_write_call(id: &str, items: &[(&str, &str)]) -> ChatResponse {
    let todos: Vec<serde_json::Value> = items
        .iter()
        .map(|(content, status)| serde_json::json!({"content": content, "status": status}))
        .collect();
    let mut input = JsonMap::new();
    input.insert("todos".to_string(), serde_json::Value::Array(todos));
    tool_use_response(id, "todo_write", input)
}

fn add_call(id: &str) -> ChatResponse {
    let mut input = JsonMap::new();
    input.insert("a".to_string(), serde_json::json!(1));
    input.insert("b".to_string(), serde_json::json!(2));
    tool_use_response(id, "add", input)
}

fn add_tool() -> Arc<dyn Tool> {
    Arc::new(FunctionTool::new(
        "add",
        "adds two integers",
        serde_json::json!({"type": "object"}),
        Box::new(|args: JsonMap, _ctx: ToolExecutionContext| {
            let a = args.get("a").and_then(|v| v.as_i64()).unwrap_or(0);
            let b = args.get("b").and_then(|v| v.as_i64()).unwrap_or(0);
            Ok(ToolResultBlock::text(format!("{}", a + b)))
        }),
    ))
}

fn state_with_tasks(items: &[(&str, &str)]) -> AgentState {
    let mut tasks = TaskContextState::new();
    let mut list = Vec::new();
    for (subject, status) in items {
        let mut task = Task::new(*subject, "test task");
        task.state = match *status {
            "pending" => TaskState::Pending,
            "in_progress" => TaskState::InProgress,
            "completed" => TaskState::Completed,
            other => panic!("unknown task status: {other}"),
        };
        list.push(task);
    }
    tasks.replace_tasks(list, 0).expect("seed tasks");
    AgentState::builder().tasks_context(tasks).build()
}

fn continuation_reminders(state: &AgentState) -> Vec<Msg> {
    state
        .context()
        .iter()
        .filter(|message| {
            message
                .metadata()
                .get(metadata_keys::REMINDER_KIND)
                .and_then(serde_json::Value::as_str)
                == Some(REMINDER_KIND)
        })
        .cloned()
        .collect()
}

fn assert_continuation_reminder(reminder: &Msg, focus: &str) {
    assert_eq!(reminder.role(), MsgRole::User);
    assert_eq!(reminder.name(), Some("system"));
    assert_eq!(
        reminder.metadata().get(metadata_keys::SYNTHETIC),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        reminder
            .metadata()
            .get(metadata_keys::REMINDER_KIND)
            .and_then(serde_json::Value::as_str),
        Some(REMINDER_KIND)
    );
    let text = reminder.text_content();
    assert!(text.starts_with("<system-reminder>"), "{text}");
    assert!(
        text.contains("continue by calling the appropriate tools"),
        "{text}"
    );
    assert!(text.contains(focus), "{text}");
}

// ---------------------------------------------------------------------------
// 1. Disabled by default
// ---------------------------------------------------------------------------

#[tokio::test]
async fn disabled_by_default_never_nudges() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("paused"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-default")
        .model(model.clone())
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "paused");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

// ---------------------------------------------------------------------------
// 2. Plain-text stop is nudged, tools resume, streaming stays live
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_plain_text_stop_with_unfinished_work_is_nudged_and_tools_resume() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[
                ("step one", "completed"),
                ("step two", "in_progress"),
                ("step three", "pending"),
            ],
        ),
        text_response("I will pause here"),
        add_call("t2"),
        todo_write_call(
            "t3",
            &[
                ("step one", "completed"),
                ("step two", "completed"),
                ("step three", "completed"),
            ],
        ),
        text_response("all done"),
    ]));
    let toolkit = Toolkit::new();
    toolkit.register_tool(add_tool());
    let agent = ReActAgent::builder()
        .name("continuation-nudge")
        .model(model.clone())
        .toolkit(toolkit)
        .max_incomplete_task_continuations(2)
        .max_iters(10)
        .build()
        .unwrap();

    let (mut stream, slot) =
        agent.run_stream_with_extensions(vec![Msg::user("go")], None, Default::default());
    let mut streamed_text = String::new();
    while let Some(item) = stream.next().await {
        let event = item.expect("event");
        if event.event_type() == AgentEventType::TextBlockDelta {
            if let Some(delta) = event.data().fields.get("delta").and_then(|v| v.as_str()) {
                streamed_text.push_str(delta);
            }
        }
    }
    let reply = slot
        .lock()
        .unwrap()
        .take()
        .expect("a result slot")
        .expect("a reply");

    assert_eq!(reply.text_content(), "all done");
    // The nudged round's text was delivered live and never held back or re-sent.
    assert!(
        streamed_text.contains("I will pause here"),
        "{streamed_text}"
    );
    assert!(streamed_text.contains("all done"), "{streamed_text}");

    let state = agent.agent_state();
    let reminders = continuation_reminders(&state);
    assert_eq!(reminders.len(), 1);
    assert_continuation_reminder(&reminders[0], "in_progress: \"step two\"");

    // The reminder is appended at the tail, right after the plain-text reply it nudges.
    let context = state.context();
    let pause_index = context
        .iter()
        .position(|message| message.text_content() == "I will pause here")
        .expect("the nudged progress text stays in context");
    let reminder = &context[pause_index + 1];
    assert_eq!(reminder.role(), MsgRole::User);
    assert_eq!(
        reminder
            .metadata()
            .get(metadata_keys::REMINDER_KIND)
            .and_then(serde_json::Value::as_str),
        Some(REMINDER_KIND)
    );

    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    for request in &requests {
        assert!(!request.tools.is_empty(), "tools must stay available");
    }
    // The nudged reasoning round saw the reminder in its messages.
    assert!(requests[2].messages.iter().any(|message| {
        message
            .metadata()
            .get(metadata_keys::REMINDER_KIND)
            .and_then(serde_json::Value::as_str)
            == Some(REMINDER_KIND)
    }));
}

// ---------------------------------------------------------------------------
// 3. Completed + pending work is nudged (step boundary)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn completed_and_pending_work_is_nudged() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call("t1", &[("step one", "completed"), ("step two", "pending")]),
        text_response("paused"),
        text_response("done"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-completed")
        .model(model.clone())
        .max_incomplete_task_continuations(1)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "done");
    let reminders = continuation_reminders(&agent.agent_state());
    assert_eq!(reminders.len(), 1);
    // No in_progress task: the reminder focuses on the pending count.
    assert_continuation_reminder(&reminders[0], "pending: 1");
}

// ---------------------------------------------------------------------------
// 4. No pending work is not nudged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_pending_work_is_not_nudged() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call("t1", &[("step one", "in_progress")]),
        text_response("finished"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-no-pending")
        .model(model.clone())
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "finished");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

// ---------------------------------------------------------------------------
// 5. A pending-only plan is not nudged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_pending_only_plan_is_not_nudged() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call("t1", &[("step one", "pending"), ("step two", "pending")]),
        text_response("plan written"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-plan-only")
        .model(model.clone())
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "plan written");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

// ---------------------------------------------------------------------------
// 6. Leftover todos with no action in this call are not nudged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn leftover_todos_without_action_in_this_call_are_not_nudged() {
    let model = Arc::new(ScriptedModel::new(vec![
        text_response("just answering"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-leftover")
        .model(model.clone())
        .state(state_with_tasks(&[
            ("step one", "in_progress"),
            ("step two", "pending"),
        ]))
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("status?")]).await.unwrap();

    assert_eq!(reply.text_content(), "just answering");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 1);
}

// ---------------------------------------------------------------------------
// 7. Consecutive cap is 1; total cap is the configured bound
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_consecutive_cap_is_one() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause one"),
        text_response("pause two"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-consecutive")
        .model(model.clone())
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "pause two");
    assert_eq!(continuation_reminders(&agent.agent_state()).len(), 1);
    assert_eq!(model.requests().len(), 3);
}

#[tokio::test]
async fn the_total_cap_bounds_the_reminders() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause one"),
        add_call("c1"),
        text_response("pause two"),
        add_call("c2"),
        text_response("final"),
        text_response("should not be reached"),
    ]));
    let toolkit = Toolkit::new();
    toolkit.register_tool(add_tool());
    let agent = ReActAgent::builder()
        .name("continuation-total")
        .model(model.clone())
        .toolkit(toolkit)
        .max_incomplete_task_continuations(2)
        .max_iters(10)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "final");
    let state = agent.agent_state();
    let reminders = continuation_reminders(&state);
    assert_eq!(reminders.len(), 2);
    assert!(reminders[0].text_content().contains("reminder 1 of 2"));
    assert!(reminders[1].text_content().contains("reminder 2 of 2"));
    assert_eq!(model.requests().len(), 6);
}

// ---------------------------------------------------------------------------
// 8. Middleware removing tools or forcing ToolChoice::None suppresses the nudge
// ---------------------------------------------------------------------------

struct RoundToolPolicy {
    remove_tools: bool,
    tool_choice_none: bool,
}

#[async_trait::async_trait]
impl Middleware for RoundToolPolicy {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnReasoning]
    }

    fn on_reasoning(
        &self,
        _ctx: &RuntimeContext,
        mut input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        if self.remove_tools {
            input.tools.clear();
        }
        if self.tool_choice_none {
            input.options.tool_choice = Some(ToolChoice::None);
        }
        next(input)
    }
}

#[tokio::test]
async fn tools_removed_on_reasoning_suppresses_the_nudge() {
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(RoundToolPolicy {
        remove_tools: true,
        tool_choice_none: false,
    }));
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("paused"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-no-tools")
        .model(model.clone())
        .middleware_chain(chain)
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "paused");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
    // The middleware really removed the tools from the round request.
    assert!(model.requests()[1].tools.is_empty());
}

#[tokio::test]
async fn tool_choice_none_suppresses_the_nudge() {
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(RoundToolPolicy {
        remove_tools: false,
        tool_choice_none: true,
    }));
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("paused"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-tool-choice-none")
        .model(model.clone())
        .middleware_chain(chain)
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "paused");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
    assert_eq!(model.requests()[1].tool_choice, Some(ToolChoice::None));
}

// ---------------------------------------------------------------------------
// 9. Suppression through a derived context holds for the call and resets next call
// ---------------------------------------------------------------------------

struct SuppressOnFirstActing {
    seen: AtomicUsize,
}

#[async_trait::async_trait]
impl Middleware for SuppressOnFirstActing {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnActing]
    }

    fn on_acting(
        &self,
        ctx: &RuntimeContext,
        input: ActingInput,
        next: Next<ActingInput>,
    ) -> EventStream {
        // The acting phase hands its middleware a derived context (`ctx.clone()`); the latch
        // must be shared with the loop's own context. This also stands in for suppression
        // from inside a tool: Rust tools receive no `RuntimeContext`.
        if self.seen.fetch_add(1, Ordering::SeqCst) == 0 {
            suppress_incomplete_task_continuation(ctx);
        }
        next(input)
    }
}

#[tokio::test]
async fn suppression_through_a_derived_context_holds_and_resets_next_call() {
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(SuppressOnFirstActing {
        seen: AtomicUsize::new(0),
    }));
    let model = Arc::new(ScriptedModel::new(vec![
        // Call 1: suppressed in acting -> the plain-text stop is accepted.
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause call one"),
        // Call 2: fresh latch, no suppression -> a real tool run then the plain-text stop
        // is nudged once.
        todo_write_call(
            "t2",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause call two"),
        text_response("done"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-suppression")
        .model(model.clone())
        .middleware_chain(chain)
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let first = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(first.text_content(), "pause call one");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());

    let second = agent.call(vec![Msg::user("continue")]).await.unwrap();
    assert_eq!(second.text_content(), "done");
    let state = agent.agent_state();
    let reminders = continuation_reminders(&state);
    assert_eq!(reminders.len(), 1);
    assert_continuation_reminder(&reminders[0], "in_progress: \"step one\"");
}

// ---------------------------------------------------------------------------
// 10. Refusal, max_iters boundary, negative configuration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_provider_refusal_is_not_nudged() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        refusal_response("I cannot help with that."),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-refusal")
        .model(model.clone())
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "I cannot help with that.");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

#[tokio::test]
async fn no_nudge_when_the_next_iteration_would_exceed_max_iters() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause at the boundary"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-max-iters")
        .model(model.clone())
        .max_iters(2)
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "pause at the boundary");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

#[test]
#[should_panic(expected = "maxIncompleteTaskContinuations must be >= 0, got: -1")]
fn a_negative_continuation_bound_is_rejected() {
    let _ = ReActAgent::builder()
        .name("continuation-negative")
        .model(Arc::new(ScriptedModel::new(Vec::new())))
        .max_incomplete_task_continuations(-1);
}

// ---------------------------------------------------------------------------
// 11. Unauthorized tool, ON_AGENT suppression, child isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unauthorized_tool_does_not_reset_the_consecutive_cap() {
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause one"),
        tool_use_response("u1", "missing_tool", JsonMap::new()),
        text_response("pause two"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-unauthorized")
        .model(model.clone())
        .max_incomplete_task_continuations(2)
        .max_iters(8)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    // The missing tool is not an executed result, so it never resets the consecutive cap
    // (fixed at 1): only the first plain-text stop is nudged.
    assert_eq!(reply.text_content(), "pause two");
    assert_eq!(continuation_reminders(&agent.agent_state()).len(), 1);
    assert_eq!(model.requests().len(), 4);
}

struct SuppressOnAgent;

#[async_trait::async_trait]
impl Middleware for SuppressOnAgent {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnAgent]
    }

    fn on_agent(
        &self,
        ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        suppress_incomplete_task_continuation(ctx);
        next(input)
    }
}

#[tokio::test]
async fn suppression_in_on_agent_is_not_overwritten() {
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(SuppressOnAgent));
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("paused"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-on-agent")
        .model(model.clone())
        .middleware_chain(chain)
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "paused");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

#[tokio::test]
async fn a_child_agents_suppression_does_not_leak_to_the_parent() {
    // The "child" runs as its own call with its own latch; suppressing it never reaches
    // the parent's call, which installs a fresh latch of its own.
    let mut child_chain = MiddlewareChain::new();
    child_chain.add(Box::new(SuppressOnAgent));
    let child_model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "c1",
            &[("child step", "in_progress"), ("child next", "pending")],
        ),
        text_response("child paused"),
        text_response("should not be reached"),
    ]));
    let child = Arc::new(
        ReActAgent::builder()
            .name("child")
            .model(child_model.clone())
            .middleware_chain(child_chain)
            .max_incomplete_task_continuations(2)
            .build()
            .unwrap(),
    );

    let child_slot: Arc<Mutex<Option<Arc<ReActAgent>>>> = Arc::new(Mutex::new(None));
    *child_slot.lock().unwrap() = Some(Arc::clone(&child));
    let slot_for_tool = Arc::clone(&child_slot);
    let child_tool = FunctionTool::new_async(
        "run_child",
        "runs the child agent",
        serde_json::json!({"type": "object"}),
        Box::new(
            move |_args: JsonMap,
                  _ctx: ToolExecutionContext|
                  -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = agentscope_core::Result<ToolResultBlock>>
                        + Send,
                >,
            > {
                let slot = Arc::clone(&slot_for_tool);
                Box::pin(async move {
                    let child = slot
                        .lock()
                        .unwrap()
                        .clone()
                        .expect("the child agent is installed");
                    let reply = child.call(vec![Msg::user("child work")]).await?;
                    Ok(ToolResultBlock::success(reply.text_content()))
                })
            },
        ),
    );
    let toolkit = Toolkit::new();
    toolkit.register_tool(Arc::new(child_tool));

    let parent_model = Arc::new(ScriptedModel::new(vec![
        todo_write_call("p1", &[("delegate", "in_progress"), ("finish", "pending")]),
        tool_use_response("p2", "run_child", JsonMap::new()),
        text_response("parent paused"),
        todo_write_call("p3", &[("delegate", "completed"), ("finish", "completed")]),
        text_response("parent done"),
    ]));
    let parent = ReActAgent::builder()
        .name("parent")
        .model(parent_model.clone())
        .toolkit(toolkit)
        .max_incomplete_task_continuations(2)
        .max_iters(6)
        .build()
        .unwrap();

    let reply = parent.call(vec![Msg::user("parent work")]).await.unwrap();

    assert_eq!(reply.text_content(), "parent done");
    assert_eq!(continuation_reminders(&parent.agent_state()).len(), 1);
    // The child ran once (todo_write + its suppressed plain-text stop) and never nudged.
    assert_eq!(child_model.requests().len(), 2);
    assert!(continuation_reminders(&child.agent_state()).is_empty());
}

// ---------------------------------------------------------------------------
// 12. Interrupt and structured output are not nudged
// ---------------------------------------------------------------------------

struct InterruptAfterModelCall {
    calls: AtomicUsize,
    interrupt_on_call: usize,
}

#[async_trait::async_trait]
impl Middleware for InterruptAfterModelCall {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnModelCall]
    }

    fn on_model_call(
        &self,
        ctx: &RuntimeContext,
        input: ModelCallInput,
        next: Next<ModelCallInput>,
    ) -> EventStream {
        let invocation = self.calls.fetch_add(1, Ordering::SeqCst);
        let stream = next(input);
        if invocation != self.interrupt_on_call {
            return stream;
        }
        let run = ctx.extension::<RunControl>(RUN_CONTROL_CONTEXT_KEY);
        let tail = futures::stream::once(async move {
            if let Some(run) = run {
                run.interrupt(None, None);
            }
            Ok::<_, agentscope_core::Error>(AgentEvent::ModelCallEnd(EventData::default()))
        });
        Box::pin(stream.chain(tail))
    }
}

#[tokio::test]
async fn an_interrupted_run_is_not_nudged() {
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(InterruptAfterModelCall {
        calls: AtomicUsize::new(0),
        interrupt_on_call: 1,
    }));
    let model = Arc::new(ScriptedModel::new(vec![
        todo_write_call(
            "t1",
            &[("step one", "in_progress"), ("step two", "pending")],
        ),
        text_response("pause while interrupted"),
        text_response("should not be reached"),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-interrupted")
        .model(model.clone())
        .middleware_chain(chain)
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();

    assert_eq!(reply.text_content(), "pause while interrupted");
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

fn answer_schema() -> JsonSchema {
    JsonSchema::new(
        "answer",
        serde_json::json!({
            "type": "object",
            "properties": {"answer": {"type": "string"}},
            "required": ["answer"]
        })
        .as_object()
        .expect("schema object")
        .clone(),
    )
}

#[tokio::test]
async fn native_structured_output_is_not_nudged() {
    let model = Arc::new(
        ScriptedModel::new(vec![
            todo_write_call(
                "t1",
                &[("step one", "in_progress"), ("step two", "pending")],
            ),
            text_response("{\"answer\":\"ok\"}"),
            text_response("should not be reached"),
        ])
        .with_native_structured(),
    );
    let agent = ReActAgent::builder()
        .name("continuation-native-structured")
        .model(model.clone())
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent
        .call_with_schema(vec![Msg::user("go")], answer_schema())
        .await
        .unwrap();

    assert_eq!(
        reply.metadata().get(metadata_keys::STRUCTURED_OUTPUT),
        Some(&serde_json::json!({"answer": "ok"}))
    );
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
    assert_eq!(model.requests().len(), 2);
}

#[tokio::test]
async fn fallback_structured_output_is_not_nudged() {
    // The fallback path (synthetic `generate_response` tool) runs its own loop and never
    // reaches the continuation guard, even with unfinished tasks and a plain-text reply.
    let mut response_input = JsonMap::new();
    response_input.insert("response".to_string(), serde_json::json!({"answer": "ok"}));
    let model = Arc::new(ScriptedModel::new(vec![
        text_response("paused"),
        tool_use_response("so1", "generate_response", response_input),
    ]));
    let agent = ReActAgent::builder()
        .name("continuation-fallback-structured")
        .model(model.clone())
        .state(state_with_tasks(&[
            ("step one", "in_progress"),
            ("step two", "pending"),
        ]))
        .max_incomplete_task_continuations(2)
        .build()
        .unwrap();

    let reply = agent
        .call_with_schema(vec![Msg::user("go")], answer_schema())
        .await
        .unwrap();

    assert_eq!(
        reply.metadata().get(metadata_keys::STRUCTURED_OUTPUT),
        Some(&serde_json::json!({"answer": "ok"}))
    );
    assert!(continuation_reminders(&agent.agent_state()).is_empty());
}
