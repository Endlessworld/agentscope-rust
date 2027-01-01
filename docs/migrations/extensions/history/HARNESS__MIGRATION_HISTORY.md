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

## 2026-12-23 第六批迁移（batch6）

范围：Java `dba58d730..7078e2329`。harness 侧条目 HARNESS-62..70（逐条见 tracker 同名节）。

### 落地摘要

- **HARNESS-62**（`f136f0441`，已完成）：`agent/memory/compaction.rs` 新增 `CompactionConfig.max_images`（默认 0 + builder）；新增 `agent/memory/context_images.rs::cap_images`（替换超限内联图片为文本通知，Base64 按 SHA-256 卸载到 `large_tool_results/context-images/{sha256}.{ext}`，文件 URL/远程 URL 不解析不抓取只移除，未知 MIME 用 `.bin`）；`filesystem/mod.rs` 新增默认 `write_bytes`，`local.rs` 实现；`harness_agent.rs::compact_now` 显式压缩路径也应用 max_images。**裁定/差异**：仅在实际触发压缩时应用（不照搬 Java 未触发也写回，保护 KV cache）；`ContentBlock::Image(Source::Url)` 需 URL 类型推断为 image 才算图片，未知扩展名不算。测试：`context_images` 11 条（含 `url_backed_excess_images_are_removed_without_fetching_or_writing`、`identical_images_are_uploaded_once_and_share_one_path` 等）+ `harness_agent::tests::compact_now_caps_excess_inline_images_through_the_workspace`。
- **HARNESS-63**（`bd308edb1` A，已完成）：`harness_agent.rs` 移除 WorkspaceIndex 自动 open/upsert，改用 `WorkspaceManager::with_fs`；`workspace/manager.rs` 的 `with_index` 标记 deprecated 并委托 `with_fs`，`with_namespace` 改 3 参数；`workspace/index.rs` 加 deprecated 标注。测试：`no_harness_agent_opens_a_workspace_index`。
- **HARNESS-64/70**（`bd308edb1` B1/B3、`9f5898b5c`，已完成）：`filesystem/remote/store.rs` BaseStore 新增默认 `supports_native_key_listing()`、`normalizes_keys()`、`list_keys(namespace, prefix, limit, offset)`、`get_many(namespace, keys)`；新增 `MAX_KEYS_PER_STATEMENT=500`、`key_batches`、`prefix_upper_bound`；`InMemoryStore` 改为 `(Vec<String>, String)` 精确 namespace 键并覆写 `list_keys`/`supports_native_key_listing=true`、精确 `search`，删除 `namespace_prefix`/`compound_key`；COS/OSS `normalizes_keys()->true`（COS-19/OSS-21）。差异：`requires_legacy_filesystem_replay` 无 Rust 落点（见 DURABLE-20）。测试 8 条（含 `search_and_list_keys_exclude_child_namespaces`）。
- **HARNESS-65**（`bd308edb1` C，已完成）：`filesystem/remote/mod.rs` 有界查找与键形状：`list_all_keys` 走 `list_keys`（1000/页，空页停止，回退 search）；canonical/legacy 双键别名（写只写 canonical，delete 删双别名，move 同路径 no-op）；ls/grep/glob/delete/move_path/exists 使用前缀键 + `key_batches` 500 批读。
- **HARNESS-66**（`bd308edb1` D，已完成）：`filesystem/composite.rs` 新增 scoped ls/grep/glob（嵌套挂载祖先、合并排序、通配预过滤）；跨路由 delete/move 在修改前拒绝（`Cannot delete across routes: ...`、`Cannot move across routes: ... to ...`）；移除跨后端 copy 路径；新增 3 条测试。**跳过项（记录差异）**：D3 prefixRoutes、D4 appendText、D5 snapshot、C2 legacy replay、C acceptsContext 未迁。
- **HARNESS-67**（`bd308edb1` E1，已完成）：`agent/session/store.rs` `list_paths` 增加 native `list_keys` 分支、`read_all` 用分批 `get_many`；`crates/agentscope-core/src/journal/storage.rs` `AtomicJournalStorage` 新增默认 `read_all`（缺失路径从结果省略）。测试：`read_all_keeps_requested_paths_and_skips_missing_ones`。
- **HARNESS-68**（`bd308edb1` E4，已完成）：`filesystem/spec.rs` `add_shared_prefix` 去重 + `is_builtin_route` 防覆盖。测试：`remote_spec_extra_prefixes_do_not_override_builtin_routes` 等 3 条。
- **HARNESS-69**（`33f73b7b5`，已完成）：生产代码已等价（`workspace_message_bus.rs` 坏 JSON completion 跳过并保留文件），仅在 `harness/tests/harness_bus_test.rs` 补回归测试 `a_corrupt_completion_entry_is_skipped_and_readable_entries_still_surface`。

