# TLA+ 穷举结果与逻辑漏洞清单

> 每个结论都对应一个可重复运行的 `.cfg`。`PASS` 的基础模型见 `README.md`；本文只列“假设被证伪”的用例。
> 命令统一为：`java -cp <tla2tools.jar> tlc2.TLC -config <cfg> <spec>`。
>
> **2026-12-05 修复批次**：F-01/F-02/F-03/F-08 已落地，对应探针已从“预期证伪”改为“回归 PASS”；F-07 已加配置校验；F-04 已加 `decide_plan` 的 lead 防御校验 + opt-in 计划门禁；F-05 仅文档；F-06 文档/API + `Interrupted` 模型同步；F-09 已修；F-10 已建模（`AcpTurn.tla`）。

## 0. 总览

| ID | 机器 | 被检验的假设 | TLC 结果 | 等级 |
| --- | --- | --- | --- | --- |
| F-01 | Durable Turn | `cancel => status != Running` | ❌ 反例 | P2 |
| F-02 | Durable Turn | `Waiting` 一定有唤醒见证 | ❌ 反例 | P2 |
| F-03 | Execution Ledger | `Settled` 一定经历过 dispatch | ❌ 反例 | P2 |
| F-04 | Team Board | 计划与任务状态绑定、批准者是 lead | ❌ 反例（4 条） | P1 |
| F-05 | Team Board | `teamDone` 要求所有任务终态 | ❌ 反例 | P2 |
| F-06 | Subagent Task | `Cancelled` 意味着执行已停止；`Interrupted` 是终态 | ❌ 反例（按设计） | P3 |
| F-07 | Skill Curator | `Archived` 必经 `Stale` | ❌ 反例 | P3 |
| F-08 | Graceful Shutdown | `Terminated` 后没有活跃请求 | ❌ 反例 | P1 |
| F-09 | ACP v2 Forwarder | 每个发布帧只投递一次 | ❌ 反例（历史缺陷） | P1（已修） |
| F-10 | ACP Turn | cancel/pause/epoch 的语义 | ❌ 语义探针（graceful vs immediate） | P2 |

---

## F-01 取消可以被“暂停 → 恢复”覆盖（P2）

**状态：已修复（2026-12-05）** —— `Pause` 在 `cancel` 时返回 `CONFLICT`；`Resume` 在 `cancel` 时回到 `Cancelling/Cancelled`。回归：`crates/agentscope-durable/tests/turn_control_test.rs`；TLA 探针已转为回归 PASS。

**被证伪的不变式**

```tla
CancelNeverRunning == cancel => status # "Running"
```

**TLC 反例**（`DurableTurnFindings.cfg`）

```
Claim(A) → ControlCancel → ControlPause → ControlResume
```

最终状态：`status = "Running"`，`cancel = TRUE`，`owner = A`。

**代码对照**

- `ControlKind::Cancel`（`crates/agentscope-durable/src/backend/turn.rs:301`）在 `epoch != 0` 时把状态改为 `Cancelling` 并保留 owner。
- `ControlKind::Pause`（`:314`）只检查“非终态、非 Paused”，不检查 `turn.cancel`；owner 存在时把状态改成 `Pausing`，**覆盖了 `Cancelling`**。
- `ControlKind::Resume`（`:329`）只检查 `Paused/Pausing`，不检查 `turn.cancel`；`epoch != 0` 时把状态改为 `Running`。

**影响**：宿主/前端会看到一个 `Running` + `cancellation_requested=true` 的 turn。新工具会被 `apply_tools` 的 `turn.cancel` 守卫拒绝（`commit.rs:382`），下一次 tick 也会走 `settle_abandoned_cancel` 收敛到 `Cancelled`，因此不会产生双写；但状态/事件与“取消优先于暂停”的语义相反，UI 可能重新放开输入。

**建议**：`Pause` 在 `turn.cancel` 时返回 `CONFLICT` 或保持 `Cancelling`；`Resume` 在 `turn.cancel` 时直接恢复到 `Cancelling`，并在 `derive_status` 里增加“cancel 状态下不允许 `Running`”的断言。

