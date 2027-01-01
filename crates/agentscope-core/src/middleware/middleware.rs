//! Middleware trait and chain for intercepting agent execution.
use std::sync::Arc;

use async_trait::async_trait;

use super::active_points::ActivePointsResolver;
use super::final_answer::{FinalAnswerDecision, FinalAnswerInput};
use super::input::{ActingInput, AgentInput, EventStream, ModelCallInput, ReasoningInput};
use crate::agent::RuntimeContext;
use crate::message::Msg;

/// A boxed continuation for the next middleware or core logic.
pub type Next<T> = Box<dyn FnOnce(T) -> EventStream + Send>;

/// Middleware provides interception at key execution points (onion pattern).
///
/// # HARD CONSTRAINT — every implementation must be prompt-cache safe
///
/// A provider caches a request as its longest common token prefix. An implementation that
/// rewrites, reorders, inserts into, or drops a message that is already part of the
/// conversation prefix invalidates every cached token after the mutation point; touching
/// `messages[0]` (the system prompt) invalidates the whole request.
///
/// Therefore, at `on_reasoning` / `on_model_call`:
/// - append evolving state at the **tail** with [`super::append_state_reminder`];
/// - never rebuild the system prompt or edit an already-sent message;
/// - only budget-driven rewrites (compaction, eviction) may touch history, and each one is a
///   deliberate, one-off cache reset.
///
/// This is a project-level invariant, not a style preference. When in doubt: append, never edit.
#[async_trait]
pub trait Middleware: Send + Sync {
    /// Execution priority, mirroring Java `MiddlewareBase.order()`. Higher values run
    /// earlier (closer to the outside of the onion). Ties keep registration order.
    fn order(&self) -> i32 {
        1
    }

    /// Type-erased view for framework code that must recognise a concrete middleware
    /// (`instanceof` in Java, e.g. a chain-level check that only one dynamic-skill
    /// instance carries tool-only repositories). Default `None`: participants stay opaque.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Intercepts the entire agent invocation.
    fn on_agent(
        &self,
        _ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        next(input)
    }

    /// Intercepts the reasoning (model-call) phase.
    fn on_reasoning(
        &self,
        _ctx: &RuntimeContext,
        input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        next(input)
    }

    /// Notified with the assistant message one reasoning step produced.
    ///
    /// Runs right after the (middleware-wrapped) model call returns and before the
    /// loop decides whether to act, so it sees exactly what the model emitted for
    /// this iteration — after any `on_reasoning`/`on_model_call` rewrite. It is a
    /// **notification only** (no `next` delegation): the message cannot be
    /// rewritten, and failed reasoning steps do not fire it. Mirrors Java
    /// `PostReasoningEvent#getReasoningMessage()`; the default is a no-op.
    async fn on_reasoning_result(&self, _ctx: &RuntimeContext, _message: &Msg) {}

    /// Intercepts the tool-call execution phase.
    fn on_acting(
        &self,
        _ctx: &RuntimeContext,
        input: ActingInput,
        next: Next<ActingInput>,
    ) -> EventStream {
        next(input)
    }

    /// Intercepts the raw model API call.
    fn on_model_call(
        &self,
        _ctx: &RuntimeContext,
        input: ModelCallInput,
        next: Next<ModelCallInput>,
    ) -> EventStream {
        next(input)
    }

    /// Rewrites the structured-output (`response_format`) request right before the model call
    /// it belongs to.
    ///
    /// A transformer (no `next` delegation), like [`Middleware::on_pre_call`]: the middleware
    /// sees the format the caller requested — `None` when the call is unconstrained — and may
    /// replace it, clear it, or leave it untouched. It runs once per reasoning step, before
    /// the request is built, so a rewrite reaches the provider. This is the framework-level
    /// `format` interception point a tracer wraps (`Tracer.callFormat`): telemetry records the
    /// format request/response here instead of depending on the host to call its wrapper.
    async fn on_format(
        &self,
        _ctx: &RuntimeContext,
        _format: &mut Option<crate::formatter::ResponseFormat>,
    ) {
    }

