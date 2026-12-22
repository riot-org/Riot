//! 宿主 ↔ 内核的 JSON-RPC 协议。
//!
//! 传输是换行分隔的 JSON over stdio。阶段 A 内核以 library 形式内嵌，
//! 但所有调用仍然穿过这里定义的类型 —— 这样阶段 B 拆进程时
//! 只需要换一个 transport 实现。见 ARCHITECTURE.md §2.2

use crate::changes::{FileChange, GitChanges, RestorePreview, RestoreResult, TurnChanges};
use crate::event::AgentEvent;
use crate::fork::{ForkFiles, ForkPreview, ForkWorktree};
use crate::id::{RequestId, SessionId, TurnId};
use crate::message::Message;
use crate::permission::{PendingAsk, PermissionMode, PermissionResponse};
use crate::turn::{ModelEndpoint, QueuedSummary, TurnConfig, TurnInput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 设置页一次探测（`probe.*`）的结论。
///
/// 失败不走 [`RpcResponse::Error`]：失败原因是一句技术细节（英文，来自服务方
/// 或网络层），"连接正常 / 测试失败"那句由宿主按各自的词典键说。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// 通了。`detail` 是给用户看的一句佐证（模型回的话、搜到几条）。
    Ok { detail: String },
    /// `probe.list_models` 拉到的模型 id，已排序去重。
    Models { ids: Vec<String> },
    Failed { detail: String },
}

/// 一条只有文字的消息（`app.complete` 用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlainMessage {
    pub role: PlainRole,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlainRole {
    User,
    Assistant,
}

