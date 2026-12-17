/-!
HPACK 前缀整数编解码（RFC 7541 §5.1）的 Lean 4 模型。

模型逐行对应生产代码 `rust/crates/omnicrawl-tls/src/hpack.rs` 中的
`encode_integer` / `decode_integer` 的核心路径（flags 位与本模型无关，已省略）。

证明的是模型，不是 Rust 实现；两者的一致性靠同目录的差分测试对齐。
-/

namespace HpackInt

/-- 低 `p` 位的掩码：`(1 << p) - 1`。 -/
def prefixMask (p : Nat) : Nat := (2 ^ p) - 1

/-- 续字节链（与小端 base-128 的 LEB128 相同编码规则），对应 Rust 里
    `while remainder >= 0x80 { push (remainder & 0x7f) | 0x80; remainder >>= 7 }`。 -/
def encodeTail (n : Nat) : List Nat :=
  if n < 128 then [n]
  else (n % 128 + 128) :: encodeTail (n / 128)
termination_by n
decreasing_by
  simp_wf
  exact Nat.div_lt_self (by omega) (by decide)

/-- 前缀整数编码（忽略 flags 高位）。 -/
def encode (p v : Nat) : List Nat :=
  let mask := prefixMask p
  if v < mask then [v] else mask :: encodeTail (v - mask)

/-- 续字节解码：`mult` 是当前位的权重（128 的幂），`acc` 是已累计的值。 -/
def decodeAux (mult acc : Nat) : List Nat → Option (Nat × Nat)
  | [] => none
  | b :: bs =>
      let acc' := acc + (b % 128) * mult
      if b < 128 then some (acc', 1)
      else
        match decodeAux (mult * 128) acc' bs with
        | some (v, k) => some (v, k + 1)
        | none => none

/-- 前缀整数解码；返回 `(值, 消耗字节数)`。 -/
def decode (p : Nat) (data : List Nat) : Option (Nat × Nat) :=
  match data with
  | [] => none
  | first :: rest =>
      let mask := prefixMask p
      let low := first % (2 ^ p)
      if low < mask then some (low, 1)
      else
        match decodeAux 1 mask rest with
        | some (v, k) => some (v, k + 1)
        | none => none

/-- 续字节链的往返性质（带权重与基数的不变式版本）。 -/
theorem decodeAux_encodeTail (mult base n : Nat) :
    decodeAux mult base (encodeTail n) = some (base + mult * n, (encodeTail n).length) := by
  revert mult base
  induction n using Nat.strongRecOn with
  | ind n ih =>
    intro mult base
    by_cases hlt : n < 128
    · have he : encodeTail n = [n] := by
        rw [encodeTail]
        simp [hlt]
      have hmod := Nat.mod_eq_of_lt hlt
      rw [he]
      simp [decodeAux, hlt, hmod, Nat.mul_comm]
    · have hn : 128 ≤ n := Nat.le_of_not_lt hlt
      have he : encodeTail n = (n % 128 + 128) :: encodeTail (n / 128) := by
        rw [encodeTail]
        simp [hlt]
      have hmod : (n % 128 + 128) % 128 = n % 128 := by omega
      have hge : ¬ (n % 128 + 128) < 128 := by omega
      have hrec := ih (n / 128) (Nat.div_lt_self (by omega) (by decide))
        (mult * 128) (base + (n % 128) * mult)
      rw [he]
      simp only [decodeAux, hmod, hge, ite_false]
      rw [hrec]
      simp only [List.length_cons]
      have hval : base + (n % 128) * mult + (mult * 128) * (n / 128) = base + mult * n := by
        rw [Nat.mul_comm (n % 128) mult, Nat.mul_assoc, Nat.add_assoc, ← Nat.mul_add]
        have hsum : n % 128 + 128 * (n / 128) = n := by
          have hn' : 128 * (n / 128) + n % 128 = n := Nat.div_add_mod n 128
          omega
        rw [hsum]
      rw [hval]

/-- 主定理：对任意 1..8 位前缀与任意值，编码后再解码得到原值，且恰好消耗编码出的全部字节。 -/
theorem decode_encode (p v : Nat) :
    decode p (encode p v) = some (v, (encode p v).length) := by
  have hpow : 0 < 2 ^ p := Nat.pow_pos (by decide)
  have hmask_lt : prefixMask p < 2 ^ p := by
    simp [prefixMask]
    omega
  by_cases hlt : v < prefixMask p
  · have he : encode p v = [v] := by
      simp [encode, hlt]
    have hv : v < 2 ^ p := by omega
    have hmod : v % 2 ^ p = v := Nat.mod_eq_of_lt hv
    rw [he]
    simp [decode, hmod, hlt]
  · have hvge : prefixMask p ≤ v := by omega
    have he : encode p v = prefixMask p :: encodeTail (v - prefixMask p) := by
      simp [encode, hlt]
    have hprefix : (prefixMask p) % (2 ^ p) = prefixMask p := Nat.mod_eq_of_lt hmask_lt
    have hnot : ¬ prefixMask p % (2 ^ p) < prefixMask p := by
      rw [hprefix]
      omega
    have hvsub : prefixMask p + (v - prefixMask p) = v := by omega
    rw [he]
    simp only [decode, hprefix]
    rw [decodeAux_encodeTail 1 (prefixMask p) (v - prefixMask p)]
    simp [hvsub]

/-- 解码不接受空输入。 -/
theorem decode_empty (p : Nat) : decode p [] = none := rfl

/-- 续字节链输出的每个元素都是合法字节。 -/
theorem encodeTail_lt_256 (n : Nat) : ∀ b ∈ encodeTail n, b < 256 := by
  induction n using Nat.strongRecOn with
  | ind n ih =>
    by_cases hlt : n < 128
    · have he : encodeTail n = [n] := by
        rw [encodeTail]
        simp [hlt]
      intro b hb
      rw [he] at hb
      simp only [List.mem_cons, List.not_mem_nil, or_false] at hb
      omega
    · have he : encodeTail n = (n % 128 + 128) :: encodeTail (n / 128) := by
        rw [encodeTail]
        simp [hlt]
      intro b hb
      rw [he] at hb
      simp only [List.mem_cons] at hb
      rcases hb with rfl | hb
      · have hmod := Nat.mod_lt n (by decide : 0 < 128)
        omega
      · exact ih (n / 128) (Nat.div_lt_self (by omega) (by decide)) b hb

/-- 前缀位宽不超过 8 时，编码输出的每个元素都在 0..255（即真是字节）。 -/
theorem encode_lt_256 (p v : Nat) (hp8 : p ≤ 8) : ∀ b ∈ encode p v, b < 256 := by
  simp only [encode]
  split
  · rename_i hlt
    intro b hb
    simp only [List.mem_cons, List.not_mem_nil, or_false] at hb
    subst hb
    have hpow : 2 ^ p ≤ 2 ^ 8 := Nat.pow_le_pow_right (by decide) hp8
    have hpowpos : 0 < 2 ^ p := Nat.pow_pos (by decide)
    simp only [prefixMask] at hlt
    omega
  · rename_i hge
    intro b hb
    simp only [List.mem_cons] at hb
    rcases hb with rfl | hb
    · have hpow : 2 ^ p ≤ 2 ^ 8 := Nat.pow_le_pow_right (by decide) hp8
      have hpowpos : 0 < 2 ^ p := Nat.pow_pos (by decide)
      simp only [prefixMask]
      omega
    · exact encodeTail_lt_256 _ b hb

end HpackInt

#print axioms HpackInt.decodeAux_encodeTail
#print axioms HpackInt.decode_encode
#print axioms HpackInt.encode_lt_256
