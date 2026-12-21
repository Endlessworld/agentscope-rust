//! ACP CodingAgent: an ACP **agent** (server role) that wraps the core
//! [`ReActAgent`] and speaks the Agent Client Protocol over stdio.
//!
//! Mirrors the Kotlin `AgiAgent` / `AgiAgentSession` and Java
//! `HarnessCodingAgent`: handles `initialize`, session lifecycle, prompts
//! (streaming `SessionUpdate` notifications), config options, and cancellation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};

use agent_client_protocol::v1::schema::SessionForkCapabilities;
use agent_client_protocol::v1::schema::{
    AgentAuthCapabilities, AgentCapabilities, ArchiveSessionRequest, ArchiveSessionResponse,
    AuthMethod, AuthMethodTerminal, AuthState, AuthStatusCapabilities, AuthStatusRequest,
    AuthStatusResponse, AuthStatusUpdateNotification, CancelNotification, CloseSessionRequest,
    CloseSessionResponse, ContentBlock, DeleteSessionRequest, DeleteSessionResponse,
    DisableProviderRequest, DisableProviderResponse, ForkSessionRequest, ForkSessionResponse,
    Implementation, InitializeRequest, InitializeResponse, ListProvidersRequest,
    ListProvidersResponse, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    LoadSessionResponse, McpCapabilities, NewSessionRequest, NewSessionResponse,
    PromptCapabilities, PromptRequest, PromptResponse, QuotaCapabilities, QuotaPool,
    QuotaStatusRequest, QuotaStatusResponse, QuotaStatusUpdateNotification, ResumeSessionRequest,
    ResumeSessionResponse, SessionAdditionalDirectoriesCapabilities, SessionArchiveCapabilities,
    SessionArchiveFilter, SessionCapabilities, SessionCloseCapabilities, SessionDeleteCapabilities,
    SessionId, SessionInfo, SessionListCapabilities, SessionResumeCapabilities, SessionStatus,
    SessionStatusCapabilities, SessionStatusRequest, SessionStatusResponse,
    SessionSystemPromptCapabilities, SessionTitleCapabilities, SetProviderRequest,
    SetProviderResponse, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
    SetSessionModeRequest, SetSessionModeResponse, SetSessionTitleRequest, SetSessionTitleResponse,
    StopReason, SystemPrompt, SystemPromptMode, TextContent, UnarchiveSessionRequest,
    UnarchiveSessionResponse,
};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, DynConnectTo};

use agentscope_core::model::Model;
use agentscope_extensions_model::OpenAiChatModel;

use agentscope_harness::agent::context::TaskContextOptions;
use agentscope_harness::agent::{
    trigger_for_window, CompactionConfig, HarnessAgent, HarnessAgentBuilder,
    ToolResultEvictionConfig, TruncateArgsConfig,
};

use super::config::{ModeChoice, ModelChoice};
use super::elicitation::ElicitationSlot;
use super::event;
use super::provider::ProviderRegistry;
use super::session::{AcpAgentSession, AcpClientHandle};
use super::support::ClientSupport;

/// Default agent info advertised during initialization.
pub(crate) const AGENT_NAME: &str = "agentscope-coding-agent";
pub(crate) const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many per-`cwd` index agents stay cached. Each one is a full `HarnessAgent`.
const MAX_CATALOG_AGENTS: usize = 4;

/// Default model id used when `CODING_MODEL_ID` is not set.
const DEFAULT_MODEL_ID: &str = "gpt-4o";

/// Fallback context window when the selected model's window is unknown.
///
/// The trigger follows the model's own `context_window_size()` (the catalog knows e.g.
/// `opencode-go/deepseek-v4.1-flash` → 1M), so this constant only applies to adapters that
/// cannot report a window at all. `AGENTSCOPE_ACP_COMPACTION_WINDOW` overrides both, which is
/// also how a deployment caps the trigger (e.g. `256000`) to keep requests small: without it a
/// 1M-token model summarizes only at ~878k tokens.
pub const ACP_CONTEXT_WINDOW_TOKENS: usize = 256_000;

/// The explicit override window, or the fallback used when the model reports none.
pub fn compaction_window_tokens() -> usize {
    compaction_window_override().unwrap_or(ACP_CONTEXT_WINDOW_TOKENS)
}

/// The explicit `AGENTSCOPE_ACP_COMPACTION_WINDOW` override, when one was given.
fn compaction_window_override() -> Option<usize> {
    parse_compaction_window_value(
        std::env::var("AGENTSCOPE_ACP_COMPACTION_WINDOW")
            .ok()
            .as_deref(),
    )
}

/// Compaction trigger derived from the selected model's window.
///
/// `context_window_size()` is what the context compiler budgets against, so the trigger must use
/// the same number: [`trigger_for_window`] already subtracts the compiler's output reserve and
/// safety margin. A model whose window is unknown falls back to
/// [`ACP_CONTEXT_WINDOW_TOKENS`], and `AGENTSCOPE_ACP_COMPACTION_WINDOW` wins over both so a
/// deployment can still cap (or raise) the trigger explicitly.
pub fn compaction_trigger_for(model_window: usize) -> usize {
    compaction_trigger_for_window(model_window, compaction_window_override())
}

/// [`compaction_trigger_for`] without reading the environment, so it stays testable.
fn compaction_trigger_for_window(model_window: usize, explicit: Option<usize>) -> usize {
    trigger_for_window(resolve_compaction_window(model_window, explicit))
}

/// Picks the window the trigger is derived from.
fn resolve_compaction_window(model_window: usize, explicit: Option<usize>) -> usize {
    match explicit {
        Some(window) => window,
        None if model_window == 0 => ACP_CONTEXT_WINDOW_TOKENS,
        None => model_window,
    }
}

/// The window both the compaction trigger and the context compiler work from.
///
/// Public so a host that builds the trigger itself reads the same number: the
/// `AGENTSCOPE_ACP_COMPACTION_WINDOW` override wins, then the model's window, then
/// [`ACP_CONTEXT_WINDOW_TOKENS`].
pub fn compaction_context_window(model_window: usize) -> usize {
    resolve_compaction_window(model_window, compaction_window_override())
}

/// Parses the override value, keeping `None` for "no usable override".
fn parse_compaction_window_value(raw: Option<&str>) -> Option<usize> {
    raw.map(str::trim)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
}

/// Builds an [`OpenAiChatModel`] from the environment (mirrors Java `CodingAgentFactory`).
///
/// Reads `CODING_MODEL_ID` (default `gpt-4o`), `OPENAI_API_KEY` and `OPENAI_BASE_URL`.
fn build_env_model() -> Arc<dyn Model> {
    let model_id = std::env::var("CODING_MODEL_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL_ID.to_string());
    let api_key = std::env::var("OPENAI_API_KEY").ok();
    let base_url = std::env::var("OPENAI_BASE_URL").ok();
    let model =
        OpenAiChatModel::new(model_id, api_key, base_url).expect("failed to build OpenAiChatModel");
    Arc::new(model)
}

/// How long a tool call may run before the model is handed a placeholder and the call keeps
/// running in the background (`AsyncToolMiddleware`).
///
/// A coding turn regularly runs a build or a UI test for minutes. Blocking the turn on it kept
/// the next prompt queued for as long as the command ran (observed: 19 minutes).
pub const TOOL_OFFLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(240);

/// Hard ceiling for one tool execution.
///
/// Must stay above [`TOOL_OFFLOAD_TIMEOUT`]: an offloaded command keeps running in the
/// background, and core's own default (300s) would cut it there instead of letting the shell
/// `timeout` argument decide. Matches the shell tool's own maximum.
pub const TOOL_EXECUTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Applies the host-wide tool execution policy to a builder.
///
/// Without it core applies `ExecutionConfig::tool_defaults()` (300s, no retry) to every call,
/// so a shell command past that point is cancelled and reported as a tool failure no matter
/// what `timeout` the model asked for.
pub fn with_tool_execution_policy(builder: HarnessAgentBuilder) -> HarnessAgentBuilder {
    builder
        .async_tool_timeout(TOOL_OFFLOAD_TIMEOUT)
        .tool_execution_config(
            agentscope_core::model::ExecutionConfig::builder()
                .timeout(TOOL_EXECUTION_TIMEOUT)
                .max_attempts(1)
                .build(),
        )
}

/// In-dialogue compaction config shared by both ACP builders (this fallback factory and the
/// harness `acp_harness_agent` path).
///
/// Mirrors what the active `ContextPressureMiddleware` reads: the trigger comes from the model
/// window, the tail keeps the recent turns, and `truncate_args` enables the omitted-argument
/// guard so a truncated tool call is never echoed back as a literal placeholder. The
/// keep-token knobs only affect the retired `ConversationCompactor`, so they are left out.
pub fn acp_compaction_config(trigger_tokens: usize, context_window: usize) -> CompactionConfig {
    CompactionConfig::builder()
        .trigger_messages(0)
        .trigger_tokens(trigger_tokens)
        .keep_messages(6)
        .truncate_args(Some(TruncateArgsConfig::default()))
        .flush_before_compact(false)
        .offload_before_compact(false)
        .build()
        .scaled_for_window(context_window)
}

/// Tool-result eviction config shared by both ACP builders: the built-in read/search tools are
/// not exempt, so a large file read is externalized instead of staying in context forever.
pub fn acp_tool_result_eviction(context_window: usize) -> ToolResultEvictionConfig {
    let mut eviction = ToolResultEvictionConfig::defaults().scaled_for_window(context_window);
    for tool in [
        "read_file",
        "grep_files",
        "glob_files",
        "list_files",
        "session_search",
    ] {
        eviction.excluded_tool_names.remove(tool);
    }
    eviction
}

/// The default per-session factory: builds a fully-wired [`HarnessAgent`] using the
/// [`HarnessAgent::builder`]'s complete orchestration (workspace, filesystem tools, shell,
/// compaction, plan mode). Mirrors the Java `HarnessCodingAgent`/`CodingAgentFactory`.
fn default_model_factory(cwd: std::path::PathBuf, session_id: &str) -> HarnessAgent {
    let model = build_env_model();
    // The trigger follows the window the context compiler uses (see
    // `compaction_trigger_for`), so the two can never look at different windows.
    let model_window = agentscope_harness::agent::context::LearnedContextWindows::global()
        .effective_window(model.as_ref());
    let trigger = compaction_trigger_for(model_window);
    let context_window = compaction_context_window(model_window);
    let workspace = cwd.join(".agentscope").join("workspace");
    let builder = HarnessAgent::builder()
        .name("agentscope-coding-agent")
        .model(model)
        .cwd(cwd)
        .workspace(workspace)
        // 对齐 ACP 主路径（`acp_harness_agent::build_agent`）：journal 以 session_id 为键，
        // 重启后客户端用同一 sessionId 恢复历史；记忆钩子关闭（与主路径一致）。
        .session_id(session_id)
        .disable_memory_hooks()
        .register_filesystem_tools(true)
        .register_shell_tool(true)
        // 对话内压缩：阈值提示模型自己写交接记录并调用 `compact_conversation`，
        // 中间件按「固定前缀 + 最近 keep_messages 条」重建历史，不再调用第二个模型。
        .conversation_compaction(acp_compaction_config(trigger, context_window))
        // 工具结果外置：与主路径相同的豁免列表，避免大文件读取驻留 context。
        .tool_result_eviction(acp_tool_result_eviction(context_window))
        .max_iters(50)
        // `request/prepared` 默认不记（恢复不依赖它）；`AGENTSCOPE_ACP_RECORD_MODEL_REQUESTS=1` 恢复。
        .record_model_requests(crate::recording::record_model_requests())
        // 同 ACP 主路径：中断/崩溃后把悬挂的 tool_use 补成 error result。
        .enable_pending_tool_recovery(true)
        // 与 ACP 主路径一致：开启任务投影，交给上下文编译器产出 `<TASK_STATE>` 与 manifest。
        .task_context(TaskContextOptions {
            requirements: true,
            verification_results: true,
            requirement_proposals: false,
        });
    with_tool_execution_policy(builder).build()
}

/// Everything a session factory needs to build a [`HarnessAgent`].
///
/// Capabilities must be known *before* the agent is built: the subagent
/// blueprint snapshots the toolkit at build time (`HarnessAgent::build`), so a
/// tool registered only afterwards would never reach subagents.
pub struct SessionBuild {
    /// Working directory the session was opened with.
    pub cwd: PathBuf,
    /// The freshly assigned ACP session id.
    pub session_id: String,
    /// Capabilities the client advertised at `initialize`.
    pub client_support: ClientSupport,
    /// Slot the `ask_user` tool reads the live connection from. The session
    /// fills it on every prompt; the tool holds the same handle.
    pub elicitation_slot: ElicitationSlot,
    /// Text the client asked to **append** to our own system prompt
    /// (`systemPrompt.mode = append`). Already validated: never empty, and only
    /// `append` reaches here — `override` is rejected by the handler.
    pub system_prompt: Option<String>,
    /// Out-of-band channel the harness streams subagent frames into.
    ///
    /// The factory forwards it to the agent builder (`HarnessAgentBuilder::subagent_events`);
    /// [`AcpAgentSession`] keeps the receiving end and starts the forwarder on the first prompt.
    /// `None` for the agents built only to probe a workspace (`session/exists`, `session/list`):
    /// they never spawn a subagent.
    pub subagent_events: Option<agentscope_harness::tool::SubagentEventSink>,
    /// Slot the live client connection is published to (filled on the first prompt).
    ///
    /// Shared with the session and with the subagent permission bridge: a child's
    /// `session/request_permission` must be pushed over the same connection, under the child's
    /// own session id. `None` for workspace-probing agents.
    pub client_slot: Option<Arc<Mutex<Option<Arc<super::session::AcpClientHandle>>>>>,
    /// Persistent permission-rule store of the session being built.
    ///
    /// Shared with the subagent permission bridge so an "always allow" answer given for a child
    /// is persisted by the same store this session reloads from. `None` for probing agents.
    pub permission_store: Option<Arc<super::permission_store::PermissionRuleStore>>,
    /// Every subagent this session's tree spawned, keyed by child session id.
    ///
    /// The root's spawn tool knows only its direct children, so a `session/cancel` addressed to
    /// a grandchild is routed here instead. Shared with the session and the permission bridge
    /// (which is handed every child, nested ones included). Weak: the owning spawn tool keeps a
    /// live child alive, so this map must not pin finished subagents for the session's life.
    pub subagent_agents:
        Option<Arc<Mutex<HashMap<String, Weak<dyn agentscope_core::agent::CallableAgent>>>>>,
    /// ACP mode slot the subagent permission bridge reads when a child is spawned.
    ///
    /// `None` for probing agents. Shared with [`AcpAgentSession::apply_mode`] so a child always
    /// runs under the mode in force at spawn time.
    pub subagent_mode: Option<Arc<Mutex<String>>>,
    /// Directories beyond `cwd` the built agent may open itself (ACP `additionalDirectories`
    /// with a `server` origin). Client-side roots never reach this list: only the client tools
    /// they were declared with can reach them.
    pub additional_directories: Vec<PathBuf>,
    /// How many levels below this session a subagent may spawn further subagents.
    ///
    /// `0` keeps every child a leaf; `1` allows one intermediate level (the default).
    pub subagent_nesting: u8,
    /// Session process registry: shell commands register their child process so a client
    /// cancel can kill it and its output can be streamed while it runs.
    ///
    /// v1 never installs an event sink, so its behaviour is unchanged.
    pub processes: Arc<agentscope_core::tool::ProcessRegistry>,
    /// Out-of-band store for render-only tool-result payload (ACP file diffs).
    ///
    /// The session and the built agent share one: the agent parks a file diff here under the
    /// tool-call id instead of putting it in the event, and the event mapper takes it while
    /// rendering `ToolResultEnd`.
    pub tool_metadata_registry: Arc<agentscope_core::tool::metadata_registry::ToolMetadataRegistry>,
}

/// An ACP CodingAgent with a session registry and a factory for building the
/// underlying [`HarnessAgent`] per session.
/// 用于 auth/status 展示的账户摘要（不含任何密钥）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAccountInfo {
    pub label: String,
    pub description: Option<String>,
    pub active: Option<bool>,
}