/// 宿主 → 内核。有返回值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum RpcRequest {
    #[serde(rename = "session.create")]
    SessionCreate { cwd: PathBuf, model: String },
    /// 恢复/查询一个会话:不在内存就从 transcript 水合,已在内存就直接回
    /// 快照。宿主切回会话时调,幂等。
    #[serde(rename = "session.resume")]
    SessionResume { session_id: SessionId, cwd: PathBuf },
    #[serde(rename = "session.list")]
    SessionList,
    #[serde(rename = "session.delete")]
    SessionDelete { session_id: SessionId },

    #[serde(rename = "turn.submit")]
    TurnSubmit {
        session_id: SessionId,
        /// 用户原始输入(text/images/refs)。图片转述、`@` 展开、hook 都在内核做。
        input: crate::turn::TurnInput,
        /// 本轮的完整配置:模型端点、联网/视觉、limits、mode、会话设置。
        /// Box 是因为它比其它变体大得多,不装箱会把整个 enum 撑大。
        config: Box<TurnConfig>,
    },
    /// 丢掉指定助手消息及其后的一切，从它前面那条用户消息再跑一轮。
    /// 不重复插入用户消息 —— 历史已经以那条提示结尾。
    #[serde(rename = "turn.regenerate")]
    TurnRegenerate {
        session_id: SessionId,
        /// 要点重新生成的助手消息 id（不是界面条目 id）。
        message_id: String,
        config: Box<TurnConfig>,
    },
    /// 编辑一条用户提问并从它重新开始（Cursor 编辑气泡后发送的同款语义）：
    /// 替换这条消息的文本（以及可选的图片），丢掉它之后的一切，再从它跑一轮。
    #[serde(rename = "turn.resend")]
    TurnResend {
        session_id: SessionId,
        /// 要改的用户消息 id。必须是活历史里的用户提问。
        message_id: String,
        /// 新文本。
        text: String,
        /// 新的图片清单。`None` = 图片原位保留（老宿主 / 只改字）；
        /// `Some` = 整表替换，空数组就是把图全删掉。`@` 引用不动。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        images: Option<Vec<crate::turn::ImageInput>>,
        config: Box<TurnConfig>,
    },
    /// 中断当前轮。应答 `Interrupted`。
    #[serde(rename = "turn.interrupt")]
    TurnInterrupt {
        session_id: SessionId,
        /// 用户插话时为 true —— UI 不显示"已中断"文案。
        interjection: bool,
    },
    /// 界面上的一个按钮（转到后台 / 并行构建）→ 一条塞给模型的带外提醒，
    /// 在当前轮的下一个安全点注入 —— **这一批工具结果就位时**，不等整轮
    /// 跑完（等了就等于按钮没生效）。没有轮在跑时回
    /// `Nudged { queued: false }` —— 这些按钮只对正在进行的工作有意义。
    #[serde(rename = "turn.nudge")]
    TurnNudge {
        session_id: SessionId,
        nudge: crate::turn::Nudge,
    },
    /// 排队面板:列出等待注入的插话。(跑轮中的新消息经 turn.submit 自动
    /// 入队,drain 时绝不插在 tool_use 和 tool_result 之间 —— INV-2。)
    #[serde(rename = "queue.list")]
    QueueList { session_id: SessionId },
    /// 删一条排队插话。
    #[serde(rename = "queue.remove")]
    QueueRemove {
        session_id: SessionId,
        entry_id: String,
    },
    /// 撤回一条排队插话,拿回原始输入放回输入框编辑。
    #[serde(rename = "queue.take")]
    QueueTake {
        session_id: SessionId,
        entry_id: String,
    },

    /// 停掉一个后台子 agent（面板上的停止键）。只停它，不碰前台轮次。
    /// 已经结束的任务停不到，返回 `Removed { removed: false }`。
    #[serde(rename = "task.cancel")]
    TaskCancel {
        session_id: SessionId,
        agent_id: crate::id::AgentId,
    },
    /// 一个子 agent 的会话：它的视图 + 到此刻为止的消息（跑着的也能看，
    /// 界面据此画只读的子 agent 会话）。不认识的 id 回 `task: None`。
    #[serde(rename = "task.history")]
    TaskHistory {
        session_id: SessionId,
        agent_id: crate::id::AgentId,
    },

    /// 上下文编辑：把一条历史消息的文本段替换成新文本。
    ///
    /// 文本总是换。思考、工具调用/结果、`@` 引用原位保留（见
    /// `Message::edit_text`）。图片见 `images`。只对活历史生效；空闲时才能做。
    #[serde(rename = "history.edit")]
    HistoryEdit {
        session_id: SessionId,
        /// 内核消息 id（不是界面条目 id）。
        message_id: String,
        text: String,
        /// 用户提问的新图片清单。`None` = 图片不动；`Some` = 整表替换。
        /// 助手消息忽略这个字段。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        images: Option<Vec<crate::turn::ImageInput>>,
    },
    /// 上下文删除：按"轮"成对删 —— 这条消息所属的用户提问，连同它
    /// 引出的全部回应（工具调用、结果、回复），整段从历史移除。提问
    /// 没有得到任何回应（被停止/出错）时就只删提问自己。
    /// 只对活历史生效；空闲时才能做。
    #[serde(rename = "history.delete")]
    HistoryDelete {
        session_id: SessionId,
        message_id: String,
    },
    /// 回退到这条用户提问发出时的文件切片：预览会改哪些、有没有手改。
    #[serde(rename = "history.restore_preview")]
    HistoryRestorePreview {
        session_id: SessionId,
        message_id: String,
    },
    /// 丢掉这条用户提问的回复及之后的对话，文件回到它发出时的样子。
    /// 提问本身留下，方便改完再发。空闲时才能做。
    #[serde(rename = "history.restore")]
    HistoryRestore {
        session_id: SessionId,
        message_id: String,
    },
    /// 把最近一次 Restore 撤回去（文件 + 被截掉的对话）。空闲时才能做。
    #[serde(rename = "history.redo")]
    HistoryRedo { session_id: SessionId },
    /// 把这个会话到分叉点为止的对话复制成新会话 `target`（见
    /// docs/FORK_DESIGN.md）。原会话不动；它跑轮中也能分叉已经结束的轮。
    /// 没带 `worktree` = 和原会话共用项目根，文件不动。
    #[serde(rename = "session.fork")]
    SessionFork {
        session_id: SessionId,
        /// 内核消息 id（不是界面条目 id）。分叉点是它所在那一轮的结尾。
        message_id: String,
        /// 宿主分配好的新会话 id。
        target: SessionId,
        /// 宿主建好的 worktree。新会话的根换到它里面，文件落到分叉点。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<ForkWorktree>,
    },
    /// 分叉确认框要的数字：带几轮、是不是最新一轮、之后改过几个文件。
    #[serde(rename = "session.fork_preview")]
    SessionForkPreview {
        session_id: SessionId,
        message_id: String,
    },

    /// 手动压缩(/compact)。带模型端点 —— 压缩要调 LLM。
    #[serde(rename = "session.compact")]
    SessionCompact {
        session_id: SessionId,
        model: Box<ModelEndpoint>,
    },
    /// 本会话的净改动(环境栏和侧边抽屉的「会话改动」)。
    #[serde(rename = "session.changes")]
    SessionChanges { session_id: SessionId },
    /// 各轮各改了什么(每轮末尾的改动卡)。给 `message_id` 就只算那一轮,
    /// 并带上逐行差异;不给则是全部轮,只有文件和行数。
    #[serde(rename = "session.turn_changes")]
    SessionTurnChanges {
        session_id: SessionId,
        #[serde(default)]
        message_id: Option<String>,
    },
    /// 撤销一轮的文件改动,`redo` 时放回去。对话不动;文件后来又被改过就
    /// 整个不做、报错。空闲时才能做。
    #[serde(rename = "session.undo_turn")]
    SessionUndoTurn {
        session_id: SessionId,
        message_id: String,
        #[serde(default)]
        redo: bool,
    },
    /// 工作区相对所选基线的差异(侧边抽屉的 Git 面板)。
    #[serde(rename = "session.git_changes")]
    SessionGitChanges {
        session_id: SessionId,
        /// 对比基线。空 = 当前分支 / HEAD。只换对比对象,不 checkout。
        #[serde(default)]
        base: Option<String>,
    },
    /// 上下文明细（输入框右下角的浮层）。带本轮配置 —— 工具清单和系统
    /// 提示词要照开轮时的同一套装配估出来，而 MCP、技能、自定义指令都在配置里。
    #[serde(rename = "session.context_breakdown")]
    SessionContextBreakdown {
        session_id: SessionId,
        config: Box<TurnConfig>,
    },
    /// 改会话标题。自定义标题会抑制自动起名。
    #[serde(rename = "session.set_title")]
    SessionSetTitle {
        session_id: SessionId,
        title: Option<String>,
    },
    /// 请模型按会话的第一句话起个名字（侧栏里的会话标题）。
    ///
    /// 只管"起"，不管"用不用"：起出来的名字交回宿主，由宿主决定要不要换上
    /// （用户这期间可能已经手动改了名、或者把那句话撤回了）。不带会话 id ——
    /// 这是一次独立的小请求，不读也不写任何会话状态。
    ///
    /// 带模型端点，理由同 `session.compact`：内核不读配置，用哪个模型由宿主
    /// 解析好传进来（配了便宜档用便宜档，没配用会话自己的模型）。
    #[serde(rename = "session.suggest_title")]
    SessionSuggestTitle {
        model: Box<ModelEndpoint>,
        /// 会话的第一句话，原文。
        text: String,
    },
    /// 请模型给应用的一版起个名字：这一版改了什么（应用详情的版本页）。
    ///
    /// 和 `session.suggest_title` 是同一类请求：只管起，用不用由宿主定；不读
    /// 也不写任何状态。材料由宿主备好 —— 应用的仓库在宿主那边。
    #[serde(rename = "app.suggest_version_name")]
    AppSuggestVersionName {
        model: Box<ModelEndpoint>,
        /// 那一轮用户说的话。在 Riot 之外改的、早先没记下来的没有。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        said: Option<String>,
        /// 这一版的改动摘要：文件清单和补丁的开头。
        changes: String,
    },
    /// 设置页「测试连接」：发一句 ping，等到第一段回复就算通。
    ///
    /// 设置页的这几样探测都要真的去连模型服务或搜索后端。建 provider、发
    /// 请求是内核的事，宿主不链接那套代码：宿主把解析好密钥的端点交过来，
    /// 内核替它发。
    #[serde(rename = "probe.connection")]
    ProbeConnection { model: Box<ModelEndpoint> },
    /// 设置页 / 引导页「测试看图」：发一张两色小图问颜色。
    #[serde(rename = "probe.vision")]
    ProbeVision { model: Box<ModelEndpoint> },
    /// 拉一个服务方的可用模型清单（`GET …/models`）。端点的 `model` 留空。
    #[serde(rename = "probe.list_models")]
    ProbeListModels { provider: Box<ModelEndpoint> },
    /// 测搜索后端通不通。空地址 = 测内置实例。
    #[serde(rename = "probe.search")]
    ProbeSearch { base_url: String },
    /// 应用的一次模型调用（应用界面里的 `riot.ai.complete`）。
    ///
    /// 给能力，不给秘密：应用要用模型，由 Riot 替它调、把结果给它，密钥不出
    /// Riot。和起名是同一类请求 —— 独立的一次小调用，不读也不写任何会话状态，
    /// **不带任何工具**：材料是应用（模型写的代码）给的，拿到工具就是一条
    /// "一段文字能触发本地执行"的路。
    ///
    /// 能不能调（声明、信任、开关、额度）由宿主在发这条之前判，内核不管。
    #[serde(rename = "app.complete")]
    AppComplete {
        model: Box<ModelEndpoint>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        system: String,
        messages: Vec<PlainMessage>,
        /// 输出上限。`None` = 不设，用服务方的默认值（和主对话一样）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_output_tokens: Option<u32>,
    },
    /// 宿主换上了新的自动标题（模型起的那个）。同步给内核：会话摘录的头部和
    /// INDEX 里有会话的名字，要跟上。不影响手动标题 —— 手动的照旧优先。
    #[serde(rename = "session.set_auto_title")]
    SessionSetAutoTitle {
        session_id: SessionId,
        title: Option<String>,
    },

    /// 本会话已授权的网络主机。
    #[serde(rename = "scope.list")]
    ScopeList { session_id: SessionId },
    /// 撤销一个已授权主机。
    #[serde(rename = "scope.revoke")]
    ScopeRevoke { session_id: SessionId, host: String },

    /// 会话里临时存的机密值列表（不含值）。
    #[serde(rename = "secrets.list")]
    SecretsList { session_id: SessionId },
    /// 一个会话层机密值的真值。只给界面的「显示」「存为永久」用 —— 用户自己的
    /// 操作，不经过模型。
    #[serde(rename = "secrets.reveal")]
    SecretsReveal { session_id: SessionId, name: String },
    /// 删掉一个会话层机密值。
    #[serde(rename = "secrets.remove")]
    SecretsRemove { session_id: SessionId, name: String },
    /// 改一个会话层机密值的范围。
    #[serde(rename = "secrets.scope")]
    SecretsScope {
        session_id: SessionId,
        name: String,
        scope: Vec<String>,
    },

    /// 让 MCP 连接对齐给定的服务器清单(宿主从设置里组好传入,内核不读
    /// 配置文件)。启动时和每次保存设置后调用。
    #[serde(rename = "mcp.reconcile")]
    McpReconcile { servers: Vec<McpServerSpec> },
    /// MCP 连接状态(设置页显示)。
    #[serde(rename = "mcp.status")]
    McpStatus,
    /// 手动重连一个 MCP 服务器。
    #[serde(rename = "mcp.restart")]
    McpRestart { id: String },

    /// 同步「历史会话回忆」开关（宿主从设置里读，内核不读配置文件）。
    /// 启动时和每次保存设置后调用；第一次开启会让内核对账一遍摘录文件。
    #[serde(rename = "digest.configure")]
    DigestConfigure { enabled: bool },

    /// 换掉用户环境变量的全量（设置里改了、对话里的表单填了）。
    ///
    /// 每轮的 `TurnConfig.user_env` 已经带一份，这条是给**跑轮中**的变化：
    /// 表单填完，模型的下一条命令就要用上，等不到下一轮。
    #[serde(rename = "env.set")]
    EnvSet {
        vars: Vec<crate::turn::UserEnvVar>,
        /// 组说明的全量。老宿主不发 = 没有说明。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        groups: Vec<crate::turn::UserEnvGroup>,
    },

    #[serde(rename = "permission.respond")]
    PermissionRespond {
        request_id: RequestId,
        response: PermissionResponse,
        /// 这轮的配置。回答的是停在等用户决定的卡片、而且答案收齐了，内核
        /// 就用它开续跑轮（见 `crate::suspend`）；没给就沿用上一轮的。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<Box<crate::turn::TurnConfig>>,
    },

    /// 换权限档。正在跑的轮子立刻按新档办。
    #[serde(rename = "config.set_mode")]
    ConfigSetMode {
        session_id: SessionId,
        mode: PermissionMode,
    },
    /// 进 / 出规划模式。和权限档是两个维度，各有各的命令。
    #[serde(rename = "config.set_planning")]
    ConfigSetPlanning { session_id: SessionId, planning: bool },
    #[serde(rename = "tools.list")]
    ToolsList { session_id: SessionId },

    /// 健康检查。宿主定期调用，无应答则重启内核。
    #[serde(rename = "kernel.ping")]
    KernelPing,

    /// 优雅关闭:内核 flush 会话、杀掉自己 spawn 的子进程,然后退出。
    /// 宿主关闭序列的第一步(见 ARCHITECTURE.md §2.3)。
    #[serde(rename = "kernel.shutdown")]
    KernelShutdown,
}

