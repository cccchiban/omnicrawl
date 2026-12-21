# omnicrawl-config

配置域：TOML 读写、路径解析、模型与功能开关。语义基准是 `omnicrawl/config/` 下的
`core/`（runtime / settings / workspace / bootstrap）、`models/`（llm / llm_multi /
llm_client / model_store / model_catalog / channels / vision）与 `features/`（advisor /
agent_workspace / approval / context_compaction / desensitization / image_gen / run_guard /
subagents / tool_output_compression / tools / tts）。

内核要脱离宿主独立运行时，这些答案不能再由 Python 提供：配置文件在哪、用哪个模型、
走哪个协议、上下文窗口多大、开哪些功能、审批是哪种模式。

## 已搬范围

**`core/runtime`**：配置文件路径解析（显式路径 > `~/.OmniCrawl/<name>.toml`，没有环境变量这一级）、
`.toml` 后缀校验、UTF-8（含 BOM）读取、空文件与遗留 `config.json` 的报错、子对象读取、
TOML 原子写回（同目录临时文件 + 替换，Windows 短暂 Access Denied 重试 8 次 × 0.05s 退避）、
旧用户目录迁移（同名冲突落 `<name>.migrated.bak`，必要时 `.migrated.N.bak`，任何失败保留旧目录）。

**`src/toml.rs`**：解析用 `toml` crate，**写回自实现**。两侧会交替读写同一份 `config.toml`，
所以文本按 `tomli_w.dumps` 的形状逐字节对齐：顶层标量在前、子表随后并以空行分隔、
中间层空壳表不占段落（只有带标量或叶子空表才写表头）、非空数组一律多行（每元素一行 +
尾逗号，缩进按层 +4）、键名只在 `[A-Za-z0-9_-]+` 时裸写、字符串按 `\b \t \n \f \r \" \\`
与 `\uXXXX`（< 0x20 或 0x7f）转义、浮点用 Python `repr` 写法。

**`models/llm`**：`LlmConfig` 运行视图与归一化校验（用户代理换行、窗口正整数、legacy 三件套、
custom 的 model/api_key）、`thinking_enabled`、`ActiveModelRef`、推理强度别名与报错文案、
`load_llm_config`（单模型与多模型两条路径都只读配置段）、`save_reasoning_effort`、`save_active_model_ref`。

`LlmConfig.prompt_cache` 是 Provider 能力声明（`Option<bool>`）：只由自定义模型条目的
`capabilities.prompt_cache` 填充，detected / legacy 路径保持 `None`。宿主握手时据此设置
`initialize.model.prompt_cache_capable`，内核的 `should_send_prompt_cache_key` 用它决定
是否给非 GPT 系列也下发 `prompt_cache_key`。

**`models/model_store`**：`models.toml` 的解析、校验与写回。key 形状、凭据字段拒绝
（`api_key`/`token`/`cookie`/`authorization`）、别名冲突、排序（`sort_order` → `display_name`
小写 → key）、能力与顶层窗口的双向回填、`temperature` 的 `provider_options` 回退、
写回时「只写有意义的非默认能力」。

**`models/vision`**：视觉代理开关与有序模型引用（含重复检测）、`vision.models` 的逐项校验、
原生视觉三态开关（`parse_native_vision` / `resolve_native_vision` 的「模型覆盖 > 渠道覆盖 >
未配置」）、`save_native_vision` 的 model/channel 两个写入范围。

**`models/llm_multi`**：多模型 Profile 解析（`is_multi_model_section` / `parse_profiles`）、
`active_model` 与 `OMNICRAWL_MODEL` / `OMNICRAWL_PROFILE` 的来源判定、Profile 存在/启用与
协议匹配校验、凭据解析（只认明文 `api_key`）、窗口覆盖规则、模型选择
（自定义 key/别名、`profile/model_id`、裸 model_id）与 `llm_config_to_profile_and_descriptor`。

**`features/approval`**：审批模式别名表（11 条）、归一化与报错文案、中文显示名、
`load_approval_mode`（`mode` 键 > `auto_review` > `auto_approve` > 默认审查）、
`save_approval_mode`、`load_approval_review_model`。

**`features/tools`**：30 个内置工具开关的键表、默认表（除 `powershell` 全开）、
读取旧配置时忽略 `list`、`find`、`grep`，新写入拒绝这些键。旧版按作用域拆分的记忆工具名归一化、`load_tool_switches` / `load_disabled_tools`、
批量写回（先全校验再一次性写盘；写回顺序跟调用方给的顺序）。

