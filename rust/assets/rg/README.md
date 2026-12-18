# Windows 内置 ripgrep

Windows x64 的 CLI 和桌面安装包都将本目录的 `rg.exe`、校验文件、版本锁与许可复制到程序旁的 `rg/`。两种 shell 优先使用该目录。AppContainer 只需目录和程序的读取、执行权限。

在仓库根目录运行 `pwsh -File rust/scripts/verify-ripgrep-bundle.ps1` 校验分发文件。要重新取得锁定版本，运行 `pwsh -File rust/scripts/vendor-ripgrep.ps1 -Force`，也可以传入 `-ArchivePath` 使用本地归档。升级时根据上游发布记录独立核对压缩包和可执行文件的 SHA-256。宿主会在编译时记录 `rg.sha256` 中的摘要。

准备好 Git for Windows 与 `omnicrawl-brush.exe` 后运行 `pwsh -File rust/scripts/smoke-ripgrep.ps1 -BrushPath <路径>`。脚本在临时安装目录验证 brush、AppContainer 下两个 shell 的文件检索、本地 Git 操作与资源目录写保护。
