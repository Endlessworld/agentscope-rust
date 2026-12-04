# HARNESS 模块迁移 — 跨会话进度跟踪文件（Gap Tracker）

> **用途**：本文件是 **HARNESS** 模块迁移的**单一事实来源**（自 2026-10-31 起）。开工前必须读本文件 + `docs/migrations/extensions/EXTENSIONS_GAP_TRACKER.md`；完成后更新对应条目的 `执行状态`。切勿臆断代码现状——以本文件 + 源码 + `git status` + 实际 `cargo` 验证为准。
>
> **取代关系**：本文件**取代**根目录 `GAP_TRACKER.md`（GAP-001..GAP-305，2026-10-21 收尾，全部 `DONE`/`MATCHES_JAVA`）与 `docs/migrations/MIGRATION_GAP_TRACKER.md` §3「agentscope-harness 详细缺口清单」中 harness 相关段落的口径。被取代文件**保持原样不删不改**，其条目编号（`GAP-1xx/2xx/3xx`）在本文件内**不复用**。
>
> **Java 源码**：`D:\IdeaProjects\agentscope-java\agentscope-harness\src\main\java`（`main` @ `1524b3191`）
> **Rust 目标**：`crates/agentscope-harness/`（配套：`crates/agentscope-extensions-acp/`）

## 0. 如何阅读本文件

- **执行状态**取值：`待办` / `进行中` / `已完成` / `设计决定（不迁移）` / `待裁定`。
- **优先级**：P0=核心链路 / 生产阻断；P1=重要能力缺失或语义偏离；P2=增强 / 长尾 / 测试密度。
- **证据门槛**：Java 侧写 `相对路径#符号`；Rust 侧写 `文件:行`，或用 2–3 个同义词 `rg` 零命中交叉验证。**「没看到调用」不等于「未实现」**。
- 编号：缺口 `HARNESS-NN`（本文件内唯一、单调递增）；差异 `HARNESS-DNN`（不迁移）/ `HARNESS-XNN`（已知差异）。`§3.5` 的编号是**本轮唯一编号体系**。
- 本文件只写**现行状态**（§0–§5）；执行过程/回执/反向验证明细写 `docs/migrations/extensions/history/HARNESS__MIGRATION_HISTORY.md`，本文件只在 §6 留链接。

## 1. 模块概览

| 项 | 内容 |
|---|---|
| Java 模块 | `agentscope-harness`（单一包 `io.agentscope.harness.agent.**`） |
| Java 规模（2026-10-31 实测） | **295** 个 `.java` / **≈53.3k** 行（主代码）；`src/test` **192** 个 `.java` |
| Rust crate | `crates/agentscope-harness`（`src` **162** 个 `.rs` / **70,829** 行；`tests/` **44** 个 `.rs`）；`src` 内测试属性 **826** 处、`tests/` 内 **278** 处（静态计数 `rg -c '#\[(tokio::)?test\]'`，2026-12-04 第二轮；未跑 cargo；旧记 827 为 regex/口径漂移，其中 7 处标 `#[ignore = "retired: ..."]`，均为已退役的旧压缩/预算行为） |
| 迁移波次 | core-adjacent（非 extensions 波次）；ACP 独立为 `crates/agentscope-extensions-acp` |
| 当前状态 | **主体已迁移、生产可用**；复核发现的 2 处「文件已落盘但未接线」（HARNESS-04/05）与 HARNESS-01/09 装配缺口已于 2026-10-31 完成接线并补真实 `build()` 回归；原 1 处 **P0 待裁定**（HARNESS-15）已去重退役，执行归 acp crate 的 `ACP-01`，本 crate P0 归零 |

> 执行记录见 [history/HARNESS__MIGRATION_HISTORY.md](./history/HARNESS__MIGRATION_HISTORY.md)。




## 2. Java 包与 Rust 映射（逐包）

结论口径：`已迁移` = 该包全部 Java 类在 Rust 有对应且已接线；`部分迁移` = 主要类在、长尾/装配缺；`未迁移` = 包内无对应实现；`设计决定` = 有意不迁（见 §4.3.1）。

| Java 包 | 文件/行 | Rust 对应 | 结论 | 装配是否真接线（源码核验） |
|---|---|---|---|---|
| `agent`（根） | 4 / 4348 | `agent/harness_agent.rs`、`distributed_store.rs`、`isolation_scope.rs`、`mod.rs`、`shutdown.rs` | 已迁移（builder 面已齐：HARNESS-02/03/12 于 2026-11-01 Round 5 关闭，`task_requirements` 于 Round 6 补上） | `HarnessAgent::builder().build()` 为唯一装配入口；会话工具/子代理/中间件均在 `build()` 内注册，`harness_agent.rs:1500-2260` |
| `agent.context` | 17 / 1526 | `agent/context/{builder,context_middleware,conventions,item,mod,model_calls,policy,render,source,usage}.rs`（10 / 4022+） | 已迁移（Rust 更宽） | `ContextMiddleware` 最后注册、位于 `call_gate` 内；`harness_agent.rs:1559-1580`、`2125-2132` |
| `agent.session` | 6 / 1018 | `agent/session/{session,storage,store,sqlite,answer,mod}.rs`（6 / 3741） | 已迁移 | `session_log_store` 在 `build()` 解析一次，ReAct 与会话工具共用；`harness_agent.rs:1500-1520`、`2094-2125` |
| `agent.observation` | 2 / 126 | 无独立模块；`core::observation::ActionObservation` + `verification::SettledAction` | 部分迁移（存储回放不迁，D01） | 观察者由 core `SessionRecorder` 承担；`verification/mod.rs:22-33` 明确记录不回放 |
| `agent.verification` | 5 / 572 | `agent/verification/{mod,verifiers}.rs`（2 / 700+） | 已迁移（trait + 两个内置 verifier + `load` 于 2026-11-01 Round 5 补齐） | `verify()` 需调用方传入 recorder；未被 `build()` 自动挂载（Java 亦为调用方驱动） |
| `agent.subagent` | 8 / 1762 | `agent/subagent/{loader,manager,materialize,entry,spec_generator,mod}.rs`（6 / 2054+） | 已迁移 | `DefaultAgentManager` + 工厂在 `build()` 装配，`agent_spawn/agent_send/agent_list` 注册于 toolkit；`harness_agent.rs:1943-2064` |
| `agent.subagent.protocol` | 6 / 680 | `agent/subagent/protocol/{codec,event,mod}.rs`（3 / 614） | 已迁移 | 由 `RemoteSubagentTransport`/`protocol_client` 消费 |
| `agent.subagent.task` | 13 / 2300 | `agent/subagent/task/{background,delivery,protocol_client,record,repository,spec,status,workspace,mod}.rs`（9 / 3563） | 已迁移 | `task_repo` 在 `build()` 兜底为 `WorkspaceTaskRepository`；`harness_agent.rs:1941-1948` |
| `agent.sandbox` | 22 / 2417 | `agent/sandbox/{manager,lease,guard,state,key,context,helpers,session_state_store,snapshot,layout,workspace_spec,docker,mod}.rs`（13 / 4499） | 部分迁移（生命周期中间件未接线 → HARNESS-05；平台实现迁至 extensions-sandbox） | `Sandbox`/`SandboxClient` trait 在 `sandbox/mod.rs:76,118`；4 平台实现在 `crates/agentscope-extensions-sandbox` |
| `agent.sandbox.snapshot` | 9 / 638 | `agent/sandbox/snapshot.rs`（Local/Remote/Noop + 三种 Spec + `RemoteSnapshotClient`） | 已迁移 | `SandboxManager` 经 Spec 取快照；`snapshot.rs:16-320` |
| `agent.sandbox.layout` | 8 / 473 | `agent/sandbox/layout.rs`（7 类型 + `LayoutSpec` + `WorkspaceEntry` 枚举） | 已迁移（Jackson 模块不迁，D02） | 由 `SandboxFilesystemSpec::layout_spec`（extensions-sandbox）生成 |
| `agent.sandbox.impl.docker` | 5 / 1462 | `agent/sandbox/docker.rs` + `agent/sandbox/state.rs`（`DockerSandbox`/`DockerSandboxClient`/`DockerSandboxState`） | 部分迁移（`DockerSandboxClientOptions`/`DockerFilesystemSpec` 未单独建模） | `tests/harness_docker_sandbox_test.rs` 走真实 docker 客户端接口（默认离线） |
| `agent.gateway` | 17 / 2286 | `agent/gateway/{harness_gateway,gateway_bootstrap,msg_context,session_turn_gate,subagent,subagent_bridge,task_bridge,wakeup_dispatcher,mod}.rs`（10 / 2005） | 已迁移（`TurnLease` 类型另有归属，X06） | `HarnessGateway` 持有 `ChannelManager`/`SubagentRegistry`；`harness_gateway.rs:109-224,363` |
| `agent.gateway.channel` (+`chatui`) | 17 / 1772 | `agent/gateway/channel/{channel,binding,config,router,dm_scope,inbound,peer,chatui,mod}.rs` + `platform_channel.rs`（10） | 已迁移 | 平台适配器在 `crates/agentscope-extensions-channel`（5 平台 + 微信） |
| `agent.memory` (+`compaction`,`session`) | 11 / 2930 | `agent/memory/{compaction,consolidator,eviction,flush,session,mod}.rs`（6 / 2393） | 已迁移（压缩走对话内自压缩，不迁 Java 摘要替换，见 HARNESS-D11） | `MemoryFlushMiddleware`/`MemoryMaintenanceMiddleware` 在 `harness_agent.rs:1621-1645` 挂载；`ConversationCompactor` 仅保留给宿主显式调用（`harness_agent.rs:2730-2742`） |
| `agent.middleware` | 20 / 5846 | `agent/middleware/*.rs`（20 个文件，含 `context_pressure`/`conversation_compaction`/`tool_call_sanitizer`/`graceful_shutdown`/`state_checkpoint`） | 已迁移（`AsyncToolMiddleware`/`SandboxLifecycleMiddleware` 已于 2026-10-31 接线，HARNESS-04/05；context 约定文案 2026-11-01 以资源 + 显式注册落地） | 已接线：agent_trace:1591、workspace_context:1594、at_path:1607、memory_flush:1621、memory_maintenance:1634、compaction:1658、eviction:1671、inbox:1692、teams:1704、skill_usage:1818、skill_curator:1839、plan_mode、graceful_shutdown:1536、state_checkpoint(仅 Legacy):2111、context:2125、**context_pressure:2825**（对话内自压缩，见 HARNESS-D11） |
| `agent.skill` + `curator` + `runtime` | 33 / 5056 | `agent/skill/{curator,filters,load_tool,manage,model,promoter,prompt,repository,runtime,security,shell_path,stager,mod}.rs`（13 / 4664） | 部分迁移（curator 长尾 4 类：store 后端与组合过滤器已于 2026-11-01 补齐；`AbstractAgentCreatedFilter` 以 `security::{TrustLevel::AgentCreated, should_allow}`（`security.rs:78/384`）表达、`LocalApprovalGate` 以 `promoter::{SkillPromotionGate, AllowListGate}`（`promoter.rs:87/103`）表达，见 HARNESS-45） | `HarnessSkillMiddleware`/`SkillUsageMiddleware`/`SkillCuratorMiddleware` 在 `harness_agent.rs:1818,1839,1854-1870`；`skill_manage`/`propose_skill` 在 `:1815` |
| `agent.team` | 11 / 1109 | `agent/team/mod.rs`（1 / 597） | 已迁移（`TeamConflictException` → `TeamError`） | `TeamTool` + `TeamsMiddleware` 仅在 `teams_client`/`teams_context` 齐备时注册；`harness_agent.rs:1692-1706` |
| `agent.tool` | 19 / 6263 | `tool/*.rs`（18 / 5197）+ `agent/skill/manage.rs`（`SkillManageTool`/`ProposeSkillTool`） | 已迁移 | 文件系统/Shell/Web/Memory/Session/Task/Plan 工具在 `build()` 按开关注册；`harness_agent.rs:890-900,1815` |
| `agent.tools`（MCP 配置面） | 9 / 1033 | `agent/mcp.rs`（`McpServerRegistrar`/`Registrar`/listener/`McpMetaPropagationOptions`）+ `agent/mcp_client_manager.rs` | 部分迁移（`ToolsConfig`/`ToolFilter`/`ToolsConfigLoader`/`HarnessPlatformTools` 缺 → HARNESS-01；前缀已于 2026-11-01 补齐） | `bridge_mcp_tools_to_toolkit` 由宿主/ACP 显式调用（`acp/session.rs:1107`），builder 无 MCP 入口 |
| `agent.bus` | 6 / 824 | `agent/bus/{async_tool,message_bus,workspace_message_bus,mod}.rs` | 已迁移 | `message_bus` 缺省兜底 `WorkspaceMessageBus`；`harness_agent.rs:1678-1691` |
| `agent.coordination` | 3 / 189 | `agent/coordination/mod.rs`（`PeriodicGate`/`LocalPeriodicGate`/`StoreBackedPeriodicGate`） | 已迁移 | 由 curator/maintenance 周期门消费 |
| `agent.workspace` (+`plan`) | 7 / 1959 | `agent/workspace/{constants,index,manager,namespace,path_normalizer,plan,mod}.rs`（7 / 1480） | 已迁移（`PathPolicy` 以 `LocalFilesystem::additional_roots` 表达，X 见 §4.3.2） | `WorkspacePathNormalizer` 在 `build()` 构造并下发；`harness_agent.rs:2095` |
| `agent.filesystem`（含 `local`/`remote`/`store`/`sandbox`/`spec`/`model`/`util`） | 33 / 6510 | `filesystem/{local,remote,remote/store,baked,composite,overlay,sandbox,spec,result,util,mod}.rs`（11 / 3300+） | 已迁移（`spec` 三件于 2026-11-01 Round 5 补齐；`Pinned`/`Routed` Round 4） | `Filesystem` trait 为唯一抽象；`filesystem/mod.rs:122` |
| `agent.artifact` | 3 / 122 | `agent/artifact.rs` | 已迁移 | `ArtifactDeliveryTool` 按 `artifact_delivery_target` 注册；`harness_agent.rs:1362` |

