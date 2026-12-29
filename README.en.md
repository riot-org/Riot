<div align="center">
  <img src="assets/riot-logo.png" width="96" alt="Riot" />

# Riot

**A powerful, easy-to-use harness.** Connect any model to code, browse, and run tasks on your own machine. Source-available. Rust core. Local execution.

[中文](README.md) · English

[Download](https://github.com/riot-org/Riot/releases/latest) ·
[Features](#features) ·
[Server](#linux-server) ·
[Development](#development)

[![Release](https://img.shields.io/github/v/release/riot-org/Riot?display_name=tag)](https://github.com/riot-org/Riot/releases/latest)
[![License](https://img.shields.io/badge/license-PolyForm%20NC-4B8BBE)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey)](#download)
</div>

---

![alt text](assets/README/workspace-preview.png)

## Features

**A powerful, easy-to-use harness.** Connect any model to code, browse, and run tasks on your own machine.

Works with Claude, GPT, DeepSeek, GLM, Kimi, Qwen, and Ollama. Rust core, local execution, built-in browser and sandbox. No third-party relay.

### Solid Rust core, built for real workflows

- **Rust kernel & context control**: Auto-compacts near limits, tracks cost, reconnects cleanly, and isolates crashes.
- **Multi-model adapters**: Anthropic, OpenAI, and Ollama supported. Switch models mid-session without losing context.
- **LSP loop & worktree rewind**: Uses local language servers to catch errors immediately, with branching worktrees and file rewind.
- **Plan mode & handoffs**: Inspect code and review a plan before edits. Pause on decisions until you pick an option.
- **GitHub PRs & project memory**: Open PRs, fix CI, draft review replies with `gh`, and keep per-repo conventions automatically.
- **CLI & full extensibility**: Run headless jobs in scripts or CI with `riot exec`, plus MCP, skills, plugins, and hooks. See [Command line](#command-line-riot-exec).

### Beyond the editor

- **Local apps**: Save generated widgets as reusable tools. Pin chat widgets to your library, iterate in chat, or undo in one click.
- **Built-in browser**: Embedded Chromium with element picking. Watch Chromium live in the side panel and click elements to attach DOM context.
- **Multi-agent**: Fan out subtasks to background sub-agents. Split search, logs, and coding across background sub-agents into one workspace.
- **Remote access**: Continue a desktop session from another browser. Connect from any phone or laptop with live chat, terminal, and browser sync.
- **Linux server deploy**: Headless Docker image for 24/7 runs. Run x86_64 / arm64 containers on your server and tune in over an SSH tunnel. See [Server](#linux-server).
- **Scheduled tasks**: Run recurring or delayed jobs automatically. Run jobs daily, weekdays, or delayed, with automatic catch-up after sleep.
- **Local documents**: Create and edit Word, Excel, PowerPoint, and PDF. Generate or edit office files with local formula eval and layout checks.
- **Security testing**: Built-in web security tools with severity reports. Host-side HTTP replay, request rewriting, crawling, fuzzing, endpoint inventory, and secret scanning.

### Security

Local execution, with clear boundaries.

- **Direct to your model provider**: Tools run locally on your machine. When using a remote model, only the context needed for the task is sent to the API provider you configured.
- **OS-level command sandbox**: On by default on macOS and Linux, restricting agent commands to write only inside the project directory. On Windows, install the OS sandbox once in Settings.
- **Project trust gate**: Hooks, skills, and commands bundled in a cloned repository do not load until you click Trust, preventing untrusted repos from running code on open.
- **Three permission modes**: Pick Ask every time, Auto, or Allow all per task. Auto runs commands directly only when the sandbox is active; without it, Riot still prompts.
- **Sandboxed local apps**: Saved apps run in a sandboxed page with allowed domains and background services declared up front. Imported apps require reviewing that manifest before opening.
- **Fail-safe headless CI**: When `riot exec` runs unattended in scripts or CI, any action that would require approval is denied, reported back to the model, and summarized on stderr before exit.

## Download

| System                        | Package                                                                                          |
| ----------------------------- | ------------------------------------------------------------------------------------------------ |
| macOS (Apple Silicon)         | [`Riot_*_aarch64.dmg`](https://github.com/riot-org/Riot/releases/latest). Signed and notarized for macOS. Drag into Applications and add a model API key. Apple Silicon only (M1 and later); it does not run on Intel Macs |
| Windows 10 / 11 (x64)         | [`Riot_*_x64-setup.exe`](https://github.com/riot-org/Riot/releases/latest). Run the installer, then add a model API key in Settings                                                                            |
| Linux server (x86_64 / arm64) | No desktop build. `docker pull ghcr.io/riot-org/riot-server:latest`, see [Server](#linux-server)                                                                                                               |

If SmartScreen blocks the first run, click More info → Run anyway.

## Linux server

Headless `riot-server` runs on a server. Open it in a browser; the UI matches the desktop app. The image supports x86_64 and arm64.

**1. Start the container**

```bash
docker run -d --name riot --restart unless-stopped \
  -p 127.0.0.1:7823:7823 \
  -v riot-home:/home/riot \
  --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
  ghcr.io/riot-org/riot-server:latest
```

| Flag                          | What it does                                                                                                                                  |
| ----------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `-p 127.0.0.1:7823:7823`      | Bind to loopback only. The web UI has no TLS; do not expose it on the public internet                                                         |
| `-v riot-home:/home/riot`     | Config, API keys, sessions, and project files live here. They survive upgrades and container rebuilds                                         |
| `--security-opt …=unconfined` | Lets the command sandbox (bubblewrap) create a user namespace. The server still runs without it, but commands the agent runs are not isolated |
| `--restart unless-stopped`    | Start again after the host reboots                                                                                                            |

**2. Get the login URL**

```bash
docker exec riot riot-server token --listen 127.0.0.1:7823
```

The output looks like `http://127.0.0.1:7823/#token=…`. The token is created on first run and printed unchanged after that. Open it in a browser and add a model API key in Settings. If the token leaks, pass `--rotate` to issue a new one: the old link stops working immediately, and pages already open fail after they reconnect.

**3. Reach it from another machine**

The port listens only on the server itself. Use a tunnel or a reverse proxy:

- **SSH tunnel** (simplest): on your computer run `ssh -N -L 7823:127.0.0.1:7823 user@server`, then open the login URL above.
- **Reverse proxy** (nginx, Caddy, Tailscale Serve, and similar, with HTTPS): proxy to `127.0.0.1:7823` and forward WebSockets. When starting the container, add `-e RIOT_REMOTE_ALLOWED_ORIGINS=https://riot.example.com`, or the WebSocket handshake is rejected because the origin does not match. In the login URL, replace `http://127.0.0.1:7823` with your domain.

**Environment variables**

| Variable                      | Default                             | What it does                                                                           |
| ----------------------------- | ----------------------------------- | -------------------------------------------------------------------------------------- |
| `RIOT_LISTEN`                 | `0.0.0.0:7823` inside the container | Listen address, same as `--listen`                                                     |
| `RIOT_REMOTE_ALLOWED_ORIGINS` | empty                               | External addresses of the reverse proxy, comma-separated                               |
| `RIOT_LOG`                    | `info`                              | Log level, such as `debug` or `riot=debug`. Read with `docker logs riot`               |
| `RIOT_WEB_DIR`                | bundled in the image                | Web frontend directory, same as `--web-dir`. Only needed when you replace the frontend |

**Upgrade**

```bash
docker pull ghcr.io/riot-org/riot-server:latest
docker rm -f riot
```

Start it again with the command in step 1. Data stays in the `riot-home` volume, and the login link stays the same.

The image only has basic command-line tools. If the agent needs Node, Python, or a compiler, write another image `FROM` this one and install them. Building your own image, a systemd deploy without Docker, and how it works are in [REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md#9-无界面宿主riot-server).

## Command line (`riot exec`)

Run one task without a UI and exit. Same kernel and model settings as the app.

- Desktop: click Install for the command line tool in Settings → General → Environment, then use `riot exec` in a terminal. It's a small console program that hands the task to the app, so terminals wait for it and exit codes, pipes, and Ctrl-C behave like any command (Windows included).
- Server / Docker: `riot-server exec`, with the same options.

```bash
riot exec "fix issue #42 and run the tests"
git diff | riot exec --mode plan "review this change; only point out bugs"
riot exec --json "..." > events.jsonl
```

- Three modes, same as the app, chosen with `--mode`: `ask` (ask every time), `auto` (default), and `full` (allow all), plus `plan` (inspect and write a plan, change nothing). Under `auto`, file edits and sandboxed commands run directly; anything that would need a person — a dangerous action, or a command that writes when there is no sandbox — is denied, the model is told nobody is there, and the denied actions are listed on stderr before exit. Use `--mode full` to allow everything in a throwaway environment. The old names `default`, `bypass`, `accept-edits`, and `unattended` still work and map onto the three modes (`bypass` is `auto`, `unattended` is `full`).
- A project's own hooks, skills, and commands aren't loaded until the project is trusted; `--trust` trusts it for this run only.
- stdout has only the final answer (one event per line with `--json`); progress goes to stderr.
- Exit codes: 0 done, 1 error, 2 bad arguments, 3 stopped to ask the user, 124 timed out, 130 interrupted.
- Sessions are kept in `exec-sessions/` under the config directory, apart from the app's sessions.

**In CI**, where there's no configured app, define the provider with flags. Nothing is written to disk; the key comes from an environment variable:

```bash
riot-server exec --protocol anthropic --model claude-sonnet-5-5 \
  --api-key-env ANTHROPIC_API_KEY --trust --mode auto "fix the failing tests"
```

`--protocol` is `anthropic` or `openai` (for OpenAI-compatible services such as DeepSeek, add `--base-url https://api.deepseek.com`). In GitHub Actions you can run it in the `ghcr.io/riot-org/riot-server` image.

## Development

Requires Rust 1.88+, Node.js 22, and pnpm 10.

```bash
git clone https://github.com/riot-org/Riot.git
cd Riot
pnpm install
pnpm tauri dev
```

Tests, packaging, and releases are in [DEVELOPMENT.md](docs/DEVELOPMENT.md). Architecture is in [ARCHITECTURE.md](docs/ARCHITECTURE.md).

Evaluation: `python3 evals/run.py` runs the tasks in `evals/tasks/` through `riot exec`, grades them with hidden acceptance tests, and reports pass rate, time, and tokens (`-- --model xxx` to compare models). See [evals/run.py](evals/run.py).

## License

[PolyForm Noncommercial 1.0.0](LICENSE): source-available, free for personal and noncommercial use; commercial use needs a separate license. It is not an OSI-approved open-source license.
