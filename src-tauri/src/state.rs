//! 宿主的共享状态。
//!
//! `Clone` 是浅拷贝（内部全是 `Arc`），因为 Tauri 的退出钩子拿不到
//! `State<'_, T>` 的所有权，只能克隆一份出来。
//!
//! # 拆进程后的职责划分(ARCHITECTURE.md §2.2)
//!
//! 宿主是**会话注册表与设置的权威**:id、项目根、标题、权限模式、模型、采样等
//! 全在这里(内存 + index.json),这些操作纯本地、不依赖内核活着。
//! 内核那边的活会话只是**运行时投影**——首次要跑轮子/拿历史时按需水合
//! (session.resume,幂等),会话设置随每轮 TurnConfig 传过去。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ipc::{Channel, InvokeResponseBody};
use serde::Serialize;
use tokio::sync::Mutex;

use riot_protocol::event::AgentEvent;
use riot_protocol::id::{IdGenerator, NanoIdGenerator, SessionId};
use riot_protocol::message::Message;
use riot_protocol::permission::{PendingAsk, PermissionMode, PermissionResponse};
use riot_protocol::rpc::{RpcRequest, RpcResponse};
use riot_protocol::schedule::{
    MissedRun, Repeat, RunTargetSpec, ScheduleDraft, SchedulePatch, ScheduleRun, ScheduleRunPhase,
    ScheduleSpec, ScheduledTask, WhenSpec,
};
use riot_protocol::{UiError, ui_error};

use crate::config::AppConfig;
use crate::fence::Fence;
use crate::kernel::{HostNotice, KernelClient};
use crate::{HostError, HostResult};

fn sid(id: &str) -> SessionId {
    SessionId::from_raw(id.to_owned())
}

/// 定时任务的总数上限。防失控：模型抽风循环创建、或用户忘了删，都不该
/// 积出一个每分钟都在烧模型调用的任务堆。
const MAX_SCHEDULES: usize = 50;

/// 一个新任务里由创建方给定的部分。时间单独传（要先解析），其余的
/// id、下次运行、历史由 [`AppState::insert_schedule`] 填。
struct NewSchedule {
    name: String,
    prompt: String,
    session_id: Option<String>,
    root: String,
    model: Option<riot_protocol::ScheduleModel>,
    by_agent: bool,
    /// 跳过时段，未校验（[`AppState::insert_schedule`] 里规整）。
    skip_windows: Vec<riot_protocol::SkipWindow>,
}

/// 切回一个会话时前端要的东西。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryOut {
    pub messages: Vec<Message>,
    /// 压缩边界之前的消息。模型看不见，界面画在分割线上面。
    pub archived: Vec<Message>,
    /// 此刻有没有轮子在跑。决定界面显示停止键还是发送键。
    pub busy: bool,
    /// 此刻是否在压缩。不回的话切回来只剩三个点，"正在压缩上下文"丢了。
    pub compacting: bool,
    /// 还在等用户回答的权限询问。`permission_request` 事件只发一次，
    /// 切走再切回时弹窗靠这份快照重建 —— 否则只能等超时被拒。
    pub pending_asks: Vec<PendingAsk>,
    /// 正在流式生成的正文。流式增量不进历史，切回来的界面靠它接着显示，
    /// 否则从 0 重新攒、缺头直到消息完成。
    pub live_text: String,
    /// 正在流式生成的思考。症状同上：思考块的字数清零重数。
    pub live_thinking: String,
    /// 后台子 agent（跑着的和刚结束的）。事件只在变化时推，面板靠它重建。
    pub tasks: Vec<riot_protocol::BackgroundTaskView>,
    /// 最近一轮的失败(见 `Meta::last_error`)。前端画在对话流末尾;
    /// 不在历史里,所以只能从这儿拿。None = 上一轮没失败,或已经开了新的一轮。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<riot_protocol::event::AgentError>,
    /// 有文件切片的用户提问 id。界面只在这些气泡上画回退。
    pub checkpoint_ids: Vec<String>,
    /// 最近一次 Restore 还能 Redo。
    pub redo_available: bool,
}

/// 一个子 agent 的会话（右侧抽屉的只读视图）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskHistoryOut {
    /// None = 内核不认识这个 id（重启后旧 id 失效）。
    pub task: Option<riot_protocol::BackgroundTaskView>,
    pub messages: Vec<Message>,
    /// 它派出去的子 agent（含更深层）。
    pub descendants: Vec<riot_protocol::BackgroundTaskView>,
}

/// 侧边栏需要知道的会话信息。**不含历史内容** —— 列表要快，内容按需拉。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    /// 这个会话绑定的项目根。创建后不会变。
    pub root: String,
    /// 会话的名字：手动改的优先；否则是模型按第一句话起的名字，起名之前
    /// （或没起出来）是第一句话的开头。还没说过话就是 None。
    pub title: Option<String>,
    /// 创建顺序号，前端按它排序。HashMap 不保序，这里必须自带。
    pub seq: u64,
    /// 会话级采样覆盖。前端刷新后靠它恢复参数面板的显示。
    pub sampling: crate::config::Sampling,
    /// 当前权限档（动手之前问不问）。从不是 `plan` —— 规划是另一个维度，
    /// 见 `planning`。
    ///
    /// 和 `sampling` 同理，但漏掉它的后果重得多：前端原先拿全局默认值
    /// 当显示值，于是用户切到「全部放行」后，composer 一重挂载就退回显示
    /// 「每次询问」，而宿主这边仍然是放行的 —— 用户以为每步都会问他，
    /// 实际全部静默放行。**权限状态的显示必须以宿主为准。**
    pub mode: riot_protocol::permission::PermissionMode,
    /// 在不在规划模式（工作方式）。和权限档各管各的：进出规划不动权限档，
    /// 换权限档也不动它。显示以宿主为准（理由同 `mode`）。
    pub planning: bool,
    /// 会话级思考策略。和 `sampling` 同理，前端刷新后靠它恢复显示。
    pub thinking: riot_protocol::ThinkingPolicy,
    /// 多任务模式。显示以宿主为准（理由同 `mode`）。
    pub multitask: bool,
    /// 会话级 Python 虚拟环境（venv 根目录）。None = 用宿主默认环境。
    pub python_venv: Option<String>,
    /// 会话级追加的系统提示词。None = 只用内置提示词。
    pub system_prompt: Option<String>,
    /// 这个会话用的服务方。显示和发轮都必须以它为准，不能拿全局
    /// `activeProvider` 顶替 —— 那会让 A 会话换模型把 B 也带走。
    pub provider: String,
    /// 这个会话用的模型。理由同 `provider`。
    pub model: String,
    /// 此刻有没有轮子在跑。侧栏靠它给后台忙碌的会话画指示点 ——
    /// 没订阅事件的会话，前端只有这一条途径知道它在干活。
    pub busy: bool,
    /// 回合停在等用户决定（权限确认、提问、表单）。侧栏画"等你处理"。
    pub awaiting_user: bool,
    /// 从哪个会话的哪一轮分叉出来的。侧栏画分叉记号，对话流在分叉点画
    /// 一条能点回原会话的分隔线。
    pub forked_from: Option<riot_store::ForkOrigin>,
    /// 创建时刻（Unix 毫秒）。原会话上列出分叉时显示。
    pub created_at_ms: u64,
}

/// 分叉的结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkOut {
    pub session: SessionInfo,
    /// 进 worktree 时，文件落到分叉点的结果。
    pub files: Option<riot_protocol::ForkFiles>,
    /// 进 worktree 时，原工作区未提交的状态带过去了多少。
    pub carried: Option<crate::worktree::Carried>,
}

/// 分叉确认框要的。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkPreviewOut {
    #[serde(flatten)]
    pub preview: riot_protocol::ForkPreview,
    /// worktree 模式会建的分支。None = 不是 git 仓库（或者还没有提交），
    /// worktree 那项不可选。
    pub branch: Option<String>,
}

/// 原会话没有标题时，worktree 分支名用它（`riot/fork-session`）。
const FORK_BRANCH_FALLBACK: &str = "session";

/// 一个会话的事件出口，带上它是"第几次订阅"。
///
/// 光存 `Channel` 不够 —— 见 [`AppState::attach_sink`]，宿主没法从两个
/// 并发到达的订阅里看出谁更新。
/// 一次订阅的登记。channel 本身交给会话保管（见
/// [`crate::session::SessionSink`]），这里只留判新旧用的序号。
struct Sink {
    /// 前端给的单调递增序号。只用来比新旧，不解释具体数值。
    epoch: u64,
}

/// 一个观看者的帧出口,连同它是"第几次订阅"。
///
/// 序号由前端给(bridge 的 `openBrowser`),用法和事件订阅的 [`Sink`] 一样:
/// 同一个观看者(桌面窗口就一个 key)先后发的 open / close 在宿主侧是几个
/// 并发任务,落地顺序没有保证。不带序号的话,晚到的旧 close 会把新订阅
/// 刚装上的通道摘掉、或者旧 open 用一条前端已经弃用的通道盖掉新的 ——
/// 两种终态下推流都对着空处走,面板永远停在「浏览器启动中…」。
/// dev 下 StrictMode 每次挂载都连发 open → close → open,三条一乱序就中。
struct FrameSink {
    epoch: u64,
    channel: Channel<InvokeResponseBody>,
}

/// 一个会话的浏览器面板此刻有哪些观看者。
///
/// 帧走 `Channel<InvokeResponseBody>`(二进制),标签变更走 `Channel<bool>`
/// (一声 ping);两张表分开是因为前端分两次订阅、退订时机也不同。
#[derive(Default)]
struct PanelHub {
    frames: HashMap<String, FrameSink>,
    tabs: HashMap<String, Channel<bool>>,
    /// 推流任务在跑。第一个观看者进来时起,最后一个走时停。
    streaming: bool,
    /// 第几条推流。每次起流加一;扇出任务和"迟到的停"都拿它认自己那条,
    /// 旧的一律不动新的(见 [`AppState::start_stream`])。
    epoch: u64,
    /// 起停互斥。起和停各自要"看一眼登记、再对浏览器发命令",两步之间
    /// 不能插进对方 —— 表锁不能跨 await 拿着,所以另配一把。
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl PanelHub {
    /// 装上一个观看者的帧出口。回 `false` 表示这是迟到的旧订阅(表里已经有
    /// 同观看者更新的一条),没有装上 —— 它的通道前端早已弃用,不能盖掉新的。
    fn attach(&mut self, viewer: &str, epoch: u64, channel: Channel<InvokeResponseBody>) -> bool {
        if self.frames.get(viewer).is_some_and(|s| s.epoch > epoch) {
            return false;
        }
        self.frames
            .insert(viewer.to_owned(), FrameSink { epoch, channel });
        true
    }

    /// 摘掉一个观看者的帧出口 —— 只摘序号对得上的那条,晚到的旧 close 碰到
    /// 新订阅的通道时什么都不动。回"摘完之后该不该停流"(没人看了,而流还
    /// 在推)。
    fn detach(&mut self, viewer: &str, epoch: u64) -> bool {
        if self.frames.get(viewer).is_some_and(|s| s.epoch == epoch) {
            self.frames.remove(viewer);
        }
        self.frames.is_empty() && self.streaming
    }
}

/// 桌面窗口自己作为观看者的 id。远程连接用 `remote:<连接号>`。
pub fn webview_viewer(label: &str) -> String {
    format!("webview:{label}")
}

/// 注册表里的一个会话:UI 元数据 + 会话设置。**宿主是这些字段的权威。**
///
/// 拆进程后这里没有 `Session` 本体 —— 运行时(历史、轮子、队列)在内核
/// 进程里,设置随每轮 TurnConfig 传过去,内核不自己存。
struct Meta {
    /// 这个会话绑定的项目根。创建后不变。
    root: PathBuf,
    /// 创建顺序号，前端按它排序。
    seq: u64,
    /// 创建时刻（Unix 毫秒）。进索引。
    created_at_ms: u64,
    /// 手动改的名字。有它就不再自动起名。
    custom_title: Option<String>,
    /// 第一句话起的名字。
    auto_title: Option<String>,
    sampling: crate::config::Sampling,
    /// 权限档。从不是 `Plan`（入口处都拆过了，见 `PermissionMode::split`）。
    mode: PermissionMode,
    /// 在不在规划模式。
    planning: bool,
    python_venv: Option<String>,
    system_prompt: Option<String>,
    thinking: riot_protocol::ThinkingPolicy,
    /// 这个会话用的服务方 / 模型。空 = 还没钉过，解析时回退全局默认。
    provider: String,
    model: String,
    /// 多任务模式（见 riot_protocol::TurnConfig::multitask）。
    multitask: bool,
    /// 分叉来源。进索引。
    forked_from: Option<riot_store::ForkOrigin>,
    /// 有没有轮子在跑(send_turn 置真,Done 事件清掉)。侧栏指示点用。
    busy: bool,
    /// 回合停在等用户决定(Done 带 AwaitingUser 置真,下一轮开始清掉)。
    /// 只在内存里:重启后由水合快照里还挂着的卡片补回来。
    awaiting_user: bool,
    /// 内核那边已经水合过这个会话。resume 是幂等的,这个标记只是省掉
    /// 每次操作前的一轮 RPC + 全量历史传输。
    hydrated: bool,
    /// 最近一轮的失败(有的话)。这是**会话状态**而不是对话内容:失败不进
    /// transcript(见 riot-core agent_loop「错误不进历史」),前端切回会话
    /// 时靠它把红卡画回末尾。下一轮一开始就清 —— 用户改好配置再发一句,
    /// 旧错误就该消失。只在内存里:重启后那句没有回答的提问重发即可。
    last_error: Option<riot_protocol::event::AgentError>,
}

impl Meta {
    /// 属于哪个项目。worktree 会话的根是 worktree 目录，但它属于原项目。
    fn project_root(&self) -> &Path {
        self.forked_from
            .as_ref()
            .and_then(|f| f.worktree.as_ref())
            .map_or(self.root.as_path(), |w| w.project_root.as_path())
    }

    fn worktree(&self) -> Option<&riot_protocol::ForkWorktree> {
        self.forked_from.as_ref().and_then(|f| f.worktree.as_ref())
    }

    fn title(&self) -> Option<String> {
        self.custom_title
            .clone()
            .or_else(|| self.auto_title.clone())
    }

    fn to_info(&self, id: &str) -> SessionInfo {
        SessionInfo {
            id: id.to_owned(),
            root: self.root.display().to_string(),
            title: self.title(),
            seq: self.seq,
            sampling: self.sampling,
            mode: self.mode,
            planning: self.planning,
            thinking: self.thinking,
            multitask: self.multitask,
            python_venv: self.python_venv.clone(),
            system_prompt: self.system_prompt.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            busy: self.busy,
            awaiting_user: self.awaiting_user,
            forked_from: self.forked_from.clone(),
            created_at_ms: self.created_at_ms,
        }
    }

    fn to_persisted(&self, id: &str) -> crate::persist::PersistedSession {
        crate::persist::PersistedSession {
            id: id.to_owned(),
            root: self.root.display().to_string(),
            seq: self.seq,
            created_at_ms: self.created_at_ms,
            custom_title: self.custom_title.clone(),
            auto_title: self.auto_title.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            mode: self.mode,
            planning: self.planning,
            sampling: self.sampling,
            python_venv: self.python_venv.clone(),
            system_prompt: self.system_prompt.clone(),
            thinking: self.thinking,
            multitask: self.multitask,
            forked_from: self.forked_from.clone(),
        }
    }
}

/// 一个会话在轮次之外、后台任务还在干活的那段时间。
///
/// 应用"谁改的"按"哪个会话的一轮里改的"认（见 [`AppState::settle_turn_apps`]），
/// 而后台子 agent 是在派它的那一轮结束之后才干活的。这段时间里它改的应用
/// 不属于任何一轮，得另外记着：从哪一刻起算、接着算这个会话在改的是哪些。
/// 见 [`AppState::note_background_task`]。
struct BgWindow {
    /// 从什么时刻起的改动算这个会话的（上一轮结束的时刻）。
    since_ms: u64,
    /// 上一轮点过名的应用：后台任务多半接着改它们，别的会话结束时要让。
    apps: HashSet<String>,
}

struct Inner {
    /// 配置文件的位置。
    ///
    /// `[约束]` 不要在 `AppState` 里直接调 [`crate::config::save`] ——
    /// 那个函数写的是真实路径，而 `AppState` 的方法是有单元测试的。
    /// 走这个字段，测试才能把它指到临时目录。
    ///
    /// 这条是踩出来的：`remove_project` 曾经直接调 `config::save`，
    /// 于是每跑一次 `cargo test`，开发机上的 `config.json` 就被测试里
    /// 那份空配置覆盖一次。
    config_path: PathBuf,
    /// 会话持久化目录（transcript JSONL + index.json）。从 `config_path`
    /// 推导 —— 同一条"测试能指到临时目录"的线。
    sessions_dir: PathBuf,
    /// transcript 只读入口。transcript 由**内核进程**写;宿主只在启动时
    /// 用它做索引重建(内核还没起,读安全),以及内核不在时删除兜底。
    transcripts: Arc<riot_store::Transcripts>,
    /// 内核 RPC 客户端。会话运行时全在它背后的内核进程里。
    kernel: KernelClient,
    /// session_id → 观看者 → 事件出口登记。同一观看者重复订阅取 epoch
    /// 最大的那个;不同观看者(桌面窗口、各个远程连接)各有一条,事件
    /// 广播给所有人。
    sinks: Mutex<HashMap<String, HashMap<String, Sink>>>,
    /// 浏览器面板的观看者表。画面帧和标签变更从 HostBrowser 出来只有一份,
    /// 这里按观看者扇出;最后一个观看者离开才真正停推流。见
    /// [`AppState::browser_open_for`]。
    panel_hubs: Mutex<HashMap<String, PanelHub>>,
    /// session_id → 登记的会话。
    ///
    /// [约束] 每个会话在创建时绑定自己的项目根，之后不变。没有全局
    /// "当前工作区"—— 那个概念上一版有过，后果是换目录后旧会话
    /// 继续往旧目录写文件。多项目并行下它根本没法定义清楚。
    sessions: Mutex<HashMap<String, Meta>>,
    config: Mutex<Option<AppConfig>>,
    seq: AtomicU64,
    /// 索引写盘互斥。快照和写文件必须在同一临界区：否则两次并发保存
    /// 可能让旧快照后落盘，一次变更就这么静默丢了。
    index_lock: Mutex<()>,
    /// 终端面板。应用级：终端跟着应用走不跟着会话走（见 term.rs）。
    /// M-B3 反向 RPC 后,内核的终端工具经宿主服务端操作同一个面板。
    terminals: crate::term::Terminals,
    /// 会话的面板浏览器(HostBrowser)。会话级、**宿主持有** —— 面板的
    /// screencast / 输入转发是宿主能力,浏览器进程完全归宿主。
    /// M-B3 反向 RPC 后,内核的浏览器工具经宿主服务端用同一个实例。
    browsers: Mutex<HashMap<String, Arc<crate::browser::access::HostBrowser>>>,
    /// 那一个共享的浏览器进程。`None` = 这个构建没打包浏览器。
    ///
    /// `[约束]` 全应用只能有一个。profile 目录只有一份,而 CEF 在它上面有
    /// 进程单例锁 —— 建第二个 hub 就等于让第二个进程去抢那把锁,而抢输的
    /// 那个是**静默退出**的(见 `browser::hub` 的模块注释)。
    browser_hub: Option<Arc<crate::browser::hub::BrowserHub>>,
    /// 环境告警的去重表（env.snapshot 用）。见 `env_probe`。
    env_alerts: crate::env_probe::AlertSeen,
    /// 定时任务：任务表 + 运行认领 + 启动时发现的错过。
    /// 落盘（schedules.json）在拿着这把锁时同步做 —— 和 index_lock 同一条
    /// "快照与写盘一个临界区"的规矩，否则并发保存会让旧快照后落盘。
    schedules: Mutex<SchedState>,
    /// 全局事件（侧栏会话表、定时任务）。桌面窗口那边由 setup 起一个任务
    /// 转成 `app.emit`，每条远程连接各订一份转成 Event 帧。没人订（单元
    /// 测试）时 send 失败，静默丢掉。
    events: tokio::sync::broadcast::Sender<HostEvent>,
    /// 准备好、等用户在确认页点头的插件安装。令牌 → 待装。用户点"取消"
    /// 或关掉设置时收掉临时目录。
    pending_installs: Mutex<HashMap<String, crate::plugins::Pending>>,
    /// 最近一次拉到的市场清单。设置页列插件时拿它标"可升级"，不为此再
    /// 走一次网络。
    market_cache: Mutex<Option<Vec<crate::plugins::Marketplace>>>,
    /// 正在被卸载 / 升级的插件：它们带的 MCP 服务器这段时间不该跑。
    /// `reconcile_mcp` 把这里面的插件从清单里摘掉，于是动目录期间别处触发
    /// 的一次 reconcile（用户顺手保存了一下设置）也不会把进程拉回来。
    /// 见 [`AppState::quiesce_plugin_mcp`]。
    mcp_quiesced: Mutex<HashSet<String>>,
    /// `env` 里引用了还没配的环境变量、因此没有启动的 MCP 服务器：
    /// id → 缺的变量名。内核不知道它们，状态由宿主补报。
    mcp_env_missing: Mutex<Vec<(String, Vec<String>)>>,
    /// 会话这一轮从什么时刻开始（毫秒）。轮次结束时据此找出这一轮改过的
    /// 应用、各存一版（见 [`crate::apps::snapshot_touched`]）。
    turn_starts: Mutex<HashMap<String, u64>>,
    /// 会话这一轮的工具调用动过哪些应用（会话 id → 应用 id）。一轮结束存版本
    /// 时据此分清是谁改的：别的还在跑的会话正在改的应用，不算到先结束的这个
    /// 头上（见 [`AppState::apps_left_to_others`]）。一轮结束就清。
    turn_apps: Mutex<HashMap<String, HashSet<String>>>,
    /// 会话里用户最近说的那句话。一轮结束给改过的应用存版本时写进版本说明
    /// （见 [`crate::apps::said_excerpt`]）—— 版本页靠它区分每一版改了什么。
    turn_said: Mutex<HashMap<String, String>>,
    /// 会话 → 它还在跑的后台子 agent（见 [`AppState::note_background_task`]）。
    bg_tasks: Mutex<HashMap<String, HashSet<String>>>,
    /// 轮次之外还有后台任务在干活的会话（见 [`BgWindow`]）。
    bg_windows: Mutex<HashMap<String, BgWindow>>,
    /// 应用运行时：界面地址的令牌、服务端进程（见 app_host）。
    app_host: crate::app_host::AppHost,
    /// 音视频地址的票（见 media）。
    media: crate::media::Tickets,
    /// 要不要请模型起名：会话的标题（[`AppState::spawn_title_suggestion`]）、
    /// 应用每一版的名字（[`AppState::name_app_versions`]）。`riot exec` 不要：
    /// 一次性运行，没有侧栏也没有版本页，名字没人看，那些请求白花。
    name_sessions: bool,
    /// 正在给哪些应用的版本起名（应用 id）。同一个应用同时只跑一趟 —— 一轮
    /// 结束和打开版本页会同时来，各问一遍就是同一版花两次请求。
    naming_apps: std::sync::Mutex<HashSet<String>>,
    /// 这次运行里问过模型、没起出来的版本（应用 id, 提交号）。不反复问：
    /// 每开一次版本页就为同一批起不出名字的版本再花一轮请求，没有意义。
    naming_failed: Mutex<HashSet<(String, String)>>,
}

/// 定时任务的内存状态。
#[derive(Default)]
struct SchedState {
    tasks: Vec<crate::schedule::PersistedTask>,
    /// 正在跑的任务：session_id → task_id。[`HostNotice::Done`] 按它认领
    /// "这轮结束是不是某个定时任务跑完了"。
    running: HashMap<String, String>,
    /// 启动时发现的错过运行。前端确认（补跑或算了）后清空。
    missed: Vec<MissedRun>,
}

impl Inner {
    fn at(config_path: PathBuf) -> Self {
        let sessions_dir = config_path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("sessions");
        Self::at_dirs(config_path, sessions_dir, true)
    }

    /// `interactive = false`：一次性的无界面运行（`riot-server exec`）。
    ///
    /// - 不挂浏览器：浏览器 profile 有进程单例锁，和开着的桌面版抢会让其中
    ///   一个静默失去浏览器。
    /// - 不请模型给会话起名：没有侧栏，名字没人看。
    fn at_dirs(config_path: PathBuf, sessions_dir: PathBuf, interactive: bool) -> Self {
        let browser = interactive;
        let kernel_exe = crate::kernel::locate_kernel().unwrap_or_else(|e| {
            // 起不来的时候报错在 ensure_running(第一次真正用到内核时),
            // 这里只留日志 —— 纯本地操作(建会话、看列表)不该被它挡住。
            tracing::warn!("{e}");
            PathBuf::new()
        });
        // 建 hub 不起进程（惰性启动），所以放在这里不花什么钱。
        let browser_hub = if browser {
            make_browser_hub(&config_path)
        } else {
            None
        };
        Self {
            transcripts: Arc::new(riot_store::Transcripts::new(&sessions_dir)),
            kernel: KernelClient::new(kernel_exe, sessions_dir.clone()),
            sessions_dir,
            config_path,
            sinks: Mutex::default(),
            panel_hubs: Mutex::default(),
            sessions: Mutex::default(),
            config: Mutex::default(),
            seq: AtomicU64::default(),
            index_lock: Mutex::default(),
            terminals: crate::term::Terminals::default(),
            browsers: Mutex::default(),
            browser_hub,
            env_alerts: crate::env_probe::AlertSeen::default(),
            schedules: Mutex::default(),
            events: tokio::sync::broadcast::channel(EVENT_BUS_CAPACITY).0,
            pending_installs: Mutex::default(),
            market_cache: Mutex::default(),
            mcp_quiesced: Mutex::default(),
            mcp_env_missing: Mutex::default(),
            turn_starts: Mutex::default(),
            turn_apps: Mutex::default(),
            turn_said: Mutex::default(),
            bg_tasks: Mutex::default(),
            bg_windows: Mutex::default(),
            app_host: crate::app_host::AppHost::default(),
            media: crate::media::Tickets::default(),
            name_sessions: interactive,
            naming_apps: std::sync::Mutex::default(),
            naming_failed: Mutex::default(),
        }
    }
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl AppState {
    /// 启动入口：从磁盘恢复上次的会话表。
    pub fn restore() -> Self {
        Self::restore_at(crate::config::config_path())
    }

    /// 从指定配置路径恢复。路径参数化是为了能测（同 `config::load_at` 的
    /// 理由;pub 是给集成测试用 —— 它们在 tests/ 目录里是外部 crate）。
    ///
    /// 同步执行且不碰任何锁 —— 它跑在 Tauri runtime 起来之前。会话表在
    /// 构造 `Inner` 时整体塞入，历史留给各会话惰性水合。
    ///
    /// `[约束]` root 目录已经不存在的会话**照样恢复**。目录没了不等于对话
    /// 没价值 —— 历史仍然可读，工具会在使用时报真实错误；跳过它的话，
    /// 下一次索引落盘会把它永久抹掉，用户连历史都找不回。
    pub fn restore_at(config_path: PathBuf) -> Self {
        Self::restore_inner(Inner::at(config_path))
    }

    /// `riot-server exec` 的宿主：配置和密钥照常读 `config_path` 那一份，
    /// 会话放进单独的 `sessions_dir`，不挂浏览器。
    ///
    /// `[约束]` 会话目录必须分开。会话索引是整份重写的，和一个开着的
    /// 桌面版共用同一个目录时，两边会互相抹掉对方新建的会话。
    pub fn restore_exec(config_path: PathBuf, sessions_dir: PathBuf) -> Self {
        Self::restore_inner(Inner::at_dirs(config_path, sessions_dir, false))
    }

    fn restore_inner(inner: Inner) -> Self {
        let index = crate::persist::load(&inner.sessions_dir, &inner.transcripts);
        // 老索引没有 provider/model。按**此刻**的全局默认钉进每个会话，
        // 之后各自独立 —— 不钉的话它们继续继承 live 全局，A 换模型 B 跟着跳。
        let (cfg, _) = crate::config::load_at(&inner.config_path);
        let default_provider = cfg.active_provider.clone();
        let default_model = cfg.active_model.clone();

        let mut map = HashMap::new();
        let mut browsers_map = HashMap::new();
        let mut next_seq = 0u64;
        let mut stamped = false;
        for p in index.sessions {
            next_seq = next_seq.max(p.seq + 1);
            if let Some(b) = make_browser(inner.browser_hub.as_ref()) {
                browsers_map.insert(p.id.clone(), b);
            }
            let provider = if p.provider.is_empty() {
                stamped |= !default_provider.is_empty();
                default_provider.clone()
            } else {
                p.provider
            };
            let model = if p.model.is_empty() {
                stamped |= !default_model.is_empty();
                default_model.clone()
            } else {
                p.model
            };
            map.insert(
                p.id.clone(),
                Meta {
                    // 索引可能是修掉 verbatim 前缀之前写的，恢复时归一化，
                    // 让老会话回到真实项目的分组下。
                    root: crate::fence::strip_verbatim(PathBuf::from(&p.root)),
                    seq: p.seq,
                    created_at_ms: p.created_at_ms,
                    custom_title: p.custom_title,
                    auto_title: p.auto_title,
                    sampling: p.sampling,
                    // 旧索引里"规划"写在权限档的位置上：拆开。那时没有地方记
                    // 进规划前用的是哪一档，权限档按最严的算。
                    mode: p.mode.split().0,
                    planning: p.planning || p.mode.split().1,
                    python_venv: p.python_venv,
                    system_prompt: p.system_prompt,
                    thinking: p.thinking,
                    provider,
                    model,
                    multitask: p.multitask,
                    forked_from: p.forked_from,
                    busy: false,
                    awaiting_user: false,
                    hydrated: false,
                    last_error: None,
                },
            );
        }
        if stamped {
            let mut sessions: Vec<_> = map.iter().map(|(id, m)| m.to_persisted(id)).collect();
            sessions.sort_by_key(|p| p.seq);
            if let Err(e) = crate::persist::save(
                &inner.sessions_dir,
                &crate::persist::SessionIndex { sessions },
            ) {
                tracing::warn!(error = %e, "升级钉会话模型没写进索引，下次启动还会再钉一次");
            }
        }
        if !map.is_empty() {
            tracing::info!(count = map.len(), "从磁盘恢复了 {} 个会话", map.len());
        }

        // 定时任务表：读 + 启动对账。错过的到点收进清单等用户决定，
        // 任务表本身修到面向未来的状态（见 schedule::reconcile_on_start）。
        let mut book = crate::schedule::load(&inner.sessions_dir);
        let (missed, dirty) =
            crate::schedule::reconcile_on_start(&mut book.tasks, crate::schedule::now_ms());
        if dirty && let Err(e) = crate::schedule::save(&inner.sessions_dir, &book) {
            tracing::warn!(error = %e, "任务表对账结果没写盘，下次启动会重报一遍错过");
        }
        if !missed.is_empty() {
            tracing::info!(
                count = missed.len(),
                "{} scheduled task(s) were missed while the app was closed",
                missed.len()
            );
        }

        Self(Arc::new(Inner {
            sessions: Mutex::new(map),
            seq: AtomicU64::new(next_seq),
            browsers: Mutex::new(browsers_map),
            schedules: Mutex::new(SchedState {
                tasks: book.tasks,
                running: HashMap::new(),
                missed,
            }),
            ..inner
        }))
    }

    /// 起一个任务消费内核事件里宿主也关心的那几件(busy / mode),并注入
    /// 反向请求(终端/浏览器)的处理端。
    /// Tauri setup 时调一次 —— `restore` 是同步的,不能在那里 spawn。
    ///
    /// `[约束]` 这里必须用 [`crate::ipc::spawn`],不能用裸 `tokio::spawn`,
    /// 理由见那边。
    pub fn spawn_host_bridge(&self) {
        self.0
            .kernel
            .set_host_service(Arc::new(HostCalls(self.clone())));
        let Some(mut rx) = self.0.kernel.take_host_notices() else {
            return;
        };
        let state = self.clone();
        crate::ipc::spawn(async move {
            while let Some(n) = rx.recv().await {
                match n {
                    HostNotice::Started { session_id } => {
                        if let Some(m) = state.0.sessions.lock().await.get_mut(&session_id) {
                            m.busy = true;
                            m.awaiting_user = false;
                            // 新一轮开始,上一轮的失败就过时了(不论这轮是谁发起的)。
                            m.last_error = None;
                        }
                        state.open_turn_window(&session_id).await;
                        // busy 不进索引，但侧栏指示点要跨观看者跟上。
                        state.emit_sessions_changed();
                    }
                    HostNotice::Done {
                        session_id,
                        error,
                        awaiting,
                    } => {
                        if let Some(m) = state.0.sessions.lock().await.get_mut(&session_id) {
                            m.busy = false;
                            m.awaiting_user = awaiting;
                            m.last_error = error;
                        }
                        state.emit_sessions_changed();
                        // 这轮改过的应用各存一版，说明记这个会话和用户这一轮说的话。
                        // 往前留两秒：Started 通知到这里有延迟，文件时间戳也有粒度。
                        // 存了版本的（代码变了）、服务端在跑的，重启它；然后告诉
                        // 界面 —— 应用列表、对话里的应用更新条都要等版本存完才
                        // 读得到，不能在「一轮结束」那一下就去拉。
                        //
                        // "改过"按文件的修改时刻认，说不出是谁改的：别的还在跑的
                        // 会话正在改的应用让给它，不算到这个先结束的会话头上。
                        if let Some((since, not_mine)) = state.close_turn_window(&session_id).await {
                            state.spawn_app_snapshot(&session_id, since, not_mine);
                        }
                        // 模型这轮开来查数据、渲染截图的页，用户一眼没看过，
                        // 收掉 —— 每页是一个几十 MB、脚本照跑的 CEF browser。
                        // 另起任务：关页要等 CDP，别堵着这条通知循环。
                        if let Some(b) = state.browser_of(&session_id).await {
                            crate::ipc::spawn(async move { b.close_scratch().await });
                        }
                        // 这轮结束可能是某个定时任务跑完了：认领、通知、广播。
                        // 停在等用户决定的不算跑完：认领留着，续跑结束再收尾。
                        if awaiting {
                            state.wait_schedule_run(&session_id).await;
                        } else {
                            state.finish_schedule_run(&session_id).await;
                        }
                    }
                    HostNotice::ToolCalled {
                        session_id,
                        tool,
                        input,
                    } => state.note_tool_call(&session_id, tool, input).await,
                    HostNotice::BackgroundTask {
                        session_id,
                        task_id,
                        running,
                    } => state.note_background_task(&session_id, task_id, running).await,
                    HostNotice::ModeChanged {
                        session_id,
                        mode,
                        planning,
                    } => {
                        if let Some(m) = state.0.sessions.lock().await.get_mut(&session_id) {
                            (m.mode, m.planning) = (mode.split().0, planning || mode.split().1);
                        }
                        // 持久化:不记的话下一轮 TurnConfig 又把旧的传回去。
                        state.persist_index().await;
                    }
                    HostNotice::PromptWithdrawn {
                        session_id,
                        session_empty,
                    } => {
                        if !session_empty {
                            continue;
                        }
                        // 自动标题是从这句话取的(send_turn 里定的),而它现在
                        // 回到输入框了。不撤的话侧边栏留着一句从没发出去的
                        // 话当名字,之后真正的第一句也改不动它 —— 标题只定
                        // 一次。手动改过名的不动:那是用户自己起的。
                        {
                            let mut g = state.0.sessions.lock().await;
                            match g.get_mut(&session_id) {
                                Some(m) if m.auto_title.is_some() => m.auto_title = None,
                                _ => continue,
                            }
                        }
                        state.persist_index().await;
                    }
                    HostNotice::KernelGone => {
                        // 重启后的内核是一张白纸:所有会话都要重新水合,
                        // 也没有任何轮子还在跑。
                        for m in state.0.sessions.lock().await.values_mut() {
                            m.hydrated = false;
                            m.busy = false;
                        }
                        // 跑着的定时任务也随内核没了。不清的话那些 Done
                        // 永远不来，认领表里的条目就永远挂着。
                        state.0.schedules.lock().await.running.clear();
                        // 同理：没有界面在看的会话收不到补发的 Done，它们的
                        // "这一轮正在改哪些应用"留着的话，别的会话之后再改
                        // 这些应用就一直被让给一个早就不在跑的轮次。
                        state.0.turn_starts.lock().await.clear();
                        state.0.turn_apps.lock().await.clear();
                        state.0.bg_tasks.lock().await.clear();
                        state.0.bg_windows.lock().await.clear();
                        state.emit_sessions_changed();
                    }
                    HostNotice::KernelRestarted => {
                        // 另起任务：reconcile 要发 RPC，而这个循环还得接着收通知。
                        let s = state.clone();
                        crate::ipc::spawn(async move { s.reconcile_mcp().await });
                    }
                }
            }
        });
    }

    /// 发一个内核 RPC,错误统一转 [`HostError`]。
    async fn kernel_call(&self, req: RpcRequest) -> HostResult<RpcResponse> {
        self.0.kernel.call(req).await.map_err(HostError::from)
    }

    /// 设置页的一次探测（`probe.*`）。只认 `Probed` 应答。
    pub async fn probe(&self, req: RpcRequest) -> HostResult<riot_protocol::rpc::ProbeOutcome> {
        match self.kernel_call(req).await? {
            RpcResponse::Probed { outcome } => Ok(outcome),
            _ => Err(HostError::from(ui_error!("host.kernel.unexpectedReply"))),
        }
    }

    /// 确保内核那边有这个会话的活体(没有就从 transcript 水合)。
    /// 只对"要碰运行时"的操作调用;纯登记操作(改名、改设置)不需要。
    async fn ensure_hydrated(&self, session_id: &str) -> HostResult<()> {
        let (root, hydrated) = {
            let g = self.0.sessions.lock().await;
            let m = g.get(session_id).ok_or(HostError::NoSession)?;
            (m.root.clone(), m.hydrated)
        };
        if hydrated {
            return Ok(());
        }
        self.kernel_call(RpcRequest::SessionResume {
            session_id: sid(session_id),
            cwd: root,
        })
        .await?;
        if let Some(m) = self.0.sessions.lock().await.get_mut(session_id) {
            m.hydrated = true;
        }
        Ok(())
    }

    /// 配置和持久化都指向 `p` 所在目录而不是用户真实的配置目录。**只给测试用。**
    #[cfg(test)]
    pub(crate) fn with_config_path(p: PathBuf) -> Self {
        Self::restore_at(p)
    }

    /// 挂上事件出口。`epoch` 是前端的订阅序号，越大越新。
    ///
    /// `[约束]` **迟到的旧订阅必须丢弃，不能覆盖新的。**
    ///
    /// 前端一次挂载会连着发两次订阅（React StrictMode 在开发模式下把
    /// effect 跑两遍：挂载 → 卸载 → 再挂载），两个 `subscribe_session`
    /// 命令各自是一个 async 任务，谁先拿到锁**没有保证**。要是第一次
    /// 那个后落地，宿主就把出口指向了一个前端已经弃用的 channel。
    ///
    /// 那种状态没有任何报错:`send_turn` 查得到出口所以照常返回，整轮
    /// 也照常跑完、历史照常落盘，`Channel::send` 更不会失败（宿主无从
    /// 知道 JS 那头已经不听了）。用户看到的就是**发完消息永远转圈**，
    /// 切走再切回来却能看到完整回复。
    ///
    /// 返回 `false` 表示这次订阅因为过期被忽略了。
    ///
    /// `viewer` 是谁在看:桌面窗口一个 id,每条远程连接各一个。epoch 只在
    /// **同一观看者**内比较 —— 桌面和网页各自从零计数,跨着比没有意义。
    pub async fn attach_sink(
        &self,
        viewer: &str,
        session_id: String,
        epoch: u64,
        channel: Channel<AgentEvent>,
    ) -> bool {
        let mut g = self.0.sinks.lock().await;
        if let Some(cur) = g.get(&session_id).and_then(|v| v.get(viewer))
            && cur.epoch > epoch
        {
            // 不在这里 or_default 建空表:被拒的订阅不该让 require_sink
            // 以为"有人在听"。
            return false;
        }
        // `[约束]` 正在跑的轮子也要换到新 channel 上。
        //
        // 分发点在 KernelClient 的 sinks 表(事件从内核 stdout 流进来时
        // 现查),换表即换出口 —— 不换的话这一轮剩下的事件(包括结束)
        // 全发给没人听的旧 channel,界面就永远停在"它正在做事"。
        self.0
            .kernel
            .attach_sink(&session_id, viewer, channel)
            .await;
        g.entry(session_id)
            .or_default()
            .insert(viewer.to_owned(), Sink { epoch });
        true
    }

    /// 一个观看者走了(远程连接断开):摘掉它在所有会话、终端、浏览器面板
    /// 上的出口。桌面窗口不调这个 —— 它活到进程结束。
    ///
    /// 不摘的话,断掉的连接留下的 Channel 会让 `require_sink` 继续认为
    /// "有人在听",而浏览器面板的推流也不会因为最后一个人走了而停下。
    pub async fn detach_viewer(&self, viewer: &str) {
        {
            let mut g = self.0.sinks.lock().await;
            g.retain(|_, viewers| {
                viewers.remove(viewer);
                !viewers.is_empty()
            });
        }
        self.0.kernel.detach_viewer(viewer).await;
        self.0.terminals.detach_viewer(viewer);

        // 浏览器面板:这个观看者关掉的那些会话里,谁成了空场就停推流。
        let orphaned: Vec<String> = {
            let mut hubs = self.0.panel_hubs.lock().await;
            let mut out = Vec::new();
            for (sid, hub) in hubs.iter_mut() {
                hub.frames.remove(viewer);
                hub.tabs.remove(viewer);
                if hub.frames.is_empty() && hub.streaming {
                    out.push(sid.clone());
                }
            }
            out
        };
        for sid in orphaned {
            self.stop_stream_if_idle(&sid).await;
        }
    }

    /// 起这个会话的推流:开一条帧通道、起扇出任务、让浏览器开始 screencast。
    ///
    /// `[约束]` 全程拿着会话的 `gate`,和 [`Self::stop_stream_if_idle`] 互斥。
    /// 没有这把锁时踩过一个真实的竞态:手机端断线重连,旧连接的
    /// `detach_viewer` 判定"没人看了"后**放开表锁**再去停推流,而新连接的
    /// `browser_open_for` 恰好挤在中间把推流起了起来 —— 随后那次迟到的
    /// stop 把它掐掉,`frames` 被清空、扇出任务悄悄退出,可 `streaming`
    /// 还挂着 true。之后每个观看者进来都走"已经在推、补一帧"那条路,而
    /// 根本没有流可补,面板永远停在「浏览器启动中…」。
    ///
    /// 扇出任务本身也自愈:帧通道被浏览器那头放掉(进程重开、别处停了流)
    /// 时,它把 `streaming` 收回 false;还有人在看就立刻重起一条。
    ///
    /// 回 `true` 表示这一次真的起了一条新流;`false` 是"已经在推"或"没人看"。
    /// 新观看者靠它决定要不要让浏览器补发一帧(见 [`Self::browser_open_for`])。
    ///
    /// 返回装箱的 future:扇出任务里会再调一次自己(自愈重起),async fn
    /// 直接递归会让 future 类型无限嵌套,编译器也判不出 Send。
    fn start_stream<'a>(
        &'a self,
        session_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = HostResult<bool>> + Send + 'a>> {
        Box::pin(self.start_stream_inner(session_id))
    }

