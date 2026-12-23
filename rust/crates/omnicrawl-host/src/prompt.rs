//! 提示词装配：AGENTS.md 合并、Skill 索引、模式模板与 system prompt 组装。
//!
//! 对映 Python `agent/controllers/tools/building.py` 的 `_system_prompt` / `_load_agents_instructions`
//! 与 `agent/core.py` 的启动期准备。判定与文案在 [`omnicrawl_controllers`] 与
//! [`omnicrawl_extensions::skill`]，这里只做宿主侧的 I/O：读模板、读 AGENTS.md、扫 Skill 目录。
//!
//! 模板优先从磁盘目录读取（可执行文件祖先里的
//! `rust/assets/templates`（仓库检出）与 `omnicrawl/templates`（已发布载荷）），读不到时用
//! 编译期内嵌的同一份文本——脱离 Python 宿主分发时不必再带模板目录，行为与 Python 逐字一致。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use omnicrawl_config::core::runtime::{global_agents_path, ConfigEnvironment};
use omnicrawl_config::features::cli_registry::{load_cli_registry, CliRegistration};
use omnicrawl_config::features::skills::load_skills_config;
use omnicrawl_controllers::building::{
    advisor_guidelines_block, normalize_mode_name, system_prompt_with_mode,
};
use omnicrawl_controllers::shared::AGENTS_INSTRUCTIONS_FILE;
use omnicrawl_controllers::turn::prompt_context::{
    build_context_messages, build_system_prompt, format_active_skills_for_context, ActiveSkill,
    ContextMessageInputs,
};
use omnicrawl_extensions::skill::{Skill, SkillManager, SkillMeta};
use serde_json::Value;

/// 模板目录覆盖。
/// Agent 临时目录的默认展示路径（与 Python `_agent_temp_dir_display` 的兜底同值）。
pub const DEFAULT_AGENT_TEMP_DIR: &str = ".omnicrawl/.agent_tmp";

const EMBEDDED_SYSTEM_PROMPT: &str =
    include_str!("../../../../rust/assets/templates/system_prompt.md");
const EMBEDDED_PLAN_PROMPT: &str = include_str!("../../../../rust/assets/templates/plan.md");
const EMBEDDED_PROGRAMMING_PROMPT: &str =
    include_str!("../../../../rust/assets/templates/programming.md");
const EMBEDDED_SOLVE_PROMPT: &str = include_str!("../../../../rust/assets/templates/solve.md");
const EMBEDDED_SPEAKING_STYLE_PROMPT: &str =
    include_str!("../../../../rust/assets/templates/speaking-style.md");
const EMBEDDED_DEEPSEARCH_PROMPT: &str =
    include_str!("../../../../rust/assets/templates/deepsearch.md");

/// 一次提示词装配所需的宿主输入。
pub struct PromptOptions {
    pub workspace_root: PathBuf,
    pub agent_temp_dir: String,
    pub workspace_detection_summary: String,
    /// 未给 `--system-prompt` 时用模板；给了则整段替换（与 Python 的显式覆盖同义）。
    pub system_prompt_override: Option<String>,
    /// 顾问运行期是否生效（决定是否追加顾问使用准则）。
    pub advisor_active: bool,
    pub advisor_blacklisted: bool,
    /// 启动时即生效的模式（空表示不给）。
    pub mode: String,
}

impl PromptOptions {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            agent_temp_dir: DEFAULT_AGENT_TEMP_DIR.to_string(),
            workspace_detection_summary: String::new(),
            system_prompt_override: None,
            advisor_active: false,
            advisor_blacklisted: false,
            mode: String::new(),
        }
    }
}

/// 装配好的提示词运行时：system prompt、上下文消息与当前活动模式。
pub struct PromptRuntime {
    template: String,
    advisor_block: String,
    mode_name: String,
    mode_prompt: String,
    workspace_root: PathBuf,
    agent_temp_dir: String,
    workspace_detection_summary: String,
    skill_manager: Option<SkillManager>,
    templates_dir: Option<PathBuf>,
    extra_skill_paths: Vec<String>,
    /// 常驻 Skill 名称：每一轮都注入正文，按顺序拼接。
    resident_skills: Vec<String>,
    /// 无人值守入口追加的额外约束（触发接口的「没有人在终端前」等）。
    ///
    /// 放在装配结果之后而不是模板里：模板对所有入口共用，而这条约束只对无人值守入口成立。
    /// 用 `Mutex` 承载：`system_prompt()` 取 `&self`（它被 `runner_options` 借走），
    /// 而追加段要能在装配之后单独设置。
    system_prompt_append: Mutex<String>,
    env: ConfigEnvironment,
}

