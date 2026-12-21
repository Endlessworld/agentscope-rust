//! Commits, checkpoints and the public event contract.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    AppliedResult, ModelCallChange, RecoveryPolicy, ResourceValue, RunChange, SessionKey, Signal,
    StepChange, ThreadSpec, ToolCall, ToolExecution, ToolResultRecord, TurnStatus, TurnView,
    WaitCondition,
};
use crate::json;
use crate::{DurableError, Result};

/// Wire contract version shared by local components and transport adapters.
pub const PROTOCOL_VERSION: &str = "durable.v1";

/// Native state binding version; bumped whenever the checkpoint layout changes.
pub const CHECKPOINT_SCHEMA_VERSION: &str = "1";

/// An internal fact to append inside the same transaction as the checkpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventInput {
    pub event_id: String,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
}

impl EventInput {
    pub fn new(event_id: impl Into<String>, event_type: impl Into<String>, data: Value) -> Self {
        Self {
            event_id: event_id.into(),
            event_type: event_type.into(),
            data: json::copy(&data),
            run_id: None,
            step_id: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        json::text(&self.event_id, "eventId")?;
        json::text(&self.event_type, "event type")?;
        if let Some(run_id) = &self.run_id {
            json::text(run_id, "runId")?;
        }
        if let Some(step_id) = &self.step_id {
            json::text(step_id, "stepId")?;
            if self.run_id.is_none() {
                return Err(DurableError::invalid("Step requires a Run"));
            }
        }
        Ok(())
    }
}

/// A committed public fact with a stable cursor.
#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicEvent {
    pub schema_version: String,
    pub event_id: String,
    pub session: SessionKey,
    pub thread_id: String,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub sequence: String,
    pub cursor: String,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub data: Value,
}

/// Best-effort live signal: no durable sequence or cursor, never part of history.
#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveEvent {
    pub schema_version: String,
    pub event_id: String,
    pub session: SessionKey,
    pub thread_id: String,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub occurred_at: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub data: Value,
}

/// Invocation-local input used to publish a live event after its native commit succeeds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveEventInput {
    pub event_id: String,
    pub occurred_at: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventPage {
    pub events: Vec<PublicEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_watermark: Option<String>,
    /// Sequence scanned through by this page; older peers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_sequence: Option<String>,
    /// Session sequence high watermark when the page was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_watermark_sequence: Option<String>,
}

/// A committed snapshot of one session, used for resync after a lost cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub session: SessionKey,
    pub turns: Vec<TurnView>,
    #[serde(default)]
    pub projection: Value,
    pub sequence: String,
    pub cursor: String,
}

/// Opaque native entries appended atomically with checkpoint and effects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalAppend {
    pub expected_position: u64,
    /// Entries exactly as the journal produced them.
    #[serde(default)]
    pub entries: Vec<Value>,
}

/// Private re-entry record for one approved, Agent-owned tool call.
///
/// Mirrors Java `DurableTypes.ToolPhase` / the `toolPhase` wire shape. `result` is the structured
/// `tool_response` object (or `null` while the phase is unfinished); `result`/`waiting`/
/// `execution_id` are mutually exclusive: a phase either waits for one condition, waits for one
/// operation, or finishes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPhase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    pub binding: String,
    pub phase: String,
    #[serde(default)]
    pub checkpoint: Value,
    #[serde(default)]
    pub waiting: Option<WaitCondition>,
    #[serde(default)]
    pub result: Option<Value>,
}

impl ToolPhase {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.binding, "tool binding")?;
        json::text(&self.phase, "tool phase")?;
        if let Some(execution_id) = &self.execution_id {
            json::text(execution_id, "phase execution ID")?;
        }
        if (self.result.is_some() && self.waiting.is_some())
            || (self.execution_id.is_some() && (self.result.is_some() || self.waiting.is_some()))
        {
            return Err(DurableError::invalid(
                "A tool phase can wait for one condition or finish",
            ));
        }
        Ok(())
    }
}

