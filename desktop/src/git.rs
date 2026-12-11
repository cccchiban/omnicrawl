//! Git 变更：右侧面板的数据与动作。
//!
//! 读：一条 `status --porcelain=v2` 拿全分支、同步差和改动清单；`+N −M` 的行数统计和
//! 分支表当成第二步，慢也不挡清单先出来。写：暂存、提交、切换分支、拉取、推送、
//! 获取、储藏——全部交给后台线程跑，界面这一帧不等 git（push 可能几秒，commit 钩子更久）。
//!
//! 写操作一律带 `GIT_TERMINAL_PROMPT=0`：要密码就当场失败报错，而不是让窗口挂在那里
//! 等一个看不见的输入提示。

use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use cpui::Waker;

/// 读缓存的寿命：改完文件两秒内面板就能跟上。
const TTL: Duration = Duration::from_secs(2);

/// 行数统计的寿命：`diff --shortstat` 要把每个改动文件都读一遍，比 `status` 贵得多，
/// 不能跟着两秒一次跑。改动集合变了会立刻重算，没变就沿用旧数字。
const STAT_TTL: Duration = Duration::from_secs(10);

/// 一行的状态字母，配色交给界面（和 VS Code 一样：一个字母 + 一种颜色）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

impl Mark {
    pub fn letter(self) -> &'static str {
        match self {
            Mark::Modified => "M",
            Mark::Added => "A",
            Mark::Deleted => "D",
            Mark::Renamed => "R",
            Mark::Untracked => "U",
            Mark::Conflict => "!",
        }
    }
}

/// 一个改动文件：展示要「状态字母 + 名字」，操作要完整路径。
#[derive(Clone, Debug)]
pub struct Change {
    pub mark: Mark,
    pub name: String,
    /// 仓库内相对路径（git 命令直接吃这个）；目录树也是按它的 `/` 一层层分的。
    pub path: String,
    /// 已进索引：清单按它分成「已暂存的更改」和「更改」两组。
    pub staged: bool,
}

/// 一次 `git status` 的结果。
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// 当前分支；游离头和未出生分支由 git 自己给的短语，原样显示。
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    /// 已跟踪的改动（`staged` 区分是否已暂存）。
    pub changes: Vec<Change>,
    /// 未跟踪的文件，单独一块——和图里的「未跟踪的文件」一致。
    pub untracked: Vec<Change>,
    pub insertions: u32,
    pub deletions: u32,
    /// 本地分支名（切换分支的下拉用）。
    pub branches: Vec<String>,
}

impl Status {
    pub fn total(&self) -> usize {
        self.changes.len() + self.untracked.len()
    }

    /// 已暂存的条数：提交按钮上的数字就是它。
    pub fn staged(&self) -> usize {
        self.changes.iter().filter(|change| change.staged).count()
    }
}

/// 面板里能做的动作。每个动作对应一到几条 git 命令，跑完自动重读状态。
#[derive(Clone)]
pub enum Job {
    /// `git add -- <paths>`
    Stage(Vec<String>),
    /// `git restore --staged -- <paths>`
    Unstage(Vec<String>),
    /// `git add -A`
    StageAll,
    /// `git restore --staged .`
    UnstageAll,
    /// 提交；`stage_all` 表示手上没暂存、一键全提。
    Commit {
        message: String,
        push: bool,
        stage_all: bool,
    },
    /// `git stash push -u`
    Stash,
    Pull,
    Push,
    Fetch,
    /// 切到某个本地分支（工作区有冲突时 git 自己会拒绝）。
    Checkout(String),
}