---

## F-02 Resume 可以造出“无唤醒条件的 Waiting”（P2）

**状态：已修复（2026-12-05）** —— `TurnData::has_persistent_witness/has_wake_witness` 统一 `derive_status` 与 `Resume`；只有 Pending 工具不再算唤醒见证。回归：`turn_control_test.rs::resuming_with_a_pending_tool_stays_running`；TLA 探针已转为回归 PASS。

**被证伪的不变式**

```tla
WaitingNeedsWitness ==
    status = "Waiting" => waitingCond \/ failures > 0 \/ unappliedTool
```

**TLC 反例**（`DurableTurnWaiting.cfg`）

```
Claim(A) → Commit("Pausing") → Dispatch(t1) → ControlResume
```

最终：`status = "Waiting"`，`toolState[t1] = "Pending"`，`waitingCond = FALSE`，`failures = 0`。

**代码对照**

- `Resume` 用 `turn.waiting.is_some() || turn.any_unsettled_tool()` 判定是否 `Waiting`（`turn.rs:342`）；`any_unsettled_tool()` 把 `Pending` 也算在内（`backend/model.rs:448`）。
- `commit` 的 `Waiting` 守卫却用 `!turn.unapplied_tool()` / `turn.recovery`（`commit.rs:529`）；`unapplied_tool()` 只统计“已成功但未 apply”的工具（`model.rs:464`）。
- 因此“有 Pending 工具、没有 waiting、没有 recovery”的 `Waiting` 只能由 `Resume` 产生。

**影响**：`ready_at()` 对没有 `waiting` 的 turn 返回 `next_attempt_at`（通常 0），所以这个 `Waiting` 不是死锁，而是**热重试**：每轮 tick 都 claim → prepare run → 重新执行，直到工具有结果。状态语义上也自相矛盾（“在等一个并不存在的条件”）。

**建议**：`Resume` 与 `commit` 使用同一个见证谓词；若确实在等某个 Pending 工具，应写入 `waiting`（key = executionId），或保持 `Running` 让 tick 继续推进。

---

## F-03 Ledger 的 `finish` 没有状态守卫（P2）

**状态：已修复（2026-12-05）** —— `finish` 只接受 `Dispatched/Unknown`；`Settled` 同结果幂等、不同结果 `CONFLICT`；`Pending` 返回 `CONFLICT`。回归：`execution_store::tests` 四条；TLA 探针已转为回归 PASS。

**被证伪的不变式**

```tla
SettledImpliesDispatched == st = "Settled" => attempts > 0
```

**TLC 反例**（`ExecutionLedgerFindings.cfg`）

```
Admit → Finish
```

最终：`st = "Settled"`，`attempts = 0`。

**代码对照**：`ExecutionStore::finish`（`crates/agentscope-durable/src/execution_store.rs:243`）只要求记录存在，不要求 `state == Dispatched`；`finish_batch` 与 `settle` 都走它。

**影响**：调用方可以“确认一个从未发出的副作用”。当前主路径（`begin` → executor → `finish`）不会这样用，但 ledger 把安全边界让给了调用方；一旦有人直接 `finish` 一个 `Pending` 记录，`attempts=0` 是唯一痕迹。

**建议**：`finish` 只接受 `Dispatched`，或显式提供 `reconcile_unknown` 处理 `Unknown → Settled`；`Pending → Settled` 应报 `CONFLICT`。

---

## F-04 团队计划流程与任务状态正交，且没有角色校验（P1）

**状态：已加防御 + opt-in 门禁（2026-12-05）** —— `decide_plan` 现在校验 `by` 是 lead（tool 层的 `gate(op)` 仍保留）；`complete_task` 通过 `LocalTeamClient::with_plan_approval_gate(true)` 可选要求 `Approved` 计划，默认 false 保持 Java 的“计划为建议流程”。回归：`crates/agentscope-harness/tests/harness_team_test.rs`（非 lead 拒绝 / 默认不要求计划）。

