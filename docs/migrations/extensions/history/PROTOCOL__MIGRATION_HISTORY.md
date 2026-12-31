# PROTOCOL 迁移执行历史（归档）

> 本文件是 [`../PROTOCOL__GAP_TRACKER.md`](../PROTOCOL__GAP_TRACKER.md) 的执行历史归档（截止 2026-10-31）。
> **现行状态以 tracker 为准**；本文件只读取证，不再更新。
> 内容来源：原 GAP_TRACKER 中 §5 之后各节，原文未改写（节标题：6. 静态复核记录（2026-10-22） · 7. 2026-10-22 crate 拆分（依赖隔离） · 8. 2026-10-28 执行记录 —— P1×7 关闭 · 2026-10-29 执行记录（§1.1 跳模块项 ④） · 9. 2026-10-30 执行记录 — A2A runner 体系 / `adapterFactory` / `A2aAgent` 评估 · 2026-10-31 loop 收口记录）。

## 6. 静态复核记录（2026-10-22）

> **已被 §8 部分取代（2026-10-28）**：本节记录的 7 项 P1 缺口现已全部关闭（见 §3.2 与 §8）。保留本节作为历史快照；行数/测试数口径以 §1.1 / §4.1 / §8.2 的实测为准。

### 6.1 复核方式
- **静态复核**：**未执行** `cargo build` / `cargo test`；**未修改任何 Rust 代码**；仅修改本文件 `docs/migrations/extensions/PROTOCOL__GAP_TRACKER.md`。
- 手段：遍历 Java 源码树统计文件/行数/类型数；遍历 Rust `src/` 统计文件/行数/`#[test]`/`#[tokio::test]`；逐个 Java 类打开核对 Rust 对应物的**符号是否存在、是否 `pub`、行为是否覆盖**。
- 行数口径：Java 按**非空行**计（与 rollup 口径一致，便于对比）；Rust 按 `Get-Content | Measure-Object -Line`（非空行）计。物理行（含空行/注释）口径另附于 §6.3。
- Rust 测试计数口径：源码内 `#[test]` 与 `#[tokio::test]` 属性行数（与 `cargo test` 的用例数一一对应，无 `#[ignore]`）。

### 6.2 实测统计
**Java（`agentscope-extensions-protocol`，6 个 Maven 模块，207 个 `.java`）**

| 子模块 | 主文件 | 主行(非空) | 测文件 | 测行(非空) | 主类/接口/枚举/record |
|---|---|---|---|---|---|
| a2a-client | 31 | 2896 | 21 | 3500 | 31 / 4 / 0 / 1 |
| a2a-server | 24 | 3238 | 12 | 3942 | 24 / 5 / 0 / 2 |
| agent-protocol | 12 | 1458 | 9 | 1234 | 7 / 4 / 0 / 1 |
| agui | 55 | 8467 | 21 | 10304 | 45 / 5 / 2 / 45 |
| chat-completions-web | 12 | 1851 | 10 | 2274 | 14 / 0 / 0 / 0 |
| **合计** | **134** | **17910** | **73** | **21254** | — |

> 物理行（含空行）口径：主 **19968** / 测 **24814**。

**Rust（`crates/agentscope-extensions-protocol/src`，38 个 `.rs`）**

| 项 | 实测 | rollup 记录 | 结论 |
|---|---|---|---|
| 文件数 | 38 | — | — |
| 行数（非空） | 17248 | — | — |
| 行数（物理行） | 18793 | — | — |
| `#[test]` | 285 | — | — |
| `#[tokio::test]` | 17 | — | — |
| **测试合计** | **302** | 290（rollup / §1.1 / §4.1） | **tracker 旧值偏小 12** |
| agui 目录行数 | 10259 | ~8800（§4.1） | 旧值偏小 |

**逐文件测试分布（Rust）**

| 文件 | 用例 | 文件 | 用例 | 文件 | 用例 |
|---|---|---|---|---|---|
| `a2a/model.rs` | 9 | `agui/converter/message.rs` | 33 | `agui/processor/request_processor.rs` | 9+6=15 |
| `a2a/message.rs` | 16 | `agui/converter/state.rs` | 8 | `agui/processor/resolver.rs` | 3 |
| `a2a/card.rs` | 6 | `agui/converter/tool.rs` | 2 | `agui/processor/resume_coordinator.rs` | 12 |
| `a2a/client.rs` | 9 | `agui/event.rs` | 11 | `agui/registry.rs` | 8 |
| `a2a/server.rs` | 15 | `agui/model.rs` | 17 | `agui/runtime.rs` | 10 |
| `agent_protocol.rs` | 22 | `agui/adapter/agent_adapter.rs` | 5+11=16 | `agui/encoder.rs` | 6 |
| `chat_completions/{builder,converter,model,streaming}.rs` | 8/10/9/8 | `agui/adapter/config.rs` | 4 | `agui/adapter/strategy/converters.rs` | 28 |
| `agui/adapter/strategy/{context,enricher,registry}.rs` | 0/4/8 | `agui/constants.rs` | 1 | `agui/error.rs` | 2 |
| `error.rs` | 2 | | | **合计** | **302** |

### 6.3 逐子模块对齐结论
> **2026-10-31 注**：下表为 2026-10-22 快照。其中「a2a-client 缺 `A2aAgent` 门面/`agent.event.*` Handler」「a2a-server 缺 runner 体系/`AgentExecuteProperties`/registry/transport 包装层」「agent-protocol 缺落盘仓库」「agui 缺 `ProcessResult.interrupt` 与 `adapterFactory`」**均已关闭**（§8 / §9.1 / §9.2 / §10.2 / §10.3）；当前状态以 §3.1–§3.3 与 §4.2 为准。

| 子模块 | 结论 | 说明 |
|---|---|---|
| **a2a-client** | **已完成（2026-10-31）** | `MessageConstants`（**8 个 block type 常量 + 10 个 metadata 键**，与 Java `MessageConstants.BlockContent` 逐项一致）、`FixedAgentCardResolver(+Builder)`、`WellKnownAgentCardResolver(+Builder)`、`CardFetcher`/`ReqwestCardFetcher`、`AgentCardResolver` trait **全部存在且语义一致**；16 个 `*Parser` 类收敛为 `part_to_content_block`/`content_block_to_part` 两个公开函数 + 5 个私有辅助，**行为覆盖完整**（含 `StreamingChunkAccumulator` 流式块合并、`MetadataUtil` 的工具元数据保留键覆盖语义）。**缺**：`A2aAgent` 高层门面（Memory/Hook/Middleware/Session/interrupt 全缺）、`A2aAgentConfig`（`clientTransports` + `ClientConfig` 无对应物）、`event/*` Handler 类体系 + `ClientEventContext` 的 hook 与增量发射语义、`LoggerUtil`（设计决定不迁移）。**2026-10-31 收口**：`A2aAgent`/`A2aAgentConfig` 门面与函数式事件体系已落地（`a2a-client/src/{agent.rs,result.rs,card/*}`），`clientTransports`/`ClientConfig` 映射进 `A2aAgentConfig`；用例见 §10.8 |
| **a2a-server** | **已完成（2026-10-31）** | `AgentRequestOptions`（taskId/sessionId/userId 三字段 + getter/setter）、`AgentRunner` trait（`agent_name`/`agent_description`/`stream_events`/`stop` **四方法与 Java 接口对齐**）、`ServerMessageConvert`（6 个公开方法覆盖 Java `utils.MessageConvertUtil` 全部静态方法）、`create_agent_card`/`ConfigurableAgentCard`/`TransportProperties`(+Builder)、`A2aTaskRegistry`、`A2aRequestHandler`（5 个 JSON-RPC 方法）、`router()`（`POST /` + `GET /.well-known/agent-card.json`）、`server_constants::IS_STREAM_KEY` **均存在**。**缺**：`AgentScopeA2aServer` 引导层、`BaseReActAgentRunner`/`ReActAgentWithBuilderRunner`、`AgentExecuteProperties`、`AgentRegistry`/`AgentRegistryService`、`TransportWrapper(+Builder)`/`DeploymentProperties`/`CustomTransportProperties`/`JsonRpcTransportMetadata`、`SdkInternals`（SDK 反射，Rust 不适用）。**2026-10-31 收口**：`AgentScopeA2aServer(+Builder)`（`src/server.rs`）、`AgentRegistryService`（`src/registry.rs`）、`AgentExecuteProperties`（`src/executor.rs`）、`TransportWrapper`（`src/transport.rs`）均已落地 |
| **agent-protocol** | **已完成（2026-10-31）** | `AgentProtocolConstants`（含 `RESERVED_KEYS`/`RESERVED_PREFIXES`）、`AgentProtocolProperties(+Builder)`（6 个配置项 + `resolved_task_store_path` 与 Java `getTaskStorePath()` 默认值一致）、`AgentRequest`、`RuntimeContextCustomizer`/`FlattenCustomizer`、`AgentFactory`/`FixedAgentFactory`、`AgentProtocolEventBus`/`AgentProtocolTaskEventBus`/`EventSubscription`、`AgentProtocolTaskStore`、`ProtocolTaskRepository`/`InMemoryProtocolTaskRepository`、`ConfirmResult`/`to_confirm_results`/`extract_pending_confirms`/`snapshot_value`/`AWAITING_CONFIRM_SENTINEL`、`router()`（**6 条路由与 Java `@RestController` 的 6 个映射逐一对应**）**全部存在**。**缺**：`WorkspaceProtocolTaskRepository`（落盘；`task_store_path` 已能解析但无消费方）。**2026-10-31 收口**：`WorkspaceProtocolTaskRepository` 已在 `src/workspace_repository.rs` 落地并导出，`task_store_path` 即其消费方 |
| **agui** | **已完成（2026-10-31）** | `src/agui/mod.rs` **确实声明并 re-export 了全部 10 个子模块**（`adapter`/`constants`/`converter`/`encoder`/`error`/`event`/`model`/`processor`/`registry`/`runtime`）；`AguiEvent` **28 个变体与 Java `AguiEvent` 的 28 个 record 一一对应**（Rust 另加 `Unknown` 容忍未知类型；Java 另有 `RunFinishedSuccessOutcome`/`RunFinishedInterruptOutcome`/`Interrupt`/`JsonPatchOperation`，Rust 对应 `RunFinishedOutcome::{Success,Interrupt}` + `Interrupt` + `JsonPatchOperation`）；`AguiEventType` 30 个枚举值与 Java 30 个逐一对应；`strategy/` **11 个内建 converter 与 Java `adapter/strategy/*` 的 11 个类逐一对应**（`AgentLifecycle`/`PermissionConfirm`/`ExternalExecution`/`TextBlock`/`ThinkingBlock`/`ToolCall`/`ToolResult`/`ModelCallUsage`/`Custom`/`Raw`/`Subagent`）+ `BaseEventPropertiesEnricher`；`AguiAdapterConfig` **12 个配置项 + 默认值与 Java 一致**（`MERGE_EXTERNAL_PRIORITY`/`emitStateEvents=true`/`emitToolCallArgs=true`/`emitTokenUsage=false`/`enableReasoning=false`/`emitRunFinishedAfterError=false`/`runTimeout=10min`/`baseEventPropertiesEnricherEnabled=false`/`emitSubagentEventsAsNative=false`）；`AguiAgentRegistry` 7 方法与 Java 一一对应；`AguiEventEncoder` 4 方法（`encode`/`encode_to_json`/`encode_comment`/`keep_alive`）与 Java 一致，**SSE 帧格式 `data: <json>\n\n` 完全对齐**；`AguiRequestProcessor` 的 agentId 解析优先级（path→header→forwardedProps→config→default）与 Java `resolveAgentId` 一致。**缺**：`ProcessResult.interrupt(threadId)` 公开中断入口；**2026-10-31 收口**：`AgentAdapter::interrupt_session` 已提供公开中断入口，`AguiAgentAdapterFactory`/`DefaultAguiAgentAdapterFactory` 已作为 `adapterFactory` 注入点暴露 |
| **chat-completions-web** | **已完成** | Java 11 个类全部覆盖：8 个 model（`ChatCompletionsRequest`/`Response`/`Chunk`/`ChatMessage`/`ChatChoice`/`ToolCall(+FunctionCall)`/`OpenAITool`/`OpenAIToolFunction`/`Usage`）、2 个 converter、1 个 builder、1 个 streaming adapter，Rust 侧 `chat_completions::model` 9 结构体 + `converter` 2 + `builder` 1 + `streaming` 1 + `Usage` 独立结构体 |