    async fn start_stream_inner(&self, session_id: &str) -> HostResult<bool> {
        let b = self.panel_browser(session_id).await?;
        let gate = self.panel_gate(session_id).await;
        let _g = gate.lock().await;

        let epoch = {
            let mut hubs = self.0.panel_hubs.lock().await;
            let hub = hubs.entry(session_id.to_owned()).or_default();
            if hub.streaming {
                // 排队等锁的时候别人已经起好了。
                return Ok(false);
            }
            if hub.frames.is_empty() {
                // 等锁期间观看者全走了,没必要对着空处编码。
                return Ok(false);
            }
            hub.streaming = true;
            hub.epoch += 1;
            hub.epoch
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::browser::access::Frame>();
        let state = self.clone();
        let sid = session_id.to_owned();
        // 帧从 tokio 通道转到各观看者的 Channel。中间这一跳是必要的:
        // 帧的产生方在浏览器进程那头的读循环里,不认识观看者。
        tokio::spawn(async move {
            while let Some(mut f) = rx.recv().await {
                // 只推最新的一帧。通道是无界的,前端一旦消化得慢,积压的
                // 每一帧都还要过一遍 webview —— 追着播放旧帧只会让画面越来
                // 越落后于手上的操作。滚动要的是"跟手",不是"一帧不落"。
                while let Ok(newer) = rx.try_recv() {
                    f = newer;
                }
                let mut buf = Vec::with_capacity(8 + f.data.len());
                buf.extend_from_slice(&f.width.to_le_bytes());
                buf.extend_from_slice(&f.height.to_le_bytes());
                buf.extend_from_slice(&f.data);
                let mut hubs = state.0.panel_hubs.lock().await;
                let Some(hub) = hubs.get_mut(&sid) else {
                    return;
                };
                if hub.epoch != epoch {
                    // 已经有更新的一条流接手,这条是旧的,安静退出。
                    return;
                }
                let mut dead = Vec::new();
                for (v, sink) in hub.frames.iter() {
                    if sink
                        .channel
                        .send(InvokeResponseBody::Raw(buf.clone()))
                        .is_err()
                    {
                        dead.push(v.clone());
                    }
                }
                for v in dead {
                    hub.frames.remove(&v);
                }
                if hub.frames.is_empty() {
                    // 所有出口都死了(连接全断)。停推流,别对着空处编码。
                    drop(hubs);
                    state.stop_stream_if_idle(&sid).await;
                    return;
                }
            }
            // 帧通道被浏览器那头放掉了:进程重开、或别处调了 stop。这条流
            // 已经死了,登记要跟上,否则下一个观看者会被当成"已经在推"。
            let restart = {
                let mut hubs = state.0.panel_hubs.lock().await;
                match hubs.get_mut(&sid) {
                    Some(hub) if hub.epoch == epoch => {
                        hub.streaming = false;
                        !hub.frames.is_empty()
                    }
                    _ => false,
                }
            };
            if restart {
                // 还有人在看:重起一条。失败只记日志 —— 观看者下一次
                // open/resize 还会再试。
                if let Err(e) = state.start_stream(&sid).await {
                    tracing::warn!(error = %e, "浏览器推流断了,重起失败");
                }
            }
        });

        if let Err(e) = b.start_screencast(tx).await {
            let mut hubs = self.0.panel_hubs.lock().await;
            if let Some(hub) = hubs.get_mut(session_id)
                && hub.epoch == epoch
            {
                hub.streaming = false;
            }
            return Err(HostError::Browser(e));
        }
        Ok(true)
    }

    /// 没人看了就停推流。拿着会话的 `gate` 再复核一次 —— 等锁期间可能
    /// 有新观看者把流起了起来,那就什么都不做。
    async fn stop_stream_if_idle(&self, session_id: &str) {
        let gate = self.panel_gate(session_id).await;
        let _g = gate.lock().await;
        {
            let mut hubs = self.0.panel_hubs.lock().await;
            let Some(hub) = hubs.get_mut(session_id) else {
                return;
            };
            if !hub.frames.is_empty() || !hub.streaming {
                return;
            }
            hub.streaming = false;
        }
        // 会话已经没了也算成功:用户关窗口时两件事同时发生,报错没有意义。
        if let Ok(b) = self.panel_browser(session_id).await {
            b.stop_screencast().await;
        }
    }

    /// 会话推流起停的互斥锁。从表里克隆出来再拿,别在表锁里 await。
    async fn panel_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut hubs = self.0.panel_hubs.lock().await;
        Arc::clone(&hubs.entry(session_id.to_owned()).or_default().gate)
    }

    /// 浏览器面板:这个观看者开始看画面。回标签栏状态(理由见 lib.rs 的
    /// `browser_open`)。
    ///
    /// 第一个观看者进来才真的起 screencast;之后进来的加进扇出表,再让
    /// 浏览器补发一帧,免得静态页面上新观看者一直黑着。
    /// 帧格式:8 字节小端头(宽、高,各 u32,CSS 像素)+ JPEG 字节。
    ///
    /// `epoch` 是这次订阅的序号(见 [`FrameSink`])。表里同一观看者已经有
    /// 更新的一条时,这一次是**迟到的旧 open**:它的通道前端早已弃用,不能
    /// 拿它盖掉新的,也不该去动推流 —— 那是新订阅的事。只回一份状态让调用
    /// 方正常收尾。
    ///
    /// `[约束]` "起流还是补帧"的判断不能在表锁里看一眼 `streaming` 就定。
    /// 看完再决定,两步之间可能插进一次 stop;而且正在起的那条流要一秒
    /// (等浏览器进程、开页),这时候补帧和取状态都是空的。统一交给
    /// [`Self::start_stream`]:它拿着 `gate` 判"已经在推",等到在途的起停
    /// 结束才回来 —— 回来时标签页已经开好,状态是真的,补帧也补得到。
    pub async fn browser_open_for(
        &self,
        viewer: &str,
        epoch: u64,
        session_id: &str,
        on_frame: Channel<InvokeResponseBody>,
    ) -> HostResult<crate::browser::access::PanelState> {
        let b = self.panel_browser(session_id).await?;
        let attached = self
            .0
            .panel_hubs
            .lock()
            .await
            .entry(session_id.to_owned())
            .or_default()
            .attach(viewer, epoch, on_frame);
        if !attached {
            return b.state().await.map_err(HostError::Browser);
        }

        match self.start_stream(session_id).await {
            Ok(true) => {}
            // 推流已经在跑:新来的这位要等页面自己变化才会收到第一帧,
            // 静态页面上就是一直黑着。补发一帧,让它立刻有画面 —— 手机端
            // 重连时桌面多半还开着面板,走的正是这条路。
            Ok(false) => b.refresh_screencast().await,
            Err(e) => {
                let mut hubs = self.0.panel_hubs.lock().await;
                // 只摘自己那条。等起流的这段时间里新一次订阅可能已经落地。
                if let Some(hub) = hubs.get_mut(session_id)
                    && hub.frames.get(viewer).is_some_and(|s| s.epoch == epoch)
                {
                    hub.frames.remove(viewer);
                }
                return Err(e);
            }
        }
        b.state().await.map_err(HostError::Browser)
    }

    /// 浏览器面板:这个观看者不看了。最后一个走的才真的停编码。
    ///
    /// 只摘 `epoch` 对得上的那条(见 [`FrameSink`]):晚到的旧 close 碰到的是
    /// 新订阅刚装上的通道,摘掉它等于把正在看的人的画面停掉。
    pub async fn browser_close_for(
        &self,
        viewer: &str,
        epoch: u64,
        session_id: &str,
    ) -> HostResult<()> {
        let idle = self
            .0
            .panel_hubs
            .lock()
            .await
            .get_mut(session_id)
            .is_some_and(|hub| hub.detach(viewer, epoch));
        if idle {
            self.stop_stream_if_idle(session_id).await;
        }
        Ok(())
    }

    /// 浏览器面板:订阅标签清单变更。重新订阅替换自己那条;不设退订(理由
    /// 见 lib.rs 的 `browser_watch_tabs`),观看者走了由 `detach_viewer` 收。
    pub async fn browser_watch_tabs_for(
        &self,
        viewer: &str,
        session_id: &str,
        on_change: Channel<bool>,
    ) -> HostResult<()> {
        let b = self.panel_browser(session_id).await?;
        let need_start = {
            let mut hubs = self.0.panel_hubs.lock().await;
            let hub = hubs.entry(session_id.to_owned()).or_default();
            let first = hub.tabs.is_empty();
            hub.tabs.insert(viewer.to_owned(), on_change);
            first
        };
        if need_start {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            let state = self.clone();
            let sid = session_id.to_owned();
            tokio::spawn(async move {
                while rx.recv().await.is_some() {
                    let mut hubs = state.0.panel_hubs.lock().await;
                    let Some(hub) = hubs.get_mut(&sid) else { break };
                    let mut dead = Vec::new();
                    for (v, ch) in hub.tabs.iter() {
                        if ch.send(true).is_err() {
                            dead.push(v.clone());
                        }
                    }
                    for v in dead {
                        hub.tabs.remove(&v);
                    }
                    if hub.tabs.is_empty() {
                        break; // 没人听了;下一个订阅者会重起一条
                    }
                }
            });
            b.watch_tabs(tx).await;
        }
        Ok(())
    }

    pub async fn config(&self) -> AppConfig {
        let mut g = self.0.config.lock().await;
        g.get_or_insert_with(|| {
            let (mut c, backup) = crate::config::load_at(&self.0.config_path);
            if let Some(b) = backup {
                crate::config::note_recovered(b);
            }
            // 治历史脏数据：verbatim 前缀修掉之前，`\\?\D:\x` 被当成新项目
            // 写进过列表。归一化再去重，不然幽灵项目会一直躺在侧边栏。
            normalize_projects(&mut c.projects);
            c
        })
        .clone()
    }

    pub async fn set_config(&self, c: AppConfig) {
        *self.0.config.lock().await = Some(c);
    }

    /// 把磁盘上的 `config.json` 读进来换掉内存里那份，通知前端。
    /// `Ok(true)` = 换了，`Ok(false)` = 和内存一致。
    ///
    /// 读不懂或校验不过的**不采纳**，内存里的照旧，原因返回给调用方 ——
    /// 改坏的文件不该让正在用的配置失效。
    ///
    /// 只由 ReloadConfig 工具触发（智能体改完文件主动调），不盯文件：
    /// 绕过设置页改这个文件的就是智能体，让它显式说"改完了"，比宿主
    /// 猜什么时候该去看要可靠，而且失败原因能当场交回给它。
    pub async fn adopt_disk_config(&self) -> Result<bool, String> {
        let path = self.0.config_path.clone();
        let mut disk = tokio::task::spawn_blocking(move || crate::config::reread_at(&path))
            .await
            .map_err(|e| e.to_string())??;
        normalize_projects(&mut disk.projects);
        disk.validate().map_err(|e| match e {
            crate::config::ConfigError::Parse(ui) => format!("校验不过：{ui}"),
            other => format!("校验不过：{other}"),
        })?;
        {
            let mut g = self.0.config.lock().await;
            if g.as_ref() == Some(&disk) {
                return Ok(false);
            }
            *g = Some(disk);
        }
        tracing::info!("config.json 已按磁盘重新读入");
        self.emit("config_changed", serde_json::Value::Null);
        Ok(true)
    }

    /// ReloadConfig 工具的宿主端：重读配置、对齐 MCP、等连接出结果，
    /// 返回一段给模型看的状态说明。
    ///
    /// 配置没变也照样 reconcile —— 失败的服务器借这次重连（见
    /// `McpHub::reconcile`），模型改了 `env` 之外的东西（装好了包、
    /// 用户补了环境变量）之后也能用它重试。
    pub async fn reload_config_for_agent(&self) -> Result<String, String> {
        let changed = self.adopt_disk_config().await?;
        self.reconcile_mcp().await;

        // 等握手出结果再答，不然模型只能看到一排"连接中"。上限（90 次 ×
        // 0.5 秒）要盖住 `npx -y` 冷启动，又不能比 MCP 握手超时（60 秒）还长。
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
        let mut statuses = Vec::new();
        for _ in 0..90 {
            tick.tick().await;
            statuses = self.mcp_statuses().await;
            if !statuses.iter().any(|x| x.state == "connecting") {
                break;
            }
        }
        Ok(describe_reload(changed, &statuses))
    }

    /// 新建一个绑定 `root` 的会话。
    ///
    /// `root` 在这里过一遍围栏构造 —— 不存在、不是目录、或 canonicalize
    /// 失败都会在创建时报错，而不是等到第一次工具调用才炸。
    pub async fn create_session(&self, root: &str) -> HostResult<SessionInfo> {
        let fence = match Fence::new(root) {
            Ok(f) => f,
            Err(crate::fence::FenceError::Unresolvable { path, .. }) => {
                return Err(HostError::MissingProject(path.display().to_string()));
            }
            Err(e) => return Err(e.into()),
        };

        // 纯宿主操作:分配 id、登记、落索引。内核那边**不建** —— 第一次
        // send_turn / history 时按需水合(resume 对不存在的会话就是建)。
        // 这样建会话不依赖内核活着,内核崩溃重启也不丢注册表。
        let id = NanoIdGenerator.session_id();
        let seq = self.0.seq.fetch_add(1, Ordering::Relaxed);
        // 豁免理由：宿主层，持久化记录的是真实时刻，黄金回放不经过这里。
        #[allow(clippy::disallowed_methods)]
        let created_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // 配置里没写这一项时走同一个出厂档 —— 不在这儿兜一个字面量，
        // 那会和 config.rs 的默认分叉（见 `AppConfig::default_mode`）。
        let config = self.config().await;
        // 配置里的默认模式写成 `plan` 是旧选项（设置页曾把规划列在权限档里）：
        // 拆成"新会话从规划开始 + 最严的权限档"。
        let (mode, planning) = config
            .default_mode
            .unwrap_or_else(crate::config::default_permission_mode)
            .split();
        // 新建会话钉死此刻的全局默认。之后在这个会话里换模型只改它自己，
        // 别的会话和「新会话默认」都不跟着跳。
        let provider = config.active_provider.clone();
        let model = config.active_model.clone();
        if let Some(b) = make_browser(self.0.browser_hub.as_ref()) {
            self.0
                .browsers
                .lock()
                .await
                .insert(id.as_str().to_owned(), b);
        }
        let meta = Meta {
            root: fence.root().to_path_buf(),
            seq,
            created_at_ms,
            custom_title: None,
            auto_title: None,
            sampling: crate::config::Sampling::default(),
            mode,
            planning,
            python_venv: None,
            system_prompt: None,
            thinking: riot_protocol::ThinkingPolicy::default(),
            provider,
            model,
            multitask: false,
            forked_from: None,
            busy: false,
            awaiting_user: false,
            hydrated: false,
            last_error: None,
        };
        let info = meta.to_info(id.as_str());
        self.0
            .sessions
            .lock()
            .await
            .insert(id.as_str().to_owned(), meta);
        self.persist_index().await;
        Ok(info)
    }

