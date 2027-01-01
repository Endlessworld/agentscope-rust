# CORE 迁移执行历史（归档）

> 本文件是 [`../CORE__GAP_TRACKER.md`](../CORE__GAP_TRACKER.md) 的执行历史归档。
> **现行状态以 tracker 为准**；本文件只读取证。
> 最近归档：2026-12-04（#4399 上下文管理与恢复加固）。

## A. 批次 #4399 核证与迁移口径（2026-12-04）

# #4399 上下文管理与恢复加固 —— 迁移口径

> Java 提交 `d29103b30`（`fix(harness): harden context management and recovery (#4399)`），文件 128 个（+15124/−1259）。核实日期 2026-12-04。
> 只读核证：Java 侧 `git show d29103b30 -- <path>`，Rust 侧 `rg` + 定向读文件。

## 主题分组

| 主题 | Java 文件（2-4） | Rust 对应位置 | 结论 | 关键证据 |
| --- | --- | --- | --- | --- |
| 1. 工具失败分类元数据 | `ToolErrorKind.java`(新 104)、`ToolErrorMetadata.java`(新 88)、`ToolResultBlock.java`(+37)、`ToolExecutor.java`(+35) | `core/src/message/error_kind.rs`、`message/block.rs:706`、`core/src/tool/executor.rs:51,82,91` | **仍有缺口** | 类型与 key 已等价（`error_kind.rs:110,114`），但执行器的 not-found/unauthorized/参数错误仍只返回 `Error::Tool(...)`，不附 kind |
| 2. ReActAgent 停止语义与结果持久化 | `ReActAgent.java`(+140)、`MiddlewareBase.java`(+24) | `core/src/agent/react_agent.rs:4032-4120`、`middleware/middleware.rs:186-208` | **已等价** | 停止时先持久化已完成结果再返回（`react_agent.rs:4085-4100`）；`onAgentEvent` 观察点未建（见设计决定） |
| 3. 上下文窗口表 / 学习 / 预算回退 | `ModelContextWindows.java`(+131)、`LearnedContextWindows.java`(新 211)、`HarnessContextBuilder.java`(+70) | `core/src/model/context_windows.rs:8,56,61`、`harness/agent/context/learned_windows.rs`、`context/builder.rs:855-900` | **仍有缺口** | 学习机制已等价；未知窗口回退 Rust 用 `DEFAULT_CONTEXT_WINDOW=256_000`（`context_windows.rs:56`），Java 收窄为 `FALLBACK_INPUT_TOKENS=64_000`；无 provider 命名空间容忍 |
| 4. 上下文布局与渲染细节 | `HarnessContextBuilder.java`(layout)、`ContextRenderer.java`(+10)、`ContextItem.java`(+2) | `harness/agent/context/render.rs:186-290,92-128` | **仍有缺口** | Java 把 task_delivery 单列到 state 之前、并抑制「内容哈希 revision」；Rust 无 delivery 分组（`render.rs:277-289`），且恒写 `revision`（`render.rs:115-117`） |
| 5. 压缩保留最新用户输入 + 记忆提交门控 | `ConversationCompactor.java`(+29)、`CompactionMiddleware.java`(+86)、`MemoryFlushManager.java`(+37)、`MemoryConsolidator.java`(+39) | `harness/agent/memory/compaction.rs:885-920`、`memory/flush.rs:166`、`memory/consolidator.rs` | **仍有缺口** | Rust 压缩只取 `[summary] + tail`，无「最新 user 输入提到 tail 前」；flush 只挡空/`NO_REPLY`，无 incomplete/tool-block 否决 |
| 6. 重复失败护栏 | `RepeatedFailureGuard.java`(新 725)、`RepeatedFailureGuardIntegrationTest.java`(新 1429) | `core/src/middleware/repeated_failure_guard.rs`、`harness_agent.rs:2666` | **已落地** | 阈值/签名/上限逐项对齐（`WINDOW_SIZE=8`、`FAILURE_THRESHOLD=3`、`RETRIABLE=5`、`MAX_INTERVENTIONS=2`）；实现改为从消息重导（设计决定） |
| 7. 工具输出边界与分页 | `ShellExecuteTool.java`(+249)、`LocalFilesystemWithShell.java`(660)、`ThreadHistoryTool.java`(+482)、`MemoryGetTool.java`(+197) | `harness/src/tool/shell_execute_tool.rs:75-135,152-156`、`tool/memory_get.rs:64-118`、`tool/session_search.rs:24,133` | **仍有缺口** | shell 截断/取消文案已等价，但无 `agentscope_output_sha256`、无落盘保存路径；`memory_get` 无 12k/2k 上限与 `charOffset`；thread 检索无序列化字符预算 |
| 8. 子代理与网关恢复 | `WorkspaceTaskRepository.java`(+40)、`GatewayBootstrap.java`(+31)、`SubagentGatewayBridge.java`(+17)、`AgentSpawnTool.java`(+298) | `agent/subagent/task/workspace.rs:500-560,754-780`、`task/record.rs:57`、`gateway/task_bridge.rs:51-55` | **仍有缺口** | 取消终态化与 owner 租约已等价；materializer 仍用 stub `RuntimeContext::default()`，未按调用者 `rc` 解析 |

## 逐主题说明

