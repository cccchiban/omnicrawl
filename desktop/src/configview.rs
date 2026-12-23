//! 设置页「配置」部分的数据模型：段 → 键 → 值，以及每个键在界面上怎么呈现。
//!
//! 这一块对映 TUI 24 页设置里所有的纯配置页（模型参数、审批、工具、沙盒、记忆、
//! 工作日志、TTS、脱敏、持续运转、隔离工作区……）。后端只把 `config.toml` 如实铺开
//! 并脱敏，键的中文名、控件类型与可选项由这里决定，界面只按 `Control` 画。
//!
//! 为什么不直接把键名铺给用户看：`[context_compaction]` 里的
//! `minimum_turns_between_model_compactions` 这种名字，只有读过源码的人知道它指什么；
//! 「布尔值直接拨开关；其余类型点改后编辑」也把「该填什么」全推给了用户。这里给每个
//! 键一句中文名、一句说明和一个合适的控件（开关 / 下拉 / 数字步进 / 文本框），没收录
//! 的键仍会以原始形态出现在「其他设置」里，不会丢。

use serde_json::Value;

/// 配置页里的一行。
pub struct ConfigRow {
    /// 点分键，相对所在段（`net.policy` 这种）。
    pub key: String,
    /// `bool` / `int` / `float` / `string` / `array` / `table` / `datetime`。
    pub kind: String,
    /// 展示值：凭据已脱敏成 `******`。
    pub value: String,
    /// 凭据类：改动前要用户自己填新值。
    pub secret: bool,
}

/// 一个配置段。
pub struct ConfigSection {
    pub key: String,
    pub rows: Vec<ConfigRow>,
}

