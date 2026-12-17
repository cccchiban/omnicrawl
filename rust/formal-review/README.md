# Lean 形式化审查试验（omnicrawl-tls 核心切片）

工具链：elan 4.5.0 + Lean `leanprover/lean4:v4.36.0`（见 `lean-toolchain`）。
本目录是 lean_code_review skill 的试验产物：证明的是 **Lean 模型**，不是 Rust 实现本体；
模型与 Rust 的一致性靠差分测试对齐（Cedar 路线）。

| 文件 | 内容 |
| --- | --- |
| `HpackInt.lean` | HPACK 前缀整数（RFC 7541 §5.1）编码/解码模型，对应 `omnicrawl-tls/src/hpack.rs` 的 `encode_integer` / `decode_integer` |
| `Http2Padding.lean` | HTTP/2 PADDED 帧填充边界（RFC 9113 §6.1）规格对照，对应 `omnicrawl-tls/src/http2.rs` 的 `strip_padding` |
| `Differential.lean` | 用 Lean 模型生成差分测试向量，格式为 `VEC|p|v|hex|decoded|consumed` |
| `hpack_vectors.txt` | 入库的 4,208 条差分向量（由 `verify.ps1 -UpdateVectors` 生成） |
| `verify.ps1` | 一键重跑证明、公理检查、向量对比（临时目录隔离中间产物） |

## 运行

```powershell
# 新终端已带 ~/.elan/bin；旧终端先加：
$env:Path = "$env:USERPROFILE\.elan\bin;$env:Path"

# 全流程：证明 + 公理检查 + 生成向量到临时目录并对比入库向量
pwsh rust/formal-review/verify.ps1

# 确认模型变更后刷新入库向量（仅在 Lean 各步成功且输出有效时才覆盖）
pwsh rust/formal-review/verify.ps1 -UpdateVectors

# Rust 侧对齐测试：回放 hpack_vectors.txt，按 VEC|p|v|hex|decoded|consumed 逐字段比对
cd rust
cargo test -p omnicrawl-tls --test hpack_model_differential
```

`verify.ps1` 会把 `HpackInt.olean` 与新鲜向量都放在独立临时目录并在结束时清理，不覆盖仓库里已有的 `.olean`；Lean 任何一步退出码非零、缺少公理检查输出或向量格式异常时直接失败，不会改动 `hpack_vectors.txt`。

## 结果

- `HpackInt.lean`：`decode_encode`（对任意 p、v，解码编码结果得到原值且恰好消耗全部编码字节）、
  `decodeAux_encodeTail`、`encode_lt_256`（p ≤ 8 时输出均为合法字节）全部通过；
  `#print axioms` 仅依赖标准公理 `propext`、`Quot.sound`，无 `sorryAx`。
- 差分测试：1..8 位前缀 × 526 个值 = 4208 条向量，Lean 模型与 Rust 实现逐字节、消耗长度完全一致（diff 0 行）。
- 变异检查：把 `decodeAux` 的 `b < 128` 改成 `b ≤ 128` 后 `lean HpackInt.lean` 报 `unsolved goals`，证明按预期失败。
- `Http2Padding.lean`：证明修复前的生产 `strip_padding` 判断比 RFC 规格严一格 —— `pad = rest.length` 的
  一类合法全填充空数据帧被拒绝（`[0x00]` 即可复现）；`stripFixed`（`>` 代替 `>=`）与规格对任意输入等价。
  该缺陷已修复，当前生产代码与 `stripFixed` 一致（`stripImpl` 保留为修复前模型）。
- `scripts/audit_lean.py rust/formal-review --require-axiom-audit`：0 fail, 0 warn。

## 边界

- 未安装 Charon/Aeneas/hax，未做 Rust 到 Lean 的抽取；模型是手工对应，差分测试只覆盖抽样输入。
- 这些定理不构成对生产 Rust 二进制的全称保证；要接入实现需补抽取管线或持续差分测试。