# DURABLE 迁移执行历史（归档）

> 本文件是 [`../DURABLE__GAP_TRACKER.md`](../DURABLE__GAP_TRACKER.md) 的执行历史归档。
> **现行状态以 tracker 为准**；本文件只读取证。
> 最近归档：2026-12-04（#4443 可恢复执行收口 / #4522 单写者运行时 / #4468 session fork）。

## A. 批次 #4443 / #4522 / #4468 核证与迁移口径（2026-12-04）

# #4443 / #4522 / #4468 —— 迁移口径

> 核实日期 2026-12-04。结论口径见 inventory。Java 证据用 `git show <sha>` 后当前树的行号（`git show <sha>:<path>` 可逐行核对）。

## 1. #4443 可恢复 agent 执行收口

`5ef06fab9`（119 文件，+15145/−1331）。

### Java 变更（要点）
- core：`ThreadRecovery`/`JournalProjection`/`InvocationRecorder` 让「未知工具结果」可恢复；`ToolResultBlock` 补未知语义。
- runtime：新增 `CommittedEventOutbox`（提交事件外发：游标 + 租约 + 重试，`CommittedEventOutbox.java:82 capture` / `:102 deliver`）、`LivePreviewState`（抑制已被提交消息/工具终态覆盖的预览）、`TurnScheduler`/`TurnSignal`/`TurnDispatch`/`TurnSchedulingStatistics`（把「何时调度 turn」抽成可替换策略）。
- `SessionBackend` 扩面：`turnProgress`（`SessionBackend.java:210`）、`toolExecution`（`:428`）、`toolOutput` 与用户控制 `editQueuedInput`/`convertQueuedToSteer`/`cancelActiveTurns`（`DurableOperations.java:122/132/192`）。
- adapter：`ToolHookJournal`（工具钩子决策作为不可变事实入 journal）、`NativeToolReconciliation`（宿主授权的外部核对，走 privileged signal）、`AgentScopeToolHooks`；另加 Claude Code 会话适配器（`ClaudeSessionEvents/Handler/EventHistory`）、`DurableWebhookPublisher`、`RedisLiveEvents`。
- protocol `schema.json` +1391 行：`turnProgress`、`verificationView`、`toolExecutionView`、`toolOutputView`、`webhookNotification`、`jobView` 等。

### Rust 现状（文件:行）
- 未知结果不可自动重试：`crates/agentscope-durable/src/execution_store.rs:1-13`（Admit→Publish(租约)→Confirm，租约失效判 `Unknown` 且永不自动重发）；`types/execution.rs:150 ExecutionResult{succeeded/unknown/missing}`；`execution.rs:313 ExecutionReconciliation{request_id,evidence_ref,result}` + `:320 validate`；`crates/agentscope-durable-adapter-agentscope/src/harness_adapter.rs:97 STRANDED_RECONCILE_REASON`、`:189`；契约断言 `crates/agentscope-durable/tests/backend_contract.rs:294`。
- 恢复：`crates/agentscope-core/src/journal/recovery.rs`（687 行）已存在。
- schema 覆盖：`crates/agentscope-durable/schema/durable.v1.json:220 turnProgress`、`:246 verificationView`、`:6350 toolExecutionView`、`:8566 user_getTurnProgressRequest`。
- 工具输出分页缺失：`SessionBackend` 有 `execution()`（`session_backend.rs:177`），**无** `tool_output`/`turn_progress`；schema 亦缺 `toolOutputView`/`backend_toolOutput*`/`user_toolOutput*`（与该提交的 Java schema 做 `$defs` 差集，only-in-java 恰为这 5 个）。`types/execution.rs:339 OutputPage` 目前只被预览用（`preview.rs:24`）。
- 提交事件外发：`crates/agentscope-core/src/journal/export.rs:80 JournalExporter`（持久 outbox cursor、批量推进、sink 按事件 id 去重）+ `:34 accept_for(session)`；无 lease/dueAt/退避。
- 预览：`crates/agentscope-durable/src/preview.rs:3-6` 明确 preview 展示用、永不入 ledger/journal；无 `LivePreviewState` 式去重（Rust 的 live 通道只有 `session_push.rs:37 CommittedLog`「log moved」帧，不推 delta）。
- 工具钩子事实：`rg "tool/hook|ToolHook" crates` 零命中。
- 调度策略：无 `TurnScheduler`/`TurnSchedulingStatistics`；由 `durable/src/runtime.rs:431 scan` / `:445 scan_with` + `durable-worker/src/resident.rs:37 ResidentRunner` 承担。
- Claude 适配器 / `DurableWebhookPublisher` / `RedisLiveEvents`：Rust 只有 `agentscope-durable-adapter-agentscope`，三者均无对应模块。

