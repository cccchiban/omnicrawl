# OmniCrawl 文档索引

[项目总览](../README.md) · [终端使用](../rust/crates/omnicrawl-tui/README.md) · [桌面端](../desktop/README.md) · [API 接入](../rust/assets/docs/API.md)

点击文档名可查看仓库中的源文件。22 篇专题中有 18 篇随程序内置，表中的 `omnicrawl://docs/` 地址可交给 `read` 工具读取。文件名区分大小写，完整清单见 [内置文档注册表](../rust/crates/omnicrawl-mcp/src/bundled.rs)。

## 项目与工程指南

| 文档 | 内容 |
| --- | --- |
| [项目总览](../README.md) | 快速开始、配置、常用命令、开发构建与许可 |
| [Rust 工程指南](../rust/README.md) | Rust 分层、crate 说明、构建验证、对照工作流与内核进程 |
| [npm 启动器指南](../packages/cli/README.md) | npm 平台分包、命令路由、自动更新、本地开发与发布 |
| [桌面端指南](../desktop/README.md) | Windows 桌面客户端架构、运行方式、自检与图片预览 |
| [桌面端与 TUI 功能对照](../desktop/PARITY.md) | 两套界面的能力范围与实现位置 |
| [原生搜索扩展](../native/README.md) | Go 搜索扩展的组成、构建与行为对齐说明 |

## 专题文档

部分设计文档保留了早期 Python 实现的说明。当前版本的安装和启动命令见[项目总览](../README.md)，连接器配置可对照 [Rust 连接器说明](../rust/crates/omnicrawl-connectors/README.md)。

### 接口、协议与能力

| 仓库文件 | 内容 | 内置 URI |
| --- | --- | --- |
| [API.md](../rust/assets/docs/API.md) | 本地 HTTP/SSE API、鉴权、事件与接入方式 | `omnicrawl://docs/API.md` |
| [decision_api.md](../rust/assets/docs/decision_api.md) | 结构化决策模型的本地 REST 服务 | `omnicrawl://docs/decision_api.md` |
| [fetch_api.md](../rust/assets/docs/fetch_api.md) | 抓取引擎的本地 REST 通道 | `omnicrawl://docs/fetch_api.md` |
| [trigger_api.md](../rust/assets/docs/trigger_api.md) | 外部事件拉起独立 loop 的触发接口 | `omnicrawl://docs/trigger_api.md` |
| [TOOL_CALLING.md](../rust/assets/docs/TOOL_CALLING.md) | 工具调用协议与调用规则 | `omnicrawl://docs/TOOL_CALLING.md` |
| [MCP_USAGE.md](../rust/assets/docs/MCP_USAGE.md) | MCP 配置、接入与使用规范 | `omnicrawl://docs/MCP_USAGE.md` |
| [SKILL_INSTALLATION.md](../rust/assets/docs/SKILL_INSTALLATION.md) | AI Skill 的目录、安装、发现与调用规范 | `omnicrawl://docs/SKILL_INSTALLATION.md` |
| [TTS.md](../rust/assets/docs/TTS.md) | TTS 语音合成能力与配置 | `omnicrawl://docs/TTS.md` |

### 渠道与外部接入

| 仓库文件 | 内容 | 内置 URI |
| --- | --- | --- |
| [FSAPP.md](../rust/assets/docs/FSAPP.md) | 飞书机器人连接器配置指南 | `omnicrawl://docs/FSAPP.md` |
| [TELEGRAM.md](../rust/assets/docs/TELEGRAM.md) | Telegram Bot 远程接入说明 | `omnicrawl://docs/TELEGRAM.md` |
| [QQBOT.md](../rust/assets/docs/QQBOT.md) | QQ 机器人远程接入说明 | `omnicrawl://docs/QQBOT.md` |
| [MQTT.md](../rust/assets/docs/MQTT.md) | MQTT 遥测事件、规则与动作回路 | 仅仓库文件 |

### Agent 机制与界面设计

| 仓库文件 | 内容 | 内置 URI |
| --- | --- | --- |
| [advisor_design.md](../rust/assets/docs/advisor_design.md) | Agent 顾问策略（Advisor）设计 | `omnicrawl://docs/advisor_design.md` |
| [agent_gateway_desensitization_design.md](../rust/assets/docs/agent_gateway_desensitization_design.md) | Agent 网关可逆占位符消息脱敏设计 | `omnicrawl://docs/agent_gateway_desensitization_design.md` |
| [background_activity.md](../rust/assets/docs/background_activity.md) | 托盘常驻、开机自启与后台记忆整理 | `omnicrawl://docs/background_activity.md` |
| [memory_system_design.md](../rust/assets/docs/memory_system_design.md) | Agent 分级记忆系统设计 | `omnicrawl://docs/memory_system_design.md` |
| [session_design.md](../rust/assets/docs/session_design.md) | Agent 会话模型、存储与生命周期设计 | `omnicrawl://docs/session_design.md` |
| [tool_output_compression_design.md](../rust/assets/docs/tool_output_compression_design.md) | 工具输出压缩设计 | `omnicrawl://docs/tool_output_compression_design.md` |
| [TERMINAL_UI.md](../rust/assets/docs/TERMINAL_UI.md) | 终端 UI 的布局、交互与渲染约定 | `omnicrawl://docs/TERMINAL_UI.md` |
| [windows_background_desktop_design.md](../rust/assets/docs/windows_background_desktop_design.md) | Windows 桌面“后台操作”设计方案 | 仅仓库文件 |

### 沙盒设计

