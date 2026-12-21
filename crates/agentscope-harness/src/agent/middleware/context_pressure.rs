//! In-dialogue context compaction.
//!
//! The context window is judged from the **provider-reported** token count of the request it
//! just ran (`ChatUsage::input_tokens`); nothing here estimates text. When the last response
//! crosses the configured threshold, the next request gets one reminder at its tail telling the
//! model to write its own hand-over record and call `compact_conversation`.
//!
//! The rewrite happens in `on_acting`: the call is answered by this middleware instead of a
//! tool handler, and only the **shape** of the cut (`keep_last`) travels to the agent loop,
//! which applies [`agentscope_core::message::keep_recent_tail`] to the conversation it owns.
//! That is deliberate: `RuntimeContext::state` still holds the snapshot the call started from,
//! so rewriting it here would drop the current round's messages and leave the synthetic
//! `tool_result` without its `tool_use`. The synthetic result carries the hand-over record, so
//! it survives the truncation. No second model call is involved: the same model that wrote the
//! conversation writes its continuation.
//!
//! Invariants kept on purpose:
//! - the fixed prefix (everything up to the last `System` message, including an earlier
//!   hand-over record) stays byte-identical, so the cached prefix is not thrown away;
//! - a cut never separates a `tool_use` from its `tool_result`;
//! - the reminder is appended to the **request** (tail-only), never persisted and never written
//!   into `messages[0]`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::event::{AgentEvent, AgentEventType};
use agentscope_core::message::{JsonMap, Msg, MsgRole, ToolResultState};
use agentscope_core::middleware::{
    ActingInput, EventStream, ExtensionPoint, Middleware, Next, ReasoningInput,
};
use agentscope_core::model::Model;

use crate::agent::memory::compaction::CompactionConfig;
use crate::tool::compact_conversation::{
    parse_compact_request, CompactRequest, COMPACT_CONVERSATION_TOOL_NAME, MAX_KEEP_LAST,
};

/// Metadata kind of the budget reminder appended to a request.
pub const CONTEXT_PRESSURE_REMINDER_KIND: &str = "context_pressure";

/// Share of the model window used as the trigger when the config names no token threshold.
pub const DEFAULT_TRIGGER_RATIO: f64 = 0.85;

/// Watches the provider-reported request size and applies the model's own compaction.
pub struct ContextPressureMiddleware {
    /// Absolute trigger named by the config; `0` falls back to `window * DEFAULT_TRIGGER_RATIO`.
    configured_trigger: usize,
    /// Window used when no model is known (model-less builds, unit tests).
    fallback_window: usize,
    /// The window of the model serving the current round; per-call model selection can change it.
    window: AtomicUsize,
    /// The effective trigger in input tokens; `0` means the window is unknown.
    threshold_tokens: AtomicUsize,
    /// Build-time model, used when a run does not pin a per-call model.
    model: Option<Arc<dyn Model>>,
    /// Default tail size when a call does not name one.
    keep_last: usize,
    /// Prefix used in logs.
    agent_id: String,
    /// Reminder waiting for the next request; cleared when a compaction is applied.
    /// Kept here instead of in `AgentState`, which this middleware never writes.
    pending: Mutex<Option<Msg>>,
    /// A compaction just ran: the next reading is its cause, not a new budget episode.
    just_compacted: AtomicBool,
    /// Last provider-reported input size, kept for diagnostics.
    last_input_tokens: Mutex<Option<u64>>,
}

impl ContextPressureMiddleware {
    /// Builds the middleware from the existing compaction configuration.
    ///
    /// `trigger_tokens` is the absolute threshold when set (the ACP factory derives it from the
    /// window); `keep_messages` is the default tail; `window` is only used when the config
    /// carries no absolute threshold.
    pub fn new(config: &CompactionConfig, window: usize, agent_id: impl Into<String>) -> Self {
        let middleware = Self {
            configured_trigger: config.trigger_tokens,
            fallback_window: window,
            window: AtomicUsize::new(window),
            threshold_tokens: AtomicUsize::new(0),
            model: None,
            keep_last: config.keep_messages.clamp(1, MAX_KEEP_LAST),
            agent_id: agent_id.into(),
            pending: Mutex::new(None),
            just_compacted: AtomicBool::new(false),
            last_input_tokens: Mutex::new(None),
        };
        middleware.apply_window(window);
        middleware
    }

    /// Uses `model` when a run does not pin a per-call model (`RuntimeContext::model_id`).
    pub fn with_model(mut self, model: Arc<dyn Model>) -> Self {
        self.model = Some(model);
        self
    }

