<div align="center">
  <img src="assets/riot-logo.png" width="96" alt="Riot" />

# Riot

**强大好用的 Harness。** 接任意模型，在自己机器上写代码、操网页、跑任务。源码公开，Rust 内核，本机执行。

中文 · [English](README.en.md)

[下载](https://github.com/riot-org/Riot/releases/latest) ·
[功能](#功能) ·
[服务器部署](#linux-服务器部署) ·
[开发](#开发)

[![Release](https://img.shields.io/github/v/release/riot-org/Riot?display_name=tag)](https://github.com/riot-org/Riot/releases/latest)
[![License](https://img.shields.io/badge/license-PolyForm%20NC-4B8BBE)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey)](#下载)
</div>

---

![alt text](assets/README/workspace-preview.png)

## 功能

**强大好用的 Harness。** 接任意模型，在自己机器上写代码、操网页、跑任务。

可接入 Claude、GPT、DeepSeek、GLM、Kimi、Qwen、Ollama。Rust 内核，本机执行，自带浏览器与沙箱；数据不经第三方中转。

### 稳在 Rust 内核，顺在完整工作流

- **Rust 独立内核与上下文可控**：自动压缩、费用透明，断线续跑且不崩界面。
- **多模型原生适配**：兼容 Anthropic / OpenAI / Ollama，中途换模型不丢现场。
- **LSP 闭环与 Worktree 回退**：复用本机语言服务当场修报错，随时分叉或回退文件。
- **Plan 规划与人工接管**：大改动先审方案再动手，关键分叉挂起等你拍板。
- **GitHub PR 与项目记忆**：开 PR、追 CI、回 Review 先给草稿，按仓库记住规范。
- **CLI 与扩展生态**：`riot exec` 接脚本和 CI，原生支持 MCP、Skills、插件与 Hooks。见[命令行](#命令行riot-exec)。

### 桌面与服务器延伸能力

- **本地小应用**：把回答里的交互组件存成长期工具。点一下存进应用库，随时一句话继续迭代或一键撤销。
- **内置浏览器**：自带 Chromium，页面操作全程可见。侧边栏实时看页面，直接点选 DOM 元素附进对话修改。
- **多 Agent 协作**：把大任务拆给后台子 Agent 并行跑。检索、分析与实现拆分并行推进，结果自动汇总回当前会话。
- **远程连接**：用手机或另一台设备的浏览器续接桌面会话。对话、终端与页面实时同步。
- **Linux 服务器部署**：Docker 无界面运行，合上电脑继续干活。x86_64 / arm64 容器长期驻留，随时通过隧道打开界面介入。见[服务器部署](#linux-服务器部署)。
- **定时任务**：按计划自动执行，错过会补跑。按日、工作日或延时定时跑任务，休眠错过唤醒后自动补齐。
- **本地文档处理**：直接生成和修改 Word、Excel、PPT 与 PDF。办公文档读写、公式重算与版式检查全部在本机完成。
- **安全测试**：内置 Web 安全测试工具与严重度报告。支持宿主 HTTP 重放、请求改包、爬取、Fuzz、接口清单与密钥扫描。

### 安全

在自己机器上跑命令，先把边界划清楚。

- **数据直连模型，无第三方中转**：文件读写与命令执行都在本机完成；使用远程模型时，仅把当前任务所需上下文发给你自己配置的模型服务。
- **三平台系统级命令沙箱**：macOS 和 Linux 默认开启沙箱，限制 Agent 运行的命令只能写入项目目录；Windows 可在设置里一键安装系统沙箱。
- **陌生仓库先确认再加载**：克隆来的陌生项目，其自带的 hooks、技能和自定义命令在你点「信任此项目」之前不会加载，避免打开目录就执行任意代码。
- **三档权限，沙箱兜底**：每次询问、自动、全部放行按任务切换。「自动」模式只在命令沙箱生效时才直接执行命令，没有沙箱保护照常弹窗问你。
- **小应用声明式权限隔离**：保存的应用跑在隔离沙箱页中，可访问域名和后台服务能力都写在声明里；导入他人分享的应用必须先过权限确认页。
- **无头模式默认拒绝越权**：通过 `riot exec` 在脚本或 CI 里无人值守运行时，本该由人确认的操作一律拒绝并告知模型，退出前在 stderr 列出所有被拒项。

## 下载

| 系统                           | 安装包                                                                                     |
| ------------------------------ | ------------------------------------------------------------------------------------------ |
| macOS（Apple Silicon）         | [`Riot_*_aarch64.dmg`](https://github.com/riot-org/Riot/releases/latest)。已完成 Apple 签名公证，拖进「应用程序」，填上模型 API Key 即可使用。只支持 Apple Silicon（M1 及之后），Intel Mac 无法运行 |
| Windows 10 / 11（x64）         | [`Riot_*_x64-setup.exe`](https://github.com/riot-org/Riot/releases/latest)，运行安装程序，填上模型 API Key 即可使用                                                 |
| Linux 服务器（x86_64 / arm64） | 没有桌面版。`docker pull ghcr.io/riot-org/riot-server:latest`，见[服务器部署](#linux-服务器部署)                                                                     |

首次运行如被 SmartScreen 拦下，点「更多信息 → 仍要运行」。

## Linux 服务器部署

无界面版 `riot-server` 跑在服务器上，用浏览器访问，界面和桌面版一样。镜像支持 x86_64 和 arm64。

**1. 启动容器**

```bash
docker run -d --name riot --restart unless-stopped \
  -p 127.0.0.1:7823:7823 \
  -v riot-home:/home/riot \
  --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
  ghcr.io/riot-org/riot-server:latest
```

| 参数                          | 说明                                                                                |
| ----------------------------- | ----------------------------------------------------------------------------------- |
| `-p 127.0.0.1:7823:7823`      | 只映射到本机回环。网页版不带 TLS，别直接暴露到公网                                  |
| `-v riot-home:/home/riot`     | 配置、API Key、会话和项目文件都在这里，升级、重建容器不丢                           |
| `--security-opt …=unconfined` | 给命令沙箱（bubblewrap）建 user namespace 用。不加也能跑，但 agent 执行的命令不隔离 |
| `--restart unless-stopped`    | 服务器重启后自动拉起                                                                |

**2. 拿登录地址**

```bash
docker exec riot riot-server token --listen 127.0.0.1:7823
```

输出形如 `http://127.0.0.1:7823/#token=…`，令牌只在第一次运行时生成，之后每次打印的都是同一个。浏览器打开后，在设置里填模型 API Key 就能用。令牌泄露了就加 `--rotate` 换一枚：旧链接马上不能再登录，已经打开的页面断线重连后也会失效。

**3. 从别的机器访问**

端口只听服务器本机，外面要经隧道或反向代理进来：

- **SSH 隧道**（最省事）：在自己电脑上运行 `ssh -N -L 7823:127.0.0.1:7823 user@服务器`，然后打开上面的登录地址。
- **反向代理**（nginx / Caddy / Tailscale Serve 等，带 HTTPS）：代理到 `127.0.0.1:7823`，并开启 WebSocket 转发。启动容器时加上 `-e RIOT_REMOTE_ALLOWED_ORIGINS=https://riot.example.com`，否则 WebSocket 握手会因为来源不匹配被拒。登录地址把 `http://127.0.0.1:7823` 换成你的域名。

**环境变量**

| 变量                          | 默认                  | 说明                                                           |
| ----------------------------- | --------------------- | -------------------------------------------------------------- |
| `RIOT_LISTEN`                 | 容器内 `0.0.0.0:7823` | 监听地址，等同 `--listen`                                      |
| `RIOT_REMOTE_ALLOWED_ORIGINS` | 空                    | 反向代理的外部地址，多个用逗号分隔                             |
| `RIOT_LOG`                    | `info`                | 日志级别，如 `debug`、`riot=debug`。用 `docker logs riot` 查看 |
| `RIOT_WEB_DIR`                | 镜像自带              | 网页前端目录，等同 `--web-dir`，自己改前端时才用               |

**升级**

```bash
docker pull ghcr.io/riot-org/riot-server:latest
docker rm -f riot
```

然后用第 1 步的命令重新启动。数据在 `riot-home` 卷里，登录链接不变。

镜像里只有基本命令行工具。agent 要用 node、python、编译器这类运行时，就基于这个镜像再写一层 `FROM` 装上。自己构建镜像、不用 Docker 的 systemd 部署，以及原理说明，见 [REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md#9-无界面宿主riot-server)。

## 命令行（`riot exec`）

不开界面跑一个任务，跑完退出。和桌面版同一个内核、同一份模型配置。

- 桌面版：在「设置 → 通用 → 运行环境」里点「安装」命令行工具，之后终端里就能用 `riot exec`。它是一个很小的控制台程序，转给桌面主程序执行 —— 终端会等它跑完，退出码、管道、Ctrl-C 都和普通命令一样（Windows 上也是）。
- 服务器 / Docker：`riot-server exec`，参数完全相同。

```bash
riot exec "修复 issue #42 并跑测试"
git diff | riot exec --mode plan "审查这个改动，只指出 bug"
riot exec --json "..." > events.jsonl
```

- 权限三档和桌面版一样，用 `--mode` 选：`ask`（每次询问）、`auto`（自动，默认）、`full`（全部放行），另有 `plan`（只调研写计划，不改东西）。默认的 `auto` 下改文件、沙箱里的命令直接做；危险操作、没有沙箱时会改东西的命令本该问人 —— 这里没人可问，一律拒绝并告诉模型"没有人在场"，退出前在 stderr 列出被拒的操作。一次性环境里什么都不拦用 `--mode full`。旧名字 `default` / `bypass` / `accept-edits` / `unattended` 照收，按行为对到三档上（`bypass` 是 `auto`，`unattended` 是 `full`）。
- 项目自带的 hooks / 技能 / 命令默认不加载（没被信任），加 `--trust` 只对这一次运行信任它。
- stdout 只有最终回答（`--json` 时是一行一个事件），过程写 stderr。
- 退出码：0 完成，1 出错，2 参数错误，3 停下来等人，124 超时，130 被中断。
- 会话存在配置目录下的 `exec-sessions/`，和桌面版的会话分开。

**在 CI 里用**：CI 机器上没有配置好的应用，用参数临时定义服务方。不写盘，key 从环境变量读：

```bash
riot-server exec --protocol anthropic --model claude-sonnet-5-5 \
  --api-key-env ANTHROPIC_API_KEY --trust --mode auto "修复失败的测试"
```

`--protocol` 是 `anthropic` 或 `openai`（OpenAI 兼容的服务，如 DeepSeek，再加 `--base-url https://api.deepseek.com`）。GitHub Actions 里可以直接用 `ghcr.io/riot-org/riot-server` 镜像跑这条命令。

## 开发

需要 Rust 1.88+、Node.js 22、pnpm 10。

```bash
git clone https://github.com/riot-org/Riot.git
cd Riot
pnpm install
pnpm tauri dev
```

测试、打包和发版见 [DEVELOPMENT.md](docs/DEVELOPMENT.md)，架构见 [ARCHITECTURE.md](docs/ARCHITECTURE.md)。

效果评测：`python3 evals/run.py` 用 `riot exec` 跑 `evals/tasks/` 下的任务，按隐藏的验收测试判对错，输出通过率、耗时和 token 用量（`-- --model xxx` 换模型对比）。见 [evals/run.py](evals/run.py)。

## 许可

[PolyForm Noncommercial 1.0.0](LICENSE)：源码公开，个人与非营利用途免费，商业使用需另行授权。它不是 OSI 定义的开源许可证。
