//! 把 `.ico` 与版本信息编进 exe 的资源段。
//!
//! 运行期的窗口/托盘图标是 cpui 与 `CreateIconIndirect` 给的，资源管理器看到的
//! 「这个文件长什么样」只认 exe 里的 `RT_GROUP_ICON`。所以这里用资源编译器把
//! `assets/app.rc` 编成 `.res`，再交给链接器——不做这一步，桌面快捷方式、文件夹里
//! 那一列都是系统默认的空白图标。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/omnicrawl.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(rc) = find_tool("rc.exe") else {
        // 没装 Windows SDK 的机器上仍然要能编译，只是 exe 没有自定义图标。
        println!("cargo:warning=找不到 rc.exe（Windows SDK），本次跳过 exe 图标与版本信息");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let res = out.join("omnicrawl.res");
    let status = Command::new(&rc)
        .arg("/nologo")
        .arg(format!("/fo{}", res.display()))
        .arg("assets/app.rc")
        .output();
    match status {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stderr);
            println!(
                "cargo:warning=rc.exe 失败（{}）：{}，本次跳过 exe 图标",
                output.status,
                text.trim()
            );
            return;
        }
        Err(error) => {
            println!("cargo:warning=调用 rc.exe 失败：{error}，本次跳过 exe 图标");
            return;
        }
    }
    // MSVC 的 link.exe 认得 .res 输入（内部会转成 COFF），不用自己再跑 cvtres。
    println!("cargo:rustc-link-arg={}", res.display());
}

/// 找资源编译器：先看 PATH，再按 Windows SDK 的版本目录从高到低找 x64 那份。
fn find_tool(name: &str) -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(kits)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    // 版本号是数字串，按字符串倒序就够（都是 10.0.xxxxx.0 这种同宽格式）。
    versions.sort();
    for version in versions.iter().rev() {
        let candidate = version.join("x64").join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
