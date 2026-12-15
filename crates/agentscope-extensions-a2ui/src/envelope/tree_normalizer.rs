//! Normalizes a component tree in any shape a model submits into the flat A2UI v1.0 component
//! list: properties inline beside `component`, children referenced by id, and one entry whose id
//! is `root`.
//!
//! Supported shapes (mirroring Java `A2uiTreeNormalizer`):
//!
//! * flat — the list the catalog guide describes;
//! * nested — `children`/`child` holding component objects, at any depth (including inside props
//!   such as `Tabs.tabs[].child`), or a `root`/`content` wrapper;
//! * legacy — properties grouped under a `props` key, which are lifted inline;
//! * JSON-encoded — any of the above handed over as a string.
//!
//! Any map bearing a `component` key is treated as a component node: it is lifted into the flat
//! list in document order and replaced by its id wherever it sat. Maps without `component` (data
//! bindings, `ChildList` templates) pass through untouched.

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::ROOT_ID;

/// Returns the flat component list, or `None` when the input is not a component tree.
pub fn normalize(raw: &Value) -> Option<Vec<Map<String, Value>>> {
    let mut nodes: Vec<Map<String, Value>> = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    for root in roots(raw) {
        emit(&root, &mut nodes, &mut used_ids);
    }
    if nodes.is_empty() {
        return None;
    }
    promote_root(&mut nodes);
    Some(nodes)
}

