# 内置浏览器支持 H.264：自己编带专有编解码器的 CEF

官方 CEF 预编译包（cef-builds.spotifycdn.com）故意不带 H.264 / AAC / HEVC
（专利授权，见 CEF issue #3559）。结果是内置浏览器里 X 这类站点的视频放不出来，
页面里的 mp4 也放不了。

做法：复刻 [KodeinKoders/BoCEFwPC](https://github.com/KodeinKoders/BoCEFwPC)
（构建脚本和工作流是 MIT 许可）到我们自己的 GitHub 组织，在 GitHub 官方 runner
上编一份带编解码器的 CEF，再让 Riot 的构建用它替换官方包。二进制由我们自己的
仓库、自己的构建记录产出，来源可查。dray-cef（monorepo-labs/dray-cef）就是这么
做的，可以当范例。

> 本文是 2026-12-10 读 BoCEFwPC README、`build.yml` 和 CEF 分支页整理的步骤，
> 还没有实际跑过一轮。标「核实」的是没确认的地方。

## 0. 先定版本

Riot 现在用 `cef` crate 158.1（`crates/riot-browser/Cargo.toml`），二进制是
`cef_binary_158.0.7+g8900448+chromium-158.0.8127.108`（分支 8127）。

2026-12 从 151 升上来：151（分支 7922）已被 CEF 列为「Legacy Release
Branches (Unsupported)」，不再收安全修复。升级时 Rust 代码不用改；唯一要改的是
screencast 换参数的方式（见 `src-tauri/src/browser/access.rs` 的
`stop_for_restart`），Chromium 158 上只重发 `Page.startScreencast` 不再生效。

要编的就是这个版本：`cef_version` 和第 5 步的 `VER` 都按 `Cargo.lock` 里 cef
的版本填，不要另写。dray-cef 编过 158（分支 8127），可以照着做。

## 1. 复刻并配置仓库

1. 在我们的 GitHub 组织下复刻 **[monorepo-labs/dray-cef](https://github.com/monorepo-labs/dray-cef)**
   （它是 BoCEFwPC 的分支，已经改好了 158 / 分支 8127：macOS 用 `xcode-27`
   runner、Xcode 27，12 月 2 日编 158.0.6 五个平台全部成功）。保持**公开**
   （公开仓库用 GitHub 官方 runner 不收费；一次从零构建是几十个机器小时）。
   158.0.7 和 158.0.6 同一个分支，只需要在 `cef_version` 里填新版本。
2. 仓库 Settings → Actions → General：
   - 允许运行 Actions（复刻的仓库默认是关的）；
   - Workflow permissions 选 **Read and write**（发布 Release、删除中间产物要写权限）。
3. 不需要配 secrets：`build.yml` 只用 `github.token`（`publish.yml` 和
   `build-platform.yml` 没细看，**核实**）。
4. 「Watch CEF」（`watch.yml`）是每晚检查 CEF 新版本的定时任务。我们按需升级，
   照 dray-cef 的做法删掉定时触发、改成手动跑即可。

## 2. 开编之前要核对的

- **版本**：把仓库里的 `CEF_VERSION` 改成目标版本，或者每次在 `cef_version`
  输入里填。格式和官方包名一致，例如
  `158.0.7+g8900448+chromium-158.0.8127.108`。
- **构建环境**（CEF 分支页）：
  - 158（分支 8127）：macOS 要 Xcode 27.0（27.0 base SDK）；dray-cef 把
    macOS runner 从 `macos-26` 换成了 `xcode-27`（**核实**这个 runner 标签）。
    Windows 的 VS / SDK 版本按 CEF 分支页 8127 那一行（**核实**）。
  - Xcode 用 `variables` 输入指定（如 `XCODE_VERSION=26.0`），必须是 runner
    镜像里装了的版本（**核实** `macos-26` 镜像里有没有 26.0）。
  - Windows SDK 由 `scripts/lib/windows.sh` 的 `ensure_windows_sdk` 按需安装；
    装不上的话第一个 job 会失败并说明原因。
- **编解码器源文件清单**：换版本时，要把 `scripts/cef-build.sh` 里的
  `CODEC_SOURCES` 和 Chromium 的 `third_party/ffmpeg/ffmpeg_generated.gni`
  对一遍。对不上的话，第一个 job 一小时内就会因为 H.264 / AAC 解码器没编进去
  而失败，不会白跑一天。
- 只想看会编什么、不真编：`PLATFORM=macosarm64 scripts/cef-build.sh print-config`。

## 3. 跑构建

Actions → **Build CEF** → Run workflow：

| 输入 | 填什么 |
|---|---|
| `platforms` | `macosarm64,windows64,linux64,linuxarm64`，和 Riot 发的平台一致：桌面 macOS（Apple Silicon）、Windows x64，服务器镜像 riot-server 的 x86_64 / arm64。**一次跑完**：分几次跑的话每次都会去建同一个版本标签 |
| `cef_version` | 目标版本，例如 `158.0.7+g8900448+chromium-158.0.8127.108` |
| `variables` | `XCODE_VERSION=27.0` |
| 其余 | 留默认 |

- 用时：上游的数字是从零构建 macOS arm64 约 17.5 个机器小时（4 个 job）、
  Windows x64 约 21.5 个（4 个 job）。两个平台并行，整轮大约一天。单个 job 最多
  6 小时，所以每个平台是一串 job，中间产物按 1GB 分块传给下一个。
- 失败了：在那次运行页点 **Re-run failed jobs**；或者重新跑，用 `resume_run`
  （运行 id）和 `resume_part`（从第几段接着编）续上，不用从头来。中间产物保留
  7 天。
- 全部成功后会自动发一个 Release，标签就是版本号。每个平台三个文件：
  - `cef_binary_<版本>_<平台>_minimal.tar.bz2`
  - `cef_binary_<版本>_<平台>_minimal.tar.bz2.sha256`
  - `cef_binary_<版本>_<平台>_minimal.args.gn`

## 4. 验收

1. 校验和对得上：`shasum -a 256 -c <文件>.sha256`（Windows 用
   `Get-FileHash -Algorithm SHA256`）。
2. `.args.gn` 里要有 `proprietary_codecs=true` 和 `ffmpeg_branding="Chrome"`。
3. 接进 Riot（第 5 步）之后，在内置浏览器里打开任意页面，用开发者工具或
   BrowserEvaluate 跑：

   ```js
   [MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E"'),
    document.createElement("video").canPlayType('video/mp4; codecs="avc1.42E01E, mp4a.40.2"')]
   ```

   官方包是 `[false, ""]`，换好之后应该是 `[true, "probably"]`。再实际放一段 X
   上的视频确认。

## 5. 接进 Riot

已经接好了，只差把包发出来：

- **发版**：在 Riot 仓库的 Settings → Secrets and variables → Actions → Variables
  里加仓库变量 `CEF_CODECS_REPO`，值是自编包的发布仓库（如 `riot-org/cef-codecs`）。
  `release.yml` 的「拉取自编 CEF（带 H.264）」一步按 `Cargo.lock` 里 cef 的版本，
  在那个仓库的发布里找标签以 `158.0.7+` 开头的那一个，下载对应平台的包；服务器
  镜像那个 job 按架构算出 linux64 / linuxarm64 的包地址，作为 `CEF_ARCHIVE_URL`
  传给 `deploy/server/Dockerfile`。不设这个
  变量就照旧用官方包。CEF 的缓存 key 带着 `codecs` / `official`，两种包不会互相
  顶替。自编包仓库要是私有的，`github.token` 读不到，得换一个有读权限的 token。
- **本地**：

  ```bash
  scripts/install-cef.sh https://github.com/<组织>/<仓库>/releases/download/<标签>/cef_binary_<标签>_macosarm64_minimal.tar.bz2
  ```

  不给第二个参数就装到 `CEF_PATH`（默认 `~/.local/share/cef`）。装完照常跑
  `scripts/build-browser.sh`。

`scripts/install-cef.sh` 做的事：下载包和同名的 `.sha256` 并校验；检查包的 CEF
版本和 `Cargo.lock` 里 cef 绑定的完全一致；按 `cef-dll-sys` 自己下载时的布局解包
（`Release/` 摊到顶层，Windows / Linux 连 `Resources/` 一起；再搬 `CMakeLists.txt`、
`cmake/`、`include/`、`libcef_dll/`、`CREDITS.html`），写 `archive.json`；先在临时
目录拼好再整个换上去，中途失败不会留下半个 `CEF_PATH`。用官方包按同样布局重打的
tar.bz2 验证过：解出来的目录和 `cef-dll-sys` 下载的逐文件一致，接着打包出的
`riot-browser.app` 正常。

**版本只认一个来源**：`release.yml` 的「读取 CEF 版本」一步从
`crates/riot-browser/Cargo.lock` 读出 cef 的版本，下载 CEF、装 `bundle-cef-app`、
缓存 key 都按它来；`build-browser.sh` / `build-browser.ps1` 也按同一个版本装
`bundle-cef-app`，并且检查 `CEF_PATH` 里的二进制和它**完全一致**（`cef-dll-sys`
自己只查"不比 crate 新"，旧 CEF 会被它照用）。换成
自编包时，第 5 步的 `VER` 也要和它对齐，不要另写一个版本号。（早先三处各写各的，
0.1.25 的 macOS 包按 151.3.16 编译、带的却是 151.3.18 的 framework。）

## 6. 授权

- H.264、AAC、HEVC 在很多国家受专利保护。分发带这些解码器的二进制，授权责任在
  分发方，也就是 Riot。发版前要有明确结论。
- 包里 `CREDITS.html` 列着第三方许可（Chromium 是 BSD，FFmpeg 是 LGPL），按
  现在的方式随应用一起带上。

## 7. 以后升级

每次升 `cef` crate 都要重编一轮：改 `cef_version`（新分支要重新核对第 2 步），
跑 Build CEF，再改第 5 步里的 `VER`。同一个分支内升小版本可以复用上次的编译
产物（保留 90 天），快很多；换分支就是从零编。
