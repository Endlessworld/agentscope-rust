# Subagent 会话恢复（B / C / D 场景）

> 目标：会话被停止、客户端升级强杀进程、进程崩溃后重新加载会话时，**运行到一半的 subagent 自动续跑**，而不是当成失败重开。

## 1. 三类场景的语义

| 场景 | 触发 | 旧行为 | 新行为 |
|---|---|---|---|
| B 用户停止当前会话 | `cancel_and_wait` → `interrupt_session_tasks` | 子任务落 `Cancelled`（终态），不可续 | 子任务落 `Interrupted` + `resumable`，下次 load/resume 续跑 |
| C 客户端升级强杀 + 自动重启 | 旧进程消失，新进程 load/resume | 记录停 `Running`；load 时被判 `FAILED: executor lost`；v2 resume 不回放则卡片永远“运行中” | `settle_stranded` 落 `Interrupted`；load/resume 后自动重建并续跑，卡片先回 `running` |
| D 进程崩溃/被杀 | 同上 | 同上 | 同上 |

`Cancelled` 只留给“显式丢弃”：`task_cancel` 工具或对某个子代理卡片的取消（`request_cancel`）。

## 2. 状态机

```
Pending ──run──▶ Running ──ok──▶ Completed
                     │ └──────err──▶ Failed
                     │
                     ├─ 显式取消 ─────────▶ Cancelled（终态，不恢复）
                     └─ 停止/崩溃 ────────▶ Interrupted（非终态，可恢复）
Interrupted ──claim+restore──▶ Running ──▶ ...
```

- `TaskStatus::Interrupted`：`is_terminal() == false`，`is_resumable() == true`。
- `settle_stranded`（owner 心跳过期/文件缺失）写 `Interrupted` + `executor lost: …`，**不再**写 `Failed`，也不再进入完成投递。
- `Interrupted` 的卡片回放：`fold_replay_cards` 不再丢弃它；`_meta.interrupted = true` 让客户端显示“已中断”。

## 3. 持久化的“可恢复描述”

`TaskRecord` 新增（camelCase，全部 `#[serde(default)]`，向后兼容）：

| 字段 | 作用 |
|---|---|
| `prompt` | 本轮 turn 的原始 prompt；**没有它就不算可恢复**（旧记录因此天然跳过） |
| `label` / `model` | 恢复后的卡片保持原来的名字/模型 |
| `planMode` | 重建 prompt 时保持 plan 模式包装 |
| `turnSeq` | 每次 spawn/send/resume 自增，便于排查 |
| `resumable` | 是否允许恢复；显式取消会清零 |
| `resumeAttempts` | 被接管的次数，超过 `MAX_RESUME_ATTEMPTS=3` 不再自动重跑 |

`TaskRepository` 新增 API（默认实现保持内存仓库兼容）：

- `describe_task(ctx, session, task_id, TaskResumeSpec)`
- `list_resumable(ctx, session) -> Vec<TaskResume>`
- `claim_task(ctx, session, task_id) -> bool`（CAS + owner/租约校验 + `resume_attempts += 1`）
- `request_interrupt` / `interrupt_session_tasks`（停止但保留可恢复）

## 4. 子会话键：实例粒度

原来 `derive_child_session_id` = `{decl.name}@{parentSession}[#user]`，同一父会话下两个同类型子代理会**共用一个 journal**（串写、串读）。

现在 spawn 先铸造 `sub-<uuid>`，通过 `RuntimeContext.metadata[SUBAGENT_INSTANCE_KEY]` 传给工厂；`derive_child_session_id` 优先返回该实例 id。`agent_key` 仍是 `agent:<agentId>:<uuid>`，`parse_agent_key` 反推 `sub-<uuid>`。

兼容：`TaskRecord.prompt == None` 的旧记录在 revive 时**不使用**实例 id（继续旧派生），避免升级后重建的子代理丢掉已有对话。

## 5. 恢复编排

```
session/load | session/resume (v1 & v2, 含无 replay 的 v2 resume)
        │
        ├─ replay（若请求）: transcript + 终态/Interrupted 卡片
        └─ AcpAgentSession::restore_subagents()
              └─ HarnessAgent::restore_subagents(ctx)
                    └─ AgentSpawnTool::restore_stalled(ctx)
                          for record in list_resumable:
                            claim_task  ──失败──▶ 跳过（别的活进程拥有 / 已终结）
                            revive_inner(claimed=true) ──▶ 重建 agent + hook.on_child_ready + turn_lock
                            prompt = Pending ? 原 prompt : RESUME_PROMPT（“继续”，不重放已完成工具）
                            put_task(同一 task_id) + describe_task(保留描述)
                            ▶ 事件经既有 subagent sink 回客户端；ACP 额外推 subagent_running
```

- **幂等**：同一 `task_id` 复用；`claim_task` 的 CAS 保证多进程只有一个接管；本地已有运行中的句柄时拒绝接管。
- **半途日志**：`run_child_turn_work` 已有的 `SubagentSessionRepair`（`abandon_turn` / `settle_uncertain_tool_outcomes`）把未知工具结果记成 `interrupted`，然后重放一次 prompt。恢复提示明确要求“不要重复已完成工作、先验证外部副作用”。
- **父会话续跑**：恢复出的子代理完成后，`TaskCompletionCallback` 往消息总线推 inbox hint + wakeup；ACP 的 `spawn_wakeup_loop` 会跑一个 wakeup turn，中间件把结果作为 `<system-reminder>` 交给父代理，对话自然继续。

## 6. 客户端

- `_meta.interrupted` → 新状态 `interrupted`（“已中断”）；`running` 到达时清除该标记。
- 刷新后 `adoptChildSessions` + `session/status` 对活着的子代理返回 `open`，卡片保持运行中；恢复推 `running` 后立即解除冻结。

## 7. 测试

- `crates/agentscope-harness/src/agent/subagent/task/workspace.rs`
  - `a_record_whose_owner_is_gone_is_settled_as_interrupted`
  - `a_described_record_is_a_resume_candidate_until_it_is_claimed`
- `crates/agentscope-harness/src/tool/agent_spawn.rs`
  - `the_child_session_is_derived_from_the_instance_id`
  - `a_crashed_subagent_turn_is_restored_after_a_restart`（同 task_id、同 child session、二次恢复幂等）
- `crates/agentscope-extensions-acp/src/session.rs`
  - `an_interrupted_task_is_replayed_as_interrupted`

## 8. 已知限制

- 升级前写下的记录（无 `prompt`）不会被自动恢复；它们仍可被模型 `agent_send` 手动唤醒。
- 恢复预算（3 次）用尽后记录保持 `Interrupted`，需人工/模型介入。
- 恢复发生在 `load`/`resume` 之后；纯 v2 `resume` 不带 `replay_from` 时也会恢复，但历史卡片要等下一次要求回放。
- 父 turn 本身的自动续跑依赖 wakeup 链路（子代理产出了结果才唤醒）；一个没有子代理的“半截父 turn”仍需要用户再发一条消息。