    /// 分叉确认框要的：带几轮、之后又改过几个文件、worktree 会建什么分支。
    pub async fn fork_preview(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> HostResult<ForkPreviewOut> {
        self.ensure_hydrated(session_id).await?;
        let resp = self
            .kernel_call(RpcRequest::SessionForkPreview {
                session_id: sid(session_id),
                message_id: message_id.to_owned(),
            })
            .await?;
        let RpcResponse::ForkPreviewed(preview) = resp else {
            return Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!(
                    "host.kernel.unexpectedReply",
                    method = "session.fork_preview"
                ),
            )));
        };
        let (root, title) = {
            let g = self.0.sessions.lock().await;
            let m = g.get(session_id).ok_or(HostError::NoSession)?;
            (m.root.clone(), m.title())
        };
        let branch = tokio::task::spawn_blocking(move || {
            let repo = crate::worktree::probe(&root)?;
            Some(crate::worktree::branch_for(
                &repo.root,
                title.as_deref(),
                FORK_BRANCH_FALLBACK,
            ))
        })
        .await
        .ok()
        .flatten();
        Ok(ForkPreviewOut { preview, branch })
    }

    /// 从 `session_id` 的 `message_id` 处分叉出一个新会话（见
    /// docs/FORK_DESIGN.md）。对话和旁路文件由内核复制；这里登记新会话。
    ///
    /// 会话设置照抄（模型、模式、采样……），标题也沿用原会话的 —— 侧栏靠
    /// 分叉记号区分，宿主这边不造文案。网络授权不抄：那是对原会话的信任
    /// （见 `Session::restored`）。
    ///
    /// `worktree` 时先建 worktree（带上原工作区未提交的状态），新会话的根
    /// 是 worktree 里对应原根的目录。之后哪一步没做成都把 worktree 和分支
    /// 删掉，新会话不登记。
    pub async fn fork_session(
        &self,
        session_id: &str,
        message_id: &str,
        worktree: bool,
    ) -> HostResult<ForkOut> {
        self.ensure_hydrated(session_id).await?;
        let id = NanoIdGenerator.session_id();
        let made = if worktree {
            let (root, title, project_root) = {
                let g = self.0.sessions.lock().await;
                let m = g.get(session_id).ok_or(HostError::NoSession)?;
                (m.root.clone(), m.title(), m.project_root().to_path_buf())
            };
            let wt_root = crate::worktree::root(&self.0.config_path);
            let target = id.as_str().to_owned();
            let built = tokio::task::spawn_blocking(move || {
                let repo = crate::worktree::probe(&root).ok_or(ui_error!("host.fork.notGit"))?;
                let branch =
                    crate::worktree::branch_for(&repo.root, title.as_deref(), FORK_BRANCH_FALLBACK);
                let dest = crate::worktree::dir_for(&wt_root, &project_root, &target);
                let (path, carried) = crate::worktree::create(&repo, &dest, &branch)?;
                Ok::<_, UiError>((
                    riot_protocol::ForkWorktree {
                        path,
                        repo_root: repo.root,
                        branch,
                        base: repo.head,
                        project_root,
                    },
                    carried,
                ))
            })
            .await
            .map_err(|e| ui_error!("host.fork.worktreeFailed"; e))??;
            Some(built)
        } else {
            None
        };
        let resp = self
            .kernel_call(RpcRequest::SessionFork {
                session_id: sid(session_id),
                message_id: message_id.to_owned(),
                target: id.clone(),
                worktree: made.as_ref().map(|(w, _)| w.clone()),
            })
            .await;
        let (end, files) = match resp {
            Ok(RpcResponse::SessionForked { message_id, files }) => (message_id, files),
            other => {
                if let Some((w, _)) = &made {
                    self.discard_worktree(w).await;
                }
                return Err(match other {
                    Err(e) => e,
                    Ok(_) => HostError::Kernel(crate::kernel::KernelError::Rpc(
                        riot_protocol::ui_error!(
                            "host.kernel.unexpectedReply",
                            method = "session.fork"
                        ),
                    )),
                });
            }
        };
        let (wt, carried) = made.unzip();
        let seq = self.0.seq.fetch_add(1, Ordering::Relaxed);
        // 豁免理由：宿主层，持久化记录的是真实时刻，黄金回放不经过这里。
        #[allow(clippy::disallowed_methods)]
        let created_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let meta = {
            let g = self.0.sessions.lock().await;
            g.get(session_id).map(|src| Meta {
                root: wt
                    .as_ref()
                    .map_or_else(|| src.root.clone(), |w| w.relocate(&src.root)),
                seq,
                created_at_ms,
                custom_title: src.custom_title.clone(),
                auto_title: src.auto_title.clone(),
                sampling: src.sampling,
                mode: src.mode,
                planning: src.planning,
                python_venv: src.python_venv.clone(),
                system_prompt: src.system_prompt.clone(),
                thinking: src.thinking,
                provider: src.provider.clone(),
                model: src.model.clone(),
                multitask: src.multitask,
                forked_from: Some(riot_store::ForkOrigin {
                    session: sid(session_id),
                    message: end,
                    worktree: wt.clone(),
                }),
                busy: false,
                awaiting_user: false,
                hydrated: false,
                last_error: None,
            })
        };
        let Some(meta) = meta else {
            if let Some(w) = &wt {
                self.discard_worktree(w).await;
            }
            return Err(HostError::NoSession);
        };
        if let Some(b) = make_browser(self.0.browser_hub.as_ref()) {
            self.0
                .browsers
                .lock()
                .await
                .insert(id.as_str().to_owned(), b);
        }
        let info = meta.to_info(id.as_str());
        self.0
            .sessions
            .lock()
            .await
            .insert(id.as_str().to_owned(), meta);
        self.persist_index().await;
        Ok(ForkOut {
            session: info,
            files,
            carried,
        })
    }

    /// 删掉一个 worktree 和它的分支（分叉没做成、或者用户删会话时选了丢弃）。
    async fn discard_worktree(&self, w: &riot_protocol::ForkWorktree) {
        let root = crate::worktree::root(&self.0.config_path);
        let w = w.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::worktree::discard(&root, &w.path, Some(&w.branch), Some(&w.repo_root));
        })
        .await;
    }

    /// worktree 会话删之前查一下：有没有没提交的、没合并的。不是 worktree
    /// 会话就是 None。
    pub async fn worktree_status(
        &self,
        session_id: &str,
    ) -> HostResult<Option<crate::worktree::Status>> {
        let w = {
            let g = self.0.sessions.lock().await;
            g.get(session_id)
                .ok_or(HostError::NoSession)?
                .worktree()
                .cloned()
        };
        let Some(w) = w else {
            return Ok(None);
        };
        Ok(
            tokio::task::spawn_blocking(move || crate::worktree::status(&w))
                .await
                .ok(),
        )
    }

    /// 会话目录所在仓库的分支、远端差距、未提交文件数（「环境」面板）。
    /// 不是 git 仓库回 None。
    pub async fn repo_status(
        &self,
        session_id: &str,
    ) -> HostResult<Option<crate::worktree::RepoStatus>> {
        let root = self.session_root(session_id).await?;
        Ok(
            tokio::task::spawn_blocking(move || crate::worktree::repo_status(&root))
                .await
                .ok()
                .flatten(),
        )
    }

    /// 会话目录所在仓库的本地分支（最近有提交的在前）。
    pub async fn branches(&self, session_id: &str) -> HostResult<Vec<String>> {
        let root = self.session_root(session_id).await?;
        Ok(tokio::task::spawn_blocking(move || crate::worktree::local_branches(&root))
            .await
            .unwrap_or_default())
    }

    /// 把会话目录切到另一个本地分支。
    ///
    /// 同一份检出上有会话正在跑（包括它自己）就不切：不在 worktree 里的会话
    /// 共用一个目录，换掉分支，那个会话后面的编辑就落到了别的分支上。前端
    /// 也拦，但前端只看得到打开菜单那一刻，这里是最后一道。
    pub async fn switch_branch(&self, session_id: &str, branch: String) -> HostResult<()> {
        let (root, busy) = {
            let sessions = self.0.sessions.lock().await;
            let root = sessions
                .get(session_id)
                .map(|m| m.root.clone())
                .ok_or(HostError::NoSession)?;
            let busy: Vec<(PathBuf, String)> = sessions
                .iter()
                .filter(|(_, m)| m.busy)
                .map(|(id, m)| (m.root.clone(), m.title().unwrap_or_else(|| id.chars().take(8).collect())))
                .collect();
            (root, busy)
        };
        let name = branch.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(top) = crate::worktree::checkout_top(&root) {
                for (r, title) in &busy {
                    if crate::worktree::checkout_top(r).as_ref() == Some(&top) {
                        return Err(riot_protocol::ui_error!(
                            "host.git.checkoutBusy",
                            title = title.as_str()
                        ));
                    }
                }
            }
            crate::worktree::switch_branch(&root, &branch)
        })
        .await
        .map_err(|e| HostError::Ui(riot_protocol::ui_error!("host.git.switchFailed", branch = name; e)))?
        .map_err(HostError::Ui)
    }

    /// 应用的 worktrees 目录下没有对应会话的 worktree。只列出来，不删 ——
    /// 里面可能有用户没提交的东西。顺手把目录已经不在的 worktree 在仓库里
    /// 的登记清掉。
    pub async fn orphan_worktrees(&self) -> Vec<crate::worktree::Orphan> {
        let (live, gone): (HashSet<String>, Vec<PathBuf>) = {
            let g = self.0.sessions.lock().await;
            (
                g.keys().cloned().collect(),
                g.values()
                    .filter_map(Meta::worktree)
                    .filter(|w| !w.path.exists())
                    .map(|w| w.repo_root.clone())
                    .collect(),
            )
        };
        let root = crate::worktree::root(&self.0.config_path);
        tokio::task::spawn_blocking(move || {
            crate::worktree::prune(gone);
            crate::worktree::orphans(&root, &live)
        })
        .await
        .unwrap_or_default()
    }

    /// 删掉一个没有会话的 worktree。分支只在不会丢提交时一起删。
    pub async fn discard_orphan_worktree(&self, path: &str) -> HostResult<()> {
        let path = PathBuf::from(path);
        let known = self
            .orphan_worktrees()
            .await
            .into_iter()
            .find(|o| o.path == path);
        let Some(orphan) = known else {
            return Err(ui_error!("host.fork.notOrphan").into());
        };
        let root = crate::worktree::root(&self.0.config_path);
        let _ = tokio::task::spawn_blocking(move || {
            let branch = orphan
                .branch
                .filter(|b| crate::worktree::branch_is_merged(&orphan.path, b));
            crate::worktree::discard(&root, &orphan.path, branch.as_deref(), None);
        })
        .await;
        Ok(())
    }

    /// 所有活着的会话。前端启动或刷新（HMR）后用它对齐状态。
    /// 纯登记表读取,不打内核。
    pub async fn list_sessions(&self) -> Vec<SessionInfo> {
        let mut out: Vec<SessionInfo> = self
            .0
            .sessions
            .lock()
            .await
            .iter()
            .map(|(id, m)| m.to_info(id))
            .collect();
        out.sort_by_key(|i| i.seq);
        out
    }

    /// 会话的对话历史，外加"此刻是否有轮子在跑"。
    ///
    /// 两样一起回：前端切回会话时要同时重建对话流和忙碌状态，分两次问
    /// 会在中间留一个窗口 —— 那一瞬间界面显示空闲，而模型正在干活。
    pub async fn history(&self, session_id: &str) -> HostResult<HistoryOut> {
        let root = {
            let g = self.0.sessions.lock().await;
            g.get(session_id).ok_or(HostError::NoSession)?.root.clone()
        };
        // resume 幂等:在内存直接回快照,不在就从 transcript 水合。
        let resp = self
            .kernel_call(RpcRequest::SessionResume {
                session_id: sid(session_id),
                cwd: root,
            })
            .await?;
        let RpcResponse::SessionResumed {
            messages,
            archived,
            busy,
            compacting,
            pending_asks,
            live_text,
            live_thinking,
            tasks,
            checkpoint_ids,
            redo_available,
        } = resp
        else {
            return Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "session.resume"),
            )));
        };

        // 顺手做两件登记:标记已水合;索引里没有标题时从历史第一句自愈
        // (老版本索引、或索引损坏重建后会缺)。
        let mut last_error = None;
        {
            let mut g = self.0.sessions.lock().await;
            if let Some(m) = g.get_mut(session_id) {
                m.hydrated = true;
                m.busy = busy;
                // 没在跑却还有卡片：停在等用户决定（重启后靠这里补回来）。
                m.awaiting_user = !busy && !pending_asks.is_empty();
                // 轮子在跑的话失败一定已经过时(新一轮开了),别把旧红卡画在
                // 流式正文下面。
                if busy {
                    m.last_error = None;
                }
                last_error = m.last_error.clone();
                if m.custom_title.is_none() && m.auto_title.is_none() {
                    let first = messages.iter().find_map(|msg| match msg {
                        Message::User { content, .. } => content.iter().find_map(|c| match c {
                            riot_protocol::message::UserContent::Text { text } => {
                                riot_protocol::app_mark::title_excerpt(text)
                            }
                            _ => None,
                        }),
                        _ => None,
                    });
                    if first.is_some() {
                        m.auto_title = first;
                        drop(g);
                        self.persist_index().await;
                    }
                }
            }
        }

        Ok(HistoryOut {
            messages,
            archived,
            busy,
            compacting,
            pending_asks,
            live_text,
            live_thinking,
            tasks,
            last_error,
            checkpoint_ids,
            redo_available,
        })
    }

    /// 删除会话：中断正在跑的轮子，摘掉事件出口，关掉它在共享浏览器里开的
    /// 标签页，**删掉磁盘上的 transcript、基线和工件**。浏览器 profile 不删，
    /// 那是全应用共用的登录态。
    ///
    /// 幂等 —— 删一个不存在的会话是成功，不是错误。用户连点两次删除、
    /// 或者两个窗口先后删同一个，第二次都不该弹报错。
    ///
    /// worktree 会话的 worktree 只在删了不丢东西时（见
    /// [`crate::worktree::Status::clean`]）跟着删；要按用户的选择来，走
    /// [`Self::delete_session_with`]。
    pub async fn delete_session(&self, session_id: &str) {
        self.delete_session_with(session_id, None).await;
    }

    /// 同 [`Self::delete_session`]。`discard_worktree`：`Some(true)` 连 worktree
    /// 和分支一起删（丢弃没提交的改动），`Some(false)` 留着，`None` 干净才删。
    pub async fn delete_session_with(&self, session_id: &str, discard_worktree: Option<bool>) {
        let removed = self.0.sessions.lock().await.remove(session_id);
        self.0.sinks.lock().await.remove(session_id);
        // 面板观看者表也一起摘:浏览器句柄下面会 Drop,留着的 Channel 再也
        // 收不到帧,而推流转发任务看到 hub 不在了会自己退出。
        self.0.panel_hubs.lock().await.remove(session_id);
        if removed.is_some() {
            self.0.kernel.detach_sink(session_id).await;
            // 内核侧删除:中断轮子、关 transcript 句柄、删文件。内核不在
            // (没起过/已崩)就自己删文件 —— 不在 = 没有打开的句柄,直接删安全。
            if self
                .kernel_call(RpcRequest::SessionDelete {
                    session_id: sid(session_id),
                })
                .await
                .is_err()
            {
                let id = SessionId::from_raw(session_id.to_owned());
                // 摘录目录按项目分，root 从内存里的会话条目拿（transcript
                // 马上要删，之后就读不到了）。
                if let Some(root) = removed.as_ref().map(|m| m.root.clone()) {
                    let digests = riot_store::digests::Digests::new(&self.0.sessions_dir);
                    if let Err(e) = digests.remove(&root, &id).await {
                        tracing::warn!(error = %e, "会话摘录删除失败");
                    }
                }
                if let Err(e) = self.0.transcripts.remove(&id).await {
                    tracing::warn!(error = %e, "transcript 删除失败，磁盘上可能留下孤儿文件");
                }
                // 子 agent 的日志另在一个目录，和内核那条路一样要单独删。
                // 内核不在 = 没有子 agent 在跑，没有打开的句柄，直接删安全。
                if let Err(e) = self.0.transcripts.remove_subagents(&id).await {
                    tracing::warn!(error = %e, "子 agent transcript 目录删除失败");
                }
            }
            riot_store::side::remove_baselines(&riot_store::side::baselines_path(
                &self.0.sessions_dir,
                session_id,
            ));
            riot_store::side::remove_checkpoints(&riot_store::side::checkpoints_dir(
                &self.0.sessions_dir,
                session_id,
            ));
            // 摘掉这个会话的浏览器视图,并把它在共享进程里开的标签页关掉。
            //
            // `[约束]` 光摘句柄不够。进程是全应用共享的,句柄 drop 了进程照跑,
            // 它名下那些 CEF browser 会留在里面变成孤儿(几十 MB 一个、脚本
            // 照跑、screencast 照推),见 `HostBrowser::close_all`。profile 目录
            // 同样不跟着会话删 —— 那里面装的是所有会话共用的登录态。
            //
            // 先摘再关:摘掉之后新来的调用拿不到句柄,关的过程中不会有人再往
            // 这个会话里开页。
            let browser = self.0.browsers.lock().await.remove(session_id);
            if let Some(b) = browser {
                b.close_all().await;
            }
            self.remove_artifacts(session_id).await;
            // `[约束]` 和工件同理，要在内核侧删除（中断轮子）之后：工具可能
            // 还在往 worktree 里写。
            if let Some(w) = removed.as_ref().and_then(Meta::worktree) {
                let discard = match discard_worktree {
                    Some(d) => d,
                    None => {
                        let probe = w.clone();
                        tokio::task::spawn_blocking(move || crate::worktree::status(&probe))
                            .await
                            .is_ok_and(|s| s.clean())
                    }
                };
                if discard {
                    self.discard_worktree(w).await;
                } else {
                    tracing::info!(path = %w.path.display(), branch = %w.branch, "会话删了，worktree 留着");
                }
            }
            self.persist_index().await;
        }
    }

    /// 删掉一个会话的工件目录（截图原图、过大的工具结果）。
    ///
    /// `[约束]` 必须跟着会话一起删：目录名就是会话 id，会话没了就没人会
    /// 认领它。这一步以前是漏掉的 —— 路径推导只在内核的 Session 里，宿主
    /// 不知道它。现在两边都走 [`crate::config::artifacts_root`]。
    ///
    /// `[约束]` 必须在内核侧删除（中断轮子）**之后**：轮子跑着的时候工具
    /// 还在往里写截图，边写边删会留残骸。删不掉只告警。
    async fn remove_artifacts(&self, session_id: &str) {
        let dir = crate::config::artifacts_root(&self.0.config_path).join(session_id);
        if !dir.is_dir() {
            return;
        }
        let path = dir.clone();
        let done = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await;
        match done {
            Ok(Ok(())) => tracing::info!(dir = %dir.display(), "已删除会话的工件目录"),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, dir = %dir.display(), "会话工件目录没删掉");
            }
            Err(e) => tracing::warn!(error = %e, "删工件目录的任务没跑完"),
        }
    }

    /// 收掉"一个会话一份 profile"那个时代留下的整棵目录树。
    ///
    /// `[约束]` 删的是 [`crate::config::legacy_profiles_dir`]（复数，
    /// `browser-profiles/`），**不是**现在那个共享 profile
    /// （[`crate::config::browser_profile_dir`]，单数）。两个名字只差一个
    /// 字母，删错的表现是"每次重启所有网站的登录态都没了"，而现场没有任何
    /// 东西指向这次清理。
    ///
    /// 里面每个子目录都以会话 id 命名，而现在没有任何代码会再按会话 id 去
    /// 建或找 profile —— 整棵都是存量垃圾，一个用过的 profile 几十上百 MB，
    /// 攒下来能有几个 GB，而用户从界面上完全看不到它。
    ///
    /// 删不掉只告警：那只是没回收空间，不影响任何功能。
    pub async fn gc_legacy_browser_profiles(&self) {
        let dir = crate::config::legacy_profiles_dir(&self.0.config_path);
        if !dir.is_dir() {
            return;
        }
        // spawn_blocking：删的是上百 MB、几千个文件，同步做会把执行器的
        // 一个线程按住几百毫秒。
        let path = dir.clone();
        let done = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await;
        match done {
            Ok(Ok(())) => {
                tracing::info!(dir = %dir.display(), "已清掉按会话分的旧浏览器 profile");
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, dir = %dir.display(), "旧浏览器 profile 没删掉");
            }
            Err(e) => tracing::warn!(error = %e, "清旧 profile 的任务没跑完"),
        }
    }

    /// 清掉没有会话认领的工件目录（截图、过大工具结果）。
    ///
    /// `[约束]` 判定依据是**内存里的会话表**。它在 `restore_at` 之后就是索引
    /// 的全部内容，所以这个方法只能在恢复完成之后调。拿磁盘上的 transcript
    /// 文件当依据是不够的：一个刚建好、还没写过消息的会话在索引里但没有
    /// transcript，照那个判会把它正在用的目录删掉。
    ///
    /// 删会话不删工件这个漏洞存在了很久，存量孤儿很多（一台机器上一百多
    /// 个），单靠 `delete_session` 补上那一步收不回已经积下的。
    pub async fn gc_artifacts(&self) {
        let root = crate::config::artifacts_root(&self.0.config_path);
        self.gc_orphan_dirs(root, "artifact dir").await;
    }

    /// 清掉没有会话认领的子 agent transcript 目录。
    ///
    /// 和 [`Self::gc_artifacts`] 同一件事、同一个约束（恢复完成之后才能调）。
    /// 收的是两类：删会话不删这个目录的旧版本留下的存量，以及删会话时某个
    /// 子 agent 还握着句柄、Windows 上没删掉的残留（见
    /// `riot_store::Transcripts::remove_subagents`）。
    pub async fn gc_subagent_transcripts(&self) {
        let root = self.0.transcripts.subagents_dir();
        self.gc_orphan_dirs(root, "subagent transcript dir").await;
    }

    /// `root` 下每个子目录以会话 id 命名；不在内存会话表里的整个删掉。
    /// `what` 只用于日志。
    async fn gc_orphan_dirs(&self, root: PathBuf, what: &'static str) {
        let live: std::collections::HashSet<String> =
            self.0.sessions.lock().await.keys().cloned().collect();

        let cleaned = tokio::task::spawn_blocking(move || {
            let mut cleaned = Vec::new();
            // 目录还不存在 = 一次都没用过，没什么可收的。
            let Ok(entries) = std::fs::read_dir(&root) else {
                return cleaned;
            };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if live.contains(&name) || !e.path().is_dir() {
                    continue;
                }
                match std::fs::remove_dir_all(e.path()) {
                    Ok(()) => cleaned.push(name),
                    Err(err) => {
                        tracing::warn!(error = %err, dir = %name, "孤儿{what}没删掉");
                    }
                }
            }
            cleaned
        })
        .await;

        match cleaned {
            Ok(v) if !v.is_empty() => {
                tracing::info!(count = v.len(), "清掉了 {} 个没人认领的{what}", v.len());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "清理孤儿{what}的任务没跑完"),
        }
    }

    /// 重命名会话。空标题表示清除手动名，回退到第一条消息。
    pub async fn rename_session(&self, session_id: &str, title: &str) -> HostResult<()> {
        let t = title.trim();
        let custom: Option<String> = (!t.is_empty()).then(|| t.chars().take(80).collect());
        {
            let mut g = self.0.sessions.lock().await;
            let m = g.get_mut(session_id).ok_or(HostError::NoSession)?;
            // 80 字够侧边栏显示三行了，再长就是粘贴错了东西
            m.custom_title = custom.clone();
        }
        self.persist_index().await;
        // 尽力同步给内核(抑制它那边的自动起名)。失败无妨:标题以宿主为准。
        if let Err(e) = self
            .kernel_call(RpcRequest::SessionSetTitle {
                session_id: sid(session_id),
                title: custom,
            })
            .await
        {
            tracing::debug!(error = %e, "标题没同步到内核(以宿主为准,无妨)");
        }
        Ok(())
    }

    /// 把会话表的当前状态写进索引。每次会话结构或元数据变化后调用。
    ///
    /// 整体重写而不是增量：索引就几 KB，原子替换没有"哪行说了算"的合并
    /// 问题。失败只告警 —— 索引丢了能从 transcript 重建，不值得为它
    /// 打断用户的操作。
    async fn persist_index(&self) {
        let _g = self.0.index_lock.lock().await;

        let mut sessions: Vec<_> = self
            .0
            .sessions
            .lock()
            .await
            .iter()
            .map(|(id, m)| m.to_persisted(id))
            .collect();
        sessions.sort_by_key(|p| p.seq);

        let index = crate::persist::SessionIndex { sessions };
        if let Err(e) = crate::persist::save(&self.0.sessions_dir, &index) {
            tracing::warn!(error = %e, "会话索引没能写盘，重启后列表可能不完整");
        }
        // 落盘之后通知所有观看者（桌面窗口 + 网页版）重拉列表。
        // 创建 / 删除 / 改名 / 自动标题 / 模式设置都经过这里；busy 不落盘，
        // 另见 spawn_host_bridge 里 Started / Done。
        self.emit_sessions_changed();
    }

    /// 项目表变了、但未必动过会话索引时（比如加了一个空项目）也要喊一声。
    pub fn notify_sessions_changed(&self) {
        self.emit_sessions_changed();
    }

    /// 把项目从列表移除，并关闭它下面所有会话。
    ///
    /// 只动列表和内存里的会话，**不碰磁盘上的目录** —— "移除"和"删除"
    /// 是两个词，混淆它们的应用早晚删掉别人的代码。
    pub async fn remove_project(&self, root: &str) -> Vec<String> {
        let mut config = self.config().await;
        config.projects.retain(|p| p != root);
        if let Err(e) = crate::config::save_at(&self.0.config_path, &config) {
            tracing::warn!(error = %e, "项目列表没能写进配置");
        }
        self.set_config(config).await;

        let doomed: Vec<String> = self
            .0
            .sessions
            .lock()
            .await
            .iter()
            .filter(|(_, m)| m.project_root().display().to_string() == root)
            .map(|(id, _)| id.clone())
            .collect();
        // worktree 是应用自己建的目录，干净的跟着收掉；有改动的留着，下次
        // 启动会列成没有会话的 worktree。
        for id in &doomed {
            self.delete_session(id).await;
        }
        // 没有会话的空项目被移除时，上面一次 persist 都不会跑 —— 仍要通知
        // 观看者重拉 config.projects。有会话时 delete_session 已经发过，
        // 多发一次无害（前端 listSessions / getConfig 幂等）。
        self.emit_sessions_changed();
        doomed
    }

    /// 某个会话的面板浏览器。
    ///
    /// 没打包浏览器时报错而不是静默成功 —— 面板点开一片黑却没有任何提示，
    /// 是最难查的那种。
    pub async fn panel_browser(
        &self,
        id: &str,
    ) -> HostResult<Arc<crate::browser::access::HostBrowser>> {
        // 先确认会话存在(给出一致的 NoSession 错误),再取它的浏览器。
        self.require_session(id).await?;
        self.0
            .browsers
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| ui_error!("host.browser.notBundled").into())
    }

    /// 会话在登记表里吗。给出一致的 NoSession 错误。
    async fn require_session(&self, id: &str) -> HostResult<()> {
        self.0
            .sessions
            .lock()
            .await
            .contains_key(id)
            .then_some(())
            .ok_or(HostError::NoSession)
    }

    /// 环境快照组装（`env_probe`）要用的内部件。只开 crate 内。
    /// （终端句柄走已有的 [`Self::terminals`]。）
    pub(crate) async fn browser_of(
        &self,
        session_id: &str,
    ) -> Option<Arc<crate::browser::access::HostBrowser>> {
        self.0.browsers.lock().await.get(session_id).cloned()
    }

    pub(crate) fn env_alerts(&self) -> &crate::env_probe::AlertSeen {
        &self.0.env_alerts
    }

    /// 音视频地址的票，见 media。
    pub fn media(&self) -> &crate::media::Tickets {
        &self.0.media
    }

    /// 应用运行时（界面地址的令牌、服务端进程），见 app_host。
    pub fn app_host(&self) -> &crate::app_host::AppHost {
        &self.0.app_host
    }

    /// 应用的根目录（见 apps.rs）：和配置文件同级的 `apps/`。
    pub fn apps_dir(&self) -> PathBuf {
        self.0
            .config_path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("apps")
    }

    /// 会话的项目根（给宿主命令用，比如补丁块的「应用到文件」）。
    pub async fn project_root(&self, id: &str) -> HostResult<PathBuf> {
        self.session_root(id).await
    }

    /// 会话的项目根。
    async fn session_root(&self, id: &str) -> HostResult<PathBuf> {
        self.0
            .sessions
            .lock()
            .await
            .get(id)
            .map(|m| m.root.clone())
            .ok_or(HostError::NoSession)
    }

    /// 确认这个会话已经有前端在听。真正发事件走会话自己的出口句柄
    /// （见 [`Self::attach_sink`]）。
    async fn require_sink(&self, id: &str) -> HostResult<()> {
        self.0
            .sinks
            .lock()
            .await
            .contains_key(id)
            .then_some(())
            .ok_or(HostError::NoSink)
    }

    /// 发起一轮。
    ///
    /// `[约束]` 不等它跑完就返回。整轮可能要几分钟，而 Tauri 的 command
    /// 阻塞住会让前端的 `await invoke(...)` 一直挂着 —— 用户按不了停止键，
    /// 而停止键正是这种时候最需要的东西。
    /// 返回 `Some(条目 id)` 表示上一轮还在跑、这条消息进了插话队列
    /// （前端排队面板靠这个 id 跟踪它）；`None` 表示直接开轮了。
    pub async fn send_turn(
        &self,
        session_id: &str,
        text: &str,
        images: Vec<riot_protocol::ImageInput>,
        refs: Vec<String>,
        nudge: Option<riot_protocol::Nudge>,
    ) -> HostResult<Option<String>> {
        self.require_sink(session_id).await?;
        // 「并行构建」= 进入多任务模式。内核那边随 TurnConfig 现设，宿主
        // 这边也要记下，否则下一轮 TurnConfig 又把 false 传回去（和轮中的
        // `nudge` 同一条理由）。
        if nudge == Some(riot_protocol::Nudge::BuildInParallel) {
            self.set_multitask(session_id, true).await?;
        }
        self.submit_turn(
            session_id,
            riot_protocol::TurnInput {
                text: text.to_owned(),
                images,
                refs,
                nudge,
                scheduled: None,
            },
        )
        .await
    }

    /// 这个会话这一轮该用的模型。
    ///
    /// 会话自己记的优先；空（老会话还没钉过）才回退全局默认。采样覆盖
    /// 叠在解析结果之上。每轮现解析 —— 中途换模型下一轮生效。
    async fn session_endpoint(
        &self,
        session_id: &str,
    ) -> HostResult<(AppConfig, String, crate::config::ResolvedModel)> {
        let (sampling, provider, model) = {
            let g = self.0.sessions.lock().await;
            let m = g.get(session_id).ok_or(HostError::NoSession)?;
            (m.sampling, m.provider.clone(), m.model.clone())
        };
        let config = self.config().await;
        let provider = if provider.is_empty() {
            config.active_provider.clone()
        } else {
            provider
        };
        let model_id = if model.is_empty() {
            config.active_model.clone()
        } else {
            model
        };
        let mut resolved = config.resolve_named(&provider, &model_id)?;
        resolved.sampling = sampling.or(resolved.sampling);
        Ok((config, provider, resolved))
    }

    /// [`Self::send_turn`] 去掉"前端必须在听"的那道检查。
    ///
    /// **只给调度器用。** 定时任务到点时多半没人盯着那个会话 —— 事件没有
    /// 出口就丢（transcript 照写，用户点开会话时从历史水合），busy 标记
    /// 照立（侧栏指示点就是这么亮的）。用户主动发消息仍走 send_turn：
    /// 没有出口时发出去只会永远转圈，那是 bug 不是后台运行。
    async fn submit_turn(
        &self,
        session_id: &str,
        input: riot_protocol::TurnInput,
    ) -> HostResult<Option<String>> {
        self.ensure_hydrated(session_id).await?;
        let (config, provider, model) = self.session_endpoint(session_id).await?;

        // `[约束]` 图片处理不了要**在这里**拒绝，而不是让这一轮跑起来。
        //
        // 这条命令的失败会当场变成界面上的提示；而轮子跑起来之后的失败只能
        // 走事件流，用户看到的是"发出去了，然后模型说它看不见图" —— 那时候
        // 他已经等了几秒，而且不知道该去改什么。
        if !input.images.is_empty()
            && !config.takes_images(&provider, &model.model)
            && config.vision_target_for(&provider, &model.model).is_none()
        {
            return Err(ui_error!("host.provider.noVision").into());
        }

        // 第一句话定下自动标题，立刻落索引 —— 重启后侧边栏就靠它显示名字。
        // 放在提交之前：轮子在内核异步跑，等它结束才写的话，中途强杀就
        // 是一个"有历史但没标题"的会话。
        //
        // 这里定的是首句的截断，够用但不好认；轮子提交成功之后再请模型按
        // 这句话起个名字换上（见 `spawn_title_suggestion`）。侧栏不等模型。
        let mut first_title = None;
        {
            let mut g = self.0.sessions.lock().await;
            if let Some(m) = g.get_mut(session_id)
                && m.custom_title.is_none()
                && m.auto_title.is_none()
                && let Some(t) = riot_protocol::app_mark::title_excerpt(&input.text)
            {
                m.auto_title = Some(t.clone());
                first_title = Some(t);
                drop(g);
                self.persist_index().await;
            }
        }

        self.0.turn_said.lock().await.insert(session_id.to_owned(), input.text.clone());

        // 剩下的活全在内核:UserPromptSubmit hook(拦截会变成这条 RPC 的
        // 错误应答,照样当场报给界面)、图片转述、@ 展开、能力装配。
        // 宿主只负责把配置快照打包成 TurnConfig。
        let turn_config = self
            .build_turn_config(&config, &provider, model, session_id)
            .await?;
        // 起名的材料趁 `input` 还在手里先备好：首句截断（之后拿它认"标题还
        // 是不是当初那个"）、原文、用哪个模型。配了便宜档用便宜档 —— 起名和
        // 只读侦察、判危是同一类活（便宜、够用、可降级）；没配就用这个会话
        // 自己的模型，不然绝大多数人（没配便宜档）永远看不到这个功能。
        let naming = first_title
            .filter(|_| self.0.name_sessions && riot_protocol::app_mark::title_needs_model(&input.text))
            .map(|excerpt| {
                let model = turn_config
                    .cheap_model
                    .clone()
                    .unwrap_or_else(|| turn_config.model.clone());
                (excerpt, input.text.clone(), model)
            });
        let resp = self
            .kernel_call(RpcRequest::TurnSubmit {
                session_id: sid(session_id),
                input,
                config: Box::new(turn_config),
            })
            .await?;
        let RpcResponse::TurnSubmitted { queued_id } = resp else {
            return Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "turn.submit"),
            )));
        };
        // 无论直接开轮还是进了插话队列,此刻都有轮子在跑(排队的前提就是
        // 上一轮还在)。Done 事件会清掉它。
        self.mark_turn_started(session_id).await;
        if let Some((excerpt, text, model)) = naming {
            self.spawn_title_suggestion(session_id, excerpt, text, model);
        }
        Ok(queued_id)
    }

    /// 记下这次工具调用动了哪些应用（见 [`crate::apps::apps_written_by`]）。
    async fn note_tool_call(&self, session_id: &str, tool: String, input: serde_json::Value) {
        let root = self.apps_dir();
        // 在通知循环里原地等：这条记录必须赶在同一个会话的 Done 之前落下。
        let ids = tokio::task::spawn_blocking(move || crate::apps::apps_written_by(&root, &tool, &input))
            .await
            .unwrap_or_default();
        if !ids.is_empty() {
            self.0
                .turn_apps
                .lock()
                .await
                .entry(session_id.to_owned())
                .or_default()
                .extend(ids);
        }
    }

    /// 这个会话这一轮结束时，哪些应用**不该**算到它头上：别的还在跑的会话
    /// 这一轮动过、而它自己没动过的。顺手清掉它这一轮的记录。
    ///
    /// 应用"这一轮改过没有"是按文件修改时刻认的，认不出是谁改的。只有一个
    /// 会话在跑时没有歧义；两个同时在跑，先结束的那个会把对方改到一半的应用
    /// 存成自己的一版。所以先结束的要让：对方的工具调用点了名的应用留给
    /// 对方 —— 它的那一轮开始得更早，结束时这些改动照样在它的时间窗里。
    ///
    /// 两边都点了名的不让（确实都在改，各存各的）；谁都没点名的也不让
    /// （认不出是谁，退回老办法按时间窗算，不比原来差）。
    #[cfg(test)]
    async fn apps_left_to_others(&self, session_id: &str) -> HashSet<String> {
        self.settle_turn_apps(session_id).await.0
    }

    /// [`Self::apps_left_to_others`] 说的那一份，外加这个会话这一轮自己点过名
    /// 的应用（它派出去的后台任务还在跑的话，接着算它在改，见 [`BgWindow`]）。
    async fn settle_turn_apps(&self, session_id: &str) -> (HashSet<String>, HashSet<String>) {
        let session_root = self
            .0
            .sessions
            .lock()
            .await
            .get(session_id)
            .map(|m| m.root.clone());
        let mut mine = self.0.turn_apps.lock().await.remove(session_id).unwrap_or_default();
        // 会话的目录就在某个应用里：它用相对路径改，工具参数里不带应用的名字。
        if let Some(id) = session_root.and_then(|r| crate::apps::app_containing(&self.apps_dir(), &r)) {
            mine.insert(id);
        }
        (self.apps_of_others(session_id, &mine).await, mine)
    }

    /// 别的还在干活的会话点过名、而 `mine` 里没有的应用。"还在干活"有两种：
    /// 一轮正在跑，或者轮次之外有后台任务在跑（[`BgWindow`]）。
    async fn apps_of_others(&self, session_id: &str, mine: &HashSet<String>) -> HashSet<String> {
        let running: Vec<String> = self
            .0
            .turn_starts
            .lock()
            .await
            .keys()
            .filter(|k| k.as_str() != session_id)
            .cloned()
            .collect();
        let mut theirs: HashSet<String> = self
            .0
            .bg_windows
            .lock()
            .await
            .iter()
            .filter(|(k, _)| k.as_str() != session_id)
            .flat_map(|(_, w)| w.apps.iter().cloned())
            .collect();
        let g = self.0.turn_apps.lock().await;
        theirs.extend(running.iter().filter_map(|r| g.get(r)).flatten().cloned());
        theirs.retain(|id| !mine.contains(id));
        theirs
    }

    /// 一个后台子 agent 的状态变了。宿主只记它还在不在跑。
    ///
    /// 后台任务在轮与轮之间干活：派它的那一轮早就结束了，它完成时再唤起新的
    /// 一轮。存版本只认"一轮开始到结束"这段时间里的文件改动，于是它改的应用
    /// 两头都落空 —— 不存版本、在跑的后台服务不重启，别的会话先结束时还会把
    /// 这些改动记成自己的。所以：
    ///
    /// - 一轮结束时后台任务还在跑，记一个 [`BgWindow`]：从这一刻起的改动算
    ///   这个会话的，这一轮点过名的应用接着算它在改（别的会话要让）。
    /// - 这个会话下一轮开始时，时间窗从那一刻算起（通知循环里 `Started` 那支）。
    /// - 最后一个后台任务结束、而这个会话没有轮次在跑（不唤起新一轮的情况：
    ///   用户刚按过停止、通知留到了下一轮），当场存一次。
    ///
    /// 后台**命令**（`background: true` 的 Bash）不在这里：它没有这类状态通知，
    /// 改的东西仍然只能等下一轮按时间窗认。
    async fn note_background_task(&self, session_id: &str, task_id: String, running: bool) {
        if let Some((since, not_mine)) = self.track_background_task(session_id, task_id, running).await {
            self.spawn_app_snapshot(session_id, since, not_mine);
        }
    }

    /// [`Self::note_background_task`] 的记账部分。返回值不是 `None` 时，调用方
    /// 要当场存一次版本：（从哪一刻起的改动、让给别的会话的应用）。
    async fn track_background_task(
        &self,
        session_id: &str,
        task_id: String,
        running: bool,
    ) -> Option<(u64, HashSet<String>)> {
        {
            let mut g = self.0.bg_tasks.lock().await;
            if running {
                // 每个动静都来一次，只有头一回看见这个任务才往下走。
                if !g.entry(session_id.to_owned()).or_default().insert(task_id) {
                    return None;
                }
            } else {
                // 结束之后同一个任务还会再报（收场的那几行动静），只认第一次。
                let set = g.get_mut(session_id)?;
                if !set.remove(&task_id) || !set.is_empty() {
                    return None;
                }
                g.remove(session_id);
            }
        }
        let in_turn = self.0.turn_starts.lock().await.contains_key(session_id);
        if running {
            // 轮次之外开出来的（面板上续接的、子 agent 自己又派的）：一轮结束
            // 那一下记不到它，从现在算起。
            if !in_turn {
                self.0
                    .bg_windows
                    .lock()
                    .await
                    .entry(session_id.to_owned())
                    .or_insert_with(|| BgWindow { since_ms: crate::schedule::now_ms(), apps: HashSet::new() });
            }
            return None;
        }
        // 全都结束了。有轮次在跑的话留给它结束时一起存。
        if in_turn {
            return None;
        }
        let window = self.0.bg_windows.lock().await.remove(session_id)?;
        let not_mine = self.apps_of_others(session_id, &window.apps).await;
        Some((window.since_ms, not_mine))
    }

    /// 一轮开始：记下这一轮的时间窗从哪一刻算起。上一轮结束之后后台任务一直
    /// 在干活的话，从那时算起（见 [`BgWindow`]），那一轮点过名的应用也接着算
    /// 这一轮在改。
    async fn open_turn_window(&self, session_id: &str) {
        let now = crate::schedule::now_ms();
        let carried = self.0.bg_windows.lock().await.remove(session_id);
        let since = carried.as_ref().map_or(now, |w| w.since_ms.min(now));
        if let Some(w) = carried.filter(|w| !w.apps.is_empty()) {
            self.0.turn_apps.lock().await.entry(session_id.to_owned()).or_default().extend(w.apps);
        }
        self.0.turn_starts.lock().await.insert(session_id.to_owned(), since);
    }

    /// 一轮结束：收掉这一轮的时间窗，返回（从哪一刻起的改动、让给别的会话的
    /// 应用）给调用方存版本；这一轮没记过开始就是 `None`。
    ///
    /// 这一轮派出去的后台任务还在跑的话，从现在起它们改的东西不在任何一轮的
    /// 时间窗里 —— 记一个 [`BgWindow`]。
    async fn close_turn_window(&self, session_id: &str) -> Option<(u64, HashSet<String>)> {
        let (not_mine, mine) = self.settle_turn_apps(session_id).await;
        let since = self.0.turn_starts.lock().await.remove(session_id);
        if self.0.bg_tasks.lock().await.contains_key(session_id) {
            self.0
                .bg_windows
                .lock()
                .await
                .insert(session_id.to_owned(), BgWindow { since_ms: crate::schedule::now_ms(), apps: mine });
        }
        since.map(|s| (s, not_mine))
    }

    /// `since_ms` 之后这个会话改过的应用各存一版（`not_mine` 里的让给别的
    /// 会话），重启在跑的后台服务，告诉界面，再请模型给新版本起名。另起任务
    /// 做，不堵通知循环。
    fn spawn_app_snapshot(&self, session_id: &str, since_ms: u64, not_mine: HashSet<String>) {
        let s = self.clone();
        let sid = session_id.to_owned();
        crate::ipc::spawn(async move {
            let root = s.apps_dir();
            let said = s.0.turn_said.lock().await.get(&sid).cloned();
            let (r, sid2, said2) = (root.clone(), sid.clone(), said.clone());
            let changed = tokio::task::spawn_blocking(move || {
                crate::apps::snapshot_touched_except(
                    &r,
                    // 往前留两秒：通知到这里有延迟，文件时间戳也有粒度。
                    since_ms.saturating_sub(2000),
                    &sid2,
                    said2.as_deref(),
                    &not_mine,
                )
            })
            .await
            .unwrap_or_default();
            if changed.is_empty() {
                return;
            }
            let mode = s.config().await.sandbox;
            for id in &changed {
                s.app_host().restart_if_running(&root, id, mode).await;
            }
            s.emit("apps_changed", serde_json::json!({ "sessionId": sid, "ids": changed }));
            // 版本先存、先告诉界面，名字随后：请模型按这一版的改动起个名字
            // （起好了再发一次 apps_changed）。只起刚存的这一版；更早没名字的
            // 留给版本页打开时补。
            for id in &changed {
                s.name_app_versions(id, Some(&sid), said.clone(), 1).await;
            }
        });
    }

    /// 起名用哪个模型：配了便宜档用便宜档 —— 起名和只读侦察、判危是同一类活
    /// （便宜、够用、可降级）；没配就用主模型，不然绝大多数人（没配便宜档）
    /// 永远看不到这个功能。给了 `session_id` 按那个会话的模型来（它可能钉了
    /// 别的服务方），没给按全局默认。解析不出来（没配服务方、缺密钥）是 `None`。
    async fn naming_endpoint(&self, session_id: Option<&str>) -> Option<riot_protocol::ModelEndpoint> {
        let (config, provider, model) = match session_id {
            Some(sid) => self.session_endpoint(sid).await.ok()?,
            None => {
                let config = self.config().await;
                let provider = config.active_provider.clone();
                let model = config.resolve_named(&provider, &config.active_model).ok()?;
                (config, provider, model)
            }
        };
        // 额外请求头里的 `${session_id}` 按它展开；没有会话就给个固定的名字。
        let tag = session_id.unwrap_or("riot-naming");
        config
            .subagent_target_for(&provider, &model.model)
            .and_then(|(pid, m)| config.resolve_named(pid, m).ok())
            .and_then(|cheap| cheap.to_endpoint(tag).ok())
            .or_else(|| model.to_endpoint(tag).ok())
    }

    /// 应用界面里的 `riot.ai.complete`：替应用调一次模型，把回答给它。
    ///
    /// 用哪个模型和起名是同一条规矩（[`Self::naming_endpoint`]）：配了便宜档用
    /// 便宜档，没配用默认模型。密钥只在宿主和内核之间，应用拿到的只有回答。
    /// 能不能调只看权限；次数、大小、并发都不设上限（[`crate::app_ai`] 的
    /// `[取舍]`）。每一次（成了没成）都记用量、进应用的活动记录。
    pub async fn app_complete(&self, id: &str, request: crate::app_ai::Request) -> HostResult<String> {
        use crate::app_ai;
        let root = self.apps_dir();
        let blocking = |e: tokio::task::JoinError| HostError::from(ui_error!("host.apps.failed"; e));
        let prepared = {
            let (root, id) = (root.clone(), id.to_owned());
            tokio::task::spawn_blocking(move || {
                crate::app_perms::check_use(&root, &id, "ai")?;
                app_ai::prepare(request)
            })
            .await
            .map_err(blocking)??
        };
        let model = self.naming_endpoint(None).await.ok_or_else(|| ui_error!("host.apps.aiNoModel"))?;
        let model_name = model.model.clone();
        let day = app_ai::today();
        {
            // 次数在模型解析出来之后记：没配服务方的那一次根本没发。
            let (root, id, day) = (root.clone(), id.to_owned(), day.clone());
            tokio::task::spawn_blocking(move || app_ai::note_call(&root, &id, &day)).await.map_err(blocking)?;
        }
        let resp = self
            .kernel_call(RpcRequest::AppComplete {
                model: Box::new(model),
                system: prepared.system,
                messages: prepared.messages,
                max_output_tokens: prepared.max_output_tokens,
            })
            .await;
        let (out, detail, tokens) = match resp {
            Ok(RpcResponse::Completion { text, input_tokens, output_tokens }) => {
                (Ok(text), "ok", Some((input_tokens, output_tokens)))
            }
            Ok(_) => (Err(HostError::from(ui_error!("host.apps.failed"; "unexpected reply"))), "failed", None),
            Err(e) => (Err(e), "failed", None),
        };
        let id = id.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some((input, output)) = tokens {
                app_ai::note_tokens(&root, &id, &day, input, output);
            }
            crate::app_perms::record(&root, &id, "ai", &model_name, detail);
        })
        .await;
        out
    }

    /// 常驻的后台服务对一次账：该常驻的（清单声明了、用户没关）没在跑就拉起来
    /// （见 [`crate::app_host::AppHost::keep`]）。宿主启动后调一次，之后定时调。
    pub async fn keep_resident_apps(&self) {
        let root = self.apps_dir();
        let ids = {
            let root = root.clone();
            tokio::task::spawn_blocking(move || crate::apps::resident_ids(&root)).await.unwrap_or_default()
        };
        if ids.is_empty() {
            return;
        }
        let mode = self.config().await.sandbox;
        for id in ids {
            self.app_host().keep(&root, &id, mode).await;
        }
    }

    /// 应用在菜单栏上放一项、换一项（`title` 有字）或收走（`None` / 空）。
    /// `source` 是谁在设：界面还是后台服务 —— 谁设的谁收（见 app_host）。
    ///
    /// 放之前判权限（清单声明了 `menubar`、应用已信任、用户没关）；收走不用判。
    pub async fn app_menubar_set(
        &self,
        id: &str,
        title: Option<String>,
        tooltip: Option<String>,
        source: crate::app_host::MenuSource,
    ) -> HostResult<()> {
        let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
            self.app_host().menubar_clear(id, Some(source));
            return Ok(());
        };
        let (root, app) = (self.apps_dir(), id.to_owned());
        let name = tokio::task::spawn_blocking(move || {
            crate::app_perms::check_use(&root, &app, "menubar")?;
            let name = crate::apps::manifest(&root, &app)?.name;
            crate::app_perms::record(&root, &app, "menubar", "", "set");
            Ok::<_, UiError>(name)
        })
        .await
        .map_err(|e| HostError::from(ui_error!("host.apps.failed"; e)))??;
        Ok(self.app_host().menubar_set(id, &name, &title, tooltip.as_deref().unwrap_or_default(), source)?)
    }

    /// 应用的后台服务要发一条系统通知（经 `RIOT_API_URL`）。权限、频率和界面
    /// 发的是同一套；标题前面带应用名。这台宿主发不了通知（没有桌面）时报错。
    pub async fn app_server_notify(&self, id: &str, title: &str, body: &str) -> HostResult<()> {
        let title: String = title.trim().chars().take(120).collect();
        let body: String = body.chars().take(500).collect();
        if title.is_empty() {
            return Err(ui_error!("host.apps.badRequest"; "title is empty").into());
        }
        let send = self.app_host().notifier();
        let (root, app) = (self.apps_dir(), id.to_owned());
        tokio::task::spawn_blocking(move || {
            // 先看有没有这项权限，再看这台宿主发不发得了，最后才占频率的名额、
            // 记一笔：发不出去的不该算数。
            crate::app_perms::check_use(&root, &app, "notifications")?;
            let send = send.ok_or_else(|| ui_error!("host.apps.notifyUnsupported"))?;
            crate::app_perms::notify_slot(&app)?;
            let name = crate::apps::manifest(&root, &app)?.name;
            crate::app_perms::record(&root, &app, "notifications", &title, "sent");
            send(&format!("{name} · {title}"), &body);
            Ok::<_, UiError>(())
        })
        .await
        .map_err(|e| HostError::from(ui_error!("host.apps.failed"; e)))??;
        Ok(())
    }

    /// 给应用还没名字的版本起名：请模型按每一版的改动说一句"改了什么"，存到
    /// 版本上（`apps::set_version_name`）。最多起 `limit` 个，新的先起；返回
    /// 起了几个。每起好一个就广播一次 `apps_changed`，版本页跟着刷新。
    ///
    /// 两个入口：
    ///
    /// - 一轮结束、存完版本之后（`session_id` 和 `said` 是这一轮的；`said` 是
    ///   用户这一轮说的整句话，给这个会话刚存的那一版当参考）。
    /// - 打开版本页时给以前的版本补（都没有；各版本用提交说明里记的那一句）。
    ///
    /// 起不出来不报错：版本页照旧显示原来那句话。
    pub async fn name_app_versions(
        &self,
        app_id: &str,
        session_id: Option<&str>,
        said: Option<String>,
        limit: usize,
    ) -> usize {
        if !self.0.name_sessions {
            return 0;
        }
        let Some(model) = self.naming_endpoint(session_id).await else {
            return 0;
        };
        let ask = |said: Option<String>, changes: String| {
            let state = self.clone();
            let model = model.clone();
            async move {
                let resp = state
                    .kernel_call(RpcRequest::AppSuggestVersionName {
                        model: Box::new(model),
                        said,
                        changes,
                    })
                    .await;
                match resp {
                    Ok(RpcResponse::NameSuggested { name }) => name,
                    Ok(_) => None,
                    Err(e) => {
                        tracing::debug!(error = %e, "版本起名的请求没发出去");
                        None
                    }
                }
            }
        };
        self.name_app_versions_with(app_id, session_id, said, limit, ask)
            .await
    }

    /// [`Self::name_app_versions`] 的编排，问模型那一步由 `ask` 给（测试里换成假的）。
    async fn name_app_versions_with<F, Fut>(
        &self,
        app_id: &str,
        session_id: Option<&str>,
        said: Option<String>,
        limit: usize,
        ask: F,
    ) -> usize
    where
        F: Fn(Option<String>, String) -> Fut,
        Fut: std::future::Future<Output = Option<String>>,
    {
        // 连着两个起不出来就收手：多半是模型用不了（没额度、断网），剩下的
        // 一个个去试只是白等。
        const GIVE_UP_AFTER: usize = 2;

        /// 占着"这个应用正在起名"的位置，离开时（包括任务被丢掉、中途 panic）
        /// 让出来 —— 不让的话这个应用到重启之前都起不了名。
        struct Slot<'a>(&'a std::sync::Mutex<HashSet<String>>, &'a str);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(self.1);
            }
        }
        if limit == 0
            || !self
                .0
                .naming_apps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(app_id.to_owned())
        {
            return 0;
        }
        let _slot = Slot(&self.0.naming_apps, app_id);
        let root = self.apps_dir();
        let pending = {
            let (r, id) = (root.clone(), app_id.to_owned());
            tokio::task::spawn_blocking(move || crate::apps::unnamed_versions(&r, &id, usize::MAX))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        };
        let mut named = 0;
        let mut asked = 0;
        let mut misses_in_a_row = 0;
        for v in pending {
            if asked >= limit || misses_in_a_row >= GIVE_UP_AFTER {
                break;
            }
            let key = (app_id.to_owned(), v.id.clone());
            if self.0.naming_failed.lock().await.contains(&key) {
                continue;
            }
            asked += 1;
            // 这一轮的整句话只给这个会话的版本用：别的版本是别的轮次改的。
            let hint = match (&said, session_id) {
                (Some(full), Some(sid)) if v.session_id.as_deref() == Some(sid) => Some(full.clone()),
                _ => v.said.clone(),
            };
            let changes = {
                let (r, id, ver) = (root.clone(), app_id.to_owned(), v.id.clone());
                tokio::task::spawn_blocking(move || crate::apps::version_changes(&r, &id, &ver))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
            };
            let name = match changes {
                Some(changes) => ask(hint, changes).await,
                // 没有改动可看（空提交、读不出来）：没什么可起的，也别再试。
                None => None,
            };
            let saved = match name {
                Some(name) => {
                    let (r, id, ver) = (root.clone(), app_id.to_owned(), v.id.clone());
                    tokio::task::spawn_blocking(move || crate::apps::set_version_name(&r, &id, &ver, &name))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .is_some()
                }
                None => false,
            };
            if saved {
                named += 1;
                misses_in_a_row = 0;
                self.emit(
                    "apps_changed",
                    serde_json::json!({ "sessionId": session_id.unwrap_or_default(), "ids": [app_id] }),
                );
            } else {
                misses_in_a_row += 1;
                self.0.naming_failed.lock().await.insert(key);
            }
        }
        named
    }

    /// 请模型按会话的第一句话起个名字，起好了换掉首句截断。
    ///
    /// 在后台做，不挡这一轮：起名是一次独立的小请求（`session.suggest_title`，
    /// 内核那边见 `riot_kernel::naming`），和正在跑的轮子互不相干。起不出来
    /// （请求失败、超时、输出不像标题）什么都不发生 —— 首句截断留着，用户
    /// 看不到任何报错。
    ///
    /// `[约束]` 只在第一句话**提交成功之后**发。被 hook 拦下、内核没起来的
    /// 那一轮根本没开始，为它花一次请求起名没有意义。
    fn spawn_title_suggestion(
        &self,
        session_id: &str,
        excerpt: String,
        text: String,
        model: riot_protocol::ModelEndpoint,
    ) {
        let state = self.clone();
        let session_id = session_id.to_owned();
        crate::ipc::spawn(async move {
            let resp = state
                .kernel_call(RpcRequest::SessionSuggestTitle {
                    model: Box::new(model),
                    text,
                })
                .await;
            let title = match resp {
                Ok(RpcResponse::NameSuggested { name: Some(t) }) => t,
                Ok(_) => return,
                Err(e) => {
                    tracing::debug!(error = %e, "起名请求没发出去，会话标题留着首句截断");
                    return;
                }
            };
            state
                .adopt_suggested_title(&session_id, &excerpt, title)
                .await;
        });
    }

    /// 把模型起的名字换上去 —— 前提是标题**还是当初那个首句截断**。返回换没换。
    ///
    /// 起名要一两秒，这期间标题可能已经不是它出发时的样子了：
    ///
    /// - 用户手动改了名：那是他自己起的，不动。
    /// - 那句话被撤回了（`PromptWithdrawn`）：自动标题跟着清掉了，这个名字
    ///   说的是一句没发出去的话。
    /// - 撤回之后又发了另一句：标题已经是新那句的截断，新的起名请求在路上。
    ///
    /// 三种都落在同一个判据上：自动标题不等于 `excerpt`，或者有手动标题。
    pub(crate) async fn adopt_suggested_title(
        &self,
        session_id: &str,
        excerpt: &str,
        title: String,
    ) -> bool {
        {
            let mut g = self.0.sessions.lock().await;
            let Some(m) = g.get_mut(session_id) else {
                return false;
            };
            if m.custom_title.is_some()
                || m.auto_title.as_deref() != Some(excerpt)
                || title == excerpt
            {
                return false;
            }
            m.auto_title = Some(title.clone());
        }
        self.persist_index().await;
        // 侧栏（桌面窗口和网页版）靠这条重拉会话表。
        self.emit_sessions_changed();
        // 尽力同步给内核：会话摘录的头部和 INDEX 里有会话的名字。失败无妨 ——
        // 标题以宿主为准，摘录下次重写时会从索引里读到它。
        if let Err(e) = self
            .kernel_call(RpcRequest::SessionSetAutoTitle {
                session_id: sid(session_id),
                title: Some(title),
            })
            .await
        {
            tracing::debug!(error = %e, "新标题没同步到内核(以宿主为准,无妨)");
        }
        true
    }

    /// 宿主自己发起了一轮:置 busy,顺手把上一轮的失败清掉 —— 用户又发
    /// 了一句,说明旧错误已经处理过(或者想再试),不该继续挂在末尾。
    async fn mark_turn_started(&self, session_id: &str) {
        if let Some(m) = self.0.sessions.lock().await.get_mut(session_id) {
            m.busy = true;
            m.awaiting_user = false;
            m.last_error = None;
        }
    }

    /// 丢掉指定助手消息及其后的一切，从它前面那条用户提示再跑一轮。
    pub async fn regenerate_turn(&self, session_id: &str, message_id: &str) -> HostResult<()> {
        self.require_sink(session_id).await?;
        self.ensure_hydrated(session_id).await?;
        let (config, provider, model) = self.session_endpoint(session_id).await?;
        let turn_config = self
            .build_turn_config(&config, &provider, model, session_id)
            .await?;
        self.kernel_call(RpcRequest::TurnRegenerate {
            session_id: sid(session_id),
            message_id: message_id.to_owned(),
            config: Box::new(turn_config),
        })
        .await?;
        self.mark_turn_started(session_id).await;
        Ok(())
    }

    /// 编辑一条用户提问并从它重新开始：换文字（以及可选的图片）、丢掉之后的一切、再跑一轮。
    /// 和 [`Self::regenerate_turn`] 同一套装配。
    pub async fn resend_turn(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        images: Option<Vec<riot_protocol::ImageInput>>,
    ) -> HostResult<()> {
        self.require_sink(session_id).await?;
        self.ensure_hydrated(session_id).await?;
        let (config, provider, model) = self.session_endpoint(session_id).await?;
        let turn_config = self
            .build_turn_config(&config, &provider, model, session_id)
            .await?;
        self.0.turn_said.lock().await.insert(session_id.to_owned(), text.to_owned());
        self.kernel_call(RpcRequest::TurnResend {
            session_id: sid(session_id),
            message_id: message_id.to_owned(),
            text: text.to_owned(),
            images,
            config: Box::new(turn_config),
        })
        .await?;
        self.mark_turn_started(session_id).await;
        Ok(())
    }

    /// 把"此刻"的配置快照打包成随轮传给内核的 [`riot_protocol::TurnConfig`]。
    ///
    /// 内核不读 config.json / auth.json —— 模型端点(含明文 key)、联网/视觉
    /// 目标、limits、会话设置,全部在宿主解析好传过去。每轮现打包,
    /// 用户中途改设置下一轮就生效(和内嵌时代的"每轮现装"同一条线)。
    async fn build_turn_config(
        &self,
        config: &AppConfig,
        provider: &str,
        model: crate::config::ResolvedModel,
        session_id: &str,
    ) -> HostResult<riot_protocol::TurnConfig> {
        let endpoint = model.to_endpoint(session_id)?;

        // 可选的辅助端点:解析失败一律降级成 None(它们都是省钱/增强的
        // 可选项,配坏了不该挡住主流程),内核侧各有兜底。
        let named = |target: Option<(&str, &str)>| -> Option<riot_protocol::ModelEndpoint> {
            let (pid, m) = target?;
            config
                .resolve_named(pid, m)
                .inspect_err(|e| tracing::warn!(error = %e, "辅助模型解析失败"))
                .ok()?
                .to_endpoint(session_id)
                .inspect_err(|e| tracing::warn!(error = %e, "辅助模型缺密钥"))
                .ok()
        };
        let cheap_model = named(config.subagent_target_for(provider, &model.model));
        let distill = named(config.web.distill_target());
        let describe = named(config.vision_target_for(provider, &model.model));

        let (mode, planning, python_venv, system_prompt, thinking, multitask) = {
            let g = self.0.sessions.lock().await;
            let m = g.get(session_id).ok_or(HostError::NoSession)?;
            (
                m.mode,
                m.planning,
                m.python_venv.clone(),
                m.system_prompt.clone(),
                m.thinking,
                m.multitask,
            )
        };

        Ok(riot_protocol::TurnConfig {
            model: endpoint,
            cheap_model,
            planning,
            web: riot_protocol::WebSetup {
                fetch_enabled: config.web.fetch_enabled,
                search_enabled: config.web.search_ready(),
                // 内置地址不传给内核进程，由内核自己补。覆盖才写进 turn。
                searxng_url: crate::config::normalize_searxng_url(&config.web.searxng_url),
                distill,
            },
            vision: riot_protocol::VisionSetup {
                accepts_images: config.takes_images(provider, &model.model),
                describe,
            },
            limits: riot_protocol::TurnLimits {
                ask_timeout_secs: config.ask_timeout_secs,
                max_turns: config.max_turns,
                // 这个模型填了窗口就按窗口推，没填才用设置页那个全局数。
                // 内核只认最终的阈值 —— 窗口是宿主这边的配置概念，换算完
                // 就没必要再往下传一层。
                compact_threshold_tokens: model.compact_threshold(config.compact_threshold_tokens),
                sandbox: sandbox_kind(config.sandbox),
                sandbox_allow_read: config.sandbox_allow_read.clone(),
            },
            mode,
            rules: Vec::new(),
            python_venv,
            system_prompt_extra: system_prompt,
            thinking,
            multitask,
            plugins: config.plugin_refs(&self.0.config_path),
            user_env: self.user_env_vars().await,
            user_env_groups: self.user_env_groups().await,
            next_step: config.next_step,
        })
    }

    /// 用户环境变量所在的密钥文件：和 config.json 同目录（生产里就是
    /// `config::auth_path()`）。从 `config_path` 推，测试才指得到临时目录、
    /// 不会读写用户真实的 auth.json。
    fn auth_path(&self) -> PathBuf {
        self.0.config_path.with_file_name("auth.json")
    }

    /// 全部用户环境变量（名字 + 值）。只给内核注入用，**不要**交给前端 ——
    /// 设置页拿的是 [`Self::user_env_names`]。
    async fn user_env_vars(&self) -> Vec<riot_protocol::UserEnvVar> {
        let path = self.auth_path();
        let (vars, mut scopes) = tokio::task::spawn_blocking(move || {
            (
                crate::config::load_user_env_at(&path),
                crate::config::load_user_env_scopes_at(&path),
            )
        })
        .await
        .unwrap_or_default();
        vars.into_iter()
            .map(|(name, value)| riot_protocol::UserEnvVar {
                scope: scopes.remove(&name).unwrap_or_default(),
                name,
                value,
            })
            .collect()
    }

    /// 设置页显示用：名字 + 打码后的值。整值不出宿主。
    pub async fn user_env_names(&self) -> Vec<crate::config::UserEnvEntry> {
        let config = self.config().await;
        self.user_env_vars()
            .await
            .into_iter()
            .map(|v| crate::config::UserEnvEntry {
                masked: crate::config::mask_env_value(&v.value),
                scope: v.scope.clone(),
                used_by: config
                    .mcp_servers
                    .iter()
                    .filter(|s| s.env_ref_names().contains(&v.name.as_str()))
                    .map(|s| s.id.clone())
                    .collect(),
                name: v.name,
            })
            .collect()
    }

    /// 写一个用户环境变量（空值 = 删除），并立刻推给内核 —— 对话里的表单
    /// 填完，模型的下一条命令就要用上。
    ///
    /// `[约束]` 值不能出现在任何日志或错误消息里，这个函数体内不许有带
    /// `value` 的 tracing。
    pub async fn set_user_env(&self, name: &str, value: &str) -> HostResult<()> {
        let path = self.auth_path();
        let (name_owned, value_owned) = (name.to_owned(), value.to_owned());
        tokio::task::spawn_blocking(move || {
            crate::config::save_user_env_at(&path, &name_owned, &value_owned)
        })
        .await
        .map_err(|e| ui_error!("host.env.saveFailed"; e))??;
        self.push_user_env().await;
        // 引用了它的 MCP 服务器要按新值重起（或因为删了而停下）。spec 变了
        // reconcile 才会动它，没引用它的服务器不受影响。
        let referenced = self
            .config()
            .await
            .mcp_servers
            .iter()
            .any(|s| s.enabled && s.env_ref_names().contains(&name));
        if referenced {
            self.reconcile_mcp().await;
        }
        Ok(())
    }

    /// 全部变量组说明（按前缀排序）。不是机密，前后端与内核共用。
    pub async fn user_env_groups(&self) -> Vec<riot_protocol::UserEnvGroup> {
        let path = self.auth_path();
        tokio::task::spawn_blocking(move || crate::config::load_user_env_groups_at(&path))
            .await
            .unwrap_or_default()
    }

    /// 改一个用户环境变量的范围（设置页），并推给内核。
    pub async fn set_user_env_scope(&self, name: &str, scope: Vec<String>) -> HostResult<()> {
        let path = self.auth_path();
        let name_owned = name.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::config::save_user_env_scope_at(&path, &name_owned, &scope)
        })
        .await
        .map_err(|e| ui_error!("host.env.saveFailed"; e))??;
        self.push_user_env().await;
        Ok(())
    }

    /// 写或删一条变量组说明（空 = 删除），并推给内核。
    pub async fn set_user_env_group(&self, prefix: &str, description: &str) -> HostResult<()> {
        let path = self.auth_path();
        let (prefix_owned, desc_owned) = (prefix.to_owned(), description.to_owned());
        tokio::task::spawn_blocking(move || {
            crate::config::save_user_env_group_at(&path, &prefix_owned, &desc_owned)
        })
        .await
        .map_err(|e| ui_error!("host.env.saveFailed"; e))??;
        self.push_user_env().await;
        Ok(())
    }

    // ── 会话里临时存的机密值（会话设置的「敏感值」）──────────
    //
    // 值活在内核进程里（`riot_tools::user_env` 的会话层），宿主只是转一手。
    // `[约束]` 这几个函数体内不许有带值的 tracing。

    pub async fn secrets_list(
        &self,
        session_id: &str,
    ) -> HostResult<Vec<riot_protocol::secret::SessionSecretInfo>> {
        match self
            .kernel_call(RpcRequest::SecretsList {
                session_id: sid(session_id),
            })
            .await?
        {
            RpcResponse::Secrets { items } => Ok(items),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "secrets.list"),
            ))),
        }
    }

    pub async fn secrets_reveal(&self, session_id: &str, name: &str) -> HostResult<String> {
        match self
            .kernel_call(RpcRequest::SecretsReveal {
                session_id: sid(session_id),
                name: name.to_owned(),
            })
            .await?
        {
            RpcResponse::SecretValue { value } => Ok(value.into_inner()),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "secrets.reveal"),
            ))),
        }
    }

    pub async fn secrets_remove(&self, session_id: &str, name: &str) -> HostResult<()> {
        self.kernel_call(RpcRequest::SecretsRemove {
            session_id: sid(session_id),
            name: name.to_owned(),
        })
        .await?;
        Ok(())
    }

    pub async fn secrets_set_scope(
        &self,
        session_id: &str,
        name: &str,
        scope: Vec<String>,
    ) -> HostResult<()> {
        self.kernel_call(RpcRequest::SecretsScope {
            session_id: sid(session_id),
            name: name.to_owned(),
            scope,
        })
        .await?;
        Ok(())
    }

    /// 存为永久：值和范围写进「设置 → 环境变量」，再从会话层删掉。同名的设置层
    /// 变量会被覆盖（界面上先确认过）。
    ///
    /// 顺序是先写设置、再删会话层：中途失败时值至少还在一处。
    pub async fn secrets_promote(&self, session_id: &str, name: &str) -> HostResult<()> {
        let scope = self
            .secrets_list(session_id)
            .await?
            .into_iter()
            .find(|v| v.name == name)
            .map(|v| v.scope)
            .unwrap_or_default();
        let value = self.secrets_reveal(session_id, name).await?;
        let path = self.auth_path();
        let name_owned = name.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::config::save_user_env_at(&path, &name_owned, &value)?;
            crate::config::save_user_env_scope_at(&path, &name_owned, &scope)
        })
        .await
        .map_err(|e| ui_error!("host.env.saveFailed"; e))??;
        self.push_user_env().await;
        self.secrets_remove(session_id, name).await
    }

    /// 把用户环境变量的全量推给内核。启动时、改了之后调用。
    pub async fn push_user_env(&self) {
        let vars = self.user_env_vars().await;
        let groups = self.user_env_groups().await;
        if let Err(e) = self.kernel_call(RpcRequest::EnvSet { vars, groups }).await {
            tracing::warn!(error = %e, "用户环境变量没送到内核");
        }
    }

    /// 上下文编辑：替换一条历史消息的文本段（以及可选的图片）。空闲时才能做，内核会拒绝并发。
    pub async fn edit_message(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        images: Option<Vec<riot_protocol::ImageInput>>,
    ) -> HostResult<()> {
        self.ensure_hydrated(session_id).await?;
        self.kernel_call(RpcRequest::HistoryEdit {
            session_id: sid(session_id),
            message_id: message_id.to_owned(),
            text: text.to_owned(),
            images,
        })
        .await?;
        Ok(())
    }

    /// 上下文删除：抹掉一条历史消息的可见内容，空心则整条移除。
    pub async fn delete_message(&self, session_id: &str, message_id: &str) -> HostResult<()> {
        self.ensure_hydrated(session_id).await?;
        self.kernel_call(RpcRequest::HistoryDelete {
            session_id: sid(session_id),
            message_id: message_id.to_owned(),
        })
        .await?;
        Ok(())
    }

    pub async fn restore_preview(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> HostResult<riot_protocol::RestorePreview> {
        self.ensure_hydrated(session_id).await?;
        match self
            .kernel_call(RpcRequest::HistoryRestorePreview {
                session_id: sid(session_id),
                message_id: message_id.to_owned(),
            })
            .await?
        {
            RpcResponse::RestorePreview(p) => Ok(p),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!(
                    "host.kernel.unexpectedReply",
                    method = "history.restore_preview"
                ),
            ))),
        }
    }

    pub async fn restore_checkpoint(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> HostResult<riot_protocol::RestoreResult> {
        self.ensure_hydrated(session_id).await?;
        match self
            .kernel_call(RpcRequest::HistoryRestore {
                session_id: sid(session_id),
                message_id: message_id.to_owned(),
            })
            .await?
        {
            RpcResponse::HistoryRestored(r) => Ok(r),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "history.restore"),
            ))),
        }
    }

    pub async fn redo_checkpoint(
        &self,
        session_id: &str,
    ) -> HostResult<riot_protocol::RestoreResult> {
        self.ensure_hydrated(session_id).await?;
        match self
            .kernel_call(RpcRequest::HistoryRedo {
                session_id: sid(session_id),
            })
            .await?
        {
            RpcResponse::HistoryRedone(r) => Ok(r),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "history.redo"),
            ))),
        }
    }

    /// 手动压缩会话历史（`/compact`）。完成时发 Compacted 事件。
    pub async fn compact_session(&self, session_id: &str) -> HostResult<()> {
        self.require_sink(session_id).await?;
        self.ensure_hydrated(session_id).await?;
        let (_config, _provider, model) = self.session_endpoint(session_id).await?;
        self.kernel_call(RpcRequest::SessionCompact {
            session_id: sid(session_id),
            model: Box::new(model.to_endpoint(session_id)?),
        })
        .await?;
        Ok(())
    }

    /// 上下文明细（输入框右下角的浮层）。和开轮同一份配置快照 —— 内核要
    /// 照它装出系统提示词和工具清单，才估得出各自占多少。
    pub async fn context_breakdown(
        &self,
        session_id: &str,
    ) -> HostResult<riot_protocol::ContextBreakdown> {
        self.ensure_hydrated(session_id).await?;
        let (config, provider, model) = self.session_endpoint(session_id).await?;
        let turn_config = self
            .build_turn_config(&config, &provider, model, session_id)
            .await?;
        match self
            .kernel_call(RpcRequest::SessionContextBreakdown {
                session_id: sid(session_id),
                config: Box::new(turn_config),
            })
            .await?
        {
            RpcResponse::ContextBreakdown(b) => Ok(b),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!(
                    "host.kernel.unexpectedReply",
                    method = "session.context_breakdown"
                ),
            ))),
        }
    }

    /// `@` 补全菜单的文件搜索。查询为空时给项目里的前几个文件。
    /// 纯 cwd 函数,库两边都链接 —— 宿主本地调,不走 RPC。
    pub async fn search_files(
        &self,
        session_id: &str,
        query: &str,
        limit: Option<usize>,
    ) -> HostResult<Vec<String>> {
        let root = self.session_root(session_id).await?;
        Ok(crate::file_search::search_files(&root, query, limit).await)
    }

    /// 项目内全文内容搜索（文件树的内容搜索模式）。
    pub async fn search_content(
        &self,
        session_id: &str,
        query: &str,
        limit: Option<usize>,
    ) -> HostResult<crate::file_search::ContentSearchResult> {
        let root = self.session_root(session_id).await?;
        Ok(crate::file_search::search_content(&root, query, limit).await)
    }

    /// 文件树的一层目录。读目录是同步阻塞的（大目录几千次 stat），扔给
    /// 阻塞线程池 —— 和 `mentions` 的遍历同一个理由：占着 async 线程的话
    /// 界面上表现为整个应用卡一下。
    pub async fn list_dir(
        &self,
        session_id: &str,
        rel: &str,
    ) -> HostResult<crate::tree::DirListing> {
        let root = self.session_root(session_id).await?;
        let rel = rel.to_owned();
        Ok(
            tokio::task::spawn_blocking(move || crate::tree::list_dir(&root, &rel))
                .await
                .map_err(|e| ui_error!("host.dir.readFailed"; e))??,
        )
    }

    /// 展开一条自定义命令。None = 没这条命令或它是内置的。
    pub async fn slash_expand(
        &self,
        session_id: &str,
        name: &str,
        args: &str,
    ) -> HostResult<Option<String>> {
        let root = self.session_root(session_id).await?;
        let plugins = self.loaded_plugins().await;
        Ok(crate::slash::expand(Some(&root), &plugins, name, args))
    }

    // ── 插件 ──────────────────────────────────────────

    /// 启用中的插件，按内核那份加载器读好。设置页列技能 / 命令 / hooks
    /// 和展开斜杠命令都用它 —— 和内核每轮看到的是同一个解释。
    pub async fn loaded_plugins(&self) -> Vec<riot_config::plugins::Loaded> {
        let config = self.config().await;
        let config_path = self.0.config_path.clone();
        tokio::task::spawn_blocking(move || crate::plugins::loaded_enabled(&config, &config_path))
            .await
            .unwrap_or_default()
    }

    /// 让内核把 `plugin` 带的 MCP 服务器停掉，直到 [`Self::resume_plugin_mcp`]。
    ///
    /// 卸载、升级、用链接目录替换正式版，都要动 `plugins/<id>/`。而它带的
    /// MCP 服务器就是从那个目录里起的进程 —— 可执行文件在里面、工作目录
    /// 就是插件根。macOS / Linux 上 unlink 一个正在用的文件没事，Windows
    /// 上删一个还在跑的 exe、挪一个被当作工作目录的文件夹，都是
    /// Access denied，而且对方不退出就一直是。所以顺序必须是先停进程再动
    /// 目录，不能反过来。
    ///
    /// `mcp.reconcile` 是等内核把进程真杀掉、收尸完才回的（`stdio::terminate`
    /// 等到 `wait()` 返回），所以这里回来就能动磁盘。内核不在的话没有进程
    /// 可停，reconcile 只记一条 warn，照样往下走。
    async fn quiesce_plugin_mcp(&self, plugin: &str) {
        self.0.mcp_quiesced.lock().await.insert(plugin.to_owned());
        self.reconcile_mcp().await;
    }

    /// 解除 [`Self::quiesce_plugin_mcp`]。`reconcile` 为 true 时顺带把服务器
    /// 拉回来（动目录失败、插件还装着）；成功路径由 `commit_plugin_config`
    /// 自己 reconcile，不用重复一次。
    async fn resume_plugin_mcp(&self, plugin: &str, reconcile: bool) {
        self.0.mcp_quiesced.lock().await.remove(plugin);
        if reconcile {
            self.reconcile_mcp().await;
        }
    }

    /// 存配置 + 重连 MCP。插件注册表每变一次都要走这一趟：启停、装、卸
    /// 都可能让某个 MCP 服务器该起或该停。
    async fn commit_plugin_config(&self, config: AppConfig) {
        if let Err(e) = crate::config::save_at(&self.0.config_path, &config) {
            // 存不下也要让本次生效 —— 配置文件写不进去是另一个问题，不该
            // 顺带把刚装好的插件也变成不可用。
            tracing::warn!(error = %e, "插件注册表没能写进配置");
        }
        self.set_config(config).await;
        self.reconcile_mcp().await;
    }

    /// 启动时：把旧的能力包目录迁成插件。
    pub async fn migrate_legacy_packs(&self) {
        let mut config = self.config().await;
        let config_path = self.0.config_path.clone();
        let (changed, config) = tokio::task::spawn_blocking(move || {
            let changed = crate::plugins::migrate_legacy_packs(&mut config, &config_path);
            (changed, config)
        })
        .await
        .unwrap_or_else(|_| (false, AppConfig::default()));
        if changed {
            if let Err(e) = crate::config::save_at(&self.0.config_path, &config) {
                tracing::warn!(error = %e, "迁移结果没能写进配置");
            }
            self.set_config(config).await;
        }
    }

    /// 设置页的插件清单。可升级标记用最近一次拉到的市场清单，不走网络。
    pub async fn plugins_status(&self) -> Vec<crate::plugins::PluginStatus> {
        let config = self.config().await;
        let config_path = self.0.config_path.clone();
        let market = self.market_entries_cached().await;
        tokio::task::spawn_blocking(move || {
            crate::plugins::status_all(&config, &config_path, &market)
        })
        .await
        .unwrap_or_default()
    }

    async fn market_entries_cached(&self) -> Vec<crate::plugins::MarketEntry> {
        self.0
            .market_cache
            .lock()
            .await
            .as_ref()
            .map(|ms| ms.iter().flat_map(|m| m.plugins.iter().cloned()).collect())
            .unwrap_or_default()
    }

    /// 拉市场。`refresh == false` 且有缓存就直接给缓存。
    pub async fn plugins_market(&self, refresh: bool) -> Vec<crate::plugins::Marketplace> {
        if !refresh && let Some(cached) = self.0.market_cache.lock().await.clone() {
            return cached;
        }
        let config = self.config().await;
        let fetched =
            crate::plugins::fetch_markets(&config.plugin_marketplaces, &self.0.config_path).await;
        *self.0.market_cache.lock().await = Some(fetched.clone());
        fetched
    }

    /// 准备一次安装（取下来、读清单、出预览）。确认页看完再 `plugins_commit`。
    pub async fn plugins_prepare(
        &self,
        req: crate::plugins::SourceRequest,
    ) -> HostResult<crate::plugins::PluginPreview> {
        let config = self.config().await;
        // 市场来源要清单；缓存里没有就拉一次。
        let market = if matches!(req, crate::plugins::SourceRequest::Market { .. }) {
            self.plugins_market(false)
                .await
                .iter()
                .flat_map(|m| m.plugins.iter().cloned())
                .collect()
        } else {
            self.market_entries_cached().await
        };
        let (pending, preview) =
            crate::plugins::prepare(req, &config, &self.0.config_path, &market)
                .await
                .map_err(|e| HostError::Ui(e.to_ui()))?;
        self.0
            .pending_installs
            .lock()
            .await
            .insert(preview.token.clone(), pending);
        Ok(preview)
    }

    /// 用户点了确认。装完写注册表、重连 MCP。
    pub async fn plugins_commit(
        &self,
        token: &str,
        progress: impl Fn(crate::plugins::PluginProgress) + Send + Sync,
    ) -> HostResult<()> {
        let pending = self
            .0
            .pending_installs
            .lock()
            .await
            .remove(token)
            .ok_or_else(|| ui_error!("host.plugin.pendingExpired"))?;
        let id = pending.id.clone();
        // 先取：下载、解压都落在临时目录，旧版本照常跑着。
        let pending = crate::plugins::fetch(pending, &self.0.config_path, &progress)
            .await
            .map_err(|e| HostError::Ui(e.to_ui()))?;
        // 升级 / 换来源：旧版本的目录马上要被整个挪走，它带的服务器得先停
        // （见 `quiesce_plugin_mcp`）。新装的没这回事。
        let replacing = self.config().await.plugins.iter().any(|p| p.id == id);
        if replacing {
            self.quiesce_plugin_mcp(&id).await;
        }
        let committed = crate::plugins::commit(pending, &self.0.config_path, &progress).await;
        let entry = match committed {
            Ok(entry) => entry,
            Err(e) => {
                // 搬目录失败时旧版本原地没动（`swap_in` 会把挪开的放回去），
                // 它的服务器拉回来。自检失败那种新旧都已不在，reconcile 起不了
                // 什么，无害。
                if replacing {
                    self.resume_plugin_mcp(&id, true).await;
                }
                return Err(HostError::Ui(e.to_ui()));
            }
        };
        if replacing {
            self.resume_plugin_mcp(&id, false).await;
        }
        let mut config = self.config().await;
        match config.plugins.iter_mut().find(|p| p.id == id) {
            Some(slot) => {
                // 升级 / 换来源：保留用户的启停选择。
                let enabled = slot.enabled;
                *slot = entry;
                slot.enabled = enabled;
            }
            None => config.plugins.push(entry),
        }
        config.plugins.sort_by(|a, b| a.id.cmp(&b.id));
        self.commit_plugin_config(config).await;
        Ok(())
    }

    /// 放弃一次准备好的安装。
    pub async fn plugins_discard(&self, token: &str) {
        if let Some(p) = self.0.pending_installs.lock().await.remove(token) {
            crate::plugins::discard(p);
        }
    }

    pub async fn plugins_set_enabled(&self, id: &str, enabled: bool) -> HostResult<()> {
        let mut config = self.config().await;
        let slot = config
            .plugins
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| ui_error!("host.plugin.notInstalled", id = id))?;
        slot.enabled = enabled;
        self.commit_plugin_config(config).await;
        Ok(())
    }

    /// 卸载。顺序是**先停进程、再删目录、最后改注册表**：
    ///
    /// 1. 它带的 MCP 服务器就跑在这个目录里，不先停掉，Windows 上删目录是
    ///    Access denied（见 `quiesce_plugin_mcp`）。早先是删完目录才 reconcile，
    ///    表现就是"卸载报无权限，多点几次才成功"—— 成功那次只是进程碰巧退了。
    /// 2. 目录删失败时注册表不动、服务器拉回来：用户看到的仍是"装着"，
    ///    关掉占着它的东西（正在跑的文档转换、开着那个文件夹的窗口）再试。
    ///    删目录是先挪开再删的（`install::remove_tree`），失败时目录原样。
    pub async fn plugins_uninstall(&self, id: &str) -> HostResult<()> {
        let Some(entry) = self
            .config()
            .await
            .plugins
            .iter()
            .find(|p| p.id == id)
            .cloned()
        else {
            return Ok(()); // 幂等
        };
        self.quiesce_plugin_mcp(id).await;

        let config_path = self.0.config_path.clone();
        let removed =
            tokio::task::spawn_blocking(move || crate::plugins::uninstall(&entry, &config_path))
                .await
                .map_err(|e| HostError::Ui(ui_error!("host.plugin.taskFailed"; e)))
                .and_then(|r| r.map_err(|e| HostError::Ui(e.to_ui())));

        if let Err(e) = removed {
            self.resume_plugin_mcp(id, true).await;
            return Err(e);
        }
        // 现在才摘注册表：按此刻的配置改，别用进来时的快照 —— 删目录期间
        // 用户可能改了别的设置。注册表生效之后再解除 quiesce：此后它不在
        // 配置里，怎么 reconcile 都不会再起来。
        let mut config = self.config().await;
        config.plugins.retain(|p| p.id != id);
        self.commit_plugin_config(config).await;
        self.resume_plugin_mcp(id, false).await;
        Ok(())
    }

    /// 升级：按来源重新取一份、直接落地（不再过确认页 —— 用户装它时已经
    /// 看过一遍，升级改的只是版本）。
    pub async fn plugins_update(
        &self,
        id: &str,
        progress: impl Fn(crate::plugins::PluginProgress) + Send + Sync,
    ) -> HostResult<()> {
        let config = self.config().await;
        let entry = config
            .plugins
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| ui_error!("host.plugin.notInstalled", id = id))?;
        let req = crate::plugins::update_request(entry)
            .ok_or_else(|| ui_error!("host.plugin.notUpdatable", id = id))?;
        if matches!(req, crate::plugins::SourceRequest::Git { .. }) {
            progress(crate::plugins::PluginProgress::Cloning);
        }
        let preview = self.plugins_prepare(req).await?;
        if preview.plugin.id != id {
            // 市场里同名条目指向了另一个插件，或仓库改了名字。不装 —— 装了
            // 会多出一个 id、旧的还在。
            self.plugins_discard(&preview.token).await;
            return Err(HostError::Ui(ui_error!(
                "host.plugin.idMismatch",
                expected = id,
                actual = preview.plugin.id
            )));
        }
        self.plugins_commit(&preview.token, progress).await
    }

    /// 整体替换市场列表。回保存后的配置：前端拿它刷新设置页 —— 它手里那份
    /// `ConfigStatus` 是打开设置时拉的，不回的话开关和「移除」点了没有任何
    /// 可见变化，看着像按钮坏了。
    pub async fn plugins_set_marketplaces(
        &self,
        marketplaces: Vec<riot_config::config::MarketplaceConfig>,
    ) -> HostResult<crate::config::ConfigStatus> {
        let mut config = self.config().await;
        // id 唯一、非空；来源非空。
        let mut seen = std::collections::HashSet::new();
        for m in &marketplaces {
            if m.id.trim().is_empty() || m.source.trim().is_empty() || !seen.insert(m.id.clone()) {
                return Err(HostError::Ui(ui_error!(
                    "host.plugin.badMarketplace",
                    id = &m.id
                )));
            }
        }
        // 官方市场不可删（理由见 `OFFICIAL_MARKETPLACE`）。设置页不给它「移除」，
        // 走到这里的是旧版前端或远程客户端 —— 明说，别悄悄补回去让它以为删成了。
        if !seen.contains(riot_config::config::OFFICIAL_MARKETPLACE) {
            return Err(HostError::Ui(ui_error!(
                "host.plugin.officialMarketplaceRequired",
                id = riot_config::config::OFFICIAL_MARKETPLACE
            )));
        }
        config.plugin_marketplaces = marketplaces;
        // 写不进去就报错，和 `set_config` 一样。市场列表是纯配置，没有
        // `commit_plugin_config` 那种"刚装好的东西不能因此不可用"的理由 ——
        // 吞掉的话前端会闪一下「已保存」，重启后列表却是旧的。
        crate::config::save_at(&self.0.config_path, &config)?;
        self.set_config(config.clone()).await;
        *self.0.market_cache.lock().await = None;
        Ok(crate::config::ConfigStatus::of(config))
    }

    /// 排队面板：当前排着的插话。
    pub async fn queue_list(
        &self,
        session_id: &str,
    ) -> HostResult<Vec<riot_protocol::QueuedSummary>> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::QueueList {
                session_id: sid(session_id),
            })
            .await?
        {
            RpcResponse::QueueList { entries } => Ok(entries),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "queue.list"),
            ))),
        }
    }

    /// 删掉一条排队插话。false = 条目已经不在（被注入或早被删了）。
    pub async fn queue_remove(&self, session_id: &str, entry_id: &str) -> HostResult<bool> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::QueueRemove {
                session_id: sid(session_id),
                entry_id: entry_id.to_owned(),
            })
            .await?
        {
            RpcResponse::Removed { removed } => Ok(removed),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "queue.remove"),
            ))),
        }
    }

    /// 停掉一个后台子 agent。false = 没这个任务或它已经结束。
    pub async fn task_cancel(&self, session_id: &str, agent_id: &str) -> HostResult<bool> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::TaskCancel {
                session_id: sid(session_id),
                agent_id: riot_protocol::AgentId::from_raw(agent_id),
            })
            .await?
        {
            RpcResponse::Removed { removed } => Ok(removed),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "task.cancel"),
            ))),
        }
    }

    /// 一个子 agent 的会话：视图 + 消息。`task` 为 None = 内核不认识这个 id。
    pub async fn task_history(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> HostResult<TaskHistoryOut> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::TaskHistory {
                session_id: sid(session_id),
                agent_id: riot_protocol::AgentId::from_raw(agent_id),
            })
            .await?
        {
            RpcResponse::TaskHistory {
                task,
                messages,
                descendants,
            } => Ok(TaskHistoryOut {
                task,
                messages,
                descendants,
            }),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "task.history"),
            ))),
        }
    }

    /// 撤回一条排队插话，还给前端原始输入（放回输入框编辑）。
    pub async fn queue_take(
        &self,
        session_id: &str,
        entry_id: &str,
    ) -> HostResult<Option<riot_protocol::TurnInput>> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::QueueTake {
                session_id: sid(session_id),
                entry_id: entry_id.to_owned(),
            })
            .await?
        {
            RpcResponse::QueueTaken { input } => Ok(input),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "queue.take"),
            ))),
        }
    }

    pub async fn interrupt(&self, session_id: &str) -> HostResult<bool> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::TurnInterrupt {
                session_id: sid(session_id),
                interjection: false,
            })
            .await?
        {
            RpcResponse::Interrupted { cancelled } => Ok(cancelled),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "turn.interrupt"),
            ))),
        }
    }

    /// 本会话改了哪些文件、哪些行。给 review 视图。
    pub async fn changes(&self, session_id: &str) -> HostResult<Vec<riot_protocol::FileChange>> {
        self.ensure_hydrated(session_id).await?;
        match self
            .kernel_call(RpcRequest::SessionChanges {
                session_id: sid(session_id),
            })
            .await?
        {
            RpcResponse::Changes { changes } => Ok(changes),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "session.changes"),
            ))),
        }
    }

    /// 各轮各改了什么。给 `message_id` 就只算那一轮并带逐行差异。
    pub async fn turn_changes(
        &self,
        session_id: &str,
        message_id: Option<String>,
    ) -> HostResult<Vec<riot_protocol::TurnChanges>> {
        self.ensure_hydrated(session_id).await?;
        match self
            .kernel_call(RpcRequest::SessionTurnChanges {
                session_id: sid(session_id),
                message_id,
            })
            .await?
        {
            RpcResponse::TurnChanges { turns } => Ok(turns),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!(
                    "host.kernel.unexpectedReply",
                    method = "session.turn_changes"
                ),
            ))),
        }
    }

    pub async fn undo_turn(
        &self,
        session_id: &str,
        message_id: &str,
        redo: bool,
    ) -> HostResult<()> {
        self.ensure_hydrated(session_id).await?;
        self.kernel_call(RpcRequest::SessionUndoTurn {
            session_id: sid(session_id),
            message_id: message_id.to_owned(),
            redo,
        })
        .await?;
        Ok(())
    }

    /// 工作区相对所选基线的差异。Git 面板用。
    pub async fn git_changes(
        &self,
        session_id: &str,
        base: Option<&str>,
    ) -> HostResult<riot_protocol::GitChanges> {
        // 会话可能还没进内核内存（刚重启）——先水合，git 才知道以哪个目录为根。
        self.ensure_hydrated(session_id).await?;
        match self
            .kernel_call(RpcRequest::SessionGitChanges {
                session_id: sid(session_id),
                base: base.map(str::to_owned),
            })
            .await?
        {
            RpcResponse::GitChanges { git } => Ok(git),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!(
                    "host.kernel.unexpectedReply",
                    method = "session.git_changes"
                ),
            ))),
        }
    }

    /// 换权限档（动手之前问不问）。不动"在不在规划"—— 那是另一个维度，见
    /// [`Self::set_planning`]。
    ///
    /// 传 `Plan` 是旧写法（规划曾经挤在权限档里）：当成"进规划"，权限档不动。
    pub async fn set_mode(&self, session_id: &str, mode: PermissionMode) -> HostResult<()> {
        if mode == PermissionMode::Plan {
            return self.set_planning(session_id, true).await;
        }
        {
            let mut g = self.0.sessions.lock().await;
            g.get_mut(session_id).ok_or(HostError::NoSession)?.mode = mode;
        }
        self.persist_index().await;
        // 尽力同步给内核,让**正在跑的轮子**立刻按新档办。失败无妨:
        // 下一轮 TurnConfig 会带上新档。
        if let Err(e) = self
            .kernel_call(RpcRequest::ConfigSetMode {
                session_id: sid(session_id),
                mode,
            })
            .await
        {
            tracing::debug!(error = %e, "权限档没同步到内核(下一轮 TurnConfig 会带)");
        }
        Ok(())
    }

    /// 进 / 出规划模式。不动权限档：用户进规划前是哪一档，规划中、出规划后
    /// 还是哪一档。
    pub async fn set_planning(&self, session_id: &str, planning: bool) -> HostResult<()> {
        {
            let mut g = self.0.sessions.lock().await;
            g.get_mut(session_id).ok_or(HostError::NoSession)?.planning = planning;
        }
        self.persist_index().await;
        // 同步给内核的理由同 set_mode：正在跑的轮子立刻按新的工作方式办。
        if let Err(e) = self
            .kernel_call(RpcRequest::ConfigSetPlanning {
                session_id: sid(session_id),
                planning,
            })
            .await
        {
            tracing::debug!(error = %e, "规划开关没同步到内核(下一轮 TurnConfig 会带)");
        }
        Ok(())
    }

    /// 设置这个会话用的服务方 / 模型。下一轮生效。
    ///
    /// 只改这一个会话。全局 `activeProvider` / `activeModel` 不动 —— 那是
    /// 新会话的默认，也是设置页的「当前」。A 换模型不能把 B 带走。
    pub async fn set_session_model(
        &self,
        session_id: &str,
        provider: String,
        model: String,
    ) -> HostResult<()> {
        if !provider.is_empty() {
            let config = self.config().await;
            if config.provider(&provider).is_none() {
                return Err(
                    ui_error!("kernel.config.providerNotFound", id = provider.as_str()).into(),
                );
            }
        }
        {
            let mut g = self.0.sessions.lock().await;
            let m = g.get_mut(session_id).ok_or(HostError::NoSession)?;
            m.provider = provider;
            m.model = model;
        }
        self.persist_index().await;
        Ok(())
    }

    pub async fn scope_hosts(&self, session_id: &str) -> HostResult<Vec<String>> {
        self.require_session(session_id).await?;
        match self
            .kernel_call(RpcRequest::ScopeList {
                session_id: sid(session_id),
            })
            .await?
        {
            RpcResponse::ScopeHosts { hosts } => Ok(hosts),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "scope.list"),
            ))),
        }
    }

    pub async fn revoke_scope(&self, session_id: &str, host: &str) -> HostResult<()> {
        self.require_session(session_id).await?;
        self.kernel_call(RpcRequest::ScopeRevoke {
            session_id: sid(session_id),
            host: host.to_owned(),
        })
        .await?;
        Ok(())
    }

    /// 设置会话级采样覆盖。空字段继承 provider；下一轮生效
    /// (采样随 TurnConfig 的 ModelEndpoint 传,宿主登记即权威)。
    pub async fn set_sampling(
        &self,
        session_id: &str,
        sampling: crate::config::Sampling,
    ) -> HostResult<()> {
        {
            let mut g = self.0.sessions.lock().await;
            g.get_mut(session_id).ok_or(HostError::NoSession)?.sampling = sampling;
        }
        self.persist_index().await;
        Ok(())
    }

    /// 设置会话级思考策略。下一轮生效。
    pub async fn set_thinking(
        &self,
        session_id: &str,
        thinking: riot_protocol::ThinkingPolicy,
    ) -> HostResult<()> {
        {
            let mut g = self.0.sessions.lock().await;
            g.get_mut(session_id).ok_or(HostError::NoSession)?.thinking = thinking;
        }
        self.persist_index().await;
        Ok(())
    }

    /// 开/关会话的多任务模式。下一轮生效（随 TurnConfig 传给内核）。
    pub async fn set_multitask(&self, session_id: &str, on: bool) -> HostResult<()> {
        {
            let mut g = self.0.sessions.lock().await;
            g.get_mut(session_id).ok_or(HostError::NoSession)?.multitask = on;
        }
        self.persist_index().await;
        Ok(())
    }

    /// 界面按钮（转到后台 / 并行构建）→ 内核往当前轮塞一条带外提醒。
    /// false = 此刻没有轮在跑，按钮落空。
    pub async fn nudge(&self, session_id: &str, nudge: riot_protocol::Nudge) -> HostResult<bool> {
        self.require_session(session_id).await?;
        // 「并行构建」= 进入多任务模式。内核那边会自己切，宿主这边也要记下，
        // 否则下一轮 TurnConfig 又把 false 传回去。
        if nudge == riot_protocol::Nudge::BuildInParallel {
            self.set_multitask(session_id, true).await?;
        }
        match self
            .kernel_call(RpcRequest::TurnNudge {
                session_id: sid(session_id),
                nudge,
            })
            .await?
        {
            RpcResponse::Nudged { queued } => Ok(queued),
            _ => Err(HostError::Kernel(crate::kernel::KernelError::Rpc(
                riot_protocol::ui_error!("host.kernel.unexpectedReply", method = "turn.nudge"),
            ))),
        }
    }

    /// 探测会话根目录下的常见虚拟环境（`.venv` / `venv`）。
    ///
    /// 存在的意义：系统目录选择框默认**隐藏**点开头的目录，而 venv 最常见
    /// 的名字恰恰是 `.venv` —— 用户在选择框里根本看不到它。探测出来让前端
    /// 一键填入，多数情况下连选择框都不用开。校验标准与 [`Self::set_python_venv`]
    /// 一致（有没有 python 可执行文件）。
    pub async fn detect_venvs(&self, session_id: &str) -> HostResult<Vec<String>> {
        let root = self.session_root(session_id).await?;
        Ok([".venv", "venv"]
            .iter()
            .map(|name| root.join(name))
            .filter(|dir| venv_python(dir).exists())
            .map(|dir| dir.display().to_string())
            .collect())
    }

    /// 设置会话的 Python 虚拟环境。空字符串清除；下一轮生效。
    ///
    /// 在这里验证目录：venv 路径写错的表现是"pip 装到了系统环境里"，
    /// 那种失败要等模型跑完命令才暴露，而且报错完全不指向路径。
    pub async fn set_python_venv(&self, session_id: &str, path: &str) -> HostResult<()> {
        self.require_session(session_id).await?;
        let trimmed = path.trim();
        let value = if trimmed.is_empty() {
            None
        } else {
            let python = venv_python(std::path::Path::new(trimmed));
            // 宿主层验证用户亲手填的路径，直接查真实文件系统。
            if !python.exists() {
                let python = python.display();
                return Err(ui_error!("host.venv.invalid", path = trimmed, python = python).into());
            }
            Some(trimmed.to_owned())
        };
        if let Some(m) = self.0.sessions.lock().await.get_mut(session_id) {
            m.python_venv = value;
        }
        self.persist_index().await;
        Ok(())
    }

    /// 设置会话级追加提示词。空字符串清除；下一轮生效。
    pub async fn set_system_prompt(&self, session_id: &str, prompt: &str) -> HostResult<()> {
        let p = prompt.trim();
        {
            let mut g = self.0.sessions.lock().await;
            g.get_mut(session_id)
                .ok_or(HostError::NoSession)?
                .system_prompt = (!p.is_empty()).then(|| p.to_owned());
        }
        self.persist_index().await;
        Ok(())
    }

    pub async fn respond_permission(
        &self,
        session_id: &str,
        ask_id: &str,
        response: PermissionResponse,
    ) -> HostResult<()> {
        self.require_session(session_id).await?;
        // 这一下可能是停在等用户决定的最后一张卡片：答完内核就续跑，要用
        // 此刻的配置（和发消息同一套装配）。配不出来（缺密钥等）不挡回答，
        // 内核会沿用上一轮的。
        let config = match self.session_endpoint(session_id).await {
            Ok((config, provider, model)) => self
                .build_turn_config(&config, &provider, model, session_id)
                .await
                .inspect_err(|e| tracing::warn!(error = %e, "续跑配置装配失败，沿用上一轮"))
                .ok(),
            Err(e) => {
                tracing::warn!(error = %e, "续跑配置装配失败，沿用上一轮");
                None
            }
        };
        // 内核按 request_id 在各会话的待答表里找。回应一个已经不存在的
        // 请求不是错误 —— 用户在超时之后才点按钮是正常的人类行为。
        let resp = self
            .kernel_call(RpcRequest::PermissionRespond {
                request_id: riot_protocol::id::RequestId::from_raw(ask_id.to_owned()),
                response,
                config: config.map(Box::new),
            })
            .await?;
        if matches!(resp, RpcResponse::PermissionResponded { resumed: true }) {
            self.mark_turn_started(session_id).await;
        }
        Ok(())
    }

    /// 让内核的 MCP 连接对齐当前配置。启动时和每次保存设置后调用。
    ///
    /// 宿主组清单(读设置是宿主的职责),内核只管照单连接 —— MCP 工具是
    /// trait object,必须在内核进程里执行。reconcile 不等握手完成,
    /// 连接进度通过 [`Self::mcp_statuses`] 查询。
    pub async fn reconcile_mcp(&self) {
        let config = self.config().await;
        let user_env = self.user_env_vars().await;
        let lookup = |name: &str| {
            user_env
                .iter()
                .find(|v| v.name == name)
                .map(|v| v.value.as_str())
        };
        let mut servers: Vec<riot_protocol::rpc::McpServerSpec> = Vec::new();
        let mut env_missing: Vec<(String, Vec<String>)> = Vec::new();
        // 空命令 = 刚添加还没填完的中间状态，跳过而不是报错 ——
        // 校验放行它正是为了让"添加"按钮能落地（见 config::validate_mcp）。
        for s in config
            .mcp_servers
            .iter()
            .filter(|s| s.enabled && !s.command.trim().is_empty())
        {
            let mut env = Vec::with_capacity(s.env.len());
            let mut missing: Vec<String> = Vec::new();
            for (k, v) in &s.env {
                match crate::config::expand_env_refs(v, lookup) {
                    Ok(v) => env.push((k.clone(), v)),
                    Err(names) => missing.extend(names),
                }
            }
            // 缺变量的不启动：带着字面量 `${env:…}` 起来，服务器只会报一个
            // 指不到原因的认证失败。
            if !missing.is_empty() {
                missing.sort();
                missing.dedup();
                env_missing.push((s.id.clone(), missing));
                continue;
            }
            servers.push(riot_protocol::rpc::McpServerSpec {
                id: s.id.clone(),
                transport: riot_protocol::rpc::McpTransport::Stdio {
                    command: s.command.clone(),
                    args: s.args.clone(),
                    env,
                    cwd: None,
                },
            });
        }
        *self.0.mcp_env_missing.lock().await = env_missing;
        // 插件带的服务器：按启用中的插件目录现读、派生，不写进配置。
        // 用户自己配的同 id 服务器优先（id 形状是 `<插件>--<名字>`，撞上
        // 只可能是故意的）。正在卸载 / 升级的插件跳过：它的目录马上要被
        // 挪走，进程得先退出。
        let config_path = self.0.config_path.clone();
        let cfg = config.clone();
        let quiesced: Vec<String> = self.0.mcp_quiesced.lock().await.iter().cloned().collect();
        let derived = tokio::task::spawn_blocking(move || {
            crate::plugins::mcp_specs_except(&cfg, &config_path, &quiesced)
        })
        .await
        .unwrap_or_default();
        let env_missing_ids: Vec<String> = self
            .0
            .mcp_env_missing
            .lock()
            .await
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        for spec in derived {
            if !servers.iter().any(|s| s.id == spec.id) && !env_missing_ids.contains(&spec.id) {
                servers.push(spec);
            }
        }
        if let Err(e) = self.kernel_call(RpcRequest::McpReconcile { servers }).await {
            tracing::warn!(error = %e, "MCP 清单没送到内核");
        }
        // 历史会话回忆的开关和 MCP 走同一个节拍：启动时、每次保存设置后。
        // 内核第一次收到"开"会顺带对账一遍摘录文件。
        if let Err(e) = self
            .kernel_call(RpcRequest::DigestConfigure {
                enabled: config.session_recall,
            })
            .await
        {
            tracing::warn!(error = %e, "历史会话回忆开关没送到内核");
        }
        // 环境变量同一个节拍：内核重启后表是空的，等不到下一轮再补。
        self.push_user_env().await;
    }

    /// 终端面板的句柄。Tauri 那边 `manage` 的和会话用的必须是同一份 ——
    /// 各拿各的话，模型起的服务会跑在一个用户永远看不到的面板里。
    pub fn terminals(&self) -> crate::term::Terminals {
        self.0.terminals.clone()
    }

    /// 宿主记的窗口外观（一个词的文件，见 `vibrancy::remember`）。和 config.json
    /// 同目录，从 `config_path` 推导 —— 同一条"测试能指到临时目录"的线，
    /// 别写成真实路径。
    pub fn appearance_path(&self) -> PathBuf {
        self.0.config_path.with_file_name("appearance")
    }

    /// MCP 服务器的连接状态，给设置页看。
    pub async fn mcp_statuses(&self) -> Vec<riot_protocol::rpc::McpServerStatus> {
        let mut out = match self.kernel_call(RpcRequest::McpStatus).await {
            Ok(RpcResponse::McpStatuses { servers }) => servers,
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::debug!(error = %e, "拿不到 MCP 状态(内核未运行?)");
                Vec::new()
            }
        };
        for (id, names) in self.0.mcp_env_missing.lock().await.iter() {
            let names = names
                .iter()
                .map(|n| format!("${n}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(riot_protocol::rpc::McpServerStatus {
                id: id.clone(),
                state: "failed".into(),
                detail: String::new(),
                error: Some(ui_error!(
                    "host.mcp.envMissing",
                    names = &names;
                    format!(
                        "env 引用了没配置的环境变量 {names}。用 RequestEnv 请用户填，\
                         或请用户在设置 → 环境变量里添加，然后再调 ReloadConfig"
                    )
                )),
                tools: Vec::new(),
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// 手动重连一个 MCP 服务器。
    pub async fn mcp_restart(&self, id: &str) -> HostResult<()> {
        self.kernel_call(RpcRequest::McpRestart { id: id.to_owned() })
            .await?;
        Ok(())
    }

    /// 关闭:走内核的四步关闭序列(shutdown RPC → EOF → 等退出 → 杀进程组)。
    /// 会话 flush、MCP 子进程清理都在内核那边做。
    pub async fn shutdown(&self) {
        // 应用的服务端是宿主起的，不在内核的进程组里，得自己停。
        self.0.app_host.stop_all().await;
        self.0.kernel.shutdown().await;
        // 共享浏览器也是宿主起的（不在内核的进程组里），一样得自己停。
        if let Some(hub) = &self.0.browser_hub {
            hub.shutdown().await;
        }
    }

    // ────────────────────────────────────────────────────────
    // 定时任务。调度权威在宿主（riot_protocol::schedule 模块头）。
    // ────────────────────────────────────────────────────────

    /// 订阅全局事件。桌面转 `app.emit`，远程连接转 Event 帧。
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<HostEvent> {
        self.0.events.subscribe()
    }

    /// 创建定时任务。`origin_session` 是发起会话：`in_this_session` 的
    /// 目标就是它，新会话任务从它取项目根。
    ///
    /// 错误是带键的 [`UiError`]：前端查词显示；模型那条路拿它的 `Display`
    /// （键 + 参数，时间给错了会带上当前时刻）。
    pub async fn schedule_create(
        &self,
        origin_session: &str,
        spec: ScheduleSpec,
    ) -> Result<ScheduledTask, UiError> {
        let root = self
            .session_root(origin_session)
            .await
            .map_err(|_| ui_error!("host.schedule.originMissing"))?;
        let session_id = spec.in_this_session.then(|| origin_session.to_owned());
        // 记下发起会话此刻在用的模型：模型说"每天早上给我出一份"时，用户
        // 期待的是"用现在这个模型跑"，不是全局默认。之后在任务详情里能改。
        let model = self.session_model(origin_session).await;
        self.insert_schedule(
            &spec.when,
            NewSchedule {
                name: spec.name,
                prompt: spec.prompt,
                session_id,
                root: root.display().to_string(),
                model,
                by_agent: true,
                skip_windows: spec.skip_windows,
            },
        )
        .await
    }

    /// 会话这一轮会用的服务方 / 模型：会话自己钉的优先，空的回退全局
    /// 默认（和 [`Self::session_endpoint`] 同一条规则）。两样都空返回 None。
    async fn session_model(&self, session_id: &str) -> Option<riot_protocol::ScheduleModel> {
        let (provider, model) = {
            let g = self.0.sessions.lock().await;
            let m = g.get(session_id)?;
            (m.provider.clone(), m.model.clone())
        };
        let config = self.config().await;
        let provider = if provider.is_empty() {
            config.active_provider
        } else {
            provider
        };
        let model = if model.is_empty() {
            config.active_model
        } else {
            model
        };
        (!provider.is_empty() && !model.is_empty())
            .then_some(riot_protocol::ScheduleModel { provider, model })
    }

    /// 前端表单手动创建。目标显式给出（没有发起会话可以借用），校验规则
    /// 和编辑面板的保存一致：会话得存在、项目目录得在盘上。
    pub async fn schedule_create_manual(
        &self,
        draft: ScheduleDraft,
    ) -> Result<ScheduledTask, UiError> {
        let (session_id, root) = match draft.target {
            RunTargetSpec::Session { id } => {
                let root = self
                    .session_root(&id)
                    .await
                    .map_err(|_| ui_error!("host.schedule.sessionMissing"))?;
                (Some(id), root.display().to_string())
            }
            RunTargetSpec::NewSession { root } => {
                if !std::path::Path::new(&root).is_dir() {
                    return Err(ui_error!("host.project.missing", path = root));
                }
                (None, root)
            }
        };
        let name = draft.name.trim().to_owned();
        if name.is_empty() {
            return Err(ui_error!("host.schedule.nameEmpty"));
        }
        let prompt = draft.prompt.trim().to_owned();
        if prompt.is_empty() {
            return Err(ui_error!("host.schedule.promptEmpty"));
        }
        self.insert_schedule(
            &draft.when,
            NewSchedule {
                name,
                prompt,
                session_id,
                root,
                model: draft.model,
                by_agent: false,
                skip_windows: draft.skip_windows,
            },
        )
        .await
    }

    /// 两条创建路径共用的落表：解析时间、编 id、查上限、持久化、广播。
    async fn insert_schedule(
        &self,
        when: &WhenSpec,
        new: NewSchedule,
    ) -> Result<ScheduledTask, UiError> {
        let NewSchedule {
            name,
            prompt,
            session_id,
            root,
            model,
            by_agent,
            skip_windows,
        } = new;
        let now = crate::schedule::now_ms();
        let (repeat, first_run) = crate::schedule::resolve_spec(when, now)?;
        let skip_windows = crate::schedule::normalize_skip_windows(&skip_windows)?;

        let task = crate::schedule::PersistedTask {
            id: NanoIdGenerator.next_id("sch"),
            name,
            prompt,
            repeat,
            session_id,
            root,
            model,
            enabled: true,
            next_run_ms: Some(first_run),
            last_run_ms: None,
            last_session_id: None,
            created_at_ms: now,
            runs: Vec::new(),
            by_agent,
            skip_windows,
        };

        {
            let mut g = self.0.schedules.lock().await;
            if g.tasks.len() >= MAX_SCHEDULES {
                return Err(ui_error!("host.schedule.limitReached", max = MAX_SCHEDULES));
            }
            g.tasks.push(task.clone());
            self.persist_schedules(&g);
        }
        self.emit_schedule_changed();
        Ok(task.to_view())
    }

    /// 全部任务的视图，next_run 近的在前。
    pub async fn schedule_list(&self) -> Vec<ScheduledTask> {
        let g = self.0.schedules.lock().await;
        let mut out: Vec<ScheduledTask> = g.tasks.iter().map(|t| t.to_view()).collect();
        out.sort_by_key(|t| (t.next_run_ms.is_none(), t.next_run_ms, t.created_at_ms));
        out
    }

    /// 暂停 / 恢复。恢复周期任务时重算下次运行 —— 暂停期间的 next_run
    /// 已经是过去时，不重算的话恢复瞬间就触发一次。
    pub async fn schedule_set_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<ScheduledTask, UiError> {
        let view = {
            let mut g = self.0.schedules.lock().await;
            let t = g
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| ui_error!("host.schedule.notFound", id = id))?;
            t.enabled = enabled;
            if enabled {
                let now = crate::schedule::now_ms();
                match &t.repeat {
                    Repeat::Once => {
                        // 一次性任务的时刻还在未来才能恢复；已经过了就没有
                        // "恢复"可言 —— 要么立即补跑要么删掉。
                        if t.next_run_ms.is_none_or(|ts| ts <= now) {
                            t.enabled = false;
                            return Err(ui_error!("host.schedule.oncePast"));
                        }
                    }
                    repeat => t.next_run_ms = crate::schedule::next_run(repeat, now),
                }
            }
            let view = t.to_view();
            self.persist_schedules(&g);
            view
        };
        self.emit_schedule_changed();
        Ok(view)
    }

    /// 编辑任务（详情面板的保存）。补丁里 None 的项不动。
    pub async fn schedule_update(
        &self,
        id: &str,
        patch: SchedulePatch,
    ) -> Result<ScheduledTask, UiError> {
        // 需要 await 的校验先做完，再进锁改表。
        let target = match patch.target {
            Some(RunTargetSpec::Session { id: sid }) => {
                // 续跑不用 root，但让它指向该会话的根，语义保持一致。
                let root = self
                    .session_root(&sid)
                    .await
                    .map_err(|_| ui_error!("host.schedule.sessionMissing"))?;
                Some((Some(sid), root.display().to_string()))
            }
            Some(RunTargetSpec::NewSession { root }) => {
                if !std::path::Path::new(&root).is_dir() {
                    return Err(ui_error!("host.project.missing", path = root));
                }
                Some((None, root))
            }
            None => None,
        };
        let when_resolved = patch
            .when
            .map(|w| crate::schedule::resolve_spec(&w, crate::schedule::now_ms()))
            .transpose()?;
        let skip_windows = patch
            .skip_windows
            .map(|ws| crate::schedule::normalize_skip_windows(&ws))
            .transpose()?;

        let view = {
            let mut g = self.0.schedules.lock().await;
            let t = g
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| ui_error!("host.schedule.notFound", id = id))?;
            if let Some(name) = patch.name {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return Err(ui_error!("host.schedule.nameEmpty"));
                }
                t.name = name;
            }
            if let Some(prompt) = patch.prompt {
                let prompt = prompt.trim().to_owned();
                if prompt.is_empty() {
                    return Err(ui_error!("host.schedule.promptEmpty"));
                }
                t.prompt = prompt;
            }
            if let Some((repeat, first)) = when_resolved {
                t.repeat = repeat;
                t.next_run_ms = Some(first);
                // 改了时间就是想让它跑：暂停/已跑完的一并复活。
                t.enabled = true;
            }
            if let Some((sid, root)) = target {
                t.session_id = sid;
                t.root = root;
            }
            if let Some(model) = patch.model {
                t.model = Some(model);
            }
            // 改跳过时段不重算 next_run：判定在到点那一刻做，下一次到点
            // 自然按新时段判。
            if let Some(ws) = skip_windows {
                t.skip_windows = ws;
            }
            let view = t.to_view();
            self.persist_schedules(&g);
            view
        };
        self.emit_schedule_changed();
        Ok(view)
    }

    /// 删除任务。删不存在的报错 —— 对模型"没有这个 id"比静默成功有用。
    pub async fn schedule_delete(&self, id: &str) -> Result<(), UiError> {
        {
            let mut g = self.0.schedules.lock().await;
            let before = g.tasks.len();
            g.tasks.retain(|t| t.id != id);
            if g.tasks.len() == before {
                return Err(ui_error!("host.schedule.notFound", id = id));
            }
            self.persist_schedules(&g);
        }
        self.emit_schedule_changed();
        Ok(())
    }

    /// 立即跑一次（前端的「立即运行」和错过补跑共用）。
    /// 不动 next_run —— 手动跑一次不该改变周期任务的节奏。
    pub async fn schedule_run_now(&self, id: &str) -> Result<(), UiError> {
        let task = {
            let g = self.0.schedules.lock().await;
            g.tasks
                .iter()
                .find(|t| t.id == id)
                .cloned()
                .ok_or_else(|| ui_error!("host.schedule.notFound", id = id))?
        };
        let state = self.clone();
        crate::ipc::spawn(async move {
            state.run_schedule(task).await;
        });
        Ok(())
    }

    /// 启动时发现的错过清单。
    pub async fn schedule_missed(&self) -> Vec<MissedRun> {
        self.0.schedules.lock().await.missed.clone()
    }

    /// 用户看过错过提示了（补跑或算了都一样）：清掉，别每次都弹。
    pub async fn schedule_ack_missed(&self) {
        self.0.schedules.lock().await.missed.clear();
    }

    /// 一次调度检查：到期的任务推进 next_run 并逐个开跑。
    /// 由宿主的 tick 循环（[`crate::schedule::spawn_ticker`]）周期调用。
    ///
    /// 到期时此刻落在跳过时段里的：不开跑、不补跑，记一条"已跳过"，下一次
    /// 按 [`crate::schedule::next_after_skip`] 算。判的是**此刻**而不是
    /// 到期时刻 —— 电脑睡了一觉、醒来正在午休里，同样不该开对话。
    pub async fn schedule_tick(&self) {
        let now = crate::schedule::now_ms();
        let (due, skipped) = {
            let mut g = self.0.schedules.lock().await;
            let mut due: Vec<crate::schedule::PersistedTask> = Vec::new();
            let mut skipped = false;
            for t in g.tasks.iter_mut() {
                if !t.enabled || t.next_run_ms.is_none_or(|ts| ts > now) {
                    continue;
                }
                if t.skips_at(now) {
                    let next = crate::schedule::next_after_skip(&t.repeat, &t.skip_windows, now);
                    tracing::info!(
                        task = %t.id,
                        name = %t.name,
                        next = ?next.map(crate::schedule::local_text),
                        "scheduled task due inside a skip window; skipped without starting a turn"
                    );
                    t.push_skipped(now);
                    t.next_run_ms = next;
                    if next.is_none() {
                        t.enabled = false;
                    }
                    skipped = true;
                    continue;
                }
                due.push(t.clone());
                // 在**开跑之前**推进 next_run：任务跑几分钟很正常，等它
                // 跑完再推进的话，下一 tick 会拿同一个到期时刻再跑一遍。
                match crate::schedule::next_run(&t.repeat, now) {
                    Some(next) => t.next_run_ms = Some(next),
                    None => {
                        t.next_run_ms = None;
                        t.enabled = false; // 一次性任务：跑这一次就完
                    }
                }
            }
            if !due.is_empty() || skipped {
                self.persist_schedules(&g);
            }
            (due, skipped)
        };
        // 跳过不发 ScheduleRun（前端会拿它发系统通知），只让任务面板刷新。
        if skipped {
            self.emit_schedule_changed();
        }
        for task in due {
            let state = self.clone();
            crate::ipc::spawn(async move {
                state.run_schedule(task).await;
            });
        }
    }

    /// 跑一个定时任务：定会话（新建或续跑）→ 提交轮子 → 广播开跑。
    /// 失败也广播（`ScheduleRun` 带 error）—— 到点没跑成而用户毫不知情，
    /// 任务就白设了；系统通知由前端收到这条事件后发（文案跟界面语言走）。
    async fn run_schedule(&self, task: crate::schedule::PersistedTask) {
        tracing::info!(task = %task.id, name = %task.name, "scheduled task due, starting");
        match self.run_schedule_inner(&task).await {
            Ok(session_id) => {
                self.emit_schedule(ScheduleRun {
                    task_id: task.id,
                    name: task.name,
                    session_id,
                    phase: ScheduleRunPhase::Started,
                    error: None,
                });
            }
            Err(err) => {
                // 失败已经由 run_schedule_inner 记进历史（它知道有没有会话）。
                tracing::warn!(task = %task.id, error = %err, "scheduled task failed to start");
                self.emit_schedule_changed();
                self.emit_schedule(ScheduleRun {
                    task_id: task.id,
                    name: task.name,
                    session_id: String::new(),
                    phase: ScheduleRunPhase::Done,
                    error: Some(err.clone()),
                });
            }
        }
    }

    /// 开跑即失败（还没有会话）：记一条失败历史。用户打开详情要能看到
    /// "昨晚那次为什么没跑"，而不是只有一条系统通知一闪而过。
    async fn record_failed_run(&self, task_id: &str, err: &UiError, pause: bool) {
        let mut g = self.0.schedules.lock().await;
        if let Some(t) = g.tasks.iter_mut().find(|t| t.id == task_id) {
            t.push_run(crate::schedule::now_ms(), None, Some(err.clone()));
            if pause {
                t.enabled = false;
            }
            self.persist_schedules(&g);
        }
    }

    /// 失败一律先记进历史再返回 —— 三条失败路径各自知道有没有会话，
    /// 放在这里记比让调用方猜准确。
    async fn run_schedule_inner(
        &self,
        task: &crate::schedule::PersistedTask,
    ) -> Result<String, UiError> {
        // 定会话。
        let session_id = match &task.session_id {
            Some(sid) => {
                if self.require_session(sid).await.is_err() {
                    // 续跑目标没了：暂停任务等用户处置，而不是每到点都
                    // 失败一次 —— 那会变成一个循环报错的闹钟。
                    let err = ui_error!("host.schedule.run.sessionDeleted");
                    self.record_failed_run(&task.id, &err, true).await;
                    return Err(err);
                }
                sid.clone()
            }
            None => {
                let info = match self.create_session(&task.root).await {
                    Ok(info) => info,
                    Err(e) => {
                        let err = ui_error!("host.schedule.run.createSessionFailed"; e.to_ui());
                        self.record_failed_run(&task.id, &err, false).await;
                        return Err(err);
                    }
                };
                // 标题 = 任务名 + 日期。custom_title 一并挡住了"第一句话
                // 变标题"—— 不然侧栏里全是一模一样的 prompt 开头。
                let date = crate::schedule::local_text(crate::schedule::now_ms());
                let date = date.get(5..10).unwrap_or(&date); // "MM-DD"
                let _ = self
                    .rename_session(&info.id, &format!("{} · {date}", task.name))
                    .await;
                // 换成任务选的模型；没选或已经不在配置里就用模型列表第一个。
                // 不在这儿报错 —— 换不成，会话停在创建时的全局默认上照跑。
                let config = self.config().await;
                if let Some(m) = crate::schedule::pick_model(&config, task.model.as_ref()) {
                    let _ = self.set_session_model(&info.id, m.provider, m.model).await;
                }
                info.id
            }
        };

        // 先认领再提交：Done 事件从提交那一刻起就可能到来。
        {
            let mut g = self.0.schedules.lock().await;
            // 上一次运行还停在等用户决定：这次的消息一发，内核就把那些卡片
            // 按"没回答"收掉（见内核 Session::close_suspension），那次运行
            // 到此为止 —— 不收尾的话它永远挂着"还在跑"。
            if let Some(prev) = g.running.remove(&session_id) {
                let now = crate::schedule::now_ms();
                if let Some(t) = g.tasks.iter_mut().find(|t| t.id == prev) {
                    t.finish_run(&session_id, now);
                }
            }
            g.running.insert(session_id.clone(), task.id.clone());
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == task.id) {
                t.push_run(crate::schedule::now_ms(), Some(session_id.clone()), None);
                self.persist_schedules(&g);
            }
        }
        self.emit_schedule_changed();

        // 带上"是谁叫醒的"：内核据此附一条说明，模型才知道这不是用户手敲
        // 的、自己的任务 id 是什么、目标达成时怎么把自己收掉。
        let input = riot_protocol::TurnInput {
            text: task.prompt.clone(),
            scheduled: Some(riot_protocol::ScheduledWake {
                task_id: task.id.clone(),
                name: task.name.clone(),
                repeat: task.repeat.clone(),
            }),
            ..Default::default()
        };
        if let Err(e) = self.submit_turn(&session_id, input).await {
            let err = ui_error!("host.schedule.run.turnFailed"; e.to_ui());
            // 刚记的那条"在跑"要改成失败，不然它会一直挂着"还在跑"。
            let mut g = self.0.schedules.lock().await;
            g.running.remove(&session_id);
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == task.id)
                && let Some(r) = t.runs.iter_mut().find(|r| {
                    r.finished_at_ms.is_none() && r.session_id.as_deref() == Some(&session_id)
                })
            {
                r.finished_at_ms = Some(crate::schedule::now_ms());
                r.error = Some(err.clone());
                self.persist_schedules(&g);
            }
            return Err(err);
        }
        Ok(session_id)
    }

    /// 定时任务的这次运行停在等用户决定：认领留着（续跑结束的那个 Done 再
    /// 收尾），告诉前端去提醒用户。
    async fn wait_schedule_run(&self, session_id: &str) {
        let claimed = {
            let g = self.0.schedules.lock().await;
            g.running.get(session_id).map(|task_id| {
                let name = g
                    .tasks
                    .iter()
                    .find(|t| &t.id == task_id)
                    .map_or_else(|| task_id.clone(), |t| t.name.clone());
                (task_id.clone(), name)
            })
        };
        let Some((task_id, name)) = claimed else {
            return;
        };
        tracing::info!(task = %task_id, session = %session_id, "scheduled task is waiting for the user");
        self.emit_schedule(ScheduleRun {
            task_id,
            name,
            session_id: session_id.to_owned(),
            phase: ScheduleRunPhase::Waiting,
            error: None,
        });
    }

    /// [`HostNotice::Done`] 的调度侧：这轮结束是不是定时任务跑完了。
    async fn finish_schedule_run(&self, session_id: &str) {
        let claimed = {
            let mut g = self.0.schedules.lock().await;
            let Some(task_id) = g.running.remove(session_id) else {
                return;
            };
            let now = crate::schedule::now_ms();
            let name = g.tasks.iter_mut().find(|t| t.id == task_id).map(|t| {
                t.finish_run(session_id, now);
                t.name.clone()
            });
            // 模型给自己定的一次性闹钟，响过就收掉 —— 不然"已完成"越攒越多，
            // 用户得自己去清。结果在会话里，列表里这条没有别的用处。
            g.tasks.retain(|t| {
                let spent = t.id == task_id && t.spent_agent_once();
                if spent {
                    tracing::info!(task = %t.id, "agent one-time task finished, removing it");
                }
                !spent
            });
            if name.is_some() {
                self.persist_schedules(&g);
            }
            let name = name.unwrap_or_else(|| task_id.clone());
            (task_id, name)
        };
        let (task_id, name) = claimed;
        tracing::info!(task = %task_id, session = %session_id, "scheduled task finished");
        self.emit_schedule_changed();
        self.emit_schedule(ScheduleRun {
            task_id,
            name,
            session_id: session_id.to_owned(),
            phase: ScheduleRunPhase::Done,
            error: None,
        });
    }

    /// 整体重写 schedules.json。调用方必须正拿着 `schedules` 锁 ——
    /// 快照与写盘同一临界区（和 persist_index 的 index_lock 同一条规矩）。
    fn persist_schedules(&self, g: &SchedState) {
        let book = crate::schedule::ScheduleBook {
            tasks: g.tasks.clone(),
        };
        if let Err(e) = crate::schedule::save(&self.0.sessions_dir, &book) {
            tracing::warn!(error = %e, "failed to persist schedules; tasks may revert after restart");
        }
    }

    /// 广播"会话表变了"（创建 / 删除 / 改名 / 标题 / 忙碌）。网页版和桌面
    /// 窗口靠它重拉侧栏 —— 没有这条的话，一端新建的会话另一端永远看不见，
    /// 除非重启。前端自己操作后也会收到一次，多拉一遍列表无害。
    fn emit_sessions_changed(&self) {
        self.emit("sessions_changed", serde_json::Value::Null);
    }

    /// 广播定时任务的运行事件（全局 emit）。低频、无会话归属，不走
    /// 会话的 Channel —— 前端拿它刷新侧栏和任务面板。
    fn emit_schedule(&self, run: ScheduleRun) {
        match serde_json::to_value(&run) {
            Ok(v) => self.emit("schedule_run", v),
            Err(e) => tracing::debug!(error = %e, "schedule_run 事件没发出去"),
        }
    }

    /// 广播"任务表变了"（创建 / 暂停恢复 / 删除）。变更多半来自**模型
    /// 调工具** —— 没有这个事件，侧栏要等到任务首次运行才看得见它。
    /// 前端自己操作后也会收到一次，多拉一遍列表无害。
    fn emit_schedule_changed(&self) {
        self.emit("schedule_changed", serde_json::Value::Null);
    }

    fn emit(&self, name: &'static str, payload: serde_json::Value) {
        // Err = 此刻没有订阅方（单元测试、桌面窗口还没起来），不算失败。
        let _ = self.0.events.send(HostEvent { name, payload });
    }
}

