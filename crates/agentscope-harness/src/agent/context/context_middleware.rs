//! The middleware that puts the context compiler on the real model-call path.
//!
//! **Retired in part:** the budget pass is gone. The compiler assembles the request but no
//! longer estimates its size or refuses it against a preset window; context size is judged from
//! the provider-reported `input_tokens` and the model compacts its own history through
//! `compact_conversation` (see [`ContextPressureMiddleware`]). The overflow-compaction fallback
//! below (`with_overflow_compaction` / [`ContextOverflowCompaction`]) is kept for reference but
//! is no longer wired by `HarnessAgent`, so `overflow` stays `None` in every built agent.
//!
//! `ReActAgent` builds every reasoning request through `MiddlewareChain::wrap_model_call`, so
//! this is the last point where the request can still be assembled from material. Registering
//! the compiler here (rather than duplicating it inside the agent) keeps a single compiler and
//! a single manifest.
//!
//! [`ContextPressureMiddleware`]: crate::agent::middleware::ContextPressureMiddleware

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::message::{Msg, MsgRole};
use agentscope_core::middleware::{EventStream, ExtensionPoint, Middleware, ModelCallInput, Next};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
use futures::stream::BoxStream;
use futures::StreamExt;

use super::builder::{BudgetExceeded, ContextPipeline, PrepareOutcome};
use super::item::ContextPurpose;
use super::policy::ContextManifest;
use super::source::ContextRequest;
use crate::agent::memory::compaction::{
    CompactionConfig, CompactionMetrics, ConversationCompactor,
};
use crate::agent::middleware::conversation_compaction::compaction_event;
use crate::filesystem::Filesystem;

/// In-band build-outcome event name, mirroring Java
/// `ModelRequestPreparer.BUILD_EVENT_NAME`.
///
/// One event is emitted per prepared request, including the rejected ones: a rejection happens
/// before any provider call, so the event is the only way an observer can see *that* the
/// request was refused and why.
pub const BUILD_EVENT_NAME: &str = "context_build";

/// Builds the `context_build` `Custom` event.
///
/// The manifest is included whenever compilation produced one (the rejected over-budget case
/// carries the manifest that overflowed), so a consumer can attribute the outcome to the exact
/// material set. Mirrors Java `ModelRequestPreparer#emitBuild`.
fn build_event(
    agent_id: &str,
    call_id: &str,
    purpose: ContextPurpose,
    status: &str,
    manifest: Option<&ContextManifest>,
    error_type: Option<&str>,
) -> agentscope_core::event::AgentEvent {
    let mut fields = serde_json::Map::new();
    fields.insert("kind".to_string(), serde_json::json!(BUILD_EVENT_NAME));
    fields.insert("agent_id".to_string(), serde_json::json!(agent_id));
    fields.insert("model_call_id".to_string(), serde_json::json!(call_id));
    fields.insert("purpose".to_string(), serde_json::json!(purpose.as_str()));
    fields.insert("status".to_string(), serde_json::json!(status));
    if let Some(manifest) = manifest {
        if let Ok(value) = serde_json::to_value(manifest) {
            fields.insert("context_manifest".to_string(), value);
        }
    }
    // Exception text can contain source content, so only the failure class is recorded.
    if let Some(error_type) = error_type {
        fields.insert("error_type".to_string(), serde_json::json!(error_type));
    }
    agentscope_core::event::AgentEvent::with_fields(
        agentscope_core::event::AgentEventType::Custom,
        fields,
    )
}

/// Configuration of the budget-overflow fallback.
///
/// When the compiled request exceeds the model budget, the middleware compacts the
/// conversation with this compactor and retries instead of failing the model call.
#[derive(Clone)]
pub struct ContextOverflowCompaction {
    pub compactor: Arc<ConversationCompactor>,
    pub config: CompactionConfig,
    /// Scoped workspace filesystem used to offload excess inline images while compacting.
    ///
    /// Set through [`ContextMiddleware::with_overflow_filesystem`]; `None` when a host wires the
    /// overflow fallback without one (excess images are then replaced by a notice only).
    pub filesystem: Option<Arc<dyn Filesystem>>,
}

/// The result of a budget-overflow compaction.
struct OverflowCompacted {
    /// Messages to compile again (`[system…] + [summary] + preserved tail`).
    messages: Vec<Msg>,
    /// The summary text announced to the client.
    summary: String,
    /// Quantified outcome for the in-band compaction event.
    metrics: CompactionMetrics,
}

/// How many compaction passes one over-budget model call may chain.
///
/// One pass is not always enough: a pass preserves the configured tail, so a history whose
/// tail is still oversized needs another pass over the shortened history. A pass that removes
/// no planned message is never repeated, and three passes bound the work (keep tail → compact
/// the shorter history → summary-only last resort).
const MAX_OVERFLOW_COMPACTION_ROUNDS: usize = 3;

/// The number of messages compaction is allowed to remove from a request.
///
/// The system message is fixed material: it survives every pass, so counting it would make a
/// pass that folded the whole conversation into the summary look like no progress at all.
fn planned_message_count(messages: &[Msg]) -> usize {
    messages
        .iter()
        .filter(|message| message.role != MsgRole::System)
        .count()
}

/// Whether a model failure is the provider rejecting the request as too long.
///
/// The local budget check only catches what it can predict: the provider tokenizer, the
/// reserved output and gateway-side limits can disagree with the estimate, and
/// `context_length_exceeded` is then the only warning the agent gets. Providers do not share
/// one message, so both the structured classification (available when the failure came back as
/// an HTTP error) and the rendered text are consulted.
fn is_context_length_error(error: &crate::Error) -> bool {
    if agentscope_extensions_model::ModelError::from_core(error).is_some_and(|classified| {
        classified.kind == agentscope_extensions_model::ErrorKind::ContextLength
    }) {
        return true;
    }
    const MARKERS: [&str; 6] = [
        "context_length",
        "context length",
        "maximum context",
        "max context",
        "too many tokens",
        "prompt is too long",
    ];
    let rendered = error.to_string().to_ascii_lowercase();
    MARKERS.iter().any(|marker| rendered.contains(marker))
}

