$ErrorActionPreference = "Stop"
# 与 UIA 脚本同口径：非交互 stdout 统一 UTF-8，避免中文工作表名被按本地代码页解码。
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = $utf8NoBom
$OutputEncoding = $utf8NoBom

function Write-Result([object]$Value) {
    [Console]::Out.Write(($Value | ConvertTo-Json -Compress -Depth 8))
}

try {
    $encoded = [string]$env:OMNICRAWL_COM_REQUEST_B64
    if ([string]::IsNullOrWhiteSpace($encoded)) {
        throw "未收到 Office COM 请求。"
    }
    $raw = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($encoded))
    $request = $raw | ConvertFrom-Json

    $app = $null
    $progid = $null
    foreach ($candidate in @($request.progids)) {
        try {
            # GetActiveObject 只找 ROT 里已经运行的实例；不会为了探测偷偷启动 Office。
            $object = [System.Runtime.InteropServices.Marshal]::GetActiveObject([string]$candidate)
            if ($null -ne $object) {
                $app = $object
                $progid = [string]$candidate
                break
            }
        }
        catch {
            # 该 ProgID 没有运行实例：继续试下一个。
        }
    }
    if ($null -eq $app) {
        throw "没有找到正在运行的 $($request.kind) 实例：请先打开目标工作簿/文档。已尝试 ProgID：$(@($request.progids) -join '、')。"
    }

    $action = [string]$request.action
    if ($action -eq "probe") {
        $workbooks = New-Object System.Collections.Generic.List[string]
        try {
            foreach ($workbook in @($app.Workbooks)) {
                $workbooks.Add([string]$workbook.Name)
            }
        }
        catch {
            # Writer / Presentation 没有 Workbooks，探测仍然有意义（至少证明实例在）。
        }
        $activeWorkbook = $null
        $activeSheet = $null
        try { $activeWorkbook = [string]$app.ActiveWorkbook.Name } catch { }
        try { $activeSheet = [string]$app.ActiveSheet.Name } catch { }
        Write-Result ([PSCustomObject]@{
            ok = $true
            result = [PSCustomObject]@{
                action = "probe"
                progid = $progid
                workbooks = @($workbooks.ToArray())
                active_workbook = $activeWorkbook
                active_sheet = $activeSheet
            }
        })
        exit 0
    }

    $workbook = $app.ActiveWorkbook
    if ($null -eq $workbook) {
        throw "Office 实例已找到（$progid），但没有活动工作簿：请先打开一个工作簿再执行单元格操作。"
    }
    $sheetName = [string]$request.sheet
    if ([string]::IsNullOrWhiteSpace($sheetName)) {
        $sheet = $workbook.ActiveSheet
    }
    else {
        $sheet = $workbook.Worksheets.Item($sheetName)
    }
    if ($null -eq $sheet) {
        throw "找不到工作表：$sheetName。"
    }
    $cell = [string]$request.cell
    if ([string]::IsNullOrWhiteSpace($cell)) {
        throw "单元格地址不能为空（例如 A1）。"
    }
    $range = $sheet.Range($cell)

    if ($action -eq "get_cell") {
        Write-Result ([PSCustomObject]@{
            ok = $true
            result = [PSCustomObject]@{
                action = "get_cell"
                progid = $progid
                workbook = [string]$workbook.Name
                sheet = [string]$sheet.Name
                cell = $cell
                value = $range.Value2
            }
        })
        exit 0
    }

    if ($action -eq "set_cell") {
        $range.Value2 = $request.value
        Write-Result ([PSCustomObject]@{
            ok = $true
            result = [PSCustomObject]@{
                action = "set_cell"
                progid = $progid
                workbook = [string]$workbook.Name
                sheet = [string]$sheet.Name
                cell = $cell
                value = $range.Value2
            }
        })
        exit 0
    }

    throw "不支持的 Office COM 动作：$action"
}
catch {
    Write-Result ([PSCustomObject]@{ ok = $false; error = $_.Exception.Message })
    exit 1
}
