#!/usr/bin/env python3
"""给一份 GitHub Release 生成应用内更新的清单（latest.json）并挂上去。

应用里的 updater（src-tauri/src/update.rs）读的是
  https://github.com/<repo>/releases/latest/download/latest.json
里面按平台列着更新包的地址和签名。这个脚本从 Release 已有的资产拼出它：
打包那一步（tauri-action）已经把更新包和 `.sig` 签名文件传上去了，这里只是
把签名读出来、配上地址。

为什么不用 tauri-action 自带的 uploadUpdaterJson：
- 它写进清单的是 api.github.com 的资产地址，下载要过 API 的匿名限流
  （每个 IP 每小时 60 次）；这里写的是 releases/download/<tag>/<文件名>，
  不限流，Release 从草稿转正之后地址也不变。
- macOS 和 Windows 两个打包 job 各自「读旧清单 → 合并 → 删旧的 → 传新的」，
  撞在一起时后写的会把先写的那个平台盖掉。这里等两边都传完再统一出一份。

用法（CI，见 .github/workflows/release.yml）：
  scripts/updater-manifest.py --repo riot-org/Riot --release-id 123 \\
      --tag Riot_0.1.25 --version 0.1.25 \\
      --require darwin-aarch64 --require windows-x86_64

本地试形状（不碰 GitHub，资产从目录里读，结果打到标准输出）：
  scripts/updater-manifest.py --repo riot-org/Riot --tag Riot_0.1.25 \\
      --version 0.1.25 --assets-dir /path/to/dir
"""

from __future__ import annotations

import argparse
import datetime
import json
import pathlib
import re
import subprocess
import sys
import tempfile
import urllib.parse

MANIFEST = "latest.json"

# 更新包的签名文件 → (系统, 架构表, 安装器)。名字是 tauri-action 按 Tauri CLI 的
# 产物名传上去的：Riot_0.1.25_aarch64.app.tar.gz.sig、Riot_0.1.25_x64-setup.exe.sig。
_MAC = re.compile(r"_(aarch64|x64|x86_64|universal)\.app\.tar\.gz\.sig$")
_WIN = re.compile(r"_(x64|x86|arm64)-setup\.exe\.sig$")
_MAC_ARCH = {
    "aarch64": ["aarch64"],
    "x64": ["x86_64"],
    "x86_64": ["x86_64"],
    "universal": ["aarch64", "x86_64"],
}
_WIN_ARCH = {"x64": ["x86_64"], "x86": ["i686"], "arm64": ["aarch64"]}


def targets_of(sig_name: str) -> list[str]:
    """一个签名文件对应清单里的哪些键。不是更新包的签名就回空表。

    每个平台写两个键：updater 先找 `{os}-{arch}-{installer}`，找不到再找
    `{os}-{arch}`。两个都给，哪种查法都中。
    """
    if m := _MAC.search(sig_name):
        os_, archs, installer = "darwin", _MAC_ARCH[m.group(1)], "app"
    elif m := _WIN.search(sig_name):
        os_, archs, installer = "windows", _WIN_ARCH[m.group(1)], "nsis"
    else:
        return []
    out = []
    for arch in archs:
        out += [f"{os_}-{arch}", f"{os_}-{arch}-{installer}"]
    return out


def build_manifest(
    *,
    repo: str,
    tag: str,
    version: str,
    names: list[str],
    read_sig,
    pub_date: str,
    require: list[str],
) -> dict:
    """从资产名和签名内容拼清单。`read_sig(name)` 回那个 `.sig` 资产的文本。"""
    present = set(names)
    platforms: dict[str, dict[str, str]] = {}
    for sig_name in sorted(names):
        targets = targets_of(sig_name)
        if not targets:
            continue
        bundle = sig_name[: -len(".sig")]
        if bundle not in present:
            # 只有签名、没有包：清单里写了也下不到，装的人看到的是一次失败的更新。
            raise SystemExit(f"签名 {sig_name} 对应的更新包 {bundle} 不在 Release 资产里")
        signature = read_sig(sig_name).strip()
        if not signature:
            raise SystemExit(f"签名文件 {sig_name} 是空的")
        entry = {
            "signature": signature,
            "url": f"https://github.com/{repo}/releases/download/"
            f"{urllib.parse.quote(tag)}/{urllib.parse.quote(bundle)}",
        }
        for target in targets:
            if target in platforms:
                raise SystemExit(f"{target} 有不止一个更新包（又来了一个 {bundle}）")
            platforms[target] = entry
    missing = [t for t in require if t not in platforms]
    if missing:
        raise SystemExit(
            f"清单里缺平台：{', '.join(missing)}。"
            f"Release 上现有的资产：{', '.join(sorted(names)) or '（空）'}"
        )
    if not platforms:
        raise SystemExit("Release 上一个更新包的签名都没有（*.app.tar.gz.sig / *-setup.exe.sig）")
    return {
        "version": version,
        # 更新说明应用里不从这儿读（走 Release API，见 update.rs 的 check），留空。
        "notes": "",
        "pub_date": pub_date,
        "platforms": dict(sorted(platforms.items())),
    }


