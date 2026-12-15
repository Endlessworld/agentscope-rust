//! `OnFinalAnswer` gate: C1 (extension point + value types) and C2 (gate engine, retry
//! transcript persistence and request projection) through the public `ReActAgent` API.

use std::sync::{Arc, Mutex};

use agentscope_core::agent::{Agent, ReActAgent, RuntimeContext, StreamOptions};
use agentscope_core::event::{AgentEvent, AgentEventType};
use agentscope_core::formatter::JsonSchema;
use agentscope_core::journal::{
    InMemoryThreadJournalStore, InvocationRecorder, ThreadJournalStore, RECORDER_CONTEXT_KEY,
};
use agentscope_core::message::{
    ContentBlock, GenerateReason, JsonMap, Msg, MsgRole, TextBlock, ThinkingBlock, ToolResultBlock,
};
use agentscope_core::metadata_keys;
use agentscope_core::middleware::{
    AgentInput, EventStream, ExtensionPoint, FinalAnswerDecision, FinalAnswerInput, FinishReason,
    Middleware, MiddlewareChain, Next,
};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
use agentscope_core::state::AgentState;
use agentscope_core::tool::{FunctionTool, ToolExecutionContext, Toolkit};
use futures::stream::BoxStream;
use futures::StreamExt;

fn text_response(text: &str) -> ChatResponse {
    ChatResponse::builder()
        .content(vec![ContentBlock::Text(TextBlock::new(text))])
        .build()
}

fn tool_use_response(id: &str, name: &str, input: JsonMap) -> ChatResponse {
    ChatResponse::builder()
        .content(vec![ContentBlock::ToolUse(
            agentscope_core::ToolUseBlock::new(id, name, input),
        )])
        .build()
}

/// A model that pops queued responses (falling back to "done") and records every request.
struct RecordingModel {
    responses: Arc<Mutex<Vec<ChatResponse>>>,
    seen: Arc<Mutex<Vec<Vec<Msg>>>>,
    native: bool,
}

impl RecordingModel {
    fn new(responses: Vec<ChatResponse>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses)),
            seen: Arc::new(Mutex::new(Vec::new())),
            native: false,
        }
    }

    /// Advertises native structured-output support so `call_with_schema` takes the native path.
    fn with_native(mut self) -> Self {
        self.native = true;
        self
    }
}

impl Model for RecordingModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        _tools: Vec<ToolSchema>,
        _options: GenerateOptions,
    ) -> BoxStream<'_, agentscope_core::Result<ChatResponse>> {
        self.seen.lock().unwrap().push(messages);
        let responses = Arc::clone(&self.responses);
        Box::pin(futures::stream::once(async move {
            let mut queue = responses.lock().unwrap();
            let response = if queue.is_empty() {
                text_response("done")
            } else {
                queue.remove(0)
            };
            Ok(response)
        }))
    }

    fn model_name(&self) -> &str {
        "recording"
    }

    fn supports_native_structured_output(&self) -> bool {
        self.native
    }
}

type Policy = Box<dyn Fn(&FinalAnswerInput) -> Option<FinalAnswerDecision> + Send + Sync>;

/// A gate middleware that records every consultation and answers from `policy`. It declares
/// `OnFinalAnswer` explicitly — the opt-in gate point (R3).
struct Gate {
    order: i32,
    seen: Arc<Mutex<Vec<FinalAnswerInput>>>,
    policy: Policy,
}

impl Gate {
    fn new(
        order: i32,
        policy: impl Fn(&FinalAnswerInput) -> Option<FinalAnswerDecision> + Send + Sync + 'static,
    ) -> Self {
        Self {
            order,
            seen: Arc::new(Mutex::new(Vec::new())),
            policy: Box::new(policy),
        }
    }

    fn seen(&self) -> Arc<Mutex<Vec<FinalAnswerInput>>> {
        Arc::clone(&self.seen)
    }
}

#[async_trait::async_trait]
impl Middleware for Gate {
    fn order(&self) -> i32 {
        self.order
    }

    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnFinalAnswer]
    }

    async fn on_final_answer(
        &self,
        _ctx: &RuntimeContext,
        input: FinalAnswerInput,
    ) -> Option<FinalAnswerDecision> {
        let decision = (self.policy)(&input);
        self.seen.lock().unwrap().push(input);
        decision
    }
}

/// Implements only the gate hook and declares nothing: the default participation set excludes
/// `OnFinalAnswer`, so it must never be consulted.
struct UndeclaredGate {
    calls: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl Middleware for UndeclaredGate {
    async fn on_final_answer(
        &self,
        _ctx: &RuntimeContext,
        _input: FinalAnswerInput,
    ) -> Option<FinalAnswerDecision> {
        *self.calls.lock().unwrap() += 1;
        Some(FinalAnswerDecision::Retry(vec![Msg::user(
            "should not happen",
        )]))
    }
}

/// A middleware that declares `OnFinalAnswer` but overrides none of the hooks it declares
/// elsewhere: `on_final_answer`'s default (`None`) must count as a plain accept.
struct AuditOnly {
    traced: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl Middleware for AuditOnly {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnFinalAnswer]
    }

