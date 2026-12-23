//! `omnicrawl-tui` 二进制：终端生命周期与事件循环。
//!
//! 协议宿主、状态机与渲染都在库侧；这里只做选内核、进全屏、收事件这三件事。
//! 进全屏之前的启动准备由 [`omnicrawl_tui::ui::splash`] 的启动画面承载。

use std::io::stdout;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyEvent, KeyEventKind, MouseEventKind,
};
use crossterm::{execute, SynchronizedUpdate};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Position, Rect};
use ratatui::Terminal;

use omnicrawl_config::core::context::detect_project_context;
use omnicrawl_config::core::runtime::{user_config_dir, ConfigEnvironment};
use omnicrawl_config::features::agent_workspace::load_agent_workspace_config;
use omnicrawl_tui::app::{is_ctrl_v_release, App};
use omnicrawl_tui::args::{parse, Options, Parsed};
use omnicrawl_tui::clipboard;
use omnicrawl_tui::kernel::KernelClient;
use omnicrawl_tui::paste;
use omnicrawl_tui::state::TurnOutcome;
use omnicrawl_tui::ui;
use omnicrawl_tui::ui::fullscreen::terminal::console_heal::{
    heal_console_input_mode, heal_output_mode,
};
use omnicrawl_tui::ui::fullscreen::terminal::timer_resolution::TimerResolutionGuard;
use omnicrawl_tui::ui::splash::{self, LogLevel, StartupLogSink};
use omnicrawl_workspace::agent_isolation::{
    finalize_isolation_session, prepare_isolated_workspace, start_background_isolation_sweep,
    IsolationOptions,
};

/// 退出时等内核自己收尾的时间。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// 启动准备完成后进入工作台前的停留秒数：给日志框留一段可读窗口（加载完停 1 秒）。
const SPLASH_HOLD_AFTER_DONE_SECONDS: f64 = 1.0;
/// 控制台输入模式自愈的核对间隔：锁屏/息屏恢复与工具子进程改写都在秒级被发现即可，
/// 又不至于每帧都去问一次控制台（对映 Python 侧的周期看门狗）。
const CONSOLE_HEAL_INTERVAL: Duration = Duration::from_secs(1);
const TITLE_NAME: &str = "omnicrawl";
/// 待机标记：还没有跑过回合时固定这一个字符。
const TITLE_IDLE_GLYPH: char = '#';
/// 标题状态标记：四个固定字符，不再按帧轮换。
const TITLE_GLYPH_RUNNING: char = '⌛';
const TITLE_GLYPH_DONE: char = '✓';
const TITLE_GLYPH_WARNING: char = '⩍';
const TITLE_GLYPH_FAILED: char = '✕';
/// 自愈提示的最小间隔：恢复本身照常做，只是不再每次都往屏幕上写一行。
const NOTICE_MIN_INTERVAL: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// 沙盒 launcher 分流。只有 Linux 上有这个子命令；其它平台恒为 `None`。
fn sandbox_launcher_exit(args: &[String]) -> Option<ExitCode> {
    #[cfg(target_os = "linux")]
    {
        omnicrawl_host::sandbox::linux::intercept(args)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        None
    }
}

