# 宿主桥接协议 v1

内核（Rust）与宿主（Node/TS 启动器、TUI、过渡期的 Python 宿主）是两个进程，只用一条
NDJSON 流通信：一行一个 JSON-RPC 2.0 帧。

「两个进程」不是硬约束：`omnicrawl-cli` 同时编成 lib（`omnicrawl_kernel`），宿主可以在自己的
进程里跑内核，给它一对 `std::io::pipe()`（`run_streams(reader, writer, notice)`）。桌面端走的就是
这条路——协议、帧序、方法表一概不变，只是流换成了进程内管道。唯一需要注意的差别是 stderr：
进程内没有「子进程 stderr」可抓，内核把那些行同时交给 `notice` 回调（`[kernel] 会话已就绪：<id>`
就在里面，嵌入方靠它拿会话 ID）。

实现与类型定义：`rust/crates/omnicrawl-ipc`（`frame` / `version` / `bridge`）。

## 传输

- 双向管道（内核作为被宿主启动的子进程时即 stdin/stdout），UTF-8 编码。
- 一帧一行，`\n` 结尾。JSON 字符串里的换行会被转义，帧内不得出现裸换行。
- 空行或只有空白的行：忽略。
- 非法 JSON、形状非法或其他无法解析的行：内核记 stderr 日志并**丢弃该行**，不断开连接。
  不回 `-32700` 响应，是因为 `id` 无法解析时响应也无处可去，而静默丢弃更不容易让宿主实现出错。
- stderr 只写日志，不承载协议。

## 握手

宿主先发 `initialize`：

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"1.0","client":{"name":"omnicrawl-cli","version":"0.1.0"}}}
```

内核回：

```json
{"jsonrpc":"2.0","id":1,"result":{"protocol_version":"1.0","session_id":"20260922-101500-abcd1234"}}
```

`session_id` 是内核**当前**会话的 id：`initialize.session.session_id` 没给而内核新建了一条时，这是宿主
唯一能知道「现在在哪个会话」的途径（`/sessions`、`/rename`、`/new` 都依赖它）。内核没持有会话时为空串。

主版本不匹配时回错误（`supported` 与 `host` 便于诊断）：

```json
{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"不支持宿主协议版本 2.0。","data":{"supported":"1.0","host":"2.0"}}}
```

未完成握手前，内核对其其余请求回 `-32600`。

## 宿主 → 内核

| 方法 | 类型 | params | result |
| --- | --- | --- | --- |
| `initialize` | 请求 | `{protocol_version, client?, model?, session?, tool_call_prune?}` | `{protocol_version, session_id}` |
| `turn.submit` | 请求 | `{turn_id, user_text, images?, retry?}` | `{}`（回合已结束） |
| `turn.cancel` | 请求 | `{turn_id}` | `{}` |
| `turn.undo` | 请求 | `{}` | `{kind, message_count, side_effects_reverted, unrestorable, history}` |
| `session.settings` | 请求 | `{model?, compaction?}` | `{applied: [字段路径]}` |
| `session.list` | 请求 | `{archived?, limit?}` | `{sessions: [会话索引条目], current_session_id}` |
| `session.rename` | 请求 | `{title}` | `{session: 会话索引条目}` |
| `session.archive` | 请求 | `{}` | `{session: 会话索引条目, new_session_id?}` |
| `session.history` | 请求 | `{query?, limit?}` | `{entries: [提示历史条目]}` |
| `session.events` | 请求 | `{limit?, before_event_id?}` | `{session_id, events: [会话事件], has_more, total}` |
| `session.new` | 请求 | `{}` | `{session_id}` |
| `session.resume` | 请求 | `{session_id, include_history?}` | `{session_id, session: 会话索引条目, history: [消息]}` |
| `session.append` | 请求 | `{role?, content}` | `{appended}` |
| `workspace.switch` | 请求 | `{path}` | `{switched, from, to}` |
| `subagent.run` | 请求 | `{agent_type, description?, prompt}` | `{agent_type, output, task}` |
| `subagent.query` | 请求 | `{action, task_id?}` | `{unavailable, action, tasks, task, result, worktrees?}` |
| `shutdown` | 请求 | `{}` | `{}` |

- 回合结果只经由 `turn.finished` 通知传递，`turn.submit` 的响应不重复结果，避免两处真相。
- `turn.submit` 的 `images`（可选，缺省 `[]`）是用户随提问粘贴的图片：`[{media_type, data_base64, detail?}]`。
  这些图**是用户消息的一部分**——内核把它们写进 `user_message` 事件的 `images` 字段（转录、`/resume`
  与重启后的投影因此能重建同一条消息），并按 OpenAI 多模态部件形状放进本轮请求。宿主不应在未开启
  原生视觉时送来图片：图片没有去处（既不直送主模型，也没有 `[vision]` 代理），应就地提示用户。
- `turn.submit` 的 `retry`（可选，缺省 `false`）声明「这一轮是重试上一回合」：内核**不追加**
  `user_message` 事件，并把失败那轮留下的「上一回合中断」占位从请求历史里摘掉——同一句用户消息
  因此在转录与请求里都只有一份。不带这个标记的重复提问仍是新回合。
- 会话读写方法都要求**内核自持会话**（`initialize.session`），否则回 `-32600` 与「当前会话不受内核
  持有」；会话归属内核是因为转录、压缩边界与运行期历史都在那边，宿主只做投影。
- `turn.undo` 撤销最近一轮：先把工作区按 `turn_snapshot` 事件的快照换回本轮开始前，再提交会话逻辑回退
  并落 `turn_undone`。副作用没有快照、本轮跑过不可逆工具、或快照绑定的工作区与当前工作区不一致时整轮
  拒绝（回 `-32600` 与中文原因）；提交会话失败会把工作区换回撤销前。
- `turn.cancel` 是建议性的：内核在下一个模型或工具批次边界检查取消。若某一批工具已经交给宿主，

`initialize` 的 `model` 是可选块：**给了它，内核就自己发模型请求**（工具仍由宿主执行），宿主不必再应答
`model.reply`；不给则维持代答路径，旧宿主不受影响。凭据随帧明文下发——`api_key` 就是
`config.toml` 里那条渠道的明文密钥，内核发请求时原样使用，不再读环境变量；留空表示未配置
凭据，内核会在每回合开始就以「缺少 API Key」失败。

`initialize` 的 `tool_call_prune`（缺省 false）是宿主对工具调用淘汰裁决的能力声明：声明后内核
会把「刚变老」的那批调用交回来裁决，未声明则不发，因此只实现协议最小集的兼容宿主不受影响。

```json
{"model": {"model": "gpt-5.2", "base_url": "https://api.openai.com/v1", "api_key": "<密钥>",
           "user_agent": "omnicrawl/0.1.0", "system_prompt": "你是助手。",
           "context_messages": [{"role": "user", "content": "<runtime_context>…</runtime_context>"}],
           "tools": [{"type": "function", "function": {"name": "read_file"}}],
           "options": {"temperature": 0.2}, "request_timeout_seconds": 180,
           "prompt_cache_capable": true, "prompt_cache_identity": {"profile": "main"},
           "native_vision": false, "request_retry_count": 1}}