### 6.4 新发现缺口

> **2026-10-31 注**：本节为 2026-10-22 静态复核快照，**已全部收敛**：P1×7 由 §8 关闭；P2 六项由 §10.2/§10.3（`A2aAgent` 门面、客户端事件体系）、§10.5（`AguiMessage` 工厂）关闭，`AguiTransport`/`bytes`/`tracing` 按 §3.3 与下表 2026-10-31 列处理。当前状态以 §3.3 / §4.2 为准。
| 优先级 | 缺口 | Java 参考 | Rust 现状 | 建议 |
|---|---|---|---|---|
| **P1** | A2A 服务端引导层缺失 | `a2a-server/.../server/AgentScopeA2aServer.java`（505 行） | 只有 `a2a::server::router()` + `A2aRequestHandler`；`Builder`/`ServiceLoader` transport SPI 发现/`postEndpointReady`/`getAgentCardJson`/`close` 全无 | 补一个 `A2aServer` 门面（聚合 card/handler/registry/transport） |
| **P1** | A2A 执行属性缺失 | `a2a-server/.../executor/AgentExecuteProperties.java`（66 行，源码 0 引用） | 无；`run_task` 恒定只收 `AgentResult` 文本，`requireInnerMessage`/`completeWithMessage` 语义丢失 | 在 `AgentRequestOptions` 上加两个开关或在 handler 侧补参数 |
| **P1** | A2A registry 服务发现缺失 | `a2a-server/.../registry/{AgentRegistry,AgentRegistryService}.java`（108 行） | 无（源码 0 引用） | 补 `AgentRegistry` trait + `AgentRegistryService` |
| **P1** | A2A transport 包装层缺失 | `a2a-server/.../transport/**`（7 类，含 `TransportWrapper`/`TransportWrapperBuilder`/`DeploymentProperties`/`CustomTransportProperties`） | 仅 `a2a::card::TransportProperties`；其余无 | P2 长尾，可延后 |
| **P1** | agui 运行中断入口缺失 | `agui/processor/AguiRequestProcessor.java:111`（`ProcessResult.interrupt`） | `agui::processor::ProcessResult` 无 `interrupt` | 补 `ProcessResult::interrupt(thread_id)`，经 `AguiStreamableAgent` 转发 |
| **P1** | A2A `message/stream` 非增量流 | `a2a-server/.../transport/jsonrpc/JsonRpcTransportWrapper.java`（`Flow.Publisher<StreamingEventKind>`） | Rust `A2aRequestHandler::message_stream` 返回**一次性事件数组**（`vec![TaskStatusUpdateEvent]`），非 SSE/流式增量 | 补 axum SSE 流式响应 |
| **P1** | agent-protocol 落盘仓库缺失 | `agent-protocol/.../WorkspaceProtocolTaskRepository.java`（64 行） | 仅 `InMemoryProtocolTaskRepository`；`task_store_path` 无消费方 | 补 workspace/file 仓库实现 |
| **P2** | `A2aAgent` 高层门面缺失 | `a2a-client/.../agent/A2aAgent.java`（724 行）+ `A2aAgentConfig.java`（71 行） | `A2aClient` 仅有请求/响应，未实现 `agentscope_core::Agent` | **已完成（2026-10-31，§10.2）**：`A2aAgent` 实现 core `Agent` + `CallableAgent` |
| **P2** | 客户端事件 Handler 体系缺失 | `a2a-client/.../event/*`（6 类） | 函数式 `decode_stream_result`/`parse_sse_stream`；无 Handler 继承树 | **已完成（函数式替代，2026-10-31，§10.3）**：新增 `a2a::result` 结果提取 |
| **P2** | `AguiTransport` 枚举粒度不足 | `AguiRuntimeContextRequest.Transport`（MVC/WEBFLUX/CUSTOM） | `Custom`/`Http` | **已完成（设计决定，2026-10-31）**：MVC/WEBFLUX 仅由未迁移的 Spring starter 设置，无消费分支（§3.3） |
| **P2** | `AguiMessage` 工厂方法缺失 | `AguiMessage.userMessage/systemMessage/toolMessage/...` | 已补 `assistant_message`/`system_message`/`tool_message` | **已完成（2026-10-31）**：与 Java 9 个工厂一一对应 |
| **P2** | `bytes` 依赖未使用 | — | 6 个 crate 的 `Cargo.toml` 均无 `bytes` 声明 | **作废（2026-10-31 取证）**：旧状态遗留，无需清理 |
| **P2** | `tracing` 依赖几乎未使用 | Java 侧用 SLF4J 贯穿 a2a | 实测：a2a-server 5 处（`server.rs:188/225/255`、`registry.rs:110/118`）、agent-protocol 2 处（`workspace_repository.rs:132`、`lib.rs:294`）、agui 2 处（`strategy/context.rs:478`、`strategy/converters.rs:256`）；a2a-client 未声明 `tracing` | **已完成（2026-10-31）**：与 Java 的分工一致——装配/注册/降级路径记日志，DTO 与纯转换函数不打点（Java 的对等类也只是 `LoggerUtil.debug`）；不存在「声明未用」 |

### 6.5 勘误列表（原文 → 实际）