fn run() -> Result<ExitCode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // 沙盒提权辅助进程：普通权限的 TUI 用 UAC 拉起的隐藏管理员进程，只负责写目录 ACL
    // 与回环豁免；不是辅助进程时立刻返回 None 继续 TUI 主流程。必须在任何终端输出前分流。
    if let Some(code) = omnicrawl_host::sandbox::elevation::dispatch_broker(&args) {
        return Ok(ExitCode::from(code as u8));
    }
    // 沙盒 launcher 必须最先分流：它的 argv 是用户的原始命令，不能被下面的参数解析吃掉。
    // 非 Linux 平台由 `intercept` 直接返回 `None`（该模块在那些平台上不存在）。
    if let Some(code) = sandbox_launcher_exit(&args) {
        return Ok(code);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));

    let mut options = match parse(&args, &exe_dir)? {
        Parsed::Help(text) | Parsed::Version(text) => {
            println!("{text}");
            return Ok(ExitCode::SUCCESS);
        }
        Parsed::Run(options) => *options,
    };

    let environment = ConfigEnvironment::from_process();
    // Windows 真隔离需要管理员权限（写目录 ACL / 回环豁免）：未提权时用 UAC 拉起一个
    // 隐藏的提权辅助进程（只做这两件管理员操作）；TUI 本身保持普通权限留在当前终端，
    // 不换令牌、不换控制台、不另开窗口。
    // 提权失败不阻断启动——沙盒准备会失败并如实报错（失败即关闭，不会退回宿主身份执行命令）。
    if omnicrawl_host::sandbox::elevation::sandbox_needs_elevation(&environment) {
        if let Err(reason) = omnicrawl_host::sandbox::elevation::start_broker() {
            eprintln!("[sandbox] 自动提权失败，继续以普通权限运行：{reason}");
        }
    }
    let context = detect_project_context(&environment, None);
    let workspace = context.workspace_root;
    // 默认会话根与 Python 宿主、本地 API 同址（`~/.OmniCrawl/.agent_sessions`，不绑工作区）：
    // `--session-root` 没给时也要有会话，否则 `/sessions`、
    // `/resume`、`/new`、`/compact` 一律只能报「内核未持有会话」。
    if options.session_root.is_none() {
        options.session_root = Some(user_config_dir(&environment).join(".agent_sessions"));
    }
    // 启动画面在普通屏幕上显示（左侧 Logo + 右侧圆角日志框 + 底部 XP 滚动条），
    // 准备（内核进程、配置与工具表、MCP 能力、握手）在后台线程并行完成；准备成功时
    // 启动页只留下原色 Braille 薯片交接给备用屏幕的首帧，失败时仍清屏把错误留在普通终端。
    let mut app = splash::run_startup_splash(
        |sink| prepare_startup(options, &workspace, sink),
        Duration::from_secs_f64(splash::DEFAULT_DURATION),
        Duration::from_secs_f64(SPLASH_HOLD_AFTER_DONE_SECONDS),
    )?;

    // 运行期诊断改走会话流（用户要求：不要再盖住画布）。启动期诊断仍归启动画面日志框
    // （桥优先），所以接收端在离开启动画面后、进备用屏幕之前就装上：之后进程内库代码
    // （含宿主 crate）与 `report_startup_log` 的无桥分支都不再写 stderr。
    omnicrawl_tui::diagnostics::install_panic_hook(&environment);
    let diagnostic_lines = omnicrawl_tui::diagnostics::install(&environment);
    app.attach_diagnostics(diagnostic_lines);
    let first_frame = stdout()
        .sync_update(|_| -> Result<_, String> {
            let guard = TerminalGuard::start()?;
            let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))
                .map_err(|error| format!("初始化终端失败：{error}"))?;
            app.set_viewport(terminal_viewport(&terminal)?);
            app.start_startup_transition(Instant::now());
            draw_app(&mut terminal, &app)?;
            Ok((guard, terminal))
        })
        .map_err(|error| format!("同步终端首帧失败：{error}"))
        .and_then(|result| result);
    let (mut guard, mut terminal) = first_frame.inspect_err(|_| {
        let _ = execute!(stdout(), crossterm::cursor::Show);
        let _ = disable_raw_mode();
    })?;
    // 登记「工作台在前台」：记忆的后台整理只在工作台关闭时才跑，判据是这个标记里的
    // 进程是否还活着。登记失败只影响整理的时机，不阻断工作台。
    omnicrawl_workspace::mark_workspace_running(&environment);
    // 事件循环按时间窗等待终端事件：Windows 默认计时器粒度约 15.6ms，睡 20ms 可能变成 31ms，
    // 这段白等待直接叠加在「回车 → 首字」上。提升到 1ms，随进程退出恢复。
    let timer_resolution = TimerResolutionGuard::acquire();

    let result = event_loop(&mut terminal, &mut app, &mut guard);
    app.shutdown();
    app.kernel.wait_or_kill(SHUTDOWN_TIMEOUT);
    // 工作台退出：清掉运行标记，后台随后就能整理记忆。
    omnicrawl_workspace::clear_workspace_running(&environment);
    // 收尾诊断已经进过日志文件，这里摘掉接收端：之后的写入回落 stderr（此时已不占画布）。
    omnicrawl_tui::diagnostics::uninstall();
    drop(timer_resolution);
    drop(guard);
    result?;
    Ok(ExitCode::SUCCESS)
}

