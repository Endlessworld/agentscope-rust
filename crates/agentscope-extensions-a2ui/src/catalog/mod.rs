//! A component catalog in the A2UI v1.0 catalog document format: `components` maps a component
//! name to its JSON Schema, `functions` maps a function name to its schema, and `instructions`
//! carries the authoring guide.
//!
//! The vendored basic catalog is embedded in the binary (`resources/a2ui/v1_0/`, copied verbatim
//! from the Java module; see the crate docs for provenance). A custom document is layered *over*
//! the basic catalog rather than replacing it: the basic components and functions stay available
//! (a custom entry of the same name wins), and each component keeps the id of the catalog that
//! owns it ([`A2uiCatalog::catalog_id_of`]) so the envelope can stamp the ones that differ from the
//! surface default.
//!
//! The catalog doubles as the validation whitelist and the guide the render sub-agent is prompted
//! with ([`A2uiCatalog::guide_text`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::error::A2uiError;

pub mod schemas;
pub use schemas::A2uiSchemas;

/// Vendored A2UI v1.0 basic catalog; also the fallback for unreachable sources.
pub const BASIC_CATALOG_RESOURCE: &str = "a2ui/v1_0/catalogs/basic/catalog.json";

/// The basic catalog's own id — the `catalogId` its components are stamped with.
pub const BASIC_CATALOG_ID: &str =
    "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json";

/// Canonical protocol types every v1.0 catalog may reference.
pub const COMMON_TYPES_RESOURCE: &str = "a2ui/v1_0/common_types.json";
/// Agent-to-renderer message schema.
pub const AGENT_TO_RENDERER_RESOURCE: &str = "a2ui/v1_0/agent_to_renderer.json";
/// Agent-to-renderer message list schema.
pub const AGENT_TO_RENDERER_LIST_RESOURCE: &str = "a2ui/v1_0/agent_to_renderer_list.json";
/// Agent-to-renderer message list wrapper schema.
pub const AGENT_TO_RENDERER_LIST_WRAPPER_RESOURCE: &str =
    "a2ui/v1_0/agent_to_renderer_list_wrapper.json";
/// Renderer-to-agent event schema.
pub const RENDERER_TO_AGENT_RESOURCE: &str = "a2ui/v1_0/renderer_to_agent.json";

const DESCRIPTION_LIMIT: usize = 200;
const SHAPE_LIMIT: usize = 420;

/// Returns the bundled resource text for a known A2UI v1.0 resource path.
pub(crate) fn embedded_resource(path: &str) -> Option<&'static str> {
    match path {
        BASIC_CATALOG_RESOURCE => Some(include_str!(
            "../../resources/a2ui/v1_0/catalogs/basic/catalog.json"
        )),
        COMMON_TYPES_RESOURCE => Some(include_str!("../../resources/a2ui/v1_0/common_types.json")),
        AGENT_TO_RENDERER_RESOURCE => Some(include_str!(
            "../../resources/a2ui/v1_0/agent_to_renderer.json"
        )),
        AGENT_TO_RENDERER_LIST_RESOURCE => Some(include_str!(
            "../../resources/a2ui/v1_0/agent_to_renderer_list.json"
        )),
        AGENT_TO_RENDERER_LIST_WRAPPER_RESOURCE => Some(include_str!(
            "../../resources/a2ui/v1_0/agent_to_renderer_list_wrapper.json"
        )),
        RENDERER_TO_AGENT_RESOURCE => Some(include_str!(
            "../../resources/a2ui/v1_0/renderer_to_agent.json"
        )),
        _ => None,
    }
}

/// A component catalog loaded from a bundled resource, a local file or (later stages) a URL.
pub struct A2uiCatalog {
    catalog_id: String,
    protocol_version: String,
    instructions: String,
    document: Value,
    components: Map<String, Value>,
    functions: Map<String, Value>,
    common_types: Value,
    component_owners: HashMap<String, String>,
    source_documents: BTreeMap<String, Value>,
    schemas: OnceLock<Result<A2uiSchemas, String>>,
}

impl std::fmt::Debug for A2uiCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2uiCatalog")
            .field("catalog_id", &self.catalog_id)
            .field("protocol_version", &self.protocol_version)
            .field("components", &self.component_names())
            .field("functions", &self.function_names())
            .finish()
    }
}

impl A2uiCatalog {
    /// Loads a catalog document.
    ///
    /// `resource_path` may be a bundled resource path (optionally prefixed with `classpath:`), a
    /// `file:` path or a local file path; `None`/blank selects [`BASIC_CATALOG_RESOURCE`].
    /// Unreachable remote/file sources fall back to the vendored basic catalog with a warning,
    /// while a missing bundled resource fails fast.
    ///
    /// `configured_catalog_id` overrides the document's own `catalogId`/`$id` when non-blank.
    pub fn load(
        resource_path: Option<&str>,
        configured_catalog_id: Option<&str>,
    ) -> Result<Self, A2uiError> {
        let requested = resource_path.map(str::trim).unwrap_or("");
        let spec = if requested.is_empty() {
            BASIC_CATALOG_RESOURCE
        } else {
            requested
        };
        let json = if is_remote(spec) {
            read_or_fallback(spec, read_remote(spec))
        } else if is_file(spec) {
            read_or_fallback(spec, read_file(spec))
        } else {
            read_embedded(strip_classpath_prefix(spec)).map(str::to_string)
        }?;
        Self::from_json(&json, configured_catalog_id)
    }

    /// Loads the vendored basic catalog with its declared id.
    pub fn load_basic() -> Result<Self, A2uiError> {
        Self::load(None, None)
    }

    /// Parses a catalog document from JSON text (used by custom catalogs and tests).
    pub fn from_json(
        json_text: &str,
        configured_catalog_id: Option<&str>,
    ) -> Result<Self, A2uiError> {
        parse_catalog(json_text, configured_catalog_id)
    }

    /// The catalog's effective id (configured override or the document's own).
    pub fn catalog_id(&self) -> &str {
        &self.catalog_id
    }

    /// The protocol version the document declares (default `1.0`).
    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// The authoring guide: this catalog's own, followed by the basic catalog's when merged in.
    pub fn instructions(&self) -> &str {
        &self.instructions
    }

    /// Declared component names in the catalog's own order.
    pub fn component_names(&self) -> Vec<&str> {
        self.components.keys().map(String::as_str).collect()
    }

    /// Declared function names in the catalog's own order.
    pub fn function_names(&self) -> Vec<&str> {
        self.functions.keys().map(String::as_str).collect()
    }

    /// The component's JSON Schema as declared, or `None` when not catalogued.
    pub fn component_schema(&self, name: &str) -> Option<&Value> {
        self.components.get(name)
    }

