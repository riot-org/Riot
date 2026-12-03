//! 关窗口不退出：主窗口关掉只是藏起来，Riot 继续在后台跑（任务、定时任务、
//! 应用的后台服务、远程访问都还在）。
//!
//! - macOS：留在 Dock 里，点 Dock 图标把窗口叫回来；⌘Q 才退出。
//! - Windows / Linux：常驻一个托盘图标。左键点它叫回窗口，右键菜单里有
//!   「显示」和「退出」。
//!
//! `[约束]` 托盘没建出来（Linux 上缺 appindicator）就不藏窗口 —— 藏了之后
//! 没有任何入口能叫回来，用户只能去杀进程。
//!
//! 菜单文案由前端按界面语言推过来（`native_labels`）；推过来之前用中文兜底。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Window, WindowEvent, Wry};

const TRAY_ID: &str = "riot-main";
const SHOW_ID: &str = "riot-main-show";
const QUIT_ID: &str = "riot-main-quit";

/// 关主窗口时藏起来还是照常关。macOS 恒为真（Dock 就是入口）；别的平台
/// 看托盘建没建出来。
#[derive(Default)]
pub struct MainTray {
    hide_on_close: AtomicBool,
    items: Option<(MenuItem<Wry>, MenuItem<Wry>)>,
}

/// 建托盘并登记状态。在 setup 里调一次。
pub fn install(app: &tauri::App) {
    let tray = if cfg!(target_os = "macos") {
        MainTray {
            hide_on_close: AtomicBool::new(true),
            items: None,
        }
    } else {
        match build(app.handle()) {
            Ok(items) => MainTray {
                hide_on_close: AtomicBool::new(true),
                items: Some(items),
            },
            Err(e) => {
                tracing::warn!(error = %e, "托盘图标没建出来，关窗口会直接退出");
                MainTray::default()
            }
        }
    };
    app.manage(tray);
}

fn build(app: &AppHandle) -> tauri::Result<(MenuItem<Wry>, MenuItem<Wry>)> {
    let show = MenuItem::with_id(app, SHOW_ID, "显示 Riot", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, QUIT_ID, "退出 Riot", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Riot")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            SHOW_ID => show_main(app),
            QUIT_ID => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok((show, quit))
}

/// 把主窗口叫回来。
pub fn show_main(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.unminimize();
        let _ = main.show();
        let _ = main.set_focus();
    }
}

/// 换托盘菜单的文案（界面语言变了）。没有托盘就什么都不做。
pub fn set_labels(app: &AppHandle, labels: &HashMap<String, String>) {
    let Some((show_item, quit_item)) = &app.state::<MainTray>().items else {
        return;
    };
    if let Some(show) = labels.get("trayShow") {
        let _ = show_item.set_text(show);
    }
    if let Some(quit) = labels.get("trayQuit") {
        let _ = quit_item.set_text(quit);
    }
}

/// 主窗口的关闭请求：能藏就藏，不让它真的关。
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    let WindowEvent::CloseRequested { api, .. } = event else {
        return;
    };
    if window.label() != "main" {
        return;
    }
    let app = window.app_handle();
    if !app.state::<MainTray>().hide_on_close.load(Ordering::Relaxed) {
        return;
    }
    api.prevent_close();
    // 全屏的窗口直接 hide，macOS 会留下一整块黑色的空间。改成把整个应用
    // 藏起来（等于 ⌘H），点 Dock 回来时还在原来的全屏空间里。
    #[cfg(target_os = "macos")]
    if window.is_fullscreen().unwrap_or(false) {
        let _ = app.hide();
        return;
    }
    let _ = window.hide();
}