**被证伪的不变式**（`TeamBoardFindings.cfg` / `TeamBoardApproved.cfg` / `TeamBoardLead.cfg`）

```tla
PlanImpliesInProgress == \A t \in Tasks : plan[t] # "None" => tstatus[t] = "InProgress"
DoneHasApprovedPlan == \A t \in Tasks : tstatus[t] = "Done" => plan[t] = "Approved"
ApproverIsLead     == \A t \in Tasks : plan[t] = "Approved" => approver[t] \in Leads
```

**TLC 反例**

1. `SubmitPlan(bob, t1)`：任务仍是 `Todo`，计划已是 `Submitted`。
2. `Claim → Complete`：任务 `Done`，计划仍是 `None`。
3. `SubmitPlan(bob, t1) → Approve(bob, t1)`：普通成员批准了自己的计划。

**代码对照**

- `submit_plan`（`crates/agentscope-harness/src/agent/team/mod.rs:1218`）只要求非终态 + assignee 为空或本人，不要求 `InProgress`。
- `decide_plan`（`:1311`）只检查 `plan.state == Submitted`，完全不看 `by` 的角色。
- `complete_task`（`:996`）只要求 `InProgress`，不要求计划存在或已批准。

**影响**：如果宿主把“计划批准”当作 lead 的控制点，这个控制点并没有被 board 强制执行；成员可自批，任务可在无计划的情况下完成。

**建议**：在 `decide_plan` 增加 `by` 必须是 lead（`TeamRole::Lead`）；在 `complete_task` 增加 `plan == Approved`（或显式用配置关闭该门禁并在文档中声明）；`submit_plan` 要求 `InProgress` 并记录提交者。

---

## F-05 `complete_team` 不检查任务（P2）

**状态：Java 对齐行为（2026-12-05）** —— Java 同样“标记完成但不说”，Rust tool 已额外列出未结算任务；本次只把 trait/tool 文档改为“close marker”，不改运行行为。

**被证伪的不变式**（`TeamBoardDone.cfg`）

```tla
TeamDoneImpliesAllTerminal == teamDone => \A t \in Tasks : tstatus[t] \in Terminal
```

**TLC 反例**：`Init → CompleteTeam`，所有任务仍是 `Todo`，`teamDone = TRUE`。

**代码对照**：`complete_team`（`team/mod.rs:1278`）直接 `board.completed = true`。

**影响**：团队可以报告“已完成”而仍有运行中的任务；如果上层用 `completed` 做资源回收/退出判断，会提前收工。

**建议**：检查所有任务终态，或把该操作改名为 `close_team` 并在文档中说明“关闭不等于完成”。

---

## F-06 子代理的 Cancelled 是“观察终态”，不是“执行已停止”（P3，按设计）

**状态：按设计（2026-12-05，dev 基线 76bba9b 后更新）** —— `Cancelled` 仍是显式丢弃的观察终态；`Interrupted` 是“停止但可恢复”的非终态（`is_terminal=false`，`is_resumable=true`）。`agent_spawn` 的恢复任务输出按 `get_task_status()` 区分 `interrupted (resumable)` / `cancelled (execution may still be unwinding)` / `finished` / `still running`。`SubagentTask.tla` 已加入 `Interrupt`/`Restore` 与 `InterruptedIsTerminal` 探针。

**被证伪的不变式**（`SubagentTaskFindings.cfg`）

```tla
CancelledImpliesFinished == status = "Cancelled" => executionFinished
InterruptedIsTerminal == status = "Interrupted" => status \in Terminal
```

**TLC 反例**：`Start → Send → Cancel`（此时 `executionFinished = FALSE`），之后 `LateDone` 也不会把状态改回 `Completed`。

