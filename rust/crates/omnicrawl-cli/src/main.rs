//! `omnicrawl` 二进制：内核进程，在 stdin/stdout 上提供协议 v1。
//!
//! 协议规格见 `rust/docs/protocol-v1.md`；宿主（启动器、TUI、过渡期的 Python 宿主）启动本进程，
//! 用 NDJSON JSON-RPC 2.0 帧驱动它。
//!
//! 实现在 `omnicrawl_kernel` 库里（同一份源码也编成 lib，桌面端直接嵌进自己的进程）：
//! 这里只剩参数解析，别再往这个文件里放业务逻辑。

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if let Some(index) = args.iter().position(|arg| arg == "--connector") {
        let Some(name) = args.get(index + 1) else {
            eprintln!("用法：omnicrawl --connector <telegram|feishu|qqbot>");
            return ExitCode::FAILURE;
        };
        return match omnicrawl_kernel::run_connector(name) {
            Ok(()) => ExitCode::SUCCESS,
            Err(detail) => {
                eprintln!("[kernel] 连接器异常结束：{detail}");
                ExitCode::FAILURE
            }
        };
    }

    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("omnicrawl {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "用法：omnicrawl [--version] [--connector <name>]\n\n\
             在 stdin/stdout 上用 NDJSON 协议 v1 与宿主通信。协议见 rust/docs/protocol-v1.md。\n\
             --connector <name>：在进程内启动消息平台连接器（telegram / feishu / qqbot），不再走 stdio 协议。"
        );
        return ExitCode::SUCCESS;
    }

    match omnicrawl_kernel::run_stdio() {
        Ok(()) => ExitCode::SUCCESS,
        Err(detail) => {
            eprintln!("[kernel] 会话异常结束：{detail}");
            ExitCode::FAILURE
        }
    }
}