    /// Property names the component declares, including those inherited through `allOf` and
    /// canonical-type references.
    pub fn declared_properties(&self, name: &str) -> HashSet<String> {
        let Some(schema) = self.components.get(name) else {
            return HashSet::new();
        };
        let mut props = Vec::new();
        let mut required = Vec::new();
        let mut visited = HashSet::new();
        self.collect(
            schema,
            &self.document,
            &mut props,
            &mut required,
            &mut visited,
        );
        props.into_iter().map(|(name, _)| name).collect()
    }

    /// The whole catalog document (the merged view for a custom catalog).
    pub fn document(&self) -> &Value {
        &self.document
    }

    /// The canonical common types document (`common_types.json`).
    pub fn common_types(&self) -> &Value {
        &self.common_types
    }

    /// The id of the catalog that owns a component: this catalog's own id for the entries it
    /// declares, [`BASIC_CATALOG_ID`] for the ones merged in from the basic catalog.
    pub fn catalog_id_of(&self, component_name: &str) -> Option<&str> {
        self.component_owners
            .get(component_name)
            .map(String::as_str)
    }

    /// The unmerged source documents keyed by catalog id.
    pub fn source_documents(&self) -> &BTreeMap<String, Value> {
        &self.source_documents
    }

    /// The v1.0 JSON Schemas bound to this catalog, built on first use.
    pub fn schemas(&self) -> Result<&A2uiSchemas, A2uiError> {
        let cell = self
            .schemas
            .get_or_init(|| A2uiSchemas::new(self).map_err(|error| error.to_string()));
        match cell {
            Ok(schemas) => Ok(schemas),
            Err(message) => Err(A2uiError::Schema(message.clone())),
        }
    }

    /// A copy of this catalog offering only the named components.
    ///
    /// The guide and the validation whitelist both derive from the component map, so one pruning
    /// narrows what the model is told about and what a submission may use. `None`, an empty list or
    /// an all-blank list keeps everything. Returns [`A2uiError::UnknownComponent`] when a name is
    /// not catalogued — a typo should fail at wiring time rather than silently shrink the catalog.
    pub fn retain_components(&self, allowed: Option<&[String]>) -> Result<A2uiCatalog, A2uiError> {
        let Some(allowed) = allowed else {
            return Ok(self.clone_without_schemas());
        };
        if allowed.is_empty() {
            return Ok(self.clone_without_schemas());
        }
        let mut keep: Vec<String> = Vec::new();
        for name in allowed {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !self.components.contains_key(trimmed) {
                return Err(A2uiError::UnknownComponent {
                    name: trimmed.to_string(),
                    available: format!("[{}]", self.component_names().join(", ")),
                });
            }
            if !keep.iter().any(|existing| existing == trimmed) {
                keep.push(trimmed.to_string());
            }
        }
        if keep.is_empty() || keep.len() == self.components.len() {
            return Ok(self.clone_without_schemas());
        }
        let mut kept_components = Map::new();
        let mut kept_owners = HashMap::new();
        for (name, schema) in &self.components {
            if keep.iter().any(|allowed_name| allowed_name == name) {
                kept_components.insert(name.clone(), schema.clone());
                if let Some(owner) = self.component_owners.get(name) {
                    kept_owners.insert(name.clone(), owner.clone());
                }
            }
        }
        let mut pruned = self.document.clone();
        if let Value::Object(document) = &mut pruned {
            document.insert(
                "components".to_string(),
                Value::Object(kept_components.clone()),
            );
            let mut defs = match document.get("$defs") {
                Some(Value::Object(defs)) => defs.clone(),
                _ => Map::new(),
            };
            defs.insert(
                "anyComponent".to_string(),
                union_schema("components", kept_components.keys()),
            );
            document.insert("$defs".to_string(), Value::Object(defs));
        }
        Ok(A2uiCatalog {
            catalog_id: self.catalog_id.clone(),
            protocol_version: self.protocol_version.clone(),
            instructions: self.instructions.clone(),
            document: pruned,
            components: kept_components,
            functions: self.functions.clone(),
            common_types: self.common_types.clone(),
            component_owners: kept_owners,
            source_documents: self.source_documents.clone(),
            schemas: OnceLock::new(),
        })
    }

    /// Markdown guide for the render sub-agent: the submission shape, one entry per component,
    /// then the catalog's own `instructions`.
    pub fn guide_text(&self) -> String {
        let mut sb = String::new();
        sb.push_str(&format!(
            "# A2UI Component Catalog ({}, protocol {})\n\n",
            self.catalog_id, self.protocol_version
        ));
        sb.push_str("Submit a flat `components` array. Each entry is `{id, component, ...props}` — properties sit directly beside `component`, never inside a `props` object. Children are referenced by id (`children: [\"a\", \"b\"]` or `child: \"a\"`), never inlined as objects. Exactly one entry must have `id: \"root\"`; every other entry must be reachable from it. Ids must be unique.\n\n");
        sb.push_str("A type written `string | binding | call` accepts a literal, a data binding `{\"@path\": \"/x\"}` or a function call `{\"@call\": \"fn\", \"args\": {...}}`; bind inputs to the data model rather than hard-coding their values. Inside a `shape:` line, `binding` and `call` stand for those two objects.\n\n");
        sb.push_str("A binding is a JSON pointer into the data model: with a leading `/` it is absolute from the model root, without one it is relative to the current scope. A template (`children: {\"componentId\": \"tpl\", \"path\": \"/items\"}`) renders `tpl` once per element of that array, and inside `tpl` and its descendants the scope IS one element — bind `{\"@path\": \"name\"}` or `${name}`, never `/item/name`: the model has no `/item`, so the binding resolves to nothing and every row renders blank. An absolute pointer is still fine inside a template when it names real root data (e.g. `/title`). `@index` is the element's 0-based position.\n\n");
        self.append_common_properties(&mut sb);
        for (name, schema) in &self.components {
            self.append_component(&mut sb, name, schema);
        }
        if !self.functions.is_empty() {
            let names: Vec<&str> = self.functions.keys().map(String::as_str).collect();
            sb.push_str(&format!("## Functions\n\n{}\n\n", names.join(", ")));
            self.append_system_functions(&mut sb);
        }
        if !self.instructions.trim().is_empty() {
            sb.push_str("Where the guide below shows whole protocol messages, submit only their `components` and `dataModel` parts.\n\n");
            sb.push_str(self.instructions.trim());
            sb.push('\n');
        }
        sb
    }

    fn clone_without_schemas(&self) -> A2uiCatalog {
        A2uiCatalog {
            catalog_id: self.catalog_id.clone(),
            protocol_version: self.protocol_version.clone(),
            instructions: self.instructions.clone(),
            document: self.document.clone(),
            components: self.components.clone(),
            functions: self.functions.clone(),
            common_types: self.common_types.clone(),
            component_owners: self.component_owners.clone(),
            source_documents: self.source_documents.clone(),
            schemas: OnceLock::new(),
        }
    }