/// 面板状态：开关、缓存、后台任务、最近一条提示。
pub struct Panel {
    pub open: bool,
    status: Option<Status>,
    error: Option<String>,
    /// 上一次真正跑命令的时间；`None` 表示还没查过（打开时立刻查）。
    at: Option<Instant>,
    /// 提交信息草稿。
    message: String,
    /// 清单树里选中的那一行（目录 / 文件的 key）。
    ///
    /// cpui 的树是无状态的：展开状态它自己记在 id 上，选中的值得由调用方攥着。刷新
    /// （每两秒一份新的 `Status`）不清它——同一个文件重画之后还是那一个，不用重点。
    selected: Option<String>,
    /// 后台任务的结果通道：有值就表示还有一条命令在路上。
    rx: Option<Receiver<Result<String, String>>>,
    /// 后台读状态的通道：`git status` 在大仓库要两百毫秒，不能占着 UI 线程。
    read_rx: Option<Receiver<Result<Status, String>>>,
    /// 后台统计行数的通道：第二步，清单先画出来，`+N −M` 晚一帧补上。
    stat_rx: Option<Receiver<(u32, u32)>>,
    /// 当前这组增删行数对应的改动指纹：指纹没变就沿用，不再跑 diff。
    stat_key: Option<u64>,
    stat_at: Option<Instant>,
    /// 本地分支表：打开面板、切完分支、手动刷新时才重读。
    branches: Vec<String>,
    branches_rx: Option<Receiver<Vec<String>>>,
    branches_at: Option<Instant>,
    /// 最近一条提示：(是否成功, 文本)。
    notice: Option<(bool, String)>,
    /// 这一条命令是提交：成功后把输入框清空，失败则留着好改。
    clear_message: bool,
    /// 界面唤醒器：后台读到东西 / 命令跑完，主动要一帧。
    ///
    /// 这程序空闲时一帧都不画，面板里的数据是后台线程送回来的——不叫醒界面，
    /// 结果就得等用户动一下鼠标才画上去（看起来就像「面板打不开」）。
    waker: Option<Waker>,
}

impl Panel {
    pub fn new() -> Panel {
        Panel {
            open: false,
            status: None,
            error: None,
            at: None,
            message: String::new(),
            selected: None,
            rx: None,
            read_rx: None,
            stat_rx: None,
            stat_key: None,
            stat_at: None,
            branches: Vec::new(),
            branches_rx: None,
            branches_at: None,
            notice: None,
            clear_message: false,
            waker: None,
        }
    }

    /// 每帧登记唤醒器（`app` 每帧传一份新的进来，克隆就是一次 `Arc` 自增）。
    pub fn attach_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    /// 交给后台线程用：结果到了叫醒界面，别让面板干等鼠标动作。
    fn waker(&self) -> Option<Waker> {
        self.waker.clone()
    }

    pub fn status(&self) -> Option<&Status> {
        self.status.as_ref()
    }

    /// 一帧要用的三样一起借出来：错误、清单、树上选中的那一行。
    ///
    /// 拆成 `error()` / `status()` / `selected_mut()` 三次调用过不了借用检查——树要把
    /// 选中项借成 `&mut`，清单同时还得读着。
    pub fn view(&mut self) -> (Option<&str>, Option<&Status>, &mut Option<String>) {
        (
            self.error.as_deref(),
            self.status.as_ref(),
            &mut self.selected,
        )
    }

    pub fn notice(&self) -> Option<(bool, &str)> {
        self.notice.as_ref().map(|(ok, text)| (*ok, text.as_str()))
    }

    pub fn message_mut(&mut self) -> &mut String {
        &mut self.message
    }

