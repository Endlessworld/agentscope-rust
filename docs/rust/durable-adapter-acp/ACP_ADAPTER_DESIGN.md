# agentscope-durable-adapter-acp 设计与实施文档

> 状态：草稿（待评审）　|　日期：2026-12-23　|　 crate：`agentscope-durable-adapter-acp`（新建）
> 关联：`docs/rust/durable/DURABLE_QUICKSTART.md`、`docs/migrations/extensions/DURABLE_API_DESIGN.md`、`docs/rust/acp-v2/ACP_V2.md`、`docs/migrations/extensions/ACP_AGENT__GAP_TRACKER.md`

## 1. 背景与目标

### 1.1 问题

`agentscope-durable` 已经把「回合状态机、单写者租约 + fencing、执行三态与 UNKNOWN、事件游标、checkpoint、wait/signal」做成了后端无关的持久化协议；`agentscope-durable-adapter-agentscope` 只服务 **进程内的 `HarnessAgent`**。

ACP（Agent Client Protocol）是另一类可被驱动的智能体：它们以 **独立进程（stdio CLI）或远端服务（WS/HTTP）** 的形态运行，协议面是 `initialize` / `session/new` / `session/load` / `session/prompt` / `session/cancel`，并向上游推送 `session/update` 通知、向下游发起 `session/request_permission` / `fs/*` / `terminal/*` 请求。

把任意 ACP 智能体接进 durable 有两个独立的适配维度：

| 维度 | 含义 | 对应 durable 扩展点 |
| --- | --- | --- |
| 轮次级（L1） | 一个 durable turn = 一次 ACP `session/prompt` | `HarnessAdapter` |
| 效果级（L2） | 一个 durable ToolCall = 一次 ACP `session/prompt` | `Executor` |

本 crate 提供这两层实现，并且**两层可组合**（L1 的宿主工具里调用 L2）。

### 1.2 目标

1. 把任意符合 ACP 的智能体（CLI 子进程或远端端点）接入 durable 运行时，使 ACP 会话拥有：持久回合状态、崩溃后可恢复/可判定、取消、交互等待（Waiting）、事件游标、多端接管（fencing）。
2. 能力**如实声明**：不宣称做不到的恢复能力；对做不到的部分给出明确、可测的失败语义（FAILED / UNKNOWN），绝不静默重放产生副作用的请求。
3. 离线可测：所有验收测试基于脚本化伪 ACP Agent，不依赖真实 CLI / 网络。
4. 零改动既有 crate 语义：仅新增 crate + 根 `Cargo.toml` members 登记（+ 可选 workspace 依赖 / 发布顺序 / 门面）。

### 1.3 非目标

- **不实现 ACP Agent 端**（那是 `agentscope-extensions-acp` 的职责）。
- **不做多智能体编排**：编排交给 durable 的 `delegate` / 外部编排者。
- **不做 MCP 代理**：ACP 的 `mcp_servers` 由对端自行处理。
- **不做 UI / 前端**：事件与输出只给 durable 契约。
- **不保证对端语义**：ACP 不定义幂等键、不保证 prompt 恰一次；本 crate 不伪造这些保证。

### 1.4 设计原则

- **durable 是唯一权威**：turn 状态、checkpoint、事件只经 `SessionBackend::commit`（持 `lease`）写入；ACP 连接只是「效果的传输」。
- **preview 与事实分离**：流式增量只走 `HarnessContext::publish` / `PreviewSink`（best-effort，不进账本）；只有边界事件进 `Commit.events`。
- **最小改动**：不在本 crate 里重定义 durable 已有类型（`Commit`/`WaitCondition`/`Signal`/`ExecutionResult`），全部复用。
- **确定性 id**：commit_id、event_id、promptKey、wait key 全部确定性推导，重试幂等。

---

## 2. 术语与概念映射

| durable 概念 | ACP 概念 | 说明 |
| --- | --- | --- |
| `SessionKey` / `ThreadKey` | ACP `sessionId` | 由 checkpoint 持久化映射，见 F9 |
| `Turn`（`submit(turn.input)`） | `session/prompt` 请求 | 一次 prompt 往返 = 一个 turn |
| `EventSink::publish` / `PreviewSink` | `session/update`（`AgentMessageChunk` 等） | best-effort 实时外发，不入账本 |
| `Commit.events`（`EventInput`） | 边界化的 update 投影 | 只在边界提交，见 F5 |
| `Commit.checkpoint` | ACP 会话续接所需的最小状态 | 见 §6.1 |
| `TurnStatus::Waiting` + `WaitCondition` | `session/request_permission` / elicitation | 键 = `acp:interaction:{turn}:{kind}:{id}`，见 F6 |
| `Signal`（`session.signal`） | 权限/交互应答（`optionId` / cancelled） | `frame.signals` 读取、`Commit.consumed_signals` 消费 |
| `ControlKind::Cancel` / `TurnControl.cancellation_requested` | `session/cancel` 通知 | 心跳轮询 `backend.control_state`，见 F7 |
| `ToolCall` / `ExecutionRequest`（L2） | 一次独立 `session/prompt`（可带 `sessionId` 续接） | 见 F2 |
| `PromptResponse.usage` / `UsageUpdate` | `TokenUsage` | 见 F8 |
| `Lease` / `epoch` | 无对应（本 crate 保证单连接单写者） | fencing 失败即断开本地连接，见 F12 |
| `HarnessSelector` / `ThreadBinding{harness,…}` | `acp` / `acp:<profile-id>` | 见 F11 |
| 客户端回调 `fs/*` / `terminal/*` | ACP agent→client 请求 | 策略化处理，见 F10 |
| `fork` / `rewind` | `session/fork` / `session/rewind`（不稳定能力） | 仅对端声明支持时才暴露，见 F9 |

---

## 3. 总体架构

### 3.1 分层与组件

```mermaid
flowchart LR
    subgraph Host["宿主进程"]
        RT["DurableRuntime (tick / lease / fencing)"]
    end

    subgraph L1["L1 · 轮次级"]
        A["AcpHarnessAdapter\nimpl HarnessAdapter"]
    end

    subgraph L2["L2 · 效果级"]
        E["AcpAgentExecutor\nimpl Executor"]
    end

    subgraph T["transport.rs / stdio.rs"]
        CR["AcpPeerFactory / AcpPeer\n(按 profile 建连：stdio 子进程 / 注入)"]
        CONN["StdioPeer\n(agent-client-protocol 连接)"]
    end

    subgraph Peer["对端 ACP Agent"]
        AG["agent-client-protocol peer"]
    end

    RT -->|"frame.definition.harness() 派发"| A
    RT -->|"ctx.executor / executors.resolve(name)"| E
    A -->|"session/prompt · session/update · session/cancel"| CR
    E -->|"session/prompt · session/update · session/cancel"| CR
    CR --> CONN --> AG
    AG -.->|"session/request_permission / fs/* / terminal/*"| CONN
```

数据流（durable 侧唯一写入点）：

```mermaid
flowchart TB
    ACPEV["ACP session/update 通知"] --> Q["连接内 multiplex\n(按 sessionId 路由)"]
    Q -->|"增量"| PV["ctx.publish / PreviewSink\n(best-effort)"]
    Q -->|"边界(工具态迁移/计划/结束)"| ACC["边界事件缓冲"]
    ACC --> CM["backend.commit(lease, Commit{events, checkpoint, status})"]
    CM --> BK["SessionBackend\n(唯一权威)"]
```

### 3.2 L1（轮次级）一次正常回合时序

```mermaid
sequenceDiagram
    autonumber
    participant H as 宿主
    participant R as DurableRuntime
    participant A as AcpHarnessAdapter
    participant C as AcpConnection
    participant P as ACP Agent

    H->>R: session.submit(req, {prompt:[...]})
    H->>R: runtime.tick(thread)
    R->>R: claim(lease) / prepare_run()
    R->>A: execute(&HarnessContext{frame, lease, backend, events})
    A->>R: backend.control_state(lease) 心跳任务启动
    A->>R: frame.checkpoint → phase? sessionId?
    alt 首次（无 sessionId）
        A->>C: initialize(client capabilities)
        C->>P: initialize
        P-->>C: AgentCapabilities
        A->>C: session/new(cwd, mcpServers, _meta)
        P-->>C: sessionId
        A->>R: commit(Running, checkpoint{phase:ready, sessionId})
    else 恢复（有 sessionId）
        A->>C: attach / session/load(sessionId)（对端支持时）
    end
    A->>R: commit(Running, checkpoint{phase:prompting, promptKey}, events=[acp/prompt.dispatch])
    A->>C: session/prompt(sessionId, prompt, _meta{promptKey})
    loop 每次 session/update
        P-->>C: session/update
        C-->>A: 路由到该 session
        A->>H: ctx.publish(event) / preview
    end
    P-->>C: PromptResponse{stopReason, usage}
    A->>R: commit(Succeeded, checkpoint{phase:ready}, events=[acp/prompt.completed], output)
    A-->>R: Ok(())
    R->>R: tick 读到 terminal → Settled
```

### 3.3 L2（效果级）时序

```mermaid
sequenceDiagram
    autonumber
    participant AD as 上游 HarnessAdapter（如 agentscope）
    participant RT as durable（begin_dispatch / 账本）
    participant E as AcpAgentExecutor
    participant P as ACP Agent

    AD->>RT: commit(dispatches=[execId], tools=[ToolCall{executor:"acp", name:"acp", args}])
    AD->>E: start_with_preview(req{execution_id, call}, preview_sink)
    E->>E: validate_start → 解析 arguments
    E->>P: initialize（连接建立）
    E->>P: session/new（或 session/load{sessionId}）
    E->>P: session/prompt(prompt, _meta{executionId})
    loop session/update
        P-->>E: update → preview_sink(Preview::Progress/Output)
    end
    P-->>E: PromptResponse{stopReason, usage}
    E-->>AD: ExecutionResult{state, handle:sessionId, result:{…}}
    AD->>RT: commit(results=[ToolResultRecord{execution_id, result}])
```

### 3.4 状态机映射（durable turn × ACP）

```mermaid
stateDiagram-v2
    [*] --> Queued: session.submit
    Queued --> Running: claim / execute
    Running --> Running: 边界 commit（工具态迁移 / 计划）
    Running --> Waiting: request_permission + PermissionPolicy::Ask
    Waiting --> Running: signal(optionId / cancelled)
    Running --> Succeeded: stopReason ∈ {end_turn, max_tokens, max_turn_requests, 其它未知值}
    Running --> Failed: stopReason=refusal / 协议错误 / 恢复判定未知
    Running --> Cancelled: stopReason=cancelled / 取消结算
    Running --> Failed: 不可重试（Invalid 输入等）
    Succeeded --> [*]
    Failed --> [*]
    Cancelled --> [*]
```

---

## 4. 用户故事

> 角色：**宿主开发者**（把 ACP 智能体接进 durable）、**用户**（通过宿主驱动智能体）、**运维/接管端**（另一进程/设备接管会话）。  
> 每个故事末尾的 `AC-US*` 写入 §10 验收矩阵。

### US-1 把任意 ACP CLI 智能体包装成一个 durable 会话（L1）

- **作为** 宿主开发者，**我想** 用一条命令配置把 ACP 智能体（如某个 stdio agent）注册成 `acp:<profile-id>` 的 harness，**以便** 用 `session.submit({prompt})` 驱动它、用 `turn`/`events` 观测它。
- **前置**：`AcpAgentProfile{id, command, cwd?, env}` 已配置；`DurableRuntime` 注册了 `with_adapter("acp:<id>", Arc::new(AcpHarnessAdapter::new(cfg)))`；`ThreadBinding::new("acp:<id>", "acp/1", STATE_VERSION)`。
- **场景**：submit → tick → 内核依次 `initialize`、`session/new`、`session/prompt`；收到若干 `session/update` 后 `PromptResponse{stopReason: end_turn}`；turn 终态 `Succeeded`，`output` 含 `sessionId/stopReason/message/usage`。
- **验收**：`AC-US1-1` 一次 tick 后 turn 为 `Succeeded` 且 `output.stopReason == "end_turn"`；`AC-US1-2` 事件流含 `acp/prompt.dispatch`、`acp/prompt.completed` 及 `turn.succeeded`；`AC-US1-3` 输入 `{"text":"hi"}` 与 `{"prompt":[{"type":"text","text":"hi"}]}` 等价。

### US-2 把 ACP 智能体作为工具在工具调用里执行（L2）

- **作为** 宿主开发者，**我想** 把 `AcpAgentExecutor` 注册成名为 `"acp"` 的 executor，**以便** 上游 harness 的 `ToolCall{executor:"acp", name:"acp", arguments:{prompt}}` 被路由到该智能体，结果作为工具结果回填。
- **场景**：`call.arguments = {"prompt":[{"type":"text","text":"summarize"}]}`；`start` 返回 `Succeeded`，`result` 含 `sessionId`、`stopReason`、`message`、`usage`；`handle = Some(sessionId)`。
- **验收**：`AC-US2-1` `ExecutionResult.state == Succeeded` 且 `result.stopReason == "end_turn"`；`AC-US2-2` 工具名不符/参数缺 prompt → `validate_start` 返回 `DurableError::invalid`（不会发任何 RPC）；`AC-US2-3` 对端 `session/prompt` 报 JSON-RPC 错误 → `ExecutionResult{state: Failed, error: Some(含错误码与消息)}`；`AC-US2-4` 连接在 prompt 中途断开 → `start` 返回 `Err(Unavailable)`（交由 durable 记 UNKNOWN，不重放）。

