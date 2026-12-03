//! 宿主 ↔ 真内核的端到端链路。
//!
//! 这是"双进程真的能跑"的证据:AppState(RPC 客户端)→ 真 riot-kernel
//! 进程 → 会话轮次 → 事件经 stdout / Coalescer 回流前端 channel。
//! 内核自己的 stdio_smoke 验证的是内核单侧;这里验证的是宿主这一半
//! (KernelClient、事件分发、崩溃后自动重启)接上之后的整体。
//!
//! 模型端点指向本进程里的假 401 服务器:认证失败是不可恢复错误,
//! 轮子立刻以 Done{Error} 结束 —— 不打真网络、不吃重试退避,
//! 但整条 HTTP → provider → 主循环 → 事件流的路都走过了。

#![cfg(unix)]
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use riot_host_lib::config::AppConfig;
use riot_host_lib::ipc::{Channel, InvokeResponseBody};
use riot_host_lib::state::AppState;

/// 确保内核二进制已构建(cargo test -p riot-host 不会连带 build 它)。
/// 运行期的嵌套 cargo build 没有锁冲突 —— test 运行时构建锁已释放。
fn ensure_kernel_built() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace 根")
        .to_path_buf();
    let bin = root.join("target/debug/riot-kernel");
    if bin.exists() {
        return;
    }
    let status = std::process::Command::new("cargo")
        .args(["build", "-p", "riot-kernel"])
        .current_dir(&root)
        .status()
        .expect("跑得动 cargo");
    assert!(status.success(), "内核二进制构建失败");
}

/// 一个只会回 401 的假模型端点。
///
/// 401 是不可恢复错误(认证失败不重试),轮子拿到它立刻收尾 ——
/// 测试快且确定,同时整条真实的 HTTP 栈都走过。
async fn fake_401_endpoint() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑本地端口");
    let addr = listener.local_addr().expect("有地址");
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let body =
                    r#"{"error":{"message":"e2e 假端点:key 无效","type":"invalid_request_error"}}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

fn test_config(base_url: &str) -> AppConfig {
    // 走 JSON 构造(和 config.json 同一形状),避免逐字段追 ProviderConfig
    // 的非公开细节。key 从环境变量来 —— 内容随便,能通过"非空"检查即可,
    // 假端点反正回 401。
    serde_json::from_str(&format!(
        r#"{{
            "providers": [{{
                "id": "e2e", "name": "e2e", "protocol": "openai",
                "baseUrl": "{base_url}",
                "models": ["fake-model"],
                "apiKeyEnv": "RIOT_E2E_FAKE_KEY"
            }}],
            "activeProvider": "e2e",
            "activeModel": "fake-model"
        }}"#
    ))
    .expect("测试配置该能解析")
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riot-e2e-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("建临时目录");
    d
}

/// 收集事件的前端 channel 替身。Channel 的回调拿到的是序列化后的 body,
/// 判断 Done 靠找 `"type":"done"`(AgentEvent 的 serde tag)。
fn done_probe() -> (Channel<riot_protocol::event::AgentEvent>, Arc<AtomicBool>) {
    let saw_done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&saw_done);
    let ch = Channel::new(move |body: InvokeResponseBody| {
        if let InvokeResponseBody::Json(s) = &body
            && s.contains(r#""type":"done""#)
        {
            flag.store(true, Ordering::SeqCst);
        }
        Ok(())
    });
    (ch, saw_done)
}

async fn eventually(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cond()
}

