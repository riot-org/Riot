//! 宿主 ↔ 浏览器子进程的端到端验证。
//!
//! 这条链路跨进程、跨 crate、跨 workspace，中间任何一环对不上都不会有
//! 编译错误 —— 只会表现为"发了命令没反应"。所以必须真的起一个进程。
//!
//! `[前提]` 需要先跑 `scripts/build-browser.sh`（Windows 上是
//! `scripts/build-browser.ps1`）打包。没打包时用例跳过而不是失败:
//! CEF 的二进制有 355MB，不该成为跑一次 `cargo test` 的前置条件。

// 这里等的是**真实进程**的真实往返。确定性时钟那条约束（见 clippy.toml）
// 针对的是内核逻辑 —— 那里的时间必须可控才能做黄金回放；而这个用例的
// 全部意义就是验证真实 IPC，注入时钟只会让它测不到该测的东西。
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use riot_host_lib::browser::access::TabInfo;
use riot_host_lib::browser::{Browser, Tab, ops};
use riot_protocol::browser::{Command, Event, TabId};
use tokio::sync::mpsc;

/// 全部用例**串行**跑（每个用例开头 `SERIAL.lock().await`）。
///
/// 每个用例各起一整棵 Chromium 进程树。cargo test 默认按核数并行，
/// 十几个 Chromium 同时抢 CPU 时，投屏帧、IME 组字这类时序断言会随机
/// 超时 —— 全量跑已经偶发过两次（投屏缩放、IME 各一次），单独跑都绿。
/// 那种红是纯噪音：查不出东西，还教人忽略红色。
///
/// 用 tokio 锁不用 std 锁：guard 要跨 `.await` 活着，std 的会踩
/// await_holding_lock；panic 时 guard 随展开释放，不存在中毒。
/// 代价是这个二进制变慢（串行起进程），换"红了就是真坏了"。
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 每个用例一个独立 profile：`<tmp>/riot-browser-test-<pid>/<tag>`。
///
/// `[约束]` 共用一个目录的话，并行跑的第二个实例会因为拿不到 Chromium 的
/// profile 锁而直接退出，报出来是"事件流断了" —— 看起来像通信坏了，
/// 实际是两个进程在抢同一份用户数据。所以按进程号分根、按用例分子目录。
///
/// 顺手把**别的进程**留下的旧根收掉。这些目录以前从不清理，而一个 profile
/// 有 16MB（Chromium 预分配 8MB 的 BrowserMetrics、5MB 多的 GPU 着色器缓存），
/// 跑一遍全量就是 540MB —— 一台开发机上攒到过 4344 个、4.5GB，藏在临时目录里
/// 没人会去看。只收 [`STALE_PROFILE_ROOT`] 以上没动过的：一次全量运行几十秒，
/// 另一个正在跑的进程每开一个用例都往它的根里建子目录、刷新 mtime，不会那么旧。
fn profile(tag: &str) -> PathBuf {
    let tmp = std::env::temp_dir();
    sweep_stale_profile_roots(&tmp);
    let p = tmp
        .join(format!("riot-browser-test-{}", std::process::id()))
        .join(tag);
    let _ = std::fs::create_dir_all(&p);
    p
}

/// 多久没动过的测试 profile 根算作废。单个用例最长等 30 秒（CDP 超时），
/// 这个数给了它二十倍的余量；再长只是让密集调试时的临时垃圾多躺一会儿。
const STALE_PROFILE_ROOT: Duration = Duration::from_secs(10 * 60);

/// 删掉临时目录里别的进程留下的、[`STALE_PROFILE_ROOT`] 没动过的
/// `riot-browser-test-*`。旧命名（`riot-browser-test-<pid>-<tag>` 平铺）的
/// 存量同样匹配这个前缀，一并收掉。删不掉就算了 —— 这只是省磁盘，不影响用例。
fn sweep_stale_profile_roots(tmp: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(tmp) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - STALE_PROFILE_ROOT;
    let mine = format!("riot-browser-test-{}", std::process::id());
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("riot-browser-test-") || name == mine {
            continue;
        }
        let stale = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|m| m < cutoff);
        if stale {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// 一个会话的浏览器视图，连同它自己的那个进程。
///
/// 产品里进程是全应用共享的（一个 hub 带多个 `HostBrowser`，见
/// `browser::hub`），但这些用例要各起各的 Chromium：它们串行跑、各用各的
/// profile，共用一个 hub 只会让前一个用例的标签页漏进后一个。所以这里
/// 一个用例一个 hub —— 共享本身另有用例专门验（`两个会话共用一个进程`）。
fn host_browser(
    app: PathBuf,
    profile: PathBuf,
) -> std::sync::Arc<riot_host_lib::browser::access::HostBrowser> {
    let hub = riot_host_lib::browser::hub::BrowserHub::new(app, profile);
    riot_host_lib::browser::access::HostBrowser::new(hub)
}

/// 从连接里读完一个完整的 HTTP 请求（头 + `Content-Length` 那么长的体）。
///
/// 只 `read` 一次的话，头和体分两个包到达时会漏掉请求体，断言随机失败。
fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read as _;
    // 浏览器会预连一条不发数据的连接，不设超时就一直堵在它上面。
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut data = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
        let text = String::from_utf8_lossy(&data);
        let Some(head) = text.find("\r\n\r\n") else {
            continue;
        };
        let body_len = text[..head]
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if data.len() >= head + 4 + body_len {
            break;
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

/// 起一个本地 HTTP 服务：按请求原文决定回什么，收到的请求都记下来。
fn serve(
    reply: impl Fn(&str) -> String + Send + 'static,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定本地端口");
    let port = listener.local_addr().expect("地址").port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let req = read_http_request(&mut stream);
            if req.is_empty() {
                continue;
            }
            let out = reply(&req);
            if let Ok(mut l) = log.lock() {
                l.push(req);
            }
            let _ = stream.write_all(out.as_bytes());
        }
    });
    (port, seen)
}

fn http_ok(ctype: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn bundle() -> Option<PathBuf> {
    // 打包布局按平台走:macOS 是 .app，Windows / Linux 是平铺目录。
    // 跳过判据 = 可执行文件存在，与 Browser::spawn 同源
    // （riot_host_lib::browser::executable_in）—— 只查目录的话，CI 为了
    // 过 tauri-build 资源检查造的空占位目录会让这批用例不跳过、全失败。
    #[cfg(not(target_os = "macos"))]
    const BUNDLE: &str = "../crates/riot-browser/target/bundle/riot-browser";
    #[cfg(target_os = "macos")]
    const BUNDLE: &str = "../crates/riot-browser/target/bundle/riot-browser.app";
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(BUNDLE);
    riot_host_lib::browser::executable_in(&p)
        .is_file()
        .then_some(p)
}

/// 开第一个标签页，等它就绪。
///
/// `[前提]` 浏览器进程起来时**没有任何标签页** —— 开哪些页是主应用的决定。
/// 所以每个直接驱动 `Browser` 的用例都得先开一个，不然所有命令都会以
/// "标签页不存在"被忽略。
async fn open_tab(browser: &Browser, rx: &mut mpsc::UnboundedReceiver<Event>) -> TabId {
    const FIRST: TabId = 1;
    browser
        .send(&Command::OpenTab { tab: FIRST })
        .expect("发开标签页");
    wait_for(
        rx,
        30,
        "标签页就绪",
        |e| matches!(e, Event::TabOpened { tab } if *tab == FIRST),
    )
    .await;
    FIRST
}

/// 等一个满足条件的事件，超时就失败。
///
/// 不能只等"下一条" —— 帧事件随时可能插进来，按顺序断言会随机红。
async fn wait_for(
    rx: &mut mpsc::UnboundedReceiver<Event>,
    secs: u64,
    what: &str,
    pred: impl Fn(&Event) -> bool,
) -> Event {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "等 {what} 超时");
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(ev)) if pred(&ev) => return ev,
            Ok(Some(_)) => continue,
            Ok(None) => panic!("等 {what} 时事件流断了"),
            Err(_) => panic!("等 {what} 超时"),
        }
    }
}

#[tokio::test]
async fn 宿主能驱动浏览器加载页面并跑_cdp() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包，先跑 scripts/build-browser.sh");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("cdp")), tx)
        .await
        .expect("起浏览器");

    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    let tab = Tab {
        browser: &browser,
        id,
    };

    // 帧能出来，说明离屏渲染这条路是活的。
    wait_for(&mut rx, 30, "首帧", |e| matches!(e, Event::Frame { .. })).await;

    browser
        .send(&Command::Navigate {
            tab: id,
            url: "https://example.com/".into(),
        })
        .expect("发导航");

    let ev = wait_for(
        &mut rx,
        40,
        "example.com 加载完成",
        |e| matches!(e, Event::LoadEnd { url, .. } if url.contains("example.com")),
    )
    .await;
    let Event::LoadEnd { status, .. } = ev else {
        unreachable!()
    };
    assert_eq!(status, 200, "example.com 应当 200");

    // CDP 打在真实页面上。这一条同时验证了发送（send_dev_tools_message）
    // 和接收（DevToolsMessageObserver）两个方向。
    let result = tab
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": "document.title", "returnByValue": true }),
        )
        .await
        .expect("CDP 调用");

    assert_eq!(
        result["result"]["value"], "Example Domain",
        "CDP 应当取回真实页面标题，实际：{result}"
    );

    browser.shutdown().await;
}

/// 进程没了之后，句柄要说得出自己废了。
///
/// 这是崩溃自愈的地基（见 `HostBrowser::get`）。没有这个信号的话，长期
/// 持有句柄的一方分不出"这条命令没发出去"和"这个进程已经不在了" ——
/// 于是 CEF 崩一次就等于整个会话的浏览器永久不可用，用户唯一的出路是
/// 重启应用。
#[tokio::test]
async fn 进程退出后句柄不再声称自己活着() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("alive")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    assert!(browser.alive(), "刚就绪就说自己没了");

    // 一个标签页都不开:那条路上子进程会直接退出消息循环，不必等 CEF
    // 逐页销毁 —— 这个用例要的只是"进程走掉"。
    browser.send(&Command::Shutdown).expect("发关闭");

    // 事件流断掉 = 子进程的 stdout 到了 EOF。存活标志在那之前一步翻，
    // 所以收到 None 的时候它已经是 false 了，不用睡着等。
    tokio::time::timeout(Duration::from_secs(30), async {
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("等进程退出超时");

    assert!(
        !browser.alive(),
        "进程都退了还说自己活着 —— 上层会一直拿着这个死句柄，永远不重开"
    );

    // 命令也要当场失败。通道本身还开着（写任务停在等下一条命令上），所以
    // 光看 `tx.send` 的话这一条会"发送成功"然后消失 —— 而调用方据此去等一个
    // 永远不来的 `TabOpened`，白等满十秒。
    let err = browser
        .send(&Command::OpenTab { tab: 99 })
        .expect_err("死句柄不该收命令");
    assert!(
        matches!(err, riot_host_lib::browser::BrowserError::NotRunning),
        "要说得出是进程没了，而不是别的毛病：{err}"
    );
}

/// 浏览器崩掉之后，下一次调用要自己把它重开。
///
/// `[前提]` 只能单独跑:它 SIGKILL 掉机器上所有 riot-browser 进程，
/// 而这个文件里别的用例各自也有一个。所以挂了 `#[ignore]` ——
/// `cargo test --test browser_e2e -- --ignored 崩掉之后` 单独验。
///
/// 这一条盯着的是「浏览器崩一次，整个会话的浏览器就永久废了」:那个进程
/// 句柄一旦填进槽位就没有别的地方会清它，交出死句柄的结果是面板和模型的
/// 每个 Browser* 工具都报"浏览器进程未运行"，而用户唯一的出路是重启应用。
#[tokio::test]
#[ignore = "会杀掉机器上所有 riot-browser，只能单独跑"]
async fn 崩掉之后下一次调用会自己重开() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    let host = host_browser(app, profile("heal"));

    let before = host.open_tab().await.expect("开第一页");
    assert_eq!(before.tabs.len(), 1);

    // 模拟崩溃。走 SIGKILL 而不是发 Shutdown —— 后者是优雅退出，而这里
    // 要复现的正是"来不及说一声就没了"。
    let killed = std::process::Command::new("pkill")
        .args(["-9", "-f", "riot-browser"])
        .status()
        .expect("发 pkill");
    assert!(killed.success(), "没杀到任何 riot-browser 进程");

    // 等它察觉。SIGKILL 之后 stdout 的 EOF 要走一趟内核，不是同步的。
    //
    // 拿 `state` 当观测点:它刻意**不**重开进程（那是每秒一次的轮询，
    // 见它的文档），崩掉之后回的是空清单 —— 面板据此显示「正在启动」的
    // 占位，而不是一排点不动的幻影标签。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if host.state().await.expect("查状态").tabs.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "进程都被杀了，这一层还以为标签页在"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 真正的那一下。
    let after = host.open_tab().await.expect("崩掉之后要能自己重开");
    assert_eq!(
        after.tabs.len(),
        1,
        "清单里只该有新开的那一页 —— 旧号在新进程里不存在，留着的话面板上每一下点击都会静默失败"
    );
    assert_ne!(
        after.tabs[0].id, before.tabs[0].id,
        "号不能从头再发：新页和刚消失的那页同号，按号索引的表分不出两者"
    );
}

#[tokio::test]
async fn cdp_按_id_配对_并发调用不会串() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("pair")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    // 这个用例只用低层命令，不需要 Tab 句柄。

    // `[约束]` 并发发出去的命令，响应必须回到各自的调用方。
    //
    // id 一旦撞车，响应就会派给错误的等待者 —— 而那种错乱只在并发时出现，
    // 单条一条地测永远测不到。这里同时发五条、每条算一个不同的算式，
    // 谁拿错了结果就对不上。
    let calls = (1..=5).map(|n| {
        let b = &browser;
        async move {
            let r = b
                .cdp(
                    id,
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": format!("{n} * 100"),
                        "returnByValue": true,
                    }),
                )
                .await
                .expect("CDP 调用");
            (n, r["result"]["value"].as_i64().expect("数值结果"))
        }
    });

    let results = futures::future::join_all(calls).await;
    for (n, got) in results {
        assert_eq!(got, n * 100, "第 {n} 条调用拿到了别人的响应");
    }

    browser.shutdown().await;
}

#[tokio::test]
async fn cdp_的错误会翻出来而不是当成成功() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("cdperr")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    let tab = Tab {
        browser: &browser,
        id,
    };

    // CDP 把错误放在响应体的 `error` 字段里，传输层是成功的。
    // 不翻出来的话，上层拿到一个没有 result 的对象，只能自己猜哪儿不对。
    let err = tab
        .cdp("NoSuch.method", serde_json::json!({}))
        .await
        .expect_err("不存在的方法应当报错");

    assert!(
        matches!(err, riot_host_lib::browser::BrowserError::Cdp { .. }),
        "应当是 CDP 错误，实际：{err}"
    );

    browser.shutdown().await;
}

