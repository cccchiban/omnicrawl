import HpackInt

def values (p : Nat) : List Nat :=
  let base : List Nat :=
    [0, 1, 2, 5, 30, 31, 32, 126, 127, 128, 129, 255, 256, 1337, 16383, 16384,
     65535, 65536, 1_000_000, 2^31 - 1, 2^31, 2^32 - 1, 2^53 + 1, 2^63,
     2^64 - 2, 2^64 - 1]
  let extra := (List.range 500).map fun i => (i * 1_000_003 + p * 97) % (2^40)
  (base ++ extra).mergeSort (· ≤ ·) -- 下面再做一次去重（等价于 Rust 的 sort + dedup）

def dedup : List Nat → List Nat
  | [] => []
  | [x] => [x]
  | x :: y :: rest =>
      if x == y then dedup (x :: rest) else x :: dedup (y :: rest)

def hexByte (b : Nat) : String :=
  let s := String.ofList (Nat.toDigits 16 b)
  if s.length == 1 then "0" ++ s else s

def hex (bytes : List Nat) : String :=
  String.join (bytes.map hexByte)

def main : IO Unit := do
  for p in [1:8+1] do
    for v in dedup (values p) do
      let bytes := HpackInt.encode p v
      match HpackInt.decode p bytes with
      | some (decoded, consumed) =>
          IO.println s!"VEC|{p}|{v}|{hex bytes}|{decoded}|{consumed}"
      | none =>
          IO.println s!"VEC|{p}|{v}|{hex bytes}|NONE|0"