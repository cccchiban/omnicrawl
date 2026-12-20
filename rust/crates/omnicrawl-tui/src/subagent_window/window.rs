use super::*;
/// 窗口进程主体：尾随流水文件并按主代理的版式渲染。
///
/// 窗口自己跑事件循环：流水有新行就重画，空闲时按 [`FOLLOW_TICK`] 醒来同时推进动画
/// （spinner、思考段铺开、图片解码、底部 HUD）。Esc / Ctrl+Q 随时关窗；批次收尾
/// （[`Entry::BatchFinished`]）后画完最后一帧自动退出——除非是用户点开的窗口
/// （`keep_open`），那种留到用户自己关。
pub fn run_window(stream: PathBuf, keep_open: bool) -> Result<(), String> {
    let mut terminal = WindowTerminal::start()?;
    // 窗口按 20ms 轮询：Windows 默认计时器粒度约 15.6ms，不提升精度会让「睡 20ms」
    // 变成 31ms，动画与流式文字都会一顿一顿。随进程退出恢复。
    let _timer = crate::ui::fullscreen::terminal::timer_resolution::TimerResolutionGuard::acquire();
    let mut rendered = Rendered::default();
    let mut state = window_state();
    draw(&mut terminal, &mut state, &stream, &rendered, keep_open)?;
    // `draw` 里写过状态行（会置脏输入块）：版本号在首帧之后取，才对得上屏幕上的内容。
    let mut drawn_versions = state.refresh_versions();
    let mut dirty = false;
    let mut file = wait_for_stream(&stream)?;
    let mut offset: u64 = 0;
    let mut pending = String::new();
    loop {
        // 流水被重建（同一批次号复用）时文件会变短：读位置超出长度就从头重来，
        // 否则窗口会永远停在旧内容上。
        if file.metadata().map(|meta| meta.len()).unwrap_or(0) < offset {
            offset = 0;
            pending.clear();
            rendered = Rendered::default();
            state = window_state();
            dirty = true;
        }
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return Ok(());
        }
        let mut reader = BufReader::new(&mut file);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(count) => {
                    offset += count as u64;
                    dirty = true;
                    // 写入方可能把一行拆成多次写：凑齐换行才当作完整事件。
                    if !line.ends_with('\n') {
                        pending.push_str(&line);
                        continue;
                    }
                    let completed = if pending.is_empty() {
                        line
                    } else {
                        let mut joined = std::mem::take(&mut pending);
                        joined.push_str(&line);
                        joined
                    };
                    consume(&mut rendered, &mut state, &completed);
                }
                Err(_) => return Ok(()),
            }
        }

        let now = Instant::now();
        state.tick_activity();
        let _ = state.tick_reasoning_reveal(now);
        let _ = state.tick_image_previews();
        state.refresh_hud();
        state.tick_notice_line(now);
        state.tick_caret_blink(now);

        let versions = state.refresh_versions();
        if dirty || versions != drawn_versions {
            draw(&mut terminal, &mut state, &stream, &rendered, keep_open)?;
            drawn_versions = versions;
            dirty = false;
        }
        // 批次收尾：最后一帧已经画完，窗口自动关闭（流水留在磁盘上可回看）。
        // 用户点开的窗口例外：它是来读过程的，不能读着读着自己消失。
        if rendered.finished && !keep_open {
            return Ok(());
        }

        if !event::poll(FOLLOW_TICK).map_err(|error| format!("读取终端事件失败：{error}"))?
        {
            continue;
        }
        let event = event::read().map_err(|error| format!("读取终端事件失败：{error}"))?;
        dirty = matches!(event, Event::Resize(..));
        if handle_event(&mut state, &mut terminal, event) {
            return Ok(());
        }
    }
}

