# omnicrawl-host

协议 v1 宿主侧的执行层：内核子进程客户端、工具批次（审批/提问/执行）、工具执行体与无头回合运行器。
TUI 与本地 API 共用这一层——界面状态留在 TUI，HTTP/SSE 留在 `omnicrawl-api`。

语义基准是 Python 侧的 `omnicrawl/agent/toolkit/`、`omnicrawl/workspace/`（工具执行体）与
`omnicrawl/agent/loop.py`（回合回调）。

## 模块

| 文件 | 职责 |
| --- | --- |
| `src/kernel.rs` | 内核进程客户端：起子进程、NDJSON 帧读写、读线程、请求/响应配对；凭据以明文随协议帧交给内核（`KernelModelConfig.api_key`），不需要子进程环境注入 |
| `src/host.rs` | 工具批次：整批定调（`update_todos` / `pause_work` / `ask_user` 就地办，敏感工具等审批）、执行派发、观察构造 |
| `src/tools/` | 工具执行体与注册表：`paths`（保护路径）、`read`、`read_image`、`image_gen`、`write`、`edit`、`command`、`monitor`、`skills`（`skill_search`：按作用域与关键词检索 Skill 索引）、`worklog`、`memory`、`web_transport`（ureq 阻塞式传输）、`tls_transport`（浏览器指纹传输：`omnicrawl-tls` 自研 TLS/HTTP2/HTTP1.1，`fetcher` 与 `web_search` 共用）、`web_search`（抓页面与 Tavily/Exa/Firecrawl/AnySearch/TinyFish/DeepSeek/Grok/Keenable 两条通路，AnySearch 无凭据走匿名额度、TinyFish 走 `GET` + `X-API-Key`、Keenable 无凭据改打 `/v1/search/public` 并附 `X-Keenable-Title`；GitHub 在配了 `github_token` 时改走 REST 检索接口，未配时仍抓公开搜索页；走哪个引擎只看 `[web_search] engine`，工具参数里的 `engine` 不生效；综合搜索默认只跑 DuckDuckGo 与已配凭据的接口型渠道（AnySearch 无凭据也参与；Keenable 匿名额度是出口 IP 共享池，参与综合搜索需配 Key），GitHub/arXiv/Hugging Face 属垂直站点，需用 `sources` 参数点名才加入；`balanced` 负载均衡复用同一套可用渠道集合与进程内轮转游标，每次只按轮转挑一家请求，失败或空结果按候选顺序回落到下一家，单次调用绝不并发全发）、`fetcher`（网页抓取：本地直连或经 `fetch_engines` 交给第三方抓取接口，见下）、`fetch_engines`（六家抓取接口的请求与回包适配 + 负载均衡轮转 + 失败回落）、`sample`、`tts`（本地 Kokoro-82M 推理，宿主固定开启 `omnicrawl-tts/onnx`）、`advisor`、`config_tool`（读写主配置 `config.toml`）、`windows/*`（非 Windows 只保留「仅支持 Windows」分支；`windows::clipboard::write_clipboard_text` 额外供 TUI 的「鼠标拖选即复制」复用）、`declarations`、`registry` |
| `src/approval.rs` | 审批模式（`manual` / `auto`）与字面量解析 |
| `src/turn.rs` | 无头回合运行器：握手、整批定调、并发执行、超时收口、取消与事件出口 |
| `src/process_control.rs` | 跨平台进程树控制（对映 Python `workspace/process_control.py`）：Windows 的 kill-on-close Job Object、Unix 的进程组整组回收、进程组创建与 `process_group_of` 诊断；`spawn_shared_service` 拉起**独立于宿主生命周期**的常驻进程（脱离宿主 Job / 自成一组），`pid_is_running` 供跨实例的「服务还活着吗」判定 |
| `src/prompt.rs` | 启动期提示词装配：模板 → system prompt、AGENTS.md 合并、Skill 目录扫描、模式切换与 `context_messages`（对映 `agent/controllers/tools/building.py` 与 `agent/core.py` 的启动准备）。Skill 元数据中的 `name` 列表注入上下文，介绍与位置由 `skill_search` 工具按需检索 |
| `src/prompt_cache.rs` | 稳定 prompt 前缀的身份指纹：`initialize.model.prompt_cache_identity` 的七字段组装（对映 `agent/context/prompt_context.py::build_prompt_cache_identity`），与 Python 逐字节对齐；TUI 与无头运行器都在握手时调用 |

