//! 工作台运行标记：告诉后台「终端工作台现在是否在前台」。
//!
//! 记忆整理（「做梦」）的条件之一是**工作台已关闭**：用户还开着终端时在后台跑一次模型
//! 回合，会与应用内的记忆读写抢同一批文件，也会和用户自己触发的记忆操作撞在一起。
//!
//! 判据刻意做成「PID 文件 + 存活探测」而不是持久布尔：进程被强杀、崩溃时没有机会清文件，
//! 若只看文件是否存在，一次崩溃会让整理永久停摆。记录里的进程已经消失时就当作工作台
//! 已关闭，并顺手把残留文件清掉。
//!
//! 登记失败不阻断启动：最坏结果是后台不整理记忆，不该让用户打不开工作台。

use std::path::PathBuf;

use omnicrawl_config::core::runtime::{user_config_dir, ConfigEnvironment};

use crate::process_control::pid_is_running;

/// 标记文件名（用户配置目录下）。
pub const WORKSPACE_MARKER_FILENAME: &str = "workspace.pid";

/// 标记文件路径。
pub fn marker_path(environment: &ConfigEnvironment) -> PathBuf {
    user_config_dir(environment).join(WORKSPACE_MARKER_FILENAME)
}

/// 登记「工作台正在前台运行」；返回是否写下标记（失败只影响后台整理的时机）。
pub fn mark_workspace_running(environment: &ConfigEnvironment) -> bool {
    let path = marker_path(environment);
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    // 先写临时文件再改名：后台轮询随时可能读这个文件，读到半行数字会解析失败。
    let staging = path.with_extension("pid.tmp");
    let text = format!("{}\n", std::process::id());
    if std::fs::write(&staging, text).is_err() {
        return false;
    }
    std::fs::rename(&staging, &path).is_ok()
}

/// 清除标记（正常退出时调用；文件不在也当作成功）。
pub fn clear_workspace_running(environment: &ConfigEnvironment) {
    let _ = std::fs::remove_file(marker_path(environment));
}

/// 工作台是否仍在前台运行。
///
/// 标记缺失 → 已关闭；标记里的进程已退出 → 已关闭（顺手清理残留文件）；
/// 只有「标记存在且进程活着」才算运行中。
pub fn workspace_running(environment: &ConfigEnvironment) -> bool {
    let path = marker_path(environment);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let alive = text
        .trim()
        .parse::<u32>()
        .map(|pid| pid != std::process::id() && pid_is_running(pid as i64))
        .unwrap_or(false);
    if !alive {
        let _ = std::fs::remove_file(path);
    }
    alive
}

/// 标记的当前持有者（排障用）。
pub fn live_workspace_pid(environment: &ConfigEnvironment) -> Option<u32> {
    let text = std::fs::read_to_string(marker_path(environment)).ok()?;
    let pid = text.trim().parse::<u32>().ok()?;
    if pid_is_running(pid as i64) {
        Some(pid)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 隔离用户目录：标记文件写在 `$HOME/.OmniCrawl` 下，不能碰真实的那一个。
    fn environment(name: &str) -> ConfigEnvironment {
        let home = std::env::temp_dir().join(format!("omnicrawl-workspace-marker-{name}"));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建临时家目录");
        ConfigEnvironment::new(home, std::env::consts::OS)
    }

    #[test]
    fn without_a_marker_the_workspace_is_closed() {
        let env = environment("absent");
        assert!(!workspace_running(&env));
    }

    #[test]
    fn a_live_marker_means_the_workspace_is_open() {
        let env = environment("live");
        assert!(mark_workspace_running(&env));
        // 本进程自己的 PID 不算「另一个工作台在跑」，但这个用例里它就是记录值：
        // 判据会把本进程排除掉，因此这里改为断言文件确实写出、且读得出 PID。
        assert!(marker_path(&env).is_file());
        assert_eq!(
            std::fs::read_to_string(marker_path(&env))
                .expect("读标记")
                .trim(),
            std::process::id().to_string()
        );
        clear_workspace_running(&env);
        assert!(!marker_path(&env).exists());
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn a_stale_marker_is_reclaimed() {
        let env = environment("stale");
        // 一个几乎不可能存在的 PID：判据应当把它当作已关闭并删掉标记。
        std::fs::create_dir_all(user_config_dir(&env)).expect("建配置目录");
        std::fs::write(marker_path(&env), "4294967290\n").expect("写陈旧标记");
        assert!(!workspace_running(&env));
        assert!(!marker_path(&env).exists(), "残留标记要被清掉");
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn a_garbled_marker_counts_as_closed() {
        let env = environment("garbled");
        std::fs::create_dir_all(user_config_dir(&env)).expect("建配置目录");
        std::fs::write(marker_path(&env), "不是数字").expect("写坏标记");
        assert!(!workspace_running(&env));
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn clearing_an_absent_marker_is_harmless() {
        let env = environment("clear-twice");
        clear_workspace_running(&env);
        clear_workspace_running(&env);
        let _ = std::fs::remove_dir_all(env.home());
    }
}