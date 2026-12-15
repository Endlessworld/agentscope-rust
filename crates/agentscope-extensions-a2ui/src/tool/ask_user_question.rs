//! `ask_user_question`: the HITL ask tool (Java `AskUserQuestionTool`), plain and A2UI form
//! modes.
//!
//! Plain mode suspends the tool call with the canonical `{"questions":[...]}` JSON so any
//! frontend can render a native question card. The A2UI form flavour (`mode="a2ui"` or the
//! config default `ask_user_question_a2ui(true)`) compiles the same declarative form spec into an
//! official v1.0 component tree and suspends with the resulting envelope JSON.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext, ToolSuspendException};
use agentscope_core::Result;

use crate::envelope::TOOL_ASK_USER_QUESTION;
use crate::error::A2uiError;
use crate::render::A2uiRenderer;
use crate::state::RunScope;

use super::A2UI_TOOL_TITLE;

const QUESTION_TYPES: [&str; 7] = [
    "text",
    "textarea",
    "select",
    "multi_select",
    "radio",
    "checkbox",
    "confirm",
];
const OPTION_TYPES: [&str; 3] = ["select", "multi_select", "radio"];
const MODE_A2UI: &str = "a2ui";
const MODE_PLAIN: &str = "plain";
/// Data-model path holding the id → answer map the submit action sends back.
const ANSWERS_PATH: &str = "/answers";

const DESCRIPTION_BASE: &str = "Ask the user one or more structured questions and wait for the answer. Use this instead of plain-text follow-up questions whenever input collection benefits from widgets. Declare each question (answer key, label, widget type, choices, required) and frame the form with an optional title, description and submit label; the UI is compiled from that spec, you never name components. The tool suspends until the user submits; the returned value is a JSON object mapping question id to answer (multi_select gives an array, checkbox a boolean).";

/// `ask_user_question`: plain suspension and (with a renderer) A2UI form compilation.
pub struct AskUserQuestionTool {
    renderer: Option<Arc<A2uiRenderer>>,
    enable_a2ui: bool,
    description: String,
}

impl AskUserQuestionTool {
    /// Creates the tool.
    ///
    /// `renderer` enables the A2UI form flavour; it is required when `enable_a2ui` is `true`
    /// (a wiring bug, mirroring Java `IllegalArgumentException`) and ignored when `false`.
    /// `enable_a2ui` selects the default mode of a call without `mode`.
    ///
    /// # Panics
    ///
    /// Panics when `enable_a2ui` is `true` and `renderer` is `None`.
    pub fn new(renderer: Option<Arc<A2uiRenderer>>, enable_a2ui: bool) -> Self {
        assert!(
            !enable_a2ui || renderer.is_some(),
            "renderer is required when enable_a2ui is true"
        );
        let description = if renderer.is_some() {
            format!(
                "{DESCRIPTION_BASE} Set `mode` to \"a2ui\" for a full A2UI form or \"plain\" for a lightweight JSON question card (defaults to \"{}\").",
                if enable_a2ui { MODE_A2UI } else { MODE_PLAIN }
            )
        } else {
            format!("{DESCRIPTION_BASE} Questions are rendered as a plain-text question card.")
        };
        Self {
            renderer,
            enable_a2ui,
            description,
        }
    }
}

