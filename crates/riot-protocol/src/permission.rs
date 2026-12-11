//! 权限决策类型。
//!
//! 核心不变式：**deny > ask > allow；显式规则 > 模式；
//! hook 的 allow 不能越过配置文件里的 deny/ask。**
//! 见 ARCHITECTURE.md §9.2

use crate::id::{RequestId, ToolUseId};
use crate::text::UiText;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 工具执行前的最后一道闸。
///
/// 决策链（`riot-permissions::decide`）是纯函数，算得出 allow/ask/deny
/// 但没法**问用户** —— 问用户要弹窗、要等回应、要能被取消，那些是宿主的事。
/// 这个 trait 就是那条缝：调度器在执行每个工具前问一次，宿主决定怎么答。
///
/// `[约束]` 实现必须能被取消。用户按了停止之后还在等一个没人回答的弹窗，
/// 会话就永远结束不了。
#[async_trait::async_trait]
pub trait PermissionGate: Send + Sync {
    async fn check(
        &self,
        tool: &dyn crate::tool::Tool,
        input: &serde_json::Value,
        tool_use_id: &ToolUseId,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> GateOutcome;
}

#[derive(Debug, Clone, PartialEq)]
pub enum GateOutcome {
    Allow {
        /// 权限层可以改写输入（如给命令补上安全 flag）。
        updated_input: Option<serde_json::Value>,
    },
    /// 拒绝。`message` 会作为 tool_result 发回模型 —— 所以要写成模型能
    /// 据此改变行为的话，而不是给人看的错误码。
    Deny { message: String },
    /// 要人做决定，而这条闸不在原地等（主 agent）：回合停下，用户答完
    /// 再续跑。见 [`crate::suspend`]。
    Suspend {
        ask: Box<crate::suspend::SuspendedAsk>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "behavior", rename_all = "snake_case")]
pub enum PermissionResult {
    Allow {
        /// 权限层可以改写输入（如为命令加上安全 flag）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_input: Option<serde_json::Value>,
        reason: DecisionReason,
    },
    Ask {
        /// 弹窗标题上那一句："是否允许运行 `npm test`？"、"这会修改 SSH 配置"。
        /// 给用户看，所以是词典键；给模型看的拒绝理由在 [`Self::Deny`] 里，
        /// 那个仍是成句。
        message: UiText,
        /// UI 的"永久同意"候选项。结构化而非自由文本，
        /// 这样同一套类型能同时驱动弹窗、会话状态和配置持久化。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        suggestions: Vec<PermissionUpdate>,
        reason: DecisionReason,
    },
    Deny {
        /// 给模型的话，会作为 tool_result 发回去 —— 写成模型能据此改变
        /// 行为的句子。不进界面，所以不走词典。
        message: String,
        reason: DecisionReason,
    },
    /// 工具内部"未决"。上层收敛为 Ask。
    ///
    /// 这是 `Tool::check_permissions` 的默认返回值 —— 工具不表态时
    /// 交给通用权限系统，而不是默认放行。
    Passthrough,
}

impl PermissionResult {
    pub fn is_allow(&self) -> bool {
        matches!(self, PermissionResult::Allow { .. })
    }
}

/// 决策理由。UI 的解释、日志、遥测共用同一份数据。
///
/// 没有理由的决策无法调试 —— 用户报"为什么它问我这个"时，
/// 你需要能立刻回答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionReason {
    /// 匹配到显式规则。
    Rule { source: RuleSource, pattern: String },
    /// 由权限模式决定。
    Mode { mode: PermissionMode },
    /// hook 做出的决策。
    Hook { name: String },
    /// LLM 分类器判定。
    Classifier { confidence: f32 },
    /// 敏感操作安全检查。**对 bypass 模式免疫。**
    SafetyCheck { safety: SafetyKind },
    /// OS 沙箱已提供硬边界，策略层放行。
    Sandbox,
    /// 命中内置白名单（官方文档站之类）。
    ///
    /// 不复用 `Rule` 是因为这不是用户配的规则 —— 用户在"为什么它没问我"
    /// 里看到一条自己从没写过的规则会更困惑。
    Preapproved { what: String },
    /// 工具要为某个具体目标征求同意 —— 没有任何规则命中，是默认行为。
    ///
    /// 典型场景是 WebFetch 抓一个陌生域名：工具想问"这个站可以吗"，
    /// 但这不构成安全发现，也不是用户写过的规则。
    ///
    /// `[约束]` 不能复用 `Rule` 顶替。理由和 `Preapproved` 一样（用户会
    /// 在解释里看到一条自己没写过的规则），但后果更严重 —— 决策链靠这个
    /// 变体区分"可被 bypass 压过的例行询问"和"必须坚持的询问"。冒充成
    /// `Rule` 会让「自动」对这类工具彻底失效，见
    /// [`chain::decide`](../../riot_permissions/chain/fn.decide.html) 第 3 步。
    Consent { what: String },
    /// 静态分析看不懂这次调用，所以问一句。**不是**说它危险。
    ///
    /// Bash 的命令分析是主要来源：`echo $HOME` 里的变量展开、
    /// `$(git rev-parse HEAD)` 里的命令替换、`for` 循环 —— 分析器无法
    /// 断定它们最终会执行什么，于是保守地问。
    ///
    /// `[约束]` 和 [`DecisionReason::SafetyCheck`] 的区别是**不确定性**
    /// 与**危险**之别，而这个区别决定了「自动」管不管用。这类判定
    /// 在正常开发里触发得极其频繁（模型干活必然用变量和管道），标成
    /// 安全发现的话，「自动」会变成一个几乎无法工作的模式 ——
    /// 用户开着它，却在 `echo $HOME` 上被拦住。
    Unverifiable { what: String },
    /// 用户在弹窗里的选择。
    UserChoice { remembered: bool },
    /// 无人应答超时。**默认 deny，不是 allow。**
    Timeout,
}

