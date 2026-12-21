//! 表单类设置页：一页若干字段（开关/候选/正整数/模型）+ `Ctrl+S` 保存。
//!
//! 对映 Python 的 `AdvisorSettingsPane`、`ToolOutputCompressionSettingsPane` 这类面板。
//! 表单只持有界面草稿：键位在这里；读盘、写盘、校验与生效都在宿主（`app.rs`），
//! 所以本模块不依赖配置与内核，可以用 `TestBackend` 单独驱动。

use crossterm::event::KeyCode;

use crate::state::Composer;

/// 表单字段的编辑形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// 开关：`Enter`/空格 就地翻转，不写盘。
    Flag,
    /// 离散候选：`Enter`/空格 展开候选（候选表随字段给出）。
    Enum(&'static [(&'static str, &'static str)]),
    /// 正整数：`Enter`/空格 进输入态，合法性由宿主在保存时校验。
    Int,
    /// 小数：编辑方式同整数，合法性由宿主在保存时校验。
    Float,
    /// 自由文本：逗号/分号分隔的列表也归这里，切分由宿主负责。
    Text,
    /// 凭据文本：编辑方式同自由文本，但界面上只显示掩码，进输入态也从空起步
    /// （留空表示不改动磁盘上的原值，避免误触把已存凭据抹掉）；
    /// 要真的删掉已存凭据按 `Del`（见 [`FormState::clear_secret`]）。
    Secret,
    /// 模型渠道引用：候选是配置里的渠道列表（文案 = 渠道名，取值 = 渠道 key）。
    ModelChannel,
    /// 渠道内的模型 ID：候选按当前选中的渠道发现，取值 = 模型 ID（可为空，表示用渠道自带的模型）。
    ModelId,
}

/// 字段属于哪条通道：只服务某一条的字段在另一条下不显示（值仍进草稿，切换不丢）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldScope {
    /// 与通道无关，始终显示。
    Always,
    /// 只属于 OpenAI 兼容 Image API。
    OpenAi,
    /// 只属于 Gemini。
    Gemini,
}

/// 开关字段的两态文案（关, 开）。
pub type FlagLabels = (&'static str, &'static str);

const DEFAULT_FLAG_LABELS: FlagLabels = ("停用", "启用");

/// 表单里一个字段的静态规格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    pub label: &'static str,
    pub kind: FieldKind,
    /// 只有开关字段用得到（其余字段忽略）。
    pub flag_labels: FlagLabels,
    /// 该字段属于哪条通道（见 [`FieldScope`]）。
    pub scope: FieldScope,
}

impl FieldSpec {
    const fn flag(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::Flag,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn toggled(label: &'static str, off: &'static str, on: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::Flag,
            flag_labels: (off, on),
            scope: FieldScope::Always,
        }
    }

    /// 用「关闭 / 开启」两态的开关（Python 各页里 `[("关闭", False), ("开启", True)]` 那一类）。
    const fn on_off(label: &'static str) -> Self {
        Self::toggled(label, "关闭", "开启")
    }

    /// 沿用「停用 / 启用」两态的开关（Python 里总开关用这一组文案）。
    const fn enabled(label: &'static str) -> Self {
        Self::flag(label)
    }

