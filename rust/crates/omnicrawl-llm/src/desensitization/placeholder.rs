//! 占位符协议：`{{TYPE_TOKEN}}` 规范形、编解码、解析（兼容旧形 `｛Desensitized:标签｝`）与类型标签。
//!
//! - 规范形：双花括号包裹，内部是「类型标签_8 位随机感字符」，例如 `{{EMAIL_r3tvb2ce}}`；
//! - 类型标签：大写字母 / 数字 / 下划线，由命中的敏感键或值类型规则类别决定；
//! - token：序号 `u64` 经仿射置换后按 36 进制定长编码（8 位起、最多 13 位），
//!   `seq ↔ token` 是双射——同值同号的性质与还原逻辑天然保留；
//! - 解析端兼容旧形 `｛Desensitized:<单词组|数字>｝`（历史消息、旧会话转录仍可还原）。
//!
//! 全部解析与匹配都直接走 UTF-8 字节，不为普通文本分配 `Vec<char>` / 偏移表。

use std::sync::OnceLock;

use super::words;

pub const PLACEHOLDER_OPEN: &str = "{{";
pub const PLACEHOLDER_CLOSE: &str = "}}";
pub const PLACEHOLDER_MARKER: &str = "Desensitized";
pub const FULLWIDTH_OPEN_BRACE: char = '\u{ff5b}';
pub const FULLWIDTH_CLOSE_BRACE: char = '\u{ff5d}';
const FULLWIDTH_OPEN_BRACE_BYTES: &[u8] = "\u{ff5b}".as_bytes();

const TOKEN_MIN_LEN: usize = 8;
const TOKEN_MAX_LEN: usize = 13;
const TOKEN_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
/// 仿射置换参数：奇数且不被 3 整除，与 36^n 互素，保证在 [0, 36^n) 上是双射。
const AFFINE_A: u128 = 1_000_003;
const AFFINE_B: u128 = 0x5D_E7_CE_66_D;

/// `36^len` 与仿射乘数的模逆缓存：解析热路径每个占位符都要解码 token，
/// 逆元只依赖长度，预计算一次（长度 0..=13）即可，避免反复扩展欧几里得。
fn token_tables() -> &'static ([u128; TOKEN_MAX_LEN + 1], [u128; TOKEN_MAX_LEN + 1]) {
    static TABLES: OnceLock<([u128; TOKEN_MAX_LEN + 1], [u128; TOKEN_MAX_LEN + 1])> =
        OnceLock::new();
    TABLES.get_or_init(|| {
        let mut moduli = [0u128; TOKEN_MAX_LEN + 1];
        let mut inverses = [0u128; TOKEN_MAX_LEN + 1];
        let mut modulus = 1u128;
        for length in 1..=TOKEN_MAX_LEN {
            modulus *= 36;
            moduli[length] = modulus;
            inverses[length] = mod_inverse(AFFINE_A, modulus);
        }
        (moduli, inverses)
    })
}

/// 序号 → token（8 位小写字母数字起；超出单段容量自动加长）。
pub fn encode_token(seq: u64) -> String {
    let (moduli, _) = token_tables();
    let mut length = TOKEN_MIN_LEN;
    let mut modulus = moduli[length];
    while seq as u128 >= modulus {
        length += 1;
        modulus = moduli[length];
    }
    let scrambled = (mul_mod(seq as u128, AFFINE_A, modulus) + AFFINE_B) % modulus;
    // 栈上编码，避免为定长 token 分配临时 Vec。
    let mut buffer = [b'0'; TOKEN_MAX_LEN];
    let start = TOKEN_MAX_LEN - length;
    let mut value = scrambled;
    for slot in buffer[start..].iter_mut().rev() {
        *slot = TOKEN_ALPHABET[(value % 36) as usize];
        value /= 36;
    }
    // 字母表全 ASCII，必定合法。
    std::str::from_utf8(&buffer[start..])
        .map(str::to_string)
        .unwrap_or_default()
}

/// token → 序号；长度 / 字符不合法或不是本编码产出时返回 `None`。
pub fn decode_token(token: &str) -> Option<u64> {
    let length = token.len();
    if !(TOKEN_MIN_LEN..=TOKEN_MAX_LEN).contains(&length) {
        return None;
    }
    let (moduli, inverses) = token_tables();
    let mut value = 0u128;
    for &byte in token.as_bytes() {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'z' => byte - b'a' + 10,
            b'A'..=b'Z' => byte - b'A' + 10,
            _ => return None,
        };
        value = value * 36 + digit as u128;
    }
    let modulus = moduli[length];
    let offset = AFFINE_B % modulus;
    let raw = mul_mod((value + modulus - offset) % modulus, inverses[length], modulus) % modulus;
    u64::try_from(raw).ok()
}

