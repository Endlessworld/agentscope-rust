//! Input types for middleware interception points.
use std::sync::{Arc, Mutex};

use crate::message::{
    ContentBlock, Msg, TextBlock, ToolResultBlock, ToolResultState, ToolUseBlock,
};
use crate::model::{GenerateOptions, Model, ToolSchema};

/// Input for the agent invocation interception point.
#[derive(Debug, Clone)]
pub struct AgentInput {
    /// The input messages.
    ///
    /// For `ReActAgent` this is request input, not the persisted conversation
    /// history. SYSTEM messages here are treated as request-scoped prompt material
    /// and are never written to `AgentState.context`.
    pub messages: Vec<Msg>,
    /// Request-scoped system prompt material.
    ///
    /// This is the Rust equivalent of Java's per-call `HookEvent.systemMsg` /
    /// `CallExecution.systemMsg`: it is frozen once for the call and prepended to
    /// every reasoning request. It is **not** persisted to the conversation
    /// history. Middlewares that build prompt material asynchronously should append
    /// to this field instead of inserting a SYSTEM message into `messages`.
    pub system_prompt: Option<String>,
}

impl AgentInput {
    pub fn new(messages: Vec<Msg>) -> Self {
        Self {
            messages,
            system_prompt: None,
        }
    }

    /// Appends request-scoped system prompt material, separating it from existing
    /// material with a newline when needed.
    pub fn append_system_prompt(&mut self, extra: &str) {
        append_system_prompt_text(&mut self.system_prompt, extra);
    }

    /// Replaces the request-scoped system prompt material.
    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        let prompt = prompt.into();
        self.system_prompt = if prompt.trim().is_empty() {
            None
        } else {
            Some(prompt)
        };
    }
}

/// Merges `extra` into a request-scoped system prompt slot.
///
/// Empty additions are ignored. A non-empty addition is separated from existing
/// material by a single newline (unless the existing material already ends with
/// one), matching Java's `onSystemPrompt` separator behavior.
pub(crate) fn append_system_prompt_text(target: &mut Option<String>, extra: &str) {
    if extra.trim().is_empty() {
        return;
    }
    match target {
        Some(existing) if !existing.is_empty() => {
            if !existing.ends_with('\n') {
                existing.push('\n');
            }
            existing.push_str(extra);
        }
        _ => *target = Some(extra.to_string()),
    }
}

/// Input for the reasoning (model-call) interception point.
#[derive(Debug, Clone)]
pub struct ReasoningInput {
    /// The messages sent to the model.
    ///
    /// When the call has a frozen system prompt, a fresh copy of it is already at
    /// index 0. This is the Rust equivalent of Java's `PreReasoningEvent` carrying
    /// the frozen `systemMsg` plus `inputMessages`.
    ///
    /// Evolving runtime state must be appended at the **tail** with
    /// [`crate::middleware::append_state_reminder`]; rewriting `messages[0]` or any message
    /// that was already sent invalidates the provider prompt cache (project constraint).
    pub messages: Vec<Msg>,
    /// The tool schemas available to the model.
    pub tools: Vec<ToolSchema>,
    /// The generation options.
    pub options: GenerateOptions,
}

impl ReasoningInput {
    pub fn new(messages: Vec<Msg>, tools: Vec<ToolSchema>, options: GenerateOptions) -> Self {
        Self {
            messages,
            tools,
            options,
        }
    }
}

/// Input for the tool-call execution interception point.
#[derive(Debug, Clone)]
pub struct ActingInput {
    /// The tool call blocks to execute.
    pub tool_calls: Vec<ToolUseBlock>,
    /// Where the acting phase's tool results are collected.
    ///
    /// Java acting middlewares resolve the mutable `AgentState` from
    /// `RuntimeContext` and write their own placeholder results into the context
    /// (e.g. `AsyncToolMiddleware.emitPlaceholderAndComplete`). Rust's
    /// `on_acting` receives `&RuntimeContext` only, so the equivalent write goes
    /// through this handle: the agent persists whatever it holds once the stream
    /// ends.
    pub results: ActingResultsHandle,
}

impl ActingInput {
    pub fn new(tool_calls: Vec<ToolUseBlock>) -> Self {
        Self {
            tool_calls,
            results: ActingResultsHandle::new(),
        }
    }

    /// Creates an input bound to an existing results handle.
    pub fn with_results(tool_calls: Vec<ToolUseBlock>, results: ActingResultsHandle) -> Self {
        Self {
            tool_calls,
            results,
        }
    }
}

/// Shared result sink for one acting phase.
///
/// Serves the same purpose as Java's `AtomicReference<List<Entry<ToolUseBlock,
/// ToolResultBlock>>> resultHolder` in `ReActAgent.acting`, with one addition: it
/// also records the phase flags (`executed` / `suspended` / `returnDirect`
/// eligibility) so the agent can decide the short-circuit after the stream ends.
///
/// Results are keyed by tool-call id and **the first writer wins**: when a
/// middleware offloads a call and writes a placeholder, the still-running
/// background execution cannot overwrite what the agent already persisted.
#[derive(Debug, Clone, Default)]
pub struct ActingResultsHandle(Arc<Mutex<ActingResults>>);

#[derive(Debug)]
struct ActingResults {
    entries: Vec<(String, ToolResultBlock)>,
    executed: usize,
    suspended: bool,
    return_direct_eligible: bool,
    finished: bool,
    error: Option<String>,
    /// Structural compaction a middleware asked for (in-dialogue compaction).
    compaction: Option<HistoryCompaction>,
}

