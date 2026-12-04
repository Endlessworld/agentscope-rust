# 内存占用优化 GAP_TRACKER

> 跟踪 AgentScope durable 运行时在 ACP harness 下的堆分配与峰值内存（生产 RSS 曾从 <25MB 涨到约 184MB）。
> 本文档是**单一事实来源**：测量口径、已落地项、剩余优化点、已否决项。
> 最后更新：2026-12-03（catalog 索引化后首次 20 轮复测见 §1.8；真实会话抽样修正 checkpoint 结论；L1–L31、R20）。
> 关联：`docs/rust/durable/DURABLE_INFORMATION_MODEL_TRACKER.md`（durable 信息论方案跟踪）。

## 0. 阅读约定

- **编号**：`L*` = 已落地改动（附验证基线）；`R*` = 剩余优化点（按性价比排序）；`X*` = 已否决 / 已证伪。
- **两个口径不可混用**：
  - `MB/轮` = 单轮累计堆分配（`alloc-stats` 计数分配器）。只有**同一轮数**下的数字才可比。
  - `peak_live` = 存活堆峰值。多数改动只降前者；峰值只在特定窗口下降。
- **两条基准命令**：
  - **40 轮**（`DIAG_TURNS=40`）：报 `peak_live` / 稳态 `live` / 阶段峰值。
  - **20 轮**（`DIAG_TURNS=20`）：报每轮累计分配与各 `diag` 窗口；**每轮分配的对比必须同为 20 轮**。
- 每条都要有 `file:line` 证据；未实测的收益一律标「推断」。

---

## 1. 基线与测量

### 1.1 基准负载

真实 `AcpAgentSession::run_prompt`，离线 `EchoModel`，每轮 user 8KB + assistant reply 8KB。

### 1.2 演进（40 轮口径）

| 指标 | 改造前 | 当前 | 备注 |
|---|---:|---:|---|
| `peak_live` | 19.68MB | **16.35MB** | −17%；仍受「同一份会话多种表示并存」限制（见 §1.3） |
| 稳态 `live` | 3.65MB | 4.26MB | 单份最新 state |
| 整份 scope 解析/轮 | ~148 | **16** | = commit 次数（L1） |
| 写字节 / 40 轮 | 42.87MB | 42.87MB | 未变，磁盘格式未改 |
| `commit` / `peak_commit` | 31.21 / 39.54MB | 23.8–28 / 30–37MB | CRT retained pages，波动大 |
| 累计分配/轮（**20 轮口径**） | ≈110MB | **≈67.5MB** | 基线修正（X14）：L22 时真实值 ≈152MB/轮（旧记 98MB 是漏计）；L24 后 108MB/轮；L25 后 1727.9MB/20 轮 ≈ 86MB/轮；L26 后 1671.5MB/20 轮 ≈ 83.6MB/轮；**L27（B3-phase1）后 1394.0MB ≈ 69.7MB/轮；L28（B3-phase2）后 1350.3MB ≈ 67.5MB/轮** |

> **口径注记（2026-12-03）**：`alloc-stats` 构建用 `CountingAlloc` 替换 mimalloc，`peak_live` 会把进程初始化也算进去 —— 同负载 20 轮实测 turn 0 之前即 **25.36MB**（`live` 17.41MB 起），与上表 3.84–16.35MB 不可直接比。引用 `peak_live` 时必须说明构建。

健康信号：`drop(session)` 后 live → 0.07–0.09MB，无全局泄漏。

### 1.3 分阶段归因（20 轮口径，L28 后，累计分配）

> L28（B3-phase2）实测总计 **1350.3MB（67.5MB/轮）**，较 L27 基线 1394.0MB **−43.7MB（−2.19MB/轮，−3.1%）**。
> 分项变化：`djournal:facts` 683.7 → **640.7MB（33.4 → 31.3/轮）**；`djournal:read` 264.7MB（12.9/轮）、`acp:settle` 104.6MB（5.1/轮）均持平；`flush:done` 191.8 → 190.7MB。
> **关键取舍**：文档字节索引只在**写事务**启用。全量启用时（含只读事务）为 1391.6MB（69.6/轮）——只读事务通常只读 1–2 条，建索引（一次全扫 + 每 key 一个 `String`）比 `pick_parts` 单次扫描更贵，`djournal:read` 反弹到 14.45/轮；限定 `!read_only` 后回到 12.92 且 `djournal:facts` 保住 31.28。
> 下表是 L26 基线的分项与内容，用作对照。

| `diag` 窗口 | 累计 | 每轮 | 内容 |
|---|---:|---:|---|
| `djournal:facts` | 895.4MB | 44.8 | `backend.commit` → `FileStore::commit`；16 次写事务/轮，每次读+解析+重写整份 1.36MB scope |
| `djournal:read` | 336.6MB | 16.8 | **L26 后**：数值包含原 `djournal:encode` 窗口（两标签相邻，读回消失后被并入）。L25 时为 207.9MB：只读事务命中文档缓存，`fs::read` 从 ≈20 次/轮 → ≈7.6 次/轮（写后失效必重读）；L24 前 544.5MB / 27.2 |
| `djournal:encode` | **0** | **0** | **L26 消除**：该窗口原是提交前的幂等读回（`read_after` 分页比对），改为提交被拒后才读；entries 编码成本本来落在前一个窗口（R3 实测证实 `to_value`→`to_string` 对该窗口零影响） |
| `flush:done` | 202.9MB | 10.1 | **不是 flush 的成本**（`flush:committed → done` 恒 0.0KB）：落在 flush 之后的 tick 收尾 + turn ending 写事务，随轮线性增长 ⇒ 归 B3（§3.3 R9） |
| `checkpoint:payload` | 24.1MB | 1.2 | 被测 payload 本体 |
| `djournal:stored` | **0** | 0 | L22 前为 12.7MB/轮（提交后二次 `head()`） |
| `acp:settle` | **102.9MB** | **5.1** | L24 后：`catch_up` 增量折叠 + 每轮克隆 `state_json`（≈2MB/轮）；L25 后内部 `JournalProjection::read` 命中文档缓存，再降 40MB；此前片段 505.8MB |
| `acp:reconcile` | **0** | **0** | L24 后不再触发（正常轮无悬挂）；此前片段 527.9MB |

> **A/B（2026-11-19，同一 20 轮）**：把 `settle_finished_turn_uncertainties` 临时短路（`if false && …`）后，全部窗口之和 **3043.8MB → 2021.9MB（−1021.9MB = −51.1MB/轮）**，说明 settle 路径真实成本 ≈51MB/轮（约总量三分之一）。**L24 落地后实测 2160.9MB（−882.9MB = −44.1MB/轮，−29%）**：比短路版多 139MB，即增量检查成本（`acp:settle` 142.8MB/20 轮，其中 ≈40MB 是每轮 `catch_up` 克隆整份 `state_json`）。`peak_live` 8.96 → 9.90MB（缓存常驻 +0.94MB）。
>
> **L25（R2）后实测 1727.9MB（再 −433MB = −21.7MB/轮，−20%）**，全部来自只读事务不再读整份文档：`djournal:read` 544.5 → 207.9MB、`acp:settle` 142.8 → 102.9MB、`flush:done` 216.9 → 202.9MB。`peak_live` 9.90 → **11.21MB**（文档缓存常驻 1.36MB）。`txns` 计数 76–86 → **16–17/轮**：只读事务不再计入 `TRANSACTIONS`（它们走 `read_transaction`）。
>
> **L26（R4）后实测 1671.5MB（再 −56.4MB = −2.82MB/轮，−3.3%）**：正常路径不再做提交前的幂等读回，`djournal:encode` 窗口归零、`jreads` 15 → **3**/轮；`djournal:facts` 895.4MB、`sbytes` 21,287,416、`peak_live` 11.21MB 均不变（磁盘格式未动）。反向验证：短路 `replay_head` 后 `a_stale_journal_position_is_rejected`（`idempotent replay` 断言）与 `tool_facts_test` 的 replay 用例失败。

`peak_live` 的阶段峰值（40 轮口径）：`checkpoint:skipped` 16.36 / `checkpoint:done` 15.36 / `step:request_built` 13.67 / `checkpoint:capture` 10.58 / `commit:finish` 10.26MB。
⇒ **峰值出现在 checkpoint 时刻**：state 与其转义 payload / 待提交批次同时在内存里。
⇒ 真实会话抽样（§1.7）把这一份拆开了：I 帧 payload 平均 **279.8KB**、P 帧 **2.2KB**，**context 占 99.23%** —— 峰值窗口里 checkpoint 那一份几乎全是 context。

### 1.4 存储侧计数（turn 9，20 轮口径）

`parses=16 picks=8 jreads=3 writes=16 sbytes`（L26 后；L25 时 `jreads=15`）；**`txns` 16–17/轮**（L25 前 76–86：只读事务现在走 `read_transaction`，不计入 `TRANSACTIONS`）。scope 文档 **1.36MB**；`sbytes` 21.3MB/轮 ÷ 1.36MB ≈ **16 次全量重写/轮**；blobs 192 个 / 23.4MB（135 个 64–256KB，最大 270KB）。

