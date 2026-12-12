//! 阶段 E 步骤 13：`decide_dispatch` 的六条规则与边界。
//!
//! 判定顺序固定：审核积压 → 线程上限 → 全局并发 → 依赖 → 复用 → 新开。
//! 同时满足 Stop 与 Queue 时必须 Stop（先停，不再制造排队的单）。

use omnicrawl_controllers::subagents::coordinator::{
    decide_dispatch, Decision, DispatchInput,
};

fn input() -> DispatchInput {
    DispatchInput {
        thread_active: 1,
        global_running: 1,
        max_workers: 4,
        review_backlog: 0,
        dispatch_backlog: 0,
        depends_on_active: false,
        idle_same_role: None,
    }
}

#[test]
fn review_backlog_stops_dispatch() {
    let mut value = input();
    value.review_backlog = 3;
    value.dispatch_backlog = 1;
    match decide_dispatch(&value) {
        Decision::Stop { reason } => assert!(reason.contains("审核积压")),
        other => panic!("应 Stop，得到 {other:?}"),
    }
}

#[test]
fn equal_backlogs_do_not_stop() {
    let mut value = input();
    value.review_backlog = 2;
    value.dispatch_backlog = 2;
    assert_eq!(decide_dispatch(&value), Decision::Spawn);
}

#[test]
fn thread_active_at_limit_stops() {
    let mut value = input();
    value.thread_active = 4;
    match decide_dispatch(&value) {
        Decision::Stop { reason } => assert!(reason.contains("Thread 内活跃任务")),
        other => panic!("应 Stop，得到 {other:?}"),
    }
}

#[test]
fn thread_active_below_limit_continues() {
    let mut value = input();
    value.thread_active = 3;
    assert_eq!(decide_dispatch(&value), Decision::Spawn);
}

#[test]
fn global_workers_full_queues() {
    let mut value = input();
    value.global_running = 4;
    value.max_workers = 4;
    match decide_dispatch(&value) {
        Decision::Queue { reason } => assert!(reason.contains("全局并发")),
        other => panic!("应 Queue，得到 {other:?}"),
    }
}

#[test]
fn depends_on_active_queues() {
    let mut value = input();
    value.depends_on_active = true;
    match decide_dispatch(&value) {
        Decision::Queue { reason } => assert!(reason.contains("依赖")),
        other => panic!("应 Queue，得到 {other:?}"),
    }
}

#[test]
fn idle_same_role_is_reused() {
    let mut value = input();
    value.idle_same_role = Some("task-0123456789ab".to_string());
    assert_eq!(
        decide_dispatch(&value),
        Decision::Reuse {
            task_id: "task-0123456789ab".to_string()
        }
    );
}

#[test]
fn no_idle_task_spawns() {
    assert_eq!(decide_dispatch(&input()), Decision::Spawn);
}

#[test]
fn stop_wins_over_queue() {
    let mut value = input();
    value.review_backlog = 5;
    value.dispatch_backlog = 1;
    value.global_running = 4;
    value.max_workers = 4;
    value.depends_on_active = true;
    assert!(matches!(decide_dispatch(&value), Decision::Stop { .. }));
}

#[test]
fn blank_idle_id_is_not_reuse() {
    let mut value = input();
    value.idle_same_role = Some("   ".to_string());
    assert_eq!(decide_dispatch(&value), Decision::Spawn);
}