```

`context_messages` 是 system 之外的上下文消息（项目规范、Skill 索引、工具能力说明、运行环境）：由宿主按「稳定 → 动态」组装好整段交进来，内核每轮把它们**原样插在历史之前**，且不写进会话转录——它们是本轮读到的真实环境，不是会话历史。缺省空数组表示旧宿主不给（行为与迁移前一致）。

`initialize` 的 `session` 也是可选块：给了它，内核自己持有会话——回合消息落进转录、
下一轮上下文由转录恢复、回合结束后按阈值跑一次压缩（摘要请求走同一个 `model` 配置）。
不给则维持「无会话」行为，宿主仍可用 `model.reply` 代答。

`session_id` 决定这次是新建还是恢复：不给（或给空串）就新建，新会话的 ID **只经内核 stderr 报出**
（`[kernel] 会话已就绪：<id>`），帧里不回带；给了就是恢复，且该会话必须已存在，否则 `initialize` 回
`-32602`（`会话初始化失败：未找到会话：<id>`）。ID 形如 `20260101-000000-abcdef`（日期-时间-6 位十六进制），
格式不符同样按 `-32602` 拒绝。

落盘保证：`turn.finished` 发出**之前**，本轮的 `user_message` / `assistant_message` 已写入转录并 `fsync`。
宿主收到 turn.finished 即可认为这一轮可恢复——内核先落盘再通知，宿主此刻退出或被强杀都不会丢已完成回合。
相应地，压缩提示与摘要请求会出现在 `turn.finished` 之前。

```json
{"session": {"root": "/path/to/.agent_sessions", "session_id": "20260919-011424-abcdef",
             "memory_root": "/path/to/.omnicrawl",
             "compaction": {"native_gpt": true, "trigger_context_tokens": 120000, "target_summary_tokens": 2000,
                            "context_window_tokens": 128000, "preserve_exact_evidence": true,
                            "archive_compacted_events": true, "auto_memory_recall": true}}}
