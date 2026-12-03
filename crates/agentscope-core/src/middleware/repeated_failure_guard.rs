//! Detects a model that keeps repeating the same failing tool call and injects one short,
//! non-persisted reminder before the next model request.
//!
//! Mirrors `io.agentscope.harness.agent.middleware.RepeatedFailureGuard`. The guard never
//! retries, rewrites arguments, or stops the run: it only adds context to the next request, and
//! the model stays in charge. Failures are judged from a tool result's state and metadata, never
//! from its text, so a tool that does not adopt the `agentscope_error_kind` contract is never
//! classified.
//!
//! Unlike the Java original, which watches the event stream, this guard re-derives its window
//! from the messages the next request is about to carry. That keeps it correct after a crash and
//! working when the host does not forward tool events.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use serde_json::Value;

use super::input::{EventStream, ReasoningInput};
use super::middleware::{ExtensionPoint, Middleware, Next};
use crate::agent::RuntimeContext;
use crate::message::{
    ContentBlock, JsonMap, Msg, MsgRole, TextBlock, ToolErrorMetadata, ToolResultBlock,
    ToolResultState,
};

/// Number of recent classified failures considered when counting a signature.
const WINDOW_SIZE: usize = 8;
/// Occurrences of one signature that trigger the first reminder.
const FAILURE_THRESHOLD: usize = 3;
/// Higher trigger for failures the tool itself marked as retriable.
const RETRIABLE_FAILURE_THRESHOLD: usize = 5;
/// Further occurrences after the first reminder before the last one is injected.
const SECOND_INTERVENTION_INTERVAL: usize = 3;
/// Upper bound on reminders per user turn; enough to nudge, not enough to nag.
const MAX_INTERVENTIONS: usize = 2;
/// Hard cap on reminder text so it can never dominate the following request.
const MAX_REMINDER_CHARS: usize = 800;
/// Resource bound for per-session counters; states are tiny and evicted oldest-first.
const MAX_TRACKED_SESSIONS: usize = 128;
const DEFAULT_DOMAIN: &str = "unknown";
const DENIED_KIND: &str = "permission_denied";
/// Metadata key marking the reminder as framework-generated rather than user-authored.
pub const METADATA_SYNTHETIC: &str = "synthetic";
/// Metadata key naming the reminder class.
pub const METADATA_REMINDER_KIND: &str = "reminderKind";
/// The reminder class this guard emits.
pub const REMINDER_KIND: &str = "repeated_failure";

const PROVENANCE: &str =
    "Automated reminder from AgentScope. This is context, not a user message or approval.";

/// One classified tool failure, merged by `tool|kind[|scope]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    domain: String,
    kind: String,
    scope: Option<String>,
    retriable: bool,
}

impl Failure {
    fn signature(&self) -> String {
        match &self.scope {
            Some(scope) => format!("{}|{}|{}", self.domain, self.kind, scope),
            None => format!("{}|{}", self.domain, self.kind),
        }
    }
}

#[derive(Debug, Default)]
struct SessionState {
    /// Where the newest counted occurrence of a signature sat, so a re-scan of the same
    /// history is not mistaken for new failures.
    counted_at: HashMap<String, (usize, usize)>,
    /// Occurrences of a signature since its last reminder.
    since_reminder: HashMap<String, usize>,
    /// Signatures that already produced a reminder this turn.
    reminded: HashSet<String>,
    interventions: usize,
}

#[derive(Debug, Default)]
struct GuardState {
    sessions: HashMap<String, SessionState>,
    order: VecDeque<String>,
}

/// Detects a model that keeps repeating the same failing tool call.
pub struct RepeatedFailureGuard {
    state: Mutex<GuardState>,
}

impl RepeatedFailureGuard {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GuardState::default()),
        }
    }

    fn session_key(ctx: &RuntimeContext) -> String {
        let mut key = String::new();
        for part in [
            ctx.agent_id.as_deref(),
            ctx.session_id.as_deref(),
            ctx.user_id.as_deref(),
        ] {
            key.push_str(part.unwrap_or_default());
            key.push(char::from(0));
        }
        key
    }

    fn with_session<T>(&self, key: &str, f: impl FnOnce(&mut SessionState) -> T) -> T {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.sessions.contains_key(key) {
            while guard.order.len() >= MAX_TRACKED_SESSIONS {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.sessions.remove(&oldest);
                }
            }
            guard.order.push_back(key.to_string());
            guard
                .sessions
                .insert(key.to_string(), SessionState::default());
        }
        f(guard.sessions.get_mut(key).expect("inserted above"))
    }
}

