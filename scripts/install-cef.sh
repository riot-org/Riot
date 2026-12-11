#!/usr/bin/env bash
#
# 把一个 CEF minimal 包装进 CEF_PATH，布局和 cef-dll-sys / export-cef-dir 下载
# 解出来的一样。用来装**自己编的**带专有编解码器（H.264 / AAC）的 CEF —— 官方
# 包不带，见 docs/CEF_CODECS.md。
#
#   scripts/install-cef.sh <包的地址或本地路径> [CEF_PATH]
#
# - 地址：https://…/cef_binary_<版本>_<平台>_minimal.tar.bz2。同目录下的
#   `.sha256` 会一起下下来校验（BoCEFwPC / dray-cef 的发布都带）。
# - 本地路径：同名的 `.sha256` 在旁边就校验，不在就跳过（自己刚编出来的包）。
# - CEF_PATH 默认取环境变量，再默认 ~/.local/share/cef（和 build-browser.sh 一致）。
#
# [约束] 包的 CEF 版本必须和 crates/riot-browser/Cargo.lock 里 cef 绑定的
# **完全一致**，不一致直接失败。cef-dll-sys 只查"不比 crate 新"，装错了它照用，
# 编出来的浏览器混着两个版本也不报错（见 build-browser.sh 同一条检查）。
set -euo pipefail

SRC="${1:?用法: scripts/install-cef.sh <包的地址或本地路径> [CEF_PATH]}"
CEF_PATH="${2:-${CEF_PATH:-$HOME/.local/share/cef}}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

file="$(basename "${SRC%%\?*}")"
name="${file%.tar.bz2}"
if [[ "$name" == "$file" || "$name" != cef_binary_*_minimal ]]; then
  echo "不认识的包名：${file}（要的是 cef_binary_<版本>_<平台>_minimal.tar.bz2）" >&2
  exit 1
fi

# 版本：包名里 cef_binary_ 之后、第一个 + 之前；crate 版本里 + 之后那段。
have="${name#cef_binary_}"
have="${have%%+*}"
crate="$(awk '/^name = "cef"$/{getline; gsub(/version = |"/, ""); print; exit}' "$ROOT/crates/riot-browser/Cargo.lock")"
want="${crate#*+}"
if [[ -z "$crate" ]]; then
  echo "没在 crates/riot-browser/Cargo.lock 里找到 cef 的版本" >&2
  exit 1
fi
if [[ "$have" != "$want" ]]; then
  echo "包是 CEF ${have}，cef crate（${crate}）要的是 $want" >&2
  exit 1
fi

# 平台决定布局：Windows / Linux 的 Resources/ 也要摊到顶层，macOS 的在
# framework 里。
case "$name" in
  *_macosarm64_* | *_macosx64_*) os=macos ;;
  *_windows64_* | *_windowsarm64_*) os=windows ;;
  *_linux64_* | *_linuxarm64_*) os=linux ;;
  *)
    echo "包名里看不出平台：$name" >&2
    exit 1
    ;;
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

if [[ "$SRC" == http://* || "$SRC" == https://* ]]; then
  echo "下载 $file ..." >&2
  curl -fL --retry 3 -o "$work/$file" "$SRC"
  curl -fL --retry 3 -o "$work/$file.sha256" "$SRC.sha256"
else
  cp "$SRC" "$work/$file"
  [[ -f "$SRC.sha256" ]] && cp "$SRC.sha256" "$work/$file.sha256"
fi

if [[ -f "$work/$file.sha256" ]]; then
  # .sha256 里可能只有哈希，也可能是"哈希  文件名"；只比哈希。
  expected="$(awk '{print $1; exit}' "$work/$file.sha256")"
  if command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$work/$file" | awk '{print $1}')"
  else
    actual="$(sha256sum "$work/$file" | awk '{print $1}')"
  fi
  if [[ "$expected" != "$actual" ]]; then
    echo "校验和对不上：期望 ${expected}，实际 $actual" >&2
    exit 1
  fi
  echo "校验和通过" >&2
else
  echo "没有 .sha256，跳过校验" >&2
fi

tar -xjf "$work/$file" -C "$work"
src="$work/$name"
[[ -d "$src/Release" ]] || { echo "包里没有 Release/：$name" >&2; exit 1; }

# 先在旁边拼好，再整个换上去：中途失败不会留下半个 CEF_PATH。
stage="$work/stage"
mkdir -p "$stage"
mv "$src/Release/"* "$stage/"
if [[ "$os" != macos ]]; then
  mv "$src/Resources/"* "$stage/"
fi
for f in CMakeLists.txt cmake include libcef_dll CREDITS.html; do
  mv "$src/$f" "$stage/"
done
# [约束] 全部改成属主可写。有的自编包里带着只读文件（dray-cef 158 的
# gpu_shader_cache.bin 是 0444）：打包时它被原样拷进 riot-browser.app，tauri-build
# 第二次往 target/ 里拷资源时覆盖不了它，`pnpm tauri dev` 直接报
# Permission denied。
chmod -R u+w "$stage"
printf '{\n  "type": "minimal",\n  "name": "%s",\n  "sha1": ""\n}\n' "$file" > "$stage/archive.json"

rm -rf "$CEF_PATH"
mkdir -p "$(dirname "$CEF_PATH")"
mv "$stage" "$CEF_PATH"
echo "装好了：CEF ${have}（${os}）→ $CEF_PATH" >&2
