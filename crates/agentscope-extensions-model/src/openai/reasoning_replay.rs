//! Request-local isolation for model-bound OpenAI reasoning replay metadata.
//!
//! Mirrors Java `ModelProvenance` + `OpenAIReasoningReplayPolicy` (commit a9c424c90,
//! #4537/#4539). `reasoning_content` is portable plain-text thinking across
//! OpenAI-compatible reasoning models, whereas `reasoning_details` and
//! `tool_calls[].function.thought_signature` are model- and endpoint-bound replay
//! metadata. Replaying foreign metadata makes some gateways answer HTTP 400.
//!
//! The policy is two layers, both request-local (never mutates persisted `Msg`):
//!
//! 1. **Provenance gating** — every response from this model is stamped with
//!    `_model_provider` / `_model_name` / `_model_endpoint` metadata, and the
//!    request builder strips model-bound metadata from any assistant turn whose
//!    provenance does not match the target `(provider, endpoint, modelName)`,
//!    that has no provenance (legacy history), that precedes the latest
//!    `_reasoning_replay_reset` marker, or whose `reasoning_details[].type` is
//!    invalid.
//! 2. **One-shot repair retry** — when the provider rejects replayed reasoning
//!    metadata with HTTP 400 before any output, the request is retried once with
//!    the model-bound metadata stripped, and the repaired response is stamped
//!    with `_reasoning_replay_reset = true` so later turns proactively strip
//!    everything before it.
//!
//! Only request-level metadata / tool fields are touched: message text, content
//! blocks, tool calls and the system prompt are never rewritten (KV-cache rule).

use agentscope_core::error::Error;
use agentscope_core::message::{ContentBlock, JsonMap, Msg, MsgRole, ThinkingBlock, ToolUseBlock};
use agentscope_core::model::ChatResponse;
use serde_json::Value;

/// Provider identifier stamped into assistant message provenance.
pub const PROVIDER_OPENAI: &str = "openai";

/// Metadata key recording the model provider transport that produced an assistant
/// message. Mirrors Java `MessageMetadataKeys.MODEL_PROVIDER`. Type: string.
pub const MODEL_PROVIDER: &str = "_model_provider";

/// Metadata key recording the requested model name that produced an assistant
/// message. Mirrors Java `MessageMetadataKeys.MODEL_NAME`. Type: string.
pub const MODEL_NAME: &str = "_model_name";

/// Metadata key recording an opaque fingerprint of the normalized model endpoint
/// URL (`scheme://host[:port]/path`, excluding credentials and query parameters)
/// that produced an assistant message. Mirrors Java
/// `MessageMetadataKeys.MODEL_ENDPOINT`. Type: string.
pub const MODEL_ENDPOINT: &str = "_model_endpoint";

/// Metadata key (bool) marking an assistant message produced after a one-shot
/// request-local repair retry stripped rejected model-bound reasoning metadata.
/// Subsequent requests strip model-bound reasoning metadata from messages before
/// the latest marked assistant message without mutating canonical history.
/// Mirrors Java `MessageMetadataKeys.REASONING_REPLAY_RESET`. Type: bool.
pub const REASONING_REPLAY_RESET: &str = "_reasoning_replay_reset";

/// Error code some gateways return when encrypted reasoning cannot be replayed.
const INVALID_ENCRYPTED_CONTENT_CODE: &str = "invalid_encrypted_content";

/// Reasoning detail types accepted by OpenAI-compatible gateways; anything else
/// (e.g. a legacy `"text"`) is stripped together with the rest of the list.
const VALID_REASONING_DETAIL_TYPES: [&str; 3] =
    ["reasoning.text", "reasoning.summary", "reasoning.encrypted"];

/// Number of SHA-256 bytes kept for an endpoint fingerprint (16 hex chars).
const FINGERPRINT_BYTES: usize = 8;