/// 内核 → 宿主，对 [`RpcRequest`] 的应答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum RpcResponse {
    SessionCreated {
        session_id: SessionId,
    },
    SessionResumed {
        messages: Vec<Message>,
        /// 压缩边界之前的消息。模型看不见,界面画在分割线上面。
        archived: Vec<Message>,
        /// 有没有轮子在跑。决定界面显示停止键还是发送键。
        busy: bool,
        compacting: bool,
        /// 还在等用户回答的权限询问。事件只发一次，弹窗跨"切走再切回"
        /// 活下来靠这份快照。`default` 兼容旧 transcript 回放。
        #[serde(default)]
        pending_asks: Vec<PendingAsk>,
        /// 正在流式生成的正文。流式增量不进历史 —— 不带这段的话，
        /// 切回来的界面只能从 0 重新攒，正文缺头直到消息完成。
        #[serde(default)]
        live_text: String,
        /// 正在流式生成的思考。症状同 `live_text`：思考块的字数清零重数。
        #[serde(default)]
        live_thinking: String,
        /// 这个会话的后台子 agent（跑着的和刚结束的）。事件只在变化时推，
        /// 切走再切回的面板靠这份快照重建。
        #[serde(default)]
        tasks: Vec<crate::task::BackgroundTaskView>,
        /// 有文件切片的用户提问 id。界面只在这些气泡上画「回退到这里」。
        #[serde(default)]
        checkpoint_ids: Vec<String>,
        /// 最近一次 Restore 还能 Redo。
        #[serde(default)]
        redo_available: bool,
    },
    RestorePreview(RestorePreview),
    HistoryRestored(RestoreResult),
    HistoryRedone(RestoreResult),
    /// session.fork 的应答。`message_id` 是实际的分叉点：新会话历史的
    /// 最后一条。
    SessionForked {
        message_id: String,
        /// worktree 分叉时文件落到分叉点的结果。共用工作区时没有。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        files: Option<ForkFiles>,
    },
    ForkPreviewed(ForkPreview),
    SessionList {
        sessions: Vec<SessionSummary>,
    },
    TurnStarted {
        turn_id: TurnId,
    },
    /// turn.submit 的应答。`queued_id` = Some 表示上一轮在跑、这条消息进了
    /// 插话队列(条目 id,前端排队面板据此跟踪);None = 直接开轮了。
    TurnSubmitted {
        queued_id: Option<String>,
    },
    QueueList {
        entries: Vec<QueuedSummary>,
    },
    /// queue.take 的应答。None = 条目已不在(被注入或被删)。
    QueueTaken {
        input: Option<TurnInput>,
    },
    /// queue.remove 的应答:是否真的删到了。
    Removed {
        removed: bool,
    },
    /// turn.nudge 的应答：提醒有没有排上（false = 此刻没有轮在跑）。
    Nudged {
        queued: bool,
    },
    /// turn.interrupt 的应答：是否停下了一轮正在跑的（它的 Done 随后就到）。
    /// false = 没有轮在跑（停在等用户决定的也算，挂起照样收掉），界面上的
    /// 忙碌是残留 —— 前端据此当场收掉停止键，不去等一个永远不会来的 Done。
    Interrupted {
        cancelled: bool,
    },
    /// task.history 的应答。`task` 为 None = 没有这个子 agent（登记表里
    /// 没有，盘上也没有它的记录 —— 登记表跟着会话落盘，重启后旧 id 照样
    /// 认得）。分叉出的子 agent 只回它自己产生的那段，不回继承的父历史。
    TaskHistory {
        task: Option<crate::task::BackgroundTaskView>,
        messages: Vec<Message>,
        /// 它派出去的子 agent（含更深层）。它的会话里那些 Task 卡片靠这份
        /// 认领自己的子 agent，画法和主对话一致。
        #[serde(default)]
        descendants: Vec<crate::task::BackgroundTaskView>,
    },
    Changes {
        changes: Vec<FileChange>,
    },
    TurnChanges {
        turns: Vec<TurnChanges>,
    },
    GitChanges {
        git: GitChanges,
    },
    ContextBreakdown(crate::context::ContextBreakdown),
    /// 起名请求（`session.suggest_title`、`app.suggest_version_name`）的结果。
    /// `None` = 没起出来（请求失败、超时、模型的输出不像一个名字），宿主留着
    /// 原来的截断。
    NameSuggested {
        name: Option<String>,
    },
    /// `probe.*` 的结果。
    Probed { outcome: ProbeOutcome },
    /// `app.complete` 的结果：模型说的话，和这一次用了多少 token（服务方没报
    /// 就是 0）。失败走 [`RpcResponse::Error`]。
    Completion {
        text: String,
        #[serde(default)]
        input_tokens: u32,
        #[serde(default)]
        output_tokens: u32,
    },
    ScopeHosts {
        hosts: Vec<String>,
    },
    McpStatuses {
        servers: Vec<McpServerStatus>,
    },
    /// secrets.list。
    Secrets {
        items: Vec<crate::secret::SessionSecretInfo>,
    },
    /// secrets.reveal。值包在 `Secret` 里，`{:?}` 不出值。
    SecretValue {
        value: crate::secret::Secret<String>,
    },
    ToolsList {
        tools: Vec<ToolInfo>,
    },
    Pong {
        version: String,
    },
    /// 回应了一个权限请求。`resumed` = 答案收齐、开了续跑轮。
    PermissionResponded {
        resumed: bool,
    },
    /// 无返回数据的成功。
    Ok,
    Error {
        error: RpcError,
    },
}