结构性结论：**每个事务都读整份文档**（86 事务/轮），**每个写事务都重写整份**。这是 44–152MB/轮分配的主干。

### 1.5 测量工具

```powershell
$env:DIAG_TURNS='40'
cargo test -p agentscope-extensions-acp --features alloc-stats --test acp_live_memory_test -- --ignored --nocapture --test-threads=1
```

- 探针：`crates/agentscope-core/src/diag.rs`，**默认零成本**（未 `enable()` 时每次 mark 仅一次 relaxed 原子读）。
- 装配：`diag::register_live(mem::live_bytes)` + `diag::enable()`；打印 `diag::peak_by_label()`。
- 标签是**线程局部**：`--test-threads=1` + 单线程 runtime 下可信，多线程会串味（L15/L20 的教训）。
- 环境变量：`DIAG_TURNS`、`DIAG_USER_BYTES`、`DIAG_REPLY_BYTES`。
- 临时 `eprintln!("DIAG …")` 探针在用完后**必须还原**（收尾前 `rg 'DIAG "'` 应为空）。

### 1.6 SQLite 后端与压实策略（20 轮口径，2026-11-20）

**SQLite vs FileStore（同负载 8KB + 8KB ×20，默认 SQLite）**

| 指标 | FileStore | SqliteStore | 变化 |
|---|---:|---:|---:|
| 总分配 | 1350.3MB | **1180.8MB** | −12.6% |
| 每轮 | 67.51MB | **58.97MB** | −8.54MB/轮 |
| `peak_live` | 10.85MB | **3.84MB** | −65% |
| 耗时 | 14.18s | **7.05s** | −50% |
| 磁盘 | 23.77MB | **8.27MB** | −65% |

> 磁盘后改为 `durable.db`（8,663,040B，同负载）；`shared_across_hosts=false`（WAL 不能放网络文件系统）。

**压实策略（L29，SQLite 20 轮）**

| 指标 | 10% 增长（旧） | 2× 增长 + 12MB 兜底 | 变化 |
|---|---:|---:|---:|
| `djournal:facts` | 820.5MB | **473.9MB** | −42.3% |
| `djournal:read` | 122.7MB | 122.7MB | 持平 |
| `flush:done` | 96.5MB | 94.9MB | −1.6MB |
| `acp:settle` | 75.2MB | 92.8MB | +17.6MB |
| `peak_live` | 3.84MB | 3.84MB | 持平 |
| 磁盘 | 8.66MB | **10.79MB** | +25% |

> 8MB 兜底：`djournal:facts` 504.7MB / 磁盘 9.36MB；12MB 兜底：473.9MB / 10.79MB；完全禁用压实：329MB / 18.15MB。FileStore 同策略：`djournal:facts` 625.6→**557.7MB（−10.9%）**、磁盘 23.77→**24.92MB（+4.8%）**、`peak_live` 10.85→**10.37MB**。策略同时修复 >8MB 但增长 <10% 的 scope 永不 trim 的老问题。

**Checkpoint 间隔（L30，20 轮）**

| 指标 | 逐轮 full checkpoint | 首帧 + 15MB 间隔 | 变化 |
|---|---:|---:|---:|
| SQLite `djournal:facts` | 473.9MB | **82.8MB** | −82.5% |
| SQLite `djournal:read` | 122.7MB | **47.0MB** | −61.7% |
| SQLite `flush:done` | 94.9MB | **41.0MB** | −56.8% |
| SQLite `acp:settle` | 92.8MB | **27.8MB** | −70.0% |
| SQLite 磁盘 | 10.79MB | **4.76MB** | −55.9% |
| SQLite `peak_live` | 3.84MB | **4.37MB** | +0.53MB |
| FileStore `djournal:facts` | 557.7MB | **322.1MB** | −42.2% |
| FileStore 磁盘 | 24.92MB | **4.23MB** | −83.0% |
| FileStore `peak_live` | 10.37MB | **6.58MB** | −36.5% |

> 探针「跳过全部 checkpoint」为 `djournal:facts` 110.6MB / `peak_live` 6.78MB；间隔版（首帧 + 15MB）反而更低（82.8MB / 4.37MB），因为不再反复写入随后被回收的 full checkpoint。间隔常量 `CHECKPOINT_INTERVAL_BYTES=15MB`，由 `RecorderState.bytes_since_checkpoint` 计数。

> **L30 修正（重要）**：上表是在「turn 边界不强制 checkpoint」的版本上测的；该版本在 deferred 期间 `capture_state` 会先把 `previous_state` 换成新值但没写盘，轮到终态强制 capture 时被 `unchanged` 短路，导致持久化终态回退（`three_process_test` 抓到 `"go"` 而非终态）。修正（`recorder.rs` 的 `checkpoint_due` 在 `unchanged` 之前计算 + turn 边界强制写）后重新测得 SQLite 20 轮：`djournal:facts` **388.6MB**、`djournal:read` 122.7MB、`flush:done` 176.0MB、`acp:settle` 84.3MB、磁盘 **11.4MB**、`peak_live` 3.93MB、6.46s（FileStore 尚未复测，仍为 L30 旧值）。因此「82.8MB/4.76MB」是不可用的错误基线，后续以 388.6MB/11.4MB 为准。
>
> 内容寻址 event 级（X19）：已实现并全绿，20 轮 `djournal:facts` 388.6→**457.2MB**、`acp:settle` 84.3→**157.4MB**、总分配 ≈870→**1010MB**、磁盘不变 11.4MB，已完全回退。

> L31：`prune` 保留 `event-id` digest 标记；20 轮 ACP `jentries=357 < EVENT_RETENTION=1024`，未触发裁剪，基线不变（每个已提交事件一个标记）。

### 1.7 真实会话抽样（2026-12-03）

> 目的：确认「checkpoint 里 context 占多少」不是合成负载的假象。数据源是真实生产库
> `.agentscope/workspace/.agentscope/durable/durable.db`（569MB），不是 `EchoModel` 基准。

**筛选**：按 scope 统计 `"type":"message/*"` 事件数，**消息数 > 50 的会话共 17 个**（最多 927 条）。每个 scope 取**最大**的 `state/checkpoint` 事件，共 **41 个真实会话**；解析三层嵌套（event → `payloadJson` → `stateJson` → state）后量 I 帧（全量 state）与 P 帧（去掉 `context`）。

| context 消息数 | I 帧 payload | P 帧 payload | context 占比 | 转义膨胀 |
|---:|---:|---:|---:|---:|
| 19 | 1,094,606 B（1.07MB） | 1,628 B | 99.85% | 1.006× |
| 320 | 884,877 B | 1,630 B | 99.82% | 1.067× |
| 250 | 822,966 B | 1,630 B | 99.80% | 1.058× |
| 199 | 826,052 B | 1,629 B | 99.80% | 1.054× |
| 221 | 783,421 B | 1,630 B | 99.79% | 1.062× |
| 197 | 541,775 B | 1,630 B | 99.70% | 1.059× |
| 15 | 54,950 B | 4,190 B | 92.37% | 1.072× |
| 4 | 3,997 B | 2,158 B | 46.01% | 1.142× |
| **41 样本汇总** | **平均 279.8KB** | **平均 2.2KB** | **平均 99.23%** | **1.006–1.170×** |

**非 context 字段的真实构成**（41 个样本一致）：

| 字段 | 大小 | 说明 |
|---|---:|---|
| `permission_context` | 851 B / 1,317 B | 固定基线，与是否交互无关 |
| `tasks_context` | 117 B（空） / 2,196–2,988 B（有 todo） | 多数会话为空 |
| `tool_context` | 113 B | 无子代理注册 |
| 其余标量 | < 100 B | `session_id` / `reply_id` / `cur_iter` … |

**结论**：

1. 真实会话里 **context 占 checkpoint payload 的 99.23%**；P 帧基线只有 **1.6KB（无任务）/ 4.2KB（有任务）**。
2. 单次 checkpoint 最大 **1.07MB**，且与消息数不成正比（19 条消息的会话比 320 条的更大 ⇒ 单条工具输出可以极大）。
3. 转义膨胀 **1.006–1.170×（平均 ≈1.06）**，不是合成「代码密集」样本的 1.40× ⇒ R7 的真实收益按 payload 的 ~6% 计，而不是按 8KB 基准推的 +2–3MB/轮。

### 1.8 catalog 索引化后首次 20 轮复测（2026-12-03）

> 目的：模型目录索引化（`09cfc47` / `f4c7999`）落地、并完成一轮 clone 级清理后，确认 20 轮口径**无回归**。
> 口径与前文一致：SQLite + P 帧 + `alloc-stats`，`DIAG_TURNS=20`，`--ignored --nocapture --test-threads=1`；日志 `%TEMP%\acp20_now.log`。

