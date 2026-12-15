//! Inlines local `$ref` references in tool parameter schemas before they are sent to
//! OpenAI-compatible endpoints.
//!
//! Mirrors Java `OpenAISchemaFlattener` (#4728). Schema generators (Pydantic,
//! Jackson/victools) emit shared types as `$defs` / `definitions` blocks referenced via
//! `{"$ref": "#/$defs/Type"}`. Many endpoints reject or misread such schemas. When a schema
//! contains definition blocks, this flattener substitutes every resolvable local reference with
//! its definition and drops the definition blocks, keeping the schema self-contained; schemas
//! without definition blocks are returned unchanged.
//!
//! Behaviour notes: circular references degrade to a plain object schema, instance-valued
//! keywords (`default`/`const`/`enum`/`example`/`examples`) and `dependentRequired` are kept
//! verbatim, and discriminators whose mapping points into removed definition blocks are
//! dropped. Schemas with a root or nested `$id`, anchors, or dynamic or recursive references
//! are left untouched so named resources keep resolving.

use std::collections::{BTreeSet, HashSet};

use serde_json::{Map, Value};

/// Keywords whose maps hold named schemas: their values are schemas, their keys are names.
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
];

/// Keywords that carry instance values, not schemas (kept verbatim).
const INSTANCE_VALUE_KEYWORDS: &[&str] = &["default", "const", "enum", "example", "examples"];

/// Keywords that are documentation only and never decide how a merge combines constraints.
const ANNOTATION_KEYWORDS: &[&str] = &["title", "description", "default", "example", "examples"];

/// Keywords whose presence means named resources must keep resolving, so the schema is not
/// flattened at all.
const NAMED_RESOURCE_KEYWORDS: &[&str] = &[
    "$id",
    "$anchor",
    "$dynamicAnchor",
    "$recursiveAnchor",
    "$dynamicRef",
    "$recursiveRef",
];

/// `dependentRequired` maps property names to string arrays, not schemas; a property may legally
/// be named `$defs`, so its keys must never be interpreted as schema keywords.
fn is_verbatim_keyword(key: &str) -> bool {
    INSTANCE_VALUE_KEYWORDS.contains(&key) || key == "dependentRequired"
}

/// Returns a flattened copy of the schema, or the input unchanged when there is nothing to
/// resolve or named resources must be preserved.
pub fn flatten(schema: &Value) -> Value {
    if !can_flatten(schema) {
        return schema.clone();
    }
    let resolved = resolve(schema, schema, &BTreeSet::new());
    if resolved.is_object() {
        resolved
    } else {
        schema.clone()
    }
}

fn can_flatten(schema: &Value) -> bool {
    let mut has_defs = false;
    scan(schema, &mut has_defs) && has_defs
}

fn scan(node: &Value, has_defs: &mut bool) -> bool {
    match node {
        Value::Object(map) => {
            if NAMED_RESOURCE_KEYWORDS
                .iter()
                .any(|keyword| map.contains_key(*keyword))
            {
                return false;
            }
            if matches!(map.get("$defs"), Some(Value::Object(_)))
                || matches!(map.get("definitions"), Some(Value::Object(_)))
            {
                *has_defs = true;
            }
            for (key, value) in map {
                if is_verbatim_keyword(key) || key == "discriminator" {
                    continue;
                }
                let named_map = SCHEMA_MAP_KEYWORDS.contains(&key.as_str())
                    || key == "$defs"
                    || key == "definitions";
                if named_map {
                    if let Value::Object(sub) = value {
                        for child in sub.values() {
                            if !scan(child, has_defs) {
                                return false;
                            }
                        }
                        continue;
                    }
                }
                if !scan(value, has_defs) {
                    return false;
                }
            }
            true
        }
        Value::Array(items) => items.iter().all(|item| scan(item, has_defs)),
        _ => true,
    }
}

fn resolve(node: &Value, root: &Value, visited: &BTreeSet<Vec<String>>) -> Value {
    match node {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| resolve(item, root, visited))
                .collect(),
        ),
        Value::Object(map) => resolve_object(map, root, visited),
        other => other.clone(),
    }
}