### 验证

- `cargo test -p agentscope-harness --tests --no-fail-fast -j 2` → harness lib **947 passed / 0 failed / 7 ignored**，全部集成 target 绿。
- `cargo test -p agentscope-extensions-sandbox --no-fail-fast -j 2` 全绿（lib 125 passed）；`cargo test -p agentscope-core --no-fail-fast -j 2` 全绿。
- `cargo check --workspace --all-targets -j 2` EXIT=0。

## 2026-12-26 第七批迁移（batch7）

范围：Java `7078e2329..bec0b4977`。harness 侧条目 HARNESS-71。

### HARNESS-71：`max_incomplete_task_continuations` 转发与 getter（Java `8d5d5b6e4`）

- **改动位置**：`crates/agentscope-harness/src/agent/harness_agent.rs`：`HarnessAgentBuilder` 新增 `max_incomplete_task_continuations: Option<i32>`（默认 `None`）与 `max_incomplete_task_continuations(i32)` 方法；`build()` 转发到 `ReActAgentBuilder::max_incomplete_task_continuations`；`HarnessAgent::max_incomplete_task_continuations() -> i32` getter（无嵌入 agent 时返回 0）。
- **测试**：`harness_agent::tests::max_incomplete_task_continuations_reaches_the_embedded_agent`。
- **差异/简化**：Java `Builder.from(agent)` 复制项在 Rust 无对应落点（无「从既有 agent 复制 builder」入口）；子代理独立构建，不继承该配置。
- **验证（2027-01-01，主线程）**：`cargo test -p agentscope-harness --lib agent::harness_agent -j 2` → 26 passed（`a_per_call_model_id_reaches_the_embedded_agent` 通过）；`--lib` 全量 1011 passed / 7 ignored。
- **审查补（2026-12-26）**：builder 负数 eager `assert!` + `#[should_panic]` 测试 `a_negative_continuation_bound_is_rejected_even_without_a_model`。

## 2026-12-28 第八批迁移（batch8）

范围：Java `bec0b4977..3699806a2`（4 代码提交 + 5 dependabot 不迁）。harness 侧条目 HARNESS-72/73/74。

### HARNESS-72：拒绝不完整压缩摘要（Java `229b7e5b8`，#5187）

- **改动位置**：`crates/agentscope-harness/src/agent/memory/compaction.rs`：`summarize_prefix` 返回 `Result<Option<String>>`，聚合 `finish_reason` 为 `incomplete`/`content_filter`（大小写不敏感）→ warn + `Ok(None)`；`compact_candidate` 在摘要被拒时保留已应用的轻量裁剪（`Ok((messages != conversation).then_some(messages))`）。
- **测试**：`an_incomplete_summary_is_rejected_and_keeps_lightweight_reductions`、`explicit_incomplete_or_filtered_summaries_are_rejected`、`a_summary_without_an_incomplete_finish_reason_is_accepted`。
- **教训**：断言工具结果文本需经 `tool_result_blocks()` + `extract_tool_result_text`（顶层 `Msg::text_content()` 不含 `ToolResultBlock`）。

### HARNESS-73：opt-in 主动压缩 `compact_context` 不迁移（Java `dc30daaab`，#5086）

