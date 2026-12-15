//! Recoverable tool phases: a `DurableTool` state machine advanced by [`ToolPhaseRunner`].
//!
//! Mirrors Java `DurableTool` + `ToolPhaseRunner`: an Agent-owned tool call is not one effect but
//! a re-entrant phase machine. Each re-entry reads the committed phase record, the operation
//! result it was waiting for, and any signal that woke it, then produces one decision:
//! `Continue` (stay running), `Await` (park on an application signal), `Call` (declare one
//! external operation) or `Complete` (write the final tool response). The decision is committed as
//! one [`Commit`] whose `phase_changes` carry the next phase record and the application-state
//! writes staged by the handler, so tool progress and business state land in the same fenced
//! transaction.

use std::collections::BTreeMap;
use std::sync::Arc;

use agentscope_core::message::ToolUseBlock;
use agentscope_core::tool::ToolValidator;
use agentscope_durable::{
    AppliedResult, Commit, CommitReceipt, DurableError, EventInput, ExecutionResult, Frame, Lease,
    PhaseChanges, Result, RunStepRef, SessionBackend, Signal, StateWrite, ThreadKey,
    ThreadStateStored, ToolBinding, ToolCall, ToolExecution, ToolPhase, TurnStatus, WaitCondition,
};
use serde_json::{json, Map, Value};

/// Identity bounds of the contract (`DurableJson.text`).
fn text(value: &str, name: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().count() > 256 {
        return Err(DurableError::invalid(format!(
            "{name} must contain 1..256 characters"
        )));
    }
    Ok(())
}

/// SHA-256 over the compact JSON rendering; the binding only has to be stable for this host.
fn digest(value: &Value) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    format!("{:x}", Sha256::digest(&bytes))
}

/// The structured result of a completed phase (Java `DurableMessages.ToolResponse`).
fn tool_response(error: bool, text: &str) -> Value {
    json!({
        "type": "tool_response",
        "error": error,
        "content": [{ "type": "text", "text": text }],
    })
}