    fn append_component<'a>(&'a self, sb: &mut String, name: &str, schema: &'a Value) {
        sb.push_str(&format!("### {name}\n"));
        if let Some(description) = text_of(schema, "description") {
            if !description.trim().is_empty() {
                sb.push_str(&clip(description, DESCRIPTION_LIMIT));
                sb.push('\n');
            }
        }
        let mut props = Vec::new();
        let mut required = Vec::new();
        let mut visited = HashSet::new();
        self.collect(
            schema,
            &self.document,
            &mut props,
            &mut required,
            &mut visited,
        );
        // Documented once in the common section, which also names the components that accept it.
        props.retain(|(name, _)| name != "component" && name != "checks");
        if props.is_empty() {
            sb.push_str("- (no properties)\n");
        }
        for (prop_name, resolved) in &props {
            self.append_prop(
                sb,
                prop_name,
                resolved.node,
                resolved.base,
                required.iter().any(|name| name == prop_name),
            );
        }
        sb.push('\n');
    }

    /// One line of the guide's property table: name, type label, enum, description, nested shape.
    fn append_prop<'a>(
        &'a self,
        sb: &mut String,
        name: &str,
        declared: &'a Value,
        base: &'a Value,
        required: bool,
    ) {
        let resolved = self.deref(declared, base);
        let node = resolved.node;
        let node_base = resolved.base;
        sb.push_str(&format!("- `{name}` ({}", self.label(node, node_base, 0)));
        if required {
            sb.push_str(", required");
        }
        sb.push(')');
        if let Some(values) = node.get("enum").and_then(Value::as_array) {
            let labels: Vec<String> = values.iter().map(value_text).collect();
            sb.push_str(&format!(" [{}]", labels.join(", ")));
        }
        let description = text_of(declared, "description").or_else(|| text_of(node, "description"));
        if let Some(description) = description {
            if !description.trim().is_empty() {
                sb.push_str(" — ");
                sb.push_str(&clip(description, DESCRIPTION_LIMIT));
            }
        }
        if let Some(shape) = self.shape_of(node, node_base) {
            sb.push_str("\n  shape: ");
            sb.push_str(&shape);
        }
        sb.push('\n');
    }

    /// The protocol's component-level mixins, documented once instead of on every component that
    /// inherits them.
    fn append_common_properties<'a>(&'a self, sb: &mut String) {
        let common_root = &self.common_types;
        let Some(common) = common_root
            .get("$defs")
            .and_then(|defs| defs.get("ComponentCommon"))
            .and_then(|common| common.get("properties"))
            .and_then(Value::as_object)
        else {
            return;
        };
        sb.push_str("## Common component properties\n\nEvery component accepts these:\n");
        for name in ["catalogId", "accessibility", "metadata"] {
            if let Some(declared) = common.get(name) {
                self.append_prop(sb, name, declared, common_root, false);
            }
        }
        let checkable: Vec<&str> = self
            .components
            .iter()
            .filter(|(_, schema)| inherits_checkable(schema))
            .map(|(name, _)| name.as_str())
            .collect();
        let checks = common_root
            .get("$defs")
            .and_then(|defs| defs.get("Checkable"))
            .and_then(|checkable| checkable.get("properties"))
            .and_then(|properties| properties.get("checks"));
        if !checkable.is_empty() {
            if let Some(checks) = checks {
                sb.push_str(&format!(
                    "\nOnly these components also accept `checks`: {}.\n",
                    checkable.join(", ")
                ));
                self.append_prop(sb, "checks", checks, common_root, false);
            }
        }
        sb.push('\n');
    }

    /// The protocol's system functions, which no catalog lists because every catalog has them.
    fn append_system_functions<'a>(&'a self, sb: &mut String) {
        let Some(index) = self
            .common_types
            .get("$defs")
            .and_then(|defs| defs.get("IndexSystemFunction"))
            .filter(|index| index.is_object())
        else {
            return;
        };
        let description = text_of(index, "description").unwrap_or("");
        sb.push_str(&format!(
            "System function, available in every catalog: `@index` — {}\n",
            clip(description, DESCRIPTION_LIMIT)
        ));
        if let Some(args) = index.get("args") {
            if let Some(shape) = self.shape_of(args, &self.common_types) {
                sb.push_str("  shape: ");
                sb.push_str(&shape);
                sb.push('\n');
            }
        }
        sb.push_str("  usage: {\"@call\": \"@index\"} or {\"@call\": \"@index\", \"args\": {\"offset\": 1}}; inside a List template it is the item's 0-based position, so formatString(\"#${@index(offset: 1)}\") numbers rows from 1.\n\n");
    }

    /// A schema node together with the document its bare `#/…` pointers resolve against.
    fn deref<'a>(&'a self, schema: &'a Value, base: &'a Value) -> Resolved<'a> {
        let mut current = schema;
        let mut from = base;
        for _ in 0..6 {
            let Some(reference) = current.get("$ref").and_then(Value::as_str) else {
                break;
            };
            let Some(target) = self.resolve_ref(reference, from) else {
                break;
            };
            from = self.ref_base(reference, from);
            current = target;
        }
        Resolved {
            node: current,
            base: from,
        }
    }

    /// The document a reference points into. A bare pointer stays in the document it was written in
    /// — `common_types.json`'s own `#/$defs/…` refs must not be looked up in the catalog.
    fn ref_base<'a>(&'a self, reference: &str, from: &'a Value) -> &'a Value {
        let document_part = match reference.find('#') {
            Some(index) => &reference[..index],
            None => reference,
        };
        if document_part.is_empty() {
            return from;
        }
        if document_part.ends_with("catalog.json") {
            &self.document
        } else {
            &self.common_types
        }
    }

    fn resolve_ref<'a>(&'a self, reference: &str, from: &'a Value) -> Option<&'a Value> {
        let pointer = match reference.find('#') {
            Some(index) => &reference[index + 1..],
            None => "",
        };
        let base = self.ref_base(reference, from);
        if pointer.is_empty() {
            Some(base)
        } else {
            pointer_get(base, pointer)
        }
    }

    /// Merges `properties`/`required` across allOf and local/common-type references.
    fn collect<'a>(
        &'a self,
        schema: &'a Value,
        base: &'a Value,
        props: &mut Vec<(String, Resolved<'a>)>,
        required: &mut Vec<String>,
        visited: &mut HashSet<*const Value>,
    ) {
        let resolved = self.deref(schema, base);
        let node = resolved.node;
        let Some(node_obj) = node.as_object() else {
            return;
        };
        if !visited.insert(node as *const Value) {
            return;
        }
        if let Some(Value::Array(all_of)) = node_obj.get("allOf") {
            for member in all_of {
                self.collect(member, resolved.base, props, required, visited);
            }
        }
        if let Some(Value::Object(properties)) = node_obj.get("properties") {
            for (key, value) in properties {
                insert_prop(
                    props,
                    key,
                    Resolved {
                        node: value,
                        base: resolved.base,
                    },
                );
            }
        }
        if let Some(Value::Array(required_values)) = node_obj.get("required") {
            for value in required_values {
                if let Some(name) = value.as_str() {
                    if !required.iter().any(|existing| existing == name) {
                        required.push(name.to_string());
                    }
                }
            }
        }
    }

    /// Type label for the guide's property table. Dynamic types read as `number | binding | call`;
    /// a structural union names its branches (`{event} | {functionCall}`).
    fn label<'a>(&'a self, schema: &'a Value, base: &'a Value, depth: usize) -> String {
        let resolved = self.deref(schema, base);
        let node = resolved.node;
        let from = resolved.base;
        let Some(node_obj) = node.as_object() else {
            return "any".to_string();
        };
        if depth > 4 {
            return "any".to_string();
        }
        let mut props = Vec::new();
        let mut required = Vec::new();
        let mut visited = HashSet::new();
        self.collect(node, from, &mut props, &mut required, &mut visited);
        if find_prop(&props, "@path").is_some() {
            return "binding".to_string();
        }
        if find_prop(&props, "@call").is_some() {
            return "call".to_string();
        }
        if let Some(union) = union_of(node) {
            let mut labels: Vec<String> = Vec::new();
            for branch in union {
                let member = self.deref(branch, from);
                let mut branch_label = self.label(member.node, member.base, depth + 1);
                if branch_label == "object" {
                    if let Some(member_obj) = member.node.as_object() {
                        if member_obj.get("properties").is_some() {
                            branch_label = format!("{{{}}}", field_names(member_obj).join(", "));
                        }
                    }
                }
                if !labels.contains(&branch_label) {
                    labels.push(branch_label);
                }
            }
            return if labels.is_empty() {
                "any".to_string()
            } else {
                labels.join(" | ")
            };
        }
        if let Some(Value::String(type_name)) = node_obj.get("type") {
            return if type_name == "array" {
                self.array_label(node, from)
            } else {
                type_name.clone()
            };
        }
        if let Some(Value::Array(all_of)) = node_obj.get("allOf") {
            // Members that only constrain (if/then, minimum, …) carry no type of their own.
            let mut labels: Vec<String> = Vec::new();
            for member in all_of {
                let member_label = self.label(member, from, depth + 1);
                if member_label != "any" && !labels.contains(&member_label) {
                    labels.push(member_label);
                }
            }
            if !labels.is_empty() {
                return labels.join(" & ");
            }
        }
        if let Some(const_value) = node_obj.get("const") {
            return format!("const {}", value_text(const_value));
        }
        "any".to_string()
    }

    /// `string[]` when the items are a scalar type, plain `array` otherwise.
    fn array_label<'a>(&'a self, node: &'a Value, base: &'a Value) -> String {
        let Some(items) = node.get("items") else {
            return "array".to_string();
        };
        if !items.is_object() {
            return "array".to_string();
        }
        let resolved = self.deref(items, base);
        let Some(type_name) = resolved.node.get("type").and_then(Value::as_str) else {
            return "array".to_string();
        };
        if type_name == "object" || type_name == "array" {
            "array".to_string()
        } else {
            format!("{type_name}[]")
        }
    }

    /// Structural sketch of a property, or `None` when its type label already says everything.
    fn shape_of<'a>(&'a self, schema: &'a Value, base: &'a Value) -> Option<String> {
        let sketch = self.compact(schema, base, 0)?;
        let sketch_obj = sketch.as_object()?;
        if !["properties", "items", "oneOf", "anyOf"]
            .iter()
            .any(|key| sketch_obj.contains_key(*key))
        {
            return None;
        }
        Some(clip(&sketch.to_string(), SHAPE_LIMIT))
    }

    /// Refs resolved, prose and constraints dropped, dynamic unions collapsed to their type label.
    fn compact<'a>(&'a self, schema: &'a Value, base: &'a Value, depth: usize) -> Option<Value> {
        let resolved = self.deref(schema, base);
        let node = resolved.node;
        let from = resolved.base;
        let node_obj = node.as_object()?;
        if depth > 6 {
            return None;
        }
        let mut props = Vec::new();
        let mut required = Vec::new();
        let mut visited = HashSet::new();
        self.collect(node, from, &mut props, &mut required, &mut visited);
        if find_prop(&props, "@path").is_some() {
            return Some(Value::String("binding".to_string()));
        }
        if find_prop(&props, "@call").is_some() {
            return Some(Value::String("call".to_string()));
        }
        if let Some(union) = union_of(node) {
            let label = self.label(node, from, 0);
            if !label.contains('{') {
                return Some(Value::String(label));
            }
            let branches: Vec<Value> = union
                .iter()
                .filter_map(|branch| self.compact(branch, from, depth + 1))
                .collect();
            let mut out = Map::new();
            out.insert(
                if node_obj.contains_key("oneOf") {
                    "oneOf".to_string()
                } else {
                    "anyOf".to_string()
                },
                Value::Array(branches),
            );
            return Some(Value::Object(out));
        }
        let mut out = Map::new();
        copy_field(node_obj, &mut out, "type");
        if let Some(Value::Object(properties)) = node_obj.get("properties") {
            if !properties.is_empty() {
                let mut sketch = Map::new();
                for (key, value) in properties {
                    if let Some(compact_value) = self.compact(value, from, depth + 1) {
                        sketch.insert(key.clone(), compact_value);
                    }
                }
                out.insert("properties".to_string(), Value::Object(sketch));
            }
        }
        copy_field(node_obj, &mut out, "required");
        if let Some(items) = node_obj.get("items") {
            if let Some(compact_items) = self.compact(items, from, depth + 1) {
                out.insert("items".to_string(), compact_items);
            }
        }
        copy_field(node_obj, &mut out, "enum");
        copy_field(node_obj, &mut out, "const");
        if out.is_empty() {
            None
        } else {
            Some(Value::Object(out))
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Resolved<'a> {
    node: &'a Value,
    base: &'a Value,
}

fn parse_catalog(
    json_text: &str,
    configured_catalog_id: Option<&str>,
) -> Result<A2uiCatalog, A2uiError> {
    let root: Value = serde_json::from_str(json_text).map_err(|error| {
        A2uiError::Catalog(format!("A2UI catalog document is not JSON: {error}"))
    })?;
    let Value::Object(mut document) = root else {
        return Err(A2uiError::Catalog(
            "catalog document must be a JSON object".to_string(),
        ));
    };
    let declared_id = map_text(&document, "catalogId")
        .or_else(|| map_text(&document, "$id"))
        .map(str::to_string);
    let catalog_id = match configured_catalog_id
        .map(str::trim)
        .filter(|configured| !configured.is_empty())
    {
        Some(configured) => configured.to_string(),
        None => match declared_id.as_deref().map(str::trim) {
            Some(declared) if !declared.is_empty() => declared.to_string(),
            _ => {
                return Err(A2uiError::Catalog(
                    "catalog document declares neither catalogId nor $id".to_string(),
                ))
            }
        },
    };
    let mut components = entries(&document, "components");
    if components.is_empty() {
        return Err(A2uiError::Catalog(
            "catalog document declares no components".to_string(),
        ));
    }
    let mut functions = entries(&document, "functions");
    let mut component_owners: HashMap<String, String> = HashMap::new();
    for name in components.keys() {
        component_owners.insert(name.clone(), catalog_id.clone());
    }
    let mut source_documents: BTreeMap<String, Value> = BTreeMap::new();
    let mut instructions = map_text(&document, "instructions")
        .unwrap_or("")
        .to_string();

    // The document's own id decides whether it *is* the basic catalog; a configured override only
    // renames the surface default, it does not turn basic into custom.
    if declared_id.as_deref() != Some(BASIC_CATALOG_ID) {
        let basic_text = embedded_resource(BASIC_CATALOG_RESOURCE).ok_or_else(|| {
            A2uiError::Catalog(format!(
                "A2UI catalog resource not found: {BASIC_CATALOG_RESOURCE}"
            ))
        })?;
        let basic_value: Value = serde_json::from_str(basic_text).map_err(|error| {
            A2uiError::Catalog(format!("vendored basic A2UI catalog is not JSON: {error}"))
        })?;
        let Value::Object(basic) = basic_value else {
            return Err(A2uiError::Catalog(
                "vendored basic A2UI catalog must be a JSON object".to_string(),
            ));
        };
        source_documents.insert(BASIC_CATALOG_ID.to_string(), Value::Object(basic.clone()));
        for (name, schema) in entries(&basic, "components") {
            if !components.contains_key(&name) {
                components.insert(name.clone(), schema);
                component_owners.insert(name, BASIC_CATALOG_ID.to_string());
            }
        }
        for (name, schema) in entries(&basic, "functions") {
            functions.entry(name).or_insert(schema);
        }
        merge_into(&mut document, &basic, &components, &functions);
        let basic_instructions = map_text(&basic, "instructions").unwrap_or("");
        if !basic_instructions.trim().is_empty() {
            instructions = if instructions.trim().is_empty() {
                basic_instructions.to_string()
            } else {
                format!("{}\n\n{}", instructions.trim(), basic_instructions.trim())
            };
        }
    }
    source_documents.insert(catalog_id.clone(), Value::Object(document.clone()));

    let common_text = embedded_resource(COMMON_TYPES_RESOURCE).ok_or_else(|| {
        A2uiError::Catalog(format!(
            "A2UI catalog resource not found: {COMMON_TYPES_RESOURCE}"
        ))
    })?;
    let common_types: Value = serde_json::from_str(common_text).map_err(|error| {
        A2uiError::Catalog(format!("A2UI common types are not valid JSON: {error}"))
    })?;
    let protocol_version = map_text(&document, "protocolVersion")
        .unwrap_or("1.0")
        .to_string();
    Ok(A2uiCatalog {
        catalog_id,
        protocol_version,
        instructions,
        document: Value::Object(document),
        components,
        functions,
        common_types,
        component_owners,
        source_documents,
        schemas: OnceLock::new(),
    })
}

/// Writes the merged component/function maps back into the custom document and rebuilds the two
/// union defs from them.
fn merge_into(
    document: &mut Map<String, Value>,
    basic: &Map<String, Value>,
    components: &Map<String, Value>,
    functions: &Map<String, Value>,
) {
    document.insert("components".to_string(), Value::Object(components.clone()));
    document.insert("functions".to_string(), Value::Object(functions.clone()));
    let mut defs = match document.get("$defs") {
        Some(Value::Object(defs)) => defs.clone(),
        _ => Map::new(),
    };
    if let Some(Value::Object(basic_defs)) = basic.get("$defs") {
        for (key, value) in basic_defs {
            if !defs.contains_key(key) {
                defs.insert(key.clone(), value.clone());
            }
        }
    }
    defs.insert(
        "anyComponent".to_string(),
        union_schema("components", components.keys()),
    );
    defs.insert(
        "anyFunction".to_string(),
        union_schema("functions", functions.keys()),
    );
    document.insert("$defs".to_string(), Value::Object(defs));
}

fn union_schema<'a>(section: &str, names: impl Iterator<Item = &'a String>) -> Value {
    let one_of: Vec<Value> = names
        .map(|name| json!({"$ref": format!("#/{section}/{name}")}))
        .collect();
    let mut node = Map::new();
    node.insert("oneOf".to_string(), Value::Array(one_of));
    Value::Object(node)
}

