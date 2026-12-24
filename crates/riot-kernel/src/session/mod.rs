//! 会话：把内核零件组装成能跑的东西。
//!
//! # 职责边界
//!
//! 这里只做**装配与运行**：每轮把工具、权限闸、provider、插件运行时串成
//! 一个能跑的轮子，并维护会话状态（历史、队列、挂起的询问）。
//! 单一职责的零件在各自的模块里：
//!
//! - [`crate::prompt`] —— 系统提示词与规划模式提醒
//! - [`crate::content`] —— 用户输入 → 消息内容（图片/引用/占位）
//! - [`crate::gate`] —— 权限闸（弹窗、等待、判危竞速）
//! - [`crate::models`] —— 模型端点 → Provider 实例、清单与连通性探测
//!
//! 内核以 `riot-kernel` 二进制独立运行（阶段 B，见 ARCHITECTURE §2.2），
//! 宿主通过 stdio JSON-RPC 驱动；测试与内嵌场景则直接调这里的类型。
//!
//! # 历史从事件流重建
//!
//! `run_agent` 只吐事件，不返回终态。会话历史是把 `AgentEvent::Message`
//! 攒起来得到的。这样宿主和 UI 看到的是同一份东西 —— 如果它们各自维护
//! 一份，两者的分歧只会在几十轮之后以"模型突然失忆"的形式暴露出来。

mod breakdown;
mod checkpoints;
mod compact;
mod control;
mod edit;
mod fork;
mod persist;
mod run;
mod runners;
mod settings;
mod suspend;
#[cfg(test)]
mod tests;

use compact::*;
use fork::*;
use run::*;
use runners::*;
pub(crate) use runners::UserEnvRunner;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use riot_core::{AgentDeps, AgentState, run_agent};
use riot_protocol::changes::RestoreResult;
use riot_protocol::event::{AgentEvent, StreamDelta};
use riot_protocol::id::{IdGenerator, MessageId, NanoIdGenerator, SessionId};
use riot_protocol::message::{Attachment, Message, MessageMeta, UserContent};
use riot_protocol::permission::{
    PermissionContext, PermissionGate, PermissionMode, PermissionModeState, PermissionRule,
};
use riot_protocol::provider::Provider;
use riot_protocol::rpc::{RpcError, RpcErrorCode};
use riot_protocol::text::UiError;
use riot_protocol::tool::{FileStateCache, PromptContext, Tool};
use riot_protocol::ui_error;
use riot_runtime::{MemoryFileState, SystemFs, SystemProcessRunner};
use riot_tools::registry::Registry;
use riot_tools::scheduler::Scheduler;

use crate::content::{ImageInput, MentionCtx};
use crate::gate::{HostGate, PendingAsks};

/// 等用户回应权限请求的上限区间（秒）。实际值由用户在设置里定，
/// 由 [`crate::config::normalize`] 夹进这个区间。
///
/// `[约束]` 超时按**拒绝**处理，不是允许。用户离开了键盘，而模型想删个
/// 目录 —— 那种时候唯一安全的默认是不做。这条不随可配置化改变：
/// 用户能调的是"等多久",不是"等不到时算同意"。
const ASK_TIMEOUT_RANGE: std::ops::RangeInclusive<u64> = 5..=3600;

/// 单轮最大往返数的合理区间。见 [`crate::config::default_max_turns`]。
/// 至少 1（0 等于什么都做不了），上限 1000（再多多半是跑飞了）。
const MAX_TURNS_RANGE: std::ops::RangeInclusive<u32> = 1..=1000;

/// 用户这一轮发过来的东西。
///
/// 文字和附件打成一包:它们一起来、一起进同一条消息，摊平成两个参数只会让
/// 调用点长到要靠数位置来读（clippy 也会在 8 个参数上叫）。
#[derive(Clone, Default)]
pub struct TurnInput {
    pub text: String,
    /// 附的图。没附就是空的。
    pub images: Vec<ImageInput>,
    /// 用户在输入框里选中的文件引用（界面上的那些块）。
    ///
    /// 和正文里手打的 `@路径` 是两条路、同一个去处：界面选中的不该
    /// 在正文里留下 `@xxx` 字样（那是实现细节漏给用户看），所以它们
    /// 单独走这个字段。两边合并后去重。
    pub refs: Vec<String>,
    /// UserPromptSubmit hook 附加的上下文段落，包成 system-reminder
    /// 跟在这条消息里（模型可见，界面不当用户的话显示）。
    pub extra_context: Vec<String>,
    /// 这条消息是界面上哪个按钮发的（「构建」/「并行构建」）。提醒文本
    /// 由 [`crate::prompt::nudge_reminder`] 生成，附在正文之后。
    pub nudge: Option<riot_protocol::Nudge>,
    /// 这条消息是定时任务到点发的。提醒文本由
    /// [`crate::prompt::scheduled_wake_reminder`] 生成，附在正文之后。
    pub scheduled: Option<riot_protocol::ScheduledWake>,
}

/// 会话的事件出口。
///
/// `[约束]` 轮子持有这个中转，**不能**持有某一个具体的 `Channel`。
/// 前端每订阅一次就换一个 channel（切走再切回、开发模式下 StrictMode
/// 的双挂载），而一轮可能横跨好几次订阅。抓着开轮那一刻的 channel 不放
/// 的话，用户切回来之后看到的是一个永远停在原地的界面：轮子还在跑、
/// 事件全发给了一个没人听的旧 channel，连结束都收不到。
///
/// std Mutex 而不是 tokio：锁里只有一次 clone，没有 await。
/// 会话事件的出口抽象。
///
/// 内核通过它把 [`AgentEvent`] 推出去,不关心接收端是宿主的 tauri
/// `Channel`(阶段 A 内嵌)还是 stdout 上的 RPC 通知(阶段 B 拆进程)。
/// `[约束]` 定义在内核侧且**不依赖 tauri** —— 这是内核能脱离宿主编译、
/// 进而作为独立进程运行的前提(见 ARCHITECTURE.md §2.2)。
pub trait EventSink: Send + Sync {
    fn send(&self, event: AgentEvent) -> Result<(), SinkClosed>;
}

