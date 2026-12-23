//! The committed events this adapter writes, and which `session/update`s are boundaries.

use agentscope_durable::EventInput;
use serde_json::Value;

use crate::checkpoint::Checkpoint;

/// Namespace every event this crate commits lives under.
pub const EVENT_PREFIX: &str = "acp/";
pub const PROMPT_DISPATCH: &str = "acp/prompt.dispatch";
pub const PROMPT_COMPLETED: &str = "acp/prompt.completed";
pub const TOOL_CALL: &str = "acp/tool_call";
pub const TOOL_CALL_UPDATE: &str = "acp/tool_call.update";
pub const PLAN: &str = "acp/plan";
pub const MODE: &str = "acp/mode";
pub const SESSION_REPLACED: &str = "acp/session.replaced";
pub const PERMISSION_RESOLVED: &str = "acp/permission.resolved";
pub const INTERACTION_REQUESTED: &str = "acp/interaction.requested";
pub const INTERACTION_LOST: &str = "acp/interaction.lost";
pub const INTERACTION_INVALID: &str = "acp/interaction.invalid";
pub const USAGE: &str = "acp/usage";
pub const MESSAGE: &str = "acp/message";
pub const RECOVERY_REFUSED: &str = "acp/recovery.refused";

/// Builds one event with a deterministic id from the checkpoint's sequence.
pub fn input(
    checkpoint: &mut Checkpoint,
    turn_id: &str,
    kind: &str,
    event_type: &str,
    data: Value,
) -> EventInput {
    let seq = checkpoint.next_seq();
    EventInput::new(format!("acp:{turn_id}:{seq}:{kind}"), event_type, data)
}

/// The event type a `session/update` is committed under, or `None` when it is preview-only.
///
/// Streaming chunks are never committed one by one; tool calls are committed on creation and
/// on their terminal status, plus plans, mode/command/config changes and usage.
pub fn boundary_type(update: &Value) -> Option<&'static str> {
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    match kind {
        "tool_call" => Some(TOOL_CALL),
        "tool_call_update" => match update.get("status").and_then(Value::as_str) {
            Some("completed" | "failed") => Some(TOOL_CALL_UPDATE),
            _ => None,
        },
        "plan" | "plan_update" | "plan_removed" => Some(PLAN),
        "current_mode_update"
        | "available_commands_update"
        | "config_option_update"
        | "session_info_update" => Some(MODE),
        "usage_update" => Some(USAGE),
        _ => None,
    }
}
