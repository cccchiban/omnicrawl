//! 由 `service.rs` 按职责拆出，语义未变。

use super::*;

impl AgentService {
        pub(super) fn project_store(&self) -> Result<ProjectStore, ApiError> {
            let store = ProjectStore::open(self.session_root()?);
            store.ensure().map_err(session_store_error)?;
            Ok(store)
        }

        /// 启用主 Agent 模式（`/plan`）：重算 system prompt 与上下文消息后下发内核。
        ///
        /// 模式提示词由宿主装配（模板 + AGENTS.md + Skill），因此这里必须与握手走同一份装配
        /// 结果：先重建 [`PromptRuntime`] 再交给运行器下发。
        pub fn activate_mode(&self, mode: &str) -> Result<String, ApiError> {
            self.rebuild_prompt(mode).map(|(_, activated)| activated)
        }

        /// 关闭当前模式（`/speaking-style off`）：重算并下发不带模式区块的提示词。
        ///
        /// 返回被关闭的模式标识；本来就未启用时为空串（仍然下发一次，保持内核状态一致）。
        pub fn deactivate_mode(&self) -> Result<String, ApiError> {
            self.rebuild_prompt("").map(|(previous, _)| previous)
        }

        /// 当前已启用的模式标识；未装配提示词时为空串。
        pub fn active_mode(&self) -> String {
            self.runner
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().and_then(|runner| runner.prompt()))
                .map(|prompt| prompt.active_mode().to_string())
                .unwrap_or_default()
        }

        /// 连接器注入 system prompt 追加段（如 QQ 机器人的预设提示词）；空串表示撤掉。
        ///
        /// 追加段挂在装配结果上而不是改模板：连接器的平台身份只对这条通道成立，本地 TUI
        /// 不该跟着变成「你是一个 QQ 机器人」。文案先落在这里，再尝试即时下发——内核在整段
        /// 回合里都占着连接，`try_lock` 失败时不该把文案丢掉：后续任何一次装配重建
        /// （切模式、换工作区、重起内核）都会带着它一起发下去。
        pub fn set_prompt_append(&self, append: &str) -> Result<(), String> {
            let append = append.trim().to_string();
            if let Ok(mut slot) = self.prompt_append.lock() {
                *slot = append.clone();
            }
            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| "生成任务进行中，追加段已记录，将在下次重建提示词时生效。".to_string())?;
            let Some(runner) = guard.as_mut() else {
                return Err("提示词装配未启用，无法追加系统提示词。".to_string());
            };
            let Some(prompt) = runner.prompt() else {
                return Err("提示词装配未启用，无法追加系统提示词。".to_string());
            };
            prompt.set_system_prompt_append(&append);
            runner
                .apply_prompt(prompt, &mut |_| {})
                .map_err(|error| format!("下发提示词失败：{error}"))?;
            Ok(())
        }

        /// 当前生效的追加段（空串表示没有）。
        pub fn prompt_append(&self) -> String {
            self.prompt_append
                .lock()
                .map(|slot| slot.clone())
                .unwrap_or_default()
        }

        /// `GET /prompt/system`：当前装配好的 system prompt 与它所在的那套模板。
        ///
        /// 只读投影，不在这里重新拼：模板正文、顾问准则、模式区块与附加段已经由
        /// `PromptRuntime` 合成一段文本，界面照原样显示。`mode` 是活动模式（空串＝
        /// 未启用），`templates_dir` 为空表示这份构建用的是编译期内嵌模板。
        pub fn system_prompt_view(&self) -> Value {
            let prompt = self.options.prompt.as_ref();
            json!({
                "system_prompt": prompt
                    .map(|prompt| prompt.system_prompt())
                    .unwrap_or_default(),
                "mode": prompt
                    .map(|prompt| prompt.active_mode().to_string())
                    .unwrap_or_default(),
                "templates_dir": omnicrawl_host::prompt::locate_templates_dir(&self.options.env)
                    .map(|dir| dir.to_string_lossy().to_string())
                    .unwrap_or_default(),
                "append_chars": self.prompt_append().chars().count(),
            })
        }

        /// 以当前装配为底重建提示词并下发；`mode` 为空串表示不带模式区块。
        ///
        /// 返回 `(切换前的模式, 切换后的模式)`；第一次查询与重建在同一把锁内完成，
        /// 避免调用方为了读旧状态再取一次锁。
        pub(super) fn rebuild_prompt(&self, mode: &str) -> Result<(String, String), ApiError> {
            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| kernel_busy("生成任务进行中，暂不能切换模式。"))?;
            let Some(runner) = guard.as_mut() else {
                return Err(ApiError::service_unavailable());
            };
            let Some(current) = runner.prompt() else {
                return Err(ApiError::new(
                    "PROMPT_DISABLED",
                    "提示词装配未启用，无法切换模式。",
                    StatusCode::SERVICE_UNAVAILABLE,
                    None,
                ));
            };
            let previous = current.active_mode().to_string();
            // 以当前装配为底重建：模板、工作区与 Skill 目录都不变，只换活动模式。
            let mut options = PromptOptions::new(self.workspace_root());
            options.agent_temp_dir =
                agent_temp_dir_display(&self.options.env, &self.workspace_root());
            options.workspace_detection_summary =
                detect_project_context(&self.options.env, None).detection_summary();
            options.system_prompt_override = None;
            let advisor =
                omnicrawl_config::features::advisor::load_advisor_config(&self.options.env, None)
                    .unwrap_or_default();
            options.advisor_active = advisor.enabled;
            options.advisor_blacklisted = advisor
                .disabled_for_models
                .iter()
                .any(|name| *name == self.current_model());
            options.mode = mode.trim().to_string();
            let rebuilt = PromptRuntime::load(&self.options.env, options)
                .map_err(|error| prompt_failed(error.to_string()))?;
            // 重建会丢掉追加段（连接器注入的平台身份）：补回去再下发。
            let append = self.prompt_append();
            if !append.is_empty() {
                rebuilt.set_system_prompt_append(append);
            }
            let activated = mode.trim().to_string();
            runner
                .apply_prompt(Arc::new(rebuilt), &mut |_| {})
                .map_err(kernel_command_failed)?;
            Ok((previous, activated))
        }

        /// `POST /sessions/current/compact`：显式压缩当前会话，返回内核回执。
        pub fn compact_current_session(&self) -> Result<Value, ApiError> {
            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| kernel_busy("生成任务进行中，暂不能压缩会话。"))?;
            match guard.as_mut() {
                Some(runner) => runner.compact_session().map_err(kernel_command_failed),
                None => Err(ApiError::service_unavailable()),
            }
        }

        /// `GET /models`：当前 Provider 的模型列表，保证当前模型一定在列表里。
        ///
        /// 端点、请求头与超时由 `omnicrawl-config` 构造，这里只提供发请求的端口。
        pub fn model_options(&self) -> Result<Vec<ModelOption>, ApiError> {
            let llm = load_llm_config(self.environment()).map_err(model_list_failed)?;
            let options = detect_model_options(
                &llm,
                MODEL_LIST_TIMEOUT_SECONDS,
                &model_discovery::fetch_model_list,
            )
            .map_err(model_list_failed)?;
            Ok(ensure_current_model_option(&options, &self.current_model()))
        }

        /// 双列目录；`refresh=true` 时先清空发现缓存再重建（`POST /models/refresh`）。
        pub fn model_catalog(&self, refresh: bool) -> Result<Catalog, ApiError> {
            let env = self.environment();
            let llm = load_llm_config(env).map_err(model_catalog_failed)?;
            if refresh {
                self.options.discovery_cache.clear();
            }
            let request = CatalogRequest {
                config: Some(&llm),
                refresh,
                ..CatalogRequest::default()
            };
            let ports = CatalogPorts {
                discover: &model_discovery::discover_profile,
                cache: &self.options.discovery_cache,
            };
            build_catalog(env, &request, &ports).map_err(model_catalog_failed)
        }

        pub fn list_projects(&self) -> Result<Vec<ProjectEntry>, ApiError> {
            self.project_store()?
                .list_projects()
                .map_err(session_store_error)
        }

        /// 把会话索引里出现过的工作区补进项目列表（`projects.json`）。
        ///
        /// 会话本身不写项目表，`ProjectStore::scan_projects` 在生产代码里也没有调用点，
        /// 不在这里补一次，「项目」栏就永远是空数组，切根功能等于摆设。归并口径与
        /// `project_overview` 一致：在 git 工作树里的按仓库根聚合，非仓库目录（系统目录、
        /// 安装目录、构建产物）不登记。当前工作区由 `scan_projects` 的 `current_workspace`
        /// 兜底，因此刚换过去的目录即使只有一条空会话也会立刻出现在列表里。
        pub fn sync_projects(&self) -> Result<Vec<ProjectEntry>, ApiError> {
            let roots: Vec<String> = self
                .session_store()?
                .list_sessions()
                .map_err(session_store_error)?
                .into_iter()
                .map(|entry| entry.workspace_root)
                .collect();
            let roots = project_roots_from_sessions(&roots);
            let current = self.workspace_root().to_string_lossy().to_string();
            self.project_store()?
                .scan_projects(&roots, Some(&current), None)
                .map_err(session_store_error)
        }

        /// `GET /projects/overview`：显式项目 + 会话索引稳定目录的只读聚合。
        ///
        /// 会话计数只算有内容的会话：空占位不该把项目的会话数顶上去。
        pub fn project_overview(&self) -> Result<Vec<ProjectOverview>, ApiError> {
            let sessions = self
                .session_store()?
                .list_sessions_filtered(&SessionListQuery {
                    limit: 100,
                    include_archived: true,
                    exclude_empty_placeholders: true,
                    ..SessionListQuery::default()
                })
                .map_err(session_store_error)?;
            let entries: Vec<OverviewSessionEntry> = sessions
                .iter()
                .map(|entry| OverviewSessionEntry {
                    workspace_root: Some(entry.workspace_root.clone()),
                    updated_at: Some(entry.updated_at),
                    session_id: entry.session_id.clone(),
                    title: entry.title.clone(),
                })
                .collect();
            self.project_store()?
                .project_overview(&entries, None, 0)
                .map_err(session_store_error)
        }

        /// 创建项目：`path` 为空时落在工作区下按展示名派生的目录（与 Python 同规则）。
        pub fn create_project(&self, name: &str, path: &str) -> Result<ProjectEntry, ApiError> {
            let raw = path.trim();
            let resolved = if raw.is_empty() {
                self.workspace_root()
                    .join(project_directory_name(name))
                    .to_string_lossy()
                    .to_string()
            } else {
                raw.to_string()
            };
            self.project_store()?
                .create_project(name, &resolved, Some(utc_now()))
                .map_err(session_store_error)
        }

        pub fn import_project(&self, name: &str, path: &str) -> Result<ProjectEntry, ApiError> {
            self.project_store()?
                .import_project(name, path, Some(utc_now()))
                .map_err(session_store_error)
        }

        pub fn rename_project(&self, path: &str, name: &str) -> Result<ProjectEntry, ApiError> {
            self.project_store()?
                .rename_project(path, name, Some(utc_now()))
                .map_err(session_store_error)
        }

        pub fn pin_project(&self, path: &str, pinned: bool) -> Result<ProjectEntry, ApiError> {
            self.project_store()?
                .pin_project(path, pinned, Some(utc_now()))
                .map_err(session_store_error)
        }

        pub fn remove_project(&self, path: &str) -> Result<(), ApiError> {
            self.project_store()?
                .remove_project(path)
                .map_err(session_store_error)
        }

        /// `GET /history`：提示历史按时间倒序去重；`current_session_only` 只看当前会话。
        pub fn search_prompt_history(
            &self,
            query: &str,
            limit: i64,
            current_session_only: bool,
        ) -> Result<Vec<PromptHistoryEntry>, ApiError> {
            let session_id = if current_session_only {
                Some(self.current_session_id())
            } else {
                None
            };
            self.session_store()?
                .prompt_history()
                .search(None, session_id.as_deref(), query, limit)
                .map_err(session_store_error)
        }

        /// `GET /skills`：按工作区重新发现 Skill 索引（与 TUI 同源，不缓存到进程）。
        pub fn skills(&self) -> Vec<Map<String, Value>> {
            if let Some(prompt) = self.options.prompt.as_ref() {
                return prompt
                    .skill_metas()
                    .iter()
                    .map(|meta| meta.to_dict())
                    .collect();
            }
            let mut manager = SkillManager::new();
            let root = self.workspace_root();
            manager.discover(Some(root.as_path()), &self.skill_extra_paths());
            manager
                .list_all()
                .iter()
                .map(|meta| meta.to_dict())
                .collect()
        }

        /// `[skills].extra_paths`：读不到配置时按空处理（发现仍然可用）。
        pub(super) fn skill_extra_paths(&self) -> Vec<String> {
            omnicrawl_config::features::skills::load_skills_config(&self.options.env, None)
                .map(|config| config.extra_paths)
                .unwrap_or_default()
        }

        /// `POST /memory/clean`：清理项目级、当前会话级与用户级的过期记忆。
        pub fn clean_memory(&self) -> Result<Vec<String>, ApiError> {
            let user_root = user_data_root(self.options.env.home());
            let mut stores: Vec<(&str, PathBuf)> = vec![
                (
                    "project",
                    self.workspace_root().join(".omnicrawl/.oclmemory"),
                ),
                ("user", user_memory_root(&user_root)),
            ];
            // 会话 ID 非法时不清理会话级：拿空路径建 store 会打到一个不存在的位置。
            if let Ok(session_root) = session_memory_root(&user_root, &self.current_session_id()) {
                stores.push(("session", session_root));
            }
            let mut deleted: Vec<String> = Vec::new();
            for (scope, root) in stores {
                let store = MemoryStore::open(root);
                let removed = store
                    .clean_expired_memories()
                    .map_err(session_store_error)?;
                deleted.extend(removed.into_iter().map(|path| format!("{scope}:{path}")));
            }
            Ok(deleted)
        }

        /// CLI 注册表（`cli_registry.toml`）里的全部登记，按名称排序。
        pub fn cli_registrations(
            &self,
        ) -> Vec<omnicrawl_config::features::cli_registry::CliRegistration> {
            omnicrawl_config::features::cli_registry::load_cli_registry(&self.options.env, None)
                .unwrap_or_default()
        }

        /// 删除一条 CLI 登记并写回 `cli_registry.toml`。
        pub fn delete_cli_registration(&self, name: &str) -> Result<(), ApiError> {
            let name = name.trim();
            if name.is_empty() {
                return Err(ApiError::new(
                    "INVALID_REQUEST",
                    "CLI 名称不能为空。",
                    StatusCode::BAD_REQUEST,
                    None,
                ));
            }
            let removed = omnicrawl_config::features::cli_registry::remove_cli_registration(
                &self.options.env,
                name,
                None,
            )
            .map_err(|error| {
                ApiError::new(
                    "INVALID_REQUEST",
                    error.message(),
                    StatusCode::BAD_REQUEST,
                    None,
                )
            })?;
            if !removed {
                return Err(ApiError::new(
                    "NOT_FOUND",
                    format!("没有找到 CLI 登记：{name}"),
                    StatusCode::NOT_FOUND,
                    None,
                ));
            }
            // 删完立即重建一次提示词装配：CLI 注册表随上下文消息注入，不重建的话
            // 当前会话下一回合还会把已删的 CLI 当可用项告诉模型（与 TUI 的删除路径同效）。
            // 回合在途拿不到运行器锁时当场放弃，配置已经落盘，下次重建自然生效。
            let mode = self.active_mode();
            let _ = self.rebuild_prompt(&mode);
            Ok(())
        }

}

