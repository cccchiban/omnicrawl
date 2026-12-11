# OmniCrawl

<p align="center">
  <img src="assets/logo.jpg" alt="OmniCrawl Logo" width="200">
</p>


[![CI](https://github.com/cccchiban/omnicrawl/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/cccchiban/omnicrawl/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/omnicrawl-cli?label=npm&color=cb3837)](https://www.npmjs.com/package/omnicrawl-cli)
[![license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)


OmniCrawl 是纯 Rust 构建的本地 AI 编程终端工作台，提供全屏 TUI、Windows 桌面客户端与本地 HTTP/SSE API。它通过「理解目标 → 读取文件 → 搜索文本 → 编辑文件 → 执行命令」的 Agent 循环自动推进任务。工具审批默认采用「自动审查」模式：文件删除、下载执行及高风险 Git 操作交由独立审查模型判定，也可按需切换为逐次人工确认或全部自动批准。

## 功能特性

- **上下文压缩机制**：达到模型上下文阈值时自动触发（亦可通过 /compact 手动执行），依次完成测量、摘要、窗口归档、事件落盘、记忆回写与召回，最终重建历史并插入可见的压缩边界提示。摘要阶段禁用工具调用，且逐字复用主请求的系统提示词、消息前缀与工具声明，以最大化命中前缀缓存。被压缩的工具调用原文独立落盘并在摘要中附带路径，供模型按需读取核对。
- **超轻量化与极低内存**：纯 Rust 单文件二进制交付，零运行时依赖（无需 Python/Node），开箱即用。内核采用阻塞式 HTTP/1.1 与 rustls 传输，剔除异步运行时与重型框架。
- **分级记忆系统**：按项目、会话、用户三级作用域隔离，采用类文件系统的目录结构与关联网络组织。默认仅暴露调用规范与摘要，按需加载全文以节省 Token；支持基于访问频次的动态留存，高频记忆自动沉淀，低频记忆按规则淘汰。

## 环境要求

- 本体为纯 Rust 二进制，无额外运行时依赖
- 从源码构建需 Rust 1.91+（工作区 MSRV）

## 安装

```powershell
npm install -g omnicrawl-cli   # 安装启动器与对应平台的 Rust 二进制包
omnicrawl                      # 启动全屏 TUI
```

平台包按 `os/cpu` 自动分发，支持 `@omnicrawl/cli-win32-x64`、`cli-win32-ia32`、`cli-linux-x64`、`cli-linux-arm64-musl`（arm64）与 `cli-linux-arm-musl`（armv7）。

### Windows 桌面端

从 [Releases](https://github.com/cccchiban/omnicrawl/releases/latest) 下载 `OmniCrawl-<版本>-setup.exe`，双击安装即可。
桌面端与 TUI 是两套独立界面，共用同一套内核、工具表与审批策略；**内核就编在这份二进制里**，
安装目录只有一个 `omnicrawl-desktop.exe`（外加运行时要读的字体），不需要另装内核或配 `PATH`。

- 多会话标签栏（主会话 + 子代理会话各占一格）、八栏设置页、Git 面板（目录树，可按目录暂存）、
  Markdown / 公式排版与图片附件预览
- 系统托盘、关窗入托盘、开机自启；生成中图标转圈，跑完或要审批时变色并冒气泡
- 不显示控制台窗口；`--probe` 可无界面自检「界面 → 后端 → 内核」这条链

桌面端目前只发 Windows 10 / 11 x64 安装包；其他平台用 TUI 或 `omnicrawl api`。

### 从源码构建

```powershell
git clone https://github.com/cccchiban/omnicrawl.git
cd omnicrawl/rust
cargo build --release -p omnicrawl-cli      # 构建内核（协议 v1 NDJSON）
cargo test --workspace                      # 运行工作区测试
```

宿主载荷（含统一入口 `omnicrawl-host`、内核、TUI、API、决策接口与 MCP Server）由 `node packages/cli/scripts/build-host.mjs` 装配，再由 `prepare.mjs` 打包为 npm 产物。交叉编译与各平台前置依赖见 `rust/docs/python-free-build.md`。

桌面端单独一个工作区，编译产物是单文件 `omnicrawl-desktop.exe`（内核已经编进去）：

```powershell
cd omnicrawl/desktop
cargo build --release                       # G:\compile\cargo-target\release\omnicrawl-desktop.exe
.\installer\build.ps1                       # 打安装包：dist\installer\OmniCrawl-<版本>-setup.exe
```

## 启动与使用

### 终端 TUI

```powershell
omnicrawl
```

`omnicrawl` 为统一命令入口（由 npm 启动器解析至当前平台的 Rust 宿主），同时提供以下子命令：
- `omnicrawl api`：启动本地 HTTP/SSE 服务
- `omnicrawl decision`：启动本地结构化决策模型服务
- `omnicrawl kernel`：直接运行协议内核

**首次配置**：首次启动将进入命令行向导，引导填写渠道名、Provider（OpenAI / Anthropic / Gemini）、协议、Base URL、模型 ID 及凭据环境变量名。配置保存在 `~/.OmniCrawl`，配置好启用且含有效 Key 的默认渠道后即可进入工作台，其余选项可在 `/settings` 中修改。

**连接器自动联动**：若已配置 Telegram（Bot Token + 授权用户 ID）、飞书（App ID + App Secret）或 MQTT（`[mqtt]` 段的 broker、topics、actions 齐全），启动 TUI 时会自动拉起对应的独立子进程，退出时自动回收；未配置项不启动，连接器异常不阻塞 TUI。同一平台与用户下仅运行单个活动实例，多 TUI/API 进程并存时后启动方会自动跳过，避免重复长连接。设置环境变量 `OMNICRAWL_AUTO_START_CONNECTORS=0` 可关闭自动拉起。
> 注：MQTT 并非聊天平台，而是由遥测事件触发，结合规则与决策模型自动执行开关棚、通风、灌溉等操作（详见 `rust/assets/docs/MQTT.md`）；Telegram 与飞书的配置及安全边界见 `rust/assets/docs/TELEGRAM.md`、`rust/assets/docs/FSAPP.md`。

**常用快捷键与命令**：

- `Enter` 发送，`Ctrl+J` 换行，`Esc` 取消当前回合或清空输入
- `/model <key|profile/model_id|model_id>` 切换模型；`/settings` 打开设置与渠道管理；`/approval:auto|manual|review` 切换审批模式
- `/new` 新建对话，`/sessions` 会话列表，`/compact` 压缩上下文，`/undo` 事务级回退上一轮
- `/skills`、`/mcp` 查看技能与 MCP 状态
- `Ctrl+L` 清屏，`Ctrl+Q` 退出

### 本地 HTTP/SSE API

在 `~/.OmniCrawl/config.toml` 中配置访问令牌：

```toml
[api]
bearer_token = "请替换为随机长令牌"
host = "127.0.0.1"
port = 8765
```

启动服务：

```powershell
omnicrawl api
```

默认监听 `127.0.0.1:8765`，Swagger UI 位于 `http://127.0.0.1:8765/docs`，OpenAPI 契约位于 `/openapi.json`。除健康检查与文档接口外，所有请求均需携带 `Authorization: Bearer <token>`。服务仅绑定回环地址；若令牌为空或 CORS 来源设为 `*`，将拒绝启动。完整接入说明见 `rust/assets/docs/API.md`。

## 项目结构

```text
omnicrawl/
├── rust/                       # 核心源码：内核 + 宿主 + TUI + API + MCP（纯 Rust）
│   ├── crates/omnicrawl-entry/     # 统一入口（omnicrawl-host）：路由 TUI / api / decision / fetch / kernel / connector
│   ├── crates/omnicrawl-cli/       # 内核进程（协议 v1 NDJSON）
│   ├── crates/omnicrawl-tui/       # 全屏终端工作台
│   ├── crates/omnicrawl-host/      # 宿主：工具执行、审批、审查
│   ├── crates/omnicrawl-api/       # 本地 HTTP/SSE 服务
│   ├── crates/omnicrawl-mcp/       # MCP Server
│   ├── crates/omnicrawl-decision/  # 结构化决策模型本地服务
│   ├── crates/omnicrawl-tts/       # 语音合成
│   └── assets/docs/                # 内置技术文档（omnicrawl://docs/）
├── packages/                   # npm 分发：启动器（平台包在发布时生成）
├── desktop/                    # Windows 桌面客户端（cpui 即时模式 GUI，内核编进同一份 exe）
├── assets/                     # 仓库静态资源（Logo 等）
└── tests/                      # npm 端到端测试夹具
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
