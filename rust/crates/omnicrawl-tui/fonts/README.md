# OmniCrawl Wave

![同一用量在默认终端和专用字体下的效果示意](preview.gif)

蓝色表示已用，浅青色标出已用部分的最后一格，灰蓝色表示剩余。运行时浪形每 240 毫秒右移半格，用量分界保持在原位。暂停或空闲时波纹静止。底栏有 13 列空余时显示两段波纹，有 7 至 12 列时显示一段。空间更少或上限未知时只显示文字。

默认使用 `▂` 到 `▆` 的 Unicode 方块，无需安装字体。平滑版在已用部分的浪面下留出一条细缝。安装或更新 [OmniCrawlWave.ttf](OmniCrawlWave.ttf) 到 1.100 版后，保留正文等宽字体，将 `U+ECA0` 到 `U+ECB7` 映射到 `OmniCrawl Wave`。旧版映射可继续使用。以下示例适用于 Kitty 的 `kitty.conf`。

```conf
symbol_map U+ECA0-U+ECB7 OmniCrawl Wave
```

重新打开终端后，在启动 OmniCrawl 的 PowerShell 中执行以下命令。

```powershell
$env:OMNICRAWL_WAVE_FONT = 'OmniCrawl Wave'
```

终端决定每个字符使用的字体。若显示方框或其他图标，执行 `Remove-Item Env:OMNICRAWL_WAVE_FONT` 并重新启动 OmniCrawl 即可恢复默认波形。仅安装字体不会改变默认显示。

[build_wave.py](build_wave.py) 用同一条曲线生成 12 个已用字形、12 个剩余字形和 [wave_bitmap.rs](wave_bitmap.rs)。修改曲线后，在本目录用装有 fontTools 的 Python 运行 `python build_wave.py`。构建 TUI 无需安装 Python。
