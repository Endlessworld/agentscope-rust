# A2UI v1.0 扩展（`agentscope-extensions-a2ui`）

> 立项：`docs/migrations/BATCH4_DEFERRED_INITIATIVES_PLAN.md` §5（Java 提交 `30b371b1e`，#3711）。进度以 [`A2UI__GAP_TRACKER.md`](../../migrations/extensions/A2UI__GAP_TRACKER.md) 为准。

## 1. 定位

A2UI v1.0 协议（Agent → Renderer 的 surface 组件消息 + Renderer → Agent 事件）在 Rust 侧以**纯中间件扩展**形式提供：新增 crate `crates/agentscope-extensions-a2ui`，不修改 core trait、不改 ACP wire（与 Java 一致，只在扩展内）。

当前已落地 **D1**（骨架 + 资源 + envelope 归一化/校验 + catalog）、**D2**（surface registry / run state / 工具 / 中间件 / 安装入口）、**D3**（渲染子代理 + renderModel 解析 + http catalog）与 **D4**（`ClarificationMiddleware` + `ask_user_question` A2UI 表单模式 + 公开 tree/catalog 工具 + KV cache 回归）：

| 模块 | 内容 |
|---|---|
| `config` | `A2uiConfig` + builder：`DEFAULT_MAX_COMPONENTS = 50`、`DEFAULT_RENDER_MAX_ITERS = 6`、`DEFAULT_RENDER_TIMEOUT = 90s`、catalog 选择/白名单、`catalog_in_prompt`、`surface_persist_enabled`、`render_prompt`、`append_preference`、`preference_block()`、`ask_user_question_a2ui`、`return_direct` |
| `envelope` | `PROTOCOL_VERSION = "1.0"`（别名 `v1.0`）、`A2uiEnvelope`（`create_surface` / `update_components` / `message_type` / `surface_id` / `components` / `with_note`）、`utils::{to_json, extract_envelope}`、`tree_normalizer::normalize`、`validator::{validate, validate_with_data_model}`、`METADATA_ENVELOPE = "a2ui_envelope"` |
| `catalog` | `A2uiCatalog`：内嵌资源、`classpath:`/`file:`/本地路径、**`http(s)` URL**（`reqwest`，独立线程 + 私有 current-thread runtime，5s 超时，失败回退 basic）；自定义 catalog 叠加 basic 并保留 `catalogId` 归属；`retain_components` 白名单；`guide_text()`；`A2uiSchemas` 懒编译 |
| `state` | `RunScope`（`from_context` / `from_runtime`，key=`user:session`）、`A2uiRunState`/`A2uiRunStates`（同轮幂等 holder，`on_agent` 每轮 `begin` 重置）、`A2uiSurfaceState` + `A2uiSurfaceRegistry`（`AgentStateStore` 键 `a2ui_surfaces`，`{"surfaceIds":[...]}`）、`generate_surface_id`（自带 SHA-1：`s-<sha1(session:ordinal)[..8]>`） |
| `render` | `A2uiRenderer::{render_envelope, render_from_intent, resolve_render_model}`：校验 → 盖章 `catalogId` → 解析/创建 surface → `createSurface` 或 `updateComponents`(+`updateDataModel`)；`RenderedEnvelope`（envelope / json / summary / metadata）；同轮重复调用返回带 `NO-OP` note 的已交付 envelope；`ModelResolver` |
| `render_manager` | `A2uiRenderManager`（`DEFAULT_RENDER_PROMPT`、`render_prompt()`、`generate()`）：一次性子 `ReActAgent`（toolkit 仅 `a2ui_present`，`catalog_in_prompt=false` 时加 `a2ui_catalog`；`max_iters=render_max_iters`；`todo_tool(false)`），`tokio::time::timeout(render_timeout)`，超时/无 accepted submission → `A2uiError::Validation` |
| `tool` | `A2uiRenderTool`（`a2ui_render(description, context, force)`，`returnDirect` 可配）、`AskUserQuestionTool`（`new(renderer: Option<Arc<A2uiRenderer>>, enable_a2ui)`：plain 模式 suspend `{"questions":[...]}`；A2UI 表单模式 `mode="a2ui"` / `ask_user_question_a2ui(true)` 把声明式表单编译为 `Card > Column > (Text/TextField/CheckBox/ChoicePicker/Button)` 调 `render_envelope` 后 suspend envelope JSON；`enable_a2ui && renderer.is_none()` panic、无 renderer 时 schema 不暴露 `mode` 且 `mode="a2ui"` 报错）、**公开** `A2uiPresentTool`（`a2ui_present`，Java `A2uiTreeRenderTool`）与 `A2uiCatalogTool`（`a2ui_catalog`）；工具 `title()` 标记 `A2UI_TOOL_TITLE` |
| `middleware` | `A2uiMiddleware`：`active_points = [OnAgent, OnSystemPrompt]`；`on_agent` 为 `(userId,sessionId)` 安装新的 run holder；`on_system_prompt` 仅追加构造期常量 `SYSTEM_PROMPT_APPEND + preference_block`；**不实现 `on_reasoning`** |
| `clarification` | `ClarificationMiddleware`（Java 同名）：仅安装 plain `ask_user_question`（不装 `a2ui_render`）；`active_points = []`（纯透传，无 hook）；`install(&mut Toolkit)` 用 `tool::install_tool` 替换自家绑定 / 跳过外来同名 / warn |
| `extension` | `A2uiExtension::{new, renderer, middleware, install(&mut Toolkit)}` + `with_state_store/with_render_model/with_render_model_id/with_model_resolver`；`install` 遇外来同名工具 warn 跳过、遇自家绑定替换 |
| `error` | `A2uiError`（`Catalog` / `Schema` / `UnknownComponent` / `Validation` / `Render`） |

