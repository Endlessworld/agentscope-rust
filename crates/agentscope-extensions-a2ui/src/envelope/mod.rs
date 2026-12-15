//! A2UI v1.0 envelope value types, protocol constants, normalization and validation.

pub mod tree_normalizer;
pub mod utils;
pub mod validator;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Protocol version emitted by this crate.
pub const PROTOCOL_VERSION: &str = "1.0";

/// Protocol versions accepted when reading an envelope (other A2UI producers write the same
/// version as `v1.0`). We always emit [`PROTOCOL_VERSION`].
pub const PROTOCOL_VERSION_ALIASES: [&str; 2] = ["1.0", "v1.0"];

/// Operation creating a surface.
pub const MESSAGE_TYPE_CREATE_SURFACE: &str = "createSurface";
/// Operation replacing a surface's component tree.
pub const MESSAGE_TYPE_UPDATE_COMPONENTS: &str = "updateComponents";
/// Operation updating a surface's data model.
pub const MESSAGE_TYPE_UPDATE_DATA_MODEL: &str = "updateDataModel";

/// The v1.0 agent-to-renderer operations, in schema order.
pub const OPERATIONS: [&str; 6] = [
    MESSAGE_TYPE_CREATE_SURFACE,
    MESSAGE_TYPE_UPDATE_COMPONENTS,
    MESSAGE_TYPE_UPDATE_DATA_MODEL,
    "deleteSurface",
    "callRendererFunction",
    "agentFunctionResponse",
];

/// Vendor-extension key carrying an advisory note for the model.
pub const EXTENSION_NOTE: &str = "agentscopeNote";

/// The hosting agent's single UI entry (natural-language intent in, envelope out).
pub const TOOL_RENDER: &str = "a2ui_render";
/// Component-tree submit tool, bound only to the render sub-agent's private toolkit.
pub const TOOL_PRESENT: &str = "a2ui_present";
/// Catalog read tool, bound only to the render sub-agent.
pub const TOOL_CATALOG: &str = "a2ui_catalog";
/// HITL ask tool (no `a2ui_` prefix).
pub const TOOL_ASK_USER_QUESTION: &str = "ask_user_question";
/// `AgentStateStore` key under which session surfaces are persisted.
pub const STATE_STORE_KEY_SURFACES: &str = "a2ui_surfaces";
/// Runtime context key holding the run's mutable `A2uiRunState` holder.
pub const RC_KEY_RUN_STATE: &str = "a2ui.runState";
/// The id the surface root component must carry.
pub const ROOT_ID: &str = "root";

/// [`agentscope_core::ToolResultBlock::metadata`] key carrying the full A2UI envelope as a JSON
/// object.
///
/// Rust deviation from Java (裁定 R4=b): the envelope never appears in the model-visible tool
/// result text — from the first turn on the text is a fixed short prose summary and the full
/// envelope travels beside it in the block metadata for UI / event consumers.
pub const METADATA_ENVELOPE: &str = "a2ui_envelope";

/// The A2UI v1.0 transport wrapper: `{"messages": [...]}` where each message is
/// `{"version": "1.0", "<operation>": {...}}`. The serialized form is the tool result text that
/// the frontend hands to the renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A2uiEnvelope {
    #[serde(default)]
    messages: Vec<Map<String, Value>>,
}

impl A2uiEnvelope {
    /// Wraps an existing list of operation messages.
    pub fn new(messages: Vec<Map<String, Value>>) -> Self {
        Self { messages }
    }

    /// The operation messages, in delivery order.
    pub fn messages(&self) -> &[Map<String, Value>] {
        &self.messages
    }

    /// A surface-creating message carrying its component tree and optional initial data model.
    pub fn create_surface(
        surface_id: &str,
        catalog_id: &str,
        components: &[Map<String, Value>],
        data_model: Option<&Map<String, Value>>,
    ) -> Self {
        let mut body = Map::new();
        body.insert(
            "surfaceId".to_string(),
            Value::String(surface_id.to_string()),
        );
        body.insert(
            "catalogId".to_string(),
            Value::String(catalog_id.to_string()),
        );
        body.insert(
            "components".to_string(),
            Value::Array(components.iter().cloned().map(Value::Object).collect()),
        );
        if let Some(model) = data_model {
            if !model.is_empty() {
                body.insert("dataModel".to_string(), Value::Object(model.clone()));
            }
        }
        Self::new(vec![message(MESSAGE_TYPE_CREATE_SURFACE, body)])
    }

