# Codex Hooks 与 OmniCrawl Hooks 对比调研

> 调研日期：2026-12-23
> 对比对象：
> - **Codex CLI 现行 Hooks**：OpenAI 官方文档 <https://developers.openai.com/codex/hooks>（当日抓取）
> - **OmniCrawl Hook 体系**：仓库历史设计 `docs/HOOK_PLUGIN_DESIGN.md` v1.3（2026-07-13）与已删除的 Rust 实现（当前 HEAD `f78eea73`）

## 一、先说结论

1. **OmniCrawl 当前版本已经没有 Hook 了。** 2026-10-30 的提交 `98e24790`（`refactor: 移除插件子系统，只保留 Skill`）整体删除了 NPM 插件子系统：`omnicrawl-host/src/plugins.rs` 的 `PluginHost`、`turn.rs` 的全部 Hook 节点（`turn.*`、`tool.*`、`session.*`、`model.request.before` 等）、`model.hook` 协议通道、`/plugins` 斜杠命令、`omnicrawl plugin` 十个子命令、`omnicrawl-extensions` 的插件模块全部移除。当前 `rust/crates/*/src` 中已无任何 `plugin` 引用，`omnicrawl-extensions` 只剩 Skill（`skill` / `bm25` / `path`）。
2. **所以下文对比的“OmniCrawl Hook”是它被删除前的体系**：2026-07-13 随 `4806dc64` 设计和落地于 Python Host，2026-09-24 由 `e2487510` 完成 Rust 侧全覆盖，2026-10-30 移除。
3. **两者不是同一量级的东西**：
   - Codex Hooks 是**轻量的脚本钩子机制**——在配置文件里登记若干命令行脚本，生命周期事件发生时由 Codex 拉起进程、通过 stdin/stdout 的 JSON 交换控制信号。
   - OmniCrawl Hooks 是**Host 生命周期扩展点 + NPM 插件平台**——插件是 npm 包，有 manifest 权限声明、独立常驻 Node Worker、JSON-RPC、受限 JSON Patch、每 Hook 失败策略、熔断、内容寻址 store、版本回滚和 `omnicrawl plugin` 管理 CLI。

## 二、Codex Hooks 速览（现行）

### 2.1 基本形态

- **默认开启**，`config.toml` 里 `[features] hooks = false` 可关闭（`codex_hooks` 是已弃用别名）；管理员可在 `requirements.toml` 中强制关闭。
- **配置位置**：随激活的配置层放置，两种形式二选一：
  - `hooks.json`
  - `config.toml` 内联 `[hooks]` 表
  - 常见四处：`~/.codex/hooks.json`、`~/.codex/config.toml`、`<repo>/.codex/hooks.json`、`<repo>/.codex/config.toml`
  - 另可来自启用插件的 `hooks/hooks.json`（或 `.codex-plugin/plugin.json` 的 `hooks` 字段），以及 `requirements.toml` 的企业托管 hooks。
- **合并规则**：多个来源的匹配 Hook 全部执行，高优先级配置层不会替换低优先级层；同一层同时出现 `hooks.json` 和内联 `[hooks]` 会合并并告警。
- **项目级 Hook** 只在项目 `.codex/` 层被信任时才加载；用户级 Hook 独立于项目信任。

### 2.2 配置结构

