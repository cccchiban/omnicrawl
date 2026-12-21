//! 工作区工具执行体：路径安全、读取、写入、替换、命令、后台监控、工作日志、记忆、联网、视觉与注册表。
//!
//! 语义基准是 `omnicrawl/workspace/tools.py`（工作区文件/搜索/命令的共享实现）、
//! `omnicrawl/workspace/monitor.py`（后台命令监控）、`omnicrawl/worklog/__init__.py`
//! （工作日志读写与索引）、`omnicrawl/agent/toolkit/memory_tools.py`（记忆工具）、
//! `omnicrawl/agent/toolkit/image_tools.py`（本机图片读取）、`omnicrawl/net/`（搜索与抓取）与
//! `omnicrawl/agent/controllers/tools/implementations.py`（工具包装）。已搬入 `read` /
//! `read_image` / `write_file` / `Edit_file` / `bash` / `powershell` / `worklog` 等执行体。
//! 工具表、参数归一化、Schema 校验与压缩复用内核已搬好的 `omnicrawl-controllers`。

pub mod advisor;
pub mod arguments;
#[cfg(windows)]
pub(crate) mod bundled_rg;
pub mod charset;
pub mod client_hints;
pub mod command;
pub mod config_tool;
pub mod cookies;
pub mod decision_choice;
pub mod decision_prune;
pub mod decision_search;
pub mod edit;
pub mod error;
pub mod fetch_metadata;
// 第三方抓取接口的适配（`[fetcher] engine`）：与本地抓取同一套传输，只换取正文的那一段。
pub mod fetch_engines;
pub mod fetcher;
// git_native 仍通过这个私有模块截断输出。
mod git {
    pub(super) fn bound_text(text: &str) -> String {
        let total = text.chars().count();
        if total <= 12_000 {
            return text.to_owned();
        }
        let head: String = text.chars().take(4_000).collect();
        let tail: String = text.chars().skip(total - 8_000).collect();
        format!("{head}\n…（git 输出已截断，共 {total} 字符）\n{tail}")
    }
}
pub mod git_native;
pub mod hsts;
pub mod http_cache;
pub mod image_gen;
pub mod memory;
pub mod monitor;
pub mod paths;
pub mod read;
pub mod read_image;
pub mod referrer;
pub mod registry;
pub mod sample;
pub mod skills;
pub mod suggestion;
pub mod timing;
pub mod tls_transport;
pub mod tts;
pub mod web_rank;
pub mod web_search;
pub mod web_transport;
pub mod windows;
pub mod worklog;
pub(crate) mod worklog_vector;
pub mod write;

pub use advisor::AdvisorOptions;
pub use cookies::{CookieJar, SharedJar};
pub use decision_choice::{
    chosen_option, custody_options_from_config, ChoiceClient, CustodyContext, CustodyOptions,
};
pub use decision_prune::{
    evicted_call_ids_for, prune_options_from_config, PruneChannel, PruneClient, PruneOptions,
};
pub use decision_search::{rerank_options_from_config, RerankClient, RerankOptions};
pub use error::{ToolError, ToolOutcome};
pub use fetch_engines::{remote_fetch_options_from_config, RemoteFetchOptions};
pub use fetcher::{fetch_batch, tls_session_cache_from_config, FetchBatch, FetcherOptions};
pub use image_gen::{image_gen_options_from_config, ImageGenOptions};
pub use memory::MemoryOptions;
pub use monitor::MonitorManager;
pub use paths::WorkspacePaths;
pub use registry::{RegistryOptions, ToolRegistry, IMPLEMENTED_TOOLS};
pub use suggestion::{
    build_skill_suggestion_prompt, insert_suggestions, keyword_client, keyword_client_from_config,
    parse_skill_names_reply, read_skill_md_excerpt, skill_prompt_entry, split_suggestion,
    suggest_options_from_config, suggestion_lines, truncate_skill_md_chars, KeywordChannel,
    KeywordClient, SkillPromptEntry, SkillSource, SuggestKeywords, SuggestOptions,
    SuggestionDecisionChannel, SuggestionRuntimeContext, SKILL_MD_MAX_CHARS,
    SKILL_SUGGESTION_PREFIX,
};
pub use timing::{
    call_timeout_seconds, deadline_after_seconds, explicit_timeout_seconds, is_shell_tool,
    tool_interrupted_result, DEFAULT_SHELL_TIMEOUT_SECONDS,
};
pub use tls_transport::TlsWebTransport;
pub use tts::{tts_backend, TtsOptions};
pub use web_search::{web_search_options_from_config, WebSearchOptions};
pub use web_transport::{WebError, WebErrorKind, WebRequest, WebResponse, WebTransport};
pub use worklog::WorklogBase;