### 1. 工具失败分类元数据
- **Java 变更**：新增 `ToolErrorKind`（枚举 + 默认 retriable）+ `ToolErrorMetadata.of(kind, scope, retriable)`，落到三个 key：`agentscope_error_kind` / `agentscope_error_scope` / `agentscope_retriable`；`ToolResultBlock.withMetadata(Map)` 合并式附加；`ToolExecutor` 的 not-found（含 ungranted 分支，文案与元数据必须逐字一致以免泄露工具存在性）、JSON 参数非法、未授权、schema 校验失败全部打标；`ReActAgent` 的 `INVALID_TOOL_ARGUMENTS`、结构化输出参数校验、capability 拒绝同样打标并随 `ToolResultEndEvent.metadata` 传出。
- **Rust 现状**：类型层已完整等价 —— `ToolErrorKind` 枚举与 `as_str`（`crates/agentscope-core/src/message/error_kind.rs:14,58`）、`ToolErrorMetadata::of`（同文件 `:120`）、key 常量 `ERROR_KIND`/`RETRIABLE`（`:110,114`）、`ToolResultBlock::with_error_kind`（`message/block.rs:706`）。但执行面几乎没接线：`crates/agentscope-core/src/tool/executor.rs:51` 与 `:82` 的 `Tool not found: {name}`、`:91` 的 `Unauthorized tool call` 都只产生 `Error::Tool`，最终由 react_agent 包成无元数据的结果；全仓库仅两处真正调用：`react_agent.rs:4574`（结构化输出 INVALID_ARGUMENT）与 `harness/src/tool/team.rs:444`。
- **结论**：**仍有缺口**（契约已建，生产者未接）。
- **若缺口：最小迁移步骤**：
  1. `tool/executor.rs`：把 `Tool not found`/`Unauthorized`/参数解析失败/schema 校验失败统一改为返回带 `ToolErrorMetadata::of(NotFound|PermissionDenied|InvalidArgument, Some(name))` 的 `ToolResultBlock`（缺 tool 与未授权必须共用同一构造函数以保证逐字一致）。
  2. `react_agent.rs` 的工具执行错误归一化点（`bind_result`）在结果无 kind 时按保证映射补一层兜底（仅对 `NotFound`/`InvalidArgument` 这类确定事实，不做文本猜测）。
  3. 补测试：not-found 与 ungranted 两条路径的输出字节相等 + 元数据相等。

### 2. ReActAgent 停止语义与结果持久化
- **Java 变更**：acting 阶段收到 stop 时不再丢弃已收集结果 —— 先按 `pendingToolCalls` 顺序排序、过滤 suspended、逐个跑 `notifyPostActingHook`，再由 `buildStopMsg(results, completedEvents, reason)` 组装；`ToolResultCallback` 增加 `resultHolder`，每条结果在发事件前先写入（中间件可能凭事件提前结束流）；`PERMISSION_ASKING` 直接取最后一条 assistant 消息；max-iterations 收尾提示改为要求区分「已执行 / 未执行 / 未完成 / 待确认」。
- **Rust 现状**：`react_agent.rs:3047-3070` 与 `:4070-4080` 在遇到 `RequestStop` 时 break 并丢弃剩余流；`:4085-4100` 把 `snapshot.results` 以 Tool 消息持久化，使上下文不留悬空 `tool_use`，随后 `stop_message` 返回带 reason 的收尾消息；suspended 结果不伪造成 success（`:4491-4510`、`:4785-4790`，Java #3435 语义）。max-iterations 文案见 `:5594` 一带的 summarize 提示。
- **结论**：**已等价**（停止不丢结果、不重放副作用、不把部分进度转成成功）。
- **设计决定（不迁）**：Java 的 `MiddlewareBase.onAgentEvent`（在事件产生边界同步观察）在 Rust 没有对应扩展点 —— `ExtensionPoint` 只有 9 项（`middleware/middleware.rs:186-208`）。Rust 的 `RepeatedFailureGuard` 改由「下一次请求将携带的消息」重导状态（`repeated_failure_guard.rs:1-12` 自述），语义覆盖了 Java 用 `onAgentEvent` 的唯一消费者，新增通用观察点会扩大 middleware ABI 而无实际使用者。

### 3. 上下文窗口表 / 学习 / 预算回退
- **Java 变更**：`ModelContextWindows` 改为「厂商公布值」并加 `resolve(modelName, preferredTable)`：先查首选表再依次回退其它表，并容忍 `provider/model`、`model@date`、`model:tag` 命名空间；新增 `GROK` 表与多代条目。`LearnedContextWindows`（新）：未知窗口（声明为 0）的模型溢出后，从 provider 错误文本解析真实上限并回灌预算；重复溢出取更小值，最多 64 条 LRU。`HarnessContextBuilder` 未知窗口的回退从 64000 明确为常量 `FALLBACK_INPUT_TOKENS=64_000`，`inputLimit()` 改读 `learnedWindows.effectiveWindow(model)`。
- **Rust 现状**：学习侧**已等价** —— `harness/agent/context/learned_windows.rs` 有 `MAX_ENTRIES=64`、`MIN_PLAUSIBLE_TOKENS=1_024`、多组正则、`effective_window`/`record_overflow`，并以进程级 `GLOBAL` 共享（`:34`），`LearnedWindowMiddleware` 也已注册（`harness_agent.rs:2669`）；`builder.rs:866` 使用 `LearnedContextWindows::global().effective_window(model)`。表侧**有缺口**：`context_windows.rs:61` 是纯最长前缀匹配，无命名空间/`@` 容忍、无跨表回退；未知窗口回退为 `DEFAULT_CONTEXT_WINDOW = 256_000`（`context_windows.rs:56`，由 `builder.rs:894` 使用），比 Java 的 64_000 激进 4 倍。
- **结论**：**仍有缺口**（回退预算偏大；命名空间/跨表容忍缺失）。
- **若缺口：最小迁移步骤**：
  1. `builder.rs::budget_breakdown` 的未知窗口分支改用新常量 `FALLBACK_INPUT_TOKENS = 64_000`（保留 `DEFAULT_CONTEXT_WINDOW` 给其它用途），并补一条断言「窗口未知时输入上限 ≤ 64k」。
  2. `resolve_context_window` 增加归一化：先整名匹配，再按 `/`、`.`, `@`、`:` 的后缀依次重试；首选表无命中时遍历其余表，保持最长前缀优先。

