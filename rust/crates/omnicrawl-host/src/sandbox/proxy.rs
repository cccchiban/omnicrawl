//! 沙盒的出网通道：宿主侧的本地 HTTP 代理。
//!
//! 为什么需要它：AppContainer 不给网络能力时**连回环都被拒**（实测超时）；给了
//! `internetClient` 那就是"能上任何网"，审批就没有着力点了。实测出来的最优组合是
//! **不给任何网络能力 + 只加回环豁免**：容器在内核层出不了网，唯一通路是打到本机这个代理，
//! 于是"能不能出网"完全由代理的判定决定，而且绕过代理的裸 `socket()` 是**失败**而非泄漏。
//!
//! 代理形态是 HTTP 代理（`HTTP_PROXY`/`HTTPS_PROXY` 注入），因为 `curl`、`pip`、`npm`、
//! `git http(s)`、`cargo`、`go mod` 都尊重它；同时起一个 **SOCKS5** 端口并以
//! `ALL_PROXY=socks5h://…` 注入，覆盖只认 SOCKS 的客户端（`ssh -o ProxyCommand`、
//! 部分 `git`/数据库/游戏/自定义 TCP 客户端）。两个端口共用同一套 [`Shared::decide`] 判定。
//! 覆盖不到的仍是裸 UDP 等非 TCP 协议——它们在容器里直接失败，这是清晰的边界，不是静默放行。
//!
//! 解析纪律：域名**先过策略/审批，再解析**；解析结果里只要出现私网 / 链路本地 / 回环映射等
//! 非公网地址就拒绝（防 DNS rebinding / 内网探测，除非 `allow_private` 或 `allow` 名单），
//! 连接时直连**已校验过的 IP**（不再按域名二次解析），消除检查与连接之间的 TOCTOU。
//!
//! 审批顺序严格照设计文档 §7.3：回环 → 已批准缓存 → 明确拒绝 → 策略（offline/ask/allowlist/online）。
//! 任何一步判定失败都**关闭**，不放行。

use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omnicrawl_config::features::sandbox::NetPolicy;

use super::{Sandbox, Verdict};

/// 单次读请求头的上限：够大以容纳常见请求，够小以挡住恶意长头。
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// 连接建立超时。沙盒内的客户端一般会自己重试，这里不设太长。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 审批请求：代理遇到 `ask` 策略、需要人（或上层）拍板时交出去的东西。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub host: String,
    pub port: u16,
    pub scheme: &'static str,
}

impl ApprovalRequest {
    /// 审批面板与日志里的展示形式。
    pub fn target(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// 一句话说明（给审批提示用）。
    pub fn describe(&self) -> String {
        format!("沙盒内的进程想连接 {}://{}", self.scheme, self.target())
    }
}

/// 审批回调：返回 `true` 表示放行。
///
/// 由宿主注入。**没有注入时 `ask` 一律拒绝**——网络审批的失败方向必须是关闭，
/// 否则"默认配置"等于静默放行。
pub type Approver = Arc<dyn Fn(&ApprovalRequest) -> bool + Send + Sync>;

/// 一个运行中的代理。
pub struct Proxy {
    port: u16,
    /// SOCKS5 端口；`[sandbox.net] socks5 = false` 时为 `None`。
    socks_port: Option<u16>,
    stop: Arc<AtomicBool>,
    approver: Option<Approver>,
    /// 本次会话已批准的 `host:port`。
    approved: Arc<Mutex<HashSet<String>>>,
    refused: Arc<Mutex<Vec<(String, String)>>>,
}

impl Proxy {
    /// 启动代理：绑定回环随机端口，后台线程接受连接。HTTP 与（默认开启的）SOCKS5 各一个端口。
    ///
    /// `approver` 为 `None` 时 `ask` 策略下的目标全部拒绝。
    pub fn start(sandbox: Arc<Sandbox>, approver: Option<Approver>) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("无法绑定回环代理端口：{error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("无法取得代理端口：{error}"))?
            .port();
        let socks_listener = if sandbox.config().net_socks5 {
            let listener = TcpListener::bind("127.0.0.1:0")
                .map_err(|error| format!("无法绑定回环 SOCKS5 端口：{error}"))?;
            let socks_port = listener
                .local_addr()
                .map_err(|error| format!("无法取得 SOCKS5 端口：{error}"))?
                .port();
            Some((listener, socks_port))
        } else {
            None
        };
        let socks_port = socks_listener.as_ref().map(|(_, socks_port)| *socks_port);
        let stop = Arc::new(AtomicBool::new(false));
        let approved = Arc::new(Mutex::new(HashSet::new()));
        let refused = Arc::new(Mutex::new(Vec::new()));

        let proxy = Self {
            port,
            socks_port,
            stop: Arc::clone(&stop),
            approver,
            approved: Arc::clone(&approved),
            refused: Arc::clone(&refused),
        };

        let shared = Arc::new(Shared {
            sandbox,
            approver: proxy.approver.clone(),
            approved,
            refused,
            stop: Arc::clone(&stop),
        });
        spawn_acceptor(listener, Arc::clone(&shared), |shared, stream| shared.handle(stream));
        if let Some((socks_listener, _)) = socks_listener {
            spawn_acceptor(socks_listener, shared, |shared, stream| {
                shared.handle_socks(stream)
            });
        }

        Ok(proxy)
    }