    /// A message replacing the component tree of an existing surface, followed by a data model
    /// update when one is given — `updateComponents` carries no data model of its own.
    pub fn update_components(
        surface_id: &str,
        components: &[Map<String, Value>],
        data_model: Option<&Map<String, Value>>,
    ) -> Self {
        let mut body = Map::new();
        body.insert(
            "surfaceId".to_string(),
            Value::String(surface_id.to_string()),
        );
        body.insert(
            "components".to_string(),
            Value::Array(components.iter().cloned().map(Value::Object).collect()),
        );
        let mut messages = vec![message(MESSAGE_TYPE_UPDATE_COMPONENTS, body)];
        if let Some(model) = data_model {
            if !model.is_empty() {
                messages.push(message(
                    MESSAGE_TYPE_UPDATE_DATA_MODEL,
                    data_model_body(surface_id, model),
                ));
            }
        }
        Self::new(messages)
    }

    /// The first message's operation name, or `None` when there is none.
    pub fn message_type(&self) -> Option<&str> {
        let first = self.first_message()?;
        OPERATIONS
            .iter()
            .copied()
            .find(|operation| matches!(first.get(*operation), Some(Value::Object(_))))
    }

    /// The surface id the first operation addresses, when present.
    pub fn surface_id(&self) -> Option<&str> {
        self.operation_body()?.get("surfaceId")?.as_str()
    }