/// The forced compaction a provider-side context-length rejection triggers.
///
/// It carries everything the local-budget fallback uses, because the retry happens where no
/// agent state is reachable: inside the model call itself.
struct ContextLengthRetry {
    overflow: ContextOverflowCompaction,
    state: Option<Arc<std::sync::Mutex<agentscope_core::state::AgentState>>>,
    recorder: Option<Arc<agentscope_core::journal::InvocationRecorder>>,
    ctx: RuntimeContext,
    delta_tx: Option<
        futures::channel::mpsc::UnboundedSender<
            agentscope_core::error::Result<agentscope_core::event::AgentEvent>,
        >,
    >,
    agent_id: String,
    session_id: String,
    /// At most one forced compaction per model call: a second rejection is surfaced as-is
    /// instead of compacting again.
    retried: AtomicBool,
}

/// A stream that yields exactly the given failure once.
fn failed_stream(error: crate::Error) -> BoxStream<'static, crate::Result<ChatResponse>> {
    let failed: crate::Result<ChatResponse> = Err(error);
    Box::pin(futures::stream::once(async move { failed }))
}

/// Runs one model attempt and, when the provider rejects it as over its context window,
/// force-compacts the conversation once and dispatches the compacted request again.
///
/// The second attempt is forwarded verbatim: if it fails too, its error is the one the caller
/// sees, because compaction has already done everything it can.
async fn retry_after_context_length<'a>(
    inner: &'a Arc<dyn Model>,
    retry: &'a ContextLengthRetry,
    messages: Vec<Msg>,
    tools: Vec<ToolSchema>,
    options: GenerateOptions,
) -> BoxStream<'a, crate::Result<ChatResponse>> {
    let mut attempt = inner.stream(messages.clone(), tools.clone(), options.clone());
    let error = match attempt.next().await {
        Some(Err(error)) if is_context_length_error(&error) => error,
        // A failure after the first chunk is not retried: the consumer already rendered what
        // came before it, and a replay would duplicate that prefix.
        Some(first) => {
            return Box::pin(futures::stream::once(async move { first }).chain(attempt));
        }
        None => return Box::pin(futures::stream::empty::<crate::Result<ChatResponse>>()),
    };
    drop(attempt);

    if retry.retried.swap(true, Ordering::Relaxed) {
        return failed_stream(error);
    }
    tracing::warn!(
        agent = %retry.agent_id,
        session = %retry.session_id,
        %error,
        "the provider rejected the request as over its context length; force-compacting and retrying once"
    );
    let Some(compacted) = compact_overflow(
        retry.state.clone(),
        &messages,
        &retry.overflow,
        &retry.agent_id,
        &retry.session_id,
        retry.recorder.as_ref(),
        // summary_only: false, force: true — the provider's rejection is the trigger, so the
        // throttles of the proactive path must not skip it.
        false,
        true,
        &retry.ctx,
    )
    .await
    else {
        return failed_stream(error);
    };
    // Announce it in-band like the local-budget fallback, so the shrink is visible.
    if let Some(tx) = &retry.delta_tx {
        let _ = tx.unbounded_send(Ok(compaction_event(
            &retry.agent_id,
            &compacted.summary,
            Some(&compacted.metrics),
        )));
    }
    Box::pin(inner.stream(compacted.messages, tools, options))
}

/// A model that turns a provider-side context-length rejection into one forced compaction and
/// one retry.
///
/// `Next` is a `FnOnce`, so the middleware cannot call its continuation twice; wrapping the
/// model is what reaches both the non-streaming `call` path and the streaming `stream_events`
/// path, since both dispatch through `Model::stream`.
struct ContextLengthRetryingModel {
    inner: Arc<dyn Model>,
    retry: Arc<ContextLengthRetry>,
}

impl Model for ContextLengthRetryingModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, crate::Result<ChatResponse>> {
        Box::pin(
            futures::stream::once(retry_after_context_length(
                &self.inner,
                &self.retry,
                messages,
                tools,
                options,
            ))
            .flatten(),
        )
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn provider_name(&self) -> &str {
        self.inner.provider_name()
    }

    fn tool_search_mode(&self) -> agentscope_core::model::ToolSearchMode {
        self.inner.tool_search_mode()
    }

    fn supports_native_structured_output(&self) -> bool {
        self.inner.supports_native_structured_output()
    }

    fn supports_native_structured_output_with_tools(&self) -> bool {
        self.inner.supports_native_structured_output_with_tools()
    }

    fn supports_tool_choice_specific(&self) -> bool {
        self.inner.supports_tool_choice_specific()
    }

    fn context_window_size(&self) -> usize {
        self.inner.context_window_size()
    }

    fn max_output_tokens(&self) -> usize {
        self.inner.max_output_tokens()
    }

    fn descriptor(&self) -> Option<&agentscope_core::model::ModelDescriptor> {
        self.inner.descriptor()
    }
}

/// Wraps `model` with the context-length retry, when a compactor is installed.
fn with_context_length_retry(
    model: Arc<dyn Model>,
    retry: Option<&Arc<ContextLengthRetry>>,
) -> Arc<dyn Model> {
    match retry {
        Some(retry) => Arc::new(ContextLengthRetryingModel {
            inner: model,
            retry: Arc::clone(retry),
        }),
        None => model,
    }
}

/// Applies a [`ContextPipeline`] to every model call.
pub struct ContextMiddleware {
    pipeline: Arc<ContextPipeline>,
    overflow: Option<ContextOverflowCompaction>,
}

impl ContextMiddleware {
    /// Creates the middleware around a shared pipeline.
    pub fn new(pipeline: Arc<ContextPipeline>) -> Self {
        Self {
            pipeline,
            overflow: None,
        }
    }

    /// Installs the budget-overflow compaction fallback.
    ///
    /// **Retired (kept for reference):** `HarnessAgent` no longer calls this. The compiler does
    /// not produce a budget outcome any more, so the fallback would never run; compaction moved
    /// in-dialogue to `compact_conversation`.
    ///
    /// A reasoning request that exceeds the local budget is logged as a warning, the
    /// conversation is compacted, and the request is compiled again. This is the last
    /// line of defence: proactive compaction still runs before the model call.
    pub fn with_overflow_compaction(
        mut self,
        compactor: Arc<ConversationCompactor>,
        config: CompactionConfig,
    ) -> Self {
        self.overflow = Some(ContextOverflowCompaction {
            compactor,
            config,
            filesystem: None,
        });
        self
    }

