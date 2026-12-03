//! macOS 的应用菜单（屏幕顶上那一排）。只有 macOS 有：Windows / Linux 的
//! 窗口是无边框叠加标题栏，没有菜单条可挂。
//!
//! 菜单项和界面里的全局快捷键一一对应（`src/App.tsx` 的 ⌘ 键表）。点了
//! 之后宿主只发一条 `menu_command` 给前端，真正的动作和按快捷键走同一份
//! 代码；按快捷键时页面已经 `preventDefault`，菜单不会再触发第二次。
//!
//! 文案由前端按界面语言推过来（`native_labels`）。推过来之前保持 Tauri 的
//! 默认菜单 —— 它有退出、复制粘贴这些，够用到前端起来。
//!
//! `[约束]` 编辑菜单的撤销 / 剪切 / 复制 / 粘贴 / 全选必须在：WKWebView 里
//! ⌘C / ⌘V 是靠菜单项派发的，少了它们输入框里复制粘贴就失灵。
//!
//! `[约束]` 不放系统的「关闭窗口」：它占着 ⌘W，而 ⌘W 在 Riot 里是关标签。

use std::collections::HashMap;

use tauri::menu::{
    AboutMetadata, HELP_SUBMENU_ID, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
    WINDOW_SUBMENU_ID,
};
use tauri::{AppHandle, Emitter, Wry};

const PREFIX: &str = "menu:";

/// 转给前端执行的命令：(菜单项 id, 快捷键)。id 同时是文案的键和
/// `menu_command` 的载荷。
const FILE: &[(&str, Option<&str>)] = &[
    ("newSession", Some("CmdOrCtrl+N")),
    ("openDir", Some("CmdOrCtrl+Shift+O")),
    ("-", None),
    ("openFile", Some("CmdOrCtrl+O")),
    ("quickOpen", Some("CmdOrCtrl+P")),
    ("-", None),
    ("closeTab", Some("CmdOrCtrl+W")),
];

const VIEW: &[(&str, Option<&str>)] = &[
    ("toggleSidebar", Some("CmdOrCtrl+B")),
    ("toggleTerminal", Some("CmdOrCtrl+J")),
    ("-", None),
    ("toggleBrowser", Some("CmdOrCtrl+T")),
    ("toggleFiles", Some("CmdOrCtrl+Shift+E")),
    ("toggleChanges", Some("CmdOrCtrl+Shift+G")),
    ("-", None),
    ("schedules", None),
    ("apps", None),
];

/// 帮助菜单：宿主自己打开链接，不经前端。
const HELP: &[(&str, &str)] = &[
    ("homepage", "https://github.com/riot-org/Riot"),
    ("releases", "https://github.com/riot-org/Riot/releases"),
    ("issues", "https://github.com/riot-org/Riot/issues/new"),
];

/// 按前端给的文案重建菜单并装上。缺的键用键名顶上 —— 前端的词典类型
/// 保证不会缺，真缺了界面上一眼能看出来。
pub fn apply(app: &AppHandle, labels: &HashMap<String, String>) {
    match build(app, labels) {
        Ok(menu) => {
            if let Err(e) = app.set_menu(menu) {
                tracing::warn!(error = %e, "应用菜单没装上");
            }
        }
        Err(e) => tracing::warn!(error = %e, "应用菜单没建出来"),
    }
}