/// 一个设置项该用哪种控件。
pub enum Control {
    Switch,
    /// 下拉：值是 config 里的字符串，文本是给人看的。
    Choice(&'static [(&'static str, &'static str)]),
    Int {
        min: i64,
        max: i64,
        step: i64,
        unit: &'static str,
    },
    Float {
        min: f64,
        max: f64,
        step: f64,
        decimals: usize,
        unit: &'static str,
    },
    Text {
        placeholder: &'static str,
    },
    /// 凭据：只显示「已配置 / 未配置」，改动时重新输入。
    Secret,
    /// 列表：config 里是数组，界面按「、」读写。
    List {
        placeholder: &'static str,
    },
    /// 只读展示（当前模型这类由别的页面决定的值）。
    ReadOnly,
    /// 不显示值，只显示一句固定说明（表结构、清单这类没法按单值编辑的）。
    Fixed(&'static str),
}

/// 一个设置项在界面上的样子。
pub struct Field {
    /// 点分键，相对所在段。
    pub key: &'static str,
    /// 中文名。
    pub label: &'static str,
    /// 一句说明；空串就不显示。
    pub hint: &'static str,
    pub control: Control,
}

/// 一个配置段：中文名、说明、界面上的字段顺序。
pub struct SectionSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub note: &'static str,
    /// 这一段的某些键在别的页面维护（渠道、模型清单），这里只指路。
    pub elsewhere: &'static str,
    pub fields: &'static [Field],
}

// ---------------------------------------------------------------- 可选项

const EFFORT: &[(&str, &str)] = &[
    ("none", "关闭"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("xhigh", "超高"),
    ("max", "最大"),
];

const THINKING: &[(&str, &str)] = &[
    ("auto", "跟随模型"),
    ("enabled", "开启（先思考再回答）"),
    ("disabled", "关闭"),
];

const APPROVAL_MODES: &[(&str, &str)] = &[
    ("auto", "自动批准"),
    ("manual", "人工确认"),
    ("review", "自动审查"),
];

const WEB_ENGINES: &[(&str, &str)] = &[
    ("duckduckgo", "DuckDuckGo（免密钥）"),
    ("github", "GitHub（免密钥）"),
    ("arxiv", "arXiv（免密钥）"),
    ("huggingface", "Hugging Face（免密钥）"),
    ("tavily", "Tavily"),
    ("exa", "Exa"),
    ("firecrawl", "Firecrawl"),
    ("anysearch", "AnySearch"),
    ("tinyfish", "TinyFish"),
    ("deepseek", "DeepSeek"),
    ("grok", "Grok"),
    ("keenable", "Keenable"),
    ("mixed", "混合（多引擎并发合并）"),
    ("balanced", "负载均衡"),
];

const FETCH_ENGINES: &[(&str, &str)] = &[
    ("local", "本地抓取（免密钥）"),
    ("tavily", "Tavily"),
    ("exa", "Exa"),
    ("firecrawl", "Firecrawl"),
    ("anysearch", "AnySearch"),
    ("tinyfish", "TinyFish"),
    ("deepseek", "DeepSeek"),
    ("keenable", "Keenable"),
];

const IMAGE_PROVIDERS: &[(&str, &str)] = &[
    ("openai", "OpenAI"),
    ("gemini", "Gemini"),
    ("grok", "Grok"),
    ("dall-e-3", "DALL·E 3"),
    ("mj", "Midjourney"),
];

const IMAGE_SIZES: &[(&str, &str)] = &[
    ("auto", "自动"),
    ("1:1", "1:1 方图"),
    ("4:3", "4:3 横图"),
    ("3:4", "3:4 竖图"),
    ("16:9", "16:9 宽屏"),
    ("9:16", "9:16 竖屏"),
    ("3:2", "3:2 横图"),
    ("2:3", "2:3 竖图"),
    ("4:5", "4:5 竖图"),
    ("5:4", "5:4 横图"),
    ("21:9", "21:9 超宽"),
    ("1:4", "1:4 细长竖图"),
    ("4:1", "4:1 细长横图"),
    ("1:8", "1:8 超长竖图"),
    ("8:1", "8:1 超长横图"),
    ("1K", "1K 分辨率"),
    ("2K", "2K 分辨率"),
    ("4K", "4K 分辨率"),
    ("1024x1024", "1024×1024"),
    ("1792x1024", "1792×1024"),
    ("1024x1792", "1024×1792"),
];

const IMAGE_QUALITIES: &[(&str, &str)] = &[
    ("auto", "自动"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("standard", "标准（DALL·E 3）"),
    ("hd", "高清（DALL·E 3）"),
];

const IMAGE_FORMATS: &[(&str, &str)] = &[("png", "PNG"), ("jpeg", "JPEG"), ("webp", "WebP")];

const TTS_PROVIDERS: &[(&str, &str)] = &[
    ("openai", "OpenAI"),
    ("gemini", "Gemini"),
    ("deepseek", "DeepSeek"),
];

const SANDBOX_MODES: &[(&str, &str)] = &[
    ("off", "关闭（不隔离）"),
    ("appcontainer", "AppContainer（Windows 容器）"),
    ("landlock", "Landlock（Linux）"),
];

const NET_POLICIES: &[(&str, &str)] = &[
    ("offline", "完全断网"),
    ("ask", "逐条询问"),
    ("allowlist", "只放行白名单"),
    ("online", "全部放行"),
];

const WORKSPACE_MODES: &[(&str, &str)] = &[
    ("worktree", "独立工作树（git worktree）"),
    ("local", "直接在工作区改"),
];

const CLEANUP_ON_EXIT: &[(&str, &str)] = &[
    ("auto", "自动（干净就删）"),
    ("keep", "保留"),
    ("never", "从不清理"),
];

const MEMORY_AGES: &[(&str, &str)] = &[
    ("1", "一天"),
    ("10", "十天"),
    ("30", "一月"),
    ("365", "一年"),
    ("730", "两年"),
    ("1095", "三年"),
];

const MCP_TRANSPORTS: &[(&str, &str)] = &[
    ("stdio", "stdio（本地进程）"),
    ("streamable_http", "HTTP 服务"),
];

const MCP_RISKS: &[(&str, &str)] = &[
    ("trusted", "受信任（不再逐条确认）"),
    ("restricted", "受限（按策略确认）"),
];

// ---------------------------------------------------------------- 构造器
//
// 表里一行只写一次，字段窄；这些 `const fn` 比到处写 `Field { .. }` 少一半括号。

const fn toggle(key: &'static str, label: &'static str, hint: &'static str) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::Switch,
    }
}

const fn choice(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    options: &'static [(&'static str, &'static str)],
) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::Choice(options),
    }
}

const fn int(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    min: i64,
    max: i64,
    step: i64,
    unit: &'static str,
) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::Int {
            min,
            max,
            step,
            unit,
        },
    }
}

const fn float(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    min: f64,
    max: f64,
    step: f64,
    decimals: usize,
    unit: &'static str,
) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::Float {
            min,
            max,
            step,
            decimals,
            unit,
        },
    }
}

const fn text(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    placeholder: &'static str,
) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::Text { placeholder },
    }
}

const fn secret(key: &'static str, label: &'static str, hint: &'static str) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::Secret,
    }
}

const fn list(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    placeholder: &'static str,
) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::List { placeholder },
    }
}

const fn read(key: &'static str, label: &'static str, hint: &'static str) -> Field {
    Field {
        key,
        label,
        hint,
        control: Control::ReadOnly,
    }
}