fn entries(document: &Map<String, Value>, field: &str) -> Map<String, Value> {
    match document.get(field) {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

fn map_text<'a>(map: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    map.get(field).and_then(Value::as_str)
}

fn text_of<'a>(node: &'a Value, field: &str) -> Option<&'a str> {
    node.get(field).and_then(Value::as_str)
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn is_remote(spec: &str) -> bool {
    let lower = spec.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn is_file(spec: &str) -> bool {
    if spec.starts_with("file:") || spec.starts_with('/') {
        return true;
    }
    let bytes = spec.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn strip_classpath_prefix(spec: &str) -> &str {
    spec.strip_prefix("classpath:").unwrap_or(spec)
}

fn read_embedded(resource_path: &str) -> Result<&'static str, A2uiError> {
    embedded_resource(resource_path).ok_or_else(|| {
        A2uiError::Catalog(format!("A2UI catalog resource not found: {resource_path}"))
    })
}

fn read_or_fallback(spec: &str, attempt: Result<String, A2uiError>) -> Result<String, A2uiError> {
    match attempt {
        Ok(json) => Ok(json),
        Err(error) => {
            tracing::warn!(
                source = %spec,
                error = %error,
                "A2UI catalog source is unreachable; falling back to the vendored basic catalog"
            );
            read_embedded(BASIC_CATALOG_RESOURCE).map(str::to_string)
        }
    }
}

/// Wall-clock budget for one remote catalog fetch, matching Java `REMOTE_TIMEOUT`.
const REMOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Fetches an `http(s)` catalog. Runs on its own thread with its own single-threaded runtime, so
/// it works from both sync wiring code and inside an existing async runtime (where blocking on a
/// nested runtime would panic).
fn read_remote(spec: &str) -> Result<String, A2uiError> {
    let url = spec.to_string();
    std::thread::spawn(move || fetch_remote(&url))
        .join()
        .map_err(|_| A2uiError::Catalog(format!("A2UI catalog fetch thread panicked for {spec}")))?
}

fn fetch_remote(spec: &str) -> Result<String, A2uiError> {
    agentscope_core::tls::ensure_crypto_provider();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            A2uiError::Catalog(format!("failed to start A2UI catalog fetcher: {error}"))
        })?;
    let url = spec.to_string();
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(REMOTE_TIMEOUT)
            .build()
            .map_err(|error| {
                A2uiError::Catalog(format!("failed to build A2UI catalog HTTP client: {error}"))
            })?;
        let response = client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                A2uiError::Catalog(format!("failed to fetch A2UI catalog {url}: {error}"))
            })?;
        let status = response.status();
        if status.as_u16() != 200 {
            return Err(A2uiError::Catalog(format!(
                "HTTP {status} fetching A2UI catalog {url}"
            )));
        }
        response.text().await.map_err(|error| {
            A2uiError::Catalog(format!("failed to read A2UI catalog {url}: {error}"))
        })
    })
}