    /// 只读的提交信息：画完输入框后要按当前内容发命令。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 是否有命令还在跑：有的话按钮全部按下去也排队，不再发第二条。
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }

    /// 开关面板：重新打开时丢掉时间戳，先把最新状态跑回来再画。
    pub fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.at = None;
            self.branches_at = None;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// 每帧调一次：开着、没在读、缓存又过期了，就丢一条读命令去后台。
    pub fn tick(&mut self, workspace: &str) {
        if !self.open {
            return;
        }
        // 状态：两秒一次；上一条还没回来就先不发，免得后台堆一串。
        if self.read_rx.is_none()
            && !self.busy()
            && self.at.map(|at| at.elapsed() >= TTL).unwrap_or(true)
        {
            self.at = Some(Instant::now());
            let (tx, rx) = mpsc::channel();
            let workspace = workspace.to_string();
            let waker = self.waker();
            std::thread::spawn(move || {
                let _ = tx.send(read(&workspace));
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
            self.read_rx = Some(rx);
        }
        // 分支表：几十毫秒，但分支不会自己冒出来，没必要两秒问一次。
        if self.branches_rx.is_none() && self.branches_at.is_none() {
            self.branches_at = Some(Instant::now());
            let (tx, rx) = mpsc::channel();
            let workspace = workspace.to_string();
            let waker = self.waker();
            std::thread::spawn(move || {
                let _ = tx.send(read_branches(&workspace));
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
            self.branches_rx = Some(rx);
        }
    }

    /// 让下一次 `tick` 立刻重读（点刷新、切完分支、提交完都用它）。
    pub fn invalidate(&mut self) {
        self.at = None;
        self.stat_at = None;
        self.branches_at = None;
    }

    /// 把一条命令丢给后台线程。上一件没做完就忽略这一次点击。
    pub fn start(&mut self, workspace: &str, job: Job) {
        if self.busy() {
            return;
        }
        self.notice = None;
        self.clear_message = matches!(&job, Job::Commit { .. });
        let (tx, rx) = mpsc::channel();
        let workspace = workspace.to_string();
        let waker = self.waker();
        std::thread::spawn(move || {
            let _ = tx.send(perform(&workspace, &job));
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        self.rx = Some(rx);
    }

    /// 每帧调一次：后台读状态 / 统计行数 / 分支表 / 写命令落地了就把结果收进来。
    pub fn poll(&mut self, workspace: &str) {
        // 读状态：成功换新、失败留旧（仓库临时被锁住时不必把面板清空）。
        let read_done = match self.read_rx.as_ref() {
            None => None,
            Some(rx) => match rx.try_recv() {
                Ok(result) => Some(Some(result)),
                Err(TryRecvError::Empty) => None,
                // 线程没了也没给结果：把通道丢掉，下一帧会再发一条。
                Err(TryRecvError::Disconnected) => Some(None),
            },
        };
        match read_done {
            Some(Some(Ok(status))) => self.accept(status, workspace),
            Some(Some(Err(err))) => {
                self.read_rx = None;
                self.status = None;
                self.error = Some(err);
            }
            Some(None) => self.read_rx = None,
            None => {}
        }

        // 行数统计：只认得上一次那份改动，指纹对不上就丢掉（下一帧已经又发起一条）。
        let stat_done = match self.stat_rx.as_ref() {
            None => None,
            Some(rx) => match rx.try_recv() {
                Ok(numbers) => Some(Some(numbers)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(None),
            },
        };
        match stat_done {
            Some(Some((insertions, deletions))) => {
                self.stat_rx = None;
                if let Some(status) = self.status.as_mut() {
                    if self.stat_key == Some(fingerprint(status)) {
                        status.insertions = insertions;
                        status.deletions = deletions;
                    }
                }
            }
            Some(None) => self.stat_rx = None,
            None => {}
        }

        // 分支表：可能先于状态回来，先存着，等清单到了再贴上去。
        let branches_done = match self.branches_rx.as_ref() {
            None => None,
            Some(rx) => match rx.try_recv() {
                Ok(list) => Some(Some(list)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(None),
            },
        };
        match branches_done {
            Some(Some(list)) => {
                self.branches_rx = None;
                self.branches = list;
                if let Some(status) = self.status.as_mut() {
                    status.branches = self.branches.clone();
                }
            }
            Some(None) => self.branches_rx = None,
            None => {}
        }

        let done = match self.rx.as_ref() {
            None => return,
            Some(rx) => match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("后台任务异常退出".to_string())),
            },
        };
        if let Some(result) = done {
            self.rx = None;
            // 状态可能变了（提交、切分支都改 HEAD），下一帧强制重读。
            self.at = None;
            // 切分支会换掉分支表，顺手让它也重读一次。
            self.branches_at = None;
            // 提交成功就把输入框清掉；失败留着，改完再点一次。
            if result.is_ok() && self.clear_message {
                self.message.clear();
            }
            self.clear_message = false;
            self.notice = Some(match result {
                Ok(text) => (true, summarize(&text, true)),
                Err(text) => (false, summarize(&text, false)),
            });
        }
    }

    /// 收下一次 `git status`：清单马上用上，`+N −M` 交给第二步慢慢补。
    fn accept(&mut self, mut status: Status, workspace: &str) {
        self.read_rx = None;
        self.error = None;
        if status.branches.is_empty() {
            status.branches = self.branches.clone();
        }
        let key = fingerprint(&status);
        let same = self.stat_key == Some(key);
        if same {
            // 改动集合没动：直接沿用上一次的行数，省掉一条 `diff --shortstat`。
            if let Some(old) = self.status.as_ref() {
                status.insertions = old.insertions;
                status.deletions = old.deletions;
            }
        } else if status.changes.is_empty() {
            // 没有已跟踪的改动就是 0，不用问 git。
            self.stat_key = Some(key);
            self.stat_at = Some(Instant::now());
        } else {
            // 改动集合换了：手上那条统计已经是旧账，丢掉，重新发一条。
            self.stat_rx = None;
        }
        let stale = self
            .stat_at
            .map(|at| at.elapsed() >= STAT_TTL)
            .unwrap_or(true);
        let need_stat = !status.changes.is_empty() && (!same || stale) && self.stat_rx.is_none();
        self.status = Some(status);
        if need_stat {
            self.spawn_stat(workspace, key);
        }
    }

    /// 丢一条行数统计去后台：认领指纹，回来时对得上才写进状态。
    fn spawn_stat(&mut self, workspace: &str, key: u64) {
        self.stat_key = Some(key);
        self.stat_at = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        let workspace = workspace.to_string();
        let waker = self.waker();
        std::thread::spawn(move || {
            let _ = tx.send(read_stat(&workspace));
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        self.stat_rx = Some(rx);
    }

    /// 出图用：直接塞一份现成的状态（快照路径没有内核，更没有仓库）。
    pub fn preview(status: Status) -> Panel {
        Panel {
            open: true,
            branches: status.branches.clone(),
            status: Some(status),
            error: None,
            at: Some(Instant::now()),
            message: String::new(),
            selected: None,
            rx: None,
            read_rx: None,
            stat_rx: None,
            stat_key: None,
            stat_at: Some(Instant::now()),
            branches_rx: None,
            branches_at: Some(Instant::now()),
            notice: None,
            clear_message: false,
            waker: None,
        }
    }
}

/// 读一个工作区的 git 状态。
///
/// 只发一条 `git status --porcelain=v2 --branch`：分支、领先/落后、已跟踪改动、未跟踪
/// 文件全在里面。从前这里是 `status` + `diff --shortstat` + `for-each-ref` 三条串行，
/// 而 Windows 上 git 每次启动就要七八十毫秒，光起进程就占了大头。
pub fn read(workspace: &str) -> Result<Status, String> {
    if !Path::new(workspace).is_dir() {
        return Err(format!("工作区不存在：{workspace}"));
    }
    // `core.quotepath=false`：文件名里的中文原样输出，不然这里是 `\346\226\207` 一串转义。
    let text = run(
        workspace,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=all",
        ],
    )?;
    Ok(parse_status(&text))
}

/// 统计已跟踪改动的增删行数：要把每个改动文件的内容都读一遍，比 `status` 贵，
/// 所以只当第二步跑，改动集合没变就沿用旧数字。
fn read_stat(workspace: &str) -> (u32, u32) {
    // 仓库还没有第一个提交时 HEAD 不存在，这里查不到就算了。
    let text = run(workspace, &["diff", "--shortstat", "HEAD"]).unwrap_or_default();
    parse_shortstat(&text)
}

/// 本地分支名（切换分支的下拉用）。refname 短名直接拿去当 `checkout` 参数。
fn read_branches(workspace: &str) -> Vec<String> {
    run(
        workspace,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .unwrap_or_default()
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .map(str::to_string)
    .collect()
}

/// 解析 `--porcelain=v2 --branch` 的输出。
fn parse_status(text: &str) -> Status {
    let mut status = Status {
        branch: "—".to_string(),
        ..Status::default()
    };
    for line in text.lines() {
        // 头信息：`# branch.head main` / `# branch.ab +31 -0`。
        if let Some(head) = line.strip_prefix("# branch.head ") {
            status.branch = if head.starts_with("(detached)") {
                // 和 v1 的措辞对齐：游离头就显示这句。
                "HEAD (no branch)".to_string()
            } else {
                head.trim().to_string()
            };
            continue;
        }
        if let Some(ab) = line.strip_prefix("# branch.ab ") {
            for part in ab.split_whitespace() {
                if let Some(value) = part.strip_prefix('+') {
                    status.ahead = value.parse().unwrap_or(0);
                }
                if let Some(value) = part.strip_prefix('-') {
                    status.behind = value.parse().unwrap_or(0);
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        // `1 XY … path` / `2 XY … path<TAB>原路径` / `u XY … path` / `? path`。
        let fields = match line.as_bytes().first() {
            Some(b'1') => 8,
            Some(b'2') => 9,
            Some(b'u') => 10,
            Some(b'?') => {
                if let Some(path) = line.get(2..) {
                    let path = slashed(path);
                    status.untracked.push(Change {
                        mark: Mark::Untracked,
                        name: name_of(&path),
                        path,
                        staged: false,
                    });
                }
                continue;
            }
            _ => continue,
        };
        let Some((mark, staged, path)) = entry(line, fields) else {
            continue;
        };
        let path = slashed(path);
        let change = Change {
            mark,
            name: name_of(&path),
            path,
            staged,
        };
        if mark == Mark::Untracked {
            status.untracked.push(change);
        } else {
            status.changes.push(change);
        }
    }
    status
}

/// 拆一条 `1` / `2` / `u` 记录：跳过前 `fields` 个字段，剩下的是路径。
///
/// v2 用 `.` 表示「这一位没变化」，第一位有点就是已暂存。
fn entry(line: &str, fields: usize) -> Option<(Mark, bool, &str)> {
    let mut rest = line;
    let mut code = "";
    for index in 0..fields {
        let (field, tail) = rest.split_once(' ')?;
        if index == 1 {
            code = field;
        }
        rest = tail;
    }
    // 改名记录是 `新路径<TAB>旧路径`，箭头前面那个才是现在的名字。
    let path = rest.trim_start().split('\t').next().unwrap_or(rest);
    if path.is_empty() {
        return None;
    }
    let (mark, path) = classify(code, path);
    let staged = code.as_bytes().first().is_some_and(|byte| *byte != b'.');
    Some((mark, staged, path))
}

/// 一组改动的指纹：只认「哪些文件、什么状态」，用来判断行数统计还能不能沿用。
fn fingerprint(status: &Status) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    for change in &status.changes {
        change.path.hash(&mut hasher);
        change.mark.letter().hash(&mut hasher);
        change.staged.hash(&mut hasher);
    }
    hasher.finish()
}

/// 跑一条会改动仓库的命令。成功给出 git 自己的输出（可能为空），失败给出 stderr。
fn perform(workspace: &str, job: &Job) -> Result<String, String> {
    let mut log = String::new();
    match job {
        Job::Stage(paths) => {
            let (ok, text) = exec(workspace, &with_paths(&["add"], paths));
            return finish(ok, text, log);
        }
        Job::Unstage(paths) => {
            let (ok, text) = exec(workspace, &with_paths(&["restore", "--staged"], paths));
            return finish(ok, text, log);
        }
        Job::StageAll => {
            let (ok, text) = exec(workspace, &strs(&["add", "-A"]));
            return finish(ok, text, log);
        }
        Job::UnstageAll => {
            let (ok, text) = exec(workspace, &strs(&["restore", "--staged", "."]));
            return finish(ok, text, log);
        }
        Job::Stash => {
            let (ok, text) = exec(workspace, &strs(&["stash", "push", "-u"]));
            return finish(ok, text, log);
        }
        Job::Pull => {
            let (ok, text) = exec(workspace, &strs(&["pull"]));
            return finish(ok, text, log);
        }
        Job::Push => {
            let (ok, text) = exec(workspace, &strs(&["push"]));
            return finish(ok, text, log);
        }
        Job::Fetch => {
            let (ok, text) = exec(workspace, &strs(&["fetch"]));
            return finish(ok, text, log);
        }
        Job::Checkout(branch) => {
            let (ok, text) = exec(workspace, &strs(&["checkout", branch.as_str()]));
            return finish(ok, text, log);
        }
        Job::Commit {
            message,
            push,
            stage_all,
        } => {
            let message = message.trim();
            if message.is_empty() {
                return Err("提交信息不能为空".to_string());
            }
            if *stage_all {
                let (ok, text) = exec(workspace, &strs(&["add", "-A"]));
                if !ok {
                    return Err(text);
                }
            }
            let (ok, text) = exec(workspace, &strs(&["commit", "-m", message]));
            if !ok {
                return Err(text);
            }
            log = text;
            if *push {
                let (ok, text) = exec(workspace, &strs(&["push"]));
                if !ok {
                    return Err(format!("提交成功，推送失败：{text}"));
                }
                log = format!("{log}\n{text}");
            }
        }
    }
    Ok(log)
}

fn finish(ok: bool, text: String, log: String) -> Result<String, String> {
    if ok {
        Ok(if text.is_empty() { log } else { text })
    } else {
        Err(text)
    }
}

/// 把 git 的输出压成一行：面板只有两百多像素，多行结果留第一句就够了。
fn summarize(text: &str, ok: bool) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(if ok { "完成" } else { "git 失败了" });
    line.to_string()
}

/// 两位状态码 → 字母记号；改名取箭头右边的新名字（v1 的 `old -> new`）。
fn classify<'a>(code: &str, path: &'a str) -> (Mark, &'a str) {
    let bytes = code.as_bytes();
    let x = bytes.first().copied().unwrap_or(b' ') as char;
    let y = bytes.get(1).copied().unwrap_or(b' ') as char;
    let mark = match (x, y) {
        ('?', '?') => Mark::Untracked,
        // 冲突的七种组合（`UU` / `AA` / `DD` / `AU` / `UA` / `DU` / `UD`）统一一个记号。
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => Mark::Conflict,
        (_, 'D') | ('D', _) => Mark::Deleted,
        ('A', _) => Mark::Added,
        ('R', _) | ('C', _) => Mark::Renamed,
        _ => Mark::Modified,
    };
    let path = path.rsplit(" -> ").next().unwrap_or(path);
    (mark, path)
}

/// 路径统一成 `/` 分隔：Windows 上偶尔会冒出反斜杠，目录树按 `/` 分层才分得对。
///
/// `git add -- <路径>` 本身两种斜杠都认，所以这里只管显示与分层的口径。
fn slashed(path: &str) -> String {
    path.replace('\\', "/")
}

/// `panel/omnicrawl.ico` → `omnicrawl.ico`：树上那一行显示的文件名。
fn name_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// ` 3 files changed, 3187 insertions(+), 524 deletions(-)` → (3187, 524)。
fn parse_shortstat(text: &str) -> (u32, u32) {
    let mut insertions = 0;
    let mut deletions = 0;
    for part in text.split(',') {
        let part = part.trim();
        let head = part.split_whitespace().next().unwrap_or("");
        let count = head.parse::<u32>().unwrap_or(0);
        if part.contains("insertion") {
            insertions = count;
        } else if part.contains("deletion") {
            deletions = count;
        }
    }
    (insertions, deletions)
}

fn strs(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

/// `add` + `--` + 每个路径：路径要排在 `--` 后面，文件名带 `-r` 之类才不会被当成选项。
fn with_paths(prefix: &[&str], paths: &[String]) -> Vec<String> {
    let mut args = strs(prefix);
    args.push("--".to_string());
    args.extend(paths.iter().cloned());
    args
}

/// 跑一条 git 命令，返回 stdout；非零状态把 stderr 原样交回去当报错（读命令用）。
fn run(workspace: &str, args: &[&str]) -> Result<String, String> {
    let output = command(workspace, &strs(args))
        .output()
        .map_err(|err| format!("跑不了 git：{err}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "git 返回了非零状态".to_string()
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 跑一条命令，成功与否都交回文本（写命令用：git 的进度和提示常常写在 stderr）。
fn exec(workspace: &str, args: &[String]) -> (bool, String) {
    match command(workspace, args).output() {
        Ok(output) => {
            let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let text = if out.is_empty() { err } else { out };
            (output.status.success(), text)
        }
        Err(err) => (false, format!("跑不了 git：{err}")),
    }
}

fn command(workspace: &str, args: &[String]) -> Command {
    let mut command = Command::new(git_program());
    command.arg("-C").arg(workspace).args(args);
    // 要账号密码时立刻失败：面板没有地方让人输，等下去就是卡死。
    command.env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(windows)]
    hide_console(&mut command);
    command
}

/// 不给子进程开控制台窗口。
///
/// 发布构建是 GUI 子系统、手上没有控制台，这时每起一个 `git`，Windows 都会替它新建
/// 一个黑框——侧栏每次刷新都跑 git，就是满屏闪。`CREATE_NO_WINDOW` 让子进程拿一个
/// 不可见的控制台，窗口不出现，`stdout`/`stderr` 管道照常。
#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

/// git 本体：优先用 `<prefix>/bin/git.exe`。
///
/// PATH 上那个 `cmd\git.exe` 只是个四十来 KB 的转发壳，找到真身再交给它，
/// 每跑一条命令能省三十毫秒——面板两秒一条，值得。
fn git_program() -> &'static str {
    use std::sync::OnceLock;
    static GIT: OnceLock<String> = OnceLock::new();
    GIT.get_or_init(|| {
        #[cfg(windows)]
        if let Some(exe) = real_git() {
            return exe;
        }
        "git".to_string()
    })
}

/// `git --exec-path` 是 `<prefix>/libexec/git-core`，真身在同级的 `bin/git.exe`。
#[cfg(windows)]
fn real_git() -> Option<String> {
    // 这一下也藏在启动路径上（第一次跑 git 才探路），漏了标志同样是开局闪一下黑框。
    let mut probe = Command::new("git");
    probe.arg("--exec-path");
    hide_console(&mut probe);
    let output = probe.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let core = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if core.is_empty() {
        return None;
    }
    let exe = Path::new(&core)
        .join("..")
        .join("..")
        .join("bin")
        .join("git.exe");
    exe.is_file().then(|| exe.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_parses_branch_sync_and_entries() {
        let text = "\
# branch.oid 84682a23fd1636c860b52f4b001dc055f03f9b95
# branch.head main
# branch.upstream origin/main
# branch.ab +31 -2
1 .M N... 100644 100644 100644 aaaaaaa bbbbbbb desktop/src/app.rs
1 M. N... 100644 100644 100644 aaaaaaa bbbbbbb desktop/src/ui.rs
2 R. N... 100644 100644 100644 aaaaaaa bbbbbbb R100 desktop/src/new.rs\tdesktop/src/old.rs
u UU N... 100644 100644 100644 100644 a a a desktop/conflict.txt
? desktop/src/git.rs
";
        let status = parse_status(text);
        assert_eq!(status.branch, "main");
        assert_eq!((status.ahead, status.behind), (31, 2));
        assert_eq!(status.changes.len(), 4);
        assert_eq!(status.untracked.len(), 1);

        let app = &status.changes[0];
        assert_eq!((app.mark, app.staged), (Mark::Modified, false));
        assert_eq!(app.path, "desktop/src/app.rs");
        assert_eq!(app.name, "app.rs");

        assert!(status.changes[1].staged);

        let renamed = &status.changes[2];
        assert_eq!(renamed.mark, Mark::Renamed);
        assert_eq!(renamed.path, "desktop/src/new.rs");

        assert_eq!(status.changes[3].mark, Mark::Conflict);

        let untracked = &status.untracked[0];
        assert_eq!((untracked.mark, untracked.staged), (Mark::Untracked, false));
        assert_eq!(untracked.path, "desktop/src/git.rs");
    }

    #[test]
    fn v2_detached_head_and_no_upstream() {
        let status = parse_status("# branch.oid 1234567\n# branch.head (detached)\n");
        assert_eq!(status.branch, "HEAD (no branch)");
        assert_eq!((status.ahead, status.behind), (0, 0));
    }

    #[test]
    fn v2_keeps_spaces_in_path() {
        let status = parse_status("1 .M N... 100644 100644 100644 a b desktop/src/my file.rs\n");
        assert_eq!(status.changes[0].path, "desktop/src/my file.rs");
        assert_eq!(status.changes[0].name, "my file.rs");
    }

    #[test]
    fn v2_ignores_headers_and_junk() {
        let status = parse_status("# branch.head main\n# stash 2\n\nnot a record\n");
        assert_eq!(status.branch, "main");
        assert_eq!(status.changes.len(), 0);
        assert_eq!(status.untracked.len(), 0);
    }

    #[test]
    fn codes_map_to_letters() {
        assert_eq!(classify("??", "a.txt").0, Mark::Untracked);
        assert_eq!(classify(".M", "a.txt").0, Mark::Modified);
        assert_eq!(classify("M.", "a.txt").0, Mark::Modified);
        assert_eq!(classify("A.", "a.txt").0, Mark::Added);
        assert_eq!(classify(".D", "a.txt").0, Mark::Deleted);
        assert_eq!(classify("UU", "a.txt").0, Mark::Conflict);
        assert_eq!(classify("R.", "old.txt -> new.txt").1, "new.txt");
    }

    #[test]
    fn fingerprint_tracks_the_change_set() {
        let one = parse_status("1 .M N... 100644 100644 100644 a b a.rs\n");
        let same = parse_status("1 .M N... 100644 100644 100644 c d a.rs\n");
        let other = parse_status("1 .M N... 100644 100644 100644 a b b.rs\n");
        assert_eq!(fingerprint(&one), fingerprint(&same));
        assert_ne!(fingerprint(&one), fingerprint(&other));
        assert_ne!(fingerprint(&parse_status("")), fingerprint(&one));
    }

    #[test]
    fn paths_keep_the_file_name_and_fold_backslashes() {
        assert_eq!(name_of("desktop/src/ui.rs"), "ui.rs");
        assert_eq!(name_of("README.md"), "README.md");
        // 反斜杠的路径也折成 `/`：树按 `/` 分层，文件名也从同一份字符串上取。
        assert_eq!(slashed("desktop\\src\\ui.rs"), "desktop/src/ui.rs");
    }

    #[test]
    fn shortstat_reads_totals() {
        assert_eq!(
            parse_shortstat(" 12 files changed, 3187 insertions(+), 524 deletions(-)\n"),
            (3187, 524)
        );
        assert_eq!(parse_shortstat(""), (0, 0));
    }

    #[test]
    fn paths_go_after_double_dash() {
        let args = with_paths(&["add"], &["a b.txt".to_string()]);
        assert_eq!(args, vec!["add", "--", "a b.txt"]);
    }

    #[test]
    fn summarize_keeps_first_non_empty_line() {
        assert_eq!(
            summarize("\n\nSwitched to branch 'dev'\n", true),
            "Switched to branch 'dev'"
        );
        assert_eq!(summarize("", true), "完成");
    }
}
