# DURABLE 模块迁移 — 跨会话进度跟踪文件（Gap Tracker）

> **用途**：本文件是 `crates/agentscope-durable*`（durable 运行时 / 适配器 / worker / 存储）对齐 Java `agentscope-durable` 的**单一事实来源**。
> **Java 源码**：`D:\IdeaProjects\agentscope-java\agentscope-durable\`
> **Rust 目标**：`crates/agentscope-durable/`、`agentscope-durable-adapter-agentscope/`、`agentscope-durable-worker/`、`agentscope-durable-sqlite/`、`agentscope-durable-jdbc/`、`agentscope-durable-rocketmq/` 等
> **执行历史**：[`history/DURABLE__MIGRATION_HISTORY.md`](history/DURABLE__MIGRATION_HISTORY.md)（只读）

## 0. 如何阅读本文件

- **执行状态**：`待办` / `进行中` / `已完成` / `设计决定（不迁移）` / `待裁定`。
- **优先级**：P0=核心链路 / P1=重要 / P2=增强。
- 本文件只写**现行状态**；核证原文、回执、裁定依据全部进 history，不在此复制正文。
- **证据门槛**：Rust 写 `文件:行`，或 2–3 个同义词 `rg` 零命中交叉验证；「未见调用」不等于「未实现」。

## 1. 模块概览

| 项 | 内容 |
| --- | --- |
| 对齐基线 | Java `agentscope-durable` @ `28c8a6a5c`（#4468）及之后的 `#4443` / `#4522` 批次 |
| 当前状态 | 可恢复执行 / 单写者运行时 / 排队模型事实 / session fork 已对齐；用户控制面与工具输出分页已落地（2026-12-04）；P2/P3 待裁定。**2026-12-04 第二轮复核（未跑 cargo）**：`crates/agentscope-durable` 静态计数 **52 个 `.rs` / 20345 行 / 201 个测试属性**（含 `tests/`）；按 Java `D:\IdeaProjects\agentscope-java\agentscope-durable` 目录结构校对——`durable-runtime` / `durable-worker` / `durable-adapters/durable-adapter-harness-agentscope` 均有对应（`agentscope-durable` / `agentscope-durable-worker` / `agentscope-durable-adapter-agentscope`）；**无对应**：`durable-adapters/durable-adapter-agui`（新增 DURABLE-13）、`durable-adapters/durable-adapter-claude`（DURABLE-10，已判不适用）、`protocol/`（新增 DURABLE-14） |

### 1.1 durable 扩展子 crate 状态（2026-12-04 第二轮复核补录）

> 这 4 个 crate 对齐 Java `agentscope-extensions/agentscope-extensions-durable-{http,mcp,objects,sandbox}`，此前核证正文只在 `DURABLE_GAP_CLOSURE_PLAN.md`，未进本 tracker 的现行状态表；本表补入索引，不复制核证正文。规模为静态计数（`rg -c`，未跑 cargo）。

| crate | Java 对应模块 | Rust 规模（静态计数） | 职责 | 状态与证据（详见 `DURABLE_GAP_CLOSURE_PLAN.md`） |
|---|---|---|---|---|
| `agentscope-durable-http` | `agentscope-extensions-durable-http`（22 个 `.java`） | 7 `.rs` / 4087 物理行 / 31 测试属性 | 版本化 wire 传输映射，把 durable 内部 Backend/Executor 原语搬上 HTTP（client + axum server + SSE），不依赖 `agentscope-extensions-*` | **已完成**（M7，2026-11-21）：`HttpSessionBackend` 全量 43 个 `SessionBackend` 方法 + `server::DurableService::router()` 41 路由（`server` feature，默认关）+ SSE `Last-Event-ID`；实测 `cargo test -p agentscope-durable-http` 15 lib、`--features server` 15 lib + 9 集成 + 1 doc 全过（§M7） |
| `agentscope-durable-mcp` | `agentscope-extensions-durable-mcp`（6 个 `.java`） | 12 `.rs` / 2475 物理行 / 43 测试属性 | MCP 服务器作为 durable `Executor` 端口：手写 JSON-RPC 2.0 / MCP（无 SDK、无 HTTP client），`tools/call` → `ExecutionResult` | **已完成**（M9，2026-11-21）：`transport.rs` / `catalog.rs`（未广告工具硬错）/ `mapping.rs` + `pool.rs`（`McpConnectionPool` + `McpExecutor::with_pool`），核证见 §M9 |
| `agentscope-durable-objects` | `agentscope-extensions-durable-objects`（3 个 `.java`） | 8 `.rs` / 1022 物理行 / 11 测试属性 | 内容寻址的大 payload 外置存储（`$blob` 引用 = digest + bytes + kind），`ObjectTransport` seam | **已完成**（M9，2026-11-21）：`transport.rs`（`ObjectTransport`）+ `s3.rs`（`S3ObjectStore`，feature `s3`，If-None-Match 语义），核证见 §M9 |
| `agentscope-durable-sandbox` | `agentscope-extensions-durable-sandbox`（6 个 `.java`） | 8 `.rs` / 2002 物理行 / 27 测试属性 | 沙箱进程执行作为 durable `Executor` 端口（`spawn`/`poll`/`kill` → `ExecutionResult`），含 SandboxBindings 生命周期屏障 | **已完成**（M6，2026-11-21）：`bindings.rs`（`BindingRecord`/`BindingStore`/`FileBindings`）+ keepalive + `Attached→Releasing→Gone` 屏障；测试 `bindings_test` 5 + `sandbox_executor_test` 1 全过，核证见 §M6 |