**`features/context_compaction`**：`context_compaction` 段的严格校验（整数区间、比值
`0 < v < 1`、`failure_fallback` 仅支持 `deterministic`）、未知配置项拒绝、已废弃字段
`minimum_turns_between_model_compactions` 忽略。

**`features/run_guard`**：`[run_guard]` 三段（总开关 / `guard` / `continue`）的区间校验、
错误码白名单去重与上限 32、未知字段拒绝（三个前缀分别报错）、`save_run_guard_config` 写回。
缺省值与本机持续运转标准模板 `config.example.toml` 一致（`max_blocks = 100000`、
`max_chars = 5000000`）；配置文件里显式写出的取值原样保留。

## 与 Python 的差异

- **环境变量一律不读**：配置路径、模型选择、凭据、功能开关都只读 TOML；`ConfigEnvironment`
  只承载家目录、平台名与 `APPDATA`/`XDG_CONFIG_HOME` 这类系统级路径信息。`from_process()` 取
  真实进程环境，`new(home, platform)` 只认显式注入（对照测试用后者，与 Python 侧清空
  `os.environ` 同义）。这条差异导致依赖环境变量维度的 parity 用例被删除或改写。
- **不搬 `project_root` / `_is_development_environment`**：Python 侧已注明它们不参与默认路径
  解析（Rust 侧没有「源码目录」这个运行时概念）。
- **路径字符串化**：按 `pathlib` 的观感对齐（统一分隔符、去掉 `.` 段、合并重复分隔符、
  去掉尾随分隔符、空路径归一成 `.`），因为路径会进错误文案。`..` 段与 UNC 前缀都保留。
- **读路径与写路径同源**：Python 的 `resolve_*_write_path` 与 `resolve_*_path` 实现等价，
  Rust 侧保留两个名字以便调用点自述意图。
- **`_strip_none`**：TOML 没有 null，Rust 文档类型本身不表达 `None`，调用方构造时跳过该键。
- **迁移不跨卷**：`shutil.move` 在跨设备时会退化成 copy+delete，Rust 侧只做 `rename`；
  跨卷会报错并保留旧目录（无数据丢失），不会静默降级。
- **`models/llm_client.py` 不在本 crate 重复搬**：`OpenAIResponseLLM` 的网络调用已由
  `omnicrawl-llm` 的运行时承担，异常分类文案（`format_request_error`）与负载解析
  （`extract_stream_text` / `extract_token_usage` / `_find_usage_payload`）分别对应
  `omnicrawl-llm` 的 `errors::map_exception` 与 `usage::usage_from_openai_payload`。
- **发现模型的能力字段**：内核 `DiscoveryModel` 与 Python 对齐，另带 `capabilities`（按协议的保守默认）与 `context_window_tokens`（发现阶段为 0，目录按 Profile 默认窗口回填）；其余字段 `profile_id/provider/protocol/model_id/
  display_name`，Python 侧的 `capabilities`/`context_window_tokens` 已同样可取。
- **类型即校验**：Python 里「取值必须是 `bool`/`int`/字符串」的 `isinstance` 分支在 Rust 侧由
  类型保证，因此没有对应用例；跨字段与跨字段区间校验仍全部对照。
- **文案差异**：底层库的错误尾巴随实现不同（IO 错误、TOML 解析位置）。数据集对这类文案只
  对照到「解析失败：<路径>，」之前。
- **未对照**：`datetime` 值的写法、`NaN`/`inf` 浮点、`pathlib` 在文件名为空时 `with_suffix`
  抛 `ValueError` 的行为、`bool` 被当作 `int` 的窗口取值。

## 重复实现的收敛

`omnicrawl-controllers/src/settings.rs` 在本 crate 出现之前已搬了审批模式别名与推理强度
归一化（Python 侧这两张表只有 `config/features/approval.py` 与 `config/models/llm.py` 一份）。
本轮已把该文件里的别名表、`VALID_REASONING_EFFORTS` 与两个归一化函数改为复用本 crate 的
实现（常量 `pub use`，函数转 `AgentError`），controllers 的 30 个测试套件保持全绿。

## 已搬范围（续：其余 features / core / models）