| 指标 | L32-fix 基线（索引化前） | 本次（索引化后） | 变化 |
|---|---:|---:|---:|
| turn 0 `live` | 17.45MB | **1.07MB** | −16.38MB |
| turn 19 `live` | 18.11MB | **1.73MB** | −16.38MB |
| **20 轮累计 `live` 增量** | +0.66MB | **+0.66MB** | **0** |
| `peak_live` | 25.36MB | 26.10MB | +0.74MB（噪声） |
| `djournal:facts` | 45.0MB | **37.8MB**（37764.7KB） | −16.1% |
| `djournal:read` | 27.4MB（27424.8KB） | **2.0MB**（1992.0KB） | −92.7% |
| `flush:done` | 40.4MB | 42.6MB（42634.3KB） | +5.5%（噪声） |
| `acp:settle` | 9276.3KB | **9276.3KB** | **0（逐字节）** |
| `checkpoint:payload` | 5336.7KB | **5336.7KB** | **0（逐字节）** |
| `reasoning:provider` | ≈147KB/轮 | 152KB/轮（3042.1KB/20 轮） | +3.4%（噪声） |
| turn19 `sbytes` | 212770 | 202075 | −5.0% |
| 结果 | 全 `EndTurn` | 全 `EndTurn`（3 passed，4.26s） | — |

**结论**

1. **逐轮行为无回归**：20 轮累计 `live` 增量 **+0.66MB（≈33KB/轮）** 与基线完全一致；`acp:settle`、`checkpoint:payload` **逐字节相同**（9276.3KB / 5336.7KB）；20 轮全部 `EndTurn`，无 `Refusal`。
2. **基线整体下移 16.38MB 归因目录索引化**：`live` 起点 17.41MB ≈ 旧 JSON 解析常驻 **17.27MB**；索引化后 `ensure_loaded()` 仅 **+778KB**，与本次 1.07MB 吻合。`peak_live` 基本持平（受进程初始化主导）。
3. **clone 级清理在该口径下不可测，且符合预期**：`reasoning:provider` 152KB/轮 vs 147KB/轮（噪声内）；整轮总量噪声（`flush:done` ±5%）远大于 clone 影响量级（R12 已定量为总量的 0.22%）。**验证 clone 改动应看局部窗口或单测计数，不要用 20 轮总量。**
4. **待归因**：`djournal:facts` 45.0→37.8MB、`djournal:read` 27.4→2.0MB 与 clone 改动无关（未触碰 durable），需 A/B 才能区分 SQLite 文档缓存 / 压实策略 / 后端配置；`djournal:encode` 出现 3876.7KB（L26 记录为 0），未归因。

**本次窗口快照（20 轮累计，KB）**：`acp:run_enter` 19438.2、`flush:done` 42634.3、`djournal:facts` 37764.7、`acp:settle` 9276.3、`checkpoint:payload` 5336.7、`context:layout` 5190.1、`djournal:encode` 3876.7、`reasoning:provider` 3042.1、`step:publish_ctx` 2873.4、`step:request_ready` 2539.3、`acp:after_settle` 2308.9、`flush:batch` 2095.2、`djournal:read` 1992.0、`reasoning:entered` 1759.9、`step:reasoning_done` 1456.4、`checkpoint:done` 1334.8、`checkpoint:plan` 1103.1、`reasoning:normalized` 989.6、`checkpoint:skipped` 858.7、`checkpoint:prefix` 472.2；`djournal:stored` / `flush:committed` / `context:enter` / `context:evict` / `context:materials` 均 0.0KB。

---

## 2. 已落地（L1–L31）