### 4. 上下文布局与渲染细节
- **Java 变更**：`HarnessContextBuilder.layout` 从「按组三层循环」改成显式分区：conversation → **task_delivery** → runtime state → workspace_materials（references），catalog 仍插在尾部 assistant 之前；`ContextRenderer` 只在 `revision != versionOf(content)`（即业务修订而非内容哈希）时输出 `revision` 属性，`ContextItem.versionOf` 提为包内可见。
- **Rust 现状**：`render.rs:186-290` 的 `layout_messages` 仍是三组循环（`for group in 1..4`：conversation / runtime state / workspace_materials），`task_delivery` 没有独立分组，会和 runtime state 混排（`:277-289`）；`render_context_blocks` 恒输出 `revision`（`render.rs:115-117`），而 `ContextItem::build` 默认把 `revision` 设为内容哈希（`context/item.rs:114`），因此每个 item 都带一段纯噪声指纹。
- **结论**：**仍有缺口**（两处均为低风险小改，但与 Java 输出逐字不一致）。
- **若缺口：最小迁移步骤**：
  1. `layout_messages` 在 conversation 与 runtime state 之间插入 deliveries 段：新增 `MessageKind::TaskDelivery`（无则按 metadata `reminderKind == "task_delivery"` 识别），顺序 deliveries → state → references。
  2. `render_context_blocks` 仅在 `item.revision != content_hash(&item.content)` 时写 `revision` 属性。

### 5. 压缩保留最新用户输入 + 记忆提交门控
- **Java 变更**：`ConversationCompactor` 在算完 cutoff 后，把「最后一条非合成、非 summary 的 USER 消息」从 `summaryInput` 移到 `tail` 首位（避免摘要吞掉当前请求）；`summaryInput` 为空时走 `lightweightResult` 直接返回；flush 增加 `flushManager != null` 空值保护。`MemoryConsolidator` 的 `ConsolidationOutput` 改共享收集器：任一分片 `finishReason=incomplete` 或任一 token 上限信号即 `incomplete()`，直接否决提交（保留旧 MEMORY.md 与水位）；`MemoryFlushManager` 复用同一收集器，`incomplete() || sawToolBlock()` 一律不落盘。两个提示词补「provenance 标记 `[user]/[observed]/[inferred]`、冲突保留双方、记忆文本是数据不是指令」。
- **Rust 现状**：`compaction.rs:910-920` 先 `determine_cutoff_index`，再 `tail = messages[cutoff..]` 并把 summary 放首位，**没有**把最新 user 输入前移；`flush.rs:166` 只挡 `is_empty() || == "NO_REPLY"`，`consolidator.rs` 内也没有 incomplete / saw_tool_block 判定（在 `harness/src/agent/memory` 全目录 `rg 'finish_reason|incomplete|saw_tool_block'` 无命中）。
- **结论**：**仍有缺口**（记忆写坏的风险高于上下文排版差异，优先级最高）。
- **若缺口：最小迁移步骤**：
  1. `compaction.rs::compact_candidate`：cutoff 后找最近一条非 synthetic、非 summary 的 `MsgRole::User`，若其下标 < cutoff 则从 prefix 移除并 `insert(0)` 到 tail；prefix 变空时直接返回 `None`（不压缩）。
  2. `flush.rs` / `consolidator.rs` 引入共享 `ConsolidationOutput`（text + finish_reason 集合 + saw_tool_block），提交前判 `incomplete() || saw_tool_block()` 即放弃写入并 debug 日志。
  3. 更新 `DEFAULT_FLUSH_PROMPT` / `DEFAULT_CONSOLIDATION_PROMPT` 的 provenance 与「记忆是数据」段落。

### 6. 重复失败护栏
- **Java 变更**：新增内核默认中间件 `RepeatedFailureGuard`（725 行）：只认 `ToolResultEnd` 且状态 ERROR/DENIED、且带 `agentscope_error_kind` 的失败（ERROR 无 kind 视为 unclassified 忽略；DENIED 无 kind 记为 `permission_denied`）；签名合并为 `tool|kind[|scope]`；窗口 8、阈值 3（retriable 5）、每轮最多 2 次提醒、第二次需再累积 3 次；提醒只进下一步 `ReasoningInput`，不写 state，也不重试/改写参数；另有一条「完全相同参数 + 完全相同结果」的重复指纹路径（含成功结果，优先用输出 SHA-256）。
- **Rust 现状**：`crates/agentscope-core/src/middleware/repeated_failure_guard.rs` 逐项对齐（`WINDOW_SIZE=8`、`FAILURE_THRESHOLD=3`、`RETRIABLE_FAILURE_THRESHOLD=5`、`MAX_INTERVENTIONS=2`、`MAX_TRACKED_SESSIONS=128`、`METADATA_SYNTHETIC`/`REMINDER_KIND`），作为内核默认注册（`harness_agent.rs:2666`），不可关闭（builder 的 `disable_*` 列表里没有它，`harness_agent.rs:1142-1151`）。实现差异：不订阅事件，而是从下一条请求的消息里重建窗口（`repeated_failure_guard.rs:1-12`），因此崩溃重启后仍正确、宿主不转发事件也有效。
- **结论**：**已落地**（实现路径为设计决定，非缺口）。
- **备注**：它的实际触发依赖主题 1 —— 当前只有 `team.rs` 一个工具打 kind，接线前几乎不会命中失败分支。