/// Builds an opaque fingerprint for a model endpoint base URL and optional custom
/// endpoint path.
///
/// Mirrors Java `ModelProvenance#endpointFingerprint(baseUrl, endpointPath)`: the
/// URL is normalized (`scheme://host[:port]/path`, credentials and query/fragment
/// dropped, trailing slashes removed) and hashed with SHA-256, keeping the first
/// 8 bytes as 16 lowercase hex characters. Returns `None` when both inputs are
/// blank.
pub fn endpoint_fingerprint(base_url: Option<&str>, endpoint_path: Option<&str>) -> Option<String> {
    let normalized_base = normalize_endpoint(base_url);
    let normalized_path = normalize_endpoint_path(endpoint_path);
    if normalized_base.is_none() && normalized_path.is_none() {
        return None;
    }
    let normalized = match normalized_path {
        None => normalized_base.unwrap_or_default(),
        Some(path) => format!("{}{path}", normalized_base.unwrap_or_default()),
    };
    let digest = agentscope_core::model::catalog::store::sha256_hex(normalized.as_bytes());
    Some(digest.chars().take(FINGERPRINT_BYTES * 2).collect())
}

/// Builds provenance metadata containing only non-blank entries.
pub fn provenance_metadata(
    provider: Option<&str>,
    model_name: Option<&str>,
    endpoint: Option<&str>,
) -> JsonMap {
    let mut metadata = JsonMap::new();
    if let Some(provider) = trim_to_non_empty(provider) {
        metadata.insert(
            MODEL_PROVIDER.to_string(),
            Value::String(provider.to_string()),
        );
    }
    if let Some(model_name) = trim_to_non_empty(model_name) {
        metadata.insert(
            MODEL_NAME.to_string(),
            Value::String(model_name.to_string()),
        );
    }
    if let Some(endpoint) = trim_to_non_empty(endpoint) {
        metadata.insert(
            MODEL_ENDPOINT.to_string(),
            Value::String(endpoint.to_string()),
        );
    }
    metadata
}

/// Merges `extra` into `response.metadata` without overwriting existing keys.
///
/// Mirrors Java `ModelProvenance#attachMetadata`.
pub fn attach_metadata(response: &mut ChatResponse, extra: &JsonMap) {
    for (key, value) in extra {
        if !value.is_null() && !response.metadata.contains_key(key) {
            response.metadata.insert(key.clone(), value.clone());
        }
    }
}

/// Returns whether `msg` carries provenance matching the target provider, model
/// name and endpoint fingerprint. Legacy messages without provenance return
/// `false`.
pub fn matches(
    msg: &Msg,
    target_provider: Option<&str>,
    target_model: &str,
    target_endpoint: Option<&str>,
) -> bool {
    let Some(target_model) = trim_to_non_empty(Some(target_model)) else {
        return false;
    };
    let metadata = &msg.metadata;
    let Some(source_model) = non_blank_str(metadata.get(MODEL_NAME)) else {
        return false;
    };
    if !source_model.eq_ignore_ascii_case(target_model) {
        return false;
    }
    if let Some(target_provider) = trim_to_non_empty(target_provider) {
        let Some(source_provider) = non_blank_str(metadata.get(MODEL_PROVIDER)) else {
            return false;
        };
        if !source_provider.eq_ignore_ascii_case(target_provider) {
            return false;
        }
    }
    let source_endpoint = non_blank_str(metadata.get(MODEL_ENDPOINT));
    source_endpoint == trim_to_non_empty(target_endpoint)
}

/// Returns whether `msg` already records any model provenance metadata.
pub fn has_provenance(msg: &Msg) -> bool {
    non_blank_str(msg.metadata.get(MODEL_PROVIDER)).is_some()
        || non_blank_str(msg.metadata.get(MODEL_NAME)).is_some()
        || non_blank_str(msg.metadata.get(MODEL_ENDPOINT)).is_some()
}

/// Index of the latest assistant message marked with
/// [`REASONING_REPLAY_RESET`].
pub fn last_reasoning_replay_reset_index(messages: &[Msg]) -> Option<usize> {
    messages.iter().enumerate().rev().find_map(|(index, msg)| {
        (msg.role == MsgRole::Assistant
            && msg
                .metadata
                .get(REASONING_REPLAY_RESET)
                .and_then(Value::as_bool)
                == Some(true))
        .then_some(index)
    })
}