/// `a * b mod m`：先做快速直接乘，可能溢出时退回倍增加法（u128 无法承载 36^13 的平方）。
fn mul_mod(mut a: u128, mut b: u128, modulus: u128) -> u128 {
    if modulus <= u128::MAX / modulus.max(1) && a < modulus && b < modulus {
        // 两者之积不会溢出 u128。
        return (a * b) % modulus;
    }
    a %= modulus;
    b %= modulus;
    let mut result = 0u128;
    while b > 0 {
        if b & 1 == 1 {
            result = (result + a) % modulus;
        }
        a = (a + a) % modulus;
        b >>= 1;
    }
    result
}

fn mod_inverse(value: u128, modulus: u128) -> u128 {
    // 扩展欧几里得（modulus ≤ 36^13，u128 足够）。
    let (mut old_r, mut r) = (value as i128, modulus as i128);
    let (mut old_s, mut s) = (1i128, 0i128);
    while r != 0 {
        let quotient = old_r / r;
        let next_r = old_r - quotient * r;
        old_r = r;
        r = next_r;
        let next_s = old_s - quotient * s;
        old_s = s;
        s = next_s;
    }
    let inverse = old_s % modulus as i128;
    if inverse < 0 {
        (inverse + modulus as i128) as u128
    } else {
        inverse as u128
    }
}

/// 类型标签归一：只留大写字母 / 数字 / 下划线，空串回落 `SECRET`。
pub fn sanitize_type_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len().max(6));
    let mut previous_underscore = false;
    for character in label.chars() {
        let mapped = if character.is_ascii_alphanumeric() {
            character.to_ascii_uppercase()
        } else {
            '_'
        };
        if mapped == '_' {
            if !out.is_empty() && !previous_underscore {
                out.push('_');
                previous_underscore = true;
            }
        } else {
            out.push(mapped);
            previous_underscore = false;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        return "SECRET".to_string();
    }
    if !out.as_bytes()[0].is_ascii_alphabetic() {
        out.insert_str(0, "VALUE_");
    }
    if out.len() > 40 {
        out.truncate(40);
        while out.ends_with('_') {
            out.pop();
        }
    }
    out
}

/// 键名（已归一）→ 类型标签。
///
/// 只看已归一的键名，不分配额外集合；未命中任何敏感词表时回落到大写键名。
pub fn label_for_key(normalized_key: &str) -> String {
    if normalized_key.is_empty() {
        return "SECRET".to_string();
    }
    let parts: Vec<&str> = normalized_key.split('_').collect();
    let has = |word: &str| {
        parts
            .iter()
            .any(|part| *part == word || part.strip_suffix('s') == Some(word))
    };
    if (has("private") && has("key")) || normalized_key.contains("privatekey") || normalized_key.contains("私钥") {
        return "PRIVATE_KEY".to_string();
    }
    if (has("api") && has("key")) || normalized_key.contains("apikey") {
        return "API_KEY".to_string();
    }
    if has("access") && has("key") {
        return "ACCESS_KEY".to_string();
    }
    if has("secret") && has("key") {
        return "SECRET_KEY".to_string();
    }
    if has("password") || has("passwd") || has("pwd") || normalized_key.contains("密码") || normalized_key.contains("口令") {
        return "PASSWORD".to_string();
    }
    if has("authorization") {
        return "AUTHORIZATION".to_string();
    }
    if has("cookie") {
        return "COOKIE".to_string();
    }
    if has("token") || normalized_key.contains("令牌") {
        return "TOKEN".to_string();
    }
    if has("secret") || normalized_key.contains("密钥") {
        return "SECRET".to_string();
    }
    if has("credential") {
        return "CREDENTIAL".to_string();
    }
    if has("session") {
        return "SESSION".to_string();
    }
    if has("csrf") {
        return "CSRF".to_string();
    }
    if normalized_key.contains("身份证") {
        return "ID_CARD".to_string();
    }
    if normalized_key.contains("手机号") {
        return "PHONE".to_string();
    }
    if normalized_key.contains("银行卡") {
        return "BANK_CARD".to_string();
    }
    sanitize_type_label(normalized_key)
}

