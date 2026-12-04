# 上下文压缩：用户故事与场景

本文档描述当前上下文压缩机制（对话内自压缩）的用户故事与验收场景。
适用范围：`agentscope-harness` 的 `ContextPressureMiddleware`、`compact_conversation` 工具、`agentscope_core::message::keep_recent_tail`，以及宿主侧的接线与兼容约定。

## 背景与角色

### 角色

- **终端用户**：长会话的使用者。关心对话不因上下文超限而中断、历史不被无声改写、压缩后工作能继续。
- **模型**：生成回复与会话压缩的主体。它既是判断「要不要压缩」的被提示者，也是六段交接记录的撰写者。
- **宿主开发者**：把 harness 集成进 IDE / CLI / ACP 的工程侧。关心阈值可配置、行为可观测、压缩路径单一、与既有实现兼容。

### 压缩流程

1. 每次模型请求返回后，宿主记录 provider 给出的 `usage.input_tokens`——这是判断上下文是否超限的**唯一**依据，不做本地文本估算。
2. `ContextPressureMiddleware::on_reasoning_result` 读取该读数，与阈值比较；阈值取配置的 `trigger_tokens`，未配置则取模型窗口的 85%。
3. 越阈值时，中间件只在**下一次**模型请求的尾部追加一条提示消息；提示不写入会话状态，也不改动 `messages[0]`。
4. 模型读到提示，调用 `compact_conversation(summary, keep_last, checkpoint?)`；`summary` 是模型自己撰写的六段工作交接记录。
5. `on_acting` 拦截这次 tool_call：不执行真实工具，而是向 agent 循环提交一个「结构性裁剪」请求（携带 `keep_last`），并跳过紧随其后的那次 usage 读数（防抖）。
6. 循环用 `agentscope_core::message::keep_recent_tail` 对**本轮真实历史**裁剪：保留固定前缀（到最后一个 System 消息，字节不变，保 prefix cache）+ 最近 `keep_last` 条，且绝不拆散 tool_use / tool_result 配对。
7. 交接记录作为合成 tool_result 写回，模型从交接记录继续本轮推理。
8. 全程不调用第二个模型；`summary` 缺失或空白时调用失败、提示保留、下一轮再次提示。

---

## A 触发与阈值

### US-01 阈值只来自 provider 的 usage 读数

**故事**：作为宿主开发者，我希望阈值判断只使用我配置的 `trigger_tokens` 与 provider 返回的 `usage`，以便压缩行为可预测、不受本地分词器偏差影响。

**场景**：Given 压缩配置 `trigger_tokens = 80000`、模型窗口 200000；When 一次推理返回 `usage.input_tokens = 81000`；Then 中间件判定「已越阈值」，整个判定过程中没有读取任何文本长度估算值。

**验收**：

- 越阈值结论只由 usage 读数与阈值决定；
- 历史文本变长或变短但 usage 不变时，判定结果保持一致。

**用例**：`the_usage_only_threshold_comes_from_the_config`

### US-02 未配置阈值时回落到窗口比例

**故事**：作为宿主开发者，我希望没有配置 `trigger_tokens` 时按模型窗口的 85% 推导阈值，以便默认配置下就有合理的触发点。

**场景**：Given `trigger_tokens` 未配置、模型窗口 200000；When 中间件构造并计算有效阈值；Then 有效阈值为 170000（窗口 × 0.85）。

**验收**：

- 未配置时有效阈值等于窗口比例推导值；
- 配置了正数 `trigger_tokens` 时该比例完全不参与。

**用例**：`an_unknown_threshold_falls_back_to_the_window_ratio`

### US-03 窗口与阈值都为零时永不提示

**故事**：作为宿主开发者，我希望窗口与阈值都为 0（未知容量的模型）时永不提示，以便不会对容量不明的模型盲目压缩。

**场景**：Given `window = 0` 且 `trigger_tokens = 0`；When 一次推理返回了很大的 usage；Then 不注入提示，也不产生任何压缩调用拦截。