/// 窗口进程的空界面状态：只放会话记录，不连内核。
pub(super) fn window_state() -> crate::state::AppState {
    let mut state = crate::state::AppState::new(
        "子代理".to_string(),
        String::new(),
        crate::args::ApprovalMode::Auto,
    );
    // 子代理窗口只画会话记录：欢迎块属于主代理首屏，窗口里不显示。
    state.set_welcome_logo_visible(false);
    state.notice("等待子代理事件".to_string());
    state
}

/// 处理一个终端事件；返回 `true` 表示用户要关窗。
fn handle_event(
    state: &mut crate::state::AppState,
    terminal: &mut WindowTerminal,
    event: Event,
) -> bool {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc => return true,
                KeyCode::Char('q') | KeyCode::Char('Q') if ctrl => return true,
                KeyCode::Up => state.scroll_by(-SCROLL_STEP),
                KeyCode::Down => state.scroll_by(SCROLL_STEP),
                KeyCode::PageUp => state.scroll_by(-PAGE_STEP),
                KeyCode::PageDown => state.scroll_by(PAGE_STEP),
                KeyCode::Home => scroll_to_top(state, terminal.viewport),
                KeyCode::End => state.scroll_to_bottom(),
                // 其余按键一律吞掉：窗口只读，不接受输入，不该把按键变成草稿文本。
                _ => {}
            }
        }
        Event::Mouse(mouse) => {
            // 右缘滚动条拖动优先：按住后上下移动就是滚会话，与主代理同一条路径。
            if terminal
                .scrollbar_drag
                .handle(state, terminal.viewport, &mouse)
            {
                return false;
            }
            match mouse.kind {
                MouseEventKind::ScrollUp => state.scroll_by(-WHEEL_STEP),
                MouseEventKind::ScrollDown => state.scroll_by(WHEEL_STEP),
                MouseEventKind::Down(MouseButton::Left) => {
                    click(state, terminal.viewport, mouse.column, mouse.row);
                }
                _ => {}
            }
        }
        // 尺寸变化由下一帧的 `frame.area()` 自然接手，这里只需重画。
        Event::Resize(..) => {}
        _ => {}
    }
    false
}

fn scroll_to_top(state: &mut crate::state::AppState, viewport: ratatui::layout::Rect) {
    if viewport.is_empty() {
        return;
    }
    let area = crate::ui::layout(viewport, state).conversation;
    let text = crate::ui::conversation::text_area(area);
    let total = crate::ui::conversation::display_line_count(state, text.width);
    state.set_scroll_from_bottom(total.saturating_sub(text.height as usize));
}

/// 左键点击会话区：与主代理同一套命中测试，展开/收起思考段与工具卡。
fn click(
    state: &mut crate::state::AppState,
    viewport: ratatui::layout::Rect,
    column: u16,
    row: u16,
) {
    let areas = crate::ui::layout(viewport, state);
    if !areas
        .conversation
        .contains(ratatui::layout::Position::new(column, row))
    {
        return;
    }
    let relative = (row - areas.conversation.y) as usize;
    match crate::ui::conversation::hit_test(
        state,
        areas.conversation,
        state.scroll_from_bottom,
        relative,
    ) {
        Some(crate::ui::conversation::LineHit::ToolHint { call_id }) => state.expand_tool(&call_id),
        Some(crate::ui::conversation::LineHit::ToolCard { call_id }) => {
            state.collapse_tool(&call_id);
        }
        Some(crate::ui::conversation::LineHit::Reasoning { index }) => {
            state.toggle_reasoning_expanded(index);
        }
        // 窗口里没有「重试」与「立即结束」：那两条都要求宿主侧的内核连接。
        // 「点击图片用默认应用打开」也归主代理：本窗口是只读观察者，没有工作区落点可写原图。
        Some(_) | None => {}
    }
}

/// 等流水文件出现；读取权限一直拿不到时报错退出（窗口不该无限空转）。
fn wait_for_stream(stream: &Path) -> Result<File, String> {
    for _ in 0..1500 {
        match File::open(stream) {
            Ok(file) => return Ok(file),
            Err(_) => std::thread::sleep(FOLLOW_TICK),
        }
    }
    Err(format!("打不开子代理流水：{}", stream.display()))
}