/// Reads the auth state and accounts off the async runtime: the probe touches the config file
/// and model catalog, which must not block the protocol handler thread.
pub(crate) async fn auth_snapshot(agent: Arc<AcpCodingAgent>) -> (AuthState, Vec<AuthAccountInfo>) {
    tokio::task::spawn_blocking(move || (agent.auth_state(), agent.auth_accounts()))
        .await
        .unwrap_or((AuthState::NotRequired, Vec::new()))
}

pub(crate) fn auth_accounts_to_v1(
    accounts: Vec<AuthAccountInfo>,
) -> Vec<agent_client_protocol::v1::schema::AuthAccount> {
    accounts
        .into_iter()
        .map(|account| {
            let mut out = agent_client_protocol::v1::schema::AuthAccount::new(account.label);
            if let Some(description) = account.description {
                out = out.description(description);
            }
            if let Some(active) = account.active {
                out = out.active(active);
            }
            out
        })
        .collect()
}

/// `auth/status_update` only when the snapshot changed since the last one sent on this connection.
async fn auth_update_if_changed(
    agent: Arc<AcpCodingAgent>,
    sent: &Arc<Mutex<Option<(AuthState, Vec<AuthAccountInfo>)>>>,
) -> Option<AuthStatusUpdateNotification> {
    if !agent.client_support.is_initialized() {
        return None;
    }
    let snapshot = auth_snapshot(agent).await;
    let mut last = sent.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if last.as_ref() == Some(&snapshot) {
        return None;
    }
    *last = Some(snapshot.clone());
    Some(AuthStatusUpdateNotification::new(snapshot.0).accounts(auth_accounts_to_v1(snapshot.1)))
}

/// Builds the `-32003` error with the optional pool/meter/reset data the schema defines.
pub fn quota_exceeded_error(
    pool_id: Option<&str>,
    meter_id: Option<&str>,
    resets_at: Option<&str>,
) -> agent_client_protocol::Error {
    let mut data = agent_client_protocol::v1::schema::QuotaExceededErrorData::new();
    if let Some(pool_id) = pool_id {
        data = data.pool_id(agent_client_protocol::v1::schema::QuotaPoolId::new(
            pool_id.to_string(),
        ));
    }
    if let Some(meter_id) = meter_id {
        data = data.meter_id(agent_client_protocol::v1::schema::QuotaMeterId::new(
            meter_id.to_string(),
        ));
    }
    if let Some(resets_at) = resets_at {
        data = data.resets_at(resets_at.to_string());
    }
    agent_client_protocol::Error::quota_exceeded().data(serde_json::to_value(data).ok())
}

/// `quota/status_update` only when the snapshot changed since the last one sent on this
/// connection (the spec forbids repeating an identical snapshot).
fn quota_update_if_changed(
    agent: &AcpCodingAgent,
    sent: &Arc<Mutex<Option<Vec<QuotaPool>>>>,
) -> Option<QuotaStatusUpdateNotification> {
    if !agent.client_support.is_initialized() {
        return None;
    }
    let pools = agent.quota_pools();
    let mut last = sent.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // No snapshot yet and nothing to publish: do not push an empty update before the client
    // ever asked for quota/status.
    if last.is_none() && pools.is_empty() {
        return None;
    }
    if last.as_ref() == Some(&pools) {
        return None;
    }
    *last = Some(pools.clone());
    Some(QuotaStatusUpdateNotification::new(pools))
}

pub struct AcpCodingAgent {
    name: String,
    model_factory: Arc<dyn Fn(PathBuf, &str) -> HarnessAgent + Send + Sync>,
    /// Capability-aware factory; takes precedence over `model_factory` when set.
    /// Only this variant can gate tools on client capabilities at build time
    /// (and therefore have them inherited by subagents).
    session_factory: Option<Arc<dyn Fn(SessionBuild) -> HarnessAgent + Send + Sync>>,
    models: Arc<std::sync::RwLock<Vec<ModelChoice>>>,
    modes: Vec<ModeChoice>,
    pub(crate) sessions: Arc<Mutex<HashMap<String, AcpAgentSession>>>,
    /// 宿主接管 `providers/*`：读写 `models.json`（内置 agent 用），而不是那份内存注册表。
    ///
    /// 开着时 `providers/set` 能新建条目、可以带模型表，并在写入后把新的模型列表
    /// 推给每个活会话（`config_option_update`），没开的宿主行为不变。
    pub(crate) manage_providers: bool,
    /// Builds a live model from a model id + session id (dynamic model
    /// switching). The session id lets callers derive per-session request
    /// headers (e.g. `x-opencode-session` for prompt-cache routing).
    model_builder: Option<Arc<dyn Fn(&str, &str) -> Result<Arc<dyn Model>, String> + Send + Sync>>,
    /// 会话注册表上限（嵌入式优化）：超过上限时淘汰最旧会话，
    /// 避免多会话成倍放大内存。默认 1。
    max_sessions: usize,
    /// Capabilities advertised by the connected client at `initialize`.
    /// Several optional `session/update` variants are capability-gated; every
    /// session shares this view so the gates reflect the live negotiation.
    pub(crate) client_support: ClientSupport,
    /// Provider descriptors advertised through `providers/list`, keyed by
    /// provider id. Empty when the client did not negotiate `providers`.
    pub(crate) providers: ProviderRegistry,
    /// Agents built only to read the durable session index per `cwd`, so
    /// `session/list` does not rebuild one on every call.
    catalog_agents: Mutex<HashMap<PathBuf, Arc<HarnessAgent>>>,
    /// Workspaces this process has seen a session in (created, resumed or listed).
    ///
    /// `session/status`, `session/archive` and `session/unarchive` carry no `cwd`, while the
    /// creation records, archive markers and journals are all per-workspace. Without this set a
    /// session that is no longer in the registry — archived, or created by a previous process —
    /// could not be found at all. Only paths are kept, so the growth is negligible.
    known_workspaces: Mutex<Vec<PathBuf>>,
    /// Advertised `prompt.image` support. See [`ImageSupport`].
    image_support: ImageSupport,
    /// Answers `auth/status` for the connected client.
    ///
    /// The protocol forbids using `auth/status` to *demand* authentication, so the
    /// default answer is `not_required`; a host that owns the credentials (the ACP
    /// binary reads `~/.agentscope/models.json`) supplies the honest state.
    auth_probe: Arc<dyn Fn() -> AuthState + Send + Sync>,
    /// 用于 auth/status 展示的账户（供应商凭据，不含密钥）。
    auth_accounts_probe: Arc<dyn Fn() -> Vec<AuthAccountInfo> + Send + Sync>,
    /// 配额快照（`quota/status` / `quota/status_update`）。默认无配额数据。
    quota_probe: Arc<dyn Fn() -> Vec<QuotaPool> + Send + Sync>,
    /// Child session id → the ACP session that spawned it.
    ///
    /// A child session is not a registered session: a client cancels it by sending
    /// `session/cancel` addressed to the child id, which only this map can route to the
    /// session that owns the subagent.
    subagent_children: Arc<Mutex<HashMap<String, String>>>,
    /// How many levels below a session a subagent may spawn further subagents (default 1).
    ///
    /// Kept configurable because nested delegation multiplies model calls (and the tools a
    /// child carries); a host that wants flat delegation sets it to `0`.
    subagent_nesting: u8,
}

const IMAGE_SUPPORT_NO: u8 = 1;
const IMAGE_SUPPORT_YES: u8 = 2;

/// Cached answer to 「does any selectable model accept image input」.
///
/// The catalog table that answers it costs ~15 MB, and `initialize` only needs the boolean. The
/// host refreshes the value while the table is resident (startup and after every catalog refresh);
/// `initialize` then reads it without parsing anything.
#[derive(Clone, Default)]
pub struct ImageSupport(Arc<AtomicU8>);

impl ImageSupport {
    /// Stores the answer.
    pub fn set(&self, supported: bool) {
        let value = if supported {
            IMAGE_SUPPORT_YES
        } else {
            IMAGE_SUPPORT_NO
        };
        self.0.store(value, Ordering::Relaxed);
    }

    /// The cached answer, or `None` when it was never computed.
    pub fn get(&self) -> Option<bool> {
        match self.0.load(Ordering::Relaxed) {
            IMAGE_SUPPORT_YES => Some(true),
            IMAGE_SUPPORT_NO => Some(false),
            _ => None,
        }
    }

    /// Recomputes the answer from the catalog for `models` and caches it.
    ///
    /// Cheap while the table is already resident (the normal call sites); when it is not, this
    /// parses it exactly like `initialize` used to.
    pub fn refresh(&self, models: &[ModelChoice]) -> bool {
        let supported = super::config::image_support(models);
        self.set(supported);
        supported
    }
}

/// Picks which cached catalog agent to drop when the map is full: any entry other than the one
/// being inserted. Insertion order carries no meaning here — the bound is what matters.
fn catalog_eviction<'a>(
    keys: impl Iterator<Item = &'a PathBuf>,
    cwd: &std::path::Path,
) -> Option<&'a PathBuf> {
    keys.into_iter().find(|key| key.as_path() != cwd)
}

/// Hands the parsed model catalog back to the OS once no live session still needs it.
///
/// The catalog table is ~15 MB for ~9k models and is only needed to answer *which* models exist:
/// `initialize`, `session/new`, `session/load`/`resume` and a model switch. Once every registered
/// session holds the descriptor of its selected model, the per-turn path never touches the table
/// again, so this drops it (the JSON file stays on disk) and `ModelCatalog::ensure_loaded` re-parses
/// it on the next listing. Skipped while any session has no descriptor yet, because releasing then
/// would force a re-parse before that session can serve its first prompt.
pub fn release_catalog_if_unused(sessions: &Mutex<HashMap<String, AcpAgentSession>>) {
    let bound = {
        let guard = sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.values().all(AcpAgentSession::has_cached_descriptor)
    };
    if !bound {
        return;
    }
    // A release must not be what builds the table: `global()` parses the on-disk snapshot, and a
    // host with nothing loaded has nothing to hand back.
    let Some(catalog) = agentscope_core::model::catalog::ModelCatalog::global_if_loaded() else {
        return;
    };
    if catalog.release_snapshot() {
        tracing::debug!("model catalog released: every session has bound its model");
        // Freed blocks are still committed heap pages until the idle trim compacts them.
        crate::mem::schedule_idle_trim();
    }
}

impl AcpCodingAgent {
    /// Creates a new `AcpCodingAgent`.
    pub fn new(
        model_factory: impl Fn(PathBuf, &str) -> HarnessAgent + Send + Sync + 'static,
        models: Vec<ModelChoice>,
        modes: Vec<ModeChoice>,
    ) -> Self {
        Self {
            name: AGENT_NAME.to_string(),
            model_factory: Arc::new(model_factory),
            session_factory: None,
            models: Arc::new(std::sync::RwLock::new(models)),
            modes,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            manage_providers: false,
            model_builder: None,
            max_sessions: 1,
            client_support: ClientSupport::new(),
            providers: ProviderRegistry::default(),
            catalog_agents: Mutex::new(HashMap::new()),
            known_workspaces: Mutex::new(Vec::new()),
            image_support: ImageSupport::default(),
            auth_probe: Arc::new(|| AuthState::NotRequired),
            auth_accounts_probe: Arc::new(Vec::new),
            quota_probe: Arc::new(Vec::new),
            subagent_children: Arc::new(Mutex::new(HashMap::new())),
            subagent_nesting: 1,
        }
    }

    /// Overrides how `auth/status` answers.
    pub fn with_auth_probe(
        mut self,
        probe: impl Fn() -> AuthState + Send + Sync + 'static,
    ) -> Self {
        self.auth_probe = Arc::new(probe);
        self
    }

    /// The current authentication state reported by `auth/status`.
    pub fn auth_state(&self) -> AuthState {
        (self.auth_probe)()
    }

    /// Overrides the accounts reported by auth/status (display only; never secrets).
    pub fn with_auth_accounts_probe(
        mut self,
        probe: impl Fn() -> Vec<AuthAccountInfo> + Send + Sync + 'static,
    ) -> Self {
        self.auth_accounts_probe = Arc::new(probe);
        self
    }

    /// The current accounts reported by auth/status.
    pub fn auth_accounts(&self) -> Vec<AuthAccountInfo> {
        (self.auth_accounts_probe)()
    }

    /// v1 auth/status and auth/status_update accounts.
    pub fn auth_accounts_v1(&self) -> Vec<agent_client_protocol::v1::schema::AuthAccount> {
        auth_accounts_to_v1(self.auth_accounts())
    }

    /// Overrides the quota snapshot reported by `quota/status`.
    pub fn with_quota_probe(
        mut self,
        probe: impl Fn() -> Vec<QuotaPool> + Send + Sync + 'static,
    ) -> Self {
        self.quota_probe = Arc::new(probe);
        self
    }

    /// The current quota snapshot.
    pub fn quota_pools(&self) -> Vec<QuotaPool> {
        (self.quota_probe)()
    }

    /// Overrides the agent display name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Sets how many levels below a session a subagent may spawn further subagents.
    ///
    /// `0` makes every child a leaf (flat delegation); `1` (the default) lets a child keep its
    /// own `agent_spawn` tool so a grandchild is possible; the grandchild is always a leaf.
    pub fn with_subagent_nesting(mut self, max_depth: u8) -> Self {
        self.subagent_nesting = max_depth;
        self
    }

    /// 设置会话注册表上限（嵌入式优化，默认 1）。
    pub fn with_max_sessions(mut self, max: usize) -> Self {
        self.max_sessions = max.max(1);
        self
    }

    /// Returns a builder for this agent.
    /// Returns the shared session registry.
    ///
    /// Exposed so host wiring (e.g. the Ctrl-C/SIGTERM handler in the binary
    /// entry point) can observe sessions created *after* the agent started
    /// running and interrupt them, letting every in-flight turn unwind through
    /// the normal path — reconcile + state checkpoint — before the process
    /// exits, instead of being killed mid-turn.
    pub fn session_registry(&self) -> Arc<Mutex<HashMap<String, AcpAgentSession>>> {
        Arc::clone(&self.sessions)
    }

    /// Handle to the cached `prompt.image` answer advertised by [`capabilities`](Self::capabilities).
    ///
    /// Hosts refresh it while the catalog table is resident (startup, every refresh) so
    /// `initialize` never parses the table for one boolean.
    pub fn image_support(&self) -> ImageSupport {
        self.image_support.clone()
    }

    /// Recomputes the advertised `prompt.image` answer from the catalog.
    ///
    /// Cheap while the table is resident; when it is not, this parses it once (the behaviour
    /// `initialize` had before the value was cached).
    pub fn refresh_image_support(&self) -> bool {
        self.image_support.refresh(&self.models_snapshot())
    }