| # | 改动 | 位置 | 效果 | 验证 |
|---|---|---|---|---|
| L1 | `StagedTxn` 惰性化：`get(k)` 按需 `pick_parts`、`keys()` 走 `key_map`、`commit` 用 `RawDocument`（`BTreeMap<String, Box<RawValue>>`）、`roll_out`/`collect_blobs` 走 RawValue | `durable/src/store/file.rs` | 整份解析 148→16/轮 | durable 105 |
| L2 | `Txn::get_all`（默认逐个 `get`，FileStore 整页一次取）；journal 读取改 `keys`+`get_all` | `store.rs`、`backend/query.rs`、`backend/commit.rs` | 消整页 O(n²)（compaction 61.9s→14s） | durable 105 |
| L3 | `turn::frame()` 只读 thread/turn/checkpoint 三键 | `backend/turn.rs` | 减少整份解析 | `frame_read_traffic_test` |
| L4 | `publish_context` 先比较后复制 | `core/agent/react_agent.rs` | `commit` −1.5MB | core 572 |
| L5 | `AgentState.context: Vec<Msg>` → `Arc<Vec<Msg>>`（`context_mut()` = `Arc::make_mut`） | `core/state/agent_state.rs` + 全部调用点 | `peak_live` 17.71→16.74MB | core/harness/durable/acp |
| L6 | 请求构建 `with_capacity` + `extend_from_slice` | `react_agent.rs` | 少一次临时分配（峰值无变化） | 同上 |
| L7 | `core::diag` + 计数分配器 `observe` + 阶段 marks | `core/src/diag.rs`、`acp/src/mem.rs` | 观测能力（生产零成本） | — |
| L8 | context 编译不触发省略时 move 请求消息；`at_path` 用 `mem::take` | `harness/agent/context/builder.rs`、`middleware/at_path.rs` | `step:published` 9.68→9.21MB | harness 734 |
| L9 | `tasks/permission/plan_mode/tool_context` 改 `Arc`（`Arc::make_mut`） | `core/state/agent_state.rs` + 4 处迁移 | 每 tick 不再深拷贝这四块 | core 572 / harness 734 |
| L10 | `Msg.content: Arc<Vec<ContentBlock>>`（`content_mut()`），全 workspace 61 处迁移 | `core/message/msg.rs:78` | `peak_live` 16.74→16.35MB；`request_built` 14.59→13.65MB | 全绿（含 fmt） |
| L11 | capture 的 5 个追加点改借用结构体直序列化（不再 `json!` 建树） | `core/journal/recorder.rs` | 40 轮负载未触发（`replaced=false`），保留给 compaction 重写整份 context 时 | core 572 |
| L12 | `HashingSink` 顺带累加转义长度；`checkpoint_payload` 一次预分配 | `recorder.rs` | `checkpoint:appended` 16.28→15.95MB | core 572 |
| L13 | **M4**：`write_json` 流式写盘（`to_writer` → `CountingSink<BufWriter<File>>` → rename） | `durable/src/store/file.rs` | 整份 scope 不再进 `Vec<u8>` | durable 67 + 170 |
| L14 | **M1**：`payload_json: String → Arc<str>` | `core/journal/event.rs`、`recorder.rs`、`atomic.rs` | 克隆事件不复制 payload 文本（L19 改类型） | core/harness/durable |
| L15 | 线程局部探针（窗口状态按线程）+ `checkpoint:skipped/done` 出口边界 | `core/src/diag.rs`、`recorder.rs` | 证明 capture 内部几乎不分配（`fingerprint` 64KB/40 轮累计） | 40 轮实测 |
| L16 | 发现：`StoreJournalStorage::compare_and_set` 把 journal 字节 base64 内联（1.33×）；`FileStore` 本有 `$blob` 外置 | `harness/agent/session/store.rs` | ACP 走文件后端、无 base64 ⇒ 不改，记录备查（X6） | — |
| L17 | **M2a 第一步**：`externalize` 用 `CountingSink` 判定 + `store_blob_streamed`（边写边哈希 → 临时文件 → 按 digest rename） | `durable/src/store/file.rs` | 去掉 turn 39 约 3.8MB/轮的临时缓冲；`sbytes` 字节不变 | durable 67 |
| L18 | `hash_events()`：`Sha256Sink` 直接吃 `to_writer` 字节；替换 commit / `read_commit` / 无 blob 复核三处 `hash(&to_vec(...))` | `core/journal/atomic.rs` | commit 不再为算校验和物化整批（probe：`finish` 6.5→2.2MB/轮） | 新增字节等价用例 |
| L19 | `payload_json: Arc<str>` → `Arc<String>`（`Arc::new(String)` 不拷贝） | `event.rs`、`recorder.rs`、`atomic.rs` + 22 处测试字面量 | checkpoint 窗口 −2.0MB/轮 | core 573 / harness 734 |
| L20 | `diag` 标签改 task-local + 6 个思考阶段标记 | `core/src/diag.rs`、`react_agent.rs`、`recorder.rs` | 消除跨任务误记（`checkpoint:skipped` 2.78GB→1.21GB） | 20 轮实测 |
| L21 | `flush` / `AtomicThreadJournal::commit` / 适配器 `commit` 加密标记 | `recorder.rs`、`atomic.rs`、`backend_thread_journal.rs` | 定位到 durable commit 路径占 ≈95% | 20 轮实测 |
| L22 | **方案 A**：`BackendThreadJournal::commit` 用本地推导的 `Head` 取代提交后二次 `head()` | `durable-adapter/backend_thread_journal.rs` | `djournal:stored` 12.7MB/轮 → **0** | 新用例 `the_head_a_commit_returns_is_the_one_a_reader_sees`；41 targets / 351 passed |
| L23 | 诊断标记：ACP `acp:prompt_enter/prompt_done/run_enter/before_settle/settle/settle_read/reconcile/after_settle`；harness `context:enter/collect/materials/evict/project/layout`；测试新增 `DIAG_EVENTS_ALL=1`（打印全部窗口） | `acp/src/session.rs`、`harness/agent/context/builder.rs`、`acp/tests/acp_live_memory_test.rs` | 把 settle（≈51MB/轮）与 context 编译各自归因；证明 `flush:committed` 恒 0.0KB | harness lib 734 / acp 22 targets 181 passed / fmt 干净 |
| L24 | **R1**：`settle_finished_turn_uncertainties_cached` — `SessionRuntime` 持跨轮 `JournalProjection` 缓存，每轮 `catch_up` 只 fold 新增事件；无悬挂直接返回，有悬挂才 `reconcile` 并清缓存 | `acp/src/session.rs`、`durable` 不改 | 20 轮总分配 **3043.8 → 2160.9MB（−44.1MB/轮，−29%）**；每轮全量折叠读消失；`peak_live` 8.96 → 9.90MB（缓存常驻，+0.94） | 新用例覆盖全量/命中/失效三条路径；acp 22 targets / 181 passed / 4 ignored / fmt 干净 |
| L25 | **R2**：`RecordStore::read_transaction` + `store::txn_read` + `FileStore` 文档缓存（`stamp(len,mtime,created)` → `Arc<Vec<u8>>`，双 stamp 夹读）；**写事务绝不读缓存**，只读事务的 `put`/`schedule` 直接报错；`backend/query.rs` 8 个只读入口改 `with_session_read`（`prune_events` 保持写） | `durable/src/store.rs`、`store/file.rs`、`backend/{mod,query}.rs` | 20 轮总分配 **2160.9 → 1727.9MB（−21.7MB/轮，−20%）**；`djournal:read` 544.5 → 207.9MB；`peak_live` 9.90 → 11.21MB（缓存常驻 1.36MB） | 新用例：只读事务只读一次盘 / 写后失效 / 另一 host 写后失效 / 只读拒写；durable 108 passed（含 `three_process_test`）/ adapter 全绿 / acp 181 / harness 734 / fmt 干净 |
| L26 | **R4**：幂等读回从提交前移到提交被拒后（新 `BackendThreadJournal::replay_head`，固有方法）；正常路径直接提交，只在 `state.journal_position` 不一致或 commit 报错时读回比对（同 id 同内容 → 返回 head；同 id 不同内容 → 报错） | `durable-adapter-agentscope/src/backend_thread_journal.rs` | 20 轮总分配 **1727.9 → 1671.5MB（−2.82MB/轮，−3.3%）**；`djournal:encode` 9.3MB/轮 → **0**；`jreads` 15 → **3**；`sbytes` 21,287,416 不变 | 反向验证：短路 `replay_head` 后 `a_stale_journal_position_is_rejected`（`idempotent replay` 断言）与 `tool_facts_test` replay 用例失败；adapter 66 / acp 181 / harness 734 / fmt 干净 |
| L27 | **B3-phase1**：`FileStore` 写路径改 append-only——文档作基线，每次提交向 `scopes/<digest>.log` 追加一行 `LogDelta`（`{"puts":{part:value},"removes":[part]}`，payload 仍按 `BLOB_THRESHOLD` 外置），不再整份重写；读侧 `Overlay` 叠加（`read`/`keys`/`read_parts`/`scope_parts` 均「tail 优先、文档 `pick_parts` 兜底」）；log ≥ `LOG_COMPACT_BYTES`（256KB）时 `compact_scope` 折成整份文档；**首次提交即建文档**（否则读侧永远走 overlay-only）；新增 `overlays` 解析缓存（`log_stamp` 校验、`DOCUMENT_SCOPES=4`）；`scope_bytes` = 文档 + tail | `durable/src/store/file.rs` | 20 轮 **1671.5 → 1394.0MB（−13.9MB/轮，−16.6%）**；`djournal:facts` 895.4→**683.7MB**（44.8→33.4/轮）、`djournal:read` 336.6→**264.7MB**（16.8→12.9/轮）、`flush:done` 202.9→**191.8MB**、`acp:settle` 持平；`peak_live` 11.21→**10.71MB**。中间态留档：无 tail 缓存时 1949.2MB（97.5/轮，净变差） | 新增 4 用例（写后读 / 尾部半行容错 / 压实后一致 / 重开进程一致）；`compaction_test` 的字节曲线断言按新语义重写（`root_record` 走 store 读、trim 判定用 `compacted_bytes`、`positions.len()==1`）；`frame_read_traffic_test` 恢复（首次提交建文档）；durable 74 lib + 20 targets / adapter 14 targets / acp 21 targets 全绿 / fmt 干净 |
| L28 | **B3-phase2**：文档字节索引 `DocumentIndex`（`part → (start, end)`，用 `&RawValue` 零拷贝定位，`complete` 标志 + 范围校验兜底）+ 事务内复用（`StagedTxn.index`）；`document_value` / `document_keys` 在**写事务**走索引，**只读事务仍 `pick_parts` / `key_map`**（只读通常 1–2 条，建索引是负收益） | `durable/src/store/file.rs` | 20 轮 **1394.0 → 1350.3MB（−2.19MB/轮，−3.1%）**；`djournal:facts` 33.4 → **31.3/轮**；`djournal:read` 12.9、`acp:settle` 5.1 持平。全量索引（含只读）为 1391.6MB、`djournal:read` 反弹 14.45/轮——留档为 X16 | 新增 2 用例（`the_document_index_places_exactly_what_a_scan_reads`：转义/嵌套/unicode/空对象/null/缺失逐值对拍；`a_transaction_reads_several_records_through_one_index`）；durable 76 lib / 20 targets / adapter 14 / acp 21 / fmt 干净 |

| L29 | **压实策略**：`MIN_GAIN_DIVISOR` 10→2（当前体积翻倍才 trim）+ `COMPACT_CEILING_BYTES=12MB` 绝对兜底 | `durable/src/backend/compact.rs` | SQLite 20 轮 `djournal:facts` 820.5→**473.9MB（−42.3%）**、DB 8.66→**10.79MB**、`peak_live` 3.84；FileStore `djournal:facts` 625.6→**557.7MB（−10.9%）**、磁盘 23.77→24.92MB、`peak_live` 10.85→10.37；8MB 兜底为 504.7MB/9.36MB（12MB 更优）；修复 >8MB 但增长 <10% 的 scope 永不 trim | durable 77 lib / 20 targets、sqlite 5、契约 11、acp lib 138、acp live 20 轮 / fmt 干净 |

| L31 | **prune 保留 `event-id` 幂等标记**：`compact::prune` 只删 `event:*`，不再删 `event-id:*`；被剪事件的重放命中标记后是 no-op，不会以新 sequence 复活；新增回归用例（剪后标记仍在、重放不追加、同 id 异内容仍 conflict） | `durable/backend/compact.rs` / `mod.rs` / `query.rs` | 20 轮 ACP `jentries=357 < EVENT_RETENTION=1024`，未触发裁剪，内存/磁盘基线不变；每个已提交事件保留一个 digest 标记（正确性优先） | durable 78 lib + 20 targets / sqlite 5 / 契约 11 / acp lib 138 / fmt 干净 |
| L30 | **Checkpoint 间隔 + turn 边界强制**：`CHECKPOINT_INTERVAL_BYTES=15MB`；首次 capture 与每 15MB journal payload 写一次 full `state/checkpoint`，其余只写 message/tool/changed 事件；`RecorderState.bytes_since_checkpoint` 计 payload 字节，写后清零；新增 `checkpoint:deferred`；**修正**：`checkpoint_due` 在 `unchanged` 短路之前计算，turn 收尾（`run_*`）与 `durable_boundary` 强制写 full checkpoint（否则 deferred 期间 `previous_state` 抢先更新但未落盘，终态回退） | `core/journal/recorder.rs` | SQLite 20 轮（修正后）`djournal:facts` **388.6MB**、`djournal:read` 122.7MB、`flush:done` 176.0MB、`acp:settle` 84.3MB、DB **11.4MB**、`peak_live` **3.93MB**、6.46s；L30 原始的 82.8MB/4.76MB/2.69s 是终态回退的错误基线；FileStore 尚未复测（保留 L30 的 322.1MB/4.23MB/6.58MB/9.99s） | core 574 / harness 734 / durable 80 lib + 20 targets / sqlite 5 / 契约 11 / acp lib 138 / adapter 全绿 / acp live 20 轮 / fmt 干净 |

