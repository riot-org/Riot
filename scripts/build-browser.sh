#!/usr/bin/env bash
#
# 构建并打包 riot-browser（CEF 浏览器宿主子进程）。
#
# 为什么要单独一个脚本:
#
# 1. riot-browser 不在主 workspace 里（见根 Cargo.toml 的 exclude），
#    `cargo build --workspace` 碰不到它;
# 2. macOS 上 CEF **必须**从 .app 里启动 —— 资源经 [NSBundle mainBundle]
#    定位，裸二进制会卡在 `icudtl.dat not found in bundle`。所以这里没有
#    "debug 直接跑二进制"的选项，dev 和生产都得打包。
#
# 首次使用前要先把 CEF 二进制拉到本地:
#   cargo run -p export-cef-dir -- --force "$HOME/.local/share/cef"
# 那个命令在 https://github.com/tauri-apps/cef-rs 仓库里。
set -euo pipefail

CRATE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../crates/riot-browser" && pwd)"
CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
OUT="${1:-$CRATE_DIR/target/bundle}"

# cef crate 的版本（riot-browser 的 Cargo.lock）。CEF 二进制和 bundle-cef-app
# 都必须是它，见下面两处。
cef_version="$(awk '/^name = "cef"$/{getline; gsub(/version = |"/, ""); print; exit}' "$CRATE_DIR/Cargo.lock")"
if [[ -z "$cef_version" ]]; then
  echo "没在 $CRATE_DIR/Cargo.lock 里找到 cef 的版本" >&2
  exit 1
fi
# cef-dll-sys 也得是同一版：它才是编 C++ 包装层、找 CEF 的那个。`cargo update
# -p cef --precise` 只动 cef，cef-dll-sys 会留在原来的版本，拿另一版的头文件编。
dll_version="$(awk '/^name = "cef-dll-sys"$/{getline; gsub(/version = |"/, ""); print; exit}' "$CRATE_DIR/Cargo.lock")"
if [[ "$dll_version" != "$cef_version" ]]; then
  echo "Cargo.lock 里 cef 是 ${cef_version}，cef-dll-sys 却是 ${dll_version}：" >&2
  echo "  cd crates/riot-browser && cargo update -p cef-dll-sys --precise $cef_version" >&2
  exit 1
fi