### US-3 崩溃后不重复提交（恢复语义诚实）

- **作为** 运维，**我想** 宿主在 `session/prompt` 已发出但未收到响应时崩溃，恢复后不自动重发 prompt（因为 ACP 没有幂等键），**以便** 不产生重复副作用。
- **场景**：checkpoint `phase == "prompting"` 且 `PromptReplay::Never`（默认）；新进程 `execute` 观察到该 phase → 结算 `Failed`，`error` 含 `"ACP prompt outcome unknown after host crash"` 与 `promptKey`；不向 ACP 发第二次 `session/prompt`。
- **验收**：`AC-US3-1` 恢复后对端收到 `session/prompt` 次数为 0；turn 终态 `Failed`、错误文案含上述短语；`AC-US3-2` `PromptReplay::Safe` 且 prompt 声明 `idempotent: true` → 允许重发一次；`AC-US3-3` `phase == "ready"` 的恢复走 `session/load` + 重发 prompt（这是「尚未发出」的恢复，不算重放）。

### US-4 取消正在进行的 ACP 回合

- **作为** 用户，**我想** 对运行中的 turn 调 `session.cancel(turn_id, req)`，让 ACP 智能体尽快停止并得到 `Cancelled` 终态。
- **场景**：适配器心跳观察到 `control_state.cancellation_requested == true` → 发 `session/cancel` 通知；对端以 `PromptResponse{stopReason: cancelled}` 结束 → 适配器结算 `Cancelled`。
- **验收**：`AC-US4-1` 对端收到 1 次 `session/cancel`；turn 终态 `Cancelled`；`AC-US4-2` 对端 `cancel_grace`（默认 10s）内不响应 → 关闭/杀死本地连接并返回 `Ok(())`，由 runtime 的 `settle_abandoned_cancel` 在下一 tick 把 turn 结算为 `Cancelled`；`AC-US4-3` 已在等待中的 turn 取消 → 不建立连接，直接 `Cancelled`。

### US-5 权限请求以 durable Waiting 形式挂起并等待用户决定

- **作为** 用户，**我想** 当 ACP 智能体发 `session/request_permission` 时，在 `PermissionPolicy::Ask` 下让 turn 进入 `Waiting`、把选项作为事件发出去，等我 `session.signal` 后继续同一个 prompt。
- **场景**：prompt 进行中收到 `request_permission{toolCall, options}` → 提交 `Waiting` + `WaitCondition{key:"acp:interaction:{turn}:permission:{tool_call_id}", deadline}` + 事件 `acp/interaction.requested`（含 `options`）；返回 `Ok(())`。宿主读 `turn.waiting.key`（或事件）→ `session.signal(turn_id, Signal::new(id, key, {"outcome":"selected","optionId":"allow_once"}))` → 下一 tick `execute` 读到 `frame.signals` → 在仍存活的连接上答复 `request_permission` 并 `consumed_signals` 消费 → 继续收 prompt 响应。
- **验收**：`AC-US5-1` 挂起后 turn 状态为 `Waiting`，`waiting.key` 符合前缀 `acp:interaction:`；`AC-US5-2` signal 后 turn 恢复 `Running` 且对端收到一次 `request_permission` 应答（`selected`/`optionId` 原样）；`AC-US5-3` 应答 `{"outcome":"cancelled"}` → 对端收到 `cancelled` 应答；`AC-US5-4` 恢复时本地已无该连接（跨进程）→ 结算 `Failed`，`error` 含 `"ACP interaction cannot be answered after the connection was lost"`。

### US-6 流式增量可见但不进账本

- **作为** 宿主流式渲染器，**我想** 在 `events` 之外通过 `ctx.publish` 实时收到每个 `session/update`，**以便** 边生成边显示；而账本只落边界事件，避免写放大。
- **场景**：一次 prompt 内有 100 个 `AgentMessageChunk`、2 个工具调用（各 pending→in_progress→completed）、1 个 `Plan`、1 次 `UsageUpdate`。
- **验收**：`AC-US6-1` `ctx.publish` 逐条收到全部 update（含 chunk）；`AC-US6-2` 提交的 `EventInput` 数量 ≤ 8（2×3 工具态 + 1 计划 + 1 最终结果 + 1 dispatch + 1 completed 的余量），不含任何逐 chunk 事件；`AC-US6-3` 所有事件 `event_type` 以 `acp/` 开头，不触碰保留前缀 `session.` / `thread.` / `run.` / `step.`（否则 commit 被拒：`Structured events cannot be written as committed events`）。

### US-7 多端接管时旧写者被隔离

- **作为** 接管端，**我想** 另一进程用新 `lease` 接管同一 thread 时，旧写者的本地 ACP 连接被关闭，不会出现两个写者同时驱动对端。
- **场景**：写者 A 的 `backend.renew(lease, ttl)`（或下一次 `commit`）返回 `ErrorCode::Fenced` → A 关闭本地连接（杀掉 stdio 子进程）并返回 `Err(Fenced)`；runtime 不记录失败。写者 B 用新 epoch 继续。
- **验收**：`AC-US7-1` 被 fence 后 A 侧连接被关闭（子进程退出/连接关闭计数 +1）；`AC-US7-2` A 不再写任何 commit；`AC-US7-3` B 能完成/结算该 turn。

### US-8 会话版本变更被拒绝而不是错误解码

- **作为** 宿主开发者，**我想** 当 `state_version` / `definition_version` / harness 名变化时，旧的 checkpoint 被明确拒绝，**以便** 不做无法解释的解码。
- **场景**：`AcpHarnessAdapter::capabilities().state_version` 常量变更为 `acp-adapter/2`，而 thread binding 仍是 `acp-adapter/1`；或续接到存档 checkpoint。
- **验收**：`AC-US8-1` `CheckpointMetadata::matches` 不通过时，后端返回 `INCOMPATIBLE`（`Checkpoint binding/version mismatch`），适配器不得用旧 checkpoint 发 `session/load`。

### US-9 用量记账

- **作为** 运维，**我想** 从 `PromptResponse.usage`（启用 `unstable_end_turn_token_usage` 时）与 `UsageUpdate` 得到 token 用量，**以便** 按 turn 统计成本。
- **验收**：`AC-US9-1` 对端返回 usage 时，turn `output.usage == {"inputTokens":..,"outputTokens":..}`（缺失字段省略）；`AC-US9-2` `UsageUpdate` 只作为 preview / 事件（`acp/usage`）记录，不伪造 `ModelCallChange`；若实现 `model_calls` 记账，`Running` 状态不得带 `usage`（`ModelCallChange::validate` 会拒绝）。

### US-10 交互策略可配置（不打断的无人值守）

- **作为** 宿主开发者，**我想** 在无人值守场景把权限策略设为 `AutoAllow` / `AutoDeny`，**以便** prompt 不被 `request_permission` 挂起。
- **验收**：`AC-US10-1` `AutoAllow` 直接以首个 `allow_once`/`allow_always` 选项（无则 `cancelled`）应答，不产生 `Waiting`；`AC-US10-2` `AutoDeny` 以 `cancelled` 应答（或首个 `reject_*` 选项）；`AC-US10-3` 策略判定结果作为事件 `acp/permission.resolved{policy, outcome, optionId}` 落账。

---

## 5. 功能规格（逐功能：功能边界 / 限制 / 验收标准）

### F1 传输层 `transport.rs`（连接与多路复用）

**职责**：为 L1/L2 提供「按 profile 建立/复用连接、发请求、收通知、收对端请求（回调）、关连接」。

**功能边界**
- 输入：`AcpAgentProfile{id, command: Vec<String>, cwd: Option<PathBuf>, env: BTreeMap<String,String>}`；目标连接要么是 **stdio 子进程**（`agent-client-protocol` 的 `AcpAgent::from_args([...])` 形态），要么是调用方注入的 **已有 peer/连接**（便于测试与远端传输）。
- 连接内多路复用：一条 ACP 连接可承载多个 `sessionId`；入站 `session/update` 按 `sessionId` 路由到对应订阅者；入站 `session/request_permission` / `fs/*` / `terminal/*` 由当前绑定的回调处理。
- 连接生命周期：连接由 `AcpPeerFactory` 按 profile 建立（`AcpHarnessAdapter` / `AcpAgentExecutor` 构造时注入；默认 `StdioPeerFactory`）。同一 thread 同一时刻只由当前 epoch 的 `execute` 持有连接（`lease.epoch` 保证不被两个写者共享）；`Waiting` 期间连接由适配器托管（见 F6）。L2 每次 `start` 建立一条连接、结束关闭。
- 失败语义：
  - 建连失败 (`initialize` 超时/错误) → `DurableError::unavailable(...)`（可由 runtime 重试）。
  - 请求发出后连接断开/响应无法解析/响应 id 不匹配 → `DurableError::unavailable(...)`（**可能已产生效果**，不重放）。
  - 对端返回 JSON-RPC error → 不是传输错误，转成确定结果（L2 `Failed`；L1 `Failed` 结算）。

**限制**
- M1 只实现 stdio 子进程传输；远端 WS/HTTP 传输通过 `AcpPeerFactory` 扩展点注入留口，不在 M1 验收范围。
- 不实现连接池跨 turn 持久复用：turn 结束（终态）后连接关闭；`Waiting` 期间连接必须存活（见 F6 限制）。
- 不重试 RPC；不隐藏 ACP 的协议版本差异（`initialize` 协商能力后按能力降级）。
- 子进程清理：drop / 关闭连接时终止子进程（Windows 上 SDK 只 terminate 直接子进程，孙进程可能残留——已知限制，见 §8.1）。

**验收标准**
- `AC-F1-1` 伪 Agent 收到的 `initialize` 参数含本端声明的 client capabilities（`fs.readTextFile`/`fs.writeTextFile` 开关与 `FsPolicy` 一致）。
- `AC-F1-2` 同一连接上两个 `sessionId` 的 `session/update` 不串流（路由正确）。
- `AC-F1-3` 连接断开后对未完成 RPC 返回 `Unavailable`，且不panic、不 `unwrap`。
- `AC-F1-4` 连接关闭后伪 Agent 子进程退出（测试用 `kill` 计数或进程句柄 `try_wait` 验证）。
  - 注：stdio 侧可单测的纯函数（`lexical_normalize`/`confine_path`/`map_rpc_error`/`prompt_result_from_value`/`validate_interaction_answer`/`exit_status_from`/终端 argv 与尾部截断）由 `src/stdio.rs` 内 `#[cfg(test)] mod tests` 的 13 个单测覆盖；真实子进程端到端不在自动化范围内。

---

### F2 L2 `AcpAgentExecutor`（效果级，`impl Executor`）

**职责**：把一个 `ExecutionRequest`（`ToolCall`）变成一次 ACP `session/prompt` 往返，并产出 `ExecutionResult`。

**功能边界**
- 构造：`AcpAgentExecutor::new(profile: AcpAgentProfile)`；可选 `with_tool_name("acp")`、`with_permission(PermissionPolicy)`（L2 不允许 `Ask`，构造时配置为 `AutoAllow`/`AutoDeny`，默认 `AutoDeny`，见 §12 D3）。每次 `start` 新建会话，**无跨调用会话复用**。
- `capabilities()`：`ExecutorCapabilities{lookup_by_execution_id: false, idempotent_start: false, cancellation: false}`（默认值，如实声明：跨进程无法查、无法保证不重复、无法跨进程取消）。
- `validate_start(&ExecutionRequest) -> Result<()>`（只读，不发 RPC）：
  - `request.call.name` 必须等于配置的 `tool_name`，否则 `DurableError::invalid("unknown ACP tool ...")`。
  - `arguments` 必须是 `{"prompt": <string | ContentBlock[]>}` 或 `{"text": <string>}`；空 prompt → `invalid`。
  - 可选 `sessionId: string`；可选 `idempotent: bool`（仅记录到 `_meta`）。
- `prepare_start`：沿用默认（转调 `validate_start`）。
- `start` / `start_with_preview`：共享实现 `drive(request, preview: Option<&PreviewSink>)`：
  1. 建立连接 → `initialize(client_caps)`；
  2. 有 `sessionId` 且对端声明支持 `loadSession` → `session/load(sessionId, cwd, mcpServers)`；否则 `session/new(cwd, mcpServers)`（若带 `sessionId` 但对端不支持 load → `ExecutionResult{Failed, error:"ACP agent does not support session/load"}`，不静默新建）；
  3. `session/prompt(sessionId, prompt, _meta{ "durable": {executionId, turnId, callId} })`；
  4. 期间所有 `session/update` → `emit_preview(preview, Preview::Progress(update_json))`（或 `Preview::Output(OutputPage)` 承载文本增量，按实现统一取一种；见 §6.5）；对 `request_permission` 按 `AutoAllow`/`AutoDeny` 立即应答；
  5. 结果映射（`stopReason`）：
     - `cancelled` → `ExecutionState::Cancelled`
     - `refusal` → `ExecutionState::Failed`（`error` 含 `refusal`）
     - 其他（`end_turn`、`max_tokens`、`max_turn_requests`、未知值）→ `ExecutionState::Succeeded`，`result = {sessionId, stopReason, message, usage?}`。
  6. `handle = Some(sessionId)`；`result` 见 §6.5。
