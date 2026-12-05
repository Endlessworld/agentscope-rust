# 隐式状态机全景（Implicit State Machines）

> 范围：`crates/` 下所有以枚举、`bool`、`Option`、epoch/lease、时间戳组合表达“阶段”的迁移逻辑。
> 判据：只要存在“在某条件下只能从 A 到 B”的事实，就算一台状态机，无论它是否写成 `enum`。
> 行号基于 2026-12-05 的工作区快照。

## 0. 总表

| ID | 机器 | 状态载体（位置） | 触发命令 / 事件 | TLA+ 模型 |
| --- | --- | --- | --- | --- |
| D1 | Durable Turn | `TurnStatus` `crates/agentscope-durable/src/types/turn.rs:12` | submit / claim / commit / cancel / pause / resume / steer / edit / withdraw / release / crash | ✅ `DurableTurn.tla` |
| D2 | Execution Ledger | `DispatchState` `crates/agentscope-durable/src/execution_store.rs:35` | admit / claim / begin / renew / expire / finish / mark_unknown | ✅ `ExecutionLedger.tla` |
| D3 | Run / Step / Model | `RunStatus` `types/run.rs:34`、`StepStatus:83`、`ModelStatus:135` | prepare_run / commit(run,steps,model_calls) | 由 D1 的 commit 覆盖 |
| D4 | Session / Thread Lifecycle | `Lifecycle` `types/identity.rs:65` | create / close_session / close_thread / submit | 由 D1 的 `submit` 前置条件覆盖 |
| D5 | Delegated Job | `JobView.status` `job.rs:34`（派生自子 turn） | JobAction `job.rs:96`：Cancel/Steer/Enqueue/Interrupt | 由 D1 覆盖 |
| H1 | Subagent Task | `TaskStatus` `crates/agentscope-harness/src/agent/subagent/task/status.rs:9` | spawn / send / cancel / recover / finish | ✅ `SubagentTask.tla` |
| H2 | Team Board | `TeamTaskStatus` `team/mod.rs:122`、`PlanState:148` | create/assign/claim/unclaim/complete/fail/submit_plan/approve/reject/complete_team | ✅ `TeamBoard.tla` |
| H3 | Sandbox Start | `SandboxState` + `workspace_root_ready` `sandbox/state.rs:18` | start / stop / shutdown | 清单 + 反例假设 |
| H4 | Skill Curator | `SkillState` `skill/curator.rs:41` | periodic `apply_automatic_transitions` | ✅ `SkillCurator.tla` |
| H5 | MCP Registration | `McpServerRegistrationStatus` `agent/mcp.rs:18` | connect / register / fail / shutdown | 清单 |
| A1 | ACP Turn | `TurnStatusView` `crates/agentscope-extensions-acp/src/turn_driver.rs:76` | prompt / tick / pause / cancel / resume / close | ✅ `AcpTurn.tla` |
| A2 | ACP Session | `closed/running/cancel_epoch` `session.rs:4559` | session/new / load / resume / fork / close | 清单 |
| A3 | ACP Subagent Frame | `SubagentState` `event.rs:1187` | `SubagentExposed` / finished / delta frames | 清单 |
| A4 | ACP v2 Forwarder | `Attachment.generation` `v2/bus.rs:31` | attach / publish / forget / generation change | ✅ `AcpForwarder.tla` |
| E1 | Scheduler Task | `TaskStatus` `crates/agentscope-extensions-scheduler/src/quartz/task.rs:32` | schedule/pause/resume/cancel/fire/complete/error | 清单 |
| E2 | Judge | `Status` `judge/jev/execution.rs:32`、`JudgeStatus` `jev/judge.rs:26` | evaluate / enforce / cancel / timeout | 清单 |
| E3 | MCP Task Mapping | `TaskStatus` `crates/agentscope-durable-mcp/src/mapping.rs:148` | 外部任务状态 ↔ durable `ExecutionState` | 纯映射 |
| E4 | Studio Connection | `ConnectionState` `studio/socket_io.rs:320` | connect / namespace connect / ping / reconnect / disconnect | 清单 |
| E5 | A2A Task | `TaskState` `crates/agentscope-extensions-a2a-client/src/model.rs:289` | 远端 task 更新 | 纯映射 |
| C1 | Core Run | `RunStatus` `crates/agentscope-core/src/agent/run.rs:98`、`RunOutcomeStatus` `run_outcome.rs:14` | create/queued/running/complete/fail/cancel + interrupt | 清单 |
| C2 | Action Observation | `ActionStatus` `observation/mod.rs:27` | start / returned / failed / denied / suspended / interrupted | 清单 |
| C3 | Graceful Shutdown | `ShutdownState` `crates/agentscope-core/src/shutdown/mod.rs:30` | register / unregister / begin / finalize / timeout | ✅ `GracefulShutdown.tla` |
| C4 | Task / Requirement | `TaskState` `state/context.rs:21`、`RequirementStatus` `state/requirement.rs:65` | task_* 工具、需求确认 | 清单 |
| C5 | Tool Block | `ToolCallState` `message/block.rs:10`、`ToolResultState:22` | 流式工具调用/结果 | 清单 |