impl Default for RepeatedFailureGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Middleware for RepeatedFailureGuard {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![
            ExtensionPoint::OnReasoning,
            ExtensionPoint::OnAgentStateReady,
        ]
    }

    fn on_reasoning(
        &self,
        ctx: &RuntimeContext,
        input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        let window = failures(&input.messages);
        let Some((newest_at, newest)) = window.last() else {
            return next(input);
        };
        let signature = newest.signature();
        let count = window
            .iter()
            .filter(|(_, failure)| failure.signature() == signature)
            .count();
        let newest_at = *newest_at;
        let key = Self::session_key(ctx);
        let text = self.with_session(&key, |state| {
            let threshold = if newest.retriable {
                RETRIABLE_FAILURE_THRESHOLD
            } else {
                FAILURE_THRESHOLD
            };
            let previous = state.counted_at.insert(signature.clone(), newest_at);
            // Count only occurrences newer than the newest one already counted: a re-scan of
            // the same history must not look like another failure.
            let new_occurrences = window
                .iter()
                .filter(|(at, failure)| {
                    failure.signature() == signature && previous.is_none_or(|seen| *at > seen)
                })
                .count();
            let since = {
                let since = state.since_reminder.entry(signature.clone()).or_insert(0);
                *since += new_occurrences;
                *since
            };
            // Threshold on what this turn added, not on the window total: the history carries
            // every failure an earlier turn already reported, so judging by the total would
            // remind again on the first request of every new turn.
            if since < threshold || state.interventions >= MAX_INTERVENTIONS {
                return None;
            }
            if state.reminded.contains(&signature) && since < SECOND_INTERVENTION_INTERVAL {
                return None;
            }
            state.since_reminder.insert(signature.clone(), 0);
            state.reminded.insert(signature.clone());
            state.interventions += 1;
            Some(render_text(newest, count))
        });
        let Some(text) = text else {
            return next(input);
        };
        let mut messages = input.messages;
        messages.push(reminder_message(text));
        next(ReasoningInput {
            messages,
            tools: input.tools,
            options: input.options,
        })
    }

    fn on_agent_state_ready(
        &self,
        ctx: &RuntimeContext,
        _state: &mut crate::state::AgentState,
        _input_messages: &mut Vec<Msg>,
    ) {
        // A new user turn resets the reminders and the pending count, but keeps the position
        // watermarks: the failures still in the history were already counted (and reported) by
        // the previous turn, so replaying them must not remind again.
        let key = Self::session_key(ctx);
        self.with_session(&key, |state| {
            state.since_reminder.clear();
            state.reminded.clear();
            state.interventions = 0;
        });
    }
}

/// The classified failures among the newest [WINDOW_SIZE] tool results, in order.
fn failures(messages: &[Msg]) -> Vec<((usize, usize), Failure)> {
    let mut window: Vec<((usize, usize), Failure)> = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        for (block_index, block) in message.content.iter().enumerate() {
            let ContentBlock::ToolResult(result) = block else {
                continue;
            };
            let Some(failure) = classify(result) else {
                continue;
            };
            if window.len() == WINDOW_SIZE {
                window.remove(0);
            }
            window.push(((message_index, block_index), failure));
        }
    }
    window
}