impl PromptRuntime {
    /// 读模板、合并 AGENTS.md 并扫描 Skill 目录。
    pub fn load(env: &ConfigEnvironment, options: PromptOptions) -> Result<Self, String> {
        let templates_dir = locate_templates_dir(env);
        let template = match options.system_prompt_override.as_deref() {
            Some(text) if !text.trim().is_empty() => {
                build_system_prompt(text).map_err(|error| error.message().to_string())?
            }
            _ => {
                let raw = read_template(templates_dir.as_deref(), "system_prompt.md")
                    .unwrap_or_else(|| EMBEDDED_SYSTEM_PROMPT.to_string());
                build_system_prompt(&raw).map_err(|error| error.message().to_string())?
            }
        };
        let advisor_block =
            advisor_guidelines_block(options.advisor_active, options.advisor_blacklisted)
                .to_string();
        let skills_config = load_skills_config(env, None).unwrap_or_default();
        let mut runtime = Self {
            template,
            advisor_block,
            mode_name: String::new(),
            mode_prompt: String::new(),
            workspace_root: options.workspace_root,
            agent_temp_dir: options.agent_temp_dir,
            workspace_detection_summary: options.workspace_detection_summary,
            skill_manager: None,
            templates_dir,
            extra_skill_paths: skills_config.extra_paths,
            resident_skills: skills_config.resident_skills,
            system_prompt_append: Mutex::new(String::new()),
            env: env.clone(),
        };
        runtime.discover_skills();
        if !options.mode.trim().is_empty() {
            runtime.activate_mode(&options.mode)?;
        }
        Ok(runtime)
    }

    /// 重新扫描 Skill 目录（工作区切换后调用）。
    pub fn discover_skills(&mut self) {
        let mut manager = SkillManager::new();
        manager.discover(
            Some(self.workspace_root.as_path()),
            &self.extra_skill_paths.clone(),
        );
        self.skill_manager = Some(manager);
    }

    /// 已发现的 Skill 索引条目。
    ///
    /// 供设置页、命令列表与 prompt cache 的 Skill 索引身份共用。
    pub fn skill_metas(&self) -> Vec<SkillMeta> {
        self.skill_manager
            .as_ref()
            .map(|manager| manager.list_all())
            .unwrap_or_default()
    }

    /// 发现阶段的诊断（路径不存在、同名冲突、名称不合法等）。
    pub fn skill_diagnostics(&self) -> Vec<omnicrawl_extensions::skill::SkillDiagnostic> {
        let mut diagnostics = self
            .skill_manager
            .as_ref()
            .map(|manager| manager.diagnostics())
            .unwrap_or_default();
        if let Some(name) = self
            .resident_skill_names()
            .iter()
            .find(|name| self.load_skill(name).is_none())
        {
            diagnostics.push(omnicrawl_extensions::skill::SkillDiagnostic::warning(
                format!("未找到常驻 Skill：{name}，已跳过正文注入。"),
                "skills.resident_skills",
            ));
        }
        diagnostics
    }

    /// 按名称取回完整 Skill（只读查索引，不重扫）。
    pub fn skill(&self, name: &str) -> Option<omnicrawl_extensions::skill::Skill> {
        self.skill_manager
            .as_ref()
            .and_then(|manager| manager.get(name))
    }

    /// 按名称取回完整 Skill；索引未命中时按当前工作区重扫一次，
    /// 覆盖「AI 在本会话内刚装好 Skill」的场景（对映 Python 的 `match_by_name`）。
    pub fn load_skill(&self, name: &str) -> Option<omnicrawl_extensions::skill::Skill> {
        if let Some(skill) = self.skill(name) {
            return Some(skill);
        }
        let mut manager = SkillManager::new();
        manager.discover(
            Some(self.workspace_root.as_path()),
            &self.extra_skill_paths.clone(),
        );
        manager.get(name)
    }

    /// 活动 Skill 的正文块（`/skill:<名>` 命中时注入本轮上下文）。
    pub fn active_skill_context(&self, name: &str) -> Option<String> {
        let skill = self.load_skill(name)?;
        Some(active_skill_context_for(&skill))
    }

    /// 当前常驻 Skill 的名称（按配置顺序，空表示不常驻）。
    pub fn resident_skill_names(&self) -> &[String] {
        &self.resident_skills
    }