### 结论 + 证据
- 未知结果可恢复 + 显式核对：**已等价**（`execution_store.rs:5-13`、`types/execution.rs:313`）。
- 提交事件外发：**仍有缺口**（无租约/退避：单宿主可行，多宿主共用订阅会重复投递）。
- 工具输出分页 API：**仍有缺口**（schema 与 backend 方法都缺）。
- 工具钩子决策 journal：**仍有缺口**（恢复后 middleware 会重新求值而非复读事实）。
- `LivePreviewState` / `RedisLiveEvents` / Claude adapter / Webhook publisher：**不适用 / 设计决定**（Rust 无 live delta 通道，也无 Claude Code 外部会话适配；外发由宿主在 `JournalExportSink` 上自实现）。
- `ToolResultBlock` 未知态与 core 消息的对应：**待复核**（`crates/agentscope-core/src/message/block.rs:22 ToolResultState{Success,Error,Interrupted,Denied,Suspended,Running}` 无 `Unknown`）。

### 若缺口的迁移步骤（1-3 步）
1. 工具输出分页：schema 补 `toolOutputView`/`backend_toolOutput*`/`user_toolOutput*`；`SessionBackend` 加默认 `tool_output(thread, execution_id, offset, len) -> OutputPage`（复用 `types/execution.rs:339`），在 `durable/src/backend/tools.rs` 按 execution 记录分片读取。
2. 钩子决策事实：在 `harness_adapter.rs` 的原生工具落账点（挨着 `tool_facts.rs:102` 的意图）记录 `tool/hook`（版本 + 源摘要 + 决策/规范化输出），恢复时按事实复用。
3. 外发租约：`JournalExporter` 的藤标加 `lease_until`/`due_at`/retry delay（对齐 `CommittedEventOutbox.java:82`），使多宿主共用一个订阅幂等。

## 2. #4522 单写者运行时 + 最终契约

`a8b1b2d66`（约 120 文件）。

### Java 变更（要点）
- core journal：`InvocationRecorder` 异步提交（延迟 flush、启动缓冲、在 commit worker 上 flush）、`JournalSchedulers`；新增 `ReactorNettyHttpTransport`（435 行）与 transport 配置项。
- adapter：`AgentScopeExecutionHost` 重写（814 行）为单写者，新增 `blockingPreparation`/`measurePreparation`/`schedulePreparation`（`PreparationScheduler` 给 Reactor boundedElastic 线程打标）、`deferInvocationStart`、`checkQueuedReply`。
- runtime：`ExecutionThreads`、`InvocationRecords`、`ModelExecutionStore`/`TransactionalModelExecutionStore`、`ModelExecutions`、`ModelReplyProtocol`、`SessionEventCursor/Stream/Subscription`、`store/ModelOutputStore`+`ObjectModelOutputStore`。
- 契约：新增 `UserApiContract`（496 行）、`SessionBackendContract` +373 行。

