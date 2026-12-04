# #4443 P2 核证：工具钩子决策 journal 不是可直接搬运的缺口

> 核实日期 2026-12-04。对象：`docs/extensions/migration-batch4/4443-4522-4468.md` 第 1 节「若缺口的迁移步骤 2 / 第二批 P2-3」。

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