**验收**：

- 请求尾部没有提示消息；
- 本轮不产生裁剪请求。

**用例**：`a_zero_window_and_zero_threshold_never_prompt`

### US-04 读数在阈值以下不打扰

**故事**：作为终端用户，我希望上下文还有余量时不要被压缩打断，以便正常对话节奏不被破坏。

**场景**：Given `usage.input_tokens` 明显低于阈值；When `on_reasoning_result` 执行；Then 不注入任何提示，下一次请求与平常完全一致。

**验收**：

- 注入结果为空；
- 会话状态与历史条数不变。

**用例**：`usage_below_the_threshold_does_not_prompt`

### US-05 没有 usage 时不猜

**故事**：作为终端用户，我希望 provider 未返回 usage（某些流式响应不带统计）时不要凭空压缩，以便压缩只在有证据时发生。

**场景**：Given 助手消息缺少 usage 字段；When `on_reasoning_result` 执行；Then 视为「无读数」，不提示、不报错，本轮与后续轮次照常进行。

**验收**：

- 无提示注入；
- 缺失 usage 不产生错误事件。

**用例**：`a_missing_usage_never_prompts`

### US-06 usage 为零不当作真实读数

**故事**：作为模型，我希望宿主不要把 `input_tokens = 0` 当作有效读数，以便自定义 provider 返回 0 时不会触发无意义的压缩。

**场景**：Given 推理返回 `usage.input_tokens = 0`；When 中间件判断阈值；Then 忽略该读数，不提示；后续出现正常读数时仍按正常规则判断。

**验收**：

- 0 读数不产生提示；
- 0 读数不会把「上次读数」记成 0 而影响下一次判定。

**用例**：`a_zero_usage_reading_never_prompts`

---

## B 提示注入

### US-07 提示追加在请求尾部

**故事**：作为模型，我希望提示出现在下一次请求的末尾而不是开头，以便我已经建立的上下文前缀保持稳定、缓存不被击穿。

**场景**：Given 历史已有 System 开头与多轮对话；When 越阈值后构造下一次模型请求；Then 提示作为请求的最后一个元素追加，`messages[0]` 与既有前缀字节完全不变。

**验收**：

- 请求最后一条是提示；
- 提示之前的元素序列与注入前逐字节一致。

**用例**：`the_reminder_is_appended_to_the_request_tail`

### US-08 预算充足时请求保持原样

**故事**：作为宿主开发者，我希望未越阈值时请求体与「没有中间件」时完全一致，以便排查问题时不受额外元素干扰。

**场景**：Given 预算充足；When 中间件参与构造请求；Then 请求的消息数量与内容同无中间件时相同。

**验收**：

- 无提示元素；
- 消息条数与原始历史一致。

**用例**：`no_reminder_is_injected_when_the_budget_is_fine`

### US-09 提示不进入运行时状态

**故事**：作为宿主开发者，我希望提示只存在于请求级，以便它不会被当作对话消息持久化、回放或写进 checkpoint。

**场景**：Given 中间件注入过提示；When 本轮结束、循环把局部状态提交回 `RuntimeContext::state`；Then 状态里的 context 不包含提示，条数与注入前相同。

**验收**：

- `RuntimeContext::state` 的消息条数不变；
- 会话状态快照（checkpoint）中不出现提示文本（若宿主开启了请求体记录，请求日志可能包含它）。

**用例**：`the_runtime_state_is_never_written`

### US-10 越阈值时每轮最多一条提示

**故事**：作为终端用户，我希望提示不会在同一轮里反复堆积，以便模型不会被同一条指令淹没。

**场景**：Given 同一轮内多次推理都返回越阈值的 usage；When `on_reasoning_result` 被多次调用；Then 请求尾部只有一条提示（已存在同 `reminder_kind = context_pressure` 的提示时不再追加）。

**验收**：