- **裁定**：设计决定（不迁移）。Rust 已退役 `compact_context` 工具（HARNESS-D11）；主动压缩由对话内 `compact_conversation` + 宿主 `request_in_dialogue_compaction()` / `compact_now()` 承担；`enableCompactContext` 缓冲配置无落点。

### HARNESS-74：水位驱动前缀缓存对齐默认压缩（Java `7baafbe7a`，#4552）

- **改动位置**：`crates/agentscope-harness/src/agent/memory/compaction.rs`（新默认、`trigger_ratio`、`standalone_budget` / `resolve_*`、`ConversationCompactor::effective_config` 接线）；`agent/subagent/mod.rs`（`CompactionConfigRepr.trigger_ratio`）；`agent/subagent/loader.rs`（`triggerRatio` + `compaction_unit_ratio`）。
- **既有测试调整**：按原「消息计数模式」意图显式 `.keep_tokens(0)`：`compaction.rs` 4、`conversation_compaction.rs` 2、`context_middleware.rs` 6、`harness_agent.rs` 4、`tests/compaction_metrics_test.rs` 3、`tests/harness_memory_test.rs` 2（并更新默认值断言）。
- **新增测试**：compaction 10 条（默认值/校验/解析/zero-keep/默认不 prune/async 动态水位）；loader `triggerRatio: 0.75` + 4 非法值。
- **差异/未迁**：上下文预算水位接线（Rust 预算 pass 退役）、`withTailLowerBound`、摘要分批 `summarizeBatch`、`withoutSummary` 归档截断兜底/`openForHistory`、`triggerTokensFor(proactive)`、Java 文档示例。

### 验证

- `cargo test -p agentscope-harness --lib -j 2` → 970 passed / 0 failed / 7 ignored（compaction 31、loader 5、context 77+7 ignored、subagent 99、harness_agent 26、middleware 120）。
- `cargo test -p agentscope-harness --test compaction_metrics_test --test harness_memory_test -j 2` → 4 passed / 22 passed。
- `cargo test -p agentscope-extensions-acp -j 2` → EXIT=0（lib 206 passed，全部集成 target ok）。
- `cargo check --workspace --all-targets -j 2` → EXIT=0。
- `cargo fmt --all -- --check` → 仅剩 3 个既有未格式化文件（本次改动包已 `cargo fmt -p agentscope-harness -p agentscope-extensions-sandbox`）。
- 改动未提交（`dev` 分支）。

## 2026-12-31 第九批迁移（batch9）

范围：Java `3699806a2..a8713fc79`（13 提交）。harness 侧条目 HARNESS-75/76/77/78。

### HARNESS-75：小数比率阈值只舍去不足一个 token（Java `69099a1a9`，#5243）

- **改动位置**：`crates/agentscope-harness/src/agent/memory/compaction.rs`：新增 `ratio_tokens(budget, ratio)`（把 `(0,1)` 比例的最短十进制表示拆为 `(digits, scale)` 整数乘除；`!ratio > 0 && ratio < 1` 仍走原浮点路径）+ `decimal_scaled` 辅助；`resolve_for_request_budget` 水位与 `resolve_effective` 动态保尾均改用 `ratio_tokens`。
- **测试**：`decimal_ratios_floor_only_fractional_tokens`（`0.58 * 100 = 58`、`0.29 * 100 = 29`、`(100, 101, 2)` → 56）。
- **说明**：Java 用 `BigDecimal.valueOf(ratio).multiply(BigDecimal.valueOf(budget)).intValue()`；Rust 用最短十进制字符串解析成整数对做乘除，等价十进制语义。

### HARNESS-76：压缩生命周期流事件不迁移（Java `83b425684`，#4721）

- **裁定**：设计决定（不迁移）。Java 为订阅者新增 stream-only `context_compaction_started` / `context_compaction_finished` `CustomEvent`（并在 `InvocationRecorder.observe` 映射为不落日志），以及取消/超时区分。Rust 摘要式压缩已退役（HARNESS-D11）；对话内压缩（`compact_conversation`）无独立 start/finish 阶段；现行保留 `compaction/start`、`compaction/end` 日志事实 + 单条 in-band marker（`conversation_compaction::compaction_event`）。