impl DecisionReason {
    /// 这个理由产生的 ask，能不能被「自动」压过。
    ///
    /// 收成一个谓词而不是散在决策链里，是因为它是**安全边界的定义**：
    /// 哪些询问在用户说"别问了"之后仍然坚持。散开写的话，每加一个
    /// `DecisionReason` 变体都要有人想起来去改决策链，而漏改的那一侧
    /// 不会有任何报错 —— 要么变成"「自动」档下还在弹框"（烦），要么变成
    /// "该拦的没拦"（危险）。两种都发生过。
    ///
    /// 判据是**不确定性 vs 危险**，不是"重要程度"：
    ///
    /// - 让步：例行同意请求、静态分析看不懂 —— 这些是保守的默认行为，
    ///   而「自动」的语义正是替用户回答这类默认询问。
    /// - 坚持：安全发现、用户亲手写下的规则 —— 前者指向具体的高价值
    ///   目标（SSH 密钥、shell 启动脚本），后者是用户明确表达过的意愿。
    pub fn yields_to_bypass(&self) -> bool {
        match self {
            DecisionReason::Consent { .. } | DecisionReason::Unverifiable { .. } => true,
            DecisionReason::Rule { .. }
            | DecisionReason::Mode { .. }
            | DecisionReason::Hook { .. }
            | DecisionReason::Classifier { .. }
            | DecisionReason::SafetyCheck { .. }
            | DecisionReason::Sandbox
            | DecisionReason::Preapproved { .. }
            | DecisionReason::UserChoice { .. }
            | DecisionReason::Timeout => false,
        }
    }