### Rust 现状（文件:行）
- 单写者：`durable/src/types/turn.rs:196`（claim = 单写者槽位，`epoch` 为 fencing token）；`runtime.rs:4`（tick 先 claim 再推进）；`adapter-agentscope/src/backend_thread_journal.rs:5`（journal 写入同 claim）；`tests/session_test.rs:345 neither_a_suspend_nor_a_cancel_lets_a_stale_writer_write`。
- 排队模型调用 + 同事务记账：`adapter-agentscope/src/model_facts.rs:8-11`（由 `model/dispatch`/`model/end` 在**同一**提交里派生 ModelCallChange）；`durable-worker/src/queued_executor.rs:42`（发布租约与对账）。
- 提交路径：`core/journal/recorder.rs:1366 flush`、`:2775 commit` 均为 async-await（tokio），无独立提交线程池、无 startup 缓冲（`rg defer_flush` 零命中）。
- 最终契约：`durable/tests/backend_contract.rs`（408 行）、`tests/session_test.rs:475 the_facade_exposes_the_views_a_host_drives`、`:117 a_steer_reaches_the_turn_the_writer_holds`。
- 控制面：`types/turn.rs:256 ControlKind{Steer,Inject,Withdraw,Cancel,Respond,Pause,Resume,Signal}`；schema 已声明 `user_controlRequest`（`durable.v1.json:8642`），但 `editQueuedInput`/`convertQueuedToSteer`/`cancelActiveTurns` 在 Rust 源码无实现（`rg` 零命中）；`lease_control`/`pending_inputs`/`thread_result` 同样零命中。
- 缺失面：`backend_leaseControl`、`pendingInputs`、`threadResultDelivery`、`resourceSnapshot` 的 schema 定义已在 Rust 内（341 个 `$defs` ⊃ Java 331），但对应 backend 方法多数未接线（**待复核**逐个核对）。

### 结论 + 证据
- 单写者运行时（租约 + epoch + 每线程唯一写者）：**已等价**（`types/turn.rs:196`、`runtime.rs:4`、`backend_thread_journal.rs:5`）。
- 排队模型调用 + 同事务模型事实：**已落地**（`model_facts.rs:8-11`、`queued_executor.rs:42`）。
- 异步提交 / 启动缓冲：**设计决定**（Rust 在 tokio 上 await，不需要 Reactor 提交线程池；`PreparationTiming` 为 JFR 专有）。
- `ReactorNettyHttpTransport`：**不适用**（Rust 侧用 reqwest，在 `agentscope-extensions-model`）。
- 「最终契约」以 Java 类名形式：**已等价**（由 Rust 集成测试集覆盖，无同名契约类型）。
- 用户控制三操作：**仍有缺口**（schema 已写、实现缺）。

### 若缺口的迁移步骤（1-3 步）
1. `ControlKind` 加 `EditQueuedInput`/`ConvertQueuedToSteer`，在 `durable/src/backend/turn.rs` 的 control 分支实现（编辑仅限尚未开始的 queued turn；转 steer 需活动 turn），并落 `CommandReceipt`（`:283`）。
2. `cancelActiveTurns`：`runtime.rs` 加 `cancel_active_turns(thread)`，遍历 queued+active turn 复用 `bind` 现有 `cancel`（`:639`）语义并返回聚合结果。
3. （可选）补 `backend_leaseControl`（renew / pendingInputs），供 HTTP 多副本宿主续租。

## 3. #4468 原子 session fork + RocketMQ 拓扑

`28c8a6a5c`（29 文件，+754/−226）。

### Java 变更（要点）
- `DurableThread.forkSession(position, SessionKey, requestId)`（`DurableThread.java:211`）→ `DurableOperations` 的 `forkSession` 操作（`:236-250`）：目标为 `SessionKey`，内部取 `ThreadKey(target,"main")`，并禁止 fork 到自身 session。
- `TransactionalSessionBackend.restore` 增 `createSession` 语义（`:4681-4695`）：目标 session 不存在就在**同一个 store 事务**里 `createState`（`:893`）再写 checkpoint 与 receipt；已存在且非同一 receipt → CONFLICT。
- 新增 `RocketMqTopology`（97 行）：`turns()` 给出 dispatch/signal/owner 三组 LiteTopic 与三个 consumer group（`:88-96`），`route()` 给出 commands/controls/updates（`:99`）；删除旧的 `RocketMqTurnTopology`/`RocketMqExecutionTopology`。
- schema 增 `user_forkSessionRequest/Response`。