    /// 代理监听端口（注入 `HTTP_PROXY` 用）。
    pub fn port(&self) -> u16 {
        self.port
    }

    /// SOCKS5 监听端口（注入 `ALL_PROXY` 用）。
    pub fn socks_port(&self) -> Option<u16> {
        self.socks_port
    }

    /// 注入沙盒环境的代理地址。
    pub fn proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 注入沙盒环境的 SOCKS5 地址（`socks5h`：域名解析也交给代理解，保证解析结果同样被校验）。
    pub fn socks_url(&self) -> Option<String> {
        self.socks_port
            .map(|socks_port| format!("socks5h://127.0.0.1:{socks_port}"))
    }

    /// 本次会话已批准的目标（诊断用）。
    pub fn approved_targets(&self) -> Vec<String> {
        let mut targets: Vec<String> = self
            .approved
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default();
        targets.sort();
        targets
    }

    /// 被拒绝的目标及原因（诊断与 `/sandbox` 展示用）。
    pub fn refusals(&self) -> Vec<(String, String)> {
        self.refused
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 后台接受循环：每个连接一个线程，交给 `handler`。
fn spawn_acceptor<F>(listener: TcpListener, shared: Arc<Shared>, handler: F)
where
    F: Fn(&Shared, TcpStream) -> std::io::Result<()> + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            match incoming {
                Ok(stream) => {
                    let shared = Arc::clone(&shared);
                    let handler = Arc::clone(&handler);
                    std::thread::spawn(move || {
                        if let Err(error) = handler(&shared, stream) {
                            if error.kind() != ErrorKind::UnexpectedEof
                                && error.kind() != ErrorKind::ConnectionReset
                            {
                                shared.note_refusal("代理处理失败", &error.to_string());
                            }
                        }
                    });
                }
                Err(_) => break,
            }
        }
    });
}

/// 后台线程共享的状态。
struct Shared {
    sandbox: Arc<Sandbox>,
    approver: Option<Approver>,
    approved: Arc<Mutex<HashSet<String>>>,
    refused: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
}

impl Shared {
    fn note_refusal(&self, target: &str, reason: &str) {
        if let Ok(mut guard) = self.refused.lock() {
            // 只留最近若干条，避免长会话里无限增长。
            if guard.len() >= 256 {
                guard.remove(0);
            }
            guard.push((target.to_string(), reason.to_string()));
        }
    }

