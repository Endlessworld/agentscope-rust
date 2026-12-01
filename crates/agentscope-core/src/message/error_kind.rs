//! Machine-readable classification of a tool failure.
//!
//! Mirrors `io.agentscope.core.message.{ToolErrorKind, ToolErrorMetadata}`: kinds are grouped
//! by the caller's next action rather than by exception type. They travel in a
//! [ToolResultBlock](super::ToolResultBlock)'s metadata as control-plane facts; the
//! model-visible text stays the actionable explanation.

use serde_json::Value;

use super::JsonMap;

/// Machine-readable classification of a tool failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolErrorKind {
    /// Missing, blank, out-of-range, malformed, or illegal argument.
    InvalidArgument,
    /// The target object does not exist: file, message, thread, skill, or agent.
    NotFound,
    /// The target already exists or its version conflicts with the request.
    Conflict,
    /// Policy, sandbox, path traversal, or user denial.
    PermissionDenied,
    /// The capability exists but the current environment does not support it.
    Unsupported,
    /// Missing credentials, model, workspace, or other required configuration.
    ConfigurationError,
    /// The operation exceeded its time limit.
    Timeout,
    /// The upstream service rate-limited the request.
    RateLimited,
    /// Remote 4xx/5xx, network, protocol, or response parsing failure.
    UpstreamError,
    /// Local file or storage read/write failure other than not-found/permission-denied.
    IoError,
    /// A shell command returned a non-zero exit code.
    CommandFailed,
    /// Unexpected exception or framework defect.
    InternalError,
}

impl ToolErrorKind {
    /// Every kind, in the order the Java enum declares them.
    pub const ALL: [Self; 12] = [
        Self::InvalidArgument,
        Self::NotFound,
        Self::Conflict,
        Self::PermissionDenied,
        Self::Unsupported,
        Self::ConfigurationError,
        Self::Timeout,
        Self::RateLimited,
        Self::UpstreamError,
        Self::IoError,
        Self::CommandFailed,
        Self::InternalError,
    ];

    /// The stable lowercase identifier written to `agentscope_error_kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::PermissionDenied => "permission_denied",
            Self::Unsupported => "unsupported",
            Self::ConfigurationError => "configuration_error",
            Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited",
            Self::UpstreamError => "upstream_error",
            Self::IoError => "io_error",
            Self::CommandFailed => "command_failed",
            Self::InternalError => "internal_error",
        }
    }

    /// Whether repeating the identical call may succeed.
    ///
    /// A default suggestion for `agentscope_retriable`; the framework never retries a tool on
    /// its own.
    pub fn is_retriable(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::RateLimited | Self::UpstreamError
        )
    }

    /// Resolves a metadata value back to a kind, case-insensitively.
    pub fn from_value(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str().eq_ignore_ascii_case(value))
    }
}

impl std::fmt::Display for ToolErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The metadata entries describing a tool failure.
///
/// Keys are control-plane facts and are never rendered into the model-visible output. An
/// unclassified failure writes nothing: consumers treat the absence as `unclassified` instead
/// of a placeholder value.
pub struct ToolErrorMetadata;

impl ToolErrorMetadata {
    /// Key carrying [ToolErrorKind::as_str].
    pub const ERROR_KIND: &'static str = "agentscope_error_kind";
    /// Key carrying the short, stable identifier of the failed object.
    pub const ERROR_SCOPE: &'static str = "agentscope_error_scope";
    /// Key stating whether repeating the identical call may succeed.
    pub const RETRIABLE: &'static str = "agentscope_retriable";

    /// Builds the metadata entries for `kind`.
    ///
    /// `scope` is a short identifier of the failed object (a path, host, thread or skill
    /// name); a blank scope is omitted. `retriable` overrides the kind's default suggestion.
    pub fn of(kind: ToolErrorKind, scope: Option<&str>, retriable: Option<bool>) -> JsonMap {
        let mut metadata = JsonMap::new();
        metadata.insert(
            Self::ERROR_KIND.to_string(),
            Value::String(kind.as_str().to_string()),
        );
        if let Some(scope) = scope.map(str::trim).filter(|scope| !scope.is_empty()) {
            metadata.insert(
                Self::ERROR_SCOPE.to_string(),
                Value::String(scope.to_string()),
            );
        }
        metadata.insert(
            Self::RETRIABLE.to_string(),
            Value::Bool(retriable.unwrap_or_else(|| kind.is_retriable())),
        );
        metadata
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips_through_its_value() {
        for kind in ToolErrorKind::ALL {
            assert_eq!(ToolErrorKind::from_value(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(
            ToolErrorKind::from_value("NOT_FOUND"),
            Some(ToolErrorKind::NotFound)
        );
        assert_eq!(ToolErrorKind::from_value("nope"), None);
    }

    #[test]
    fn only_transient_kinds_are_retriable_by_default() {
        let retriable: Vec<&str> = ToolErrorKind::ALL
            .into_iter()
            .filter(|kind| kind.is_retriable())
            .map(ToolErrorKind::as_str)
            .collect();
        assert_eq!(retriable, ["timeout", "rate_limited", "upstream_error"]);
    }

    #[test]
    fn metadata_carries_kind_scope_and_the_kind_default() {
        let metadata = ToolErrorMetadata::of(ToolErrorKind::NotFound, Some(" a.txt "), None);
        assert_eq!(metadata[ToolErrorMetadata::ERROR_KIND], "not_found");
        assert_eq!(metadata[ToolErrorMetadata::ERROR_SCOPE], "a.txt");
        assert_eq!(metadata[ToolErrorMetadata::RETRIABLE], false);

        let transient = ToolErrorMetadata::of(ToolErrorKind::Timeout, Some("  "), None);
        assert!(!transient.contains_key(ToolErrorMetadata::ERROR_SCOPE));
        assert_eq!(transient[ToolErrorMetadata::RETRIABLE], true);

        let overridden = ToolErrorMetadata::of(ToolErrorKind::IoError, None, Some(true));
        assert_eq!(overridden[ToolErrorMetadata::RETRIABLE], true);
    }
}
