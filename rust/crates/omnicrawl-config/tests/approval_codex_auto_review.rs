//! `[approval] codex_auto_review` 的读取、默认值与写回契约。

use std::path::{Path, PathBuf};

use omnicrawl_config::core::runtime as R;
use omnicrawl_config::features::approval::{
    load_approval_mode, load_approval_review_model, load_codex_auto_review,
    save_codex_auto_review, APPROVAL_MODE_MANUAL, DEFAULT_CODEX_AUTO_REVIEW,
};
use omnicrawl_config::toml::Value;

fn temp_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "oc-approval-codex-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("建立临时根目录");
    path
}

fn user_dir(root: &Path) -> PathBuf {
    let dir = root.join(R::USER_CONFIG_DIRNAME);
    std::fs::create_dir_all(&dir).expect("建立用户配置目录");
    dir
}

fn env_for(root: &Path) -> R::ConfigEnvironment {
    R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32")
}

fn write_config(root: &Path, text: &str) -> PathBuf {
    let path = user_dir(root).join("config.toml");
    std::fs::write(&path, text).expect("写配置");
    path
}

#[test]
fn missing_config_and_key_default_to_off() {
    let root = temp_root("default");
    let env = env_for(&root);
    assert_eq!(
        load_codex_auto_review(&env, None).expect("缺配置按默认值"),
        DEFAULT_CODEX_AUTO_REVIEW
    );
    assert!(!DEFAULT_CODEX_AUTO_REVIEW);

    write_config(&root, "[approval]\nmode = \"review\"\n");
    assert!(!load_codex_auto_review(&env, None).expect("缺键默认关闭"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reads_explicit_true_and_false() {
    let root = temp_root("read");
    let env = env_for(&root);
    write_config(&root, "[approval]\ncodex_auto_review = true\n");
    assert!(load_codex_auto_review(&env, None).expect("读取 true"));
    write_config(&root, "[approval]\ncodex_auto_review = false\n");
    assert!(!load_codex_auto_review(&env, None).expect("读取 false"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn non_boolean_value_is_rejected() {
    let root = temp_root("bad-type");
    let env = env_for(&root);
    write_config(&root, "[approval]\ncodex_auto_review = \"yes\"\n");
    let error = load_codex_auto_review(&env, None).expect_err("非布尔值应当报错");
    assert_eq!(
        error.message(),
        "配置项 approval.codex_auto_review 必须是布尔值。"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_preserves_mode_review_model_legacy_flags_and_other_sections() {
    let root = temp_root("save");
    let env = env_for(&root);
    write_config(
        &root,
        r#"
[approval]
mode = "manual"
review_model = "audit-model"
auto_review = true
auto_approve = false

[ui]
show_thinking = true
"#,
    );

    save_codex_auto_review(&env, true, None).expect("写回 true");
    assert!(load_codex_auto_review(&env, None).expect("读取 true"));
    assert_eq!(
        load_approval_mode(&env, None).expect("审批模式保留"),
        APPROVAL_MODE_MANUAL
    );
    assert_eq!(
        load_approval_review_model(&env, None).expect("审查模型保留"),
        "audit-model"
    );

    let data = R::load_config_data(&env, None).expect("读回原始配置");
    let approval = R::get_section(&data, "approval").expect("approval 段");
    assert_eq!(
        approval.get("auto_review"),
        Some(&Value::Boolean(true)),
        "旧 auto_review 字段保留"
    );
    assert_eq!(
        approval.get("auto_approve"),
        Some(&Value::Boolean(false)),
        "旧 auto_approve 字段保留"
    );
    let ui = R::get_section(&data, "ui").expect("ui 段");
    assert_eq!(
        ui.get("show_thinking"),
        Some(&Value::Boolean(true)),
        "其他配置段不受影响"
    );

    save_codex_auto_review(&env, false, None).expect("写回 false");
    assert!(!load_codex_auto_review(&env, None).expect("读取 false"));
    assert_eq!(
        load_approval_mode(&env, None).expect("审批模式仍保留"),
        APPROVAL_MODE_MANUAL
    );
    assert_eq!(
        load_approval_review_model(&env, None).expect("审查模型仍保留"),
        "audit-model"
    );
    let _ = std::fs::remove_dir_all(&root);
}