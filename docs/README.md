# 文档索引

本目录只按「文档性质」分层，不按模块分层。

## 目录结构

| 路径 | 说明 |
| --- | --- |
| `docs/migrations/` | **Java → Rust 语言迁移**项目级文档：方案、总进度、durable 迁移计划与审查、Java 缺陷清单与比对 |
| `docs/migrations/extensions/` | 迁移**模块级**文档：各模块 `*__GAP_TRACKER.md`（单一事实来源）、`EXTENSIONS_*` 汇总、`_TEMPLATE*` |
| `docs/migrations/extensions/history/` | 迁移执行历史归档（`*__MIGRATION_HISTORY.md`，只读，tracker 只留链接） |
| `docs/rust/<功能或模块>/` | **Rust 侧专有**需求 / 设计 / 跟踪文档，按功能或模块分目录（如 `docs/rust/durable/`、`docs/rust/acp-v2/`） |
| `docs/rust/formal-verification/` | **Rust 侧专有**：隐式状态机清单与 TLA+ 形式化模型（TLC 穷举配置、反例结论） |
| `docs/schema/` | durable 记录格式的 JSON Schema 与样例（含 `verify.ps1`） |
| `docs/ENVIRONMENT.md` | 全部环境变量参考 |

## 归属规则

- 与 **Java 实现对齐/对照**的内容（缺口清单、迁移方案、迁移审查、Java 缺陷比对）→ `docs/migrations/`。
- 只对 **Rust 实现**才有意义的内容（性能与内存台账、体积优化、协议扩展、crate 拆分、发布迁移须知）→ `docs/rust/<功能或模块>/`。
- 文件名保持既有约定：`*_PLAN.md`（方案）、`*_DESIGN.md`（设计）、`*_GAP_TRACKER.md`（缺口跟踪）、`*_TRACKER.md`（专项跟踪）、`*_MIGRATION_HISTORY.md`（历史归档）。