#[derive(Clone, Default)]
pub struct SessionSink(Arc<std::sync::Mutex<Option<Arc<dyn EventSink>>>>);

impl SessionSink {
    /// 换上前端最新的那个 channel。
    pub fn attach(&self, ch: Arc<dyn EventSink>) {
        *self.0.lock().expect("事件出口锁不该中毒") = Some(ch);
    }

    /// 发一个事件。`Err` = 这个会话此刻没有出口（前端从没订阅过，
    /// 或者 channel 已经废了）。
    pub fn send(&self, ev: AgentEvent) -> Result<(), SinkClosed> {
        let g = self.0.lock().expect("事件出口锁不该中毒");
        match g.as_ref() {
            Some(ch) => ch.send(ev),
            None => Err(SinkClosed),
        }
    }
}

/// 事件发不出去：界面那头没了。调用方据此中止本轮 —— 没人听的时候
/// 继续跑只是白烧额度。
#[derive(Debug)]
pub struct SinkClosed;

/// 会话拒绝了一次操作（重新生成、编辑、压缩、分叉……）。
///
/// 三类，对应宿主要分支的三种情形：`Busy` 是"有轮在跑"，前端据此决定
/// 排队还是提示；`Invalid` 是参数说不通（空文本、消息不在、不是能这么
/// 操作的消息），改了再来；`Internal` 是内核自己没做成（压缩失败、panic）。
/// 文案一律走词典键（见 [`riot_protocol::text`]），这里没有任何语言的话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    Busy,
    Invalid(UiError),
    Internal(UiError),
}

impl SessionError {
    pub fn code(&self) -> RpcErrorCode {
        match self {
            SessionError::Busy => RpcErrorCode::TurnInProgress,
            SessionError::Invalid(_) => RpcErrorCode::InvalidParams,
            SessionError::Internal(_) => RpcErrorCode::Internal,
        }
    }

    pub fn ui_error(&self) -> UiError {
        match self {
            SessionError::Busy => ui_error!("kernel.turn.busy"),
            SessionError::Invalid(e) | SessionError::Internal(e) => e.clone(),
        }
    }

    fn invalid(e: UiError) -> Self {
        SessionError::Invalid(e)
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.ui_error())
    }
}

impl std::error::Error for SessionError {}

impl From<SessionError> for RpcError {
    fn from(e: SessionError) -> Self {
        RpcError::new(e.code(), e.ui_error())
    }
}

/// [`Session::fork_into`] 的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Forked {
    /// 实际的分叉点：新会话历史的最后一条。
    pub end: String,
    /// 进 worktree 时文件落到分叉点的结果。
    pub files: Option<riot_protocol::ForkFiles>,
}

/// 排队中的一条待注入消息。
struct QueuedEntry {
    /// 条目 id，同时也是构建好的消息的 MessageId —— 前端靠它把
    /// "排队面板里的条目"和"注入后回流的消息"对上。
    id: String,
    kind: QueuedKind,
    msg: Message,
}

/// 条目的来源。决定它**什么时候**注入、排队面板看不看得见、轮次半路
/// 收场时怎么处置 —— 三件事都不一样，所以这里是三个变体而不是一个
/// `Option<TurnInput>`。
enum QueuedKind {
    /// 用户在跑轮中发的消息。等当前任务**完全跑完**才注入（Cursor 语义，
    /// 见 riot_core 的收尾 drain）；面板上可见、可撤回编辑。
    ///
    /// 带着原始输入而不只是构建好的消息：注入用后者（转述等慢活已完成），
    /// 撤回编辑用前者 —— 从消息反推输入会把图片还原成转述文字。
    Interjection(TurnInput),
    /// 后台子 agent 的完成通知（见 [`Session::deliver_task_notice`]）。
    /// 工具轮边界就注入；面板看不见、删不到。轮被中断时攒进
    /// `pending_notices` 等下一轮。
    TaskNotice,
    /// 界面按钮的带外提醒（转到后台 / 并行构建，见 [`Session::nudge`]）。
    /// 同样工具轮边界注入 —— 它是对正在进行的工作说话，等整轮跑完就
    /// 没有意义了。同理，轮被中断时直接作废，不留到下一轮。
    Nudge,
}

impl QueuedKind {
    /// 用户插话（面板可见、收尾才注入）还是带外消息（工具轮边界注入）。
    fn is_interjection(&self) -> bool {
        matches!(self, Self::Interjection(_))
    }
}

/// 给前端排队面板的一条摘要。形状在 protocol(跨进程走 queue.list)。
pub use riot_protocol::QueuedSummary;

/// 跑轮中插话的宿主队列（内核 [`riot_core::state::InputQueue`] 的实现）。
///
/// 消息在**入队时**就构建完毕 —— 图片转述是要调 LLM 的慢活，不能拖到
/// 内核的同步 drain 里做。std Mutex 而不是 tokio：drain 是同步契约，
/// 锁内只有 Vec 操作。
#[derive(Default)]
pub struct HostInputQueue(std::sync::Mutex<Vec<QueuedEntry>>);

impl HostInputQueue {
    fn push(&self, entry: QueuedEntry) {
        self.0.lock().expect("插话队列锁不该中毒").push(entry);
    }