/// Returns whether the first thinking block of `msg` carries only valid
/// reasoning detail types (or no list at all).
pub fn has_only_valid_reasoning_detail_types(msg: &Msg) -> bool {
    let Some(thinking) = msg.content.iter().find_map(|block| match block {
        ContentBlock::Thinking(thinking) => Some(thinking),
        _ => None,
    }) else {
        return true;
    };
    let Some(details) = thinking
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(ThinkingBlock::METADATA_REASONING_DETAILS))
    else {
        return true;
    };
    let Some(items) = details.as_array() else {
        return true;
    };
    if items.is_empty() {
        return true;
    }
    items.iter().all(|item| {
        item.get("type")
            .and_then(Value::as_str)
            .is_some_and(|detail_type| VALID_REASONING_DETAIL_TYPES.contains(&detail_type))
    })
}

/// Returns whether model-bound reasoning metadata on `source` is eligible to be
/// replayed for the target model/endpoint.
///
/// Mirrors Java `OpenAIReasoningReplayPolicy#canReplayModelBoundReasoning`: a
/// blank target model skips the provenance check (preserving direct formatter
/// calls), but reset boundaries and reasoning detail types are still enforced.
pub fn can_replay_model_bound_reasoning(
    source: &Msg,
    target_model: &str,
    target_endpoint: Option<&str>,
    before_reset_marker: bool,
) -> bool {
    if source.role != MsgRole::Assistant
        || before_reset_marker
        || !has_only_valid_reasoning_detail_types(source)
    {
        return false;
    }
    if trim_to_non_empty(Some(target_model)).is_none() {
        return true;
    }
    matches(source, Some(PROVIDER_OPENAI), target_model, target_endpoint)
}

/// Applies outbound replay gating to request-local copies of `messages`.
///
/// Mirrors Java `OpenAIChatFormatter#doFormat` + `applyOutboundPolicy`: every
/// assistant message whose model-bound reasoning metadata is not eligible for the
/// target model/endpoint (or precedes the latest reset marker, or carries
/// invalid detail types) has `reasoningDetails` / `thoughtSignature` removed.
/// `thinking` text (the portable `reasoning_content`), content and tool calls are
/// preserved.
pub fn gate_request_messages(
    messages: &mut [Msg],
    target_model: &str,
    target_endpoint: Option<&str>,
) {
    let reset_index = last_reasoning_replay_reset_index(messages);
    for (index, msg) in messages.iter_mut().enumerate() {
        if msg.role != MsgRole::Assistant {
            continue;
        }
        let before_reset = reset_index.is_some_and(|reset| index < reset);
        if can_replay_model_bound_reasoning(msg, target_model, target_endpoint, before_reset) {
            continue;
        }
        strip_model_bound_reasoning(msg);
    }
}

/// Strips model-bound reasoning metadata from one message while preserving its
/// portable content (`ThinkingBlock::thinking`, text blocks, tool calls).
pub fn strip_model_bound_reasoning(msg: &mut Msg) {
    for block in msg.content_mut().iter_mut() {
        match block {
            ContentBlock::Thinking(thinking) => {
                if let Some(metadata) = thinking.metadata.as_mut() {
                    metadata.remove(ThinkingBlock::METADATA_REASONING_DETAILS);
                    if metadata.is_empty() {
                        thinking.metadata = None;
                    }
                }
            }
            ContentBlock::ToolUse(tool) => {
                tool.metadata
                    .remove(ToolUseBlock::METADATA_THOUGHT_SIGNATURE);
            }
            _ => {}
        }
    }
}

/// Returns whether any assistant wire message in `body` carries model-bound
/// reasoning metadata (`reasoning_details` or a tool-call `thought_signature`).
///
/// Mirrors Java `OpenAIReasoningReplayPolicy#hasModelBoundReasoning`.
pub fn has_model_bound_reasoning(body: &Value) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().any(message_has_model_bound_reasoning)
}

/// Returns a request-local copy of `body` with every assistant message stripped
/// of model-bound reasoning metadata.
///
/// Mirrors Java `OpenAIReasoningReplayPolicy#copyWithoutModelBoundReasoning`.
pub fn without_model_bound_reasoning(body: &Value) -> Value {
    let mut repaired = body.clone();
    let Some(messages) = repaired.get_mut("messages").and_then(Value::as_array_mut) else {
        return repaired;
    };
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        object.remove("reasoning_details");
        if let Some(tool_calls) = object.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in tool_calls {
                let Some(call) = call.as_object_mut() else {
                    continue;
                };
                call.remove("thought_signature");
                if let Some(function) = call.get_mut("function").and_then(Value::as_object_mut) {
                    function.remove("thought_signature");
                }
            }
        }
    }
    repaired
}

