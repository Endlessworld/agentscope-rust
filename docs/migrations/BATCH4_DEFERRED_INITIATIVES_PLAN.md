# 第四批暂缓迁移事项立项方案（sandbox RETAIN / durable 四项 / ON_FINAL_ANSWER / A2UI）

> 来源：第四批增量分析（`.agentscope/workspace/java-migration/batch4/`，基线 `8dc8a3186..30b371b1e`）中判定为「需立项/裁定」的四项。
> 范围：
> - **A** sandbox RETAIN 四连：`2bfbf705d`、`0f5161099`、`9c6317443`、`b95a6a72c`
> - **B** durable 四项：`b82f50dd3`、`47f2aa860`、`d03f19c08`、`4602392ab`
> - **C** ON_FINAL_ANSWER：`bc3b33127`
> - **D** A2UI：`30b371b1e`
>
> 约束：根 `AGENTS.md`（KV cache 不可破坏）；batch3 裁定（durable wire 与 Java 互操作，Rust 只可用 `x.<namespace>.<name>` 扩展位）；`docs/README.md` 文档约定。
> 状态：**已全部落地并收口**（2026-12-15，未提交）——§1.1 裁定落定；§6 三波 + B4 全部完成；落地记录见 `.agentscope/workspace/java-migration/batch4/00-overview.md`「五之四」–「五之七」与各模块 tracker（A-S1=HARNESS-52、A-S2–S4=HARNESS-53/SANDBOX-30；B1–B5=DURABLE-15/16/17/18/19；C1–C4=CORE-48；D1–D4=A2UI-01..04）。

## 0. 总览

| 立项 | Java 提交 | 优先级 | 人日 | 建议 PR 数 | 前置/依赖 |
|---|---|---|---|---|---|
| A sandbox RETAIN 四连 | 4 个 | P1/P2 | 10–14 | 4（契约 → Remote/E2B → Docker/K8s/AgentRun → spec 接线） | 裁定 R1；S1 先落，其余可并行 |
| B durable 增量 | 4 个 | P1/P2 | 20–30（拆 5 个子项 B1–B5） | 5+ | 裁定 R2；B3 依赖 batch3 的 #4572/#4573 路线 |
| C ON_FINAL_ANSWER | 1 个 | P2（新能力） | 10–14 | 4 | 裁定 R3 |
| D A2UI 新扩展 | 1 个 | P2（新扩展） | 12–16（MVP 6–8） | 4 | 裁定 R4；新增 crate |

**跨项共同硬约束**（每个 PR 验收都要过）：

1. **KV cache**：演进状态只能尾部追加（`append_state_reminder` / 尾部 synthetic）；不得改写已发送消息、`messages[0]`/system prompt（C/D 方案已据此改造 Java 设计）。
2. **durable wire**：新增字段全部 `#[serde(default)]`，与 Java `schema.json` 逐字段对齐；只允许 `x.<namespace>.<name>` 扩展位；新事件类型必须同步 `crates/agentscope-core/src/journal/views.rs` 的 transcript/projection 两视图（避免 stateDigest 失配）。
3. **不引入新依赖**（A2UI 复用 workspace 已有 `jsonschema` 0.30 / `schemars` 1）。
4. 每项在模块 `*__GAP_TRACKER.md` 建编号，落地后补 `batch4/00-overview.md` 落地记录。

## 1. 待裁定点（附建议答案，可直接批准）

| 编号 | 问题 | 建议 | 理由 |
|---|---|---|---|
| R1 | sandbox 保留策略接口形态 | 新增 `SandboxReleasePolicy { Delete, Retain }`，默认 `Delete`；`reuse_on_release(bool)` 保留为兼容别名 | 枚举可读可扩展；旧 builder/调用方不改即兼容 |
| R2 | durable 新增 wire 字段 | 逐字对齐 Java `schema.json`（batch3 已定互操作），全部可选 + `serde(default)` | 不同步无法跨语言恢复/查询 |
| R3 | ON_FINAL_ANSWER 参与判定（Rust 无反射覆写检测，默认 `active_points()` 返回全部点） | `Middleware::active_points()` 的**默认集合排除 `OnFinalAnswer`**（`ExtensionPoint::ALL` 仍列全 10 点）；需显式声明才参与闸门 | 与 Java「覆写了方法才算闸门」等价；未声明者不触发认证交付模式 |
| R4 | A2UI 的 `onReasoning` 历史改写 | **不照搬**：工具结果从第一轮起就是短 prose，完整 envelope 放 `ToolResultBlock.metadata`（不进模型可见文本）；`on_system_prompt` 仅追加构造期静态常量 | 照搬 Java 的 `summarizeRenderedSurfaces` 改写历史会直接违反 AGENTS.md 最高约束 |
| R5 | durable `ThreadState` 查询命名冲突（`SessionBackend::thread_state` 已被 `ThreadStateView` 占用） | 新方法 `application_state(key, name)`（默认实现），旧方法不动 | 避免破坏既有 trait 方法 |
| R6 | `NativeToolRecovery` 的 `ModelCheck` | 只做回调式 `EvidenceLookup`（宿主 `verify(dispatch, hint)`） | durable adapter 不持有 `Arc<dyn Model>` |
| R7 | durable `answerableInteractions` / `claimForExecution(features)` / `stageExecutionCancellation` / `cancellationStaged` / `readyAt` eventDriven | 本批跳过，随 batch3 #4572（Job 面）/#4573（事件推送）一起设计 | Rust 无 interactions / event-driven 模型，不做无对象克隆 |
| R8 | Spring MVC/WebFlux starters 与 SAA 适配器 | 跳过 | Rust 无 Spring；durable HTTP 已有 axum 路由 |
| R9 | durable `expandToolResults` 放哪 | 放 `extensions-model/src/common` | core 无 formatter 基类；各 provider converter 调用即可 |