/// The submission's top-level component nodes, whichever wrapper shape they arrived in.
fn roots(raw: &Value) -> Vec<Map<String, Value>> {
    match raw {
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.starts_with('[') && !trimmed.starts_with('{') {
                return Vec::new();
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(parsed) => roots(&parsed),
                Err(_) => Vec::new(),
            }
        }
        Value::Array(list) => list
            .iter()
            .filter_map(|node| {
                node.as_object()
                    .filter(|map| is_component_node(map))
                    .cloned()
            })
            .collect(),
        Value::Object(map) => {
            if let Some(components) = map.get("components") {
                return roots(components);
            }
            let mut root = match map.get("root") {
                Some(value) => Some(value),
                None => map.get("content"),
            };
            if let Some(Value::Object(content)) = root {
                if let Some(nested) = content.get("root") {
                    root = Some(nested);
                }
            }
            if let Some(value) = root {
                if !value.is_null() {
                    return roots(value);
                }
            }
            if is_component_node(map) {
                vec![map.clone()]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

fn is_component_node(map: &Map<String, Value>) -> bool {
    map.get("component")
        .map(|value| !value.is_null())
        .unwrap_or(false)
}

/// Appends one node before its inline descendants, so the list stays in document order.
fn emit(
    node: &Map<String, Value>,
    out: &mut Vec<Map<String, Value>>,
    used_ids: &mut HashSet<String>,
) -> String {
    let id = declared_id(node).unwrap_or_else(|| generate_id(used_ids));
    used_ids.insert(id.clone());

    let index = out.len();
    out.push(Map::new());

    let mut component = Map::new();
    component.insert("id".to_string(), Value::String(id.clone()));
    component.insert(
        "component".to_string(),
        node.get("component").cloned().unwrap_or(Value::Null),
    );
    if let Some(Value::Object(props)) = node.get("props") {
        for (key, value) in props {
            let lifted = lift(value, out, used_ids);
            component.insert(key.clone(), lifted);
        }
    }
    for (key, value) in node {
        if key == "id" || key == "component" || key == "props" {
            continue;
        }
        let lifted = lift(value, out, used_ids);
        component.insert(key.clone(), lifted);
    }
    out[index] = component;
    id
}

/// Replaces inline component nodes with their ids, leaving every other value alone.
fn lift(value: &Value, out: &mut Vec<Map<String, Value>>, used_ids: &mut HashSet<String>) -> Value {
    match value {
        Value::Object(map) if is_component_node(map) => Value::String(emit(map, out, used_ids)),
        Value::Object(map) => {
            let mut copy = Map::new();
            for (key, nested) in map {
                copy.insert(key.clone(), lift(nested, out, used_ids));
            }
            Value::Object(copy)
        }
        Value::Array(list) => {
            Value::Array(list.iter().map(|item| lift(item, out, used_ids)).collect())
        }
        other => other.clone(),
    }
}

fn declared_id(node: &Map<String, Value>) -> Option<String> {
    node.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
}

fn generate_id(used_ids: &HashSet<String>) -> String {
    let mut index = 1usize;
    loop {
        let candidate = format!("c{index}");
        if !used_ids.contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

/// The v1.0 renderer resolves the tree from the component whose id is `root`. When the submission
/// named its root something else, rename it and rewrite the references to it; when it already has
/// a `root`, leave every id alone so no duplicate is introduced.
fn promote_root(nodes: &mut [Map<String, Value>]) {
    if nodes
        .iter()
        .any(|node| node.get("id").and_then(Value::as_str) == Some(ROOT_ID))
    {
        return;
    }
    let Some(first) = nodes.first_mut() else {
        return;
    };
    let previous_id = first.get("id").cloned();
    first.insert("id".to_string(), Value::String(ROOT_ID.to_string()));
    let Some(Value::String(old_id)) = previous_id else {
        return;
    };
    if old_id.trim().is_empty() {
        return;
    }
    for node in nodes {
        for value in node.values_mut() {
            rename_reference(value, &old_id);
        }
    }
}

fn rename_reference(value: &mut Value, old_id: &str) {
    match value {
        Value::String(text) if text == old_id => *text = ROOT_ID.to_string(),
        Value::Array(list) => {
            for item in list {
                rename_reference(item, old_id);
            }
        }
        Value::Object(map) => {
            for nested in map.values_mut() {
                rename_reference(nested, old_id);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ids(nodes: &[Map<String, Value>]) -> Vec<String> {
        nodes
            .iter()
            .map(|node| value_string(node.get("id")))
            .collect()
    }

    fn names(nodes: &[Map<String, Value>]) -> Vec<String> {
        nodes
            .iter()
            .map(|node| value_string(node.get("component")))
            .collect()
    }

    fn value_string(value: Option<&Value>) -> String {
        value
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("{:?}", value))
    }

    #[test]
    fn nested_tree_submission_is_flattened_into_the_envelope_shape() {
        let raw = json!({
            "root": {
                "id": "col1",
                "component": "Column",
                "align": "stretch",
                "children": [
                    {"component": "Text", "props": {"text": "## Hi"}},
                    {"component": "Text", "text": "body"}
                ]
            }
        });

        let components = normalize(&raw).expect("normalized");

        assert_eq!(ids(&components), vec!["root", "c1", "c2"]);
        assert_eq!(names(&components), vec!["Column", "Text", "Text"]);
        assert_eq!(components[0].get("children"), Some(&json!(["c1", "c2"])));
        assert_eq!(components[0].get("align"), Some(&json!("stretch")));
        assert_eq!(components[1].get("text"), Some(&json!("## Hi")));
        assert_eq!(components[2].get("text"), Some(&json!("body")));
        for component in &components {
            assert!(!component.contains_key("props"), "properties sit inline");
        }
    }

    #[test]
    fn flat_submission_keeps_properties_inline_and_promotes_the_root() {
        let raw = json!([{"id": "h1", "component": "Text", "text": "## Hi"}]);

        let components = normalize(&raw).expect("normalized");

        assert_eq!(ids(&components), vec!["root"]);
        assert_eq!(components[0].get("text"), Some(&json!("## Hi")));
        assert!(!components[0].contains_key("props"));
    }

    #[test]
    fn stringified_tree_submission_is_parsed_before_validation() {
        let raw = json!("[{\"component\":\"Text\",\"props\":{\"text\":\"Hi\"}}]");

        let components = normalize(&raw).expect("normalized");

        assert_eq!(ids(&components), vec!["root"]);
        assert_eq!(names(&components), vec!["Text"]);
        assert_eq!(components[0].get("text"), Some(&json!("Hi")));
    }

    #[test]
    fn components_wrapper_and_content_wrapper_are_unwrapped() {
        let wrapped = json!({
            "components": [{"component": "Text", "text": "Hi"}]
        });
        assert_eq!(
            names(&normalize(&wrapped).expect("normalized")),
            vec!["Text"]
        );

        let deck = json!({
            "content": {"root": {"component": "Card", "child": {"component": "Text", "text": "x"}}}
        });
        let components = normalize(&deck).expect("normalized");
        // Java assigns c1 to the unnamed Card, c2 to the nested Text, then promotes the Card to root.
        assert_eq!(ids(&components), vec!["root", "c2"]);
        assert_eq!(components[0].get("child"), Some(&json!("c2")));
    }

    #[test]
    fn inline_component_inside_nested_holder_is_lifted_and_referenced() {
        let raw = json!({
            "id": "tabs",
            "component": "Tabs",
            "tabs": [{
                "title": "One",
                "child": {"id": "t1", "component": "Text", "text": "hello"}
            }]
        });
        let components = normalize(&raw).expect("normalized");
        assert_eq!(ids(&components), vec!["root", "t1"]);
        assert_eq!(
            components[0].get("tabs"),
            Some(&json!([{"title": "One", "child": "t1"}]))
        );
    }

    #[test]
    fn promote_root_rewrites_references_to_the_renamed_root() {
        let raw = json!([
            {"id": "main", "component": "Column", "children": ["text"]},
            {"id": "text", "component": "Text", "text": "Hi"},
            {"id": "other", "component": "Text", "text": "main"}
        ]);
        let components = normalize(&raw).expect("normalized");
        assert_eq!(ids(&components), vec!["root", "text", "other"]);
        assert_eq!(components[0].get("children"), Some(&json!(["text"])));
        // Java renames every string equal to the old id, regardless of the key.
        assert_eq!(components[2].get("text"), Some(&json!("root")));
    }

    #[test]
    fn non_component_input_is_rejected() {
        assert!(normalize(&json!(null)).is_none());
        assert!(normalize(&json!({})).is_none());
        assert!(normalize(&json!([])).is_none());
        assert!(normalize(&json!("plain text")).is_none());
        assert!(normalize(&json!({"root": null, "component": null})).is_none());
        assert!(normalize(&json!(42)).is_none());
    }
}