    fn take_all(&self) -> Vec<QueuedEntry> {
        std::mem::take(&mut *self.0.lock().expect("插话队列锁不该中毒"))
    }

    /// 取走带外条目（通知、按钮提醒），用户插话留在队列里等收尾。
    fn take_out_of_band(&self) -> Vec<QueuedEntry> {
        let mut g = self.0.lock().expect("插话队列锁不该中毒");
        let (out, keep) = std::mem::take(&mut *g)
            .into_iter()
            .partition(|e| !e.kind.is_interjection());
        *g = keep;
        out
    }

    fn snapshot(&self) -> Vec<QueuedSummary> {
        self.0
            .lock()
            .expect("插话队列锁不该中毒")
            .iter()
            .filter_map(|e| {
                let QueuedKind::Interjection(input) = &e.kind else {
                    return None;
                };
                Some(QueuedSummary {
                    id: e.id.clone(),
                    text: input.text.clone(),
                    images: input.images.len(),
                    refs: input.refs.clone(),
                })
            })
            .collect()
    }

    /// 只删用户插话。带外条目前端看不见，也删不到 —— 它们的去处由内核定。
    fn remove(&self, id: &str) -> bool {
        let mut g = self.0.lock().expect("插话队列锁不该中毒");
        let before = g.len();
        g.retain(|e| !(e.id == id && e.kind.is_interjection()));
        g.len() < before
    }

    fn take(&self, id: &str) -> Option<TurnInput> {
        let mut g = self.0.lock().expect("插话队列锁不该中毒");
        let at = g
            .iter()
            .position(|e| e.id == id && e.kind.is_interjection())?;
        match g.remove(at).kind {
            QueuedKind::Interjection(input) => Some(input),
            _ => None,
        }
    }
}

impl riot_core::state::InputQueue for HostInputQueue {
    fn drain(&self) -> Vec<Message> {
        self.take_all().into_iter().map(|e| e.msg).collect()
    }

    fn drain_out_of_band(&self) -> Vec<Message> {
        self.take_out_of_band().into_iter().map(|e| e.msg).collect()
    }
}

/// 本轮要用的宿主能力。
///
/// `[约束]` 每轮现装，不缓存在会话上。用户中途打开搜索或改覆盖地址、给服务方
/// 勾上「支持图片」、换掉视觉兼容模型 —— 下一轮就该生效，而不是要重启。
///
/// 打成一包而不是各自当参数:它们的生命周期和取值时机完全一样，而摊平之后
/// `run_turn` 的参数列表长到要靠数位置来读。
///
/// `Clone` 是给后台子 agent 的唤醒轮用的（见 [`LastTurn`]）：那一轮不是
/// 宿主发起的，没人现装能力，只能沿用上一轮那份。
#[derive(Clone)]
pub struct TurnCapabilities {
    pub web: Arc<dyn riot_protocol::web::WebAccess>,
    pub vision: Arc<dyn riot_protocol::vision::VisionAccess>,
    /// 只读侦察档的便宜模型。None = 没配，子 agent 全跟主模型。
    pub subagent_cheap: Option<crate::subagent::CheapModel>,
    /// 「自动」档的判危分类器。每轮现装 —— 换了便宜档模型下一轮生效。
    pub classifier: Arc<dyn riot_protocol::permission::SafetyClassifier>,
    /// 本轮追加的外部工具（MCP、Skill）。每轮现装，和 web/vision 同一条
    /// 规矩：配置或 SKILL.md 中途改了，下一轮生效。
    pub extra_tools: Vec<Arc<dyn Tool>>,
}

/// 一轮的数值上限，每轮从配置现取。
///
/// 打成一包而不是各自当参数，理由和 [`TurnCapabilities`] 一样:取值时机相同，
/// 而且两个字段都是 `u32` —— 摊成位置参数一旦顺序写反，编译器一声不吭，
/// 表现是"超时和轮数对调了"这种极难查的 bug。
#[derive(Clone)]
pub struct TurnLimits {
    /// 权限弹窗等多久算超时（秒）。见 [`ASK_TIMEOUT_RANGE`]。
    pub ask_timeout_secs: u32,
    /// 单轮最多自主往返多少步。见 [`MAX_TURNS_RANGE`]。
    pub max_turns: u32,
    /// 历史超过这个 token 数就在开工前做 LLM 总结压缩。
    /// 见 [`crate::config::default_compact_threshold_tokens`]。
    pub compact_threshold_tokens: u32,
    /// 命令的 OS 级隔离强度。每轮现取 —— 用户在设置里改完，下一轮生效。
    pub sandbox: crate::config::SandboxMode,
    /// 沙箱内额外可读的路径（手填的 allowRead），随隔离强度一起每轮现取。
    pub sandbox_allow_read: Vec<String>,
}

/// 会话缓存住的沙箱：激活它的策略 + 激活结果。
///
/// 带着策略一起存，是为了能判断"用户是不是换了档" —— 只按
/// `Option::is_some` 判断的话，用户在设置里从 `WorkspaceWrite` 切到
/// `Off`，这个会话会一直用着上一档的边界，直到重启。
struct CachedSandbox {
    policy: riot_runtime::SandboxPolicy,
    active: Arc<riot_runtime::ActiveSandbox>,
}

/// 本轮工具装配的产物：注册表、prompt 上下文、延迟加载池。
///
/// 三者由 run_inner 的同一段装配逻辑产出、时机相同，捆在一起传 ——
/// 摊平的话 build_scheduler 的参数列表长到要靠数位置来读
/// （clippy 也在第 8 个参数上叫）。
struct ToolAssembly {
    registry: Arc<Registry>,
    prompt_ctx: PromptContext,
    /// 延迟加载池。None = 本轮不启用（候选不足阈值）。
    deferred: Option<Arc<riot_tools::tools::tool_search::DeferredPool>>,
}