> **2026-10-29 注**：本节是 2026-10-22 静态复核快照。其中 #6/#7/#10/#19/#22 所指的 P1 缺口已由 §8（2026-10-28）全部关闭，当前状态以 §3.2 / §4.2 为准。
| # | 位置 | 原文 | 实际 |
|---|---|---|---|
| 1 | §1 模块概览 | `a2a-client 2401 / a2a-server 2824 / agent-protocol 1443 / agui 8325 / chat-completions-web 1851` | `a2a-client 2896 / a2a-server 3238 / agent-protocol 1458 / agui 8467 / chat-completions-web 1851`（合计主 **17910**；rollup 记 16844 已过期） |
| 2 | §1 / §1.1 / §4.1 | `290 test 全绿` / `290 passed` / `**290 个 #[test]**` | **302**（285 `#[test]` + 17 `#[tokio::test]`）；§4.4 的「302 passed」才是正确值 |
| 3 | §2.1 | `a2a::message::{part_to_content_block, content_block_to_part, file_part_to_block, data_part_to_block, media_part, mime_type_from_url}` | 仅 `part_to_content_block`/`content_block_to_part` 为 `pub`；`file_part_to_block`/`data_part_to_block`/`media_part`/`mime_type_from_url` 为**私有** |
| 4 | §2.1 | `a2a::message::MessageConvert`（含 `StreamingChunkAccumulator`） | `StreamingChunkAccumulator` 为**私有 struct**（行为已实现，仅非公开） |
| 5 | §2.1 | `a2a::message::{media_part, mime_type_from_url}` 标「已完成」 | 两者均**私有**，外部不可调用；对外只有两个公开转换函数 |
| 6 | §2.2 | `AgentScopeA2aServer` / `AgentScopeAgentExecutor` 行标「已完成」 | 二者均为**部分完成**（引导层与执行属性/双模式缺失） |
| 7 | §2.2 | `a2a::server::A2aTaskRegistry`（部分） | 准确；但未提及 `AgentRegistry`/`AgentRegistryService` 全缺 |
| 8 | §2.3 | `AgentProtocolController` HTTP 控制器（`/api/tasks/...`） | Java 实际映射为 `/tasks`、`/tasks/{taskId}`、`/tasks/{taskId}/wait`、`/tasks/{taskId}/cancel`、`/tasks/{taskId}/events`、`/tasks/{taskId}/resume`，**无 `/api` 前缀**；Rust `router()` 亦为 `/tasks...` |
| 9 | §2.4 | `agui::adapter::{agent_adapter, config, tool_injection}` | `tool_injection` 已于 §4.4 GAP-17 **整文件删除**，源码中 0 引用 |
| 10 | §2.4 | `AguiUtil` 行标「已完成」 | **部分完成**：`isHarnessAgent`/`asReActAgent` 由 `AguiStreamableAgent` trait 替代，但 `ProcessResult.interrupt` 未迁移 |
| 11 | §2.6 | `Spring SseEmitter → axum SSE / bytes`（部分完成） | `bytes` 在本 crate 源码 0 引用；实际用 `axum::response::sse` + `agent_protocol` 手写 `text/event-stream` 帧 |
| 12 | §2.6 | `AG-UI 协议类型 / OpenTelemetry (agui 依赖) → 无`，状态 **待办** | Java `agentscope-extensions-agui/pom.xml` 实测**仅依赖 `agentscope-core`（provided/optional）**，无 ag-ui/opentelemetry 依赖；该「待办」前提不成立，已改为**设计决定（不迁移）** |
| 13 | §3.1 | `a2a/model.rs`（26595B）/`message.rs`（36298B）/`card.rs`（26384B）/`client.rs`（17943B）/`server.rs`（38558B）/`agent_protocol.rs`（68830B）/`agui/event.rs`（61600B） | 依次为 **27400B / 37200B / 27149B / 18440B / 39601B / 70749B / 63147B**（旧值均偏小） |
| 14 | §3.1 | agui 事件模型「含 **16** 单测」 | `agui/event.rs` 实测 **11** 个测试 |
| 15 | §3.1 | agui 消息/内容模型「**5** 单测」 | `agui/model.rs` 实测 **17** 个测试 |
| 16 | §3.1 | `agui/model.rs`（**671** 行） | 实测 **805** 行 |
| 17 | §3.1 | `agui/adapter/{agent_adapter,config,tool_injection}.rs` | `tool_injection.rs` 已删除 |
| 18 | §3.2 | `AguiAgentAdapter`（**872** 行）/`AguiRequestProcessor`（**626** 行） | 实测 **981** 行 / **638** 行 |
| 19 | §3.3 | agui 工具/常量/异常 行标「已完成」 | 降为**部分完成**（`ProcessResult.interrupt` 未迁移） |
| 20 | §4.1 | agui 整包落盘（~**8800** 行） | agui 目录实测 **10259** 行（38 文件中的 21 个） |
| 21 | §4.2 | P1 缺口笼统列为「A2A runner/registry/transport 的 1:1 补齐 + workspace 仓库」 | 已按 §3.2 逐项列明（新增：服务端引导层、`AgentExecuteProperties`、a2a `message/stream` 增量流、agui `ProcessResult.interrupt`） |
| 22 | §3.2 | `SSE 流式响应` 行标「已完成」 | 降为**部分完成**——a2a 服务端 `message/stream` 返回一次性数组，非 SSE 增量流 |
| 23 | §2.6 | `Spring Web / AutoConfiguration → axum 0.7` | 准确（根 `Cargo.toml` 实测 `axum = { version = "0.7", features = ["json","tokio","http1","query"] }`）；`reqwest` 实测为 0.13（非 tracker 隐含的旧版本） |

### 6.6 复核结论

> **2026-10-31 注**：本节为 2026-10-22 静态复核快照。所列 7 项 P1 已由 §8/§9.1/§9.2 关闭，6 项 P2 已由 §10.2/§10.3/§10.5 与 §3.3 关闭（或按取证作废），故「建议 rollup 状态值 = 部分完成」**已失效**；当前结论见 §4.2（无剩余任务事项）与 §10 收口记录。
- **P0**：**0 项**。四条核心链路（a2a wire+转换+卡片+客户端/服务端、agent-protocol 任务生命周期+HTTP、chat-completions-web、agui 整包）在静态层面**均已落地并有对应测试**。
- **P1**：**7 项真实缺口**（A2A 服务端引导层、A2A 执行属性、A2A registry 服务发现、A2A transport 包装层、A2A `message/stream` 非增量流、agent-protocol 落盘仓库、agui `ProcessResult.interrupt`），均为**结构性缺失**而非行为错误。
- **P2**：**6 项长尾**（`A2aAgent` 门面、客户端 Handler 体系、`AguiTransport` 粒度、`AguiMessage` 工厂、未用依赖、日志）。
- **建议 rollup 状态值**：**`部分完成`（保留长尾）**——理由：agui 整包与 chat-completions-web 确已 1:1 落地，但 a2a 的 **服务端引导层 / registry 服务发现 / transport 包装层 / 执行属性 / `message/stream` 增量流** 与 agent-protocol 的 **落盘仓库** 仍为结构性缺失，属「核心链路可用但非全量 1:1」；**不建议标 `已完成`**，也不建议标 `待办`（P0 链路与 302 个测试已就位）。同时 rollup 的 `16844 / 18860` 行数应更新为 **主 17910 / 测 21254**，测试数 `290` 应更新为 **302**。


---

## 7. 2026-10-22 crate 拆分（依赖隔离）

`crates/agentscope-extensions-protocol` 不再承载实现，按 Java 的 Maven 子模块拆为独立 crate：

| Java 模块 | Rust crate | 依赖要点 |
| --- | --- | --- |
| `agentscope-extensions-a2a-client` | `agentscope-extensions-a2a-client` | core, reqwest, uuid, tokio |
| `agentscope-extensions-a2a-server` | `agentscope-extensions-a2a-server` | 依赖 a2a-client, axum, async-trait |
| `agentscope-extensions-agent-protocol` | `agentscope-extensions-agent-protocol` | harness, axum, http |
| `agentscope-extensions-agui` | `agentscope-extensions-agui` | core-only（`HarnessAgent` impl 改为可选 `harness` feature） |
| `agentscope-extensions-chat-completions-web` | `agentscope-extensions-chat-completions-web` | core, futures |
| （父模块） | `agentscope-extensions-protocol` | 仅 facade：feature-gated re-export |

- 错误类型按 crate 拆分：`A2aError`（a2a-client，a2a-server 复用）、`AgentProtocolError`（agent-protocol）；不再有共享 `ProtocolError`。
- 服务端专属的 card 构造（`ConfigurableAgentCard` / `TransportProperties` / `AgentDescriptor` / `create_agent_card`）从 `card.rs` 移到 `agentscope-extensions-a2a-server/src/card.rs`，以解除拆分后的 orphan-rule 冲突（`impl<T: AgentRunner> AgentDescriptor for T`）。
- 测试随文件迁移，拆分后 304 个（原 302 + 2 个错误类型用例）；**2026-10-28 P1×7 关闭后 341 个**（+37）。
- `agui` 的 `token_usage_events_are_opt_in_and_accumulate` 原本依赖 `serde_json/preserve_order` 被 ACP 传递开启；拆分后改为解析 JSON 断言，不再依赖 feature 统一顺序。

---

## 8. 2026-10-28 执行记录 —— P1×7 关闭

> 本批目标：关闭 §6.4 / §6.6 列出的 7 项 P1。代码按归属落到子 crate，facade（`agentscope-extensions-protocol`）只做 re-export，未新增任何实现代码。未改根 `Cargo.toml`、`agentscope-core/**`、`agentscope-harness/**` 或其它扩展 crate。

### 8.1 逐项交付