#[async_trait]
impl Tool for AskUserQuestionTool {
    fn name(&self) -> &str {
        TOOL_ASK_USER_QUESTION
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn title(&self) -> Option<&str> {
        Some(A2UI_TOOL_TITLE)
    }

    /// Waiting for user input has no side effect on the workspace and must not pop a separate
    /// permission prompt.
    fn is_read_only(&self) -> bool {
        true
    }

    /// Form round-trips must not overlap.
    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn parameters_schema(&self) -> Value {
        let mut properties = Map::new();
        properties.insert(
            "questions".to_string(),
            json!({
                "type": "array",
                "description": "Questions to ask, rendered as form fields in order.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "description": "Stable answer key."},
                        "question": {"type": "string", "description": "Field label / question text."},
                        "type": {
                            "type": "string",
                            "enum": ["text", "textarea", "select", "multi_select", "radio", "checkbox", "confirm"],
                            "description": "Answer widget: text single line, textarea multi-line, select one of options, multi_select several of options, radio exclusive choices, checkbox one boolean, confirm a yes/no question."
                        },
                        "options": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Choices; required for select/multi_select/radio."
                        },
                        "placeholder": {"type": "string", "description": "Input hint shown while empty."},
                        "required": {"type": "boolean", "description": "Whether an answer is mandatory."}
                    },
                    "required": ["id", "question", "type"]
                }
            }),
        );
        properties.insert(
            "title".to_string(),
            json!({"type": "string", "description": "Optional heading above the form."}),
        );
        properties.insert(
            "description".to_string(),
            json!({"type": "string", "description": "Optional line under the title explaining why you are asking."}),
        );
        properties.insert(
            "submitText".to_string(),
            json!({"type": "string", "description": "Optional submit button label, default \"Submit\"."}),
        );
        if self.renderer.is_some() {
            properties.insert(
                "mode".to_string(),
                json!({
                    "type": "string",
                    "enum": [MODE_A2UI, MODE_PLAIN],
                    "description": format!(
                        "Optional UI mode: \"a2ui\" renders an A2UI form, \"plain\" returns a lightweight JSON question card. Defaults to \"{}\".",
                        if self.enable_a2ui { MODE_A2UI } else { MODE_PLAIN }
                    )
                }),
            );
        }
        json!({
            "type": "object",
            "properties": Value::Object(properties),
            "required": ["questions"]
        })
    }

    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let Some(raw_questions) = args.get("questions").and_then(Value::as_array) else {
            return Ok(ToolResultBlock::error(
                "`questions` must be a non-empty array.",
            ));
        };
        if raw_questions.is_empty() {
            return Ok(ToolResultBlock::error(
                "`questions` must be a non-empty array.",
            ));
        }
        if raw_questions.len() > 10 {
            return Ok(ToolResultBlock::error(format!(
                "at most 10 questions per form, got {}.",
                raw_questions.len()
            )));
        }
        let mut questions: Vec<&Map<String, Value>> = Vec::with_capacity(raw_questions.len());
        for question in raw_questions {
            let Some(object) = question.as_object() else {
                return Ok(ToolResultBlock::error("question entries must be objects."));
            };
            questions.push(object);
        }
        if let Some(error) = validate_questions(&questions) {
            return Ok(ToolResultBlock::error(error));
        }
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|mode| !mode.is_empty());
        if let Some(mode) = mode {
            if mode != MODE_A2UI && mode != MODE_PLAIN {
                return Ok(ToolResultBlock::error(format!(
                    "`mode` must be \"a2ui\" or \"plain\", got \"{mode}\"."
                )));
            }
            if mode == MODE_A2UI && self.renderer.is_none() {
                return Ok(ToolResultBlock::error(
                    "`mode=\"a2ui\"` is not available without an A2UI renderer.",
                ));
            }
        }
        let use_a2ui = match mode {
            Some(MODE_A2UI) => true,
            Some(MODE_PLAIN) => false,
            _ => self.enable_a2ui,
        };
        if use_a2ui {
            let Some(renderer) = &self.renderer else {
                return Ok(ToolResultBlock::error(
                    "`mode=\"a2ui\"` is not available without an A2UI renderer.",
                ));
            };
            let components = to_form_components(&args, &questions);
            let data_model = form_data_model(&questions);
            let scope = RunScope::from_runtime(&ctx.runtime);
            let run = renderer.run_states().install(&scope.key());
            return match renderer
                .render_envelope(&scope, &run, components, Some(data_model))
                .await
            {
                Ok(rendered) => {
                    Err(ToolSuspendException::new(rendered.json().to_string()).to_error())
                }
                Err(A2uiError::Validation(message)) => Ok(ToolResultBlock::error(format!(
                    "Invalid questions: {message}"
                ))),
                Err(error) => Ok(ToolResultBlock::error(format!(
                    "ask_user_question failed: {error}"
                ))),
            };
        }
        // Suspend: the payload becomes the interrupt message the frontend renders; the resume
        // payload is injected back as this call's tool result (the tool is NOT replayed).
        let payload = json!({
            "questions": questions
                .iter()
                .map(|question| Value::Object((*question).clone()))
                .collect::<Vec<_>>()
        })
        .to_string();
        Err(ToolSuspendException::new(payload).to_error())
    }
}