/// Stored application state of one thread. Revision zero denotes the initial value, so a stored
/// value always has a positive revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadStateStored {
    pub version: String,
    pub revision: u64,
    #[serde(default)]
    pub value: Value,
}

impl ThreadStateStored {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.version, "state version")?;
        if self.revision < 1 {
            return Err(DurableError::invalid("State revision must be positive"));
        }
        Ok(())
    }
}

/// Compare-and-set write of one application state, committed with a phase decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateWrite {
    pub name: String,
    pub version: String,
    pub expected_revision: u64,
    #[serde(default)]
    pub value: Value,
}

impl StateWrite {
    pub fn validate(&self) -> Result<()> {
        json::text(&self.name, "state name")?;
        json::text(&self.version, "state version")?;
        Ok(())
    }
}

/// Tool progress and application-state writes that land in the same fenced commit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseChanges {
    #[serde(default)]
    pub tools: BTreeMap<String, ToolPhase>,
    #[serde(default)]
    pub state: Vec<StateWrite>,
}

impl PhaseChanges {
    pub fn validate(&self) -> Result<()> {
        for (call_id, phase) in &self.tools {
            json::text(call_id, "call ID")?;
            phase.validate()?;
        }
        for write in &self.state {
            write.validate()?;
        }
        let mut names = std::collections::BTreeSet::new();
        for write in &self.state {
            if !names.insert(write.name.as_str()) {
                return Err(DurableError::invalid("Duplicate state write"));
            }
        }
        Ok(())
    }
}

/// One fenced state transition. Every field is optional except the identity and target status.
#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub commit_id: String,
    pub expected_revision: u64,
    /// Native state at the end of this commit.
    ///
    /// `null` keeps the checkpoint a previous commit wrote: only a commit that carries native
    /// state needs to send it, and re-sending an unchanged snapshot makes every journal fact
    /// serialize and hash the whole conversation.
    #[serde(default)]
    pub checkpoint: Value,
    #[serde(default)]
    pub tools: Vec<ToolCall>,
    /// Execution ids dispatched by this commit, applied after the intents above.
    #[serde(default)]
    pub dispatches: Vec<String>,
    /// Results observed by this commit, applied after the dispatches.
    #[serde(default)]
    pub results: Vec<ToolResultRecord>,
    #[serde(default)]
    pub applied_results: Vec<AppliedResult>,
    #[serde(default)]
    pub consumed_signals: Vec<String>,
    /// Unknown tool outcomes the turn reports as understood warnings instead of refusing
    /// success. Applied after this commit's results; each id must name a tool of this turn
    /// whose result is still `Unknown`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acknowledged_unknowns: Vec<String>,
    #[serde(default)]
    pub events: Vec<EventInput>,
    pub status: TurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WaitCondition>,
    #[serde(default)]
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<JournalAppend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunChange>,
    #[serde(default)]
    pub steps: Vec<StepChange>,
    /// Model calls this commit observed (a dispatch, its ending, or both).
    ///
    /// Skipped when empty so that a commit which observes no model call serializes to exactly the
    /// bytes it did before this fact existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_calls: Vec<ModelCallChange>,
    /// Tool progress and application-state writes applied with this commit.
    ///
    /// The wire key is Java's `changes`; `phaseChanges` is accepted as an alias on decode. An
    /// older commit that never carried one leaves the field absent.
    #[serde(
        default,
        rename = "changes",
        alias = "phaseChanges",
        skip_serializing_if = "Option::is_none"
    )]
    pub phase_changes: Option<PhaseChanges>,
}

