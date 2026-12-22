//! 新占位符协议 `{{TYPE_token}}` 的端到端行为：类型标签、还原与流式跨分片。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use omnicrawl_llm::desensitization::{
    builtin_rules, find_placeholders, format_placeholder, mask_text, DesensitizationStats,
    MaskContext, SensitiveMatcher, SequenceRegistry, StreamRestorer,
};

fn counter(start: u64) -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(start))
}

fn source(shared: Arc<AtomicU64>) -> impl Fn() -> u64 + Send + Sync + 'static {
    move || shared.fetch_add(1, Ordering::SeqCst) + 1
}

fn label_of(placeholder: &str) -> &str {
    let inner = placeholder
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
        .expect("双花括号包裹");
    let (label, token) = inner.rsplit_once('_').expect("TYPE_token");
    assert!(
        token.len() >= 8
            && token
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
        "随机段只含小写字母数字：{placeholder}"
    );
    label
}

#[test]
fn masked_types_use_type_and_random_token() {
    let matcher = SensitiveMatcher::new(&[], &[]);
    let rules = builtin_rules();
    let mut registry = SequenceRegistry::with_sequence_source(source(counter(0)));
    let (mut cycle, _) = registry.begin_cycle("新占位符");
    let mut stats = DesensitizationStats::default();
    let mut ctx = MaskContext {
        matcher: &matcher,
        cycle: &mut cycle,
        stats: &mut stats,
        entropy_enabled: true,
        entropy_min_length: 20,
        entropy_min_bits: 3.5,
        entropy_pure_letters: false,
        entropy_pure_digits: false,
        pattern_rules: rules,
        gitleaks_rules: &[],
        plan_cache: None,
        plan_builder: None,
    };
    let original = "email=alice@qq.com\npassword=SuperSecret123!\napi_key=sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";
    let masked = mask_text(original, &mut ctx);
    let found = find_placeholders(&masked);
    assert_eq!(found.len(), 3, "应屏蔽出三个占位符：{masked}");
    let labels: Vec<&str> = found
        .iter()
        .map(|(start, end, _)| label_of(&masked[*start..*end]))
        .collect();
    assert_eq!(labels, vec!["EMAIL", "PASSWORD", "API_KEY"]);
    assert!(
        masked.contains("{{EMAIL_")
            && masked.contains("{{PASSWORD_")
            && masked.contains("{{API_KEY_"),
        "{masked}"
    );
    assert!(!masked.contains("Desensitized"), "{masked}");
    drop(ctx);

    let mut restorer = StreamRestorer::new(&cycle, &mut stats, false);
    assert_eq!(restorer.restore_string(&masked).expect("还原"), original);
}

#[test]
fn stream_restores_new_placeholder_split_at_any_boundary() {
    let mut registry = SequenceRegistry::with_sequence_source(source(counter(0)));
    let (mut cycle, _) = registry.begin_cycle("跨分片");
    let secret = "alice@example.com";
    let (seq, _) = cycle.seq_for_value(secret);
    let placeholder = format_placeholder("EMAIL", seq);
    let payload = format!("联系 {placeholder} 结束");

    for cut in 1..payload.len() {
        if !payload.is_char_boundary(cut) {
            continue;
        }
        let mut stats = DesensitizationStats::default();
        let mut restorer = StreamRestorer::new(&cycle, &mut stats, false);
        let mut out = String::new();
        out.push_str(&restorer.feed_text(&payload[..cut]).expect("前片"));
        out.push_str(&restorer.feed_text(&payload[cut..]).expect("后片"));
        let (tail, _) = restorer.flush().expect("flush");
        out.push_str(&tail);
        assert_eq!(out, format!("联系 {secret} 结束"), "切点 {cut}");
        assert_eq!(stats.restore_hits, 1, "切点 {cut} 应命中一次");
        assert_eq!(stats.restore_malformed, 0, "切点 {cut} 不应判畸形");
    }
}