```

- `root` 必填，目录布局与 Python 侧 `.agent_sessions` 一致（`sessions/`、`archive/compacted/` 等）。
- `session_id` 空则由内核新建一条会话。
- `compaction.native_gpt` 为可选布尔值，默认 true：GPT 的 Responses 渠道使用原生压缩，false 使用摘要；初始化与 `session.settings` 都接受该字段。
- `memory_root` 是会话级记忆的用户数据根；空则不做记忆回写与自动召回。
- `compaction` 缺字段一律用内核默认值；阈值取自「回合结束后实际上下文」的估算与供应商回报的较大值。
  **宿主应把用户的 `[context_compaction]` 整段下发**（内核不读配置文件，缺字段就是默认值：摘要预算
  2000 token，会把「`target_summary_tokens = 0` 不限预算」变成「只能写 2000」），映射见
  `omnicrawl-controllers` 的 `settings::kernel_compaction_settings`；`memory_root` 同理，不给就等于
  关掉压缩后的记忆回写与自动召回。
- 压缩发生后，内核发出的下一轮请求只带「摘要 + 保留窗口 + 当前输入」，被摘要取代的旧消息不再进上下文。
- 上游判定上下文超限时，内核压缩当前未完成回合、把续接指令（`请依据上方的结构化工作摘要继续完成当前任务。`）
  写进会话并重试同一回合；恢复失败则把原错误返回给宿主。


- `model` 必填；`base_url` 空则用运行时默认（OpenAI 官方地址）。
- `tools` 是 OpenAI functions 形状的静态声明；历史里出现的工具声明不重复下发。
- `options` 用 `GenerationOptions` 的 JSON 形状。
- `request_retry_count` 是空响应与可重试错误的最大请求次数（默认 1），语义与 Python 侧同名配置一致。
  内核等该批次返回后再收尾，不会中断宿主正在执行的工具。
- `native_vision` 为真表示主模型自己能看图：带图观察**直送主模型**，内核不再启用独立视觉模型
  代理。为假（或旧宿主不给）时带图观察交给 `[vision].models` 里的模型分析，把结论换成不可信
  文本观察；代理未启用时图片被掉，主模型只收到图片元数据。优先级与 Python
  `route_image_result` 一致：原生视觉优先于代理。

`session.settings` 让宿主在运行期改内核持有的设置，用于设置面板的即时生效：

```json
{"model": {"model": "gpt-5.2", "provider": "openai", "protocol": "openai_responses",
           "base_url": "https://api.openai.com/v1", "api_key": "<密钥>",
           "options": {"reasoning_effort": "high"}, "reasoning_effort": "high",
           "system_prompt": "你是助手。…<active_mode_prompt name=\"plan\">…</active_mode_prompt>",
           "context_messages": [{"role": "user", "content": "<project_instructions>…</project_instructions>"}],
           "tools": [{"type": "function", "function": {"name": "read_file"}}],
           "native_vision": true, "vision_capability": true, "tool_call_prune": false,
           "context_window_tokens": 200000},
 "compaction": {"trigger_context_tokens": 160000, "context_window_tokens": 200000}}
