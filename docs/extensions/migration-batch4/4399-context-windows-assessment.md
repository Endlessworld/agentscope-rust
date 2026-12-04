# #4399 上下文窗口三件套与 `model/catalog` 的关系评估

> 评估日期 2026-12-04。结论建立在当前代码：`crates/agentscope-core/src/model/catalog/*`、
> `crates/agentscope-core/src/model/context_windows.rs`、
> `crates/agentscope-harness/src/agent/context/{learned_windows,builder}.rs`。

## 结论

**不是功能重复，是分层。** 四者职责互不重叠，但**同一事实（某模型的上下文窗口）有四个来源**，
必须固定优先级，否则会变成多份真相源。

| 组件 | 职责 | 数据来源 |
| --- | --- | --- |
| `model/catalog` | 模型元数据的**权威目录**（窗口、max_output、模态、结构化输出、定价…），`ModelDescriptor` 通过 `CatalogAwareModel` 覆写 `Model::context_window_size()` / `max_output_tokens()` | models.dev 快照 + 本地归一化规则（`resolve.rs`） |
| `ModelContextWindows`（`context_windows.rs`） | 目录**不可用/未命中**时的离线静态前缀表；`DEFAULT_CONTEXT_WINDOW` 的定义处 | 手写常量表 |
| `LearnedContextWindows` | 运行时从 provider 溢出错误**学习**真实上限；只在模型自己声明 0 时生效 | 进程级 LRU（64 条） |
| `HarnessContextBuilder` | **消费者**：把可用窗口换算成输入预算（预留输出 + 安全边际 + 学习值） | 只读上面三者 |

固定优先级（现状即如此）：

1. `CatalogAwareModel` / 适配器里的 `descriptor_for(...)` —— 目录命中即为**声明窗口**。
2. 目录未命中 → 适配器的 `resolve_context_window(name)`（静态表，未知回落 `DEFAULT_CONTEXT_WINDOW`）。
3. `LearnedContextWindows::effective_window(model)` —— 仅当 1/2 都给出 0 时用到学习值。
4. `HarnessContextBuilder` 在 `window == 0` 时用 `FALLBACK_INPUT_TOKENS = 64_000` 作为输入预算。

## 真正的重复点（已处理 / 已定性）

1. **未知窗口的输入预算**：`HarnessContextBuilder` 原来直接用 `DEFAULT_CONTEXT_WINDOW = 256_000`，
   与静态表的“未知即 256k”重复放大。已改为 `FALLBACK_INPUT_TOKENS = 64_000`（保守起步）。
2. **静态表不应继续长条目**：具体模型（gpt-6 / claude-*-5 / grok-4.x）属于 models.dev 目录，
   逐条搬进 `CONTEXT_WINDOW_TABLE` 会形成第二/第三份真相源。本轮只补算法（命名空间容忍），
   不新增模型条目。

## 已知缺口（未修，需裁定）

- 适配器在目录未命中时用 `resolve_context_window` 报出一个**非零**的声明窗口（未知 → 256k），
  于是 `LearnedContextWindows` 的「声明为 0 才学习」永远不成立：真正很小的未知模型会先被
  256k 预算打一次 400，却学不到真实上限。若要让「保守起步 + 溢出后学习」闭环成立，
  需要让静态表在未知时返回 0（或让适配器区分「表命中」与「未知」），这会改变所有
  `Model::context_window_size()` 的取值与既有断言，属于行为变更而非补缺，本轮未做。