/// Whether a tool response reports an error.
fn result_error(result: &Value) -> bool {
    result
        .get("error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// A typed application state owned by one thread (Java `ThreadState<T>`).
#[derive(Debug, Clone, PartialEq)]
pub struct StateDefinition {
    name: String,
    version: String,
    initial: Value,
}

impl StateDefinition {
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        initial: Value,
    ) -> Result<Self> {
        let name = name.into();
        let version = version.into();
        text(&name, "state name")?;
        text(&version, "state version")?;
        Ok(Self {
            name,
            version,
            initial,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Reads the stored value, or the initial value at revision zero when it was never written.
    /// A stored value written under another definition version is `INCOMPATIBLE`.
    pub fn read(&self, stored: Option<&ThreadStateStored>) -> Result<StateValue> {
        let Some(stored) = stored else {
            return Ok(StateValue {
                revision: 0,
                value: self.initial.clone(),
            });
        };
        if stored.version != self.version {
            return Err(DurableError::incompatible(format!(
                "State definition changed: {}",
                self.name
            )));
        }
        Ok(StateValue {
            revision: stored.revision,
            value: stored.value.clone(),
        })
    }

    /// A compare-and-set write at `expected_revision`.
    pub fn write(&self, expected_revision: u64, value: Value) -> StateWrite {
        StateWrite {
            name: self.name.clone(),
            version: self.version.clone(),
            expected_revision,
            value,
        }
    }
}

/// A read application-state value and the revision it was read at.
#[derive(Debug, Clone, PartialEq)]
pub struct StateValue {
    pub revision: u64,
    pub value: Value,
}

/// What one phase re-entry decided to do next (Java `DurableTool.Decision`).
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Stay running in the named next phase.
    Continue { phase: String, checkpoint: Value },
    /// Park until an application signal (`x.` prefix) arrives or the deadline passes.
    Await {
        phase: String,
        checkpoint: Value,
        waiting: WaitCondition,
    },
    /// Declare one external operation; `slot` makes the operation identity unique per call.
    Call {
        phase: String,
        checkpoint: Value,
        slot: String,
        operation: String,
        arguments: Value,
    },
    /// Finish with the final tool response (`tool_response` JSON object).
    Complete { result: Value },
}

impl Decision {
    pub fn next(phase: impl Into<String>, checkpoint: Value) -> Result<Self> {
        let phase = phase.into();
        text(&phase, "next phase")?;
        Ok(Self::Continue { phase, checkpoint })
    }

    /// Parks on an application signal. Only an `x.`-prefixed key is an application signal; anything
    /// else is an internal wake key a tool may not invent.
    pub fn await_signal(
        phase: impl Into<String>,
        checkpoint: Value,
        signal: impl Into<String>,
        deadline: i64,
    ) -> Result<Self> {
        let phase = phase.into();
        text(&phase, "resume phase")?;
        let key = signal.into();
        if !key.starts_with("x.") {
            return Err(DurableError::invalid("Expected an application signal key"));
        }
        Ok(Self::Await {
            phase,
            checkpoint,
            waiting: WaitCondition::new(key, deadline)?,
        })
    }

    pub fn call(
        phase: impl Into<String>,
        checkpoint: Value,
        slot: impl Into<String>,
        operation: impl Into<String>,
        arguments: Value,
    ) -> Result<Self> {
        let phase = phase.into();
        let slot = slot.into();
        let operation = operation.into();
        text(&phase, "resume phase")?;
        text(&slot, "operation slot")?;
        text(&operation, "operation name")?;
        if !arguments.is_object() {
            return Err(DurableError::invalid("Expected object arguments"));
        }
        Ok(Self::Call {
            phase,
            checkpoint,
            slot,
            operation,
            arguments,
        })
    }

    pub fn complete(text: impl AsRef<str>) -> Self {
        Self::Complete {
            result: tool_response(false, text.as_ref()),
        }
    }

    pub fn fail(text: impl AsRef<str>) -> Self {
        Self::Complete {
            result: tool_response(true, text.as_ref()),
        }
    }
}

/// One re-entrant phase. Writes are staged until the phase decision is committed.
pub struct ToolPhaseContext {
    pub call_id: String,
    pub thread: ThreadKey,
    pub turn_id: String,
    pub phase: String,
    pub arguments: Value,
    pub checkpoint: Value,
    pub signal: Option<Signal>,
    pub execution: Option<ExecutionResult>,
    pub timed_out: bool,
    pub now: i64,
    states: BTreeMap<String, Option<ThreadStateStored>>,
    writes: BTreeMap<String, StateWrite>,
}

impl ToolPhaseContext {
    /// Reads a state from the snapshot the runner was given. A name that was not preloaded reads
    /// as the definition's initial value at revision zero.
    pub fn state(&self, definition: &StateDefinition) -> Result<StateValue> {
        let stored = self.states.get(definition.name()).and_then(Option::as_ref);
        definition.read(stored)
    }

    /// Stages a compare-and-set write; it lands with this phase's commit. A second write of the
    /// same state in one phase is rejected instead of silently overwriting the first.
    pub fn write(
        &mut self,
        definition: &StateDefinition,
        expected_revision: u64,
        value: Value,
    ) -> Result<()> {
        if self.writes.contains_key(definition.name()) {
            return Err(DurableError::invalid(format!(
                "State already written in this phase: {}",
                definition.name()
            )));
        }
        self.writes.insert(
            definition.name().to_string(),
            definition.write(expected_revision, value),
        );
        Ok(())
    }

    pub fn writes(&self) -> Vec<StateWrite> {
        self.writes.values().cloned().collect()
    }
}

/// A handler maps one phase re-entry to its next decision.
pub type ToolHandler = dyn Fn(&mut ToolPhaseContext) -> Result<Decision> + Send + Sync;

/// An Agent tool with recoverable stages (Java `DurableTool`).
///
/// The binding digest covers the parameter schema, task name, task version and declared
/// operations: a phase committed under another definition is refused by the backend.
pub struct DurableTool {
    name: String,
    version: String,
    parameters: Map<String, Value>,
    operations: BTreeMap<String, ToolBinding>,
    handler: Arc<ToolHandler>,
    binding: String,
}

impl DurableTool {
    /// Defines a recoverable tool (Java `DurableTool.defineTool(schema, version, handler)`).
    pub fn define(
        name: impl Into<String>,
        version: impl Into<String>,
        parameters: Map<String, Value>,
        handler: Arc<ToolHandler>,
    ) -> Result<Self> {
        let name = name.into();
        let version = version.into();
        text(&name, "task name")?;
        text(&version, "task version")?;
        let binding = Self::compute_binding(&name, &version, &parameters, &BTreeMap::new());
        Ok(Self {
            name,
            version,
            parameters,
            operations: BTreeMap::new(),
            handler,
            binding,
        })
    }

    /// Declares one external operation this tool may invoke by name.
    pub fn with_operation(mut self, name: impl Into<String>, binding: ToolBinding) -> Result<Self> {
        let name = name.into();
        text(&name, "operation name")?;
        self.operations.insert(name, binding);
        self.binding = Self::compute_binding(
            &self.name,
            &self.version,
            &self.parameters,
            &self.operations,
        );
        Ok(self)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn binding(&self) -> &str {
        &self.binding
    }

    fn operation(&self, name: &str) -> Result<&ToolBinding> {
        self.operations
            .get(name)
            .ok_or_else(|| DurableError::invalid(format!("Undeclared tool operation: {name}")))
    }

    fn compute_binding(
        name: &str,
        version: &str,
        parameters: &Map<String, Value>,
        operations: &BTreeMap<String, ToolBinding>,
    ) -> String {
        let operations: Value = Value::Object(
            operations
                .iter()
                .map(|(key, binding)| {
                    (
                        key.clone(),
                        json!({ "executor": binding.executor, "digest": binding.digest }),
                    )
                })
                .collect(),
        );
        digest(&json!([parameters, name, version, operations]))
    }
}

/// Advances one admitted tool phase on the owning Turn's lease (Java `ToolPhaseRunner`).
pub struct ToolPhaseRunner;

impl ToolPhaseRunner {
    /// Advances `call` through `tool` on `lease`.
    ///
    /// `states` is the application-state snapshot the handler reads through
    /// [`ToolPhaseContext::state`]; the host preloads the states the tool declares with
    /// [`SessionBackend::application_state`]. Returns the receipt when a commit was written, or
    /// `None` when no commit is needed: the turn is cancelling/pausing, or the wait is already
    /// recorded on the frame.
    pub async fn advance(
        backend: &dyn SessionBackend,
        lease: &Lease,
        tool: &DurableTool,
        call: &ToolUseBlock,
        states: &BTreeMap<String, Option<ThreadStateStored>>,
    ) -> Result<Option<CommitReceipt>> {
        let frame = backend.frame(lease).await?;
        let control = backend.control_state(lease).await?;
        if control.cancellation_requested || control.status == TurnStatus::Pausing {
            return Ok(None);
        }
        let previous = frame.tool_phases.get(&call.id);
        let waiting = previous.and_then(|phase| phase.waiting.clone());
        let signal = waiting.as_ref().and_then(|waiting| {
            frame
                .signals
                .iter()
                .find(|signal| waiting.key == signal.key)
                .cloned()
        });
        if let Some(waiting) = &waiting {
            if signal.is_none() && (waiting.deadline == 0 || frame.now < waiting.deadline) {
                // A mixed batch may return to this call after another interaction changed the
                // Turn wait, so the wait is restated as its own commit — but only when the
                // frame does not already carry it, or repeated ticks would advance the revision
                // forever.
                if frame.turn.status == TurnStatus::Waiting
                    && frame.turn.waiting.as_ref() == Some(waiting)
                {
                    return Ok(None);
                }
                let mut commit = Commit::new(
                    format!("phase-wait:{}:{}", call.id, frame.turn.revision),
                    frame.turn.revision,
                    TurnStatus::Waiting,
                );
                commit.waiting = Some(waiting.clone());
                let receipt = backend.commit(lease, commit).await?;
                return Ok(Some(receipt));
            }
        }
        let operation = completed_operation(&frame, previous)?;
        let arguments = Value::Object(call.input.clone());
        let phase = previous
            .map(|phase| phase.phase.clone())
            .unwrap_or_else(|| "start".to_string());
        let mut context = ToolPhaseContext {
            call_id: call.id.clone(),
            thread: lease.thread.clone(),
            turn_id: lease.turn_id.clone(),
            phase: phase.clone(),
            arguments: arguments.clone(),
            checkpoint: previous
                .map(|phase| phase.checkpoint.clone())
                .unwrap_or(Value::Null),
            signal: signal.clone(),
            execution: operation.and_then(|operation| operation.result.clone()),
            timed_out: waiting.is_some() && signal.is_none(),
            now: frame.now,
            states: states.clone(),
            writes: BTreeMap::new(),
        };
        let decision = match ToolValidator::validate_input(&tool.parameters, &arguments) {
            Some(invalid) => Decision::fail(invalid),
            None => (tool.handler)(&mut context)?,
        };
        let mut intents = Vec::new();
        let next = match decision {
            Decision::Await {
                phase,
                checkpoint,
                waiting,
            } => {
                if !waiting.key.starts_with("x.") {
                    return Err(DurableError::invalid("Expected an application signal key"));
                }
                text(&phase, "resume phase")?;
                ToolPhase {
                    execution_id: None,
                    binding: tool.binding.clone(),
                    phase,
                    checkpoint,
                    waiting: Some(waiting),
                    result: None,
                }
            }
            Decision::Continue {
                phase: next_phase,
                checkpoint,
            } => {
                text(&next_phase, "next phase")?;
                ToolPhase {
                    execution_id: None,
                    binding: tool.binding.clone(),
                    phase: next_phase,
                    checkpoint,
                    waiting: None,
                    result: None,
                }
            }
            Decision::Call {
                phase: next_phase,
                checkpoint,
                slot,
                operation,
                arguments,
            } => {
                text(&next_phase, "resume phase")?;
                text(&slot, "operation slot")?;
                if !arguments.is_object() {
                    return Err(DurableError::invalid("Expected object arguments"));
                }
                let target = tool.operation(&operation)?;
                let child_id = format!("phase-op:{}", digest(&json!([&call.id, &slot])));
                if frame
                    .tools
                    .iter()
                    .any(|item| item.request.call.call_id == child_id)
                {
                    return Err(DurableError::invalid(format!(
                        "Operation slot already used: {slot}"
                    )));
                }
                let child = ToolCall::new(
                    child_id.clone(),
                    target.executor.clone(),
                    operation,
                    arguments,
                )?;
                let child = child.with_binding(target.digest.clone())?;
                let child = child.with_parent_call_id(call.id.clone())?;
                intents.push(child);
                ToolPhase {
                    execution_id: Some(format!("{}:{child_id}", frame.turn.turn_id)),
                    binding: tool.binding.clone(),
                    phase: next_phase,
                    checkpoint,
                    waiting: None,
                    result: None,
                }
            }
            Decision::Complete { result } => ToolPhase {
                execution_id: None,
                binding: tool.binding.clone(),
                phase: phase.clone(),
                checkpoint: Value::Null,
                waiting: None,
                result: Some(result),
            },
        };
        let status = if next.waiting.is_none() && next.execution_id.is_none() {
            TurnStatus::Running
        } else {
            TurnStatus::Waiting
        };
        let commit_id = format!("phase:{}:{}", call.id, frame.turn.revision);
        let status_label = match &next.result {
            Some(result) if result_error(result) => Value::from("FAILED"),
            Some(_) => Value::from("SUCCEEDED"),
            None => serde_json::to_value(status)?,
        };
        let progress = json!({
            "callId": &call.id,
            "phase": &next.phase,
            "status": status_label,
            "phaseWait": &next.waiting,
        });
        let mut applied_results = Vec::new();
        if let Some(operation) = operation {
            let run_id = latest_run_id(backend, lease).await?;
            applied_results.push(AppliedResult {
                execution_id: operation.request.execution_id.clone(),
                applied_at: RunStepRef::new(run_id, None)?,
                lease: None,
            });
        }
        let mut commit = Commit::new(commit_id.clone(), frame.turn.revision, status);
        commit.tools = intents;
        commit.applied_results = applied_results;
        commit.consumed_signals = signal.map(|signal| vec![signal.id]).unwrap_or_default();
        commit.events = vec![EventInput::new(commit_id, "tool.call.updated", progress)];
        commit.waiting = next.waiting.clone();
        commit.phase_changes = Some(PhaseChanges {
            tools: BTreeMap::from([(call.id.clone(), next)]),
            state: context.writes(),
        });
        let receipt = backend.commit(lease, commit).await?;
        Ok(Some(receipt))
    }
}

/// The operation a previous phase record was waiting for; it must be concluded (terminal or
/// `Unknown`) and not yet applied.
///
/// `Unknown` is a business outcome, not a reason to wait forever: it is handed to the handler
/// through [`ToolPhaseContext::execution`] so the handler can decide how to finish the phase.
fn completed_operation<'a>(
    frame: &'a Frame,
    previous: Option<&ToolPhase>,
) -> Result<Option<&'a ToolExecution>> {
    let Some(execution_id) = previous.and_then(|phase| phase.execution_id.as_deref()) else {
        return Ok(None);
    };
    let operation = frame
        .tools
        .iter()
        .find(|item| item.request.execution_id == execution_id)
        .ok_or_else(|| DurableError::conflict("Missing tool phase execution"))?;
    let concluded = operation
        .result
        .as_ref()
        .is_some_and(|result| result.state.concluded());
    if !concluded || operation.applied {
        return Err(DurableError::conflict(
            "Phase execution is not ready for application",
        ));
    }
    Ok(Some(operation))
}

/// The run an applied result is attributed to: the newest run this turn recorded.
async fn latest_run_id(backend: &dyn SessionBackend, lease: &Lease) -> Result<String> {
    let runs = backend
        .runs(&lease.thread, &lease.turn_id, None, 1000)
        .await?;
    runs.items
        .last()
        .map(|run| run.run_id.clone())
        .ok_or_else(|| DurableError::invalid("Result application requires a recorded run"))
}