### 1.1 裁定结果（2026-12-15，汇总方「全部按建议」批准）

R1–R9 均按上表「建议」列执行：**R1=a**（`SandboxReleasePolicy` 枚举 + `reuse_on_release(bool)` 兼容别名）、**R2=a**（durable 新 wire 字段逐字对齐 Java `schema.json`，全部可选 + `serde(default)`）、**R3=a**（默认 `active_points()` 排除 `OnFinalAnswer`，显式声明才参与闸门）、**R4=b**（A2UI 不照搬 Java 的 `onReasoning` 历史改写；短 prose 工具结果 + envelope 放 metadata；`on_system_prompt` 仅追加静态常量）、**R5=a**（新方法 `application_state(key, name)`）、**R6=b**（`NativeToolRecovery` 只做回调式 `EvidenceLookup`）、**R7=b**（跳过 interactions/features/eventDriven，随 #4572/#4573）、**R8=跳过**（Spring MVC/WebFlux/SAA）、**R9=`extensions-model/src/common`**。

同步裁定的其它模块项：**SANDBOX-12=a**（`WorkspaceSpec` 增 `bind_mounts: Vec<String>`，K8s 复用 `tar_exclude_args_for_bind_mounts`）、**PROTO-X13=a**（agui resume 去裁剪、仅靠入口去重）、**HARNESS-43=b**（设计决定不迁移）、**HARNESS-44=a**（排期修复）、**CORE-14=a**（补 `async fn` + 在 harness 接线，`state_injected`/`timeout_managed` 记差异）、**MEM 跨模块=a**（保持现状，记设计决定）、**DURABLE-07/08/09/13/14=b**（设计决定（不迁移）/暂缓）。

## 2. 方案 A：sandbox RETAIN 四连（10–14 人日）

### 2.1 目标（Java 语义）
- `SandboxReleasePolicy { DELETE, RETAIN }`：`RETAIN` = 跨调用保留实例（release 只 stop 不销毁，resume 时复用）。
- `SandboxClient`：`supportsRetention()`（默认 false）、`resume(state, options)`（默认委托旧 `resume(state)`）；「未分配」有专用错误（`SandboxNotAllocatedException`）。
- `SandboxManager`：`RETAIN` 下 load/resume 失败**直接上抛**（不再 fall through 重建覆盖存活实例）；仅 `SandboxNotAllocated` 例外允许 fresh create；校验 `Retain && !supportsRetention()` 与 `Retain && 无稳定 isolation key`。
- 失败清理：`Sandbox#cleanupAfterStartFailure()` 默认 **no-op**；`discard` 对**所有 policy** 在 release 前调用，只销毁「本次 start 新建且 owned」的资源；清理失败不替换原 start 错误。
- 后端：Docker/K8s/E2B/AgentRun `supportsRetention=true`；`delete` 改为「直接 shutdown（不落最终快照）+ 成功后失效 state，失败上抛保留 id」；`ensure_handle`/`start` 只在明确 404/not-found 重建；E2B `onRetained` 做快照 prune；AgentRun 持久化 `data_plane_base_url`/`nas_config`/`oss_mount_configs`/规范化 `workspace_spec.root` 并从 state 回填 options、`coversMountDir` 归一化比较。
- spec 层（`fs_spec.rs::build_context`）透传 retention 策略。

### 2.2 Rust 现状与缺口（证据）
- 契约缺位：`harness/src/agent/sandbox/mod.rs:76-115` `Sandbox` 只有 `start/stop/shutdown/close/exec/persist_workspace/hydrate_workspace`；`:118-152` `SandboxClient` 无 `supports_retention`/`resume_with_options`/未分配错误。
- 只有布尔：`sandbox/context.rs:38` `reuse_on_release`；`manager.rs:63-72` `reusable`。
- **真实缺陷面**：`manager.rs:254-290` load/resume 失败一律 `warn!` 后 fall through 到 fresh create（不区分 reusable/Retain）→ 保留中的远端实例被新实例覆盖；无 `scope_key` 校验。
- 失败清理缺失：`sandbox_lifecycle.rs:88-124` acquire 失败仅 `warn!` 置 None；无 `discard`/`cleanup_after_start_failure`。
- 远端后端：`extensions-sandbox/src/remote.rs:600-645` `ensure_handle` connect 失败**任何错误**都 recreate；`:980-983` `delete` no-op；`fs_spec.rs:262-270` `build_context` 未透传 `reuse_on_release`。
- 无 projection narrowing（Java #4647 的漏字段 bug 在 Rust 无对象；仅留教训 + 防回归测试）。