/// 渲染状态：已收下的任务进度。
#[derive(Default)]
pub(super) struct Rendered {
    pub(super) tasks: Vec<TaskLine>,
    // 每个任务当前请求写入的记录下标，工具调用开始后固定为历史。
    pub(super) streams: HashMap<String, Vec<usize>>,
    /// 批次收尾时带来的 Thread 概览；非空时窗口开左分栏。
    pub(super) threads: Vec<serde_json::Value>,
    /// 批次收尾时带来的 Post 流；非空时右栏从会话记录切换成帖子列表。
    pub(super) posts: Vec<serde_json::Value>,
    /// 批次已经收尾：窗口画完最后一帧后自动关闭。
    pub(super) finished: bool,
}

/// 一行流水 → 渲染增量：同时推进窗口的任务表与 `AppState` 的会话记录。
pub(super) fn consume(rendered: &mut Rendered, state: &mut crate::state::AppState, line: &str) {
    let Some(entry) = entry_from_json(line.trim()) else {
        return;
    };
    match entry {
        Entry::TaskStatus {
            task_id,
            agent_type,
            description,
            status,
        } => {
            let task = match rendered
                .tasks
                .iter_mut()
                .find(|task| task.task_id == task_id)
            {
                Some(task) if task.is_terminal() => return,
                Some(task) => {
                    task.status = status;
                    if !description.trim().is_empty() {
                        task.description = description;
                    }
                    if !agent_type.is_empty() {
                        task.agent_type = agent_type;
                    }
                    task
                }
                None => {
                    rendered.tasks.push(TaskLine {
                        task_id,
                        agent_type,
                        description,
                        status,
                    });
                    rendered.tasks.last_mut().unwrap()
                }
            };
            if task.is_terminal() {
                rendered.streams.remove(&task.task_id);
                let label = task
                    .description
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut notice = format!("子任务{}", status_label(&task.status));
                if !label.is_empty() {
                    notice.push_str(&format!(" · {}", crate::ui::fit(&label, 40)));
                }
                if !task.agent_type.is_empty() {
                    notice.push_str(&format!(" · {}", task.agent_type));
                }
                state.notice(format!("{notice} · {}", task.task_id));
            }
            state.set_subagent_running(
                !rendered.finished && rendered.tasks.iter().any(|task| !task.is_terminal()),
            );
        }
        Entry::Text { task_id, text } => {
            state.subagent_delta(rendered.streams.entry(task_id).or_default(), text, false);
        }
        Entry::Reasoning { task_id, text } => {
            state.subagent_delta(rendered.streams.entry(task_id).or_default(), text, true);
        }
        Entry::Retry(message) => {
            // 重试进度写在窗口的首行提示区：与「子任务已落定」同一处，不抢过程正文。
            state.notice(message);
        }
        Entry::Rollback { task_id } => {
            if let Some(indices) = rendered.streams.remove(&task_id) {
                for index in indices.into_iter().rev() {
                    state.records.remove(index);
                    for other in rendered.streams.values_mut().flatten() {
                        if *other > index {
                            *other -= 1;
                        }
                    }
                }
                state.settle_reasoning_reveal();
                state.touch_conversation();
            }
        }
        Entry::Threads(threads) => {
            rendered.threads = threads.as_array().cloned().unwrap_or_default();
        }
        Entry::Posts(posts) => {
            rendered.posts = posts.as_array().cloned().unwrap_or_default();
        }
        Entry::BatchFinished => {
            rendered.finished = true;
            state.set_subagent_running(false);
        }
        Entry::ToolStarted {
            task_id,
            call_id,
            tool,
            arguments,
        } => {
            rendered.streams.remove(&task_id);
            state.subagent_tool_started(call_id, tool, arguments);
        }
        Entry::ToolCompleted {
            call_id,
            ok,
            output,
            seconds,
        } => {
            state.subagent_tool_completed(&call_id, ok, &output, seconds);
        }
    }
}

