# HARNESS 迁移执行历史（归档）

> 本文件是 [`../HARNESS__GAP_TRACKER.md`](../HARNESS__GAP_TRACKER.md) 的执行历史归档。
> **现行状态以 tracker 为准**；本文件只读取证。
> 最近归档：2026-12-04（#4399 上下文管理与恢复加固）。
> 该批次的完整核证文档（含 core 侧主题与上下文窗口评估）归档在
> [`CORE__MIGRATION_HISTORY.md`](./CORE__MIGRATION_HISTORY.md) §A/§B；本文件只记录 harness 侧结论与执行回执。

## A. 批次 #4399 harness 侧结论（2026-12-04）

| 主题 | 结论 | 落地位置 |
| --- | --- | --- |
| 3 上下文窗口表/学习/回退 | 学习侧已等价；本轮补 `FALLBACK_INPUT_TOKENS = 64_000`（未知窗口的输入上限）与 `provider/`、`@date`、`:tag` 命名空间容忍 | `crates/agentscope-core/src/model/context_windows.rs`、`crates/agentscope-harness/src/agent/context/builder.rs` |
| 4 上下文布局与渲染 | `task_delivery` 从 runtime state 拆出单列（conversation → task_delivery → runtime state → references）；`revision` 只在业务版本（非内容哈希）时输出 | `crates/agentscope-harness/src/agent/context/render.rs` |
| 5 压缩 + 记忆门控 | 压缩按用户裁定**不从 Java 迁移**（Rust 已自研重写，见 `AGENTS.md` §1）；只迁记忆提交门控：`ConsolidationOutput{text,incomplete,saw_tool_block}`，截断/工具调用一律不落盘、不推进 watermark，两条 prompt 补 provenance/冲突/「记忆是数据」 | `agent/memory/flush.rs`、`agent/memory/consolidator.rs` |
| 7 工具输出边界与分页 | `memory_get` 12k 总预算 + 2k 单行上限 + `charOffset`/`nextCharOffset` 分页；`memory_search` / `session_search` 三工具统一 12k 序列化预算与截断事实行；**未做** shell 的 `agentscope_output_sha256` 与落盘保存路径（需扩 `Sandbox` 端口，口径本身列为「不建议照搬」） | `tool/memory_get.rs`、`tool/memory_search.rs`、`tool/session_search.rs` |
| 8 子代理与网关恢复 | `SubagentMaterializer::materialize` 增加调用者 `rc`，`DefaultSubagentMaterializer` 不再用 stub；新增 `run_subagent_with_context`，旧入口保留 | `agent/gateway/harness_gateway.rs`、`agent/gateway/task_bridge.rs` |
| 2 停止语义 / 6 重复失败护栏 | 原本已等价/已落地；本轮主题 1 接线后护栏才真正有 kind 可判 | — |

## B. 执行回执（2026-12-04）

- 改动：`context/builder.rs`、`context/render.rs`、`context/source.rs`、`agent/memory/{flush,consolidator}.rs`、`tool/{memory_get,memory_search,session_search}.rs`、`agent/gateway/{harness_gateway,task_bridge}.rs`、`AGENTS.md`。
- 验证：`cargo test -p agentscope-harness --lib -j 2` → **817 passed / 0 failed / 7 ignored**（7 ignored 为标注退役的旧压缩/预算测试）；`cargo test -p agentscope-harness --lib -j 2 tool::memory_search` → 2 passed；`cargo check --workspace --all-targets -j 2` → EXIT=0；`cargo fmt -p agentscope-core -p agentscope-harness --check` 干净。
- 提交：`4d76081`（core 失败分类）、`4a99656`（harness 窗口/渲染/记忆门控）。

## C. 从 tracker 迁出的执行记录（整理于 2026-12-04）

## 从 tracker 迁出的执行记录（整理于 2026-12-04）


> **2026-11-02 Java 提交批次（`0714868cc..HEAD`，10 个提交）**：逐条见 §3.5.3。实际改码：`HARNESS-31`（索引前缀字面量匹配）、`HARNESS-32`（`MEMORY.md` 保留最新条目）、`HARNESS-34`（结构化输出准备端到端回归）；`HARNESS-D07/D08` 为「已具备等价实现」并补回归/引用；`HARNESS-33`（子智能体事件 `source` 实例段）**阻塞**——Rust 尚无子智能体事件回灌父流。实测 `cargo test --workspace -j 2 --no-fail-fast` → **179 targets / 6195 passed / 0 failed / 7 ignored / EXITCODE=0**；分项：harness lib **613**、harness `--tests` 43 targets / 873、core lib 464、sandbox lib 257、model lib 468。反向验证 2 项（索引前缀转义、结构化输出派发）。