/// 一条全局事件（对应前端的 `listen(name)`）。
#[derive(Debug, Clone)]
pub struct HostEvent {
    pub name: &'static str,
    pub payload: serde_json::Value,
}

impl HostEvent {
    /// 订阅方落后（`RecvError::Lagged`）之后补发的那几条。
    ///
    /// 丢掉的不全是"该重拉列表了"的重复提醒：`schedule_run` 带着运行结果，
    /// 前端靠它刷任务面板。补不回原样的事件，但能让前端把会话表和任务表
    /// 整个重拉一遍，界面至少和宿主对得上。
    pub fn resync() -> [HostEvent; 2] {
        [
            HostEvent {
                name: "sessions_changed",
                payload: serde_json::Value::Null,
            },
            HostEvent {
                name: "schedule_changed",
                payload: serde_json::Value::Null,
            },
        ]
    }
}

/// 全局事件的缓冲。都是低频事件（会话表、定时任务），订阅方落后这么多条
/// 说明它已经卡死了；落后的订阅方收到 `Lagged` 后补一轮
/// [`HostEvent::resync`] 再接着收。
const EVENT_BUS_CAPACITY: usize = 256;

/// 宿主配置的沙箱档位 → 传输档位。
fn sandbox_kind(mode: crate::config::SandboxMode) -> riot_protocol::SandboxKind {
    match mode {
        crate::config::SandboxMode::WorkspaceWrite => riot_protocol::SandboxKind::WorkspaceWrite,
        crate::config::SandboxMode::WorkspaceWriteNoNet => {
            riot_protocol::SandboxKind::WorkspaceWriteNoNet
        }
        crate::config::SandboxMode::Off => riot_protocol::SandboxKind::Off,
    }
}