### 2.3 目标设计（Rust）
```rust
// harness/src/agent/sandbox/mod.rs
pub enum SandboxReleasePolicy { Delete, Retain }        // Default = Delete
// Sandbox trait（全部默认实现，源兼容）
async fn on_retained(&mut self) -> Result<()> { Ok(()) }
async fn cleanup_after_start_failure(&mut self) -> Result<()> { Ok(()) } // 默认 no-op（勿默认 shutdown）
fn is_start_failed(&self) -> bool { false }             // 9d2a1f6c7：start 失败标记
// SandboxClient trait（默认实现）
fn supports_retention(&self) -> bool { false }
async fn resume_with_options(&self, state: &SandboxState, options: Option<&SandboxClientOptions>) -> Result<Box<dyn Sandbox>> { self.resume(state).await }
```
- `SandboxContext`：新增 `release_policy` 字段 + builder；`reuse_on_release(bool)` 改为 `Delete/Retain` 的兼容别名；`reuse_on_release()` 返回派生值。
- `SandboxManager`：`acquire` 进入恢复前做 `Retain` 校验（`supports_retention`、`scope_key` 非空）；`Retain` 下 load/resume 失败直接 `Err`（保留 lease 释放路径）；仅 typed not-allocated 允许 create；resume 走 `resume_with_options`；`release` 在 `Retain` 下 `stop()` 成功后调 `on_retained()`；新增 `discard` 调 `cleanup_after_start_failure()`。
- `sandbox_lifecycle.rs`：统一顺序「失败 → `discard`（失败仅 warn，不覆盖原错）→ `Retain` 则 `persist_state` → 释放 lease」；`Delete` 也清理本次新建分配。
- 后端：
  - `RemoteBackend` 增 `supports_retention() -> false`、`is_not_found(&err) -> bool`、`on_retained(handle)` 默认 Ok；`RemoteSandbox` 记录 `created_during_start: Option<String>`，`ensure_handle` 仅 not-found 重建。**分层**：manager 层在 `Delete` 策略下仍容忍 load/resume 失败降级为重建，`start` 内部仅 404 重建（避免 `Delete` 瞬态错误直接失败回归）。
  - `docker.rs`：`supports_retention -> true`；`on_retained` no-op；start 失败仅清理本次新建容器（与 `9d2a1f6c7` 的 `start_failed` 早退互补）；`SandboxClient::delete(&dyn Sandbox)` 签名不变。
  - `e2b.rs`：`supports_retention -> true`；`on_retained` 复用 `prune_known_snapshots`。
  - `kubernetes.rs`：resume 应用当次 options；delete 走 shutdown；失败保留资源 id。
  - `agentrun.rs`：state extra 持久化坐标（`data_plane_base_url`/`nas_config`/`oss_mount_configs`/`workspace_spec.root`）+ resume 回填 + `covers_mount_dir`（归一化、拒绝 `.`/`..`、`/` 根、段边界）。
- spec 接线：`extensions-sandbox/src/fs_spec.rs::build_context` 与 `harness/src/filesystem/spec.rs` 透传策略；文档/发布说明注明。

### 2.4 分阶段 PR 与验收
| 阶段 | 内容 | 人日 | 验收测试（新增，离线） |
|---|---|---|---|
| A-S1 | 契约 + 策略枚举 + context/builder + manager 校验/传播 + release/discard + lifecycle 顺序 | 3–4 | `retain_rejects_a_client_without_retention_support`、`retain_requires_a_scope_key`、`retain_propagates_a_resume_failure_instead_of_recreating`、`release_calls_on_retained_after_stop_under_retain`、`failed_start_cleans_up_new_allocation_for_every_policy`、`cleanup_failure_does_not_replace_the_start_error`、`narrowed_context_keeps_the_release_policy` |
| A-S2 | `RemoteSandbox` not-found-only 重建 + `created_during_start` + `on_retained`/失败清理 + E2B | 3–4 | `connect_transport_failure_does_not_recreate`、`connect_404_recreates_and_marks_created_during_start`、`cleanup_after_start_failure_kills_only_the_new_instance`、`on_retained_prunes_snapshots_after_a_retained_stop`、`retain_keeps_failed_start_allocation_out_of_state` |
| A-S3 | Docker / K8s / AgentRun 后端 retention（AgentRun 坐标持久化 + `covers_mount_dir`） | 3–4 | docker retained-start 失败不删旧容器；`state_extra_round_trips_data_plane_and_mounts`、`resume_applies_persisted_coordinates`、`covers_mount_dir_rejects_dot_segments_and_non_boundary_prefix`、`reuse_sandbox_after_resume_keeps_the_same_id` |
| A-S4 | `fs_spec`/spec 接线 + 文档 + 发布说明 + 既有回归复核 | 1–2 | 既有 `released_sandbox_reports_a_closed_connection`、recreate 系列、`SANDBOX-*` 全绿 |

回归关注：`manager.rs` 现有 `Delete` 策略下「connect 失败重建」用例不能回归（分层实现）；分布式锁 key 语义（`sandbox/user/<agent>/<uid>`）不得变；`RemoteSandboxStateData.extra` 新增 key 读取失败按缺省（旧 state 兼容）。

