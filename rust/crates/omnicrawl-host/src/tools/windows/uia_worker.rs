use super::{super::error::ToolError, control, observe};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::Duration,
};

static ENABLED: AtomicBool = AtomicBool::new(true);
static WORKER: OnceLock<Mutex<Worker>> = OnceLock::new();
const SCRIPT: &str = concat!(
    include_str!("data/windows_uia_funcs.ps1"),
    "\n",
    include_str!("data/windows_uia_worker.ps1")
);
const MAX_WINDOWS: usize = 32;

pub(crate) fn configure_worker(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Relaxed) && !enabled {
        lock().reset();
    }
}
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
        && std::env::var_os("OMNICRAWL_UIA_ONESHOT").as_deref() != Some(std::ffi::OsStr::new("1"))
}
fn lock() -> std::sync::MutexGuard<'static, Worker> {
    WORKER
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct Process {
    child: Child,
    input: ChildStdin,
    lines: mpsc::Receiver<String>,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Process {
    fn start() -> Option<Self> {
        let mut child = Command::new(control::find_powershell()?)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                SCRIPT,
            ])
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let input = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let (tx, lines) = mpsc::channel();
        let p = Self {
            child,
            input,
            lines,
        };
        std::thread::Builder::new()
            .name("uia-output".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        let ready = p.lines.recv_timeout(Duration::from_secs(10)).ok()?;
        (ready.trim() == r#"{"ready":true}"#).then_some(p)
    }
    fn rpc(&mut self, id: u64, params: &Value, timeout: Duration) -> Option<Value> {
        let request = json!({"id":id,"op":params["action"],"window_handle":params["window_handle"],"params":params});
        writeln!(self.input, "{request}").ok()?;
        let line = self.lines.recv_timeout(timeout).ok()?;
        let reply: Value = serde_json::from_str(&line).ok()?;
        (reply["id"] == id && reply["ok"].is_boolean()).then_some(reply)
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Key {
    depth: u64,
    kind: String,
    automation: String,
    name: String,
    position: Option<[i64; 4]>,
}
impl Key {
    fn new(n: &Value) -> Self {
        let text = |k: &str| n[k].as_str().unwrap_or_default().to_owned();
        let automation = text("automation_id");
        let position = automation.is_empty().then(|| {
            ["left", "top", "width", "height"].map(|k| n["bounds"][k].as_i64().unwrap_or_default())
        });
        Self {
            depth: n["depth"].as_u64().unwrap_or_default(),
            kind: text("control_type"),
            automation,
            name: text("name"),
            position,
        }
    }
}
fn match_element_ids(prev: &[(u64, Key)], next: &[Key]) -> Vec<Option<u64>> {
    let mut by_key: HashMap<&Key, VecDeque<u64>> = HashMap::new();
    for (id, key) in prev {
        by_key.entry(key).or_default().push_back(*id);
    }
    let mut ids: Vec<_> = next
        .iter()
        .map(|k| by_key.get_mut(k)?.pop_front())
        .collect();
    let used: HashSet<u64> = ids.iter().flatten().copied().collect();
    let mut remaining = HashMap::new();
    for (id, k) in prev {
        if !used.contains(id) && !k.automation.is_empty() {
            remaining
                .entry((k.depth, &k.kind, &k.automation))
                .or_insert_with(VecDeque::new)
                .push_back(*id);
        }
    }
    for (id, k) in ids.iter_mut().zip(next) {
        if id.is_none() && !k.automation.is_empty() {
            *id = remaining
                .get_mut(&(k.depth, &k.kind, &k.automation))
                .and_then(VecDeque::pop_front);
        }
    }
    ids
}

fn diff(prev: &[(u64, String)], next: &[(u64, String)], max: usize) -> Option<Vec<String>> {
    let old: HashMap<_, _> = prev.iter().map(|(id, line)| (*id, line)).collect();
    let current: HashSet<_> = next.iter().map(|(id, _)| *id).collect();
    let mut lines: Vec<_> = prev
        .iter()
        .filter(|(id, _)| !current.contains(id))
        .map(|(_, line)| format!("- {line}"))
        .collect();
    for (id, line) in next {
        match old.get(id) {
            None => lines.push(format!("+ {line}")),
            Some(s) if *s != line => lines.push(format!("~ {line}")),
            _ => {}
        }
    }
    (lines.len() <= max).then_some(lines)
}

struct Tree {
    root: String,
    rev: String,
    n: u64,
    keys: Vec<(u64, Key)>,
    lines: Vec<(u64, String)>,
}
#[derive(Default)]
struct Worker {
    process: Option<Process>,
    epoch: u64,
    sequence: u64,
    next_id: u64,
    trees: HashMap<isize, Tree>,
}
impl Worker {
    fn reset(&mut self) {
        self.process = None;
        self.trees.clear();
        self.epoch += 1;
    }
    fn ensure(&mut self) -> bool {
        if self
            .process
            .as_mut()
            .is_some_and(|p| !matches!(p.child.try_wait(), Ok(None)))
        {
            self.reset();
        }
        if self.process.is_none() {
            self.process = Process::start();
        }
        self.process.is_some()
    }
    fn send(&mut self, params: &Value, timeout: Duration) -> Result<Value, ToolError> {
        self.sequence += 1;
        let Some(reply) = self
            .process
            .as_mut()
            .and_then(|p| p.rpc(self.sequence, params, timeout))
        else {
            self.reset();
            return Err(ToolError::coded(
                "UIA worker 超时或退出，旧引用失效。请先重读 tree 核对动作结果。",
                "UIA_WORKER_LOST",
                false,
            ));
        };
        if reply["ok"] != true {
            let message = reply["error"].as_str().unwrap_or("UIA 请求失败");
            if reply["stale"] == true || (!params["slot"].is_null() && message.contains("已失效"))
            {
                return Err(stale(
                    "STALE_ELEMENT",
                    self.trees
                        .get(&(params["window_handle"].as_i64().unwrap_or_default() as isize)),
                ));
            }
            return Err(ToolError::new(format!("UI 控件操作失败：{message}")));
        }
        Ok(reply["result"].clone())
    }
    fn resolve(
        &self,
        handle: isize,
        id: Option<&str>,
        rev: Option<&str>,
    ) -> Result<Option<usize>, ToolError> {
        let tree = self.trees.get(&handle);
        if rev.is_some() && rev != tree.map(|t| t.rev.as_str()) {
            return Err(stale("STALE_TREE_REV", tree));
        }
        id.map(|id| {
            tree.and_then(|t| t.keys.iter().position(|(key, _)| format!("e{key}") == id))
                .ok_or_else(|| stale("STALE_ELEMENT", tree))
        })
        .transpose()
    }
    fn render(&mut self, h: isize, params: &Value, mut result: Value) -> Value {
        let root = result["root_key"].as_str().unwrap_or_default().to_owned();
        let mut prev = self.trees.remove(&h);
        if prev.as_ref().is_some_and(|p| p.root != root) {
            self.epoch += 1;
            prev = None;
        }
        let n = prev.as_ref().map_or(1, |p| p.n + 1);
        let rev = format!("{}:{n}", self.epoch);
        let mut nodes = match result["nodes"].take() {
            Value::Array(a) => a,
            v @ Value::Object(_) => vec![v],
            _ => vec![],
        };
        let keys: Vec<_> = nodes.iter().map(Key::new).collect();
        let ids = match_element_ids(prev.as_ref().map_or(&[], |p| p.keys.as_slice()), &keys);
        let mut lines = Vec::new();
        let mut entries = Vec::new();
        for ((node, key), id) in nodes.iter_mut().zip(keys).zip(ids) {
            let id = id.unwrap_or_else(|| {
                self.next_id += 1;
                self.next_id
            });
            node["element_id"] = json!(format!("e{id}"));
            lines.push((id, control::tree_line(node)));
            entries.push((id, key));
        }
        result["nodes"] = Value::Array(nodes);
        let mut payload =
            control::render_tree(result, h, params["max_depth"].as_i64().unwrap_or_default());
        payload["rev"] = json!(rev);
        if let Some(prev) = prev.filter(|_| params["diff"] != false) {
            if let Some(delta) = diff(
                &prev.lines,
                &lines,
                params["max_results"].as_u64().unwrap_or(200) as usize,
            ) {
                payload["tree"] = json!(delta.join("\n"));
                payload["changed"] = json!(if delta.is_empty() { "none" } else { "diff" });
                payload["hint"] =
                    json!("未列出的控件没有变化，可继续使用旧 ID。需要全量树时传 diff=false。");
            }
        }
        self.trees.insert(
            h,
            Tree {
                root,
                rev,
                n,
                keys: entries,
                lines,
            },
        );
        payload
    }
}
pub fn revision(h: isize) -> Option<String> {
    lock().trees.get(&h).map(|t| t.rev.clone())
}
fn stale(code: &str, tree: Option<&Tree>) -> ToolError {
    ToolError::coded(
        format!(
            "{code}：引用已失效，请重新读取 tree。current_rev={}",
            tree.map_or("none", |t| t.rev.as_str())
        ),
        code,
        false,
    )
}

pub fn request(mut params: Value) -> Result<Value, ToolError> {
    let h = params["window_handle"].as_i64().unwrap_or_default() as isize;
    let tree = params["action"] == "tree";
    let mut w = lock();
    if !enabled() || !w.ensure() {
        if w.process.is_some() {
            w.reset();
        }
        drop(w);
        if !params["element_id"].is_null()
            || !params["tree_rev"].is_null()
            || params["explicit_diff"] == true
        {
            return Err(ToolError::new("一次性 UIA 模式不支持 element_id、tree_rev 或 diff，请按 name / automation_id 定位。"));
        }
        let depth = params["max_depth"].as_i64().unwrap_or_default();
        let result = control::oneshot(params)?;
        return Ok(if tree {
            control::render_tree(result, h, depth)
        } else {
            result
        });
    }
    let slot = w.resolve(
        h,
        params["element_id"].as_str(),
        params["tree_rev"].as_str(),
    )?;
    if let Some(slot) = slot {
        params["slot"] = json!(slot);
    }
    if tree {
        params["retain"] = json!(true);
        if w.trees.len() >= MAX_WINDOWS && !w.trees.contains_key(&h) {
            if let Some(other) = w.trees.keys().next().copied() {
                params["evict"] = json!(other);
                w.trees.remove(&other);
                w.epoch += 1;
            }
        }
    }
    let mut result = w.send(&params, Duration::from_secs(if tree { 30 } else { 10 }))?;
    if tree {
        return Ok(w.render(h, &params, result));
    }
    if slot.is_some() {
        result["element_id"] = params["element_id"].clone();
        result["rev"] = json!(w.trees[&h].rev);
    }
    Ok(result)
}

pub fn validate(handle: isize, id: &str, rev: Option<&str>) -> Result<(), ToolError> {
    let mut w = lock();
    if !enabled() || !w.ensure() {
        return Err(stale("STALE_ELEMENT", None));
    }
    w.resolve(handle, Some(id), rev).map(|_| ())
}
pub fn settle(handle: isize, max: u64) -> (bool, u64) {
    let mut w = lock();
    let start = std::time::Instant::now();
    observe::wait_for_stable(max, || {
        w.process.as_ref()?;
        let remaining = Duration::from_millis(max).checked_sub(start.elapsed())?;
        let rows = w
            .send(
                &json!({"action":"tree","window_handle":handle,"max_depth":2,"max_results":48}),
                remaining,
            )
            .ok()?;
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        rows["nodes"].hash(&mut hash);
        Some(hash.finish())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn node(id: &str, name: &str) -> Value {
        json!({"depth":1,"control_type":"button","automation_id":id,"name":name})
    }
    #[test]
    fn matches_in_order_without_recycling() {
        let a = Key::new(&node("a", "相同"));
        let b = Key::new(&node("b", "插入"));
        let prev = vec![(3, a.clone()), (5, a.clone())];
        assert_eq!(
            match_element_ids(&prev, &[a.clone(), b, a]),
            vec![Some(3), None, Some(5)]
        );
        let mut moved = node("", "未知");
        let k = Key::new(&moved);
        moved["bounds"] = json!({"top":10});
        assert_eq!(
            match_element_ids(&[(1, k)], &[Key::new(&moved)]),
            vec![None]
        );
    }
    #[test]
    fn tree_revisions_diff_and_retirement() {
        let mut w = Worker::default();
        let p = json!({"max_results":4,"diff":true});
        let original = json!({"nodes":[node("a","保存"),node("b","取消")]});
        let first = w.render(1, &p, original.clone());
        assert_eq!(first["changed"], "full");
        assert!(first["tree"].as_str().unwrap().contains("[e1]"));
        let second = w.render(1, &p, original.clone());
        assert_eq!(second["changed"], "none");
        assert_eq!(
            w.resolve(1, Some("e1"), first["rev"].as_str())
                .unwrap_err()
                .code
                .as_deref(),
            Some("STALE_TREE_REV")
        );
        let next = json!({"nodes":[node("c","新增"),node("a","另存")]});
        let third = w.render(1, &p, next.clone());
        let text = third["tree"].as_str().unwrap();
        for prefix in ["-   [e2]", "+   [e3]", "~   [e1]"] {
            assert!(text.contains(prefix), "{text}");
        }
        assert_eq!(w.resolve(1, Some("e1"), None).unwrap(), Some(1));
        assert_eq!(
            w.resolve(1, Some("e2"), None).unwrap_err().code.as_deref(),
            Some("STALE_ELEMENT")
        );
        assert_eq!(
            w.render(1, &json!({"max_results":2}), original.clone())["changed"],
            "full"
        );
        assert!(w.resolve(1, Some("e2"), None).is_err());
        w.reset();
        let new = w.render(1, &p, original);
        assert_ne!(new["rev"], first["rev"]);
        assert!(w.resolve(1, Some("e1"), None).is_err());
    }
    #[test]
    #[ignore = "需要 Windows PowerShell"]
    fn oneshot_override_disables_addresses() {
        if enabled() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["oneshot_override_disables_addresses", "--ignored"])
                .env("OMNICRAWL_UIA_ONESHOT", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let w = super::super::test_support::TestWindow::spawn("OmniCrawlUiaOnce");
        let mut params =
            json!({"action":"tree","window_handle":w.handle,"max_depth":1,"max_results":12});
        let tree = request(params.clone()).unwrap();
        assert!(tree["rev"].is_null());
        assert_eq!(tree["changed"], "full");
        params["explicit_diff"] = json!(true);
        assert!(request(params).unwrap_err().message.contains("一次性"));
        assert!(
            request(json!({"action":"invoke","window_handle":w.handle,"element_id":"e1"}))
                .unwrap_err()
                .message
                .contains("automation_id")
        );
    }
    #[test]
    #[ignore = "需要 Windows UI Automation"]
    fn worker_roundtrip_restart_and_oneshot() {
        use super::super::{batch_plan, batch_run};
        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let script = r#"
            Add-Type -AssemblyName PresentationFramework
            $w = New-Object Windows.Window
            $w.ShowActivated = $false
            $w.Title = 'OmniCrawl UIA Test'
            $w.Width = 300
            $w.Height = 150
            $p = New-Object Windows.Controls.StackPanel
            foreach ($label in @('保存','关闭测试')) {
                $btn = New-Object Windows.Controls.Button
                $btn.Content = $label
                $btn.Add_Click({[Console]::WriteLine('clicked')})
                [void]$p.Children.Add($btn)
            }
            $w.Content = $p
            $w.Add_ContentRendered({[Console]::WriteLine(([Windows.Interop.WindowInteropHelper]::new($w)).Handle.ToInt64())})
            $timer=New-Object Windows.Threading.DispatcherTimer
            $timer.Interval=[TimeSpan]::FromSeconds(25)
            $timer.Add_Tick({$w.Close()})
            $timer.Start()
            [void]$w.ShowDialog()
        "#;
        let mut fixture = Fixture(
            Command::new(control::find_powershell().unwrap())
                .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
                .creation_flags(0x08000000)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut lines = BufReader::new(fixture.0.stdout.take().unwrap()).lines();
        let handle = lines.next().unwrap().unwrap().parse::<isize>().unwrap();
        let params = json!({"action":"tree","window_handle":handle,"max_depth":2,"max_results":30,"diff":true});
        let first = request(params.clone()).unwrap();
        assert!(first["rev"].is_string(), "{first}");
        let ids = |tree: &Value| {
            tree["tree"]
                .as_str()
                .unwrap()
                .lines()
                .filter(|line| {
                    line.contains("[invoke]")
                        && (line.contains("保存") || line.contains("关闭测试"))
                })
                .map(|line| {
                    line.trim_start()
                        .split(']')
                        .next()
                        .unwrap()
                        .trim_start_matches('[')
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        let targets = ids(&first);
        assert_eq!(targets.len(), 2, "{first}");
        for id in &targets {
            request(json!({"action":"invoke","window_handle":handle,"element_id":id,"tree_rev":first["rev"]})).unwrap();
        }
        assert!(settle(handle, 2000).0);
        assert_eq!(revision(handle).unwrap(), first["rev"]);
        for _ in 0..2 {
            assert_eq!(lines.next().unwrap().unwrap(), "clicked");
        }
        let _ = request(params.clone()).unwrap();
        let start = std::time::Instant::now();
        for _ in 0..20 {
            let snapshot = request(params.clone()).unwrap();
            assert_eq!(snapshot["changed"], "none", "{snapshot}");
        }
        eprintln!("UIA 20 trees {:?}", start.elapsed());
        let args = json!({"window_handle":handle,"steps":[{"op":"invoke","element_id":targets[0]},{"op":"shot"},{"op":"invoke","element_id":targets[1]}]});
        let mut plan = batch_plan::parse(args.as_object().unwrap()).unwrap();
        batch_run::prepare(&mut plan.steps, &mut None, false).unwrap();
        let mut refresh = |_: &str, _: Option<isize>| {
            request(json!({"action":"tree","window_handle":handle,"max_depth":0,"max_results":1}))
        };
        let report = batch_run::run_with_shot_capture(&plan, Some(&mut refresh), None).unwrap();
        assert_eq!(report.stopped_at, Some(4));
        assert_eq!(report.completed, 3);
        assert_eq!(report.stale.unwrap().1, revision(handle));
        assert_eq!(lines.next().unwrap().unwrap(), "clicked");
        {
            let mut w = lock();
            let p = w.process.as_mut().unwrap();
            p.child.kill().unwrap();
            p.child.wait().unwrap();
        }
        let second = request(params.clone()).unwrap();
        assert_eq!(second["changed"], "full");
        assert_ne!(second["rev"], first["rev"]);
        let mut worker = lock();
        let epoch = worker.epoch;
        let timeout = worker.send(&params, Duration::ZERO).unwrap_err();
        assert_eq!(timeout.code.as_deref(), Some("UIA_WORKER_LOST"));
        assert!(worker.epoch > epoch && worker.trees.is_empty());
        drop(worker);
        assert_eq!(request(params.clone()).unwrap()["changed"], "full");
        assert!(control::oneshot(params).unwrap()["nodes"].is_array());
        assert!(validate(handle, &targets[0], None).is_err());
    }
}
