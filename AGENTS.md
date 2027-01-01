# AgentScope Rust — 项目级最高约束

本文件是仓库的**最高优先级约束**，优先于任何模块文档、迁移笔记、tracker 与个人偏好。
任何改动若与之冲突，一律以本文件为准。

## 对话连续性：最大错误容忍与自我恢复（最高）

**智能体对话运行中，任何情况（除非遇到绝对无法实现自我恢复的灾难性致命错误，例如进程/系统崩溃、硬件损坏），
都应该支持最大程度的错误容忍和自我恢复，优先保证对话持续进行。**

- 运行中的错误（工具结果未知/未结算、外部效果未确认、存储或模型瞬时故障、状态不一致……）必须被收敛为可继续的状态：
  结算未决的外部效果（记 `Unknown`/`Cancelled`）、把未确认的结果告知模型后继续、让出 tick 由下一步续跑等，
  不能把 turn 落成 `Failed` 停在 `Agent error: ...` 上、等用户手动再发一条消息才能恢复对话。
- 判据：一次改动如果让「出错后会话停住、必须用户手动再发一条消息才能继续」成为可能结果，就是违规。
- 落地位置：`crates/agentscope-durable-adapter-agentscope/src/harness_adapter.rs` 的
  `conclude_unsettled_effects`（终态结算前把未结算的外部效果收敛为 `Unknown`/`Cancelled`，
  避免 `External operations are not settled` 拒绝结算并中断对话）。

## KV cache 不可破坏（最高，不可豁免）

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

## 上下文压缩：Rust 已自研重写，不再从 Java 迁移

上下文压缩（compaction）在 Rust 侧已独立重写，**不再以 Java 实现为迁移目标**：

## 文档管理规范：

 见 docs\README.md

## Java -> Rust 迁移指南
- 执行任何迁移任务前务必先读取 文档管理规范文档 docs\README.md 并遵守相关规范，
- 执行任何迁移任务前务必先读取 ，并依照 `docs/migrations/MIGRATION_GAP_TRACKER.md` `docs/migrations/MIGRATION_PLAN.md`约定执行，使用相关文档管理和实时跟踪进度
-  各模块缺口通过 `*_GAP_TRACKER.md` 跟踪维护，`*_GAP_TRACKER.md`不保留迁移历史。 迁移记录通过 `docs\migrations\extensions\history/*__MIGRATION_HISTORY.md` 维护
- 文档目录约定见 `docs/README.md`：Java → Rust 迁移文档统一放 `docs/migrations/`（模块级在 `docs/migrations/extensions/`，历史在 `docs/migrations/extensions/history/`）；Rust 侧专有的需求/设计/跟踪文档按功能分目录放 `docs/rust/<功能或模块>/`
- 迁移基线由项目文档(`docs\migrations\MIGRATION_GAP_TRACKER.md`文件统一管理
## 3. 其它既有约定

- Git：`dev` 分支禁止 merge，只能用 cherry-pick / rebase 保持线性历史；不得出现 merge commit。


