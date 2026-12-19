//! Tauri 宿主。
//!
//! 职责边界：窗口、内核进程监管、PTY、文件系统访问、密钥。
//! **不包含任何 agent 逻辑** —— 那些在 `riot-core` 里，宿主只是搬运工。
//!
//! 判断一段代码该不该放这里：它是否需要操作系统能力？需要就放这里，
//! 否则放内核。这条界线不清晰的话，agent 逻辑会慢慢渗进宿主，
//! 然后就没法脱离 Tauri 做黄金回放了。
//!
//! # 两种构建
//!
//! - `desktop` 特性（默认）：Tauri 窗口，二进制 `Riot`。
//! - 不带 `desktop`：无界面的 `riot-server`，只有网页版（见 `remote`）。
//!   Linux 服务器上用它 —— 那里的 `tauri` crate 要链接 GTK。
//!
//! 命令函数两边共用：桌面由 `#[tauri::command]` 注册，无界面由
//! `remote/dispatch.rs` 直接调。只有窗口、系统对话框、剪贴板、通知这些
//! "需要有人坐在这台机器前"的东西是桌面独有的。

pub mod browser;
pub mod fence;
// `[约束]` 宿主不链接 riot-kernel。内核逻辑只经 RPC 调（kernel/client.rs）；
// 两个进程都要读写的磁盘格式在 riot-config（设置、信任、插件、技能/命令/
// hooks 文件、记忆存储），会话目录的旁路文件在 riot-store::side，正文约定
// （应用标记、标题截断）在 riot-protocol::app_mark。这里 re-export 维持
// `crate::config` 等旧路径。
pub use riot_config::{config, hooks, skills, slash};
mod file_search;
mod image_file;
mod toolchain;
mod askpass;
mod gui_env;
pub use askpass::run_client as run_askpass;
pub use gui_env::print_process_env;

pub mod dir_browse;
pub mod cli_install;
pub mod crash_log;
pub mod env_probe;
pub mod exec;
pub mod headless;
pub mod ipc;
pub mod kernel;
#[cfg(feature = "desktop")]
mod app_menu;
#[cfg(feature = "desktop")]
mod main_tray;
#[cfg(feature = "desktop")]
mod nav_guard;
#[cfg(feature = "desktop")]
pub mod notification;
pub mod open_local;
#[cfg(feature = "desktop")]
pub mod pasteboard;
pub mod patch_apply;
pub mod persist;
pub mod plugins;
pub mod preview;
pub mod remote;
pub mod schedule;
pub mod shell_integration;
pub mod state;
pub mod term;
pub mod term_access;
pub mod tree;
pub mod update;
pub mod app_ai;
pub mod app_api;
pub mod app_files;
pub mod app_host;
pub mod app_perms;
pub mod apps;
pub mod widget_fetch;
pub mod widget_frame;
#[cfg(feature = "desktop")]
mod vibrancy;
pub mod worktree;

#[cfg(feature = "desktop")]
use tauri::Manager;

use ipc::{Channel, State};

// 命令清单里要写光名字（ACL 测试按名字比对三份清单），所以这里 use 进来。
#[cfg(feature = "desktop")]
use pasteboard::clipboard_paths;

use riot_protocol::event::AgentEvent;
use riot_protocol::{UiError, ui_error};
use state::AppState;

/// 宿主命令的错误。
///
/// `[约束]` 发给前端的形态是 [`UiError`]（词典键 + 参数 + 技术细节），
/// 见 [`HostError::to_ui`]。前端按当前界面语言查词，Rust 这边不写任何
/// 界面文案 —— `Display` 只给日志用，写英文。
///
/// 按来源分变体只是为了 `?` 好用和少数几处 `matches!`；前端不按来源分支。
/// 带具体键的错误直接造 [`HostError::Ui`]（用 `ui_error!`）。
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Kernel(#[from] kernel::KernelError),
    #[error(transparent)]
    Fence(#[from] fence::FenceError),
    /// 工作区根已经不在磁盘上。前端当成可恢复错误，不要整页炸掉。
    #[error("project directory missing: {0}")]
    MissingProject(String),
    #[error("browser unavailable: {0}")]
    Browser(riot_protocol::browser::BrowserUnavailable),
    #[error("no such session")]
    NoSession,
    #[error("session has no event sink")]
    NoSink,
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    /// 键已经定好的错误。
    #[error("{0}")]
    Ui(#[from] UiError),
    /// UserPromptSubmit hook 拦下了这条消息。文案是 hook 脚本自己给的
    /// （用户写的脚本，说什么语言由他定），不翻译。
    #[error("blocked by hook: {0}")]
    Hook(String),
}

impl HostError {
    /// 前端要的形态。键对应 `src/i18n/messages/zh-CN/host.ts`。
    pub fn to_ui(&self) -> UiError {
        use kernel::KernelError as K;
        match self {
            HostError::Kernel(K::NotRunning) => ui_error!("host.kernel.notRunning"),
            HostError::Kernel(K::RestartExhausted(n)) => {
                ui_error!("host.kernel.restartExhausted", count = n)
            }
            HostError::Kernel(K::Timeout { method }) => {
                ui_error!("host.kernel.timeout", method = method)
            }
            HostError::Kernel(K::Rpc(e)) => e.clone(),
            HostError::Kernel(K::Io(e)) => ui_error!("host.kernel.io"; e),
            HostError::Kernel(K::Json(e)) => ui_error!("host.kernel.io"; e),
            HostError::Fence(fence::FenceError::Escaped { path, root }) => {
                ui_error!(
                    "host.fence.escaped",
                    path = path.display(),
                    root = root.display()
                )
            }
            HostError::Fence(fence::FenceError::Unresolvable { path, msg }) => {
                ui_error!("host.fence.unresolvable", path = path.display(); msg)
            }
            HostError::MissingProject(p) => ui_error!("host.project.missing", path = p),
            HostError::Browser(e) => ui_error!("host.browser.unavailable"; &e.0),
            HostError::NoSession => ui_error!("host.session.missing"),
            HostError::NoSink => ui_error!("host.session.noSink"),
            HostError::Config(config::ConfigError::MissingKey { var }) => {
                ui_error!("host.config.missingKey", var = var)
            }
            HostError::Config(config::ConfigError::Io(e)) => ui_error!("host.config.io"; e),
            // 已经是带具体键的错误（"还没配服务方"、"没选模型"……），再包一层
            // 就只剩"配置格式错误"，用户看不到真正的原因。
            HostError::Config(config::ConfigError::Parse(e)) => e.clone(),
            HostError::Ui(e) => e.clone(),
            HostError::Hook(msg) => ui_error!("host.hook.blocked"; msg),
        }
    }
}

// Tauri 要求错误类型可序列化。前端拿到的是 UiError 的 JSON，不是一句话。
impl serde::Serialize for HostError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.to_ui(), s)
    }
}

type HostResult<T> = Result<T, HostError>;

/// 订阅会话事件流。
///
/// `Channel` 实现了 `Clone` 且是 `Send + Sync`，所以能存进 `State` 让后台任务
/// 长期持有 —— 不必局限在这次调用内。这正是 token 流需要的模式。
///
/// 带 `webview` 参数是为了知道**谁**在订阅：桌面窗口是一个观看者，每条远程
/// 连接是另一个（见 `remote` 模块）。事件广播给同一会话的所有观看者。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn subscribe_session(
    state: State<'_, AppState>,
    webview: tauri::Webview,
    session_id: String,
    epoch: u64,
    on_event: Channel<AgentEvent>,
) -> HostResult<()> {
    subscribe_session_as(
        &state,
        &state::webview_viewer(webview.label()),
        session_id,
        epoch,
        on_event,
    )
    .await
}

/// 观看者无关的实现，桌面命令和远程分发都走这里。
async fn subscribe_session_as(
    state: &AppState,
    viewer: &str,
    session_id: String,
    epoch: u64,
    on_event: Channel<AgentEvent>,
) -> HostResult<()> {
    if !state
        .attach_sink(viewer, session_id.clone(), epoch, on_event)
        .await
    {
        // 不当错误报。前端那次订阅本来就已经被自己弃用了，
        // 弹一条"订阅失败"只会把用户引向一个不存在的问题。
        tracing::debug!(session_id, epoch, viewer, "ignoring stale subscription");
    }
    Ok(())
}

/// 返回 `Some(条目 id)` 表示上一轮还在跑、消息进了插话队列；
/// `None` 表示直接开轮。前端排队面板靠这个 id 跟踪条目。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn send_turn(
    state: State<'_, AppState>,
    session_id: String,
    text: String,
    // 用户附的图。没附就是空数组。
    images: Vec<riot_protocol::ImageInput>,
    // 输入框里选中的文件引用（界面上的那些块），项目内相对路径。
    // Option 是为了兼容不带这个字段的调用（缺参数会被 Tauri 拒成一条
    // 看不懂的反序列化错误）。
    refs: Option<Vec<String>>,
    // 这条消息是界面上哪个按钮发的（「构建」/「并行构建」）。普通发送不带。
    nudge: Option<riot_protocol::Nudge>,
) -> HostResult<Option<String>> {
    state
        .send_turn(&session_id, &text, images, refs.unwrap_or_default(), nudge)
        .await
}

/// 丢掉指定助手消息及其后的一切，从它前面那条用户提示再跑一轮。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn regenerate_turn(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
) -> HostResult<()> {
    state.regenerate_turn(&session_id, &message_id).await
}

/// 编辑一条用户提问并从它重新开始：换文字（以及可选的图片）、丢掉之后的一切、再跑一轮。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn resend_turn(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
    text: String,
    images: Option<Vec<riot_protocol::ImageInput>>,
) -> HostResult<()> {
    state
        .resend_turn(&session_id, &message_id, &text, images)
        .await
}

/// 手动压缩会话历史（`/compact`）。空闲时才能做；完成发 Compacted 事件。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn session_compact(state: State<'_, AppState>, session_id: String) -> HostResult<()> {
    state.compact_session(&session_id).await
}

/// 上下文明细：当前占用按系统提示词、工具、记忆文件、消息等拆开（估算）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn session_context_breakdown(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<riot_protocol::ContextBreakdown> {
    state.context_breakdown(&session_id).await
}

/// 上下文编辑：替换一条历史消息的文本段（思考、工具调用、`@` 引用不动）。
/// `images` 有值时用户提问的附图整表替换。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn edit_message(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
    text: String,
    images: Option<Vec<riot_protocol::ImageInput>>,
) -> HostResult<()> {
    state
        .edit_message(&session_id, &message_id, &text, images)
        .await
}

/// 上下文删除：抹掉一条历史消息的可见内容；消息因此空心则整条移除。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn delete_message(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
) -> HostResult<()> {
    state.delete_message(&session_id, &message_id).await
}

/// 回退预览：会动哪些文件、有没有手改。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn restore_preview(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
) -> HostResult<riot_protocol::RestorePreview> {
    state.restore_preview(&session_id, &message_id).await
}

/// 丢掉这条用户提问的回复及之后的对话，文件回到它发出时。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn restore_checkpoint(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
) -> HostResult<riot_protocol::RestoreResult> {
    state.restore_checkpoint(&session_id, &message_id).await
}

/// 把最近一次 Restore 撤回去。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn redo_checkpoint(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<riot_protocol::RestoreResult> {
    state.redo_checkpoint(&session_id).await
}

/// 从 `message_id` 所在那一轮的结尾分叉出一个新会话。原会话不动。
/// `worktree` 时新会话在独立的 git worktree 里，文件回到分叉点。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn fork_session(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
    worktree: Option<bool>,
) -> HostResult<state::ForkOut> {
    state
        .fork_session(&session_id, &message_id, worktree.unwrap_or(false))
        .await
}

/// 分叉确认框要的预览。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn fork_preview(
    state: State<'_, AppState>,
    session_id: String,
    message_id: String,
) -> HostResult<state::ForkPreviewOut> {
    state.fork_preview(&session_id, &message_id).await
}

/// worktree 会话删之前的状态（有没有没提交的、没合并的）。不是 worktree 会话回 null。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn worktree_status(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<Option<worktree::Status>> {
    state.worktree_status(&session_id).await
}

/// 没有对应会话的 worktree。只列，不删。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn orphan_worktrees(state: State<'_, AppState>) -> HostResult<Vec<worktree::Orphan>> {
    Ok(state.orphan_worktrees().await)
}

/// 删掉一个没有对应会话的 worktree。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn discard_orphan_worktree(state: State<'_, AppState>, path: String) -> HostResult<()> {
    state.discard_orphan_worktree(&path).await
}

/// 可用的斜杠命令（内置 + 项目 + 全局 + 插件）。`root` 为 null 时不列项目级。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn slash_commands(
    state: State<'_, AppState>,
    root: Option<String>,
) -> HostResult<Vec<slash::SlashCommand>> {
    let plugins = state.loaded_plugins().await;
    Ok(slash::discover(
        root.as_ref().map(std::path::Path::new),
        &plugins,
    ))
}

/// 配置里的 hooks 清单（含解析失败的文件、插件带的）。给设置页看。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn hooks_list(
    state: State<'_, AppState>,
    root: Option<String>,
) -> HostResult<Vec<hooks::HookInfo>> {
    let plugins = state.loaded_plugins().await;
    Ok(hooks::list(
        root.as_ref().map(std::path::Path::new),
        &plugins,
    ))
}

fn global_agents_path() -> std::path::PathBuf {
    crate::config::config_path()
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("AGENTS.md")
}

/// 全局约定（`<配置目录>/riot/AGENTS.md`）：跨项目的偏好，用户自己写。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalAgents {
    path: String,
    content: String,
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn global_agents_read() -> GlobalAgents {
    let p = global_agents_path();
    // 豁免理由：宿主层，读写 Riot 自己的配置目录。
    #[allow(clippy::disallowed_methods)]
    let content = std::fs::read_to_string(&p).unwrap_or_default();
    GlobalAgents {
        path: p.display().to_string(),
        content,
    }
}

/// 保存全局约定。空内容 = 删掉文件（等于没有）。下一个新会话起生效。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn global_agents_write(content: String) -> HostResult<()> {
    let p = global_agents_path();
    // 豁免理由同上。
    #[allow(clippy::disallowed_methods)]
    let r = if content.trim().is_empty() {
        match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        p.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&p, content))
    };
    r.map_err(|e| ui_error!("host.memory.failed"; e).into())
}

/// 命令行工具 `riot` 装没装、在不在 PATH 上。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn cli_status() -> cli_install::CliStatus {
    cli_install::status()
}

/// 装上 `riot` 命令行入口（见 [`cli_install`]）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn cli_install() -> HostResult<cli_install::CliStatus> {
    cli_install::install().map_err(|e| ui_error!("host.cli.installFailed"; e).into())
}

