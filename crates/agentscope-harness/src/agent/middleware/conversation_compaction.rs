//! Conversation-compaction middleware, mirroring the Java `ConversationCompactionMiddleware`.
//!
//! **Retired (kept for reference):** the harness no longer wires this middleware into an
//! agent. Compaction now happens in-dialogue: the model writes its own hand-over record and
//! calls `compact_conversation`, which
//! [`ContextPressureMiddleware`](super::context_pressure::ContextPressureMiddleware) applies on
//! `on_acting`. This summarize-and-replace pass pays a second model call per compaction and
//! costs uncached input, so it is only constructed by hosts that ask for it explicitly.
//!
//! Runs at the start of each agent call (`on_agent`): reads the accumulated
//! non-SYSTEM history from the shared agent state, asks the [`ConversationCompactor`]
//! whether it has grown past the trigger, and if so rewrites the state with the
//! compacted `[summary] + preserved_tail` replacement. Unlike a naive sliding window,
//! the preserved tail stays verbatim so recent context (and its prefix KV-cache
//! reuse) is untouched; only the summarized prefix is replaced.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentscope_core::agent::RuntimeContext;
use agentscope_core::journal::{InvocationRecorder, RECORDER_CONTEXT_KEY};
use agentscope_core::message::{Msg, MsgRole};
use agentscope_core::middleware::{
    AgentInput, EventStream, ExtensionPoint, Middleware, Next, ReasoningInput,
};
use agentscope_core::state::AgentState;
use futures::StreamExt;

use crate::agent::memory::compaction::{
    CompactionConfig, CompactionMetrics, ConversationCompactor,
};

/// How long a failed summarization suppresses the next attempt.
///
/// Compaction runs before every reasoning step. When the summarizer is unavailable (429) or
/// stalls into the transport read timeout, an immediate per-step retry turns one slow request
/// into minutes of silence: production traces show 429 retries followed by a 133s timeout, and
/// the next step paying the same cost again before the history finally shrinks.
const COMPACTION_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

/// Middleware that compacts the accumulated conversation history before each
/// agent call when it exceeds the configured trigger.
pub struct ConversationCompactionMiddleware {
    compactor: Arc<ConversationCompactor>,
    config: CompactionConfig,
    agent_id: String,
    /// When the last summarization attempt failed; suppresses retries during downtime.
    failed_at: Arc<Mutex<Option<Instant>>>,
    /// Set by `compact_context` (or a host shortcut) to bypass the trigger on the next step.
    requested: Arc<AtomicBool>,
}

impl ConversationCompactionMiddleware {
    /// Creates a middleware with the given compactor, config and agent id.
    pub fn new(
        compactor: Arc<ConversationCompactor>,
        config: CompactionConfig,
        agent_id: impl Into<String>,
    ) -> Self {
        Self {
            compactor,
            config,
            agent_id: agent_id.into(),
            failed_at: Arc::new(Mutex::new(None)),
            requested: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Handle a caller (the `compact_context` tool, or a host shortcut such as `/compact`)
    /// uses to request a compaction that ignores the configured trigger.
    ///
    /// The request is consumed by the next step that actually attempts a compaction, so a
    /// request made during the acting phase survives until the next reasoning step.
    pub fn request_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.requested)
    }

    /// The compactor that summarizes this run.
    ///
    /// A model pinned on the run context (the model that actually serves the conversation)
    /// wins over the build-time compactor model, mirroring Java `CompactionMiddleware`
    /// resolving `react.getModel(ctx)` instead of the agent's default instance, so the summary
    /// follows the model serving the conversation instead of the build-time default. Rust has
    /// no dedicated compaction-model setting (`CompactionConfig` carries no model field), so
    /// Java's "dedicated model outranks the effective model" level does not exist here yet.
    fn run_compactor(&self, ctx: &RuntimeContext) -> Arc<ConversationCompactor> {
        match ctx.pinned_model() {
            Some(model) => Arc::new(ConversationCompactor::with_model(model)),
            None => Arc::clone(&self.compactor),
        }
    }

