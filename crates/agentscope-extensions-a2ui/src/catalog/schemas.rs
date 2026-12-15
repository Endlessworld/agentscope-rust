//! The A2UI v1.0 JSON Schemas bound to one catalog, resolved entirely from bundled resources —
//! no network fetch happens at validation time (mirrors Java `A2uiSchemas`).
//!
//! Two details of the official documents drive the setup. References are written relative to a
//! document's own `$id` (`common_types.json#/$defs/…`, `catalog.json#/$defs/…`), so each document
//! is registered under every URI its references can resolve to; `catalog.json` is the placeholder
//! for “the catalog in play” and holds the merged view, which is how one message schema validates
//! a surface that mixes the custom catalog with the basic one. Each component is then checked
//! against the source document that declares it, so a custom catalog cannot redefine a def the
//! basic components rely on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use jsonschema::{Draft, Registry, Resource, Validator};
use serde_json::{json, Value};

use super::{
    embedded_resource, A2uiCatalog, AGENT_TO_RENDERER_LIST_RESOURCE,
    AGENT_TO_RENDERER_LIST_WRAPPER_RESOURCE, AGENT_TO_RENDERER_RESOURCE,
    RENDERER_TO_AGENT_RESOURCE,
};
use crate::error::A2uiError;

/// Canonical base of the bundled v1.0 protocol documents.
pub const PROTOCOL_BASE: &str = "https://a2ui.org/specification/v1_0/";

const COMMON_TYPES_URI: &str = "https://a2ui.org/specification/v1_0/common_types.json";
const CATALOG_PLACEHOLDER_URI: &str = "https://a2ui.org/specification/v1_0/catalog.json";
const LOCAL_CATALOG_URI: &str = "https://a2ui.org/specification/v1_0/catalogs/local/catalog.json";
const WRAPPER_URI: &str =
    "https://a2ui.org/specification/v1_0/json/agent_to_renderer_list_wrapper.json";
const AGENT_TO_RENDERER_URI: &str = "https://a2ui.org/specification/v1_0/agent_to_renderer.json";
const AGENT_TO_RENDERER_LIST_URI: &str =
    "https://a2ui.org/specification/v1_0/json/agent_to_renderer_list.json";
const RENDERER_TO_AGENT_URI: &str = "https://a2ui.org/specification/v1_0/renderer_to_agent.json";

/// The v1.0 JSON Schemas bound to a catalog. Built on first use by [`A2uiCatalog::schemas`] so a
/// catalog that is only read for its guide never pays schema-compilation cost.
pub struct A2uiSchemas {
    registry: Registry<'static>,
    component_owners: HashMap<String, String>,
    component_schemas: Mutex<HashMap<String, Arc<Validator>>>,
    messages: OnceLock<Result<Arc<Validator>, String>>,
    renderer_to_agent: OnceLock<Result<Arc<Validator>, String>>,
}

impl A2uiSchemas {
    pub(crate) fn new(catalog: &A2uiCatalog) -> Result<Self, A2uiError> {
        let common_types = catalog.common_types().clone();
        let mut documents: Vec<(String, Value)> = Vec::new();
        documents.push((COMMON_TYPES_URI.to_string(), common_types.clone()));
        documents.push((
            CATALOG_PLACEHOLDER_URI.to_string(),
            absolute_refs(catalog.document()),
        ));
        for (catalog_id, source) in catalog.source_documents() {
            let uri = catalog_uri(catalog_id);
            let document = absolute_refs(source);
            documents.push((uri.clone(), document.clone()));
            if let Some(declared_id) = source.get("$id").and_then(Value::as_str) {
                if declared_id.starts_with("http") {
                    documents.push((declared_id.to_string(), document.clone()));
                }
            }
            // A catalog's own relative refs resolve beside its id, not beside the protocol root.
            if let Some(index) = uri.rfind('/') {
                documents.push((
                    format!("{}common_types.json", &uri[..=index]),
                    common_types.clone(),
                ));
            }
        }
        documents.push((
            AGENT_TO_RENDERER_URI.to_string(),
            parse_resource(AGENT_TO_RENDERER_RESOURCE)?,
        ));
        documents.push((
            AGENT_TO_RENDERER_LIST_URI.to_string(),
            parse_resource(AGENT_TO_RENDERER_LIST_RESOURCE)?,
        ));
        documents.push((
            WRAPPER_URI.to_string(),
            parse_resource(AGENT_TO_RENDERER_LIST_WRAPPER_RESOURCE)?,
        ));
        documents.push((
            RENDERER_TO_AGENT_URI.to_string(),
            parse_resource(RENDERER_TO_AGENT_RESOURCE)?,
        ));

        let mut pairs: Vec<(String, Resource)> = Vec::with_capacity(documents.len());
        for (uri, mut document) in documents {
            ensure_draft_marker(&mut document);
            pairs.push((uri, Resource::from_contents(document)));
        }
        let registry = Registry::new()
            .draft(Draft::Draft202012)
            .extend(pairs)
            .map_err(|error| {
                A2uiError::Schema(format!("failed to build A2UI schema registry: {error}"))
            })?
            .prepare()
            .map_err(|error| {
                A2uiError::Schema(format!("failed to build A2UI schema registry: {error}"))
            })?;

        let mut component_owners = HashMap::new();
        for name in catalog.component_names() {
            if let Some(owner) = catalog.catalog_id_of(name) {
                component_owners.insert(name.to_string(), owner.to_string());
            }
        }
        Ok(Self {
            registry,
            component_owners,
            component_schemas: Mutex::new(HashMap::new()),
            messages: OnceLock::new(),
            renderer_to_agent: OnceLock::new(),
        })
    }