---

## D1. Durable Turn（核心，已建模）

**状态集**：`Queued / Running / Waiting / Pausing / Paused / Cancelling / Succeeded / Failed / Cancelled / Converted`；终态 = `Succeeded | Failed | Cancelled | Converted`（`types/turn.rs:27`）。

**命令集与守卫**（`backend/turn.rs`）：

| 命令 | 前置 | 迁移 |
| --- | --- | --- |
| `submit` (`turn.rs:19`) | session/thread 均 Open；requestId 未被复用 | `∅ → Queued` |
| `claim` (`turn.rs:369`) | 非终态、非 Paused、`ready_at(now)` 到期 | `Queued → Running`；epoch++，owner=writer |
| `commit` (`commit.rs:10`) | `assert_owned`；revision 匹配 | `derive_status` 见下 |
| `control(Cancel)` (`turn.rs:301`) | 非终态 | `epoch==0 → Cancelled`；否则 `→ Cancelling`，`cancel=true` |
| `control(Pause)` (`turn.rs:314`) | 非终态、非 Paused、未 cancel | owner 存在 `→ Pausing`；否则 `→ Paused`；cancel 时 `CONFLICT` |
| `control(Resume)` (`turn.rs:329`) | `Paused/Pausing` | cancel `→ Cancelling/Cancelled`；有唤醒见证 `→ Waiting`；epoch==0 `→ Queued`；否则 `→ Running` |
| `control(EditQueued)` (`turn.rs:253`) | `Queued && epoch==0` | 只改 input/inputRevision |
| `control(SteerQueued)` (`turn.rs:272`) | 源未启动、目标=当前活动 turn 且非终态 | 源 `→ Converted`，目标收 `input:steer` 信号 |
| `control(Steer/Inject)` (`turn.rs:297`) | 非终态、epoch≠0、当前活动 | 追加 signal |
| `control(Withdraw)` (`turn.rs:346`) | signal 未被消费 | 记 withdrawn |
| `control(Respond)` (`turn.rs:360`) | 非终态 | 追加 response signal |
| `release` (`turn.rs:547`) | `assert_owned` | `Pausing → Paused`；否则只清 owner |
| `record_failure` (`turn.rs:687`) | owned | failures++；不可重试则 `→ Failed`，Pausing 则 `→ Paused` |

**`derive_status` 的隐式规则**（`commit.rs:494`）：

1. `failed_epoch == epoch` 时禁止 `Succeeded` / 新工具；
2. `Paused` 必须由 `Pausing` 或 cancel 促成；
3. `Pausing` 且未 cancel 时只能停留在 `Pausing/Paused`，不能终态；
4. 恢复预算耗尽且非 cancel 时，任何非终态请求都被改成 `Waiting`；
5. 终态要求所有工具 `concluded()`；`Succeeded` 还要求无 `Unknown`、无未 apply 的 `Succeeded`；
6. `Waiting` 需要 `waiting != null ∨ recovery != null ∨ unapplied tool`；
7. `cancel` 最后覆盖：请求终态 → `Cancelled`，否则 → `Cancelling`。

**隐式字段**：
- `owner + epoch + expires_at` 三件套才是“写者身份”；单看 `status` 会误判（`Running` 不代表有写者）。
- `cancel`、`pause_req`、`failed_epoch`、`recovery`、`waiting`、`applied` 都是状态机的一部分，但没有独立枚举。
- `Converted` 是终态，但它的“输入”活在目标 turn 的 signal 里；目标若失败，输入随之丢失。
- “`Waiting` 的唤醒见证”统一由 `TurnData::has_persistent_witness/has_wake_witness` 定义：`waiting`、`recovery` 或未 apply 的 `Succeeded` 工具；仅有 `Pending` 工具不算见证。

---

## D2. Execution Ledger（已建模）

**状态**：`Pending → Dispatched → Settled`，`Dispatched` 租约过期 `→ Unknown`；`Unknown` 不再自动重派（`execution_store.rs:35`）。