/// 最近一次崩溃记录（本地 crash.log 的最后一条）。「反馈问题」用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn crash_latest() -> Option<String> {
    crash_log::latest()
}

/// 设置页「运行环境」：git、gh、node 和各语言服务器能不能用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn toolchain_check(root: Option<String>) -> Vec<crate::toolchain::ToolCheck> {
    crate::toolchain::check(root.as_deref().map(std::path::Path::new)).await
}

/// 项目信任状态：信没信任、项目里带了哪些要信任才加载的配置。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTrust {
    trusted: bool,
    items: Vec<riot_config::trust::ProjectConfigItem>,
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn project_trust_status(root: String) -> HostResult<ProjectTrust> {
    let root = std::path::Path::new(&root);
    Ok(ProjectTrust {
        trusted: riot_config::trust::is_trusted(root),
        items: riot_config::trust::project_config(root),
    })
}

/// 用户在提示条上点了「信任」（或在设置里取消）。下一轮起生效 —— hooks、
/// 技能、命令都是每轮现读的。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn project_trust_set(root: String, trusted: bool) -> HostResult<()> {
    riot_config::trust::set_trusted(std::path::Path::new(&root), trusted)
        .map_err(|e| ui_error!("host.trust.failed"; e).into())
}

/// 设置页「记忆」：所有有记忆的项目，外加当前项目（即使还没有记忆）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryOverview {
    /// 当前会话项目对应的 key；没有活跃会话时为 None。
    current_key: Option<String>,
    projects: Vec<riot_config::auto_memory::ProjectMemoryView>,
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn memory_list(root: Option<String>) -> HostResult<MemoryOverview> {
    use riot_config::auto_memory as am;
    let current_key = root.as_deref().map(|r| am::project_key(std::path::Path::new(r)));
    let mut projects = am::list_projects();
    if let Some(key) = &current_key
        && !projects.iter().any(|p| &p.key == key)
        && let Some(mut v) = am::project_view(key)
    {
        v.root = v.root.or(root);
        projects.insert(0, v);
    }
    Ok(MemoryOverview {
        current_key,
        projects,
    })
}

/// 新建或改写一条记忆。`root` 是当前项目根（补 project.json 用）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn memory_save(
    root: Option<String>,
    key: String,
    name: String,
    kind: String,
    description: String,
    body: String,
) -> HostResult<()> {
    riot_config::auto_memory::save_from_ui(
        &key,
        root.as_deref().map(std::path::Path::new),
        &name,
        &kind,
        &description,
        &body,
    )
    .map_err(|e| ui_error!("host.memory.failed"; e).into())
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn memory_delete(key: String, name: String) -> HostResult<()> {
    riot_config::auto_memory::delete_from_ui(&key, &name)
        .map_err(|e| ui_error!("host.memory.failed"; e).into())
}

/// 展开一条自定义命令：`/name args` → 发给模型的 prompt。
/// null = 没这条命令，或它是内置命令（前端按 name 执行）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn slash_expand(
    state: State<'_, AppState>,
    session_id: String,
    name: String,
    args: String,
) -> HostResult<Option<String>> {
    state.slash_expand(&session_id, &name, &args).await
}

/// `@` 补全菜单的文件搜索：返回项目内相对路径。`limit` 不传用菜单的
/// 默认条数；文件树的筛选框传大一些的值。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn search_files(
    state: State<'_, AppState>,
    session_id: String,
    query: String,
    limit: Option<usize>,
) -> HostResult<Vec<String>> {
    state.search_files(&session_id, &query, limit).await
}

/// 文件树的一层目录：`rel` 是相对会话根的路径（`/` 分隔），空串即根。
/// 边界与截断规则见 [`tree`] 的模块文档。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn list_dir(
    state: State<'_, AppState>,
    session_id: String,
    rel: String,
) -> HostResult<tree::DirListing> {
    state.list_dir(&session_id, &rel).await
}

/// 定时任务清单（管理面板）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_list(
    state: State<'_, AppState>,
) -> HostResult<Vec<riot_protocol::ScheduledTask>> {
    Ok(state.schedule_list().await)
}

/// 表单手动创建一个定时任务。模型那条路不走这里（内核经反向 RPC 调
/// `schedule_create`，发起会话是上下文）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_create(
    state: State<'_, AppState>,
    draft: riot_protocol::ScheduleDraft,
) -> HostResult<riot_protocol::ScheduledTask> {
    Ok(state.schedule_create_manual(draft).await?)
}

/// 暂停 / 恢复一个定时任务。返回更新后的任务。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> HostResult<riot_protocol::ScheduledTask> {
    Ok(state.schedule_set_enabled(&id, enabled).await?)
}

/// 编辑一个定时任务（详情面板的保存）。返回更新后的任务。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_update(
    state: State<'_, AppState>,
    id: String,
    patch: riot_protocol::SchedulePatch,
) -> HostResult<riot_protocol::ScheduledTask> {
    Ok(state.schedule_update(&id, patch).await?)
}

/// 删除一个定时任务。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_delete(state: State<'_, AppState>, id: String) -> HostResult<()> {
    Ok(state.schedule_delete(&id).await?)
}

/// 立即跑一次（「立即运行」按钮和错过补跑共用）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_run_now(state: State<'_, AppState>, id: String) -> HostResult<()> {
    Ok(state.schedule_run_now(&id).await?)
}

/// 启动时发现的错过运行清单。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_missed(state: State<'_, AppState>) -> HostResult<Vec<riot_protocol::MissedRun>> {
    Ok(state.schedule_missed().await)
}

/// 用户看过错过提示了，清掉别再弹。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn schedule_ack_missed(state: State<'_, AppState>) -> HostResult<()> {
    state.schedule_ack_missed().await;
    Ok(())
}

/// 排队面板：当前排着的插话清单。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn queue_list(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<Vec<riot_protocol::QueuedSummary>> {
    state.queue_list(&session_id).await
}

/// 删掉一条排队插话。false = 条目已经不在（被注入或早被删了）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn queue_remove(
    state: State<'_, AppState>,
    session_id: String,
    entry_id: String,
) -> HostResult<bool> {
    state.queue_remove(&session_id, &entry_id).await
}

/// 撤回一条排队插话，还给前端原始输入（放回输入框编辑）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn queue_take(
    state: State<'_, AppState>,
    session_id: String,
    entry_id: String,
) -> HostResult<Option<riot_protocol::TurnInput>> {
    state.queue_take(&session_id, &entry_id).await
}

/// 停掉一个后台子 agent（面板上的停止键）。false = 没这个任务或它已结束。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn task_cancel(
    state: State<'_, AppState>,
    session_id: String,
    agent_id: String,
) -> HostResult<bool> {
    state.task_cancel(&session_id, &agent_id).await
}

/// 一个子 agent 的会话（右侧抽屉的只读视图）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn task_history(
    state: State<'_, AppState>,
    session_id: String,
    agent_id: String,
) -> HostResult<state::TaskHistoryOut> {
    state.task_history(&session_id, &agent_id).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn interrupt(state: State<'_, AppState>, session_id: String) -> HostResult<bool> {
    state.interrupt(&session_id).await
}

/// 本会话改了哪些文件、哪些行。只含经 Edit / Write 落下的改动 ——
/// 用户自己在编辑器里的改动不算，那正是这个视图和 `git diff` 的区别。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn session_changes(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<Vec<riot_protocol::FileChange>> {
    state.changes(&session_id).await
}

/// 回答里的补丁块「应用到文件」/「撤销」（见 patch_apply）。路径限定在
/// 会话的项目根下，整份补丁对得上才动文件。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn apply_patch(
    state: State<'_, AppState>,
    session_id: String,
    patch: String,
    reverse: bool,
) -> HostResult<patch_apply::PatchOutcome> {
    let root = state.project_root(&session_id).await?;
    Ok(tokio::task::spawn_blocking(move || patch_apply::apply(&root, &patch, reverse))
        .await
        .unwrap_or_else(|e| patch_apply::PatchOutcome::Failed { reason: e.to_string() }))
}

/// 回答里组件的 `riot.fetch`：代组件 GET 一个公网地址（见 widget_fetch）。
/// 组件的域名同意、频率限制在前端。`app` 是发起请求的应用（对话里的组件
/// 没有）：应用能访问哪些域名由这里把关，请求记进它的活动记录。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn widget_fetch(
    state: State<'_, AppState>,
    url: String,
    headers: Option<serde_json::Map<String, serde_json::Value>>,
    app: Option<String>,
) -> HostResult<widget_fetch::FetchOutcome> {
    let host = reqwest::Url::parse(&url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default();
    // 应用只能访问：清单里声明了的域名，而且这台电脑信任这个应用、用户没在
    // 权限页把这一项关掉（docs/APPS_PRODUCT.md §10.1）。界面那头也按同样的规则
    // 判断，这里再挡一次 —— 界面的判断错了、或者有人绕过界面直接调，都发不出去。
    let mut app_hosts: Option<(Vec<String>, Vec<String>)> = None;
    if let Some(id) = &app {
        let (id, root, h) = (id.clone(), state.apps_dir(), host.clone());
        let (declared, gate, allowed, all) = tokio::task::spawn_blocking(move || {
            apps::manifest(&root, &id).map(|m| {
                let domains = apps::declared_domains(&m.permissions);
                let consent = apps::consent_of(&root, &id);
                let declared = domains.contains(&h);
                // 跳转也只许落在声明过、而且用户没在权限页关掉的域名上
                // （见 widget_fetch::fetch）。
                let allowed: Vec<String> = domains
                    .iter()
                    .filter(|d| matches!(app_perms::gate(&consent, &format!("network:{d}")), app_perms::Gate::Ok))
                    .cloned()
                    .collect();
                (declared, app_perms::gate(&consent, &format!("network:{h}")), allowed, domains)
            })
        })
        .await
        .map_err(|e| ui_error!("host.apps.failed"; e))??;
        app_hosts = Some((allowed, all));
        if !declared {
            return Err(ui_error!("host.apps.undeclaredDomain", host = host).into());
        }
        match gate {
            app_perms::Gate::Ok => {}
            app_perms::Gate::Untrusted => return Err(ui_error!("host.apps.untrusted").into()),
            app_perms::Gate::Off => return Err(ui_error!("host.apps.permissionOff", host = host).into()),
        }
    }
    let scope = app_hosts.as_ref().map(|(allowed, declared)| widget_fetch::AppHosts { allowed, declared });
    let out = widget_fetch::fetch(&url, &headers.unwrap_or_default(), scope).await;
    if let Some(app) = app {
        let detail = match &out {
            widget_fetch::FetchOutcome::Ok { code, .. } => code.to_string(),
            widget_fetch::FetchOutcome::Failed { .. } => "failed".to_owned(),
            widget_fetch::FetchOutcome::NeedsDomain { host } => format!("redirect {host}: asking"),
        };
        let root = state.apps_dir();
        let _ = tokio::task::spawn_blocking(move || app_perms::record(&root, &app, "network", &host, &detail)).await;
    }
    Ok(out)
}

// ── 应用（见 apps.rs）──────────────────────────────────

/// 应用相关命令共用：在阻塞线程里跑文件操作。
async fn apps_blocking<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&std::path::Path) -> Result<T, UiError> + Send + 'static,
) -> HostResult<T> {
    let root = state.apps_dir();
    Ok(tokio::task::spawn_blocking(move || f(&root))
        .await
        .map_err(|e| ui_error!("host.apps.failed"; e))??)
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn apps_list(state: State<'_, AppState>) -> HostResult<Vec<apps::AppInfo>> {
    apps_blocking(&state, |r| Ok(apps::list(r))).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_create(
    state: State<'_, AppState>,
    name: String,
    description: String,
    source: String,
    domains: Vec<String>,
    origin: String,
) -> HostResult<apps::AppInfo> {
    apps_blocking(&state, move |r| apps::create(r, &name, &description, &source, domains, &origin)).await
}

/// 应用的信息和当前源码。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_get(state: State<'_, AppState>, id: String) -> HostResult<(apps::AppInfo, String)> {
    apps_blocking(&state, move |r| apps::get(r, &id)).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_update(
    state: State<'_, AppState>,
    id: String,
    name: Option<String>,
    description: Option<String>,
) -> HostResult<apps::AppInfo> {
    apps_blocking(&state, move |r| apps::update(r, &id, name, description)).await
}

/// 确认页的「信任并打开」：这台电脑从此信任这个应用，清单里声明的权限生效。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_trust(state: State<'_, AppState>, id: String) -> HostResult<apps::AppInfo> {
    apps_blocking(&state, move |r| apps::trust(r, &id)).await
}

/// 用户打开了这个应用（应用库按最近用过排）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_opened(state: State<'_, AppState>, id: String) -> HostResult<()> {
    apps_blocking(&state, move |r| apps::opened(r, &id)).await
}

/// 某个会话改过哪些应用（对话里每一轮末尾的应用更新条）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_updates(state: State<'_, AppState>, session_id: String) -> HostResult<Vec<apps::AppUpdate>> {
    apps_blocking(&state, move |r| Ok(apps::updates(r, &session_id))).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_delete(state: State<'_, AppState>, id: String) -> HostResult<()> {
    state.app_host().stop(&id).await;
    state.app_host().menubar_clear(&id, None);
    apps_blocking(&state, move |r| apps::delete(r, &id)).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_storage_get(state: State<'_, AppState>, id: String) -> HostResult<serde_json::Value> {
    apps_blocking(&state, move |r| apps::storage_get(r, &id)).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_storage_set(
    state: State<'_, AppState>,
    id: String,
    key: String,
    value: serde_json::Value,
) -> HostResult<()> {
    apps_blocking(&state, move |r| apps::storage_set(r, &id, &key, value)).await
}

/// 把没记录的改动收进一版（点「修改」前）。一轮里的改动由宿主在轮次结束时存。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_snapshot(state: State<'_, AppState>, id: String) -> HostResult<bool> {
    apps_blocking(&state, move |r| apps::snapshot(r, &id)).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_versions(state: State<'_, AppState>, id: String) -> HostResult<Vec<apps::AppVersion>> {
    apps_blocking(&state, move |r| apps::versions(r, &id)).await
}

/// 给这个应用以前的版本补名字（版本页打开时调）。
///
/// 立刻返回，起名在后台做：每个版本问一次模型，起好一个广播一次
/// `apps_changed`，版本页跟着刷新。一次最多补 [`VERSION_NAMES_PER_VISIT`]
/// 个（新的先补）—— 版本页一打开就为几十个旧版本各发一次请求，花的是用户的
/// 额度；下次再打开接着补剩下的。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_versions_name(state: State<'_, AppState>, id: String) -> HostResult<()> {
    apps::check_id(&id)?;
    let state = (*state).clone();
    crate::ipc::spawn(async move {
        state.name_app_versions(&id, None, None, VERSION_NAMES_PER_VISIT).await;
    });
    Ok(())
}

/// 打开一次版本页最多给多少个旧版本补名字。
const VERSION_NAMES_PER_VISIT: usize = 20;

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_restore(
    state: State<'_, AppState>,
    id: String,
    version: String,
) -> HostResult<apps::AppInfo> {
    let app_id = id.clone();
    let info = apps_blocking(&state, move |r| apps::restore(r, &id, &version)).await?;
    let mode = state.config().await.sandbox;
    state.app_host().restart_if_running(&state.apps_dir(), &app_id, mode).await;
    Ok(info)
}

/// 应用界面地址里的令牌（见 app_host 模块头）。前端拼成
/// `riot-widget://localhost/app/<id>/<令牌>/`。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_frame_token(state: State<'_, AppState>, id: String) -> HostResult<String> {
    Ok(state.app_host().token(&id)?)
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_server_status(state: State<'_, AppState>, id: String) -> HostResult<app_host::ServerInfo> {
    Ok(state.app_host().status(&state.apps_dir(), &id).await?)
}

/// 界面打开时调：应用已信任、后台服务没被关掉就起（在跑就不动），否则只回状态。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_server_start(state: State<'_, AppState>, id: String) -> HostResult<app_host::ServerInfo> {
    let mode = state.config().await.sandbox;
    Ok(state.app_host().start(&state.apps_dir(), &id, mode).await?)
}