    fn on_agent(
        &self,
        _ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        *self.traced.lock().unwrap() += 1;
        next(input)
    }
}

fn return_direct_tool(payload: &'static str) -> Arc<dyn agentscope_core::Tool> {
    Arc::new(
        FunctionTool::new(
            "final_answer",
            "returns the turn's final answer",
            serde_json::json!({"type": "object"}),
            Box::new(move |_args: JsonMap, _ctx: ToolExecutionContext| {
                Ok(ToolResultBlock::success(payload))
            }),
        )
        .return_direct(true),
    )
}

fn synthetic(message: &Msg) -> bool {
    message.metadata().get(Msg::METADATA_SYNTHETIC) == Some(&serde_json::json!(true))
}

// ---------------------------------------------------------------------------
// C1: participation (R3) and value types
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_middleware_that_does_not_declare_on_final_answer_is_not_a_gate() {
    let calls = Arc::new(Mutex::new(0));
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(UndeclaredGate {
        calls: Arc::clone(&calls),
    }));
    let model = Arc::new(RecordingModel::new(vec![text_response("draft")]));
    let agent = ReActAgent::builder()
        .name("t-final-undeclared")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "draft");
    assert_eq!(
        *calls.lock().unwrap(),
        0,
        "an undeclared gate is never consulted"
    );
    assert!(agent.agent_state().final_answer_retry().is_none());
}

#[tokio::test]
async fn a_declared_gate_is_consulted_with_the_candidate_and_finish_reason() {
    let gate = Gate::new(0, |_| Some(FinalAnswerDecision::accept()));
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![text_response("draft")]));
    let agent = ReActAgent::builder()
        .name("t-final-accept")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "draft");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].candidate.text_content(), "draft");
    assert_eq!(seen[0].retry_count, 0);
    assert_eq!(seen[0].finish_reason, FinishReason::FinalAnswer);
}

#[tokio::test]
async fn a_declared_middleware_without_an_on_final_answer_override_accepts_by_default() {
    let traced = Arc::new(Mutex::new(0));
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(AuditOnly {
        traced: Arc::clone(&traced),
    }));
    let model = Arc::new(RecordingModel::new(vec![text_response("draft")]));
    let agent = ReActAgent::builder()
        .name("t-final-default-none")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "draft");
    assert_eq!(
        *traced.lock().unwrap(),
        0,
        "only OnFinalAnswer was declared"
    );
    assert!(agent.agent_state().final_answer_retry().is_none());
}

// ---------------------------------------------------------------------------
// C2: verdicts, retry loop, transcript persistence and request projection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_gate_veto_retries_with_a_tail_synthetic_transcript_and_keeps_the_prefix() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("fix it")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        text_response("draft"),
        text_response("certified"),
    ]));
    let requests = Arc::clone(&model.seen);
    let agent = ReActAgent::builder()
        .name("t-final-retry")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "certified");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "one rejected round, one certified round");
    let first = &requests[0];
    let second = &requests[1];
    assert_eq!(second.len(), first.len() + 2);
    // The already-sent prefix is byte-identical (KV cache constraint).
    assert_eq!(
        serde_json::to_string(first).unwrap(),
        serde_json::to_string(&second[..first.len()]).unwrap()
    );
    let draft = &second[first.len()];
    assert_eq!(draft.role(), MsgRole::Assistant);
    assert_eq!(draft.text_content(), "draft");
    assert!(synthetic(draft));
    let feedback = &second[first.len() + 1];
    assert_eq!(feedback.role(), MsgRole::User);
    assert_eq!(feedback.text_content(), "fix it");
    assert!(synthetic(feedback));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].retry_count, 0);
    assert_eq!(seen[1].retry_count, 1);
    assert_eq!(seen[1].candidate.text_content(), "certified");

    // The conversation keeps the certified answer only: no rejected draft, no transcript.
    let state = agent.agent_state();
    let roles_and_text: Vec<(MsgRole, String)> = state
        .context()
        .iter()
        .map(|message| (message.role(), message.text_content()))
        .collect();
    assert_eq!(
        roles_and_text,
        vec![
            (MsgRole::User, "go".to_string()),
            (MsgRole::Assistant, "certified".to_string())
        ]
    );
    assert!(state.final_answer_retry().is_none());
    assert!(state
        .context()
        .iter()
        .all(|message| message.metadata().get(Msg::METADATA_SYNTHETIC).is_none()));
}