    /// 常驻 Skill 的正文块；一个都取不到时不注入。
    ///
    /// 名字在配置里但本机装不上（Skill 被删、路径没配）时按「跳过这一条」处理：
    /// 常驻是加成而不是硬依赖，缺一条不该让整轮对话起不来。
    fn resident_skill_context(&self) -> Option<String> {
        let loaded: Vec<Skill> = self
            .resident_skills
            .iter()
            .filter_map(|name| self.load_skill(name))
            .collect();
        if loaded.is_empty() {
            return None;
        }
        let skills: Vec<&Skill> = loaded.iter().collect();
        Some(active_skill_context_for_all(&skills))
    }

    /// 常驻 Skill 的检索命中结果（prompt cache 身份、建议展示共用）。
    pub fn resident_skill_matches(&self) -> Vec<omnicrawl_extensions::skill::SkillMatchResult> {
        self.resident_skills
            .iter()
            .filter_map(|name| self.load_skill(name))
            .map(|skill| omnicrawl_extensions::skill::SkillMatchResult {
                skill,
                score: 1.0,
                reason: "常驻 Skill".to_string(),
            })
            .collect()
    }

    /// 整份替换常驻列表：任何一条装不上都整体拒绝（先把话说明白，别静默丢一半）。
    pub fn set_resident_skills(&mut self, names: &[String]) -> Result<(), String> {
        let mut resolved: Vec<String> = Vec::with_capacity(names.len());
        for name in names {
            let name = name.trim();
            if name.is_empty() || resolved.iter().any(|kept| kept == name) {
                continue;
            }
            if self.load_skill(name).is_none() {
                return Err(format!("未找到 Skill：{name}。"));
            }
            resolved.push(name.to_string());
        }
        self.resident_skills = resolved;
        Ok(())
    }

    pub fn active_skill_messages_for(
        &self,
        has_tools: bool,
        name: &str,
    ) -> Result<Vec<Value>, String> {
        let name = name.trim();
        let manual = self
            .load_skill(name)
            .ok_or_else(|| format!("未找到 Skill：{name}。"))?;
        // 常驻在前、手动在后；同名时手动那次顶掉常驻那一份，不重复注入。
        let mut loaded: Vec<Skill> = self
            .resident_skills
            .iter()
            .filter(|resident| resident.as_str() != name)
            .filter_map(|resident| self.load_skill(resident))
            .collect();
        loaded.push(manual);
        let skills: Vec<&Skill> = loaded.iter().collect();
        self.build_context_messages_with(has_tools, Some(&active_skill_context_for_all(&skills)))
    }

    /// 当前活动模式（未启用时为空串，与 Python 的 `active_mode` 同义）。
    pub fn active_mode(&self) -> &str {
        self.mode_name.as_str()
    }

