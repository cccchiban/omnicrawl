# omnicrawl-cli

导航：[项目总览](../../README.md) · [全仓库文档索引](../../docs/README.md) · [Rust 工程指南](../../rust/README.md)

OmniCrawl 启动器：按 `platform-arch` 选平台分包，默认启动**完整宿主**（工作台 / `api` 等子命令）；`kernel` 子命令把 stdio 交给内核二进制（协议调试与 e2e）。

## 运行要求

- 通过 npm 安装或运行启动器需要 Node.js >=20（`package.json` 的 `engines.node`）和 npm；Rust 二进制本体不需要 Python、pip 或 Node.js。
- 从源码构建平台载荷还需要 Rust 1.91+；发布工作流使用 Node.js 22.14 与 npm 11（Trusted Publishing 要求 npm 11.5.1+）。

## 分发形态

| npm 包 | 内容 |
| --- | --- |
| `omnicrawl-cli` | JS 启动器（`bin/omnicrawl.mjs`） |
| `@omnicrawl/cli-win32-x64` | 内核二进制 + 宿主载荷（Windows x64） |
| `@omnicrawl/cli-win32-ia32` | 内核二进制 + 宿主载荷（Windows 32 位） |
| `@omnicrawl/cli-linux-x64` | 内核二进制（musl 静态）+ 宿主载荷（Linux x64，宿主为原生 gnu / glibc） |
| `@omnicrawl/cli-linux-arm64-musl` | 内核二进制（musl 静态）+ 宿主载荷（Linux arm64，宿主为原生 gnu / glibc） |
| `@omnicrawl/cli-linux-arm-musl` | 内核二进制 + 宿主载荷（Linux armv7，内核与宿主均为 musl 静态） |

宿主载荷是 Rust 二进制（`host/`）：`omnicrawl-host`、内核 `omnicrawl`、`omnicrawl-tui`、`omnicrawl-api`、`omnicrawl-decision`、`omnicrawl-fetch`、`omnicrawl-trigger`、`omnicrawl-mcp-server`、`omnicrawl-brush`、`omnicrawl-tray` 与 `omnicrawl-dream`，与平台包内核同架构。载荷源自 `dist/host/<platform>/payload/`，构建元数据位于同级的 `host-meta.json`（`hostKind: "rust"`）；用户机器不需要 Python 或 pip。若某平台包未携带宿主载荷，启动器会退回内核直连并打印这一边界。

**平台分包、`os`/`cpu` 与平台依赖只出现在发布产物里**（`dist/npm/`）。仓库内的 [`packages/cli/package.json`](package.json) 刻意不带 `os`/`cpu`、也不声明平台分包依赖：npm 安装时会校验工作区成员的 `os`/`cpu`，带上就直接 `notsup` 失败。平台包的 `package.json` 由 [`scripts/prepare.mjs`](scripts/prepare.mjs) 在暂存发布产物时生成。

## 命令面

```text
omnicrawl                         启动工作台（TUI）
omnicrawl api                     启动本地 HTTP/SSE 服务
omnicrawl decision ...            决策接口（serve / ensure / stop / status）
omnicrawl fetch ...               抓取接口（serve / ensure / stop / status）
omnicrawl trigger ...             触发接口（serve / ensure / stop / status）
omnicrawl dream ...               记忆整理（run / status / trigger）
omnicrawl connector <平台>        由宿主承载连接器
omnicrawl tray <run|stop|status>  常驻后台托盘
omnicrawl kernel ...              直连内核进程（协议调试）
omnicrawl --version               打印启动器、平台包、宿主与内核版本
```

无交互式终端时，默认工作台命令会提示改用 `omnicrawl api` 并以状态码 2 退出。

## 启动自动更新

启动器默认检查 npm registry 上 `omnicrawl-cli` 的最新版本。发现新版本后执行 `npm install -g omnicrawl-cli@<latest>`，升级成功后用原参数重新启动并沿用新进程的退出码。