#[tokio::test]
async fn a_gate_replacement_is_delivered_and_memorized() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::accept_replacement(Msg::assistant("sanitized")).unwrap())
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![text_response("draft")]));
    let agent = ReActAgent::builder()
        .name("t-final-replace")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "sanitized");
    let state = agent.agent_state();
    assert_eq!(state.context().last().unwrap().text_content(), "sanitized");
    assert!(state
        .context()
        .iter()
        .all(|message| message.text_content() != "draft"));
}

#[tokio::test]
async fn multiple_gates_merge_their_vetoes_into_one_retry_in_chain_order() {
    let gate_high = Gate::new(5, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("fix-A")]).unwrap())
        } else {
            None
        }
    });
    let gate_low = Gate::new(1, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("fix-B")]).unwrap())
        } else {
            None
        }
    });
    let high_seen = gate_high.seen();
    let low_seen = gate_low.seen();
    let mut chain = MiddlewareChain::new();
    // Register low first: chain order is order() descending, so high runs first.
    chain.add(Box::new(gate_low));
    chain.add(Box::new(gate_high));
    let model = Arc::new(RecordingModel::new(vec![
        text_response("draft"),
        text_response("certified"),
    ]));
    let requests = Arc::clone(&model.seen);
    let agent = ReActAgent::builder()
        .name("t-final-multi")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "certified");
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "one round with two vetoes counts as a single retry"
    );
    let feedback: Vec<String> = requests[1]
        .iter()
        .filter(|message| message.role() == MsgRole::User && synthetic(message))
        .map(Msg::text_content)
        .collect();
    assert_eq!(
        feedback,
        vec!["fix-A".to_string(), "fix-B".to_string()],
        "feedback is merged in chain order (higher order first)"
    );
    assert_eq!(high_seen.lock().unwrap().len(), 2);
    assert_eq!(low_seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn the_eleventh_veto_fails_the_turn_closed() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::retry(vec![Msg::user("again")]).unwrap())
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    // RecordingModel falls back to "done" once the queue is empty.
    let model = Arc::new(RecordingModel::new(Vec::new()));
    let agent = ReActAgent::builder()
        .name("t-final-fuse")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let error = agent.call(vec![Msg::user("go")]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Final-answer retry limit (10) exceeded"),
        "{error}"
    );
    assert!(error.to_string().contains("failing closed"), "{error}");
    // 1 original candidate + 10 honored retries = 11 consultations; the 11th veto trips it.
    assert_eq!(seen.lock().unwrap().len(), 11);
    let state = agent.agent_state();
    assert_eq!(state.context().len(), 1);
    assert_eq!(state.context()[0].text_content(), "go");
    assert!(state.final_answer_retry().is_none());
}

#[tokio::test]
async fn a_malformed_gate_decision_fails_the_turn_closed() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::Retry(vec![Msg::assistant("not user")]))
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![text_response("draft")]));
    let agent = ReActAgent::builder()
        .name("t-final-malformed")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let error = agent.call(vec![Msg::user("go")]).await.unwrap_err();
    assert!(error.to_string().contains("USER role"), "{error}");
    let state = agent.agent_state();
    assert_eq!(state.context().len(), 1);
    assert!(state.final_answer_retry().is_none());
}

#[tokio::test]
async fn a_gate_retry_after_max_iterations_is_not_cut_short_by_the_budget() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("summarize less")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        tool_use_response("c1", "noop", JsonMap::new()),
        text_response("forced summary"),
        text_response("real answer"),
    ]));
    let agent = ReActAgent::builder()
        .name("t-final-maxiters-retry")
        .model(model)
        .max_iters(1)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "real answer");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].finish_reason, FinishReason::MaxIterations);
    assert_eq!(seen[0].candidate.text_content(), "forced summary");
    assert_eq!(seen[1].finish_reason, FinishReason::FinalAnswer);
    assert_eq!(seen[1].retry_count, 1);
}

#[tokio::test]
async fn a_gate_can_replace_the_return_direct_closing() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::accept_replacement(Msg::assistant("certified tool")).unwrap())
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let toolkit = Toolkit::new();
    toolkit.register_tool(return_direct_tool("tool payload"));
    let model = Arc::new(RecordingModel::new(vec![tool_use_response(
        "c-rd-gate",
        "final_answer",
        JsonMap::new(),
    )]));
    let agent = ReActAgent::builder()
        .name("t-final-return-direct")
        .model(model)
        .toolkit(toolkit)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "certified tool");
    assert_eq!(reply.generate_reason(), GenerateReason::ToolReturnDirect);
    assert_eq!(
        reply.metadata().get(metadata_keys::TOOL_RETURN_DIRECT),
        Some(&serde_json::json!(true))
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].finish_reason, FinishReason::ReturnDirect);
    assert_eq!(seen[0].candidate.text_content(), "tool payload");
    let state = agent.agent_state();
    assert_eq!(
        state.context().last().unwrap().text_content(),
        "certified tool"
    );
    assert!(state
        .context()
        .iter()
        .all(|message| message.text_content() != "tool payload"));
}