    /// 判定一个目标能否出网，并返回**已校验的**上游地址（连接时直连这些地址，不再按域名重解析）。
    ///
    /// 所有路径都经过这里，规则只有一处：策略判定 → 审批 → DNS 解析 → 私网 / rebinding 校验。
    fn decide(&self, host: &str, port: u16, scheme: &'static str) -> Result<Vec<SocketAddr>, String> {
        let target = format!("{host}:{port}");
        // 代理自己不能被代理：客户端把同一条连接指回来会成环。
        let verdict = self.sandbox.check_target(&target);
        match verdict {
            Verdict::Allow => {}
            Verdict::Deny(reason) => {
                self.note_refusal(&target, &reason);
                return Err(reason);
            }
            Verdict::Ask(reason) => {
                // 会话内已批准过同一目标，直接放行。
                let remembered = self
                    .approved
                    .lock()
                    .map(|guard| guard.contains(&target))
                    .unwrap_or(false);
                if !remembered {
                    match &self.approver {
                        Some(approver) => {
                            let request = ApprovalRequest {
                                host: host.to_string(),
                                port,
                                scheme,
                            };
                            if approver(&request) {
                                if let Ok(mut guard) = self.approved.lock() {
                                    guard.insert(target.clone());
                                }
                            } else {
                                self.note_refusal(&target, "审批被拒绝");
                                return Err(format!("{reason}（审批被拒绝）"));
                            }
                        }
                        // 没有审批通道时 ask 等于拒绝：默认配置不能变成静默放行。
                        None => {
                            self.note_refusal(&target, "ask 策略但没有审批通道");
                            return Err(format!("{reason}（无审批通道，按拒绝处理）"));
                        }
                    }
                }
            }
        }
        // 只有策略放行 / 审批通过后才做 DNS 解析：解析动作本身不会先于审批泄漏意图。
        let addrs = match resolve_target(host, port) {
            Ok(addrs) => addrs,
            Err(reason) => {
                self.note_refusal(&target, &reason);
                return Err(reason);
            }
        };
        // 解析完再校验一次：私网默认屏蔽 + DNS rebinding 兜底。
        let resolved = self
            .sandbox
            .check_resolved_target(&target, &addrs.iter().map(|addr| addr.ip()).collect::<Vec<_>>());
        if let Verdict::Deny(reason) = resolved {
            self.note_refusal(&target, &reason);
            return Err(reason);
        }
        Ok(addrs)
    }

    fn handle(&self, mut client: TcpStream) -> std::io::Result<()> {
        client.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        client.set_write_timeout(Some(CONNECT_TIMEOUT))?;
        let head = match read_head(&mut client)? {
            Some(head) => head,
            None => return Ok(()),
        };
        let request = match parse_request(&head) {
            Some(request) => request,
            None => {
                respond(&mut client, 400, "无法解析代理请求")?;
                return Ok(());
            }
        };

        match &request {
            Request::Connect { host, port } => {
                let addrs = match self.decide(host, *port, "https") {
                    Ok(addrs) => addrs,
                    Err(reason) => {
                        respond(&mut client, 403, &reason)?;
                        return Ok(());
                    }
                };
                let upstream = match connect_any(&addrs) {
                    Ok(stream) => stream,
                    Err(error) => {
                        respond(
                            &mut client,
                            502,
                            &format!("连接 {host}:{port} 失败：{error}"),
                        )?;
                        return Ok(());
                    }
                };
                upstream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
                upstream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
                client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
                client.flush()?;
                tunnel(client, upstream);
                Ok(())
            }
            Request::Absolute {
                method,
                uri,
                version,
                host,
                port,
                rest,
            } => {
                let addrs = match self.decide(host, *port, "http") {
                    Ok(addrs) => addrs,
                    Err(reason) => {
                        respond(&mut client, 403, &reason)?;
                        return Ok(());
                    }
                };
                let mut upstream = match connect_any(&addrs) {
                    Ok(stream) => stream,
                    Err(error) => {
                        respond(
                            &mut client,
                            502,
                            &format!("连接 {host}:{port} 失败：{error}"),
                        )?;
                        return Ok(());
                    }
                };
                upstream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
                upstream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
                // 转成 origin-form：代理只负责转发，不做内容改写。
                let origin = origin_form(uri);
                let mut forwarded = format!("{method} {origin} {version}\r\n").into_bytes();
                forwarded.extend_from_slice(rest.as_bytes());
                upstream.write_all(&forwarded)?;
                upstream.flush()?;
                tunnel(client, upstream);
                Ok(())
            }
        }
    }