fn resolve_object(
    map: &Map<String, Value>,
    root: &Value,
    visited: &BTreeSet<Vec<String>>,
) -> Value {
    let mut resolved: Map<String, Value> = Map::new();
    let mut siblings: Map<String, Value> = Map::new();

    let tokens = pointer_tokens(map.get("$ref"));
    let target = tokens
        .as_ref()
        .and_then(|tokens| lookup_pointer(root, tokens));
    if let (Some(tokens), Some(target)) = (tokens.as_ref(), target) {
        if visited.contains(tokens) {
            let ref_name = tokens.last().cloned().unwrap_or_else(|| "#".to_string());
            tracing::warn!(
                reference = %ref_name,
                "Circular reference detected in tool schema"
            );
            let mut fallback = Map::new();
            fallback.insert("type".to_string(), Value::String("object".to_string()));
            fallback.insert(
                "description".to_string(),
                Value::String(format!("(circular: {ref_name})")),
            );
            return Value::Object(fallback);
        }
        let mut next = visited.clone();
        next.insert(tokens.clone());
        match resolve(target, root, &next) {
            Value::Bool(true) => {}
            Value::Object(target) => resolved = target,
            other => return other,
        }
    } else if let Some(reference) = map.get("$ref") {
        siblings.insert("$ref".to_string(), reference.clone());
    }

    for (key, value) in map {
        if key == "$ref" || key == "$defs" || key == "definitions" {
            continue;
        }
        if is_verbatim_keyword(key) {
            siblings.insert(key.clone(), value.clone());
        } else if key == "discriminator" && value.is_object() {
            let Some(disc) = value.as_object() else {
                unreachable!("checked above")
            };
            if !discriminator_points_into_defs(disc, root) {
                siblings.insert(key.clone(), value.clone());
            }
        } else if SCHEMA_MAP_KEYWORDS.contains(&key.as_str()) && value.is_object() {
            let Some(sub) = value.as_object() else {
                unreachable!("checked above")
            };
            let mut out = Map::new();
            for (sub_key, sub_value) in sub {
                out.insert(sub_key.clone(), resolve(sub_value, root, visited));
            }
            siblings.insert(key.clone(), Value::Object(out));
        } else {
            siblings.insert(key.clone(), resolve(value, root, visited));
        }
    }

    if resolved.is_empty() {
        Value::Object(siblings)
    } else {
        Value::Object(merge(resolved, siblings))
    }
}

fn merge(resolved: Map<String, Value>, mut siblings: Map<String, Value>) -> Map<String, Value> {
    let target_keys: HashSet<String> = resolved
        .keys()
        .filter(|key| !ANNOTATION_KEYWORDS.contains(&key.as_str()))
        .cloned()
        .collect();
    let mut sibling_keys: HashSet<String> = siblings
        .keys()
        .filter(|key| !ANNOTATION_KEYWORDS.contains(&key.as_str()))
        .cloned()
        .collect();
    if resolved.get("type") == siblings.get("type") {
        sibling_keys.remove("type");
    }
    let overlap = target_keys.intersection(&sibling_keys).next().is_some();
    let target_constraints = target_keys
        .iter()
        .any(|key| key.as_str() != "type" && key.as_str() != "$ref");
    let sibling_constraints = sibling_keys.iter().any(|key| key.as_str() != "type");
    if overlap || (target_constraints && sibling_constraints) {
        // Adjacent applicators can interact even when their keys differ; keep both via `allOf`.
        let mut all_of: Vec<Value> = match siblings.remove("allOf") {
            Some(Value::Array(existing)) => existing,
            _ => Vec::new(),
        };
        all_of.push(Value::Object(resolved));
        siblings.insert("allOf".to_string(), Value::Array(all_of));
        return siblings;
    }
    let mut merged = resolved;
    for (key, value) in siblings {
        merged.insert(key, value);
    }
    merged
}