### HARNESS-77：跨天日期投影与压缩摘要保留日期（Java `f1fdc440d`，#4817）

- **落地（2027-01-01，未提交）**：Java `ConversationDateProjection` / `MessageDates` 与 `ConversationCompactor` 的跨天日期锚定全部接入 Rust `ContextMiddleware` request 编译管线。
  - 新增 `crates/agentscope-harness/src/agent/context/message_dates.rs`（`DateRange` / `format_date` / `freeze_turn_date` / `resolve_turn_date` / `resolve_summary_date_range` / `parse_date` / `is_real_user_message`；常量 `TURN_DATE_CONTEXT_KEY`、`METADATA_COVERED_DATE_START`、`METADATA_COVERED_DATE_END`）与 `date_projection.rs`（`Session::new(turn_date, zone)` / `Session::project(Vec<Msg>)` → 跨天时给摘要、每日首个真实 user、跨天 tool output 前置 `<CONVERSATION_DATE>` 块并写 `METADATA_DATE_ANNOTATED`；`strip` / `has_annotations`）。
  - `builder.rs`：编译前 `date_projection::Session::new(Some(turn_date), None).project(prepared)`（`diag::mark("context:dates")`），`with_materials` 入口 `strip`；`source.rs` 加 `ContextRequest.turn_date: Option<NaiveDate>`；`context_middleware.rs` / `model_calls.rs` 用 `resolve_turn_date(ctx)` 填充。
  - `compaction.rs`：`DEFAULT_SUMMARY_PROMPT` 增补 `"Date:"` 规则与 `When "Date:" headers` 条款；`render_message_for_summary` 新增 `PriorSummary` / `FrameworkMessage` 标签与 `escape_transcript_labels`（行首 `Human:/AI:/Tool:/PriorSummary:/FrameworkMessage:/Date:` 前加 `\`）；`render_summary_messages` 跨天时插 `Date:` 头（摘要带覆盖区间、单天摘要保持当天锚点）；`extract_covered_dates` + `build_summary_message_with_covered` 把覆盖日期区间与最新 timestamp 写入摘要消息；`format_messages_for_summary_on`、`compact_if_needed_with_metrics_observed_at`、`compact_forced_with_metrics_observed_at` 接受显式 turn date（旧签名默认今日）。
  - 调用点透传 turn date（extension 里没有时的回退见下方差异）：`context_middleware.rs::compact_overflow`、`harness_agent.rs::compact_now`、`conversation_compaction.rs::compact_conversation`。
  - `workspace_context.rs`：`Today's date is {date}` 改为 `format_date(resolve_turn_date(rc))`（`yyyy-MM-dd (Weekday)`）；冻结缓存 key 改为 `session_id|frozen turn date`（同日逐字节不变，跨天刷新日期行）。`assets/context-conventions.md` 新增 `CONVERSATION_DATE` 段（`conventions.rs` 断言）。
  - 差异（未迁）：无 budget omission（`omitted_for_budget:harness:conversation-dates`，Rust builder 无预算省略环节）；无 `parts` 分批 `summarizeInOrder` / `carryDateHeader` / `dateHeaderPrefixLength`（Rust 单次调用 + `clamp_summary_input`）；无 `Clock` 注入（系统时钟，测试用 `TURN_DATE_CONTEXT_KEY` extension）；**turn date 未在每 turn 起点冻结**（`freeze_turn_date` 无生产调用点：`resolve_turn_date` 仅当 extension 里已有 `TURN_DATE_CONTEXT_KEY` 时读该值，否则回退 `Local::now()`；宿主需固定某轮日期时自行经 `stream_events_with_extensions` 注入该 key）；`DEFAULT_SUMMARY_PROMPT` 维持 Rust 简化版（未引入 `ALL USER MESSAGES` 等 Java 章节）；无 `summarizeBatch`。
