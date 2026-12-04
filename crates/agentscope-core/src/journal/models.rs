//! Journaled model adapter boundary, mirroring `RecordedModels` / `ModelCallPolicy`.
//!
//! The ReAct loop calls a model through the middleware chain, but auxiliary calls (structured
//! output, summaries, adapters) also reach a provider. Java closes that gap by wrapping every
//! model in a `Recorded` decorator, so the journal sees the **final adapter boundary**
//! (`request/prepared` → `model/dispatch` → `model/chunk`* → `model/end`) regardless of which
//! caller issued the request. This module is that decorator.
//!
//! Not migrated: Java's `modelForCall` fallback switch (`switchOnFirst` picking a fallback
//! model when the primary fails). The Rust core has no fallback-model configuration, so there
//! is nothing to switch to and no `model/retry` fact is produced here.

use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::{BoxStream, StreamExt};

use super::{InvocationRecorder, JournalEvent, ThreadJournal};
use crate::agent::RuntimeContext;
use crate::message::{
    ChatUsage, ContentBlock, Msg, TextBlock, ThinkingBlock, ToolResultBlock, ToolUseBlock,
};
use crate::middleware::ModelCallInput;
use crate::model::{ChatResponse, GenerateOptions, Model, ToolSchema};

/// Runtime-context key carrying the active [`ModelCallPolicy`].
pub const MODEL_POLICY_CONTEXT_KEY: &str = "agentscope.journal.modelPolicy";

/// Optional hosted admission/accounting policy, shared with inherited child contexts.
///
/// Mirrors Java `ModelCallPolicy`: the host can admit or throttle a call before it is
/// dispatched ([`before_call`](Self::before_call)) and account for it afterwards
/// ([`after_call`](Self::after_call)), with the journal's `modelCallId` as the correlation id.
pub trait ModelCallPolicy: Send + Sync {
    /// Called before the call is prepared, i.e. before `request/prepared` is written.
    fn before_call(&self, call_id: &str, model: &str, ctx: &RuntimeContext);

    /// Called once the call reached a terminal status (`completed` / `failed`), after
    /// `model/end` was attempted.
    fn after_call(
        &self,
        call_id: &str,
        model: &str,
        status: &str,
        usage: Option<&ChatUsage>,
        ctx: &RuntimeContext,
    );
}

/// [`RuntimeContext::extension`] carrier for a boxed [`ModelCallPolicy`].
///
/// Extensions store `T: Any` values, and a bare `Arc<dyn ModelCallPolicy>` cannot be
/// downcast (`dyn Trait` is neither `Sized` nor `Any`), so the policy travels inside this
/// concrete handle and is unwrapped by [`policy_from_context`].
#[derive(Clone)]
pub struct ModelCallPolicyHandle(pub Arc<dyn ModelCallPolicy>);

impl std::fmt::Debug for ModelCallPolicyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModelCallPolicyHandle(..)")
    }
}

/// Returns the policy attached to `ctx`, if any.
pub fn policy_from_context(ctx: &RuntimeContext) -> Option<Arc<dyn ModelCallPolicy>> {
    ctx.extension::<ModelCallPolicyHandle>(MODEL_POLICY_CONTEXT_KEY)
        .map(|handle| Arc::clone(&handle.0))
}

/// Text streamed by a model call that never finished because the process died mid-stream.
///
/// The checkpoint that the run resumes from was written *before* the call, so without this the
/// answer would be regenerated from scratch — the client already showed the partial text, and
/// a regenerated answer is a different one.
#[derive(Debug, Clone, PartialEq)]
pub struct InterruptedOutput {
    /// The `modelCallId` of the unfinished call.
    pub call_id: String,
    /// Streamed text, in order.
    pub text: String,
    /// Streamed thinking, in order (empty for providers that do not expose it).
    pub thinking: String,
    /// The model the call was sent to (empty when `request/prepared` was not recorded).
    pub model: String,
    /// Why the call was made, e.g. `reasoning` (empty when not recorded).
    pub purpose: String,
}

