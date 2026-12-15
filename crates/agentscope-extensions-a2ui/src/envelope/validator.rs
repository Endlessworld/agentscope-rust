//! Validates a submitted component list against the official v1.0 JSON Schemas plus the graph
//! rules those schemas cannot express. Failures come back as short actionable sentences the
//! render sub-agent can self-correct from; nothing panics here.
//!
//! Schema checks run per component name rather than against the catalog's `anyComponent` union:
//! the union reports every branch's failure for one mistake. The graph rules — a root named
//! `root`, no dangling id reference, no unreachable component — are plain JSON Schema blind spots,
//! so they are checked here; a renderer in strict mode rejects the same shapes.

use std::collections::HashSet;

use jsonschema::error::ValidationErrorKind;
use jsonschema::ValidationError;
use serde_json::{Map, Value};

use super::ROOT_ID;
use crate::catalog::A2uiCatalog;

/// Maximum number of error lines reported for one submission.
pub const MAX_REPORTED_ERRORS: usize = 20;

/// Property names the protocol uses to point at another component by id.
pub const REFERENCE_KEYS: [&str; 5] = ["child", "children", "trigger", "content", "componentId"];

/// Validates a submitted component list without a data model to check bindings against.
///
/// Returns human-readable errors; empty when the submission is valid.
pub fn validate(
    components: &[Map<String, Value>],
    catalog: &A2uiCatalog,
    max_components: usize,
) -> Vec<String> {
    validate_with_data_model(components, catalog, max_components, None)
}

/// Validates a submitted component list.
///
/// `data_model` is the surface's initial data model, or `None` when there is none to check
/// against. Only a complete model can be checked, so a caller updating an existing surface passes
/// `None` rather than a partial one.
pub fn validate_with_data_model(
    components: &[Map<String, Value>],
    catalog: &A2uiCatalog,
    max_components: usize,
    data_model: Option<&Map<String, Value>>,
) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    if components.is_empty() {
        errors.push(
            "`components` must be a non-empty array of {id, component, ...props}.".to_string(),
        );
        return errors;
    }
    if components.len() > max_components {
        return vec![format!(
            "`components` has {} entries but at most {} are allowed per surface. Generate repeated items from one List template (`children: {{\"path\": \"/items\", \"componentId\": \"tpl\"}}`) instead of one component per item; if the surface still does not fit, render the most important sections and add a Text stating how many entries were omitted — do not resubmit the same oversized tree.",
            components.len(),
            max_components
        )];
    }
    let mut by_id: Vec<(String, &Map<String, Value>)> = Vec::new();
    for (index, component) in components.iter().enumerate() {
        let where_at = format!("components[{index}]");
        let id = string_of(component.get("id"));
        match id {
            Some(id) if !id.trim().is_empty() => {
                if let Some(index) = by_id.iter().position(|(known, _)| known.as_str() == id) {
                    errors.push(format!("duplicate component id \"{id}\"."));
                    by_id[index].1 = component;
                } else {
                    by_id.push((id.to_string(), component));
                }
            }
            _ => errors.push(format!("{where_at} is missing a non-blank string `id`.")),
        }
        let name = string_of(component.get("component"));
        let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
            errors.push(format!("{where_at} is missing string `component`."));
            continue;
        };
        if catalog.component_schema(name).is_none() {
            errors.push(format!(
                "{where_at} uses unknown component \"{name}\"; available: [{}]",
                catalog.component_names().join(", ")
            ));
            continue;
        }
        errors.extend(schema_errors(component, id.unwrap_or(""), name, catalog));
    }
    errors.extend(graph_errors(&by_id));
    if let Some(model) = data_model {
        errors.extend(binding_errors(&by_id, model));
    }
    capped(errors)
}