三层结构：**事件 → matcher 组 → 一个或多个 handler**。

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "python3 ...", "timeout": 30, "statusMessage": "..." }
        ]
      }
    ]
  }
}
```

- `matcher` 是正则，按事件过滤：`PreToolUse`/`PermissionRequest`/`PostToolUse` 过滤工具名（`Bash`、`apply_patch`、MCP 工具名，`apply_patch` 还可用 `Edit`/`Write` 别名）；`SessionStart` 过滤启动来源（`startup|resume|clear|compact`）；`SubagentStart`/`SubagentStop` 过滤 `agent_type`；`PreCompact`/`PostCompact` 过滤 `manual|auto`；`UserPromptSubmit`/`Stop` 不支持 matcher。
- handler 目前**只有 `type: "command"` 会真正执行**；`prompt`、`agent` 类型只解析不运行；`async: true` 被跳过。
- `timeout` 单位为秒，缺省 **600 秒**；可选 `commandWindows`/`command_windows` 覆盖 Windows 命令；`statusMessage` 可选。命令的工作目录是会话 `cwd`。

### 2.3 事件清单（10 个）

`SessionStart`、`SubagentStart`、`PreToolUse`、`PermissionRequest`、`PostToolUse`、`PreCompact`、`PostCompact`、`UserPromptSubmit`、`SubagentStop`、`Stop`。

### 2.4 输入输出与可控语义

- **输入**：stdin 传入一个 JSON 对象，公共字段 `session_id`、`transcript_path`、`cwd`、`hook_event_name`、`model`、`permission_mode`；回合级事件另带 `turn_id`；工具类事件带 `tool_name`、`tool_use_id`、`tool_input`、`tool_response`；`UserPromptSubmit` 带 `prompt`；压缩类带 `trigger`；子代理类带 `agent_id`、`agent_type`、`agent_transcript_path`；`Stop`/`SubagentStop` 带 `stop_hook_active`、`last_assistant_message`。
- **输出**：退出码 `0` 且无输出 = 成功继续；退出码 `2` + stderr 文本 = 阻断/反馈（各事件语义不同）。也可以向 stdout 输出 JSON：
  - 公共字段：`continue`、`stopReason`、`systemMessage`、`suppressOutput`（解析但未实现）。
  - `hookSpecificOutput.additionalContext`：注入额外 developer 上下文（`SessionStart`/`SubagentStart`/`PreToolUse`/`PostToolUse`/`UserPromptSubmit`）。
  - `PreToolUse`：`permissionDecision: "allow" | "deny"`（`"ask"` 未支持）+ `permissionDecisionReason`；`allow` 时可带 `updatedInput` 改写受支持工具的参数（Bash/apply_patch 的 `command` 字段，MCP 工具为完整参数对象）。
  - `PermissionRequest`：返回 `decision.behavior: "allow" | "deny"`（多个匹配 Hook 中任一 `deny` 胜出；有 `allow` 则跳过审批提示；都不决定则走正常审批）。
  - 旧式 `{ "decision": "block", "reason": "..." }` 仍被接受。
  - `PostToolUse`：`decision: "block"` 不回滚已执行的工具，而是用反馈替换工具结果并继续；`continue: false` 可停止处理原结果。
  - `UserPromptSubmit`：`decision: "block"` 阻止本次提示词。
  - `Stop` / `SubagentStop`：`decision: "block"` 表示“继续跑”，`reason` 会作为新的用户提示词开启续跑；任一匹配 Hook 返回 `continue: false` 优先。
  - `PreCompact` / `PostCompact`：`continue: false` 可让压缩停止/压缩后停止。
- **运行特性**：同一事件的多个匹配 command hook **并发启动**，一个 Hook 无法阻止另一个开始；所有来源的匹配 Hook 都会运行。
- **信任模型**：非托管 command hook 必须**审查并信任**后才能运行，信任记录绑定 Hook 当前定义的 hash，新增或改动会被标为待审查并跳过；CLI 用 `/hooks` 查看、信任或禁用；一次性自动化可用 `--dangerously-bypass-hook-trust`。`requirements.toml` 里的 managed hooks 由策略直接信任，用户不可禁用；`allow_managed_hooks_only = true` 可只允许托管 Hook。
- **已知限制**：`PreToolUse` 只拦截简单 Bash、`apply_patch` 和 MCP 工具，`unified_exec` 的 shell 拦截不完整，也不拦截 `WebSearch` 等非 shell 非 MCP 工具；transcript 文件格式不是稳定接口。

## 三、OmniCrawl Hook 速览（历史，已删除）

### 3.1 基本形态

- **两层能力**：
  1. **Hook 生命周期层**：Host 在稳定的语义节点发布 Hook（如 `turn.start`）。
  2. **NPM 插件层**：插件通过受版本约束的协议注册 Handler，由 `omnicrawl plugin` CLI 完成安装、启用、更新、禁用、回滚、卸载。
- **默认关闭**：`plugins.enabled` 默认 `false`，需要显式启用。
- **插件包**：标准 npm 包 + `package.json` 的 `omnicrawl` 字段（manifest）：`apiVersion: "1"`、`engines.omnicrawl`/`engines.node`（Node ≥ 20）、`entry`（规范化后必须在包根目录内）、`timeoutMs`、`permissions`（如 `hook:tool.execute.after`、`hook:custom-emit`、`workspace:metadata`、`content:tool` 等）、`hooks[]`（`id`/`hook`/`mode`/`priority`/`replaces`）、`customEvents[]`（静态声明的事件名、版本、可见性、JSON Schema）。
- **SDK**：`definePlugin({ activate(context) { context.hooks.on({ hook, ... }) } })`；`context` 只暴露窄接口（`hooks.on`、`hooks.emitCustom`、`logger`、只读身份/运行期信息），不暴露 Python 对象、文件句柄或 Host 内部服务。

### 3.2 事件与模式

- **29 个 Core Hook**，命名 `<domain>.<action>.<phase>`：

| 域 | Hook |
| --- | --- |
| app | `app.start.before/after`、`app.stop.before/after` |
| workspace | `workspace.switch.before/after/error` |
| session | `session.start.after`、`session.resume.before/after/error`、`session.close.before/after` |
| turn | `turn.start`、`turn.end`、`turn.error`、`turn.cancelled` |
| context | `context.build.before/after`、`context.compaction.after_turn` |
| model | `model.request.before`、`model.response.after`、`model.request.error` |
| tool | `tool.call.before`、`tool.approval.before/after`、`tool.execute.before/after/error` |

- **自定义事件**：插件可在自己的 `plugin.<规范化包名>.<event>` 命名空间静态声明事件并经事件总线发布/订阅；默认最大递归深度 4，防止事件环。
- **四种 Handler 模式**（每个 Hook 在 `hooks.generated.json` 中限定允许的模式与补丁白名单）：

| 模式 | 能力 | 执行方式 | 默认失败策略 |
| --- | --- | --- | --- |
| `observe` | 只读观察，可返回注解 | 不同插件可并行；同插件串行 | fail-open |
| `transform` | 返回 RFC 6902 JSON Patch，只能改白名单路径 | 按确定顺序串行 | fail-open，忽略非法 Patch |
| `guard` | 返回 `continue` 或 `deny`，**只能拒绝、不能批准** | 按确定顺序串行 | 由 Hook 策略决定（高风险 fail-closed） |
| `notify` | 接收终态通知 | 异步尽力而为，不阻塞主路径 | fail-open |

- **可改写的白名单字段示例**：`turn.start` 的 `/payload/userText`、`/payload/tags`；`context.build.before` 的 `/payload/additionalContext`；`model.request.before` 的 `/payload/messages/*/content` 及采样参数；`tool.call.before` 的 `/payload/arguments`；`tool.execute.after` 的 `/payload/displayText`、`/payload/annotations`。transform 成功后的值是权威值（例如 `turn.start` 改写后的 `userText` 必须同时用于模型输入、UI 和会话落盘），被改参数要重新过 schema、审批、路径与删除意图检查。

### 3.3 执行模型

- **一插件一常驻 Node Worker 进程**：`node node_runner.mjs --plugin-root <path>`；stdin/stdout 走 NDJSON 承载 JSON-RPC 2.0（`initialize`/`initialized`/`hook.invoke`/`hook.cancel`/`custom.emit`/`ping`/`shutdown`），插件日志走 stderr。
- **顺序**：模式阶段 guard → transform → observe/notify；`priority` 从大到小；scope `project` 高于 `user`；npm 包名按 Unicode 码点升序；handler ID 升序。**每个 turn 冻结不可变执行计划**，启停变更下一轮生效。
- **超时与故障**：`observe`/`notify` 默认 500 ms，`transform`/`guard` 默认 2000 ms，全局默认 1000 ms，`max_timeout_ms` 默认 5000 ms（可配到 60 s）；单条协议消息默认 ≤ 1 MiB；连续失败 3 次（`failure_threshold`）进入当前 Agent 生命周期的熔断；超时先发 `hook.cancel`，宽限期后终止 Worker。
- **每 Hook 的 `HookPolicy`**：`on_deny`、`on_timeout`、`on_protocol_error`、`on_handler_error` 取 `reject-operation` / `skip-handler` / `ignore`，另有 `disable_plugin_on_error`。高风险 guard（`turn.start`、`model.request.before`、`tool.call.before`、`tool.approval.before`、`tool.execute.before`、`workspace.switch.before`、`session.resume.before`）fail-closed；终态 notify 忽略失败。
- **替换/屏蔽**：`replaces` 只能替换普通插件 Handler（不能替换 `core/*`），有冲突/环检测；registry 的 `disabledHandlers` tombstone 可精确屏蔽某个 Handler；卸载插件取消其全部注册。
- **sealed 逻辑**：审批决策、工作区路径边界、敏感信息脱敏、工具 schema 校验、会话持久化、Hook manifest/权限/Patch 白名单/协议校验都不可被插件删除或 Patch。

### 3.4 管理、安全与边界

- **CLI**：`omnicrawl plugin install <spec> [--project|--user] [--enable]`、`update`、`rollback`、`uninstall`、`enable`/`disable`、`list`、`info`、`doctor`、`system enable|disable`。安装固定 `npm install --ignore-scripts --omit=dev`，锁定精确版本 + integrity + 完整 production lockfile 哈希，内容寻址 store（`~/.omnicrawl/plugins/store/`），`active`/`candidate`/`previous` 三指针原子切换，冒烟握手成功后才切换；失败保持旧 active，支持 `rollback`。
- **安全定位**：manifest 权限声明与运行期注册取交集；事件副本先由 Host 裁剪并脱敏；Worker 启动使用环境变量白名单移除 API Key/Token/Cookie 等；**但文档明确写着“不是安全沙箱”**——Node Worker 是故障边界，不阻止恶意插件使用 `fs`/`net`。权限只在安装/升级审批时把关。
- **代码落点（删除前）**：`omnicrawl-host/src/plugins.rs`（`PluginHost`，包括 `turn_start`/`turn_end`/`tool_call_before`/`tool_approval_*`/`tool_execute_*`/`context_build_*`/`model_*`/`compaction_after_turn` 等编排方法）、`omnicrawl-extensions`（`PluginRuntime`、`HookDispatcher`、Worker 协议、安装器、注册表）、`omnicrawl-controllers/src/plugins.rs`（判定层）、协议里的 `model.hook` 通道、TUI `/plugins`、API 的 `service/plugins.rs`。

## 四、核心差异对比

| 维度 | Codex Hooks（现行） | OmniCrawl Hooks（历史，已移除） |
| --- | --- | --- |
| 现状 | 生效中，默认开启 | 2026-10-30 `98e24790` 起全部删除；当前 HEAD 无 Hook 代码 |
| 定位 | 确定性的生命周期脚本钩子；单文件配置即可用 | Host 生命周期扩展点 + NPM 插件平台（安装/注册/权限/回滚齐全） |
| 扩展载体 | `hooks.json` / `config.toml` 内联 `[hooks]`；可来自插件包与 `requirements.toml` | npm 包 + `package.json.omnicrawl` manifest；插件 SDK `definePlugin` |
| 执行体 | 每次触发拉起命令行进程（任意语言）；`type: "command"` 唯一可运行类型 | 每插件一个常驻 Node Worker 子进程，NDJSON + JSON-RPC 2.0 |
| 事件数量 | 10 个：会话、子代理、工具前/后、审批请求、压缩前/后、提示词提交、Stop | 29 个 Core Hook，覆盖 app/workspace/session/turn/context/model/tool 全生命周期相位 |
| 自定义事件 | 无 | `plugin.<包>.<event>` 命名空间，静态声明 schema/版本/可见性 |
| Handler 模式 | 无模式概念，统一为 command + 退出码/stdout JSON | observe / transform / guard / notify 四种，每 Hook 限定允许模式 |
| 修改能力 | `PreToolUse` 可 `updatedInput` 改写受支持工具参数；`additionalContext` 注入上下文 | `transform` 返回 RFC 6902 JSON Patch，只能改每 Hook 白名单路径；guard 只能 deny |
| 匹配器 | 正则 `matcher`（工具名、agent 类型、触发来源等）；UserPromptSubmit/Stop 不支持 | 不按正则匹配；插件在 manifest 声明 hook + mode + priority；可 `replaces`/tombstone |
| 执行顺序与并发 | 多来源匹配 Hook 全部运行，同一事件并发启动，无优先级/顺序保证，不能互相阻塞 | 确定性排序（模式阶段→priority→scope→包名→handler ID）；guard/transform 串行，observe 跨插件并行；每 turn 冻结计划 |
| 失败处理 | 退出码 0/2 + 超时（默认 600 s）；无每 Hook 策略、无熔断 | 每 Hook `HookPolicy`（deny/timeout/protocol/handler 四类），高风险 fail-closed，其余 fail-open；连续 3 次失败熔断 |
| 超时 | 默认 600 秒/次（可配 `timeout`） | observe/notify 500 ms、transform/guard 2000 ms、上限默认 5000 ms |
| 信任与权限 | 按 Hook 定义 hash 审查信任（`/hooks`、`--dangerously-bypass-hook-trust`）；项目 `.codex` 需可信；managed hooks 由 `requirements.toml` 强制 | manifest 权限声明 + 安装/升级审批 + integrity lock；运行期无 hash 审查；载荷裁剪脱敏 + Worker 环境白名单 |
| 安装/分发/回滚 | 无安装器：脚本文件 + 配置即用；插件可捆绑 hooks | 完整 npm 安装流水线：精确版本、`--ignore-scripts`、内容寻址 store、active/candidate/previous、冒烟握手、`rollback` |
| 安全边界声明 | 非托管 Hook 由用户审查后运行；命令以用户权限执行 | 明确声明“插件隔离用于故障边界，不构成恶意代码沙箱” |
| 默认开关 | 默认开启 | `plugins.enabled` 默认 `false` |
| 宿主语言/进程 | Codex CLI（Rust）；Hook 为外部进程 | Host 原为 Python，后 Rust 移植；Hook 为外部 Node Worker |

## 五、关键差异怎么理解

1. **复杂度差一个大档位**：Codex 的 Hook 是“把命令挂到事件上”，不需要打包、不需要 Node 运行时、没有 worker 常驻进程；代价是没有模式区分、没有顺序保证、没有补丁白名单，能力受 stdout/exit code 协议约束。OmniCrawl 的方案试图把 Hook 做成可治理的扩展平台（权限、排序、补丁白名单、超时、熔断、回滚），代价是 Node 20 依赖、常驻进程、安装/注册表/完整性等一整套运维复杂度。
2. **控制语义不同**：Codex 提供的是**决策与反馈类原语**（deny/allow、续跑、替换结果、追加 context、改写工具输入），按事件单独定义；OmniCrawl 提供的是**统一事件信封 + 四模式**，强调“guard 只能拒绝不能批准”“transform 只能碰白名单路径”“安全逻辑 sealed”。Codex 没有 `model.request.before`、`context.build.before`、`workspace.switch.before` 这类深度改写点，也不支持插件自定义事件。
3. **并发与确定性取舍相反**：Codex 明确说明同一事件多个匹配 hook 并发启动、一个 hook 不能阻止另一个运行、多层配置全部生效且不替换——简单直接但结果依赖各 hook 自身；OmniCrawl 则花大力气做确定性顺序、每轮不可变快照、`replaces`/tombstone 和冲突/环检测。
4. **信任模型不同**：Codex 是**按定义 hash 的运行时人工审查**（`/hooks`），并区分用户/项目/托管来源；OmniCrawl 是**安装期权限审批 + integrity lock**，没有运行期 hash 审查，但多了权限清单与环境隔离（同时承认不是沙箱）。
5. **现状差距**：OmniCrawl 移除 Hook 后只剩 Skill 一种扩展机制（Skill 是“模型按任务读取的指令”，不参与 Host 控制流）；仓库里还有若干失效残留需要在重新引入前清理：
   - `rust/assets/docs/session_design.md` §9 仍写“先分发 `context.compaction.after_turn` Hook（notify…）”；
   - `rust/docs/protocol-v1.md` 第 292 行仍写“宿主据此分发 `context.compaction.after_turn`”；
   - `tests/fixtures/npm_plugins/sample-observe/` 仍保留 npm 插件夹具（`package.json` 声明 `hook:turn.end`、`index.mjs` 用 `context.hooks.on`）；
   - `rust/code-health-audit.md` 多处提到旧 `HookDispatcher`、`plugins.rs`、`manager.rs`；
   - `rust/crates/omnicrawl-extensions/README.md` 与 `src/lib.rs` 的注释也说明了移除事实。

## 六、依据

- Codex：<https://developers.openai.com/codex/hooks>（事件表、配置结构、信任审查、输出协议、限制）。
- OmniCrawl 历史设计：`docs/HOOK_PLUGIN_DESIGN.md` v1.3（`git show f8b4ada0^:docs/HOOK_PLUGIN_DESIGN.md`）。
- OmniCrawl 移除提交：`98e24790`（2026-10-30，“移除插件子系统，只保留 Skill”）；引入提交：`4806dc64`（2026-07-13）；Rust 全覆盖提交：`e2487510`（2026-09-24）。
- 旧实现代码：`git show 98e24790^:rust/crates/omnicrawl-host/src/plugins.rs`、`98e24790^:packages/plugin-sdk/src/hooks.generated.json`、`98e24790^:rust/crates/omnicrawl-extensions/src/models/hooks.rs`。
- 当前仓库状态：HEAD `f78eea73`，`git grep -i plugin -- 'rust/crates/*/src'` 无结果。