**`features/` 其余模块**：`advisor`（默认关闭、推理档位校验、执行者黑名单归一化）、
`agent_workspace`（worktree/local 与退出策略枚举校验）、`desensitization`（27 个字段的开关、
熵参数与 NER 取值域校验）、`image_gen`（Base URL、`auto|宽x高` 尺寸、质量与格式枚举；
另带 `provider` 服务商路由（openai / gemini / grok / dall-e-3 / mj）与 Gemini、Grok 侧的
`aspect_ratio`/`image_size` 取值域；切到某通道且沿用别家的出厂端点/模型时折算成该通道的默认值，
DALL·E 3 另按固定三档尺寸与 `standard|hd` 校验）、
`tool_output_compression`（思考档位与四个正整数预算）、`tts`（总开关、播放行为与输出目录三个
通用键）、`tts_cloud`（服务商路由与 OpenAI / Gemini 两家的接口参数，凭据只认段内明文 `api_key`，
没有环境变量通道）、`subagents`（独立 `subagents.toml`、
`models.<角色>` 覆盖）。

**`features/web_search`（Rust 专有）**：联网搜索段（`[web_search]`），默认引擎
（`duckduckgo` / `github` / `arxiv` / `huggingface` /
`tavily` / `exa` / `firecrawl` / `anysearch` / `tinyfish` / `deepseek` / `grok` / `keenable` /
`mixed` / `balanced`，清单由 `WEB_SEARCH_ENGINES` 唯一提供）与各接口型引擎的 API Key（AnySearch 的 Key 可选：
留空即按 IP 走匿名免费额度；TinyFish 必配，走 `X-API-Key` 的 `GET` 检索接口；Keenable 的 Key 同样
可选——填了走 `/v1/search` 按组织限速，留空走 `/v1/search/public` 按 IP 限流且与同出口 IP 共享公共池，
两种都能搜索，差别只在速率）。`mixed` 是混合搜索
（并发查询多个渠道并去重合并，执行体在宿主侧）；`balanced` 是多引擎负载均衡
（复用综合搜索的可用渠道集合，每次按进程内轮转只请求一家，失败按顺序回落下一家，不并发全发）。
引擎只由本段决定：工具参数里的 `engine` 无效，
agent 不能按单次任务改搜索通路。与前几段分开是刻意的：`[tools]` 只管工具
是否进表，本段管「这台机器走哪条搜索通路、接口型引擎用什么凭据」。因此不进 parity 数据集，
自带 `tests/web_search_config.rs`：默认值（默认引擎无凭据、各把 Key 为空）、引擎名大小写与
空白归一、空串按「没填」回落默认值、非法引擎报错并列出全部候选、逐引擎的凭据解析、
写回只动本段且非法取值不落盘。

**`features/fetcher`（Rust 专有）**：抓取引擎段（`[fetcher]`），`engine` 取 `local`（默认，
本地直连）或 `tavily` / `exa` / `firecrawl` / `anysearch` / `tinyfish` / `deepseek`（交给该服务的抓取
接口）或 `balanced`（在有凭据的引擎之间轮转，摊开各家额度），清单由 `FETCH_ENGINES` 唯一提供；
`fallback_local`（默认 `true`）决定接口失败时是否改走本地直连。凭据不在这里：抓取接口与联网搜索打的
是同一批服务，宿主装配时从 `[web_search]` 段取同一把 Key，本段只管「用谁」。引擎只由本段决定：工具
调用不能按单次任务改抓取通路。不进 parity 数据集，自带 `tests/fetcher_config.rs`：缺段默认值
（`local` + 回落开启）、引擎名大小写与空白归一、未知引擎报错并列出全部候选、显式关掉回落能读回、
写回只动本段（其它段与搜索凭据原样保留）、段形状错误直接报错。

**`features/decision_model`（Rust 专有）**：结构化决策模型配置（独立 `decision_models.toml`），
面向「不生成文本、只对有类型的提问给出校准答案」的第二类服务。四种请求方式（`mode`）：

* `jev`（默认）——官方 TypeSafe System One 接口：`POST {base_url}/v1/systemone`、Bearer 鉴权，
  `state` + `questions` 直接进请求体，响应里的 `answers` 就是答案；模型名 `jev-latest` / 固定版本。
* `onejev`——同一路径与形状的本机自部署（`qev` 服务）：回环地址走命名管道，不强制 API Key。
* `chat_completions`——OpenAI 兼容接口：`POST {base_url}/chat/completions`（`base_url` 按
  OpenAI 兼容口径填到 `/v1`，同 `[image_gen]`），同一份
  `state` + `questions` 作为一条 user 消息的 JSON 文本发出并要求 JSON 输出，答案从
  `choices[0].message.content` 里解析出同一形状的 `answers`（负载组装与解析在
  `omnicrawl-host::decision_wire`）。