#[tokio::test]
async fn 高层操作在真实页面上成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("ops")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    let tab = Tab {
        browser: &browser,
        id,
    };

    // console 钩子要在导航**之前**装。页面加载期间的报错最有价值，
    // 而那时候如果还没装钩子就永远抓不到了。
    ops::install_console_hook(tab).await.expect("装钩子");

    // 用 data: URL 而不是真实站点:这条测的是操作本身，不该被网络波动
    // 或者某个站改版搞红。
    // `[约束]` charset 必须写。不写的话 Chromium 按 Latin-1 解，中文全变
    // 成乱码 —— 而快照里的乱码看起来像是 a11y 提取写错了。
    //
    // `[约束]` 里面的 `#` 要写成 `%23`。data: URL 里 `#` 开始 fragment，
    // 一个字面的 `href='#x'` 会把文档从那里截断，后面的标签根本不进 DOM
    // —— 现象是"某些元素在快照里神秘消失"。
    let page = "data:text/html;charset=utf-8,\
        <html><body>\
        <h1>Riot 测试页</h1>\
        <button>提交</button>\
        <a href='%23x'>帮助链接</a>\
        <script>console.warn('来自页面的警告');</script>\
        </body></html>";
    ops::navigate(tab, page).await.expect("导航");
    wait_for(
        &mut rx,
        30,
        "页面加载完成",
        |e| matches!(e, Event::LoadEnd { url, .. } if url.starts_with("data:")),
    )
    .await;

    // 快照:要能看见可交互元素，且不该被结构性节点淹没。
    let (lines, refs) = ops::snapshot(tab).await.expect("快照");
    let snap = ops::snapshot_page(&lines, None);
    assert!(snap.contains("提交"), "快照里应当有按钮名：{snap}");
    assert!(snap.contains("帮助链接"), "快照里应当有链接名：{snap}");
    assert!(
        !snap.contains("generic"),
        "结构性节点不该出现在快照里：{snap}"
    );
    // 交互靠编号指名元素:按钮那一行必须带 [n]，而且 n 在映射里。
    let button_ref = refs
        .iter()
        .find(|(_, r)| r.label.contains("提交"))
        .map(|(n, _)| *n)
        .expect("按钮该有编号");
    assert!(
        snap.contains(&format!("[{button_ref}] ")),
        "编号要出现在文本里：{snap}"
    );

    // 截图:PNG 的 base64。只验非空和能解码 —— 像素内容不该被断言，
    // 那会让用例随字体渲染的细微变化而红。
    let shot = ops::screenshot(tab, false, false, false).await.expect("截图");
    assert!(
        shot.len() > 1000,
        "截图太小，可能是白屏：{} 字节",
        shot.len()
    );

    // console:钩子装在导航前，所以页面脚本里的 warn 应当被抓到。
    let logs = ops::console(tab).await.expect("取 console");
    assert!(
        logs.iter().any(|l| l.contains("来自页面的警告")),
        "应当抓到页面加载期间的 console：{logs:?}"
    );

    // 禁回弹的样式跟钩子一起注入。滚动边缘的橡皮筋在面板里看是"画面在
    // 窗口里晃"，macOS 上没有开关能关（Chromium 对 Apple 写死启用），
    // 只有这条注入路。断言 computed style —— 注入失败时它是默认的 auto。
    let overscroll = ops::evaluate(
        tab,
        "getComputedStyle(document.documentElement).overscrollBehaviorY",
    )
    .await
    .expect("查 overscroll");
    assert_eq!(overscroll, "none", "html 上应当钉着 overscroll-behavior");

    // 换一个文档还得在:注入走的是 addScriptToEvaluateOnNewDocument，
    // 只对当前文档 evaluate 一次的话，第一次跳转就失效了。
    ops::navigate(tab, "data:text/html;charset=utf-8,<body>第二页</body>")
        .await
        .expect("再导航");
    let overscroll = ops::evaluate(
        tab,
        "getComputedStyle(document.documentElement).overscrollBehaviorY",
    )
    .await
    .expect("查 overscroll");
    assert_eq!(overscroll, "none", "跨导航之后禁回弹要还在");

    browser.shutdown().await;
}

/// Set-of-Marks 的 ops 层在真实页面上成立:几何按 backendId 对齐、叠框
/// 截图能出图、overlay 截完撤干净。
///
/// 盯着的是三个只在真浏览器里才暴露的点:a11y 的 `backendDOMNodeId` 能不能
/// 和 DOMSnapshot 的 `backendNodeId` 对上（对不上 rect 全空、整个特性废）、
/// 注入 overlay 后 `Page.captureScreenshot` 出的图非空、以及截完那层红框
/// 有没有留在页面上（留了的话之后每张普通截图都带框）。
#[tokio::test]
async fn 叠框截图在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("marks")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    let tab = Tab {
        browser: &browser,
        id,
    };

    let page = "data:text/html;charset=utf-8,\
        <html><body>\
        <button>提交</button>\
        <a href='%23x'>帮助链接</a>\
        </body></html>";
    ops::navigate(tab, page).await.expect("导航");
    wait_for(
        &mut rx,
        30,
        "页面加载完成",
        |e| matches!(e, Event::LoadEnd { url, .. } if url.starts_with("data:")),
    )
    .await;

    // 几何:按钮的 backendId 要能在 DOMSnapshot 里查到一个正矩形。这一步
    // 就是 a11y 编号和 DOMSnapshot backendNodeId 对齐的真实验证。
    let (_snap, refs) = ops::snapshot(tab).await.expect("快照");
    let button = refs
        .iter()
        .find(|(_, r)| r.label.contains("提交"))
        .map(|(n, _)| *n)
        .expect("按钮该有编号");
    let rect = refs[&button]
        .rect
        .expect("按钮该有几何（backendId 没对上就会是 None）");
    assert!(rect.w > 0.0 && rect.h > 0.0, "矩形该是正的：{rect:?}");

    // 叠框截图:注入 overlay → 截视口 → 撤 overlay，出的图非空。
    let shot = ops::screenshot_marked(tab, &[(button, rect)])
        .await
        .expect("叠框截图");
    assert!(
        shot.len() > 1000,
        "叠框截图太小，可能白屏：{} 字节",
        shot.len()
    );

    // overlay 必须撤干净 —— 留一层红框在页面上，之后每张普通截图都会带框。
    let left = ops::evaluate(tab, "!!document.getElementById('__riot_marks__')")
        .await
        .expect("查残留");
    assert_eq!(left, "false", "overlay 截完没撤干净：{left}");

    browser.shutdown().await;
}

/// 工具层走完整条链路:注册表 → BrowserAccess → 子进程 → CDP。
///
/// 中间每一环都在不同的 crate 里，靠 trait 对象连起来 —— 装配漏一环
/// 不会有编译错误，只会在运行时变成"工具说浏览器不可用"。
#[tokio::test]
async fn 工具层能真的驱动浏览器() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let profile = profile("tools");
    let browser: std::sync::Arc<dyn riot_protocol::browser::BrowserAccess> =
        host_browser(app, profile);

    // 惰性启动:这一刻进程还没起。第一次调用才起。
    let page = "data:text/html;charset=utf-8,\
        <html><body><button>点我</button>\
        <script>console.error('页面报错了');</script></body></html>";
    browser.navigate(page).await.expect("导航");

    let snap = browser.snapshot(None).await.expect("快照");
    assert!(snap.contains("点我"), "快照要能看见按钮：{snap}");

    let logs = browser.console().await.expect("console");
    assert!(
        logs.iter().any(|l| l.contains("页面报错了")),
        "要抓到加载期间的报错：{logs:?}"
    );

    let shot = browser.screenshot(false, false, false).await.expect("截图");
    assert!(shot.len() > 1000, "截图应当是有内容的 base64");

    let url = browser.current_url().await;
    assert!(
        url.starts_with("data:"),
        "当前地址应当是刚打开的那个：{url}"
    );
}

/// 交互走完整条链路:快照发号 → 编号换坐标 → 合成输入 → 页面真的反应。
///
/// 点击和输入的效果都打进 console 再读回来 —— 和滚轮、IME 的用例同一个
/// 思路:断言"页面收到了"，而不是"命令发出去了"。
#[tokio::test]
async fn 点击和输入能驱动真实页面() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::{BrowserAccess as _, InteractError, Target, WaitCondition};
    let host = host_browser(app, profile("interact"));

    // `[约束]` onsubmit 里不能用 `+` 拼串。data: URL 里加号是保留字符，
    // 某些解析路径会把它变成空格 —— 用 concat 绕开，别赌。
    let page = "data:text/html;charset=utf-8,\
        <html><body>\
        <button id='go' onclick=\"console.log('btn-clicked')\">点我</button>\
        <form onsubmit=\"console.log('submitted:'.concat(document.querySelector('input').value));return false;\">\
        <input aria-label='搜索词'>\
        </form>\
        <div style='height:3000px'>占位</div>\
        </body></html>";
    host.navigate(page).await.expect("导航");

    // 还没拍快照就用编号点 —— 要一个说清"先快照"的错误，不是 CDP 报错。
    let early = host
        .click(Target::Ref(1))
        .await
        .expect_err("没快照不该能点");
    assert!(
        matches!(&early, InteractError::Target(m) if m.contains("BrowserSnapshot")),
        "要指引先拍快照：{early:?}"
    );

    let snap = host.snapshot(None).await.expect("快照");
    let button = ref_in_snapshot(&snap, "点我");
    let input = ref_in_snapshot(&snap, "搜索词");

    // 点击（编号定位）:页面的 onclick 真的跑了。
    let msg = host.click(Target::Ref(button)).await.expect("点击");
    assert!(msg.contains("点我"), "结果要说点了什么：{msg}");
    wait_console(&host, "log: btn-clicked").await;

    // 输入并回车（编号定位）:值原样到达，表单提交真的发生。
    host.type_text(Target::Ref(input), "riot 测试", true)
        .await
        .expect("输入");
    wait_console(&host, "log: submitted:riot 测试").await;

    // 选择器定位:不用快照编号也能点中同一个按钮。
    let by_sel = host
        .click(Target::Selector("#go".into()))
        .await
        .expect("按选择器点击");
    assert!(by_sel.contains("选择器"), "结果要指明是选择器：{by_sel}");
    wait_console(&host, "log: btn-clicked").await;

    // 文本定位:按可见文字点。
    host.click(Target::Text("点我".into()))
        .await
        .expect("按文本点击");

    // 选择器匹配不到 —— 要一个明确的"没匹配到"，不是 CDP 报错。
    let miss = host
        .click(Target::Selector("#does-not-exist".into()))
        .await
        .expect_err("匹配不到不该成功");
    assert!(
        matches!(&miss, InteractError::Target(m) if m.contains("没匹配到")),
        "要说清没匹配到：{miss:?}"
    );

    // 往按钮里打字要被拦下来，并且指引用点击。
    let wrong = host
        .type_text(Target::Ref(button), "x", false)
        .await
        .expect_err("按钮不该能输入");
    assert!(
        matches!(&wrong, InteractError::Target(m) if m.contains("BrowserClick")),
        "要指引改用点击：{wrong:?}"
    );

    // 编号超出快照范围 —— 指引重新快照。
    let stale = host
        .click(Target::Ref(9999))
        .await
        .expect_err("越界编号不该能点");
    assert!(
        matches!(&stale, InteractError::Target(m) if m.contains("BrowserSnapshot")),
        "要指引重新快照：{stale:?}"
    );

    // 等待:选择器已经在页面上，立刻满足；不存在的超时报错。
    let waited = host
        .wait_for(WaitCondition::Selector("#go".into()), 3000)
        .await
        .expect("等已存在的元素应当立刻成立");
    assert!(waited.contains("等到了"), "{waited}");
    let timed_out = host
        .wait_for(WaitCondition::Selector("#never".into()), 800)
        .await
        .expect_err("等不存在的元素该超时");
    assert!(matches!(&timed_out, InteractError::Target(m) if m.contains("仍未发生")));

    // 网络空闲:静态页没有在途请求，应当很快判定空闲。
    let idle = host
        .wait_for(WaitCondition::NetworkIdle, 5000)
        .await
        .expect("应当空闲");
    assert!(idle.contains("空闲"), "{idle}");

    // 滚动:位置真的动了，消息里带得有进度。
    let scrolled = host.scroll(600.0).await.expect("滚动");
    assert!(scrolled.contains("滚动"), "{scrolled}");

    // 不认识的键名当场拒绝，不发一个页面不会理的事件。
    let bad_key = host
        .press_key("Meta+Q")
        .await
        .expect_err("怪键名不该发出去");
    assert!(matches!(&bad_key, InteractError::Target(m) if m.contains("Enter")));
}

/// 扩展交互:对话框自动放行、下拉、组合键、标签管理。
///
/// 副作用一律经页面里的 `console.log` 回读（HostBrowser 没暴露 evaluate）——
/// 和交互主用例同一个思路:断言"页面真的收到了"，而不是"命令发出去了"。
#[tokio::test]
async fn 扩展交互在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::{Action, BrowserAccess as _, Nav, Target};
    let host = host_browser(app, profile("automation2"));

    // confirm() 会阻塞页面直到应答 —— 事件循环必须自动放行，否则这一次
    // 点击和之后的一切都超时。这是这个用例最重要的一条。
    let page = "data:text/html;charset=utf-8,\
        <html><body>\
        <button id='ask' onclick=\"console.log('confirmed:'.concat(confirm('去吗')))\">问</button>\
        <select id='sel' onchange=\"console.log('sel:'.concat(this.value))\">\
        <option value='a'>A</option><option value='b'>B</option></select>\
        <input id='box' value='old' \
          onkeydown=\"if(event.key==='a'&&event.metaKey)console.log('chord:meta-a')\">\
        </body></html>";
    host.navigate(page).await.expect("导航");

    // 点触发 confirm 的按钮:不该卡住，且页面拿到了 accept（true）。
    host.click(Target::Selector("#ask".into()))
        .await
        .expect("点击带 confirm 的按钮");
    wait_console(&host, "log: confirmed:true").await;

    // 下拉选择:设值并派发 change，onchange 回读确认。
    host.act(Action::SelectOption {
        target: Target::Selector("#sel".into()),
        value: "b".into(),
    })
    .await
    .expect("下拉选择");
    wait_console(&host, "log: sel:b").await;

    // 组合键:聚焦输入框后按 Meta+a。断言的是"带 metaKey 的 a 事件送达了
    // 页面"——这才是工具的契约。至于全选这个**编辑命令**要不要执行，是
    // CEF 平台加速键的事（离屏渲染下合成按键未必触发），不归工具管。
    host.click(Target::Selector("#box".into()))
        .await
        .expect("聚焦输入框");
    host.act(Action::KeyChord("Meta+a".into()))
        .await
        .expect("组合键");
    wait_console(&host, "log: chord:meta-a").await;

    // 标签管理:开新标签 → 列表里有两个 → 切回、关掉都不报错。
    host.browse(Nav::NewTab).await.expect("新开标签");
    let tabs = host.browse(Nav::ListTabs).await.expect("列标签");
    assert_eq!(tabs.matches('[').count(), 2, "该有两个标签页：{tabs}");

    // 执行 JS:算个值、读 DOM，结果整形成文本回来。
    let sum = host.evaluate("1 + 41").await.expect("算术");
    assert_eq!(sum, "42");
    let title_present = host
        .evaluate("typeof document.querySelector('#ask')")
        .await
        .expect("查 DOM");
    assert_eq!(title_present, "object", "#ask 是个元素");

    // 脚本抛异常:要拿到异常信息（Target 错误），不是"浏览器不可用"。
    let boom = host
        .evaluate("throw new Error('boom')")
        .await
        .expect_err("异常该冒出来");
    assert!(
        matches!(&boom, riot_protocol::browser::InteractError::Target(m) if m.contains("boom")),
        "异常信息要给模型看：{boom:?}"
    );
}

/// 抓包:开着累积、刷新后能列出请求，并能审计响应头。
#[tokio::test]
async fn 抓包在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::{BrowserAccess as _, NetQuery};
    let host = host_browser(app, profile("netcap"));

    // 页面自己再发一个子请求（fetch 一张 data: 图），好让列表里不止主文档。
    let page = "data:text/html;charset=utf-8,\
        <html><body><script>fetch('data:text/plain,hi')</script>子请求页</body></html>";
    host.navigate(page).await.expect("导航");

    // 第一次 list 开启累积。之后刷新，让加载流量进桶。
    let _ = host
        .network(NetQuery::List { filter: None })
        .await
        .expect("开抓包");
    host.reload().await.expect("刷新");
    // 给子请求一点时间落地。
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let list = host
        .network(NetQuery::List { filter: None })
        .await
        .expect("列请求");
    assert!(list.contains('#'), "该列出至少一条请求：{list}");

    // 审计不报错，给出结论（data: 页多半缺各种安全头，或说没抓到主文档）。
    let audit = host.network(NetQuery::Audit).await.expect("审计");
    assert!(!audit.is_empty(), "审计要有输出：{audit}");

    // 端点清单也要能出结果（data: 页没有 http(s) 接口时给明确说明）。
    let eps = host.network(NetQuery::Endpoints).await.expect("端点清单");
    assert!(!eps.is_empty(), "端点清单要有输出：{eps}");
}

/// 拦截:阻断一个 fetch，页面拿到失败、且**不卡死**（漏放 paused 请求
/// 会让页面永久挂起，这是这个用例最重要的一条）。重放也顺带验证。
#[tokio::test]
async fn 拦截与重放在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::{BrowserAccess as _, InterceptOp, ReplayOptions};
    let host = host_browser(app, profile("intercept"));

    host.navigate("data:text/html;charset=utf-8,<body>拦截页</body>")
        .await
        .expect("导航");

    // 加一条拦截规则:URL 含 blocked 的请求一律阻断。
    host.intercept(InterceptOp::Block {
        url_pattern: "blocked".into(),
    })
    .await
    .expect("加拦截规则");

    // 页面里 fetch 一个被拦的地址 + 一个不被拦的地址。被拦的应当 reject，
    // 不被拦的应当成功 —— 后者证明"不匹配的请求被正常放行"，没有卡死。
    let probe = host
        .evaluate(
            "(async () => { \
                let blocked = 'ok'; \
                try { await fetch('https://x.test/blocked/api'); } catch (e) { blocked = 'rejected'; } \
                let allowed = 'fail'; \
                try { await fetch('data:text/plain,pass'); allowed = 'ok'; } catch (e) {} \
                return blocked + ',' + allowed; \
            })()",
        )
        .await
        .expect("探测 fetch");
    assert_eq!(
        probe, "rejected,ok",
        "被拦的失败、放行的成功且不卡死：{probe}"
    );

    // 清空拦截:之后被拦的地址也能发出去（这里只验证 clear 不报错）。
    host.intercept(InterceptOp::Clear).await.expect("清空拦截");

    // 重放:同源 data: 不好演示带会话，改验证命令在真实浏览器上跑通、
    // 返回结构化结果（跨源会是 CORS 错误消息，也算跑通）。
    let replayed = host
        .replay(
            "data:text/plain,hi",
            "GET",
            serde_json::Value::Null,
            None,
            false,
            ReplayOptions::default(),
        )
        .await
        .expect("重放");
    assert!(
        replayed.contains("状态") || replayed.contains("重放失败"),
        "{replayed}"
    );
}