### 2.5 风险与 DoD
- 风险：`release` 的持久化/lease 顺序（先 persist 失效标记再释放 guard）；`ensure_handle` 改 404-only 后 `Delete` 瞬态错误会失败（manager 层保留降级）；`extra` 扁平 String map 存嵌套 JSON 需容错。
- DoD：A-S1..S4 合入；`cargo test -p agentscope-harness --lib sandbox`、`-p agentscope-extensions-sandbox --lib` 全绿；`SandboxContext` 复制路径有策略保留测试；tracker 新增编号并记录。

## 3. 方案 B：durable 四项（20–30 人日，建议拆 5 个独立子项）

### 3.1 拆分总表
| 子项 | 来源提交 | 范围 | 人日 | 依赖 |
|---|---|---|---|---|
| **B1** | `b82f50dd3`（可落部分）+ `d03f19c08`（durable 小项） | 平行工具结果展开（DashScope/Ollama/OpenAI 多 `ToolResultBlock` 只取第一条）＋ MCP routed tool 权限（`readOnlyHint` → allow/ask，hint 变化 INCOMPATIBLE）＋ `RecordStore::has_scheduled_work` ＋ `checkpointHistory`/`CheckpointCandidate`/`CheckpointMetadata::matches` ＋ handle 守门（`previous.handle().is_none()` 才重建）＋ wire：`Restoration.policy` / applied result `lease` | 6–8 | 无 |
| **B2** | `47f2aa860`（可落部分） | `DurableUsage` 聚合（total/models/tools，一个 callId 只计一次）+ `getUsage` + `TurnTaskGraph`（由 `DelegationLink` 派生）+ wire 补齐（`parentCallId`、`collecting`、`eventPage.scannedSequence/highWatermarkSequence`、`snapshot`） | 4–5 | 无（R2 wire 对齐） |
| **B3** | `47f2aa860`（重头） | `ThreadState`（应用状态：`threadState`/`stateWrite` wire、CAS revision）+ `toolPhase`/`phaseChanges` wire + `ToolPhaseRunner` 等价（`DurableTool` 状态机） | 8–12 | B2；R5 命名 |
| **B4** | `d03f19c08`（core+adapter） | `tool/dispatch` 记 `returnDirect` + `ToolResultBlock::completed_state()` + `ThreadRecovery::reconcile_one` / `returns_directly` + `NativeToolRecovery`（`Replay{SAFE,NEVER}` + 回调式 `EvidenceLookup`，R6） | 5–8 | B1（`tool/dispatch` 字段） |
| **B5** | `4602392ab`（可落部分） | `Toolkit::route_externally(name)` + `is_external` 合并判定 + `HandsToolResolver` + `McpExecutor` binding descriptor 核对（可选 `Poller` 抽象随 #4573） | 3–4 | 无 |
| ❌ | 其余 | `answerableInteractions` / `claimForExecution(features)` / `stageExecutionCancellation` / `readyAt` eventDriven / ModelWorker hint 队列 / legacy requestDigest / Spring MVC·WebFlux·SAA 适配器 / `SandboxOperation` | 0 | 随 #4572/#4573 或判不迁（R7/R8） |

### 3.2 各子项落点与实施步骤（摘要）
**B1（6–8 人日）**
1. `extensions-model/src/common/` 新增 `expand_tool_results(messages) -> Cow<[Msg]>`：仅对 `MsgRole::Tool` 且含多条 `ToolResultBlock` 的消息逐条复制拆分（每条一个 tool_call_id；cache 边界只在最后一条）；在 `dashscope/converter.rs::simple_message`/`tool_role_multimodal_message`、`ollama/converter.rs`、`openai/mod.rs`（兼容路径）接入；测试 `two_tool_results_in_one_message_become_two_tool_messages`（先红后绿）。
2. `durable-mcp/src/mapping.rs` 增 `read_only_hint(descriptor) -> bool`；`McpExecutor::new` 按 catalog descriptor 打标；core/适配器工具注册处把 `readOnlyHint` 映射到 `Tool::is_read_only`；权限判定（`permission/mod.rs:433-464`）对 MCP 非 readOnly → `ask`；hint 变化 → INCOMPATIBLE；测试 `a_read_only_mcp_tool_is_allowed_without_asking`、`a_write_mcp_tool_asks_on_every_call`、`a_changed_hint_is_incompatible`。
3. `durable/src/store.rs` trait 增默认 `fn has_scheduled_work(&self, _queue: &str) -> Result<Option<bool>> { Ok(None) }`；sqlite/file/memory 实现；各 1 条测试。
4. `types/commit.rs` 增 `CheckpointEligibility` + `CheckpointCandidate{metadata, settled, eligibility}`；`session_backend.rs` 增默认 `checkpoint_history`（默认 `INCOMPATIBLE`）+ `TxnBackend` 实现；`CheckpointMetadata::matches()` 复用 `verify` 前半段；测试 2 条（settled 双态、binding 不等）。
5. `types/commit.rs::Restoration` 增 `#[serde(default)] policy: Option<RecoveryPolicy>`，applied result 增可选 `lease`（对齐 Java schema）；adapter 恢复重建路径加 `previous.handle().is_none()` 守门；各 1 条测试。