fn discriminator_points_into_defs(disc: &Map<String, Value>, root: &Value) -> bool {
    let Some(Value::Object(mapping)) = disc.get("mapping") else {
        return false;
    };
    for reference in mapping.values() {
        if let Some(tokens) = pointer_tokens(Some(reference)) {
            if points_into_definition_block(&tokens) && lookup_pointer(root, &tokens).is_some() {
                return true;
            }
        }
    }
    false
}

/// Parses a local JSON pointer reference (`#`, `#/$defs/Type`, JSON-pointer escapes and percent
/// encoding) into tokens; `None` for remote/non-string/malformed references.
fn pointer_tokens(reference: Option<&Value>) -> Option<Vec<String>> {
    let Some(Value::String(reference)) = reference else {
        return None;
    };
    if !reference.starts_with('#') || has_bad_percent(reference) {
        return None;
    }
    let fragment = percent_decode(&reference[1..])?;
    if fragment.is_empty() {
        return Some(Vec::new());
    }
    let rest = fragment.strip_prefix('/')?;
    if has_bad_tilde(rest) {
        return None;
    }
    Some(
        rest.split('/')
            .map(|token| token.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

/// `%(?![0-9A-Fa-f]{2})`: a percent sign that does not start a two-digit escape.
fn has_bad_percent(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let valid = index + 2 < bytes.len()
                && bytes[index + 1].is_ascii_hexdigit()
                && bytes[index + 2].is_ascii_hexdigit();
            if !valid {
                return true;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    false
}

/// `~(?![01])`: a tilde that is not a JSON-pointer escape.
fn has_bad_tilde(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'~' {
            let valid = index + 1 < bytes.len() && matches!(bytes[index + 1], b'0' | b'1');
            if !valid {
                return true;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    false
}

/// Decodes percent escapes into a UTF-8 string; invalid escapes or invalid UTF-8 return `None`.
fn percent_decode(text: &str) -> Option<String> {
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let byte = text.as_bytes()[index];
        if byte == b'%' {
            let hi = hex_value(*text.as_bytes().get(index + 1)?)?;
            let lo = hex_value(*text.as_bytes().get(index + 2)?)?;
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            let ch = text[index..].chars().next()?;
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            index += ch.len_utf8();
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Resolves a JSON pointer against `root`; `None` when any token does not resolve.
fn lookup_pointer<'a>(root: &'a Value, tokens: &[String]) -> Option<&'a Value> {
    let mut node = root;
    for token in tokens {
        node = match node {
            Value::Object(map) => map.get(token)?,
            Value::Array(items) => {
                if !is_array_index(token) || token.len() > items.len().to_string().len() {
                    return None;
                }
                let index: usize = token.parse().ok()?;
                items.get(index)?
            }
            _ => return None,
        };
    }
    Some(node)
}

/// `0|[1-9][0-9]*`
fn is_array_index(token: &str) -> bool {
    if token == "0" {
        return true;
    }
    !token.is_empty() && !token.starts_with('0') && token.bytes().all(|byte| byte.is_ascii_digit())
}

fn points_into_definition_block(tokens: &[String]) -> bool {
    let mut index = 0;
    while index < tokens.len() {
        let key = tokens[index].as_str();
        if SCHEMA_MAP_KEYWORDS.contains(&key) {
            index += 2;
            continue;
        }
        if is_verbatim_keyword(key) || key == "discriminator" {
            return false;
        }
        if key == "$defs" || key == "definitions" {
            return true;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schema_without_definition_blocks_is_unchanged() {
        let schema = json!({
            "type": "object",
            "properties": { "city": { "type": "string" } }
        });
        assert_eq!(flatten(&schema), schema);
    }

    #[test]
    fn simple_ref_is_inlined_and_definitions_are_dropped() {
        let schema = json!({
            "type": "object",
            "properties": {
                "city": { "$ref": "#/$defs/City" }
            },
            "$defs": {
                "City": { "type": "string", "description": "city name" }
            }
        });
        assert_eq!(
            flatten(&schema),
            json!({
                "type": "object",
                "properties": {
                    "city": { "type": "string", "description": "city name" }
                }
            })
        );
    }

    #[test]
    fn nested_refs_and_array_items_are_resolved() {
        let schema = json!({
            "type": "array",
            "items": { "$ref": "#/definitions/Item" },
            "definitions": {
                "Item": {
                    "type": "object",
                    "properties": {
                        "city": { "$ref": "#/definitions/City" }
                    }
                },
                "City": { "type": "string" }
            }
        });
        assert_eq!(
            flatten(&schema),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": { "city": { "type": "string" } }
                }
            })
        );
    }

    #[test]
    fn circular_reference_degrades_to_a_plain_object() {
        let schema = json!({
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": { "next": { "$ref": "#/$defs/Node" } }
                }
            },
            "$ref": "#/$defs/Node"
        });
        let flattened = flatten(&schema);
        let next = &flattened["properties"]["next"];
        assert_eq!(next["type"], json!("object"));
        assert!(next["description"]
            .as_str()
            .unwrap()
            .contains("(circular: Node)"));
    }

    #[test]
    fn named_resources_disable_flattening() {
        for keyword in ["$id", "$anchor", "$dynamicAnchor", "$dynamicRef"] {
            let mut schema = json!({
                "type": "object",
                "$defs": { "A": { "type": "string" } },
                "properties": { "a": { "$ref": "#/$defs/A" } }
            });
            schema[keyword] = json!("named");
            assert_eq!(
                flatten(&schema),
                schema,
                "{keyword} must disable flattening"
            );
        }
    }

    #[test]
    fn verbatim_keywords_and_dependent_required_survive() {
        let schema = json!({
            "type": "object",
            "$defs": { "A": { "type": "string" } },
            "properties": {
                "a": {
                    "$ref": "#/$defs/A",
                    "default": "x",
                    "enum": ["x", "y"]
                }
            },
            "dependentRequired": { "$defs": ["a"] }
        });
        let flattened = flatten(&schema);
        assert_eq!(flattened["properties"]["a"]["default"], json!("x"));
        assert_eq!(flattened["properties"]["a"]["enum"], json!(["x", "y"]));
        // A property named `$defs` inside `dependentRequired` is data, not a schema block.
        assert_eq!(flattened["dependentRequired"]["$defs"], json!(["a"]));
    }

    #[test]
    fn discriminator_mapping_into_removed_definitions_is_dropped() {
        let schema = json!({
            "$defs": {
                "Cat": { "type": "object" },
                "Dog": { "type": "object" }
            },
            "oneOf": [
                { "$ref": "#/$defs/Cat" },
                { "$ref": "#/$defs/Dog" }
            ],
            "discriminator": {
                "propertyName": "kind",
                "mapping": { "cat": "#/$defs/Cat" }
            }
        });
        let flattened = flatten(&schema);
        assert!(flattened.get("discriminator").is_none(), "{flattened}");
        assert!(flattened.get("$defs").is_none(), "{flattened}");
    }

    #[test]
    fn malformed_pointers_do_not_panic_and_stay_literal() {
        for reference in ["#/bad%2", "#/bad~2", "#/$defs/A/", "#/%ZZ", "https://x/y"] {
            let schema = json!({
                "$defs": { "A": { "type": "string" } },
                "properties": { "a": { "$ref": reference } }
            });
            let flattened = flatten(&schema);
            // The pointer is not resolvable, so the reference stays (with definitions dropped).
            let reference_out = &flattened["properties"]["a"]["$ref"];
            assert_eq!(reference_out, &json!(reference), "{reference}");
        }
    }

    #[test]
    fn siblings_merge_with_all_of_when_applicators_overlap() {
        let schema = json!({
            "$defs": {
                "A": { "type": "object", "properties": { "a": { "type": "string" } } }
            },
            "$ref": "#/$defs/A",
            "properties": { "b": { "type": "number" } }
        });
        let flattened = flatten(&schema);
        let all_of = flattened["allOf"].as_array().expect("allOf").clone();
        assert!(all_of
            .iter()
            .any(|part| part["properties"]["a"].is_object()));
        assert_eq!(flattened["properties"]["b"]["type"], json!("number"));
    }
}