fn schema_errors(
    component: &Map<String, Value>,
    id: &str,
    name: &str,
    catalog: &A2uiCatalog,
) -> Vec<String> {
    let schemas = match catalog.schemas() {
        Ok(schemas) => schemas,
        Err(error) => {
            return vec![format!(
                "component \"{id}\" ({name}): A2UI schema unavailable: {error}"
            )]
        }
    };
    let validator = match schemas.component(name) {
        Ok(Some(validator)) => validator,
        Ok(None) => return Vec::new(),
        Err(error) => {
            return vec![format!(
                "component \"{id}\" ({name}): A2UI schema does not compile: {error}"
            )]
        }
    };
    let declared = catalog.declared_properties(name);
    let instance = Value::Object(component.clone());
    let mut failures: Vec<ValidationError<'_>> = Vec::new();
    for failure in validator.iter_errors(&instance) {
        // A closed schema also reports a declared property as unevaluated once that property's
        // own check failed; the specific failure above it is the actionable one.
        if let ValidationErrorKind::UnevaluatedProperties { unexpected } = failure.kind() {
            if !unexpected.is_empty()
                && unexpected
                    .iter()
                    .all(|property| declared.contains(property))
            {
                continue;
            }
        }
        failures.push(failure);
    }
    let mut errors = Vec::new();
    for failure in collapse_unions(failures) {
        let location = failure.instance_path().to_string();
        errors.push(format!(
            "component \"{id}\" ({name}){}: {}",
            if location.is_empty() {
                String::new()
            } else {
                format!(" at {location}")
            },
            failure
        ));
    }
    errors
}

fn is_union_kind(kind: &ValidationErrorKind) -> bool {
    matches!(
        kind,
        ValidationErrorKind::AnyOf { .. }
            | ValidationErrorKind::OneOfNotValid { .. }
            | ValidationErrorKind::OneOfMultipleValid { .. }
    )
}

/// A union reports every alternative's failure for one mistake, so a single mistyped prop can
/// produce dozens of lines and push the real problems past the report cap. Keep one line per union
/// — the deepest, first-reported specific failure inside it — and leave failures that sit outside
/// any union alone.
fn collapse_unions<'a>(failures: Vec<ValidationError<'a>>) -> Vec<ValidationError<'a>> {
    let mut unions: Vec<String> = Vec::new();
    for failure in &failures {
        if is_union_kind(failure.kind()) {
            let location = failure.instance_path().to_string();
            if !unions.contains(&location) {
                unions.push(location);
            }
        }
    }
    unions.sort_by_key(|location| location.len());
    let mut dropped = vec![false; failures.len()];
    for union in &unions {
        let mut subtree: Vec<usize> = Vec::new();
        let mut best: Option<usize> = None;
        let mut best_depth: usize = 0;
        for (index, failure) in failures.iter().enumerate() {
            if dropped[index] {
                continue;
            }
            let at = failure.instance_path().to_string();
            if at != *union && !at.starts_with(&format!("{union}/")) {
                continue;
            }
            subtree.push(index);
            if is_union_kind(failure.kind()) {
                continue;
            }
            let depth = if at.is_empty() {
                0
            } else {
                at.split('/').count()
            };
            if best.is_none() || depth > best_depth {
                best_depth = depth;
                best = Some(index);
            }
        }
        let Some(best) = best else {
            continue;
        };
        for index in subtree {
            if index != best {
                dropped[index] = true;
            }
        }
    }
    failures
        .into_iter()
        .enumerate()
        .filter_map(
            |(index, failure)| {
                if dropped[index] {
                    None
                } else {
                    Some(failure)
                }
            },
        )
        .collect()
}

