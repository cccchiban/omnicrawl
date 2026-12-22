"""同步 `omnicrawl.ico`：与桌面端托盘图标保持同一份像素。

`omnicrawl-tray`（终端工作台的常驻后台）和桌面端托盘应该长成同一个 logo，
这样桌面端退出后留在任务栏上的后台图标不会突然换脸。桌面端的图标由
`desktop/src/tray/icon.rs` 绘制，`desktop/assets/omnicrawl.ico` 是它的
`--icon-ico` 产物（9 档 16–256px、32 位 DIB 帧）；这里直接复制那一份，
不再单独画一套形状。

桌面端图标更新后重新运行：

    python make_tray_icon.py

或者从仓库根目录直接：

    .\\target\\release\\omnicrawl-desktop.exe --icon-ico desktop/assets/omnicrawl.ico
    python rust/crates/omnicrawl-tray/assets/make_tray_icon.py
"""

import shutil
from pathlib import Path


def main():
    here = Path(__file__).resolve().parent
    # here = <repo>/rust/crates/omnicrawl-tray/assets；parents[3] = <repo>。
    source = here.parents[3] / "desktop" / "assets" / "omnicrawl.ico"
    target = here / "omnicrawl.ico"
    if not source.is_file():
        raise SystemExit(f"找不到桌面端托盘图标：{source}")
    shutil.copyfile(source, target)
    print(f"已同步 {target}（来源：{source}）")


if __name__ == "__main__":
    main()