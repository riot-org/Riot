//! HTTP 层：静态资源 + WebSocket 升级。
//!
//! 网页版加载的是**和桌面窗口同一份**前端产物：桌面正式包里它嵌在可执行
//! 文件里（`tauri::generate_context!`），开发模式下 Tauri 的 asset resolver
//! 退回读 `dist/` 目录；`riot-server` 直接读磁盘上的 `dist/`（见 [`super::Assets`]）。
//! 所以没有第二套构建、没有第二份 HTML —— 桌面能用的界面网页就能用。开发时
//! `dist/` 还没建出来的话，`/` 跳到 Vite 的 devUrl，那边的 `/ws` 由
//! `vite.config.ts` 反代回这里。

// 宿主层：真实 socket。见 clippy.toml。
#![allow(clippy::disallowed_methods)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get};
use tokio::io::AsyncReadExt as _;
use tokio::sync::watch;
use tokio_util::io::ReaderStream;

use super::{HostCtx, Remote, Shared, conn};

#[derive(Clone)]
struct Ctx {
    host: HostCtx,
    remote: Remote,
    shared: Arc<Shared>,
    /// 服务要停了(关开关、换端口):翻成 true,每条连接看到就自己退出。
    kick: watch::Receiver<bool>,
}

/// 网页版自己的 CSP。
///
/// 不复用 `tauri.conf.json` 里的那条：它放行的是 `ipc:`、`http://ipc.localhost`
/// 这些只在 webview 里存在的源；这里要放行的是回自己的 WebSocket。
/// `'self'` 在 CSP3 里覆盖同源 ws/wss，但 Safari 直到近两年才跟上，显式写
/// `ws: wss:` 免得旧 iOS 上连不上却一个字都不报。
const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; \
    worker-src 'self' blob:; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; \
    font-src 'self' data:; media-src 'self' blob: data:; \
    connect-src 'self' ws: wss: data: blob:; frame-src 'self'; frame-ancestors 'none'";

pub fn router(
    host: HostCtx,
    remote: Remote,
    shared: Arc<Shared>,
    kick: watch::Receiver<bool>,
) -> Router {
    Router::new()
        .route("/ws", get(ws_upgrade))
        .route("/healthz", get(|| async { "ok" }))
        .route("/__riot_media/{ticket}", get(media))
        // `any`：应用界面经 `/__riot_widget/…/_server/` 发给服务端的不只 GET。
        // 别的路径不看方法，照常回静态资源。
        .fallback(any(static_asset))
        .with_state(Ctx {
            host,
            remote,
            shared,
            kick,
        })
}

/// WebSocket 握手。这里只做**来源**校验；令牌在连接建立后的第一帧里验
/// （浏览器的 WebSocket API 设不了请求头，令牌放 URL 又会进日志）。
async fn ws_upgrade(
    State(ctx): State<Ctx>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !super::auth::origin_allowed(origin, host, &ctx.shared.allowed_origins) {
        tracing::warn!(?origin, ?host, %peer, "远程连接来源不匹配，拒绝握手");
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    // 限速按谁记账：配了放行 origin = 用户明确处于反向代理后，看 X-Forwarded-For；
    // 否则就是 TCP 对端（见 auth::client_ip）。
    let client = super::auth::client_ip(
        peer.ip(),
        headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()),
        !ctx.shared.allowed_origins.is_empty(),
    );
    let host = ctx.host.clone();
    let remote = ctx.remote.clone();
    let shared = Arc::clone(&ctx.shared);
    let kick = ctx.kick.clone();
    ws.on_upgrade(move |socket| conn::serve(socket, host, remote, shared, client, kick))
}

/// 转给服务端的请求体最多多大。
const FRAME_BODY_MAX: usize = 32 * 1024 * 1024;

