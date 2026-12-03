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
| `d96bdfd69` (#4167) | 流式工具调用复用备用 ID | **仍有缺口** | OpenAI 侧按 slot 合并片段（`extensions-model/src/openai/mod.rs:1913` `tool_call_slot`），但 `:2079-2085` 的 `tool_use_block(fragment.id.clone(), …)` **不合成备用 id**；provider 省略 id 时会得到空 id（`core/src/message/block.rs:399` 不校验） |
| `f7769e2b7` (#4502) | 混合流式块保留 tool call ID | **部分** | 合并语义已具备（`tool_call_slot` 按 `index`/id/name 归并，`:1925-1965`）；缺的是 #4167 的备用 id 生成，两者应一起处理 |
| `d83fe60fd` (#4304) | 应用 filesystem routes 时保留 shell | **已等价** | `harness/src/agent/harness_agent.rs:1103` routes 与 `:1151` `disable_shell_tool` / `:1155` `with_shell_tool` 是独立字段，routes 不触碰 shell |
| `960a44b7f` (#4276) | 投影/物化时保留工作区文件权限 | **仍有缺口** | `harness/src` 内无 `set_mode`/`PermissionsExt` 命中 |
| `3f6ff9e6d` (#4261) | 沙箱释放后归档 daily memory | **待复核** | `harness/src/agent/memory/mod.rs:110` 有 `memory/archive/` 保留策略，但「是否在沙箱释放之后」未查实 |
| `c792de66d` (#2917) | 派生 agent 显式生命周期管理 | **已落地** | `harness/src/tool/agent_spawn.rs:340-347` `FinishedOnDrop`，`:737` `mark_finished`，`:1087` 清理已结算句柄 |
| `ef5653e19` (#2412) | 父取消时停止同步派生子代理 | **已落地** | `harness/src/tool/agent_spawn.rs:743`「Interrupts every live subagent (parent-level cancel)」，`:336` abort 即 drop future |
| `dbd99caa3` (#4475) | 子代理 RuntimeContext 传播 userId | **已落地** | `harness/src/tool/agent_spawn.rs:1447-1448`；测试 `:2984` `the_child_runtime_carries_the_parent_session_and_user_ids` |
| `f4e6a076b` (#4248) | skill catalog 放在对话历史之前 | **待复核** | `harness/src/agent/skill/runtime.rs:20` 有 catalog metadata 键，注入顺序未查实 |
| `cd8a21c4a` (#4272) | 迭代上限的总结请求做压缩 | **仍有缺口** | `core/src/agent/react_agent.rs:4877` `summarizing()` 只给未完成的 tool call 补错误结果并写一条固定文本（`:4908`），**不构造压缩后的总结请求、也不调用模型**；`:2394` 的 `MaxIterations` 分支直接返回 |
| `05679c5e3` (#4310) | journal discovery 跳过外来 head 文件 | **部分** | `harness/src/agent/session/storage.rs:394-415` `has_journal` 对不可读 marker 告警并回退（注释直接引用 #4310）；但 `store.rs:250` 的测试 `invalid_journal_objects_are_rejected` 显示外来值在**读取**时仍然是错误，discovery 阶段没有「跳过」过滤 |
| `5525ac1aa` (#4146) | native journal 路由到远端会话后端 | **仍有缺口** | `harness/src/agent/session/storage.rs:30` 有 shared/remote 命名空间注释，但无 journal 远端路由实现 |
| `ac49c29f8` (#4289) | 结构化文本调用走 list 重载 | **已等价** | 结构化入口只有一个 list 形式：`core/src/agent/agent_traits.rs:93` / `react_agent.rs:1301` `call_with_schema(Vec<Msg>, JsonSchema)`；文本便捷入口 `call_text`（`agent_traits.rs:144-146`）直接委托 `call`，不存在两套不等价入口 |
| `d29103b30` (#4399) | 上下文管理与恢复加固（128 文件） | **待复核** | 大提交，需按目录细分后再判 |
| `a067f5cd1` (#4218) | 跨 runtime 恢复排队 model call | **设计决定** | `durable/src/session_backend.rs:160` 有 `model_calls` 查询面；完整排队语义评估后不做（`MIGRATION_GAP_TRACKER` §10.1） |
| `5ef06fab9` (#4443) | 可恢复 agent 执行收口 | **待复核** | 大提交，与 #4522 同属 durable 契约定型 |
| `a8b1b2d66` (#4522) | 单写者运行时 + 最终契约 | **待复核** | 大提交；本轮已落地的三段式账本只覆盖 Hands 账本一层 |
| `75dc79af3` (#4402) | 可重放 Harness thinking 事件 | **仍有缺口** | `durable/src` 内无 `thinking` 命中 |
| `28c8a6a5c` (#4468) | 原子 session fork + RocketMQ 拓扑 | **部分** | `durable/src/delegation.rs:34` `fork_thread` 有线程级 fork；session 级原子 fork 未见 |
| `8d21758b9` (#4469) | OpenAI 不完整流检测 + durable 恢复验证 | **已落地（检测部分）** | `extensions-model/src/openai/mod.rs:2071` `truncated_stream()`、`:2687` 截断流必须重试 |
| `ab38ab561` (#4036) | agui document 工具错误往返 | **已落地** | `extensions-agui/src/converter/message.rs:446-451` document 引用渲染、`:487` 无文本失败结果 |
| `2fb5400ed` (#4297) | agui 出站序列化 data/file 媒体源 | **已落地** | `extensions-agui/src/converter/message.rs:179-199` `structured_media` 分支 |
| `0a577443f` (#4523) | 不再裁剪重发 transcript | **已落地（输入侧）** | `extensions-agui/src/adapter/agent_adapter.rs:256`「A front end resends the whole conversation on every run, so hand the agent only the…」 |
| `5a90f3670` (#4439) | Anthropic 迁到 ModelSchedulers | **不适用** | Rust 无 `ModelSchedulers` 概念；调度由 tokio 承担 |
| `7615b1828` (#4471) | 恢复陈旧 HTTP/2 连接且不重放请求 | **仍有缺口** | `extensions-model/src/openai` 内无 `http2`/`stale` 处理 |
| `5a7e8e533` (#4225) | JevClient 可配置 endpoint path | **已落地** | `extensions-judge/src/openai_decisions/client.rs:94`（去尾斜杠、去 `/decisions`） |
| `3713e9960` (#4409) / `5a315a9af` (#4266) | MCP 工具结果元数据 customizer | **仍有缺口** | `harness/src` 内无 `customizer` 命中 |
| `31d320049` (#4341) | PostgreSQL `listSessionIds` 转义 LIKE 通配符 | **已落地** | `extensions-postgresql/src/memory.rs:7`（`LIKE ... ESCAPE '!'`）、`:241` `like_escape_match` |
| `2c935368a` (#4176) / `119d53e01` (#4274) / `80926f92d` (#4435) | flaky 测试去抖 | **不适用** | 仅经验；Rust 用 `-j 2` 规避 |

## 2. 小结

- **已等价 / 已落地：15 条**（#4299、#4312、#4304、#2917、#2412、#4475、#4469、#4036、#4297、#4523、#4225、#4341，加上复核后的 #4208、#4289，以及 #4218 为设计决定）。
- **仍有缺口 / 部分：9 条**：
  - 明确缺口：`#4276`（tar 权限）、`#4146`（远端 journal）、`#4402`（thinking 事件）、`#4471`（HTTP/2 陈旧连接）、`#4266`/`#4409`（MCP customizer）、`#4167`（流式备用 tool-call id）、`#4272`（迭代上限总结请求）。
  - 部分：`#4502`（合并语义已在，缺备用 id）、`#4310`（有告警回退，无 discovery 跳过）。
- **不适用：4 条**（#4439 与三组 flaky）。
- **待复核：6 条**：`#4261`、`#4248`、`#4399`、`#4443`、`#4522`，以及 `#4468` 的 session 级 fork。

## 4. 复核记录（2026-12-04）

第一批 6 个小项已复核完：`#4208`、`#4289` 判定为**已等价**；`#4167`、`#4272` 为**仍有缺口**；`#4502`、`#4310` 为**部分**。
其中 `#4167` 与 `#4502` 是同一条主线（流式工具调用身份），建议一起修：在 `StreamIncrementer` 输出 tool call 时，对空 id 合成稳定备用 id。
`#4272` 改动面较大（要在迭代上限路径上申请模型做压缩总结），需先确认是否接受额外一次模型调用。

- **提交级覆盖已到 Java 最新版**（`8dc8a3186` = 本地 `main` HEAD，三批区间连续无空洞）。
- **实现级对齐未完成**：至少 5 条明确缺口、12 条待复核。因此不能声明「迁移全部完成」。
- 下一步（按收益/成本）：
  1. 先复核 12 条「待复核」中的小项（#4208、#4167、#4502、#4272、#4289、#4310），每条 0.5–1 人日。
  2. 三个大提交（#4399、#4443、#4522）需按目录细分后再立项。
  3. 5 条明确缺口按 tracker 优先级排期（#4276、#4146、#4471 为 P1/P2 候选；#4402、MCP customizer 视 Java 互通需求而定）。