| L32 | **P 帧落地（R20）**：打开 `CHECKPOINT_PREFIX_FRAMES = true`；turn 边界只写 `SansContext`（`contextFromEvents: true` + `stateDigest`），首帧/每 15MB 仍写 full；恢复路径迁移：`checkpoint::decode_frame` 识别 P 帧，`AgentScopeExecutionHost::open` 走 `JournalProjection::read` + `restore()` 拼回 `message/*`；`state_of_checkpoint_entry` / `checkpoint::from_batch` 对 P 帧保留父对象（不提前解成空 context 的 state）；`compact::reclaim_payloads` 保留「最新 + 最近 full」两个 payload | `core/journal/recorder.rs`、`durable-adapter/{checkpoint,execution_host}.rs`、`durable/backend/{mod,compact}.rs` | 真实会话 §1.7：I 帧 279.8KB → P 帧 2.2KB（−99.2%）；core 614 / harness 764 / durable 99 lib / adapter 全绿 / acp lib 184 | 新用例：`a_prefix_checkpoint_restores_the_conversation_from_message_facts`（先失败后绿）、`three_process_test` 断言 P 帧 + 投影重建、`payloads_to_keep` 3 个单测 |
| L32-fix | **P 帧 digest 修复（20 轮 live 暴露）**：首版 `stateDigest` 对**整个状态**哈希，状态里 `permission_context.allow_rules` 等是 `std::HashMap`（迭代顺序按实例随机），写端用活态实例、读端把 `stateJson` 重新 parse 成新实例再序列化 → 字节不同 → digest 必然失配（真实会话有 4 条 allow_rules 才复现，空 map 单测漏掉）。现 digest 只覆盖**会话消息**（`context_digest`，`Msg` 序列化跨 JSON 往返稳定），非 context 字段本就取自 `stateJson` 原样不必校验；校验移到 realign/extensions **之前**（此时 `restored.context` 恰为重建结果） | `core/journal/{recorder,views}.rs` | 修复前 20 轮 ACP live：turn 1 起全部 `Refusal`（`failure` 记录 `checkpoint state digest ... does not match the state rebuilt from the journal`），基线不可用；修复后 20 轮全部 `EndTurn`，`live` 17.45→18.11MB、`peak_live` 25.36MB 持平、`djournal:facts` 45.0MB/20 轮、`djournal:read` 27.4MB、`flush:done` 40.4MB、`acp:settle` 9.3MB（P 帧下 checkpoint:payload 仅 5.3MB/20 轮）；journal 累积 40 条 `message/*`、40 个 checkpoint（39 prefix + 1 full） | 新用例 `a_prefix_checkpoint_digest_survives_a_populated_permission_context`（真实 4 规则形态）；core journal 161 / adapter 全绿 / acp lib 184 / 20 轮 live 全绿 |

> L32-fix A/B 测量口径（**全帧 vs P 帧，同一 20 轮同命令**，2026-12-03）：同会话、`DIAG_TURNS=20`、`--features "durable durable-sqlite alloc-stats"`，两次均强制重编译（`Compiling agentscope-core`），唯一变量 `CHECKPOINT_PREFIX_FRAMES`（false/true）。全帧（false）：`djournal:facts` **246566.6KB**、`flush:done` 146733.0KB、`djournal:read` 96444.9KB、`acp:settle` 48411.4KB、`step:request_ready` 26789.4KB、`checkpoint:payload` 24119.1KB；DB **3919872B ≈3.74MB**，40 个 checkpoint 全 full（`contextFromEvents=0`）。P 帧（true）：`djournal:facts` **45012.2KB（−81.7%，5.48×）**、`flush:done` 43641.8KB（−70.3%，3.36×）、`djournal:read` 27424.8KB（−71.6%，3.52×）、`acp:settle` 9276.3KB（−80.8%，5.22×）、`checkpoint:payload` **5336.7KB（−77.9%，4.52×）**、`step:request_ready` 2648.1KB（−90.1%）；DB **2473984B ≈2.36MB（−36.9%）**，40 个 checkpoint = 17 prefix（~1945B 小帧）+ 1 full + 其余占位，`contextFromEvents=17`。**live/peak_live 基本持平**（turn0 17.45MB；turn19 全帧 18.05MB vs P 帧 18.11MB；`peak_live` 25.36MB 两者相同，受进程初始化主导）——收益集中在**累计分配/写入与磁盘**，不是每轮 live 峰值。turn0 `sbytes` 全帧 230748 / P 帧 217943、turn19 全帧 717223 / P 帧 212770（P 帧每轮写入不随会话增长）。

> L22 的三条前提（改动前已核实，**别改坏**）：`backend/commit.rs` 的 commit 不续租、不改 `thread.epoch`、不清 `turn.owner`（普通 Running 批次）；全仓库只有 `recorder::flush` 消费 `commit()` 返回值且只取 `head.seq`。

---

## 3. 剩余优化点

### 3.1 可直接做（不碰磁盘 wire、不碰跨语言契约）

> R3–R6 已于 2026-11-19 全部处理：**R3 已实现并回退**（实测净收益为负 → X15）；**R4 落地为 L26**；**R5 归 R8**（CPU 侧，无独立内存收益）；**R6 关闭**（`scope_bytes` 只是 `fs::metadata`，零堆分配）。

### 3.2 需批准（动 wire / 跨语言 / 大工程）

> R19 已落地为 L30（checkpoint 间隔）；R20 已落地为 L32（P 帧）；R7/R8 仍需批准。

#### R7 —— B2b：journal `payload` 去掉一层 `payloadJson` 字符串转义

- **收益（2026-12-03 修正）**：与内容类型强相关。真实会话抽样（§1.7）payload 转义膨胀 **1.006–1.170×（平均 ≈1.06）** ⇒ 只值 payload 的 ~6%；纯代码/JSON 密集内容可到 **1.40×**。8KB 基准的「+2–3MB/轮」是按该负载推的，真实会话应按 `djournal:facts` 的 payload 总量折算（平均 checkpoint 279.8KB/次）。
- **代价**：改 core `JournalEvent` 契约 + Java wire `PROTOCOL_VERSION`，约 30 处调用点。
- **优先级（2026-12-03）**：低于 R20 —— P 帧省 99.2%，R7 省 ~6%。

#### R8 —— B3：单文档全量重写 → append-only log + 周期快照

- **状态（2026-11-20）**：**phase1 已落地为 L27**（append-only tail）、**phase2 已落地为 L28**（文档字节索引，**未改磁盘格式**）。合计 20 轮 **1671.5 → 1350.3MB（−16.1MB/轮，−19.2%）**。**L29 压实策略**把 `djournal:facts` 从 625.6 降到 **557.7MB**；**SQLite 后端（§1.6）**把总分配降到 **1180.8MB**、峰值 3.84MB。原估（60–70MB/轮）偏高。
- **剩余（2026-11-20）**：SQLite `djournal:facts` 仍占 **473.9MB/20 轮 ≈23.7MB/轮**（FileStore 557.7MB/20 轮 ≈27.9MB/轮）；主体是 `state/checkpoint` 全量 payload（见 R19）。磁盘格式（快照 + `formatVersion`）仍是未动选项。
- **前置**：独立工作树，先写崩溃恢复测试。

#### R19 —— checkpoint I/P 帧（间隔已落地为 L30；P 帧见 R20）

- **结果**：`CHECKPOINT_INTERVAL_BYTES=15MB`；首次 capture 与每 15MB 写一次 full `state/checkpoint`，其余只写事件。SQLite 20 轮（修正后）`djournal:facts` **388.6MB**、`djournal:read` 122.7MB、`flush:done` 176.0MB、`acp:settle` 84.3MB、DB **11.4MB**、`peak_live` 3.93MB。（L30 原始的 82.8MB/4.76MB 是终态回退的错误基线。）
- **不要做**：per-turn P-frame diff（链式叠加）。事件本身就是最细的 diff；checkpoint 是加速恢复的快照，改成 diff 链会与 `prune` / `reclaim_superseded_checkpoints` 冲突，且 X19 已证「在事件流上加间接层」负收益。
- **剩余**：SQLite `djournal:facts` 388.6MB/20 轮；下一步是写事务合并（16 次/轮 → 1–2 次）与 `prune` 保留幂等标记。

#### R20 —— 打开 P 帧（`CHECKPOINT_PREFIX_FRAMES`）：**已落地为 L32**

- **结果（2026-12-03）**：`CHECKPOINT_PREFIX_FRAMES = true`；首帧/每 15MB 写 full，turn 边界写 P 帧。恢复路径已迁移：`checkpoint::decode_frame` 带出 `contextFromEvents`，`AgentScopeExecutionHost::open` 用 `JournalProjection::read` + `restore()` 拼回 `message/*`；`reclaim_payloads` 保留最新 + 最近 full。
- **验证**：core 614 / harness 764 / durable 99 lib / adapter 全绿（含 `three_process_test`）/ acp lib 184。
- **原始依据**：真实抽样（§1.7）I 帧平均 279.8KB → P 帧 2.2KB（−99.2%）。
- **遗留**：`prune` 不作用于 thread journal（只删 session 的 `event:*`），所以 `message/*` 不会因 retention 被裁，P 帧依赖的事件始终在；真正会清空旧 state payload 的是 `reclaim_payloads`（已修）。

