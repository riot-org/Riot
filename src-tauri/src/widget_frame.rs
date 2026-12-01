//! 回答里 HTML/SVG 组件的沙箱页（`assets/widget-frame.html`）。
//!
//! 组件是模型写的 HTML 和脚本，必须和 Riot 的界面隔开：
//!
//! - **不同 origin**：桌面版走自定义协议 `riot-widget://`（Windows 上是
//!   `http://riot-widget.localhost`），网页版走远程服务的 `/__riot_widget`。
//!   iframe 再加 `sandbox="allow-scripts"`、不给 `allow-same-origin`，
//!   落到不透明 origin —— 碰不到界面的 DOM、存储和 IPC。
//! - **自己的 CSP**：不能用 `srcdoc`。srcdoc 继承父页面的 CSP，而界面的 CSP
//!   不许内联脚本，组件一行脚本都跑不了；要放开就得放开整个界面。这一页
//!   由响应头给它单独的一条：脚本只认内联和几个公共 CDN（模型画图常引
//!   Chart.js / D3），不许发请求、不许提交表单、不许再嵌框。
//!
//! 页面内容在前端仓库里只有一份，三处端出它：Tauri 协议（这里的
//! [`response`]）、远程服务的路由（remote/server.rs）、vite 开发服务器
//! （vite.config.ts 的插件，按同一条 CSP 端出）。

/// 沙箱页本体。
pub const HTML: &str = include_str!("../assets/widget-frame.html");

/// 沙箱页的 CSP。改这里要同步 vite.config.ts 里那份（开发服务器用）。
pub const CSP: &str = "default-src 'none'; \
    script-src 'unsafe-inline' https://cdn.jsdelivr.net https://cdnjs.cloudflare.com https://unpkg.com; \
    style-src 'unsafe-inline' https://fonts.googleapis.com https://cdn.jsdelivr.net; \
    font-src data: https://fonts.gstatic.com https://cdn.jsdelivr.net; \
    img-src data: blob:; media-src data: blob:; \
    connect-src 'none'; frame-src 'none'; form-action 'none'; base-uri 'none'";

/// 应用界面的 CSP：在 [`CSP`] 之上放开这个协议自己的 origin —— 应用按相对
/// 路径引用的脚本、样式、图片、字体，和 `_server/` 下的请求都在那里（见
/// app_host 模块头）。`'self'` 和明写的 origin 都给：沙箱 iframe 的 origin
/// 是不透明的，各家 WebView 对 `'self'` 怎么解释不一致，明写的那个兜底。
pub fn app_csp(origin: &str) -> String {
    let me = format!("'self' {origin}");
    format!(
        "default-src 'none'; \
         script-src 'unsafe-inline' {me} https://cdn.jsdelivr.net https://cdnjs.cloudflare.com https://unpkg.com; \
         style-src 'unsafe-inline' {me} https://fonts.googleapis.com https://cdn.jsdelivr.net; \
         font-src data: {me} https://fonts.gstatic.com https://cdn.jsdelivr.net; \
         img-src data: blob: {me}; media-src data: blob: {me}; \
         connect-src {me}; frame-src 'none'; form-action 'none'; base-uri 'none'"
    )
}

/// 应用包里的文件、服务端转发回来的响应带的 CSP：[`app_csp`] 加上 `sandbox`。
///
/// `[约束]` 这两类响应的内容是应用定的，而它们和沙箱页同一个 origin —— 网页版
/// 上那就是 Riot 界面自己的 origin。只靠 iframe 的 `sandbox` 属性隔离的话：
///
/// - 应用把自己的地址（`…/app/<id>/<令牌>/x.html`）交给 `riot.openLink`，
///   网页版用 `window.open` 开成顶层页面，那一页没有 iframe 的沙箱，脚本就
///   跑在 Riot 的 origin 里，读得到 `localStorage` 里的远程令牌。
/// - 应用让 iframe 自己跳到包里的另一个 HTML（或 `_server/` 下的页面），新
///   文档没有沙箱页那条 CSP，`connect-src` 的限制就没了 —— 没声明的域名、
///   用户关掉的域名都直接连，也不进活动记录。
///
/// 响应头里的 `sandbox` 不看是谁在加载：这份文档不管是被嵌着还是单独打开，
/// 都落到不透明 origin。标志和 iframe 上那个一致（只给脚本），嵌着的时候
/// 等于没变。对脚本、样式、图片这些子资源，这个头不起作用。
pub fn app_content_csp(origin: &str) -> String {
    format!("{}; sandbox allow-scripts", app_csp(origin))
}

