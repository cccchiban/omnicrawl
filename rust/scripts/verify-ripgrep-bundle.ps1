# 校验内置 ripgrep 目录：锁文件、可执行文件摘要与上游许可缺一不可。
[CmdletBinding()]
param(
    [string]$Directory
)

$ErrorActionPreference = 'Stop'
if (-not $Directory) {
    $Directory = (Resolve-Path (Join-Path $PSScriptRoot '..\assets\rg')).Path
}
if (-not (Test-Path -LiteralPath $Directory -PathType Container)) {
    throw "找不到内置 ripgrep 目录：$Directory（先运行 rust/scripts/vendor-ripgrep.ps1）"
}
$Directory = (Resolve-Path -LiteralPath $Directory).Path
$lockPath = Join-Path $Directory 'ripgrep.lock.json'
if (-not (Test-Path -LiteralPath $lockPath -PathType Leaf)) {
    throw "找不到 ripgrep.lock.json：$lockPath"
}
$lock = Get-Content -Raw -Encoding UTF8 -LiteralPath $lockPath | ConvertFrom-Json
if (-not $lock.version -or -not $lock.archive_sha256) {
    throw "ripgrep.lock.json 缺少 version 或 archive_sha256：$lockPath"
}
$lockedExe = ([string]$lock.exe_sha256).ToLowerInvariant()
if ($lockedExe -notmatch '^[0-9a-f]{64}$') {
    throw "ripgrep.lock.json 缺少合法的 exe_sha256（先运行 rust/scripts/vendor-ripgrep.ps1）：$lockPath"
}

$required = @('rg.exe', 'rg.sha256', 'LICENSE-MIT', 'UNLICENSE')
foreach ($name in $required) {
    $path = Join-Path $Directory $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "内置 ripgrep 缺少 $name：$path（运行 rust/scripts/vendor-ripgrep.ps1 生成）"
    }
    if ((Get-Item -LiteralPath $path).Length -le 0) {
        throw "内置 ripgrep 的 $name 为空：$path"
    }
}

$shaText = (Get-Content -Raw -Encoding ASCII -LiteralPath (Join-Path $Directory 'rg.sha256')).Trim()
$expected = ($shaText -split '\s+')[0].ToLowerInvariant()
if ($expected -notmatch '^[0-9a-f]{64}$') {
    throw "rg.sha256 格式不合法（应为 64 位十六进制摘要）：$shaText"
}
$actual = (Get-FileHash -LiteralPath (Join-Path $Directory 'rg.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actual -ne $expected) {
    throw "rg.exe 与 rg.sha256 不匹配：期望 $expected，实际 $actual"
}
if ($actual -ne $lockedExe) {
    throw "rg.exe 与 ripgrep.lock.json 的 exe_sha256 不匹配：期望 $lockedExe，实际 $actual"
}

[pscustomobject]@{
    Directory = $Directory
    Version = [string]$lock.version
    ArchiveSha256 = ([string]$lock.archive_sha256).ToLowerInvariant()
    ExeSha256 = $actual
}