#[tokio::test]
async fn a_gate_veto_of_the_return_direct_closing_reenters_reasoning() {
    let gate = Gate::new(0, |input| match (input.finish_reason, input.retry_count) {
        (FinishReason::ReturnDirect, 0) => {
            Some(FinalAnswerDecision::retry(vec![Msg::user("answer in words")]).unwrap())
        }
        _ => Some(FinalAnswerDecision::accept()),
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let toolkit = Toolkit::new();
    toolkit.register_tool(return_direct_tool("tool payload"));
    let model = Arc::new(RecordingModel::new(vec![
        tool_use_response("c-rd-gate-retry", "final_answer", JsonMap::new()),
        text_response("explained answer"),
    ]));
    let agent = ReActAgent::builder()
        .name("t-final-return-direct-retry")
        .model(model)
        .toolkit(toolkit)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("go")]).await.unwrap();
    assert_eq!(reply.text_content(), "explained answer");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].finish_reason, FinishReason::ReturnDirect);
    assert_eq!(seen[1].finish_reason, FinishReason::FinalAnswer);
    assert_eq!(seen[1].retry_count, 1);
}

#[tokio::test]
async fn a_new_user_message_clears_a_pending_retry_transcript() {
    let gate = Gate::new(0, |_| Some(FinalAnswerDecision::accept()));
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![text_response("fresh")]));
    let requests = Arc::clone(&model.seen);
    let state = AgentState::builder()
        .context(vec![Msg::user("old question")])
        .final_answer_retry(Some(vec![
            Msg::assistant("old draft"),
            Msg::user("old feedback"),
        ]))
        .build();
    let agent = ReActAgent::builder()
        .name("t-final-new-turn")
        .model(model)
        .middleware_chain(chain)
        .state(state)
        .build()
        .unwrap();

    let reply = agent.call(vec![Msg::user("new question")]).await.unwrap();
    assert_eq!(reply.text_content(), "fresh");
    let first_retry_count = seen.lock().unwrap().first().unwrap().retry_count;
    assert_eq!(first_retry_count, 0);
    let requests = requests.lock().unwrap();
    assert!(
        requests[0]
            .iter()
            .all(|message| message.text_content() != "old draft"
                && message.text_content() != "old feedback"),
        "the previous turn's transcript must not reach the new turn"
    );
    assert!(agent.agent_state().final_answer_retry().is_none());
}

#[tokio::test]
async fn a_restored_pending_transcript_reaches_the_retry_request_and_continues_the_count() {
    let gate = Gate::new(0, |input| {
        if input.retry_count <= 1 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("go on")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        text_response("draft-1"),
        text_response("final"),
    ]));
    let requests = Arc::clone(&model.seen);
    let state = AgentState::builder()
        .context(vec![Msg::user("question")])
        .final_answer_retry(Some(vec![
            Msg::assistant("draft-0"),
            Msg::user("old feedback"),
        ]))
        .build();
    let agent = ReActAgent::builder()
        .name("t-final-restored")
        .model(model)
        .middleware_chain(chain)
        .state(state)
        .build()
        .unwrap();

    // No new user message: this call continues the suspended/handed-off turn, so the
    // pending transcript survives and keeps counting retries.
    let reply = agent.call(Vec::new()).await.unwrap();
    assert_eq!(reply.text_content(), "final");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let first_text: Vec<String> = requests[0].iter().map(Msg::text_content).collect();
    assert_eq!(
        first_text,
        vec![
            "question".to_string(),
            "draft-0".to_string(),
            "old feedback".to_string()
        ]
    );
    let second_text: Vec<String> = requests[1].iter().map(Msg::text_content).collect();
    assert_eq!(
        second_text,
        vec![
            "question".to_string(),
            "draft-0".to_string(),
            "old feedback".to_string(),
            "draft-1".to_string(),
            "go on".to_string()
        ]
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].retry_count, 1);
    assert_eq!(seen[1].retry_count, 2);
}

// ---------------------------------------------------------------------------
// C3: certified delivery, `final_answer.*` events and the three exits
// ---------------------------------------------------------------------------

fn thinking_text_response(thinking: &str, text: &str) -> ChatResponse {
    ChatResponse::builder()
        .content(vec![
            ContentBlock::Thinking(ThinkingBlock::new(thinking)),
            ContentBlock::Text(TextBlock::new(text)),
        ])
        .build()
}

