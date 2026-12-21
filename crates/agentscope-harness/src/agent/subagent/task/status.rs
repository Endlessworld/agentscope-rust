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

    /// Parses an optional filter value into a status, rejecting unknown names.
    ///
    /// `None`, a blank value and `all` mean "no filter" (`Ok(None)`). Anything else must
    /// name a status case-insensitively; an unknown value is an error rather than a silent
    /// "no filter", so `task_list(status_filter="runing")` cannot quietly return every task.
    pub fn parse_filter(filter: Option<&str>) -> Result<Option<Self>, String> {
        let Some(raw) = filter else {
            return Ok(None);
        };
        let normalized = raw.trim().to_ascii_uppercase();
        if normalized.is_empty() || normalized == "ALL" {
            return Ok(None);
        }
        match normalized.as_str() {
            "PENDING" => Ok(Some(TaskStatus::Pending)),
            "RUNNING" => Ok(Some(TaskStatus::Running)),
            "COMPLETED" => Ok(Some(TaskStatus::Completed)),
            "FAILED" => Ok(Some(TaskStatus::Failed)),
            "CANCELLED" => Ok(Some(TaskStatus::Cancelled)),
            "INTERRUPTED" => Ok(Some(TaskStatus::Interrupted)),
            _ => Err(format!("Unknown task status filter: {raw}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_filter_accepts_known_statuses_case_insensitively() {
        assert_eq!(
            TaskStatus::parse_filter(Some("running")),
            Ok(Some(TaskStatus::Running))
        );
        assert_eq!(
            TaskStatus::parse_filter(Some("  COMPLETED ")),
            Ok(Some(TaskStatus::Completed))
        );
        assert_eq!(
            TaskStatus::parse_filter(Some("Failed")),
            Ok(Some(TaskStatus::Failed))
        );
        assert_eq!(
            TaskStatus::parse_filter(Some("cancelled")),
            Ok(Some(TaskStatus::Cancelled))
        );
        assert_eq!(
            TaskStatus::parse_filter(Some("pending")),
            Ok(Some(TaskStatus::Pending))
        );
        assert_eq!(
            TaskStatus::parse_filter(Some("interrupted")),
            Ok(Some(TaskStatus::Interrupted))
        );
    }

    #[test]
    fn parse_filter_treats_none_blank_and_all_as_no_filter() {
        assert_eq!(TaskStatus::parse_filter(None), Ok(None));
        assert_eq!(TaskStatus::parse_filter(Some("")), Ok(None));
        assert_eq!(TaskStatus::parse_filter(Some("   ")), Ok(None));
        assert_eq!(TaskStatus::parse_filter(Some("all")), Ok(None));
        assert_eq!(TaskStatus::parse_filter(Some(" ALL ")), Ok(None));
    }

    #[test]
    fn parse_filter_rejects_an_unknown_status_with_the_raw_value() {
        let err = TaskStatus::parse_filter(Some("  runing ")).unwrap_err();
        assert_eq!(err, "Unknown task status filter:   runing ");
    }
}