/// 后台服务在这台电脑上实际能做什么（看当前的命令隔离设置和平台）。确认页、
/// 权限页如实写给用户看。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_server_scope(state: State<'_, AppState>) -> HostResult<app_host::ServerScope> {
    Ok(app_host::server_scope(state.config().await.sandbox))
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_server_stop(state: State<'_, AppState>, id: String) -> HostResult<app_host::ServerInfo> {
    // 用户亲手停的：常驻的也不再自动拉起，直到他自己再启动。
    state.app_host().stop_by_user(&id).await;
    let (root, app) = (state.apps_dir(), id.clone());
    let _ = tokio::task::spawn_blocking(move || app_perms::record(&root, &app, "server", "", "stop")).await;
    Ok(state.app_host().status(&state.apps_dir(), &id).await?)
}

/// 详情页「权限」、确认页：声明的每一项和它在这台电脑上的状态（见 app_perms）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_permissions(state: State<'_, AppState>, id: String) -> HostResult<Vec<app_perms::PermissionItem>> {
    apps_blocking(&state, move |r| app_perms::of(r, &id)).await
}

/// 权限页上开 / 关一项。关了后台服务的就把它停掉。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_permission_set(
    state: State<'_, AppState>,
    id: String,
    key: String,
    on: bool,
) -> HostResult<Vec<app_perms::PermissionItem>> {
    if key == "server" && !on {
        state.app_host().stop(&id).await;
    }
    if key == "menubar" && !on {
        state.app_host().menubar_clear(&id, None);
    }
    apps_blocking(&state, move |r| {
        app_perms::set(r, &id, &key, on)?;
        app_perms::of(r, &id)
    })
    .await
}

/// 应用的请求跳转到了清单没声明的域名，用户点了「允许」：记进清单（见
/// apps::allow_domain），界面随后重发。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_allow_domain(state: State<'_, AppState>, id: String, host: String) -> HostResult<()> {
    apps_blocking(&state, move |r| apps::allow_domain(r, &id, &host)).await
}

/// 已信任的应用，权限声明和用户上次知道的不一样了（在对话之外被改的）。
/// 运行页据此在应用上方告知一次。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_perm_news(state: State<'_, AppState>, id: String) -> HostResult<app_perms::PermChanges> {
    apps_blocking(&state, move |r| app_perms::news(r, &id)).await
}

/// 用户看到了权限的变化（点了「知道了」）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_perm_ack(state: State<'_, AppState>, id: String) -> HostResult<()> {
    apps_blocking(&state, move |r| app_perms::ack(r, &id)).await
}

/// 详情页「日志 → 活动记录」：最近的越界访问，新的在前。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_activity(
    state: State<'_, AppState>,
    id: String,
    offset: Option<usize>,
    limit: Option<usize>,
) -> HostResult<app_perms::ActivityPage> {
    let (offset, limit) = (offset.unwrap_or(0), limit.unwrap_or(50).min(500));
    apps_blocking(&state, move |r| app_perms::activity(r, &id, offset, limit)).await
}

/// 详情页「日志 → 服务端输出」的一页（1 是最新的）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_server_log(
    state: State<'_, AppState>,
    id: String,
    page: Option<usize>,
    per_page: Option<usize>,
) -> HostResult<app_host::LogPage> {
    let (page, per_page) = (page.unwrap_or(1), per_page.unwrap_or(300).min(2000));
    apps_blocking(&state, move |r| app_host::AppHost::log_page(r, &id, page, per_page)).await
}

/// 清除日志：`which` 是 `activity`（活动记录）或 `server`（服务端输出）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_log_clear(state: State<'_, AppState>, id: String, which: String) -> HostResult<()> {
    apps_blocking(&state, move |r| match which.as_str() {
        "activity" => app_perms::activity_clear(r, &id),
        _ => app_host::AppHost::log_clear(r, &id),
    })
    .await
}

/// 卡片封面（清单里声明的图片，作 data: 网址）。没有是 null，前端画占位图。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_cover(state: State<'_, AppState>, id: String) -> HostResult<Option<String>> {
    apps_blocking(&state, move |r| app_perms::cover(r, &id)).await
}

/// 详情页「数据」：应用包、版本历史、本机数据各占多少。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_usage(state: State<'_, AppState>, id: String) -> HostResult<app_perms::Usage> {
    apps_blocking(&state, move |r| app_perms::usage(r, &id)).await
}

/// 清空 riot.storage。
/// 换封面（`data` 是图片的 base64，带不带 `data:…;base64,` 前缀都行）或
/// 移除封面（`null`）。图片由界面选好、缩好再传过来 —— 桌面版和网页版同一条路。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_cover_set(state: State<'_, AppState>, id: String, data: Option<String>) -> HostResult<apps::AppInfo> {
    use base64::Engine as _;
    let image = match data {
        None => None,
        Some(d) => {
            let b64 = d.split_once("base64,").map_or(d.as_str(), |(_, rest)| rest);
            // 先按长度挡：别把一个几百兆的字符串解出来再说太大。
            if b64.len() as u64 > app_perms::COVER_MAX / 3 * 4 + 8 {
                return Err(ui_error!("host.apps.coverTooBig", mb = app_perms::COVER_MAX / 1024 / 1024).into());
            }
            Some(
                base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .map_err(|_| ui_error!("host.apps.coverBad"))?,
            )
        }
    };
    apps_blocking(&state, move |r| apps::set_cover(r, &id, image)).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_storage_clear(state: State<'_, AppState>, id: String) -> HostResult<()> {
    apps_blocking(&state, move |r| apps::storage_clear(r, &id)).await
}

/// 服务端正在跑的应用（卡片角标）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_running(state: State<'_, AppState>) -> HostResult<Vec<String>> {
    Ok(state.app_host().running().await)
}

/// 应用界面里的 `riot.ai.complete`：Riot 替应用调模型，把回答给它（见 app_ai）。
/// 声明、信任、开关在宿主这里判；次数和大小不设上限。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_ai_complete(state: State<'_, AppState>, id: String, request: app_ai::Request) -> HostResult<String> {
    state.app_complete(&id, request).await
}

/// 应用界面要用一项"整项开关"的能力，真正动手的是界面自己：发系统通知
/// （`riot.notify`）、网页版的文件选择（`riot.files`）。界面动手之前先来这里问
/// 一声 —— 清单声明了没有、这台电脑信不信这个应用、用户关没关这一项由宿主
/// 说了算，用了也由宿主记进活动记录。`target` 是给活动记录看的对象（通知的
/// 标题、文件名）。
///
/// 模型调用不走这里（`app_ai_complete`，宿主自己发请求）；桌面版读写文件也
/// 不走（`app_file_read` / `app_file_write`，宿主自己落盘）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_use(
    state: State<'_, AppState>,
    id: String,
    key: String,
    target: Option<String>,
    detail: Option<String>,
) -> HostResult<()> {
    let detail = match (key.as_str(), detail.as_deref()) {
        ("notifications", _) => "sent",
        ("files", Some("save")) => "save",
        ("files", _) => "open",
        _ => return Err(ui_error!("host.apps.badPermission", key = key).into()),
    };
    let target: String = target.unwrap_or_default().chars().take(120).collect();
    let app = id.clone();
    apps_blocking(&state, move |r| {
        app_perms::check_use(r, &id, &key)?;
        if key == "notifications" {
            app_perms::notify_slot(&id)?;
        }
        app_perms::record(r, &id, &key, &target, detail);
        Ok(())
    })
    .await
    .inspect_err(|e| tracing::debug!(app = %app, error = %e, "应用用不了这项能力"))
}

/// 应用界面里的 `riot.menubar.set` / `.clear`：在系统菜单栏（Windows 是托盘）
/// 放一项、换一项，`title` 是 null 或空就收走（见 app_host 的「菜单栏」）。
/// 界面卸载时前端也调一次收走。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn app_menubar_set(
    state: State<'_, AppState>,
    id: String,
    title: Option<String>,
    tooltip: Option<String>,
) -> HostResult<()> {
    apps::check_id(&id)?;
    state.app_menubar_set(&id, title, tooltip, app_host::MenuSource::Ui).await
}

/// `riot.files.open`：读用户在系统对话框里选中的文件（见 app_files）。
///
/// 只有桌面版有：路径是对话框给的、宿主机上的；远程分发表里明着拒（理由见
/// app_files 的 `[约束]`）。网页版的文件选择在浏览器里完成，不经宿主。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn app_file_read(state: State<'_, AppState>, id: String, path: String) -> HostResult<ipc::Response> {
    let bytes = apps_blocking(&state, move |r| app_files::read(r, &id, std::path::Path::new(&path))).await?;
    Ok(ipc::Response::new(bytes))
}

/// `riot.files.save`：把应用给的内容（base64）写到用户在保存对话框里选的位置。
/// 只有桌面版有，理由同 [`app_file_read`]。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn app_file_write(state: State<'_, AppState>, id: String, path: String, data: String) -> HostResult<()> {
    use base64::Engine as _;
    // 先按长度挡：别把一个几百兆的字符串解出来再说太大。
    if data.len() as u64 > app_files::MAX_BYTES / 3 * 4 + 8 {
        return Err(ui_error!("host.apps.fileTooBig", mb = app_files::MAX_BYTES / (1024 * 1024)).into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|e| ui_error!("host.apps.fileBadTarget"; e))?;
    apps_blocking(&state, move |r| app_files::write(r, &id, std::path::Path::new(&path), &bytes)).await
}

/// 导出成 zip（只有跟踪的文件，见 apps::export）。`path` 是保存对话框选的位置。
///
/// 只有桌面版有：路径是宿主那台机器上的，远程分发表里明着拒（理由同
/// `open_local_path`）。不带 desktop 编译时没有人调它。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn app_export(state: State<'_, AppState>, id: String, path: String) -> HostResult<()> {
    apps_blocking(&state, move |r| apps::export(r, &id, std::path::Path::new(&path))).await
}

/// 从导出的 zip 建一个新应用。只有桌面版有，理由同 [`app_export`]。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn app_import(state: State<'_, AppState>, path: String) -> HostResult<apps::AppInfo> {
    apps_blocking(&state, move |r| apps::import(r, std::path::Path::new(&path))).await
}

/// 工作区相对所选基线的差异（侧边抽屉的 Git 面板）。
/// `base` 空 = 当前分支 / HEAD。只换对比对象，不 checkout。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn session_git_changes(
    state: State<'_, AppState>,
    session_id: String,
    base: Option<String>,
) -> HostResult<riot_protocol::GitChanges> {
    state.git_changes(&session_id, base.as_deref()).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn respond_permission(
    state: State<'_, AppState>,
    session_id: String,
    ask_id: String,
    response: riot_protocol::permission::PermissionResponse,
) -> HostResult<()> {
    state
        .respond_permission(&session_id, &ask_id, response)
        .await
}

/// 换这个会话的权限档（动手之前问不问）。不动"在不在规划"。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_permission_mode(
    state: State<'_, AppState>,
    session_id: String,
    mode: riot_protocol::permission::PermissionMode,
) -> HostResult<()> {
    state.set_mode(&session_id, mode).await
}

/// 进 / 出规划模式。不动权限档 —— 两个维度各有各的命令。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_planning(state: State<'_, AppState>, session_id: String, planning: bool) -> HostResult<()> {
    state.set_planning(&session_id, planning).await
}

/// 本会话已授权的渗透 scope（host 列表），给前端管理面板看。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_scope_list(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<Vec<String>> {
    state.scope_hosts(&session_id).await
}

/// 撤销一个渗透 scope 授权。之后对该目标的侵入性动作会重新要求授权。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_scope_revoke(
    state: State<'_, AppState>,
    session_id: String,
    host: String,
) -> HostResult<()> {
    state.revoke_scope(&session_id, &host).await
}

/// 会话级采样覆盖。空字段继承 provider 的设置；下一轮生效。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_sampling(
    state: State<'_, AppState>,
    session_id: String,
    sampling: config::Sampling,
) -> HostResult<()> {
    state.set_sampling(&session_id, sampling).await
}

/// 探测会话根目录下的常见虚拟环境（.venv / venv）。
///
/// 系统的目录选择框默认隐藏点开头的目录，用户看不到 `.venv` ——
/// 探测出来给前端做一键填入。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn detect_venvs(state: State<'_, AppState>, session_id: String) -> HostResult<Vec<String>> {
    state.detect_venvs(&session_id).await
}

/// 会话的 Python 虚拟环境。空字符串清除；宿主会验证目录像不像一个 venv。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_python_venv(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> HostResult<()> {
    state.set_python_venv(&session_id, &path).await
}

/// 会话级追加的系统提示词。空字符串清除；下一轮生效。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_system_prompt(
    state: State<'_, AppState>,
    session_id: String,
    prompt: String,
) -> HostResult<()> {
    state.set_system_prompt(&session_id, &prompt).await
}

/// 会话级思考策略（默认 High）；下一轮生效。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_thinking(
    state: State<'_, AppState>,
    session_id: String,
    thinking: riot_protocol::ThinkingPolicy,
) -> HostResult<()> {
    state.set_thinking(&session_id, thinking).await
}

/// 这个会话用的服务方 / 模型。下一轮生效。只改这一个会话。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_model(
    state: State<'_, AppState>,
    session_id: String,
    provider: String,
    model: String,
) -> HostResult<()> {
    state.set_session_model(&session_id, provider, model).await
}