    /// 这次询问是不是**例行**的：没有规则点名、也不是安全发现，只是按默认该
    /// 问一句。小模型判危只碰这一类（[`SafetyClassifier`]）。
    ///
    /// 比 [`Self::yields_to_bypass`] 多一样：权限档兜底的询问（`Mode`）。
    /// 「自动」在没有沙箱时不替用户放行命令，那次询问的理由就是 `Mode` ——
    /// 它不该被 bypass 压过（压过就等于没有沙箱也直接跑），但它和"看不懂的
    /// 命令"一样是默认行为，让小模型筛掉明显安全的正合适。
    ///
    /// `[约束]` 安全发现、用户亲手写的 ask 规则、hook 的询问、提问永远不在
    /// 这里。这是小模型判危的安全边界：把它放宽，便宜档模型就能替用户批准
    /// 写 SSH 密钥。
    pub fn is_routine_ask(&self) -> bool {
        self.yields_to_bypass() || matches!(self, DecisionReason::Mode { .. })
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleSource {
    /// 组织策略。优先级最高，用户不可覆盖。
    Policy,
    /// 命令行参数。
    CliArg,
    /// 会话内用户亲手点的"总是允许"。
    ///
    /// 排在配置文件（Local/Project/User）之前：用户刚刚对着具体的命令
    /// 做了决定，那个决定比他半年前写的配置更能代表当前意图。
    Session,
    /// 项目本地未提交配置。
    Local,
    /// 项目提交进版本库的配置。
    Project,
    /// 用户全局配置。
    User,
}

/// 权限档：动手之前问不问。界面上是三档，一档一句话：
///
/// | 界面名 | 变体 | 承诺 |
/// |---|---|---|
/// | 每次询问 | [`Self::Default`] | 改文件、跑会改东西的命令之前都问 |
/// | 自动 | [`Self::BypassPermissions`] | 常规的直接做，只有危险操作才问 |
/// | 全部放行 | [`Self::Unattended`] | 什么都不问 |
///
/// 早先是五档（每次询问 / 编辑放行 / 自动判危 / 全部放行 / 无人值守），名字和
/// 行为对不上：「全部放行」不是全部（危险操作照问），真正什么都不问的叫
/// 「无人值守」；「自动判危」改文件每次都问、还得先配一个小模型，比「编辑
/// 放行」还严。收成三档时**行为没有挪**，挪的是名字：原来叫「全部放行」的
/// 那一档现在叫「自动」，原来叫「无人值守」的现在叫「全部放行」。
///
/// `[约束]` 变体名和线上的写法（`bypassPermissions`、`unattended`）是**机制**
/// 的名字，没有跟着界面改。改了的话同一个字符串在新旧数据里是两个意思：
/// 旧索引里的 `bypassPermissions`（危险操作照问）会被读成"什么都不问"——
/// 升级一次就把保护悄悄撤了。所以代码里说 bypass 指的一直是"替用户回答
/// 例行询问、安全检查不让"这层机制，它现在的界面名是「自动」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    /// 「每次询问」：改文件、跑会改东西的命令之前都问；只读的不问。
    ///
    /// 沙箱开着也问。早先沙箱里的命令在这一档也直接放行（`rm -rf build`
    /// 不问就跑）—— 边界确实由 OS 守着，但选这一档的人要的是"先让我看一眼"，
    /// 不是"出不了事"。
    Default,
    /// 规划模式。**不是权限档**，留着只为认旧数据。
    ///
    /// 权限档（要不要问用户）和工作方式（agent / 规划）是两个维度：规划管的是
    /// "能不能动手"，权限档管的是"动手之前问不问"。早先两者挤在这一个枚举
    /// 里，进规划就把权限档覆盖掉 —— 用户开着放行进了规划，判权限时
    /// 内核只看得到 `Plan`，于是每条看不懂的命令都来问。现在规划是单独的一个
    /// 布尔值（[`PermissionContext::planning`]、`TurnConfig::planning`、会话的
    /// `planning`），这个变体只在入口处认一下（旧的会话索引、配置里的默认模式、
    /// 命令行的 `--mode plan`），随即拆开（[`PermissionMode::split`]）；另外
    /// 还当一个标签用 —— 规划的限制拦下一次调用时，理由写的是
    /// `DecisionReason::Mode { mode: Plan }`。
    ///
    /// `[约束]` 不要再把它当权限档存、当权限档比：判"在不在规划"用
    /// [`PermissionContext::is_planning`]，取权限档用 [`PermissionContext::tier`]。
    Plan,
    /// 「自动」：常规的直接做，只有危险操作才问。新会话的默认档。
    ///
    /// 机制是 bypass：例行询问（`yields_to_bypass()` 为真的那些）替用户答了，
    /// 安全检查（SSH 密钥、shell 启动脚本、git 钩子、出沙箱……）和用户亲手写的
    /// ask 规则照问 —— 分层免疫，见 `riot_permissions::chain`。问了没人答，
    /// 到点按拒绝处理、任务继续，所以挂着跑也不会卡死。
    ///
    /// `[约束]` "直接做"的前提是**有东西兜着**。改文件有检查点能回退；命令
    /// 靠 OS 沙箱。没有沙箱（Windows 还没装、用户关了）时，会改东西的命令
    /// 没有任何边界，这一档就不替用户答了，照常问 —— 配了便宜档模型的话由它
    /// 先筛掉明显安全的（[`SafetyClassifier`]）。早先这是单独的一档「自动
    /// 判危」，也是 Windows 上默认档要特判的原因；现在是「自动」自己的事。
    ///
    /// 旧数据里的 `auto`（自动判危）和 `acceptEdits`（编辑放行）读进来就是
    /// 这一档：那两档已经没有了，这是离它们最近的。
    #[serde(alias = "auto", alias = "acceptEdits")]
    BypassPermissions,
    /// 「全部放行」：什么都不问，安全检查也一并放行。
    ///
    /// `[约束]` 这是本产品能给出的最弱保护，只有显式的 deny 规则和规划的限制
    /// 还拦得住。和 [`Self::BypassPermissions`] 的区别就是那层分层免疫 ——
    /// 「自动」仍然守着 SSH 密钥、shell 启动脚本这些能换来持久执行权的目标，
    /// 也不许模型自己出沙箱；这一档连它们一起交出去。界面上切到它要二次
    /// 确认，选中后带风险标记。
    ///
    /// 提问（[`DecisionReason::UserChoice`]）不在放行之列：那要的是信息，
    /// 不是许可。
    Unattended,
    /// ask 一律转 deny。界面上没有这一档，给没人能回答的场合用。
    DontAsk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SafetyKind {
    /// 写 .git/ 目录。
    GitInternals,
    /// SSH 配置与密钥。
    SshConfig,
    /// shell 启动脚本（.zshrc 等）—— 改这些等于取得持久化执行权。
    ShellRc,
    /// 本应用自己的配置目录。
    AgentConfig,
    /// 构建工具链的配置与可执行目录（`~/.cargo/config.toml`、`.envrc`……）。
    ///
    /// 和 [`SafetyKind::ShellRc`] 同类:写它等于取得持久化执行权,只是触发
    /// 点从"下次开终端"变成"下次构建"。单独成一档是因为它有一个 ShellRc
    /// 没有的性质 —— 这些目录**在沙箱的可写集里**（不放开的话第一条
    /// `cargo build` 就死在写不了缓存上），于是 OS 边界指望不上,只能靠
    /// 这一层拦。见 `riot_permissions::bash::write_targets`。
    ToolchainConfig,
    /// 疑似凭证文件。
    Credentials,
    /// 命令里检测到注入模式。
    CommandInjection,
    /// 命令 AST 解析失败或含不认识的结构。
    UnparseableCommand,
    /// 主动渗透动作打到了**未授权**的目标（不在渗透 scope 内）。
    ///
    /// `[约束]` 归到安全检查而不是普通同意，就是为了让它**对 bypass 免疫**:
    /// 「自动」的语义是"信任 agent 做常规开发"，不是"允许它对任意目标
    /// 发起攻击"。scope 外的改包、fuzzing、爬虫必须由用户显式授权目标，
    /// 哪怕开着 bypass。只有「全部放行」（用户明示交出一切）才放行。
    OutOfScope,
    /// 这条命令会在 **OS 沙箱之外**执行。
    ///
    /// `[约束]` 归到安全检查而不是普通询问，是为了让它**对 bypass 免疫**。
    /// 「自动」的语义是"信任 agent 做常规开发"，而开着沙箱的会话里，
    /// 沙箱是最后一道边界 —— 允许模型自己把它关掉、还不用问一声，等于
    /// bypass 模式下根本没有边界。这一档存在的全部意义就是：出沙箱这件事
    /// 由**用户**点头，不由模型决定。只有「全部放行」（用户明示交出一切）
    /// 才放行。
    SandboxEscape,
}

/// 结构化的"永久同意"。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PermissionUpdate {
    /// 加一条规则，如 `Bash(npm run *)`。
    AddRule {
        tool: String,
        pattern: Option<String>,
        decision: RuleDecision,
        scope: UpdateScope,
    },
    /// 切换权限档。
    SetMode {
        mode: PermissionMode,
        scope: UpdateScope,
    },
    /// 进 / 出规划模式（SwitchMode 的卡片上用户点了「切换」）。权限档不动：
    /// 那是用户的事，模型无权建议。
    SetPlanning { on: bool, scope: UpdateScope },
    /// 把目录加入工作区围栏。
    AddWorkingDirectory { path: PathBuf, scope: UpdateScope },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateScope {
    /// 仅本次会话。
    Session,
    /// 写入项目本地配置。
    Local,
    /// 写入项目配置（会提交进版本库）。
    Project,
    /// 写入用户全局配置。
    User,
}

/// 发给 UI 的权限请求详情。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionAsk {
    pub tool_use_id: ToolUseId,
    pub tool_name: String,
    /// 弹窗标题：给用户看的一句话，如 "是否允许运行 `npm test`？"。
    /// 词典键 —— 翻译在前端做。
    pub summary: UiText,
    /// 这次询问来自哪个后台子 agent（任务标题）。`None` = 主对话自己的。
    ///
    /// 后台任务的弹窗出现时父轮次多半已经结束，用户正在聊别的 —— 一句光秃秃
    /// 的 "运行 rm -rf build" 他不知道是谁要干。前端拿它画归属前缀；不塞进
    /// `summary`，因为那是词典键，拼不了字符串。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    /// 结构化预览：diff、命令、URL。UI 据此渲染。
    pub preview: AskPreview,
    pub suggestions: Vec<PermissionUpdate>,
    pub reason: DecisionReason,
}

/// 一条还在等用户回答的权限询问（会话快照用）。
///
/// `permission_request` 事件只在询问产生那一刻发一次；界面切走的话它发进
/// 没人听的旧通道。快照不带的话，切回来弹窗再也不出现 —— 那次询问只能
/// 等到超时被拒，模型收到"授权请求没有得到回应"。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PendingAsk {
    pub request_id: RequestId,
    pub detail: PermissionAsk,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskPreview {
    Command {
        command: String,
        cwd: PathBuf,
    },
    FileEdit {
        path: PathBuf,
        diff: String,
    },
    /// 写整文件。`preview` 是内容的前若干行 —— 只显示路径和字节数
    /// 等于让用户盲签，而这个文件顶上的约束明说了不能这样。`lines`
    /// 是总行数，`truncated` 标记 preview 是否被截断。
    FileWrite {
        path: PathBuf,
        bytes: u64,
        preview: String,
        lines: u64,
        truncated: bool,
    },
    /// 删整个文件。和 [`Self::FileWrite`] 同一个理由带正文前若干行：
    /// 用户要批的是"这份东西没了"，只给路径他得先去翻一遍文件才敢点。
    /// 读不到正文时（刚被别人删掉、太大不值得读）`lines` 为 0、
    /// `preview` 为空，界面只显示路径。
    FileDelete {
        path: PathBuf,
        preview: String,
        lines: u64,
        truncated: bool,
    },
    NetworkFetch {
        url: String,
    },
    /// 一句给用户看的话（词典键），通常就是 [`crate::tool::Tool::describe`]
    /// 的结果。没有更具体的预览形状时用它。
    Plain {
        text: UiText,
    },
    /// 模型写的原文，不翻译。计划批准卡用它显示计划**正文** —— 摘要等于
    /// 让用户盲签一份实施方案。
    ///
    /// 和 [`Self::Plain`] 分开是因为两者一个要查词典、一个不能查：把模型
    /// 写的 markdown 当键去查，前端只能显示一个裸键名。
    Raw {
        text: String,
    },
    /// 模型主动提的结构化问题（`AskUserQuestion` 工具）。
    ///
    /// `[取舍]` 复用权限的 ask 通道而不是另建一条问答链路。理由是这条通道
    /// 已经解决了同一批难题：等用户时的超时（按拒绝处理）、中断时补齐
    /// tool_result 配对、子 agent 不许弹窗（`can_prompt_user`）。另建一条
    /// 就要把这些全部重做一遍，而它们每一个都是踩过坑才对的。
    ///
    /// 代价是"提问"被塞进了权限语义 —— 用户的选择经 [`PermissionResponse::Allow`]
    /// 的 `choice` 回来，再由宿主写进工具输入。
    Choice {
        question: String,
        options: Vec<AskChoiceOption>,
        /// 允许选多项。
        allow_multiple: bool,
    },
    /// 模型要用户提供几个环境变量（`RequestEnv` 工具）：API key、密码这类
    /// 不该贴进对话的值。界面渲染成对话里的表单。
    ///
    /// `[约束]` 值**不走这条通道回来**。表单把值直接存进设置（宿主的
    /// `env_var_set`，落 auth.json），回答里只有存好的名字
    /// （[`PermissionResponse::Allow`] 的 `choice`）—— 走通道的话，值会进
    /// 工具输入、进 transcript、进模型上下文，这个功能就白做了。
    EnvVars {
        /// 模型给的理由原文（为什么要这些变量），不翻译。
        reason: String,
        vars: Vec<EnvVarAsk>,
        /// 这些变量所属的组（共同前缀，`PERF_SYSTEM`）。模型没给就没有，表单
        /// 不出组说明那一栏。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<EnvGroupAsk>,
    },
}

/// 表单上的组说明一栏：用户可以改，提交时由表单直接存（宿主的 `env_group_set`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnvGroupAsk {
    /// 组的前缀，`PERF_SYSTEM`。
    pub prefix: String,
    /// 预填的说明：设置里已有的优先，没有就用模型写的。空 = 模型也说不准，
    /// 请用户写一句。
    #[serde(default)]
    pub description: String,
    /// 设置里已经有说明了。
    #[serde(default)]
    pub described: bool,
}

