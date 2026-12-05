# 形式化验证：隐式状态机与 TLA+ 模型

> TLA+（Temporal Logic of Actions）由 **Leslie Lamport** 提出，他因“对分布式与并发系统的基础性贡献”获得 **2013 年图灵奖**。
> 本目录用 TLA+ 把仓库里“没有写成显式状态机”的迁移逻辑翻译成可穷举的数学模型，再用 TLC 模型检查器枚举所有可达状态，验证（或证伪）系统赖以正确的不变式。
> Prompt: 找出项目中所有存在的隐藏的隐式状态机，也就是系统在不同指令下跳转的全部逻辑。然后生成一套由图灵奖得主发明、用来穷举系统逻辑漏洞的，TLA数学验证模型
## 为什么做这件事

代码里的状态机大多数时候不是 `enum + match`，而是：

- `bool` 字段（`cancel`、`pause_requested`、`closed`、`applied`、`running`）；
- `Option` / 时间戳（`owner`、`expires_at`、`waiting`、`retry_at`）；
- 单调计数（`epoch`、`revision`、`attempts`、`generation`）；
- 多个字段的组合（`status + owner + epoch` 才是“谁在写”）。

这些组合的合法区域没有类型系统保护，只能靠不变量。TLA+ 的价值是：**把所有交错、崩溃、重放、重连都枚举一遍**，把“我以为不会发生”的迁移变成一条可读的反例轨迹。

## 目录

```
docs/rust/formal-verification/
├── README.md                     # 本文件
├── IMPLICIT_STATE_MACHINES.md    # 全量隐式状态机清单（状态/命令/迁移/隐式假设）
├── FINDINGS.md                   # TLC 证伪结果、反例轨迹、代码对照与建议
├── run-tlc.ps1                   # 一键下载 TLC 并跑全部模型
└── specs/
    ├── DurableTurn.tla / .cfg            # 核心：turn 生命周期 + 控制命令 + 租约 + 恢复 + 工具结算
    ├── DurableTurnFindings.cfg           # 回归：cancel 优先于 pause/resume（已修复）
    ├── DurableTurnWaiting.cfg            # 回归：Waiting 必须有唤醒见证（已修复）
    ├── ExecutionLedger.tla / .cfg        # admit → publish(lease) → confirm / unknown
    ├── ExecutionLedgerFindings.cfg       # 回归：Pending 不可直接 Settled（已修复）
    ├── TeamBoard.tla / .cfg              # 团队任务 + 计划评审 + 依赖 + CAS
    ├── TeamBoardFindings.cfg             # 反例探针：计划与状态正交 / 非 lead 批准
    ├── TeamBoardApproved.cfg             # 反例探针：Done 无 Approved 计划
    ├── TeamBoardLead.cfg                 # 反例探针：批准者不是 lead
    ├── TeamBoardDone.cfg                 # 反例探针：complete_team 不检查任务
    ├── SubagentTask.tla / .cfg           # 子代理：Pending/Running/Interrupted/终态 + turn_lock + restore
    ├── SubagentTaskFindings.cfg          # 反例探针：Interrupted 被当终态 / Cancelled 但执行未结束
    ├── SkillCurator.tla / .cfg           # Active/Stale/Archived/Draft + pinned/draft 跳过
    ├── SkillCuratorFindings.cfg          # 反例探针：跳级 Archive
    ├── GracefulShutdown.tla / .cfg       # Running/ShuttingDown/Terminated + 请求登记 + 超时
    ├── GracefulShutdownFindings.cfg      # 回归：Terminated 后无 active（已修复）
    ├── AcpForwarder.tla / .cfg           # v2 bus attach/generation/retire + 帧投递
    ├── AcpForwarderFindings.cfg          # 反例探针：未退休旧 forwarder → 重复帧
    ├── AcpTurn.tla / .cfg                # ACP turn：cancel epoch / pause / close / toolRunning
    ├── AcpTurnImmediate.cfg              # 替代策略：cancel 立即结束
    └── AcpTurnFindings.cfg               # 语义探针：graceful cancel 不立即结束
```

## 运行

依赖：JDK 11+（本机用 GraalVM 24 验证）与 `tla2tools.jar`（TLC 2.19）。

```powershell
# 1) 一键跑全部（首次会自动下载 tla2tools.jar 到 %TEMP%）
.\run-tlc.ps1

# 2) 手动跑单个模型
$jar = Join-Path $env:TEMP 'tla2tools.jar'
java -XX:+UseParallelGC -cp $jar tlc2.TLC -config specs/DurableTurn.cfg specs/DurableTurn.tla

# 3) 跑探针：TeamBoard/SubagentTask/SkillCurator/AcpForwarder/AcpTurn 预期报 violated；
#    已修复的 DurableTurn/ExecutionLedger/GracefulShutdown 探针预期 PASS（回归）
java -XX:+UseParallelGC -cp $jar tlc2.TLC -config specs/DurableTurnFindings.cfg specs/DurableTurn.tla
```

注意：

