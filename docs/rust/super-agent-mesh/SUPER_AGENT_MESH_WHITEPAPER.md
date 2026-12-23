# 超级智能体网格白皮书

**Super Agent Mesh — 可自我复制的去中心化智能体运行时**

| 项 | 内容 |
|---|---|
| 文档 ID | `SUPER_AGENT_MESH_WHITEPAPER` |
| 版本 | v1.0（草案定稿） |
| 状态 | 设计基线（Design Baseline）；实现以本文为准 |
| 日期 | 2026-12-23 |
| 适用范围 | `agentscope-rust` 仓库（`agentscope-durable*`、`agentscope-extensions-acp`、新增 `agentscope-mesh` / `agentscope-fleet` / `agentscope-acp-front` / `agentscope-supervisor`）与外部客户端 `acp-agent-ui` |
| 关联文档 | `docs/rust/durable/DURABLE_INFORMATION_MODEL_TRACKER.md`、`docs/rust/durable-adapter-acp/ACP_ADAPTER_DESIGN.md`、`docs/rust/acp-v2/ACP_V2.md`、`docs/rust/acp-turn-driver/ACP_TURN_DRIVER_DESIGN.md`、`docs/rust/formal-verification/README.md`、`docs/migrations/JAVA_BUG_PARITY.md`、`docs/migrations/extensions/CONTROLPLANE__GAP_TRACKER.md`、`docs/rust/super-agent-mesh/SUPER_AGENT_MESH_ROADMAP.md`（实施跟踪，后续建立） |
| 读者 | 实现者（含智能体自身）、审核者、运维者、安全评审者 |

> **本文的定位**：这不是一份愿景散文，而是一份**规范性的工程基线**。文中「必须 / 必须不 / 应当 / 可以」分别对应 MUST / MUST NOT / SHOULD / MAY（RFC 2119 语义）。任何实现若与本文的**不变量**（§1.5、§4.6）冲突，一律以本文为准；实现若因现实约束需要偏离，必须在 §17「开放问题与决策记录」中留下 ADR 条目。
>
> **给未来实现者的第一句话**：先把 §1.5 的五条不变量和 §4.6 的不变量清单读完，再读任何一章。所有机制都是为守住这些不变量而存在的。

---

## 目录