/// 宿主 HTTP 重放：跨源不走 CORS、能设 Origin 等任意头、自动带浏览器 cookie，
/// 且响应头完整可见；顺带验证端点清单能列出抓到的接口。
#[tokio::test]
async fn 宿主重放跨源带_cookie_且不受_cors_限制() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use riot_protocol::browser::{BrowserAccess as _, NetQuery, ReplayOptions, ReplayVia};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定本地端口");
    let port = listener.local_addr().expect("地址").port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_thread = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let req = read_http_request(&mut stream);
            if let Ok(mut list) = seen_thread.lock() {
                list.push(req.clone());
            }
            let is_echo = req.starts_with("POST /echo");
            let body = if is_echo { "ok-from-target" } else { "target-page" };
            let extra = if is_echo {
                "X-Probe: yes\r\n"
            } else {
                "Set-Cookie: sid=cookie-123; Path=/\r\n"
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });

    let host = host_browser(app, profile("host-replay"));
    // 先开抓包，让导航到目标页的请求进桶（供 endpoints 汇总）。
    let _ = host.network(NetQuery::List { filter: None }).await;
    let target = format!("http://127.0.0.1:{port}/target");
    host.navigate(&target).await.expect("导航目标页");
    // 换到另一个源，模拟"页面在 A 站、要重放跨源的 B 站请求"。
    host.navigate("data:text/html,<body>source</body>")
        .await
        .expect("导航源页");

    let out = host
        .replay(
            &format!("http://127.0.0.1:{port}/echo"),
            "POST",
            serde_json::json!({
                "X-Custom": "hello",
                "Origin": "https://evil.example"
            }),
            Some("a=1".to_owned()),
            false,
            ReplayOptions {
                via: ReplayVia::Host,
                follow_redirects: false,
                insecure: false,
                timeout_ms: Some(5000),
                carries_secret: false,
            },
        )
        .await
        .expect("宿主重放");
    assert!(out.contains("状态:200"), "{out}");
    assert!(out.contains("ok-from-target"), "{out}");
    assert!(
        out.to_ascii_lowercase().contains("x-probe: yes"),
        "自定义响应头要可见：{out}"
    );

    let req = seen
        .lock()
        .expect("锁")
        .iter()
        .find(|r| r.starts_with("POST /echo"))
        .cloned()
        .expect("服务端收到了重放请求");
    let lower = req.to_ascii_lowercase();
    assert!(lower.contains("x-custom: hello"), "{req}");
    assert!(lower.contains("origin: https://evil.example"), "{req}");
    assert!(lower.contains("a=1"), "请求体要到达：{req}");
    assert!(
        lower.contains("cookie: sid=cookie-123"),
        "要自动带浏览器 profile 里的 cookie：{req}"
    );

    let eps = host.network(NetQuery::Endpoints).await.expect("端点清单");
    assert!(eps.contains("/target"), "抓到的页面请求要进清单：{eps}");
}

/// 拦截 modify：改请求头、删请求头、整段替换请求体，服务端收到改后的值。
#[tokio::test]
async fn 拦截_modify_改请求头和请求体() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::mpsc;

    use riot_protocol::browser::{BrowserAccess as _, InterceptOp};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定本地端口");
    let port = listener.local_addr().expect("地址").port();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let req = read_http_request(&mut stream);
            let (ctype, body) = if req.starts_with("POST /echo") {
                let _ = tx.send(req);
                ("text/plain", "echo-ok".to_owned())
            } else {
                (
                    "text/html",
                    "<html><body><script>\
                     fetch('/echo', {method:'POST', headers:{'X-Old':'1'}, body:'orig-body'})\
                     .then(r => r.text()).then(t => { document.title = t; });\
                     </script></body></html>"
                        .to_owned(),
                )
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });

    let host = host_browser(app, profile("intercept-modify"));
    host.intercept(InterceptOp::Modify {
        url_pattern: "/echo".into(),
        set_headers: BTreeMap::from([("X-Injected".to_owned(), "yes".to_owned())]),
        remove_headers: vec!["x-old".to_owned()],
        body: Some("changed-body".to_owned()),
    })
    .await
    .expect("加改包规则");

    let page = format!("http://127.0.0.1:{port}/page");
    host.navigate(&page).await.expect("导航");
    let req = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("服务端收到被改写的请求");
    let lower = req.to_ascii_lowercase();
    assert!(lower.contains("x-injected: yes"), "{req}");
    assert!(!lower.contains("x-old: 1"), "删掉的请求头不该还在：{req}");
    assert!(lower.contains("changed-body"), "请求体要换成新的：{req}");
    assert!(!lower.contains("orig-body"), "旧请求体不该还在：{req}");
    host.intercept(InterceptOp::Clear).await.expect("清空拦截");
}

/// 跟着重定向换站点时，给原站的凭证不能带过去；带机密值的请求干脆停下，
/// 两条通道都一样。同站点内的重定向照常跟。
#[tokio::test]
async fn 重放跨站点重定向不带走凭证和机密值() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::{BrowserAccess as _, ReplayOptions, ReplayVia};

    let (other, other_seen) = serve(|_| http_ok("text/plain", "other-site"));
    let (site, _) = serve(move |req| {
        let to = |code: u16, loc: &str| {
            format!("HTTP/1.1 {code} R\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        };
        let away = format!("http://localhost:{other}/landed");
        match req.split(' ').nth(1).unwrap_or_default() {
            "/away302" => to(302, &away),
            "/away307" => to(307, &away),
            "/inside" => to(307, "/end"),
            "/end" => http_ok("text/plain", "same-site-end"),
            _ => http_ok("text/html", "<html><body>site</body></html>"),
        }
    });
    let base = format!("http://127.0.0.1:{site}");
    let host = host_browser(app, profile("replay-redirect"));
    host.navigate(&format!("{base}/")).await.expect("导航");
    let send = |path: &str, headers: serde_json::Value, opts: ReplayOptions| {
        let (host, url) = (std::sync::Arc::clone(&host), format!("{base}{path}"));
        async move {
            host.replay(&url, "POST", headers, Some("body-value".to_owned()), false, opts)
                .await
                .expect("重放")
        }
    };
    let follow = ReplayOptions {
        follow_redirects: true,
        timeout_ms: Some(5000),
        ..ReplayOptions::default()
    };
    let with_secret = ReplayOptions {
        carries_secret: true,
        ..follow.clone()
    };

    let creds = serde_json::json!({
        "Cookie": "sid=for-site-only",
        "Authorization": "Bearer for-site-only",
        "Content-Type": "application/json",
        "X-Plain": "kept",
    });
    let out = send("/away302", creds, follow).await;
    assert!(
        out.contains(&format!("跳转:{base}/away302 -> http://localhost:{other}/landed")),
        "跳转链要写到最后一站：{out}"
    );
    let landed = other_seen.lock().expect("锁").drain(..).collect::<Vec<_>>();
    assert_eq!(landed.len(), 1, "{landed:?}");
    let landed = landed[0].to_ascii_lowercase();
    assert!(landed.starts_with("get /landed"), "{landed}");
    assert!(!landed.contains("for-site-only"), "原站的凭证不能带过去：{landed}");
    assert!(!landed.contains("content-type"), "请求体没了，描述它的头也要去掉：{landed}");
    assert!(landed.contains("x-plain: kept"), "普通头照旧：{landed}");

    let secret = serde_json::json!({ "X-Api-Key": "secret-value" });
    let out = send("/away307", secret.clone(), with_secret.clone()).await;
    assert!(out.contains("状态:307"), "{out}");
    assert!(out.contains(&format!("没有继续跳到 http://localhost:{other}/landed")), "{out}");
    let out = send("/inside", secret.clone(), with_secret.clone()).await;
    assert!(out.contains("same-site-end"), "同站点内照常跟：{out}");

    let page = ReplayOptions {
        via: ReplayVia::Page,
        ..with_secret
    };
    let out = send("/away307", secret, page).await;
    assert!(out.contains("没有跟随"), "{out}");
    let leaked = other_seen.lock().expect("锁").clone();
    assert!(leaked.is_empty(), "带机密值的请求一个都不该到别的站点：{leaked:?}");
}

/// 浏览器不收的规则：请求要当场失败，`list` 说明原因，不能挂在那儿让页面卡死。
/// 顺带核对工具层"改不了的头"清单和 Chromium 的实际行为一致。
#[tokio::test]
async fn 拦截规则应用不了时请求失败而不是挂死() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use std::collections::BTreeMap;

    use riot_protocol::browser::{BrowserAccess as _, InterceptOp};
    use riot_tools::tools::browser::BROWSER_MANAGED_HEADERS;

    let mut refused: Vec<(&str, &str)> = BROWSER_MANAGED_HEADERS.iter().map(|h| (*h, "1")).collect();
    refused.extend([("proxy-foo", "1"), ("connection", "upgrade")]);
    let accepted = [
        ("x-plain", "1"),
        ("user-agent", "riot-test"),
        ("cookie", "a=1"),
        ("referer", "https://b.test/"),
        ("origin", "https://b.test"),
        // 这条页面用 POST 带体发：只改头不改体，原来的长度头不能碍事。
        ("x-with-body", "1"),
    ];
    let names: Vec<&str> = refused.iter().chain(&accepted).map(|(k, _)| *k).collect();
    let page = format!(
        "<html><head><title>pending</title></head><body><script>\
         const init = p => p === 'x-with-body' ? {{ method: 'POST', body: 'orig-body' }} : {{}};\
         const one = p => fetch('/echo?h=' + p + '&', init(p)).then(r => p + '=' + r.status).catch(() => p + '=err');\
         Promise.all([...{}, 'odd-status'].map(one)).then(r => {{ document.title = r.join(' '); }});\
         </script></body></html>",
        serde_json::json!(names)
    );
    let (port, seen) = serve(move |req| {
        if req.contains(" /echo") {
            http_ok("text/plain", "echo")
        } else {
            http_ok("text/html", &page)
        }
    });

    let host = host_browser(app, profile("intercept-refused"));
    for (k, v) in refused.iter().chain(&accepted) {
        host.intercept(InterceptOp::Modify {
            url_pattern: format!("?h={k}&"),
            set_headers: BTreeMap::from([((*k).to_owned(), (*v).to_owned())]),
            remove_headers: Vec::new(),
            body: None,
        })
        .await
        .expect("加改包规则");
    }
    host.intercept(InterceptOp::Fulfill {
        url_pattern: "?h=odd-status&".into(),
        status: 299,
        body: "x".into(),
    })
    .await
    .expect("加伪造规则");

    host.navigate(&format!("http://127.0.0.1:{port}/page")).await.expect("导航");
    let mut title = String::new();
    for _ in 0..80 {
        title = host.evaluate("document.title").await.expect("读标题");
        if !title.contains("pending") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!title.contains("pending"), "有请求挂住了");
    let results: Vec<&str> = title.split(' ').collect();
    for (k, _) in &refused {
        assert!(results.contains(&format!("{k}=err").as_str()), "{k} 该被浏览器拒掉：{title}");
    }
    for (k, _) in &accepted {
        assert!(results.contains(&format!("{k}=200").as_str()), "{k} 本来能改：{title}");
    }
    assert!(results.contains(&"odd-status=299"), "非标准状态码也要能伪造：{title}");

    let posted = seen.lock().expect("锁").iter().find(|r| r.starts_with("POST ")).cloned();
    let posted = posted.expect("服务端收到 POST").to_ascii_lowercase();
    assert!(posted.contains("x-with-body: 1") && posted.contains("orig-body"), "{posted}");

    let list = host.intercept(InterceptOp::List).await.expect("列规则");
    assert_eq!(list.matches('⚠').count(), refused.len(), "没应用的规则要标出来：{list}");
    host.intercept(InterceptOp::Clear).await.expect("清空拦截");
}

/// Cookie 读取带安全属性:HttpOnly 的 cookie 也要能看到。
#[tokio::test]
async fn 读cookie带安全属性() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("cookies"));

    // data: URL 设不了 cookie（opaque origin）—— 用页面脚本往一个真实的
    // http 源写不现实，这里退而验证"没有 cookie 时给的是明确的空说明"，
    // 以及命令本身在真实浏览器上不报错。真实站点的属性解析由单测覆盖。
    host.navigate("data:text/html,<body>cookie 页</body>")
        .await
        .expect("导航");
    let out = host.cookies(None).await.expect("读 cookie");
    assert!(
        out.contains("没有 Cookie") || out.contains("="),
        "要么空、要么列出：{out}"
    );
    let out = host.cookies(Some("sid".into())).await.expect("按名读 cookie");
    assert!(out.contains("没有名为 sid"), "按名找不到要说清楚：{out}");
}

/// 探针:密钥扫描、接口发现在真实页面上跑通并给出结果。
///
/// fuzz 要真实的 HTTP 端点才有意义（data: 页没有服务端），这里只覆盖两个
/// 被动探针 —— fuzz 的判定逻辑由 pentest 纯逻辑单测覆盖。
#[tokio::test]
async fn 被动探针在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("probe"));

    // 页面里藏一个 AWS key、一个表单、一个链接。
    let page = "data:text/html;charset=utf-8,\
        <html><body>\
        <form action='/login' method='post'><input name='user'><input name='pw'></form>\
        <a href='https://x.test/admin'>后台</a>\
        <script>const k='AKIAIOSFODNN7EXAMPLE'</script>\
        </body></html>";
    host.navigate(page).await.expect("导航");

    // 密钥扫描:抓到 AWS key，且打码（原值不出现）。
    let secrets = host
        .evaluate("document.documentElement.outerHTML")
        .await
        .expect("取 HTML");
    let found = riot_tools::tools::pentest::scan_secrets(&secrets);
    assert!(
        found.iter().any(|f| f.starts_with("AWS Access Key")),
        "该扫到 key：{found:?}"
    );
    assert!(
        !found.iter().any(|f| f.contains("AKIAIOSFODNN7EXAMPLE")),
        "要打码"
    );

    // 接口发现:页面里的表单 action 能被 JS 枚举到。
    let forms = host
        .evaluate("JSON.stringify([...document.forms].map(f => f.getAttribute('action')))")
        .await
        .expect("枚举表单");
    assert!(forms.contains("/login"), "该发现登录表单：{forms}");
}

/// 文件上传:给 file input 设文件后，页面读到 files[0].name。
#[tokio::test]
async fn 文件上传在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::{BrowserAccess as _, Target};
    let host = host_browser(app, profile("upload"));

    // 用本进程的可执行文件当"要上传的文件"——一定存在的真实路径。
    let real_file = std::env::current_exe().expect("当前可执行文件路径");
    let path = real_file.to_string_lossy().to_string();

    host.navigate(
        "data:text/html;charset=utf-8,<body><input id='f' type='file' \
         onchange=\"console.log('uploaded:'.concat(this.files[0]?.name||''))\"></body>",
    )
    .await
    .expect("导航");

    host.upload(Target::Selector("#f".into()), vec![path.clone()])
        .await
        .expect("设置上传文件");

    let want = format!(
        "log: uploaded:{}",
        std::path::Path::new(&path)
            .file_name()
            .unwrap()
            .to_string_lossy()
    );
    wait_console(&host, &want).await;
}