/// 表单里的一个变量。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnvVarAsk {
    /// 变量名，`MOSS_API_KEY` 这种。
    pub name: String,
    /// 模型写的说明：这是什么、去哪里拿。原文，不翻译。
    #[serde(default)]
    pub description: String,
    /// 获取这个值的页面（控制台的 API key 页）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// 设置里已经有了。表单上显示「已配置」，留空就沿用。
    #[serde(default)]
    pub set: bool,
    /// 可以不填（端口有默认值、私钥没设密码短语这类）。表单上标「可选」，
    /// 留空也能提交。
    #[serde(default)]
    pub optional: bool,
}

/// 结构化提问的一个候选项。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AskChoiceOption {
    /// 回传给模型的稳定标识。用它而不是 label —— label 是给人读的文案，
    /// 改一个字就会让模型收到不一样的答案。
    pub id: String,
    /// 给用户看的文案。
    pub label: String,
}

/// 分类器的判定。
///
/// 只有两个结果，不是三个。"判不准"和"不安全"都归到 [`Self::Hold`] ——
/// 对调用方来说它们的后续完全一样（继续等用户），分成三档只会诱使调用方
/// 对"判不准"另做处理，而那条路唯一能通向的地方是放行。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SafetyVerdict {
    /// 明确安全，可以不打断用户。`confidence` 进 [`DecisionReason::Classifier`]，
    /// 让日志和界面能解释这次放行是谁批的。
    Safe { confidence: f32 },
    /// 继续等用户。不安全、判不准、请求失败、输出看不懂，全在这里。
    Hold,
}