# [约束] CEF_PATH 里的二进制必须**正好**是 cef crate 绑定的那一版。
#
# cef-dll-sys 只检查"不比 crate 新"：升了 crate、本机还是旧 CEF 时它照用不误，
# 拿旧头文件编、带旧 framework 出去，一点报错都没有。这里按版本号卡死；
# 目录不对就让它清楚地失败，而不是编出一个混搭的浏览器。
if [[ -f "$CEF_PATH/archive.json" ]]; then
  want="${cef_version#*+}"
  have="$(sed -nE 's/.*"name": *"cef_binary_([^+"]+).*/\1/p' "$CEF_PATH/archive.json")"
  if [[ "$have" != "$want" ]]; then
    echo "CEF_PATH 里是 CEF ${have}，cef crate 要的是 ${want}：$CEF_PATH" >&2
    echo "换成对应版本：cargo install export-cef-dir --locked --version \"$cef_version\" && export-cef-dir --force \"$CEF_PATH\"" >&2
    exit 1
  fi
fi

# Linux：和 Windows 一样是平铺目录（见 build-browser.ps1），只给 riot-server 用。
#
# CEF 不用手动拉：cef-dll-sys 的 build.rs 按 CEF_PATH 自动下载（minimal
# 包，几百 MB），再把 libcef.so 和资源拷到 target/<profile>/。这里只负责
# 把它们和两个二进制凑进一个目录。
#
# 默认 release：这个包是要上服务器的，debug 版的 riot-browser 本身不大，
# 但 dev 和发版跑同一份产物，"dev 好好的、发版才炸"那类问题就没地方藏。
if [[ "$(uname -s)" == Linux ]]; then
  export CEF_PATH
  profile="${RIOT_BROWSER_BUILD:-release}"
  (cd "$CRATE_DIR" && cargo build --quiet --profile "$profile")
  bin="${CARGO_TARGET_DIR:-$CRATE_DIR/target}/$profile"
  [[ "$profile" == dev ]] && bin="${CARGO_TARGET_DIR:-$CRATE_DIR/target}/debug"

  # [约束] 先删再建，理由同下面 macOS 那段：正在跑的进程映射着旧的
  # libcef.so，原地覆盖会让它在下一次缺页时读到新文件的内容然后崩。
  bundle="$OUT/riot-browser"
  rm -rf "$bundle"
  mkdir -p "$bundle"
  cp "$bin/riot-browser" "$bin/riot-browser-helper" "$bundle/"
  # 分发包的顶层文件 + locales，和 cef-dll-sys 拷的是同一份清单。
  # chrome-sandbox 刻意不带：它要 setuid root 才有用，而浏览器是关着
  # 沙箱跑的（见 src/main.rs 的 no_sandbox）。
  for f in "$bin"/*.so "$bin"/*.so.* "$bin"/*.pak "$bin"/*.bin "$bin"/*.dat "$bin"/*.json; do
    [[ -e "$f" ]] && cp "$f" "$bundle/"
  done
  cp -R "$bin/locales" "$bundle/"
  # CEF 的 Linux 包带完整调试符号：libcef.so 2.4GB，strip 后整个目录
  # 三百多 MB。不 strip 的话发行包和镜像都大七倍，而服务器上没人会去
  # 符号化一个 Chromium 的崩溃栈。
  strip --strip-unneeded "$bundle"/riot-browser "$bundle"/riot-browser-helper "$bundle"/*.so
  echo "打包完成: $bundle"
  exit 0
fi

if [[ ! -d "$CEF_PATH/Chromium Embedded Framework.framework" ]]; then
  echo "找不到 CEF: $CEF_PATH" >&2
  echo "先跑 cef-rs 仓库里的 export-cef-dir，或设 CEF_PATH 指向已有的副本。" >&2
  exit 1
fi

export CEF_PATH
export DYLD_FALLBACK_LIBRARY_PATH="${DYLD_FALLBACK_LIBRARY_PATH:-}:$CEF_PATH:$CEF_PATH/Chromium Embedded Framework.framework/Libraries"

cd "$CRATE_DIR"

cargo build --quiet

# bundle-cef-app 由 cef crate 提供，知道 macOS 上那五个 helper .app 各自的
# Info.plist 和命名规则 —— 手写这部分是纯粹的重复劳动，而且错了只会在运行时
# 以"renderer 起不来"的形式暴露。
#
# 它是依赖里的 bin，cargo 没法直接 run，只能先装。
#
# [约束] 版本必须和 riot-browser 的 Cargo.lock 里的 cef **完全一致**。
# bundle-cef-app 打进 .app 的 framework 是它自己按版本在 CEF_PATH 里找的
# （先找 CEF_PATH/<它的 CEF 版本>/，找不到用 CEF_PATH 顶层）。版本一飘，打进
# 安装包的 CEF 就和 riot-browser 编译时用的不是同一份 —— 0.1.25 就是这样
# 发出去的：按 151.3.16 编、带的是 151.3.18，而且没有任何报错。
if ! cargo install --list | grep -qxF "cef v$cef_version:"; then
  echo "安装 bundle-cef-app（cef ${cef_version}，首次会编译 CEF 绑定，几分钟）..." >&2
  cargo install cef --version "$cef_version" --bin bundle-cef-app --locked --force
fi

# [约束] 先删掉旧 bundle，不要原地覆盖。
#
# 原地覆盖一个正在被加载的 Mach-O 会把 dyld 卡死:进程停在 _dyld_start，
# 状态 UE（不可中断地退出中），SIGKILL 也收不掉。更糟的是它会传染 ——
# 之后每一次启动这个二进制都卡在同一个地方，表现是"浏览器起不来"，而
# stdout/stderr 一个字都没有（main 都没进）。清掉重建换的是新 inode，
# 老进程各自抱着老文件慢慢死，不影响新的。
rm -rf "$OUT/riot-browser.app"

bundle-cef-app riot-browser \
  --output "$OUT" \
  --identifier "dev.riot.browser" \
  --display-name "Riot Browser"

# 不要在 Dock、启动台和 ⌘-Tab 里露脸。
#
# [约束] 这一步 bundle-cef-app 不管:它只给 CEF 的五个 helper 加了
# LSUIElement，主 bundle 按普通应用打。而这个进程恰恰也没有窗口 ——
# 它是纯离屏渲染的，画面通过 stdio 交给主应用。不加的话 Dock 里会多出一个
# riot-browser 图标，用户只开了 Riot 却看到两个东西，点那个图标还什么都不弹。
#
# 走 plist 而不是运行时改 activation policy:LaunchServices 在进程加载前就
# 读它，图标一次都不会出现；而且这正是 Chromium 自家 helper 用的办法，
# 和 CEF 的兼容性有现成的证据。
plutil -replace LSUIElement -bool true \
  "$OUT/riot-browser.app/Contents/Info.plist"

echo "打包完成: $OUT/riot-browser.app"