/// 会话的多任务模式开关。下一轮生效。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_session_multitask(
    state: State<'_, AppState>,
    session_id: String,
    on: bool,
) -> HostResult<()> {
    state.set_multitask(&session_id, on).await
}

/// 界面按钮（转到后台 / 并行构建）→ 塞给当前轮的一条带外提醒。
/// false = 此刻没有轮在跑。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn turn_nudge(
    state: State<'_, AppState>,
    session_id: String,
    nudge: riot_protocol::Nudge,
) -> HostResult<bool> {
    state.nudge(&session_id, nudge).await
}

/// 当前模型配置与"密钥在不在、从哪来"。
///
/// `[约束]` 只回 `has_api_key` / `key_source`，不回 key 本身。前端不需要它，
/// 而一旦返回过，它就会出现在 devtools、日志和错误上报里。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn get_config(state: State<'_, AppState>) -> HostResult<config::ConfigStatus> {
    Ok(config::ConfigStatus::of(state.config().await))
}

/// 这台机器上 OS 级隔离**现在**能不能用。
///
/// 配置里那个「命令隔离」开关只是意图。Windows 上没跑过提权安装时，
/// 每轮激活都会静默失败、命令照常裸跑（决策链退回逐条询问，方向安全），
/// 而界面上看不出任何区别 —— 用户以为开着隔离，还得多点一堆确认框却不
/// 知道为什么。设置页要能把这两者分开显示，就得先能查到真实状态。
///
/// 只查不改，随时可调。
///
/// `[约束]` 走 `spawn_blocking`：Linux 上这一查是真跑一次 bwrap（同步等，
/// 带上限），不能占着 tokio 的工作线程。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn sandbox_status() -> riot_runtime::SandboxStatus {
    tokio::task::spawn_blocking(riot_runtime::sandbox::status)
        .await
        .unwrap_or_else(|e| riot_runtime::SandboxStatus {
            implemented: true,
            ready: false,
            network_isolation: false,
            blocker: Some(riot_runtime::SandboxBlocker::Broken {
                error: format!("sandbox probe panicked: {e}"),
            }),
        })
}

/// 跑那次一次性的提权安装。**Windows 上会弹两次 UAC。**
///
/// `[约束]` 走 `spawn_blocking`。这个调用里等的是**用户去点系统对话框**，
/// 时长完全不可控；占着 tokio 的工作线程会把别的命令一起拖住。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn sandbox_install() -> HostResult<()> {
    tokio::task::spawn_blocking(riot_runtime::sandbox::install)
        .await
        .map_err(|e| ui_error!("host.sandbox.installFailed"; e))?
        .map_err(|e| ui_error!("host.sandbox.installFailed"; e))?;
    Ok(())
}

/// 卸载命令隔离（删掉沙箱专用账户与凭证）。**Windows 上会弹一次 UAC。**
///
/// `[约束]` 和安装同一条：走 `spawn_blocking`，等的是用户点系统对话框。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn sandbox_uninstall() -> HostResult<()> {
    tokio::task::spawn_blocking(riot_runtime::sandbox::uninstall)
        .await
        .map_err(|e| ui_error!("host.sandbox.uninstallFailed"; e))?
        .map_err(|e| ui_error!("host.sandbox.uninstallFailed"; e))?;
    Ok(())
}

/// 和 `tauri.conf.json` 的 version 同一份，设置 → 关于用来显示。
#[cfg(feature = "desktop")]
#[tauri::command]
fn app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

/// 把原生窗口的外观（侧栏材质、标题栏、NSApp 外观）切到界面正在用的那一档。
/// 前端 `src/theme.ts` 启动时和用户切换时各调一次；`system` 是解除钉死，
/// 让 webview 的 `prefers-color-scheme` 回到真实系统设置（见 vibrancy 模块）。
///
/// 顺手记下来：下次启动建窗后 setup 直接按它钉，不用等前端起来再翻一次。
///
/// 回给页面的是材质有没有真的铺上：没有的话页面得把侧栏画成不透明，否则
/// 透明像素在旧 Windows 上按预乘 RGB 合成，浅色主题的侧栏是一块深灰（见
/// vibrancy 模块说明）。真正改外观的那段由 `vibrancy::apply` 送到主线程执行
/// （AppKit 只认主线程），结果从那边异步回来，所以这里要等。
///
/// 永远是 `Ok`：`Result` 只是 Tauri 对"借了 `State` 的 async 命令"的形状要求。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn set_appearance(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    theme: vibrancy::Appearance,
) -> HostResult<vibrancy::Applied> {
    let applied = vibrancy::apply(&app, &window, theme);
    vibrancy::remember(&state.appearance_path(), theme);
    // 主线程闭包没跑到（窗口正在销毁）就按版本推断兜底，别让页面等一个
    // 永远不来的答案。
    let backdrop = applied
        .await
        .unwrap_or_else(|_| vibrancy::backdrop_supported());
    Ok(vibrancy::Applied { backdrop })
}

/// 对照 GitHub 上最新正式 Release。没网、还没发过版都不该让调用方当成崩溃。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn check_update(app: tauri::AppHandle) -> HostResult<update::UpdateInfo> {
    crate::update::check(
        &app.package_info().version.to_string(),
        update::installable(),
    )
    .await
}

/// 在应用里下载新版本（验签后留在内存里），进度推给 `on_progress`。回新版本号。
/// 下完不会自己重启，等前端调 [`update_install`]。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn update_download(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    pending: State<'_, update::Pending>,
    on_progress: Channel<update::DownloadProgress>,
) -> HostResult<String> {
    // Windows 上安装器一起来本进程就 exit(0)，不经过 RunEvent::ExitRequested
    // （见 update::download 的说明）。平时退出做的那套清理挪到这个钩子里做，
    // 再补上 Tauri 自己的收尾（藏窗口、清托盘图标）。
    let exit_state = state.inner().clone();
    let exit_app = app.clone();
    let before_exit = move || {
        shutdown_blocking(&exit_state);
        exit_app.cleanup_before_exit();
    };
    update::download(&app, pending.inner(), before_exit, move |p| {
        // 前端不听了（设置页关了）下载也照常走完。
        let _ = on_progress.send(p);
    })
    .await
}

/// 把 [`update_download`] 下好的那份装上并重启。成功的话调用方等不到回值
/// 之后的事：macOS 上应用随即重启，Windows 上进程在安装器起来后直接退出。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn update_install(
    app: tauri::AppHandle,
    pending: State<'_, update::Pending>,
) -> HostResult<()> {
    update::install(&app, pending.inner()).await
}

/// 同步走完宿主的关闭序列（停应用的后台服务、让内核落盘会话并收掉子进程）。
///
/// `[约束]` 必须开新的 tokio runtime，不能复用 tauri::async_runtime。复用它在
/// Windows 上经常失败或被整个跳过（clash-verge-rev 的实践结论）。
///
/// 这条路是「尽力而为」：tauri dev 停止时对 cargo 发 SIGKILL、NSIS 安装器
/// 手动覆盖安装时用 TerminateProcess，两种情况下它根本不会跑。真正的保障是
/// supervisor 里的 Job Object / 进程组。
#[cfg(feature = "desktop")]
fn shutdown_blocking(state: &AppState) {
    let state = state.clone();
    std::thread::spawn(move || {
        // runtime 建不出来就没得清理了，但不能 panic:下面的 `join().ok()`
        // 会把它咽掉，外面看到的是"退出时什么都没发生"，而内核可能留下
        // 一棵孤儿进程树。
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt.block_on(state.shutdown()),
            Err(e) => tracing::error!(
                error = %e,
                "shutdown runtime failed to start; the kernel may leave orphan processes"
            ),
        }
    })
    .join()
    .ok();
}

/// 原生菜单的文案：托盘菜单（Windows / Linux）和应用菜单（macOS）。前端
/// 启动时和切语言时各调一次。
#[cfg(feature = "desktop")]
#[tauri::command]
fn native_labels(app: tauri::AppHandle, labels: std::collections::HashMap<String, String>) {
    main_tray::set_labels(&app, &labels);
    if cfg!(target_os = "macos") {
        app_menu::apply(&app, &labels);
    }
}

/// 发一条系统通知（后台跑完的任务、结束的定时任务）。文案由前端按界面语言给。
///
/// 不报错：通知发不出去只记日志，前端那边本来也没有可做的补救。走
/// `spawn_blocking`：Windows 上第一次要写图标文件和注册表，之后每条也有一次
/// 同步的 WinRT 调用。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn notify(app: tauri::AppHandle, title: String, body: String) {
    let done = tokio::task::spawn_blocking(move || notification::send(&app, &title, &body)).await;
    if let Err(e) = done {
        tracing::warn!(error = %e, "notification task panicked");
    }
}

#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_config(
    state: State<'_, AppState>,
    remote: State<'_, remote::Remote>,
    mut config: config::AppConfig,
) -> HostResult<config::ConfigStatus> {
    // 保存前校验：active 指向不存在的 provider 在这里报错，而不是
    // 等到发消息时才发现设置页写坏了配置。模型允许暂空（新 provider
    // 还没配模型的中间状态），resolve() 在发请求时拦。
    config.validate()?;
    // 内置域名不写进 config.json，设置页也看不到。
    config.web.searxng_url = config::normalize_searxng_url(&config.web.searxng_url);
    config::save(&config)?;
    state.set_config(config.clone()).await;
    // MCP 连接对齐新配置。reconcile 只 diff + 起连接任务，不等握手，
    // 不会拖慢保存按钮；进度由设置页轮询 mcp_status 看。
    state.reconcile_mcp().await;
    // 远程访问服务对齐新配置（开关、端口、绑定）。
    remote.apply(&config.remote).await;
    Ok(config::ConfigStatus::of(config))
}

/// 远程访问的运行状态：在不在听、地址、令牌、二维码。设置页用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn remote_status(
    state: State<'_, AppState>,
    remote: State<'_, remote::Remote>,
) -> HostResult<remote::RemoteStatus> {
    let cfg = state.config().await;
    Ok(remote.status(&cfg.remote).await)
}

/// 换一枚远程访问令牌。旧链接和旧二维码即刻作废，已经连着的不掉线。
///
/// `[约束]` 令牌不进日志 —— 这个函数体内不允许有 tracing 调用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn remote_rotate_token(remote: State<'_, remote::Remote>) -> HostResult<String> {
    remote.rotate_token().map_err(HostError::Config)
}

/// 给网页版的目录选择器翻宿主机的目录。桌面窗口用系统对话框，不走这里。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browse_dirs(path: Option<String>) -> HostResult<dir_browse::DirBrowse> {
    Ok(dir_browse::browse(path).await)
}

/// MCP 服务器的连接状态（设置页轮询它显示状态点和工具数）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn mcp_status(
    state: State<'_, AppState>,
) -> HostResult<Vec<riot_protocol::rpc::McpServerStatus>> {
    Ok(state.mcp_statuses().await)
}

/// 手动重连一个 MCP 服务器（设置页的「重连」按钮）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn mcp_restart(state: State<'_, AppState>, server_id: String) -> HostResult<()> {
    state.mcp_restart(&server_id).await
}

/// 当前可用的技能清单（含解析失败的，带原因）。
/// `root` 传当前会话的项目根；不传只列全局 + 插件 + 内置技能。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn skills_list(
    state: State<'_, AppState>,
    root: Option<String>,
) -> HostResult<Vec<skills::SkillInfo>> {
    let plugins = state.loaded_plugins().await;
    Ok(skills::list(
        root.as_deref().map(std::path::Path::new),
        &plugins,
    ))
}

/// 当前 MCP 服务器的标准 JSON（`{"mcpServers": {...}}`，生态通用格式）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn mcp_export_json(state: State<'_, AppState>) -> HostResult<String> {
    Ok(config::mcp_servers_to_json(
        &state.config().await.mcp_servers,
    ))
}

/// 用标准 JSON **整体替换** MCP 服务器配置。
///
/// 语义是替换不是追加：JSON 视图显示的就是全部，保存回来的也该是
/// 全部 —— 追加语义下删除一个服务器要去表单里点，两个视图就打架了。
/// 显示名不属于标准格式，按 id 从旧配置捡回来。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn mcp_import_json(
    state: State<'_, AppState>,
    raw: String,
) -> HostResult<config::ConfigStatus> {
    let mut servers = config::mcp_servers_from_json(&raw)?;
    let mut config = state.config().await;
    for s in &mut servers {
        if s.name.is_empty()
            && let Some(old) = config.mcp_servers.iter().find(|o| o.id == s.id)
        {
            s.name = old.name.clone();
        }
    }
    config.mcp_servers = servers;
    config.validate()?;
    config::save(&config)?;
    state.set_config(config.clone()).await;
    state.reconcile_mcp().await;
    Ok(config::ConfigStatus::of(config))
}

// ── 插件 ──────────────────────────────────────────────

/// 已登记的插件：装了什么、开没开、各带了什么、哪里坏了。设置页看。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_status(state: State<'_, AppState>) -> HostResult<Vec<plugins::PluginStatus>> {
    Ok(state.plugins_status().await)
}

/// 市场清单。`refresh` 强制重拉，否则有缓存用缓存。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_market(
    state: State<'_, AppState>,
    refresh: bool,
) -> HostResult<Vec<plugins::Marketplace>> {
    Ok(state.plugins_market(refresh).await)
}

/// 准备安装：取下来、读清单、给确认页一份预览。不改任何配置。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_prepare(
    state: State<'_, AppState>,
    source: plugins::SourceRequest,
) -> HostResult<plugins::PluginPreview> {
    state.plugins_prepare(source).await
}

/// 用户确认后真的装。进度通过 `on_progress` 推给前端。
///
/// 装完立刻接线，不要求重启：MCP 服务器现连，技能目录每轮重扫，PATH 注入
/// 每轮现装。让用户重启一次应用才能用刚装好的东西，是很容易被当成"没装上"的。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_commit(
    state: State<'_, AppState>,
    token: String,
    on_progress: Channel<plugins::PluginProgress>,
) -> HostResult<()> {
    let sink = on_progress.clone();
    let result = state
        .plugins_commit(&token, move |p| {
            // 前端不听了就没必要嚷嚷，但安装本身要继续走完。
            let _ = sink.send(p);
        })
        .await;
    if let Err(e) = &result {
        // 失败也要推一条终态。只靠命令的 Err 返回的话，进度条会永远停在
        // 最后一个百分比上，用户不知道是卡住了还是失败了。
        let _ = on_progress.send(plugins::PluginProgress::Failed { error: e.to_ui() });
    }
    result
}

/// 放弃一次准备好的安装（确认页点了取消）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_discard(state: State<'_, AppState>, token: String) -> HostResult<()> {
    state.plugins_discard(&token).await;
    Ok(())
}

