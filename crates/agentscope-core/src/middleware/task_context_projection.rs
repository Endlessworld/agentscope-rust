//! Pure, transient projection of [`TaskContextState`] onto the model's message list.
//! Mirrors `io.agentscope.core.middleware.TaskContextProjection`.
//!
//! The agent's own `todo_write` receipts are the todo list. Rewriting them would invalidate the
//! provider's prompt cache, and re-rendering the same list here would show the agent two lists
//! that can disagree after a task switch. So the per-call projection carries only what no tool
//! receipt carries — requirements, bounded verification results and the task scope — and stands
//! in for the todo list *only* when the history lost every receipt.
//!
//! [`snapshot_message`] is the one durable form: it is written into the replacement history
//! once, when a conversation is compacted, because the summary may restate or drop the todo
//! list and the receipts it replaced are gone. It is not synthetic, so it stays in history.
//!
//! The transient message is *never* appended to durable conversation history: it is added to
//! the per-call projection only and carries
//! [`Msg::METADATA_SYNTHETIC`]/[`Msg::METADATA_REMINDER_KIND`] so a replay can drop it.

use crate::message::{ContentBlock, JsonMap, Msg, MsgRole, ToolResultBlock};
use crate::state::context::{TaskContextState, TaskScope};
use crate::state::requirement::TaskRequirement;
use crate::tool::todo::{render, METADATA_STATE_KEY, STATE_KEY_TASKS_CONTEXT};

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
    // The todo list belongs to `todo_write` (or to the snapshot written at compaction).
    // Rendering it again here would put two lists in one context, and after a task switch
    // the older one is still in the history. Only a history that lost both gets a stand-in.
    let stand_in_todos = !state.tasks().is_empty() && !carries_todo_state(&messages);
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

/// Whether the history already carries the todo list (a receipt or a compaction snapshot).
fn carries_todo_state(messages: &[Msg]) -> bool {
    messages.iter().any(|message| {
        is_snapshot(message)
            || message.content().iter().any(|block| match block {
                ContentBlock::ToolResult(result) => tracked(result),
                _ => false,
            })
    })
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
        METADATA_REPRESENTATION, METADATA_STATE_REVISION, REPRESENTATION_FULL,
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
}
