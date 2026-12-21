//! A tool defined only by its schema (executed outside the framework).
use async_trait::async_trait;

use crate::error::{Error, Result};
use crate::message::{JsonMap, ToolResultBlock};
use crate::model::ToolSchema;

use super::tool::Tool;

/// A tool defined only by its schema. Invocation is not supported (external).
#[derive(Debug, Clone)]
pub struct SchemaOnlyTool {
    schema: ToolSchema,
}

impl SchemaOnlyTool {
    /// Creates a new schema-only tool from the given schema.
    pub fn new(schema: ToolSchema) -> Self {
        Self { schema }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defer_loading_follows_the_schema() {
        // Unspecified schema → eagerly loaded.
        let eager = SchemaOnlyTool::new(ToolSchema::new("t", "d"));
        assert!(!Tool::defer_loading(&eager));
        assert_eq!(eager.schema().defer_loading, None);

        // Explicitly deferred schema → reported and preserved by `schema()`.
        let deferred = SchemaOnlyTool::new(ToolSchema::new("t", "d").defer_loading(Some(true)));
        assert!(Tool::defer_loading(&deferred));
        assert_eq!(deferred.schema().defer_loading, Some(true));

        // Explicit `false` (Java's `Boolean.FALSE`) also stays false.
        let explicit_false =
            SchemaOnlyTool::new(ToolSchema::new("t", "d").defer_loading(Some(false)));
        assert!(!Tool::defer_loading(&explicit_false));
    }

    #[test]
    fn schema_only_tool_preserves_parameter_key_order() {
        fn keys(value: &serde_json::Value) -> Vec<&str> {
            value
                .as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect()
        }

        // Non-alphabetical order: a copy through an unordered map would sort or shuffle it.
        let mut properties = serde_json::Map::new();
        properties.insert("zeta".to_string(), serde_json::json!({"type": "string"}));
        properties.insert("alpha".to_string(), serde_json::json!({"type": "integer"}));
        properties.insert("middle".to_string(), serde_json::json!({"type": "boolean"}));
        let mut parameters = serde_json::Map::new();
        parameters.insert("type".to_string(), serde_json::json!("object"));
        parameters.insert(
            "properties".to_string(),
            serde_json::Value::Object(properties),
        );
        let tool = SchemaOnlyTool::new(ToolSchema::new("t", "d").parameters(parameters));

        let rendered = Tool::parameters_schema(&tool);
        assert_eq!(keys(&rendered), vec!["type", "properties"]);
        assert_eq!(
            keys(&rendered["properties"]),
            vec!["zeta", "alpha", "middle"]
        );

        // The full schema snapshot copies the same order.
        let snapshot = serde_json::to_value(Tool::schema(&tool)).unwrap();
        assert_eq!(keys(&snapshot["parameters"]), vec!["type", "properties"]);
        assert_eq!(
            keys(&snapshot["parameters"]["properties"]),
            vec!["zeta", "alpha", "middle"]
        );
    }
}

#[async_trait]
impl Tool for SchemaOnlyTool {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn description(&self) -> &str {
        &self.schema.description
    }
    fn is_external(&self) -> bool {
        true
    }
    /// Mirrors Java `SchemaOnlyTool.getDeferLoading()`: the flag travels with the
    /// schema the tool was built from.
    fn defer_loading(&self) -> bool {
        self.schema.defer_loading.unwrap_or(false)
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::to_value(&self.schema.parameters)
            .unwrap_or(serde_json::Value::Object(Default::default()))
    }
    async fn call(
        &self,
        _args: JsonMap,
        _ctx: super::tool::ToolExecutionContext,
    ) -> Result<ToolResultBlock> {
        Err(Error::Tool(format!(
            "Tool '{}' is external and cannot be executed by the framework",
            self.name()
        )))
    }
}
