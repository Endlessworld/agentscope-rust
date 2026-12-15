//! (De)serialization helpers for [`A2uiEnvelope`], mirroring Java `A2uiEnvelopeUtils`.

use serde_json::Value;

use super::{A2uiEnvelope, PROTOCOL_VERSION_ALIASES};

/// Serializes an envelope to its JSON wire form.
pub fn to_json(envelope: &A2uiEnvelope) -> Result<String, serde_json::Error> {
    serde_json::to_string(envelope)
}

/// Extracts the envelope from raw JSON text. Lenient: any parse failure or missing protocol
/// fields yield `None` (never fails).
pub fn extract_envelope(text: &str) -> Option<A2uiEnvelope> {
    if !text.trim().starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let messages_value = object.get("messages")?.as_array()?;
    if messages_value.is_empty() {
        return None;
    }
    let mut messages = Vec::with_capacity(messages_value.len());
    for message in messages_value {
        messages.push(message.as_object()?.clone());
    }
    let version = messages[0].get("version")?.as_str()?;
    // Other A2UI producers write the same version as "v1.0"; accept both spellings on read.
    if !PROTOCOL_VERSION_ALIASES.contains(&version) {
        return None;
    }
    let envelope = A2uiEnvelope::new(messages);
    envelope.message_type()?;
    Some(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_envelope_accepts_the_version_spellings_other_producers_use() {
        assert_eq!(
            extract_envelope(
                "{\"messages\":[{\"version\":\"1.0\",\"createSurface\":{\"surfaceId\":\"s-1\",\"catalogId\":\"c\",\"components\":[]}}]}"
            )
            .and_then(|envelope| envelope.surface_id().map(str::to_string)),
            Some("s-1".to_string())
        );
        let prefixed = extract_envelope(
            "{\"messages\":[{\"version\":\"v1.0\",\"updateComponents\":{\"surfaceId\":\"s-2\",\"components\":[]}}]}",
        )
        .expect("v1.0 spelling is accepted");
        assert_eq!(prefixed.surface_id(), Some("s-2"));

        assert!(
            extract_envelope(
                "{\"messages\":[{\"version\":\"v2.0\",\"createSurface\":{\"surfaceId\":\"s-3\",\"components\":[]}}]}"
            )
            .is_none()
        );
    }

    #[test]
    fn extract_envelope_ignores_the_legacy_top_level_shape() {
        assert!(
            extract_envelope(
                "{\"protocolVersion\":\"1.0\",\"messageType\":\"createSurface\",\"surfaceId\":\"s-old\",\"components\":[]}"
            )
            .is_none()
        );
        assert!(extract_envelope("not json").is_none());
        assert!(extract_envelope("[1,2,3]").is_none());
        assert!(extract_envelope("{\"messages\":[]}").is_none());
    }

    #[test]
    fn round_trip_preserves_messages() {
        let mut component = serde_json::Map::new();
        component.insert("id".to_string(), Value::String("root".to_string()));
        component.insert("component".to_string(), Value::String("Text".to_string()));
        component.insert("text".to_string(), Value::String("Hi".to_string()));
        let envelope = A2uiEnvelope::create_surface("s-1", "catalog", &[component], None);

        let json = to_json(&envelope).expect("serialize");
        let parsed = extract_envelope(&json).expect("extract");
        assert_eq!(parsed, envelope);
    }
}