### 3.3 已量化并关闭（原 R9–R15，结论留档）

| 原编号 | 结论 | 实测 |
|---|---|---|
| R9 `flush:done` | **不是 flush 的成本**：`flush:committed → flush:done` 恒 **0.0KB**（exporter 为 `None`、`publish_snapshot_if_due` 是 no-op）。10.6MB/轮落在 flush **之后**：tick 收尾 + `driver.finish()` + durable turn ending 写盘；随轮增长（3 轮时每轮末尾 2.4–3.8MB，20 轮 10.6MB/轮），与 `djournal:facts` 同源（写事务重写整份 scope）⇒ **归入 B3（R8）**，无独立优化点 | 20 轮 216.9MB；3 轮逐窗口 260KB–3.8MB |
| R10 snapshot 发布 | **ACP 不发布 snapshot**：`BackendThreadJournal` 未覆写 `ThreadJournal::snapshot/publish_snapshot`，走默认 `Ok(None)`；`publish_snapshot_if_due` 即使 due 也不做事。副作用：`replay_views` 的 seed 永远为空 ⇒ **每次折叠都从 seq 0 开始**，这是 R1 的根因之一（L24 的缓存对此免疫：命中时只 fold 新增） | `journal/log.rs:152-182` 默认实现 |
| R11 `checkpoint_fields()` | **0.35KB/轮**（20 轮 7.0KB）⇒ 零成本 | 20 轮 `allocated_by_label` |
| R12 `Model::stream(Vec<Msg>)` | **147KB/轮**（`reasoning:provider` 2.9MB/20 轮），上限 ~0.25MB/轮 ⇒ 不做 | 同上 |
| R13 models.json catalog | **不存在 15MB catalog**：`~/.agentscope` 下只有 **2.9KB** 的 `models.json`；catalog 是代码内嵌的 `ModelDescriptor` 表，`catalog_providers()` 只做内存分组，无文件重解析 | 目录实测 + `setup.rs:77` |
| R14 eviction 整份 `to_vec` | **生产路径无 `to_vec`**：`tool_result_eviction.rs:447`、`context_middleware.rs:1027/1298/1403`、`conversation_compaction.rs:520+` 全在 `#[cfg(test)]` 之后（分别在 316 / 741 / 461 行起）；`builder.rs:328` 传的是 move 的 owned 列表。`context:collect/materials/evict` 合计 **0.01MB/轮** ⇒ 关闭 | 三个 `cfg(test)` 行号 + 20 轮标记 |
| R15 provider 流式合并 | **无逐 delta 序列化**：`responses/mod.rs:769/775` 的 `json!` 在 `into_final`（每响应一次），`relay.rs` 全在请求构建；逐 delta 唯一热点（core `MergedChunk::push`）已修 | 静态审计 |
| R18 task-local 标签 | **已由 L20 完成**（`diag::join_task` + `OWNER` + 任务切换关窗），无需再改 | `core/src/diag.rs` |

### 3.4 观测类（成本极低，仅为定位）

- R16：`step` 内细分 acting 阶段（工具执行前后各一 mark），确认 `checkpoint:capture` 里 acting 占比。
- R17：durable `commit` 内部细分（thread / turn / facts / checkpoint / turn-ending 各阶段），把 44.6MB/轮与 R9 的 10.6MB/轮 拆到单项。

---

## 4. 已否决 / 已证伪（不要重复踩）

| # | 结论 | 依据 |
|---|---|---|
| X1 | **ACP 每轮全量「重放」journal（O(n²) replay）不成立** | 20 轮实测：19/20 轮 `recorder=baseline`，仅首轮 `baseline=none:no-state` + `recorder=replay seq=0 elapsed_ms=0`（journal 为空）。免重放已生效；`jentries` 的真凶是 settle 的全量折叠（已由 L24 消除） |
| X2 | provider 侧不是成本点 | task-local 后 `reasoning:provider` ≈**0.15MB/轮**（此前 11MB/次是跨任务误记） |
| X3 | `checkpoint:fresh` 的 `message.clone()` 不分配 | 累计 **0.0KB**（L10 后 `Msg::clone` 已是 Arc 级） |
| X4 | capture 前段「整份 state 编码两趟 6–7MB」不成立 | `HashingSink` 只有 `len` + `DefaultHasher`，不缓存字节；`MessageFingerprint` 只有 `len`+`hash` |
| X5 | 「ACP 提交 33MB 在 core `atomic.rs`」不成立 | ACP 用 durable adapter 的 `BackendThreadJournal`；`commit:*` 标记在诊断中 0 次触发 |
| X6 | M2a-2（去 journal base64）不做 | base64 只在 `StoreJournalStorage`（mysql/redis/mongodb/oss/jdbc/pg/cos）；ACP 走 `WorkspaceJournalStorage`，直接写文件字节 |
| X7 | M2b（payload 暂存文件不驻留）不做 | `Commit.hash` 覆盖**水合后** events 的 JSON 文本，`serialize_str` 必须拿完整 `&str`；后端只收整块字节；暂存后 commit 侧反多一次「文件读 → String」拷贝 |
| X8 | B1（journal 不内联 `stateJson`）不做 | 真实抽样（§1.7）：单次 checkpoint payload 平均 279.8KB、最大 1.07MB ⇒ 单次 ≤1.07MB，且已由 R20（P 帧）从源头消掉；与 `compact::RECLAIMED_PAYLOAD` 折叠、checkpoint history 回收冲突 |
| X9 | P0-1 `RuntimeContext.memory` 克隆 | 来自本轮输入（`AgentInput`），量小；整份克隆只在结构化输出路径 `react_agent.rs:1346` |
| X10 | `conversation_compaction` 生产路径整份 `to_vec` | 生产部分无该调用，461 行起全是 `#[cfg(test)]` |
| X11 | P1-1（`Msg.content` Arc）预估 −35% 未达 | 实际 −2.3%；保留理由是降低 O(上下文) 线性成本，且是 R12 的前置 |
| X12 | B3 的替代方案：per-part 单文件 + manifest / redb / sled | 多文件不原子；新依赖 + 跨 host 语义不明 |
| X13 | L6、L11 未带来可测收益 | 保留仅为消除一次临时分配 / 覆盖 compaction 路径；别把它们当收益来源引用 |
| X14 | 「20 轮累计分配 ≈98MB/轮」是**漏计** | settle 区间无标记时其 ≈51MB/轮 落入无标签被丢弃；加 `acp:settle` 并做 A/B 后真实值 ≈**152MB/轮**（3043.8MB/20 轮）。今后引用「每轮分配」必须说明是否包含 settle |
| X15 | **R3（B2a：`entries: Vec<Box<RawValue>>` + `put_raw` + digest 分离）已实现并回退** | 20 轮实测 **1727.9 → 1748.7MB（+1MB/轮，两次测量一致）**：`apply_journal` 省 `Value` 树（`djournal:facts` −0.46MB/轮）被适配器 `to_string` + `RawValue::from_string` 的整份文本复制（`flush:batch` 11.7→42.1MB）吃光；`digest` 快路径收益 ≈0。`sbytes` 21,287,416 逐字节不变。结论：journal 的内存成本在「一次编码文本」本身，不在中间 `Value` 树；要再降只能动 wire 文本（R7）或批量异步化 |
| X16 | **文档索引对只读事务是负收益** | 全量启用（含只读）20 轮 **1391.6MB（69.6/轮）**、`djournal:read` **14.45/轮**（较 L27 的 12.92 反弹）；限定 `!read_only` 后 **1350.3MB（67.5/轮）**、`djournal:read` 回到 12.92。原因：只读事务通常只读 1–2 条，建索引要一次全扫 + 每个 key 一个 `String`，比 `pick_parts` 单次扫描（只物化命中值）更贵。同时 `document_keys` 必须先判 `read_only` 再决定是否建索引，否则「建了却不用」 |
| X17 | **SQLite 内容寻址 blob 层（大值外置 + `$blob` + 引用计数/GC）已实现并回退** | 20 轮总分配**变差约 +33MB**；回退后阶段表与回退前逐项一致（`djournal:facts` 820,524.6 vs 820,525.3KB，噪声内）。SQLite 的页缓存/行存储已经承担了大值读，外置只增加引用/GC 与一次间接寻址 |
| X18 | **增量 `scope_bytes` 字节列（`put` 手工维护）中性，已回退** | 实测 `djournal:facts` 820.8MB（基线 820.5）、DB 8.67MB（基线 8.66）；`scope_bytes=None` 探针 `djournal:facts` 329MB 但 DB 18.2MB ⇒ 480MB 的大头是**压实**，不是 `SUM` 扫描。保留 `SUM` + 改压实策略（L29）才是正解 |

---

## 5. 落地检查清单（每项改动都要满足）

