//! Pure, transient projection of [`TaskContextState`] onto the model's message list.
//! Mirrors `io.agentscope.core.middleware.TaskContextProjection`.
//!
//! `todo_write` returns a short, immutable receipt and history is strictly append-only.
//! Rewriting or re-rendering the list here would invalidate the provider's prompt cache and show
//! the agent two lists that can disagree after a task switch. The projection therefore rebuilds
//! `<TASK_STATE>` at the tail only when the todo list is not already visible: the latest receipt
//! (or its paired assistant `todo_write` call) is missing, mismatched, errored, or superseded by
//! an out-of-band state update. It also carries what no tool receipt carries — requirements,
//! bounded verification results and the task scope.
//!
//! [`snapshot_message`] is the one durable form: it is written into the replacement history
//! once, when a conversation is compacted, because the summary may restate or drop the todo
//! list and the receipts it replaced are gone. It is not synthetic, so it stays in history.
//!
//! The transient message is *never* appended to durable conversation history: it is added to
//! the per-call projection only and carries
//! [`Msg::METADATA_SYNTHETIC`]/[`Msg::METADATA_REMINDER_KIND`] so a replay can drop it.

use std::collections::HashMap;

use crate::message::{
    ContentBlock, JsonMap, Msg, MsgRole, ToolResultBlock, ToolResultState, ToolUseBlock,
};
use crate::state::context::{Task, TaskContextState, TaskScope};
use crate::state::requirement::TaskRequirement;
use crate::tool::todo::{
    args_digest, render, METADATA_ARGS_DIGEST, METADATA_REPRESENTATION, METADATA_STATE_KEY,
    METADATA_STATE_REVISION, REPRESENTATION_FULL, REPRESENTATION_RECEIPT, STATE_KEY_TASKS_CONTEXT,
};

/// Message id of the synthetic task-state reminder (stable so replays can dedupe it).
pub const TASK_STATE_MESSAGE_ID: &str = "harness:todo_state";

/// [`Msg::METADATA_REMINDER_KIND`] value of the synthetic task-state reminder.
pub const TASK_STATE_REMINDER_KIND: &str = "todo_state";

/// [`Msg::METADATA_REMINDER_KIND`] value of the durable post-compaction snapshot.
pub const TASK_STATE_SNAPSHOT_KIND: &str = "todo_snapshot";

/// Message id prefix of the durable post-compaction snapshot.
pub const TASK_STATE_SNAPSHOT_MESSAGE_ID: &str = "harness:todo_snapshot";

/// Runtime-context key carrying the committed task snapshot for one model call.
///
/// The context compiler runs inside the middleware chain and holds no agent state, so the
/// snapshot travels with the call context (Java resolves the live `AgentState` from its
/// runtime context instead). A value stored here is read-only for the duration of the call.
pub const TASK_CONTEXT_STATE_CONTEXT_KEY: &str = "agentscope.task_context_state";

/// Projects the full task state (requirements *and* verification results).
pub fn project_all(input: Vec<Msg>, state: &TaskContextState) -> Vec<Msg> {
    project(input, state, true, true)
}