- 错误与三态：
  - 连接/传输失败（`initialize` 之后或 prompt 发出后断连）→ 返回 `Err(DurableError::unavailable(..))`，由 durable 记为 UNKNOWN（不自动重试）。
  - 对端 JSON-RPC error 响应 → `Ok(ExecutionResult{state: Failed, error: Some("<code>: <message>")})`。
  - 构造 `Failed` 需直接写结构体字段（durable 只提供 `succeeded/unknown/missing` 构造器）：`ExecutionResult { state: ExecutionState::Failed, handle: None, result: Value::Null, error: Some(msg) }`。
- `query(&ExecutionRequest)`：`ExecutionResult::unknown("ACP session prompts cannot be looked up across processes")`（`lookup_by_execution_id` 为 false，与 `McpExecutor` 同型）。
- `cancel(&ExecutionRequest)`：`ExecutionResult::unknown("ACP prompt cancellation requires the connection that sent it")`（`cancellation` 为 false）；进程内 `start` 正在等待时可由 `start` 的取消观察路径发 `session/cancel`（见 F7，M3 可选）。
- `may_restart_after_not_found`：默认（`idempotent_start` 为 false → 永远 false）。

**限制**
- 不宣称任何恢复能力（三项能力全 false）；crash 后未完成的 L2 调用由 durable 的执行三态决定为 UNKNOWN，**不重放**。
- 不支持把 ACP 智能体的内部工具调用逐个映射为 durable 工具记录：L2 的粒度是「一次 prompt 为一个工具结果」；内部 `tool_call` 只以 preview/结果内 `updates` 呈现。
- L2 的 `request_permission` 不能用 `Waiting`（Executor 没有 wait/signal 通道）；只能在 `AutoAllow`/`AutoDeny` 中选，或把问题作为结果返回给上游由上游再问（不内置）。
- 不解析 ACP 的 `mcpServers` / `mode` / `model` 选择（M1 传空/默认；提供显式 `arguments.sessionMode` 需等协议稳定）。
- `_meta` 字段是**建议性**的：不能假设对端幂等或回显。

**验收标准**
- `AC-F2-1` `capabilities()` 三字段全 false。
- `AC-F2-2` 请求序列为 `initialize → session/new → session/prompt`（新会话）；带 `sessionId` 且支持 load 时为 `initialize → session/load → session/prompt`。
- `AC-F2-3` `start_with_preview` 收到 ≥1 个 preview；`start`（无 preview）与 `start_with_preview` 返回相同结果。
- `AC-F2-4` 五种 `stopReason` 映射表逐项通过（`cancelled→Cancelled`、`refusal→Failed`、其余→`Succeeded` 且 `result.stopReason` 原样）。
- `AC-F2-5` 对端 JSON-RPC error → `Failed` 且 `error` 含错误码；连接中断 → `Err(Unavailable)`。
- `AC-F2-6` `arguments` 非法/工具名不符 → `validate_start` 报错且**零 RPC**。
- `AC-F2-7` `query` 返回 `Unknown`；`cancel` 返回 `Unknown`；均不 panic。

---

### F3 L1 `AcpHarnessAdapter`（轮次级，`impl HarnessAdapter`）

**职责**：驱动一个 durable turn：解析输入 → 绑定/创建/恢复 ACP 会话 → 发 prompt → 投影事件 → 结算。

**功能边界**
- 构造：`AcpHarnessAdapter::new(cfg: AcpAdapterConfig)`（`cfg.profile` 必填；其余默认见 §6.6/§7）。
- `capabilities()`：
  - `state_version = STATE_VERSION`（常量 `"acp-adapter/1"`，checkpoint 形状变化时递增）。
  - `recovery_boundary = cfg.resume_from_checkpoint`（默认 `false`；为 `true` 时承诺「可从上个进程的 checkpoint 恢复」，实现要求对端支持 `session/load`；见 F4）。
  - `event_delivery = true`（`ctx.publish` 在流式期间逐条外发；无 sink 时为 no-op）。
- `harness_type() -> &'static str`：返回 `"acp"`（trait 返回 `&'static str`；「哪个 ACP agent」由注册名 `with_adapter("acp:<profile-id>", …)` 与 `ThreadBinding.harness` 表达，见 F11）。
- `external_tools() -> true`：工具由 ACP 智能体（宿主进程之外）执行，宿主只保留其 durable 记录。
- `execute(&HarnessContext) -> Result<()>`（主流程，按 checkpoint.phase 分支）：
  1. 解析 `frame.input`（`PromptInput`，见 §6.2）；非法 → `DurableError::invalid`。
  2. 读 `frame.checkpoint` → `Checkpoint{phase, session_id, prompt_key, seq}`（缺失 = 全新 `phase:"new"`）。
  3. 心跳（见 F7/F12）内联在 `drive` 的 `tokio::select!` 循环中（无独立任务）：每 `HEARTBEAT_INTERVAL`（默认 10s，最小 1s，不超过 `DEFAULT_LEASE_TTL=30s` 的 1/3）调 `backend.renew(&lease, LEASE_TTL)` 并 `backend.control_state(&lease)`；`Fenced` → 关闭连接并立即返回 `Err(Fenced)`（不做任何后续 commit）；`cancellation_requested` → 走取消路径。
  4. 分派：
     - `phase == "new"`：建连 `initialize` → `session/new{cwd, mcpServers:[]}` → commit `Running, checkpoint{phase:"ready", session_id}`；
     - `phase == "ready"`：建连 `initialize` → 若 `resume_from_checkpoint` 且对端支持 `session/load` → `session/load(session_id)`（不存在/非法 session → 结算 `Failed` 且错误可辨）；否则新建会话并覆盖 `session_id`（新会话语义，旧上下文丢失，记事件 `acp/session.replaced`）；
     - `phase == "prompting"`：走 F4 恢复判定（默认 → 结算 `Failed`：`"ACP prompt outcome unknown after host crash (promptKey=…)"`）。
  5. 若 `frame.signals` 含待应答交互应答 → 先完成交互应答（F6）再继续。
  6. 发 prompt：先 commit `Running, checkpoint{phase:"prompting", prompt_key}`, `events=[acp/prompt.dispatch]`（确定性 `commit_id = acp:running:{turn}:{revision}:{seq}`）；成功后发 `session/prompt(session_id, prompt, _meta{"durable":{turnId, thread, promptKey}})`。
  7. 流式期间：`session/update` → `ctx.publish(&json!({"type":"acp/update","data": update}))`；工具态迁移/计划等边界 → 累积进 `pending_events`（不立刻逐条 commit，按边界 commit，见 F5）。
  8. 收 `PromptResponse{stop_reason, usage?}` → 终态 commit（§6.4）：
     - `Succeeded` + `output`（含 `sessionId/stopReason/message/usage?`）+ `checkpoint{phase:"ready", session_id}` + 事件（含 `acp/prompt.completed`、`acp/message`、`acp/usage`）+ 已累积边界事件；
     - `refusal` → `Failed`，`error = "ACP agent refused the prompt (refusal)"`；
     - `cancelled` → `Cancelled`；
     - 未知 stopReason → `Succeeded`（`output.stopReason` 原样保留）。
  9. 终态后关闭连接（`Waiting` 除外）。
- `settle(ctx, status, output, error)`：默认实现 `settle_turn`；本适配器**不覆盖**（L1 不产生 durable 工具记录，因此不触发 `latest_run_id` 的 `"Result application requires a recorded run"` 约束）。
- 事件与 checkpoint 的原子性：每次 `commit` 同时写 checkpoint 与事件，保证「看到的 checkpoint 与事件来自同一个 revision」。

**限制**
- **输入形状**固定（§6.2），不做 ACP `ContentBlock` 之外的字段（如 `resource_link` 需原样透传，未知 type 原样透传给对端、不本地校验）。
- **一个 turn 一次 prompt**：不支持 `session/prompt` 的重入/嵌套；多 prompt 由多个 turn 完成。
- 不支持把 `frame.signals` 的 `steer` 内容注入正在进行的 prompt（ACP 无对应能力）→ 返回 `Invalid` 且不消费信号；`steer` 只能作用于下一个 turn（见 §12 D4）。
- `wait_timeout`/`interact_timeout` 到期后由 runtime 处理超时（适配器不做额外超时结算，除非 `interact_timeout` 的 `WaitCondition.deadline` 由 runtime 触发）。
- 不支持 ACP 的 `authenticate` 流程（需登录的 agent 需由 `profile.env` 预置凭据；M1 不做）。
- `harness_type()` 固定 `"acp"`：多 agent 并存靠注册名区分（每个 profile 注册一个 adapter 实例）。

**验收标准**
- `AC-F3-1` 新回合请求序列：`initialize → session/new → session/prompt`；终态 `Succeeded`，`output` 字段齐全。
- `AC-F3-2` 输入非法（无 prompt/非字符串/空）→ `Err(Invalid)`（非 retryable），且无 RPC 发出。
- `AC-F3-3` `harness_type()=="acp"`、`external_tools()==true`、`event_delivery==true`、`state_version=="acp-adapter/1"`。
- `AC-F3-4` 终态 commit 的 `checkpoint.phase == "ready"` 且 `checkpoint.session_id` 等于 `session/new` 返回的 id。
- `AC-F3-5` 第二次回合（同 thread 新 turn，checkpoint `phase=ready`）复用 `sessionId` 走 `session/load` 或新建（取决于配置与对端能力），不重复 `session/new`（走 load 时）。
- `AC-F3-6` `initialize` 返回错误 → `Err(Unavailable)` 或结算 `Failed`（按 F1 建连失败语义，测试二选一并保持一致）。

---

### F4 检查点契约与恢复判定

**职责**：定义 checkpoint 形状、版本策略、崩溃恢复的确定性规则。

**功能边界**
- `Checkpoint`（§6.1）：`{v, agent, sessionId, phase, promptKey, seq}`，`phase ∈ {"new", "ready", "prompting"}`。
- 版本：`STATE_VERSION = "acp-adapter/1"`；`definition_version` 默认 `"acp/1"`（由宿主在构造 binding 时显式给）。`CheckpointMetadata.matches(definition)` 在 `schema_version`/`harness`/`definition_version`/`state_version` 任一不一致时返回 false → 后端 `incompatible("Checkpoint binding/version mismatch")`，适配器不读旧形状。
- 恢复判定表（`recovery.rs`，`recover(checkpoint, replay_policy, now)` → 动作）：

| checkpoint.phase | `PromptReplay` | 恢复动作 | turn 终态 |
| --- | --- | --- | --- |
| 无 / `new` | 任意 | 全新会话（`session/new`） | 正常流程 |
| `ready` | 任意 | `resume_from_checkpoint && 支持 load` → `session/load` 后重发 prompt；否则新开会话后重发 prompt（上下文丢失，记 `acp/session.replaced` 事件） | 正常流程 |
| `prompting` | `Never`（默认） | **不重发**；结算 `Failed`，`error="ACP prompt outcome unknown after host crash (promptKey=<k>)"` | `Failed`（不可重试） |
| `prompting` | `Safe` 且输入声明 `idempotent:true` | 重新 `session/load`（或新会话）后重发；checkpoint 先写新 `promptKey`（`{旧key}#retry{n}`） | 正常流程 |
| `prompting` | `Safe` 但输入未声明幂等 | 同 `Never` | `Failed`（不可重试） |

- 恢复动作只依赖 checkpoint 与配置，**不依赖对端内部状态**（ACP 不提供「这个 prompt 做完了没有」的查询；`unstable_session_cursors` 若对端支持，可在 `_meta` 里带 `cursor`，但 M1 仍按上表，不据此猜结果）。
- 结算方式：直接 `commit` 终态（`Commit::new(format!("acp:end:{turn}:{revision}:Failed"), frame.turn.revision, TurnStatus::Failed)`，`checkpoint` 归位为 `ready`：保留 `agent`/`sessionId`（`Interacting` 拒绝时清 `pending`）、清 `promptKey`，`error` 为上述文案，`events=[acp/interaction.lost?, acp/recovery.refused]`），不调用 `settle_turn`（无工具需 apply）。

**限制**
- **不是 exactly-once**：`prompting` 窗口（commit 后、响应前）的 prompt 可能已在远端执行；本设计选择「宁可不重发」的 at-most-once。
- `session/load` 的语义由对端决定（是否重放历史、是否接受旧 sessionId）；本 crate 只按协议调用，不对其内容做校验。
- 跨进程 `Waiting` 不可恢复（见 F6）。
- `resume_from_checkpoint=false` 时仍会处理 `ready` 分支（重发 prompt 是「尚未发出」的恢复，不属于重放），但不承诺 `session/load`。

