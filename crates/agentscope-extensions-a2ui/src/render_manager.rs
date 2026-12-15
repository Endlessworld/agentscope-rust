//! The A2UI render sub-agent (Java `A2uiRenderManager`): a dedicated, throwaway `ReActAgent` per
//! call that owns the UI component DSL and submits trees through the internal `a2ui_present` tool.
//!
//! The child gets its own bare `Toolkit` — the hosting agent's A2UI middleware is never attached
//! to it, which is what keeps the capability from recursing. The accepted envelope is captured
//! through a shared sink and returned as the call's result; the child's reply text is never
//! parsed.

use std::sync::{Arc, Mutex};

use agentscope_core::agent::ReActAgent;
use agentscope_core::message::Msg;
use agentscope_core::model::Model;
use agentscope_core::tool::Toolkit;

use crate::catalog::A2uiCatalog;
use crate::config::A2uiConfig;
use crate::error::A2uiError;
use crate::render::{A2uiRenderer, RenderedEnvelope};
use crate::state::{A2uiRunState, RunScope};
use crate::tool::catalog::A2uiCatalogTool;
use crate::tool::present::{A2uiPresentTool, EnvelopeSink, RejectionSink};

/// Default SYSTEM prompt of the render sub-agent (Java `DEFAULT_RENDER_PROMPT`). Exposed publicly
/// so callers can extend it via [`A2uiConfig::builder`]`::render_prompt`.
pub const DEFAULT_RENDER_PROMPT: &str = "You are a dedicated A2UI interface generator. You receive a natural-language description of the UI the user should see, and you deliver it as a structured A2UI surface.\n\nWorkflow (strict):\n1. Design the smallest UI that fulfills the request and submit it by calling `a2ui_present` with a flat `components` array of {id, component, ...props} objects — properties beside `component`, children referenced by id, exactly one entry with id \"root\" — plus a `dataModel` for values the components bind to.\n2. If `a2ui_present` reports validation errors, correct the tree and resubmit.\n3. After a successful submission, stop and reply with exactly: done\n\nRules:\n- The only accepted channel for UI is the `a2ui_present` tool — never write A2UI JSON in reply text.\n- Use only the components and props listed in the component catalog.\n- Put all content (headings, texts, options, data) into the component properties or the data model; nobody sees this conversation.\n- Prefer read-only components for information and form components only to collect input; use Row/Column composition as the catalog describes.";

/// Runs the render sub-agent for one intent.
pub struct A2uiRenderManager {
    config: A2uiConfig,
    catalog: Arc<A2uiCatalog>,
    renderer: Arc<A2uiRenderer>,
    model: Arc<dyn Model>,
    render_prompt: String,
}

impl A2uiRenderManager {
    /// Builds a manager bound to one render model; `render_prompt` is composed once from the base
    /// prompt, the catalog block, the component budget and the user preference.
    pub fn new(
        config: A2uiConfig,
        catalog: Arc<A2uiCatalog>,
        renderer: Arc<A2uiRenderer>,
        model: Arc<dyn Model>,
    ) -> Self {
        let render_prompt = format!(
            "{}{}{}",
            catalog_block(config.render_prompt(), &catalog, &config),
            budget_block(config.max_components()),
            config.preference_block()
        );
        Self {
            config,
            catalog,
            renderer,
            model,
            render_prompt,
        }
    }

    /// The effective SYSTEM prompt of the render sub-agent (base prompt + catalog + budget +
    /// preference).
    pub fn render_prompt(&self) -> &str {
        &self.render_prompt
    }