/// Validates the question declarations, returning the first problem as prose (Java
/// `validateQuestions`).
fn validate_questions(questions: &[&Map<String, Value>]) -> Option<String> {
    let mut ids: Vec<&str> = Vec::new();
    for question in questions {
        let id = question.get("id").and_then(Value::as_str).unwrap_or("");
        let text = question
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("");
        if id.trim().is_empty() || text.trim().is_empty() {
            return Some("each question needs non-blank `id` and `question`.".to_string());
        }
        if ids.contains(&id) {
            return Some(format!("duplicate question id \"{id}\"."));
        }
        ids.push(id);
        let kind = question
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("null");
        if !QUESTION_TYPES.contains(&kind) {
            return Some(format!(
                "question \"{id}\" has invalid type \"{kind}\" (must be one of {}).",
                QUESTION_TYPES.join(", ")
            ));
        }
        let has_options = question
            .get("options")
            .and_then(Value::as_array)
            .map(|options| !options.is_empty())
            .unwrap_or(false);
        if OPTION_TYPES.contains(&kind) && !has_options {
            return Some(format!(
                "question \"{id}\" of type \"{kind}\" requires non-empty `options`."
            ));
        }
    }
    None
}

/// Compiles the declarative form spec into official v1.0 components: a Card holding a Column of
/// the optional frame fields, one catalogued input per question, then the submit button. Every
/// input binds to its own answer path, so the renderer holds the values while the user types
/// (Java `toFormComponents`).
fn to_form_components(
    input: &JsonMap,
    questions: &[&Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let mut components: Vec<Map<String, Value>> = Vec::new();
    let mut fields: Vec<Value> = Vec::new();
    if let Some(title) = input
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
    {
        // The basic catalog has no heading component; its Text renders simple Markdown.
        components.push(component(json!({
            "id": "a2ui_title",
            "component": "Text",
            "text": format!("## {title}")
        })));
        fields.push(Value::String("a2ui_title".to_string()));
    }
    if let Some(description) = input
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.trim().is_empty())
    {
        components.push(component(json!({
            "id": "a2ui_desc",
            "component": "Text",
            "text": description,
            "variant": "caption"
        })));
        fields.push(Value::String("a2ui_desc".to_string()));
    }
    let mut required_conditions: Vec<Value> = Vec::new();
    let mut multi_select: Vec<Value> = Vec::new();
    for question in questions {
        let id = string_of(question.get("id")).unwrap_or("");
        let kind = string_of(question.get("type")).unwrap_or("");
        let label = string_of(question.get("question")).unwrap_or("");
        let path = answer_path(id);
        let mut field = Map::new();
        field.insert("id".to_string(), json!(format!("q_{id}")));
        field.insert("label".to_string(), json!(label));
        field.insert("value".to_string(), json!({"@path": path}));
        match kind {
            "textarea" => {
                field.insert("component".to_string(), json!("TextField"));
                field.insert("variant".to_string(), json!("longText"));
            }
            "select" | "radio" | "confirm" => {
                field.insert("component".to_string(), json!("ChoicePicker"));
                field.insert("variant".to_string(), json!("mutuallyExclusive"));
                field.insert("displayStyle".to_string(), json!("chips"));
                field.insert(
                    "options".to_string(),
                    Value::Array(options_of(kind, question)),
                );
            }
            "multi_select" => {
                field.insert("component".to_string(), json!("ChoicePicker"));
                field.insert("variant".to_string(), json!("multipleSelection"));
                field.insert(
                    "options".to_string(),
                    Value::Array(options_of(kind, question)),
                );
                multi_select.push(Value::String(id.to_string()));
            }
            "checkbox" => {
                field.insert("component".to_string(), json!("CheckBox"));
            }
            _ => {
                field.insert("component".to_string(), json!("TextField"));
                if let Some(placeholder) = string_of(question.get("placeholder"))
                    .filter(|placeholder| !placeholder.trim().is_empty())
                {
                    field.insert("placeholder".to_string(), json!(placeholder));
                }
            }
        }
        if question.get("required").and_then(Value::as_bool) == Some(true) {
            let condition = json!({"@call": "required", "args": {"value": {"@path": path}}});
            let check = json!({
                "condition": condition.clone(),
                "message": format!("请填写「{label}」")
            });
            field.insert("checks".to_string(), json!([check]));
            required_conditions.push(condition);
        }
        components.push(field);
        fields.push(Value::String(format!("q_{id}")));
    }
    let submit_text = input
        .get("submitText")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("Submit");
    components.push(component(json!({
        "id": "a2ui_submit_label",
        "component": "Text",
        "text": submit_text
    })));
    components.push(submit_button(&required_conditions, &multi_select));
    fields.push(Value::String("a2ui_submit".to_string()));
    components.insert(
        0,
        component(json!({
            "id": "form",
            "component": "Column",
            "children": fields,
            "align": "stretch"
        })),
    );
    components.insert(
        0,
        component(json!({"id": "root", "component": "Card", "child": "form"})),
    );
    components
}

