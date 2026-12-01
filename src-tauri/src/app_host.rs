//! 应用跑起来要的宿主侧能力：界面的文件、服务端进程、两者之间的转发。
//!
//! 应用的包在 apps.rs；这里管运行。
//!
//! # 应用界面的地址
//!
//! 应用界面和对话里的组件是同一个沙箱页（widget_frame），但地址带着应用和
//! 一枚令牌：`riot-widget://localhost/app/<id>/<令牌>/`。界面里的相对路径
//! （`./app.js`、`_server/api/x`）都落在这个前缀下，由 [`AppHost::serve`] 按
//! 前缀分发：
//!
//! - 前缀本身 → 沙箱页，CSP 放开这个 origin（脚本、样式、图片、请求）；
//! - `_server/…` → 转发给这个应用的服务端（[`AppHost::proxy`]）；
//! - 其它 → 应用包里的文件（[`crate::apps::package_file`]：不给 `.git`、凭证、
//!   AGENTS.md）。
//!
//! `[约束]` 令牌不能省。对话里的组件是模型写的、和应用同一个 origin，
//! 不认令牌的话，任何一个组件都能读任意应用的文件、调任意应用的服务端。
//! 令牌每个应用一枚、进程内随机生成，只发给跑这个应用的界面（前端
//! AppRunner 经命令要），组件拿不到父页面的 DOM，也就拿不到令牌。
//!
//! # 服务端
//!
//! `app.json` 声明了 `server.command` 的应用，界面打开时由前端要求启动
//! （[`AppHost::start`]）。
//!
//! - **应用得是已信任的**：服务端是常驻的代码。本机创建的应用创建时就是
//!   已信任；导入的要先在确认页点头（apps.rs 的 `trust`）。用户在权限页把
//!   它关掉了也不起（`server_gate`）。命令改了不另问 —— 改动在对话里告知
//!   （docs/APPS_PRODUCT.md §10）。
//! - **关在沙箱里**：只写它自己的数据目录和临时目录
//!   （`SandboxPolicy::app_server`）。用户把命令隔离整个关了才裸跑；开着却
//!   起不来（Windows 没装、Linux 没 bwrap）就不跑 —— 不能悄悄降级。
//! - **按进程组管**：停的时候连它拉起的子进程一起杀（`npm start` → `node`）。
//! - 端口由宿主挑一个空闲的，经 `PORT` 传给它；输出写进数据目录的
//!   `logs/server.log`（有上限），agent 排错时读。
//! - 一轮结束（apps.rs 存了版本的应用）、回退版本之后重启；删应用、退出
//!   Riot 时停掉。

// 起进程、写日志、挑端口都是真实 OS 操作。
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use process_wrap::tokio::{ChildWrapper, CommandWrap};
use riot_protocol::tool::ProcessSpec;
use riot_protocol::{UiError, ui_error};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};

use crate::config::SandboxMode;

/// 服务端日志最多写多少。到了就停写，留一行说明。
const LOG_MAX: u64 = 2 * 1024 * 1024;
/// 服务端刚起来、还没开始监听时，转发等它多久。
const BOOT_GRACE: Duration = Duration::from_secs(15);
/// 转发给服务端的请求最长多久。
const PROXY_TIMEOUT: Duration = Duration::from_secs(60);

/// 一个应用服务端的状态（给界面看）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ServerState {
    /// 没有声明服务端。
    None,
    /// 声明了，但这台电脑还没确认过这个应用：不起。
    Untrusted { command: Vec<String> },
    /// 用户在权限页把后台服务关掉了：不起。
    Off { command: Vec<String> },
    Stopped { command: Vec<String> },
    Running { command: Vec<String>, port: u16, since_ms: u64 },
    /// 自己退出了（崩了、端口被占……）。看日志。
    Exited { command: Vec<String>, code: Option<i32> },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    #[serde(flatten)]
    pub state: ServerState,
    /// 日志文件的位置。
    pub log: String,
}