const fn fixed(key: &'static str, label: &'static str, text: &'static str) -> Field {
    Field {
        key,
        label,
        hint: "",
        control: Control::Fixed(text),
    }
}

// ---------------------------------------------------------------- 段

/// 配置段的顺序、中文名与字段表；顺序就是界面上的顺序。
///
/// 与 `omnicrawl-api` 的 `SETTINGS_SECTION_ORDER` 对齐，但这里多给了一层中文名与控件：
/// 后端不认识「沙盒」这种文案，界面也不该为了加一句话去改协议。
pub const SECTIONS: &[SectionSpec] = &[
    SectionSpec {
        key: "llm",
        label: "模型参数",
        note: "只影响「怎么发请求」；用哪个渠道、哪个模型由「模型库 / 渠道」两栏决定。",
        elsewhere: "渠道的地址与 Key 在「渠道」栏改，当前模型在「模型库」栏选，这里不重复铺开。",
        fields: &[
            read("active_model.model_id", "当前模型", "只读；换模型去「模型库」栏。"),
            read("active_model.profile", "当前渠道", "只读；换渠道去「渠道」栏。"),
            read("active_model.protocol", "当前协议", ""),
            read(
                "active_model.source",
                "当前模型来源",
                "detected = 列表里挑的，custom = 手填的。",
            ),
            int("defaults.request_timeout_seconds", "请求超时", "单次请求最多等多久。", 5, 1800, 5, "秒"),
            int("defaults.request_retry_count", "失败重试", "网络或 5xx 失败时重试几次。", 0, 20, 1, "次"),
            int("defaults.discovery_timeout_seconds", "模型发现超时", "向渠道拉模型清单的超时。", 1, 120, 1, "秒"),
            int("defaults.discovery_cache_ttl_seconds", "模型清单缓存", "0 表示每次都重新拉。", 0, 86400, 30, "秒"),
            choice("defaults.reasoning_effort", "默认推理强度", "模型支持时按这一档思考。", EFFORT),
            choice("defaults.thinking_type", "默认思考模式", "关掉后不请求思考段，通常更快。", THINKING),
            int("defaults.context_window_tokens", "上下文窗口", "一次请求最多带多少 Token。", 1000, 10000000, 1000, "Token"),
        ],
    },
    SectionSpec {
        key: "approval",
        label: "审批",
        note: "工具要不要先问你。「运行期」栏也能临时切，切完两处同步。",
        elsewhere: "",
        fields: &[
            choice("mode", "审批模式", "自动批准最省事；人工确认最稳。", APPROVAL_MODES),
            toggle("codex_auto_review", "codex-auto-review", "自动审查使用当前渠道的 codex-auto-review。"),
        ],
    },
    SectionSpec {
        key: "tools",
        label: "工具开关",
        note: "关掉一项 = 这个工具不注册给模型（不是「禁用按钮」，是它根本不在工具表里）。",
        elsewhere: "",
        fields: &[
            toggle("read_image", "读取图片", "查看本地图片或截图内容。"),
            toggle("web_search", "联网搜索", "还需在「联网搜索」段选引擎。"),
            toggle("fetcher", "抓取网页", "把网页正文抓下来读。"),
            toggle("image_gen", "生成图片", "按提示词生成图片。"),
            toggle("tts_synthesize", "语音合成", "把文字读出来并保存音频。"),
            toggle("Edit_file", "编辑文件", "按片段替换文件内容。"),
            toggle("write_file", "写入文件", ""),
            toggle("bash", "Bash 命令", "在 bash 里执行命令。"),
            toggle("powershell", "PowerShell 命令", "在 Windows 上执行命令。"),
            toggle("monitor", "后台监控", "起一个后台进程并等它完成。"),
            toggle("recall_session_evidence", "召回会话证据", "回看被压缩掉的原始工具输出。"),
            toggle("windows_window", "枚举窗口", ""),
            toggle("windows_control", "窗口操作", "最小化 / 聚焦 / 关闭窗口。"),
            toggle("windows_input", "键鼠输入", "往窗口里打字、点击。"),
            toggle("windows_clipboard", "剪贴板", ""),
            toggle("windows_screenshot", "截屏", ""),
            toggle("subagent", "子代理", "派生、等待与管理子代理任务。"),
            toggle("forum", "子代理论坛", "让子代理之间协作讨论中间结论。"),
            toggle("update_todos", "任务清单", "维护当前会话的待办清单。"),
            toggle("memory", "长期记忆", "跨会话搜索、读写项目/会话/用户记忆。"),
            toggle("config_edit", "修改配置", "读写 config.toml、模型、子代理与 CLI 注册表等配置。"),
        ],
    },
    SectionSpec {
        key: "background",
        label: "后台活跃",
        note: "",
        elsewhere: "",
        fields: &[
            toggle("resident", "关窗后常驻", "关掉后点关闭就是退出，不再留在托盘。"),
            toggle("autostart", "开机自启", "由系统的登录项拉起。"),
        ],
    },
    SectionSpec {
        key: "context_compaction",
        label: "上下文压缩",
        note: "对话变长时自动把旧内容压成摘要；拿不准就保持默认值。",
        elsewhere: "",
        fields: &[
            int("trigger_context_tokens", "触发阈值（Token）", "上下文超过这个量就开始压缩。", 1024, 10000000, 1024, "Token"),
            int("trigger_context_percent", "触发阈值（窗口百分比）", "按模型窗口的百分比算；0 表示不用这一项。", 0, 100, 1, "%"),
            int("next_user_reserve_tokens", "给下一条消息预留", "压缩时给新消息留出的额度。", 256, 1000000, 256, "Token"),
            float("emergency_context_ratio", "紧急压缩比例", "超过窗口这个比例时强制压缩。", 0.1, 1.0, 0.05, 2, ""),
            int("minimum_turns_between_model_compactions", "两次压缩的最小回合数", "防止连续压缩。", 1, 100, 1, "轮"),
            text("summary_profile", "摘要渠道", "留空 = 用当前模型；填渠道键可换成便宜模型。", "留空用当前模型"),
            choice("reasoning_effort", "摘要推理强度", "压缩请求自己的思考档位。", EFFORT),
            int("recent_turns", "保留最近回合", "这几轮原文不压。", 1, 100, 1, "轮"),
            int("target_summary_tokens", "摘要目标长度", "0 = 不限制。", 0, 1000000, 500, "Token"),
            toggle("archive_compacted_events", "归档被压缩的内容", "原文进归档，之后还能查。"),
            toggle("auto_memory_recall", "自动召回记忆", "压缩后按需把相关记忆捞回来。"),
            toggle("preserve_exact_evidence", "保留原文证据", "工具输出里的关键原文不压。"),
            toggle("allow_cross_provider", "允许跨服务商压缩", "通常关着：摘要仍走同一家。"),
            toggle("native_gpt", "GPT 原生压缩", "仅 OpenAI 系模型可用，失败会回退。"),
            fixed("failure_fallback", "压缩失败时", "回退到本地确定性摘要（目前只支持这一种）。"),
        ],
    },
    SectionSpec {
        key: "suggestion",
        label: "提问建议",
        note: "这一段只有「建议 Skill」一个开关；Skill 的路径与常驻项在「Skills 管理」段。",
        elsewhere: "",
        fields: &[toggle("skills", "按提问推荐 Skill", "输入时按关键词推荐本机已装的 Skill。")],
    },
    SectionSpec {
        key: "skills",
        label: "Skills 管理",
        note: "Skill 的额外路径与常驻列表；「建议 Skill」开关在「提问建议」段。",
        elsewhere: "旧版单值键 resident_skill 已由上面的常驻列表取代；在这里改一次就会自动改写。",
        fields: &[
            // 常驻是多选：配置里是数组，界面按「、」读写；留空 = 不常驻。
            list(
                "resident_skills",
                "常驻 Skill",
                "每个回合都带上它们；多个用、分隔，留空 = 不常驻。",
                "如 ego-browser、kimi-docx",
            ),
            list("extra_paths", "额外 Skill 目录", "除了内置目录，还去哪儿找 Skill。", "多个路径用、分隔"),
        ],
    },
    SectionSpec {
        key: "advisor",
        label: "顾问",
        note: "回答前先让一个「顾问模型」给建议；会增加延迟与花费。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用顾问", ""),
            text("model_key", "顾问模型", "写「渠道/模型」，如 openai-main/gpt-6.1-sol。", "渠道/模型"),
            choice("effort", "顾问推理强度", "", EFFORT),
            list("disabled_for_models", "这些模型不用顾问", "按模型 id 排除。", "模型 id，用、分隔"),
        ],
    },
    SectionSpec {
        key: "tool_output_compression",
        label: "工具输出压缩",
        note: "命令输出太长时先压一遍再给模型，省上下文。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用压缩", ""),
            text("model_key", "压缩模型", "留空 = 用当前模型。", "渠道/模型"),
            toggle("thinking_enabled", "压缩时思考", "更准，但更慢。"),
            choice("reasoning_effort", "压缩推理强度", "", EFFORT),
            int("min_chars", "超过多少字才压缩", "太短的输出不值得压。", 0, 1000000, 20, "字"),
            int("max_input_chars", "单次压缩输入上限", "超过就分段。", 1000, 5000000, 1000, "字"),
            int("max_output_chars", "压缩结果上限", "", 100, 100000, 100, "字"),
            int("timeout_seconds", "压缩超时", "超时就退回原文。", 5, 600, 5, "秒"),
        ],
    },
    SectionSpec {
        key: "web_search",
        label: "联网搜索",
        note: "负载均衡轮流使用可用引擎，失败或无结果时切换。混合搜索并发查询并合并结果。",
        elsewhere: "",
        fields: &[
            choice("engine", "搜索引擎", "", WEB_ENGINES),
            secret("tavily_api_key", "Tavily Key", ""),
            secret("exa_api_key", "Exa Key", ""),
            secret("firecrawl_api_key", "Firecrawl Key", ""),
            secret("anysearch_api_key", "AnySearch Key", ""),
            secret("tinyfish_api_key", "TinyFish Key", ""),
            secret("keenable_api_key", "Keenable Key", ""),
            secret("deepseek_api_key", "DeepSeek Key", ""),
            text("deepseek_search_url", "DeepSeek 搜索地址", "", "https://api.deepseek.com/v1/tools/search"),
            secret("grok_api_key", "Grok Key", ""),
            text("grok_search_url", "Grok 搜索地址", "", "https://api.x.ai/v1/responses"),
            text("grok_model", "Grok 搜索模型", "", "如 grok-4.7"),
            secret("github_token", "GitHub Token", "只影响 GitHub 搜索的速率上限。"),
        ],
    },
    SectionSpec {
        key: "fetcher",
        label: "抓取引擎",
        note: "fetcher 用哪条通路把网页变成正文。",
        elsewhere: "",
        fields: &[
            choice("engine", "抓取引擎", "本地抓取免密钥；远程引擎更稳但要有 Key。", FETCH_ENGINES),
            toggle("fallback_local", "远程失败时回退本地", ""),
        ],
    },
    SectionSpec {
        key: "vision",
        label: "视觉",
        note: "原生视觉模型直接在对话里看图；兜底清单是给「主模型看不了图」时路由用的。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用视觉", ""),
            fixed("models", "兜底视觉模型", "清单在 config.toml 的 models 数组里维护（source / profile / model_id / protocol）。"),
        ],
    },
    SectionSpec {
        key: "image_gen",
        label: "图像生成",
        note: "画图工具的通道与默认参数；这些都能被单次调用覆盖。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用图像生成", ""),
            choice("provider", "服务商", "换服务商后地址与模型要跟着换。", IMAGE_PROVIDERS),
            text("base_url", "接口地址", "", "https://api.openai.com/v1"),
            secret("api_key", "API Key", ""),
            text("model", "模型", "", "如 gpt-image-2-c"),
            choice("size", "画面尺寸", "比例给 Gemini 系，1K/2K/4K 是分辨率档。", IMAGE_SIZES),
            choice("quality", "画质", "", IMAGE_QUALITIES),
            choice("output_format", "输出格式", "", IMAGE_FORMATS),
            int("n", "每次张数", "", 1, 10, 1, "张"),
            int("timeout_seconds", "超时", "出图慢，别调太小。", 10, 1800, 10, "秒"),
        ],
    },
    SectionSpec {
        key: "computer_use",
        label: "桌面操作",
        note: "让模型看屏幕、点鼠标、敲键盘；需要「工具开关」里的 windows_* 一起开。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用桌面操作", ""),
            text("model", "操作模型", "留空 = 用当前模型。", "模型 id"),
            choice("thinking_effort", "推理强度", "", EFFORT),
            float("timeout_seconds", "单步超时", "", 5.0, 3600.0, 5.0, 1, "秒"),
            int("screenshot_max_dimension", "截图最长边", "越大越清楚，也越费 Token。", 256, 4096, 128, "px"),
        ],
    },
    SectionSpec {
        key: "tts",
        label: "TTS 语音",
        note: "只管开关与落盘位置；音色与服务商在「TTS 服务商」栏配置。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用语音", ""),
            toggle("auto_play", "自动播放", ""),
            toggle("speak_replies", "朗读回复", ""),
            text("output_dir", "音频目录", "相对工作区或绝对路径。", ".omnicrawl/.agent_tmp/tts"),
        ],
    },
    SectionSpec {
        key: "tts_cloud",
        label: "云端 TTS",
        note: "选哪一家云端语音；具体的 Key 与音色在「TTS 服务商」栏。",
        elsewhere: "",
        fields: &[choice("provider", "云端服务商", "", TTS_PROVIDERS)],
    },
    SectionSpec {
        key: "run_guard",
        label: "持续运转",
        note: "模型卡进死循环或反复输出同一段时自动打断；「自动续跑」会在回合结束前接着做。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用持续运转", "总开关：关掉后下面两项都不生效。"),
            toggle("guard.enabled", "卡死检测", ""),
            int("guard.window_chars", "检测窗口", "每次回看多少字。", 200, 100000, 100, "字"),
            int("guard.substr_len", "重复片段长度", "连续重复多少字算卡住。", 8, 512, 8, "字"),
            float("guard.repeat_ratio", "重复占比阈值", "窗口里重复内容超过这个比例就打断。", 0.1, 1.0, 0.05, 2, ""),
            int("guard.check_every", "检查间隔", "每写多少字查一次。", 10, 10000, 10, "字"),
            int("guard.max_blocks", "单回合最多打断", "", 0, 10000000, 100, "次"),
            int("guard.max_chars", "单回合最多字数", "", 0, 100000000, 10000, "字"),
            int("guard.max_guard_retries", "打断后重试", "", 0, 10, 1, "次"),
            list("guard.auto_retry_errors", "自动重试的错误码", "服务端临时故障常见 SERVICE_UNAVAILABLE。", "错误码，用、分隔"),
            toggle("continue.enabled", "自动续跑", "模型说「还要继续」时自动接一轮。"),
            int("continue.max_auto_followups", "最多续跑", "", 0, 20, 1, "轮"),
        ],
    },
    SectionSpec {
        key: "agent_workspace",
        label: "隔离工作区",
        note: "子代理在独立工作树里改代码，退出时再决定合不合回来。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用隔离工作区", ""),
            choice("mode", "隔离方式", "", WORKSPACE_MODES),
            text("base_branch", "基线分支", "留空 = 当前分支。", "如 main"),
            text("base_ref", "基线 ref", "默认 HEAD。", "HEAD"),
            toggle("detached", "分离 HEAD", ""),
            toggle("apply_on_exit", "退出时应用改动", "把工作树里的改动合回主工作区。"),
            choice("cleanup_on_exit", "退出时清理", "", CLEANUP_ON_EXIT),
            toggle("sync_uncommitted", "同步未提交改动", "把主工作区未提交的改动带进工作树。"),
            list("copy_dirs", "额外复制目录", "工作树里没有、但要带过去的目录。", "目录，用、分隔"),
            list("env_scripts", "环境脚本", "进工作树后先跑一遍的脚本。", "脚本路径，用、分隔"),
        ],
    },
    SectionSpec {
        key: "desensitization",
        label: "消息脱敏",
        note: "发给模型前把敏感串换成占位符，回来再还原；这是最后一道闸，不是加密。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用脱敏", ""),
            toggle("fail_closed", "脱敏失败就阻断", "宁可发不出去，也不把疑似凭据发出去。"),
            toggle("strict_restore", "严格还原", "占位符对不上就报错，不半还原。"),
            toggle("entropy_enabled", "高熵串检测", "自动识别像 Key 的随机串。"),
            int("entropy_min_length", "高熵串最小长度", "", 8, 256, 4, "字"),
            float("entropy_min_bits", "高熵阈值", "每字符熵低于它就不算。", 1.0, 8.0, 0.5, 1, "bit"),
            toggle("entropy_pure_letters", "纯字母也检测", ""),
            toggle("entropy_pure_digits", "纯数字也检测", ""),
            toggle("detect_pem_private_key", "私钥", "-----BEGIN ... PRIVATE KEY-----"),
            toggle("detect_db_connection_string", "数据库连接串", ""),
            toggle("detect_email", "邮箱", ""),
            toggle("detect_bank_card", "银行卡号", ""),
            toggle("detect_internal_ip", "内网 IP", ""),
            toggle("detect_external_ip", "公网 IP", ""),
            toggle("detect_url", "URL", "开了会把链接也换掉。"),
            toggle("detect_mac_address", "MAC 地址", ""),
            toggle("detect_license_plate", "车牌号", ""),
            toggle("gitleaks_enabled", "启用 gitleaks", "用 gitleaks 的规则库再扫一遍。"),
            text("gitleaks_config_path", "gitleaks 配置", "留空 = 用内置规则。", "配置文件路径"),
            list("extra_sensitive_keys", "额外敏感键", "字段名命中就脱敏。", "键名，用、分隔"),
            list("exempt_keys", "不脱敏的键", "白名单，优先级高于上面的规则。", "键名，用、分隔"),
        ],
    },
    SectionSpec {
        key: "memory",
        label: "记忆",
        note: "跨会话记住偏好与结论；项目级的长期事实在「记忆」文件里。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用记忆", ""),
            choice("forget_after_days", "记忆保留时长", "到期自动淡出，不会突然消失。", MEMORY_AGES),
        ],
    },
    SectionSpec {
        key: "memory_embedding",
        label: "向量检索",
        note: "在向量模型页管理渠道。",
        elsewhere: "",
        fields: &[toggle("enabled", "启用向量检索", "")],
    },
    SectionSpec {
        key: "memory_rerank",
        label: "重排序",
        note: "在重排序模型页管理渠道。",
        elsewhere: "",
        fields: &[toggle("enabled", "启用重排序", "")],
    },
    SectionSpec {
        key: "worklog",
        label: "工作日志",
        note: "任务收尾时写一条工作日志，供之后检索。",
        elsewhere: "",
        fields: &[],
    },
    SectionSpec {
        key: "subagents",
        label: "子任务",
        note: "子代理的层级与并发；具体定义在「子代理」栏维护。",
        elsewhere: "",
        fields: &[
            read("max_depth", "最大层级", "目前固定 1 层（内核限制）。"),
            int("model_request_concurrency", "并发请求", "同时向模型发几路。", 1, 4, 1, "路"),
        ],
    },
    SectionSpec {
        key: "sandbox",
        label: "沙盒",
        note: "限制命令能碰哪些文件、能不能联网；改了只写盘，下一次起命令才生效。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用沙盒", ""),
            choice("mode", "隔离模式", "Windows 用 AppContainer，Linux 用 Landlock。", SANDBOX_MODES),
            choice("net.policy", "网络策略", "逐条询问 = 每次联网弹一个审批。", NET_POLICIES),
            list("net.allow", "网络白名单", "策略为「只放行白名单」时生效。", "域名或 IP，用、分隔"),
            list("net.deny", "网络黑名单", "", "域名或 IP，用、分隔"),
            toggle("net.allow_private", "允许访问私网", "关着时私网、回环与链路本地目标一律拒绝（同时防 DNS rebinding）。"),
            toggle("net.socks5", "启用 SOCKS5 代理", "出网走 SOCKS5；离线策略下不适用。"),
            int("net.approval_timeout_seconds", "网络审批超时", "", 5, 600, 5, "秒"),
            toggle("net.log_all", "记录全部网络访问", ""),
            list("fs.readable", "额外可读目录", "工作区之外允许读的路径；支持通配符。", "路径或通配，用、分隔"),
            fixed("fs.writable", "可写目录", "在 config.toml 的 [sandbox.fs.writable] 里按路径配置。"),
            list("fs.deny", "显式拒绝路径", "读写都拒，优先级最高；支持通配符。", "路径或通配，用、分隔"),
            toggle("fs.read_only", "工作区只读", "工作区可读可执行、不可写；临时目录除外。"),
            toggle("harden", "Linux 可选加固", "seccomp 禁 ptrace 等，Landlock 信号域与 /proc 隔离；仅 Linux 生效。"),
            int("limits.max_processes", "进程数上限", "", 1, 4096, 1, "个"),
            int("limits.max_memory_mb", "内存上限", "", 64, 65536, 64, "MB"),
            int("limits.cpu_rate_percent", "CPU 占用上限", "0 = 不限制。", 0, 100, 5, "%"),
        ],
    },
    SectionSpec {
        key: "mcp",
        label: "MCP",
        note: "热重连与 Server 的增删改（含环境变量与请求头）都在「MCP」栏做，保存即写回 config.toml 并重连；这里是按 config.toml 原样铺开的逐项快照。",
        elsewhere: "",
        fields: &[
            toggle("enabled", "启用 MCP", ""),
            int("default_timeout_seconds", "默认超时", "单个服务器没单独设时用它。", 5, 360, 5, "秒"),
            toggle("policy.require_confirmation_for_write", "写操作需确认", ""),
            toggle("policy.require_confirmation_for_command", "命令需确认", ""),
            toggle("policy.allow_external_network_tools", "允许外部网络工具", ""),
            toggle("policy.audit_log_enabled", "记录审计日志", ""),
        ],
    },
    SectionSpec {
        key: "ui",
        label: "界面",
        note: "",
        elsewhere: "",
        fields: &[
            toggle("show_thinking", "显示思考过程", "用于新消息和会话回放。"),
            toggle("thinking_collapsed", "折叠思考段", ""),
        ],
    },
];

