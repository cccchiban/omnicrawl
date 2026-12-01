//! OmniCrawl 内核（库形态）：协议 v1 的实现不再绑死在 stdin/stdout 上。
//!
//! 二进制 `omnicrawl` 只是 [`run_stdio`] 的一层薄壳；宿主也可以在自己的进程里跑内核——
//! 给它一对流（[`run_streams`]），内核就成了一块可嵌入的组件。桌面端走的就是这条路：
//! `omnicrawl-desktop.exe` 不再需要旁边再放一个 `omnicrawl.exe`。
//!
//! 嵌入时唯一对不上的东西是「新会话 ID 经 stderr 报出」：进程内的 `eprintln!` 宿主抓不到，
//! 所以内核把这类通知同时交给 [`Notice`] 回调——进程模式那个回调就是 `eprintln!`，
//! 嵌入模式由宿主自己接住。

mod approval_audit;
mod compaction;
mod compression;
mod computer_use;
mod connector;
mod output_budget;
mod native_compaction;
mod session;
mod settings;
mod subagent;
mod tool_events;
mod turn_summary;
mod undo;
mod vision_proxy;
mod worktree;

pub use session::{run_stdio, run_streams, Notice};

/// 内核版本：嵌入方要报「内置的是哪一版内核」时用它（与 `omnicrawl --version` 同一个值）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 跑连接器模式（`--connector <telegram|feishu|qqbot>`）：进程内起消息平台连接器。
pub fn run_connector(name: &str) -> Result<(), String> {
    connector::run(name)
}