/// 一轮怎么开始。
///
/// 三种起点三种历史处理：用户输入要经过图片转述、`@` 展开、记忆注入才成为
/// 消息；重新生成时历史已经以提问结尾、什么都不追加；后台子 agent 的完成
/// 通知是内核合成好的消息，直接追加（见 [`Session::deliver_task_notice`]）。
pub enum TurnStart {
    User(TurnInput),
    Regenerate,
    Notices(Vec<Message>),
    /// 续跑：上一轮停在等用户决定，答案收齐了（见 riot_protocol::suspend）。
    /// 历史什么都不追加，主循环先把挂起的那批调用跑完。
    Resume,
}

/// 上一轮用的模型端点、能力、上限。
///
/// 存它是为了**没有宿主参与**也能开一轮：后台子 agent 跑完时父会话可能空闲，
/// 通知要唤起新的一轮，而每轮的配置本来由宿主在 turn.submit 里现给。这里
/// 沿用上一轮那份 —— 唤醒轮是同一场对话的延续，用同一个模型是对的（Cursor
/// 续接子 agent 也忽略新模型、沿用旧的）。会话自己的活设置（模式、venv、
/// 追加提示词、思考策略）不在这里面，run_inner 从会话上现读，用户中途改
/// 的照常生效。
#[derive(Clone)]
struct LastTurn {
    model: riot_protocol::ModelEndpoint,
    caps: TurnCapabilities,
    limits: TurnLimits,
}

/// 一轮**由后台任务通知唤起**的轮次的材料：要送进去的通知、沿用的上一轮
/// 配置、已经占住 `running` 的令牌。两条路会造它 —— 通知到达时会话正好
/// 空闲（[`Session::deliver_task_notice`]），以及轮次收场时发现通知刚好
/// 排进了再没人取的队列（[`Session::settle_turn`]）。
struct Wake {
    notices: Vec<Message>,
    last: LastTurn,
    cancel: CancellationToken,
}

/// 轮中重载 MCP 后新连上的工具清单（`ReloadConfig` 填，轮末取走）。
///
/// 工具清单在开轮时定死（前缀缓存、注册表都靠它稳定），轮中新连上的
/// MCP 工具这一轮调不到。与其让模型干等用户再发一句，不如这一轮收尾后
/// 用新清单就地唤起下一轮（见 [`Session::settle_turn`]）。存的是重载后
/// hub 的**完整** MCP 工具清单，唤醒轮拿它整体替换上一轮的 MCP 部分。
pub type McpRefresh = Arc<std::sync::Mutex<Option<Vec<Arc<dyn Tool>>>>>;

/// 一个会话在磁盘上的落点：transcript 通道 + 工件目录。
///
/// `store` 负责读（水合、索引重建），`log` 负责追加。分开是因为读是一次性的
/// 全量重放，写是贯穿会话生命周期的流 —— 两者的生命周期和并发语义都不同。
///
/// `artifacts_root` 是工件（截图、过大工具结果）的根目录，会话在
/// 它下面开自己的子目录（见 [`Session::artifacts_dir`]）。由宿主/manager 按
/// [`crate::config::artifacts_root`] 算好传进来，Session 自己不碰配置路径 ——
/// 于是没有持久化通道的会话（单元测试）也就没有任何路径能通到用户真实的
/// 配置目录。
pub struct SessionPersist {
    pub store: Arc<riot_store::Transcripts>,
    pub log: riot_store::SessionLog,
    pub artifacts_root: std::path::PathBuf,
}

/// 宿主在建好会话之后装进来的能力。各装一次；没装上的那样由对应的工具
/// 明说用不了（或者这一块不感知），轮次照常跑。
#[derive(Default)]
struct HostLinks {
    /// 这个会话的浏览器。惰性启动 —— 大多数会话不碰它，不该为它们
    /// 付六个进程几百 MB 的常驻代价。见 browser::access。
    ///
    /// 每个会话一个独立 profile:同一个数据目录不能有两个 Chromium 实例，
    /// 共用的话第二个会话一用浏览器就报"不可用"。
    ///
    /// 存具体类型而不是 `dyn BrowserAccess`:面板要用的 screencast 和输入
    /// 转发是**界面**的需求，不该塞进给工具用的那个 trait。两者的读者
    /// 不同，混在一起会让工具层看到一堆它永远不该调的方法。
    /// `None` = 没打包浏览器。
    browser: std::sync::OnceLock<Arc<dyn riot_protocol::browser::BrowserAccess>>,
    /// 模型这一侧的终端面板。宿主创建会话后挂上（见 [`Self::attach_terminal`]）。
    ///
    /// 没挂上时是 `NoTerminal` —— 忘了装配的表现是工具明说"用不了"，
    /// 不是悄悄退回那条会把服务杀掉的老路。（"模型起过哪些服务"记在宿主
    /// 的 Terminals 注册表条目上，不在这条代理里 —— docs/ENV_DESIGN.md §6。）
    terminal: std::sync::OnceLock<Arc<dyn riot_protocol::terminal::TerminalAccess>>,
    /// 环境探针（docs/ENV_DESIGN.md）。宿主创建会话后挂上；没挂上就是
    /// "没有感知"，轮次照常跑。
    env: std::sync::OnceLock<Arc<dyn riot_protocol::env::EnvProbe>>,
    /// 定时任务调度器（宿主能力）。宿主创建会话后挂上远程代理；
    /// 没挂上时 Schedule 工具用 `NoSchedule` 明说用不了。
    schedule: std::sync::OnceLock<Arc<dyn riot_protocol::schedule::ScheduleAccess>>,
    /// 会话摘录写入器（见 [`crate::digest`]）。宿主创建/恢复会话后挂上；
    /// 没挂就是不写（单元测试）。
    digests: std::sync::OnceLock<Arc<crate::digest::DigestWriter>>,
}

