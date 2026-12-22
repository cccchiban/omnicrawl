//! 匹配引擎：结构感知（键名规则）为主、值类型规则层与熵兜底为辅，产出待脱敏值并完成替换。
//!
//! 语义基准是 Python `omnicrawl/llm/desensitization/engine.py`。三层顺序与设计稿一致：
//! 结构层（`.env` 赋值 / `key: value` / JSON 字符串值 / 已解析结构体的敏感键）→ 值类型规则层
//! （`rules.rs` 的 11 条规则）→ 熵兜底（长度 / 字符类混合 / 香农熵，形态白名单优先跳过）。
//! 命中值交给 `MaskContext::placeholder_for` 分配占位符；豁免表优先于命中。
//!
//! 值类型规则层是手写等价实现：Python 侧的每条正则在这里都有一份等价实现（行首锚定的赋值、
//! 转义感知的 JSON 串、以及熵兜底的一整组形态判定）。
//!
//! 屏蔽计划缓存（Python `plan_cache.py`）已接线：`mask_text` 先按缓存计划重放，未命中时
//! 用记录器收集各阶段区间、跑完再把计划写回缓存。计划不含原文，只记区间 + 稳定序号。

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;

use super::placeholder::{
    is_whole_placeholder_trimmed, label_for_category, label_for_gitleaks_rule, label_for_key,
    LABEL_ENTROPY,
};
use super::plan_cache::{stage_counter_field, MaskPlanBuilder, MaskPlanCache, PlanSpan};
use super::rules::{scan_pattern_rules, shannon_entropy_bits, PatternRule};
use super::{DesensitizationStats, PlaceholderCycle, PLACEHOLDER_MARKER};

// ── 键名规则（与 omnicrawl/mcp/security.py::_SENSITIVE_FIELD_NAMES 同步） ───

pub const SENSITIVE_KEY_WORDS: [&str; 12] = [
    "api_key",
    "apikey",
    "access_key",
    "secret_key",
    "authorization",
    "cookie",
    "password",
    "secret",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
];

pub const EXTRA_SENSITIVE_KEY_WORDS: [&str; 7] = [
    "passwd",
    "pwd",
    "credential",
    "credentials",
    "private_key",
    "session",
    "csrf",
];

const CN_SENSITIVE_WORDS: [&str; 7] =
    ["密码", "密钥", "令牌", "身份证", "手机号", "银行卡", "口令"];

pub const DEFAULT_EXEMPT_KEY_WORDS: [&str; 2] = ["public_key", "example"];

/// 熵兜底候选两侧剥离的标点：只替换值本体，标点与空白留在原文。
pub const ENTROPY_TOKEN_STRIP_CHARS: &str = "\"'`()[]{}<>,;!?*.:";

const ENTROPY_SEGMENT_MAX_LENGTH: usize = 10;
const WORD_SEGMENT_MIN_LENGTH: usize = 2;
const WORD_SEGMENT_MAX_LENGTH: usize = 20;
const NAMING_SEGMENT_MAX_LENGTH: usize = 18;
const CODE_PUNCTUATION_CHARS: &str = "()[]{}'\";,<>`";

/// 键名归一：去空白、大小写不敏感、`-` / 空白归一为 `_`、折叠重复下划线。
pub fn normalize_key(key: &str) -> String {
    let mut expanded = String::with_capacity(key.len());
    for character in key.trim().chars() {
        for lowered in character.to_lowercase() {
            if lowered.is_whitespace() || lowered == '-' {
                expanded.push('_');
            } else {
                expanded.push(lowered);
            }
        }
    }
    let mut normalized = String::with_capacity(expanded.len());
    for character in expanded.chars() {
        if character == '_' {
            if !normalized.is_empty() && !normalized.ends_with('_') {
                normalized.push('_');
            }
        } else {
            normalized.push(character);
        }
    }
    normalized.trim_matches('_').to_string()
}

fn normalize_keys<'a, I>(keys: I) -> HashSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut normalized = HashSet::new();
    for key in keys {
        let value = normalize_key(key);
        if !value.is_empty() {
            normalized.insert(value);
        }
    }
    normalized
}

/// 匹配单个词（含简单复数：`tokens` → `token`）。
fn matches_word(word: &str, words: &HashSet<String>) -> bool {
    if words.contains(word) {
        return true;
    }
    if let Some(stripped) = word.strip_suffix('s') {
        return words.contains(stripped);
    }
    false
}

/// 键名匹配：归一化全名 / `_` 分段命中 / 中文敏感词子串；豁免表优先。
pub struct SensitiveMatcher {
    sensitive: HashSet<String>,
    exempt: HashSet<String>,
}

impl SensitiveMatcher {
    pub fn new(extra_keys: &[String], exempt_keys: &[String]) -> Self {
        let mut sensitive: HashSet<String> = SENSITIVE_KEY_WORDS
            .iter()
            .chain(EXTRA_SENSITIVE_KEY_WORDS.iter())
            .map(|word| (*word).to_string())
            .collect();
        sensitive.extend(normalize_keys(extra_keys.iter().map(|key| key.as_str())));
        let mut exempt: HashSet<String> = DEFAULT_EXEMPT_KEY_WORDS
            .iter()
            .map(|word| (*word).to_string())
            .collect();
        exempt.extend(normalize_keys(exempt_keys.iter().map(|key| key.as_str())));
        Self { sensitive, exempt }
    }

    /// 判断键名是否命中敏感规则（豁免优先于命中）。
    pub fn is_sensitive(&self, key: &str) -> bool {
        self.sensitive_label(key).is_some()
    }

    /// 命中时返回类型标签（键名只归一化一次，避免「先判命中、再算类型」重复归一）。
    pub fn sensitive_label(&self, key: &str) -> Option<String> {
        let normalized = normalize_key(key);
        if normalized.is_empty() {
            return None;
        }
        let parts: Vec<&str> = normalized.split('_').collect();
        if self.exempt.contains(&normalized)
            || parts.iter().any(|part| matches_word(part, &self.exempt))
        {
            return None;
        }
        let matched = self.sensitive.contains(&normalized)
            || parts.iter().any(|part| matches_word(part, &self.sensitive))
            || CN_SENSITIVE_WORDS
                .iter()
                .any(|word| normalized.contains(word));
        if matched {
            Some(label_for_key(&normalized))
        } else {
            None
        }
    }
}

/// 跳过无需脱敏的值：空串、已脱敏串（`***`）、整串恰为一个占位符。
pub fn should_skip_value(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.trim_matches('*').is_empty() {
        return true;
    }
    is_whole_placeholder_trimmed(trimmed)
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    let haystack = haystack.as_bytes();
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0].to_ascii_lowercase();
    let mut index = 0;
    while index + needle.len() <= haystack.len() {
        if haystack[index].to_ascii_lowercase() == first
            && haystack[index..index + needle.len()].eq_ignore_ascii_case(needle)
        {
            return true;
        }
        index += 1;
    }
    false
}