/// 后台服务在这台电脑上实际能做什么。确认页和权限页照着它写给用户看 ——
/// 那段话是用户决定信不信一个应用的依据。
///
/// `[约束]` 必须和沙箱的实际行为一致（docs/APPS_PRODUCT.md §10.3）：改了
/// `SandboxPolicy::app_server`、各平台的沙箱后端，这里要跟着改。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerScope {
    /// 在沙箱里跑：只能改写它自己的数据目录（和临时目录）。用户把命令隔离关了
    /// 就是 `false`，不受任何限制。
    pub sandboxed: bool,
    /// 能读这台电脑上的文件。macOS / Linux 的沙箱读是全开的、只收紧写；
    /// Windows 换成了专用账户，读要显式授权（见 SANDBOX_WINDOWS.md §4.7）。
    pub reads_files: bool,
    /// 能联网，而且不受清单里域名列表的限制（按域名的联网代理还没做）。
    /// 「隔离并禁止联网」那一档在 macOS / Linux 上连不出去；Windows 没有出网
    /// 栅栏，做不到，如实算能联网。
    pub network: bool,
}

pub fn server_scope(mode: SandboxMode) -> ServerScope {
    match mode {
        SandboxMode::Off => ServerScope { sandboxed: false, reads_files: true, network: true },
        SandboxMode::WorkspaceWrite | SandboxMode::WorkspaceWriteNoNet => ServerScope {
            sandboxed: true,
            reads_files: !cfg!(windows),
            network: mode != SandboxMode::WorkspaceWriteNoNet || cfg!(windows),
        },
    }
}

struct Server {
    command: Vec<String>,
    port: u16,
    started: Instant,
    /// 起的时刻（墙钟，给界面算已运行多久）。
    since_ms: u64,
    child: Box<dyn ChildWrapper>,
    /// 沙箱的授权跟着进程活（Windows 上是 ACE）。
    _sandbox: Option<riot_runtime::ActiveSandbox>,
}

impl Server {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[derive(Default)]
pub struct AppHost {
    /// 应用 id → 界面地址里的令牌。
    tokens: StdMutex<HashMap<String, String>>,
    servers: tokio::sync::Mutex<HashMap<String, Server>>,
}

fn log_path(root: &Path, id: &str) -> PathBuf {
    crate::apps::data_dir(root, id).join("logs").join("server.log")
}

/// 日志文件，路径上的符号链接摘掉了（`create`）或者有就不给（读的时候）。
///
/// `[约束]` 宿主读写日志都走这里，不直接用 [`log_path`]。数据目录是后台
/// 服务唯一能写的地方：它把 `logs/server.log` 换成指向 `~/.zshenv` 的链接，
/// 宿主（在沙箱外）下次启动它时就把那个文件清空、再把它的输出写进去。
fn safe_log_path(root: &Path, id: &str, create: bool) -> Option<PathBuf> {
    crate::apps::data_path(root, id, &["logs", "server.log"], create)
}

impl AppHost {
    /// 这个应用界面地址里的令牌。进程内固定，重启 Riot 换新的。
    pub fn token(&self, id: &str) -> Result<String, UiError> {
        crate::apps::check_id(id)?;
        let mut t = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(t.entry(id.to_owned())
            .or_insert_with(|| format!("{:032x}", rand::random::<u128>()))
            .clone())
    }

    fn token_ok(&self, id: &str, token: &str) -> bool {
        let t = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        t.get(id).is_some_and(|want| want == token)
    }

    pub async fn status(&self, root: &Path, id: &str) -> Result<ServerInfo, UiError> {
        let command = crate::apps::server_command(root, id)?;
        let log = log_path(root, id).to_string_lossy().into_owned();
        let Some(command) = command else {
            return Ok(ServerInfo { state: ServerState::None, log });
        };
        let mut servers = self.servers.lock().await;
        let state = match servers.get_mut(id) {
            Some(s) if s.command == command => match s.child.try_wait() {
                Ok(None) => ServerState::Running { command, port: s.port, since_ms: s.since_ms },
                Ok(Some(st)) => ServerState::Exited { command, code: st.code() },
                Err(_) => ServerState::Exited { command, code: None },
            },
            _ => match crate::apps::server_gate(root, id) {
                crate::app_perms::Gate::Untrusted => ServerState::Untrusted { command },
                crate::app_perms::Gate::Off => ServerState::Off { command },
                crate::app_perms::Gate::Ok => ServerState::Stopped { command },
            },
        };
        Ok(ServerInfo { state, log })
    }

