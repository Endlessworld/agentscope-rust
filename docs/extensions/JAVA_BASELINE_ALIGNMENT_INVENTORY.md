# Java 基线对齐盘点（第一、二批 ⚠️ 条目）

> 目的：回答「迁移是否全部完成」。基线（`8dc8a3186`）已与 Java HEAD 对齐，本文件只盘点**分析时标 ⚠️（部分迁移）** 的条目，给出**源码级现状**。
> 方法：逐条到 `crates/**` 取证（`rg` + 读代码），只记录实际命中的证据；证据不足以判定的标 **待复核**，不当作已完成。
> 基线文档：`.agentscope/workspace/java-migration/00-index.md`（三批 90 个有效提交）。
> 结论口径：**已等价**（Rust 结构上不存在该缺陷）/ **已落地**（有对应实现与测试）/ **仍有缺口**（未实现）/ **不适用**（Rust 无对应概念）/ **设计决定**（评估后不做）/ **待复核**（本轮未查实）。

## 1. 总表

| Java 提交 | 主题 | 结论 | 证据（`文件:行`） |
|---|---|---|---|
| `693b4d3c4` (#4299) | 工具返回 `ContentBlock` 而不是 JSON 序列化 | **已等价** | `core/src/tool/result.rs:47`（`Vec<ContentBlock>`）、`:70` `structured_result(output: Vec<ContentBlock>)` |
| `13b9354f1` (#4208) | 派生子代理工具名大小写/空格不冲突 | **已等价** | Rust 不为每个子代理派生工具名：只有固定的 `agent_spawn`/`agent_send`/`agent_list`（`harness/src/agent/middleware/subagents.rs:380-383` 直接替换 `%s`），因此不存在派生名碰撞面；`agent_generate.rs:53` 的 `sanitize_name` 另外对用户给定的名字做归一化，`:140` 还拒绝重名 |
| `88a672a83` (#4312) | 流事件类型不可变并校验 | **已等价** | `core/src/agent/stream_options.rs:68-76` 字段私有 + builder（`:215`），外部无法改集合 |
| `d96bdfd69` (#4167) | 流式工具调用复用备用 ID | **已落地** | `extensions-model/src/openai/mod.rs:1646` `synthetic_tool_call_id` / `:1651` `resolve_tool_call_id`：flush 时对空 id 合成 `tool_call_<uuid>`（流式事件与最终消息出自同一 block，天然一致）；非流式 `completion_to_response` 同 helper；Anthropic（`anthropic/parser.rs:273-280`、`anthropic_async/mod.rs:462-468`）与 DashScope（`dashscope/parser.rs:43-45`）补空 id 兜底。回归测试 `a_streamed_tool_call_without_an_id_gets_a_stand_in` |
| `f7769e2b7` (#4502) | 混合流式块保留 tool call ID | **已落地** | 归并本就按块归属（`tool_call_slot` 按 `index`/id/name，`openai/mod.rs:1913`）；补回归测试 `a_chunk_that_ends_one_call_and_starts_the_next_keeps_their_ids`（同一 chunk 携带 A 的尾部参数 + B 的头且无 `index`：A 的参数必须落到 A） |
| `d83fe60fd` (#4304) | 应用 filesystem routes 时保留 shell | **已等价** | `harness/src/agent/harness_agent.rs:1103` routes 与 `:1151` `disable_shell_tool` / `:1155` `with_shell_tool` 是独立字段，routes 不触碰 shell |
| `960a44b7f` (#4276) | 投影/物化时保留工作区文件权限 | **已落地** | `helpers.rs` 新增 `ProjectionFile{mode}` + `source_file_mode`（unix 读 `PermissionsExt`，非 unix 保持 0o644），ustar 头写真实 mode，且纳入投影 hash；测试 `projection_preserves_the_source_file_mode`（unix） |
| `3f6ff9e6d` (#4261) | 沙箱释放后归档 daily memory | **不适用（已等价）** | `middleware/memory_maintenance.rs:300` 在 `on_agent` 周期执行归档→`memory/archive/`；Rust 无「沙箱释放」生命周期，工作区直接落盘，下次启动即归档 |
| `c792de66d` (#2917) | 派生 agent 显式生命周期管理 | **已落地** | `harness/src/tool/agent_spawn.rs:340-347` `FinishedOnDrop`，`:737` `mark_finished`，`:1087` 清理已结算句柄 |
| `ef5653e19` (#2412) | 父取消时停止同步派生子代理 | **已落地** | `harness/src/tool/agent_spawn.rs:743`「Interrupts every live subagent (parent-level cancel)」，`:336` abort 即 drop future |
| `dbd99caa3` (#4475) | 子代理 RuntimeContext 传播 userId | **已落地** | `harness/src/tool/agent_spawn.rs:1447-1448`；测试 `:2984` `the_child_runtime_carries_the_parent_session_and_user_ids` |
| `f4e6a076b` (#4248) | skill catalog 放在对话历史之前 | **待复核** | `harness/src/agent/skill/runtime.rs:20` 有 catalog metadata 键，注入顺序未查实 |
| `cd8a21c4a` (#4272) | 迭代上限的总结请求做压缩 | **已落地** | core 新增 `summarize_at_iteration_limit`（`react_agent.rs:4880`：压缩后上下文 + 收尾指令，`max_attempts=1`，成功才替换固定文案、失败回落；不写回 context）；harness `builder.rs` 新增 `reducible = Reasoning\|Summary`（摘要请求同样走驱逐/压缩，任务投影仍仅 Reasoning），`compaction.rs::find_message_based_cutoff` 保留最新一条。测试 `max_iterations_asks_the_model_for_a_summary`、`max_iterations_falls_back_when_the_summary_call_fails` |
| `05679c5e3` (#4310) | journal discovery 跳过外来 head 文件 | **已落地** | `session/storage.rs` 新增 `has_foreign_head`（能读出但解析不成 `Head` 即外来），`collect_sessions` warn+跳过；测试 `discovery_skips_a_directory_written_by_someone_else` |
| `5525ac1aa` (#4146) | native journal 路由到远端会话后端 | **已落地** | `filesystem/spec.rs:246-262` 把 `.agentscope/`（含 sessions/journal）路由到 `session-log` overlay（shared store upper + 本地模板），journal store 用的是同一 `Arc<dyn Filesystem>`（`harness_agent.rs:2558`）；路由测试见 `spec.rs:674` |
| `ac49c29f8` (#4289) | 结构化文本调用走 list 重载 | **已等价** | 结构化入口只有一个 list 形式：`core/src/agent/agent_traits.rs:93` / `react_agent.rs:1301` `call_with_schema(Vec<Msg>, JsonSchema)`；文本便捷入口 `call_text`（`agent_traits.rs:144-146`）直接委托 `call`，不存在两套不等价入口 |
| `d29103b30` (#4399) | 上下文管理与恢复加固（128 文件） | **待复核** | 大提交，需按目录细分后再判 |
| `a067f5cd1` (#4218) | 跨 runtime 恢复排队 model call | **设计决定** | `durable/src/session_backend.rs:160` 有 `model_calls` 查询面；完整排队语义评估后不做（`MIGRATION_GAP_TRACKER` §10.1） |
| `5ef06fab9` (#4443) | 可恢复 agent 执行收口 | **待复核** | 大提交，与 #4522 同属 durable 契约定型 |
| `a8b1b2d66` (#4522) | 单写者运行时 + 最终契约 | **待复核** | 大提交；本轮已落地的三段式账本只覆盖 Hands 账本一层 |
| `75dc79af3` (#4402) | 可重放 Harness thinking 事件 | **已落地** | thinking 本就随 assistant 消息进 journal；缺口在 ACP 回放渲染：`extensions-acp/src/session.rs::replay_messages` 现把 `Assistant+Thinking` 映射为 `AgentThoughtChunk`；测试 `acp_load_replay_test::session_load_replays_the_thinking_it_streamed` |
| `28c8a6a5c` (#4468) | 原子 session fork + RocketMQ 拓扑 | **部分** | `durable/src/delegation.rs:34` `fork_thread` 有线程级 fork；session 级原子 fork 未见 |
| `8d21758b9` (#4469) | OpenAI 不完整流检测 + durable 恢复验证 | **已落地（检测部分）** | `extensions-model/src/openai/mod.rs:2071` `truncated_stream()`、`:2687` 截断流必须重试 |
| `ab38ab561` (#4036) | agui document 工具错误往返 | **已落地** | `extensions-agui/src/converter/message.rs:446-451` document 引用渲染、`:487` 无文本失败结果 |
| `2fb5400ed` (#4297) | agui 出站序列化 data/file 媒体源 | **已落地** | `extensions-agui/src/converter/message.rs:179-199` `structured_media` 分支 |
| `0a577443f` (#4523) | 不再裁剪重发 transcript | **已落地（输入侧）** | `extensions-agui/src/adapter/agent_adapter.rs:256`「A front end resends the whole conversation on every run, so hand the agent only the…」 |
| `5a90f3670` (#4439) | Anthropic 迁到 ModelSchedulers | **不适用** | Rust 无 `ModelSchedulers` 概念；调度由 tokio 承担 |
| `7615b1828` (#4471) | 恢复陈旧 HTTP/2 连接且不重放请求 | **已等价** | Rust 客户端不会重放已写入的请求体：`async-openai` 未启用 `backoff`（`extensions-model/Cargo.toml:36`），reqwest 0.13 未开 `http2` feature，楔旧池连接只会在「请求未发出」时由 hyper 透明重建；`openai/mod.rs:77-85` 已有 connect/read timeout + `tcp_keepalive` |
| `5a7e8e533` (#4225) | JevClient 可配置 endpoint path | **已落地** | `extensions-judge/src/openai_decisions/client.rs:94`（去尾斜杠、去 `/decisions`） |
| `3713e9960` (#4409) / `5a315a9af` (#4266) | MCP 工具结果元数据 customizer | **已落地** | `harness/src/agent/mcp_content.rs` 新增 `METADATA_MCP_RESULT_META`、`McpToolResultContext`、`McpToolResultCustomizer`、`customized_result_metadata`（按序叠加、丢弃 null、无 customizer 则不暴露）；`mcp.rs` 的 `McpMetaPropagationOptions.result_customizers` + 桥接处附加；测试 `customizers_shape_the_exposed_result_metadata` |
| `31d320049` (#4341) | PostgreSQL `listSessionIds` 转义 LIKE 通配符 | **已落地** | `extensions-postgresql/src/memory.rs:7`（`LIKE ... ESCAPE '!'`）、`:241` `like_escape_match` |
| `2c935368a` (#4176) / `119d53e01` (#4274) / `80926f92d` (#4435) | flaky 测试去抖 | **不适用** | 仅经验；Rust 用 `-j 2` 规避 |

## 2. 小结

- **已等价 / 已落地：24 条**（上轮 17 条 + 本轮 #4276、#4402、#4146、#4310、#4266/#4409、#4471、#4272）。
- **仍有缺口：0 条**。
- **不适用：5 条**（#4439、三组 flaky、#4261）。
- **待复核：5 条**：`#4248`、`#4399`、`#4443`、`#4522`，以及 `#4468` 的 session 级 fork。

## 4. 复核记录（2026-12-04）

第一批 6 个小项已复核完：`#4208`、`#4289` 判定为**已等价**；`#4167`、`#4272` 为**仍有缺口**；`#4502`、`#4310` 为**部分**。
其中 `#4167` 与 `#4502` 是同一条主线（流式工具调用身份），建议一起修：在 `StreamIncrementer` 输出 tool call 时，对空 id 合成稳定备用 id。
`#4272` 改动面较大（要在迭代上限路径上申请模型做压缩总结），需先确认是否接受额外一次模型调用。

第二批 2 个小项（流式工具调用身份）**已修完**：
- `#4167`：OpenAI 流式 flush 与**非流式**统一走 `resolve_tool_call_id`（空 id → `tool_call_<uuid>`），所有 provider 的 block 不再带空 id；流式事件与最终消息出自同一 block，不存在「快照与最终各生成一个 id」的原缺陷。
- `#4502`：Rust 归并本就按块归属（`tool_call_slot`），无 Java 的「按当前累加状态发射」错位面；补回归测试把该性质钉住。
- 验证：`agentscope-extensions-model` lib 全绿（openai 71、anthropic/dashscope/responses 203）、`cargo check -p agentscope-extensions-model --all-targets` EXIT=0。

- **提交级覆盖已到 Java 最新版**（`8dc8a3186` = 本地 `main` HEAD，三批区间连续无空洞）。
- **实现级对齐未完成**：至少 6 条明确缺口、1 条部分、6 条待复核。因此不能声明「迁移全部完成」。
- 下一步（按收益/成本）：
  1. 继续复核「待复核」小项（`#4272`、`#4310` 已判，剩 `#4261`、`#4248`），每条 0.5–1 人日。
  2. 三个大提交（#4399、#4443、#4522）需按目录细分后再立项。
  3. 明确缺口按 tracker 优先级排期（#4276、#4146、#4471 为 P1/P2 候选；`#4272` 需先裁定是否接受额外一次模型调用；#4402、MCP customizer 视 Java 互通需求而定）。