### Rust 现状（文件:行）—— session 级 fork 已落地
- ACP 入口：`crates/agentscope-extensions-acp/src/v2/mod.rs:725` 注册 `ForkSessionRequest`→`:728` 要求源会话已加载（未加载即 `session_not_found`）→`:735` 拒绝前台仍在跑的会话→`:767` `source.fork_into(&new_id, &new_id)`→`:770` 在新 id 建会话并继承源 prompt / additional_directories / mcp→`:791` 注册并挂新 client。能力通告与客户端能力联合协商在 `coding_agent.rs:567-569`。
- ACP→durable 桥：`crates/agentscope-extensions-acp/src/session.rs:1309 fork_into`；`:1310-1311` 注释明确「fork 走 backend 不走 live runtime，不继承 lease/projection/在飞 run」；`:1322-1327` 取源线程 binding（fork 后的会话必须沿用源 checkpoint 的 harness / definition / state 版本）；`:1330 runtime.fork_session(...)`。
- durable 语义：`crates/agentscope-durable/src/runtime.rs:182 fork_session`（`:188` 拒绝 fork 到自身；`:194` 源 session 必须存在；`:196 ensure_session`；分页遍历源线程 `:198-215`）、`:220 fork_thread_into`（复制 checkpoint 并**重编号**复制 core journal `:262` 起，使目标 seq 连编；源线程无 checkpoint → 建空线程 `:231-239`；目标线程已存在则保留，幂等 `:245-256`）。
- 委托侧同源实现：`durable/src/delegation.rs:34 fork_thread`（父 checkpoint 作子线程基线，幂等）。
- 契约：`schema/durable.v1.json:9125 user_forkRequest`、`:9192 user_forkSessionRequest`（Rust 已收录）。

### 结论 + 证据
- session 级 fork：**已落地**（ACP 端到端 + durable：新会话身份、沿用源 binding、不继承在飞状态、重试幂等、journal 一并复制）。
- 「原子性」差异：**设计决定**——Java 用一个 store 事务 + receipt 拒绝重复 fork（`TransactionalSessionBackend.java:4681-4695`）；Rust 用 `ensure_session` + 逐线程幂等复制（`runtime.rs:182-269`），中断后重试补齐剩余线程，但并发两个 fork 到同一 id 不会报 CONFLICT 而是共用结果。建议保留并写进契约说明，不补事务。
- RocketMQ turn 拓扑：**仍有缺口（broker 专有）**。Rust `crates/agentscope-durable-rocketmq` 只有：执行事件路由 `route.rs:44`（topic=namespace slug+digest、tag=session）、Hands 三 topic `hands_route.rs:18/23/28`（req/reply/wakeup）、`worker.rs:21 RocketMqWorker`（请求分区→本地执行→回复，ledger 去重）、`wakeups.rs:5`（outbox 刷出）。**无** turn dispatch/signal/owner 三组 LiteTopic，也无 `TurnScheduler` 的 broker 版；单宿主调度由 `ResidentRunner` 轮询 `runtime.scan` 承担。

### 若缺口的迁移步骤（1-3 步）
1. 新增 `crates/agentscope-durable-rocketmq/src/topology.rs`：`turn_topics(namespace)` 与 `execution_route(namespace, executor)` 两组名字生成（对齐 `RocketMqTopology.java:88/99`），并加 `[A-Za-z0-9_-]+` 校验。
2. 若确需多宿主 turn 调度：把 `runtime.scan` 的候选投到 `-turn-signal`，宿主订阅 `-turn-dispatch` 后 `claim`（租约已有），owner 定向唤醒走 `-turn-owner`；不新增第二套真相源。

## 汇总

| 提交 | 结论 | 缺口数 | 建议优先级 |
| --- | --- | --- | --- |
| #4443 | 可恢复执行主体已等价；外发租约 / 工具输出分页 / 钩子事实缺 | 3 | P2 |
| #4522 | 单写者 + 排队模型已等价；用户控制面三操作缺 | 1（3 子项） | P1 |
| #4468 | session fork 已落地；RocketMQ turn 拓扑缺（broker 专有） | 1 | P3 / 待裁定 |

## 批次建议

第一批（P1，pure durable，不触 ACP/HTTP 代码）：
1. `#4522` 控制面三操作（`editQueuedInput` / `convertQueuedToSteer` / `cancelActiveTurns`）——schema 已声明，只补 `backend/turn.rs` + `runtime.rs` + 测试。
2. `#4443` 工具输出分页（schema 5 个 defs + `SessionBackend::tool_output` + `backend/tools.rs`）——ACP/HTTP 的 `toolOutput` 端到端依赖它。

第二批（P2）：
3. `#4443` 工具钩子决策 journal（`ToolHookJournal` 等价）：恢复时不重新求值，而读事实。
4. `#4443` `JournalExporter` 藤标加租约/退避（CommittedEventOutbox 等价）——**仅在多宿主外发需求确认后做**，否则引入找不到消费方的复杂度。

