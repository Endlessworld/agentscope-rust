# 模型目录索引化：解析与建索引前移到下载之后，读侧按需取用

> 目标：把 `catalog.v1.json`（8.27 MB / 10,277 条）的「解析 + 建索引」从**每次 `session/new` 之前**移到**文件下载/刷新之后立即执行**，并让读路径只接触一份约 0.5 MB 的索引。

## 0. 一页结论

| | 现在 | 方案 |
|---|---|---|
| 解析时机 | 每次 `session/new` 前（`ensure_loaded` → `read_snapshot`），且 release 后下一个 session/new 再付一次 | 下载/刷新结束时（`refresh::refresh` → `write_snapshot`），**每次下载只付一次** |
| session/new 常驻 | **+17.27 MB**（实测 `[new] live=+17650KB`） | **0.59 MB**（实测：8.12 MB 索引文件里除 BLOBS 外全部常驻）
| session/new 峰值台阶 | +17 MB 瞬态 + 一次 8 MB JSON 解析 | 无台阶
| resolve 结果 | — | 逐条一致（golden 对比测试兜底）

先澄清一个歧义（两种读法，本方案取 B）：

- **A「只把解析提前」**：refresh 完成后保留整表不释放。峰值不变、常驻 +17 MB，只是把账单从 session/new 挪到启动。**不达成内存目标。**
- **B「解析 + 建索引都在下载时做，结果落盘」**：读侧不再碰那 8 MB 的 JSON。常驻 ~0.5 MB，session/new 既不解析也不再被 release 打断。**← 本方案**

B 已经包含 A 的收益（索引本身常驻在内存里），所以不需要单独做 A。

## 1. 现状事实（已实测，不再重复验证）

- 文件：`~/.agentscope/model-catalog/catalog.v1.json`，8,267,018 B，10,277 条，平均 804 B/条。
- `read_snapshot()`（JSON 解析 + `rebuild_indices`）→ 常驻 **+17.27 MB**；先 `drop(bytes)` 只省了峰值 ~1 MB（已落地）。
- 付费方：`session/new` → `ModelConfig::load_or_create_with_env` → `catalog.ensure_loaded()` → `read_snapshot()`；`--setup`、`providers_admin`，以及建模型时的 `wrap::descriptor_for` 同理。
- 释放方：`release_catalog_if_unused`（`session/new` 之后、每次 refresh 事件之后）把整表丢掉 → **下一个 session/new 重新解析**。这是「每次 session/new 都要付一次」的直接原因。
- 列表只用到「provider / id / kind / status」四个小字段（`setup::catalog_providers`）；`session/new` 的 `models` 列表来自 `models.json`（几十条），逐条 `resolve_choice` 需要完整 descriptor，但条数很少。

## 2. 设计

### 2.1 写侧：下载后立即建索引

`refresh::refresh()` 末尾已经持有**完整且已建索引**的 `CatalogSnapshot`（merge + `rebuild_indices` 都在内存里完成），现在只 `storage.write_snapshot(&snapshot)` 写 8 MB JSON。改造点：

1. `write_snapshot` 额外产出旁路索引 `catalog.v1.idx`（**自包含**：摘要表 + 键表 + 每条 descriptor 的 JSON 字节）。
2. 顺序：先 JSON（tmp→rename），再 idx（tmp→rename）；idx 头部记录 `json_sha256`、`entry_count`、`generation`、`schema_version`。
3. 成本：一次下载多 ~30–60 ms 后台 CPU + 约 8.6 MB 磁盘（idx 里存一份 descriptor 字节副本）。后台线程，不阻塞前台。
4. `304` 分支不重写文件（现状语义保留）。

> 为什么不复刻「只把解析结果留在内存」：那只是把 17 MB 从 session/new 挪到启动，常驻不变。要降常驻，索引必须落盘、按需读。

### 2.2 读侧：索引 + 按需解析 + LRU

`CatalogStorage::open_index()` → `CatalogIndex`：

- 读入键表 + 摘要表 + provider 表（**合计约 0.45 MB**，一次性 `fs::read`）；descriptor 字节留在 idx 文件里。
- 命中：`seek_read(off, len)`（Windows `FileExt::seek_read` / unix `read_at`，一个 ~15 行的 cfg 小助手）→ `serde_json::from_slice::<ModelDescriptor>` → 进 LRU（256 条，上限约 0.3 MB）；重复命中零解析。
- 不引入 `memmap2`，不新增第三方依赖；不依赖 Windows 映射语义。
- 候选过滤不解析：`provider / kind / status / input modalities` 都在摘要表里，`bare_candidates` 先只做「几个候选」判断，最后只物化被选中的那一条。