/// 爬虫:两页互链，站点地图应当把两页都访问到。
#[tokio::test]
async fn 爬虫生成站点地图() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::BrowserAccess as _;
    use riot_tools::tools::pentest::{crawl_next, link_host};

    // 爬虫工具本身要 scope + 真实 host（data: 没有 host），这里直接验证
    // 驱动爬虫的纯逻辑在真实链接上成立:同 host 的链接会被挑出来续爬。
    let host = host_browser(app, profile("crawl"));
    host.navigate(
        "data:text/html,<body><a href='https://x.test/a'>a</a>\
         <a href='https://x.test/b'>b</a><a href='https://y.test/c'>c</a></body>",
    )
    .await
    .expect("导航");

    // 从页面取链接（绝对 URL），交给爬虫的挑选逻辑。
    let raw = host
        .evaluate("JSON.stringify([...document.querySelectorAll('a')].map(a => a.href))")
        .await
        .expect("取链接");
    let links: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    assert_eq!(link_host("https://x.test/a").as_deref(), Some("x.test"));
    let next = crawl_next(&links, "x.test", &std::collections::HashSet::new());
    assert_eq!(next.len(), 2, "只跟同 host 的两条：{next:?}");
    assert!(next.iter().all(|u| u.contains("x.test")), "{next:?}");
}

/// 从快照文本里找某个元素的编号。
fn ref_in_snapshot(snap: &str, needle: &str) -> u32 {
    snap.lines()
        .filter(|l| l.contains(needle))
        .find_map(|l| {
            let end = l.find(']')?;
            l.strip_prefix('[')?.get(..end - 1)?.parse().ok()
        })
        .unwrap_or_else(|| panic!("快照里找不到 {needle} 的编号：\n{snap}"))
}

/// 探路:CDP 的 screencast 在离屏渲染下能不能出帧。
///
/// 如果能，面板的画面通道就不需要共享内存 —— Chromium 直接给 JPEG，
/// 比原始 BGRA 小二十倍，而且编码是它自己做的。这决定了下一步的架构，
/// 所以先花一个用例问清楚。
#[tokio::test]
async fn screencast_在离屏模式下能出帧() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("cast")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    let tab = Tab {
        browser: &browser,
        id,
    };

    ops::navigate(
        tab,
        "data:text/html;charset=utf-8,<body style='background:%23c00'><h1>CAST</h1></body>",
    )
    .await
    .expect("导航");

    tab.cdp(
        "Page.startScreencast",
        serde_json::json!({
            "format": "jpeg",
            "quality": 60,
            "maxWidth": 1280,
            "maxHeight": 800,
        }),
    )
    .await
    .expect("开 screencast");

    // screencastFrame 是不带 id 的 CDP 事件，走事件流。
    let ev = wait_for(&mut rx, 30, "screencast 帧", |e| {
        matches!(e, Event::Cdp { payload, .. }
            if payload.get("method").and_then(|m| m.as_str()) == Some("Page.screencastFrame"))
    })
    .await;

    let Event::Cdp { payload, .. } = ev else {
        unreachable!()
    };
    let data = payload["params"]["data"].as_str().expect("帧数据");
    assert!(data.len() > 500, "帧太小，可能是空白：{} 字节", data.len());

    // JPEG 的 base64 一定以 /9j/ 开头（FF D8 FF）。验一下确实是图，
    // 而不是某个恰好非空的字符串。
    assert!(
        data.starts_with("/9j/"),
        "应当是 JPEG：{}",
        &data[..20.min(data.len())]
    );

    browser.shutdown().await;
}

/// 画面通道要能**持续**出帧，不是只出一帧。
///
/// `[约束]` Chromium 只在上一帧被 ack 之后才发下一帧。漏 ack 的表现是
/// 画面永久定格在第一帧，而且不报任何错 —— 看起来像页面卡住了。所以
/// 这条必须断言"至少两帧"，只验一帧的用例挡不住这个 bug。
#[tokio::test]
async fn 画面能持续推送而不是只出一帧() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    // navigate 是 trait 方法，要 trait 在作用域里。
    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("cast2"));

    // 页面自己动起来，保证有新帧可推 —— 静止页面 Chromium 不会重复发。
    let page = "data:text/html;charset=utf-8,\
        <body style='background:%23111'>\
        <h1 id=t style='color:%230f0'>0</h1>\
        <script>let n=0;setInterval(()=>{t.textContent=++n},100)</script>\
        </body>";
    host.navigate(page).await.expect("导航");

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");

    let mut got = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while got.len() < 3 {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "20 秒内只收到 {} 帧", got.len());
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(f)) => got.push(f),
            Ok(None) => panic!("帧通道断了，只收到 {} 帧", got.len()),
            Err(_) => panic!("等帧超时，只收到 {} 帧", got.len()),
        }
    }

    assert!(got[0].width > 0 && got[0].height > 0, "帧要带尺寸");
    // Frame.data 是解好的原始字节（base64 在宿主侧就解掉），
    // 所以这里验的是 JPEG 的魔数 FF D8 FF，不是 base64 的 "/9j/"。
    assert!(
        got.iter().all(|f| f.data.starts_with(&[0xFF, 0xD8, 0xFF])),
        "每帧都该是 JPEG"
    );

    host.stop_screencast().await;
}

#[tokio::test]
async fn 改视口之后帧尺寸跟着变() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("resize")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    // 这个用例只用低层命令，不需要 Tab 句柄。

    browser
        .send(&Command::Resize {
            tab: id,
            width: 640,
            height: 480,
            scale: 1.0,
        })
        .expect("发 resize");

    // `[约束]` 尺寸必须真的传到 CEF。只改本地变量而没调 was_resized 的话，
    // 帧会一直是旧尺寸，面板上表现为"拖动没反应"。
    wait_for(&mut rx, 30, "640x480 的帧", |e| {
        matches!(
            e,
            Event::Frame {
                width: 640,
                height: 480,
                ..
            }
        )
    })
    .await;

    browser.shutdown().await;
}

/// screencast 开着的时候把面板拖大，画面要跟上。
///
/// `[约束]` 这条盯的是"只能缩不能放"。用户拖窗口时 screencast 已经在推，
/// resize 是打在一个进行中的会话上的 —— 和"先 resize 再开 screencast"
/// （下面那条用例）走的不是同一条时序。放大跟不上的现象:面板变大后
/// 画面还是旧尺寸，等比铺放后右侧/下侧留黑边，而缩小看起来一切正常。
#[tokio::test]
async fn screencast_进行中放大面板画面要跟上() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("cast-grow"));

    // `[约束]` 页面必须是静止的。带动画的页面每 100ms 就有新 damage，
    // capturer 错过一帧还有下一帧兜着 —— 而用户看的多数页面（文档、
    // 聊天记录）加载完就不动了，resize 之后要是没抓到重排后的那一帧，
    // 画面就永远停在中间态上。动画页面测不出这个。
    let page = "data:text/html;charset=utf-8,\
        <body style='background:%23111;color:%230f0'><h1>STATIC</h1></body>";
    host.navigate(page).await.expect("导航");

    // 从一块小面板开始推。scale=2 对齐 Retina —— 放大的回归只在高密度下
    // 出现过，1x 一直是好的。
    host.resize(600, 500, 2.0).await.expect("初始视口");
    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");

    // 等画面稳定在初始尺寸上 —— 确认会话真的按 600x500 在推。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "20 秒内没等到 600x500 的帧");
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等初始帧失败");
        };
        if (f.width, f.height) == (600, 500) {
            break;
        }
    }

    // 先缩小 —— 用户拖窗口通常先把它压窄，这一步看起来总是正常的。
    host.resize(400, 500, 2.0).await.expect("缩小视口");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "20 秒内没等到缩小后 400x500 的帧");
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等缩小帧失败");
        };
        if (f.width, f.height) == (400, 500) {
            break;
        }
    }

    // 再拖大。此刻 screencast 还开着 —— 正是用户拖窗口的路径。
    host.resize(1100, 900, 2.0).await.expect("放大视口");

    // 排版视口要真的变大。metadata 跟上了、页面还按旧宽度排版的话，
    // 帧的右侧全是黑 —— 用户看到的正是"面板拖大了、页面缩在左边"。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let got = host
            .evaluate("`${innerWidth}x${innerHeight}`")
            .await
            .unwrap_or_default();
        if got == "1100x900" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "放大后 20 秒排版视口还是 {got}，没到 1100x900"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !left.is_zero(),
            "放大后 20 秒内没等到 1100x900 的帧，收到过：{seen:?}"
        );
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等放大后的帧失败，收到过：{seen:?}");
        };
        if (f.width, f.height) == (1100, 900) {
            // 元数据跟上还不够:JPEG 的真实像素也要是新表面的大小。
            // 表面没放大的话，这里解出来还是旧的 1200x1000。
            let real = jpeg_size(&f.data);
            assert_eq!(
                real,
                (2200, 1800),
                "元数据说 1100x900@2x，JPEG 却是 {real:?} —— 表面没跟着放大"
            );
            break;
        }
        let size = (f.width, f.height);
        if !seen.contains(&size) {
            seen.push(size);
        }
    }

    host.stop_screencast().await;
}

/// 推给面板的画面要按面板的尺寸出。
///
/// `[约束]` 这条盯的是黑边。面板把画面等比缩放后铺进自己那块地方，帧的
/// 比例和面板对不上时，短的那一边两侧就空出来 —— 视口钉死在 1280×800、
/// 面板又是竖着的一条时，上下各留两百多像素，用户看到的是"页面只占中间
/// 一截"。
///
/// 上一条用例验的是 OSR 的 `Frame` 元数据，这条验的是 screencast 的帧 ——
/// 面板显示的是后者。两者由 Chromium 里不同的东西驱动，OSR 跟上了不等于
/// screencast 也跟上了。
#[tokio::test]
async fn 画面尺寸跟着面板走() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("cast-size"));

    // 页面要一直在动，否则 Chromium 认为没有新内容，不会再发帧。
    let page = "data:text/html;charset=utf-8,\
        <body style='background:%23111'>\
        <h1 id=t style='color:%230f0'>0</h1>\
        <script>let n=0;setInterval(()=>{t.textContent=++n},100)</script>\
        </body>";
    host.navigate(page).await.expect("导航");

    // 一块竖着的面板。这个比例（0.8）和默认的 1280×800（1.6）差得足够远，
    // 视口没跟上的话帧的比例一眼就能看出不对。
    host.resize(720, 900, 1.0).await.expect("改视口");

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");

    // 头几帧可能还是旧尺寸 —— 改视口到渲染跟上之间隔着一次重排。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !left.is_zero(),
            "20 秒内没等到 720x900 的帧，收到过：{seen:?}"
        );
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等帧失败，收到过：{seen:?}");
        };
        if (f.width, f.height) == (720, 900) {
            break;
        }
        let size = (f.width, f.height);
        if !seen.contains(&size) {
            seen.push(size);
        }
    }

    host.stop_screencast().await;
}

/// 帧要按屏幕的像素密度出，不是按 CSS 像素。
///
/// `[约束]` 这条盯的是"糊"。面板在 Retina 上占的是两倍物理像素，帧按一倍
/// 出的话，浏览器要放大一倍才铺得满，文字边缘全是虚的。而尺寸、比例、点击
/// 位置全都是对的 —— 这种糊看起来只像是 JPEG 质量调低了，几乎不会有人往
/// "渲染分辨率"上想。
///
/// 两个数一起断言:元数据要留在 CSS 像素（面板的点击换算依赖它），JPEG 的
/// 真实像素要是它的两倍（清晰度靠它）。只验一个的话，另一个错了照样绿。
#[tokio::test]
async fn 帧按屏幕的像素密度出() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("dpi"));

    // 页面要一直在动，否则 Chromium 认为没有新内容，不会再发帧。
    let page = "data:text/html;charset=utf-8,\
        <body style='background:%23fff'>\
        <h1 id=t>0</h1>\
        <script>let n=0;setInterval(()=>{t.textContent=++n},100)</script>\
        </body>";
    host.navigate(page).await.expect("导航");

    const W: u32 = 700;
    const H: u32 = 900;
    const SCALE: u32 = 2;
    host.resize(W as i32, H as i32, SCALE as f32)
        .await
        .expect("改视口");

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");

    // 抓拍器是按开的那一刻的画面配的，头几帧可能还是旧尺寸。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut seen: Vec<((u32, u32), (u16, u16))> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !left.is_zero(),
            "20 秒内没等到 {W}x{H} 的 CSS 尺寸配 {}x{} 的真实像素，收到过：{seen:?}",
            W * SCALE,
            H * SCALE,
        );
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等帧失败，收到过：{seen:?}");
        };
        let real = jpeg_size(&f.data);
        if (f.width, f.height) == (W, H) && real == ((W * SCALE) as u16, (H * SCALE) as u16) {
            break;
        }
        let pair = ((f.width, f.height), real);
        if !seen.contains(&pair) {
            seen.push(pair);
        }
    }

    host.stop_screencast().await;
}

/// 画面缩小显示时（Web 模式），页面按够用的密度渲染，帧仍按面板的物理像素出。
///
/// `[约束]` 这条盯的是"Web 模式滚动比自适应卡"。视口 1280 宽、面板只有
/// 500 宽时，按屏幕的 2× 渲染是 2560 宽的表面，推流再缩回 1000 像素 ——
/// 多渲染的四倍像素全丢在缩小里。密度要真的落到页面上（`devicePixelRatio`），
/// 光是宿主算对了不算数。
///
/// 另一头也要钉住：帧的真实像素得贴着面板的物理宽度（500 × 2），不能跟着
/// 渲染密度一起掉到一半 —— 那样省是省了，面板上是糊的。
#[tokio::test]
async fn 缩小显示时页面按够用的密度渲染() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("web-density"));

    // 页面要一直在动，否则 Chromium 认为没有新内容，不会再发帧。
    let page = "data:text/html;charset=utf-8,\
        <body style='background:%23fff'>\
        <h1 id=t>0</h1>\
        <script>let n=0;setInterval(()=>{t.textContent=++n},100)</script>\
        </body>";
    host.navigate(page).await.expect("导航");

    // 视口 1280×1500、屏幕 2×、面板画面区 500×900。
    host.resize_view(1280, 1500, 2.0, 500, 900)
        .await
        .expect("改视口");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let got = host
            .evaluate("`${innerWidth}x${innerHeight}@${devicePixelRatio}`")
            .await
            .unwrap_or_default();
        if got == "1280x1500@1" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "20 秒后页面还是 {got}，该是 1280x1500@1"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");

    // 帧按比例缩进 1000×1800 的上限：宽先顶到，1280:1500 → 1000:1172 上下。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut seen: Vec<((u32, u32), (u16, u16))> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !left.is_zero(),
            "20 秒内没等到 1280x1500 的 CSS 尺寸配约 1000 宽的真实像素，收到过：{seen:?}"
        );
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等帧失败，收到过：{seen:?}");
        };
        let real = jpeg_size(&f.data);
        if (f.width, f.height) == (1280, 1500) && (990..=1000).contains(&real.0) {
            break;
        }
        let pair = ((f.width, f.height), real);
        if !seen.contains(&pair) {
            seen.push(pair);
        }
    }

    // 面板拉宽到接近视口：密度要回到屏幕的 2×，否则是糊的。
    host.resize_view(1280, 800, 2.0, 1100, 688)
        .await
        .expect("拉宽面板");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let got = host
            .evaluate("`${innerWidth}x${innerHeight}@${devicePixelRatio}`")
            .await
            .unwrap_or_default();
        if got == "1280x800@2" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "拉宽后 20 秒页面还是 {got}，该是 1280x800@2"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    host.stop_screencast().await;
}

/// 从 JPEG 头里读真实像素尺寸。
///
/// screencast 的元数据只报 CSS 尺寸，倍率对不对得把图本身解出来看 ——
/// 倍率的定义就是这两者的比。
fn jpeg_size(b: &[u8]) -> (u16, u16) {
    let mut i = 2; // 跳过 SOI
    while i + 9 < b.len() {
        if b[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = b[i + 1];
        let len = usize::from(u16::from_be_bytes([b[i + 2], b[i + 3]]));
        // SOFn 是帧头，尺寸在段内第 3..7 字节。0xC4/0xC8/0xCC 长得像但是
        // 霍夫曼表之类，不带尺寸。
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let h = u16::from_be_bytes([b[i + 5], b[i + 6]]);
            let w = u16::from_be_bytes([b[i + 7], b[i + 8]]);
            return (w, h);
        }
        i += 2 + len;
    }
    panic!("JPEG 里没找到 SOF 段");
}