impl Commit {
    pub fn new(commit_id: impl Into<String>, expected_revision: u64, status: TurnStatus) -> Self {
        Self {
            commit_id: commit_id.into(),
            expected_revision,
            checkpoint: Value::Null,
            tools: Vec::new(),
            dispatches: Vec::new(),
            results: Vec::new(),
            applied_results: Vec::new(),
            consumed_signals: Vec::new(),
            acknowledged_unknowns: Vec::new(),
            events: Vec::new(),
            status,
            waiting: None,
            output: Value::Null,
            error: None,
            journal: None,
            run: None,
            steps: Vec::new(),
            model_calls: Vec::new(),
            phase_changes: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        json::text(&self.commit_id, "commitId")?;
        if matches!(
            self.status,
            TurnStatus::Queued | TurnStatus::Pausing | TurnStatus::Cancelling
        ) {
            return Err(DurableError::invalid("Invalid commit revision/status"));
        }
        for tool in &self.tools {
            tool.validate()?;
        }
        for execution_id in &self.dispatches {
            super::execution::check_execution_id(execution_id)?;
        }
        for execution_id in &self.acknowledged_unknowns {
            super::execution::check_execution_id(execution_id)?;
        }
        for record in &self.results {
            record.validate()?;
        }
        for event in &self.events {
            event.validate()?;
        }
        if let Some(run) = &self.run {
            run.validate()?;
        }
        for step in &self.steps {
            step.validate()?;
        }
        for call in &self.model_calls {
            call.validate()?;
        }
        if let Some(changes) = &self.phase_changes {
            changes.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitReceipt {
    pub commit_id: String,
    pub digest: String,
    pub revision: u64,
    pub cursor: String,
}

/// Frozen identity of a checkpoint: only restorable under the same binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointMetadata {
    pub schema_version: String,
    pub harness: String,
    pub definition_version: String,
    pub state_version: String,
    pub position: String,
    pub digest: String,
}

impl CheckpointMetadata {
    /// Whether this checkpoint was frozen for `definition`: schema version and binding identity
    /// all agree. The integrity of the payload is checked separately by [`Self::verify`].
    pub fn matches(&self, definition: &ThreadSpec) -> bool {
        self.schema_version == CHECKPOINT_SCHEMA_VERSION
            && definition.harness() == self.harness
            && definition.definition_version() == self.definition_version
            && definition.state_version() == self.state_version
    }

    pub fn verify(&self, definition: &ThreadSpec, checkpoint: &Value) -> Result<()> {
        if !self.matches(definition) {
            return Err(DurableError::incompatible(
                "Checkpoint binding/version mismatch",
            ));
        }
        let position_valid = !self.position.is_empty()
            && !self.position.starts_with('0')
            && self.position.chars().all(|c| c.is_ascii_digit());
        if !position_valid || !json::matches(&self.digest, checkpoint) {
            return Err(DurableError::invalid("Checkpoint integrity check failed"));
        }
        Ok(())
    }
}

/// Eligibility of one checkpoint for explicit history operations.
///
/// A candidate still needs native validation before it can be restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CheckpointEligibility {
    Candidate,
    Unsettled,
    Restricted,
    IncompatibleBinding,
    RestorerUnavailable,
}

/// Public metadata and the current seal, without a native checkpoint or journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointCandidate {
    pub metadata: CheckpointMetadata,
    pub settled: bool,
    pub eligibility: CheckpointEligibility,
    /// History position this candidate was recorded at.
    #[serde(default)]
    pub position: u64,
    /// Journal position covered by the checkpoint.
    #[serde(default)]
    pub journal_position: u64,
    /// Journal branch the checkpoint belongs to.
    #[serde(default)]
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointView {
    pub definition: ThreadSpec,
    pub metadata: CheckpointMetadata,
    pub checkpoint: Value,
    pub journal_position: u64,
    /// Journal branch this checkpoint belongs to.
    #[serde(default)]
    pub branch: String,
    /// History position this checkpoint was recorded at (the key suffix).
    #[serde(default)]
    pub position: u64,
    pub settled: bool,
}

/// A settled baseline prepared by a native adapter; installing it requires an idle target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Restoration {
    pub request_id: String,
    pub expected_position: u64,
    pub target: ThreadSpec,
    pub checkpoint: Value,
    #[serde(default)]
    pub journal: Vec<Value>,
    #[serde(default)]
    pub resources: Vec<ResourceValue>,
    /// Recovery policy pinned for the restored thread, when the request carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<RecoveryPolicy>,
}

/// The material state a worker needs to make progress on one thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Frame {
    pub definition: ThreadSpec,
    pub turn: TurnView,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub checkpoint: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_metadata: Option<CheckpointMetadata>,
    #[serde(default)]
    pub tools: Vec<ToolExecution>,
    #[serde(default)]
    pub signals: Vec<Signal>,
    /// Re-entry records of recoverable tool calls, keyed by call id (Java `Frame.toolPhases`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_phases: BTreeMap<String, ToolPhase>,
    pub now: i64,
}

