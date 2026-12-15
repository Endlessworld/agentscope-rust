//! Invocation facts: runs, steps, model calls and the changes a commit may declare.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{DelegationLink, ThreadKey, TurnView};
use crate::json;
use crate::{DurableError, Result};

/// A position inside the enclosing thread/turn; auxiliary operations may have no step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStepRef {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
}

impl RunStepRef {
    pub fn new(run_id: impl Into<String>, step_id: Option<String>) -> Result<Self> {
        let run_id = run_id.into();
        json::text(&run_id, "runId")?;
        if let Some(step_id) = &step_id {
            json::text(step_id, "stepId")?;
        }
        Ok(Self { run_id, step_id })
    }
}

/// One actual native invocation; it never owns the logical task queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RunStatus {
    Prepared,
    Running,
    Completed,
    Stopped,
    Failed,
    Lost,
}

impl RunStatus {
    pub fn terminal(self) -> bool {
        !matches!(self, Self::Prepared | Self::Running)
    }
}

#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunView {
    pub thread: ThreadKey,
    pub turn_id: String,
    pub run_id: String,
    pub request_id: String,
    pub owner: String,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_run_id: Option<String>,
    pub status: RunStatus,
    pub prepared_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunPage {
    pub items: Vec<RunView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StepStatus {
    Running,
    Completed,
    Stopped,
    Failed,
    Lost,
}

impl StepStatus {
    pub fn terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StepPhase {
    Reasoning,
    Acting,
    Finalization,
}

#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepView {
    pub thread: ThreadKey,
    pub turn_id: String,
    pub run_id: String,
    pub step_id: String,
    pub index: i32,
    pub status: StepStatus,
    pub phase: StepPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from_step_id: Option<String>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepPage {
    pub items: Vec<StepView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ModelStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Lost,
}

impl ModelStatus {
    /// Whether the call reached an observed ending.
    pub fn terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// A model call cannot reveal retries hidden inside an uninstrumented implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ModelObservation {
    ModelCall,
    ProviderAttempts,
}

/// Known token counts. Missing values stay absent; details are subsets, not extra tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, i64>,
}

impl TokenUsage {
    pub fn plus(&self, other: &Self) -> Result<Self> {
        let mut details = self.details.clone();
        for (key, value) in &other.details {
            let merged = details.get(key).copied().unwrap_or(0);
            details.insert(
                key.clone(),
                merged.checked_add(*value).ok_or_else(overflow)?,
            );
        }
        Ok(Self {
            input_tokens: sum(self.input_tokens, other.input_tokens)?,
            output_tokens: sum(self.output_tokens, other.output_tokens)?,
            details,
        })
    }

    pub fn validate(&self) -> Result<()> {
        for count in [self.input_tokens, self.output_tokens]
            .into_iter()
            .flatten()
        {
            if count < 0 {
                return Err(DurableError::invalid("Token counts must be nonnegative"));
            }
        }
        if self.details.values().any(|value| *value < 0) {
            return Err(DurableError::invalid("Token details must be nonnegative"));
        }
        Ok(())
    }
}

fn sum(left: Option<i64>, right: Option<i64>) -> Result<Option<i64>> {
    match (left, right) {
        (None, None) => Ok(None),
        (Some(value), None) | (None, Some(value)) => Ok(Some(value)),
        (Some(left), Some(right)) => left.checked_add(right).map(Some).ok_or_else(overflow),
    }
}

fn overflow() -> DurableError {
    DurableError::invalid("Token counts overflow")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequestView {
    pub request_id: String,
    pub attempt: i32,
    pub provider: String,
    pub status: ModelStatus,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_millis: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub usage_complete: bool,
    /// A queued reply collected in this run contributes usage without a second call.
    #[serde(default, skip_serializing_if = "is_false")]
    pub collecting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
}

/// A logical call with its observed requests. A replay refers to the original call.
///
/// `runId`/`stepId`/`iteration`/`model` are optional because the Rust loop does not produce
/// run/step facts, and `model/dispatch` does not name the model: a value nobody observed is
/// absent (and costs no bytes), never a placeholder.
#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCallView {
    pub thread: ThreadKey,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub model_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<i32>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_millis: Option<i64>,
    pub status: ModelStatus,
    pub observation: ModelObservation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub usage_complete: bool,
    /// A queued reply whose usage belongs to the receiving run, not to a new call.
    #[serde(default, skip_serializing_if = "is_false")]
    pub collecting: bool,
    #[serde(default)]
    pub requests: Vec<ModelRequestView>,
}

/// One observed state of a model call, carried by a commit.
///
/// A dispatch and its ending arrive in different native journal batches, so a change is an
/// upsert by id that only carries what *it* observed: `provider` opens a provider attempt (it
/// is the model the ending named), and `status` settles it. Nothing here copies the request
/// body: when the host's [`RecordingPolicy`] records it, it stays the journal's own
/// `request/prepared` fact, addressed by the same `requestId`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCallChange {
    pub model_call_id: String,
    pub status: ModelStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    /// The provider (model name in this implementation) of the attempt this change opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub usage_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
}