    fn apply_window(&self, window: usize) {
        let threshold = if self.configured_trigger > 0 {
            self.configured_trigger
        } else if window > 0 {
            (window as f64 * DEFAULT_TRIGGER_RATIO) as usize
        } else {
            0
        };
        self.window.store(window, Ordering::Relaxed);
        self.threshold_tokens.store(threshold, Ordering::Relaxed);
    }

    /// Recomputes the window from the model serving this round: a run that pins a per-call
    /// model, or a model whose window was just learned from an overflow error, gets that
    /// model's budget instead of the build-time one.
    fn refresh_window(&self, ctx: &RuntimeContext) {
        let Some(model) = ctx.pinned_model().or_else(|| self.model.clone()) else {
            self.apply_window(self.fallback_window);
            return;
        };
        let window =
            crate::agent::context::LearnedContextWindows::global().effective_window(model.as_ref());
        // A model that declares no window (and has not learned one from an overflow) must not
        // disable the trigger: the build-time fallback window stays in force.
        let window = if window > 0 {
            window
        } else {
            self.fallback_window
        };
        self.apply_window(window);
    }

    /// The effective trigger in input tokens (`0` means the window is unknown).
    pub fn threshold_tokens(&self) -> usize {
        self.threshold_tokens.load(Ordering::Relaxed)
    }

    /// The last provider-reported input size, when a response carried usage.
    pub fn last_input_tokens(&self) -> Option<u64> {
        *self
            .last_input_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The reminder waiting for the next request, when the budget was crossed.
    pub fn pending_reminder(&self) -> Option<Msg> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn prompt_text(&self, used: u64) -> String {
        let window = self.window.load(Ordering::Relaxed);
        let threshold = self.threshold_tokens();
        let window = if window > 0 {
            window.to_string()
        } else {
            "未知".to_string()
        };
        let measured = if used > 0 {
            format!("当前会话上下文已达 {used}/{window} tokens（阈值 {threshold}）。")
        } else {
            format!("宿主请求压缩上下文（窗口 {window}，阈值 {threshold}）。")
        };
        format!(
            "<context-budget>\n{measured}\n\
             请在继续其它工作前调用 `{COMPACT_CONVERSATION_TOOL_NAME}` 压缩上下文：\n\
             1. `summary` 按工具描述里的六段结构写一份完整的工作交接记录\
（SESSION INTENT / USER PREFERENCES AND CORRECTIONS / SUMMARY / ARTIFACTS / \
COMMANDS AND ERRORS / NEXT STEPS），路径、命令、报错原样保留；\
它将成为压缩后唯一保留的历史信息；\n\
             2. `keep_last` 指定需要原样保留的最近消息条数（默认 {}）。\n\
             完成后你将从这份交接记录继续工作。\n</context-budget>",
            self.keep_last
        )
    }

    /// Queues the budget reminder as if the provider had crossed the threshold.
    ///
    /// This is the host shortcut path (`/compact`): the same reminder the threshold produces
    /// is queued for the next request, and the model writes its hand-over record and calls
    /// `compact_conversation` there. No second model call and no immediate rewrite, so the
    /// host path and the budget path share one implementation. Returns `false` when a
    /// reminder is already queued (or the window is unknown).
    pub fn request(&self) -> bool {
        if self.pending_reminder().is_some() {
            return false;
        }
        let used = self.last_input_tokens().unwrap_or(0);
        let reminder = self.reminder(used);
        *self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reminder);
        tracing::info!(agent = %self.agent_id, "host requested an in-dialogue compaction");
        true
    }

    fn reminder(&self, used: u64) -> Msg {
        let mut metadata = JsonMap::new();
        metadata.insert(
            Msg::METADATA_REMINDER_KIND.to_string(),
            serde_json::Value::String(CONTEXT_PRESSURE_REMINDER_KIND.to_string()),
        );
        Msg::builder()
            .role(MsgRole::User)
            .name("system")
            .text_content(self.prompt_text(used))
            .metadata(metadata)
            .build()
    }

    fn clear_pending(&self) {
        *self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// The synthetic result the model sees in place of the tool output.
    fn applied_text(&self, request: &CompactRequest) -> String {
        let checkpoint = request
            .checkpoint
            .as_deref()
            .map(|value| format!("\n放弃的分支：{value}"))
            .unwrap_or_default();
        format!(
            "会话压缩已生效：此前的工作历史已替换为下面的交接记录，并保留最近 {} 条消息。\n\
             从此刻起只以这份交接记录为准；如与保留的消息冲突，以交接记录为准。\n\n{}{checkpoint}",
            request.keep_last, request.summary
        )
    }
}

#[async_trait::async_trait]
impl Middleware for ContextPressureMiddleware {
    fn order(&self) -> i32 {
        // Below the default so a host middleware answering `compact_conversation` itself can
        // pre-empt this one; above nothing else matters (only affecting acting parity).
        0
    }

    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![
            ExtensionPoint::OnReasoning,
            ExtensionPoint::OnReasoningResult,
            ExtensionPoint::OnActing,
        ]
    }

