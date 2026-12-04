# DURABLE 模块迁移 — 跨会话进度跟踪文件（Gap Tracker）

> **用途**：本文件是 `crates/agentscope-durable*`（durable 运行时 / 适配器 / worker / 存储）对齐 Java `agentscope-durable` 的**单一事实来源**。
> **Java 源码**：`D:\IdeaProjects\agentscope-java\agentscope-durable\`
> **Rust 目标**：`crates/agentscope-durable/`、`agentscope-durable-adapter-agentscope/`、`agentscope-durable-worker/`、`agentscope-durable-sqlite/`、`agentscope-durable-jdbc/`、`agentscope-durable-rocketmq/` 等
> **执行历史**：[`history/DURABLE__MIGRATION_HISTORY.md`](./extensions/history/DURABLE__MIGRATION_HISTORY.md)（只读）

## 0. 如何阅读本文件

- **执行状态**：`待办` / `进行中` / `已完成` / `设计决定（不迁移）` / `待裁定`。
- **优先级**：P0=核心链路 / P1=重要 / P2=增强。
- 本文件只写**现行状态**；核证原文、回执、裁定依据全部进 history，不在此复制正文。
- **证据门槛**：Rust 写 `文件:行`，或 2–3 个同义词 `rg` 零命中交叉验证；「未见调用」不等于「未实现」。

## 1. 模块概览

| 项 | 内容 |
| --- | --- |
| 对齐基线 | Java `agentscope-durable` @ `28c8a6a5c`（#4468）及之后的 `#4443` / `#4522` 批次 |
| 当前状态 | 可恢复执行 / 单写者运行时 / 排队模型事实 / session fork 已对齐；用户控制面与工具输出分页已落地（2026-12-04）；P2/P3 待裁定 |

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
| DURABLE-10 | Claude Code 会话适配器 | 不适用 | ACP 已支持外部 agent 接入；触发条件=需恢复非 ACP 的 Claude 原生会话 |
| DURABLE-11 | `DurableWebhookPublisher` | 不适用 | 宿主在 `JournalExportSink` 上自建即可；与 DURABLE-08 捆绑 |
| DURABLE-12 | `RedisLiveEvents` | 不适用 | 现行 live 通道只有 `session_push.rs` 的 `CommittedLog`（log moved），不推 delta，避免第二套事件真相源 |

## 4. 项目状态与下一步

### 4.1 当前状态
- 2026-12-04：`cargo test -p agentscope-durable -j 2` → 14 个 test target 全 ok；`cargo test -p agentscope-durable-adapter-agentscope -j 2` 全 ok；`cargo check --workspace --all-targets -j 2` EXIT=0。

### 4.2 下一步
1. DURABLE-07..09 待裁定（见 §3.3 触发条件）。
2. 若引入多宿主外发，先做 DURABLE-08，再做 DURABLE-11。

## 5. 执行约定
- 只改本模块 crate；跨 crate 改动（core/harness）先在 `CORE__GAP_TRACKER.md` / `HARNESS__GAP_TRACKER.md` 登记。
- `dev` 上只允许线性历史（cherry-pick / rebase），不出现 merge commit。
- 执行记录写 `history/DURABLE__MIGRATION_HISTORY.md`，不在本文件追加历史章节。

## 6. 执行记录
- [`history/DURABLE__MIGRATION_HISTORY.md`](./extensions/history/DURABLE__MIGRATION_HISTORY.md)