fn submit_button(required_conditions: &[Value], multi_select: &[Value]) -> Map<String, Value> {
    let mut context = Map::new();
    context.insert("answers".to_string(), json!({"@path": ANSWERS_PATH}));
    if !multi_select.is_empty() {
        context.insert(
            "multiSelect".to_string(),
            Value::Array(multi_select.to_vec()),
        );
    }
    let mut button = Map::new();
    button.insert("id".to_string(), json!("a2ui_submit"));
    button.insert("component".to_string(), json!("Button"));
    button.insert("child".to_string(), json!("a2ui_submit_label"));
    button.insert("variant".to_string(), json!("primary"));
    if !required_conditions.is_empty() {
        // `and` takes at least two values, so a lone required question is its own condition.
        let condition = if required_conditions.len() == 1 {
            required_conditions[0].clone()
        } else {
            json!({"@call": "and", "args": {"values": required_conditions}})
        };
        button.insert(
            "checks".to_string(),
            json!([{"condition": condition, "message": "请先填写必填项"}]),
        );
    }
    button.insert(
        "action".to_string(),
        json!({"event": {"name": "submit", "context": Value::Object(context)}}),
    );
    button
}

/// Initial answers, typed per widget so the renderer never binds to a missing path.
fn form_data_model(questions: &[&Map<String, Value>]) -> Map<String, Value> {
    let mut answers = Map::new();
    for question in questions {
        let id = string_of(question.get("id")).unwrap_or("");
        let kind = string_of(question.get("type")).unwrap_or("");
        let initial = match kind {
            "checkbox" => json!(false),
            "text" | "textarea" => json!(""),
            _ => json!([]),
        };
        answers.insert(id.to_string(), initial);
    }
    let mut model = Map::new();
    model.insert("answers".to_string(), Value::Object(answers));
    model
}

fn options_of(kind: &str, question: &Map<String, Value>) -> Vec<Value> {
    if kind == "confirm" {
        // Values stay yes/no (same as the plain resume payload); labels are Chinese so they
        // match the question card's yes/no buttons.
        return vec![
            json!({"label": "是", "value": "yes"}),
            json!({"label": "否", "value": "no"}),
        ];
    }
    question
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .map(|value| {
                    let text = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    json!({"label": text, "value": text})
                })
                .collect()
        })
        .unwrap_or_default()
}

/// JSON Pointer escaping, so a question id containing `/` or `~` still binds.
fn answer_path(id: &str) -> String {
    format!(
        "{ANSWERS_PATH}/{}",
        id.replace('~', "~0").replace('/', "~1")
    )
}