#[tokio::test]
async fn 完整链路_建会话_跑轮_done_事件回流() {
    ensure_kernel_built();
    // 豁免理由:测试进程自己的环境,值是假的。
    unsafe { std::env::set_var("RIOT_E2E_FAKE_KEY", "fake-key-for-e2e") };

    let base = fake_401_endpoint().await;
    let cfg_dir = temp_dir("link");
    let ws = temp_dir("link-ws");

    let state = AppState::restore_at(cfg_dir.join("config.json"));
    state.spawn_host_bridge();
    state.set_config(test_config(&base)).await;

    let info = state
        .create_session(ws.to_str().expect("utf8"))
        .await
        .expect("建会话(纯宿主,不需要内核)");

    let (ch, saw_done) = done_probe();
    assert!(
        state
            .attach_sink("webview:main", info.id.clone(), 1, ch)
            .await
    );

    // 这一步会:惰性水合(session.resume)→ 打包 TurnConfig → turn.submit
    // → 内核跑轮 → 401 → Done{Error} 经 event.agent 回流。
    let queued = state
        .send_turn(&info.id, "你好", vec![], vec![], None)
        .await
        .expect("提交该被内核接受");
    assert!(queued.is_none(), "空闲会话该直接开轮,不是排队");

    assert!(
        eventually(Duration::from_secs(20), || saw_done.load(Ordering::SeqCst)).await,
        "Done 事件该穿过 内核 stdout → KernelClient → Coalescer → channel 整条链路回来"
    );

    state.shutdown().await;
}

#[tokio::test]
async fn 内核关停后下一次调用自动重启() {
    ensure_kernel_built();
    unsafe { std::env::set_var("RIOT_E2E_FAKE_KEY", "fake-key-for-e2e") };

    let base = fake_401_endpoint().await;
    let cfg_dir = temp_dir("restart");
    let ws = temp_dir("restart-ws");

    let state = AppState::restore_at(cfg_dir.join("config.json"));
    state.spawn_host_bridge();
    state.set_config(test_config(&base)).await;
    let info = state
        .create_session(ws.to_str().expect("utf8"))
        .await
        .expect("会话");

    // 第一次触达:拉起内核(history 走 resume,不需要模型)。
    let h = state.history(&info.id).await.expect("第一次水合");
    assert!(h.messages.is_empty());

    // 内核进程退出(四步关闭)。宿主的死亡检测会把 hydrated 清掉。
    state.shutdown().await;

    // 下一次调用要能自动重启内核并重新水合 —— 用户视角:内核崩了,
    // 下一条操作照常工作,最多多等一个退避间隔。
    let h = state.history(&info.id).await.expect("重启后照常工作");
    assert!(h.messages.is_empty());

    state.shutdown().await;
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git 能跑");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn msg(id: &str, text: &str, user: bool) -> riot_protocol::message::Message {
    use riot_protocol::id::MessageId;
    use riot_protocol::message::{AssistantContent, Message, MessageMeta, UserContent};
    if user {
        Message::User {
            id: MessageId::from_raw(id),
            content: vec![UserContent::Text { text: text.into() }],
            meta: MessageMeta::default(),
        }
    } else {
        Message::Assistant {
            id: MessageId::from_raw(id),
            content: vec![AssistantContent::Text { text: text.into() }],
            usage: None,
            meta: MessageMeta::default(),
        }
    }
}