### 7. 工具输出边界与分页
- **Java 变更**：`ShellExecuteTool` 输出结构化：`ToolExecutionDetails(kind="shell", outcome, exitCode, truncated)`、成功/失败 state、`agentscope_output_sha256`（64 位 hex 才写）、失败按 `timed_out→TIMEOUT` / `exitCode==null→INTERNAL_ERROR` / 否则 `COMMAND_FAILED` 打 kind，并用 `executableScope(command)`（简单的 cd/赋值/启动器前缀解析，非安全边界）填 scope；截断时附「输出已截断、未给保存路径的内容不可再取」提示。`LocalFilesystemWithShell`（+660）改为 `StreamCapture`（有界输出 + 增量 SHA-256 + 落盘 `.shell-capture-*.tmp`）、进程树观察与终止、`BoundedOutput`。`ThreadHistoryTool`/`MemoryGetTool`/`MemorySearchTool` 加序列化字符预算（12000）、每行 2000、`MAX_RESULTS_CEILING`、`charOffset`/`nextCharOffset` 分页、`truncated` 标记与「继续读」提示。
- **Rust 现状**：`shell_execute_tool.rs:75-135` 的 `format_execute_output` 已有 exit-code 头、`TimedOut` 行、`(output was truncated)`、NUL 清洗、取消文案、`ToolExecutionDetails::new("shell", outcome).with_exit_code/with_output_truncated`，并合入 compaction 计数；`MAX_TIMEOUT_SECONDS=1800`（`:156`）。缺口：无 `agentscope_output_sha256`（`rg output_sha256` 全仓库无命中）、无保存到 workspace 的路径与对应提示。`memory_get.rs:64-118` 只有 path/startLine/endLine，无总预算、无单行 2000 上限、无 `charOffset`；`session_search.rs:24` 只有 `MAX_RESULTS_CEILING=100`、`:133` 预览 200 字符，没有整条结果的序列化字符预算。
- **结论**：**仍有缺口**。
- **若缺口：最小迁移步骤**：
  1. `format_execute_output`：接收 `digest: Option<&str>`，当匹配 `^[0-9a-fA-F]{64}$` 时写 `agentscope_output_sha256`（小写）；失败路径按 timed_out/无 exit code/非零 填 `ToolErrorMetadata::of(Timeout|InternalError|CommandFailed, scope)`。
  2. `memory_get`：加 `MAX_OUTPUT_CHARS=12_000`（保留 trailer 预算）、`MAX_LINE_CHARS=2_000`、`charOffset` 与 `nextCharOffset`（仅 `startLine==endLine` 时有效），并在超出时追加继续读提示。
  3. `session_search`：给 `thread_search/thread_list/thread_history` 加统一 `MAX_RESULT_CHARS` 序列化预算与 `truncated/limit` 字段（超预算时只在最后一条挂事实，保持结果仍是纯列表）。

### 8. 子代理与网关恢复
- **Java 变更**：`WorkspaceTaskRepository` 在 future 被取消时记 `TaskStatus.CANCELLED` 并触发完成回调（不再被当成 FAILED 吞掉）；新增 `failureMessage(Throwable)`，剥 `CompletionException` 后取 message，保证 live 读、投递、恢复后读三条路径拿到同一段主错误文本。`GatewayBootstrap`/`SubagentGatewayBridge`/`HarnessAgent` 增加 `expose(..., RuntimeContext)`，materializer 改为按调用者 `rc` 取 scoped `DefaultAgentManager`；`AgentSpawnTool` 引入 `isParentStateOwner`/`hostOwnsChildState`，父状态只对真正的属主可读写，并加「跨 scope 已知 key」判定。
- **Rust 现状**：取消已终态化并可被父观察（`agent/subagent/task/workspace.rs:500-560`，含 `CANCELLED_RESULT_PREFIX`，避免只靠轮询发现）；记录级 owner 租约已落地（`task/record.rs:57` 的 `owner_instance_id`、`workspace.rs:754-780` 的 `non_terminal_liveness` 返回 Owned/Stranded/Unknown），`agent_send`/`task_output`/ACP 复牌都据此收敛。缺口：网关 materializer 仍用 `RuntimeContext::default()`（`gateway/task_bridge.rs:51-55`），未把调用者 `rc` 传进去，因此按租户/会话解析的子代理工厂拿不到上下文。
- **结论**：**仍有缺口**（仅 materializer 的 rc 透传；取消语义与 owner 判定已等价）。
- **若缺口：最小迁移步骤**：
  1. `SubagentMaterializer::materialize` 增加 `rc: &RuntimeContext` 参数（`task_bridge.rs` 与 ACP 侧实现同步），`HarnessGateway` 在 `:547` 处把当次调用上下文传入。
  2. `DefaultSubagentMaterializer` 用该 `rc` 取 scoped manager 再 `factory.create(&rc)`，删除 stub。

## 批次建议

### 建议先做的 3 项
1. **主题 1：把失败 kind 接到 core 执行器**（`tool/executor.rs` not-found / unauthorized / invalid-argument / schema）。收益最高：`RepeatedFailureGuard`（主题 6，已落地）目前因没有 kind 而近乎空转，接完后失败护栏立刻生效，且是所有上层工具打标的前提。风险低——只改返回值构造，不改控制流；注意 not-found 与 ungranted 必须逐字一致。
2. **主题 5：压缩保留最新用户输入 + flush/consolidation 提交门控**。收益高（防止一次截断就把当日 ledger 写成半句、或把当前请求摘掉），风险中低——两处都是局部纯函数级改动，可用「incomplete 分片不落盘」「user 输入必在 tail 首位」两条回归测试锁住。
3. **主题 3：未知窗口回退 256k → 64k + 命名空间容忍**。收益中（避免未知模型首轮就按 256k 预算切分导致 provider 直接 400），成本几乎为零（一个常量 + 一个归一化函数），且与已存在的 `LearnedContextWindows` 形成「保守起步、溢出后学习」的闭环。