/// 启动画面期间在后台线程完成的准备：拉起内核进程、装配工具表与 MCP 能力、握手。
///
/// 各阶段的进度写进启动画面日志框；警告与错误由 `report_startup_log` 桥接进来。
fn prepare_startup(
    options: Options,
    workspace: &Path,
    sink: &StartupLogSink,
) -> Result<App, String> {
    sink.write_line("启动内核进程", LogLevel::Info);
    let environment = ConfigEnvironment::from_process();
    // 内核 stderr 不再直接继承到终端（运行期报错会写在光标处、盖住底部输入框）：
    // 逐行收进通道，由宿主把报错作为会话区提示显示（见 `App::drain_kernel_logs`）。
    let (kernel_log_tx, kernel_logs) = std::sync::mpsc::channel::<String>();
    let kernel = KernelClient::spawn_with_stderr(&options.kernel, move |line| {
        let _ = kernel_log_tx.send(line.to_string());
    })
    .map_err(|error| format!("启动内核失败：{error}"))?;
    // 主 Agent 隔离工作区（对映 Python `entry.py` 的启动准备）：多个进程并行时各自在独立的
    // worktree / 目录副本里读写，互不写穿；创建失败仅告警并回退主工作区，不阻断启动。
    sink.write_line("准备隔离工作区", LogLevel::Info);
    let workspace_config = load_agent_workspace_config(&environment, None).unwrap_or_default();
    let (agent_workspace, isolation) =
        prepare_isolated_workspace(IsolationOptions::new(workspace).with_config(workspace_config));
    // 启动清扫（后台）：回收上次崩溃 / 被强杀遗留的过期隔离区；历史会话多时会对
    // 每个过期会话跑多次 git 子进程，不应占用启动画面时间。
    start_background_isolation_sweep(None);
    sink.write_line("加载配置、工具表与 MCP 能力", LogLevel::Info);
    let mut app = match App::new(options, kernel, &agent_workspace) {
        Ok(app) => app,
        Err(error) => {
            // App 尚未接管隔离区：这里兜底收尾，避免改动滞留在隔离区。
            if let Some(session) = isolation.as_ref() {
                let _ = finalize_isolation_session(session, true, "auto", None, None);
            }
            return Err(error);
        }
    };
    if let Some(session) = isolation {
        app.attach_isolation_session(session);
    }
    // 自部署决策服务：渠道启用后随实例自启动（本机已有服务时只复用，不重复拉起）。
    app.autostart_local_decision_service();
    // 决策 REST 接口：`[api]` 启用后随实例自启动（供 CLI / Skill 等外部程序调用）。
    app.autostart_decision_api();
    // 抓取接口：`[fetch_api]` 启用后随实例自启动（供 Python 等批量脚本调用）。
    app.autostart_fetch_api();
    // 常驻后台：`[background] resident` 启用时拉起托盘进程（工作台退出后它继续留守）。
    app.autostart_background();
    for line in app.startup_service_lines.clone() {
        sink.write_line(&line, LogLevel::Info);
    }
    app.attach_kernel_logs(kernel_logs);
    sink.write_line("等待内核握手", LogLevel::Info);
    app.handshake()?;
    // 输入框上键回看跨会话提问：新会话启动时把内核里所有会话的提示历史灌进输入框。
    match app.seed_composer_history() {
        Ok(count) if count > 0 => {
            sink.write_line(&format!("已载入 {count} 条跨会话输入历史"), LogLevel::Info);
        }
        Ok(_) => {}
        Err(error) => {
            sink.write_line(&format!("跨会话输入历史载入失败：{error}"), LogLevel::Warning);
        }
    }
    Ok(app)
}