fn read_file(spec: &str) -> Result<String, A2uiError> {
    let path = if let Some(rest) = spec.strip_prefix("file:") {
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        // `file:///C:/...` leaves a leading slash before the Windows drive letter.
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            &rest[1..]
        } else {
            rest
        }
    } else {
        spec
    };
    std::fs::read_to_string(path).map_err(|error| {
        A2uiError::Catalog(format!("failed to read A2UI catalog file {spec}: {error}"))
    })
}

fn insert_prop<'a>(props: &mut Vec<(String, Resolved<'a>)>, key: &str, resolved: Resolved<'a>) {
    if let Some(index) = props.iter().position(|(existing, _)| existing == key) {
        props[index].1 = resolved;
    } else {
        props.push((key.to_string(), resolved));
    }
}

fn find_prop<'a, 'b>(props: &'a [(String, Resolved<'b>)], key: &str) -> Option<&'a Resolved<'b>> {
    props
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, resolved)| resolved)
}

fn union_of(node: &Value) -> Option<&[Value]> {
    if let Some(values) = node
        .get("oneOf")
        .and_then(Value::as_array)
        .filter(|values| !values.is_empty())
    {
        return Some(values.as_slice());
    }
    node.get("anyOf")
        .and_then(Value::as_array)
        .filter(|values| !values.is_empty())
        .map(Vec::as_slice)
}

