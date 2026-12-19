//! `windows_batch`：一次调用执行整段桌面操作脚本。
//!
//! 存在的理由是**回合数**：`computer_use` 每做一个动作就要截图、推理、再往返一次，
//! 几十次重复点击会把上下文吃光。这里把「看清一次界面 → 写一段脚本 → 批量执行 → 看一张
//! 结果图」压成两次调用，中间的动作序列由本模块自己跑完。
//!
//! 三条设计取舍：
//!
//! - **不是任意代码**：只有一组固定的 op，不做表达式求值、不读文件、不执行 shell。
//!   它比 `computer_use` 快，但能力面比 `bash` + `pyautogui` 窄得多，这是故意的。
//! - **先校验再动手**：整份脚本先解析成计划，参数错、坐标越界、未知 op 一律在发出第一个
//!   输入事件之前报错，不留半套动作。
//! - **只在检查点截图**：observe=image 时在开头与结尾各截一张，中间用 `expect` 采样像素自检。
//!   每次动作都配图等于把 `computer_use` 的开销原样搬过来，那就没有意义了。

use omnicrawl_controllers::json::python_dumps;
use serde_json::{json, Map, Value};

use super::super::error::ToolError;
use super::super::paths::WorkspacePaths;
use super::args::ensure_allowed_keys;
use super::batch_plan::{self, Op};
use super::batch_run;
use super::screenshot::{
    snapshot_attachments_for, target_snapshot_with_dimension, DesktopOutcome,
    SNAPSHOT_MAX_DIMENSION,
};

const MAX_NOTES: usize = 40;

fn first_target_step(steps: &[Op]) -> Option<&Op> {
    steps.iter().find_map(|step| match step {
        Op::Wait { .. } => None,
        Op::Repeat { body, .. } => first_target_step(body),
        _ => Some(step),
    })
}

pub fn windows_batch(
    paths: &WorkspacePaths,
    arguments: &Map<String, Value>,
) -> Result<DesktopOutcome, ToolError> {
    use super::observe::{self, Mode, Observation};
    let _dpi = super::ffi::DpiGuard::enter();
    ensure_allowed_keys(arguments, &batch_plan::TOP_KEYS)?;
    let mode = Mode::read(arguments)?;
    let max = observe::settle_ms(arguments)?;
    let mut plan = batch_plan::parse(arguments)?;
    let bound = arguments.get("frame_id").is_some_and(|v| !v.is_null());
    let _lease = if !plan.dry_run && batch_run::is_background(&plan) {
        Some(super::lease::DesktopLease::acquire(
            super::lease::DEFAULT_LEASE_TIMEOUT_MS,
        )?)
    } else {
        None
    };
    let mut last = None;
    batch_run::prepare(&mut plan.steps, &mut last, bound)?;
    let handle = match first_target_step(&plan.steps) {
        Some(Op::Window { handle, .. }) => *handle,
        _ => None,
    };
    if bound && last != handle {
        return Err(super::frame::stale());
    }
    let mut shot_images = Vec::new();
    let mut first = json!({});
    let binding = super::frame::check(arguments, handle)?;
    let watch = if plan.dry_run {
        None
    } else {
        Observation::begin(mode, handle, max, true)
    };
    if mode == Mode::Image && !plan.dry_run {
        shot_images.extend(snapshot_attachments_for(paths, &mut first, handle));
    }
    let report = {
        let mut capture = |_label: &str, handle: Option<isize>| -> Result<Value, ToolError> {
            let (settled, waited) = if mode == Mode::None {
                (false, 0)
            } else {
                observe::settle_window(handle, max)
            };
            let mut snapshot =
                target_snapshot_with_dimension(paths, handle, SNAPSHOT_MAX_DIMENSION)?;
            if mode != Mode::None {
                snapshot.payload["settled"] = json!(settled);
                snapshot.payload["waited_ms"] = json!(waited);
            }
            shot_images.push(snapshot.attachment);
            Ok(snapshot.payload)
        };
        if plan.dry_run {
            batch_run::run_with_shot_capture(&plan, None, binding)?
        } else {
            batch_run::run_with_shot_capture(&plan, Some(&mut capture), binding)?
        }
    };

    let shots: Vec<Value> = report
        .shots
        .iter()
        .map(|shot| {
            let mut row = json!({ "label": shot.label });
            if let Value::Object(map) = &shot.payload {
                for (key, value) in map {
                    row[key.as_str()] = value.clone();
                }
            }
            row
        })
        .collect();
    let shot_labels: Vec<&str> = report
        .shots
        .iter()
        .map(|shot| shot.label.as_str())
        .collect();

    let mut payload = json!({
        "action": "batch",
        "dry_run": plan.dry_run,
        "mode": report.mode,
        "step_count": report.total,
        "completed": report.completed,
        "stopped_at": report.stopped_at,
        "notes": trimmed(&report.notes),
        "samples": report.samples,
        "shot_labels": shot_labels,
        "shots": shots,
    });

    payload["frame_bound"] = json!(bound);
    if let Some((message, rev)) = report.stale {
        payload["error"] = json!(message);
        payload["rev"] = json!(rev);
    }
    if let Some(watch) = watch {
        watch.finish(&mut payload, report.target);
    }
    if mode == Mode::Image && !plan.dry_run {
        payload["before"] = first;
        shot_images.extend(snapshot_attachments_for(paths, &mut payload, report.target));
    }
    let images = shot_images;

    Ok(DesktopOutcome {
        output: python_dumps(&payload, 2),
        images,
    })
}