/// 写终端标签页标题：OSC 序列只改标签名，不动画面与光标。
fn set_terminal_title(text: &str) {
    let mut out = stdout();
    let _ = execute!(out, SetTitle(text));
}

/// 当前标题文本：进行中 `⌛`、上次完成 `✓`、需留意 `⩍`、失败 `✕`；没跑过回合时 `#`。
///
/// 会话名取内核会话标题（首条提问或 `/rename` 的结果）；尚未命名时退回产品名，
/// 空会话与新建会话不会出现只剩一个标记的标签页。
fn title_text(running: bool, outcome: Option<TurnOutcome>, name: &str) -> String {
    let glyph = if running {
        TITLE_GLYPH_RUNNING
    } else {
        match outcome {
            Some(TurnOutcome::Done) => TITLE_GLYPH_DONE,
            Some(TurnOutcome::Warning) => TITLE_GLYPH_WARNING,
            Some(TurnOutcome::Failed) => TITLE_GLYPH_FAILED,
            None => TITLE_IDLE_GLYPH,
        }
    };
    let name = name.trim();
    if name.is_empty() {
        format!("{glyph} {TITLE_NAME}")
    } else {
        format!("{glyph} {name}")
    }
}

/// 只在标题真的变了才写 OSC：待机时每帧重写同一个字符串是白花 IO。
fn write_title(text: &str, last: &mut String) {
    if last == text {
        return;
    }
    set_terminal_title(text);
    *last = text.to_string();
}

