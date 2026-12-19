//! 远程连接的命令分发：命令名 + JSON 参数 → 调 lib.rs 里**同一个**处理函数。
//!
//! `[约束]` 这里不实现任何业务逻辑，只做参数拆包。每一条都直接调 lib.rs 里
//! `#[tauri::command]` 修饰的那个函数（宏保留了原函数，桌面和远程走的是
//! 同一份代码）。要改行为去 lib.rs / state.rs 改，两边自动一致。
//!
//! `[约束]` 这张表和 `generate_handler!`、`build.rs` 的 `COMMANDS` 必须一致，
//! `tests/acl.rs` 盯着。少一条的表现是网页版某个按钮报"未知命令"；多一条
//! 编译不过（调的函数不存在）。
//!
//! 参数名按 Tauri 的约定：Rust 的 `session_id` 在 JSON 里是 `sessionId`。
//! 前端 bridge 已经按这个约定在传，两条线共用同一份调用代码。
//!
//! 少数命令对远程观看者**语义不同**，在这里就地处理并注明理由 —— 那是
//! "这个观看者不在这台机器前"这一事实的直接后果，不是业务逻辑：
//! - `clipboard_paths`：读的是宿主机的剪贴板，和手机上按 ⌘V 的人无关，回空。
//! - `open_local_path`：在宿主机上用系统应用打开文件，远端的人看不见，报错。
//! - `set_appearance`：改的是桌面那扇窗的原生外观，手机上切个主题不该把它
//!   一起换掉，空操作。
//! - `notify`：系统通知要弹在远端用户手里的设备上（浏览器里前端自己走
//!   Notification API），宿主机上弹一条没人看，空操作。
//! - `native_labels`：宿主机托盘和菜单的文案跟桌面窗口的语言走，空操作。
//! - `update_download` / `update_install`：换的是宿主机上那份应用、还会把它
//!   重启，远端的人不该能触发，报错。`check_update` 照常回答，只是
//!   `canInstall` 恒为 false，网页版因此只给「去下载」。
//! - 带观看者的六条（订阅、终端、浏览器面板）：把连接号当观看者传进去。

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::conn::ConnCtx;
use super::protocol::channel_id;
use super::{HostCtx, Remote};
use crate::ipc::{Channel, InvokeResponseBody, IpcResponse, State};
use crate::{HostError, HostResult};
use riot_protocol::{UiError, ui_error};

/// 一条命令的结果。
pub enum Outcome {
    Json(Value),
    /// 对应 Tauri 的 `ipc::Response`：原样是字节，不经 JSON。
    Raw(Vec<u8>),
}

/// 参数袋。按名取一个就从袋里拿走，取错类型报一句带参数名的话。
struct Args<'c> {
    map: serde_json::Map<String, Value>,
    ctx: &'c ConnCtx,
}

impl Args<'_> {
    /// 取一个普通参数。缺的当 `null`（`Option<T>` 因此能省略），和 Tauri 一致。
    fn take<T: DeserializeOwned>(&mut self, key: &str) -> Result<T, UiError> {
        let v = self.map.remove(key).unwrap_or(Value::Null);
        serde_json::from_value(v).map_err(|e| ui_error!("host.remote.badParam", name = key; e))
    }

    /// 取一个通道参数：占位串 → 挂在这条连接上的 [`Channel`]。
    fn chan<T>(&mut self, key: &str) -> Result<Channel<T>, UiError> {
        let v = self.map.remove(key).unwrap_or(Value::Null);
        let id = channel_id(&v).ok_or_else(|| ui_error!("host.remote.badParam", name = key))?;
        Ok(self.ctx.channel(id))
    }
}

/// `HostResult<T>` → 结果帧。错误按 [`HostError::to_ui`]，和桌面那边
/// `serde::Serialize for HostError` 给前端的是同一份结构。
fn ok<T: Serialize>(r: HostResult<T>) -> Result<Outcome, UiError> {
    match r {
        Ok(v) => val(v),
        Err(e) => Err(e.to_ui()),
    }
}

/// 不会失败的返回值。
fn val<T: Serialize>(v: T) -> Result<Outcome, UiError> {
    serde_json::to_value(v)
        .map(Outcome::Json)
        .map_err(|e| ui_error!("host.remote.encode"; e))
}

