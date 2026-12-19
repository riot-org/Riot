//! 桌面专用命令的远程版本。
//!
//! 命令表（`src/command_table.rs`）的 `desktop` 组：处理函数只在桌面构建里
//! 有（要窗口、`AppHandle`、宿主机的剪贴板之类）。远程观看者调到它们时，
//! 语义不同 —— 那是"这个观看者不在这台机器前"这一事实的直接后果，不是
//! 业务逻辑，理由逐条写在下面。
//!
//! `[约束]` 每条桌面专用命令在这里都要有一个同名函数，签名
//! `async fn(&mut Call<'_>) -> Result<Outcome, UiError>`。漏写编译不过 ——
//! 落到"未知命令"的话，网页版的按钮看着像是漏接了。

use riot_protocol::{UiError, ui_error};

use super::dispatch::{Call, Outcome, ok, val};
use crate::HostError;

type Out = Result<Outcome, UiError>;

// ── 带观看者的：订阅、终端、浏览器面板，把连接号当观看者传进去 ──

pub async fn subscribe_session(c: &mut Call<'_>) -> Out {
    let st = c.state();
    ok(crate::subscribe_session_as(
        &st,
        c.viewer(),
        c.take("sessionId")?,
        c.take("epoch")?,
        c.chan("onEvent")?,
    )
    .await)
}

pub async fn browser_open(c: &mut Call<'_>) -> Out {
    let st = c.state();
    let epoch = c.take("epoch")?;
    let session_id: String = c.take("sessionId")?;
    let on_frame = c.chan("onFrame")?;
    ok(st
        .browser_open_for(c.viewer(), epoch, &session_id, on_frame)
        .await)
}

pub async fn browser_close(c: &mut Call<'_>) -> Out {
    let st = c.state();
    let epoch = c.take("epoch")?;
    let session_id: String = c.take("sessionId")?;
    ok(st.browser_close_for(c.viewer(), epoch, &session_id).await)
}

pub async fn browser_watch_tabs(c: &mut Call<'_>) -> Out {
    let st = c.state();
    let session_id: String = c.take("sessionId")?;
    let on_change = c.chan("onChange")?;
    ok(st
        .browser_watch_tabs_for(c.viewer(), &session_id, on_change)
        .await)
}

pub async fn term_open(c: &mut Call<'_>) -> Out {
    let terms = c.terms();
    let root = c.take("root")?;
    let cols = c.take("cols")?;
    let rows = c.take("rows")?;
    let on_event = c.chan("onEvent")?;
    ok(terms
        .open(root, cols, rows, c.viewer(), on_event)
        .map_err(HostError::Ui))
}

pub async fn term_attach(c: &mut Call<'_>) -> Out {
    let terms = c.terms();
    let id = c.take("id")?;
    let on_event = c.chan("onEvent")?;
    ok(terms.attach(c.viewer(), id, on_event).map_err(HostError::Ui))
}

// ── 宿主机上的东西，和远端的人无关 ──

/// 读的是宿主机的剪贴板，和手机上按 ⌘V 的人无关，回空。
pub async fn clipboard_paths(_: &mut Call<'_>) -> Out {
    val(Vec::<String>::new())
}

/// 用宿主机上的应用打开文件，远端的人看不见；网页版前端也不会调它。
pub async fn open_local_path(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.open.remote"))
}

/// 读写的是宿主那台机器上的路径（桌面版对话框选出来的），不开放给远程：
/// 网页版的文件选择在浏览器里完成，不经宿主（见 app_files）。
pub async fn app_file_read(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.apps.remoteTransfer"))
}

/// 同 [`app_file_read`]。
pub async fn app_file_write(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.apps.remoteTransfer"))
}

/// 导出 / 导入读写的是宿主那台机器上的路径，不开放给远程；网页版前端也
/// 不会调它们（没有保存 / 打开对话框）。照 [`open_local_path`] 的写法明着拒。
pub async fn app_export(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.apps.remoteTransfer"))
}

/// 同 [`app_export`]。
pub async fn app_import(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.apps.remoteTransfer"))
}

/// 远端不给看真值：值一旦出了这台机器，去向就不归范围管了。存为永久、
/// 删除、改范围都不会把值送出去，照常可用。
pub async fn secrets_reveal(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.secrets.remoteReveal"))
}

pub async fn app_version(c: &mut Call<'_>) -> Out {
    val(c.version())
}

/// 改的是桌面那扇窗的原生外观，手机上切个主题不该把它一起换掉，空操作。
/// 网页那头的 transport 本来就不会发这条，这里兜住的是手写的调用。形状和
/// 桌面那条（`vibrancy::Applied`）一致：浏览器里没有材质可透。
pub async fn set_appearance(_: &mut Call<'_>) -> Out {
    val(serde_json::json!({ "backdrop": false }))
}

/// 宿主机托盘和菜单的文案跟桌面窗口的语言走，远端切语言不该改它，空操作。
pub async fn native_labels(_: &mut Call<'_>) -> Out {
    val(())
}

/// 系统通知要弹在远端用户手里的设备上（浏览器里前端自己走 Notification
/// API），宿主机上弹一条没人看，空操作。
pub async fn notify(_: &mut Call<'_>) -> Out {
    val(())
}

/// 远端只看「有没有新版、去哪下」：`canInstall` 恒为 false，网页版因此只给
/// 「去下载」。
pub async fn check_update(c: &mut Call<'_>) -> Out {
    ok(crate::update::check(c.version(), false).await)
}

/// 应用内安装换的是宿主机上那份应用，还会把它重启 —— 不该由不在机器前的
/// 人触发。
pub async fn update_download(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.update.unavailable"))
}

/// 同 [`update_download`]。
pub async fn update_install(_: &mut Call<'_>) -> Out {
    Err(ui_error!("host.update.unavailable"))
}
