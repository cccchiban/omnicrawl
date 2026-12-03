//! 由 `service.rs` 按职责拆出：子代理（Agent 定义）的清单与增删改。
//!
//! 定义本体是 Markdown + YAML frontmatter 文件，发现规则在
//! `omnicrawl_controllers::subagents::definitions`：项目 `.omnicrawl/agents` >
//! 项目兼容 `.agents/agents` > 用户 `~/.OmniCrawl/agents` > 包内内置，同名先到先得。
//! 这里只做两件事：把这份索引投影给界面；把界面的表单写成**项目层**的
//! `.omnicrawl/agents/<name>.md`（所以改一个内置角色＝在项目层立一份同名覆盖，
//! 不碰随包分发的模板）。

use std::path::PathBuf;

use omnicrawl_controllers::subagents::definitions::{
    parse_agent_definition, AgentDefinitionRegistry, MAX_SYSTEM_PROMPT_CHARS,
};

use super::*;

/// 子代理定义列表 + 发现阶段的诊断。
impl AgentService {
    /// `GET /agents/definitions`：当前工作区能看到的 Agent 定义（已按优先级覆盖）。
    pub fn subagent_definitions(&self) -> Value {
        let registry = self.agent_definition_registry();
        let definitions: Vec<Value> = registry
            .list_all()
            .into_iter()
            .map(|definition| {
                json!({
                    "name": definition.name,
                    "description": definition.description,
                    "source": definition.source,
                    "path": definition
                        .source_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    "model": definition.model,
                    "tools": definition.tools,
                    "permissionMode": definition.permission_mode,
                    "prompt": definition.system_prompt,
                    "promptChars": definition.system_prompt.chars().count(),
                })
            })
            .collect();
        let diagnostics: Vec<Value> = registry
            .diagnostics()
            .into_iter()
            .map(|diagnostic| {
                json!({
                    "kind": diagnostic.kind,
                    "message": diagnostic.message,
                    "path": diagnostic.path,
                })
            })
            .collect();
        json!({
            "definitions": definitions,
            "diagnostics": diagnostics,
            "directory": self.agent_definitions_directory().to_string_lossy().to_string(),
        })
    }

    /// `POST /agents/definitions`：新建或覆盖一份**项目层**定义。
    ///
    /// 写之前先落临时文件、用发现器同一条解析器读一遍：解析不过就把错误原样带回界面，
    /// 正式文件一个字都不动。
    pub fn save_subagent_definition(&self, draft: &Value) -> Result<Value, ApiError> {
        let name = text_field(draft, "name").to_lowercase();
        validate_agent_name(&name)?;
        let description = text_field(draft, "description").replace(['\n', '\r'], " ");
        let description = description.trim();
        if description.is_empty() {
            return Err(invalid_request("子代理需要一句描述：它决定主 Agent 什么时候委派。"));
        }
        if description.chars().count() > 300 {
            return Err(invalid_request("描述最多 300 字。"));
        }
        let prompt = text_field(draft, "prompt");
        if prompt.trim().is_empty() {
            return Err(invalid_request("提示词不能为空：子代理整段系统提示词就写在这里。"));
        }
        if prompt.chars().count() > MAX_SYSTEM_PROMPT_CHARS {
            return Err(invalid_request(format!(
                "提示词最多 {MAX_SYSTEM_PROMPT_CHARS} 字，当前 {} 字。",
                prompt.chars().count()
            )));
        }
        let model = text_field(draft, "model");
        let permission_mode = text_field(draft, "permissionMode");
        if !permission_mode.is_empty()
            && !["delegated-read-only", "explicit-command-allowlist", "standard"]
                .contains(&permission_mode.as_str())
        {
            return Err(invalid_request(
                "permissionMode 只能是 delegated-read-only / explicit-command-allowlist / standard。",
            ));
        }
        let tools: Vec<String> = text_field(draft, "tools")
            .split([',', '，', '\n'])
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .map(str::to_string)
            .collect();
        if tools.len() > 64 {
            return Err(invalid_request("工具列表最多 64 项。"));
        }

        let directory = self.agent_definitions_directory();
        std::fs::create_dir_all(&directory)
            .map_err(|error| io_failed(format!("建目录失败：{}，{error}", directory.display())))?;
        let target = directory.join(format!("{name}.md"));
        let temporary = directory.join(format!(".{name}.md.tmp"));
        let content = render_definition(&name, description, &prompt, &model, &permission_mode, &tools);
        std::fs::write(&temporary, content.as_bytes())
            .map_err(|error| io_failed(format!("写临时文件失败：{}，{error}", temporary.display())))?;
        if let Err(error) = parse_agent_definition(&temporary, "project") {
            let _ = std::fs::remove_file(&temporary);
            return Err(invalid_request(format!(
                "这份定义解析不过，没有保存：{}",
                error.message()
            )));
        }
        std::fs::rename(&temporary, &target)
            .map_err(|error| io_failed(format!("落盘失败：{}，{error}", target.display())))?;
        Ok(self.subagent_definitions())
    }

