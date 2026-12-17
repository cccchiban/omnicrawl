//! 模型—实现对齐测试：把 Lean 模型 `rust/formal-review/HpackInt.lean` 生成的
//! 4,208 条 HPACK 前缀整数向量回放到 Rust 生产实现上。
//!
//! 向量文件由 `rust/formal-review/Differential.lean` 产出，重生成方式见
//! `rust/formal-review/verify.ps1`。本测试不依赖 Lean，普通 `cargo test` 即可运行。

use omnicrawl_tls::hpack::{decode_integer, encode_integer};

const VECTORS: &str = include_str!("../../../formal-review/hpack_vectors.txt");

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn rust_hpack_integer_matches_lean_model_vectors() {
    let mut count = 0usize;
    for line in VECTORS.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('|').collect();
        assert_eq!(fields.len(), 6, "向量格式应为 VEC|p|v|hex|decoded|consumed：{line}");
        assert_eq!(fields[0], "VEC");
        let prefix: u8 = fields[1].parse().expect("prefix");
        let value: u64 = fields[2].parse().expect("value");
        let expected_hex = fields[3];
        let expected_decoded: usize = fields[4].parse().expect("decoded");
        let expected_consumed: usize = fields[5].parse().expect("consumed");

        let mut out = Vec::new();
        encode_integer(value as usize, prefix, 0, &mut out);
        assert_eq!(hex(&out), expected_hex, "编码不一致：prefix={prefix} value={value}");

        let (decoded, consumed) =
            decode_integer(&out, prefix).expect("Rust 解码自己的编码应当成功");
        assert_eq!(decoded, expected_decoded, "解码值不一致：prefix={prefix} value={value}");
        assert_eq!(consumed, expected_consumed, "消耗字节数不一致：prefix={prefix} value={value}");
        count += 1;
    }
    assert_eq!(count, 4208, "Lean 模型向量数量不应变化");
}