- **测试**：`compaction.rs` 6（`the_summary_prompt_explains_the_date_headers`、`a_same_day_transcript_renders_without_date_headers`、`a_cross_day_transcript_heads_each_day_and_escapes_quoted_labels`、`a_prior_summary_carries_its_covered_range_header_and_synthetic_users_are_framework_messages`、`extract_covered_dates_unions_prior_summaries_and_picks_the_latest_timestamp`、`compaction_records_the_covered_date_span_and_newest_timestamp`）；`workspace_context.rs` 2；`message_dates.rs` 2；`date_projection.rs` 6；`conventions.rs` 1 断言。
- **验证**：`cargo test -p agentscope-harness --lib -j 2` → 989 passed / 0 failed / 7 ignored；`compaction_metrics_test` 4 + `harness_memory_test` 22；`cargo check --workspace --all-targets -j 2` → EXIT=0；`cargo fmt -p agentscope-harness -- --check` 干净；改动未提交（`dev`）。

### HARNESS-78：dataagent 单节点工作区快照配置（Java `27ee04e42`，#5152）

- **裁定**：不适用。Java 示例应用 `agentscope-dataagent` 的 `dataagent.sandbox.snapshot-dir`，Rust 无 dataagent 示例。

### 验证

- `cargo test -p agentscope-harness --lib -j 2` → 971 passed / 0 failed / 7 ignored（compaction 32）。
- `cargo check --workspace --all-targets -j 2` → EXIT=0。

## 2027-01-01 续修：HARNESS `e5dd38983` memory 读取锚定调用方 namespace

- **改动位置**：
  - `crates/agentscope-harness/src/agent/workspace/manager.rs`：新增 `read_memory_file_utf8(ctx, relative_path)`（`require_safe_relative_path` → `read_namespaced_runtime_data`；空路径或穿越返回空串），`read_memory_md` 改为调用它（对齐 Java `readMemoryFileUtf8` 非路由分支）；`read_with_override` 文档明确只服务共享内容；`read_namespaced_runtime_data` 与 `resolve_runtime_data_path` 复用同一 `namespace_of` / `resolve_in_namespace`；task record / sweep marker 读已走 namespaced 读。
  - `crates/agentscope-harness/src/agent/workspace/namespace.rs`：新增 `impl NamespaceFactory for IsolationScope`（`get_namespace` 委派 `IsolationScope::namespace(user_id, session_id)`；`User` = userId 优先否则 sessionId，`Global` 空），主 WorkspaceManager 可 `with_namespace(..., Some(Arc::new(IsolationScope::User)))`。
  - `crates/agentscope-harness/src/tool/mod.rs`：新增共享 `pub(crate) fn runtime_from_ctx(&ToolExecutionContext) -> RuntimeContext`（读 `sessionId` / `userId` / `agentId`，非空才设）。
  - `crates/agentscope-harness/src/tool/memory_get.rs`、`memory_save.rs`、`memory_search.rs`：改用 `let rc = runtime_from_ctx(&ctx)`（原为 `RuntimeContext::default()`）；get / search 改 `read_memory_file_utf8(&rc, ..)`，search 列举 `list_memory_file_paths(&rc)`，save 仍 `append_utf8_workspace_relative(&rc, ..)`。
  - `crates/agentscope-harness/tests/harness_memory_tool_test.rs`：新增 `ctx_for` / `run_in` / `UserStoreNamespace` helper 与 2 个集成测试。
- **测试**：`agent::workspace::manager::tests::{memory_file_reads_anchor_on_the_callers_namespace, the_isolation_scope_drives_the_workspace_namespace}`；`harness_memory_tool_test::{memory_tools_anchor_on_the_callers_namespace, memory_tools_forward_the_whole_call_identity_to_the_namespace}`。
- **验证（2027-01-01，主线程）**：`cargo test -p agentscope-harness --lib -j 2` → **1011 passed / 0 failed / 7 ignored**；`--test harness_memory_tool_test` → **8 passed**；`cargo check --workspace --all-targets -j 2` EXIT=0；`cargo fmt --all -- --check` 干净。
- **残留（需主 agent 兜底）**：`crates/agentscope-harness/src/agent/harness_agent.rs`（约 L2638）主 `WorkspaceManager` 仍 `with_fs`，需改 `with_namespace(..., Some(Arc::new(IsolationScope::User)))`（对齐 Java `HarnessAgent.java:3105`）。