/// A selection within one session's committed stream, retaining its original cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

impl EventFilter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        for (value, name) in [
            (self.thread_id.as_deref(), "threadId"),
            (self.turn_id.as_deref(), "turnId"),
            (self.run_id.as_deref(), "runId"),
        ] {
            if let Some(value) = value {
                json::text(value, name)?;
            }
        }
        if (self.turn_id.is_some() && self.thread_id.is_none())
            || (self.run_id.is_some() && self.turn_id.is_none())
        {
            return Err(DurableError::invalid(
                "Event filter requires parent identities",
            ));
        }
        Ok(())
    }

    pub fn matches(&self, event: &PublicEvent) -> bool {
        self.matches_ids(
            Some(&event.thread_id),
            Some(&event.turn_id),
            event.run_id.as_deref(),
        )
    }

    pub fn matches_live(&self, event: &LiveEvent) -> bool {
        self.matches_ids(
            Some(&event.thread_id),
            Some(&event.turn_id),
            event.run_id.as_deref(),
        )
    }

    /// `turn_id`/`run_id` are always present on committed events, absent on some live ones.
    fn matches_ids(&self, thread: Option<&str>, turn: Option<&str>, run: Option<&str>) -> bool {
        let field_matches = |filter: &Option<String>, value: Option<&str>| match filter {
            None => true,
            Some(expected) => value == Some(expected.as_str()),
        };
        field_matches(&self.thread_id, thread)
            && field_matches(&self.turn_id, turn)
            && field_matches(&self.run_id, run)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::run::RunStepRef;
    use crate::types::turn::Lease;

    #[test]
    fn older_restoration_and_applied_results_still_load() {
        let restoration: Restoration = serde_json::from_value(json!({
            "requestId": "r1",
            "expectedPosition": 0,
            "target": {
                "key": {
                    "session": { "namespace": "ns", "sessionId": "s1" },
                    "threadId": "main"
                },
                "binding": {
                    "harness": "harness-a",
                    "definitionVersion": "def-1",
                    "stateVersion": "state-1"
                }
            },
            "checkpoint": { "messages": [] },
            "journal": [],
            "resources": []
        }))
        .expect("an older restoration loads");
        assert!(restoration.policy.is_none());
        let serialized = serde_json::to_value(&restoration).expect("serialize");
        assert!(
            serialized.get("policy").is_none(),
            "absent policy stays absent"
        );

        let applied: AppliedResult = serde_json::from_value(json!({
            "executionId": "turn-1:call-1",
            "appliedAt": { "runId": "run-1" }
        }))
        .expect("an older applied result loads");
        assert!(applied.lease.is_none());
        let serialized = serde_json::to_value(&applied).expect("serialize");
        assert!(serialized.get("lease").is_none());
    }

    #[test]
    fn new_wire_fields_use_the_java_names() {
        let mut restoration: Restoration = serde_json::from_value(json!({
            "requestId": "r1",
            "expectedPosition": 0,
            "target": {
                "key": {
                    "session": { "namespace": "ns", "sessionId": "s1" },
                    "threadId": "main"
                },
                "binding": {
                    "harness": "harness-a",
                    "definitionVersion": "def-1",
                    "stateVersion": "state-1"
                }
            },
            "checkpoint": null
        }))
        .expect("restoration");
        restoration.policy = Some(RecoveryPolicy::defaults());
        let serialized = serde_json::to_value(&restoration).expect("serialize");
        assert_eq!(serialized["policy"]["maxRetries"], json!(6));

        let lease = Lease {
            thread: restoration.target.key.clone(),
            turn_id: "turn-1".to_string(),
            owner: "owner-1".to_string(),
            epoch: 1,
            expires_at: 1_000,
        };
        let applied = AppliedResult {
            execution_id: "turn-1:call-1".to_string(),
            applied_at: RunStepRef::new("run-1", None).expect("origin"),
            lease: Some(lease),
        };
        let serialized = serde_json::to_value(&applied).expect("serialize");
        assert_eq!(serialized["lease"]["turnId"], json!("turn-1"));
        assert_eq!(serialized["lease"]["thread"]["threadId"], json!("main"));
    }

    #[test]
    fn an_older_commit_without_phase_changes_still_loads() {
        let commit: Commit = serde_json::from_value(json!({
            "commitId": "c1",
            "expectedRevision": 0,
            "checkpoint": null,
            "status": "RUNNING"
        }))
        .expect("an older commit loads");
        assert!(commit.phase_changes.is_none());
        let serialized = serde_json::to_value(&commit).expect("serialize");
        assert!(
            serialized.get("changes").is_none(),
            "an absent phase change stays absent on the wire"
        );
    }

    #[test]
    fn phase_changes_use_the_java_wire_names() {
        let commit: Commit = serde_json::from_value(json!({
            "commitId": "c1",
            "expectedRevision": 0,
            "status": "WAITING",
            "changes": {
                "tools": {
                    "call-1": {
                        "binding": "b1",
                        "phase": "verify",
                        "checkpoint": { "step": 1 },
                        "waiting": { "key": "x.receipt.R42", "deadline": 0 },
                        "result": null
                    }
                },
                "state": [
                    { "name": "refund", "version": "1", "expectedRevision": 0, "value": "verified" }
                ]
            }
        }))
        .expect("phase changes load");
        let changes = commit.phase_changes.as_ref().expect("changes");
        assert_eq!(changes.tools["call-1"].phase, "verify");
        assert_eq!(
            changes.tools["call-1"].waiting,
            Some(WaitCondition {
                key: "x.receipt.R42".to_string(),
                deadline: 0
            })
        );
        assert!(changes.tools["call-1"].result.is_none());
        assert_eq!(changes.state[0].expected_revision, 0);
        let serialized = serde_json::to_value(&commit).expect("serialize");
        assert!(serialized.get("phaseChanges").is_none());
        assert_eq!(
            serialized["changes"]["tools"]["call-1"]["phase"],
            json!("verify")
        );
        assert_eq!(
            serialized["changes"]["state"][0]["expectedRevision"],
            json!(0)
        );

        let aliased: Commit = serde_json::from_value(json!({
            "commitId": "c1",
            "expectedRevision": 0,
            "status": "RUNNING",
            "phaseChanges": { "tools": {}, "state": [] }
        }))
        .expect("the descriptive alias also loads");
        assert!(aliased.phase_changes.is_some());
    }

    #[test]
    fn stored_application_state_validates_its_version_and_revision() {
        let stored = ThreadStateStored {
            version: "1".to_string(),
            revision: 1,
            value: json!("verified"),
        };
        stored.validate().expect("a written state is valid");
        let invalid = ThreadStateStored {
            version: "1".to_string(),
            revision: 0,
            value: Value::Null,
        };
        assert_eq!(
            invalid.validate().expect_err("zero").code(),
            crate::ErrorCode::Invalid
        );
    }
}
