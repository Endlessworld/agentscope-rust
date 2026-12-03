//! The job surface: the child turns delegations started, seen from their parent.
//!
//! A job is not a record of its own. It is one delegation record (keyed by the hash of the
//! request id that registered it) joined with the child turn that record froze: the parent, the
//! status, the cancellation request and the times all come from facts the delegation already
//! wrote. That is what makes a replay of the same dispatch the same job instead of a second one.
//!
//! Starting a job is a delegation, not a command. The one control surface a job exposes carries
//! the commands an operator sends to its child turn: cancel, steer, enqueue a follow-up turn and
//! interrupt the running one, mirroring the Java `JobCommand` actions.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::json;
use crate::types::{DelegationLink, DelegationParent, ThreadKey, TurnStatus};
use crate::{DurableError, Result};

/// One delegated child turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
    /// The delegation's identity: the hash of the request id that registered it, which is also
    /// the key its record is stored under. The same dispatch always names the same job.
    pub job_id: String,
    /// The parent tool call: its thread, turn and execution id.
    pub parent: DelegationParent,
    /// The child thread and the turn a repeated dispatch is deduplicated by.
    pub child: DelegationLink,
    pub status: TurnStatus,
    pub cancel_requested: bool,
    #[serde(default)]
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the child turn is blocked on, if it is waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Value>,
    /// The interactions the child turn is blocked on. The wait key is the interaction id.
    #[serde(default)]
    pub interaction_ids: Vec<String>,
    /// Last observed state at a deployment that owns execution; this runtime runs locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Value>,
    /// When the child turn was admitted.
    pub created_at: i64,
    /// The newest moment one of the job's own facts carries: its admission, or the latest run,
    /// step or model call it observed.
    pub updated_at: i64,
}

impl JobView {
    /// The child turn a repeat dispatch must name to be this job rather than a new one.
    pub fn child_turn_id(&self) -> &str {
        &self.child.turn_id
    }
}

/// Which jobs a listing asks for, inside the session it is scoped to.
#[derive(Debug, Clone, Default)]
pub struct JobFilter {
    /// Only jobs whose parent tool call ran in this thread.
    pub parent: Option<ThreadKey>,
    /// Only jobs whose child turn is in this status.
    pub status: Option<TurnStatus>,
}

impl JobFilter {
    pub fn matches(&self, job: &JobView) -> bool {
        self.parent
            .as_ref()
            .is_none_or(|parent| job.parent.thread == *parent)
            && self.status.is_none_or(|status| job.status == status)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobPage {
    pub items: Vec<JobView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// What a job command asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobAction {
    /// Stop the child turn.
    Cancel,
    /// Fold input into the turn a worker is executing.
    Steer,
    /// Queue a follow-up turn on the child thread.
    Enqueue,
    /// Stop the active turn and queue its replacement input in one command.
    Interrupt,
}

/// A control request addressed to one job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCommand {
    pub job_id: String,
    pub request_id: String,
    pub action: JobAction,
    /// The turn the command targets. Steer and interrupt require it; enqueue starts its own.
    ///
    /// Written even when absent: the Java record serializes nulls and the `durable.v1` schema
    /// requires both keys on every command.
    #[serde(default)]
    pub turn_id: Option<String>,
    /// The input the action carries. Every action except cancel requires it.
    #[serde(default)]
    pub input: Option<Value>,
}

/// Command identities this surface derives carry this prefix, so they cannot be mistaken for a
/// caller-chosen request id.
const CANCEL_ID_PREFIX: &str = "job-cancel:";

impl JobCommand {
    /// Cancels `job_id` under an identity derived from the job itself.
    ///
    /// The identity is what makes a repeat a replay: the second cancel names the same request the
    /// first one wrote, so the backend answers the recorded receipt and records nothing new.
    pub fn cancel(job_id: impl Into<String>) -> Result<Self> {
        let job_id = job_id.into();
        json::text(&job_id, "jobId")?;
        Ok(Self {
            request_id: format!("{CANCEL_ID_PREFIX}{job_id}"),
            job_id,
            action: JobAction::Cancel,
            turn_id: None,
            input: None,
        })
    }