## 提示词装配

`prompt.rs` 是宿主侧唯一的提示词入口，三类输入都在这边读盘，判定与文案在
`omnicrawl-controllers`（`building` / `turn::prompt_context`）：

- **system prompt**：`templates/system_prompt.md`（可执行文件祖先目录优先，缺失用
  `include_str!` 的内嵌副本）→ `build_system_prompt` 拒绝旧动态占位符
  → 顾问准则（启用且未命中黑名单时）→ `<active_mode_prompt>`（模式已启用时）。
- **项目规范**：用户级 `~/.OmniCrawl/AGENTS.md` 与项目级 `<工作区>/AGENTS.md` 合并，
  项目级排在后面并优先；**读不到文件不算错误**，没有规范时不注入该消息。
- **Skill**：`SkillManager.discover(工作区, 额外路径)` 扫描企业 / 个人 / 项目 / 额外路径
  （企业级取 `OMNICRAWL_ENTERPRISE_DIR`，额外路径取 `[skills].extra_paths`）。只把 Skill 元数据
  中的 `name` 整理成列表注入上下文（`<available_skills>`）；描述、位置等细节与正文仍由
  `skill_search` 工具（`tools/skills.rs`）按作用域与关键词按需检索，正文用 `bash`/`powershell`
  打开结果里的 `location` 读 `SKILL.md`。
  `/skill:<名> [任务]` 在 `TurnRunner::submit` 里处理：命中时先用 `session.settings`
  把活动技能正文当本轮上下文下发，回合收尾再换回常规装配；未命中时把带可用列表的说明
  当本轮文本。两条路径都不改持久化历史。

装配结果经 `initialize.model.system_prompt` / `context_messages` 交给内核；模式切换
（`/plan`、`/programming`、`/solve`、`/deepsearch`）重算后经 `session.settings` 即时下发。内核每轮把 `context_messages` 插在历史之前，
**不写进会话转录**（它们是本轮读到的环境，不是历史）。

`PromptOptions.system_prompt_override` 只在**显式覆盖**时有值（TUI 的 `--system-prompt` /
`OMNICRAWL_SYSTEM_PROMPT`、嵌入方的自备文本）；它是 `Option` 就是为此——曾经那条调用链把
「没给」也回落成一句占位文案再传进来，于是模板永远被顶掉，模型收到的 system 只有那一句。
无头宿主（本地 API）恒传 `None`：`config.toml` 的 `llm.system_prompt` 是语音客户端的文案，
不参与 Agent 提示词（与 Python 一致）。

## 进程树回收

两条互补路径，`bash` / `powershell` 与 `monitor` 三处共用：

- **Windows**：子进程纳入 Kill-On-Job-Close 的 Job Object（`KillOnCloseJob`），句柄无论正常关闭还是宿主崩溃时由
  操作系统关闭，Job 内的全部后代被递归终止；拿不到 Job（当前进程已在不可嵌套的 Job 里等）时退回 `taskkill /T /F`；
- **Unix**：子进程创建时以 `process_group(0)` 自成进程组（`pgid == pid`），回收时对整组发 `SIGKILL`
  （`kill(-pgid)`），因此 `bash -c '… & …'` 拉起的后代也一起终止——只杀直接子进程会留下孤儿。
  Unix 侧直接声明 `kill` / `getpgid` 的 C 符号，不引入 `libc` 依赖（与 Windows 侧声明 Win32 API 同一风格）。

`terminate_process_tree(child, job, wait)` 的 `wait` 与 Python 同义：正常 timeout / stop / close 路径用 `true`
拿到稳定终态；`Esc` 取消路径用 `false`——发出终止请求就返回（Windows 下不等待 `taskkill`，Unix 下 `killpg`
本身不阻塞），不让界面取消变成另一个阻塞操作。

## 工具表与工具开关

`registry.rs` 的工具表由 `omnicrawl-controllers` 的 `build_agent_tools` 按 `RegistryOptions` 生成：

- `disabled_tools` 来自 config.toml 的 `tools` 段（`omnicrawl-config` 的 `load_disabled_tools`），
  被关掉的工具不进表——模型不可见即不可调用，与 Python 的 `agent.config.disabled_tools` 同一口径；