fn draw_app(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &App,
) -> Result<(), String> {
    terminal
        .draw(|frame| ui::render(frame, &app.state, app.settings.as_ref()))
        .map_err(|error| format!("渲染失败：{error}"))?;
    settle_terminal_cursor(terminal, app.state.composer_caret())
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    guard: &mut TerminalGuard,
) -> Result<(), String> {
    // 粘贴识别状态：跨控制台输入批次的多行粘贴要挂起等后续批次。
    let mut paste_tracker = paste::PasteTracker::new();
    let mut last_title = String::new();
    loop {
        let now = Instant::now();
        app.tick_subagent_trees();
        // 自部署（OneJev）后台任务：环境安装 / 权重下载 / 本地服务启停的结果。
        app.tick_onejev_tasks();
        // 底部单行 HUD：跟随遥测刷新（上下文用量 / 吞吐 / 速率 + 工作区）。
        app.tick_hud();
        // 输入框上方那行瞬时提示（拖选复制等）到时自散。
        app.state.tick_notice_line(now);
        // 输入框光标闪烁：相位切换时置脏输入块并请求重绘。
        app.state.tick_caret_blink(now);
        // 慢命令（`/workspace`、`/mcp`）的后台结果：工作区切换在这里提交。
        app.tick_slow_command();
        app.tick_monitor_events(now);
        // 沙盒 `ask` 档的网络审批：代理线程在等，界面每帧取一次待决请求。
        app.tick_net_approvals();
        // 跳出沙盒授权：工具线程在等用户批准，界面每帧取一次待决请求。
        app.tick_escape_approvals();
        // 审查相关配置的外部改动（`config.toml` / `decision_models.toml`）：无需重启即生效。
        app.tick_review_config();
        // 闲置的 stdio MCP 连接按 `[mcp] idle_release_seconds` 回收（默认 600 秒）。
        app.tick_mcp_idle(now);
        // 闲置的会话上下文按 `[ui] session_release_seconds` 换出（默认 1800 秒）。
        app.tick_session_release(now);
        app.drain_frames();
        // 启动转场按真实经过时间推进一帧（不阻塞）；若这一批帧让会话不再为空则立即取消。
        app.tick_startup_transition(Instant::now());
        // 终端标签页标题：状态标记随回合状态变化，不再按帧轮换，因此只在真的变了时写 OSC。
        let title = title_text(
            app.state.turn.is_running(),
            app.state.turn_outcome,
            app.current_session_title(),
        );
        write_title(&title, &mut last_title);
        // 思考段逐帧铺开：一次突发的多片增量不会在同一帧里整段蹦出。
        app.state.tick_reasoning_reveal(Instant::now());
        // 工具卡图片预览：后台解码完的缩略图在这里接进状态（新图会让会话区重算那一张卡）。
        app.state.tick_image_previews();
        // 读者滚上去看历史时，把这一帧新长出来的尾部行补进滚动偏移：
        // 不补的话，正在流出的正文会把他正在读的那段历史一路顶上去，只能不停往上滑。
        app.settle_reading_scroll();
        // 三块刷新（用户要求）：会话 / 输入框 / 底部。三块自上次绘制以来都没变时
        // 整帧跳过绘制——空闲的 TUI 不再以 20fps 空转，也不重算任何一块的内容。
        // 尺寸变化（resize 事件）与模态弹层都由 `needs_redraw` 一并覆盖。
        // 自愈标志先取再判，避免被 `||` 短路后留在守卫里、下一帧又强制重画一次。
        let healed = guard.take_force_redraw();
        let changed = app.needs_redraw();
        if healed {
            // 输出 VT 位恢复前打印的转义序列不在 ratatui 的缓冲里，普通增量绘制不会覆盖
            // 它们：先清屏（同时重置后台缓冲）再整帧重画。
            terminal
                .clear()
                .map_err(|error| format!("清理终端失败：{error}"))?;
        }
        if healed || changed {
            if app.state.startup_transition_active() {
                stdout()
                    .sync_update(|_| draw_app(terminal, app))
                    .map_err(|error| format!("同步转场失败：{error}"))??;
            } else {
                draw_app(terminal, app)?;
            }
        }
        if app.quit {
            return Ok(());
        }
        let now = Instant::now();
        if guard.heal_if_needed(now) && guard.notice_due(now) {
            // 不再直接写终端（会盖住底部输入框）：改成会话流里的提示行。
            app.state
                .notice("控制台模式被重置，已恢复终端显示与鼠标键盘协议。".to_string());
        }
        // 等待时长按「下一件要做的事」定：空闲（无回合、无动画、无在途结果）时久睡，
        // 有活动时按活动帧率短睡，避免固定 50ms 节拍白等。粘贴挂起期间还要缩短上限，
        // 好让「其实不是粘贴」的按键流能及时按普通输入回退。
        let budget = app.poll_budget(Instant::now());
        let wait = paste_wait(&paste_tracker, budget);
        if event::poll(wait).map_err(|error| format!("读取终端事件失败：{error}"))? {
            let event = event::read().map_err(|error| format!("读取终端事件失败：{error}"))?;
            if matches!(event, Event::Resize(..)) {
                app.set_viewport(terminal_viewport(terminal)?);
            }
            handle_event(app, &mut paste_tracker, event);
        } else if paste_tracker.poll_timeout(Instant::now()) {
            // 没有新输入且挂起已超时：把这些按键当普通输入冲刷，不无限期暂存用户输入。
            flush_pending_paste(app, &mut paste_tracker);
        }
    }
}

/// 读一次终端尺寸并折成渲染区域。
fn terminal_viewport(
    terminal: &Terminal<CrosstermBackend<std::io::Stdout>>,
) -> Result<Rect, String> {
    let size = terminal
        .size()
        .map_err(|error| format!("读取终端尺寸失败：{error}"))?;
    Ok(Rect::new(0, 0, size.width, size.height))
}

/// 把隐藏的终端光标挪到插入点：输入法据此放候选窗与前摄文本。
///
/// 光标块一直是自绘的（`composer::paint_block_cursor`），终端光标全程隐藏，所以这里只
/// **移动**、不显示——屏幕上不会多出一个闪烁的细光标，但输入法拿到了正确的位置。
fn settle_terminal_cursor(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    caret: Option<Position>,
) -> Result<(), String> {
    let Some(caret) = caret else {
        return Ok(());
    };
    terminal
        .set_cursor_position(caret)
        .map_err(|error| format!("定位终端光标失败：{error}"))
}