/// 整屏重画：交给主代理那套渲染（会话区 + 输入区 + 底部 HUD）。
fn draw(
    terminal: &mut WindowTerminal,
    state: &mut crate::state::AppState,
    stream: &Path,
    rendered: &Rendered,
    keep_open: bool,
) -> Result<(), String> {
    // 顶部标题行之外的语义全在主页面里：窗口只把「这是哪个批次」补进状态行，
    // 其余版式与会话区构成与主代理逐块一致。文本没变时不重写，免得每帧把输入块置脏。
    let title = window_title(stream, rendered, keep_open);
    if state.status.as_deref() != Some(title.as_str()) {
        state.set_status(Some(title));
    }
    let mut viewport = ratatui::layout::Rect::default();
    terminal
        .draw(|frame| {
            // Thread 概览非空才开左分栏：默认批次没有论坛内容，界面保持原样。
            let area = frame.area();
            if rendered.threads.is_empty() || area.width < 90 {
                viewport = area;
                crate::ui::render(frame, state, None);
            } else {
                let [left, right] = ratatui::layout::Layout::horizontal([
                    ratatui::layout::Constraint::Length(38),
                    ratatui::layout::Constraint::Fill(1),
                ])
                .areas(area);
                render_threads(frame, left, &rendered.threads);
                if rendered.posts.is_empty() {
                    viewport = right;
                    crate::ui::render_in(frame, right, state, None);
                } else {
                    render_posts(frame, right, &rendered.posts);
                }
            }
        })
        .map_err(|error| format!("写窗口内容失败：{error}"))?;
    terminal.viewport = viewport;
    // 窗口不接输入，但页面上有个空输入框：把隐藏的终端光标挪到它的插入点，
    // 免得停在会话区末尾（与主窗口同一处理，见 `main::settle_terminal_cursor`）。
    if let Some(caret) = state.composer_caret() {
        terminal
            .terminal
            .set_cursor_position(caret)
            .map_err(|error| format!("定位终端光标失败：{error}"))?;
    }
    Ok(())
}

/// 右侧 Post 流：最新在前，每条压成「标题行 + 正文」两段，避免长帖把窗口刷满。
///
/// 数据来自批次收尾载荷里的 `posts`；为空时调用方退回会话记录渲染。
pub(super) fn render_posts(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    posts: &[serde_json::Value],
) {
    use ratatui::style::{Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Paragraph, Wrap};

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![Span::styled(
        format!("Post 流 · {}（最新在前）", posts.len()),
        Style::default().add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(""));
    for post in posts.iter().rev() {
        let text = |key: &str| {
            post.get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{}] ", text("kind")),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(text("author").to_string()),
            Span::raw(format!(" · {}", text("thread_id"))),
        ]));
        lines.push(Line::from(format!("  {}", text("body"))));
        lines.push(Line::from(""));
    }
    let block = Block::default().title(" Posts ");
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

/// 左侧 Thread 分栏：只画概览（Thread 标题、状态、未关单），点选留给后续版本。
///
/// 数据来自批次收尾载荷里的 `threads`（`thread_summary` 形状）；没有数据时调用方
/// 根本不会进这个函数，界面保持原样。
pub(super) fn render_threads(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    threads: &[serde_json::Value],
) {
    use ratatui::style::{Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![Span::styled(
        format!("Thread 记录 · {}", threads.len()),
        Style::default().add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(""));
    for thread in threads {
        let text = |key: &str| {
            thread
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        };
        let id = text("id");
        let title = text("title");
        let status = text("status");
        let open = thread
            .get("open_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let closed = thread
            .get("closed_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        lines.push(Line::from(vec![
            Span::styled("● ", Style::default()),
            Span::styled(
                id.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" [{status}] {title}")),
        ]));
        lines.push(Line::from(format!("  未关 {open} · 已关 {closed}")));
        if let Some(issues) = thread.get("issues").and_then(serde_json::Value::as_array) {
            for issue in issues.iter().take(8) {
                let field = |key: &str| {
                    issue
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                };
                let severity = issue
                    .get("severity")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                lines.push(Line::from(format!(
                    "  - {} P{severity} {} {}",
                    field("id"),
                    field("status"),
                    field("title")
                )));
            }
        }
        lines.push(Line::from(""));
    }
    let block = Block::default().borders(Borders::RIGHT).title(" Threads ");
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

/// 状态行文本：批次标题 + 任务进度。
pub(super) fn window_title(stream: &Path, rendered: &Rendered, keep_open: bool) -> String {
    let name = stream
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "batch".to_string());
    let total = rendered.tasks.len();
    let done = rendered
        .tasks
        .iter()
        .filter(|task| task.is_terminal())
        .count();
    let mut title = format!("子代理 · {name}");
    if total > 0 {
        title.push_str(&format!(" · {done}/{total}"));
    }
    if keep_open && rendered.finished {
        title.push_str(" · 已结束 · Esc 关闭");
    }
    title
}