**验收标准**
- `AC-F4-1` `phase=new` 的 turn 结束（Succeeded）后，重新提交新 turn → 读到 `phase=ready` 走会话续接分支。
- `AC-F4-2` 构造 `phase=prompting` 的 checkpoint 后调 `execute`：对端 `session/prompt` 计数 == 0；turn `Failed`；错误文案含 `"ACP prompt outcome unknown after host crash"` 与 `promptKey`。
- `AC-F4-3` `PromptReplay::Safe` + `idempotent:true` 时对端恰收到 1 次重发；未声明幂等时仍为 0 次。
- `AC-F4-4` `state_version` 不匹配 → `INCOMPATIBLE`，适配器零 RPC。（当前 durable runtime 的 claim 路径尚不比对该字段：测试 `a_binding_with_another_state_version_is_not_refused_by_the_durable_runtime` 钉住现状——turn 仍结算、适配器 `capabilities().state_version == "acp-adapter/1"`；runtime 补上校验后翻转断言为 `Err(Incompatible)` 且零 RPC。）
- `AC-F4-5` 恢复失败（`Failed`）后同一 thread 提交新 turn 正常（`phase=ready`）不受影响。

---

### F5 事件投影（preview / 边界事实 / 游标）

**职责**：把 ACP 的 `session/update` 通知映射为 durable 的两类输出：不可回放的 preview 与可回放的边界事件。

**功能边界**
- **preview**（`ctx.publish`）：每个 `session/update` 原样封装为 `{"type":"acp/update","data":<update json>}` 发布；无 sink → no-op；发布失败/丢弃不影响流程。**不进 `Commit.events`**。
- **边界事件**（进 `Commit.events`，`EventInput::new(event_id, event_type, data)`；`event_id` 确定性 = `acp:{turn_id}:{seq}:{kind}`，`seq` 取自 checkpoint 自增计数）：

| event_type | 触发 | data（关键字段） |
| --- | --- | --- |
| `acp/prompt.dispatch` | 发 prompt 前的 commit | `{sessionId, promptKey, mode}` |
| `acp/tool_call` | `ToolCall`（新工具调用） | `{toolCallId, title, kind, status}` |
| `acp/tool_call.update` | `ToolCallUpdate` 使状态迁移为终态（completed/failed） | `{toolCallId, status, content?}` |
| `acp/plan` | `Plan` | `{entries}` |
| `acp/mode` | `CurrentModeUpdate`/`AvailableCommandsUpdate`/`ConfigOptionUpdate` | 原样摘要 |
| `acp/session.replaced` | `ready` 恢复 / 续接时换了会话（新建） | `{oldSessionId, newSessionId, reason}` |
| `acp/permission.resolved` | 策略自动应答 / signal 应答 | `{policy:"ask"|"auto_allow"|"auto_deny", kind:"permission"|"elicitation", requestId, toolCallId?, response}` |
| `acp/interaction.requested` | `Ask` 挂起 `Waiting` | `{key, kind:"permission"|"elicitation", requestId, toolCallId?, options, deadline}` |
| `acp/interaction.lost` | 恢复时交互无法应答 / 应答发送失败 | `{key, reason}` |
| `acp/interaction.invalid` | 宿主 signal 的应答值非法或 key 不匹配挂起交互（见 F6） | `{key, signalId, reason}` |
| `acp/usage` | 终态 commit 中恰好 1 条：有 `PromptResponse.usage` 时 data=`{stopReason, usage}`；否则为最后一次 `usage_update` 原样（两者都无则不写） | 见左 |
| `acp/prompt.completed` | 终态 commit | `{sessionId, stopReason, usage?, cancelledByHost}` |
| `acp/message` | 终态 commit（最终累积文本） | `{role:"agent", content:[ContentBlock]}` |
| `acp/recovery.refused` | F4 未知结算 / 拒绝（`{error, promptKey}` 或 `{reason}` 或 `{error}`） | 见 F4 |
- **批量边界**：边界事件不缓冲批量——每条边界（工具态迁移为终态、`Plan`、mode/命令/配置更新）**立即**随一个 `Running` commit 落账；`UsageUpdate` 不在 prompt 进行中落账，只在终态 commit 里合并为 1 条 `acp/usage`（见上）；终态 commit 带剩余 boundary 事件 + `acp/prompt.completed` + `acp/message`。**不对 `AgentMessageChunk` / `AgentThoughtChunk` / `ToolCallUpdate` 的 `in_progress` 中间态逐条 commit**。
- **事件类型命名**：一律 `acp/` 前缀；绝不使用 durable 保留前缀 `session.` / `thread.` / `run.` / `step.`（否则 commit 报 `Structured events cannot be written as committed events`）。
- **事件去重**：同一 `event_id` 重复提交由后端幂等处理（`append_event` 查 `event-id:` 哈希）。确定性 id 保证重试安全。

**限制**
- **不提交逐 chunk 事件**：崩溃/恢复后无法回放中间文本；只有终态 `acp/message` 与已到边界的工具态。
- 单次 commit 事件数无硬上限；实现上每条边界事件各自一个 commit（见上）。
- `session/update` 中出现未知 `SessionUpdate` 变体（协议扩展/未启用 feature）→ 作为 preview 透传，不作为事件（不失败）。
- 不实现持久事件与 ACP 通知的一一对应；`events(after)` 游标语义完全由 durable 后端提供。

**验收标准**
- `AC-F5-1` 1 次 prompt 含 50 个 `AgentMessageChunk` → `Commit.events` 中 chunk 事件数 0，`ctx.publish` 收到 50 条。
- `AC-F5-2` 工具调用 `pending→in_progress→completed` 产生 `acp/tool_call` 1 条 + `acp/tool_call.update`（completed）1 条，`in_progress` 不落账。
- `AC-F5-3` 所有事件 `event_type` 均以 `acp/` 开头；测试断言不存在保留前缀。
- `AC-F5-4` 同一 `commit_id` 重试两次 → 后端只落 1 份事件、turn revision 只加 1（幂等）。
- `AC-F5-5` `ctx.events` 为 `None` 时不 panic 且流程/结果不变（`event_delivery` 仅声明能力，不强制宿主要 sink）。

---

### F6 交互与 `Waiting`（HITL）

**职责**：把 ACP 的 `session/request_permission`（及 elicitation）转成 durable `Waiting` + `Signal` 恢复，或按策略自动应答。

**功能边界**
- `PermissionPolicy`：`Ask`（默认）/ `AutoAllow` / `AutoDeny`。
  - `Ask`：收到 `request_permission{tool_call, options}`：
    - 计算 `key = format!("acp:interaction:{turn_id}:{kind}:{id}")`（`id` = `tool_call_id`，缺失时用 peer 的 `request_id`（再空则 `"request"`）；必须满足 `WaitCondition::new` 的文本校验）；
    - `deadline = now_millis + cfg.interact_timeout.as_millis()`（默认 30 分钟）；
    - commit：`status: Waiting`、`waiting: Some(WaitCondition::new(key.clone(), deadline)?)`、`checkpoint` 写入 `{phase:"ready"? 不——保持 phase:"prompting"，并记 pending_interaction:{key, kind, tool_call_id, options_json}}`——见 §6.1 的 `pending` 字段、`events=[acp/interaction.requested{…}]`；
    - 返回 `Ok(())`（**不**关闭连接；连接由 `AcpHarnessAdapter` 托管直到被应答/取消）。
    - 下一 tick（`session.signal` 使 turn 回 `Running` 并被重新 claim）：`execute` 读 `frame.signals`（`Signal{id, key, value}`）→ 匹配 `checkpoint.pending.key` → 在活连接上按 `value` 答复：
      - `value = {"outcome":"selected","optionId":"<id>"}` → 对端请求应答 `Selected{option_id}`；
      - `value = {"outcome":"cancelled"}` → 应答 `Cancelled`；
      - 其他 value → **不结算 turn**：消费该 signal（防止原地唤醒循环）、保持 `phase:"interacting"` 与同一 `pending`，commit `Waiting`（`waiting` 同 key/同 deadline，事件 `acp/interaction.invalid{key, signalId, reason}`），重新挂起连接等宿主重新 signal。
    - commit 中 `consumed_signals = vec![signal.id]` 消费，清 `pending`，事件 `acp/permission.resolved{policy:"ask", outcome, optionId}`。
  - `AutoAllow`：立即选第一个 `kind ∈ {allow_once, allow_always}` 的选项（无则 `Cancelled`）答复；事件 `acp/permission.resolved{policy:"auto_allow", …}`；不 Waiting。
  - `AutoDeny`：立即选 `Cancelled`（或首个 `reject_*` 选项，若存在）；事件 `acp/permission.resolved{policy:"auto_deny", …}`；不 Waiting。
- 其它 agent→client 请求（`fs/*`、`terminal/*`）不属于交互挂起，由 F10 同步策略处理。
- **等待期间超时**：`WaitCondition.deadline` 到期由 runtime 处理（turn 按超时失败/取消语义走）；适配器不自行结算。

**限制（重要）**
- **`Waiting` 期间连接必须存活**：ACP 的 `request_permission` 是连接上的挂起请求，只有原连接能收到应答。因此：
  - 同一进程内：`AcpHarnessAdapter` 持有该连接；`execute` 返回后连接由适配器托管，不随 tick 结束而关闭。
  - **跨进程/重启/换设备接管**：连接不存在 → 在恢复 `execute` 时检测 `pending` 但无连接 → 结算 `Failed`，`error = "ACP interaction cannot be answered after the connection was lost"`，事件 `acp/interaction.lost`。
- 等待期间若用户不退避而进程退出，子进程被回收 → 对端 prompt 被取消（由对端处理）。
- 不支持在 `Waiting` 期间接收 `session/update` 事件流（连接仍在收，但适配器无 `ctx.publish` 可用——无 tick 在执行；实现上可缓存丢弃，不承诺）。
- elicitation（见 D5）：`Ask` 下与 permission 同样挂起 `Waiting`（`kind:"elicitation"`，`key` 用 `requestId` 当标识），signal value 为 `{"action":"accept","content":{..}}` / `{"action":"decline"}` / `{"action":"cancel"}`，非法 value 同 permission 走 `acp/interaction.invalid`；`AutoAllow` 回 `decline`，`AutoDeny` 回 `cancel`。
- 并发交互：交互一挂起 `drive` 当即返回 `Waiting`，同一 prompt 内不会同时存在两个挂起交互；恢复后再次到达的交互照常挂起（无 busy 分支）。
- 等待期间收到 key 不匹配挂起交互的非 steer 信号：消费这些信号并各自落 `acp/interaction.invalid`（reason `signal key ... does not match the pending interaction`），turn 保持 `Waiting`（同 key/deadline）。`input:steer`/`input:inject` 信号见 D4（返回 `Invalid`，不消费）。

**验收标准**
- `AC-F6-1` `Ask` 下收到 `request_permission`：turn 状态 `Waiting`、`waiting.key` 以 `acp:interaction:` 开头、事件 `acp/interaction.requested` 含 `options`；`execute` 返回 `Ok(())`。
- `AC-F6-2` 宿主 `session.signal(turn_id, Signal::new("s1", key, {"outcome":"selected","optionId":"allow_once"}))` 后下一 tick：对端收到一次 `request_permission` 应答 `selected/allow_once`；turn 继续并最终 `Succeeded`；commit 的 `consumed_signals == ["s1"]`。
- `AC-F6-3` 应答 `cancelled` → 对端收到 `cancelled`；`prompt` 之后停 `cancelled` → turn `Cancelled`。
- `AC-F6-4` `AutoAllow`/`AutoDeny` 下不出现 `Waiting`，事件 `acp/permission.resolved` 分别含 `auto_allow`/`auto_deny`。
- `AC-F6-5` 构造带 `pending` 的 checkpoint 且无本地连接 → `Failed`，错误文案含 `"ACP interaction cannot be answered after the connection was lost"`。
- `AC-F6-6` 非法 signal value → turn 不结算：仍为 `Waiting`（同 key），信号被消费，事件 `acp/interaction.invalid` 落账；宿主重新 signal 合法值后 turn 正常完成。
- `AC-F6-7` `Ask` 下 `WaitCondition` 必须带合法 `deadline >= 0`（`WaitCondition::new` 校验通过）。

---

### F7 取消

**职责**：宿主取消 → ACP `session/cancel` → 终态 `Cancelled`；处理不响应与等待中的取消。

**功能边界**
- 运行中的 turn：心跳任务（F3/F12）轮询 `backend.control_state(&lease) -> TurnControl{status, cancellation_requested}`；一旦 `cancellation_requested == true`：
  1. 向连接发 `session/cancel` 通知（对同一 `sessionId`）；
  2. 等 `PromptResponse` 最多 `cancel_grace`（默认 10s）：
     - 收到 `stopReason=cancelled` → 用终态 commit（`TurnStatus::Cancelled`，事件 `acp/prompt.completed{stopReason:"cancelled"}`）结算，返回 `Ok(())`；
     - 收到其它 stopReason（对端在取消到达前已结束）→ 只要取消已经发出，仍以 `Cancelled` 结算，`acp/prompt.completed{cancelledByHost:true, stopReason:"<对端原值>"}`，output 保留对端 `stopReason` 与已累积 `message`（“用户按了取消，turn 不装成功”）；若 commit 返回 `CONFLICT`/`FENCED` 则交回 runtime 处理；
     - 超时 → 关闭/杀掉本地连接，返回 `Ok(())` 不结算 —— runtime 在下一 tick 看到 `cancellation_requested` 且无写者时走 `settle_abandoned_cancel`（`external_tools=true` 且无本地工具记录，直接结算 `Cancelled`）。