/// Classifies whether an error is a deterministic HTTP 400 rejection of replayed
/// reasoning metadata (such as `reasoning_details`, `thought_signature`, or
/// thinking signatures / encrypted reasoning).
///
/// Mirrors Java `OpenAIReasoningReplayPolicy#isReasoningReplayRejection`.
pub fn is_reasoning_replay_rejection(error: &Error) -> bool {
    let Some(text) = bad_request_text(error) else {
        return false;
    };
    let raw = text.to_ascii_lowercase();
    let plain = raw.replace('`', "");
    if plain.contains(INVALID_ENCRYPTED_CONTENT_CODE)
        || plain.contains("reasoning_details")
        || plain.contains("thought_signature")
        || plain.contains("thoughtsignature")
        || plain.contains("signature in thinking block")
        || raw.contains("bound to a different conversation")
        || raw.contains("not created in this conversation")
    {
        return true;
    }
    let mentions_thinking = plain.contains("thinking block")
        || raw.contains("`thinking`")
        || plain.contains("redacted_thinking");
    let mentions_signature_failure =
        plain.contains("invalid signature") || plain.contains("cannot be modified");
    if mentions_thinking && mentions_signature_failure {
        return true;
    }
    let mentions_encrypted =
        plain.contains("encrypted content") || plain.contains("encrypted_content");
    let mentions_encrypted_failure =
        plain.contains("could not be verified") || plain.contains("has expired");
    mentions_encrypted && mentions_encrypted_failure
}

/// The text of an HTTP 400 error, or `None` when the error is not a bad request.
fn bad_request_text(error: &Error) -> Option<String> {
    match error {
        Error::HttpStatus {
            status: 400,
            message,
        } => Some(message.clone()),
        // `x-should-retry: false` wraps the status in a non-retryable model
        // error; the status text still travels inside the message.
        Error::Model(message) | Error::Http(message) if message.contains("HTTP 400") => {
            Some(message.clone())
        }
        _ => None,
    }
}

fn message_has_model_bound_reasoning(message: &Value) -> bool {
    let Some(object) = message.as_object() else {
        return false;
    };
    if object.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    if object
        .get("reasoning_details")
        .and_then(Value::as_array)
        .is_some_and(|details| !details.is_empty())
    {
        return true;
    }
    let Some(tool_calls) = object.get("tool_calls").and_then(Value::as_array) else {
        return false;
    };
    tool_calls.iter().any(|call| {
        let Some(call) = call.as_object() else {
            return false;
        };
        if call
            .get("thought_signature")
            .is_some_and(|value| !value.is_null())
        {
            return true;
        }
        call.get("function")
            .and_then(Value::as_object)
            .and_then(|function| function.get("thought_signature"))
            .is_some_and(|value| !value.is_null())
    })
}

