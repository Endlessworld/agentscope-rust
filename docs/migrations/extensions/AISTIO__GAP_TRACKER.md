# AISTIO 模块 tracker（历史重定向，模块已下线）

> **本文件仅为保持历史链接可用而保留，不承载现行状态。**

- **2026-10-22**：按 `EXTENSIONS_GAP_TRACKER.md` §4.5 裁定 3，crate 从 `agentscope-extensions-aistio` 整体改名为 **`agentscope-extensions-controlplane`**（对齐 Java commit `a2cbea5c3`）；类型前缀 `Aistio*` → `ControlPlane*`，环境变量 `AISTIO_*` → `CONTROL_PLANE_*`。
- **2026-11-14：`agentscope-extensions-controlplane` 已整体删除**（Rust commit `ea4b1cc`，对齐 Java `a4306d63d`），0.2.0 以 **D6** 决策确认从 workspace 移除。
- **2026-12-04 复核**：`Get-ChildItem crates -Directory` 无 control/aist 目录；`rg -n 'ControlPlane' crates --glob '*.rs'` 零命中；Java 侧 `D:\IdeaProjects\agentscope-java\agentscope-extensions\` 递归查找 `*aistio*` / `*controlplane*` 亦零命中。⇒ 模块两侧均已下线。

现行/归档位置：
- 删除前状态与证据（只读）：[`CONTROLPLANE__GAP_TRACKER.md`](./CONTROLPLANE__GAP_TRACKER.md)
- 执行记录：[`history/CONTROLPLANE__MIGRATION_HISTORY.md`](./history/CONTROLPLANE__MIGRATION_HISTORY.md)
- 汇总行：[`EXTENSIONS_GAP_TRACKER.md`](./EXTENSIONS_GAP_TRACKER.md) §1 #14 / #22（状态 `已删除`，0.2.0 D6）

---

> 以下为**删除前**的历史结论，仅作追溯：

> **2026-10-31 二轮收口（本模块）**：AISTIO 遗留的两类残留已在 CONTROLPLANE crate 内闭环——① `GrpcTransport`：wire 层维持「设计决定（不迁移）」（Java proto 契约存在：`agentscope-service/service-controlplane/internal/asdp/asdp.proto`，但需 protoc + tonic/prost + 构建期拷贝，且 bidi 流无法走 unary JSON 通道），**语义层已落地** `src/transport/asdp.rs`（handshake/退避/心跳/ack 门控 outbox/下行分发 + `AsdpLink` seam）；② `SessionCompactor` / `SessionHistorySource` / `AgentRuntimeSource` 已提供宿主默认实现（`src/adapter/host_impls.rs`），`AgentTaskStarter` 早已由 `HarnessAgentTaskStarter` 实现。详情见 [`history/CONTROLPLANE__MIGRATION_HISTORY.md`](./history/CONTROLPLANE__MIGRATION_HISTORY.md) 的 §10；现行状态见 [`CONTROLPLANE__GAP_TRACKER.md`](./CONTROLPLANE__GAP_TRACKER.md)。