- 提示条数为 1；
- 提示带固定元数据（`reminder_kind = context_pressure`），可被过滤与断言。

**用例**：`a_crossed_threshold_prompts_once`

### US-11 提示列出六段结构

**故事**：作为模型，我需要提示告诉我交接记录必须包含哪六段，以便写出宿主与后续轮次都能用的摘要。

**场景**：Given 提示被注入；When 模型阅读它；Then 文本列出 SESSION INTENT / USER PREFERENCES AND CORRECTIONS / SUMMARY / ARTIFACTS / COMMANDS AND ERRORS / NEXT STEPS 六段，并明确指出要调用 `compact_conversation` 且 `summary` 必填。

**验收**：

- 六段标题全部出现；
- 文本中出现工具名 `compact_conversation` 与 `keep_last` 的语义说明。

**用例**：`the_reminder_lists_the_six_sections`

### US-12 提示不打断本轮已排队的执行

**故事**：作为终端用户，我希望越阈值发生在工具执行中途时，本轮已排队的工具仍然跑完，压缩只在之后生效。

**场景**：Given 越阈值发生在某个工具结果之后；When 本轮还有其它工具待执行；Then 这些工具正常下发与回写，压缩提示只影响此后构造的请求。

**验收**：

- 本轮其它工具结果正常写回会话；
- 提示不重复注入（同 US-10）。

**用例**：由 US-10 的 `a_crossed_threshold_prompts_once` 与 US-14 的 `a_compaction_call_alongside_other_tools_still_runs_them` 覆盖

---

## C 模型压缩调用与拦截

### US-13 压缩调用转化为结构性裁剪请求

**故事**：作为宿主开发者，我希望 `compact_conversation` 的 tool_call 被中间件截获并转化为裁剪请求，以便压缩由 agent 循环在真实历史上执行，而不是让模型自己改写历史。

**场景**：Given 模型在 `on_acting` 阶段返回 `compact_conversation(summary = 六段文本, keep_last = 3)`；When 中间件处理该调用；Then 它不执行真实工具，而是通过 `ActingResultsHandle::compact_history(keep_last)` 把裁剪的形状提交给循环（`keep_last = 3`），由循环用 `keep_recent_tail` 完成实际裁剪。

**验收**：

- 真实工具未被调用；
- 循环收到结构性裁剪请求且保留条数为 3；
- 中间件本身没有直接改写 `RuntimeContext::state`。

**用例**：`a_compaction_call_asks_the_phase_for_a_structural_cut`

### US-14 与其它工具并行时其它工具照常执行

**故事**：作为模型，我希望同一轮里的其它工具不被压缩调用牵连，以便我能在压缩的同时完成当前工作。

**场景**：Given 一轮里同时有普通工具调用与 `compact_conversation`；When `on_acting` 执行；Then 压缩被拦截处理，其余调用照常交给 `next`，其结果正常回写。

**验收**：

- 其余工具的结果出现在会话里；
- 压缩语义仍然生效（历史被裁剪）。

**用例**：`a_compaction_call_alongside_other_tools_still_runs_them`

### US-15 无关轮次原样透传

**故事**：作为宿主开发者，我希望不含压缩调用的轮次完全不被中间件改动，以便中间件对普通工具调用零影响。

**场景**：Given 某一轮的工具调用里没有 `compact_conversation`；When `on_acting` 执行；Then 输入原样委派给 `next`，中间件不读写历史。

**验收**：

- 委派前后调用集合等价；
- 没有产生 rewrite / 裁剪请求。

**用例**：`an_unrelated_round_is_delegated_untouched`

### US-16 summary 必填

**故事**：作为模型，我需要 schema 强制要求 `summary`，以便我不会「什么都不交接」就把历史裁掉。

**场景**：Given 一次调用省略 `summary`（或为空白）；When 校验参数；Then 调用失败并返回明确错误，不产生任何裁剪。

**验收**：