    /// 加载并启用模式模板；失败时保持原状态（与 Python 的先读后写一致）。
    pub fn activate_mode(&mut self, mode: &str) -> Result<String, String> {
        let normalized = normalize_mode_name(mode).map_err(|error| error.message().to_string())?;
        let file_name = format!("{normalized}.md");
        let prompt = match read_template(self.templates_dir.as_deref(), &file_name) {
            Some(text) => text,
            None => builtin_mode_prompt(&normalized)
                .map(str::to_string)
                .ok_or_else(|| {
                    // 与 Python 的文案同形：包内模板确实缺这个文件。
                    let path = self
                        .templates_dir
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("templates"))
                        .join(&file_name);
                    format!(
                        "读取模式模板 {normalized}.md 失败：{} 不存在。",
                        path.display()
                    )
                })?,
        };
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() {
            return Err(format!("模式模板 {normalized}.md 不能为空。"));
        }
        self.mode_name = normalized.clone();
        self.mode_prompt = prompt;
        Ok(normalized)
    }

    /// 关闭当前模式：只清模式块，基础提示词、顾问准则与上下文消息保持不变。
    ///
    /// 返回被关闭的模式标识（本来就未启用时为空串）。
    pub fn deactivate_mode(&mut self) -> String {
        let previous = std::mem::take(&mut self.mode_name);
        self.mode_prompt.clear();
        previous
    }

    /// 基础 system prompt + 顾问准则 + 活动模式提示词 + 调用方追加的约束。
    pub fn system_prompt(&self) -> String {
        let base = system_prompt_with_mode(
            &self.template,
            &self.advisor_block,
            &self.mode_name,
            &self.mode_prompt,
        );
        let append = self
            .system_prompt_append
            .lock()
            .map(|guard| guard.trim().to_string())
            .unwrap_or_default();
        if append.is_empty() {
            return base;
        }
        format!("{}\n\n{}", base.trim_end(), append)
    }

    /// 追加一段只对本入口成立的系统约束（空串表示不追加）。
    ///
    /// 已生效的追加段可以再改，后一次覆盖前一次。取 `&self` 是为了能通过
    /// `Arc<PromptRuntime>` 直接设置，不必重建整份装配结果。
    pub fn set_system_prompt_append(&self, append: impl Into<String>) {
        let append = append.into();
        if let Ok(mut guard) = self.system_prompt_append.lock() {
            *guard = append;
        }
    }

    /// system 之外的上下文消息：项目规范、Skill、工具能力说明与运行环境。
    ///
    /// `has_tools` 由调用方按当前工具表给出（工具开关会改这张表）。
    pub fn context_messages(&self, has_tools: bool) -> Result<Vec<Value>, String> {
        let resident = self.resident_skill_context();
        self.build_context_messages_with(has_tools, resident.as_deref())
    }

    /// 本轮命中活动 Skill 时的上下文消息（`/skill:<名>` 手动调用用）。
    pub fn active_skill_messages(
        &self,
        has_tools: bool,
        active_skill_context: &str,
    ) -> Result<Vec<Value>, String> {
        self.build_context_messages_with(has_tools, Some(active_skill_context))
    }

    /// 可用 Skill 名称列表（元数据 `name`，按名称排序）。
    fn available_skill_names(&self) -> Vec<String> {
        self.skill_metas()
            .into_iter()
            .map(|meta| meta.name)
            .collect()
    }

    /// 已登记的 CLI 注册表（`cli_registry.toml`）。
    ///
    /// 每次装配上下文都重新读盘：模型在本会话里用 `config_edit` 登记的新 CLI，
    /// 下次装配（新会话、技能切换或设置变更触发）即可见。读盘失败不阻断对话。
    fn registered_clis(&self) -> Vec<CliRegistration> {
        load_cli_registry(&self.env, None).unwrap_or_default()
    }

    /// 上下文消息装配的统一实现：注入可用 Skill 名称列表、已登记 CLI 注册表、
    /// 常驻或本轮活动 Skill 正文。
    ///
    /// Skill 目录只把元数据里的 `name` 整理成列表注入上下文，不再整份注入描述与正文；
    /// 需要介绍与位置时仍由 `skill_search` 按作用域与关键词按需检索。
    fn build_context_messages_with(
        &self,
        has_tools: bool,
        active_skill_context: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        let project_instructions = self.project_instructions()?;
        let available_skill_names = self.available_skill_names();
        let registered_clis = self.registered_clis();
        let messages = build_context_messages(&ContextMessageInputs {
            workspace_root: &self.workspace_root.to_string_lossy(),
            project_instructions: &project_instructions,
            available_skill_names: &available_skill_names,
            registered_clis: &registered_clis,
            active_skill_context,
            has_tools,
            agent_temp_dir: &self.agent_temp_dir,
            workspace_detection_summary: &self.workspace_detection_summary,
        });
        Ok(messages)
    }

    /// 合并用户级与项目级 AGENTS.md；项目级排在后面并优先。
    ///
    /// 读文件失败（非 UTF-8 或权限）按 Python 同文案报错，由调用方决定是否阻断启动。
    pub fn project_instructions(&self) -> Result<String, String> {
        Self::project_instructions_for(&self.env, &self.workspace_root)
    }

    pub(crate) fn project_instructions_for(
        env: &ConfigEnvironment,
        root: &Path,
    ) -> Result<String, String> {
        let paths = [
            ("用户级", global_agents_path(env)),
            ("项目级", root.join(AGENTS_INSTRUCTIONS_FILE)),
        ];
        let mut sections: Vec<String> = Vec::new();
        for (scope, path) in paths {
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(&path)
                .map_err(|error| format!("读取{scope} {AGENTS_INSTRUCTIONS_FILE} 失败：{error}"))?;
            let content = String::from_utf8(bytes)
                .map_err(|_| format!("{scope} {AGENTS_INSTRUCTIONS_FILE} 必须是 UTF-8 文本。"))?;
            let content = content.trim();
            if !content.is_empty() {
                sections.push(format!("【{scope} AGENTS.md】\n{content}"));
            }
        }
        if sections.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "用户级规则提供默认协作约束；项目级规则针对当前工作区，项目级规则优先。\n\n{}",
            sections.join("\n\n")
        ))
    }
}