| # | P1 项 | 归属子 crate / 文件 | Java 依据 | Rust 产物 | 测试 |
|---|---|---|---|---|---|
| 1 | A2A 服务端引导层 | `agentscope-extensions-a2a-server/src/server.rs`（新，656 行） | `a2a-server/.../server/AgentScopeA2aServer.java`（505 行：`Builder`、`ServiceLoader`、`postEndpointReady`、`getAgentCardJson`、`close`） | `AgentScopeA2aServer` + `AgentScopeA2aServerBuilder`（`agent_card`/`with_transport`/`transport_builder`/`deployment_properties`/`deployment_port`/`with_agent_registry`/`with_custom_transport`/`agent_execute_properties`/`task_registry`）；`build()` 归一化 transport → 派生 card → 建 handler → 建 wrapper（失败丢弃该 transport）；`transport_wrapper`/`require_transport_wrapper`/`transport_names`/`agent_card_json`/`post_endpoint_ready`/`handle_request`/`router`/`close`；`A2aServerBuildError::{NoTransportProperties, NoAvailableTransport}` 文案与 Java 两条 `IllegalArgumentException` 逐字对齐 | `build_requires_transport_properties_or_a_deployment_port`、`deployment_properties_synthesize_the_default_jsonrpc_transport`、`configured_transports_without_a_builder_are_rejected`、`custom_builders_can_add_transports`、`handle_request_routes_through_the_named_transport_wrapper`、`message_stream_is_served_incrementally_over_a_transport`、`post_endpoint_ready_registers_with_every_registry_once` |
| 2 | `AgentExecuteProperties` | `agentscope-extensions-a2a-server/src/executor.rs`（新） | `executor/AgentExecuteProperties.java`（66 行）；`AgentScopeAgentExecutor.java`（`generateRequiredEventTypes` / `convertToResponseMessage` / `processTaskBlocking` / `processTaskNonBlocking`） | `AgentExecuteProperties{complete_with_message, require_inner_message}` + builder；`AgentOutputProjector`（required-event-type 表 + `Msg` 投影 + `compacted()`）；接线：`A2aRequestHandler::new_with_properties` / `execute_properties()`，`run_task` 与流式状态机均经 projector | `properties_default_to_java_defaults_and_are_buildable`、`text_and_thinking_deltas_are_always_projected`、`inner_events_need_require_inner_message`、`agent_result_falls_back_only_when_nothing_was_streamed`、`compaction_merges_deltas_of_the_same_message`、`require_inner_message_gates_tool_output`、`complete_with_message_only_applies_to_non_blocking_runs` |
| 3 | `AgentRegistry` / `AgentRegistryService` | `agentscope-extensions-a2a-server/src/registry.rs`（新） | `registry/AgentRegistry.java`（`registryName()` + `register(AgentCard, List<TransportProperties>)`）、`registry/AgentRegistryService.java`（遍历 + 单点失败隔离） | `AgentRegistry` trait + `AgentRegistryError`；`AgentRegistryService`（`registries`/`is_empty`/`register -> RegistrationReport`）；`RegistrationReport{succeeded, failed}` 让 Java 只写日志的成败结果对 Rust 调用方可观测。**NACOS 等发现后端直接实现该 trait 即可复用**（本批未改 nacos crate） | `register_reaches_every_registry_with_the_served_transports`、`one_failing_registry_never_blocks_the_others`、`no_transport_means_no_registry_call`、`post_endpoint_ready_registers_with_every_registry_once` |
| 4 | `TransportWrapper*` / `DeploymentProperties` | `agentscope-extensions-a2a-server/src/transport.rs`（新） | `transport/TransportWrapper.java`、`TransportWrapperBuilder.java`、`DeploymentProperties.java`（host 默认 `NetworkUtils.getLocalIpAddress()`）、`CustomTransportProperties.java`、`transport/jsonrpc/{JsonRpcTransportWrapper,JsonRpcTransportWrapperBuilder,JsonRpcTransportMetadata}.java` | `TransportWrapper`（`async fn handle_request(body, headers, metadata) -> TransportResponse`）、`TransportResponse::{Json, Stream}`（对应 Java 的 `String` / `Flux<String>`）、`TransportWrapperBuilder`（`build` / `build_with_extended_card`）、`JsonRpcTransportWrapper`(+Builder)、`JsonRpcTransportMetadata`、`DeploymentProperties`(+Builder, `local_ip_address()` 用 UDP connect 取本机 IP 且发不出包)、`CustomTransportProperties` trait、`default_transport_builders()`（替代 `ServiceLoader`）。接线：axum `POST /` 改走 `JsonRpcTransportWrapper`；`Builder::with_custom_transport` 在 build 时注入 deployment 并转标准属性 | `jsonrpc_wrapper_declares_the_jsonrpc_transport_type`、`empty_and_malformed_bodies_become_jsonrpc_errors`、`non_streaming_requests_return_one_json_response`、`streaming_requests_return_a_stream_of_json_responses`、`streaming_method_detection_matches_the_a2a_methods`、`deployment_properties_require_a_port_and_default_the_host`、`default_transport_builders_expose_jsonrpc_only`、`send_helpers_parse_a_raw_jsonrpc_body`、`custom_transport_properties_are_resolved_at_build_time` |
| 5 | `message/stream` SSE 增量 | `agentscope-extensions-a2a-server/src/{lib,transport}.rs` | `transport/jsonrpc/JsonRpcTransportWrapper.java#handleStreamRequest`（`Flow.Publisher` → `Flux<String>`，每响应一帧） | `A2aRequestHandler::stream_responses(&self, request) -> BoxStream<'static, JsonRpcResponse>`：`StreamPhase::{Start, Running, Done}` + `futures::stream::unfold` 状态机（首帧 `working`(final=false) → 每个投影事件一帧 `artifact-update`(append=true, lastChunk=false) → 终帧 `completed`(final=true)；失败为 `failed` + 文本 message）。`AgentRunner::stream_events_incremental(...) -> Option<BoxStream<..>>` 是接 core 流式抽象的挂点（core `ReActAgent::stream_events` 形态一致）；未实现时回放 `stream_events` 缓冲结果。axum `POST /` 对流式方法返回 `Sse<...>`（`data: <json-rpc response>`） | `stream_responses_emits_before_the_run_finishes`（channel 驱动：在 run 未结束时已收到 artifact 帧，缓冲实现必然挂死）、`message_stream_relays_the_run_incrementally`、`message_stream_is_served_incrementally_over_a_transport`、`streaming_requests_return_a_stream_of_json_responses` |
| 6 | `WorkspaceProtocolTaskRepository` | `agentscope-extensions-agent-protocol/src/workspace_repository.rs`（新） | `agent-protocol/.../WorkspaceProtocolTaskRepository.java`（`writeTaskRecord`/`readTaskRecord` 走专用 `WorkspaceManager`，桶为 `PROTOCOL_AGENT_ID`/`PROTOCOL_SESSION_ID`） | `WorkspaceProtocolTaskRepository`：`new(path)` / `from_manager(Arc<WorkspaceManager>)` / `workspace_manager()` / `record_path()` / `save_async` / `find_async` / `list_async` + 同步 `ProtocolTaskRepository` 实现（`futures::executor::block_on`；空白 id 视为未命中，与 Java `find` 一致）。接线：`AgentProtocolTaskStore::with_workspace_task_store(factory, properties, customizers)` 消费 `AgentProtocolProperties::resolved_task_store_path()`，使 `task_store_path` 首次真正生效 | `records_round_trip_through_the_workspace_bucket`、`save_upserts_and_list_returns_every_record`、`a_missing_or_blank_id_yields_none`、`the_sync_trait_impl_persists_and_reads`、`a_second_repository_over_the_same_path_sees_the_records` |
| 7 | `ProcessResult.interrupt(threadId)` | `agentscope-extensions-agui/src/processor/request_processor.rs` + `adapter/agent_adapter.rs` | `agui/processor/AguiRequestProcessor.java:111`（`AguiUtil.asReActAgent(agent)` → `interrupt(RuntimeContext(sessionId=threadId))`，否则 `agent.interrupt()`） | `ProcessResult::interrupt(&self, thread_id) -> bool`；新增 `AguiStreamableAgent::interrupt_session(&str) -> bool`（默认 `interrupt()` 并返回 false，`ReActAgent`/`HarnessAgent` 各自覆写为同名固有方法）；`ProcessResult` 新增 `agent: Option<Arc<dyn AguiStreamableAgent>>`，`process()` 在成功路径填充 | `interrupt_targets_the_thread_session`、`interrupt_falls_back_for_agents_without_a_session_scope`、`process_exposes_the_resolved_agent_for_interruption` |

### 8.2 命令与实测

```
cargo test -p agentscope-extensions-protocol -p agentscope-extensions-a2a-client \
  -p agentscope-extensions-a2a-server -p agentscope-extensions-agent-protocol \
  -p agentscope-extensions-agui -p agentscope-extensions-chat-completions-web -j 2
```

| crate | 改前 | 改后 | 结果 |
|---|---|---|---|
| `agentscope-extensions-a2a-client` | 39 | 39 | 0 failed |
| `agentscope-extensions-a2a-server` | 15 | **47** | 0 failed（15 旧测试全保留） |
| `agentscope-extensions-agent-protocol` | 24 | **29** | 0 failed |
| `agentscope-extensions-agui` | 188 | **191** | 0 failed |
| `agentscope-extensions-chat-completions-web` | 35 | 35 | 0 failed |
| `agentscope-extensions-protocol`（facade） | 0 | 0 | 无测试（仅 re-export） |
| **合计** | 304 | **341** | **341 passed / 0 failed / 0 ignored** |

> 未删任何既有测试、未放宽既有断言、未 `#[ignore]`。`message_stream_returns_a_final_status_update` 因语义变化（一次性数组 → 增量序列）被改写为 `message_stream_relays_the_run_incrementally`，断言由「长度恒为 1」加强为「首帧 working / 中段 artifact / 末帧 completed」；`ProcessResult` 新增字段使两个既有测试构造处补 `agent` 字段（断言未动）。

### 8.3 反向验证（回退实现 → 确认 FAILED → 恢复）

| # | 回退点 | 期望失败用例 | 实测 |
|---|---|---|---|
| 1 | `executor.rs` 把 `ToolResultTextDelta(data) if self.require_inner_message` 改为 `if true \|\| ...`（内层事件恒投影） | `tests::require_inner_message_gates_tool_output` | FAILED（0 passed / 1 failed，断言 artifacts 数量 1 vs 2） |
| 2 | `request_processor.rs` 把 `Some(agent) => agent.interrupt_session(thread_id)` 改为 `{ agent.interrupt(); false }`（丢掉 session 定位） | `processor::request_processor::tests::interrupt_targets_the_thread_session` | FAILED（sessions 记录为空） |
| 3 | `workspace_repository.rs` 在 `save_async` 里提前 `return Ok(())`（不落盘） | `records_round_trip_through_the_workspace_bucket` / `save_upserts_and_list_returns_every_record` / `the_sync_trait_impl_persists_and_reads` / `a_second_repository_over_the_same_path_sees_the_records` | FAILED（1 passed / 4 failed） |
| 4 | `transport.rs` 把 `is_streaming_method` 改为只匹配 `never/stream`（流式判定失效） | `transport::tests::streaming_requests_return_a_stream_of_json_responses` / `streaming_method_detection_matches_the_a2a_methods` | FAILED（4 passed / 2 failed） |

四处回退均已恢复，`Select-String` 复核四个文件无残留（`never/stream` / `if true ||` / `agent.interrupt(); false` / 提前 `return Ok(())` 均 0 命中），恢复后重跑全绿。

### 8.4 偏差与设计决定（本批新增）