/// The partial output of the last model call that was dispatched but never ended.
///
/// Reads the journal, so it is only meaningful right after a crash; a call that reached
/// `model/end` (even a failed one) is complete and yields `None`. Callers resume from the
/// newest unfinished call rather than scoping by turn: only the latest unfinished turn can be
/// continued, and that is where the newest call lives.
pub async fn interrupted_model_output(
    log: &dyn ThreadJournal,
) -> crate::error::Result<Option<InterruptedOutput>> {
    let head = log.head().await?;
    if head.seq == 0 {
        return Ok(None);
    }
    // Only the newest dispatched call can be unfinished; older ones were either ended or
    // superseded by a retry.
    let mut open: Option<InterruptedOutput> = None;
    // `model/dispatch` carries only ids; the model and purpose come from the prepared request,
    // which is recorded just before it when the policy keeps it.
    let mut prepared: HashMap<String, (String, String)> = HashMap::new();
    let mut visit = |event: &JournalEvent| -> crate::error::Result<()> {
        let payload: serde_json::Value = match serde_json::from_str(event.payload_json.as_str()) {
            Ok(value) => value,
            // A payload that cannot be decoded is not evidence of an unfinished call.
            Err(_) => return Ok(()),
        };
        let call_id = payload
            .get("modelCallId")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        match event.event_type.as_str() {
            "request/prepared" => {
                let model = payload
                    .get("model")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                let purpose = payload
                    .get("purpose")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                if !call_id.is_empty() && (!model.is_empty() || !purpose.is_empty()) {
                    prepared.insert(
                        call_id.to_string(),
                        (model.to_string(), purpose.to_string()),
                    );
                }
            }
            "model/dispatch" => {
                let (model, purpose) = prepared
                    .get(call_id)
                    .cloned()
                    .unwrap_or_else(|| (String::new(), String::new()));
                open = Some(InterruptedOutput {
                    call_id: call_id.to_string(),
                    text: String::new(),
                    thinking: String::new(),
                    model,
                    purpose,
                });
            }
            "model/chunk" => {
                let Some(open) = open.as_mut() else {
                    return Ok(());
                };
                if call_id != open.call_id {
                    return Ok(());
                }
                let Some(chunk) = payload.get("chunk") else {
                    return Ok(());
                };
                let Ok(chunk) = serde_json::from_value::<ChatResponse>(chunk.clone()) else {
                    return Ok(());
                };
                for block in chunk.content {
                    match block {
                        ContentBlock::Text(text) => open.text.push_str(&text.text),
                        ContentBlock::Thinking(thinking) => {
                            open.thinking.push_str(&thinking.thinking)
                        }
                        _ => {}
                    }
                }
            }
            "model/end" => {
                if open.as_ref().is_some_and(|open| open.call_id == call_id) {
                    open = None;
                }
            }
            _ => {}
        }
        Ok(())
    };
    log.visit(0, head.seq, &mut visit).await?;
    Ok(open.filter(|open| !open.text.is_empty() || !open.thinking.is_empty()))
}

/// Indexes every finished call in the journal by its id.
///
/// Folding once is what keeps a resumed turn from walking the whole journal per call: a turn
/// with ten calls would otherwise scan the same events ten times.
pub async fn index_recorded_responses(
    log: &dyn ThreadJournal,
) -> crate::error::Result<HashMap<String, ChatResponse>> {
    #[derive(Default)]
    struct Recorded {
        merged: MergedChunk,
        seen: bool,
        completed: bool,
    }

    let head = log.head().await?;
    if head.seq == 0 {
        return Ok(HashMap::new());
    }
    let mut calls: HashMap<String, Recorded> = HashMap::new();
    let mut visit = |event: &JournalEvent| -> crate::error::Result<()> {
        let payload: serde_json::Value = match serde_json::from_str(event.payload_json.as_str()) {
            Ok(value) => value,
            Err(_) => return Ok(()),
        };
        let Some(call_id) = payload.get("modelCallId").and_then(|value| value.as_str()) else {
            return Ok(());
        };
        match event.event_type.as_str() {
            "model/chunk" => {
                let Some(chunk) = payload.get("chunk") else {
                    return Ok(());
                };
                let Ok(chunk) = serde_json::from_value::<ChatResponse>(chunk.clone()) else {
                    return Ok(());
                };
                let call = calls.entry(call_id.to_string()).or_default();
                call.merged.push(&chunk);
                call.seen = true;
            }
            "model/end" => {
                let completed =
                    payload.get("status").and_then(|value| value.as_str()) == Some("completed");
                // The last ending of a call decides: a retried call ends more than once.
                calls.entry(call_id.to_string()).or_default().completed = completed;
            }
            _ => {}
        }
        Ok(())
    };
    log.visit(0, head.seq, &mut visit).await?;
    Ok(calls
        .into_iter()
        .filter(|(_, call)| call.seen && call.completed)
        .map(|(call_id, mut call)| (call_id, call.merged.into_response()))
        .collect())
}

/// The finished response of a recorded call, when the journal has one.
///
/// A resumed turn recomputes the same call ids, so a call that already reached `model/end` with
/// status `completed` does not have to be sent to the provider again: the streamed chunks are
/// merged back into the response the previous attempt produced.
pub async fn recorded_model_response(
    log: &dyn ThreadJournal,
    call_id: &str,
) -> crate::error::Result<Option<ChatResponse>> {
    Ok(index_recorded_responses(log).await?.remove(call_id))
}
/// Namespace for the journaled model boundary (Java `RecordedModels`).
pub struct RecordedModels;

impl RecordedModels {
    /// Wraps `model` so every call is journaled while `ctx` carries a [`InvocationRecorder`].
    ///
    /// Returns `model` unchanged when no recorder is attached, so un-journaled executions pay
    /// nothing. Wrap each model **once**: the decorator is indistinguishable from a plain
    /// model (the `Model` trait has no downcast hook), so wrapping twice would record twice.
    pub fn wrap(
        model: Arc<dyn Model>,
        ctx: &RuntimeContext,
        purpose: impl Into<String>,
    ) -> Arc<dyn Model> {
        wrap(model, ctx, purpose)
    }
}

