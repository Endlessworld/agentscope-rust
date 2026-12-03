//! The job surface: the child turns delegations started, seen from their parent.
//!
//! A job is not a record of its own. It is one delegation record (keyed by the hash of the
//! request id that registered it) joined with the child turn that record froze: the parent, the
//! status, the cancellation request and the times all come from facts the delegation already
//! wrote. That is what makes a replay of the same dispatch the same job instead of a second one.
//!
//! Starting a job is a delegation, not a command. This surface therefore has exactly one control
//! — cancel — and no second way to start work.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::json;
use crate::types::{DelegationLink, DelegationParent, ThreadKey, TurnStatus};
use crate::Result;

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
    Cancel,
}

/// A control request addressed to one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCommand {
    pub job_id: String,
    pub request_id: String,
    pub action: JobAction,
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
        })
    }

    pub fn validate(&self) -> Result<()> {
        json::text(&self.job_id, "jobId")?;
        json::text(&self.request_id, "requestId")
    }
}