    fn on_reasoning(
        &self,
        ctx: &RuntimeContext,
        mut input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        // Per-call model selection (`RuntimeContext::model_id`, pinned at run entry) can change
        // the window between rounds; recompute the budget before this request.
        self.refresh_window(ctx);
        // Tail-only: `messages[0]` and every earlier message stay byte-identical so the
        // provider's cached prefix survives. The reminder is request-scoped on purpose; the
        // state this middleware could write is the snapshot the call started from, and that
        // snapshot is replaced when the call commits its own accumulated state.
        if let Some(reminder) = self.pending_reminder() {
            input.messages.push(reminder);
        }
        next(input)
    }

    async fn on_reasoning_result(&self, ctx: &RuntimeContext, message: &Msg) {
        let Some(usage) = message.usage.as_ref() else {
            return;
        };
        if usage.input_tokens == 0 {
            return;
        }
        self.refresh_window(ctx);
        *self
            .last_input_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(usage.input_tokens);
        // The reading right after a compaction describes the request that caused it; asking
        // again here would turn one budget episode into a loop.
        if self.just_compacted.swap(false, Ordering::SeqCst) {
            return;
        }
        let threshold = self.threshold_tokens();
        if threshold == 0 || (usage.input_tokens as usize) < threshold {
            return;
        }
        if self.pending_reminder().is_some() {
            // The model has already been told; repeating the reminder every round would
            // bury the actual work.
            return;
        }
        let reminder = self.reminder(usage.input_tokens);
        *self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reminder);
        tracing::warn!(
            agent = %self.agent_id,
            input_tokens = usage.input_tokens,
            threshold,
            "context reached its budget; asked the model to compact in-dialogue"
        );
    }

    fn on_acting(
        &self,
        _ctx: &RuntimeContext,
        input: ActingInput,
        next: Next<ActingInput>,
    ) -> EventStream {
        if !input
            .tool_calls
            .iter()
            .any(|call| call.name == COMPACT_CONVERSATION_TOOL_NAME)
        {
            return next(input);
        }
        let results = input.results.clone();
        let (compact_calls, other_calls): (Vec<_>, Vec<_>) = input
            .tool_calls
            .into_iter()
            .partition(|call| call.name == COMPACT_CONVERSATION_TOOL_NAME);
        // One compaction per round: a parallel second call must not replace the first
        // call's `keep_last` with a different one.
        let mut applied = false;
        let mut events: Vec<AgentEvent> = Vec::new();
        for call in &compact_calls {
            let (text, state, marker) = match parse_compact_request(&call.input) {
                Ok(request) if !applied => {
                    applied = true;
                    results.compact_history(request.keep_last);
                    self.clear_pending();
                    self.just_compacted.store(true, Ordering::SeqCst);
                    tracing::info!(
                        agent = %self.agent_id,
                        keep_last = request.keep_last,
                        checkpoint = request.checkpoint.as_deref().unwrap_or(""),
                        "conversation compaction applied in-dialogue"
                    );
                    let text = self.applied_text(&request);
                    results.record_placeholder(call, &text);
                    // Same in-band marker the retired `ConversationCompactionMiddleware`
                    // emitted: hosts such as ACP translate it into capability-gated
                    // compaction notifications, so the client sees the rewrite in the
                    // very turn it happened.
                    let marker =
                        crate::agent::middleware::conversation_compaction::compaction_event(
                            &self.agent_id,
                            &request.summary,
                            None,
                        );
                    (text, ToolResultState::Success, Some(marker))
                }
                Ok(_) => {
                    let text = "会话压缩已在本轮生效：同一轮的第二次调用被忽略，请继续当前工作。"
                        .to_string();
                    results.record_placeholder(call, &text);
                    (text, ToolResultState::Success, None)
                }
                Err(error) => {
                    // A failed call after this round's compaction applied must not tell the
                    // model (or the client) that nothing took effect.
                    let text = if applied {
                        format!("本轮会话压缩已生效；此调用参数无效，未再次应用：{error}")
                    } else {
                        format!("会话压缩未生效：{error}")
                    };
                    results.record_error_placeholder(call, &text);
                    (text, ToolResultState::Error, None)
                }
            };
            push_tool_result_events(&mut events, &call.id, &call.name, &text, state);
            if let Some(marker) = marker {
                events.push(marker);
            }
        }
        let rest: EventStream = if other_calls.is_empty() {
            Box::pin(futures::stream::empty())
        } else {
            next(ActingInput::with_results(other_calls, results))
        };
        // `compact_calls` is non-empty (the guard above returned otherwise), so every
        // iteration pushed that call's lifecycle above: the events always lead the chain.
        Box::pin(futures::stream::iter(events.into_iter().map(Ok)).chain(rest))
    }
}

