# 重跑 Lean 模型证明 + 公理审计 + HPACK 差分向量一致性检查。
# 用法：pwsh rust/formal-review/verify.ps1 [-UpdateVectors]
param([switch]$UpdateVectors)

$ErrorActionPreference = "Stop"
$leanBin = Join-Path $env:USERPROFILE ".elan\bin"
if (Test-Path $leanBin) { $env:Path = "$leanBin;$env:Path" }

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("omnicrawl-formal-review-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
$previousLeanPath = $env:LEAN_PATH

function Invoke-LeanStep {
    param([string]$Label, [string[]]$Arguments)
    $logPath = Join-Path $tmpDir "$Label.log"
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & lean @Arguments 2>&1 | Out-File -FilePath $logPath -Encoding utf8
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    $text = if (Test-Path $logPath) { Get-Content -Raw -Path $logPath } else { "" }
    if ($code -ne 0) {
        if ($text) { Write-Host $text.TrimEnd() }
        throw "$Label 失败（lean 退出码 $code）"
    }
    return [string]$text
}

Push-Location $PSScriptRoot
try {
    Write-Host "== 1/4 编译并检查 Lean 模型"
    $hpackOut = Invoke-LeanStep "hpack-proof" @("HpackInt.lean")
    foreach ($name in @("HpackInt.decodeAux_encodeTail", "HpackInt.decode_encode", "HpackInt.encode_lt_256")) {
        if (-not $hpackOut.Contains($name)) {
            throw "HpackInt.lean 输出缺少公理检查：$name"
        }
    }
    if ($hpackOut.Contains("sorryAx")) { throw "HpackInt.lean 依赖 sorryAx" }

    $paddingOut = Invoke-LeanStep "padding-proof" @("Http2Padding.lean")
    foreach ($name in @("Http2Padding.fixed_eq_spec", "Http2Padding.zero_pad_empty_payload_rejected", "Http2Padding.impl_rejects_legal_full_padding", "Http2Padding.disagreement_exactly_at_boundary")) {
        if (-not $paddingOut.Contains($name)) {
            throw "Http2Padding.lean 输出缺少公理检查：$name"
        }
    }
    if ($paddingOut.Contains("sorryAx")) { throw "Http2Padding.lean 依赖 sorryAx" }

    Write-Host "== 2/4 从 Lean 模型重生成 HPACK 差分向量"
    $olean = Join-Path $tmpDir "HpackInt.olean"
    Invoke-LeanStep "compile-olean" @("-o", $olean, "HpackInt.lean") | Out-Null
    $env:LEAN_PATH = $tmpDir
    $diffOut = Invoke-LeanStep "differential" @("--run", "Differential.lean")
    $vecLines = @($diffOut -split "`r?`n" | Where-Object { $_ -match "^VEC\|" })
    if ($vecLines.Count -eq 0) { throw "Differential.lean 未输出任何 VEC| 向量" }
    foreach ($line in $vecLines) {
        if (($line -split "\|").Count -ne 6) { throw "VEC 向量格式异常：$line" }
        if ($line -match "\|NONE\|") { throw "Lean 解码向量失败：$line" }
    }
    $fresh = Join-Path $tmpDir "hpack_vectors_fresh.txt"
    Set-Content -Path $fresh -Value $vecLines -Encoding utf8

    Write-Host "== 3/4 对比已入库向量"
    if ($UpdateVectors) {
        Copy-Item $fresh (Join-Path $PSScriptRoot "hpack_vectors.txt") -Force
        Write-Host "已更新 hpack_vectors.txt"
    } else {
        $diff = Compare-Object (Get-Content (Join-Path $PSScriptRoot "hpack_vectors.txt")) (Get-Content $fresh)
        if ($diff) {
            Write-Host "发现不一致，请检查模型或 Rust 实现；确认要更新向量时加 -UpdateVectors"
            $diff | Select-Object -First 20 | Format-Table -AutoSize
            throw "HPACK 差分向量不一致"
        }
        Write-Host "向量一致：$($vecLines.Count) 条"
    }

    Write-Host "== 4/4 Lean 审计门"
    $audit = Join-Path $env:USERPROFILE ".omnicrawl\skills\lean_code_review\scripts\audit_lean.py"
    if (Test-Path $audit) {
        py $audit $PSScriptRoot --require-axiom-audit
        if ($LASTEXITCODE -ne 0) { throw "audit_lean.py 未通过" }
    } else {
        Write-Host "未找到 skill 的 audit_lean.py，跳过"
    }
    Write-Host "完成。"
} finally {
    if ($null -eq $previousLeanPath) {
        Remove-Item Env:LEAN_PATH -ErrorAction SilentlyContinue
    } else {
        $env:LEAN_PATH = $previousLeanPath
    }
    Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    Pop-Location
}