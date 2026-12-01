//! `riot exec`（服务器上是 `riot-server exec`）：不开界面跑一个任务，跑完退出。
//!
//! 给脚本、CI、GitHub Action 用 —— 和 `codex exec`、`claude -p` 同一类入口：
//!
//! ```text
//! riot exec "修复 issue #42 并跑测试"
//! git diff | riot exec --mode plan "审查这个改动" -
//! riot exec --json "..." | jq 'select(.kind == "message")'
//! ```
//!
//! # 和桌面版是同一套
//!
//! 同一个 `AppState`、同一个内核、同一份模型配置和密钥 —— 能在界面里跑的
//! 任务，这里就能跑。区别只在没人可问：
//!
//! - **权限**：三档和桌面版一样，默认 `auto`（「自动」）：改文件、沙箱里的
//!   命令直接做；危险操作、没有沙箱时会改东西的命令本该问人 —— 这里没人
//!   可问，一律拒绝，拒绝理由告诉模型"没有人在场"，让它换条路；退出前在
//!   stderr 列出被拒的操作。只想让它看不想让它动，给 `--mode ask` 或
//!   `--mode plan`；一次性环境里什么都不拦，显式给 `--mode full`。
//! - **提问**：模型的 AskUserQuestion 同样被拒绝并说明"自己拿主意"。
//!   回合若仍然停下来等人，退出码 3。
//!
//! # 会话放在单独的目录
//!
//! `[约束]` 会话写进 `<配置目录>/exec-sessions/`，不进桌面版的会话目录：
//! 会话索引是整份重写的，两个宿主共用一个目录会互相抹掉对方新建的会话。
//! 也不挂浏览器、不跑定时任务（理由见 [`crate::start_exec_background`]）。
//!
//! # 输出
//!
//! - 默认：stdout 只有模型最后的回答（可以直接重定向成文件）；过程
//!   （调了什么工具、被拒了什么）写 stderr。
//! - `--json`：stdout 是一行一个事件的 JSONL（[`AgentEvent`] 原样），
//!   适合程序消费。
//!
//! 退出码：0 完成；1 出错或到达轮数上限；2 参数错误；3 停下来等人；
//! 124 超时；130 被中断。

// 宿主层：真实进程、真实 stdin/stdout。
#![allow(clippy::disallowed_methods)]

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use riot_protocol::event::{AgentEvent, TerminalReason};
use riot_protocol::message::{AssistantContent, Message};
use riot_protocol::permission::{PermissionMode, PermissionResponse};
use tokio::sync::mpsc;

use crate::ipc::{Channel, InvokeResponseBody};
use crate::state::AppState;

pub const HELP: &str = "\
riot exec — run one task without a UI and exit

USAGE:
    riot exec [OPTIONS] <PROMPT>
    riot exec [OPTIONS] -          (read the prompt from stdin)

On a server, the same command is `riot-server exec`.
When both stdin is piped and PROMPT is given, stdin is appended to the prompt
as context (e.g. `git diff | riot exec \"review this\"`).