/// 内核 → 宿主，单向推送。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum RpcNotification {
    /// 会话事件。**这是唯一的会话事件载体。**
    #[serde(rename = "event.agent")]
    Agent {
        session_id: SessionId,
        // 装箱：AgentEvent 比另一个变体大一个数量级（clippy large_enum_variant）。
        // 序列化形状不变。
        event: Box<AgentEvent>,
    },
    /// 内核级错误。fatal 时宿主应重启内核。
    #[serde(rename = "event.kernel_error")]
    KernelError { message: String, fatal: bool },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSummary {
    pub session_id: SessionId,
    pub title: Option<String>,
    pub cwd: PathBuf,
    pub updated_at_ms: u64,
    pub message_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolInfo {
    pub name: String,
    pub user_facing_name: String,
    pub enabled: bool,
}

/// MCP 服务器的启动描述。宿主从设置里组好(过滤掉未启用/没填完的),
/// 内核只管照单连接 —— 内核不读配置文件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct McpServerSpec {
    /// 稳定标识,进工具名(`mcp__<id>__…`),也是权限规则的一部分。
    pub id: String,
    pub transport: McpTransport,
}

/// MCP 服务器怎么连。
///
/// 两种传输的信任模型不同：stdio 是本机起一个子进程；HTTP 是连到一个
/// 远端。前者受进程组 / Job Object 管，后者受网络中断影响。分开成变体
/// 而不是在一个平铺结构里靠"url 非空"猜 —— 猜错的表现是服务器起不来
/// 而报错完全指不到原因。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpTransport {
    /// 本机子进程，stdin/stdout 走换行分隔的 JSON-RPC。
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        /// 子进程的工作目录。`None` = 继承宿主。插件带的服务器把它设成
        /// 插件根（Agent Plugins 规范 §11.7）：包内相对路径才有意义。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    /// 远端 HTTP：MCP 的 Streamable HTTP，或旧的 HTTP+SSE。
    Http {
        url: String,
        headers: Vec<(String, String)>,
        /// 走 2024-11-05 版的 HTTP+SSE（GET 打开事件流、POST 到 endpoint
        /// 事件给的地址），而不是 Streamable HTTP。
        #[serde(default)]
        legacy_sse: bool,
    },
}