    /// Convenience constructor using the agent's primary model for summarization.
    pub fn with_model(
        model: Arc<dyn agentscope_core::model::Model>,
        config: CompactionConfig,
        agent_id: impl Into<String>,
    ) -> Self {
        Self::new(
            Arc::new(ConversationCompactor::with_model(model)),
            config,
            agent_id,
        )
    }
}

/// One completed compaction.
struct CompactedConversation {
    /// `[summary] + preserved_tail`.
    replacement: Vec<Msg>,
    /// Summary text announced to the client.
    summary: String,
    /// Quantified outcome for the durable and in-band facts.
    metrics: CompactionMetrics,
}

/// Whether a failed summarization attempt is still inside the retry cooldown.
fn cooling_down(failed_at: &Mutex<Option<Instant>>) -> bool {
    let guard = failed_at
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .map(|at| at.elapsed() < COMPACTION_FAILURE_COOLDOWN)
        .unwrap_or(false)
}

fn record_failure(failed_at: &Mutex<Option<Instant>>) {
    *failed_at
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
}

/// Turns a requested compaction into an unconditional one.
///
/// A request bypasses the token/message trigger but keeps `keep_messages`: the point of a
/// requested compaction is to shrink the prefix, not to drop the messages the user is
/// still working with. A history shorter than the preserved tail therefore stays as it is.
fn forcing_compaction(config: &CompactionConfig) -> CompactionConfig {
    let mut config = config.clone();
    config.trigger_messages = 1;
    config.trigger_tokens = 0;
    config
}

/// Reads, compacts and rewrites the shared conversation history.
///
/// `history_override` lets the per-iteration path compact exactly the history that is
/// about to be sent (after earlier `on_reasoning` rewrites) instead of re-reading the
/// unmodified state. `Ok(None)` means nothing was compacted, `Err(())` means the
/// summarizer failed and the original history was kept.
async fn compact_conversation(
    state: Arc<Mutex<AgentState>>,
    recorder: Option<Arc<InvocationRecorder>>,
    compactor: Arc<ConversationCompactor>,
    config: CompactionConfig,
    agent_id: String,
    history_override: Option<Vec<Msg>>,
    observed_tokens: Option<usize>,
    turn_date: chrono::NaiveDate,
) -> Result<Option<CompactedConversation>, ()> {
    let (history, system, session_id) = {
        let guard = state.lock().unwrap();
        let history = match history_override {
            Some(history) => history,
            None => guard
                .context()
                .iter()
                .filter(|message| message.role != MsgRole::System)
                .cloned()
                .collect(),
        };
        let system: Vec<Msg> = guard
            .context()
            .iter()
            .filter(|message| message.role == MsgRole::System)
            .cloned()
            .collect();
        (history, system, guard.session_id().to_string())
    };
    if history.is_empty() {
        return Ok(None);
    }

    let (replacement, metrics) = match compactor
        .compact_if_needed_with_metrics_observed_at(
            history,
            &config,
            &agent_id,
            &session_id,
            recorder.as_ref(),
            observed_tokens,
            Some(turn_date),
        )
        .await
    {
        Ok((Some(replacement), metrics)) => (replacement, metrics),
        Ok((None, _)) => return Ok(None),
        Err(error) => {
            tracing::warn!(
                agent = %agent_id,
                error = %error,
                "conversation compaction failed; keeping full history"
            );
            return Err(());
        }
    };

    // The retained tail's usage records were produced against the old (pre-summary)
    // prefix. Anchoring on them would count a request the provider never saw.
    let mut replacement = crate::agent::context::strip_provider_usage(replacement);
    let summary = replacement
        .first()
        .map(|message| message.text_content())
        .unwrap_or_default();
    // One durable snapshot: compaction is the only place task state enters history, so the
    // todo list survives the receipts the summary replaced without being re-injected later.
    if let Some(snapshot) = {
        let guard = state.lock().unwrap();
        agentscope_core::middleware::snapshot_message(&guard.tasks_context)
    } {
        replacement.push(snapshot);
    }
    {
        let mut guard = state.lock().unwrap();
        let mut new_context = system;
        new_context.extend(replacement.iter().cloned());
        *guard.context_mut() = new_context;
    }
    tracing::debug!(
        agent = %agent_id,
        observed_tokens = observed_tokens.unwrap_or(0),
        trigger_tokens = config.trigger_tokens,
        "conversation compacted"
    );
    Ok(Some(CompactedConversation {
        replacement,
        summary,
        metrics,
    }))
}