impl ModelCallChange {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.model_call_id, "modelCallId")?;
        for value in [
            self.model.as_deref(),
            self.purpose.as_deref(),
            self.step_id.as_deref(),
            self.provider.as_deref(),
            self.error_type.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            json::text(value, "model call metadata")?;
        }
        if let Some(usage) = &self.usage {
            usage.validate()?;
        }
        if self.status == ModelStatus::Running && self.usage.is_some() {
            return Err(DurableError::invalid(
                "A running model call has no final usage",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCallPage {
    pub items: Vec<ModelCallView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn usage_complete_default() -> bool {
    true
}

/// Committed consumption totals. Unknown token counters stay absent; `complete` is false when
/// any contributing measurement was missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub retries: u64,
    #[serde(default)]
    pub tokens: TokenUsage,
    #[serde(default = "usage_complete_default")]
    pub complete: bool,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            calls: 0,
            requests: 0,
            retries: 0,
            tokens: TokenUsage::default(),
            complete: true,
        }
    }
}

impl UsageTotals {
    /// Known input + output tokens; absent counters count as zero, never invent a value.
    pub fn known_tokens(&self) -> i64 {
        self.tokens
            .input_tokens
            .unwrap_or(0)
            .saturating_add(self.tokens.output_tokens.unwrap_or(0))
    }
}

/// Model calls attributed to the first attempt; retries keep their own provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageModel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default)]
    pub usage: UsageTotals,
}

/// One tool is counted once per call id; only explicitly reported usage is included.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTool {
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub reports: u64,
    #[serde(default)]
    pub tokens: TokenUsage,
}

/// Durable usage view derived from committed model and tool facts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableUsage {
    #[serde(default)]
    pub total: UsageTotals,
    #[serde(default)]
    pub models: Vec<UsageModel>,
    #[serde(default)]
    pub tools: BTreeMap<String, UsageTool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct UsageCounts {
    calls: u64,
    requests: u64,
    retries: u64,
    tokens: TokenUsage,
    complete: bool,
}

impl UsageCounts {
    fn new() -> Self {
        Self {
            calls: 0,
            requests: 0,
            retries: 0,
            tokens: TokenUsage::default(),
            complete: true,
        }
    }

    fn add(
        &mut self,
        starts: u64,
        attempts: u64,
        repeated: u64,
        usage: Option<&TokenUsage>,
        measured: bool,
    ) -> Result<()> {
        self.calls = self.calls.saturating_add(starts);
        self.requests = self.requests.saturating_add(attempts);
        self.retries = self.retries.saturating_add(repeated);
        if let Some(usage) = usage {
            usage.validate()?;
            self.tokens = self.tokens.plus(usage)?;
        }
        self.complete &= measured;
        Ok(())
    }