    /// Routes inline-image offload through `filesystem` when the fallback compacts.
    ///
    /// Only takes effect after [`Self::with_overflow_compaction`] installed the fallback: without
    /// it there is no overflow compaction to cap images for, and the call is a no-op.
    ///
    /// **No caller in this workspace today.** `HarnessAgent` has retired the overflow fallback
    /// (see [`Self::with_overflow_compaction`]), so on that path `filesystem` stays `None` and
    /// `max_images` stays dormant; the active path for `max_images` is `HarnessAgent::compact_now`,
    /// which hands its workspace filesystem to `context_images::cap_images` directly. This hook
    /// is kept for hosts that install the fallback themselves and for parity with Java
    /// `ContextImageOffloader`, and should be called right after `with_overflow_compaction`.
    pub fn with_overflow_filesystem(mut self, filesystem: Arc<dyn Filesystem>) -> Self {
        if let Some(overflow) = &mut self.overflow {
            overflow.filesystem = Some(filesystem);
        }
        self
    }

    /// The wrapped pipeline.
    pub fn pipeline(&self) -> &Arc<ContextPipeline> {
        &self.pipeline
    }
}

impl std::fmt::Debug for ContextMiddleware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextMiddleware")
            .field("overflow_compaction", &self.overflow.is_some())
            .finish_non_exhaustive()
    }
}

impl Middleware for ContextMiddleware {
    fn on_model_call(
        &self,
        ctx: &RuntimeContext,
        input: ModelCallInput,
        next: Next<ModelCallInput>,
    ) -> EventStream {
        // Every request routed through this chain is a reasoning preparation: auxiliary
        // (summary) calls use their own path and are compiled with `ContextPurpose::Summary`.
        let request = ContextRequest {
            agent_id: ctx.agent_id().map(str::to_string),
            user_id: ctx.user_id().map(str::to_string),
            session_id: ctx.session_id().map(str::to_string),
            call_id: uuid::Uuid::new_v4().to_string(),
            purpose: ContextPurpose::Reasoning,
            turn_date: Some(super::message_dates::resolve_turn_date(ctx)),
        };
        let pipeline = Arc::clone(&self.pipeline);
        let overflow = self.overflow.clone();
        let model = Arc::clone(&input.model);
        // The committed task snapshot travels with the call: the compiler runs here, where no
        // agent state is reachable (core publishes the snapshot before the reasoning phase).
        let task_state = ctx
            .extension::<agentscope_core::state::TaskContextState>(
                agentscope_core::middleware::TASK_CONTEXT_STATE_CONTEXT_KEY,
            )
            .map(|state| (*state).clone());
        let state = ctx.state.clone();
        let agent_id = ctx.agent_id().unwrap_or("agent").to_string();
        let session_id = ctx.session_id().unwrap_or_default().to_string();
        // The runtime context travels into the provider-rejection retry so an offload lands in
        // the same scoped workspace namespace.
        let runtime_ctx = ctx.clone();
        // A recorder attached by the session scheduler makes the fallback compaction's
        // `compaction/start` and `compaction/end` durable session facts.
        let recorder = ctx.extension::<agentscope_core::journal::InvocationRecorder>(
            agentscope_core::journal::RECORDER_CONTEXT_KEY,
        );
        // The agent-level stream merges fine-grained events from this channel, so the
        // fallback can announce its compaction to the ACP client just like the
        // proactive `on_agent` path does.
        let delta_tx = ctx.delta_tx.clone();
        let ModelCallInput {
            messages,
            tools,
            options,
            model: _,
        } = input;

        let fut = async move {
            // Every terminal build outcome is announced in-band, including a rejection that
            // happens before any provider call (Java `ModelRequestPreparer.prepareObserved`).
            let emit = |event: agentscope_core::event::AgentEvent| {
                if let Some(tx) = &delta_tx {
                    let _ = tx.unbounded_send(Ok(event));
                }
            };
            // A provider can still reject a request the local budget accepted, so the model that
            // travels downstream carries the forced-compaction retry. One handle is shared by
            // both exits that dispatch the model, which is what keeps the retry single-shot.
            let retry = overflow.as_ref().map(|overflow| {
                Arc::new(ContextLengthRetry {
                    overflow: overflow.clone(),
                    state: state.clone(),
                    ctx: runtime_ctx.clone(),
                    recorder: recorder.clone(),
                    delta_tx: delta_tx.clone(),
                    agent_id: agent_id.clone(),
                    session_id: session_id.clone(),
                    retried: AtomicBool::new(false),
                })
            });
            let first = pipeline
                .prepare_with_task_outcome(
                    Arc::clone(&model),
                    request.clone(),
                    messages.clone(),
                    tools.clone(),
                    options.clone(),
                    task_state.as_ref(),
                )
                .await;
            let overflow_info: BudgetExceeded = match first {
                // The continuation receives the compiled request, never the original one.
                Ok(PrepareOutcome::Prepared(prepared)) => {
                    emit(build_event(
                        &agent_id,
                        &request.call_id,
                        request.purpose,
                        "passed",
                        Some(&prepared.manifest),
                        None,
                    ));
                    return next(ModelCallInput::new(
                        prepared.messages,
                        prepared.tools,
                        prepared.options,
                        with_context_length_retry(model, retry.as_ref()),
                    ));
                }
                Ok(PrepareOutcome::BudgetExceeded(info)) => info,
                Err(error) => {
                    emit(build_event(
                        &agent_id,
                        &request.call_id,
                        request.purpose,
                        "failed",
                        None,
                        Some("ContextError"),
                    ));
                    return Box::pin(futures::stream::once(async move { Err(error) }))
                        as EventStream;
                }
            };

            // The local budget miss is recoverable: log it as a warning (the ACP log
            // file) and compact instead of turning it into the agent's terminal error.
            tracing::warn!(
                agent = %agent_id,
                session = %session_id,
                detail = %overflow_info,
                "model input exceeds the local budget; compacting the conversation and retrying"
            );

            let Some(overflow) = overflow else {
                tracing::warn!(
                    agent = %agent_id,
                    session = %session_id,
                    "no compaction fallback is configured; surfacing the local budget failure"
                );
                emit(build_event(
                    &agent_id,
                    &request.call_id,
                    request.purpose,
                    "failed",
                    Some(&overflow_info.manifest),
                    Some("BudgetExceeded"),
                ));
                let error = overflow_info.into_error();
                return Box::pin(futures::stream::once(async move { Err(error) })) as EventStream;
            };

            let mut last_info = overflow_info;
            // The most recent successfully compacted conversation. If even the shortest form
            // still exceeds the preset window, it is sent best effort instead of failing the
            // turn: the preset may be narrower than the provider's real limit.
            let mut last_compacted: Option<Vec<Msg>> = None;
            // Compact until the request fits, the strategy declines, or a pass stops shrinking
            // the conversation. A single pass keeps the configured tail, so a history whose tail
            // is still oversized needs another pass over the shortened history; repeating a pass
            // that freed nothing cannot help, so it escalates to a summary-only history once.
            let mut planned = messages.clone();
            let mut summary_only = false;
            for round in 0..MAX_OVERFLOW_COMPACTION_ROUNDS {
                let before = planned_message_count(&planned);
                let Some(compacted) = compact_overflow(
                    state.clone(),
                    &planned,
                    &overflow,
                    &agent_id,
                    &session_id,
                    recorder.as_ref(),
                    summary_only,
                    false,
                    &runtime_ctx,
                )
                .await
                else {
                    if summary_only {
                        break;
                    }
                    summary_only = true;
                    continue;
                };

                // Announce the compaction in-band so the ACP layer can translate it into a
                // capability-gated `compaction_update`. Without this, an overflow compaction
                // would shrink the context invisibly.
                if let Some(tx) = &delta_tx {
                    let _ = tx.unbounded_send(Ok(compaction_event(
                        &agent_id,
                        &compacted.summary,
                        Some(&compacted.metrics),
                    )));
                }

                let progressed = planned_message_count(&compacted.messages) < before;
                let retry_request = ContextRequest {
                    call_id: uuid::Uuid::new_v4().to_string(),
                    ..request.clone()
                };
                let retry_call_id = retry_request.call_id.clone();
                let retried = compacted.messages.clone();
                last_compacted = Some(retried.clone());
                match pipeline
                    .prepare_with_task_outcome(
                        Arc::clone(&model),
                        retry_request,
                        retried,
                        tools.clone(),
                        options.clone(),
                        task_state.as_ref(),
                    )
                    .await
                {
                    Ok(PrepareOutcome::Prepared(prepared)) => {
                        emit(build_event(
                            &agent_id,
                            &retry_call_id,
                            request.purpose,
                            "passed",
                            Some(&prepared.manifest),
                            None,
                        ));
                        return next(ModelCallInput::new(
                            prepared.messages,
                            prepared.tools,
                            prepared.options,
                            with_context_length_retry(model, retry.as_ref()),
                        ));
                    }
                    Ok(PrepareOutcome::BudgetExceeded(info)) => {
                        tracing::warn!(
                            agent = %agent_id,
                            session = %session_id,
                            detail = %info,
                            round,
                            summary_only,
                            "model input is still over budget after compaction"
                        );
                        last_info = info;
                    }
                    Err(error) => {
                        emit(build_event(
                            &agent_id,
                            &request.call_id,
                            request.purpose,
                            "failed",
                            None,
                            Some("ContextError"),
                        ));
                        return Box::pin(futures::stream::once(async move { Err(error) }))
                            as EventStream;
                    }
                }

                if !progressed {
                    if summary_only {
                        break;
                    }
                    summary_only = true;
                }
                planned = compacted.messages;
            }

            // Compaction ran and produced a shorter conversation, but the preset window still
            // says it does not fit. The preset is a guess (an unknown model keeps the default
            // window), so the compacted request is sent best effort and the provider decides.
            // A genuine overflow returns as a context-length rejection, which already triggers
            // one forced compaction and one retry.
            if let Some(compacted) = last_compacted {
                tracing::warn!(
                    agent = %agent_id,
                    session = %session_id,
                    estimated = last_info.estimated,
                    limit = last_info.limit,
                    "sending the compacted conversation above the preset budget; the provider decides"
                );
                let retry_request = ContextRequest {
                    call_id: uuid::Uuid::new_v4().to_string(),
                    ..request.clone()
                };
                let retry_call_id = retry_request.call_id.clone();
                return match pipeline
                    .prepare_best_effort(
                        Arc::clone(&model),
                        retry_request,
                        compacted,
                        tools,
                        options,
                        task_state.as_ref(),
                    )
                    .await
                {
                    Ok(prepared) => {
                        // `status` stays the two-valued build outcome; the manifest carries
                        // why the request was sent anyway (`budget_exceeded_best_effort`).
                        emit(build_event(
                            &agent_id,
                            &retry_call_id,
                            request.purpose,
                            "passed",
                            Some(&prepared.manifest),
                            None,
                        ));
                        next(ModelCallInput::new(
                            prepared.messages,
                            prepared.tools,
                            prepared.options,
                            with_context_length_retry(model, retry.as_ref()),
                        ))
                    }
                    Err(error) => {
                        emit(build_event(
                            &agent_id,
                            &retry_call_id,
                            request.purpose,
                            "failed",
                            None,
                            Some("ContextError"),
                        ));
                        Box::pin(futures::stream::once(async move { Err(error) })) as EventStream
                    }
                };
            }

            tracing::warn!(
                agent = %agent_id,
                session = %session_id,
                "conversation compaction could not free enough context; surfacing the budget failure"
            );
            emit(build_event(
                &agent_id,
                &request.call_id,
                request.purpose,
                "failed",
                Some(&last_info.manifest),
                Some("BudgetExceeded"),
            ));
            let error = last_info.into_error();
            Box::pin(futures::stream::once(async move { Err(error) })) as EventStream
        };
        Box::pin(futures::stream::once(fut).flatten())
    }

    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnModelCall]
    }
}