/// 值类型规则类别 → 类型标签。
pub fn label_for_category(category: &str) -> &'static str {
    match category {
        "pem_private_key" => "PRIVATE_KEY",
        "db_connection_string" => "CONNECTION_STRING",
        "email" => "EMAIL",
        "bank_card" => "BANK_CARD",
        "internal_ip" | "external_ip" => "IP",
        "url" => "URL",
        "mac_address" => "MAC_ADDRESS",
        "license_plate" => "LICENSE_PLATE",
        "gitleaks" => "GITLEAKS",
        _ => "SECRET",
    }
}

/// gitleaks 规则 id（`gitleaks:github-pat` / `...#2`）→ 类型标签。
pub fn label_for_gitleaks_rule(rule_id: &str) -> String {
    let body = rule_id.strip_prefix("gitleaks:").unwrap_or(rule_id);
    let body = match body.rfind('#') {
        Some(index) if body[index + 1..].bytes().all(|byte| byte.is_ascii_digit()) => &body[..index],
        _ => body,
    };
    sanitize_type_label(body)
}

pub const LABEL_ENTROPY: &str = "SECRET";

/// 生成规范占位符：`{{TYPE_token}}`。
pub fn format_placeholder(kind: &str, seq: u64) -> String {
    let sanitized = if is_valid_type_label(kind) {
        None
    } else {
        Some(sanitize_type_label(kind))
    };
    let label = sanitized.as_deref().unwrap_or(kind);
    let mut out = String::with_capacity(PLACEHOLDER_OPEN.len() + label.len() + 1 + TOKEN_MIN_LEN + PLACEHOLDER_CLOSE.len());
    out.push_str(PLACEHOLDER_OPEN);
    out.push_str(label);
    out.push('_');
    out.push_str(&encode_token(seq));
    out.push_str(PLACEHOLDER_CLOSE);
    out
}

/// 类型标签合法性：首字符字母、其余字母 / 数字 / 下划线、长度 1..=40。
pub fn is_valid_type_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 40 {
        return false;
    }
    let bytes = label.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// 文本里是否出现开括号（半角或全角）——占位符存在的必要条件。
pub fn has_open_brace(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr_byte(bytes, b'{').is_some() || text.contains(FULLWIDTH_OPEN_BRACE)
}

#[inline]
fn memchr_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    haystack.iter().position(|byte| *byte == needle)
}

/// 在 `index`（必须是字符边界）处匹配一个新形占位符 `{{TYPE_token}}`。
pub(crate) fn match_new_placeholder_at(text: &str, index: usize) -> Option<(usize, u64)> {
    let bytes = text.as_bytes();
    if bytes.get(index) != Some(&b'{') || bytes.get(index + 1) != Some(&b'{') {
        return None;
    }
    let inner_start = index + 2;
    let mut cursor = inner_start;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte == b'}' {
            if bytes.get(cursor + 1) != Some(&b'}') {
                return None;
            }
            let inner = &text[inner_start..cursor];
            let seq = parse_new_inner(inner)?;
            return Some((cursor + 2, seq));
        }
        if !(byte.is_ascii_alphanumeric() || byte == b'_') {
            return None;
        }
        cursor += 1;
    }
    None
}

fn parse_new_inner(inner: &str) -> Option<u64> {
    let split = inner.rfind('_')?;
    let kind = &inner[..split];
    let token = &inner[split + 1..];
    if !is_valid_type_label(kind) {
        return None;
    }
    decode_token(token)
}

