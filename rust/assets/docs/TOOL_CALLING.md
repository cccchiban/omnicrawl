# OmniCrawl 工具调用协议

OmniCrawl 采用 Provider 原生支持的「顶层注册所有工具」方案：

- Provider 顶层 `tools` 注册当前 Agent 的**所有可见工具**（真实工具名 + 压缩描述 + 紧凑 Schema）。
- 模型在生成中直接**原生调用**这些真实工具名（返回正式 `tool_calls`）；Host 读取 `name`、`arguments`、`call_id`，按真实工具目录二次校验参数、走审批并执行，最后按 `call_id` 回传 `role=tool` 结果。
- 不再使用 `search_tools` 元工具，也没有动态声明注入：工具从对话第一轮就对模型完全可见。

真实工具的 Python 执行器、完整 Schema、审批策略、MCP 连接和工作区权限仍由 Host 持有。

## 调用流程

```text
Provider -> 顶层 tools = [read_image, bash, worklog, memory, subagent, ...]（全部可见工具，压缩声明）
模型 -> 直接原生调用真实工具（例如 bash / memory / subagent）
Host -> 读取 name / arguments / call_id -> 完整 Schema 校验 -> 审批 -> 执行
Host -> role=tool 结果（tool_call_id 回填模型发起的 call_id）
模型 -> 继续调用或输出最终答案
```

### 单次执行与重复调用规则

- 一个意图只发起一次实际操作；必须等待对应 `tool_call_id` 的完整 `role=tool` 结果后再决定下一步。
- 同一回合按“归一化工具名 + 参数”去重，Provider 生成不同 `call_id` 不代表可以重复执行。Host 会缓存同一回合已执行结果，后续完全相同调用只回填“复用上次结果”，不再次产生副作用。
- 成功结果直接作为事实继续；`invalid_arguments` 只修正参数后重试，`approval_denied` 不得绕过，`execution_failed` 必须先分析错误，超时尤其不能立即重放写入/命令调用，因为底层进程可能仍在运行。
- 工具调用本身不得被模型输出文字替代；工具结果回填后必须保留为模型观察，不得由 Provider 适配层追加“最终总结”等新的用户指令来改写任务意图；任务完成后停止调用并输出最终答复，不要为了“确认成功”机械重复同一只读或命令调用。

## 声明压缩

顶层注册所有工具后，每次请求都会携带全部声明，因此描述与 Schema 必须在**注册时**压缩：

- `description`：折叠空白（多行拼接归并为单空格），完整描述原样发送，不做长度截断。
- `parameters`：紧凑 Schema，只保留 `type`、`properties`、`required`、`enum` 和边界约束；删除长描述与默认值/示例。
- 压缩在 `build_provider_tools` / `chat_completion_tools` 两个入口同时生效（主 Agent、SubAgent、独立 Profile 共用同一套工具面）。

Host 分发前仍用工具目录的**完整 Schema** 二次校验。模型遵循压缩声明不是安全边界；参数错误时错误结果携带 `issues` 和紧凑 `contract`，模型据此修正重试。

## 函数名规范（去哈希化）

顶层 `tools` 注册的函数名与真实工具名一致（例如 `bash` 就是 `bash`），不再追加 SHA-1 哈希后缀。模型看到的名字短、可读、可直接回显。

- 对符合函数名规范（字母/数字/下划线/连字符，长度 ≤64）的工具名直接使用原名。
- 仅对含非法字符的工具名（如 MCP 的 `server.tool`）做归一化并追加短哈希兜底，保证网关侧合法且不与其他工具冲突。

Host 侧同时保留对旧式哈希函数名的宽容反查：模型若回显被截断的哈希名（如 `tool_search_e960b0242f`），Host 按 digest 段（SHA-1 前 10 位）反查真实工具并正常分发；无法识别时，错误信息会提示疑似正确名称，帮助模型下一轮纠正。

## Provider 兼容

- OpenAI Chat Completions / Responses、Anthropic、Gemini 等协议均支持顶层 `tools`，无消息内 `tools` 的兼容问题。
- 工具声明使用统一格式（`type=function` + `function.name/description/parameters`），由各 Provider Runtime 适配层转换。