**代码对照**：`BackgroundTask::cancel` 只置 `cancelled`、`abort()` 包装任务并唤醒等待者；注释明确说明 blocking pool 的闭包停不掉，因此 `is_execution_finished()` 可以长期为 false。`76bba9b` 之后：`TaskStatus::Interrupted` / `TaskInner::Interrupted` 是“owner 死亡或 session 停止但可恢复”的非终态，`TaskRepository::restore_stalled` 会 claim 并续跑；显式 `cancel` 仍写 `Cancelled`。回归测试 `cancelling_a_blocked_task_does_not_claim_its_execution_ended` 锁定取消语义。

**影响**：取消后资源（线程/子进程）可能继续消耗；这是有意的“观察层先终止”，但调用方若把 `Cancelled` 当作“资源已释放”会误判。

**建议**：在对外视图里区分 `cancel_requested` 与 `execution_finished`（或提供一个 `drain` 等待），并在文档中明确 `Cancelled` 只保证不再产生结果。

---

## F-07 Curator 可以跳过 Stale 直接 Archived（P3）

**状态：部分修复（2026-12-05）** —— 已加 `SkillCuratorConfig::validate()` 并在 `SkillCurator::new` 对反向窗口回退默认值；跳级行为写进模块注释（保留现状，不改变归档时点）。

**被证伪的不变式**（`SkillCuratorFindings.cfg`）

```tla
ArchivedImpliesVisitedStale == \A s \in Skills : state[s] = "Archived" => s \in visitedStale
```

**TLC 反例**：`Tick×4`（`StaleDays=2, ArchiveDays=4`）→ `Curate`：Active 直接变 Archived，`visitedStale` 为空。

**代码对照**：`apply_automatic_transitions`（`crates/agentscope-harness/src/agent/skill/curator.rs:398`）在 `Active` 分支先判 `anchor < archive_cutoff`，再判 `anchor < stale_cutoff`；年龄一次跨过两档时就跳级。模块头注释写的是 `ACTIVE -> STALE -> ARCHIVED`，实现与注释不一致。

另：`SkillCuratorConfig`（`:210`）没有校验 `stale_after_days < archive_after_days`；若配置反了，`Stale` 可能永远不可达。

**建议**：要么调整顺序（先 Stale 再 Archive），要么把“跳级”写入文档；构造时校验 `0 < stale < archive`。

---

## F-08 关闭流程：注册不校验状态，超时终止保留活跃请求（P1）

**状态：已修复（2026-12-05）** —— 新增 `try_register_request(_with_id)`；兼容包装在非 `Running` 时不再登记；强制超时清空 `active`/`anonymous` 并记录被放弃的 id。中间件与 `ExecutionGuard` 已改用 `try_*`。回归：`harness_shutdown_test.rs` 两条；TLA 探针已转为回归 PASS。

**被证伪的不变式**（`GracefulShutdownFindings.cfg`）

```tla
TerminatedNoActive == state = "Terminated" => active = {}
```

**TLC 反例**

1. `Register(r1) → Begin → ForceTimeout`：`Terminated` 且 `active = {r1}`。
2. `Begin → Saved → Register(r2)`：`Terminated` 之后仍能登记新请求（代码没有状态检查）。

**代码对照**

- `register_request_with_id`（`crates/agentscope-core/src/shutdown/mod.rs:252`）只做 `active.entry(...).or_insert(...)`，没有 `get_state() == Running` 检查。
- 超时监控（`:430`）在仍有 active 时直接 `state.store(STATE_TERMINATED)`，不清空 `active`。

**影响**：`Terminated` 不再意味着“没有活跃工作”；宿主在 shutdown 后仍可能接受新请求，`await_termination` 也已经返回。

**建议**：`register_request*` 在非 `Running` 时返回 `Err(ShuttingDown)`（或至少拒绝登记并计数）；强制终止时把 `active` 标记为 interrupted 并清空，或提供 `force_terminate()` 明确语义。

---

## F-09 ACP v2 forwarder 重复投递（P1，已修复）

**被证伪的不变式**（`AcpForwarderFindings.cfg`，使用 `BuggySpec`）

```tla
NoDuplicates == delivered = published
```