fn non_blank_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn trim_to_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Normalizes a base URL to `scheme://host[:port]/path` (lowercase scheme and
/// host, no credentials, query, fragment or trailing slashes).
fn normalize_endpoint(base_url: Option<&str>) -> Option<String> {
    let trimmed = trim_to_non_empty(base_url)?;
    if let Ok(url) = reqwest::Url::parse(trimmed) {
        let scheme = url.scheme().to_ascii_lowercase();
        if let Some(host) = url.host_str().map(|host| host.to_ascii_lowercase()) {
            let mut normalized = format!("{scheme}://{host}");
            if let Some(port) = url.port() {
                normalized.push(':');
                normalized.push_str(&port.to_string());
            }
            let path = strip_trailing_slashes(url.path());
            if !path.is_empty() {
                normalized.push_str(path);
            }
            return Some(normalized);
        }
    }
    Some(strip_query_fragment_and_trailing_slashes(trimmed))
}

fn normalize_endpoint_path(endpoint_path: Option<&str>) -> Option<String> {
    let trimmed = trim_to_non_empty(endpoint_path)?;
    let clean = strip_query_fragment_and_trailing_slashes(trimmed);
    if clean.is_empty() {
        return None;
    }
    if clean.starts_with('/') {
        Some(clean)
    } else {
        Some(format!("/{clean}"))
    }
}

fn strip_query_fragment_and_trailing_slashes(value: &str) -> String {
    let mut cut = value.len();
    if let Some(index) = value.find('?') {
        cut = cut.min(index);
    }
    if let Some(index) = value.find('#') {
        cut = cut.min(index);
    }
    strip_trailing_slashes(value[..cut].trim()).to_string()
}

fn strip_trailing_slashes(value: &str) -> &str {
    value.trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::{TextBlock, ToolUseBlock};
    use serde_json::json;

    const BASE: &str = "https://gateway-a.example.com/v1";

    fn assistant_with_details(model: &str, base_url: &str, details: Value) -> Msg {
        let mut thinking = ThinkingBlock::new("step 1 thinking");
        thinking.metadata.get_or_insert_with(JsonMap::new).insert(
            ThinkingBlock::METADATA_REASONING_DETAILS.to_string(),
            details,
        );
        let mut tool = ToolUseBlock::new("call_1", "lookup", JsonMap::new());
        tool.metadata.insert(
            ToolUseBlock::METADATA_THOUGHT_SIGNATURE.to_string(),
            Value::String("sig-1".to_string()),
        );
        Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Thinking(thinking),
                ContentBlock::Text(TextBlock::new("answer")),
                ContentBlock::ToolUse(tool),
            ])
            .metadata(provenance_metadata(
                Some(PROVIDER_OPENAI),
                Some(model),
                endpoint_fingerprint(Some(base_url), None).as_deref(),
            ))
            .build()
    }

    fn valid_details() -> Value {
        json!([{"id": "rs_1", "type": "reasoning.text", "text": "step 1 thinking"}])
    }

    fn thinking_details(msg: &Msg) -> Option<&Value> {
        msg.content.iter().find_map(|block| match block {
            ContentBlock::Thinking(thinking) => thinking
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get(ThinkingBlock::METADATA_REASONING_DETAILS)),
            _ => None,
        })
    }

    fn signature(msg: &Msg) -> Option<&Value> {
        msg.content.iter().find_map(|block| match block {
            ContentBlock::ToolUse(tool) => {
                tool.metadata.get(ToolUseBlock::METADATA_THOUGHT_SIGNATURE)
            }
            _ => None,
        })
    }

    #[test]
    fn endpoint_fingerprint_normalizes_without_leaking_credentials_or_query() {
        let canonical = endpoint_fingerprint(Some(BASE), None).expect("fingerprint");
        assert_eq!(canonical.len(), 16);
        assert!(canonical
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        let disguised = endpoint_fingerprint(
            Some("HTTPS://user:secret@Gateway-A.Example.com/v1/?api-key=secret#frag"),
            None,
        )
        .expect("fingerprint");
        assert_eq!(
            canonical, disguised,
            "trailing slash, case and query must normalize away"
        );
        assert!(!disguised.contains("secret"));
        assert_eq!(endpoint_fingerprint(None, None), None);
        assert_ne!(
            canonical,
            endpoint_fingerprint(Some("https://gateway-b.example.com/v1"), None).unwrap()
        );
        // A custom endpoint path participates in the fingerprint.
        let with_path = endpoint_fingerprint(Some(BASE), Some("custom/chat")).expect("fingerprint");
        assert_eq!(
            with_path,
            endpoint_fingerprint(Some(BASE), Some("/custom/chat/")).unwrap()
        );
        assert_ne!(with_path, canonical);
    }

    #[test]
    fn matches_requires_provider_model_and_endpoint_provenance() {
        let endpoint = endpoint_fingerprint(Some(BASE), None);
        let msg = assistant_with_details("MiniMax-M3", BASE, valid_details());
        assert!(matches(
            &msg,
            Some(PROVIDER_OPENAI),
            "minimax-m3",
            endpoint.as_deref()
        ));
        assert!(!matches(
            &msg,
            Some(PROVIDER_OPENAI),
            "kimi-k2.8-preview",
            endpoint.as_deref()
        ));
        let other_endpoint = endpoint_fingerprint(Some("https://gateway-b.example.com/v1"), None);
        assert!(!matches(
            &msg,
            Some(PROVIDER_OPENAI),
            "MiniMax-M3",
            other_endpoint.as_deref()
        ));
        assert!(!matches(
            &msg,
            Some("anthropic"),
            "MiniMax-M3",
            endpoint.as_deref()
        ));
        assert!(!matches(
            &msg,
            Some(PROVIDER_OPENAI),
            "  ",
            endpoint.as_deref()
        ));
        // Legacy history without provenance never matches.
        let legacy = Msg::assistant("legacy reply");
        assert!(!has_provenance(&legacy));
        assert!(!matches(
            &legacy,
            Some(PROVIDER_OPENAI),
            "MiniMax-M3",
            endpoint.as_deref()
        ));
    }

    #[test]
    fn foreign_untagged_and_cross_endpoint_messages_lose_only_model_bound_metadata() {
        let endpoint = endpoint_fingerprint(Some(BASE), None);
        // Same model + endpoint: preserved.
        let mut same = vec![assistant_with_details("MiniMax-M3", BASE, valid_details())];
        gate_request_messages(&mut same, "MiniMax-M3", endpoint.as_deref());
        assert!(thinking_details(&same[0]).is_some());
        assert!(signature(&same[0]).is_some());

        // Cross-model: stripped, thinking text and content preserved.
        let mut foreign = vec![assistant_with_details("MiniMax-M3", BASE, valid_details())];
        gate_request_messages(&mut foreign, "kimi-k2.8-preview", endpoint.as_deref());
        assert!(thinking_details(&foreign[0]).is_none());
        assert!(signature(&foreign[0]).is_none());
        assert_eq!(
            match &foreign[0].content[0] {
                ContentBlock::Thinking(thinking) => thinking.thinking.as_str(),
                other => panic!("expected Thinking, got {other:?}"),
            },
            "step 1 thinking"
        );
        assert_eq!(foreign[0].text_content(), "answer");
        assert_eq!(foreign[0].tool_use_blocks().count(), 1);

        // Same model, different endpoint: stripped.
        let other_endpoint = endpoint_fingerprint(Some("https://gateway-b.example.com/v1"), None);
        let mut moved = vec![assistant_with_details("MiniMax-M3", BASE, valid_details())];
        gate_request_messages(&mut moved, "MiniMax-M3", other_endpoint.as_deref());
        assert!(thinking_details(&moved[0]).is_none());
        assert!(signature(&moved[0]).is_none());

        // Legacy untagged history: stripped.
        let mut legacy = vec![Msg::assistant_blocks({
            let mut thinking = ThinkingBlock::new("legacy thinking");
            thinking.metadata.get_or_insert_with(JsonMap::new).insert(
                ThinkingBlock::METADATA_REASONING_DETAILS.to_string(),
                valid_details(),
            );
            vec![ContentBlock::Thinking(thinking)]
        })];
        gate_request_messages(&mut legacy, "MiniMax-M3", endpoint.as_deref());
        assert!(thinking_details(&legacy[0]).is_none());
    }

    #[test]
    fn invalid_detail_types_are_stripped_even_on_the_same_model_and_endpoint() {
        let endpoint = endpoint_fingerprint(Some(BASE), None);
        for details in [
            json!([{"id": "rs_1", "type": "text", "text": "bad"}]),
            json!([{"text": "missing type"}]),
            json!(["not-an-object"]),
        ] {
            let mut messages = vec![assistant_with_details("MiniMax-M3", BASE, details)];
            gate_request_messages(&mut messages, "MiniMax-M3", endpoint.as_deref());
            assert!(
                thinking_details(&messages[0]).is_none(),
                "invalid details must be stripped"
            );
            assert!(signature(&messages[0]).is_none());
        }
        for detail_type in ["reasoning.text", "reasoning.summary", "reasoning.encrypted"] {
            let details = json!([{"type": detail_type}]);
            let mut messages = vec![assistant_with_details("MiniMax-M3", BASE, details)];
            gate_request_messages(&mut messages, "MiniMax-M3", endpoint.as_deref());
            assert!(
                thinking_details(&messages[0]).is_some(),
                "{detail_type} must survive"
            );
        }
    }

    #[test]
    fn messages_before_the_latest_reset_marker_are_stripped() {
        let endpoint = endpoint_fingerprint(Some(BASE), None);
        let turn1 = assistant_with_details("MiniMax-M3", BASE, valid_details());
        let mut reset_turn = Msg::assistant("repaired answer");
        reset_turn.metadata.extend(provenance_metadata(
            Some(PROVIDER_OPENAI),
            Some("MiniMax-M3"),
            endpoint.as_deref(),
        ));
        reset_turn
            .metadata
            .insert(REASONING_REPLAY_RESET.to_string(), Value::Bool(true));
        let turn3 = assistant_with_details("MiniMax-M3", BASE, valid_details());
        let mut messages = vec![turn1, Msg::user("q2"), reset_turn, Msg::user("q3"), turn3];
        let reset_index = last_reasoning_replay_reset_index(&messages).expect("reset marker");
        assert_eq!(reset_index, 2);
        gate_request_messages(&mut messages, "MiniMax-M3", endpoint.as_deref());
        assert!(
            thinking_details(&messages[0]).is_none(),
            "before the reset boundary"
        );
        assert!(signature(&messages[0]).is_none());
        assert!(
            thinking_details(&messages[4]).is_some(),
            "after the reset boundary is preserved"
        );
        assert!(signature(&messages[4]).is_some());
    }

    #[test]
    fn reasoning_replay_rejection_classification_mirrors_java() {
        let bad_request = |message: &str| Error::http_status(400, message);
        assert!(is_reasoning_replay_rejection(&bad_request(
            "the reasoning_details at position 1 entry 0 has an invalid type"
        )));
        assert!(is_reasoning_replay_rejection(&bad_request(
            "[openai] Unable to process payload (code=invalid_encrypted_content)"
        )));
        assert!(is_reasoning_replay_rejection(&bad_request(
            "Invalid `thought_signature` in function call"
        )));
        assert!(is_reasoning_replay_rejection(&bad_request(
            "messages.1: signature in thinking block cannot be modified"
        )));
        assert!(is_reasoning_replay_rejection(&bad_request(
            "Encrypted content could not be verified"
        )));
        assert!(is_reasoning_replay_rejection(&bad_request(
            "the encrypted_content has expired"
        )));
        assert!(is_reasoning_replay_rejection(&bad_request(
            "thinking is bound to a different conversation"
        )));
        // Unrelated bad requests are not reasoning replay rejections.
        assert!(!is_reasoning_replay_rejection(&bad_request(
            "max_tokens must be positive"
        )));
        assert!(!is_reasoning_replay_rejection(&bad_request(
            "model not found"
        )));
        // Non-400 failures never qualify, even with matching wording.
        assert!(!is_reasoning_replay_rejection(&Error::http_status(
            500,
            "reasoning_details exploded"
        )));
        assert!(!is_reasoning_replay_rejection(&Error::Model(
            "transport failed".to_string()
        )));
    }

    #[test]
    fn body_repair_drops_only_model_bound_reasoning() {
        let body = json!({
            "model": "kimi-k2.8-preview",
            "messages": [
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": "turn1 answer",
                    "reasoning_content": "prior thought",
                    "reasoning_details": [{"type": "reasoning.text", "text": "prior thought"}],
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "thought_signature": "top-sig",
                        "function": {
                            "name": "lookup",
                            "arguments": "{}",
                            "thought_signature": "fn-sig"
                        }
                    }]
                }
            ]
        });
        assert!(has_model_bound_reasoning(&body));
        let repaired = without_model_bound_reasoning(&body);
        let assistant = &repaired["messages"][1];
        assert!(assistant.get("reasoning_details").is_none());
        assert_eq!(assistant["reasoning_content"], json!("prior thought"));
        assert_eq!(assistant["content"], json!("turn1 answer"));
        let call = &assistant["tool_calls"][0];
        assert!(call.get("thought_signature").is_none());
        assert!(call["function"].get("thought_signature").is_none());
        assert_eq!(call["function"]["name"], json!("lookup"));
        // The input body is untouched (request-local copy).
        assert!(body["messages"][1].get("reasoning_details").is_some());
        assert!(!has_model_bound_reasoning(&repaired));
        // Idempotent.
        assert_eq!(without_model_bound_reasoning(&repaired), repaired);
    }
}
