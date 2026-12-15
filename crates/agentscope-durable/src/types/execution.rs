//! Tool calls, execution identities and the three-state recovery surface.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Lease, RunStepRef, ThreadKey, ThreadSpec};
use crate::json;
use crate::{DurableError, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub call_id: String,
    pub executor: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    /// Digest of the bound tool catalog entry; required by catalog-backed workers.
    /// The contract wants the key present (nullable), so an unbound call sends `null`.
    #[serde(default)]
    pub binding: Option<String>,
    #[serde(default)]
    pub origin: Option<RunStepRef>,
    /// The parent tool call when this call is nested under another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
}

impl ToolCall {
    pub fn new(
        call_id: impl Into<String>,
        executor: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<Self> {
        let call = Self {
            call_id: call_id.into(),
            executor: executor.into(),
            name: name.into(),
            arguments: json::copy(&arguments),
            binding: None,
            origin: None,
            parent_call_id: None,
        };
        call.validate()?;
        Ok(call)
    }

    pub fn with_binding(mut self, binding: impl Into<String>) -> Result<Self> {
        self.binding = Some(binding.into());
        self.validate()?;
        Ok(self)
    }

    pub fn with_origin(mut self, origin: RunStepRef) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn with_parent_call_id(mut self, parent_call_id: impl Into<String>) -> Result<Self> {
        self.parent_call_id = Some(parent_call_id.into());
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<()> {
        json::text(&self.call_id, "callId")?;
        json::text(&self.executor, "executor")?;
        json::text(&self.name, "tool name")?;
        if let Some(parent_call_id) = &self.parent_call_id {
            json::text(parent_call_id, "parent call ID")?;
            if parent_call_id == &self.call_id {
                return Err(DurableError::invalid("A tool cannot own itself"));
            }
        }
        if let Some(binding) = &self.binding {
            let valid = binding.len() == 64 && binding.chars().all(|c| c.is_ascii_hexdigit());
            if !valid {
                return Err(DurableError::invalid("Invalid tool binding digest"));
            }
        }
        Ok(())
    }

    /// The one durable identity of this call inside a turn.
    ///
    /// Every writer that derives a tool fact from native events uses this, so a call has
    /// exactly one execution record no matter which entry registered it.
    pub fn execution_id(&self, turn_id: &str) -> String {
        format!("{turn_id}:{}", self.call_id)
    }
}

/// Longest an execution id can be: a turn id and a call id, each bounded by [`json::text`], plus
/// the separator between them.
///
/// The identity is *derived*, so it has to be validated against the room its parts may take: a
/// call id of 256 characters (which a legal `ToolCall` may have) plus a 69-character turn id is
/// 326, and checking that against the 256 of a leaf identity made a legal call fail the commit as
/// `INVALID`.
pub const EXECUTION_ID_MAX_CHARS: usize = 256 + 1 + 256;

pub(super) fn check_execution_id(value: &str) -> Result<()> {
    json::text_bounded(value, "executionId", EXECUTION_ID_MAX_CHARS)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionRequest {
    pub execution_id: String,
    pub thread: ThreadKey,
    pub turn_id: String,
    pub call: ToolCall,
}

impl ExecutionRequest {
    pub fn new(
        execution_id: impl Into<String>,
        thread: ThreadKey,
        turn_id: impl Into<String>,
        call: ToolCall,
    ) -> Result<Self> {
        let execution_id = execution_id.into();
        let turn_id = turn_id.into();
        check_execution_id(&execution_id)?;
        json::text(&turn_id, "turnId")?;
        Ok(Self {
            execution_id,
            thread,
            turn_id,
            call,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExecutionState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    NotFound,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolExecutionStatus {
    Requested,
    Waiting,
    Dispatched,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Denied,
    Unknown,
}

impl ExecutionState {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// Whether nothing is still in flight for this effect.
    ///
    /// `Unknown` is a business outcome, not a signal to keep waiting: the effect may or may not
    /// have happened and only an explicit reconciliation can turn it into a known state, so a
    /// turn waiting for it would wait forever. It is *not* [`terminal`](Self::terminal) though:
    /// a turn must never report success while an effect is unknown.
    pub fn concluded(self) -> bool {
        self.terminal() || self == Self::Unknown
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionResult {
    pub state: ExecutionState,
    /// Both fields are required by the contract and nullable there: skipping them would make
    /// the result invalid for a peer that validates against `durable.v1`.
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error: Option<String>,
}

impl ExecutionResult {
    pub fn succeeded(result: Value) -> Self {
        Self {
            state: ExecutionState::Succeeded,
            handle: None,
            result,
            error: None,
        }
    }

    /// The effect may or may not have happened; never retried automatically.
    pub fn unknown(error: impl Into<String>) -> Self {
        Self {
            state: ExecutionState::Unknown,
            handle: None,
            result: Value::Null,
            error: Some(error.into()),
        }
    }

    pub fn missing() -> Self {
        Self {
            state: ExecutionState::NotFound,
            handle: None,
            result: Value::Null,
            error: None,
        }
    }
}

/// A tool result recorded inside the commit that produced it.
///
/// `NOT_FOUND` is never a recordable outcome, so a commit carrying one is rejected before
/// the transaction opens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultRecord {
    pub execution_id: String,
    pub result: ExecutionResult,
}

impl ToolResultRecord {
    pub fn new(execution_id: impl Into<String>, result: ExecutionResult) -> Self {
        Self {
            execution_id: execution_id.into(),
            result,
        }
    }

    pub fn validate(&self) -> Result<()> {
        check_execution_id(&self.execution_id)?;
        if self.result.state == ExecutionState::NotFound {
            return Err(DurableError::invalid(
                "NOT_FOUND is not a recordable execution result",
            ));
        }
        Ok(())
    }
}

/// Durable record of one tool effect: three states plus the run/step that applied it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecution {
    pub request: ExecutionRequest,
    pub dispatch_attempted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ExecutionResult>,
    /// The result is merged into native input/state; `applied_at` prevents double application.
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<RunStepRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationLink {
    pub thread: ThreadKey,
    pub turn_id: String,
}

/// Parent identity of a delegated (child) turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationParent {
    pub thread: ThreadKey,
    pub turn_id: String,
    pub execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RunStepRef>,
}

/// Frozen child binding and input; naming an existing thread reuses its context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationTarget {
    pub child: ThreadSpec,
    #[serde(default)]
    pub input: Value,
    /// The parent does not wait for the child (`durable.v1` `delegationTarget.detached`).
    #[serde(default)]
    pub detached: bool,
    /// Whether the child's completion wakes the parent
    /// (`durable.v1` `delegationTarget.wakeOnCompletion`).
    ///
    /// A record written before the flag existed decodes as `true`: waking was the behaviour it
    /// was relying on.
    #[serde(default = "wake_by_default")]
    pub wake_on_completion: bool,
}

fn wake_by_default() -> bool {
    true
}

impl DelegationTarget {
    /// A delegation that wakes the parent when the child finishes: the policy a caller wants
    /// unless it says otherwise.
    pub fn new(child: ThreadSpec, input: Value) -> Self {
        Self {
            child,
            input,
            detached: false,
            wake_on_completion: true,
        }
    }
}

/// A cancellation before admission has no child; it never creates a runnable task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationView {
    pub parent: ExecutionRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<DelegationLink>,
    pub cancel_requested: bool,
}

/// Result application and its checkpoint commit together, possibly in a later run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedResult {
    pub execution_id: String,
    pub applied_at: RunStepRef,
    /// Lease the application was reported under, when the wire carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
}

/// Host-verified terminal fact for an UNKNOWN effect; evidence is an audit reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionReconciliation {
    pub request_id: String,
    pub result: ExecutionResult,
    pub evidence_ref: String,
}

impl ExecutionReconciliation {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.request_id, "reconciliation requestId")?;
        if !self.result.state.terminal() {
            return Err(DurableError::invalid(
                "Reconciliation requires a verified terminal result",
            ));
        }
        if self.evidence_ref.trim().is_empty() || self.evidence_ref.chars().count() > 2048 {
            return Err(DurableError::invalid(
                "Reconciliation requires an evidence reference",
            ));
        }
        Ok(())
    }
}

/// Base64 output bytes; byte offsets never share the public event cursor namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputPage {
    pub offset: u64,
    pub next_offset: u64,
    pub data: String,
    pub size: u64,
    pub terminal: bool,
    /// Required by the contract and nullable there, so a page without a hole still writes `null`.
    #[serde(default)]
    pub gap: Option<String>,
}