/// 处理一个终端事件，并顺带识别「一串按键形式的粘贴」。
///
/// 终端支持 bracketed paste 时事件本身就是 `Event::Paste`；但 conhost 等终端不发那个序列，
/// 粘贴会退化成一串普通按键（换行成了 `Enter`）——于是第一行被提交、后面的行逐条排队。
/// 这里把**当前这一刻能读到的按键全收进来**（`poll(0)` 循环，不依赖按键间隔）交给
/// [`paste::PasteTracker`]：与系统剪贴板完整匹配才当一次粘贴；只是剪贴板的严格前缀时先挂起，
/// 等下一批到齐（大文本粘贴会被控制台按批次切开）；超时或对不上则逐条走正常按键路径。
/// 非按键事件当场处理，不会排在按键后面。
fn handle_event(app: &mut App, tracker: &mut paste::PasteTracker, first: Event) {
    // 防呆上限：极端情况下终端狂刷按键时别把这个循环卡住。
    const MAX_INPUT_KEYS: usize = 4096;
    let mut keys: Vec<KeyEvent> = Vec::new();
    let mut event = first;
    loop {
        match event {
            Event::Key(key) => {
                if key.kind == KeyEventKind::Press {
                    keys.push(key);
                } else if key.kind == KeyEventKind::Release && is_ctrl_v_release(key) {
                    // Windows Terminal 把 `ctrl+v` 绑成自家粘贴动作，按下被它吃掉、只有抬起
                    // 透传；这个抬起必须放进主事件流，否则「Ctrl+V 粘贴图片」永远收不到触发。
                    // 其余抬起/重复键仍丢弃：它们既不参与粘贴判定，也不该被当成输入重放。
                    app.handle_event(Event::Key(key));
                }
            }
            Event::Mouse(mouse)
                if app.settings.is_some()
                    && matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) =>
            {
                // 先绘制这一格，再读下一格，避免一批滚轮事件只显示最后一项。
                app.handle_event(Event::Mouse(mouse));
                break;
            }
            other => app.handle_event(other),
        }
        if keys.len() >= MAX_INPUT_KEYS || !event::poll(Duration::ZERO).unwrap_or(false) {
            break;
        }
        match event::read() {
            Ok(next) => event = next,
            Err(_) => break,
        }
    }
    if keys.is_empty() {
        return;
    }
    deliver_keys(app, tracker, keys, Instant::now());
}

/// 把一批按键交给粘贴识别状态机，并按结果分派。
fn deliver_keys(
    app: &mut App,
    tracker: &mut paste::PasteTracker,
    keys: Vec<KeyEvent>,
    now: Instant,
) {
    // 读一次剪贴板：读不到（非 Windows / 被占用 / 不是文本）时退回形状判定。
    let clipboard = clipboard::read_text();
    match tracker.feed(&keys, clipboard.as_deref(), now) {
        paste::PasteOutcome::Paste(text) => app.handle_event(Event::Paste(text)),
        // 等后续批次：不处理任何按键，由事件循环按 `paste_timeout` 收紧等待。
        paste::PasteOutcome::Pending => {}
        paste::PasteOutcome::Bypass(keys) => {
            for key in keys {
                app.handle_event(Event::Key(key));
            }
        }
    }
}

/// 挂起超时后把候选前缀冲刷成普通输入（对映 Python 空闲循环里的 `flush_keys(force=True)`）。
fn flush_pending_paste(app: &mut App, tracker: &mut paste::PasteTracker) {
    for key in tracker.flush() {
        app.handle_event(Event::Key(key));
    }
}

/// 等待终端事件的时长：挂起期间按短窗口醒来，好让超时能及时回退。
fn paste_wait(tracker: &paste::PasteTracker, budget: Duration) -> Duration {
    if tracker.is_pending() {
        budget.min(paste::PASTE_SINGLE_LINE_PREFIX_TIMEOUT)
    } else {
        budget
    }
}