**命令**：`admit`（幂等，按 executionId）、`claim`/`begin`（Pending→Dispatched，带 lease）、`renew`、`expire`（Dispatched→Unknown）、`finish`/`finish_batch`（→Settled）、`mark_unknown`。

**隐式假设**：
- “没续租 = 发布者已死，但副作用可能已发生” → `Unknown`，永不自动重试。
- `finish()` 没有状态守卫（`execution_store.rs:243`），可从 `Pending` 直接 `Settled`。

---

## D3. Run / Step / Model

- `RunStatus`：`Prepared → Running → Completed | Stopped | Failed | Lost`（`types/run.rs:34`）；`terminal = !Prepared && !Running`。
- `StepStatus`：`Running → Completed | Stopped | Failed | Lost`（`:83`）。
- `ModelStatus`：`Running → Completed | Failed | Cancelled | Lost`（`:135`）。
- 写入点：`commit.rs::apply_run/apply_step/apply_model_calls`；`apply_run` 要求 run 属于当前 `(owner, epoch)`，终态不可再改；`apply_model_calls` 以 `modelCallId` 做 upsert，终态后忽略后续 change。
- 隐式：`prepare_run` 要求上一个 run 已结束，否则 `CONFLICT`（`tools.rs:43`）；`run_id` 由 `(thread, turn, requestId, epoch)` 派生，重复 prepare 返回同一条。

---

## D4. Session / Thread Lifecycle

`Lifecycle { Open, Closed }`（`types/identity.rs:65`）。命令：`create`、`close_session`、`close_thread`。隐式：`submit` 在 session 或 thread 非 Open 时返回 `CONFLICT`（`turn.rs:45-49`）；关闭是单向的，模型里没有“重新打开”。

---

## D5. Delegated Job

Job 没有自己的记录，它是 delegation 记录 + 子 turn 的投影（`job.rs:1-20`）。`JobAction { Cancel, Steer, Enqueue, Interrupt }`（`job.rs:96`），`JobCommand::validate`（`:137`）规定：Cancel 不带 input；其它动作必须带 input；Steer/Interrupt 必须带 turnId；Enqueue 不能带 turnId。状态直接取子 turn 的 `TurnStatus`。

---

## H1. Subagent Task（已建模）

**状态**：`Pending / Running / Completed / Failed / Cancelled / Interrupted`（`status.rs:9`）。`Interrupted` 非终态、可恢复。

**命令/事件**：`spawn`（持久化 record，Pending）、`agent_send`（turn_lock 串行化）、`cancel`（显式丢弃 → Cancelled）、`Interrupt`（owner 崩溃/session 停止 → Interrupted）、`restore_stalled`（claim → 重建 → 续跑，同一 task_id / child session）、blocking closure 完成。

**隐式双事实**：
- 对外 `TaskStatus::Cancelled` 是终态；对内 `TaskInner::Running` 可能还在跑（`background.rs` 注释：blocking pool 的 `abort()` 停不掉闭包）。
- `Interrupted` 是“停止但可恢复”：`is_terminal=false`，`is_resumable=true`（`Pending/Running/Interrupted`）；`is_completed()` 仍为 true（对当前进程而言已结束）。
- `is_execution_finished()` 与 `get_task_status()` 可以不一致；测试 `cancelling_a_blocked_task_does_not_claim_its_execution_ended` 明确锁定这一点。
- 恢复 `TaskStatus::Running` 且 owner 死亡：可恢复记录写 `Interrupted`，非可恢复记录才写 `Failed`；owner 缺失/未知时保持原状。

---

## H2. Team Board（已建模）

**状态**：`Todo / InProgress / Done / Failed`（`team/mod.rs:122`）+ `PlanState { Submitted, Approved, Rejected }`（`:148`）。

**迁移**：

| 命令 | 守卫 | 结果 |
| --- | --- | --- |
| `assign_task` (`:916`) | 非终态（assignee 必须存在） | 只改 assignee |
| `claim_task` (`:942`) | 非终态、非他人所有、依赖全 Done | `→ InProgress` |
| `unclaim_task` (`:980`) | `InProgress` | `→ Todo`，assignee 清空 |
| `complete_task` (`:996`) | 非终态且 `InProgress`；opt-in 时还需 `plan==Approved` | `→ Done` |
| `fail_task` (`:1019`) | 非终态 | `→ Failed`（Todo 也可直接 Failed） |
| `submit_plan` (`:1218`) | 非终态、assignee 为空或本人 | `plan=Submitted`，可自动认领 |
| `approve/reject_plan` (`:1264/:1268`) | `plan==Submitted`，且 `by` 必须是 lead | `Approved/Rejected` |
| `complete_team` (`:1278`) | 无 | `completed=true`，不检查任务 |