/// 熵扫描剥离括号/空白后，占位符可能只剩 `TYPE_token` 本体：同样要豁免。
fn looks_like_placeholder_body(token: &str) -> bool {
    let Some(split) = token.rfind('_') else {
        return false;
    };
    let kind = &token[..split];
    let body = &token[split + 1..];
    super::placeholder::is_valid_type_label(kind) && super::placeholder::decode_token(body).is_some()
}

fn contains_placeholder_marker(token: &str) -> bool {
    contains_ignore_ascii_case(token, PLACEHOLDER_MARKER) || looks_like_placeholder_body(token)
}

// ── 熵兜底（形态白名单 + 字符类混合 + 香农熵） ─────────────────────────────

/// 纯字母 / 纯数字 token 是否按「词形标识符」跳过。
pub fn is_word_shaped_letters(token: &str) -> bool {
    let segments = split_word_boundaries(token);
    if segments.is_empty() {
        return false;
    }
    if segments.iter().any(|segment| {
        let length = segment.chars().count();
        !(WORD_SEGMENT_MIN_LENGTH..=WORD_SEGMENT_MAX_LENGTH).contains(&length)
    }) {
        return false;
    }
    let with_vowel = segments
        .iter()
        .filter(|segment| {
            segment
                .chars()
                .any(|character| matches!(character.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u'))
        })
        .count();
    with_vowel * 2 >= segments.len()
}

/// 按 camelCase / PascalCase / 下划线切段（对应 Python 的零宽断言 + `_+`）。
fn split_word_boundaries(token: &str) -> Vec<String> {
    let characters: Vec<char> = token.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    for (index, character) in characters.iter().enumerate() {
        if *character == '_' {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            continue;
        }
        let previous = index.checked_sub(1).and_then(|i| characters.get(i));
        let next = characters.get(index + 1);
        let lower_to_upper = previous.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && character.is_ascii_uppercase();
        let acronym_boundary = previous.is_some_and(|c| c.is_ascii_uppercase())
            && character.is_ascii_uppercase()
            && next.is_some_and(|c| c.is_ascii_lowercase());
        if (lower_to_upper || acronym_boundary) && !current.is_empty() {
            segments.push(std::mem::take(&mut current));
        }
        current.push(*character);
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// 熵兜底的形态白名单：哈希 / 地址 / 路径 / 词形标识符等一律跳过。
pub fn is_entropy_exempt(token: &str) -> bool {
    let stripped = token.trim_start_matches(['$', '@', '#', '_']);
    let token = if stripped.is_empty() { token } else { stripped };
    if contains_placeholder_marker(token)
        || super::placeholder::find_next_placeholder(token, 0).is_some()
    {
        return true;
    }
    if is_uuid(token)
        || is_hex(token)
        || is_hex_colon(token)
        || is_prefixed_hex(token)
        || is_version(token)
        || is_datetime(token)
    {
        return true;
    }
    if token.contains('/') || token.contains('\\') {
        return true;
    }
    if token
        .chars()
        .any(|character| CODE_PUNCTUATION_CHARS.contains(character))
    {
        return true;
    }
    if is_naming_chain(token) {
        return true;
    }
    if token.trim_end_matches('=').contains('=') {
        return true;
    }
    if let Some(body) = token.strip_suffix('=') {
        if is_naming_chain(body) {
            return true;
        }
    }
    if is_word_like_segmented(token) {
        return true;
    }
    if is_identifier(token) && !token.chars().any(|character| character.is_ascii_digit()) {
        return true;
    }
    false
}

/// 熵兜底候选判定：长度 + 单类开关 + 形态白名单 + 字符类混合 + 香农熵。
pub fn is_entropy_candidate(
    token: &str,
    min_length: usize,
    min_bits: f64,
    pure_letters: bool,
    pure_digits: bool,
) -> bool {
    let mut length = 0usize;
    let mut has_lower = false;
    let mut has_upper = false;
    let mut has_digit = false;
    let mut has_symbol = false;
    let mut all_alpha = true;
    let mut all_digit = true;
    for character in token.chars() {
        length += 1;
        has_lower |= character.is_ascii_lowercase();
        has_upper |= character.is_ascii_uppercase();
        has_digit |= character.is_ascii_digit();
        has_symbol |= !character.is_alphanumeric();
        all_alpha &= character.is_ascii_alphabetic();
        all_digit &= character.is_ascii_digit();
    }
    if length < min_length {
        return false;
    }
    if pure_digits && length > 0 && all_digit {
        return true;
    }
    if pure_letters && length > 0 && all_alpha {
        if is_hex(token) || contains_placeholder_marker(token) {
            return false;
        }
        return !is_word_shaped_letters(token);
    }
    if is_entropy_exempt(token) {
        return false;
    }
    if !has_lower && !has_upper {
        return false;
    }
    if !has_digit && !has_symbol {
        return false;
    }
    let classes = [has_lower, has_upper, has_digit, has_symbol]
        .iter()
        .filter(|flag| **flag)
        .count();
    if classes < 2 {
        return false;
    }
    shannon_entropy_bits(token) >= min_bits
}

/// 扫描文本并返回需要熵脱敏的 token 区间（字节偏移，标点保留在区间外）。
pub fn find_entropy_spans(
    text: &str,
    min_length: usize,
    min_bits: f64,
    pure_letters: bool,
    pure_digits: bool,
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    if text.is_empty() {
        return spans;
    }
    let minimum = min_length.max(1);
    let mut run_start: Option<usize> = None;
    for (index, character) in text.char_indices() {
        let printable = character.is_ascii_graphic();
        match (printable, run_start) {
            (true, None) => run_start = Some(index),
            (false, Some(start)) => {
                collect_entropy_span(
                    text,
                    start,
                    index,
                    minimum,
                    min_bits,
                    pure_letters,
                    pure_digits,
                    &mut spans,
                );
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        collect_entropy_span(
            text,
            start,
            text.len(),
            minimum,
            min_bits,
            pure_letters,
            pure_digits,
            &mut spans,
        );
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn collect_entropy_span(
    text: &str,
    start: usize,
    end: usize,
    min_length: usize,
    min_bits: f64,
    pure_letters: bool,
    pure_digits: bool,
    spans: &mut Vec<(usize, usize)>,
) {
    if end - start < min_length {
        return;
    }
    let mut body_start = start;
    let mut body_end = end;
    while body_start < body_end {
        let character = text[body_start..].chars().next().expect("非空");
        if !ENTROPY_TOKEN_STRIP_CHARS.contains(character) {
            break;
        }
        body_start += character.len_utf8();
    }
    while body_end > body_start {
        let character = text[..body_end].chars().next_back().expect("非空");
        if !ENTROPY_TOKEN_STRIP_CHARS.contains(character) {
            break;
        }
        body_end -= character.len_utf8();
    }
    if body_end <= body_start {
        return;
    }
    let token = &text[body_start..body_end];
    if is_entropy_candidate(token, min_length, min_bits, pure_letters, pure_digits) {
        spans.push((body_start, body_end));
    }
}

// ── 屏蔽上下文与三层替换 ───────────────────────────────────────────────────

/// 一次出站屏蔽的上下文：匹配器 + 周期注册表 + 审计计数 + 熵兜底参数。
pub struct MaskContext<'a> {
    pub matcher: &'a SensitiveMatcher,
    pub cycle: &'a mut PlaceholderCycle,
    pub stats: &'a mut DesensitizationStats,
    pub entropy_enabled: bool,
    pub entropy_min_length: usize,
    pub entropy_min_bits: f64,
    pub entropy_pure_letters: bool,
    pub entropy_pure_digits: bool,
    pub pattern_rules: &'a [PatternRule],
    /// gitleaks 规则（运行时正则）：排在值类型规则之后，重叠区间由先命中者占位。
    pub gitleaks_rules: &'a [super::gitleaks::GitleaksRule],
    /// 屏蔽计划缓存（运行时实例级）：`None` 等价于未接线，屏蔽路径不走计划重放与记录。
    pub plan_cache: Option<Arc<MaskPlanCache>>,
    /// 本次文本屏蔽的计划记录器；只有 [`MaskContext::recording_copy`] 产出的副本带记录器。
    pub plan_builder: Option<MaskPlanBuilder>,
}

impl MaskContext<'_> {
    /// 值 → 占位符；被跳过（空串 / 已脱敏 / 占位符样式）时返回 `None`。
    ///
    /// `kind` 是类型标签（`EMAIL` / `PASSWORD` / ...）；同值始终沿用首次登记的类型。
    pub fn placeholder_for(&mut self, value: &str, kind: &str) -> Option<String> {
        if should_skip_value(value) {
            self.stats.skipped_values += 1;
            return None;
        }
        let (seq, created, label) = self.cycle.seq_for_value_typed(value, kind);
        if created {
            self.stats.values_masked += 1;
        }
        Some(super::format_placeholder(&label, seq))
    }

    /// 登记值并返回占位符与序号（被跳过的值返回 `(None, None)`）。
    pub fn placeholder_and_seq(&mut self, value: &str, kind: &str) -> (Option<String>, Option<u64>) {
        if should_skip_value(value) {
            self.stats.skipped_values += 1;
            return (None, None);
        }
        let (seq, created, label) = self.cycle.seq_for_value_typed(value, kind);
        if created {
            self.stats.values_masked += 1;
        }
        if let Some(builder) = self.plan_builder.as_mut() {
            builder.note_registration();
        }
        (Some(super::format_placeholder(&label, seq)), Some(seq))
    }

    /// 把 `text[start..end]` 替换为占位符，并记录该区间（启用计划缓存时）。
    ///
    /// `value` 用于「值与文本切片不一致」的类型（JSON 转义）：不一致时不记录区间，
    /// 该文本的计划因「记录数 != 分配数」判为不可重放，只损失速度、不改语义。
    pub fn placeholder_at(
        &mut self,
        text: &str,
        start: usize,
        end: usize,
        value: Option<&str>,
        kind: &str,
    ) -> Option<String> {
        let sliced = &text[start..end];
        let target = value.unwrap_or(sliced);
        let (placeholder, seq) = self.placeholder_and_seq(target, kind);
        let placeholder = placeholder?;
        if let Some(builder) = self.plan_builder.as_mut() {
            if let Some(seq) = seq {
                if value.is_none() || value == Some(sliced) {
                    builder.record(start, end, seq);
                }
            }
        }
        Some(placeholder)
    }

    /// 开启一个新的计划阶段（对应一次赋值替换 / 一层规则）；未启用计划缓存时为空操作。
    pub fn begin_stage(&mut self, counter: &str) {
        if let Some(builder) = self.plan_builder.as_mut() {
            builder.begin_stage(counter);
        }
    }

    /// 返回带计划记录器的上下文副本；两侧共享匹配器、周期注册表与计数。
    ///
    /// 未启用计划缓存时副本同样没有记录器（等价于直接沿用原上下文）。
    pub fn recording_copy(&mut self) -> MaskContext<'_> {
        let cache = self.plan_cache.clone();
        let builder = cache.as_ref().map(|_| MaskPlanBuilder::new());
        MaskContext {
            matcher: self.matcher,
            cycle: &mut *self.cycle,
            stats: &mut *self.stats,
            entropy_enabled: self.entropy_enabled,
            entropy_min_length: self.entropy_min_length,
            entropy_min_bits: self.entropy_min_bits,
            entropy_pure_letters: self.entropy_pure_letters,
            entropy_pure_digits: self.entropy_pure_digits,
            pattern_rules: self.pattern_rules,
            gitleaks_rules: self.gitleaks_rules,
            plan_cache: cache,
            plan_builder: builder,
        }
    }

    /// 把本次文本屏蔽的匹配计划写入缓存；计划不完整或未启用缓存时跳过。
    pub fn store_plan(&mut self, text: &str) {
        let Some(cache) = self.plan_cache.clone() else {
            return;
        };
        let Some(builder) = self.plan_builder.take() else {
            return;
        };
        if let Some(plan) = builder.build() {
            cache.put(text, plan);
        }
    }

    /// 按缓存的匹配计划重建屏蔽结果；未启用缓存 / 未命中 / 计划失效时返回 `None`。
    ///
    /// 计划内的区间按各自阶段的输入文本记录，逐阶段重放即可复现原坐标；每个区间都
    /// 从当前文本重新取值并走 [`MaskContext::placeholder_for`]，因此当前周期照样登记
    /// 原文（可还原）。序号与计划不一致时按未命中收场，让调用方走完整屏蔽。
    pub fn replay_plan(&mut self, text: &str) -> Option<String> {
        let cache = self.plan_cache.clone()?;
        let plan = cache.get_shared(text)?;
        let mut result = text.to_string();
        for (stage_index, stage) in plan.stages.iter().enumerate() {
            // 阶段内按起点降序应用：区间替换会改变长度，靠后区间的坐标只在它右侧文本未被动过时成立。
            // 规则层 / 熵兜底层逆序应用替换、记录顺序也是降序；结构层正序记录，
            // 靠这里排序纠正。占位符按降序登记以保持与完整屏蔽一致的序号分配顺序，
            // 替换文本则一次性线性拼装（避免逐区间 replace_range 的反复搬移）。
            let mut ordered: Vec<&PlanSpan> = stage.iter().collect();
            ordered.sort_by(|left, right| right.start.cmp(&left.start));
            let mut replacements: Vec<(usize, usize, String)> = Vec::with_capacity(ordered.len());
            for span in ordered {
                if span.start > span.end
                    || span.end > result.len()
                    || !result.is_char_boundary(span.start)
                    || !result.is_char_boundary(span.end)
                {
                    report_plan_misalignment(text, stage_index, span, &result);
                    cache.note_invalid();
                    return None;
                }
                let kind = self
                    .cycle
                    .kind_for_seq(span.seq)
                    .unwrap_or_else(|| LABEL_ENTROPY.to_string());
                let expected = super::format_placeholder(&kind, span.seq);
                let before = self.stats.values_masked;
                let placeholder = {
                    let value = &result[span.start..span.end];
                    self.placeholder_for(value, &kind)
                };
                if placeholder.as_deref() != Some(expected.as_str()) {
                    cache.note_invalid();
                    return None;
                }
                let placeholder = placeholder.expect("上面已比对过是否为 None");
                if let Some(field) = stage_counter_field(&span.counter) {
                    if self.stats.values_masked > before {
                        note_stage_counter(self.stats, field);
                    }
                }
                replacements.push((span.start, span.end, placeholder));
            }
            let mut next = String::with_capacity(result.len());
            let mut cursor = 0;
            for (start, end, placeholder) in replacements.iter().rev() {
                if *start < cursor {
                    cache.note_invalid();
                    return None;
                }
                next.push_str(&result[cursor..*start]);
                next.push_str(placeholder);
                cursor = *end;
            }
            next.push_str(&result[cursor..]);
            result = next;
        }
        Some(result)
    }
}

/// 计划与文本不对齐时的诊断：诊断输出已随环境变量开关一并移除，保留空实现与调用点。
fn report_plan_misalignment(
    _text: &str,
    _stage_index: usize,
    _span: &super::plan_cache::PlanSpan,
    _result: &str,
) {
}

/// 按阶段标签把「本周期首次登记」计入对应计数口径。
///
/// 标签表来自 [`super::plan_cache::STAGE_COUNTER_FIELDS`]（`rules` / `entropy`），
/// 与未命中路径里各层自己的计数同义。
fn note_stage_counter(stats: &mut DesensitizationStats, field: &str) {
    match field {
        "rules_masked" => stats.rules_masked += 1,
        "entropy_masked" => stats.entropy_masked += 1,
        _ => {}
    }
}

/// 递归处理 dict / list：敏感键（或其子树）下的字符串叶子替换为占位符。
pub fn mask_structured_value(value: &Value, ctx: &mut MaskContext<'_>) -> Value {
    mask_structured_value_opt(value, ctx).unwrap_or_else(|| value.clone())
}

/// 结构化屏蔽的惰性版本：整棵子树没有任何变化时返回 `None`（不复制未变数据）。
fn mask_structured_value_opt(value: &Value, ctx: &mut MaskContext<'_>) -> Option<Value> {
    match value {
        Value::Object(entries) => {
            mask_structured_object_opt(entries, ctx).map(Value::Object)
        }
        Value::Array(items) => {
            let mut changed = false;
            let mut masked_items = Vec::with_capacity(items.len());
            for item in items {
                let masked = mask_structured_value_opt(item, ctx);
                changed |= masked.is_some();
                masked_items.push((item, masked));
            }
            if !changed {
                return None;
            }
            Some(Value::Array(
                masked_items
                    .into_iter()
                    .map(|(original, masked)| masked.unwrap_or_else(|| original.clone()))
                    .collect(),
            ))
        }
        Value::String(text) => {
            let masked = mask_text_opt(text, ctx);
            if masked.as_ref() == text {
                None
            } else {
                Some(Value::String(masked.into_owned()))
            }
        }
        _ => None,
    }
}

/// 工具参数对象直接走这条路径：命中敏感键时按其类型标签替换，未变化返回 `None`。
pub(crate) fn mask_structured_map(
    entries: &serde_json::Map<String, Value>,
    ctx: &mut MaskContext<'_>,
) -> Option<serde_json::Map<String, Value>> {
    mask_structured_object_opt(entries, ctx)
}

fn mask_structured_object_opt(
    entries: &serde_json::Map<String, Value>,
    ctx: &mut MaskContext<'_>,
) -> Option<serde_json::Map<String, Value>> {
    let mut changed = false;
    let mut entries_view: Vec<(&String, &Value, Option<Value>)> = Vec::with_capacity(entries.len());
    for (key, item) in entries {
        let masked = match ctx.matcher.sensitive_label(key) {
            Some(kind) => mask_sensitive_subtree_opt(item, ctx, &kind),
            None => mask_structured_value_opt(item, ctx),
        };
        changed |= masked.is_some();
        entries_view.push((key, item, masked));
    }
    if !changed {
        return None;
    }
    let mut result = serde_json::Map::with_capacity(entries.len());
    for (key, original, masked) in entries_view {
        result.insert(
            key.clone(),
            masked.unwrap_or_else(|| original.clone()),
        );
    }
    Some(result)
}

/// 敏感键之下的子树：所有字符串叶子都视为值并脱敏（沿用键的类型标签）；未变化返回 `None`。
fn mask_sensitive_subtree_opt(
    value: &Value,
    ctx: &mut MaskContext<'_>,
    kind: &str,
) -> Option<Value> {
    match value {
        Value::String(text) => ctx
            .placeholder_for(text, kind)
            .map(Value::String),
        Value::Object(entries) => {
            let mut changed = false;
            let mut entries_view: Vec<(&String, &Value, Option<Value>)> =
                Vec::with_capacity(entries.len());
            for (key, item) in entries {
                let masked = mask_sensitive_subtree_opt(item, ctx, kind);
                changed |= masked.is_some();
                entries_view.push((key, item, masked));
            }
            if !changed {
                return None;
            }
            let mut result = serde_json::Map::with_capacity(entries.len());
            for (key, original, masked) in entries_view {
                result.insert(key.clone(), masked.unwrap_or_else(|| original.clone()));
            }
            Some(Value::Object(result))
        }
        Value::Array(items) => {
            let mut changed = false;
            let mut masked_items = Vec::with_capacity(items.len());
            for item in items {
                let masked = mask_sensitive_subtree_opt(item, ctx, kind);
                changed |= masked.is_some();
                masked_items.push((item, masked));
            }
            if !changed {
                return None;
            }
            Some(Value::Array(
                masked_items
                    .into_iter()
                    .map(|(original, masked)| masked.unwrap_or_else(|| original.clone()))
                    .collect(),
            ))
        }
        _ => None,
    }
}

/// 文本匹配：结构感知 → 值类型规则层 → 熵兜底。
///
/// 启用计划缓存时先按缓存计划重放；未命中则用带记录器的副本跑完各层，再把本次计划写回缓存。
/// 阶段划分与 Python 侧一致（三步结构层各占一个无名阶段，规则层与熵兜底各带标签），
/// 阶段内的坐标同源，逐一重放即可复现原结果。
///
/// 各阶段只在真正发生替换时产出新串（`Option<String>`），未命中的阶段零拷贝透传，
/// 最后统一组装一次——避免逐层克隆整段消息。
pub fn mask_text(text: &str, ctx: &mut MaskContext<'_>) -> String {
    mask_text_opt(text, ctx).into_owned()
}

/// 同 [`mask_text`]，但全程没有发生任何替换时借用原文（零拷贝透传）。
pub(crate) fn mask_text_opt<'a>(text: &'a str, ctx: &mut MaskContext<'_>) -> Cow<'a, str> {
    if text.is_empty() {
        return Cow::Borrowed(text);
    }
    if let Some(replayed) = ctx.replay_plan(text) {
        return Cow::Owned(replayed);
    }
    let mut local = ctx.recording_copy();
    local.begin_stage("");
    let mut owned = substitute_assignments(text, &mut local, AssignmentKind::Env);
    local.begin_stage("");
    if let Some(next) = substitute_assignments(owned.as_deref().unwrap_or(text), &mut local, AssignmentKind::KeyValue) {
        owned = Some(next);
    }
    local.begin_stage("");
    if let Some(next) = substitute_json_pairs(owned.as_deref().unwrap_or(text), &mut local) {
        owned = Some(next);
    }
    if !local.pattern_rules.is_empty() || !local.gitleaks_rules.is_empty() {
        if let Some(next) = mask_pattern_text(owned.as_deref().unwrap_or(text), &mut local) {
            owned = Some(next);
        }
    }
    if local.entropy_enabled {
        if let Some(next) = mask_entropy_text(owned.as_deref().unwrap_or(text), &mut local) {
            owned = Some(next);
        }
    }
    local.store_plan(text);
    match owned {
        Some(result) => Cow::Owned(result),
        None => Cow::Borrowed(text),
    }
}

/// 值类型规则层：命中区间替换为占位符（重叠区间由先命中的规则占位）。
///
/// 值类型规则（手写匹配器）排在 gitleaks 规则之前：与 Python 的 `build_enabled_rules` 顺序一致，
/// gitleaks 命中只在不与前者重叠时才登记。
fn mask_pattern_text(text: &str, ctx: &mut MaskContext<'_>) -> Option<String> {
    let pattern_hits = scan_pattern_rules(text, ctx.pattern_rules);
    let mut hits: Vec<(usize, usize, String, String)> = pattern_hits
        .iter()
        .map(|hit| {
            (
                hit.start,
                hit.end,
                hit.value.clone(),
                label_for_category(hit.category).to_string(),
            )
        })
        .collect();
    if !ctx.gitleaks_rules.is_empty() {
        let mut accepted: Vec<(usize, usize)> = pattern_hits
            .iter()
            .map(|hit| (hit.start, hit.end))
            .collect();
        accepted.sort_by_key(|(start, _)| *start);
        hits.extend(
            super::gitleaks::scan_gitleaks_rules(text, ctx.gitleaks_rules, &mut accepted)
                .into_iter()
                .map(|hit| {
                    let kind = label_for_gitleaks_rule(&hit.rule_id);
                    (hit.start, hit.end, hit.value, kind)
                }),
        );
        hits.sort_by_key(|(start, _, _, _)| *start);
    }
    if hits.is_empty() {
        return None;
    }
    ctx.begin_stage("rules");
    // 与旧实现一致：逆序登记占位符（序号分配顺序不变），再正序一次性拼装结果。
    let mut replacements: Vec<(usize, usize, String)> = Vec::with_capacity(hits.len());
    for (start, end, value, kind) in hits.iter().rev() {
        let before = ctx.stats.values_masked;
        let placeholder = match ctx.placeholder_at(text, *start, *end, Some(value), kind) {
            Some(placeholder) => placeholder,
            None => continue,
        };
        if ctx.stats.values_masked > before {
            ctx.stats.rules_masked += 1;
        }
        replacements.push((*start, *end, placeholder));
    }
    if replacements.is_empty() {
        return None;
    }
    let mut result = String::with_capacity(text.len() + replacements.len() * 20);
    let mut cursor = 0;
    for (start, end, placeholder) in replacements.iter().rev() {
        if *start < cursor {
            continue;
        }
        result.push_str(&text[cursor..*start]);
        result.push_str(placeholder);
        cursor = *end;
    }
    result.push_str(&text[cursor..]);
    Some(result)
}

/// 对结构层未覆盖的剩余文本做熵兜底；已生成的占位符不参与候选。
fn mask_entropy_text(text: &str, ctx: &mut MaskContext<'_>) -> Option<String> {
    let spans = find_entropy_spans(
        text,
        ctx.entropy_min_length,
        ctx.entropy_min_bits,
        ctx.entropy_pure_letters,
        ctx.entropy_pure_digits,
    );
    if spans.is_empty() {
        return None;
    }
    ctx.begin_stage("entropy");
    let mut replacements: Vec<(usize, usize, String)> = Vec::with_capacity(spans.len());
    for (start, end) in spans.iter().rev() {
        let before = ctx.stats.values_masked;
        let placeholder = match ctx.placeholder_at(text, *start, *end, None, LABEL_ENTROPY) {
            Some(placeholder) => placeholder,
            None => continue,
        };
        if ctx.stats.values_masked > before {
            ctx.stats.entropy_masked += 1;
        }
        replacements.push((*start, *end, placeholder));
    }
    if replacements.is_empty() {
        return None;
    }
    let mut result = String::with_capacity(text.len() + replacements.len() * 20);
    let mut cursor = 0;
    for (start, end, placeholder) in replacements.iter().rev() {
        if *start < cursor {
            continue;
        }
        result.push_str(&text[cursor..*start]);
        result.push_str(placeholder);
        cursor = *end;
    }
    result.push_str(&text[cursor..]);
    Some(result)
}

// ── 结构层：行首赋值与 JSON 串 ────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum AssignmentKind {
    Env,
    KeyValue,
}

/// 行首赋值替换：`.env` / shell（`KEY=VALUE`）与 `key: value` 两种形态共用一套处理。
///
/// 全程按字节切片扫描（不再逐行构建 `Vec<char>` 与偏移表），只有确实发生替换时才
/// 惰性创建输出串。
fn substitute_assignments(
    text: &str,
    ctx: &mut MaskContext<'_>,
    kind: AssignmentKind,
) -> Option<String> {
    let mut output: Option<String> = None;
    let mut cursor = 0usize;
    let mut line_start = 0usize;
    while line_start < text.len() {
        if let Some(found) = assignment_at(text, line_start, kind) {
            if let Some(replacement) = replace_assignment(text, &found, ctx) {
                let out = output.get_or_insert_with(|| String::with_capacity(text.len()));
                out.push_str(&text[cursor..found.match_start]);
                out.push_str(&replacement);
                cursor = found.match_end;
            }
            line_start = found.match_end;
            continue;
        }
        match text[line_start..].find('\n') {
            Some(offset) => {
                line_start += offset + 1;
                if line_start >= text.len() {
                    break;
                }
            }
            None => break,
        }
    }
    let mut out = output?;
    out.push_str(&text[cursor..]);
    Some(out)
}

struct AssignmentMatch<'a> {
    match_start: usize,
    match_end: usize,
    key: &'a str,
    raw_value: &'a str,
}

/// 在 `line_start` 起尝试匹配一条赋值；返回整体区间、键名与右侧原文的借用切片。
fn assignment_at(text: &str, line_start: usize, kind: AssignmentKind) -> Option<AssignmentMatch<'_>> {
    if line_start >= text.len() {
        return None;
    }
    let rest = &text[line_start..];
    let mut index = skip_ws_str(rest, 0);
    if kind == AssignmentKind::Env && rest[index..].starts_with("export") {
        let after = skip_ws_str(rest, index + 6);
        if after > index + 6 {
            index = after;
        }
    }
    let key_end = key_end_str(rest, index, kind)?;
    let key = &rest[index..key_end];
    let equals = skip_ws_str(rest, key_end);
    let separator = match kind {
        AssignmentKind::Env => rest.as_bytes().get(equals) == Some(&b'='),
        AssignmentKind::KeyValue => rest.as_bytes().get(equals) == Some(&b':'),
    };
    if !separator {
        return None;
    }
    let mut value_start = equals + 1;
    if kind == AssignmentKind::Env {
        value_start = skip_ws_str(rest, value_start);
    } else {
        let after = skip_ws_str(rest, value_start);
        if after == value_start {
            return None;
        }
        value_start = after;
    }
    match rest[value_start..].chars().next() {
        Some(character) if !character.is_whitespace() => {}
        _ => return None,
    }
    let value_end = rest[value_start..]
        .find('\n')
        .map(|offset| value_start + offset)
        .unwrap_or(rest.len());
    let raw_value = &rest[value_start..value_end];
    Some(AssignmentMatch {
        match_start: line_start,
        match_end: line_start + value_end,
        key,
        raw_value,
    })
}

fn skip_ws_str(text: &str, from: usize) -> usize {
    let mut cursor = from;
    while cursor < text.len() {
        let Some(character) = text[cursor..].chars().next() else {
            break;
        };
        if !character.is_whitespace() {
            break;
        }
        cursor += character.len_utf8();
    }
    cursor
}

/// 键名：`[A-Za-z_][A-Za-z0-9_]{0,63}`（KV 形态额外允许 `.` 与 `-`）。
fn key_end_str(text: &str, start: usize, kind: AssignmentKind) -> Option<usize> {
    let bytes = text.as_bytes();
    let first = *bytes.get(start)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut end = start + 1;
    while let Some(&byte) = bytes.get(end) {
        let allowed = byte.is_ascii_alphanumeric()
            || byte == b'_'
            || (kind == AssignmentKind::KeyValue && matches!(byte, b'.' | b'-'));
        if !allowed {
            break;
        }
        end += 1;
    }
    (end - start <= 64).then_some(end)
}

fn replace_assignment(
    text: &str,
    found: &AssignmentMatch<'_>,
    ctx: &mut MaskContext<'_>,
) -> Option<String> {
    let kind = ctx.matcher.sensitive_label(found.key)?;
    let (body_start, body_end) = assignment_value_body(found.raw_value)?;
    let value_offset = found.match_end - found.raw_value.len();
    // 区间按阶段输入文本（`text`）记录；被跳过的值由 `placeholder_at` 返回 `None`。
    let placeholder = ctx.placeholder_at(
        text,
        value_offset + body_start,
        value_offset + body_end,
        None,
        &kind,
    )?;
    let mut replaced = String::with_capacity(
        found.match_end - found.match_start - (body_end - body_start) + placeholder.len(),
    );
    replaced.push_str(&text[found.match_start..value_offset + body_start]);
    replaced.push_str(&placeholder);
    replaced.push_str(&text[value_offset + body_end..found.match_end]);
    Some(replaced)
}

/// 定位赋值右侧的值本体区间（相对 `raw_value`）；形态不明确时返回 `None`。
fn assignment_value_body(raw_value: &str) -> Option<(usize, usize)> {
    let stripped = raw_value.trim_end();
    if stripped.is_empty() {
        return None;
    }
    if let Some(quote) = stripped.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let rest = &stripped[quote.len_utf8()..];
        return rest
            .find(quote)
            .map(|closing| (quote.len_utf8(), quote.len_utf8() + closing));
    }
    let body_end = inline_comment_start(stripped);
    if body_end == 0 {
        return None;
    }
    Some((0, body_end))
}

/// 无引号值的行内注释起点（`#` 在串首或前一个字符为空白时才算注释）。
fn inline_comment_start(text: &str) -> usize {
    for (index, character) in text.char_indices() {
        if character == '#'
            && (index == 0
                || text[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|previous| previous.is_whitespace()))
        {
            return text[..index].trim_end().len();
        }
    }
    text.len()
}

/// JSON 字符串值对：`"key": "value"`（转义感知，键与值各自解转义后再判定）。
fn substitute_json_pairs(text: &str, ctx: &mut MaskContext<'_>) -> Option<String> {
    let mut output: Option<String> = None;
    let mut cursor = 0usize;
    let mut index = 0usize;
    let bytes = text.as_bytes();
    while index < bytes.len() {
        if bytes[index] != b'"' {
            index += 1;
            continue;
        }
        let Some((raw_key, raw_value, value_start, value_end, match_end)) =
            json_pair_at(text, index)
        else {
            index += 1;
            continue;
        };
        if let Some(kind) = ctx
            .matcher
            .sensitive_label(&unescape_json_string(raw_key))
        {
            let value = unescape_json_string(raw_value);
            if let Some(placeholder) =
                ctx.placeholder_at(text, value_start, value_end, Some(&value), &kind)
            {
                let out = output.get_or_insert_with(|| String::with_capacity(text.len()));
                out.push_str(&text[cursor..value_start]);
                out.push_str(&placeholder);
                cursor = value_end;
            }
        }
        index = match_end;
    }
    let mut out = output?;
    out.push_str(&text[cursor..]);
    Some(out)
}

/// 在 `index` 起匹配 `"key"\s*:\s*"value"`，返回各片段（全部借用原文）。
fn json_pair_at(text: &str, index: usize) -> Option<(&str, &str, usize, usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(index) != Some(&b'"') {
        return None;
    }
    let (raw_key, after_key) = json_string_body(text, index + 1, 1, 80)?;
    let colon = skip_ws_str(text, after_key);
    if bytes.get(colon) != Some(&b':') {
        return None;
    }
    let value_quote = skip_ws_str(text, colon + 1);
    if bytes.get(value_quote) != Some(&b'"') {
        return None;
    }
    let value_start = value_quote + 1;
    let (raw_value, after_value) = json_string_body(text, value_start, 0, usize::MAX)?;
    let value_end = after_value - 1;
    Some((raw_key, raw_value, value_start, value_end, after_value))
}

/// 读取一个 JSON 串的正文（起始位置在开引号之后），返回 `(正文, 闭引号之后的位置)`。
///
/// 直接按字节推进；转义对按 1 个 atom 计，与旧实现口径一致。
fn json_string_body(
    text: &str,
    start: usize,
    min_atoms: usize,
    max_atoms: usize,
) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut atoms = 0usize;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            atoms += 1;
            if atoms > max_atoms {
                return None;
            }
            index += 1;
            if index >= bytes.len() {
                return None;
            }
            let escaped = text[index..].chars().next()?;
            index += escaped.len_utf8();
            continue;
        }
        if byte == b'"' {
            if atoms < min_atoms {
                return None;
            }
            return Some((&text[start..index], index + 1));
        }
        atoms += 1;
        if atoms > max_atoms {
            return None;
        }
        let character = text[index..].chars().next()?;
        index += character.len_utf8();
    }
    None
}