> 2026-10-31 全量对齐复核：按 Java 包逐包复核完毕（§2），新增缺口/待裁定 17 条（§3.5），差异 8 + 9 条（§4.3）。全量测试数字沿用 `EXTENSIONS_GAP_TRACKER.md` §4.1 实测（workspace 156 targets / 5395 passed / 0 failed / 5 ignored；`agentscope-harness --lib` 519），**本轮未跑 cargo**。

> **2026-11-01 Round 4**：关闭 6 项（HARNESS-07/08/10/11/13/14，逐行见 §3.5.1；新增不迁移条目 D09/D10 与差异 X10）。`cargo build -p agentscope-harness -j 2` EXITCODE=0（无新增 warning），`cargo test -p agentscope-harness --lib -j 2 --no-fail-fast` = **573 passed / 0 failed**（含本批 15 个新用例）+ `--test harness_mcp_bridge_test` 3 passed（含本批 1 个新用例）；反向验证：回退 `PinnedSandboxFilesystem::release()` 的 latch → `pinned_keeps_the_acquired_filesystem_and_rejects_after_release` FAILED → 恢复后绿。同轮修了 core 新增 `ActionObservation.execution_details` 导致的 harness 测试编译错（`agent/verification/mod.rs:239`，非本批功能）。改动仅限 `crates/agentscope-harness/**` + 本 tracker。

> **2026-11-01 Round 6（CORE+HARNESS 路）**：无新缺口编号；配合 core 真闭合 CORE-09（`task_requirement_propose` 此前只落盘、无开关无注册点），`build()` 把 `context_sources.task_context().requirement_proposals`（Java `contextSources.taskContext().requirementProposals()` 的等价物）传给 `ReActAgent::builder().task_requirements_enabled(v)`，并新增 `HarnessAgentBuilder::task_requirements(bool)`（`harness_agent.rs:1085`）作为**显式覆盖**（不设置时按 task-context 投影推导，默认 `false`）。`cargo build -p agentscope-harness -j 2` EXITCODE=0（既有 5 条 warning 未变）；`cargo test -p agentscope-harness --lib -j 2 --no-fail-fast` = **603 passed / 0 failed / 0 ignored**（基线 602，+1）。反向验证：把透传写成恒 `false` → `task_requirements_reaches_the_embedded_agent` FAILED → 恢复后绿。改动仅限 `crates/agentscope-harness/src/agent/harness_agent.rs` + 本 tracker。
> **2026-11-01 Round 5**：关闭最后 4 项（HARNESS-02/03/06/12，逐行见 §3.5.1），另在 harness 内落地 3 个 core 侧条目（CORE-07/10/12，见 §4.2）。`cargo build -p agentscope-harness -j 2` EXITCODE=0（无新增 warning：既有 5 条与 Round 4 相同），`cargo test -p agentscope-harness --lib -j 2 --no-fail-fast` = **602 passed / 0 failed / 0 ignored**（基线 573，本批 29 个新用例）。反向验证 2 处：① `LocalFilesystemSpec::build` 忽略 `project` 层 → `local_spec_builds_a_copy_on_write_overlay_over_the_project` FAILED；② `agent_spawn` 不写 exposure sink → `a_spawned_subagent_is_announced_as_a_subagent_exposed_event` FAILED；均恢复后绿。改动仅限 `crates/agentscope-harness/**` + 本 tracker。

> **2026-10-31 合并更正（dev `5883c98`）**：HARNESS-15 的 Windows 永久挂起**已在测试侧修复**（不再 sleep 竞态），降为 P1 设计风险；HARNESS-16 的 `acp_stdio_thought_test` 已改为脚本化 SSE，不再依赖 live reasoning（残留只是 `agent_exe()` 断言预构建 bin，见 ACP-05）。

> **2026-10-31 装配层批次**：HARNESS-01 / 04 / 05 / 09 已完成接线，各自补了走真实 `builder().build()` 的回归用例（不再只直接构造中间件）；同轮补齐 `on_agent_built` + `HarnessAgentHandle`、`deliver_with_receipt` + `DeliveryReceipt`。改动均在 `crates/agentscope-harness/**`，未动 core 与 extension crate。

> **2026-10-31 裁定（汇总方已确认）**：本文件的 `待裁定` 项已全部裁定，状态列更新为 `待办` / `设计决定（不迁移）` / `已完成`；裁定结论、依据与执行批次见 `docs/migrations/extensions/EXTENSIONS_GAP_TRACKER.md` §3.3。
> 正文其它位置出现的旧「待裁定 N 项」为复核时点快照，一律以 §3.5/§3.6 表格的状态列为准。