/// MCP 连接状态快照,给设置页看。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub id: String,
    /// `connecting` / `connected` / `failed`
    pub state: String,
    /// connected 时是服务器自报的名字和版本(原样显示,不翻译);其余状态为空。
    pub detail: String,
    /// failed 时的原因(词典键 + 技术细节)。其余状态为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<crate::text::UiError>,
    /// 对外的完整工具名(`mcp__…`)。
    pub tools: Vec<String>,
}

/// 内核回给宿主的错误。
///
/// `code` 给宿主分支用（比如"这一轮还在跑"要不要重试）；`error` 是给前端
/// 翻译的键和参数，见 [`crate::text`]。这里没有任何一种语言的文案。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RpcError {
    pub code: RpcErrorCode,
    #[serde(flatten)]
    pub error: crate::text::UiError,
}

impl RpcError {
    pub fn new(code: RpcErrorCode, error: crate::text::UiError) -> Self {
        Self { code, error }
    }

    pub fn internal(error: crate::text::UiError) -> Self {
        Self::new(RpcErrorCode::Internal, error)
    }

    pub fn invalid_params(error: crate::text::UiError) -> Self {
        Self::new(RpcErrorCode::InvalidParams, error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    SessionNotFound,
    InvalidParams,
    /// 该会话已有一轮在运行。
    TurnInProgress,
    Internal,
}

/// 带 id 的信封。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RpcEnvelope<T> {
    pub id: u64,
    #[serde(flatten)]
    pub payload: T,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_uses_dotted_method_names() {
        let req = RpcRequest::SessionCreate {
            cwd: PathBuf::from("/tmp"),
            model: "test".into(),
        };
        let v: serde_json::Value = serde_json::to_value(&req).unwrap();
        assert_eq!(v["method"], "session.create");
        assert_eq!(v["params"]["cwd"], "/tmp");
    }

    #[test]
    fn envelope_flattens_payload() {
        let env = RpcEnvelope {
            id: 7,
            payload: RpcRequest::KernelPing,
        };
        let v: serde_json::Value = serde_json::to_value(&env).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["method"], "kernel.ping");
    }

