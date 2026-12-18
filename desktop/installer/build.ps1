# OmniCrawl 桌面版打包：cargo 出 release → 整理 .stage → Inno Setup 编出安装包。
#
# 用法（PowerShell 7）：
#   .\build.ps1               # 编译 + 打包
#   .\build.ps1 -SkipBuild    # 只重新打包（复用已有的 release 产物）
#
# 产物：dist\installer\OmniCrawl-<版本>-setup.exe

[CmdletBinding()]
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

$here = $PSScriptRoot
$repo = (Resolve-Path (Join-Path $here '..\..')).Path
$desktop = Join-Path $repo 'desktop'
$manifest = Join-Path $desktop 'Cargo.toml'

# 版本号只认 Cargo.toml，别在这儿再抄一份。
$version = (Select-String -Path $manifest -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1).Matches.Groups[1].Value
if (-not $version) { throw "没能从 $manifest 读到版本号" }
Write-Host "版本：$version"

# 内置 ripgrep：固定在 rust/assets/rg（版本与归档哈希见 ripgrep.lock.json），
# 打包前校验 rg.exe 摘要与上游许可；缺失或不匹配直接中止，不带病出包。
$rgSource = Join-Path $repo 'rust\assets\rg'
$rgVerified = & (Join-Path $repo 'rust\scripts\verify-ripgrep-bundle.ps1') -Directory $rgSource
Write-Host "内置 ripgrep：v$($rgVerified.Version)（rg.exe SHA-256=$($rgVerified.ExeSha256)）"

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }

if (-not $SkipBuild) {
    # 桌面端是单文件分发，沙盒内的 bash 由内嵌在 exe 里的 omnicrawl-brush 提供（desktop/build.rs
    # 把已构建的 brush 产物嵌进去）。先编出 brush，免去 build.rs 在嵌套 cargo 里再编一遍。
    $env:CARGO_TARGET_DIR = $targetDir
    Write-Host "编译 omnicrawl-brush（CARGO_TARGET_DIR=$targetDir）"
    cargo build --release --manifest-path (Join-Path $repo 'rust\Cargo.toml') -p omnicrawl-brush
    if ($LASTEXITCODE -ne 0) { throw "cargo build -p omnicrawl-brush 失败（退出码 $LASTEXITCODE）" }

    Write-Host "编译 release（CARGO_TARGET_DIR=$targetDir）"
    cargo build --release --manifest-path (Join-Path $desktop 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }
}

$exe = Join-Path $targetDir 'release\omnicrawl-desktop.exe'
if (-not (Test-Path $exe)) { throw "找不到 $exe" }

# 字体是运行时要读的：程序优先用 exe 旁边的 fonts\，所以必须一起打包。
$fonts = Join-Path $desktop 'assets\fonts'
if (-not (Test-Path $fonts)) { throw "找不到字体目录 $fonts" }

$stage = Join-Path $here '.stage'
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage | Out-Null
New-Item -ItemType Directory -Path (Join-Path $stage 'fonts') | Out-Null

Copy-Item $exe (Join-Path $stage 'omnicrawl-desktop.exe')
Copy-Item (Join-Path $fonts '*.ttf') (Join-Path $stage 'fonts')
# rg\ 必须与桌面 exe 同级：运行期按「exe 目录/rg/rg.exe」发现并前置到 PATH，沙盒只读放行。
$stageRg = Join-Path $stage 'rg'
New-Item -ItemType Directory -Path $stageRg | Out-Null
foreach ($name in @('rg.exe', 'rg.sha256', 'LICENSE-MIT', 'UNLICENSE', 'ripgrep.lock.json')) {
    Copy-Item -LiteralPath (Join-Path $rgSource $name) -Destination (Join-Path $stageRg $name)
}
$license = Join-Path $repo 'LICENSE'
if (Test-Path $license) { Copy-Item $license (Join-Path $stage 'LICENSE.txt') }

$stageSize = (Get-ChildItem $stage -Recurse -File | Measure-Object Length -Sum).Sum / 1MB
Write-Host ("已整理 .stage（{0:N1} MB）" -f $stageSize)

$iscc = @(
    'C:\Program Files\Inno Setup 7\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe',
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw '没找到 ISCC.exe，先装 Inno Setup 6/7' }

Write-Host "打包（$iscc）"
& $iscc "/DAppVersion=$version" (Join-Path $here 'omnicrawl.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC 失败（退出码 $LASTEXITCODE）" }

$setup = Join-Path $repo "dist\installer\OmniCrawl-$version-setup.exe"
if (-not (Test-Path $setup)) { throw "没生成 $setup" }
$setupSize = (Get-Item $setup).Length / 1MB
Write-Host ("完成：{0}（{1:N1} MB）" -f $setup, $setupSize)