/// Free-function form of [`RecordedModels::wrap`].
pub fn wrap(
    model: Arc<dyn Model>,
    ctx: &RuntimeContext,
    purpose: impl Into<String>,
) -> Arc<dyn Model> {
    if InvocationRecorder::from_context(ctx).is_none() {
        return model;
    }
    Arc::new(Recorded {
        delegate: model,
        ctx: ctx.clone(),
        purpose: purpose.into(),
    })
}

/// How often a partially received stream is journaled even without a new delta.
const FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Coalesces streamed deltas before journaling.
///
/// Providers emit text/thinking one token or one SSE event at a time. Recording every
/// delta as its own committed event made the journal orders of magnitude larger than the
/// conversation and turned a long stream into thousands of commits. This buffer emits one
/// merged `model/chunk` per 4 KiB / 64 deltas / 1 second, while the consumer still
/// receives every original delta unchanged.
struct MergedChunk {
    id: String,
    text: String,
    thinking: String,
    tool_calls: Vec<ToolUseBlock>,
    tool_results: Vec<ToolResultBlock>,
    other: Vec<ContentBlock>,
    chunks: usize,
    bytes: usize,
    usage: ChatUsage,
    finish_reason: Option<String>,
    since: std::time::Instant,
}

impl Default for MergedChunk {
    fn default() -> Self {
        Self {
            id: String::new(),
            text: String::new(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            other: Vec::new(),
            chunks: 0,
            bytes: 0,
            usage: ChatUsage::default(),
            finish_reason: None,
            since: std::time::Instant::now(),
        }
    }
}

impl MergedChunk {
    fn push(&mut self, chunk: &ChatResponse) {
        if self.id.is_empty() {
            self.id = chunk.id.clone();
        }
        if chunk.usage.total_tokens() > 0 {
            self.usage = chunk.usage;
        }
        if chunk.finish_reason.is_some() {
            self.finish_reason = chunk.finish_reason.clone();
        }
        self.chunks += 1;
        for block in &chunk.content {
            // Charge the coalescing budget by the text that actually has to be buffered. The
            // previous `serde_json::to_string(block)` measured the same thing by serializing
            // every streamed block, which is a full JSON copy per delta on a token stream.
            match block {
                ContentBlock::Text(text) => {
                    self.bytes += text.text.len();
                    self.text.push_str(&text.text);
                }
                ContentBlock::Thinking(thinking) => {
                    self.bytes += thinking.thinking.len();
                    self.thinking.push_str(&thinking.thinking);
                }
                ContentBlock::ToolUse(call) => {
                    self.bytes += 64;
                    self.tool_calls.push(call.clone());
                }
                ContentBlock::ToolResult(result) => {
                    self.bytes += 64;
                    self.tool_results.push(result.clone());
                }
                other => {
                    self.bytes += 64;
                    self.other.push(other.clone());
                }
            }
        }
    }

    fn should_flush(&self) -> bool {
        self.chunks >= 64 || self.bytes >= 4 * 1024 || self.since.elapsed() >= FLUSH_INTERVAL
    }

    /// How long the current merge window may still stay open.
    ///
    /// The window is also closed by a timer, not only by the next delta: a provider that stalls
    /// (or a process that dies) mid-stream must not take the text already received with it.
    fn time_until_flush(&self) -> std::time::Duration {
        FLUSH_INTERVAL.saturating_sub(self.since.elapsed())
    }

    /// Restarts the merge window without emitting anything.
    fn reset_window(&mut self) {
        self.since = std::time::Instant::now();
    }

    fn into_response(&mut self) -> ChatResponse {
        let mut content = Vec::new();
        if !self.thinking.is_empty() {
            content.push(ContentBlock::Thinking(ThinkingBlock::new(std::mem::take(
                &mut self.thinking,
            ))));
        }
        if !self.text.is_empty() {
            content.push(ContentBlock::Text(TextBlock::new(std::mem::take(
                &mut self.text,
            ))));
        }
        for call in self.tool_calls.drain(..) {
            content.push(ContentBlock::ToolUse(call));
        }
        for result in self.tool_results.drain(..) {
            content.push(ContentBlock::ToolResult(result));
        }
        content.extend(self.other.drain(..));
        let response = ChatResponse::new(
            self.id.clone(),
            content,
            self.usage,
            None,
            self.finish_reason.take(),
        );
        self.chunks = 0;
        self.bytes = 0;
        self.usage = ChatUsage::default();
        self.since = std::time::Instant::now();
        response
    }
}

async fn record_merged_chunk(
    recorder: &InvocationRecorder,
    call_id: &str,
    purpose: &str,
    merged: &mut MergedChunk,
) -> crate::error::Result<()> {
    if merged.chunks == 0 {
        return Ok(());
    }
    let merged_chunks = merged.chunks;
    let response = merged.into_response();
    recorder
        .record(
            "model/chunk",
            &serde_json::json!({
                "modelCallId": call_id,
                "purpose": purpose,
                "chunk": response,
                "mergedChunks": merged_chunks,
            }),
        )
        .await?;
    Ok(())
}

/// The recorded adapter boundary: journals each dispatch and forwards the chunks.
struct Recorded {
    delegate: Arc<dyn Model>,
    ctx: RuntimeContext,
    purpose: String,
}

impl Model for Recorded {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
    ) -> BoxStream<'_, crate::error::Result<ChatResponse>> {
        // Resolved at subscribe time (Java resolves it inside `Flux.defer` too), so a recorder
        // attached after the wrap still records and a detached one stops recording.
        let Some(recorder) = InvocationRecorder::from_context(&self.ctx) else {
            return self.delegate.stream(messages, tools, options);
        };