**隐式假设**：默认任务状态与计划评审是两条正交的线（Java 兼容）；开启 `LocalTeamClient::with_plan_approval_gate(true)` 后，完成要求计划已批准。`decide_plan` 现在校验 `by` 是 lead（tool 层的 role clipping 仍然保留）。

---

## H3. Sandbox Start

`SandboxState { Docker, Local, Remote }` + 三处 `workspace_root_ready`（`sandbox/state.rs:18`）。`DockerSandbox::start`（`sandbox/docker.rs:471`）四分支：

1. `ready && probe_workspace_root()` → Branch A：只重放 workspace spec；
2. 否则 `try_restore_snapshot()` 成功 → Branch B/C：恢复快照后重放 spec；
3. 否则 → Branch D：`setup_workspace()` + spec；
4. 最后 `workspace_root_ready = true`，`replay_host_projection()`，`running = true`。

隐式假设：`workspace_root_ready` 只是“上次停止时完整初始化过”的记忆，真实可用性靠 `probe_workspace_root()` 复核；`stop()` 即使快照持久化失败也会把 ready 置 true（`docker.rs:520`），所以 Branch A 的判定必须依赖 probe。

---

## H4. Skill Curator（已建模）

`SkillState { Active, Stale, Archived, Draft }`（`skill/curator.rs:41`）。只处理 `created_by == "agent" && !pinned`（`:390`）。迁移：`Active --age≥archive--> Archived`、`Active --age≥stale--> Stale`、`Stale --age≥archive--> Archived`、`Stale --age<stale--> Active`。`Draft`/`Archived` 不再动。

隐式：配置现在由 `SkillCuratorConfig::validate()` 校验 `0 < stale < archive`，反向窗口在 `SkillCurator::new` 回退默认值；代码先判 archive 再判 stale，因此“年龄一次跨过两档”会直接 Archived，跳过 Stale（已在模块注释中说明为有意行为）。

---

## H5. MCP Registration

`McpServerRegistrationStatus`（`agent/mcp.rs:18`）。按注册流程在 `Connecting / Connected / Failed / Closed` 之间迁移；隐式假设是“注册失败只影响该 server，不影响其它 server 的工具集合”。（本机未发现独立迁移函数，状态由 client manager 写入。）

---

## A1. ACP Turn

`TurnStatusView { Idle, Queued, Running, Waiting, Completed, Failed, Cancelled, Interrupted }`（`turn_driver.rs:76`）；`terminal = Completed | Failed | Cancelled`，`Interrupted` 可恢复。

命令：`session/prompt`（admit，读当前 `cancel_epoch`）、tick、pause、`session/cancel`（`session.rs:4559`，`cancel_epoch.fetch_add(1)`）、`session/resume`、`session/close`（`:4566`，`closed=true` + cancel + 取消子代理）。

隐式：
- cancel 只取消“当前 generation”的 turn；之后开始的 prompt 读到新 epoch，不会被误杀。
- `pause_requested`（`session.rs:2040`）会让一个 `interrupted` 的 turn 留在 paused，而不是自动续跑。
- `cancel_and_wait`（`:4594`）以 `!is_running()` 为收敛条件，而不是等 turn 进入某个枚举。
- 模型：`specs/AcpTurn.tla`；`GracefulCancel=TRUE` 表示工具执行中取消先 `Interrupted`，工具返回后 `Cancelled`。

---

## A2. ACP Session

`closed`、`running`、`cancel_epoch` 三个字段组合出会话阶段（`session.rs`）。命令：`session/new`、`session/load`（回放）、`session/resume`（续跑）、`session/fork`（复制历史）、`session/close`。

隐式：首轮之前 durable thread 尚未落盘，`session/fork` 对“从未跑过一轮”的会话返回 `-32602 NOT_FOUND`（契约测试记录）。

---

## A3. ACP Subagent Frame

`SubagentState { Running, Finished }`（`event.rs:1187`），由 `subagent_state(ev)` 分类：`SubagentExposed` → Running；`subagent_finished` → Finished；内容帧 → Running。

隐式：`subagent_update` 携带父 session id，子内容帧携带子 session id；每一条子内容帧之前必须先发 `subagent_update`。前端 `_childToParent` 刷新后为空时，必须用 `adoptChildSessions` 重新登记，否则帧进 orphan 缓冲永不出队（已修）。

