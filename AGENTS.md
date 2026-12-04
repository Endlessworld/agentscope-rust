# AgentScope Rust — 项目级最高约束

本文件是仓库的**最高优先级约束**，优先于任何模块文档、迁移笔记、tracker 与个人偏好。
任何改动若与之冲突，一律以本文件为准。

## 0. KV cache 不可破坏（最高，不可豁免）

**任意 `Middleware` 在任何情况下都不得破坏 provider 的 prompt cache。**

- Provider 以**最长公共 token 前缀**命中缓存。改写 / 重排 / 插入 / 删除**已经发送过**的消息，
  会让变化点之后的全部 token 失效；改写 `messages[0]`（system prompt）等于整个请求重算。
- 因此：
  1. 会演进的运行时状态（todo 列表、子代理看板、团队成员、失败提醒、任务投递、检索结果……）
     **只能**通过 `agentscope_core::middleware::append_state_reminder` 追加到消息**末尾**。
  2. 已经发送过的消息（尤其 system prompt）在相邻两次请求之间必须**逐字节相同**。
  3. 只有真正的预算驱动改写（compaction、tool-result eviction）可以动历史，且每次都是一次性、
     可接受的缓存重置。
- 判据：一次改动如果让「除尾部新增之外的消息」发生变化，就是违规。
- 落地位置：`crates/agentscope-core/src/middleware/mod.rs`（模块文档 + `append_state_reminder`）、
  `crates/agentscope-core/src/middleware/middleware.rs`（`Middleware` trait 文档）。
- 新增中间件时先问：我是**追加**，还是**改写**？只能追加；确需改写时先改这条约束。

## 1. 上下文压缩：Rust 已自研重写，不再从 Java 迁移

上下文压缩（compaction）在 Rust 侧已独立重写，**不再以 Java 实现为迁移目标**：

- 现行机制：provider 返回的 `usage.input_tokens` 跨过阈值 → `ContextPressureMiddleware`
  在消息**尾部**插入提示 → 模型自己调用 `compact_conversation(summary)` 写交接记录 →
  中间件据此调用 `ActingResultsHandle::compact_history(keep_last)` 做结构性裁剪
  （`agentscope_core::message::compact::keep_recent_tail`）。全程不调用第二个模型。
- 相关模块：`crates/agentscope-harness/src/agent/middleware/context_pressure.rs`、
  `crates/agentscope-harness/src/tool/compact_conversation.rs`、
  `crates/agentscope-core/src/message/compact.rs`。
- 因此：`docs/extensions/migration-batch4/4399.md` 主题 5 中「压缩保留最新用户输入」一类
  的 Java 压缩行为改动**不再跟进**；只跟进与压缩无关的记忆提交门控（flush / consolidator）。
- 旧实现（`agent/memory/compaction.rs` 的 `ConversationCompactor`、`HarnessAgent::compact_now()`）
  保留为显式维护入口，默认路径不再调用，也不作为迁移基线。

## 2. 其它既有约定

- Git：`dev` 分支禁止 merge，只能用 cherry-pick / rebase 保持线性历史；不得出现 merge commit。
- 详细迁移与设计约定见 `docs/`，各模块缺口见对应 `*_GAP_TRACKER.md`。