    #[test]
    fn regenerate_uses_dotted_method_name() {
        let req: RpcRequest = serde_json::from_value(serde_json::json!({
            "method": "turn.regenerate",
            "params": {
                "session_id": "s1",
                "message_id": "msg_1",
                "config": {
                    "model": {
                        "protocol": "openai",
                        "base_url": "https://example.com",
                        "api_path": "",
                        "api_key": "",
                        "model": "t"
                    },
                    "web": { "fetch_enabled": false, "search_enabled": false },
                    "vision": { "accepts_images": false },
                    "limits": {
                        "ask_timeout_secs": 60,
                        "max_turns": 32,
                        "compact_threshold_tokens": 100000
                    },
                    "mode": "default"
                }
            }
        }))
        .expect("turn.regenerate 要能从 JSON 读出来");
        let RpcRequest::TurnRegenerate { message_id, .. } = req else {
            panic!("该解成 TurnRegenerate");
        };
        assert_eq!(message_id, "msg_1");
    }

    #[test]
    fn restore_uses_dotted_method_names() {
        let preview: RpcRequest = serde_json::from_value(serde_json::json!({
            "method": "history.restore_preview",
            "params": { "session_id": "s1", "message_id": "u1" }
        }))
        .expect("history.restore_preview 要能从 JSON 读出来");
        assert!(matches!(preview, RpcRequest::HistoryRestorePreview { .. }));

        let restore: RpcRequest = serde_json::from_value(serde_json::json!({
            "method": "history.restore",
            "params": { "session_id": "s1", "message_id": "u1" }
        }))
        .expect("history.restore 要能从 JSON 读出来");
        assert!(matches!(restore, RpcRequest::HistoryRestore { .. }));

        let redo: RpcRequest = serde_json::from_value(serde_json::json!({
            "method": "history.redo",
            "params": { "session_id": "s1" }
        }))
        .expect("history.redo 要能从 JSON 读出来");
        assert!(matches!(redo, RpcRequest::HistoryRedo { .. }));
    }

