# 取得固定版本 ripgrep（Windows x64 MSVC）并放入 rust/assets/rg。
#
# - 版本与归档 SHA-256 来自 ripgrep.lock.json，下载后先校验归档再解压。
# - 只取出 rg.exe、LICENSE-MIT、UNLICENSE；随后写出 rg.exe 的 SHA-256（rg.sha256）。
# - 已通过校验的现有产物默认直接复用；需要重新落盘时加 -Force。
# - 可传 -ArchivePath 指向已手工取得的同一 zip，完全离线校验与解包。
[CmdletBinding()]
param(
    [string]$ArchivePath,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$assetDir = (Resolve-Path (Join-Path $PSScriptRoot '..\assets\rg')).Path
$verifyScript = Join-Path $PSScriptRoot 'verify-ripgrep-bundle.ps1'
$lockPath = Join-Path $assetDir 'ripgrep.lock.json'
if (-not (Test-Path -LiteralPath $lockPath -PathType Leaf)) {
    throw "找不到锁文件：$lockPath"
}
$lock = Get-Content -Raw -Encoding UTF8 -LiteralPath $lockPath | ConvertFrom-Json
$expectedArchiveHash = ([string]$lock.archive_sha256).ToLowerInvariant()
if ($expectedArchiveHash -notmatch '^[0-9a-f]{64}$') {
    throw "ripgrep.lock.json 的 archive_sha256 不合法：$expectedArchiveHash"
}
$expectedVersion = [string]$lock.version
$rgExe = Join-Path $assetDir 'rg.exe'

if (-not $Force -and (Test-Path -LiteralPath $rgExe -PathType Leaf)) {
    try {
        $verified = & $verifyScript -Directory $assetDir
        Write-Host "复用已校验的内置 ripgrep v$($verified.Version)：$rgExe"
        exit 0
    } catch {
        Write-Host "现有内置 ripgrep 校验未通过，将重新准备：$($_.Exception.Message)"
    }
}

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("omnicrawl-ripgrep-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tempRoot | Out-Null
try {
    $archive = $ArchivePath
    if (-not $archive) {
        $archive = Join-Path $tempRoot ([string]$lock.archive)
        Write-Host "下载固定版本 ripgrep v$expectedVersion：$($lock.download_url)"
        Invoke-WebRequest -Uri ([string]$lock.download_url) -OutFile $archive -UseBasicParsing
    }
    if (-not (Test-Path -LiteralPath $archive -PathType Leaf)) {
        throw "找不到 ripgrep 归档：$archive"
    }

    $actualArchiveHash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualArchiveHash -ne $expectedArchiveHash) {
        throw "ripgrep 归档 SHA-256 不匹配：期望 $expectedArchiveHash，实际 $actualArchiveHash（拒绝解压）"
    }
    Write-Host "归档 SHA-256 校验通过：$actualArchiveHash"

    $extractRoot = Join-Path $tempRoot 'extracted'
    Expand-Archive -LiteralPath $archive -DestinationPath $extractRoot -Force
    $extractFull = (Resolve-Path -LiteralPath $extractRoot).Path

    function Copy-VerifiedMember {
        param(
            [Parameter(Mandatory = $true)][string]$RelativePath,
            [Parameter(Mandatory = $true)][string]$Destination
        )
        $source = Join-Path $extractFull $RelativePath
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            throw "归档中缺少预期文件：$RelativePath"
        }
        $resolved = (Resolve-Path -LiteralPath $source).Path
        if (-not $resolved.StartsWith($extractFull, [StringComparison]::OrdinalIgnoreCase)) {
            throw "归档条目越出解压目录：$RelativePath"
        }
        if ((Get-Item -LiteralPath $resolved).Length -le 0) {
            throw "归档条目为空：$RelativePath"
        }
        Copy-Item -LiteralPath $resolved -Destination $Destination -Force
    }

    Copy-VerifiedMember -RelativePath ([string]$lock.nested_exe) -Destination $rgExe
    $licenses = @($lock.nested_licenses)
    if ($licenses.Count -ne 2) {
        throw 'ripgrep.lock.json 必须列出两个许可文件（LICENSE-MIT、UNLICENSE）'
    }
    Copy-VerifiedMember -RelativePath ([string]$licenses[0]) -Destination (Join-Path $assetDir 'LICENSE-MIT')
    Copy-VerifiedMember -RelativePath ([string]$licenses[1]) -Destination (Join-Path $assetDir 'UNLICENSE')

    $exeHash = (Get-FileHash -LiteralPath $rgExe -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath (Join-Path $assetDir 'rg.sha256') -Value "$exeHash  rg.exe" -Encoding ASCII
    $verified = & $verifyScript -Directory $assetDir
    Write-Host "内置 ripgrep v$($verified.Version) 已就绪：rg.exe SHA-256=$($verified.ExeSha256)"
} finally {
    if (Test-Path -LiteralPath $tempRoot) {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force
    }
}