fn custom_name(event: &AgentEvent) -> Option<&str> {
    if event.event_type() != AgentEventType::Custom {
        return None;
    }
    event.data().fields.get("name").and_then(|v| v.as_str())
}

fn field_str<'a>(event: &'a AgentEvent, key: &str) -> Option<&'a str> {
    event.data().fields.get(key).and_then(|v| v.as_str())
}

fn text_deltas(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.event_type() == AgentEventType::TextBlockDelta)
        .filter_map(|event| field_str(event, "delta").map(str::to_string))
        .collect()
}

fn thinking_deltas(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.event_type() == AgentEventType::ThinkingBlockDelta)
        .filter_map(|event| field_str(event, "delta").map(str::to_string))
        .collect()
}

fn tool_result_deltas(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.event_type() == AgentEventType::ToolResultTextDelta)
        .filter_map(|event| field_str(event, "delta").map(str::to_string))
        .collect()
}

fn index_of_custom(events: &[AgentEvent], name: &str) -> Option<usize> {
    events
        .iter()
        .position(|event| custom_name(event) == Some(name))
}

fn result_message(events: &[AgentEvent]) -> Option<Msg> {
    events.iter().find_map(|event| match event {
        AgentEvent::AgentResult(data) => data
            .fields
            .get("reply")
            .and_then(|value| serde_json::from_value::<Msg>(value.clone()).ok()),
        _ => None,
    })
}

async fn collect_stream(agent: &ReActAgent, messages: Vec<Msg>) -> Vec<AgentEvent> {
    agent
        .stream_events(messages, StreamOptions::defaults())
        .filter_map(|item| async move { item.ok() })
        .collect()
        .await
}

fn person_schema() -> JsonSchema {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), serde_json::json!("object"));
    schema.insert(
        "properties".to_string(),
        serde_json::json!({"name": {"type": "string"}}),
    );
    JsonSchema::builder().name("Person").schema(schema).build()
}

#[tokio::test]
async fn certified_delivery_withholds_live_text_and_projects_the_accepted_answer() {
    let gate = Gate::new(0, |_| Some(FinalAnswerDecision::accept()));
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![thinking_text_response(
        "pondering",
        "the answer",
    )]));
    let agent = ReActAgent::builder()
        .name("t-c3-certified")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let events = collect_stream(&agent, vec![Msg::user("go")]).await;

    let reviewing = index_of_custom(&events, "final_answer.reviewing")
        .expect("a reviewing placeholder must precede the verdict");
    // Every live-answer event is emitted on the same delta channel, in order: the model call
    // ends, then the placeholder, then the certified projection.
    let model_end = events
        .iter()
        .position(|event| event.event_type() == AgentEventType::ModelCallEnd)
        .expect("ModelCallEnd");
    assert!(
        model_end < reviewing,
        "ModelCallEnd fires live before reviewing"
    );
    let first_text_start = events
        .iter()
        .position(|event| event.event_type() == AgentEventType::TextBlockStart)
        .expect("certified text start");
    assert!(
        first_text_start > reviewing,
        "no live text may precede the verdict"
    );
    let first_thinking_delta = events
        .iter()
        .position(|event| event.event_type() == AgentEventType::ThinkingBlockDelta)
        .expect("certified thinking delta");
    let first_text_delta = events
        .iter()
        .position(|event| event.event_type() == AgentEventType::TextBlockDelta)
        .expect("certified text delta");
    assert!(
        reviewing < first_thinking_delta,
        "thinking projects after reviewing"
    );
    assert!(
        first_thinking_delta < first_text_delta,
        "certified thinking precedes certified text"
    );
    assert_eq!(thinking_deltas(&events), vec!["pondering".to_string()]);
    assert_eq!(text_deltas(&events), vec!["the answer".to_string()]);
    assert_eq!(
        result_message(&events).unwrap().text_content(),
        "the answer"
    );
}

#[tokio::test]
async fn a_vetoed_round_streams_no_content_and_emits_the_retry_event() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("fix it")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        thinking_text_response("musing", "draft"),
        text_response("fixed"),
    ]));
    let agent = ReActAgent::builder()
        .name("t-c3-reject-round")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let events = collect_stream(&agent, vec![Msg::user("go")]).await;
    assert_eq!(
        text_deltas(&events),
        vec!["fixed".to_string()],
        "only the certified second round reaches the stream"
    );
    assert!(
        thinking_deltas(&events).is_empty(),
        "reject-round thinking stays internal"
    );
    let retry = &events[index_of_custom(&events, "final_answer.retry").expect("retry event")];
    assert_eq!(
        retry.data().fields.get("retryCount"),
        Some(&serde_json::json!(1))
    );
    assert_eq!(field_str(retry, "finishReason"), Some("FINAL_ANSWER"));
    assert!(
        retry.data().fields.get("text").is_none(),
        "the retry telemetry must not carry candidate text"
    );
    assert!(
        events
            .iter()
            .all(|event| custom_name(event) != Some("final_answer.rejected")),
        "the audit event never reaches the public stream"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| custom_name(event) == Some("final_answer.reviewing"))
            .count(),
        2,
        "one reviewing placeholder per consultation"
    );
}