/// 会话标题的两个来源。读的时候手动的优先（见 [`Session::title`]）。
#[derive(Debug, Default)]
struct Titles {
    /// 用户手动改过的标题。None 时回退到自动标题。
    custom: Option<String>,
    /// 自动标题：第一句用户输入的截断，或者模型按那句话起的名字。
    ///
    /// 缓存而不是每次从历史推导 —— 历史是惰性水合的，启动画侧边栏时它还
    /// 没加载，从历史推导的结果是恢复的会话全部显示成"无标题"。
    auto: Option<String>,
}

/// 环境感知（docs/ENV_DESIGN.md）记着的、模型已经看过的东西。历史被改写
/// 时一起重置（见 [`Session::forget_injected`]）。
#[derive(Debug, Default)]
struct EnvMemory {
    /// 上次注入的环境快照渲染文本 —— 差分判定的指纹。None = 模型手上
    /// 没有可信快照（新会话 / 压缩后 / 采样断供已宣告作废），下一轮发全量。
    /// 重启水合时从 transcript 恢复（见 [`Session::hydrate`]）—— 从 None 起步
    /// 的话，环境恰好变空会命中"首轮安静跳过"，历史里的旧快照就被
    /// 「没有新快照 = 没变」的契约反向背书成现状。
    seen: Option<String>,
    /// 上次宣告过的上下文用量档位（0/50/70/85）。只升不降，压缩时归零。
    band: u32,
}

/// 多任务模式的状态。转换都在一把锁里做：宿主每轮现设开关，本轮读提醒
/// 时要翻状态，两边可能同时发生。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Multitask {
    Off,
    /// 刚关掉，下一轮要说一声"恢复正常"。只说一次。
    ExitPending,
    /// 开着。`announced` = 完整准则已经在历史里了，之后每轮只注短提醒；
    /// 历史被动过（压缩、回退、撤回）就清掉，下一轮重注完整版。
    On { announced: bool },
}