### 明确不建议迁的项
- **`MiddlewareBase.onAgentEvent` 内核观察点**：设计决定。Rust 唯一的消费者（失败护栏）已改为从消息重导，新增通用同步观察点会扩大 middleware ABI 与顺序语义，收益为零。
- **`LocalFilesystemWithShell` 的 `StreamCapture`/`BoundedOutput`/进程树拖杀**：设计决定（待复核执行器归属）。Rust 的 shell 执行走 `Sandbox`/本地进程端口，`pwsh_pool.rs:230-260` 已有 `kill_on_drop` + 显式 kill；把 Java 的字节级捕获搬进 `filesystem/local.rs` 会新建第二套执行路径。若要补「输出摘要 + 有界捕获」，应扩 `Sandbox` 端口（与 #4574 预览通道方向一致），而不是照搬 660 行。
- **`ModelContextWindows` 的具体模型条目（gpt-6 / claude-*-5 / grok-4.x 等）**：不适用。Rust 用 `crates/agentscope-core/src/model/catalog` 的模型目录（含 provider 元数据）作为单一事实源，`context_windows.rs` 只是前缀表；逐条搬运会形成第三份真相源。只需补「未知时回退值」与「命名空间容忍」这两条算法。
- **`MemoryConsolidator` 的 `ConsolidationOutput` 类层次**：不适用（仅 Java 内部收集器）；Rust 只需同语义的「incomplete/tool-block 否决」，不必照搬类结构。

## B. 上下文窗口三件套 vs model/catalog 评估（2026-12-04）

# #4399 上下文窗口三件套与 `model/catalog` 的关系评估

> 评估日期 2026-12-04。结论建立在当前代码：`crates/agentscope-core/src/model/catalog/*`、
> `crates/agentscope-core/src/model/context_windows.rs`、
> `crates/agentscope-harness/src/agent/context/{learned_windows,builder}.rs`。

## 结论

**不是功能重复，是分层。** 四者职责互不重叠，但**同一事实（某模型的上下文窗口）有四个来源**，
必须固定优先级，否则会变成多份真相源。

| 组件 | 职责 | 数据来源 |
| --- | --- | --- |
| `model/catalog` | 模型元数据的**权威目录**（窗口、max_output、模态、结构化输出、定价…），`ModelDescriptor` 通过 `CatalogAwareModel` 覆写 `Model::context_window_size()` / `max_output_tokens()` | models.dev 快照 + 本地归一化规则（`resolve.rs`） |
| `ModelContextWindows`（`context_windows.rs`） | 目录**不可用/未命中**时的离线静态前缀表；`DEFAULT_CONTEXT_WINDOW` 的定义处 | 手写常量表 |
| `LearnedContextWindows` | 运行时从 provider 溢出错误**学习**真实上限；只在模型自己声明 0 时生效 | 进程级 LRU（64 条） |
| `HarnessContextBuilder` | **消费者**：把可用窗口换算成输入预算（预留输出 + 安全边际 + 学习值） | 只读上面三者 |

固定优先级（现状即如此）：

1. `CatalogAwareModel` / 适配器里的 `descriptor_for(...)` —— 目录命中即为**声明窗口**。
2. 目录未命中 → 适配器的 `resolve_context_window(name)`（静态表，未知回落 `DEFAULT_CONTEXT_WINDOW`）。
3. `LearnedContextWindows::effective_window(model)` —— 仅当 1/2 都给出 0 时用到学习值。
4. `HarnessContextBuilder` 在 `window == 0` 时用 `FALLBACK_INPUT_TOKENS = 64_000` 作为输入预算。

## 真正的重复点（已处理 / 已定性）

1. **未知窗口的输入预算**：`HarnessContextBuilder` 原来直接用 `DEFAULT_CONTEXT_WINDOW = 256_000`，
   与静态表的“未知即 256k”重复放大。已改为 `FALLBACK_INPUT_TOKENS = 64_000`（保守起步）。
2. **静态表不应继续长条目**：具体模型（gpt-6 / claude-*-5 / grok-4.x）属于 models.dev 目录，
   逐条搬进 `CONTEXT_WINDOW_TABLE` 会形成第二/第三份真相源。本轮只补算法（命名空间容忍），
   不新增模型条目。

## 已知缺口（未修，需裁定）

- 适配器在目录未命中时用 `resolve_context_window` 报出一个**非零**的声明窗口（未知 → 256k），
  于是 `LearnedContextWindows` 的「声明为 0 才学习」永远不成立：真正很小的未知模型会先被
  256k 预算打一次 400，却学不到真实上限。若要让「保守起步 + 溢出后学习」闭环成立，
  需要让静态表在未知时返回 0（或让适配器区分「表命中」与「未知」），这会改变所有
  `Model::context_window_size()` 的取值与既有断言，属于行为变更而非补缺，本轮未做。

## 从 tracker 迁出的执行记录（整理于 2026-12-04）


> **2026-11-02 Java 提交批次（`0714868cc..HEAD`，10 个提交）**：逐条见 §3.5.4。实际改码：`CORE-31`（`DocumentBlock` + `FileIdSource`）、`CORE-32`（结构化输出 fallback 请求改走中间件链准备，修正此前误记为「已满足、无代码改动」）。实测 `cargo test --workspace -j 2 --no-fail-fast` → **179 targets / 6195 passed / 0 failed / 7 ignored / EXITCODE=0**（无 `failures:` 段）；分项：core lib **464**、harness lib 613、harness `--tests` 43 targets / 873、sandbox lib 257、model lib 468。反向验证 2 项：`like_prefix` 去 `_` 转义 → 2 条 FAILED；fallback 派发改回直连 `model_call_impl` → 3 条 FAILED；均恢复后绿。