### 2.1 依赖映射（Java → Rust）

| Java 依赖 | 用途 | Rust 替代 | 备注 |
|---|---|---|---|
| Project Reactor（`Mono`/`Flux`） | 异步流 | `tokio` + `futures::Stream` | 无 backpressure 语义差异需求 |
| Jackson（含多态 `@JsonTypeInfo`） | DTO / 沙箱布局 | `serde` + `serde_json` + 标签枚举 | 见 D02 |
| SLF4J | 日志 | `tracing` | — |
| JDK `HttpClient` | Web / Docker / 远端 | `reqwest` | 见 `harness_agent.rs:1352 web_http_client` |
| `AutoCloseable` | 租约/会话 | `Drop` / `OwnedMutexGuard` | 见 X06 |
| `CompletableFuture` / `ExecutorService` | 后台任务 | `tokio::spawn` + `JoinHandle` | 见 X05 |
| `java.nio.file.Path` | 路径 | `std::path::{Path,PathBuf}` | `Windows` 分隔符差异见 `workspace/path_normalizer.rs` |
| JUnit 5 | 测试 | 内置 `#[test]` / `#[tokio::test]` + `tests/*.rs` | 44 个集成测试文件（静态计数，2026-12-04） |

## 3. 详细缺口清单

本文件为**首版**，无历史 §3.1–§3.4 存量清单（历史条目见被取代的 `GAP_TRACKER.md`）。本轮清单即 §3.5。

## 3.5 2026-10-31 全量对齐复核清单（唯一编号）



> 复核基线：Java `main` @ `1524b3191`；Rust 工作树 HEAD `d7f5218`。本表为本轮逐包核对结论，**存量 §3.1–§3.4 历史清单保持原样未重新编号**（本文件为首版，故无历史段）。
> 编号规则：`<MOD>-NN`（缺口，状态列取值 `待办` / `进行中` / `已完成` / `设计决定（不迁移）` / `待裁定`）；§4.3 差异另有 `HARNESS-D<NN>` / `HARNESS-X<NN>` 系列。编号本模块内唯一、单调递增，不复用历史编号。
> `HARNESS-15` 已去重退役（2026-10-31）：与 `docs/migrations/extensions/ACP_AGENT__GAP_TRACKER.md` 的 `ACP-01` 为同一问题，执行归 ACP-01；编号保留、不复用（清单条目 544 → 543）。

### 3.5.1 缺口与待裁定