/// 面板上的滚轮要真的能把页面滚起来，**两个方向都要**。
///
/// 走的是前端原样发过来的那条 JSON。这一段坏过两次，现象都是"滚轮没反应"：
///
/// - 竖轴：字段名 `deltaY` 对不上 Rust 侧的 `delta_y`，命令在 Tauri 解析
///   参数时就失败了，前端又把 reject 吞掉 —— 看起来像 Chromium 不支持滚动。
/// - 横轴：这一层压根没收 `deltaX`，宿主往 CDP 里写死一个 0 —— 看起来像
///   页面自己没有横向滚动条。而面板通常只有半个窗口宽，页面比它宽是常态。
///
/// 单元测试盯字段名，这条盯的是"页面真的动了":CDP 的 `mouseWheel` 在离屏
/// 渲染下有没有效，只有真的滚一次才知道。
#[tokio::test]
async fn 面板的滚轮能横竖两个方向滚动页面() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("wheel"));

    // 页面把滚动位置打进 console，再从 console 工具读回来 —— 那是这一层
    // 唯一现成的"页面内部状态"窗口。
    //
    // 别改成写 location.hash：data: 页面是不透明来源，Chromium 直接拦掉顶层
    // 的 data URL 导航，改 hash 也不例外。用它做判据的话，滚动明明生效了，
    // 用例照样红。
    let page = "data:text/html;charset=utf-8,\
        <body style='width:5000px;height:5000px;margin:0'>\
        <script>onscroll=()=>{\
            console.log('at='+Math.round(scrollX)+','+Math.round(scrollY))}</script>\
        </body>";
    host.navigate(page).await.expect("导航");

    // 照抄面板发出去的那条 JSON，字段名一个不改。
    let input: riot_host_lib::browser::access::Input = serde_json::from_value(serde_json::json!({
        "kind": "scroll", "x": 100.0, "y": 100.0, "deltaX": 400.0, "deltaY": 600.0,
    }))
    .expect("解析面板输入");
    host.send_input(input).await.expect("发滚动");

    // 滚动要经过合成器再回到主线程，不是同步的。轮询等它落地。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    // console 读一次清一次，所以跨轮累积 —— 两个方向的滚动可能落在不同的两轮里。
    let mut logs: Vec<String> = Vec::new();
    loop {
        logs.extend(host.console().await.expect("读 console"));
        let moved = logs
            .iter()
            .filter_map(|l| l.split_once("at="))
            .filter_map(|(_, at)| at.trim().split_once(','))
            .filter_map(|(x, y)| Some((x.parse::<i32>().ok()?, y.parse::<i32>().ok()?)))
            .fold((0, 0), |(mx, my), (x, y)| (mx.max(x), my.max(y)));
        // 两个轴分开断言。合起来判"动了没"的话，横轴那个 bug 会被竖轴的
        // 成功盖过去 —— 那正是它上次溜过去的方式。
        if moved.0 > 0 && moved.1 > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "10 秒内页面没有朝两个方向都滚动（最远到 {moved:?}），console 里只有：{logs:?}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// 中文要能输进页面里。
///
/// `[约束]` 这条盯的是"只能输入英文"。中文走输入法：先组字（拼音在候选窗口
/// 里）、再确认（汉字上屏）。面板把键盘挂在一个普通 div 上的时候，输入法压根
/// 挂不上来 —— 拼音的原始字母被当成普通字符送进页面，于是英文正常、中文永远
/// 是一串字母。
///
/// 组字和确认要分别验:
///
/// - 组字要能显示。只发最终结果也"能用"，但带自动补全的搜索框在你打完之前
///   一个字都不显示，那不叫能用。
/// - 确认要**替掉**临时内容，不是追加。insertText 底下是 ImeCommitText，
///   所以这件事是免费的 —— 但一旦有人把它改成 dispatchKeyEvent，页面里就会
///   变成"ni你"，而这种错只有中文用户看得见。
#[tokio::test]
async fn 输入法的组字和确认都落进页面() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_host_lib::browser::access::Input;
    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("ime"));

    // 输入框把自己的值打进 console —— 这一层唯一现成的"页面内部状态"窗口。
    //
    // 加载时也打一条:它同时是同步点和判据。等到它说明文档在跑、console
    // 钩子也装上了 —— 少了这一条，"文字没送到"和"钩子没装上"在结果里
    // 长得一模一样，都是一个空数组。
    let page = "data:text/html;charset=utf-8,\
        <body style='margin:0'>\
        <input id=i style='position:absolute;left:0;top:0;width:300px;height:40px' \
         oninput='console.log(\"值=\"+i.value)'>\
        <script>console.log('页面就绪')</script>\
        </body>";
    host.navigate(page).await.expect("导航");
    wait_console(&host, "log: 页面就绪").await;

    // 点进输入框，而不是靠 autofocus。用户就是这么做的，而 autofocus 在
    // 离屏渲染下不保证能把焦点真的落到元素上 —— 那时候后面发的文字会
    // 落进虚空，现象和"输入法没接上"一模一样。
    host.resize(600, 400, 1.0).await.expect("定视口");
    host.send_input(Input::Click {
        x: 50.0,
        y: 20.0,
        button: "left".into(),
    })
    .await
    .expect("点输入框");

    // 组字：拼音还没确认，页面里就该有临时内容了。
    host.send_input(Input::Compose { text: "ni".into() })
        .await
        .expect("发组字");
    wait_console(&host, "log: 值=ni").await;

    // 确认。
    host.send_input(Input::Text { text: "你".into() })
        .await
        .expect("发确认");
    // 精确匹配:追加而不是替换的话这里是"值=ni你"，包含式判断会放过它。
    wait_console(&host, "log: 值=你").await;
}

/// 等 console 里出现某一条完整的记录。
async fn wait_console(host: &riot_host_lib::browser::access::HostBrowser, want: &str) {
    use riot_protocol::browser::BrowserAccess as _;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let logs = host.console().await.expect("读 console");
        if logs.iter().any(|l| l == want) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "10 秒内 console 里没出现「{want}」，只有：{logs:?}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// 整页截图必须把折叠下方的内容真的渲染出来，而不是拿视口平铺。
///
/// `[约束]` 离屏渲染下不能用 `captureBeyondViewport`：视口外的区域不会
/// 真正排版，Chromium 拿当前视口的帧重复填充 —— 用户拿到的截图是同一屏
/// 内容摞了十几遍（真实发生过，一张 cursor.com 的整页截图里首屏重复了
/// 十次）。这条用四段纯色带钉住:每种颜色只出现在自己的高度区间，平铺时
/// 中下段采到的全是首屏的颜色，立刻红。
#[tokio::test]
async fn 整页截图不平铺视口() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("fullpage"));

    // 四段 1200px 的纯色，总高 4800 —— 远超视口，逼出"视口外"的渲染路径。
    let page = "data:text/html;charset=utf-8,\
        <body style='margin:0'>\
        <div style='height:1200px;background:%23e53935'></div>\
        <div style='height:1200px;background:%2343a047'></div>\
        <div style='height:1200px;background:%231e88e5'></div>\
        <div style='height:1200px;background:%23fdd835'></div>\
        </body>";
    host.navigate(page).await.expect("导航");

    // 整页：full_page = true（默认只截视口）。
    let shot = host.screenshot(false, true, false).await.expect("截图");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(shot)
        .expect("合法 base64");
    let img = image::load_from_memory(&bytes)
        .expect("解得开 JPEG")
        .to_rgb8();
    let (w, h) = img.dimensions();

    // 高度 = 页面内容高度（CSS 像素、1× 出图）。矮一截说明整页路径没走到。
    assert!(
        (4700..=4900).contains(&h),
        "整页截图高度该约 4800，实际 {w}×{h}"
    );

    // 每段中点采一个像素。JPEG 有损，±32 足够分辨这四种颜色。
    let near = |got: image::Rgb<u8>, want: [u8; 3]| {
        got.0.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 32)
    };
    let bands: [(u32, [u8; 3], &str); 4] = [
        (600, [0xe5, 0x39, 0x35], "红"),
        (1800, [0x43, 0xa0, 0x47], "绿"),
        (3000, [0x1e, 0x88, 0xe5], "蓝"),
        (4200, [0xfd, 0xd8, 0x35], "黄"),
    ];
    for (y, want, name) in bands {
        let got = *img.get_pixel(w / 2, y);
        assert!(
            near(got, want),
            "y={y} 该是{name}色带 {want:?}，实际 {:?} —— 视口外的内容没有真的渲染",
            got.0
        );
    }
}

/// 给模型的截图不能跟着面板的屏幕密度长大。
///
/// `[约束]` 这条盯的是"模型截不了图"。面板在 Retina 上按 2× 渲染（为了给人
/// 看清），而截图工具有体积上限 —— 出图跟着密度走的话，同一个页面在外接屏上
/// 能截、在内置屏上就撞上限失败。而模型收到"截图太大"之后不会重试，它会
/// 换一条路:去 shell 里 screencapture 整个屏幕，然后拿着一张截错的图分析。
/// 那正是这个 bug 被发现的方式。
///
/// 判据有两条：出图的**像素尺寸**两个密度下一样（这是真正要守的）；体积在
/// 2 倍以内。体积不会完全一样 —— 2× 的图是原生拍完再缩到 1× 的，相当于超采样，
/// 细节更多，同样尺寸的 JPEG 实测大 1.6 倍；而跟着密度出原生图时是 2.5 倍。
#[tokio::test]
async fn 截图体积不随屏幕密度变化() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("shot"));

    // 一个"几屏高、有配色"的页面，接近真实站点 —— 纯白页压得太狠，
    // 密度带来的差别会被压缩率吃掉，测不出问题。
    let page = "data:text/html;charset=utf-8,\
        <body style='font:14px system-ui;margin:0'><div id=box></div>\
        <script>box.innerHTML=[...Array(80)].map((_,i)=>\
          '<p style=\"margin:6px;padding:8px;background:hsl('+(i*7%360)+',60%,85%)\">\
           第 '+i+' 行 some english text 混排 '+i+'</p>').join('');</script></body>";

    let mut sizes = Vec::new();
    let mut dims = Vec::new();
    for scale in [1.0_f32, 2.0] {
        host.resize(900, 1000, scale).await.expect("视口");
        host.navigate(page).await.expect("导航");
        let shot = host.screenshot(false, false, false).await.expect("截图");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&shot)
            .expect("合法 base64");
        let img = image::load_from_memory(&bytes).expect("解得开 JPEG");
        dims.push((img.width(), img.height()));
        // 工具那边的上限是 2_000_000 字节。留出余量:真实页面比这个测试页
        // 更花，而撞上限的表现是工具直接失败。
        assert!(
            shot.len() < 1_000_000,
            "scale={scale} 时截图 {} KB，离工具上限太近了",
            shot.len() / 1024
        );
        sizes.push(shot.len());
    }

    assert_eq!(dims[0], dims[1], "出图的像素尺寸跟着屏幕密度变了");
    assert_eq!(dims[0], (900, 1000), "视口截图该按 CSS 尺寸出图");
    let (one, two) = (sizes[0] as f64, sizes[1] as f64);
    assert!(
        (two / one) < 2.0,
        "2× 的截图是 1× 的 {:.1} 倍（{} KB vs {} KB）—— 出图跟着屏幕密度走了",
        two / one,
        sizes[1] / 1024,
        sizes[0] / 1024,
    );
}

/// 多个标签页同时活着，各有各的页面和历史。
///
/// `[约束]` 这条盯的是"标签页真的是独立页面"。同一个进程里开多个 CEF
/// browser 是这个功能的地基 —— 要是它们其实共用一个页面，现象会是"切标签
/// 之后两个标签显示同一个网站"，而所有单标签的用例照常绿。
///
/// 顺带钉住三条界面语义:新开的页要变成活动页、关掉活动页要顺位接替、
/// 关掉最后一页回空清单（面板据此把自己收起来，和关掉最后一个标签页等于
/// 关窗口一个道理）。
#[tokio::test]
async fn 多个标签页各自独立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("tabs"));

    let page = |tag: &str| format!("data:text/html;charset=utf-8,<h1>{tag}</h1>");

    // 第一页。工具层的 navigate 作用在活动页上，而这时候活动页是自动开的
    // 那一个 —— 面板还没开，标签页也是这一刻才现开的。
    host.navigate(&page("AAA")).await.expect("导航到 A");
    let s = host.state().await.expect("取状态");
    assert_eq!(s.tabs.len(), 1, "第一次用到时该自动开一页");
    let first = s.tabs[0].id;
    assert!(s.tabs[0].url.contains("AAA"));

    // 第二页。
    let s = host.open_tab().await.expect("开第二页");
    assert_eq!(s.tabs.len(), 2, "应当有两页了");
    let second = s.active;
    assert_ne!(second, first, "新页要有自己的号");
    assert_eq!(s.active_tab().url, "", "新页停在空白页");
    assert!(!s.active_tab().can_back, "新页身后什么都没有");

    host.navigate(&page("BBB")).await.expect("导航到 B");
    let s = host.state().await.expect("取状态");
    let a = s.tabs.iter().find(|t| t.id == first).expect("第一页还在");
    let b = s.tabs.iter().find(|t| t.id == second).expect("第二页在");
    // 这两条断言是整条用例的核心:两个标签页停在**各自**的地址上。
    assert!(
        a.url.contains("AAA"),
        "第一页不该被第二页的导航带走：{}",
        a.url
    );
    assert!(b.url.contains("BBB"), "第二页应当在 B：{}", b.url);

    // 切回第一页，工具栏和模型的工具都要跟着换过去。
    let s = host.select_tab(first).await.expect("切回第一页");
    assert_eq!(s.active, first);
    assert!(s.active_tab().url.contains("AAA"));
    let snap = host.snapshot(None).await.expect("快照");
    assert!(
        snap.contains("AAA") && !snap.contains("BBB"),
        "模型看到的应当是当前活动页：{snap}"
    );

    // 关掉活动页 —— 剩下的那页接替。
    let s = host.close_tab(first).await.expect("关第一页");
    assert_eq!(s.tabs.len(), 1);
    assert_eq!(s.active, second, "关掉活动页要顺位接替");
    assert!(s.active_tab().url.contains("BBB"));

    // 关掉最后一页 —— 空清单，不补新页。补一页的话，只剩一页时那个关闭键
    // 就变成了"清空当前页"，按下去看起来什么都没发生。
    let s = host.close_tab(second).await.expect("关最后一页");
    assert!(s.tabs.is_empty(), "最后一页关掉后不该再有页：{:?}", s.tabs);
    assert_eq!(s.active_tab(), TabInfo::default(), "没有活动页");

    // 但浏览器进程还活着:模型的工具下次用到时应当现开一页，而不是报
    // "浏览器不可用"。用户关掉面板不等于关掉模型的浏览器。
    host.navigate(&page("CCC"))
        .await
        .expect("关完之后模型还能用");
    let s = host.state().await.expect("取状态");
    assert_eq!(s.tabs.len(), 1, "该现开一页");
    assert!(s.active_tab().url.contains("CCC"));
}

/// 页面开新窗口的请求要被拦成一条事件，而且不能碰到母页面。
///
/// `[约束]` 离屏渲染下**不能**让 CEF 按默认行为创建弹窗，理由有两层，
/// 而第二层是真正咬人的那个（见 `OsrLifeSpan::on_before_popup`）：
///
/// 1. 离屏渲染是**每个 browser** 的设置。CEF 给弹窗的 `WindowInfo` 是默认值，
///    于是它走有窗模式 —— 一个飘在 Riot 外面的原生浏览器窗口。
/// 2. 弹窗默认共用母页面的 client，而 client 里钉着标签页号。弹窗的
///    `on_after_created` / `on_before_close` 报的都是**母页面的号**：前者把
///    表里母页面的句柄换成弹窗的，后者（用户关掉那个窗口时）把母页面整条
///    抹掉。母页面的 CEF browser 还活着、画面还在，但从此没人能对它发命令。
///
/// 所以这条盯三件事：请求变成了 `PopupRequested`；号没有被顶掉（不该再来
/// 一条 `TabOpened`）；母页面照旧能收命令。第 2 条坏掉时前两条都还是绿的，
/// 而现象是"面板卡死"，唯一线索是一串指向明明开着的号的"标签页不存在"。
#[tokio::test]
async fn 弹窗被拦成事件而母页面还能用() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let browser = Browser::spawn(app, Some(profile("popup")), tx)
        .await
        .expect("起浏览器");
    wait_for(&mut rx, 30, "ready", |e| matches!(e, Event::Ready)).await;
    let id = open_tab(&browser, &mut rx).await;
    let tab = Tab {
        browser: &browser,
        id,
    };

    // `userGesture` 不能省：没有手势的 `window.open` 会被 Chromium 自己的
    // 弹窗拦截挡在 CEF 之前，那样这条用例测的就是拦截器而不是我们的处理。
    tab.cdp(
        "Runtime.evaluate",
        serde_json::json!({
            "expression": "window.open('https://example.com/opened')",
            "userGesture": true,
        }),
    )
    .await
    .expect("发 window.open");

    let ev = wait_for(&mut rx, 20, "弹窗请求", |e| {
        matches!(e, Event::PopupRequested { .. })
    })
    .await;
    let Event::PopupRequested {
        source,
        url,
        background,
    } = ev
    else {
        unreachable!("上面的谓词只放 PopupRequested 过")
    };
    assert_eq!(source, id, "要报出是哪一页发起的 —— 新页要排在它右边");
    assert!(url.contains("example.com/opened"), "地址要带过来：{url}");
    assert!(!background, "普通的 window.open 是前台打开");

    // 号没被顶掉。母页面自己既没有重开也没有关掉 —— 这一段在修好之前
    // 会收到弹窗那个 browser 报出来的 `TabOpened { tab: 1 }`。
    let quiet = tokio::time::Instant::now() + Duration::from_millis(1500);
    loop {
        let left = quiet.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(Event::TabOpened { tab })) => panic!("标签页 {tab} 不该再开一次"),
            Ok(Some(Event::TabClosed { tab })) => panic!("标签页 {tab} 不该被关掉"),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("浏览器进程没了"),
            Err(_) => break,
        }
    }

    // 母页面照旧能收命令。句柄被顶掉的话这里等不到 LoadEnd，
    // 换来的是一条 "标签页 1 不存在"。
    //
    // 标记用 ASCII：Chromium 报回来的地址是百分号转义过的，拿中文去比
    // 永远比不上（同一个坑写在 `BLANK_PAGE` 上）。
    let page = "data:text/html;charset=utf-8,<h1>ALIVE</h1>";
    browser
        .send(&Command::Navigate {
            tab: id,
            url: page.into(),
        })
        .expect("发导航");
    wait_for(
        &mut rx,
        20,
        "母页面加载完",
        |e| matches!(e, Event::LoadEnd { tab, url, .. } if *tab == id && url.contains("ALIVE")),
    )
    .await;
}