- 未开始/等待中的 turn：runtime 已在 `advance` 里对 `cancellation_requested` 优先调用 `settle_abandoned_cancel`，适配器不会被调用去执行；本 crate 无需额外处理。
- `session.suspend`/`pause`：适配器不参与（ACP 无对应动词）；见 §12 D6。
- 取消观察的边界：心跳间隔即取消发现延迟上限（默认 10s）；如需更快可配置 `HEARTBEAT_INTERVAL`，不得低于 1s。

**限制**
- `session/cancel` 只是通知，对端可以忽略；本 crate 不保证对端真的停止（超时后我们只关闭本地连接）。
- 取消后不保证对端已产生的外部副作用被回滚。
- `Cancelling` 中间态不由适配器提交（`Commit.status` 禁止 `Cancelling`/`Pausing`/`Queued`）。

**验收标准**
- `AC-F7-1` 心跳观察到取消 → 对端恰收到 1 次 `session/cancel`；对端回 `cancelled` → turn `Cancelled`。
- `AC-F7-2` 对端不响应（超过 `cancel_grace`，测试用毫秒级配置）→ 本地连接关闭（子进程退出），`execute` 返回 `Ok(())`，下一 tick turn 为 `Cancelled`（由 runtime 结算）。
- `AC-F7-3` 对端在取消前已返回 `end_turn` → 按 `Succeeded` 或 runtime 冲突处理，不 panic；测试断言 turn 终态是 `Succeeded` 或 `Cancelled` 之一且无未处理错误。
- `AC-F7-4` 取消的 turn 不产生第二次 `session/prompt`。

---

### F8 用量与计量

**职责**：把 ACP 的 usage 映射为 durable 可观测字段。

**功能边界**
- ACP `PromptResponse.usage`（需启用 `unstable_end_turn_token_usage` feature 才有类型字段；对端未返回则为空）：
  - 映射到 L1 `output.usage = {"inputTokens": <u64|null>, "outputTokens": <u64|null>}`（`TokenUsage` 的 serde camelCase 字段名；缺省字段省略），同时事件 `acp/usage`；
  - 映射到 L2 `result.usage` 同形状。
- ACP `UsageUpdate`（`used`/`size` 等）：仅 preview 与边界事件 `acp/usage`（去抖后每 prompt 至多 1 条）。
- **不写** `Commit.model_calls`（`ModelCallChange`）：ACP 的 prompt 可能调用多次模型/多个工具，且 adapter 没有 `run_id`/`step_id` 可用（直接写 `model_calls` 需要合法 `status` 且 `Running` 不得带 usage；`settle_turn` 的 `applied_results` 路径还需要 `latest_run_id`，无 run 会报 `"Result application requires a recorded run"`）。M1 只用 `output.usage` + 事件；不写 `model_calls`（见 §12 D7）。

**限制**
- 不拆分「模型调用 / 工具调用」的 token；ACP 不暴露该粒度。
- 对端不在 `PromptResponse` 回 usage 时无法计量（`UsageUpdate` 的 `used/size` 是上下文水位，不是计费口径）。
- `unstable_end_turn_token_usage` 等 feature 属于 `agent-client-protocol` crate 的编译期开关，需在依赖里启用（就地声明，不在 workspace deps，见 §8）。

**验收标准**
- `AC-F8-1` 对端返回 usage → `output.usage.inputTokens/outputTokens` 数值正确；`acp/usage` 事件存在。
- `AC-F8-2` 对端不返回 usage → `output` 无 `usage` 字段（省略）或无 `acp/usage` 事件，不报错。
- `AC-F8-3` `UsageUpdate` 多次 → preview 多次，事件 `acp/usage` ≤ 1 条（终态 commit 中）。
- `AC-F8-4` 任何 commit 的 `model_calls` 为空（M1 约定），不触发 `ModelCallChange::validate` 错误。

---

### F9 会话生命周期（new / load / 续接 / fork / rewind）

**职责**：定义 ACP `sessionId` 与 durable thread 的绑定与演进。

**功能边界**
- 绑定规则：`sessionId` 只存在 checkpoint（`sessionId` 字段），**不**作为 `ThreadKey` 的一部分；`ThreadKey = SessionKey(ns, session) / thread` 由宿主决定。
- 新建：`session/new{cwd: profile.cwd, mcpServers: [], _meta?}` → 得到 `sessionId` → 写 checkpoint。
- 续接（下一 turn）：读 `checkpoint.sessionId` → `session/load{sessionId, cwd, mcpServers}`（需对端 `loadSession: true`；否则新开会话并记 `acp/session.replaced`）。`session/load` 若对端返回「session 不存在」类 error → 结算新 turn `Failed`（错误含对端错误码），**不**静默新建（避免上下文静默丢失）。
- 一个连接上的 `session/new` 最多 1 个会话（每次 turn 新建连接）；同进程内由适配器的托管槽位保证同一 thread 同一时刻只保留 1 条活跃连接。
- fork / rewind（`unstable_session_fork` / `unstable_session_rewind`）：
  - **M1 不实现**；M4 可选：仅当 `initialize` 返回的 `AgentCapabilities` 声明对应能力时才对外暴露（例如适配器的显式方法 `fork_session`/`rewind_session` 或事件透传），且**不**与 durable 的 `fork`/`rewind`（durable 的 `restore`/`rewind_thread`）混为一谈；durable 侧 fork/rewind 只是线程级检查点恢复，对端会话由宿主显式调用。
  - 未实现时：对端发来的相关能力仅记录在 preview，不调用。
- `session/set_mode` / `set_config_option`（会话选项，unstable）：`profile` 可携带 `mode: Option<String>` 在会话建立后调用一次（§12 D3）；L2 参数 `configOption` 调 `session/set_config_option`（§12 D10）。

**限制**
- ACP 会话的「记忆」在对端；本 crate 只保存 `sessionId`，不保存历史消息（历史由 durable 事件承载，两者不保证一致）。
- 对端不支持 `session/load` 时，跨 turn 的上下文不保留（每次新会话），这是协议限制不是缺陷；事件 `acp/session.replaced` 明确标识。
- 不处理 ACP 会话归档/删除/列表（`unstable_session_archive`/`session/list`）。
- 不保证对端 session 的 TTL/过期检测（由 `session/load` 错误体现）。

**验收标准**
- `AC-F9-1` 新会话：`session/new` 只调用 1 次；`checkpoint.sessionId` 持久化且可读。
- `AC-F9-2` 对端支持 `loadSession` 时，第二 turn 只调用 `session/load`（不调 `session/new`）。
- `AC-F9-3` 对端不支持 `loadSession` 时，第二 turn 调用 `session/new` 且产生 `acp/session.replaced` 事件。
- `AC-F9-4` `session/load` 返回错误 → 本 turn `Failed`（error 含对端错误信息），**不**调用 `session/new`。
- `AC-F9-5` 对端未声明 fork/rewind 能力时，本 crate 不调用相关方法。

---

### F10 客户端回调策略（`fs/*`、`terminal/*`）

**职责**：处理 ACP agent 发来的客户端侧请求（`fs/read_text_file`、`fs/write_text_file`、`terminal/create|output|wait_for_exit|kill|release`）。

**功能边界**
- `FsPolicy`：
  - `DenyAll`（默认）：`initialize` 的 `clientCapabilities.fs` 不声明（readTextFile: false, writeTextFile: false），并对收到的 `fs/*` 一律返回 JSON-RPC 方法未找到/权限错误。
  - `Root(PathBuf)`（可选 `read_only: bool`）：声明对应 fs 能力；`fs/read_text_file` 仅允许 `Root` 内路径（规范化 + 前缀校验，防 `..` 与符号链接逃逸——与 `FsSandbox::with_additional_roots` 同款思路），`fs/write_text_file` 在只读时拒绝；越界返回 JSON-RPC error（不 panic）。
- `TerminalPolicy`：
  - `Unsupported`（默认）：不声明 terminal 能力；对 `terminal/*` 返回方法未找到。
  - M1 不实现真实终端执行（见限制）。
- elicitation（若对端发起）：策略化应答，不挂起（见 F6 限制 & §12 Q5）。

**限制**
- 不实现终端会话管理与进程执行（避免在 adapter 内引入隐藏副作用与生命周期问题）；需要终端时由宿主经 `AcpConnection` 回调注入（M4 扩展点）。
- `Root` 策略只保证路径不逃逸；不防 TOCTOU 级竞态（与脚本沙箱一致）。
- 回调处理失败的语义：只让该 ACP 请求失败（JSON-RPC error），不直接导致 turn 失败（由对端决定是否放弃）。

**验收标准**
- `AC-F10-1` `DenyAll`：`initialize` 的 `fs` 两字段为 false；对端发 `fs/read_text_file` 得到错误响应，turn 不被本 adapter 终止。
- `AC-F10-2` `Root(dir)`：根内文件可读、根内写成功（非只读时）；`../outside` 与指向根外的符号链接被拒（错误响应，非 panic）。
- `AC-F10-3` `TerminalPolicy::Unsupported`：`initialize` 不声明 terminal；对端发 `terminal/create` 得到错误响应。
- `AC-F10-4` 回调处理不阻止同时进行的 `session/prompt`（不阻塞读循环）。
  - 注：`DenyAll`/`Root` 的 fs 策略与 `../outside`、symlink 逃逸由 `src/stdio.rs` 内单测（`confine_path_*`/`fs_policies_refuse_denied_and_read_only_writes`）覆盖；`TerminalPolicy::Unsupported` 的 initialize 声明与 `terminal/create` 拒绝由 `initialize` 参数构造 + 未知请求回 `-32601` 的代码路径保证（未做真实子进程端到端）。

---

### F11 注册与配置

**职责**：定义 crate 对外构造 API、配置默认值、与 `DurableRuntime` 的接线方式。

**功能边界**
- 常量：
  - `HARNESS_TYPE: &str = "acp"`（`harness_type()` 返回它）。
  - `STATE_VERSION: &str = "acp-adapter/1"`。
  - `DEFAULT_DEFINITION_VERSION: &str = "acp/1"`。
  - `DEFAULT_TOOL_NAME: &str = "acp"`。
  - `DEFAULT_HARNESS: &str = "acp"`；推荐 `harness_name(profile) = format!("acp:{}", profile.id)`。
- `AcpAgentProfile{id: String, command: Vec<String>, cwd: Option<PathBuf>, env: BTreeMap<String,String>}`：`command` 非空校验（`DurableError::invalid` 或构造期返回 `Result`）。
- `AcpAdapterConfig`（默认值表）：

| 字段 | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `profile` | `AcpAgentProfile` | 必填 | 对端命令/工作目录/环境 |
| `definition_version` | `String` | `"acp/1"` | 与 `ThreadBinding::new` 的第二个参数一致 |
| `permission` | `PermissionPolicy` | `Ask` | F6 |
| `prompt_replay` | `PromptReplay` | `Never` | F4 |
| `resume_from_checkpoint` | `bool` | `false` | `capabilities().recovery_boundary` |
| `interact_timeout` | `Duration` | 30 min | `WaitCondition.deadline` |
| `cancel_grace` | `Duration` | 10 s | F7 |
| `heartbeat_interval` | `Duration` | 10 s | 租约续期/取消轮询，最小 1s |
| `lease_ttl` | `Duration` | 30 s | `backend.renew` 的 ttl（对应 `DEFAULT_LEASE_TTL`） |
| `initialize_timeout` | `Duration` | 30 s | `initialize`/`session/new`/`session/load` 超时 |
| `fs` | `FsPolicy` | `DenyAll` | F10 |
| `terminal` | `TerminalPolicy` | `Unsupported` | F10 |
| `client_info` | `(name, version)` | `("agentscope-durable-adapter-acp", env!("CARGO_PKG_VERSION"))` | `initialize` 的 clientInfo |

- 接线（宿主侧）：

```rust
let harness = format!("acp:{}", profile.id);
let adapter = Arc::new(AcpHarnessAdapter::new(AcpAdapterConfig::new(profile))?);
let binding = ThreadBinding::new(&harness, adapter.config().definition_version, adapter.capabilities().state_version)?;
let runtime = DurableRuntime::new(backend, owner).with_adapter(&harness, adapter.clone());
// 第一次需要 ensure_session(SessionSpec{key, primary_binding: binding, metadata: Null})
```

- L2 接线：`ExecutorRegistry::new(default).register("acp", Arc::new(AcpAgentExecutor::new(profile)))`（或 `runtime.with_executor_named("acp", …)`）；上游 harness 的 `ToolCall.executor = "acp"`。
- 运行时按 `frame.definition.harness()` 取 adapter（`runtime.rs:715`），与注册名必须逐字一致；`harness_type()` 不参与派发。