第三批（P3 / 待裁定）：
5. RocketMQ turn topology + 多宿主 turn 调度（需裁定是否引入第二套调度真相源）。
6. Claude Code 会话适配器 + `DurableWebhookPublisher` + `RedisLiveEvents`：需裁定是否支持外部 Claude 会话与跨进程 live delta；Rust 当前只有 agentscope 适配器和「log-moved」推送，判**不适用**到裁定为止。

## B. P2 核证：工具钩子决策 journal（2026-12-04）

# #4443 P2 核证：工具钩子决策 journal 不是可直接搬运的缺口

> 核实日期 2026-12-04。对象：`docs/migrations/extensions/migration-batch4/4443-4522-4468.md` 第 1 节「若缺口的迁移步骤 2 / 第二批 P2-3」。

## 结论

`ToolHookJournal` **不是一个可单独搬运的持久化缺口**：它依赖一套 Rust 目前不存在的工具钩子扩展点
（Java 的 `AgentScopeToolHooks`：policies / normalizers / version / timeout）。没有钩子就没有
「决策」可冻结，先做事实层只会得到没有生产者的推测代码。

## 证据

- Rust：`rg -n "normaliz|tool_policy|ToolPolicy|hook|ToolPlan" crates/agentscope-durable crates/agentscope-durable-adapter-agentscope crates/agentscope-core/src/agent -g '*.rs'`
  只命中无关的 `normalize_agent_id`；durable 适配器的工具路径只有 `with_tool_catalog` / `external_tools` /
  `ExecutionResult`（`harness_adapter.rs:142/243/961`），没有 policy/normalizer 概念。
- Java：`…\durable-adapter-harness-agentscope\src\main\java\io\agentscope\durable\agentscope\ToolHookJournal.java`
  （`PolicyFact{callId,toolName,version,sourceDigest,arguments,effect}`、`ResultFact{executionId,version,sourceDigest,output}`、
  `prepare`/`normalize`/`normalizeRecovered`），另需 `AgentScopeToolHooks`（policies/normalizers/timeout）与本提交新增的
  `DurableEventSchemas.TOOL_POLICY` / `TOOL_NORMALIZED` 事件类型。
- Rust 侧既没有这套钩子 API，也没有 `tool/policy` / `tool/normalized` 事件词汇。

## 两条路（需裁定）

1. **先建扩展点**：在 adapter 增加 `ToolHookPolicy` / `ToolResultNormalizer`（+ version/timeout），
   决策与规范化输出以 `tool/policy` / `tool/normalized` 事实入 native journal；恢复时按
   `(callId | executionId + sourceDigest)` 复读，源摘要不一致即 CONFLICT。工作量≈Java 700+ 行，
   且新增公开 ABI。
2. **不建钩子**：Rust 的工具决策目前只有「本地执行 / 外部挂起 / provider 端工具」三类，
   已由 `tool/requested`→`tool/dispatch`→`tool/result` 三个事实完整覆盖；引入可插拔钩子没有真实消费者，
   判 **不适用** 直到出现需要宿主策略的接入方。

推荐 2（与 `#4399` 主题 2「不迁 `onAgentEvent`」的判定标准一致：没有消费者就不扩 ABI）。

## 同时待裁定的 P2-4

`JournalExporter` 加 `lease_until` / `due_at` / 退避（对齐 `CommittedEventOutbox`）只在**多宿主共用同一个
外发订阅**时才需要；单宿主下现有「持久游标 + sink 按事件 id 去重」已足够，先加租约只会引入找不到
消费方的复杂度。

## C. P3 裁定方向（2026-12-04）

# #4443 / #4468 P3 裁定方向

> 核实日期 2026-12-04。对象：`4443-4522-4468.md` 的「第三批（P3 / 待裁定）」。
> 每条给：Java 做什么 / Rust 现状（证据）/ 不做的后果 / 做的成本与前置 / 触发条件 / 结论。

## 统一判定标准（先定尺子）