/// 沙箱页和应用界面（见 [`crate::widget_frame::respond`]）。
async fn widget_frame(ctx: &Ctx, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().strip_prefix("/__riot_widget").unwrap_or_default();
    let path = if path.is_empty() { "/" } else { path }.to_owned();
    // 两个头都会原样拼进 CSP（应用界面放开自己的 origin）。不收窄的话，带个
    // `; sandbox allow-scripts allow-same-origin` 就能改写策略 —— 经过缓存或
    // 不清洗转发头的代理时，改写过的策略会落到别人头上。只认长得像主机名 / 协议的。
    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c)))
        .unwrap_or("localhost");
    let scheme = match parts
        .headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    let Ok(body) = axum::body::to_bytes(body, FRAME_BODY_MAX).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let res = crate::widget_frame::respond(
        &ctx.host.state,
        crate::widget_frame::FrameRequest {
            path,
            query: parts.uri.query().map(str::to_owned),
            origin: format!("{scheme}://{host}"),
            method: parts.method.as_str().to_owned(),
            headers: parts.headers.iter().map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec())).collect(),
            body: body.to_vec(),
        },
    )
    .await;
    let mut b = Response::builder().status(res.status);
    for (k, v) in &res.headers {
        b = b.header(k.as_str(), v.as_str());
    }
    b.body(Body::from(res.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// 音视频边播边读（见 [`crate::media`]）。和应用界面一样不验远程令牌 ——
/// `<video>` 带不上 —— 门是地址里那枚票，只发给验过身份的连接。
async fn media(State(ctx): State<Ctx>, UrlPath(ticket): UrlPath<String>, req: Request) -> Response {
    let range = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok());
    let reply = crate::media::respond(&ctx.host.state, req.method().as_str(), &ticket, range, None).await;
    let mut b = Response::builder().status(reply.status);
    for (k, v) in &reply.headers {
        b = b.header(*k, v.as_str());
    }
    let body = match reply.body {
        Some((file, count)) => Body::from_stream(ReaderStream::with_capacity(file.take(count), 64 * 1024)),
        None => Body::empty(),
    };
    b.body(body).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// 静态资源：从 [`super::Assets`] 取，找不到的路径回 index.html
/// （单页应用的路由都在前端）。
async fn static_asset(State(ctx): State<Ctx>, req: Request) -> Response {
    let uri: &Uri = req.uri();
    let path = uri.path().to_owned();
    let assets = &ctx.host.assets;

    // 组件沙箱页（见 widget_frame）：自己的 CSP。
    //
    // `[约束]` 不能加 `frame-ancestors 'self'`：iframe 是 sandbox 的不透明
    // origin，'self' 解析成它自己，和父页面永远对不上 —— 整页被拦、一行
    // 脚本都不跑。这一页只是个空壳桥接，内容都由嵌它的页面发进来，被谁
    // 嵌都没有可利用的东西，所以不限制。
    // 放在开发重定向之前 —— 它不是前端产物，Vite 那边没有这一页。
    //
    // `/__riot_widget/app/<id>/<令牌>/…` 是应用界面：文件和服务端转发（见
    // app_host）。这一段不验远程令牌 —— iframe 带不上 —— 门是地址里那枚
    // 应用令牌，只发给验过身份的连接（`app_frame_token` 走 WebSocket）。
    if path == "/__riot_widget" || path.starts_with("/__riot_widget/") {
        return widget_frame(&ctx, req).await;
    }

    // 开发模式（`tauri dev`）：前端在 Vite 那边热更新，磁盘上的 dist/ 多半
    // 是上次 build 留下的陈货，端出去只会让人对着旧界面排查新代码。一律
    // 跳去 devUrl，那边的 /ws 反代回这里（见 vite.config.ts）。
    if let Some(dev) = assets.dev_redirect() {
        let target = match uri.path_and_query() {
            Some(pq) => format!("{}{}", dev.trim_end_matches('/'), pq.as_str()),
            None => dev,
        };
        return Redirect::temporary(&target).into_response();
    }

    // 目录请求（`/`）和没有扩展名的路径（单页应用的前端路由）都落到
    // index.html。正式包里 resolver 自己会这么兜；开发模式它读的是磁盘上的
    // dist/，对 `/` 会去 read 一个目录然后失败，所以这里先替它换成入口页。
    let is_route = path.ends_with('/') || !path.rsplit('/').next().unwrap_or("").contains('.');
    //
    // 查找放到阻塞线程上：`riot-server` 的 [`super::Assets`] 每次都读磁盘，
    // 几 MB 的 chunk 直接在 runtime 的工作线程上读，会把 WebSocket 推送和
    // 命令分发一起卡住。桌面那份在内存里，多一次线程切换无所谓。
    let lookup = Arc::clone(assets);
    let wanted = path.clone();
    let asset = tokio::task::spawn_blocking(move || {
        if is_route {
            lookup.get("/index.html")
        } else {
            lookup.get(&wanted).or_else(|| lookup.get("/index.html"))
        }
    })
    .await
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "static asset lookup panicked");
        None
    });
    let Some(asset) = asset else {
        // 开发模式、dist 没建：跳去 Vite。正式包里 index.html 一定在，
        // 走不到这里。
        if let Some(dev) = assets.missing_fallback() {
            return Redirect::temporary(&dev).into_response();
        }
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };

    let is_html = asset.mime.starts_with("text/html");
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, asset.mime.as_str())
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if is_html {
        resp = resp
            .header(header::CONTENT_SECURITY_POLICY, CSP)
            // 入口页每次都要新的 —— 它引用的 chunk 名带哈希，升级后旧入口
            // 会指向已经不存在的文件。
            .header(header::CACHE_CONTROL, "no-cache")
            .header("Referrer-Policy", "no-referrer");
    } else if path.starts_with("/assets/") {
        // Vite 产物带内容哈希，可以放心长缓存。
        resp = resp.header(header::CACHE_CONTROL, "public, max-age=31536000, immutable");
    } else {
        resp = resp.header(header::CACHE_CONTROL, "no-cache");
    }
    resp.body(Body::from(asset.bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
