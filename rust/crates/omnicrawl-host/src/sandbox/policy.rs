use super::command::{
    collect_env_paths, command_paths, command_stem, command_targets, command_tokens,
    external_toolchain_reasons, looks_like_path, split_shell_segments,
};
use super::path_rules::{
    any_rule_matches, is_loopback, is_non_public_ip, is_within, matches_any, normalize, path_text,
    split_target,
};
use super::*;
impl Sandbox {
    // ── 判定 ─────────────────────────────────────────────────

    /// 路径的访问档（[`PathAccess`]）。
    ///
    /// 优先级：`deny`（一票否决）→ 临时目录（永远可写）→ 工作区（受 `read_only` 影响）
    /// → `writable` → `readable` → 拒绝。`writable` / `readable` / `deny` 都支持 glob。
    pub fn path_access(&self, path: &Path) -> PathAccess {
        if !self.is_on() {
            return PathAccess::Write;
        }
        let resolved = self.resolve(path);
        if self.matches_fs_rules(&self.config.deny, &resolved) {
            return PathAccess::None;
        }
        // `.omnicrawl/.agent_tmp` 与沙盒临时目录永远可写：工具链、输出物要落在这里，
        // 只读档也不该把它们冻住。
        let agent_tmp = self.root.join(".omnicrawl").join(".agent_tmp");
        if is_within(&resolved, &self.temp_dir)
            || is_within(&resolved, &self.sandbox_temp())
            || is_within(&resolved, &agent_tmp)
        {
            return PathAccess::Write;
        }
        if is_within(&resolved, &self.root) {
            return if self.config.read_only {
                PathAccess::Read
            } else {
                PathAccess::Write
            };
        }
        if self.matches_fs_rules(&self.config.writable, &resolved) {
            return PathAccess::Write;
        }
        if self.matches_fs_rules(&self.config.readable, &resolved) {
            return PathAccess::Read;
        }
        PathAccess::None
    }

    fn matches_fs_rules(&self, entries: &[String], resolved: &Path) -> bool {
        any_rule_matches(entries, resolved, &self.root)
    }

    /// 判定一个路径能不能读。
    pub fn check_read(&self, path: &Path) -> Verdict {
        let verdict = if !self.is_on() {
            Verdict::Allow
        } else {
            match self.path_access(path) {
                PathAccess::None => {
                    let resolved = self.resolve(path);
                    if self.matches_fs_rules(&self.config.deny, &resolved) {
                        Verdict::Deny(format!("{} 命中 `[sandbox.fs] deny`", path.display()))
                    } else {
                        Verdict::Deny(format!(
                            "{} 不在沙盒可读范围（工作区与 `[sandbox.fs]` 之外）",
                            path.display()
                        ))
                    }
                }
                PathAccess::Read | PathAccess::Write => Verdict::Allow,
            }
        };
        self.record(Kind::Read, path_text(path), &verdict);
        verdict
    }

    /// 判定一个路径能不能写。
    ///
    /// 注意 P0 里这是**软**判定：真正拦住写入的是 P1/P2 的 ACL。这里只负责"本会拦"。
    pub fn check_write(&self, path: &Path) -> Verdict {
        let verdict = if !self.is_on() {
            Verdict::Allow
        } else {
            match self.path_access(path) {
                PathAccess::Write => Verdict::Allow,
                PathAccess::Read => {
                    let resolved = self.resolve(path);
                    if is_within(&resolved, &self.root) && self.config.read_only {
                        Verdict::Deny(format!(
                            "{} 在工作区内，但当前是只读档（`[sandbox.fs] read_only = true`）",
                            path.display()
                        ))
                    } else {
                        Verdict::Deny(format!(
                            "{} 只有读授权（命中 `[sandbox.fs] readable`），不可写",
                            path.display()
                        ))
                    }
                }
                PathAccess::None => {
                    let resolved = self.resolve(path);
                    if self.matches_fs_rules(&self.config.deny, &resolved) {
                        Verdict::Deny(format!("{} 命中 `[sandbox.fs] deny`", path.display()))
                    } else {
                        Verdict::Deny(format!(
                            "{} 不在沙盒可写范围（工作区与 `[sandbox.fs] writable` 之外）",
                            path.display()
                        ))
                    }
                }
            }
        };
        self.record(Kind::Write, path_text(path), &verdict);
        verdict
    }

