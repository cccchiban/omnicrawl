//! 旧 `[tools]` 键的内核兼容回归测试。
//!
//! `05c86fcf` 曾把 `subagent` 拆成 5 个独立工具，本次又合并回单个 `subagent`：
//! 拆分时期留在配置里的 `subagent_*` 键与更早的 `memory_*` 键仍要能读出来并并回
//! 现行工具开关；已下架/移除的 `list`/`find`/`grep`/`read` 读取时静默忽略，新写入拒绝。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use omnicrawl_config::core::runtime as R;
use omnicrawl_config::features::tools;

const LEGACY_SPLIT_SUBAGENT_TOOLS: [&str; 6] = [
    "subagent_run",
    "subagent_wait",
    "subagent_list",
    "subagent_cancel",
    "subagent_apply_worktree",
    "subagent_discard_worktree",
];

fn temp_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("oc-tools-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("建立临时根目录");
    path
}

/// 按用户配置目录布局落一份 config.toml，返回 (环境, 配置文件路径)。
fn seed(root: &Path, text: &str) -> (R::ConfigEnvironment, PathBuf) {
    let dir = root.join(R::USER_CONFIG_DIRNAME);
    std::fs::create_dir_all(&dir).expect("建立用户配置目录");
    let path = dir.join("config.toml");
    std::fs::write(&path, text).expect("写配置");
    (
        R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32"),
        path,
    )
}

#[test]
fn legacy_split_subagent_keys_all_map_to_single_tool() {
    let root = temp_root("on");
    let mut text = String::from("[tools]\n");
    for name in LEGACY_SPLIT_SUBAGENT_TOOLS {
        text.push_str(&format!("{name} = false\n"));
    }
    text.push_str("powershell = true\nwindows_control = true\n");
    let (env, _) = seed(&root, &text);
    let switches = tools::load_tool_switches(&env, None).expect("旧键不该让整段失败");
    assert_eq!(switches.len(), tools::TOOL_SWITCH_KEYS.len(), "整段读到的是全量开关表");
    assert_eq!(switches.get("subagent"), Some(&false), "拆分时期的旧键应并回 subagent");
    assert_eq!(switches.get("powershell"), Some(&true));
    assert_eq!(switches.get("windows_control"), Some(&true));
    let disabled = tools::load_disabled_tools(&env, None).expect("禁用表");
    assert!(disabled.iter().any(|item| item == "subagent"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn current_subagent_key_still_toggles_the_merged_tool() {
    let root = temp_root("off");
    let (env, _) = seed(&root, "[tools]\nsubagent = false\n");
    let switches = tools::load_tool_switches(&env, None).expect("当前键");
    assert_eq!(switches.get("subagent"), Some(&false));
    assert_eq!(switches.get("powershell"), Some(&false), "默认值仍是关");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn saving_legacy_split_key_rewrites_as_single_subagent_key() {
    let root = temp_root("save");
    let (env, path) = seed(&root, "[tools]\nsubagent_run = true\npowershell = true\n");
    tools::save_tool_switch(&env, "subagent_run", false, None).expect("写回旧键");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        !text.contains("subagent_run = "),
        "旧键应被删掉，不留一行读不懂的键：\n{text}"
    );
    assert!(text.contains("subagent = false"), "应写进现行键：\n{text}");
    assert!(text.contains("powershell = true"), "同段其它键要留着：\n{text}");
    let switches = tools::load_tool_switches(&env, None).expect("写回后仍能读");
    assert_eq!(switches.get("subagent"), Some(&false));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn legacy_memory_keys_map_to_single_memory_tool() {
    let root = temp_root("memory");
    let (env, path) = seed(&root, "[tools]\nproject_memory_search = false\nuser_memory_write = true\n");
    let switches = tools::load_tool_switches(&env, None).expect("旧记忆键");
    assert_eq!(switches.get("memory"), Some(&true), "后写的旧键值为准");
    tools::save_tool_switch(&env, "memory_read", false, None).expect("写回旧记忆键");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(!text.contains("memory_search"), "{text}");
    assert!(text.contains("memory = false"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unknown_tool_key_still_errors() {
    // 认旧键不等于放宽校验：真正写错的键名仍要报出来，不然打错字会静默失效。
    let root = temp_root("bogus");
    let (env, _) = seed(&root, "[tools]\nsubagent_typo = true\n");
    let error = tools::load_tool_switches(&env, None).expect_err("未知键仍应报错");
    assert!(
        error.message().contains("subagent_typo"),
        "报错要点出是哪个键：{}",
        error.message()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn removed_core_tools_are_dropped_on_load_but_rejected_for_new_writes() {
    let root = temp_root("removed");
    let (env, _) = seed(
        &root,
        "[tools]\nlist = false\nfind = false\ngrep = false\nread = false\n",
    );
    let switches = tools::load_tool_switches(&env, None).expect("旧配置仍能加载");
    assert_eq!(switches.len(), tools::TOOL_SWITCH_KEYS.len());
    for name in ["list", "find", "grep", "read"] {
        assert!(!switches.contains_key(name), "{name} 不应出现在开关表里");
        assert!(
            tools::validate_tool_switch_name(name).is_err(),
            "{name} 不应被新写入校验接受"
        );
    }
    assert_eq!(switches.get("bash"), Some(&true), "其余工具照常生效");
    let _ = std::fs::remove_dir_all(&root);
}