**限制**
- `definition_version` / `state_version` 必须与 `ThreadBinding` 一致，否则 checkpoint 校验 `INCOMPATIBLE`；本 crate 不做版本迁移（不兼容就拒绝）。
- 每个 profile 需要注册一个 adapter（`with_adapter` 同名后注册者覆盖）。
- 不提供 `ensure_session`（宿主负责，与 `agentscope-extensions-acp` 的接线一致）。

**验收标准**
- `AC-F11-1` 用注册名 `acp:<id>` 建 binding 与 runtime 后，`tick` 能派发到该 adapter（缺失适配器时 runtime 会 `record_failure` + `Failed{retryable:false}`，测试反例）。
- `AC-F11-2` 同名重复 `with_adapter` 后注册者生效（不测覆盖行为，仅验证默认名 `acp` 可用）。
- `AC-F11-3` `AcpAgentProfile.command` 为空 → 构造期报错（或 `execute` 返回 `Invalid`，测试统一）。
- `AC-F11-4` `AcpAdapterConfig::new` 默认值与上表一致（单测逐项断言）。

---

### F12 并发、租约与 fencing

**职责**：保证长 prompt 期间仍持有租约；被 fence 后立刻停手；本地连接不被两个写者共享。

**功能边界**
- 心跳（每次 `execute` 期间存在，内联在 `drive` 的 `tokio::select!` 循环中，无独立 task）：
  - 每 `heartbeat_interval`：`backend.renew(&lease, lease_ttl)`；
  - `renew` 返回 `Err(Fenced)` → 关闭本地连接（`AcpConnection::close`：杀子进程/关流），返回 `Err(Fenced)`（runtime 的 `recover` 对 `ErrorCode::Fenced` 不记录失败、不重试）；
  - `backend.control_state(&lease)` 返回 `cancellation_requested` → 取消路径（F7）；
  - `control_state` 返回 `Fenced` → 同上。
- 写者隔离：每次 `execute` 以当前 `lease.epoch` 作为驱动权；新 epoch 接管前旧连接由 `StdioPeer::close`/drop 关闭（见 F12-2）。
- commit 冲突：任何 `backend.commit` 返回 `Fenced` → 关闭连接并原样返回；`Conflict` → 按 `DurableError` 上抛（runtime 走 `recover` 记失败）。
- `Waiting` 期间：`execute` 已返回，心跳停止；turn 无写者（runtime 文档：waiting/paused 无 invocation），进程内连接由适配器托管；下一 tick 重新 `claim` 后心跳重启。

**限制**
- 心跳与取消轮询共享一个任务，间隔相同（发现延迟 ≤ `heartbeat_interval`）。
- `Waiting` 期间不续租（无租约）；此时若对端 prompt 超时/连接断开，只能在下次恢复 tick 时发现并结算失败。
- 同进程内连接不跨 turn 复用（终态即关闭）；跨进程的连接共享不在范围。

**验收标准**
- `AC-F12-1` 长 prompt（测试中 mock 慢响应 2× 心跳间隔）期间 `backend.renew` 被调用 ≥1 次。
- `AC-F12-2` `renew`/`commit` 返回 `Fenced` → 本地连接关闭、`execute` 返回 `Err(Fenced)`、无后续 commit。
- `AC-F12-3` 取消请求在心跳中观察到 → 触发 F7 路径（≥1 次 `session/cancel`）。
- `AC-F12-4` `execute` 返回后心跳已停止（心跳内联在 `drive` 循环中，无独立 task；测试断言 tick 返回后 `renew` 计数不再增长）。

---

## 6. 数据契约

### 6.1 Checkpoint（`checkpoint.rs`）

```json
{
  "v": 1,
  "agent": "claude-code",        // profile.id，用于检测配置漂移（与 profile.id 不一致时按恢复规则处理并记事件）
  "sessionId": "ses_01H...",     // session/new 返回；缺失/null = 未建立会话
  "phase": "ready",              // "new" | "ready" | "prompting" | "interacting"
  "promptKey": null,             // 仅 prompting / interacting 时存在："{turn_id}:{revision}"
  "pending": null,               // 仅 interacting 时存在：{"key":"acp:interaction:...","kind":"permission","toolCallId":"...","options":[...]}
  "seq": 7                       // 已分配的事件序号，用于确定性 event_id
}
```

- `v` 必须为 1；未知 `v` → `DurableError::incompatible`（防御性，虽然 metadata 已校验 state_version）。
- 空 checkpoint（`Value::Null` 或 `{}`）视为 `phase:"new"`。
- `phase:"interacting"`：`Ask` 挂起时使用（F6），保留 `sessionId`/`promptKey`/`pending`；`prompting` 的恢复规则（F4）对 `interacting` 同样适用（未知 → Failed）。
- 旧 turn 残留：`promptKey`（`{turn_id}:…`）与 `pending.key`（`acp:interaction:{turn_id}:…`）内嵌所属 turn。若 `start_turn` 读到的 `prompting`/`interacting` 阶段属于**另一个已结算的 turn**（典型：另一个宿主取消了一个 `Waiting` parked turn，适配器不会再被调用去改写 checkpoint），视为残留：`settle_ready()`（保留 `sessionId`）后按 `ready` 规则继续，不拒绝新 turn、不记 `recovery.refused`。属于当前 turn 才走 F4/F6 拒绝规则。
- checkpoint 的 `position`/`digest`/`metadata` 由后端写，适配器只读写 payload。

### 6.2 Turn 输入 / 输出（`input.rs`）

输入（`frame.input`，`PromptInput` 反序列化为内部枚举）：

| 形状 | 说明 |
| --- | --- |
| `{"text": "hi"}` | 快捷形式 → 单个 `{"type":"text","text":"hi"}` ContentBlock |
| `{"prompt": [ContentBlock…]}` | 原样透传给 `session/prompt`（`ContentBlock` 结构由 `agent-client-protocol` 反序列化校验；无法识别 → `Invalid`） |
| 其他 | `DurableError::invalid("ACP turn input must be { prompt: [...] } or { text: \"...\" }")` |

输出（终态 `output`）：

```json
{
  "sessionId": "ses_01H...",
  "stopReason": "end_turn",
  "message": [{"type": "text", "text": "done"}],
  "usage": {"inputTokens": 12, "outputTokens": 34}
}
```

- `message`：该 prompt 期间累积的 `AgentMessageChunk` 内容块（`ContentBlock[]`，按到达顺序合并同类型文本块）；无则 `[]`。
- `usage`：缺失则省略；字段为 `TokenUsage` 的 camelCase 命名。
- `Failed` 时的 `error`：字符串（不用 `output`）。`Cancelled` 时 `output` 为 `{"sessionId":…,"stopReason":…,"message":[…]}`（保留对端 stopReason 与已累积消息，即使 `stopReason` 不是 `cancelled`）。

### 6.3 事件类型

见 F5 表。补充规则：
- `EventInput::new(event_id, event_type, data)`；`event_id` 必须非空文本；`event_type` 必须非空文本且不以 `session.`/`thread.`/`run.`/`step.` 开头（`backend/commit.rs::reject_reserved`）。
- `acp/...` 命名空间属于本 crate；不与其他适配器的 `x.rust.*` / `turn/*` / `message/*` 冲突。

### 6.4 Commit 构造规则

| 时机 | `commit_id` | `status` | 必带字段 |
| --- | --- | --- | --- |
| 会话建立 / 发 prompt 前 | `acp:running:{turn}:{rev}:{seq}` | `Running` | `checkpoint{phase:prompting, promptKey}`, `events=[acp/prompt.dispatch]`（若有旧会话被替换则同时带 `acp/session.replaced`） |
| 边界事件 flush / prompt 重发失败后归位 | `acp:running:{turn}:{rev}:{seq}` | `Running` | `checkpoint{…同前, seq 递增}`, `events=[…]` |
| 挂起交互（Ask） | `acp:wait:{turn}:{rev}` | `Waiting` | `waiting: WaitCondition::new(key, deadline)`, `checkpoint{phase:interacting, pending}`, `events=[acp/interaction.requested]` |
| 等待中非法应答 / 非匹配信号 | `acp:wait:{turn}:{rev}` | `Waiting` | `consumed_signals=[…]`, `checkpoint{phase:interacting, pending}`, `events=[acp/interaction.invalid]` |
| 交互应答后恢复 | `acp:resume:{turn}:{rev}` | `Running` | `consumed_signals=[signal.id, …]`, `checkpoint{phase:prompting, pending:null}`, `events=[acp/permission.resolved]` |
| 终态（含恢复拒绝 / agent 漂移拒绝 / 未知结果） | `acp:end:{turn}:{rev}:{status:?}` | `Succeeded`/`Failed`/`Cancelled` | `checkpoint{phase:ready, sessionId?}`, `output`/`error`, `events=[…]` |

（`{rev}` 取 commit 前重读的 `turn.revision`；`{seq}` 为 checkpoint 事件序号。所有 `commit_id` 仍确定性、可重试幂等。）

通用要求：
- `expected_revision = frame.turn.revision`（每次 commit 前重新读 `turn` 或 `frame` 以确保是当前 revision；`Commit::new` 的第二个参数）。
- 每次 commit 必须回写完整 `checkpoint`（不能遗漏，否则 checkpoint 被清空语义未定义）。
- 不得提交 `status ∈ {Queued, Pausing, Cancelling}`（`Commit::validate` 拒绝）。
- `run`/`steps`/`model_calls` 在 M1 不填（`None`/空）：L1 不产生工具记录，故 `settle_turn`/`settle` 不会走 `latest_run_id` 分支；若未来填 `applied_results` 必须先有 run，否则报 `"Result application requires a recorded run"`。
- 不填 `tools`/`dispatches`/`results`/`applied_results`（L1 是「轮次级」，不走 durable 工具三态）。

### 6.5 L2 工具参数与结果

`ToolCall`（由上游 harness 构造）：

```json
{
  "call_id": "call-1",
  "executor": "acp",
  "name": "acp",
  "arguments": {
    "prompt": [{"type":"text","text":"summarize the repo"}],
    "sessionId": "ses_...",     // 可选：续接已有 ACP 会话
    "idempotent": false          // 可选：仅写入 _meta，不改变客户端行为（capabilities.idempotent_start 仍为 false）
  }
}
```

结果 `ExecutionResult`：

```json
{
  "state": "SUCCEEDED",
  "handle": "ses_01H...",
  "result": {
    "sessionId": "ses_01H...",
    "stopReason": "end_turn",
    "message": [{"type":"text","text":"..."}],
    "usage": {"inputTokens": 12, "outputTokens": 34}
  },
  "error": null
}
```

- preview 帧：`Preview::Progress(json!({"acp":"update","update":<SessionUpdate json>}))`（逐条）；宿主可自行按 `Preview::encoded_len()` 限流丢弃。`PeerEvent::ClientEffect{kind,data}`（对端自行处理的客户端效果）同样以 `Preview::Progress(json!({"acp":"client_effect","kind":…,"data":…}))` 发出。
- 参数：`{"text":…}` / `{"prompt":[…]} ` 同 L1；可选 `sessionId`（非空字符串，走 `session/load`；对端不支持或拒绝 → `Failed`）；可选 `configOption:{"id":…,"value":…}`（`session/set_config_option`，拒绝 → `Failed`）。参数非法 → `Err(Invalid)`（`validate_start` 同样拒绝），不建连接。
- `Failed`：`ExecutionResult{state: ExecutionState::Failed, handle: None, result: Value::Null, error: Some("<code>: <message>")}`；对端以 JSON-RPC 错误“明确拒绝”（`initialize`/`session/new`/`session/load`/`set_config_option`）属于此类。
- `Unknown`：只由 `query`/`cancel` 默认返回，或由 `start` 返回 `Err(Unavailable)` 让 runtime 记 UNKNOWN（传输/通道断开、`prompt` 已发出后流中断、应答丢弃等均走 `Err`）。
- 尾事件排空：prompt 响应与最后一批 `session/update` 可能同一 tick 就绪；收到响应后先把事件通道里已入队的更新/效果排空（仍累加 `message` 与发 preview，迟到的交互请求按策略应答或 `cancel`）再组结果，保证 `message` 完整。
- `session/new` 等失败重试：`start` 不自行重试；由 durable 运行时按错误码决定（`Invalid` 不重试，`Unavailable` 可重试）。

### 6.6 能力档（诚实声明矩阵）

| 档 | 对端条件 | `recovery_boundary` | `event_delivery` | L2 `lookup/idempotent/cancel` | 行为 |
| --- | --- | --- | --- | --- | --- |
| A「无恢复」 | 任意 | `false`（默认） | `true` | `false/false/false` | 崩溃后 `prompting` 窗口 → Failed（F4）；`ready` 窗口重发 prompt（新会话或 load） |
| B「会话续接」 | 对端 `loadSession: true` 且宿主 `resume_from_checkpoint=true` | `true` | `true` | 同上 | `ready` 窗口走 `session/load`；`prompting` 窗口仍不重放（除非 Safe+idempotent） |
| C「可重放 prompt」 | 对端有幂等语义（非 ACP 标准） | `true` | `true` | 同上 | `PromptReplay::Safe` + 输入声明 `idempotent:true` 才重发（§12 D1） |

