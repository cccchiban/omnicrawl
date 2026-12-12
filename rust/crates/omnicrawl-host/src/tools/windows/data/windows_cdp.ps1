$ErrorActionPreference = "Stop"
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = $utf8NoBom
$OutputEncoding = $utf8NoBom

function Write-Result([object]$Value) {
    [Console]::Out.Write(($Value | ConvertTo-Json -Compress -Depth 10))
}

$socket = $null
try {
    $encoded = [string]$env:OMNICRAWL_CDP_REQUEST_B64
    if ([string]::IsNullOrWhiteSpace($encoded)) {
        throw "未收到 DevTools 请求。"
    }
    $raw = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($encoded))
    $request = $raw | ConvertFrom-Json

    $timeout = [int]$request.timeout_ms
    if ($timeout -le 0) { $timeout = 8000 }
    $cancellation = [System.Threading.CancellationTokenSource]::new($timeout)

    $socket = [System.Net.WebSockets.ClientWebSocket]::new()
    # 返回 VoidTaskResult 的调用必须显式吞掉，否则会混进 stdout，宿主解析 JSON 失败。
    $null = $socket.ConnectAsync([Uri][string]$request.url, $cancellation.Token).GetAwaiter().GetResult()

    # Runtime.evaluate 是 CDP 里最通用的入口：文本、点击、取值都先编译成 JS 再走这一条。
    $payload = @{
        id = 1
        method = "Runtime.evaluate"
        params = @{
            expression = [string]$request.expression
            returnByValue = $true
            awaitPromise = $true
            userGesture = $true
        }
    } | ConvertTo-Json -Compress -Depth 8
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($payload)
    $null = $socket.SendAsync(
        [System.ArraySegment[byte]]::new($bytes),
        [System.Net.WebSockets.WebSocketMessageType]::Text,
        $true,
        $cancellation.Token
    ).GetAwaiter().GetResult()

    $buffer = New-Object byte[] 65536
    $response = $null
    while (-not $cancellation.IsCancellationRequested) {
        $builder = [System.Text.StringBuilder]::new()
        do {
            $received = $socket.ReceiveAsync(
                [System.ArraySegment[byte]]::new($buffer),
                $cancellation.Token
            ).GetAwaiter().GetResult()
            if ($received.MessageType -eq [System.Net.WebSockets.WebSocketMessageType]::Close) {
                throw "DevTools WebSocket 已关闭。"
            }
            [void]$builder.Append([System.Text.Encoding]::UTF8.GetString($buffer, 0, $received.Count))
        } while (-not $received.EndOfMessage)

        $message = $builder.ToString() | ConvertFrom-Json
        # 页面可能先推事件（Runtime.consoleAPICalled 等），只认 id=1 的响应。
        if ($message.id -eq 1) {
            $response = $message
            break
        }
    }

    if ($null -eq $response) {
        throw "DevTools 响应超时（${timeout}ms）。"
    }
    if ($null -ne $response.error) {
        throw "CDP 错误：$($response.error.message)"
    }
    $details = $response.result.exceptionDetails
    if ($null -ne $details) {
        $description = [string]$details.exception.description
        if ([string]::IsNullOrWhiteSpace($description)) {
            $description = [string]$details.text
        }
        throw "页面脚本异常：$description"
    }

    $value = $response.result.result.value
    $type = [string]$response.result.result.type
    $description = [string]$response.result.result.description
    Write-Result ([PSCustomObject]@{
        ok = $true
        result = [PSCustomObject]@{
            type = $type
            value = $value
            description = $description
        }
    })
}
catch {
    Write-Result ([PSCustomObject]@{ ok = $false; error = $_.Exception.Message })
    exit 1
}
finally {
    if ($null -ne $socket) {
        try { $socket.Dispose() } catch { }
    }
}
