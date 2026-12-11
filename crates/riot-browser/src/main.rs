//! CEF 浏览器宿主。主应用 spawn 它，通过 stdio 驱动。
//!
//! # 为什么是独立进程
//!
//! CEF 在 macOS 上必须活在 `.app` 里（见 [`paths`]），而主应用在
//! `tauri dev` 下是裸二进制。把 CEF 塞进主进程意味着放弃 `tauri dev`。
//!
//! 拆出来之后顺带拿到三件事:CEF 和 tao 不再抢主线程的 run loop;
//! 浏览器崩了带不倒聊天;开发和生产下浏览器都是 bundle 形态，不会出现
//! "dev 好好的、打包就 panic"那类只在发版时才暴露的问题。
//!
//! # 平台差异都在启动这一段
//!
//! macOS 要从 `.app` 里动态加载框架、先把 NSApp 换成 CEF 认的子类;
//! Windows 的 libcef.dll、Linux 的 libcef.so 都是链接期挂上的，资源按库
//! 所在目录找，什么都不用做；Linux 另外要换成无窗口系统的 headless 平台
//! （见 [`linux_switches`]）。进了消息循环之后（osr / dispatch / cdp / wire）
//! 没有任何平台分支。

// `[约束]` Windows 上必须是 windows 子系统。这个进程由主应用带管道 spawn，
// stdio 走管道句柄，不需要控制台；而 console 子系统的可执行文件被 GUI
// 程序启动时会弹出一个黑色控制台窗 —— 主进程一个、CEF 的每个 helper
// 再各一个，屏幕上全是闪烁的黑框。
#![cfg_attr(windows, windows_subsystem = "windows")]

mod cdp;
mod dispatch;
#[cfg(target_os = "macos")]
mod mac;
mod osr;
mod paths;
mod wire;

use cef::*;

fn main() {
    #[cfg(target_os = "macos")]
    {
        let Some(frameworks) = paths::frameworks_dir() else {
            eprintln!(
                "riot-browser: 找不到 Frameworks 目录。\n\
                 这个二进制必须从打包好的 .app 里启动 —— CEF 在 macOS 上\n\
                 通过 main bundle 定位资源，裸二进制会卡在 icudtl.dat。\n\
                 用 scripts/build-browser.sh 打包后再跑。"
            );
            std::process::exit(1);
        };
        if !paths::load_framework(&frameworks) {
            eprintln!("riot-browser: 加载 CEF 框架失败");
            std::process::exit(1);
        }
        run(&frameworks);
    }

    // Windows 和 Linux 不加载任何东西:libcef 由加载器按"和 exe 同目录"的
    // 规则找到（Windows 是 dll 搜索顺序，Linux 是 build.rs 写进去的
    // `$ORIGIN` rpath；打包脚本保证了这个布局），找不到时进程根本起不来，
    // 主应用看到的是 spawn 失败而不是半死状态。
    #[cfg(not(target_os = "macos"))]
    run();
}