> 说明：`capabilities()` 是 `&self` 方法、在启动对端之前就会被读到，因此无法从 `initialize` 动态得知 `loadSession`。`recovery_boundary` 由配置 `resume_from_checkpoint` 决定（宿主需知道自己对端是否支持 load）；实际执行时仍检查 `agentCapabilities.loadSession`，不支持时降级为档 A 并记 `acp/session.replaced` 事件。

---

## 7. 公开 API 草图（Rust）

```rust
// lib.rs
pub mod config;
pub mod checkpoint;
pub mod transport;
pub mod input;
pub mod events;
pub mod adapter;
pub mod executor;
pub mod recovery;

pub use adapter::AcpHarnessAdapter;
pub use config::{AcpAdapterConfig, AcpAgentProfile, FsPolicy, PermissionPolicy, PromptReplay, TerminalPolicy};
pub use executor::AcpAgentExecutor;

pub const HARNESS_TYPE: &str = "acp";
pub const STATE_VERSION: &str = "acp-adapter/1";
pub const DEFAULT_DEFINITION_VERSION: &str = "acp/1";
pub const DEFAULT_TOOL_NAME: &str = "acp";

// adapter.rs
pub struct AcpHarnessAdapter { /* config, factory: Arc<dyn PeerFactory>, peer: Mutex<Option<Arc<dyn AcpPeer>>> */ }
impl AcpHarnessAdapter {
    pub fn new(config: AcpAdapterConfig) -> agentscope_durable::Result<Self>;
    pub fn config(&self) -> &AcpAdapterConfig;
    pub fn harness_name(&self) -> String; // "acp:<profile.id>"
}
#[async_trait::async_trait]
impl HarnessAdapter for AcpHarnessAdapter {
    fn capabilities(&self) -> AdapterCapabilities; // state_version, recovery_boundary=cfg.resume_from_checkpoint, event_delivery=true
    fn harness_type(&self) -> &'static str { HARNESS_TYPE }
    fn external_tools(&self) -> bool { true }
    async fn execute(&self, ctx: &HarnessContext) -> agentscope_durable::Result<()>;
    // settle: 默认 settle_turn，不覆盖
}

// executor.rs
pub struct AcpAgentExecutor { /* profile, tool_name, permission, … */ }
impl AcpAgentExecutor {
    pub fn new(profile: AcpAgentProfile) -> agentscope_durable::Result<Self>;
    pub fn with_tool_name(self, name: impl Into<String>) -> Self;
    pub fn with_permission(self, policy: PermissionPolicy) -> Self;
}
#[async_trait::async_trait]
impl Executor for AcpAgentExecutor {
    fn capabilities(&self) -> ExecutorCapabilities; // 全 false
    fn validate_start(&self, request: &ExecutionRequest) -> agentscope_durable::Result<()>;
    async fn start(&self, request: &ExecutionRequest) -> agentscope_durable::Result<ExecutionResult>;
    async fn start_with_preview(&self, request: &ExecutionRequest, preview: PreviewSink) -> agentscope_durable::Result<ExecutionResult>;
    async fn query(&self, request: &ExecutionRequest) -> agentscope_durable::Result<ExecutionResult>; // Unknown
    async fn cancel(&self, request: &ExecutionRequest) -> agentscope_durable::Result<ExecutionResult>; // Unknown
}
```

**关于可测试性的内部边界**（不是公开 API 的必须，但设计上必须留口）：
- `transport.rs` 定义 `AcpPeer` 抽象（`initialize` / `new_session` / `load_session` / `prompt` 带 update 回调 / `cancel` / 应答对端请求 / `close`）。`StdioPeer` 用 `agent-client-protocol` 的 `AcpAgent` 托管子进程；测试用 `ScriptedPeer`（内存队列：脚本化返回 capabilities/update 序列/request_permission/错误/延迟）。
- 这样 L1/L2 的单测与集成测试都不需要真实 CLI，也不依赖公网或模型。

---

## 8. 模块划分、依赖与登记改动

### 8.1 文件清单

```
crates/agentscope-durable-adapter-acp/
  Cargo.toml
  src/
    lib.rs          // 导出、常量
    config.rs       // AcpAgentProfile / AcpAdapterConfig / PermissionPolicy / PromptReplay / FsPolicy / TerminalPolicy
    checkpoint.rs   // Checkpoint, Phase, PendingInteraction, interaction_key, serde（camelCase）
    input.rs        // PromptInput / stopReason 映射 / prompt_output / accumulate_message
    events.rs       // 事件类型常量、确定性 EventInput 构造（seq 自增）、boundary_type
    recovery.rs     // decide(checkpoint, policy, idempotent) -> RecoveryAction
    transport.rs    // AcpPeer / PeerFactory / PromptHandle / PeerEvent / 策略应答 helpers
    scripted.rs     // ScriptedPeer（测试夹具，离线，随 crate 导出供集成测试复用）
    stdio.rs        // StdioPeerFactory / StdioPeer（feature = "stdio"，默认开）
    adapter.rs      // AcpHarnessAdapter: impl HarnessAdapter + 心跳/取消/挂起连接托管
    executor.rs     // AcpAgentExecutor: impl Executor
  tests/
    common/mod.rs          // World 夹具（TxnBackend::in_memory + DurableRuntime）、FixedFactory、seed_checkpoint
    l1_turn_test.rs        // F3/F5/F8/F9 正常回合、事件、会话续接/替换
    l1_recovery_test.rs    // F4 恢复矩阵 + agent 漂移拒绝
    l1_interaction_test.rs // F6 Ask/Auto/elicitation/非法应答
    l1_cancel_test.rs      // F7 取消（送达、无视后丢弃）
    l2_executor_test.rs    // F2 L2
    units_test.rs          // F11 配置默认值、checkpoint、恢复矩阵、事件边界、输入输出、协议 helpers
```