/// 启停一个插件。关掉 = 它的技能、命令、hooks、MCP、PATH 全部摘下，目录留着。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> HostResult<()> {
    state.plugins_set_enabled(&id, enabled).await
}

/// 卸载一个插件，连带摘掉它带的 MCP 服务器。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_uninstall(state: State<'_, AppState>, id: String) -> HostResult<()> {
    state.plugins_uninstall(&id).await
}

/// 升级到来源里的最新版。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_update(
    state: State<'_, AppState>,
    id: String,
    on_progress: Channel<plugins::PluginProgress>,
) -> HostResult<()> {
    let sink = on_progress.clone();
    let result = state
        .plugins_update(&id, move |p| {
            let _ = sink.send(p);
        })
        .await;
    if let Err(e) = &result {
        let _ = on_progress.send(plugins::PluginProgress::Failed { error: e.to_ui() });
    }
    result
}

/// 整体替换市场列表。回保存后的配置，和 `set_config` 一样让设置页原地刷新。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn plugins_set_marketplaces(
    state: State<'_, AppState>,
    marketplaces: Vec<config::MarketplaceConfig>,
) -> HostResult<config::ConfigStatus> {
    state.plugins_set_marketplaces(marketplaces).await
}

/// 保存某个 provider 的 API key 到 auth.json（0600）。空字符串表示删除。
///
/// `[约束]` key 参数不能出现在任何日志或错误消息里 —— 这个函数体内
/// 不允许有 tracing 调用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn set_api_key(
    state: State<'_, AppState>,
    provider_id: String,
    key: String,
) -> HostResult<config::ConfigStatus> {
    let config = state.config().await;
    let p = config
        .provider(&provider_id)
        .ok_or_else(|| ui_error!("host.provider.notFound", id = &provider_id))?;
    config::save_key(&p.api_key_env, &key)?;
    Ok(config::ConfigStatus::of(config))
}

/// 设置 → 环境变量：名字和打码后的值。整值不出宿主。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn env_vars_list(state: State<'_, AppState>) -> HostResult<Vec<config::UserEnvEntry>> {
    Ok(state.user_env_names().await)
}

/// 写一个用户环境变量（空值 = 删除），回新的清单。设置页和对话里的
/// 表单（`RequestEnv`）都走这里 —— 值从前端直接进 auth.json，不经过
/// 内核的工具通道，所以不会进 transcript 和模型上下文。
///
/// `[约束]` 同 `set_api_key`：`value` 不能出现在任何日志或错误消息里，
/// 这个函数体内不允许有 tracing 调用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn env_var_set(
    state: State<'_, AppState>,
    name: String,
    value: String,
) -> HostResult<Vec<config::UserEnvEntry>> {
    state.set_user_env(name.trim(), &value).await?;
    Ok(state.user_env_names().await)
}

/// 改一个用户环境变量的范围（设置页），回新的清单。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn env_var_set_scope(
    state: State<'_, AppState>,
    name: String,
    scope: Vec<String>,
) -> HostResult<Vec<config::UserEnvEntry>> {
    state.set_user_env_scope(name.trim(), scope).await?;
    Ok(state.user_env_names().await)
}

/// 环境变量组的说明清单（按前缀排序）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn env_groups_list(
    state: State<'_, AppState>,
) -> HostResult<Vec<riot_protocol::UserEnvGroup>> {
    Ok(state.user_env_groups().await)
}

/// 写或删一条环境变量组的说明（空 = 删除），回新的清单。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn env_group_set(
    state: State<'_, AppState>,
    prefix: String,
    description: String,
) -> HostResult<Vec<riot_protocol::UserEnvGroup>> {
    state.set_user_env_group(prefix.trim(), &description).await?;
    Ok(state.user_env_groups().await)
}

// ── 会话里临时存的机密值（会话设置的「敏感值」）─────────────
//
// 模型用 save_as / capture_stdout_as 存下来的值。列表、删除、改范围、存为永久
// 都是用户在界面上的操作，不经过模型。

/// 会话层机密值列表（不含值）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn secrets_list(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<Vec<riot_protocol::secret::SessionSecretInfo>> {
    state.secrets_list(&session_id).await
}

/// 一个会话层机密值的真值（界面上的「显示」「复制」）。
///
/// `[约束]` 返回值不许进任何日志。只有桌面版有：远程分发表里明着拒
/// （`host.secrets.remoteReveal`），不让机密真值经网页端出去。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn secrets_reveal(
    state: State<'_, AppState>,
    session_id: String,
    name: String,
) -> HostResult<String> {
    state.secrets_reveal(&session_id, &name).await
}

/// 删掉一个会话层机密值，回新的列表。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn secrets_remove(
    state: State<'_, AppState>,
    session_id: String,
    name: String,
) -> HostResult<Vec<riot_protocol::secret::SessionSecretInfo>> {
    state.secrets_remove(&session_id, &name).await?;
    state.secrets_list(&session_id).await
}

/// 改一个会话层机密值的范围，回新的列表。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn secrets_set_scope(
    state: State<'_, AppState>,
    session_id: String,
    name: String,
    scope: Vec<String>,
) -> HostResult<Vec<riot_protocol::secret::SessionSecretInfo>> {
    state.secrets_set_scope(&session_id, &name, scope).await?;
    state.secrets_list(&session_id).await
}

/// 存为永久：移到「设置 → 环境变量」，回新的列表。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn secrets_promote(
    state: State<'_, AppState>,
    session_id: String,
    name: String,
) -> HostResult<Vec<riot_protocol::secret::SessionSecretInfo>> {
    state.secrets_promote(&session_id, &name).await?;
    state.secrets_list(&session_id).await
}

// ── 内置浏览器面板 ────────────────────────────────────
//
// `[约束]` 面板发起的操作**不过权限链**。
//
// 权限系统管的是"模型能不能做这件事"。面板上的点击、输入、地址栏跳转都是
// **用户自己**在操作 —— 为用户的鼠标弹一个"是否允许点击"的窗，既没有意义
// 也会立刻把人逼去开「全部放行」。模型走 Browser* 工具，那条照常受管。

/// 打开面板:开始把画面推给前端，并回一份标签栏状态。
///
/// `[约束]` 必须把状态一起回。不回的话前端只能等下一次定时同步 —— 而浏览器
/// 起来本身就要一秒，再叠一次轮询间隔，用户看到的是"开了面板、空着两秒、
/// 才冒出一个标签页"。
///
/// `[取舍]` 帧走**二进制**通道，不走 JSON。格式是 8 字节小端头（宽、高，
/// 各 u32，CSS 像素）+ JPEG 字节，前端按这个拆。JSON 的路径每帧要把几百 KB
/// 的 base64 序列化一遍、在 JS 主线程上 `JSON.parse` 一遍 —— 界面主线程
/// 同时还要处理输入和渲染，滚动时正是它们在互相挤兑。Raw 通道在 Tauri
/// 里走 fetch 取回，JS 拿到的直接是 ArrayBuffer，两次解析都省掉。
///
/// 多个观看者（桌面 + 网页）同时看同一个面板时画面按观看者扇出，最后一个
/// 关掉的才真正停编码 —— 实现在 [`AppState::browser_open_for`]。
///
/// `epoch` 是前端给的订阅序号，`browser_close` 带同一个数。和
/// `subscribe_session` 的 `epoch` 是同一个理由：open / close 在宿主侧是
/// 并发任务，落地顺序没有保证，没有序号分不出"这条 close 关的是哪次 open"。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn browser_open(
    state: State<'_, AppState>,
    webview: tauri::Webview,
    session_id: String,
    epoch: u64,
    on_frame: Channel<ipc::InvokeResponseBody>,
) -> HostResult<browser::access::PanelState> {
    state
        .browser_open_for(
            &state::webview_viewer(webview.label()),
            epoch,
            &session_id,
            on_frame,
        )
        .await
}

/// 关闭面板。停止编码 —— 没人看的时候继续推是白烧 CPU 和电。
/// `epoch` 要和对应那次 `browser_open` 的一致，理由见那边。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn browser_close(
    state: State<'_, AppState>,
    webview: tauri::Webview,
    session_id: String,
    epoch: u64,
) -> HostResult<()> {
    state
        .browser_close_for(&state::webview_viewer(webview.label()), epoch, &session_id)
        .await
}

/// 地址栏跳转。用户自己输的，不问权限 —— 但 scheme 要过白名单，
/// 理由见 [`browser::access::panel_navigable`]。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_navigate(
    state: State<'_, AppState>,
    session_id: String,
    url: String,
) -> HostResult<()> {
    use riot_protocol::browser::BrowserAccess as _;
    if !browser::access::panel_navigable(&url) {
        return Err(ui_error!("host.browser.badScheme").into());
    }
    let b = state.panel_browser(&session_id).await?;
    b.navigate(&url).await.map_err(HostError::Browser)
}

/// 工具栏的前进后退。`delta` 为 -1 后退、+1 前进。回来的是走完之后的状态。
///
/// 合成一条命令而不是 back / forward 两条:两边的实现只差一个符号，
/// 而每多一条命令就要同步 build.rs、capabilities 和 ACL 用例三处。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_history(
    state: State<'_, AppState>,
    session_id: String,
    delta: i32,
) -> HostResult<browser::access::TabInfo> {
    let b = state.panel_browser(&session_id).await?;
    b.go(delta).await.map_err(HostError::Browser)
}

/// 刷新当前页面。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_reload(state: State<'_, AppState>, session_id: String) -> HostResult<()> {
    let b = state.panel_browser(&session_id).await?;
    b.reload().await.map_err(HostError::Browser)
}

/// 标签栏 + 工具栏的状态。面板定期问，用来跟上页面自己发起的跳转。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_state(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<browser::access::PanelState> {
    let b = state.panel_browser(&session_id).await?;
    b.state().await.map_err(HostError::Browser)
}

/// 新开一个标签页并切过去。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_new_tab(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<browser::access::PanelState> {
    let b = state.panel_browser(&session_id).await?;
    b.open_tab().await.map_err(HostError::Browser)
}

/// 关一个标签页。关掉最后一个就是空清单，不补新页 —— 界面据此收掉
/// 浏览器标签（见 access::close_tab 的说明）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_close_tab(
    state: State<'_, AppState>,
    session_id: String,
    tab: u32,
) -> HostResult<browser::access::PanelState> {
    let b = state.panel_browser(&session_id).await?;
    b.close_tab(tab).await.map_err(HostError::Browser)
}

/// 切到某个标签页。画面和工具栏都跟着它 —— 模型的浏览器工具也一样，
/// 见 `BrowserAccess for HostBrowser` 的说明。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_select_tab(
    state: State<'_, AppState>,
    session_id: String,
    tab: u32,
) -> HostResult<browser::access::PanelState> {
    let b = state.panel_browser(&session_id).await?;
    b.select_tab(tab).await.map_err(HostError::Browser)
}

/// 订阅标签清单的变更:开页 / 关页 / 切页的瞬间 ping 一声（不带内容），
/// 前端收到就立刻重查一次 `browser_state` —— 新标签这才和画面同时出现，
/// 不用等下一拍轮询。轮询仍保留，管标题 / 地址这类没有事件的渐变。
///
/// 不设退订命令:订阅方只有工作台标签栏一个，重新订阅就替换旧通道，
/// 而退订和新订阅在 IPC 上没有先后保证 —— 退订晚到会把新通道误清掉，
/// 表现是"重开浏览器后新标签又开始迟到"。旧通道最多白收几声 ping。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn browser_watch_tabs(
    state: State<'_, AppState>,
    webview: tauri::Webview,
    session_id: String,
    on_change: Channel<bool>,
) -> HostResult<()> {
    state
        .browser_watch_tabs_for(
            &state::webview_viewer(webview.label()),
            &session_id,
            on_change,
        )
        .await
}

/// 面板尺寸变了。视口跟着变 —— 比例对不上时画面周围会留出黑边。
///
/// `width`/`height` 是页面排版视口（Web 模式是 1280）。`view_width` /
/// `view_height` 是画面区实际占的 CSS 像素，推流按它封顶。
/// `scale` 是面板所在屏幕的像素密度。它决定同一块地方用多少物理像素去画，
/// 不改变页面的排版尺寸。画面被缩小显示时（Web 模式），页面的渲染密度由
/// 宿主按缩放比往下折，见 `access::render_scale`。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_resize(
    state: State<'_, AppState>,
    session_id: String,
    width: i32,
    height: i32,
    scale: f32,
    view_width: i32,
    view_height: i32,
) -> HostResult<()> {
    let b = state.panel_browser(&session_id).await?;
    b.resize_view(width, height, scale, view_width, view_height)
        .await
        .map_err(HostError::Browser)
}

/// 把面板上的输入打到页面里。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_input(
    state: State<'_, AppState>,
    session_id: String,
    input: browser::access::Input,
) -> HostResult<()> {
    let b = state.panel_browser(&session_id).await?;
    b.send_input(input).await.map_err(HostError::Browser)
}

/// 面板取件:把面板里的一个坐标命中测试成元素的选择器 + 描述，回给前端。
///
/// 用户在"取件"模式下点面板某处 —— 前端不把它当真实点击转发，而是调这个
/// 拿到 selector，再交给用户/模型。坐标是视口 CSS 坐标。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_pick(
    state: State<'_, AppState>,
    session_id: String,
    x: f64,
    y: f64,
) -> HostResult<Option<browser::access::PickResult>> {
    let b = state.panel_browser(&session_id).await?;
    b.pick_at(x, y).await.map_err(HostError::Browser)
}

/// 页面里当前选中的文本。面板的"复制"用：页面在另一个进程里，选区得
/// 取回来写进面板这一侧的剪贴板（网页版远程时那才是用户手里的剪贴板）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_selection(state: State<'_, AppState>, session_id: String) -> HostResult<String> {
    let b = state.panel_browser(&session_id).await?;
    b.selection_text().await.map_err(HostError::Browser)
}

/// 取件模式下鼠标移动:把高亮框移到光标下的元素上。前端已节流。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_pick_hover(
    state: State<'_, AppState>,
    session_id: String,
    x: f64,
    y: f64,
) -> HostResult<()> {
    let b = state.panel_browser(&session_id).await?;
    b.pick_hover(x, y).await.map_err(HostError::Browser)
}

/// 撤掉取件高亮框（退出取件模式、鼠标离开画面、点选完成）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn browser_pick_clear(state: State<'_, AppState>, session_id: String) -> HostResult<()> {
    // 浏览器没起来也算成功:没有页面就没有要清的高亮。
    if let Ok(b) = state.panel_browser(&session_id).await {
        b.pick_clear().await;
    }
    Ok(())
}