/// 小模型判危。「自动」档（[`PermissionMode::BypassPermissions`]）在没有沙箱
/// 兜底、不得不问的时候用它先筛一遍。
///
/// 和 [`PermissionGate`] 同一个路子：决策链是纯函数，跑不了 IO，所以这层
/// 判断挂在闸上（那里本来就是 async，也本来就是弹窗与等待的地方）。
#[async_trait::async_trait]
pub trait SafetyClassifier: Send + Sync + 'static {
    /// 判断这次调用安不安全。`what` 来自 [`crate::tool::Tool::classifier_input`]。
    ///
    /// `[约束]` 任何异常都要返回 [`SafetyVerdict::Hold`]，不能返回 Safe。
    /// 分类器坏掉（没配模型、超时、输出对不上格式）时该退回问人 ——
    /// 一个坏掉的判危器静默放行，比没有判危器危险得多。
    async fn judge(&self, tool: &str, what: &str) -> SafetyVerdict;
}

/// 不判危的占位实现。没配便宜档模型时用它 —— 所有询问照常弹窗。
pub struct NoClassifier;

#[async_trait::async_trait]
impl SafetyClassifier for NoClassifier {
    async fn judge(&self, _tool: &str, _what: &str) -> SafetyVerdict {
        SafetyVerdict::Hold
    }
}