    /// The first message's component list; empty when the operation carries none.
    pub fn components(&self) -> Vec<Map<String, Value>> {
        self.operation_body()
            .and_then(|body| body.get("components").and_then(Value::as_array))
            .map(|components| {
                components
                    .iter()
                    .filter_map(Value::as_object)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The advisory note carried in the root component's vendor extensions, or `None`.
    pub fn note(&self) -> Option<&str> {
        let root = self.root_component()?;
        root.get("metadata")?
            .get("extensions")?
            .get(EXTENSION_NOTE)?
            .as_str()
    }

    /// Returns a copy of this envelope whose root component carries `note`.
    ///
    /// A blank note or a missing root returns an unchanged copy. The original envelope is never
    /// mutated.
    pub fn with_note(&self, note: &str) -> Self {
        if note.trim().is_empty() || self.root_component().is_none() {
            return self.clone();
        }
        let root = self.root_component().cloned().unwrap_or_default();
        let mut metadata = map_of(root.get("metadata"));
        let mut extensions = map_of(metadata.get("extensions"));
        extensions.insert(EXTENSION_NOTE.to_string(), Value::String(note.to_string()));
        metadata.insert("extensions".to_string(), Value::Object(extensions));
        let mut annotated = root;
        annotated.insert("metadata".to_string(), Value::Object(metadata));

        let mut out = Vec::with_capacity(self.messages.len());
        for message in &self.messages {
            let mut message_copy = message.clone();
            for operation in OPERATIONS {
                let Some(Value::Object(body)) = message_copy.get(operation).cloned() else {
                    continue;
                };
                let mut body_copy = body;
                if let Some(Value::Array(components)) = body_copy.get("components") {
                    let replaced: Vec<Value> = components
                        .iter()
                        .map(|component| {
                            let is_root = component
                                .as_object()
                                .and_then(|object| object.get("id"))
                                .and_then(Value::as_str)
                                .is_some_and(|id| id == ROOT_ID);
                            if is_root {
                                Value::Object(annotated.clone())
                            } else {
                                component.clone()
                            }
                        })
                        .collect();
                    body_copy.insert("components".to_string(), Value::Array(replaced));
                }
                message_copy.insert(operation.to_string(), Value::Object(body_copy));
            }
            out.push(message_copy);
        }
        Self::new(out)
    }

    fn root_component(&self) -> Option<&Map<String, Value>> {
        let body = self.operation_body()?;
        let components = body.get("components")?.as_array()?;
        components
            .iter()
            .filter_map(Value::as_object)
            .find(|component| component.get("id").and_then(Value::as_str) == Some(ROOT_ID))
    }

    fn first_message(&self) -> Option<&Map<String, Value>> {
        self.messages.first()
    }

    fn operation_body(&self) -> Option<&Map<String, Value>> {
        let first = self.first_message()?;
        OPERATIONS
            .iter()
            .find_map(|operation| match first.get(*operation) {
                Some(Value::Object(body)) => Some(body),
                _ => None,
            })
    }
}

fn message(operation: &str, body: Map<String, Value>) -> Map<String, Value> {
    let mut message = Map::new();
    message.insert(
        "version".to_string(),
        Value::String(PROTOCOL_VERSION.to_string()),
    );
    message.insert(operation.to_string(), Value::Object(body));
    message
}

fn data_model_body(surface_id: &str, data_model: &Map<String, Value>) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert(
        "surfaceId".to_string(),
        Value::String(surface_id.to_string()),
    );
    body.insert("value".to_string(), Value::Object(data_model.clone()));
    body
}

fn map_of(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn component(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("component object")
    }

    #[test]
    fn create_surface_carries_components_and_optional_data_model() {
        let components = vec![component(
            json!({"id": "root", "component": "Text", "text": "Hi"}),
        )];
        let data_model: Map<String, Value> = json!({"title": "Hello"})
            .as_object()
            .cloned()
            .expect("model object");
        let envelope =
            A2uiEnvelope::create_surface("s-1", "catalog", &components, Some(&data_model));
        assert_eq!(envelope.message_type(), Some(MESSAGE_TYPE_CREATE_SURFACE));
        assert_eq!(envelope.surface_id(), Some("s-1"));
        assert_eq!(envelope.components(), components);
        assert_eq!(envelope.messages().len(), 1);
        let body = envelope.messages()[0]
            .get(MESSAGE_TYPE_CREATE_SURFACE)
            .and_then(Value::as_object)
            .expect("createSurface body");
        assert_eq!(body.get("catalogId"), Some(&json!("catalog")));
        assert_eq!(body.get("dataModel"), Some(&json!({"title": "Hello"})));

        let without_model =
            A2uiEnvelope::create_surface("s-2", "catalog", &components, Some(&Map::new()));
        let body = without_model.messages()[0]
            .get(MESSAGE_TYPE_CREATE_SURFACE)
            .and_then(Value::as_object)
            .expect("createSurface body");
        assert!(!body.contains_key("dataModel"));
    }

    #[test]
    fn update_components_appends_a_data_model_update_when_given() {
        let components = vec![component(
            json!({"id": "root", "component": "Text", "text": "Hi"}),
        )];
        let data_model: Map<String, Value> = json!({"title": "Hello"})
            .as_object()
            .cloned()
            .expect("model object");
        let envelope = A2uiEnvelope::update_components("s-1", &components, Some(&data_model));
        assert_eq!(envelope.messages().len(), 2);
        assert_eq!(
            envelope.message_type(),
            Some(MESSAGE_TYPE_UPDATE_COMPONENTS)
        );
        let second = &envelope.messages()[1];
        assert!(second.get(MESSAGE_TYPE_UPDATE_DATA_MODEL).is_some());
        assert_eq!(
            second
                .get(MESSAGE_TYPE_UPDATE_DATA_MODEL)
                .and_then(Value::as_object)
                .and_then(|body| body.get("value")),
            Some(&json!({"title": "Hello"}))
        );
        assert_eq!(
            A2uiEnvelope::update_components("s-1", &components, None)
                .messages()
                .len(),
            1
        );
    }

    #[test]
    fn note_travels_in_the_root_extensions_without_mutating_the_original() {
        let original = A2uiEnvelope::create_surface(
            "s-note",
            "catalog",
            &[
                component(json!({"id": "root", "component": "Text", "text": "Hi"})),
                component(json!({"id": "other", "component": "Text", "text": "x"})),
            ],
            None,
        );

        let annotated = original.with_note("Already delivered; stop.");

        assert_eq!(annotated.note(), Some("Already delivered; stop."));
        assert_eq!(original.note(), None, "with_note must copy, not mutate");
        assert_eq!(annotated.components()[1], original.components()[1]);
        assert_eq!(original.with_note("  ").note(), None);

        let value: Value =
            serde_json::from_str(&crate::envelope::utils::to_json(&annotated).expect("serialize"))
                .expect("parse");
        let root = &value["messages"][0][MESSAGE_TYPE_CREATE_SURFACE]["components"][0];
        assert_eq!(
            root["metadata"]["extensions"][EXTENSION_NOTE],
            json!("Already delivered; stop.")
        );
    }
}