**B2（4–5 人日）**
- `types/run.rs` 新增 `UsageTotals{calls, requests, retries, tokens, complete}` + `DurableUsage{total, models, tools}`（camelCase，schema 对齐）；`backend/query.rs` 新增 `usage(store, session, thread_id, turn_id, run_id, include_tools)`（基于 `ModelCallData.requests[].usage` + `usage_complete` 派生）；`SessionBackend` 加默认 `usage` + `TxnBackend` 实现；`durable-http/src/server.rs` 加 `GET .../usage`（`tid/turn/run/includeTools`）。
- `TurnTaskGraph` 视图（复用 `DelegationParent`/`DelegationLink`）+ 路由 `task-graph`。
- wire 字段：`ToolCall.parent_call_id: Option<String>`（≤256 校验）、`ModelRequestView`/`ModelCallView.collecting: bool`（`serde(default)`）、`EventPage.scanned_sequence`/`high_watermark_sequence: Option<String>`。
- 测试：`usage_aggregates_by_provider_and_model`、`a_request_without_usage_makes_complete_false`、`collecting` 只计一次。

**B3（8–12 人日）**
- `types/commit.rs` 新增 `ToolPhase{execution_id, binding, phase, checkpoint, waiting, result}`、`ThreadStateStored{version, revision, value}`、`StateWrite{name, version, expected_revision, value}`、`PhaseChanges{tools, state}`；`Commit` 加 `phase_changes: Option<PhaseChanges>`（`serde(default, skip_serializing_if)` 保旧记录可读）。
- `backend/mod.rs` 提交处理：校验 binding/version/expected_revision（不符 → incompatible/conflict），写 `turn.tools[..].phase` 与 `thread.state[name]`（CAS 后 revision+1）；`session_backend.rs` 新增 `application_state(key, name)`（R5；默认 unavailable）。
- `durable-adapter-agentscope/src/tool_phase.rs`：`ToolPhaseRunner` 等价（`DurableTool` 四态 `Continue/Await/Call/Complete`；`Await` 仅 `x.` 前缀 signal key；在 Turn lease 上推进并产 `Commit.phase_changes`）。
- 测试：复刻 Java `SessionBackendContract` 的 state CAS/revision 用例 3–4 条；phase 完成后才写 result。

**B4（5–8 人日）**
- `core/src/tool/executor.rs` 的 `tool/dispatch` payload 加 `returnDirect`（覆盖拦截器前后两条 dispatch 路径 + react_agent direct-dispatch）；`message/` 加 `ToolResultBlock::completed_state()`（suspended→Suspended；显式非 Running→该 state；output 文本以 `[ERROR]` 开头→Error；否则 Success）。
- `core/src/journal/recovery.rs` 加 `reconcile_one(log, outcome, reason)`（只允许提供的 outcome 是不确定集合的子集）与 `returns_directly(log, as_of_seq, turn_id, state)`（末尾全成功 ToolResult 且全部 dispatch `returnDirect=true` → 设 `return_direct_turn`）；测试 3 场景（全 direct 成功/混合/有 ERROR）。
- `durable-adapter-agentscope/src/native_recovery.rs`：`Replay{SAFE, NEVER}` 冻结进 `tool/dispatch`；NEVER 经宿主回调 `verify(dispatch, hint) -> Option<Evidence>` 出 terminal 结果；`tool_facts.rs::from_batch` 识别新字段；spy executor 断言 SAFE 之外不复跑。
- 注意：`tool/dispatch` payload 加字段必须同步 `journal/views.rs` 投影；确认 `event.rs` 无 `deny_unknown_fields`。

**B5（3–4 人日）**
- `core/src/tool/toolkit.rs` 增 `route_externally(&self, name: &str) -> Result<()>`（未知工具 Err）与名称集合（`copy`/刷新保留）；`is_external_tool` 改为 `tool.is_external() || set.contains(name)`；`executor.rs:66` 同步；测试 3 条（按名路由 true、unknown 报错、复制保留；schema-only 行为不变）。
- `durable-worker` 增 `HandsToolResolver`：启动时冻结 `BTreeMap<ToolBinding, Executor>`；未知工具 → `incompatible("Unknown Hands tool: ...")`；`verify` binding 摘要；测试 2 条。
- `durable-mcp/src/catalog.rs` 核对/冻结 tools/list descriptor 并在 executor 校验。

### 3.3 durable wire 变更清单（对齐 Java `schema.json`，全部可选 + `#[serde(default)]`）
`Restoration.policy`、applied result `lease`、`ToolCall.parentCallId`、`ModelRequestView`/`ModelCallView.collecting`、`EventPage.scannedSequence`/`highWatermarkSequence`、`snapshot`、`ToolPhase`、`PhaseChanges{tools,state}`、`Commit.phaseChanges`、`ThreadStateStored`、`StateWrite`。每项落地时同步 `docs/schema/` 样例与校验（如 `verify.ps1` 适用）；新事件类型同步 `core/src/journal/views.rs` 两视图。