/// 一个 MCP 服务器里，按字段铺开的几项（环境变量与请求头不在这里编辑）。
const MCP_SERVER_FIELDS: &[Field] = &[
    toggle("enabled", "启用", ""),
    choice("transport", "传输方式", "", MCP_TRANSPORTS),
    text("command", "启动命令", "stdio 用。", "可执行文件路径"),
    list("args", "启动参数", "stdio 用。", "参数，用、分隔"),
    text("url", "服务地址", "HTTP 用。", "http://127.0.0.1:3000/mcp"),
    int("timeout_seconds", "超时", "上限 360 秒。", 5, 360, 5, "秒"),
    choice("risk_level", "风险级别", "", MCP_RISKS),
];

/// 段的中文名；表里没有的段直接显示键名。
pub fn section_label(key: &str) -> String {
    SECTIONS
        .iter()
        .find(|spec| spec.key == key)
        .map(|spec| spec.label.to_string())
        .unwrap_or_else(|| key.to_string())
}

/// 某段的固定说明。
pub fn section_note(key: &str) -> &'static str {
    SECTIONS
        .iter()
        .find(|spec| spec.key == key)
        .map(|spec| spec.note)
        .unwrap_or("")
}

/// 某段的字段表。
pub fn section_spec(key: &str) -> Option<&'static SectionSpec> {
    SECTIONS.iter().find(|spec| spec.key == key)
}

