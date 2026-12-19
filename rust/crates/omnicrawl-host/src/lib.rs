//! `omnicrawl-host`：协议 v1 宿主侧的执行层，被 TUI 与本地 API 共用。
//!
//! 这一层是「内核之外的那半个 Agent」：起内核子进程、收发协议帧、把整批工具调用
//! 定调成审批/提问/执行、再按模型顺序回观察，以及每个工具的执行体（文件、搜索、
//! git、后台任务、工作日志、记忆、网页、图像、语音与桌面自动化）。
//!
//! 与 TUI 的分工：这里没有任何终端渲染与按键处理，界面状态留在 TUI。
//! 语义基准是 Python 侧的 `omnicrawl/agent/toolkit/` 与 `omnicrawl/workspace/`。
//!
//! [`review`] 是审查模型（`approval.mode = review`）的运行期：只把五类审批对象——网络访问
//! （shell 联网命令，不含联网搜索与爬取专用工具）、MCP 工具调用、写文件、删除文件、请求
//! 扩大权限——交给独立审查模型，其余调用不触发审查；失败一律 fail-closed。

pub mod approval;
pub mod decision_pipe;
pub mod decision_wire;
pub mod embedding_client;
pub mod embedding_wire;
pub mod host;
pub mod kernel;
mod memory_embedding;
pub mod process_control;
pub mod sandbox;
pub mod prompt;
// 稳定 prompt 前缀的身份指纹：`initialize.model.prompt_cache_identity` 的组装方。
pub mod prompt_cache;
pub mod rerank_wire;
pub mod review;
pub mod tools;
pub mod turn;
pub mod wake;
