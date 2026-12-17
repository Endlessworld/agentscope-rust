# 0.4.0 升级须知

适用对象：从 0.3.x 升级到 0.4.0 的调用方、部署方与 ACP 预编译包使用者。

0.4.0 **沿用 0.3.0 的会话格式**：journal 事件封装与头部仍是 v2
（`JournalEvent::SCHEMA_VERSION = 2`、`SessionHeader::FORMAT_VERSION = 2`），0.3.0 写入的会话
不需要迁移器即可读取。本次升级以**新增能力与行为修正**为主，需要检查的点集中在工具入参/输出、
事件与状态消费、ACP 新方法与 durable wire schema 增量。

## 1. 兼容性总览

| 项目 | 变化 |
| --- | --- |
| 会话数据 | 格式不变（v2）；0.3.0 → 0.4.0 直接读，无迁移器 |
| crate 版本 | workspace 全部 crate 同步到 `0.4.0`，内部 path 依赖的 `version` 要求已一并更新 |
| 新增 crate | `agentscope-extensions-a2ui`（A2UI v1.0 协议扩展） |
| 依赖升级 | `jsonschema` 0.30 → 0.66；`agent-client-protocol` 5.0.0 → 5.9.0（schema 1.25.0） |
| 会话词表 | 新增 `x.rust.message.updated`（改写已有消息的事实事件，无旧名别名） |
| durable wire schema | 增量字段：`commit.changes`（`phaseChanges`）、`frame.toolPhases`、`turn` 的 `phases` 等，见 `docs/schema/` |

## 2. 行为变更（需要检查调用点）

1. **`edit_file` 入参改为 `{files: {path: [{old_string, new_string, replace_all?}]}}`**（按文件分组批量）。
   旧 `operations` 批量与扁平形态保留在反序列化层兼容，但模型可见 schema 与描述已更新；
   依赖 `operations` 工具 schema 的提示词/客户端需同步。
2. **`read_file` 输出变化**：内容行带行号；支持结构大纲模式（按 `limit` 判定）与大纲行区间；
   新增目录读取（子目录文件数 + 文件行数/字符数统计），目录读取失败回退为列表。
3. **`#[tool]` 支持 `async fn`**：生成 `FunctionTool::new_async`，异步 handler 直接 `.await`；同步函数行为不变。
4. **改写消息不再重发 `tool/result` / `message/*`**：同 message id 的内容改写改为记录
   `x.rust.message.updated`（`MessageAppended` 载荷，`required=false`），投影中按同 id 原位替换。
   消费 journal 的一方需能忽略未知事件类型或显式处理它；durable 不再把改写误判为新工具结果。
5. **`TaskStatus` 新增 `Interrupted`**（非终态、可恢复）：`settle_stranded` 与孤儿清扫写 `Interrupted`；
   显式取消仍是 `Cancelled`（终态、不可恢复）。agent-protocol 映射已补齐；
   对 `TaskStatus` 做穷举匹配或依赖旧 `Failed` 迁移的消费方需要更新。
6. **子代理子会话键改为实例粒度**（`sub-<uuid>`，同类型多实例不再共用 journal）；升级前无 `prompt` 的旧任务记录
   不被自动恢复（仍可 `agent_send` 手动唤醒）。`session/load`、v1/v2 `session/resume` 会自动续跑可恢复子代理，
   回放卡片带 `_meta.interrupted`。
7. **ACP 协议面扩展**：`agent-client-protocol` 5.9.0（schema 1.25.0），新增 `session/rewind`、quota 通知、
   按 cursor 分叉会话、`auth/status` 账户信息与状态变更推送、模型/工具耗时与 token 明细（usage `_meta.animus`）、
   MCP over ACP 请求回传 `sessionId`/`toolCallId`；客户端需容忍未知通知/方法或接入。