    /// 判定一个网络目标（`host:port`）。
    pub fn check_target(&self, target: &str) -> Verdict {
        let verdict = self.target_verdict(target);
        self.record(Kind::Net, target.to_string(), &verdict);
        verdict
    }

    fn target_verdict(&self, target: &str) -> Verdict {
        if !self.is_on() {
            return Verdict::Allow;
        }
        let (host, _port) = split_target(target);
        // 回环永远放行：本地 dev server、沙盒代理本身都在回环上。
        if is_loopback(host) {
            return Verdict::Allow;
        }
        // deny 优先于任何放行规则。
        if matches_any(host, &self.config.net_deny) {
            return Verdict::Deny(format!("命中 `[sandbox.net] deny`：{host}"));
        }
        // 非公网 IP 字面量（私网 / 链路本地 / CGNAT / 回环映射等）默认拒绝。
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            if is_non_public_ip(ip) && !self.private_target_allowed(host) {
                return Verdict::Deny(format!(
                    "目标 {host} 是非公网地址，默认屏蔽（可设 `[sandbox.net] allow_private = true` 或加入 `allow` 名单）"
                ));
            }
        }
        match self.config.net_policy {
            NetPolicy::Offline => Verdict::Deny("网络策略 offline".to_string()),
            NetPolicy::Online => Verdict::Allow,
            NetPolicy::Allowlist => {
                if matches_any(host, &self.config.net_allow) {
                    Verdict::Allow
                } else {
                    Verdict::Deny(format!("不在 `[sandbox.net] allow` 白名单：{host}"))
                }
            }
            NetPolicy::Ask => Verdict::Ask(format!("网络策略 ask：{target}")),
        }
    }

    /// 私网目标是否被显式放行（`allow_private = true` 或 host 命中 `allow` 名单）。
    fn private_target_allowed(&self, host: &str) -> bool {
        self.config.net_allow_private || matches_any(host, &self.config.net_allow)
    }

    /// 带 DNS 解析结果的目标判定：在纯策略判定之上加「私网默认屏蔽 + DNS rebinding 检查」。
    ///
    /// - `addrs` 为空（且 host 不是 IP 字面量）→ 视为解析失败，按拒绝处理（失败即关闭）；
    /// - 回环字面量（`localhost` / `127.x` / `::1`）沿用原语义，始终放行（本地 dev server
    ///   与沙盒代理自身都在回环上）；
    /// - 域名解析出的地址里只要有一个是非公网（含解析回 `127.0.0.1` 这种 rebinding 形态），
    ///   默认拒绝，除非 `[sandbox.net] allow_private = true` 或 host 命中 `allow` 名单。
    ///
    /// 代理在**拿到解析结果后**调用它，并且只连接这里校验过的地址（连接时不再按域名重解析），
    /// 避免「检查用公网 IP、连接时 DNS 换回内网 IP」的 TOCTOU。
    pub fn check_resolved_target(&self, target: &str, addrs: &[std::net::IpAddr]) -> Verdict {
        let verdict = self.resolved_verdict(target, addrs);
        self.record(Kind::Net, target.to_string(), &verdict);
        verdict
    }

    fn resolved_verdict(&self, target: &str, addrs: &[std::net::IpAddr]) -> Verdict {
        if !self.is_on() {
            return Verdict::Allow;
        }
        let (host, _port) = split_target(target);
        if is_loopback(host) {
            return Verdict::Allow;
        }
        let base = self.target_verdict(target);
        if let Verdict::Deny(reason) = base {
            return Verdict::Deny(reason);
        }
        // IP 字面量已在 `target_verdict` 里查过，这里只看域名解析结果。
        if host.parse::<std::net::IpAddr>().is_ok() {
            return base;
        }
        let Some(first) = addrs.first() else {
            return Verdict::Deny(format!(
                "{host} 的 DNS 解析失败，按拒绝处理（防 DNS rebinding）"
            ));
        };
        let _ = first;
        if !self.private_target_allowed(host) {
            if let Some(ip) = addrs.iter().find(|ip| is_non_public_ip(**ip)) {
                return Verdict::Deny(format!(
                    "{host} 解析到非公网地址 {ip}，默认屏蔽（防 DNS rebinding；可设 `[sandbox.net] allow_private = true` 或加入 `allow` 名单）"
                ));
            }
        }
        base
    }

    /// 相对路径按工作区根展开；`..` 在这里就被折掉，避免 `..\..\etc` 绕过前缀比较。
    fn resolve(&self, path: &Path) -> PathBuf {
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        normalize(&joined)
    }

    // ── dry-run 记录 ─────────────────────────────────────────

    fn record(&self, kind: Kind, subject: String, verdict: &Verdict) {
        // 关闭状态下不记录：保持"开关关了就零影响"。
        if !self.is_on() {
            return;
        }
        if verdict.is_allowed() && !self.config.net_log_all && kind == Kind::Net {
            return;
        }
        let Ok(mut decisions) = self.decisions.lock() else {
            return;
        };
        if decisions.len() >= self.max_decisions {
            return;
        }
        decisions.push(Decision {
            kind,
            subject,
            verdict: verdict.clone(),
        });
    }

    /// 取出并清空 dry-run 记录（`/sandbox` 与日志用）。
    pub fn take_decisions(&self) -> Vec<Decision> {
        self.decisions
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    /// 只看不取。
    pub fn decisions(&self) -> Vec<Decision> {
        self.decisions
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 只保留会被拦/待审批的条目——这是用户真正关心的"本会拦什么"。
    pub fn blocked_summary(&self) -> Vec<Decision> {
        self.decisions()
            .into_iter()
            .filter(|decision| !decision.verdict.is_allowed())
            .collect()
    }

    /// 一句话统计，`/sandbox` 用。
    pub fn dry_run_summary(&self) -> String {
        let decisions = self.decisions();
        if decisions.is_empty() {
            return "dry-run 暂无判定记录。".to_string();
        }
        let blocked = decisions
            .iter()
            .filter(|decision| !decision.verdict.is_allowed())
            .count();
        format!(
            "dry-run 已记录 {} 条判定，其中 {} 条会被拦或待审批。",
            decisions.len(),
            blocked
        )
    }

    // ── 命令级判定（P0 的对外入口）────────────────────────────

    /// 命令里涉及、且不在沙盒允许范围内的路径（去重并保持出现顺序）。
    ///
    /// 纯查询，无副作用：不写入 dry-run 的 `decisions`。
    pub fn blocked_paths_in_command(&self, command: &str) -> Vec<String> {
        if !self.is_on() {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        for candidate in command_paths(command) {
            let path = Path::new(&candidate);
            if self.path_access(path) != PathAccess::None {
                continue;
            }
            let resolved = path_text(&self.resolve(path));
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
        out
    }

    fn outside_paths(&self, tokens: &[String], blocked: &mut Vec<String>) {
        let Some(program) = tokens.first() else {
            return;
        };
        let stem = command_stem(program);
        let output_only = matches!(
            stem.as_str(),
            "echo" | "printf" | "write-output" | "write-host"
        );
        let writes = matches!(
            stem.as_str(),
            "set-content"
                | "add-content"
                | "out-file"
                | "new-item"
                | "remove-item"
                | "clear-content"
                | "rm"
                | "del"
                | "mkdir"
                | "touch"
                | "tee"
                | "chmod"
                | "chown"
                | "mv"
                | "move-item"
        );
        let copy = matches!(stem.as_str(), "cp" | "copy" | "copy-item" | "xcopy");
        let copy_switch = |arg: &str| {
            matches!(stem.as_str(), "copy" | "xcopy")
                && arg.starts_with('/')
                && arg.len() == 2
                && arg.as_bytes()[1].is_ascii_alphabetic()
        };
        let destination = if copy {
            tokens
                .iter()
                .rposition(|arg| !arg.starts_with('-') && !copy_switch(arg))
        } else {
            None
        };
        let mut redirect = false;
        for (index, token) in tokens.iter().enumerate() {
            if token == ">" {
                redirect = true;
                continue;
            }
            if !redirect && copy_switch(token) {
                continue;
            }
            let write = redirect || (index > 0 && (writes || destination == Some(index)));
            if output_only && index > 0 && !redirect {
                continue;
            }
            redirect = false;
            let value = token
                .split_once('=')
                .map_or(token.as_str(), |(_, value)| value);
            if value.contains("://") || value == "/dev/null" || value.starts_with("/dev/fd/") {
                continue;
            }
            let mut candidates = Vec::new();
            if tokens.get(index + 1).is_some_and(|next| next == "=") {
                continue;
            }
            collect_env_paths(value, &mut candidates);
            if looks_like_path(value) || value == ".." {
                candidates.push(value.to_owned());
            }
            for candidate in candidates {
                let path = Path::new(&candidate);
                let access = self.path_access(path);
                let allowed = if write {
                    access == PathAccess::Write
                } else {
                    access != PathAccess::None
                };
                if !allowed {
                    let resolved = path_text(&self.resolve(path));
                    if !blocked.contains(&resolved) {
                        blocked.push(resolved);
                    }
                }
            }
        }
    }

    /// 只预测执行前可识别的访问。未命中时仍由操作系统隔离。
    pub fn escape_reason_for_command(&self, command: &str) -> Option<String> {
        if !self.isolates() || command.trim().is_empty() {
            return None;
        }
        let mut reasons: Vec<String> = Vec::new();
        let mut blocked = Vec::new();
        for segment in split_shell_segments(command) {
            self.outside_paths(&command_tokens(&segment), &mut blocked);
        }
        if !blocked.is_empty() {
            reasons.push(format!(
                "命令涉及沙盒允许范围外的路径：{}",
                blocked.join("、")
            ));
        }
        for reason in external_toolchain_reasons(command) {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons.join("；"))
        }
    }

    /// 是否判定需要宿主执行授权（[`Self::escape_reason_for_command`] 的布尔形式）。
    pub fn requires_escape(&self, command: &str) -> bool {
        self.escape_reason_for_command(command).is_some()
    }

    /// 对一条 shell 命令做 dry-run 判定，返回要附在输出里的提示。
    ///
    /// 沙盒关闭或真隔离模式下都返回空串：关闭时无事可报，真隔离时拦截图件本身就够
    /// （P1 之后错误的措辞会是真实故障，而不是"本会拦"）。
    pub fn dry_run_notice_for_command(&self, command: &str) -> String {
        if !self.is_dry_run() {
            return String::new();
        }
        let mut found: Vec<Decision> = Vec::new();
        for path in command_paths(command) {
            // 命令里的路径既可能被读、也可能被写。两者都判一遍：
            // 只报"写"会漏掉「读走 ~/.ssh」这类外泄路径，而那恰恰最要紧。
            for (kind, verdict) in [
                (Kind::Read, self.check_read(Path::new(&path))),
                (Kind::Write, self.check_write(Path::new(&path))),
            ] {
                if !verdict.is_allowed() {
                    found.push(Decision {
                        kind,
                        subject: path.clone(),
                        verdict,
                    });
                }
            }
        }
        for target in command_targets(command) {
            let verdict = self.check_target(&target);
            if !verdict.is_allowed() {
                found.push(Decision {
                    kind: Kind::Net,
                    subject: target,
                    verdict,
                });
            }
        }
        if found.is_empty() {
            return String::new();
        }
        // 去重：同一条命令里重复出现的路径不必重复提示。
        let mut lines: Vec<String> = Vec::new();
        for decision in found {
            let entry = format!(
                "  - {} {}：{}",
                decision.kind.as_str(),
                decision.subject,
                decision.verdict.label()
            );
            if !lines.contains(&entry) {
                lines.push(entry);
            }
        }
        format!(
            "\n\n[sandbox dry-run] 若开启 appcontainer 隔离，本命令会涉及以下受限对象：\n{}",
            lines.join("\n")
        )
    }
}
