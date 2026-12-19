if (-not (Get-Command Invoke-UiaRequest -ErrorAction SilentlyContinue)) { . "$PSScriptRoot/windows_uia_funcs.ps1" }
[Console]::InputEncoding = $utf8NoBom
[Console]::Out.WriteLine('{"ready":true}')
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $id = $null
    try {
        $message = ConvertFrom-Json -InputObject $line
        $id = $message.id
        $result = Invoke-UiaRequest $message.params
        $reply = @{ id = $id; ok = $true; result = $result }
    }
    catch {
        $reason = $_.Exception.GetBaseException()
        $stale = $reason -is [System.Windows.Automation.ElementNotAvailableException] -or $reason.Message -eq 'STALE_ELEMENT'
        $reply = @{ id = $id; ok = $false; stale = $stale; error = $reason.Message }
    }
    [Console]::Out.WriteLine((ConvertTo-Json -InputObject $reply -Compress -Depth 10))
}