/// 内核反向请求(终端/浏览器)的宿主处理端。
///
/// 持有 `AppState` 的一份浅拷贝,于是 AppState → KernelClient → HostCalls
/// → AppState 形成一个引用环 —— 无害:三者都是进程级单例,活到进程结束,
/// 没有"该被回收却被环撑着"的对象。
struct HostCalls(AppState);

/// ReloadConfig 的结果说明。读者是模型：失败原因和下一步要说清，
/// 它看不到设置页。
fn describe_reload(changed: bool, servers: &[riot_protocol::rpc::McpServerStatus]) -> String {
    let mut out = String::from(if changed {
        "已重新读入 config.json，设置页已同步。"
    } else {
        "config.json 和当前生效的配置一致，没有需要更新的；失败的 MCP 服务器已重连一次。"
    });
    if servers.is_empty() {
        out.push_str("\n当前没有启用的 MCP 服务器。");
        return out;
    }
    out.push_str("\nMCP 服务器：");
    for s in servers {
        let line = match s.state.as_str() {
            "connected" => format!("{}：已连接，{} 个工具（下一轮起可用）", s.id, s.tools.len()),
            "connecting" => format!(
                "{}：还在连接（npx 第一次下包会慢），过一会儿再调一次 ReloadConfig 看结果",
                s.id
            ),
            _ => match &s.error {
                Some(e) => format!("{}：失败，{e}", s.id),
                None => format!("{}：失败", s.id),
            },
        };
        out.push_str("\n- ");
        out.push_str(&line);
    }
    out
}