## 2027-01-01 续修：HARNESS-79 harness 侧 `EXEC_STATUS_UNKNOWN` / `timed_out` 透传

- **改动位置**：
  - `crates/agentscope-harness/src/filesystem/mod.rs`：`ExecuteResponse.exit_code: i32` → `Option<i32>`（`None` = 结果未知，镜像 Java `Integer exitCode` null）；`is_success() = !timed_out && exit_code == Some(0)`。
  - `crates/agentscope-harness/src/filesystem/sandbox.rs`：本地超时分支 `exit_code: Some(ExecuteResponse::TIMEOUT_EXIT_CODE)`；正常退出 `exit_status.code()`（被信号杀死 → `None`，不再伪造 `-1`；`ProcessEvents::exited` 仍记 `-1`）。
  - `crates/agentscope-harness/src/tool/shell_execute_tool.rs`：`format_execute_output(exit_code: Option<i32>, …, command: &str, compact: &CompactConfig)` 渲染 `Exit code: null`（对齐 Java `Integer` 打印 null）；`outcome = None → Unknown / is_success → Succeeded / 其余 Failed`；显式 `with_state(Success|Error)`；失败时写 `ToolErrorMetadata::of(kind, executable_scope(command), Some(kind == Timeout))`（`timed_out → timeout`（retriable=true）、`None → internal_error`、非零 → `command_failed`），成功无错误元数据；新增 `executable_scope` / `skip_launcher` / `executable_basename` / `is_assignment` / `shell_tokens`（完整移植 Java `ShellExecuteTool#execute` 的 tokenizer）。
  - `crates/agentscope-extensions-sandbox/src/fs_spec.rs`：`run` 捕获 `Sandbox::exec` 的错误——`sandbox runtime error [EXEC_STATUS_UNKNOWN]` → `ExecuteResponse{exit_code: None, timed_out: false}`；`[EXEC_TIMEOUT]` → `{exit_code: Some(124), timed_out: true}`（Java `ExecStatusUnknownException` / `ExecTimeoutException`）；其它错误仍 `Err`；`Ok` 路径 `exit_code: Some(result.exit_code)`；`execute_failure_message` 的 null exit code 渲染 `exit code null`；`run_checked` / `grep` / `glob` / `exists` 改 Option 语义。
  - `crates/agentscope-harness/tests/harness_filesystem_test.rs`、`crates/agentscope-harness/tests/shell_execute_contract_test.rs`：既有断言改 `Some(..)`。
  - 未改 `crates/agentscope-harness/src/agent/harness_agent.rs`。