| 编号 | 优先级 | 缺口项（可执行描述） | Java 参考（文件#符号） | Rust 现状（文件:行 / rg 零命中） | 执行状态 | 下一动作 |
|---|---|---|---|---|---|---|
| HARNESS-01 | P1 | 缺 `workspace/tools.json` 的工具面治理：`allow`/`deny` 过滤 + 平台工具豁免 + `mcpServers` 声明式注册 | `tools/ToolsConfig.java#allow,deny,mcpServers`；`tools/ToolFilter.java#apply`；`tools/ToolsConfigLoader.java#load`；`tools/HarnessPlatformTools.java#NAMES` | `rg 'ToolsConfig'` 仅命中 `extensions-controlplane/src/adapter/workspace_factory.rs:60,485` 的注释；`rg 'ToolFilter|ToolsConfigLoader|HarnessPlatformTools'` 全仓**零命中**（另核 `allow_tools`/`deny_tools` 亦零命中）；`workspace/constants.rs:9` 定义 `TOOLS_JSON` 但**无读取者** | 已完成（2026-10-31） | 新增 `agent/tools.rs`：`ToolsConfig`/`McpServerEntry`/`ToolsConfigLoader`（`workspace/tools.json`，`${VAR}` 替换，缺失或非法降级为无配置）/`ToolFilter`/`HarnessPlatformTools::NAMES`。接线点在 `harness_agent.rs` 的「Tool governance」段（`harness_agent.rs:2130` 起）：**所有 catalogued 工具注册之后、meta tool/子代理/plan/skill 等平台工具之前**，先按 `mcpServers` 调 `Registrar::register`，再 `ToolFilter::apply`（`allow` 不动平台工具、`deny` 覆盖 `allow`）。测试：`tests/harness_agent_built_test.rs::builder_hands_the_finished_agent_to_the_host_callback`（allow 窄化 + `agent_spawn` 存活 + deny 生效，走真实 `builder().build()`）、`::tools_json_in_the_workspace_is_loaded_and_applied`（无显式配置时从 workspace 读取）、`agent/tools.rs` 内 4 个单测（过滤语义/装载/环境变量替换） |
| HARNESS-02 | P1 | 缺模型故障转移：主模型失败后切 `fallbackModel`，并回调 `FailoverListener`；builder 未暴露 `maxRetries` | `HarnessAgent.java#Builder.fallbackModel,failoverListener,maxRetries`（委托 core `ReActAgent.Builder`）；core `agent/config/FailoverListener.java` | `rg 'fallback_model|failover'` 于 `crates/agentscope-core/src` + `crates/agentscope-harness/src` **零命中**（另核 `secondary model`/`max_retries` 亦零命中）。core 仅有重试（`react_agent.rs:2539 ExecutionConfig::model_defaults`，max_attempts=7） | 已完成（2026-11-01 Round 5） | core 已落地：`react_agent.rs:83` 字段 / `:1344` `fallback_model` / `:1350` `failover_listener`（`agent/failover.rs::FailoverListener`）。harness `HarnessAgentBuilder` 新增 `fallback_model(Arc<dyn Model>)`、`fallback_model_by_name(&str)`（经 `model_resolver` 解析）、`failover_listener(Arc<dyn FailoverListener>)`、`max_retries(u32)`（叠到 `ExecutionConfig.max_attempts`），`build()` 原样透传给内嵌 `ReActAgent` builder。测试：`harness_agent.rs::fallback_model_and_listener_reach_the_embedded_agent`（走真实 `build()` + 断言内嵌 agent 字段）、`::max_retries_counts_retries_after_the_first_attempt`、`::stop_on_reject_reaches_the_embedded_agent` |
| HARNESS-03 | P1 | 缺文件系统 Spec 三件与 builder 的 Spec/路由入口（`filesystem(Local/Remote/SandboxFilesystemSpec)`、`filesystemRoute`） | `filesystem/spec/{Local,Remote,Sandbox}FilesystemSpec.java`；`HarnessAgent.java#Builder.filesystem,filesystemRoute,abstractFilesystem` | harness 无 Spec 类型：`crates/agentscope-extensions-sandbox/src/fs_spec.rs:1-20` 明确记录「harness has **no** `SandboxFilesystemSpec`」并自建 stand-in；builder 只有 `filesystem(Arc<dyn Filesystem>)`（`harness_agent.rs:826`）；`rg 'filesystem_route|abstract_filesystem'` **零命中** | 已完成（2026-11-01 Round 5） | 新增 `filesystem/spec.rs`：`LocalFilesystemSpec::build(&Path) -> Arc<dyn Filesystem>`（`project` 作只读下层 → `OverlayFilesystem`，否则单一 `LocalFilesystem`）、`RemoteFilesystemSpec::build(&Path, agent_id) -> Arc<dyn Filesystem>`（`CompositeFilesystem` + per-route `RemoteFilesystem`；`ScopedRouteNamespace` 按 `IsolationScope` 生成 `agents/<id>/{users,sessions,shared}` 或 `global`）、`SandboxFilesystemSpec::{workspace_spec, into_sandbox_context}`（`LayoutSpec` 摊平 + `WorkspaceSpec.bind_mounts`/`workspace_projection`，默认投影根与 Java 一致）。`WorkspaceSpec` 增 `bind_mounts: BTreeMap<String, BindMountEntry>` 与 `workspace_projection: Option<WorkspaceProjectionEntry>`，由 `LayoutSpec::to_workspace_spec` 填充。builder 增 `local_filesystem` / `remote_filesystem` / `sandbox_filesystem`（未设 `sandbox_context` 时生效）/ `filesystem_route(prefix, fs)`（`CompositeFilesystem`，最长前缀胜）。测试：`filesystem::spec::tests::{local_spec_builds_a_copy_on_write_overlay_over_the_project, local_spec_without_a_project_stays_a_plain_local_filesystem, remote_spec_routes_shared_prefixes_to_the_store, remote_spec_scopes_the_store_namespace_by_isolation, sandbox_spec_carries_bind_mounts_and_projection_into_the_workspace_spec, sandbox_spec_skips_the_projection_when_disabled_or_rootless, sandbox_spec_builds_a_sandbox_context_with_its_scope_and_workspace_spec}`、`harness_agent.rs::a_filesystem_route_serves_its_prefix_from_the_routed_backend`、`::a_local_filesystem_spec_is_assembled_at_the_resolved_workspace` |
| HARNESS-04 | P1 | **`AsyncToolMiddleware` 未接线**：`async_tool_timeout` 是死旋钮（存了、传进子代理蓝图，但 `build()` 从未构造中间件） | `HarnessAgent.java:2988`（`new AsyncToolMiddleware(messageBus, asyncToolTimeout, asyncToolRegistry)`） | `harness_agent.rs:1328` 存旋钮、`:2246` 传入 blueprint，`build()` 内**无** `AsyncToolMiddleware::new`；全仓仅 `tests/harness_middleware_test.rs:156,244` 直接构造 | 已完成（2026-10-31） | 接线点 `harness_agent.rs:1883-1891`：`async_tool_timeout` 为 `Some` 时，用与 `InboxMiddleware` 同一份 `message_bus` + `async_tool_registry` 构造 `AsyncToolMiddleware` 并挂在 inbox 之前（二者默认值同为 `WorkspaceMessageBus`/`WorkspaceAsyncToolRegistry`，路径 `.agentscope/bus`）。测试：`tests/harness_async_tool_wiring_test.rs::async_tool_timeout_installs_the_offloading_middleware`（走真实 `build()`：第二次模型调用收到 `running in background` 占位、后台工具仍执行一次）、`:without_async_tool_timeout_the_tool_result_is_inline`（反例，证明是旋钮驱动而非默认行为） |
| HARNESS-05 | P1 | **`SandboxLifecycleMiddleware` 未接线**：builder 无 sandbox 入口，中间件只被测试构造 | `HarnessAgent.java:2805`（`new SandboxLifecycleMiddleware(sandboxManager, capturedSandboxFs)`）；`:214,247` 持有字段 | 仅 `tests/harness_sandbox_lifecycle_test.rs:119` 构造；`harness_agent.rs` **零引用**（`rg 'SandboxLifecycle'` 只命中 `middleware/mod.rs:39` 与测试） | 已完成（2026-10-31） | builder 已有 `sandbox_manager(Arc<SandboxManager>)`（`harness_agent.rs:1468`）与 `sandbox_context(..)`（`:1475`）；`build()` 在 `harness_agent.rs:1716-1728` 据其安装 `SandboxLifecycleMiddleware`（无 manager 则不装）。同轮把 `SandboxManager::release` 改为按值消费 `SandboxAcquireResult` + `take_sandbox()` + `close()`（fail-closed：`close` 失败仍补 `shutdown`），lease 仍只释放一次。测试：`tests/harness_sandbox_wiring_test.rs::builder_installs_the_sandbox_lifecycle_middleware`（真实 `build()` + `stream_events`：create==1、stop==1、shutdown==1，第二次调用仍能 acquire 证明 lease 已释放）、`manager.rs` 内 `release_closes_a_self_managed_sandbox` / `release_leaves_a_user_managed_sandbox_alive` |
| HARNESS-06 | P1 | 缺两个内置确定性校验器与报告回读：`ShellExitCodeVerifier`、`JsonResultSchemaVerifier`、`VerificationService#load` | `verification/ShellExitCodeVerifier.java#verify`；`verification/JsonResultSchemaVerifier.java#verify`；`verification/VerificationService.java#load` | harness 仅有 trait `DeterministicVerifier`（`verification/mod.rs:61`）与 `verify()`；`rg 'ShellExitCodeVerifier|JsonResultSchemaVerifier'` 全 workspace **零命中**（另核 `shell_exit`/`json_result_schema` 零命中）；`load` 未迁（`verification/mod.rs:25-45` 自述） | 已完成（2026-11-01 Round 5） | 新增 `agent/verification/verifiers.rs`：`ShellExitCodeVerifier`（读 `shell` 证据的 `exitCode`/`outputTruncated`；缺证据或截断 → `Unknown`）、`JsonResultSchemaVerifier`（`jsonschema` 校验 `answer`，非 JSON 用 Java 文案）、`load(name, params)`（`shell_exit_code` / `json_result_schema[:<sha>]`，未知名 → `Error`）+ `SHELL_EXIT_CODE_VERIFIER`/`JSON_RESULT_SCHEMA_VERIFIER` 常量，经 `verification/mod.rs` re-export。测试：`verifiers.rs::{a_matching_exit_code_passes, a_different_exit_code_fails, evidence_for_another_tool_is_unknown_not_a_pass, truncated_output_is_unknown, conforming_json_passes, non_conforming_json_fails, non_json_output_fails_with_the_java_reason, load_resolves_the_built_in_verifiers_and_rejects_unknown_names, the_shell_verifier_id_matches_the_java_shape, the_schema_verifier_id_is_derived_from_the_schema_bytes, an_empty_schema_is_rejected, a_referencing_schema_is_rejected}` |
| HARNESS-07 | P1 | `AgentGenerateTool` 退化为模板渲染：缺 LLM 驱动的 `SubagentSpecGenerator` | `subagent/SubagentSpecGenerator.java`（模型生成 frontmatter markdown）；`tool/AgentGenerateTool.java:37,50` 包装 | 新增 `agent/subagent/spec_generator.rs`：`SubagentSpecGenerator::{generate_markdown,generate_and_validate}` + `GeneratedSpec`；`tool/agent_generate.rs:23` 增 `model: Option<Arc<dyn Model>>` + `with_model`（无模型时仍走模板） | 已完成（2026-11-01） | 生成用 `context::auxiliary_text`（单次 Summary 调用）并 `loader::parse` 往返校验，不可解析即 `Error::Agent("LLM produced a malformed subagent spec …")`（对齐 Java `IllegalStateException`）；`mod.rs`/`agent/mod.rs` re-export。`AgentGenerateTool` 有模型时用生成结果，生成或解析失败记 warn 并降级为原模板。测试：`spec_generator.rs::generated_markdown_round_trips_through_the_loader`、`::existing_ids_reach_the_prompt`、`::a_malformed_answer_is_an_error`、`agent_generate.rs::model_generation_writes_a_parseable_spec`、`::a_malformed_generation_falls_back_to_the_template` |
| HARNESS-08 | P2 | MCP 工具名无 `server__` 前缀选项：两 server 同名工具会覆盖 | `tools/McpServerRegistrar.java:146`（`isPrefixToolNames()` → `reg.mcpToolNamePrefix(name + "__")`） | `McpServerConfig` 增 `prefix_tool_names: bool`（默认 `false`）+ builder `prefix_tool_names(bool)`（`mcp_client_manager.rs:146-215`）；`agent/tools.rs::McpServerEntry.prefix_tool_names`（JSON `prefixToolNames`）经 `to_server_config` 传入；`agent/mcp.rs::try_bridge_mcp_tools_to_toolkit` 按客户端配置注册 `{server}__{tool}` | 已完成（2026-11-01） | 只对**注册名**加前缀：远端调用、错误文案与 `McpMetaPropagationOptions` 的 per-tool 覆盖仍用未加前缀的原始名（与 Java 覆盖键语义一致，`McpToolNamePrefix` 仅影响 toolkit 可见名）。测试：`tests/harness_mcp_bridge_test.rs::prefix_tool_names_registers_server_prefixed_tool`（真实 echo MCP server：`echo-server__echo_message` 可调、裸名不存在） |
| HARNESS-09 | P2 | MCP 服务器装配不在 builder：无 `mcpServerRegistrationListener` / `mcpServers` 入口 | `HarnessAgent.java#Builder.mcpServerRegistrationListener`；`tools/McpServerConfig.java` | `McpServerRegistrar` 为独立 API（`agent/mcp.rs:79`）；`rg 'mcp' harness_agent.rs` **零命中**（builder 无 MCP 方法） | 已完成（2026-10-31） | builder 增 `mcp_registrar(Arc<dyn Registrar>)`（`harness_agent.rs:1491`），`build()` 在工具治理段把 `tools.json` 的 `mcpServers` 逐个交给它（与 HARNESS-01 同一条装配链）；`mcpServerRegistrationListener` 由 `McpServerRegistrar::with_listener` 在注册器侧携带。`McpServerConfig` 同轮补齐 `transport: Option<McpTransport>`（显式 pin 权威、`None` 保留嗅探）与 harness 侧 `McpToolSource` + `McpClientSource` 适配器。测试：`mcp_client_manager.rs` 内 `transport_pin_overrides_sniffing` 等 / `tests/harness_mcp_tool_source_test.rs` |
| HARNESS-10 | P2 | 文件系统组合子缺：`RoutedSandboxFilesystem`、`PinnedSandboxFilesystem`、`ProjectAwareOverlay`、`Abstract/BaseSandboxFilesystem` | `filesystem/{RoutedSandboxFilesystem,PinnedSandboxFilesystem,ProjectAwareOverlay,AbstractSandboxFilesystem,BaseSandboxFilesystem}.java` | `filesystem/sandbox.rs` 新增 `PinnedSandboxFilesystem` / `RoutedSandboxFilesystem`，`filesystem/mod.rs` re-export；`Abstract/BaseSandboxFilesystem` 仍不迁（D05），`ProjectAwareOverlay` 见 D09 | 已完成（2026-11-01，Pinned + Routed） | `Pinned`：持有已 acquire 的 `Arc<dyn SandboxFilesystem>`（`inner()` 可 `Arc::ptr_eq` 验证不重新 acquire），`release()` 发布 latch（幂等）后所有文件/执行操作返回 `Err("Sandbox has been released")`。`Routed`：文件操作经 `CompositeFilesystem`（最长前缀胜，primary 为默认后端），`execute` 恒走 primary，因此挂载额外 store 不会丢失 `shell_execute`；`kind()` 上报 `Sandbox`。测试：`sandbox.rs::pinned_keeps_the_acquired_filesystem_and_rejects_after_release`、`::routed_sends_prefixed_paths_to_the_route_and_keeps_execute_on_primary` |
| HARNESS-11 | P2 | skill curator 长尾缺 4 类：`BaseStoreSkillUsageBackend`、`CompositeFilter`、`AbstractAgentCreatedFilter`、`LocalApprovalGate` | `skill/curator/{BaseStoreSkillUsageBackend,CompositeFilter,AbstractAgentCreatedFilter,LocalApprovalGate}.java` | `skill/filters.rs` 新增 `BaseStoreSkillUsageBackend`（`USAGE_STORE_NAMESPACE = ["skills","usage"]`）；`skill/promoter.rs` 新增 `CompositeFilter`；两者已 re-export；`AbstractAgentCreatedFilter` / `LocalApprovalGate` 见 D10 | 已完成（2026-11-01，store 后端 + 组合过滤器） | `BaseStoreSkillUsageBackend`：`load_all` = `search(ns, 1000, 0)`（畸形记录跳过），`get` 空名返回 `None`，`mutate` = `get`→mutator→`put_if_version`（最多 5 次 CAS；返回同一记录则不写，返回 `None` 则删），`replace_all` 只 upsert 已有键。`CompositeFilter`：按序 AND，空集恒真。测试：`filters.rs::base_store_backend_roundtrip_and_cas_versions`（版本 1→2）、`::base_store_backend_ignores_malformed_records`、`::base_store_backend_no_op_mutation_does_not_write`、`promoter.rs::composite_filter_requires_every_filter_to_admit` |
| HARNESS-12 | P2 | 缺 `stopOnReject`：工具被权限拒绝后是否终止本轮 | `HarnessAgent.java:1941`（委托 core `ReActAgent.Builder.stopOnReject`，core `ReActAgent.java:6362`） | `rg 'stop_on_reject'` 于 core+harness **零命中**（另核 `stop_on_rejection` 零命中） | 已完成（2026-11-01 Round 5） | harness 透传 + core-1 的 `stop_on_reject` 语义：core `react_agent.rs:95` 字段（默认 `false`）/ `:1422` builder / `:416` getter，语义=某一轮的工具调用**全部**被权限拒绝时结束本轮（部分拒绝同样结束，记 `rejected_turn_reason`）；harness `HarnessAgentBuilder::stop_on_reject(bool)`（`harness_agent.rs:1068`）经 `build()`（`:2692`）透传给内嵌 `ReActAgent`。测试：`harness_agent.rs::stop_on_reject_reaches_the_embedded_agent`（`stop_on_reject(true)` → getter 为 `true`；不设置 → getter 保持 core 默认 `false`） |
| HARNESS-13 | P2 | builder 未暴露执行配置（`modelExecutionConfig`/`toolExecutionConfig`/`maxRetries`），只能经 `generate_options_defaults` 迂回 | `HarnessAgent.java#Builder.modelExecutionConfig,toolExecutionConfig` | builder 新增 `model_execution_config(ExecutionConfig)` / `tool_execution_config(ExecutionConfig)`（`harness_agent.rs:1443-1489`）；前者经私有 `effective_generate_options()` 叠到 generation defaults，后者写入 `ToolkitConfig.execution_config` | 已完成（2026-11-01） | 工具策略在 `build()` 创建 toolkit 后、任何工具注册与子代理蓝图 `toolkit.copy()` 之前写入，因此子代理继承；模型策略在调用方未设 generation defaults 时只带 `execution_config`（其余字段仍为默认，语义与不设相同）。`maxRetries` 归 HARNESS-02（需 core failover），不在本条目。测试：`harness_agent.rs::tool_execution_config_reaches_the_built_toolkit`、`::model_execution_config_overlays_the_generation_defaults` |
| HARNESS-14 | P2 | 缺框架内置 context 约定文案（Java 从 classpath 资源加载一次性注入） | `middleware/ContextConventionsMiddleware.java`（`/io/agentscope/harness/context-conventions.md`，`HarnessRuntimeMiddleware` 标记） | `assets/context-conventions.md`（Java 资源逐字迁移）+ `agent/context/conventions.rs`：`CONTEXT_CONVENTIONS`（`include_str!`）、`CONTEXT_CONVENTIONS_INSTRUCTION_ID`，经 `context/mod.rs` re-export | 已完成（2026-11-01，资源 + 显式注册） | **不默认注入**：Rust context 编译器是 opt-in（无 source/instruction 时完全不挂 `ContextMiddleware`），无条件注册会把每个 agent 拉进预算/压缩路径；Java 默认 on 的差异记 X10。调用方：`builder.instruction(CONTEXT_CONVENTIONS_INSTRUCTION_ID, CONTEXT_CONVENTIONS)`（System placement、required、priority 100）。测试：`conventions.rs::the_resource_carries_the_java_conventions`、`::registering_the_conventions_yields_a_required_system_instruction` |
| HARNESS-16 | P1 | `acp_stdio_thought_test` 依赖 live 模型 reasoning，偶发失败 | Java 无对应 | `crates/agentscope-extensions-acp/tests/acp_stdio_thought_test.rs`；`EXTENSIONS_GAP_TRACKER.md` §4.2-2 | 已完成 | 归属 acp crate：改为本地 StubModel 注入 reasoning，去掉 live 依赖 【裁定 2026-10-31：已修：acp_stdio_thought_test 改为内置脚本化 SSE，不再依赖 live reasoning】 |
| HARNESS-17 | P2 | `training::runner` 进程级 `OnceLock` 静态注册表 + `clear_all()` 测试间竞争 | Java 无对应 | `crates/agentscope-extensions-training/src/...runner`；`EXTENSIONS_GAP_TRACKER.md` §4.2-3 | 已完成（2026-11-01 Round 5，复核确认 + 文档收口；旧记「转待办」作废） | 归属 training crate：注册表改为实例级或加串行锁 【裁定 2026-10-31：改实例级注册表，删全局 clear_all 依赖】【Round 5 复核：实例级落地 **Round 1 即已完成**——`RunRegistry::new`(`runner.rs:216`)、`TaskExecutionRegistry::new`(`:298`)，持有链 `TrainingRouter::new`(`:908`) → `with_registries`(`:933`)，被 `TrainingRunner`(`:1478`)/`TrainingHook`(`:1244`) 以 `Arc<TrainingRouter>` 持有，`run_shadow` 只经 `self.run_registry`；本轮把 `RunRegistry::global()`(`:220`)/`TaskExecutionRegistry::global()`(`:302`)/`TrainingRouter::with_global_registries()`(`:917`) 的文档统一标为 **legacy compatibility entry point only**，并新增守卫 `default_router_never_touches_the_global_registries`。证据：training 默认并行连跑 3 次均 99 passed/0 failed；反向验证把 `TrainingRouter::new` 改回 global+`clear_all()` → 7 例 FAILED。】 |
| HARNESS-45 | P2 | 2026-12-04 第二轮复核：skill curator 的两个 Java 类此前只写「见 D10」（全文件无该编号），需给出 Rust 语义等价落点并消除悬空引用 | `skill/curator/AbstractAgentCreatedFilter.java`、`skill/curator/LocalApprovalGate.java` | `agent/skill/security.rs:78 TrustLevel::AgentCreated` + `:384 should_allow`（按 trust×verdict 放行/拒绝，覆盖 agent-created 过滤语义）；`agent/skill/promoter.rs:87 SkillPromotionGate` / `:103 AllowListGate` + `harness_agent.rs:2002 enable_skill_promotion_gate`、`:3000` 默认 gate（覆盖本地批准门语义）；均为生产路径可注入 seam，非仅测试桩 | 已完成（2026-12-04 第二轮新增编号；语义等价，不逐类名镜像） | 无；后续若需精确类名对齐再单独立项，本轮关闭 HARNESS-11 的悬空引用 |