fn graph_errors(by_id: &[(String, &Map<String, Value>)]) -> Vec<String> {
    let mut errors = Vec::new();
    if !contains_id(by_id, ROOT_ID) {
        errors.push(
            "no component has id \"root\": the surface's root component must be named \"root\", and every other component must be reachable from it."
                .to_string(),
        );
        return errors;
    }
    let mut edges: Vec<(String, Vec<String>)> = Vec::new();
    for (id, component) in by_id {
        let mut references: Vec<String> = Vec::new();
        for (key, value) in *component {
            if key == "id" || key == "component" {
                continue;
            }
            collect_references(value, key, &mut references);
        }
        edges.push((id.clone(), references));
    }
    for (id, references) in &edges {
        for reference in references {
            if !contains_id(by_id, reference) {
                errors.push(format!(
                    "component \"{id}\" references \"{reference}\", which is not in `components`."
                ));
            }
        }
    }
    let mut reached: HashSet<String> = HashSet::new();
    let mut pending: Vec<String> = vec![ROOT_ID.to_string()];
    while let Some(id) = pending.pop() {
        if !reached.insert(id.clone()) {
            continue;
        }
        if let Some((_, references)) = edges
            .iter()
            .find(|(known, _)| known.as_str() == id.as_str())
        {
            for reference in references {
                if contains_id(by_id, reference) {
                    pending.push(reference.clone());
                }
            }
        }
    }
    for (id, _) in by_id {
        if !reached.contains(id) {
            errors.push(format!(
                "component \"{id}\" is unreachable from \"root\"; reference it from a parent's `child`/`children` or drop it."
            ));
        }
    }
    errors
}

/// Collects id references at any depth, so nested holders like `tabs[].child` count.
fn collect_references(node: &Value, key: &str, out: &mut Vec<String>) {
    match node {
        Value::String(value) => {
            if REFERENCE_KEYS.contains(&key) && !out.contains(value) {
                out.push(value.clone());
            }
        }
        Value::Array(list) => {
            for item in list {
                collect_references(item, key, out);
            }
        }
        Value::Object(map) => {
            for (nested_key, value) in map {
                collect_references(value, nested_key, out);
            }
        }
        _ => {}
    }
}

/// Bindings no schema can check: a pointer only means something against the data model, and a
/// template's subtree is scoped to one element of the array it iterates.
fn binding_errors(
    by_id: &[(String, &Map<String, Value>)],
    data_model: &Map<String, Value>,
) -> Vec<String> {
    let mut errors = Vec::new();
    for (component_id, component) in by_id {
        let Some(Value::Object(template)) = component.get("children") else {
            continue;
        };
        let template_id = string_of(template.get("componentId"));
        let path = string_of(template.get("path"));
        let (Some(template_id), Some(path)) = (template_id, path) else {
            continue;
        };
        if !pointer_exists(data_model, path) {
            errors.push(format!(
                "component \"{component_id}\" generates its children from \"{path}\", which the data model does not contain, so the list renders empty. Point `path` at an array the data model actually has."
            ));
        }
        let mut subtree: Vec<String> = Vec::new();
        let mut pending: Vec<String> = vec![template_id.to_string()];
        while let Some(id) = pending.pop() {
            if subtree.contains(&id) || !contains_id(by_id, &id) {
                continue;
            }
            subtree.push(id.clone());
            if let Some((_, node)) = by_id
                .iter()
                .find(|(known, _)| known.as_str() == id.as_str())
            {
                let mut references: Vec<String> = Vec::new();
                for (key, value) in *node {
                    if key == "id" || key == "component" {
                        continue;
                    }
                    collect_references(value, key, &mut references);
                }
                pending.extend(references);
            }
        }
        for id in &subtree {
            let Some((_, node)) = by_id
                .iter()
                .find(|(known, _)| known.as_str() == id.as_str())
            else {
                continue;
            };
            let mut pointers: Vec<String> = Vec::new();
            for (key, value) in *node {
                // `children` is the template declaration, whose own `path` is root-scoped.
                if key == "id" || key == "component" || key == "children" {
                    continue;
                }
                absolute_pointers(value, &mut pointers);
            }
            for pointer in pointers {
                let root_key = pointer
                    .strip_prefix('/')
                    .unwrap_or(&pointer)
                    .split('/')
                    .next()
                    .unwrap_or("");
                if data_model.contains_key(root_key) {
                    continue;
                }
                let relative = pointer.rsplit('/').next().unwrap_or("");
                errors.push(format!(
                    "component \"{id}\" binds \"{pointer}\", but the data model has no top-level \"{root_key}\". It sits inside the template \"{template_id}\", whose scope is one element of \"{path}\": bind relatively (\"{relative}\") or use an absolute pointer the data model really has. As written the binding resolves to nothing and renders blank."
                ));
            }
        }
    }
    errors
}