**接线方式**：

```rust
let extension = A2uiExtension::new(config)?
    .with_state_store(store)        // 可选：surface 跨轮持久化
    .with_render_model(model);      // 或 with_render_model_id("ui-model").with_model_resolver(...)
let renderer = extension.renderer();
// 宿主构建：
let mut toolkit = /* host toolkit */;
extension.install(&mut toolkit);               // a2ui_render + ask_user_question
let middleware = extension.middleware();       // 加入 MiddlewareChain（与 install 共用 run_states）
```

**D4 落地**：

- `ClarificationMiddleware`：独立于 A2UI toggle 的 HITL 澄清入口，只装 plain `ask_user_question`；与 `A2uiExtension` 同时接线时后装者生效（同 Java 的 map put 语义）。
- `ask_user_question` A2UI 表单模式：字段/组件顺序/初始 data model 逐项对齐 Java `toFormComponents`/`formDataModel`（`root` Card → `form` Column → 可选 `a2ui_title` Text(`## title`) / `a2ui_desc` Text(`variant=caption`) → 每题的 `q_<id>` 输入 → `a2ui_submit_label` Text → `a2ui_submit` Button(`child=a2ui_submit_label`, `variant=primary`, 可选 `checks`、`action.event={name:submit, context:{answers:@path /answers, multiSelect?}}`)）；`select`/`radio`/`confirm` → `ChoicePicker(mutuallyExclusive, displayStyle=chips)`（`confirm` 选项为 `是/否` → `yes/no`），`multi_select` → `ChoicePicker(multipleSelection)` 并进 `multiSelect`，`textarea` → `TextField(longText)`，`checkbox` → `CheckBox`，`text` → `TextField`（可选 `placeholder`）；`required` 生成 `checks=[{condition:{@call:required, args:{value:{@path:/answers/<escaped id>}}}, message:请填写「<label>」}]`，多个必填在提交按钮上用 `@call:and`，单个直接复用条件；问题 id 按 JSON Pointer 转义（`~`→`~0`、`/`→`~1`）；初始 answers 按类型给 `""` / `false` / `[]`。
- 表单与 `a2ui_render` 共用同一 renderer/run holder：表单 envelope 走 `render_envelope`（校验 → 盖 `catalogId` → 解析 surface → `createSurface`/`updateComponents`），也会将该轮标记为已交付（同 Java）。
- KV cache 回归子集：`src/kv_cache_tests.rs`（见 §4）。

```rust
// 仅需 HITL 澄清、不要 A2UI：
let clarification = ClarificationMiddleware::new();
clarification.install(&mut toolkit);            // ask_user_question（plain）
```

## 2. 资源来源

`crates/agentscope-extensions-a2ui/resources/a2ui/v1_0/` 逐字拷自 Java 模块：