- **差异（记录不改）**：`ExecResult` 无 `timed_out` 位，远端 `Ok` 路径仍以 `exit_code == 124` 推 `timed_out`（普通 `exit 124` 仍误标）；`SandboxBackedFilesystem` 本地 spawn 失败仍 `Err`（Java 为 `Internal sandbox error: -1`）；`cancelled` 分支按 `is_success` 公式置 Error/Failed + `command_failed`（Java 无 cancel 分支）；不迁 `agentscope_output_sha256` 输出 digest（HARNESS-43 已裁定）；截断提示文案保持 Rust 既有 `(output was truncated)`。
- **测试**：`shell_execute_tool::tests` 新增 7（`a_missing_exit_code_is_not_success_and_reports_an_unknown_outcome`、`a_nonzero_exit_classifies_the_failure_as_command_failed`、`a_timed_out_run_is_not_success_even_when_the_runtime_reported_exit_zero`、`exit_zero_with_traceback_output_is_an_explicit_success`、`failure_scope_recognizes_simple_prefixes_without_including_arguments`、`env_options_after_assignments_do_not_expose_arguments_in_failure_metadata`、`failure_scope_is_none_for_ambiguous_or_unsupported_syntax`）+ 增强 1（`a_confirmed_timeout_is_reported_to_the_model` 增 kind=timeout / scope=sleep / retriable=true / state=Error）；`fs_spec::tests` 新增 5（`adapter_execute_maps_an_unknown_outcome_to_a_null_exit_code`、`adapter_execute_maps_a_runtime_timeout_error_to_the_timeout_response`、`adapter_execute_keeps_other_runtime_errors_as_errors`、`execute_failure_message_renders_an_unknown_exit_code_as_null`、`exists_answers_false_when_the_exit_code_is_unknown`）；`FakeSandbox` 增 `error: Mutex<Option<(SandboxErrorCode, String)>>`。
- **验证（2027-01-01，主线程）**：`cargo test -p agentscope-harness --lib -j 2` → **1011 passed / 0 failed / 7 ignored**（含 `tool::shell_execute_tool` 新增 7 + 增强 1）；`--test shell_execute_contract_test` → **27 passed**；`--test harness_filesystem_test` → **18 passed / 1 ignored**；`cargo test -p agentscope-extensions-sandbox --lib fs_spec` → 56 passed（全 crate **331 passed**）；`cargo check --workspace --all-targets -j 2` EXIT=0；`cargo fmt --all -- --check` 干净。
- **文档**：`HARNESS__GAP_TRACKER.md` 新增 HARNESS-79 行并订正 `7ad4939f4` 行与遗留 1；`SANDBOX__GAP_TRACKER.md` §3.5.3 遗留 3 改为已接（记剩余差异）、`7ad4939f4` 行注 HARNESS-79；`EXTENSIONS_GAP_TRACKER.md` §3.5.3「仍待裁定/仍未接线」③ 标记已完成。

## 2027-01-01 续修：HARNESS `cffb72979` per-call 模型（harness 侧接线）

- **改动位置**：
  - `crates/agentscope-harness/src/agent/middleware/memory_flush.rs`：`MemoryFlushMiddleware.model` 改为 `Option<Arc<dyn Model>>`（专用 flush 模型，可为空），新增 `default_model: Option<Arc<dyn Model>>` + `with_default_model()` + `effective_model(ctx)`（专用 > `ctx.pinned_model()` > build 期主模型，对齐 Java `effectiveFlushModel`）；无模型时跳过 flush 但 offload 仍执行；`pre_compaction_memory` 改收 `Option<&Arc<dyn Model>>`，offload 不再依赖模型（`offload_messages` 改收 fs + agent/session）。
  - `crates/agentscope-harness/src/agent/memory/flush.rs`：新增 `pub(crate) fn offload_path(agent_id, session_id)`，`MemoryFlushManager::resolve_offload_path` 改为委派（行为不变）。
  - `crates/agentscope-harness/src/agent/harness_agent.rs`：记忆装配改用 `memory_config.model.clone()`（专用）+ `.with_default_model(self.model)`；embedded `ReActAgent` 转发 `model_resolver`（串接 builder 的 resolver，供 core 的 per-call 模型解析使用）；主 `WorkspaceManager` 改 `with_namespace(..., Some(Arc::new(IsolationScope::User)))`（补 `e5dd38983` 主线程兜底项）。
  - 文档：`HARNESS__GAP_TRACKER.md` 的 `cffb72979` 行改「已完成（2027-01-01，主线程落地）」。
- **差异 / 未做**：`MemoryConsolidator` 仍用 `memory_config.model.or(主模型)`（对齐 Java）；未为 `HarnessAgent` 新增公开的 `call_with_model` 方法（core `ReActAgent::call_with_model` 与 `MODEL_ID_CONTEXT_KEY` 已可用）；子上下文无需要 `stripCallerModel`（`react_agent::tool_runtime` 不写 model_id，`agent_spawn::ctx_runtime` 只重建 identity）。
- **测试**：`memory_flush::tests::{a_dedicated_flush_model_wins_over_the_per_call_model, without_a_dedicated_model_the_pinned_per_call_model_is_used, a_model_less_middleware_without_a_run_model_resolves_nothing}`；`harness_agent::tests::a_per_call_model_id_reaches_the_embedded_agent`。
- **验证**：见本轮统一验证段（主 agent 跑）。