use super::{
    super::error::ToolError,
    args,
    capture::{self, CaptureMethod, Captured},
    ffi,
    target::Target,
};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Status,
    Image,
    None,
}
impl Mode {
    pub fn read(args: &Map<String, Value>) -> Result<Self, ToolError> {
        match args.get("observe").filter(|v| !v.is_null()) {
            None => Ok(Self::Status),
            Some(Value::String(s)) => match s.as_str() {
                "none" => Ok(Self::None),
                "status" => Ok(Self::Status),
                "image" => Ok(Self::Image),
                _ => Err(ToolError::new("observe 仅支持 status、image、none。")),
            },
            _ => Err(ToolError::new("observe 必须是字符串。")),
        }
    }
}
pub fn settle_ms(a: &Map<String, Value>) -> Result<u64, ToolError> {
    Ok(args::read_bounded_int(a, "settle_ms", 2000, 0, 5000, true)? as u64)
}
fn decide_stable(samples: &[u64], elapsed: u64, quiet: u64, max: u64) -> Option<bool> {
    if elapsed > max {
        return Some(false);
    }
    if elapsed >= quiet && matches!(samples,[..,a,b] if a==b) {
        return Some(true);
    }
    (elapsed >= max).then_some(false)
}
pub fn wait_for_stable(max: u64, mut sample: impl FnMut() -> Option<u64>) -> (bool, u64) {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let mut samples = Vec::new();
    while elapsed() < max {
        let tick = Instant::now();
        let Some(hash) = sample() else {
            std::thread::sleep(Duration::from_millis(
                max.saturating_sub(elapsed()).min(200),
            ));
            break;
        };
        samples.push(hash);
        if let Some(stable) = decide_stable(&samples, elapsed(), 150, max) {
            return (stable, elapsed());
        }
        let remaining = max.saturating_sub(elapsed());
        let delay = Duration::from_millis(150).saturating_sub(tick.elapsed());
        std::thread::sleep(delay.min(Duration::from_millis(remaining)));
    }
    (false, elapsed())
}
fn foreground() -> isize {
    unsafe { ffi::GetForegroundWindow() as isize }
}
fn sample(handle: Option<isize>) -> Option<Captured> {
    let target = Target::resolve(handle.unwrap_or_else(foreground)).ok()?;
    if !target.visible || target.cloaked {
        return None;
    }
    let frame = capture::capture_window(&target, CaptureMethod::Auto).ok()?;
    (frame.source != "bitblt" || target.is_foreground()).then_some(frame)
}
pub fn settle_window(handle: Option<isize>, max: u64) -> (bool, u64) {
    wait_for_stable(max, || Some(sample(handle)?.fingerprint()))
}

pub struct Observation {
    start: Instant,
    foreground: isize,
    before: Option<Captured>,
    max: u64,
    verify: bool,
}
impl Observation {
    pub fn begin(mode: Mode, handle: Option<isize>, max: u64, verify: bool) -> Option<Self> {
        (mode != Mode::None).then(|| Self {
            start: Instant::now(),
            foreground: foreground(),
            before: if verify { sample(handle) } else { None },
            max,
            verify,
        })
    }
    pub fn finish(self, payload: &mut Value, handle: Option<isize>) {
        let mut after = None;
        let (settled, waited) = wait_for_stable(self.max, || {
            after = sample(handle);
            Some(after.as_ref()?.fingerprint())
        });
        if self.verify && self.max == 0 {
            after = sample(handle);
        }
        payload["settled"] = json!(settled);
        payload["waited_ms"] = json!(waited);
        payload["elapsed_ms"] = json!(self.start.elapsed().as_millis() as u64);
        payload["foreground_changed"] = json!(self.foreground != foreground());
        payload["screen_changed"] = Value::Null;
        payload["changed_region"] = Value::Null;
        payload["verified"] = Value::Null;
        if let (Some(a), Some(b)) = (self.before, after) {
            if a.target.handle != b.target.handle {
                payload["screen_changed"] = json!(true);
                return;
            }
            if a.source != b.source {
                return;
            }
            let d = capture::diff_frames(&a, &b);
            payload["screen_changed"] = json!(d.changed_tiles > 0);
            payload["changed_ratio"] = json!(d.changed_ratio);
            if b.source != "bitblt" || handle.is_none() {
                payload["verified"] = json!(d.changed_tiles > 0);
            }
            if let Some((l, t, r, bottom)) = d.region {
                let (x, y) = b.target.to_client(b.origin_x, b.origin_y);
                payload["changed_region"] = json!([x + l, y + t, x + r, y + bottom]);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stability_is_bounded() {
        assert_eq!(decide_stable(&[1, 1], 149, 150, 2000), None);
        assert_eq!(decide_stable(&[1, 1], 150, 150, 2000), Some(true));
        assert_eq!(decide_stable(&[1, 2, 3, 3], 550, 150, 2000), Some(true));
        assert_eq!(decide_stable(&[1, 2, 3], 2000, 150, 2000), Some(false));
        assert_eq!(wait_for_stable(0, || panic!()), (false, 0));
    }
    #[test]
    fn settle_during_loading() {
        let mut state = 0u64;
        let (settled, waited) = wait_for_stable(2000, || {
            state = (state + 1).min(5);
            Some(state)
        });
        assert!(settled && waited >= 600);
    }
    #[test]
    fn observe_modes() {
        assert_eq!(Mode::read(&Map::new()).unwrap(), Mode::Status);
        for (name, expected) in [
            ("image", Mode::Image),
            ("none", Mode::None),
            ("status", Mode::Status),
        ] {
            assert_eq!(
                Mode::read(json!({"observe":name}).as_object().unwrap()).unwrap(),
                expected
            );
        }
        assert!(Observation::begin(Mode::None, None, 100, true).is_none());
        assert!(Mode::read(json!({"observe":"invalid"}).as_object().unwrap()).is_err());
        assert!(settle_ms(json!({"settle_ms":5001}).as_object().unwrap()).is_err());
    }
}