fn field_names(node: &Map<String, Value>) -> Vec<String> {
    let names: Vec<String> = match node.get("properties") {
        Some(Value::Object(properties)) => properties.keys().cloned().collect(),
        _ => Vec::new(),
    };
    if names.len() <= 4 {
        names
    } else {
        let mut head: Vec<String> = names.into_iter().take(3).collect();
        head.push("…".to_string());
        head
    }
}

fn inherits_checkable(schema: &Value) -> bool {
    schema
        .get("allOf")
        .and_then(Value::as_array)
        .map(|members| {
            members.iter().any(|member| {
                member
                    .get("$ref")
                    .and_then(Value::as_str)
                    .is_some_and(|reference| reference.ends_with("#/$defs/Checkable"))
            })
        })
        .unwrap_or(false)
}

fn pointer_get<'a>(mut current: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        return Some(current);
    }
    for raw in pointer.split('/') {
        if raw.is_empty() {
            continue;
        }
        let step = raw.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&step)?,
            Value::Array(list) => list.get(step.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn copy_field(from: &Map<String, Value>, to: &mut Map<String, Value>, field: &str) {
    if let Some(value) = from.get(field) {
        to.insert(field.to_string(), value.clone());
    }
}

fn clip(value: &str, limit: usize) -> String {
    let flat = value.replace('\n', " ");
    let flat = flat.trim();
    if flat.chars().count() <= limit {
        flat.to_string()
    } else {
        let head: String = flat.chars().take(limit).collect();
        format!("{head}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::A2uiConfig;
    use crate::envelope::validator::validate;
    use crate::envelope::{utils, A2uiEnvelope};
    use serde_json::json;

    const BADGE: &str = r#"{"Badge":{"type":"object","properties":{"component":{"const":"Badge"},"text":{"$ref":"common_types.json#/$defs/DynamicString"}},"required":["component","text"]}}"#;

    fn custom_catalog_json(components: &str) -> String {
        format!(
            r#"{{"catalogId":"teamer:a2ui/teapot","protocolVersion":"1.0","instructions":"Use Badge for status.","components":{components}}}"#
        )
    }

    fn components(value: Value) -> Vec<Map<String, Value>> {
        value
            .as_array()
            .expect("component array")
            .iter()
            .filter_map(Value::as_object)
            .cloned()
            .collect()
    }

    fn count_of(text: &str, needle: &str) -> usize {
        text.matches(needle).count()
    }

    #[test]
    fn basic_catalog_declares_the_official_eighteen_components() {
        let catalog = A2uiCatalog::load(None, None).expect("basic catalog");
        assert_eq!(catalog.catalog_id(), BASIC_CATALOG_ID);
        assert_eq!(catalog.protocol_version(), "1.0");
        assert_eq!(catalog.component_names().len(), 18);
        assert!(catalog.component_names().contains(&"ChoicePicker"));
        assert_eq!(catalog.function_names().len(), 14);
        assert_eq!(catalog.catalog_id_of("Text"), Some(BASIC_CATALOG_ID));
        assert_eq!(catalog.catalog_id_of("NoSuchComponent"), None);
        assert!(catalog.declared_properties("Text").contains("text"));
        assert!(catalog.schemas().is_ok());
    }

    #[test]
    fn custom_catalog_layers_over_the_basic_catalog_and_keeps_ownership() {
        let catalog =
            A2uiCatalog::from_json(&custom_catalog_json(BADGE), None).expect("custom catalog");

        assert_eq!(catalog.catalog_id(), "teamer:a2ui/teapot");
        assert_eq!(catalog.protocol_version(), "1.0");
        assert_eq!(catalog.component_names().len(), 19);
        for name in ["Badge", "Text", "ChoicePicker"] {
            assert!(catalog.component_names().contains(&name), "missing {name}");
        }
        assert_eq!(catalog.catalog_id_of("Badge"), Some("teamer:a2ui/teapot"));
        assert_eq!(catalog.catalog_id_of("Text"), Some(BASIC_CATALOG_ID));
        assert_eq!(catalog.catalog_id_of("NoSuchComponent"), None);
        assert_eq!(catalog.function_names().len(), 14);
        assert!(catalog.guide_text().contains("### Badge"));
        assert!(catalog.guide_text().contains("### TextField"));
        assert!(catalog.instructions().starts_with("Use Badge for status."));
        assert!(catalog.instructions().contains("formatString"));

        let overridden = A2uiCatalog::from_json(
            &custom_catalog_json(BADGE),
            Some("agentscope.io:a2ui/basic"),
        )
        .expect("configured catalog id");
        assert_eq!(overridden.catalog_id(), "agentscope.io:a2ui/basic");
        assert_eq!(
            overridden.catalog_id_of("Badge"),
            Some("agentscope.io:a2ui/basic")
        );
        assert_eq!(overridden.catalog_id_of("Text"), Some(BASIC_CATALOG_ID));
    }

    #[test]
    fn a_custom_entry_wins_over_the_basic_component_of_the_same_name() {
        let custom = custom_catalog_json(
            r#"{"Text":{"type":"object","properties":{"component":{"const":"Text"},"tone":{"type":"string"}},"required":["component","tone"]}}"#,
        );
        let catalog = A2uiCatalog::from_json(&custom, None).expect("custom catalog");
        assert_eq!(catalog.component_names().len(), 18);
        assert_eq!(catalog.catalog_id_of("Text"), Some("teamer:a2ui/teapot"));
        assert_eq!(catalog.catalog_id_of("Column"), Some(BASIC_CATALOG_ID));

        let errors = validate(
            &components(json!([{"id": "root", "component": "Text", "text": "Hi"}])),
            &catalog,
            50,
        );
        assert!(
            errors.iter().any(|error| error.contains("tone")),
            "the custom Text schema must be the one in force: {errors:?}"
        );
    }

    #[test]
    fn a_custom_component_is_rejected_against_its_own_schema() {
        let catalog =
            A2uiCatalog::from_json(&custom_catalog_json(BADGE), None).expect("custom catalog");
        let errors = validate(
            &components(json!([{"id": "root", "component": "Badge", "text": 42}])),
            &catalog,
            50,
        );
        assert!(
            !errors.is_empty(),
            "Badge with numeric text must be rejected"
        );
        assert!(
            errors.iter().any(|error| error.contains("Badge")),
            "{errors:?}"
        );
    }

    #[test]
    fn mixed_surface_passes_the_wrapper_schema_when_stamped() {
        let catalog =
            A2uiCatalog::from_json(&custom_catalog_json(BADGE), None).expect("custom catalog");
        let tree = components(json!([
            {"id": "root", "component": "Column", "catalogId": BASIC_CATALOG_ID, "children": ["t", "b"]},
            {"id": "t", "component": "Text", "catalogId": BASIC_CATALOG_ID, "text": "Hi"},
            {"id": "b", "component": "Badge", "text": {"@call": "formatString", "args": {"value": "Status: ${/status}"}}}
        ]));
        let envelope = A2uiEnvelope::create_surface("s-1", catalog.catalog_id(), &tree, None);
        let json = utils::to_json(&envelope).expect("serialize");
        let value: Value = serde_json::from_str(&json).expect("parse");
        let errors: Vec<String> = catalog
            .schemas()
            .expect("schemas")
            .messages()
            .expect("wrapper")
            .iter_errors(&value)
            .map(|error| error.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn the_basic_catalog_stamps_nothing_and_accepts_its_envelope() {
        let catalog = A2uiCatalog::load_basic().expect("basic catalog");
        let tree = components(json!([
            {"id": "root", "component": "Column", "children": ["t"]},
            {"id": "t", "component": "Text", "text": "Hi"}
        ]));
        let envelope = A2uiEnvelope::create_surface("s-1", catalog.catalog_id(), &tree, None);
        let json = utils::to_json(&envelope).expect("serialize");
        let value: Value = serde_json::from_str(&json).expect("parse");
        let errors: Vec<String> = catalog
            .schemas()
            .expect("schemas")
            .messages()
            .expect("wrapper")
            .iter_errors(&value)
            .map(|error| error.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn pruning_narrows_the_guide_and_the_accepted_submissions_together() {
        let catalog = A2uiCatalog::load_basic().expect("basic catalog");
        let allowed = vec!["Card".to_string(), "Column".to_string(), "Text".to_string()];
        let pruned = catalog.retain_components(Some(&allowed)).expect("pruned");

        assert_eq!(pruned.component_names(), vec!["Text", "Column", "Card"]);
        assert_eq!(pruned.catalog_id(), catalog.catalog_id());
        assert_eq!(pruned.catalog_id_of("Text"), Some(BASIC_CATALOG_ID));
        assert_eq!(pruned.catalog_id_of("TextField"), None);
        assert_eq!(pruned.function_names(), catalog.function_names());
        let guide = pruned.guide_text();
        assert!(guide.contains("### Text"));
        assert!(!guide.contains("### TextField"), "{guide}");
        assert!(!guide.contains("### DateTimeInput"), "{guide}");

        let rejected = validate(
            &components(json!([
                {"id": "root", "component": "TextField", "label": "Email", "value": {"@path": "/email"}}
            ])),
            &pruned,
            50,
        );
        assert!(
            rejected.iter().any(|error| error.contains("TextField")),
            "{rejected:?}"
        );

        let envelope = A2uiEnvelope::create_surface(
            "s-1",
            pruned.catalog_id(),
            &components(json!([
                {"id": "root", "component": "Card", "child": "t"},
                {"id": "t", "component": "Text", "text": "Hi"}
            ])),
            None,
        );
        let json = utils::to_json(&envelope).expect("serialize");
        let value: Value = serde_json::from_str(&json).expect("parse");
        let errors: Vec<String> = pruned
            .schemas()
            .expect("schemas")
            .messages()
            .expect("wrapper")
            .iter_errors(&value)
            .map(|error| error.to_string())
            .collect();
        assert!(errors.is_empty(), "pruned envelope rejected: {errors:?}");
    }

    #[test]
    fn pruning_keeps_everything_by_default_and_fails_fast_on_an_unknown_name() {
        let catalog = A2uiCatalog::load_basic().expect("basic catalog");
        let keys = catalog.component_names();
        assert_eq!(
            catalog
                .retain_components(None)
                .expect("kept")
                .component_names(),
            keys
        );
        assert_eq!(
            catalog
                .retain_components(Some(&[]))
                .expect("kept")
                .component_names(),
            keys
        );
        let blanks = vec!["  ".to_string(), String::new()];
        assert_eq!(
            catalog
                .retain_components(Some(&blanks))
                .expect("kept")
                .component_names(),
            keys
        );
        let all: Vec<String> = keys.iter().map(|name| name.to_string()).collect();
        assert_eq!(
            catalog
                .retain_components(Some(&all))
                .expect("kept")
                .component_names(),
            keys
        );

        let allowed = vec!["Text".to_string(), "NoSuchComponent".to_string()];
        let error = catalog
            .retain_components(Some(&allowed))
            .expect_err("unknown component must fail");
        let message = error.to_string();
        assert!(message.contains("NoSuchComponent"), "{message}");
        assert!(
            message.contains("TextField"),
            "must list what is available: {message}"
        );
    }

    #[test]
    fn the_config_allowlist_narrows_the_loaded_catalog() {
        let config = A2uiConfig::builder()
            .catalog_components(["Card", " Column ", "Text", ""])
            .build();
        let catalog = A2uiCatalog::load(None, None).expect("basic catalog");
        let pruned = catalog
            .retain_components(config.catalog_components())
            .expect("pruned");
        assert_eq!(pruned.component_names(), vec!["Text", "Column", "Card"]);

        let defaults = A2uiConfig::defaults();
        let full = A2uiCatalog::load(Some(defaults.catalog_resource()), defaults.catalog_id())
            .expect("load")
            .retain_components(defaults.catalog_components())
            .expect("retain");
        assert_eq!(full.component_names(), catalog.component_names());
    }

    #[test]
    fn guide_documents_the_protocol_mixins_once_and_names_the_checkable_components() {
        let catalog = A2uiCatalog::load_basic().expect("basic catalog");
        let guide = catalog.guide_text();
        assert!(guide.contains("## Common component properties"), "{guide}");
        for mixin in ["`catalogId`", "`accessibility`", "`metadata`"] {
            assert!(guide.contains(mixin), "{mixin} must reach the model");
        }
        assert!(guide.contains("aria-live") || guide.contains("polite"));
        assert!(guide.contains("`@index`"), "{guide}");
        assert!(guide.contains("Only these components also accept `checks`:"));
        assert!(
            guide.contains("TextField, CheckBox, ChoicePicker"),
            "{guide}"
        );
        assert_eq!(
            count_of(&guide, "\"condition\":\"binding | call\""),
            1,
            "the checks shape is documented once, not on every Checkable component"
        );
        let components_section = &guide[guide.find("### ").expect("components section")..];
        assert_eq!(count_of(components_section, "- `checks`"), 0);
    }

    #[test]
    fn the_guide_teaches_the_template_item_scope() {
        let guide = A2uiCatalog::load_basic()
            .expect("basic catalog")
            .guide_text();
        assert!(guide.contains("the scope IS one element"), "{guide}");
        assert!(guide.contains("never `/item/name`"), "{guide}");
        assert!(guide.contains("{\"@path\": \"name\"}"), "{guide}");
        assert!(guide.contains("renders blank"), "{guide}");
    }

    #[test]
    fn unreachable_catalog_sources_fall_back_to_the_built_in_catalog() {
        let basic = A2uiCatalog::load_basic().expect("basic catalog");
        let missing =
            std::env::temp_dir().join(format!("agentscope-a2ui-gone-{}.json", std::process::id()));
        let specs = [
            missing.to_string_lossy().to_string(),
            "http://127.0.0.1:1/a2ui.json".to_string(),
        ];
        for spec in specs {
            let catalog =
                A2uiCatalog::load(Some(&spec), Some("agentscope.io:a2ui/basic")).expect("fallback");
            assert_eq!(
                catalog.component_names(),
                basic.component_names(),
                "source {spec} must fall back, not fail"
            );
        }
    }

    #[test]
    fn classpath_catalog_accepts_the_explicit_prefix_and_missing_fails_fast() {
        let basic = A2uiCatalog::load_basic().expect("basic catalog");
        let spec = format!("classpath:{BASIC_CATALOG_RESOURCE}");
        let explicit = A2uiCatalog::load(Some(&spec), None).expect("classpath catalog");
        assert_eq!(explicit.component_names(), basic.component_names());
        assert!(A2uiCatalog::load(Some("classpath:a2ui/does-not-exist.json"), None).is_err());
    }

    #[test]
    fn a_custom_catalog_file_loads_from_path_and_file_uri() {
        let dir = std::env::temp_dir().join(format!("agentscope-a2ui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("teapot-catalog.json");
        std::fs::write(&path, custom_catalog_json(BADGE)).expect("write catalog");

        let path_spec = path.to_string_lossy().to_string();
        let from_path = A2uiCatalog::load(Some(&path_spec), None).expect("load path");
        assert_eq!(from_path.catalog_id(), "teamer:a2ui/teapot");

        let uri = format!("file:///{}", path_spec.replace('\\', "/"));
        let from_uri = A2uiCatalog::load(Some(&uri), None).expect("load file uri");
        assert_eq!(from_uri.catalog_id(), "teamer:a2ui/teapot");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn malformed_catalog_documents_fail_fast() {
        assert!(A2uiCatalog::from_json("[]", None).is_err());
        assert!(A2uiCatalog::from_json("not json", None).is_err());
        assert!(A2uiCatalog::from_json(r#"{"components":{"Text":{}}}"#, None).is_err());
        assert!(A2uiCatalog::from_json(r#"{"catalogId":"x","components":{}}"#, None).is_err());
    }

    /// Serves one HTTP response on a loopback port and returns the address plus the server thread.
    fn serve_once(status: u16, body: &str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let body = body.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let reason = if status == 200 { "OK" } else { "Not Found" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        (addr, handle)
    }

    #[test]
    fn an_http_catalog_is_loaded_and_overlaid_on_the_basic_catalog() {
        let (addr, server) = serve_once(200, &custom_catalog_json(BADGE));
        let spec = format!("http://{addr}/teapot-catalog.json");
        let catalog = A2uiCatalog::load(Some(&spec), None).expect("http catalog");
        server.join().expect("server thread");
        assert_eq!(catalog.catalog_id(), "teamer:a2ui/teapot");
        assert!(catalog.component_schema("Badge").is_some());
        assert!(catalog.component_schema("Text").is_some());
        assert_eq!(catalog.catalog_id_of("Badge"), Some("teamer:a2ui/teapot"));
        assert_eq!(catalog.catalog_id_of("Text"), Some(BASIC_CATALOG_ID));
    }

    #[test]
    fn an_http_error_falls_back_to_the_basic_catalog() {
        let (addr, server) = serve_once(404, "not found");
        let spec = format!("http://{addr}/missing.json");
        let catalog = A2uiCatalog::load(Some(&spec), None).expect("fallback");
        server.join().expect("server thread");
        assert_eq!(catalog.catalog_id(), BASIC_CATALOG_ID);
        assert_eq!(catalog.component_names().len(), 18);
    }
}
