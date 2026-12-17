/-!
HTTP/2 PADDED 帧填充边界（RFC 9113 §6.1）的 Lean 4 规格与实现对照。

对应生产代码 `rust/crates/omnicrawl-tls/src/http2.rs` 的 `strip_padding`。
RFC 9113 §6.1：填充长度大于或等于 **帧载荷长度**（含首个 Pad Length 字节）才是错误，
即 `pad < 1 + rest.length` 合法。修复前的实现判断是 `pad >= rest.length`，差一格；
该缺陷已修复，当前生产代码与 `stripFixed`（`pad > rest.length`）一致。
-/

namespace Http2Padding

inductive Res where
  | ok (data : List Nat)
  | truncated
  | badLength (restLen : Nat)
deriving DecidableEq, Repr

/-- 修复前的生产实现 `strip_padding` 的逐行模型（保留作反例对照）。 -/
def stripImpl (body : List Nat) : Res :=
  match body with
  | [] => .truncated
  | pad :: rest =>
      if pad ≥ rest.length then .badLength rest.length
      else .ok (rest.take (rest.length - pad))

/-- RFC 9113 §6.1 的规格：填充长度 ≥ 整个帧载荷长度（1 + rest.length）才算错误。 -/
def stripSpec (body : List Nat) : Res :=
  match body with
  | [] => .truncated
  | pad :: rest =>
      if pad ≥ rest.length + 1 then .badLength rest.length
      else .ok (rest.take (rest.length - pad))

/-- 修复后的实现（与当前生产代码一致）：把 `>=` 改为 `>`。 -/
def stripFixed (body : List Nat) : Res :=
  match body with
  | [] => .truncated
  | pad :: rest =>
      if pad > rest.length then .badLength rest.length
      else .ok (rest.take (rest.length - pad))

/-- 修正后的实现与 RFC 规格逐输入一致（对所有输入，无界全称）。 -/
theorem fixed_eq_spec (body : List Nat) : stripFixed body = stripSpec body := by
  cases body with
  | nil => rfl
  | cons pad rest =>
      by_cases h : pad > rest.length
      · have h2 : pad ≥ rest.length + 1 := by omega
        simp [stripFixed, stripSpec, h, h2]
      · have h2 : ¬ pad ≥ rest.length + 1 := by omega
        simp [stripFixed, stripSpec, h, h2]

/-- 具体的可执行反例：RFC 合法但生产实现判为错误 —— 载荷 `[0x00]`
    （pad=0，无数据无填充，全帧载荷长度 1，pad 0 < 1 合法）。 -/
theorem zero_pad_empty_payload_rejected :
    stripImpl [0] = .badLength 0 ∧ stripSpec [0] = .ok [] := by
  decide

/-- 反例族：`pad = rest.length`（整帧载荷全是填充、数据为空）对任意 k 都合法，却都被拒绝。 -/
theorem impl_rejects_legal_full_padding (k : Nat) :
    stripImpl (k :: List.replicate k 0) = .badLength k ∧
    stripSpec (k :: List.replicate k 0) = .ok [] := by
  constructor
  · simp [stripImpl, List.length_replicate]
  · simp [stripSpec, List.length_replicate]

/-- 仅差一格的边界：在 `pad = rest.length + 1`（真正超过载荷长度）时两者都要拒绝；
    两者唯一的分歧是 `pad = rest.length`。 -/
theorem disagreement_exactly_at_boundary (pad : Nat) (rest : List Nat) :
    stripImpl (pad :: rest) ≠ stripSpec (pad :: rest) ↔ pad = rest.length := by
  simp only [stripImpl, stripSpec]
  split <;> split <;> simp_all <;> omega

end Http2Padding

#print axioms Http2Padding.fixed_eq_spec
#print axioms Http2Padding.zero_pad_empty_payload_rejected
#print axioms Http2Padding.impl_rejects_legal_full_padding
#print axioms Http2Padding.disagreement_exactly_at_boundary