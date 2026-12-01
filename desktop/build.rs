//! 把 `.ico` 与版本信息编进 exe 的资源段。
//!
//! 运行期的窗口/托盘图标是 cpui 与 `CreateIconIndirect` 给的，资源管理器看到的
//! 「这个文件长什么样」只认 exe 里的 `RT_GROUP_ICON`。所以这里用资源编译器把
//! `assets/app.rc` 编成 `.res`，再交给链接器——不做这一步，桌面快捷方式、文件夹里
//! 那一列都是系统默认的空白图标。
//!
//! 版本号不写在 `.rc` 里：模板留 `@VERSION@` / `@VERSION4@`，这里用 `CARGO_PKG_VERSION`
//! 填好、写进 `OUT_DIR` 再编。桌面端内置内核之后它就是产品本身，版本号只该在
//! `Cargo.toml` 有一个来源。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/omnicrawl.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(rc) = find_tool("rc.exe") else {
        // 没装 Windows SDK 的机器上仍然要能编译，只是 exe 没有自定义图标。
        println!("cargo:warning=找不到 rc.exe（Windows SDK），本次跳过 exe 图标与版本信息");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let template = match std::fs::read_to_string("assets/app.rc") {
        Ok(text) => text,
        Err(error) => {
            println!("cargo:warning=读不到 assets/app.rc：{error}，本次跳过 exe 图标");
            return;
        }
    };
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    // 图标路径换成绝对路径：生成的 `.rc` 落在 `OUT_DIR`，相对路径会按它所在的目录解析。
    // 用正斜杠：`.rc` 的字符串里 `\` 是转义符（`\U` 直接报 "unrecognized escape sequence"）。
    let icon = std::fs::canonicalize("assets/omnicrawl.ico")
        .unwrap_or_else(|_| PathBuf::from("assets/omnicrawl.ico"));
    let icon = icon.display().to_string().replace('\\', "/");
    let rendered = template
        .replace("assets/omnicrawl.ico", &icon)
        .replace("@VERSION4@", &version_quad(&version))
        .replace("@VERSION@", &version);
    let script = out.join("app.generated.rc");
    if let Err(error) = std::fs::write(&script, rendered) {
        println!("cargo:warning=写不了生成的资源脚本：{error}，本次跳过 exe 图标");
        return;
    }
    let res = out.join("omnicrawl.res");
    let status = Command::new(&rc)
        .arg("/nologo")
        .arg(format!("/fo{}", res.display()))
        .arg(&script)
        .output();
    match status {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            // rc.exe 把报错写 stdout，stderr 常常是空的——两边都收，否则只剩「exit code: 1」。
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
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

/// `0.5.1` → `0,5,1,0`：`FILEVERSION` 要四个数字，缺的补 0，多的截掉。
fn version_quad(version: &str) -> String {
    let mut parts = [0u32; 4];
    for (slot, part) in parts.iter_mut().zip(version.split(['.', '-', '+'])) {
        // 预发布标记（`0.5.1-rc1`）里的非数字段按 0 处理：版本字段只认数字。
        *slot = part.trim().parse().unwrap_or(0);
    }
    format!("{},{},{},{}", parts[0], parts[1], parts[2], parts[3])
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