- 工具开关只影响这张表，所以设置面板改开关时重建工具表会把旧表的 `monitors` / `cancel` 两个句柄
  带进新表（`RegistryOptions.monitors` / `.cancel`）：否则一次开关会把正在跑的后台命令从宿主账上抹掉、
  并丢掉回合取消的进程树回收语义。宿主若不传这两个字段，新表照旧各建一份。
- `config_edit` 读写的是 `~/.OmniCrawl/config.toml`：配置环境由 `RegistryOptions.config_env` 注入
  （未注入时按进程环境解析）。读整份配置时凭据值打码为 `<已隐藏>`，键名与结构保留；写按点分路径设值，
  中间层缺失自动补齐、穿过标量则报错不写。它是写操作，声明里标了 `requires_confirmation`。
- 取消令牌（`tools::command::CancelToken`）既然跨回合、跨重建沿用，**就必须在每回合开始时复位**
  （`CancelToken::reset`）：TUI 在 `dispatch_submission` 发 `turn.submit` 前复位，无头运行器在
  `TurnRunner::run_turn` 开头复位。不复位时「`Esc` 取消后继续对话」的下一回合里，每个
  `bash` / `powershell` 都会在子进程刚起来时被判定为已取消——令牌只置位不回零，是跨回合状态。

## 决策模型审查（可选，默认关闭）

`review.rs` 是 `approval.mode = review` 的审查闸：只有五类审批对象会交给审查者做最后一道
安全闸——网络访问（shell 联网命令，不含 `web_search` / `fetcher` 专用工具）、MCP 工具调用、
写文件、删除文件、请求扩大权限；其余类型的工具调用不触发审查，直接放行。失败一律
fail-closed。默认走对话模型
（独立身份提示词 + 一次单轮补全，`{"approve": ...}` JSON）；`decision_models.toml` 的
`[features] tool_call_review` 打开后改走结构化决策模型（`ReviewChannel`，`review_options_from_config`
由 TUI 与本地 API 共用装配）。

- 决策通道把同一份待审查负载当 `state`，提**两个** choice 提问：`tool_call_verdict`
  （`approve` / `reject`）与 `tool_call_reject_reason`（拒绝理由，候选项键 `r0`、`r1`…，
  候选表见 `DECISION_REVIEW_REJECT_REASONS`：未经允许写入或删除工作区外文件、删除范围越界、
  写入或删除目标不明确、下载脚本后直接执行、网络访问目标不明确或超出任务范围、MCP 工具调用
  与任务不符或超出授权范围、调用与任务目标不符）。一次往返取回两个答案，不生成文本、不用解析。
- 判定拒绝时，拒绝文案以**选中的候选理由**开头（附置信度），主模型一眼能看出这是审查者的判断
  而不是决策服务故障；理由答案缺失或键落在候选表之外时退回原有的「决策模型判定拒绝（confidence …，
  响应：…）」诊断文案，不编造理由。
- 出网内容沿用 `[desensitization]` 旁路（`masking_from_config`）；决策渠道不可用、开关打开但没
  渠道、响应取不出答案都算拒绝（fail-closed，不退化成对话模型审查）。
- 回环用例在 `review.rs` 内部自带（`DecisionCassette`：`set_choice` / `set_reason` 两个旋钮，
  覆盖结论解析、选中理由、表外键与缺答回落）。

## 检索重排（决策模型排序可选、默认关闭；BM25 固定启用）

记忆搜索和工作日志检索仅在 `[memory_rerank] enabled` 开启时使用独立重排序模型。
它们与 Skill 检索共用重排客户端和失败冷却期，返回条数受 `max_results` 限制。

`decision_models.toml` 的 `[features]` 中，`skill_search_rerank` 控制 Skill 检索的决策模型排序。
TUI 和本地 API 通过 `rerank_options_from_config` 装配 `RegistryOptions.skill_rerank`。

- 带关键词检索时，本地先取最多 20 条候选（`RERANK_POOL_LIMIT`）。开启决策排序后，
  `tools/decision_search.rs` 按关键词覆盖面选出最多 10 条，每批最多 5 条交给决策模型。
  `skill_search` 最多返回 10 条。