- 错误信息指向 `summary`；
- 历史未被裁剪。

**用例**：`a_summary_is_required`

### US-17 keep_last 有默认值也有上限

**故事**：作为宿主开发者，我希望 `keep_last` 缺省为 3、上限为 20，以便模型的随意取值不会把会话裁得太狠或留得太多。

**场景**：Given 调用不带 `keep_last`；When 解析参数；Then 生效值为 `DEFAULT_KEEP_LAST = 3`；Given 调用带 `keep_last = 500`；Then 被夹到 `MAX_KEEP_LAST = 20`。

**验收**：

- 缺省取 3；
- 超上限被夹紧而非报错；
- 非正数/非整数回退到默认值 3（可选参数不因类型瑕疵拒绝整次压缩）。

**用例**：`keep_last_defaults_and_is_bounded`

### US-18 工具描述自带六段说明

**故事**：作为模型，我希望工具描述里就写清六段结构与 `keep_last` 的含义，以便我不依赖提示也能正确调用。

**场景**：Given 工具注册给模型；When 模型读取它的 description / schema；Then 描述里包含六段标题与 `keep_last` 的作用说明。

**验收**：

- 六段标题出现在描述中；
- 描述与提示文案对六段的命名一致，不出现两套说法。

**用例**：`the_description_carries_the_six_sections`

---

## D 结构性裁剪

### US-19 固定前缀与最近尾段都要保住

**故事**：作为宿主开发者，我希望裁剪后固定前缀（直到最后一个 System 消息）逐字节保留、只留最近 `keep_last` 条，以便 prefix cache 继续命中且模型仍看到最近工作。

**场景**：Given 历史为 System + 20 条对话；When 调用 `keep_recent_tail(messages, 3)`；Then 结果等于「固定前缀 + 最后 3 条」，顺序不变。

**验收**：

- 前缀部分与原值逐字节相同；
- 尾段条数为 3，且是原历史最后 3 条。

**用例**：`the_fixed_prefix_and_the_recent_tail_survive`

### US-20 只有最后一个 System 界定前缀

**故事**：作为宿主开发者，我希望前缀边界由**最后一个** System 消息决定，以便上次压缩写下的交接记录（System 形态）自然成为新前缀的一部分。

**场景**：Given 历史里存在多个 System 消息；When 裁剪；Then 前缀延伸到最后一个 System（含更早的 System），其后消息按尾段规则处理。

**验收**：

- 更早的 System 保留在前缀内，不被当成新边界；
- 边界之后的内容被正确折叠。

**用例**：`only_the_last_system_message_delimits_the_prefix`

### US-21 绝不拆散 tool_use / tool_result 对

**故事**：作为模型，我希望裁剪不会把工具调用和它的结果分开，以便裁剪后的历史仍能通过 provider 的配对校验。

**场景**：Given 计算出的切断点落在某组 tool_use 与对应 tool_result 之间；When 执行裁剪；Then 边界向更早处回退，整对留在同一侧。

**验收**：

- 结果中没有孤立的 tool_use 或 tool_result；
- 为此尾段条数可以多于 `keep_last`。

**用例**：`a_cut_never_separates_a_tool_pair`

### US-22 尾部悬空 tool_use 不被丢弃

**故事**：作为宿主开发者，我希望历史以「还没有结果的 tool_use」结尾时仍保留它，以便不会出现引用已消失内容的悬空结果。

**场景**：Given 最后一条是未得到结果的 tool_use；When 裁剪；Then 该 tool_use 保留在结果中，配对关系不被制造或破坏。

**验收**：

- 该 tool_use 仍在结果内；
- 不产生半对消息（与 US-21 一致）。

**用例**：`a_trailing_tool_use_is_never_dropped`

### US-23 历史不够长时原样返回

**故事**：作为终端用户，我希望没什么可裁时历史一动不动，以便压缩不会做无意义的改写。

**场景**：Given 历史条数本来就不超过「前缀 + `keep_last`」；When 裁剪；Then 返回与输入等价的历史。