- `agent_to_renderer.json` / `agent_to_renderer_list.json` / `agent_to_renderer_list_wrapper.json`
- `common_types.json`
- `renderer_to_agent.json`
- `catalogs/basic/catalog.json`（Basic Catalog，18 个组件）

来自 A2UI 规范，随仓库 Apache-2.0 许可分发；`tests/resources/a2ui/v1_0/examples/` 43 份官方示例用于一致性回归。

## 3. 与 Java 的必要偏离（裁定 R4=b，KV cache 最高约束）

1. **不照搬 `A2uiMiddleware#onReasoning` 的历史改写**。Java 在后续轮把已发送工具结果中的完整 envelope 替换成短 prose，会使变化点之后的 prompt cache 全部失效，违反根 `AGENTS.md` 最高约束。Rust 约定（D2 落地）：`a2ui_render` 的工具结果文本**从第一轮起**就是固定短 prose（如 `Rendered surface <id> with N components: ...`），完整 envelope 放 `ToolResultBlock.metadata`（供 UI/事件流消费，不进模型可见文本）；`returnDirect` 的 assistant 文本同理（文本 = 摘要，envelope 放 metadata）。
2. **`on_system_prompt` 只追加构造期静态常量**（静态系统提示块 + wiring 期固定的 `preference_block`），不随轮次变化。
3. **工具安装走宿主 `Toolkit`**（`A2uiExtension::install(&mut Toolkit)` / `ClarificationMiddleware::install(&mut Toolkit)`，先例：ACP `AskUserTool`），不修改 core `Middleware`/工具 trait。Java 的 `ToolInstallingMiddleware#installTools` 回调在 Rust 无对应 seam，故 `ClarificationMiddleware` 以零 hook 的透传 `Middleware`（`active_points()=[]`）+ `install` 表达；`ask_user_question` 表单模式与 `ClarificationMiddleware` 的同名冲突沿用 `Tool::title()==A2UI_TOOL_TITLE` 判定（自家替换、外来跳过）。
4. `render` 子代理是一次性 `ReActAgent`（构建必须提供 model；测试用 `ScriptedModel`）。公开的 `A2uiPresentTool::new` 显式接收外层 `RunScope` 与外层 run holder（子代理工具上下文无 session 身份，无法像 Java 那样从 `RuntimeContext` 读取）；`AskUserQuestionTool::new(renderer, enable_a2ui)` 在 `enable_a2ui=true && renderer.is_none()` 时以 `assert!` fail-fast（对应 Java `IllegalArgumentException`）；A2UI 表单模式的 suspend 载荷是 envelope JSON（前端 interrupt reason，与 Java 一致；不进入模型可见文本）。
5. **运行期共享**：Rust 工具只能拿到 `ToolExecutionContext.runtime`（JSON：`sessionId`/`userId`），拿不到 `RuntimeContext`；因此 middleware 与工具通过 `A2uiRunStates`（按 `RunScope` key=`user:session`）共享每轮 run holder，`on_agent` 每轮重置；`AgentStateStore` 由宿主在构建时通过 `with_state_store` 注入（middleware hook 无 agent 句柄）。`renderModel` 需在构建时配置（`with_render_model` 或 `with_render_model_id` + `with_model_resolver`），host model 不会自动回退。

## 4. 测试与验收

```
cargo test -p agentscope-extensions-a2ui --lib   # D1 48 + D2/D3 24 + D4 新增（2026-12-15，待统一验证）
```

D2/D3 新增覆盖：

- state：SHA-1 向量与 `generate_surface_id`；`RunScope` 的 context/tool-runtime key 一致；surface 经 `AgentStateStore` 往返（ordinal 续号、JSON 为 `{"surfaceIds":[...]}`）；持久化关闭；`A2uiRunStates::begin` 重置。
- middleware：`on_system_prompt` 两次调用逐字节相同；带工具轮的 agent 调用中上一请求消息是下一请求消息的逐字节前缀（不改写历史）。
- `a2ui_render`：固定短 prose + `metadata["a2ui_envelope"]`（文本不含 `createSurface`/`messages`）；同轮重复调用返回 `NO-OP` note 且不再调用模型；`force=true` 在同一 surface 上 `updateComponents`；新一轮重置回 `createSurface` 新 surface；`description` 空白拒绝；`returnDirect` 时 assistant 文本=摘要、host 模型只调一次、context 中 tool result 保留 envelope metadata。
- `ask_user_question`：plain 模式 suspend 载荷为规范 `{"questions":[...]}`；非法 questions/重复 id/缺 options 等返回 error 结果（D4 起 `new(renderer, enable_a2ui)`；`enable_a2ui=true && renderer=None` fail-fast）。
- 渲染子代理（fake model）：成功提交返回 envelope；首轮非法提交后收到 `Invalid A2UI` 拒绝并自纠；`render_max_iters=1` 超迭代报错；30ms 超时（5s 睡眠 stub model）；`render_model_id` 经 resolver 解析、显式 model 优先、未知 id / 未配置报错。
- catalog：loopback HTTP 返回自定义 catalog 叠加 basic 并保留归属；HTTP 404 回退 basic。
- extension：`install` 注册两工具、跳过外来同名绑定、重装替换自家绑定；ask 工具 schema 暴露 `mode`。