OPTIONS:
    -C, --cwd DIR        Project directory [default: current directory]
    --mode MODE          ask | auto | full | plan   [default: auto]
                           ask   every change needs approval, so nothing is changed
                           auto  edits and sandboxed commands run; risky operations
                                 (and, without a sandbox, commands that change things)
                                 need approval
                           full  nothing needs approval, risky operations included
                           plan  investigate and write a plan; change nothing
                         There is nobody to approve: whatever needs approval is denied.
    --model MODEL        Model id to use [default: the app's active model]
    --provider ID        Provider id for --model [default: the active provider]
    --json               Print every event as one JSON object per line on stdout
    --timeout SECS       Give up after SECS seconds (exit 124)
    --trust              Trust the project for this run: load its .riot/hooks.json,
                         skills and commands. Without it, an untrusted project's own
                         Riot config is skipped.
    -h, --help           Show this help

PROVIDER ON THE COMMAND LINE (CI, no configured app):
  Nothing is written to disk; the key is read from an environment variable.
    --protocol P         anthropic | openai               [env: RIOT_PROTOCOL]
    --base-url URL       API host [default: the vendor's] [env: RIOT_BASE_URL]
    --api-key-env NAME   Variable holding the key         [env: RIOT_API_KEY_ENV]
                         [default: ANTHROPIC_API_KEY / OPENAI_API_KEY]
    --model is required here (env: RIOT_MODEL).

EXIT CODES:
    0 done · 1 error or turn limit · 2 bad arguments · 3 stopped to ask the user
    124 timed out · 130 interrupted

Sessions are kept in <config dir>/riot/exec-sessions/, separate from the app.
";

struct Options {
    prompt: String,
    wants_stdin: bool,
    cwd: PathBuf,
    mode: PermissionMode,
    model: Option<String>,
    provider: Option<String>,
    json: bool,
    timeout: Option<Duration>,
    trust: bool,
    /// 命令行上临时定义的服务方（CI 用）。
    adhoc: Option<AdHocProvider>,
}

#[derive(Debug, Clone, PartialEq)]
struct AdHocProvider {
    protocol: String,
    base_url: String,
    api_key_env: String,
}

impl AdHocProvider {
    /// 命令行参数优先，其次环境变量；没给协议就不启用。
    fn resolve(
        protocol: Option<String>,
        base_url: Option<String>,
        key_env: Option<String>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let Some(protocol) = protocol.or_else(|| env("RIOT_PROTOCOL")) else {
            return Ok(None);
        };
        let (default_url, default_key) = match protocol.as_str() {
            "anthropic" => ("https://api.anthropic.com", "ANTHROPIC_API_KEY"),
            "openai" => ("https://api.openai.com", "OPENAI_API_KEY"),
            other => return Err(format!("--protocol is anthropic or openai, got `{other}`")),
        };
        Ok(Some(Self {
            base_url: base_url
                .or_else(|| env("RIOT_BASE_URL"))
                .unwrap_or_else(|| default_url.to_owned()),
            api_key_env: key_env
                .or_else(|| env("RIOT_API_KEY_ENV"))
                .unwrap_or_else(|| default_key.to_owned()),
            protocol,
        }))
    }
}

/// 临时服务方的 id。和用户配置里的撞不上（用户的 id 由设置页生成）。
const ADHOC_ID: &str = "riot-exec";

/// `--mode` 的取值。三档的名字和界面一致（ask / auto / full），外加 plan。
///
/// 旧名字照收，按**行为**对到现在的档上，不按字面：
/// - `default` 就是 ask。
/// - `bypass`（旧「全部放行」：危险操作照问）是现在的 auto。
/// - `accept-edits`、旧的 `auto`（小模型判危）已经没有了，归到 auto。
/// - `unattended`（什么都不问）是现在的 full。
///
/// `[约束]` `bypass` 不能对到 full。它俩字面上像，行为上 `bypass` 一直守着
/// 安全检查；脚本里写着 `--mode bypass` 的人升级之后不该悄悄丢掉那层保护。
fn parse_mode(s: &str) -> Result<PermissionMode, String> {
    Ok(match s {
        "ask" | "default" => PermissionMode::Default,
        "auto" | "bypass" | "bypass-permissions" | "accept-edits" | "acceptEdits"
        | "accept_edits" => PermissionMode::BypassPermissions,
        "full" | "unattended" => PermissionMode::Unattended,
        "plan" => PermissionMode::Plan,
        other => return Err(format!("unknown mode `{other}` (expected ask, auto, full or plan)")),
    })
}

/// 把 `--mode` 落到会话上。会话上是两样东西：权限档、在不在规划。
///
/// `[约束]` 两样都**显式**落，一样也不沿用新建会话带来的值。新会话的权限档
/// 取自桌面配置的默认档（「自动」，也可能被用户设成了「全部放行」），在不在
/// 规划也可能来自一份旧配置。`--mode plan` 若只打开规划，这一趟的权限档就是
/// 那个默认档 —— 构建、脚本不问就跑，而用户要的是"只看不动"。`plan` 在这里
/// 是"规划 + 每次询问"（[`PermissionMode::split`]），和它还是一个权限档时的
/// 行为一致：只读放行，其余要么被规划拒掉、要么因为没人能回答而拒掉。
pub(crate) async fn apply_mode(
    state: &AppState,
    session_id: &str,
    mode: PermissionMode,
) -> crate::HostResult<()> {
    let (tier, planning) = mode.split();
    state.set_mode(session_id, tier).await?;
    state.set_planning(session_id, planning).await
}

fn parse(args: Vec<String>) -> Result<Option<Options>, String> {
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut cwd = None;
    let mut mode = PermissionMode::BypassPermissions;
    let mut model = None;
    let mut provider = None;
    let mut json = false;
    let mut timeout = None;
    let mut trust = false;
    let mut protocol = None;
    let mut base_url = None;
    let mut key_env = None;
    let mut it = args.into_iter();
    let mut rest_is_prompt = false;
    while let Some(a) = it.next() {
        if rest_is_prompt {
            prompt_parts.push(a);
            continue;
        }
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "--" => rest_is_prompt = true,
            "-C" | "--cwd" => cwd = Some(PathBuf::from(value("--cwd")?)),
            "--mode" => mode = parse_mode(&value("--mode")?)?,
            "--model" => model = Some(value("--model")?),
            "--provider" => provider = Some(value("--provider")?),
            "--json" => json = true,
            "--trust" => trust = true,
            "--protocol" => protocol = Some(value("--protocol")?),
            "--base-url" => base_url = Some(value("--base-url")?),
            "--api-key-env" => key_env = Some(value("--api-key-env")?),
            "--timeout" => {
                let v = value("--timeout")?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--timeout takes seconds, got `{v}`"))?;
                timeout = Some(Duration::from_secs(secs));
            }
            other if other.starts_with("--") && other.contains('=') => {
                let (k, v) = other.split_once('=').unwrap_or((other, ""));
                match k {
                    "--cwd" => cwd = Some(PathBuf::from(v)),
                    "--mode" => mode = parse_mode(v)?,
                    "--model" => model = Some(v.to_owned()),
                    "--provider" => provider = Some(v.to_owned()),
                    "--protocol" => protocol = Some(v.to_owned()),
                    "--base-url" => base_url = Some(v.to_owned()),
                    "--api-key-env" => key_env = Some(v.to_owned()),
                    "--timeout" => {
                        timeout =
                            Some(Duration::from_secs(v.parse().map_err(|_| {
                                format!("--timeout takes seconds, got `{v}`")
                            })?));
                    }
                    _ => return Err(format!("unknown option `{k}`")),
                }
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option `{other}`"));
            }
            _ => prompt_parts.push(a),
        }
    }

    // `-` = 从 stdin 读；给了提示词而 stdin 是管道 = 把管道内容当附加上下文。
    // 真正的读取在 [`main`] 里做（测试里的 stdin 不该被碰）。
    let wants_stdin = prompt_parts.iter().any(|p| p == "-");
    prompt_parts.retain(|p| p != "-");
    let prompt = prompt_parts.join(" ");
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let adhoc = AdHocProvider::resolve(protocol, base_url, key_env, env)?;
    let model = model.or_else(|| adhoc.as_ref().and_then(|_| env("RIOT_MODEL")));
    if adhoc.is_some() && model.is_none() {
        return Err("--protocol needs --model (or RIOT_MODEL)".to_owned());
    }
    if adhoc.is_some() && provider.is_some() {
        return Err("--provider and --protocol don't go together".to_owned());
    }
    let cwd = match cwd {
        Some(c) => c,
        None => std::env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?,
    };
    let cwd = cwd
        .canonicalize()
        .map_err(|e| format!("{}: {e}", cwd.display()))?;
    Ok(Some(Options {
        prompt,
        wants_stdin,
        cwd: crate::fence::strip_verbatim(cwd),
        mode,
        model,
        provider,
        json,
        timeout,
        trust,
        adhoc,
    }))
}

/// 入口。`args` 是 `exec` 之后的参数。
pub fn main(args: Vec<String>) -> ExitCode {
    ExitCode::from(run_cli(args))
}

/// 和 [`main`] 一样，返回原始退出码。桌面主程序（`Riot exec …`）用它：
/// 那边的 `main` 不返回 `ExitCode`，只能 `process::exit`。
pub fn run_cli(args: Vec<String>) -> u8 {
    let mut opts = match parse(args) {
        Ok(Some(o)) => o,
        Ok(None) => return 0,
        Err(msg) => {
            eprintln!("riot exec: {msg}\n\n{HELP}");
            return 2;
        }
    };
    if opts.wants_stdin || !std::io::stdin().is_terminal() {
        let mut input = String::new();
        if std::io::stdin().read_to_string(&mut input).is_ok() && !input.trim().is_empty() {
            opts.prompt = if opts.prompt.trim().is_empty() {
                input
            } else {
                format!("{}\n\n<stdin>\n{}\n</stdin>", opts.prompt, input.trim_end())
            };
        }
    }
    if opts.prompt.trim().is_empty() {
        eprintln!("riot exec: no prompt given\n\n{HELP}");
        return 2;
    }
    if opts.trust {
        // SAFETY: 这时还没有任何别的线程（runtime 在下面才建，init_process
        // 也还没跑）。内核子进程继承环境，读到它就把这个目录当作信任。
        unsafe {
            std::env::set_var(riot_kernel::trust::ENV_VAR, &opts.cwd);
        }
    }
    crate::init_process_stderr();

    let config_path = crate::config::config_path();
    let sessions_dir = config_path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("exec-sessions");
    let state = AppState::restore_exec(config_path, sessions_dir.clone());

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("riot-exec")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("riot exec: cannot start the async runtime: {e}");
            return 1;
        }
    };
    rt.block_on(run(state, opts, sessions_dir))
}

