if (-not (Get-Command Invoke-UiaRequest -ErrorAction SilentlyContinue)) { . "$PSScriptRoot/windows_uia_funcs.ps1" }
try {
    $encoded = [string]$env:OMNICRAWL_UIA_REQUEST_B64
    if ([string]::IsNullOrWhiteSpace($encoded)) {
        throw "未收到 UI Automation 请求。"
    }
    $raw = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($encoded))
    $request = $raw | ConvertFrom-Json
    $result = Invoke-UiaRequest $request
    [Console]::Out.Write((([PSCustomObject]@{ ok = $true; result = $result }) | ConvertTo-Json -Compress -Depth 8))
}
catch {
    [Console]::Out.Write((([PSCustomObject]@{ ok = $false; error = $_.Exception.Message }) | ConvertTo-Json -Compress -Depth 4))
    exit 1
}