**stdio 实现近似（已文档化的取舍）**：
- 无 `PeerEvent::ClientEffect`（fs/terminal 请求由 stdio.rs 在会话流内直接应答）；
- 权限/elicitation 请求在会话流内 inline 等 `respond`，期间该会话的后续 update 暂缓；`respond` 的 `response` 先用 SDK 类型（`RequestPermissionResponse` / `CreateElicitationResponse`）校验，非法应答 → `Invalid` 且不消费等待中的交互（可重试）；
- `session/load` 响应带回的历史回放通知延到下一次 `prompt` 时随流派发；
- `fs/read_text_file` 按行读取后合并返回（`line`/`limit` 语义）；终端输出保留尾部并截断到上限；
- `set_config_option` 的 `"true"`/`"false"` 按 boolean 传，其余按 valueId；
- JSON-RPC 错误 → `Invalid`（`<method> rejected (<code>): …`）；传输关闭/连接终止 → `Unavailable`；`connect` 失败带原始原因（`cannot start ACP agent \`<program>\`: …`）；
- `session/prompt` 以 untyped 消息发送并按 `Value` 解析响应，未知 `stopReason` 原样透传（缺省 `end_turn`）；`usage` 非 null 原样带回；
- 同一连接上并发 `prompt`：槽位被占且已有会话时返回 `Invalid`（`another ACP prompt is already in flight on this connection`）；
- 未知入站请求回 `-32601` 并 `warn!` 日志（通知/未知响应仅 `warn!`）；
- `profile.cwd` 仅作会话 `cwd` 与前缀路径解析基准：SDK 5.9.0 的 `AcpAgentConfig` 不支持子进程 `cwd`，会话路径按 `std::path::absolute` 解析；
- Windows 上 SDK 只终止直接子进程（SDK 代码注释明确），孙进程可能残留（已知限制）；
- `close()` 先让连接主函数返回（SDK 关闭子进程 stdin/终止），超时 5s 后 abort 任务；幂等；`Drop` 置 `closed` 并触发 shutdown；关闭后 `cancel` 返回 `Unavailable`；
- `path.rs` 的 `confine_path` 用「词法归一 → `std::path::absolute` → 最近存在祖先 `canonicalize` + 尾段词法拼接」防 `..` 与 symlink 逃逸，Windows `\\?\` 前缀不再误拒；纯函数由 stdio.rs 内 13 个单测覆盖，真实子进程端到端（F1/F10 验收）不在自动化范围。

### 8.2 依赖（crate 内 `Cargo.toml`）

- `agentscope-durable = { workspace = true }`
- `async-trait = { workspace = true }`
- `serde = { workspace = true }`（derive）
- `serde_json = { workspace = true }`
- `tokio = { workspace = true }`（`sync`/`time`/`process`/`rt`/`macros`，若 workspace 已有完整 features 就沿用，见实施时核对）
- `tracing = { workspace = true }`
- `agent-client-protocol = { version = "5.9.0", features = ["stdio", "process", …] }` —— **该 crate 不在 `[workspace.dependencies]`**（`agentscope-extensions-acp/Cargo.toml:30` 就地声明），本 crate 同样就地声明；按需启用 `unstable_end_turn_token_usage`、`unstable_session_cursors` 等（features 列表对齐 `agentscope-extensions-acp/Cargo.toml:30` 的既有集合，避免版本漂移）。
- dev-dependencies：`tokio = { workspace = true, features = ["macros", "rt", "time"] }`、`agentscope-durable` 的测试工具（内存后端：`agentscope-durable` 若未公开 `TxnBackend::in_memory` 则用 `SessionBackend` 测试夹具/既有 `backend::memory` 导出——实施时核对可见性；备选 `agentscope-durable-sqlite` 作为 `path` dev-dep，参考 `agentscope-durable/Cargo.toml` 的 dev-deps）。

### 8.3 登记改动（crate 外，必需/可选）

| 位置 | 必做？ | 改动 |
| --- | --- | --- |
| 根 `Cargo.toml` `[workspace] members` | **必需**（显式清单） | 在 `"crates/agentscope-durable-adapter-agentscope"` 之后加 `"crates/agentscope-durable-adapter-acp"` |
| 根 `Cargo.toml` `[workspace.dependencies]` | 可选 | 若希望统一 `agent-client-protocol` 版本，可加 workspace 条目并改本 crate 引用（不改 `extensions-acp` 以免越界） |
| `xtask/src/main.rs` `PUBLISH_ORDER` | 发布前必需 | 在 `agentscope-durable-adapter-agentscope` 之后（`agentscope-durable-sandbox` 之后、`agentscope-extensions-a2a-client` 之前）插入 `"agentscope-durable-adapter-acp"` |
| `crates/agentscope-rs` 门面 | 可选 | optional dep + feature（参照 `durable-adapter-agentscope` feature）+ `pub use agentscope_durable_adapter_acp as durable_adapter_acp;` |

---

## 9. 分阶段实施计划

### M1：骨架 + L2 Executor + 传输（半天级）

1. 建 crate（根 `Cargo.toml` members、`config.rs`/`checkpoint.rs`/`input.rs`/`transport.rs`/`executor.rs`/`lib.rs`）。
2. `AcpPeer` 抽象 + `ScriptedPeer` 测试夹具。
3. `AcpAgentExecutor`（F2 全部能力）与 `l1` 不发生关系的单测。
4. `config.rs` 默认值单测（F11）。
- **退出标准**：`cargo test -p agentscope-durable-adapter-acp -j 2` 全绿；`cargo check --workspace --all-targets -j 2` EXIT=0；`cargo fmt -p agentscope-durable-adapter-acp -- --check` 干净；AC-F2-*、AC-F11-* 全过。

### M2：L1 正常路径 + 事件 + 会话续接

1. `AcpHarnessAdapter::execute` 主流程（F3），`events.rs` 边界事件（F5），`session.rs`（F9 新建/续接）。
2. `l1_turn_test.rs` / `units_test.rs`：AC-F3-*、AC-F5-*、AC-F9-*（含 load）；F11 默认值/常量在 `units_test.rs`。
- **退出标准**：正常回合可跑（ScriptedPeer 驱动 `Idle`/脚本模型，不需要真的 LLM），AC-F3/F5/F9 通过；无 `unwrap`/`panic`；`cargo fmt` 干净。

### M3：恢复 / 等待交互 / 取消 / 租约心跳

1. `recovery.rs`（F4）+ `l1_recovery_test.rs`。
2. `PermissionPolicy`（F6）+ `l1_interaction_test.rs`。
3. 心跳任务 + 取消路径（F7/F12）+ `l1_cancel_test.rs`（`l1_cancel_test.rs` 断言 `session/cancel` 发送/取消结算/无视后丢弃；租约 Fenced 由 runtime 既有测试覆盖）。
4. `FsPolicy`/`TerminalPolicy`（F10）最小实现（DenyAll 必过；Root 可选）。
- **退出标准**：AC-F4-*、AC-F6-*、AC-F7-*、AC-F10-*、AC-F12-* 通过；取消/超时测试用毫秒级配置（不 sleep 秒级，保持测试 <10s）。

### M4（已随 D1/D10 落地，剩余可选项）

- 已落地：`session/fork` / `session/rewind` 透传（`AcpPeer` 方法）、终端回调（`TerminalPolicy::Host`）、`FsPolicy::Root`、`PromptReplay::Safe` 判定表。
- 剩余：远端传输（WS/HTTP peer 注入）、`model_calls` 计量（需 durable 侧确认 run 语义）。

---

## 10. 验收标准汇总（总体）

- **离线**：`cargo test -p agentscope-durable-adapter-acp -j 2` 全绿，不依赖真实 CLI / 网络 / 模型；所有异步用 `ScriptedPeer` 的显式脚本驱动，超时相关用毫秒级配置。
- **工作区**：`cargo check --workspace --all-targets -j 2` EXIT=0；`cargo fmt --all -- --check` 干净（或至少 `-p` 新 crate 干净）。
- **健壮性**：新 crate 代码无 `unwrap()`/`expect()`（测试夹具除外，测试内允许）；无 `todo!()`/`unimplemented!()`；无死代码告警。
- **契约**：
  - 所有提交的 `event_type` 以 `acp/` 开头，永不触碰 `session.`/`thread.`/`run.`/`step.` 保留前缀。
  - 所有 `Commit` 只写 `Succeeded|Failed|Cancelled|Waiting|Running`（不写 `Queued|Pausing|Cancelling`）。
  - 不写 `Commit.model_calls`/`steps`/`run`（M1）；不使用 `applied_results`（避免 `latest_run_id` 的无 run 报错）。
  - `WaitCondition.key` 以 `acp:interaction:` 开头且 `deadline >= 0`。
  - `capabilities()` 与 §6.6 一致；L2 三项全 false。
- **测试覆盖矩阵**（`cargo test -p agentscope-durable-adapter-acp` 共 110 个用例：lib 13 + 集成 97）：

| 功能 | 测试文件 | 关键 AC |
| --- | --- | --- |
| F1 传输 | `l1_lease_test.rs` / `l1_turn_test.rs`（+ `src/stdio.rs` 内联 13 个单测） | AC-F1-1..4（stdio 纯函数见 §8.1 注） |
| F2 L2 | `l2_executor_test.rs`（20） | AC-F2-1..7 + `durable.idempotent` meta / Cancelled 含 `message` / 并发 `start` 隔离 |
| F3 L1 主流程 | `l1_turn_test.rs`（24） | AC-F3-1..6（含 initialize 失败、能力声明、默认名 `acp`、字符串 prompt、`max_tokens`、不 fork/rewind） |
| F4 恢复 | `l1_recovery_test.rs`（10） | AC-F4-1..5（含 agent 漂移重置、交互丢失拒绝、load 失败终止） |
| F5 事件 | `l1_turn_test.rs` / `units_test.rs`（26） | AC-F5-1..5（50 chunk 预览合并、`acp/` 命名空间） |
| F6 交互 | `l1_interaction_test.rs`（11） | AC-F6-1..7（含错 key 信号消费 / steer 拒绝、断连 `interaction.lost`、parked 回收） |
| F7 取消 | `l1_cancel_test.rs`（2） | AC-F7-1..4 |
| F8 用量 | `l1_turn_test.rs` / `l2_executor_test.rs` | AC-F8-1..4（终态 1 条 `acp/usage`：`{stopReason, usage}` 或最后 `usage_update`） |
| F9 会话 | `l1_turn_test.rs` / `l1_recovery_test.rs` | AC-F9-1..5（三连轮次 create+load×2、`session.replaced`、load 失败） |
| F10 回调 | `src/stdio.rs` 单测 + `l2_executor_test.rs`（`with_fs`/`with_terminal` 生效） | AC-F10-1..4（见 §8.1 注） |
| F11 注册配置 | `units_test.rs` / `l1_turn_test.rs` | AC-F11-1..4（默认值钉字面量、capabilities 与 §6.6 一致） |
| F12 并发租约 | `l1_lease_test.rs`（4：`ProbeBackend` 计数 renew/commit + fence 开关） | AC-F12-1..4 |

- **用户故事 → AC 映射**：US-1→AC-US1-*，US-2→AC-US2-*，…，US-10→AC-US10-*（逐条在对应测试中命名/注释引用）。

---

## 11. 风险与缓解

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| prompt 在 `prompting` 窗口崩溃 → 结果不确定 | 可能重复副作用或误报失败 | 默认 at-most-once（F4）：不重发、结算 Failed 并写明原因；只有 `Safe` + 输入 `idempotent:true` 才重放；事件 `acp/recovery.refused` 可审计 |
| `Waiting` 依赖活连接 | 跨进程/重启后无法恢复交互 | 文档化限制；恢复时若连接不在 → Failed（`interaction.lost`）；鼓励无人值守用 `AutoAllow`/`AutoDeny` |
| 事件写放大 | 存储/延迟 | 逐 chunk 只 preview；只有边界事件进 commit（每条立即 flush）；`UsageUpdate` 只在终态合并为 1 条 |
| 连接/子进程泄漏 | 资源泄漏、僵尸进程 | `execute` 退出 guard（`scopeguard` 式结构体或显式 `close`）确保关闭；F12-4 断言 task 停止；F1-4 断言子进程退出 |
| 心跳被长阻塞调用卡住 | 租约过期被 fence | prompt 等待用 `tokio::select!`；连接读写走独立 task；心跳在同一个 select 循环里按 deadline 触发（见 F12） |
| `harness_type()` 无法动态 | 多 profile 混淆 | 注册名 `acp:<id>` 区分（F11）；`harness_type` 固定 `"acp"` |
| 协议版本/不稳定能力漂移 | feature 不匹配编译失败 | 依赖固定 `5.9.0` + 与 `extensions-acp` 相同 features；不稳定能力只在 `cfg(feature)` 下使用 |
| `agent-client-protocol` 不在 workspace deps | 版本漂移风险 | 就地声明同版本 `5.9.0`；后续可收敛到 workspace（§8.3 可选） |
| 测试依赖真实 ACP 协议库 | 测试慢/不稳定 | `AcpPeer` + `ScriptedPeer` 内存夹具，协议层只做 json 形状断言 |

---

## 12. 假设与决策（已拍板）

**假设**（已按此设计，若不同意请指出）：

- A1：L1 的「工具/效果」由对端 ACP agent 全权执行，宿主不为其逐个建 durable 工具记录（`external_tools=true`，不写 `tools`/`results`）。
- A2：L2 的执行粒度是「一次 prompt = 一个工具结果」；对端内部工具调用不拆成 durable 工具记录。
- A3：`agent-client-protocol` 的 features 与 `agentscope-extensions-acp` 保持一致（就地声明 5.9.0）。
- A4：M1 只做 stdio 子进程传输，其余传输经 `AcpPeer` 注入留口。
- A5：`harness_type()` 固定 `"acp"`，多 agent 用注册名 `acp:<profile-id>`。

**已拍板（2026-12-23；原则：稳定使用 > 有就支持 > 体验优先，不计难度与成本）**：

- D1（原 Q1）`PromptReplay::Safe` 判定表**完整实现**（默认仍是 `Never`；`Safe` 仅对声明 `idempotent: true` 的输入重发）。
- D2（原 Q2）checkpoint 的 `agent` 与当前 `profile.id` 不一致 → **拒绝**：turn 结算 `Failed`，错误文案同时给出新旧 id（`ACP checkpoint belongs to agent '<old>' but this adapter is '<new>'`），不静默续接、不新开会话。
- D3（原 Q3）`mode`（`session/set_mode`）**支持**：`AcpAdapterConfig.mode: Option<String>`，会话建立后调用一次；L2 默认 `PermissionPolicy::AutoDeny`（L2 无 Waiting 通道，`Ask` 在 L2 中按 `AutoDeny` 处理）。
- D4（原 Q4）`steer`/`inject` 信号注入进行中的 prompt：ACP 无此能力 → 返回 `DurableError::invalid("ACP prompts cannot be steered while in flight; submit a new turn instead")`，不消费信号；宿主应把 steer 内容提交为下一个 turn。
- D5（原 Q5）elicitation（`elicitation/create`）**支持**：`Ask` 下与 permission 一样映射为 `Waiting`（`kind: "elicitation"`，`tool_call_id` 缺省，`options` 存 `requestedSchema`）；signal value 形状 `{"action":"accept","content":{...}} | {"action":"decline"} | {"action":"cancel"}`。`AutoAllow`/`AutoDeny` 下 elicitation 一律 `decline`/`cancel`（不自动填表）。**F6 限制中「elicitation M1 不映射」以本条为准。**
- D6（原 Q6）`session.suspend`/`Paused`：适配器不参与（durable 的 Paused 由 runtime/host 处理，ACP 无对应动词）。
- D7（原 Q7）**不写** `Commit.model_calls`：用量以 `output.usage` + 事件 `acp/usage` 记录；`output.usage` / L2 `result.usage` = ACP `PromptResponse.usage` 对象**原样透传**（F8 中收窄的字段形状以本条为准）。
- D8（原 Q8）测试后端用 `agentscope_durable::backend::TxnBackend::in_memory()`（`agentscope_durable::backend` 已公开，`agentscope-durable-worker/tests/worker_test.rs` 即用此路径）。
- D9（原 Q9）crate 名 `agentscope-durable-adapter-acp`；登记到根 `Cargo.toml` members、`[workspace.dependencies]`、`xtask` 的 `PUBLISH_ORDER`、`agentscope-rs` 门面 feature `durable-adapter-acp`。
- D10「有就支持」补强：会话操作按对端能力尽力而为 —— `session/set_mode`（`mode` 配置）、`session/set_config_option`（L2 参数 `configOption: {"id":..,"value":..}`）、`session/fork` / `session/rewind`（`AcpPeer` 暴露方法，对端未声明能力时以对端错误体现）；文件系统回调按 `FsPolicy::Root` 声明并执行；终端回调按 `TerminalPolicy::Host` 实现最小终端宿主；`initialize` 声明客户端支持 `fs`、`terminal`、`plan`、`elicitation.form`、`session.notices`、`session.compaction`。

---

## 附录 A：常量与默认值速查

| 名称 | 值 | 来源 |
| --- | --- | --- |
| `HARNESS_TYPE` | `"acp"` | `HarnessAdapter::harness_type() -> &'static str` |
| `STATE_VERSION` | `"acp-adapter/1"` | `AdapterCapabilities.state_version` / `ThreadBinding` 第三参 |
| `DEFAULT_DEFINITION_VERSION` | `"acp/1"` | `ThreadBinding` 第二参 |
| `DEFAULT_TOOL_NAME` | `"acp"` | L2 `ToolCall.name` |
| `DEFAULT_HARNESS` | `"acp"` / `acp:<profile-id>` | `DurableRuntime::with_adapter(name, …)` 的 name 与 `ThreadBinding.harness` |
| `DEFAULT_LEASE_TTL`（durable） | `30s`（`runtime.rs:31`，`MIN_LEASE_TTL=100ms`） | 心跳 `renew` 使用 |
| `HEARTBEAT_INTERVAL` 默认 | `10s`（最小 1s） | F12 |
| `CANCEL_GRACE` 默认 | `10s` | F7 |
| `INTERACT_TIMEOUT` 默认 | `30min` | F6 `WaitCondition.deadline` |
| `INITIALIZE_TIMEOUT` 默认 | `30s` | F1 |
| 保留事件前缀（禁止） | `session.` `thread.` `run.` `step.` | `backend/commit.rs::reject_reserved` |
| `Commit` 允许的 status | `Running`/`Waiting`/`Paused`/`Succeeded`/`Failed`/`Cancelled` | `Commit::validate` |
| `ExecutionState` | `SCREAMING_SNAKE_CASE`（`SUCCEEDED` 等） | `types/execution.rs` |

## 附录 B：与既有代码的对接点（实施时核对）

| 事项 | 位置 | 说明 |
| --- | --- | --- |
| 派发按 `frame.definition.harness()` | `crates/agentscope-durable/src/runtime.rs:715` | 注册名必须与 binding.harness 一致 |
| `settle_turn` | `crates/agentscope-durable/src/harness_adapter.rs:121` | 若日后写 `tools/results` 且存在 `Succeeded` 未 apply 工具，会经 `latest_run_id` 要求已记录 run（报 `Result application requires a recorded run`） |
| `ControlState` | `SessionBackend::control_state(lease) -> TurnControl{status, cancellation_requested}` | 心跳轮询用 |
| `Session::signal` | `crates/agentscope-durable/src/session.rs:206` | 宿主回复交互用；`Signal::new(id, key, value)` |
| `Waiting` 的取消结算 | `runtime.rs::settle_abandoned_cancel` | 未响应的取消由它收尾（F7） |
| ACP 客户端库用法 | `crates/agentscope-extensions-acp/src/acp_agent_cli.rs:74-90` | `AcpAgent::from_args([...])`、`Agent`/`Client` trait |
| ACP 依赖与 features | `crates/agentscope-extensions-acp/Cargo.toml:30` | `agent-client-protocol = 5.9.0`（就地声明） |
| 依赖登记/发布顺序 | 根 `Cargo.toml`、`xtask/src/main.rs` `PUBLISH_ORDER` | 见 §8.3 |