/// macOS 需要知道 Frameworks 目录在哪（框架和 helper 都在里面）;
/// Windows / Linux 上一切和 exe 平级，没有要传的东西。
fn run(#[cfg(target_os = "macos")] frameworks: &std::path::Path) {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

    // `[约束]` 必须在 execute_process / initialize 之前。见 mac 模块的说明 ——
    // 少了这一步，报出来的是 `icudtl.dat not found in bundle`，和真正的
    // 原因（NSApp 没就位）看起来毫无关系。
    #[cfg(target_os = "macos")]
    mac::setup_application();

    let args = args::Args::new();

    // `[约束]` execute_process 必须在 initialize 之前调，且它的返回值
    // 决定本进程的身份:>= 0 说明这是 CEF 派生的子进程，已经跑完该跑的，
    // 直接退出。只有返回 -1 的那个才是浏览器进程。
    //
    // 这里其实走不到子进程分支（子进程是另一个可执行文件），但保留判断:
    // 少了它，一旦 helper 配置出错，子进程会误以为自己是浏览器进程，
    // 然后递归地再 spawn 一批子进程。
    let ret = execute_process(
        Some(args.as_main_args()),
        None::<&mut App>,
        std::ptr::null_mut(),
    );
    if ret >= 0 {
        std::process::exit(ret);
    }

    let cache = paths::cache_dir();
    if let Err(e) = std::fs::create_dir_all(&cache) {
        eprintln!("riot-browser: 建缓存目录失败 {}: {e}", cache.display());
    }

    let mut settings = Settings {
        // 离屏渲染。不开的话 on_paint 永远不会被调。
        windowless_rendering_enabled: 1,
        // `[约束]` 独立 profile。见 paths::cache_dir 的注释。
        root_cache_path: CefString::from(cache.to_string_lossy().as_ref()),
        // 沙箱要平台侧额外配合（macOS 是 helper 的签名和 entitlement，
        // Windows 要静态链接 cef_sandbox），先关掉。
        // TODO: 发版前打开，agent 驱动的浏览器更需要这层。
        no_sandbox: 1,
        ..Default::default()
    };

    // helper 是独立可执行文件，必须显式指路 —— 默认值假设的是
    // Chromium 官方那套命名。框架路径只有 macOS 需要:Windows 上
    // 这个字段没有意义，CEF 按 libcef.dll 的位置找资源。
    #[cfg(target_os = "macos")]
    {
        settings.browser_subprocess_path = CefString::from(
            paths::helper_exe(frameworks).to_string_lossy().as_ref(),
        );
        settings.framework_dir_path = CefString::from(
            paths::framework_dir(frameworks).to_string_lossy().as_ref(),
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        settings.browser_subprocess_path =
            CefString::from(paths::helper_exe().to_string_lossy().as_ref());
    }

    let mut app = HostApp::new();
    assert_eq!(
        initialize(
            Some(args.as_main_args()),
            Some(&settings),
            Some(&mut app),
            std::ptr::null_mut(),
        ),
        1,
        "cef_initialize 失败"
    );

    run_message_loop();
    shutdown();
}

wrap_app! {
    struct HostApp;

    impl App {
        /// 在 CEF 解析命令行之前，关掉会把无窗口浏览器弄崩的 Chrome 功能。
        ///
        /// `[约束]` `ImmersiveReadAnything`（Chromium 151 默认开启）必须禁用。
        /// 它给每次页面加载挂一个 `ReadAnythingSoftNavigationObserver`，SPA
        /// 软导航（一次点击引发 pushState + DOM 变化，Discourse 点进帖子就是
        /// 这个形状）触发时，它去取 WebContents 上 Chrome 标签条挂的
        /// `tabs::TabInterface` —— 这里的浏览器没有标签条，取出来是空，而那个
        /// getter 不判空直接解引用，**整个浏览器进程 SIGSEGV**。
        ///
        /// 症状极难倒推：点一下帖子，面板"回到新标签页"（进程没了，宿主惰性
        /// 重开），崩溃报告的栈全在 CEF 内部，一个字不提阅读模式；同一页面
        /// 光加载不点不崩，data: 页面上点烂了也不崩（pushState 对 data: 不可
        /// 用，凑不齐软导航的条件）。面板的点击和模型工具的点击走的是同一条
        /// 输入注入，所以两边都踩得中。
        ///
        /// 禁用整个 feature 而不是绕着走：观察者在 feature 检查后第一步就崩，
        /// 而"阅读模式"这套 UI 在无窗口模式下本来就无处安放。
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(cl) = command_line else { return };
            let key = CefString::from("disable-features");
            // 合并而不是覆盖。同名开关取后写的那份，直接 append 会把外部
            // 传进来的清单顶掉；反过来漏了合并，我们这份就被 CEF 稍后追加
            // 自家清单（LensOverlay 那些）时接不上 —— CEF 是按"已有值 +
            // 自家值"拼的，链条断在哪一环都等于没禁。
            let mut features = String::from("ImmersiveReadAnything");
            if cl.has_switch(Some(&key)) != 0 {
                let existing = CefString::from(&cl.switch_value(Some(&key))).to_string();
                if !existing.is_empty() {
                    features = format!("{existing},{features}");
                }
            }
            cl.append_switch_with_value(
                Some(&key),
                Some(&CefString::from(features.as_str())),
            );

            #[cfg(target_os = "linux")]
            linux_switches(_process_type, cl);

            #[cfg(target_os = "macos")]
            mock_keychain(_process_type, cl);

            // `[取舍]` 组件更新器保持 Chromium 的默认（开着）。
            //
            // 它在后台按需下载一批不随主程序编译的模块，存进 profile：
            // component_crx_cache 56MB、WasmTtsEngine 22MB、WidevineCdm 19MB、
            // OnDeviceHeadSuggestModel 7.6MB，加上十几个几百 KB 的列表
            // （Safe Browsing、证书吊销、优化提示），一套约 110MB。
            //
            // 这里曾经用 `disable-component-update` 把它关掉。那时 profile 是
            // 一个会话一份，这 110MB 要乘以会话数 —— 攒到六十个会话就是 4GB，
            // 其中 92% 是同一份内容的拷贝。现在 profile 全应用只有一份
            // （见 paths::cache_dir），那个乘数没有了，一次性 110MB 换来
            // Widevine（DRM 视频）和几份持续更新的安全名单，不再值得为它
            // 偏离默认。真要再关，加回那一行 `append_switch` 就行。
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(HostProcessHandler::new())
        }
    }
}