### 3.4 风险与 DoD
- 风险：`Commit` 是 wire 核心类型，新增字段漏 `serde(default)` 会破坏旧 scope 反序列化；`SessionBackend::thread_state` 名冲突（R5）；`tool/dispatch` 加字段的投影一致性（digest 失配历史教训）；`expand_tool_results` 只改 provider wire 形态、不改 journal/checkpoint 的 canonical 历史（KV cache 合规）。
- DoD：B1–B5 分别合入；`cargo test -p agentscope-extensions-model --lib`、`-p agentscope-durable --lib`、`-p agentscope-durable-mcp --lib`、`-p agentscope-durable-http --lib`、`-p agentscope-durable-worker --lib`、`-p agentscope-core --lib` 全绿；`cargo check --workspace --all-targets -j 2` EXIT=0；`cargo fmt --check` 干净。

## 4. 方案 C：ON_FINAL_ANSWER（`bc3b33127`，10–14 人日）

### 4.1 目标语义（Java）
- 新扩展点 `ON_FINAL_ANSWER`：覆写 `onFinalAnswer` 的中间件成为「最终答案闸门」，在每个最终答案出口（正常结束 `FINAL_ANSWER`、maxIters 强制总结 `MAX_ITERATIONS`、returnDirect 短路 `RETURN_DIRECT`）按 `order` 依次征询，返回 `FinalAnswerDecision`（`accept()` / `accept(replacement)` / `retry(msgs)`）。
- 一旦有中间件参与该点，切换为**认证交付**：各轮正文/思考的实时文本不再直接进公共流，只投影闸门链认证后的内容（工具生命周期事件仍流式；returnDirect 批次内容暂扣）。
- 否决不短路：收集全部反馈合并后，把「原草稿 + 反馈」作为**请求级 synthetic 转录**（`AgentState.finalAnswerRetry`，JSON 键 `final_answer_retry`）追加到重试轮的每次模型请求上，**绝不写入 context/conversation**；最多 10 次重试，第 11 次 fail-closed 报错；闸门报错 fail-closed。
- 新事件 `final_answer.reviewing` / `final_answer.retry` / `final_answer.rejected`（最后一个仅会话录制审计，不上公共流）。
- 参与判定：Java 反射检查方法确实覆写；显式声明但未实现则剔除。

### 4.2 Rust 现状与缺口（证据）
- `core/src/middleware/middleware.rs:178-192` `ExtensionPoint` 仅 9 变体，无 `OnFinalAnswer`；`Middleware` trait 无 `on_final_answer`。
- `core/src/middleware/final_answer_filter.rs` 是 `OnReasoning` 上的流过滤（无否决/重试），名字近似但无关，需在文档区分。
- `core/src/agent/react_agent.rs:2024` `run_agent_loop` → `:2319` `execute_iteration`；最终出口 `:2384-2396`（`ModelStop` 且无工具调用；`ReasoningStopRequested|ActingStopRequested|MiddlewareStopRequested|MaxIterations` 直接 `return Ok(msg)`）；无闸门/认证交付/重试转录。
- `core/src/state/agent_state.rs` 无 `final_answer_retry`；`core/src/event/*` 无 `final_answer.*` 事件。
- 参与判定：Rust 默认 `active_points()` 返回 `ExtensionPoint::ALL`（无法反射覆写）→ 见 R3。

### 4.3 目标设计（Rust，KV cache 合规）
```rust
// middleware/middleware.rs
enum ExtensionPoint { ..., OnFinalAnswer }          // ALL 列全 10 点；默认 active_points() 显式排除 OnFinalAnswer（R3）
#[async_trait]
trait Middleware {
    async fn on_final_answer(&self, _ctx: &RuntimeContext, _input: FinalAnswerInput) -> Option<FinalAnswerDecision> { None }
}
// middleware/final_answer.rs（新）
enum FinalAnswerDecision { Accept, AcceptReplacement(Msg), Retry(Vec<Msg>) } // replacement 必须 Assistant；feedback 必须 User
struct FinalAnswerInput { candidate: Msg, retry_count: usize, cumulative_usage: ChatUsage, finish_reason: FinishReason }
enum FinishReason { FinalAnswer, MaxIterations, ReturnDirect }
```
- `middleware/final_answer_gate.rs`（对应 `FinalAnswerGateEngine`）：按 order 降序（同序保持注册序）征询参与者；合并反馈；`MAX_FINAL_ANSWER_RETRIES = 10`；错误/超限 fail-closed；产出 3 个事件（`final_answer.rejected` 只进会话审计）。
- `AgentState`：新增 `final_answer_retry: Option<Vec<Msg>>`（serde 键 `final_answer_retry`，`skip_serializing_if = Option::is_none`），新用户消息开始新 turn 时清空；纳入 `PartialEq`/摘要/持久化。
- `react_agent.rs`：三个最终出口统一过 `gate(...)`；否决时写 `final_answer_retry` 并回到 reasoning（不消耗 iter 预算，单独计 retry_count，随挂起/移交跨调用）；模型请求构建处把 `final_answer_retry` 作为**尾部 synthetic 追加**（`Msg::METADATA_SYNTHETIC`），**不写 context**；认证模式下暂扣 reasoning/acting 文本事件，裁定后补发；maxIters/returnDirect 出口重贴 `GenerateReason`；结构化输出替换后再过 JSON 校验。