- 版本结果缓存 24 小时（`~/.OmniCrawl/npm-version-check.json`），过期才请求 registry（3 秒超时）。
- `[update].enabled = false`（`~/.OmniCrawl/config.toml`）可关闭；缺省开启。
- 护栏：源码检出（祖先目录含 `.git`）、`OMNICRAWL_HOST` / `OMNICRAWL_BINARY` 逃生口、`api` / `kernel` 两个显式分派命令都不做更新检查。
- `OMNICRAWL_SKIP_AUTO_UPDATE=1` 彻底关闭；升级尝试后写 `OMNICRAWL_AUTO_UPDATE_ATTEMPTED=1`，让重启的子进程不再重复尝试，避免升级失败时无限重启。
- 任何失败（离线、npm 不可用、安装报错）只打印原因与手动升级命令，继续用当前版本启动。

## 本地开发

在仓库根目录构建内核并测试启动器。若找不到 release 内核，端到端测试会跳过，记得查看测试汇总中的 `skipped`。

```bash
cd rust
cargo build --release -p omnicrawl-cli
cd ..
npm test -w omnicrawl-cli
```

### 本机打包

`build-host.mjs` 和端到端测试按 `cargo metadata` 的 `target_directory` 查找产物。`prepare.mjs` 则从 `rust/target/<三元组>/release/` 查找内核，本机架构还会尝试 `rust/target/release/`。若设置了自定义输出目录，可在仓库根目录使用 `cargo build --release --manifest-path rust/Cargo.toml --target-dir rust/target -p omnicrawl-cli` 单独生成打包用的内核。

以下命令装配本机宿主，重新生成 `dist/npm/` 并检查安装结果。缺少部分平台时脚本会跳过对应平台，找不到任何内核时会报错。

```bash
node packages/cli/scripts/build-host.mjs
node packages/cli/scripts/prepare.mjs
node packages/cli/scripts/host-smoke.mjs
node packages/cli/scripts/install-smoke.mjs
```

### 交叉编译

跨架构构建宿主时，同时指定 Rust 目标 `--target` 和产物平台键 `--platform`。省略平台键会按构建机的平台写入 `dist/host/`。例如，在 Windows 上为 32 位目标构建宿主可运行以下命令。

```powershell
node packages/cli/scripts/build-host.mjs --target i686-pc-windows-msvc --platform win32-ia32
```

Linux x64 和 arm64 的宿主在各自的 Ubuntu 22.04 runner 上构建，依赖 glibc。armv7 使用 `--target armv7-unknown-linux-musleabihf --platform linux-arm --zigbuild`。完整矩阵见 [npm 发布工作流](../../.github/workflows/publish-npm.yml)，工具链要求见 [Rust 构建指南](../../rust/docs/python-free-build.md)。

平台包里的内核二进制声明成 `omnicrawl-kernel`，**不能**叫 `omnicrawl`：启动器自己也声明了 `omnicrawl`，而平台包在安装树里同样会生成 `node_modules/.bin` 条目，撞名会让平台包抢走 `.bin/omnicrawl`，本地安装与 `npx` 下 `omnicrawl` 就变成直连内核（只打印内核版本）。安装冒烟里有断言守住 `.bin/omnicrawl` 必须指向启动器。

两个逃生口：`OMNICRAWL_HOST` 直接指定宿主、`OMNICRAWL_BINARY` 直接指定内核（此时启动器是纯透传）。

## 发布

1. 升 `packages/cli/package.json` 版本（平台包与启动器同版本）。
2. 推 `npm-v<版本>` tag（CI 会校验 tag 与包版本一致）或手动触发 workflow：
   矩阵各平台构建内核（+ 宿主）→ 宿主冒烟 → 暂存并上传产物；
   发布任务下载全部产物 → 暂存启动器 → 安装冒烟 → 平台包在前、启动器在后依次发布。发布任务使用 Node.js 22.14，并升级到 npm 11 以满足 Trusted Publishing 的 npm 11.5.1+ 要求。

发布前在仓库根目录自检（全部平台产物就绪后）：

```bash
cargo test --manifest-path rust/Cargo.toml --workspace
npm test --workspaces
node packages/cli/scripts/prepare.mjs --require-all --require-host
```
