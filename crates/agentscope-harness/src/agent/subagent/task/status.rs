//! Lifecycle status of a background subagent task, mirroring `TaskStatus`.

use serde::{Deserialize, Serialize};

/// Lifecycle status of a background subagent task. Terminal statuses will never change,
/// so status checks can be skipped for finished tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    /// Cancellation was requested. The underlying execution may still be unwinding, so this is
    /// terminal for observation but not a promise that resources were released.
    Cancelled,
    /// A run that stopped without producing an outcome while its work was worth keeping: the
    /// owner process died, or the owning session was stopped, and the record (plus the child's
    /// own journal) is intact. Unlike [`TaskStatus::Cancelled`] this is **not** terminal: a host
    /// that takes the record over resumes the turn instead of reporting a failure.
    Interrupted,
}

impl TaskStatus {
    /// Whether this status represents a final state that will never change.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }

    /// Whether a record in this state is a candidate for a host-driven resume.
    ///
    /// `Running` is included on purpose: after a crash the record still says `Running` until a
    /// host settles it, and that is exactly when the resume has to be possible.
    pub fn is_resumable(self) -> bool {
        matches!(
            self,
            TaskStatus::Pending | TaskStatus::Running | TaskStatus::Interrupted
        )
    }

    /// Human-readable name (e.g. `"Running"`).
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Pending => "Pending",
            TaskStatus::Running => "Running",
            TaskStatus::Completed => "Completed",
            TaskStatus::Failed => "Failed",
            TaskStatus::Cancelled => "Cancelled",
            TaskStatus::Interrupted => "Interrupted",
        }
    }
}