| 仓库文件 | 内容 | 内置 URI |
| --- | --- | --- |
| [sandbox_linux_design.md](../rust/assets/docs/sandbox_linux_design.md) | Linux 进程级轻量沙箱设计 | 仅仓库文件 |
| [sandbox_windows_design.md](../rust/assets/docs/sandbox_windows_design.md) | Windows 沙盒模式设计 | 仅仓库文件 |

## Rust 技术文档（`rust/docs`）

| 文档 | 内容 | 内置状态 |
| --- | --- | --- |
| [protocol-v1.md](../rust/docs/protocol-v1.md) | 宿主桥接协议 v1：传输、握手、帧、错误码与版本兼容 | 仅仓库文件 |
| [python-free-build.md](../rust/docs/python-free-build.md) | 纯 Rust 构建环境、各平台前置项与交叉编译 | 仅仓库文件 |
| [fetch-context-options.md](../rust/docs/fetch-context-options.md) | 抓取引擎与上下文档位的核实记录 | 仅仓库文件 |
| [model-family-switch-detection.md](../rust/docs/model-family-switch-detection.md) | 闭源模型的多分词器统计指纹、对话内偏移提示与同家族降级检测 | 仅仓库文件 |

## Rust crate 与模块文档

以下为 `rust/crates` 中现有的 README、进度记录和模块说明：

| 文档 | 内容 |
| --- | --- |
| [omnicrawl-api](../rust/crates/omnicrawl-api/README.md) | 本地 HTTP/SSE 服务端、配置校验、路由与响应信封 |
| [omnicrawl-cli](../rust/crates/omnicrawl-cli/README.md) | 内核进程、协议 v1、回合事件与模型运行时接线 |
| [omnicrawl-commands](../rust/crates/omnicrawl-commands/README.md) | 斜杠命令注册、解析、分发与内置命令 |
| [omnicrawl-config](../rust/crates/omnicrawl-config/README.md) | TOML 配置、路径解析、模型与功能开关 |
| [omnicrawl-connectors](../rust/crates/omnicrawl-connectors/README.md) | 消息平台连接器与配置说明 |
| [omnicrawl-controllers](../rust/crates/omnicrawl-controllers/README.md) | 审批、预算、工具参数、压缩与回合控制判定 |
| [omnicrawl-core](../rust/crates/omnicrawl-core/README.md) | Provider 无关的 Agent 回合循环 |
| [omnicrawl-dream](../rust/crates/omnicrawl-dream/README.md) | 后台记忆去重、收敛与整理 |
| [omnicrawl-entry](../rust/crates/omnicrawl-entry/README.md) | `omnicrawl-host` 统一入口、启动编排与连接器拉起 |
| [omnicrawl-extensions](../rust/crates/omnicrawl-extensions/README.md) | Skill 发现、索引、匹配与渐进式披露（不含已移除的插件子系统） |
| [omnicrawl-host](../rust/crates/omnicrawl-host/README.md) | 内核客户端、工具执行、审批与无头回合运行器 |
| [omnicrawl-ipc](../rust/crates/omnicrawl-ipc/README.md) | NDJSON 帧、版本协商与宿主桥接映射 |
| [omnicrawl-llm](../rust/crates/omnicrawl-llm/README.md) | 模型请求、HTTP 传输、流解析、用量与消息脱敏 |
| [omnicrawl-mcp](../rust/crates/omnicrawl-mcp/README.md) | MCP 配置、传输、安全管理、审计与本地 Server |
| [omnicrawl-session](../rust/crates/omnicrawl-session/README.md) | 会话转录、存储、锁、投影、回退、记忆与 artifact |
| [omnicrawl-tray](../rust/crates/omnicrawl-tray/README.md) | 后台常驻托盘与开机自启动登记 |
| [omnicrawl-trigger 进度记录](../rust/crates/omnicrawl-trigger/PROGRESS.md) | 触发接口已落地步骤与实现偏差 |
| [omnicrawl-tts](../rust/crates/omnicrawl-tts/README.md) | 云端 TTS 合成通道、音频编码与播放 |
| [omnicrawl-tui](../rust/crates/omnicrawl-tui/README.md) | 全屏终端工作台架构、交互、渲染与会话处理 |
| [omnicrawl-update](../rust/crates/omnicrawl-update/README.md) | npm registry 版本检测与比较 |
| [omnicrawl-workspace](../rust/crates/omnicrawl-workspace/README.md) | 路径校验、隔离工作区、临时目录、进程控制与单例锁 |
| [omnicrawl-tls 测试夹具](../rust/crates/omnicrawl-tls/tests/fixtures/README.md) | TLS 测试用证书与私钥说明 |

完整的工作区成员列表见 [`rust/Cargo.toml`](../rust/Cargo.toml)。

## 重要开发与维护文档

| 文档 | 内容 |
| --- | --- |
| [AGENTS.md](../AGENTS.md) | 仓库协作与代码智能工具约定 |
| [代码健康度调查报告与拆分方案](../rust/code-health-audit.md) | 静态分析结论、拆分方案与执行记录 |
| [超千行文件清单与拆分优先级](../rust/code-health-split-list.md) | 生产行口径、优先文件清单与规模门禁背景 |
| [Lean 形式化审查试验](../rust/formal-review/README.md) | `omnicrawl-tls` 核心切片的 Lean 模型与差分验证 |
| [Windows 内置 ripgrep](../rust/assets/rg/README.md) | 随包 `rg.exe` 的锁定版本、校验与冒烟流程 |

`rust/assets/templates` 下的 Markdown 是运行期提示词与模式模板，不是供人阅读的项目文档，也不属于内置文档 URI 的注册范围。