### 3.5.2 本轮复核确认已对齐（抽样，不求穷举）

| 编号 | 能力 | Java 参考 | Rust 证据（文件:行 + 测试名） | 执行状态 |
|---|---|---|---|---|
| HARNESS-18 | 双轨 session（EventLog 为唯一权威、Legacy 仅 opt-out） | `HarnessAgent.java#Builder.sessionHistoryMode,legacySessionHistory` | `harness_agent.rs:795,1389-1392,1500-1520,2192-2210`；`tests/harness_session_journal_wiring_test.rs`、`harness_session_test.rs` | 已完成 |
| HARNESS-19 | context 编译器（预算/裁剪/manifest 观测） | `context/{HarnessContextBuilder,ContextRenderer,ContextManifest,ContextPolicy}.java` | `agent/context/builder.rs:320`（`compile(..., enforce_budget)`）、`:297`（`prepare_best_effort`）、`:267`（`prepare_with_task_outcome`）；`tests/harness_context_wiring_test.rs` | 已完成（2026-12-04 复核：预算超限不再变终态错误、不再触发溢出压缩回退，见 HARNESS-D11） |
| HARNESS-20 | 子代理编排（声明/动态扫描/工厂/任务仓库） | `subagent/{DefaultAgentManager,SubagentFactory,AgentSpecLoader}.java`、`SubagentDeclaration.java` | `harness_agent.rs:1943-2064`；`tests/harness_dynamic_subagents_test.rs`、`harness_agent_spawn_test.rs`、`harness_subagent_wiring_test.rs` | 已完成 |
| HARNESS-21 | 沙箱全家族（Manager/Lease/Guard/IsolationKey/快照三态/布局） | `sandbox/{SandboxManager,SandboxLease,SandboxExecutionGuard,SandboxIsolationKey}.java` | `sandbox/{manager,lease,guard,key,snapshot,layout}.rs`（`manager.rs`/`lease.rs`/`guard.rs`/`key.rs`）；`tests/harness_docker_sandbox_test.rs`（生命周期中间件的**接线**另见 HARNESS-05） | 已完成（fail-closed 取锁 2026-10-31） | `SandboxGuard::try_enter` 现签名 `async fn try_enter(&self, key: SandboxIsolationKey) -> agentscope_core::error::Result<SandboxLease>`（`guard.rs:36-44`）：取锁失败**必须**返回 `Err`，不得返回 `SandboxLease::noop()` 继续执行；`SandboxManager::acquire` 处 `lease = self.execution_guard.try_enter(key.clone()).await?`（`manager.rs:213`）失败即中止、不创建沙箱；进程内默认 guard 与 COS/OSS 委托型 guard 恒 `Ok(lease)`。回归：`manager.rs::guard_acquisition_failure_aborts_the_acquire`（注入恒失败 guard：错误上浮 + `create` 调用 0 次） |

| HARNESS-22 | 网关/渠道路由（含 chatui 与平台适配层） | `gateway/{HarnessGateway,ChannelManager,ChannelRouter,SessionTurnGate}.java` | `gateway/harness_gateway.rs:109-224`、`gateway/session_turn_gate.rs:67`；`tests/harness_channel_test.rs` | 已完成 |
| HARNESS-23 | 记忆管线（flush/maintenance/compaction/eviction/consolidation） | `memory/{MemoryFlushManager,MemoryConsolidator,compaction/ConversationCompactor}.java` | `harness_agent.rs:1621-1675`；`tests/harness_memory_test.rs`、`compaction_metrics_test.rs` | 已完成 |
| HARNESS-24 | skill 运行时 + curator + 自学习工具 | `skill/runtime/{SkillRuntime,SkillCatalog,SkillLoadTool}.java`、`skill/curator/SkillCurator.java`、`tool/{SkillManageTool,ProposeSkillTool}.java` | `agent/skill/{runtime,curator,manage}.rs`；`tests/harness_skill_workspace_test.rs` | 已完成 |
| HARNESS-25 | MCP 桥接 + meta 传播（fail-open 与逐工具覆盖） | `tools/McpServerRegistrar.java`、`McpServerRegistrationListener.java` | `agent/mcp.rs:254-283,194-219`；`tests/harness_mcp_bridge_test.rs`、`harness_mcp_meta_test.rs` | 已完成 |
| HARNESS-26 | team 客户端与团队工具/中间件 | `team/{LocalTeamClient,TeamClient,TeamContext}.java`、`tool/TeamTool.java` | `agent/team/mod.rs`、`tool/team.rs`；`tests/harness_team_test.rs`、`harness_team_tool_test.rs`、`harness_teams_middleware_test.rs` | 已完成 |
| HARNESS-27 | 权限/计划模式（plan 白名单、`plan_mode` 状态机） | `middleware/PlanModeMiddleware.java`、`workspace/plan/PlanModeManager.java`、`tool/PlanModeTools.java` | `middleware/plan_mode.rs`、`workspace/plan.rs`、`tool/plan_mode.rs`；`tests/harness_plan_wait_tool_test.rs` | 已完成 |
| HARNESS-28 | 中断恢复（pending tool recovery + 逐迭代 checkpoint） | `ReActAgent.java`（pending recovery）、`middleware/StateCheckpoint*.java` | `middleware/state_checkpoint.rs`、`harness_agent.rs:1301`；`tests/resume_dangling_tool_call_test.rs`、`state_checkpoint_per_iteration_test.rs`、`state_checkpoint_conflict_policy_test.rs` | 已完成 |
| HARNESS-29 | builder 构建回调：外部 crate 在 `build()` 收尾时拿到代理句柄（Java 用 `bindAgent`，无等价回调） | Java 无对应 | `harness_agent.rs:152` `AgentBuiltCallback`、`:160` `HarnessAgentHandle`、`:1500` `on_agent_built`，回调在 build 尾部调用一次；`tests/harness_agent_built_test.rs::builder_hands_the_finished_agent_to_the_host_callback` | 已完成 |
| HARNESS-30 | 渠道回执：`Channel`/`ChannelSink` 默认 `deliver_with_receipt` + `DeliveryReceipt`（默认 `Unsupported`，自定义 sink 可返回 provider message id / 原始 JSON） | Java `gateway/Channel.java`（发送返回回执） | `agent/gateway/channel/channel.rs`、`agent/gateway/harness_gateway.rs`、`agent/gateway/{channel/mod,mod}.rs`、`agent/mod.rs`、`lib.rs` re-export；`tests/harness_channel_receipt_test.rs` | 已完成 |

### 3.5.3 2026-11-02 Java 提交批次（`0714868cc` 及其后 10 个提交，`0714868cc..HEAD`）

> 来源：用户指定「Java `0714868cc1b15293d9a431fb3d04f6fddeeb151a` 及以后」的迁移批次。core / model / rag 侧见各自 tracker。

| 编号 | Java 提交 | 变更 | Rust 落点 | 状态 / 验证 |
|---|---|---|---|---|
| `HARNESS-31` | `4399f75fc` | `WorkspaceIndex` 前缀查询把 `%`/`_` 当 LIKE 元字符，`bot_1` 会误匹配 `bot21`；`has_prefix` 误报还会让 `RemoteFilesystem` 跳过权威扫描 | `agent/workspace/index.rs`：新增 `like_prefix()`（转义 `\`/`%`/`_`，末尾追加 `%`），`list_by_prefix` / `has_prefix` 两条 SQL 加 `ESCAPE '\\'` | 已完成；`cargo test -p agentscope-harness --lib agent::workspace::index` → **7 passed / 0 failed**（含新增 `like_prefix_escapes_like_metacharacters`、`prefix_match_is_literal_not_like_pattern`） |
| `HARNESS-32` | `6aa84d9d9` | `MEMORY.md` 超预算时保留的是**最旧**的头部，丢掉最新追加的尾部；Java 改为「掐中间、留两端」（尾部 3/4、头部 1/4，退化场景留尾部） | `agent/middleware/workspace_context.rs::truncate_to_token_budget`：新增 `MEMORY_HEAD_SHARE = 4`，按 `chars()` 计算 `kept/head` 并返回「头 + notice + 尾」，`max_chars <= notice` 时返回尾部 | 已完成；`cargo test -p agentscope-harness --lib agent::middleware::workspace_context` → **23 passed / 0 failed**（新增 `truncate_keeps_head_and_tail`、`truncate_budget_below_notice_keeps_tail`、`truncate_is_char_safe_for_multibyte_text`） |
| `HARNESS-33` | `abf3c35a3` | 子智能体事件 `source` 由 `parentSessionId/agentId` 改为 `parentSessionId/agentId/subagentSessionId`（远程为 `.../taskId`），以便区分同类型多实例；AG-UI 原样透传完整 `source` | **本地已完成（2026-12-04）**：`tool/agent_spawn.rs` 新增 `child_source_path(parent, agent_id, child_session)` → `{parentSessionId\|main}/{agentId}/{childSession}`（对照 Java `AgentSpawnTool#buildSourcePath:1909`）；`run_child_turn` 的收尾 `finished_event` 与 `child_turn` 转发闭包里的每个子事件都 `AgentEvent::with_source(source)`；暴露公告（`SubagentExposure::into_event`）按 Java 不带 source（Java 只给子事件、`AgentStart/AgentEnd` 与远程转发事件打 source）。回灌原本就在生产链路上：`HarnessAgentBuilder::subagent_events` → `harness_agent.rs:3340` 传给 `AgentSpawnTool::with_event_sink` → ACP `coding_agent.rs:636` 建 channel、`session.rs::start_subagent_forwarder` 推给客户端；AG-UI 对非空 source 默认 namespaced（`extensions-agui/src/adapter/strategy/registry.rs:104`），三段式无需改动。**远程（`.../taskId`）仍缺**：`TaskRunSpec::Remote` 经 `run_remote_task` 走 `RemoteSubagentTransport::{submit,get_status,cancel}` 轮询，没有事件流；`ProtocolClient::stream_events`（`protocol_client.rs:488/584`）无生产调用点，因此 Java `buildRemoteSourcePath` 无可落点 | 部分完成（P1）：本地 2026-12-04 落地并有用例；远程段阻塞于「远程子代理无事件流传输」。验证：`cargo test -p agentscope-harness --lib agent_spawn`（新增 `a_child_source_path_names_the_spawned_instance`；`a_child_turn_streams_its_events_and_closes_them_with_a_finished_marker` 断言首帧与收尾帧 `source == "sub-parent/child/sub-1"`）→ **26 passed / 0 failed**（2026-12-04）。剩余：需先为远程子代理引入流式消费（SSE → 父事件流），再补 `parentSessionId/agentId/taskId` |
| `HARNESS-34` | `51a74e2ef` | core 侧结构化输出 fallback 请求改走请求准备（CORE-32），harness 的 `ContextMiddleware`（Java `ModelRequestPreparer` 等价物）因此会首次看到该请求 | `tests/harness_structured_output_preparation_test.rs`：走真实 `HarnessAgent::build()` + `call_with_schema`，验证提醒与 `generate_response` schema 均到达 provider、且注册的 context 材料仍被编译进请求 | 已完成；`cargo test -p agentscope-harness --test harness_structured_output_preparation_test` → **1 passed / 0 failed** |
| `HARNESS-D07` | `e190a8d1b` | 沙箱 `write()` 用 `"$(dirname ...)"` 组命令，Windows 宿主 docker CLI 会吞掉该参数 | 无代码改动：Rust 侧父目录在 Rust 计算后 `shell_quote` 传入，命令里没有 `$(...)` 也没有双引号（`extensions-sandbox/src/fs_spec.rs::write/move_path`、`agent/sandbox/docker.rs:205-228`、`extensions-sandbox/src/workspace.rs::build_workspace_setup_script`） | 设计决定（不迁移）+ 已补回归：`extensions-sandbox/src/fs_spec.rs` 新增 `adapter_write_creates_parent_without_command_substitution`、`adapter_move_creates_parent_without_command_substitution`（断言父目录为单引号字面量、命令无 `$(` 与双引号）；`cargo test -p agentscope-extensions-sandbox --lib command_substitution` → **2 passed / 0 failed** |
| `HARNESS-D08` | `ac59f61e7` | `timeoutManaged` 工具开关 + force-sync 覆盖不再被 600s 截断 | 无 | 设计决定（不迁移）：等价开关 `Tool::is_long_running()` 已存在（见 CORE-D16），且 Rust `agent_spawn`/`agent_send` 不阻塞父回合，不存在该缺陷；该开关语义已由 core `tool/executor.rs` 的 `long_running_tool_skips_the_execution_timeout` / `regular_tool_is_still_cut_by_the_execution_timeout` 覆盖，阻塞型等待工具（`task_output`、`wait_async_results`）均已声明 `is_long_running() -> true` |