/// 终端状态守卫：无论正常退出还是提前返回，都把终端恢复到进入前的样子。
///
/// 除了原始模式与备用屏幕，还负责鼠标/焦点报告与**控制台输入模式自愈**：
/// Windows 上锁屏、息屏或工具子进程都可能把控制台输入模式重置回普通模式，
/// 之后 crossterm 再也收不到鼠标与功能键事件。守卫按 [`CONSOLE_HEAL_INTERVAL`]
/// 核对一次，被改写时改回去并重发终端协议序列（对映 Python 侧的
/// `_recover_stale_mouse_interaction` 周期看门狗）。
struct TerminalGuard {
    last_heal: Instant,
    /// 上一次向用户提示自愈的时间；一分钟内的重复恢复只恢复、不再刷屏。
    last_notice: Option<Instant>,
    /// 下一次绘制必须整帧重画而不是走块级增量（输出模式恢复后抹掉屏幕上的转义序列）。
    force_redraw: bool,
}

impl TerminalGuard {
    /// 是否该向用户提示这次自愈（同一分钟内的重复恢复只提示一次）。
    fn notice_due(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_notice {
            if now.saturating_duration_since(last) < NOTICE_MIN_INTERVAL {
                return false;
            }
        }
        self.last_notice = Some(now);
        true
    }

    /// 让终端上报**鼠标移动**的 ANSI 序列（1000 按键 / 1002 拖动 / 1003 所有移动 / 1006 SGR 坐标），
    /// 并关闭「滚轮→上下键」回退（1007 alternate scroll）：否则滚轮会被终端翻成方向键，
    /// 设置页里一次刻度就跳好几项选中，输入框也会误触历史回看。
    ///
    /// crossterm 的 `EnableMouseCapture` 在 Windows 上走 winapi 分支（`is_ansi_code_supported()`
    /// 为假），只把控制台模式设成 `0x0098`，**不发出这些序列**。Windows Terminal 经 ConPTY
    /// 转发鼠标事件时认的是 `?1003h`：不发它，移动根本不会写进输入缓冲，
    /// `MouseEventKind::Moved` 一次也收不到——「[ ESC ]」「立即结束」这类悬停高亮于是全部失灵。
    const MOUSE_MOVE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1007l";
    /// 与 [`Self::MOUSE_MOVE_ON`] 对称的关闭序列（逆序）。
    const MOUSE_MOVE_OFF: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
    /// 退出全屏时还原终端原本的 alternate scroll 模式（进全屏时被 `1007l` 关掉）。
    const ALTERNATE_SCROLL_RESTORE: &str = "\x1b[?1007h";

    /// 补发鼠标追踪序列；写失败不影响主流程（非 VT 宿主上本就无效）。
    fn write_mouse_move_tracking(sequence: &str) {
        use std::io::Write;
        let mut out = stdout();
        let _ = out.write_all(sequence.as_bytes());
        let _ = out.flush();
    }

    /// 取走「本帧必须整屏重画」的标志（取走后清空）。
    fn take_force_redraw(&mut self) -> bool {
        std::mem::take(&mut self.force_redraw)
    }