        let delegate = Arc::clone(&self.delegate);
        let ctx = self.ctx.clone();
        let purpose = self.purpose.clone();
        // `model_name` is borrowed from the delegate, which may be moved into the generator, so
        // take an owned copy first.
        let model_name = delegate.model_name().to_string();

        Box::pin(async_stream::stream! {
            // A call id that survives a resume: the same logical call in the same turn and
            // step asks for the same id, so an already-recorded response can be replayed.
            let step = ctx
                .state
                .as_ref()
                .and_then(|state| state.lock().ok().map(|state| state.cur_iter))
                .unwrap_or(0);
            let call_id = recorder.next_model_call_id(&purpose, step);
            if recorder.replay_recorded_calls() && recorder.resumed_turn() {
                match recorder.recorded_response(&call_id).await {
                    Ok(Some(response)) => {
                        yield Ok(response);
                        return;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                }
            }

            // Admission runs *before* the request is prepared (Java order).
            if let Some(policy) = policy_from_context(&ctx) {
                policy.before_call(&call_id, &model_name, &ctx);
            }

            // The recorder checkpoints `before_model`; hand it a snapshot because a guard
            // cannot be held across an await inside a `Send` stream.
            let state = ctx.state.as_ref().map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            });
            let input = ModelCallInput::new(
                messages.clone(),
                tools.clone(),
                options.clone(),
                Arc::clone(&delegate),
            );
            if let Err(error) = recorder
                .prepare_model(&input, &call_id, &purpose, state.as_ref())
                .await
            {
                yield Err(error);
                return;
            }

            let mut last: Option<ChatResponse> = None;
            let mut failure: Option<crate::error::Error> = None;
            let mut merged = MergedChunk::default();
            let mut inner = delegate.stream(messages, tools, options);
            loop {
                // The merge window is closed by a timer as well as by volume: if the provider
                // goes quiet (or the process is killed) the text already streamed is already on
                // disk, so at most one window is ever lost.
                let item = match tokio::time::timeout(merged.time_until_flush(), inner.next()).await
                {
                    Ok(item) => item,
                    Err(_) => {
                        if merged.chunks == 0 {
                            merged.reset_window();
                            continue;
                        }
                        if let Err(error) =
                            record_merged_chunk(&recorder, &call_id, &purpose, &mut merged).await
                        {
                            failure = Some(error);
                            break;
                        }
                        continue;
                    }
                };
                let Some(item) = item else {
                    break;
                };
                match item {
                    Ok(chunk) => {
                        // The consumer still receives every delta; the journal only keeps
                        // coalesced deltas so a long stream does not become thousands of
                        // committed events.
                        merged.push(&chunk);
                        if merged.should_flush() {
                            if let Err(error) =
                                record_merged_chunk(&recorder, &call_id, &purpose, &mut merged)
                                    .await
                            {
                                failure = Some(error);
                                break;
                            }
                        }
                        last = Some(chunk.clone());
                        yield Ok(chunk);
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }

            // Flush the trailing merged delta, including a partial response before a
            // provider failure. A persistence failure is never retried into the journal.
            if !matches!(failure, Some(crate::error::Error::Journal(_))) {
                if let Err(error) =
                    record_merged_chunk(&recorder, &call_id, &purpose, &mut merged).await
                {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }

            let status = match &failure {
                None => "completed",
                // Java distinguishes a cancelled subscription from a provider failure.
                Some(crate::error::Error::Cancelled(_)) => "cancelled",
                Some(_) => "failed",
            };
            // Mirrors Java `SessionLogException.causedBy(error) ? Mono.empty()`: a failure to
            // persist is never itself recorded — that could loop on the same broken journal and
            // hide the original cause.
            let persistence_failed = matches!(failure, Some(crate::error::Error::Journal(_)));
            if !persistence_failed {
                let mut payload = serde_json::Map::new();
                payload.insert("modelCallId".to_string(), call_id.clone().into());
                payload.insert("status".to_string(), status.into());
                payload.insert("model".to_string(), model_name.clone().into());
                payload.insert("purpose".to_string(), purpose.clone().into());
                if let Some(last) = &last {
                    payload.insert(
                        "usage".to_string(),
                        serde_json::to_value(last.usage).unwrap_or(serde_json::Value::Null),
                    );
                    // `finish_reason` is a plain `Option<String>`, so it is journaled (Java does
                    // the same); only richer provider-specific reasons would need omitting.
                    if let Some(reason) = &last.finish_reason {
                        payload.insert("finishReason".to_string(), reason.clone().into());
                    }
                }
                if let Some(error) = &failure {
                    // A coarse category, not the message: the payload is durable and may carry
                    // provider text or user content.
                    payload.insert("errorType".to_string(), error_category(error).into());
                }
                if let Err(error) = recorder
                    .record("model/end", &serde_json::Value::Object(payload))
                    .await
                {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }

            if let Some(policy) = policy_from_context(&ctx) {
                policy.after_call(
                    &call_id,
                    &model_name,
                    status,
                    last.as_ref().map(|response| &response.usage),
                    &ctx,
                );
            }

            // A recording failure is a stream failure: the call must never look successful
            // after its facts were lost.
            if let Some(error) = failure {
                yield Err(error);
            }
        })
    }

    fn model_name(&self) -> &str {
        self.delegate.model_name()
    }

    fn supports_native_structured_output(&self) -> bool {
        self.delegate.supports_native_structured_output()
    }

    fn supports_native_structured_output_with_tools(&self) -> bool {
        self.delegate.supports_native_structured_output_with_tools()
    }

    fn supports_tool_choice_specific(&self) -> bool {
        self.delegate.supports_tool_choice_specific()
    }

    fn context_window_size(&self) -> usize {
        self.delegate.context_window_size()
    }
}

/// A coarse, non-sensitive error category for `model/end.errorType`.
///
/// Java stores the exception class name; a category name keeps the same diagnostic value
/// without persisting provider messages (which may embed request content).
fn error_category(error: &crate::error::Error) -> &'static str {
    match error {
        crate::error::Error::Json(_) => "json",
        crate::error::Error::Io(_) => "io",
        crate::error::Error::Http(_) => "http",
        crate::error::Error::HttpStatus { .. } => "http_status",
        crate::error::Error::Model(_) => "model",
        crate::error::Error::Tool(_) => "tool",
        crate::error::Error::ToolClassified { .. } => "tool",
        crate::error::Error::ToolSuspended(_) => "tool_suspended",
        crate::error::Error::HostPaused => "host_paused",
        crate::error::Error::Agent(_) => "agent",
        crate::error::Error::Interrupted(_) => "interrupted",
        crate::error::Error::Cancelled(_) => "cancelled",
        crate::error::Error::Journal(_) => "journal",
        crate::error::Error::ActionObservation(_) => "action_observation",
        crate::error::Error::ActionDispatch(_) => "action_dispatch",
        crate::error::Error::ConcurrentSessionModification { .. } => {
            "concurrent_session_modification"
        }
        crate::error::Error::ShuttingDown(_) => "shutting_down",
        crate::error::Error::Other(_) => "other",
        crate::error::Error::CompositeAgent(_) => "composite_agent",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures::stream::BoxStream;
    use futures::StreamExt;

    use super::*;
    use crate::journal::{
        AtomicJournalStorage, AtomicThreadJournal, InvocationRecorder, MemoryJournalStorage,
        RecordingPolicy, ThreadJournal, RECORDER_CONTEXT_KEY,
    };
    use crate::message::{ContentBlock, TextBlock};

    /// A model that yields fixed chunks and optionally fails at the end.
    struct StubModel {
        name: String,
        chunks: Vec<ChatResponse>,
        fail: bool,
    }

    impl StubModel {
        fn new(name: &str, chunks: Vec<ChatResponse>) -> Self {
            Self {
                name: name.to_string(),
                chunks,
                fail: false,
            }
        }

        fn failing(name: &str, chunks: Vec<ChatResponse>) -> Self {
            Self {
                fail: true,
                ..Self::new(name, chunks)
            }
        }
    }

    impl Model for StubModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, crate::error::Result<ChatResponse>> {
            let mut items: Vec<crate::error::Result<ChatResponse>> =
                self.chunks.iter().cloned().map(Ok).collect();
            if self.fail {
                items.push(Err(crate::error::Error::Model("boom".to_string())));
            }
            Box::pin(futures::stream::iter(items))
        }

        fn model_name(&self) -> &str {
            &self.name
        }
    }

    fn chunk(id: &str, text: &str, usage: ChatUsage) -> ChatResponse {
        ChatResponse::new(
            id,
            vec![ContentBlock::Text(TextBlock::new(text))],
            usage,
            None,
            Some("stop".to_string()),
        )
    }

    fn usage(input: u64, output: u64) -> ChatUsage {
        ChatUsage {
            input_tokens: input,
            output_tokens: output,
            ..ChatUsage::default()
        }
    }

    async fn journal() -> Arc<dyn ThreadJournal> {
        let storage: Arc<dyn AtomicJournalStorage> = Arc::new(MemoryJournalStorage::new());
        Arc::new(AtomicThreadJournal::new(storage, "s1"))
    }

    fn context(recorder: &Arc<InvocationRecorder>) -> RuntimeContext {
        RuntimeContext::new().with_extension_arc(RECORDER_CONTEXT_KEY, Arc::clone(recorder))
    }

    async fn events(log: &dyn ThreadJournal) -> Vec<crate::journal::JournalEvent> {
        let head = log.head().await.unwrap();
        log.scan(0, head.seq).await.unwrap()
    }

    /// Streams one delta and then never produces anything again.
    struct StallingModel;

    impl Model for StallingModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, crate::error::Result<ChatResponse>> {
            Box::pin(
                futures::stream::once(async { Ok(chunk("c1", "partial", usage(1, 1))) })
                    .chain(futures::stream::pending()),
            )
        }

        fn model_name(&self) -> &str {
            "stalling"
        }
    }

