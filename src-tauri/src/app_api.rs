//! 应用的后台服务回头调 Riot 的本机接口（docs/APPS.md §4.2 的「服务端」一列、
//! §6 的后台常驻）。
//!
//! 后台服务是个独立的进程，够不着界面那套 `riot.*`。常驻的服务（没人开着
//! 界面）要发一条到价提醒、把最新的数字放到菜单栏上、让模型写一段点评，得有
//! 一条自己的路 —— 就是这里：宿主在本机回环上开一个监听，起服务时把地址放进
//! 它的环境变量 `RIOT_API_URL`。服务往这个地址下面 POST JSON：
//!
//! | 路径 | 请求体 | 要的权限 |
//! |---|---|---|
//! | `/notify` | `{ "title", "body" }` | `notifications` |
//! | `/menubar` | `{ "title", "tooltip" }`，`title` 给 null 就收走 | `menubar` |
//! | `/ai/complete` | `{ "system", "messages", "maxTokens" }` → `{ "text" }` | `ai` |
//!
//! 能不能用和界面是同一套判断（清单声明了、这台电脑信任这个应用、用户没关，
//! `app_perms::check_use`），通知的频率也是同一份 —— 换一条路进来不多出权力。
//!
//! `[约束]` 认的是地址里的令牌：`…/app/<id>/<令牌>`，每次起服务现发一枚、
//! 停了作废（[`crate::app_host::AppHost::server_token_ok`]）。监听只绑
//! 127.0.0.1、端口随机；本机别的程序、浏览器里的网页不知道令牌，发来的请求
//! 一律 404。
//!
//! `[取舍]` 令牌放在环境变量里，同一个用户名下的别的进程读得到（`ps e`），
//! 一个应用的后台服务因此有办法冒用另一个应用的名义发通知、调模型。
//! 挡不住，也不值得为它另造一条传令牌的路：应用都是用户自己信任过的，冒用
//! 换不来它本来没有的权力（每一项仍要对方声明过、没被关），每次调用也都记在
//! 被冒用那个应用的活动记录里。
//!
//! 「隔离并禁止联网」那一档下后台服务连不出去，这个接口也连不上。

// 起监听是真实的网络操作。
#![allow(clippy::disallowed_methods)]

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;

use crate::HostError;
use crate::app_host::MenuSource;
use crate::state::AppState;

/// 起监听，把地址交给 [`crate::app_host::AppHost`]（之后起的后台服务才拿得到
/// `RIOT_API_URL`）。返回监听的地址（`http://127.0.0.1:<端口>`）。
pub async fn start(state: AppState) -> std::io::Result<String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}", listener.local_addr()?);
    state.app_host().set_api_base(base.clone());
    let router = Router::new()
        .route("/app/{id}/{token}/notify", post(notify))
        .route("/app/{id}/{token}/menubar", post(menubar))
        .route("/app/{id}/{token}/ai/complete", post(ai_complete))
        // 请求体不设上限：模型请求多长由应用定（app_ai 的 `[取舍]`）。axum 默认
        // 的 2 MB 上限也关掉 —— 换来的是下面每个处理函数都**先验令牌再读请求体**
        // （[`body_of`]），不知道令牌的人塞不进任何东西。
        .layer(DefaultBodyLimit::disable())
        .with_state(state);
    crate::ipc::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::warn!(error = %e, "应用后台服务的本机接口停了");
        }
    });
    Ok(base)
}