    /// `DELETE /agents/definitions/{name}`：删掉项目层、兼容层与用户层里的同名文件。
    ///
    /// 内置层不删：那是随包分发的模板，删了下次更新还会回来。要压掉内置角色，
    /// 就在「新建/编辑」里落一份同名定义（同名时项目层优先）。
    pub fn delete_subagent_definition(&self, name: &str) -> Result<Value, ApiError> {
        let name = name.trim().to_lowercase();
        validate_agent_name(&name)?;
        let registry = self.agent_definition_registry();
        let Some(definition) = registry.get(&name) else {
            return Err(ApiError::new(
                "NOT_FOUND",
                format!("没有找到子代理：{name}"),
                StatusCode::NOT_FOUND,
                None,
            ));
        };
        if definition.source == "builtin" {
            return Err(invalid_request(format!(
                "{name} 是内置子代理，不能删。要改它，就在「编辑」里存一份同名定义（同名时项目层优先）。"
            )));
        }
        let file_name = format!("{name}.md");
        let mut removed = 0usize;
        for directory in self.agent_definition_directories() {
            let path = directory.join(&file_name);
            if path.is_file() {
                std::fs::remove_file(&path)
                    .map_err(|error| io_failed(format!("删除失败：{}，{error}", path.display())))?;
                removed += 1;
            }
        }
        if removed == 0 {
            return Err(invalid_request(format!(
                "没有找到 {name}.md：这份定义可能来自内置层。"
            )));
        }
        Ok(self.subagent_definitions())
    }

    fn agent_definition_registry(&self) -> AgentDefinitionRegistry {
        let mut registry = AgentDefinitionRegistry::with_located_builtin(None);
        registry.discover(&self.workspace_root());
        registry
    }

    /// 界面写入的位置：工作区 `.omnicrawl/agents`（优先级最高的一层）。
    fn agent_definitions_directory(&self) -> PathBuf {
        self.workspace_root().join(".omnicrawl").join("agents")
    }

    /// 可删的三层目录（不含内置）。
    fn agent_definition_directories(&self) -> Vec<PathBuf> {
        let workspace = self.workspace_root();
        let home = self.options.env.home().to_path_buf();
        vec![
            workspace.join(".omnicrawl").join("agents"),
            workspace.join(".agents").join("agents"),
            home.join(".OmniCrawl").join("agents"),
        ]
    }
}

/// `<name>.md` 的正文：frontmatter 只写非默认项，正文就是子代理的整段系统提示词。
fn render_definition(
    name: &str,
    description: &str,
    prompt: &str,
    model: &str,
    permission_mode: &str,
    tools: &[String],
) -> String {
    let mut text = String::from("---\n");
    text.push_str(&format!("name: {name}\n"));
    // 描述里有冒号、引号、井号都正常：统一转成双引号标量，解析器按同一套规则读回来。
    text.push_str(&format!("description: {}\n", quoted(description)));
    let model = model.trim();
    if !model.is_empty() && !model.eq_ignore_ascii_case("inherit") {
        text.push_str(&format!("model: {}\n", quoted(model)));
    }
    if !permission_mode.is_empty() {
        text.push_str(&format!("permissionMode: {permission_mode}\n"));
    }
    if !tools.is_empty() {
        text.push_str("tools:\n");
        for tool in tools {
            text.push_str(&format!("  - {}\n", quoted(tool)));
        }
    }
    text.push_str("---\n\n");
    text.push_str(prompt.trim());
    text.push('\n');
    text
}

/// YAML 双引号标量：反斜杠与引号各自转义。
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn text_field(draft: &Value, key: &str) -> String {
    draft
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// 名字即文件名：只允许小写字母、数字与单连字符（与发现器的规则一致）。
fn validate_agent_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty() {
        return Err(invalid_request("子代理需要一个名字。"));
    }
    if name.chars().count() > 64 {
        return Err(invalid_request("名字最多 64 个字符。"));
    }
    let allowed = name
        .chars()
        .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-');
    if !allowed || name.starts_with('-') || name.ends_with('-') {
        return Err(invalid_request(
            "名字只能用小写字母、数字和连字符（例如 code-review），它就是文件名。",
        ));
    }
    Ok(())
}

fn invalid_request(message: impl Into<String>) -> ApiError {
    ApiError::new(
        "INVALID_REQUEST",
        message.into(),
        StatusCode::BAD_REQUEST,
        None,
    )
}

fn io_failed(message: impl Into<String>) -> ApiError {
    ApiError::new(
        "AGENT_DEFINITION_IO",
        message.into(),
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 我们自己拼的 frontmatter 必须能被发现器原样读回来：转义、数组、正文都不能变形。
    #[test]
    fn rendered_definition_parses_back() {
        let directory = std::env::temp_dir().join("omnicrawl-agents-render-test");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("demo-agent.md");
        let content = render_definition(
            "demo-agent",
            "审查：正确性与 \"回归\" 风险",
            "你是子代理。\n只读不改。",
            "gpt-5.1",
            "standard",
            &["read".to_string(), "grep".to_string()],
        );
        std::fs::write(&path, content).unwrap();
        let parsed = parse_agent_definition(&path, "project").expect("拼出来的定义应当可解析");
        assert_eq!(parsed.name, "demo-agent");
        assert_eq!(parsed.description, "审查：正确性与 \"回归\" 风险");
        assert_eq!(parsed.tools, vec!["read".to_string(), "grep".to_string()]);
        assert_eq!(parsed.model, "gpt-5.1");
        assert!(parsed.system_prompt.contains("只读不改"));
        std::fs::remove_file(&path).ok();
    }
}
