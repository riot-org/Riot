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

Riot 现在用 `cef` crate 151.3（`crates/riot-browser/Cargo.toml`），二进制是
`cef_binary_151.3.16+gbe1e15d+chromium-151.0.7922.109`。

**注意：CEF 的分支页把 151（分支 7922）列在「Legacy Release Branches
(Unsupported)」里**，写明"不支持构建旧分支"，并且这个分支已经不再收安全修复。
所以有两条路：

| | A. 原样编 151.3.16 | B. 顺手升到受支持的版本 |
|---|---|---|
| Rust 侧 | 不用改 | `cef` crate 升到对应版本（如 158.x），可能要改代码 |
| 构建风险 | 旧分支，官方不保证能编过（可试 `DEPOT_TOOLS_UPDATE=0`） | dray-cef 已经编过 158，有现成参照 |
| 安全 | 停在不再修补的 Chromium 151 | 回到受支持的分支 |

建议走 **B**：反正要编一轮一天多的 CEF，不如同时把内核升到受支持的版本。下面
的步骤两条路通用，只是版本号和构建要求不同。

## 1. 复刻并配置仓库

1. 在我们的 GitHub 组织下复刻 BoCEFwPC，保持**公开**（公开仓库用 GitHub 官方
   runner 不收费；一次从零构建是几十个机器小时）。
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
  `151.3.16+gbe1e15d+chromium-151.0.7922.109`。
- **构建环境**（CEF 分支页）：
  - 151（分支 7922）：macOS 要 Xcode 26.0（26.0 base SDK）；Windows 要
    VS2022 17.13.4 + Windows SDK 10.0.26100.7705。
  - 158（分支 8127）：macOS 要 Xcode 27.0；dray-cef 把 macOS runner 从
    `macos-26` 换成了 `xcode-27`。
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
| `platforms` | `macosarm64,windows64`（Riot 只发这两个桌面平台；服务器镜像要 Linux 的话加 `linux64,linuxarm64`） |
| `cef_version` | 目标版本，例如 `151.3.16+gbe1e15d+chromium-151.0.7922.109` |
| `variables` | `XCODE_VERSION=26.0`（151）或 `XCODE_VERSION=27.0`（158） |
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

`cef-dll-sys` 的规则（`build.rs`）：`CEF_PATH` 目录存在、并且里面有
`archive.json`，就直接用这个目录，不再去下载。`archive.json` 里记着的版本不能比
crate 绑定的版本新。所以只要把我们的包按 `export-cef-dir` 的布局解到
`CEF_PATH`，再写一个 `archive.json` 就行，Rust 代码不用动。

布局（同 `download-cef` 的 `extract_target_archive`）：`Release/` 里的内容放到
顶层；Windows / Linux 还要把 `Resources/` 里的内容也放到顶层；另外搬
`CMakeLists.txt`、`cmake/`、`include/`、`libcef_dll/`、`CREDITS.html`。

macOS 上的示例（替换 `release.yml` 里「拉取 CEF」那一步的 `export-cef-dir`；
本地开发同样适用）：

```bash
set -euo pipefail
VER="151.3.16+gbe1e15d+chromium-151.0.7922.109"   # 和 cef crate 对齐
PLAT="macosarm64"
NAME="cef_binary_${VER}_${PLAT}_minimal"
URL="https://github.com/<我们的组织>/<仓库>/releases/download/${VER}/${NAME}.tar.bz2"

tmp="$(mktemp -d)"
curl -fL -o "$tmp/$NAME.tar.bz2" "$URL"
curl -fL -o "$tmp/$NAME.tar.bz2.sha256" "$URL.sha256"
(cd "$tmp" && shasum -a 256 -c "$NAME.tar.bz2.sha256")
tar -xjf "$tmp/$NAME.tar.bz2" -C "$tmp"

rm -rf "$CEF_PATH" && mkdir -p "$CEF_PATH"
src="$tmp/$NAME"
mv "$src/Release/"* "$CEF_PATH/"
# Windows / Linux 还要：mv "$src/Resources/"* "$CEF_PATH/"
mv "$src/CMakeLists.txt" "$src/cmake" "$src/include" "$src/libcef_dll" "$src/CREDITS.html" "$CEF_PATH/"
printf '{"type":"minimal","name":"%s.tar.bz2","sha1":""}\n' "$NAME" > "$CEF_PATH/archive.json"
rm -rf "$tmp"
```

Windows 那边（`build-browser.ps1` 靠 `cef-dll-sys` 自动下载）也一样：在构建
之前，按同样的布局把包解到 `CEF_PATH`。`release.yml` 里 CEF 缓存的 key
（`cef-<os>-<arch>-151.3`）要带上"自编包"的标记，免得命中旧的官方包缓存。

**版本只认一个来源**：`release.yml` 的「读取 CEF 版本」一步从
`crates/riot-browser/Cargo.lock` 读出 cef 的版本，下载 CEF、装 `bundle-cef-app`、
缓存 key 都按它来；`build-browser.sh` 也按同一个版本装 `bundle-cef-app`。换成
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