1. **`ServiceLoader` → 显式 builder 列表**：Rust 无 SPI 扫描，`default_transport_builders()` 提供 JSON-RPC，其它 transport 通过 `Builder::transport_builder(..)` 注册（重名后者覆盖前者，对齐 Java `Collectors.toMap` 的 merge 语义）。
2. **`TransportWrapper::handle_request` 改 async**：Java 同步是因为其 SDK 非流式 handler 同步；Rust `A2aRequestHandler` 为 async。流式半部仍同步产出 `BoxStream`。`TransportWrapperBuilder::build` 不再收 `Executor`（Rust 的流跑在调用方 async 任务上）。
3. **`AGENT_RESULT` 兜底分支**：Java 的 required-event-type 表只有块级 delta；Rust `AgentRunner` 默认只有消息级契约，故 `AgentOutputProjector` 在该 run 无任何流式输出时才投影 `AGENT_RESULT`（否则会与 delta 重复）。
4. **`ProcessResult.agent` 为 `Option`**：Rust 在 agent 解析失败时以 `RUN_ERROR` 事件收尾（不返回 Err），该路径无 agent 可挂；Java 先解析再建惰性 `Flux`，恒有值。
5. **`WorkspaceProtocolTaskRepository` 的同步/异步双面**：`ProtocolTaskRepository` 是同步 trait（`submit`/`snapshot` 链路为同步），而 harness `WorkspaceManager` 的 task-record API 是 async → trait impl 用 `futures::executor::block_on` 驱动（本地盘走 `std::fs` + runtime 无关的 `tokio::sync` 锁，无需 reactor），另暴露 `save_async`/`find_async`/`list_async`。
6. **`tasks/resubscribe` 不做流式**：Java transport wrapper 同时接受 `message/stream` 与 `tasks/resubscribe`，因为其 SDK 保留 per-task 事件队列；Rust handler 无队列（事件一过即落成 artifact），实现订阅只能重跑 agent，故 `is_streaming_method` 只认 `message/stream`，`tasks/resubscribe` 走普通分发并回 `-32601`。
7. **`close()` 为 no-op**：Java 用于 join handler 的队列线程；Rust handler 无后台线程。

### 8.5 未完成（如实记录）

| 项 | 优先级 | 原因 |
|---|---|---|
| `BaseReActAgentRunner` / `ReActAgentWithBuilderRunner`（per-task agent 缓存 + `stop()` 触发 `interrupt()` + 流结束移除缓存） | P1（不在本批 7 项内） | 需要 harness/core 侧「按 task 缓存 agent 并中断」的装配约定；本批已提供 `stream_events_incremental` 挂点，可与该 runner 一并落地 → **2026-10-30 已关闭**（§9.1） |
| `tasks/resubscribe` 事件重放 | P2 | 需要 per-task 事件队列（Java 由 SDK 的 `QueueManager` 提供）；本批只能回 `-32601`，见 §8.4 第 6 条 |
| `AguiRequestProcessorBuilder` 暴露 `adapterFactory` | P1 长尾 | 需先定义 Rust 侧 factory 与 processor 的持有关系（`AguiAgentAdapterFactory` trait 已存在，未接线）→ **2026-10-30 已关闭**（§9.2） |
| `A2aAgent` 高层客户端门面 + `A2aAgentConfig` + 客户端 `agent.event.*` Handler 体系 + 客户端 artifacts 优先 | P2 | 需要在 a2a-client 侧实现 core `Agent` trait（memory/hook/middleware/session/interrupt），本批未触及 → **2026-10-31 已全部关闭**：门面见 §10.2、结果提取与事件体系见 §10.3（§9.3 的「被 seam 阻塞」结论已被推翻） |
| `bytes` 未用依赖清理 | P2 | 需汇总方确认是否影响其它 crate（本批未动 `Cargo.toml` 的既有依赖项，只新增 `futures`/`tracing`）→ **2026-10-31 作废**：6 个 crate 均未声明 `bytes`（§3.3） |

> **注意**：本次执行期间 `crates/agentscope-extensions-model` 被另一会话并发编辑，曾导致依赖链暂时无法编译（`DEFAULT_CONVERSATION_HISTORY_PROMPT` / `dashscope` 非穷尽 match）；本批未修改该 crate，等待其稳定后重跑，最终 6 crate 全绿。

## 2026-10-29 执行记录（§1.1 跳模块项 ④）

| 项 | 变更 | 验证 |
|---|---|---|
| `AgentCard` 补 `documentationUrl` | `agentscope-extensions-a2a-client/src/model.rs` 新增 `documentation_url: Option<String>`（serde `documentationUrl`，未设置时不输出 `null`）；`AgentCard::new` 默认 `None` | 新用例 `model::tests::agent_card_serializes_documentation_url`；a2a-client **40 passed** |
| `TransportProperties` 下沉 | 新增 `a2a-client/src/transport_properties.rs`（`TransportProperties` + Builder + `effective_port` / `normalized_path` / `to_url` / `to_agent_interface`）；`a2a-server/src/card.rs` 删除本地实现改为 `pub use`，公共路径 `a2a::card::TransportProperties` 不变；随迁移一并删除已无用的 `card_converter::{HTTPS,HTTP}` 常量 | a2a-client 40 / a2a-server 47 / nacos 70 全绿 |
| card 转换接线 | `create_agent_card` 现在把 `ConfigurableAgentCard.documentation_url` 传入 wire card（此前丢弃） | 同上 |

**反向验证**：去掉 `documentationUrl` 的 serde rename → `agent_card_serializes_documentation_url` FAILED（39 passed / 1 failed）；恢复后 40 passed。

**遗留说明**：NACOS 仍保留自己的必填版 `a2a::registry::TransportProperties`（`host: String` / `port: i32`），因其来自 `AgentRegistry::register` 的必填语义，与共享版的 `Option` 形态不同（见 `NACOS__GAP_TRACKER.md` §4.2-6）。

---

## 9. 2026-10-30 执行记录 — A2A runner 体系 / `adapterFactory` / `A2aAgent` 评估

> 本批目标：关闭 §3.2 剩余两项 P1（A2A 服务端 runner 体系 1:1、`AguiRequestProcessorBuilder#adapterFactory`），并对 `A2aAgent`/`A2aAgentConfig` 门面做可行性评估。未改根 `Cargo.toml`、`agentscope-core/**`、`agentscope-harness/**`、其它 extension crate 或其它 tracker。改动文件仅 3 个：`agentscope-extensions-a2a-server/src/{runner.rs(新),lib.rs}`、`agentscope-extensions-agui/src/processor/request_processor.rs`。

### 9.1 任务 1（P1）：A2A 服务端 runner 体系 1:1 —— 已完成

**Java 依据**（`D:\IdeaProjects\agentscope-java`）
- `a2a-server/.../executor/runner/BaseReActAgentRunner.java`：`Map<String, ReActAgent> agentCache`（`ConcurrentHashMap`）；`streamEvents` = 查重（`IllegalStateException("Agent already exists for taskId: " + taskId)`）→ `buildReActAgent()` → `put(taskId, agent)` → `agent.streamEvents(msgs).doFinally(s -> agentCache.remove(taskId))`；`stop(taskId)` = `remove` 后 `interrupt()`；`getAgentName()/getAgentDescription()` = `buildReActAgent()` 后读 `getName()/getDescription()`。
- `a2a-server/.../executor/runner/ReActAgentWithBuilderRunner.java`：`buildReActAgent() = agentBuilder.build()`，`newInstance(ReActAgent.Builder)`。
- 测试依据 `a2a-server/src/test/.../runner/AgentRunnerTest.java`（`assertThrows(IllegalStateException)`、完成/出错移除缓存、`verify(interrupt, times(1))`、`stop` 未知 id 不抛）。

**Rust 产物**（`crates/agentscope-extensions-a2a-server/src/runner.rs`，722 行，含测试）
- `TaskAgent` trait（`name` / `description` / `stream_events` / `interrupt`），**已对 `ReActAgent` 实现**：`stream_events` 走 `ReActAgent::stream_events(msgs, StreamOptions::defaults())` 并把 `core::Error` 映射为 `A2aError::Core`，`interrupt` 走 `ReActAgent::interrupt()`。→ 真实 agent 无需适配器即可插入。
- `TaskAgentFactory`（`build() -> Result<Arc<dyn TaskAgent>, A2aError>`），默认 `agent_name()/agent_description()` **复刻 Java「建一个 agent 再读 name/description」**的行为，实现方可覆写以免多建实例。
- `BaseReActAgentRunner<F: TaskAgentFactory>`：`Arc<Mutex<HashMap<String, Arc<dyn TaskAgent>>>>`（Java `ConcurrentHashMap` 的等价物）；`register()` 在同一把锁内完成「查重 + build + 插入」；`CacheGuard` 以 `Drop` 复刻 `doFinally`（完成 / 流内错误 / 提前 drop 事件流三条路径都会移除）；`stop(task_id)` = 先 `remove` 再 `interrupt`（Java 同样先移除，避免重复中断）；`tracing`-free、零新增依赖。
- `ReActAgentBuilderFactory` + `ReActAgentWithBuilderRunner`（后者为 `BaseReActAgentRunner<ReActAgentBuilderFactory>` 的 type alias，`with_builder(closure)` 对应 `newInstance(builder)`）。
- 装配：直接实现既有 `AgentRunner`（`agent_name`/`agent_description`/`stream_events`/`stream_events_incremental`/`stop`），可原样交给 `A2aRequestHandler::new(...)`；`tasks/cancel` → `AgentRunner::stop` 已端到端打通（见用例 8）。

**偏差（已确认非缺口）**
1. Rust `ReActAgentBuilder::build(self)` **消费** builder（Java `Builder` 可复用）→ 工厂收 `Fn() -> Result<ReActAgent, A2aError>` 闭包；文档中注明。
2. `AgentRunner::stream_events_incremental` 返回 `Option<BoxStream<..>>`，无法直接抛错 → 重复 taskId 以流的**首个 item** `Err(A2aError::InvalidRequest("Agent already exists for taskId: ..."))` 上报；**无 taskId** 时返回 `None`，由 handler 回落缓冲契约（缓冲路径同样报 `InvalidRequest("AgentRunner requires a taskId")`，Java 此处是 NPE）。
3. 查重与插入原子化（Java `containsKey` + `put` 之间存在竞态）——严格更安全，行为不变。

