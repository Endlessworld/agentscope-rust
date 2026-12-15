//! `a2ui_present`: the component-tree submission tool (Java `A2uiTreeRenderTool`), mounted on
//! the render sub-agent's private toolkit and public so hosts and tests can drive a tree render
//! directly.
//!
//! Validation failures come back as error results so the child can self-correct inside its own
//! ReAct loop; an accepted envelope is additionally captured into the shared sink so the outer
//! intent tool returns it without parsing the child's reply text. Unlike Java, the accepted
//! result text is still the fixed prose summary and the envelope travels in the result metadata
//! (KV cache deviation R4=b).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext};
use agentscope_core::Result;

use crate::envelope::tree_normalizer;
use crate::envelope::TOOL_PRESENT;
use crate::error::A2uiError;
use crate::render::{A2uiRenderer, RenderedEnvelope};
use crate::state::{A2uiRunState, RunScope};

use super::A2UI_TOOL_TITLE;

/// Shared sink receiving the accepted envelope of a render sub-agent run.
pub type EnvelopeSink = Arc<Mutex<Option<RenderedEnvelope>>>;
/// Shared sink receiving the prose of the latest rejected submission.
pub type RejectionSink = Arc<Mutex<Option<String>>>;

/// `a2ui_present(components, dataModel)` (Java `A2uiTreeRenderTool`).
pub struct A2uiPresentTool {
    renderer: Arc<A2uiRenderer>,
    scope: RunScope,
    run: Arc<A2uiRunState>,
    submitted: EnvelopeSink,
    rejection: RejectionSink,
}

impl A2uiPresentTool {
    /// Creates the tool bound to the render run identified by `scope` and `run`.
    ///
    /// Rust deviation from Java: the sub-agent's tool context carries no session identity, so
    /// the outer run's scope and run holder are passed in explicitly instead of being read from
    /// the tool call's runtime context. Accepted envelopes land in `submitted`; the prose of the
    /// latest rejected submission lands in `rejection`.
    pub fn new(
        renderer: Arc<A2uiRenderer>,
        scope: RunScope,
        run: Arc<A2uiRunState>,
        submitted: EnvelopeSink,
        rejection: RejectionSink,
    ) -> Self {
        Self {
            renderer,
            scope,
            run,
            submitted,
            rejection,
        }
    }
}

#[async_trait]
impl Tool for A2uiPresentTool {
    fn name(&self) -> &str {
        TOOL_PRESENT
    }

    fn description(&self) -> &str {
        "Submit the A2UI surface as a flat `components` list of {id, component, ...props} objects per the component catalog, plus an optional `dataModel` the components bind to. Children are referenced by id and one entry must have id \"root\". Fix reported validation errors and resubmit until it is accepted; a successful call delivers the UI to the user."
    }

    fn title(&self) -> Option<&str> {
        Some(A2UI_TOOL_TITLE)
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn parameters_schema(&self) -> Value {
        components_schema()
    }

    async fn call(&self, args: JsonMap, _ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let components = args
            .get("components")
            .and_then(tree_normalizer::normalize)
            .unwrap_or_default();
        let data_model = args.get("dataModel").and_then(Value::as_object).cloned();
        match self
            .renderer
            .render_envelope(&self.scope, &self.run, components, data_model)
            .await
        {
            Ok(rendered) => {
                *self
                    .submitted
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(rendered.clone());
                Ok(rendered.tool_result())
            }
            Err(A2uiError::Validation(message)) => {
                let prose = format!("Invalid A2UI: {message}");
                self.record_rejection(&prose);
                Ok(ToolResultBlock::error(prose))
            }
            Err(error) => {
                let prose = format!("A2UI render failed: {error}");
                self.record_rejection(&prose);
                Ok(ToolResultBlock::error(prose))
            }
        }
    }
}

impl A2uiPresentTool {
    fn record_rejection(&self, prose: &str) {
        *self
            .rejection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prose.to_string());
    }
}