/// 会话工作区 → 项目根：在 git 工作树里的收仓库根，其余丢弃（去重排序）。
///
/// 只在某条会话里出现过一次的系统目录、安装目录、构建产物目录不该被登记成「项目」；
/// 非仓库目录靠 `scan_projects` 的当前工作区兜底进来，或将来走导入接口。
fn project_roots_from_sessions(workspace_roots: &[String]) -> Vec<String> {
    let mut roots: Vec<String> = workspace_roots
        .iter()
        .filter_map(|root| omnicrawl_session::git_root(root))
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

#[cfg(test)]
mod project_sync_tests {
    use super::project_roots_from_sessions;

    /// 会话里同时出现仓库子目录、仓库根和普通目录时：只留仓库根一条。
    #[test]
    fn session_roots_collapse_to_repository_root() {
        let base = std::env::temp_dir().join(format!(
            "omnicrawl-project-roots-{}",
            std::process::id()
        ));
        let repo = base.join("repo");
        let nested = repo.join("desktop").join("installer");
        let plain = base.join("plain-dir");
        std::fs::create_dir_all(repo.join(".git")).expect("建 .git");
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").expect("写 HEAD");
        std::fs::create_dir_all(&nested).expect("建子目录");
        std::fs::create_dir_all(&plain).expect("建普通目录");

        let roots = project_roots_from_sessions(&[
            nested.to_string_lossy().to_string(),
            repo.to_string_lossy().to_string(),
            plain.to_string_lossy().to_string(),
        ]);

        let expected =
            omnicrawl_session::normalize_project_path(&repo.to_string_lossy()).expect("归一化仓库根");
        assert_eq!(roots.len(), 1, "子目录归并、非仓库目录不入项目：{roots:?}");
        assert_eq!(roots[0].to_lowercase(), expected.to_lowercase());
        let _ = std::fs::remove_dir_all(&base);
    }
}