/// 分发一条命令。
pub async fn dispatch(
    host: &HostCtx,
    remote: &Remote,
    ctx: &ConnCtx,
    cmd: &str,
    args: Value,
) -> Result<Outcome, UiError> {
    let map = match args {
        Value::Object(m) => m,
        Value::Null => serde_json::Map::new(),
        _ => return Err(ui_error!("host.remote.badParam", name = "args")),
    };
    let mut a = Args { map, ctx };
    let st = State::from_ref(&host.state);
    let terms = State::from_ref(&host.terms);
    let remote = State::from_ref(remote);
    let viewer = ctx.viewer.as_str();

    match cmd {
        // ── 会话事件与轮次 ──
        "subscribe_session" => ok(crate::subscribe_session_as(
            &st,
            viewer,
            a.take("sessionId")?,
            a.take("epoch")?,
            a.chan("onEvent")?,
        )
        .await),
        "send_turn" => ok(crate::send_turn(
            st,
            a.take("sessionId")?,
            a.take("text")?,
            a.take("images")?,
            a.take("refs")?,
            a.take("nudge")?,
        )
        .await),
        "regenerate_turn" => {
            ok(crate::regenerate_turn(st, a.take("sessionId")?, a.take("messageId")?).await)
        }
        "resend_turn" => ok(crate::resend_turn(
            st,
            a.take("sessionId")?,
            a.take("messageId")?,
            a.take("text")?,
            a.take("images")?,
        )
        .await),
        "edit_message" => ok(crate::edit_message(
            st,
            a.take("sessionId")?,
            a.take("messageId")?,
            a.take("text")?,
            a.take("images")?,
        )
        .await),
        "delete_message" => {
            ok(crate::delete_message(st, a.take("sessionId")?, a.take("messageId")?).await)
        }
        "restore_preview" => {
            ok(crate::restore_preview(st, a.take("sessionId")?, a.take("messageId")?).await)
        }
        "restore_checkpoint" => {
            ok(crate::restore_checkpoint(st, a.take("sessionId")?, a.take("messageId")?).await)
        }
        "redo_checkpoint" => ok(crate::redo_checkpoint(st, a.take("sessionId")?).await),
        "fork_session" => ok(crate::fork_session(
            st,
            a.take("sessionId")?,
            a.take("messageId")?,
            a.take("worktree")?,
        )
        .await),
        "fork_preview" => {
            ok(crate::fork_preview(st, a.take("sessionId")?, a.take("messageId")?).await)
        }
        "worktree_status" => ok(crate::worktree_status(st, a.take("sessionId")?).await),
        "orphan_worktrees" => ok(crate::orphan_worktrees(st).await),
        "discard_orphan_worktree" => ok(crate::discard_orphan_worktree(st, a.take("path")?).await),
        "queue_list" => ok(crate::queue_list(st, a.take("sessionId")?).await),
        "queue_remove" => {
            ok(crate::queue_remove(st, a.take("sessionId")?, a.take("entryId")?).await)
        }
        "queue_take" => ok(crate::queue_take(st, a.take("sessionId")?, a.take("entryId")?).await),
        "task_cancel" => ok(crate::task_cancel(st, a.take("sessionId")?, a.take("agentId")?).await),
        "task_history" => {
            ok(crate::task_history(st, a.take("sessionId")?, a.take("agentId")?).await)
        }
        "session_compact" => ok(crate::session_compact(st, a.take("sessionId")?).await),
        "interrupt" => ok(crate::interrupt(st, a.take("sessionId")?).await),
        "turn_nudge" => ok(crate::turn_nudge(st, a.take("sessionId")?, a.take("nudge")?).await),
        "respond_permission" => ok(crate::respond_permission(
            st,
            a.take("sessionId")?,
            a.take("askId")?,
            a.take("response")?,
        )
        .await),

        // ── 斜杠命令 / 文件 ──
        "slash_commands" => ok(crate::slash_commands(st, a.take("root")?).await),
        "slash_expand" => {
            ok(
                crate::slash_expand(st, a.take("sessionId")?, a.take("name")?, a.take("args")?)
                    .await,
            )
        }
        "hooks_list" => ok(crate::hooks_list(st, a.take("root")?).await),
        "memory_list" => ok(crate::memory_list(a.take("root")?).await),
        "memory_save" => ok(crate::memory_save(
            a.take("root")?,
            a.take("key")?,
            a.take("name")?,
            a.take("kind")?,
            a.take("description")?,
            a.take("body")?,
        )
        .await),
        "memory_delete" => ok(crate::memory_delete(a.take("key")?, a.take("name")?).await),
        "global_agents_read" => val(crate::global_agents_read().await),
        "global_agents_write" => ok(crate::global_agents_write(a.take("content")?).await),
        "test_vision" => ok(crate::test_vision(st, a.take("providerId")?, a.take("model")?).await),
        "cli_status" => val(crate::cli_status().await),
        "cli_install" => ok(crate::cli_install().await),
        "crash_latest" => val(crate::crash_latest().await),
        "toolchain_check" => val(crate::toolchain_check(a.take("root")?).await),
        "project_trust_status" => ok(crate::project_trust_status(a.take("root")?).await),
        "project_trust_set" => {
            ok(crate::project_trust_set(a.take("root")?, a.take("trusted")?).await)
        }
        "skills_list" => ok(crate::skills_list(st, a.take("root")?).await),
        "search_files" => {
            ok(
                crate::search_files(st, a.take("sessionId")?, a.take("query")?, a.take("limit")?)
                    .await,
            )
        }
        "list_dir" => ok(crate::list_dir(st, a.take("sessionId")?, a.take("rel")?).await),
        "browse_dirs" => ok(crate::browse_dirs(a.take("path")?).await),
        "read_image" => ok(crate::read_image(st, a.take("path")?).await),
        "read_file_bytes" => match crate::read_file_bytes(st, a.take("path")?).await {
            Ok(resp) => match resp.body() {
                Ok(InvokeResponseBody::Raw(bytes)) => Ok(Outcome::Raw(bytes)),
                Ok(InvokeResponseBody::Json(s)) => serde_json::from_str(&s)
                    .map(Outcome::Json)
                    .map_err(|e| ui_error!("host.remote.encode"; e)),
                Err(e) => Err(ui_error!("host.remote.encode"; e)),
            },
            Err(e) => Err(e.to_ui()),
        },
        "write_file_text" => {
            ok(crate::write_file_text(st, a.take("path")?, a.take("text")?, a.take("base")?).await)
        }
        "probe_dirs" => val(crate::probe_dirs(a.take("paths")?)),
        "path_exists" => val(crate::path_exists(a.take("path")?)),
        // 宿主机的剪贴板和远端用户无关（见模块说明）。
        "clipboard_paths" => val(Vec::<String>::new()),
        // 用宿主机上的应用打开文件，远端的人看不见；网页版前端也不会调它。
        "open_local_path" => Err(ui_error!("host.open.remote")),

        // ── 定时任务 ──
        "schedule_list" => ok(crate::schedule_list(st).await),
        "schedule_create" => ok(crate::schedule_create(st, a.take("draft")?).await),
        "schedule_set_enabled" => {
            ok(crate::schedule_set_enabled(st, a.take("id")?, a.take("enabled")?).await)
        }
        "schedule_update" => ok(crate::schedule_update(st, a.take("id")?, a.take("patch")?).await),
        "schedule_delete" => ok(crate::schedule_delete(st, a.take("id")?).await),
        "schedule_run_now" => ok(crate::schedule_run_now(st, a.take("id")?).await),
        "schedule_missed" => ok(crate::schedule_missed(st).await),
        "schedule_ack_missed" => ok(crate::schedule_ack_missed(st).await),

        // ── 会话与项目 ──
        "session_changes" => ok(crate::session_changes(st, a.take("sessionId")?).await),
        "apply_patch" => ok(crate::apply_patch(st, a.take("sessionId")?, a.take("patch")?, a.take("reverse")?).await),
        "widget_fetch" => ok(crate::widget_fetch(st, a.take("url")?, a.take("headers")?, a.take("app")?).await),
        "app_permissions" => ok(crate::app_permissions(st, a.take("id")?).await),
        "app_permission_set" => ok(crate::app_permission_set(st, a.take("id")?, a.take("key")?, a.take("on")?).await),
        "app_allow_domain" => ok(crate::app_allow_domain(st, a.take("id")?, a.take("host")?).await),
        "app_server_scope" => ok(crate::app_server_scope(st).await),
        "app_perm_news" => ok(crate::app_perm_news(st, a.take("id")?).await),
        "app_perm_ack" => ok(crate::app_perm_ack(st, a.take("id")?).await),
        "app_trust" => ok(crate::app_trust(st, a.take("id")?).await),
        "app_opened" => ok(crate::app_opened(st, a.take("id")?).await),
        "app_updates" => ok(crate::app_updates(st, a.take("sessionId")?).await),
        "app_activity" => ok(crate::app_activity(st, a.take("id")?, a.take("offset")?, a.take("limit")?).await),
        "app_server_log" => ok(crate::app_server_log(st, a.take("id")?, a.take("page")?, a.take("perPage")?).await),
        "app_log_clear" => ok(crate::app_log_clear(st, a.take("id")?, a.take("which")?).await),
        "app_cover" => ok(crate::app_cover(st, a.take("id")?).await),
        "app_cover_set" => ok(crate::app_cover_set(st, a.take("id")?, a.take("data")?).await),
        "app_usage" => ok(crate::app_usage(st, a.take("id")?).await),
        "app_storage_clear" => ok(crate::app_storage_clear(st, a.take("id")?).await),
        "app_running" => ok(crate::app_running(st).await),
        "app_ai_complete" => ok(crate::app_ai_complete(st, a.take("id")?, a.take("request")?).await),
        "app_use" => ok(crate::app_use(st, a.take("id")?, a.take("key")?, a.take("target")?, a.take("detail")?).await),
        // 读写的是宿主那台机器上的路径（桌面版对话框选出来的），不开放给远程：
        // 网页版的文件选择在浏览器里完成，不经宿主（见 app_files）。
        "app_file_read" => Err(ui_error!("host.apps.remoteTransfer")),
        "app_file_write" => Err(ui_error!("host.apps.remoteTransfer")),
        "app_menubar_set" => ok(crate::app_menubar_set(st, a.take("id")?, a.take("title")?, a.take("tooltip")?).await),
        "apps_list" => ok(crate::apps_list(st).await),
        "app_create" => ok(crate::app_create(st, a.take("name")?, a.take("description")?, a.take("source")?, a.take("domains")?, a.take("origin")?).await),
        "app_get" => ok(crate::app_get(st, a.take("id")?).await),
        "app_update" => ok(crate::app_update(st, a.take("id")?, a.take("name")?, a.take("description")?).await),
        "app_delete" => ok(crate::app_delete(st, a.take("id")?).await),
        "app_storage_get" => ok(crate::app_storage_get(st, a.take("id")?).await),
        "app_storage_set" => ok(crate::app_storage_set(st, a.take("id")?, a.take("key")?, a.take("value")?).await),
        "app_snapshot" => ok(crate::app_snapshot(st, a.take("id")?).await),
        "app_versions" => ok(crate::app_versions(st, a.take("id")?).await),
        "app_versions_name" => ok(crate::app_versions_name(st, a.take("id")?).await),
        "app_restore" => ok(crate::app_restore(st, a.take("id")?, a.take("version")?).await),
        // 导出 / 导入读写的是宿主那台机器上的路径，不开放给远程；网页版前端
        // 也不会调它们（没有保存 / 打开对话框）。照 open_local_path 的写法
        // 明着拒：落到"未知命令"的话，看着像是漏接了。
        "app_export" => Err(ui_error!("host.apps.remoteTransfer")),
        "app_import" => Err(ui_error!("host.apps.remoteTransfer")),
        "app_frame_token" => ok(crate::app_frame_token(st, a.take("id")?).await),
        "app_server_status" => ok(crate::app_server_status(st, a.take("id")?).await),
        "app_server_start" => ok(crate::app_server_start(st, a.take("id")?).await),
        "app_server_stop" => ok(crate::app_server_stop(st, a.take("id")?).await),
        "session_git_changes" => {
            ok(crate::session_git_changes(st, a.take("sessionId")?, a.take("base")?).await)
        }
        "session_context_breakdown" => {
            ok(crate::session_context_breakdown(st, a.take("sessionId")?).await)
        }
        "set_permission_mode" => {
            ok(crate::set_permission_mode(st, a.take("sessionId")?, a.take("mode")?).await)
        }
        "set_session_planning" => {
            ok(crate::set_session_planning(st, a.take("sessionId")?, a.take("planning")?).await)
        }
        "set_session_sampling" => {
            ok(crate::set_session_sampling(st, a.take("sessionId")?, a.take("sampling")?).await)
        }
        "detect_venvs" => ok(crate::detect_venvs(st, a.take("sessionId")?).await),
        "set_session_python_venv" => {
            ok(crate::set_session_python_venv(st, a.take("sessionId")?, a.take("path")?).await)
        }
        "set_session_system_prompt" => {
            ok(crate::set_session_system_prompt(st, a.take("sessionId")?, a.take("prompt")?).await)
        }
        "set_session_thinking" => {
            ok(crate::set_session_thinking(st, a.take("sessionId")?, a.take("thinking")?).await)
        }
        "set_session_model" => ok(crate::set_session_model(
            st,
            a.take("sessionId")?,
            a.take("provider")?,
            a.take("model")?,
        )
        .await),
        "set_session_multitask" => {
            ok(crate::set_session_multitask(st, a.take("sessionId")?, a.take("on")?).await)
        }
        "add_project" => ok(crate::add_project(st, a.take("path")?).await),
        "create_session" => ok(crate::create_session(st, a.take("root")?).await),
        "list_sessions" => ok(crate::list_sessions(st).await),
        "get_history" => ok(crate::get_history(st, a.take("sessionId")?).await),
        "delete_session" => {
            ok(crate::delete_session(st, a.take("sessionId")?, a.take("discardWorktree")?).await)
        }
        "rename_session" => {
            ok(crate::rename_session(st, a.take("sessionId")?, a.take("title")?).await)
        }
        "remove_project" => ok(crate::remove_project(st, a.take("root")?).await),

        // ── 浏览器面板 ──
        "browser_open" => ok(st
            .browser_open_for(
                viewer,
                a.take("epoch")?,
                &a.take::<String>("sessionId")?,
                a.chan("onFrame")?,
            )
            .await),
        "browser_close" => ok(st
            .browser_close_for(viewer, a.take("epoch")?, &a.take::<String>("sessionId")?)
            .await),
        "browser_watch_tabs" => ok(st
            .browser_watch_tabs_for(viewer, &a.take::<String>("sessionId")?, a.chan("onChange")?)
            .await),
        "browser_navigate" => {
            ok(crate::browser_navigate(st, a.take("sessionId")?, a.take("url")?).await)
        }
        "browser_history" => {
            ok(crate::browser_history(st, a.take("sessionId")?, a.take("delta")?).await)
        }
        "browser_reload" => ok(crate::browser_reload(st, a.take("sessionId")?).await),
        "browser_state" => ok(crate::browser_state(st, a.take("sessionId")?).await),
        "browser_new_tab" => ok(crate::browser_new_tab(st, a.take("sessionId")?).await),
        "browser_close_tab" => {
            ok(crate::browser_close_tab(st, a.take("sessionId")?, a.take("tab")?).await)
        }
        "browser_select_tab" => {
            ok(crate::browser_select_tab(st, a.take("sessionId")?, a.take("tab")?).await)
        }
        "browser_resize" => ok(crate::browser_resize(
            st,
            a.take("sessionId")?,
            a.take("width")?,
            a.take("height")?,
            a.take("scale")?,
            a.take("viewWidth")?,
            a.take("viewHeight")?,
        )
        .await),
        "browser_input" => {
            ok(crate::browser_input(st, a.take("sessionId")?, a.take("input")?).await)
        }
        "browser_selection" => ok(crate::browser_selection(st, a.take("sessionId")?).await),
        "browser_pick" => {
            ok(crate::browser_pick(st, a.take("sessionId")?, a.take("x")?, a.take("y")?).await)
        }
        "browser_pick_hover" => {
            ok(
                crate::browser_pick_hover(st, a.take("sessionId")?, a.take("x")?, a.take("y")?)
                    .await,
            )
        }
        "browser_pick_clear" => ok(crate::browser_pick_clear(st, a.take("sessionId")?).await),
        "browser_scope_list" => ok(crate::browser_scope_list(st, a.take("sessionId")?).await),
        "browser_scope_revoke" => {
            ok(crate::browser_scope_revoke(st, a.take("sessionId")?, a.take("host")?).await)
        }

        // ── 终端面板 ──
        "term_open" => ok(terms
            .open(
                a.take("root")?,
                a.take("cols")?,
                a.take("rows")?,
                viewer,
                a.chan("onEvent")?,
            )
            .map_err(HostError::Ui)),
        "term_attach" => ok(terms
            .attach(viewer, a.take("id")?, a.chan("onEvent")?)
            .map_err(HostError::Ui)),
        "term_write" => ok(crate::term_write(terms, a.take("id")?, a.take("data")?).await),
        "term_resize" => {
            ok(crate::term_resize(terms, a.take("id")?, a.take("cols")?, a.take("rows")?).await)
        }
        "term_close" => ok(crate::term_close(terms, a.take("id")?).await),
        "term_list" => ok(crate::term_list(terms).await),
        "term_share" => ok(crate::term_share(terms, a.take("id")?, a.take("shared")?).await),
        "term_busy" => ok(crate::term_busy(terms, a.take("id")?).await),

        // ── 配置与设置页 ──
        "get_config" => ok(crate::get_config(st).await),
        "set_config" => ok(crate::set_config(st, remote, a.take("config")?).await),
        "set_api_key" => ok(crate::set_api_key(st, a.take("providerId")?, a.take("key")?).await),
        "env_vars_list" => ok(crate::env_vars_list(st).await),
        "env_var_set" => ok(crate::env_var_set(st, a.take("name")?, a.take("value")?).await),
        "env_var_set_scope" => ok(crate::env_var_set_scope(st, a.take("name")?, a.take("scope")?).await),
        "env_groups_list" => ok(crate::env_groups_list(st).await),
        "env_group_set" => {
            ok(crate::env_group_set(st, a.take("prefix")?, a.take("description")?).await)
        }
        "secrets_list" => ok(crate::secrets_list(st, a.take("sessionId")?).await),
        // 远端不给看真值：值一旦出了这台机器，去向就不归范围管了。存为永久、
        // 删除、改范围都不会把值送出去，照常可用。
        "secrets_reveal" => Err(ui_error!("host.secrets.remoteReveal")),
        "secrets_remove" => ok(crate::secrets_remove(st, a.take("sessionId")?, a.take("name")?).await),
        "secrets_set_scope" => ok(crate::secrets_set_scope(
            st,
            a.take("sessionId")?,
            a.take("name")?,
            a.take("scope")?,
        )
        .await),
        "secrets_promote" => ok(crate::secrets_promote(st, a.take("sessionId")?, a.take("name")?).await),
        "app_version" => val(host.version.clone()),
        // 桌面窗口的外观和远端用户无关（见模块说明）。网页那头的 transport
        // 本来就不会发这条，这里兜住的是手写的调用。形状和桌面那条
        // （`vibrancy::Applied`）一致：浏览器里没有材质可透。
        "set_appearance" => val(serde_json::json!({ "backdrop": false })),
        // 托盘和应用菜单是宿主机上的，远端切语言不该改它（见模块说明）。
        "native_labels" => val(()),
        // 通知该弹在远端用户的设备上，不是宿主机（见模块说明）。
        "notify" => val(()),
        // 远端只看「有没有新版、去哪下」。应用内安装换的是宿主机上那份应用，
        // 还会把它重启 —— 不该由不在机器前的人触发（见模块说明）。
        "check_update" => ok(crate::update::check(&host.version, false).await),
        "update_download" => Err(ui_error!("host.update.unavailable")),
        "update_install" => Err(ui_error!("host.update.unavailable")),
        "mcp_status" => ok(crate::mcp_status(st).await),
        "mcp_restart" => ok(crate::mcp_restart(st, a.take("serverId")?).await),
        "mcp_export_json" => ok(crate::mcp_export_json(st).await),
        "mcp_import_json" => ok(crate::mcp_import_json(st, a.take("raw")?).await),
        "sandbox_status" => val(crate::sandbox_status().await),
        "sandbox_install" => ok(crate::sandbox_install().await),
        "sandbox_uninstall" => ok(crate::sandbox_uninstall().await),
        "plugins_status" => ok(crate::plugins_status(st).await),
        "plugins_market" => ok(crate::plugins_market(st, a.take("refresh")?).await),
        "plugins_prepare" => ok(crate::plugins_prepare(st, a.take("source")?).await),
        "plugins_commit" => {
            ok(crate::plugins_commit(st, a.take("token")?, a.chan("onProgress")?).await)
        }
        "plugins_discard" => ok(crate::plugins_discard(st, a.take("token")?).await),
        "plugins_set_enabled" => {
            ok(crate::plugins_set_enabled(st, a.take("id")?, a.take("enabled")?).await)
        }
        "plugins_uninstall" => ok(crate::plugins_uninstall(st, a.take("id")?).await),
        "plugins_update" => {
            ok(crate::plugins_update(st, a.take("id")?, a.chan("onProgress")?).await)
        }
        "plugins_set_marketplaces" => {
            ok(crate::plugins_set_marketplaces(st, a.take("marketplaces")?).await)
        }
        "test_connection" => {
            ok(crate::test_connection(st, a.take("providerId")?, a.take("model")?).await)
        }
        "test_search_backend" => ok(crate::test_search_backend(st, a.take("baseUrl")?).await),
        "list_models" => ok(crate::list_models(st, a.take("providerId")?).await),
        "remote_status" => ok(crate::remote_status(st, remote).await),
        "remote_rotate_token" => ok(crate::remote_rotate_token(remote).await),

        other => Err(ui_error!("host.remote.unknownCommand", command = other)),
    }
}