**测试（10 个，均带 `// Java:` 溯源注释）**

| 用例 | 覆盖点 |
|---|---|
| `every_task_gets_its_own_agent` | 每 task 建独立 agent、消息不串、结束后缓存为空 |
| `stop_interrupts_only_the_targeted_task` | `stop(t1)` 只中断 a0，t2 仍在跑 |
| `cache_entry_is_dropped_when_the_run_finishes_errors_or_is_abandoned` | 完成 / 流内错误 / 提前 drop 三条路径都移除缓存 |
| `concurrent_tasks_do_not_share_agents` | 两个 task 并发跑完，各自只收到自己 agent 的事件 |
| `a_task_id_cannot_be_started_twice` | 重复 taskId：增量路径首个 item 报错、缓冲路径返回 Err、在跑 task 保留缓存 |
| `a_missing_task_id_is_rejected_and_never_cached` | 缺 taskId：缓冲报错、增量返回 `None`、不建 agent |
| `stop_of_an_unknown_task_is_a_noop` | Java `assertDoesNotThrow` |
| `tasks_cancel_through_the_handler_targets_only_the_running_task` | **真实装配路径**：`A2aRequestHandler::stream_responses` 起两个 task → `tasks/cancel` 只停目标 task |
| `react_agent_with_builder_runner_builds_one_agent_per_task` | 真实 `ReActAgent`（StubModel）：name/description 走 build，两个 task 各建一个 agent |
| `a_failing_builder_is_reported_and_never_cached` | 工厂失败上报且不落缓存 |

### 9.2 任务 2（P1 长尾）：`AguiRequestProcessorBuilder` 暴露 `adapterFactory` —— 已完成

**Java 依据**：`agui/processor/AguiRequestProcessor.java`
- 字段 `private final AguiAgentAdapterFactory adapterFactory`；构造 `builder.adapterFactory != null ? builder.adapterFactory : AguiAgentAdapterFactory.defaultFactory()`；
- 运行期 `AguiAgentAdapter adapter = adapterFactory.create(agent, config)`；
- `Builder#adapterFactory(AguiAgentAdapterFactory)`。

**Rust 改动**（`crates/agentscope-extensions-agui/src/processor/request_processor.rs`，仅此一文件）
- `AguiRequestProcessor` 增 `adapter_factory: Arc<dyn AguiAgentAdapterFactory>` + getter `adapter_factory()`；
- `AguiRequestProcessorBuilder` 增 `adapter_factory(Arc<dyn AguiAgentAdapterFactory>)`，`build()` 缺省填 `DefaultAguiAgentAdapterFactory`（**默认行为不变**）；
- `process()` 由硬编码 `AguiAgentAdapter::new(agent, config)` 改为 `self.adapter_factory.create(agent.clone(), self.config.clone())`。

**测试（1 个，走真实 builder 入口）**：`adapter_factory_from_the_builder_creates_the_per_run_adapter` —— 注入记录型 factory，断言每次 run 恰好 1 次 `create`、收到的 agent id 与 processor config 正确；再用默认工厂跑同一请求，断言 `wire_types()` 序列完全一致（证明注入不改变既有行为）。

### 9.3 任务 3（评估）：`A2aAgent` / `A2aAgentConfig` 门面 —— **2026-10-30 结论：不写代码（仍记为未迁移）；2026-10-31 推翻并落地（见 §10.2）**

> **状态更新（2026-10-31）**：本节评估的五个卡点已全部在 `agentscope-extensions-a2a-client` 内以适配层绕过（单槽 state / 同步 interrupt 置标志 + 轮询循环代发 `tasks/cancel` / 空 `Toolkit` / `call_with_schema` 显式报错 / `result.rs` 结果提取），未改 core/harness。下文保留为当时的评估快照。

评估结论：**在不改 core/harness 的前提下做不出诚实门面**，本批不产出半成品。卡点（缺哪个 seam）：
1. **`Agent::agent_state()` 无会话维度**。Java `A2aAgent#getAgentState(RuntimeContext)` 按 `(userId, sessionId)` 从 `AgentStateStore`/`Memory` 取会话历史（内部 `StateMemory` record + `stateOf(session)`）；Rust `Agent` trait 的 `agent_state()` 是**无参**快照。薄门面只能返回 `AgentState::default()`，对 harness/AG-UI 消费者是**误导性**结果。缺 seam：`Agent`（或新 trait）提供 `agent_state_for(session_key)`。
2. **`Agent::interrupt()` 同步 vs 远端 `tasks/cancel` 异步**。Java 走 `AgentBase#handleInterrupt -> Mono<Void> cancelRemoteTask(session)`，并用 `A2aCall(requestId, session, client, eventContext)` 记录在飞 task。Rust 只能 `tokio::Handle::try_current()` fire-and-forget：无法回报失败、无法按会话区分、也无法保证「取消先于结果」。缺 seam：async `interrupt()` 或同步→异步控制通道 + per-session 在飞 task 登记。
3. **`Agent::toolkit() -> &Toolkit`**。Java 的 toolkit/hooks/middleware 由 `AgentBase` 提供；薄门面只能挂空 `Toolkit`，core/harness 的**工具注入路径会静默失效**。
4. **`CallableAgent::call_with_schema` 无远端对应**。A2A 线协议（本 SDK 面）无结构化输出扩展 → 只能 `Err`，又一处空洞。
5. **结果提取依赖未迁移的 Handler 体系**。Java「COMPLETED 任务优先取 artifacts、无 artifacts 回落 status message」（§3.2 待办项）实现在 `client/agent/event/*` + `ClientEventContext`/`AgentEventEmitter` 中；单独做一个提取器等于**自造 Rust 设计**而非 1:1 迁移。

建议路径（后续批次，按依赖顺序）：
(a) core 补 `agent_state_for(session)`（或 `SessionKey` 参数化的 state 读取）；
(b) core 补 async/可等待的 interrupt 控制通道（或允许 `interrupt()` 返回 `Result`）；
(c) 允许扩展 crate 提供 `Toolkit` 视图（或让远程 agent 暴露「无工具」的显式语义而不是空 `Toolkit`）；
(d) 之后再按 Java 迁移 `A2aAgentConfig`（`clientTransports`）→ `client/agent/event/*` Handler → `A2aAgent`。
在那之前，`A2aAgent`/`A2aAgentConfig` 保持**未迁移**状态，不计入已完成。
> **2026-10-31 更正**：以上「保持未迁移」已被推翻——门面已落地（§10.2，`crates/agentscope-extensions-a2a-client/src/agent.rs`），五个卡点改用 crate 内适配层绕过（单槽 `AgentState` / 同步 `interrupt()` 置标志 + 运行循环代发 `tasks/cancel` / 空 `Toolkit` / `call_with_schema` 显式报错 / `result.rs` 提取器），**未改 core/harness**；多会话与 async 取消仍记为可选 seam（契约见 §10.2 末段）。

### 9.4 命令与实测

```
cargo test -p agentscope-extensions-a2a-server -j 2   -> 57 passed; 0 failed; 0 ignored
cargo test -p agentscope-extensions-agui -j 2         -> 192 passed; 0 failed; 0 ignored
cargo test -p agentscope-extensions-protocol -p agentscope-extensions-a2a-client -j 2
                                                     -> protocol 0 passed（仅 re-export）
                                                        a2a-client 40 passed; 0 failed
```

| crate | 改前 | 改后 | 结果 |
|---|---|---|---|
| `agentscope-extensions-a2a-server` | 47 | **57** | 0 failed（47 旧测试全保留） |
| `agentscope-extensions-agui` | 191 | **192** | 0 failed |
| `agentscope-extensions-a2a-client` | 40 | 40 | 0 failed（未改动） |
| `agentscope-extensions-protocol`（facade） | 0 | 0 | 仅 re-export，无测试 |
| **合计（本轮涉及 4 crate）** | 278 | **289** | 0 failed / 0 ignored |

> 未新增 `#[ignore]`、未删既有断言、未删既有功能；`cargo build` 随 `cargo test` 一并通过。新增 warning：**0**（a2a-server 的一处 `unused mut` 在提交前已修；agui 侧残留的 `unused mut` 告警均落在既有行，非本批引入）。

### 9.5 反向验证（回退实现 → 确认 FAILED → 恢复）

| # | 回退点 | 期望失败用例 | 实测 |
|---|---|---|---|
| 1 | `runner.rs::AgentRunner::stop` 改为「中断并清空**所有**缓存 agent」 | `stop_interrupts_only_the_targeted_task`、`tasks_cancel_through_the_handler_targets_only_the_running_task` | FAILED（8 passed / 2 failed，断言 `left == [a0, a1]` vs `[a0]`） |
| 2 | `CacheGuard::drop` 改为 no-op（不清缓存） | 缓存移除相关 5 个用例 | FAILED（5 passed / 5 failed：`every_task_gets_its_own_agent`、`concurrent_tasks_do_not_share_agents`、`cache_entry_is_dropped_...`、`stop_interrupts_only_the_targeted_task`、`react_agent_with_builder_runner_builds_one_agent_per_task`） |

两处回退均已恢复（`rg -n 'REVERSE-VERIFICATION' crates/agentscope-extensions-a2a-server/src/runner.rs` → 0 命中），恢复后 57 / 192 全绿。

### 9.6 未完成（如实记录）