**验收**：

- 结果与输入等价（不丢消息）；
- 不产生一次「裁剪」副作用。

**用例**：`a_short_history_is_left_alone`

### US-24 没有 System 前缀时保留尾段

**故事**：作为宿主开发者，我希望历史里没有 System 消息时裁剪仍然只保留最近若干条，以便非标准会话也能安全压缩。

**场景**：Given 历史全部是 User / Assistant 消息；When 裁剪；Then 结果为最近 `keep_last` 条，没有前缀。

**验收**：

- 不 panic、不返回空；
- 保留的正是最后 `keep_last` 条。

**用例**：`a_history_without_a_system_prefix_keeps_its_tail`

### US-25 keep_last = 0 时至少留一条

**故事**：作为宿主开发者，我希望极端取值下历史不会变空，以便下一次请求不会因为空会话而失败。

**场景**：Given `keep_last = 0`；When 裁剪；Then 至少保留最近 1 条消息。

**验收**：

- 结果非空；
- 保留的是原历史的最后一条。

**用例**：`a_zero_keep_last_still_keeps_one_message`

### US-26 空历史保持为空

**故事**：作为宿主开发者，我希望空历史走裁剪时不产生任何消息，以便不会凭空造出内容。

**场景**：Given 会话历史为空；When 裁剪；Then 返回空历史。

**验收**：

- 结果为空；
- 不产生 System 或占位消息。

**用例**：`an_empty_history_stays_empty`

---

## E 状态机与失败恢复

### US-27 摘要畸形时调用失败且提示保留

**故事**：作为终端用户，我希望压缩失败时对话继续、下一轮还能重试，以便一次写错摘要不会让会话卡死。

**场景**：Given 模型调用 `compact_conversation` 但 `summary` 为空白或畸形；When 中间件处理该调用；Then 返回可读错误作为该次 tool_result，历史未被裁剪，提示仍保留（下一轮再次提示）。

**验收**：

- 历史条数与内容不变；
- 错误文本说明 `summary` 的要求；
- 后续越阈值时仍会注入提示。

**用例**：`a_malformed_call_reports_the_error_and_keeps_the_reminder`

### US-28 首次畸形不阻塞后续合法调用

**故事**：作为模型，我希望一次写错之后仍能在同一轮或下一轮重新调用成功，以便纠错不会被历史状态锁死。

**场景**：Given 第一次压缩调用畸形、第二次调用合法；When 两次调用依次被处理；Then 第二次正常触发裁剪，历史被正确收缩。

**验收**：

- 第二次调用产生裁剪；
- 裁剪结果符合 US-19 的前缀/尾段规则。

**用例**：`a_malformed_first_call_does_not_block_a_valid_second`

### US-29 同一轮的第二个压缩调用被忽略

**故事**：作为宿主开发者，我希望并行出现的多个压缩调用只认第一个，以便 `keep_last` 不会被后来的调用覆盖、历史不会一次被裁两遍。

**场景**：Given 同一轮模型返回两个 `compact_conversation` 调用；When `on_acting` 处理；Then 只执行第一个，第二个被忽略并给出说明。

**验收**：

- 只产生一次裁剪；
- 生效的 `keep_last` 来自第一个调用。

**用例**：`the_second_parallel_call_is_ignored`

### US-30 压缩后跳过一轮 usage 读数

**故事**：作为终端用户，我希望刚压缩完不要立刻又提示压缩，以便不会连续触发、把剩下的尾段也裁掉。

**场景**：Given 刚从 `compact_conversation` 完成一次裁剪；When 紧接着的一次推理返回 usage（数值可能仍按旧口径偏高）；Then 该读数被跳过，不触发提示；再之后的读数恢复正常判定。

**验收**：

- 压缩后的下一次读数不产生提示；
- 跳过只发生一轮，之后阈值判断恢复。