// ── 底部终端面板 ──────────────────────────────────────
//
// 和浏览器面板同一条原则：面板里的操作是**用户自己**在敲，不过权限链。
// 终端跟应用走、不跟会话走 —— 里面可能挂着 dev server，切个会话就把它
// 杀掉是不可接受的。

/// 开一个终端（在 `root` 目录起用户的默认 shell），输出通过 `on_event` 推给前端。
///
/// `root` 不存在或没传就退回家目录 —— 终端还是要开，只是位置不理想。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn term_open(
    terms: State<'_, term::Terminals>,
    webview: tauri::Webview,
    root: Option<String>,
    cols: u16,
    rows: u16,
    on_event: Channel<term::TermEvent>,
) -> HostResult<u32> {
    Ok(terms.open(
        root,
        cols,
        rows,
        &state::webview_viewer(webview.label()),
        on_event,
    )?)
}

/// 把键盘输入写进 shell。`data` 是 xterm 给的原始串（含控制序列）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn term_write(terms: State<'_, term::Terminals>, id: u32, data: String) -> HostResult<()> {
    Ok(terms.write(id, &data)?)
}

/// 面板里的终端尺寸变了，PTY 跟着变 —— 不同步的话 shell 按旧宽度折行。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn term_resize(
    terms: State<'_, term::Terminals>,
    id: u32,
    cols: u16,
    rows: u16,
) -> HostResult<()> {
    Ok(terms.resize(id, cols, rows)?)
}

/// 关一个终端（杀掉 shell）。幂等。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn term_close(terms: State<'_, term::Terminals>, id: u32) -> HostResult<()> {
    terms.close(id);
    Ok(())
}

/// 现有的终端。面板重建标签栏、以及发现模型起了新服务，都靠它。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn term_list(terms: State<'_, term::Terminals>) -> HostResult<Vec<term::TermSummary>> {
    Ok(terms.list())
}

/// 把出口挂到一个已经在跑的终端上，并回放它已有的输出。
///
/// 模型起的服务在面板打开之前就在跑了 —— 没有这条，那些输出永远到不了
/// 用户眼前。
#[cfg(feature = "desktop")]
#[tauri::command]
async fn term_attach(
    terms: State<'_, term::Terminals>,
    webview: tauri::Webview,
    id: u32,
    on_event: Channel<term::TermEvent>,
) -> HostResult<()> {
    Ok(terms.attach(&state::webview_viewer(webview.label()), id, on_event)?)
}

/// 把一个终端交给模型看 / 收回来。
///
/// `[约束]` 这条命令只有面板会调 —— 模型侧的 `TerminalAccess` 里没有对应
/// 方法，它不能给自己开权限。共享只给读，停仍然只认模型自己起的终端，
/// 理由见 `term_access` 的模块文档。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn term_share(terms: State<'_, term::Terminals>, id: u32, shared: bool) -> HostResult<()> {
    terms.set_shared(id, shared);
    Ok(())
}

/// 这个终端的前台有没有正在跑的进程。关标签前的确认用 ——
/// 一键杀掉正忙的 dev server 不该是无声的。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn term_busy(terms: State<'_, term::Terminals>, id: u32) -> HostResult<bool> {
    Ok(terms.is_busy(id))
}

/// 读一个图片文件，回 base64 和 MIME 类型。
///
/// 给拖进来的图和"选图片"按钮用。前端拿不到磁盘内容:webview 的
/// `File` 对象只有拖放数据里那份，而 Tauri 的拖放事件给的是**路径**。
///
/// `[约束]` 路径必须先过 [`preview::resolve`]。它和下面那条是 webview
/// 手上仅有的两条读文件原语，谁绕过围栏谁就是那个漏洞。
///
/// `[约束]` 必须限大小。一张手机拍的照片十几 MB，读进来再 base64 变二十
/// 多 MB，光是 IPC 那一跳就能让界面卡住一两秒 —— 而它最终还是会被服务方
/// 的单图上限拒掉。在这里拦住，用户立刻知道是哪张图的问题。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn read_image(state: State<'_, AppState>, path: String) -> HostResult<image_file::ImageOutput> {
    let path = preview::resolve(&state, &path).await?;
    // 读图报的是一句原文；这边包成键，原文留作细节。
    Ok(image_file::read_image(&path.display().to_string())
        .await
        .map_err(|e| ui_error!("host.image.readFailed"; e))?)
}

/// 文件预览一次能读进来的上限。
///
/// 预览是在 webview 里渲染的：整块字节先在宿主进程里攒一份 Vec、过一次
/// IPC、再在 JS 侧解析成 DOM / canvas —— 同一份内容同时占着宿主和 webview
/// 两份内存。上限定在这里是为了不让"点开一个大文件"变成低内存机器上的
/// OOM。超限让用户走系统应用打开，那条路是流式的。
const MAX_PREVIEW_FILE: u64 = 32 * 1024 * 1024;

/// 读一个文件的原始字节，给应用内预览（Office / PDF / 图片等）用。
///
/// 返回 `tauri::ipc::Response`，走 Tauri 的原始二进制通道 —— 不经
/// JSON 也不做 base64，几十 MB 的文档不会因为编码把界面卡住。
///
/// 只在用户点击界面上已展示的路径时调用，语义与 `read_image` 一致：
/// 读的是用户自己机器上、自己点开的文件。范围见 [`preview`]。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn read_file_bytes(state: State<'_, AppState>, path: String) -> HostResult<ipc::Response> {
    let path = preview::resolve(&state, &path).await?;
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| ui_error!("host.file.readFailed"; e))?;
    if !meta.is_file() {
        return Err(ui_error!("host.file.notFile").into());
    }
    if meta.len() > MAX_PREVIEW_FILE {
        let (size, max) = (meta.len() / (1024 * 1024), MAX_PREVIEW_FILE / (1024 * 1024));
        // 键写在和宏同一行：词典对齐测试按行扫。
        return Err(ui_error!("host.file.tooLarge", size = size, max = max).into());
    }
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| ui_error!("host.file.readFailed"; e))?;
    Ok(ipc::Response::new(bytes))
}

/// 内容的 SHA-256（小写十六进制）。保存时拿它判断"磁盘上的还是不是
/// 我打开的那一版"，前端用 `crypto.subtle` 算同一个。
fn content_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 预览里改完保存。返回写进去那份内容的哈希，作为下一次保存的 `base`。
///
/// 只改已有的文件，不新建：建文件、挪文件是 agent 和访达的事，编辑器
/// 只在"打开了一个文件、改了它"这个语义里。范围见
/// [`preview::resolve_writable`]（比读窄）。
///
/// `[约束]` 写之前对 `base` 核一遍磁盘内容。用户开着文件改的时候，agent
/// 可能已经把同一个文件改了 —— 不核的话这一下保存会把 agent 的改动静默
/// 抹掉。对不上报 `host.file.changedOnDisk`，前端据此让用户选"载入磁盘
/// 版本"还是"仍然覆盖"（覆盖就是拿当前磁盘的哈希再调一次）。核和写之间
/// 还有一个很小的窗口，但那要 agent 恰好在这几毫秒里落盘，代价也只是
/// 回到不核时的样子。
///
/// 原地写（截断再写）而不是写临时文件再 rename：rename 换掉的是 inode，
/// 文件的权限位、扩展属性、指向它的硬链接会跟着丢。
// 豁免理由：宿主层，写的就是用户点开的那个真实文件；不在黄金回放的确定性范围里。
#[allow(clippy::disallowed_methods)]
#[cfg_attr(feature = "desktop", tauri::command)]
async fn write_file_text(
    state: State<'_, AppState>,
    path: String,
    text: String,
    base: String,
) -> HostResult<String> {
    let path = preview::resolve_writable(&state, &path).await?;
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| ui_error!("host.file.readFailed"; e))?;
    if !meta.is_file() {
        return Err(ui_error!("host.file.notFile").into());
    }
    if text.len() as u64 > MAX_PREVIEW_FILE {
        let (size, max) = (
            text.len() as u64 / (1024 * 1024),
            MAX_PREVIEW_FILE / (1024 * 1024),
        );
        return Err(ui_error!("host.file.tooLarge", size = size, max = max).into());
    }
    let current = tokio::fs::read(&path)
        .await
        .map_err(|e| ui_error!("host.file.readFailed"; e))?;
    if content_sha256(&current) != base {
        return Err(ui_error!("host.file.changedOnDisk").into());
    }
    tokio::fs::write(&path, text.as_bytes())
        .await
        .map_err(|e| ui_error!("host.file.writeFailed"; e))?;
    Ok(content_sha256(text.as_bytes()))
}

/// 把一个目录加进项目列表（验证它存在、可 canonicalize），返回规范化的根。
///
/// 只是登记，不创建会话 —— 项目和会话是两层：项目是侧边栏的分组，
/// 会话才绑定围栏。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn add_project(state: State<'_, AppState>, path: String) -> HostResult<String> {
    let f = fence::Fence::new(&path)?;
    let root = f.root().display().to_string();

    let mut config = state.config().await;
    config.projects.retain(|p| p != &root);
    config.projects.insert(0, root.clone());
    // 上限防的是列表无限膨胀，不是内存 —— 是"侧边栏滚不到底"这种 UI 债
    config.projects.truncate(20);
    // 记不住就算了，不影响本次使用 —— 但要留下痕迹，不然"为什么有时候
    // 记得有时候不记得"会变成一个没法排查的玄学问题。
    if let Err(e) = config::save(&config) {
        tracing::warn!(error = %e, "failed to persist project list");
    }
    state.set_config(config).await;
    // 项目表变了：另一端（网页版 / 另一窗口）要重拉 config.projects，
    // 否则侧栏看不到新加的项目分组。
    state.notify_sessions_changed();
    Ok(root)
}

/// 在某个项目下开一个新会话。会话从创建起就绑定这个目录，永不改变。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn create_session(
    state: State<'_, AppState>,
    root: String,
) -> HostResult<state::SessionInfo> {
    state.create_session(&root).await
}

/// 哪些路径现在不是目录。只看、不改配置。
///
/// 侧栏和欢迎页用来标失效项目：目录是用户在访达里删的，配置里的
/// 列表不会自己消失。每次点开再 canonicalize 失败再整页报错，太晚了。
#[cfg_attr(feature = "desktop", tauri::command)]
fn probe_dirs(paths: Vec<String>) -> Vec<String> {
    fence::missing_dirs(paths)
}

/// 这个路径在磁盘上存在吗。打开本地文件前的前置检查。
///
/// opener 插件是分离式启动（spawn 完不等结果），目标不存在也报成功，
/// 用户看到的就是"点了没反应"。先问一句存在与否，界面才有机会说"打不开"。
#[cfg_attr(feature = "desktop", tauri::command)]
fn path_exists(path: String) -> bool {
    std::path::Path::new(&path).exists()
}

/// 用系统默认应用打开本地文件；可执行类的改成在文件夹里显示。
/// 不走 opener 插件的路径范围 —— 理由见 [`open_local`]。
#[cfg(feature = "desktop")]
#[tauri::command]
fn open_local_path(app: tauri::AppHandle, path: String) -> HostResult<open_local::Opened> {
    Ok(open_local::open(&app, &path)?)
}

/// 所有活着的会话。前端启动或刷新后用它对齐侧边栏。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn list_sessions(state: State<'_, AppState>) -> HostResult<Vec<state::SessionInfo>> {
    Ok(state.list_sessions().await)
}

/// 一个会话的完整历史。切回这个会话时前端用它重建对话流。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn get_history(
    state: State<'_, AppState>,
    session_id: String,
) -> HostResult<state::HistoryOut> {
    state.history(&session_id).await
}

/// 删除会话（中断正在跑的轮子）。幂等。worktree 会话：`discard_worktree`
/// 为 true 连 worktree 和分支一起删，false 留着，不给就干净才删。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn delete_session(
    state: State<'_, AppState>,
    session_id: String,
    discard_worktree: Option<bool>,
) -> HostResult<()> {
    state
        .delete_session_with(&session_id, discard_worktree)
        .await;
    Ok(())
}

/// 重命名会话。空标题清除手动名，回退到第一条消息。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn rename_session(
    state: State<'_, AppState>,
    session_id: String,
    title: String,
) -> HostResult<()> {
    state.rename_session(&session_id, &title).await
}

/// 把项目从列表移除并关闭它下面的会话。**不删磁盘上的目录。**
/// 返回被关闭的会话 id，前端拿它清理界面。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn remove_project(state: State<'_, AppState>, root: String) -> HostResult<Vec<String>> {
    Ok(state.remove_project(&root).await)
}

/// 发一个最小请求，验证 base URL / key / 模型名的链路。
///
/// `provider_id` / `model` 不传就用当前激活的 —— 设置页测的是
/// "正在编辑的那个"，不一定是激活的。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn test_connection(
    state: State<'_, AppState>,
    provider_id: Option<String>,
    model: Option<String>,
) -> HostResult<String> {
    // 覆盖 active 到"正在编辑的那个"再解析。用可变赋值而不是结构体更新
    // 语法:config 里有 pub(crate) 的废弃字段,配置类型搬进 riot-kernel 之后,
    // 跨 crate 的 `..config` 访问不到它们。
    let mut probe = state.config().await;
    if let Some(p) = provider_id {
        probe.active_provider = p;
    }
    if let Some(m) = model {
        probe.active_model = m;
    }
    let resolved = probe.resolve()?;
    let req = resolved
        .to_endpoint(config::PROBE_SESSION_ID)
        .map(|model| riot_protocol::rpc::RpcRequest::ProbeConnection { model: Box::new(model) });
    Ok(probe_text(&state, req)
        .await?
        .map_err(|e| ui_error!("host.provider.testFailed"; e))?)
}

/// 测一个模型能不能看图（发一张纯红色小图问颜色）。引导页配视觉模型时用。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn test_vision(
    state: State<'_, AppState>,
    provider_id: String,
    model: String,
) -> HostResult<String> {
    let mut probe = state.config().await;
    probe.active_provider = provider_id;
    probe.active_model = model;
    let resolved = probe.resolve()?;
    let req = resolved
        .to_endpoint(config::PROBE_SESSION_ID)
        .map(|model| riot_protocol::rpc::RpcRequest::ProbeVision { model: Box::new(model) });
    Ok(probe_text(&state, req)
        .await?
        .map_err(|e| ui_error!("host.provider.visionFailed"; e))?)
}

/// 测搜索后端通不通。设置页的「测试」按钮走这里。
///
/// 传的是**正在编辑的**地址而不是已保存的配置 —— 用户的期待是"填完点
/// 测试"，要求先保存再测会让他在两个按钮之间来回跑。空地址测内置实例。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn test_search_backend(state: State<'_, AppState>, base_url: String) -> HostResult<String> {
    Ok(probe_text(&state, Ok(riot_protocol::rpc::RpcRequest::ProbeSearch { base_url }))
        .await?
        .map_err(|e| ui_error!("host.web.searchTestFailed"; e))?)
}