- 出网内容沿用审查通道的 `[desensitization]` 旁路（`review::masking_from_config`）；脱敏构造失败
  按「重排不可用」处理，绝不外发原文。
- `RerankClient` 是注入点：测试用桩替换真实 HTTP 调用，回环用例在 `decision_search.rs` 内部自带。

## 抓取引擎（`tools/fetch_engines.rs`）

`fetcher` 默认本地直连（`[fetcher] engine = "local"`），网络受限或站点对直连不友好时可以改走第三方抓取接口：

| 引擎 | 端点 | 鉴权 | 正文 |
| --- | --- | --- | --- |
| tavily | `POST /extract` | `Authorization: Bearer` | `results[].raw_content` |
| exa | `POST /contents` | `x-api-key` | `results[].text` |
| firecrawl | `POST /v2/scrape` | `Authorization: Bearer` | `data.markdown` |
| anysearch | `POST /v1/extract` | `Authorization: Bearer`（可匿名） | `data.content` |
| tinyfish | `POST https://api.fetch.tinyfish.ai` | `X-API-Key` | `results[].text` |
| deepseek | `POST /v1/tools/fetch` | `Authorization: Bearer` | `content` |

- **凭据复用 `[web_search]` 段**：两边打的是同一批服务，Key 不填两遍，抓取页也不单独存凭据。
- **DeepSeek 的抓取地址跟随 `deepseek_search_url`**：填了网关就打到网关（路径补成 `/v1/tools/fetch`，
  带路由的地址原样使用），留空才用官方地址。同一把 Key 只在同一个主机上有效，抓取写死官方时网关的
  Key 会被发到 `api.deepseek.com`，回 401。
- **`balanced` 在多家之间轮转**：额度各家分别计费，摊开之后单一渠道消耗慢得多。有凭据的引擎才参与，
  AnySearch 无 Key 也参与（匿名额度）。轮转游标是进程内原子计数，不落盘。
- **两处「回包里也有失败」必须照做**：Tavily 单网址失败进 `failed_results`、TinyFish 进 `errors[]`，
  HTTP 状态都还是 200。只看状态码会把失败当成功，正文变成空串。
- **失败回落**：`fallback_local`（默认开）为真时，接口失败改走本地直连并记一条诊断；
  关掉它等于要求「要么用接口要么失败」，接口的原因原样交给模型。
- `max_html` 与 `.txt`、`.md`、`.markdown`、`.xml`、`.json`、`.jsonl`、`.csv` 原始资源直接抓取源站，不交正文提取接口；文本响应保留原文与换行。
- AnySearch 的 HTTP 422 表示该网址无法提取，不代表接口整体不可用；普通网页仍按 `fallback_local` 决定是否直连。
- 接口回的是清洗过的正文，因此不再走本地 HTML 提取与 JS 重建，只按 `max_chars` 收口。
- 抓取接口与本地直连共用同一条指纹传输、同一套代理判定，切引擎不会让出网特征突变。

## 联网搜索重排序（`tools/web_rank.rs`）

联网搜索**不走上面那条 choice 排名**：它的名次是**三路加权**的结果。

| 一路 | 归一化 | 权重 |
| --- | --- | --- |
| 搜索原始排序（引擎自己的名次） | 第 1 名 1.0，最后一名 0.0，线性递减 | 0.25 |
| 决策模型综合置信度 | 是否相关 × 相关程度 × 是否符合提问目的 | 0.60 |
| 时间远近（发布时间） | 距今越近越高，按 180 天半衰期指数衰减 | 0.15 |

- **决策模型对一个网站只发一个请求、整路并发**：单次只判一个站点与三个小问题（`relevant` /
  `degree` / `purpose`），比把整路候选塞进一个请求快得多，也不会因为候选多而超时。三个问题各有
  逐项置信度时取期望（`Σ 概率 × 档位`），只有胜出项时取该档位；三级相乘，不相关的结果拿不到分。
- **时间这一路只看发布时间**：`WebSearchResult.published` 由各引擎的响应解析成 Unix 秒（GitHub 用
  `pushed_at`/`updated_at`，接口型引擎认 `published_date`/`published_at`/`date` 等）。引擎没给日期的
  候选拿已有时段的均值参与：既不埋到最后，也不凭空加成；整路都没有日期时这一路彻底缺席，名次
  退回原始排序 + 决策模型两路。未来时间按「刚发布」处理，不给额外加分。