fn build(app: &AppHandle, labels: &HashMap<String, String>) -> tauri::Result<Menu<Wry>> {
    let l = |key: &str| labels.get(key).map(String::as_str).unwrap_or(key).to_owned();
    let pkg = app.package_info();
    let about = AboutMetadata {
        name: Some(pkg.name.clone()),
        version: Some(pkg.version.to_string()),
        ..Default::default()
    };

    let riot = Submenu::with_items(
        app,
        &pkg.name,
        true,
        &[
            &PredefinedMenuItem::about(app, Some(&l("about")), Some(about))?,
            &command(app, "checkUpdate", &l("checkUpdate"), None)?,
            &PredefinedMenuItem::separator(app)?,
            &command(app, "settings", &l("settings"), Some("CmdOrCtrl+,"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::services(app, Some(&l("services")))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, Some(&l("hide")))?,
            &PredefinedMenuItem::hide_others(app, Some(&l("hideOthers")))?,
            &PredefinedMenuItem::show_all(app, Some(&l("showAll")))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::quit(app, Some(&l("quit")))?,
        ],
    )?;

    let file = commands_submenu(app, &l("file"), FILE, &l)?;

    let edit = Submenu::with_items(
        app,
        l("edit"),
        true,
        &[
            &PredefinedMenuItem::undo(app, Some(&l("undo")))?,
            &PredefinedMenuItem::redo(app, Some(&l("redo")))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, Some(&l("cut")))?,
            &PredefinedMenuItem::copy(app, Some(&l("copy")))?,
            &PredefinedMenuItem::paste(app, Some(&l("paste")))?,
            &PredefinedMenuItem::select_all(app, Some(&l("selectAll")))?,
        ],
    )?;

    let view = commands_submenu(app, &l("view"), VIEW, &l)?;
    view.append_items(&[
        &PredefinedMenuItem::separator(app)?,
        &PredefinedMenuItem::fullscreen(app, Some(&l("fullscreen")))?,
    ])?;

    let window = Submenu::with_id_and_items(
        app,
        WINDOW_SUBMENU_ID,
        l("window"),
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some(&l("minimize")))?,
            &PredefinedMenuItem::maximize(app, Some(&l("zoom")))?,
        ],
    )?;

    let help = Submenu::with_id(app, HELP_SUBMENU_ID, l("help"), true)?;
    for (id, _) in HELP {
        help.append(&command(app, id, &l(id), None)?)?;
    }

    Menu::with_items(app, &[&riot, &file, &edit, &view, &window, &help])
}

fn command(app: &AppHandle, id: &str, text: &str, accel: Option<&str>) -> tauri::Result<MenuItem<Wry>> {
    MenuItem::with_id(app, format!("{PREFIX}{id}"), text, true, accel)
}

fn commands_submenu(
    app: &AppHandle,
    text: &str,
    items: &[(&str, Option<&str>)],
    l: &impl Fn(&str) -> String,
) -> tauri::Result<Submenu<Wry>> {
    let menu = Submenu::with_items(app, text, true, &[])?;
    for (id, accel) in items {
        if *id == "-" {
            menu.append(&PredefinedMenuItem::separator(app)?)?;
        } else {
            menu.append(&command(app, id, &l(id), *accel)?)?;
        }
    }
    Ok(menu)
}

/// 应用级的菜单事件。托盘菜单的事件也会路过这里，前缀不对的不管。
pub fn on_menu_event(app: &AppHandle, event: MenuEvent) {
    let Some(id) = event.id().as_ref().strip_prefix(PREFIX) else {
        return;
    };
    if let Some((_, url)) = HELP.iter().find(|(h, _)| *h == id) {
        use tauri_plugin_opener::OpenerExt as _;
        if let Err(e) = app.opener().open_url(*url, None::<&str>) {
            tracing::warn!(error = %e, url, "帮助链接没打开");
        }
        return;
    }
    if let Err(e) = app.emit("menu_command", id) {
        tracing::debug!(error = %e, command = id, "菜单命令没通知到窗口");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 菜单用到的每个文案键，前端词典里都得有（`app.menu.<键>`），否则
    /// 菜单上显示的是键名。
    #[test]
    fn 菜单文案的键在词典里都有() {
        let mut keys = vec![
            "about", "checkUpdate", "settings", "services", "hide", "hideOthers", "showAll",
            "quit", "file", "edit", "undo", "redo", "cut", "copy", "paste", "selectAll", "view",
            "fullscreen", "window", "minimize", "zoom", "help",
        ];
        keys.extend(FILE.iter().chain(VIEW).map(|(id, _)| *id).filter(|id| *id != "-"));
        keys.extend(HELP.iter().map(|(id, _)| *id));

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/i18n/messages/zh-CN/app.ts");
        #[allow(clippy::disallowed_methods)]
        let dict = std::fs::read_to_string(&path).expect("读 zh-CN 词典");
        let missing: Vec<_> = keys
            .iter()
            .filter(|k| !dict.contains(&format!("\"app.menu.{k}\"")))
            .collect();
        assert!(missing.is_empty(), "词典里缺这些菜单文案：{missing:?}");
    }
}