**本轮附带修复（非 Java 迁移项，必须记录）**：
1. `agent/workspace/index.rs` 的 `#[cfg(all(test, feature = "rusqlite"))] mod tests` 原本嵌在 `walk_files` 内部 `rec` 函数体里，**测试从未被执行**（`cargo test -- --list` 零命中，且编译报 dead-code）。已移到文件末尾，模块路径变为 `agent::workspace::index::tests::*`。
2. 移出后暴露出 `rebuild_from_disk` 的 Windows 真实缺陷：`workspace_root.canonicalize()` 返回 `\\?\C:\...` 而 `walk_files` 用的是未规范化的 `dir`，`strip_prefix` 永不命中 → 相对路径退化为绝对路径 → 全部被判为非索引路径。已改为「规范化一次 + 用规范化根拼目录」。

### 3.5.4 2026-11-03 Java 提交批次（`abf3c35a3` 之后 7 个提交，`abf3c35a3..1d8f9dc04`）

> 来源：用户确认的「Java 又有新提交」批次。core / protocol / nacos / model 侧见各自 tracker。

| 编号 | Java 提交 | 变更 | Rust 落点 | 状态 / 验证 |
|---|---|---|---|---|
| `HARNESS-35` | `57faf0fe1` | `SubAgentTool` 子调用改用**子会话** sessionId 读写状态、不覆盖父 `AgentState`，父 user id 继续传给子会话 | 父子状态隔离本已成立（`agent/subagent/materialize.rs::LeafFactory::build` 生成独立 `HarnessAgent` + `derive_child_session_id`，子 agent 有自己的 `Arc<Mutex<AgentState>>`，`run_child_turn` 不继承父 recorder）；补齐缺口：子 agent 现在**继承父 `user_id`**（原先只设 `session_id` → 子 checkpoint/journal 落在 `__anon__`，`Shared` 模式多租户共槽、历史互串） | 已完成（**行为变更**：子会话存储 key 现在带 user 段）；`cargo test -p agentscope-harness --lib agent::subagent::materialize` → **17 passed / 0 failed**（新增 `a_declared_child_inherits_the_parent_user_id`、`a_declared_child_without_a_parent_user_id_stays_anonymous`） |
| `HARNESS-D09` | `adf2dea27` | 沙箱原生 edit 路径把 heredoc 脚本换成 base64 单行命令；缺 `__RESULT__` 标记时降级到 transfer | 无 | 设计决定（不迁移）：Rust `edit_file` 全程 Rust 侧读写（`filesystem/local.rs:424`、`filesystem/remote/mod.rs:280` 走带 CAS 的 PUT、`filesystem/sandbox.rs:77` 委托）；唯一走沙箱命令的实现 `extensions-sandbox/src/fs_spec.rs:703-729` 用 `printf %s <b64> \| base64 -d`，不调 python、无 heredoc、无 `__RESULT__`（transfer 是提前优先而非失败降级）；`extensions-sandbox/src/workspace.rs:77` 的 heredoc 属 workspace 初始化脚本，另一功能 |

### 3.5.5 2026-11-04 会话删除（`SessionLogStore::delete` 落地）

> 来源：ACP `session/delete` 只清注册表，跑过轮次的会话被删后仍能被 `list_session_keys` 发现、仍能被 `session/load` 读回。

| 编号 | 变更 | Rust 落点 | 状态 / 验证 |
|---|---|---|---|
| `HARNESS-36` | 补齐 `SessionLogStore::delete` 的真实实现（core 里此前只有「unsupported」默认） | `agent/session/storage.rs::WorkspaceSessionLogStore::delete`（删 `key.storage_path()` 与 `key.legacy_storage_path()` 两处子树，缺一则跳过、重复删除 no-op）、`agentscope-core/src/journal/in_memory.rs::InMemorySessionLogStore::delete`（2026-12-04 复核：core 会话存储已迁至 `src/journal/`，旧路径 `src/session/` 不存在）；新增 `HarnessAgent::delete_session(&RuntimeContext)`（`session_key(context)` + `store.delete`，与 `list_session_keys` 同一 key 解析） | 已完成；`cargo test -p agentscope-harness --lib` → **625 passed**（新增 `deleting_a_session_removes_the_journal_and_its_legacy_copy`）、`cargo test -p agentscope-core --lib` → **466 passed / 3 ignored**；反向验证：`WorkspaceSessionLogStore::delete` 写成 no-op → ACP `deleting_a_persisted_session_removes_its_history` FAILED |

### 3.5.6 2026-11-08 Java 提交批次（`1d8f9dc04` 之后 31 个提交中归本模块的部分，`1d8f9dc04..5baff2613`）

> 来源：用户指定窗口 `1d8f9dc04..5baff2613`（31 提交，2026-11-02~11-08）的迁移批次。core / model / protocol / sandbox / mem 侧见各自 tracker。行号为改后文件行号，本轮未运行 cargo（由主智能体统一验证）。

| SHA | 摘要（可截断） | 结论 | Rust 落点（文件:行，能省则省） | 说明或遗留 |
|---|---|---|---|---|
| `2b4a1cbe1` | 索引初始化失败时关闭连接 | ✔️既有已完成（架构差异） | `agent/workspace/index.rs:79`（`open` 只记路径）、`:105`（`ensure_open`） | Rust 是**惰性开连接**：`open()` 不建连，`ensure_open()` 里 `init_schema_on(&conn)` 失败即 return，局部 `conn` 出作用域即 Drop 关闭，不存在 Java「已取得连接却返回 null」的泄漏窗口 |
| `e40a11a98` | read_file 单页上限可配置（char 计） | ❌不可迁移（工具契约不同） | `tool/filesystem_tools.rs:83`（`ReadFileParams`）、`:190`（schema） | Java `readFile` 是 **char_offset/max_chars 分页**（默认 16000、硬上限 32000），Rust `read_file` 是**行分页**（`offset`/`limit`，默认 100 行、无硬上限），不是同一参数；强行对齐需改对外工具契约（schema/模型提示/全部调用方），属单独立项 |
| `6fa26e6e7` | Revert：edit_file native path 由 base64 改回 heredoc | ❌不可迁移（Java 已 revert，Rust 无此路径） | `filesystem/sandbox.rs:77`（`edit` 直接委托 inner FS） | Rust 没有 python heredoc / base64 脚本式 native edit：沙箱的 `read/write/edit` 全部委托底层 `Filesystem`；`base64` 仅用于 Windows `pwsh -EncodedCommand` 与二进制内容编码，与本提交无关 |
| `cffb72979` | per-call 模型选择（`RuntimeContext.modelId`）的 harness 部分 | ⚠️部分（报告判「受 core 阻塞、本批无可落地改动」；core 同批已落地） | 未改；现状固定模型：`agent/middleware/memory_flush.rs:35`、`agent/memory/compaction.rs`（`ConversationCompactor::with_model`） | core `cffb72979` 已提供 `RuntimeContext.model_id` + `ReActAgent::effective_model`；harness 中间件/子代理仍持 build 期的 `Arc<dyn Model>`，**未接线**（「语义天然成立」的前提已因 core 加字段而失效）。完整落地需：配置模型优先、否则用 per-call 模型；并在 `AgentSession`/`DefaultAgentManager` 构造子上下文时显式清空 model id（Java `stripCallerModel`） |
| `7ad4939f4` | 执行超时/取消/错误码契约统一到 filesystem + shell 工具层 | 🆕本轮落地（超时部分） | `filesystem/mod.rs:104-120`（`ExecuteResponse::TIMEOUT_EXIT_CODE = 124` + `timed_out()`）、`filesystem/sandbox.rs:253-263`、`tool/shell_execute_tool.rs:54-113/182-187/219-223` | 本地执行超时由 `-1` 改为 `124` 并带秒数说明；shell 工具输出 `Timed out: true` 行，`timeout <= 0` 在**执行前**拒绝（`timeout must be a positive number of seconds.`）。Java 的 `SandboxException.ExecTimeoutException/ExecStatusUnknownException` 在 Rust 无异常体系（统一 `Result<_, Error>`），不迁移 |
| `5f1691c2e` | 命令预算用到响应头 + 超时异常携带 cause | ⚠️部分（仅报文对齐） | `filesystem/sandbox.rs:253-258` | 该提交的 harness 侧只给 `ExecTimeoutException` 加带 cause 的构造器（供 Kubernetes 侧透传底层原因）；Rust 超时不作为错误返回（返回 `ExecuteResponse`）、无 cause 可带，故只把报文对齐为 Java 风格 `Command timed out after {n} seconds…`。crate 侧的响应头预算见 SANDBOX §3.5.3 |
| `85fa9a602` | 文档块在会话生命周期中不被降级/丢弃（harness 部分） | 🆕本轮落地 | `agent/memory/flush.rs`（`render_content_blocks`/`render_tool_result`）、`agent/memory/compaction.rs`（`render_message_for_summary` + `extract_tool_result_documents`）、`middleware/agent_trace.rs`（`PRE_CALL` 预览）、`tool/agent_spawn.rs`（子代理回复）；均复用 `agentscope_core::formatter::document_reference` | 四个文本 sink 全部补上文档引用；compaction 的 tool_result 引用追加在 500 字预览**之外**（长结果不会把引用截掉）。core 的 `DocumentReferenceRenderer` 同批由 core 路落地（见 CORE §3.5.6），harness 不重建平行实现 |

**遗留与风险**

1. **超时已改为独立标志**：`ExecuteResponse` 新增 `pub timed_out: bool`，`timed_out()` 读该字段，不再由 `exit_code == 124` 反推（用户命令自身 `exit 124` 不再被误报）。写入点：本地 `SandboxBackedFilesystem` 超时分支置 `true`；`extensions-sandbox/src/fs_spec.rs` 的远端路径因 `ExecResult` 无该字段，仍以 124 映射（e2b/daytona 后端用 `None`/`-1` 表达的仍为 false）。
2. **两套执行路径的超时表示仍不一致**：仅 `SandboxBackedFilesystem`（本地进程）改用 124；`agent/sandbox/docker.rs` 的 `ExecResult` 仍以 `exit_code = -1` 表达超时（消费方在 extensions 侧）。另外超时分支 `truncated` 保持 `true`（`verification/verifiers.rs` 依赖 `output_truncated`），Java 对应场景为 `false`。
3. **`e40a11a98` 需产品决策**：read_file 的行分页 vs char 分页是工具契约差异，不是可配置化改造。
4. **跨 crate 依赖**：本批四处 import `agentscope_core::formatter::{render_message_text, render_document_reference}`（core 侧同批产物）；若 core 侧改名需同步这四处。

## 3.7 2026-12-04 上下文管理与恢复加固（#4399，harness 侧）

> 逐条口径与执行回执见 [`history/HARNESS__MIGRATION_HISTORY.md`](./history/HARNESS__MIGRATION_HISTORY.md) §A/§B；core 侧见 `CORE-34/35`。