/// 状态 → 中文状态词（窗口里的任务提示行用它）。
fn status_label(status: &str) -> &'static str {
    match status {
        "queued" => "等待中",
        "running" => "运行中",
        "waiting_approval" => "等待审批",
        "completed" => "完成",
        "failed" => "失败",
        "cancelled" => "已取消",
        _ => "进行中",
    }
}

/// 窗口终端：进入备用屏幕与原始模式，退出时无条件恢复原状。
///
/// 与 `main.rs` 里的 `TerminalGuard` 同一职责，但窗口进程没有内核、也没有需要自愈的
/// 工具子进程，因此只补上鼠标**拖动/移动**追踪序列（Windows 上 crossterm 的
/// `EnableMouseCapture` 只设 winapi 模式，不发 `?1003h`，滚轮之外的鼠标事件收不到）。
struct WindowTerminal {
    terminal: ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    viewport: ratatui::layout::Rect,
    scrollbar_drag: crate::ui::conversation::ScrollbarDrag,
}

impl WindowTerminal {
    /// 鼠标移动/拖动追踪的开与关（与 `main.rs` 的 `MOUSE_MOVE_ON/OFF` 同一组序列）。
    const MOUSE_MOVE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
    const MOUSE_MOVE_OFF: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

    fn start() -> Result<Self, String> {
        use crossterm::terminal::{
            disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
        };
        enable_raw_mode().map_err(|error| format!("进入原始模式失败：{error}"))?;
        let mut out = std::io::stdout();
        if let Err(error) = crossterm::execute!(out, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(format!("切换备用屏幕失败：{error}"));
        }
        let _ = write!(std::io::stdout(), "{}", Self::MOUSE_MOVE_ON);
        let _ = std::io::stdout().flush();
        let backend = ratatui::backend::CrosstermBackend::new(std::io::stdout());
        match ratatui::Terminal::new(backend) {
            Ok(terminal) => Ok(Self {
                terminal,
                viewport: ratatui::layout::Rect::default(),
                scrollbar_drag: crate::ui::conversation::ScrollbarDrag::default(),
            }),
            Err(error) => {
                let _ = crossterm::execute!(
                    std::io::stdout(),
                    DisableMouseCapture,
                    LeaveAlternateScreen
                );
                let _ = disable_raw_mode();
                Err(format!("初始化终端失败：{error}"))
            }
        }
    }

    fn draw<F>(&mut self, render: F) -> std::io::Result<()>
    where
        F: FnOnce(&mut ratatui::Frame),
    {
        self.terminal.draw(render).map(|_| ())
    }
}

impl Drop for WindowTerminal {
    fn drop(&mut self) {
        use crossterm::terminal::{disable_raw_mode, LeaveAlternateScreen};
        let mut out = std::io::stdout();
        let _ = write!(out, "{}", Self::MOUSE_MOVE_OFF);
        let _ = crossterm::execute!(out, DisableMouseCapture, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}