fn host_unavailable(message: impl Into<String>) -> riot_protocol::hostcall::HostResponse {
    riot_protocol::hostcall::HostResponse::Error {
        kind: riot_protocol::hostcall::HostCallErrorKind::Unavailable,
        message: message.into(),
    }
}

fn interact_resp(
    e: riot_protocol::browser::InteractError,
) -> riot_protocol::hostcall::HostResponse {
    use riot_protocol::browser::InteractError;
    use riot_protocol::hostcall::{HostCallErrorKind, HostResponse};
    match e {
        InteractError::Unavailable(u) => HostResponse::Error {
            kind: HostCallErrorKind::Unavailable,
            message: u.0,
        },
        InteractError::Target(m) => HostResponse::Error {
            kind: HostCallErrorKind::Target,
            message: m,
        },
    }
}

/// 把一次浏览器调用分发到会话的 [`HostBrowser`](crate::browser::access::HostBrowser)。
async fn browser_call(
    b: Arc<crate::browser::access::HostBrowser>,
    call: riot_protocol::hostcall::BrowserCall,
) -> riot_protocol::hostcall::HostResponse {
    use riot_protocol::browser::{BrowserAccess, InteractError};
    use riot_protocol::hostcall::{BrowserCall as C, HostResponse as R};

    fn text(r: Result<String, InteractError>) -> R {
        match r {
            Ok(text) => R::Text { text },
            Err(e) => interact_resp(e),
        }
    }

    match call {
        C::Navigate { url } => match b.navigate(&url).await {
            Ok(()) => R::Ok,
            Err(e) => host_unavailable(e.0),
        },
        C::Screenshot {
            deterministic,
            full_page,
            png,
        } => match b.screenshot(deterministic, full_page, png).await {
            Ok(text) => R::Text { text },
            Err(e) => host_unavailable(e.0),
        },
        C::Snapshot { page } => match b.snapshot(page).await {
            Ok(text) => R::Text { text },
            Err(e) => host_unavailable(e.0),
        },
        C::SnapshotMarked => match b.snapshot_marked().await {
            Ok(m) => R::Marked {
                listing: m.listing,
                screenshot: m.screenshot,
            },
            Err(e) => host_unavailable(e.0),
        },
        C::Console => match b.console().await {
            Ok(lines) => R::Lines { lines },
            Err(e) => host_unavailable(e.0),
        },
        C::CurrentUrl => R::Text {
            text: b.current_url().await,
        },
        C::Click { target } => text(b.click(target).await),
        C::TypeText {
            target,
            text: t,
            submit,
        } => text(b.type_text(target, t.expose(), submit).await),
        C::PressKey { key } => text(b.press_key(&key).await),
        C::Scroll { delta_y } => text(b.scroll(delta_y).await),
        C::WaitFor { cond, timeout_ms } => text(b.wait_for(cond, timeout_ms).await),
        C::Act { action } => text(b.act(action).await),
        C::Browse { nav } => text(b.browse(nav).await),
        C::Evaluate { expr } => text(b.evaluate(&expr).await),
        C::SourceOf { target } => text(b.source_of(target).await),
        C::SnapshotTab { tab, page } => text(b.snapshot_tab(tab, page).await),
        C::Upload { target, paths } => text(b.upload(target, paths).await),
        C::Cookies { name } => text(b.cookies(name).await),
        C::SetCookie { op } => text(b.set_cookie(op).await),
        C::Network { query } => text(b.network(query).await),
        C::Replay {
            url,
            method,
            headers,
            body,
            full,
        } => text(
            b.replay(
                &url,
                &method,
                headers.into_inner(),
                body.map(riot_protocol::secret::Secret::into_inner),
                full,
            )
            .await,
        ),
        C::Intercept { op } => text(b.intercept(op).await),
        C::FetchSecret { source } => match b.fetch_secret(source).await {
            Ok(secret) => R::Secret { secret },
            Err(e) => interact_resp(e),
        },
        C::TypeGuarded {
            target,
            text: t,
            submit,
            scopes,
        } => text(b.type_guarded(target, t.expose(), submit, scopes).await),
        C::SetCookieGuarded { op, scopes } => text(b.set_cookie_guarded(op, scopes).await),
        C::EvaluateWithSecrets {
            function,
            args,
            scopes,
        } => text(b.evaluate_with_secrets(&function, args, scopes).await),
    }
}

#[async_trait::async_trait]
impl crate::kernel::HostCallHandler for HostCalls {
    async fn handle(
        &self,
        req: riot_protocol::hostcall::HostRequest,
    ) -> riot_protocol::hostcall::HostResponse {
        use riot_protocol::hostcall::{HostRequest as Req, HostResponse as R};
        use riot_protocol::terminal::TerminalAccess;

        // 终端面板是应用级的,但 spawn 的 cwd 是会话的项目根、所有权按会话
        // 判定 —— 每次现建一个轻量的 HostTerminal 包装是安全的:它无状态,
        // 所有权在 Terminals 注册表里(docs/ENV_DESIGN.md §6)。
        let terminal = |root: PathBuf, sid: &riot_protocol::id::SessionId| {
            crate::term_access::HostTerminal::new(
                self.0.0.terminals.clone(),
                root,
                sid.as_str().to_owned(),
            )
        };

        match req {
            Req::TerminalSpawn {
                session_id,
                command,
                title,
            } => {
                let root = match self.0.session_root(session_id.as_str()).await {
                    Ok(r) => r,
                    Err(_) => return host_unavailable("会话不存在,起不了终端"),
                };
                match terminal(root, &session_id).spawn(&command, &title).await {
                    Ok(id) => R::TerminalId { id },
                    Err(e) => host_unavailable(e.0),
                }
            }
            Req::TerminalRead {
                session_id,
                id,
                lines,
            } => {
                let root = match self.0.session_root(session_id.as_str()).await {
                    Ok(r) => r,
                    Err(_) => return host_unavailable("会话不存在"),
                };
                match terminal(root, &session_id).read(id, lines).await {
                    Ok(text) => R::Text { text },
                    Err(e) => host_unavailable(e.0),
                }
            }
            Req::TerminalKill { session_id, id } => {
                let root = match self.0.session_root(session_id.as_str()).await {
                    Ok(r) => r,
                    Err(_) => return host_unavailable("会话不存在"),
                };
                match terminal(root, &session_id).kill(id).await {
                    Ok(()) => R::Ok,
                    Err(e) => host_unavailable(e.0),
                }
            }
            Req::TerminalList { session_id } => {
                let root = match self.0.session_root(session_id.as_str()).await {
                    Ok(r) => r,
                    Err(_) => return host_unavailable("会话不存在"),
                };
                R::Terminals {
                    items: terminal(root, &session_id).list().await,
                }
            }
            Req::EnvSnapshot { session_id } => {
                if self.0.session_root(session_id.as_str()).await.is_err() {
                    return host_unavailable("会话不存在");
                }
                R::Env {
                    snapshot: crate::env_probe::assemble(&self.0, session_id.as_str()).await,
                }
            }
            Req::BrowserCall { session_id, call } => {
                let browser = self
                    .0
                    .0
                    .browsers
                    .lock()
                    .await
                    .get(session_id.as_str())
                    .cloned();
                match browser {
                    Some(b) => browser_call(b, call).await,
                    None => host_unavailable(
                        "这个构建没有内置浏览器。开发时先跑 scripts/build-browser.sh。",
                    ),
                }
            }
            Req::ScheduleCall { session_id, call } => {
                use riot_protocol::hostcall::ScheduleCall as SC;
                match call {
                    // 这条线的读者是模型，它没有词典：拒绝原因要说成句子
                    // （schedule::for_model），只给键名它改不了参数。
                    SC::Create { spec } => {
                        match self.0.schedule_create(session_id.as_str(), spec).await {
                            Ok(task) => R::Schedule {
                                task: Box::new(task),
                            },
                            Err(e) => host_unavailable(crate::schedule::for_model(&e)),
                        }
                    }
                    SC::List => R::Schedules {
                        tasks: self.0.schedule_list().await,
                    },
                    SC::SetEnabled { id, enabled } => {
                        match self.0.schedule_set_enabled(&id, enabled).await {
                            Ok(task) => R::Schedule {
                                task: Box::new(task),
                            },
                            Err(e) => host_unavailable(crate::schedule::for_model(&e)),
                        }
                    }
                    SC::Delete { id } => match self.0.schedule_delete(&id).await {
                        Ok(()) => R::Ok,
                        Err(e) => host_unavailable(crate::schedule::for_model(&e)),
                    },
                }
            }
            Req::ConfigReload => match self.0.reload_config_for_agent().await {
                Ok(text) => R::Text { text },
                Err(e) => host_unavailable(format!(
                    "没有采纳 config.json 的修改，当前生效的还是原来的配置。{e}\n\
                     改好文件再调一次 ReloadConfig。文件留着坏的话，下次启动应用会把它\
                     挪成 config.json.bak、用默认值启动。"
                )),
            },
            Req::EnvDescribeGroup {
                prefix,
                description,
            } => match self
                .0
                .set_user_env_group(prefix.trim(), &description)
                .await
            {
                Ok(()) => R::Ok,
                Err(e) => host_unavailable(e.to_string()),
            },
        }
    }
}

/// venv 根目录里 python 可执行文件的位置。
///
/// 探测和校验共用这一个定义 —— 各写一遍的话，某天有人只改了一边，
/// 表现是"探测说有，填进去却报不像虚拟环境"。
fn venv_python(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(if cfg!(windows) { "Scripts" } else { "bin" })
        .join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        })
}

/// 项目列表的路径归一化 + 去重（保序，先出现的赢）。
///
/// 专治一类历史脏数据:Windows 上 `Fence::new` 曾把 canonicalize 的
/// verbatim 结果（`\\?\D:\x`）原样写进项目列表，和用户手选的 `D:\x`
/// 变成两个项目。归一化后两串相同，去重收敛成一个。
fn normalize_projects(projects: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let normalized: Vec<String> = projects
        .drain(..)
        .map(|p| {
            crate::fence::strip_verbatim(PathBuf::from(&p))
                .display()
                .to_string()
        })
        .filter(|p| seen.insert(p.clone()))
        .collect();
    *projects = normalized;
}

/// 建那一个共享的浏览器进程管理器。没打包浏览器时返回 None(会话装
/// NoBrowser、面板报不可用)。
///
/// 只建句柄,不起进程 —— 启动是惰性的,见 `browser::access` 的模块注释。
fn make_browser_hub(config_path: &std::path::Path) -> Option<Arc<crate::browser::hub::BrowserHub>> {
    let app = crate::browser::access::locate_app()?;
    let profile = crate::config::browser_profile_dir(config_path);
    Some(crate::browser::hub::BrowserHub::new(app, profile))
}