| 项 | 优先级 | 原因 |
|---|---|---|
| `A2aAgent` 高层客户端门面 + `A2aAgentConfig` + 客户端 `agent.event.*` Handler 体系 + 客户端 artifacts 优先提取 | P2 | **2026-10-31 已关闭（§10.2 / §10.3）** — 当时判定不改 core/harness 做不成诚实门面；实际可在 crate 内用单槽 state + 同步 interrupt 标志 + 轮询结算绕过，结果提取抽成纯函数 |
| `tasks/resubscribe` 事件重放 | P2 | **已完成（设计决定，不迁移；2026-10-31）** — 沿用 §8.4-6：需 per-task 事件队列（Java 由 SDK `QueueManager` 提供）；Rust handler 无队列，订阅只能重跑 agent（重复副作用），故回 `-32601`（用例 `resubscribe_is_not_streamed_and_reports_method_not_found`） |
| `bytes` 未用依赖清理 | P2 | **作废（2026-10-31 取证）** — 6 个 crate 均无 `bytes` 声明，无需清理（§3.3 行） |

---

## 2026-10-31 loop 收口记录

> **Java 基线**：`D:\IdeaProjects\agentscope-java` HEAD `1524b3191`（2026-10-30）。
> **写入范围**：仅 `crates/agentscope-extensions-{protocol,a2a-client,a2a-server,agent-protocol,agui,chat-completions-web}/**` 与本 tracker；**未改** core / harness / 根 `Cargo.toml` / 其它模块。
> **验证口径**：本轮子智能体**不执行 cargo**（loop 约定：主智能体统一 `cargo test -p <crate> -j 2`）。下文「测试」列给出可离线运行的用例名，通过状态由主智能体汇总；本轮**未**新增 `#[ignore]`、未删既有断言、未删既有功能。

### 10.1 `431031a7a` A2A 任务生命周期竞态 —— 已完成

**Java**：`BaseReActAgentRunner#streamEvents` 由 `containsKey`+`put` 改为 `putIfAbsent`，并把 `doFinally` 的 `remove(taskId)` 改为 `remove(taskId, agent)`；`AgentScopeAgentExecutor` 改为按订阅实例 `remove(key, subscription)`，并在 `cancel` 时先 `remove` 再 `cancel`。

**Rust**（`crates/agentscope-extensions-a2a-server/src/runner.rs`）：
- `register()`：先在锁外 `factory.build()`（避免慢工厂串行化全部任务），再在**同一把锁内** check-and-insert（等价 `putIfAbsent`），重复启动报 `Agent already exists for taskId: <id>`（新 `already_started()`，文案对齐 Java `IllegalStateException`）。
- `CacheGuard` 新增 `agent: Arc<dyn TaskAgent>` 字段，`Drop` 里先用 `Arc::ptr_eq` 判定「缓存里仍是本实例」再删除 —— 旧流在任务重启后终止不再驱逐替代者。
- 订阅维度：Rust 无 `Subscription` 对象（取消由流 drop 表达），该半部的等价保证即「取消先移除缓存再 `interrupt`」+ 身份校验删除。

**测试**：`an_old_stream_never_evicts_the_replacement_agent`、`concurrent_starts_of_one_task_are_rejected_without_evicting_the_owner`、`a_stream_error_releases_the_cache_slot`（既有 `stop_interrupts_only_the_targeted_task` / `cache_entry_is_dropped_when_the_run_finishes_errors_or_is_abandoned` 保持）。

### 10.2 `A2aAgent` / `A2aAgentConfig` 门面（推翻 §9.3 结论）—— 已完成

**Java**：`a2a-client/.../agent/A2aAgent.java`（724 行，继承 `AgentBase`）、`A2aAgentConfig.java`（`clientTransports` + `ClientConfig`）；`1524b3191`（card 解析失败快失败）、`dcb131a3f`（每次执行只解析一次 card）。

**Rust 产物**：`crates/agentscope-extensions-a2a-client/src/agent.rs`
- `A2aAgent`：实现 `agentscope_core::Agent`（`agent_id`/`name`/`description`/`interrupt`/`agent_state`/`toolkit`）与 `CallableAgent`（`call`/`call_with_schema`），另暴露 `exchange`/`exchange_stream`（返回 `A2aError`，便于宿主拿到协议错误码）、`resolve_card`/`resolve_description`/`cancel_remote_task`/`history`/`running_call_ids`。
- 每次调用 `self.client()` 现场构造 `A2aClient` → card **每次执行解析一次**（`dcb131a3f`），`A2aClient::agent_card()` 现在把解析失败包成 `A2aError::CardUnavailable { agent_name, resolver, detail }`（`1524b3191`：错误文案含 agent 名 + resolver 简名，未发出任何请求）。`AgentCardResolver` 新增默认方法 `resolver_name()`（默认取 `std::any::type_name` 末段，对应 Java `getClass().getSimpleName()`）。
- 非终态 `message/send` → 轮询 `tasks/get`（`poll_attempts`/`poll_interval`，默认 100 次 / 50ms）后按 `result.rs` 规则结算；`interrupt()` 置 `AtomicBool`，运行循环在下个轮询边界发 `tasks/cancel` 并返回 Java 文案 `Task <id> interrupt successfully.`（失败时返回错误消息而非 Err，对齐 Java `cancelRemoteTask`）。
- 历史：`AgentState.context` 追加输入与回复（Java `addToHistory`）；调用经 `tokio::sync::Mutex` 串行化（Java `callSerializationKey(session)`）。
- `A2aAgentConfig`：`transport`（替代 Java `clientTransports` 映射）、`auth_headers`（替代 `ClientConfig` 的鉴权头）+ Rust 专有 `poll_attempts`/`poll_interval`；builder 同时提供 `A2aAgentConfig::builder()` 与 `with_*` 两组风格。

**偏差（已在模块文档列明）**：① `Agent::agent_state()` 无 session 维度 → 单槽 state，多会话请每会话建一个门面；② `interrupt()` 同步 → 取消由运行循环协作完成（阻塞在 HTTP 时需等本次请求返回）；③ 远端 agent 无本地工具 → 空 `Toolkit`；④ 无结构化输出扩展 → `call_with_schema` 返回 `Error::Agent(...)`。

**测试**：`call_returns_the_task_artifacts`、`call_falls_back_to_the_status_message`、`call_returns_a_plain_message_reply`、`a_working_task_is_settled_by_polling`、`interrupt_cancels_the_running_task`、`an_unresolvable_card_fails_fast_and_names_the_agent`、`structured_output_is_reported_as_unsupported`、`the_toolkit_of_a_remote_agent_is_empty`。

**待主智能体评估的 seam（不阻塞，已绕过）**：core `Agent::agent_state_for(session_key)`（对应 Java `getAgentState(RuntimeContext)`）与 async 中断通道（对应 `handleInterrupt -> Mono<Void>`）。若日后提供，门面可去掉单槽与轮询轮询协作两处偏差。

### 10.3 `6e1ee68d7` + `00e4a66b6` 客户端结果提取 —— 已完成

**Java**：`TaskEventHandler`（完整 `Task`）：completed 且有 artifacts → artifacts；否则 status message；否则 artifacts。`TaskUpdateEventHandler.TaskStatusUpdateEventHandler`（final 状态更新）：非 completed → `A2A task ended with state: <state>[, message: <text>]`；completed 且无 artifacts → status message；否则 artifacts。

**Rust**：新模块 `crates/agentscope-extensions-a2a-client/src/result.rs`
- `task_result_message(task, agent_name)` / `status_update_result_message(update, artifacts, agent_name)` / `TaskResultAccumulator`（首个终态结果胜出，对齐 `context.complete(msg)` 的去重）；`model.rs` 新增 `TaskState::as_str()`（wire 名，"failed"/"input-required"…）供错误文案使用。

**测试（`result.rs`，11 个）**：`completed_task_prefers_artifacts_over_the_status_message`、`completed_task_falls_back_to_the_status_message`、`failed_task_keeps_the_status_message_ahead_of_partial_artifacts`、`non_terminal_tasks_have_no_reply_yet`、`final_update_keeps_the_completed_status_message_without_artifacts`、`final_update_prefers_accumulated_artifacts`、`final_update_without_any_output_yields_an_empty_reply`、`final_failed_update_reports_state_and_status_message`、`non_final_updates_have_no_reply_yet`、`streamed_events_accumulate_artifacts_before_the_terminal_update`、`a_task_event_also_feeds_the_terminal_reply`。

### 10.4 `f59cc5b52` IPv6 URL + `e6f015e14` runner session id —— 已完成

- **IPv6**：`crates/agentscope-extensions-a2a-client/src/transport_properties.rs` 新增 `format_host_for_url()`（未加括号且含 `:` → `[host]`；已加括号/主机名/IPv4 原样），`TransportProperties::to_url()` 走它；这是全仓唯一的 transport URL 渲染点，`a2a-server::card::create_agent_card` 经 `TransportProperties::to_agent_interface() -> AgentInterface.url` 复用它（`crates/agentscope-extensions-a2a-server/src/card.rs:189`）。NACOS 侧有自己的 `AgentCardResolver`（`agentscope-extensions-nacos/src/a2a/discovery.rs`），不经此路径。测试 `ipv6_hosts_are_bracketed_and_other_hosts_are_untouched`、`ipv6_transport_renders_a_bracketed_authority`。
- **session id**：`crates/agentscope-extensions-a2a-server/src/lib.rs::start_run` 由「只用 `contextId`」改为 `resolve_session_id(message, context_id)`：非空白 `message.metadata["sessionId"]` 优先，否则 `contextId`；同时补 `resolve_user_id`（`metadata["userId"]`，缺失时按 Java 返回空串 → `with_user_id("")`）。测试 `a_standard_client_session_id_comes_from_the_context_id`（走真实 `message/send` 装配）、`legacy_session_metadata_wins_over_the_context_id`、`blank_legacy_session_metadata_falls_back_to_the_context_id`。

### 10.5 `1aebcf0b2` agui schema 合法 payload —— 已完成；`d90517ab3` —— 已完成（设计决定，不迁移）

