//! Harness agent tools, mirroring `io.agentscope.harness.agent.tool`.
//! Registers filesystem and shell-execution tools into the core `Toolkit`.

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result;
use agentscope_core::message::JsonMap;
use agentscope_core::tool::ToolExecutionContext;

pub mod agent_generate;
pub mod agent_spawn;
pub mod artifact_delivery;
pub mod compact_context;
pub mod compact_conversation;
pub mod file_outline;
pub mod filesystem_tools;
pub mod fuzzy_text_matcher;
pub mod grep_options;
pub mod memory_get;
pub mod memory_save;
pub mod memory_search;
pub(crate) mod omitted_arg_guard;
pub mod output_compact;
pub mod plan_mode;
pub mod session_search;
pub mod shell_execute_tool;
pub mod task_tool;
pub mod team;
pub mod wait_async;
pub mod web_tools;

pub use agent_generate::AgentGenerateTool;
pub use agent_spawn::{
    AgentListTool, AgentSendTool, AgentSpawnTool, RestoredSubagent, SubagentEventSink,
    SubagentExposure, SubagentExposureSink, SubagentFrame, SubagentRuntimeHook,
};
pub use artifact_delivery::ArtifactDeliveryTool;
pub use compact_context::{CompactContextTool, COMPACT_CONTEXT_TOOL_NAME};
pub use compact_conversation::{
    parse_compact_request, CompactConversationTool, CompactRequest, COMPACT_CONVERSATION_TOOL_NAME,
    DEFAULT_KEEP_LAST, MAX_KEEP_LAST,
};
pub use filesystem_tools::FilesystemTool;
pub use fuzzy_text_matcher::{search, Level, MatchRange, SearchResult};
pub use memory_get::MemoryGetTool;
pub use memory_save::MemorySaveTool;
pub use memory_search::MemorySearchTool;
pub use output_compact::{compact_grep_like, CompactConfig, CompactReport, OUTPUT_COMPACT_ENV};
pub use plan_mode::{PlanEnterTool, PlanExitTool, PlanModeHandle, PlanWriteTool};
pub use session_search::{SessionHistoryTool, SessionListTool, SessionSearchTool};
pub use shell_execute_tool::{command_with_working_directory, ShellExecuteTool};
pub use task_tool::{TaskCancelTool, TaskListTool, TaskOutputTool, TaskTool};
pub use team::TeamTool;
pub use wait_async::WaitAsyncResultsTool;
pub use web_tools::{register_web_tools, WebFetchTool, WebSearchTool};

/// Rebuilds the caller's identity from the tool call's runtime map.
///
/// `ToolExecutionContext` hands a tool only the flat runtime map; the agent funnel writes the
/// call-scoped `sessionId` / `userId` / `agentId` there (`ReActAgent::tool_runtime`). A tool that
/// reads or writes per-identity runtime data (memory, tasks, offloaded artifacts) must rebuild
/// a [`RuntimeContext`] from those ids, otherwise the workspace namespace comes out empty and the
/// read lands on the shared root (or, worse, on an anonymous namespace the caller wrote before).
pub(crate) fn runtime_from_ctx(ctx: &ToolExecutionContext) -> RuntimeContext {
    let mut rt = RuntimeContext::default();
    if let Some(session_id) = ctx.runtime.get("sessionId").and_then(|v| v.as_str()) {
        if !session_id.trim().is_empty() {
            rt = rt.with_session_id(session_id);
        }
    }
    if let Some(user_id) = ctx.runtime.get("userId").and_then(|v| v.as_str()) {
        if !user_id.trim().is_empty() {
            rt = rt.with_user_id(user_id);
        }
    }
    if let Some(agent_id) = ctx.runtime.get("agentId").and_then(|v| v.as_str()) {
        if !agent_id.trim().is_empty() {
            rt = rt.with_agent_id(agent_id);
        }
    }
    rt
}

/// Extracts a required string argument.
pub(crate) fn str_arg(args: &JsonMap, key: &str) -> Result<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| agentscope_core::Error::Tool(format!("Missing string argument: {key}")))
}

/// Extracts an optional string argument.
pub(crate) fn opt_str_arg(args: &JsonMap, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Extracts an optional unsigned integer argument.
pub(crate) fn int_arg(args: &JsonMap, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64()).map(|u| u as usize)
}