/// 设置页的探测交给内核发（宿主不链接 provider / 搜索代码）。
///
/// 结论是 `Ok(佐证)` 或 `Err(技术细节)`，调用方用自己的词典键包 `Err`。
/// 端点建不起来（密钥解析不出）也算探测失败，报的细节和探测在本进程里跑
/// 时是同一句。
async fn probe_text(
    state: &AppState,
    req: Result<riot_protocol::rpc::RpcRequest, config::ConfigError>,
) -> HostResult<Result<String, String>> {
    use riot_protocol::rpc::ProbeOutcome;
    let req = match req {
        Ok(r) => r,
        Err(e) => return Ok(Err(e.to_string())),
    };
    Ok(match state.probe(req).await? {
        ProbeOutcome::Ok { detail } => Ok(detail),
        ProbeOutcome::Failed { detail } => Err(detail),
        ProbeOutcome::Models { .. } => Err("unexpected reply".to_owned()),
    })
}

/// 拉取某个 provider 的可用模型列表（`GET /v1/models`）。
#[cfg_attr(feature = "desktop", tauri::command)]
async fn list_models(state: State<'_, AppState>, provider_id: String) -> HostResult<Vec<String>> {
    let config = state.config().await;
    let p = config
        .provider(&provider_id)
        .ok_or_else(|| ui_error!("host.provider.notFound", id = &provider_id))?;
    let provider = p
        .probe_endpoint()
        .map_err(|e| ui_error!("host.provider.listModelsFailed"; e.to_string()))?;
    let outcome = state
        .probe(riot_protocol::rpc::RpcRequest::ProbeListModels { provider: Box::new(provider) })
        .await?;
    let ids = match outcome {
        riot_protocol::rpc::ProbeOutcome::Models { ids } => Ok(ids),
        riot_protocol::rpc::ProbeOutcome::Failed { detail } => Err(detail),
        riot_protocol::rpc::ProbeOutcome::Ok { .. } => Err("unexpected reply".to_owned()),
    };
    Ok(ids.map_err(|e| ui_error!("host.provider.listModelsFailed"; e))?)
}

/// 没人设变量时的日志级别。
const DEFAULT_LOG: &str = "riot=debug,warn";

/// 日志级别从哪个环境变量读。
///
/// `[约束]` 对外那一个是 `RIOT_LOG`。代码注释和排查指引里写的都是它 ——
/// 比如 `browser::mod` 里那句"打开 `RIOT_LOG=debug` 就能看到 CEF 的日志"，
/// 而那句话出现的位置恰恰是"浏览器出问题时这边完全是黑的"。真正读
/// `RUST_LOG` 的话，照着注释设完变量什么都不会多出来，排查的人会以为
/// 日志本身就没打。`RUST_LOG` 留作回退：Rust 生态里的人手会先按它。
fn log_filter(riot_log: Option<String>, rust_log: Option<String>) -> String {
    // 空值当没设过。`RIOT_LOG= pnpm tauri dev` 这种写法很常见（想临时关掉
    // 上一次的设置），落到过滤器里会变成"什么都不打"。
    let set = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    set(riot_log)
        .or_else(|| set(rust_log))
        .unwrap_or_else(|| DEFAULT_LOG.to_owned())
}

/// 把 panic 写进 tracing。
///
/// 默认钩子只往 stderr 打，而打包后的 `.app` 从 Dock 启动时没有任何人看得到
/// stderr —— 命令里 panic 的现场就这么没了，用户看到的只是"点了没反应"。
/// 退出清理那条路更糟:钩子跑在新线程里，`join().ok()` 会把 panic 咽掉，
/// `state.shutdown()` 整段不执行（内核的四步关闭序列一步都没走），而日志里
/// 一个字都不留。
///
/// 默认钩子仍然照调:日志被 `RIOT_LOG` 关小时，stderr 那份是最后的兜底。
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(panic = %info, backtrace = %backtrace, "thread panicked");
        crash_log::record("host", &info.to_string(), Some(&backtrace.to_string()));
        default(info);
    }));
}

/// 建主窗口。配置仍然在 `tauri.conf.json` 里（`app.windows[0]`），只是那边
/// 标了 `"create": false`，改由这里按同一份配置建 —— 为的是能挂上两个钩子：
///
/// - `on_navigation`：webview 想把整个窗口导航到别处时先问这里。默认行为
///   是照办，于是聊天里的链接上右键 "Open Link" 就能让 Riot 整个变成那个
///   网页，而且回不来。策略见 [`nav_guard`]。
/// - `on_new_window`：`window.open` 和右键 "Open Link in New Window"。
///   应用自己从不开新窗口（对外链接一律走系统浏览器），所以全拒，外部
///   网址照样转给系统浏览器。
///
/// `[约束]` 要在 setup 里**最先**跑。后面的外观设置靠 `get_webview_window("main")`
/// 找窗口，那时窗口得已经在了。
#[cfg(feature = "desktop")]
fn create_main_window(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    use tauri_plugin_opener::OpenerExt as _;

    let config = app
        .config()
        .app
        .windows
        .first()
        .cloned()
        .ok_or("tauri.conf.json 里没有主窗口配置")?;
    let dev_url = app.config().build.dev_url.clone();

    // 转给系统浏览器。打不开只记日志：这是用户主动点的链接，静默吞掉
    // 会让人以为链接坏了，但为此弹窗又太重。
    let open_externally = {
        let handle = app.handle().clone();
        move |url: &tauri::Url| {
            if let Err(e) = handle.opener().open_url(url.as_str(), None::<&str>) {
                tracing::warn!(error = %e, url = %url, "转给系统浏览器失败");
            }
        }
    };

    let nav_open = open_externally.clone();
    let new_window_open = open_externally;
    tauri::WebviewWindowBuilder::from_config(app.handle(), &config)?
        // 页面脚本跑之前先告诉它窗口底下有没有系统材质：有才把侧栏背景让开
        // （src/backdrop.ts）。首帧就要对，等 IPC 回话晚一帧 —— 旧 Windows 上
        // 那一帧是一块深灰侧栏。真值随 set_appearance 的回话校正。
        .initialization_script(format!(
            "window.__RIOT_BACKDROP__ = {};",
            vibrancy::backdrop_supported()
        ))
        .on_navigation(move |url| match nav_guard::decide(url, dev_url.as_ref()) {
            nav_guard::Verdict::Allow => true,
            nav_guard::Verdict::OpenExternally => {
                nav_open(url);
                false
            }
            nav_guard::Verdict::Block => {
                tracing::debug!(url = %url, "拦下一次不该发生的窗口导航");
                false
            }
        })
        .on_new_window(move |url, _features| {
            if matches!(url.scheme(), "http" | "https" | "mailto") {
                new_window_open(&url);
            }
            tauri::webview::NewWindowResponse::Deny
        })
        .build()?;
    Ok(())
}

/// 进程级的准备：日志、panic 钩子、登录环境、全局技能目录。桌面和
/// `riot-server` 启动时各调一次。
///
/// `[约束]` 必须在任何线程起来之前调用 —— 登录环境是 `set_var` 装进来的，
/// 它不是线程安全的（见 `gui_env`）。
pub fn init_process() {
    init_process_logging_to(false);
}

/// `riot-server exec` 用：日志走 stderr。exec 的 stdout 是给脚本读的
/// （最终回答或 JSON 事件流），一行日志混进去就解析不了。
pub fn init_process_stderr() {
    init_process_logging_to(true);
}

fn init_process_logging_to(stderr: bool) {
    let mut directives = log_filter(
        std::env::var("RIOT_LOG").ok(),
        std::env::var("RUST_LOG").ok(),
    );
    // exec 的 stderr 是给人看的进度（调了什么工具、拒了什么），默认只放
    // 错误进来；排查时照常用 RIOT_LOG 打开。
    if stderr && directives == DEFAULT_LOG {
        "error".clone_into(&mut directives);
    }
    let builder = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_new(&directives)
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_LOG)),
    );
    if stderr {
        builder
            .with_writer(std::io::stderr)
            .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
            .init();
    } else {
        builder
            // 颜色码只给终端。journald、docker logs、重定向到文件时它们是
            // 一串 `[2m` `[0m`，grep 都对不上。
            .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
            .init();
    }
    // 装在 tracing 起来之后、任何业务代码之前 —— 这中间 panic 的话就只有
    // stderr 那一份了。
    install_panic_hook();

    // Dock / 访达启动的 .app 继承不到终端环境。必须在 restore 和任何子进程
    // 之前补上（set_var 不是线程安全的）：先吸入登录 shell 的 PATH /
    // SSH_AUTH_SOCK / gh token，再挂上 GIT_ASKPASS。
    gui_env::inherit_login_env();
    askpass::install();

    // 全局技能目录启动时就建好。设置页的「打开目录」按钮 reveal 的是它 ——
    // 目录不存在时系统的 reveal 静默失败，按钮看起来就是坏的（用户没写过
    // 技能之前恰恰是最需要这个按钮的时候）。建不出来只记日志：技能扫描
    // 对缺目录本来就容忍。
    // 豁免理由：宿主启动路径，操作自己的配置目录。
    #[allow(clippy::disallowed_methods)]
    if let Err(e) = std::fs::create_dir_all(skills::global_dir()) {
        tracing::warn!(error = %e, "cannot create global skills dir; the settings 'open folder' button will be a no-op");
    }
}

/// `riot-server exec` 的后台部分：只要内核事件桥和 MCP。
///
/// `[约束]` 不起定时任务的调度循环、不做目录回收：exec 是一次性进程，
/// 而且可能和开着的桌面版同时跑 —— 两边都调度就会把同一个定时任务
/// 跑两遍，回收则可能删掉对方正在用的工件目录。
pub fn start_exec_background(state: &AppState) {
    state.spawn_host_bridge();
}

/// 宿主的后台部分：内核事件桥、定时任务、MCP 对齐、旧目录回收。桌面在
/// Tauri setup 里调，`riot-server` 在 runtime 起来之后调。远程访问不在这里
/// —— 两边起法不同（桌面看配置，`riot-server` 看启动参数）。
///
/// `[约束]` 要在 `AppState::restore` 之后调：定时任务和孤儿目录的判断都
/// 要先有会话表。放 restore 里不行 —— spawn 要求 runtime 已经起来。
pub fn start_background(state: &AppState) {
    // 接上内核事件里宿主要消费的那几件(busy / mode 回流)。
    state.spawn_host_bridge();
    // 定时任务的调度循环（20 秒一查）。调度权威在宿主，
    // 只在宿主运行时生效；错过的到点由启动对账收进补跑提示。
    schedule::spawn_ticker(state.clone());
    // 项目信任清单的升级迁移：第一次运行带信任机制的版本时，把已经在用的
    // 项目记为信任，否则老用户项目里的 hooks / 技能 / 命令会悄悄失效。
    let s = state.clone();
    ipc::spawn(async move {
        riot_config::trust::migrate_existing(&s.config().await.projects);
    });
    // 应用的后台服务：先起它们回头调 Riot 的本机接口，再把该常驻的拉起来 ——
    // 服务起来时要拿得到 `RIOT_API_URL`。只有常开的宿主（桌面版、riot-server）
    // 做这件事；`riot exec` 是一次性的，不替用户起常驻服务。
    let s = state.clone();
    ipc::spawn(async move {
        if let Err(e) = app_api::start(s.clone()).await {
            tracing::warn!(error = %e, "应用后台服务的本机接口没起来，后台服务调不了 Riot");
        }
        app_host::spawn_keeper(s);
    });
    let s = state.clone();
    ipc::spawn(async move {
        // 先把旧的能力包目录迁成插件，再连 MCP：插件带的服务器由
        // 启用中的插件目录派生，迁移完才有得派。
        s.migrate_legacy_packs().await;
        s.reconcile_mcp().await;
    });
    // 顺手收掉按会话分的旧 profile（那套已经换成全应用一份了）、
    // 没人认领的工件目录和子 agent transcript 目录。不 await —— 启动
    // 路径上不该等着删几个 GB 的缓存。
    let s = state.clone();
    ipc::spawn(async move {
        s.gc_legacy_browser_profiles().await;
        s.gc_artifacts().await;
        s.gc_subagent_transcripts().await;
    });
}

/// 应用在菜单栏 / 托盘上的项的 id：前缀加应用 id。
#[cfg(feature = "desktop")]
fn tray_id(app_id: &str) -> String {
    format!("riot-app-{app_id}")
}

/// 把应用的菜单栏项（`AppHost` 里记着的）同步到系统上：macOS 的菜单栏、
/// Windows 的托盘。项变了就对一次账 —— 多的建、变的改、少的拆。
///
/// - macOS：只显示那段文字（不带图标）。
/// - Windows：托盘没有文字，显示 Riot 的图标，文字和说明进提示。
/// - 点一下：把 Riot 的窗口带到前面，打开这个应用（前端收 `app_open`）。
///
/// `[约束]` 托盘只能在主线程上动（macOS 的 NSStatusItem），所以对账整个丢到
/// 主线程跑。
#[cfg(feature = "desktop")]
fn spawn_tray_sync(app: tauri::AppHandle, state: AppState) {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex, PoisonError};

    state.app_host().attach_tray();
    let mut changed = state.app_host().menubar_watch();
    // 现在系统上有哪些项（应用 id）。只在主线程的对账里读写。
    let shown: Arc<Mutex<HashSet<String>>> = Arc::default();
    ipc::spawn(async move {
        while changed.changed().await.is_ok() {
            let items = state.app_host().menubar_items();
            let (handle, shown) = (app.clone(), Arc::clone(&shown));
            let synced = app.run_on_main_thread(move || {
                let mut shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
                let want: HashSet<String> = items.iter().map(|(id, _)| id.clone()).collect();
                for gone in shown.difference(&want).cloned().collect::<Vec<_>>() {
                    handle.remove_tray_by_id(&tray_id(&gone));
                    shown.remove(&gone);
                }
                for (id, item) in &items {
                    let tooltip = if item.tooltip.is_empty() {
                        format!("{} · {}", item.name, item.title)
                    } else {
                        format!("{} · {} — {}", item.name, item.title, item.tooltip)
                    };
                    if let Some(tray) = handle.tray_by_id(&tray_id(id)) {
                        let _ = tray.set_title(Some(&item.title));
                        let _ = tray.set_tooltip(Some(&tooltip));
                        continue;
                    }
                    match build_tray(&handle, id, &item.title, &tooltip) {
                        Ok(()) => {
                            shown.insert(id.clone());
                        }
                        Err(e) => tracing::warn!(app = %id, error = %e, "应用的菜单栏项没建出来"),
                    }
                }
            });
            if let Err(e) = synced {
                tracing::warn!(error = %e, "应用的菜单栏项没同步到系统上");
            }
        }
    });
}