* `cloudflare_workers_ai`——Cloudflare Workers AI 上的决策模型（`@cf/cloudflare/clef-flash`、
  `@cf/cloudflare/clef`）：请求与响应形状同 `jev`（`model` + `state` + `questions`
  进、顶层 `answers` 出），走原生 Run 端点。没有 `base_url` 可填——地址由
  `cloudflare_ai_base_url(account_id)` 按官方固定前缀拼出
  （`https://api.cloudflare.com/client/v4/accounts/<id>/ai/run`），调用时再追加模型 ID；
  账户号存 `account_id`（仅本方式使用，其余方式归一化时清空）。填 `account_id` + `api_key`
  （Cloudflare API Token，需 Workers AI 读取权限），模型名形如
  `@cf/cloudflare/clef-flash`。**不能**走 OpenAI 兼容的 `/ai/v1/chat/completions`：那条路径
  只服务文本生成模型，把决策模型送上去会被判「缺少 model/state/questions」（即 cf 渠道曾
  报出的 HTTP 400）。另注意请求体的 `model` 只认模型 ID 最后一段（`clef` / `clef-flash`），
  传全名会报 `'/model' failed test`；前缀由 `decision_wire` 统一剥除。

与 `models.toml` 分开是刻意的：决策渠道与对话渠道是两套服务地址与命名空间，混在一起会被
对话侧的目录与能力解析当成候选模型；它也**不并入** `llm.profiles`（`initialize` 里没有对映
字段）。同样不进 parity 数据集，自带模块内测试（默认一条 Jev 渠道、各种请求方式的端点折算
（含账户号折算出 Cloudflare 官方端点）、读写往返、默认渠道折算、取值域与重复 key 校验）。
接入点：`DecisionChannelConfig::decide_url()` 与 `resolve_api_key()`，以及
`DecisionModelConfiguration::active_channel()`。渠道级 `retry_count`（默认 3、上限 10、0 表示
不重试）交由出站落点 `omnicrawl-host::decision_wire::post_body` 消费。

同一文件里的 `[features]` 段是功能开关（`DECISION_SWITCHES` 是唯一来源：读盘、写盘、界面与
测试都读它；新增开关只需往表里加一项）。当前五项：
`tool_call_review`（工具调用审查使用决策模型）、`skill_search_rerank`（Skill 检索使用
决策模型排序）、`web_search_rerank`（联网搜索使用决策模型重排序）、`ask_user_custody`（提问由
决策模型自动作答）与 `tool_call_prune`（旧一轮工具调用按需淘汰），均默认关闭；读写走
`load_decision_switches` / `save_decision_switch`——前者读不出来时
按默认值回落，后者保留同段其他键（含已卸载的旧开关键）与 `channels` 段。联网搜索的重排序是三路加权（搜索原始
排序、决策模型综合置信度、发布时间的时间远近），决策这一路由本开关控制，关掉即只剩原始
排序加权时间。

`config.toml` 的 `[suggestion] skills` 控制 Skill 建议。`model_kind` 默认 `main`，跟随当前主模型。
选择 `model` 或 `decision_model` 时，`model_key` 分别指定已启用的普通渠道或决策渠道。
旧的 `tool_suggestion` / `subagent_suggestion` /
`skill_suggestion` 三个键已删除，只有 `skill_suggestion` 会按旧位置读一次，把老的「已开启」
状态迁到新段。

`DecisionSwitchSpec.page`（`SwitchPage::Decision` / `SwitchPage::Embedding`）决定界面把开关画
在哪一页：配置位置与开关表都不变；检索排序开关都标为 `Decision`，画在 TUI 的
「结构化决策模型」页。

**`core/settings`**：`load_feature_enabled`（`subagents` 段走独立文件）、
`save_context_window_tokens`（legacy 段 / 多模型 `defaults` / `models.toml` 条目三路）、
`save_context_compaction_trigger_percent`、`save_subagent_setting`（复用设置面板白名单校验）、
`save_feature_enabled`、`load_show_thinking` / `save_show_thinking`，以及 `save_mcp_config`
（MCP 配置以 `McpConfigData` 视图注入，服务端顺序即写回顺序）。

**`core/workspace`**：`[workspace] root` 的读取与写回（路径按 `expanduser` + `abspath` 归一化）。

**`core/context`**：工作区上下文检测，对应 `omnicrawl/workspace/context.py`；启动目录优先，支持
`AI_VOICE_CHAT_LAUNCH_CWD` 覆盖，已有文件取父目录，解析失败或路径不存在回退当前目录。
TUI 与本地 API 共用该模块，避免入口之间的工作区判定漂移。