**TLC 反例**：`BuggyAttach → BuggyAttach → Publish`：`forwarders = 2`，`delivered = 2`，`published = 1`。

**代码对照**

- 修复后：`Attachment { frames, generation }`（`crates/agentscope-extensions-acp/src/v2/bus.rs:31`）；`subscribe` 先 `generation++`（`:78`）；`attach` 的 `select!` 用 `biased` 把 `generation.changed()` 放首分支（`:104-120`），旧 forwarder 立即退出。
- 回归测试：`reattaching_retires_the_previous_forwarder`（`:157`）。

**现场证据**：stdio 桥为避免刷新后丢失正在跑的一轮而不关子进程；旧版本第二次 attach 只新增订阅、不退休旧任务，导致同一帧被写 2–3 遍（日志统计：刷新后相邻同时间戳同字节帧占 36%–45%）。

**建议**：保持 `biased` + generation 首分支；任何“按 session 挂长期任务”的新代码都必须有同样的退休机制。

---

## F-10 ACP Turn 的 cancel/pause/epoch 语义（已建模，P2）

**状态：已建模（2026-12-05）** —— `specs/AcpTurn.tla` 把 `cancelEpoch / admittedEpoch / pauseRequested / closed / toolRunning` 纳入模型。`GracefulCancel=TRUE` 复现当前“工具执行中先 `Interrupted`，工具返回后 `Cancelled`”的语义，`AcpTurnFindings.cfg` 证伪“cancel 立即结束”；`AcpTurnImmediate.cfg` 验证“立即取消”策略。建议保持 graceful，并把 `Interrupted` 文档化为“cancel pending / tool draining”；若要立即结束，改 `session.cancel` 与 turn driver 的停止点。

未建模，但代码里存在三套并行的“停止”信号，语义需要明确：

| 信号 | 位置 | 语义 |
| --- | --- | --- |
| `cancel_epoch.fetch_add(1)` | `crates/agentscope-extensions-acp/src/session.rs:4559` | 只取消当前 generation 的 prompt；之后开始的 prompt 读新 epoch，不受影响 |
| `pause_requested` | `session.rs:2040` | 一个 `interrupted` 的 turn 若 pause 置位，保持 paused，不自动续跑 |
| `cancel_and_wait` | `session.rs:4594` | 以 `!is_running()` 收敛，而不是等某个枚举状态 |

**待确认**：工具执行中收到 cancel 时，turn 先进入 `Interrupted` 等工具返回，还是立即 `Cancelled`？如果是前者，宿主必须把 `Interrupted` 当作“仍在收尾”，不能释放会话锁。建议补一个 ACP turn 的 TLA+ 模型，把 `toolRunning / cancelEpoch / pauseRequested / closed` 纳入，验证“close 之后不再 admit”和“cancel 不会误杀后一轮”。

---

## 附：基础模型成立的关键不变式

以下假设在主 `.cfg` 中均通过 TLC（不是“没检查”，而是穷举后成立）：

- `DurableTurn`：`TerminalAbsorbing`、`OwnerOnlyWhenLive`、`NoSuccessWithPendingTool/UnknownTool/UnappliedTool`、`PausedOwnerless`、`SettledOnlyWhenTerminal`。
- `ExecutionLedger`：`UnknownNotRedispatched`、`SettledFinal`、`NoReturnToPending`、`LeaseHasPublisher`。
- `TeamBoard`：`TerminalSticky`、`DoneImpliesAssigned`、`InProgressDepsDone`。
- `SubagentTask`：`CancelledSticky`、`TerminalSticky`、`CompletedHasFinished`、`BusyOnlyRunning`、`NoStartAfterTerminal`。
- `SkillCurator`：`PinnedStable`、`DraftStable`、`ArchivedStable`、`NoActiveFromArchived`、`StaleWithinWindow`。
- `GracefulShutdown`：`TerminatedAbsorbing`、`FinalizeOnce`。
- `AcpForwarder`：`AtMostOneForwarder`、`NoDuplicates`、`NoLostFrames`。