/// Parameter schema of `a2ui_present` (Java `A2uiComponentSchema#componentsSchema`).
fn components_schema() -> Value {
    let item = json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "description": "Unique id within this submission; the root component must use id \"root\". Generated when omitted."
            },
            "component": {
                "type": "string",
                "description": "Component name from the catalog."
            },
            "child": {
                "type": "string",
                "description": "Id of the single child component (Card, Button, Modal)."
            },
            "children": {
                "description": "Ids of the child components in order, or a template object generating them from a data-model list.",
                "oneOf": [
                    {"type": "array"},
                    {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "JSON Pointer to the list in the data model."
                            },
                            "componentId": {
                                "type": "string",
                                "description": "Id of the component used as the template."
                            }
                        },
                        "required": ["path", "componentId"]
                    }
                ]
            }
        },
        "required": ["component"]
    });
    json!({
        "type": "object",
        "properties": {
            "components": {
                "type": "array",
                "description": "The surface as a flat list of {id, component, ...props} objects per the component catalog. Properties sit directly beside `component`; children are referenced by id, and one entry must have id \"root\".",
                "items": item
            },
            "dataModel": {
                "type": "object",
                "description": "Optional initial data model the components bind to via {\"@path\": \"/key\"}. Omit it when every value is literal."
            }
        },
        "required": ["components"]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::A2uiConfig;
    use crate::envelope::{MESSAGE_TYPE_CREATE_SURFACE, METADATA_ENVELOPE};
    use crate::extension::A2uiExtension;
    use crate::test_support::{args, tool_context};
    use agentscope_core::message::ToolResultState;

    struct Fixture {
        tool: A2uiPresentTool,
        submitted: EnvelopeSink,
        rejection: RejectionSink,
    }

    fn fixture(session: &str) -> Fixture {
        let extension = A2uiExtension::new(A2uiConfig::defaults()).expect("extension");
        let renderer = extension.renderer();
        let scope = RunScope::new(None, Some(session.to_string()));
        let run = renderer.run_states().begin(&scope.key());
        let submitted: EnvelopeSink = Arc::new(Mutex::new(None));
        let rejection: RejectionSink = Arc::new(Mutex::new(None));
        let tool = A2uiPresentTool::new(
            renderer,
            scope,
            run,
            Arc::clone(&submitted),
            Arc::clone(&rejection),
        );
        Fixture {
            tool,
            submitted,
            rejection,
        }
    }

    #[tokio::test]
    async fn a2ui_present_rejects_an_unknown_component_without_capturing_it() {
        let fixture = fixture("sess-present-bad");
        assert_eq!(fixture.tool.name(), TOOL_PRESENT);
        assert_eq!(fixture.tool.title(), Some(A2UI_TOOL_TITLE));
        let result = fixture
            .tool
            .call(
                args(json!({"components": [{"id": "root", "component": "Nope"}]})),
                tool_context("sess-present-bad", None),
            )
            .await
            .expect("error result");
        assert_eq!(result.final_state(), ToolResultState::Error);
        assert!(
            result.text_content().contains("Nope"),
            "{}",
            result.text_content()
        );
        assert!(fixture
            .submitted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none());
        let rejection = fixture
            .rejection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("rejection recorded");
        assert!(rejection.starts_with("Invalid A2UI: "), "{rejection}");
    }

    #[tokio::test]
    async fn a2ui_present_accepts_a_tree_and_captures_the_envelope() {
        let fixture = fixture("sess-present-ok");
        let result = fixture
            .tool
            .call(
                args(json!({
                    "components": [
                        {"id": "root", "component": "Column", "children": ["t1"]},
                        {"id": "t1", "component": "Text", "text": "Hi"}
                    ],
                    "dataModel": {"greeting": "Hello"}
                })),
                tool_context("sess-present-ok", None),
            )
            .await
            .expect("call");
        assert_eq!(result.final_state(), ToolResultState::Success);
        let text = result.text_content();
        assert!(
            text.starts_with("Displayed a new A2UI surface s-"),
            "{text}"
        );
        assert!(
            !text.contains("createSurface") && !text.contains("\"messages\""),
            "the envelope must stay out of the model-visible text: {text}"
        );
        let metadata_envelope = result
            .metadata
            .get(METADATA_ENVELOPE)
            .expect("envelope in metadata");
        let envelope = crate::envelope::utils::extract_envelope(&metadata_envelope.to_string())
            .expect("valid envelope");
        assert_eq!(envelope.message_type(), Some(MESSAGE_TYPE_CREATE_SURFACE));
        assert_eq!(envelope.components().len(), 2);
        let captured = fixture
            .submitted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("accepted envelope captured");
        assert_eq!(
            captured.envelope().message_type(),
            Some(MESSAGE_TYPE_CREATE_SURFACE)
        );
        assert_eq!(captured.envelope().components().len(), 2);
        assert!(fixture
            .rejection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none());
    }
}