    /// Runs the render sub-agent for one intent.
    ///
    /// Returns the envelope JSON the child submitted; fails with [`A2uiError::Validation`] when the
    /// child ended without an accepted submission or timed out.
    pub async fn generate(
        &self,
        scope: &RunScope,
        run: Arc<A2uiRunState>,
        description: &str,
        context: Option<&str>,
    ) -> Result<RenderedEnvelope, A2uiError> {
        let submitted: EnvelopeSink = Arc::new(Mutex::new(None));
        let rejection: RejectionSink = Arc::new(Mutex::new(None));
        let toolkit = Toolkit::new();
        if !self.config.catalog_in_prompt() {
            toolkit.register_tool(Arc::new(A2uiCatalogTool::new(Arc::clone(&self.catalog))));
        }
        toolkit.register_tool(Arc::new(A2uiPresentTool::new(
            Arc::clone(&self.renderer),
            scope.clone(),
            run,
            Arc::clone(&submitted),
            Arc::clone(&rejection),
        )));
        let max_iters = self.config.render_max_iters().clamp(1, i32::MAX as usize) as i32;
        let agent = ReActAgent::builder()
            .name("a2ui_render_agent")
            .description("Dedicated A2UI interface generator")
            .sys_prompt(self.render_prompt.clone())
            .model(Arc::clone(&self.model))
            .toolkit(toolkit)
            .max_iters(max_iters)
            .todo_tool(false)
            .build()
            .map_err(|error| {
                A2uiError::Render(format!("failed to build the A2UI render agent: {error}"))
            })?;
        let user_msg = Msg::user(user_prompt(description, context));
        let timeout = self.config.render_timeout();
        match tokio::time::timeout(timeout, agent.call(vec![user_msg])).await {
            Ok(Ok(reply)) => {
                if let Some(rendered) = take_submitted(&submitted) {
                    return Ok(rendered);
                }
                let last_words = clip_reply(&reply.text_content());
                let mut message = String::from(
                    "the A2UI render agent ended without an accepted component submission",
                );
                if !last_words.trim().is_empty() {
                    message.push_str("; its last reply was: ");
                    message.push_str(&last_words);
                }
                Err(A2uiError::Validation(message))
            }
            Ok(Err(error)) => {
                if let Some(rendered) = take_submitted(&submitted) {
                    return Ok(rendered);
                }
                Err(A2uiError::Render(format!(
                    "the A2UI render agent failed: {error}"
                )))
            }
            Err(_) => {
                if let Some(rendered) = take_submitted(&submitted) {
                    return Ok(rendered);
                }
                let mut message = format!(
                    "A2UI render timed out after {timeout:?} without an accepted component submission"
                );
                if let Some(last) = rejection
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                {
                    message.push_str("; last rejection: ");
                    message.push_str(&last);
                }
                message.push_str(". Shrink the UI or raise maxComponents.");
                Err(A2uiError::Validation(message))
            }
        }
    }
}