8. **`execute` 工具行为**：`background=true` 立即转后台；输出截断保留头尾、杀进程组、可注入 shell 前缀
   （`--shell-prefix`）；pwsh 过滤 CLIXML 并保留错误原文。`title` 仍为必填（仅提示词改为意图摘要约束）。
9. **模型层行为**：OpenAI schema 展平、reasoning 回放隔离、`tool_results` 展开、DashScope 缓存策略；
   新增多批模型上下文窗口并合并输出上限继承（MODEL-41/42）。
10. **prompt cache**：显式缓存断点保留与 Anthropic 缓存预算（#4555）；状态提醒继续走尾部追加，保持前缀稳定。

## 3. 新能力（摘要）

- ACP：`session/rewind`、quota 通知、cursor 分叉、`auth/status` 通知、usage/耗时明细、子代理恢复续跑、
  OpenIDEA 存活子代理上报、MCP over ACP 会话/调用标识回传。
- durable：NativeToolRecovery / tool phase / application state（B1–B4 与 wire schema 增量）、工具外部路由与
  `HandsToolResolver`、`durable-http` usage/task-graph 与 `application_state`/`checkpoint_history`、
  取消/唤醒/结算/关闭/计划门禁修复（F-01–F-10）及 TLA+ 模型。
- core / harness：`ON_FINAL_ANSWER` 最终答案闸门与认证交付（CORE-48）、`#[tool]` async fn、
  `todo_write` 短回执与尾部任务状态投影、`read_file` 目录/大纲/行号、`edit_file` 批量 `files`、
  上下文压力按模型窗口重算、memory flush/consolidation 封顶、子代理失败/取消结算与安全通知、
  部分输出后遇可重试传输错误保留部分回复、`execute` 后台与截断改进。
- 扩展：新增 `agentscope-extensions-a2ui`（A2UI v1.0）；sandbox RETAIN 释放策略 / 失败清理 / `bind_mounts`；
  agui 完整历史透传、chat-completions-web part 数组与远程图片、judge 图像资产/bbox、rag `delete_by_doc_id`、
  MySQL/PostgreSQL 空列表清空、agent-protocol `Interrupted` 映射。

详细清单见 v0.4.0 Release 说明（新增功能特性 / 主要 Bug 修复）。

## 4. 升级步骤

1. 所有 `agentscope-*` crate 同步升到 `0.4.0`（内部依赖版本要求已更新，整组升级；可选新增 `agentscope-extensions-a2ui`）。
2. 按 §2 检查工具调用参数（`edit_file.files`）、`read_file` 输出解析、`TaskStatus` 匹配与 journal 事件消费。
3. 跑一遍 `cargo check --workspace --all-targets -j 2` 与 `cargo test --workspace -j 2 --no-fail-fast`。
4. ACP 预编译包仍为 `embedded` profile + `sqlite` 变体（`cargo xtask acp build sqlite --profile embedded`）；
   升级前整份复制 `.agentscope/` 目录。

## 5. 回退建议

- 会话格式仍是 v2，0.3.0 理论上可读 0.4.0 的常规会话；但 0.4.0 新增了 `x.rust.message.updated` 事件与
  durable wire 增量字段，0.3.0 不认识这些事件/字段。**回退二进制前先备份 `.agentscope/`，并在 0.3.x 上试读目标会话。**
- 不要用 0.3.x 与 0.4.0 交替跑同一个会话目录：durable 的租约/围栏只保证同一版本内的语义。

## 6. 相关文档

- `docs/rust/release-0.3.0/MIGRATION_0.3.0.md`：0.3.0 升级须知（ACP 预编译包切 sqlite 等）。
- `docs/rust/a2ui/A2UI.md`：A2UI v1.0 扩展与与 Java 的偏离（KV cache 约束）。
- `docs/rust/acp-subagent/SUBAGENT_RESUME.md`：子代理会话恢复状态机与限制。
- `docs/rust/formal-verification/README.md`：隐式状态机清单与 TLA+ 模型。
- `.github/workflows/release-acp.yml`：ACP 多平台发布流水线。