## Host 侧边界

分发顺序：读取 `tool_calls` → 按名称解析（含哈希名宽容反查）→ 完整 Schema 校验 → 审批 → 执行 → 按 `call_id` 回传。

校验失败返回结构化错误：

- `unknown_tool`：目录中不存在或当前 Agent 不可见。
- `invalid_arguments`：缺少必填字段、类型不匹配、枚举值错误或包含额外字段。
- `approval_denied`：用户或审批策略拒绝执行。
- `execution_failed`：真实工具执行失败。

审批发生在解析真实工具之后，因此确认页显示真实工具名和经过脱敏的真实参数。

## `invoke_tool` 兼容说明

`invoke_tool` 已从 Provider 工具面移除。Host 分发器仍保留其解析路径，供旧测试和直接构造的内部调用使用；生产模型应直接原生调用真实工具名。

## 兼容范围

- 内置文件、命令、后台任务、记忆、工作日志、Skill 检索、Windows 桌面和 SubAgent 工具保留在 Host 目录，顶层全部注册。
- MCP Tool、Resource 和 Prompt 继续由 MCP Manager 发现并写入 Host 目录，同样顶层注册。
- AgentLoop 的批次审批、所有工具并发执行、按每个工具真实完成时刻独立计时、模型上下文有界输出摘要（头尾预览）、完整 `full_output` UI 展示、视觉图片回填、视觉模型故障转移和 Session 事件保持不变；模型观察仍按原始调用顺序回填。
- `HostToolCatalog` 的工具搜索、声明构建与 `invoke_tool` 解析保留为内部能力，不再暴露给 Provider。

命令工具的主命令允许裁剪测试/构建输出（如 `tail`、`head`、`grep`、`rg` 或 PowerShell 输出筛选），便于快速定位失败原因。Bash 启动时默认启用 `pipefail`，裁剪不得掩盖管道上游失败的真实退出码；需要完整输出时，Host 会保留首尾并给出完整日志路径，也可通过独立的 `diagnostic_command` 摘取诊断。

## Shell 检索与 Git

`bash` 和 `powershell` 负责目录、文件名和内容检索及 Git 操作。优先用 `rg --files -g '*.rs'` 和 `rg -n worklog rust/crates`。Windows 安装包携带固定版本的 ripgrep，打包与验收步骤见 [内置 ripgrep](../rg/README.md)。

`review` 模式只对五类审批对象送审：网络访问（shell 命令中的 `curl`、`wget`、`Invoke-WebRequest`、`git push/pull/clone/fetch` 等联网操作；`web_search` 与 `fetcher` 专用工具不在其中）、MCP 工具调用、写文件、删除文件、请求扩大权限；`git add`、`git commit`、`git status` 等本地操作与只读查询不再触发审查。人工确认模式逐条确认 shell 调用。只读子代理拒绝 Git 变更。

## 读取工作区文件

`read` 工具已移除，文件读取统一由 `bash` / `powershell` 承担：Bash 用 `cat`、`sed -n`、`rg` 等，PowerShell 用 `Get-Content`、`Select-String` 等。宿主对旧会话里回放的 `read` 调用会返回一次纠正提示，不再注册别名。

## 记忆

五个记忆工具已合并为单个 `memory`，按 `action` 分发：`search`（查摘要）、`read`（按 id 读全文）、`expand_related`（沿关联目录扩展）、`write`（写入或更正）、`delete`（删除）。`action` 必填，通用字段有 `scope`（`project` / `session` / `user`）、`query`、`candidate_directories`、`max_results`、`memory_ids`、`max_depth`、`memories` 等；跨动作字段由分发层按动作校验。`memory write` 在 `review` 模式下属于写文件类调用，`delete` 属于删除文件类，需要送审。

## 子代理