**`core/bootstrap`**：首次启动编排——模板落盘、Profile 与模型配置读取、API Key 收集、
启动检查与启动提示文案。模板资源、渠道向导与 API Key 输入都走 `StartupPorts` 注入；
`check_model_config` 是公开的判定入口。

**`models/channels`**：渠道集合的成对读写（`config.toml` 的 profile ＋ `models.toml` 的条目）、
`unique_channel_key`、渠道校验（key 形状、协议与 Provider 匹配、Base URL、User-Agent 换行、
Profile 复用冲突）、写回后失效 profile 与条目的清理、`models.toml` 凭据剔除、
两次写盘任一失败的**回滚**，以及凭据完备性判定。

**`models/model_catalog`**：双列目录（custom / detected / diagnostics / current）、
`/models` 探测的请求构造与全部失败分支文案、发现缓存的 TTL 与 LRU 上限、
`save_llm_model` 的三条写回路径（单模型段 / 自定义条目别名 / Profile 目标）。
网络与时钟由 `ModelListFetch`、`CatalogPorts` 注入。

## 仍未搬（交回用户）

`models/llm_client.py` 按上文说明不重复搬。`config/` 其余部分已全部落地。

## 对照数据集

数据集是冻结契约，随仓库提交。

- `tests/fixtures/config_runtime_parity.json`：路径解析 26 例、用户目录与旧目录 5 例、
  `get_section` 10 例、`load_config_data` 15 例、写回文本 22 例、迁移 5 例 + 冲突递增 1 例。
- `tests/fixtures/config_models_parity.json`：推理强度 21 例、`LlmConfig` 归一化 20 例、
  思考开关 8 例、模型引用 3 例、模型目录解析 36 例、写回 4 例、别名解析 5 例、
  加载 8 例 + 写回 5 例、视觉 16 例 + 三态解析 6 例 + 解析覆盖 6 例 + 写回 8 例、
  多模型加载 20 例 + 模型选择 8 例 + Profile 解析 3 例 + 描述转换 1 例。
- `tests/fixtures/config_features_parity.json`：审批归一化 15 例 + 标签 4 例 + 读取 12 例 +
  写回 3 例、工具名校验 9 例 + 键表/默认表、工具开关读取 6 例 + 写回 4 例、
  上下文压缩 26 例、运行护栏 24 例 + 写回 1 例。

验证：`cargo test -p omnicrawl-config`（10 个套件 / 59 项全绿，
含新增的 `features_extra_parity` 14 项、`core_parity` 13 项、`channels_parity` 7 项、
`catalog_parity` 5 项）、
`cargo test -p omnicrawl-config -p omnicrawl-controllers`（30 套件 / 201 项全绿）、
`cargo fmt -p omnicrawl-config -p omnicrawl-controllers -- --check`、
`cargo clippy -p omnicrawl-config -p omnicrawl-controllers --all-targets -- -D warnings`。

新增的数据集：

- `tests/fixtures/config_features_extra_parity.json`：advisor 读取 10 例 + 写回 2 例、
  tts 读取 10 例 + 写回 1 例、agent_workspace 读取 8 例 + 写回 1 例、
  image_gen 读取 14 例 + 写回 1 例、tool_output_compression 读取 9 例 + 写回 2 例、
  desensitization 读取 15 例 + 写回 1 例。
- `src/features/decision_model.rs` 模块内测试（非 parity）：结构化决策模型的默认渠道、
  读写往返、默认 key 折算、取值域与重复 key 校验，以及功能开关的默认值回落、写回与
  渠道段隔离、未知开关拒绝，共 8 例。
- `tests/fixtures/config_core_parity.json`：workspace 读取 5 例 + 写回 1 例、
  设置开关 6 例、窗口写回（配置 3 例 / 模型目录 3 例）、压缩阈值 5 例、
  显示思考 3 例、SubAgent 参数 4 例、MCP 写回 1 例、Node 判定 6 例、
  启动提示 5 例、首次启动编排 7 例。
- `tests/fixtures/config_channels_parity.json`：默认草稿 4 例、key 归一化 7 例、
  标签 9 例、渠道读取 7 例、写回文本 2 例、渠道校验 11 例、凭据判定 2 例（只认明文 key）。
- `tests/fixtures/config_catalog_parity.json`：`/models` 探测 18 例（含请求头与 endpoint）、
  provider 分类 16 例、候选补全 3 例、列表渲染 3 例、
  描述转换 2 例、模型写回 6 例、目录构建 4 例（含缓存命中与刷新两条路径）。