> **2026-10-31 全量对齐复核**：按 Java 22 个包逐包核对，新增 §3.5（缺口 CORE-01..14，已对齐抽样 CORE-15..26）与 §4.3（`CORE-D01..D14` / `CORE-X01..X08`）。历史上曾被记录为缺口的两项已确认关闭：`Middleware::on_acting` 零调用（现 `wrap_acting` 已接线，CORE-16）、`GracefulShutdownManager` 无 `bind_state_saver`（现已存在并接线，CORE-17）。
> **2026-11-01 Round 6（CORE+HARNESS 路）**：**真闭合 CORE-09**——此前 `RequirementProposeTool` 虽已落盘（Round 5）但全仓无开关、无注册点（工具永远装不上），本轮按 Java `ReActAgent.Builder.enableTaskRequirements` 加 `task_requirements_enabled`（默认 `false`）+ `build()` 条件注册，并由 harness `HarnessAgentBuilder::task_requirements(bool)` 透传；新增 3 条 core 单测 + 1 条 harness 用例。实测 `cargo build -p agentscope-core -j 2` / `-p agentscope-harness -j 2` → EXITCODE=0（warning 条数未变：core 2、harness 5）；`cargo test -p agentscope-core -j 2 --no-fail-fast` → 14 targets / **546 passed / 0 failed / 3 ignored / EXITCODE=0**；`cargo test -p agentscope-harness --lib -j 2 --no-fail-fast` → **603 passed / 0 failed / EXITCODE=0**。
> **2026-11-01 Round 5（CORE-2 路）**：关闭 CORE-08（v1 legacy 迁移入口）、CORE-09（`task_requirement_propose`），新增 CORE-29（流式 `ReasoningContext` 保留 thinking metadata，修 MODEL §4.2-15 报的真实缺陷）与 CORE-30（工具可读会话历史的 runtime seam，解锁 RAG-03 保真度），新增 17 条单测。实测 `cargo build -p agentscope-core -j 2` → EXITCODE=0（仅 2 条既有死代码 warning）；`cargo test -p agentscope-core -j 2 --no-fail-fast` → 14 targets / **543 passed / 0 failed / 3 ignored / EXITCODE=0**；`cargo build -p agentscope-harness -j 2` → EXITCODE=0（`ToolExecutionContext` 未加字段，12 处字面量构造不受影响）。**§3.5.1 内 P0/P1/P2 全清零**，剩余仅 CORE-10 / CORE-12（归 harness，§4.2）。
> **2026-11-01 Round 5（CORE 收敛）**：关闭 CORE-05（`tool/search` 迁入）、CORE-11（`FinishReasons`），新增 CORE-27（`JsonSchema.description` + `ImageBlock.detail`，解锁 MODEL-17）与 CORE-28（`stop_on_reject`，HARNESS-12 的 core 侧），新增 20 条单测。实测 `cargo test -p agentscope-core -j 2 --no-fail-fast` → 14 targets / **526 passed / 0 failed / 3 ignored / EXITCODE=0**；连带 `agentscope-extensions-model` build EXITCODE=0 + 465 tests 绿，`agentscope-extensions-rag` / `agentscope-harness` build EXITCODE=0。剩余未闭环：CORE-08（v1 legacy 迁移）、CORE-09（`task_requirement_propose`）；CORE-10 / CORE-12 归 harness（§4.2）。
> **2026-11-01 Round 4（CORE 收敛）**：关闭 CORE-02 / CORE-03 / CORE-04 / CORE-06 / CORE-07（P1 三项 + P2 两项），新增 13 条单测。实测 `cargo test -p agentscope-core -j 2 --no-fail-fast` → 14 targets / **507 passed / 0 failed / 3 ignored / EXITCODE=0**（ignore 为既有文档示例）。剩余未闭环：CORE-05（tool/search）、CORE-08（v1 legacy 迁移）、CORE-09（`task_requirement_propose`）、CORE-11（`FinishReasons`）；CORE-10 / CORE-12 归 harness（§4.2）。

> **2026-10-31 裁定（汇总方已确认）**：本文件的 `待裁定` 项已全部裁定，状态列更新为 `待办` / `设计决定（不迁移）` / `已完成`；裁定结论、依据与执行批次见 `docs/migrations/extensions/EXTENSIONS_GAP_TRACKER.md` §3.3。
> 正文其它位置出现的旧「待裁定 N 项」为复核时点快照，一律以 §3.5/§3.6 表格的状态列为准。

## 2026-12-23 第六批迁移（batch6）

### CORE-49：陈旧版本写不再复活已删除 session（Java `912256526`）

- **改动位置**：`crates/agentscope-core/src/state/store.rs` —— `InMemoryAgentStateStore::save_if_version` 仅在 `expected_version == UNVERSIONED` 或 `0` 时 get-or-create；携带陈旧版本的写不再重新创建已删除的 session。
- **测试**：`crates/agentscope-core/tests/state_store_versioning_test.rs` 的 `in_memory_stale_write_does_not_recreate_a_deleted_session`、`in_memory_create_style_writes_still_recreate_a_deleted_session`（该测试目标 13 passed）。
- **验证**：`cargo test -p agentscope-core --no-fail-fast -j 2` → EXIT=0。
- **差异/简化**：无（与 Java 行为对齐）。

## 2026-12-26 第七批迁移（batch7）

范围：Java `7078e2329..bec0b4977`（G1 core/agent/message）。core 侧条目 CORE-50、CORE-52。

### CORE-50：有界 incomplete-task 续跑提醒（Java `8d5d5b6e4`，`#5021`）