/// 点外链要开在新标签页里，而且原来那页留在原地。
///
/// 这是 [`弹窗被拦成事件而母页面还能用`] 那条事件的另一半：子进程只报告，
/// 号由这一层发、页由这一层开。少了这一半的现象是"点外链什么都没发生"。
#[tokio::test]
async fn 点外链开在新标签页里() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::{BrowserAccess as _, Target};
    let host = host_browser(app, profile("popup-tab"));

    // 走真的鼠标点击（`Input.dispatchMouseEvent`），因为用户就是这么点的 ——
    // 而且真实点击自带手势，不会撞上 Chromium 的弹窗拦截。
    //
    // `[约束]` 页面里不能出现 `#`。这一整段是 data: URL 的内容，`#` 在那里
    // 是片段分隔符 —— 页面会从那儿被截断，现象是"点不到那个链接"。
    let page = "data:text/html;charset=utf-8,\
        <a target=_blank href='data:text/plain,BBB'>去别处</a>\
        <h1>AAA</h1>";
    host.navigate(page).await.expect("导航到 A");
    let first = host.state().await.expect("取状态").active;

    host.click(Target::Text("去别处".into()))
        .await
        .expect("点链接");

    // 开页是异步的（子进程报事件 → 这一层开页 → 等它就绪），点击返回时
    // 通常还没开完。
    let s = wait_tabs(&host, 2).await;
    assert_eq!(s.tabs.len(), 2, "外链该开成第二页：{:?}", s.tabs);
    assert_eq!(s.tabs[0].id, first, "新页要排在发起那页的右边");
    assert_eq!(s.active, s.tabs[1].id, "前台打开 —— 新页就是当前页");
    assert!(
        s.tabs[0].url.contains("AAA"),
        "原来那页要留在原地：{}",
        s.tabs[0].url
    );

    // 两页各自独立:切回去还是 A，说明新页没有顶掉旧页的 browser。
    let s = host.select_tab(first).await.expect("切回第一页");
    assert!(s.active_tab().url.contains("AAA"));
}

/// 公网页面访问本机服务不能悬着；别的权限提示要当场拒绝，也不能悬着。
///
/// `[约束]` 这条盯的是子进程有没有替用户应答权限提示。Chromium 142 起，
/// 公网页面打向 `http://localhost` 的请求要先过 Local Network Access 提示；
/// Alloy 风格下不实现 `PermissionHandler` 的默认处理是 IGNORE —— 请求
/// 不放行也不拒绝，**永远悬着**，而离屏渲染没有 UI 能替它弹出来。现象是
/// https 页面里每个打向本机的 fetch 都等到调用方自己超时，本机服务一个
/// 字节都收不到，错误长得和"后端没起来"一样（人会归到 Mixed Content，模型
/// 会去查服务端）。"前端在线上、后端在本机调试"这类排障正好踩在这条路上。
///
/// 三个判据缺一不可：回环要真的通（服务端收到请求）；局域网要**明确**被
/// 拒（不是放行，那等于把内网暴露给模型访问的每个页面）；通知这类别的
/// 权限也要**明确**被拒（一个 denied 让页面走它自己的降级分支，悬着的
/// promise 什么都走不到）。只验第一条的话，一个"全部 ACCEPT"的实现照样绿。
#[tokio::test]
async fn 公网页面能访问本机服务而别的权限提示当场拒绝() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    use std::io::{Read as _, Write as _};

    // 一个最小的本机 HTTP 服务：记下有没有收到请求，回一个带 CORS 头的 200。
    // 用 std 的阻塞监听跑在独立线程上 —— 要验的正是"请求真的到了本机"，
    // 页面那边的 200 只能说明浏览器认为通了，服务端的计数才是铁证。
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑本机端口");
    let port = listener.local_addr().expect("端口").port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = std::sync::Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\n\
                  Access-Control-Allow-Private-Network: true\r\n\
                  Content-Length: 2\r\nConnection: close\r\n\r\nok",
            );
        }
    });

    let host = host_browser(app, profile("lna"));

    // 必须是**真实的公网 https** 页面。data: 页面是不透明来源、非安全上下文，
    // 打向本机的请求被 CORS 直接拒掉（InsecureLocalNetwork），根本走不到
    // 权限提示；file:// 页面又免检。只有 https 页面会撞上那道提示。
    host.navigate("https://example.com/")
        .await
        .expect("导航到公网页面");

    // 每个 fetch 自带 3 秒超时。修复前它们会一直悬着，靠这个超时把悬着
    // 变成一个可断言的字符串，而不是让用例等满 CDP 的 30 秒。
    let probe = |url: String| {
        format!(
            "(async () => {{ try {{ \
                const r = await fetch({url:?}, {{mode: 'no-cors', signal: AbortSignal.timeout(3000)}}); \
                return 'ok:' + r.type; \
            }} catch (e) {{ return e.name; }} }})()"
        )
    };

    let loopback = host
        .evaluate(&probe(format!("http://127.0.0.1:{port}/")))
        .await
        .expect("探测回环");
    assert!(
        loopback.starts_with("ok:"),
        "https 页面访问本机服务该通，实际：{loopback}（TimeoutError = 权限提示没人应答）"
    );
    assert!(
        hits.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "本机服务该真的收到请求"
    );

    // 局域网：明确拒绝。放行等于把用户内网暴露给模型访问的每个页面；悬着
    // 又回到修复前的形态。目标用一个几乎不会有人占的地址，连接本身不重要
    // —— 权限检查发生在连接之前，被拒时服务端有没有人都一样。
    let lan = host
        .evaluate(&probe("http://192.168.255.254:9/".into()))
        .await
        .expect("探测局域网");
    assert_eq!(lan, "TypeError", "局域网该被当场拒绝，不是放行也不是悬着");

    // 通知这类别的权限提示也要当场有答复。修复前这里悬着 —— 3 秒后返回
    // 'hang'；修复后是一个明确的 denied，页面能据此走降级分支。
    let notify = host
        .evaluate(
            "Promise.race([\
                Notification.requestPermission(), \
                new Promise(r => setTimeout(() => r('hang'), 3000))\
            ])",
        )
        .await
        .expect("问通知权限");
    assert_eq!(notify, "denied", "别的权限提示该当场拒绝，不能悬着");
}

/// 页面自己关掉一页之后，面板不能卡住。
///
/// `[约束]` 这一层必须处理 [`Event::TabClosed`]，不能只认自己发出去的
/// `CloseTab`。页面自己 `window.close()`、渲染进程崩掉、脚本开的那页被关掉，
/// 都会让一个号在子进程那边消失而这一层不知情 —— 而那个号很可能正是
/// "当前页"。之后每条命令都以"标签页不存在"被丢掉，每次 CDP 调用要等满
/// 30 秒超时：面板彻底卡住，且没有任何一条报错说得出"那一页已经没了"。
#[tokio::test]
async fn 页面自己关掉一页之后还能继续用() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("selfclose"));

    host.navigate("data:text/html;charset=utf-8,<h1>AAA</h1>")
        .await
        .expect("导航到 A");
    let first = host.state().await.expect("取状态").active;

    // 第二页停在空白页上 —— 历史里只有一条，Chromium 才允许脚本关它
    // （"Scripts may close only the windows that were opened by them"）。
    let s = host.open_tab().await.expect("开第二页");
    let second = s.active;
    assert_ne!(second, first);

    // `[约束]` 要等空白页真的提交了再让它关。`open_tab` 等的是 CEF 建好
    // browser，那一刻页面还可能停在初始空文档上 —— 那时候发出的关闭请求会
    // 被 Chromium 拒掉，而拒绝是静默的（连 console 都不留）。现象是"这一页
    // 就是不关"，只在机器忙的时候偶发。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let href = host.evaluate("location.href").await.expect("读地址");
        if href == riot_protocol::browser::BLANK_PAGE {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "第二页 10 秒内没停在空白页上，实际：{href}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 用 `setInterval` 反复试，而不是调一次就算：上面那条竞态还有别的形态
    // （提交正好落在两次 CDP 往返之间），让页面自己重试比在这一层重试干净。
    // 一次都不该成功的话，下面的等待照样会失败 —— 重试只兜时机，不兜逻辑。
    host.evaluate("setInterval(() => window.close(), 100); 'ok'")
        .await
        .expect("让页面关掉自己");

    let s = wait_tabs(&host, 1).await;
    assert_eq!(s.tabs.len(), 1, "关掉的那页要从清单里消失：{:?}", s.tabs);
    assert_eq!(s.tabs[0].id, first, "剩下的该是第一页");
    assert_eq!(s.active, first, "当前页要顺位落到还活着的那页上");

    // 真正的验收：还能用。挂着一个已经不存在的当前页时，这一条会等满
    // CDP 超时然后失败。
    host.navigate("data:text/html;charset=utf-8,<h1>CCC</h1>")
        .await
        .expect("关完之后还能导航");
    let s = host.state().await.expect("取状态");
    assert_eq!(s.tabs.len(), 1, "不该凭空多出一页：{:?}", s.tabs);
    assert!(s.active_tab().url.contains("CCC"));
}

/// 等标签页数量变成 `want`。
///
/// 开页和关页都是"子进程报事件 → 这一层处理"，命令返回时还没落地。
async fn wait_tabs(
    host: &riot_host_lib::browser::access::HostBrowser,
    want: usize,
) -> riot_host_lib::browser::access::PanelState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let s = host.state().await.expect("取状态");
        if s.tabs.len() == want {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "15 秒内标签页没变成 {want} 个，实际：{:?}",
            s.tabs
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// 只该有一页的时候不能冒出两页。
///
/// `[约束]` "没有页就开一页"必须是原子的。并发的两个调用都看到"一页都没有"
/// 的话，会各开一个 —— 现象是打开面板出现两个空标签页。
///
/// 这不是理论上的竞态:React 的 StrictMode 在 dev 下把 effect 跑两遍，
/// `browser_open` 连着发两次，每次都问一遍活动页。这里就照那个形状并发。
#[tokio::test]
async fn 并发问活动页只会开出一页() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("once"));

    // current_url 不开页，用它当"轻量的活动页查询"没意义 —— 这里要的是
    // 真的会开页的那条路。navigate 是最短的一条。
    let page = "data:text/html;charset=utf-8,<h1>AAA</h1>";
    let (a, b) = tokio::join!(host.navigate(page), host.navigate(page));
    a.expect("第一次导航");
    b.expect("第二次导航");

    let s = host.state().await.expect("取状态");
    assert_eq!(s.tabs.len(), 1, "并发导航只该开出一页，实际：{:?}", s.tabs);
}

/// 两个会话共用一个进程，但各看各的标签页。
///
/// 这条是"全应用一份 profile"整件事的落地验证，跨了三件本可以各自出错、
/// 而且都不会有编译错误的事：
///
/// 1. 两个会话真的共用一个 CEF 进程。共用不了的话第二个会因为抢不到
///    profile 单例锁**静默退出**，这边只看到"事件流断了"。
/// 2. 标签页号全局唯一。各发各的话两边的第一页在子进程那边是同一个
///    browser —— 那时下面两个断言会看到对方的页。
/// 3. 视图仍然隔离。共享到清单那一层的话，一个会话开页另一个会话的标签栏
///    会跟着长出来。
///
/// 登录态共享（cookie 落在同一份 profile 里）是同一件事的另一面，这里不测：
/// data: 页面是不透明来源，设不了 cookie，而为它起一个 http 服务器只是把
/// 这条用例变成一个网络用例。
#[tokio::test]
async fn 两个会话共用一个进程但标签页各自隔离() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    // 一个 hub 两个会话 —— 正是产品里的形状。
    let hub = riot_host_lib::browser::hub::BrowserHub::new(app, profile("shared"));
    let 甲 = riot_host_lib::browser::access::HostBrowser::new(std::sync::Arc::clone(&hub));
    let 乙 = riot_host_lib::browser::access::HostBrowser::new(hub);

    甲.navigate("data:text/html;charset=utf-8,<h1>JIA</h1>")
        .await
        .expect("甲导航");
    // 第二个会话起得来就说明进程是共用的:各起一个的话，这一步会卡在
    // "起不来"或者拿到一个刚退出的进程。
    乙.navigate("data:text/html;charset=utf-8,<h1>YI</h1>")
        .await
        .expect("乙导航 —— 失败多半是两个会话各起了一个进程，第二个抢不到 profile 锁");

    let 甲的 = 甲.state().await.expect("甲的状态");
    let 乙的 = 乙.state().await.expect("乙的状态");

    assert_eq!(甲的.tabs.len(), 1, "甲多出了别人的页：{:?}", 甲的.tabs);
    assert_eq!(乙的.tabs.len(), 1, "乙多出了别人的页：{:?}", 乙的.tabs);
    assert_ne!(
        甲的.active, 乙的.active,
        "两个会话拿到同一个标签页号，它们其实在操作同一个页面"
    );

    // 各自看到的是自己那一页的内容，不是对方的。
    assert!(甲.current_url().await.contains("JIA"));
    assert!(乙.current_url().await.contains("YI"));

    // 一个会话关掉自己的页，不该动到另一个。
    甲.close_tab(甲的.active).await.expect("甲关页");
    assert_eq!(甲.state().await.expect("甲的状态").tabs.len(), 0);
    assert_eq!(
        乙.state().await.expect("乙的状态").tabs.len(),
        1,
        "甲关自己的页把乙的页也关了"
    );
}

/// 删会话之后，它的标签页要真的从共享进程里消失。
///
/// 这条是共享进程特有的泄漏：会话独占进程的时代，句柄一 drop 整棵进程树就被
/// `kill_on_drop` 收掉，页自然跟着死；共享之后句柄 drop 了进程照跑，不主动
/// 发 `CloseTab` 那些 CEF browser 就永远留在里面 —— 几十 MB 一个、脚本照跑、
/// 面板开着的话 screencast 照推（hub 对帧的 ack 是无条件的）。
///
/// 观测点是从**另一个会话**的标签页发 `Target.getTargets`：它列的是整个进程里
/// 所有页面，删掉的那一页的地址不该再出现在里面。只看被删会话自己的清单是
/// 不够的 —— 清单清空和 CEF 那边关掉是两件事，这条盯的正是后者。
#[tokio::test]
async fn 删会话之后它的标签页不留在共享进程里() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let hub = riot_host_lib::browser::hub::BrowserHub::new(app, profile("close-all"));
    let 要删的 = riot_host_lib::browser::access::HostBrowser::new(std::sync::Arc::clone(&hub));
    let 留下的 = riot_host_lib::browser::access::HostBrowser::new(std::sync::Arc::clone(&hub));

    // 地址里带一个别处不会出现的标记，好在目标列表里认出它。
    let doomed_page = "data:text/html;charset=utf-8,<h1>DOOMED-7f3a</h1>";
    要删的.navigate(doomed_page).await.expect("要删的会话导航");
    留下的
        .navigate("data:text/html;charset=utf-8,<h1>KEEP</h1>")
        .await
        .expect("留下的会话导航");

    // 从留下的那一页看整个进程：删之前那一页得在，否则下面"不在了"的断言
    // 什么都没证明。
    let browser = hub.live().await.expect("进程活着");
    let keep_tab = 留下的.state().await.expect("状态").active;
    let targets = |b: &std::sync::Arc<Browser>| {
        let b = std::sync::Arc::clone(b);
        async move {
            let r = Tab {
                browser: &b,
                id: keep_tab,
            }
            .cdp("Target.getTargets", serde_json::json!({}))
            .await
            .expect("Target.getTargets");
            serde_json::to_string(&r["targetInfos"]).expect("序列化")
        }
    };
    assert!(
        targets(&browser).await.contains("DOOMED-7f3a"),
        "删之前那一页该在进程里"
    );

    // 模拟 delete_session 对浏览器做的事：摘句柄、关它的页。
    要删的.close_all().await;

    // CEF 的销毁要走一圈（渲染进程收尾、on_before_close），给它几秒。
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if !targets(&browser).await.contains("DOOMED-7f3a") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "删会话 10 秒后它的页还在共享进程里 —— 这就是孤儿标签页"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // 删掉的会话不能再开页：拿着旧句柄的迟到调用（前端最后一次轮询、还在飞
    // 的工具调用）会走到这里，开出来的页同样没人管。
    assert!(
        要删的.navigate(doomed_page).await.is_err(),
        "删掉的会话不该还能开页"
    );
    assert_eq!(要删的.state().await.expect("状态").tabs.len(), 0);

    // 留下的会话毫发无损。
    let kept = 留下的.state().await.expect("状态");
    assert_eq!(kept.tabs.len(), 1, "别的会话的页被连累了：{:?}", kept.tabs);
    assert!(留下的.current_url().await.contains("KEEP"));
}