---

## A4. ACP v2 Forwarder（已建模）

`Attachment { frames, generation }`（`v2/bus.rs:31`）。`subscribe`（`:78`）先 `generation++` 再订阅；`attach`（`:104`）的 `select!` 用 `biased` 把 `generation.changed()` 放首位，旧 forwarder 立即退出；`forget`（`:145`）删除 registry。

隐式：stdio 桥为了刷新后接上正在跑的一轮，故意不关子进程；因此“新页面 attach”必须让旧 forwarder 退休，否则同一帧被写 N 遍。

---

## E1. Scheduler Task

`TaskStatus { None, Normal, Paused, Complete, Error, Blocked, Cancelled }`（`scheduler/quartz/task.rs:32`），前六个镜像 Quartz `TriggerState`，`Cancelled` 是 Rust 专有终态。命令：schedule / pause / resume / cancel / fire。

隐式：Quartz 在 job 被删除后读到 `NONE`，Rust 用 `Cancelled` 区分“显式取消”和“本来就不存在”。

---

## E2. Judge

- `Status { Decided, Inconclusive, Error, Cancelled, Skipped }`（`judge/jev/execution.rs:32`）：一次判定/执行的结果类别。
- `JudgeStatus { Pass, Fail, Inconclusive, Error }`（`jev/judge.rs:26`）：评判结论。
- 隐式：`Skipped` 只会在 `Mode::Off` 出现；`Inconclusive` 与 `Error` 的区别是“有值但不确定” vs “没拿到可用值/超时”。

---

## E3/E5. 纯映射（无自有迁移）

- `agentscope-durable-mcp/src/mapping.rs:148` 的 `TaskStatus` 是 durable `ExecutionState` 与 MCP 任务状态的互转；本 crate 不维护“下一步”。
- `agentscope-extensions-a2a-client/src/model.rs:289` 的 `TaskState` 是 A2A 协议枚举 + `is_terminal()`；远端推什么就是什么。

---

## E4. Studio Connection

`ConnectionState`（`studio/socket_io.rs:320`）覆盖 socket.io 握手/namespace connect/ping-pong/重连/断开。隐式：握手 auth key 必须是 Java 的 `run_id`（`:13`），旧 `runId` 只在显式 opt-in 时附带。

---

## C1. Core Run

`RunStatus { Created, Queued, Running, Completed, Failed, Cancelled }`（`core/agent/run.rs:98`）+ `RunOutcomeStatus { Completed, Suspended, Interrupted, Failed, Cancelled }`（`run_outcome.rs:14`）。

关键区分：`RunStatus::Completed` 只表示“这次调用正常返回了”，语义结果看 `RunOutcomeStatus`；`Suspended` 覆盖 `ToolSuspended / HostPaused / PermissionAsking / *StopRequested`。

---

## C2. Action Observation

`ActionStatus { Started, Returned, Failed, Denied, Suspended, Interrupted }`（`observation/mod.rs:27`）。`Returned` 不是业务成功，只是“工具返回了”；`Started` 是一次 attempt 的起点。

---

## C3. Graceful Shutdown（已建模）

`ShutdownState { Running, ShuttingDown, Terminated }`（`shutdown/mod.rs:30`）。命令：`register_request(_with_id)`、`unregister_request(_with_id)`、`perform_graceful_shutdown`、`await_termination`。

隐式：
- `register_request_with_id` 的兼容包装在非 `Running` 时不登记；需要拒绝语义的调用方用 `try_register_request(_with_id)`（插入后复查状态并回滚，避免与 `perform_graceful_shutdown` 竞态）。
- 正常收尾：active 为空 → 保存状态 → `Terminated`；超时监控（`:430`）在仍有 active 时记录并清空 `active`/`anonymous`，再置 `Terminated`。

---

## C4. Task / Requirement

- `TaskState { Pending, InProgress, Completed }`（`state/context.rs:21`）：agent 内部 todo 列表。
- `RequirementStatus`（`state/requirement.rs:65`）：需求确认流程，`Confirmed` 需要带 `RequirementDecision`（authority + sourceRef）。

隐式：`Completed` 没有 `Failed/Cancelled` 对应物；失败通过 metadata 或删除表达。

---

## C5. Tool Block

`ToolCallState`（`message/block.rs:10`）与 `ToolResultState`（`:22`）：流式工具调用的增量阶段与结果状态。隐式：工具结果的 `Unknown`/`Denied` 等语义不在这个枚举里，而在 durable `ExecutionState` / `ToolErrorKind`。