/// 逐步流水只保留开头与结尾：中间几百条「移动到哪里」对模型没有信息量。
fn trimmed(notes: &[String]) -> Vec<Value> {
    if notes.len() <= MAX_NOTES {
        return notes
            .iter()
            .map(|note| Value::from(note.as_str()))
            .collect();
    }
    let head: Vec<Value> = notes
        .iter()
        .take(MAX_NOTES / 2)
        .map(|note| Value::from(note.as_str()))
        .collect();
    let tail: Vec<Value> = notes
        .iter()
        .skip(notes.len() - MAX_NOTES / 2)
        .map(|note| Value::from(note.as_str()))
        .collect();
    let mut result = head;
    result.push(Value::from(format!(
        "…… 中间省略 {} 步",
        notes.len() - MAX_NOTES
    )));
    result.extend(tail);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_window_skips_waits_but_not_prior_actions() {
        let steps = [
            Op::Wait { ms: 1 },
            Op::Repeat {
                times: 2,
                body: vec![Op::Window { handle: Some(42), title_contains: None }],
            },
        ];
        assert!(matches!(first_target_step(&steps), Some(Op::Window { handle: Some(42), .. })));
        let before = [Op::Shot { as_name: String::new() }, steps.into_iter().nth(1).unwrap()];
        assert!(matches!(first_target_step(&before), Some(Op::Shot { .. })));
    }

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn paths(name: &str) -> (WorkspacePaths, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("omnicrawl-batch-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        (WorkspacePaths::new(&root), root)
    }

    /// 预演：整份脚本走完、不产生输入事件，也不截图（桌面没被动过）。
    #[test]
    fn a_dry_run_walks_the_script_without_touching_the_desktop() {
        let (paths, root) = paths("dry-run");
        let outcome = windows_batch(
            &paths,
            &arguments(json!({
                "dry_run": true,
                "steps": [
                    {"op": "click", "at": [10, 20]},
                    {"op": "repeat", "times": 3, "steps": [{"op": "wait", "ms": 1}]},
                    {"op": "type", "text": "hello"}
                ]
            })),
        )
        .expect("预演应当成功");
        let payload: Value = serde_json::from_str(&outcome.output).expect("结果是 JSON");
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["completed"], 5, "{payload}");
        assert!(payload["stopped_at"].is_null(), "{payload}");
        assert!(outcome.images.is_empty(), "预演不该截图");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 参数错误发生在动手之前：整份脚本一步都不执行。
    #[test]
    fn a_bad_step_aborts_before_any_input() {
        let (paths, root) = paths("bad-step");
        let error = windows_batch(
            &paths,
            &arguments(json!({
                "dry_run": true,
                "steps": [
                    {"op": "click", "at": [10, 20]},
                    {"op": "nope"}
                ]
            })),
        )
        .expect_err("未知 op 应当报错");
        // 错误定位到具体步骤，模型才知道改哪一条。
        assert!(error.message.contains("steps[1]"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 顶层坐标原点会传给每一步：窗口相对坐标不需要脚本重复写 coord。
    #[test]
    fn the_top_level_coord_applies_to_every_step() {
        let (paths, root) = paths("coord");
        let error = windows_batch(
            &paths,
            &arguments(json!({
                "dry_run": true,
                "coord": "client",
                "steps": [{"op": "click", "at": [5, 5]}]
            })),
        )
        .expect_err("没有窗口时窗口相对坐标不能落地");
        assert!(
            error.message.contains("没有可用的目标窗口"),
            "{}",
            error.message
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unsupported_top_level_arguments_are_named() {
        let (paths, root) = paths("top-keys");
        let error = windows_batch(
            &paths,
            &arguments(json!({"steps": [{"op": "focus"}], "speed": 2})),
        )
        .expect_err("顶层未知参数应当被拒");
        assert!(error.message.contains("speed"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 长流水只保留首尾，中间折叠成一行。
    #[test]
    fn long_note_streams_are_folded() {
        let notes: Vec<String> = (0..100).map(|index| format!("第 {index} 步")).collect();
        let folded = trimmed(&notes);
        assert!(
            folded.len() <= MAX_NOTES + 1,
            "折叠后不该更长：{}",
            folded.len()
        );
        assert!(
            folded
                .iter()
                .any(|item| item.as_str().unwrap_or_default().contains("中间省略")),
            "{folded:?}"
        );
    }

    #[test]
    fn batch_observe_controls_attachments() {
        let (paths, root) = paths("observe");
        for (mode, images) in [("none", 0), ("status", 0), ("image", 2)] {
            let out = windows_batch(
                &paths,
                &arguments(json!({"steps":[{"op":"wait","ms":1}],"observe":mode,"settle_ms":0})),
            )
            .unwrap();
            let result: Value = serde_json::from_str(&out.output).unwrap();
            assert_eq!(out.images.len(), images);
            assert_eq!(result.get("settled").is_some(), mode != "none");
            assert_eq!(result["frame_bound"], false);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// `shot` 步骤必须真的留下一张截图：结果里带 label 与 path，并作为视觉附件交出去。
    #[test]
    fn shot_steps_capture_real_frames() {
        let (paths, root) = paths("shot-steps");
        let outcome = windows_batch(
            &paths,
            &arguments(json!({
                "steps": [
                    {"op": "shot", "as": "first"},
                    {"op": "wait", "ms": 1},
                    {"op": "shot", "as": "second"}
                ]
            })),
        )
        .expect("截图脚本应当成功");
        let payload: Value = serde_json::from_str(&outcome.output).expect("结果是 JSON");
        let shots = payload["shots"].as_array().expect("shots 应是数组");
        assert_eq!(shots.len(), 2, "{payload}");
        assert_eq!(shots[0]["label"], "first");
        assert_eq!(shots[1]["label"], "second");
        assert!(
            shots[0]["path"]
                .as_str()
                .unwrap_or_default()
                .ends_with(".png"),
            "shot 应带落盘路径：{shots:?}"
        );
        assert_eq!(payload["shot_labels"], json!(["first", "second"]));
        assert_ne!(shots[0]["frame_id"], shots[1]["frame_id"]);
        assert_eq!(outcome.images.len(), 2, "每张 shot 都应附上图片");
        let _ = std::fs::remove_dir_all(&root);
    }
}