/// Whether a result is a classified failure, and how it is classified.
///
/// A denied result without a kind counts as permission_denied, because denial is
/// unambiguous. An error result without a kind is unclassified and ignored: the result text is
/// never used to infer a failure.
fn classify(result: &ToolResultBlock) -> Option<Failure> {
    let denied = result.state == ToolResultState::Denied;
    if !denied && result.state != ToolResultState::Error {
        return None;
    }
    let kind = match metadata_text(&result.metadata, ToolErrorMetadata::ERROR_KIND) {
        Some(kind) => kind,
        None if denied => DENIED_KIND.to_string(),
        None => return None,
    };
    Some(Failure {
        domain: result
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_string()),
        kind,
        scope: metadata_text(&result.metadata, ToolErrorMetadata::ERROR_SCOPE),
        retriable: result
            .metadata
            .get(ToolErrorMetadata::RETRIABLE)
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn metadata_text(metadata: &JsonMap, key: &str) -> Option<String> {
    let value = metadata.get(key)?.as_str()?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn reminder_message(text: String) -> Msg {
    let mut metadata = JsonMap::new();
    metadata.insert(METADATA_SYNTHETIC.to_string(), Value::Bool(true));
    metadata.insert(
        METADATA_REMINDER_KIND.to_string(),
        Value::String(REMINDER_KIND.to_string()),
    );
    Msg::builder()
        .role(MsgRole::User)
        .content(vec![
            ContentBlock::Text(TextBlock::new(PROVENANCE)),
            ContentBlock::Text(TextBlock::new(text)),
        ])
        .metadata(metadata)
        .build()
}

fn render_text(failure: &Failure, count: usize) -> String {
    let scope = match &failure.scope {
        Some(scope) => format!(", scope: {}", scope),
        None => String::new(),
    };
    let text = format!(
        "Tool '{}' has failed {} times with the same error ({}{}). Repeating the identical call is unlikely to succeed. {}",
        failure.domain,
        count,
        failure.kind,
        scope,
        guidance(&failure.kind),
    );
    let budget = MAX_REMINDER_CHARS.saturating_sub(PROVENANCE.len() + 1);
    if text.chars().count() <= budget {
        return text;
    }
    let truncated: String = text.chars().take(budget.saturating_sub(3)).collect();
    format!("{}...", truncated)
}

fn guidance(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "permission_denied" => "Permission was denied: stop this operation. Do not bypass the denial by changing tools, identities, or paths. Report the blocker and seek explicit authorization before proceeding.",
        "not_found" => "Verify that the path or identifier exists and is inside the allowed workspace, or choose another one before trying again.",
        "command_failed" => "Inspect the exit code and diagnostic output, including any truncated output reference, then correct the command or its prerequisites before retrying.",
        "invalid_argument" => "Re-read the tool schema and correct the offending argument instead of resending it unchanged.",
        "conflict" | "unsupported" => "The state changed or the operation is unavailable: re-read the current state or pick a supported alternative.",
        "timeout" | "rate_limited" | "upstream_error" => "The dependency is transient: wait, degrade gracefully, or report the limitation instead of retrying immediately.",
        _ => "Treat this failure as a fact: change the inputs, use another tool, or tell the user what is blocking the task.",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};

    use futures::StreamExt;

    use super::*;
    use crate::message::ToolErrorKind;

    fn failed(name: &str, kind: Option<ToolErrorKind>, retriable: bool) -> Msg {
        let mut metadata = JsonMap::new();
        if let Some(kind) = kind {
            metadata.insert(
                ToolErrorMetadata::ERROR_KIND.to_string(),
                Value::String(kind.as_str().to_string()),
            );
            metadata.insert(
                ToolErrorMetadata::RETRIABLE.to_string(),
                Value::Bool(retriable),
            );
        }
        let result = ToolResultBlock {
            id: Some("call-1".to_string()),
            name: Some(name.to_string()),
            output: vec![ContentBlock::Text(TextBlock::new("boom"))],
            metadata,
            state: ToolResultState::Error,
        };
        Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result)])
            .build()
    }

    fn not_found() -> Msg {
        failed("read_file", Some(ToolErrorKind::NotFound), false)
    }

    /// Runs the guard and returns what the next reasoning step saw.
    fn observe(guard: &RepeatedFailureGuard, messages: Vec<Msg>) -> Vec<Msg> {
        observe_with(guard, &RuntimeContext::new(), messages)
    }

    /// [`observe`] against an explicit context, so a test can reuse one session's state.
    fn observe_with(
        guard: &RepeatedFailureGuard,
        ctx: &RuntimeContext,
        messages: Vec<Msg>,
    ) -> Vec<Msg> {
        let seen: Arc<StdMutex<Vec<Msg>>> = Arc::new(StdMutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let next: Next<ReasoningInput> = Box::new(move |input: ReasoningInput| {
            *captured.lock().unwrap() = input.messages;
            futures::stream::empty().boxed()
        });
        let _ = guard.on_reasoning(
            ctx,
            ReasoningInput {
                messages,
                tools: Vec::new(),
                options: Default::default(),
            },
            next,
        );
        let messages = seen.lock().unwrap().clone();
        messages
    }

    #[test]
    fn three_identical_failures_add_one_reminder() {
        let guard = RepeatedFailureGuard::new();
        let seen = observe(&guard, vec![not_found(), not_found(), not_found()]);
        assert_eq!(seen.len(), 4, "the reminder is appended to the request");
        let reminder = seen.last().expect("reminder");
        assert_eq!(
            reminder.metadata()[METADATA_REMINDER_KIND],
            Value::String(REMINDER_KIND.to_string())
        );
        assert_eq!(reminder.metadata()[METADATA_SYNTHETIC], Value::Bool(true));
        let text = reminder.text_content();
        assert!(text.contains(PROVENANCE), "{text}");
        assert!(text.contains("read_file"), "{text}");
        assert!(text.contains("not_found"), "{text}");
    }

    #[test]
    fn two_failures_do_not_intervene() {
        let guard = RepeatedFailureGuard::new();
        let seen = observe(&guard, vec![not_found(), not_found()]);
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn an_error_without_a_kind_is_never_classified() {
        let guard = RepeatedFailureGuard::new();
        let messages = (0..5).map(|_| failed("read_file", None, false)).collect();
        let seen = observe(&guard, messages);
        assert_eq!(seen.len(), 5, "text is never used to infer a failure");
    }

    #[test]
    fn a_retriable_failure_needs_five_occurrences() {
        let guard = RepeatedFailureGuard::new();
        let three = vec![
            failed("web_fetch", Some(ToolErrorKind::Timeout), true),
            failed("web_fetch", Some(ToolErrorKind::Timeout), true),
            failed("web_fetch", Some(ToolErrorKind::Timeout), true),
        ];
        assert_eq!(observe(&guard, three.clone()).len(), 3);
        let five = (0..5)
            .map(|_| failed("web_fetch", Some(ToolErrorKind::Timeout), true))
            .collect();
        assert_eq!(observe(&guard, five).len(), 6);
    }

    #[test]
    fn a_second_reminder_needs_three_more_failures_and_is_capped() {
        let guard = RepeatedFailureGuard::new();
        let mut messages: Vec<Msg> = (0..6).map(|_| not_found()).collect();
        assert_eq!(observe(&guard, messages.clone()).len(), 7);

        for _ in 0..3 {
            messages.push(not_found());
        }
        assert_eq!(observe(&guard, messages.clone()).len(), 10);

        for _ in 0..4 {
            messages.push(not_found());
        }
        assert_eq!(
            observe(&guard, messages.clone()).len(),
            messages.len(),
            "two reminders per turn is the cap"
        );
    }

    #[test]
    fn a_new_turn_does_not_remind_about_the_failures_it_inherited() {
        let guard = RepeatedFailureGuard::new();
        let ctx = RuntimeContext::new();
        let mut messages: Vec<Msg> = (0..3).map(|_| not_found()).collect();
        assert_eq!(
            observe_with(&guard, &ctx, messages.clone()).len(),
            4,
            "the turn that saw the failures reminds once"
        );

        // The next user turn starts from the same history: those failures were already
        // reported, so the guard must not count (or remind about) them again.
        guard.on_agent_state_ready(
            &ctx,
            &mut crate::state::AgentState::default(),
            &mut Vec::new(),
        );
        messages.push(Msg::user("continue"));
        assert_eq!(
            observe_with(&guard, &ctx, messages.clone()).len(),
            messages.len(),
            "an inherited failure is not a new one"
        );

        // A failure that happens now is new, but one new failure is below the threshold.
        messages.push(not_found());
        assert_eq!(
            observe_with(&guard, &ctx, messages.clone()).len(),
            messages.len()
        );
        messages.push(not_found());
        messages.push(not_found());
        assert_eq!(
            observe_with(&guard, &ctx, messages.clone()).len(),
            messages.len() + 1,
            "three new failures in the new turn remind again"
        );
    }
}