/// JSON 串正文解转义；解析失败时原样返回（无转义时零拷贝借用）。
fn unescape_json_string(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\\') {
        return Cow::Borrowed(raw);
    }
    match serde_json::from_str::<Value>(&format!("\"{raw}\"")) {
        Ok(Value::String(value)) => Cow::Owned(value),
        _ => Cow::Borrowed(raw),
    }
}

// ── 形态判定（Python 侧各条正则的等价实现） ────────────────────────────────

fn is_pure_digits(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|character| character.is_ascii_digit())
}

fn is_hex(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|character| character.is_ascii_hexdigit())
}

fn is_identifier(token: &str) -> bool {
    let mut characters = token.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn is_uuid(token: &str) -> bool {
    let groups = [8_usize, 4, 4, 4, 12];
    let parts: Vec<&str> = token.split('-').collect();
    parts.len() == groups.len()
        && parts
            .iter()
            .zip(groups.iter())
            .all(|(part, size)| part.len() == *size && is_hex(part))
}

fn is_hex_colon(token: &str) -> bool {
    let parts: Vec<&str> = token.split(':').collect();
    if parts.len() < 3 {
        return false;
    }
    parts
        .iter()
        .all(|part| !part.is_empty() && part.len() <= 4 && is_hex(part))
}

fn is_prefixed_hex(token: &str) -> bool {
    let Some((prefix, value)) = token.split_once(':') else {
        return false;
    };
    if prefix.is_empty() || prefix.len() > 16 {
        return false;
    }
    let mut characters = prefix.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    if !characters.all(|character| character.is_ascii_alphanumeric() || character == '_') {
        return false;
    }
    value.len() >= 16 && is_hex(value)
}

fn is_version(token: &str) -> bool {
    let body = token.strip_prefix('v').unwrap_or(token);
    let (core, suffix) = match body.find(['-', '+']) {
        Some(index) => (&body[..index], Some(&body[index..])),
        None => (body, None),
    };
    let mut parts = core.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if !is_pure_digits(first) {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() || rest.len() > 3 || !rest.iter().all(|part| is_pure_digits(part)) {
        return false;
    }
    match suffix {
        None => true,
        Some(value) => {
            value.len() >= 2
                && value
                    .chars()
                    .skip(1)
                    .all(|character| character.is_ascii_alphanumeric() || ".+-".contains(character))
        }
    }
}

fn is_datetime(token: &str) -> bool {
    // 日期部分是 ASCII：先按字符边界切出前 10 个字符，避免在非边界处切片。
    let boundaries: Vec<usize> = token.char_indices().map(|(index, _)| index).collect();
    let Some(&start) = boundaries.first() else {
        return false;
    };
    let date_end = match boundaries.get(10) {
        Some(end) => *end,
        None => return false,
    };
    let date = &token[start..date_end];
    let rest = &token[date_end..];
    if !(date.as_bytes()[4] == b'-' && date.as_bytes()[7] == b'-') {
        return false;
    }
    if !is_pure_digits(&date[..4]) || !is_pure_digits(&date[5..7]) || !is_pure_digits(&date[8..]) {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    let mut characters = rest.chars();
    if !matches!(characters.next(), Some('T') | Some(' ')) {
        return false;
    }
    let time = characters.as_str();
    time.len() >= 5
        && is_pure_digits(&time[..2])
        && time.as_bytes()[2] == b':'
        && is_pure_digits(&time[3..5])
        && time_suffix_ok(&time[5..])
}

fn time_suffix_ok(rest: &str) -> bool {
    if rest.is_empty() {
        return true;
    }
    if let Some(body) = rest.strip_prefix('Z') {
        return body.is_empty();
    }
    if let Some(body) = rest.strip_prefix(':') {
        if body.len() < 2 || !is_pure_digits(&body[..2]) {
            return false;
        }
        let tail = &body[2..];
        if tail.is_empty() {
            return true;
        }
        if let Some(fraction) = tail.strip_prefix('.') {
            return is_pure_digits(fraction);
        }
        return timezone_ok(tail);
    }
    timezone_ok(rest)
}

fn timezone_ok(rest: &str) -> bool {
    let mut characters = rest.chars();
    if !matches!(characters.next(), Some('+') | Some('-')) {
        return false;
    }
    let body = characters.as_str();
    if body.len() == 4 {
        return is_pure_digits(body);
    }
    if body.len() == 5 && body.as_bytes()[2] == b':' {
        return is_pure_digits(&body[..2]) && is_pure_digits(&body[3..]);
    }
    false
}

fn is_word_like_segmented(token: &str) -> bool {
    if !token
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        return false;
    }
    let segments: Vec<&str> = token
        .split(['_', '-'])
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 2 {
        return false;
    }
    segments
        .iter()
        .map(|segment| segment.chars().count())
        .max()
        .unwrap_or(0)
        < ENTROPY_SEGMENT_MAX_LENGTH
}

fn is_naming_chain(token: &str) -> bool {
    let separators = |character: char| matches!(character, '_' | '.' | '-' | ':' | '|');
    let trimmed = token.trim_end_matches(separators);
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return false;
    }
    let segments: Vec<&str> = trimmed
        .split(separators)
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 2 {
        return false;
    }
    if segments.iter().any(|segment| {
        segment
            .chars()
            .any(|character| !character.is_ascii_alphanumeric())
    }) {
        return false;
    }
    segments.iter().all(|segment| {
        segment.chars().count() < NAMING_SEGMENT_MAX_LENGTH
            || !segment.chars().any(|character| character.is_ascii_digit())
    })
}

#[cfg(test)]
mod plan_cache_tests {
    use super::*;
    use crate::desensitization::plan_cache::{MaskPlan, MaskPlanCache, PlanSpan};
    use crate::desensitization::rules::builtin_rules;
    use crate::desensitization::SequenceRegistry;

    /// 用同一份上下文按顺序屏蔽多段文本（可选挂计划缓存），返回结果。
    fn run(texts: &[&str], cache: Option<Arc<MaskPlanCache>>) -> Vec<String> {
        let empty: Vec<String> = Vec::new();
        let matcher = SensitiveMatcher::new(&empty, &empty);
        let rules = builtin_rules();
        let mut registry = SequenceRegistry::new();
        let (mut cycle, _) = registry.begin_cycle("计划缓存");
        let mut stats = DesensitizationStats::default();
        let mut ctx = MaskContext {
            matcher: &matcher,
            cycle: &mut cycle,
            stats: &mut stats,
            entropy_enabled: false,
            entropy_min_length: 0,
            entropy_min_bits: 0.0,
            entropy_pure_letters: false,
            entropy_pure_digits: false,
            pattern_rules: rules,
            gitleaks_rules: &[],
            plan_cache: cache,
            plan_builder: None,
        };
        texts.iter().map(|text| mask_text(text, &mut ctx)).collect()
    }

    /// 同一段文本重复屏蔽：第二次走缓存重放，结果与第一次逐字一致。
    #[test]
    fn repeated_text_hits_the_cached_plan() {
        let cache = Arc::new(MaskPlanCache::default());
        let secret = ["A1b2C3d4E5f6G7h8", "I9j0K1l2M3n4"].concat();
        let text = format!("API_KEY={secret}");
        let outputs = run(&[&text, &text], Some(Arc::clone(&cache)));
        assert_eq!(outputs[0], outputs[1], "重放结果必须与首次屏蔽一致");
        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.invalid, 0);
    }

    /// 未挂缓存时行为不变（重放路径不参与）。
    #[test]
    fn without_cache_output_is_unchanged() {
        let secret = ["A1b2C3d4E5f6G7h8", "I9j0K1l2M3n4"].concat();
        let text = format!("API_KEY={secret}");
        let plain = run(&[&text, &text], None);
        let cached = run(&[&text, &text], Some(Arc::new(MaskPlanCache::default())));
        assert_eq!(plain, cached);
    }

    /// 文本变了就是另一个缓存键：不会把旧计划套到新文本上。
    #[test]
    fn changed_text_misses_the_cache() {
        let cache = Arc::new(MaskPlanCache::default());
        let secret = ["A1b2C3d4E5f6G7h8", "I9j0K1l2M3n4"].concat();
        let first = format!("API_KEY={secret}");
        let second = format!("API_KEY={secret}9");
        let outputs = run(&[&first, &second], Some(Arc::clone(&cache)));
        assert_ne!(outputs[0], outputs[1]);
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().hits, 0);
    }

    /// 计划里的序号与当前周期不符（规则或稳定索引漂移）：按未命中重算，不改语义。
    #[test]
    fn drifted_plan_falls_back_to_full_mask() {
        let cache = Arc::new(MaskPlanCache::default());
        let secret = ["A1b2C3d4E5f6G7h8", "I9j0K1l2M3n4"].concat();
        let text = format!("API_KEY={secret}");
        // 让计划指向一个永远不对的序号：重放必然失效。
        cache.put(
            &text,
            MaskPlan {
                stages: vec![vec![PlanSpan {
                    start: 8,
                    end: 8 + secret.len(),
                    seq: 9999,
                    counter: String::new(),
                }]],
            },
        );
        let expected = run(&[text.as_str()], None);
        let replayed = run(&[&text], Some(Arc::clone(&cache)));
        assert_eq!(replayed, expected, "失效后回落到完整屏蔽");
        let stats = cache.stats();
        assert_eq!(stats.invalid, 1);
        assert_eq!(stats.hits, 0, "命中的那次被改记为未命中");
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.lookups, 1);
    }

    /// 计划坐标落进多字节字符中间时必须按未命中收场，而不是直接切片。
    ///
    /// Rust 的 `String` 下标是字节，错位就会落在多字节字符中间；release 档是
    /// `panic = "abort"`，一次 panic 会把整个内核进程带走（现场表现为「内核进程已退出」）。
    /// 这类失配在 CJK 文本里第一次真实发生过，这里把它钉住。
    #[test]
    fn misaligned_plan_falls_back_instead_of_panicking() {
        let cache = Arc::new(MaskPlanCache::default());
        let text = "API_KEY=A1b2C3d4E5f6G7h8 广东省".to_string();
        let province = text.find('省').expect("用例包含多字节字符");
        cache.put(
            &text,
            MaskPlan {
                stages: vec![vec![PlanSpan {
                    start: province + 1,
                    end: province + 2,
                    seq: 1,
                    counter: String::new(),
                }]],
            },
        );
        let expected = run(&[text.as_str()], None);
        let replayed = run(&[&text], Some(Arc::clone(&cache)));
        assert_eq!(replayed, expected, "失配后回落到完整屏蔽");
        assert_eq!(cache.stats().invalid, 1);
        assert_eq!(cache.stats().hits, 0, "失配的那次记作未命中");
    }

    /// 值类型规则层与熵兜底同样按阶段记录：命中后各层计数口径不变。
    #[test]
    fn stage_counters_survive_replay() {
        let cache = Arc::new(MaskPlanCache::default());
        let text = format!("联系 {}", ["worker", "@", "corp.local"].concat());
        let outputs = run(&[&text, &text], Some(Arc::clone(&cache)));
        assert_eq!(outputs[0], outputs[1]);
        let stats = cache.stats();
        assert_eq!(stats.hits, 1, "邮箱命中落在规则阶段，计划可重放");
        assert_eq!(stats.invalid, 0);
    }

    /// 同层多区间（规则层多命中）必须能命中缓存：阶段内的区间逆序记录，重放需按同一方向应用。
    ///
    /// 修复前的重放会正序消费这些区间：前一个占位符与原文长度不同，后一个区间的坐标随之偏掉，
    /// 计划被判失效——这类文本永远命不中缓存，白白损失速度。
    #[test]
    fn multi_span_rules_stage_replays_without_misalignment() {
        let cache = Arc::new(MaskPlanCache::default());
        let first = ["alice", "@", "corp.local"].concat();
        let second = ["bob", "@", "corp.local"].concat();
        let text = format!("联系 {first} 与 {second}");
        let outputs = run(&[&text, &text], Some(Arc::clone(&cache)));
        assert_eq!(outputs[0], outputs[1], "重放结果必须与首次屏蔽一致");
        assert!(!outputs[0].contains(&first) && !outputs[0].contains(&second));
        let stats = cache.stats();
        assert_eq!(stats.hits, 1, "同层多区间的计划也要能重放");
        assert_eq!(stats.invalid, 0, "重放不应错位");
        assert_eq!(stats.misses, 1);
    }
}