pub struct Session {
    pub id: SessionId,
    pub cwd: std::path::PathBuf,
    /// 宿主装进来的能力（见 [`HostLinks`]）。
    links: HostLinks,
    history: Mutex<Vec<Message>>,
    /// 当前这一轮的取消令牌。没有正在跑的轮次时是 None。
    running: Mutex<Option<CancellationToken>>,
    /// 本轮的取消是**用户按的停止**，不是关会话/退应用顺手带走的。
    ///
    /// 两者的收场不一样：用户按停止而模型还没开口时，那句话要退回输入框
    /// （见 [`AgentEvent::PromptWithdrawn`]）；关应用则什么都不该动 ——
    /// 用户下次打开必须还看得见自己发过什么。每轮起跑时清零。
    stopped_by_user: AtomicBool,
    /// 这次内核运行里跑过至少一轮（见 [`Self::talked`]）。
    talked: AtomicBool,
    /// 跑轮中用户插话的队列。入队与否的判定必须在 `running` 锁下做
    /// （见 [`Self::try_enqueue`]），否则消息会卡在一个没人 drain 的队列里。
    queue: Arc<HostInputQueue>,
    /// 事件出口。前端每次订阅都会换掉里面的 channel，跑着的轮子跟着换。
    sink: SessionSink,
    pending_asks: Arc<PendingAsks>,
    /// 回合停在等用户决定时的挂起记录和已收到的答案（见
    /// riot_protocol::suspend）。落盘，重启后从 transcript 重建（见
    /// [`Self::hydrate`]）。
    suspended: Mutex<riot_protocol::suspend::SuspendState>,
    /// 进行中的半截流（见 [`LiveStream`]）。随 session.resume 快照回给界面。
    live_stream: Mutex<LiveStream>,
    /// 各轮改动算过的行数（见 [`crate::checkpoint::StatMemo`]）。
    turn_stats: Arc<crate::checkpoint::StatMemo>,
    /// 会话级 Python 虚拟环境（venv 根目录）。
    ///
    /// 设置后，工具子进程带上 `VIRTUAL_ENV` 且 `<venv>/bin` 排在 PATH
    /// 最前 —— Bash 里的 python / pip 直接落在这个环境里，不需要
    /// `source activate`。下一轮生效。
    python_venv: Mutex<Option<String>>,
    /// 本轮生效的插件（宿主每轮随 TurnConfig 传）。目录内容在开轮时现读。
    plugins: Mutex<Vec<riot_protocol::PluginRef>>,
    /// 用户为这个会话追加的系统提示词。
    ///
    /// **追加**在内置提示词之后，不替换它 —— 内置提示词里有工作目录和
    /// 安全准则，替换掉的代价是模型连 cwd 都不知道。下一轮生效。
    system_prompt_extra: Mutex<Option<String>>,
    /// 会话级思考策略。默认不干预；下一轮生效。
    thinking_override: Mutex<riot_protocol::ThinkingPolicy>,
    /// 会话内累积的权限规则（用户点了"总是允许"）。
    ///
    /// `Arc` 是刻意的：HostGate 持有同一份，规则在**同一轮内**立即生效。
    /// 拿快照的话，用户点了"总是允许 npm run *"，十秒后模型跑
    /// `npm run build` 还会弹窗 —— 用户会认为按钮坏了。
    rules: Arc<Mutex<Vec<PermissionRule>>>,
    /// 权限档（动手之前问不问）。从不是 `Plan` —— 规划是另一个维度，见下面的
    /// `planning`。`Arc` 的理由和 `rules` 完全一样：用户在轮次中间换了档，
    /// 同一轮的下一个工具调用就要按新档判定 —— 快照做不到这一点。
    mode: Arc<Mutex<PermissionMode>>,
    /// 在不在规划模式（工作方式）。和权限档各管各的：规划管"能不能动手"，
    /// 权限档管"问不问"，进出规划不动权限档。`Arc` 的理由同上 —— 用户在
    /// SwitchMode 的卡片上点「切换」是在**轮次中间**。
    planning: Arc<Mutex<bool>>,
    /// 上一轮**结束时**的模式（对照 Cursor 的 `prevTurnMode`）。规划模式的
    /// 提醒据此换版：上一轮就在规划、计划也在，这一轮讲"改计划还是执行"；
    /// 否则讲"怎么调研、怎么提交"。取轮末而不是轮首：模型在轮中经
    /// SwitchMode 切进规划并交了计划，下一轮就该按迭代处理。None = 还没跑过
    /// 一轮（含重启后 —— 不持久化，代价是重启后接着规划的第一轮拿到的是
    /// 新规划那版提醒，附上的计划内容会把它拉回来）。
    prev_turn_mode: Mutex<Option<PermissionMode>>,
    /// 已激活的 OS 沙箱，跨轮复用。见 [`Self::active_sandbox`]。
    sandbox: Mutex<Option<CachedSandbox>>,
    /// 会话标题（见 [`Titles`]）。
    titles: Mutex<Titles>,
    /// 持久化通道。None = 不落盘（部分单元测试）。
    persist: Option<SessionPersist>,
    /// 延迟加载工具的"已发现"集合（见 riot-tools 的 tool_search）。
    ///
    /// 会话级而不是轮级：模型这一轮用 ToolSearch 加载过的工具，下一轮
    /// 不该要求它再加载一遍 —— 每轮的池共享这一份集合。
    /// 不单独落盘，水合时从历史里认回来（`tool_search::loaded_in_history`）。
    /// 不能指望模型重启后自己再查一次：历史里写着"已加载"，它会信。
    discovered_tools: Arc<std::sync::RwLock<std::collections::HashSet<String>>>,
    /// 历史只从磁盘加载一次。用 OnceCell 而不是 bool：两个入口
    /// （切回会话拉历史、发消息开轮）可能并发首次触发，加载必须恰好一次，
    /// 否则后完成的那次会把先完成的覆盖掉。
    hydrated: tokio::sync::OnceCell<()>,
    file_state: Arc<MemoryFileState>,
    ids: Arc<NanoIdGenerator>,
    /// 此刻是否在压缩。不落盘 —— 和 `running` 一样是活状态，切回会话时
    /// 跟历史一起回给前端，否则三个点还在、"正在压缩上下文"几个字没了。
    compacting: AtomicBool,
    /// 压缩边界之前的消息，只给界面画。模型看的是 `history`（活的那截）。
    ui_archive: Mutex<Vec<Message>>,
    /// 后台预压缩的产物（见 [`Self::spawn_precompact`]）。不落盘、不占
    /// `running`：它只是"提前算好的一份总结"，换不换入由下一轮开工时按
    /// 指纹决定。
    precompact: Mutex<Option<Precompact>>,
    /// 这一轮还没成形的用户消息，只给界面看：不进 `history`、不落盘。
    ///
    /// 用户消息要等主动压缩、图片转述、`@` 展开全跑完才定稿，前两样都是
    /// 模型调用，慢的时候十几秒起步。而 `running` 在这之前就置位了 ——
    /// 这段时间里切走再切回来，前端靠 [`Self::history`] 重建界面，看到的
    /// 是一个转圈的"正在生成"和一片空白，自己刚发出去的话不见了（真实
    /// 反馈）。和 `live_stream` 同一个路子：还没进历史但界面得看得见的
    /// 东西，挂在会话上随快照一起回去。
    pending_user: Mutex<Option<Message>>,
    /// 环境感知这边记着的、模型已经看过的东西（见 [`EnvMemory`]）。
    env_memory: Mutex<EnvMemory>,
    /// 子 agent 登记表（后台任务面板、续接的历史）。见 [`crate::tasks`]。
    tasks: Arc<crate::tasks::BackgroundTasks>,
    /// 上一轮的配置，唤醒轮沿用。见 [`LastTurn`]。
    last_turn: Mutex<Option<LastTurn>>,
    /// 轮中重载出的新 MCP 工具，轮末据此唤起续轮。见 [`McpRefresh`]。
    mcp_refresh: McpRefresh,
    /// 本轮的分叉种子。见 [`ForkSeed`]。
    fork_seed: Mutex<Option<ForkSeed>>,
    /// 这个会话是分叉出来的、分叉之后还没说过话：下一轮开工时提醒模型
    /// 它现在是另一个会话（见 [`Self::fork_note`]）。水合时从 transcript
    /// 认出来，用掉就清。std Mutex：锁内只有 take。
    fork_note_pending: std::sync::Mutex<Option<riot_store::ForkOrigin>>,
    /// 还没送进历史的完成通知：到达时会话还没跑过任何一轮（没有配置可
    /// 沿用），或者上一轮被中断、通知卡在队列里没到安全点。下一轮开工时
    /// 一并注入。std Mutex：锁内只有 Vec 操作。
    pending_notices: std::sync::Mutex<Vec<Message>>,
    /// 会话正在关闭（删会话 / 退应用）。此后到达的通知丢弃 —— 否则后台
    /// 子 agent 收尾时会往一个正在被删的 transcript 里写、唤起一轮没人看的
    /// 对话。
    closing: AtomicBool,
    /// 多任务模式（见 `prompt::multitask_reminder`）。宿主是权威，每轮现设。
    multitask: std::sync::Mutex<Multitask>,
    /// 收尾卡片（NextStep 工具）开不开。宿主是权威，每轮现设（设置里的开关）。
    next_step: AtomicBool,
    /// 会话创建时刻，水合时从 transcript 首行拿到。0 = 还不知道
    /// （没水合过 / 没有持久化通道），摘录头部退回 log 的元数据。
    created_at_ms: std::sync::atomic::AtomicU64,
    /// 测试替身：设了就不按端点建 provider，整轮装配照真的跑。只在测试里
    /// 存在 —— 要验"两轮之间请求的前缀不变"，就得让真实的装配跑起来。
    #[cfg(test)]
    test_provider: std::sync::OnceLock<Arc<dyn Provider>>,
}