    /// SOCKS5（RFC 1928）入口：只支持无认证 + CONNECT（CMD=0x01）。
    ///
    /// 域名解析交给代理做（客户端用 `socks5h` 或 ATYP=DOMAIN），这样私网 / rebinding
    /// 校验与 HTTP 代理走的是同一条判定路径，客户端本地解析绕过不了。
    fn handle_socks(&self, mut client: TcpStream) -> std::io::Result<()> {
        client.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        client.set_write_timeout(Some(CONNECT_TIMEOUT))?;
        // 握手：VER NMETHODS METHODS...
        let mut greeting = [0u8; 2];
        if client.read_exact(&mut greeting).is_err() || greeting[0] != SOCKS_VERSION {
            return Ok(());
        }
        let mut methods = vec![0u8; greeting[1] as usize];
        if greeting[1] > 0 && client.read_exact(&mut methods).is_err() {
            return Ok(());
        }
        if !methods.contains(&SOCKS_AUTH_NONE) {
            let _ = client.write_all(&[SOCKS_VERSION, 0xFF]);
            return Ok(());
        }
        client.write_all(&[SOCKS_VERSION, SOCKS_AUTH_NONE])?;
        client.flush()?;

        // 请求：VER CMD RSV ATYP DST.ADDR DST.PORT
        let mut head = [0u8; 4];
        if client.read_exact(&mut head).is_err() {
            return Ok(());
        }
        if head[0] != SOCKS_VERSION {
            let _ = socks_reply(&mut client, SOCKS_REP_GENERAL_FAILURE);
            return Ok(());
        }
        let Some((host, port)) = read_socks_address(&mut client, head[3]) else {
            let _ = socks_reply(&mut client, SOCKS_REP_ADDRESS_NOT_SUPPORTED);
            return Ok(());
        };
        if head[1] != SOCKS_CMD_CONNECT {
            let _ = socks_reply(&mut client, SOCKS_REP_COMMAND_NOT_SUPPORTED);
            return Ok(());
        }
        let upstream = match self.decide(&host, port, "socks5") {
            Ok(addrs) => match connect_any(&addrs) {
                Ok(stream) => stream,
                Err(_) => {
                    let _ = socks_reply(&mut client, SOCKS_REP_CONNECTION_REFUSED);
                    return Ok(());
                }
            },
            // 规则拒绝（策略 / 私网 / 解析失败）统一回 0x02（not allowed by ruleset）。
            Err(_) => {
                let _ = socks_reply(&mut client, SOCKS_REP_NOT_ALLOWED);
                return Ok(());
            }
        };
        upstream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        upstream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
        socks_reply(&mut client, SOCKS_REP_SUCCEEDED)?;
        client.flush()?;
        tunnel(client, upstream);
        Ok(())
    }
}

/// 解析域名 / IP 字面量得到可连接地址。解析失败或空结果都算错误（按拒绝处理）。
fn resolve_target(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    match (host, port).to_socket_addrs() {
        Ok(iter) => {
            let addrs: Vec<SocketAddr> = iter.collect();
            if addrs.is_empty() {
                Err(format!("DNS 解析 {host} 无结果，按拒绝处理（防 DNS rebinding）"))
            } else {
                Ok(addrs)
            }
        }
        Err(error) => Err(format!(
            "DNS 解析 {host} 失败：{error}（按拒绝处理，防 DNS rebinding）"
        )),
    }
}