/// 给一个会话装配面板浏览器。没打包浏览器时返回 None。
///
/// 每个会话一个 `HostBrowser`(自己的标签页、活动页、快照编号),但它们都
/// 挂在同一个进程上 —— profile 只有一份,登录态因此跨会话共享。为什么进程
/// 必须共用见 `browser::hub` 的模块注释。
///
/// 从 Session 移到宿主(阶段 B):浏览器进程和面板都是宿主能力,内核只经
/// `dyn BrowserAccess` 用同一个实例。
fn make_browser(
    hub: Option<&Arc<crate::browser::hub::BrowserHub>>,
) -> Option<Arc<crate::browser::access::HostBrowser>> {
    Some(crate::browser::access::HostBrowser::new(Arc::clone(hub?)))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn temp_ws(tag: &str) -> String {
        let p = std::env::temp_dir().join(format!("riot-ws-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&p).expect("建临时工作区");
        p.to_str().expect("utf8").to_owned()
    }

    /// 配置指向临时目录、并预置一份干净配置的 `AppState`。
    ///
    /// `[约束]` 测试里**永远不要**用裸的 `AppState::default()`。它的配置
    /// 路径是开发机上真实的 `config.json`，而 `AppState` 有会**写盘**的
    /// 方法（`remove_project`）。用默认路径的话，跑一次 `cargo test` 就把
    /// 用户配置覆盖成测试里这份空配置 —— 真发生过，而且排查时完全想不到
    /// 是测试干的：现象是"应用一重启我配的东西就没了"。
    ///
    /// 读同理：不指路径的话，测试结果取决于你自己在界面里点过什么。
    async fn state() -> AppState {
        let dir = std::env::temp_dir().join(format!(
            "riot-state-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("建临时配置目录");
        let s = AppState::with_config_path(dir.join("config.json"));
        s.set_config(AppConfig::default()).await;
        s
    }

    /// 给临时目录编号，避免并行用例互相踩。
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    /// 造一个能认出自己收没收到事件的 channel。
    fn probe() -> (Channel<AgentEvent>, Arc<AtomicU64>) {
        let hits = Arc::new(AtomicU64::new(0));
        let h = Arc::clone(&hits);
        let ch = Channel::new(move |_| {
            h.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        (ch, hits)
    }

    #[tokio::test]
    async fn 迟到的旧订阅不能顶掉新订阅() {
        // 这是"发完消息永远转圈"的根因。前端一次挂载会连发两次订阅
        // （StrictMode 把 effect 跑两遍），两个命令在宿主侧是并发任务，
        // 落地顺序没有保证。旧的那次要是后落地，事件就全发给一个前端
        // 已经不听的 channel 了 —— 而且**全程没有任何报错**。
        //
        // 拆进程后分发点在 KernelClient 的 sinks 表(attach 即换表,跑着
        // 的轮子自动跟过来);这里验证宿主侧的 epoch 语义,"事件真的进
        // 最新 channel"由内核 stdio smoke + 分发循环覆盖。
        let state = state().await;
        let id = state
            .create_session(&temp_ws("epoch"))
            .await
            .expect("会话")
            .id;

        let (new_ch, _) = probe();
        let (old_ch, _) = probe();

        // 新的先落地，旧的后落地 —— 正是会出问题的那个顺序
        assert!(
            state
                .attach_sink("webview:main", id.clone(), 2, new_ch)
                .await
        );
        assert!(
            !state
                .attach_sink("webview:main", id.clone(), 1, old_ch)
                .await,
            "epoch 更小的订阅必须被拒绝"
        );

        // 反方向也要成立，否则切走再切回来就再也收不到事件了。
        let (newer, _) = probe();
        assert!(
            state
                .attach_sink("webview:main", id.clone(), 3, newer)
                .await,
            "更新的订阅要能顶掉旧的"
        );
    }

    #[tokio::test]
    async fn 不同观看者的订阅序号互不干扰() {
        // 桌面窗口和手机网页各自从 1 开始计 epoch。要是跨观看者比较，
        // 桌面已经订到 epoch 40 的会话，手机第一次订阅（epoch 1）就会被
        // 当成"迟到的旧订阅"丢掉 —— 手机上永远收不到事件。
        let state = state().await;
        let id = state
            .create_session(&temp_ws("viewers"))
            .await
            .expect("会话")
            .id;

        let (desk, _) = probe();
        let (phone, _) = probe();
        assert!(
            state
                .attach_sink("webview:main", id.clone(), 40, desk)
                .await
        );
        assert!(
            state.attach_sink("remote:1", id.clone(), 1, phone).await,
            "另一个观看者的首次订阅不能被桌面的序号压住"
        );

        // 观看者走了只摘它自己的出口，会话对桌面仍然"有人在听"。
        state.detach_viewer("remote:1").await;
        assert!(state.require_sink(&id).await.is_ok());
        state.detach_viewer("webview:main").await;
        assert!(
            state.require_sink(&id).await.is_err(),
            "最后一个观看者走了，会话就没有出口了"
        );
    }

    /// 造一个能认出自己收没收到帧的帧出口。
    fn frame_probe() -> (Channel<InvokeResponseBody>, Arc<AtomicU64>) {
        let hits = Arc::new(AtomicU64::new(0));
        let h = Arc::clone(&hits);
        let ch = Channel::new(move |_| {
            h.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        (ch, hits)
    }

    /// 面板画面的观看者登记：同一观看者的 open(1) → close(1) → open(2)
    /// 三条不管以什么顺序落地，终态都得是"表里只有第 2 次订阅的通道，
    /// 而且没有任何一步判定要停流"。
    ///
    /// 这三条是 dev 下 StrictMode 每次挂载面板都会连发的。它们在宿主侧是
    /// 三个并发任务，落地顺序没有保证；不带序号时六种顺序里有四种是坏的 ——
    /// 晚到的 close(1) 把 open(2) 刚装上的通道摘掉、把流停了，或者晚到的
    /// open(1) 用一条前端已经弃用的通道盖掉新的。两种终态帧都到不了前端，
    /// 面板永远停在「浏览器启动中…」，关掉标签再开才好。
    #[test]
    fn 面板观看者登记不受_open_close_落地顺序影响() {
        const V: &str = "webview:main";
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Open(u64),
            Close(u64),
        }
        use Op::*;
        let orders = [
            [Open(1), Close(1), Open(2)],
            [Open(1), Open(2), Close(1)],
            [Close(1), Open(1), Open(2)],
            [Close(1), Open(2), Open(1)],
            [Open(2), Open(1), Close(1)],
            [Open(2), Close(1), Open(1)],
        ];
        for order in orders {
            let mut hub = PanelHub::default();
            let (ch1, hits1) = frame_probe();
            let (ch2, hits2) = frame_probe();
            let mut chans = [Some(ch1), Some(ch2)];
            for op in order {
                match op {
                    Open(e) => {
                        let ch = chans[(e - 1) as usize].take().expect("每个序号只开一次");
                        // 装上了就走 start_stream：没在推才起（在推的只补一帧）。
                        // 迟到的旧 open 装不上，也不碰推流。
                        if hub.attach(V, e, ch) && !hub.streaming {
                            hub.streaming = true;
                        }
                    }
                    Close(e) => {
                        // 判"该停"就是 stop_stream_if_idle 真的把流停掉。
                        if hub.detach(V, e) {
                            assert!(hub.frames.is_empty(), "{order:?}：还有人在看就不能判定停流");
                            hub.streaming = false;
                        }
                    }
                }
            }
            assert!(
                hub.streaming,
                "{order:?}：终态必须在推 —— 第 2 次订阅正看着"
            );
            let sink = hub
                .frames
                .get(V)
                .unwrap_or_else(|| panic!("{order:?}：表里该留着一条"));
            assert_eq!(sink.epoch, 2, "{order:?}：留下的必须是第 2 次订阅");
            sink.channel
                .send(InvokeResponseBody::Raw(vec![]))
                .expect("发一帧");
            assert_eq!(
                hits1.load(Ordering::SeqCst),
                0,
                "{order:?}：帧不能进已弃用的旧通道"
            );
            assert_eq!(
                hits2.load(Ordering::SeqCst),
                1,
                "{order:?}：帧要进正在看的新通道"
            );
        }
    }

    /// 序号对得上的 close 照常摘掉出口；最后一个走了才报"该停流"。
    #[test]
    fn 面板最后一个观看者走了才停流() {
        let mut hub = PanelHub {
            streaming: true,
            ..PanelHub::default()
        };
        hub.attach("webview:main", 1, frame_probe().0);
        hub.attach("remote:1", 1, frame_probe().0);

        assert!(!hub.detach("remote:1", 1), "桌面还在看，不能停");
        assert!(
            !hub.detach("webview:main", 7),
            "序号对不上的 close 什么都不动"
        );
        assert!(hub.frames.contains_key("webview:main"));
        assert!(hub.detach("webview:main", 1), "最后一个走了才停");
        assert!(hub.frames.is_empty());

        // 流本来就没在推，空场也不用"停"。
        let mut idle = PanelHub::default();
        idle.attach("webview:main", 1, frame_probe().0);
        assert!(!idle.detach("webview:main", 1));
    }

    #[tokio::test]
    async fn 会话各自绑定自己的项目根() {
        // 多项目并行是这套结构存在的理由：A 项目的会话写 A，B 项目的
        // 会话写 B，谁也别碰谁。上一版的全局工作区在换目录时把这搞混过。
        let state = state().await;
        let a = state.create_session(&temp_ws("a")).await.expect("会话 a");
        let b = state.create_session(&temp_ws("b")).await.expect("会话 b");

        assert_ne!(a.id, b.id);
        assert_ne!(a.root, b.root);

        let roots: HashMap<String, String> = state
            .list_sessions()
            .await
            .into_iter()
            .map(|i| (i.id, i.root))
            .collect();
        assert_eq!(roots[&a.id], a.root);
        assert_eq!(roots[&b.id], b.root);
    }

    #[tokio::test]
    async fn 列表按创建顺序返回() {
        let state = state().await;
        let ws = temp_ws("seq");
        let first = state.create_session(&ws).await.expect("1");
        let second = state.create_session(&ws).await.expect("2");

        let ids: Vec<_> = state
            .list_sessions()
            .await
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![first.id, second.id]);
    }

    #[tokio::test]
    async fn 会话信息里带着宿主的真实权限模式() {
        // 前端拿这个字段决定 composer 上显示哪一档。少了它，前端只能拿
        // 全局默认值顶替 —— 用户选了「全部放行」，界面却写着「每次询问」，
        // 而放行是真的在放行。显示得比实际更严是最坏的一种错。
        let state = state().await;
        let ws = temp_ws("mode");
        let s = state.create_session(&ws).await.expect("建会话");
        assert_eq!(s.mode, crate::config::default_permission_mode());

        state
            .set_mode(&s.id, PermissionMode::Unattended)
            .await
            .expect("切模式");

        let listed = state.list_sessions().await;
        let it = listed.iter().find(|i| i.id == s.id).expect("在列表里");
        assert_eq!(it.mode, PermissionMode::Unattended, "列表必须报告宿主的真实模式");
    }

    /// 权限档和规划是两个维度：各有各的命令，谁也不动谁，重启后都还在。
    ///
    /// 早先规划挤在权限档里，进规划就把「全部放行」覆盖成了"规划"；用户进规划
    /// 前用的哪一档只有界面记着，宿主和内核都不知道。
    #[tokio::test]
    async fn 权限档和规划各管各的_重启后都在() {
        let cfg = temp_cfg("planning");
        let ws = temp_ws("planning");
        let id = {
            let state = AppState::restore_at(cfg.clone());
            let s = state.create_session(&ws).await.expect("建会话");
            assert!(!s.planning, "新会话不在规划里");
            state
                .set_mode(&s.id, PermissionMode::BypassPermissions)
                .await
                .expect("换档");
            state.set_planning(&s.id, true).await.expect("进规划");
            let of = |l: Vec<SessionInfo>| l.into_iter().find(|i| i.id == s.id).expect("在列表里");
            let it = of(state.list_sessions().await);
            assert_eq!((it.mode, it.planning), (PermissionMode::BypassPermissions, true), "进规划不动权限档");
            // 规划中换权限档：不把人从规划里踢出去。
            state
                .set_mode(&s.id, PermissionMode::Unattended)
                .await
                .expect("规划中换档");
            let it = of(state.list_sessions().await);
            assert_eq!((it.mode, it.planning), (PermissionMode::Unattended, true));
            // 旧写法：把 `Plan` 当权限档传进来 = 进规划，权限档不动。
            state.set_planning(&s.id, false).await.expect("出规划");
            state.set_mode(&s.id, PermissionMode::Plan).await.expect("旧写法");
            let it = of(state.list_sessions().await);
            assert_eq!((it.mode, it.planning), (PermissionMode::Unattended, true));
            s.id
        };
        let state = AppState::restore_at(cfg);
        let it = state
            .list_sessions()
            .await
            .into_iter()
            .find(|i| i.id == id)
            .expect("重启后还在");
        assert_eq!((it.mode, it.planning), (PermissionMode::Unattended, true));
    }

    /// 旧索引里"规划"写在权限档的位置上：恢复时拆成"在规划 + 最严的档"。
    #[tokio::test]
    async fn 旧索引里的规划模式恢复时拆开() {
        let cfg = temp_cfg("legacy-plan");
        let sessions_dir = cfg.parent().expect("有父目录").join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("建目录");
        let ws = temp_ws("legacy-plan-ws");
        let index = serde_json::json!({
            "sessions": [
                { "id": "old", "root": ws, "seq": 0, "createdAtMs": 1, "mode": "plan" },
                { "id": "by", "root": ws, "seq": 1, "createdAtMs": 2, "mode": "bypassPermissions" },
                // 收成三档之前的两档：已经没有了，读进来归到「自动」。认不出的话
                // 整份索引解析失败 —— 会话列表就空了。
                { "id": "judge", "root": ws, "seq": 2, "createdAtMs": 3, "mode": "auto" },
                { "id": "edits", "root": ws, "seq": 3, "createdAtMs": 4, "mode": "acceptEdits" },
                { "id": "full", "root": ws, "seq": 4, "createdAtMs": 5, "mode": "unattended" }
            ]
        });
        std::fs::write(sessions_dir.join("index.json"), index.to_string()).expect("写索引");
        let state = AppState::restore_at(cfg);
        let listed = state.list_sessions().await;
        let of = |id: &str| listed.iter().find(|i| i.id == id).expect("在列表里");
        assert_eq!(listed.len(), 5, "一条都不能丢");
        assert_eq!((of("old").mode, of("old").planning), (PermissionMode::Default, true));
        assert_eq!((of("by").mode, of("by").planning), (PermissionMode::BypassPermissions, false));
        assert_eq!(of("judge").mode, PermissionMode::BypassPermissions, "自动判危 → 自动");
        assert_eq!(of("edits").mode, PermissionMode::BypassPermissions, "编辑放行 → 自动");
        assert_eq!(of("full").mode, PermissionMode::Unattended, "什么都不问的那一档原样");
    }

    /// 模型起的名字只在标题**还是当初那个首句截断**时换上。
    ///
    /// 起名要一两秒，这期间用户可能手动改了名、可能把那句话撤回了、可能撤回
    /// 之后又发了另一句。哪一种都不该被一个晚到的名字盖掉。
    #[tokio::test]
    async fn 模型起的名字只换掉当初那个首句截断() {
        let cfg = temp_cfg("title-adopt");
        let ws = temp_ws("title-adopt-ws");
        let excerpt = "把当前demo改成正式应用，去掉后台那个nodejs，然后你帮我设计一下页面";
        let id = {
            let state = AppState::restore_at(cfg.clone());
            let s = state.create_session(&ws).await.expect("建会话");
            let id = s.id.clone();
            let title = || async {
                let l = state.list_sessions().await;
                l.iter().find(|i| i.id == id).expect("在列表里").title.clone()
            };
            let set_auto = |t: Option<&str>| {
                let t = t.map(str::to_owned);
                let state = state.clone();
                let id = id.clone();
                async move {
                    state.0.sessions.lock().await.get_mut(&id).expect("会话").auto_title = t;
                }
            };
            let adopt = |from: &'static str, to: &'static str| {
                let state = state.clone();
                let id = id.clone();
                async move { state.adopt_suggested_title(&id, from, to.to_owned()).await }
            };

            // 还没说过话：没有首句截断可换。
            assert!(!adopt(excerpt, "看盘程序改造").await);
            assert_eq!(title().await, None);

            // 那句话被撤回之后又发了另一句：标题是新那句的截断，晚到的名字
            // 说的是旧那句，不用。
            set_auto(Some("另一句话的开头")).await;
            assert!(!adopt(excerpt, "看盘程序改造").await);
            assert_eq!(title().await.as_deref(), Some("另一句话的开头"));

            // 用户这期间手动改了名：不动。清掉手动名，回退到的还是首句截断。
            set_auto(Some(excerpt)).await;
            state.rename_session(&id, "我起的名字").await.expect("改名");
            assert!(!adopt(excerpt, "看盘程序改造").await);
            assert_eq!(title().await.as_deref(), Some("我起的名字"));
            state.rename_session(&id, "").await.expect("清掉手动名");
            assert_eq!(title().await.as_deref(), Some(excerpt));

            // 模型原样把首句还回来了：没什么可换的，不为它重写索引、刷侧栏。
            assert!(!adopt(excerpt, excerpt).await);

            // 正常情况：标题还是当初那个首句截断，换上。
            assert!(adopt(excerpt, "看盘程序改造").await);
            assert_eq!(title().await.as_deref(), Some("看盘程序改造"));
            // 同一个请求的结果再到一次（或者另一个晚到的）：标题已经不是
            // 首句截断了，不再动。
            assert!(!adopt(excerpt, "又一个名字").await);
            assert_eq!(title().await.as_deref(), Some("看盘程序改造"));

            // 不认识的会话：没有就是没有。
            assert!(!state.adopt_suggested_title("ses_nope", excerpt, "x".into()).await);
            id
        };
        // 重启之后还在：换上去的时候就落了索引。
        let state = AppState::restore_at(cfg);
        let listed = state.list_sessions().await;
        let it = listed.iter().find(|i| i.id == id).expect("重启后还在");
        assert_eq!(it.title.as_deref(), Some("看盘程序改造"));
    }

    /// 两个会话同时在跑，先结束的那个不能把对方正在改的应用记到自己头上。
    ///
    /// 真出过：一个定时任务的会话结束时，旁边另一个会话正在重写应用（四千行
    /// 改动）。应用"这一轮改过没有"是按文件修改时刻认的，于是这一版被记成了
    /// 定时任务改的 —— 版本页上写着定时任务的提示词，定时任务的对话里多出
    /// 一条应用更新条，真正干活的那个会话里反而没有。
    #[tokio::test]
    async fn 应用的版本记在真正改它的会话头上() {
        let state = AppState::restore_at(temp_cfg("app-owner"));
        let ws = temp_ws("app-owner-ws");
        let root = state.apps_dir();
        std::fs::create_dir_all(&root).expect("建应用根");
        let app = crate::apps::create(&root, "看盘", "", "v1", vec![], "new").expect("建");
        let other = crate::apps::create(&root, "记账", "", "v1", vec![], "new").expect("建");
        let rebuild = state.create_session(&ws).await.expect("建会话").id;
        let task = state.create_session(&ws).await.expect("建会话").id;
        let start = |id: &str| {
            let (state, id) = (state.clone(), id.to_owned());
            async move {
                state.0.turn_starts.lock().await.insert(id, 0);
            }
        };
        let write = |id: &str, dir: &str| {
            let (state, id) = (state.clone(), id.to_owned());
            let input = serde_json::json!({ "path": format!("{dir}/index.html"), "content": "x" });
            async move { state.note_tool_call(&id, "Write".to_owned(), input).await }
        };
        // 这个会话的轮次结束：算出让给别人的，再把自己从"在跑"里摘掉（和通知
        // 循环里的顺序一样）。
        let finish = |id: &str| {
            let (state, id) = (state.clone(), id.to_owned());
            async move {
                let skip = state.apps_left_to_others(&id).await;
                state.0.turn_starts.lock().await.remove(&id);
                skip
            }
        };

        // 两个会话都在跑；重写的那个改了「看盘」，定时任务什么应用都没碰。
        start(&rebuild).await;
        start(&task).await;
        write(&rebuild, &app.dir).await;
        // 定时任务先结束：「看盘」让给正在改它的会话。
        assert_eq!(finish(&task).await, HashSet::from([app.id.clone()]));
        // 重写的会话结束：没有要让的，这一版算它的。
        assert!(finish(&rebuild).await.is_empty());

        // 两边都在改同一个应用：各存各的，谁也不让。
        start(&rebuild).await;
        start(&task).await;
        write(&rebuild, &app.dir).await;
        write(&task, &app.dir).await;
        assert!(finish(&task).await.is_empty());
        assert!(finish(&rebuild).await.is_empty());

        // 只读的调用不算"在改"：对方只是看了一眼，不用让。
        start(&rebuild).await;
        start(&task).await;
        let read = serde_json::json!({ "path": format!("{}/index.html", app.dir) });
        state.note_tool_call(&rebuild, "Read".to_owned(), read).await;
        assert!(finish(&task).await.is_empty());
        assert!(finish(&rebuild).await.is_empty());

        // 记录是按轮次的：上一轮改过「看盘」，这一轮没碰，就不再替它占着。
        start(&rebuild).await;
        start(&task).await;
        write(&rebuild, &other.dir).await;
        assert_eq!(finish(&task).await, HashSet::from([other.id.clone()]), "只让这一轮在改的那个");
        assert!(finish(&rebuild).await.is_empty());

        // 对方已经不在跑了（轮次结束在先）：没有人可让。
        start(&task).await;
        assert!(finish(&task).await.is_empty());
    }

    /// 应用包里的文件、后台服务转发回来的响应，内容都是应用定的，而它们和
    /// 沙箱页同一个 origin（网页版上就是 Riot 界面的 origin）。响应头里得带着
    /// `sandbox`：单独打开（`riot.openLink` 开成顶层页面）时也落到不透明
    /// origin，读不到界面的 `localStorage`；iframe 自己跳过去时也还受应用那条
    /// CSP 管着，不能绕开联网权限。
    #[tokio::test]
    async fn 应用的文件和转发的响应带着沙箱_csp() {
        use crate::widget_frame::{FrameRequest, respond};
        let state = AppState::restore_at(temp_cfg("app-csp"));
        let root = state.apps_dir();
        std::fs::create_dir_all(&root).expect("建应用根");
        let app = crate::apps::create(&root, "x", "", "<p/>", vec![], "new").expect("建");
        std::fs::write(std::path::Path::new(&app.dir).join("x.html"), "<script>1</script>").expect("写");
        let token = state.app_host().token(&app.id).expect("令牌");
        let get = |tail: &str| {
            let (state, path) = (state.clone(), format!("/app/{}/{token}/{tail}", app.id));
            async move {
                respond(
                    &state,
                    FrameRequest {
                        path,
                        query: None,
                        origin: "https://riot.example".into(),
                        method: "GET".into(),
                        headers: Vec::new(),
                        body: Vec::new(),
                    },
                )
                .await
            }
        };
        let csp_of = |res: &crate::widget_frame::FrameResponse| -> Vec<String> {
            res.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("content-security-policy"))
                .map(|(_, v)| v.clone())
                .collect()
        };

        // 包里的 HTML。
        let file = get("x.html").await;
        assert_eq!(file.status, 200);
        let csp = csp_of(&file);
        assert_eq!(csp.len(), 1, "{csp:?}");
        assert!(csp[0].contains("sandbox allow-scripts"), "{}", csp[0]);
        assert!(!csp[0].contains("allow-same-origin"), "{}", csp[0]);
        assert!(csp[0].contains("connect-src 'self' https://riot.example;"), "联网仍然只到自己的 origin：{}", csp[0]);

        // 转给后台服务的（这里没在跑，宿主自己答的 503 也一样带）。
        let proxied = get("_server/page").await;
        let csp = csp_of(&proxied);
        assert_eq!(csp.len(), 1, "{csp:?}");
        assert!(csp[0].contains("sandbox allow-scripts"), "{}", csp[0]);

        // 令牌不对的照旧什么都不给。
        let wrong = respond(
            &state,
            FrameRequest {
                path: format!("/app/{}/nope/x.html", app.id),
                query: None,
                origin: "https://riot.example".into(),
                method: "GET".into(),
                headers: Vec::new(),
                body: Vec::new(),
            },
        )
        .await;
        assert_eq!(wrong.status, 404);
    }

    /// 后台子 agent 在派它的那一轮结束之后才干活。它改的应用要算在这个会话
    /// 头上：唤醒轮的时间窗从上一轮结束算起，别的会话先结束时要让。
    ///
    /// 早先只认"一轮开始到结束"：后台任务的改动落在两轮之间，唤醒轮开始时
    /// 它们已经写完了 —— 不存版本、在跑的后台服务不重启；这期间别的会话结束，
    /// 还会把这些改动存成自己的一版。
    #[tokio::test]
    async fn 后台任务在轮次之外改的应用算在它的会话头上() {
        let state = AppState::restore_at(temp_cfg("app-bg"));
        let ws = temp_ws("app-bg-ws");
        let root = state.apps_dir();
        std::fs::create_dir_all(&root).expect("建应用根");
        let app = crate::apps::create(&root, "看盘", "", "v1", vec![], "new").expect("建");
        let builder = state.create_session(&ws).await.expect("建会话").id;
        let other = state.create_session(&ws).await.expect("建会话").id;
        let task_input = serde_json::json!({ "prompt": format!("重写 {}/index.html", app.dir) });

        // 这一轮派了一个后台子 agent 去改「看盘」，然后结束。
        state.open_turn_window(&builder).await;
        state.note_tool_call(&builder, "Task".to_owned(), task_input.clone()).await;
        assert_eq!(state.track_background_task(&builder, "agt_1".into(), true).await, None);
        let (_, not_mine) = state.close_turn_window(&builder).await.expect("这一轮有时间窗");
        assert!(not_mine.is_empty());
        let ended = state.0.bg_windows.lock().await.get(&builder).map(|w| w.since_ms).expect("记下了轮次之外的窗");

        // 子 agent 还在干活时别的会话结束：「看盘」让给它。
        state.open_turn_window(&other).await;
        let (_, skip) = state.close_turn_window(&other).await.expect("时间窗");
        assert_eq!(skip, HashSet::from([app.id.clone()]), "后台任务正在改的应用不算到别的会话头上");

        // 同一个任务的动静接着来，不重复记账。
        assert_eq!(state.track_background_task(&builder, "agt_1".into(), true).await, None);

        // 子 agent 完成，随即唤起新的一轮：时间窗从上一轮结束算起，盖住它干活的那段。
        state.open_turn_window(&builder).await;
        assert_eq!(state.track_background_task(&builder, "agt_1".into(), false).await, None, "有轮次在跑，留给它结束时存");
        let (since, not_mine) = state.close_turn_window(&builder).await.expect("时间窗");
        assert_eq!(since, ended, "唤醒轮的时间窗从上一轮结束算起");
        assert!(not_mine.is_empty());
        assert!(state.0.bg_windows.lock().await.is_empty(), "后台任务都结束了，不再占着");
        assert!(state.0.bg_tasks.lock().await.is_empty());

        // 没有唤起新一轮的情况（用户刚按过停止）：最后一个任务结束时当场存。
        state.open_turn_window(&builder).await;
        state.note_tool_call(&builder, "Task".to_owned(), task_input).await;
        state.track_background_task(&builder, "agt_2".into(), true).await;
        state.track_background_task(&builder, "agt_3".into(), true).await;
        state.close_turn_window(&builder).await.expect("时间窗");
        let ended = state.0.bg_windows.lock().await.get(&builder).map(|w| w.since_ms).expect("窗");
        assert_eq!(state.track_background_task(&builder, "agt_2".into(), false).await, None, "还有一个在跑");
        assert_eq!(
            state.track_background_task(&builder, "agt_3".into(), false).await,
            Some((ended, HashSet::new())),
            "全都结束了、没有轮次在跑：现在存"
        );
        // 结束之后收场的那几行动静不再触发。
        assert_eq!(state.track_background_task(&builder, "agt_3".into(), false).await, None);

        // 普通的一轮（没有后台任务）照旧：时间窗从这一轮开始算。
        let before = crate::schedule::now_ms();
        state.open_turn_window(&builder).await;
        let (since, _) = state.close_turn_window(&builder).await.expect("时间窗");
        assert!(since >= before);
        assert!(state.0.bg_windows.lock().await.is_empty());
    }

    /// 给应用的版本起名的编排：新的先起、这一轮的整句话只给这一轮的版本、
    /// 起不出来的不反复问、模型用不了就收手。问模型那一步换成假的。
    #[tokio::test]
    async fn 应用版本起名的编排() {
        use std::sync::Mutex as StdMutex;
        let state = AppState::restore_at(temp_cfg("ver-names"));
        let root = state.apps_dir();
        std::fs::create_dir_all(&root).expect("建应用根");
        let a = crate::apps::create(&root, "看盘", "", "v1", vec![], "new").expect("建");
        let src = std::path::Path::new(&a.dir).join("index.html");
        // 三版改动，旧的在前：没写说明的、会话 a 的一轮、会话 b 点「构建」的一轮。
        std::fs::write(&src, "v2").expect("改");
        assert!(crate::apps::snapshot(&root, &a.id).expect("存"));
        std::fs::write(&src, "v3").expect("改");
        crate::apps::snapshot_touched(&root, 0, "ses_a", Some("加上均线"));
        std::fs::write(&src, "v4").expect("改");
        crate::apps::snapshot_touched(&root, 0, "ses_b", Some("开始构建计划"));
        let name_of = |content: &'static str| {
            let (root, id) = (root.clone(), a.id.clone());
            move || {
                let all = crate::apps::versions(&root, &id).expect("列");
                all.into_iter()
                    .find(|v| {
                        crate::apps::version_changes(&root, &id, &v.id)
                            .ok()
                            .flatten()
                            .is_some_and(|c| c.contains(&format!("+{content}")))
                    })
                    .and_then(|v| v.name)
            }
        };

        // 假模型：记下每次问的 (参考的那句话, 改动)；改到 v3 的那一版起不出来。
        type Asked = Vec<(Option<String>, String)>;
        let asked: Arc<StdMutex<Asked>> = Arc::default();
        let ask = {
            let asked = Arc::clone(&asked);
            move |said: Option<String>, changes: String| {
                let asked = Arc::clone(&asked);
                async move {
                    let n = {
                        let mut g = asked.lock().expect("锁");
                        g.push((said, changes.clone()));
                        g.len()
                    };
                    (!changes.contains("+v3")).then(|| format!("名字{n}"))
                }
            }
        };
        let said_of = |i: usize| asked.lock().expect("锁")[i].0.clone();

        // 一轮结束（会话 b）：只起刚存的那一版，参考的是这一轮的整句话。
        let full = "开始构建计划，把计划里的面板都做出来";
        let n = state
            .name_app_versions_with(&a.id, Some("ses_b"), Some(full.to_owned()), 1, &ask)
            .await;
        assert_eq!(n, 1);
        assert_eq!(asked.lock().expect("锁").len(), 1, "只问了一次");
        assert_eq!(said_of(0).as_deref(), Some(full));
        assert!(asked.lock().expect("锁")[0].1.contains("+v4"), "看的是这一版的改动");
        assert_eq!(name_of("v4")().as_deref(), Some("名字1"));
        assert_eq!(name_of("v3")(), None, "更早的留给版本页补");

        // 版本页打开：给以前的补。会话 a 那一版参考的是提交说明里记的那句
        // （不是别的会话这一轮的话），它起不出来；没写说明的那一版没有参考。
        let n = state.name_app_versions_with(&a.id, None, None, 10, &ask).await;
        assert_eq!(n, 1);
        assert_eq!(asked.lock().expect("锁").len(), 3);
        assert_eq!(said_of(1).as_deref(), Some("加上均线"));
        assert_eq!(said_of(2), None);
        assert_eq!(name_of("v2")().as_deref(), Some("名字3"));
        assert_eq!(name_of("v3")(), None);

        // 再开一次版本页：起不出来的那一版不再问。
        let n = state.name_app_versions_with(&a.id, None, None, 10, &ask).await;
        assert_eq!(n, 0);
        assert_eq!(asked.lock().expect("锁").len(), 3, "没有新的请求");
    }

    /// 模型用不了（连着两个起不出来）就收手：剩下的不去试，也不记成"起不出来"
    /// —— 等模型好了它们还能补上。
    #[tokio::test]
    async fn 应用版本起名_模型用不了就收手() {
        let state = AppState::restore_at(temp_cfg("ver-names-down"));
        let root = state.apps_dir();
        std::fs::create_dir_all(&root).expect("建应用根");
        let a = crate::apps::create(&root, "看盘", "", "v1", vec![], "new").expect("建");
        let src = std::path::Path::new(&a.dir).join("index.html");
        for (i, said) in ["一", "二", "三", "四"].into_iter().enumerate() {
            std::fs::write(&src, format!("v{}", i + 2)).expect("改");
            crate::apps::snapshot_touched(&root, 0, "ses_a", Some(said));
        }
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let down = {
            let asked = Arc::clone(&asked);
            move |_: Option<String>, _: String| {
                asked.fetch_add(1, Ordering::SeqCst);
                async { None }
            }
        };
        assert_eq!(state.name_app_versions_with(&a.id, None, None, 10, &down).await, 0);
        assert_eq!(asked.load(Ordering::SeqCst), 2, "连着两个不行就不再试");

        // 模型好了：没试过的那两版补得上；试过没成的这次运行里不再问。
        let up = |_: Option<String>, _: String| async { Some("起好了".to_owned()) };
        assert_eq!(state.name_app_versions_with(&a.id, None, None, 10, up).await, 2);
        let named = crate::apps::versions(&root, &a.id)
            .expect("列")
            .iter()
            .filter(|v| v.name.is_some())
            .count();
        assert_eq!(named, 2);
        // 上限：一次最多起这么多。
        assert_eq!(state.name_app_versions_with(&a.id, None, None, 0, up).await, 0);
    }

    /// `riot exec` 不请模型起名：一次性运行，没有侧栏，名字没人看。
    #[tokio::test]
    async fn 一次性运行不请模型起名() {
        let cfg = temp_cfg("title-exec");
        let dir = cfg.parent().expect("有父目录").join("exec-sessions");
        assert!(!AppState::restore_exec(cfg.clone(), dir).0.name_sessions);
        assert!(AppState::restore_at(cfg).0.name_sessions);
    }

    /// 命令行的 `--mode` 把权限档和规划**都**显式落下去，不沿用新会话带来的值。
    ///
    /// 只打开规划的话，`riot exec --mode plan` 的权限档是桌面配置的默认档
    /// （这里是「自动」）—— 一趟"只看不动"的任务里，构建和脚本不问就跑。
    #[tokio::test]
    async fn 命令行的模式两样都显式落() {
        let cfg = temp_cfg("exec-mode");
        let ws = temp_ws("exec-mode-ws");
        let state = AppState::restore_at(cfg);
        let mut config = state.config().await;
        config.default_mode = Some(PermissionMode::BypassPermissions);
        state.set_config(config).await;
        let s = state.create_session(&ws).await.expect("建会话");
        assert_eq!(s.mode, PermissionMode::BypassPermissions, "前提：新会话沿用配置的默认档");
        let now = || async {
            let l = state.list_sessions().await;
            let it = l.iter().find(|i| i.id == s.id).expect("在列表里");
            (it.mode, it.planning)
        };

        crate::exec::apply_mode(&state, &s.id, PermissionMode::Plan)
            .await
            .expect("plan");
        assert_eq!(now().await, (PermissionMode::Default, true), "plan = 规划 + 最严那一档");

        crate::exec::apply_mode(&state, &s.id, PermissionMode::Unattended)
            .await
            .expect("full");
        assert_eq!(now().await, (PermissionMode::Unattended, false), "别的档：出规划，换到那一档");
    }

    #[tokio::test]
    async fn 各会话的权限模式互不影响() {
        // 模式是会话级的。一个会话切了档，不该把别的会话也带下水。
        // 切的那一档要和出厂档不同，否则这条断言恒真、什么都没测到。
        let state = state().await;
        let a = state.create_session(&temp_ws("m-a")).await.expect("a");
        let b = state.create_session(&temp_ws("m-b")).await.expect("b");

        state
            .set_mode(&a.id, PermissionMode::Default)
            .await
            .expect("切 a");

        let listed = state.list_sessions().await;
        let mode_of = |id: &str| {
            listed
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.mode)
                .expect("在列表里")
        };
        assert_eq!(mode_of(&a.id), PermissionMode::Default);
        assert_eq!(mode_of(&b.id), crate::config::default_permission_mode());
    }

    fn cfg_two_models() -> AppConfig {
        serde_json::from_str(
            r#"{
                "providers": [{
                    "id": "acme", "name": "Acme", "protocol": "openai",
                    "baseUrl": "https://api.acme.test", "apiKeyEnv": "ACME_API_KEY",
                    "models": ["m1", "m2"]
                }],
                "activeProvider": "acme",
                "activeModel": "m1"
            }"#,
        )
        .expect("测试配置")
    }

    #[tokio::test]
    async fn 各会话的模型互不影响() {
        // 模型是会话级的。A 换了模型，B 必须还停在自己那份上。
        // 上一版写进全局 activeModel，于是输入框上 A 一换，B 跟着跳。
        let state = state().await;
        state.set_config(cfg_two_models()).await;
        let a = state.create_session(&temp_ws("mdl-a")).await.expect("a");
        let b = state.create_session(&temp_ws("mdl-b")).await.expect("b");
        assert_eq!(a.provider, "acme");
        assert_eq!(a.model, "m1");
        assert_eq!(b.model, "m1");

        state
            .set_session_model(&a.id, "acme".into(), "m2".into())
            .await
            .expect("切 a");

        let listed = state.list_sessions().await;
        let of = |id: &str| listed.iter().find(|i| i.id == id).expect("在列表里");
        assert_eq!(of(&a.id).model, "m2");
        assert_eq!(of(&b.id).model, "m1", "B 不能跟着 A 换模型");
        assert_eq!(
            state.config().await.active_model,
            "m1",
            "会话换模型不该改新会话的默认"
        );
    }

    #[tokio::test]
    async fn 磁盘上改过的配置按需读入() {
        // 模型用 Edit 往 config.json 里加了一个 MCP 服务器，然后调
        // ReloadConfig。不读进来的话要重启才生效，而且设置页下一次保存
        // 会拿内存里的旧配置把它冲掉。
        let cfg = temp_cfg("disk-edit");
        crate::config::save_at(&cfg, &cfg_two_models()).expect("写配置");
        let state = AppState::restore_at(cfg.clone());
        assert!(state.config().await.mcp_servers.is_empty());

        assert_eq!(
            state.adopt_disk_config().await,
            Ok(false),
            "没改过就不算变化"
        );

        let mut edited = cfg_two_models();
        edited.mcp_servers = vec![
            serde_json::from_value(serde_json::json!({
                "id": "added", "command": "npx", "args": ["-y", "pkg"]
            }))
            .expect("服务器配置"),
        ];
        crate::config::save_at(&cfg, &edited).expect("模型写");
        assert_eq!(state.adopt_disk_config().await, Ok(true));
        assert_eq!(state.config().await.mcp_servers[0].id, "added");

        #[allow(clippy::disallowed_methods)]
        std::fs::write(&cfg, "{ 改到一半").expect("写坏");
        let err = state.adopt_disk_config().await.expect_err("读不懂要报出来");
        assert!(err.contains("解析失败"), "原因要交回给模型：{err}");
        assert_eq!(
            state.config().await.mcp_servers.len(),
            1,
            "读不懂的文件不能把内存里完好的配置换掉"
        );
        assert!(
            !cfg.with_extension("json.bak").exists(),
            "运行中读不懂不是启动时的损坏恢复，不该挪走文件"
        );

        edited.mcp_servers[0].id = "bad.id".into();
        crate::config::save_at(&cfg, &edited).expect("写不合规的 id");
        let err = state
            .adopt_disk_config()
            .await
            .expect_err("校验不过要报出来");
        assert!(err.contains("mcpIdInvalid"), "要说清哪条规则：{err}");
    }

    #[test]
    fn 重读结果给模型说清每个服务器() {
        let s = |id: &str, state: &str, tools: usize| riot_protocol::rpc::McpServerStatus {
            id: id.into(),
            state: state.into(),
            detail: String::new(),
            error: None,
            tools: (0..tools).map(|i| format!("mcp__{id}__t{i}")).collect(),
        };
        let text = describe_reload(
            true,
            &[
                s("gh", "connected", 3),
                s("slow", "connecting", 0),
                s("bad", "failed", 0),
            ],
        );
        assert!(text.contains("gh：已连接，3 个工具"), "{text}");
        assert!(text.contains("slow：还在连接"), "{text}");
        assert!(text.contains("bad：失败"), "{text}");
    }

    #[tokio::test]
    async fn 重启后会话模型还在() {
        let cfg = temp_cfg("model");
        let ws = temp_ws("restart-model");
        crate::config::save_at(&cfg, &cfg_two_models()).expect("写配置");

        let (id_a, id_b) = {
            let state = AppState::restore_at(cfg.clone());
            let a = state.create_session(&ws).await.expect("a");
            let b = state.create_session(&ws).await.expect("b");
            state
                .set_session_model(&a.id, "acme".into(), "m2".into())
                .await
                .expect("切 a");
            (a.id, b.id)
        };

        let state = AppState::restore_at(cfg);
        let listed = state.list_sessions().await;
        let of = |id: &str| listed.iter().find(|i| i.id == id).expect("在列表里");
        assert_eq!(of(&id_a).model, "m2");
        assert_eq!(of(&id_b).model, "m1");
    }

    #[tokio::test]
    async fn 老索引缺模型字段时按当时的全局默认钉死() {
        // 升级前模型是全局的。恢复时把当时的默认写进每个会话，
        // 之后再改别的会话，都不该把这几个带跑。
        let cfg = temp_cfg("stamp");
        crate::config::save_at(&cfg, &cfg_two_models()).expect("写配置");
        let sessions_dir = cfg.parent().expect("有父目录").join("sessions");
        let ws = temp_ws("stamp-ws");
        crate::persist::save(
            &sessions_dir,
            &crate::persist::SessionIndex {
                sessions: vec![crate::persist::PersistedSession {
                    id: "old".into(),
                    root: ws.clone(),
                    seq: 0,
                    created_at_ms: 1,
                    custom_title: None,
                    auto_title: Some("老会话".into()),
                    provider: String::new(),
                    model: String::new(),
                    mode: PermissionMode::Default,
                    planning: false,
                    sampling: crate::config::Sampling::default(),
                    python_venv: None,
                    system_prompt: None,
                    thinking: riot_protocol::ThinkingPolicy::default(),
                    multitask: false,
                    forked_from: None,
                }],
            },
        )
        .expect("写老索引");

        let state = AppState::restore_at(cfg);
        let listed = state.list_sessions().await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].provider, "acme");
        assert_eq!(listed[0].model, "m1", "老会话要钉成当时的全局默认");

        let b = state.create_session(&ws).await.expect("b");
        state
            .set_session_model(&b.id, "acme".into(), "m2".into())
            .await
            .expect("切 b");
        let listed = state.list_sessions().await;
        let old = listed.iter().find(|s| s.id == "old").expect("老会话还在");
        assert_eq!(old.model, "m1", "钉死之后不再跟着别人跳");
    }

    #[tokio::test]
    async fn 不存在的目录建不出会话() {
        let state = state().await;
        let err = state
            .create_session("/definitely/not/a/real/path/xyz")
            .await
            .expect_err("坏目录应该在创建时报错，而不是第一次工具调用才炸");
        assert!(
            matches!(err, HostError::MissingProject(_)),
            "缺目录是可恢复错误，实际: {err:?}"
        );
    }

    #[tokio::test]
    async fn 未创建的会话拿不到历史() {
        let state = state().await;
        assert!(state.history("s_ghost").await.is_err());
    }

    #[tokio::test]
    async fn 删除会话后列表和历史都找不到它() {
        let state = state().await;
        let info = state.create_session(&temp_ws("del")).await.expect("会话");

        state.delete_session(&info.id).await;

        assert!(state.list_sessions().await.is_empty());
        assert!(state.history(&info.id).await.is_err());
    }

    #[tokio::test]
    async fn 删除不存在的会话是无操作不是错误() {
        // 用户连点两次删除，第二次不该弹报错
        let state = state().await;
        state.delete_session("s_ghost").await;
    }

    /// 摆一份共享 profile（全应用那一个，装着所有会话共用的登录态）。
    ///
    /// 测试环境里没有打包好的浏览器，会话装的是 `NoBrowser`，不会真的建
    /// 目录 —— 而这几个用例要验的正是"目录该不该被删"。
    fn 摆个共享profile(state: &AppState) -> PathBuf {
        摆份数据(crate::config::browser_profile_dir(&state.0.config_path))
    }

    /// 摆一份"一个会话一份"那个时代留下的 profile。
    fn 摆个旧profile(state: &AppState, id: &str) -> PathBuf {
        摆份数据(crate::config::legacy_profiles_dir(&state.0.config_path).join(id))
    }

    fn 摆份数据(dir: PathBuf) -> PathBuf {
        std::fs::create_dir_all(dir.join("Default")).expect("建 profile");
        std::fs::write(dir.join("Default").join("Cookies"), b"x").expect("写点东西进去");
        dir
    }

    /// 删会话**不能**连浏览器 profile 一起删。
    ///
    /// profile 现在是全应用一份，里面装的是所有会话共用的登录态。跟着会话
    /// 删的话，用户随手清掉一个临时会话，别的会话里所有网站的登录态一起
    /// 消失 —— 而现场没有任何东西指向那次删除。
    ///
    /// （早先它确实是跟着会话删的，那时目录名就是会话 id。这条用例是那条
    /// 规则的反面，改回去会被它拦住。）
    #[tokio::test]
    async fn 删除会话不碰共享的浏览器profile() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("prof-del"))
            .await
            .expect("会话");
        let dir = 摆个共享profile(&state);

        state.delete_session(&info.id).await;

        assert!(
            dir.is_dir(),
            "共享 profile 被会话删除连累了，用户会看到登录态莫名其妙消失"
        );
    }

    /// 删会话必须连工件目录一起删（截图、过大工具结果）。
    ///
    /// 这一步以前是漏的：路径推导只在内核的 Session 里，宿主不知道它，
    /// 截图随会话数无上限累积。测试里往目录放的文件名只是个占位，
    /// 内容是什么无所谓。
    #[tokio::test]
    async fn 删除会话连工件目录一起删() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("art-del"))
            .await
            .expect("会话");
        let dir = crate::config::artifacts_root(&state.0.config_path).join(&info.id);
        std::fs::create_dir_all(&dir).expect("建工件目录");
        std::fs::write(dir.join("history.md"), "# 归档").expect("写归档");

        state.delete_session(&info.id).await;

        assert!(!dir.exists(), "会话删了工件目录还留着：{}", dir.display());
    }

    /// 摆一个"这个会话开过子 agent"的日志目录。
    fn 摆个子agent日志(state: &AppState, id: &str) -> PathBuf {
        let dir = state.0.transcripts.subagents_dir().join(id);
        std::fs::create_dir_all(&dir).expect("建子 agent 目录");
        std::fs::write(dir.join("agent-x.jsonl"), "{}\n").expect("写一条");
        dir
    }

    /// 删会话必须连子 agent 的日志目录一起删。
    ///
    /// 这一步以前是漏的：主 transcript 是一个文件，子 agent 的日志在另一个
    /// 目录，删前者删不到后者。它又刻意躲开了索引重建（否则每个子 agent 都
    /// 会被当成会话捞回来），所以用户从界面上完全看不到这笔泄漏。这里走的
    /// 是内核不在时的兜底路径；内核在时由 `SessionManager::delete` 做同一件事。
    #[tokio::test]
    async fn 删除会话连子agent日志一起删() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("sub-del"))
            .await
            .expect("会话");
        let dir = 摆个子agent日志(&state, &info.id);

        state.delete_session(&info.id).await;

        assert!(
            !dir.exists(),
            "会话删了子 agent 日志还留着：{}",
            dir.display()
        );
    }

    #[tokio::test]
    async fn 删除会话连检查点目录一起删() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("ckpt-del"))
            .await
            .expect("会话");
        let dir = riot_store::side::checkpoints_dir(&state.0.sessions_dir, &info.id);
        std::fs::create_dir_all(&dir).expect("建检查点目录");
        std::fs::write(dir.join("u1.json"), "{}").expect("写切片");

        state.delete_session(&info.id).await;

        assert!(!dir.exists(), "会话删了检查点目录还留着：{}", dir.display());
    }

    /// 启动时收孤儿子 agent 日志目录，不碰活着的会话。
    ///
    /// 收的是旧版本（删会话不删这个目录）留下的存量，以及 Windows 上删会话
    /// 时某个子 agent 还握着句柄、没删掉的残留。判定同样按会话表。
    #[tokio::test]
    async fn 清理孤儿子agent日志不碰活着的会话() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("sub-gc"))
            .await
            .expect("会话");
        let live = 摆个子agent日志(&state, &info.id);
        let orphan = 摆个子agent日志(&state, "ses_早就没了");

        state.gc_subagent_transcripts().await;

        assert!(live.is_dir(), "活着的会话的子 agent 日志不能动");
        assert!(!orphan.exists(), "没人认领的该收掉");
    }

    /// 启动时收孤儿工件目录，不碰活着的会话（约束同 profile 的 GC：按会话表判）。
    #[tokio::test]
    async fn 清理孤儿工件目录不碰活着的会话() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("art-gc"))
            .await
            .expect("会话");
        let root = crate::config::artifacts_root(&state.0.config_path);
        let live = root.join(&info.id);
        let orphan = root.join("ses_早就没了");
        for d in [&live, &orphan] {
            std::fs::create_dir_all(d).expect("建工件目录");
            std::fs::write(d.join("history.md"), "# 归档").expect("写归档");
        }

        state.gc_artifacts().await;

        assert!(live.is_dir(), "活着的会话的工件不能动");
        assert!(!orphan.exists(), "没人认领的工件目录该收掉");
    }

    /// 启动清理要收掉按会话分的整棵旧 profile 树，但**绝不能**碰共享那一份。
    ///
    /// `[约束]` 两个目录名只差一个字母 —— 旧的是 `browser-profiles/`（复数，
    /// 底下按会话 id 分），现在的是 `browser-profile/`（单数，就是 profile
    /// 本身）。删错的表现是"每次重启，所有网站的登录态都没了"，而清理发生在
    /// 启动路径的一个后台任务里，现场没有任何东西指向它。
    #[tokio::test]
    async fn 清理旧profile不碰共享的那份() {
        let state = state().await;
        let info = state
            .create_session(&temp_ws("prof-gc"))
            .await
            .expect("会话");
        let shared = 摆个共享profile(&state);
        // 旧树里连"还活着的会话"那份也要收：没有任何代码会再按会话 id 去
        // 找 profile，留着它只是占几十上百 MB。
        let old_live = 摆个旧profile(&state, &info.id);
        let old_gone = 摆个旧profile(&state, "ses_早就没了");

        state.gc_legacy_browser_profiles().await;

        assert!(
            shared.is_dir(),
            "共享 profile 是登录态所在，这次清理绝不能碰它"
        );
        assert!(
            !old_live.exists(),
            "按会话分的旧 profile 已经没人会用，该收掉"
        );
        assert!(!old_gone.exists());
    }

    fn after_60min(name: &str, in_this_session: bool) -> ScheduleSpec {
        ScheduleSpec {
            name: name.into(),
            prompt: "到点了，把该做的做了".into(),
            when: riot_protocol::WhenSpec::After { minutes: 60 },
            in_this_session,
            skip_windows: Vec::new(),
        }
    }

    #[tokio::test]
    async fn 定时任务_创建列出暂停删除往返() {
        let state = state().await;
        let s = state.create_session(&temp_ws("sched")).await.expect("会话");

        let t = state
            .schedule_create(&s.id, after_60min("晨报", false))
            .await
            .expect("创建");
        assert!(t.enabled);
        assert!(t.next_run_ms.is_some(), "创建即排定首次运行");
        assert!(t.session_id.is_none(), "没说续跑就是每次新会话");
        assert!(t.next_run_local.is_some(), "视图要带人读的本地时间");

        assert_eq!(state.schedule_list().await.len(), 1);

        let paused = state
            .schedule_set_enabled(&t.id, false)
            .await
            .expect("暂停");
        assert!(!paused.enabled);

        state.schedule_delete(&t.id).await.expect("删除");
        assert!(state.schedule_list().await.is_empty());
        assert!(
            state.schedule_delete(&t.id).await.is_err(),
            "删不存在的要报错 —— 对模型\"没有这个 id\"比静默成功有用"
        );
    }

    #[tokio::test]
    async fn 定时任务_对话里建的记下发起会话的模型_详情里能改() {
        let state = state().await;
        state.set_config(cfg_two_models()).await;
        let s = state
            .create_session(&temp_ws("sched-m"))
            .await
            .expect("会话");
        state
            .set_session_model(&s.id, "acme".into(), "m2".into())
            .await
            .expect("换模型");

        let t = state
            .schedule_create(&s.id, after_60min("晨报", false))
            .await
            .expect("创建");
        let m = t.model.expect("对话里建的要带上模型");
        assert_eq!(
            (m.provider.as_str(), m.model.as_str()),
            ("acme", "m2"),
            "跟发起会话走，不是全局默认 m1"
        );

        let updated = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    model: Some(riot_protocol::ScheduleModel {
                        provider: "acme".into(),
                        model: "m1".into(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("改模型");
        assert_eq!(updated.model.expect("还在").model, "m1");
    }

    #[tokio::test]
    async fn 定时任务_续跑绑定发起会话() {
        let state = state().await;
        let s = state
            .create_session(&temp_ws("sched-r"))
            .await
            .expect("会话");
        let t = state
            .schedule_create(&s.id, after_60min("下午再扫一次", true))
            .await
            .expect("创建");
        assert_eq!(
            t.session_id.as_deref(),
            Some(s.id.as_str()),
            "in_this_session 的目标就是发起会话"
        );
    }

    #[tokio::test]
    async fn 定时任务_发起会话不存在时拒绝创建() {
        let state = state().await;
        let err = state
            .schedule_create("s_ghost", after_60min("x", false))
            .await
            .expect_err("没有发起会话就没有项目根，必须拒绝");
        assert_eq!(err.key(), "host.schedule.originMissing", "{err}");
    }

    #[tokio::test]
    async fn 定时任务_重启后还在() {
        let cfg = temp_cfg("sched");
        let ws = temp_ws("sched-restart");
        let task_id = {
            let state = AppState::restore_at(cfg.clone());
            state.set_config(AppConfig::default()).await;
            let s = state.create_session(&ws).await.expect("会话");
            state
                .schedule_create(&s.id, after_60min("晨报", false))
                .await
                .expect("创建")
                .id
        };

        let state = AppState::restore_at(cfg);
        let listed = state.schedule_list().await;
        assert_eq!(listed.len(), 1, "任务表要从磁盘恢复");
        assert_eq!(listed[0].id, task_id);
        assert!(listed[0].enabled);
    }

    /// 到点时落在跳过时段里：不开会话、不调模型，只记一条"已跳过"，
    /// 下一次推到时段结束。时段外的照常开跑（由其它测试覆盖）。
    #[tokio::test]
    async fn 定时任务_跳过时段内到点不开对话() {
        let state = state().await;
        let s = state
            .create_session(&temp_ws("sched-skip"))
            .await
            .expect("会话");
        let mut spec = after_60min("盯盘", false);
        spec.when = riot_protocol::WhenSpec::Every { minutes: 5 };
        // 全天跳过、只限今天这个星期 —— 测试跑在哪一刻都命中。
        let today = {
            use chrono::Datelike;
            chrono::Local::now().weekday().number_from_monday() as u8
        };
        spec.skip_windows = vec![riot_protocol::SkipWindow {
            start: "00:00".into(),
            end: "00:00".into(),
            weekdays: vec![today],
        }];
        let t = state.schedule_create(&s.id, spec).await.expect("创建");
        assert_eq!(t.skip_windows.len(), 1, "视图要带回跳过时段");
        let sessions_before = state.list_sessions().await.len();

        // 拨到已到期。
        let now = crate::schedule::now_ms();
        {
            let mut g = state.0.schedules.lock().await;
            let task = g.tasks.iter_mut().find(|x| x.id == t.id).expect("在表里");
            task.next_run_ms = Some(now - 1_000);
        }
        state.schedule_tick().await;

        let after = state
            .schedule_list()
            .await
            .into_iter()
            .find(|x| x.id == t.id)
            .expect("还在");
        assert_eq!(after.runs.len(), 1, "记一条跳过：{:?}", after.runs);
        assert!(after.runs[0].skipped);
        assert!(after.runs[0].session_id.is_none(), "跳过不开会话");
        assert!(after.last_run_ms.is_none(), "跳过不算跑过");
        assert!(after.enabled);
        assert!(
            after.next_run_ms.is_some_and(|n| n > now),
            "下一次推到时段结束之后"
        );
        assert_eq!(
            state.list_sessions().await.len(),
            sessions_before,
            "不该新建会话"
        );

        // 清掉时段后可以保存（Some(空) = 清空）。
        let cleared = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    skip_windows: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await
            .expect("清空");
        assert!(cleared.skip_windows.is_empty());

        // 坏时段被拒，原样不动。
        let err = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    skip_windows: Some(vec![riot_protocol::SkipWindow {
                        start: "00:00".into(),
                        end: "00:00".into(),
                        weekdays: Vec::new(),
                    }]),
                    ..Default::default()
                },
            )
            .await
            .expect_err("全天且每天 = 永不运行");
        assert_eq!(err.key(), "host.schedule.skipAlways");
    }

    #[tokio::test]
    async fn 定时任务_编辑改名改时间_已跑完的借改时间复活() {
        let state = state().await;
        let s = state
            .create_session(&temp_ws("sched-u"))
            .await
            .expect("会话");
        let t = state
            .schedule_create(&s.id, after_60min("旧名", false))
            .await
            .expect("创建");

        // 模拟一次性任务跑完的状态。
        {
            let mut g = state.0.schedules.lock().await;
            let task = g.tasks.iter_mut().find(|x| x.id == t.id).expect("在表里");
            task.enabled = false;
            task.next_run_ms = None;
        }

        let updated = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    name: Some("新名".into()),
                    when: Some(riot_protocol::WhenSpec::After { minutes: 30 }),
                    ..Default::default()
                },
            )
            .await
            .expect("更新");
        assert_eq!(updated.name, "新名");
        assert!(updated.enabled, "改了时间就是想让它跑：已跑完的要复活");
        assert!(updated.next_run_ms.is_some());

        let err = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    name: Some("   ".into()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("空名要拒绝");
        assert_eq!(err.key(), "host.schedule.nameEmpty", "{err}");
    }

    #[tokio::test]
    async fn 定时任务_编辑运行目标要校验会话存在() {
        let state = state().await;
        let s = state
            .create_session(&temp_ws("sched-t2"))
            .await
            .expect("会话");
        let t = state
            .schedule_create(&s.id, after_60min("跟进", false))
            .await
            .expect("创建");

        let err = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    target: Some(riot_protocol::RunTargetSpec::Session {
                        id: "s_ghost".into(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect_err("指到不存在的会话要拒绝");
        assert_eq!(err.key(), "host.schedule.sessionMissing", "{err}");

        let updated = state
            .schedule_update(
                &t.id,
                riot_protocol::SchedulePatch {
                    target: Some(riot_protocol::RunTargetSpec::Session { id: s.id.clone() }),
                    ..Default::default()
                },
            )
            .await
            .expect("指到活会话该成功");
        assert_eq!(updated.session_id.as_deref(), Some(s.id.as_str()));
    }

    /// 表单手动创建：目标显式给出，校验和编辑保存一致 —— 目录不存在、
    /// 会话不存在、名字 / 提示词为空都拒绝；给对了就落表并按目标绑定。
    #[tokio::test]
    async fn 定时任务_表单手动创建校验目标并落表() {
        let state = state().await;
        let root = temp_ws("sched-manual");
        let s = state.create_session(&root).await.expect("会话");

        let draft = |name: &str, prompt: &str, target: riot_protocol::RunTargetSpec| {
            riot_protocol::ScheduleDraft {
                name: name.into(),
                prompt: prompt.into(),
                when: riot_protocol::WhenSpec::After { minutes: 60 },
                target,
                model: None,
                skip_windows: Vec::new(),
            }
        };
        let new_in = |root: &str| riot_protocol::RunTargetSpec::NewSession { root: root.into() };

        let err = state
            .schedule_create_manual(draft("晨报", "给我晨报", new_in("/definitely/not/here")))
            .await
            .expect_err("目录不存在要拒绝");
        assert_eq!(err.key(), "host.project.missing", "{err}");

        let err = state
            .schedule_create_manual(draft(
                "晨报",
                "给我晨报",
                riot_protocol::RunTargetSpec::Session {
                    id: "s_ghost".into(),
                },
            ))
            .await
            .expect_err("会话不存在要拒绝");
        assert_eq!(err.key(), "host.schedule.sessionMissing", "{err}");

        let err = state
            .schedule_create_manual(draft("  ", "给我晨报", new_in(&root)))
            .await
            .expect_err("空名字要拒绝");
        assert_eq!(err.key(), "host.schedule.nameEmpty", "{err}");

        let err = state
            .schedule_create_manual(draft("晨报", "  ", new_in(&root)))
            .await
            .expect_err("空提示词要拒绝");
        assert_eq!(err.key(), "host.schedule.promptEmpty", "{err}");

        let fresh = state
            .schedule_create_manual(draft(" 晨报 ", "给我晨报", new_in(&root)))
            .await
            .expect("新会话目标该成功");
        assert_eq!(fresh.name, "晨报", "名字要去掉首尾空白");
        assert!(fresh.session_id.is_none());
        assert_eq!(fresh.root, root);
        assert!(fresh.enabled);
        assert!(fresh.next_run_ms.is_some());

        let bound = state
            .schedule_create_manual(draft(
                "跟进",
                "再扫一次",
                riot_protocol::RunTargetSpec::Session { id: s.id.clone() },
            ))
            .await
            .expect("现有会话目标该成功");
        assert_eq!(bound.session_id.as_deref(), Some(s.id.as_str()));
        // 会话的根是规范化过的（macOS 上 /var → /private/var），按规范化后比。
        // Windows 上还要剥掉 `\\?\`：围栏给出的根是剥过的，两边形式不一致时
        // 按组件比较（VerbatimDisk ≠ Disk）永远不相等。
        let canon = crate::fence::strip_verbatim(std::fs::canonicalize(&root).expect("规范化"));
        assert_eq!(
            std::path::Path::new(&bound.root),
            canon,
            "续跑任务的根也指向该会话的项目"
        );

        assert_eq!(state.schedule_list().await.len(), 2);
    }

    /// tick 的推进语义：到期任务在**开跑之前**推进 next_run。
    /// 一次性任务跑这一次就停用 —— 不停的话下一 tick 还会再跑。
    #[tokio::test]
    async fn 定时任务_tick把到期的一次性任务停用() {
        let state = state().await;
        let s = state
            .create_session(&temp_ws("sched-t"))
            .await
            .expect("会话");
        let t = state
            .schedule_create(&s.id, after_60min("一次性", false))
            .await
            .expect("创建");

        // 把时刻拨到过去，制造"到期"。
        state
            .0
            .schedules
            .lock()
            .await
            .tasks
            .iter_mut()
            .find(|x| x.id == t.id)
            .expect("在表里")
            .next_run_ms = Some(1);

        state.schedule_tick().await;

        let after = state.schedule_list().await;
        assert_eq!(after.len(), 1);
        assert!(!after[0].enabled, "一次性任务到期即停用");
        assert!(after[0].next_run_ms.is_none());
        // 真正的执行在后台 spawn（这里没有内核，它会失败并只留日志），
        // tick 本身的职责 —— 推进任务表 —— 到此已验证。
    }

    /// 续跑目标被删后任务要自动暂停，而不是每到点都失败一次 ——
    /// 那会变成一个循环报错的闹钟。
    #[tokio::test]
    async fn 定时任务_续跑目标没了就暂停任务() {
        let state = state().await;
        let s = state
            .create_session(&temp_ws("sched-o"))
            .await
            .expect("会话");
        let t = state
            .schedule_create(&s.id, after_60min("跟进", true))
            .await
            .expect("创建");
        state.delete_session(&s.id).await;

        // 直接驱动执行路径（不等 tick 的时钟）。
        let snapshot = state
            .0
            .schedules
            .lock()
            .await
            .tasks
            .iter()
            .find(|x| x.id == t.id)
            .expect("在表里")
            .clone();
        state.run_schedule(snapshot).await;

        let after = state.schedule_list().await;
        assert!(!after[0].enabled, "孤儿任务必须自动暂停");
    }

    #[tokio::test]
    async fn 重命名与清除重命名() {
        let state = state().await;
        let info = state.create_session(&temp_ws("rn")).await.expect("会话");

        state
            .rename_session(&info.id, "  改过的名字  ")
            .await
            .expect("重命名");
        let listed = state.list_sessions().await;
        assert_eq!(listed[0].title.as_deref(), Some("改过的名字"));

        // 空白串 = 清除手动名。没有历史时回退到 None
        state.rename_session(&info.id, "   ").await.expect("清除");
        let listed = state.list_sessions().await;
        assert_eq!(listed[0].title, None);
    }

    /// 独立的临时配置路径（不建 AppState）。"重启"类测试要对同一个路径
    /// 构造两次 AppState，helper `state()` 每次换目录，模拟不了重启。
    fn temp_cfg(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riot-restart-{tag}-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("建临时配置目录");
        dir.join("config.json")
    }

    #[tokio::test]
    async fn 重启后会话和设置都在() {
        // 这是这个模块存在的理由：重启前的会话列表、标题、权限模式、
        // 会话设置，重启后必须原样回来。
        let cfg = temp_cfg("all");
        let ws = temp_ws("restart");

        let (id_a, id_b) = {
            let state = AppState::restore_at(cfg.clone());
            state.set_config(AppConfig::default()).await;
            let a = state.create_session(&ws).await.expect("a");
            let b = state.create_session(&ws).await.expect("b");
            state
                .rename_session(&a.id, "改过的名字")
                .await
                .expect("重命名");
            state
                .set_mode(&b.id, PermissionMode::BypassPermissions)
                .await
                .expect("切模式");
            state
                .set_system_prompt(&b.id, "测试要跑 pytest")
                .await
                .expect("提示词");
            (a.id, b.id)
        };

        // "重启"：对同一个路径重新构造
        let state = AppState::restore_at(cfg);
        let listed = state.list_sessions().await;
        assert_eq!(listed.len(), 2, "两个会话都要回来");
        assert_eq!(listed[0].id, id_a, "顺序要保住");
        assert_eq!(listed[1].id, id_b);
        assert_eq!(listed[0].title.as_deref(), Some("改过的名字"));
        assert_eq!(listed[0].root, listed[1].root);
        assert_eq!(
            listed[1].mode,
            PermissionMode::BypassPermissions,
            "权限模式要恢复 —— 显示得比实际更严是最坏的一种错"
        );
        assert_eq!(listed[1].system_prompt.as_deref(), Some("测试要跑 pytest"));
    }

    #[tokio::test]
    async fn 重启后新会话的序号接着排() {
        // seq 从 0 重新数的话，新会话会插到老会话前面，侧边栏顺序乱掉。
        let cfg = temp_cfg("seq");
        let ws = temp_ws("restart-seq");

        let old_id = {
            let state = AppState::restore_at(cfg.clone());
            state.set_config(AppConfig::default()).await;
            state.create_session(&ws).await.expect("老会话").id
        };

        let state = AppState::restore_at(cfg);
        state.set_config(AppConfig::default()).await;
        let new_id = state.create_session(&ws).await.expect("新会话").id;

        let ids: Vec<_> = state
            .list_sessions()
            .await
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![old_id, new_id], "新会话必须排在老会话后面");
    }

    #[tokio::test]
    async fn 删除的会话重启后不复活() {
        let cfg = temp_cfg("del");
        let ws = temp_ws("restart-del");
        let sessions_dir = cfg.parent().expect("有父目录").join("sessions");

        let kept = {
            let state = AppState::restore_at(cfg.clone());
            state.set_config(AppConfig::default()).await;
            let doomed = state.create_session(&ws).await.expect("要删的");
            let kept = state.create_session(&ws).await.expect("留下的");
            state.delete_session(&doomed.id).await;
            assert!(
                !sessions_dir.join(format!("{}.jsonl", doomed.id)).exists(),
                "删除会话必须连 transcript 一起删"
            );
            kept.id
        };

        let state = AppState::restore_at(cfg);
        let ids: Vec<_> = state
            .list_sessions()
            .await
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![kept], "删掉的不能复活");
    }

    // 「重启后历史能水合」的行为(resume 从 transcript 捞回历史 + 标题自愈)
    // 现在跨进程:水合在内核(riot-kernel 的 session 测试覆盖),标题自愈在
    // history() 收到应答之后 —— 端到端要真内核进程,单测框架里没有。

    #[tokio::test]
    async fn 索引损坏时从transcript重建_对话不丢() {
        use riot_protocol::id::{MessageId, SessionId};
        use riot_protocol::message::{MessageMeta, UserContent};

        let cfg = temp_cfg("rebuild");
        let ws = temp_ws("restart-rebuild");
        let sessions_dir = cfg.parent().expect("有父目录").join("sessions");

        let id = {
            let state = AppState::restore_at(cfg.clone());
            state.set_config(AppConfig::default()).await;
            let id = state.create_session(&ws).await.expect("会话").id;
            // `[约束]` 关掉这个 state 的写手再往下走。create_session 已经
            // 为这个 transcript 开了一条后台写通道（元数据首行是它写的），
            // 下面测试又开第二条 —— 同一个文件两个写手，谁先落盘没有保证。
            // 不关的话这个用例会随机失败在"标题没重建出来"上。
            state.shutdown().await;
            id
        };
        {
            let transcripts = riot_store::Transcripts::new(&sessions_dir);
            let log = transcripts.open(riot_store::TranscriptMeta {
                id: SessionId::from_raw(id.clone()),
                root: PathBuf::from(&ws),
                created_at_ms: 1,
            });
            log.append(&Message::User {
                id: MessageId::from_raw("m1"),
                content: vec![UserContent::Text {
                    text: "别丢了我".into(),
                }],
                meta: MessageMeta::default(),
            });
            log.flush().await;
        }

        // 索引写坏 —— transcript 是事实来源，会话必须从它捞回来
        std::fs::write(sessions_dir.join("index.json"), "{坏的").expect("写坏索引");

        let state = AppState::restore_at(cfg);
        let listed = state.list_sessions().await;
        assert_eq!(listed.len(), 1, "会话要从 transcript 重建回来");
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].title.as_deref(), Some("别丢了我"));
        // 对话内容本身由内核水合(transcript 是事实来源),此处不验 ——
        // 那需要真内核进程,riot-kernel 的测试覆盖了水合。
    }

    #[tokio::test]
    async fn 移除项目连带关闭它的会话_不动别的项目() {
        let state = state().await;
        let ws_a = temp_ws("rm-a");
        let ws_b = temp_ws("rm-b");
        let a1 = state.create_session(&ws_a).await.expect("a1");
        let a2 = state.create_session(&ws_a).await.expect("a2");
        let b1 = state.create_session(&ws_b).await.expect("b1");

        let doomed = state.remove_project(&a1.root).await;

        assert_eq!(doomed.len(), 2, "A 项目的两个会话都该被关闭");
        assert!(doomed.contains(&a1.id) && doomed.contains(&a2.id));

        let alive: Vec<_> = state
            .list_sessions()
            .await
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(alive, vec![b1.id], "B 项目的会话必须原样活着");
    }
}