    /// 起服务端（已经在跑就不动）。应用还没确认过、或者用户把后台服务关了，
    /// 不起，只回状态。
    pub async fn start(&self, root: &Path, id: &str, mode: SandboxMode) -> Result<ServerInfo, UiError> {
        let Some(command) = crate::apps::server_command(root, id)? else {
            return self.status(root, id).await;
        };
        if crate::apps::server_gate(root, id) != crate::app_perms::Gate::Ok {
            return self.status(root, id).await;
        }
        {
            let mut servers = self.servers.lock().await;
            let alive = servers
                .get_mut(id)
                .is_some_and(|s| s.command == command && matches!(s.child.try_wait(), Ok(None)));
            if !alive {
                if let Some(old) = servers.remove(id) {
                    kill(old).await;
                }
                let line = command.join(" ");
                let server = spawn(root, id, command, mode).await?;
                servers.insert(id.to_owned(), server);
                crate::app_perms::record(root, id, "server", &line, "start");
            }
        }
        self.status(root, id).await
    }

    pub async fn stop(&self, id: &str) {
        let old = self.servers.lock().await.remove(id);
        if let Some(old) = old {
            kill(old).await;
        }
    }

    /// 代码变了（一轮结束存了版本、回退了版本）：在跑的就重启，命令改了就
    /// 按新的起。
    pub async fn restart_if_running(&self, root: &Path, id: &str, mode: SandboxMode) {
        if !self.servers.lock().await.contains_key(id) {
            return;
        }
        self.stop(id).await;
        if let Err(e) = self.start(root, id, mode).await {
            tracing::warn!(app = %id, error = %e, "应用服务端重启失败");
        }
    }

    /// 服务端正在跑的应用（卡片上的角标）。
    pub async fn running(&self) -> Vec<String> {
        let mut servers = self.servers.lock().await;
        servers.iter_mut().filter_map(|(id, s)| s.alive().then(|| id.clone())).collect()
    }

    /// 服务端输出的一页，按行切，`page` 从 1 起、1 是最新的那一页（排错先看
    /// 结尾）。页内仍按时间先后排。文件有上限（[`LOG_MAX`]），整份读进来再切。
    pub fn log_page(root: &Path, id: &str, page: usize, per_page: usize) -> Result<LogPage, UiError> {
        crate::apps::check_id(id)?;
        let bytes = safe_log_path(root, id, false).and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let per_page = per_page.max(1);
        let pages = lines.len().div_ceil(per_page).max(1);
        let page = page.clamp(1, pages);
        let end = lines.len().saturating_sub((page - 1) * per_page);
        let start = end.saturating_sub(per_page);
        Ok(LogPage { text: lines[start..end].join("\n"), page, pages, lines: lines.len() })
    }

    /// 清空服务端输出。服务端在跑也行：日志是追加写的（见 [`LogSink::open`]），
    /// 之后的输出接着从头写，不会在前面留一段空洞。
    pub fn log_clear(root: &Path, id: &str) -> Result<(), UiError> {
        crate::apps::check_id(id)?;
        // 路径上有符号链接的不动：那不是宿主写的日志（见 safe_log_path）。
        let Some(path) = safe_log_path(root, id, false) else {
            return Ok(());
        };
        match std::fs::OpenOptions::new().write(true).truncate(true).open(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(ui_error!("host.apps.io"; e)),
            _ => Ok(()),
        }
    }

    /// 退出 Riot：全部停掉。
    pub async fn stop_all(&self) {
        let all: Vec<Server> = self.servers.lock().await.drain().map(|(_, s)| s).collect();
        for s in all {
            kill(s).await;
        }
    }

    /// 把界面发到 `_server/<rest>` 的请求转给这个应用的服务端。
    pub async fn proxy(&self, id: &str, req: ProxyRequest) -> ProxyResponse {
        if req.method.eq_ignore_ascii_case("OPTIONS") {
            // 界面是不透明 origin，带 JSON 的请求会先来一次预检。宿主自己答。
            return ProxyResponse::cors_preflight();
        }
        let (port, started) = {
            let mut servers = self.servers.lock().await;
            let Some(s) = servers.get_mut(id) else {
                return ProxyResponse::text(503, "the app's server is not running");
            };
            if !s.alive() {
                return ProxyResponse::text(503, "the app's server is not running");
            }
            (s.port, s.started)
        };
        let url = format!("http://127.0.0.1:{port}/{}", req.path_and_query.trim_start_matches('/'));
        let method = reqwest::Method::from_bytes(req.method.as_bytes()).unwrap_or(reqwest::Method::GET);
        loop {
            let mut r = PROXY.request(method.clone(), &url).body(req.body.clone());
            for (k, v) in &req.headers {
                if !HOP_BY_HOP.contains(&k.to_ascii_lowercase().as_str()) {
                    r = r.header(k.as_str(), v.as_slice());
                }
            }
            match r.send().await {
                Ok(res) => return ProxyResponse::from_reqwest(res).await,
                // 刚起来、还没开始监听：等一会儿再试。
                Err(e) if e.is_connect() && started.elapsed() < BOOT_GRACE => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(e) => return ProxyResponse::text(502, &format!("the app's server didn't answer: {e}")),
            }
        }
    }
}

/// 转发不走系统代理：目标是本机回环。
static PROXY: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(PROXY_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
});

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "host",
    "origin",
    "content-length",
    "proxy-connection",
];