> 另两个 durable 扩展子 crate（`agentscope-durable-jdbc` / `agentscope-durable-rocketmq`）已在 §1 / §3 登记，不属本节补录范围。本节只补状态索引，不新增缺口编号。

## 3. 缺口清单

### 3.1 已完成（2026-12-04，提交 `a8d5110`）

| 编号 | 缺口项 | Java 参考 | 状态 | 交接信息 |
| --- | --- | --- | --- | --- |
| DURABLE-01 | 用户控制面三操作（`editQueuedInput` / `convertQueuedToSteer` / `cancelActiveTurns`） | `DurableThread.java:119/136`、`SessionBackend.cancelActiveTurns` | 已完成 | `ControlKind::{EditQueued, SteerQueued}` + `backend/turn.rs` 分支（`require_unstarted`、`expectedRevision` 视为输入版本）；`runtime.rs` 三个 facade + `session.rs` 薄封装；聚合结果按 `<session>:<requestId>` 缓存保证重放幂等。测试 `tests/queued_input_test.rs` 4 passed |
| DURABLE-02 | 工具输出分页 | `SessionBackend.toolOutput` | 已完成 | `SessionBackend::tool_output(thread, turn_id, execution_id, offset, len) -> OutputPage`（默认 `UNAVAILABLE`）；`backend/tools.rs` 按 execution 记录按字节分片；schema 补 `toolOutputView`/`backend_toolOutput*`/`user_toolOutput*`；`OutputPage.gap` 恒写出。测试 `tests/tool_output.rs` 全绿 |

### 3.2 已对齐（无需改动，仅登记）

| 编号 | 项 | 证据 |
| --- | --- | --- |
| DURABLE-03 | 未知工具结果不可自动重试 + 显式核对 | `execution_store.rs:1-13`、`types/execution.rs:313` |
| DURABLE-04 | 单写者运行时（租约 + epoch fencing） | `types/turn.rs`、`runtime.rs` tick 先 claim、`backend_thread_journal.rs` |
| DURABLE-05 | 排队模型调用 + 同事务模型事实 | `adapter-agentscope/src/model_facts.rs`、`durable-worker/src/queued_executor.rs` |
| DURABLE-06 | session 级 fork（新会话身份、沿用源 binding、重试幂等、journal 复制） | `runtime.rs fork_session/fork_thread_into`、ACP `session.rs fork_into` |

### 3.3 待裁定 / 不适用

