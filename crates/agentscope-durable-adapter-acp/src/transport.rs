//! The ACP peer boundary: everything the adapter and the executor need from an ACP agent.
//!
//! A peer is a live connection to one ACP agent. The trait is deliberately JSON-shaped: payloads
//! the protocol does not pin down (content blocks, permission options, usage, elicitation
//! schemas) travel verbatim, so a newer agent's fields survive without this crate knowing them.

use std::sync::Arc;

use agentscope_durable::{DurableError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

pub use crate::checkpoint::InteractionKind;
use crate::config::PermissionPolicy;

/// What an ACP `initialize` response advertised about the agent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// `loadSession`: `session/load` may reattach to an existing session.
    #[serde(default)]
    pub load_session: bool,
    /// The raw `promptCapabilities` object (or `null`).
    #[serde(default)]
    pub prompt_capabilities: Value,
    /// The raw `sessionCapabilities` object (or `null`) — modes, models, fork, rewind, ….
    #[serde(default)]
    pub session_capabilities: Value,
    /// The raw `authMethods` list.
    #[serde(default)]
    pub auth_methods: Vec<Value>,
    /// The complete `agentCapabilities` object, verbatim.
    #[serde(default)]
    pub raw: Value,
}

/// The client-side facts the adapter advertises in `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInit {
    pub name: String,
    pub version: String,
    pub fs_read: bool,
    pub fs_write: bool,
    pub terminal: bool,
    pub elicitation_form: bool,
    pub plan: bool,
    pub session_notices: bool,
    pub compaction: bool,
}

impl Default for ClientInit {
    fn default() -> Self {
        Self {
            name: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            fs_read: false,
            fs_write: false,
            terminal: false,
            elicitation_form: false,
            plan: false,
            session_notices: false,
            compaction: false,
        }
    }
}

/// How one `session/prompt` ended.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PromptResult {
    /// The ACP `stopReason` (`end_turn`, `cancelled`, `refusal`, …).
    pub stop_reason: String,
    /// The raw ACP `usage` object, when the agent reported one.
    pub usage: Option<Value>,
}

/// The agent asked the client to decide something.
#[derive(Debug, Clone, PartialEq)]
pub struct InteractionRequest {
    /// The peer's id for answering the request.
    pub request_id: String,
    pub kind: InteractionKind,
    /// The raw ACP request params (`RequestPermissionRequest` / `CreateElicitationRequest`).
    pub payload: Value,
    /// The tool call the permission is about, when the request names one.
    pub tool_call_id: Option<String>,
    /// Permission options, verbatim; empty for an elicitation (its `payload` carries the schema).
    pub options: Vec<Value>,
}

/// One event a running prompt reports to its caller.
#[derive(Debug, Clone, PartialEq)]
pub enum PeerEvent {
    /// A raw `session/update` payload (the `update` object itself).
    Update(Value),
    /// The agent asked the client to decide something; answer with [`AcpPeer::respond`].
    Interaction(InteractionRequest),
    /// A client-side filesystem or terminal effect the peer handled on its own.
    ClientEffect { kind: String, data: Value },
}

/// The handles of one in-flight `session/prompt`.
pub struct PromptHandle {
    /// Events in order until the prompt ends.
    pub events: mpsc::UnboundedReceiver<PeerEvent>,
    /// The prompt's ending; an `Err` here means the outcome is unknown.
    pub result: oneshot::Receiver<Result<PromptResult>>,
}

/// A live connection to one ACP agent.
#[async_trait]
pub trait AcpPeer: Send + Sync {
    /// `initialize`: agrees on capabilities with the agent.
    async fn initialize(&self, client: ClientInit) -> Result<AgentCapabilities>;

    /// `session/new`: opens a session and returns its id.
    async fn new_session(&self, cwd: Option<&str>) -> Result<String>;

    /// `session/load`: reattaches to an existing session.
    async fn load_session(&self, session_id: &str, cwd: Option<&str>) -> Result<()>;

