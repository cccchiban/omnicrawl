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
    // 沙盒内的 bash 需要独立进程 `omnicrawl-brush`，而桌面版是单文件分发（安装目录里
    // 没有也不会附带它）。编译桌面端时把 brush 产物嵌进二进制，运行期由宿主按需释放。
    if let Err(error) = embed_sandbox_bash() {
        panic!("嵌入 omnicrawl-brush 失败：{error}");
    }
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

/// 把 `omnicrawl-brush` 可执行文件复制进 `OUT_DIR`，并告诉 rustc 编进桌面端二进制。
///
/// 查找顺序：显式环境变量 `OMNICRAWL_BRUSH_BIN` → 当前 cargo 目标目录的当前 profile /
/// release 产物（`CARGO_TARGET_DIR`，以及 desktop/target、仓库 target 等常见位置）→
/// 都没有时调用一次 cargo 单独构建（使用独立 `--target-dir`，避免与外层构建争用目录锁）。
/// 只要桌面端编译成功，二进制里就一定带着 brush，不会再出现「单文件安装后找不到执行体」。
fn embed_sandbox_bash() -> Result<(), String> {
    let out = PathBuf::from(
        std::env::var("OUT_DIR")
            .map_err(|_| "缺少 OUT_DIR（不在 cargo 构建脚本中）".to_string())?,
    );
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .map_err(|_| "缺少 CARGO_MANIFEST_DIR（不在 cargo 构建脚本中）".to_string())?,
    );
    let repo = manifest_dir
        .parent()
        .ok_or_else(|| "无法从 CARGO_MANIFEST_DIR 定位仓库根目录".to_string())?
        .to_path_buf();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let file_name = if target_os == "windows" {
        "omnicrawl-brush.exe"
    } else {
        "omnicrawl-brush"
    };
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    println!("cargo:rerun-if-env-changed=OMNICRAWL_BRUSH_BIN");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");

    let explicit = std::env::var_os("OMNICRAWL_BRUSH_BIN").map(PathBuf::from);
    if let Some(path) = explicit.as_ref() {
        if !path.is_file() {
            return Err(format!(
                "OMNICRAWL_BRUSH_BIN 指向的文件不存在：{}",
                path.display()
            ));
        }
    }
    let mut source = explicit.filter(|path| path.is_file());

    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                manifest_dir.join(path)
            }
        });
    if source.is_none() {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(root) = target_root.as_ref() {
            roots.push(root.clone());
            // 上一次由本脚本单独构建出的 brush 也复用，避免每次重编桌面端都再起一次嵌套 cargo。
            roots.push(root.join("omnicrawl-brush-embed"));
        }
        roots.push(manifest_dir.join("target"));
        roots.push(manifest_dir.join("target").join("omnicrawl-brush-embed"));
        roots.push(repo.join("target"));
        roots.push(repo.join("rust").join("target"));
        let triple = std::env::var("TARGET")
            .ok()
            .filter(|value| !value.is_empty());
        let mut dirs: Vec<PathBuf> = Vec::new();
        for root in &roots {
            // `--target` 指定三元组时产物落在 `<target>/<triple>/<profile>`，否则落在
            // `<target>/<profile>`；两处都看，哪个先存在用哪个。
            if let Some(triple) = triple.as_ref() {
                dirs.push(root.join(triple).join(&profile));
                if profile != "release" {
                    dirs.push(root.join(triple).join("release"));
                }
            }
            dirs.push(root.join(&profile));
            if profile != "release" {
                dirs.push(root.join("release"));
            }
        }
        source = dirs
            .into_iter()
            .map(|dir| dir.join(file_name))
            .find(|candidate| candidate.is_file());
    }

    let source = match source {
        Some(path) => path,
        None => build_brush_with_cargo(&repo, &manifest_dir, target_root.as_deref(), file_name)?,
    };

    let embedded = out.join(file_name);
    std::fs::copy(&source, &embedded).map_err(|error| {
        format!(
            "复制 {} 到 {} 失败：{error}",
            source.display(),
            embedded.display()
        )
    })?;
    println!("cargo:rerun-if-changed={}", source.display());
    let embedded_path = embedded.display().to_string().replace('\\', "/");
    println!("cargo:rustc-env=OMNICRAWL_EMBEDDED_BRUSH={embedded_path}");
    Ok(())
}

/// 没有现成 brush 产物时，用独立目标目录调一次 cargo 构建它。
///
/// 不能复用外层 cargo 的默认目标目录：外层构建正持有那目录的锁，嵌套调用会一直等锁。
/// 独立目录只在首次构建时付一次编译代价，之后复用缓存。
fn build_brush_with_cargo(
    repo: &Path,
    manifest_dir: &Path,
    target_root: Option<&Path>,
    file_name: &str,
) -> Result<PathBuf, String> {
    let rust_dir = repo.join("rust");
    let manifest = rust_dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!("找不到 brush 所在工作区：{}", manifest.display()));
    }
    let target_dir = target_root
        .map(|root| root.join("omnicrawl-brush-embed"))
        .unwrap_or_else(|| manifest_dir.join("target").join("omnicrawl-brush-embed"));
    let cargo = std::env::var_os("CARGO")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"));
    let output = Command::new(&cargo)
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("-p")
        .arg("omnicrawl-brush")
        .arg("--target-dir")
        .arg(&target_dir)
        // 外层 cargo 可能通过环境变量指定目标目录；已用 --target-dir 显式指定独立目录，
        // 清掉它避免嵌套 cargo 把它当默认值又指回外层。
        .env_remove("CARGO_TARGET_DIR")
        .current_dir(&rust_dir)
        .output()
        .map_err(|error| format!("无法启动 cargo 构建 omnicrawl-brush：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo build -p omnicrawl-brush 失败（{}）：\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let triple = std::env::var("TARGET")
        .ok()
        .filter(|value| !value.is_empty());
    let mut candidates = Vec::new();
    if let Some(triple) = triple.as_ref() {
        candidates.push(target_dir.join(triple).join("release").join(file_name));
    }
    candidates.push(target_dir.join("release").join(file_name));
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            format!(
                "cargo 构建成功但找不到 brush 产物（期望 {}）",
                target_dir.join("release").join(file_name).display()
            )
        })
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