**用例**：`a_compaction_call_skips_the_next_reading`

### US-31 中间件未接线时工具如实报错

**故事**：作为宿主开发者，我希望工具在中间件未接线时明确说「压缩未生效」，以便我不会误以为历史已经被裁剪。

**场景**：Given `compact_conversation` 被调用但 `ContextPressureMiddleware` 没有接上；When 工具本体执行；Then 返回说明性错误（会话压缩未生效），既不假装成功，也不自行裁剪历史。

**验收**：

- 返回文本明确说明未生效；
- 历史未被改动。

**用例**：`a_call_without_the_middleware_says_so`

### US-32 二次压缩保持幂等

**故事**：作为终端用户，我希望在历史本就很短时再次 compress 不会把内容裁没，以便重复调用是安全的。

**场景**：Given 上一次裁剪后历史已经足够短；When 模型再次调用 `compact_conversation`；Then 裁剪按「短历史原样返回」与「至少留一条」的规则处理，内容不丢。

**验收**：

- 结果非空且包含最近一条消息；
- 不出现消息缺失或重复。

**用例**：由 US-23 的 `a_short_history_is_left_alone` 与 US-25 的 `a_zero_keep_last_still_keeps_one_message` 覆盖

---

## F 宿主、集成与兼容

### US-33 工具路径与宿主快捷入口走同一逻辑

**故事**：作为宿主开发者，我希望既能由模型调用 `compact_conversation` 触发压缩，也能由宿主 `/compact` 由同一逻辑处理，以便 CLI / IDE 可以提供「立即压缩」入口而不复制逻辑。

**场景**：Given 同一个会话；When 分别走「阈值触发」与宿主 `/compact`；Then 两者排队的是同一条提示（`ContextPressureMiddleware::request`），模型在下一轮写交接记录并调用工具，循环用同一裁剪逻辑完成压缩。

**验收**：

- 两条路径都排队同一条提示，不直接改写历史；
- 宿主快捷入口自身不调用模型；
- 裁剪语义一致（固定前缀、tool 配对、`keep_last` 上限）。

**用例**：`the_compact_shortcut_queues_the_in_dialogue_reminder`（ACP 侧）/ `the_host_shortcut_queues_the_in_dialogue_reminder`（harness 侧）；旧入口 `compact_now()` 已退役，仅供显式维护调用。

### US-34 旧 compact_context 不再暴露给模型

**故事**：作为宿主开发者，我希望模型看到的工具清单里只有 `compact_conversation`，以便模型不会调用已作废的入口、产生两套语义。

**场景**：Given agent 构建完成并注册工具；When 检查暴露给模型的工具清单；Then 其中包含 `compact_conversation`，不包含 `compact_context`。

**验收**：

- `compact_context` 不在清单中；
- 清单里只有一条压缩入口。

**用例**：`compact_context_is_not_offered_to_the_model`

### US-35 旧实现保留但不接线

**故事**：作为维护者，我希望 `ConversationCompactor`、`ConversationCompactionMiddleware`、`compact_context` 的代码保留可读但不参与运行时，以便需要时对照与回滚，同时保证默认路径只有一条。

**场景**：Given 默认配置构建 agent；When 跑一轮需要压缩的会话；Then 这些旧组件不被注册、默认路径不调用，压缩完全由 `ContextPressureMiddleware` + `compact_conversation` 完成。

**验收**：

- 旧中间件不以默认配置接线；
- 默认路径只使用会话模型（`compact_now()` 是显式维护入口，保留但不再被默认路径调用）。

**用例**：由 US-34 的 `compact_context_is_not_offered_to_the_model` 覆盖

### US-36 压缩窗口与请求窗口同源

**故事**：作为宿主开发者，我希望触发阈值使用的窗口与请求侧实际使用的窗口一致（经 `LearnedContextWindows` 解析的 effective window），以便不出现「请求按 256k、压缩按 1M」的错配。