    /// Transforms the request-scoped system prompt (pipeline pattern).
    ///
    /// Runs once per call, after `on_agent` has supplied any request-scoped system
    /// material and before the prompt is frozen for the reasoning loop. Mirrors
    /// Java `MiddlewareBase.onSystemPrompt` / `ReActAgent.seedSystemMsg`; it is not
    /// invoked once per reasoning iteration.
    async fn on_system_prompt(&self, _ctx: &RuntimeContext, current_prompt: String) -> String {
        current_prompt
    }

    /// Async pre-call hook with the full restored state snapshot and the call input.
    ///
    /// Runs once per call after the call-scoped `AgentState` is bound and after the
    /// system-prompt transformer chain has produced its current value. Mirrors Java
    /// `PreCallEvent`: middlewares can inspect the restored history plus the input
    /// messages and append request-scoped system material before the prompt is frozen.
    async fn on_pre_call(
        &self,
        _ctx: &RuntimeContext,
        _state: &mut crate::state::AgentState,
        _input_messages: &[Msg],
        _system_prompt: &mut String,
    ) {
    }

    /// Notified once per call as soon as the call-scoped `AgentState` is bound to
    /// the runtime context, before the input enters the pipeline.
    ///
    /// This is the window the other hooks miss: `on_agent` is too early (the state
    /// is not yet bound) and `on_reasoning`/`on_acting` are too late. It enables
    /// session bootstrapping, state-driven decisions and per-session auditing.
    ///
    /// A pure notification (no `next` delegation): it may mutate `state`, but a
    /// panic/exception propagates to the caller unchanged. It may also rewrite the
    /// call's input in place — the messages handed to the agent for this call only;
    /// the frozen system prompt and the restored history are not in this list (see
    /// [`super::input_dedup::InputDedupMiddleware`]). Mirrors Java
    /// `MiddlewareBase.onAgentStateReady`; the default is a no-op.
    fn on_agent_state_ready(
        &self,
        _ctx: &RuntimeContext,
        _state: &mut crate::state::AgentState,
        _input_messages: &mut Vec<crate::message::Msg>,
    ) {
    }

    /// Decides what becomes this call's final answer (the "gate" hook).
    ///
    /// Consulted only when this middleware explicitly declares
    /// [`ExtensionPoint::OnFinalAnswer`] in [`Middleware::active_points`]; that point is
    /// excluded from the default participation set because participating switches the call
    /// to certified delivery (mirrors Java, where a gate is recognized only when the class
    /// factually implements the hook). Returning `None` counts as a plain
    /// [`FinalAnswerDecision::Accept`]. A decision breaking the role rules (a replacement
    /// must be `Assistant`, retry feedback must be `User`) fails the call closed.
    ///
    /// This hook is unrelated to [`super::FinalAnswerFilterMiddleware`], which is an
    /// `OnReasoning` stream filter (see [`super::final_answer_filter`]).
    async fn on_final_answer(
        &self,
        _ctx: &RuntimeContext,
        _input: FinalAnswerInput,
    ) -> Option<FinalAnswerDecision> {
        None
    }

    /// The extension points where this middleware is active.
    ///
    /// This is a **participation switch**, not a statement about which methods are
    /// overridden: a point declared active but not overridden simply runs its
    /// default (pass-through / no-op), and a point omitted is never invoked — even
    /// if overridden. The default is active at every point except
    /// [`ExtensionPoint::OnFinalAnswer`] (an opt-in gate point; declaring it switches the
    /// call to certified delivery) and any points added in future releases, so middlewares
    /// that do not override this keep today's behaviour. An empty set disables the
    /// middleware at every point while keeping its registration.
    ///
    /// Every implementation should declare exactly the points its hooks cover. Java's
    /// `MiddlewareBase.activePoints()` returns `null` by default and then infers the
    /// points from the hook methods the class implements (dropping `ON_FINAL_ANSWER` from a
    /// declaration whose class does not implement it); Rust cannot inspect which hook
    /// methods a type overrides, so the default keeps every point except `OnFinalAnswer`
    /// instead — a gate must declare `OnFinalAnswer` explicitly.
    ///
    /// Activation is decided once, when the agent's middleware chain is built; a
    /// later change to the returned set has no effect on an already-built agent.
    /// Mirrors Java `MiddlewareBase.activePoints()`.
    fn active_points(&self) -> Vec<ExtensionPoint> {
        ExtensionPoint::ALL
            .iter()
            .copied()
            .filter(|point| *point != ExtensionPoint::OnFinalAnswer)
            .collect()
    }
}