/// 兼容旧形占位符：`｛Desensitized:<标签>｝`（全半角 / 大小写 / 冒号变体均接受）。
pub(crate) fn match_legacy_placeholder_at(text: &str, index: usize) -> Option<(usize, u64)> {
    let rest = text.get(index..)?;
    let first = rest.chars().next()?;
    if first != '{' && first != FULLWIDTH_OPEN_BRACE {
        return None;
    }
    let bytes = text.as_bytes();
    let mut cursor = index + first.len_utf8();
    cursor = skip_ws_bytes(text, bytes, cursor);
    // 廉价预判：标记首字符必须是 D/d（含全角 Ｄ）。
    let marker_char = text.get(cursor..)?.chars().next()?;
    if !normalize_ascii_width(marker_char).eq_ignore_ascii_case(&'d') {
        return None;
    }
    let marker_end = match_marker_at(text, cursor)?;
    cursor = skip_ws_bytes(text, bytes, marker_end);
    let colon = text.get(cursor..)?.chars().next()?;
    if normalize_ascii_width(colon) != ':' {
        return None;
    }
    cursor += colon.len_utf8();
    cursor = skip_ws_bytes(text, bytes, cursor);
    let label_start = cursor;
    while let Some(character) = text.get(cursor..).and_then(|tail| tail.chars().next()) {
        let normalized = normalize_ascii_width(character);
        if normalized.is_ascii_alphanumeric() || normalized == '_' {
            cursor += character.len_utf8();
        } else {
            break;
        }
    }
    if cursor == label_start {
        return None;
    }
    let label: String = text[label_start..cursor]
        .chars()
        .map(normalize_ascii_width)
        .collect();
    let seq = if label.bytes().all(|byte| byte.is_ascii_digit()) {
        label.parse::<u64>().ok()?
    } else {
        words::decode(&label)?
    };
    cursor = skip_ws_bytes(text, bytes, cursor);
    let close = text.get(cursor..)?.chars().next()?;
    if close != '}' && close != FULLWIDTH_CLOSE_BRACE {
        return None;
    }
    Some((cursor + close.len_utf8(), seq))
}

fn match_marker_at(text: &str, index: usize) -> Option<usize> {
    let mut cursor = index;
    for expected in PLACEHOLDER_MARKER.chars() {
        let character = text.get(cursor..)?.chars().next()?;
        if !normalize_ascii_width(character).eq_ignore_ascii_case(&expected) {
            return None;
        }
        cursor += character.len_utf8();
    }
    Some(cursor)
}

fn skip_ws_bytes(text: &str, bytes: &[u8], mut cursor: usize) -> usize {
    while cursor < bytes.len() {
        let Some(character) = text.get(cursor..).and_then(|tail| tail.chars().next()) else {
            break;
        };
        if !character.is_whitespace() {
            break;
        }
        cursor += character.len_utf8();
    }
    cursor
}

pub(crate) fn normalize_ascii_width(character: char) -> char {
    match character {
        '\u{3000}' => ' ',
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(character as u32 - 0xfee0).unwrap_or(character),
        other => other,
    }
}

/// 在字节位置 `index` 匹配占位符（新形优先，其次旧形）；返回 `(结束字节, 序号)`。
pub(crate) fn match_placeholder_at(text: &str, index: usize) -> Option<(usize, u64)> {
    let byte = *text.as_bytes().get(index)?;
    if byte == b'{' {
        if text.as_bytes().get(index + 1) == Some(&b'{') {
            if let Some(found) = match_new_placeholder_at(text, index) {
                return Some(found);
            }
        }
        return match_legacy_placeholder_at(text, index);
    }
    if byte == FULLWIDTH_OPEN_BRACE_BYTES[0]
        && text.as_bytes()[index..].starts_with(FULLWIDTH_OPEN_BRACE_BYTES)
    {
        return match_legacy_placeholder_at(text, index);
    }
    None
}

/// 找出文本中全部完整占位符，返回 `(起始字节, 结束字节, 序号)`。
pub fn find_placeholders(text: &str) -> Vec<(usize, usize, u64)> {
    let mut found = Vec::new();
    if !has_open_brace(text) {
        return found;
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'{' {
            if let Some((end, seq)) = match_placeholder_at(text, index) {
                found.push((index, end, seq));
                index = end;
                continue;
            }
            index += 1;
            continue;
        }
        if byte == FULLWIDTH_OPEN_BRACE_BYTES[0]
            && bytes[index..].starts_with(FULLWIDTH_OPEN_BRACE_BYTES)
        {
            if let Some((end, seq)) = match_placeholder_at(text, index) {
                found.push((index, end, seq));
                index = end;
                continue;
            }
            index += FULLWIDTH_OPEN_BRACE_BYTES.len();
            continue;
        }
        index += 1;
    }
    found
}