/// A structural history compaction requested by a middleware.
///
/// It carries only the **shape** of the rewrite; the acting phase applies it to the
/// conversation it owns. That split matters: `RuntimeContext::state` still holds the
/// snapshot the call started from, so a middleware that rewrote that copy would both drop
/// the messages produced by the current round and leave the synthetic `tool_result` without
/// its `tool_use`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryCompaction {
    /// How many of the newest messages stay verbatim.
    pub keep_last: usize,
}

impl Default for ActingResults {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            executed: 0,
            suspended: false,
            // Optimistic: the phase short-circuits only when every executed result
            // qualifies. `executed == 0` already disqualifies it.
            return_direct_eligible: true,
            finished: false,
            error: None,
            compaction: None,
        }
    }
}

/// A point-in-time view of an [`ActingResultsHandle`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActingResultsSnapshot {
    /// Results in first-write order.
    pub results: Vec<ToolResultBlock>,
    /// Number of calls that actually ran (placeholders do not count).
    pub executed: usize,
    /// Whether any executed call suspended itself.
    pub suspended: bool,
    /// Whether every executed result qualifies for a `returnDirect` short-circuit.
    pub return_direct_eligible: bool,
    /// Whether the acting core ran to completion.
    pub finished: bool,
    /// A run-level failure raised inside the core (a middleware never sees it as an
    /// event, so it is carried here instead of being dropped by the spawned task).
    pub error: Option<String>,
    /// The structural compaction requested by a middleware, if any.
    pub compaction: Option<HistoryCompaction>,
}

impl ActingResultsHandle {
    /// Creates an empty handle.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the result of a call the core actually executed.
    pub fn record(&self, block: ToolResultBlock, return_direct: bool) {
        let mut inner = self.0.lock().unwrap();
        inner.executed += 1;
        inner.suspended |= block.is_suspended();
        inner.return_direct_eligible &= return_direct;
        inner.push_first(&block);
    }

    /// Records a placeholder result for a call a middleware offloaded (or otherwise
    /// answered itself) without executing it.
    ///
    /// The block is marked `Success`, mirroring Java
    /// `AsyncToolMiddleware.emitPlaceholderAndComplete`, which emits
    /// `ToolResultEndEvent(..., ToolResultState.SUCCESS)` for its placeholder.
    pub fn record_placeholder(&self, call: &ToolUseBlock, text: &str) {
        self.record_placeholder_with_state(call, text, ToolResultState::Success);
    }

    /// Records a failed placeholder for a call a middleware answered itself
    /// because its own input was rejected before anything applied.
    pub fn record_error_placeholder(&self, call: &ToolUseBlock, text: &str) {
        self.record_placeholder_with_state(call, text, ToolResultState::Error);
    }

    fn record_placeholder_with_state(
        &self,
        call: &ToolUseBlock,
        text: &str,
        state: ToolResultState,
    ) {
        let block = ToolResultBlock {
            id: Some(call.id.clone()),
            name: Some(call.name.clone()),
            output: vec![ContentBlock::Text(TextBlock::new(text))],
            metadata: Default::default(),
            state,
        };
        let mut inner = self.0.lock().unwrap();
        inner.push_first(&block);
    }

    /// Asks the acting phase to compact the conversation before it persists this phase.
    ///
    /// Only the shape travels: the phase applies [`crate::message::keep_recent_tail`] to the
    /// state it owns, so the messages produced by the current round are part of the cut and the
    /// result appended afterwards always has its `tool_use` in place. Writing
    /// `RuntimeContext::state` instead would be overwritten when the call commits its own
    /// accumulated state, and that snapshot predates the current round anyway.
    pub fn compact_history(&self, keep_last: usize) {
        self.0.lock().unwrap().compaction = Some(HistoryCompaction { keep_last });
    }

    /// Marks the acting core as having run to completion.
    pub fn finish(&self) {
        self.0.lock().unwrap().finished = true;
    }

    /// Records a run-level failure raised by the acting core.
    pub fn fail(&self, message: String) {
        let mut inner = self.0.lock().unwrap();
        if inner.error.is_none() {
            inner.error = Some(message);
        }
    }

    /// Returns a snapshot of the current state.
    pub fn snapshot(&self) -> ActingResultsSnapshot {
        let inner = self.0.lock().unwrap();
        ActingResultsSnapshot {
            results: inner.entries.iter().map(|(_, b)| b.clone()).collect(),
            executed: inner.executed,
            suspended: inner.suspended,
            return_direct_eligible: inner.return_direct_eligible,
            finished: inner.finished,
            error: inner.error.clone(),
            compaction: inner.compaction,
        }
    }
}

impl ActingResults {
    fn push_first(&mut self, block: &ToolResultBlock) {
        match block.id.as_deref() {
            Some(id) if self.entries.iter().any(|(existing, _)| existing == id) => {}
            Some(id) => self.entries.push((id.to_string(), block.clone())),
            // A result without an id cannot be matched against a call; keep it so it
            // is still fed back rather than silently dropped.
            None => self.entries.push((String::new(), block.clone())),
        }
    }
}

/// Input for the raw model API call interception point.
#[derive(Clone)]
pub struct ModelCallInput {
    /// The messages sent to the model.
    pub messages: Vec<Msg>,
    /// The tool schemas available to the model.
    pub tools: Vec<ToolSchema>,
    /// The generation options.
    pub options: GenerateOptions,
    /// The model being invoked.
    pub model: Arc<dyn Model>,
}

impl ModelCallInput {
    pub fn new(
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        options: GenerateOptions,
        model: Arc<dyn Model>,
    ) -> Self {
        Self {
            messages,
            tools,
            options,
            model,
        }
    }
}

/// A boxed event stream produced by a middleware chain step.
pub type EventStream =
    futures::stream::BoxStream<'static, crate::error::Result<crate::event::AgentEvent>>;