    /// The shape Java's `JobCommand` constructor enforces: what each action must and must not
    /// carry, so a malformed command is refused before it reaches the store.
    pub fn validate(&self) -> Result<()> {
        json::text(&self.job_id, "jobId")?;
        json::text(&self.request_id, "requestId")?;
        if let Some(turn_id) = &self.turn_id {
            json::text(turn_id, "turnId")?;
        }
        let carries_input = self.input.is_some();
        if self.action == JobAction::Cancel && carries_input {
            return Err(DurableError::invalid(
                "Invalid job command: cancel carries no input",
            ));
        }
        if self.action != JobAction::Cancel && !carries_input {
            return Err(DurableError::invalid(
                "Invalid job command: action requires input",
            ));
        }
        match self.action {
            JobAction::Steer | JobAction::Interrupt if self.turn_id.is_none() => Err(
                DurableError::invalid("Invalid job command: action requires a turn id"),
            ),
            JobAction::Enqueue if self.turn_id.is_some() => Err(DurableError::invalid(
                "Invalid job command: enqueue starts its own turn",
            )),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SessionKey;

    fn command(action: JobAction) -> JobCommand {
        JobCommand {
            job_id: "job-1".to_string(),
            request_id: "request-1".to_string(),
            action,
            turn_id: None,
            input: None,
        }
    }

    fn view() -> JobView {
        let session = SessionKey::new("ns", "s1").expect("session key");
        let parent = ThreadKey::new(session.clone(), "main").expect("parent thread");
        let child = ThreadKey::new(session, "child").expect("child thread");
        JobView {
            job_id: "job-1".to_string(),
            parent: DelegationParent {
                thread: parent,
                turn_id: "turn-1".to_string(),
                execution_id: "exec-1".to_string(),
                origin: None,
            },
            child: DelegationLink {
                thread: child,
                turn_id: "turn-2".to_string(),
            },
            status: TurnStatus::Queued,
            cancel_requested: false,
            output: Value::Null,
            error: None,
            waiting: None,
            interaction_ids: Vec::new(),
            remote: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn every_action_is_named_the_way_the_java_surface_names_it() {
        for (action, name) in [
            (JobAction::Cancel, "CANCEL"),
            (JobAction::Steer, "STEER"),
            (JobAction::Enqueue, "ENQUEUE"),
            (JobAction::Interrupt, "INTERRUPT"),
        ] {
            assert_eq!(
                serde_json::to_value(action).expect("serialize"),
                serde_json::json!(name)
            );
            let parsed: JobAction =
                serde_json::from_value(serde_json::json!(name)).expect("deserialize the Java name");
            assert_eq!(parsed, action);
        }
    }

    #[test]
    fn a_cancel_carries_no_input() {
        let mut cancel = command(JobAction::Cancel);
        cancel.validate().expect("a bare cancel is valid");
        cancel.input = Some(serde_json::json!({ "content": [] }));
        assert_eq!(
            cancel
                .validate()
                .expect_err("cancel must not carry input")
                .code(),
            crate::ErrorCode::Invalid
        );
    }

    #[test]
    fn steer_and_interrupt_must_name_their_turn() {
        for action in [JobAction::Steer, JobAction::Interrupt] {
            let mut targeted = command(action);
            targeted.input = Some(serde_json::json!({ "content": [] }));
            targeted.turn_id = Some("turn-1".to_string());
            targeted.validate().expect("a targeted command is valid");
            targeted.turn_id = None;
            assert_eq!(
                targeted.validate().expect_err("a turn is required").code(),
                crate::ErrorCode::Invalid
            );
        }
    }

    #[test]
    fn enqueue_starts_its_own_turn() {
        let mut enqueue = command(JobAction::Enqueue);
        enqueue.input = Some(serde_json::json!({ "content": [] }));
        enqueue.validate().expect("a bare enqueue is valid");
        enqueue.turn_id = Some("turn-1".to_string());
        assert_eq!(
            enqueue
                .validate()
                .expect_err("enqueue names no turn")
                .code(),
            crate::ErrorCode::Invalid
        );
    }

    #[test]
    fn a_cancel_derived_from_the_job_replays_under_the_same_identity() {
        let first = JobCommand::cancel("job-1").expect("cancel");
        let second = JobCommand::cancel("job-1").expect("cancel");
        assert_eq!(first, second, "the same job names the same cancel");
        assert_eq!(first.action, JobAction::Cancel);
        assert_eq!(first.request_id, "job-cancel:job-1");
        assert!(first.turn_id.is_none() && first.input.is_none());
        first.validate().expect("a derived cancel is valid");
    }

    #[test]
    fn a_view_defaults_to_no_waiting_interactions_or_remote_progress() {
        let view = view();
        let value = serde_json::to_value(&view).expect("serialize");
        assert_eq!(value["interactionIds"], serde_json::json!([]));
        assert!(value.get("waiting").is_none());
        assert!(value.get("remote").is_none());
        let parsed: JobView = serde_json::from_value(value).expect("old payloads still read");
        assert_eq!(parsed, view);
    }
}