/// 从 `from` 起找下一个占位符（供流式状态机按需定位，不分配结果列表）。
pub(crate) fn find_next_placeholder(text: &str, from: usize) -> Option<(usize, usize, u64)> {
    if !has_open_brace(&text[from..]) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'{' {
            if let Some((end, seq)) = match_placeholder_at(text, index) {
                return Some((index, end, seq));
            }
            index += 1;
            continue;
        }
        if byte == FULLWIDTH_OPEN_BRACE_BYTES[0]
            && bytes[index..].starts_with(FULLWIDTH_OPEN_BRACE_BYTES)
        {
            if let Some((end, seq)) = match_placeholder_at(text, index) {
                return Some((index, end, seq));
            }
            index += FULLWIDTH_OPEN_BRACE_BYTES.len();
            continue;
        }
        index += 1;
    }
    None
}

/// 疑似占位符前缀（半截 / 畸形）：新形 `{{TYPE...` 或旧形 `{...Desensitized`。
pub fn has_placeholder_prefix(text: &str) -> bool {
    if !has_open_brace(text) {
        return false;
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' || bytes[index..].starts_with(FULLWIDTH_OPEN_BRACE_BYTES) {
            if is_placeholder_prefix_at(text, index) {
                return true;
            }
        }
        index += 1;
    }
    false
}

/// 从 `index` 开始是否为疑似占位符前缀。
fn is_placeholder_prefix_at(text: &str, index: usize) -> bool {
    let bytes = text.as_bytes();
    if bytes.get(index) == Some(&b'{') && bytes.get(index + 1) == Some(&b'{') {
        let mut cursor = index + 2;
        let mut saw_underscore = false;
        let mut saw_upper = false;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if byte == b'}' {
                // `{{TYPE_xxx}` 只差一个闭括号：也算疑似（等待续片）。
                return bytes.get(cursor + 1) == Some(&b'}');
            }
            let valid = byte.is_ascii_alphanumeric() || byte == b'_';
            if !valid {
                return false;
            }
            if byte == b'_' {
                saw_underscore = true;
            }
            if byte.is_ascii_uppercase() {
                saw_upper = true;
            }
            cursor += 1;
        }
        // 到文本末尾：必须已经有 `_`（或至少像类型标签的片段）才算疑似前缀。
        return saw_underscore || saw_upper;
    }
    // 旧形：`{` / `｛` + 可选空白 + `Desensitized` 的完整或前缀。
    let rest = &text[index..];
    let first = match rest.chars().next() {
        Some(character) if character == '{' || character == FULLWIDTH_OPEN_BRACE => character,
        _ => return false,
    };
    let mut cursor = index + first.len_utf8();
    cursor = skip_ws_bytes(text, bytes, cursor);
    let mut matched = 0;
    let mut iter_cursor = cursor;
    let marker = PLACEHOLDER_MARKER.as_bytes();
    while matched < marker.len() && iter_cursor < bytes.len() {
        let Some(character) = text.get(iter_cursor..).and_then(|tail| tail.chars().next()) else {
            break;
        };
        let normalized = normalize_ascii_width(character);
        if !normalized.is_ascii() || !normalized.eq_ignore_ascii_case(&(marker[matched] as char)) {
            break;
        }
        iter_cursor += character.len_utf8();
        matched += 1;
    }
    if matched == marker.len() {
        return true;
    }
    matched > 0 && iter_cursor >= bytes.len()
}

/// 疑似占位符前缀出现次数（`{{TYPE...` 或 `[｛{]\s*desensitized`，最左优先、互不重叠）。
pub(crate) fn count_placeholder_prefixes(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'{' && bytes.get(index + 1) == Some(&b'{') {
            // 完整新形占位符已被上层摘除，这里只计残缺前缀。
            let mut cursor = index + 2;
            let mut underscore = false;
            let mut upper = false;
            let mut valid = true;
            while cursor < bytes.len() {
                let current = bytes[cursor];
                if current == b'}' {
                    if bytes.get(cursor + 1) != Some(&b'}') {
                        valid = false;
                    }
                    break;
                }
                if !(current.is_ascii_alphanumeric() || current == b'_') {
                    valid = false;
                    break;
                }
                underscore |= current == b'_';
                upper |= current.is_ascii_uppercase();
                cursor += 1;
            }
            if valid && (underscore || upper) {
                count += 1;
                index = cursor.max(index + 2);
                continue;
            }
            index += 1;
            continue;
        }
        if byte == b'{' || bytes[index..].starts_with(FULLWIDTH_OPEN_BRACE_BYTES) {
            if is_placeholder_prefix_at(text, index) {
                // 旧形：跳过标记部分，避免同一处重复计数。
                count += 1;
                let mut cursor = index + 1;
                cursor = skip_ws_bytes(text, bytes, cursor);
                let mut matched = 0;
                while matched < PLACEHOLDER_MARKER.len() && cursor < bytes.len() {
                    let Some(character) = text.get(cursor..).and_then(|tail| tail.chars().next())
                    else {
                        break;
                    };
                    let normalized = normalize_ascii_width(character);
                    if !normalized.is_ascii() {
                        break;
                    }
                    if matched == 0 && !normalized.eq_ignore_ascii_case(&'d') {
                        break;
                    }
                    cursor += character.len_utf8();
                    matched += 1;
                }
                index = cursor.max(index + 1);
                continue;
            }
        }
        index += 1;
    }
    count
}

