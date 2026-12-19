use super::{super::error::ToolError, ffi, target::Target, window};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock, Mutex,
    },
    time::Instant,
};

#[derive(PartialEq, Debug, Clone)]
pub struct Geometry {
    handle: isize,
    pid: u32,
    rect: [i64; 4],
    client: [i64; 4],
    dpi: [u32; 2],
    monitor: [i64; 4],
}
impl Geometry {
    pub fn recheck(&self, foreground: bool) -> Result<(), ToolError> {
        let t = Target::resolve(self.handle).map_err(|_| stale())?;
        if (foreground && !t.is_foreground()) || *self != Self::of(&t) || t.cloaked || t.minimized {
            return Err(stale());
        }
        Ok(())
    }
    fn of(t: &Target) -> Self {
        Self {
            handle: t.handle,
            pid: t.process_id,
            rect: [t.window_left, t.window_top, t.window_right, t.window_bottom],
            client: [t.client_left, t.client_top, t.client_width, t.client_height],
            dpi: [t.dpi, t.monitor_dpi],
            monitor: t.monitor_bounds,
        }
    }
}
struct Record {
    id: String,
    geometry: Option<Geometry>,
    desktop: Option<(i64, i64, i64, i64)>,
    captured_at: Instant,
}
static LATEST: LazyLock<Mutex<HashMap<isize, Record>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

pub fn register(payload: &mut Value, target: Option<&Target>, hash: u64) {
    let bounds = &payload["source_bounds"];
    let left = bounds["left"].as_i64().unwrap_or_default();
    let top = bounds["top"].as_i64().unwrap_or_default();
    let scale = ["width", "height"]
        .map(|k| payload["image"][k].as_f64().unwrap() / bounds[k].as_f64().unwrap());
    let offset = target.map(|t| [t.client_left - left, t.client_top - top]);
    let dpi = target.map(|t| t.monitor_dpi);
    let handle = target.map(|t| t.handle);
    let mut frames = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    let id = format!("f-{}-{hash:016x}", NEXT.fetch_add(1, Ordering::Relaxed));
    if frames.len() >= 256 && !frames.contains_key(&handle.unwrap_or_default()) {
        if let Some(oldest) = frames
            .iter()
            .min_by_key(|(_, r)| r.captured_at)
            .map(|(&k, _)| k)
        {
            frames.remove(&oldest);
        }
    }
    frames.insert(
        handle.unwrap_or_default(),
        Record {
            id: id.clone(),
            geometry: target.map(Geometry::of),
            desktop: target.is_none().then(super::input::virtual_desktop_metrics),
            captured_at: Instant::now(),
        },
    );
    drop(frames);
    payload["frame_id"] = json!(id);
    payload["window_handle"] = json!(handle.map(window::format_window_handle));
    payload["client_offset"] = json!(offset);
    payload["dpi"] = json!(dpi);
    payload["scale"] = json!(scale);
    payload["mapping"] = json!({"space":if target.is_some(){"window"}else{"screen"},"origin":[left,top],"scale":scale,"client_offset":offset,"dpi":dpi,"monitor_bounds":target.map(|t|t.monitor_bounds)});
}

pub fn stale() -> ToolError {
    ToolError::coded(
        "STALE_FRAME：截图已过期，目标窗口可能已移动或缩放，请重新截图。",
        "STALE_FRAME",
        false,
    )
}
pub fn check(
    args: &Map<String, Value>,
    handle: Option<isize>,
) -> Result<Option<Geometry>, ToolError> {
    let Some(id) = args.get("frame_id").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let id = id.as_str().ok_or_else(stale)?;
    let foreground = unsafe { ffi::GetForegroundWindow() } as isize;
    let key = handle.unwrap_or(foreground);
    let frames = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    if handle.is_none() {
        if let Some(screen) = frames.get(&0).filter(|r| r.id == id) {
            validate_desktop(screen, super::input::virtual_desktop_metrics())?;
            return Ok(None);
        }
    }
    let r = frames.get(&key).filter(|r| r.id == id).ok_or_else(stale)?;
    let t = Target::resolve(key).map_err(|_| stale())?;
    validate(r, &t)?;
    Ok(r.geometry.clone())
}
fn validate_desktop(record: &Record, bounds: (i64, i64, i64, i64)) -> Result<(), ToolError> {
    if record.desktop != Some(bounds) {
        return Err(stale());
    }
    Ok(())
}
fn validate(r: &Record, t: &Target) -> Result<(), ToolError> {
    if r.geometry.as_ref() != Some(&Geometry::of(t)) || t.minimized || t.cloaked {
        return Err(stale());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_frame_expires_when_bounds_change() {
        let bounds = (-1920, 0, 3840, 1080);
        let record = Record {
            id: String::new(),
            geometry: None,
            desktop: Some(bounds),
            captured_at: Instant::now(),
        };
        assert!(validate_desktop(&record, bounds).is_ok());
        assert!(validate_desktop(&record, (0, 0, 3840, 1080)).is_err());
        assert!(validate_desktop(&record, (-1920, 0, 3840, 1200)).is_err());
    }

    #[test]
    fn input_frame_geometry_and_mapping() {
        let mut t = super::super::capture::tests::sample_target();
        for dpi in [96, 144, 192] {
            t.monitor_dpi = dpi;
            let mut p = json!({"source_bounds":{"width":800,"height":500,"left":100,"top":200},"image":{"width":400,"height":250}});
            register(&mut p, Some(&t), 1);
            assert_eq!(p["mapping"]["scale"], json!([0.5, 0.5]));
            assert_eq!(p["client_offset"], json!([8, 31]));
            assert_eq!(p["dpi"], dpi);
            let r = Record {
                id: String::new(),
                geometry: Some(Geometry::of(&t)),
                desktop: None,
                captured_at: Instant::now(),
            };
            validate(&r, &t).unwrap();
            let mut moved = t.clone();
            moved.window_left += 1;
            assert!(validate(&r, &moved)
                .unwrap_err()
                .message
                .contains("STALE_FRAME"));
            moved = t.clone();
            moved.monitor_dpi += 1;
            assert!(validate(&r, &moved).is_err());
            moved = t.clone();
            moved.client_top += 1;
            assert!(validate(&r, &moved).is_err());
        }
        assert!(check(&Map::new(), None).unwrap().is_none());
    }
}
