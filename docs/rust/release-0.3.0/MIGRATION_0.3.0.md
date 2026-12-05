# 0.3.0 升级须知

适用对象：从 0.2.x 升级到 0.3.0 的调用方、部署方与 ACP 预编译包使用者。

0.3.0 **沿用 0.2.0 的硬切结果**：journal 事件封装与头部仍是 v2
（`JournalEvent::SCHEMA_VERSION = 2`、`SessionHeader::FORMAT_VERSION = 2`），0.2.0 写入的会话
不需要迁移器即可读取。本次升级以**新增能力与行为修正**为主，需要检查的点集中在工具契约、
事件元数据与 ACP 预编译包的驱动选择。

## 1. 兼容性总览

| 项目 | 变化 |
| --- | --- |
| 会话数据 | 格式不变（v2）；0.2.0 → 0.3.0 直接读，无迁移器 |
| crate 版本 | workspace 全部 crate 同步到 `0.3.0`，内部 path 依赖的 `version` 要求已一并更新 |
| 新增 crate | `agentscope-extensions-script`（rquickjs 脚本引擎） |
| 新增 feature | `agentscope-rs` 的 `script`（fs/http 工具）与 `script-js`（内嵌 QuickJS） |
| 会话词表 | Rust 独有事实统一登记在 `x.rust.*` 命名空间，旧名按只读别名兼容 |

## 2. 行为变更（需要检查调用点）

1. **`execute` 工具的 `title` 改为必填**（`required: ["command", "title"]`）。
   它只是 UI 元数据（最多 40 字符），`call()` 不读取；但执行器会先做 schema 校验，缺 `title`
   的调用现在会被拒绝。自定义工具调用方需要补上该字段。
2. **`StreamOptions::event_types(&[])` 不再清空全部事件**：空切片保留默认 `All`。
   如果此前依赖「传空列表 = 什么都不发」，请自行过滤或改成显式类别集合。
3. **工具结果元数据改走 `EventData.metadata`**（按 patch view 推送）。直接读取旧字段名做渲染的
   客户端需要改为读 `metadata`。
4. **子代理事件的 `source` 带上实例段**：`{parent|main}/{agentId}/{childSession}`。按
   `source == agentId` 精确匹配的消费方需要放宽为前缀匹配。
5. **媒体门禁按模型 id 判定**：未知模型不再被当成纯文本模型，图像/音频块会按声明的能力放行。
6. **ACP 预编译包改为 `sqlite` 构建**（详见 §3）。

## 3. ACP 预编译包：lite → sqlite

从 0.3.0 起，Release 里的 `acp_harness_agent` / `acp_agent_cli` 统一用
`cargo xtask acp build sqlite --profile embedded` 构建：

- 默认带 durable 运行时与 **SQLite** 会话后端（`<workspace>/.agentscope/durable/durable.db`），
  支持跨进程续跑、崩溃原子结算、多宿主围栏，以及插话 / 排队 / 暂停；
- 同时包含 ACP v2 路由与内嵌脚本引擎（QuickJS）；
- 不再提供「仅原生驱动」的预编译包。需要更小的二进制时自建：
  `cargo xtask acp build native --profile embedded`。

**旧原生驱动会话**：0.2.0 预编译包把历史写在 `<cwd>/.agentscope/acp-sessions/`。0.3.0 预编译包
仍编入原生驱动，设置 `AGENTSCOPE_TURN_DRIVER=native` 即可继续读写那批会话；不设置则使用 durable
+ SQLite。两种历史目录不可互换，切换前先确认目标会话在哪个目录。

## 4. 新能力（摘要）

- ACP v2（会话 / 终端 / 子代理 / 队列）、`session/fork`、`session/load` thinking 回放、
  `providers/set` 透传、256KB stdio 管道。
- durable：三段式账本、job 面四动作、delegation `detached` / `wakeOnCompletion`、
  队列输入控制（`steer` / 编辑排队输入 / 转插话 / 取消活动 turn）、工具输出分页、
  checkpoint 前缀帧（P-frame）、`durable.v1` 契约校验。
- core / harness：对话内自压缩、流式结构化输出、工具声明式元数据与结构化返回、
  工具错误分类与重复失败守卫、`catalog.v1.idx`、system prompt 两段化保住 prompt cache 前缀、
  学习式上下文窗口、团队协调看板/邮箱/计划。
- model：Gemini thinking 分代际、DashScope 音频块与 qwen4 多模态、OpenAI `finish_reason` 容错、
  流式工具调用 id 稳定合成。
- 扩展：新增 script 引擎；sandbox k8s claim TTL、judge endpoint path、agui 媒体/name 映射、
  postgresql LIKE 转义。

详细清单见 v0.3.0 Release 说明（新增功能特性 / 主要 Bug 修复）。

## 5. 升级步骤

1. 所有 `agentscope-*` crate 同步升到 `0.3.0`（内部依赖版本要求已更新，整组升级即可）。
2. 按 §2 检查工具调用参数（`execute.title`）与事件消费方（元数据位置、子代理 `source`）。
3. 跑一遍 `cargo check --workspace --all-targets -j 2` 与 `cargo test --workspace -j 2 --no-fail-fast`。
4. ACP 用户按 §3 选择驱动；升级前整份复制 `.agentscope/` 目录。

## 6. 回退建议

- 会话格式仍是 v2，0.2.0 理论上可读 0.3.0 的常规会话；但 0.3.0 新增了队列输入控制事件
  （`turn.input_edited`、`turn.converted`），0.2.x 不认识这些类型。**回退二进制前先备份
  `.agentscope/`，并在 0.2.x 上试读目标会话**。
- 不要用 0.2.x 与 0.3.0 交替跑同一个会话目录：durable 的租约/围栏只保证同一版本内的语义。

## 7. 相关文档

- `docs/rust/release-0.2.0/MIGRATION_0.2.0.md`：0.2.0 的会话格式 v2 硬切与 API 重命名。
- `crates/agentscope-extensions-acp/README.md`：运行模式、驱动选择、排队/插话/暂停的构建要求。
- `.github/workflows/release-acp.yml`：ACP 多平台发布流水线（`xtask acp build sqlite --profile embedded`）。