/// 尾部「可能成为占位符前缀」的开位（用于流式挂起）。
pub(crate) fn partial_prefix_start(buffer: &str) -> Option<usize> {
    let mut candidate = None;
    for (offset, character) in buffer.char_indices().rev() {
        if character == '{' || character == FULLWIDTH_OPEN_BRACE {
            candidate = Some(offset);
            break;
        }
    }
    let index = candidate?;
    // 新形以 `{{` 开头：若扫描到的是第二个 `{`，要连同前一个 `{` 一起挂起。
    let mut start = index;
    let mut probe = index;
    while probe > 0 && buffer.as_bytes()[probe - 1] == b'{' {
        probe -= 1;
        if is_partial_prefix(&buffer[probe..]) {
            start = probe;
        }
    }
    if is_partial_prefix(&buffer[start..]) {
        Some(start)
    } else {
        None
    }
}

/// 尾串是否可能是完整占位符的前缀（等待后续分片补全）。
pub(crate) fn is_partial_prefix(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    if bytes.first() == Some(&b'{') {
        if bytes.len() == 1 {
            // 单个 `{` 可能续接成 `{{`（也可能是旧形起始）。
            return true;
        }
        if bytes[1] == b'{' {
            let mut cursor = 2;
            while cursor < bytes.len() {
                let byte = bytes[cursor];
                if byte == b'}' {
                    // 只差一个闭括号，等下一片补全。
                    return cursor + 1 == bytes.len();
                }
                if !(byte.is_ascii_alphanumeric() || byte == b'_') {
                    return false;
                }
                cursor += 1;
            }
            return true;
        }
        return is_legacy_partial_prefix(tail);
    }
    if bytes.first()
        .is_some_and(|byte| bytes[..].starts_with(FULLWIDTH_OPEN_BRACE_BYTES) && *byte == FULLWIDTH_OPEN_BRACE_BYTES[0])
    {
        return is_legacy_partial_prefix(tail);
    }
    false
}

fn is_legacy_partial_prefix(tail: &str) -> bool {
    // 旧形只接受 `{`/`｛` 开头、后接可选空白与 `Desensitized` 标记（完整或前缀）。
    let first = match tail.chars().next() {
        Some(character) if character == '{' || character == FULLWIDTH_OPEN_BRACE => character,
        _ => return false,
    };
    let bytes = tail.as_bytes();
    let mut cursor = first.len_utf8();
    cursor = skip_ws_bytes(tail, bytes, cursor);
    let marker = PLACEHOLDER_MARKER.as_bytes();
    let mut matched = 0;
    while matched < marker.len() && cursor < bytes.len() {
        let Some(character) = tail.get(cursor..).and_then(|part| part.chars().next()) else {
            break;
        };
        let normalized = normalize_ascii_width(character);
        if !normalized.is_ascii() || !normalized.eq_ignore_ascii_case(&(marker[matched] as char)) {
            break;
        }
        cursor += character.len_utf8();
        matched += 1;
    }
    if matched < marker.len() {
        return cursor >= bytes.len();
    }
    // 标记已完整：后面只允许空白 / 冒号 / 标签字符 / 缺一个闭括号。
    cursor = skip_ws_bytes(tail, bytes, cursor);
    if cursor >= bytes.len() {
        return true;
    }
    let Some(character) = tail.get(cursor..).and_then(|part| part.chars().next()) else {
        return true;
    };
    if normalize_ascii_width(character) != ':' {
        return false;
    }
    cursor += character.len_utf8();
    cursor = skip_ws_bytes(tail, bytes, cursor);
    while let Some(character) = tail.get(cursor..).and_then(|part| part.chars().next()) {
        let normalized = normalize_ascii_width(character);
        if normalized.is_ascii_alphanumeric() || normalized == '_' {
            cursor += character.len_utf8();
        } else {
            break;
        }
    }
    cursor = skip_ws_bytes(tail, bytes, cursor);
    cursor >= bytes.len()
}