/// Streams the lifecycle of a `compact_conversation` call this middleware answered
/// itself: the agent loop never ran a tool handler for it, so without these events
/// transports (e.g. ACP tool cards) would keep the call stuck in pending/in-progress.
fn push_tool_result_events(
    events: &mut Vec<AgentEvent>,
    call_id: &str,
    name: &str,
    text: &str,
    state: ToolResultState,
) {
    let base = || {
        let mut fields = JsonMap::new();
        fields.insert(
            "tool_call_id".to_string(),
            serde_json::Value::String(call_id.to_string()),
        );
        fields.insert(
            "tool_name".to_string(),
            serde_json::Value::String(name.to_string()),
        );
        fields
    };
    events.push(AgentEvent::with_fields(
        AgentEventType::ToolResultStart,
        base(),
    ));
    let mut delta = base();
    delta.insert(
        "delta".to_string(),
        serde_json::Value::String(text.to_string()),
    );
    events.push(AgentEvent::with_fields(
        AgentEventType::ToolResultTextDelta,
        delta,
    ));
    let mut end = base();
    let state = match state {
        ToolResultState::Error => "ERROR",
        _ => "SUCCESS",
    };
    end.insert(
        "state".to_string(),
        serde_json::Value::String(state.to_string()),
    );
    events.push(AgentEvent::with_fields(AgentEventType::ToolResultEnd, end));
}

/// A boxed [`ContextPressureMiddleware`] that also keeps a host-side control handle.
///
/// `MiddlewareChain` needs a boxed `Middleware`, while a host shortcut needs to reach the same
/// `pending` queue. This wrapper forwards every hook to the shared instance, so the chain and
/// the host look at exactly one state machine.
pub struct SharedContextPressure(pub Arc<ContextPressureMiddleware>);

#[async_trait::async_trait]
impl Middleware for SharedContextPressure {
    fn order(&self) -> i32 {
        self.0.order()
    }

    fn active_points(&self) -> Vec<ExtensionPoint> {
        self.0.active_points()
    }

    fn on_reasoning(
        &self,
        ctx: &RuntimeContext,
        input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        self.0.on_reasoning(ctx, input, next)
    }

    async fn on_reasoning_result(&self, ctx: &RuntimeContext, message: &Msg) {
        self.0.on_reasoning_result(ctx, message).await;
    }

