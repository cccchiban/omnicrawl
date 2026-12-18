//! 随应用分发的固定版本 `rg.exe`：目录发现、完整性校验与 `PATH` 前置。
//!
//! 打包与校验由 `rust/scripts/vendor-ripgrep.ps1` 完成：只从固定版本归档中解出
//! `rg.exe`，校验归档 SHA-256 后写出可执行文件摘要 `rg.sha256` 并附带上游许可。
//! 运行时只接受同时具备 `rg.exe`、`rg.sha256`、`LICENSE-MIT`、`UNLICENSE` 且摘要一致的目录。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

const RG_DIR_NAME: &str = "rg";
const RG_EXE_NAME: &str = "rg.exe";
const RG_SHA_FILE: &str = "rg.sha256";
const RG_LICENSE_FILES: [&str; 2] = ["LICENSE-MIT", "UNLICENSE"];

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// 校验一个候选目录是否是可以安全前置到 `PATH` 的内置 ripgrep 目录。
fn verify_bundled_rg_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let executable = dir.join(RG_EXE_NAME);
    if !executable.is_file() {
        return false;
    }
    for license in RG_LICENSE_FILES {
        let path = dir.join(license);
        if !path.is_file() || std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) == 0 {
            return false;
        }
    }
    let Ok(expected_text) = std::fs::read_to_string(dir.join(RG_SHA_FILE)) else {
        return false;
    };
    let Some(expected) = expected_text.split_whitespace().next() else {
        return false;
    };
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(bytes) = std::fs::read(&executable) else {
        return false;
    };
    sha256_hex(&bytes).eq_ignore_ascii_case(expected)
}

fn discover_bundled_rg_dir(executable: &Path) -> Option<PathBuf> {
    let dir = executable.parent()?.join(RG_DIR_NAME);
    verify_bundled_rg_dir(&dir).then_some(dir)
}

/// 当前进程实际可用的内置 ripgrep 目录（当前进程内只解析、校验一次）。
pub(crate) fn bundled_rg_dir() -> Option<PathBuf> {
    static RESOLVED: OnceLock<Option<PathBuf>> = OnceLock::new();
    RESOLVED
        .get_or_init(|| {
            let executable = std::env::current_exe().ok()?;
            let dir = discover_bundled_rg_dir(&executable)?;
            let digest = include_str!("../../../../assets/rg/rg.sha256")
                .split_whitespace()
                .next()?;
            let actual = std::fs::read_to_string(dir.join(RG_SHA_FILE)).ok()?;
            (actual.split_whitespace().next()? == digest).then_some(dir)
        })
        .clone()
}

/// 把 `entry` 放到 `PATH` 首位，并去掉原 `PATH` 中重复的同一目录。
pub(crate) fn prepend_path_entry(existing: Option<&str>, entry: &Path) -> String {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let entry_text = entry
        .to_string_lossy()
        .trim_end_matches(|c| c == '\\' || c == '/')
        .to_string();
    let mut entries = vec![entry_text.clone()];
    if let Some(existing) = existing {
        for part in existing.split(separator) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if part
                .trim_end_matches(|c| c == '\\' || c == '/')
                .eq_ignore_ascii_case(&entry_text)
            {
                continue;
            }
            entries.push(part.to_string());
        }
    }
    entries.join(&separator.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        let root =
            std::env::temp_dir().join(format!("omnicrawl-rg-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&root).expect("建临时目录");
        root
    }

    fn write_vendor(dir: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(dir).expect("建 rg 目录");
        std::fs::write(dir.join(RG_EXE_NAME), bytes).expect("写 rg.exe");
        std::fs::write(dir.join(RG_SHA_FILE), format!("{}\n", sha256_hex(bytes))).expect("写摘要");
        std::fs::write(dir.join("LICENSE-MIT"), "MIT License\n").expect("写 MIT 许可");
        std::fs::write(
            dir.join("UNLICENSE"),
            "This is free and unencumbered software.\n",
        )
        .expect("写 Unlicense");
    }

    #[test]
    fn accepts_only_matching_hash_and_complete_license() {
        let root = temp_root("verify");
        let dir = root.join("rg");
        write_vendor(&dir, b"fake-rg-binary");
        assert!(verify_bundled_rg_dir(&dir));

        std::fs::write(dir.join(RG_EXE_NAME), b"tampered-rg-binary").expect("篡改副本");
        assert!(!verify_bundled_rg_dir(&dir), "摘要不一致必须拒绝");

        write_vendor(&dir, b"fake-rg-binary");
        std::fs::remove_file(dir.join("UNLICENSE")).expect("删许可");
        assert!(!verify_bundled_rg_dir(&dir), "缺许可必须拒绝");

        std::fs::write(dir.join("UNLICENSE"), "").expect("写空许可");
        assert!(!verify_bundled_rg_dir(&dir), "空许可必须拒绝");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_discovers_sibling_bundle() {
        let root = temp_root("discover");
        let desktop = root.join("app");
        std::fs::create_dir_all(&desktop).expect("建桌面目录");
        write_vendor(&desktop.join("rg"), b"desktop-rg");
        write_vendor(&root.join("rg"), b"unrelated");
        assert_eq!(
            discover_bundled_rg_dir(&desktop.join("omnicrawl-desktop.exe")),
            Some(desktop.join("rg"))
        );

        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).expect("建空目录");
        assert_eq!(discover_bundled_rg_dir(&empty.join("app.exe")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn prepends_entry_and_deduplicates_existing() {
        let rg = Path::new(r"D:\OmniCrawl\rg");
        assert_eq!(
            prepend_path_entry(Some(r"C:\Windows;C:\Tools"), rg),
            r"D:\OmniCrawl\rg;C:\Windows;C:\Tools"
        );
        assert_eq!(
            prepend_path_entry(Some(r"d:\omnicrawl\rg\;C:\Windows"), rg),
            r"D:\OmniCrawl\rg;C:\Windows"
        );
        assert_eq!(prepend_path_entry(None, rg), r"D:\OmniCrawl\rg");
    }
}