pub struct ProxyRequest {
    pub method: String,
    pub path_and_query: String,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

pub struct ProxyResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ProxyResponse {
    fn text(status: u16, msg: &str) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "text/plain; charset=utf-8".into())],
            body: msg.as_bytes().to_vec(),
        }
        .with_cors()
    }

    fn cors_preflight() -> Self {
        Self {
            status: 204,
            headers: vec![
                ("Access-Control-Allow-Methods".into(), "GET, POST, PUT, PATCH, DELETE, OPTIONS".into()),
                ("Access-Control-Allow-Headers".into(), "*".into()),
                ("Access-Control-Max-Age".into(), "600".into()),
            ],
            body: Vec::new(),
        }
        .with_cors()
    }

    async fn from_reqwest(res: reqwest::Response) -> Self {
        let status = res.status().as_u16();
        let headers = res
            .headers()
            .iter()
            .filter(|(k, _)| !HOP_BY_HOP.contains(&k.as_str()) && !k.as_str().starts_with("access-control-"))
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        match res.bytes().await {
            Ok(b) => Self { status, headers, body: b.to_vec() }.with_cors(),
            Err(e) => Self::text(502, &format!("the app's server response broke off: {e}")),
        }
    }

    /// 界面是不透明 origin（沙箱 iframe 不给 allow-same-origin），它发的请求
    /// 一律算跨源。挡人的是地址里的令牌，不是 CORS。
    fn with_cors(mut self) -> Self {
        self.headers.push(("Access-Control-Allow-Origin".into(), "*".into()));
        self
    }
}

/// 挑一个空闲端口。绑一下就放，交给服务端去监听 —— 中间被别人抢走的
/// 话服务端会起不来，日志里看得到。
fn free_port() -> std::io::Result<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr().map(|a| a.port())
}

async fn spawn(root: &Path, id: &str, command: Vec<String>, mode: SandboxMode) -> Result<Server, UiError> {
    let fail = |e: &dyn std::fmt::Display| ui_error!("host.apps.serverStart"; e.to_string());
    let dir = root.join(id);
    let data = crate::apps::data_dir(root, id);
    // 建好 `logs/`，顺手把路径上的符号链接摘掉（见 safe_log_path）。
    let log = safe_log_path(root, id, true).ok_or_else(|| fail(&"the app's log file is not writable"))?;
    let port = free_port().map_err(|e| fail(&e))?;

    let sandbox = match mode {
        SandboxMode::Off => None,
        SandboxMode::WorkspaceWrite | SandboxMode::WorkspaceWriteNoNet => {
            let mut policy = riot_runtime::SandboxPolicy::app_server(&dir, &data);
            if mode == SandboxMode::WorkspaceWriteNoNet
                && let riot_runtime::SandboxPolicy::WorkspaceWrite { allow_network, .. } = &mut policy
            {
                *allow_network = false;
            }
            let active = tokio::task::spawn_blocking(move || policy.activate())
                .await
                .map_err(|e| fail(&e))?;
            Some(active.ok_or_else(|| ui_error!("host.apps.serverSandbox"))?)
        }
    };

    let (program, args) = command.split_first().ok_or_else(|| fail(&"empty command"))?;
    let spec = ProcessSpec {
        program: program.clone(),
        args: args.to_vec(),
        cwd: dir.clone(),
        env: vec![
            ("PORT".into(), port.to_string()),
            ("HOST".into(), "127.0.0.1".into()),
            ("RIOT_APP_DATA".into(), data.to_string_lossy().into_owned()),
        ],
        timeout_ms: None,
        sandbox_exempt: false,
    };
    let spec = match &sandbox {
        Some(s) => s.wrap(spec),
        None => spec,
    };

    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut wrap = CommandWrap::from(cmd);
    #[cfg(windows)]
    {
        wrap.wrap(process_wrap::tokio::JobObject);
        wrap.wrap(crate::kernel::supervisor::NoWindow);
    }
    #[cfg(unix)]
    wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
    let mut child = wrap.spawn().map_err(|e| fail(&e))?;

    let header = format!("$ {} (port {port})\n", command.join(" "));
    let sink = Arc::new(tokio::sync::Mutex::new(LogSink::open(&log, header.as_bytes()).await));
    if let Some(out) = child.stdout().take() {
        tokio::spawn(pump(out, Arc::clone(&sink)));
    }
    if let Some(err) = child.stderr().take() {
        tokio::spawn(pump(err, Arc::clone(&sink)));
    }
    tracing::info!(app = %id, port, "应用服务端启动");
    Ok(Server {
        command,
        port,
        started: Instant::now(),
        since_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        child,
        _sandbox: sandbox,
    })
}