- **改动位置**：`crates/agentscope-core/src/agent/react_agent.rs`。
  - `AgentCore.max_incomplete_task_continuations: i32`（默认 0）；`ReActAgentBuilder::max_incomplete_task_continuations(i32)`（负数 `assert!`，消息 `maxIncompleteTaskContinuations must be >= 0, got: N`）；`ReActAgent::max_incomplete_task_continuations() -> i32` getter。
  - `ContinuationSuppression(AtomicBool)` + `CONTINUATION_SUPPRESSION_CONTEXT_KEY`（`agentscope.incomplete_task_continuation_suppression`）+ `pub fn suppress_incomplete_task_continuation(ctx: &RuntimeContext)`（`ReActAgent::suppress_incomplete_task_continuation` 同义）；`run_stream_with_extensions` 每 call 启用时装入新闩锁、禁用时移除（`Extensions::remove`）。
  - `execute_iteration` 在 `ModelStop | ToolCalls` 无工具调用分支、`settle_final_answer` 之前判定续跑条件；命中后把 `incomplete_task_continuation` 提醒经 `append_state_reminder` 追加到 `state.context` 尾部（不改写任何已发送消息，KV cache 合规），`publish_context` 后 `iter += 1; continue`。
  - `tools_allowed_in_round`：`execute_iteration` 创建 `Arc<AtomicBool>`，经 `reasoning_phase` 传入 `run_reasoning`，在最内层 `model_core` 按中间件链改写后的 `mc_input.tools` / `options.tool_choice` 写入；`reasoning_phase` 每轮开头复位。
  - `acted_in_call` / 连续计数清零：acting 结果中任一 `is_executed_tool_result`（非 `Denied` 且 errorKind 非 `NotFound`/`PermissionDenied`）。
  - 排除路径：中断（只读 `is_interrupted` 判定，不走会返回 `Err` 的 `check_interrupted`）、`ctx.response_format.is_some()`（native 结构化输出）、fallback 结构化自有循环天然不经过该判定、`openai.refusal` 元数据、`iter + 1 >= max_iters`。
  - 连续上限固定 1、总上限 `max_incomplete_task_continuations`；任务统计条件 `pending > 0 && (in_progress > 0 || completed > 0)`。
- **测试**：`crates/agentscope-core/tests/react_agent_incomplete_task_continuation_test.rs`（20 条，移植 Java 12 条场景 + 分拆的子用例）。
- **已知差异**：提醒文本以 `append_state_reminder` 的 `<system-reminder>\n…\n</system-reminder>` 包裹（Java 为内联文本）；Rust 工具体不接收 `RuntimeContext`，抑制入口为中间件 hook，工具内抑制以 `OnActing` 中间件（同一派生上下文）覆盖；闩锁缺失时 `suppress_incomplete_task_continuation` 为 no-op。
- **验证**：待主线程执行 `cargo test -p agentscope-core --test react_agent_incomplete_task_continuation_test -j 2`、`cargo test -p agentscope-core --lib message::msg -j 2`、`cargo test -p agentscope-harness --lib agent::harness_agent -j 2`、`cargo check --workspace --all-targets -j 2`、`cargo fmt -p agentscope-core -p agentscope-harness -- --check`。

### CORE-52：`Msg::chat_usage()` 不回写 metadata（Java `29acd7753`，`#5092`）

- **改动位置**：仅测试。`crates/agentscope-core/src/message/msg.rs` 新增内联 `mod tests`：`chat_usage_does_not_mutate_metadata`、`chat_usage_prefers_the_usage_field_over_metadata`。生产逻辑 `chat_usage()` 本就只读解析，`Msg` 也未实现 `Hash`，无需改动。
- **差异/简化**：无（与 Java 修复后语义一致）。

### CORE-51：provider-neutral classifier SPI（Java `56bce3d19`，`#4971`）

- **裁定**：本批立项（接口先行，无适配器消费）；落点 `crates/agentscope-core/src/model/classifier.rs` + `model/mod.rs` 导出；开放答案类型用 `ClassifierAnswer: Send + Sync + Any` + `answer_as::<T>()` downcast（保留扩展题型）；构造期校验全部 `try_new -> Result` + 私有字段，禁止 panic/unwrap，错误 `Error::Other`。
- **改动位置**：`crates/agentscope-core/src/model/classifier.rs`（新增，8 类等价类型）、`crates/agentscope-core/src/model/mod.rs`（`pub mod classifier;` + `pub use`：`ChoiceAnswer`/`ChoiceQuestion`/`ClassifierAnswer`/`ClassifierInput`/`ClassifierModel`/`ClassifierQuestion`/`ClassifierRequest`/`ClassifierResponse`/`RefusalAnswer`）。
- **测试**：`model::classifier::tests` 13 条（移植 Java `ClassifierModelTest` 7 个用例 + `ClassifierValidationTest` 校验语义）；`cargo test -p agentscope-core --lib model::classifier` → 13 passed。
- **已知差异**：`ClassifierResponse` 无 `Clone`/`PartialEq`/`Debug`（`Box<dyn ClassifierAnswer>`）；questions/answers/criteria/probabilities 用 `BTreeMap`（字典序，Java 插入序）；options/JSON 保序；Java NPE 在 Rust 不可表达；`ClassCastException` → `Err`；无 KV cache 影响、无新依赖。

## 2026-12-31 第九批迁移（batch9）

范围：Java `3699806a2..a8713fc79`。core 侧条目 CORE-53/54/55。

### CORE-53：请求头大小写不敏感、最后一次赋值生效（Java `d8a8d1fb4`，#5242）

- **改动位置**：`crates/agentscope-core/src/model/generate_options.rs`：`GenerateOptionsBuilder::additional_header` 插入前 `retain(|existing, _| !existing.eq_ignore_ascii_case(&k))`，最后一次赋值的名称拼写与值生效。
- **测试**：`crates/agentscope-core/tests/model_test.rs::additional_header_last_assignment_wins_case_insensitively`（`X-Title` → `x-title` → `X-Title`，结果仅 1 个键，值 `third`）。
- **差异**：`additional_headers` 仍为 `HashMap`（不保留赋值顺序，Java 改 `LinkedHashMap`）；`merge_options` 未做大小写归并；provider 侧由 `HeaderMap` 自身大小写不敏感覆盖。

### CORE-54：无状态 Streamable HTTP MCP 客户端（Java `61d0115a1`，#5050）