1. **是否有真实消费者**：没有接入方就不扩 ABI（同 #4399 主题 2 不迁 `onAgentEvent`、P2 工具钩子的判定）。
2. **是否引入第二套真相源**：turn 状态、事件、工具结果只能有一份权威记录（store / native journal）。
3. **是否可复用既有端口**：`SessionBackend`（backend 面）、`JournalExportSink`（外发）、`SessionEventPush`（live 通知）、`Sandbox`（执行）。能挂在端口上就不新建并行路径。

## P3-1 RocketMQ turn 拓扑（dispatch / signal / owner）

- **Java**：`RocketMqTopology.turns()` 给出三组 LiteTopic 与三个 consumer group（`RocketMqTopology.java:88-96`），`route()` 给 commands/controls/updates（`:99`）；配合 `TurnScheduler` 把「何时调度 turn」变成可替换策略。
- **Rust 现状**：`crates/agentscope-durable-rocketmq` 只有执行事件路由（`route.rs:38 route(session)`，topic=namespace slug+digest、tag=session）、Hands 三 topic（`hands_route.rs:15/20/25` req/reply/wakeup）、`worker.rs`（请求分区→本地执行→回复，ledger 去重）、`wakeups.rs`（outbox 刷出）。调度由 `runtime.rs:464 scan` / `:478 scan_with` + `durable-worker/src/resident.rs:38 ResidentRunner` 轮询，配合 `types/turn.rs` 的 claim（单写者 + `epoch` fencing）互斥。
- **不做的后果**：**功能没有缺口**。多宿主时每个宿主都轮询 scan，正确性由 claim 租约保证（重复投递天然幂等），代价是 N 个宿主每 tick 扫全表 + 唤醒风暴。
- **若做**：三组 topic 只做**唤醒与分流**，真相仍是 turn 记录 + 租约：`scan` 候选 → `-turn-signal`；宿主订阅 `-turn-dispatch` 后照旧 `claim`（租约仍是唯一互斥点）；owner 定向唤醒走 `-turn-owner`。
- **成本/前置**：拓扑命名与校验（`[A-Za-z0-9_-]+`）、发布订阅接线、consumer group 语义、测试需 broker 或 `dyn_broker` mock；前置是**多宿主部署真实存在**。
- **触发条件**：多宿主部署且 scan 成本/唤醒风暴成为可观测瓶颈，或需要 owner 定向唤醒。
- **结论：暂缓**（不引入），把触发条件写入契约说明。

## P3-2 Claude Code 会话适配器

- **Java**：`ClaudeSessionEvents/Handler/EventHistory` 把外部 Claude Code 会话的事件历史接进 durable journal，使其可恢复、可观察。
- **Rust 现状**：无对应模块；但 ACP 已支持外部 agent 通过协议接入（`crates/agentscope-extensions-acp`，含 `ForkSessionRequest`、能力协商、`session.rs` 的 durable 桥）。Claude Code 若以 ACP 客户端身份接入，**不需要专用适配器**。
- **不做的后果**：不支持「非 ACP 的 Claude Code 原生会话历史」导入/恢复；ACP 路径已覆盖主流用法。
- **若做**：新增 `agentscope-durable-adapter-claude`，把外部事件映射成 `message` / `tool/requested|dispatch|result` 事实；事件模型差异大，且要定义「外部会话的所有权」与 `owner_instance_id` 语义。
- **触发条件**：明确要求 durable 里恢复 Claude Code 原生（非 ACP）会话。
- **结论：不适用**（直到触发）。

## P3-3 `DurableWebhookPublisher`

- **Java**：把提交事件（`webhookNotification`）推给外部 HTTP 订阅方，带游标/重试。
- **Rust 现状**：端口已存在 —— `core/src/journal/export.rs:23 JournalExportSink` + `:81 JournalExporter`（持久 outbox cursor、按 sink 名 key、批量推进、`accept` 成功后才前进游标）。**没有** HTTP sink 实现，也**没有**租约/退避（P2-4）。
- **不做的后果**：宿主需要自建一个 sink（几十行：POST + 签名 + 重试）就能拿到同样能力；单宿主下现机制已够。
- **若做**：实现 `HttpWebhookSink`（POST + HMAC 签名 + 指数退避），并复用 P2-4 的 `lease_until`/`due_at`；否则多宿主共用一个订阅会重复投递。
- **触发条件**：需要平台内置 webhook 投递（而非宿主自建），**且**多宿主共用订阅（P2-4 同一裁定）。
- **结论：不适用（由宿主实现 sink）**；与 P2-4 捆绑裁定。