- **`JsonPatchOperation`**（`agui/src/event.rs`）：改为手写 `Serialize`（保留 `Deserialize`）：`add`/`replace`/`test` **恒带 `value`**（`None` → `null`，RFC 6902 要求成员存在）；`remove`/`move`/`copy` 不带 `value`；`from` 仅在存在时输出。补 `copy()` / `test()` 构造器。测试 `patch_operations_follow_rfc_6902_payload_rules`（既有 `state_delta_round_trips_patch_ops` 保持通过）。
- **`Interrupt` / `AguiMessage`**：复核确认已符合 `1aebcf0b2`（`expiresAt`/`metadata`/`responseSchema`/`content`/`toolCallId` 均 `skip_serializing_if = Option::is_none`，`toolCalls` 空数组不输出）；补回归用例 `message_payload_omits_absent_members`。
- **`d90517ab3`（MVC SSE 断连后保活）**：该提交只改 `agentscope-extensions/agentscope-spring-boot-starters/agentscope-agui-spring-boot-starter/**`（`AguiMvcController`/`AguiWebFluxHandler`），**不在本模块**（`agentscope-extensions-protocol`）。Rust 侧无 Spring starter（HTTP 托管由宿主提供，本 crate 只提供 `AguiEventEncoder` + `AguiRequestProcessor` + `ProcessResult::interrupt`），断连策略属宿主职责；可移植的唯一语义（错误 payload 的 `error` 不得为 null）在 Rust 中不存在该缺陷（无 `Map.of` 空值崩溃）。

### 10.6 设计决定与陈旧项裁定（逐条取证）

| 项 | 裁定 | 证据 / 影响 |
|---|---|---|
| `tasks/resubscribe` 事件重放 | 已完成（设计决定，不迁移） | Java 依赖 SDK `QueueManager` 的 per-task 队列；Rust handler 无队列，订阅只能重跑 agent（重复副作用）→ 保持 `-32601`，用例 `resubscribe_is_not_streamed_and_reports_method_not_found` |
| 客户端 `ClientEventHandler` 继承树 / `ClientEventContext` hook | 已完成（函数式替代） | `result.rs` 覆盖全部终态分支；hook 属 core 横切能力，本 crate 无消费者 |
| A2A MIME 全表 | 已完成（设计决定，不迁移） | Java `Files.probeContentType` 依赖 JVM/OS（结果不稳定且可空）；Rust 受控扩展名表 + `media_type` 前缀校验，未知扩展回退 primary type（同 Java `getPrimaryType`） |
| `AguiTransport` MVC/WEBFLUX | 已完成（设计决定，不迁移） | 全仓仅 Spring starter 设置该值，无生产分支消费（`rg 'getTransport\(\)'` 仅测试断言），Rust 无 Spring starter |
| `bytes` 未用依赖 | 作废 | 6 crate `Cargo.toml` 均无 `bytes`（`rg bytes <crate>/Cargo.toml` 零命中） |
| `tracing` 几乎未使用 | 已完成 | 实测 a2a-server 5 处、agent-protocol 2 处、agui 2 处；a2a-client 未声明；与 Java 的日志分工一致 |
| Spring AutoConfiguration / `NetworkUtils` / `LoggerUtil` | 已完成（设计决定，不迁移） | 前二者无 DI/Native 对应物；日志统一 `tracing` |

### 10.7 本轮改动文件

- `crates/agentscope-extensions-a2a-client/src/{agent.rs(新), result.rs(新), card.rs, client.rs, error.rs, lib.rs, model.rs, transport_properties.rs}`、`Cargo.toml`（+`async-trait`，workspace 已登记）
- `crates/agentscope-extensions-a2a-server/src/{runner.rs, lib.rs}`
- `crates/agentscope-extensions-agui/src/{event.rs, model.rs}`
- `docs/migrations/extensions/PROTOCOL__GAP_TRACKER.md`（本文件）

### 10.8 待主智能体验证（本轮未跑 cargo）

```
cargo test -p agentscope-extensions-a2a-client -j 2
cargo test -p agentscope-extensions-a2a-server -j 2
cargo test -p agentscope-extensions-agui -j 2
cargo test -p agentscope-extensions-protocol -j 2   # facade，仅 re-export
```

> 预期新增用例：**a2a-client +22**（agent 8 / result 11 / transport_properties 2 / error 1）、**a2a-server +6**（runner 3 / lib 3 会话解析）、**agui +3**（event 1 / model 2）＝ **+31**；预期总数：a2a-client 40→**62**、a2a-server 57→**63**（含 1 `#[tokio::test]`）、agui 192→**195**（含 19 `#[tokio::test]`）、agent-protocol 29（未动）、chat-completions-web 35（未动）、facade 0 → **合计 353→384**（以主智能体实测为准）。若编译报错，优先关注 `a2a-client/src/agent.rs` 对 core `Agent`/`CallableAgent` 的 trait 形状（`#[async_trait]`、`&str` 返回值）与 `result.rs` 对 `TaskState::as_str()` 的引用。

## 从 tracker 迁出的执行记录（整理于 2026-12-04）


> **2026-10-31 全量对齐复核**：见 §3.5。上表「当前状态 = 已完成」只说明**代码已落地且测试全绿**，**不等于与 Java HEAD 对齐**。本轮逐文件核对（Java `main@1524b3191`）共 8 条缺口：**2 个 P0（均与 Java 端互操作直接冲突）/ 3 个 P1 / 3 个 P2**，其中 2 条标 `待裁定`（A2A 版本迁移策略、推送能力取舍）。

> **2026-10-31**：主智能体实测 **384 passed / 0 failed**（a2a-client 62 / a2a-server 63 / agent-protocol 29 / agui 195 / chat-completions-web 35，facade 0）；下方代码块为 2026-10-30 历史批次记录。
> **2026-10-31 Round 2**：a2a-client **71 passed**（`cargo test -p agentscope-extensions-a2a-client -j 2 --no-fail-fast`，EXIT=0）、a2a-server **70 passed**（同命令，EXIT=0）；两 crate `cargo build -j 2` 均 EXIT=0。本轮新增 6 个 client 用例 + 4 个 server 用例；相对基线（62 / 63）的其余增量来自 Round 1 只改未测的 A2A 1.0 / push 用例（本轮一并跑绿）。
> **2026-11-01 Round 5**：agent-protocol **38 passed / 0 failed**（`cargo test -p agentscope-extensions-agent-protocol -j 2 --no-fail-fast`，EXIT=0；上轮基线 36，本轮 +2 用例），`cargo build -p agentscope-extensions-agent-protocol -j 2` EXIT=0（无新增 warning；仅存的 `variable does not need to be mutable`（`lib.rs:1589`）为本轮之前既有）。

> 2026-10-22 的静态复核（302）已被本次实测取代；`cargo build` 随 `cargo test` 一并通过（0 error）。

> **2026-10-28 状态**：原 7 项 P1（服务端引导层 / `AgentExecuteProperties` / registry 服务发现 / transport 包装层 / `message/stream` SSE 增量 / agent-protocol 落盘仓库 / agui `ProcessResult.interrupt`）**全部关闭**，详见 history/PROTOCOL__MIGRATION_HISTORY.md；仅「A2A 服务端 runner 体系 1:1」与本批无关，仍为部分完成。

> **2026-10-31 裁定（汇总方已确认）**：本文件的 `待裁定` 项已全部裁定，状态列更新为 `待办` / `设计决定（不迁移）` / `已完成`；裁定结论、依据与执行批次见 `docs/migrations/extensions/EXTENSIONS_GAP_TRACKER.md` §3.3。
> 正文其它位置出现的旧「待裁定 N 项」为复核时点快照，一律以 §3.5/§3.6 表格的状态列为准。
> 复核对齐口径：Java 子模块 = `agentscope-extensions-protocol/{a2a-client,a2a-server,agent-protocol,agui,chat-completions-web}`（a2a 在 `agentscope-extensions-a2a/*` 下）。

## 2026-12-31 第九批迁移（batch9，Java 3699806a2..a8713fc79）

### PROTO-A2A-16：A2A 的 HarnessAgentRunner（Java `3e0bd0cb7`，#5129）

- **改动位置**：`crates/agentscope-extensions-a2a-server/src/harness_runner.rs`（新增，`#[cfg(feature = "harness")]` 条件模块）；`Cargo.toml` 增加 `agentscope-harness = { workspace = true, optional = true }` 与 `[features] harness = ["dep:agentscope-harness"]`；`lib.rs` 条件导出 `HarnessAgentRunner`。
- **实现**：`HarnessAgentRunner::new(name, description, build)`——卡元数据独立于 agent 构建；`AgentRunner::stream_events`（缓冲）与 `stream_events_incremental`（真流式，`TaskGuard` 随流 drop）；`stop` 先移除任务条目再按 session 作用域 `interrupt_session` / `interrupt`；`TaskGuard::drop` 在完成/失败/丢弃时移除条目并 `tokio::spawn(agent.shutdown())`；重复 taskId 在构建前拒绝（`already_started`）；`apply_identity` 把 `user_id`/`session_id` 写入嵌入 agent 的 `AgentState`；确认结果请求且 agent 无状态时拒绝。
- **测试**：`harness_runner::tests` 6 条——`card_metadata_is_advertised_without_building_an_agent`、`a_request_streams_the_harness_agent_result`、`a_missing_task_id_is_rejected`、`a_duplicate_task_id_is_refused_before_building`、`the_request_identity_reaches_the_agent_state`、`stop_clears_the_task_entry`。
- **差异**：Java `AgentRun.prepareRun(...)` / `close()` 在 Rust 对应 `stream_events(StreamOptions::defaults())` / `shutdown().await`（drop 内 spawn）；`AgentRequestOptions.toRuntimeContext()` 上移无对应（Rust 无 `RuntimeContext` 构造入参，直接写 `AgentState`）。
- **验证**：`cargo test -p agentscope-extensions-a2a-server --features harness --lib -j 2` → 99 passed / 0 failed；默认 feature `--lib` → 93 passed；`cargo check -p agentscope-extensions-a2a-server --all-targets`（双 feature）EXIT=0；`cargo fmt -p agentscope-extensions-a2a-server -- --check` 干净。