    /// The model choices advertised to clients right now.
    ///
    /// A provider config change swaps the list, so this is the only way to read it:
    /// taking a copy keeps the lock out of the per-session path.
    pub fn models_snapshot(&self) -> Vec<ModelChoice> {
        self.models
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The session modes this agent advertises.
    ///
    /// `session/options` answers a session-less snapshot, so it needs them without a session.
    pub fn modes_snapshot(&self) -> Vec<ModeChoice> {
        self.modes.clone()
    }

    /// Replaces the model choices and pushes them to every live session.
    ///
    /// Called after a `providers/*` mutation: new sessions get the new list from
    /// `create_session`, live ones through `config_option_update` so the client's model
    /// picker does not stay on a list that no longer exists. A session whose selected
    /// model disappeared keeps running on its current model until the user picks another.
    pub fn replace_models(&self, models: Vec<ModelChoice>) {
        *self
            .models
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = models.clone();
        self.image_support.refresh(&models);
        let mut registry = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for session in registry.values_mut() {
            session.set_models(models.clone());
            session.push_config_update();
        }
    }

    pub fn builder() -> AcpCodingAgentBuilder {
        AcpCodingAgentBuilder::default()
    }

    /// Builds the ACP agent capabilities advertised during initialization.
    pub fn capabilities(&self) -> AgentCapabilities {
        // Read the cached answer: parsing the model table here costs ~15 MB, and this runs on
        // every `initialize` while only a boolean is needed. A host that never refreshed the
        // cache pays the parse once, exactly like before.
        let image = self
            .image_support
            .get()
            .unwrap_or_else(|| self.refresh_image_support());
        let mut session_capabilities = SessionCapabilities::new()
            .list(SessionListCapabilities::new())
            .delete(SessionDeleteCapabilities::new())
            .resume(SessionResumeCapabilities::new())
            .close(SessionCloseCapabilities::new())
            // The handler already honoured `additionalDirectories`; without this
            // advertisement a compliant client never sends them (ACP-37).
            .additional_directories(SessionAdditionalDirectoriesCapabilities::new())
            // Clients may retitle a session (ACP-33) and probe whether we still hold
            // it in memory (ACP-34).
            .title(SessionTitleCapabilities::new())
            .status(SessionStatusCapabilities::new())
            // `session/archive` / `session/unarchive` + the `session/list` filter (ACP-36).
            .archive(SessionArchiveCapabilities::new());
        // `session/fork` copies a session's history into a new id; the handler does it for
        // both drivers (a durable thread copy or a native transcript copy).
        session_capabilities = session_capabilities.fork(SessionForkCapabilities::new());
        // Only `append` mode is implemented; advertising `{}` is exactly the spec's way of
        // saying "append supported" (ACP-38). It is advertised only when a `session_factory`
        // can carry the text into the agent -- `model_factory` has no channel for it, so
        // advertising there would promise something we cannot honour (and we reject the
        // request instead of dropping it silently).
        if self.session_factory.is_some() {
            session_capabilities =
                session_capabilities.system_prompt(SessionSystemPromptCapabilities::new());
        }
        let mut caps = AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(
                PromptCapabilities::new()
                    .image(image)
                    .audio(false)
                    .embedded_context(true),
            )
            .mcp_capabilities(McpCapabilities::new().http(true).sse(true).acp(true))
            .session_capabilities(session_capabilities)
            // We never require a sign-in, so `auth/status` answers `not_required` (ACP-35).
            .auth(AgentAuthCapabilities::new().status(AuthStatusCapabilities::new()))
            // quota/status + quota/status_update (schema 1.23+).
            .quota(QuotaCapabilities::new());
        // 私有扩展：客户端用 `_meta["io.animus/features"]` 做能力门控；
        // 标准 ACP 客户端忽略 `_meta`，不影响兼容性。
        caps.meta = Some(serde_json::Map::from_iter([(
            "io.animus/features".to_string(),
            serde_json::Value::from(
                crate::ext::FEATURES
                    .iter()
                    .map(|name| serde_json::Value::from(*name))
                    .collect::<Vec<_>>(),
            ),
        )]));
        caps
    }

    /// Creates a new session using the session factory.
    pub(crate) fn create_session(
        &self,
        session_id: SessionId,
        cwd: PathBuf,
        system_prompt: Option<String>,
        additional_directories: Vec<PathBuf>,
        client_roots: Vec<super::roots::ClientRoot>,
    ) -> AcpAgentSession {
        // The slot is created *before* the agent so a capability-gated `ask_user`
        // tool can be baked into the toolkit at build time — that is what makes
        // subagents inherit it, since the blueprint snapshots the toolkit once.
        let elicitation_slot: ElicitationSlot = Arc::new(Mutex::new(None));
        // Subagent progress: the harness streams `(child session, event)` frames, the session
        // forwards them to the client. Only a real session gets the channel -- the agents built
        // to probe a workspace never run anything.
        let (subagent_events, subagent_frames) = tokio::sync::mpsc::unbounded_channel();
        // The subagent permission bridge is wired into the agent builder, so the connection slot
        // and the rule store must exist *before* the agent: a spawned child asks for its
        // permission under its own session id, over this connection, and persists "always"
        // answers where this session reloads them from.
        let client_slot: Arc<Mutex<Option<Arc<super::session::AcpClientHandle>>>> =
            Arc::new(Mutex::new(None));
        let permission_store = Arc::new(super::permission_store::PermissionRuleStore::at_dir(&cwd));
        // Every child of this session's subagent tree, so a cancel naming a nested child still
        // reaches its agent (the root tool only owns its direct children). Weak: the owning
        // spawn tool already keeps a live child alive; a strong map here would pin finished
        // subagents (and their toolkits/models) for the whole session.
        let subagent_agents: Arc<
            Mutex<HashMap<String, Weak<dyn agentscope_core::agent::CallableAgent>>>,
        > = Arc::new(Mutex::new(HashMap::new()));
        // The mode a child must inherit. Filled by `AcpAgentSession::apply_mode` (before the
        // first prompt, and again on every mode switch), read by the permission bridge at spawn.
        let subagent_mode: Arc<Mutex<String>> =
            Arc::new(Mutex::new(super::config::default_mode().to_string()));
        // The client may hold directories on its own device: those cannot be opened here, so
        // the model is told which tool reaches them instead of being handed a dead path.
        // Keep the text as the client sent it: a fork recomputes the note against its own roots.
        let client_prompt = system_prompt.clone();
        let system_prompt = super::roots::with_boundary_note(system_prompt, &cwd, &client_roots);
        // One registry per session: shell commands register their child process here, and the
        // v2 handlers turn those events into terminal updates.
        let processes = agentscope_core::tool::ProcessRegistry::new();
        // One registry per session, shared by the agent (which parks a file diff there) and the
        // event mapper (which takes it while rendering the tool result).
        let tool_metadata_registry =
            Arc::new(agentscope_core::tool::metadata_registry::ToolMetadataRegistry::default());
        let agent = match &self.session_factory {
            Some(factory) => factory(SessionBuild {
                cwd: cwd.clone(),
                session_id: session_id.to_string(),
                client_support: self.client_support.clone(),
                elicitation_slot: Arc::clone(&elicitation_slot),
                system_prompt,
                additional_directories: additional_directories.clone(),
                subagent_events: Some(subagent_events),
                client_slot: Some(Arc::clone(&client_slot)),
                permission_store: Some(Arc::clone(&permission_store)),
                subagent_agents: Some(Arc::clone(&subagent_agents)),
                subagent_mode: Some(Arc::clone(&subagent_mode)),
                subagent_nesting: self.subagent_nesting,
                processes: Arc::clone(&processes),
                tool_metadata_registry: Arc::clone(&tool_metadata_registry),
            }),
            None => (self.model_factory)(cwd.clone(), session_id.to_string().as_str()),
        };
        let mut session = AcpAgentSession::new(
            session_id,
            cwd,
            agent,
            self.models_snapshot(),
            self.modes.clone(),
        );
        session.set_system_prompt(client_prompt);
        session.set_elicitation_slot(elicitation_slot);
        session.set_client_slot(client_slot);
        session.set_subagent_mode(subagent_mode);
        session.set_permission_store(permission_store);
        session.set_subagent_events(subagent_frames);
        session.set_subagent_children(Arc::clone(&self.subagent_children));
        session.set_subagent_agents(subagent_agents);
        // Clones share the same underlying capability store, so a late
        // `initialize` still gates this session's optional updates correctly.
        session.set_client_support(self.client_support.clone());
        session.set_processes(processes);
        session.set_tool_metadata_registry(tool_metadata_registry);
        if let Some(builder) = &self.model_builder {
            session.set_model_builder(Arc::clone(builder));
        }
        session
    }

    /// Validates a client-supplied `systemPrompt` for a session lifecycle request (ACP-38).
    ///
    /// Beyond the mode/content rules of [`system_prompt_text`], a `model_factory`-built agent
    /// has no channel for the text: reject the request instead of accepting it and dropping it
    /// (that configuration does not advertise the capability either).
    pub(crate) fn client_system_prompt(
        &self,
        prompt: Option<SystemPrompt>,
    ) -> Result<Option<String>, agent_client_protocol::Error> {
        let text = system_prompt_text(prompt)?;
        if text.is_some() && self.session_factory.is_none() {
            return Err(agent_client_protocol::Error::invalid_params()
                .data("systemPrompt requires a session factory"));
        }
        Ok(text)
    }

    /// Registers the session in the registry.
    /// 嵌入式优化：超过 `max_sessions` 上限时淘汰最旧会话，
    /// 避免多会话同时持有完整 `HarnessAgent` 成倍放大内存。
    pub(crate) fn register_session(&self, session: AcpAgentSession) {
        let id = session.session_id().to_string();
        self.note_workspace(session.cwd());
        // A prompt that finishes after `session/close` must not resurrect the session.
        if session.is_closed() {
            self.sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
            return;
        }
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() >= self.max_sessions && !guard.contains_key(&id) {
            // 淘汰最久未活动的会话：`updated_at` 是提示轮次写入的 RFC-3339 时间戳，
            // 字典序即时间序；新建而未提示过的会话排在最前（最旧）。会话 id 形如
            // `session-<uuid>`，无法解析出时间戳，绝不能按 id 猜旧。
            //
            // 优先淘汰空闲会话：运行中的会话仍被其 prompt handler 使用，淘汰后客户端
            // 对它的后续请求（例如 `session/cancel`）会变成 "unknown session"。
            // 当所有会话都在运行时容量上限仍然优先（否则无法接纳新会话）；正在执行的
            // 提示持有自己的 clone，不会因此中断，只是后续定向请求可能落空。
            let mut oldest: Option<(String, String, bool)> = None;
            for (sid, candidate) in guard.iter() {
                let idle = !candidate.is_running();
                let key = (sid.clone(), candidate.updated_at_sort_key(), idle);
                let replace = match &oldest {
                    None => true,
                    Some((_, ot, oidle)) => {
                        // Prefer an idle session over a running one, then the least recently
                        // used.
                        (idle && !*oidle) || (idle == *oidle && key.1 < *ot)
                    }
                };
                if replace {
                    oldest = Some(key);
                }
            }
            if let Some((oldest_id, _, _)) = oldest {
                guard.remove(&oldest_id);
            }
        }
        guard.insert(id, session);
    }

    /// Removes a session from the registry.
    pub(crate) fn remove_session(&self, session_id: &SessionId) {
        self.sessions
            .lock()
            .unwrap()
            .remove(&session_id.to_string());
    }

    /// Records that this process has seen sessions in `cwd`.
    fn note_workspace(&self, cwd: &std::path::Path) {
        let mut guard = self
            .known_workspaces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.iter().any(|known| known == cwd) {
            guard.push(cwd.to_path_buf());
        }
    }

    /// Removes every durable trace of `session_id` under `cwd`: the journal, the creation
    /// record and the archive marker.
    ///
    /// A journal survives the protocol call only when the backend refuses to delete it; that is
    /// logged rather than failing a `session/delete` whose other effects already landed.
    pub(crate) async fn forget_session(
        &self,
        agent: &HarnessAgent,
        cwd: &std::path::Path,
        session_id: &SessionId,
        context: &agentscope_core::agent::RuntimeContext,
    ) {
        if let Err(error) = agent.delete_session(context).await {
            tracing::warn!(session = %session_id, %error, "could not delete the session journal");
        }
        super::session::forget_session_on_disk(cwd, session_id);
    }

    /// Returns a clone of the session (for handlers).
    pub(crate) fn get_session(&self, session_id: &SessionId) -> Option<AcpAgentSession> {
        self.sessions
            .lock()
            .unwrap()
            .get(&session_id.to_string())
            .cloned()
    }

    /// The ACP session that owns `child`, for a `session/cancel` addressed to a subagent.
    pub(super) fn subagent_parent(&self, child: &SessionId) -> Option<SessionId> {
        self.subagent_children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&child.to_string())
            .map(|parent| SessionId::new(parent.clone()))
    }

