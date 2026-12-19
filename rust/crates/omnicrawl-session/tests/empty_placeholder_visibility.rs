//! 「当前会话是空占位」时列表要不要给它一行。
//!
//! 客户端靠这一行判断「手上这条还没说过话」（`message_count == 0`）：它被藏起来的话，
//! 刚 `/new` 出来的会话在列表里根本没有，界面既等不到 id 也没法按空占位处置，
//! 切回来时内核已经把这条记录回收了，只剩一句「会话不存在」。

use chrono::Utc;
use omnicrawl_session::{SessionListQuery, SessionStore};

fn temp_root(name: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let root = std::env::temp_dir().join(format!("omnicrawl-placeholder-{name}-{stamp}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("创建临时根目录");
    root
}

fn query(keep: Option<&str>) -> SessionListQuery<'_> {
    SessionListQuery {
        workspace_root: None,
        project_path: None,
        limit: 50,
        include_archived: false,
        archived_only: false,
        exclude_empty_placeholders: true,
        keep_empty_placeholder: keep,
    }
}

#[test]
fn the_current_empty_session_stays_listed() {
    let root = temp_root("current");
    let store = SessionStore::open(&root);
    store.ensure().expect("会话根应当就绪");
    let empty = store
        .start_session("D:/work", "", Utc::now())
        .expect("应当能建会话");

    // 不给例外：空占位不列（历史里的 0 条会话是噪声）。
    let listed = store.list_sessions_filtered(&query(None)).expect("列表");
    assert!(listed.is_empty(), "空占位默认不列：{listed:?}");

    // 它就是当前会话：照列，客户端才能把它标成空占位。
    let listed = store
        .list_sessions_filtered(&query(Some(&empty.session_id)))
        .expect("列表");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, empty.session_id);
    assert_eq!(listed[0].message_count, 0);
}

#[test]
fn undo_updates_the_index_and_only_hides_empty_sessions() {
    let root = temp_root("undo");
    let store = SessionStore::open(&root);
    let id = store
        .start_session("D:/work", "项目", Utc::now())
        .unwrap()
        .session_id;
    let append = |kind: &str, text: &str| {
        let payload = serde_json::json!({"content": text});
        store
            .append_event(
                &id,
                kind,
                payload.as_object().unwrap().clone(),
                None,
                Utc::now(),
            )
            .unwrap();
    };
    append("user_message", "第一问");
    append("assistant_message", "第一答");
    append("user_message", "第二问");
    append("turn_cancelled", "取消");
    store.undo_last_turn(&id, Utc::now()).unwrap();
    let listed = store.list_sessions_filtered(&query(None)).unwrap();
    assert_eq!(listed[0].message_count, 2);
    assert_eq!(listed[0].title, "第一问");
    assert!(!store.discard_empty_session(&id).unwrap());

    store.undo_last_turn(&id, Utc::now()).unwrap();
    let listed = store.list_sessions_filtered(&query(Some(&id))).unwrap();
    assert_eq!(listed[0].event_count, 7);
    assert_eq!(listed[0].message_count, 0);
    assert_eq!(listed[0].title, "项目");
    assert!(store.check_consistency().unwrap().issues.is_empty());
    assert!(store
        .list_sessions_filtered(&query(None))
        .unwrap()
        .is_empty());

    append("user_message", "重新开始");
    assert_eq!(store.list_sessions().unwrap()[0].title, "重新开始");
    store.undo_last_turn(&id, Utc::now()).unwrap();
    assert!(store.discard_empty_session(&id).unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_exception_does_not_leak_to_other_placeholders() {
    let root = temp_root("others");
    let store = SessionStore::open(&root);
    store.ensure().expect("会话根应当就绪");
    let first = store
        .start_session("D:/work", "", Utc::now())
        .expect("应当能建会话");
    let second = store
        .start_session("D:/work", "", Utc::now())
        .expect("应当能建会话");

    let listed = store
        .list_sessions_filtered(&query(Some(&second.session_id)))
        .expect("列表");
    assert_eq!(listed.len(), 1, "例外只对当前那一条生效：{listed:?}");
    assert_eq!(listed[0].session_id, second.session_id);
    assert_ne!(listed[0].session_id, first.session_id);

    let _ = std::fs::remove_dir_all(&root);
}
