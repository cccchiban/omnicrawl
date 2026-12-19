# OmniCrawl

<p align="center">
  <img src="assets/logo.jpg" alt="OmniCrawl Logo" width="200">
</p>


[![CI](https://github.com/cccchiban/omnicrawl/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/cccchiban/omnicrawl/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/omnicrawl-cli?label=npm&color=cb3837)](https://www.npmjs.com/package/omnicrawl-cli)
[![license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[文档索引](docs/README.md) · [桌面端](desktop/README.md) · [本地 API](rust/assets/docs/API.md) · [Rust 开发](rust/README.md) · [npm 启动器](packages/cli/README.md)

OmniCrawl 是本地 AI 编程工作台，提供全屏终端界面、Windows 桌面客户端和本地 HTTP/SSE API。Agent 可以读取和编辑项目文件、检索代码、执行命令。默认由独立模型审查网络访问、MCP 工具调用、写文件、删除文件和请求扩大权限这几类操作，其余工具调用不触发审批。你也可以在本地终端切换为手动确认或自动批准。

## 快速开始

### 环境要求

- 通过 npm 安装和运行启动器需要 **Node.js 20 或更高版本**及 npm。
- Windows 桌面安装包可直接运行，无需另装 Node.js 或 Python。
- 从源码构建 Rust 工作区需要 **Rust 1.91 或更高版本**。

### npm 安装

```powershell
npm install -g omnicrawl-cli   # 安装启动器，并按 os/cpu 拉取对应平台包
omnicrawl                      # 首次运行进入配置向导，随后启动全屏 TUI
```

平台包包含内核与宿主载荷，由 npm 按 `os` / `cpu` 自动选择：

| 平台包 | 平台 |
| --- | --- |
| `@omnicrawl/cli-win32-x64` | Windows x64 |
| `@omnicrawl/cli-win32-ia32` | Windows 32 位 |
| `@omnicrawl/cli-linux-x64` | Linux x64，宿主依赖 glibc |
| `@omnicrawl/cli-linux-arm64-musl` | Linux arm64，宿主依赖 glibc |
| `@omnicrawl/cli-linux-arm-musl` | Linux armv7（musl） |

### Windows 桌面端

从 [Releases](https://github.com/cccchiban/omnicrawl/releases/latest) 下载 `OmniCrawl-<版本>-setup.exe`，双击安装即可。桌面端与 TUI 是两套独立界面，共用同一套内核、工具表与审批策略；**内核编在同一份 `omnicrawl-desktop.exe` 中**，字体与内置 ripgrep 随安装包提供，不需要另装内核或配置 `PATH`。

- 多会话标签栏（主会话 + 子代理会话各占一格）、设置页、Git 面板（目录树，可按目录暂存）、Markdown / 公式排版与图片附件预览
- 系统托盘、关窗入托盘、开机自启；生成中图标转圈，跑完或要审批时变色并冒气泡
- 不显示控制台窗口；`--probe` 可无界面自检「界面 → 后端 → 内核」这条链
- 当前只发布 Windows 10 / 11 x64 安装包；其他平台使用 TUI 或 `omnicrawl api`

## 配置

首次启动会进入命令行向导，引导填写渠道名、Provider（OpenAI / Anthropic / Gemini）、协议、Base URL、模型 ID 与 API Key。配置写入用户主目录下的 `~/.OmniCrawl/`（Windows 为 `%USERPROFILE%\.OmniCrawl\`）；API Key 以明文保存在 `config.toml` 的渠道 profile 中，`models.toml` 不允许写入凭据。旧版 `config.json` 不会被读取或自动迁移。

配置目录按用途使用 `config.toml`、`models.toml`、`decision_models.toml`、`embedding_models.toml` 与 `subagents.toml`。可参考 [`config.example.toml`](rust/assets/config-templates/config.example.toml)；进入工作台后，其余设置可在 `/settings` 或桌面端设置页调整。

**本地 API 配置**：在 `config.toml` 中设置访问令牌与监听地址：

```toml
[api]
bearer_token = "请替换为随机长令牌"
host = "127.0.0.1"
port = 8765
```

服务只允许绑定回环地址（`127.0.0.1`、`localhost`、`::1`）；`bearer_token` 为空或 `allowed_origins` 含通配符 `*` 时会拒绝启动。

**连接器**　启动 TUI 时，OmniCrawl 会为已配置的连接器启动独立子进程，退出时回收。单个连接器启动失败不会阻塞工作台。同一用户同时运行多个工作台时，每个平台只保留一个活动实例。

- 消息接入支持 [Telegram](rust/assets/docs/TELEGRAM.md)、[飞书](rust/assets/docs/FSAPP.md) 和 [QQ 机器人](rust/assets/docs/QQBOT.md)。
- [MQTT](rust/assets/docs/MQTT.md) 接收遥测事件，按规则和决策模型执行动作。

## 常用命令

### 终端工作台

```powershell
omnicrawl                      # 启动全屏 TUI
omnicrawl --version            # 查看启动器、平台包、宿主与内核版本
```

无交互式终端时，默认工作台命令会提示改用 `omnicrawl api` 并以状态码 2 退出。

常用快捷键与斜杠命令：

- `Enter` 发送，`Ctrl+J` 换行，`Esc` 取消当前回合或清空输入
- `/model <key|profile/model_id|model_id>` 切换模型；`/settings` 打开设置与渠道管理；`/approval:auto|manual|review` 切换审批模式
- `/new` 新建对话，`/sessions` 查看会话，`/resume <session_id>` 恢复会话，`/compact` 压缩上下文，`/undo` 回退上一轮
- `/skills`、`/mcp` 查看技能与 MCP 状态
- `Ctrl+L` 清屏，`Ctrl+Q` 退出

### 子命令

`omnicrawl` 统一入口会把对应子命令转给宿主或内置服务：

| 命令 | 用途 |
| --- | --- |
| `omnicrawl api` | 启动本地 HTTP/SSE 服务 |
| `omnicrawl decision <serve\|ensure\|stop\|status>` | 启动或管理结构化决策模型本地服务 |
| `omnicrawl fetch <serve\|ensure\|stop\|status>` | 启动或管理抓取接口 |
| `omnicrawl trigger <serve\|ensure\|stop\|status>` | 启动或管理外部事件触发接口 |
| `omnicrawl dream <run\|status\|trigger>` | 运行或查看后台记忆整理 |
| `omnicrawl connector <平台>` | 由宿主承载连接器运行 |
| `omnicrawl tray <run\|stop\|status>` | 管理后台托盘进程 |
| `omnicrawl kernel ...` | 直接运行协议内核，用于调试与 e2e |

### 本地 HTTP/SSE API

```powershell
omnicrawl api
```

默认监听 `127.0.0.1:8765`，Swagger UI 位于 `http://127.0.0.1:8765/docs`，OpenAPI 契约位于 `/openapi.json`。除健康检查与文档接口外，所有请求均需携带 `Authorization: Bearer <token>`。完整接入说明见 [`API.md`](rust/assets/docs/API.md)，决策、抓取与触发服务分别见 [`decision_api.md`](rust/assets/docs/decision_api.md)、[`fetch_api.md`](rust/assets/docs/fetch_api.md) 与 [`trigger_api.md`](rust/assets/docs/trigger_api.md)。

## 开发构建

先克隆仓库并进入根目录。以下构建命令都从这里执行。

```powershell
git clone https://github.com/cccchiban/omnicrawl.git
cd omnicrawl
```

### Rust 内核、宿主与 npm 产物

```powershell
cd rust
cargo build --release -p omnicrawl-cli
cargo test --workspace
cd ..
npm test -w omnicrawl-cli
```

如需打包，在仓库根目录运行以下命令。`prepare.mjs` 从 `rust/target/` 查找内核，并重新生成 `dist/npm/`。使用自定义 Cargo 输出目录时，先按 [npm 启动器指南](packages/cli/README.md) 准备产物。

```powershell
node packages/cli/scripts/build-host.mjs
node packages/cli/scripts/prepare.mjs
```

各平台依赖与交叉编译见 [Rust 构建要求](rust/docs/python-free-build.md)。

### Windows 桌面端

桌面端是独立工作区，内核已编进同一份可执行文件。Cargo 产物位置由当前 Cargo 配置或 `CARGO_TARGET_DIR` 决定：

```powershell
cargo build --release --manifest-path desktop/Cargo.toml

# 打包安装程序：需要 Windows x64 与 Inno Setup 6/7
.\desktop\installer\build.ps1
# 输出：dist\installer\OmniCrawl-<版本>-setup.exe
```

## 文档导航

| 文档 | 适合查阅 |
| --- | --- |
| [文档索引](docs/README.md) | 全仓库专题、技术文档、crate 与开发文档的总入口 |
| [Rust 工程指南](rust/README.md) | Rust 分层、crate 目录、构建验证与内核/TUI 细节 |
| [npm 启动器指南](packages/cli/README.md) | 平台分包、命令路由、自动更新、本地开发与发布 |
| [桌面端指南](desktop/README.md) | 桌面端架构、运行参数、自检与界面实现 |
| [桌面端与 TUI 对照](desktop/PARITY.md) | 两套界面的功能范围与差异 |
| [纯 Rust 构建要求](rust/docs/python-free-build.md) | 各平台依赖、交叉编译与发布目标说明 |
| [宿主桥接协议 v1](rust/docs/protocol-v1.md) | 传输、握手、帧格式、错误码与版本兼容 |

## 功能特性

- **上下文压缩**　达到模型上下文阈值时自动压缩，也可以用 `/compact` 手动触发。系统保存摘要和归档，保留原始工具记录供后续核对。
- **原生运行**　内核使用 Rust 实现，可独立运行。npm 启动器负责选择匹配的平台包。
- **分级记忆**　项目、会话、用户三类记忆分开管理。先检索摘要，按需读取全文，并按访问频次管理留存。

## 项目结构

```text
omnicrawl/
├── rust/                       # 核心源码：内核 + 宿主 + TUI + API + MCP（纯 Rust）
│   ├── crates/omnicrawl-entry/     # 统一入口（omnicrawl-host）：路由 TUI / api / decision / fetch / trigger / dream / kernel / connector / tray
│   ├── crates/omnicrawl-cli/       # 内核进程（协议 v1 NDJSON）
│   ├── crates/omnicrawl-tui/       # 全屏终端工作台
│   ├── crates/omnicrawl-host/      # 宿主：工具执行、审批、审查
│   ├── crates/omnicrawl-api/       # 本地 HTTP/SSE 服务
│   ├── crates/omnicrawl-mcp/       # MCP Server 与内置文档注册
│   ├── crates/omnicrawl-decision/  # 结构化决策模型本地服务
│   ├── crates/omnicrawl-tts/       # 语音合成
│   ├── docs/                       # 协议与构建等技术文档（不随内置 URI 提供）
│   └── assets/docs/                # 专题文档源文件（部分注册为 omnicrawl://docs/）
├── packages/cli/               # npm 启动器；平台分包在发布时生成
├── desktop/                    # Windows 桌面客户端（cpui 即时模式 GUI，内核编进同一份 exe）
├── docs/                       # 全仓库统一文档索引
├── native/                     # Go 原生搜索扩展
├── assets/                     # 仓库静态资源（Logo 等）
└── tests/                      # 端到端测试夹具
```

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。

```text
MIT License

Copyright (c) 2026 cccchiban

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