async fn kill(mut s: Server) {
    let _ = s.child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(3), s.child.wait()).await;
}

/// 一页服务端输出（详情页「日志」）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LogPage {
    pub text: String,
    /// 第几页，1 是最新的。
    pub page: usize,
    pub pages: usize,
    /// 一共多少行。
    pub lines: usize,
}

/// 日志文件：每次启动清空重写，写到 [`LOG_MAX`] 为止。
struct LogSink {
    file: Option<tokio::fs::File>,
    written: u64,
}

impl LogSink {
    /// 先清空，再以**追加**方式打开。不是追加的话，界面上「清除」把文件截短
    /// 之后，这边照旧往原来的偏移写，文件前面多出一大段 NUL。
    async fn open(path: &Path, header: &[u8]) -> Self {
        let _ = tokio::fs::File::create(path).await;
        let mut file = tokio::fs::OpenOptions::new().create(true).append(true).open(path).await.ok();
        if let Some(f) = file.as_mut() {
            let _ = f.write_all(header).await;
        }
        Self { file, written: header.len() as u64 }
    }

    async fn write(&mut self, chunk: &[u8]) {
        let Some(f) = self.file.as_mut() else { return };
        if self.written + chunk.len() as u64 > LOG_MAX {
            let _ = f.write_all(b"\n[riot] log limit reached; further output dropped\n").await;
            self.file = None;
            return;
        }
        self.written += chunk.len() as u64;
        let _ = f.write_all(chunk).await;
    }
}

async fn pump(mut r: impl AsyncRead + Unpin, sink: Arc<tokio::sync::Mutex<LogSink>>) {
    let mut buf = vec![0u8; 8192];
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 {
            break;
        }
        sink.lock().await.write(&buf[..n]).await;
    }
}

/// 沙箱页地址的分发（见模块头）。`path` 是请求路径（未解码），`origin` 是
/// 这个协议自己的 origin（`riot-widget://localhost` 之类），给应用界面的
/// CSP 放开它用。
pub enum Route {
    /// 普通组件的沙箱页。
    Frame,
    /// 应用界面的沙箱页。
    AppFrame,
    /// 应用包里的文件。
    File(PathBuf),
    /// 转给服务端：应用 id 和服务端那边的路径（含查询串）。
    Server { id: String, path: String },
    NotFound,
}

impl AppHost {
    pub fn route(&self, root: &Path, path: &str, query: Option<&str>) -> Route {
        let Some(rest) = path.strip_prefix("/app/") else {
            return Route::Frame;
        };
        let mut parts = rest.splitn(3, '/');
        let (Some(id), Some(token)) = (parts.next(), parts.next()) else {
            return Route::NotFound;
        };
        if !self.token_ok(id, token) {
            return Route::NotFound;
        }
        let tail = parts.next().unwrap_or_default();
        if tail.is_empty() {
            return Route::AppFrame;
        }
        if let Some(server_path) = tail.strip_prefix("_server").filter(|p| p.is_empty() || p.starts_with('/')) {
            let mut path = server_path.to_owned();
            if let Some(q) = query {
                path.push('?');
                path.push_str(q);
            }
            return Route::Server { id: id.to_owned(), path };
        }
        let rel = percent_encoding::percent_decode_str(tail).decode_utf8_lossy();
        match crate::apps::package_file(root, id, &rel) {
            Some(p) => Route::File(p),
            None => Route::NotFound,
        }
    }
}