#[cfg(feature = "desktop")]
fn build_tray(app: &tauri::AppHandle, app_id: &str, title: &str, tooltip: &str) -> tauri::Result<()> {
    use tauri::Emitter;
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let id = app_id.to_owned();
    let mut builder = TrayIconBuilder::with_id(tray_id(app_id))
        .title(title)
        .tooltip(tooltip)
        .on_tray_icon_event(move |tray, event| {
            let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event else {
                return;
            };
            let app = tray.app_handle();
            if let Some(main) = app.get_webview_window("main") {
                let _ = main.unminimize();
                let _ = main.show();
                let _ = main.set_focus();
            }
            if let Err(e) = app.emit("app_open", serde_json::json!({ "id": id })) {
                tracing::debug!(error = %e, "点了菜单栏项，但没通知到窗口");
            }
        });
    // macOS 的菜单栏上文字自己就够了；别的平台托盘必须有图标。
    if !cfg!(target_os = "macos")
        && let Some(icon) = app.default_window_icon()
    {
        builder = builder.icon(icon.clone());
    }
    builder.build(app).map(drop)
}

/// 网页版的静态资源从 Tauri 的 asset resolver 取：正式包里嵌在可执行文件
/// 里，开发模式读 `dist/`。
#[cfg(feature = "desktop")]
struct TauriAssets(tauri::AppHandle);

#[cfg(feature = "desktop")]
impl remote::Assets for TauriAssets {
    fn get(&self, path: &str) -> Option<remote::Asset> {
        self.0
            .asset_resolver()
            .get(path.to_owned())
            .map(|a| remote::Asset {
                bytes: a.bytes,
                mime: a.mime_type,
            })
    }

    // `dev` 是 tauri-build 在 `tauri dev` 下打的 cfg。
    fn dev_redirect(&self) -> Option<String> {
        if cfg!(dev) {
            self.missing_fallback()
        } else {
            None
        }
    }

    fn missing_fallback(&self) -> Option<String> {
        self.0
            .config()
            .build
            .dev_url
            .as_ref()
            .map(|u| u.to_string())
    }
}

#[cfg(feature = "desktop")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_process();

    // dev 和安装版共用 identifier「dev.riot.desktop」，Windows 上 WebView2 的用户
    // 数据目录因此都是 %LOCALAPPDATA%\dev.riot.desktop\EBWebView。这个目录被先
    // 启动的实例占住后，后启动的那个创建 webview 会报 0x8007139F
    // （ERROR_INVALID_STATE），窗口永远出不来 —— 装过正式版再跑
    // `pnpm tauri dev` 必踩。debug 构建改用自己的目录，两边即可并存。
    // 环境变量的优先级高于 wry 传给 CreateCoreWebView2Environment 的参数；
    // 用户自己 export 过就尊重用户的。
    #[cfg(all(windows, debug_assertions))]
    if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_none()
        && let Some(base) = std::env::var_os("LOCALAPPDATA")
    {
        let dir = std::path::Path::new(&base)
            .join("dev.riot.desktop")
            .join("EBWebView-dev");
        // 豁免理由：宿主启动路径，建的是自己的 webview profile 目录。
        #[allow(clippy::disallowed_methods)]
        let _ = std::fs::create_dir_all(&dir);
        // 此刻只有主线程（见 inherit_login_env 的约束），set_var 安全。
        unsafe { std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &dir) };
    }

    // restore 而不是空表：会话和历史从上次的磁盘状态恢复。
    // 必须发生在任何命令可达之前 —— 前端启动第一件事就是 list_sessions。
    let state = AppState::restore();
    // 同一份终端句柄两边共享：前端命令用 managed 的那份，会话用 state 里
    // 那份。各拿各的话，模型起的服务会跑在一个用户永远看不到的面板里。
    let terminals = state.terminals();

    let builder = tauri::Builder::default();
    // 单实例：第二个 Riot 进程把已开着的窗口叫到前面来，然后自己退出。
    //
    // 两个进程会抢同一份 config.json、会话索引和浏览器 profile。浏览器那份
    // 最隐蔽：CEF 在 profile 上有进程单例锁，抢输的那个**静默退出**（见
    // browser/hub.rs），用户看到的只是第二个窗口里浏览器面板一片空白、模型
    // 说浏览器不可用。Windows 上双击几次任务栏图标就是几个进程。
    //
    // `[约束]` 必须是第一个注册的插件：插件的 setup 按注册顺序跑，排在它
    // 前面的都会在第二个进程里白做一遍。
    //
    // 只在 release 里开。debug 构建刻意要能和装好的正式版并存（上面
    // WEBVIEW2_USER_DATA_FOLDER 那段就是为此），而这个插件按 identifier
    // 认同类，dev 和正式版会被当成同一个应用 —— `pnpm tauri dev` 起来就
    // 退、去把正式版叫到前面，而且不留一行日志。
    #[cfg(not(debug_assertions))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.unminimize();
            let _ = main.show();
            let _ = main.set_focus();
        }
    }));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        // 应用内更新。只注册插件、不放行它自带的前端命令：下载和安装走
        // update_download / update_install 两条自己的命令（见 update 模块）。
        .plugin(tauri_plugin_updater::Builder::new().build())
        // 回答里 HTML/SVG 组件的沙箱页，独立 origin + 独立 CSP（见 widget_frame）；
        // 应用界面的文件和服务端转发也走这里（见 app_host）。转发要等服务端，
        // 所以是异步的。
        .register_asynchronous_uri_scheme_protocol("riot-widget", |ctx, req, responder| {
            let state = ctx.app_handle().state::<AppState>().inner().clone();
            tauri::async_runtime::spawn(async move {
                responder.respond(widget_frame::serve(&state, req).await);
            });
        })
        .manage(state)
        .manage(terminals)
        .manage(remote::Remote::default())
        .manage(update::Pending::default())
        // [约束] invoke_handler 只能调用一次。调多次只有最后一次生效，
        // 而且是静默失败 —— 前面注册的命令全部变成 "command not found"。
        .invoke_handler(tauri::generate_handler![
            subscribe_session,
            send_turn,
            regenerate_turn,
            resend_turn,
            edit_message,
            delete_message,
            restore_preview,
            restore_checkpoint,
            redo_checkpoint,
            fork_session,
            fork_preview,
            worktree_status,
            orphan_worktrees,
            discard_orphan_worktree,
            queue_list,
            queue_remove,
            queue_take,
            task_cancel,
            task_history,
            session_compact,
            slash_commands,
            slash_expand,
            hooks_list,
            memory_list,
            memory_save,
            memory_delete,
            project_trust_status,
            project_trust_set,
            toolchain_check,
            crash_latest,
            cli_status,
            test_vision,
            cli_install,
            global_agents_read,
            global_agents_write,
            search_files,
            list_dir,
            schedule_list,
            schedule_create,
            schedule_set_enabled,
            schedule_update,
            schedule_delete,
            schedule_run_now,
            schedule_missed,
            schedule_ack_missed,
            interrupt,
            session_changes,
            apply_patch,
            widget_fetch,
            apps_list,
            app_create,
            app_get,
            app_update,
            app_delete,
            app_storage_get,
            app_storage_set,
            app_snapshot,
            app_versions,
            app_versions_name,
            app_restore,
            app_frame_token,
            app_server_status,
            app_server_start,
            app_server_stop,
            app_export,
            app_import,
            app_permissions,
            app_permission_set,
            app_allow_domain,
            app_server_scope,
            app_perm_news,
            app_perm_ack,
            app_trust,
            app_opened,
            app_updates,
            app_activity,
            app_server_log,
            app_cover,
            app_usage,
            app_cover_set,
            app_log_clear,
            app_storage_clear,
            app_running,
            app_ai_complete,
            app_use,
            app_file_read,
            app_file_write,
            app_menubar_set,
            session_git_changes,
            session_context_breakdown,
            respond_permission,
            set_permission_mode,
            set_session_planning,
            set_session_sampling,
            detect_venvs,
            set_session_python_venv,
            set_session_system_prompt,
            set_session_thinking,
            set_session_model,
            set_session_multitask,
            turn_nudge,
            browser_open,
            browser_close,
            browser_navigate,
            browser_history,
            browser_reload,
            browser_state,
            browser_new_tab,
            browser_close_tab,
            browser_select_tab,
            browser_watch_tabs,
            browser_resize,
            browser_input,
            browser_selection,
            browser_pick,
            browser_pick_hover,
            browser_pick_clear,
            browser_scope_list,
            browser_scope_revoke,
            term_open,
            term_write,
            term_resize,
            term_close,
            term_list,
            term_attach,
            term_share,
            term_busy,
            read_image,
            read_file_bytes,
            write_file_text,
            clipboard_paths,
            get_config,
            app_version,
            set_appearance,
            check_update,
            update_download,
            update_install,
            native_labels,
            notify,
            set_config,
            set_api_key,
            env_vars_list,
            env_var_set,
            env_var_set_scope,
            env_groups_list,
            env_group_set,
            secrets_list,
            secrets_reveal,
            secrets_remove,
            secrets_set_scope,
            secrets_promote,
            mcp_status,
            mcp_restart,
            mcp_export_json,
            mcp_import_json,
            skills_list,
            sandbox_status,
            sandbox_install,
            sandbox_uninstall,
            plugins_status,
            plugins_market,
            plugins_prepare,
            plugins_commit,
            plugins_discard,
            plugins_set_enabled,
            plugins_uninstall,
            plugins_update,
            plugins_set_marketplaces,
            add_project,
            create_session,
            probe_dirs,
            path_exists,
            open_local_path,
            list_sessions,
            get_history,
            delete_session,
            rename_session,
            remove_project,
            test_connection,
            test_search_backend,
            list_models,
            remote_status,
            remote_rotate_token,
            browse_dirs,
        ])
        // 启动时把 MCP 连接对齐配置。放 setup 里而不是 restore：
        // spawn 连接任务要求 runtime 已经起来，restore 跑在那之前。
        .on_window_event(main_tray::on_window_event)
        .on_menu_event(app_menu::on_menu_event)
        .setup(|app| {
            create_main_window(app)?;
            main_tray::install(app);

            // 窗口外观钉成上次应用的那一档（界面有深浅两套配色，见 vibrancy
            // 模块）。配置里 theme: Dark 在建窗时先钉成深色；这里按记住的值
            // 重钉一次，选了浅色 / 跟随系统的用户才不会每次启动看到侧栏从深
            // 翻到浅。没记录时就是深色，等于以前的行为。前端起来后还会再调
            // 一次 set_appearance 对齐。放在最前面：越早越不容易被用户看见
            // 中间态。
            if let Some(main) = app.get_webview_window("main") {
                let remembered =
                    vibrancy::remembered(&app.state::<AppState>().inner().appearance_path());
                // 材质有没有铺上这里不用知道：页面首帧按建窗时注入的提示走，
                // 起来后自己调 set_appearance 拿真值。
                drop(vibrancy::apply(app.handle(), &main, remembered));
            }

            let state = app.state::<AppState>().inner().clone();
            // 全局事件转给窗口。要在 start_background 之前订上 —— 内核事件桥
            // 一起来就可能发 sessions_changed。
            let mut events = state.subscribe_events();
            let handle = app.handle().clone();
            ipc::spawn(async move {
                use tauri::Emitter;
                loop {
                    let batch = match events.recv().await {
                        Ok(ev) => vec![ev],
                        // 落后了：丢的那几条补不回来，让前端整表重拉。
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            crate::state::HostEvent::resync().into()
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    for ev in batch {
                        if let Err(e) = handle.emit(ev.name, ev.payload) {
                            tracing::debug!(error = %e, event = ev.name, "全局事件没发到窗口");
                        }
                    }
                }
            });
            // 应用的菜单栏项、后台服务发的系统通知：这两样要桌面壳动手。要在
            // start_background 之前接上 —— 常驻的服务一起来就可能调。
            let notify_handle = app.handle().clone();
            state.app_host().set_notifier(move |title, body| notification::send(&notify_handle, title, body));
            spawn_tray_sync(app.handle().clone(), state.clone());
            start_background(&state);

            // 远程访问：配置里开着就监听。放 setup 而不是 restore：起服务要
            // runtime，静态资源要 AppHandle 的 asset resolver。
            let remote = app.state::<remote::Remote>().inner().clone();
            remote.attach(remote::HostCtx {
                state: state.clone(),
                terms: app.state::<term::Terminals>().inner().clone(),
                version: app.package_info().version.to_string(),
                assets: std::sync::Arc::new(TauriAssets(app.handle().clone())),
            });
            ipc::spawn(async move {
                let cfg = state.config().await;
                remote.apply(&cfg.remote).await;
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("tauri init failed")
        .run(|app, event| {
            // 关窗口只是藏起来（见 main_tray），点 Dock 图标要把它叫回来。
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                main_tray::show_main(app);
            }
            if let tauri::RunEvent::ExitRequested { .. } = event {
                // 应用内更新装完后的重启也走这里（见 update::install）。
                shutdown_blocking(app.state::<AppState>().inner());
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 前端的 `lib/sha256.ts` 和这里必须算出同一个值，否则每次保存都会被
    /// 当成"文件在你编辑期间被改过了"拒掉。两边用同一组向量
    /// （见 sha256.test.ts）。
    #[test]
    fn 保存用的内容哈希和前端一致() {
        assert_eq!(
            content_sha256(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            content_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            content_sha256("厦门钨业 PE 17.4\r\n\u{FEFF}".as_bytes()),
            "5ce6d16e8ce1ba7b610d9fc4eca9a5b1d2d5056b23dabeaef5fddaafba6828e7"
        );
    }

    /// 排查指引里写的是 `RIOT_LOG`（`browser::mod` 那句"打开
    /// `RIOT_LOG=debug` 就能看到"），实现却只读 `RUST_LOG` —— 照着注释
    /// 设完变量一行日志都不会多，而那正是浏览器出问题时唯一的线索来源。
    #[test]
    fn 日志级别以_riot_log_为准_rust_log_兜底() {
        assert_eq!(
            log_filter(Some("debug".into()), Some("trace".into())),
            "debug",
            "两个都设了要听 RIOT_LOG 的"
        );
        assert_eq!(log_filter(Some("riot=trace".into()), None), "riot=trace");
        assert_eq!(log_filter(None, Some("info".into())), "info");
        assert_eq!(log_filter(None, None), DEFAULT_LOG);
        // 空值当没设:`RIOT_LOG= pnpm tauri dev` 这种写法不该把日志全关掉。
        assert_eq!(log_filter(Some("  ".into()), None), DEFAULT_LOG);
        assert_eq!(log_filter(Some(String::new()), Some("info".into())), "info");
    }
}
