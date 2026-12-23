//! Turn input, prompt output and the ACP stop-reason mapping.

use agentscope_durable::{DurableError, Result};
use serde_json::{json, Map, Value};

/// A parsed `session/prompt` payload.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptInput {
    /// ACP content blocks, verbatim.
    pub blocks: Vec<Value>,
    /// Whether the caller declares the prompt safe to replay (only honoured by
    /// [`crate::config::PromptReplay::Safe`]).
    pub idempotent: bool,
}

/// Parses `{ "prompt": [...] | "..." }` or `{ "text": "..." }` (optional `"idempotent": true`).
pub fn parse_prompt_input(value: &Value) -> Result<PromptInput> {
    let map = value.as_object().ok_or_else(invalid_input)?;
    let idempotent = match map.get("idempotent") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(DurableError::invalid(
                "ACP turn input `idempotent` must be a boolean",
            ))
        }
    };
    if let Some(text) = map.get("text") {
        let text = text
            .as_str()
            .ok_or_else(|| DurableError::invalid("ACP turn input `text` must be a string"))?;
        if text.trim().is_empty() {
            return Err(DurableError::invalid(
                "ACP turn input `text` must not be empty",
            ));
        }
        return Ok(PromptInput {
            blocks: vec![json!({ "type": "text", "text": text })],
            idempotent,
        });
    }
    if let Some(prompt) = map.get("prompt") {
        return Ok(PromptInput {
            blocks: parse_blocks(prompt)?,
            idempotent,
        });
    }
    Err(invalid_input())
}

fn invalid_input() -> DurableError {
    DurableError::invalid("ACP turn input must be `{ prompt: [...] }` or `{ text: \"...\" }`")
}

fn parse_blocks(value: &Value) -> Result<Vec<Value>> {
    if let Some(text) = value.as_str() {
        if text.trim().is_empty() {
            return Err(DurableError::invalid("ACP turn `prompt` must not be empty"));
        }
        return Ok(vec![json!({ "type": "text", "text": text })]);
    }
    let blocks = value.as_array().ok_or_else(|| {
        DurableError::invalid("ACP turn `prompt` must be a string or an array of content blocks")
    })?;
    if blocks.is_empty() {
        return Err(DurableError::invalid("ACP turn `prompt` must not be empty"));
    }
    for block in blocks {
        let kind = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind.trim().is_empty() {
            return Err(DurableError::invalid(
                "ACP content block must be an object with a non-empty `type`",
            ));
        }
    }
    Ok(blocks.clone())
}

/// How a prompt ended, as the durable turn sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed,
    Cancelled,
}

/// Maps an ACP `stopReason` to the durable outcome.
///
/// `cancelled` ends the turn cancelled, `refusal` fails it, and every other value — including
/// ones a newer agent may invent — succeeds with the raw reason preserved in the output.
pub fn outcome_for_stop_reason(stop_reason: &str) -> Outcome {
    match stop_reason {
        "cancelled" => Outcome::Cancelled,
        "refusal" => Outcome::Failed,
        _ => Outcome::Succeeded,
    }
}

/// Builds the terminal `output` of a succeeded turn.
pub fn prompt_output(
    session_id: &str,
    stop_reason: &str,
    message: &[Value],
    usage: Option<&Value>,
) -> Value {
    let mut map = Map::new();
    map.insert(
        "sessionId".to_string(),
        Value::String(session_id.to_string()),
    );
    map.insert(
        "stopReason".to_string(),
        Value::String(stop_reason.to_string()),
    );
    map.insert("message".to_string(), Value::Array(message.to_vec()));
    if let Some(usage) = usage {
        map.insert("usage".to_string(), usage.clone());
    }
    Value::Object(map)
}

/// Appends one `agent_message_chunk` content block to the accumulated reply.
///
/// Consecutive text blocks merge into one so the transcript holds paragraphs, not deltas.
pub fn accumulate_message(message: &mut Vec<Value>, update: &Value) {
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("agent_message_chunk") {
        return;
    }
    let Some(content) = update.get("content") else {
        return;
    };
    if content.get("type").and_then(Value::as_str) == Some("text") {
        let text = content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(last) = message
            .last_mut()
            .filter(|last| last.get("type").and_then(Value::as_str) == Some("text"))
        {
            let merged = format!(
                "{}{}",
                last.get("text").and_then(Value::as_str).unwrap_or_default(),
                text
            );
            if let Some(obj) = last.as_object_mut() {
                obj.insert("text".to_string(), Value::String(merged));
            }
            return;
        }
    }
    message.push(content.clone());
}