| 编号 | 变更 | Rust 落点 | 状态 / 验证 |
|---|---|---|---|
| `HARNESS-38` | 未知窗口的输入预算改 `FALLBACK_INPUT_TOKENS = 64_000`（保守起步，溢出后由 `LearnedContextWindows` 抬升） | `agent/context/builder.rs` | 已完成；随 `CORE-35` 一并验证 |
| `HARNESS-39` | 布局把 `task_delivery` 从 runtime state 拆出单列（conversation → task_delivery → runtime state → references）；`revision` 只在业务版本（非内容哈希）时输出 | `agent/context/render.rs` | 已完成；新增 `a_content_hash_revision_is_not_rendered`、`task_deliveries_are_listed_between_conversation_and_runtime_state` |
| `HARNESS-40` | 记忆提交门控：`ConsolidationOutput{text,incomplete,saw_tool_block}`，flush/consolidator 在截断或工具调用时一律不落盘、不推进 watermark；两条 prompt 补 provenance/冲突/「记忆是数据」 | `agent/memory/flush.rs`、`agent/memory/consolidator.rs` | 已完成；新增 3 条 `ConsolidationOutput` 单测 |
| `HARNESS-41` | 记忆类工具输出边界：`memory_get` 12k 总预算 + 2k 单行上限 + `charOffset`/`nextCharOffset` 分页；`memory_search` / `session_search` 三工具统一 12k 序列化预算与截断事实行 | `tool/memory_get.rs`、`tool/memory_search.rs`、`tool/session_search.rs` | 已完成；`cargo test -p agentscope-harness --lib -j 2` → **817 passed / 0 failed / 7 ignored** |
| `HARNESS-42` | 子代理 materializer 透传调用者 `RuntimeContext`（`materialize(..., rc)`、`resolve_exposed(id, rc)`、新增 `run_subagent_with_context`，删除 stub） | `agent/gateway/harness_gateway.rs`、`agent/gateway/task_bridge.rs` | 已完成 |
| `HARNESS-43` | shell 输出的 `agentscope_output_sha256` 与落盘保存路径 | — | 待裁定（P2）：需要扩 `Sandbox` 端口才能拿到 digest/保存路径；口径本身列为「不建议照搬 660 行 StreamCapture」 |
| `HARNESS-44` | 对话内压缩的阈值窗口只在 `build()` 算一次（`LearnedContextWindows::effective_window(构建期 model)`），per-call 选模（`RuntimeContext.model_id`）的窗口变化不重算 | `agent/harness_agent.rs:2822`（`effective_window(model.as_ref())`）、`:2825`（`ContextPressureMiddleware::new(&cfg, window, agent_id)`）；`agent/middleware/context_pressure.rs:45` 结构体 / `:69` 构造器（行号 2026-12-04 第二轮复核） | 待办（P2）：需在 `on_reasoning` 拿到本轮 effective model 后重算阈值；`CompactionConfig` 也无「专用压缩模型」字段 |

> 主题 5 的「压缩保留最新用户输入」按用户裁定**不从 Java 迁移**（Rust 已自研重写，见 `AGENTS.md` §1）；主题 2（停止语义）与主题 6（重复失败护栏）原本已等价/已落地。

## 4. 项目状态与下一步
- **测试基线**（2026-11-01 Round 6 本轮实测）：
  - `cargo build -p agentscope-harness -j 2` → **EXITCODE=0**，warning 条数未变（既有 5 条：`mcp_client_manager.rs` 的 `SdkResult`、`sandbox/manager.rs` 的三个未使用导入、`gateway/harness_gateway.rs::ExposedSession` 字段未读）。
  - `cargo test -p agentscope-harness --lib -j 2 --no-fail-fast` → **603 passed / 0 failed / 0 ignored**（无 `^failures:` 段；基线 602，本轮 +1）。
  - 反向验证 1 处：把 `task_requirements_enabled` 透传临时写成恒 `false` → `task_requirements_reaches_the_embedded_agent` FAILED；恢复后重跑全绿。
  - 本轮未跑集成 target（`tests/*.rs`），改动不涉及 `tests/`。
- **测试基线**（2026-11-01 Round 5 实测，历史）：
  - `cargo build -p agentscope-harness -j 2` → **EXITCODE=0**，无新增 warning（既有 5 条：`mcp_client_manager.rs` 的 `SdkResult`、`sandbox/manager.rs` 的三个未使用导入、`gateway/harness_gateway.rs::ExposedSession` 字段未读）。
  - `cargo test -p agentscope-harness --lib -j 2 --no-fail-fast` → **602 passed / 0 failed / 0 ignored**（无 `^failures:` 段；基线 573，本批 +29）。
  - 反向验证 2 处：回退 `LocalFilesystemSpec::build` 的 project 下层 → `local_spec_builds_a_copy_on_write_overlay_over_the_project` FAILED；回退 `agent_spawn` 的 sink 写入 → `a_spawned_subagent_is_announced_as_a_subagent_exposed_event` FAILED；恢复后重跑全绿。
  - 本轮未跑集成 target（`tests/*.rs`），本轮改动不涉及 `tests/`。
- > 2026-12-04 复核（静态计数 + 上一轮实测）：`cargo test -p agentscope-harness --lib -j 2` → **817 passed / 7 ignored**（7 个 ignored 均为标注退役的旧压缩/预算测试 `#[ignore = "retired: ..."]`）；`src` 内测试属性 827 处、`tests/*.rs` 44 个。上表 603/602 为 2026-11-01 旧基线，仅作历史。
- **本 crate 主要薄弱点**：builder 装配面已无已知缺口（HARNESS-02/03/12 于 Round 5 关闭）；剩余均为跨 crate 项（HARNESS-16/17）与设计决定（§4.3）。

### 4.2 下一步与阻塞

1. **已完成（2026-10-31）**：HARNESS-04（`AsyncToolMiddleware`）、HARNESS-05（`SandboxLifecycleMiddleware`）两处「已落盘未接线」已接入 `build()`，另有 HARNESS-01/09 的装配链；每项均有走真实 `builder().build()` 的回归用例（`tests/harness_async_tool_wiring_test.rs`、`tests/harness_sandbox_wiring_test.rs`、`tests/harness_agent_built_test.rs`）。**2026-11-01 Round 4** 另关闭 HARNESS-07/08/10/11/13/14（无 core 依赖，逐行见 §3.5.1）。
2. ~~产品可用性~~：HARNESS-01（tools.json 治理）与 HARNESS-09（MCP 声明式注册）已串成同一条链（先 `mcpServers` 注册、后 `allow`/`deny` 过滤）。
3. **可靠性（已完成）**：HARNESS-02（failover）与 HARNESS-12（stopOnReject）所需 core 字段已由 core 落地，harness builder 于 2026-11-01 Round 5 完成透传（见 §3.5.1）。
4. **阻塞（已解除）**：HARNESS-03 的架构裁定落定——`FilesystemSpec` 上提到 harness（`filesystem/spec.rs`），扩展 crate 的 stand-in 可改回 harness 类型。
5. **跨 crate 项（2026-10-31 裁定后；2026-12-04 第二轮更正）**：原 HARNESS-15 已去重退役（归 acp `ACP-01`）、HARNESS-16 关闭为 `已完成`；**HARNESS-17 旧记「转待办」已过时**：Round 5 复核确认实例级注册表在 Round 1 即已落地（`RunRegistry::new` / `TaskExecutionRegistry::new` / `TrainingRouter::new`，全局入口只作 legacy），见 §3.5.1。三者均不在本 crate 边界内，仅登记不实施。
6. **2026-11-01 Round 4 观测**：本轮 20 路并行共享 `target` 下，单次 lib test 需排队 ~40 分钟、链接占 ~21 分钟；建议后续把 harness 的验证放到独立时段，或由主智能体集中跑一次。另一个真实副作用：core 新增 `ActionObservation.execution_details` 直接打穿了 harness 的测试构造（已就地补 `execution_details: None`）——**core 加字段必跑 `cargo test -p agentscope-harness --lib --no-run`** 以及时暴露。
7. **2026-11-01 Round 5 跨模块条目（core 侧需求，均只改 harness）**：
   - **CORE-07**：`tool/shell_execute_tool.rs::format_execute_output` 给结果挂 `ToolExecutionDetails`（`kind="shell"`、`outcome` Succeeded/Failed、`exit_code`、`output_truncated`），并用 `metadata.extend(...)` 与压缩计数器合并（**曾因 `metadata =` 覆写导致 4 个用例失败**）。用例：`a_successful_run_carries_shell_execution_details`、`a_nonzero_exit_code_is_a_failed_execution`。
   - **CORE-10**：`agent/context/context_middleware.rs` 在模型调用前发 `Custom` 事件（`kind="context_build"`），带 manifest 摘要与 `accepted`；被拒时 `accepted=false` 且**不发任何 provider 请求**。用例：`a_prepared_request_announces_one_context_build`、`a_rejected_request_announces_a_failed_build_and_never_calls_the_model`。
   - **CORE-12**：`tool/agent_spawn.rs` 经 `SubagentExposureSink` 记录新暴露子代理，`middleware/{subagents,dynamic_subagents}.rs` 在下一步 reasoning 前置 `SubagentExposed` 事件（`subagentId`/`agentId`/`sessionId`/`label`），`build()` 把同一个 sink 分给 spawn 工具与两个子代理中间件。用例：`agent_spawn.rs::a_spawned_subagent_is_announced_as_a_subagent_exposed_event`（含一次性语义）。
8. **2026-11-01 Round 5 交接（core-1 新增能力，harness 侧有意不接线）** —— **2026-11-01 用户确认：维持本决定，不评估 builder 开关**：
   - **`ToolSearchMiddleware`（`agentscope_core::tool::search`，含 `ToolSearchTool`）**：core 不自动注册，须宿主在构造 `ReActAgent` **之前**显式注册。**Java harness 模块无对应装配点**（全仓 `ToolSearchMiddleware` 只出现在 `agentscope-examples/.../ToolSearchExample.java` 与 core 自身测试），`HarnessAgent.java#Builder` 也无相关旋钮；按「与 Java 对齐、不扩大范围」不加入 builder，由宿主自行 `builder.middleware(...)` 注册（builder 已支持任意 `Middleware`）。若后续 Java 侧在 harness 加开关，再按同一模式补齐并登记本 tracker。
   - **`ToolExecutionContext::conversation_history()`**（读 `runtime` 的 `conversationHistory` 键，最近 32 条）：仅通知，harness 无需动作——`tool_runtime` 若已写入该键则工具自动可见；本轮不为此改 `harness_agent.rs` 的 runtime 注入。
9. **2026-11-01 Round 6 新增接线（CORE-09 的 harness 侧）**：`build()` 处 `task_requirements_enabled = self.task_requirements_enabled.unwrap_or_else(|| self.context_sources.task_context().requirement_proposals)` → `ReActAgent::builder().task_requirements_enabled(v)`，开启后 core 在 `build()` 注册 `task_requirement_propose`（注入本 agent 的共享 task bag）。**与 Java 对齐**：Java 为 `inner.enableTaskRequirements(contextSources.taskContext().requirementProposals())`，本 crate 已有等价物 `ContextSources::task_context()`（`agent/context/source.rs:182`）+ `TaskContextOptions::allow_requirement_proposals()`（`agent/context/policy.rs:177`），默认路径完全对齐（`.task_context(allow_requirement_proposals())` → 工具自动装上）。**唯一新增的 Java 外 API**：`HarnessAgentBuilder::task_requirements(bool)`（`harness_agent.rs:1085`），仅作显式覆盖（Java 无此旋钮），使宿主能在不开任务投影时单独启用/关闭该工具。用例：`harness_agent.rs::task_requirements_reaches_the_embedded_agent`（旋钮 `true` → getter `true`；不设置 → `false`；`task_context(allow_requirement_proposals())` → `true`）。另注：Java 的 `TaskReminderMiddleware(taskListEnabled, taskRequirementsEnabled)` 带 requirements 提示，Rust `TaskReminderMiddleware` 只渲染 todo 段落（未迁移的提示层差异，未扩大范围）。

### 4.3 与 Java 的已知差异（有意为之，非缺口）

#### 4.3.1 设计决定（不迁移）