    const fn enumerated(
        label: &'static str,
        options: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            label,
            kind: FieldKind::Enum(options),
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn int(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::Int,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn float(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::Float,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn text(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::Text,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn secret(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::Secret,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn model_channel(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::ModelChannel,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    const fn model_id(label: &'static str) -> Self {
        Self {
            label,
            kind: FieldKind::ModelId,
            flag_labels: DEFAULT_FLAG_LABELS,
            scope: FieldScope::Always,
        }
    }

    /// 把字段限定到某条通道（另一条下不显示）。
    const fn scoped(mut self, scope: FieldScope) -> Self {
        self.scope = scope;
        self
    }

    /// 该字段在当前服务商下是否显示。
    pub fn visible_for(&self, gemini: bool) -> bool {
        match self.scope {
            FieldScope::Always => true,
            FieldScope::OpenAi => !gemini,
            FieldScope::Gemini => gemini,
        }
    }
}

/// 顾问推理档位候选（对映 `ADVISOR_EFFORT_OPTIONS`；文案与推理强度页一致）。
const EFFORT_OPTIONS: [(&str, &str); 6] = [
    ("关闭", "none"),
    ("低", "low"),
    ("中", "medium"),
    ("高", "high"),
    ("超高", "xhigh"),
    ("最大", "max"),
];

/// 压缩思考深度候选（对映 `THINKING_EFFORT_OPTIONS`：关闭思考由开关表达，不含 `none`）。
const THINKING_OPTIONS: [(&str, &str); 5] = [
    ("低", "low"),
    ("中", "medium"),
    ("高", "high"),
    ("超高", "xhigh"),
    ("最大", "max"),
];

/// 顾问设置页的字段；顺序与 `app.rs` 读值时的下标一一对应。
///
/// 「顾问渠道 + 顾问模型」两个下拉与「工具输出压缩」同构：先选渠道，再在该渠道的模型里选。
const ADVISOR_FIELDS: [FieldSpec; 4] = [
    FieldSpec::flag("启用"),
    FieldSpec::enumerated("effort", &EFFORT_OPTIONS),
    FieldSpec::model_channel("顾问渠道"),
    FieldSpec::model_id("顾问模型"),
];

/// Computer Use 页的字段；顺序与 `app.rs` 读值时的下标一一对应。
const COMPUTER_USE_FIELDS: [FieldSpec; 6] = [
    FieldSpec::flag("启用"),
    FieldSpec::flag("继承主对话"),
    FieldSpec::int("单次时间预算（秒）"),
    FieldSpec::int("截图长边上限"),
    FieldSpec::enumerated("思考强度", &COMPUTER_USE_THINKING_OPTIONS),
    FieldSpec::model_id("桌面模型"),
];

/// Computer Use 页的思考强度候选：文案与推理强度页一致，取值来自配置域。
const COMPUTER_USE_THINKING_OPTIONS: [(&str, &str); 5] = [
    ("低", "low"),
    ("中", "medium"),
    ("高", "high"),
    ("超高", "xhigh"),
    ("最大", "max"),
];

/// 工具输出压缩页的字段；顺序与 `app.rs` 读值时的下标一一对应。
const COMPRESSION_FIELDS: [FieldSpec; 9] = [
    FieldSpec::flag("启用"),
    FieldSpec::toggled("思考", "关闭", "开启"),
    FieldSpec::enumerated("思考深度", &THINKING_OPTIONS),
    FieldSpec::int("最小压缩字符数"),
    FieldSpec::int("单次压缩输入上限"),
    FieldSpec::int("压缩结果上限"),
    FieldSpec::int("单条压缩超时（秒）"),
    FieldSpec::model_channel("压缩渠道"),
    FieldSpec::model_id("压缩模型"),
];

/// 隔离工作区的模式候选。
const WORKSPACE_MODE_OPTIONS: [(&str, &str); 2] = [("worktree", "worktree"), ("local", "local")];

/// 隔离工作区的退出清理策略候选。
const WORKSPACE_CLEANUP_OPTIONS: [(&str, &str); 3] =
    [("auto", "auto"), ("keep", "keep"), ("never", "never")];

/// 图像生成默认尺寸候选（对映 Python 的 `_SIZES`）。
const IMAGE_GEN_SIZES: [(&str, &str); 8] = [
    ("auto", "auto"),
    ("1024x1024", "1024x1024"),
    ("1536x1024", "1536x1024"),
    ("1024x1536", "1024x1536"),
    ("2048x2048", "2048x2048"),
    ("2048x1152", "2048x1152"),
    ("3840x2160", "3840x2160"),
    ("2160x3840", "2160x3840"),
];

/// 图像生成质量候选（对映 Python 的 `_QUALITIES`）。
const IMAGE_GEN_QUALITIES: [(&str, &str); 4] = [
    ("auto", "auto"),
    ("low", "low"),
    ("medium", "medium"),
    ("high", "high"),
];

/// 图像生成输出格式候选（对映 Python 的 `_FORMATS`）。
const IMAGE_GEN_FORMATS: [(&str, &str); 3] = [("png", "png"), ("jpeg", "jpeg"), ("webp", "webp")];

/// 图像生成服务商候选（取值即配置值，与 `[image_gen].provider` 一一对应）。
const IMAGE_GEN_PROVIDERS: [(&str, &str); 2] = [("openai", "openai"), ("gemini", "gemini")];

/// Gemini 画面比例候选（官方 14 种）；首项是「不下发」。
const IMAGE_GEN_ASPECT_RATIOS: [(&str, &str); 15] = [
    ("（默认）", ""),
    ("1:1", "1:1"),
    ("2:3", "2:3"),
    ("3:2", "3:2"),
    ("3:4", "3:4"),
    ("4:3", "4:3"),
    ("4:5", "4:5"),
    ("5:4", "5:4"),
    ("9:16", "9:16"),
    ("16:9", "16:9"),
    ("21:9", "21:9"),
    ("1:4", "1:4"),
    ("4:1", "4:1"),
    ("1:8", "1:8"),
    ("8:1", "8:1"),
];

/// Gemini 分辨率档位候选；首项是「不下发」。
const IMAGE_GEN_IMAGE_SIZES: [(&str, &str); 4] =
    [("（默认）", ""), ("1K", "1K"), ("2K", "2K"), ("4K", "4K")];

/// 图像生成默认张数候选（对映 Python 的 `_COUNTS`）。
const IMAGE_GEN_COUNTS: [(&str, &str); 4] = [("1", "1"), ("2", "2"), ("3", "3"), ("4", "4")];

/// 图像生成请求超时候选（对映 Python 的 `_TIMEOUTS`，单位秒）。
const IMAGE_GEN_TIMEOUTS: [(&str, &str); 6] = [
    ("30", "30"),
    ("60", "60"),
    ("120", "120"),
    ("180", "180"),
    ("300", "300"),
    ("600", "600"),
];

/// 消息脱敏页的字段；顺序与 `app.rs` 读值时的下标一一对应。
const DESENSITIZATION_FIELDS: [FieldSpec; 21] = [
    FieldSpec::enabled("启用"),
    FieldSpec::toggled(
        "屏蔽异常时中止",
        "关闭（降级发送原文并告警）",
        "开启（不静默发送原文）",
    ),
    FieldSpec::toggled("严格还原", "关闭（保留占位符并告警）", "开启（中止并报错）"),
    FieldSpec::toggled("熵检测兜底", "关闭（仅键名 / 结构匹配）", "开启"),
    FieldSpec::on_off("纯字母令牌脱敏"),
    FieldSpec::on_off("纯数字令牌脱敏"),
    FieldSpec::int("熵兜底长度下限"),
    FieldSpec::float("熵兜底阈值（0–8）"),
    FieldSpec::text("追加敏感键名"),
    FieldSpec::text("豁免键名"),
    FieldSpec::on_off("PEM 私钥"),
    FieldSpec::on_off("数据库连接串"),
    FieldSpec::on_off("邮箱地址"),
    FieldSpec::on_off("银行卡号"),
    FieldSpec::on_off("内网 IP"),
    FieldSpec::on_off("外网 IP"),
    FieldSpec::on_off("网址"),
    FieldSpec::on_off("MAC 地址"),
    FieldSpec::on_off("中国大陆车牌"),
    FieldSpec::on_off("gitleaks 规则"),
    FieldSpec::text("gitleaks 配置路径"),
];

/// 持续运转（运行护栏）页的字段；顺序与 `app.rs` 读值时的下标一一对应。
const RUN_GUARD_FIELDS: [FieldSpec; 12] = [
    FieldSpec::flag("启用"),
    FieldSpec::flag("推理护栏"),
    FieldSpec::int("窗口字符数"),
    FieldSpec::int("重复子串长度"),
    FieldSpec::float("重复率阈值（0～1）"),
    FieldSpec::int("检查间隔（块）"),
    FieldSpec::int("推理块上限"),
    FieldSpec::int("推理字符上限"),
    FieldSpec::int("护栏重试次数"),
    FieldSpec::text("自动重试错误码"),
    FieldSpec::flag("自动续跑"),
    FieldSpec::int("续跑次数上限"),
];

/// 隔离工作区页的字段；顺序与 `app.rs` 读值时的下标一一对应。
const AGENT_WORKSPACE_FIELDS: [FieldSpec; 9] = [
    FieldSpec::flag("启用"),
    FieldSpec::enumerated("隔离模式", &WORKSPACE_MODE_OPTIONS),
    FieldSpec::text("基线引用"),
    FieldSpec::flag("Detached HEAD"),
    FieldSpec::flag("带入未提交变更"),
    FieldSpec::flag("退出时应用变更"),
    FieldSpec::enumerated("退出时清理", &WORKSPACE_CLEANUP_OPTIONS),
    FieldSpec::text("复制的目录"),
    FieldSpec::text("环境脚本"),
];

/// 图像生成页的字段；顺序与 `app.rs` 读值时的下标一一对应。
///
/// `api_key` 不在界面上（凭据不进界面状态）：保存时按磁盘原值继承，
/// 界面只编辑凭据的环境变量名。
///
/// 一个段承载两条通道：`provider` 决定这次出图走哪家，带 `scoped` 的行只在对应通道下显示
/// （值仍在草稿里，切换服务商不会丢掉另一家的取值）。隐藏行不参与导航与焦点。
const IMAGE_GEN_FIELDS: [FieldSpec; 12] = [
    FieldSpec::flag("启用"),
    FieldSpec::enumerated("服务商 provider", &IMAGE_GEN_PROVIDERS),
    FieldSpec::text("接口地址"),
    FieldSpec::text("API Key"),
    FieldSpec::text("模型"),
    FieldSpec::enumerated("默认尺寸", &IMAGE_GEN_SIZES).scoped(FieldScope::OpenAi),
    FieldSpec::enumerated("默认质量", &IMAGE_GEN_QUALITIES).scoped(FieldScope::OpenAi),
    FieldSpec::enumerated("输出格式", &IMAGE_GEN_FORMATS).scoped(FieldScope::OpenAi),
    FieldSpec::enumerated("画面比例", &IMAGE_GEN_ASPECT_RATIOS).scoped(FieldScope::Gemini),
    FieldSpec::enumerated("分辨率档位", &IMAGE_GEN_IMAGE_SIZES).scoped(FieldScope::Gemini),
    FieldSpec::enumerated("默认张数", &IMAGE_GEN_COUNTS),
    FieldSpec::enumerated("请求超时（秒）", &IMAGE_GEN_TIMEOUTS),
];

/// 联网搜索的引擎候选（文案 = 取值，都是引擎名；清单来自配置域）。
const WEB_SEARCH_ENGINE_OPTIONS: [(&str, &str); 14] = [
    ("duckduckgo", "duckduckgo"),
    ("github", "github"),
    ("arxiv", "arxiv"),
    ("huggingface", "huggingface"),
    ("tavily", "tavily"),
    ("exa", "exa"),
    ("firecrawl", "firecrawl"),
    ("anysearch", "anysearch"),
    ("tinyfish", "tinyfish"),
    ("deepseek", "deepseek"),
    ("grok", "grok"),
    ("keenable", "keenable"),
    ("mixed", "mixed"),
    ("负载均衡", "balanced"),
];

/// 联网搜索页的字段；顺序与 `app.rs` 读值时的下标一一对应。
///
/// 六把 API Key 是凭据：界面只显示掩码、进输入态也从空起步，留空表示保留磁盘原值。
///
/// GitHub Token、AnySearch Key 与 Keenable Key 都是可选项：GitHub 留空即维持未配置（GitHub
/// 引擎照常抓公开搜索页），后两者留空即走匿名额度（Keenable 匿名按 IP 限流、共用公共池）。
/// TinyFish 的 Key 必填，但同样允许留空保存（引擎被调用时才如实报缺凭据）。
const WEB_SEARCH_FIELDS: [FieldSpec; 13] = [
    FieldSpec::enumerated("搜索引擎", &WEB_SEARCH_ENGINE_OPTIONS),
    FieldSpec::secret("Tavily API Key"),
    FieldSpec::secret("Exa API Key"),
    FieldSpec::secret("Firecrawl API Key"),
    FieldSpec::secret("AnySearch API Key"),
    FieldSpec::secret("TinyFish API Key"),
    FieldSpec::secret("GitHub Token"),
    FieldSpec::text("DeepSeek 接口地址"),
    FieldSpec::secret("DeepSeek API Key"),
    FieldSpec::text("Grok 接口地址"),
    FieldSpec::secret("Grok API Key"),
    FieldSpec::text("Grok 模型"),
    FieldSpec::secret("Keenable API Key"),
];

/// 抓取引擎的候选：本地直连、七家带抓取接口的服务，以及负载均衡。
const FETCHER_ENGINE_OPTIONS: [(&str, &str); 9] = [
    ("本地直连", "local"),
    ("tavily", "tavily"),
    ("exa", "exa"),
    ("firecrawl", "firecrawl"),
    ("anysearch", "anysearch"),
    ("tinyfish", "tinyfish"),
    ("deepseek", "deepseek"),
    ("keenable", "keenable"),
    ("负载均衡", "balanced"),
];

/// 抓取页的字段；顺序与 `app.rs` 读值时的下标一一对应。
///
/// 凭据不在这里：抓取接口与联网搜索打的是同一批服务，Key 仍填在「联网搜索」页，
/// 本页只决定「用谁」，避免同一把 Key 在两页各存一份而不一致。
const FETCHER_FIELDS: [FieldSpec; 2] = [
    FieldSpec::enumerated("抓取引擎", &FETCHER_ENGINE_OPTIONS),
    FieldSpec::toggled(
        "接口失败时回落本地",
        "关闭（接口失败即报错）",
        "开启（改走本地直连）",
    ),
];

/// 沙盒隔离模式候选（取值与 `[sandbox] mode` 一一对应）。
const SANDBOX_MODE_OPTIONS: [(&str, &str); 3] = [
    ("dry-run（只判定不隔离）", "off"),
    ("appcontainer（真隔离，仅 Windows）", "appcontainer"),
    ("landlock（真隔离，仅 Linux）", "landlock"),
];

/// 沙盒网络策略候选（取值与 `[sandbox.net] policy` 一一对应）。
const SANDBOX_NET_POLICY_OPTIONS: [(&str, &str); 4] = [
    ("offline（全拒）", "offline"),
    ("ask（每个新目标审批）", "ask"),
    ("allowlist（仅白名单）", "allowlist"),
    ("online（全放行仅记录）", "online"),
];

/// 沙盒页的字段；顺序与 `app.rs` 读值时的下标一一对应。
///
/// 页内分区按 `[sandbox]` 的实际结构排：开关与模式 → `[sandbox.fs]` → `[sandbox.net]` →
/// `[sandbox.limits]`。两个列表字段用逗号分隔，与其余表单页的多值字段同口径。
const SANDBOX_FIELDS: [FieldSpec; 12] = [
    FieldSpec::enabled("启用"),
    FieldSpec::enumerated("隔离模式", &SANDBOX_MODE_OPTIONS),
    FieldSpec::text("额外可写路径"),
    FieldSpec::text("额外可读路径"),
    FieldSpec::enumerated("网络策略", &SANDBOX_NET_POLICY_OPTIONS),
    FieldSpec::text("允许的域名"),
    FieldSpec::text("拒绝的域名"),
    FieldSpec::int("审批超时（秒）"),
    FieldSpec::toggled("记录全部网络请求", "关", "开"),
    FieldSpec::int("进程上限"),
    FieldSpec::int("内存上限（MB）"),
    FieldSpec::int("CPU 速率上限（%）"),
];

/// 表单类设置页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormKind {
    /// 顾问设置：启用 + effort + 顾问模型。
    Advisor,
    /// 工具输出压缩：开关 + 思考深度 + 四个预算 + 压缩模型。
    ToolOutputCompression,
    /// 消息脱敏：总开关 + 各检测项 + 熵兜底 + gitleaks + NER。
    Desensitization,
    /// 持续运转：总开关 + 推理护栏 + 自动续跑。
    RunGuard,
    /// 隔离工作区：开关 + 模式 + 基线 + 复制目录与环境脚本。
    AgentWorkspace,
    /// 图像生成：开关 + 接口/凭据变量/模型 + 四个默认参数。
    ImageGen,
    /// 联网搜索：引擎 + Tavily/Exa/Firecrawl/AnySearch/TinyFish/DeepSeek/Grok/Keenable 凭据。
    WebSearch,
    /// 抓取引擎：本地直连 / 第三方抓取接口 / 多引擎负载均衡 + 失败回落。
    Fetcher,
    /// Computer Use：总开关 + 是否继承主对话 + 时间预算 + 截图上限 + 桌面模型。
    ComputerUse,
    /// 沙盒：开关/模式 + 文件系统 + 网络策略 + 资源限额。
    Sandbox,
}

/// 全部表单页，下标与 [`FormKind::index`] 一致。
pub const FORM_KINDS: [FormKind; 10] = [
    FormKind::Advisor,
    FormKind::ToolOutputCompression,
    FormKind::Desensitization,
    FormKind::RunGuard,
    FormKind::AgentWorkspace,
    FormKind::ImageGen,
    FormKind::WebSearch,
    FormKind::Fetcher,
    FormKind::ComputerUse,
    FormKind::Sandbox,
];

impl FormKind {
    pub fn index(self) -> usize {
        match self {
            Self::Advisor => 0,
            Self::ToolOutputCompression => 1,
            Self::Desensitization => 2,
            Self::RunGuard => 3,
            Self::AgentWorkspace => 4,
            Self::ImageGen => 5,
            Self::WebSearch => 6,
            Self::Fetcher => 7,
            Self::ComputerUse => 8,
            Self::Sandbox => 9,
        }
    }

    pub fn specs(self) -> &'static [FieldSpec] {
        match self {
            Self::Advisor => &ADVISOR_FIELDS,
            Self::ToolOutputCompression => &COMPRESSION_FIELDS,
            Self::Desensitization => &DESENSITIZATION_FIELDS,
            Self::RunGuard => &RUN_GUARD_FIELDS,
            Self::AgentWorkspace => &AGENT_WORKSPACE_FIELDS,
            Self::ImageGen => &IMAGE_GEN_FIELDS,
            Self::WebSearch => &WEB_SEARCH_FIELDS,
            Self::Fetcher => &FETCHER_FIELDS,
            Self::ComputerUse => &COMPUTER_USE_FIELDS,
            Self::Sandbox => &SANDBOX_FIELDS,
        }
    }
}

/// 表单字段的取值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Flag(bool),
    Text(String),
}

impl FieldValue {
    pub fn flag(&self) -> bool {
        matches!(self, Self::Flag(true))
    }

    /// 文本取值；开关字段返回空串（调用点按字段类型取值）。
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Flag(_) => "",
        }
    }
}

/// 把粘贴文本插进一个字段缓冲；没有缓冲（不在输入态）时返回 `false`。
///
/// 设置字段都是单行输入框（对映 Textual `Input`）：粘贴只取首行，换行不会把
/// `Enter` 提交语义带进来——否则整段多行文本会被后面的换行拆成多次提交。
pub(crate) fn paste_into(input: Option<&mut Composer>, text: &str) -> bool {
    let Some(composer) = input else {
        return false;
    };
    let line = text.split(['\r', '\n']).next().unwrap_or("");
    if line.is_empty() {
        return true;
    }
    composer.insert(line);
    true
}

/// 一页表单的编辑草稿。
#[derive(Debug, Clone)]
pub struct FormState {
    kind: FormKind,
    values: Vec<FieldValue>,
    focused: usize,
    /// 正整数字段的输入缓冲；`None` 表示不在编辑态。
    input: Option<Composer>,
    status: String,
    /// 隐藏字段的判定依据（图像生成页：是否走 Gemini）。其余页恒为 `false`。
    gemini: bool,
}

impl FormState {
    /// 按字段表补齐/截断初值：缺的字段按字段类型补（开关补「关闭」、其余补空文本）。
    pub fn new(kind: FormKind, values: Vec<FieldValue>) -> Self {
        let specs = kind.specs();
        let mut values = values;
        values.truncate(specs.len());
        while values.len() < specs.len() {
            let spec = specs[values.len()];
            values.push(match spec.kind {
                FieldKind::Flag => FieldValue::Flag(false),
                _ => FieldValue::Text(String::new()),
            });
        }
        let mut state = Self {
            kind,
            values,
            focused: 0,
            input: None,
            status: String::new(),
            gemini: false,
        };
        let focused = state.first_visible(0);
        state.focused = focused;
        state
    }

