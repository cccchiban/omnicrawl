//! `[tools] subagent` 这个旧键的回归测试。
//!
//! `05c86fcf` 把 `subagent` 拆成 5 个独立工具时没留别名，老配置里那一行会让整段
//! `[tools]` 读不出来：桌面端工具页只剩「没有读到 [tools] 配置」，宿主退回全默认表。
//! 这里钉住三件事：旧键读得出来、旧键的布尔值摊到 5 个现行键上、写回时旧键被换成现行键。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use omnicrawl_config::core::runtime as R;
use omnicrawl_config::features::tools;

const SUBAGENT_TOOLS: [&str; 5] = [
    "subagent_run",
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

fn switches_with(switches: &BTreeMap<String, bool>, names: &[&str]) -> bool {
    names.iter().all(|name| switches.get(*name).copied() == Some(true))
}

#[test]
fn legacy_subagent_key_enables_every_split_tool() {
    let root = temp_root("on");
    let (env, _) = seed(
        &root,
        "[tools]\nsubagent = true\npowershell = true\nwindows_control = true\n",
    );
    // 旧键读不出来时这里会直接 Err —— 那正是桌面端「没有读到 [tools] 配置」的成因。
    let switches = tools::load_tool_switches(&env, None).expect("旧键不该让整段失败");
    assert_eq!(
        switches.len(),
        tools::TOOL_SWITCH_KEYS.len(),
        "整段读到的是全量开关表"
    );
    assert!(
        switches_with(&switches, &SUBAGENT_TOOLS),
        "subagent = true 应摊到 5 个现行键上"
    );
    // 同段其它键照旧生效：这才是「整段读出来」的意义。
    assert_eq!(switches.get("powershell"), Some(&true));
    assert_eq!(switches.get("windows_control"), Some(&true));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn legacy_subagent_key_false_disables_every_split_tool() {
    let root = temp_root("off");
    let (env, _) = seed(&root, "[tools]\nsubagent = false\n");
    let switches = tools::load_tool_switches(&env, None).expect("旧键不该让整段失败");
    for name in SUBAGENT_TOOLS {
        assert_eq!(switches.get(name), Some(&false), "{name} 应被旧键关掉");
    }
    assert_eq!(switches.get("powershell"), Some(&false), "默认值仍是关");
    let disabled = tools::load_disabled_tools(&env, None).expect("禁用表");
    for name in SUBAGENT_TOOLS {
        assert!(disabled.iter().any(|item| item == name), "{name} 应在禁用表里");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn saving_legacy_key_rewrites_it_as_current_keys() {
    let root = temp_root("save");
    let (env, path) = seed(&root, "[tools]\nsubagent = true\npowershell = true\n");
    tools::save_tool_switch(&env, "subagent", false, None).expect("写回旧键");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        !text.contains("subagent = "),
        "旧键应被删掉，不留一行读不懂的键：\n{text}"
    );
    for name in SUBAGENT_TOOLS {
        assert!(text.contains(&format!("{name} = false")), "{name} 应写进文件：\n{text}");
    }
    assert!(text.contains("powershell = true"), "同段其它键要留着：\n{text}");
    // 写盘后回读一份：旧键没了，5 个现行键都是关的。
    let switches = tools::load_tool_switches(&env, None).expect("写回后仍能读");
    for name in SUBAGENT_TOOLS {
        assert_eq!(switches.get(name), Some(&false), "{name} 写回后应为关");
    }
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
    for name in ["list", "find", "grep"] {
        assert!(!switches.contains_key(name), "{name} 不应出现在开关表里");
        assert!(
            tools::validate_tool_switch_name(name).is_err(),
            "{name} 不应被新写入校验接受"
        );
    }
    assert_eq!(switches.get("read"), Some(&false), "其余工具照常生效");
    let _ = std::fs::remove_dir_all(&root);
}