| 编号 | 项 | Java 参考 | 不迁移理由（源码级依据） | 影响面 |
|---|---|---|---|---|
| HARNESS-D01 | `StateStoreActionObserver` / `StoredActionObservation` 的独立观测存储与回放 | `observation/StateStoreActionObserver.java`、`observation/StoredActionObservation.java` | Rust 以 `core::observation::ActionObservation`（只带身份，不带证据）+ `verification::SettledAction` 由调用方传证；`verification/mod.rs:22-33` 明确「引入 store 会形成与 session journal 平行的持久化路径」，故不迁 | verification 需调用方自备证据与持久化（见 HARNESS-06） |
| HARNESS-D02 | `HarnessSandboxJacksonModule`（Jackson 多态注册模块） | `sandbox/json/HarnessSandboxJacksonModule.java` | Rust 用 serde 标签枚举表达同一多态：`sandbox/layout.rs:216 WorkspaceEntry`、`sandbox/layout.rs:297 LayoutSpec`；`rg 'HarnessSandboxJacksonModule'` 零命中 | 无（JVM 序列化专属） |
| HARNESS-D03 | `HarnessRuntimeMiddleware` 标记接口（框架自有中间件不被 `fromAgent` 复制） | `middleware/HarnessRuntimeMiddleware.java` | Rust 无 Java `Builder.fromAgent(ReActAgent)` 的等价构造（`rg 'from_agent|fromAgent' harness_agent.rs` 零命中；`subagent/protocol/codec.rs:25 from_agent_event` 是无关的协议转换）；`rg 'HarnessRuntimeMiddleware'` 零命中 | 无 |
| HARNESS-D04 | `externalSubagentTool(Object)` / `registerExternalSchemas(List<ToolSchema>)` 的 JVM 反射式注入 | `HarnessAgent.java#Builder.externalSubagentTool,registerExternalSchemas`；`toolkit.registerSchemas` | Rust 侧等价能力为 `Toolkit::register_tool(Arc<dyn Tool>)` 与 `core::tool::SchemaOnlyTool`（`core/src/tool/schema_only_tool.rs`）；`rg 'external_subagent|register_external_schemas'` 零命中 | 宿主需显式注册外部工具（ACP 已这么做，`acp/session.rs:1107`） |
| HARNESS-D05 | 抽象基类 `AbstractBaseSandbox` / `AbstractSandboxFilesystem` / `BaseSandboxFilesystem` | `sandbox/AbstractBaseSandbox.java`、`filesystem/sandbox/{AbstractSandboxFilesystem,BaseSandboxFilesystem}.java` | Rust 以 trait + 组合表达：`sandbox/mod.rs:76 Sandbox`、`:118 SandboxClient`、`filesystem/mod.rs:122 Filesystem`、`filesystem/sandbox.rs:17 SandboxFilesystem`；`rg 'AbstractBaseSandbox|BaseSandboxFilesystem'` 零命中 | 无（模板方法模式由组合替代） |
| HARNESS-D06 | `LocalFilesystemWithShell`（把 shell 能力塞进 FS 接口） | `filesystem/local/LocalFilesystemWithShell.java` | Rust 把 shell 做成独立工具 `tool/shell_execute_tool.rs`（`ShellExecuteTool`），FS 与 exec 解耦；`rg 'LocalFilesystemWithShell'` 零命中 | shell 与 FS 权限需分别配置（`harness_agent.rs:1065 disable_shell_tool`） |
| HARNESS-D07 | `SandboxAware`（DI 容器标记接口） | `sandbox/SandboxAware.java` | Rust 依赖显式 `Arc` 注入，无需容器标记；`rg 'SandboxAware'` 零命中 | 无 |
| HARNESS-D08 | `HarnessAgentBuilderSupport`（构建期静态辅助类） | `HarnessAgent.java`、`HarnessAgentBuilderSupport.java` | Rust 单文件 builder（`harness_agent.rs:806-1400`）已覆盖其职责，无拆分必要 | 无 |
| HARNESS-D09 | `ProjectAwareOverlay`（按 project 挂载 overlay 的 FS 装饰器） | `filesystem/ProjectAwareOverlay.java` | Rust 已用 `OverlayFilesystem`（写穿透 overlay）与 `CompositeFilesystem`（前缀路由）组合表达同一语义，且 harness 无 Java `ProjectRegistry` / `WorkspaceManager.getProject()` 等价物（`rg 'project_aware|ProjectRegistry'` 零命中）。2026-11-01 新增 `RoutedSandboxFilesystem` 后可直接拼出「primary 沙箱 + 前缀挂载」，无需另建装饰器 | 多 project 路由由宿主用 `CompositeFilesystem` 组合 |
| HARNESS-D11 | 上下文压缩不迁 Java 的「额外调一次模型摘要 + 替换历史」；改为**对话内自压缩** | `memory/compaction/ConversationCompactor.java`、`middleware/ConversationCompactionMiddleware.java`（Java 以辅助模型总结后改写会话） | 现行链路：provider `usage.input_tokens` 跨阈值 → `ContextPressureMiddleware`（`agent/middleware/context_pressure.rs:45`）**只在消息尾部**追加 `metadata.reminder_kind="context_pressure"` 的 `User` 提示（`on_reasoning` 拼到 `ReasoningInput.messages` 尾，`messages[0]` 逐字节不变，保 prefix cache）→ 模型自己调 `compact_conversation(summary, keep_last, checkpoint?)`（`tool/compact_conversation.rs`）→ 中间件提交 `ActingResultsHandle::compact_history(keep_last)` → core `message::compact::keep_recent_tail`（`crates/agentscope-core/src/message/compact.rs:20`）只动尾部、不拆 tool_use/tool_result 配对。全程不调第二个模型 | `ConversationCompactor::compact_now()` 与 `compact_context` 工具均已退役（`compact_context` 不再向模型注册，见 `harness_agent.rs::compact_context_is_not_offered_to_the_model`；宿主 `/compact` 改走 `request_in_dialogue_compaction`）；用户故事见 `docs/rust/context-compaction/USER_STORIES.md` |

#### 4.3.2 设计决定与已知差异

| 编号 | 项 | Rust 实现 | 与 Java 的差异 | 为何保留（收益/依据） |
|---|---|---|---|---|
| HARNESS-X01 | 双轨 session：`session_history_mode` 默认 `EventLog`，`Legacy` 仅显式 opt-out | `harness_agent.rs:795`（默认值）、`:1389-1392`（切 Legacy 的 doc）、`:2192-2210`（`match &session_log_store` 的两个 builder 分支） | Java 以 `legacySessionHistory(boolean)` 反向开关；Rust 用枚举且默认不兼容旧布局 | 单一历史权威：EventLog 下 `StateCheckpointMiddleware` **不挂载**（`harness_agent.rs:2111`），避免两个写入者在崩溃后互相矛盾（Java 同样规则） |
| HARNESS-X02 | HITL 走 `ConfirmHandler` 内联 await | `harness_agent.rs:421,1263`；core `react_agent.rs:3367`（调用点） | Java 用 `GenerateReason::PERMISSION_ASKING` + `Msg.METADATA_CONFIRM_RESULTS` 恢复（core `ReActAgent.java:2217,2294`，32 轮上限）；Rust 无该往返，直接 await handler | 无 32 轮上限、无需重建对话；代价：控制面不可达时按 deny 处理（Java 抛异常） |
| HARNESS-X03 | ACP 为 Rust 原生实现，独立 crate | `crates/agentscope-extensions-acp/`（17 个源文件 + 6 个集成测试） | Java `agentscope-harness` 只有 `io.agentscope.harness.agent.**` 单包（295 类，无 `acp`/`mcp`/`cli`/`event` 子包），故 ACP 无 Java 基线 | 以 ACP 生态（`agent-client-protocol`）为准，`acp/session.rs` 承载会话/权限/模型切换 |
| HARNESS-X04 | `SessionCompactor`/`SessionHistorySource`/`AgentRuntimeSource`/`AgentTaskStarter` 归宿主，不在 harness 实现 | `crates/agentscope-extensions-controlplane/src/adapter/{support,host_impls,task_starter}.rs`（trait + `HarnessSessionCompactor`/`StoreSessionHistorySource` 实现） | Java 同名接口也在 controlplane（`extensions-controlplane/.../adapter/*.java`），harness 同样不实现；但 Rust 的 harness 额外提供 `SessionLog`/`SessionProjection` 作为实现底座（`session/storage.rs`、core `session/views.rs`） | 依赖方向正确（extensions → harness），harness 不反向依赖控制面 |
| HARNESS-X05 | 后台任务用 `tokio::spawn`，`JoinHandle` drop 即 detach | `agent/subagent/task/background.rs:29,71`（`attach_handle` 可选持有）、`agent/bus/async_tool.rs` | Java 用 `ExecutorService` + `Future`，`cancel(true)` 可中断 | 工具执行**永不取消**（与 Java 语义一致：offload 后后台跑完）；drop=detach 避免误杀；停机由 `GracefulShutdownController` 统一 |
| HARNESS-X06 | 会话轮次互斥用 `tokio::sync::Mutex` 的 `OwnedMutexGuard` 表达租约 | `gateway/session_turn_gate.rs:67 try_acquire`；控制面另有 `TurnLease`（`extensions-controlplane/src/store/session_turn_gate.rs`） | Java `SessionTurnGate#acquire` 返回 `TurnLease extends AutoCloseable`（`gateway/TurnLease.java:25`），靠 close 释放 | RAII 保证释放（含 panic 路径），无泄漏租约 |
| HARNESS-X07 | MCP 工具默认用原始名（不加 `server__`） | `agent/mcp.rs:269-283` | Java 需 `isPrefixToolNames()` 显式开启才加前缀（`McpServerRegistrar.java:146`），Rust 目前**无该开关**（HARNESS-08 为缺口，默认行为本身一致） | 默认对齐 Java；缺口仅限可选增强 |
| HARNESS-X08 | context 预算超限只作 manifest 诊断，不阻断请求 | `agent/context/builder.rs:297`（`prepare_best_effort` → `validation="budget_exceeded_best_effort"`）、`:125`（`PrepareOutcome::BudgetExceeded`） | Java 抛 `ContextBudgetExceededException`（`context/ContextBudgetExceededException.java`）由调用方捕获 | 预设窗口未必是 provider 真实上限：先宽松发送，真超限由 `ContextLengthRetry` 兜底；压缩由对话内自压缩负责（HARNESS-D11），不再由预算拒绝驱动 |
| HARNESS-X09 | 工作区路径白名单以 `LocalFilesystem::additional_roots` 表达，而非独立 `PathPolicy` 类 | `filesystem/local.rs:189,201-254`（`LocalFsMode::Rooted` + `additional_roots`） | Java `workspace/PathPolicy.java` 是独立不可变类，随 `LocalFilesystemSpec` 注入 | 收敛到 FS 自身，减少跨层传参；语义等价（空策略=拒绝绝对路径可由 `Rooted` + 空 roots 表达） |
| HARNESS-X10 | context 约定文案以资源 + **显式** instruction 注册，不默认注入 | `agent/context/conventions.rs`（`CONTEXT_CONVENTIONS` = `include_str!("../../../assets/context-conventions.md")`）；调用方 `builder.instruction(CONTEXT_CONVENTIONS_INSTRUCTION_ID, CONTEXT_CONVENTIONS)` | Java `ContextConventionsMiddleware` 默认挂载并每调用重置 `WorkspaceContextMaterials` 后注入（`order() = MAX_VALUE-1000`），Rust 默认不注册 | Rust 的 context 编译器本身是 opt-in：注册任何 instruction 都会启用 `ContextMiddleware`（预算估计 + 溢出转 compaction），默认注入会把所有 agent 无声拉进该路径，改变既有部署的请求形状与 token 成本；显式注册保留同一文案与同一 System/required 语义 |

## 5. 执行约定（所有会话必须遵守）

- 开工前：读本文件 + `docs/migrations/extensions/EXTENSIONS_GAP_TRACKER.md` + `git status`；确认 `cargo build -p agentscope-harness` 基线。
- 改动中：保持 `cargo build/test -p agentscope-harness` 通过；**不得**用「删断言 / `#[ignore]` / 删功能」凑绿。
- **边界**：本模块可改 `crates/agentscope-harness/**`；`crates/agentscope-core/**` 的改动（HARNESS-02/12/13）必须由 core 独占串行并在此登记；`crates/agentscope-extensions-*` 只登记不代改。
- **装配验证**：新增中间件/工具必须有**走真实 `HarnessAgentBuilder::build()`** 的测试（直接构造中间件不算）；`trait` 默认实现会掩盖漏实现（历史 `on_bridge_attached` 事故）。
- 完工后：更新 §3.5 对应行状态 + §4.1/§4.2，并在 `docs/migrations/extensions/EXTENSIONS_GAP_TRACKER.md` §1 对应行登记；执行记录写 `docs/migrations/extensions/history/HARNESS__MIGRATION_HISTORY.md`。
- 判绿口径：只看 `^failures:` 段与 `EXITCODE`；`rg` 零命中须 2–3 个同义词交叉验证后才可记为「未实现」。

## 3.6 2026-11-09 上游迁移（Java `a63c62590`）

- **HARNESS-37（已完成）**：`SessionTurnGate` 空闲 key 驱逐（Java #3533 的缺陷 ①）——`gates` 改为 `Arc<Mutex<HashMap<String, Arc<Gate>>>>`，`Gate{mutex, leases}` 以「持有者 + 等待者」计数，`LeaseTicket` 在 await 前登记、Drop 时在同一把锁内递减并在归零时 `remove`；`acquire`/`try_acquire` 返回 `SessionTurnLease`（`controlplane` 的 `ControlPlaneTurnLease` 已同步）。Java 的缺陷 ②（`close()` 非幂等）在 Rust 不适用（`OwnedMutexGuard` drop 幂等）。用例 `idle_keys_are_evicted_from_the_gate_map`、`a_key_is_evicted_only_after_its_last_waiter_leaves`，反向验证去掉 `remove` → FAILED。
- 已知：`xxl-job` 单次触发双计（Java `98ef4ee87`）在 Rust 不存在（`xxljob/mod.rs` 只调 `task.run`，无额外 increment），无需迁移。

## 6. 执行记录

- 归档：`docs/migrations/extensions/history/HARNESS__MIGRATION_HISTORY.md`（本轮未新建，按 BRIEF 要求历史进程不入本文件）。