/// Projects the task state, selecting the requirement and verification sections
/// independently.
///
/// Requirement/evidence projections require an explicitly enabled capability; callers that
/// only want todo hygiene pass `false` for both flags.
pub fn project(
    input: Vec<Msg>,
    state: &TaskContextState,
    requirements: bool,
    verification_results: bool,
) -> Vec<Msg> {
    // Project from a detached snapshot: a concurrent mutation must not tear the output.
    let state = state.snapshot();

    // Stale synthetic projections never accumulate in history. Receipts and compaction
    // snapshots stay verbatim: rewriting them behind the request tail would invalidate the
    // provider's prompt-cache prefix.
    let mut messages = Vec::with_capacity(input.len() + 1);
    for message in input {
        if is_task_state_reminder(&message) {
            continue;
        }
        messages.push(message);
    }

    let render_scope_section = requirements || verification_results;
    // The todo list stays in the immutable `todo_write` receipts (or the snapshot written at
    // compaction). Rendering it again here would put two lists in one context, and after a
    // task switch the older one is still in the history. Only when the list is no longer
    // visible at the current revision does the projection rebuild it at the tail.
    let visible = has_visible_todo_state(&messages, state.revision(), state.tasks())
        || messages.iter().any(is_snapshot);
    let stand_in_todos = !visible && (!state.tasks().is_empty() || state.revision() > 0);
    let needed = stand_in_todos
        || (requirements && !state.requirements().is_empty())
        || (render_scope_section && state.scope().is_some())
        || (verification_results && !state.verifications().is_empty());
    if !needed {
        return messages;
    }

    let mut text = format!("<TASK_STATE revision=\"{}\">\n", state.revision());
    if render_scope_section {
        text.push_str(&render_scope(state.scope()));
    }
    if stand_in_todos {
        text.push_str("Current todo status (agent-maintained, not independent verification):\n");
        text.push_str(&escape(&render(state.tasks())));
    }
    if requirements {
        text.push_str(&render_requirements(state.requirements()));
    }
    if verification_results {
        text.push_str(&render_verifications(&state));
    }
    text.push_str("\n</TASK_STATE>");

    let mut metadata = JsonMap::new();
    metadata.insert(
        Msg::METADATA_SYNTHETIC.to_string(),
        serde_json::Value::Bool(true),
    );
    metadata.insert(
        Msg::METADATA_REMINDER_KIND.to_string(),
        serde_json::Value::String(TASK_STATE_REMINDER_KIND.to_string()),
    );
    messages.push(
        Msg::builder()
            .id(TASK_STATE_MESSAGE_ID)
            .role(MsgRole::User)
            .name("system")
            .text_content(text)
            .metadata(metadata)
            .build(),
    );
    messages
}

/// Renders the task state as one durable message for a compacted history.
///
/// Compaction is the only place where task state enters history: the summary may restate or
/// drop the todo list, and the original `todo_write` receipts it replaced are gone. Writing
/// one snapshot here keeps the state recoverable without injecting a second copy on every
/// request. Returns `None` when there is nothing worth remembering.
pub fn snapshot_message(state: &TaskContextState) -> Option<Msg> {
    let state = state.snapshot();
    if state.tasks().is_empty()
        && state.requirements().is_empty()
        && state.verifications().is_empty()
        && state.scope().is_none()
    {
        return None;
    }
    let mut text = format!(
        "<TASK_STATE revision=\"{}\" snapshot=\"compaction\">\n",
        state.revision()
    );
    text.push_str(&render_scope(state.scope()));
    if !state.tasks().is_empty() {
        text.push_str(
            "Todo status at compaction (agent-maintained, not independent verification):\n",
        );
        text.push_str(&escape(&render(state.tasks())));
    }
    text.push_str(&render_requirements(state.requirements()));
    text.push_str(&render_verifications(&state));
    text.push_str(
        "\nThis snapshot supersedes any todo list in the summary; later todo_write receipts \
         supersede this snapshot.",
    );
    text.push_str("\n</TASK_STATE>");
    let mut metadata = JsonMap::new();
    metadata.insert(
        Msg::METADATA_REMINDER_KIND.to_string(),
        serde_json::Value::String(TASK_STATE_SNAPSHOT_KIND.to_string()),
    );
    Some(
        Msg::builder()
            .id(format!(
                "{TASK_STATE_SNAPSHOT_MESSAGE_ID}:{}",
                state.revision()
            ))
            .role(MsgRole::User)
            .name("system")
            .text_content(text)
            .metadata(metadata)
            .build(),
    )
}

/// Whether the block is a receipt of the session task context.
fn tracked(result: &ToolResultBlock) -> bool {
    result.name.as_deref() == Some("todo_write")
        && result
            .metadata
            .get(METADATA_STATE_KEY)
            .and_then(|v| v.as_str())
            == Some(STATE_KEY_TASKS_CONTEXT)
}