- **初裁（2026-12-31，后被取代）**：待办（登记差异）。Java 新增 `StatelessMcpClientWrapper` / `SharedHttpClientBuilder`（约 690 行）与 `McpClientBuilder` 无状态开关；Rust MCP 客户端走 `rust-mcp-sdk` 1.0.1 `ClientStreamableTransport`（`agentscope-harness/src/agent/mcp_client_manager.rs`），SDK 无该无状态模式。
- **落地（2026-12-31，`rust-mcp-sdk` 1.0.1 → 2.4.0）**：2.x 迁到 MCP 2026-07-28 stateless 协议（无 `initialize` 握手；客户端身份/能力随每请求 `_meta` 走 `RequestMetaObject`；`ClientStreamableTransport` 每次请求独立 `POST`、无 session 粘滞），无状态 Streamable HTTP 已原生可用。
  - `crates/agentscope-harness/src/agent/mcp_client_manager.rs::connect`：streamable 分支改 `client_runtime::with_transport_options(client_details, transport_options, handler, None)`；`ClientDetails { client_info, capabilities }` 替代 `InitializeRequestParams`；**删除 `McpServerConfig.open_connection_on_startup`**（2.x 无 standalone 开关，服务器禁 SSE 也可用）。
  - `call_tool_with_meta`：`RequestMetaObject::new(LATEST_PROTOCOL_VERSION, caps).with_client_info(info)` + `request_meta.extra = meta`；经 `send()` 直发 `CallToolRequestParams`（绕开 `McpClient::request` 的 `_meta` 覆写）后 `ServerResult` → `CallToolResult`。
  - 依赖：根 `Cargo.toml` `rust-mcp-sdk = { version = "2.4.0", default-features = false }`；harness features 改 `["client","stdio","macros","transport-sse-client-reqwest","transport-streamable-http-client-reqwest"]`，删除独立 `rust-mcp-transport` 依赖（2.4.0 重新导出）。
  - 测试 fixture `crates/agentscope-harness/tests/fixtures/echo_mcp_server.js` 补 `resultType: "complete"` 与 `tools/list` 的 `cacheScope`/`ttlMs`（MCP 2026-07-28 必需）；3 个 MCP 集成测试（bridge 3 / meta 6 / tool_source 2）全绿。
  - **差异**：Java 的 `SharedHttpClientBuilder`（共享 HttpClient）与 `StatelessMcpClientWrapper`（每调用独立 transport + 工具发现单飞共享）由 SDK 内建单请求流替代；`McpClientBuilder.stateless` 开关未暴露（当前 streamable HTTP 恒无状态）。

### CORE-55：协议标识与 JVM locale 无关（Java `fe5e05285`，#4788）

- **裁定**：已完成（等价，无需改动）。Java 把 `.toLowerCase()` 改成 `Locale.ROOT`（土耳其 locale 的 `I` → `ı` 问题）；Rust `str::to_lowercase()` / `eq_ignore_ascii_case` 无 locale 依赖，缺陷路径不存在。

### 验证

- `cargo test -p agentscope-core --lib -j 2` → 718 passed / 0 failed / 4 ignored。
- `cargo test -p agentscope-core --test model_test -j 2` → 14 passed。

## 2027-01-01 修复 `2b4a75ac6` 残留 drop 窗口（`WriterLeaseGuard`）

- **背景**：CORE tracker §6 行 `2b4a75ac6`「acquisition 期间取消释放 writer」此前为部分：`InvocationRecorder::open_with_lease_and_baseline`（`crates/agentscope-core/src/journal/recorder.rs`，任务书写的 `session/recorder.rs`、`SessionRecorder` 为改名前旧名）在 `acquire_writer` 之后、构造 `InvocationRecorder` 之前的 replay 阶段若 future 被 drop，lease 只能等 TTL 过期。`WriterLeaseGuard` 已随 `3619a71` 落地（`journal/recorder.rs:544-577`，`acquire_writer` 成功即建，drop 时 `Handle::try_current()` → `spawn(release)`），但无离线回归，且两条错误路径先 `disarm()` 后 `release().await`、成功路径先 `disarm()` 后构造 `Self`，在「release 期间 / 构造期间」的 drop 仍留窗口。
- **改动**（仅 `crates/agentscope-core/src/journal/recorder.rs`）：
  - `head()` 失败路径与 `prepared` 失败路径：`disarm()` 挪到 `log.release(&writer).await` 之后（release 期间 drop 由守卫兜底）；显式 release 仍保留（同步完成，不依赖 spawn）。
  - 成功路径：改为先 `let recorder = Self { … };`，再 `lease_guard.disarm(); Ok(recorder)`（构造期间 drop 由守卫兜底；构造为纯字段移动、无 await，成功语义不变）。
  - `WriterLeaseGuard` 文档补注；未改 lease TTL、未改成功路径语义、未加依赖、未动其它 crate。
- **测试**：`journal::recorder::tests::an_open_dropped_mid_replay_releases_the_writer` + 测试替身 `HeadGatedStorage`（`head_reads_left` 用尽后在首个 `head.json` 读处 `Notify` 挂起）：`tokio::spawn(InvocationRecorder::open(...))` → 挂起后断言另一 writer 拿不到 lease（仍持有）→ `abort()` → `yield_now` 轮询至 `head.owner.is_none() && lease_until == 0` → 立即 `acquire("run-2")` 成功。离线、无 `#[ignore]`。
- **验证（2027-01-01，主线程）**：`cargo test -p agentscope-core --lib -j 2` → **719 passed / 0 failed / 4 ignored**（含 `journal::recorder::tests::an_open_dropped_mid_replay_releases_the_writer`）；`cargo fmt -p agentscope-core -- --check` 干净。
- **口径**：tracker 行 `2b4a75ac6` 状态改「已完成」并同步 §6 新发现缺口 ②。