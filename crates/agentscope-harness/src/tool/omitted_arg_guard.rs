//! Shared guard rejecting tool arguments that echo a history-compaction omission placeholder
//! back into write or shell execution tools, mirroring Java `OmittedArgGuard`.

use agentscope_core::message::{ToolErrorKind, ToolResultBlock};

use crate::agent::memory::compaction::TruncateArgsConfig;

/// Returns an `INVALID_ARGUMENT` error result when `value` contains a history-compaction
/// omission placeholder; `None` when the value is real tool input.
pub(crate) fn reject_omitted_arg_placeholder(
    value: &str,
    truncate_args_config: Option<&TruncateArgsConfig>,
    tool_name: &str,
    param_name: &str,
    error_scope: Option<&str>,
    recovery_guidance: &str,
) -> Option<ToolResultBlock> {
    if !TruncateArgsConfig::contains_omitted_arg_placeholder(value, truncate_args_config) {
        return None;
    }
    let message = format!(
        "Refusing to execute '{tool_name}': parameter '{param_name}' contains a history compaction omission placeholder instead of real input. {recovery_guidance}"
    );
    Some(
        ToolResultBlock::error(message)
            .with_error_kind(ToolErrorKind::InvalidArgument, error_scope),
    )
}