/// The middleware extension points, mirroring Java `MiddlewareBase.ExtensionPoint`.
///
/// Used by [`Middleware::active_points`] to declare participation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtensionPoint {
    OnAgent,
    OnReasoning,
    /// `Middleware::on_reasoning_result` — a produced reasoning message (Java
    /// `PostReasoningEvent`).
    OnReasoningResult,
    OnActing,
    OnModelCall,
    /// `Middleware::on_format` — the structured-output request (Java `Tracer.callFormat`'s
    /// framework-level interception point).
    OnFormat,
    OnSystemPrompt,
    OnPreCall,
    OnAgentStateReady,
    /// `Middleware::on_final_answer` — the final-answer gate (Java `ON_FINAL_ANSWER`).
    /// Excluded from the default [`Middleware::active_points`]; a gate declares it.
    OnFinalAnswer,
}

impl ExtensionPoint {
    /// Every extension point, in declaration order.
    pub const ALL: [ExtensionPoint; 10] = [
        ExtensionPoint::OnAgent,
        ExtensionPoint::OnReasoning,
        ExtensionPoint::OnReasoningResult,
        ExtensionPoint::OnActing,
        ExtensionPoint::OnModelCall,
        ExtensionPoint::OnFormat,
        ExtensionPoint::OnSystemPrompt,
        ExtensionPoint::OnPreCall,
        ExtensionPoint::OnAgentStateReady,
        ExtensionPoint::OnFinalAnswer,
    ];

    /// Number of extension points, i.e. the length of [`ExtensionPoint::ALL`].
    pub const COUNT: usize = Self::ALL.len();

