// 构建宿主载荷：默认打包 **Rust 宿主**（cargo release 产物 + 模板资源）。
//
// 产物：dist/host/<platform>/payload/（宿主目录内容）+ host-meta.json（版本信息）。
// payload 的内容会被 prepare.mjs 直接搬进平台包的 `host/`，因此 payload 里放的就是
// 「宿主二进制 + 它依赖的同目录二进制 + 可编辑的模板资源」：
//
//   payload/omnicrawl-host[.exe]   统一入口（默认路由到 TUI，另有 api / kernel）
//   payload/omnicrawl[.exe]        内核（协议 v1 服务端，宿主按同目录查找）
//   payload/omnicrawl-tui[.exe]    终端工作台
//   payload/omnicrawl-api[.exe]    本地 HTTP/SSE 服务
//   payload/omnicrawl-decision[.exe] 决策接口（结构化决策模型的本地 REST 服务）
//   payload/omnicrawl-fetch[.exe]   抓取接口（网页抓取的本地 REST 服务，无鉴权、仅回环）
//   payload/omnicrawl-trigger[.exe] 触发接口（外部事件拉起独立 loop 的本地 REST 服务）
//   payload/omnicrawl-mcp-server[.exe]
//   payload/omnicrawl-brush[.exe]    沙盒内的 bash 执行体（纯 Rust 的 bash 兼容 shell；
//                                    沙盒里的 `bash` 工具按「主程序同目录」找它）
//   payload/omnicrawl-tray[.exe]     常驻后台的托盘进程（任务栏图标 + 开机自启动登记）
//   payload/rg/                      固定版本 rg.exe、rg.sha256 与上游许可（Windows 目标；启动 shell 时 PATH 置前）
//   payload/rust/assets/templates/          提示词与模式模板（源在 rust/assets/templates；缺失时用内嵌副本）
//   payload/rust/assets/config-templates/   首次配置的三份 TOML 模板（源在 rust/assets/config-templates）
//
// 资源必须放在 `rust/assets/*` 这一层：它同时是运行期搜索的第一候选
// （`omnicrawl-extensions` 的 `runner_search_dirs`、`omnicrawl-host` 的模板搜索、
// `omnicrawl-entry` 的 `locate_templates_dir` 都按「可执行文件目录 → 上级」逐级找
// `rust/assets/<资源>`），读不到时二进制里还有编译期内嵌副本。
//
// 非 Windows 目标的内核文件名就叫 `omnicrawl`（没有 `.exe`），跟旧的 `omnicrawl/<资源>` 目录
// **同名冲突**，所以旧布局只在带后缀的平台上额外补一份（Windows），保证老路径也能读到。
//
// 用法：
//   node packages/cli/scripts/build-host.mjs                    # 构建当前平台（Rust）
//   node packages/cli/scripts/build-host.mjs --target <triple>  # 交叉/指定三元组
//   node packages/cli/scripts/build-host.mjs --target <triple> --zigbuild  # 用 zig 做 C/C++ 交叉
//   node packages/cli/scripts/build-host.mjs --target <triple> --platform linux-x64 --skip-build
//
// `--platform <键>`：载荷目录用哪个平台键（默认取构建机，即 `<process.platform>-<arch>`）。
//   在一台机器上交叉构建别的平台时**必须**给，否则载荷会落到构建机的键下，
//   `prepare.mjs` 按目标平台的 `hostKey` 找不到它。键要与 prepare.mjs 的 hostKey 一致：
//   win32-x64 / linux-x64 / linux-arm64。
// `--skip-build`：不调用 cargo，只按现有产物装配载荷（产物已经在 `target/<三元组>/release`
//   时用；例如用 `CARGO_TARGET_DIR` 在别的目录构建完之后，或只想重排一次载荷）。
//
// `--target` 必须与「构建内核」步骤给的三元组一致，否则找不到 cargo 产物（release
// 目录是 `<triple>/release`，与无 `--target` 的 `release/` 不是同一处）。
// `--zigbuild` 换成 `cargo zigbuild`：musl 目标的 BoringSSL 需要能编 C++ 的交叉工具链，
// 而 `musl-tools` 只给 `musl-gcc`（C），所以这类目标要传它并先在 PATH 上装好 zig。
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import process from 'node:process'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = resolve(here, '../../..')
// 载荷目录的键默认按构建机给；交叉构建别的平台时用 `--platform` 指到目标平台的键。
const platformIndex = process.argv.indexOf('--platform')
const platformArg = platformIndex === -1 ? null : process.argv[platformIndex + 1]
if (platformArg && !/^(win32|linux|darwin)-(x64|ia32|arm64|arm)$/.test(platformArg)) {
  console.error(`[host] --platform 取值不合法：${platformArg}（形如 linux-x64）`)
  process.exit(1)
}
const platformKey = platformArg ?? `${process.platform}-${process.arch}`
const outRoot = join(repoRoot, 'dist', 'host', platformKey)
const payloadDir = join(outRoot, 'payload')
const targetIndex = process.argv.indexOf('--target')
const rustTarget = targetIndex === -1 ? null : process.argv[targetIndex + 1]
// 交叉编译用 zig 提供的 C/C++ 工具链（cargo-zigbuild 会把它接到 CC/CXX 与链接器上）。
const zigbuild = process.argv.includes('--zigbuild')
// 只装配、不构建：产物已就位时用，避免在临时目录/自定义 CARGO_TARGET_DIR 的场景下白跑一遍 cargo。
const skipBuild = process.argv.includes('--skip-build')