- 某个站点判定失败时按**已判定站点的均值**参与（既不埋到最后，也不凭空加分）；全部失败或决策
  服务不可用就整路退回搜索原始排序加权时间，`diagnostics` 记一条警告，搜索不会失败。
- `web_search_rerank` 开关只管决策这一路：关掉时名次由搜索原始排序与时间共同决定。
- 排序后每路保留 `RERANK_KEEP_PER_CHANNEL`（5）条。`engine=mixed` 时每路各自重排、各自 ≤5 条，
  合并后总量随渠道数增长（N 路 × 5 条），没有固定总量上限；只有调用方显式给了 `max_results`
  才收窄总数。单引擎调用就是「唯一一路」，因此同样只回 5 条。
- **参与渠道**：`engine=mixed` 默认只跑 DuckDuckGo 与已配凭据的接口型渠道（AnySearch 无凭据也参与；Keenable 匿名额度是出口 IP 共享的公共池，混进综合搜索会持续摊薄它，因此参与综合搜索需配 Key）；
  GitHub / arXiv / Hugging Face 是垂直站点，用 `sources` 参数点名才加进来，单独选它们作引擎时不受影响。
  `engine=balanced` 复用同一套参与渠道（不含垂直站点与 `mixed`/`balanced` 自身），按进程内原子游标轮转选一家，
  只发这一家的请求；该家失败或没有结果就按候选顺序依次回落到下一家，全部失败才报错。
- 候选不比保留数多时不排序（没有可筛选的余地），条数交回 `max_results`。
- 出网内容同样走 `[desensitization]` 旁路；脱敏构造失败按「判定不可用」处理，绝不外发原文。

五个调用点（`review.rs` 的工具调用审查、本模块的检索重排、联网搜索重排序、提问托管、
工具调用淘汰）共用 `decision_wire`
这一层线格式：按渠道的 `mode` 把同一份 `state` + `questions` 组装成请求（`jev` 与
`onejev` 都走 `POST {base_url}/v1/systemone`；`cloudflare_workers_ai` 同样发原生
`{model, state, questions}`，只是地址由配置域按账户号折算成 Workers AI 的 Run 端点
`{account_id}/ai/run/{model}`，模型 ID 在路径上；`chat_completions` 走
`POST {base_url}/chat/completions`，基地址按 OpenAI 兼容口径填到 `/v1`，并把
`state` + `questions` 作为 user 消息发出），并从响应里取出 `answers`（对话补全从
`choices[0].message.content` 里解析；原生形状读顶层 `answers`，也认 Workers AI REST 的
`result.answers` 外层包装）。
“是不是对话补全形状”只由 `uses_chat_completions` 判一次。新增请求方式只需改配置域与这一层，
调用点的解析逻辑不动。

`post_body` 是这一层唯一的传输落点，因此**上游重试也只实现一次**：按渠道的 `retry_count`
（默认 3）对连接失败、超时与 5xx 做 `0.2s → 0.4s → 0.8s`（封顶 2s）退避重试，4xx 立即回错
（请求本身的问题），响应读不出可用答案不重试（不猜、不编）。

## 新提问建议（可选，默认关闭）

开启 `config.toml` 的 `[suggestion] skills` 后，每次提问都会把提问、操作系统、架构、工作目录、时区、
已发现的 Skill 清单发给建议模型。每个 Skill 仅包含元数据 YAML frontmatter 中的 `name` 与 `description`，不发送 `SKILL.md` 正文。请确认所选渠道可接收这些内容。
指定普通模型时按返回顺序筛选已安装的 Skill，指定决策模型时按 `choice` 逐项判断并排序。渠道不可用时跳过建议。
跟随主模型时，宿主从提问中提取关键词后进行本地 BM25 检索。三种方式都只向提问末尾追加最多三个名称。

| 开关（`[suggestion]`） | 检索词 | 检索单元 | 建议行 |
| --- | --- | --- | --- |
| `skills` | 技能词 | 名称 + 描述 + 正文（`search_meta`） | `建议使用skills：pdf、docx。` |