/// 失败：状态码给程序分支用，`error` 是键，`message` 是给人（和排错的 agent）
/// 看的那一句。
fn fail(e: &HostError) -> Response {
    let ui = e.to_ui();
    let status = match ui.key() {
        "host.apps.untrusted" | "host.apps.undeclaredPermission" | "host.apps.permissionOffKey" => StatusCode::FORBIDDEN,
        "host.apps.notifyTooFast" | "host.apps.menubarFull" => StatusCode::TOO_MANY_REQUESTS,
        "host.apps.aiBadRequest" | "host.apps.badRequest" => StatusCode::BAD_REQUEST,
        "host.apps.menubarUnsupported" | "host.apps.notifyUnsupported" => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = serde_json::json!({ "error": ui.key(), "message": ui.to_string() });
    (status, axum::Json(body)).into_response()
}

fn bad_request(why: impl std::fmt::Display) -> Response {
    fail(&HostError::from(riot_protocol::ui_error!("host.apps.badRequest"; why)))
}

/// 地址里的令牌对不对。不对一律 404：不告诉来的人这个应用存不存在。
fn authed(state: &AppState, id: &str, token: &str) -> bool {
    crate::apps::check_id(id).is_ok() && state.app_host().server_token_ok(id, token)
}

/// 验过令牌之后才读请求体。
///
/// `[约束]` 顺序不能反。请求体没有大小上限，先读再验的话，本机任何一个程序
/// （不知道令牌的）都能往这个端口灌任意多的数据，全进宿主的内存。
async fn body_of(state: &AppState, id: &str, token: &str, body: Body) -> Result<Bytes, Box<Response>> {
    if !authed(state, id, token) {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    axum::body::to_bytes(body, usize::MAX).await.map_err(|e| Box::new(bad_request(e)))
}

/// 请求体按 JSON 读。读不出来的错误应答装箱：`Response` 很大，不装箱的话每个
/// `Result` 都跟着这么大。
fn parse<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| Box::new(bad_request(e)))
}

#[derive(Deserialize)]
struct NotifyBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
}

async fn notify(State(state): State<AppState>, Path((id, token)): Path<(String, String)>, body: Body) -> Response {
    let body = match body_of(&state, &id, &token, body).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let req: NotifyBody = match parse(&body) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    match state.app_server_notify(&id, &req.title, &req.body).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(&e),
    }
}

#[derive(Deserialize)]
struct MenubarBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    tooltip: Option<String>,
}

async fn menubar(State(state): State<AppState>, Path((id, token)): Path<(String, String)>, body: Body) -> Response {
    let body = match body_of(&state, &id, &token, body).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let req: MenubarBody = match parse(&body) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    match state.app_menubar_set(&id, req.title, req.tooltip, MenuSource::Server).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(&e),
    }
}

