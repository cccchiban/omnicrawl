//! Agent 功能特性配置（审批、压缩、工具开关、运行护栏、子代理、图像、TTS、脱敏…）。
//!
//! 每个模块对应 `omnicrawl/config/features/` 下的一个 Python 文件；读盘与写回都经
//! [`crate::core::runtime`]，进程外信息由 [`crate::core::runtime::ConfigEnvironment`] 注入。

pub mod advisor;
pub mod agent_workspace;
pub mod approval;
// 后台活跃（`[background]`）：常驻后台与开机自启动两个开关（Rust 侧新增，Python 无对映）。
pub mod background;
// Rust 侧新增：CLI 注册表（`cli_registry.toml`，Python 无对映）。
pub mod cli_registry;
pub mod context_compaction;
// Rust 侧新增：Computer Use 桌面操作的开关与预算（Python 无对映）。
pub mod computer_use;
// Rust 侧新增：结构化决策模型（Python 无对映），独立成文件与模块，避开 parity 数据集。
pub mod decision_model;
pub mod desensitization;
// Rust 侧新增：向量模型（云端嵌入接口，Python 无对映）。
pub mod embedding;
// 网页抓取接口（`[fetch_api]`）：无鉴权的回环抓取通道（Rust 侧新增，Python 无对映）。
pub mod fetch_api;
// 抓取引擎（`[fetcher]`）：本地直连或第三方抓取接口（Rust 侧新增，Python 无对映）。
pub mod fetcher;
pub mod image_gen;
// 工作日志开关（`[worklog] enabled`）：工具组整组进出（Rust 侧新增，Python 无对映）。
pub mod worklog;
// 记忆功能（`[memory]`）：遗忘时间（Rust 侧新增，Python 无对映）。
pub mod memory;
pub mod run_guard;
// 会话上下文闲置换出（`[ui] session_release_seconds`；Rust 侧新增，Python 无对映）。
pub mod session_release;
// 沙盒（`[sandbox]`）：子进程隔离的配置与判定（Rust 侧新增，Python 无对映）。
pub mod sandbox;
pub mod skills;
pub mod subagents;
// 提问建议（`[suggestion]`）：Skill 建议开关与建议模型选择（主模型 / 指定模型 / 决策模型）。
pub mod suggestion;
pub mod tls_resumption;
pub mod tool_output_compression;
pub mod tools;
// 触发接口（`[trigger_api]`）：外部事件拉起独立 loop 的回环入口（Rust 侧新增，Python 无对映）。
pub mod trigger_api;
pub mod tts;
// 云端 TTS 的服务商路由与三家接口参数（Rust 侧新增，Python 无对映）。
pub mod tts_cloud;
// 联网搜索的通路与凭据（Rust 侧新增，Python 无对映）。
pub mod web_search;