fn string_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn component(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::TOOL_ASK_USER_QUESTION;
    use crate::test_support::args;
    use agentscope_core::message::ToolResultState;
    use agentscope_core::Error;

    fn valid_questions() -> Value {
        json!([
            {"id": "size", "question": "Which size?", "type": "select", "options": ["S", "M", "L"], "required": true},
            {"id": "note", "question": "Any note?", "type": "text"}
        ])
    }

    #[tokio::test]
    async fn plain_mode_suspends_with_the_canonical_questions_json() {
        let tool = AskUserQuestionTool::new(None, false);
        assert_eq!(tool.name(), TOOL_ASK_USER_QUESTION);
        assert!(tool.is_read_only());
        let questions = valid_questions();
        let error = tool
            .call(
                args(json!({"questions": questions.clone(), "title": "Order"})),
                ToolExecutionContext::default(),
            )
            .await
            .expect_err("plain mode must suspend");
        let payload = match error {
            Error::ToolSuspended(payload) => payload,
            other => panic!("expected a tool suspension, got {other}"),
        };
        let parsed: Value = serde_json::from_str(&payload).expect("payload is JSON");
        assert_eq!(parsed["questions"], questions);
        assert_eq!(parsed.as_object().expect("object").len(), 1);
        assert!(
            payload.starts_with("{\"questions\":") && payload.ends_with('}'),
            "{payload}"
        );
    }

    #[tokio::test]
    async fn invalid_question_specs_are_reported_as_error_results() {
        let tool = AskUserQuestionTool::new(None, false);
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({"questions": []}),
                "`questions` must be a non-empty array.",
            ),
            (
                json!({"questions": [{"id": "a", "question": "b"}]}),
                "invalid type",
            ),
            (
                json!({"questions": [{"id": "a", "question": "b", "type": "select"}]}),
                "requires non-empty `options`",
            ),
            (
                json!({"questions": [
                    {"id": "a", "question": "b", "type": "text"},
                    {"id": "a", "question": "c", "type": "text"}
                ]}),
                "duplicate question id \"a\"",
            ),
            (
                json!({"questions": [{"id": " ", "question": "b", "type": "text"}]}),
                "non-blank `id`",
            ),
            (
                json!({"questions": ["not-an-object"]}),
                "question entries must be objects.",
            ),
        ];
        for (input, needle) in cases {
            let result = tool
                .call(args(input), ToolExecutionContext::default())
                .await
                .expect("validation errors are tool results");
            assert_eq!(result.final_state(), ToolResultState::Error, "{needle}");
            let text = result.text_content();
            assert!(text.contains(needle), "expected {needle:?} in {text}");
        }
    }

    fn renderer() -> Arc<A2uiRenderer> {
        crate::extension::A2uiExtension::new(crate::config::A2uiConfig::defaults())
            .expect("extension")
            .renderer()
    }

    async fn suspend_payload(tool: &AskUserQuestionTool, input: Value, session_id: &str) -> String {
        let error = tool
            .call(
                args(input),
                crate::test_support::tool_context(session_id, None),
            )
            .await
            .expect_err("the tool must suspend");
        match error {
            Error::ToolSuspended(payload) => payload,
            other => panic!("expected a tool suspension, got {other}"),
        }
    }

    #[tokio::test]
    async fn a2ui_form_mode_suspends_with_the_form_envelope() {
        let tool = AskUserQuestionTool::new(Some(renderer()), true);
        let payload = suspend_payload(
            &tool,
            json!({
                "questions": [
                    {"id": "q1", "question": "Pick one", "type": "select", "options": ["a", "b"]}
                ]
            }),
            "s",
        )
        .await;
        assert!(payload.contains("\"createSurface\":{"), "{payload}");
        assert!(
            payload.contains("\"component\":\"ChoicePicker\""),
            "{payload}"
        );
        assert!(payload.contains("\"@path\":\"/answers/q1\""), "{payload}");
        assert!(payload.contains("\"name\":\"submit\""), "{payload}");
        assert!(
            payload.contains("\"dataModel\":{\"answers\":{\"q1\":[]}}"),
            "{payload}"
        );
        assert!(!payload.contains("ask_user_question"), "{payload}");

        let envelope = crate::envelope::utils::extract_envelope(&payload).expect("envelope");
        assert_eq!(
            envelope.message_type(),
            Some(crate::envelope::MESSAGE_TYPE_CREATE_SURFACE)
        );
        let surface_id = envelope.surface_id().expect("surface id");
        assert!(surface_id.starts_with("s-"), "{surface_id}");
        let components = envelope.components();
        assert_eq!(components[0].get("id"), Some(&json!("root")));
        assert_eq!(components[0].get("component"), Some(&json!("Card")));
        assert_eq!(components[1].get("id"), Some(&json!("form")));
        assert_eq!(components[1].get("component"), Some(&json!("Column")));
        assert!(components
            .iter()
            .any(|component| component.get("id") == Some(&json!("q_q1"))));
        assert!(components
            .iter()
            .any(|component| component.get("id") == Some(&json!("a2ui_submit"))));
    }

    #[tokio::test]
    async fn a2ui_form_compiles_the_declarative_form_spec() {
        let tool = AskUserQuestionTool::new(Some(renderer()), true);
        let payload = suspend_payload(
            &tool,
            json!({
                "title": "Order details",
                "description": "Needed before checkout",
                "submitText": "Confirm",
                "questions": [
                    {"id": "note", "question": "Notes", "type": "textarea"},
                    {"id": "cutlery", "question": "Cutlery?", "type": "checkbox"},
                    {"id": "size", "question": "Size", "type": "radio", "options": ["M", "L"]},
                    {"id": "addr", "question": "Address", "type": "text", "placeholder": "Street"}
                ]
            }),
            "form",
        )
        .await;
        // The basic catalog has no heading component; its Text renders simple Markdown.
        assert!(
            payload.contains("\"text\":\"## Order details\""),
            "{payload}"
        );
        assert!(payload.contains("\"variant\":\"caption\""), "{payload}");
        assert!(payload.contains("\"component\":\"TextField\""), "{payload}");
        assert!(payload.contains("\"variant\":\"longText\""), "{payload}");
        assert!(payload.contains("\"component\":\"CheckBox\""), "{payload}");
        assert!(
            payload.contains("\"variant\":\"mutuallyExclusive\""),
            "{payload}"
        );
        assert!(payload.contains("\"placeholder\":\"Street\""), "{payload}");
        assert!(payload.contains("\"text\":\"Confirm\""), "{payload}");
        assert!(payload.contains("\"cutlery\":false"), "{payload}");
        assert!(payload.contains("\"note\":\"\""), "{payload}");
        assert!(payload.contains("\"size\":[]"), "{payload}");
        assert!(payload.contains("\"addr\":\"\""), "{payload}");

        let envelope = crate::envelope::utils::extract_envelope(&payload).expect("envelope");
        let columns = envelope
            .components()
            .into_iter()
            .find(|component| component.get("id") == Some(&json!("form")))
            .expect("form column");
        let fields: Vec<&str> = columns
            .get("children")
            .and_then(Value::as_array)
            .expect("children")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            fields,
            vec![
                "a2ui_title",
                "a2ui_desc",
                "q_note",
                "q_cutlery",
                "q_size",
                "q_addr",
                "a2ui_submit"
            ]
        );
    }

    #[tokio::test]
    async fn a2ui_form_binds_required_checks_and_multi_select_answers() {
        let tool = AskUserQuestionTool::new(Some(renderer()), true);
        let payload = suspend_payload(
            &tool,
            json!({
                "questions": [
                    {"id": "name", "question": "Name", "type": "text", "required": true},
                    {"id": "email", "question": "Email", "type": "text", "required": true},
                    {"id": "tags", "question": "Tags", "type": "multi_select", "options": ["a", "b"]}
                ]
            }),
            "form-checks",
        )
        .await;
        assert!(payload.contains("\"@call\":\"required\""), "{payload}");
        assert!(
            payload.contains("\"message\":\"请填写「Name」\""),
            "{payload}"
        );
        assert!(payload.contains("\"@call\":\"and\""), "{payload}");
        assert!(
            payload.contains("\"answers\":{\"@path\":\"/answers\"}"),
            "{payload}"
        );
        assert!(payload.contains("\"multiSelect\":[\"tags\"]"), "{payload}");
        assert!(payload.contains("\"tags\":[]"), "{payload}");
        assert!(
            payload.contains("\"variant\":\"multipleSelection\""),
            "{payload}"
        );
        assert!(
            payload.contains("\"message\":\"请先填写必填项\""),
            "{payload}"
        );
    }

    /// `and` needs at least two values, so one required question is its own condition.
    #[tokio::test]
    async fn a2ui_form_with_one_required_field_skips_the_and_call() {
        let tool = AskUserQuestionTool::new(Some(renderer()), true);
        let payload = suspend_payload(
            &tool,
            json!({
                "questions": [
                    {"id": "name", "question": "Name", "type": "text", "required": true}
                ]
            }),
            "form-one",
        )
        .await;
        assert!(payload.contains("\"@call\":\"required\""), "{payload}");
        assert!(!payload.contains("\"@call\":\"and\""), "{payload}");
        assert!(!payload.contains("multiSelect"), "{payload}");
    }

    #[tokio::test]
    async fn confirm_questions_use_yes_no_options_and_escaped_answer_paths() {
        let tool = AskUserQuestionTool::new(Some(renderer()), true);
        let payload = suspend_payload(
            &tool,
            json!({
                "questions": [
                    {"id": "a/b~c", "question": "Sure?", "type": "confirm"}
                ]
            }),
            "form-confirm",
        )
        .await;
        assert!(
            payload.contains("\"@path\":\"/answers/a~1b~0c\""),
            "{payload}"
        );
        assert!(
            payload.contains("{\"label\":\"是\",\"value\":\"yes\"}"),
            "{payload}"
        );
        assert!(
            payload.contains("{\"label\":\"否\",\"value\":\"no\"}"),
            "{payload}"
        );
    }

    #[tokio::test]
    async fn mode_overrides_thread_between_plain_and_a2ui() {
        let plain_default = AskUserQuestionTool::new(Some(renderer()), false);
        assert!(plain_default
            .description()
            .contains("defaults to \"plain\""));
        assert!(plain_default
            .parameters_schema()
            .pointer("/properties/mode")
            .is_some());
        let payload =
            suspend_payload(&plain_default, json!({"questions": valid_questions()}), "s").await;
        assert!(payload.starts_with("{\"questions\":"), "{payload}");
        assert!(!payload.contains("createSurface"), "{payload}");
        let payload = suspend_payload(
            &plain_default,
            json!({"questions": valid_questions(), "mode": "a2ui"}),
            "s-a2ui",
        )
        .await;
        assert!(payload.contains("\"createSurface\":{"), "{payload}");

        let a2ui_default = AskUserQuestionTool::new(Some(renderer()), true);
        assert!(a2ui_default.description().contains("defaults to \"a2ui\""));
        let payload = suspend_payload(
            &a2ui_default,
            json!({"questions": valid_questions()}),
            "s-form",
        )
        .await;
        assert!(payload.contains("\"createSurface\":{"), "{payload}");
        let payload = suspend_payload(
            &a2ui_default,
            json!({"questions": valid_questions(), "mode": "plain"}),
            "s-plain",
        )
        .await;
        assert!(payload.starts_with("{\"questions\":"), "{payload}");
        assert!(!payload.contains("createSurface"), "{payload}");

        let result = a2ui_default
            .call(
                args(json!({"questions": valid_questions(), "mode": "fancy"})),
                ToolExecutionContext::default(),
            )
            .await
            .expect("error result");
        assert_eq!(result.final_state(), ToolResultState::Error);
        assert!(result
            .text_content()
            .contains("must be \"a2ui\" or \"plain\""));
    }

    #[test]
    #[should_panic(expected = "renderer is required")]
    fn enable_a2ui_without_a_renderer_fails_fast() {
        let _ = AskUserQuestionTool::new(None, true);
    }

    #[tokio::test]
    async fn a_plain_only_tool_hides_mode_and_rejects_an_explicit_a2ui_request() {
        let tool = AskUserQuestionTool::new(None, false);
        assert!(tool
            .parameters_schema()
            .pointer("/properties/mode")
            .is_none());
        assert!(tool.description().contains("plain-text question card"));
        let result = tool
            .call(
                args(json!({"questions": valid_questions(), "mode": "a2ui"})),
                ToolExecutionContext::default(),
            )
            .await
            .expect("error result");
        assert_eq!(result.final_state(), ToolResultState::Error);
        assert!(
            result
                .text_content()
                .contains("not available without an A2UI renderer"),
            "{}",
            result.text_content()
        );
        let payload = suspend_payload(
            &tool,
            json!({"questions": valid_questions(), "mode": "plain"}),
            "s-plain",
        )
        .await;
        assert!(payload.starts_with("{\"questions\":"), "{payload}");
    }
}