def gh(*args: str) -> str:
    """跑一条 gh 命令，回它的标准输出。失败时把 gh 自己的报错原样带出来。"""
    r = subprocess.run(["gh", *args], text=True, capture_output=True)
    if r.returncode != 0:
        raise SystemExit(f"gh {' '.join(args[:3])} … 失败（{r.returncode}）：{r.stderr.strip()}")
    return r.stdout


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--repo", required=True, help="owner/name")
    ap.add_argument("--tag", required=True, help="Release 的 tag，如 Riot_0.1.25")
    ap.add_argument("--version", required=True, help="不带前缀的版本号，如 0.1.25")
    ap.add_argument("--release-id", help="Release 的数字 id（草稿按 tag 查不到，所以要 id）")
    ap.add_argument("--assets-dir", help="本地试形状：从这个目录读资产，不碰 GitHub")
    ap.add_argument("--require", action="append", default=[], help="必须出现的平台键，可重复")
    ap.add_argument("--pub-date", help="RFC 3339 时间；默认是现在（UTC）")
    args = ap.parse_args()

    pub_date = args.pub_date or datetime.datetime.now(datetime.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )

    if args.assets_dir:
        root = pathlib.Path(args.assets_dir)
        names = sorted(p.name for p in root.iterdir() if p.is_file())
        manifest = build_manifest(
            repo=args.repo,
            tag=args.tag,
            version=args.version,
            names=names,
            read_sig=lambda n: (root / n).read_text(encoding="utf-8"),
            pub_date=pub_date,
            require=args.require,
        )
        print(json.dumps(manifest, indent=2, ensure_ascii=False))
        return 0

    if not args.release_id:
        ap.error("要么给 --release-id（真的去 GitHub 上生成），要么给 --assets-dir（本地试）")

    base = f"repos/{args.repo}/releases"
    # 一行一个资产。不直接解整段输出：翻页时 gh 是把每页的数组首尾相接吐出来的，
    # 拼在一起不是合法 JSON。
    listing = gh(
        "api",
        "--paginate",
        f"{base}/{args.release_id}/assets?per_page=100",
        "--jq",
        ".[] | {name, id}",
    )
    ids = {a["name"]: a["id"] for a in map(json.loads, listing.splitlines()) if a}

    def read_sig(name: str) -> str:
        return gh("api", "-H", "Accept: application/octet-stream", f"{base}/assets/{ids[name]}")

    manifest = build_manifest(
        repo=args.repo,
        tag=args.tag,
        version=args.version,
        names=[n for n in ids if n != MANIFEST],
        read_sig=read_sig,
        pub_date=pub_date,
        require=args.require,
    )
    body = json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"
    # 标准输出只有清单本身（CI 日志里能直接看、也能重定向成文件），其余走 stderr。
    print(body, end="", flush=True)

    # 重跑时旧的那份先删：同名资产传不上去。
    if MANIFEST in ids:
        gh("api", "--method", "DELETE", f"{base}/assets/{ids[MANIFEST]}")
    with tempfile.NamedTemporaryFile("w", suffix=".json", encoding="utf-8") as f:
        f.write(body)
        f.flush()
        gh(
            "api",
            "--method",
            "POST",
            "-H",
            "Content-Type: application/json",
            f"https://uploads.github.com/{base}/{args.release_id}/assets?name={MANIFEST}",
            "--input",
            f.name,
            "--jq",
            ".name",
        )
    print(f"已挂上 {MANIFEST}：{', '.join(manifest['platforms'])}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