### 4.4 分阶段 PR 与验收
| 阶段 | 内容 | 人日 | 验收测试 |
|---|---|---|---|
| C1 | `ExtensionPoint::OnFinalAnswer` + `Middleware::on_final_answer` 默认 `None` + 默认 `active_points()` 排除该点（R3）+ 值类型/校验 | 2 | 未声明参与的中间件不触发闸门；声明后进入；replacement/retry 角色校验 |
| C2 | 闸门引擎 + 重试循环 + `final_answer_retry` 持久 + 请求尾部 synthetic 投影 | 3–4 | accept/reject/替换/10 次熔断/闸门报错 fail-closed；多闸门顺序合并；**context 前缀逐字节不变**；挂起恢复后 retry 转录仍在 |
| C3 | 认证交付（事件暂扣/认证后补发）+ maxIters/returnDirect/结构化出口 + 3 个事件 | 3–4 | 认证前公共流无正文帧、认证后补发；三出口事件 `GenerateReason` 正确；`final_answer.rejected` 不进公共流 |
| C4 | journal/checkpoint digest 对齐 + ACP/durable 投影复核 + 文档 | 2 | stateDigest 回归；新字段 `serde` 往返 |

### 4.5 风险与 DoD
- 风险：主循环 + 事件流大改；新增持久字段与 journal digest 的「transcript/projection 两视图」一致性；与 ACP 事件投影、durable 驱动交互；`final_answer_retry` 清理时机（新用户消息）。
- 依赖：无外部 crate；与 `FinalAnswerFilterMiddleware` 在文档中明确区分。
- DoD：C1–C4 合入；`cargo test -p agentscope-core --lib agent`、`--lib middleware` 及 ACP 相关集成测试全绿；`cargo check --workspace --all-targets -j 2` EXIT=0。

## 5. 方案 D：A2UI 新扩展（`30b371b1e`，12–16 人日；MVP 6–8）

### 5.1 目标（Java 语义）
- 新增 `agentscope-extensions-a2ui`（Java 85 文件/15.9k 行）：A2UI v1.0 协议（官方 Basic Catalog 18 组件 + common_types + agent_to_renderer/renderer_to_agent schema）做成纯中间件扩展：
  - `A2uiMiddleware`（`MiddlewareBase` + 工具安装）：向主 agent 暴露 `a2ui_render(description, context, force)` 与 `ask_user_question`（默认 plain，可 a2ui 表单模式）；`onSystemPrompt` 追加静态约束。
  - `A2uiRenderManager`/`A2uiRenderer`：组件 DSL 隔离进一次性子 `ReActAgent`（`a2ui_present` 内部工具，可选 `renderModel`），在 `renderMaxIters=6`/`renderTimeout=90s` 内自纠生成组件树。
  - `A2uiCatalog`（Basic Catalog 分层 + 白名单 + `catalogId` 标记）、`A2uiTreeNormalizer`、`A2uiEnvelopeValidator`（逐组件 JSON Schema 校验 + 图可达性/悬空引用/孤立节点/`maxComponents` + data-model 绑定）。
  - `A2uiSurfaceRegistry`（`AgentStateStore` 持久化 surfaceId）、`A2uiRunState`（同轮幂等，`force` 覆盖）、`returnDirect` envelope；`ClarificationMiddleware`；`A2uiConfig`。
  - 资源：`a2ui/v1_0/{agent_to_renderer.json, common_types.json, catalogs/basic/catalog.json, renderer_to_agent.json}`（约 2000 行 JSON）。

### 5.2 Rust 现状与落点
- **零落点**（`rg -i a2ui crates` 无命中）。
- 接线面：`core::middleware::Middleware`（`on_reasoning`/`on_system_prompt`/`on_agent_state_ready`/`on_agent`）；Rust 无 `install_tools` seam → 提供 `A2uiExtension::install(&mut Toolkit)`（宿主构建时注册，先例：ACP `AskUserTool`）；`AgentStateStore` 存 surface registry；`jsonschema 0.30`/`schemars 1` 已在 workspace；`ReActAgent` 构建必须提供 model（`StubModel` 可测）；`RuntimeContext.metadata` 共享 run state。
- 新增 crate `crates/agentscope-extensions-a2ui/`（根 `Cargo.toml` `[workspace] members` 加 1 行；不改 `[workspace.dependencies]` 版本）。

### 5.3 与 Java 的必要偏离（KV cache 最高约束，不得照搬）
1. **`on_reasoning` 不改写历史**：Java 把历史中成功 `a2ui_render` 的完整 envelope 在「喂给模型的副本」替换成 prose —— 第一轮发完整、第二轮替换成摘要，变化点之后全部 token 失效，违反 `AGENTS.md`。Rust 改为：**从第一轮起** `a2ui_render` 的工具结果文本就是固定短 prose（如 `Rendered surface <id> with N components: ...`），完整 envelope 放 `ToolResultBlock.metadata`（随消息落盘供 UI/事件流消费，不进模型可见文本）；`returnDirect` 的 assistant 文本同理（文本=摘要，envelope 放 metadata）。
2. **`on_system_prompt` 只能追加构造期静态常量**（`SYSTEM_PROMPT_APPEND` + 构造期固定的 `preferenceBlock`），不得随轮次变化。
3. 工具安装走宿主 `Toolkit`（同名已存在则跳过并 warn / 同类型替换），不改 core trait。