/// 宿主要求时（开发版，`RIOT_BROWSER_MOCK_KEYCHAIN=1`）不碰登录钥匙串。
///
/// `[约束]` Chromium 在 macOS 上用钥匙串里的「Chromium Safe Storage」给 cookie
/// 加密，而钥匙串只认上一次被允许的那个签名。开发版每打一次包签名就变（临时
/// 签名），之后第一次启动必弹「Riot Browser 想要使用钥匙串」要登录密码；测试
/// 一口气起几十个浏览器，弹窗叠成一摞关不掉，cookie 存储卡在等密码，访问网页、
/// 读 cookie 的用例全部超时。假钥匙串用固定的密钥，profile 里的 cookie 照样加密
/// 落盘，只是不再经过钥匙串。正式版签名固定，宿主不设这个变量。
#[cfg(target_os = "macos")]
fn mock_keychain(process_type: Option<&CefString>, cl: &mut CommandLine) {
    if process_type.is_some_and(|t| !t.to_string().is_empty()) {
        return;
    }
    if std::env::var_os("RIOT_BROWSER_MOCK_KEYCHAIN").is_some_and(|v| v == "1") {
        cl.append_switch(Some(&CefString::from("use-mock-keychain")));
    }
}

/// Linux 上这个进程跑在服务器里：没有显示器、没有 GPU，常常还在容器里。
///
/// `[约束]` `ozone-platform=headless` 必须给。Linux 版 Chromium 默认按
/// `$DISPLAY` / `$WAYLAND_DISPLAY` 挑 X11 或 Wayland，两个都没有时浏览器
/// 进程在初始化阶段直接退出（`Missing X server or $DISPLAY`）—— 宿主看到的
/// 只是"事件流断了"。离屏渲染本来就不需要窗口系统，headless 平台正好。
///
/// `[约束]` `disable-dev-shm-usage`：Docker 默认的 `/dev/shm` 只有 64MB，
/// 渲染进程的共享内存不够时页面直接崩（"Aw, Snap"），面板上表现为白屏。
/// 改走 `/tmp`，慢一点但不挑环境。
///
/// 只对浏览器进程加：子进程的命令行由浏览器进程按需转发，这几项它自己会带。
#[cfg(target_os = "linux")]
fn linux_switches(process_type: Option<&CefString>, cl: &mut CommandLine) {
    if process_type.is_some_and(|t| !t.to_string().is_empty()) {
        return;
    }
    cl.append_switch_with_value(
        Some(&CefString::from("ozone-platform")),
        Some(&CefString::from("headless")),
    );
    for s in ["disable-gpu", "disable-dev-shm-usage"] {
        cl.append_switch(Some(&CefString::from(s)));
    }
}

/// 网络权限直接写成默认值，不等提示。
///
/// `[约束]` headless 平台下 Chromium 不弹权限提示：请求在走到
/// [`osr::OsrPermission`] 之前就被当场拒掉（实测通知、回环网络都是，
/// 回调一次都不进；换成 X11 平台就进）。于是 macOS / Windows 上靠那个
/// 回调放行的回环访问在这里全部失败 —— https 页面打 `http://localhost`
/// 报 `Permission was denied ... loopback address space`，和"后端没起来"
/// 看起来一样。
///
/// 放行清单和那个回调一致（见 `osr::auto_granted` 的取舍）：回环放行，
/// 局域网明确拒绝 —— 后者本来也会被当场拒掉，写明是为了不依赖
/// headless 平台"没人可问就拒"这个实现细节。
#[cfg(target_os = "linux")]
fn grant_network_defaults() {
    let Some(ctx) = request_context_get_global_context() else {
        eprintln!("riot-browser: 拿不到全局请求上下文，回环访问会被拒");
        return;
    };
    for (kind, value) in [
        (
            ContentSettingTypes::LOOPBACK_NETWORK,
            ContentSettingValues::ALLOW,
        ),
        (
            ContentSettingTypes::LOCAL_NETWORK,
            ContentSettingValues::BLOCK,
        ),
    ] {
        ctx.set_content_setting(None, None, kind, value);
    }
}

wrap_browser_process_handler! {
    struct HostProcessHandler;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            // CEF 就绪，但**不建浏览器**。开哪些标签页由主应用决定 ——
            // 这里自己开一个就等于替它做主，而它可能正要恢复上次的几个页面，
            // 于是第一个页面永远是多出来的那个。
            //
            // 读 stdin 的线程要等 CEF 就绪之后再起 —— 早起的话，命令会投到
            // 一个还没有 UI 线程消息循环的地方。
            #[cfg(target_os = "linux")]
            grant_network_defaults();
            crate::dispatch::spawn_stdin_reader();
            crate::wire::emit(&riot_protocol::browser::Event::Ready);
        }
    }
}