    /// Releases every session once the connection is gone (ACP-42).
    ///
    /// A prompt turn runs on a spawned task, so a client that disconnects mid-turn would
    /// otherwise leave the agent reasoning with nowhere to send the result. Closing each
    /// session cancels the running turn (the same path `session/close` takes) and drops the
    /// `HarnessAgent`; the cached `session/list` agents go too. No checkpoint write is needed
    /// here: the harness commits the journal per turn, so the last completed step is already
    /// durable.
    async fn shutdown_sessions(&self) {
        let sessions: Vec<AcpAgentSession> = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, session)| session).collect()
        };
        // Released concurrently: the per-session wait is bounded, and serialising N sessions
        // would multiply that bound by N.
        let releases = sessions.into_iter().map(|session| async move {
            session.close();
            session.flush_background_tasks().await;
            // Bounded: a wedged turn must not keep the process alive after the client left.
            let _ = session
                .cancel_and_wait(std::time::Duration::from_secs(5))
                .await;
        });
        futures::future::join_all(releases).await;
        self.catalog_agents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Whether a persisted journal exists for `session_id`.
    ///
    /// `session/load` and `session/resume` must not silently create an empty session for a
    /// mistyped or deleted id: the client would see a successful load with no history. The
    /// workspace is the durable authority, so probe it before building anything: the creation
    /// record covers a session that never ran a turn, the journal one that did.
    pub(crate) async fn session_exists(&self, session_id: &SessionId, cwd: PathBuf) -> bool {
        // A subagent's session journals like a user session, but it is not one: loading it
        // would open a child transcript as a top-level conversation.
        if is_subagent_session(session_id) {
            return false;
        }
        // A session created but never prompted has no journal yet: the creation record the
        // workspace wrote on `session/new` is the durable proof that the id is not a typo.
        if super::session::is_recorded_on_disk(&cwd, session_id) {
            return true;
        }
        let agent = match &self.session_factory {
            Some(factory) => factory(SessionBuild {
                cwd: cwd.clone(),
                session_id: session_id.to_string(),
                client_support: self.client_support.clone(),
                elicitation_slot: Arc::new(Mutex::new(None)),
                system_prompt: None,
                additional_directories: Vec::new(),
                subagent_events: None,
                client_slot: None,
                permission_store: None,
                subagent_agents: None,
                subagent_mode: None,
                subagent_nesting: self.subagent_nesting,
                // Probing agents never run tools: a throwaway registry keeps the field total.
                processes: agentscope_core::tool::ProcessRegistry::new(),
                // Probing agents never run tools: a throwaway registry keeps the field total.
                tool_metadata_registry: Arc::new(
                    agentscope_core::tool::metadata_registry::ToolMetadataRegistry::default(),
                ),
            }),
            None => (self.model_factory)(cwd.clone(), session_id.to_string().as_str()),
        };
        let context =
            agentscope_core::agent::RuntimeContext::new().with_session_id(session_id.to_string());
        match agent.session_log(&context).await {
            Ok(log) => match log.head().await {
                Ok(head) => head.seq > 0 || head.commit_id.is_some(),
                Err(_) => false,
            },
            Err(_) => false,
        }
    }

    /// Resolves `session/status` for `session_id` (ACP-34).
    ///
    /// `open` when this process holds the session, `saved` when only its workspace knows it, and
    /// `None` (→ `session_not_found`) otherwise.
    pub(crate) async fn session_status(&self, session_id: &SessionId) -> Option<SessionStatus> {
        if self.get_session(session_id).is_some() {
            return Some(SessionStatus::Open);
        }
        // A live subagent runs in a background task this process owns, so it is an open session
        // even though it never enters the top-level registry: a client polling the card it is
        // rendering learns that its subagent is still working. A finished child stays unknown
        // (its transcript belongs to the parent's session, not to a conversation of its own).
        if self
            .subagent_children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&session_id.to_string())
        {
            return Some(SessionStatus::Open);
        }
        self.session_workspace(session_id)
            .await
            .map(|_| SessionStatus::Saved)
    }

    /// Finds the workspace that knows `session_id` when the registry does not hold it.
    ///
    /// The journal store, the creation records and the archive markers are per-workspace, while
    /// `session/status` and `session/archive` carry no `cwd`. So the persisted probe only covers
    /// workspaces this process has already seen: the live registry plus every workspace a
    /// `session/new`, `session/load`, `session/resume` or `session/list` touched. A session
    /// persisted somewhere never seen here reads as unknown, which is what a client that never
    /// named that directory should conclude anyway.
    pub(crate) async fn session_workspace(&self, session_id: &SessionId) -> Option<PathBuf> {
        // Subagent sessions live in the same journal as their parent but are not user sessions:
        // `session/status` on one must read as unknown, not as a loadable session.
        if is_subagent_session(session_id) {
            return None;
        }
        let mut cwds: Vec<PathBuf> = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .values()
                .map(|session| session.cwd().clone())
                .collect()
        };
        cwds.extend(
            self.known_workspaces
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .cloned(),
        );
        cwds.sort();
        cwds.dedup();
        let wanted = session_id.to_string();
        let context = agentscope_core::agent::RuntimeContext::new();
        for cwd in cwds {
            // A creation record or an archive marker without a journal entry still names a
            // session this workspace owns: the record is written on `session/new`, before the
            // first prompt, and it outlives the marker an unarchive clears.
            if super::session::is_recorded_on_disk(&cwd, session_id)
                || super::session::is_archived_on_disk(&cwd, session_id)
            {
                return Some(cwd);
            }
            let agent = self.catalog_agent(&cwd);
            match agent.list_session_keys(&context).await {
                Ok(keys) => {
                    if keys.iter().any(|key| key.session_id == wanted) {
                        return Some(cwd);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the persisted session index")
                }
            }
        }
        None
    }

    /// Archives or unarchives a session (ACP-36).
    ///
    /// A live session is released exactly like `session/close`: an archived session must not
    /// keep holding an agent while being invisible to the default `session/list`. A session that
    /// only exists on disk is marked in its workspace's marker file.
    pub(crate) async fn archive_session(
        &self,
        session_id: &SessionId,
        archived: bool,
    ) -> Result<(), agent_client_protocol::Error> {
        if let Some(mut session) = self.get_session(session_id) {
            if session.is_archived() == archived {
                // Idempotent: no state change, and no reason to release a live session.
                return Ok(());
            }
            session.set_archived(archived);
            if archived {
                session.close();
                let _ = session
                    .cancel_and_wait(std::time::Duration::from_secs(15))
                    .await;
                self.remove_session(session_id);
            } else {
                self.register_session(session);
            }
            return Ok(());
        }
        match self.session_workspace(session_id).await {
            Some(cwd) => {
                super::session::set_archived_on_disk(&cwd, session_id, archived);
                Ok(())
            }
            None => Err(agent_client_protocol::v1::schema::Error::session_not_found(
                session_id.clone(),
            )
            .into()),
        }
    }

    /// Builds the `session/list` response, honouring the request's `cursor`.
    ///
    /// The in-memory registry only knows sessions this process created. The workspace is the
    /// durable authority, so when the client names a `cwd` the list also includes sessions a
    /// previous process left there — otherwise a restart showed an empty history and the client
    /// could not offer `session/load`. Two sources are merged: the journal (sessions that ran at
    /// least one turn) and the creation records (sessions created but never prompted, which have
    /// no journal yet).
    ///
    /// Sessions are ordered by id (stable) so pagination is deterministic. The archive filter
    /// is applied before pagination, as the spec requires (ACP-36).
    pub(crate) async fn session_infos(
        &self,
        cwd: Option<&std::path::Path>,
        cursor: Option<&str>,
        filter: SessionArchiveFilter,
    ) -> ListSessionsResponse {
        const PAGE_SIZE: usize = 50;
        let mut infos: Vec<SessionInfo> = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .values()
                .filter(|session| cwd.is_none_or(|cwd| session.cwd() == cwd))
                .map(AcpAgentSession::session_info)
                .collect()
        };
        let known: std::collections::HashSet<String> = infos
            .iter()
            .map(|info| info.session_id.to_string())
            .collect();
        if let Some(cwd) = cwd {
            let agent = self.catalog_agent(cwd);
            let context = agentscope_core::agent::RuntimeContext::new();
            // Journal first, then the creation records: a session that never prompted has no
            // journal at all, so the records are the only source that knows it exists.
            let mut discovered: std::collections::BTreeSet<String> =
                super::session::recorded_session_ids(cwd)
                    .into_iter()
                    .collect();
            match agent.list_session_keys(&context).await {
                Ok(keys) => {
                    discovered.extend(keys.into_iter().map(|key| key.session_id));
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the persisted session index")
                }
            }
            for id in discovered {
                if known.contains(&id) {
                    continue;
                }
                let session_id = SessionId::new(id);
                // Persisted-only sessions report their archive state from the marker file, so
                // `exclude` cannot leak an archived session that is on disk.
                let archived = super::session::is_archived_on_disk(cwd, &session_id);
                infos.push(SessionInfo::new(session_id, cwd.to_path_buf()).archived(archived));
            }
        }
        // Drop duplicates by id *before* sorting: the two orders disagree, so `dedup_by`
        // after the sort would leave a persisted duplicate of an in-memory session in place.
        let mut seen_ids = std::collections::HashSet::new();
        infos.retain(|info| seen_ids.insert(info.session_id.to_string()));
        // Subagent sessions (`sub-*`) journal like any other agent, but they are not user
        // sessions: a client must never offer one for load / resume / delete.
        infos.retain(|info| !is_subagent_session(&info.session_id));
        // Archive filter first: the spec applies it before pagination and combines it with cwd.
        // `Other(_)` is rejected by the handler, so here it falls through as "no filtering".
        match filter {
            SessionArchiveFilter::Exclude => infos.retain(|info| info.archived != Some(true)),
            SessionArchiveFilter::Only => infos.retain(|info| info.archived == Some(true)),
            _ => {}
        }
        sort_session_infos(&mut infos);

        // The cursor is the exclusive lower bound (last id of the prior page).
        let start = match cursor {
            Some(c) => infos
                .iter()
                .position(|info| info.session_id.to_string() == c)
                .map(|i| i + 1)
                .unwrap_or(0),
            None => 0,
        };
        let total = infos.len();
        let page: Vec<SessionInfo> = infos.into_iter().skip(start).take(PAGE_SIZE).collect();
        let has_more = start + page.len() < total;
        let next_cursor = if has_more {
            page.last().map(|info| info.session_id.to_string())
        } else {
            None
        };
        ListSessionsResponse::new(page).next_cursor(next_cursor)
    }

    /// Builds (and caches) the agent used only to read the durable session index for `cwd`.
    ///
    /// `HarnessAgent::list_session_keys` reaches the session store through a built agent, so a
    /// process that has not created a session yet still needs one to enumerate history. The
    /// synthetic session id never reaches the journal: only the store's index is read.
    pub(crate) fn catalog_agent(&self, cwd: &std::path::Path) -> Arc<HarnessAgent> {
        const CATALOG_SESSION_ID: &str = "session-catalog";
        self.note_workspace(cwd);
        if let Some(agent) = self
            .catalog_agents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(cwd)
        {
            return Arc::clone(agent);
        }
        let agent = Arc::new(match &self.session_factory {
            Some(factory) => factory(SessionBuild {
                cwd: cwd.to_path_buf(),
                session_id: CATALOG_SESSION_ID.to_string(),
                client_support: self.client_support.clone(),
                elicitation_slot: Arc::new(Mutex::new(None)),
                system_prompt: None,
                additional_directories: Vec::new(),
                subagent_events: None,
                client_slot: None,
                permission_store: None,
                subagent_agents: None,
                subagent_mode: None,
                subagent_nesting: self.subagent_nesting,
                // Probing agents never run tools: a throwaway registry keeps the field total.
                processes: agentscope_core::tool::ProcessRegistry::new(),
                // Probing agents never run tools: a throwaway registry keeps the field total.
                tool_metadata_registry: Arc::new(
                    agentscope_core::tool::metadata_registry::ToolMetadataRegistry::default(),
                ),
            }),
            None => (self.model_factory)(cwd.to_path_buf(), CATALOG_SESSION_ID),
        });
        // Each cached catalog agent is a full `HarnessAgent`, so the map is bounded: a client
        // that lists sessions in many directories must not accumulate one agent per directory.
        let mut guard = self
            .catalog_agents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() >= MAX_CATALOG_AGENTS {
            if let Some(stale) = catalog_eviction(guard.keys(), cwd).cloned() {
                guard.remove(&stale);
            }
        }
        guard.insert(cwd.to_path_buf(), Arc::clone(&agent));
        agent
    }

    /// Assembles and runs the ACP agent over stdio until the connection closes.
    ///
    /// Deliberately not SDK's `Stdio`: that transport uses `blocking::Unblock::new(...)`, and
    /// `Unblock` with `cap: None` preallocates an 8 MB in-memory pipe per direction
    /// (`blocking`'s `pipe(8 * 1024 * 1024)`), which then stays resident for the whole process.
    /// That single allocation is what lifts the served process from ~3 MB to ~12 MB commit
    /// before any session exists. This path keeps the exact same `ByteStreams` line protocol
    /// (SDK's non-debug `Stdio` branch is `ByteStreams::new(stdout, stdin)`) and only shrinks
    /// the pipe capacity, so the wire format and EOF handling are unchanged.
    ///
    /// The capacity is a backpressure bound, not a message-size limit: `Unblock` fills the pipe
    /// and parks until the reader drains it, so oversized messages are chunked rather than
    /// rejected. 256 KB keeps that chunking negligible even for multi-megabyte base64 payloads
    /// while still giving back ~7.75 MB of the 8 MB the SDK would reserve per direction.
    pub async fn run_stdio(self) -> agent_client_protocol::Result<()> {
        // `AGENTSCOPE_ACP_STDIO_PIPE_KB` overrides the pipe capacity (KiB, default 256). The
        // capacity is a backpressure bound, not a message-size limit: `Unblock` fills the pipe
        // and parks until the reader drains it, so oversized messages are chunked rather than
        // rejected. The knob exists so a "buffer too small" hypothesis can be tested by running
        // the same workload with 8192 (the SDK's 8 MB default) without rebuilding.
        const DEFAULT_PIPE_CAPACITY_KB: usize = 256;
        let capacity_kb = std::env::var("AGENTSCOPE_ACP_STDIO_PIPE_KB")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|kb| *kb > 0)
            .unwrap_or(DEFAULT_PIPE_CAPACITY_KB);
        let capacity = capacity_kb.saturating_mul(1024);
        tracing::info!(pipe_kb = capacity_kb, "stdio transport pipe capacity");
        let transport = ByteStreams::new(
            blocking::Unblock::with_capacity(capacity, std::io::stdout()),
            blocking::Unblock::with_capacity(capacity, std::io::stdin()),
        );
        self.run_with_transport(transport).await
    }

    /// Assembles the full ACP agent (all request handlers) and connects it to
    /// the given transport, running until the connection closes.
    ///
    /// This is the transport-agnostic core of [`run_stdio`](Self::run_stdio);
    /// tests can inject an in-process [`Channel`] transport to exercise the
    /// full handler chain without spawning a subprocess.
    ///
    /// [`Channel`]: agent_client_protocol::Channel
    pub async fn run_with_transport(
        self,
        transport: impl agent_client_protocol::ConnectTo<Agent> + 'static,
    ) -> agent_client_protocol::Result<()> {
        self.into_service().connect_to(transport).await
    }

    /// Builds the handler chain of [`run_with_transport`](Self::run_with_transport) without
    /// a transport.
    ///
    /// A host that owns the transport lifecycle connects the returned value itself. That is
    /// what the `--ws` server needs: it builds one service per connection and hands it to
    /// the SDK's HTTP/WebSocket transport.
    pub fn into_service(self) -> AcpCodingAgentService {
        let agent = Arc::new(self);
        // Start the idle-wakeup loop before serving requests: a session only exists after
        // `session/new`, and the loop picks it up from the registry on its next tick.
        let wakeup_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let wakeup = spawn_wakeup_loop(Arc::clone(&agent), Arc::clone(&wakeup_stop));
        let a_init = agent.clone();
        let a_new = agent.clone();
        let a_prompt = agent.clone();
        let a_cancel = agent.clone();
        let a_cfg = agent.clone();
        let a_mode = agent.clone();
        let a_close = agent.clone();
        let a_list = agent.clone();
        let a_load = agent.clone();
        let a_resume = agent.clone();
        let a_fork = agent.clone();
        let a_rewind = agent.clone();
        let a_delete = agent.clone();
        let a_title = agent.clone();
        let a_status = agent.clone();
        let a_auth = agent.clone();
        let a_archive = agent.clone();
        let a_unarchive = agent.clone();
        let a_respond = agent.clone();
        let a_steer = agent.clone();
        let a_queue = agent.clone();
        let a_queue_list = agent.clone();
        let a_queue_remove = agent.clone();
        let a_pause = agent.clone();
        let a_resume_turn = agent.clone();
        let a_providers = agent.clone();
        let a_providers_set = agent.clone();
        let a_providers_disable = agent.clone();
        let a_providers_ext = agent.clone();
        let a_quota = agent.clone();
        let a_quota_set = agent.clone();
        let a_quota_disable = agent.clone();
        let a_quota_ext = agent.clone();
        let quota_sent: Arc<Mutex<Option<Vec<QuotaPool>>>> = Arc::new(Mutex::new(None));
        let quota_sent_status = Arc::clone(&quota_sent);
        let quota_sent_set = Arc::clone(&quota_sent);
        let quota_sent_disable = Arc::clone(&quota_sent);
        let quota_sent_ext = Arc::clone(&quota_sent);
        let auth_sent: Arc<Mutex<Option<(AuthState, Vec<AuthAccountInfo>)>>> =
            Arc::new(Mutex::new(None));
        let auth_sent_status = Arc::clone(&auth_sent);
        let auth_sent_set = Arc::clone(&auth_sent);
        let auth_sent_disable = Arc::clone(&auth_sent);
        let auth_sent_ext = Arc::clone(&auth_sent);
        let handlers = DynConnectTo::new(
            Agent
            .v1()
            .on_receive_request(
                async move |initialize: InitializeRequest, responder, _cx| {
                    // Record what the client advertised so capability-gated
                    // session updates (`session/notice`, compaction, plan ops)
                    // can be suppressed when unsupported.
                    a_init
                        .client_support
                        .set_capabilities(initialize.client_capabilities.clone());
                    // The client identity drives option rendering (e.g. IntelliJ
                    // needs a flat model list instead of grouped options).
                    a_init
                        .client_support
                        .set_client_info(initialize.client_info.clone());
                    let mut caps = a_init.capabilities();
                    if a_init.manage_providers || !a_init.providers.is_empty() {
                        caps = caps.providers(
                            agent_client_protocol::v1::schema::ProvidersCapabilities::new(),
                        );
                    }
                    // Always advertised, not gated on `clientCapabilities.auth.terminal`:
                    // the registry auth check sends `initialize` with empty capabilities and
                    // requires a non-empty list, and a client that cannot open a terminal
                    // simply does not offer the method to the user.
                    let auth_methods = vec![AuthMethod::Terminal(
                        AuthMethodTerminal::new("setup", "Configure a model provider")
                            .description(
                                "Runs `acp_harness_agent --setup` in a terminal: pick a model \
                                 provider and paste its API key. Providers whose key is already \
                                 exported need no answers at all.",
                            )
                            .args(vec!["--setup".to_string()]),
                    )];
                    let response = InitializeResponse::new(initialize.protocol_version)
                        .agent_capabilities(caps)
                        .agent_info(Implementation::new(AGENT_NAME, AGENT_VERSION))
                        .auth_methods(auth_methods);
                    responder.respond(response)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: NewSessionRequest, responder, cx| {
                    // Read the declaration before the fields are moved out of `req`.
                    let declaration =
                        super::roots::RootsDeclaration::from_meta(req.meta.as_ref());
                    let (additional_directories, client_roots) =
                        declaration.split(&req.additional_directories);
                    let cwd = req.cwd;
                    let system_prompt = match a_new.client_system_prompt(req.system_prompt) {
                        Ok(prompt) => prompt,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    // A session id is the journal key: two sessions created in the same
                    // millisecond used to collide on `session-<millis>`, so the second
                    // recorder fenced the first one's writer lease ("Session writer ownership
                    // expired or fenced"). Java allocates a UUID here; do the same and keep the
                    // readable prefix for logs.
                    let session_id = SessionId::new(format!("session-{}", uuid::Uuid::new_v4()));
                    let session = a_new.create_session(
                        session_id.clone(),
                        cwd,
                        system_prompt,
                        additional_directories.clone(),
                        client_roots,
                    );
                    let (session, config_options, modes) = match bind_opened_session(
                        session,
                        additional_directories,
                        &req.mcp_servers,
                        &cx,
                    ) {
                        Ok(opened) => opened,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    a_new.register_session(session);
                    let response = NewSessionResponse::new(session_id.clone())
                        .modes(modes)
                        .config_options(config_options);
                    // The model list is out; drop the catalog table unless a session still needs it.
                    release_catalog_if_unused(&a_new.sessions);
                    responder.respond(response)?;
                    // Slash-command catalog: sent after the response so the client already has the
                    // session registered when the update arrives (clients route updates by session id).
                    let _ = cx.send_notification(event::available_commands(session_id));
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: PromptRequest, responder, cx| {
                    let sid = req.session_id;
                    let mut session = match a_prompt.get_session(&sid) {
                        Some(s) => s,
                        None => {
                            return responder.respond(PromptResponse::new(StopReason::Refusal));
                        }
                    };
                    // Bind the live client connection so Ask tool calls can push
                    // `session/request_permission` to the user during this prompt.
                    session.set_client(AcpClientHandle::new(cx.clone()));
                    let emit_cx = cx.clone();
                    // The SDK sets this marker when the client sends `$/cancel_request`
                    // for this prompt's JSON-RPC request id; `run_prompt_cancellable`
                    // watches it and returns `StopReason::Cancelled`.
                    let cancellation = responder.cancellation();
                    let registrar = a_prompt.clone();
                    // Run the prompt on a spawned task: a long-running handler would
                    // otherwise block the dispatch loop, so the SDK could never
                    // process the incoming `$/cancel_request` and update the marker.
                    cx.spawn(async move {
                        // Declarations arrive at `session/new`, before the client connection
                        // exists; the MCP-over-ACP bridge needs it, so retry them now. This must
                        // run on the spawned task: awaiting inside the handler would block the
                        // dispatch loop that has to route the client's reply (deadlock).
                        session.apply_pending_acp_servers().await;
                        // A panic inside the agent loop must not leave the client waiting for a
                        // response that will never come: the SDK sends nothing when a responder
                        // is dropped, so the prompt would hang until the client gave up.
                        let outcome = futures::FutureExt::catch_unwind(
                            std::panic::AssertUnwindSafe(session.run_prompt_cancellable(
                                req.prompt,
                                move |notif| {
                                    let _ = emit_cx.send_notification(notif);
                                },
                                Some(cancellation),
                            )),
                        )
                        .await;
                        // Turn-level token usage must be read before the session
                        // is moved back into the registry.
                        let usage = session.turn_usage_response();
                        let paused = session.pause_pending();
                        let warnings = session.turn_warnings_response();
                        registrar.register_session(session);
                        match outcome {
                            Ok(stop) => {
                                // A turn that finished before the pause request reached it answers
                                // `end_turn`: the request is moot, not a pause to resume.
                                let paused_stop = paused && stop == StopReason::Cancelled;
                                let mut response = PromptResponse::new(stop).usage(usage);
                                if paused_stop || !warnings.is_empty() {
                                    let mut meta = agent_client_protocol::v1::schema::Meta::new();
                                    if paused_stop {
                                        // ACP has no `paused` stop reason: the turn did not
                                        // finish, so it answers `cancelled`. The marker is what
                                        // separates a pause from a real cancellation for the client.
                                        meta.insert("paused".to_string(), serde_json::json!(true));
                                    }
                                    // Unknown tool outcomes the model was shown: the turn
                                    // settled, and the client renders them next to the reply.
                                    if !warnings.is_empty() {
                                        meta.insert(
                                            "warnings".to_string(),
                                            serde_json::json!(warnings),
                                        );
                                    }
                                    response = response.meta(meta);
                                }
                                responder.respond(response)
                            }
                            Err(panic) => {
                                let detail = panic
                                    .downcast_ref::<&str>()
                                    .map(|message| message.to_string())
                                    .or_else(|| panic.downcast_ref::<String>().cloned())
                                    .unwrap_or_else(|| "unknown panic".to_string());
                                tracing::error!(%detail, "prompt panicked; reporting to the client");
                                responder.respond_with_error(
                                    agent_client_protocol::Error::internal_error()
                                        .data(format!("prompt panicked: {detail}")),
                                )
                            }
                        }
                    })?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            // ACP clients cancel an in-flight turn with `session/cancel`. Without this handler
            // "Stop" was a no-op: the run kept streaming (and billing) while the client had
            // already abandoned the prompt. The prompt loop watches this flag and returns
            // `StopReason::Cancelled`.
            .on_receive_notification(
                async move |notif: CancelNotification, _cx| {
                    if let Some(session) = a_cancel.get_session(&notif.session_id) {
                        session.cancel();
                        // Stop also empties the queue: a turn the user aborted must not run behind
                        // their back on the next prompt. The client keeps the parked text and
                        // re-submits it before its next prompt, so nothing is lost. Awaited, so an
                        // immediate re-submit cannot race the cancellation still in flight.
                        if let Err(error) = session.cancel_queued().await {
                            tracing::warn!(%error, "stop: could not clear the queued turns");
                        }
                    } else if let Some(parent) = a_cancel.subagent_parent(&notif.session_id) {
                        // A child session is not a registered session: the client cancels it by
                        // naming the child, and the parent owns the agent that must be stopped.
                        if let Some(session) = a_cancel.get_session(&parent) {
                            session.cancel_subagent(&notif.session_id);
                        }
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: SetSessionConfigOptionRequest, responder, cx| {
                    let sid = req.session_id;
                    let mut session = match a_cfg.get_session(&sid) {
                        Some(s) => s,
                        None => {
                            return responder.respond_with_error(
                                agent_client_protocol::v1::schema::Error::session_not_found(
                                    sid.clone(),
                                )
                                .into(),
                            );
                        }
                    };
                    session.set_client(AcpClientHandle::new(cx.clone()));
                    let Some(value) = req.value.as_value_id().map(|v| v.to_string()) else {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data("config option requires a value id"),
                        );
                    };
                    let config_id = req.config_id.to_string();
                    if let Err(error) = session.apply_config_option(&config_id, &value) {
                        return responder.respond_with_error(error);
                    }
                    let config_options = session.config_options();
                    let update = agent_client_protocol::v1::schema::SessionNotification::new(
                        session.session_id().clone(),
                        agent_client_protocol::v1::schema::SessionUpdate::ConfigOptionUpdate(
                            agent_client_protocol::v1::schema::ConfigOptionUpdate::new(
                                config_options.clone(),
                            ),
                        ),
                    );
                    let _ = cx.send_notification(update);
                    a_cfg.register_session(session);
                    // A model switch re-parsed the catalog; hand it back right away.
                    release_catalog_if_unused(&a_cfg.sessions);
                    responder.respond(SetSessionConfigOptionResponse::new(config_options))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtRespondRequest, responder, _cx| {
                    handle_ext_respond(a_respond.clone(), req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtSteerRequest, responder, _cx| {
                    handle_ext_steer(a_steer.clone(), req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtQueueRequest, responder, _cx| {
                    handle_ext_queue(a_queue.clone(), req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtQueueListRequest, responder, _cx| {
                    handle_ext_queue_list(a_queue_list.clone(), req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtQueueRemoveRequest, responder, _cx| {
                    handle_ext_queue_remove(a_queue_remove.clone(), req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtPauseRequest, responder, _cx| {
                    handle_ext_pause(a_pause.clone(), req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtResumeRequest, responder, cx| {
                    handle_ext_resume(a_resume_turn.clone(), req, responder, cx).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::ext::ExtFsListRequest, responder, _cx| {
                    handle_ext_fs_list(req, responder).await
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SetSessionModeRequest, responder, cx| {
                    let sid = req.session_id;
                    let mut session = match a_mode.get_session(&sid) {
                        Some(s) => s,
                        None => return responder.respond(SetSessionModeResponse::new()),
                    };
                    // Bind the client connection too: the mode change applies a
                    // new permission context immediately and later Ask tool
                    // calls need the connection to push request_permission.
                    session.set_client(AcpClientHandle::new(cx.clone()));
                    session.set_mode(req.mode_id.to_string());
                    // Reflect the mode change to the client so its UI updates
                    // without waiting for the next prompt turn.
                    let update = agent_client_protocol::v1::schema::SessionNotification::new(
                        session.session_id().clone(),
                        agent_client_protocol::v1::schema::SessionUpdate::CurrentModeUpdate(
                            agent_client_protocol::v1::schema::CurrentModeUpdate::new(
                                req.mode_id.clone(),
                            ),
                        ),
                    );
                    let _ = cx.send_notification(update);
                    a_mode.register_session(session);
                    responder.respond(SetSessionModeResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: CloseSessionRequest, responder, _cx| {
                    let sid = req.session_id;
                    if let Some(session) = a_close.get_session(&sid) {
                        // Mark the session closed *first*: a prompt that finishes later must
                        // not re-insert it into the registry, and a turn stuck on a provider
                        // that never answers must stop at once instead of waiting out the
                        // settle grace (the closed flag short-circuits that wait).
                        session.close();
                        // Then let the cancelled run release the journal before the session
                        // leaves the registry.
                        let _ = session
                            .cancel_and_wait(std::time::Duration::from_secs(15))
                            .await;
                    }
                    a_close.remove_session(&sid);
                    responder.respond(CloseSessionResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: ListSessionsRequest, responder, _cx| {
                    // An unknown filter value is reserved for a future protocol variant: reject it
                    // rather than silently listing the wrong set (ACP-36).
                    if matches!(req.archived, Some(SessionArchiveFilter::Other(_))) {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data("unsupported session archive filter"),
                        );
                    }
                    let infos = a_list
                        .session_infos(
                            req.cwd.as_deref(),
                            req.cursor.as_deref(),
                            req.archived.unwrap_or_default(),
                        )
                        .await;
                    responder.respond(infos)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: ArchiveSessionRequest, responder, _cx| {
                    match a_archive.archive_session(&req.session_id, true).await {
                        Ok(()) => responder.respond(ArchiveSessionResponse::new()),
                        Err(error) => responder.respond_with_error(error),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: UnarchiveSessionRequest, responder, _cx| {
                    match a_unarchive.archive_session(&req.session_id, false).await {
                        Ok(()) => responder.respond(UnarchiveSessionResponse::new()),
                        Err(error) => responder.respond_with_error(error),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: LoadSessionRequest, responder, cx| {
                    let sid = req.session_id;
                    // `session/load` carries no `_meta`, so a path that does not exist on
                    // this host can only belong to the client.
                    let (additional_directories, client_roots) =
                        super::roots::RootsDeclaration::split_by_existence(
                            &req.additional_directories,
                        );
                    let system_prompt = match a_load.client_system_prompt(req.system_prompt) {
                        Ok(prompt) => prompt,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let session = match a_load.get_session(&sid) {
                        Some(s) => {
                            // A live session already owns its agent; the prompt cannot be
                            // layered on without rebuilding it (which would lose the turn).
                            if system_prompt.is_some() {
                                tracing::warn!(
                                    session = %sid,
                                    "systemPrompt ignored: the session is already live"
                                );
                            }
                            s
                        }
                        None => {
                            if !a_load.session_exists(&sid, req.cwd.clone()).await {
                                return responder.respond_with_error(
                                    agent_client_protocol::v1::schema::Error::session_not_found(
                                        sid.clone(),
                                    )
                                    .into(),
                                );
                            }
                            let session = a_load.create_session(
                                sid.clone(),
                                req.cwd.clone(),
                                system_prompt.clone(),
                                additional_directories.clone(),
                                client_roots.clone(),
                            );
                            a_load.register_session(session);
                            a_load.get_session(&sid).unwrap()
                        }
                    };
                    let (session, config_options, modes) = match bind_opened_session(
                        session,
                        additional_directories,
                        &req.mcp_servers,
                        &cx,
                    ) {
                        Ok(opened) => opened,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    // ACP v1 `loadSession` requires the agent to replay the whole conversation
                    // before answering: the client has no state for this session, so it renders
                    // exactly the `session/update`s that arrive. Without this the IDE showed an
                    // empty transcript while the agent still answered with the full context.
                    session
                        .replay_notifications(|notification| {
                            let _ = cx.send_notification(notification);
                        })
                        .await;
                    // A loaded session takes over the subagents the previous process left
                    // behind: their cards were just replayed from the records, and a resumable
                    // one is announced as running again instead of reading as interrupted.
                    session.restore_subagents().await;
                    let response = LoadSessionResponse::new()
                        .modes(modes)
                        .config_options(config_options);
                    release_catalog_if_unused(&a_load.sessions);
                    responder.respond(response)?;
                    // Same catalog as `session/new`: a loaded session shows the `/` menu too.
                    let _ = cx.send_notification(event::available_commands(sid));
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: ResumeSessionRequest, responder, cx| {
                    let sid = req.session_id;
                    // Same as `session/load`: no `_meta` on the request, so probe the disk.
                    let (additional_directories, client_roots) =
                        super::roots::RootsDeclaration::split_by_existence(
                            &req.additional_directories,
                        );
                    let system_prompt = match a_resume.client_system_prompt(req.system_prompt) {
                        Ok(prompt) => prompt,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let session = match a_resume.get_session(&sid) {
                        Some(s) => {
                            // Same as `session/load`: a live session keeps the prompt it was
                            // built with, so a new one cannot be applied.
                            if system_prompt.is_some() {
                                tracing::warn!(
                                    session = %sid,
                                    "systemPrompt ignored: the session is already live"
                                );
                            }
                            s
                        }
                        None => {
                            if !a_resume.session_exists(&sid, req.cwd.clone()).await {
                                return responder.respond_with_error(
                                    agent_client_protocol::v1::schema::Error::session_not_found(
                                        sid.clone(),
                                    )
                                    .into(),
                                );
                            }
                            let session = a_resume.create_session(
                                sid.clone(),
                                req.cwd.clone(),
                                system_prompt,
                                additional_directories.clone(),
                                client_roots.clone(),
                            );
                            a_resume.register_session(session);
                            a_resume.get_session(&sid).unwrap()
                        }
                    };
                    let (_, config_options, modes) = match bind_opened_session(
                        session,
                        additional_directories,
                        &req.mcp_servers,
                        &cx,
                    ) {
                        Ok(opened) => opened,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    // A resume takes over the subagents the previous process left behind
                    // (a client update force-kills the old process mid-turn).
                    let resumed = a_resume.get_session(&sid);
                    if let Some(session) = resumed {
                        session.restore_subagents().await;
                    }
                    let response = ResumeSessionResponse::new()
                        .modes(modes)
                        .config_options(config_options);
                    release_catalog_if_unused(&a_resume.sessions);
                    responder.respond(response)?;
                    // Same catalog as `session/new`: a resumed session shows the `/` menu too.
                    let _ = cx.send_notification(event::available_commands(sid));
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: ForkSessionRequest, responder, cx| {
                    let source = match a_fork.get_session(&req.session_id) {
                        Some(source) => source,
                        None => {
                            return responder.respond_with_error(
                                agent_client_protocol::v1::schema::Error::session_not_found(
                                    req.session_id.clone(),
                                )
                                .into(),
                            );
                        }
                    };
                    if source.is_running() {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data("session still has foreground work"),
                        );
                    }
                    let cut = match source.resolve_cursor_fork(req.cursor_id.as_ref()) {
                        Ok(cut) => cut,
                        Err(error) => {
                            return responder.respond_with_error(
                                agent_client_protocol::Error::invalid_params().data(error),
                            );
                        }
                    };
                    let requested_prompt = match a_fork.client_system_prompt(req.system_prompt) {
                        Ok(prompt) => prompt,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let system_prompt = requested_prompt
                        .or_else(|| source.system_prompt().map(str::to_string));
                    let (additional_directories, client_roots) =
                        super::roots::RootsDeclaration::split_by_existence(
                            &req.additional_directories,
                        );
                    let new_id = SessionId::new(format!("session-{}", uuid::Uuid::new_v4()));
                    if let Err(error) = source
                        .fork_into_at(&new_id.to_string(), &new_id.to_string(), cut)
                        .await
                    {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params().data(error),
                        );
                    }
                    let session = a_fork.create_session(
                        new_id.clone(),
                        source.cwd().clone(),
                        system_prompt,
                        additional_directories.clone(),
                        client_roots,
                    );
                    let (session, config_options, modes) = match bind_opened_session(
                        session,
                        additional_directories,
                        &req.mcp_servers,
                        &cx,
                    ) {
                        Ok(opened) => opened,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    a_fork.register_session(session);
                    responder.respond(
                        ForkSessionResponse::new(new_id.clone())
                            .modes(modes)
                            .config_options(config_options),
                    )?;
                    let _ = cx.send_notification(event::available_commands(new_id));
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: agent_client_protocol::v1::schema::RewindSessionRequest,
                            responder,
                            cx| {
                    let Some(source) = a_rewind.get_session(&req.session_id) else {
                        return responder.respond_with_error(
                            agent_client_protocol::v1::schema::Error::session_not_found(
                                req.session_id.clone(),
                            )
                            .into(),
                        );
                    };
                    let cursor = req.cursor_id.0.to_string();
                    if let Err(error) = source.resolve_cursor_rewind_id(Some(cursor.as_str())) {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params().data(error),
                        );
                    }
                    let request_id = format!("rewind-{}", uuid::Uuid::new_v4());
                    if let Err(error) = source.rewind_to_cursor(&cursor, &request_id).await {
                        let error = match error {
                            crate::turn_driver::DriverError::InvalidCursor(message) => {
                                agent_client_protocol::Error::invalid_params().data(message)
                            }
                            other => agent_client_protocol::Error::internal_error()
                                .data(other.to_string()),
                        };
                        return responder.respond_with_error(error);
                    }
                    if source.supports_session_rewind() {
                        let notification =
                            agent_client_protocol::v1::schema::SessionNotification::new(
                                req.session_id.clone(),
                                agent_client_protocol::v1::schema::SessionUpdate::SessionRewound(
                                    agent_client_protocol::v1::schema::SessionRewound::new(
                                        req.cursor_id.clone(),
                                    ),
                                ),
                            );
                        cx.send_notification(notification)?;
                    }
                    responder.respond(
                        agent_client_protocol::v1::schema::RewindSessionResponse::new(),
                    )?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: DeleteSessionRequest, responder, _cx| {
                    let context = agentscope_core::agent::RuntimeContext::new()
                        .with_session_id(req.session_id.to_string());
                    if let Some(session) = a_delete.get_session(&req.session_id) {
                        let _ = session
                            .cancel_and_wait(std::time::Duration::from_secs(10))
                            .await;
                        session.close();
                        // The live agent is the one that owns the journal: deleting through it
                        // cannot address a different agent identity than the turn wrote.
                        a_delete
                            .forget_session(session.agent(), session.cwd(), &req.session_id, &context)
                            .await;
                    } else if let Some(cwd) = a_delete.session_workspace(&req.session_id).await {
                        // The registry no longer holds the session (restart, or archived): the
                        // workspace files still have to go, or the next `session/list` shows it.
                        let agent = a_delete.catalog_agent(&cwd);
                        a_delete
                            .forget_session(&agent, &cwd, &req.session_id, &context)
                            .await;
                    }
                    a_delete.remove_session(&req.session_id);
                    responder.respond(DeleteSessionResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SetSessionTitleRequest, responder, cx| {
                    let sid = req.session_id;
                    // The spec requires rejecting a title that is empty after normalization
                    // with `-32602`; whitespace-only counts as empty. We store the trimmed form
                    // and hand it back, which is the normalisation the spec allows.
                    let title = req.title.trim().to_string();
                    if title.is_empty() {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data("session title must not be empty"),
                        );
                    }
                    let Some(mut session) = a_title.get_session(&sid) else {
                        return responder.respond_with_error(
                            agent_client_protocol::v1::schema::Error::session_not_found(sid.clone())
                                .into(),
                        );
                    };
                    session.set_title(title.clone());
                    // Reflect the change now, like the mode/config handlers: the client's
                    // session list must not wait for the next prompt turn.
                    let _ = cx.send_notification(session.session_info_update());
                    a_title.register_session(session);
                    responder.respond(SetSessionTitleResponse::new(title))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SessionStatusRequest, responder, _cx| {
                    match a_status.session_status(&req.session_id).await {
                        Some(status) => responder.respond(SessionStatusResponse::new(status)),
                        None => responder.respond_with_error(
                            agent_client_protocol::v1::schema::Error::session_not_found(
                                req.session_id.clone(),
                            )
                            .into(),
                        ),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: AuthStatusRequest, responder, _cx| {
                    // The protocol forbids using `auth/status` to *demand* authentication, so
                    // this only reports what the host says: credentials present -> `authenticated`,
                    // none at all -> `unauthenticated` (the client may then offer `--setup`).
                    let snapshot = auth_snapshot(Arc::clone(&a_auth)).await;
                    *auth_sent_status
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(snapshot.clone());
                    responder.respond(
                        AuthStatusResponse::new(snapshot.0)
                            .accounts(auth_accounts_to_v1(snapshot.1)),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: QuotaStatusRequest, responder, _cx| {
                    let pools = a_quota.quota_pools();
                    *quota_sent_status
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pools.clone());
                    responder.respond(QuotaStatusResponse::new(pools))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: ListProvidersRequest, responder, _cx| {
                    let providers = crate::providers_admin::advertised(&a_providers).await;
                    responder.respond(ListProvidersResponse::new(providers))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SetProviderRequest, responder, cx| {
                    let id = req.provider_id.to_string();
                    match crate::providers_admin::apply_set(&a_providers_set, req).await {
                        Ok(()) => {
                            if let Some(update) = auth_update_if_changed(
                                Arc::clone(&a_providers_set),
                                &auth_sent_set,
                            )
                            .await
                            {
                                let _ = cx.send_notification(update);
                            }
                            if let Some(update) =
                                quota_update_if_changed(&a_quota_set, &quota_sent_set)
                            {
                                let _ = cx.send_notification(update);
                            }
                            responder.respond(SetProviderResponse::new())
                        }
                        Err(crate::providers_admin::ProviderMutationError::Backend(error)) => {
                            responder.respond_with_error(
                                agent_client_protocol::Error::invalid_params().data(error),
                            )
                        }
                        Err(crate::providers_admin::ProviderMutationError::Unknown) => {
                            responder.respond_with_error(
                                agent_client_protocol::Error::invalid_params()
                                    .data(format!("unknown provider '{id}'")),
                            )
                        }
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: DisableProviderRequest, responder, cx| {
                    let id = req.provider_id.to_string();
                    match crate::providers_admin::apply_disable(&a_providers_disable, &id).await {
                        Ok(()) => {
                            if let Some(update) = auth_update_if_changed(
                                Arc::clone(&a_providers_disable),
                                &auth_sent_disable,
                            )
                            .await
                            {
                                let _ = cx.send_notification(update);
                            }
                            if let Some(update) =
                                quota_update_if_changed(&a_quota_disable, &quota_sent_disable)
                            {
                                let _ = cx.send_notification(update);
                            }
                            responder.respond(DisableProviderResponse::new())
                        }
                        Err(crate::providers_admin::ProviderMutationError::Backend(error)) => {
                            responder.respond_with_error(
                                agent_client_protocol::Error::invalid_params().data(error),
                            )
                        }
                        Err(crate::providers_admin::ProviderMutationError::Unknown) => {
                            responder.respond_with_error(
                                agent_client_protocol::Error::invalid_params().data(format!(
                                    "unknown provider '{id}' is unknown or required"
                                )),
                            )
                        }
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: crate::providers_admin::ProvidersExtRequest, responder, cx| {
                    let mutated = matches!(
                        req.method_name(),
                        crate::providers_admin::REMOVE_METHOD
                            | crate::providers_admin::DEFAULT_METHOD
                    );
                    let result =
                        handle_providers_ext(a_providers_ext.clone(), req, responder).await;
                    if mutated && result.is_ok() {
                        if let Some(update) = auth_update_if_changed(
                            Arc::clone(&a_providers_ext),
                            &auth_sent_ext,
                        )
                        .await
                        {
                            let _ = cx.send_notification(update);
                        }
                        if let Some(update) =
                            quota_update_if_changed(&a_quota_ext, &quota_sent_ext)
                        {
                            let _ = cx.send_notification(update);
                        }
                    }
                    result
                },
                agent_client_protocol::on_receive_request!(),
            ),
        );
        // Protocol router: `initialize` picks the graph. v1 stays the default for every client
        // that does not ask for v2, so the existing wire behaviour is untouched.
        #[cfg(feature = "acp-v2")]
        let handlers = DynConnectTo::new(
            Agent
                .protocol_router()
                .with_v1(handlers)
                .with_v2(super::v2::handlers(Arc::clone(&agent))),
        );
        AcpCodingAgentService {
            agent,
            handlers,
            wakeup,
            wakeup_stop,
        }
    }
}

/// An ACP agent that has not been connected to a transport yet.
///
/// Holds the full handler chain plus the idle-wakeup loop that seeds results background work
/// produced into idle sessions. [`AcpCodingAgent::run_with_transport`] connects one and
/// returns; a host that owns the transport (the `--ws` server builds one service per
/// connection) keeps it and connects it when its transport is ready.
pub struct AcpCodingAgentService {
    agent: Arc<AcpCodingAgent>,
    handlers: DynConnectTo<Client>,
    wakeup: tokio::task::JoinHandle<()>,
    wakeup_stop: Arc<std::sync::atomic::AtomicBool>,
}

impl ConnectTo<Client> for AcpCodingAgentService {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> agent_client_protocol::Result<()> {
        let result = self.handlers.connect_to(client).await;
        // The connection is gone: stop waking sessions nobody is listening to, and release
        // the sessions so a turn that was still running is cancelled instead of finishing
        // into a closed transport (ACP-42).
        self.wakeup_stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.wakeup.abort();
        self.agent.shutdown_sessions().await;
        result
    }
}

/// Runs the idle-wakeup loop for the lifetime of the connection.
///
/// Background results (subagent tasks, offloaded tools, teammate messages) only reach the
/// model on a reasoning step, so a session that went idle with a pending result would stay
/// silent until the user typed again. This loop is the ACP counterpart of the harness
/// `WakeupDispatcher`: it drains the wakeup queue each producer writes to and gives the
/// named session the turn it is missing.
///
/// A wakeup that lands while the session is running is **deferred, not dropped**: the running
/// turn only reads the result if it reaches another reasoning step, and a turn that is
/// already wrapping up would leave it unserved. Deferred entries are retried each tick until
/// the session goes idle; the turn's own `run_wakeup` guard drops the retry when that turn
/// already consumed the result, so an empty turn is never started. One attempt per idle
/// period, like the dispatcher, so a failing turn is not retried in a loop.
fn spawn_wakeup_loop(
    agent: Arc<AcpCodingAgent>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Long enough to be free when nothing is pending, short enough that a finished
        // subagent's summary shows up while the user is still looking at the session.
        const TICK: std::time::Duration = std::time::Duration::from_millis(500);
        // Sessions that asked to be woken while their turn was still running.
        let mut deferred: std::collections::HashMap<String, ()> = std::collections::HashMap::new();
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(TICK).await;
            let sessions: Vec<AcpAgentSession> = {
                let registry = agent
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                registry.values().cloned().collect()
            };
            // Sessions built from the same workspace share one bus, so whichever of them
            // drains first collects every entry; the second drain is empty.
            for session in sessions {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                for target_id in session.drain_wakeup_requests().await {
                    deferred.insert(target_id, ());
                }
            }
            // Serve everything that is now idle; keep the sessions still running.
            for target_id in std::mem::take(&mut deferred).into_keys() {
                let target = {
                    let registry = agent
                        .sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    registry.get(&target_id).cloned()
                };
                let Some(mut target) = target else {
                    // Unknown or evicted session: nothing to wake.
                    continue;
                };
                if target.is_closed() {
                    continue;
                }
                if target.is_running() {
                    deferred.insert(target_id, ());
                    continue;
                }
                target.run_wakeup().await;
            }
        }
    })
}

/// Handles `_acp_extends/session/respond`: converts the wire answers and hands them to the
/// session runtime, which continues the suspended turn.
pub(crate) async fn handle_ext_respond<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtRespondRequest,
    responder: agent_client_protocol::Responder<serde_json::Value, P>,
) -> Result<(), agent_client_protocol::Error> {
    let params = req.params;
    let answers = match params.to_answers() {
        Ok(answers) => answers,
        Err(error) => {
            return responder
                .respond_with_error(agent_client_protocol::Error::invalid_params().data(error));
        }
    };
    let session_id = SessionId::new(params.session_id);
    let session = match agent.get_session(&session_id) {
        Some(session) => session,
        None => {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::session_not_found(session_id).into(),
            );
        }
    };
    match session.respond(answers).await {
        Ok(_) => responder.respond(serde_json::Value::Object(serde_json::Map::new())),
        Err(error) => responder.respond_with_error(
            agent_client_protocol::Error::internal_error().data(error.to_string()),
        ),
    }
}

/// Handles `_acp_extends/session/steer`: folds one message into the turn the session is
/// executing and answers which turn it reached.
pub(crate) async fn handle_ext_steer<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtSteerRequest,
    responder: agent_client_protocol::Responder<crate::ext::ExtSteerResult, P>,
) -> Result<(), agent_client_protocol::Error> {
    let params = req.params;
    if let Err(error) = params.validate() {
        return responder
            .respond_with_error(agent_client_protocol::Error::invalid_params().data(error));
    }
    let session_id = SessionId::new(params.session_id.clone());
    let session = match agent.get_session(&session_id) {
        Some(session) => session,
        None => {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::session_not_found(session_id).into(),
            );
        }
    };
    match session.steer(params.text, &params.client_request_id).await {
        Ok(turn_id) => responder.respond(crate::ext::ExtSteerResult { turn_id }),
        Err(error) => {
            responder.respond_with_error(agent_client_protocol::Error::internal_error().data(error))
        }
    }
}

/// Handles `_acp_extends/session/queue`: admits the message as its own turn and answers before
/// it runs.
pub(crate) async fn handle_ext_queue<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtQueueRequest,
    responder: agent_client_protocol::Responder<crate::ext::ExtQueueResult, P>,
) -> Result<(), agent_client_protocol::Error> {
    let params = req.params;
    if let Err(error) = params.validate() {
        return responder
            .respond_with_error(agent_client_protocol::Error::invalid_params().data(error));
    }
    let session_id = SessionId::new(params.session_id.clone());
    let session = match agent.get_session(&session_id) {
        Some(session) => session,
        None => {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::session_not_found(session_id).into(),
            );
        }
    };
    match session
        .queue(params.content, &params.client_request_id)
        .await
    {
        Ok((turn_id, position)) => {
            responder.respond(crate::ext::ExtQueueResult { turn_id, position })
        }
        Err(error) => {
            responder.respond_with_error(agent_client_protocol::Error::internal_error().data(error))
        }
    }
}

/// Handles `_acp_extends/session/queue/list`: the session's unfinished turns, in run order.
pub(crate) async fn handle_ext_queue_list<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtQueueListRequest,
    responder: agent_client_protocol::Responder<crate::ext::ExtQueueListResult, P>,
) -> Result<(), agent_client_protocol::Error> {
    let session_id = SessionId::new(req.params.session_id.clone());
    let session = match agent.get_session(&session_id) {
        Some(session) => session,
        None => {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::session_not_found(session_id).into(),
            );
        }
    };
    match session.queued().await {
        Ok(items) => responder.respond(crate::ext::ExtQueueListResult { items }),
        Err(error) => {
            responder.respond_with_error(agent_client_protocol::Error::internal_error().data(error))
        }
    }
}

/// Handles `_acp_extends/session/queue/remove`: withdraws a queued turn before it runs.
pub(crate) async fn handle_ext_queue_remove<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtQueueRemoveRequest,
    responder: agent_client_protocol::Responder<crate::ext::ExtQueueRemoveResult, P>,
) -> Result<(), agent_client_protocol::Error> {
    let params = req.params;
    let session_id = SessionId::new(params.session_id.clone());
    let session = match agent.get_session(&session_id) {
        Some(session) => session,
        None => {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::session_not_found(session_id).into(),
            );
        }
    };
    match session
        .remove_queued(&params.turn_id, &params.client_request_id)
        .await
    {
        Ok(removed) => responder.respond(crate::ext::ExtQueueRemoveResult {
            turn_id: params.turn_id,
            removed,
        }),
        Err(error) => {
            responder.respond_with_error(agent_client_protocol::Error::internal_error().data(error))
        }
    }
}

/// Handles `_acp_extends/session/pause`: suspends the running turn where it is.
pub(crate) async fn handle_ext_pause<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtPauseRequest,
    responder: agent_client_protocol::Responder<crate::ext::ExtPauseResult, P>,
) -> Result<(), agent_client_protocol::Error> {
    let params = req.params;
    let session_id = SessionId::new(params.session_id.clone());
    let session = match agent.get_session(&session_id) {
        Some(session) => session,
        None => {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::session_not_found(session_id).into(),
            );
        }
    };
    match session.pause(&params.client_request_id).await {
        Ok((turn_id, status)) => responder.respond(crate::ext::ExtPauseResult { turn_id, status }),
        Err(error) => {
            responder.respond_with_error(agent_client_protocol::Error::internal_error().data(error))
        }
    }
}

/// Handles `_acp_extends/session/resume`: continues a paused turn and streams it to the client.
///
/// Runs on a spawned task like a prompt: a long-running handler would block the dispatch loop, so
/// a `session/cancel` (or another request) could never be read while the turn runs.
/// Continues a paused turn and returns its stop reason.
///
/// Protocol-agnostic: the caller says how v1 session notifications reach its own wire, so the
/// v1 and v2 graphs share one implementation (v2 wraps the sink with a conversion).
pub(crate) async fn resume_turn_core<F>(
    agent: &AcpCodingAgent,
    params: &crate::ext::ExtResumeParams,
    emit: F,
) -> Result<crate::ext::ExtResumeResult, agent_client_protocol::Error>
where
    F: Fn(agent_client_protocol::v1::schema::SessionNotification) + Send + Sync + 'static,
{
    let session_id = SessionId::new(params.session_id.clone());
    let Some(session) = agent.get_session(&session_id) else {
        return Err(agent_client_protocol::v1::schema::Error::session_not_found(session_id).into());
    };
    let turn_id = params.turn_id.clone();
    let outcome = session
        .resume_turn(&turn_id, &params.client_request_id, move |notification| {
            emit(notification);
        })
        .await;
    let warnings = session.turn_warnings_response();
    match outcome {
        Ok(stop) => Ok(crate::ext::ExtResumeResult {
            turn_id,
            stop_reason: serde_json::to_value(&stop)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
            warnings,
        }),
        Err(error) => Err(agent_client_protocol::Error::internal_error().data(error)),
    }
}

async fn handle_ext_resume(
    agent: Arc<AcpCodingAgent>,
    req: crate::ext::ExtResumeRequest,
    responder: agent_client_protocol::v1::Responder<crate::ext::ExtResumeResult>,
    cx: agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
) -> Result<(), agent_client_protocol::Error> {
    let emit_cx = cx.clone();
    cx.spawn(async move {
        let emit = move |notification| {
            let _ = emit_cx.send_notification(notification);
        };
        match resume_turn_core(&agent, &req.params, emit).await {
            Ok(result) => responder.respond(result),
            Err(error) => responder.respond_with_error(error),
        }
    })?;
    Ok(())
}

/// Shared tail of `session/new`, `session/load` and `session/resume`.
///
/// All three finish the same way once their session value exists: adopt the extra workspace
/// directories, bind the live client, bridge the declared MCP servers off the handler task,
/// and snapshot the config options / modes the response carries. Only session creation and
/// (for `load`) the transcript replay differ.
fn bind_opened_session(
    mut session: AcpAgentSession,
    additional_directories: Vec<std::path::PathBuf>,
    mcp_servers: &[agent_client_protocol::v1::schema::McpServer],
    cx: &agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
) -> agent_client_protocol::Result<(
    AcpAgentSession,
    Vec<agent_client_protocol::v1::schema::SessionConfigOption>,
    agent_client_protocol::v1::schema::SessionModeState,
)> {
    session.set_additional_directories(additional_directories);
    // 建会话时就绑上连接：会话空闲（没跑 prompt）时也要能收到
    // `config_option_update`（供应商增删改后刷新模型下拉）。
    session.set_client(AcpClientHandle::new(cx.clone()));
    // Bridge the client's MCP servers on a spawned task: an ACP server's `tools/list` is an
    // `mcp/message` request whose reply can only be routed by the dispatch loop that is running
    // this handler. Awaiting it here deadlocks that loop until `MCP_CONNECT_TIMEOUT` (60s per
    // server), so the request stalls and the tools never reach the toolkit.
    if !mcp_servers.is_empty() {
        let bridging = session.clone();
        let servers = mcp_servers.to_vec();
        cx.spawn(async move {
            bridging.apply_mcp_servers(&servers).await;
            Ok(())
        })?;
    }
    let config_options = session.config_options();
    let modes = session.session_mode_state();
    Ok((session, config_options, modes))
}

/// Answers one `_acp_extends/providers/*` request.
///
/// The extension methods are protocol-agnostic, so both graphs call this one implementation.
pub(crate) async fn handle_providers_ext<P: agent_client_protocol::Protocol>(
    agent: Arc<AcpCodingAgent>,
    req: crate::providers_admin::ProvidersExtRequest,
    responder: agent_client_protocol::Responder<serde_json::Value, P>,
) -> Result<(), agent_client_protocol::Error> {
    if !agent.manage_providers {
        return responder.respond_with_error(agent_client_protocol::Error::method_not_found());
    }
    let method = req.method_name().to_string();
    match crate::providers_admin::run_extension(&method, req.params).await {
        Ok((value, models)) => {
            if let Some(models) = models {
                agent.replace_models(models);
            }
            responder.respond(value)
        }
        Err(error) => responder.respond_with_error(error),
    }
}

/// Whether `session_id` names a subagent's session (`sub-<uuid>`, as minted by `agent_spawn`)
/// rather than a user session.
///
/// Subagents journal under their own key, so a workspace's session index contains them. They
/// are not user-facing sessions: listing one would offer `session/load` on a transcript the
/// client never opened, and `session/delete` would remove a child a live parent still uses.
fn is_subagent_session(session_id: &SessionId) -> bool {
    session_id.to_string().starts_with("sub-")
}

/// Orders `session/list` entries: most recently active first.
///
/// Session ids are opaque (`session-<uuid>`), so ordering by id put an arbitrary session at
/// the top of the client's picker. The id is the tie-breaker, which keeps pagination
/// deterministic for sessions written in the same millisecond. A session without a recorded
/// activity time (never prompted) sorts last.
fn sort_session_infos(infos: &mut [SessionInfo]) {
    infos.sort_by(|a, b| match (&a.updated_at, &b.updated_at) {
        (Some(left), Some(right)) => right
            .cmp(left)
            .then_with(|| a.session_id.to_string().cmp(&b.session_id.to_string())),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.session_id.to_string().cmp(&b.session_id.to_string()),
    });
}

/// Validates a client-supplied `systemPrompt` on a session lifecycle request (ACP-38).
///
/// Only `append` mode is implemented: the text is layered on top of our own
/// instructions, so the coding rules and tool guidance stay in force. Any other mode
/// is rejected with `-32602` instead of being silently downgraded — the spec forbids
/// the downgrade, and silently honouring `override` would hand the client's prompt
/// authority over our safety instructions.
fn system_prompt_text(
    prompt: Option<SystemPrompt>,
) -> Result<Option<String>, agent_client_protocol::Error> {
    let Some(prompt) = prompt else {
        return Ok(None);
    };
    if prompt.mode != SystemPromptMode::Append {
        return Err(agent_client_protocol::Error::new(
            agent_client_protocol::ErrorCode::INVALID_PARAMS,
            format!(
                "unsupported systemPrompt mode {:?}; only `append` is supported",
                prompt.mode
            ),
        )
        .data(serde_json::json!({ "supportedModes": ["append"] })));
    }
    let mut text = String::new();
    for block in prompt.content {
        match block {
            ContentBlock::Text(TextContent { text: chunk, .. }) => {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&chunk);
            }
            other => {
                return Err(agent_client_protocol::Error::new(
                    agent_client_protocol::ErrorCode::INVALID_PARAMS,
                    format!(
                        "unsupported systemPrompt content block; only `text` is supported ({other:?})"
                    ),
                )
                .data(serde_json::json!({ "supportedContentBlocks": ["text"] })));
            }
        }
    }
    if text.trim().is_empty() {
        return Err(agent_client_protocol::Error::new(
            agent_client_protocol::ErrorCode::INVALID_PARAMS,
            "systemPrompt content must contain non-empty text",
        ));
    }
    Ok(Some(text))
}

/// Builder for [`AcpCodingAgent`].
#[derive(Default)]
pub struct AcpCodingAgentBuilder {
    name: Option<String>,
    model_factory: Option<Box<dyn Fn(PathBuf, &str) -> HarnessAgent + Send + Sync>>,
    session_factory: Option<Arc<dyn Fn(SessionBuild) -> HarnessAgent + Send + Sync>>,
    models: Vec<ModelChoice>,
    modes: Vec<ModeChoice>,
    max_sessions: Option<usize>,
    model_builder: Option<Arc<dyn Fn(&str, &str) -> Result<Arc<dyn Model>, String> + Send + Sync>>,
    auth_probe: Option<Arc<dyn Fn() -> AuthState + Send + Sync>>,
    auth_accounts_probe: Option<Arc<dyn Fn() -> Vec<AuthAccountInfo> + Send + Sync>>,
    quota_probe: Option<Arc<dyn Fn() -> Vec<QuotaPool> + Send + Sync>>,
    manage_providers: bool,
}

impl AcpCodingAgentBuilder {
    /// Sets the agent display name.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the factory used to build a [`HarnessAgent`] per session. The
    /// second argument is the freshly assigned ACP session id, so callers can
    /// derive per-session request headers (e.g. `x-opencode-session`).
    ///
    /// This factory does not receive the client-supplied `systemPrompt` (ACP-38);
    /// use [`session_factory`](Self::session_factory) if the session must honour it.
    /// Consequently the `systemPrompt` capability is **not** advertised for an agent
    /// built this way, and a request that carries one is rejected with `-32602`.
    pub fn model_factory(
        mut self,
        factory: impl Fn(PathBuf, &str) -> HarnessAgent + Send + Sync + 'static,
    ) -> Self {
        self.model_factory = Some(Box::new(factory));
        self
    }

    /// Sets the capability-aware factory used to build a [`HarnessAgent`] per
    /// session. Takes precedence over [`model_factory`](Self::model_factory).
    ///
    /// Use this instead of [`model_factory`](Self::model_factory) when the agent
    /// must expose capability-gated tools (e.g. `ask_user`, which requires
    /// `elicitation.form`) that subagents should inherit.
    pub fn session_factory(
        mut self,
        factory: impl Fn(SessionBuild) -> HarnessAgent + Send + Sync + 'static,
    ) -> Self {
        self.session_factory = Some(Arc::new(factory));
        self
    }

    /// Sets the available models advertised to the client.
    pub fn models(mut self, models: Vec<ModelChoice>) -> Self {
        self.models = models;
        self
    }

    /// Sets the available modes advertised to the client.
    pub fn modes(mut self, modes: Vec<ModeChoice>) -> Self {
        self.modes = modes;
        self
    }

    /// 让 `providers/*` 读写宿主的模型配置文件（内置 agent 用）。
    ///
    /// 开启后 `providers/set` 可以新建条目，模型表随 `_meta.models` 一起下发；
    /// 写入成功会把新的模型列表推给每个活会话。
    pub fn manage_providers(mut self, manage: bool) -> Self {
        self.manage_providers = manage;
        self
    }

    /// 设置会话注册表上限（嵌入式优化，默认 1）。
    pub fn max_sessions(mut self, max: usize) -> Self {
        self.max_sessions = Some(max);
        self
    }

    /// Installs the resolver used for dynamic model switching: builds a live
    /// [`Model`] from a model id when the client selects a different model
    /// (takes effect on the next prompt).
    pub fn model_builder(
        mut self,
        builder: impl Fn(&str, &str) -> Result<Arc<dyn Model>, String> + Send + Sync + 'static,
    ) -> Self {
        self.model_builder = Some(Arc::new(builder));
        self
    }

    /// Installs the answer `auth/status` reports (`not_required` by default).
    pub fn auth_probe(mut self, probe: impl Fn() -> AuthState + Send + Sync + 'static) -> Self {
        self.auth_probe = Some(Arc::new(probe));
        self
    }

    /// Installs the accounts reported by auth/status (display only; never secrets).
    pub fn auth_accounts_probe(
        mut self,
        probe: impl Fn() -> Vec<AuthAccountInfo> + Send + Sync + 'static,
    ) -> Self {
        self.auth_accounts_probe = Some(Arc::new(probe));
        self
    }

    /// Installs the quota snapshot reported by `quota/status` (empty by default).
    pub fn quota_probe(
        mut self,
        probe: impl Fn() -> Vec<QuotaPool> + Send + Sync + 'static,
    ) -> Self {
        self.quota_probe = Some(Arc::new(probe));
        self
    }

    /// Builds the [`AcpCodingAgent`].
    pub fn build(self) -> Result<AcpCodingAgent, Box<dyn std::error::Error>> {
        let factory = self
            .model_factory
            .map(|f| -> Box<dyn Fn(PathBuf, &str) -> HarnessAgent + Send + Sync> { f })
            .unwrap_or_else(|| Box::new(default_model_factory));
        let mut agent =
            AcpCodingAgent::new(move |cwd, sid| factory(cwd, sid), self.models, self.modes);
        agent.session_factory = self.session_factory;
        agent.model_builder = self.model_builder;
        if let Some(name) = self.name {
            agent = agent.with_name(name);
        }
        if let Some(max) = self.max_sessions {
            agent = agent.with_max_sessions(max);
        }
        if let Some(probe) = self.auth_probe {
            agent = agent.with_auth_probe(move || probe());
        }
        if let Some(probe) = self.auth_accounts_probe {
            agent = agent.with_auth_accounts_probe(move || probe());
        }
        if let Some(probe) = self.quota_probe {
            agent.quota_probe = probe;
        }
        agent.manage_providers = self.manage_providers;
        Ok(agent)
    }
}
/// Handles `_acp_extends/fs/list`: lists directories on the agent host so a remote client
/// can pick a session `cwd` without being able to browse the whole disk.
pub(crate) async fn handle_ext_fs_list<P: agent_client_protocol::Protocol>(
    req: crate::ext::ExtFsListRequest,
    responder: agent_client_protocol::Responder<crate::ext::ExtFsListResult, P>,
) -> Result<(), agent_client_protocol::Error> {
    let roots = crate::ext::fs_list_roots();
    let requested = req
        .params
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let result = match requested {
        Some(raw) => {
            crate::ext::list_directories(std::path::Path::new(raw), &roots, req.params.limit)
        }
        None => Ok(crate::ext::roots_listing(&roots)),
    };
    match result {
        Ok(listing) => responder.respond(listing),
        Err(message) => responder
            .respond_with_error(agent_client_protocol::Error::invalid_params().data(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::sort_session_infos;
    use agent_client_protocol::v1::schema::{SessionId, SessionInfo};

    /// A model that is never called: the policy test only inspects the built agent.
    struct StubModel;

    #[async_trait::async_trait]
    impl agentscope_core::model::Model for StubModel {
        fn stream(
            &self,
            _messages: Vec<agentscope_core::message::Msg>,
            _tools: Vec<agentscope_core::model::ToolSchema>,
            _options: agentscope_core::model::GenerateOptions,
        ) -> futures::stream::BoxStream<
            '_,
            agentscope_core::error::Result<agentscope_core::model::ChatResponse>,
        > {
            Box::pin(futures::stream::empty())
        }

        fn model_name(&self) -> &str {
            "stub"
        }
    }

    #[test]
    fn slow_tool_calls_are_offloaded_instead_of_cut_at_the_core_default() {
        // Core's default policy (`ExecutionConfig::tool_defaults`) cancels any tool at 300s,
        // which made a `timeout: 1200` shell call look like a tool failure. The host policy
        // must (a) hand the model a placeholder at 240s and keep the call running, and (b) keep
        // the executor ceiling above that so the background run is not cut.
        let dir = std::env::temp_dir().join(format!("acp_tool_policy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let builder = super::HarnessAgent::builder()
            .name("tool-policy")
            .model(std::sync::Arc::new(StubModel))
            .cwd(dir.clone())
            .workspace(dir.join("ws"));

        let agent = super::with_tool_execution_policy(builder).build();

        assert_eq!(
            agent.async_tool_timeout(),
            Some(super::TOOL_OFFLOAD_TIMEOUT),
            "without an offload timeout the model waits on the command until it is cut"
        );
        let policy = agent
            .toolkit()
            .config()
            .execution_config
            .clone()
            .expect("the host must install a tool execution policy");
        assert_eq!(policy.timeout, Some(super::TOOL_EXECUTION_TIMEOUT));
        assert_eq!(policy.max_attempts, Some(1), "a command must not be re-run");
        assert!(
            super::TOOL_OFFLOAD_TIMEOUT < super::TOOL_EXECUTION_TIMEOUT,
            "a background run would be cut by the executor before it can finish"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn info(id: &str, updated_at: Option<&str>) -> SessionInfo {
        let info = SessionInfo::new(SessionId::new(id), std::path::PathBuf::from("/tmp"));
        match updated_at {
            Some(at) => info.updated_at(at),
            None => info,
        }
    }

    #[test]
    fn an_unusable_compaction_window_falls_back_to_the_attribute() {
        // No usable override must fall back to the attribute, so a typo or a zero cannot
        // silently disable compaction.
        let parse = |raw: Option<&str>| {
            super::parse_compaction_window_value(raw).unwrap_or(super::ACP_CONTEXT_WINDOW_TOKENS)
        };
        assert_eq!(parse(None), super::ACP_CONTEXT_WINDOW_TOKENS);
        assert_eq!(parse(Some(" 300000 ")), 300_000);
        assert_eq!(parse(Some("0")), super::ACP_CONTEXT_WINDOW_TOKENS);
        assert_eq!(parse(Some("256k")), super::ACP_CONTEXT_WINDOW_TOKENS);
    }

    #[test]
    fn the_compaction_trigger_follows_the_model_window() {
        // A 1M-window catalog model (`opencode-go/deepseek-v4.1-flash`) must not be summarized at
        // the 256k fallback's 218k: the compiler budgets against the model's own window.
        assert_eq!(
            super::compaction_trigger_for_window(1_000_000, None),
            super::trigger_for_window(1_000_000)
        );
        assert!(
            super::compaction_trigger_for_window(1_000_000, None) > 800_000,
            "a 1M window must not compact at the 256k fallback's 218k"
        );
        // A 128k-window model (`glm*` in the window table) compacts below the input limit (~114k)
        // instead of never firing the proactive trigger.
        let small = super::compaction_trigger_for_window(128_000, None);
        assert_eq!(small, super::trigger_for_window(128_000));
        assert!(
            small < 114_688,
            "the 128k trigger {small} must stay below the input limit"
        );
        // An unknown window falls back to the ACP attribute.
        assert_eq!(super::compaction_trigger_for_window(0, None), 218_419);
    }

    #[test]
    fn an_explicit_compaction_window_wins_over_the_model_window() {
        assert_eq!(
            super::resolve_compaction_window(1_000_000, Some(256_000)),
            256_000
        );
        assert_eq!(
            super::resolve_compaction_window(128_000, Some(400_000)),
            400_000
        );
        assert_eq!(
            super::resolve_compaction_window(0, None),
            super::ACP_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(super::resolve_compaction_window(128_000, None), 128_000);
    }

    #[test]
    fn the_catalog_cache_drops_another_directory_when_it_is_full() {
        // Each cached catalog agent is a whole `HarnessAgent`; without a bound, listing sessions
        // in many directories would keep one agent alive per directory.
        let keys = vec![
            std::path::PathBuf::from("/a"),
            std::path::PathBuf::from("/b"),
        ];
        let cwd = std::path::PathBuf::from("/c");
        let stale = super::catalog_eviction(keys.iter(), &cwd).expect("an eviction candidate");
        assert_ne!(stale.as_path(), cwd.as_path());
        assert!(keys.contains(stale));
    }

    #[test]
    fn the_catalog_cache_keeps_the_only_entry_being_replaced() {
        let keys = vec![std::path::PathBuf::from("/a")];
        let cwd = std::path::PathBuf::from("/a");
        assert!(super::catalog_eviction(keys.iter(), &cwd).is_none());
    }

    #[test]
    fn the_session_list_orders_by_last_activity_not_by_id() {
        // Regression: ordering by session id put an arbitrary session first, because the id is
        // an opaque uuid (`session-<uuid>`) with no time in it.
        let mut infos = vec![
            info("session-aaa", Some("2026-10-27T10:00:00Z")),
            info("session-zzz", Some("2026-10-28T10:00:00Z")),
            info("session-never-prompted", None),
            info("session-mmm", Some("2026-10-27T10:00:00Z")),
        ];
        sort_session_infos(&mut infos);
        let ids: Vec<String> = infos
            .iter()
            .map(|info| info.session_id.to_string())
            .collect();
        assert_eq!(
            ids,
            vec![
                "session-zzz",
                // Same timestamp: the id is the tie-breaker, so pagination stays stable.
                "session-aaa",
                "session-mmm",
                "session-never-prompted",
            ]
        );
    }

    /// ACP-38: only `append` is implemented, and the text is joined from text blocks.
    #[test]
    fn a_client_system_prompt_is_only_accepted_in_append_mode() {
        use agent_client_protocol::v1::schema::{
            ContentBlock, SystemPrompt, SystemPromptMode, TextContent,
        };

        assert_eq!(super::system_prompt_text(None).unwrap(), None);

        let append = SystemPrompt::new(vec![
            ContentBlock::Text(TextContent::new("rule one")),
            ContentBlock::Text(TextContent::new("rule two")),
        ]);
        assert_eq!(
            super::system_prompt_text(Some(append)).unwrap().as_deref(),
            Some("rule one\n\nrule two")
        );

        // `override` would hand the client authority over our coding rules, so it is
        // rejected rather than downgraded to `append` (the spec forbids the downgrade).
        let overridden = SystemPrompt::new(vec![ContentBlock::Text(TextContent::new("hijack"))])
            .mode(SystemPromptMode::Override);
        let error = super::system_prompt_text(Some(overridden)).unwrap_err();
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);

        // Empty / whitespace-only content must not create a session with no instructions.
        let blank = SystemPrompt::new(vec![ContentBlock::Text(TextContent::new("   "))]);
        let error = super::system_prompt_text(Some(blank)).unwrap_err();
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
    }

    /// ACP-42: once the connection is gone nothing can consume a turn's output, so every
    /// session must be closed (which cancels its running turn) and dropped.
    #[test]
    fn a_session_whose_model_vanished_falls_back_to_the_new_first_model() {
        use agent_client_protocol::v1::schema::{SessionConfigKind, SessionId};

        let dir = std::env::temp_dir().join(format!("acp_set_models_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let agent = super::HarnessAgent::builder()
            .name("set-models")
            .model(std::sync::Arc::new(StubModel))
            .cwd(dir.clone())
            .workspace(dir.join("ws"))
            .build();
        let choice = |id: &str| super::ModelChoice {
            id: id.to_string(),
            name: id.to_string(),
            provider: None,
            catalog_key: None,
            base_url: None,
        };
        let mut session = super::AcpAgentSession::new(
            SessionId::new("session-set-models"),
            dir.clone(),
            agent,
            vec![choice("gone"), choice("kept")],
            crate::config::default_modes(),
        );
        session.set_model("gone");

        // The provider was removed or renamed: the new list no longer holds the selected model.
        session.set_models(vec![choice("kept"), choice("fresh")]);

        let current = session
            .config_options()
            .into_iter()
            .find_map(|option| match option.kind {
                SessionConfigKind::Select(select) => Some(select.current_value.to_string()),
                _ => None,
            })
            .expect("the model option");
        assert_eq!(
            current, "kept",
            "a currentValue outside the option list renders an empty model picker"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quota_capability_is_advertised_and_empty_by_default() {
        let agent = super::AcpCodingAgent::builder()
            .build()
            .expect("build AcpCodingAgent");
        assert_eq!(
            agent.capabilities().quota,
            Some(agent_client_protocol::v1::schema::QuotaCapabilities::new())
        );
        assert!(agent.quota_pools().is_empty());
    }

    #[test]
    fn quota_update_is_only_sent_when_the_snapshot_changes() {
        use super::{quota_update_if_changed, QuotaPool};

        let agent = super::AcpCodingAgent::builder()
            .quota_probe(|| vec![QuotaPool::new("plan", vec![])])
            .build()
            .expect("build AcpCodingAgent");
        let sent = std::sync::Arc::new(std::sync::Mutex::new(None));
        // Before initialize nobody may be notified.
        assert!(quota_update_if_changed(&agent, &sent).is_none());
        agent
            .client_support
            .set_capabilities(agent_client_protocol::v1::schema::ClientCapabilities::new());
        let first = quota_update_if_changed(&agent, &sent).expect("first snapshot");
        assert_eq!(first.pools.len(), 1);
        assert!(
            quota_update_if_changed(&agent, &sent).is_none(),
            "the same snapshot must not be repeated"
        );
    }

    #[test]
    fn quota_exceeded_error_carries_schema_data() {
        use agent_client_protocol::v1::schema::{QuotaExceededErrorData, QuotaPoolId};

        let error = super::quota_exceeded_error(
            Some("plan"),
            Some("five_hour"),
            Some("2026-10-06T18:00:00Z"),
        );
        assert_eq!(error.code, agent_client_protocol::ErrorCode::QUOTA_EXCEEDED);
        let data: QuotaExceededErrorData =
            serde_json::from_value(error.data.expect("quota error data")).unwrap();
        assert_eq!(data.pool_id, Some(QuotaPoolId::new("plan")));
        assert_eq!(
            data.meter_id.map(|id| id.to_string()).as_deref(),
            Some("five_hour")
        );
        assert_eq!(data.resets_at.as_deref(), Some("2026-10-06T18:00:00Z"));
    }

    #[tokio::test]
    async fn a_terminated_connection_releases_its_sessions() {
        use agent_client_protocol::v1::schema::SessionId;

        struct StubModel;

        #[async_trait::async_trait]
        impl agentscope_core::model::Model for StubModel {
            fn stream(
                &self,
                _messages: Vec<agentscope_core::message::Msg>,
                _tools: Vec<agentscope_core::model::ToolSchema>,
                _options: agentscope_core::model::GenerateOptions,
            ) -> futures::stream::BoxStream<
                '_,
                agentscope_core::error::Result<agentscope_core::model::ChatResponse>,
            > {
                Box::pin(futures::stream::once(async {
                    Ok(agentscope_core::model::ChatResponse::builder()
                        .content(vec![agentscope_core::message::ContentBlock::Text(
                            agentscope_core::message::TextBlock::new("done"),
                        )])
                        .build())
                }))
            }

            fn model_name(&self) -> &str {
                "stub"
            }
        }

        let root =
            std::env::temp_dir().join(format!("agentscope_acp_shutdown_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root_for_factory = root.clone();
        let agent = super::AcpCodingAgent::builder()
            .model_factory(move |cwd: std::path::PathBuf, session_id: &str| {
                agentscope_harness::agent::HarnessAgent::builder()
                    .name("shutdown-test")
                    .model(std::sync::Arc::new(StubModel))
                    .session_id(session_id)
                    .cwd(cwd)
                    .workspace(root_for_factory.join(".agentscope").join("workspace"))
                    .disable_memory_hooks()
                    .max_iters(1)
                    .build()
            })
            .build()
            .expect("build AcpCodingAgent");

        let session_id = SessionId::new("session-shutdown");
        let session = agent.create_session(
            session_id.clone(),
            root.clone(),
            None,
            Vec::new(),
            Vec::new(),
        );
        let handle = session.clone();
        agent.register_session(session);
        assert!(agent.get_session(&session_id).is_some());

        agent.shutdown_sessions().await;

        assert!(
            handle.is_closed(),
            "shutdown must close the session so its running turn is cancelled"
        );
        assert!(
            agent.get_session(&session_id).is_none(),
            "the registry must be drained"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
