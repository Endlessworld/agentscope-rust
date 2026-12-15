//! Middleware layer for intercepting agent execution.
//! Mirrors `io.agentscope.core.middleware`.
//!
//! # HARD CONSTRAINT — prompt-cache safety
//!
//! Providers cache a request as its **longest common token prefix**. A middleware that
//! rewrites, reorders, inserts into, or drops a message that is already part of the
//! conversation prefix invalidates every cached token after the mutation point; touching
//! `messages[0]` (the system prompt) invalidates the whole request. Violating this silently
//! multiplies prefill cost and latency on every step.
//!
//! Rules, in priority order:
//! 1. Evolving runtime state (todo list, subagent board, team membership, failure hints,
//!    task deliveries, …) MUST be appended at the **tail** via [`append_state_reminder`].
//! 2. Messages that were already sent MUST stay byte-identical across consecutive
//!    requests. The system prompt in particular is never rebuilt per step.
//! 3. Only genuinely budget-driven rewrites (compaction, tool-result eviction) may modify
//!    history, and each one is a deliberate, one-off cache reset.
//!
//! When in doubt: append, never edit.

use crate::message::{JsonMap, Msg, MsgRole};

pub mod active_points;
pub mod final_answer;
pub mod final_answer_filter;
pub mod final_answer_gate;
pub mod input;
pub mod input_dedup;
pub mod middleware;
pub mod repeated_failure_guard;
pub mod task_context_projection;

pub use active_points::ActivePointsResolver;
pub use final_answer::{FinalAnswerDecision, FinalAnswerInput, FinishReason};
pub use final_answer_filter::FinalAnswerFilterMiddleware;
pub use final_answer_gate::{
    append_pending_retry, is_gate_error, observe_rejected, pending_transcript, retries_honored,
    retry_event, reviewing_event, FinalAnswerGate, FinalAnswerVerdict, MAX_FINAL_ANSWER_RETRIES,
    REJECTED_EVENT, RETRY_EVENT, REVIEWING_EVENT,
};
pub use input::{
    ActingInput, ActingResultsHandle, ActingResultsSnapshot, AgentInput, EventStream,
    HistoryCompaction, ModelCallInput, ReasoningInput,
};
pub use input_dedup::{dedup_input, InputDedupMiddleware, INPUT_DEDUP_ORDER};
pub use middleware::{ExtensionPoint, Middleware, MiddlewareChain, Next, PointParticipants};
pub use repeated_failure_guard::{RepeatedFailureGuard, METADATA_REMINDER_KIND, REMINDER_KIND};
pub use task_context_projection::{
    project, project_all, snapshot_message, TASK_CONTEXT_STATE_CONTEXT_KEY, TASK_STATE_MESSAGE_ID,
    TASK_STATE_REMINDER_KIND, TASK_STATE_SNAPSHOT_KIND, TASK_STATE_SNAPSHOT_MESSAGE_ID,
};

/// Appends a transient state reminder at the **tail** of the request.
///
/// This is the only sanctioned way for a middleware to surface evolving runtime state
/// (todo list, subagent board, team membership, deliveries, failure hints, …) without
/// breaking the provider prompt cache: the already-sent prefix stays byte-identical and
/// only new trailing tokens are added (see the module docs for the full constraint).
///
/// The reminder is a `User` / `name="system"` message carrying
/// [`Msg::METADATA_SYNTHETIC`] and [`Msg::METADATA_REMINDER_KIND`] = `kind`, so compaction
/// and projections can recognize (and drop) it. It is **not** written into `AgentState`:
/// the next request recomputes it from live state instead of replaying a stale copy.
///
/// # Example
///
/// ```ignore
/// let messages = append_state_reminder(messages, "team_state", team_section);
/// ```
pub fn append_state_reminder(messages: Vec<Msg>, kind: &str, text: impl Into<String>) -> Vec<Msg> {
    let text = text.into();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return messages;
    }
    let mut metadata = JsonMap::new();
    metadata.insert(
        Msg::METADATA_SYNTHETIC.to_string(),
        serde_json::Value::Bool(true),
    );
    metadata.insert(
        Msg::METADATA_REMINDER_KIND.to_string(),
        serde_json::Value::String(kind.to_string()),
    );
    let mut messages = messages;
    messages.push(
        Msg::builder()
            .role(MsgRole::User)
            .name("system")
            .text_content(format!("<system-reminder>\n{trimmed}\n</system-reminder>"))
            .metadata(metadata)
            .build(),
    );
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder_kind(message: &Msg) -> Option<&str> {
        message
            .metadata
            .get(Msg::METADATA_REMINDER_KIND)
            .and_then(|value| value.as_str())
    }

    #[test]
    fn a_state_reminder_is_append_only() {
        let original = vec![Msg::system("base prompt"), Msg::user("hi")];
        let out = append_state_reminder(original.clone(), "team_state", "## Team\n- alice");

        assert_eq!(out.len(), original.len() + 1);
        // The cached prefix must stay byte-identical: same id, role, and text.
        for (before, after) in original.iter().zip(out.iter()) {
            assert_eq!(before.id(), after.id());
            assert_eq!(before.role(), after.role());
            assert_eq!(before.text_content(), after.text_content());
        }

        let reminder = out.last().unwrap();
        assert_eq!(reminder.role(), MsgRole::User);
        assert_eq!(reminder.name(), Some("system"));
        assert_eq!(reminder_kind(reminder), Some("team_state"));
        assert_eq!(
            reminder.metadata.get(Msg::METADATA_SYNTHETIC),
            Some(&serde_json::Value::Bool(true))
        );
        let text = reminder.text_content();
        assert!(text.starts_with("<system-reminder>\n## Team"), "{text}");
        assert!(text.ends_with("</system-reminder>"), "{text}");
    }

    #[test]
    fn a_blank_state_reminder_is_a_no_op() {
        let original = vec![Msg::system("base prompt")];
        let out = append_state_reminder(original, "team_state", "   \n\t");
        assert_eq!(out.len(), 1);
    }
}