| 编号 | 项 | 状态 | 裁定依据（详见 history） |
| --- | --- | --- | --- |
| DURABLE-07 | 工具钩子决策 journal（`ToolHookJournal`） | 待裁定（建议不适用） | Rust 无 `AgentScopeToolHooks`（policies/normalizers）扩展点，先做事实层会得到无生产者代码；`rg "normaliz|tool_policy|hook|ToolPlan"` 在 durable/adapter/core-agent 只命中无关的 `normalize_agent_id` |
| DURABLE-08 | `JournalExporter` 租约/退避（`CommittedEventOutbox`） | 待裁定 | 仅多宿主共用同一外发订阅时需要；单宿主下「持久游标 + sink 按事件 id 去重」已足够 |
| DURABLE-09 | RocketMQ turn dispatch/signal/owner 三组 LiteTopic | 待裁定（暂缓） | 功能无缺口：多宿主靠 `claim` 租约互斥；触发条件=多宿主 + scan/唤醒成瓶颈。若做只做唤醒分流，真相仍是 turn 记录 + 租约 |
| DURABLE-10 | Claude Code 会话适配器（Java `durable-adapter-claude`：`ClaudeEventAdapter` 373 行、`ClaudeEventHistory` 174、`ClaudeEventStreamSink` 41、`ClaudeSessionEventHandler` 375、`ClaudeSessionEvents` 289，测试 954 行） | 不适用 | ACP 已支持外部 agent 接入；触发条件=需恢复非 ACP 的 Claude 原生会话。**2026-12-04 复核**：Java 侧规模已补实（5 类 / 1252 行 + 954 行测试）；Rust `crates/agentscope-extensions-acp` 提供通用 ACP 接入，`rg -n 'Claude' crates/agentscope-durable* crates/agentscope-extensions-acp -g '*.rs'` 无对应适配层 |
| DURABLE-11 | `DurableWebhookPublisher` | 不适用 | 宿主在 `JournalExportSink` 上自建即可；与 DURABLE-08 捆绑 |
| DURABLE-12 | `RedisLiveEvents` | 不适用 | 现行 live 通道只有 `session_push.rs` 的 `CommittedLog`（log moved），不推 delta，避免第二套事件真相源 |
| DURABLE-13 | Durable → AG-UI 事件适配器（Java `durable-adapter-agui`：有状态映射，把 `SessionStreamEvent::{Committed, PreviewStarted, EventDelta}` 映射为 `AguiEvent`，并按 message/tool 去重把 preview 与 committed 对齐；另有流 sink） | 待裁定 | Java：`durable-adapters/durable-adapter-agui/src/main/java/io/agentscope/durable/agui/{DurableAguiEventAdapter,DurableAguiEventStreamSink}.java`（267 + 41 行，测试 179 行）。Rust：`rg -n 'durable|Durable' crates/agentscope-extensions-agui/src -g '*.rs'` **零命中**；但数据源齐备——`crates/agentscope-durable/src/types/commit.rs:65 PublicEvent`、`:87 LiveEvent`、`src/preview.rs:19 Preview`。缺的是映射层（`AguiEvent` 变体在 `crates/agentscope-extensions-agui/src/event.rs:321`）。下一步：先确认 AG-UI 宿主是否从 durable 事件流取数——若是，在 `agentscope-durable`（或新 adapter crate）补 `PublicEvent/Preview → AguiEvent` 有状态映射 + 单测；若否，记「设计决定（不迁移）」并写明宿主自建 |
| DURABLE-14 | 协议对齐向量与公共交互契约文档（Java `agentscope-durable/protocol/`：`schema.json`、`vectors.json`、`projection-vector.json`、`user-workflows.json`、`public-interaction-contract.md` / `.en.md` / `README.md`） | 待裁定 | Rust 只有 `docs/schema/*.json`（**2026-12-04 第二轮复核实测 15 个**：`commit`/`event`/`turn-data`/`frame`/`page`/`receipt` 等 + `index.json`；另有 crate 内 `crates/agentscope-durable/schema/durable.v1.json`）+ `verify.ps1`；`rg -n 'projection-vector|user-workflows|public-interaction-contract' . -g '!target/**'` **全仓零命中**，也无 `vectors.json` 等价夹具（现有 schema 只用 `verify.ps1` 自检样例）。下一步：若需 Java/Rust 跨语言契约互验，补 `vectors.json` 等价夹具 + projection/user-workflow 契约；若仅要求记录格式一致，则 `docs/schema/` 已足够 → 记「设计决定（不迁移）」并在 §3.2 登记证据 |

## 4. 项目状态与下一步

### 4.1 当前状态
- 2026-12-04：`cargo test -p agentscope-durable -j 2` → 14 个 test target 全 ok；`cargo test -p agentscope-durable-adapter-agentscope -j 2` 全 ok；`cargo check --workspace --all-targets -j 2` EXIT=0。

### 4.2 下一步
1. DURABLE-07..09 待裁定（见 §3.3 触发条件）。
2. 若引入多宿主外发，先做 DURABLE-08，再做 DURABLE-11。
3. DURABLE-13（Durable → AG-UI 适配）/ DURABLE-14（跨语言契约向量）为 2026-12-04 复核新增，先裁定是否需要，再决定是否立项。

## 5. 执行约定
- 只改本模块 crate；跨 crate 改动（core/harness）先在 `CORE__GAP_TRACKER.md` / `HARNESS__GAP_TRACKER.md` 登记。
- `dev` 上只允许线性历史（cherry-pick / rebase），不出现 merge commit。
- 执行记录写 `history/DURABLE__MIGRATION_HISTORY.md`，不在本文件追加历史章节。

## 6. 执行记录
- [`history/DURABLE__MIGRATION_HISTORY.md`](history/DURABLE__MIGRATION_HISTORY.md)