impl Middleware for ConversationCompactionMiddleware {
    fn on_agent(
        &self,
        ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        // No shared state handle (ad-hoc context) -> nothing to compact.
        let Some(state) = ctx.state.clone() else {
            return next(input);
        };
        let compactor = self.run_compactor(ctx);
        let config = self.config.clone();
        let agent_id = self.agent_id.clone();
        let model_name = compactor.model_name().map(str::to_string);
        // A recorder attached by the session scheduler makes `compaction/start` and
        // `compaction/end` durable session facts instead of only an in-band marker.
        let recorder = ctx.extension::<InvocationRecorder>(RECORDER_CONTEXT_KEY);
        let failed_at = Arc::clone(&self.failed_at);
        let requested = Arc::clone(&self.requested);
        let turn_date = crate::agent::context::resolve_turn_date(ctx);

        let fut = async move {
            // A summarizer outage must not be paid again on every step. The request is left
            // set so it survives the cooldown instead of being silently dropped.
            if cooling_down(&failed_at) {
                return next(input);
            }
            let forced = requested.swap(false, Ordering::SeqCst);
            // The provider's latest `input_tokens` is the authority; only the messages
            // appended after that reply are locally estimated.
            let (history, observed_tokens) = {
                let guard = state.lock().unwrap();
                let history: Vec<Msg> = guard
                    .context()
                    .iter()
                    .filter(|message| message.role != MsgRole::System)
                    .cloned()
                    .collect();
                let usage =
                    crate::agent::context::context_usage(&history, &[], model_name.as_deref());
                (history, (usage.tokens > 0).then_some(usage.tokens as usize))
            };
            // A history under the trigger is not an attempt: skip it entirely. Invoking the
            // compactor anyway would journal `compaction/start` (whose payload is the whole
            // conversation) on every single step for a compaction that cannot happen.
            if !forced && !compactor.needs_compaction(&history, &config, observed_tokens) {
                return next(input);
            }
            let config = if forced {
                tracing::debug!(agent = %agent_id, "compaction requested; ignoring the trigger");
                forcing_compaction(&config)
            } else {
                config
            };
            match compact_conversation(
                state,
                recorder,
                compactor,
                config,
                agent_id.clone(),
                Some(history),
                observed_tokens,
                turn_date,
            )
            .await
            {
                Ok(Some(compacted)) => {
                    // Announce the compaction in-band so the ACP layer can translate it
                    // into a capability-gated `compaction_update` session notification.
                    let event =
                        compaction_event(&agent_id, &compacted.summary, Some(&compacted.metrics));
                    futures::stream::once(async move { Ok(event) })
                        .chain(next(input))
                        .boxed()
                }
                Ok(None) => next(input),
                Err(()) => {
                    record_failure(&failed_at);
                    next(input)
                }
            }
        };
        Box::pin(futures::stream::once(fut).flatten())
    }