## P3-4 `RedisLiveEvents`

- **Java**：跨进程 live delta 通道（Redis pub/sub），把运行中的增量事件推给任意宿主。
- **Rust 现状**：live 通道只有 `session_push.rs:34 CommittedLog`（“log moved” 帧：读者据此去读**已提交**事件），**不推 delta**；`preview.rs` 明确 preview 只用于展示、永不入 ledger/journal。`SessionEventPush` 是既有端口。
- **不做的后果**：读者要自己按 cursor 拉已提交事件（本就是当前契约）；代价是多一次读，收益是不存在第二套事件真相源、也不会出现「delta 与 journal 不一致」。
- **若做**：在 `SessionEventPush` 后加 Redis 实现，**仍只传 “log moved”（+ 可选 preview 帧）**；任何 delta 都只能作为展示层，不得成为恢复来源。
- **触发条件**：需要跨进程实时渲染 token 级增量，且接受由 reader 去重/丢弃。
- **结论：不适用**（当前设计就是「提交后通知 + 读者自取」）。

## 汇总

| 项 | 结论 | 触发条件 | 若做的最小第一步 |
| --- | --- | --- | --- |
| P3-1 turn 拓扑 | 暂缓 | 多宿主 + scan/唤醒成为瓶颈 | `topology.rs` 三组名字生成 + `scan` 投递 signal，claim 不变 |
| P3-2 Claude 适配器 | 不适用 | 需恢复非 ACP 的 Claude 原生会话 | 先定所有权/`owner_instance_id` 语义 |
| P3-3 Webhook publisher | 不适用（宿主自建） | 需内置投递且多宿主共用订阅 | `HttpWebhookSink` + P2-4 租约 |
| P3-4 Redis live | 不适用 | 需跨进程 token 级增量 | `SessionEventPush` 的 Redis 实现，只传 log-moved |

**总体建议**：P3 四项都停在「文档化触发条件」；真要动，先动 P2-4（多宿主外发确认后），因为它是 P3-3 的前置。

## 2026-12-23 第六批迁移（batch6）

### DURABLE-20：`DurableWorkspaceStore`（Java `bd308edb1` B2/C2，无落点）

- **改动位置**：无（Rust 无 Durable workspace store）。
- **说明**：Java `bd308edb1` 的 `DurableWorkspaceStore::getMany` / `listKeys` / `requiresLegacyFilesystemReplay` 与 legacy replay 路径在 Rust 无对应类型与路径。
- **状态**：设计决定（不迁移）/ 无落点（待将来 Durable workspace store 迁移时再评估）；已在 tracker §3.3 登记 DURABLE-20。
- **测试/验证**：无代码改动，无需执行。
- **差异/简化**：Rust 现行架构无 Durable workspace store，暂不立项。

## 2026-12-31 第九批迁移（batch9）

范围：Java `3699806a2..a8713fc79`。durable 侧条目 DURABLE-21/22/23。

- **DURABLE-21**（`a6b7e7028`，#5257，无落点/设计决定）：Java `DurableWorkspaceStore.putIfVersion(requestId, …)` 以已提交 receipt 重放条件工作区写（先查 receipt 再上传、上传后再校验版本）；Rust 无 Durable workspace store（沿用 DURABLE-20 口径）。
- **DURABLE-22**（`c3c6ae547`，#4596，无落点/设计决定）：Java durable AG-UI 适配器用已提交 interrupt 关闭 run（`DurableAguiEventAdapter`，配套 `protocol/schema.json` 变更）；Rust 无 durable AG-UI 适配器 crate。
- **DURABLE-23**（`410b3c5ab`，#5124，无落点/等价）：Java `JdbcRecordStore` 把 PostgreSQL 快照的 `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY` 移入事务内（原在 `setAutoCommit(false)` 前设置连接级属性，污染池化连接）；Rust `crates/agentscope-durable-jdbc` 的 `PostgresStore` 只实现 `RecordStore`（事务内 `SELECT … FOR UPDATE` + CAS bump），无只读快照事务路径，缺陷路径不存在。

- **测试/验证**：无代码改动，无需执行。