    fn start() -> Result<Self, String> {
        enable_raw_mode().map_err(|error| format!("进入原始模式失败：{error}"))?;
        let mut out = stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            EnableFocusChange
        )
        .map_err(|error| format!("切换备用屏幕失败：{error}"))?;
        // crossterm 在 Windows 上不发 ANSI 序列，鼠标移动要靠这里补上（见 MOUSE_MOVE_ON）。
        Self::write_mouse_move_tracking(Self::MOUSE_MOVE_ON);
        // 进全屏先给标签页一个静态产品名（待机态），随后事件循环按回合状态换成四态标记。
        set_terminal_title(&title_text(false, None, ""));
        Ok(Self {
            last_heal: Instant::now(),
            last_notice: None,
            force_redraw: false,
        })
    }

    /// 周期核对控制台输入与输出模式；返回是否真的恢复过（调用方据此提示用户并重画）。
    fn heal_if_needed(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.last_heal) < CONSOLE_HEAL_INTERVAL {
            return false;
        }
        self.last_heal = now;
        // 输出 VT 位独立核对：输入模式健康时也要查，否则工具子进程抹掉 VT 位后
        // ratatui 的 ANSI 序列会以字面文本打印出来，盖住会话区与输入区。
        let input_restored = heal_console_input_mode().is_restored();
        let output_restored = heal_output_mode();
        if !input_restored && !output_restored {
            return false;
        }
        if input_restored {
            // 控制台模式被系统重置后不会再产生可识别的 AppFocus，必须主动重发
            // 鼠标与焦点报告序列，否则「模式恢复了但事件依旧不来」。
            // （重发鼠标捕获会把模式整值设回 crossterm 的目标值，与自愈目标一致，
            // 不再互相覆盖——两者若不一致就会一秒一次地互相判定为「被重置」。）
            let mut out = stdout();
            let _ = execute!(out, EnableMouseCapture, EnableFocusChange);
            // 重发鼠标捕获同样只设了 winapi 模式，移动追踪序列要一起补。
            Self::write_mouse_move_tracking(Self::MOUSE_MOVE_ON);
        }
        // 输出恢复前打印出来的转义序列已经在屏幕上：整屏重画一次把它们抹掉。
        // 重画只做一次、不写提示行，因此不会与正常的块级增量刷新打架。
        self.force_redraw = true;
        true
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = stdout();
        // 先关鼠标追踪再关捕获：顺序与开的时候相反；最后还原 alternate scroll。
        Self::write_mouse_move_tracking(Self::MOUSE_MOVE_OFF);
        Self::write_mouse_move_tracking(Self::ALTERNATE_SCROLL_RESTORE);
        let _ = execute!(
            out,
            DisableFocusChange,
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            crossterm::cursor::MoveTo(0, 0),
            crossterm::cursor::Show,
            SetTitle(TITLE_NAME)
        );
        let _ = disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_marks_the_turn_outcome() {
        assert_eq!(
            title_text(false, None, ""),
            "# omnicrawl",
            "没跑过回合仍是待机标记"
        );
        assert_eq!(
            title_text(true, None, ""),
            "⌛ omnicrawl",
            "进行中优先于结局"
        );
        assert_eq!(
            title_text(true, Some(TurnOutcome::Done), ""),
            "⌛ omnicrawl"
        );
        assert_eq!(
            title_text(false, Some(TurnOutcome::Done), ""),
            "✓ omnicrawl"
        );
        assert_eq!(
            title_text(false, Some(TurnOutcome::Warning), ""),
            "⩍ omnicrawl"
        );
        assert_eq!(
            title_text(false, Some(TurnOutcome::Failed), ""),
            "✕ omnicrawl"
        );
    }

    /// 会话有名字之后标签页显示会话名；未命名的新会话退回产品名。
    #[test]
    fn title_shows_the_session_name_once_it_has_one() {
        assert_eq!(title_text(false, None, "修复登录"), "# 修复登录");
        assert_eq!(title_text(true, None, "修复登录"), "⌛ 修复登录");
        assert_eq!(
            title_text(false, Some(TurnOutcome::Done), "修复登录"),
            "✓ 修复登录"
        );
        assert_eq!(title_text(false, None, "  "), "# omnicrawl");
    }

    #[test]
    fn write_title_skips_repeated_text() {
        let mut last = String::new();
        write_title("# omnicrawl", &mut last);
        assert_eq!(last, "# omnicrawl");
        // 同一串再来一次不改变状态（也只是省掉一次 OSC，不可见）。
        write_title("# omnicrawl", &mut last);
        assert_eq!(last, "# omnicrawl");
        write_title("✓ omnicrawl", &mut last);
        assert_eq!(last, "✓ omnicrawl");
    }
}