/** 载荷里必须存在的可执行文件（平台后缀按目标平台给）。 */
const HOST_FILES = ['omnicrawl-host', 'omnicrawl', 'omnicrawl-tui', 'omnicrawl-api', 'omnicrawl-decision', 'omnicrawl-fetch', 'omnicrawl-trigger', 'omnicrawl-mcp-server', 'omnicrawl-brush', 'omnicrawl-tray', 'omnicrawl-dream']

/** 逐文件递归复制：Node 22.22 的目录级 cpSync 在本机会静默崩掉整个进程。 */
function copyTree(source, destination) {
  mkdirSync(destination, { recursive: true })
  for (const entry of readdirSync(source, { withFileTypes: true })) {
    const from = join(source, entry.name)
    const to = join(destination, entry.name)
    if (entry.isDirectory()) copyTree(from, to)
    else if (entry.isFile()) copyFileSync(from, to)
  }
}

function directorySize(path) {
  let total = 0
  for (const entry of readdirSync(path, { withFileTypes: true })) {
    const target = join(path, entry.name)
    total += entry.isDirectory() ? directorySize(target) : statSync(target).size
  }
  return total
}

/** Windows 目标必须携带 origin 校验过的固定版本 rg.exe、摘要文件与上游许可。 */
function validateBundledRipgrep() {
  const source = join(repoRoot, 'rust', 'assets', 'rg')
  const lockPath = join(source, 'ripgrep.lock.json')
  if (!existsSync(lockPath)) {
    throw new Error(`[host] 缺少内置 ripgrep 锁文件：${lockPath}`)
  }
  const lock = JSON.parse(readFileSync(lockPath, 'utf8'))
  if (!lock.version || !/^[0-9a-f]{64}$/.test(String(lock.archive_sha256 || '').toLowerCase())) {
    throw new Error('[host] ripgrep.lock.json 缺少合法的 version/archive_sha256')
  }
  const lockedExe = String(lock.exe_sha256 || '').toLowerCase()
  if (!/^[0-9a-f]{64}$/.test(lockedExe)) {
    throw new Error('[host] ripgrep.lock.json 缺少合法的 exe_sha256（先运行 rust/scripts/vendor-ripgrep.ps1）')
  }
  const required = ['rg.exe', 'rg.sha256', 'LICENSE-MIT', 'UNLICENSE']
  for (const name of required) {
    const file = join(source, name)
    if (!existsSync(file) || statSync(file).size === 0) {
      throw new Error(`[host] 内置 ripgrep 缺少 ${name}：${file}（先运行 rust/scripts/vendor-ripgrep.ps1）`)
    }
  }
  const expected = readFileSync(join(source, 'rg.sha256'), 'utf8').trim().split(/\s+/)[0].toLowerCase()
  if (!/^[0-9a-f]{64}$/.test(expected)) {
    throw new Error('[host] rg.sha256 格式不合法')
  }
  const actual = createHash('sha256').update(readFileSync(join(source, 'rg.exe'))).digest('hex')
  if (actual !== expected) {
    throw new Error(`[host] rg.exe 与 rg.sha256 不匹配：期望 ${expected}，实际 ${actual}`)
  }
  if (actual !== lockedExe) {
    throw new Error(`[host] rg.exe 与 ripgrep.lock.json 的 exe_sha256 不匹配：期望 ${lockedExe}，实际 ${actual}`)
  }
  return { source, version: String(lock.version) }
}

function writeMeta(meta) {
  writeFileSync(join(outRoot, 'host-meta.json'), `${JSON.stringify(meta, null, 2)}\n`)
  const megabytes = (directorySize(payloadDir) / 1024 / 1024).toFixed(1)
  console.log(`[host] 载荷就绪：${payloadDir}（${megabytes} MB，omnicrawl ${meta.hostVersion}）`)
}

/** 按目标三元组判断可执行文件后缀。 */
function executableSuffix() {
  if (rustTarget) return rustTarget.includes('windows') ? '.exe' : ''
  return process.platform === 'win32' ? '.exe' : ''
}

