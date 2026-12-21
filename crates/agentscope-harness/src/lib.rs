//! AgentScope Rust - Harness
//!
//! Rust port of `io.agentscope.harness` from the agentscope-java project: enhanced agent
//! runtime with workspace context, filesystem abstraction, sandbox backends, subagent
//! orchestration, memory management and gateway.

pub mod agent;
pub mod filesystem;
pub mod tool;

/// `#[tool]` 属性宏：把普通（同步或 `async`）函数声明成 `FunctionTool`，生成的工具可直接
/// 注册到 `Toolkit`（或经 `HarnessAgentBuilder::toolkit` 注入宿主工具集）。
pub use agentscope_macros::tool;

// The context compiler is written against the core error model; re-export it so the
// `crate::Result` / `crate::Error` paths used across harness modules stay uniform.
pub use agentscope_core::error::{Error, Result};

pub use agent::{
    bridge_mcp_tools_to_toolkit, build_delivery_reminder, build_summary_message,
    build_task_summary, calculate_token, context_usage, create_completion_callback,
    deterministic_hash, filter_summary_messages, format_messages_for_summary, json_file_saver_in,
    load_from_directory, load_from_file, load_from_filesystem, parse, prune_tool_results,
    render_subagent_section, truncate_args, wire_task_completion, AgentSkill, AgentSkillBuilder,
    AgentTraceMiddleware, ArtifactDeliveryRequest, ArtifactDeliveryResult, ArtifactDeliveryTarget,
    AsyncToolMiddleware, AsyncToolRecord, AsyncToolRegistry, AtPathExpansionMiddleware,
    BackgroundTask, BusEntry, Channel, ChannelBinding, ChannelConfig, ChannelManager,
    ChannelRouter, ChannelSink, ChatUiChannel, ChatUiRequest, CompactionConfig,
    CompactionConfigBuilder, CompactionMetrics, CompactionMiddleware, CompactionMiddlewareConfig,
    CompactionStatus, ContextUsage, ConversationCompactor, DefaultAgentManager,
    DefaultSubagentMaterializer, DefaultWorkspaceSpecApplier, DeliveryReceipt, DistributedStore,
    DistributedStoreBuilder, DmScope, DockerSandbox, DockerSandboxClient,
    DynamicSubagentsMiddleware, ExecResult, Gateway, GatewayAgent, GatewayBootstrap,
    GatewayBootstrapBuilder, GatewayTurnContext, GracefulShutdownController,
    GracefulShutdownMiddleware, HarnessAgent, HarnessAgentBuilder, HarnessAgentHandle,
    HarnessGateway, HarnessPlatformTools, HarnessSkillEntry, InMemorySubagentRegistry,
    InboundMessage, InboxMiddleware, IsolationScope, JsonFileShutdownStateSaver, McpClientSource,
    McpServerConfig, McpServerRegistrar, McpToolSource, MemoryConfig, MemoryConfigBuilder,
    MemoryConsolidator, MemoryFlushManager, MemoryFlushMiddleware, MemoryMaintenanceMiddleware,
    MessageBus, MsgContext, OutboundAddress, OutboundEnvelope, Peer, PeerKind, PlanModeConfig,
    PlanModeManager, PlanModeMiddleware, PruneConfig, Registrar, RemoteAskPolicy, RouteResult,
    SendOptions, SessionFreshnessEvaluator, SessionTurnGate, ShellPathPolicy, SkillCatalog,
    SkillCurator, SkillCuratorConfig, SkillCuratorState, SkillFilter, SkillPromptBuilder,
    SkillRuntime, SkillState, StageResult, StateStoreShutdownStateSaver, SubagentDeclaration,
    SubagentEntry, SubagentFactory, SubagentMaterializer, SubagentMode, SubagentRecord,
    SubagentRegistry, SubagentWorkspaceMode, SubagentsMiddleware, TaskCompletionBridge,
    TaskCompletionCallback, TaskDelivery, TaskRecord, TaskRepository, TaskRunSpec, TaskStatus,
    ToolFilter, ToolResultEvictionConfig, ToolResultEvictionMiddleware, ToolsConfig,
    ToolsConfigLoader, TruncateArgsConfig, TruncateArgsConfigBuilder, WakeupDispatcher,
    WakeupTarget, WorkspaceAsyncToolRegistry, WorkspaceConstants, WorkspaceIndex, WorkspaceManager,
    WorkspaceMessageBus, WorkspacePathNormalizer, WorkspaceSpec, WorkspaceSpecApplier,
    WorkspaceTaskRepository, DEFAULT_SUMMARY_PROMPT, EXCLUDE_FROM_MODEL_INPUT_METADATA_KEY,
    SUBAGENTS_DIR, SUBAGENT_GLOB, SUMMARY_MSG_NAME, SUPPRESS_COMPLETION_CALLBACK,
    TOOL_ARGS_TRUNCATED_METADATA_KEY,
};
pub use filesystem::{
    validate_path, CompositeFilesystem, ExecuteResponse, FileData, FileInfo, Filesystem, GrepMatch,
    LocalFilesystem, LocalFsMode, OverlayFilesystem, RemoteFilesystem, SandboxBackedFilesystem,
    SandboxFilesystem,
};
pub use tool::{
    command_with_working_directory, compact_grep_like, AgentGenerateTool, ArtifactDeliveryTool,
    CompactConfig, CompactReport, FilesystemTool, Level, MatchRange, MemoryGetTool, MemorySaveTool,
    MemorySearchTool, SearchResult, SessionHistoryTool, SessionListTool, SessionSearchTool,
    ShellExecuteTool, TaskCancelTool, TaskListTool, TaskOutputTool, TaskTool, WebFetchTool,
    WebSearchTool, OUTPUT_COMPACT_ENV,
};