#[tokio::test]
async fn max_iters_exit_projects_the_certified_replacement_with_the_max_iterations_reason() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::accept_replacement(Msg::assistant("fallback")).unwrap())
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        tool_use_response("c1", "noop", JsonMap::new()),
        text_response("summary draft"),
    ]));
    let agent = ReActAgent::builder()
        .name("t-c3-maxiters")
        .model(model)
        .max_iters(1)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let events = collect_stream(&agent, vec![Msg::user("go")]).await;
    let reply = result_message(&events).expect("result event");
    assert_eq!(reply.text_content(), "fallback");
    assert_eq!(reply.generate_reason(), GenerateReason::MaxIterations);
    assert_eq!(text_deltas(&events), vec!["fallback".to_string()]);
    assert!(
        events.iter().all(|event| {
            serde_json::to_string(event)
                .map(|json| !json.contains("summary draft"))
                .unwrap_or(true)
        }),
        "the live summary never reaches the public stream"
    );
}

#[tokio::test]
async fn return_direct_exit_withholds_tool_output_and_projects_the_certified_closing() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::accept_replacement(Msg::assistant("certified tool")).unwrap())
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let toolkit = Toolkit::new();
    toolkit.register_tool(return_direct_tool("tool-output"));
    let model = Arc::new(RecordingModel::new(vec![tool_use_response(
        "c-rd",
        "final_answer",
        JsonMap::new(),
    )]));
    let agent = ReActAgent::builder()
        .name("t-c3-return-direct")
        .model(model)
        .toolkit(toolkit)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let events = collect_stream(&agent, vec![Msg::user("go")]).await;
    assert!(
        tool_result_deltas(&events).is_empty(),
        "the raw returnDirect tool output never reaches the public stream under a gate"
    );
    assert!(events
        .iter()
        .any(|event| event.event_type() == AgentEventType::ToolResultStart));
    assert!(events
        .iter()
        .any(|event| event.event_type() == AgentEventType::ToolResultEnd));
    assert_eq!(text_deltas(&events), vec!["certified tool".to_string()]);
    let delta = events
        .iter()
        .find(|event| event.event_type() == AgentEventType::TextBlockDelta)
        .unwrap();
    assert_eq!(
        delta.metadata().get(metadata_keys::EVENT_GENERATE_REASON),
        Some(&serde_json::json!("TOOL_RETURN_DIRECT"))
    );
    let reply = result_message(&events).expect("result event");
    assert_eq!(reply.generate_reason(), GenerateReason::ToolReturnDirect);
    assert_eq!(
        reply.metadata().get(metadata_keys::TOOL_RETURN_DIRECT),
        Some(&serde_json::json!(true))
    );
}