/// 工具做权限判断时能看到的上下文。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PermissionContext {
    /// 权限档：动手之前问不问（每次询问 / 自动 / 全部放行）。
    /// 取值用 [`PermissionContext::tier`]。
    pub mode: PermissionModeState,
    /// 规划模式（工作方式）：只侦察、不动手。和权限档是两个维度，同时生效 ——
    /// 规划的限制先拦，剩下"要不要问"的按权限档定。判断用
    /// [`PermissionContext::is_planning`]。
    pub planning: bool,
    /// 已生效的规则，按来源优先级排序。
    pub rules: Vec<PermissionRule>,
    /// 该工具是否运行在 OS 沙箱内。沙箱已提供硬边界时策略层可放宽。
    pub sandboxed: bool,
    /// 异步子 agent 不能弹窗，ask 只能收敛为 deny。
    pub can_prompt_user: bool,
}

impl PermissionContext {
    /// 在不在规划模式。
    ///
    /// 旧写法（把 `Plan` 放在 `mode` 里）也认：漏改一处的后果必须是"还当它在
    /// 规划"（多拦），不能是"规划的限制悄悄没了"（少拦）。
    pub fn is_planning(&self) -> bool {
        self.planning || self.mode.0 == Some(PermissionMode::Plan)
    }

    /// 权限档：动手之前问不问。和在不在规划无关。旧写法里 `mode` 是 `Plan`
    /// 的，没人记得权限档是什么，按最严的算。
    pub fn tier(&self) -> PermissionMode {
        self.mode.get().split().0
    }
}