    #[tokio::test]
    async fn a_stalled_stream_is_journaled_within_the_flush_window() {
        // A provider that goes quiet must not keep already-streamed text in memory: the merge
        // window closes on a timer, so a crash loses at most one window instead of everything
        // since the last delta.
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let ctx = context(&recorder);
        let wrapped = RecordedModels::wrap(Arc::new(StallingModel), &ctx, "REASONING");
        let mut stream = wrapped.stream(
            vec![Msg::user("hi")],
            Vec::new(),
            GenerateOptions::default(),
        );
        // The first delta arrives immediately; the stream then stalls forever. Keep polling it
        // (as the agent loop does) so the merge timer can fire.
        let mut first_text = None;
        let drain = async {
            while let Some(item) = stream.next().await {
                if let Ok(chunk) = item {
                    for block in chunk.content {
                        if let ContentBlock::Text(text) = block {
                            first_text.get_or_insert(text.text);
                        }
                    }
                }
            }
        };
        futures::pin_mut!(drain);
        futures::future::select(
            drain,
            Box::pin(tokio::time::sleep(std::time::Duration::from_millis(1500))),
        )
        .await;
        assert_eq!(first_text.as_deref(), Some("partial"));

        let facts = events(&*log).await;
        let chunks: Vec<_> = facts
            .iter()
            .filter(|event| event.event_type == "model/chunk")
            .collect();
        assert_eq!(
            chunks.len(),
            1,
            "the stalled window must be committed: {:?}",
            facts
                .iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            chunks[0].payload_json.contains("partial"),
            "{}",
            chunks[0].payload_json
        );
        assert!(
            !facts.iter().any(|event| event.event_type == "model/end"),
            "the call has not ended, so it must stay continuable"
        );
    }