/// 宿主 + 真内核 + 真 git：分叉进 worktree，新会话的根在 worktree 里，原工作区
/// 未提交的改动带过去；分叉没做成不留 worktree；删会话按选择收尾。
#[tokio::test]
async fn 分叉进_worktree_失败不留痕迹_删会话按选择收尾() {
    ensure_kernel_built();
    let canon = |p| riot_permissions::fence::strip_verbatim(std::fs::canonicalize(p).unwrap());
    let cfg_dir = canon(temp_dir("fork-wt"));
    let ws = canon(temp_dir("fork-wt-ws"));
    let _ = std::fs::remove_dir_all(cfg_dir.join("worktrees"));
    let _ = std::fs::remove_dir_all(cfg_dir.join("sessions"));
    let _ = std::fs::remove_dir_all(ws.join(".git"));
    let root = ws.join("app");
    std::fs::create_dir_all(&root).unwrap();
    git(&ws, &["init", "-q"]);
    git(&ws, &["config", "user.email", "t@t"]);
    git(&ws, &["config", "user.name", "t"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-qm", "init"]);
    std::fs::write(root.join("a.txt"), "改过\n").unwrap();

    let store = riot_store::Transcripts::new(cfg_dir.join("sessions"));
    let log = store.open(riot_store::TranscriptMeta {
        id: riot_protocol::id::SessionId::from_raw("s1"),
        root: root.clone(),
        created_at_ms: 1,
    });
    log.append(&msg("u1", "登录", true));
    log.append(&msg("a1", "答一", false));
    log.append(&msg("u2", "二", true));
    log.append(&msg("a2", "答二", false));
    log.flush().await;

    let state = AppState::restore_at(cfg_dir.join("config.json"));
    state.spawn_host_bridge();

    let p = state.fork_preview("s1", "a1").await.expect("预览");
    assert_eq!((p.preview.turns, p.preview.latest), (1, false));
    assert_eq!(p.branch.as_deref(), Some("riot/fork-登录"));

    let out = state
        .fork_session("s1", "a1", true)
        .await
        .expect("分叉进 worktree");
    let w = out
        .session
        .forked_from
        .as_ref()
        .and_then(|f| f.worktree.clone())
        .expect("记了 worktree");
    assert!(w.path.starts_with(cfg_dir.join("worktrees")), "{w:?}");
    assert_eq!(w.branch, "riot/fork-登录");
    assert_eq!(w.project_root, root);
    assert_eq!(out.session.root, w.path.join("app").display().to_string());
    assert_eq!(
        std::fs::read_to_string(w.path.join("app/a.txt")).unwrap(),
        "改过\n",
        "未提交的改动带过去了"
    );
    assert_eq!(out.carried.as_ref().map(|c| c.copied), Some(1));
    assert!(
        out.files.as_ref().is_some_and(|f| f.stale),
        "没有切片：如实报文件没能回到分叉点"
    );

    // 分叉点不存在：内核拒绝，worktree 和分支都不留。
    assert!(state.fork_session("s1", "nope", true).await.is_err());
    let group = w.path.parent().unwrap();
    assert_eq!(std::fs::read_dir(group).unwrap().count(), 1);
    assert_eq!(git(&ws, &["branch", "--list", "riot/*"]).lines().count(), 1);

    // 有改动：不给选择时删会话留着 worktree，之后列成没有会话的。
    let st = state
        .worktree_status(&out.session.id)
        .await
        .unwrap()
        .expect("是 worktree 会话");
    assert!(!st.clean(), "{st:?}");
    state.delete_session(&out.session.id).await;
    assert!(w.path.exists(), "有改动的默认留着");
    let orphans = state.orphan_worktrees().await;
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].branch.as_deref(), Some("riot/fork-登录"));
    state
        .discard_orphan_worktree(orphans[0].path.to_str().unwrap())
        .await
        .expect("删孤儿");
    assert!(!w.path.exists());
    assert_eq!(
        git(&ws, &["branch", "--list", "riot/*"]),
        "",
        "没有新提交的分支一起删"
    );

    // 选了丢弃：目录和分支都没了。
    let out = state.fork_session("s1", "a1", true).await.expect("再分叉");
    let w = out.session.forked_from.unwrap().worktree.unwrap();
    state.delete_session_with(&out.session.id, Some(true)).await;
    assert!(!w.path.exists());
    assert_eq!(git(&ws, &["branch", "--list", "riot/*"]), "");
    assert_eq!(git(&ws, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "改过\n",
        "原工作区始终不动"
    );

    state.shutdown().await;
}

/// 一个会按 OpenAI 的流式格式回一句话的假模型端点。顺带记下收到的请求原文。
async fn fake_chat_endpoint(reply: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑本地端口");
    let addr = listener.local_addr().expect("有地址");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                // 读到请求体收齐为止（头里的 content-length 说了多长）。
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let want = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_owned()))
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= want {
                            break;
                        }
                    }
                }
                log.lock().expect("锁").push(String::from_utf8_lossy(&raw).into_owned());
                let chunk = serde_json::json!({
                    "id": "c1", "object": "chat.completion.chunk", "model": "fake-model",
                    "choices": [{ "index": 0, "delta": { "role": "assistant", "content": reply }, "finish_reason": null }]
                });
                let stop = serde_json::json!({
                    "id": "c1", "object": "chat.completion.chunk", "model": "fake-model",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15 }
                });
                let body = format!("data: {chunk}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

/// 应用界面里的 `riot.ai.complete` 的整条链路：宿主判权限和额度 → `app.complete`
/// → 真内核 → provider → HTTP → 回答交回、用量和活动记录落盘。
///
/// 守的是「给能力，不给秘密」那几条：没声明的调不了（请求根本不发）；发出去的
/// 请求不带任何工具；失败带着原因回来，也照样记一笔。
#[tokio::test]
async fn 应用调模型_声明了才发_回答和用量落到应用头上() {
    use riot_host_lib::app_ai::{self, Request, RequestMessage};
    ensure_kernel_built();
    // 豁免理由:测试进程自己的环境,值是假的。
    unsafe { std::env::set_var("RIOT_E2E_FAKE_KEY", "fake-key-for-e2e") };

    let (base, seen) = fake_chat_endpoint("震荡收涨。").await;
    let cfg_dir = temp_dir("app-ai");
    let state = AppState::restore_at(cfg_dir.join("config.json"));
    state.spawn_host_bridge();
    state.set_config(test_config(&base)).await;

    let root = state.apps_dir();
    std::fs::create_dir_all(&root).expect("建应用根");
    let app = riot_host_lib::apps::create(&root, "看盘", "", "<p/>", vec![], "new").expect("建应用");
    let ask = || Request {
        system: "你是点评员".into(),
        messages: vec![RequestMessage { role: "user".into(), content: "点评一下今天的行情".into() }],
        max_tokens: Some(200),
    };

    // 清单里没声明 ai：拒，而且一个请求都没发出去。
    let err = state.app_complete(&app.id, ask()).await.expect_err("没声明不能调");
    assert!(err.to_string().contains("host.apps.undeclaredPermission"), "{err}");
    assert!(seen.lock().expect("锁").is_empty(), "没声明的应用不该发出任何请求");

    // 声明了：回答原样回来。
    std::fs::write(
        std::path::Path::new(&app.dir).join("app.json"),
        r#"{"name":"看盘","permissions":{"ai":{"reason":"生成点评"}}}"#,
    )
    .expect("写清单");
    let text = state.app_complete(&app.id, ask()).await.expect("该成功");
    assert_eq!(text, "震荡收涨。");

    // 发给服务方的请求：带着应用的话和系统提示，不带任何工具。
    let sent = seen.lock().expect("锁").join("\n");
    assert!(sent.contains("点评一下今天的行情") && sent.contains("你是点评员"), "{sent}");
    assert!(!sent.contains("\"tools\""), "应用的模型调用不能带工具：{sent}");
    assert!(sent.contains("fake-key-for-e2e"), "密钥由宿主带上");

    // 用量和活动记录记在这个应用头上。
    let used = app_ai::usage(&root, &app.id, &app_ai::today());
    assert_eq!((used.calls, used.input_tokens, used.output_tokens), (1, 12, 3));
    let acts = riot_host_lib::app_perms::activity(&root, &app.id, 0, 10).expect("记录").items;
    assert_eq!(
        acts.iter().map(|a| (a.kind.as_str(), a.target.as_str(), a.detail.as_str())).collect::<Vec<_>>(),
        vec![("ai", "fake-model", "ok")]
    );

    // 用户在权限页关掉：拒，不再发请求。
    riot_host_lib::app_perms::set(&root, &app.id, "ai", false).expect("关掉");
    let before = seen.lock().expect("锁").len();
    let err = state.app_complete(&app.id, ask()).await.expect_err("关了不能调");
    assert!(err.to_string().contains("host.apps.permissionOffKey"), "{err}");
    assert_eq!(seen.lock().expect("锁").len(), before);
    riot_host_lib::app_perms::set(&root, &app.id, "ai", true).expect("打开");

    // 服务方拒绝（密钥不对）：失败带着原因回来，这一次照样算进次数、记一笔。
    let bad = fake_401_endpoint().await;
    state.set_config(test_config(&bad)).await;
    let err = state.app_complete(&app.id, ask()).await.expect_err("401 该失败");
    assert!(err.to_string().contains("kernel.provider"), "失败要带着原因：{err}");
    assert_eq!(app_ai::usage(&root, &app.id, &app_ai::today()).calls, 2);

    state.shutdown().await;
}