    /// The schema one submitted component is checked against: the protocol's common properties,
    /// the catalog entry for its name, and a closed property set.
    ///
    /// Returns `Ok(None)` when the name is not catalogued.
    pub fn component(&self, name: &str) -> Result<Option<Arc<Validator>>, A2uiError> {
        let Some(owner) = self.component_owners.get(name) else {
            return Ok(None);
        };
        {
            let cache = self
                .component_schemas
                .lock()
                .map_err(|_| A2uiError::Schema("A2UI schema cache lock poisoned".to_string()))?;
            if let Some(found) = cache.get(name) {
                return Ok(Some(Arc::clone(found)));
            }
        }
        let validator = Arc::new(self.build_component_schema(name, owner)?);
        let mut cache = self
            .component_schemas
            .lock()
            .map_err(|_| A2uiError::Schema("A2UI schema cache lock poisoned".to_string()))?;
        let stored = cache
            .entry(name.to_string())
            .or_insert_with(|| Arc::clone(&validator));
        Ok(Some(Arc::clone(stored)))
    }

    /// The official transport wrapper schema, for checking a whole emitted envelope.
    pub fn messages(&self) -> Result<Arc<Validator>, A2uiError> {
        let cell = self.messages.get_or_init(|| {
            self.compile_ref(WRAPPER_URI)
                .map(Arc::new)
                .map_err(|error| error.to_string())
        });
        match cell {
            Ok(validator) => Ok(Arc::clone(validator)),
            Err(message) => Err(A2uiError::Schema(message.clone())),
        }
    }

    /// The renderer-to-agent event schema (`renderer_to_agent.json`).
    pub fn renderer_to_agent(&self) -> Result<Arc<Validator>, A2uiError> {
        let cell = self.renderer_to_agent.get_or_init(|| {
            self.compile_ref(RENDERER_TO_AGENT_URI)
                .map(Arc::new)
                .map_err(|error| error.to_string())
        });
        match cell {
            Ok(validator) => Ok(Arc::clone(validator)),
            Err(message) => Err(A2uiError::Schema(message.clone())),
        }
    }

    fn build_component_schema(&self, name: &str, owner: &str) -> Result<Validator, A2uiError> {
        let owner_uri = catalog_uri(owner);
        let schema = json!({
            "allOf": [
                {"$ref": format!("{COMMON_TYPES_URI}#/$defs/ComponentCommon")},
                {"$ref": format!("{owner_uri}#/components/{name}")},
                {
                    "type": "object",
                    "properties": {"component": {"not": {"const": "Surface"}}}
                }
            ],
            "unevaluatedProperties": false
        });
        self.compiler().build(&schema).map_err(|error| {
            A2uiError::Schema(format!(
                "A2UI component schema \"{name}\" does not compile: {error}"
            ))
        })
    }

    fn compile_ref(&self, uri: &str) -> Result<Validator, A2uiError> {
        let schema = json!({"$ref": uri});
        self.compiler().build(&schema).map_err(|error| {
            A2uiError::Schema(format!("A2UI schema {uri} does not compile: {error}"))
        })
    }

    fn compiler(&self) -> jsonschema::ValidationOptions<'_> {
        jsonschema::options()
            .with_draft(Draft::Draft202012)
            .with_registry(&self.registry)
    }
}

fn parse_resource(resource: &str) -> Result<Value, A2uiError> {
    let text = embedded_resource(resource)
        .ok_or_else(|| A2uiError::Schema(format!("A2UI protocol schema missing: {resource}")))?;
    serde_json::from_str(text).map_err(|error| {
        A2uiError::Schema(format!(
            "A2UI protocol schema {resource} is not valid JSON: {error}"
        ))
    })
}

/// Registration key for a source document. Catalog ids are often URNs rather than URLs, and after
/// [`absolute_refs`] nothing resolves relatively any more, so a non-URL id only needs a stable key
/// of its own.
fn catalog_uri(catalog_id: &str) -> String {
    if catalog_id.starts_with("http") {
        catalog_id.to_string()
    } else {
        LOCAL_CATALOG_URI.to_string()
    }
}

fn ensure_draft_marker(document: &mut Value) {
    if let Value::Object(map) = document {
        if !map.contains_key("$schema") {
            map.insert(
                "$schema".to_string(),
                Value::String("https://json-schema.org/draft/2020-12/schema".to_string()),
            );
        }
    }
}

/// Rewrites a catalog's relative document references to absolute ones, so resolution does not
/// depend on the catalog declaring a dereferenceable `$id`. `catalog.json` means the catalog
/// document itself and becomes a local reference.
fn absolute_refs(document: &Value) -> Value {
    let mut copy = document.clone();
    rewrite_refs(&mut copy);
    copy
}

fn rewrite_refs(node: &mut Value) {
    match node {
        Value::Array(list) => {
            for item in list {
                rewrite_refs(item);
            }
        }
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref") {
                let reference = reference.clone();
                let (document_part, pointer) = match reference.find('#') {
                    Some(index) => (&reference[..index], &reference[index..]),
                    None => (reference.as_str(), ""),
                };
                let rewritten = if document_part == "catalog.json" {
                    Some(if pointer.is_empty() {
                        "#".to_string()
                    } else {
                        pointer.to_string()
                    })
                } else if document_part.ends_with("common_types.json") {
                    Some(format!("{COMMON_TYPES_URI}{pointer}"))
                } else {
                    None
                };
                if let Some(rewritten) = rewritten {
                    map.insert("$ref".to_string(), Value::String(rewritten));
                }
            }
            for value in map.values_mut() {
                rewrite_refs(value);
            }
        }
        _ => {}
    }
}
