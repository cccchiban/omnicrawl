# 内置 ripgrep 冒烟：先跑宿主 brush（不走容器），再跑 Windows AppContainer 真隔离。
#
# 前置：
#   1. pwsh -File rust/scripts/vendor-ripgrep.ps1  （生成并校验 rg.exe）
#   2. cargo build -p omnicrawl-brush              （或通过 -BrushPath 指定产物）
#
# 用法：
#   pwsh -File rust/scripts/smoke-ripgrep.ps1
#   pwsh -File rust/scripts/smoke-ripgrep.ps1 -BrushPath D:\...\omnicrawl-brush.exe
#   pwsh -File rust/scripts/smoke-ripgrep.ps1 -SkipAppContainer   # 只跑 brush 冒烟
[CmdletBinding()]
param(
    [string]$BrushPath,
    [switch]$SkipAppContainer
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$rgDir = (Resolve-Path (Join-Path $repo 'rust\assets\rg')).Path
$verified = & (Join-Path $PSScriptRoot 'verify-ripgrep-bundle.ps1') -Directory $rgDir
Write-Host "内置 ripgrep v$($verified.Version) 校验通过：$($verified.ExeSha256)"

if (-not $BrushPath) {
    $BrushPath = @(
        (Join-Path $repo 'rust\target\debug\omnicrawl-brush.exe'),
        (Join-Path $repo 'rust\target\release\omnicrawl-brush.exe'),
        (Join-Path $repo 'target\debug\omnicrawl-brush.exe'),
        (Join-Path $repo 'target\release\omnicrawl-brush.exe')
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
}
if (-not $BrushPath -or -not (Test-Path -LiteralPath $BrushPath -PathType Leaf)) {
    throw '找不到 omnicrawl-brush.exe：先运行 cargo build -p omnicrawl-brush，或用 -BrushPath 指定'
}
$BrushPath = (Resolve-Path -LiteralPath $BrushPath).Path

$smokeRoot = Join-Path $repo ("rust\target\rg-smoke-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $smokeRoot -Force | Out-Null
Set-Content -LiteralPath (Join-Path $smokeRoot 'note.txt') -Value 'needle worklog smoke' -Encoding UTF8
Set-Content -LiteralPath (Join-Path $smokeRoot 'sample.rs') -Value 'fn main() {}' -Encoding UTF8

$originalPath = $env:PATH
try {
    $env:PATH = "$rgDir;$originalPath"
    Push-Location $smokeRoot
    try {
        $script = "rg --version && rg -n 'worklog' note.txt && rg --files --no-ignore -g '*.rs' | head -5"
        $output = & $BrushPath --noprofile -o pipefail -lc $script 2>&1 | Out-String
        if ($LASTEXITCODE -ne 0) {
            throw "brush 冒烟失败（退出码 $LASTEXITCODE）：$output"
        }
        if ($output -notmatch 'ripgrep 14\.1\.1') {
            throw "brush 输出缺少固定版本号 ripgrep 14.1.1：$output"
        }
        if ($output -notmatch 'worklog') {
            throw "brush 输出缺少内容检索命中：$output"
        }
        if ($output -notmatch 'sample\.rs') {
            throw "brush 输出缺少 rg --files 结果：$output"
        }
        Write-Host 'brush 冒烟通过：rg --version / rg -n / rg --files | head 均成功'
    } finally {
        Pop-Location
    }
} finally {
    $env:PATH = $originalPath
    if (Test-Path -LiteralPath $smokeRoot) {
        Remove-Item -LiteralPath $smokeRoot -Recurse -Force
    }
}

if ($SkipAppContainer) {
    Write-Host '已按 -SkipAppContainer 跳过 AppContainer 冒烟'
    exit 0
}

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    throw '找不到 cargo：无法运行 AppContainer 冒烟；可加 -SkipAppContainer 只跑 brush 冒烟'
}
$artifacts = & cargo test --manifest-path (Join-Path $repo 'rust\Cargo.toml') -p omnicrawl-host --lib --no-run --message-format=json
if ($LASTEXITCODE -ne 0) { throw '测试程序编译失败' }
$binary = $artifacts | ConvertFrom-Json | Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'omnicrawl_host' -and $_.executable } | Select-Object -Last 1 -ExpandProperty executable
if (-not $binary) { throw '找不到 Host 测试程序' }
$install = Join-Path ([IO.Path]::GetTempPath()) ('omnicrawl-rg-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $install | Out-Null
try {
    Copy-Item -LiteralPath $binary -Destination (Join-Path $install 'test.exe')
    Copy-Item -LiteralPath $BrushPath -Destination (Join-Path $install 'omnicrawl-brush.exe')
    Copy-Item -LiteralPath $rgDir -Destination (Join-Path $install 'rg') -Recurse
    $env:OMNICRAWL_RG_SMOKE_ROOT = $install
    $result = & (Join-Path $install 'test.exe') appcontainer_smoke_bundled_rg --ignored --nocapture
    $result
    if ($LASTEXITCODE -ne 0 -or -not ($result -match '1 passed')) { throw 'AppContainer 冒烟未通过' }
} finally {
    Remove-Item Env:OMNICRAWL_RG_SMOKE_ROOT -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $install -Recurse -Force
}