## 2027-01-01 裁定：DURABLE-13 / DURABLE-14（仅文档）

- **DURABLE-13（Durable → AG-UI 事件适配器）→ 设计决定（不迁移）**。Rust 现状核实：AG-UI 适配器 `crates/agentscope-extensions-agui/src/adapter/agent_adapter.rs` 直接消费 `ReActAgent`/`HarnessAgent` 的 `stream_events`（`AgentEvent` 流），AG-UI 宿主不经 durable 事件流取数；durable 侧 live 通道仅 `session_push.rs::CommittedLog`（log-moved，无 delta），`rg -n 'SessionEventPush|SessionEventWatch|CommittedLog' crates` 仅命中 `agentscope-durable` 自身（`lib.rs:53` 再导出、`session_backend.rs:62` 默认 `None`），**无跨层消费者、无互操作需求证据**；Java `SessionStreamEvent::{Committed, PreviewStarted, EventDelta}` 三件套在 Rust 无对应类型。未来出现「AG-UI 宿主从 durable 事件流做有状态映射（preview↔committed 去重对齐）」需求时独立立项。
- **DURABLE-14（跨语言契约向量 + 公共交互契约文档）→ 保持待办，独立立项（P2），不纳入本轮**。需 Java 侧生成资产（`schema.json`/`vectors.json`/`projection-vector.json`/`user-workflows.json`/`public-interaction-contract.md`），本仓无源资产，无法凭空生成等价夹具；现有 `docs/schema/` 15 份 + `verify.ps1` 只覆盖记录格式自检。此前 tracker §4.2 第 1 条把 DURABLE-14 记为「设计决定（不迁移）」的 2026-12-15 口径**作废**。
- **测试/验证**：无代码改动，未跑 cargo。

## 2027-01-01 DURABLE-19 收尾：`recover_one` 接入 `settle_stranded`

- **DURABLE-19**：`harness_adapter.rs` 新增 `recover_native`（`AgentScopeHarnessAdapter::settle_stranded` 先调 native recovery，未证明的调用再回退 `settle_uncertain_tool_outcomes` 记为 interrupted）；`execute` 提前构建 agent 以供 SAFE replay 走 agent toolkit；`Replay::Safe` 重放经 `toolkit.call_tool`（工具缺失/external/重放失败 → 不结算，留 interrupted）；`Replay::Never` 只调宿主 `EvidenceLookup`（hint 传空串）；`tool/dispatch` 无 arguments 时 input 从 `tool/requested` 回填；同 id 多次 dispatch 取最后一次。
- **测试**：`crates/agentscope-durable-adapter-agentscope/tests/harness_adapter_test.rs` 新增 `a_safe_dispatch_is_replayed_and_reconciled_before_the_retry_runs`、`a_never_dispatch_reconciles_the_lookup_evidence_without_replaying`、`a_never_dispatch_without_evidence_stays_unknown_and_never_replays`、`a_mixed_batch_replays_the_safe_call_and_interrupts_the_unproven_one`。
- **验证（2027-01-01，主线程）**：`cargo test -p agentscope-durable-adapter-agentscope -j 2 --no-fail-fast --config 'http.proxy=""'` → 全目标绿（`--test harness_adapter_test` **19 passed**；lib 32，其余目标 4/5/1/12/2/1/1/6/4/11/8/1）。同步修复（仅测试文件 `tests/harness_adapter_test.rs`，源码未改）：①`strand_a_dispatched_tool` / `strand_dispatched_calls` 种子原用 `AgentState::default()`（无 assistant tool_use），reconcile 追加的 `tool/result` 被 core 剪掉 → 新增 `stranded_state(call_ids)` 种 user + assistant tool_use；②seed 采集 `Msg::text_content` 改为 `seen_text`（text + tool_result 文本）；③`a_retry_settles_the_tool_call_the_failed_attempt_left_unanswered` 与 `a_never_dispatch_without_evidence_stays_unknown_and_never_replays` 对齐 `52d2820` 新语义（模型已见 Unknown → turn `Succeeded` + `output.metadata.agentscope_turn_warnings` 含 `kind: unknown_tool_outcome`），新增 `assert_unknown_acknowledged`；import 增 `MsgRole`。纯 HEAD 上该用例同样失败（既有基线失败，非本轮引入）。