```

- 两个块都可选，**只覆盖给出的字段**，其余保持原值；结果里的 `applied` 是本次真正改动的字段路径
  （如 `model.tools`、`model.reasoning_effort`、`model.base_url`、`compaction.trigger_context_tokens`）。
- `model.reasoning_effort` 只写生成选项里的 `reasoning_effort` 这一个键（别名按 `llm.reasoning_effort`
  的别名表归一化后写入），不像 `model.options` 那样整体替换——后者会顺手把别的生成选项打回默认值。
- `provider` / `protocol` / `base_url` / `api_key` 是**渠道字段**：宿主切换模型渠道时整套下发，
  凭据就是明文 `api_key`；给空串等同于不给。
- `model.system_prompt` / `model.context_messages` 是**提示词整体替换**：宿主启用主 Agent 模式
  （`/plan`、`/programming`、`/solve`、`/deepsearch`、`/speaking-style`）或关闭模式后重算 system prompt（末尾追加或摘掉
  `<active_mode_prompt>`）与上下文消息并下发；
  上下文消息只在请求体里生效，不写进会话转录。
- 设置对**后续**回合生效：正在跑的回合在开始时已快照模型配置，本次更新不会改变它已经发出的请求。
  回合进行中也能应答这个方法，不必等回合结束。
- 校验与写入分两段：任一字段非法则一个字节都不改（原子），回 `-32602` 并在 `data.kind` 给出可判定原因：
  - `model_unavailable`：`initialize` 没给 `model`（宿主走 `model.reply` 代答），模型段不可改；
  - `session_unavailable`：内核没有自持会话，压缩段不可改；
  - `empty_settings`：两个块都没给；
  - `invalid_settings`：字段取值非法（模型 ID 为空、工具项不是对象、阈值非正整数、未知推理强度等）。
- 宿主据此区分「写盘失败」与「内核拒绝即时更新」：后者配置已落盘，宿主如实提示「下次会话生效」，
  不假装即时生效。
- 工具声明（`model.tools`）由宿主负责生成与替换：工具仍由宿主执行，内核只持有声明。
- `model.native_vision` 与 `model.tool_call_prune` 是**宿主运行期的能力开关**，不是模型配置的
  一部分：设置面板改完当场下发，不必等下一次握手。前者决定带图观察直送主模型还是走
  `[vision]` 代理（换模型时一并重新下发），后者决定内核要不要发起 `context.prune`。
- `model.vision_capability` 是**换模型时的能力同步**：给了它，内核就把同帧的
  `model.native_vision`（即使是 `null`/缺省）按「新模型的开关」写回，并按新能力重算回落。
  只换模型名不带它，内核会继续用握手时那个模型的能力判定带图观察——支持视觉的新模型也会
  被当成不支持，图片被摄掉或错走代理。

`session.list` / `session.rename` / `session.archive` / `session.history` / `session.events` /
`session.new` / `session.resume` 是斜杠命令（`/sessions`、`/archives`、`/rename`、`/archive`、
`/history`、`/new`、`/resume`）与历史页回放在宿主侧的落点，语义与 Python 的 `SessionFacade`
一一对应：

- `session.list`：`archived=false` 列未归档，`archived=true` 只看归档；`limit` 由内核收敛到 1..=100，
  且**不**按工作区过滤（与 Python「列出全部会话，不再绑当前工作区」一致）。`current_session_id` 让宿主
  给当前项打标记，也顺便校准自己记的 id。
  0 条的空占位（进程被强杀或反复 `/new` 留下、转录里只有 `session_started` / `session_closed`）不进
  列表——它既恢复不出内容，也不该占「最近会话」的名额；当前会话本身是例外，始终列出。
- `session.rename`：只改当前会话的标题；索引条目直接回给宿主展示。
- `session.archive`：归档当前会话**并自动开一条新会话**（新 id 在 `new_session_id` 里，可能缺失——归档
  已成功但新建失败时只在 stderr 记日志，不回滚归档）。归档会话从默认列表隐藏。
- `session.resume`：切到目标会话并用转录重建运行期历史；目标必须已存在（否则 `-32600`），已归档的
  先自动解除归档，切换前会丢掉当前的空占位会话。`include_history` 缺省 `true`，`history` 一并回给
  宿主做消息回放；宿主已有 `session.events` 时可传 `false`，跳过整份历史的克隆与传输（回包里
  `history` 为空数组）。回包的 `session.workspace_root` 是会话最后一次所在的根（`session_started`
  起、后续 `workspace_switched` 覆盖）：宿主据此在切会话前把工作区切过去，内核这边只改会话，
  不认工作区。
- `session.new`：清空当前对话并开新会话；切走的上一条若是 0 条空占位则当场丢弃（新会话建失败时不动当前会话）。
- `session.history`：只读的用户提示历史（独立于会话转录），空 `query` 表示不过滤。
- `session.events`：只读的**回退投影后**的有效事件流（`read_active_events`，被 `turn_undone` 撤掉的轮次
  不出现），与 Python `current_session_events()` 同源。宿主用它重建历史页：消息、工具卡、计划清单、
  SubAgent 进度树与压缩边界都按事件还原，而不是只投影 user/assistant 文本。`limit` 限制本次返回的
  尾部窗口（宿主回放取 2000 条），`before_event_id` 用于向更早翻页；窗口外的最近状态事件
  （`run_guard_*`、`turn_cancelled`、`session_interrupted`、`compact_summary` 与 `update_todos` 请求）
  会补在窗口前面。缺省 `limit` 仍回全部事件，`has_more`/`total` 供分页判断。与其他只读查询一样，
  回合进行中照常应答；没有自持会话时 `-32600`。
- `turn.undo` 仍带回 `history`；`session.resume` 默认带回、可用 `include_history=false` 跳过。宿主
  正常用 `session.events` 做完整回放（撤回的消息与工具卡才能真正消失），事件流读不到时才补取
  消息投影作为回退。

`subagent.query` 的 `action` 支持 `list` / `get` / `cancel`，另加 `list_worktrees`：它不查任务表，
而是用 `action` 字段旁路到托管根（`~/.omnicrawl/agent-worktrees`）里的 SubAgent worktree 元数据，
回 `{worktrees: [{task_id, branch, worktree_path, base_ref, repo_root}]}`——宿主在 `/workspace` 切换前
用它做 pending worktree 拦阻（与 Python `list_subagent_worktrees` 同义，`cancel` 则用于切换前的
子 Agent 排空）。

`session.append` 与 `subagent.run` 供「模型循环之外」的宿主入口使用，当前只有 `/review`：

- `subagent.run`：派生**单个**子 Agent（`agent_type` 取 `subagents.toml` 定义目录里的角色名）并等它
  结束，回的是子 Agent 未截断的收尾文本（`output`）与公开结果（`task`）——公开的 `summary` 会按
  `result_summary_chars` 截断，会把评审 JSON 打碎。失败时回 `-32600`，`data.kind` 给 `SUBAGENT_DISABLED`
  / `SUBAGENT_TASK_FAILED` 这类可判定原因。子任务的工具批次仍回到宿主执行，因此**宿主不能同步等待
  本方法的响应**（会与 `tool.batch` 互相卡死）：要么异步等回执，要么先继续处理帧。
- `session.append`：把宿主产生的文本作为 assistant 消息注入内核会话历史，下一轮请求即可见（对映
  Python 的 `remember_review_report`）。只接受 `role=assistant`——不借这个入口伪造用户输入或工具结果；
  内容为空白时不做任何事，回 `{"appended": false}`。

`workspace.switch` 是宿主侧 `/workspace <路径>` 的运行中切换在会话上的落点：宿主已经解析并校验
过目标路径（存在且是目录），内核只负责会话一致性：

- 把自持会话的工作区指到新根，并按 Python `_append_session_event("workspace_switched", …)` 的口径
  转录一条 `workspace_switched` 事件（payload `{from, to}`，`from` 是切换前的会话工作区）。
- **会话不重建**：转录、运行期历史与 `session_started.workspace_root` 都不动（会话已全局化、不绑工作区），
  因此切换后对话上下文与 `/undo` 账本不变；索引条目里的 `workspace_root` 随本事件推进到 `to`，
  它就是「恢复会话跟随哪个工作区」的依据。
- `path` 为空白回 `-32602`；目标与当前工作区相同时不写事件，回 `switched=false`；内核没有自持会话时回
  `-32600` 与「当前会话不受内核持有」。
- 工具表、MCP 连接、临时目录等宿主侧资源由宿主自己重建，协议不回传也不下发；宿主通常先发
  `session.settings`（`model.tools` / `model.context_messages`）再发本方法，让内核的工具声明与新工作区
  一致。
- 回合进行中也能应答：正在跑的回合已拍过工作区快照，更新只对后续回合生效。

## 内核 → 宿主

### 请求

| 方法 | params | result |
| --- | --- | --- |
| `tool.batch` | `{turn_id, step, calls: [ToolCall], workspace_root?, recent_context?}` | `{observations: [AgentLoopObservation]}` |
| `model.reply` | `{turn_id, messages: [Value]}` | AgentModelReply：`{message, content, tool_calls, reasoning, content_streamed}` |

`tool.batch` 是刻意保留的批次边界：宿主必须先完成整批规范化与审批，再按 `calls` 顺序返回**同数量**
的观察。数量不符时内核按协议错误处理并终止该回合（不变式已在 `omnicrawl-core` 内校验）。

`recent_context` 缺省为空数组。内核按时间顺序发送最多 16 条近期记录，紧凑 JSON 的预算为 2400 个字符。`kind` 为 `assistant` 的记录只含正文 `text`，`kind` 为 `tool_call` 的记录只含已成功执行的工具名 `tool` 和参数 `arguments`。单条正文上限 500 个字符，参数超过 400 个字符时改用截断的 JSON 字符串。宿主在自动审查时补入当前执行目录的环境摘要和 `AGENTS.md`。
宿主拒绝执行某个调用时，观察里回 `result.error_code = "denied"`（常量 `omnicrawl_ipc::DENIED_ERROR_CODE`），
`result.output` 写拒绝原因；内核据此把这次拒绝落成 `tool_call_denied` 会话事件。拒绝不额外设协议方法。

带图观察（`followup_messages` 里正文含 `image_url` 部件的 user 消息）由宿主注入、内核可以改写：
内核启用 `[vision]` 代理时把这条观察换成视觉模型的文本结论，代理未启用时原样使用。这条通路也不额外设协议方法。

`workspace_root` 是可选字段：带上它表示这批工具要在**隔离根**下执行（当前只有 `subagent` 的
`isolation=worktree` 子任务会带）——宿主应把工作目录与路径保护都切到该根，缺省则用宿主自己的
工作区。宿主可以忽略该字段（行为退回共享工作区），但那样隔离就不成立。

### 通知

| 方法 | params | Python 侧来源（`loop.py`） |
| --- | --- | --- |
| `turn.delta` | `{text}` | `on_delta` |
| `turn.reasoning_delta` | `{text}` | `on_reasoning_delta` |
| `turn.status` | `{message}` | `on_status` |
| `turn.notice` | `{message}` | 无（Rust 侧新增）：一条落在**会话流**里的提示，宿主应追加进对话而不是写运行状态行（用于出网脱敏的占位符还原告警，以及压缩边界：上下文压缩那一行，以及逐批工具输出压缩与决策模型淘汰合并后的「已压缩：N Token」）。Python 侧这些消息也走 `on_status`、由 UI 按前缀特判落进对话区；Rust 侧直接用这条通知表达落点，免得既顶掉状态行又依赖文案前缀匹配 |
| `turn.retry_status` | `{message}` | `on_retry_status` |
| `turn.protocol_wait` | `{}` | `on_protocol_wait` |
| `turn.stream_rollback` | `{}` | `on_stream_rollback` |
| `turn.token_usage` | `{input_tokens, output_tokens, cached_input_tokens}` | `on_token_usage` |
| `turn.finished` | `{turn_id, final_text, reasoning, model_turns, tool_calls, paused, post_compaction_context_tokens?}` | `run_stream` 的返回值 |
| `turn.context_compaction` | `{post_turn_context_tokens, trigger_context_tokens, turn_id, post_compaction_context_tokens?}` | 回合收尾的压缩触发点（`_trigger_context_compaction_after_turn`）；宿主据此分发 `context.compaction.after_turn` |
| `turn.model_response_after` | `{model, content, tool_call_count, model_health?}` | 模型成功返回时分发 `model.response.after`。主代理可附带检测状态，0 正常、1 偏移、2 降智。旧内核和子代理省略该字段，不改主会话的指示灯 |
| `turn.model_request_error` | `{error, model}` | 模型请求以 `AgentProtocolError` 终结（`_request_agent_reply` 里 `model.request.error`）；宿主据此分发 `model.request.error` |
| `turn.tool_call_started` | `{call_id, tool}` | 无（Rust 侧新增）：模型开始吐一个工具调用，参数还在流里 |
| `turn.tool_call_arguments` | `{call_id, delta}` | 无（Rust 侧新增）：工具调用参数的增量，可能是半截 JSON |
| `turn.tool_output_compression` | `{call_id, tool, phase, before_chars, after_chars, output, error}` | 无（Rust 侧新增）：工具输出压缩的 `started` / `finished` 两个阶段，`finished` 带压缩后的正文 |
| `tool.started` | `{step, call}` | `on_tool_start` |
| `tool.finished` | `{call, result}` | `on_tool_result` |
| `tool.output_update` | `{call, result}` | `on_tool_output_update` |
| `subagent.event` | `{name, payload}` | `on_subagent_event` |
| `todo.update` | `{todos}` | `on_todo_update` |

宿主 → 内核的 `turn.cancel` 对应宿主侧的 `cancel_check`；`stop_check` 由内核判定、不是协议方法。
`request_reply` 有两条实现：宿主给了 `initialize.model` 时，内核经 `omnicrawl-llm` 自己发请求
（增量用上面的 `turn.delta` 等通知外发）；没给时才经 `model.reply` 由宿主代答——那是过渡形态，
新旧宿主因此可以同时存在。
经 `model.reply` 由宿主代答（Python 侧本来就把模型客户端放在宿主），`stop_check` 由内核判定、
不是协议方法。内核自带 provider runtime（`omnicrawl-llm`）后 `model.reply` 不再被使用。

映射的完整性由 `tests/host_bridge_parity.rs` 的冻结 fixture 钉住：
回调多一个、少一个或改名，`cargo test -p omnicrawl-ipc` 就会红。

### 负载结构

```json
ToolCall              {"name": "read_file", "arguments": {"path": "a.py"}, "id": "c1", "function_name": "read_file"}
ToolResult            {"ok": true, "output": "done", "full_output": "", "error_code": null, "retryable": false}
AgentLoopObservation  {"tool_call": <ToolCall>, "result": <ToolResult>,
                       "message": {"role": "tool", "content": "done"}, "followup_messages": []}