/// Absolute pointers a value uses: `@path` bindings and `${/…}` interpolations.
fn absolute_pointers(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::String(text) => {
            let mut cursor = 0usize;
            while let Some(relative) = text[cursor..].find("${") {
                let start = cursor + relative + 2;
                let Some(end_relative) = text[start..].find('}') else {
                    break;
                };
                let end = start + end_relative;
                let inner = text[start..end].trim();
                if inner.starts_with('/') && !inner.contains('{') && !inner.contains('}') {
                    if !out.iter().any(|existing| existing == inner) {
                        out.push(inner.to_string());
                    }
                }
                cursor = end + 1;
            }
        }
        Value::Array(list) => {
            for item in list {
                absolute_pointers(item, out);
            }
        }
        Value::Object(map) => {
            if let Some(Value::String(pointer)) = map.get("@path") {
                if pointer.starts_with('/') && !out.iter().any(|existing| existing == pointer) {
                    out.push(pointer.clone());
                }
            }
            for value in map.values() {
                absolute_pointers(value, out);
            }
        }
        _ => {}
    }
}

/// Whether a JSON pointer names an existing value in the data model.
fn pointer_exists(root: &Map<String, Value>, pointer: &str) -> bool {
    let mut steps = pointer.split('/').filter(|step| !step.is_empty());
    let Some(first) = steps.next() else {
        return true;
    };
    let Some(mut current) = root.get(first).filter(|value| !value.is_null()) else {
        return false;
    };
    for step in steps {
        let next = match current {
            Value::Object(map) => map.get(step),
            Value::Array(list) => match step.parse::<usize>() {
                Ok(index) => list.get(index),
                Err(_) => return false,
            },
            _ => return false,
        };
        match next.filter(|value| !value.is_null()) {
            Some(value) => current = value,
            None => return false,
        }
    }
    true
}

fn contains_id(by_id: &[(String, &Map<String, Value>)], id: &str) -> bool {
    by_id.iter().any(|(known, _)| known.as_str() == id)
}

fn capped(errors: Vec<String>) -> Vec<String> {
    if errors.len() <= MAX_REPORTED_ERRORS {
        return errors;
    }
    let omitted = errors.len() - MAX_REPORTED_ERRORS;
    let mut reported: Vec<String> = errors.into_iter().take(MAX_REPORTED_ERRORS).collect();
    reported.push(format!(
        "… {omitted} further problems omitted; fix the ones above and resubmit."
    ));
    reported
}