**场景**：Given ACP 宿主为该会话构建 coding agent；When 推导压缩窗口；Then 使用与请求侧相同的有效窗口，并允许宿主用环境变量（如 `AGENTSCOPE_ACP_COMPACTION_WINDOW`）显式覆盖。

**验收**：

- 两处窗口来自同一解析来源；
- 覆盖优先级为：宿主显式配置 > 模型窗口 > 内置常量。

**用例**：由 US-33 的 `compaction_is_reachable_from_the_tool_and_the_host_shortcut` 覆盖（宿主侧接线）

### US-37 压缩不引入第二个模型

**故事**：作为终端用户，我希望压缩不额外调用另一个摘要模型，以便省一次请求、也避免两套口径的功能与成本。

**场景**：Given 越阈值并完成一次压缩；When 观察这一轮的所有模型请求；Then 只有会话模型被调用，没有任何摘要模型端点参与。

**验收**：

- 默认路径（阈值触发与宿主 `/compact`）不产生额外模型调用；
- `summary` 文本由当前会话模型撰写。

**用例**：由 US-13 的 `a_compaction_call_asks_the_phase_for_a_structural_cut` 覆盖

### US-38 压缩过程可观测

**故事**：作为宿主开发者，我希望压缩留下可诊断的痕迹（触发读数、阈值、`keep_last`、裁剪前后条数、失败原因），以便线上排查「为什么没压缩 / 为什么裁多了」。

**场景**：Given 一次成功压缩或一次失败调用；When 宿主读取日志或会话事件；Then 能看到触发读数与阈值、生效的 `keep_last` 与裁剪结果，失败时看到明确错误文本。

**验收**：

- 日志/事件包含触发读数与阈值（`context reached its budget`）；
- 裁剪完成后由 agent 循环记录前后条数与 `keep_last`（`conversation compacted by the acting phase`），历史已足够短时记 debug 日志；
- 失败有可读错误文本；
- 提示带固定 metadata（`reminder_kind`），可被过滤统计。

**用例**：由 US-10 的 `a_crossed_threshold_prompts_once` 与 US-27 的 `a_malformed_call_reports_the_error_and_keeps_the_reminder` 覆盖

---

## 已识别的边界问题（本轮修复）

1. **提示写进 `RuntimeContext::state` 会被覆盖**：早期实现把提示直接推进共享状态，但每轮调用是在 `state.lock().clone()` 出来的局部状态上运行的，结束时的 commit 会把这份局部状态整体写回，提示随即消失（且可能被持久化）。修复：改为**请求级注入**——提示只出现在下一次构造的模型请求尾部，不进入 `RuntimeContext::state`，也不改 `messages[0]`（见 US-07、US-09）。
2. **压缩基线取 `RuntimeContext::state` 会丢本轮消息**：用共享状态（本轮开始前的快照）作为裁剪基线，会把本轮已产生的消息排除在外，裁剪后历史里留下指向已消失内容的悬空 tool_result。修复：中间件只提交裁剪的**形状**（`ActingResultsHandle::compact_history(keep_last)`），实际裁剪由 agent 循环用**本轮真实历史**执行（`agentscope_core::message::keep_recent_tail`），保证本轮消息与配对关系都在视野内（见 US-13、US-19、US-21）。
3. **同一轮并行两次压缩互相覆盖 `keep_last`**：模型一次返回两个 `compact_conversation` 时，第二个调用会用不同的 `keep_last` 再次进入裁剪，把第一次的结果覆盖掉。修复：同一轮**只认第一个**压缩调用，后续调用被忽略并返回说明（见 US-29）。
4. **压缩刚完成后的 usage 读数会立刻再次触发**：裁剪完成后的那次推理，其 usage 读数可能仍按上一轮规模或统计口径偏高，导致刚压缩完就再次提示、把尾段继续裁掉。修复：压缩完成后**跳过一轮** usage 读数（防抖），再之后的读数恢复常规阈值判定（见 US-30）。