1. `cargo test -p agentscope-core --lib`、`-p agentscope-harness --lib`、`-p agentscope-durable -p agentscope-durable-adapter-agentscope -p agentscope-extensions-acp` 全绿。
2. `cargo check --workspace` EXIT=0；`cargo fmt --all -- --check` 干净。
3. 持久化改动必须**字节兼容**：journal/checkpoint 往返测试 + `sbytes` 与旧实现逐字节对比。
4. 20 轮与 40 轮各跑一次，记录 `peak_live`、窗口表、`parses/picks/jreads/txns/writes/sbytes` 计数器。
5. **反向验证**：把关键改动短路，对应用例必须失败（证明用例真的覆盖）。
6. 临时探针必须还原：`rg 'DIAG "' crates/` 为空，且 `git diff` 不含调试打印。
7. 临时 A/B 短路（如 `if false && …`）必须还原，并在 tracker 里保留 A/B 数字与前后对照。
8. 工作树里的历史改动（L1–L25）提交前单独 review：L22 依赖的三条前提（§2 备注）需在 diff 里仍然成立；L25 的前提是「写事务绝不读缓存、只读事务拒写」。
9. 序列化/磁盘改动必须提交**字节等价对拍用例**（结构体 `to_string` vs 旧 `json!` 的 `Value::to_string()`）；`serde_json` 的 `preserve_order` 已显式固定在 workspace 依赖里 —— 缺了它，`cargo test -p <crate>` 单独构建时 `Value::Object` 退回 `BTreeMap`（字母序），journal payload 字节会随构建配置漂移，`sbytes` 基线随构建失效（2026-11-19 已实测）。
10. SQLite 后端是**单机预览/beta**：`shared_across_hosts=false`（WAL 不能放网络文件系统）；尚无 `PRAGMA user_version`/迁移、CI 的 `DURABLE_CONTRACT_STORE=sqlite` 任务、崩溃/多进程/备份恢复用例；`synchronous=NORMAL` 断电可能丢最后若干已提交事务，需文档化并提供 `FULL` 选项。
11. 真实会话抽样方法（2026-12-03）：`sqlite3 -readonly durable.db` → 按 `scope_key` 统计 `v LIKE '%"type":"message/%'` 找 >50 消息的会话 → 取每个 scope 最大的 `"type":"state/checkpoint"` 事件 → 解析 event/`payloadJson`/`stateJson` 三层后量 I/P 帧。临时探针与导出文件用完即删。

---

## 6. 变更记录（倒序：最新在上）