    fn on_acting(
        &self,
        ctx: &RuntimeContext,
        input: ActingInput,
        next: Next<ActingInput>,
    ) -> EventStream {
        self.0.on_acting(ctx, input, next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::{ChatUsage, ToolUseBlock};
    use agentscope_core::middleware::HistoryCompaction;
    use agentscope_core::model::GenerateOptions;
    use agentscope_core::state::AgentState;
    use std::sync::Arc;

    fn middleware(trigger: usize, keep: usize) -> ContextPressureMiddleware {
        let mut config = CompactionConfig::builder().trigger_tokens(trigger).build();
        config.keep_messages = keep;
        ContextPressureMiddleware::new(&config, 10_000, "agent")
    }

    fn args(value: serde_json::Value) -> JsonMap {
        value
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    fn compact_call(id: &str, value: serde_json::Value) -> ToolUseBlock {
        ToolUseBlock::new(id, COMPACT_CONVERSATION_TOOL_NAME, args(value))
    }

    async fn report(middleware: &ContextPressureMiddleware, input_tokens: u64) {
        report_with_ctx(middleware, &RuntimeContext::new(), input_tokens).await;
    }

    async fn report_with_ctx(
        middleware: &ContextPressureMiddleware,
        ctx: &RuntimeContext,
        input_tokens: u64,
    ) {
        let mut message = Msg::assistant("reply");
        message.usage = Some(ChatUsage::builder().input_tokens(input_tokens).build());
        middleware.on_reasoning_result(ctx, &message).await;
    }

    fn reasoning_input(messages: Vec<Msg>) -> ReasoningInput {
        ReasoningInput::new(messages, Vec::new(), GenerateOptions::default())
    }

    /// Drains an acting stream to completion (the intercept answers the tool call with
    /// its lifecycle events plus the in-band compaction marker).
    async fn drain(mut stream: EventStream) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Some(item) = futures::StreamExt::next(&mut stream).await {
            events.push(item.expect("event"));
        }
        events
    }

    /// Runs `on_reasoning` and returns the input the chain would have handed to the model.
    async fn run_reasoning(
        middleware: &ContextPressureMiddleware,
        input: ReasoningInput,
    ) -> ReasoningInput {
        run_reasoning_with_ctx(middleware, &RuntimeContext::new(), input).await
    }

    async fn run_reasoning_with_ctx(
        middleware: &ContextPressureMiddleware,
        ctx: &RuntimeContext,
        input: ReasoningInput,
    ) -> ReasoningInput {
        let seen: Arc<Mutex<Vec<ReasoningInput>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let next: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| {
            sink.lock().unwrap().push(input);
            Box::pin(futures::stream::empty())
        });
        let mut stream = middleware.on_reasoning(ctx, input, next);
        assert!(futures::StreamExt::next(&mut stream).await.is_none());
        let mut seen = seen.lock().unwrap();
        seen.pop().expect("the chain always delegates")
    }

    /// A model stub with a fixed declared context window.
    struct WindowModel(usize);

    #[async_trait::async_trait]
    impl Model for WindowModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<agentscope_core::model::ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<
            '_,
            agentscope_core::error::Result<agentscope_core::model::ChatResponse>,
        > {
            Box::pin(futures::stream::empty())
        }

        fn model_name(&self) -> &str {
            "window-stub"
        }

        fn context_window_size(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn the_usage_only_threshold_comes_from_the_config() {
        let middleware = middleware(1000, 5);
        assert_eq!(middleware.threshold_tokens(), 1000);
        assert_eq!(middleware.keep_last, 5);
    }

    #[test]
    fn an_unknown_threshold_falls_back_to_the_window_ratio() {
        let config = CompactionConfig::builder().trigger_tokens(0).build();
        let middleware = ContextPressureMiddleware::new(&config, 10_000, "agent");
        assert_eq!(middleware.threshold_tokens(), 8_500);
    }

    #[test]
    fn a_zero_window_and_zero_threshold_never_prompt() {
        let config = CompactionConfig::builder().trigger_tokens(0).build();
        let middleware = ContextPressureMiddleware::new(&config, 0, "agent");
        assert_eq!(middleware.threshold_tokens(), 0);
    }

    #[tokio::test]
    async fn usage_below_the_threshold_does_not_prompt() {
        let middleware = middleware(1000, 3);
        report(&middleware, 900).await;
        assert!(middleware.pending_reminder().is_none());
        assert_eq!(middleware.last_input_tokens(), Some(900));
    }

    #[tokio::test]
    async fn a_missing_usage_never_prompts() {
        let middleware = middleware(1000, 3);
        let ctx = RuntimeContext::new();
        middleware
            .on_reasoning_result(&ctx, &Msg::assistant("no usage"))
            .await;
        assert!(middleware.pending_reminder().is_none());
        assert_eq!(middleware.last_input_tokens(), None);
    }

    #[tokio::test]
    async fn a_zero_usage_reading_never_prompts() {
        let middleware = middleware(1000, 3);
        report(&middleware, 0).await;
        assert!(middleware.pending_reminder().is_none());
    }

    #[tokio::test]
    async fn a_crossed_threshold_prompts_once() {
        let middleware = middleware(1000, 3);
        report(&middleware, 1200).await;
        report(&middleware, 1300).await;
        let pending = middleware.pending_reminder().expect("one reminder");
        assert!(pending
            .text_content()
            .contains(COMPACT_CONVERSATION_TOOL_NAME));
    }

    #[tokio::test]
    async fn the_reminder_is_appended_to_the_request_tail() {
        let middleware = middleware(1000, 3);
        report(&middleware, 1200).await;
        let handed = run_reasoning(&middleware, reasoning_input(vec![Msg::user("work")])).await;
        assert_eq!(handed.messages.len(), 2, "{handed:?}");
        assert_eq!(handed.messages[0].text_content(), "work");
        assert!(handed.messages[1]
            .text_content()
            .contains(COMPACT_CONVERSATION_TOOL_NAME));
    }

    #[tokio::test]
    async fn no_reminder_is_injected_when_the_budget_is_fine() {
        let middleware = middleware(1000, 3);
        report(&middleware, 100).await;
        let handed = run_reasoning(&middleware, reasoning_input(vec![Msg::user("work")])).await;
        assert_eq!(handed.messages.len(), 1, "{handed:?}");
    }

    #[tokio::test]
    async fn the_runtime_state_is_never_written() {
        // The middleware holds no `&mut AgentState` path at all; a state handed through the
        // runtime context must come back byte-identical even after a compaction request.
        let middleware = middleware(10, 1);
        let state = Arc::new(Mutex::new(AgentState::default()));
        state.lock().unwrap().context_mut().push(Msg::user("kept"));
        let mut ctx = RuntimeContext::new();
        ctx.state = Some(Arc::clone(&state));
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &ctx,
            ActingInput::with_results(
                vec![compact_call(
                    "call-1",
                    serde_json::json!({"summary": "hand-over"}),
                )],
                results,
            ),
            next,
        );
        let events = drain(stream).await;
        assert!(!events.is_empty(), "the intercept answers the call");
        assert_eq!(state.lock().unwrap().context().len(), 1);
    }

    #[tokio::test]
    async fn a_compaction_call_asks_the_phase_for_a_structural_cut() {
        let middleware = middleware(1000, 3);
        report(&middleware, 1200).await;
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let ctx = RuntimeContext::new();
        let stream = middleware.on_acting(
            &ctx,
            ActingInput::with_results(
                vec![compact_call(
                    "call-1",
                    serde_json::json!({"summary": "hand-over", "keep_last": 4}),
                )],
                results.clone(),
            ),
            next,
        );
        let events = drain(stream).await;
        assert!(
            events
                .iter()
                .any(|e| e.event_type() == AgentEventType::ToolResultEnd),
            "the intercepted call still completes as a tool result"
        );
        let snapshot = results.snapshot();
        assert_eq!(
            snapshot.compaction,
            Some(HistoryCompaction { keep_last: 4 })
        );
        assert_eq!(snapshot.results.len(), 1);
        let text = format!("{:?}", snapshot.results[0]);
        assert!(text.contains("hand-over"), "{text}");
        // The reminder is consumed by the compaction that answered it.
        assert!(middleware.pending_reminder().is_none());
    }

    #[tokio::test]
    async fn a_compaction_call_skips_the_next_reading() {
        let middleware = middleware(1000, 3);
        report(&middleware, 1200).await;
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![compact_call("call-1", serde_json::json!({"summary": "s"}))],
                results,
            ),
            next,
        );
        assert!(!drain(stream).await.is_empty());
        // The request that caused the compaction is still large; it must not prompt again.
        report(&middleware, 1200).await;
        assert!(middleware.pending_reminder().is_none());
        // The reading after that one is a normal episode again.
        report(&middleware, 1200).await;
        assert!(middleware.pending_reminder().is_some());
    }

    #[tokio::test]
    async fn the_second_parallel_call_is_ignored() {
        let middleware = middleware(1000, 3);
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![
                    compact_call(
                        "call-1",
                        serde_json::json!({"summary": "first", "keep_last": 2}),
                    ),
                    compact_call(
                        "call-2",
                        serde_json::json!({"summary": "second", "keep_last": 9}),
                    ),
                ],
                results.clone(),
            ),
            next,
        );
        let events = drain(stream).await;
        assert!(events
            .iter()
            .any(|e| e.event_type() == AgentEventType::Custom));
        let snapshot = results.snapshot();
        assert_eq!(
            snapshot.compaction,
            Some(HistoryCompaction { keep_last: 2 }),
            "the first call wins"
        );
        assert_eq!(snapshot.results.len(), 2);
    }

    #[tokio::test]
    async fn a_malformed_call_reports_the_error_and_keeps_the_reminder() {
        let middleware = middleware(1000, 3);
        report(&middleware, 1200).await;
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![compact_call("call-1", serde_json::json!({}))],
                results.clone(),
            ),
            next,
        );
        let events = drain(stream).await;
        assert!(
            events
                .iter()
                .all(|e| e.event_type() != AgentEventType::Custom),
            "nothing was cut, so no compaction marker is emitted"
        );
        let snapshot = results.snapshot();
        assert!(snapshot.compaction.is_none(), "nothing was cut");
        assert_eq!(snapshot.results[0].state, ToolResultState::Error);
        let end = events
            .iter()
            .find(|e| e.event_type() == AgentEventType::ToolResultEnd)
            .expect("the malformed call completes its lifecycle");
        assert_eq!(
            end.data().fields.get("state").and_then(|v| v.as_str()),
            Some("ERROR")
        );
        let text = format!("{:?}", snapshot.results[0]);
        assert!(text.contains("summary"), "{text}");
        assert!(
            middleware.pending_reminder().is_some(),
            "the model must be told again"
        );
    }

    #[tokio::test]
    async fn a_compaction_call_alongside_other_tools_still_runs_them() {
        let middleware = middleware(1000, 3);
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let seen: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let sink = Arc::clone(&seen);
        let next: Next<ActingInput> = Box::new(move |input: ActingInput| {
            *sink.lock().unwrap() = input.tool_calls.len();
            Box::pin(futures::stream::empty())
        });
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![
                    compact_call("call-1", serde_json::json!({"summary": "s"})),
                    ToolUseBlock::new("call-2", "execute", JsonMap::new()),
                ],
                results,
            ),
            next,
        );
        let events = drain(stream).await;
        assert!(events
            .iter()
            .any(|e| e.event_type() == AgentEventType::Custom));
        assert_eq!(*seen.lock().unwrap(), 1, "only the non-compaction call ran");
    }

    #[tokio::test]
    async fn the_reminder_lists_the_six_sections() {
        let middleware = middleware(1000, 3);
        report(&middleware, 1200).await;
        let text = middleware
            .pending_reminder()
            .expect("a reminder is pending")
            .text_content();
        for section in [
            "SESSION INTENT",
            "USER PREFERENCES AND CORRECTIONS",
            "ARTIFACTS",
            "COMMANDS AND ERRORS",
            "NEXT STEPS",
        ] {
            assert!(text.contains(section), "missing {section}: {text}");
        }
        assert!(text.contains(COMPACT_CONVERSATION_TOOL_NAME));
    }

    #[tokio::test]
    async fn a_malformed_first_call_does_not_block_a_valid_second() {
        let middleware = middleware(1000, 3);
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![
                    compact_call("call-1", serde_json::json!({})),
                    compact_call(
                        "call-2",
                        serde_json::json!({"summary": "ok", "keep_last": 5}),
                    ),
                ],
                results.clone(),
            ),
            next,
        );
        let events = drain(stream).await;
        assert!(events
            .iter()
            .any(|e| e.event_type() == AgentEventType::Custom));
        assert_eq!(
            results.snapshot().compaction,
            Some(HistoryCompaction { keep_last: 5 }),
            "the valid call still compacts"
        );
    }

    #[tokio::test]
    async fn an_unrelated_round_is_delegated_untouched() {
        let middleware = middleware(1000, 3);
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let seen: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let sink = Arc::clone(&seen);
        let next: Next<ActingInput> = Box::new(move |input: ActingInput| {
            *sink.lock().unwrap() = input.tool_calls.len();
            Box::pin(futures::stream::empty())
        });
        let mut stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![ToolUseBlock::new("call-1", "execute", JsonMap::new())],
                results.clone(),
            ),
            next,
        );
        assert!(futures::StreamExt::next(&mut stream).await.is_none());
        assert_eq!(*seen.lock().unwrap(), 1);
        assert!(results.snapshot().compaction.is_none());
    }

    #[tokio::test]
    async fn a_run_without_a_pinned_model_uses_the_build_time_model_window() {
        let config = CompactionConfig::builder().trigger_tokens(0).build();
        let middleware = ContextPressureMiddleware::new(&config, 10_000, "agent")
            .with_model(Arc::new(WindowModel(100_000)));
        assert_eq!(middleware.threshold_tokens(), 8_500);
        run_reasoning(&middleware, reasoning_input(vec![Msg::user("work")])).await;
        assert_eq!(middleware.threshold_tokens(), 85_000);
    }

    #[tokio::test]
    async fn a_pinned_per_call_model_recomputes_the_threshold_from_its_window() {
        let config = CompactionConfig::builder().trigger_tokens(0).build();
        let middleware = ContextPressureMiddleware::new(&config, 10_000, "agent")
            .with_model(Arc::new(WindowModel(100_000)));
        let mut ctx = RuntimeContext::new();
        ctx.set_pinned_model(Arc::new(WindowModel(200_000)));
        run_reasoning_with_ctx(&middleware, &ctx, reasoning_input(vec![Msg::user("work")])).await;
        assert_eq!(middleware.threshold_tokens(), 170_000);
    }

    #[tokio::test]
    async fn a_model_with_an_unknown_window_keeps_the_build_time_fallback() {
        let config = CompactionConfig::builder().trigger_tokens(0).build();
        let middleware = ContextPressureMiddleware::new(&config, 10_000, "agent")
            .with_model(Arc::new(WindowModel(0)));
        run_reasoning(&middleware, reasoning_input(vec![Msg::user("work")])).await;
        assert_eq!(middleware.threshold_tokens(), 8_500);
    }

    #[tokio::test]
    async fn a_reading_between_the_build_time_and_per_call_thresholds_does_not_prompt() {
        let config = CompactionConfig::builder().trigger_tokens(0).build();
        let middleware = ContextPressureMiddleware::new(&config, 10_000, "agent")
            .with_model(Arc::new(WindowModel(100_000)));
        let mut ctx = RuntimeContext::new();
        ctx.set_pinned_model(Arc::new(WindowModel(200_000)));
        report_with_ctx(&middleware, &ctx, 100_000).await;
        assert!(
            middleware.pending_reminder().is_none(),
            "100k is below the pinned model's 170k threshold"
        );
        assert_eq!(middleware.threshold_tokens(), 170_000);
        report_with_ctx(&middleware, &ctx, 170_000).await;
        assert!(middleware.pending_reminder().is_some());
    }

    #[tokio::test]
    async fn an_explicit_trigger_is_kept_for_every_model() {
        let middleware = middleware(1000, 3).with_model(Arc::new(WindowModel(200_000)));
        let mut ctx = RuntimeContext::new();
        ctx.set_pinned_model(Arc::new(WindowModel(200_000)));
        run_reasoning_with_ctx(&middleware, &ctx, reasoning_input(vec![Msg::user("work")])).await;
        assert_eq!(middleware.threshold_tokens(), 1000);
    }

    #[tokio::test]
    async fn a_malformed_call_after_an_applied_one_does_not_negate_it() {
        let middleware = middleware(1000, 3);
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![
                    compact_call(
                        "call-1",
                        serde_json::json!({"summary": "hand-over record", "keep_last": 4}),
                    ),
                    compact_call("call-2", serde_json::json!({})),
                ],
                results.clone(),
            ),
            next,
        );
        let events = drain(stream).await;
        let states: Vec<&str> = events
            .iter()
            .filter(|e| e.event_type() == AgentEventType::ToolResultEnd)
            .filter_map(|e| e.data().fields.get("state").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(states, vec!["SUCCESS", "ERROR"]);
        let snapshot = results.snapshot();
        assert!(
            snapshot.compaction.is_some(),
            "the first call still applied"
        );
        let second = snapshot
            .results
            .iter()
            .find(|r| r.id.as_deref() == Some("call-2"))
            .expect("the malformed call is recorded");
        assert_eq!(second.state, ToolResultState::Error);
        let text = format!("{second:?}");
        assert!(text.contains("已生效"), "{text}");
        assert!(!text.contains("未生效"), "{text}");
    }

    #[tokio::test]
    async fn an_applied_compaction_answers_the_call_and_announces_itself() {
        let middleware = middleware(1000, 3);
        let results = agentscope_core::middleware::ActingResultsHandle::new();
        let next: Next<ActingInput> = Box::new(|_| Box::pin(futures::stream::empty()));
        let stream = middleware.on_acting(
            &RuntimeContext::new(),
            ActingInput::with_results(
                vec![compact_call(
                    "call-1",
                    serde_json::json!({"summary": "hand-over record", "keep_last": 4}),
                )],
                results,
            ),
            next,
        );
        let events = drain(stream).await;
        let kinds: Vec<AgentEventType> = events.iter().map(|e| e.event_type()).collect();
        assert_eq!(
            kinds,
            vec![
                AgentEventType::ToolResultStart,
                AgentEventType::ToolResultTextDelta,
                AgentEventType::ToolResultEnd,
                AgentEventType::Custom,
            ],
            "the tool call completes before the compaction marker is announced"
        );
        assert_eq!(
            events[0]
                .data()
                .fields
                .get("tool_call_id")
                .and_then(|v| v.as_str()),
            Some("call-1")
        );
        assert_eq!(
            events[2]
                .data()
                .fields
                .get("state")
                .and_then(|v| v.as_str()),
            Some("SUCCESS")
        );
        let marker = &events[3].data().fields;
        assert_eq!(
            marker.get("kind").and_then(|v| v.as_str()),
            Some("compaction")
        );
        assert_eq!(
            marker.get("agent_id").and_then(|v| v.as_str()),
            Some("agent")
        );
        assert_eq!(
            marker.get("summary").and_then(|v| v.as_str()),
            Some("hand-over record")
        );
    }
}