    #[tokio::test]
    async fn an_unfinished_model_call_is_recoverable() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        recorder
            .record(
                "model/dispatch",
                &serde_json::json!({ "modelCallId": "c1" }),
            )
            .await
            .unwrap();
        for text in ["hel", "lo"] {
            recorder
                .record(
                    "model/chunk",
                    &serde_json::json!({
                        "modelCallId": "c1",
                        "chunk": chunk("c1", text, usage(1, 1)),
                    }),
                )
                .await
                .unwrap();
        }
        recorder.flush().await.unwrap();

        // The process died mid-stream: the text it had already streamed is still there.
        let partial = interrupted_model_output(&*log).await.unwrap().unwrap();
        assert_eq!(partial.call_id, "c1");
        assert_eq!(partial.text, "hello");

        // Once the call ends it is a complete answer, not a prefix to continue.
        recorder
            .record(
                "model/end",
                &serde_json::json!({ "modelCallId": "c1", "status": "completed" }),
            )
            .await
            .unwrap();
        recorder.flush().await.unwrap();
        assert!(interrupted_model_output(&*log).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unfinished_call_keeps_its_model_and_purpose() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        // `prepare_model` records the request before the dispatch, so an ending written by the
        // recovery path can repeat the model and purpose a normal ending carries.
        recorder
            .record(
                "request/prepared",
                &serde_json::json!({
                    "modelCallId": "c1",
                    "model": "stub-model",
                    "purpose": "reasoning",
                }),
            )
            .await
            .unwrap();
        recorder
            .record(
                "model/dispatch",
                &serde_json::json!({ "modelCallId": "c1" }),
            )
            .await
            .unwrap();
        recorder
            .record(
                "model/chunk",
                &serde_json::json!({
                    "modelCallId": "c1",
                    "chunk": chunk("c1", "par", usage(1, 1)),
                }),
            )
            .await
            .unwrap();
        recorder.flush().await.unwrap();

        let partial = interrupted_model_output(&*log).await.unwrap().unwrap();
        assert_eq!(partial.model, "stub-model");
        assert_eq!(partial.purpose, "reasoning");
    }