/// 把一条已加载的 Skill 转成活动技能正文块（`/skill:<名>` 命中时注入）。
pub fn active_skill_context_for(skill: &Skill) -> String {
    active_skill_context_for_all(&[skill])
}

fn active_skill_context_for_all(skills: &[&Skill]) -> String {
    let locations: Vec<String> = skills
        .iter()
        .map(|skill| skill.meta.source_path.to_string_lossy().into_owned())
        .collect();
    let inputs: Vec<ActiveSkill<'_>> = skills
        .iter()
        .zip(&locations)
        .map(|(skill, location)| ActiveSkill {
            name: &skill.meta.name,
            scope: &skill.meta.scope,
            description: &skill.meta.description,
            location,
            body: &skill.body,
        })
        .collect();
    format_active_skills_for_context(&inputs)
}

/// 模板目录：可执行文件祖先里的 `rust/assets/templates`（仓库检出）
/// 与 `omnicrawl/templates`（已发布载荷）。
pub fn locate_templates_dir(_env: &ConfigEnvironment) -> Option<PathBuf> {
    let mut base = std::env::current_exe().ok();
    while let Some(path) = base {
        base = path.parent().map(PathBuf::from);
        let Some(directory) = base.as_ref() else {
            break;
        };
        // 仓库检出里的新家优先（脱离 Python 包树后的单一来源），再落到已发布载荷的旧布局。
        let candidate = directory.join("rust").join("assets").join("templates");
        if candidate.join("system_prompt.md").is_file() {
            return Some(candidate);
        }
        let candidate = directory.join("omnicrawl").join("templates");
        if candidate.join("system_prompt.md").is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 读模板文件；目录缺失或文件不存在时返回 `None`（由调用方决定回落内嵌文本）。
fn read_template(dir: Option<&Path>, file_name: &str) -> Option<String> {
    let dir = dir?;
    let path = dir.join(file_name);
    let bytes = std::fs::read(path).ok()?;
    String::from_utf8(bytes).ok()
}

/// 编译期内嵌的模式模板：模板目录缺失时用它兜底，保证模式切换不依赖磁盘。
pub fn builtin_mode_prompt(mode: &str) -> Option<&'static str> {
    match mode {
        "plan" => Some(EMBEDDED_PLAN_PROMPT),
        "programming" => Some(EMBEDDED_PROGRAMMING_PROMPT),
        "solve" => Some(EMBEDDED_SOLVE_PROMPT),
        "speaking-style" => Some(EMBEDDED_SPEAKING_STYLE_PROMPT),
        "deepsearch" => Some(EMBEDDED_DEEPSEARCH_PROMPT),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> PromptOptions {
        let mut options = PromptOptions::new(std::env::temp_dir().join("oc-prompt-ws"));
        options.agent_temp_dir = ".omnicrawl/.agent_tmp".to_string();
        options
    }

    /// 仓库检出里模板目录的优先级：`rust/assets/templates` 必须先于旧的 `omnicrawl/templates`
    /// （后者只剩「已发布载荷」的兼容角色，脱离 Python 包树后会被删掉）。
    #[test]
    fn templates_dir_prefers_rust_assets() {
        // 隔离环境：不读进程变量，避免本机环境把用例带偏。
        let env = ConfigEnvironment::new("bundle", "test");
        let found = locate_templates_dir(&env).expect("仓库检出里应能找到模板目录");
        assert!(found.join("system_prompt.md").is_file(), "{found:?}");
        assert!(
            found
                .to_string_lossy()
                .replace('\\', "/")
                .ends_with("rust/assets/templates"),
            "应优先命中 rust/assets/templates：{found:?}"
        );
    }

    #[test]
    fn append_block_is_tail_of_system_prompt_only_when_set() {
        let env = ConfigEnvironment::from_process();
        let runtime = PromptRuntime::load(&env, options()).expect("装配提示词");
        let base = runtime.system_prompt();
        assert!(!base.contains("本次会话由外部事件触发"));

        runtime.set_system_prompt_append("本次会话由外部事件触发，没有人在终端前。");
        let with_append = runtime.system_prompt();
        assert!(with_append.starts_with(base.trim_end()));
        assert!(with_append.trim_end().ends_with("没有人在终端前。"));

        // 空串等于撤掉追加段。
        runtime.set_system_prompt_append("   ");
        assert_eq!(runtime.system_prompt(), base);
    }

    #[test]
    fn system_prompt_keeps_embedded_body_and_appends_mode() {
        let env = ConfigEnvironment::from_process();
        let mut runtime = PromptRuntime::load(&env, options()).expect("装配提示词");
        let base = runtime.system_prompt();
        // 模板正文里本来就有“提示词末尾可能追加 <active_mode_prompt …>”这句规范，
        // 因此只断言末尾没有真的追加区块。
        assert!(base.contains("OmniCrawl"), "内嵌模板应可用：{base}");
        assert!(!base.trim_end().ends_with("</active_mode_prompt>"));

        runtime.activate_mode("plan").expect("启用计划模式");
        let with_mode = runtime.system_prompt();
        assert!(with_mode.starts_with(base.as_str()));
        assert!(with_mode.contains("<active_mode_prompt name=\"plan\">"));
        assert!(with_mode.trim_end().ends_with("</active_mode_prompt>"));
    }

    #[test]
    fn programming_mode_appends_the_coding_guidelines() {
        let env = ConfigEnvironment::from_process();
        let mut runtime = PromptRuntime::load(&env, options()).expect("装配提示词");
        runtime.activate_mode("programming").expect("启用编程模式");
        let prompt = runtime.system_prompt();
        assert!(prompt.contains("<active_mode_prompt name=\"programming\">"));
        assert!(prompt.contains("Think Before Coding"));
        assert!(prompt.trim_end().ends_with("</active_mode_prompt>"));
    }

    #[test]
    fn solve_mode_appends_the_answer_structure() {
        let env = ConfigEnvironment::from_process();
        let mut runtime = PromptRuntime::load(&env, options()).expect("装配提示词");
        runtime.activate_mode("solve").expect("启用解题模式");
        let prompt = runtime.system_prompt();
        assert!(prompt.contains("<active_mode_prompt name=\"solve\">"));
        assert!(prompt.contains("## 标准作答"));
        assert!(prompt.trim_end().ends_with("</active_mode_prompt>"));
    }

    #[test]
    fn speaking_style_mode_can_be_switched_off_again() {
        let env = ConfigEnvironment::from_process();
        let mut runtime = PromptRuntime::load(&env, options()).expect("装配提示词");
        let base = runtime.system_prompt();
        assert_eq!(runtime.active_mode(), "");

        runtime
            .activate_mode("speaking-style")
            .expect("启用简洁回复模式");
        assert_eq!(runtime.active_mode(), "speaking-style");
        let with_mode = runtime.system_prompt();
        assert!(with_mode.contains("<active_mode_prompt name=\"speaking-style\">"));
        assert!(with_mode.contains("最多十行"));

        assert_eq!(runtime.deactivate_mode(), "speaking-style");
        assert_eq!(runtime.active_mode(), "");
        assert_eq!(runtime.system_prompt(), base, "关闭后应回到基础提示词");
    }

    #[test]
    fn builtin_mode_prompt_covers_selectable_modes() {
        assert!(builtin_mode_prompt("plan").is_some());
        assert!(builtin_mode_prompt("programming").is_some());
        assert!(builtin_mode_prompt("solve").is_some());
        assert!(builtin_mode_prompt("speaking-style").is_some());
        assert!(builtin_mode_prompt("deepsearch").is_some());
        assert!(builtin_mode_prompt("unknown-mode").is_none());
    }

    #[test]
    fn advisor_block_only_when_active() {
        let env = ConfigEnvironment::from_process();
        let mut inactive = options();
        inactive.advisor_active = false;
        assert!(!PromptRuntime::load(&env, inactive)
            .expect("装配")
            .system_prompt()
            .contains("使用准则"));

        let mut active = options();
        active.advisor_active = true;
        assert!(PromptRuntime::load(&env, active)
            .expect("装配")
            .system_prompt()
            .contains("顾问策略（advisor）使用准则"));
    }

    #[test]
    fn context_messages_carry_runtime_context_without_agents_file() {
        let env = ConfigEnvironment::from_process();
        let runtime = PromptRuntime::load(&env, options()).expect("装配");
        let messages = runtime.context_messages(true).expect("上下文消息");
        let contents: Vec<String> = messages
            .iter()
            .map(|message| message["content"].as_str().unwrap().to_string())
            .collect();
        // 运行环境始终排在最后；项目规范只在工作区/用户级有 AGENTS.md 时出现
        // （测试用的临时工作区没有，用户级文件是否存在取决于本机）。
        let last = contents.last().expect("至少一条上下文消息");
        assert!(last.starts_with("<runtime_context"), "{last}");
        assert!(last.contains(".omnicrawl/.agent_tmp"));
        // 没有工具面时不注入工具能力说明。
        let without_tools = runtime.context_messages(false).expect("上下文消息");
        assert_eq!(without_tools.len(), messages.len() - 1);
    }

    #[test]
    fn context_messages_carry_registered_clis_from_registry_file() {
        let root =
            std::env::temp_dir().join(format!("oc-cli-registry-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let env = ConfigEnvironment::new(&root, "test");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let runtime =
            PromptRuntime::load(&env, PromptOptions::new(&workspace)).expect("装配提示词");
        let before = runtime.context_messages(false).expect("上下文消息");
        assert!(
            before.iter().all(|message| !message["content"]
                .as_str()
                .unwrap_or("")
                .contains("<registered_clis")),
            "空注册表不产生 CLI 消息"
        );

        omnicrawl_config::features::cli_registry::upsert_cli_registration(
            &env,
            "gh",
            "GitHub CLI：操作仓库",
            None,
        )
        .expect("登记 CLI");
        let messages = runtime.context_messages(false).expect("上下文消息");
        let contents: Vec<String> = messages
            .iter()
            .map(|message| message["content"].as_str().unwrap_or("").to_string())
            .collect();
        let cli_message = contents
            .iter()
            .find(|content| content.starts_with("<registered_clis"))
            .expect("应注入 CLI 注册表消息");
        assert!(cli_message.contains("- gh：GitHub CLI：操作仓库"), "{cli_message}");
        assert!(contents.last().unwrap().starts_with("<runtime_context"));

        // 模型用 config_edit 改写注册表后，下次装配直接读到新介绍。
        let args = serde_json::json!({
            "action": "set",
            "file": "cli_registry",
            "path": "clis.gh.description",
            "value": "GitHub CLI：新版介绍",
        });
        let applied = crate::tools::config_tool::config_edit(
            &env,
            args.as_object().expect("参数是对象"),
        )
        .expect("config_edit 写入注册表");
        assert!(applied.contains("GitHub CLI：新版介绍"), "{applied}");
        let updated = runtime.context_messages(false).expect("上下文消息");
        assert!(updated.iter().any(|message| message["content"]
            .as_str()
            .unwrap_or("")
            .contains("GitHub CLI：新版介绍")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_mode_name_is_rejected_with_python_wording() {
        let env = ConfigEnvironment::from_process();
        let mut runtime = PromptRuntime::load(&env, options()).expect("装配");
        let error = runtime.activate_mode("Plan Mode").expect_err("非法模式名");
        assert_eq!(error, "模式名称只能使用小写字母、数字和单连字符。");
        assert_eq!(runtime.active_mode(), "");
    }

    /// 常驻回归用的临时工作区；`tag` 区分各测试用例——测试并行跑，
    /// 共用一个目录时先结束的用例会把别处的 Skill 文件删掉。
    fn resident_runtime(tag: &str) -> (PromptRuntime, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("oc-resident-prompt-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let env = ConfigEnvironment::new(&root, "test");
        omnicrawl_config::features::skills::save_resident_skills(&env, None, &[]).unwrap();
        let workspace = root.join("workspace");
        let mut runtime = PromptRuntime::load(&env, PromptOptions::new(&workspace)).unwrap();
        for (name, body) in [
            ("oc-resident-alpha", "ALPHA_INSTRUCTION"),
            ("oc-resident-beta", "BETA_INSTRUCTION"),
        ] {
            let directory = workspace.join(".omnicrawl/skills").join(name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: Resident skill regression test\n---\n{body}\n"
                ),
            )
            .unwrap();
        }
        runtime.discover_skills();
        (runtime, root)
    }

    fn skill_text(messages: Vec<Value>) -> String {
        messages
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter(|content| content.starts_with("<active_skill_instructions"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn resident_skills_remain_in_baseline_and_deduplicate_manual_calls() {
        let (mut runtime, root) = resident_runtime("baseline");
        assert!(runtime.resident_skill_names().is_empty());
        assert!(skill_text(runtime.context_messages(true).unwrap()).is_empty());
        runtime
            .set_resident_skills(&names(&["oc-resident-alpha"]))
            .unwrap();
        for _ in 0..2 {
            let text = skill_text(runtime.context_messages(true).unwrap());
            assert_eq!(text.matches("ALPHA_INSTRUCTION").count(), 1);
            assert!(!text.contains("BETA_INSTRUCTION"));
            assert!(text.contains("<authority_boundary>"));
        }
        let same = skill_text(
            runtime
                .active_skill_messages_for(true, "oc-resident-alpha")
                .unwrap(),
        );
        assert_eq!(same.matches("ALPHA_INSTRUCTION").count(), 1);
        let other = skill_text(
            runtime
                .active_skill_messages_for(true, "oc-resident-beta")
                .unwrap(),
        );
        assert_eq!(other.matches("ALPHA_INSTRUCTION").count(), 1);
        assert_eq!(other.matches("BETA_INSTRUCTION").count(), 1);
        runtime.activate_mode("programming").unwrap();
        let baseline = skill_text(runtime.context_messages(true).unwrap());
        assert!(baseline.contains("ALPHA_INSTRUCTION"));
        assert!(!baseline.contains("BETA_INSTRUCTION"));
        assert_eq!(runtime.resident_skill_matches().len(), 1);
        assert!(runtime
            .set_resident_skills(&names(&["oc-missing-resident"]))
            .is_err());
        assert_eq!(
            runtime.resident_skill_names(),
            names(&["oc-resident-alpha"]).as_slice()
        );
        runtime.set_resident_skills(&[]).unwrap();
        assert!(skill_text(runtime.context_messages(true).unwrap()).is_empty());
        assert!(runtime.resident_skill_matches().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multiple_resident_skills_are_injected_in_order_and_deduplicated() {
        let (mut runtime, root) = resident_runtime("multi");
        runtime
            .set_resident_skills(&names(&[
                " oc-resident-beta ",
                "oc-resident-alpha",
                "oc-resident-beta",
            ]))
            .unwrap();
        assert_eq!(
            runtime.resident_skill_names(),
            names(&["oc-resident-beta", "oc-resident-alpha"]).as_slice(),
            "顺序按配置保留，重复项丢掉"
        );
        let text = skill_text(runtime.context_messages(true).unwrap());
        assert_eq!(text.matches("BETA_INSTRUCTION").count(), 1);
        assert_eq!(text.matches("ALPHA_INSTRUCTION").count(), 1);
        assert!(
            text.find("BETA_INSTRUCTION") < text.find("ALPHA_INSTRUCTION"),
            "按常驻顺序拼接：{text}"
        );
        assert_eq!(runtime.resident_skill_matches().len(), 2);
        // 手动调用其中一个：常驻那一份被顶掉，另一条常驻照旧跟着。
        let manual = skill_text(
            runtime
                .active_skill_messages_for(true, "oc-resident-beta")
                .unwrap(),
        );
        assert_eq!(manual.matches("BETA_INSTRUCTION").count(), 1);
        assert_eq!(manual.matches("ALPHA_INSTRUCTION").count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovered_skill_names_are_injected_as_a_list() {
        let (runtime, root) = resident_runtime("names");
        let messages = runtime.context_messages(true).expect("上下文消息");
        let index = messages
            .iter()
            .filter_map(|message| message["content"].as_str())
            .find(|content| content.starts_with("<available_skills"))
            .expect("应注入可用 Skill 名称列表");
        assert!(index.contains("- oc-resident-alpha"), "{index}");
        assert!(index.contains("- oc-resident-beta"), "{index}");
        assert!(
            !index.contains("ALPHA_INSTRUCTION"),
            "只注入名称，不注入正文：{index}"
        );
        assert!(
            !index.contains("Resident skill regression test"),
            "只注入名称，不注入描述：{index}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_resident_skill_is_reported_without_blocking_context() {
        let root = std::env::temp_dir().join(format!("oc-missing-resident-{}", std::process::id()));
        let env = ConfigEnvironment::new(&root, "test");
        omnicrawl_config::features::skills::save_resident_skills(
            &env,
            None,
            &["oc-missing-resident".to_string()],
        )
        .unwrap();
        let runtime =
            PromptRuntime::load(&env, PromptOptions::new(root.join("workspace"))).unwrap();
        assert_eq!(
            runtime.resident_skill_names(),
            names(&["oc-missing-resident"]).as_slice()
        );
        assert!(runtime.context_messages(true).is_ok());
        assert!(runtime
            .skill_diagnostics()
            .iter()
            .any(|item| item.path == "skills.resident_skills"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
