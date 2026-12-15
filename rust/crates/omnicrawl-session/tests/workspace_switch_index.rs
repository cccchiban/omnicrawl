//! 运行中切换工作区之后，索引里的工作区要是会话**最后所在**的根。
//!
//! 「恢复会话跟随它所属工作区」读的就是索引这一列：这里若停在 `session_started`
//! 的起点根，切过去之后会话会被拽回创建时的工作区。

use chrono::Utc;
use omnicrawl_session::{build_index_entry_from_events, SessionStore};
use serde_json::json;

fn temp_root(name: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let root = std::env::temp_dir().join(format!("omnicrawl-ws-switch-{name}-{stamp}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("创建临时根目录");
    root
}

#[test]
fn workspace_switched_event_moves_the_index_entry() {
    let root = temp_root("append");
    let store = SessionStore::open(&root);
    store.ensure().expect("会话根应当就绪");
    let created = store
        .start_session("D:/work/first", "任务", Utc::now())
        .expect("应当能建会话");

    store
        .append_event(
            &created.session_id,
            "workspace_switched",
            json!({"from": "D:/work/first", "to": "D:/work/second"})
                .as_object()
                .cloned()
                .expect("载荷是对象"),
            None,
            Utc::now(),
        )
        .expect("应当能追加切换事件");

    let entry = store
        .list_sessions()
        .expect("列表可读")
        .into_iter()
        .find(|entry| entry.session_id == created.session_id)
        .expect("会话仍在索引里");
    assert!(
        entry.workspace_root.ends_with("second"),
        "索引应跟着事件走：{}",
        entry.workspace_root
    );
}

#[test]
fn rebuild_uses_the_last_workspace() {
    let root = temp_root("rebuild");
    let store = SessionStore::open(&root);
    store.ensure().expect("会话根应当就绪");
    let created = store
        .start_session("D:/work/first", "任务", Utc::now())
        .expect("应当能建会话");
    store
        .append_event(
            &created.session_id,
            "workspace_switched",
            json!({"from": "D:/work/first", "to": "D:/work/second"})
                .as_object()
                .cloned()
                .expect("载荷是对象"),
            None,
            Utc::now(),
        )
        .expect("应当能追加切换事件");

    let events = store.read_events(&created.session_id).expect("转录可读");
    let rebuilt = build_index_entry_from_events(
        &created.session_id,
        &format!("sessions/{}.jsonl", created.session_id),
        &events,
    )
    .expect("应能从转录重建");
    assert!(
        rebuilt.workspace_root.ends_with("second"),
        "重建应取最后一次落点，而不是 session_started：{}",
        rebuilt.workspace_root
    );
}