### 2.3 类型层：`CatalogSnapshot` 增加惰性模式

```rust
pub struct CatalogSnapshot {
    // ... 原有字段不动
    pub entries: HashMap<String, Arc<ModelDescriptor>>, // 饿汉模式仍然填满
    #[serde(skip)] pub index: Option<Arc<CatalogIndex>>, // 惰性模式
}
```

- `entries` 允许为空，语义由「是否 loaded」改为「是否有表可用」：`loaded()` = `!entries.is_empty() || index.is_some()`。
- `resolve.rs` 里 6 处字段直读改为访问器：`get(key)` / `bare_candidates(id)` / `canonical_candidates(id)` / `provider_models(p)` / `has_provider(p)`；`prefix_candidates` 改走 id 有序表区间扫描（前缀 = 区间，`normalized.starts_with(id)` = 有限次前缀查找）。
- `modalities_by_model_id` 直接读摘要表里的模态位，**不需要解析任何 descriptor**。
- `release_snapshot()` 语义调整：只丢 `entries` + 物化 descriptor + LRU，**保留索引表（~0.5 MB）**。release 之后 `get`/`resolve` 仍然可用，不需要重解析 8 MB —— 这是收益的核心。

### 2.4 列表路径

`setup::catalog_providers(&snapshot)` 改为 `snapshot.iter_summaries()`（provider 名 + id + kind + status），不再 `entries.values()`。`config::model_select_option` 只对**配置里的几十个模型**走完整 resolve（LRU 命中为主）。

### 2.5 回退与兼容

- idx 缺失 / 魔数错 / fmt 版本不符 / `json_sha256` 不符 / 长度截断 → 走现有 `read_snapshot()`（JSON 解析），成功后**重写一次** `write_snapshot`（顺带产出 idx），保证升级后只付一次老代价。
- `schema_version`（JSON 侧）与 idx 的 `fmt_version` 独立演进。
- `catalog.v1.json` 保留（老二进制可读、可调试），仍是 release 后的兜底。

## 3. 文件格式（`catalog.v1.idx`，fmt v1，全部小端）

```
[0..8)    magic "ASCX" | fmt_version:u16 = 1 | flags:u16
[8..16)   entry_count:u32 | schema_version:u32
[16..24)  generation:u64
[24..32)  json_len:u64
[32..64)  json_sha256:[u8;32]
[64..)    段目录: 7 × (kind:u32, offset:u64, len:u64)
段: META | KEYS | BARE | CANON | PROVIDERS | SUMMARIES | STRINGS | RECORDS
```

| 段 | 内容 | 大小（N=10,277） |
|---|---|---|
| META | `entries: {}` 的完整快照 JSON（sources / provider_api / provider_env / fetched_at / generation） | ~10–20 KB |
| KEYS | `(key_off:u32, key_len:u16, rec:u32)`，按 key 字节升序 | 123 KB |
| BARE | `(id_off:u32, id_len:u16, rec:u32)`，按 lowercase(id) 升序 | 123 KB |
| CANON | 同上，按 lowercase(canonical) 升序 | ~50 KB |
| PROVIDERS | `(name_off:u32, name_len:u16, rec_start:u32, rec_count:u32)`，按 name 升序 | ~5 KB |
| SUMMARIES | 定长 8 B：`provider_idx:u16, kind:u8, status:u8, in_mod:u8, out_mod:u8, flags:u8, pad:u8`（按 rec 序） | 82 KB |
| STRINGS | key / lowercase(id) / lowercase(canonical) / provider 名的 UTF-8 去重池 | ~400 KB（读入） |
| RECORDS | `(off:u32, len:u32)` × N + 每条 descriptor 的 JSON 字节 | 82 KB + 8.0 MB |

常驻合计：META + KEYS + BARE + CANON + PROVIDERS + SUMMARIES + RECORDS 目录 ≈ **0.45 MB**（STRINGS 可只保留 provider 名 ~5 KB，其余按需读）。RECORDS 的 8.0 MB 只在命中时才 `seek_read` 一小段。

> 实测（真实 `catalog.v1.json`，10,277 条）：索引文件 **8,510,826 B（8.12 MB）**，其中常驻（除 BLOBS 外全部）**618,851 B（0.59 MB）**。比估算多出的是 STRINGS（id / lowercase id / canonical 全量驻留，否则每次二分都要读盘）。

可省：`key = "{provider}/{id}"`、`id = key[provider.len()+1..]` 恒成立，因此 SUMMARIES 不必重复存 id。

## 4. 影响面