/// 某个键的展示规则；没收录的键返回 `None`（界面按原始键铺开）。
pub fn field(section: &str, key: &str) -> Option<&'static Field> {
    section_spec(section)?
        .fields
        .iter()
        .find(|field| field.key == key)
}

/// 这一段里哪个键由别的页面维护：列表里不再铺开，只留一句指路。
pub fn elsewhere(section: &str, key: &str) -> bool {
    match section {
        // 渠道（地址 / Key / 发现开关）在「渠道」栏增删改。
        "llm" => key.starts_with("profiles."),
        // 旧版单值键已由常驻列表取代：仍留在磁盘上的话按指路处理，不再给一个会写回
        // 字符串的控件（旁边就有能写数组的那个）。
        "skills" => key == "resident_skill",
        _ => false,
    }
}

/// 整条缺席的键要不要也画出来。
///
/// `config.example.toml` 里 `[skills]` 的键都是注释：用户没填过时快照里根本没有这一行，
/// 按「字段必须有行才画」的规则，桌面端连「在哪儿填」都看不到。这一段缺键补一行空值
/// 是安全的——留空就等于默认值（无额外路径、不常驻）。
pub fn renders_missing_keys(section: &str) -> bool {
    matches!(section, "skills" | "approval" | "memory_embedding" | "memory_rerank" | "ui")
}