/// 依次尝试连接已校验过的地址（只在 DNS 解析结果内重试，不按域名重新解析）。
fn connect_any(addrs: &[SocketAddr]) -> std::io::Result<TcpStream> {
    let mut last_error = std::io::Error::new(ErrorKind::NotFound, "没有可连接的地址");
    for addr in addrs {
        match TcpStream::connect_timeout(addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

const SOCKS_VERSION: u8 = 0x05;
const SOCKS_AUTH_NONE: u8 = 0x00;
const SOCKS_CMD_CONNECT: u8 = 0x01;
const SOCKS_REP_SUCCEEDED: u8 = 0x00;
const SOCKS_REP_GENERAL_FAILURE: u8 = 0x01;
const SOCKS_REP_NOT_ALLOWED: u8 = 0x02;
const SOCKS_REP_CONNECTION_REFUSED: u8 = 0x05;
const SOCKS_REP_COMMAND_NOT_SUPPORTED: u8 = 0x07;
const SOCKS_REP_ADDRESS_NOT_SUPPORTED: u8 = 0x08;

/// 读 SOCKS5 请求里的地址与端口（ATYP 已在 `head[3]` 里）。
fn read_socks_address(client: &mut TcpStream, atyp: u8) -> Option<(String, u16)> {
    let host = match atyp {
        0x01 => {
            let mut octets = [0u8; 4];
            client.read_exact(&mut octets).ok()?;
            IpAddr::from(octets).to_string()
        }
        0x03 => {
            let mut length = [0u8; 1];
            client.read_exact(&mut length).ok()?;
            if length[0] == 0 {
                return None;
            }
            let mut name = vec![0u8; length[0] as usize];
            client.read_exact(&mut name).ok()?;
            String::from_utf8(name).ok()?
        }
        0x04 => {
            let mut octets = [0u8; 16];
            client.read_exact(&mut octets).ok()?;
            IpAddr::from(octets).to_string()
        }
        _ => return None,
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).ok()?;
    Some((host, u16::from_be_bytes(port)))
}

/// 回一条 SOCKS5 应答（BND.ADDR 固定 0.0.0.0:0）。
fn socks_reply(client: &mut TcpStream, code: u8) -> std::io::Result<()> {
    client.write_all(&[SOCKS_VERSION, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
}

/// 解析出来的代理请求。
#[derive(Debug)]
enum Request {
    /// `CONNECT host:port`（HTTPS）。
    Connect { host: String, port: u16 },
    /// 绝对 URI 形式（HTTP 代理）。
    Absolute {
        method: String,
        uri: String,
        version: String,
        host: String,
        port: u16,
        /// 除请求行外的其余头部与可能的正文起点。
        rest: String,
    },
}

/// 读完整请求头（到空行为止）。返回 `None` 表示对端在发头之前就关了。
fn read_head(client: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = client.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Ok(None);
        }
    }
    Ok(Some(String::from_utf8_lossy(&buffer).into_owned()))
}

/// 解析请求行与头部，得到目标。
fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let uri = parts.next()?.to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();

    // CONNECT 的 uri 就是 host:port。
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(&uri, 443)?;
        return Some(Request::Connect { host, port });
    }

    // 绝对 URI：http://host[:port]/path
    let (scheme, remainder) = uri.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") {
        // 非 http 的绝对 URI 不该出现在 HTTP 代理请求里。
        return None;
    }
    let (authority, path) = match remainder.find('/') {
        Some(index) => (&remainder[..index], &remainder[index..]),
        None => (remainder, "/"),
    };
    let (host, port) = split_host_port(authority, 80)?;
    let mut rest = String::new();
    for line in lines {
        rest.push_str(line);
        rest.push_str("\r\n");
    }
    let mut uri = String::from("http://");
    uri.push_str(authority);
    uri.push_str(path);
    Some(Request::Absolute {
        method,
        uri,
        version,
        host,
        port,
        rest,
    })
}

/// 拆 `host:port`；没有端口时用 `default_port`。
fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    // IPv6 字面量形如 `[::1]:443`。
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None => default_port,
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            Some((host.to_string(), port.parse().ok()?))
        }
        _ => Some((authority.to_string(), default_port)),
    }
}

/// 把绝对 URI 转成 origin-form（`/path?query`），转发给上游。
fn origin_form(uri: &str) -> String {
    let without_scheme = uri.split_once("://").map(|(_, rest)| rest).unwrap_or(uri);
    match without_scheme.find('/') {
        Some(index) => without_scheme[index..].to_string(),
        None => "/".to_string(),
    }
}

/// 双向泵数据，直到两端任一关闭。
fn tunnel(client: TcpStream, upstream: TcpStream) {
    let client_clone = match client.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    };
    let upstream_clone = match upstream.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    };
    let up = std::thread::spawn(move || {
        let mut source = client_clone;
        let mut sink = upstream_clone;
        let _ = std::io::copy(&mut source, &mut sink);
        let _ = sink.shutdown(Shutdown::Write);
    });
    let mut source = upstream;
    let mut sink = client;
    let _ = std::io::copy(&mut source, &mut sink);
    let _ = sink.shutdown(Shutdown::Write);
    let _ = up.join();
}

/// 回一条最小的错误响应。
fn respond(client: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let body = message.as_bytes();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    client.write_all(head.as_bytes())?;
    client.write_all(body)?;
    client.flush()
}

/// 让 `[sandbox.net]` 的四种策略在代理层生效所需的最小信息。
///
/// 只是为了把配置读出来做展示与校验；判定统一走 [`Sandbox::check_target`]。
pub fn policy_label(policy: NetPolicy) -> &'static str {
    policy.as_str()
}