/// 画面跟着活动标签页走。
///
/// `[约束]` 切标签是"停旧页的 screencast、开新页的"两条命令，中间旧页还会
/// 再来几帧。这条盯的是切完之后**新页的帧真的在来** —— 漏了开那一步，或者
/// 过滤器还盯着旧页号，现象都是"切过去之后画面定在原地"，而标签栏、地址栏
/// 全都正常，看起来像页面卡住了。
#[tokio::test]
async fn 画面跟着活动标签页走() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("tab-cast"));

    // 两页都要一直在动:静止页面 Chromium 不会重复发帧，那样"没收到帧"
    // 就分不清是切换坏了还是页面本来就没变化。
    let moving = |tag: &str| {
        format!(
            "data:text/html;charset=utf-8,\
             <body style='background:%23111'><h1 id=t style='color:%230f0'>{tag}</h1>\
             <script>let n=0;setInterval(()=>{{t.textContent='{tag} '+(++n)}},100)</script></body>"
        )
    };

    host.navigate(&moving("AAA")).await.expect("导航到 A");
    let first = host.state().await.expect("取状态").active;

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");
    wait_frames(&mut rx, 2, "第一页").await;

    // 开第二页 —— 它会成为活动页，画面该跟过去。
    let s = host.open_tab().await.expect("开第二页");
    let second = s.active;
    host.navigate(&moving("BBB")).await.expect("导航到 B");
    wait_frames(&mut rx, 2, "第二页").await;

    // 切回去也一样。
    host.select_tab(first).await.expect("切回第一页");
    wait_frames(&mut rx, 2, "切回第一页").await;

    host.select_tab(second).await.expect("再切到第二页");
    wait_frames(&mut rx, 2, "再切到第二页").await;

    host.stop_screencast().await;
}

/// 等收到 `n` 帧，超时就失败。
async fn wait_frames(
    rx: &mut mpsc::UnboundedReceiver<riot_host_lib::browser::access::Frame>,
    n: usize,
    what: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    for got in 0..n {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "等 {what} 的帧超时，只收到 {got} 帧");
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(f)) => assert!(
                f.data.starts_with(&[0xFF, 0xD8, 0xFF]),
                "{what} 的帧该是 JPEG"
            ),
            Ok(None) => panic!("{what}：帧通道断了，只收到 {got} 帧"),
            Err(_) => panic!("等 {what} 的帧超时，只收到 {got} 帧"),
        }
    }
}

/// 空白页不能出现在地址栏里。
///
/// `[约束]` 这条盯的是那个常量和 Chromium 报回来的地址**逐字节相等**。
/// 判等靠的是字符串，而 Chromium 会把 data URL 里的 `<` `>` 之类转义掉 ——
/// 常量里带上那些字符的话，这里比不上，用户打开面板第一眼就会在地址栏里
/// 看到一串 `data:text/html,%3Chtml%3E...`。单元测试比的是我们自己写的
/// 两个字符串，测不到这件事。
///
/// 不拿**启动时**那个空白页当测试对象：起始导航还没提交时收到下一条
/// navigate，Chromium 会直接取消它，历史里根本不会有那一条 —— 是否发生
/// 取决于机器负载（全量跑测试时几乎必现）。这里自己把空白页导航进历史，
/// 每一步都等到可观测的提交信号，没有赌的成分。
#[tokio::test]
async fn 空白页在地址栏里是空的() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("blank"));

    let page = |tag: &str| format!("data:text/html;charset=utf-8,<h1>{tag}</h1>");

    // 锚点页。等它出现在地址栏 = 它已提交，此后地址栏变空只能是下一步
    // 空白页的提交，不会跟"历史还没建立时的空状态"混淆。
    host.navigate(&page("AAA")).await.expect("导航到 A");
    wait_url(&host, "AAA").await;

    // 把空白页本身导航进历史，然后等它提交。current_url 是给模型工具用的
    // **原始**地址（不抹空白页），所以这里等到的值和常量逐字节相等这件事，
    // 本身就是这条用例要盯的那次比较。
    host.navigate(riot_protocol::browser::BLANK_PAGE)
        .await
        .expect("导航到空白页");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let url = host.current_url().await;
        if url == riot_protocol::browser::BLANK_PAGE {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "10 秒内空白页都没提交，地址栏还是：{url}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // 再压一页，让空白页成为"上一条"。
    host.navigate(&page("BBB")).await.expect("导航到 B");
    wait_url(&host, "BBB").await;

    // 退回空白页。go 返回的 url 来自 Chromium 的历史条目 —— 这里断言的
    // 就是那次逐字节比较的结果。
    let back = host.go(-1).await.expect("退回空白页");
    assert_eq!(back.url, "", "空白页该显示成空");
    assert!(back.can_back, "身后还有锚点页");
    assert!(back.can_forward, "前面还有刚压的那一页");
}

/// 工具栏的前进后退要真的在历史里走。
///
/// `[约束]` CDP 没有 goBack/goForward，只有「跳到某个历史条目」，而条目的
/// `id` 是 Chromium 发的号。这条盯的就是那个换算:拿下标当 id 用的时候，
/// 页面会跳到一个用户没去过的地方，或者干脆不动 —— 两种都不会报错。
///
/// 前进后退还是那种"命令发出去了、页面没动"也完全静默的操作，所以判据必须
/// 是页面**真实的** location，不能是我们自己算出来的那个状态。
#[tokio::test]
async fn 工具栏能在历史里前进后退() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("history"));

    let page = |tag: &str| format!("data:text/html;charset=utf-8,<body><h1>{tag}</h1></body>");
    host.navigate(&page("AAA")).await.expect("导航到 A");
    host.navigate(&page("BBB")).await.expect("导航到 B");

    let here = host.state().await.expect("取状态").active_tab();
    assert!(here.url.contains("BBB"), "当前应当在 B：{}", here.url);
    assert!(here.can_back, "身后有 A，后退键该是亮的");
    assert!(!here.can_forward, "最新的一条前面没有东西");

    let back = host.go(-1).await.expect("后退");
    assert!(
        back.url.contains("AAA"),
        "回来的状态应当指向 A：{}",
        back.url
    );
    assert!(back.can_forward, "退回来之后前进键该亮");
    wait_url(&host, "AAA").await;

    let forward = host.go(1).await.expect("前进");
    assert!(forward.url.contains("BBB"), "应当回到 B：{}", forward.url);
    wait_url(&host, "BBB").await;

    // 到头了再按不该出事。按钮那时候是灰的，这里兜的是状态还没同步过来的
    // 那一瞬间 —— 越界没拦住的话会跳到一个别的条目上去。
    let past_end = host.go(1).await.expect("前进到头");
    assert!(
        past_end.url.contains("BBB"),
        "越界应当原地不动：{}",
        past_end.url
    );

    // 刷新只验它不报错。CDP 的方法名写错会在这里翻出来（见
    // `cdp_的错误会翻出来而不是当成成功`），而"页面确实重新加载了一遍"
    // 在 data: 页面上没有便宜的判据 —— 每次加载都是一份全新的文档，
    // 连 console 缓冲区都是新的，看不出前后。
    host.reload().await.expect("刷新");
}

/// 等页面真的落到带 `tag` 的地址上。
///
/// `navigateToHistoryEntry` 发出去就返回，页面换文档还要一会儿。
async fn wait_url(host: &riot_host_lib::browser::access::HostBrowser, tag: &str) {
    use riot_protocol::browser::BrowserAccess as _;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let url = host.current_url().await;
        if url.contains(tag) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "10 秒内页面没有走到 {tag}，还停在：{url}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// 不是当前页的标签页要降到后台的出帧节奏，切回来再恢复。
///
/// `[约束]` 这条盯的是"别的标签页拖累正在看的这一页"。进程是所有会话
/// 共用的，一张在后台转着动画的页面不降速的话，会一直按满帧率合成、
/// 回读 —— 实测三张这样的后台页把前台滚动延迟的 95 分位从 36ms 拉到 63ms。
///
/// 两头都验：后台时真的慢下来了（光发了命令、子进程没照做的话这里会红），
/// 切回前台真的恢复了（恢复不了的现象是"切过去的页面动画一卡一卡"）。
#[tokio::test]
async fn 后台标签页降速切回前台恢复() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("pace"));

    // 每个动画帧记一个时间戳。动画帧的节奏就是合成器的出帧节奏。
    let page = "data:text/html;charset=utf-8,<body><h1 id=t>0</h1><script>\
        window.__f=[];(function f(){__f.push(Date.now());t.textContent=__f.length;\
        requestAnimationFrame(f)})()</script></body>";
    host.navigate(page).await.expect("导航");
    host.resize(600, 400, 1.0).await.expect("视口");
    let first = host.state().await.expect("取状态").active;

    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟")
            .as_millis()
    };

    // 再开一页并切过去：第一页退到后台。留一点时间让降速落地再开始数。
    host.open_tab().await.expect("开第二页");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let bg_from = now_ms();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let bg_to = now_ms();

    // 切回来，同样留一点时间再数一秒。
    host.select_tab(first).await.expect("切回第一页");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let fg_from = now_ms();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let fg_to = now_ms();

    let counts = host
        .evaluate(&format!(
            "[__f.filter(t=>t>={bg_from}&&t<{bg_to}).length,\
              __f.filter(t=>t>={fg_from}&&t<{fg_to}).length].join(',')"
        ))
        .await
        .expect("数帧");
    let (bg, fg) = counts.split_once(',').expect("两个数");
    let (bg, fg): (u32, u32) = (bg.parse().expect("后台帧数"), fg.parse().expect("前台帧数"));

    // 后台是每秒 4 帧，两秒 8 帧上下；给到 20 是留给调度抖动的余量，
    // 没降速的话这里是 120。
    assert!(bg <= 20, "退到后台的两秒里还出了 {bg} 帧，没有降速");
    assert!(bg >= 2, "后台两秒只出了 {bg} 帧 —— 页面该是慢下来，不是停掉");
    assert!(fg >= 40, "切回前台的一秒里只出了 {fg} 帧，节奏没有恢复");
}

/// 模型截图时，面板的画面不能跟着闪。
///
/// `[约束]` 截图和推流共用同一个渲染表面。截图要是临时改了表面的尺寸或
/// 密度，推流会把那几帧照样推给面板：用户看到页面突然变小、变糊或者跳
/// 一下，又弹回来。帧的尺寸可能全程不变（推流按面板尺寸出图），变的是
/// 画在里面的内容 —— 所以按像素比，不只比尺寸。
#[tokio::test]
async fn 截图时面板画面不闪() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("shotflash"));
    // 有字、有色块、比视口长：短页面走不到整页截图拉长表面的那条路。
    let page = "data:text/html;charset=utf-8,\
        <body style='margin:0;font:16px system-ui'>\
        <h1 style='margin:20px'>截图不该让面板闪</h1>\
        <div style='height:300px;margin:20px;background:%231e88e5'></div>\
        <div style='height:3000px;background:linear-gradient(%23e53935,%23fdd835)'></div>\
        </body>";
    host.navigate(page).await.expect("导航");
    host.resize(700, 900, 2.0).await.expect("视口");

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let base = loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "20 秒内没等到 1400 宽的帧");
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等初始帧失败");
        };
        if jpeg_size(&f.data).0 == 1400 {
            break f.data;
        }
    };
    // 等画面稳定（字体、渐变都画完），用最后一帧做基准。
    let mut base = base;
    let settle = tokio::time::Instant::now() + Duration::from_millis(1500);
    while let Ok(Some(f)) = tokio::time::timeout_at(settle, rx.recv()).await {
        base = f.data;
    }
    let base = image::load_from_memory(&base).expect("解帧").to_rgb8();
    // 和基准帧的平均像素差（0–255）。同一画面重新编码只差个位数。
    let diff = |data: &[u8]| -> f64 {
        let img = image::load_from_memory(data).expect("解帧").to_rgb8();
        if img.dimensions() != base.dimensions() {
            return -1.0;
        }
        let sum: u64 = img
            .as_raw()
            .iter()
            .zip(base.as_raw())
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        sum as f64 / img.as_raw().len() as f64
    };

    for full_page in [false, true] {
        host.screenshot(false, full_page, false).await.expect("截图");
        let until = tokio::time::Instant::now() + Duration::from_millis(1500);
        let mut seen = Vec::new();
        while let Ok(Some(f)) = tokio::time::timeout_at(until, rx.recv()).await {
            seen.push((f.width, f.height, jpeg_size(&f.data), diff(&f.data).round()));
        }
        assert!(
            seen.iter()
                .all(|&(w, h, px, d)| (w, h, px.0) == (700, 900, 1400) && (0.0..8.0).contains(&d)),
            "full_page={full_page} 截图让面板的帧变了：{seen:?}"
        );
    }
}

/// 持续滚动时推流降清晰度，停下之后补一张清晰的。
///
/// `[约束]` 两头都要钉住。降不下来，滚动时每帧还是面板的全部物理像素，
/// 抓帧、编码、解码一样不少 —— 这次改动就没生效。补不回来更糟：页面停下
/// 之后不再出新帧，画面会一直糊在最后那张低清晰度的帧上，直到用户再碰
/// 一下页面 —— 所以页面特意用静止的，那张清晰帧只能来自"停下时主动补"。
#[tokio::test]
async fn 持续滚动时推流降清晰度停下后补回() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("motion"));

    let page = "data:text/html;charset=utf-8,\
        <body style='margin:0;font:14px system-ui'><div id=box></div>\
        <script>box.innerHTML=[...Array(400)].map((_,i)=>\
          '<p style=\"margin:6px;padding:8px;background:hsl('+(i*7)+',60%25,85%25)\">\
           row '+i+' some english text</p>').join('');</script></body>";
    host.navigate(page).await.expect("导航");

    // Retina 上 700×900 的面板：静止时一帧 1400 像素宽。
    host.resize(700, 900, 2.0).await.expect("视口");
    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "20 秒内没等到 1400 宽的帧");
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等初始帧失败");
        };
        if jpeg_size(&f.data).0 == 1400 {
            break;
        }
    }

    // 像面板那样每帧发一次滚轮，连发半秒。
    for _ in 0..30 {
        let input = serde_json::from_value(serde_json::json!({
            "kind": "scroll", "x": 300.0, "y": 400.0, "deltaX": 0.0, "deltaY": 20.0,
        }))
        .expect("滚轮输入");
        host.send_input(input).await.expect("滚");
        tokio::time::sleep(Duration::from_millis(16)).await;
    }

    // 滚动期间要出现过低清晰度的帧；停下之后要有一张回到 1400 宽的。
    // CSS 尺寸全程不变 —— 面板的点击换算靠它，清晰度怎么切都不该动它。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut low = None;
    let mut widths: Vec<u16> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !left.is_zero(),
            "停下 10 秒后还没补回清晰的帧（滚动中降到过 {low:?}），收到的帧宽：{widths:?}"
        );
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等帧失败，收到的帧宽：{widths:?}");
        };
        assert_eq!((f.width, f.height), (700, 900), "CSS 尺寸不该跟着清晰度变");
        let w = jpeg_size(&f.data).0;
        if widths.last() != Some(&w) {
            widths.push(w);
        }
        if w < 1000 {
            low = Some(w);
        } else if w == 1400 && low.is_some() {
            break;
        }
    }
    assert!(
        low.is_some_and(|w| (700..=800).contains(&w)),
        "滚动中的帧宽该在 738 上下，实际 {low:?}"
    );

    host.stop_screencast().await;
}