    fn totals(&self) -> UsageTotals {
        UsageTotals {
            calls: self.calls,
            requests: self.requests,
            retries: self.retries,
            tokens: self.tokens.clone(),
            complete: self.complete,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UsageKey {
    provider: Option<String>,
    model: Option<String>,
    purpose: Option<String>,
}

/// Accumulates a [`DurableUsage`] view from model calls and tool results.
///
/// The accumulator is a pure derivation: the same committed facts always produce the same
/// totals, and a call id (model or tool) contributes at most once. A collecting model call
/// (a queued reply collected in this run) contributes its attempts and usage but no new call.
#[derive(Debug, Clone)]
pub struct UsageAccumulator {
    total: UsageCounts,
    models: Vec<(UsageKey, UsageCounts)>,
    tools: BTreeMap<String, UsageTool>,
    seen_calls: BTreeSet<String>,
    seen_tools: BTreeSet<String>,
}

impl Default for UsageAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageAccumulator {
    pub fn new() -> Self {
        Self {
            total: UsageCounts::new(),
            models: Vec::new(),
            tools: BTreeMap::new(),
            seen_calls: BTreeSet::new(),
            seen_tools: BTreeSet::new(),
        }
    }

    pub fn model(&mut self, call: &ModelCallView) -> Result<()> {
        if !self.seen_calls.insert(call.model_call_id.clone()) {
            return Ok(());
        }
        let collecting = call.collecting;
        let starts = if collecting { 0 } else { 1 };
        let attempts = call.requests.len() as u64;
        let requests_complete = call
            .requests
            .iter()
            .all(|request| request.usage_complete && request.usage.is_some());
        let total_complete = call.usage_complete && requests_complete;
        self.total.add(
            starts,
            attempts,
            attempts.saturating_sub(1),
            call.usage.as_ref(),
            total_complete,
        )?;
        if call.requests.is_empty() {
            self.bucket(None, call)
                .add(starts, 0, 0, call.usage.as_ref(), call.usage_complete)?;
            return Ok(());
        }
        for request in &call.requests {
            let first = request.attempt == 1;
            let measured = request.usage_complete && request.usage.is_some() && call.usage_complete;
            self.bucket(Some(request.provider.clone()), call).add(
                if first { starts } else { 0 },
                1,
                if first { 0 } else { 1 },
                request.usage.as_ref(),
                measured,
            )?;
        }
        Ok(())
    }

    fn bucket(&mut self, provider: Option<String>, call: &ModelCallView) -> &mut UsageCounts {
        let key = UsageKey {
            provider,
            model: call.model.clone(),
            purpose: call.purpose.clone(),
        };
        if let Some(index) = self.models.iter().position(|(known, _)| *known == key) {
            return &mut self.models[index].1;
        }
        self.models.push((key, UsageCounts::new()));
        match self.models.last_mut() {
            Some((_, counts)) => counts,
            None => unreachable!("a bucket was just inserted"),
        }
    }

    pub fn tool(&mut self, call_id: &str, name: &str, usage: Option<&TokenUsage>) -> Result<()> {
        if !self.seen_tools.insert(call_id.to_string()) {
            return Ok(());
        }
        let entry = self.tools.entry(name.to_string()).or_default();
        entry.calls = entry.calls.saturating_add(1);
        if let Some(usage) = usage {
            usage.validate()?;
            entry.reports = entry.reports.saturating_add(1);
            entry.tokens = entry.tokens.plus(usage)?;
        }
        Ok(())
    }

    pub fn snapshot(self) -> DurableUsage {
        let models = self
            .models
            .into_iter()
            .map(|(key, counts)| UsageModel {
                provider: key.provider,
                model: key.model,
                purpose: key.purpose,
                usage: counts.totals(),
            })
            .collect();
        DurableUsage {
            total: self.total.totals(),
            models,
            tools: self.tools,
        }
    }
}

/// Read-only relations observed at one committed revision of a turn.
///
/// Mirrors the Java `turnTaskGraph` shape using the existing run/step/model/tool facts. This
/// backend does not derive scheduling blockers yet, so `blockers` stays empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTaskGraph {
    pub turn: TurnView,
    #[serde(default)]
    pub blockers: Vec<TurnBlocker>,
    #[serde(default)]
    pub runs: Vec<RunView>,
    #[serde(default)]
    pub steps: Vec<StepView>,
    #[serde(default)]
    pub models: Vec<TurnTaskGraphModel>,
    #[serde(default)]
    pub tools: Vec<TurnTaskGraphTool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnBlocker {
    pub kind: String,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub ready_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTaskGraphModel {
    pub id: String,
    pub origin: RunStepRef,
    pub status: ModelStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTaskGraphTool {
    pub call_id: String,
    pub name: Option<String>,
    pub execution_id: Option<String>,
    pub status: super::ToolExecutionStatus,
    pub origin: Option<RunStepRef>,
    pub applied: bool,
    pub applied_at: Option<RunStepRef>,
    pub phase: Option<String>,
    pub waiting: Option<serde_json::Value>,
    pub child: Option<DelegationLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
}

/// Invocation facts commit with the native checkpoint; only takeover may declare `Lost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunChange {
    pub run_id: String,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl RunChange {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.run_id, "runId")?;
        if matches!(self.status, RunStatus::Prepared | RunStatus::Lost) {
            return Err(DurableError::invalid(
                "Run status is owned by the execution host",
            ));
        }
        if self.status.terminal() {
            let outcome = self.outcome.as_deref().unwrap_or_default();
            json::text(outcome, "run outcome")?;
        } else if self.outcome.is_some() || self.reason.is_some() {
            return Err(DurableError::invalid(
                "A running invocation has no final outcome",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepChange {
    pub run_id: String,
    pub step_id: String,
    pub status: StepStatus,
    pub phase: StepPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl StepChange {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.run_id, "runId")?;
        json::text(&self.step_id, "stepId")?;
        if self.status == StepStatus::Lost {
            return Err(DurableError::invalid(
                "Only takeover may declare a lost Step",
            ));
        }
        if let Some(step) = &self.resumed_from_step_id {
            json::text(step, "resumedFromStepId")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub items: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// A pending interaction surfaced for inspection (permission request, user question, ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Interaction {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub id: String,
    pub request_id: String,
    pub turn_id: String,
    pub key: String,
    pub kind: String,
    pub status: String,
    pub automatic: bool,
    #[serde(default)]
    pub call: serde_json::Value,
}