    pub fn kind(&self) -> FormKind {
        self.kind
    }

    pub fn specs(&self) -> &'static [FieldSpec] {
        self.kind.specs()
    }

    pub fn values(&self) -> &[FieldValue] {
        &self.values
    }

    pub fn focused(&self) -> usize {
        self.focused
    }

    /// 第 N 个字段在当前服务商下是否显示。
    pub fn field_visible(&self, index: usize) -> bool {
        match self.specs().get(index) {
            Some(spec) => spec.visible_for(self.gemini),
            None => false,
        }
    }

    /// 当前显示的字段下标（渲染、导航与命中都按这份清单走）。
    pub fn visible_indices(&self) -> Vec<usize> {
        (0..self.specs().len())
            .filter(|index| self.field_visible(*index))
            .collect()
    }

    /// 从 `index` 起向后找到第一个显示的字段（含自身）；全隐藏时返回原下标。
    fn first_visible(&self, index: usize) -> usize {
        let count = self.specs().len();
        if count == 0 {
            return index;
        }
        for offset in 0..count {
            let candidate = (index + offset) % count;
            if self.field_visible(candidate) {
                return candidate;
            }
        }
        index
    }

    /// 设置服务商（图像生成页）；焦点落到当前仍显示的字段上。
    pub fn set_gemini(&mut self, gemini: bool) {
        self.gemini = gemini;
        let focused = self.first_visible(self.focused);
        self.focused = focused;
    }