/// 缺席键的占位行：空值、原始类型（写回时后端按这个键的语义转成数组）。
pub fn blank_row(field: &Field) -> ConfigRow {
    let (kind, value) = match field.control {
        Control::Switch if matches!(field.key, "show_thinking" | "thinking_collapsed") => ("bool", "开"),
        Control::Switch => ("bool", "关"),
        _ => ("string", ""),
    };
    ConfigRow {
        key: field.key.to_string(),
        kind: kind.into(),
        value: value.into(),
        secret: false,
    }
}

/// MCP 服务器字段按界面顺序全给出来（每台服务器都按这个顺序铺）。
pub fn mcp_server_fields() -> &'static [Field] {
    MCP_SERVER_FIELDS
}

/// 后端快照 → 段列表。
pub fn sections_from_json(snapshot: &Value) -> Vec<ConfigSection> {
    let Some(items) = snapshot.get("sections").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let key = item.get("key").and_then(Value::as_str)?.to_string();
            let rows = item
                .get("rows")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let name = row.get("key").and_then(Value::as_str)?;
                            Some(ConfigRow {
                                key: name.to_string(),
                                kind: row
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("string")
                                    .to_string(),
                                value: render_value(row.get("value")),
                                secret: row.get("secret").and_then(Value::as_bool).unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ConfigSection { key, rows })
        })
        .collect()
}

/// 值 → 一行字：数组用「、」连，布尔写开/关，其余照原样。
fn render_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::Bool(true)) => "开".to_string(),
        Some(Value::Bool(false)) => "关".to_string(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<&str>>()
            .join("、"),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// 某个段的行（找不到时给空表，界面显示「这一段还没有配置」）。
pub fn section<'a>(sections: &'a [ConfigSection], key: &str) -> Option<&'a ConfigSection> {
    sections.iter().find(|section| section.key == key)
}