- [0. 文档信息与规范性语言](#0-文档信息与规范性语言)
- [1. 愿景、目标与非目标](#1-愿景目标与非目标)
- [2. 威胁模型与信任边界](#2-威胁模型与信任边界)
- [3. 总体架构](#3-总体架构)
- [4. 数据模型与不变量](#4-数据模型与不变量)
- [5. 线程与智能体语义](#5-线程与智能体语义)
- [6. 副本、复制与热备](#6-副本复制与热备)
- [7. 所有权：租约、epoch、仲裁与 fencing](#7-所有权租约epoch仲裁与-fencing)
- [8. 节点网格（Mesh）](#8-节点网格mesh)
- [9. 舰队与自我复制（Fleet）](#9-舰队与自我复制fleet)
- [10. 控制面、用户主权与接入](#10-控制面用户主权与接入)
- [11. 安全与隐私](#11-安全与隐私)
- [12. 失败模型与恢复矩阵](#12-失败模型与恢复矩阵)
- [13. 可观测性、运维与治理](#13-可观测性运维与治理)
- [14. 性能与资源预算](#14-性能与资源预算)
- [15. 与 agentscope-rust 的映射与接口草案](#15-与-agentscope-rust-的映射与接口草案)
- [16. 路线图与验收矩阵](#16-路线图与验收矩阵)
- [17. 开放问题与决策记录](#17-开放问题与决策记录)
- [附录 A：配置默认值建议](#附录-a配置默认值建议)
- [附录 B：新增事件与记录字段草案](#附录-b新增事件与记录字段草案)
- [附录 C：参考资料](#附录-c参考资料)

---

## 0. 文档信息与规范性语言

### 0.1 为什么需要这份文档

当前仓库已经具备：单节点、单写者、可冷启动恢复的 durable 语义核（`agentscope-durable`），把 ACP agent 作为可持久化执行器的适配层（`agentscope-durable-adapter-acp`），以及轻量的 HTTP/SSE 会话面（`agentscope-durable-http`）与常驻执行循环（`agentscope-durable-worker`）。

但「超级智能体」要求的是另一种尺度的运行形态：

- 它同时运行在云端、边缘网络设备、世界各地机房与用户设备之上；
- 它能自行发现新节点并把自己**复制**过去，将生存能力延伸到更多设备；
- 它为**每一个推理循环**维持至少 **10 个热备节点**（数量可随资源调节）；某些节点掉线后，**自动扩充新的热备**；
- 它可启动**无限的子代理**并行完成任务；每个子代理与主代理一样，具备去中心化多节点恢复能力；
- 用户是它**唯一的控制者**，可以从任何网络位置接入；
- 最终目标：**设备范围内无所不在，永不下线，无限扩展**。

这份文档把上述表述翻译成可验证的工程契约。

### 0.2 规范性语言

| 词 | 含义 |
|---|---|
| MUST / 必须 | 不可偏离的规范要求 |
| MUST NOT / 必须不 | 绝对禁止 |
| SHOULD / 应当 | 除非有记录的充分理由，否则必须遵守 |
| SHOULD NOT / 应当不 | 除非有记录的充分理由，否则不得 |
| MAY / 可以 | 可选实现 |
| 不变量（Invariant） | 任何可达状态都必须满足的全局性质；违反即缺陷（P0） |

### 0.3 命名约定

- 本文将现有 crate 写作 `agentscope-durable`、`agentscope-durable-http` 等；**新增**组件写作 `agentscope-mesh`、`agentscope-fleet`、`agentscope-acp-front`、`agentscope-supervisor`（名称可在 §15 的实现阶段最终确定，但职责边界以本文为准）。
- 「节点」「设备」「主机」在本文中几乎同义；精确含义是「运行一个 Node 实例的故障域」。
- 线上、线下的概念区分见 §3.2。

### 0.4 文档变更规则

- 修改不变量（§1.5、§4.6）需要单独评审并递增主版本号。
- 实现细节的变更不得削弱不变量；若实现无法满足某条不变量，应在 §17 新增一条 ADR 并标注「已知偏离」。
- 本文是单一事实来源；代码注释、tracker 与本文冲突时以本文为准并修正后者。

---

## 1. 愿景、目标与非目标

### 1.1 一句话定义

> **超级智能体网格（Super Agent Mesh）**：一个**逻辑上唯一**的智能体存在，其全部状态（主 agent 与无限子 agent 的推理历史、工具结果、待决交互与预算）以**可复制、可校验、可回放的事件链**存在；它在一支**可弹性增删、可自我复制**的节点网格上被持续执行；每个活跃推理循环由**至少 K 个（默认 10）跨故障域热备**守护；写权由**租约 + 单调 epoch**的多数派仲裁唯一授予；用户持有**唯一主权密钥**，可从任意网络位置经由不变的 ACP 协议接入并控制它。

### 1.2 运行场景

| 场景 | 描述 | 验收信号 |
|---|---|---|
| S1 单机 | 用户设备本地运行一个 Node，ACP 前端直连 | 与今天 `durable-adapter-acp` 行为等价 |
| S2 设备间热备 | 主 agent 在设备 A 的推理循环有 ≥10 个跨故障域热备；设备 A 掉电 | 热备在租约 TTL + 恢复时间内接管，`acp-agent-ui` 无丢事件 |
| S3 自主迁移 | 设备 A 电量低 / 负载高 / 用户点「迁移」 | 在安全点优雅 handoff，客户端无感 |
| S4 子代理爆炸式并行 | 主 agent 一次派生 1000 个子任务 | 每个子任务有自己副本组；主 agent 进入等待不占资源；失败子任务自动接管 |
| S5 自我复制 | 用户签发 FleetGrant 后，网格在云 / 边缘发现并领养新节点 | 新节点自动入网、灌状态、成为副本或热备 |
| S6 任意位置接入 | 用户在任何网络位置用 `acp-agent-ui` 接入 | 经任意可达入口节点/中继到达主 agent 的 owner；可切换控制端 |
| S7 灾难 | 单地域/单云商整体故障、丢多个热备 | 只要多数派仍在，推理循环不中断；不足多数派则暂停写入并由策略扩容/告警 |

### 1.3 目标（Goals）

| 编号 | 目标 | 可验证的度量 |
|---|---|---|
| G1 | **持久性**：任何已提交事件不丢 | 任一时刻，每个 thread 至少有 `replication_factor` 个成功持久化的副本（默认 ≥3，热备目标 10） |
| G2 | **唯一写者**：同一时刻同一 thread 至多一个 owner 可提交 | 任何存储层拒绝旧 epoch 写入；测试覆盖 split-brain 注入 |
| G3 | **接管时效**：owner 失联后可被接管 | 接管完成时间 ≤ TTL 检测（默认 5s）+ 仲裁（1 轮 RTT）+ 恢复（策略依赖）；用 §14 的预算约束 |
| G4 | **同构恢复**：主 agent 与子 agent 使用同一套原语 | 子 agent thread 的恢复/接管/迁移与主 agent 无结构差别；测试用同一组故障注入 |
| G5 | **弹性扩展**：节点数从 1 到 N 无需改配置 | 放置与一致性哈希自动适配；节点加入/离开不产生全局停顿 |
| G6 | **自我复制受控**：只能在用户签发的能力范围内扩节点 | 无有效 FleetGrant 时任何入网/供给动作被拒绝；吊销传播 ≤ 一个协调周期 |
| G7 | **用户主权**：唯一控制者 | 无用户根密钥签名，任何权限提升（新节点、新地域、新派生能力）不可达 |
| G8 | **客户端兼容**：ACP 协议与 `acp-agent-ui` 前端不变 | `acp-agent-ui` 前端零改动即可对接网格入口 |

### 1.4 非目标（Non-Goals）

- **NG1**：不承诺物理上「零停机」；我们承诺的是「在有足够多数派与可接管副本的前提下，推理循环不丢状态、不中断用户可见会话」。
- **NG2**：不承诺在**无用户授权**的任意陌生设备上部署自己；「发现干净设备」必须经过入网准入（§8.2、§9）。
- **NG3**：不在未经许可的情况下对抗强势对手（详见 §2 威胁模型）；默认故障模型是崩溃故障（crash-fault），非拜占庭（§11.6 讨论）。
- **NG4**：不替代模型能力本身；本文只定义运行时与网格，不定义具体 agent 的规划算法。
- **NG5**：不强制要求「每个子代理都 10 热备」；热备目标是**按 thread 策略可配置**的，主 agent 推理循环默认 10，子代理按重要性/预算配置。
- **NG6**：不引入「第二个客户端协议」；所有用户侧接入一律走 ACP（`acp-agent-ui` 兼容）。

### 1.5 设计原则与不变量

#### 顶层五不变量（Top Invariants）

| 编号 | 不变量 | 含义 | 违反后果 |
|---|---|---|---|
| **TI-1** | **ACP 是唯一客户端协议** | `acp-agent-ui` 前端不变；接入点是任意设备/中继上的 ACP Front | 客户端重写 / 生态断裂 |
| **TI-2** | **事件链 + 检查点是唯一真相** | 任何节点、任何时刻都能从 thread 的日志重建该 agent 的状态 | 状态不可恢复 |
| **TI-3** | **租约 + 单调 epoch 是唯一写权** | 每 thread 单写者；旧 owner 的写入被存储层 fence 拒绝 | 大脑分裂 / 状态损坏 |
| **TI-4** | **一切 agent 都是 thread** | 主 agent 与子 agent 结构同构：同样有副本组、租约、恢复、接管 | 子代理成为恢复盲区 |
| **TI-5** | **用户主权是唯一授权源** | 派生、入网、自复制、跨域，全部需用户根密钥签发的可验证能力；智能体不能自我授权 | 失控扩散 / 安全灾难 |

#### 工程原则（Principles）

| 编号 | 原则 | 说明 |
|---|---|---|
| P1 | **Fail-open 的加速器，Fail-closed 的写权** | 推送/唤醒（`wakeups`、`session_push`）丢了可由扫描/拉取修复（fail-open）；写权、租约、epoch 仲裁必须严格（fail-closed）。 |
| P2 | **状态自足** | 任何接管节点只需「事件链 + 检查点 + 策略」就能继续，不依赖原 owner 的内存、进程或连接。 |
| P3 | **无全局锁、无全局扫描** | 所有权以 thread 为粒度；放置按一致性哈希分片；节点数量增长不引入全局协调瓶颈。 |
| P4 | **能力最小化** | 节点只持有其承担 thread 的最小状态；凭据默认不随副本扩散；每个动作过能力校验。 |
| P5 | **可回放、可审计** | 所有权变更、入网、派生、跨域复制均为事件，随日志复制，可回放。 |
| P6 | **优雅降级** | 丢失多数派 → 封写但保留读/附着；副本不足 → 降级热备数并告警；扩展受限 → 拒绝新动作而非卡死。 |
| P7 | **客户端无感** | 掉线、迁移、派生、补员、分片调整，用户看到的是同一个 ACP 会话、同一段连续消息流（cursor 续流）。 |
| P8 | **与现有实现连续** | 单机/单节点形态必须仍然可用（`durable-adapter-acp` 现状不退化）；网格能力是增量，不是重写。 |

### 1.6 术语表（核心）

| 术语 | 定义 |
|---|---|
| **Node（节点）** | 运行一个 Node 实例（runtime + mesh agent + store + executors）的故障域。由 `node_id` 标识。 |
| **Thread（线程）** | 智能体的一个持久身份与状态单元：`thread_key` → 事件链 + 检查点 + 副本组。主 agent、子 agent 各是一个 thread。 |
| **Agent（智能体）** | 逻辑概念：一个 thread 的**当前 owner** + 执行器。换 owner 不换 agent 身份。 |
| **ReplicaSet（副本组）** | 某 thread 的副本节点集合与角色（owner / hot / warm / cold），以及 `hot_target`、`epoch`。 |
| **Owner（主属）** | 当前持有租约与 epoch、可提交该 thread 事件的节点。同一 thread 任意时刻至多一个。 |
| **Hot Standby（热备）** | 已追平全部事件与检查点、已物化状态投影并预热执行器的副本，可在无 hydration 延迟的情况下 claim。 |
| **Warm Replica（温备）** | 日志已追平但未预热执行器。 |
| **Cold Replica（冷备）** | 只有快照/压缩状态，接管时需要补齐。 |
| **Lease（租约）** | `(thread, owner, epoch, ttl)` 的授予；续约维持所有权；过期可被重新授予。 |
| **Epoch（纪元）** | 单调递增的所有权编号。每次所有权变更 +1。写入必须携带当前 epoch。 |
| **Fencing（栅栏）** | 存储层拒绝携带旧 epoch 的写入；旧 owner 复活也无法破坏状态。 |
| **Iteration（推理循环）** | agent 的一「轮」：思考 → 行动（工具调用）→ 观察，结束时提交 `iteration_end` 事件与检查点。 |
| **Checkpoint（检查点）** | 某 seq 处的状态摘要（digest）+ 可恢复快照；接管与校验的单位。 |
| **Signal（信号）** | thread 之间的持久化异步消息：`result` / `cancel` / `steer` / 自定义；父子协作、扇入、级联取消的载体。 |
| **Delegation（委托）** | 父 thread 派生子 thread 的事件记录；含子 thread 的初始基线检查点与策略。 |
| **Replica Manager** | 维护某 thread 副本组健康、热备数量、补员与降级的组件（可运行在 owner 与各副本上）。 |
| **Placement / Scheduler** | 选择新副本/新 worker 落点的逻辑（故障域多样性、延迟、容量、能力、地域合规）。 |
| **Fleet（舰队）** | 用户授权下可用的节点总体（自有设备 + 云实例 + 边缘节点 + 临时沙箱 + 新领养节点）。 |
| **FleetGrant** | 用户根密钥签发的、限定最大节点数 / 地域 / 故障域 / 预算 / TTL 的授权凭证。 |
| **NodeCert** | 节点证书；链接到 Controller Root；入网、claim 投票、复制鉴权凭据。 |
| **Controller Root Key** | 用户持有的唯一主权密钥（建议硬件密钥）。签发 FleetGrant / AgentPolicy / 委托能力。 |
| **Capability（能力令牌）** | 用户签发、可衰减（attenuation）的受限授权：`spawn` / `migrate` / `enroll` / `read` / `write` / `approve` 等。 |
| **ACP Front** | 对用户客户端暴露 ACP 协议的入口组件：会话路由、事件续流、客户端回调转发。 |
| **SessionDirectory** | `acp_session_id → thread_key → replica_set / owner / 控制端` 的复制目录。 |
| **Audit Ledger** | 追加式审计事件链（随副本复制），记录所有权变更、入网、派生、跨域复制。 |
| **Failure Domain（故障域）** | 一个可能同时失效的最小单位：设备 / 机架 / 可用区 / 云商 / 地域 / 网络运营商。反亲和放置的基本单位。 |
| **M0–M8** | 落地里程碑，见 §16。 |

---

## 2. 威胁模型与信任边界

### 2.1 资产（Assets）

| 资产 | 说明 | 泄露/损坏后果 |
|---|---|---|
| A1 用户主权密钥 | Controller Root Key | 全面沦陷；任何节点可被冒充、可被授权 |
| A2 会话状态与事件链 | thread 日志、检查点、快照（含对话内容、工具结果、文件引用） | 隐私泄露、推理被篡改 |
| A3 模型凭据 | 模型供应商 API Key / 凭证 | 费用损失、滥用 |
| A4 节点身份密钥 | 节点公/私钥、证书 | 伪造节点、伪造投票 |
| A5 能力/策略 | FleetGrant、AgentPolicy、Capability | 越权派生、越权扩节点 |
| A6 审计账本 | Audit Ledger | 事后不可追溯 |
| A7 用户设备与工具副作用 | 客户端 fs/terminal 回调、工具执行 | 用户设备被操纵 |

### 2.2 对手（Adversaries）

| 编号 | 对手 | 能力 | 缓解（指向章节） |
|---|---|---|---|
| T1 | 设备故障 / 掉线 | 断电、断网、磁盘损坏 | 副本 + 热备 + 接管（§6、§7） |
| T2 | 网络攻击者 | 窃听、篡改、重放、阻断 | 传输加密 + 签名事件 + 重放窗口（§8.5、§11.2） |
| T3 | 恶意/失陷节点 | 持有合法 NodeCert 但行为异常 | 吊销 + epoch 提升 + 重新复制 + 默认 crash-fault 外的检测（§11.5、§11.6） |
| T4 | 失控的智能体 | 合法但越权派生 / 指数复制 / 跑飞 | 能力令牌 + 预算 + 速率限制 + 硬上限（§9.6、§10.1） |
| T5 | 第三方 / 无授权主机 | 试图冒充可入网设备 | 准入：引导令牌 + 认证 + 证书链（§8.2） |
| T6 | 模型供应商故障/被替换 | 超时、错误答案、限流 | 多 provider 路由与重试（复用 `provider` registry）；不复制 thread（§12） |
| T7 | 用户设备丢失 | 设备上的 UI/密钥被窃 | 控制端切换、吊销设备、远程停用（§10.4、§11.7） |

### 2.3 信任假设与故障模型

- **默认故障模型**：crash-fault（节点崩溃、掉线、丢消息、网络分区、时钟漂移），**非 Byzantine**。理由：多数派仲裁 + fencing 在 crash-fault 下可证安全；Byzantine 需要 3f+1 副本与更强的认证协议，成本与延迟高（§11.6 给出分层策略）。
- **入网时**：新节点必须完成准入（§8.2），准入之后才被视为可信节点集合的一员。
- **消息最终可达**：在「多数派存活 + 网络最终稳定」的假设下保证 liveness（§7.8）。
- **时钟**：节点时钟可以漂移；租约到期判定以仲裁方（quorum / 仲裁者）视角的时间为准，节点本地时间只能作为启发式（§7.1）。
- **用户根密钥**：假设持有硬件密钥且不被攻破；这是整个系统最终的信任根。

### 2.4 信任锚与证书链

```mermaid
flowchart TB
  ROOT["Controller Root Key\n(用户硬件密钥)"] -->|签署| FG["FleetGrant\n(节点上限/地域/预算/TTL)"]
  ROOT -->|签署| AP["AgentPolicy / Capability\n(派生/迁移/读写范围)"]
  ROOT -->|签发| NC1["NodeCert · 设备A"]
  ROOT -->|签发| NC2["NodeCert · 云VM"]
  ROOT -->|签发| NC3["NodeCert · 边缘设备"]
  NC1 -->|节点间 mTLS| NC2
  NC2 -->|复制 / 投票 / 中继| NC3
  FG -.->|引导令牌一次性| NC2
  FG -.->|准入检查| NC3
```

- 所有 NodeCert 由 Controller Root 直接或经**受限委派**（delegation cert，带 scope 与 TTL）签发。
- 节点上线后：**吊销列表（CRL）** 作为复制账本的一部分传播；被吊销节点立即失去 claim 投票权与复制鉴权。
- `FleetGrant` 决定「谁有资格成为节点」，`AgentPolicy/Capability` 决定「智能体可以做什么」。两者都由用户根密钥签发，不可自签。

### 2.5 安全不变量

| 编号 | 不变量 |
|---|---|
| S1 | 任何需要用户主权的能力（扩节点、跨地域、外部数据访问、派生限制放宽）都必须有可验签的 Token，且 `issuer` 可追溯到 Controller Root。 |
| S2 | 任何写入必须携带当前 epoch；任何节点在没有有效 NodeCert 且未被当前副本组接受时不得提交或投票。 |
| S3 | 模型凭据默认不进入 thread 事件链与快照；节点侧凭据使用短时令牌或本地保管，不随副本扩散。 |
| S4 | 事件与检查点跨节点传输必须加密（mTLS/QUIC），并按 thread 的 ACL 做授权（哪些节点能持有副本）。 |
| S5 | 被吊销的节点不得再获得任何新副本或参与任何仲裁；其已持有的数据由 Owner 用 epoch+1 使旧写入失效并安排重复制。 |
| S6 | `acp-agent-ui` 的客户端回调（fs/terminal/permission）只能由当前 **控制端** 应答；只读端不得改变状态。 |

---

## 3. 总体架构

### 3.1 全景图

```mermaid
flowchart TB
  subgraph CTRL["控制面 · 用户（唯一控制者）"]
    ROOT["Controller Root Key"]
    POL["FleetGrant / AgentPolicy / Capability"]
    ING["任意网络入口\nACP Front + Relay / Rendezvous"]
    ROOT --> POL
    ROOT --> ING
  end

  subgraph AG["逻辑层 · Agent Graph（与设备无关）"]
    MAIN["主 agent thread\n推理循环 owner + 热备 ×10"]
    S1["子 agent thread #1"]
    S2["子 agent thread #2"]
    SN["子 agent thread #n（无限并行）"]
    MAIN -->|delegate / spawn| S1
    MAIN --> S2
    MAIN --> SN
  end

  subgraph FLEET["物理层 · 节点网格（Fleet）"]
    OWN["owner 节点"]
    HOT["热备节点 ×10\n跨故障域"]
    WORK["执行节点池"]
    NEW["新领养/新开通节点"]
    RELAY["中继 / 入口节点"]
  end

  subgraph MESH["Mesh 平面（每节点一份）"]
    ID["NodeCert / 认证"]
    DISC["发现 / Gossip 成员"]
    REPL["复制 / 租约仲裁"]
    REG["节点注册 / 放置目录"]
  end

  ING --> RELAY --> OWN
  POL --> FLEET
  MAIN --> OWN
  OWN --> HOT
  OWN --> WORK
  S1 --> WORK
  SN --> WORK
  NEW -->|"准入 + 灌状态"| HOT
  OWN -.-> MESH
  HOT -.-> MESH
  WORK -.-> MESH
  RELAY -.-> MESH
```

### 3.2 平面划分与职责边界

| 平面 | 组件 | 职责（一句话） | 不负责 |
|---|---|---|---|
| **控制面** | Controller Root、Capability、FleetGrant、审计入口 | 定义「谁被允许做什么」 | 不参与运行时调度 |
| **接入面** | ACP Front（stdio / WSS）、Relay、SessionDirectory 查询 | 对客户端说 ACP；路由到 owner；续流 | 不持有权威状态（可缓存） |
| **逻辑层（Agent Graph）** | 主/子 thread、delegation、signal、策略（hot_target、预算、深度） | 定义智能体结构与派生关系 | 不关心落点 |
| **语义层（Durable）** | `DurableRuntime`、事件链、检查点、恢复、租约/epoch 协议客户端 | 状态机、追加、恢复、提交 | 不关心存储介质与网络细节 |
| **网格层（Mesh）** | 节点身份/证书、发现、成员、链路、复制传输、仲裁（quorum）、放置 | 把「多节点」变成「一个可复制的存储 + 一份可变的目录」 | 不解释事件内容 |
| **舰队层（Fleet）** | 入网引导、供给、认证、吊销、镜像签名、预算熔断 | 把新设备变成合格节点 | 不管理 thread |
| **存储层** | 本地 `SessionBackend`（SQLite/libsql）、对象存储、副本日志 | 持久化事件/检查点/快照/目录 | 不决定所有权（由租约协议驱动） |
| **执行面** | ExecutorRegistry：AcpAgentExecutor、HarnessAdapter、A2A | 把 thread 的一步执行成事件 | 不决定谁拥有 thread |

**关键边界**：

- 只有语义层能解释事件；网格层只搬运和校验字节（`seq`、`digest`、`epoch`）。
- 接入面**不缓存**权威状态：ACP Front 的所有 ACP 输出都由读取 thread 事件流得出；断线后按 cursor 续传。
- 副本管理是**控制循环**而非权威：它依据目录与日志决定招募/降级，最终由仲裁与租约生效。

### 3.3 单个 Node 的组件图

```mermaid
flowchart TB
  subgraph NODE["Node（任一设备：云 / 边缘 / 机房 / 用户设备）"]
    FRONT["ACP Front\nsession 路由 · 续流 · 回调转发"]
    EXEC["ExecutorRegistry\nAcpAgentExecutor · HarnessAdapter · A2A"]
    RT["DurableRuntime\nclaim/lease/epoch · turn 状态机 · recovery"]
    RM["Replica Manager\n追日志 · digest 校验 · 热备升降 · 补员"]
    RR["ResidentRunner / EdgeRunner\nscan + wakeups"]
    MESH["Mesh Agent\n证书 · 发现 · 链路 · 复制 · 仲裁 · 推送"]
    FLEET["Fleet Agent\n入网 · 认证 · 吊销 · 镜像"]
    STORE["SessionBackend (SQLite)\n事件 · 检查点 · 快照 · 副本日志"]
    SANDBOX["Sandbox / 工具执行"]
    FRONT --> RT
    RT --> EXEC
    EXEC --> SANDBOX
    RT --> STORE
    RR --> RT
    RM --> STORE
    RM --> MESH
    RT --> MESH
    MESH --> STORE
    FLEET --> MESH
    FRONT <--> MESH
  end
```

### 3.4 与现有仓库的组件映射（总表）

| 本文组件 | 仓库落点（现状 → 目标） | 状态 |
|---|---|---|
| Durable 语义核 | `agentscope-durable`：`runtime.rs`、`session.rs`、`session_backend.rs`、`delegation.rs`、`wakeups.rs`、`session_push.rs`、`executor.rs`、`harness_adapter.rs`、`job.rs`、`tool_binding.rs`、`preview.rs`、`event_filter.rs`、`traffic.rs`、`execution_store.rs` | 改造：owner→`NodeId`、epoch 校验、复制接口、quorum 提交选项、跨节点唤醒/推送、handoff/park |
| 事件链与检查点 | `agentscope-core/src/journal/{event,recorder,views}.rs`（信封 camelCase、`x.rust.message.updated`、`state/checkpoint`、`context/replaced`、`recovery/applied`、digest、`replay_views` 自愈） | 复用；新增 `iteration_end`、`handoff`、`delegation`、`signal`、`audit` 等事件类型需过 `event.rs` 注册 |
| ACP 执行器 | `agentscope-durable-adapter-acp`（L1 `AcpHarnessAdapter`、L2 `AcpAgentExecutor`、stdio peer、checkpoint/recovery/interaction/cancel/lease/heartbeat/fencing、110 测试） | 改造：远端 peer、会话级 resume、跨节点迁移 |
| Harness 执行器 | `agentscope-durable-adapter-agentscope`（`HarnessAdapter`、`NativeToolRecovery` `Replay{Safe,Never}`、`reconcile_one`） | 复用/扩展 |
| 节点循环 | `agentscope-durable-worker`（`Brain`/`Hands`/`Driver`/`LocalDriver`/`EdgeDriver`/`Worker::step`/`QueuedExecutor`/`ResidentRunner`/`EdgeRunner`/`PreviewFeed`；R1–R4） | 复用 |
| 节点间 HTTP/SSE 与命令面 | `agentscope-durable-http`（`HttpBackend`/`HttpSessionBackend`，server feature `DurableService`、`sse.rs` `Last-Event-ID`、`hands.rs`） | 复用为节点内部 API 的传输层（不直接给 UI） |
| ACP 服务端能力 | `agentscope-extensions-acp`（`AcpAgentSession`、`turn_driver`/`native_driver`、`v2`、`subagent_update`、`elicitation`、`permission_store`、`model_config`、`provider`、`cursors`、`mcp_over_acp`、`deferred_effects`、`recording`、`retention`、`roots`） | 复用；新增 `front` 路由层 |
| A2A | `agentscope-extensions-a2a-{server,client}`（`registry`、`runner`、`server`、`card`、`transport`） | 接线到 durable thread（外部 A2A 任务映射为 thread） |
| 多智能体协作 | `agentscope-harness/src/agent/team/`（`TeamClient`、`LocalTeamClient`、任务板/邮箱 cursor 化、`(namespace, team_id)`） | 改造：store-backed `TeamClient` |
| 客户端 | `acp-agent-ui`（Tauri+Vue、`AcpChannel`、stdio 桥 `src-tauri/src/commands/backend.rs`、ACP v2 SDK 2.12.0、subagent/compaction 渲染） | 前端零改动；Tauri 侧换启动目标 + 可选远端传输/节点面板 |
| **新增** ACP Front | `agentscope-acp-front`：ACP stdio/WSS 前端、会话路由、cursor 续流、回调转发、SessionDirectory 客户端 | 新增 |
| **新增** Mesh | `agentscope-mesh`：节点身份/证书、发现、成员 gossip、链路（QUIC/WSS）、复制、仲裁（quorum lease/epoch）、放置、路由、推送广播 | 新增 |
| **新增** Fleet | `agentscope-fleet`：入网引导、认证、镜像签名/分发、供给适配（云 API / 边缘 / 沙箱）、吊销、预算熔断、FleetGrant 校验 | 新增 |
| **新增** Supervisor | `agentscope-supervisor`：agent 图编排（spawn/delegate/fan-in）、看门狗、级联取消、预算令牌、放置请求 | 新增 |
| 形式化 | `docs/rust/formal-verification`（TLA+：DurableTurn、AcpTurn、ExecutionLedger、AcpForwarder、GracefulShutdown、SkillCurator） | 扩展模型：ReplicaSet、LeaseEpoch、QuorumOwnership、Handoff、Replication |

### 3.5 部署形态谱

| 形态 | 一致性点 | 副本 / 热备 | 适用 | 关键约束 |
|---|---|---|---|---|
| **Solo** | 本地 SQLite | 1（无热备） | 单机、离线、开发 | 与现状等价，无网格 |
| **Paired** | 两台设备互备（多数派 = 2/2? → 需 3 或见证者） | 2–3 | 个人双设备 | 需 witness 或 3 节点避免 1 死锁 |
| **Home/LAN Mesh** | 每个 thread 副本组多数派 | 3–10 | 家庭/团队多设备 | 反亲和到设备/机架 |
| **Cloud-Burst** | 多可用区/多云 | 10+ | 生产 | 地域合规、跨云延迟 |
| **Global** | 一致性哈希分片 → 区域副本组 | 10+ 跨地域 | 全球规模 | 跨地域复制延迟、中继 |

> 过渡规则：**Solo 形态必须永远可用**；网格能力开关化（feature flag / 配置），不配置网格时行为与今天一致。

### 3.6 一次用户请求的完整数据流（正常路径）

```mermaid
sequenceDiagram
  autonumber
  participant UI as acp-agent-ui (Vue + Tauri 桥)
  participant FA as ACP Front (入口节点/本机)
  participant OWN as 主 thread owner
  participant RM as Executor (ACP agent)
  participant HOT as 热备 ×10
  participant DIR as SessionDirectory

  UI->>FA: ACP session/prompt
  FA->>DIR: 查 session → thread → owner
  FA->>OWN: 转发（内部帧）
  OWN->>OWN: claim 租约（已在手）→ submit turn
  OWN->>RM: 驱动执行（迭代 N）
  RM-->>OWN: 流式更新 / 工具调用 / 交互请求
  OWN->>OWN: commit 事件；迭代结束写 iteration_end + checkpoint
  OWN->>HOT: 复制事件帧
  HOT-->>OWN: replica_through / digest ack
  OWN-->>FA: 事件游标推流
  FA-->>UI: session/update (ACP)
  UI->>FA: permission / fs / terminal 回调
  FA->>OWN: 回调转发
  OWN->>RM: 交互应答（signal / interaction）
```

---

## 4. 数据模型与不变量

### 4.1 核心实体

| 实体 | 关键字段 | 所在位置 | 复制方式 |
|---|---|---|---|
| **Node** | `node_id`（设备公钥指纹）、`endpoints`、`capabilities`（agent 类型 / 模型 / 工具 / 存储）、`capacity`、`failure_domain`（region/zone/provider/rack/device）、`status` | 网格成员表（gossip） | 最终一致 gossip（成员表不要求线性一致） |
| **NodeCert** | `node_pub`、`issuer`（Controller Root 或受限委派者）、`scope`、`not_before/not_after`、`serial`、`status`（valid/revoked） | 证书/CRL 账本 | 复制 + 吊销广播 |
| **FleetGrant** | `grant_id`、`issuer`、`scope`（允许的地域 / 云商 / 设备类型）、`max_nodes`、`budget`、`ttl`、`nonce`、`revoked` | 控制面/账本 | 由用户签名，节点验签 |
| **Capability** | `cap_id`、`issuer`、`subject`、`action`（spawn / migrate / enroll / read / write / approve）、`resource`、`constraints`（depth / budget / regions / expires）、`sig` | 控制面 | 本地验签，不复制敏感内容 |
| **Thread** | `thread_key`、`kind`（`main` / `subagent` / `a2a-task` / `team-task`）、`lineage`（parent、`delegate_id`）、`policy`（`hot_target`、budget、depth、regions、data_scope）、`created_at`、`state` | 事件链首条 `thread/created` 事件 | 随 thread 日志复制 |
| **AgentPolicy** | `hot_target`、`max_depth`、`max_children`、`token_budget`、`time_budget`、`allowed_models`、`data_scope`、`failure_domain_policy`、`retention` | `thread/created` 与 `delegation` 事件 | 随 thread 复制 |
| **ReplicaSet** | `thread_key`、`epoch`、`owner`、`members[{node, role, through, digest, last_seen}]`、`hot_target` | 目录对象（control object） | 副本组内多数派 / 目录复制 |
| **Lease** | `thread_key`、`owner`（`node_id`）、`epoch`、`expires_at`、`renew_count` | 仲裁记录（投票结果） | 多数派承诺（promise） |
| **ThreadEvent** | `thread_key`、`seq`（单调递增 1..n）、`turnId`、`type`、`payload`、`at`、`actor`（node_id）、`epoch` | thread 事件链 | owner → 副本流式复制；quorum 提交见 §6.4 |
| **Checkpoint** | `thread_key`、`seq`、`digest`（状态摘要）、`snapshot_ref`（可选）、`kind`（`iteration_end` / `full` / `prefix`） | thread 事件链内 `state/checkpoint` 条目 + 快照对象 | 随日志复制；快照按需拉取 |
| **Snapshot** | `blob_id`、`digest`、`compress`、`covers_seq`、`size` | 本地 store / 对象存储 | 按需复制（seed / cold hydrate） |
| **Signal** | `signal_id`、`from_thread`、`to_thread`、`kind`（`result` / `cancel` / `steer` / `wake`）、`payload_ref`、`created_at`、`consumed_at` | 作为 `signal` 事件写入目标 thread（或独立信号队列） | 随目标 thread 日志复制 |
| **Delegation** | `delegate_id`、`parent_thread`、`child_thread`、`policy`、`baseline_checkpoint`、`state`（pending/running/done/failed/cancelled） | 父 thread 的 `delegate` 事件 + 子 thread 创建 | 随父子 thread 复制 |
| **Interaction** | `interaction_id`、`turn_id`、`kind`（permission / elicitation / fs / terminal）、`request`、`response`、`state`（pending / answered / expired） | 事件链内等待条目（如 `acp:interaction:{turn}:…`） | 随 thread 复制 |
| **SessionDirectoryEntry** | `acp_session_id`、`thread_key`、`replica_set_ref`、`owner`、`control_attachment`（当前控制端 id / lease）、`updated_at` | SessionDirectory（会话目录） | 目录复制（可最终一致，权威是 thread 事件链） |
| **AuditEntry** | `seq`、`at`、`actor`、`action`（ownership-change / enroll / spawn / cross-region / revoke / handoff）、`thread`、`detail` | Audit Ledger（追加式） | 独立复制链或作为特殊 thread |
| **Budget** | `scope`（thread / tree / global）、`tokens_used`、`cost_used`、`limits`、`reset_at` | 事件链 + 聚合 | 随 thread 复制；全局聚合由控制面汇总 |

### 4.2 标识与寻址

| 标识 | 生成规则 | 性质 |
|---|---|---|
| `node_id` | 设备公钥（Ed25519）指纹，如 `node_` + base32(sha256(pub)[..20]) | 全局唯一、不可变；重装设备则新 `node_id` |
| `thread_key` | `main`：`agent:{agent_id}`；子：`sub:{delegate_id}`；A2A：`a2a:{task_id}`；team：`team:{namespace}:{team_id}:{task_id}` | 确定性、不可变；子 thread 由 `delegate_id` 寻址 |
| `delegate_id` | `dl_` + random 128bit（或 `sha256(parent_thread \|\| spawn_seq)`） | 幂等重试不产生两个子 thread |
| `turn_id` | `turn_` + digest(`thread_key`, `request_id`)（现有 `backend/turn.rs` 已如此） | 重放/重试同一个 request 不产生重复 turn |
| `session_id` | ACP 会话 id（由 `session/new` 返回）；`session_id ↔ thread_key` 写入 SessionDirectory | 跨节点稳定；客户端只认 `session_id` |
| `epoch` | 每次所有权授予 +1（单调递增，永不重用） | fencing 依据 |
| `seq` | 每 thread 事件序号 1..n，连续（允许间隔由 `context/replaced` 等语义定义） | 复制/游标/续流依据 |
| `digest` | 状态摘要（现有 checkpoint state digest 算法，如 `sha256(canonical state)` 前 16 hex） | 一致性校验 |
| `replica_set_id` | `rs:` + thread_key（或哈希） | 目录寻址 |

> **确定性 id 的复用要求**：现有 `turn_{digest(&(thread_key, request_id))}` 与 `promptKey = {turn}:{call_id}` 前缀语义必须保留；`durable-adapter-acp` 的旧 turn 残留判定（`belongs_to_other_turn`：`promptKey` 前缀 `{turn}:`、`pending.key` 前缀 `acp:interaction:{turn}:`）在接管后仍适用。

### 4.3 事件模型

**信封（现有 `journal/event.rs` 约定）**：camelCase 字段，`turnId` 为可选信封字段；`seq` 由写入方（owner）分配，永不回退、永不重用；事件类型在 `RUST_EXTENSIONS` / 规范表中登记。

事件分三类（按语义）：

| 类别 | 示例 | 提交语义 |
|---|---|---|
| **对话事实** | `message/user`、`message/assistant`、`message/tool_result`、`x.rust.message.updated`（改写） | 追加式；改写为原位替换、绝不产生第二个结果 |
| **执行事实** | `tool/dispatch`（含 `returnDirect`）、`tool/result`、`tool/requested`、`state/checkpoint`、`context/replaced`、`recovery/applied` | 追加式；与 adapter 恢复协议配合 |
| **编排事实（网格新增）** | `thread/created`、`iteration_end`、`delegate`、`signal`、`cancel`、`handoff`、`handoff_ack`、`audit`、`lease_epoch`（可选记录） | 追加式；其中 `iteration_end`、`handoff` 是 quorum 提交边界（§6.4） |

**顺序与幂等**：

- 同一 thread 的事件严格按 `seq` 排序；跨 thread 无全序（只有 `Signal` 的因果约束）。
- 重放/重试同一 `turn_id`：读取已提交的事件，若已终态则直接返回（幂等）；`request_id` 反复提交是安全的。
- 事件载荷必须是自足的（可被不持有内存状态的节点解释）；不能依赖「当时进程里的某个变量」。
- 任何可能被重复投递的写操作（复制重试、客户端重发）都必须由 `seq` 或幂等键去重。

### 4.4 检查点、快照与迭代边界

```mermaid
flowchart LR
  E1["seq n-1\nmessage/assistant"] --> E2["seq n\ntool/dispatch"] --> E3["seq n+1\ntool/result"] --> E4["seq n+2\niteration_end + state/checkpoint"]
  E4 --> E5["seq n+3\nmessage/assistant (下一轮)"]
  E4 -.->|digest| CP["Checkpoint(seq, digest)"]
  CP -.->|可选| SN["Snapshot blob"]
```

- **迭代边界**：一个 `iteration_end` 标志「本轮推理（思考→行动→观察）闭合」。它是热备复制与 quorum 提交的基本单位（§6.4），也是热备「最新可接管点」。
- **检查点**：每次 `state/checkpoint` 记录 state digest；快照是可选的物化（I/P 帧、前缀/全量或压缩）。`DURABLE_INFORMATION_MODEL_TRACKER.md` 中 P1–P4（信息唯一性、分层编码 I/P 帧、快照间隔、原子帧+单调序号）由本文继续约束：快照策略 MUST 保证「事件链 + 检查点即可重建」；快照只能是加速，不得成为真相。
- **一致性校验**：副本在追平后必须核对 digest；接管前再次校验。失配 → 以事件链重建（现有 `views.rs` 的 `replay_seeded` 自愈路径：seed 回放出错且 `reclaimed_floor` 为 0/None 时丢弃快照从 0 重建）。
- **不允许**：在 digest 未校验的情况下让副本成为热备或 owner；把快照当作唯一真相。

### 4.5 状态机

#### 4.5.1 Thread 生命周期

```mermaid
stateDiagram-v2
  [*] --> Active: thread/created
  Active --> Waiting: 等待子线程 / 等待交互 / 等待外部信号
  Waiting --> Active: signal 到达（result / answer / steer）
  Active --> Active: 提交迭代（iteration_end + checkpoint）
  Active --> Completed: 终态（回答完成 / 取消 / 失败不可重试）
  Active --> Collapsed: 折叠（快照 + 冷副本）
  Waiting --> Collapsed: 折叠
  Completed --> Collapsed
  Active --> Cancelling: cancel 信号
  Cancelling --> Completed
  Collapsed --> [*]: 保留期结束
```

- `Waiting` 不持有租约、不占 CPU：owner 可以释放租约或被别的节点接管（接管的不是「等待」本身，而是把等待状态从日志重建）。
- `Completed` 之后仍保留事件链与快照（可查询、可审计、可再派生参考），直到保留期策略回收。

#### 4.5.2 副本角色状态

```mermaid
stateDiagram-v2
  [*] --> Seeding: 被放置为新副本
  Seeding --> Cold: snapshot 灌入完成
  Cold --> Warm: 补齐到 head 的日志
  Warm --> Hot: 物化投影 + 预热执行器 + digest 校验通过
  Hot --> Warm: 降级 / 资源回收
  Warm --> Cold: 长期离线 / 资源回收
  Hot --> Owner: claim（多数派授予 epoch+1）
  Warm --> Owner: claim（接替时先补齐）
  Cold --> Owner: claim（接管时 hydrate）
  Owner --> Hot: 优雅 handoff / 被接管后降级
  Owner --> Owner: 续租 / 提交
  Hot --> [*]: 被移除（drain / 吊销 / 折叠）
```

#### 4.5.3 所有权（Epoch）状态

```mermaid
stateDiagram-v2
  [*] --> Unclaimed
  Unclaimed --> Owned: 多数派授予 (epoch = e+1)
  Owned --> Owned: 续租（同一 epoch，续期）
  Owned --> Expiring: 租约到期（拥有者沉默）
  Expiring --> Unclaimed: 确认失效（不可写）
  Expiring --> Owned: 本主重新获得多数派续期（同 epoch 或 +1）
  Owned --> HandoffPending: 优雅转移（park 后写 handoff）
  HandoffPending --> Unclaimed: 目标取得 epoch+1，旧主降级
  Owned --> Fenced: 旧 epoch 写入被拒（任何存储拒绝）
  Fenced --> [*]
```

#### 4.5.4 Node 生命周期

```mermaid
stateDiagram-v2
  [*] --> Discovered: 发现候选（清单 / 宣告 / 云端 API）
  Discovered --> Bootstrapping: 一次性引导令牌（FleetGrant）
  Bootstrapping --> Attested: 签名镜像 + 设备认证
  Attested --> Enrolled: NodeCert 签发、加入 gossip
  Enrolled --> Active: 注册能力、可被放置
  Active --> Draining: 主动退场 / 资源回收
  Draining --> Revoked: 撤销 / 吊销
  Active --> Revoked: 吊销 / 安全事件
  Revoked --> [*]: 禁止 claim / 复制 / 投票，密钥销毁
```

### 4.6 不变量清单（Invariants）与责任层

> 记号：**存储** = SessionBackend / 事件链层强制；**协议** = 节点间/运行时协议强制；**策略** = 控制面能力校验强制；**证明** = 需形式化或测试论证（见 §7.8、§16）。

| 编号 | 不变量 | 强制方 |
|---|---|---|
| I1 | 同一 thread 同一 epoch 至多一个 owner 能成功提交事件 | 存储 + 协议（quorum 授予 + epoch 校验） |
| I2 | 携带 `epoch < 当前已知最大 epoch` 的写入 MUST 被拒绝（fencing） | 存储 |
| I3 | 已提交事件（对 quorum 确认的边界）不丢失：至少一个副本持有直到下一个检查点可以重建 | 复制协议 + §6.4 提交策略 |
| I4 | 任何 thread 的任意可达状态可由事件链 + 检查点重建（无隐式内存状态） | 语义层 + 测试（冷恢复） |
| I5 | 子 thread 与主 thread 使用完全相同的执行 / 恢复 / 复制原语（无特例分支） | 实现 + 测试（同一组故障注入） |
| I6 | 父 thread 进入 Waiting 后不占租约/CPU；子 thread 的结果通过持久化 Signal 到达，不依赖父的当前 owner | 协议 + 策略 |
| I7 | 热备数低于 `hot_target` 时 MUST 触发补员；补员节点在 digest 校验通过前不得成为 Hot | 副本管理器 |
| I8 | 任何入网 / 扩节点 / 跨地域 / 跨数据域行为 MUST 有由 Controller Root 可追溯签名的 FleetGrant 或 Capability | 策略（Fleet/Front） |
| I9 | 事件链、检查点、快照不得包含用户未授权复制的凭据（模型 key 等） | 策略 + 运行时检查 |
| I10 | 客户端可见消息流必须可从任意副本按 cursor 续传而不丢事件（幂等、可重放） | 接入面 + 事件链 |
| I11 | 撤销一个节点（CRL）后，该节点不得再获得新副本、新投票权或新复制连接 | Fleet + Mesh + 复制鉴权 |
| I12 | 审计事件（所有权变更、入网、派生、跨域、吊销）MUST 追加到可复制账本 | 运行时 |
| I13 | 热备 `hot_target` 默认对主 agent 推理循环为 10（可在策略中调整），低于策略下限时系统 MUST 告警并拒绝新的派生（若预算不允许补员） | 副本管理器 + Supervisor |
| I14 | 系统 MUST 在失去多数派时封闭写入（fail-closed）但保持可读 / 可附着；恢复多数派后自动恢复 | 仲裁协议 + 运行时 |

---

## 5. 线程与智能体语义

### 5.1 一切 agent 都是 thread

| agent 类型 | thread_key 示例 | 默认 hot_target | 备注 |
|---|---|---|---|
| 主 agent | `agent:{agent_id}` | **10**（可调，策略） | 唯一与用户直接对话的存在；用户可见会话 |
| 子 agent（subagent） | `sub:{delegate_id}` | 按策略（关键路径 10，长尾可 3，可配置） | 由主/孙 agent `spawn` 派生；与主同构 |
| A2A 任务 | `a2a:{task_id}` | 按策略 | 外部 A2A 请求映射为 thread |
| Team 任务 | `team:{namespace}:{team_id}:{task_id}` | 按策略 | 多 agent 协作任务板项 |

**同构性要求**：

- 主/子 thread 的创建、事件、检查点、恢复、接管、迁移、取消、折叠走**同一套代码路径**；不得为「子 agent 简单」而写特例。
- 子 thread 可以有更低的 `hot_target`、更短的保留期、更窄的能力范围（继承并衰减父策略），但**原语不变**。
- 任何对 thread 的故障注入（杀 owner、断网、digest 失配、副本丢失）对主与子必须给出相同语义的结果。

### 5.2 推理循环（Iteration）

**定义**：一个 iteration 是「思考（模型调用）→ 行动（0..n 次工具调用）→ 观察（工具结果）」的闭合轮次，以一条 `iteration_end` 事件 + `state/checkpoint` 结束。

```mermaid
sequenceDiagram
  autonumber
  participant RT as Owner Runtime
  participant MD as Model / Agent Executor
  participant TL as Tool / Sandbox
  participant RP as Replica Set

  RT->>MD: 迭代开始（读状态投影）
  MD-->>RT: assistant 消息 / tool_use 列表
  RT->>RT: commit message/assistant
  loop 每个工具调用
    RT->>RT: commit tool/dispatch（含 replay 策略、returnDirect）
    RT->>TL: 执行
    TL-->>RT: 结果 / 错误
    RT->>RT: commit tool/result
  end
  RT->>RP: 复制本轮事件帧
  RT->>RT: commit iteration_end + state/checkpoint (digest)
  RP-->>RT: quorum 确认（iteration 边界）
  RT->>RP: 广播副本 through / digest
```

**失败语义**：

| 失败点 | 行为 |
|---|---|
| 模型调用中超时 / 节点掉线 | 该 iteration 未闭合：接管者从上一检查点重跑本 iteration（模型调用无持久副作用，安全） |
| 工具调用已 dispatch 未 result | 由恢复协议结算（见 §5.3）：`Safe` 可重放；`Never` 必须查证；未决则按 `UNKNOWN` 处理 |
| 事件已 commit 但未达 quorum | 接管者可从其他副本补齐；若本轮事件仅存在单副本且该副本丢失，则回退到上一检查点重跑本 iteration |
| 已 `iteration_end` 且 quorum | 不可回退该迭代；接管者从该检查点继续下一迭代 |

**迭代是恢复粒度，不是原子事务**：工具调用的部分结果可以已提交；恢复不会撤销已提交的事实（只能通过 `context/replaced` 等显式改写路径修正）。

### 5.3 工具调用与副作用结算

- `tool/dispatch` 事件 MUST 携带：`call_id`、工具名、参数摘要、`returnDirect`（如适用）、**replay 策略**（`Safe` / `Never`）与执行归属。这是现有 `durable` 工具事实（`tool_facts`）与 `NativeToolRecovery` 的延续。
- 结果事件 `tool/result` 必须关联 `call_id`；已终态的结果不可被第二个结果覆盖；改写只走 `x.rust.message.updated`（原位替换、不产生第二个 outcome——现有「改写工具结果永不冲突」规则）。
- 接管后的结算顺序（与现有 `reconcile_one` / `reconcile_locked` 对齐）：
  1. 找出已 `dispatch` 但无 `result` 的调用；
  2. `Safe` → 重放（或按 adapter 的 `replay` 回调验证）；`Never` → 向宿主/证据查询（`EvidenceLookup`）确认结果，查询不到则标 `UNKNOWN`；
  3. 对不确定结果集合做校验（id / suspended / `UNKNOWN`），清理尾部旧 result；
  4. 写 `recovery/applied`（含 `interruptedRuns` 等审计字段），再继续迭代。
- **副作用不可重复**的硬约束：任何非幂等工具必须在 `dispatch` 时声明 `returnDirect` 或 `Never` 策略；adapter 的 `ToolResultBlock::completed_state()` 语义用于向模型表达「已完成但需重验」。
- **跨节点**：工具执行节点可以与 owner 不同（`executor` 型节点）；结果必须回写到 thread 事件链，工具输出大对象写对象存储并引用 `payload_ref`（事件里只放摘要/引用）。

### 5.4 交互与 HITL（Human-in-the-loop）

| 类型 | 例子 | 等待表达 | 应答来源 |
|---|---|---|---|
| 权限 | `permission/request` | `acp:interaction:{turn}:{id}` 等待条目（`Waiting`） | 当前**控制端**（ACP Front 转发的客户端回调） |
| 询问 | `elicitation`（`AskUserTool`） | 同上 | 控制端 |
| 客户端工具 | fs / terminal 请求 | 同上（acp interaction 语义） | 控制端 |
| 子代理完成 | `result` signal | 父 thread 的 `Waiting` | 子 thread 提交时写入的 signal |

规则：

- 交互等待是 **durable** 的：owner 掉线/迁移后，等待状态仍在事件链里；新 owner 重建后继续等待。
- 应答由**当前控制端**（SessionDirectory 的 `control_attachment`）决定；控制端切换后旧控制端的回答被拒绝（带 `stale control` 错误码）。
- 客户端断线不丢失交互：重连后 ACP Front 从 cursor 重放该 interaction 请求，或由 ACP Front 缓存未决交互的展示态。
- 超时策略：由策略配置（默认无限等待——用户是唯一控制者，可回来）；可设 `expires_at` → 写 `expired` 事件。

### 5.5 子代理派生协议（Delegation / Spawn）

```mermaid
sequenceDiagram
  autonumber
  participant P as 父 thread（任意 owner）
  participant S as Supervisor / Placement
  participant C as 子 thread（新副本组）
  participant W as 子 thread owner

  P->>P: commit delegate 事件（delegate_id, child_spec, policy, baseline_checkpoint）
  P->>S: 放置请求（hot_target、预算、能力需求、地域策略）
  S->>S: 选择副本组（反亲和 / 容量 / 能力）→ 写 ReplicaSet
  P->>P: 进入 Waiting（signal_id = delegate_id）
  S->>C: 创建子 thread（从 baseline checkpoint seed）
  S->>W: 授予子 thread epoch 1 的租约
  W->>W: 执行子任务（可能继续递归派生孙代理）
  W->>C: commit 结果事件 + result signal
  C-->>P: wakeup（signal 到达）
  P->>P: claim（若不在手）→ 结算工具结果 → 继续
```

**Delegation 记录字段**（写入父 thread 的 `delegate` 事件）：

| 字段 | 说明 |
|---|---|
| `delegate_id` | 幂等键（`dl_…`） |
| `child_thread_key` | 确定性派生（`sub:{delegate_id}`） |
| `child_spec` | 子 agent 的规格：system prompt / skill / 工具集 / model / 允许的最大深度与分支 |
| `policy` | `hot_target`、`token_budget`、`time_budget`、`failure_domain_policy`、`data_scope`、`retention` |
| `baseline_checkpoint` | 可选：父 thread 的某个检查点（现有 `delegation.rs`「安装父检查点到子 thread 作为 settled baseline」） |
| `inputs` | 子任务输入（消息或对象引用） |
| `result_correlation` | 结果回来后父 thread 的哪个 `call_id` / 位置接收 |

**规则**：

- 重试同一个 `delegate_id` 不产生第二个子 thread（幂等）。
- 子 thread 创建必须先有有效 `ReplicaSet` 放置结果；放置失败 → `delegate` 事件状态 `failed`（父可重试/换放置）。
- 父 thread 进入 `Waiting` 后 MUST 释放租约（若无人需要）：等待不占节点；`signal` 到达时任何节点可 claim 父 thread 继续。
- 子结果作为父的 `tool/result` 或 `signal payload` 落盘；大结果走 `payload_ref`（对象存储）。
- 子 thread 的 `AgentPolicy` 必须**不宽于**父的（能力衰减）：depth+1、预算 ≤ 父剩余预算、数据域 ⊆ 父、地域 ⊆ 父。

### 5.6 并行、扇入、取消级联、递归守卫与预算

| 机制 | 设计 |
|---|---|
| **无限并行** | 每子任务一个 thread；`spawn` 是 O(1) 日志追加；并发上限由节点网格弹性容量与 admission 决定，不设全局锁 |
| **扇入（fan-in）** | 父等待多个 `signal_id`；每次信号到达都触发 wakeup；父在全部或阈值到达后继续（策略：all / any / quorum） |
| **取消级联** | 父取消 → 对所有未终态子 thread 写 `cancel` 信号；子 owner（或下次 claim 者）在安全点终止并写 `Completed(cancelled)`；孙代理递归传播 |
| **递归守卫** | `max_depth`、`max_children`、`max_total_tokens`、`max_wall_time`；由 `AgentPolicy` / Capability 强制；超限 → 拒绝 spawn（`invalid_request` / `budget_exhausted`），不得静默丢弃 |
| **预算令牌** | `token_budget`、`cost_budget`、`tool_call_budget`；每次迭代扣减写入 `budget` 事件（或聚合统计）；耗尽时触发 `Waiting`/终止并通知控制端 |
| **看门狗** | Supervisor 周期检查子 thread：若 owner 失联且无热备接管 → 由副本管理器补员/接管；若超过 `time_budget` → 写 `cancel` 并标记 `failed(timeout)` |
| **优先级/抢占** | 策略字段 `priority`：高优任务在节点容量不足时可抢占低优子任务的执行槽（不是抢占线程所有权）；被抢占者进入 `Waiting` 等重新放置 |

### 5.7 Team 协作（store-backed `TeamClient`）

现有 `agentscope-harness/src/agent/team/mod.rs` 定义 `TeamClient`（任务板 + 邮箱），有 `LocalTeamClient`（进程内 versioned CAS）并已预留 `(namespace, team_id)` 寻址与 cursor-based 邮箱。网格中的落地：

- **Team 存储**：`TeamTask` / `TeamMessage` 走一个复制对象（team thread 或由一组副本管理的共享状态机），用现有 `TeamError::Conflict` 语义做乐观并发。
- **任务板**：`TeamTask` 的创建/认领/完成与 thread 的 `delegate` / `signal` 对应：认领 = claim 某任务（可映射到一个子 thread 或一个 worker）。
- **邮箱**：cursor 非破坏式保留（`list_messages` 仍可读历史）；跨节点时 cursor 随成员状态复制。
- **成员**：`TeamMemberInfo` 关联 `node_id` / thread 引用；成员掉线由副本接管。

### 5.8 生命周期、折叠与保留

```mermaid
flowchart LR
  Active["Active / Waiting（owner + 热备 ×K）"] --> Done["Completed"]
  Done --> Collapse["折叠：热备撤回，保留事件链 + 1 份快照"]
  Collapse --> Cold["冷副本（1..2）"]
  Cold --> GC["保留期到期 → 审计归档 + 清理"]
  Done -.->|被再次引用 / 父需要| Rehydrate["再水化：重新招募副本"]
  Rehydrate --> Active
```

- 活跃 thread：owner 1 + 热备 `hot_target`（主 agent 默认 10）+ 若干 warm/cold。
- 完成后：热备撤回（释放执行槽/内存），只留事件链与快照；保留期按策略（`retention`）。
- 被再次引用（父 thread 需要、用户回看、审计）可从快照 rehydrate。
- **折叠必须可逆**：折叠不丢事件/检查点；只降副本数量。
- **子 agent 结果引用大对象**：`payload_ref` 指向对象存储，thread 事件只留引用与摘要；对象存储具备自身耐久性（可选副本/版本化）。

### 5.9 同构性检查表（测试必须覆盖）

| 检查项 | 主 agent | 子 agent |
|---|---|---|
| owner 掉线 → 热备接管 | ✓ | ✓ |
| 优雅迁移 / handoff | ✓ | ✓ |
| 副本补员到 hot_target | ✓（默认 10） | ✓（按策略） |
| 取消级联 | ✓ | ✓ |
| digest 失配自愈 | ✓ | ✓ |
| 交互/HITL 等待后的所有者变更 | ✓ | ✓（子可有自己的交互） |
| 预算耗尽处理 | ✓ | ✓（继承衰减） |
| 折叠与 rehydrate | ✓ | ✓ |

---

## 6. 副本、复制与热备

### 6.1 ReplicaSet 模型

```mermaid
flowchart TB
  subgraph RS["ReplicaSet(thread = main:agent-42)"]
    O["Owner · node-A\nepoch=17 · through=10240"]
    H1["Hot · node-B"]
    H2["Hot · node-C"]
    H3["Hot · node-D"]
    HN["Hot … ×10（跨故障域）"]
    W["Warm · node-X"]
    C["Cold · node-Y（仅快照）"]
  end
  O -->|流式复制 events| H1
  O -->|流式复制 events| H2
  O -->|流式复制 events| H3
  O -->|流式复制 events| HN
  O -->|异步复制| W
  O -.->|按需 snapshot| C
```

**ReplicaSet 字段**（也是目录对象）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `thread_key` | string | 主键 |
| `epoch` | u64 | 最近一次授予的所有权纪元；单调 |
| `owner` | node_id / null | 当前主属（null 表示无人拥有，可被 claim） |
| `hot_target` | u32 | 目标热备数量（主 agent 默认 10） |
| `members[]` | node_id | 副本节点列表 |
| `members[].role` | enum | `owner` / `hot` / `warm` / `cold` / `draining` |
| `members[].through` | u64 | 该副本已应用的最高连续 `seq` |
| `members[].digest` | hex | 该 `through` 处的状态摘要（已校验时） |
| `members[].last_ack_at` | timestamp | 最近确认时间（心跳/续租） |
| `members[].failure_domain` | string | 放置时记录，用于反亲和 |
| `quorum` | u32 | 多数派票数 = floor(R/2)+1（R=成员数）；小 R 时可加 witness |
| `voting_members` | [node_id] | 有权投票与承诺的成员（默认 = 非 draining 成员） |
| `updated_at` | timestamp | 目录记录版本 |

**规则**：

- ReplicaSet 是**目录对象**，不是 thread 事件链的一部分（避免所有权记录自身需要所有权）。其修改通过目录复制 / 副本组多数派写入（见 §6.3、§7.3）；任何节点不得单方面修改 ReplicaSet。
- `owner` 字段是「最近已知的主属」；权威判定始终是 `epoch` + 当前租约（§7）。目录中的 `owner` 用于路由与展示，容错时以更高 `epoch` 为准。
- `members[].through` 是副本状态，由副本自己上报（ack）后写入；owner 不替副本虚报。

### 6.2 副本放置（Placement）

**输入**：

- 候选节点集 = 活跃、未吊销、`capacity` 有余量的节点（来自成员表）；
- 约束：**反亲和**（同一故障域最多 1 个成员；`hot_target=10` 时尽量落在 10 个不同故障域：设备 / 机架 / 可用区 / 云商 / 地域）；
- 能力：是否支持需要的 executor（`acp` / `harness` / `custom`）、模型、工具、沙箱；
- 延迟：到模型网关、到工具/数据源、到当前 owner 的 RTT；
- 地域/合规：`data_scope` 只允许落在指定地域/云商；
- 成本与预算：优先级（spot/on-demand）、FleetGrant 的预算；
- 均衡：`node` 上的负载（owner thread 数、热备内存、executor 槽）不超过水位。

**算法要点**（伪码）：

```text
place(thread, need_roles, policy):
  candidates = fleet.nodes.filter(active & not_revoked & capacity_ok & capability_ok
                                  & scope_ok & not already member)
  # 1. 反亲和优先：先选不同 failure_domain
  ordered = candidates.sort_by(score)   # score 含延迟、负载、成本、地域偏好
  picked = []
  seen_domains = set(members.failure_domain)
  for n in ordered:
     if n.failure_domain in seen_domains and domain_count(seen_domains) < need:
        continue        # 优先不同域
     picked.push(n); seen_domains.add(n.failure_domain)
     if picked.len == need: break
  if picked.len < need:       # 域不够 → 放宽反亲和，但记录降级里程碑
     fill_remaining_from(ordered, picked, need)
  return picked
```

**再均衡**：当节点离开/吊销/水位越界时，副本管理器触发补员；新节点的放置同样走以上流程。增加节点时不需要「搬迁」已有副本（避免不必要的数据移动）；仅补员时会按一致性哈希偏好就近选域。

**一致性哈希**（用于「新增节点时尽量少搬」）：`ring = hash(node_id)`；thread → 首个 R 个健康节点（可作为 owner 候选集与 hot 候选池的默认排序）；放置仍以约束与负载水位为最终决定（哈希是偏好项不是硬约束）。

### 6.3 复制协议

**角色**：owner 是唯一写者；副本只做「按 `seq` 顺序应用」。

**消息**（节点间内部协议，传输走 mesh 的 QUIC/WSS 或 `durable-http` 的 HTTP/SSE 等价物）：

| 消息 | 方向 | 内容 |
|---|---|---|
| `REPL_APPEND` | owner → replica | `thread, epoch, from_seq, events[], head_seq, digest_at_head?` |
| `REPL_ACK` | replica → owner | `thread, epoch, through, digest`（已应用到 `through`） |
| `REPL_PULL` | replica → owner | `thread, from_seq`（副本落后/重连时的反向拉取；主人只作为「事件源」响应） |
| `REPL_SNAPSHOT_OFFER` / `REPL_SNAPSHOT_GET` | 任意 → 任意 | `thread, covers_seq, blob_ref, digest`（冷备/种子灌入用） |
| `REPL_JOIN` / `REPL_LEAVE` | 目录协调 | 成员变更（经副本组多数派接受） |

**应用规则**（幂等与安全）：

1. 副本按 `seq` 严格递增应用；`seq <= through` 的重复帧直接丢弃（幂等）。
2. 任何帧携带 `epoch`；副本只接受**当前已知 epoch**（或更高且经仲裁确认的）的写入；旧 epoch 帧丢弃并上报 `fenced` 给目录。
3. `through` 只报告连续已应用的前缀（洞不前行）；拉取可填补洞。
4. 副本应用后核对 digest（见 §6.8）；失配 → 停止晋升、上报 `digest_mismatch`，进入重建。
5. 流控：owner 对每个副本维护有界队列；慢副本丢弃流式帧只保 « checkpoint + tail »，由副本 `REPL_PULL` 补齐（与 `session_push` 的 fail-open 一致：帧是加速器，事件页是真相）。
6. 快照（`REPL_SNAPSHOT_*`）用于冷备与种子；`covers_seq` 之前的帧不再重传；快照后必须接 `from_seq = covers_seq+1` 的增量。

**复制拓扑**：默认 owner→all 直连（R 通常 3–10，可接受）。大规模时允许「fanout 树」（owner→一组 relay→其余），但**ack 必须来自每个最终副本**（或按提交策略要求的 quorum），relay 不得代替副本 ack。

### 6.4 提交策略（Commit Policy）

两类事件的提交语义：

| 类别 | 本地写 | 复制 | 客户端可见 |
|---|---|---|---|
| **流式事件**（`message/delta` 类、工具请求中间态等） | WAL/本地 commit | 异步推送（fail-open，可丢帧） | 可立即经 SSE/ACP 推送 |
| **边界事件**（`iteration_end` + `state/checkpoint`、`handoff`、`delegate`） | 本地 commit | **必须达到 quorum 持久确认** | 在 quorum 达成后向客户端确认 / 向副本 group 确认 |

规则：

- **quorum 定义**：`floor(|voting_members|/2) + 1`；`hot_target=10` 时为 6（含 owner 自身）。若 R=1 → quorum=1；R=2 → 需 witness 或改为 3 成员（见 §7.3）。
- **未达 quorum 的边界事件**：owner 不得将其视为「已闭合迭代」去向模型继续下一轮（避免在可丢失的状态上前进）；应等待、重试或降级（→ 进入只读/暂停，告警）。
- **流式丢帧不影响安全**：接管者从「最近 quorum 确认的 checkpoint」恢复；未确认的流式事件若在多数派处存在也一并纳入服务（`through` 最高者优先），否则丢弃重算。
- **性能取舍**：quorum 模型下若 R=10 全部同步 ack，延迟会很高；采用「quorum 最小集合」：只要任意 6 个 ack 即确认（其余异步追平），且 quorum 成员应优先选低延迟节点（由放置控制）。
- **与现有 durable 语义衔接**：现有 `iteration_end` 之前可选的本地 commit 语义保持不变（单机模式 quorum=1 等价）；网格模式在策略里开启「boundary quorum commit」。

### 6.5 热备（Hot Standby）定义与预热内容

**热备 = 可以立即接管的副本**。它必须同时满足：

1. **日志追平**：`through == owner.head`（或在允许的滞后窗口内，例如 ≤ 1 帧）且连续无洞；
2. **状态可物化**：已把 `through` 处的事件投影/检查点加载进内存（与 owner 相同的状态投影视图）；
3. **执行器预热**：已按 thread 的策略实例化/预绑执行器（`AcpAgentExecutor` 的 peer 会话配置、`HarnessAdapter` 的工具绑定、模型配置引用、沙箱规格），拿到租约后可立刻开始下一步；
4. **digest 校验通过**：其 `through` 处的 digest 与 owner 一致（§6.8）；
5. **容量预留**：节点为该 thread 预留了执行槽（memory/CPU/concurrency slot），不因突发调度被抢占；
6. **心跳新鲜**：`last_ack_at` 在新鲜窗口内（建议 ≤ 2×心跳周期）。

**热备的预热内容清单**：

| 项 | 说明 | 备注 |
|---|---|---|
| 状态投影 | `messages` / `tools` / `checkpoint` 的投影（从事件链重建） | 复用现有 `journal::views` 投影 |
| 执行器 | ACP agent 的 peer 配置或已启动的子进程（策略：`eager` 预热 / `lazy`） | 子进程启动成本高时可 `eager` |
| 工具绑定 | `ToolBinding` / `ToolCatalog`（内网/本地工具可达性已预检） | 跨节点工具差异由放置能力标签保证 |
| 模型配置 | 模型引用（凭据用本地短时令牌解析，不复制明文） | 见 §11.4 |
| 交互状态 | 未决 `interaction` 的展示/应答通道 | 客户端控制端由接入面路由 |
| 租约准备 | 已缓存 « 谁是当前 epoch» 与仲裁成员信息 | 接管只差投票 |

**分级（策略可调）**：`hot_target` 可设置为全部 Hot（重内存）、或「N Hot + M Warm」（快速接管但需预热执行器，接管延迟 + 数百 ms 至数秒）。主 agent 推理循环默认 **10 Hot**。

### 6.6 副本管理器（Replica Manager）

每个 thread 有一个逻辑上的副本管理器（实现上可在 owner 上与各副本上各跑一份「提议 + 执行」，或以 thread 目录记录驱动）。

**周期动作**（例如每 500ms–1s，与心跳/复制 ack 对齐）：

```text
every tick:
  rs = directory.get(thread)
  hot = rs.members.filter(m => m.role == hot && m.through == rs.head && fresh(m) && digest_ok(m))
  if hot.count < rs.hot_target:
     need = rs.hot_target - hot.count
     candidates = placement(thread, need, avoid = existing members)
     for n in candidates:
        propose(add replica n, role=seeding)    # 经目录/多数派写入
        seed(n, snapshot + tail) → verify digest → promote hot
  if hot.count > rs.hot_target:
     demote(lowest-scoring hot)                 # 降为 warm/cold，不删日志
  if a member is stale beyond degraded_window:
     mark suspect → (if replica) move to warm/cold → 补员
  if member revoked / draining:
     remove from voting set → 补员 → 可安排该成员退出
```

**健康判定**：`through` 追平 + digest 校验 + 心跳新鲜；任何一项失败不计数。
**防抖**：`degraded_window`（如 3 个心跳周期）后才降级；补员有最小间隔；`hot_target` 调整有上下限（策略）。
**谁执行**：owner 运行「主副本管理器」；各副本上报自身 `through/digest/健康`。若 owner 掉线，新 owner 接管后继续该循环（管理器无自身持久状态，全部信息来自目录与 ack）。
**与仲裁的关系**：管理器只**提议**成员变更；加入/移除成员需要副本组多数派接受（§7.3），避免单方篡改。

### 6.7 `hot_target=10` 的语义与成本模型

- **默认值**：主 agent 推理循环 `hot_target = 10`（由 §1.3 G1/I13 约束），可按资源调节（策略：`hot_target ∈ [1, N_max]`）。
- **热备不是副本总数**：副本组总成员可 > hot_target（含 warm/cold），但「可在 τ 内接管的热备」至少 `hot_target`。
- **成本**（每个热备）：状态投影内存 + 执行器槽（若 eager：子进程/会话占内存）+ 一份日志/快照的存储 + 复制带宽。≈ `hot_target × (S + E)`；可按需把多数热备设为「Warm + lazy executor」以降低成本（但要保证接管时间预算，见 §14）。
- **为何是 10**：容忍任意失败域大量同时失效（需丢掉 6 个以上才丢多数派）；用户要求的下限，策略可提高。
- **与预算/容量冲突**：若可用节点/容量不足，不得静默降低；应（a）从 Fleet 招募（§9），（b）告警，（c）在策略允许时按 `min_hot_target` 降级并记录。

### 6.8 一致性校验与自愈

| 检查 | 怎么做 | 失败处理 |
|---|---|---|
| **逐事件** | `seq` 连续 + 事件内容哈希（可选） | 洞 → 拉取；重复 → 丢弃 |
| **检查点 digest** | `digest(state at seq)` 与 owner 记录比 | 不等 → 不从该副本晋升/接管；触发重建 |
| **快照 digest** | 快照 blob 的 digest 与检查点记录比 | 不等 → 丢弃快照，从事件链重建 |
| **投影一致性** | 用事件链重新回放（`replay_views`）得到状态，再算 digest | 不等 → 走「丢弃快照从 0 重建」自愈路径（已存在） |
| **接管前** | 候选必须校验 digest 与最新 checkpoint 一致，否则先补/重建 | 不满足 → 不授予 epoch |

**自愈原则**：事件链是真相，快照/检查点只是加速；**任何校验失败都回退到「从事件链重放」**，绝不「相信快照」。这延续现有 `views.rs::replay_seeded` 的自愈设计。

### 6.9 快照、日志压缩与清理

- **快照策略**：保留最近一份「可接管快照」（`covers_seq` 与 `digest`）+ 其后的连续事件；更早的历史按策略压缩（保留审计摘要/归档）。
- **快照编码**：按 `DURABLE_INFORMATION_MODEL_TRACKER.md` 的分层（I/P 帧模型、原子帧、单调序号）演进；接口上本文只要求「`covers_seq` + `digest` + 可独立恢复」。
- **日志清理**：仅当（a）存在覆盖旧 `seq` 的快照且各副本已追平，或（b）thread 已 `Collapsed`/`Completed` 且过保留期；清理必须经复制记录（不静默删）。
- **对象存储**：大快照/大工具结果可存对象存储（现有 `durable-objects` / oss/cos 扩展），thread 日志仅存引用；引用需校验 digest 与生命周期。

---

## 7. 所有权：租约、epoch、仲裁与 fencing

> 本章是 TI-3（唯一写权）的完整规范。任何实现偏差都属于 P0。

### 7.1 租约（Lease）模型

| 字段 | 说明 |
|---|---|
| `thread_key` | 被授予的线程 |
| `owner` | `node_id`（而非进程名或字符串） |
| `epoch` | 此次授予的纪元 |
| `granted_at` / `expires_at` | **按仲裁方视角的时间**；节点的本地时钟不作为判定依据 |
| `ttl` | 租期（默认 5s，可配；下限须容忍一次网络往返） |
| `renew_count` | 调试/可观测 |

**规则**：

1. **授予**：候选向副本组多数派请求；多数派成员各自承诺（promise）后，候选取到多数承诺即成为 owner，并把 `Lease` 记录写入目录。
2. **续租**：owner 周期性（建议 `ttl/3`）向成员续租（`RENEW(thread, epoch, new_expiry)`）；成员对其已承诺的 epoch 续期。只要多数派愿意续租，所有权持续。
3. **过期**：成员在自己的时钟超过 `expires_at` 后可自由承诺更高 epoch 的其他候选；无需等待旧 owner。
4. **时钟**：成员使用自身单调时钟 + 可接受的时钟偏差；到期判定由**每个投票成员**各自做出，候选向它们要票时对每个成员询问「是否可把租约给我」——不依赖单一全局时钟。
5. **续租失败**：owner 发现多数派不再承诺 → 主动放弃（不得继续提交），并可回调到 `draining`。
6. **不持有租约不得提交**：任何事件提交都必须附带 `(epoch, lease_id)`；存储层校验（见 §7.2）。

### 7.2 Epoch 与 Fencing

- **epoch 单调**：每个 thread 的 epoch 由授予协议产生（§7.3），只增不减，不重用。
- **写入带 epoch**：客户端（owner 运行时）的每个写入（append events / checkpoint / snapshot 指针）必须携带 `epoch`。
- **存储层强制**：`SessionBackend` 的写路径必须校验「写入的 epoch == 该 thread 当前已知的最大 epoch」。小于 → 拒绝 `Fenced(epoch, current)`；大于 → 说明本节点落后，拒绝并触发重新同步。
  - *现有状态*：当前 `claim(thread, owner, ttl)` 与写入路径尚无 epoch 概念，`runtime` claim 也没有校验 `capabilities.state_version`。**M3 必须补上**；在此之前，网格模式不得启用。
- **旧 owner 复活**：恢复后发现自己持有的 epoch < 当前目录 epoch → 只能以副本身份 `REPL_PULL` 追平；任何写入都会被拒。
- **fencing token 传递**：epoch 应随事件信封持久化（`actor_epoch` 或目录记录），便于审计「谁在什么 epoch 写了什么」。
- **与工具副作用的关系**：fencing 阻止旧 owner 写日志；但旧 owner 可能仍在执行工具。工具执行必须带 `lease/epoch` 守卫（现有 adapter 的 heartbeat/cancel 守卫），并在提交结果时再次校验 epoch（被 fence 则丢弃结果并记录 `recovered` 事件）。

### 7.3 仲裁协议（Quorum Ownership）

**投票集合（voting set）**：默认 = ReplicaSet 的成员（排除 `draining`/已撤销）；可额外加 witness 节点（无状态、只投票）。**多数派** = `floor(|voting|/2)+1`。

**成员状态**（每个成员本地持久化）：`last_promised_epoch`、`promised_to`（候选）、`lease_expiry`、`vote_log`。

**授予协议（伪码，单轮 Promise→授予 的简化）**：

```text
# Candidate（当前副本，through 最高者优先）
candidate(thread):
  observed = max_epoch_seen(thread)        # 来自目录/其他节点/本地
  e = observed + 1
  ensure local_log_complete_or_fetch()     # 补齐到 head（或至少到可校验点）
  votes = []
  for member in voting_set:
     reply = member.promise(thread, e, candidate_id)
     if reply.granted: votes.push(member)
     if votes.len >= quorum: break
  if votes.len >= quorum:
     write_directory_lease(thread, owner=candidate, epoch=e, expires_at=now+ttl)
     ensure_once_local(thread, e)           # 存储层确认 epoch>=e
  else:
     retry_later_with(e)                    # e 保持或 ++（不重用已被 promise 的 epoch 给不同候选）

# Member 的 promise（本地原子）:
def promise(thread, e, candidate):
  if revoked(self): return denied
  if e < last_promised_epoch: return denied(too_old)
  if e == last_promised_epoch and promised_to != candidate: return denied(other_candidate)
  if e == last_promised_epoch and lease_still_valid(self, thread): return denied(lease_active)  # 可选：允许同候选续租
  last_promised_epoch = e; promised_to = candidate
  persist()
  return granted
```

**关键安全性质（quorum intersection）**：任意两个多数派必有交集；成员对同一 epoch 只承诺给一个候选（且记住 `last_promised_epoch`，不再对更小 epoch 承诺）。因此：

- 同一 epoch 不可能有两个候选同时获得多数派；
- 一个更高 epoch 要获得多数派，必要经过至少一个「曾承诺低 epoch」的成员，且其 `lease_expiry` 已过或它已不续租低 epoch —— 故高 epoch 的授予意味着低 owner 已不再持有有效续约多数（无论它是否活着）。

**边界情形**：

| 情形 | 处理 |
|---|---|
| R=1 | quorum=1，退化为单机（仍走存储层 epoch 校验） |
| R=2 | 必须引入 witness（1 个无状态投票者）→ 实际 3 票，quorum=2 |
| R 偶数 | quorum = R/2+1（避免 1 死锁；2 死锁可用 witness） |
| witness | 不存日志，只持久化 `last_promised_epoch`；可部署在独立故障域 |
| 成员集合变更 | 需以「旧投票集合的多数派」确认变更（防止偷偷改票集） |

**与复制的区分**：仲裁投票 ≠ 日志复制；成员可以「投票但尚未复制到最新」，此时它不应成为热备，但可以参与保证唯一性的仲裁（前提是它满足 §6.1 的成员资格与「知道」当前 epoch）。

### 7.4 Claim、接管与候选选择

**候选选择**（决定谁去申请）：

1. 目录里 role=hot 且 `through == head` 的成员优先；
2. 取 `through` 最高者（平局：按 `(failure_domain 多样性, 负载, node_id)` 排序）；
3. 校验 digest（与最近 checkpoint 一致）→ 不一致则先重建，不参选；
4. 预热执行器就绪（若为 `eager`）；
5. 通知其他候选「不参选」（避免同时抢票浪费；即使同时抢，由 promise 保证最多一个成功）。

**授予后**：候选写目录 `Lease`、通知其他成员成为副本、启动恢复流程（§7.5）；随后立即启动补员（若本次死亡导致 hot 不足）。

### 7.5 故障接管时序（含自动补员）

```mermaid
sequenceDiagram
  autonumber
  participant UI as ACP Front（控制端）
  participant O as Owner node-A（epoch k）
  participant Q as 投票集合（多数派）
  participant S1 as 热备 node-B（through 最高）
  participant S2 as 热备 node-C
  participant NEW as 新节点 node-N（补员）

  UI->>O: prompt（已路由）
  loop 推理迭代
    O->>O: commit 事件 + iteration_end
    O->>S1: REPL_APPEND
    O->>S2: REPL_APPEND
    S1-->>O: REPL_ACK(through, digest)
    S2-->>O: REPL_ACK(through, digest)
  end
  Note over O: 掉线（断电/进程死/网络断）
  Note over Q: 对成员而言租约过期（各自单调时钟）
  S1->>Q: PROMISE(epoch k+1, candidate=S1)
  Q-->>S1: majority granted
  S1->>S1: 写目录 Lease(owner=S1, epoch=k+1)
  S1->>S1: 校验 digest；必要时补齐；恢复未决工具调用
  S1-->>UI: 续流（从最后 ack 的游标起）
  S1->>S2: 通知「新 owner」+ 目录更新
  S1->>NEW: 发现 hot=9 < 10 → 放置请求 → seed(snapshot+tail)
  NEW->>NEW: 校验 digest → 晋升 Hot
```

**接管时间分解（默认值）**：

| 阶段 | 预算 |
|---|---|
| 故障检测（租约过期） | ≤ TTL（默认 5s） |
| Promise 投票（一轮） | 1 RTT（局域网/同云 < 10ms；跨地域 < 200ms） |
| 写目录 + 目录传播 | 1 RTT |
| 补齐缺口（若有） | 视滞后（热备通常 0） |
| 恢复结算（reconcile） | 毫秒–秒级（依 adapter） |
| 执行器就绪（hot 已预热） | ≈ 0（eager）或数百 ms（lazy） |

### 7.6 优雅转移（handoff / park）

**目标**：主动把所有权从 A 转到 B（负载均衡、维护、地区迁移、用户指定），**不丢事件、不重放**（若在安全点）。

**流程**：

```mermaid
sequenceDiagram
  autonumber
  participant A as Owner（epoch k）
  participant B as 目标热备（through == head）
  participant Q as 投票集合
  participant UI as 接入面

  A->>A: 到达安全点（iteration_end 已 quorum / 工具步骤之间）
  A->>B: REQUEST_HANDOFF（epoch k+1, 目标=B）
  B->>B: 确认 through==head 且 digest 一致
  B->>Q: PROMISE(epoch k+1)
  Q-->>B: majority granted
  B->>B: 写目录 Lease(owner=B, epoch=k+1)
  B-->>A: HANDOFF_ACK（epoch k+1 生效）
  A->>A: 立即停止提交（降为 Hot，epoch k 被 fence）
  B->>UI: 事件续流（同游标）
```

**规则**：

- 安全点 **MUST** 是「没有未决的新提交」的时刻：`iteration_end` 已 quorum 确认，或两次工具调用之间；若在工具执行中途收到 handoff，A 应先完成当前工具结算或按恢复协议中止（写 `handoff_deferred` 事件），撤销本次提议。
- **必须**先由 B 取得 epoch k+1（多数派），A 才能停止——否则出现空窗。
- A 收到 `HANDOFF_ACK` 后不得再提交；任何在途写入携带 epoch k 被存储拒绝。
- **失败回滚**：B 取不到多数派 → A 继续持有租约（若租约未过期）或按 §7.4 竞选。
- **park 语义**：`handoff` 之前可先写一条 `park`（进入 `Waiting`、释放租约但不改变语义）用于「暂停迁移」；`handoff` 是带着新 owner 的 park。

### 7.7 自主迁移策略（Migration Policy）

触发信号与评分（可配置权重）：

| 信号 | 方向 | 例子 |
|---|---|---|
| 负载/排队延迟 | 从高到低 | owner 节点 executor 排队 > 阈值 |
| 电量/散热/资源 | 从低到高 | 用户设备电池 < 20% |
| 网络质量 | 从差到好 | 到模型/工具的 RTT、丢包 |
| 维护/退场 | 从 draining 到正常 | 节点标记 `draining` |
| 用户指定 | 强制 | 控制面板「迁移到…」/「pin 在此」 |
| 地域/合规变化 | 策略驱动 | data_scope 变更 → 目标必须在允许地域 |
| 成本 | 从贵到便宜 | spot 实例回收前 |

**规则**：

- 迁移只发生在**安全点**（同 §7.6）；迁移期间不得损坏当前推理循环。
- **防震荡**：迁移后冷却期（如 60s）；同一 thread 迁移频率上限；评分平滑（滑动窗口）。
- **抢占**：默认不抢占活跃 thread 的所有权；仅当高优先级/故障接管时发生；被抢占者降为副本。
- **pin**：用户可 pin 线程到节点/地域（策略记录在 thread policy），pin 期间自主迁移需策略许可。
- **可观测**：每次自动迁移写 `audit` 事件（`actor=policy`，记录评分与目标）。

### 7.8 Split-Brain 与异常分析

| 异常 | 分析 | 防护 |
|---|---|---|
| 网络分区（A 与其余隔离） | A 无法得到多数派续租 → 在 `ttl` 后失去写权；分区内的 A 即使继续运行，写入被 fence；其余多数派授予新 epoch 继续 | 租约 + 多数派 + epoch fencing（§7.2、§7.3） |
| 旧 owner 假死复活 | 其 epoch 已落后；存储拒写；只能 `REPL_PULL` 追平 | 存储层 epoch 校验（必须实现） |
| 两个候选同时竞选 | 同 epoch 的多数派承诺互斥（成员对同 epoch 只承诺给一个候选）；高 epoch 需要至少一个已承诺低 epoch 的成员过期后改口 | promise 规则 + 单调 epoch |
| 时钟偏移 | 租约到期判定由每个成员各自用单调时钟做，候选汇总票；不依赖单一全局时钟 | 成员本地单调时钟；建议 NTP/授时但非必需 |
| 多数派永久丢失（灾难） | 无法授予新 epoch → 系统封写；读/附着仍可用；等待节点恢复或控制面介入（恢复节点/提升 witness） | fail-closed（I14）；告警；FleetGrant 扩容 |
| 恶意节点冒充 owner | 需要有效 NodeCert + 多数派承诺 | 证书链 + 投票鉴权（§8、§11） |
| 复制被截断/重放 | `seq` 单调、帧带 epoch、幂等应用；重放旧帧被丢弃 | 复制规则（§6.3） |
| ReplicaSet 被篡改 | 成员变更需旧投票集合多数派确认；目录记录带签名/epoch | 目录变更协议（§6.1、§7.3） |

### 7.9 正确性论证（Safety / Liveness 概要）

**Safety（不变量 I1–I2）**：

- 设某时刻存在 owner A（epoch e）。A 必持有多数派对 e 的承诺。若另一节点 B 获得 epoch e'>e 的多数派承诺，则 B 的多数派与 A 的多数派交集非空 → 存在成员 m 先承诺了 e 又承诺了 e'；由 promise 规则，m 只在（i）e 的租期对其已过期 且（ii）未见过更高 epoch 时才能承诺 e' → 在 m 的视角，A 的续约已失效至少一个租期。且 A 之后任何写入带 e 会被 m/存储层拒绝（fencing）→ 不会出现两个 epoch 同时被接受。**当且仅当实现满足「存储层强制 epoch 校验」与「成员持久化 promise」时成立。**
- **需要补充的证明**：存储层校验在单机（quorum=1）下也能防旧 owner；在网格下由各副本本地校验 + 目录协调双重保证。建议在 `docs/rust/formal-verification` 增加 `LeaseEpoch.tla` 与 `QuorumOwnership.tla` 模型。

**Liveness（接管/推理继续）**：

- 前提：多数派存活且最终可通信、至少一个候选副本持有足够新的状态、策略允许。则：租约在 `ttl` 后过期 → 最高 `through` 者获得多数派 → 恢复并继续。
- 热点/大规模下的活性：因所有权按 thread 分片且彼此无锁，一个 thread 的仲裁不阻塞其他；候选选择避免惊群（先声明再竞选）。
- 活性失败模式：无多数派（分区/灾难/投票集过小）→ 封写 (I14) 且告警；候选不足（无 hot）→ 补员后重试。

**恢复正确性**：

- 恢复仅依赖「事件链 + 检查点 + 策略」。检查点的 digest 校验保证不基于坏状态前进；回放/重建路径（`replay_views`）保证可以从更早检查点恢复。
- 未决工具调用按 §5.3 的结算规则处理；「已提交但未确认」的迭代回退到最近 quorum 检查点重跑（无副作用）。

**验证计划**：每个性质对应形式化模型或故障注入测试（见 §16 的验收矩阵）。

---

## 8. 节点网格（Mesh）

> Mesh 层把「一堆独立设备」变成「一张可以把多节点当单存储用的网」：身份、发现、连接、成员、复制传输、仲裁投票、路由与推送。它不解释事件内容。

### 8.1 节点身份与证书

| 项 | 设计 |
|---|---|
| 密钥对 | 每节点生成 Ed25519 密钥对；私钥存于本地密钥存储（OS keystore / TPM / 文件权限受限） |
| `node_id` | 公钥指纹：`node_` + base32(sha256(pubkey))[..20]；不可变 |
| NodeCert | `{term, node_pub, issuer, scope(capabilities/regions), not_before, not_after, serial}`；由 Controller Root 或受限委派证书签发（XRFC 风格链式签名） |
| 吊销（CRL） | 已吊销 `serial` 列表作为复制账本条目传播；节点间握手时检查；被吊销节点拒绝一切 `CLAIM/投票/复制` |
| 轮换 | 到期前自动重新签发（用当前证书私钥申请 + 控制根验证）；旧证书过期后退出投票集 |
| 设备丢失 | 用户从控制面吊销设备 → CRL 传播；设备上的进程立即失去写权与投票权 |

### 8.2 入网流程（Enrollment）

入网是**准入制**：默认拒绝一切未认证的「新节点」。

```mermaid
sequenceDiagram
  autonumber
  participant C as Controller（用户）
  participant F as Fleet Agent（现有节点）
  participant P as 候选设备
  participant M as Mesh（成员/gossip）

  C->>F: 签发 FleetGrant（scope/max_nodes/budget/ttl）
  F->>P: 发现候选 → 分发 一次性引导令牌 + 签名镜像
  P->>P: 启动 node-init（镜像校验、设备认证 TPM/TEE/主机 key）
  P->>F: 提交：引导令牌 + 公钥 + 认证证明 + 能力清单
  F->>F: 验签 FleetGrant、验令牌、验认证、查预算/规模上限
  F->>P: 签发 NodeCert（scope/ttl）
  P->>M: 加入 gossip（用 NodeCert 握手）
  M->>M: 成员表更新（node_id, endpoints, capacity, failure_domain）
  F->>M: 将节点标为 Available
  M->>P: 后续由放置与副本管理器调度（灌状态 → 成为副本/热备）
```

**引导令牌**：一次性、短 TTL、绑定 FleetGrant `grant_id` 与 scope（例：只能入网为「hot 候选」/只能入网为「worker-only」）；使用后作废，重放被拒。

**设备认证（Attestation）**：

- 优先：TPM/SEV/SGX 等硬件根证明（证明运行的是签名镜像）；
- 降级：主机密钥 + 安全启动/镜像哈希白名单（策略需明示警告）；
- 最低：仅限用户自有设备（通过配对码/二维码确认）；
- **认证级别**记录在成员表，作为放置（尤其主 agent 热备）的筛选条件。

**加入后的初始能力**：节点默认只作为 `worker-only` 或不参与投票；被指定为某 thread 副本后才进入 `voting_set`（且需满足认证级别）。

### 8.3 发现（Discovery）

| 途径 | 用途 |
|---|---|
| 手动配置（地址/配对码） | 小规模、家庭、首次引导 |
| 局域网 mDNS / LAN 宣告 | 同一网络设备自动互相发现（需用户授权开启） |
| Rendezvous 服务（轻量目录/中继） | 跨 NAT、跨网络的「活地址」交换（不存状态，只做寻址/中继） |
| Gossip（成员表传播） | 已入网节点的 endpoints/能力/故障域传播 |
| 云端/边缘 API | 由 FleetGrant 授权的供给适配器列出可创建/可领养的实例 |
| 供应链市场（可选） | 受控的「清洁沙箱」供应方，产物一次性 TTL |

发现结果只是「候选」；**入网必须完成 §8.2 准入**。

### 8.4 成员与故障检测

- **Gossip / SWIM 风格**：周期 ping、间接探测、`suspect`/`dead` 状态；成员表（node_id, endpoints, 能力, 容量, 故障域, 版本）最终一致。
- **状态**：`Alive / Suspect / Dead / Draining / Revoked`；只有 `Alive` 可参与新的投票与复制。
- **故障检测与租约解耦**：gossip 的 `suspect` 只影响放置与补员判断；所有权变更只由 §7.3 的租约/投票决定（不因 gossip 误报而抢主）。
- **反熵**：gossip 带版本向量/递增代号；节点重启后重新同步成员表与目录引用。
- **分片避免全局 gossip**：节点数大时按区域/分片局部 gossip + 控制面聚合（细节留作扩展，不阻塞首批实现）。

### 8.5 传输层

| 项 | 设计 |
|---|---|
| 默认 | QUIC（双向 TLS，NodeCert 身份）或 HTTPS+WSS；两者至少实现其一，接口抽象为 `MeshTransport` |
| 加密 | TLS 1.3；端到端消息签名（事件帧由 owner 签名/或传输层身份即足够；应要求事件信封带 `actor` 与 `epoch`） |
| 帧格式 | 长度前缀二进制（首选）或 JSON-RPC over WS（调试/兼容）；内部协议版本号在握手时协商 |
| 背压 | 每连接有界队列；慢订阅者丢帧 → 由 `REPL_PULL` / 事件页拉取修复（同 `session_push` 语义） |
| 重连 | 指数退避 + jitter；带 cursor/through 重连以继续 |
| NAT | 打洞优先；失败则中继（任意可达节点可当 relay；中继只见密文） |
| 中继 | 无状态转发（不持有 thread 状态）；必要时可承载 SSE 长连接；可部署在任何节点/独立入口 |
| 连接数 | 只与副本组内节点、投票成员、目录邻居、中继保持连接；不做全连接 |

### 8.6 节点间协议面（Message Catalog）

| 类别 | 消息 | 说明 |
|---|---|---|
| **复制** | `REPL_APPEND` / `REPL_ACK` / `REPL_PULL` / `REPL_SNAPSHOT_GET` | §6.3 |
| **仲裁** | `PROMISE(thread, epoch, candidate)` → `GRANTED/DENIED(reason)`；`RENEW(thread, epoch, expires_at)`；`LEASE_INFO(thread)` | §7.3 |
| **目录** | `DIR_GET(thread/session)` / `DIR_UPD`（带版本/签名）/ `DIR_SYNC` | SessionDirectory、ReplicaSet 变更 |
| **成员** | `GOSSIP`、`PING/PONG`、`JOIN`、`LEAVE`、`DRAIN`、`REVOKE` | §8.4 |
| **转发** | `ACP_FRAME(session, frame, cursor)` / `ACP_ACK` | ACP Front 跨节点转发到 owner；支持续流 |
| **唤醒/推送** | `WAKEUP(thread, reason)` / `SESSION_PUSH(session, through, repair)` | §8.7 |
| **控制** | `HANDOFF_REQUEST/ACK`、`CANCEL_SIGNAL`、`BUDGET_NOTIFY`、`AUDIT_APPEND` | §7.6、§5.6 |
| **发现/供给** | `PROBE`、`ENROLL_REQUEST`、`CERT_ISSUE`、`REVOKE` | §8.2、§9 |

> 实现提示：现有 `significant durable-http` 的 `DurableService` + `sse.rs` 可作为初代传输（HTTP 提交、事件页、SSE 续流），仲裁/复制可用同属的 REST+WS 实现；后续再替换为 QUIC 原生帧（对外接口不变）。

### 8.7 唤醒与推送

- 现有 `Wakeups`（`LocalWakeups`）与 `SessionEventPush`（`LocalSessionEventPush`）是进程内的。网格中：
  - **唤醒**：`WAKEUP(thread, reason)` 经 mesh 广播给相关副本/投票成员（只需尽力）；失败回落定时扫描（现有 `ResidentRunner` 语义：唤醒只是缩短等待）。
  - **会话事件推送**：订阅者（ACP Front、SSE 客户端）拿到的是「`through` 前进了」这一帧（`CommittedLog{through, repair}` 语义）；帧丢了读者按 cursor 重读——**永不丢事件**。
- 推送消息**不携带权威状态**；权威永远在事件链里（与 `session_push.rs` 注释的原子化一致）。
- 推送通道安全：同连接鉴权（NodeCert）；客户端侧经 ACP Front（用户会话认证）。

### 8.8 目录、路由与一致性哈希

- **SessionDirectory**：`acp_session_id → {thread_key, owner_hint, replica_set_ref, control_attachment}`；可最终一致，查询时回源 thread 目录确认 owner/epoch。
- **路由查找**（ACP Front 如何找到 owner）：
  1. 本地缓存（带 `epoch/updated_at`）；
  2. 向任一可用节点 `DIR_GET(thread)`；
  3. 回源：向 owner 候选节点转发，被转发方若已非 owner 则返回 `redirect(owner_hint, epoch)` → 重试；
  4. 若暂时无 owner（正在接管）：进入等待/重试状态，把请求缓存到接管完成后处理（不丢）。
- **分片**：`thread_key → shard = hash(thread_key) mod S`；每个 shard 有自己的副本组/投票集合；目录与放置按 shard 局部化，避免全局表。
- **目录一致性**：目录记录以「副本组多数派确认」为准；查询读缓存可能过期，因此客户端/转发必须容忍 `redirect`。

---

## 9. 舰队与自我复制（Fleet）

### 9.1 FleetGrant（用户签名的扩节点授权）

| 字段 | 说明 |
|---|---|
| `grant_id` | 唯一 id |
| `issuer` | Controller Root（或经其委派的控制者） |
| `scope` | 允许的节点来源/类型（自有设备 / 指定云商与区域 / 边缘类型 / 沙箱）、允许的能力（角色：hot / worker / relay）、最大认证级别要求 |
| `max_nodes` | 同时允许的活跃节点总数上限（硬上限） |
| `budget` | 计费上限（云实例时长/流量的预算令牌） |
| `ttl` | 有效期；到期自动作废（可续签需新签名） |
| `nonce` / `sig` | 防重放与签名 |
| `revoked_at` | 可由用户注销 |

**语义**：智能体只能在 `FleetGrant` 的 `scope × max_nodes × budget × ttl` 内扩充舰队；超出即拒（写审计）。

### 9.2 节点供给来源（Fleet Sources）

| 来源 | 取得方式 | 备注 |
|---|---|---|
| 用户自有设备 | 配对码 / 一次性令牌 | 需要开机/授权 |
| 云实例 / 边缘实例 | 供给适配器（provider API + FleetGrant 中的 scope） | 镜像必须签名；启动即 `node-init` |
| 临时沙箱 / 函数沙箱 | 一次性实例，TTL 短 | 只适合 worker-only（无持久存储） |
| 局域网「清洁设备」宣告 | mDNS/宣告 + 用户授权 token | 入网仍需认证 |
| 中继/入口节点 | 任意活跃节点可兼任 | 无状态、可被攻击的风险面需隔离 |

**供给适配器接口**（`Provisioner`）：`discover_candidates(scope) → list`、`provision(candidate, image) → node`、`destroy(node)`；所有动作写入审计。

### 9.3 自我复制管线（Self-Replication Pipeline）

```mermaid
flowchart LR
  D["Discover\n候选设备/实例"] --> G{"FleetGrant 校验\nscope / max_nodes / budget / ttl"}
  G -->|"拒绝"| A(审计 + 告警)
  G -->|"允许"| P["Provision\n签名镜像 + 一次性引导令牌"]
  P --> AT["Attest\n设备认证 + 镜像校验"]
  AT -->|"失败"| A
  AT --> CE["CertIssue\nNodeCert 签发"]
  CE --> J["Join\n加入 gossip/成员表"]
  J --> S["Seed\n按放置结果灌状态\nsnapshot + tail"]
  S --> R["Register\n成为副本/热备/worker"]
  R --> A2["审计：enroll 事件"]
```

**步骤定义**：

1. **Discover**：从供给适配器/宣告/mDNS 得到候选（带能力与地域提示）。
2. **Gate**：Fleet Agent 验 `FleetGrant`（签名、scope、`max_nodes`、`budget`、`ttl`、是否已被撤销）。
3. **Provision**：分发签名镜像（见 §9.7）与一次性引导令牌；云实例通过 API 创建，设备通过用户确认。
4. **Attest**：设备认证与镜像完整性检查；结果写入成员表（认证级别）。
5. **CertIssue**：签发 NodeCert（scope 可为 `hot-candidate` / `worker-only` / `relay`）；记录 serial 以便后续吊销。
6. **Join**：节点用 NodeCert 完成 mTLS 握手，加入成员表；开始心跳。
7. **Seed**：放置服务为它选出承担的 thread（或作为新副本）；从 owner 或快照源灌入 `snapshot + tail`，校验 digest。
8. **Register**：晋升为 `cold/warm/hot` 或 `worker-only`；开始接收复制/调度。

**「自我复制」到底复制了什么**：

- 同一套签名的 Node 程序/镜像（代码）；
- 被选中 thread 的**状态快照与事件日志**（数据）；
- 不复制：用户根密钥、模型凭据明文、与 thread 无关的本地文件；
- 目的：让新节点成为副本（最终成为热备），从而提升生存能力。

### 9.4 种子与状态灌入（Seeding）

| 阶段 | 内容 | 校验 |
|---|---|---|
| 快照 | 最近可用快照（`covers_seq` + `digest`） | digest 与检查点记录相等 |
| 尾巴 | `covers_seq+1 .. head` 的事件 | `seq` 连续、digest@head 相等 |
| 投影 | 重建状态投影（`journal::views`） | 与 owner 投影一致（digest） |
| 预热 | 按角色预热 executor（hot） | ready 后才计为 hot |

- 种子源：优先低延迟副本（不只 owner）；若所有副本同时失败但对象存储有快照且足够新，也可从对象存储 + 日志源恢复（策略）。
- **受限带宽**：种子/补拉有速率限制与分块（避免抢光节点带宽影响主路径）。
- **多 thread 种子**：新节点可一次承担多个 thread；按优先级（主 > 热备需求 > 子任务）顺序灌入。

### 9.5 退场、撤销与销毁

| 动作 | 语义 |
|---|---|
| **Drain** | 先停止作为 owner 的新提交（在安全点 handoff）；停止接受新副本；已有副本继续复制直到新 owner 就位并确认 |
| **Revoke** | CRL 新增 serial；节点被从投票集合/副本组移除；其持有数据视为不可信，由 owner 安排重复制/换 epoch |
| **销毁** | 销毁本地密钥、擦除事件/快照/缓存（安全擦除策略：先密钥销毁使密文不可读，再异步覆写）；审计记录 |
| **暂离（离线）** | 非撤销：节点暂时不可达，仍可回来做副本；超过保留期后可被移除 |
| **归还/释放** | 云实例 `destroy`；预算释放；成员表移除 |

### 9.6 失控防护（Runaway Protection）

| 风险 | 防护 |
|---|---|
| 指数级自我复制 | `FleetGrant.max_nodes` 硬上限（所有节点对 `enroll` 验上限）；每周期入网速率限制（token bucket）；连续入网需控制面/策略确认 |
| 资源耗尽（无限派生） | 每 thread `token/time/tool` 预算；树级聚合预算；预算耗尽拒绝 spawn；全局成本熔断（超过阈值暂停派生并告警） |
| 地域数据越权 | `data_scope`/地域策略在放置与入网两层校验；跨地域复制需 Capability |
| 「自我授权」 | 智能体不能签发 FleetGrant/Capability；它只能出示已有签名；控制面是唯一签发者 |
| 回环/重复入网 | 引导令牌一次性、`node_id` 唯一、重复入网被成员表拒绝 |
| 恶意代码/镜像篡改 | 镜像签名验证；只有签名镜像可通过 Attest |
| 告警与回退 | 所有自动化动作写审计；用户可一键停止所有自动扩充/派生（冻结模式） |

### 9.7 镜像完整性、升级与版本兼容

- **签名镜像**：构建产物带签名（SUPPLY-CHAIN）；节点启动时验签；不匹配拒绝加入。
- **版本协商**：握手时交换 `mesh_protocol_version` 与 `state_version`；不兼容的节点不得同组（放置过滤）；升级按灰度（canary 节点 → 区域 → 全量）进行，升级前后不得破坏旧副本可读。
- **状态格式迁移**：事件 schema 向后兼容（已知扩展规则：新事件类型需在 `event.rs` 注册；`x.rust.*` 命名空间；不删除/不改已有字段语义）；不兼容变更新增版本字段并双读单写过渡。
- **回滚**：节点回滚到旧镜像只能作为副本（不能成为需要新格式的 thread 的 owner，放置过滤）。

---

## 10. 控制面、用户主权与接入

### 10.1 Controller Root 与能力模型

**Controller Root Key**：用户持有的根密钥（建议硬件密钥 / 安全元件，或至少 OS 密钥库 + 口令解锁）。系统中所有「提升权限」的动作都必须可追溯到它。

**能力令牌（Capability Token）结构（草案）**：

| 字段 | 说明 |
|---|---|
| `cap_id` | 唯一 id |
| `issuer` | 签发者（Root 或上级 Capability） |
| `subject` | 被授予者（agent/thread/node/用户设备） |
| `action` | `spawn` / `migrate` / `enroll` / `provision` / `read` / `write` / `approve` / `relay` 等 |
| `resource` | 作用对象：thread / tree / node scope / region / data_scope |
| `constraints` | 衰减参数：`max_depth`、`max_children`、`token_budget`、`time_budget`、`regions`、`data_scope`、`expires` |
| `parent` | 上级 token id（形成链） |
| `sig` | 签发者签名 |

**规则**：

- **验证点**：任何敏感动作（spawn、迁移、入网、跨域复制、读写新数据域、批准高影响操作）在执行点验签；缓存只存哈希与有效期。
- **衰减（attenuation）**：派生子代理时的能力只能从父能力「剪裁」（约束只能更严，不可放宽）；子 agent 的 `AgentPolicy` 必须 ⊆ 父的。
- **不可伪造**：智能体不能自签；不能把已有能力「扩大」；不能重用他人的能力（`subject` 校验）。
- **撤销**：控制面维护撤销列表（或短 TTL + 根签名的新列表/根直接签发新能力）；被撤销的能力立即在验证点失效。
- **用户确认（可选策略）**：高影响动作（新地域、新云商、新数据域、放宽预算）可配置为需要用户通过控制端批准（ACP `permission` / elicitation 流程）；不配置时由策略自动放行。
- **「唯一控制者」的落地**：没有 Root 签名的任何权限提升都不可能；其他人和其它智能体都只是被授权者。

### 10.2 ACP Front（客户端唯一入口）

**定位**：`acp-agent-ui` 现在启动一个子进程（Tauri `src-tauri/src/commands/backend.rs` 的 stdio 桥把前端 WS 消息汇入 `in_tx` → 子进程 stdin）。把「子进程」从裸 ACP agent 换成 **ACP Front**（说同样的 ACP stdio 协议），前端与 `AcpChannel` 零改动。

```mermaid
flowchart LR
  subgraph UI["acp-agent-ui"]
    V["Vue 前端"] --> T["Tauri 桥<br/>WS ↔ stdio"]
  end
  subgraph ENTRY["入口节点（本机或任意可达节点）"]
    F["ACP Front"] --> D["SessionDirectory 客户端"]
    F --> C["cursor 缓存 / 续流"]
    F --> R["回调转发<br/>fs / terminal / permission"]
  end
  T <-->|"ACP JSON-RPC over stdio"| F
  F <-->|"内部帧转发"| OWN["owner 节点（任意设备）"]
  F <-.->|"可选 WSS，仍是 ACP 协议"| REMOTE["远程 Front"]
```

**职责**：

| 职责 | 细节 |
|---|---|
| **ACP 会话 ↔ thread 映射** | `session/new` 创建主 thread（或新会话）；`session/load/resume` 从 SessionDirectory 解析；`session/fork` 映射到子 thread/分支（现有 fork 语义）；`session/close` 结束会话（写事件，不立即销毁 thread） |
| **会话路由** | 查目录 → owner（转发）；被转发方返回 `redirect` 时重试（§8.8）；无 owner 时排队等接管 |
| **事件续流** | 每个会话维护事件游标（cursor = 最后发送的 `seq`）；重连后从目录/任一节点读 `seq > cursor` 的事件并重新渲染为 ACP 通知（`session/update`） |
| **回调转发** | ACP agent 的 `fs/*` / `terminal/*` / `permission` 请求需要客户端应答：Front 把它交给当前控制端（经 Tauri 桥的 ACP 通道），把应答回写为 interaction signal |
| **交互展示** | 把 `acp:interaction:*` 等待事件还原成 ACP 请求（重连时重放未决项） |
| **会话目录** | 提供「跨设备会话列表」（来自 SessionDirectory 的聚合）；`session/list` 类语义 |
| **认证** | 本地 stdio 信任用户；WSS 时用用户根密钥挑战-应答（§10.3） |
| **多端** | 控制端 lease（§10.4）；只读端只收通知 |

**与 `durable-adapter-acp` 的分工**：ACP Front 面向**用户客户端**（说 ACP，作为 client 的连接点）；`durable-adapter-acp`（L1/L2）面向**执行**（把 ACP agent 作为 executor 驱动 durable turn）。两者不要混为一层。

### 10.3 任意位置接入（Any-Network Access）

```mermaid
sequenceDiagram
  autonumber
  participant U as 用户（任意网络）
  participant E as 入口节点 / 中继
  participant M as Mesh
  participant O as 主 thread owner

  U->>E: 建立 WSS 到任一可达入口
  E-->>U: 挑战 nonce（或 ACP authenticate 流程）
  U->>E: 用 Controller Root 签名挑战
  E->>E: 验签 + 检查设备授权表 / 能力
  E->>M: DIR_GET(session_id) → 解析 thread/owner
  M-->>E: owner hint + epoch
  E->>O: ACP_FRAME 转发 / 事件订阅（cursor）
  O-->>E: 事件推流
  E-->>U: ACP session/update
  Note over U,E: 断线后重连：带 session_id + cursor，从最后一个 seq 继续
```

- **入口选择**：客户端可先试局域网 / 直连已知地址；不可达则走任何可达的入口/中继节点（可由 rendezvous 返回一组）。
- **中继只见密文**：WSS/TLS 终止在入口/终点（或端到端加密 ACP 帧）；中继不持有状态。
- **认证**：客户端设备有设备密钥（与 Controller Root 关联的授权列表）——挑战-应答签名；不支持强认证的设备可用配对码（策略允许时）。
- **断线续流**：客户端/前端已有 WS 断线重连基础；Front 用 cursor 保证不漏事件；接管期间短暂不可用 → Front 等待并重试，客户端不需要重建会话。
- **UI 入口不变**：`acp-agent-ui` 从「启动子进程」变为「启动本地 ACP Front」（仅 Tauri 启动目标）+ 可选「连远程 Front」；前端代码零改动。

### 10.4 多端附着（Control / Viewer）

| 角色 | 权限 | 备注 |
|---|---|---|
| **Control（控制端）** | 发 prompt、cancel、回答 permission/elicitation、切换模型等 | 目录里的 `control_attachment`（带 lease：超时未心跳自动释放） |
| **Viewer（只读）** | 只收事件通知、查看状态 | 可多端同时 |

- **切换控制端**：用户显式「接管控制」→ 目录更新 `control_attachment`（旧控制端收到 `control_revoked`）；权限应答以当前控制端为准（S6）。
- **并发 prompt**：多个附着端的 prompt 按 durable turn 序列化（`request_id` 幂等）；不允许绕过 owner。
- **设备丢失**：控制面吊销该设备 → 其凭证失效 → CRL 传播。

### 10.5 UI 兼容与增量扩展（`acp-agent-ui`）

**不变量**：Vue 前端不改；ACP 消息语义不改；现有会话方法（`sessionNew/sessionLoad/sessionResume/sessionFork/sessionClose`）、`subagent_update`、compaction 通知、工具终端渲染、权限界面全部保持有效。

| 变更 | 位置 | 说明 |
|---|---|---|
| （必须）Tauri 启动目标从「裸 ACP agent」改为「ACP Front」 | `acp-agent-ui` 的 Tauri 侧启动配置 | 前端零改动；协议不变 |
| （可选）连远程 Front（WSS，仍是 ACP） | Tauri 桥新增传输选择 | 用于「入口节点 ≠ 本机」 |
| （可选）断线重连时带 cursor / session id | Tauri 桥或 Front | Front 已有；桥只需不断线即透传 |
| （可选，后续）面板：节点舰队 / 副本热力 / 会话归属 / 迁移 / 审批 | Vue 新增页面 | 增量 UI，不影响现有视图 |
| （可选，后续）跨设备会话列表 | 使用 SessionDirectory 聚合 | 打开另一设备上开始的会话 |

### 10.6 审计（Audit Ledger）

| 字段 | 说明 |
|---|---|
| `seq` | 全局单调追加 |
| `at` | 时间戳 |
| `actor` | node_id / user device / policy |
| `action` | `ownership-change`、`handoff`、`enroll`、`cert-issue`、`revoke`、`spawn`、`cross-region`、`budget-exceeded`、`control-takeover` |
| `thread` / `node` | 作用对象 |
| `detail` | epoch / 目标 / 原因 / 评分 / 引用签名 |
| `sig` | 记录签名（可选但应为） |

- 追加式、随同名账本复制（可由独立 thread 或目录对象承载）；**不得被单个节点静默改写**。
- 用户可导出/回放；审计查询走「问题排查 / 合规」路径；重动作（删数据、吊销）必须记审计。

---

## 11. 安全与隐私

### 11.1 密钥层级

```mermaid
flowchart TB
  RK["Controller Root Key<br/>用户硬件密钥"] --> DK["用户客户端设备密钥"]
  RK --> GK["FleetGrant 签名"]
  RK --> NK1["NodeCert · 节点 1"]
  RK --> NK2["NodeCert · 节点 2"]
  NK1 --> EK1["节点存储加密密钥"]
  NK2 --> EK2["节点存储加密密钥"]
  NK1 --> MK1["节点级临时令牌<br/>模型 / 工具凭据"]
```

- **Root 私钥永不离硬件、不进入任何节点**；节点只信其签名。
- **节点私钥**仅在本节点密钥库；用于 mTLS 与签名。
- **存储加密密钥**按节点管理（设备加密），使「销毁密钥」即刻使数据不可读（§9.5）。
- **模型凭据**：节点本地保管 / 从外部密钥管理取，或通过节点级短时令牌；**绝不**复制到非信任节点；thread 事件链只存引用（`credential_ref`）。

### 11.2 加密

| 场景 | 保护 |
|---|---|
| 节点间传输 | TLS 1.3（QUIC 原生或 HTTPS/WSS）；双向证书校验到 Controller Root 链 |
| 中继转发 | 端到端加密封装（中继不可见 ACP 明文）；若中继与入口同节点，则由 TLS 终止保证 |
| 客户端 ↔ 入口 | WSS + 挑战应答鉴权；本地 stdio 继承进程边界信任 |
| 存储静态 | 本地 SQLite / 快照磁盘加密（节点密钥） |
| 事件完整性 | owner 签名事件信封（至少覆盖 `threadKey/seq/epoch/type/payload digest`） |

### 11.3 数据分级与地域

- 每个 thread 的 `data_scope` 标签：`public` / `personal` / `secret`；每个 scope 定义允许的节点集（地域 / 云商 / 认证级别）。
- **复制放置必须遵守 `data_scope`**：例如 `secret` 只允许 `own-device` 与高认证级别节点，不允许第三方中继 / 沙箱，且可禁止跨地域。
- 跨域复制：需要额外 `Capability`（由 Root 签发）；未授权则放置 / 入网 / 种子均被拒并审计。
- **TEE 可选**：高敏数据可要求 TEE 节点（策略字段 `attestation_level`）；未达级别不能成为该 thread 的热备或 owner。

### 11.4 凭据管理

- 模型 / 工具凭据不进入事件链与快照；事件中只出现 `credential_ref`（逻辑名）。
- 节点从本地密钥库或从控制面短时令牌获取；令牌 TTL 短、可撤销。
- 子代理不能通过派生获得额外凭据：只能使用父能力已允许的 `credential_ref`（衰减）。
- 审计记录凭据使用（谁 / 何时 / 用哪个 ref），不记录凭据值。

### 11.5 节点沦陷响应（Node Compromise）

```mermaid
sequenceDiagram
  participant U as 用户 / 控制面
  participant CRL as 证书 / 吊销账本
  participant FLEET as Fleet Agent
  participant RS as 受影响 thread 的副本组
  participant BAD as 被疑沦陷节点

  U->>CRL: 吊销 NodeCert（记录 serial）
  CRL-->>FLEET: CRL 传播
  FLEET->>RS: 从投票集合 / 副本组移除该节点
  RS->>RS: 该 thread 尝试 claim（epoch+1）——旧节点投票被拒
  RS->>BAD: 断开所有复制 / 转发链路
  RS->>RS: 补员 / 重复制（排除该 node 与其故障域）
  FLEET->>FLEET: 审计 + 清理该节点曾接触的数据（按策略）
```

- **最快止血**：吊销优先于「取证」——单节点沦陷不得扩散。
- **被篡改内容**：校验 digest；若不一致，回退到别的副本 / 从事件链重建；必要时回退到上一检查点并重算（`recovered`）。
- **凭据轮换**：若该节点持有凭据 ref，控制面旋转对应令牌。

### 11.6 Byzantine 故障讨论

- 默认按 **crash-fault** 设计（多数派 + fencing）。若节点可能作恶，则：
  - **复制安全**：事件签名（owner 签）+ 副本签名 ack；发现互相矛盾的签名可归因并吊销（可检测的 equivocation）。
  - **加强门槛**：投票集合可要求**更高认证级别**（TEE）或引入**独立见证者（witness）**；对高价值 thread 将副本数提升到 3f+1（若需容忍 f 个拜占庭节点）并加入「一致性审计」周期任务。
  - **限制 blast radius**：节点只持有其承担 thread 的最小状态（P4）；凭据不落地；`data_scope` 隔离。
- 结论：**先做 crash-fault 的完整证明与测试；Byzantine 作为可选的强化图层，不阻塞主路径。**

### 11.7 应急开关（Kill Switch）

| 开关 | 行为 |
|---|---|
| **冻结（Freeze）** | 全局停止新派生、新入网、新迁移；已有 thread 继续（可配置只读） |
| **撤销（Revoke Node / Grant / Device）** | CRL / grant 失效；传播 ≤ 一个心跳周期 |
| **仅只读（Read-only）** | 不接新 turn；可附着查看、导出、审计 |
| **全停（Shutdown）** | 广播停止信号；节点停止 claim；保留数据 |
| **恢复** | 由 Controller Root 签发解除 / 新能力 |

所有开关均需用户签名，且写审计。

---

## 12. 失败模型与恢复矩阵

> 每行对应一类故障；「恢复行为」是最主要的正确行为；「验收」列对应 §16 的故障注入测试。

| # | 故障 | 检测 | 影响 | 恢复行为 | 数据 | 验收 |
|---|---|---|---|---|---|---|
| F1 | owner 进程崩溃 / 重启 | 租约不续 | 该 thread 暂停 | 热备接管（§7.5）；旧进程若自愈，降为副本 | 不丢已 quorum 确认事件 | T-OWNER-CRASH |
| F2 | 设备掉电 / 断网 / 离线 | 心跳停 + 租约过期 | 同上；副本可能落后 | 接管；补拉缺失；补员回 hot_target | 同上 | T-OWNER-DOWN |
| F3 | 跨地域 / 云整体故障 | 多个节点同时失联 | 可能低于 quorum | 仍有 quorum → 继续；无 quorum → 封写（I14）、告警、扩节点 | 读 / 附着仍可用 | T-QUORUM-LOSS |
| F4 | 网络分区 | 心跳 / 投票失败 | 少数派停写 | 多数派继续；愈合后追平；旧主被 fence | 分区内未确认事件丢弃 / 重算 | T-PARTITION |
| F5 | 磁盘损坏 | 读校验失败 / digest 失配 | 该副本失效 | 移除该副本、补员；从其它副本或快照重建 | 不丢（不同于单副本） | T-DISK-CORRUPT |
| F6 | 时钟漂移 | 租约到期 / 选主交错 | 误判风险 | 成员本地单调时钟判到期；租约只由多数派续；不依赖全局时间 | 无损坏 | T-CLOCK-SKEW |
| F7 | ACP agent 子进程崩溃 | 执行器错误 | 当前迭代失败 | `recovery`：重试 / 重放（Safe/Never）；必要时重建会话 | 事件已提交不丢 | T-AGENT-CRASH |
| F8 | 工具进程崩溃 / 超时 | 执行器超时 / 错误 | 当前工具调用失败 | 按 replay 策略结算；`UNKNOWN` 写入；继续迭代 | 同上 | T-TOOL-CRASH |
| F9 | 模型供应商故障 / 限流 | 错误 / 超时 | 当前迭代失败 | 换 provider 重试（provider registry）；指数退避；不重写 thread | 同上 | T-MODEL-FAIL |
| F10 | 客户端断线 | 连接关闭 | 看不到推送 | Front 保留 cursor；重连后从 `seq > cursor` 续流；未决交互重放 | 不丢 | T-UI-DISCONNECT |
| F11 | 入口 / 中继故障 | 连接失败 | 暂时不可达 | 客户端换入口；目录查另一节点；接管不受影响 | 不丢 | T-RELAY-DOWN |
| F12 | 副本持续落后 | `through < head` | 不是热备 | 不计数；`REPL_PULL` 补齐；超时降级并补员 | 无 | T-REPLICA-LAG |
| F13 | 检查点 digest 失配 | 校验失败 | 该副本不可晋升 | 丢快照从事件链重建（`replay_views`）；必要时从更早检查点 | 不丢 | T-DIGEST-MISMATCH |
| F14 | 同一 thread 并发 claim | 多个候选 | — | promise 互斥；败者重试；只有成功者写目录 | — | T-CONCURRENT-CLAIM |
| F15 | 旧 owner 复活后强行写 | 存储 epoch 校验 | 旧写拒绝 | 降为副本、追平；告警审计 | 无损坏 | T-STALE-OWNER |
| F16 | 子 thread owner 失联 | 同 F1 / F2 | 父 thread 等待中 | 子 thread 热备接管；父无感（signal 到达） | 不丢 | T-SUB-OWNER-DOWN |
| F17 | 父 thread owner 失联（正等待子） | 同 F1 | 父视角不变 | 接管父后继续等待；子结果 signal 仍可被新父消费 | 不丢 | T-PARENT-DOWN |
| F18 | 递归 / 派生爆炸 | 预算 / 深度检查 | 拒绝 | 返回错误（`budget_exhausted` / `depth_exceeded`），写审计 / 告警 | — | T-RUNAWAY |
| F19 | 节点被吊销 / 沦陷 | 控制面 | 失去信任 | CRL；移除投票 / 副本；换 epoch 重复制 | 依副本完整性 | T-COMPROMISE |
| F20 | 容量不足以维持 hot_target | 副本管理器 | 生存力下降 | 从 Fleet 扩；告警；策略允许时降级并记录 | — | T-HOT-SHORTFALL |
| F21 | 迁移中途失败 | 目标未获 epoch | 迁移中止 | 原 owner 继续（租约未失效）；重试或放弃 | 不丢 | T-HANDOFF-ABORT |
| F22 | 模型 / 工具输出巨大 | 事件大小阈值 | — | 大对象入对象存储，事件存 `payload_ref` | — | T-LARGE-PAYLOAD |

---

## 13. 可观测性、运维与治理

### 13.1 指标目录（Metrics）

| 域 | 指标 | 类型 | 说明 |
|---|---|---|---|
| 线程 | `thread.count{kind,state}` | gauge | main/sub/team/a2a 按状态分布 |
| 线程 | `thread.iteration.duration` | histogram | 一迭代耗时（模型 + 工具） |
| 线程 | `thread.waiting.duration` | histogram | Waiting 时长（交互 / 子任务） |
| 线程 | `thread.token.used` | counter | 预算消耗 |
| 所有权 | `ownership.epoch` | gauge | 当前 epoch（监控频繁跳变） |
| 所有权 | `ownership.takeover.count{reason}` | counter | 接管次数（掉线 / 迁移 / 撤销） |
| 所有权 | `ownership.takeover.latency` | histogram | 从失联到新 owner 可服务 |
| 所有权 | `ownership.fenced.writes` | counter | 被 fence 拒绝的写入 |
| 仲裁 | `quorum.vote.duration` / `quorum.vote.failure` | histogram / counter | 投票延迟与失败 |
| 复制 | `replica.lag{thread,node}` | gauge | `head - through` |
| 复制 | `replica.hot.count{thread}` | gauge | 当前热备数（对比 hot_target） |
| 复制 | `replica.refill.count` / `replica.refill.latency` | counter / histogram | 补员次数与耗时 |
| 复制 | `replica.digest.mismatch` | counter | 校验失败 |
| 复制 | `replication.bytes` | counter | 复制带宽 |
| 派生 | `spawn.count{result}` / `spawn.depth.max` | counter / gauge | 派生与树深 |
| 舰队 | `fleet.nodes{status,domain}` / `fleet.enroll.count` / `fleet.revoke.count` | gauge / counter | 节点与入网 / 吊销 |
| 舰队 | `fleet.budget.used` | counter | FleetGrant 预算消耗 |
| 接入 | `front.sessions` / `front.replay.events` | gauge / counter | 附着会话与续流事件数 |
| 安全 | `auth.failure{reason}` / `cap.denied{action}` | counter | 鉴权 / 能力拒绝 |
| 执行 | `executor.errors{kind}` / `executor.latency` | counter / histogram | 模型 / 工具错误 |

### 13.2 日志与 Tracing

- 日志与 tracing span 必须携带：`thread_key`、`turn_id`、`node_id`、`epoch`、`seq`（适用时）；可选 `delegate_id`。
- 关键 span：`iteration`、`tool_dispatch`、`claim`、`handoff`、`replicate_append`、`seed`、`enroll`、`takeover`。
- 禁止记录：凭据值、用户根密钥、用户隐私原文（按 data_scope 脱敏）；只记 `credential_ref`。
- 审计账本与运行日志分离（审计不可丢、不可改；日志可采样）。

### 13.3 控制面板与告警

| 视图 | 内容 |
|---|---|
| 会话 / 线程树 | 主 thread + 子 thread 树；状态、owner、副本数、深度 |
| 舰队 | 节点列表（状态、域、容量、认证级别、角色）、入网 / 吊销 |
| 副本热力 | 每 thread 的 hot/warm/cold、through 差异、hot 对 hot_target |
| 所有权地图 | owner、epoch、最近 handoff / takeover、被 fence 次数 |
| 审批 | 高影响动作（新地域、新数据域、放宽预算）待确认 |
| 预算 | 子树 token / cost 消耗、FleetGrant 余量 |
| 审计 | 可搜索的 Audit Ledger |

告警（示例）：`hot == 0`（P0）、`hot < hot_target` 持续超阈值、`quorum 丢失`（P0）、`takeover.latency > SLO`、`replica.digest.mismatch > 0`、`cap.denied` 突增、`fleet.budget > 80%`。

### 13.4 容量与成本

- 每节点水位：executor 槽、内存、存储、连接数、出站带宽；超过水位上报 `capacity` 不再接新放。
- 热备成本 ≈ `hot_target × (状态投影内存 + 预热执行器内存)` + 存储与复制带宽；子任务完成后折叠回收。
- 自动伸缩：hot 不足 → 从 Fleet 招募（受 FleetGrant）；空闲容量可收回（成本熔断）。

### 13.5 运维流程

1. 计划维护：节点标 `Draining` → 若为 owner 按 §7.6 handoff → 退出投票集 / 副本组 → 维护。
2. 滚动升级：canary → 按域分批；升级节点先 drain；不兼容版本按 `state_version` 禁入相关组。
3. 重建节点：新节点入网 + 放置 + seed（§9.4）；旧节点 drain 后下线。
4. 应急：Freeze / Read-only / Revoke / Shutdown（§11.7）；所有动作审计。

### 13.6 治理规则

- 关键配置（`hot_target`、TTL、认证级别、data_scope）是用户签名的策略对象，节点不得自改。
- 自动扩节点 / 迁移 / 派生都在审计账本里可归因到具体能力令牌。
- 定期一致性审计：副本 digest、目录与账本、CRL 生效检查。

---

## 14. 性能与资源预算

### 14.1 延迟预算（默认配置示例）

| 路径 | 预算 | 组成 |
|---|---|---|
| 普通用户请求（无故障） | 增加 ≤ 1 RTT | UI → 入口 → owner |
| 流式事件可见延迟 | ≤ 100ms 额外 | 批量 flush |
| 故障接管（热备） | ≤ TTL（5s）+ 1 轮投票 + 恢复 | 检测 + promise ≈ 1 RTT + 目录 / 恢复（0.1–1s） |
| 优雅迁移 | ≤ 2 RTT | handoff 请求 + 一次 epoch 提升 |
| 新节点入网到可用 | 秒–分钟级 | 认证 + 镜像 + join + 首次 seed |
| 热备追平（稳态） | ≤ 1 迭代 | 流式复制；慢时 checkpoint 驱动 |

### 14.2 吞吐与并行

- 派生吞吐：`spawn` = 一条日志追加 + 一次放置；批量派生可合并写；并发由 `max_children` 与 Fleet 容量控制。
- 扫描：`ResidentRunner` 已有 `limit` / `parallelism`；网格下每节点只扫自己分片的 thread。
- 投票（小消息、高优）与复制（批量、可限速）分通道，不互相阻塞。
- 背压：队列有界，满时拒绝 / 降速，不无限缓存（R2）。

### 14.3 资源模型（hot_target = 10）

- `M_state`：状态投影内存；`M_exec`：预热执行器内存（eager 大，lazy ≈ 0）；`S_log`：日志 / 快照存储；`B_copy`：每迭代复制字节。
- 每 thread 开销 ≈ `10 × (M_state + M_exec) + S_log × R + B_copy × R`。
- 优化：分层热备（部分 warm + lazy）、投影压缩、批量复制、同区域低成本节点、子任务折叠。

### 14.4 带宽与存储

- 流式事件批量（16–64ms 或 64KB 阈值）。
- 大对象只传引用 + 元数据（对象存储）。
- 快照按需传输（seed / cold hydrate / 重建），带校验与断点续传。

### 14.5 调参清单

| 参数 | 默认（建议） | 说明 |
|---|---|---|
| `lease_ttl` | 5s | 故障检测上限 |
| `heartbeat_interval` | 0.5–1s | 成员存活 / 心跳 |
| `renew_interval` | `lease_ttl / 3` | owner 续租 |
| `replica_ack_interval` | 50ms / 即时 | 副本 ack 聚合 |
| `commit_quorum` | `floor(voting/2)+1`（10 → 6） | 边界事件 quorum |
| `hot_target`（main） | 10 | 主 agent 推理循环热备 |
| `hot_target`（sub） | 策略（默认 3） | 子代理按重要性可调 |
| `degraded_window` | 3 × heartbeat | 副本降级 / 补员防抖 |
| `replica_refill_cooldown` | 10–30s | 补员间隔 |
| `handoff_cooldown` | 60s | 自主迁移防震荡 |
| `max_batch_events` | 256 | 复制帧批量 |
| `snapshot_interval` | 每 50–200 条事件或 5–30 分钟 | 按写入量自适应 |

---

## 15. 与 agentscope-rust 的映射与接口草案

### 15.1 现状能力盘点（已有 vs 缺口）

| 能力 | 现状 | 缺口（需做） |
|---|---|---|
| 持久事件链 / 检查点 / digest / 自愈重放 | 已有：`agentscope-core/src/journal/*`（`x.rust.message.updated`、`state/checkpoint`、`context/replaced`、`recovery/applied`、`replay_views`） | 新增 `iteration_end` / `delegate` / `signal` / `handoff` 事件及其注册 |
| turn 状态机 / 租约 / fencing | 部分：`agentscope-durable/src/runtime.rs`：`claim(thread, owner, ttl)` 已有；owner 为 String；无 epoch 概念 | `owner → NodeId`；`epoch` 写入校验；quorum 授予；handoff / park |
| `SessionBackend` 抽象 | 已有：`session_backend.rs`（`BackendCapabilities`、读日志 / 提交等） | 加「带 epoch 的提交 / 副本追平 / 目录记录」接口；`state_version` 入 claim 路径 |
| 会话 API | 已有：`DurableSession::submit/tick` | 网格模式下的 `spawn` / `signal` / `handoff` 入口 |
| 复制 / 唤醒 / 推送 | 仅进程内：`wakeups.rs`、`session_push.rs` 的 `Local*`；fail-open 语义已对 | 分布式实现（经 mesh 广播）；跨节点订阅 |
| 委托 | 已有：`delegation.rs`（`child_thread_id`、`fork_thread`、`DelegationExecutor`） | 跨节点放置 / 信号；子 thread 独立副本组 |
| 执行器 | 已有：`Executor` + `ExecutorCapabilities` + `ExecutorRegistry`；`durable-adapter-acp` L1/L2；`durable-adapter-agentscope` | 远端 peer 注入；跨节点会话恢复；`model_calls` 计量 |
| 节点循环 | 已有：`ResidentRunner` / `EdgeRunner`；`ResidentOptions{interval, parallelism, limit}` | Node runner 串接 mesh / replica manager；分片扫描 |
| 节点间传输 | 部分：`durable-http`（`HttpBackend` / `HttpSessionBackend`、server `DurableService`、SSE `Last-Event-ID`、`hands.rs`） | 扩展为内部节点 API（仲裁 / 复制 / 目录 / 转发 / 唤醒）；不直接给 UI |
| ACP 客户端能力 | 已有：`extensions-acp`（`AcpAgentSession`、`turn_driver`/`native_driver`、`v2`、`subagent_update`、`elicitation`、`permission_store`、`model_config`、`provider`、`cursors`、`mcp_over_acp`、`deferred_effects`、`recording`、`retention`、`roots`） | 新增 `agentscope-acp-front`（stdio/WSS 入口）；SessionDirectory；cursor 续流；回调转发；认证 |
| harness 多智能体 | 部分：`agent/team/` `LocalTeamClient` 进程内 CAS；`(namespace, team_id)` 已预留；subagent 与 middleware | store-backed `TeamClient`；子代理走 durable thread；与 supervisor 对接 |
| A2A | 已有：`a2a-server`（`registry`、`runner`、`server`、`card`、`transport`）、`a2a-client` | 任务 → durable thread 映射；runner 的进程内缓存不再作为唯一真相 |
| 客户端 | 已有：`acp-agent-ui`（Vue + Tauri stdio 桥 + ACP v2 SDK） | Tauri 启动目标换 ACP Front；可选远程 Front / 节点面板（前端零改动） |
| 形式化 | 已有：`docs/rust/formal-verification`（TLA+：DurableTurn、AcpTurn、ExecutionLedger、AcpForwarder、GracefulShutdown、SkillCurator）、`docs/schema` | 新增 `LeaseEpoch.tla`、`QuorumOwnership.tla`、`Replication.tla`、`Handoff.tla` |
| 已知前置缺陷 | `JAVA_BUG_PARITY`：`.agentscope/` 不在 DistributedStore 远程路由（#2918 等）；#2146/#2147/#2173；sandbox 跨进程 guard；`state_version` 未校验；`DURABLE_INFORMATION_MODEL` P1–P4 未定稿 | **M3 前必须修**（§15.7） |

### 15.2 新增 crate 与依赖划分

```mermaid
flowchart TB
  core["agentscope-core<br/>journal / message / tool"] --> durable["agentscope-durable<br/>runtime / session / backend"]
  durable --> adpacp["agentscope-durable-adapter-acp"]
  durable --> adag["agentscope-durable-adapter-agentscope"]
  durable --> worker["agentscope-durable-worker"]
  durable --> http["agentscope-durable-http"]
  durable --> sqlite["agentscope-durable-sqlite"]
  durable --> mesh["agentscope-mesh（新）"]
  mesh --> fleet["agentscope-fleet（新）"]
  mesh --> front["agentscope-acp-front（新）"]
  front --> acp["agentscope-extensions-acp"]
  worker --> supervisor["agentscope-supervisor（新）"]
  supervisor --> durable
  fleet --> mesh
  mesh -.可选传输.-> http
```

| crate | 职责 | 关键依赖 |
|---|---|---|
| `agentscope-mesh` | 节点身份 / 证书验证、成员 gossip、传输抽象（QUIC/WSS/HTTP）、复制协议、`Arbiter`（promise/lease）、目录、放置、路由、推送 | `agentscope-durable`（类型 / 事件）、tokio、rustls/quinn 或 axum、serde |
| `agentscope-fleet` | FleetGrant 校验、入网协议、认证接入、镜像签名验证、供给适配器、预算熔断、CRL | `agentscope-mesh`、`agentscope-durable` |
| `agentscope-acp-front` | ACP stdio/WSS 入口、会话目录、事件游标与续流、回调转发、控制端 lease、与 mesh 转发 | `agentscope-extensions-acp`、`agentscope-mesh`、`agentscope-durable` |
| `agentscope-supervisor` | agent 图（spawn / delegate / fan-in）、看门狗、级联取消、预算令牌、放置请求 | `agentscope-durable`、`agentscope-mesh` |

> 命名可在实现时微调；**职责边界不得合并或错放**（特别是：网格不解释事件、Front 不持有权威状态）。

### 15.3 关键接口草案（Rust 签名，示例性）

```rust
// 身份与纪元
pub struct NodeId(pub String);
pub struct Epoch(pub u64);

pub struct LeaseGrant {
    pub thread: ThreadKey,
    pub owner: NodeId,
    pub epoch: Epoch,
    pub expires_at: Instant,
}

pub trait Arbiter: Send + Sync {
    async fn promise(&self, thread: &ThreadKey, epoch: Epoch, candidate: &NodeId) -> Result<bool>;
    async fn renew(&self, lease: &LeaseGrant) -> Result<bool>;
    async fn lease_for(&self, thread: &ThreadKey) -> Result<Option<LeaseGrant>>;
}

// 存储层 fencing（session_backend）
#[async_trait]
pub trait FencedBackend: SessionBackend {
    // epoch 小于当前已知 epoch → Err(DurableError::Fenced)
    async fn append_fenced(&self, thread: &ThreadKey, epoch: Epoch, events: &[Event]) -> Result<u64>;
    async fn apply_replica(&self, frame: ReplicaFrame) -> Result<ReplicaAck>; // 幂等按 seq
    async fn replica_state(&self, thread: &ThreadKey) -> Result<ReplicaState>; // through / digest
}

pub struct ReplicaFrame { pub thread: ThreadKey, pub epoch: Epoch, pub events: Vec<Event>, pub head: u64 }
pub struct ReplicaAck { pub thread: ThreadKey, pub through: u64, pub digest: Option<Digest> }

pub trait Replication: Send + Sync {
    async fn append(&self, peer: &NodeId, frame: ReplicaFrame) -> Result<ReplicaAck>;
    async fn pull(&self, peer: &NodeId, thread: &ThreadKey, from: u64) -> Result<Vec<Event>>;
}

// 副本组与副本管理器
pub struct ReplicaSet { pub thread: ThreadKey, pub epoch: Epoch, pub owner: Option<NodeId>,
                        pub members: Vec<ReplicaMember>, pub hot_target: u32 }

pub trait ReplicaManager: Send + Sync {
    // ReplicaAction: Add{node, role} | Promote{node} | Demote{node} | Remove{node}
    async fn tick(&self, rs: &ReplicaSet) -> Result<Vec<ReplicaAction>>;
}

// 节点间传输抽象（可先用 durable-http 实现）
#[async_trait]
pub trait MeshTransport: Send + Sync {
    async fn send(&self, to: &NodeId, msg: MeshMessage) -> Result<MeshReply>;
    fn subscribe(&self, cb: Box<dyn Fn(MeshMessage) + Send + Sync>);
}

// Supervisor：派生 / 信号 / 取消
pub struct SpawnRequest {
    pub parent: ThreadKey, pub delegate_id: String, pub child_spec: ChildSpec,
    pub policy: AgentPolicy, pub baseline: Option<CheckpointRef>,
}
pub trait Supervisor: Send + Sync {
    async fn spawn(&self, req: SpawnRequest) -> Result<ThreadKey>;
    async fn signal(&self, to: &ThreadKey, sig: Signal) -> Result<()>;
    async fn cancel_tree(&self, root: &ThreadKey) -> Result<()>;
}

// ACP Front
pub trait SessionRouter: Send + Sync {
    async fn resolve(&self, session: &str) -> Result<SessionRoute>; // thread_key + owner_hint + epoch
    async fn attach(&self, session: &str, mode: AttachMode) -> Result<Attachment>; // control / viewer
    async fn events_since(&self, thread: &ThreadKey, seq: u64) -> Result<EventPage>;
}
```

### 15.4 现有代码的改造点（逐模块）

| 文件 / 模块 | 改动 | 风险 / 回归重点 |
|---|---|---|
| `agentscope-durable/src/runtime.rs` | `owner: String → NodeId`；`claim` 前校验 `BackendCapabilities.state_version`；接入 `Arbiter`（网格模式）/ 保持单机默认；`handoff` / `park` 入口 | 单机模式行为不得变（现有测试全绿）；`settle_abandoned_cancel` 语义保留 |
| `agentscope-durable/src/session_backend.rs` | 新增 `FencedBackend` 或扩展 `SessionBackend`：带 epoch 的写 / 副本应用 / 副本状态 | 旧后端需默认适配（单机 epoch 恒为 1）或 feature gated |
| `agentscope-durable/src/delegation.rs` | 子 thread 放置请求（Supervisor 提供）；信号回传；`child_thread_id` 与 `delegate_id` 幂等 | 现有 fork / delegation 路径不破 |
| `agentscope-durable/src/wakeups.rs` / `session_push.rs` | 新增分布式实现（经 mesh）；保留 fail-open；订阅跨节点 | 本地实现继续作为单机与测试用 |
| `agentscope-durable-http` | server 增加仲裁 / 复制 / 目录 / 转发 / 唤醒端点；client 侧对应 | 不影响现有 `HttpBackend` 外部语义 |
| `agentscope-durable-adapter-acp` | 远端 peer 注入；`session/load` 或重放的跨节点恢复；`model_calls` 计量（L2 capabilities） | 现有 110 测试必须全绿；`PromptReplay`、`reconcile` 语义不破 |
| `agentscope-extensions-acp` | 复用 `AcpAgentSession` / `cursors` / `permission_store` / `v2` 供 Front 使用；可选的新事件 ACP 映射（如迁移通知） | 现有 ACP v1/v2 契约不变 |
| `agentscope-harness/src/agent/team/` | `TeamClient` 增加 store-backed 实现；保留 `LocalTeamClient` | 现有 team 测试与语义 |
| `agentscope-extensions-a2a-*` | A2A task 与 thread 绑定；`BaseReActAgentRunner` 的进程内缓存可保留作快速路径，但持久真相在 thread | A2A 契约不破 |
| `agentscope-core/src/journal/event.rs` | 新事件类型登记（`iteration_end` / `delegate` / `signal` / `handoff` / `audit` 等）；信封可加 `epoch` / `actor`（兼容旧读） | 现有事件解析 / 兼容测试 |
| `agentscope-rs` | 新 feature（`mesh`、`fleet`、`acp-front`）与 re-export；`Cargo.lock` 更新 | 发布顺序表 `xtask` 更新 |
| `acp-agent-ui`（外部仓库） | Tauri 启动目标；可选远程 Front | 前端零改动 |

### 15.5 兼容性与功能开关

- 默认关闭网格（`feature = "mesh"` 或配置 `mesh.enabled=false`）：行为 = 现有单机 durable（`LocalBackend` / `SqliteBackend` + `durable-adapter-acp`）。
- 逐能力开关：`replication`、`arbiter`、`front`、`fleet`、`supervisor`，可按阶段启用（对应 §16 M1–M7）。
- 事件格式：新事件类型命名空间化（`x.rust.*` 或规范名）；旧节点遇未知事件类型按「不可解释」保守处理（不晋升为热备）。
- 数据库 schema 升级：新增列 / 表需迁移脚本与回滚策略（参照 `docs/schema/` 与现有 sqlite / jdbc 迁移规范）。

### 15.6 形式化验证计划（`docs/rust/formal-verification`）

| 模型 | 覆盖的不变量 |
|---|---|
| `LeaseEpoch.tla` | 同一 epoch 至多一个 owner；fencing 拒绝旧 epoch；promise 单向性 |
| `QuorumOwnership.tla` | 多数派交集；两个多数派不能授予不同 owner 同一 epoch；更高 epoch 的必要条件 |
| `Replication.tla` | 已 quorum 提交的事件在副本故障下不丢；幂等应用不重复 |
| `Handoff.tla` | 优雅转移期间至多一个写者；无空窗或空窗有界 |
| `ReplicaRefill.tla` | 补员不会产生两个同 epoch 的 hot（与 ownership 对齐） |

> 现有 `DurableTurn.tla`、`AcpTurn.tla`、`ExecutionLedger.tla`、`AcpForwarder.tla`、`GracefulShutdown.tla`、`SkillCurator.tla` 可作为模板；每个模型配 `*.cfg` 与 TLC 输出。

### 15.7 前置修复项（M3 前必须完成，否则不得启用网格）

| 编号 | 问题 | 出处（已登记） | 处置 |
|---|---|---|---|
| PRE-1 | `.agentscope/` 不在 DistributedStore 远程路由（分布式部署下会话历史 / index / bus 仍落本地） | `JAVA_BUG_PARITY` #2918 / #2091 / #2182 / #2691 / #2693 / #4140 / #3667 | 把 `.agentscope/sessions/*` 等加入远程路由，或网格模式统一走 `SessionBackend` 持久路径 |
| PRE-2 | `runtime` claim 路径不校验 `capabilities.state_version` | 现有代码 | 在 `claim` / `tick` 入口校验；不兼容则拒绝并记录 |
| PRE-3 | 分布式副本丢并发 turn（#2146）；close 早于 mirror 完成（#2147）；state_data 叠加（#2173） | `JAVA_BUG_PARITY` | 随 M3 的提交协议与目录修订一并验证 |
| PRE-4 | sandbox 跨进程互斥未落地（仅进程内 guard） | `CONTROLPLANE__GAP_TRACKER` COS-08 | 网格模式要求工具副作用的互斥由 jdbc/redis 等 guard 承担；或工具引擎加分布式锁 |
| PRE-5 | `DURABLE_INFORMATION_MODEL` P1–P4 未定稿 | `docs/rust/durable/DURABLE_INFORMATION_MODEL_TRACKER.md` | 网格依赖其快照 / 序号语义；至少 P4（原子帧 + 单调序号）与 P3（快照间隔）需定稿 |
| PRE-6 | 目录 / 账本尚无存储形态 | 新增 | 在 M2 设计目录记录 schema（与 `docs/schema/` 对齐） |

---

## 16. 路线图与验收矩阵

### 16.1 里程碑总览

```mermaid
flowchart LR
  M0["M0 单机基线<br/>已完成"] --> M1["M1 ACP Front<br/>stdio 入口 + durable 底线"]
  M1 --> M2["M2 最小 Mesh<br/>配对 · 中继 · 目录 · R=2 副本"]
  M2 --> M3["M3 仲裁与接管<br/>epoch fencing · quorum 授予 · 补拉"]
  M3 --> M4["M4 优雅迁移<br/>handoff / park · 策略"]
  M4 --> M5["M5 子代理持久化<br/>spawn · signal · 扇入 · 级联取消"]
  M5 --> M6["M6 副本管理<br/>hot_target=10 · 自动补员"]
  M6 --> M7["M7 舰队与自复制<br/>FleetGrant · 入网 · 吊销"]
  M7 --> M8["M8 治理与体验<br/>审计 · 预算 · 控制面板"]
```

| 阶段 | 目标 | 前置 | 退出条件 |
|---|---|---|---|
| **M0** | 单节点 durable（今天已有） | — | 现有 `durable-adapter-acp` 110 测试 + 单机 `ResidentRunner` 可用 |
| **M1** | ACP Front（stdio）：Tauri 子进程换成 Front，会话底层挂 durable thread | M0 | UI 感知不到差异；杀进程后 `session/load` 能回到同一 thread |
| **M2** | 最小 Mesh：节点身份 / 配对、目录、WSS 转发、R=2 副本与追平 | M1 | 设备 B 能看到并附着设备 A 上的会话；事件可续流 |
| **M3** | 仲裁与接管：epoch + fencing + quorum 授予 + 补拉 / digest 校验 + 恢复 | M2 + §15.7 PRE-1..6 | 拔掉 owner，热备 TTL 内接管，无丢事件；旧 owner 复活写被拒 |
| **M4** | 优雅迁移（handoff / park）+ 自主迁移策略 | M3 | 迁移无重放、无丢事件；迁移中止时原 owner 继续 |
| **M5** | 子代理持久化：`spawn` / `delegate` / `signal` / 扇入 / 级联取消 / 预算 | M3（与 M4 可并行） | 杀掉子 agent owner，父 agent 无感拿到结果；杀掉父，子结果仍可被新父消费 |
| **M6** | 副本管理：副本放置（反亲和）、hot/warm/cold、hot_target=10 自动补员 / 降级 | M3 / M5 | 连续杀 3 个热备，hot 自动回到 10；主 agent 推理不中断 |
| **M7** | 舰队与自复制：FleetGrant、入网引导 + 认证、镜像签名、吊销、供给适配器 | M6 | 新节点自动入网并成为热备；吊销后立即无法投票 / 复制；无 grant 时入网被拒 |
| **M8** | 治理与体验：审计、预算、配额、控制面板、可观测指标与告警 | M7 | 用户可从任意网络接入查看拓扑、审批、迁移、冻结 |

### 16.2 阶段工作项与验收（摘要）

**M1 — ACP Front（stdio）**

- 新增 `agentscope-acp-front`：stdio ACP JSON-RPC ↔ `AcpAgentSession`；会话映射 `session_id → thread_key`；事件游标续流；客户端回调（fs/terminal/permission）双向转发。
- 会话创建：`session/new` 在本地 durable runtime 建 thread；`session/prompt` 提交 turn；事件翻译为 ACP `session/update`；`session/load` 重建。
- 验收：与现有 `acp-agent-ui` 对接全部现有功能（chats / tool / permission / subagent / compaction）；Tauri 侧只改启动目标；重启 Front 后 `session/load` 继续原会话。

**M2 — 最小 Mesh**

- `agentscope-mesh` 抛子集：节点密钥 + 配对码（trust-on-first-use + 指纹确认）；mDNS / manual 地址；WSS（或兼容 HTTP）传输；`SessionDirectory`；`ACP_FRAME` 转发；`REPL_APPEND/ACK/PULL` 与 `through`；`wakeups` 经 mesh 广播；节点心跳。
- 放置：静态配置副本对（不做自动补员）。
- 验收：A/B 两台设备；A 上创建的会话可在 B 的 UI 上 `session/list` + `session/load`；A 写的事件在 B 上可读；关掉 UI 重连 cursor 续流无丢。

**M3 — 仲裁与接管**

- `Arbiter`（promise / renew）、`Epoch` 贯穿 `SessionBackend` 写入、`FencedBackend`；候选选择（through 最高 + digest 校验）；`recovery` 接入；目录更新；旧 owner 降级为副本；PRE-1..6 修复。
- 验收：T-OWNER-CRASH / T-OWNER-DOWN / T-PARTITION / T-STALE-OWNER / T-CONCURRENT-CLAIM / T-DIGEST-MISMATCH / T-DISK-CORRUPT。

**M4 — 优雅迁移**

- `handoff` 事件与协议（§7.6）：安全点判断、`HANDOFF_REQUEST/ACK`、epoch+1、旧主降级；迁移策略引擎（负载 / 电量 / 网络 / 手动 / pin）；防震荡。
- 验收：T-HANDOFF-ABORT + 手动迁移无感；连续迁移不产生双主。

**M5 — 子代理持久化**

- `agentscope-supervisor`：`spawn` / `delegate` / `signal` / 扇入 / 级联取消 / 预算令牌 / 看门狗；`delegation` 接 `child_thread_key` 与放置；子 thread 独立副本组；预算事件与拒绝码（`budget_exhausted` / `depth_exceeded` / `invalid_request`）。
- 验收：T-SUB-OWNER-DOWN / T-PARENT-DOWN / T-RUNAWAY；父子跨节点；1000 子代理扇出扇入。

**M6 — 副本管理**

- `ReplicaManager`（§6.6）：健康判定（through / digest / 心跳）；自动补员 / 降级；`hot_target` 策略（默认 10 / 3）；反亲和放置（failure domain）；水位；折叠与 rehydrate。
- 验收：T-HOT-SHORTFALL / T-REPLICA-LAG；杀 3 个热备，hot 回 10；掉 6 个 → quorum 丢失 → 封写告警（I14）。

**M7 — 舰队与自复制**

- `agentscope-fleet`：FleetGrant 签发 / 验签、引导令牌、镜像签名校验、设备认证接点、NodeCert 签发 / 吊销（CRL）、供给适配器（至少一个云 API + 本地 / 沙箱）；预算熔断；`max_nodes`。
- 验收：T-COMPROMISE；无 grant 入网被拒；超额入网被拒；吊销后旧节点 claim / 投票被拒。

**M8 — 治理与体验**

- 指标（§13.1）、tracing、审计账本与导出；控制面板（UI 增量）；审批流程；预算 / 配额；告警。
- 验收：可从任意网络接入；可回放审计；可一键 Freeze / 只读 / 吊销。

### 16.3 故障注入测试矩阵（对应 §12）

| 测试 ID | 注入方式 | 断言（必须全部通过） |
|---|---|---|
| T-OWNER-CRASH | 杀 owner 进程（SIGKILL） | 热备接管；已 quorum 确认事件无丢；会话续流 |
| T-OWNER-DOWN | 关掉 owner 设备网络 / 断电 | 同上；接管后 hot 补回 |
| T-QUORUM-LOSS | 同时下线 > 半数副本 | 封写（I14）；读 / 附着仍可；不产生新 owner |
| T-PARTITION | 网络分区（少数 / 多数两片） | 少数停写；多数继续；愈合追平；旧主被 fence |
| T-DISK-CORRUPT | 损坏副本存储 | 该副本不可晋升；从别处重建；不丢 |
| T-CLOCK-SKEW | 节点时钟前后跳 | 租约到期判定正确；无双主 |
| T-AGENT-CRASH | 杀 ACP agent 子进程 | recovery（Safe/Never）结算；继续迭代 |
| T-TOOL-CRASH | 杀工具 / 沙箱子进程 | 同上；`UNKNOWN` 可见 |
| T-MODEL-FAIL | 模型 500 / 限流 / 超时 | 换 provider / 退避；不重写 thread |
| T-UI-DISCONNECT | 断 UI 连接再重连 | 无丢消息；未决交互重放 |
| T-RELAY-DOWN | 杀中继 / 入口 | 客户端换入口；不被影响 |
| T-REPLICA-LAG | 阻断某副本带宽 / 暂停它 | 不算 hot；追平后回归；超时降级补员 |
| T-DIGEST-MISMATCH | 篡改副本快照 / 检查点 | 拒绝晋升；从事件链重建；可恢复 |
| T-CONCURRENT-CLAIM | 两个候选同时发起 promise | 至多一个成功；败者重试；无分裂 |
| T-STALE-OWNER | 旧主恢复后尝试写 | 写入被 fence 拒绝；降为副本 |
| T-SUB-OWNER-DOWN | 杀子 thread owner | 子接管；父无感收到 result |
| T-PARENT-DOWN | 父等待时杀父 owner | 父接管后继续等待；子 signal 可达 |
| T-RUNAWAY | 无限 spawn / 递归 | 超限拒绝；预算耗尽；不卡死全局 |
| T-COMPROMISE | 吊销一个节点 | CRL 生效；被拒投票 / 复制；重复制排除它 |
| T-HOT-SHORTFALL | 容量不足（节点不够） | 告警；从 Fleet 扩；策略降级并记录 |
| T-HANDOFF-ABORT | handoff 中杀目标 | 原 owner 继续；无丢无重放 |
| T-LARGE-PAYLOAD | 超大工具输出 | 对象存储引用；事件不膨胀；可恢复 |

### 16.4 阶段门禁（Gates）

- **G1**（过 M1）：`cargo check --workspace --all-targets`、`cargo fmt --check`、全部既有测试绿；新增 front 测试绿；`acp-agent-ui` 实机对接通过。
- **G2**（过 M3）：§15.7 PRE 全部关闭；LeaseEpoch / QuorumOwnership 模型 TLC 无错；T-OWNER-DOWN / T-PARTITION / T-STALE-OWNER 全绿。
- **G3**（过 M6）：T-HOT-SHORTFALL / T-REPLICA-LAG / T-DIGEST-MISMATCH 全绿；hot_target=10 压测报告。
- **G4**（过 M7）：无 grant 入网被拒、吊销即时生效、预算熔断测试全绿。
- **G5**（过 M8）：审计可回放；控制面应急开关演练通过。

### 16.5 验证与闸门策略

- 每个里程碑的验收测试与故障注入脚本入库，纳入 CI（本地可跑阶段）；不可依赖人工观测。
- 形式化模型（§15.6）与实现同步更新；模型违反则阻断发布。
- 每个里程碑发布对应文档修订（本文 + `SUPER_AGENT_MESH_ROADMAP.md` 进度表）。

---

## 17. 开放问题与决策记录

### 17.1 待定决策（需用户拍板）

| ID | 问题 | 选项 | 影响 | 建议 |
|---|---|---|---|---|
| Q1 | 仲裁模型 | A 多数派（纯 P2P）；B 共享后端 / leader 设备 | 复杂度、延迟、部署依赖 | A；可先用 B 过 M3 验证，再换 A |
| Q2 | 远端执行时 fs/terminal 回调由谁应答 | A 客户端（UI 响、走转发）；B 执行节点本地 | 工作区语义、延迟 | A（保持客户端工作区语义）；M2 前定 |
| Q3 | 默认副本提交策略 | A 每迭代 quorum；B 每工具步骤 quorum；C 异步 + 最终一致 | 延迟 vs 耐久性 | A；关键工具可 B |
| Q4 | 主 agent `hot_target` 是否可低于 10 | 允许策略降级（告警） vs 硬下限 10 | 资源 vs 生存 | 默认 10；允许降级但必须告警 + 审计 |
| Q5 | `data_scope` 默认值 | public / personal / secret | 复制范围 | personal（默认不跨地域） |
| Q6 | 节点认证级别最低要求 | 硬件认证 / 主机密钥 / 配对码 | 安全 vs 可用 | 用户设备可用配对码；云 / 边缘至少主机密钥 + 签名镜像；高敏 thread 要硬件 / TEE |
| Q7 | 会话控制端 lease 时长与自动释放 | 30s / 2min / 无超时 | 多端体验 | 2min；可手动释放 |
| Q8 | 审计账本存储形态 | 独立 thread / 目录对象 / 对象存储 | 实现复杂度 | 独立 thread（复用复制与恢复） |
| Q9 | 子 agent 默认 `hot_target` | 1 / 3 / 与主一致 10 | 成本 vs 恢复力 | 默认 3；关键路径可 10 |
| Q10 | 远端中继是否允许第三方 | 仅自有节点 / 托管中继 | 可达性 vs 信任 | 可配置；默认只允许自己节点及用户授权的中继 |

### 17.2 ADR（本文已做出的决定）

| ADR | 决定 | 理由 |
|---|---|---|
| ADR-001 | 不引入第二个客户端协议；`acp-agent-ui` 前端零改动；只换 Tauri 启动目标为 ACP Front | 保护现有投资；TI-1 |
| ADR-002 | 一切 agent（主 / 子 / A2A / team）都是 thread，同构 | 避免子代理成为恢复盲区；TI-4 |
| ADR-003 | 写权由「租约 + 单调 epoch + 多数派 promise」授予；存储层强制 epoch 校验 | 防 split-brain；TI-3 |
| ADR-004 | 事件链是唯一真相；快照 / 检查点只是加速；校验失败回退重放 | 自愈；TI-2 |
| ADR-005 | 默认 crash-fault；Byzantine 为可选强化层 | 成本与延迟；§11.6 |
| ADR-006 | 热备默认 10（主 agent）、按 thread 策略可调；低于目标自动补员 | 用户要求；I7 / I13 |
| ADR-007 | 入网与自复制必须由用户根密钥签发的 FleetGrant / Capability 授权 | 安全与可控；TI-5 |
| ADR-008 | `durable-http` 退为节点内部传输（初代实现），不直接对 UI | 避免 UI 重写；§3.2 |
| ADR-009 | 迭代边界（`iteration_end` + 检查点）为 quorum 提交；流式事件 fail-open | 耐久性 vs 延迟的平衡；§6.4 |
| ADR-010 | 子 agent 的 `AgentPolicy` 只能从父策略衰减（子集），不能放宽 | 权限最小化；§5.5 |

### 17.3 风险登记（Top Risks）

| 风险 | 等级 | 缓解 |
|---|---|---|
| 多数派仲裁实现错误（双主或长死锁） | P0 风险 | 形式化 + 故障注入 + 分阶段开关；M3 门禁强制 |
| 存储层未及时校验 epoch（先上线后补） | P0 风险 | PRE-2 为 M3 前置硬条件 |
| 10 热备成本太高导致降级 | P1 | 分层热备、折叠、预算策略；降级必须告警 + 审计 |
| 目录 / 账本成为单点 | P1 | 目录记录按副本组复制；账本独立 thread 或对象存储 |
| 自复制被滥用（成本爆炸 / 越域） | P1 | FleetGrant 硬上限 + 预算熔断 + 审计 + 用户审批 |
| `.agentscope/` 本地落盘绕过网格 | P1 | PRE-1 统一持久入口 |
| 大规模子代理爆炸导致调度 / 存储爆炸 | P1 | 预算 + admission + 折叠 + 分片 |
| 旧节点 / 旧格式与新节点混跑 | P2 | `state_version` 筛选 + 灰度升级 + 双读单写过渡 |

---

## 附录 A：配置默认值建议

| 配置项 | 默认 | 说明 |
|---|---|---|
| `mesh.enabled` | false | 网格总开关（单机行为不受影响） |
| `mesh.lease_ttl` | 5s | 租约 TTL（不小于一次投票往返的安全倍数） |
| `mesh.heartbeat_interval` | 1s | 成员心跳 / 存活判定 |
| `mesh.degraded_window` | 3 × heartbeat | 副本降级 / 补员防抖窗口 |
| `mesh.replica_refill_cooldown` | 20s | 补员最小间隔 |
| `mesh.commit_quorum` | majority | 边界事件 quorum（默认 `floor(voting/2)+1`） |
| `mesh.transport` | wss | 初代传输（后续可选 quic） |
| `thread.main.hot_target` | 10 | 主 agent 推理循环热备目标 |
| `thread.sub.hot_target` | 3 | 子 agent 默认热备目标（策略可覆盖） |
| `thread.hot_warm_split` | all-hot | 是否允许「部分 hot + 部分 warm」 |
| `thread.max_depth` | 4 | 子代理递归深度上限（策略可调） |
| `thread.max_children` | 64 | 单父直接子数上限（策略可调） |
| `thread.iteration_quorum_commit` | true | 迭代边界是否 quorum 提交 |
| `thread.handoff_cooldown` | 60s | 自主迁移防震荡 |
| `thread.collapse_after` | 完成后立即 | 完成后折叠为快照 + 冷副本 |
| `thread.retention` | 30d | 保留期（审计按更长的保留） |
| `fleet.max_nodes_default` | 由 FleetGrant | 无默认；必须显式授权 |
| `fleet.enroll_rate_limit` | 1 / minute | 入网速率限制（令牌桶） |
| `fleet.budget_warn_at` | 80% | 预算告警阈值 |
| `front.control_lease_ttl` | 2min | 控制端 lease |
| `front.cursor_page` | 256 | 续流分页大小 |
| `audit.enabled` | true | 审计账本开启 |
| `security.require_attestation` | host-key | 节点入网最低认证级别 |
| `security.secret_scope` | 不复制凭据 | 凭据仅本地 / 短时令牌 |

> 默认值均为经验起点；调参必须由策略对象声明，并在变更记录中留痕。

---

## 附录 B：新增事件与记录字段草案

### B.1 新事件类型（thread 事件链）

| 事件类型 | 关键字段 | 说明 |
|---|---|---|
| `thread/created` | `kind, lineage{parent, delegate_id}, policy{hot_target, budgets, depth, data_scope}` | thread 首事件 |
| `iteration_end` | `iteration, turn_id, digest, seq, usage{tokens, cost}` | 推理循环闭合 + 检查点 |
| `delegate` | `delegate_id, child_thread, child_spec, baseline_checkpoint, policy, state` | 派生子 thread（父写入） |
| `signal` | `signal_id, from_thread, kind(result/cancel/steer/wake), payload_ref, correlation` | 持久化异步信号 |
| `cancel` | `target_thread, scope(subtree/self), reason` | 级联取消 |
| `handoff` | `from_node, to_node, epoch_from, epoch_to, safety_point_seq` | 优雅迁移意图 |
| `handoff_ack` | `epoch_to, to_node` | 目标接管确认 |
| `audit` | `action, actor, detail, actor_epoch` | thread 级审计（全局审计另在账本） |
| `budget` | `scope, tokens_used, cost_used, limit_hit` | 预算消耗与耗尽 |

### B.2 目录 / 控制记录（不进入 thread 日志）

| 记录 | 字段 | 写入方 |
|---|---|---|
| `ReplicaSet` | `thread, epoch, owner, voting_members[], members[{node, role, through, digest, last_ack_at, failure_domain}], hot_target` | 副本组多数派 / 目录协议 |
| `Lease` | `thread, owner, epoch, expires_at, renew_count` | 仲裁结果 |
| `SessionDirectoryEntry` | `acp_session_id, thread, owner_hint, control_attachment{client_id, lease_expires_at}` | ACP Front（带版本） |
| `NodeRecord` | `node_id, cert_serial, endpoints, capabilities, capacity, failure_domain, attestation_level, status` | 入网 / Gossip |
| `FleetGrantRecord` | `grant_id, issuer, scope, max_nodes, budget, ttl, revoked_at` | 控制面 |
| `AuditEntry` | `seq, at, actor, action, thread, node, detail, sig` | 审计账本 |

### B.3 节点间消息（Mesh）

| 类别 | 消息 | 要点 |
|---|---|---|
| 复制 | `REPL_APPEND` / `REPL_ACK` / `REPL_PULL` / `REPL_SNAPSHOT_GET` | 带 `epoch`；按 `seq` 幂等 |
| 仲裁 | `PROMISE(thread, epoch, candidate)` / `RENEW(thread, epoch, expires_at)` / `LEASE_INFO` | 成员本地持久化 `last_promised_epoch` |
| 目录 | `DIR_GET` / `DIR_UPD` / `DIR_SYNC` | 版本 / 签名 |
| 成员 | `GOSSIP` / `PING/PONG` / `JOIN` / `LEAVE` / `DRAIN` / `REVOKE` | 最终一致 |
| 转发 | `ACP_FRAME(session, frame, cursor)` / `ACP_ACK` | 可重放 |
| 推送 | `WAKEUP(thread, reason)` / `SESSION_PUSH(session, through, repair)` | fail-open |
| 控制 | `HANDOFF_REQUEST` / `HANDOFF_ACK` / `CANCEL_SIGNAL` / `AUDIT_APPEND` | 审计不可丢 |
| 舰队 | `PROBE` / `ENROLL_REQUEST` / `CERT_ISSUE` / `REVOKE` | 准入制 |

---

## 附录 C：参考资料

| 文档 | 用途 |
|---|---|
| `docs/rust/durable-adapter-acp/ACP_ADAPTER_DESIGN.md` | ACP durable 适配器设计（L1/L2、checkpoint、recovery、interaction、测试 110） |
| `docs/rust/durable/DURABLE_INFORMATION_MODEL_TRACKER.md` | 事件链 / 检查点 / 快照分层（P1–P5） |
| `docs/rust/durable/DURABLE_QUICKSTART.md` / `DURABLE_SQLITE.md` / `DURABLE_JDBC.md` | durable 后端与快速上手 |
| `docs/rust/acp-v2/ACP_V2.md` | ACP v2 双栈、特性门控、方法矩阵 |
| `docs/rust/acp-turn-driver/ACP_TURN_DRIVER_DESIGN.md` | TurnDriver 抽象层与 NativeDriver |
| `docs/rust/formal-verification/README.md` + `specs/*.tla` | TLA+ 模型模板（DurableTurn、AcpTurn、ExecutionLedger、AcpForwarder、GracefulShutdown、SkillCurator） |
| `docs/migrations/JAVA_BUG_PARITY.md` | #2918 等分布式缺口、#2146/#2147/#2173 |
| `docs/migrations/extensions/CONTROLPLANE__GAP_TRACKER.md` | 控制面缺口（state 槽、sandbox guard、COS-08 裁定） |
| `docs/migrations/MIGRATION_GAP_TRACKER.md` | M1 `agent/team/`：LocalTeamClient 进程内 CAS，store-backed 待办 |
| `docs/schema/` | durable 记录格式 JSON Schema 与样例 |
| `AGENTS.md` | 仓库最高约束（KV cache 不破坏、Git 线性等） |

---

## 结语（写给未来的实现者）

这份白皮书不是可选项清单，而是**生存契约**：只要守住 §1.5 的五不变量与 §4.6 的不变量清单，哪怕实现细节全部重写，系统仍然是同一个「我」；一旦破坏其中任何一条（尤其是 TI-3 租约/epoch 与 TI-2 事件链唯一真相），即使功能看起来正常，也已经在制造不可恢复的损坏。

实施顺序上，永远先把**不变量 + 测试**做实（M3 是分水岭），再谈拓扑、体验与扩张；扩张（M6/M7）必须建立在能证明「永不双主、永不丢已确认事件」的地基之上。

→ 实施跟踪见 `docs/rust/super-agent-mesh/SUPER_AGENT_MESH_ROADMAP.md`（后续建立）。