/// 沙箱页那边来的一个请求（桌面协议、远程服务、开发服务器共用）。
pub struct FrameRequest {
    /// 不带沙箱页前缀的路径：桌面协议是原样的，远程服务剥掉 `/__riot_widget`。
    pub path: String,
    pub query: Option<String>,
    /// 应用界面的 CSP 要放开的 origin（`riot-widget://localhost`、
    /// `https://host:port`……）。
    pub origin: String,
    pub method: String,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

pub struct FrameResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// 沙箱页地址的分发。路由见 [`crate::app_host::AppHost::route`]：普通组件回
/// 这一页；应用界面回这一页加放宽的 CSP；应用的文件、服务端各走各的。
pub async fn respond(state: &crate::state::AppState, req: FrameRequest) -> FrameResponse {
    use crate::app_host::Route;
    let page = |csp: String| FrameResponse {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "text/html; charset=utf-8".into()),
            ("Content-Security-Policy".into(), csp),
            ("Cache-Control".into(), "no-cache".into()),
            ("X-Content-Type-Options".into(), "nosniff".into()),
        ],
        body: HTML.as_bytes().to_vec(),
    };
    let not_found = || FrameResponse { status: 404, headers: Vec::new(), body: Vec::new() };
    match state.app_host().route(&state.apps_dir(), &req.path, req.query.as_deref()) {
        Route::Frame => page(CSP.to_owned()),
        Route::AppFrame => page(app_csp(&req.origin)),
        Route::File(path) => match tokio::fs::read(&path).await {
            Ok(body) => FrameResponse {
                status: 200,
                headers: vec![
                    ("Content-Type".into(), crate::app_host::content_type(&path).into()),
                    ("Content-Security-Policy".into(), app_content_csp(&req.origin)),
                    ("Cache-Control".into(), "no-cache".into()),
                    ("X-Content-Type-Options".into(), "nosniff".into()),
                    // 界面是不透明 origin：ES 模块、字体都按跨源取，要这一行。
                    ("Access-Control-Allow-Origin".into(), "*".into()),
                ],
                body,
            },
            Err(_) => not_found(),
        },
        Route::Server { id, path } => {
            let csp = app_content_csp(&req.origin);
            let res = state
                .app_host()
                .proxy(
                    &id,
                    crate::app_host::ProxyRequest {
                        method: req.method,
                        path_and_query: path,
                        headers: req.headers,
                        body: req.body,
                    },
                )
                .await;
            // 服务端自己带的 CSP 不算数（它是应用的代码），换成宿主这一条。
            let mut headers: Vec<(String, String)> = res
                .headers
                .into_iter()
                .filter(|(k, _)| !k.to_ascii_lowercase().starts_with("content-security-policy"))
                .collect();
            headers.push(("Content-Security-Policy".into(), csp));
            FrameResponse { status: res.status, headers, body: res.body }
        }
        Route::NotFound => not_found(),
    }
}

/// 桌面版自定义协议：把 Tauri 的请求翻成 [`FrameRequest`]。
#[cfg(feature = "desktop")]
pub async fn serve(state: &crate::state::AppState, req: tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let (parts, body) = req.into_parts();
    let origin = format!(
        "{}://{}",
        parts.uri.scheme_str().unwrap_or("riot-widget"),
        parts.uri.authority().map_or("localhost", |a| a.as_str())
    );
    let res = respond(
        state,
        FrameRequest {
            path: parts.uri.path().to_owned(),
            query: parts.uri.query().map(str::to_owned),
            origin,
            method: parts.method.as_str().to_owned(),
            headers: parts.headers.iter().map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec())).collect(),
            body,
        },
    )
    .await;
    let mut b = tauri::http::Response::builder().status(res.status);
    for (k, v) in &res.headers {
        b = b.header(k.as_str(), v.as_str());
    }
    b.body(res.body).unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}
