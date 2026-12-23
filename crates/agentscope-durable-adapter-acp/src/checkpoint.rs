//! The checkpoint payload this adapter journals and restores.
//!
//! Compatibility is fixed by the durable thread binding (`state_version` is
//! [`crate::config::STATE_VERSION`]): a checkpoint written under another version is refused by
//! the backend before this type is ever asked to decode it.

use agentscope_durable::{DurableError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Version of the payload below.
pub const CHECKPOINT_VERSION: u32 = 1;

/// Where the turn stands inside the ACP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No session exists yet.
    #[default]
    New,
    /// A session exists and no prompt is in flight.
    Ready,
    /// A prompt was dispatched and its response has not been recorded.
    Prompting,
    /// The agent asked something and the turn is waiting for the answer.
    Interacting,
}

/// The kind of client-side question the agent asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    /// `session/request_permission`.
    Permission,
    /// `elicitation/create`.
    Elicitation,
}

impl InteractionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Elicitation => "elicitation",
        }
    }
}

/// The interaction a `Waiting` turn is parked on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingInteraction {
    /// The peer's id for answering the request.
    pub request_id: String,
    /// The durable wait key (`WaitCondition::key`).
    pub key: String,
    pub kind: InteractionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The permission options (or the elicitation `requestedSchema`), verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
    pub deadline: i64,
}

/// Everything a later process needs to continue an ACP conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    pub v: u32,
    /// The profile the session belongs to; a mismatch is refused, never silently re-bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Phase::is_new")]
    pub phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingInteraction>,
    #[serde(default)]
    pub seq: u64,
}

impl Phase {
    fn is_new(&self) -> bool {
        *self == Phase::New
    }
}

impl Checkpoint {
    /// A fresh checkpoint for `agent` (no session yet).
    pub fn fresh(agent: &str) -> Self {
        Self {
            v: CHECKPOINT_VERSION,
            agent: Some(agent.to_string()),
            session_id: None,
            phase: Phase::New,
            prompt_key: None,
            pending: None,
            seq: 0,
        }
    }

    /// Decodes the payload the backend handed the adapter.
    pub fn from_value(value: &Value, agent: &str) -> Result<Self> {
        let fresh = match value {
            Value::Null => true,
            Value::Object(map) => map.is_empty(),
            _ => false,
        };
        if fresh {
            return Ok(Self::fresh(agent));
        }
        let checkpoint: Self = serde_json::from_value(value.clone()).map_err(|error| {
            DurableError::invalid(format!("ACP checkpoint is not valid: {error}"))
        })?;
        if checkpoint.v != CHECKPOINT_VERSION {
            return Err(DurableError::incompatible(format!(
                "ACP checkpoint version {} is not supported (expected {CHECKPOINT_VERSION})",
                checkpoint.v
            )));
        }
        Ok(checkpoint)
    }

    /// Encodes the payload for a commit.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The profile id recorded in the checkpoint, if any.
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    /// Allocates the next event sequence number.
    pub fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    /// Forgets any in-flight prompt or interaction; the session binding is kept.
    pub fn settle_ready(&mut self) {
        self.phase = Phase::Ready;
        self.prompt_key = None;
        self.pending = None;
    }

    /// Whether an in-flight phase was recorded for a turn other than `turn_id`.
    ///
    /// Prompt keys (`{turn_id}:{revision}[#retry{n}]`) and interaction keys
    /// (`acp:interaction:{turn_id}:…`) embed the turn that started them, so a leftover from a
    /// settled turn (for example a `Waiting` turn cancelled by another host, which never runs
    /// the adapter again) can be told apart from the current turn's own in-flight prompt.
    pub fn belongs_to_other_turn(&self, turn_id: &str) -> bool {
        match self.phase {
            Phase::Prompting => self
                .prompt_key
                .as_deref()
                .is_some_and(|key| !key.starts_with(&format!("{turn_id}:"))),
            Phase::Interacting => self.pending.as_ref().is_some_and(|pending| {
                !pending
                    .key
                    .starts_with(&format!("acp:interaction:{turn_id}:"))
            }),
            Phase::New | Phase::Ready => false,
        }
    }
}

/// The durable wait key of an interaction.
pub fn interaction_key(turn_id: &str, kind: InteractionKind, id: &str) -> String {
    let id = if id.trim().is_empty() { "request" } else { id };
    format!("acp:interaction:{turn_id}:{}:{id}", kind.as_str())
}