- **为什么不是纯 BM25**：整句「帮我修改这份文档里的标题」里的「帮我」「这份」对候选表毫无
  区分度，而「文档」恰好就是 Skill 描述与正文里的词。识别一次、检索一次，比分词整句更准。
- 关键词识别走**主模型渠道**（`MainModelKeywordClient`，提示词 `suggestion_keywords_system.md`，
  输出 `{"skills": [...]}`），推理强度**固定 `low`**（`KEYWORDS_REASONING_EFFORT`）：最多取 6 个词
  （`KEYWORDS_LIMIT`）。
- **识别失败一律 fail-open**：退化为「整条提问当检索词」（`SuggestKeywords::Raw`），建议照旧能
  出，只是不如识别精确；渠道没配齐时同样走这条退化路径，不会把建议整条关掉。
- 检索本身纯本地（`omnicrawl_extensions::bm25`，毫秒级）：`SkillSource::Live` 下用 `SkillManager`
  扫一次索引（覆盖本会话内新装的 Skill）、按技能词对「名称 + 描述 + 正文」做 BM25 检索挑出池子
  （`SKILL_SUGGESTION_POOL = 8`）。池子的顺序**就是**最终名单顺序，直接截到 3 个名字注入
  （`SUGGESTION_LIMIT`）：候选项只带描述，再拿它重算一次 BM25 会丢掉正文的贡献，靠正文命中的
  Skill 在二次打分里与检索词没有交集，整条建议会被清零。技能词为空时跳过检索。
- 名单非空时在 user 尾部追加一行（`insert_suggestions`）；没有建议时原文照发。展示层用
  `split_suggestion` 把尾部连续的建议行拆出来（**按行原样返回**，不拼成一句），在 `user：`
  标签之后单独渲染。
- 装配入口 `suggest_options_from_config(env)`（开关）与 `keyword_client(KeywordChannel)` /
  `keyword_client_from_config(env)`（识别器）由 TUI 与本地 API 共用。TUI 用 `keyword_client` 传
  **当前模型视图**：命令行 `--model` 与运行期切模型都还没写盘，读配置会让识别继续用旧渠道。
- 两个接入点都在提交前：无头宿主的 `TurnRunner::submit` 里就地拼接；TUI 因为不能阻塞 UI 线程，
  把「识别 + 检索」一起放到后台线程（`start_suggestion` / `drain_suggest_results`），结果回来
  才提交回合。

## 提问托管（可选，默认关闭）

`tools/decision_choice.rs` 把 `ask_user` 的**有选项**提问交给结构化决策模型自动作答
（`decision_models.toml` 的 `[features] ask_user_custody`，`custody_options_from_config(env)`
由 TUI 与本地 API 共用）。

- 请求的 `state` 带三类上下文：`question`（提问正文）、`user_prompt`（用户本回合的请求）、
  `advisor_replies`（本回合已有的顾问答复，没有时该字段不出现）；问题是一个 `choice` 提问
  （候选项键 `o0`、`o1`…），读回 `answers.<id>.choice` 对应的选项作为答案，缺失时退化取
  `probabilities` 最高的一项。
- 候选项末尾固定追加一项「我有自己的想法...」（面板自定义作答入口的同款文案）：选它就等于说
  给定选项都答不上这个问题、要用户自己填答案，托管按不可用处理并退回人工提问。没有这一项时，
  需要用户手写内容的提问会被决策模型硬选一个示例选项，替用户编出他没写过的答案。
- **没有选项的提问不托管**：决策模型只能从给定候选项里选，写不出自由文本，因此照旧交给用户。
- **失败一律 fail-open**：开关没开、没有可用决策渠道、缺凭据、请求失败、响应不可解析都退回人工
  提问，面板照旧停在那里等用户（与检索重排同一语义，和审查通道的 fail-closed 相反）。
- 自动作答在会话流里留一条可见提示（`custody_notice`：提问 → 选中项），用户看不到面板也能知道
  发生了什么。出网内容沿用审查通道的 `[desensitization]` 旁路。
- `ChoiceClient` 是注入点：回环用例在 `decision_choice.rs` 内部自带；流程用例在
  `tests/turn_flow.rs`（`custody_answers_the_question_without_asking_the_user`）用 `FixedChoice` 桩。

## 与两端的边界

- **内核**：只走协议 v1（`rust/docs/protocol-v1.md`）。模型请求由内核自己发（`initialize.model`），
  宿主只执行工具并把整批观察按模型顺序回填。