    /// Position of this point in [`ExtensionPoint::ALL`], used to index the per-point
    /// participant table.
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Participants of every extension point, indexed by [`ExtensionPoint::index`].
///
/// Points without participants hold an empty bucket.
pub type PointParticipants = [Vec<Arc<dyn Middleware>>; ExtensionPoint::COUNT];

/// A chain of middleware executed in order (onion pattern).
///
/// Middlewares are stored behind `Arc` so the chain can be shared across calls and
/// the individual middleware references can be moved into `'static` closures.
#[derive(Clone)]
pub struct MiddlewareChain {
    middlewares: Vec<Arc<dyn Middleware>>,
    /// Participants per point, resolved whenever a middleware is added.
    ///
    /// Activation is decided once, so a middleware that changes its declaration later
    /// no longer affects a built chain (Java `ReActAgent.groupedMiddlewares`, frozen at
    /// construction).
    grouped: PointParticipants,
}

impl Default for MiddlewareChain {
    fn default() -> Self {
        Self::new()
    }
}

impl MiddlewareChain {
    /// Creates an empty middleware chain.
    pub fn new() -> Self {
        Self {
            middlewares: Vec::new(),
            grouped: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Adds a middleware to the chain, keeping the chain sorted by descending
    /// [`Middleware::order`]. `sort_by` is stable, so equal priorities retain
    /// registration order (Java `Comparator.comparingInt(order).reversed()`).
    pub fn add(&mut self, mw: Box<dyn Middleware>) {
        self.add_arc(Arc::from(mw));
    }

    /// Adds an already-`Arc`-wrapped middleware to the chain.
    ///
    /// Useful when a middleware must also be shared elsewhere (e.g. a lazy tool
    /// holding the same `Arc`) — avoids cloning the concrete type (嵌入式优化).
    pub fn add_arc(&mut self, mw: Arc<dyn Middleware>) {
        self.middlewares.push(mw);
        self.sort_by_order();
        self.grouped = ActivePointsResolver::group_by_point(&self.middlewares);
    }

    fn sort_by_order(&mut self) {
        self.middlewares.sort_by(|a, b| b.order().cmp(&a.order()));
    }

    /// Returns the number of middlewares in the chain.
    pub fn len(&self) -> usize {
        self.middlewares.len()
    }

    /// Whether the chain is empty.
    pub fn is_empty(&self) -> bool {
        self.middlewares.is_empty()
    }

    /// The middlewares participating in the given extension point, in priority order
    /// (higher [`Middleware::order`] first; ties keep registration order).
    ///
    /// A middleware participates when its [`Middleware::active_points`] contains
    /// `point`; the grouping was resolved when the middleware was added, so an
    /// already-built chain ignores later declaration changes. Points with no
    /// participants yield an empty slice, which lets the caller skip building a
    /// wrapper layer entirely (Java `activePoints()`).
    pub fn participants(&self, point: ExtensionPoint) -> Vec<&Arc<dyn Middleware>> {
        self.grouped[point.index()].iter().collect()
    }

    /// Runs the async pre-call hooks with the full restored state snapshot.
    pub async fn notify_pre_call(
        &self,
        ctx: &RuntimeContext,
        state: &mut crate::state::AgentState,
        input_messages: &[Msg],
        system_prompt: &mut String,
    ) {
        for mw in self.participants(ExtensionPoint::OnPreCall) {
            mw.on_pre_call(ctx, state, input_messages, system_prompt)
                .await;
        }
    }

    /// Notifies every participating middleware that this call's `AgentState` is
    /// ready, in priority order.
    ///
    /// Mirrors Java `ReActAgent.beforeAgentExecution`: invoked once per call right
    /// after the call-scoped state is bound, before the input enters the pipeline.
    /// A middleware's panic propagates unchanged and the remaining participants are
    /// not invoked (Java: "a consumer exception propagates ... and the remaining
    /// consumers are not invoked").
    ///
    /// `input_messages` is the call's input only; a middleware may replace its
    /// contents in place so the later participants and the agent observe the rewrite.
    pub fn notify_agent_state_ready(
        &self,
        ctx: &RuntimeContext,
        state: &mut crate::state::AgentState,
        input_messages: &mut Vec<crate::message::Msg>,
    ) {
        for mw in self.participants(ExtensionPoint::OnAgentStateReady) {
            mw.on_agent_state_ready(ctx, state, input_messages);
        }
    }

    /// Notifies every participating middleware of a produced reasoning message.
    ///
    /// Mirrors Java `PostReasoningEvent`: called once per reasoning iteration with
    /// the assistant message the model (or `on_reasoning`) produced. Notification
    /// only — the message is borrowed, so it cannot be rewritten.
    pub async fn notify_reasoning_result(&self, ctx: &RuntimeContext, message: &Msg) {
        for mw in self.participants(ExtensionPoint::OnReasoningResult) {
            mw.on_reasoning_result(ctx, message).await;
        }
    }

    /// Applies the chain's format transformers in order, skipping middlewares that do not
    /// participate in `OnFormat`.
    ///
    /// Called by the reasoning phase immediately before the model request is built, so a
    /// rewrite lands in the provider call it belongs to.
    pub async fn apply_format(
        &self,
        ctx: &RuntimeContext,
        format: &mut Option<crate::formatter::ResponseFormat>,
    ) {
        for mw in self.participants(ExtensionPoint::OnFormat) {
            mw.on_format(ctx, format).await;
        }
    }

    /// Applies the chain's system-prompt transformers in order, skipping
    /// middlewares that do not participate in `OnSystemPrompt`.
    ///
    /// Called once per agent call by `ReActAgent`; callers must freeze the result
    /// rather than re-running the chain for every reasoning step.
    pub async fn apply_system_prompt(&self, ctx: &RuntimeContext, mut prompt: String) -> String {
        for mw in self.participants(ExtensionPoint::OnSystemPrompt) {
            prompt = mw.on_system_prompt(ctx, prompt).await;
        }
        prompt
    }

    /// Builds the event stream for an agent invocation, wrapping the core logic.
    pub fn wrap_agent(
        &self,
        ctx: RuntimeContext,
        input: AgentInput,
        core: Box<dyn FnOnce(AgentInput) -> EventStream + Send>,
    ) -> EventStream {
        let participants: Vec<Arc<dyn Middleware>> = self
            .participants(ExtensionPoint::OnAgent)
            .into_iter()
            .map(Arc::clone)
            .collect();
        let mut pipeline: Next<AgentInput> = Box::new(core);
        for mw in participants.into_iter().rev() {
            let prev = pipeline;
            let ctx = ctx.clone();
            pipeline = Box::new(move |input| mw.on_agent(&ctx, input, prev));
        }
        pipeline(input)
    }

    /// Builds the event stream for the reasoning (model-call) phase.
    pub fn wrap_reasoning(
        &self,
        ctx: RuntimeContext,
        input: ReasoningInput,
        core: Box<dyn FnOnce(ReasoningInput) -> EventStream + Send>,
    ) -> EventStream {
        let participants: Vec<Arc<dyn Middleware>> = self
            .participants(ExtensionPoint::OnReasoning)
            .into_iter()
            .map(Arc::clone)
            .collect();
        let mut pipeline: Next<ReasoningInput> = Box::new(core);
        for mw in participants.into_iter().rev() {
            let prev = pipeline;
            let ctx = ctx.clone();
            pipeline = Box::new(move |input| mw.on_reasoning(&ctx, input, prev));
        }
        pipeline(input)
    }

    /// Builds the event stream for the acting (tool-call execution) phase.
    pub fn wrap_acting(
        &self,
        ctx: RuntimeContext,
        input: ActingInput,
        core: Box<dyn FnOnce(ActingInput) -> EventStream + Send>,
    ) -> EventStream {
        let participants: Vec<Arc<dyn Middleware>> = self
            .participants(ExtensionPoint::OnActing)
            .into_iter()
            .map(Arc::clone)
            .collect();
        let mut pipeline: Next<ActingInput> = Box::new(core);
        for mw in participants.into_iter().rev() {
            let prev = pipeline;
            let ctx = ctx.clone();
            pipeline = Box::new(move |input| mw.on_acting(&ctx, input, prev));
        }
        pipeline(input)
    }

    /// Builds the event stream for the raw model API call.
    pub fn wrap_model_call(
        &self,
        ctx: RuntimeContext,
        input: ModelCallInput,
        core: Box<dyn FnOnce(ModelCallInput) -> EventStream + Send>,
    ) -> EventStream {
        let participants: Vec<Arc<dyn Middleware>> = self
            .participants(ExtensionPoint::OnModelCall)
            .into_iter()
            .map(Arc::clone)
            .collect();
        let mut pipeline: Next<ModelCallInput> = Box::new(core);
        for mw in participants.into_iter().rev() {
            let prev = pipeline;
            let ctx = ctx.clone();
            pipeline = Box::new(move |input| mw.on_model_call(&ctx, input, prev));
        }
        pipeline(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ordered(i32);

    impl Middleware for Ordered {
        fn order(&self) -> i32 {
            self.0
        }
    }

    #[test]
    fn every_point_is_indexed_by_its_declaration_order() {
        // `PointParticipants` is indexed by `ExtensionPoint::index`, so the enum's
        // declaration order must stay in sync with `ExtensionPoint::ALL`.
        let indexes: Vec<usize> = ExtensionPoint::ALL
            .iter()
            .map(|point| point.index())
            .collect();
        assert_eq!(indexes, (0..ExtensionPoint::COUNT).collect::<Vec<_>>());
    }

    /// Declares nothing and overrides no hook.
    struct Undeclared;

    impl Middleware for Undeclared {}

    /// Implements only the final-answer hook and declares nothing: the default
    /// participation set must keep it out of the gate.
    struct UndeclaredGate;

    #[async_trait::async_trait]
    impl Middleware for UndeclaredGate {
        async fn on_final_answer(
            &self,
            _ctx: &RuntimeContext,
            _input: FinalAnswerInput,
        ) -> Option<FinalAnswerDecision> {
            Some(FinalAnswerDecision::Retry(Vec::new()))
        }
    }

    #[test]
    fn the_default_participation_excludes_the_final_answer_gate() {
        // `ALL` lists the point, but the trait default drops it (R3): an undeclared
        // middleware — even one overriding `on_final_answer` — never becomes a gate.
        assert!(ExtensionPoint::ALL.contains(&ExtensionPoint::OnFinalAnswer));
        let default_points = ActivePointsResolver::resolve(&Undeclared);
        assert!(!default_points.contains(&ExtensionPoint::OnFinalAnswer));
        assert_eq!(
            default_points,
            ExtensionPoint::ALL
                .iter()
                .copied()
                .filter(|point| *point != ExtensionPoint::OnFinalAnswer)
                .collect::<Vec<_>>()
        );
        assert!(!ActivePointsResolver::resolve(&UndeclaredGate)
            .contains(&ExtensionPoint::OnFinalAnswer));
    }

    #[test]
    fn middleware_chain_sorts_by_descending_order() {
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(Ordered(0)));
        chain.add(Box::new(Ordered(2)));
        chain.add(Box::new(Ordered(1)));
        chain.add(Box::new(Ordered(2)));

        let orders: Vec<i32> = chain
            .participants(ExtensionPoint::OnAgent)
            .into_iter()
            .map(|middleware| middleware.order())
            .collect();
        assert_eq!(orders, vec![2, 2, 1, 0]);
    }

    /// Records the reasoning messages it is notified about.
    struct ReasoningResultRecorder {
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        participate: bool,
    }

    #[async_trait::async_trait]
    impl Middleware for ReasoningResultRecorder {
        async fn on_reasoning_result(&self, _ctx: &RuntimeContext, message: &Msg) {
            self.seen.lock().unwrap().push(message.text_content());
        }

        fn active_points(&self) -> Vec<ExtensionPoint> {
            if self.participate {
                vec![ExtensionPoint::OnReasoningResult]
            } else {
                Vec::new()
            }
        }
    }

    #[tokio::test]
    async fn notify_reasoning_result_reaches_participants_only() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(ReasoningResultRecorder {
            seen: std::sync::Arc::clone(&seen),
            participate: true,
        }));
        chain.add(Box::new(ReasoningResultRecorder {
            seen: std::sync::Arc::clone(&seen),
            participate: false,
        }));

        chain
            .notify_reasoning_result(&RuntimeContext::new(), &Msg::assistant("step one"))
            .await;

        // Only the participating middleware is invoked.
        assert_eq!(*seen.lock().unwrap(), vec!["step one".to_string()]);
        assert_eq!(chain.len(), 2);
    }

    /// Rewrites the format request, recording the value it was handed.
    struct FormatRewriter {
        order: i32,
        suffix: &'static str,
        seen: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
        participate: bool,
    }

    #[async_trait::async_trait]
    impl Middleware for FormatRewriter {
        fn order(&self) -> i32 {
            self.order
        }

        async fn on_format(
            &self,
            _ctx: &RuntimeContext,
            format: &mut Option<crate::formatter::ResponseFormat>,
        ) {
            self.seen
                .lock()
                .unwrap()
                .push(format.as_ref().map(|f| f.format_type.clone()));
            if let Some(format) = format {
                format.format_type = format!("{}{}", format.format_type, self.suffix);
            }
        }

        fn active_points(&self) -> Vec<ExtensionPoint> {
            if self.participate {
                vec![ExtensionPoint::OnFormat]
            } else {
                Vec::new()
            }
        }
    }

    #[tokio::test]
    async fn apply_format_rewrites_in_priority_order_for_participants_only() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(FormatRewriter {
            order: 1,
            suffix: "-inner",
            seen: std::sync::Arc::clone(&seen),
            participate: true,
        }));
        chain.add(Box::new(FormatRewriter {
            order: 5,
            suffix: "-outer",
            seen: std::sync::Arc::clone(&seen),
            participate: true,
        }));
        chain.add(Box::new(FormatRewriter {
            order: 9,
            suffix: "-skipped",
            seen: std::sync::Arc::clone(&seen),
            participate: false,
        }));

        let mut format = Some(crate::formatter::ResponseFormat {
            format_type: "json_schema".to_string(),
            json_schema: None,
        });
        chain
            .apply_format(&RuntimeContext::new(), &mut format)
            .await;

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                Some("json_schema".to_string()),
                Some("json_schema-outer".to_string())
            ]
        );
        assert_eq!(
            format.expect("a format was supplied").format_type,
            "json_schema-outer-inner"
        );
    }
}