### 5.4 分阶段 PR 与验收
| 阶段 | 内容 | 人日 | 验收测试 |
|---|---|---|---|
| D1 | crate 骨架 + 资源打包（`include_str!`）+ `A2uiConfig` + `envelope`（envelope/normalizer/validator）+ `catalog` | 3–4 | conformance/interop 子集：examples 往返、非法组件/悬空引用/孤立节点/超 `maxComponents`/非法绑定被拒、嵌套/JSON 字符串树归一化、`catalogId` 标记 |
| D2 | `A2uiSurfaceRegistry` + `A2uiRunState` + `A2uiRenderTool` + `AskUserQuestionTool`（plain）+ 中间件挂载 + `install(&mut Toolkit)` | 3–4 | surface 经 `AgentStateStore` 往返；同轮幂等/`force` 覆盖；`ask_user_question` plain 输出；`on_system_prompt` 两次调用逐字节相同；middleware 不改写 messages |
| D3 | `A2uiRenderManager`/`A2uiRenderer`（一次性子 `ReActAgent`、`renderMaxIters`/`renderTimeout`/可选 `renderModel`）+ 自定义 catalog（http/local/白名单） | 3–4 | fake model：成功 / 首轮非法后自纠 / 超迭代 / 超时；`renderModel` 解析 |
| D4 | `ClarificationMiddleware` + tree render/catalog 工具 + KV cache 回归 + 文档 | 3–4 | KV cache 断言（历史字节不变、metadata 携带 envelope）；完整测试子集 |

MVP（6–8 人日）= D1 + D2（+ 最小 D3 用 fake renderer 兜底）；完整 = D1–D4。

### 5.5 风险与 DoD
- 风险：资源 JSON 体量大需完整搬运并注明来源/许可证；`jsonschema 0.30` 编译 18 组件 schema 的启动耗时（懒加载/`OnceLock` 缓存）；render 子代理是 throwaway `ReActAgent`（构建成本/模型解析）；A2UI 规范 v1.0 外部版本对齐；不改 ACP wire（Java 同样只在扩展内）。
- DoD：D1–D4（或 MVP 范围）合入；`cargo test -p agentscope-extensions-a2ui --lib` 全绿；`cargo check --workspace --all-targets -j 2` EXIT=0；文档 `docs/rust/a2ui/A2UI.md` 记录与 Java 的偏离；tracker 登记。

## 6. 排期与并行建议

| 波次 | 内容 | 说明 |
|---|---|---|
| 第 1 波（可立即启动，独立无前置） | **B5**（route_externally + HandsToolResolver）、**B1**（平行工具结果 + MCP 权限 + checkpoint 小项）、**B2**（usage + taskGraph + wire）、**D1**（A2UI 骨架/校验）、**A-S1**（R1 批准后） | 分别落 core/durable/worker、extensions-model/durable*、新 crate、harness sandbox；不同 crate 可并行 |
| 第 2 波 | **A-S2/S3/S4**（Remote/E2B → Docker/K8s/AgentRun → spec）、**C1/C2**（ON_FINAL_ANSWER 扩展点 + 闸门）、**D2/D3**、**B4**（NativeToolRecovery；依赖 B1 的 `tool/dispatch` 字段） | RETAIN 后端在 A-S1 契约合入后并行；C 走 core 主线独占串行 |
| 第 3 波 | **C3/C4**（认证交付 + 三出口 + digest）、**D4**、**B3**（ThreadState/toolPhase，若裁定随 #4572/#4573 则合并设计） | C 与 B3 都触及 digest/wire，需串行并跑全量回归 |

优先级建议：**A（RETAIN 契约缺陷面）与 B1/B4（durable P1）优先**；C/D 为能力增强，可在并行通道推进（D 的 D1/D2 尤其独立）。所有 PR 均需过 §0 的跨项硬约束与 §7 验收口径。

## 7. 统一验收口径

- `cargo check --workspace --all-targets -j 2` → EXIT=0（仅既有 warning）。
- 定向测试按各方案 §2.4 / §3.2 / §4.4 / §5.4；`cargo test --workspace -j 2 --no-fail-fast` 输出无 `^failures:` 段（长跑写日志文件再查）。
- `cargo fmt --check`（改动 crate）。
- durable wire：新增字段全部 `#[serde(default)]` 且与 Java `schema.json` 逐字段核对（`docs/schema/` 样例 + 校验脚本适用时同步）；新事件类型同步 `journal/views.rs` 两视图。
- KV cache 回归：C/D 必须含「已发送消息前缀逐字节不变」断言；A/B 不得把持久事实写成会话消息。
- 文档：每个模块 `*__GAP_TRACKER.md` 新编号 + `batch4/00-overview.md` 落地记录 + 本方案（如裁定变化则回写 §1）。