/// Compacts the conversation after a local budget miss.
///
/// The history that is compacted is the request actually being compiled, not a snapshot of
/// the shared state: `on_reasoning` middlewares (tool-result eviction) may already have
/// rewritten it, and the retry must not resurrect what they removed. When the call runs
/// inside an agent the compacted history is also written back to the shared state, so the
/// next iteration and the next turn start from it; an ad-hoc call without shared state is
/// compacted locally for the retry only. `force` bypasses the compaction throttles, for a
/// provider that already rejected the request as too long. Returns the messages to compile
/// again, or `None` when no compaction could free context.
#[allow(clippy::too_many_arguments)]
async fn compact_overflow(
    state: Option<Arc<std::sync::Mutex<agentscope_core::state::AgentState>>>,
    messages: &[Msg],
    overflow: &ContextOverflowCompaction,
    agent_id: &str,
    session_id: &str,
    recorder: Option<&Arc<agentscope_core::journal::InvocationRecorder>>,
    summary_only: bool,
    force: bool,
    ctx: &RuntimeContext,
) -> Option<OverflowCompacted> {
    let history: Vec<Msg> = messages
        .iter()
        .filter(|message| message.role != MsgRole::System)
        .cloned()
        .collect();
    // The session id still comes from the durable state when one is attached; ad-hoc calls
    // fall back to the runtime context.
    let effective_session = match &state {
        Some(state) => state.lock().unwrap().session_id().to_string(),
        None => session_id.to_string(),
    };
    if history.is_empty() {
        return None;
    }

    // First keep the configured tail. If even that does not bound the result (the tail
    // itself is oversized), the caller retries with a summary-only history.
    let mut config = overflow.config.clone();
    config.trigger_messages = 1;
    config.trigger_tokens = 0;
    if summary_only {
        config.keep_messages = 0;
        config.keep_tokens = 0;
    } else {
        config.keep_messages = config.keep_messages.min(history.len().saturating_sub(1));
    }
    // Cap inline images before the compactor chooses what to preserve or summarize. This
    // runs only on the budget-overflow / provider-rejection compaction paths, never on a
    // regular model call; a continued history keeps its untouched images when no compaction
    // result is produced.
    let history = match (&overflow.filesystem, config.max_images) {
        (Some(filesystem), max_images) if max_images > 0 => {
            crate::agent::memory::context_images::cap_images(
                &history,
                max_images,
                Some(filesystem),
                ctx,
            )
            .await
        }
        _ => history,
    };

    // A forced compaction skips the trigger: the provider already rejected the request, so a
    // history below the local thresholds must not be left untouched.
    let outcome = if force {
        overflow
            .compactor
            .compact_forced_with_metrics_observed_at(
                history,
                &config,
                agent_id,
                &effective_session,
                recorder,
                None,
                Some(super::message_dates::resolve_turn_date(ctx)),
            )
            .await
    } else {
        overflow
            .compactor
            .compact_if_needed_with_metrics_observed_at(
                history,
                &config,
                agent_id,
                &effective_session,
                recorder,
                None,
                Some(super::message_dates::resolve_turn_date(ctx)),
            )
            .await
    };
    match outcome {
        Ok((Some(compacted), metrics)) => {
            tracing::info!(
                agent = %agent_id,
                session = %effective_session,
                status = metrics.status.as_str(),
                before_count = metrics.before_msg_count,
                after_count = metrics.after_msg_count.unwrap_or(0),
                summary_only,
                force,
                "conversation compacted to fit the request"
            );
            // The retained tail's usage was produced against the old prefix; the next
            // request must not anchor on it.
            let compacted = crate::agent::context::strip_provider_usage(compacted);
            let summary = compacted
                .first()
                .map(|message| message.text_content())
                .unwrap_or_default();
            if let Some(state) = &state {
                let mut guard = state.lock().unwrap();
                let system: Vec<Msg> = guard
                    .context()
                    .iter()
                    .filter(|message| message.role == MsgRole::System)
                    .cloned()
                    .collect();
                let mut new_context = system;
                new_context.extend(compacted.iter().cloned());
                *guard.context_mut() = new_context;
            }
            let mut retry: Vec<Msg> = messages
                .iter()
                .filter(|message| message.role == MsgRole::System)
                .cloned()
                .collect();
            retry.extend(compacted);
            Some(OverflowCompacted {
                messages: retry,
                summary,
                metrics,
            })
        }
        Ok((None, _)) => None,
        Err(error) => {
            tracing::warn!(
                agent = %agent_id,
                session = %effective_session,
                %error,
                "conversation compaction failed while resolving a local budget miss"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use agentscope_core::message::Msg;
    use agentscope_core::middleware::MiddlewareChain;
    use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
    use futures::stream::BoxStream;
    use futures::StreamExt;

    use super::super::builder::ContextPipelineConfig;
    use super::super::item::ContextBlock;
    use super::super::policy::{ApproximateEstimator, ContextPolicy};
    use super::super::source::{ContextSource, ContextSourceOptions, ContextSources};
    use super::*;

    struct StubModel {
        window: usize,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Model for StubModel {
        fn stream(
            &self,
            messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, crate::Result<ChatResponse>> {
            let rendered: Vec<String> = messages.iter().map(|m| m.text_content()).collect();
            self.seen.lock().unwrap().extend(rendered);
            Box::pin(futures::stream::empty())
        }

        fn model_name(&self) -> &str {
            "stub"
        }

        fn context_window_size(&self) -> usize {
            self.window
        }
    }

    struct FixedSource(Vec<ContextBlock>);

    #[async_trait::async_trait]
    impl ContextSource for FixedSource {
        async fn load(&self, _request: &ContextRequest) -> crate::Result<Vec<ContextBlock>> {
            Ok(self.0.clone())
        }
    }

    /// A pipeline with an instruction and (optionally) one runtime source.
    fn pipeline(with_source: bool) -> Arc<ContextPipeline> {
        let mut sources = ContextSources::empty()
            .with_instruction("policy", "preserve the public API")
            .unwrap();
        if with_source {
            sources = sources
                .with_source(
                    "biz",
                    Arc::new(FixedSource(vec![ContextBlock::runtime(
                        "status",
                        "Change 42 under review",
                    )
                    .unwrap()])),
                    ContextSourceOptions::default(),
                )
                .unwrap();
        }
        Arc::new(ContextPipeline::new(ContextPipelineConfig {
            sources,
            policy: ContextPolicy::new(0, 0, 0, Arc::new(ApproximateEstimator), Arc::new(|_| {})),
            ..ContextPipelineConfig::default()
        }))
    }

    /// Drives the real entry point: `MiddlewareChain::wrap_model_call`.
    async fn run(
        middleware: ContextMiddleware,
        model: Arc<dyn Model>,
        messages: Vec<Msg>,
    ) -> Vec<crate::Result<agentscope_core::event::AgentEvent>> {
        let ctx = RuntimeContext::new()
            .with_user_id("alice")
            .with_session_id("s1")
            .with_agent_id("agent");
        run_with_ctx(middleware, model, messages, ctx).await
    }

    /// Same as [`run`] with a caller-supplied runtime context (for shared state).
    async fn run_with_ctx(
        middleware: ContextMiddleware,
        model: Arc<dyn Model>,
        messages: Vec<Msg>,
        ctx: RuntimeContext,
    ) -> Vec<crate::Result<agentscope_core::event::AgentEvent>> {
        run_chain(vec![Box::new(middleware)], model, messages, ctx).await
    }

    /// Drives a chain of middlewares (outermost first) over the final model call.
    async fn run_chain(
        middlewares: Vec<Box<dyn Middleware>>,
        model: Arc<dyn Model>,
        messages: Vec<Msg>,
        ctx: RuntimeContext,
    ) -> Vec<crate::Result<agentscope_core::event::AgentEvent>> {
        let mut chain = MiddlewareChain::new();
        for middleware in middlewares {
            chain.add(middleware);
        }
        let input = ModelCallInput::new(messages, Vec::new(), GenerateOptions::default(), model);
        let core: Next<ModelCallInput> = Box::new(|input: ModelCallInput| -> EventStream {
            let model = Arc::clone(&input.model);
            let fut = async move {
                let mut stream = model.stream(input.messages, input.tools, input.options);
                while let Some(item) = stream.next().await {
                    let _ = item?;
                }
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            };
            Box::pin(futures::stream::once(fut))
        });
        let stream = chain.wrap_model_call(ctx, input, core);
        stream.collect().await
    }

    #[tokio::test]
    async fn the_compiled_request_reaches_the_model() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 128_000,
            seen: Arc::clone(&seen),
        });
        let events = run(
            ContextMiddleware::new(pipeline(true)),
            model,
            vec![Msg::user("investigate")],
        )
        .await;
        assert!(events.iter().all(|event| event.is_ok()));

        let rendered: String = seen.lock().unwrap().join("\n");
        // The instruction, the runtime material and the conversation all reach the provider.
        assert!(rendered.contains("preserve the public API"), "{rendered}");
        assert!(rendered.contains("Change 42 under review"), "{rendered}");
        assert!(rendered.contains("investigate"), "{rendered}");
    }

    #[tokio::test]
    #[ignore = "retired: the local budget pass no longer refuses a request"]
    async fn a_budget_failure_surfaces_instead_of_calling_the_model() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 10,
            seen: Arc::clone(&seen),
        });
        let events = run(
            ContextMiddleware::new(pipeline(true)),
            model,
            vec![Msg::user("investigate")],
        )
        .await;
        // The instruction cannot be evicted, so preparation fails and no model call happens.
        assert!(events.iter().any(|event| event.is_err()));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_prepared_request_announces_one_context_build() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 128_000,
            seen: Arc::clone(&seen),
        });
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext::new()
            .with_user_id("alice")
            .with_session_id("s1")
            .with_agent_id("agent");
        let ctx = RuntimeContext {
            delta_tx: Some(delta_tx),
            ..ctx
        };

        let events = run_with_ctx(
            ContextMiddleware::new(pipeline(true)),
            model,
            vec![Msg::user("investigate")],
            ctx,
        )
        .await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        let build = delta_rx
            .try_next()
            .expect("the channel stays open")
            .expect("one build event")
            .expect("ok event");
        let fields = &build.data().fields;
        assert_eq!(fields["kind"], serde_json::json!("context_build"));
        assert_eq!(fields["status"], serde_json::json!("passed"));
        assert_eq!(fields["purpose"], serde_json::json!("REASONING"));
        assert_eq!(fields["agent_id"], serde_json::json!("agent"));
        assert!(
            fields["model_call_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "{fields:?}"
        );
        assert!(
            fields["context_manifest"].is_object(),
            "the manifest travels with the build: {fields:?}"
        );
        assert!(fields.get("error_type").is_none());
        // Exactly one outcome per prepared request.
        assert!(matches!(delta_rx.try_next(), Ok(None)));
        // The compiled request still reached the provider.
        assert!(!seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "retired: the local budget pass no longer refuses a request"]
    async fn a_rejected_request_announces_a_failed_build_and_never_calls_the_model() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 10,
            seen: Arc::clone(&seen),
        });
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext::new()
            .with_user_id("alice")
            .with_session_id("s1")
            .with_agent_id("agent");
        let ctx = RuntimeContext {
            delta_tx: Some(delta_tx),
            ..ctx
        };

        let events = run_with_ctx(
            ContextMiddleware::new(pipeline(true)),
            model,
            vec![Msg::user("investigate")],
            ctx,
        )
        .await;
        assert!(events.iter().any(|event| event.is_err()));
        // The rejection happens before any provider call, so the event is the only trace.
        assert!(seen.lock().unwrap().is_empty());

        let build = delta_rx
            .try_next()
            .expect("the channel stays open")
            .expect("one build event")
            .expect("ok event");
        let fields = &build.data().fields;
        assert_eq!(fields["kind"], serde_json::json!("context_build"));
        assert_eq!(fields["status"], serde_json::json!("failed"));
        assert_eq!(fields["error_type"], serde_json::json!("BudgetExceeded"));
        assert!(
            fields["context_manifest"].is_object(),
            "the overflowing manifest is reported: {fields:?}"
        );
        assert!(matches!(delta_rx.try_next(), Ok(None)));
    }

    #[tokio::test]
    #[ignore = "retired: overflow compaction is no longer wired"]
    async fn a_budget_overflow_compacts_the_state_and_retries() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 1_000,
            seen: Arc::clone(&seen),
        });

        // A long history that cannot fit the 1k window. The first message is the one
        // compaction must summarize away.
        let state = Arc::new(Mutex::new(agentscope_core::state::AgentState::default()));
        {
            let mut guard = state.lock().unwrap();
            for i in 0..6 {
                guard
                    .context_mut()
                    .push(Msg::user(format!("turn {i}: {}", "x".repeat(1_200))));
            }
        }
        // The reasoning request carries the accumulated state history (as `ReActAgent`
        // assembles it); it cannot fit the 1k window.
        let messages = state.lock().unwrap().context().to_vec();
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext::new()
            .with_user_id("alice")
            .with_session_id("s1")
            .with_agent_id("agent");
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            delta_tx: Some(delta_tx),
            ..ctx
        };

        let compactor = Arc::new(ConversationCompactor::new(None));
        let middleware = ContextMiddleware::new(pipeline(false)).with_overflow_compaction(
            compactor,
            CompactionConfig::builder()
                .keep_messages(1)
                .keep_tokens(0)
                .build(),
        );
        let events = run_with_ctx(middleware, model, messages, ctx).await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        // The ACP layer receives the compaction marker as an in-band event.
        let marker = delta_rx
            .next()
            .await
            .expect("compaction marker")
            .expect("ok event");
        assert_eq!(
            marker.data().fields.get("kind").and_then(|v| v.as_str()),
            Some("compaction"),
            "{marker:?}"
        );

        // The model received the summary plus the preserved tail, not the original history.
        let rendered = seen.lock().unwrap().join("\n");
        assert!(rendered.contains("summary unavailable"), "{rendered}");
        assert!(rendered.contains("turn 5:"), "{rendered}");
        assert!(!rendered.contains("turn 0:"), "{rendered}");

        // The durable state was rewritten too: the next iteration starts compacted.
        let guard = state.lock().unwrap();
        assert!(guard.context().len() <= 2, "{:?}", guard.context().len());
    }

    #[test]
    fn the_middleware_only_participates_at_the_model_call_point() {
        let middleware = ContextMiddleware::new(pipeline(false));
        assert_eq!(
            middleware.active_points(),
            vec![ExtensionPoint::OnModelCall]
        );
        // The instruction is registered even without a dynamic source.
        assert!(!middleware.pipeline().sources().is_empty());
    }

    /// A model that answers with a text reply, so tests can drive the real agent loop.
    struct AnsweringStubModel {
        window: usize,
        requests: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Model for AnsweringStubModel {
        fn stream(
            &self,
            messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, crate::Result<ChatResponse>> {
            self.requests
                .lock()
                .unwrap()
                .push(messages.iter().map(|m| m.text_content()).collect());
            let response = ChatResponse::builder()
                .content(vec![agentscope_core::message::ContentBlock::Text(
                    agentscope_core::message::TextBlock::new("ack"),
                )])
                .build();
            Box::pin(futures::stream::once(async move { Ok(response) }))
        }

        fn model_name(&self) -> &str {
            "answering-stub"
        }

        fn context_window_size(&self) -> usize {
            self.window
        }
    }

    /// An outer model-call middleware that rewrites the request without touching the shared
    /// state — the shape `ToolResultEvictionMiddleware` produces at the reasoning boundary.
    struct DropFromRequest(&'static str);

    impl Middleware for DropFromRequest {
        fn on_model_call(
            &self,
            _ctx: &RuntimeContext,
            mut input: ModelCallInput,
            next: Next<ModelCallInput>,
        ) -> EventStream {
            input
                .messages
                .retain(|message| !message.text_content().contains(self.0));
            next(input)
        }

        fn active_points(&self) -> Vec<ExtensionPoint> {
            vec![ExtensionPoint::OnModelCall]
        }
    }

    #[tokio::test]
    #[ignore = "retired: overflow compaction is no longer wired"]
    async fn the_fallback_compacts_the_request_it_was_handed() {
        // The shared state still carries every message, but an earlier middleware already
        // dropped one from the request. Compacting the state snapshot would resurrect it in
        // the retried request (oversized again, and reintroducing content the agent evicted).
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 1_000,
            seen: Arc::clone(&seen),
        });

        let state = Arc::new(Mutex::new(agentscope_core::state::AgentState::default()));
        {
            let mut guard = state.lock().unwrap();
            for i in 0..5 {
                guard
                    .context_mut()
                    .push(Msg::user(format!("turn {i}: {}", "x".repeat(1_200))));
            }
            guard
                .context_mut()
                .push(Msg::user(format!("PRUNED-TAIL: {}", "x".repeat(1_200))));
        }
        let messages: Vec<Msg> = state
            .lock()
            .unwrap()
            .context()
            .iter()
            .filter(|message| !message.text_content().contains("PRUNED-TAIL"))
            .cloned()
            .collect();
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            ..RuntimeContext::new()
                .with_user_id("alice")
                .with_session_id("s1")
                .with_agent_id("agent")
        };

        let middleware = ContextMiddleware::new(pipeline(false)).with_overflow_compaction(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .keep_messages(1)
                .keep_tokens(0)
                .build(),
        );
        let events = run_chain(
            vec![
                Box::new(DropFromRequest("PRUNED-TAIL")),
                Box::new(middleware),
            ],
            model,
            messages,
            ctx,
        )
        .await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        let rendered = seen.lock().unwrap().join("\n");
        assert!(rendered.contains("summary unavailable"), "{rendered}");
        assert!(rendered.contains("turn 4:"), "{rendered}");
        assert!(
            !rendered.contains("PRUNED-TAIL"),
            "the retry must not resurrect a message the request already dropped: {rendered}"
        );
    }

    #[tokio::test]
    #[ignore = "retired: overflow compaction is no longer wired"]
    async fn the_agent_keeps_the_current_turn_and_persists_the_compaction() {
        // Reproduction of the real path: prior turns already exceed the window, and the
        // question of *this* turn is the tail compaction must preserve. The loop runs on a
        // private state clone, so this only holds if the loop hands the conversation over
        // before the model call and takes the rewrite back afterwards.
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(AnsweringStubModel {
            window: 1_000,
            requests: Arc::clone(&requests),
        });

        let mut seeded = agentscope_core::state::AgentState::default();
        for i in 0..6 {
            seeded
                .context_mut()
                .push(Msg::user(format!("turn {i}: {}", "x".repeat(1_200))));
        }

        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(
            ContextMiddleware::new(pipeline(false)).with_overflow_compaction(
                Arc::new(ConversationCompactor::new(None)),
                CompactionConfig::builder()
                    .keep_messages(1)
                    .keep_tokens(0)
                    .build(),
            ),
        ));
        let agent = agentscope_core::agent::ReActAgent::builder()
            .name("overflow-e2e")
            .model(model)
            .middleware_chain(chain)
            .state(seeded)
            .build()
            .unwrap();
        let state = agent.state_handle();

        agent
            .call(vec![Msg::user("CURRENT QUESTION")])
            .await
            .expect("the retried request must succeed");

        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 1, "one compaction, one retried model call");
            let rendered = requests[0].join("\n");
            assert!(rendered.contains("CURRENT QUESTION"), "{rendered}");
            assert!(rendered.contains("summary unavailable"), "{rendered}");
            assert!(!rendered.contains("turn 0:"), "{rendered}");
        }

        // The rewrite was taken back: the customary end-of-turn commit must not restore the
        // oversized history, and the next turn must not recompact from scratch.
        {
            let guard = state.lock().unwrap();
            let persisted: String = guard
                .context()
                .iter()
                .map(|message| message.text_content())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(persisted.contains("summary unavailable"), "{persisted}");
            assert!(!persisted.contains("turn 0:"), "{persisted}");
        }

        agent
            .call(vec![Msg::user("SECOND QUESTION")])
            .await
            .expect("the second turn must succeed");
        let requests = requests.lock().unwrap();
        let last = requests.last().unwrap().join("\n");
        assert!(last.contains("SECOND QUESTION"), "{last}");
        assert!(last.contains("summary unavailable"), "{last}");
        assert!(
            !last.contains("turn 0:"),
            "the compacted history must be what the next turn starts from: {last}"
        );
    }

    #[tokio::test]
    #[ignore = "retired: overflow compaction is no longer wired"]
    async fn an_over_budget_request_is_compacted_until_it_fits() {
        // One pass keeps the configured tail, and that tail alone can still be oversized. The
        // middleware must compact again over the shortened history instead of sending the
        // request that the local budget already refused.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 1_500,
            seen: Arc::clone(&seen),
        });

        let state = Arc::new(Mutex::new(agentscope_core::state::AgentState::default()));
        {
            let mut guard = state.lock().unwrap();
            for i in 0..10 {
                guard
                    .context_mut()
                    .push(Msg::user(format!("turn {i}: {}", "x".repeat(2_000))));
            }
        }
        let messages = state.lock().unwrap().context().to_vec();
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            delta_tx: Some(delta_tx),
            ..RuntimeContext::new()
                .with_user_id("alice")
                .with_session_id("s1")
                .with_agent_id("agent")
        };

        let middleware = ContextMiddleware::new(pipeline(false)).with_overflow_compaction(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .keep_messages(4)
                .keep_tokens(0)
                .build(),
        );
        let events = run_with_ctx(middleware, model, messages, ctx).await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        // Every pass is announced, so the count tells how many were needed.
        let mut compactions = 0;
        while let Ok(Some(item)) = delta_rx.try_next() {
            let event = item.expect("ok event");
            if event.data().fields.get("kind").and_then(|v| v.as_str()) == Some("compaction") {
                compactions += 1;
            }
        }
        assert!(
            compactions >= 2,
            "the history needed more than one pass, saw {compactions}"
        );

        // The request that reached the provider is no longer the original history: the
        // middleware compacted again over the shortened history instead of sending what the
        // local budget already refused (#1740).
        let requests = seen.lock().unwrap();
        let last = requests
            .last()
            .expect("a request reached the provider")
            .clone();
        assert!(!last.contains("turn 0:"), "{last}");
    }

    /// A model that rejects the first request as over its context window and answers once the
    /// conversation was compacted — the provider-side overflow the local budget missed.
    struct ContextLengthRejectingModel {
        requests: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Model for ContextLengthRejectingModel {
        fn stream(
            &self,
            messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, crate::Result<ChatResponse>> {
            let rendered: Vec<String> = messages.iter().map(|m| m.text_content()).collect();
            let compacted = rendered
                .iter()
                .any(|text| text.contains("summary unavailable"));
            self.requests.lock().unwrap().push(rendered);
            if compacted {
                let response = ChatResponse::builder()
                    .content(vec![agentscope_core::message::ContentBlock::Text(
                        agentscope_core::message::TextBlock::new("ack"),
                    )])
                    .build();
                Box::pin(futures::stream::once(async move { Ok(response) }))
            } else {
                Box::pin(futures::stream::once(async move {
                    let failure: crate::Result<ChatResponse> =
                        Err(agentscope_core::error::Error::HttpStatus {
                            status: 400,
                            message: "context_length_exceeded: your prompt is too long".into(),
                        });
                    failure
                }))
            }
        }

        fn model_name(&self) -> &str {
            "rejecting-stub"
        }

        fn context_window_size(&self) -> usize {
            128_000
        }
    }

    #[tokio::test]
    async fn a_provider_context_length_rejection_compacts_once_and_retries() {
        // The provider rejects a request the local budget accepted: the only recovery is a
        // forced compaction followed by one retry, on the model path itself.
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(ContextLengthRejectingModel {
            requests: Arc::clone(&requests),
        });
        let state = Arc::new(Mutex::new(agentscope_core::state::AgentState::default()));
        {
            let mut guard = state.lock().unwrap();
            for i in 0..6 {
                guard
                    .context_mut()
                    .push(Msg::user(format!("turn {i}: {}", "x".repeat(1_200))));
            }
        }
        let messages = state.lock().unwrap().context().to_vec();
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            delta_tx: Some(delta_tx),
            ..RuntimeContext::new()
                .with_user_id("alice")
                .with_session_id("s1")
                .with_agent_id("agent")
        };

        let middleware = ContextMiddleware::new(pipeline(false)).with_overflow_compaction(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .keep_messages(1)
                .keep_tokens(0)
                .build(),
        );
        let events = run_with_ctx(middleware, model, messages, ctx).await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "the rejected request and one retry");
        let retried = requests[1].join("\n");
        assert!(retried.contains("summary unavailable"), "{retried}");
        assert!(retried.contains("turn 5:"), "{retried}");
        assert!(!retried.contains("turn 0:"), "{retried}");

        // The forced compaction is announced in-band, like the local-budget fallback.
        let mut compactions = 0;
        while let Ok(Some(item)) = delta_rx.try_next() {
            let event = item.expect("ok event");
            if event.data().fields.get("kind").and_then(|v| v.as_str()) == Some("compaction") {
                compactions += 1;
            }
        }
        assert_eq!(compactions, 1, "one forced compaction, announced once");
    }

    #[tokio::test]
    #[ignore = "retired: the local budget pass no longer refuses a request"]
    async fn a_compacted_conversation_above_the_preset_window_is_sent_anyway() {
        // The window is a preset, not a measurement: this one (10 tokens) cannot even hold the
        // compaction summary. Compaction still runs, and when even the shortest form does not
        // fit the compacted request is sent best effort instead of failing the turn: the
        // provider decides, and a real overflow comes back as a context-length rejection.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model: Arc<dyn Model> = Arc::new(StubModel {
            window: 10,
            seen: Arc::clone(&seen),
        });
        let history = vec![
            Msg::user(format!("turn 0: {}", "x".repeat(400))),
            Msg::user(format!("turn 1: {}", "x".repeat(400))),
        ];
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext {
            delta_tx: Some(delta_tx),
            ..RuntimeContext::new()
                .with_user_id("alice")
                .with_session_id("s1")
                .with_agent_id("agent")
        };

        let middleware = ContextMiddleware::new(pipeline(false)).with_overflow_compaction(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .keep_messages(0)
                .keep_tokens(0)
                .build(),
        );
        let events = run_with_ctx(middleware, model, history, ctx).await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        // The model was called with the compacted history, not the oversized original.
        let rendered = seen.lock().unwrap().join("\n");
        assert!(rendered.contains("summary unavailable"), "{rendered}");
        assert!(!rendered.contains("turn 0:"), "{rendered}");

        let mut validations = Vec::new();
        while let Ok(Some(item)) = delta_rx.try_next() {
            let event = item.expect("ok event");
            let fields = &event.data().fields;
            if fields.get("kind").and_then(|v| v.as_str()) == Some(BUILD_EVENT_NAME) {
                validations.push(
                    fields["context_manifest"]["validation"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
        }
        assert_eq!(
            validations.last().map(String::as_str),
            Some("budget_exceeded_best_effort"),
            "{validations:?}"
        );
    }
}