- **界面（TUI）**：`omnicrawl-tui` 依赖本 crate，并按原路径再导出 `tools` / `host` / `kernel`，
  因此历史调用点与集成测试无需改动。渲染与按键仍留在 TUI。
- **API（`omnicrawl-api`）**：用 [`turn::TurnRunner`] 驱动回合，用 [`turn::Interactor`] 把审批与提问
  接到 HTTP（阻塞等待用户决定）；事件出口直接翻成 SSE。

## 无头回合运行器

```rust
let runner = TurnRunner::new(kernel, options, &registry_options)?;   // 起表与握手前准备
runner.handshake(&mut |event| { /* 事件出口 */ })?;
let outcome = runner.submit("你好", &control, &mut interactor, &mut |event| { /* 事件出口 */ })?;
```

- `TurnControl` 是跨线程取消开关：置位后 `submit` 先发 `turn.cancel`，再回收本回合的进程树与后台任务，
  最后以 `TurnError::Cancelled` 收尾。运行器与工具表跨回合复用（API 服务持同一份 `TurnRunner`），
  因此 `run_turn` 开头会复位工具表的取消令牌；取消只对当回合生效，下一回合照常执行命令。
- `Interactor` 是唯一的「问人」入口：`decide`（审批）与 `answer`（提问）。API 侧的实现会阻塞等待
  HTTP 提交的决定；`None` 一律按拒绝/未作答处理，与 Python 的超时语义一致。
- 事件出口收到的是协议通知原文（[`omnicrawl_ipc::bridge::HostEvent`]），另加宿主产生的
  `tool.started` / `tool.finished` / `todo.update`（协议规定工具生命周期由宿主发出）。
  每个调用只报一次开始与一次完成：清单工具成功时不产生工具卡，只发 `todo.update`。
- 批次超时按**绝对截止时间**算（与 Python 一致）：到点未回填的调用写成超时结果，后台线程继续跑但结果被丢弃。
- `RunnerOptions.prompt` 给 `Some(PromptRuntime)` 时，握手以它为准发 system prompt 与
  `context_messages`；`None`（嵌入与测试自备运行器）才用 `KernelModelConfig.system_prompt`。

## 验证

```bash
cd rust
cargo test -p omnicrawl-host        # 单元测试 + tests/turn_flow.rs 的流程测试
cargo clippy -p omnicrawl-host --all-targets -- -D warnings
```

`tests/turn_flow.rs` 用一对内存管道做脚本化假内核，钉住握手（含被拒）、整批工具定调、
提问作答、提问托管、Skill 建议（含无建议）、取消、取消后继续与内核退出等路径；`tools/` 的执行体另有与 Python 真实现的对照测试，见
`crates/omnicrawl-tui/tests/*_parity.rs`（按原路径驱动本 crate 的工具表）。

## 已知差异

- TUI 的回合循环实现在 `omnicrawl-tui` 内部（历史原因），审批与审查闸在 TUI 侧按同一顺序、
  同一文案实现了一份，两处改动需同步。
- `initialize.model.prompt_cache_identity` 在 `TurnRunner::handshake` 里装配：工具表就位后按
  system prompt / 工作区 / 项目规范 / Skill 索引 / 工具声明算出七字段身份。`RunnerOptions.prompt`
  有值（API 与 TUI 都走这条路）时用**真实的**项目规范与 Skill 索引参与哈希；嵌入了自备
  `TurnRunner` 且没给装配结果时按空集，与它实际发出的稳定前缀一致。
- `RunnerOptions.prompt` 是提示词装配结果的入口：有它时握手用装配出来的 system prompt 与
  `context_messages`（模板 / AGENTS.md / Skill 索引 / 运行环境），无装配运行期才沿用
  `KernelModelConfig` 里的文本。无头宿主与 TUI 因此共用同一份提示词口径。
- `resume` / `undo` 之外的会话动作仍由内核与 `omnicrawl-session` 承担，这里不做会话落盘。
- 工具声明的 `update_todos` 成功路径不发 `tool.finished`（对齐 Python），失败路径仍发。
- `pause_work` 不产生工具生命周期事件（Python 会发一次开始/完成）；当前 API 未使用该工具。