/// 整串是否恰好是一个完整占位符。
pub(crate) fn is_whole_placeholder(text: &str) -> bool {
    match match_placeholder_at(text, 0) {
        Some((end, _)) => end == text.len(),
        None => false,
    }
}

/// 截掉尾随空白后的整串是否恰好是一个占位符。
pub(crate) fn is_whole_placeholder_trimmed(text: &str) -> bool {
    is_whole_placeholder(text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_round_trip_is_bijective() {
        let cases: Vec<u64> = (1..500)
            .chain([10_000, 331_776, 2_821_109_907_455, u64::MAX - 1, u64::MAX])
            .collect();
        for seq in cases {
            let token = encode_token(seq);
            assert_eq!(decode_token(&token), Some(seq), "往返失败：{seq} -> {token}");
        }
    }

    #[test]
    fn token_is_pseudo_random_and_lowercase() {
        let token = encode_token(1);
        assert_eq!(token.len(), 8);
        assert!(token
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()));
        assert_ne!(token, encode_token(2));
        assert_ne!(decode_token("zzzzzzzz"), Some(1));
    }

    #[test]
    fn placeholder_format_matches_spec_shape() {
        let text = format_placeholder("EMAIL", 1);
        assert!(text.starts_with("{{EMAIL_") && text.ends_with("}}"), "{text}");
        let inner = &text[2..text.len() - 2];
        let (kind, token) = inner.split_once('_').expect("TYPE_token");
        assert_eq!(kind, "EMAIL");
        assert_eq!(token.len(), 8);
        assert_eq!(decode_token(token), Some(1));
    }

    #[test]
    fn new_placeholder_parses_and_whole_check_works() {
        let placeholder = format_placeholder("PASSWORD", 42);
        let found = find_placeholders(&format!("x {placeholder} y"));
        assert_eq!(found.len(), 1);
        let (start, end, seq) = found[0];
        assert_eq!(seq, 42);
        assert_eq!(&format!("x {placeholder} y")[start..end], placeholder);
        assert!(is_whole_placeholder_trimmed(&placeholder));
        assert!(!is_whole_placeholder_trimmed("x"));
    }

    #[test]
    fn legacy_placeholder_still_parses() {
        let legacy = format!(
            "{}{}:{}",
            '\u{ff5b}',
            PLACEHOLDER_MARKER,
            words::encode(7)
        );
        let text = format!("{}{}", legacy, '\u{ff5d}');
        let found = find_placeholders(&text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].2, 7);
    }

    #[test]
    fn labels_for_keys_and_rules() {
        assert_eq!(label_for_key("db_password"), "PASSWORD");
        assert_eq!(label_for_key("api_key"), "API_KEY");
        assert_eq!(label_for_key("secret_key"), "SECRET_KEY");
        assert_eq!(label_for_key("access_token"), "TOKEN");
        assert_eq!(label_for_key("银行卡"), "BANK_CARD");
        assert_eq!(label_for_category("email"), "EMAIL");
        assert_eq!(label_for_gitleaks_rule("gitleaks:github-pat"), "GITHUB_PAT");
    }

    #[test]
    fn partial_prefix_detects_split_new_placeholder() {
        let placeholder = format_placeholder("EMAIL", 9);
        for cut in 1..placeholder.len() {
            let head = &placeholder[..cut];
            if head.is_char_boundary(cut) {
                assert!(is_partial_prefix(head), "前缀应挂起：{head:?}");
            }
        }
        assert!(!is_partial_prefix("{{ hello world"));
        assert!(has_placeholder_prefix(&format!("{}{}", &placeholder[..5], "x")));
        // 挂起位置从双花括号的第一个 `{` 起，避免把 `{{` 拆成「已输出 `{` + 挂起 `{`」。
        let prefix = format!("前缀 {placeholder}");
        for cut in 1..=3 {
            let tail = &prefix[..prefix.len() - placeholder.len() + cut];
            let start = partial_prefix_start(tail).expect("疑似前缀应挂起");
            assert_eq!(&tail[start..], &placeholder[..cut], "cut={cut}");
        }
    }
}