六个子代理工具已合并为单个 `subagent`，按 `action` 分发：`run`（派发一个或多个任务）、`wait`（等待任务或批次完成）、`list`（列任务/批次/工作树）、`cancel`（取消任务或批次）、`apply_worktree`（应用隔离子任务分支）、`discard_worktree`（丢弃隔离工作树）。`action` 必填；`run` 用 `tasks`（最多 8 项）、`background`；查询用 `task_id` / `batch_id`；`wait` 可带 `timeout_seconds`（默认 300，范围 1–1800）；工作树动作用 `branch`、`strategy`、`cleanup`、`force`、`remove_branch`。仅 `list` / `cancel` / `wait` 算只读动作，`apply_worktree` 在 `review` 模式下送审。拆分时期的 `subagent_*` 旧名不再注册，宿主会返回指向对应 `action` 的纠正提示。

## 工作日志

`worklog` 按 `action` 分发。先用 `search` 和 `query` 查摘要，再用 `read` 和 `path` 读全文。`list` 支持筛选，`write` 和 `append` 需要 `path` 与 `content`。`delete` 需要 `path`，在 `review` 模式下送审。搜索最多 50 条，列表最多 200 条，动作无关字段会被拒绝。无人值守白名单可分别填写 `worklog.search` 和 `worklog.read`，整项 `worklog` 会开放全部动作。

## 配置工具

`config_edit` 读写 `~/.OmniCrawl` 下的四份配置（设置面板改的是同一批文件），参数是：

- `action`：`read` 或 `set`（必填）。
- `file`：可选，`config` / `models` / `subagents` / `decision_models`（即 `config.toml`、`models.toml`、`subagents.toml`、`decision_models.toml`）。省略时 `read` 逐份读出全部配置，`set` 写主配置 `config.toml`。
- `path`：`set` 时的点分配置路径（`llm.defaults.reasoning_effort`）；中间层缺失自动补齐，路径穿过标量则报错且不写入。
- `value`：`set` 时的目标值（bool/int/float/string/array/object；`null` 被拒绝）。

`read` 返回配置文本，**凭据值打码为 `<已隐藏>`**（键名与结构保留）。`set` 复用 `omnicrawl-config` 的原子写盘，与设置面板写出的 TOML 形状一致；写入只落在 `file` 指定的那一份，其余三份保持原样。

该工具默认与其他工具一样受工具调用审查：声明里 `requires_confirmation` 为真，`manual` 模式人工确认；`review` 模式下 `action=set` 属于写文件类调用，会送审，`action=read` 放行。它同时被排除在工具结果淘汰（`context.prune`）范围外——写配置是已落盘的副作用，记录必须留在上下文里。

- `rust/crates/omnicrawl-host/src/tools/config_tool.rs`：路径导航、取值折算与凭据打码（判定面）。
- `rust/crates/omnicrawl-host/src/tools/registry.rs`：执行分发与 `RegistryOptions.config_env`。

- `rust/crates/omnicrawl-host/src/tools/mod.rs`：Host 目录、可见性过滤、声明构建、`build_provider_tools` 和参数校验。
- `rust/crates/omnicrawl-controllers/src/turn/turn_loop.rs`：`LocalToolAgent` 组合门面（`AgentConfig` + `__init__` + 16 个领域 Mixin 继承），对外 API 不变。
- `rust/crates/omnicrawl-controllers/src/building.rs`：工具表构建、`_build_tools` / `_load_system_prompt_template`，Provider 顶层工具面。
- `rust/crates/omnicrawl-controllers/src/approval.rs`：工具审批与自动审查（`_approve_tool_for_batch` 等）。
- `rust/crates/omnicrawl-controllers/src/turn/turn_loop.rs`：`run_stream()` 主循环、工具批执行与统一分发（`_execute_tool_batch`）。
- `rust/crates/omnicrawl-controllers/src/output.rs`：工具输出预算、落盘与结果格式化。
- `rust/crates/omnicrawl-controllers/src/turn/prompt_context.rs`：只注入工具能力说明的上下文消息。
- `rust/crates/omnicrawl-controllers/src/vision_proxy.rs`：独立视觉 Runtime、图片请求构造、文本分析和故障转移。
- `rust/crates/omnicrawl-config/src/features/`：视觉代理开关与模型引用配置。
- `rust/crates/omnicrawl-controllers/src/turn/turn_loop.rs`：模型回合与工具观察循环。