    /// 老宿主的编辑/重发没有 `images`，新内核必须照常读成「图片不动」。
    #[test]
    fn 老宿主发的_edit_和_resend_缺_images_也能读() {
        let edit: RpcRequest = serde_json::from_value(serde_json::json!({
            "method": "history.edit",
            "params": {
                "session_id": "s1",
                "message_id": "m1",
                "text": "新话"
            }
        }))
        .expect("缺 images 不能让整条请求解析失败");
        let RpcRequest::HistoryEdit { images, text, .. } = edit else {
            panic!("该解成 HistoryEdit");
        };
        assert_eq!(text, "新话");
        assert_eq!(images, None);

        let resend: RpcRequest = serde_json::from_value(serde_json::json!({
            "method": "turn.resend",
            "params": {
                "session_id": "s1",
                "message_id": "m1",
                "text": "新话",
                "config": {
                    "model": {
                        "protocol": "openai",
                        "base_url": "https://example.com",
                        "api_path": "",
                        "api_key": "",
                        "model": "t"
                    },
                    "web": { "fetch_enabled": false, "search_enabled": false },
                    "vision": { "accepts_images": false },
                    "limits": {
                        "ask_timeout_secs": 60,
                        "max_turns": 32,
                        "compact_threshold_tokens": 100000
                    },
                    "mode": "default"
                }
            }
        }))
        .expect("缺 images 不能让整条请求解析失败");
        let RpcRequest::TurnResend { images, .. } = resend else {
            panic!("该解成 TurnResend");
        };
        assert_eq!(images, None);
    }
}