- 同一个 spec 并发/同秒重复启动时，TLC 的默认元目录可能冲突；脚本统一用 `-metadir states/<name>`。
- 所有模型都加了 `Stutter` 或有限状态上界（`MaxEpoch`/`MaxTime`/`MaxAge`/`MaxFrames`/`MaxGen`），否则 `epoch`、`revision`、`age` 这类单调量会让状态空间无限。
- `revision` 被故意从 DurableTurn 模型里去掉：它只服务客户端的乐观并发，保留会让模型无限；对应的 `request_id`/`commit_id` 幂等在真实代码里由 digest 保证。

## 本轮验证结果

| 模型 | 主配置 | 探针 |
| --- | --- | --- |
| DurableTurn | ✅ PASS | ✅ PASS（回归：`CancelNeverRunning`、`WaitingNeedsWitness`） |
| ExecutionLedger | ✅ PASS | ✅ PASS（回归：`SettledImpliesDispatched`） |
| TeamBoard | ✅ PASS | ❌ `PlanImpliesInProgress`、`DoneHasApprovedPlan`、`ApproverIsLead`、`TeamDoneImpliesAllTerminal` |
| SubagentTask | ✅ PASS | ❌ `InterruptedIsTerminal`、`CancelledImpliesFinished`（按设计） |
| SkillCurator | ✅ PASS | ❌ `ArchivedImpliesVisitedStale` |
| GracefulShutdown | ✅ PASS | ✅ PASS（回归：`TerminatedNoActive`） |
| AcpForwarder | ✅ PASS | ❌ `NoDuplicates`（`BuggySpec`，历史缺陷，已修） |
| AcpTurn | ✅ PASS | ✅ PASS（`AcpTurnImmediate.cfg`，立即取消策略）/ ❌ `CancelEndsImmediately`（graceful 语义探针） |

“PASS”指该配置下**所有**不变式与性质都成立；“❌”不是模型写错，而是模型忠实复现了代码，从而把一条真实可达的异常迁移找出来。逐条分析见 `FINDINGS.md`。

### 2026-12-05 修复记录（F-01~F-08 代码 + F-10 建模）

| 项 | 代码 | 回归 |
| --- | --- | --- |
| F-01 取消优先于 pause/resume | `crates/agentscope-durable/src/backend/turn.rs` | `tests/turn_control_test.rs`（2 条） |
| F-02 统一唤醒见证 | `backend/model.rs`、`backend/commit.rs`、`backend/turn.rs` | `turn_control_test.rs`（pending tool 恢复仍 Running） |
| F-03 `finish` 状态守卫 | `crates/agentscope-durable/src/execution_store.rs` | `execution_store::tests`（Pending 拒绝 / Settled 幂等 / Unknown 对账） |
| F-08 关闭后拒绝注册 + 清理 active | `crates/agentscope-core/src/shutdown/mod.rs`、`middleware/graceful_shutdown.rs`、`agent/lifecycle.rs` | `harness_shutdown_test.rs`（注册被忽略 / 强制终止清空） |
| F-07 配置校验 | `crates/agentscope-harness/src/agent/skill/curator.rs` | `curator::tests`（反向窗口拒绝） |
| F-04 计划评审角色 + opt-in 门禁 | `agent/team/mod.rs` | `harness_team_test.rs`（非 lead 拒绝 / 默认不要求计划） |
| F-05 `complete_team` 文档化 | `agent/team/mod.rs`、`tool/team.rs` | 行为不变 |
| F-06 取消语义文档/API | `subagent/task/status.rs`、`tool/agent_spawn.rs` | 恢复任务输出按 `get_task_status()` 区分 `interrupted (resumable)` / `cancelled (execution may still be unwinding)` / `finished` / `still running` |
| F-10 ACP turn 建模 | `specs/AcpTurn.tla` | TLC 主配置/立即策略 PASS，graceful 探针命中 |

## 建模边界

这些模型故意不覆盖：

- durable 的 journal / checkpoint / compaction 字节级语义；
- `request_id` / `commit_id` 的 digest 幂等（模型用“不改变状态的 replay”抽象）；
- 网络分区与真实时钟（租约过期统一抽象成 `Crash` / `Tick`）；
- run / step / model-call 的内部字段（只保留对 turn 终态有影响的事实）；
- ACP 的 JSON-RPC 编解码与前端渲染。

换句话说：模型证明的是**状态迁移层**的性质，不是整个系统的功能正确性。对外部 I/O 的假设都写在对应 `.tla` 文件头部。

## 维护约定

1. 新增/修改一个带生命周期的枚举、lease、epoch 或 `bool` 阶段字段时，先问：
   - 它有哪些状态？
   - 哪些命令能让它迁移？每个迁移的守卫是什么？
   - 哪条不变式是“绝不能破”的？
2. 把守卫翻译进模型（保持顺序，尤其是 `derive_status` 这种“先检查后覆盖”的逻辑）。
3. 主 `.cfg` 只放**期望成立**的不变式；可疑假设单独放 `*Findings.cfg`，让 TLC 去证伪。
4. 先跑主配置确认没有回归，再跑探针确认漏洞仍然（或已经不再）可达。
5. 修复代码后，把对应的探针改成主配置里的不变式，防止回归。