    /// Compacts before every reasoning step, not only once per turn.
    ///
    /// A long autonomous turn (ACP runs `max_iters = 9999`) can cross the model budget
    /// between two `on_agent` hooks. This hook keeps the threshold check on the real
    /// per-step history and rewrites the same input the model is about to receive, so
    /// compaction happens *before* a request is compiled instead of after it overflows.
    fn on_reasoning(
        &self,
        ctx: &RuntimeContext,
        input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        let Some(state) = ctx.state.clone() else {
            return next(input);
        };
        let compactor = self.run_compactor(ctx);
        let config = self.config.clone();
        let agent_id = self.agent_id.clone();
        let model_name = compactor.model_name().map(str::to_string);
        let recorder = ctx.extension::<InvocationRecorder>(RECORDER_CONTEXT_KEY);
        // `on_reasoning` events are not forwarded by the core stream; publish the marker
        // through the delta channel so ACP still receives `compaction_update`.
        let delta_tx = ctx.delta_tx.clone();
        let failed_at = Arc::clone(&self.failed_at);
        let requested = Arc::clone(&self.requested);
        let turn_date = crate::agent::context::resolve_turn_date(ctx);

        let fut = async move {
            // The request survives a cooldown: a summarizer outage must not swallow the
            // model's (or the host's) explicit ask.
            if cooling_down(&failed_at) {
                return next(input);
            }
            let forced = requested.swap(false, Ordering::SeqCst);
            let system: Vec<Msg> = input
                .messages
                .iter()
                .filter(|message| message.role == MsgRole::System)
                .cloned()
                .collect();
            let history: Vec<Msg> = input
                .messages
                .iter()
                .filter(|message| message.role != MsgRole::System)
                .cloned()
                .collect();
            // This is the exact shape about to be sent, so the provider-anchored count
            // also covers the current system prompt and tool schemas.
            let usage = crate::agent::context::context_usage(
                &input.messages,
                &input.tools,
                model_name.as_deref(),
            );
            let observed_tokens = (usage.tokens > 0).then_some(usage.tokens as usize);
            // Same rule per step: never record a compaction fact for a no-op attempt.
            if !forced && !compactor.needs_compaction(&history, &config, observed_tokens) {
                return next(input);
            }
            let config = if forced {
                tracing::debug!(agent = %agent_id, "compaction requested; ignoring the trigger");
                forcing_compaction(&config)
            } else {
                config
            };
            match compact_conversation(
                state,
                recorder,
                compactor,
                config,
                agent_id.clone(),
                Some(history),
                observed_tokens,
                turn_date,
            )
            .await
            {
                Ok(Some(compacted)) => {
                    if let Some(tx) = &delta_tx {
                        let _ = tx.unbounded_send(Ok(compaction_event(
                            &agent_id,
                            &compacted.summary,
                            Some(&compacted.metrics),
                        )));
                    }
                    let mut messages = system;
                    messages.extend(compacted.replacement);
                    next(ReasoningInput::new(messages, input.tools, input.options))
                }
                Ok(None) => next(input),
                Err(()) => {
                    record_failure(&failed_at);
                    next(input)
                }
            }
        };
        Box::pin(futures::stream::once(fut).flatten())
    }

    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnAgent, ExtensionPoint::OnReasoning]
    }
}