#[tokio::test]
async fn a_vetoed_return_direct_batch_withholds_its_raw_output_until_a_certified_round() {
    let gate = Gate::new(0, |input| {
        if input.candidate.text_content() == "tool-output" {
            Some(FinalAnswerDecision::retry(vec![Msg::user("rewrite please")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let toolkit = Toolkit::new();
    toolkit.register_tool(return_direct_tool("tool-output"));
    let model = Arc::new(RecordingModel::new(vec![
        tool_use_response("c-rd-reject", "final_answer", JsonMap::new()),
        text_response("regenerated"),
    ]));
    let agent = ReActAgent::builder()
        .name("t-c3-return-direct-reject")
        .model(model)
        .toolkit(toolkit)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let events = collect_stream(&agent, vec![Msg::user("go")]).await;
    assert!(
        tool_result_deltas(&events).is_empty(),
        "the raw tool output must never reach the public stream"
    );
    assert_eq!(
        text_deltas(&events),
        vec!["regenerated".to_string()],
        "only the retry round's certified text ships"
    );
    let retry = &events[index_of_custom(&events, "final_answer.retry").expect("retry event")];
    assert_eq!(field_str(retry, "finishReason"), Some("RETURN_DIRECT"));
    assert_eq!(
        retry.data().fields.get("retryCount"),
        Some(&serde_json::json!(1))
    );
}

#[tokio::test]
async fn final_answer_rejected_is_audited_to_the_journal_and_never_streamed() {
    let store = Arc::new(InMemoryThreadJournalStore::new());
    let gate = Gate::new(0, |input| {
        if input.candidate.text_content() == "raw draft" {
            Some(FinalAnswerDecision::retry(vec![Msg::user("fix it")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        text_response("raw draft"),
        text_response("clean"),
    ]));
    let agent = ReActAgent::builder()
        .name("t-c3-journal-audit")
        .model(model)
        .middleware_chain(chain)
        .session_log_store(Arc::clone(&store) as Arc<dyn ThreadJournalStore>)
        .state(
            AgentState::builder()
                .session_id("s-final-answer")
                .user_id("alice")
                .build(),
        )
        .build()
        .unwrap();

    let ctx = RuntimeContext::new();
    let key = agent.session_key(&ctx).expect("journal key");
    let log = store.open(&key, &ctx).await.expect("open journal");
    // The streaming path journals through a host-attached recorder (only `call` owns one).
    let recorder = Arc::new(
        InvocationRecorder::open(Arc::clone(&log), Some("t-final-audit"))
            .await
            .expect("recorder"),
    );
    let mut extensions = agentscope_core::agent::Extensions::new();
    extensions.insert_arc(RECORDER_CONTEXT_KEY, Arc::clone(&recorder));
    let events: Vec<AgentEvent> = agent
        .stream_events_with_extensions(vec![Msg::user("go")], StreamOptions::defaults(), extensions)
        .filter_map(|item| async move { item.ok() })
        .collect()
        .await;
    assert!(
        events
            .iter()
            .all(|event| custom_name(event) != Some("final_answer.rejected")),
        "the audit event never reaches the public stream"
    );
    assert!(index_of_custom(&events, "final_answer.reviewing").is_some());
    assert!(index_of_custom(&events, "final_answer.retry").is_some());

    recorder.flush().await.expect("flush journal");
    let recorded = log
        .read_after(0, 10_000)
        .await
        .expect("read journal")
        .into_iter()
        .map(|event| format!("{} {}", event.event_type, event.payload_json))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        recorded.contains("extension/final_answer.rejected"),
        "the rejected draft is audited to the invocation journal: {recorded}"
    );
    assert!(
        recorded.contains("raw draft"),
        "the audit carries the rejected text"
    );
    recorder.close().await;
}

#[tokio::test]
async fn native_structured_gate_errors_fail_closed_without_the_fallback_rerun() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::Retry(vec![Msg::assistant("not user")]))
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model =
        Arc::new(RecordingModel::new(vec![text_response(r#"{"name":"Ada"}"#)]).with_native());
    let seen = Arc::clone(&model.seen);
    let agent = ReActAgent::builder()
        .name("t-c3-native-gate-error")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let error = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("USER role"), "{error}");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "a gate verdict must never trigger the fallback re-run"
    );
}

#[tokio::test]
async fn native_structured_invalid_replacement_fails_closed() {
    let gate = Gate::new(0, |_| {
        Some(FinalAnswerDecision::accept_replacement(Msg::assistant("not json")).unwrap())
    });
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model =
        Arc::new(RecordingModel::new(vec![text_response(r#"{"name":"Ada"}"#)]).with_native());
    let seen = Arc::clone(&model.seen);
    let agent = ReActAgent::builder()
        .name("t-c3-native-bad-replacement")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let error = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not valid JSON"), "{error}");
    assert!(
        error.to_string().contains("Final-answer gate replacement"),
        "{error}"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "a replacement breaking the contract fails closed"
    );
}

#[tokio::test]
async fn fallback_structured_completion_passes_the_gate_and_a_retry_refires_the_tool() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("Please fix it.")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let mut first = JsonMap::new();
    first.insert("response".to_string(), serde_json::json!({"name": "Ada"}));
    let mut second = JsonMap::new();
    second.insert("response".to_string(), serde_json::json!({"name": "Grace"}));
    let model = Arc::new(RecordingModel::new(vec![
        tool_use_response("so1", "generate_response", first),
        tool_use_response("so2", "generate_response", second),
    ]));
    let requests = Arc::clone(&model.seen);
    let agent = ReActAgent::builder()
        .name("t-c3-fallback-structured")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap();
    assert!(
        reply.text_content().contains("Grace"),
        "the retry round's payload is the certified structured answer: {}",
        reply.text_content()
    );
    assert_eq!(
        reply.metadata().get(metadata_keys::STRUCTURED_OUTPUT),
        Some(&serde_json::json!({"name": "Grace"}))
    );
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.len(),
        2,
        "completion + retry round were both consulted"
    );
    assert_eq!(seen[0].retry_count, 0);
    assert_eq!(seen[1].retry_count, 1);
    assert_eq!(seen[0].finish_reason, FinishReason::FinalAnswer);

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "the retry must call the model again");
    let retry_texts: Vec<String> = requests[1].iter().map(Msg::text_content).collect();
    assert!(
        retry_texts
            .iter()
            .any(|text| text.contains("Please fix it.")),
        "the merged feedback reaches the retry request: {retry_texts:?}"
    );
    let draft = requests[1]
        .iter()
        .find(|message| message.role() == MsgRole::Assistant && synthetic(message))
        .expect("the rejected draft travels request-only");
    assert!(draft.text_content().contains("Ada"));
}

#[tokio::test]
async fn a_failed_replacement_after_a_veto_clears_the_pending_retry_transcript() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("Please fix it.")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept_replacement(Msg::assistant("not json")).unwrap())
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(
        RecordingModel::new(vec![
            text_response(r#"{"name":"Ada"}"#),
            text_response(r#"{"name":"Grace"}"#),
        ])
        .with_native(),
    );
    let agent = ReActAgent::builder()
        .name("t-c3-failed-replacement-cleanup")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let error = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not valid JSON"), "{error}");
    assert_eq!(seen.lock().unwrap().len(), 2, "both consultations ran");
    assert!(
        agent.agent_state().final_answer_retry().is_none(),
        "a failed replacement must not leave the retry transcript behind"
    );
}

#[tokio::test]
async fn a_gate_error_in_the_fallback_loop_clears_the_pending_retry_transcript() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("Please fix it.")]).unwrap())
        } else {
            // A malformed decision: retry feedback must carry the USER role.
            Some(FinalAnswerDecision::Retry(vec![Msg::assistant("not user")]))
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let mut first = JsonMap::new();
    first.insert("response".to_string(), serde_json::json!({"name": "Ada"}));
    let mut second = JsonMap::new();
    second.insert("response".to_string(), serde_json::json!({"name": "Grace"}));
    let model = Arc::new(RecordingModel::new(vec![
        tool_use_response("so1", "generate_response", first),
        tool_use_response("so2", "generate_response", second),
    ]));
    let agent = ReActAgent::builder()
        .name("t-c3-fallback-gate-error-cleanup")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let error = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("USER role"), "{error}");
    assert_eq!(seen.lock().unwrap().len(), 2, "both consultations ran");
    assert!(
        agent.agent_state().final_answer_retry().is_none(),
        "a gate error must not leave the retry transcript behind"
    );
}

#[tokio::test]
async fn a_lenient_fallback_completion_is_certified_by_the_gate() {
    let gate = Gate::new(0, |_| Some(FinalAnswerDecision::accept()));
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let model = Arc::new(RecordingModel::new(vec![
        text_response(r#"{"name":"Ada"}"#),
        text_response(r#"{"name":"Ada"}"#),
        text_response(r#"{"name":"Ada"}"#),
        text_response(r#"{"name":"Ada"}"#),
    ]));
    let agent = ReActAgent::builder()
        .name("t-c3-lenient-gate")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap();
    assert!(
        reply.text_content().contains("Ada"),
        "{}",
        reply.text_content()
    );
    assert_eq!(
        reply.metadata().get(metadata_keys::STRUCTURED_OUTPUT),
        Some(&serde_json::json!({"name": "Ada"}))
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the lenient completion was consulted");
    assert_eq!(seen[0].retry_count, 0);
    assert_eq!(seen[0].finish_reason, FinishReason::FinalAnswer);
    drop(seen);
    assert!(agent.agent_state().final_answer_retry().is_none());
}

#[tokio::test]
async fn a_vetoed_lenient_fallback_completion_retries_and_is_certified() {
    let gate = Gate::new(0, |input| {
        if input.retry_count == 0 {
            Some(FinalAnswerDecision::retry(vec![Msg::user("Please fix it.")]).unwrap())
        } else {
            Some(FinalAnswerDecision::accept())
        }
    });
    let seen = gate.seen();
    let mut chain = MiddlewareChain::new();
    chain.add(Box::new(gate));
    let mut responses = vec![text_response(r#"{"name":"Ada"}"#); 4];
    responses.extend(vec![text_response(r#"{"name":"Grace"}"#); 4]);
    let model = Arc::new(RecordingModel::new(responses));
    let requests = Arc::clone(&model.seen);
    let agent = ReActAgent::builder()
        .name("t-c3-lenient-retry")
        .model(model)
        .middleware_chain(chain)
        .build()
        .unwrap();

    let reply = agent
        .call_with_schema(vec![Msg::user("go")], person_schema())
        .await
        .unwrap();
    assert!(
        reply.text_content().contains("Grace"),
        "{}",
        reply.text_content()
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].retry_count, 0);
    assert_eq!(seen[1].retry_count, 1);
    drop(seen);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 8, "the retry re-entered the fallback loop");
    let retry_texts: Vec<String> = requests[4].iter().map(Msg::text_content).collect();
    assert!(
        retry_texts
            .iter()
            .any(|text| text.contains("Please fix it.")),
        "the merged feedback reaches the retry request: {retry_texts:?}"
    );
    assert!(agent.agent_state().final_answer_retry().is_none());
}
