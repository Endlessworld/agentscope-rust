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

## 1. 其它既有约定

- Git：`dev` 分支禁止 merge，只能用 cherry-pick / rebase 保持线性历史；不得出现 merge commit。
- 详细迁移与设计约定见 `docs/`，各模块缺口见对应 `*_GAP_TRACKER.md`。