| 日期 | 内容 |
|---|---|
| 2026-12-03 | **catalog 索引化后首次 20 轮复测（§1.8）**：SQLite + P 帧 + `DIAG_TURNS=20`，20 轮全 `EndTurn`。`live` turn0 17.45→**1.07MB**、turn19 18.11→**1.73MB**，**20 轮累计增量 +0.66MB 与基线一致**；`peak_live` 25.36→26.10MB。`acp:settle` **9276.3KB**、`checkpoint:payload` **5336.7KB** 与基线逐字节一致（测量装置稳定）。`djournal:facts` 45.0→37.8MB、`djournal:read` 27.4→2.0MB（待 A/B 归因，与 clone 改动无关）。clone 级清理在该口径不可测（`reasoning:provider` 152 vs 147KB/轮，噪声内）。 |
| 2026-12-03 | **P 帧落地（L32 / R20）**：打开 `CHECKPOINT_PREFIX_FRAMES`；`checkpoint::decode_frame` + `execution_host::open` 走投影拼回 `message/*`；`reclaim_payloads` 保留最新 + 最近 full。真实会话 I 帧 279.8KB → P 帧 2.2KB（−99.2%）。新增 3 个用例（P 帧恢复、three_process 断言、payloads_to_keep 单测）。验证：core 614 / harness 764 / durable 99 lib / adapter 全绿 / acp lib 184 |
| 2026-12-03 | **真实会话抽样修正 checkpoint 结论（§1.7 / R20）**：`durable.db`（569MB）中消息数 >50 的 17 个会话、41 个样本，I 帧平均 **279.8KB**、P 帧 **2.2KB**、context 占 **99.23%**；非 context 字段 1.6–4.8KB（`permission_context` 851B 为固定项）；转义膨胀 1.006–1.170。据此修正 R7 收益（~6%，非 +2–3MB/轮）、X8 依据；新增 R20（P 帧已实现、开关 `recorder.rs:84` 关闭、阻塞项是 `execution_host.rs:87-96` 的恢复路径）。 |
| 2026-11-20 | **prune 保留幂等标记（L31）**：`compact::prune` 只删 `event:*`，不再删 `event-id:*`；被剪事件重放为 no-op，同 id 异内容仍 conflict；新增 `prune_tests::a_pruned_event_keeps_its_id_marker_so_a_replay_cannot_resurrect_it`。20 轮 ACP `jentries=357 < EVENT_RETENTION=1024`，未触发裁剪，基线不变；代价是每个已提交事件保留一个 digest 标记。验证：durable 78 lib + 20 targets / sqlite 5 / 契约 11 / acp lib 138 / fmt 干净 |
| 2026-11-20 | **Checkpoint 间隔（L30）**：`CHECKPOINT_INTERVAL_BYTES=15MB`；首次 capture 与每 15MB 写一次 full `state/checkpoint`，其余只写事件；`RecorderState.bytes_since_checkpoint` 计 payload 字节，写后清零；新增 `checkpoint:deferred`。20 轮 SQLite `djournal:facts` **473.9→82.8MB（−82.5%）**、DB **10.79→4.76MB**、`peak_live` 3.84→4.37、**7.05→2.69s**；FileStore **557.7→322.1MB（−42.2%）**、磁盘 **24.92→4.23MB（−83%）**、`peak_live` 10.37→6.58、9.99s。探针 skip-all 110.6MB/6.78MB，间隔版更优。验证：core 574 / harness 734 / durable 77 lib + 20 targets / sqlite 5 / 契约 11 / acp lib 138 / acp live 20 轮 / fmt 干净 |
| 2026-11-20 | **SQLite 后端（feature/sqlite）**：新增 `agentscope-durable-sqlite`（一行一条记录、WAL、`BEGIN IMMEDIATE` 写 / `DEFERRED` 读、revision CAS、前缀有界 `keys`、`json_each` 批量读、只读拒写、`prepare_cached`）；ACP 可选 feature `durable-sqlite`（默认关闭；启用即默认 SQLite，`AGENTSCOPE_DURABLE_STORE=file` 回退；`durable.db`）；20 轮 **1180.8MB / 58.97MB/轮 / peak 3.84MB / 7.05s / 磁盘 8.27MB** vs FileStore **1350.3MB / 67.51 / 10.85 / 14.18 / 23.77**（总分配 −12.6%、峰值 −65%、耗时 −50%、磁盘 −65%）。`shared_across_hosts=false`。验证：durable 77 lib / 20 targets、sqlite 5、契约 11、acp lib 138、acp live 20 轮 / fmt 干净 |
| 2026-11-20 | **压实策略（L29）**：`MIN_GAIN_DIVISOR` 10→2（当前体积翻倍才 trim）+ 12MB 绝对兜底；SQLite `djournal:facts` 820.5→473.9MB、DB 8.66→10.79MB；FileStore 625.6→557.7MB、磁盘 23.77→24.92MB；8MB 兜底 504.7MB/9.36MB，12MB 更优；修复 >8MB 但增长 <10% 的 scope 永不 trim。中性回退：SQLite blob 层（X17）、增量 `scope_bytes` 列（X18） |
| 2026-11-19 | **B3-phase2 落地（L28）**：文档字节索引 `DocumentIndex`（`&RawValue` 零拷贝得 `part → (start,end)`，范围校验 + `complete` 兜底），写事务内一次构建、多次 `get`/`keys` 切片，**只读事务不建索引**（1–2 条记录时建索负收益）。20 轮实测 **1394.0 → 1350.3MB（−2.19MB/轮，−3.1%）**，`djournal:facts` 33.4→**31.3/轮**，`djournal:read`/`acp:settle` 持平；全量索引（含只读）为 1391.6MB、`djournal:read` 反弹 14.45/轮（X16）。新增 2 用例（索引逐值对拍 + 一次事务多记录）。验证：durable 76 lib / 20 targets / adapter 14 / acp 21 / fmt 干净 |
| 2026-11-19 | **B3-phase1 落地（L27）**：`FileStore` 写路径改 append-only（文档 + `scopes/<digest>.log` 追加 `LogDelta`，读侧 `Overlay` 叠加，256KB 压实，首次提交建文档，tail 解析缓存）；`scope_bytes` = 文档 + tail。20 轮实测 **1671.5 → 1394.0MB（−13.9MB/轮，−16.6%）**，`djournal:facts` 44.8→**33.4/轮**、`djournal:read` 16.8→**12.9/轮**、`peak_live` 11.21→**10.71MB**。关键发现：只做 append 时为 1949.2MB（97.5/轮，**净变差**，`djournal:read` 反弹到 25.5/轮）——tail 解析必须缓存；加缓存后写事务也少解析 tail（`djournal:facts` 再降 7.5/轮）。磁盘格式未变（`sbytes` 不再是单轮 1.06MB 的整份重写，改为 delta + 周期压实）。验证：durable 74 lib + 20 targets / adapter 14 targets / acp 21 targets / fmt 干净 |
| 2026-11-19 | **序列化字节一致性加固**：新增 `recorder.rs::the_structured_payloads_serialize_exactly_as_the_json_macro_did`，对 `context/replaced`、`message/<role>`、`tool/requested`、`input/applied`、`state/changed` 五个结构化 payload 与旧 `json!` 的 `Value::to_string()` 逐字节对拍（反向验证：调换 `ToolRequested` 字段声明顺序 → 用例立即失败）。同时发现并修复**构建态字节漂移**：`cargo test -p agentscope-core` 的依赖图未启用 `preserve_order`，`Value::Object` 退回 `BTreeMap`（字母序），而全量构建经 `rag`/`bson` 联启用了它（插入序）——同一份代码会因构建配置写出不同 journal 字节；已在 workspace `serde_json` 显式加 `preserve_order`（与已测 ACP 基线一致，`sbytes` 21,287,416 不变）。验证：core 574 passed / 3 ignored、harness 734、durable+adapter 20 targets 174、acp 21 targets 181 + 4 ignored、`cargo fmt` 干净 |
| 2026-11-19 | **R4 落地（L26）**：幂等读回从提交前移到提交被拒后（`BackendThreadJournal::replay_head`，固有方法）；正常路径直接提交，只在 `state.journal_position` 不一致或 commit 报错时读回比对（同 id 同内容 → 返回 head，同 id 不同内容 → 报错）。20 轮实测 **1727.9 → 1671.5MB（−2.82MB/轮，−3.3%）**，`djournal:encode` 9.3MB/轮 → **0**、`jreads` 15→**3**；`djournal:facts`、`sbytes` 21,287,416、`peak_live` 11.21MB 均不变。反向验证：短路 `replay_head` → `a_stale_journal_position_is_rejected`（`idempotent replay` 断言）与 `tool_facts_test` replay 用例失败。验证：adapter 66 / acp 181 / harness 734 / `cargo check --workspace` EXIT=0 / fmt 干净 |
| 2026-11-19 | **R3 实测后回退（X15）**：`JournalAppend.entries: Vec<Box<RawValue>>` + `Txn::put_raw` + `Staged` + `digest_head`/`hash_texts` 全链路实现并通过测试（adapter 66 / durable 108、`sbytes` 不变），但 20 轮实测 **1727.9 → 1748.7MB（+1MB/轮）**：省掉的 `Value` 树被 `to_string`+`from_string` 的整份文本复制抵消。全部反向编辑已回退，回退后 `totalMB=1727.9` 与 R2 逐项一致。R5/R6 同时量化关闭：R5 归 R8、R6 只是 `fs::metadata` |
| 2026-11-19 | **R2 落地（L25）**：`RecordStore::read_transaction`（默认 = `transaction`）+ `store::txn_read` + `run_once` 抽出；`FileStore` 加 `documents` 缓存（`stamp(len,mtime,created)` → `Arc<Vec<u8>>`，读前读后双 stamp 夹读才缓存，`DOCUMENT_SCOPES=4`），只读事务的 `put`/`schedule` 报错，**写事务 `read_only=false` 永不查缓存**；`StagedTxn.bytes` 改 `Arc<Vec<u8>>` 共享；`query.rs` 8 个只读入口切 `with_session_read`（`prune_events` 保留写）。20 轮实测 **2160.9 → 1727.9MB（−21.7MB/轮，−20%）**，`djournal:read` 544.5→207.9MB，`txns` 76→16–17/轮；`peak_live` 9.90→11.21MB（缓存常驻）。反向验证：禁用 `cached_document` → “read the file once” 断言失败。验证：durable 108 / adapter 全绿（含 `three_process_test`）/ acp 181 / harness 734 / fmt 干净 |
| 2026-11-19 | **R1 落地（L24）**：`settle_finished_turn_uncertainties_cached` 用 `SessionRuntime.projection`（`Mutex<Option<JournalProjection>>`）+ `catch_up` 只 fold 新增事件；无悬挂直接返回，有悬挂才 reconcile 并清缓存；`settle_uncertain_with_cache` 拆出便于单测（无悬挂保留缓存 / 追加 dispatch 仍被 settle / reconcile 后缓存失效）。20 轮实测 **3043.8 → 2160.9MB（−44.1MB/轮，−29%）**，`acp:settle` 505.8 → 142.8MB、`acp:reconcile` 527.9 → 0；`peak_live` 8.96 → 9.90MB（缓存常驻）。验证：acp 22 targets / 181 passed / 4 ignored / fmt 干净 |
| 2026-11-19 | **R9–R15 探测（L23 标记 + A/B）**：`acp:settle` + `acp:reconcile` 合计 **≈51.1MB/轮**（短路 A/B：3043.8 → 2021.9MB/20 轮）；`flush:done` 10.6MB/轮 落在 flush **之后**（tick 收尾 + turn ending 写事务，随轮线性增长 ⇒ B3）；ACP **无 snapshot 实现**（trait 默认 `Ok(None)`，也是每次从 seq 0 折叠的根因）；`checkpoint:fields` 0.35KB/轮、`reasoning:provider` 147KB/轮、`context:*` 0.01MB/轮、models.json 仅 2.9KB、provider 无逐 delta 序列化 ⇒ R10–R15 全部关闭。验证：harness lib 734 / acp 181 passed / fmt 干净 |
| 2026-11-19 | **免重放调查（只读，已还原探针）**：实测 19/20 轮 `recorder=baseline`、仅首轮空 journal replay ⇒ 证伪 X1；定位 `jentries=757/轮` 来自 R1 的 `TurnViews::read` 全量折叠 + 约 12–15 次 `limit=1/2/4` 的小读（各付一次 1.36MB `fs::read`）。本文档重写：新增 R1–R18、X1–X13，补齐 L15–L22 |
| 2026-11-19 | **B 方案评估（只读）**：纠正「turn 文档携带整份 checkpoint」（`TurnData` 无该字段，checkpoint 在 `thread-data:<hash>:checkpoint`）与「44.6MB/轮由 checkpoint 引起」。磁盘实测：scope 1.36MB、blobs 192/23.4MB、16 次全量重写/轮。重划分为 B1（不做）/ B2a（R3）/ B2b（R7）/ B3（R8） |
| 2026-11-19 | 落地 L22（方案 A）：本地推导 `Head` 取代提交后二次 `head()`，`djournal:stored` 12.7MB/轮 → 0（20 轮累计 2007.6MB ≈98MB/轮）；新增 `the_head_a_commit_returns_is_the_one_a_reader_sees`；41 targets / 351 passed / 4 ignored，fmt 干净 |
| 2026-11-19 | 落地 L21：`flush`/`atomic::commit`/适配器 `commit` 加密标记 ⇒ 找到成本中心（durable commit 路径 ≈95%，`djournal:facts` 44.6MB/轮）；同时确认 core `atomic::commit` 在 ACP 不触发（X5） |
| 2026-11-19 | 落地 L20：label 改 task-local、补 6 个思考阶段标记；`reasoning:provider` 从 123MB 降到 2.9MB 累计（X2） |
| 2026-11-19 | L18/L19 A/B 实测：probe `checkpoint` 10.2→8.2MB/轮、`finish` 6.5→2.2MB/轮；`peak_live` 与 live 零变化；ACP `sbytes` 42,867,384 逐字节相同 |
| 2026-11-19 | 落地 L19（`Arc<String>`）、L18（`hash_events`）、M2b 复核结论（X7）；`docs` 记录「M2b 不做暂存」 |
| 2026-11-19 | 落地 L17（M2a 第一步：`externalize` 流式 + `store_blob_streamed`）；`sbytes` 字节不变，`peak_live` 仍 16.36 |
| 2026-11-19 | 落地 L15（线程局部探针）：capture 内部几乎不分配；`checkpoint:payload` 2.88MB/轮；`appended`=0 |
| 2026-11-19 | 落地 L13（M4 流式写盘）+ L14（M1 `Arc<str>`）：`appended` 15.95→15.34MB、`commit` 25.0→24.41MB，峰值不变 |
| 2026-11-19 | 落地 L12：哈希遍历顺带算转义长度、`checkpoint_payload` 精确预分配；**再次纠正归因**（X4） |
| 2026-11-19 | 落地 L10（P1-1 `Msg.content` Arc）+ L9（四 context Arc）+ L8（context move）：`peak_live` 16.74→**16.35MB**、`request_built` 14.59→13.65MB |
| 2026-11-19 | 建立本文档：L1–L7、40 轮基准（19.68 → 16.74MB）与阶段归因；核实 P0-1 依据有误（X9） |