async fn ai_complete(State(state): State<AppState>, Path((id, token)): Path<(String, String)>, body: Body) -> Response {
    let body = match body_of(&state, &id, &token, body).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let req: crate::app_ai::Request = match parse(&body) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    match state.app_complete(&id, req).await {
        Ok(text) => axum::Json(serde_json::json!({ "text": text })).into_response(),
        Err(e) => fail(&e),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// 一个声明了 `permissions` 的应用，和它的后台服务拿到的 `RIOT_API_URL`。
    async fn setup(tag: &str, permissions: &str) -> (AppState, String, String) {
        let dir = std::env::temp_dir().join(format!("riot-app-api-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建");
        let state = AppState::restore_at(dir.join("config.json"));
        let root = state.apps_dir();
        std::fs::create_dir_all(&root).expect("建应用根");
        let app = crate::apps::create(&root, "看盘", "", "<p/>", vec![], "new").expect("建");
        std::fs::write(
            Path::new(&app.dir).join("app.json"),
            format!(r#"{{"name":"看盘","permissions":{permissions}}}"#),
        )
        .expect("写");
        start(state.clone()).await.expect("监听");
        let url = state.app_host().mint_api_url(&app.id).expect("监听起来了就有地址");
        (state, app.id, url)
    }

    /// 只要状态码的 POST。
    async fn post_raw(url: &str, body: String) -> reqwest::Response {
        reqwest::Client::new()
            .post(url)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .expect("发得出去")
    }

    async fn post(url: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let res = post_raw(url, body.to_string()).await;
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
    }

    /// 后台服务发通知：和界面同一套权限，标题前面带应用名。
    #[tokio::test]
    async fn 后台服务发通知() {
        let (state, id, url) = setup("notify", r#"{"notifications":{"reason":"到价提醒"}}"#).await;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        state.app_host().set_notifier(move |title, body| {
            log.lock().expect("锁").push((title.to_owned(), body.to_owned()));
        });

        let (status, _) = post(&format!("{url}/notify"), serde_json::json!({ "title": "到价", "body": "茅台 1800" })).await;
        assert_eq!(status, 204);
        assert_eq!(*sent.lock().expect("锁"), vec![("看盘 · 到价".to_owned(), "茅台 1800".to_owned())]);

        // 发得太勤：拒，不弹。
        let (status, err) = post(&format!("{url}/notify"), serde_json::json!({ "title": "又一条" })).await;
        assert_eq!((status, err["error"].as_str()), (429, Some("host.apps.notifyTooFast")));
        assert_eq!(sent.lock().expect("锁").len(), 1);

        // 没有标题、不是 JSON：400。
        let (status, _) = post(&format!("{url}/notify"), serde_json::json!({ "body": "x" })).await;
        assert_eq!(status, 400);
        assert_eq!(post_raw(&format!("{url}/notify"), "not json".into()).await.status().as_u16(), 400);

        // 活动记录里记了一笔。
        let root = state.apps_dir();
        let acts = crate::app_perms::activity(&root, &id, 0, 10).expect("记录").items;
        assert_eq!((acts[0].kind.as_str(), acts[0].target.as_str(), acts[0].detail.as_str()), ("notifications", "到价", "sent"));
    }

    /// 换一条路进来不多出权力：没声明的、被关掉的照样拒；令牌不对的什么都不认。
    #[tokio::test]
    async fn 权限和界面同一套_令牌不对一律不认() {
        let (state, id, url) = setup("gate", r#"{"menubar":{}}"#).await;
        state.app_host().attach_tray();
        state.app_host().set_notifier(|_, _| {});

        // 清单里没声明通知。
        let (status, err) = post(&format!("{url}/notify"), serde_json::json!({ "title": "x" })).await;
        assert_eq!((status, err["error"].as_str()), (403, Some("host.apps.undeclaredPermission")));
        // 没声明模型：请求还没发就拒了。请求体多大都读得进来（这里 3 MB，超过
        // axum 默认的 2 MB）—— 拒它的是权限，不是大小。
        let ask = serde_json::json!({ "messages": [{ "role": "user", "content": "长".repeat(1_000_000) }] });
        let (status, err) = post(&format!("{url}/ai/complete"), ask).await;
        assert_eq!((status, err["error"].as_str()), (403, Some("host.apps.undeclaredPermission")));

        // 声明了菜单栏：放得上去，记着是后台服务设的。
        let (status, _) = post(&format!("{url}/menubar"), serde_json::json!({ "title": "1800.5 ▲", "tooltip": "贵州茅台" })).await;
        assert_eq!(status, 204);
        let items = state.app_host().menubar_items();
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].0.as_str(), items[0].1.title.as_str(), items[0].1.name.as_str()), (id.as_str(), "1800.5 ▲", "看盘"));
        // 界面卸载收的是界面设的那一项，这一项不动；后台服务自己能收。
        state.app_host().menubar_clear(&id, Some(MenuSource::Ui));
        assert_eq!(state.app_host().menubar_items().len(), 1);
        let (status, _) = post(&format!("{url}/menubar"), serde_json::json!({ "title": null })).await;
        assert_eq!(status, 204);
        assert!(state.app_host().menubar_items().is_empty());

        // 用户在权限页关掉：拒。
        crate::app_perms::set(&state.apps_dir(), &id, "menubar", false).expect("关");
        let (status, err) = post(&format!("{url}/menubar"), serde_json::json!({ "title": "x" })).await;
        assert_eq!((status, err["error"].as_str()), (403, Some("host.apps.permissionOffKey")));

        // 令牌不对、别的应用的 id、停了之后的旧令牌：一律 404。
        let base = url.rsplit_once('/').expect("有令牌").0;
        for bad in [format!("{base}/wrong-token/menubar"), url.replace(&id, "app-other") + "/menubar"] {
            assert_eq!(post(&bad, serde_json::json!({ "title": "x" })).await.0, 404, "{bad}");
        }
        state.app_host().stop(&id).await;
        let (status, _) = post(&format!("{url}/menubar"), serde_json::json!({ "title": "x" })).await;
        assert_eq!(status, 404, "服务停了，它的令牌作废");
    }

    /// 真起一个后台服务，让它照着环境变量里的地址回头调 Riot：连得上（macOS 上
    /// 是关在沙箱里连的），菜单栏项和通知都落到宿主。
    ///
    /// 这是整条链路唯一真跑的地方：起服务时发令牌、地址进环境变量、沙箱放不
    /// 放本机回环、监听认不认令牌 —— 哪一环不对，常驻的服务就是个哑巴。
    #[cfg(unix)]
    #[tokio::test]
    async fn 真的后台服务回头调得通() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            eprintln!("没有 python3，跳过");
            return;
        }
        let (state, id, _) = setup("live", r#"{"menubar":{},"notifications":{}}"#).await;
        state.app_host().attach_tray();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        state.app_host().set_notifier(move |title, body| {
            log.lock().expect("锁").push((title.to_owned(), body.to_owned()));
        });
        let root = state.apps_dir();
        let dir = root.join(&id);
        std::fs::write(
            dir.join("server.py"),
            "import os, json, time, urllib.request\n\
             def post(path, body):\n\
             \x20   req = urllib.request.Request(os.environ['RIOT_API_URL'] + path, data=json.dumps(body).encode(),\n\
             \x20       headers={'content-type': 'application/json'}, method='POST')\n\
             \x20   try:\n\
             \x20       with urllib.request.urlopen(req, timeout=5) as r:\n\
             \x20           print(path, r.status, flush=True)\n\
             \x20   except Exception as e:\n\
             \x20       print(path, 'failed', e, flush=True)\n\
             post('/menubar', {'title': '1800.5', 'tooltip': 'moutai'})\n\
             post('/notify', {'title': 'alert', 'body': 'price hit'})\n\
             time.sleep(30)\n",
        )
        .expect("写");
        std::fs::write(
            dir.join("app.json"),
            r#"{"name":"看盘","server":{"command":["python3","server.py"]},"permissions":{"menubar":{},"notifications":{}}}"#,
        )
        .expect("写");
        // macOS 上真进沙箱：这条路在沙箱里通不通是要验的那一半。
        let mode = if cfg!(target_os = "macos") {
            crate::config::SandboxMode::WorkspaceWrite
        } else {
            crate::config::SandboxMode::Off
        };
        state.app_host().start(&root, &id, mode).await.expect("起");
        let mut done = false;
        for _ in 0..100 {
            if !state.app_host().menubar_items().is_empty() && !sent.lock().expect("锁").is_empty() {
                done = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let server_log = std::fs::read_to_string(crate::apps::data_dir(&root, &id).join("logs/server.log")).unwrap_or_default();
        assert!(done, "后台服务没调通 Riot：{server_log}");
        let items = state.app_host().menubar_items();
        assert_eq!((items[0].1.title.as_str(), items[0].1.tooltip.as_str()), ("1800.5", "moutai"));
        assert_eq!(*sent.lock().expect("锁"), vec![("看盘 · alert".to_owned(), "price hit".to_owned())]);
        state.app_host().stop_all().await;
        assert!(state.app_host().menubar_items().is_empty());
    }

    /// 没有桌面壳的宿主（riot-server）：菜单栏、通知如实说不支持。
    #[tokio::test]
    async fn 没有桌面壳时如实报不支持() {
        let (_state, _id, url) = setup("headless", r#"{"menubar":{},"notifications":{}}"#).await;
        let (status, err) = post(&format!("{url}/menubar"), serde_json::json!({ "title": "x" })).await;
        assert_eq!((status, err["error"].as_str()), (501, Some("host.apps.menubarUnsupported")));
        let (status, err) = post(&format!("{url}/notify"), serde_json::json!({ "title": "x" })).await;
        assert_eq!((status, err["error"].as_str()), (501, Some("host.apps.notifyUnsupported")));
    }
}