/// 代理地址是否指向本机（注入 `NO_PROXY` 时用）。
pub fn is_local_address(address: &SocketAddr) -> bool {
    address.ip().is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_config::features::sandbox::{SandboxConfig, SandboxMode};

    fn sandbox_for_proxy(policy: NetPolicy) -> Arc<Sandbox> {
        let config = SandboxConfig {
            enabled: true,
            mode: SandboxMode::Off,
            net_policy: policy,
            ..SandboxConfig::default()
        };
        Arc::new(Sandbox::new(
            config,
            "/work",
            "/work/.omnicrawl/.agent_tmp",
        ))
    }

    #[test]
    fn http_connect_tunnels_to_loopback_server() {
        let echo = TcpListener::bind("127.0.0.1:0").expect("应能绑定回环");
        let echo_port = echo.local_addr().expect("回环地址").port();
        let echo_thread = std::thread::spawn(move || {
            let (mut stream, _) = echo.accept().expect("应能接受连接");
            let mut buffer = [0u8; 4];
            stream.read_exact(&mut buffer).expect("应能读到数据");
            stream.write_all(&buffer).expect("应能回写数据");
        });
        let proxy = Proxy::start(sandbox_for_proxy(NetPolicy::Ask), None).expect("代理应能启动");
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port())).expect("应能连上代理");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("设置超时");
        write!(
            client,
            "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        )
        .expect("写 CONNECT");
        let mut established = [0u8; 39];
        client
            .read_exact(&mut established)
            .expect("应读到 200 响应");
        assert_eq!(&established[..12], b"HTTP/1.1 200");
        client.write_all(b"ping").expect("写数据");
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).expect("应读到回显");
        assert_eq!(&echoed, b"ping");
        echo_thread.join().expect("echo 线程应正常结束");
    }

    #[test]
    fn socks5_connect_tunnels_to_loopback_server() {
        let echo = TcpListener::bind("127.0.0.1:0").expect("应能绑定回环");
        let echo_port = echo.local_addr().expect("回环地址").port();
        let echo_thread = std::thread::spawn(move || {
            let (mut stream, _) = echo.accept().expect("应能接受连接");
            let mut buffer = [0u8; 4];
            stream.read_exact(&mut buffer).expect("应能读到数据");
            stream.write_all(&buffer).expect("应能回写数据");
        });
        let proxy = Proxy::start(sandbox_for_proxy(NetPolicy::Ask), None).expect("代理应能启动");
        let socks_port = proxy.socks_port().expect("默认应启用 SOCKS5");
        let mut client = TcpStream::connect(("127.0.0.1", socks_port)).expect("应能连上代理");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("设置超时");
        // 握手：无认证。
        client.write_all(&[SOCKS_VERSION, 1, SOCKS_AUTH_NONE]).expect("握手");
        let mut auth = [0u8; 2];
        client.read_exact(&mut auth).expect("读握手应答");
        assert_eq!(auth, [SOCKS_VERSION, SOCKS_AUTH_NONE]);
        // CONNECT 127.0.0.1:echo_port（IPv4 ATYP）。
        let mut request = vec![SOCKS_VERSION, SOCKS_CMD_CONNECT, 0x00, 0x01, 127, 0, 0, 1];
        request.extend_from_slice(&echo_port.to_be_bytes());
        client.write_all(&request).expect("写 CONNECT");
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).expect("读 CONNECT 应答");
        assert_eq!(reply[0], SOCKS_VERSION);
        assert_eq!(reply[1], SOCKS_REP_SUCCEEDED);
        client.write_all(b"ping").expect("写数据");
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).expect("应读到回显");
        assert_eq!(&echoed, b"ping");
        echo_thread.join().expect("echo 线程应正常结束");
    }

    #[test]
    fn socks5_domain_target_is_resolved_by_proxy_and_loopback_is_tunneled() {
        // ATYP=DOMAIN 的 `localhost` 走代理解析：解析出回环仍放行（回环语义不变）。
        let echo = TcpListener::bind("127.0.0.1:0").expect("应能绑定回环");
        let echo_port = echo.local_addr().expect("回环地址").port();
        let echo_thread = std::thread::spawn(move || {
            let (mut stream, _) = echo.accept().expect("应能接受连接");
            let mut buffer = [0u8; 4];
            stream.read_exact(&mut buffer).expect("应能读到数据");
            stream.write_all(&buffer).expect("应能回写数据");
        });
        let proxy = Proxy::start(sandbox_for_proxy(NetPolicy::Ask), None).expect("代理应能启动");
        let mut client =
            TcpStream::connect(("127.0.0.1", proxy.socks_port().expect("SOCKS5 端口"))).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(&[SOCKS_VERSION, 1, SOCKS_AUTH_NONE]).unwrap();
        let mut auth = [0u8; 2];
        client.read_exact(&mut auth).unwrap();
        let host = b"localhost";
        let mut request = vec![SOCKS_VERSION, SOCKS_CMD_CONNECT, 0x00, 0x03, host.len() as u8];
        request.extend_from_slice(host);
        request.extend_from_slice(&echo_port.to_be_bytes());
        client.write_all(&request).unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(reply[1], SOCKS_REP_SUCCEEDED, "reply={reply:?}");
        client.write_all(b"ping").unwrap();
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"ping");
        echo_thread.join().unwrap();
    }

    #[test]
    fn private_targets_are_rejected_by_default_on_both_ports() {
        let proxy = Proxy::start(sandbox_for_proxy(NetPolicy::Online), None).expect("代理应能启动");
        // SOCKS5：10.1.2.3 是私网字面量 → 0x02（not allowed by ruleset）。
        let mut client =
            TcpStream::connect(("127.0.0.1", proxy.socks_port().expect("SOCKS5 端口"))).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(&[SOCKS_VERSION, 1, SOCKS_AUTH_NONE]).unwrap();
        let mut auth = [0u8; 2];
        client.read_exact(&mut auth).unwrap();
        client
            .write_all(&[SOCKS_VERSION, SOCKS_CMD_CONNECT, 0x00, 0x01, 10, 1, 2, 3, 0, 80])
            .unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(reply[1], SOCKS_REP_NOT_ALLOWED);

        // HTTP CONNECT：403，并在正文里说明如何显式放行。
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port())).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .write_all(b"CONNECT 10.1.2.3:443 HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut text = String::new();
        client.read_to_string(&mut text).unwrap();
        assert!(text.starts_with("HTTP/1.1 403"), "{text}");
        assert!(text.contains("allow_private"), "{text}");
    }

    #[test]
    fn socks5_can_be_disabled_by_config() {
        let config = SandboxConfig {
            enabled: true,
            mode: SandboxMode::Off,
            net_socks5: false,
            ..SandboxConfig::default()
        };
        let sandbox = Arc::new(Sandbox::new(config, "/work", "/work/.omnicrawl/.agent_tmp"));
        let proxy = Proxy::start(sandbox, None).expect("代理应能启动");
        assert!(proxy.socks_port().is_none());
    }

    #[test]
    fn connect_line_is_parsed_with_default_port() {
        let head = "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n";
        match parse_request(head) {
            Some(Request::Connect { host, port }) => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 443);
            }
            other => panic!("应当解析成 CONNECT：{other:?}"),
        }
    }

    #[test]
    fn connect_without_port_uses_443() {
        let head = "CONNECT example.com HTTP/1.1\r\n\r\n";
        match parse_request(head) {
            Some(Request::Connect { host, port }) => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 443);
            }
            other => panic!("应当解析成 CONNECT：{other:?}"),
        }
    }

    #[test]
    fn absolute_uri_is_parsed_into_host_and_path() {
        let head = "GET http://example.com:8080/a?b=1 HTTP/1.1\r\nHost: example.com\r\n\r\n";
        match parse_request(head) {
            Some(Request::Absolute {
                method,
                host,
                port,
                uri,
                ..
            }) => {
                assert_eq!(method, "GET");
                assert_eq!(host, "example.com");
                assert_eq!(port, 8080);
                assert_eq!(origin_form(&uri), "/a?b=1");
            }
            other => panic!("应当解析成绝对 URI：{other:?}"),
        }
    }

    #[test]
    fn absolute_uri_without_path_uses_root() {
        let head = "GET http://example.com HTTP/1.1\r\n\r\n";
        match parse_request(head) {
            Some(Request::Absolute { uri, port, .. }) => {
                assert_eq!(port, 80);
                assert_eq!(origin_form(&uri), "/");
            }
            other => panic!("应当解析成绝对 URI：{other:?}"),
        }
    }

    #[test]
    fn ipv6_authority_is_split_correctly() {
        let (host, port) = split_host_port("[::1]:8080", 80).expect("应当解析");
        assert_eq!(host, "::1");
        assert_eq!(port, 8080);
    }

    #[test]
    fn non_http_absolute_uri_is_rejected() {
        // `https://` 走 CONNECT，不该以绝对 URI 出现。
        assert!(parse_request("GET https://example.com/ HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn garbage_request_line_is_rejected() {
        assert!(parse_request("\r\n\r\n").is_none());
        assert!(parse_request("GET\r\n\r\n").is_none());
    }
}