/// Whether a receipt in the history still makes the current todo state visible.
///
/// Mirrors Java `TaskContextProjection.hasVisibleTodoState`: walk the history in order, pair
/// each `todo_write` result with the assistant call that produced it, and accept the first
/// tracked receipt that is current at `revision`.
fn has_visible_todo_state(messages: &[Msg], revision: u64, tasks: &[Task]) -> bool {
    let mut pending_calls: HashMap<String, &ToolUseBlock> = HashMap::new();
    for message in messages {
        for block in message.content() {
            match (message.role(), block) {
                (MsgRole::Assistant, ContentBlock::ToolUse(call)) if call.name == "todo_write" => {
                    pending_calls.insert(call.id.clone(), call);
                }
                (MsgRole::Tool, ContentBlock::ToolResult(result)) if tracked(result) => {
                    let call = result.id.as_deref().and_then(|id| pending_calls.remove(id));
                    if current(result, revision, tasks, call) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Whether a tracked receipt is at the current revision and still describes the stored tasks.
fn current(
    result: &ToolResultBlock,
    revision: u64,
    tasks: &[Task],
    call: Option<&ToolUseBlock>,
) -> bool {
    if result.state == ToolResultState::Error {
        return false;
    }
    let Some(result_revision) = result
        .metadata
        .get(METADATA_STATE_REVISION)
        .and_then(|value| value.as_u64())
    else {
        return false;
    };
    if result_revision != revision {
        return false;
    }
    match result
        .metadata
        .get(METADATA_REPRESENTATION)
        .and_then(|value| value.as_str())
    {
        // The receipt text is for the model only. Visibility rests on the digest of the
        // arguments the receipt was issued for, which the paired call must still hash to.
        Some(REPRESENTATION_RECEIPT) => result
            .metadata
            .get(METADATA_ARGS_DIGEST)
            .and_then(|value| value.as_str())
            .is_some_and(|digest| intact_todo_call(call, digest)),
        // Legacy "full" receipts carry no digest, so their rendered text is still compared.
        Some(REPRESENTATION_FULL) => {
            result.output.len() == 1
                && matches!(
                    &result.output[0],
                    ContentBlock::Text(text) if render(tasks) == text.text
                )
        }
        _ => false,
    }
}

/// True while the paired call still hashes to the digest recorded on its receipt.
///
/// The parsed `input` is required because some providers replay only it; raw streamed JSON
/// `content`, when present, must hash the same way because others prefer it.
fn intact_todo_call(call: Option<&ToolUseBlock>, digest: &str) -> bool {
    let Some(call) = call.filter(|call| !call.has_malformed_arguments()) else {
        return false;
    };
    if args_digest(&supplied_todos(Some(&call.input))).as_deref() != Some(digest) {
        return false;
    }
    let Some(content) = call
        .content
        .as_deref()
        .filter(|content| !content.is_empty())
    else {
        return true;
    };
    let Ok(serde_json::Value::Object(args)) = serde_json::from_str::<serde_json::Value>(content)
    else {
        return false;
    };
    args_digest(&supplied_todos(Some(&args))).as_deref() == Some(digest)
}

/// The todos a call supplied, or `null` when it supplied none here. An explicit `null` clears
/// the list, as `todo_write` treats it.
fn supplied_todos(args: Option<&JsonMap>) -> serde_json::Value {
    let Some(args) = args else {
        return serde_json::Value::Null;
    };
    match args.get("todos") {
        None => serde_json::Value::Null,
        Some(serde_json::Value::Null) => serde_json::Value::Array(Vec::new()),
        Some(todos) => todos.clone(),
    }
}

/// Whether the message is the durable snapshot written at compaction.
fn is_snapshot(message: &Msg) -> bool {
    message
        .metadata
        .get(Msg::METADATA_REMINDER_KIND)
        .and_then(|v| v.as_str())
        == Some(TASK_STATE_SNAPSHOT_KIND)
}

fn is_task_state_reminder(message: &Msg) -> bool {
    message
        .metadata
        .get(Msg::METADATA_SYNTHETIC)
        .and_then(|v| v.as_bool())
        == Some(true)
        && message
            .metadata
            .get(Msg::METADATA_REMINDER_KIND)
            .and_then(|v| v.as_str())
            == Some(TASK_STATE_REMINDER_KIND)
}

fn render_scope(scope: Option<&TaskScope>) -> String {
    match scope {
        None => String::new(),
        Some(scope) => format!(
            "Task: {}\nObjective: {}\nObjective source: {}\n",
            escape(&scope.task_id),
            escape(&scope.objective),
            escape(&scope.source_ref)
        ),
    }
}

fn render_requirements(requirements: &[TaskRequirement]) -> String {
    if requirements.is_empty() {
        return String::new();
    }
    let mut text = String::from(
        "\n<REQUIREMENTS>\nCANDIDATE = unconfirmed proposal; CONFIRMED = authorized requirement, \
         not verified satisfaction; REJECTED = inactive. Proposed source references are \
         unverified.\n",
    );
    for requirement in requirements {
        text.push_str(&format!(
            "{} | {} | {} | {}\nProposed source: {}",
            escape(&requirement.id),
            requirement.kind,
            requirement.status,
            escape(&requirement.text),
            escape(&requirement.proposed_source_ref)
        ));
        if let Some(decision) = &requirement.decision {
            text.push_str(&format!(
                "\nDecision: {} | {}",
                decision.authority,
                escape(&decision.source_ref)
            ));
        }
        text.push('\n');
    }
    text.push_str("</REQUIREMENTS>");
    text
}

fn render_verifications(state: &TaskContextState) -> String {
    if state.verifications().is_empty() {
        return String::new();
    }
    let binding = state.evidence_binding();
    let mut text = String::from(
        "\n<VERIFICATION>\nThese are bounded checks, not an overall task completion verdict. STALE \
         evidence must not be used for current acceptance.\n",
    );
    for report in state.verifications() {
        let current = binding.as_ref() == Some(&report.binding);
        text.push_str(&format!(
            "{} | {} | verifier={} | evidence=verification_{} | action={}\nChecked version: \
             {}\nReason: {}\n",
            escape(&report.requirement_id),
            if current {
                report.outcome.as_str().to_string()
            } else {
                "STALE".to_string()
            },
            escape(&report.verifier_id),
            escape(&report.id),
            escape(&report.action_id),
            escape(&report.binding.subject_version),
            escape(&report.reason)
        ));
    }
    text.push_str("</VERIFICATION>");
    text
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::TextBlock;
    use crate::state::context::Task;
    use crate::state::requirement::{
        RequirementAuthority, RequirementDecision, RequirementKind, RequirementStatus,
    };
    use crate::state::verification::{TaskVerification, VerificationOutcome};
    use crate::tool::todo::{
        METADATA_ARGS_DIGEST, METADATA_REPRESENTATION, METADATA_STATE_REVISION,
        REPRESENTATION_FULL, REPRESENTATION_RECEIPT,
    };
    use serde_json::json;

    fn task(subject: &str) -> Task {
        Task::builder()
            .subject(subject)
            .description(subject)
            .build()
    }

    fn receipt(tool_call_id: &str, revision: u64, rendered: &str) -> ToolResultBlock {
        let mut metadata = JsonMap::new();
        metadata.insert(
            METADATA_STATE_KEY.to_string(),
            json!(STATE_KEY_TASKS_CONTEXT),
        );
        metadata.insert(METADATA_STATE_REVISION.to_string(), json!(revision));
        metadata.insert(
            METADATA_REPRESENTATION.to_string(),
            json!(REPRESENTATION_FULL),
        );
        ToolResultBlock {
            id: Some(tool_call_id.to_string()),
            name: Some("todo_write".to_string()),
            output: vec![ContentBlock::Text(TextBlock::new(rendered))],
            metadata,
            state: crate::message::ToolResultState::Success,
        }
    }

    fn short_receipt(tool_call_id: &str, revision: u64, digest: &str) -> ToolResultBlock {
        let mut metadata = JsonMap::new();
        metadata.insert(
            METADATA_STATE_KEY.to_string(),
            json!(STATE_KEY_TASKS_CONTEXT),
        );
        metadata.insert(METADATA_STATE_REVISION.to_string(), json!(revision));
        metadata.insert(
            METADATA_REPRESENTATION.to_string(),
            json!(REPRESENTATION_RECEIPT),
        );
        metadata.insert(METADATA_ARGS_DIGEST.to_string(), json!(digest));
        ToolResultBlock {
            id: Some(tool_call_id.to_string()),
            name: Some("todo_write".to_string()),
            output: vec![ContentBlock::Text(TextBlock::new(format!(
                "Todo list updated (revision {revision}; 1 open)."
            )))],
            metadata,
            state: crate::message::ToolResultState::Success,
        }
    }

    fn todo_call(tool_call_id: &str, todos: serde_json::Value) -> Msg {
        let mut input = JsonMap::new();
        input.insert("todos".to_string(), todos);
        Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
            tool_call_id,
            "todo_write",
            input,
        ))])
    }

    fn pending_todos(subject: &str) -> serde_json::Value {
        json!([{"content": subject, "status": "pending"}])
    }

    fn state_with(subject: &str) -> TaskContextState {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task(subject)], 0).unwrap();
        state
    }

    fn tool_results(message: &Msg) -> Vec<&ToolResultBlock> {
        message
            .content()
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_receipt_in_history_keeps_the_projection_off_the_todo_list() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let rendered = render(state.tasks());
        let input = vec![
            Msg::user("plan"),
            Msg::tool_blocks(vec![receipt("t1", 1, "1 open todo(s):\n- [ ] step two")]),
            Msg::tool_blocks(vec![receipt("t2", state.revision(), &rendered)]),
        ];
        // The receipts are the todo list: nothing is rewritten and no second copy is
        // appended, so a task switch cannot leave two lists that disagree.
        assert_eq!(project_all(input.clone(), &state), input);
    }

    #[test]
    fn a_history_without_any_receipt_gets_one_stand_in_list() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let out = project_all(vec![Msg::user("plan")], &state);
        assert_eq!(out.len(), 2);
        let text = out[1].text_content();
        assert!(
            text.starts_with(&format!("<TASK_STATE revision=\"{}\">\n", state.revision())),
            "{text}"
        );
        assert!(text.contains("Current todo status"), "{text}");
        assert!(text.contains("- [ ]step one"), "{text}");
    }

    #[test]
    fn a_compaction_snapshot_suppresses_the_stand_in_list() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let snapshot = snapshot_message(&state).expect("snapshot");
        let input = vec![Msg::system("summary"), snapshot, Msg::user("go")];
        assert_eq!(project_all(input.clone(), &state), input);
    }

    #[test]
    fn a_snapshot_is_durable_and_carries_the_todo_list() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let snapshot = snapshot_message(&state).expect("snapshot");
        assert_eq!(snapshot.role(), MsgRole::User);
        assert_eq!(snapshot.name(), Some("system"));
        assert_eq!(snapshot.metadata.get(Msg::METADATA_SYNTHETIC), None);
        assert_eq!(
            snapshot
                .metadata
                .get(Msg::METADATA_REMINDER_KIND)
                .and_then(|v| v.as_str()),
            Some(TASK_STATE_SNAPSHOT_KIND)
        );
        let text = snapshot.text_content();
        assert!(
            text.starts_with(&format!(
                "<TASK_STATE revision=\"{}\" snapshot=\"compaction\">",
                state.revision()
            )),
            "{text}"
        );
        assert!(text.contains("- [ ]step one"), "{text}");
        assert!(
            text.contains("later todo_write receipts supersede this snapshot"),
            "{text}"
        );
        assert!(snapshot_message(&TaskContextState::new()).is_none());
    }

    #[test]
    fn historical_receipts_and_the_live_receipt_are_kept_verbatim() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let rendered = render(state.tasks());
        let input = vec![
            Msg::user("plan"),
            Msg::tool_blocks(vec![receipt("t1", 1, "1 open todo(s):\n- [ ] step two")]),
            Msg::tool_blocks(vec![receipt("t2", state.revision(), &rendered)]),
        ];
        let out = project_all(input, &state);
        assert_eq!(out.len(), 3);

        let historical = tool_results(&out[1]);
        assert_eq!(
            historical[0].text_content(),
            "1 open todo(s):\n- [ ] step two"
        );
        assert_eq!(historical[0].id.as_deref(), Some("t1"));
        assert_eq!(historical[0].name.as_deref(), Some("todo_write"));
        assert_eq!(
            historical[0]
                .metadata
                .get(METADATA_REPRESENTATION)
                .and_then(|v| v.as_str()),
            Some(REPRESENTATION_FULL)
        );

        let live = tool_results(&out[2]);
        assert_eq!(live[0].text_content(), rendered);
    }

    #[test]
    fn task_state_renders_scope_requirements_and_verifications() {
        let mut state = TaskContextState::new();
        state
            .begin_task(
                TaskScope::new("task-1", "ship & verify <it>", "user message 1").unwrap(),
                0,
            )
            .unwrap();
        let revision = state.revision();
        state.set_subject_version("v1", revision).unwrap();
        let id = state
            .propose(
                RequirementKind::AcceptanceCriterion,
                "suite is green",
                "user message 2",
            )
            .unwrap();
        let revision = state.revision();
        state
            .decide(
                &id,
                RequirementStatus::Confirmed,
                RequirementDecision::new(RequirementAuthority::User, "user message 2").unwrap(),
                revision,
            )
            .unwrap();
        let revision = state.revision();
        let report = TaskVerification::new(
            "ver-1",
            id.clone(),
            "call-1",
            "cargo test",
            VerificationOutcome::Passed,
            "all green",
            state.evidence_binding().unwrap(),
            1,
        )
        .unwrap();
        state.record_verification(report, revision).unwrap();

        let out = project(Vec::new(), &state, true, true);
        assert_eq!(out.len(), 1);
        let text = out[0].text_content();
        assert!(
            text.starts_with(&format!("<TASK_STATE revision=\"{}\">\n", state.revision())),
            "{text}"
        );
        assert!(
            text.contains(
                "Task: task-1\nObjective: ship &amp; verify &lt;it&gt;\nObjective source: user \
                 message 1\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\n<REQUIREMENTS>\nCANDIDATE = unconfirmed proposal; CONFIRMED = authorized \
                 requirement, not verified satisfaction; REJECTED = inactive. Proposed source \
                 references are unverified.\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "{id} | ACCEPTANCE_CRITERION | CONFIRMED | suite is green\nProposed source: user \
                 message 2\nDecision: USER | user message 2\n"
            )),
            "{text}"
        );
        assert!(
            text.contains(
                "\n<VERIFICATION>\nThese are bounded checks, not an overall task completion \
                 verdict. STALE evidence must not be used for current acceptance.\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "{id} | PASSED | verifier=cargo test | evidence=verification_ver-1 | \
                 action=call-1\nChecked version: v1\nReason: all green\n"
            )),
            "{text}"
        );
        assert!(text.ends_with("\n</TASK_STATE>"), "{text}");
    }

    #[test]
    fn evidence_from_another_subject_renders_as_stale() {
        let mut state = TaskContextState::new();
        state
            .begin_task(
                TaskScope::new("task-1", "ship it", "user message 1").unwrap(),
                0,
            )
            .unwrap();
        let revision = state.revision();
        state.set_subject_version("v1", revision).unwrap();
        let id = state
            .propose(
                RequirementKind::AcceptanceCriterion,
                "suite is green",
                "user message 2",
            )
            .unwrap();
        let revision = state.revision();
        state
            .decide(
                &id,
                RequirementStatus::Confirmed,
                RequirementDecision::new(RequirementAuthority::Caller, "ticket-7").unwrap(),
                revision,
            )
            .unwrap();
        let revision = state.revision();
        let report = TaskVerification::new(
            "ver-1",
            id.clone(),
            "call-1",
            "cargo test",
            VerificationOutcome::Passed,
            "all green",
            state.evidence_binding().unwrap(),
            1,
        )
        .unwrap();
        state.record_verification(report, revision).unwrap();
        // The workspace changed after the check: the evidence is no longer current.
        let revision = state.revision();
        state.invalidate_subject(revision).unwrap();

        let out = project(Vec::new(), &state, true, true);
        let text = out[0].text_content();
        assert!(
            text.contains(&format!(
                "{id} | STALE | verifier=cargo test | evidence=verification_ver-1 | \
                 action=call-1\n"
            )),
            "{text}"
        );
        assert!(!text.contains("| PASSED |"), "{text}");
    }

    #[test]
    fn an_existing_task_state_reminder_is_dropped_instead_of_duplicated() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let rendered = render(state.tasks());
        let mut metadata = JsonMap::new();
        metadata.insert(Msg::METADATA_SYNTHETIC.to_string(), json!(true));
        metadata.insert(
            Msg::METADATA_REMINDER_KIND.to_string(),
            json!(TASK_STATE_REMINDER_KIND),
        );
        let previous = Msg::builder()
            .id(TASK_STATE_MESSAGE_ID)
            .role(MsgRole::User)
            .name("system")
            .text_content("<TASK_STATE revision=\"0\">stale</TASK_STATE>")
            .metadata(metadata)
            .build();

        let input = vec![
            previous,
            Msg::tool_blocks(vec![receipt("t1", state.revision(), &rendered)]),
        ];
        let out = project_all(input, &state);
        assert_eq!(out.len(), 1);
        assert!(out
            .iter()
            .all(|message| message.id() != TASK_STATE_MESSAGE_ID));
        assert_eq!(tool_results(&out[0]).len(), 1);
    }

    #[test]
    fn an_empty_state_leaves_the_history_untouched() {
        let state = TaskContextState::new();
        let input = vec![Msg::user("hi"), Msg::assistant("hello")];
        let out = project_all(input.clone(), &state);
        assert_eq!(out, input);
    }

    #[test]
    fn a_short_receipt_with_its_paired_call_keeps_the_projection_off_the_todo_list() {
        let state = state_with("step one");
        let todos = pending_todos("step one");
        let digest = args_digest(&todos).unwrap();
        let input = vec![
            Msg::user("plan"),
            todo_call("t1", todos),
            Msg::tool_blocks(vec![short_receipt("t1", state.revision(), &digest)]),
        ];
        assert_eq!(project_all(input.clone(), &state), input);
    }

    #[test]
    fn a_short_receipt_without_its_paired_call_rebuilds_the_tail_task_state() {
        let state = state_with("step one");
        let digest = args_digest(&pending_todos("step one")).unwrap();
        let receipt_message =
            Msg::tool_blocks(vec![short_receipt("t1", state.revision(), &digest)]);
        let input = vec![Msg::user("plan"), receipt_message.clone()];

        let out = project_all(input, &state);

        assert_eq!(out.len(), 3);
        // Append-only: the history is byte-for-byte unchanged.
        assert_eq!(out[1], receipt_message);
        let tail = out[2].text_content();
        assert!(
            tail.starts_with(&format!("<TASK_STATE revision=\"{}\">\n", state.revision())),
            "{tail}"
        );
        assert!(tail.contains("Current todo status"), "{tail}");
        assert!(tail.contains("- [ ]step one"), "{tail}");
    }

    #[test]
    fn an_out_of_band_update_rebuilds_the_tail_task_state() {
        let mut state = state_with("step one");
        let todos = pending_todos("step one");
        let digest = args_digest(&todos).unwrap();
        let receipt_message =
            Msg::tool_blocks(vec![short_receipt("t1", state.revision(), &digest)]);
        let input = vec![
            Msg::user("plan"),
            todo_call("t1", todos),
            receipt_message.clone(),
        ];
        // The model never saw this write: state moved on through another writer.
        let revision = state.revision();
        state
            .replace_tasks(vec![task("step two")], revision)
            .unwrap();

        let out = project_all(input.clone(), &state);

        assert_eq!(out.len(), input.len() + 1);
        assert_eq!(&out[..input.len()], &input[..]);
        let tail = out.last().unwrap().text_content();
        assert!(
            tail.starts_with(&format!("<TASK_STATE revision=\"{}\">\n", state.revision())),
            "{tail}"
        );
        assert!(tail.contains("- [ ]step two"), "{tail}");
    }

    #[test]
    fn a_pair_with_different_arguments_rebuilds_the_tail_task_state() {
        let state = state_with("step one");
        let issued = pending_todos("step one");
        let digest = args_digest(&issued).unwrap();
        let input = vec![
            Msg::user("plan"),
            // The model replayed a different list than the receipt was issued for.
            todo_call("t1", pending_todos("step two")),
            Msg::tool_blocks(vec![short_receipt("t1", state.revision(), &digest)]),
        ];

        let out = project_all(input, &state);

        assert_eq!(out.len(), 4);
        assert!(out[3].text_content().contains("Current todo status"));
    }

    #[test]
    fn raw_arguments_disagreeing_with_the_receipt_digest_rebuild_the_tail_task_state() {
        let state = state_with("step one");
        let todos = pending_todos("step one");
        let digest = args_digest(&todos).unwrap();
        let mut input_args = JsonMap::new();
        input_args.insert("todos".to_string(), todos);
        let mut call = ToolUseBlock::new("t1", "todo_write", input_args);
        // Parsed input matches, but the raw streamed JSON carries a different list.
        call.content = Some(json!({"todos": pending_todos("step two")}).to_string());
        let input = vec![
            Msg::assistant_blocks(vec![ContentBlock::ToolUse(call)]),
            Msg::tool_blocks(vec![short_receipt("t1", state.revision(), &digest)]),
        ];

        let out = project_all(input, &state);

        assert_eq!(out.len(), 3);
        assert!(out[2].text_content().contains("Current todo status"));
    }

    #[test]
    fn an_errored_receipt_rebuilds_the_tail_task_state() {
        let state = state_with("step one");
        let todos = pending_todos("step one");
        let digest = args_digest(&todos).unwrap();
        let mut receipt = short_receipt("t1", state.revision(), &digest);
        receipt.state = crate::message::ToolResultState::Error;
        let input = vec![todo_call("t1", todos), Msg::tool_blocks(vec![receipt])];

        let out = project_all(input, &state);

        assert_eq!(out.len(), 3);
        assert!(out[2].text_content().contains("Current todo status"));
    }

    #[test]
    fn a_cleared_list_is_visible_only_when_its_empty_receipt_is_paired() {
        let mut state = TaskContextState::new();
        state.replace_tasks(vec![task("step one")], 0).unwrap();
        let revision = state.revision();
        state.replace_tasks(Vec::new(), revision).unwrap();
        let cleared = json!([]);
        let digest = args_digest(&cleared).unwrap();
        let receipt_message =
            Msg::tool_blocks(vec![short_receipt("t1", state.revision(), &digest)]);
        let paired = vec![todo_call("t1", cleared), receipt_message.clone()];
        assert_eq!(project_all(paired.clone(), &state), paired);

        // Without the paired call, the cleared state has to be rebuilt at the tail.
        let unpaired = vec![receipt_message];
        let out = project_all(unpaired, &state);
        assert_eq!(out.len(), 2);
        let tail = out[1].text_content();
        assert!(
            tail.starts_with(&format!("<TASK_STATE revision=\"{}\">\n", state.revision())),
            "{tail}"
        );
        assert!(tail.contains("Todo list cleared (0 items)."), "{tail}");
    }

    #[test]
    fn a_stale_legacy_full_receipt_rebuilds_the_tail_task_state() {
        let state = state_with("step one");
        let stale = render(&[task("step two")]);
        let input = vec![
            Msg::user("plan"),
            Msg::tool_blocks(vec![receipt("t1", state.revision(), &stale)]),
        ];

        let out = project_all(input, &state);

        assert_eq!(out.len(), 3);
        assert!(out[2].text_content().contains("- [ ]step one"));
    }
}