/// 基准：页面持续滚动时，画面以多快、多新的状态到达宿主。
///
/// 不是断言用例 —— 它打印数字，给"改动到底有没有让滚动更顺"一个能对比的
/// 依据。挂 `#[ignore]`：数字随机器负载浮动，放进常规测试只会制造噪音。
/// 单独跑：`cargo test -p riot-host --test browser_e2e -- --ignored 基准 --nocapture`。
///
/// 量的是 **页面脚本 → 宿主收到帧** 这一段（渲染、抓帧、编码、跨进程
/// 传输）。宿主到面板那一跳（IPC、解码、绘制）在 webview 里，这里量不到。
///
/// 做法：页面每个动画帧滚一步，同时在左上角画一条 16 位的黑白条码（帧号），
/// 并记下那一刻的时间。宿主把收到的每一帧解出条码，就知道这一帧画的是
/// 页面的第几步 —— 和页面记下的时间一减，就是这一帧的延迟。
#[tokio::test]
#[ignore = "基准，打印数字不做断言；单独跑"]
async fn 基准_滚动时的出帧率和延迟() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };

    use riot_protocol::browser::BrowserAccess as _;
    let host = host_browser(app, profile("bench-scroll"));

    // 文字 + 色块的长页面，接近真实站点的编码负担（纯色页 JPEG 压得太狠）。
    let html = r#"<body style="margin:0;font:14px system-ui">
<div id=m style="position:fixed;left:0;top:0;width:320px;height:20px;display:flex;z-index:9"></div>
<canvas id=ruler width=320 height=14000 style="position:absolute;left:340px;top:0;z-index:8"></canvas>
<div id=box></div>
<script>
{const g=ruler.getContext('2d');for(let r=0;r<1000;r++)for(let i=0;i<16;i++){g.fillStyle=(r>>i&1)?'#fff':'#000';g.fillRect(i*20,r*14,20,14)}}
box.innerHTML=[...Array(800)].map((_,i)=>'<p style="margin:6px;padding:8px;background:hsl('+(i*7%360)+',60%,85%)">第 '+i+' 行 some english text 混排 lorem ipsum dolor sit amet '+i+'</p>').join('');
for(let i=0;i<16;i++){const d=document.createElement('div');d.style.cssText='width:20px;height:20px;background:#000';m.appendChild(d)}
window.__t=[];let dir=1;
window.tick=()=>{const n=__t.length;__t.push(Date.now());
for(let i=0;i<16;i++)m.children[i].style.background=(n>>i&1)?'#fff':'#000';
if(window.__auto!==false)scrollBy(0,dir*14);
if(scrollY<=0)dir=1;
if(scrollY+innerHeight>=document.documentElement.scrollHeight-2)dir=-1;
requestAnimationFrame(tick)};
</script></body>"#;
    let page = format!(
        "data:text/html;charset=utf-8;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(html)
    );
    host.navigate(&page).await.expect("导航");

    // 后台标签页的数量从环境变量取（`RIOT_BENCH_BG=3`）：每个都是一张全屏
    // 一直在动的页面，量的是"别的页在后台空转"对前台这一页的拖累。
    let first = host.state().await.expect("取状态").active;
    let bg: usize = std::env::var("RIOT_BENCH_BG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let busy = format!(
        "data:text/html;charset=utf-8;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(
            r#"<body style="margin:0"><canvas id=c style="width:100vw;height:100vh"></canvas><script>
const x=c.getContext('2d');let n=0;
(function f(){c.width=innerWidth;c.height=innerHeight;
for(let i=0;i<40;i++){x.fillStyle='hsl('+((n*3+i*9)%360)+',70%,60%)';x.fillRect(0,i*innerHeight/40,innerWidth,innerHeight/40+1)}
n++;requestAnimationFrame(f)})();</script></body>"#
        )
    );
    for _ in 0..bg {
        host.open_tab().await.expect("开后台页");
        host.navigate(&busy).await.expect("后台页导航");
    }
    if bg > 0 {
        host.select_tab(first).await.expect("切回前台页");
    }

    // 视口从环境变量取，方便对比不同面板形状。默认是 Retina 上一块
    // 700×900 的自适应面板。格式：`宽x高@密度`，画面区同视口；Web 模式
    // 再跟一段画面区：`1280x800@2/618x916`。
    let spec = std::env::var("RIOT_BENCH_VIEW").unwrap_or_else(|_| "700x900@2".into());
    let (spec_view, spec_panel) = match spec.split_once('/') {
        Some((v, p)) => (v, Some(p)),
        None => (spec.as_str(), None),
    };
    let (dims, scale) = spec_view.split_once('@').expect("宽x高@密度");
    let (w, h) = dims.split_once('x').expect("宽x高");
    let (w, h, scale): (i32, i32, f32) = (
        w.parse().expect("宽"),
        h.parse().expect("高"),
        scale.parse().expect("密度"),
    );
    let (vw, vh): (i32, i32) = match spec_panel {
        Some(p) => {
            let (a, b) = p.split_once('x').expect("画面区 宽x高");
            (a.parse().expect("画面区宽"), b.parse().expect("画面区高"))
        }
        None => (w, h),
    };
    host.resize_view(w, h, scale, vw, vh).await.expect("改视口");

    let (tx, mut rx) = mpsc::unbounded_channel();
    host.start_screencast(tx).await.expect("开 screencast");
    // 等画面稳定在目标尺寸上再开始滚。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "20 秒内没等到 {w}x{h} 的帧");
        let Ok(Some(f)) = tokio::time::timeout(left, rx.recv()).await else {
            panic!("等初始帧失败");
        };
        if (f.width, f.height) == (w as u32, h as u32) {
            break;
        }
    }

    // `RIOT_BENCH_WHEEL=1`：不让页面自己滚，改成像面板那样每帧发一次滚轮
    // 输入。走的是用户滚动的真实路径，"持续滚动时降清晰度"也只在这条路上
    // 生效 —— 页面自己滚的那种量的是静止清晰度下的管线。
    let wheel = std::env::var_os("RIOT_BENCH_WHEEL").is_some();
    // 每次滚轮输入发出去的时刻。下标 = 这是第几次（从 0 起）。
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<f64>::new()));
    let driver = if wheel {
        host.evaluate("__auto=false,requestAnimationFrame(tick),1")
            .await
            .expect("开始计帧");
        let host = std::sync::Arc::clone(&host);
        let sent = std::sync::Arc::clone(&sent);
        Some(tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_micros(16_667));
            loop {
                every.tick().await;
                sent.lock().expect("锁").push(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("时钟")
                        .as_secs_f64()
                        * 1000.0,
                );
                let input = serde_json::from_value(serde_json::json!({
                    "kind": "scroll", "x": 300.0, "y": 400.0, "deltaX": 0.0, "deltaY": 14.0,
                }))
                .expect("滚轮输入");
                let _ = host.send_input(input).await;
            }
        }))
    } else {
        host.evaluate("requestAnimationFrame(tick),1")
            .await
            .expect("开始滚");
        None
    };

    // 收帧。到达时刻当场记，解码留到收完之后 —— 解 JPEG 要几毫秒，
    // 夹在收帧循环里会把后面的到达时刻一起拖晚。
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟")
            .as_secs_f64()
            * 1000.0
    };
    const RUN: Duration = Duration::from_secs(6);
    let start = tokio::time::Instant::now();
    let mut frames: Vec<(f64, Vec<u8>)> = Vec::new();
    while let Ok(Some(f)) = tokio::time::timeout(
        RUN.saturating_sub(start.elapsed()),
        rx.recv(),
    )
    .await
    {
        frames.push((now_ms(), f.data));
    }
    let secs = start.elapsed().as_secs_f64();
    if let Some(d) = driver {
        d.abort();
    }

    // 页面那头每一步的时刻：第一个是绝对时间，后面是逐步的间隔。
    let raw = host
        .evaluate("__t[0]+';'+__t.map((t,i)=>i?t-__t[i-1]:0).join(',')")
        .await
        .expect("取页面时间线");
    host.stop_screencast().await;
    let (t0, deltas) = raw.split_once(';').expect("时间线格式");
    let mut ticks: Vec<f64> = Vec::new();
    let mut t: f64 = t0.parse().expect("起点");
    for d in deltas.split(',') {
        t += d.parse::<f64>().unwrap_or(0.0);
        ticks.push(t);
    }

    // 解条码：每格 20 CSS 像素宽，取格子中心那一点的亮度。
    //
    // 两条条码。左上角固定的那条是页面动画帧的序号（上面说的）；它右边
    // 跟着内容一起滚的那条"标尺"每 14 像素一行、编着行号 —— 滚轮每次
    // 滚 14 像素，所以帧顶上露出第几行，就是第几次滚轮输入已经上了屏。
    // 后者量的是 **输入 → 画面** 的全程，前者只量画面这一半。
    let sent = sent.lock().expect("锁").clone();
    let mut reach: Vec<f64> = Vec::new();
    let mut next_input = 0usize;
    let mut lat: Vec<f64> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut bytes = 0usize;
    let mut widths: Vec<f64> = Vec::new();
    for (at, data) in &frames {
        bytes += data.len();
        let Ok(img) = image::load_from_memory(data) else {
            continue;
        };
        let img = img.to_luma8();
        widths.push(f64::from(img.width()));
        let k = f64::from(img.width()) / f64::from(w);
        let mut n = 0usize;
        for i in 0..16 {
            let x = ((10.0 + 20.0 * i as f64) * k) as u32;
            let y = (10.0 * k) as u32;
            if img.get_pixel(x.min(img.width() - 1), y.min(img.height() - 1)).0[0] > 127 {
                n |= 1 << i;
            }
        }
        if let Some(t) = ticks.get(n) {
            lat.push(at - t);
            seen.insert(n);
        }
        if wheel {
            let mut row = 0usize;
            for i in 0..16 {
                let x = ((350.0 + 20.0 * i as f64) * k) as u32;
                let y = (7.0 * k) as u32;
                if img.get_pixel(x.min(img.width() - 1), y.min(img.height() - 1)).0[0] > 127 {
                    row |= 1 << i;
                }
            }
            // 这一帧露出第 row 行 = 前 row 次输入都已经上屏。还没记过延迟的
            // 那几次，第一次看见它们生效就是这一帧。
            while next_input < row.min(sent.len()) {
                reach.push(at - sent[next_input]);
                next_input += 1;
            }
        }
    }

    let pct = |v: &mut Vec<f64>, p: f64| -> f64 {
        if v.is_empty() {
            return f64::NAN;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        v[((v.len() - 1) as f64 * p).round() as usize]
    };
    let mut gaps: Vec<f64> = frames.windows(2).map(|p| p[1].0 - p[0].0).collect();
    // 最长的几次停顿出现在什么时候（相对第一帧）。卡在开头还是散在中间，
    // 指向的原因完全不同。
    let mut stalls: Vec<(f64, f64)> = frames
        .windows(2)
        .map(|p| (p[1].0 - p[0].0, p[0].0 - frames[0].0))
        .collect();
    stalls.sort_by(|a, b| b.0.total_cmp(&a.0));
    let stalls: Vec<String> = stalls
        .iter()
        .take(3)
        .map(|(gap, at)| format!("{gap:.0}ms@{at:.0}"))
        .collect();
    let n = frames.len().max(1);
    println!(
        "── 滚动基准 {spec}，后台页 {bg}，{} ──",
        if wheel { "滚轮输入" } else { "页面自己滚" }
    );
    println!("页面动画帧      {:6.1} /s", ticks.len() as f64 / secs);
    println!("宿主收到的帧    {:6.1} /s", frames.len() as f64 / secs);
    println!("其中不重复的帧  {:6.1} /s", seen.len() as f64 / secs);
    println!(
        "平均每帧        {:6.0} KB，帧宽中位 {:.0} 像素",
        bytes as f64 / n as f64 / 1024.0,
        pct(&mut widths, 0.5)
    );
    println!(
        "帧间隔 ms       中位 {:.1}  95% {:.1}  最大 {:.1}",
        pct(&mut gaps, 0.5),
        pct(&mut gaps, 0.95),
        pct(&mut gaps, 1.0)
    );
    println!("最长的停顿      {}", stalls.join("  "));
    println!(
        "延迟 ms         中位 {:.1}  95% {:.1}  最大 {:.1}",
        pct(&mut lat, 0.5),
        pct(&mut lat, 0.95),
        pct(&mut lat, 1.0)
    );
    if wheel {
        println!(
            "输入→画面 ms    中位 {:.1}  95% {:.1}  最大 {:.1}（{} 次输入里 {} 次上了屏）",
            pct(&mut reach, 0.5),
            pct(&mut reach, 0.95),
            pct(&mut reach, 1.0),
            sent.len(),
            reach.len()
        );
    }
}

/// 机密值在真实页面上：带范围的输入按目标元素所在页面的 host 复核，越界的
/// 什么都不填；evaluate 传参走参数通道；evaluate 取值原样拿回字符串。
#[tokio::test]
async fn 机密值的范围复核和传参在真实页面成立() {
    let _serial = SERIAL.lock().await;
    let Some(app) = bundle() else {
        eprintln!("跳过：还没打包");
        return;
    };
    use riot_protocol::browser::{BrowserAccess as _, InteractError, Target};
    use riot_protocol::secret::{Secret, SecretSource};
    let host = host_browser(app, profile("secrets"));

    let page = "data:text/html;charset=utf-8,<html><body><input id='p' aria-label='密码'></body></html>";
    host.navigate(page).await.expect("导航");

    // data: 页面没有 host：只许去 app.test 的值不能填进来，页面上什么都没变。
    let err = host
        .type_guarded(
            Target::Selector("#p".into()),
            "pw-should-not-land",
            false,
            vec![vec!["web:app.test".to_owned()]],
        )
        .await
        .expect_err("越界要拒");
    assert!(matches!(&err, InteractError::Target(m) if m.contains("不在")), "{err:?}");
    let v = host
        .evaluate("document.querySelector('#p').value")
        .await
        .expect("读值");
    assert_eq!(v, "", "越界时一个字都不能填进去");

    // 不限的范围照常填。
    host.type_guarded(
        Target::Selector("#p".into()),
        "pw-ok",
        false,
        vec![vec!["*".to_owned()]],
    )
    .await
    .expect("不限的照填");
    let v = host
        .evaluate("document.querySelector('#p').value")
        .await
        .expect("读值");
    assert_eq!(v, "pw-ok");

    // evaluate 传参：值从参数进来，脚本文本里没有它。
    let out = host
        .evaluate_with_secrets(
            "(s) => { localStorage.setItem('k', s.TOKEN); return 'len=' + s.TOKEN.length; }",
            Secret::new(serde_json::json!({ "TOKEN": "tok-arg-123" })),
            vec![vec!["*".to_owned()]],
        )
        .await;
    // data: 页面没有 localStorage（opaque origin）时脚本会抛错 —— 两种结果都说明
    // 参数确实传进去了、脚本确实跑了；关键是范围不允许时根本不该跑。
    match out {
        Ok(text) => assert_eq!(text, "len=11"),
        Err(InteractError::Target(m)) => assert!(m.contains("localStorage") || m.contains("Security"), "{m}"),
        Err(e) => panic!("{e:?}"),
    }
    let refused = host
        .evaluate_with_secrets(
            "(s) => s.TOKEN",
            Secret::new(serde_json::json!({ "TOKEN": "tok-arg-123" })),
            vec![vec!["web:app.test".to_owned()]],
        )
        .await
        .expect_err("越界不跑");
    assert!(matches!(&refused, InteractError::Target(m) if !m.contains("tok-arg")), "{refused:?}");

    // evaluate 取值：字符串原样拿回；不是字符串的说清楚。
    let got = host
        .fetch_secret(SecretSource::Evaluate {
            expression: "'tok-' + 'captured'".into(),
        })
        .await
        .expect("取值");
    assert_eq!(got.value.expose(), "tok-captured");
    assert!(got.scope.is_empty(), "不是网页的值哪里都不许送：{:?}", got.scope);
    let not_string = host
        .fetch_secret(SecretSource::Evaluate {
            expression: "42".into(),
        })
        .await
        .expect_err("不是字符串");
    assert!(matches!(&not_string, InteractError::Target(m) if m.contains("不是字符串")), "{not_string:?}");
}