### 2026-11-14 迁移批次（Java 9ab7a4fab..a4306d63d，harness 组）

| 提交 | 结论 | Rust 落地位置 | 测试 | 与 Java 偏差 |
|---|---|---|---|---|
| `36cabf4a5` session_search 结果可被 evict | 已迁移 | `agent/memory/eviction.rs`（`default_excluded_tools` 移除 `session_search`）、`tool/session_search.rs`（ceilning 注释） | `eviction::tests::oversized_session_search_results_are_evictable` | Rust 默认排除表仍多含 `grep_files`/`glob_files`/`list_files`（既有偏差，本次未动）；`compaction.rs` 的 prune 排除表按 Java 保持含 `session_search` |
| `867c092c4` web 工具共享默认 HttpClient | 已迁移 | `tool/web_tools.rs`：`shared_default_client()` 用 `OnceLock` 持有进程级 client，`http()` 返回 `&reqwest::Client` | `default_constructed_web_tools_share_one_client`（`ptr::eq` 断言默认构造共享、注入的不共享） | Rust 原实现是每次调用新建 client（比 Java 的每次 build 更糟），现改为共享；注入 client 生命周期仍归调用方 |
| `3438964bb` gateway turn lease 按订阅作用域 | 不适用 | `agent/gateway/harness_gateway.rs`：无 Reactor `Mono.defer` + 共享 `AtomicReference<TurnLease>` 结构；`run_with_outbound`/`run_subagent`/`run_wakeup` 各自在 async 体内持有局部 `_guard`，订阅即作用域、drop 即释放 | 新增 `a_cancelled_turn_releases_its_gate_lease`（abort 中途取消后 gate 立即空出，下一次 turn 可入） | 无。语义已由 RAII 保证，不需要对应改动 |
| `bedf292ad` workspace 队列原子 claim | 已迁移 | `agent/bus/workspace_message_bus.rs`（`.payload` → `.ready` → `.ready.claim` 协议，旧 `.json` 仍可 drain，claim 冲突跳过、读失败释放 claim、删失败保留 claim、claim 存储异常上抛）；`filesystem/mod.rs` 新增 `already_exists_error` / `is_already_exists_error`（对应 Java `WriteResult.alreadyExists` / `isAlreadyExists`）；`filesystem/local.rs` 改 `create_new` 原子独占创建；`filesystem/remote/mod.rs` 复用同一错误构造；`ensure_dir` 容忍 create-if-absent 冲突（并发 producer 抢写 `.keep`） | `harness_bus_test.rs`：`queue_entries_publish_a_ready_marker_after_the_payload`、`a_payload_without_a_ready_marker_is_not_drainable`、`a_claimed_entry_is_not_returned_to_a_second_drainer`、`legacy_json_queue_entries_are_still_drained`；反向验证：去掉冲突分支 → 后者 FAILED | `Filesystem::write` 返回 `Result<()>` 而非 Result 结构，冲突靠共享错误文案识别（routed 沙箱后端的冲突会被当成存储故障）；sandbox 后端（`crates/agentscope-extensions-sandbox/src/fs_spec.rs`）的独占占位/失败清理未迁移（越权 crate + Rust 无占位文件模型） |
| `55498cf00` ROOTED 本地 FS 的 namespace 边界 | 不适用 | Rust `LocalFilesystem::resolve` 忽略 `RuntimeContext`，不做 namespace 前缀（隔离只在 `RemoteFilesystem` 的 store namespace）；`LocalFsMode::Rooted` 已要求绝对路径落在 root/additional_roots 内 | 无 | Rust 不存在「同一个 workspace root 下的 per-session namespace 目录」这一前提，也就没有绝对路径绕过边界的问题 |
| `9cdaa81dd` skill staging 路径穿越 | 已迁移 | `agent/skill/stager.rs`：新增 `source_namespace_segment`（源标识归一为单段 + 冲突时 sha256 后缀，Windows 设备名加 `_` 前缀）与 `resolve_staging_directory`（拒绝 `/`、`\`、`:`、尾点/尾空格、Windows 设备名、非直接子目录）；`stage` 遇非法名记 warn 并写 `StageResult::None`，其余 skill 继续 | `an_absolute_skill_name_cannot_write_outside_the_cache`、`traversal_and_device_names_are_rejected_as_skill_names`、`a_source_namespace_is_mapped_to_one_safe_segment`；反向验证：改回裸 `join` → 首条 FAILED | Rust cache 布局无 scope 段（`.skills-cache/<ns>/<name>`，Java 为 `<scope>/<ns>/<name>`）；未引入 symlink 安全操作（Java 同） |
| `e6a422900` 子智能体任务句柄按存储 namespace 隔离 | 已迁移 | `agent/subagent/task/workspace.rs`：`LocalTaskKey{namespace, session_id, task_id}`，`get_task`/`put_task`/`remove_task`/`list_tasks`/`cancel_task`/`sweep_once`/`write_back_context`/heartbeat 全部改用该键 | `local_handles_are_isolated_by_storage_namespace`（同名 session 下 bob 看不到/取消/删除 alice 的句柄与记录）+ 反向验证（namespace 置空 → FAILED） | 复用既有 `namespace_for`（等价 Java `WorkspaceManager.taskStorageNamespace`），无需改 `workspace/**`；Rust 本地 FS 无 `storageNamespace`（无 namespace 概念）；未新增 `LocalFilesystem::storageNamespace` |
| `e5dd38983` memory 读取锚定调用方 namespace | 部分 | 已改 `tool/memory_get.rs`：工具描述改为「相对调用方的 memory namespace」；路径先归一（`\`→`/`、去前导空白与 `/`）再 `validate_path`，使 `  ../x` 也被拒（对齐 Java `requireSafeRelativePath`）。**未改（禁区）**：`agent/workspace/manager.rs` 的 `read_with_override` 仍回落 workspace 根 | `harness_memory_tool_test.rs::memory_get_reports_missing_file_and_traversal` 增补前导空白用例 | 待主 agent 处理：`read_namespaced_runtime_data`（filesystem → namespace 内回落，legacy 根副本只 warn 不服务）、`resolve_runtime_data_path` 复用同一 namespace、task record 读同样锚定；另 `MemoryGetTool`/`MemorySaveTool` 仍写死 `RuntimeContext::default()`（`ToolExecutionContext` 只有 `runtime: JsonMap`，无 RuntimeContext 字段），身份无法下传 |

验证：`cargo check -p agentscope-harness --all-targets` 通过（仅既有 warning）；`cargo test -p agentscope-harness --lib` 654 passed / 0 failed；`--test harness_bus_test` 19 passed；`--test harness_memory_tool_test` 5 passed；`--test harness_channel_test` 6 passed。

### 2026-11-14 迁移批次补充（`e5dd38983` 的 workspace 侧，主 agent 收尾）

harness 子智能体因文件所有权跳过 `agent/workspace/manager.rs`，本项由主 agent 补齐：

| 项 | 状态 | 落地位置 | 说明 |
|---|---|---|---|
| `readNamespacedRuntimeData` 等价 | 已完成 | `agent/workspace/manager.rs::read_namespaced_runtime_data` | filesystem 优先，其次调用者 namespace；namespace 为空或无 filesystem 时保留历史 root 读取（写入路径此时也不 namespace） |
| `readMemoryMd` 锚定 | 已完成 | 同上；`read_memory_md` 改走 namespaced 读取 | 对齐 Java `readMemoryFileUtf8` 非路由分支 |
| task record / sweep marker 读 | 已完成 | `read_writable_workspace_relative_utf8` 改走 namespaced 读取 | 写入路径本就按 namespace 落盘，读路径原为唯一漏点 |
| root 残留副本一次性告警 | 已完成 | `warn_when_unnamespaced_root_copy_exists` + `Mutex<HashSet>` 字段 | 对齐 Java `warnedLegacyRootCopies`（每 manager 每路径一次） |
| namespace 解析复用 | 已完成 | `namespace_of` / `resolve_in_namespace` | 与 `resolve_runtime_data_path` 共用同一份规则 |
| `requireSafeRelativePath` 公开 | 不适用 | — | Rust `require_safe_relative_path` 已是模块内共享函数 |

测试：`agent::workspace::manager` 7 passed（新增 2 条：`a_root_level_memory_copy_is_not_served_to_an_identified_caller`、`memory_reads_stay_inside_the_callers_namespace`；反向验证：把 fallback 改回 workspace root → 两条 FAILED）。


### 2026-11-14 迁移批次（Java 5e1a102f4 / e46890477 / f45820e2a，capability 组）

| 提交 | 结论 | Rust 位置 / 说明 | 测试 |
|---|---|---|---|
| `5e1a102f4` capability surface（harness 侧） | **部分**（语义迁移） | `HarnessAgentBuilder::capability_resolver(...)` 转发给内嵌 `ReActAgent`（与 core 同一份 surface，工具 schema / 执行门自动生效）；`HarnessSkillMiddleware::on_system_prompt` 把可见目录裁成 `SkillFilter ∩ grant`（授权面只能收窄，overlay 不能放大）；`LoadSkillTool`/`LazyLoadSkillTool` 标记 `is_system()` 并在 `Tool::call` 内做 per-skill 门（未授权与不存在返回逐字相同的 "Unknown skillId ... Available skills: <仅已授权>"，不泄漏存在性）；`SkillCache` 新增 `skillId -> name` 映射（`load_name_index`），使按 name 的 grant 能覆盖同一 skill 的各来源副本 | `agent::middleware::skill_middleware::tests::the_prompt_catalog_is_trimmed_by_the_capability_grant`、`agent::skill::load_tool::tests::an_ungranted_skill_reads_exactly_like_an_unknown_one` |
| `e46890477` 确认规则持久化 | 已迁移（core 侧） | 见 CORE tracker；harness 无需改动（`set_permission_context`/`add_permission_rule` 已转发） | core 用例 |
| `f45820e2a` `replacePermissionContext` | **不适用**（已有等价能力） | Rust 无 `(userId, sessionId)` 多会话寻址；`HarnessAgent::set_permission_context(ctx)` 就是「替换本会话权限上下文」的等价入口 | 既有权限用例 |

**与 Java 的偏差（harness 侧）**：① skill 预置/落盘未按 grant 收窄（Java 只把已授权 skill 物化到 `.skills-cache`，并收窄 sandbox 工作区投影）；Rust 的 stager 在构建期运行、没有 per-call 上下文，`filesystem/`、`sandbox/` 本轮未改。② `load_skill_through_path` 的索引仍来自磁盘全量扫描（`load_index`），授权只靠调用期门与 prompt 裁剪，不靠目录本身；③ 未迁移 `SandboxLifecycleMiddleware` / `WorkspaceProjectionApplier` / `MarketplaceStager` 的 grant 收窄（依赖 sandbox 侧改造，属后续批次）。

**验证**：`cargo check -p agentscope-core -p agentscope-harness --all-targets` 通过；`cargo test -p agentscope-harness --lib` → **658 passed / 0 failed**；反向验证 2 项（prompt 裁剪、加载门）FAILED 后还原。

### 2026-11-14 迁移批次（Java c05e4b91f，model-vocab 组）

**已迁移**
- `ConversationCompactionMiddleware` 现在按 **run 钉住的模型**（`RuntimeContext::pinned_model`，即 Java `react.getModel(ctx)`）做摘要、并让事件里的 model 名跟随它，而不是只用构建期 compactor 的模型：使用 per-call 选模（`call_with_model` / `MODEL_ID_CONTEXT_KEY`）的会话不再用默认模型摘要。测试 `agent::middleware::conversation_compaction::tests::the_run_pinned_model_summarizes_the_conversation`（反向验证：`run_compactor` 退回构建期实例 → FAILED）。

**不适用 / 未迁移（实证理由）**
- `AgentSession` 清除调用方 per-call 选择：Rust 的 session dispatch 自己构造 per-run `Extensions`（`session.rs` 只注入 recorder/execution），从不转发调用方 `RuntimeContext` 的 `model_id`，会话轮次结构上不可能继承，加清除属死代码。
- `DefaultAgentManager` / `SubAgentTool` 剥离调用方模型：Rust 子智能体由 `agent_spawn` 以全新的 child context 运行，父 ctx 的模型选择不会流入。
- `HarnessAgent.Builder.model(String)` 的「构建期即解析」：Rust builder 只接受实例 + `model_resolver`，`fallback_model_by_name` 已是构建期解析，且无 identity 模式可迁。
- `AgentTraceMiddleware` 报模型名：Rust trace 不解析模型名（模型信息随事件走），无可对齐点。
- **剩余缺口**：压缩触发预算（`trigger_tokens`）仍由宿主在构建期按默认模型窗口计算，per-call 模型的窗口差异不会重算（Java 由 effective model 推导）；`CompactionConfig` 也没有「专用压缩模型」字段（Java 的 dedicated model 优先于 effective model）。