```

`message` 是回填给模型的原始消息，`followup_messages` 用于工具结果之后的补充观察（如视觉截图）；
宿主必须先回填整批 tool 消息，再追加这些 user 消息，否则模型侧工具协议会失效。

## 顺序与并发

- 同一流内的帧顺序即事件顺序。
- 内核等待 `tool.batch` 响应期间仍可发通知（`tool.started` 可能先于响应到达宿主）；
  同一 `call_id` 的 `tool.started` 必然先于 `tool.finished`。

- **工具调用的流式渲染**（Rust 侧新增，Python 没有）：内核在**模型还在写参数**时就发
  `turn.tool_call_started`（带 `call_id` / `tool`）与 `turn.tool_call_arguments`（参数分片），
  宿主据此先把卡片立起来、逐段补参数（`write_file` / `Edit_file` 的内容预览也跟着长）。
  批次真正执行时仍然是宿主自己发的 `tool.started` / `tool.finished`，两者靠 `call_id` 对齐。
- **工具输出压缩的阶段提示**：内核压缩旁路在每个被压缩的观察前后发
  `turn.tool_output_compression`（`phase=started` 时不带计量，`finished` 带 `before_chars` /
  `after_chars`，单位是字符数），宿主据此在结果上方显示「正在压缩…」并在 `finished` 时替换卡片正文；
  净省不在这里逐条报——它按回合累加，由回合末的 `turn.notice` 统一报一行。
- **会话区提示**：`turn.notice` 与 `turn.status` 的差别只在宿主落点——前者是「一条已经落在
  对话里的提示」（当前用于出网脱敏的占位符还原告警，以及压缩边界：上下文压缩那一行，和逐批
  工具输出压缩与决策模型淘汰合并后的「已压缩：N Token」），宿主应追加进对话流；
  后者是「正在做什么」的运行状态，宿主写状态行。压缩边界必须走前者：写状态行会在
  `turn.finished` 时被清掉，对话里只剩摘要/概括，用户看不到「上一段已被替换」的痕迹。
- **压缩期间的运行状态**：压缩边界走 `turn.notice`，但「此刻正在压缩」走 `turn.status`
  （`上下文压缩中…`），由内核在**确定要压缩、摘要请求发出之前**发出（三条路径都覆盖：
  结构化摘要、显式 `/compact`、阈值触发的双段压缩）。摘要请求是压缩路径上唯一的秒级操作，
  阈值触发的压缩又挂在回合收尾、`turn.finished` 之前——不报这一条，这几秒钟宿主界面上什么
  也看不到。未触发压缩的回合不发。
- 一个连接同时只跑一个回合；第二个 `turn.submit` 回 `-32002`。
- 通知不带 `id`；响应必须带回对应请求的 `id`，`id` 允许整数或字符串。

## 错误码

| 码 | 含义 |
| --- | --- |
| `-32700` | 解析错误（当前实现：丢弃该行，不回响应） |
| `-32600` | 帧无效，或未握手就发其他请求 |
| `-32601` | 方法名不在协议 v1 里 |
| `-32602` | 负载字段不符 |
| `-32603` | 内核内部错误（含工具批次观察数量不符） |
| `-32001` | 协议主版本不受支持 |
| `-32002` | 回合忙（已有回合在跑） |
| `-32003` | 回合被取消（`turn.cancel` 或 `shutdown` 在回合内到达） |
| `-32004` | 回合失败：预算超限、模型回复来源失败、工具批次失败等，`data.kind` 给出 `LoopError::tag()` |

## 版本与兼容

- 主版本不匹配 → `-32001`，宿主应换版本重试。
- 次版本约定为「只增不改语义」：宿主可用任意次版本与同主版本内核通信。
- 新增方法或新增可选字段属于次版本范围内的兼容变更；宿主应忽略未知字段，内核对未知方法回
  `-32601` 而不是断开连接。
- v1 只协商版本，不协商能力位；等真的出现可选能力再加，避免空壳字段。

## 当前实现：`omnicrawl-cli`

`rust/crates/omnicrawl-cli` 提供 `omnicrawl` 二进制，已实现握手状态机（未握手前其他请求回 `-32600`）、
`turn.submit` / `turn.cancel` / `turn.undo` / `session.settings` / `session.compact` / `subagent.query` /
`session.list` / `session.rename` / `session.archive` / `session.history` / `session.events` / `session.new` / `session.resume` /
`session.append` / `subagent.run` / `workspace.switch` / `shutdown`，并作为 `tool.batch` 与 `model.reply` 的请求方。

`session.settings` 的写入面在 `src/settings.rs`（校验与应用分离，失败即整体不写），压缩字段的映射
与 `initialize` 共用 `compaction.rs::overlay_compaction_config`，两处不会漂移。会话状态的读写面在
`compaction.rs::KernelSession`（`open` / `reopen` / `start_new` / `reload_history` / `append` /
`switch_workspace`）与
`session.rs` 的各 `respond_session_*` 之间，命令只做协议校验与结果投影。
`subagent.run` 与 `subagent` 工具共用 `SubAgentRuntime::prepare` 与同一套结果投影
（`require_completed_result`），因此角色发现、工具白名单与失败文案不会出现两份。

事件归属按「信息在哪一侧产生」划分：

- **内核发出**（`omnicrawl-llm` 已接线，内核自带 provider runtime）：`turn.delta`、`turn.reasoning_delta`、
  `turn.token_usage`、`turn.status`、`turn.notice`、`turn.retry_status`、`turn.stream_rollback`、`turn.finished`。给了
  `initialize.model` 后模型请求由内核自己发，增量也由内核转出。
- **内核自产的收尾事件**：`turn.finished`、`turn.context_compaction`、`turn.model_response_after`、
  `turn.model_request_error`。`turn.context_compaction` 的触发点在回合收尾的压缩判定
  （`_trigger_context_compaction_after_turn`）：只有 `trigger_reached` 的回合才发，载荷是压缩前的
  上下文计量。模型的两条分别对应一次模型请求成功返回与以协议错误终结。
- **压缩后的上下文计量**（`post_compaction_context_tokens`，可选字段）：压缩发生在回合收尾之后，
  此后不会再发模型请求，`turn.token_usage` 会一直停在压缩前那次的用量上。内核在两条压缩路径上
  把这个数发给宿主，宿主据此把上下文占用刷成压缩后的真实大小：
  `turn.context_compaction`（阈值/溢出触发的上下文压缩，只有 `trigger_reached` 的回合才发）与
  `turn.finished`（回合内发生过逐批工具调用压缩或淘汰时，随收尾一并发）。`session.compact`（显式 `/compact`）的响应里带同名字段。
  字段缺失表示该回合没有压缩（或算不出稳定上下文），宿主保持现有遥测不动。
- **宿主发出**（宿主执行 `tool.batch` 时自行产生）：`tool.started` / `tool.finished` / `tool.output_update`，
  以及 `todo.update`。同一件事不在协议上出现两份，所以内核不重复转出工具生命周期事件。
- **两者都可能发出**：`subagent.event`——子代理由宿主执行时宿主发，由内核自持执行（当前实现）时内核发。
- **代答路径**：不给 `initialize.model` 时内核只发 `model.reply` 请求，模型侧增量由宿主自己推给界面。

工具批次边界：内核把**整批**调用交宿主（`tool.batch` 的 `{turn_id, step, calls}`），宿主必须先完成整批
规范化与审批、再按模型调用顺序回 `{observations}`；内核不接受逐工具回调。例外是**内核自持工具**——
内核自己作答，不占宿主批次：

- `recall_session_evidence`：只读当前会话，信息本来就在内核侧；
- `subagent_run` / `subagent_list` / `subagent_cancel` / `subagent_apply_worktree` / `subagent_discard_worktree`：
  子任务要跑独立子回合（子模型请求 + 子工具批次），而模型运行时在内核，因此由内核执行；
  子回合里被允许的工具仍走同一 `tool.batch` 通道，`turn_id` 用子任务号，宿主据此把审批与生命周期分开。
  子代理的生命周期事件（`subagent.event`）也由内核发出。

`subagent_run` 的可用角色来自内核读到的 `~/.OmniCrawl/subagents.toml` 与四层定义目录——项目
`.omnicrawl/agents`、项目兼容 `.agents/agents`、用户 `~/.OmniCrawl/agents`、
随二进制分发的内置 `templates/subagents`（可执行文件祖先里的
`rust/assets/templates/subagents` 或已发布载荷的 `omnicrawl/templates/subagents`；两处都没有时
改用编译期内嵌的同一批模板，单文件桌面端因此不依赖安装目录旁的文件）——下的
Markdown 定义；未启用时工具仍在表里，调用会得到
`SUBAGENT_DISABLED` 的稳定错误。宿主只负责把角色名填进工具声明的 `enum`，两侧取同一份
四层发现结果。

`subagent_run` 的执行方式：一次调用提交 `tasks` 数组（1–8 项），数组里的每个任务各跑一个
子回合，共用同一个 `batch_id`；`background=false`（默认）在回合内阻塞到整批落定，`background=true`
立即返回 `batch_id`/`task_ids`，结果由 `subagent_list` 取回。批次收尾事件
（`subagent.batch.finished`）在整批最后一个任务落定时才发一次，宿主的子代理窗口据此关窗。
并发由 `subagents.model_request_concurrency` 限制，超出部分在批次内排队。同一条助手消息里发起
多次 `subagent_run` 仍然成立：它们各自成批（`batch_id` 不同、各开一个窗口）。
子任务与主回合同在一条线程，工具批次直接由内核转发宿主，`turn_id` 用子任务号。查询与取消走
独立工具 `subagent_list` / `subagent_cancel`：任务表只用于查询与工作区切换前的拦阻。

`isolation=worktree` 的角色由内核建独立工作树（`~/.omnicrawl/agent-worktrees/sw-<task>`），
并把隔离根随子任务的 `tool.batch` 下发；成果**不自动写回**，由父 Agent 用 `subagent_list` 的
`worktrees` 与 `subagent_apply_worktree` / `subagent_discard_worktree` 审查处理（`discard` 默认受变更保护，
需要 `force=true` 才能丢掉未应用的改动）。已知差异：不做目录复用（残留目录会明确报错），
也没接共享注册表。残留回收依赖宿主的启动清扫：满一个月（`DEFAULT_SWEEP_MAX_AGE_SECONDS`）
且最后一次提交也满一个月没有新提交时自动清理（期限按最后一次提交续期）。

## 尚未实现

- 多连接与多回合并发不支持。
- 回合内断线不带状态恢复：宿主重连后应重新 `initialize`。
- `model.reply` 的代答路径没有流式增量：过渡期由宿主自己把增量推给界面。