/// Builds the in-band marker event announcing a completed conversation
/// compaction.
///
/// The ACP layer intercepts this `Custom` event and translates it into a
/// capability-gated `compaction_update` session notification; other consumers
/// can ignore it. The quantified counts are included when available so an
/// in-band observer sees the same numbers as the durable `compaction/end` fact.
pub(crate) fn compaction_event(
    agent_id: &str,
    summary: &str,
    metrics: Option<&crate::agent::memory::compaction::CompactionMetrics>,
) -> agentscope_core::event::AgentEvent {
    let mut fields = serde_json::Map::new();
    fields.insert("kind".to_string(), serde_json::json!("compaction"));
    fields.insert("agent_id".to_string(), serde_json::json!(agent_id));
    fields.insert("summary".to_string(), serde_json::json!(summary));
    if let Some(metrics) = metrics {
        fields.insert(
            "compaction_id".to_string(),
            serde_json::json!(metrics.compaction_id),
        );
        fields.insert(
            "status".to_string(),
            serde_json::json!(metrics.status.as_str()),
        );
        fields.insert(
            "before_msg_count".to_string(),
            serde_json::json!(metrics.before_msg_count),
        );
        fields.insert(
            "before_token_count".to_string(),
            serde_json::json!(metrics.before_token_count),
        );
        // Unlike the durable payload, absent `after_*` counts become JSON null here:
        // an in-band event has a fixed shape, so consumers must not have to probe.
        fields.insert(
            "after_msg_count".to_string(),
            serde_json::json!(metrics.after_msg_count),
        );
        fields.insert(
            "after_token_count".to_string(),
            serde_json::json!(metrics.after_token_count),
        );
    }
    agentscope_core::event::AgentEvent::with_fields(
        agentscope_core::event::AgentEventType::Custom,
        fields,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::middleware::MiddlewareChain;
    use agentscope_core::model::GenerateOptions;

    /// Fails every summarization call and counts them.
    struct FailingModel {
        calls: Arc<Mutex<usize>>,
    }

    impl agentscope_core::model::Model for FailingModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<agentscope_core::model::ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<'_, crate::Result<agentscope_core::model::ChatResponse>>
        {
            *self.calls.lock().unwrap() += 1;
            Box::pin(futures::stream::once(async {
                Err(crate::Error::Agent("429 prefill_cap_refused".into()))
            }))
        }

        fn model_name(&self) -> &str {
            "failing"
        }
    }

    fn state_with_history() -> Arc<Mutex<AgentState>> {
        let state = Arc::new(Mutex::new(AgentState::default()));
        let mut guard = state.lock().unwrap();
        for i in 0..6 {
            guard
                .context_mut()
                .push(Msg::user(format!("turn {i}: {}", "x".repeat(1_000))));
        }
        drop(guard);
        state
    }

    #[tokio::test]
    async fn a_history_under_the_trigger_records_no_compaction_fact() {
        // A step under budget must not journal `compaction/start`: that payload carries the
        // whole conversation, so a no-op attempt writes megabytes for nothing (observed in
        // production: 17 attempts / 155 MB in three minutes, every one before == after).
        let store = agentscope_core::journal::InMemoryThreadJournalStore::new();
        use agentscope_core::journal::ThreadJournalStore;
        let key = agentscope_core::agent::ThreadKey::new(Some("u"), "agent", "s1").unwrap();
        let base = RuntimeContext::new().with_user_id("u");
        let log = store.open(&key, &base).await.unwrap();
        let recorder = Arc::new(
            agentscope_core::journal::InvocationRecorder::open(Arc::clone(&log), Some("turn"))
                .await
                .unwrap(),
        );

        let state = state_with_history();
        let history = state.lock().unwrap().context().to_vec();
        let (delta_tx, _delta_rx) = futures::channel::mpsc::unbounded();
        let mut ctx = RuntimeContext::new()
            .with_agent_id("agent")
            .with_session_id("s1");
        ctx.state = Some(Arc::clone(&state));
        ctx.delta_tx = Some(delta_tx);
        ctx.set_extension_arc(
            agentscope_core::journal::RECORDER_CONTEXT_KEY,
            Arc::clone(&recorder),
        );

        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(1_000_000)
                .keep_messages(1)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));

        let core: Next<ReasoningInput> = Box::new(|_input: ReasoningInput| -> EventStream {
            Box::pin(futures::stream::once(async move {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let mut messages = vec![Msg::system("frozen system prompt")];
        messages.extend(history);
        let input = ReasoningInput::new(messages, Vec::new(), GenerateOptions::default());
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()));

        let journalled = log.read_after(0, 100).await.unwrap();
        let types: Vec<&str> = journalled
            .iter()
            .map(|event| event.event_type.as_str())
            .filter(|t| t.starts_with("compaction/"))
            .collect();
        assert!(
            types.is_empty(),
            "a no-op attempt must not be journalled, saw {types:?}"
        );
        assert_eq!(state.lock().unwrap().context().len(), 6);
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_long_turn_compacts_before_each_reasoning_step() {
        let state = state_with_history();
        let history = state.lock().unwrap().context().to_vec();
        let (delta_tx, mut delta_rx) = futures::channel::mpsc::unbounded();
        let ctx = RuntimeContext::new()
            .with_agent_id("agent")
            .with_session_id("s1");
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            delta_tx: Some(delta_tx),
            ..ctx
        };

        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(100)
                .keep_messages(1)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));

        let seen: Arc<Mutex<Vec<Msg>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let core: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| -> EventStream {
            *captured.lock().unwrap() = input.messages;
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let mut messages = vec![Msg::system("frozen system prompt")];
        messages.extend(history);
        let input = ReasoningInput::new(messages, Vec::new(), GenerateOptions::default());
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        // The model receives the compacted history, and the shared state is rewritten.
        let rendered = seen
            .lock()
            .unwrap()
            .iter()
            .map(Msg::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("frozen system prompt"), "{rendered}");
        assert!(rendered.contains("summary unavailable"), "{rendered}");
        assert!(rendered.contains("turn 5:"), "{rendered}");
        assert!(!rendered.contains("turn 0:"), "{rendered}");
        assert!(state.lock().unwrap().context().len() <= 2);

        let marker = delta_rx
            .next()
            .await
            .expect("compaction marker")
            .expect("ok event");
        assert_eq!(
            marker
                .data()
                .fields
                .get("kind")
                .and_then(|value| value.as_str()),
            Some("compaction")
        );
    }

    #[tokio::test]
    async fn a_compaction_writes_one_durable_task_snapshot() {
        let state = state_with_history();
        {
            let mut guard = state.lock().unwrap();
            let mut tasks = (*guard.tasks_context).clone();
            tasks
                .replace_tasks(
                    vec![agentscope_core::state::Task::builder()
                        .subject("ship it")
                        .description("ship it")
                        .build()],
                    0,
                )
                .unwrap();
            guard.tasks_context = Arc::new(tasks);
        }
        let history = state.lock().unwrap().context().to_vec();
        let ctx = RuntimeContext::new()
            .with_agent_id("agent")
            .with_session_id("s1");
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            ..ctx
        };

        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(100)
                .keep_messages(1)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));
        let seen: Arc<Mutex<Vec<Msg>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let core: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| -> EventStream {
            *captured.lock().unwrap() = input.messages;
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let mut messages = vec![Msg::system("frozen system prompt")];
        messages.extend(history);
        let input = ReasoningInput::new(messages, Vec::new(), GenerateOptions::default());
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        // The compacted history carries exactly one snapshot, and it is durable: a
        // synthetic marker would let a replay drop the only surviving todo list.
        let snapshot = seen
            .lock()
            .unwrap()
            .iter()
            .find(|message| {
                message
                    .metadata
                    .get(Msg::METADATA_REMINDER_KIND)
                    .and_then(|value| value.as_str())
                    == Some(agentscope_core::middleware::TASK_STATE_SNAPSHOT_KIND)
            })
            .cloned()
            .expect("task snapshot");
        assert!(snapshot.metadata.get(Msg::METADATA_SYNTHETIC).is_none());
        let text = snapshot.text_content();
        assert!(text.contains("snapshot=\"compaction\""), "{text}");
        assert!(text.contains("- [ ]ship it"), "{text}");
        let stored = state.lock().unwrap();
        let snapshots = stored
            .context()
            .iter()
            .filter(|message| {
                message
                    .metadata
                    .get(Msg::METADATA_REMINDER_KIND)
                    .and_then(|value| value.as_str())
                    == Some(agentscope_core::middleware::TASK_STATE_SNAPSHOT_KIND)
            })
            .count();
        assert_eq!(snapshots, 1, "exactly one snapshot per compaction");
    }

    #[tokio::test]
    async fn provider_usage_can_trigger_compaction_when_the_local_count_is_low() {
        let state = Arc::new(Mutex::new(AgentState::default()));
        {
            let mut guard = state.lock().unwrap();
            guard.context_mut().push(Msg::user("hello"));
            let mut assistant = Msg::assistant("world");
            assistant.usage = Some(agentscope_core::message::ChatUsage {
                input_tokens: 50_000,
                output_tokens: 10,
                ..Default::default()
            });
            guard.context_mut().push(assistant);
        }
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            ..RuntimeContext::new().with_agent_id("agent")
        };
        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(40_000)
                .keep_messages(1)
                .keep_tokens(0)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));

        let seen: Arc<Mutex<Vec<Msg>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let core: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| -> EventStream {
            *captured.lock().unwrap() = input.messages;
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let history = state.lock().unwrap().context().to_vec();
        let input = ReasoningInput::new(history, Vec::new(), GenerateOptions::default());
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        let rendered = seen
            .lock()
            .unwrap()
            .iter()
            .map(Msg::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("summary unavailable"), "{rendered}");
        // The retained tail's old usage must not anchor the next request.
        assert!(state
            .lock()
            .unwrap()
            .context()
            .iter()
            .all(|message| message.usage.is_none()));
    }

    #[tokio::test]
    async fn below_the_threshold_reasoning_is_untouched() {
        let state = Arc::new(Mutex::new(AgentState::default()));
        state.lock().unwrap().context_mut().push(Msg::user("short"));
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            ..RuntimeContext::new().with_agent_id("agent")
        };
        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::new(None)),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(10_000)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));
        let captured: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&captured);
        let core: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| -> EventStream {
            *seen.lock().unwrap() = input.messages.len();
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let input = ReasoningInput::new(
            vec![Msg::system("sys"), Msg::user("short")],
            Vec::new(),
            GenerateOptions::default(),
        );
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");
        assert_eq!(*captured.lock().unwrap(), 2);
        assert_eq!(state.lock().unwrap().context().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_compaction_is_not_retried_on_the_next_step() {
        // The summarizer is called once per step when the history is over the trigger. A
        // failure (429 / 133s read timeout) must not be paid again immediately: production
        // traces show the retry loop turning one slow summary into minutes of silence.
        let state = state_with_history();
        let calls = Arc::new(Mutex::new(0usize));
        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::with_model(Arc::new(FailingModel {
                calls: Arc::clone(&calls),
            }))),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(100)
                .keep_messages(1)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));

        for _ in 0..2 {
            let ctx = RuntimeContext {
                state: Some(Arc::clone(&state)),
                ..RuntimeContext::new()
                    .with_agent_id("agent")
                    .with_session_id("s1")
            };
            let input = ReasoningInput::new(
                state.lock().unwrap().context().to_vec(),
                Vec::new(),
                GenerateOptions::default(),
            );
            let core: Next<ReasoningInput> = Box::new(|_input: ReasoningInput| -> EventStream {
                Box::pin(futures::stream::once(async {
                    Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                        Default::default(),
                    ))
                }))
            });
            let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
            assert!(events.iter().all(|event| event.is_ok()), "{events:?}");
        }

        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "the second step must be skipped during the cooldown"
        );
        assert_eq!(
            state.lock().unwrap().context().len(),
            6,
            "a failed compaction keeps the full history"
        );
    }

    /// Summarizes with a fixed line and counts the calls.
    struct SummarizingModel {
        calls: Arc<Mutex<usize>>,
    }

    impl agentscope_core::model::Model for SummarizingModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<agentscope_core::model::ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<'_, crate::Result<agentscope_core::model::ChatResponse>>
        {
            *self.calls.lock().unwrap() += 1;
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::model::ChatResponse::new(
                    "r1",
                    vec![agentscope_core::message::ContentBlock::Text(
                        agentscope_core::message::TextBlock::new("summary"),
                    )],
                    agentscope_core::message::ChatUsage::default(),
                    None,
                    None,
                ))
            }))
        }

        fn model_name(&self) -> &str {
            "summarizer"
        }
    }

    #[tokio::test]
    async fn a_requested_compaction_ignores_the_trigger() {
        // The trigger sits far above the history, so only the request can compact it: the
        // model's `compact_context` call (and the host `/compact` shortcut) must not depend on
        // the conversation having grown past the window first.
        let state = state_with_history();
        let calls = Arc::new(Mutex::new(0));
        let middleware = ConversationCompactionMiddleware::new(
            Arc::new(ConversationCompactor::with_model(Arc::new(
                SummarizingModel {
                    calls: Arc::clone(&calls),
                },
            ))),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(1_000_000)
                .keep_messages(1)
                .keep_tokens(0)
                .build(),
            "agent",
        );
        let request = middleware.request_handle();
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));

        // Without a request the same history is left alone.
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            ..RuntimeContext::new()
                .with_agent_id("agent")
                .with_session_id("s1")
        };
        let input = ReasoningInput::new(
            state.lock().unwrap().context().to_vec(),
            Vec::new(),
            GenerateOptions::default(),
        );
        let core: Next<ReasoningInput> = Box::new(|_input: ReasoningInput| -> EventStream {
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let _: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert_eq!(state.lock().unwrap().context().len(), 6);
        assert_eq!(*calls.lock().unwrap(), 0);

        request.store(true, Ordering::SeqCst);
        let ctx = RuntimeContext {
            state: Some(Arc::clone(&state)),
            ..RuntimeContext::new()
                .with_agent_id("agent")
                .with_session_id("s1")
        };
        let input = ReasoningInput::new(
            state.lock().unwrap().context().to_vec(),
            Vec::new(),
            GenerateOptions::default(),
        );
        let core: Next<ReasoningInput> = Box::new(|_input: ReasoningInput| -> EventStream {
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(
            state.lock().unwrap().context().len(),
            2,
            "the summary plus the preserved tail"
        );
        assert!(
            !request.load(Ordering::SeqCst),
            "the request is consumed by the step that honours it"
        );
    }

    /// Counts summarization calls and answers with text naming itself.
    struct NamingModel {
        name: &'static str,
        calls: Arc<Mutex<usize>>,
    }

    impl agentscope_core::model::Model for NamingModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<agentscope_core::model::ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<'_, crate::Result<agentscope_core::model::ChatResponse>>
        {
            *self.calls.lock().unwrap() += 1;
            let text = format!("summary from {}", self.name);
            Box::pin(futures::stream::once(async move {
                Ok(agentscope_core::model::ChatResponse::builder()
                    .content(vec![agentscope_core::message::ContentBlock::Text(
                        agentscope_core::message::TextBlock::new(text),
                    )])
                    .build())
            }))
        }

        fn model_name(&self) -> &str {
            self.name
        }
    }

    #[tokio::test]
    async fn the_run_pinned_model_summarizes_the_conversation() {
        // Java `CompactionMiddleware` (`c05e4b91f`): the summary follows the model serving the
        // conversation (`react.getModel(ctx)`), not the middleware's build-time instance.
        let build_time_calls = Arc::new(Mutex::new(0usize));
        let pinned_calls = Arc::new(Mutex::new(0usize));
        let build_time: Arc<dyn agentscope_core::model::Model> = Arc::new(NamingModel {
            name: "build-time",
            calls: Arc::clone(&build_time_calls),
        });
        let pinned: Arc<dyn agentscope_core::model::Model> = Arc::new(NamingModel {
            name: "pinned",
            calls: Arc::clone(&pinned_calls),
        });

        let state = state_with_history();
        let history = state.lock().unwrap().context().to_vec();
        let (delta_tx, _delta_rx) = futures::channel::mpsc::unbounded();
        let mut ctx = RuntimeContext::new()
            .with_agent_id("agent")
            .with_session_id("s1");
        ctx.state = Some(Arc::clone(&state));
        ctx.delta_tx = Some(delta_tx);
        ctx.set_pinned_model(Arc::clone(&pinned));

        let middleware = ConversationCompactionMiddleware::with_model(
            Arc::clone(&build_time),
            CompactionConfig::builder()
                .trigger_messages(0)
                .trigger_tokens(100)
                .keep_messages(1)
                .build(),
            "agent",
        );
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(middleware));

        let seen: Arc<Mutex<Vec<Msg>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let core: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| -> EventStream {
            *captured.lock().unwrap() = input.messages;
            Box::pin(futures::stream::once(async {
                Ok(agentscope_core::event::AgentEvent::ModelCallEnd(
                    Default::default(),
                ))
            }))
        });
        let mut messages = vec![Msg::system("frozen system prompt")];
        messages.extend(history);
        let input = ReasoningInput::new(messages, Vec::new(), GenerateOptions::default());
        let events: Vec<_> = chain.wrap_reasoning(ctx, input, core).collect().await;
        assert!(events.iter().all(|event| event.is_ok()), "{events:?}");

        assert_eq!(
            *pinned_calls.lock().unwrap(),
            1,
            "the model serving the run must summarize it"
        );
        assert_eq!(
            *build_time_calls.lock().unwrap(),
            0,
            "the build-time compactor model must not summarize a run with a pinned model"
        );
        let rendered = seen
            .lock()
            .unwrap()
            .iter()
            .map(Msg::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("summary from pinned"), "{rendered}");
    }
}