// 应用标记和标题截断是宿主、内核、前端共用的正文约定，定义在协议层。
pub use riot_protocol::app_mark::{map_app_marks, title_excerpt};

/// 进行中的半截流：正在流式生成、还没落成完整消息的正文和思考。
///
/// 历史只收完整消息（见模块文档），流式增量不进 transcript —— 于是
/// 「切走再切回」的界面从历史里恢复不出正在生成的这一段：思考块的字数
/// 从 0 重数、正文缺头，直到消息完成才自愈。这份缓冲随 session.resume
/// 快照整体带回，界面拿它接着显示。
#[derive(Default)]
pub struct LiveStream {
    pub text: String,
    pub thinking: String,
}

/// 把一条事件折进半截流缓冲。
///
/// 清空点和前端 applyMessage 一致：助手消息完成（整段内容已经在消息里，
/// 缓冲的使命结束）和轮子结束。工具增量刻意不进这里 —— 完整参数在
/// Message 里，卡片摘要缺一小会儿会在消息到达时自愈，为它再攒一份
/// 每个 tool_use_id 的 JSON 不值。
fn fold_live(live: &mut LiveStream, ev: &AgentEvent) {
    match ev {
        AgentEvent::Delta(StreamDelta::Text { text, .. }) => live.text.push_str(text),
        AgentEvent::Delta(StreamDelta::Thinking { text, .. }) => live.thinking.push_str(text),
        AgentEvent::Message(Message::Assistant { .. }) | AgentEvent::Done { .. } => {
            live.text.clear();
            live.thinking.clear();
        }
        // 流断了重发：上一次尝试的半截作废。不清的话轮末「半截话定稿」
        // 会把两次尝试拼成一段落盘。
        AgentEvent::RequestStart {
            after: Some(riot_protocol::event::Transition::StreamRetry),
            ..
        } => {
            live.text.clear();
            live.thinking.clear();
        }
        _ => {}
    }
}

/// 真正的用户提示。定义挪去了 [`Message::is_user_prompt`]（上下文删除
/// 按轮成对删，轮边界必须和这里同一个判定），这里留一个薄委托。
fn is_user_prompt(m: &Message) -> bool {
    m.is_user_prompt()
}

/// Skill 工具的名字。技能清单写在它的描述里，明细把它单列成「技能」。
const SKILL_TOOL: &str = "Skill";