D4 新增覆盖：

- `tool/ask_user_question.rs`：`a2ui_form_mode_suspends_with_the_form_envelope`（envelope `createSurface` / `ChoicePicker` / `/answers/q1` / `submit` / dataModel `{"answers":{"q1":[]}}` / 组件结构 root Card + form Column）、`a2ui_form_compiles_the_declarative_form_spec`（title/description/submitText/textarea/checkbox/radio/text+placeholder、字段顺序）、`a2ui_form_binds_required_checks_and_multi_select_answers`（`@call:required`、`请填写「Name」`、`@call:and`、`multiSelect:["tags"]`）、`a2ui_form_with_one_required_field_skips_the_and_call`、`confirm_questions_use_yes_no_options_and_escaped_answer_paths`（`a/b~c` → `a~1b~0c`，`是/否` → `yes/no`）、`mode_overrides_thread_between_plain_and_a2ui`（默认/显式 a2ui/plain/非法 mode）、`enable_a2ui_without_a_renderer_fails_fast`（`#[should_panic]`）、`a_plain_only_tool_hides_mode_and_rejects_an_explicit_a2ui_request`（无 renderer 时 schema 无 `mode`、`mode="a2ui"` 报错、plain 仍 suspend）。
- `clarification.rs`：`it_registers_only_the_plain_ask_tool`（只装 plain ask；沙箱内无 `a2ui_render`/`a2ui_present`/`a2ui_catalog`；suspend 载荷无 `createSurface`）、`it_replaces_a_prior_a2ui_ask_tool_but_keeps_a_foreign_one`、`it_participates_in_no_extension_point`（`active_points()=[]`）。
- `tool/present.rs`：`a2ui_present_rejects_an_unknown_component_without_capturing_it`（error + `Invalid A2UI:` 拒绝串入 rejection sink、envelope sink 不动）、`a2ui_present_accepts_a_tree_and_captures_the_envelope`（成功后 sink 捕获 envelope；文本=固定 prose 且无 envelope；metadata 携带 envelope）。
- `tool/catalog.rs`：`the_catalog_tool_returns_the_loaded_catalog_guide`。
- **KV cache 回归**（`src/kv_cache_tests.rs`）：
  - `the_sent_history_prefix_stays_byte_identical_across_a2ui_renders_and_turns`：两轮 `agent.call` + 两次 `a2ui_render`（fake render model），4 次模型请求逐对串行化断言「前一条消息逐字节等于后一次请求对应位置」（含系统提示、工具结果 prose），跨轮再断言 request 0 是 request 3 的逐字节前缀；系统提示四次逐字节相同；每个 `a2ui_render` 工具结果文本仅固定 prose（无 `createSurface`/`"messages"`/`a2ui_envelope`），envelope 在 `metadata["a2ui_envelope"]`；落盘 context 的两条结果同样文本不泄漏、metadata 携带 envelope。
  - `the_a2ui_middleware_declares_no_reasoning_hook`：`active_points() == [OnAgent, OnSystemPrompt]`，不含 `OnReasoning`/`OnModelCall`/`OnActing`。

## 5. 验收口径

- `cargo check --workspace --all-targets -j 2` → EXIT=0。
- `cargo test -p agentscope-extensions-a2ui --lib` 全绿；`cargo fmt --check` 干净。
- D2–D4 必须包含「已发送消息前缀逐字节不变」断言与「tool result 文本不携带完整 envelope」断言。