| 文件 | 改动 | 估算 |
|---|---|---|
| `catalog/index.rs`（新） | 格式、构建、读取、LRU、单元测试 | ~450 行 |
| `catalog/store.rs` | `write_snapshot` 产出 idx；`open_index()`；`read_snapshot` 兜底链 | ~150 |
| `catalog/types.rs` | `index` 字段 + 访问器 + `loaded()` + `prefix` 区间 | ~100 |
| `catalog/resolve.rs` | 6 处字段直读 → 访问器 | ~50 |
| `catalog/mod.rs` | `ensure_loaded` / `is_loaded` / `release_snapshot` / `input_modalities_by_model_id` | ~80 |
| `extensions-acp/src/setup.rs`、`config.rs` | 列表改摘要表 | ~60 |
| 测试 | 往返、损坏回退、golden resolve 对比、内存实测 | ~250 |

合计约 1,100 行，7 个文件，无第三方依赖。

## 5. 验证（先测收益，再改代码）

1. ~~**落地前的一次性实测**~~（已做，`catalog/index.rs` 的 `real_file_lookups_match_the_in_memory_snapshot`）：真实文件构建索引 + 抽样 514 个 id，`get` / `bare_candidates` / `modalities_by_model_id` / 全量 listing 与内存快照**逐条一致**；常驻 0.59 MB。
   - 该对比当场抓到一个真实的排序差异：内存版 `by_bare` 桶内按 **catalog key 字符串**排序，而按 `(provider, id)` 排会把 `alibaba-token-plan` 排在 `alibaba-token-plan-cn` 之前（`/` vs `-`）。索引现在同样按 `(lowercased id, key)` 排。
2. 单测：写-读往返（10,277 条）；idx 截断/魔数错/sha 不符 → 回退成功；`release_snapshot` 之后 `get`/`resolve` 仍可用。
3. 内存：`acp_live_memory_test`（`DIAG_TURNS=20`）看 `session/new` 前后 `live`/`commit` 增量，目标 <2 MB（当前 17.3 MB），且第二个 session/new 无台阶。
4. 时延：`session/new` 耗时（当前 8 MB JSON 解析预估 80–200 ms，需实测），目标 <20 ms。

## 6. 风险与退路

- **每次命中一次文件读 + JSON 解析**（~5–20 µs，Windows 上是系统调用）。`resolve_cache`（1024）+ LRU（256）覆盖重复；首次 session/new 对几十个配置模型各读一次可接受。若热路径变慢，退路 = 把 RECORDS 段 mmap（`memmap2`），改为零系统调用。
- **双模式**（饿汉 `entries` / 惰性 `index`）会让 `CatalogSnapshot` 的调用约定变复杂；已枚举全部消费者（core 内 4 处 + ACP 2 处），没有外部 crate 直接用字段。
- **磁盘多 8.6 MB**（idx 自带 descriptor 副本）。若要省磁盘，可改为「idx 只存偏移，RECORDS 指向 JSON 文件」——但需要自定义 JSON 流式写入以拿到偏移，复杂度换 8 MB 磁盘，不划算。
- **release 语义变化**：release 之后进程仍常驻 ~0.5 MB 索引。这是刻意的（否则 release 就退回「下次重解析」）。
- **写-读一致性**：json_sha256 + entry_count 双校验；先 json 后 idx，任何中断都只会导致 idx 失效 → 回退并重建，不会读到半新半旧。

## 7. 实施顺序

1. ~~`catalog/index.rs` 格式 + 构建 + 读取 + 往返单测（不接线）~~（已完成：`build` / `open` / `get` / `get_key` / `bare_candidates` / `canonical_recs` / `modalities_by_model_id` / `entries` + LRU；3 个单测 + 1 个真实文件 golden 实测；core lib 618 passed）。
2. ~~`write_snapshot` 产出 idx；`open_index()` 接线~~（已完成：`CatalogStorage::{index_path, open_index}`，`write_snapshot` 先 json 后 idx；`CatalogConfig::index` + `AGENTSCOPE_MODEL_CATALOG_INDEX`）。
3. ~~一次性实测~~（已完成，真实 `~/.agentscope/model-catalog`）：`ensure_loaded()` **+778 KB**、`materialized=false`（改前 +17.27 MB）；listing 309 providers / 8,052 models 后 +1,185 KB；resolve 56 个 model 后 +1,284 KB 且仍未物化整表。
4. ~~切换默认开启~~（已完成：`index` 默认 `true`；`release_snapshot` 改为换回同 generation 的惰性视图；无索引的老安装首次付一次解析并写回索引，有回归测试）。
5. 切换后删除冗余路径（`release_snapshot` 的整表丢弃分支只保留「丢物化」），并更新 `docs/rust/acp-memory/ACP_MEMORY.md` 里「15.6 MB 常驻」的旧结论。