/// 被拒绝时喂回模型的话。
const DENY_MESSAGE: &str = "This is a non-interactive run (riot exec): nobody can approve this \
     action or answer questions. It was not run. Choose a different approach that does not need \
     approval, make reasonable decisions yourself, or finish and explain what a human needs to do.";

enum Incoming {
    Event(Box<AgentEvent>),
}

async fn run(state: AppState, opts: Options, sessions_dir: PathBuf) -> u8 {
    crate::start_exec_background(&state);
    state.reconcile_mcp().await;

    // 命令行上定义的服务方：只进内存（set_config 不写盘），钉成这次的
    // 活动服务方 —— create_session 会把它钉在会话上。
    if let Some(a) = &opts.adhoc {
        let model = opts.model.clone().unwrap_or_default();
        let provider: crate::config::ProviderConfig = match serde_json::from_value(serde_json::json!({
            "id": ADHOC_ID,
            "name": ADHOC_ID,
            "protocol": a.protocol,
            "baseUrl": a.base_url,
            "apiKeyEnv": a.api_key_env,
            "models": [{ "id": model }],
        })) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("riot exec: bad provider definition: {e}");
                return 2;
            }
        };
        if std::env::var(&a.api_key_env).map_or(true, |v| v.trim().is_empty()) {
            eprintln!(
                "riot exec: ${} is not set (it should hold the API key)",
                a.api_key_env
            );
            return 2;
        }
        let mut cfg = state.config().await;
        cfg.providers.retain(|p| p.id != ADHOC_ID);
        cfg.providers.push(provider);
        cfg.active_provider = ADHOC_ID.to_owned();
        cfg.active_model = model;
        state.set_config(cfg).await;
    }

    let root = opts.cwd.display().to_string();
    let untrusted = riot_kernel::trust::project_config(&opts.cwd);
    if !opts.trust && !untrusted.is_empty() && !riot_kernel::trust::is_trusted(&opts.cwd) {
        let what: Vec<&str> = untrusted.iter().map(|i| i.kind.as_str()).collect();
        eprintln!(
            "riot exec: this project has its own Riot config ({}) that is not loaded \
             because the project is not trusted. Pass --trust to load it.",
            what.join(", ")
        );
    }
    let info = match state.create_session(&root).await {
        Ok(i) => i,
        Err(e) => {
            eprintln!("riot exec: cannot open {root}: {e}");
            return 1;
        }
    };
    let sid = info.id.clone();
    if let Err(e) = apply_mode(&state, &sid, opts.mode).await {
        eprintln!("riot exec: cannot set mode: {e}");
        return 1;
    }
    if opts.adhoc.is_none() && (opts.model.is_some() || opts.provider.is_some()) {
        let cfg = state.config().await;
        let provider = opts.provider.clone().unwrap_or(cfg.active_provider.clone());
        let model = opts.model.clone().unwrap_or(cfg.active_model.clone());
        if let Err(e) = state.set_session_model(&sid, provider, model).await {
            eprintln!("riot exec: {e}");
            return 2;
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<Incoming>();
    let channel: Channel<AgentEvent> = Channel::new(move |body: InvokeResponseBody| {
        let parsed = match &body {
            InvokeResponseBody::Json(s) => serde_json::from_str::<AgentEvent>(s).ok(),
            InvokeResponseBody::Raw(b) => serde_json::from_slice::<AgentEvent>(b).ok(),
        };
        if let Some(ev) = parsed {
            let _ = tx.send(Incoming::Event(Box::new(ev)));
        }
        Ok(())
    });
    state.attach_sink("exec", sid.clone(), 0, channel).await;

    if let Err(e) = state
        .send_turn(&sid, &opts.prompt, Vec::new(), Vec::new(), None)
        .await
    {
        eprintln!("riot exec: cannot start the turn: {e}");
        state.shutdown().await;
        return 1;
    }

    let mut out = Output::new(opts.json);
    let mut denied: Vec<String> = Vec::new();
    let deadline = opts.timeout.map(|t| tokio::time::Instant::now() + t);
    let code = loop {
        let next = async {
            match deadline {
                Some(d) => tokio::time::timeout_at(d, rx.recv()).await.ok(),
                None => Some(rx.recv().await),
            }
        };
        let ev = tokio::select! {
            r = next => r,
            _ = tokio::signal::ctrl_c() => {
                let _ = state.interrupt(&sid).await;
                eprintln!("riot exec: interrupted");
                break 130u8;
            }
        };
        let Some(ev) = ev else {
            eprintln!("riot exec: timed out");
            let _ = state.interrupt(&sid).await;
            break 124;
        };
        let Some(Incoming::Event(ev)) = ev else {
            eprintln!("riot exec: the kernel stopped sending events");
            break 1;
        };
        out.event(&ev);
        match *ev {
            AgentEvent::PermissionRequest { request_id, detail } => {
                let what = describe_ask(&detail);
                out.note(&format!("denied (needs approval): {what}"));
                denied.push(what);
                if let Err(e) = state
                    .respond_permission(
                        &sid,
                        request_id.as_str(),
                        PermissionResponse::Deny {
                            message: Some(DENY_MESSAGE.to_owned()),
                        },
                    )
                    .await
                {
                    tracing::warn!(error = %e, "回应权限请求失败");
                }
            }
            AgentEvent::Done { reason } => {
                break match reason {
                    TerminalReason::Completed => 0,
                    TerminalReason::AwaitingUser { .. } => {
                        eprintln!(
                            "riot exec: the agent stopped to ask the user; nobody can \
                             answer in a non-interactive run"
                        );
                        3
                    }
                    TerminalReason::MaxTurns { limit } => {
                        eprintln!("riot exec: reached the turn limit ({limit})");
                        1
                    }
                    TerminalReason::Aborted { .. } | TerminalReason::AbortedTools { .. } => 130,
                    TerminalReason::StopHookPrevented { message } => {
                        eprintln!("riot exec: a stop hook ended the turn: {message}");
                        1
                    }
                    TerminalReason::Error { error } => {
                        eprintln!(
                            "riot exec: {}",
                            serde_json::to_string(&error).unwrap_or_default()
                        );
                        1
                    }
                };
            }
            _ => {}
        }
    };

    out.finish();
    if !denied.is_empty() {
        eprintln!(
            "riot exec: {} action(s) were denied because they needed approval \
             (rerun with --mode bypass to allow them):",
            denied.len()
        );
        for d in &denied {
            eprintln!("  - {d}");
        }
    }
    eprintln!(
        "riot exec: session {sid} saved in {}",
        sessions_dir.display()
    );
    if tokio::time::timeout(Duration::from_secs(10), state.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("kernel did not stop in time; exiting anyway");
    }
    code
}

/// stdout / stderr 的排版。
struct Output {
    json: bool,
    /// 最后一条助手消息的正文。默认模式只打印它。
    last_text: String,
}

impl Output {
    fn new(json: bool) -> Self {
        Self {
            json,
            last_text: String::new(),
        }
    }

    fn event(&mut self, ev: &AgentEvent) {
        if self.json {
            if !matches!(ev, AgentEvent::Delta(_))
                && let Ok(line) = serde_json::to_string(ev)
            {
                let mut so = std::io::stdout().lock();
                let _ = writeln!(so, "{line}");
                let _ = so.flush();
            }
            return;
        }
        if let AgentEvent::Message(Message::Assistant { content, .. }) = ev {
            let text: Vec<&str> = content
                .iter()
                .filter_map(|c| match c {
                    AssistantContent::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if !text.is_empty() {
                self.last_text = text.join("\n");
            }
            for c in content {
                if let AssistantContent::ToolUse { name, input, .. } = c {
                    eprintln!("▸ {name} {}", tool_brief(input));
                }
            }
        }
    }

    fn note(&self, msg: &str) {
        if !self.json {
            eprintln!("  {msg}");
        }
    }

    fn finish(&self) {
        if !self.json && !self.last_text.is_empty() {
            let mut so = std::io::stdout().lock();
            let _ = writeln!(so, "{}", self.last_text.trim_end());
            let _ = so.flush();
        }
    }
}

/// 被拒操作的一行说明：工具名 + 命令 / 路径 / 网址。
fn describe_ask(ask: &riot_protocol::permission::PermissionAsk) -> String {
    use riot_protocol::permission::AskPreview;
    let target = match &ask.preview {
        AskPreview::Command { command, .. } => Some(command.clone()),
        AskPreview::FileEdit { path, .. }
        | AskPreview::FileWrite { path, .. }
        | AskPreview::FileDelete { path, .. } => Some(path.display().to_string()),
        AskPreview::NetworkFetch { url, .. } => Some(url.clone()),
        _ => None,
    };
    match target {
        Some(t) => format!(
            "{}: {}",
            ask.tool_name,
            tool_brief(&serde_json::json!({ "command": t }))
        ),
        None => ask.tool_name.clone(),
    }
}

/// 工具调用的一行摘要：取最能说明它在干什么的那个参数。
fn tool_brief(input: &serde_json::Value) -> String {
    for key in [
        "command",
        "path",
        "pattern",
        "url",
        "query",
        "operation",
        "description",
    ] {
        if let Some(v) = input.get(key).and_then(|v| v.as_str()) {
            let one: String = v.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut s: String = one.chars().take(120).collect();
            if one.chars().count() > 120 {
                s.push('…');
            }
            return s;
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn 解析模式和选项() {
        let o = parse(args(&[
            "--mode",
            "plan",
            "--json",
            "--timeout=30",
            "fix",
            "it",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(o.mode, PermissionMode::Plan);
        assert!(o.json);
        assert_eq!(o.timeout, Some(Duration::from_secs(30)));
        assert!(o.prompt.starts_with("fix it"));
    }

    #[test]
    fn 默认_auto_未知选项报错() {
        let o = parse(args(&["hello"])).unwrap().unwrap();
        assert_eq!(o.mode, PermissionMode::BypassPermissions, "默认是「自动」");
        assert!(parse(args(&["--frobnicate", "x"])).is_err());
        assert!(parse(args(&["--mode", "yolo", "x"])).is_err());
    }

    /// 三档的名字，和旧名字按行为对到哪一档。
    ///
    /// `bypass` 对到 auto 而不是 full 是这里唯一要守的：字面上它像"全放开"，
    /// 行为上它一直守着安全检查。对错了，脚本里的 `--mode bypass` 升级之后
    /// 就悄悄丢了那层保护。
    #[test]
    fn 模式取值_旧名字按行为对到三档() {
        let mode = |m: &str| parse(args(&["--mode", m, "x"])).unwrap().unwrap().mode;
        for m in ["ask", "default"] {
            assert_eq!(mode(m), PermissionMode::Default, "{m}");
        }
        for m in ["auto", "bypass", "bypass-permissions", "accept-edits", "acceptEdits"] {
            assert_eq!(mode(m), PermissionMode::BypassPermissions, "{m}");
        }
        for m in ["full", "unattended"] {
            assert_eq!(mode(m), PermissionMode::Unattended, "{m}");
        }
        assert_eq!(mode("plan"), PermissionMode::Plan);
    }

    #[test]
    fn 命令行服务方_参数优先于环境变量() {
        let env = |k: &str| match k {
            "RIOT_PROTOCOL" => Some("openai".to_owned()),
            "RIOT_BASE_URL" => Some("https://gw.example.com".to_owned()),
            _ => None,
        };
        let a = AdHocProvider::resolve(None, None, None, env).unwrap().unwrap();
        assert_eq!(a.protocol, "openai");
        assert_eq!(a.base_url, "https://gw.example.com");
        assert_eq!(a.api_key_env, "OPENAI_API_KEY");

        let a = AdHocProvider::resolve(Some("anthropic".into()), None, Some("MY_KEY".into()), |_| None)
            .unwrap()
            .unwrap();
        assert_eq!(a.base_url, "https://api.anthropic.com");
        assert_eq!(a.api_key_env, "MY_KEY");

        assert!(AdHocProvider::resolve(None, None, None, |_| None).unwrap().is_none());
        assert!(AdHocProvider::resolve(Some("gemini".into()), None, None, |_| None).is_err());
    }

    #[test]
    fn 工具摘要取关键参数() {
        assert_eq!(
            tool_brief(&serde_json::json!({ "command": "cargo   test\n-p x" })),
            "cargo test -p x"
        );
        assert_eq!(tool_brief(&serde_json::json!({ "x": 1 })), "");
    }
}