fn string_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{A2uiCatalog, BASIC_CATALOG_ID};
    use crate::envelope::A2uiEnvelope;
    use serde_json::json;
    use std::path::PathBuf;

    fn catalog() -> A2uiCatalog {
        A2uiCatalog::load_basic().expect("basic catalog")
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

    fn component(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("component object")
    }

    fn examples_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/resources/a2ui/v1_0/examples")
    }

    fn example_files() -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(examples_dir())
            .expect("examples directory")
            .map(|entry| entry.expect("directory entry").path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        files.sort();
        files
    }

    fn messages_of(document: &Value) -> Value {
        document.get("messages").cloned().unwrap_or(Value::Null)
    }

    fn items() -> Value {
        json!([{"emoji": "E", "name": "N", "desc": "D"}])
    }

    fn template_tree(info_path: &str, emoji_value: &str) -> Vec<Map<String, Value>> {
        components(json!([
            {"id": "root", "component": "Column", "children": ["list"]},
            {"id": "list", "component": "List", "children": {"path": "/abilities", "componentId": "row"}},
            {"id": "row", "component": "Row", "children": ["skillEmoji", "skillInfo"]},
            {"id": "skillEmoji", "component": "Text", "text": {"@call": "formatString", "args": {"value": emoji_value}}},
            {"id": "skillInfo", "component": "Text", "text": {"@path": info_path}}
        ]))
    }

    #[test]
    fn every_official_example_passes_the_protocol_schemas() {
        let catalog = catalog();
        let validator = catalog
            .schemas()
            .expect("schemas")
            .messages()
            .expect("wrapper schema");
        let files = example_files();
        assert_eq!(files.len(), 43, "the vendored gallery must stay complete");
        let mut failures = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).expect("read example");
            let document: Value = serde_json::from_str(&text).expect("parse example");
            let wrapper = json!({"messages": messages_of(&document)});
            let errors: Vec<String> = if validator.is_valid(&wrapper) {
                Vec::new()
            } else {
                validator
                    .iter_errors(&wrapper)
                    .map(|error| error.to_string())
                    .collect()
            };
            if !errors.is_empty() {
                failures.push(format!(
                    "{} ({}): {}",
                    file.file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    errors.len(),
                    errors[0]
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn every_official_example_builds_a_renderable_graph() {
        let catalog = catalog();
        let mut failures = Vec::new();
        for file in &example_files() {
            let text = std::fs::read_to_string(file).expect("read example");
            let document: Value = serde_json::from_str(&text).expect("parse example");
            let Some(messages) = document.get("messages").and_then(Value::as_array) else {
                continue;
            };
            let mut surfaces: Vec<(String, Vec<(String, Map<String, Value>)>)> = Vec::new();
            for message in messages {
                let body = message
                    .get("createSurface")
                    .or_else(|| message.get("updateComponents"));
                let Some(Value::Object(body)) = body else {
                    continue;
                };
                let surface_id = body
                    .get("surfaceId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let surface_index = match surfaces.iter().position(|(id, _)| id == &surface_id) {
                    Some(index) => index,
                    None => {
                        surfaces.push((surface_id.clone(), Vec::new()));
                        surfaces.len() - 1
                    }
                };
                if let Some(Value::Array(components)) = body.get("components") {
                    for component in components {
                        let Some(component) = component.as_object() else {
                            continue;
                        };
                        let id = component
                            .get("id")
                            .map(|value| {
                                value
                                    .as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| value.to_string())
                            })
                            .unwrap_or_default();
                        let existing_index = surfaces[surface_index]
                            .1
                            .iter()
                            .position(|(known, _)| known.as_str() == id.as_str());
                        match existing_index {
                            Some(position) => {
                                surfaces[surface_index].1[position].1 = component.clone()
                            }
                            None => surfaces[surface_index].1.push((id, component.clone())),
                        }
                    }
                }
            }
            for (surface_id, components) in surfaces {
                let errors = validate(&rendered_tree(&components), &catalog, 500);
                if !errors.is_empty() {
                    failures.push(format!(
                        "{} [{}]: {}",
                        file.file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        surface_id,
                        errors.join(" | ")
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The components the renderer actually walks. `updateComponents` merges by id, so a later
    /// message can leave an earlier one unreferenced; those leftovers are legal and are not held
    /// to the reachability rule.
    fn rendered_tree(components: &[(String, Map<String, Value>)]) -> Vec<Map<String, Value>> {
        if !components.iter().any(|(id, _)| id == ROOT_ID) {
            return components
                .iter()
                .map(|(_, component)| component.clone())
                .collect();
        }
        let mut reached: Vec<String> = Vec::new();
        let mut pending: Vec<String> = vec![ROOT_ID.to_string()];
        while let Some(id) = pending.pop() {
            if reached.contains(&id) {
                continue;
            }
            reached.push(id.clone());
            let Some((_, component)) = components.iter().find(|(known, _)| known == &id) else {
                continue;
            };
            for (key, value) in component {
                if key == "id" || key == "component" {
                    continue;
                }
                collect_references(value, key, &mut pending);
            }
        }
        components
            .iter()
            .filter(|(id, _)| reached.contains(id))
            .map(|(_, component)| component.clone())
            .collect()
    }

    #[test]
    fn every_official_example_round_trips_through_the_envelope() {
        for file in &example_files() {
            let text = std::fs::read_to_string(file).expect("read example");
            let document: Value = serde_json::from_str(&text).expect("parse example");
            let messages: Vec<Map<String, Value>> = document
                .get("messages")
                .and_then(Value::as_array)
                .expect("messages array")
                .iter()
                .filter_map(Value::as_object)
                .cloned()
                .collect();
            let envelope = A2uiEnvelope::new(messages);
            let json = crate::envelope::utils::to_json(&envelope).expect("serialize");
            let parsed = crate::envelope::utils::extract_envelope(&json).expect("extract");
            assert_eq!(parsed, envelope, "{}", file.display());
        }
    }

    #[test]
    fn an_empty_component_list_is_rejected() {
        let errors = validate(&[], &catalog(), 50);
        assert_eq!(
            errors,
            vec![
                "`components` must be a non-empty array of {id, component, ...props}.".to_string()
            ]
        );
    }

    #[test]
    fn an_unknown_component_is_rejected_with_the_available_names() {
        let errors = validate(
            &components(json!([{"id": "root", "component": "NoSuchComponent"}])),
            &catalog(),
            50,
        );
        assert!(
            errors.iter().any(|error| {
                error.contains("NoSuchComponent")
                    && error.contains("available")
                    && error.contains("TextField")
            }),
            "{errors:?}"
        );
    }

    #[test]
    fn an_invalid_component_property_is_rejected_readably() {
        let catalog = catalog();
        let missing = validate(
            &components(json!([{"id": "root", "component": "Text"}])),
            &catalog,
            50,
        );
        assert!(
            missing
                .iter()
                .any(|error| error.contains("component \"root\"") && error.contains("(Text)")),
            "{missing:?}"
        );
        assert!(
            missing.iter().any(|error| error.contains("text")),
            "{missing:?}"
        );

        let extra = validate(
            &components(json!([{"id": "root", "component": "Text", "text": "Hi", "bogus": 1}])),
            &catalog,
            50,
        );
        assert!(
            extra.iter().any(|error| error.contains("bogus")),
            "{extra:?}"
        );
    }

    #[test]
    fn a_dangling_reference_and_an_orphan_component_are_rejected() {
        let errors = validate(
            &components(json!([
                {"id": "root", "component": "Column", "children": ["missing"]},
                {"id": "orphan", "component": "Text", "text": "x"}
            ])),
            &catalog(),
            50,
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("references \"missing\"")
                    && error.contains("not in `components`")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(
                |error| error.contains("orphan") && error.contains("unreachable from \"root\"")
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn a_tree_without_a_root_component_is_rejected() {
        let errors = validate(
            &components(json!([{"id": "main", "component": "Text", "text": "x"}])),
            &catalog(),
            50,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("no component has id \"root\""),
            "{errors:?}"
        );
    }

    #[test]
    fn duplicate_ids_and_missing_fields_are_rejected() {
        let errors = validate(
            &components(json!([
                {"id": "root", "component": "Column", "children": ["root"]},
                {"component": "Text", "text": "x"},
                {"id": "root", "component": "Text", "text": "x"}
            ])),
            &catalog(),
            50,
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate component id \"root\"")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("missing a non-blank string `id`")),
            "{errors:?}"
        );
    }

    #[test]
    fn exceeding_max_components_is_rejected() {
        let mut list = vec![component(
            json!({"id": "root", "component": "Column", "children": ["c1", "c2", "c3"]}),
        )];
        for index in 1..=3 {
            list.push(component(
                json!({"id": format!("c{index}"), "component": "Text", "text": "x"}),
            ));
        }
        let errors = validate(&list, &catalog(), 2);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("has 4 entries but at most 2 are allowed")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("List template")),
            "{errors:?}"
        );
        assert!(validate(&list, &catalog(), 4).is_empty());
    }

    #[test]
    fn exceeding_max_components_rejects_without_validating_components() {
        let list = components(json!([
            {"id": "root", "component": "Column", "children": ["ghost"]},
            {"id": "c1", "component": "NoSuchComponent"},
            {"id": "c2", "component": "Text", "text": "x"}
        ]));
        let errors = validate(&list, &catalog(), 2);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("has 3 entries but at most 2 are allowed"),
            "{errors:?}"
        );
    }

    #[test]
    fn text_field_requires_a_value_to_bind_to() {
        let catalog = catalog();
        let guide = catalog.guide_text();
        let start = guide.find("### TextField").expect("TextField section");
        let tail = &guide[start + 4..];
        let end = tail
            .find("### ")
            .map(|index| start + 4 + index)
            .unwrap_or(guide.len());
        assert!(
            guide[start..end].contains("`value` (string | binding | call, required)"),
            "{}",
            &guide[start..end]
        );

        let rejected = validate(
            &components(json!([{"id": "root", "component": "TextField", "label": "Email"}])),
            &catalog,
            50,
        );
        assert!(
            rejected.iter().any(|error| error.contains("value")),
            "{rejected:?}"
        );

        let accepted = validate(
            &components(json!([
                {"id": "root", "component": "TextField", "label": "Email", "value": {"@path": "/email"}}
            ])),
            &catalog,
            50,
        );
        assert!(accepted.is_empty(), "{accepted:?}");
    }

    #[test]
    fn a_template_binding_to_an_absent_root_key_is_rejected() {
        let data_model = json!({"abilities": items()});
        let errors = validate_with_data_model(
            &template_tree("/item/desc", "${/item/emoji} ${/item/name}"),
            &catalog(),
            50,
            data_model.as_object(),
        );
        let joined = errors.join("\n");
        assert!(joined.contains("skillInfo"), "{joined}");
        assert!(joined.contains("skillEmoji"), "{joined}");
        assert!(joined.contains("no top-level \"item\""), "{joined}");
        assert!(joined.contains("bind relatively (\"desc\")"), "{joined}");
        assert!(joined.contains("renders blank"), "{joined}");
    }

    #[test]
    fn a_relative_template_binding_is_accepted() {
        let data_model = json!({"abilities": items()});
        let errors = validate_with_data_model(
            &template_tree("desc", "${emoji} ${name}"),
            &catalog(),
            50,
            data_model.as_object(),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn an_absolute_pointer_to_real_root_data_inside_a_template_is_accepted() {
        let data_model = json!({"abilities": items(), "title": "Abilities"});
        let errors = validate_with_data_model(
            &template_tree("/title", "${/title}"),
            &catalog(),
            50,
            data_model.as_object(),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_template_path_the_data_model_does_not_have_is_rejected() {
        let data_model = json!({"other": items()});
        let errors = validate_with_data_model(
            &template_tree("desc", "${emoji}"),
            &catalog(),
            50,
            data_model.as_object(),
        );
        let joined = errors.join("\n");
        assert!(joined.contains("\"/abilities\""), "{joined}");
        assert!(joined.contains("renders empty"), "{joined}");
    }

    #[test]
    fn bindings_are_not_checked_without_a_data_model() {
        let errors = validate(
            &template_tree("/item/desc", "${/item/emoji}"),
            &catalog(),
            50,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn mixed_surface_stamps_only_the_components_owned_by_another_catalog() {
        let custom = r#"{"catalogId":"teamer:a2ui/teapot","protocolVersion":"1.0","instructions":"Use Badge for status.","components":{"Badge":{"type":"object","properties":{"component":{"const":"Badge"},"text":{"$ref":"common_types.json#/$defs/DynamicString"}},"required":["component","text"]}}}"#;
        let catalog = A2uiCatalog::from_json(custom, None).expect("custom catalog");
        let tree = components(json!([
            {"id": "root", "component": "Column", "catalogId": BASIC_CATALOG_ID, "children": ["t", "b"]},
            {"id": "t", "component": "Text", "catalogId": BASIC_CATALOG_ID, "text": "Hi"},
            {"id": "b", "component": "Badge", "text": {"@call": "formatString", "args": {"value": "Status: ${/status}"}}}
        ]));
        let envelope = A2uiEnvelope::create_surface("s-1", catalog.catalog_id(), &tree, None);
        let json = crate::envelope::utils::to_json(&envelope).expect("serialize");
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
        assert_eq!(catalog.catalog_id_of("Badge"), Some("teamer:a2ui/teapot"));
        assert_eq!(catalog.catalog_id_of("Text"), Some(BASIC_CATALOG_ID));
    }
}