impl Session {
    /// 给工具用的浏览器能力。没打包时是 `NoBrowser`，工具会明说用不了。
    fn browser(&self) -> Arc<dyn riot_protocol::browser::BrowserAccess> {
        self.links.browser
            .get()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::new(riot_protocol::browser::NoBrowser))
    }

    /// 给面板用的浏览器。`None` = 这个构建没带浏览器。
    pub fn attach_browser(&self, browser: Arc<dyn riot_protocol::browser::BrowserAccess>) {
        let _ = self.links.browser.set(browser);
    }

    /// 子 agent 登记表：会持久化的会话跟着落盘（`subagents/<会话>/`），
    /// 重启后能装回来；没有持久化通道（测试）就只在内存里。
    fn tasks_for(
        id: &SessionId,
        persist: Option<&SessionPersist>,
        sink: &SessionSink,
    ) -> Arc<crate::tasks::BackgroundTasks> {
        Arc::new(match persist {
            Some(p) => crate::tasks::BackgroundTasks::persisted(
                sink.clone(),
                Arc::new(p.store.subagents_of(id)),
            ),
            None => crate::tasks::BackgroundTasks::new(sink.clone()),
        })
    }

    pub fn new(id: SessionId, cwd: std::path::PathBuf, persist: Option<SessionPersist>) -> Self {
        let sink = SessionSink::default();
        let tasks = Self::tasks_for(&id, persist.as_ref(), &sink);
        Self {
            id,
            cwd,
            history: Mutex::new(Vec::new()),
            running: Mutex::new(None),
            stopped_by_user: AtomicBool::new(false),
            talked: AtomicBool::new(false),
            queue: Arc::new(HostInputQueue::default()),
            tasks,
            sink,
            pending_asks: Arc::new(PendingAsks::default()),
            suspended: Mutex::new(Default::default()),
            live_stream: Mutex::new(LiveStream::default()),
            turn_stats: Arc::default(),
            python_venv: Mutex::new(None),
            plugins: Mutex::new(Vec::new()),
            system_prompt_extra: Mutex::new(None),
            thinking_override: Mutex::new(riot_protocol::ThinkingPolicy::default()),
            rules: Arc::new(Mutex::new(Vec::new())),
            mode: Arc::new(Mutex::new(PermissionMode::Default)),
            planning: Arc::new(Mutex::new(false)),
            prev_turn_mode: Mutex::new(None),
            sandbox: Mutex::new(None),
            titles: Mutex::new(Titles::default()),
            links: HostLinks::default(),
            persist,
            discovered_tools: Arc::new(std::sync::RwLock::new(std::collections::HashSet::new())),
            hydrated: tokio::sync::OnceCell::new(),
            file_state: MemoryFileState::shared(),
            ids: Arc::new(NanoIdGenerator),
            compacting: AtomicBool::new(false),
            ui_archive: Mutex::new(Vec::new()),
            precompact: Mutex::new(None),
            pending_user: Mutex::new(None),
            env_memory: Mutex::new(EnvMemory::default()),
            last_turn: Mutex::new(None),
            mcp_refresh: Arc::default(),
            fork_seed: Mutex::new(None),
            fork_note_pending: std::sync::Mutex::new(None),
            pending_notices: std::sync::Mutex::new(Vec::new()),
            closing: AtomicBool::new(false),
            multitask: std::sync::Mutex::new(Multitask::Off),
            next_step: AtomicBool::new(true),
            created_at_ms: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            test_provider: std::sync::OnceLock::new(),
        }
    }

    /// 挂上定时任务调度器。宿主创建/恢复会话之后调一次。
    pub fn attach_schedule(&self, access: Arc<dyn riot_protocol::schedule::ScheduleAccess>) {
        let _ = self.links.schedule.set(access);
    }

    /// 这一轮装配给 Schedule 工具的调度能力。
    fn schedule_access(&self) -> Arc<dyn riot_protocol::schedule::ScheduleAccess> {
        self.links.schedule
            .get()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::new(riot_protocol::schedule::NoSchedule))
    }

    /// 挂上终端面板。宿主创建/恢复会话之后调一次。
    pub fn attach_terminal(&self, terminal: Arc<dyn riot_protocol::terminal::TerminalAccess>) {
        let _ = self.links.terminal.set(terminal);
    }

    /// 这一轮装配给工具的终端能力。
    fn terminal(&self) -> Arc<dyn riot_protocol::terminal::TerminalAccess> {
        self.links.terminal
            .get()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::new(riot_protocol::terminal::NoTerminal))
    }

    /// 挂上环境探针。宿主创建/恢复会话之后调一次。
    pub fn attach_env(&self, probe: Arc<dyn riot_protocol::env::EnvProbe>) {
        let _ = self.links.env.set(probe);
    }

    fn env_probe(&self) -> Arc<dyn riot_protocol::env::EnvProbe> {
        self.links.env
            .get()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::new(riot_protocol::env::NoEnvProbe))
    }

    pub fn pending_asks(&self) -> Arc<PendingAsks> {
        Arc::clone(&self.pending_asks)
    }

    /// 进行中的半截流快照：（正文, 思考）。空闲时两段都是空串。
    pub async fn live_stream(&self) -> (String, String) {
        let g = self.live_stream.lock().await;
        (g.text.clone(), g.thinking.clone())
    }

    /// 停掉一个后台子 agent（面板上的停止键）。false = 没有这个任务或它
    /// 已经结束。
    pub fn cancel_task(&self, agent_id: &riot_protocol::id::AgentId) -> bool {
        self.tasks.cancel(agent_id)
    }

    /// 后台任务快照，随 session.resume 回给界面。
    pub fn tasks_snapshot(&self) -> Vec<riot_protocol::task::BackgroundTaskView> {
        self.tasks.snapshot()
    }

    /// 历史快照。切回一个会话时前端用它重建对话流。
    ///
    /// 末尾可能多出一条还没定稿的用户消息（见 `pending_user`）——
    /// 界面要的是"用户发了什么"，不是"模型收到了什么"。
    pub async fn history(&self) -> Vec<Message> {
        self.hydrate().await;
        let mut out = self.history.lock().await.clone();
        if let Some(m) = self.pending_user.lock().await.clone() {
            out.push(m);
        }
        out
    }

    /// 挂上前端最新的事件出口。跑着的轮子会立刻改用它。
    pub fn attach_sink(&self, ch: Arc<dyn EventSink>) {
        self.sink.attach(ch);
    }

    /// 事件出口的句柄（轮子持有它，不持有具体 channel）。
    pub fn sink(&self) -> SessionSink {
        self.sink.clone()
    }

    /// 此刻有没有轮子在跑。
    ///
    /// 前端切回一个会话时要靠它决定显示停止键还是发送键 —— 界面状态
    /// 随组件卸载丢了，而轮子还在后台跑着。
    pub async fn is_running(&self) -> bool {
        self.running.lock().await.is_some()
    }

    /// 此刻是否在压缩上下文。切回会话时跟 `is_running` 一起回给前端。
    pub fn is_compacting(&self) -> bool {
        self.compacting.load(Ordering::Relaxed)
    }

    /// 压缩边界之前的消息，只给界面画分割线上面的记录。
    pub async fn ui_archive(&self) -> Vec<Message> {
        self.hydrate().await;
        self.ui_archive.lock().await.clone()
    }

    /// 这次内核运行里有没有跑过一轮。只是被点开看过历史的会话不算。
    pub fn talked(&self) -> bool {
        self.talked.load(Ordering::Relaxed)
    }

    /// 一个子 agent 的会话：视图 + 界面该看的消息 + 它派的子 agent。
    /// None = 不认识这个 id。
    ///
    /// 先水合：登记表随历史一起从盘上装回来（见 [`Self::restore_tasks`]），
    /// 重启后第一个动作就是点开某个子 agent 的话，不水合就是"不认识"。
    pub async fn task_history(&self, agent_id: &str) -> Option<crate::tasks::TaskHistory> {
        self.hydrate().await;
        self.tasks.history(agent_id).await
    }
}