    #[tokio::test]
    async fn an_empty_unfinished_call_is_not_worth_continuing() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        recorder
            .record(
                "model/dispatch",
                &serde_json::json!({ "modelCallId": "c1" }),
            )
            .await
            .unwrap();
        recorder.flush().await.unwrap();
        assert!(interrupted_model_output(&*log).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn records_the_adapter_boundary_like_java() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let mut ctx = context(&recorder);
        ctx.state = Some(Arc::new(Mutex::new(
            crate::state::AgentState::builder()
                .session_id("s1")
                .add_message(Msg::user("hi"))
                .build(),
        )));

        let model: Arc<dyn Model> = Arc::new(StubModel::new(
            "stub",
            vec![
                chunk("c1", "hel", usage(3, 0)),
                chunk("c1", "lo", usage(3, 2)),
            ],
        ));
        let wrapped = RecordedModels::wrap(model, &ctx, "REASONING");
        assert_eq!(wrapped.model_name(), "stub");
        let streamed: Vec<_> = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect()
            .await;
        assert_eq!(streamed.len(), 2);
        assert!(streamed.iter().all(|item| item.is_ok()), "{streamed:?}");

        let facts = events(&*log).await;
        let types: Vec<&str> = facts.iter().map(|e| e.event_type.as_str()).collect();
        assert!(types.contains(&"state/checkpoint"), "{types:?}");
        assert!(types.contains(&"request/prepared"), "{types:?}");
        assert!(types.contains(&"model/dispatch"), "{types:?}");
        let chunk_events: Vec<_> = facts
            .iter()
            .filter(|event| event.event_type == "model/chunk")
            .collect();
        assert_eq!(chunk_events.len(), 1, "chunks must be coalesced: {types:?}");
        let merged = chunk_events[0].data().unwrap();
        assert_eq!(merged["mergedChunks"], 2);
        assert!(
            merged["chunk"]["content"].to_string().contains("hello"),
            "{merged}"
        );
        assert!(types.contains(&"model/end"), "{types:?}");

        // One call id correlates every fact of this dispatch.
        let prepared = facts
            .iter()
            .find(|e| e.event_type == "request/prepared")
            .unwrap();
        let prepared = prepared.data().unwrap();
        let call_id = prepared["modelCallId"].as_str().unwrap().to_string();
        assert!(!call_id.is_empty());
        assert_eq!(prepared["purpose"], "REASONING");
        assert_eq!(prepared["model"], "stub");
        // The body is referenced, not repeated: the ids name messages the journal already holds
        // as facts of their own, and the digest proves the call saw exactly those bytes.
        assert!(prepared.get("messages").is_none(), "{prepared}");
        assert_eq!(prepared["messageIds"].as_array().map(Vec::len), Some(1));
        let digest = prepared["messagesDigest"].as_str().expect("digest");
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{digest}");
        assert!(prepared["toolsDigest"].as_str().is_some());

        let dispatch = facts
            .iter()
            .find(|e| e.event_type == "model/dispatch")
            .unwrap();
        let dispatch = dispatch.data().unwrap();
        assert_eq!(dispatch["modelCallId"], call_id.as_str());
        assert_eq!(dispatch["attemptId"], call_id.as_str());

        let end = facts.iter().find(|e| e.event_type == "model/end").unwrap();
        let end = end.data().unwrap();
        assert_eq!(end["modelCallId"], call_id.as_str());
        assert_eq!(end["status"], "completed");
        assert_eq!(end["model"], "stub");
        assert_eq!(end["purpose"], "REASONING");
        assert_eq!(end["usage"]["inputTokens"], 3);
        assert_eq!(end["finishReason"], "stop");
        assert!(end.get("errorType").is_none());

        recorder.close().await;
    }

    #[tokio::test]
    async fn without_a_recorder_the_model_is_returned_unchanged() {
        let model: Arc<dyn Model> = Arc::new(StubModel::new("stub", Vec::new()));
        let wrapped = RecordedModels::wrap(Arc::clone(&model), &RuntimeContext::new(), "REASONING");
        assert!(Arc::ptr_eq(&model, &wrapped));
    }

    #[tokio::test]
    async fn a_failing_model_records_failed_and_propagates_the_error() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let ctx = context(&recorder);

        let model: Arc<dyn Model> = Arc::new(StubModel::failing(
            "stub",
            vec![chunk("c1", "partial", usage(1, 1))],
        ));
        let wrapped = RecordedModels::wrap(model, &ctx, "SUMMARY");
        let streamed: Vec<_> = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect()
            .await;
        assert_eq!(streamed.len(), 2, "one chunk then the failure");
        assert!(streamed[0].is_ok());
        assert!(matches!(streamed[1], Err(crate::error::Error::Model(_))));

        let facts = events(&*log).await;
        let end = facts
            .iter()
            .find(|e| e.event_type == "model/end")
            .expect("model/end is recorded for failures too");
        let end = end.data().unwrap();
        assert_eq!(end["status"], "failed");
        assert_eq!(end["errorType"], "model");
        assert_eq!(end["usage"]["inputTokens"], 1, "the last chunk's usage");
        assert!(
            !end.to_string().contains("boom"),
            "the message must not leak into the journal: {end}"
        );