/** Rust 宿主载荷：cargo release 产物 + 模板资源。 */
function buildRust() {
  const windowsTarget = platformKey.startsWith('win32') || Boolean(rustTarget?.includes('windows'))
  const ripgrep = windowsTarget ? validateBundledRipgrep() : null
  if (ripgrep) {
    console.log(`[host] 内置 ripgrep v${ripgrep.version} 校验通过：${ripgrep.source}`)
  }
  const packages = [
    'omnicrawl-entry',
    'omnicrawl-cli',
    'omnicrawl-tui',
    'omnicrawl-api',
    'omnicrawl-decision',
    'omnicrawl-fetch',
    'omnicrawl-trigger',
    'omnicrawl-mcp',
    'omnicrawl-brush',
    'omnicrawl-tray',
    'omnicrawl-dream',
  ]
  const cargoArgs = [zigbuild ? 'zigbuild' : 'build', '--release']
  for (const name of packages) cargoArgs.push('-p', name)
  if (rustTarget) cargoArgs.push('--target', rustTarget)
  if (skipBuild) {
    console.log(`[host] --skip-build：跳过 cargo ${cargoArgs.join(' ')}`)
  } else {
    console.log(`[host] cargo ${cargoArgs.join(' ')}`)
    execFileSync('cargo', cargoArgs, { cwd: join(repoRoot, 'rust'), stdio: 'inherit' })
  }

  // 产物目录问 cargo 自己，不要拼 `rust/target`：项目级/用户级 config 的 `build.target-dir`
  // 与 `CARGO_TARGET_DIR` 都会改变它，写死会在 `--skip-build` 时找不到产物。
  const targetDir = JSON.parse(
    execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
      cwd: join(repoRoot, 'rust'),
      encoding: 'utf8',
    }),
  ).target_directory
  const releaseDir = rustTarget
    ? join(targetDir, rustTarget, 'release')
    : join(targetDir, 'release')
  const suffix = executableSuffix()

  rmSync(outRoot, { recursive: true, force: true })
  mkdirSync(payloadDir, { recursive: true })
  for (const name of HOST_FILES) {
    const candidate = join(releaseDir, `${name}${suffix}`)
    if (!existsSync(candidate)) {
      console.error(`[host] 缺少 cargo 产物：${candidate}`)
      process.exit(1)
    }
    copyFileSync(candidate, join(payloadDir, `${name}${suffix}`))
  }
  // 交叉/远程构建机上 `copyFileSync` 不保留 Unix 可执行位（Windows 宿主上更是没有这个概念），
  // 而 npm 只给 package.json 的 bin 声明的文件恢复权限、其余一律 0644，宿主用
  // Command::new 直接拉起同目录的 tui/api/内核，安装后会 Permission denied。这里显式补位。
  if (suffix === '') {
    for (const name of HOST_FILES) chmodSync(join(payloadDir, name), 0o755)
  }
  // 资源源在 rust/assets/*（脱离 Python 包树后的单一来源），载荷里放到运行期搜索的
  // 第一候选 `<可执行文件祖先>/rust/assets/*`；读不到时运行期还有编译期内嵌副本。
  copyTree(
    join(repoRoot, 'rust', 'assets', 'extensions'),
    join(payloadDir, 'rust', 'assets', 'extensions'),
  )
  copyTree(join(repoRoot, 'rust', 'assets', 'templates'), join(payloadDir, 'rust', 'assets', 'templates'))
  copyTree(
    join(repoRoot, 'rust', 'assets', 'config-templates'),
    join(payloadDir, 'rust', 'assets', 'config-templates'),
  )
  if (ripgrep) {
    const destination = join(payloadDir, 'rg')
    mkdirSync(destination, { recursive: true })
    for (const name of ['rg.exe', 'rg.sha256', 'LICENSE-MIT', 'UNLICENSE', 'ripgrep.lock.json']) {
      copyFileSync(join(ripgrep.source, name), join(destination, name))
    }
  }
  // 旧布局 `omnicrawl/<资源>`：只在可执行文件名带后缀（Windows）时补一份——不带后缀的目标
  // 内核文件就叫 `omnicrawl`，再建 `omnicrawl/` 目录会直接撞名。
  if (suffix) {
    copyTree(join(repoRoot, 'rust', 'assets', 'extensions'), join(payloadDir, 'omnicrawl', 'extensions'))
    copyTree(join(repoRoot, 'rust', 'assets', 'templates'), join(payloadDir, 'omnicrawl', 'templates'))
    copyTree(
      join(repoRoot, 'rust', 'assets', 'config-templates'),
      join(payloadDir, 'omnicrawl', 'config', 'templates'),
    )
  }

  // 版本号取自启动器包（`packages/cli/package.json`）：发布 tag 校验与 npm 包版本都以它为准。
  // 根 `package.json` 是私有 workspace 清单，没有 `version` 字段，早先读它会得到 undefined。
  const version = JSON.parse(
    readFileSync(join(repoRoot, 'packages', 'cli', 'package.json'), 'utf8'),
  ).version
  writeMeta({
    platform: platformKey,
    hostVersion: version,
    hostKind: 'rust',
    rustTarget,
    builtAt: new Date().toISOString(),
  })
}

// zig 交叉只在有明确三元组时才有意义：没有 `--target` 时 cargo zigbuild 就是本机构建，
// 而载荷目录会落到 `release/`，很容易把错架构的产物当成交叉产物发出去——直接拦下。
if (zigbuild && !rustTarget) {
  console.error('[host] --zigbuild 必须与 --target <三元组> 一起用。')
  process.exit(1)
}
buildRust()