/// Returns the accepted submission the child captured, if any.
fn take_submitted(submitted: &EnvelopeSink) -> Option<RenderedEnvelope> {
    submitted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The render sub-agent's base SYSTEM prompt plus the catalog block it needs to submit.
fn catalog_block(
    render_prompt: Option<&str>,
    catalog: &A2uiCatalog,
    config: &A2uiConfig,
) -> String {
    let base = render_prompt.unwrap_or(DEFAULT_RENDER_PROMPT);
    if config.catalog_in_prompt() {
        format!("{base}\n{}", catalog.guide_text())
    } else {
        format!(
            "{base}\n\nComponent catalog: call `a2ui_catalog` once, before your first `a2ui_present` submission, to load it.\n"
        )
    }
}

/// The surface component ceiling, appended even to a host-overridden render prompt.
fn budget_block(max_components: usize) -> String {
    format!(
        "\n\nComponent budget: a surface accepts at most {max_components} components. Plan before submitting — repeated detail belongs in one List template (`children: {{\"path\": \"/items\", \"componentId\": \"tpl\"}}`), not one component per item. If the request cannot fit, render the most important sections and state how many entries were omitted. Never resubmit the same oversized tree.\n"
    )
}

fn user_prompt(description: &str, context: Option<&str>) -> String {
    let mut text = format!("Build the A2UI for this request:\n{description}");
    if let Some(context) = context.filter(|context| !context.trim().is_empty()) {
        text.push_str("\n\nSupporting context:\n");
        text.push_str(context);
    }
    text
}

fn clip_reply(text: &str) -> String {
    if text.chars().count() > 300 {
        format!("{}...", text.chars().take(300).collect::<String>())
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::MESSAGE_TYPE_CREATE_SURFACE;
    use crate::extension::A2uiExtension;
    use crate::render::ModelResolver;
    use crate::test_support::{ScriptedModel, StallingModel};
    use agentscope_core::message::{ContentBlock, ToolUseBlock};
    use agentscope_core::model::{ChatResponse, GenerateOptions, ToolSchema};
    use futures::stream::BoxStream;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Submits a valid tree on its first call, then stalls (or fails) on the next one.
    struct SubmitThen {
        stall: bool,
        calls: AtomicUsize,
    }

    impl Model for SubmitThen {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, agentscope_core::Result<ChatResponse>> {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let stall = self.stall;
            Box::pin(futures::stream::once(async move {
                if first {
                    let input = json!({
                        "components": [{"id": "root", "component": "Text", "text": "Submitted before failing"}]
                    });
                    let input = input.as_object().cloned().unwrap_or_default();
                    return Ok(ChatResponse::builder()
                        .content(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                            "p1",
                            "a2ui_present",
                            input,
                        ))])
                        .build());
                }
                if stall {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                } else {
                    return Err(agentscope_core::Error::Model(
                        "model failed after submission".to_string(),
                    ));
                }
                Err(agentscope_core::Error::Model(
                    "model stalled after submission".to_string(),
                ))
            }))
        }

        fn model_name(&self) -> &str {
            "submit-then"
        }
    }

    fn manager_with(config: A2uiConfig, model: Arc<dyn Model>) -> A2uiRenderManager {
        let extension = A2uiExtension::new(config).expect("extension");
        let renderer = extension.renderer();
        A2uiRenderManager::new(
            renderer.config().clone(),
            Arc::clone(renderer.catalog()),
            Arc::clone(&renderer),
            model,
        )
    }

    #[tokio::test]
    async fn the_render_manager_returns_the_envelope_submitted_by_the_child() {
        let model = Arc::new(ScriptedModel::named(
            "render-model",
            vec![
                ScriptedModel::tool_call(
                    "p1",
                    "a2ui_present",
                    json!({
                        "components": [{"id": "root", "component": "Text", "text": "Hello"}],
                        "dataModel": {"greeting": "Hello"}
                    }),
                ),
                ScriptedModel::text("done"),
            ],
        ));
        let manager = manager_with(A2uiConfig::defaults(), Arc::clone(&model) as Arc<dyn Model>);
        let scope = RunScope::new(None, Some("sess-render".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let rendered = manager
            .generate(
                &scope,
                Arc::clone(&run),
                "show hello",
                Some("greeting is Hello"),
            )
            .await
            .expect("rendered");
        assert_eq!(
            rendered.envelope().message_type(),
            Some(MESSAGE_TYPE_CREATE_SURFACE)
        );
        assert_eq!(rendered.envelope().components().len(), 1);
        assert_eq!(
            rendered.envelope().components()[0].get("text"),
            Some(&json!("Hello"))
        );
        let surface_id = run.surface_id().expect("surface id recorded");
        assert_eq!(rendered.envelope().surface_id(), Some(surface_id.as_str()));
        assert!(rendered
            .summary()
            .starts_with("Displayed a new A2UI surface s-"));

        assert!(manager.render_prompt().starts_with(DEFAULT_RENDER_PROMPT));
        assert!(manager.render_prompt().contains("# A2UI Component Catalog"));
        assert!(manager
            .render_prompt()
            .contains("Component budget: a surface accepts at most 50 components"));
        assert!(manager
            .render_prompt()
            .contains("Never resubmit the same oversized tree."));

        let seen = model.seen();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].iter().any(|message| message
            .text_content()
            .contains("Build the A2UI for this request:\nshow hello")));
        assert!(seen[0].iter().any(|message| message
            .text_content()
            .contains("Supporting context:\ngreeting is Hello")));
        // The child toolkit carries only the internal submit tool (no todo_write, and no
        // a2ui_catalog while the guide is in the prompt).
        assert_eq!(model.seen_tools()[0], vec!["a2ui_present".to_string()]);
    }

    #[tokio::test]
    async fn the_render_agent_self_corrects_after_an_invalid_first_submission() {
        let model = Arc::new(ScriptedModel::new(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({
                    "components": [
                        {"id": "root", "component": "Column", "children": ["ghost"]}
                    ]
                }),
            ),
            ScriptedModel::tool_call(
                "p2",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text", "text": "Fixed"}]}),
            ),
            ScriptedModel::text("done"),
        ]));
        let manager = manager_with(A2uiConfig::defaults(), Arc::clone(&model) as Arc<dyn Model>);
        let scope = RunScope::new(None, Some("sess-retry".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let rendered = manager
            .generate(&scope, Arc::clone(&run), "show fixed", None)
            .await
            .expect("self-corrected render");
        assert_eq!(
            rendered.envelope().components()[0].get("text"),
            Some(&json!("Fixed"))
        );

        let seen = model.seen();
        assert_eq!(seen.len(), 3);
        let rejection = seen[1]
            .iter()
            .flat_map(|message| message.content().iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result.text_content()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rejection.contains("Invalid A2UI"), "{rejection}");
        assert!(
            rejection.contains("ghost"),
            "the rejection names the dangling reference: {rejection}"
        );
    }

    #[tokio::test]
    async fn the_render_manager_fails_when_the_iteration_budget_is_exhausted() {
        let config = A2uiConfig::builder().render_max_iters(1).build();
        let model = Arc::new(ScriptedModel::new(vec![
            ScriptedModel::tool_call(
                "p1",
                "a2ui_present",
                json!({"components": [{"id": "root", "component": "Text"}]}),
            ),
            ScriptedModel::text("still nothing"),
        ]));
        let manager = manager_with(config, Arc::clone(&model) as Arc<dyn Model>);
        let scope = RunScope::new(None, Some("sess-iters".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let error = manager
            .generate(&scope, run, "give up", None)
            .await
            .expect_err("no accepted submission");
        match error {
            A2uiError::Validation(message) => {
                assert!(
                    message.contains("ended without an accepted component submission"),
                    "{message}"
                );
                assert!(message.contains("still nothing"), "{message}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_render_manager_times_out_a_stalled_child() {
        let config = A2uiConfig::builder()
            .render_timeout(Duration::from_millis(30))
            .build();
        let extension = A2uiExtension::new(config.clone()).expect("extension");
        let renderer = extension.renderer();
        let manager = A2uiRenderManager::new(
            config,
            Arc::clone(renderer.catalog()),
            Arc::clone(&renderer),
            Arc::new(StallingModel {
                delay: Duration::from_secs(5),
            }),
        );
        let scope = RunScope::new(None, Some("sess-timeout".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let error = manager
            .generate(&scope, run, "stall", None)
            .await
            .expect_err("timeout");
        match error {
            A2uiError::Validation(message) => {
                assert!(message.contains("A2UI render timed out after"), "{message}");
                assert!(
                    message.contains("Shrink the UI or raise maxComponents."),
                    "{message}"
                );
            }
            other => panic!("expected a timeout validation error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_render_manager_returns_a_submission_made_before_the_child_stalled() {
        let config = A2uiConfig::builder()
            .render_timeout(Duration::from_millis(500))
            .build();
        let manager = manager_with(
            config,
            Arc::new(SubmitThen {
                stall: true,
                calls: AtomicUsize::new(0),
            }),
        );
        let scope = RunScope::new(None, Some("sess-submit-stall".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let rendered = manager
            .generate(&scope, Arc::clone(&run), "show it then stall", None)
            .await
            .expect("the accepted submission survives a timeout");
        assert_eq!(
            rendered.envelope().components()[0].get("text"),
            Some(&json!("Submitted before failing"))
        );
    }

    #[tokio::test]
    async fn the_render_manager_returns_a_submission_made_before_the_child_failed() {
        let manager = manager_with(
            A2uiConfig::defaults(),
            Arc::new(SubmitThen {
                stall: false,
                calls: AtomicUsize::new(0),
            }),
        );
        let scope = RunScope::new(None, Some("sess-submit-error".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let rendered = manager
            .generate(&scope, Arc::clone(&run), "show it then fail", None)
            .await
            .expect("the accepted submission survives a model error");
        assert_eq!(
            rendered.envelope().components()[0].get("text"),
            Some(&json!("Submitted before failing"))
        );
    }

    #[tokio::test]
    async fn the_render_model_is_resolved_from_the_configured_model_id() {
        let ui_model: Arc<dyn Model> = Arc::new(ScriptedModel::named(
            "ui-model",
            vec![
                ScriptedModel::tool_call(
                    "p1",
                    "a2ui_present",
                    json!({
                        "components": [{"id": "root", "component": "Text", "text": "From UI model"}]
                    }),
                ),
                ScriptedModel::text("done"),
            ],
        ));
        let resolved_source = Arc::clone(&ui_model);
        let resolver: ModelResolver = Arc::new(move |model_id: &str| {
            if model_id == "ui-model" {
                Some(Arc::clone(&resolved_source))
            } else {
                None
            }
        });
        let extension = A2uiExtension::new(A2uiConfig::defaults())
            .expect("extension")
            .with_render_model_id("ui-model")
            .with_model_resolver(resolver);
        let renderer = extension.renderer();
        assert_eq!(
            renderer
                .resolve_render_model()
                .expect("resolved")
                .model_name(),
            "ui-model"
        );
        let scope = RunScope::new(None, Some("sess-model".to_string()));
        let run = Arc::new(A2uiRunState::new());
        let rendered = Arc::clone(&renderer)
            .render_from_intent(&scope, &run, "show it", None, false)
            .await
            .expect("rendered through the resolved model");
        assert_eq!(
            rendered.envelope().components()[0].get("text"),
            Some(&json!("From UI model"))
        );

        // An explicit render model wins over the id.
        let explicit_extension = A2uiExtension::new(A2uiConfig::defaults())
            .expect("extension")
            .with_render_model(Arc::new(ScriptedModel::named("explicit-model", vec![])))
            .with_render_model_id("ui-model");
        assert_eq!(
            explicit_extension
                .renderer()
                .resolve_render_model()
                .expect("explicit")
                .model_name(),
            "explicit-model"
        );

        // An unknown id or no configuration at all fails with a clear error.
        let unknown = A2uiExtension::new(A2uiConfig::defaults())
            .expect("extension")
            .with_render_model_id("missing")
            .renderer();
        let error = unknown
            .resolve_render_model()
            .map(|_| ())
            .expect_err("unknown id");
        assert!(
            error.to_string().contains("could not be resolved"),
            "{error}"
        );
        let none = A2uiExtension::new(A2uiConfig::defaults())
            .expect("extension")
            .renderer();
        assert!(none.resolve_render_model().is_err());
    }
}