/// 按扩展名猜内容类型。ES 模块要求脚本的类型对，猜错整个模块加载失败。
pub fn content_type(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps_root() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("apps");
        std::fs::create_dir_all(&root).expect("建");
        (tmp, root)
    }

    /// 不带对的令牌，什么都拿不到：组件和应用同一个 origin，令牌是唯一的门。
    #[test]
    fn 路由认令牌() {
        let (_t, root) = apps_root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        std::fs::write(Path::new(&a.dir).join("app.js"), "1").expect("写");
        let host = AppHost::default();
        let tok = host.token(&a.id).expect("令牌");
        let p = |s: &str| format!("/app/{}/{}", a.id, s);
        assert!(matches!(host.route(&root, &p(&format!("{tok}/")), None), Route::AppFrame));
        assert!(matches!(host.route(&root, &p(&format!("{tok}/app.js")), None), Route::File(_)));
        assert!(matches!(host.route(&root, &p("wrong/app.js"), None), Route::NotFound));
        assert!(matches!(host.route(&root, "/", None), Route::Frame));
        match host.route(&root, &p(&format!("{tok}/_server/api/x")), Some("q=1")) {
            Route::Server { id, path } => {
                assert_eq!(id, a.id);
                assert_eq!(path, "/api/x?q=1");
            }
            _ => panic!("该转给服务端"),
        }
        // `_serverless.js` 是个普通文件，不是转发前缀。
        std::fs::write(Path::new(&a.dir).join("_serverless.js"), "1").expect("写");
        assert!(matches!(host.route(&root, &p(&format!("{tok}/_serverless.js")), None), Route::File(_)));
    }

    /// 令牌对了也只给能分享的文件。
    #[test]
    fn 不给私有文件和跳出目录的路径() {
        let (_t, root) = apps_root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        let dir = Path::new(&a.dir);
        std::fs::write(dir.join(".env"), "KEY=1").expect("写");
        let host = AppHost::default();
        let tok = host.token(&a.id).expect("令牌");
        for bad in [".env", "AGENTS.md", ".git/config", "../apps-consent.json", "%2e%2e/x", "a//b", "dir\\..\\x"] {
            let path = format!("/app/{}/{tok}/{bad}", a.id);
            assert!(matches!(host.route(&root, &path, None), Route::NotFound), "{bad} 不该给");
        }
    }

    /// 沙箱里的服务端：写得进自己的数据目录，写不进源码目录（改自己的代码、
    /// 别的应用都不该是服务端能做的事）。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn 服务端关在沙箱里() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            eprintln!("没有 python3，跳过");
            return;
        }
        // 不能放系统临时目录：临时目录本来就在服务端的可写表里，测不出
        // 「源码目录写不进」。target/ 不在任何可写表里。
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target")
            .join(format!("app-host-sbx-{}", std::process::id()));
        let root = base.join("apps");
        std::fs::create_dir_all(&root).expect("建");
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        let dir = Path::new(&a.dir).to_path_buf();
        let cleanup = scopeguard_dir(base.clone());
        std::fs::write(
            dir.join("server.py"),
            "import os\n\
             def tryw(p):\n\
             \x20   try:\n\
             \x20       open(p, 'w').write('x'); return 'ok'\n\
             \x20   except Exception as e:\n\
             \x20       return 'denied'\n\
             print('data=' + tryw(os.path.join(os.environ['RIOT_APP_DATA'], 'probe.txt')), flush=True)\n\
             print('src=' + tryw('probe.txt'), flush=True)\n",
        )
        .expect("写");
        std::fs::write(dir.join("app.json"), r#"{"name":"x","server":{"command":["python3","server.py"]}}"#).expect("写");
        let host = AppHost::default();
        host.start(&root, &a.id, SandboxMode::WorkspaceWrite).await.expect("起");
        let log = log_path(&root, &a.id);
        let mut text = String::new();
        for _ in 0..50 {
            text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.contains("src=") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        host.stop_all().await;
        assert!(text.contains("data=ok"), "数据目录该写得进：{text}");
        assert!(text.contains("src=denied"), "源码目录该写不进：{text}");
        assert!(!dir.join("probe.txt").exists());
        drop(cleanup);
    }

    /// 出作用域删目录（断言失败也删）。
    #[cfg(target_os = "macos")]
    fn scopeguard_dir(p: PathBuf) -> impl Drop {
        struct Rm(PathBuf);
        impl Drop for Rm {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        Rm(p)
    }

    /// 真起一个服务端、真转发一次：端口、环境变量、日志、停掉都要对。
    #[cfg(unix)]
    #[tokio::test]
    async fn 服务端起停和转发() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            eprintln!("没有 python3，跳过");
            return;
        }
        let (_t, root) = apps_root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        let dir = Path::new(&a.dir);
        std::fs::write(
            dir.join("server.py"),
            "import os, http.server\n\
             class H(http.server.BaseHTTPRequestHandler):\n\
             \x20   def do_POST(self):\n\
             \x20       n = int(self.headers.get('content-length', 0))\n\
             \x20       body = self.rfile.read(n)\n\
             \x20       out = (self.path + ' ' + body.decode() + ' ' + os.environ['RIOT_APP_DATA']).encode()\n\
             \x20       self.send_response(201); self.end_headers(); self.wfile.write(out)\n\
             print('listening', flush=True)\n\
             http.server.HTTPServer(('127.0.0.1', int(os.environ['PORT'])), H).serve_forever()\n",
        )
        .expect("写");
        std::fs::write(dir.join("app.json"), r#"{"name":"x","server":{"command":["python3","server.py"]}}"#).expect("写");
        let host = AppHost::default();
        // 这台电脑没确认过的应用（导入的、拷进来的）：不起。
        crate::apps::edit_consent(&root, &a.id, |c| c.trusted = false).expect("改");
        let st = host.start(&root, &a.id, SandboxMode::Off).await.expect("状态");
        assert!(matches!(st.state, ServerState::Untrusted { .. }), "没确认过不起：{st:?}");
        crate::apps::trust(&root, &a.id).expect("信任");
        // 用户在权限页把后台服务关了：也不起。
        crate::app_perms::set(&root, &a.id, "server", false).expect("关");
        let st = host.start(&root, &a.id, SandboxMode::Off).await.expect("状态");
        assert!(matches!(st.state, ServerState::Off { .. }), "关掉了不起：{st:?}");
        crate::app_perms::set(&root, &a.id, "server", true).expect("开");
        let st = host.start(&root, &a.id, SandboxMode::Off).await.expect("起");
        assert!(matches!(st.state, ServerState::Running { .. }), "{st:?}");
        let res = host
            .proxy(
                &a.id,
                ProxyRequest {
                    method: "POST".into(),
                    path_and_query: "/api/items?x=1".into(),
                    headers: vec![("content-type".into(), b"text/plain".to_vec())],
                    body: b"hello".to_vec(),
                },
            )
            .await;
        let body = String::from_utf8_lossy(&res.body).into_owned();
        assert_eq!(res.status, 201, "{body}");
        assert!(body.starts_with("/api/items?x=1 hello "), "{body}");
        assert!(body.contains("app-data"), "数据目录经环境变量给到：{body}");
        let log = std::fs::read_to_string(log_path(&root, &a.id)).expect("日志");
        assert!(log.contains("listening"), "{log}");
        // 跑着的时候清空日志：之后的输出从头接着写，前面不能有一段 NUL。
        AppHost::log_clear(&root, &a.id).expect("清除");
        let again = ProxyRequest {
            method: "POST".into(),
            path_and_query: "/again".into(),
            headers: vec![],
            body: vec![],
        };
        assert_eq!(host.proxy(&a.id, again).await.status, 201);
        let mut log = String::new();
        for _ in 0..50 {
            log = std::fs::read_to_string(log_path(&root, &a.id)).expect("日志");
            if log.contains("/again") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(log.contains("/again") && !log.contains('\0') && !log.contains("listening"), "{log:?}");
        let page = AppHost::log_page(&root, &a.id, 1, 300).expect("一页");
        assert_eq!((page.page, page.pages), (1, 1));
        assert!(page.text.contains("/again"));
        // agent 改了命令：已信任的应用不另问，按新命令重启。
        std::fs::write(dir.join("app.json"), r#"{"name":"x","server":{"command":["python3","-u","server.py"]}}"#).expect("写");
        host.restart_if_running(&root, &a.id, SandboxMode::Off).await;
        let st = host.status(&root, &a.id).await.expect("状态");
        assert!(
            matches!(&st.state, ServerState::Running { command, .. } if command.iter().any(|c| c == "-u")),
            "{st:?}"
        );
        host.stop_all().await;
    }
}