        recorder.close().await;
    }

    #[tokio::test]
    async fn the_policy_sees_before_and_after_with_the_same_call_id() {
        #[derive(Default)]
        struct RecordingPolicy {
            seen: Mutex<Vec<String>>,
        }

        impl ModelCallPolicy for RecordingPolicy {
            fn before_call(&self, call_id: &str, model: &str, _ctx: &RuntimeContext) {
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("before:{call_id}:{model}"));
            }

            fn after_call(
                &self,
                call_id: &str,
                model: &str,
                status: &str,
                usage: Option<&ChatUsage>,
                _ctx: &RuntimeContext,
            ) {
                let total = usage.map(|usage| usage.total_tokens()).unwrap_or(0);
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("after:{call_id}:{model}:{status}:{total}"));
            }
        }

        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let policy = Arc::new(RecordingPolicy::default());
        let dynamic: Arc<dyn ModelCallPolicy> = policy.clone();
        let ctx = context(&recorder)
            .with_extension(MODEL_POLICY_CONTEXT_KEY, ModelCallPolicyHandle(dynamic));

        let model: Arc<dyn Model> =
            Arc::new(StubModel::new("stub", vec![chunk("c1", "hi", usage(2, 3))]));
        let wrapped = RecordedModels::wrap(model, &ctx, "REASONING");
        let _: Vec<_> = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect()
            .await;

        let seen = policy.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].starts_with("before:"), "{seen:?}");
        let call_id = seen[0].split(':').nth(1).unwrap().to_string();
        assert_eq!(seen[1], format!("after:{call_id}:stub:completed:5"));

        recorder.close().await;
    }

    #[tokio::test]
    async fn a_completed_call_is_replayed_from_its_chunks() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let ctx = context(&recorder);
        let model = Arc::new(StubModel::new(
            "stub",
            vec![
                chunk("c1", "hello ", usage(1, 1)),
                chunk("c1", "world", usage(1, 1)),
            ],
        ));
        let wrapped = RecordedModels::wrap(model, &ctx, "REASONING");
        let items: Vec<_> = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect()
            .await;
        assert!(items.iter().all(|item| item.is_ok()));

        let call_id = events(&*log)
            .await
            .into_iter()
            .find(|event| event.event_type == "model/dispatch")
            .and_then(|event| {
                let payload: serde_json::Value = serde_json::from_str(&event.payload_json).ok()?;
                payload
                    .get("modelCallId")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .expect("dispatch carries the call id");

        let replay = recorded_model_response(&*log, &call_id)
            .await
            .unwrap()
            .expect("the finished call is replayable");
        let text: String = replay
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "hello world");
        assert!(recorded_model_response(&*log, "other")
            .await
            .unwrap()
            .is_none());

        recorder.close().await;
    }

    #[tokio::test]
    async fn a_failed_call_is_not_replayed() {
        let log = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let ctx = context(&recorder);
        let wrapped = RecordedModels::wrap(
            Arc::new(StubModel::failing(
                "stub",
                vec![chunk("c1", "half", usage(1, 1))],
            )),
            &ctx,
            "REASONING",
        );
        let _ = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect::<Vec<_>>()
            .await;

        let call_id = events(&*log)
            .await
            .into_iter()
            .find(|event| event.event_type == "model/dispatch")
            .and_then(|event| {
                let payload: serde_json::Value = serde_json::from_str(&event.payload_json).ok()?;
                payload
                    .get("modelCallId")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .expect("dispatch carries the call id");
        assert!(
            recorded_model_response(&*log, &call_id)
                .await
                .unwrap()
                .is_none(),
            "a failed call must be retried, not replayed"
        );

        recorder.close().await;
    }

    #[tokio::test]
    async fn a_call_id_is_stable_for_the_same_turn_and_step() {
        let first = Arc::new(
            InvocationRecorder::open(journal().await, Some("t1"))
                .await
                .unwrap(),
        );
        let a = first.next_model_call_id("REASONING", 3);
        let b = first.next_model_call_id("REASONING", 3);
        assert_ne!(a, b, "two dispatches never share an id");
        assert!(a.ends_with("-3-1"), "{a}");
        assert!(b.ends_with("-3-2"), "{b}");

        let second = Arc::new(
            InvocationRecorder::open(journal().await, Some("t1"))
                .await
                .unwrap(),
        );
        assert_eq!(
            second.next_model_call_id("REASONING", 3),
            a,
            "a resumed recorder recomputes the same first id"
        );
        first.close().await;
        second.close().await;
    }

    /// Fails the test if the provider is asked again.
    struct PanickingModel;

    impl Model for PanickingModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, crate::error::Result<ChatResponse>> {
            panic!("a finished call must be replayed, not requested again");
        }

        fn model_name(&self) -> &str {
            "panicking"
        }
    }

    #[tokio::test]
    async fn a_resumed_run_replays_a_finished_call_instead_of_asking_the_model() {
        let log = journal().await;
        let first = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let ctx = context(&first);
        let wrapped = RecordedModels::wrap(
            Arc::new(StubModel::new(
                "stub",
                vec![chunk("c1", "answered", usage(1, 1))],
            )),
            &ctx,
            "REASONING",
        );
        let _ = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect::<Vec<_>>()
            .await;
        first.close().await;

        let policy = RecordingPolicy {
            replay_recorded_calls: true,
            ..RecordingPolicy::default()
        };
        let second = Arc::new(
            InvocationRecorder::open_with_lease_policy(
                Arc::clone(&log),
                Some("t1"),
                "run-2",
                None,
                std::time::Duration::from_secs(30),
                policy,
            )
            .await
            .unwrap(),
        );
        assert!(second.resumed_turn(), "the second open resumes the turn");
        assert!(second.replay_recorded_calls());
        let ctx = context(&second);
        let wrapped = RecordedModels::wrap(Arc::new(PanickingModel), &ctx, "REASONING");
        let items: Vec<_> = wrapped
            .stream(
                vec![Msg::user("hi")],
                Vec::new(),
                GenerateOptions::default(),
            )
            .collect()
            .await;
        assert_eq!(items.len(), 1, "the replay is one response");
        let response = items[0].as_ref().expect("replayed response");
        let text: String = response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "answered");
        second.close().await;
    }
}