    /// 直接把焦点移到第 N 个字段（鼠标点击用）；越界或该字段隐藏时不动。
    pub fn set_focused(&mut self, index: usize) {
        if index < self.specs().len() && self.field_visible(index) {
            // 换字段等同 `move_focus`：丢掉旧字段的输入缓冲，凭据明文不会跟着焦点
            // 跳到另一行、也不会被回车提交进另一行。
            if self.focused != index {
                self.input = None;
            }
            self.focused = index;
        }
    }

    pub fn input(&self) -> Option<&Composer> {
        self.input.as_ref()
    }

    /// 粘贴：把文本落进正在编辑的字段缓冲。
    ///
    /// 还没进输入态时按字段类型决定：可输入字段先进入输入态（对映 Textual `Input`
    /// 一直处于焦点，粘贴直接落值），开关与候选字段不接收、返回 `false`。
    pub fn paste(&mut self, text: &str) -> bool {
        if self.input.is_none() {
            let Some(FieldKind::Int | FieldKind::Float | FieldKind::Text | FieldKind::Secret) =
                self.field(self.focused).map(|spec| spec.kind)
            else {
                return false;
            };
            self.begin_input(self.focused);
        }
        paste_into(self.input.as_mut(), text)
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn set_status(&mut self, text: impl Into<String>) {
        self.status = text.into();
    }

    pub fn field(&self, index: usize) -> Option<FieldSpec> {
        self.specs().get(index).copied()
    }

    pub fn value(&self, index: usize) -> Option<&FieldValue> {
        self.values.get(index)
    }

    pub fn set_value(&mut self, index: usize, value: FieldValue) {
        if let Some(slot) = self.values.get_mut(index) {
            *slot = value;
        }
    }

    /// 用宿主回填的值覆盖草稿（字段数不足以覆盖全部字段时只改给出的部分）。
    pub fn set_values(&mut self, values: Vec<FieldValue>) {
        for (index, value) in values.into_iter().enumerate() {
            self.set_value(index, value);
        }
    }

    /// 字段之间循环移动；一移动就退出编辑态。跳过当前服务商下隐藏的字段。
    pub fn move_focus(&mut self, delta: isize) {
        self.input = None;
        let visible = self.visible_indices();
        let count = visible.len();
        if count == 0 {
            return;
        }
        let position = visible
            .iter()
            .position(|index| *index == self.focused)
            .unwrap_or(0) as isize;
        let next = (position + delta).rem_euclid(count as isize) as usize;
        self.focused = visible[next];
    }

    pub fn toggle_flag(&mut self, index: usize) {
        if let Some(FieldValue::Flag(flag)) = self.values.get_mut(index) {
            *flag = !*flag;
        }
    }

    /// 进输入态：缓冲区以当前值起步（对映 Python 的 `Input` 预填当前值）。
    ///
    /// 凭据字段例外：从空起步，且留空提交表示「不改动」（与 TTS 页的密钥行同一口径）。
    pub fn begin_input(&mut self, index: usize) {
        if !matches!(
            self.field(index).map(|spec| spec.kind),
            Some(FieldKind::Int)
                | Some(FieldKind::Float)
                | Some(FieldKind::Text)
                | Some(FieldKind::Secret)
        ) {
            return;
        }
        let mut composer = Composer::default();
        if let Some(value) = self.value(index) {
            if !matches!(
                self.field(index).map(|spec| spec.kind),
                Some(FieldKind::Secret)
            ) {
                composer.insert(value.text());
            }
        }
        self.input = Some(composer);
    }

    /// 编辑态键位：`Enter` 落进字段、`Esc` 放弃本次输入。
    ///
    /// 凭据字段提交空缓冲等于「没改」：草稿保持原值（掩码），要删掉已存凭据按 `Del`
    /// （见 [`Self::clear_secret`]），免得进了输入态随手回车就把密钥抹掉。
    pub fn input_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Enter => {
                self.commit_input();
                return;
            }
            KeyCode::Esc => {
                self.cancel_input();
                return;
            }
            _ => {}
        }
        let Some(composer) = self.input.as_mut() else {
            return;
        };
        match key {
            KeyCode::Char(character) => composer.insert(&character.to_string()),
            KeyCode::Backspace => composer.backspace(),
            KeyCode::Delete => composer.delete(),
            KeyCode::Left => composer.move_left(),
            KeyCode::Right => composer.move_right(),
            KeyCode::Home => composer.move_home(),
            KeyCode::End => composer.move_end(),
            _ => {}
        }
    }

    /// 把正在编辑的缓冲按 `Enter` 的规则落进当前字段并退出输入态。
    ///
    /// 保存（`Ctrl+S`）前也要调一次：用户填完新值常常直接按 `Ctrl+S` 而不再按回车，
    /// 不落缓冲就会读到旧草稿（已配凭据是掩码）——新输入的明文被静默丢弃、保存像是
    /// 没生效，且输入态连同明文继续挂在字段行上。返回 `true` 表示值确实被改写；
    /// 凭据字段交空缓冲仍算「没改」，只退出输入态。
    pub fn commit_input(&mut self) -> bool {
        let Some(mut composer) = self.input.take() else {
            return false;
        };
        let text = composer.take();
        let secret = matches!(
            self.field(self.focused).map(|spec| spec.kind),
            Some(FieldKind::Secret)
        );
        if secret && text.trim().is_empty() {
            return false;
        }
        self.set_value(self.focused, FieldValue::Text(text));
        true
    }

    /// 放弃正在进行的编辑：丢掉缓冲，草稿保持原值。
    pub fn cancel_input(&mut self) {
        self.input = None;
    }

    /// 清除第 N 个凭据字段的草稿：清空即「删掉磁盘上的这把凭据」。
    ///
    /// 只有凭据字段有这个动作：进去输入态再从空起步是「不改动」，界面上就再也没有
    /// 删掉一把已存密钥的办法，而按凭据是否非空决定可用的通路（联网搜索的 `mixed`）
    /// 会一直把它算作可用渠道。返回 `true` 表示确实清掉了一把已配置的凭据。
    pub fn clear_secret(&mut self, index: usize) -> bool {
        if !matches!(
            self.field(index).map(|spec| spec.kind),
            Some(FieldKind::Secret)
        ) {
            return false;
        }
        let had_value = self
            .value(index)
            .map(|value| !value.text().trim().is_empty())
            .unwrap_or(false);
        self.set_value(index, FieldValue::Text(String::new()));
        had_value
    }
}