impl PermissionMode {
    /// 拆成（权限档, 在不在规划）。`Plan` 是旧数据里"规划"的写法，拆出来权限档
    /// 按最严的 `Default` 算 —— 那时没有地方记进规划前用的是哪一档。
    pub fn split(self) -> (PermissionMode, bool) {
        match self {
            PermissionMode::Plan => (PermissionMode::Default, true),
            tier => (tier, false),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PermissionModeState(pub Option<PermissionMode>);

impl PermissionModeState {
    pub fn get(&self) -> PermissionMode {
        self.0.unwrap_or(PermissionMode::Default)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionRule {
    pub tool: String,
    /// None = 整工具规则；Some = 内容级规则，如 `npm run *`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub decision: RuleDecision,
    pub source: RuleSource,
}

/// 宿主对权限请求的应答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionResponse {
    Allow {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remember: Vec<PermissionUpdate>,
        /// 用户选中的选项 id（只有 [`AskPreview::Choice`] 会用到）。
        ///
        /// 空 = 这不是一次提问，或者用户没选任何一项。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        choice: Vec<String>,
    },
    Deny {
        /// 用户可以说明理由，会作为 tool_result 喂回模型。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_is_not_allow() {
        assert!(!PermissionResult::Passthrough.is_allow());
    }

    /// 权限档的线上写法：新旧数据里同一个字符串必须是同一个意思。
    ///
    /// 收成三档时改的是界面名，不是这些字符串。守着两件事：
    /// 1. 已经没有的两档（自动判危、编辑放行）读进来归到「自动」，而不是
    ///    解析失败 —— 会话索引是整份解析的，一个认不出的值就是整份作废。
    /// 2. `bypassPermissions` / `unattended` 写出去还是原来的字符串。把
    ///    「自动」写成别的名字、或者让 `bypassPermissions` 指向"什么都不问"，
    ///    都会让旧版本、旧数据悄悄换一档。
    #[test]
    fn 权限档的线上写法不变_旧的两档归入自动() {
        let read = |s: &str| serde_json::from_value::<PermissionMode>(serde_json::json!(s));
        for legacy in ["auto", "acceptEdits", "bypassPermissions"] {
            assert_eq!(
                read(legacy).ok(),
                Some(PermissionMode::BypassPermissions),
                "{legacy}"
            );
        }
        assert_eq!(read("unattended").ok(), Some(PermissionMode::Unattended));
        assert_eq!(read("default").ok(), Some(PermissionMode::Default));
        assert_eq!(read("plan").ok(), Some(PermissionMode::Plan), "旧索引里的规划");
        assert!(read("yolo").is_err(), "认不出的值不能悄悄落到某一档上");

        let written = |m: PermissionMode| serde_json::to_value(m).unwrap();
        assert_eq!(written(PermissionMode::BypassPermissions), "bypassPermissions");
        assert_eq!(written(PermissionMode::Unattended), "unattended");
        assert_eq!(written(PermissionMode::Default), "default");
    }

    /// 小模型判危能碰的询问：例行的（看不懂、例行同意、权限档兜底）。安全
    /// 发现、用户写的规则、hook、提问一样都不许。
    #[test]
    fn 小模型只判例行询问() {
        let routine = [
            DecisionReason::Unverifiable { what: "$X".into() },
            DecisionReason::Consent {
                what: "example.com".into(),
            },
            DecisionReason::Mode {
                mode: PermissionMode::BypassPermissions,
            },
        ];
        for r in routine {
            assert!(r.is_routine_ask(), "{r:?}");
        }
        let firm = [
            DecisionReason::SafetyCheck {
                safety: SafetyKind::ShellRc,
            },
            DecisionReason::Rule {
                source: RuleSource::User,
                pattern: "Bash(rm *)".into(),
            },
            DecisionReason::Hook { name: "h".into() },
            DecisionReason::UserChoice { remembered: false },
        ];
        for r in firm {
            assert!(!r.is_routine_ask(), "{r:?}");
            assert!(!r.yields_to_bypass(), "{r:?}");
        }
        // 权限档兜底的询问归小模型判，但不许被 bypass 压过 —— 压过就是
        // "没有沙箱也直接跑"。
        assert!(
            !DecisionReason::Mode {
                mode: PermissionMode::BypassPermissions
            }
            .yields_to_bypass()
        );
    }

    #[test]
    fn rule_source_priority_ordering() {
        // Policy 优先级最高（Ord 最小），User 最低。
        assert!(RuleSource::Policy < RuleSource::CliArg);
        assert!(RuleSource::CliArg < RuleSource::Local);
        assert!(RuleSource::Project < RuleSource::User);
    }

    /// 弹窗详情往返：summary 是词典键，Plain 是键、Raw 是原文，两者不能
    /// 在 JSON 里混成一个形状 —— 前端按 `kind` 决定查不查词典。
    #[test]
    fn permission_ask_roundtrips_with_ui_text() {
        let ask = PermissionAsk {
            tool_use_id: ToolUseId::from_raw("u1"),
            tool_name: "Bash".into(),
            summary: crate::ui_text!("tools.ask.runCommand", command = "npm test"),
            agent_label: Some("跑测试".into()),
            preview: AskPreview::Plain {
                text: crate::ui_text!("tools.bash.run", command = "npm test"),
            },
            suggestions: vec![],
            reason: DecisionReason::UserChoice { remembered: false },
        };
        let json = serde_json::to_value(&ask).unwrap();
        assert_eq!(json["summary"]["key"], "tools.ask.runCommand");
        assert_eq!(json["summary"]["args"]["command"], "npm test");
        assert_eq!(json["agent_label"], "跑测试");
        assert_eq!(json["preview"]["kind"], "plain");
        assert_eq!(json["preview"]["text"]["key"], "tools.bash.run");
        let back: PermissionAsk = serde_json::from_value(json).unwrap();
        assert_eq!(back, ask);

        let raw = AskPreview::Raw {
            text: "# 计划\n1. 改代码".into(),
        };
        let json = serde_json::to_value(&raw).unwrap();
        assert_eq!(json["kind"], "raw");
        assert_eq!(json["text"], "# 计划\n1. 改代码");
        assert_eq!(serde_json::from_value::<AskPreview>(json).unwrap(), raw);

        // 主对话自己的询问没有归属，字段整个不出现。
        let plain = PermissionAsk {
            agent_label: None,
            ..ask
        };
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("agent_label").is_none(), "{json}");
        assert_eq!(
            serde_json::from_value::<PermissionAsk>(json).unwrap(),
            plain
        );
    }
}