    /// Starts `session/prompt`.
    ///
    /// An `Err` means the request was definitely not sent. Once it was sent the outcome travels
    /// on [`PromptHandle::result`], where an `Err` means the outcome is unknown.
    async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<Value>,
        meta: Value,
    ) -> Result<PromptHandle>;

    /// `session/cancel`: asks the agent to end the running prompt as cancelled.
    async fn cancel(&self, session_id: &str) -> Result<()>;

    /// Answers an interaction reported as [`PeerEvent::Interaction`].
    async fn respond(&self, request_id: &str, response: Value) -> Result<()>;

    /// `session/set_mode`.
    async fn set_mode(&self, session_id: &str, mode_id: &str) -> Result<()>;

    /// `session/set_config_option` (models, modes, other select options).
    async fn set_config_option(&self, session_id: &str, config_id: &str, value: &str)
        -> Result<()>;

    /// `session/fork`, for agents that advertise it.
    async fn fork_session(&self, _session_id: &str, _cwd: Option<&str>) -> Result<String> {
        Err(DurableError::unavailable(
            "this ACP peer does not implement session/fork",
        ))
    }

    /// `session/rewind`, for agents that advertise it.
    async fn rewind_session(&self, _session_id: &str, _turn_id: &str) -> Result<()> {
        Err(DurableError::unavailable(
            "this ACP peer does not implement session/rewind",
        ))
    }

    /// Releases the connection (and the subprocess, for a stdio peer). Idempotent.
    async fn close(&self) -> Result<()>;
}

/// Opens ACP peers for one adapter or executor.
#[async_trait]
pub trait PeerFactory: Send + Sync {
    /// A fresh connection, not yet initialized.
    async fn connect(&self) -> Result<Arc<dyn AcpPeer>>;
}

/// The response an automatic policy sends for an interaction; `None` when the policy is `Ask`.
pub fn auto_interaction_response(
    policy: PermissionPolicy,
    kind: InteractionKind,
    options: &[Value],
) -> Option<Value> {
    match policy {
        PermissionPolicy::Ask => None,
        PermissionPolicy::AutoAllow => Some(match kind {
            InteractionKind::Permission => {
                permission_response(options, &["allow_once", "allow_always"])
            }
            InteractionKind::Elicitation => json!({ "action": "decline" }),
        }),
        PermissionPolicy::AutoDeny => Some(match kind {
            InteractionKind::Permission => {
                permission_response(options, &["reject_once", "reject_always"])
            }
            InteractionKind::Elicitation => json!({ "action": "cancel" }),
        }),
    }
}

fn permission_response(options: &[Value], wanted: &[&str]) -> Value {
    let selected = options.iter().find_map(|option| {
        let kind = option.get("kind").and_then(Value::as_str)?;
        if !wanted.contains(&kind) {
            return None;
        }
        option
            .get("optionId")
            .or_else(|| option.get("option_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    match selected {
        Some(option_id) => {
            json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
        }
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

/// The response that denies or cancels an interaction.
pub fn cancel_response(kind: InteractionKind) -> Value {
    match kind {
        InteractionKind::Permission => json!({ "outcome": { "outcome": "cancelled" } }),
        InteractionKind::Elicitation => json!({ "action": "cancel" }),
    }
}

/// Turns the value a host put in a `Signal` into the response the peer expects.
///
/// Permission: `{ "outcome": "selected", "optionId": "..." }` or `{ "outcome": "cancelled" }`.
/// Elicitation: `{ "action": "accept", "content": {..} }`, `{ "action": "decline" }` or
/// `{ "action": "cancel" }`.
pub fn response_from_signal(kind: InteractionKind, value: &Value) -> Result<Value> {
    let object = value
        .as_object()
        .ok_or_else(|| DurableError::invalid("ACP interaction answer must be a JSON object"))?;
    match kind {
        InteractionKind::Permission => {
            let outcome = object
                .get("outcome")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    DurableError::invalid("ACP permission answer must carry `outcome`")
                })?;
            match outcome {
                "cancelled" => Ok(json!({ "outcome": { "outcome": "cancelled" } })),
                "selected" => {
                    let option_id = object
                        .get("optionId")
                        .or_else(|| object.get("option_id"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .ok_or_else(|| {
                            DurableError::invalid(
                                "ACP permission answer with outcome=selected requires `optionId`",
                            )
                        })?;
                    Ok(json!({ "outcome": { "outcome": "selected", "optionId": option_id } }))
                }
                other => Err(DurableError::invalid(format!(
                    "ACP permission answer has unknown outcome `{other}`"
                ))),
            }
        }
        InteractionKind::Elicitation => {
            let action = object
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    DurableError::invalid("ACP elicitation answer must carry `action`")
                })?;
            match action {
                "accept" => {
                    let content = object.get("content").cloned().unwrap_or_else(|| json!({}));
                    if !content.is_object() {
                        return Err(DurableError::invalid(
                            "ACP elicitation `accept` needs an object `content`",
                        ));
                    }
                    Ok(json!({ "action": "accept", "content": content }))
                }
                "decline" => Ok(json!({ "action": "decline" })),
                "cancel" => Ok(json!({ "action": "cancel" })),
                other => Err(DurableError::invalid(format!(
                    "ACP elicitation answer has unknown action `{other}`"
                ))),
            }
        }
    }
}
