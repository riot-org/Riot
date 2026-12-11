//! 宿主侧的权限闸：决策链算出 allow/ask/deny 之后，ask 那一支在这里
//! 落地 —— 弹窗、挂起回合（主 agent）或原地等待加超时（子 agent）、
//! 「自动」档的判危竞速，以及"总是允许"的落实。
//!
//! 从 session.rs 拆出来的独立职责。会话只负责在每轮开工时装配
//! [`HostGate`]（共享 rules/mode 的活引用），其余都发生在这里。
//! 决策本身在 `riot-permissions::decide` —— 这里不做任何 allow/deny
//! 的**判定**，只做"问用户"这个动作。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

use riot_permissions::RuleSet;
use riot_protocol::event::AgentEvent;
use riot_protocol::id::{IdGenerator, RequestId};
use riot_protocol::permission::{
    AskPreview, DecisionReason, GateOutcome, PendingAsk, PermissionAsk, PermissionContext,
    PermissionGate, PermissionMode, PermissionModeState, PermissionResponse, PermissionResult,
    PermissionRule, SafetyVerdict,
};
use riot_protocol::text::UiText;
use riot_protocol::tool::{FileSystem, Tool};
use riot_protocol::ui_text;

use crate::session::SessionSink;

/// 判危通过之后，等这么久再自动放行。
///
/// 存在的理由是防误触：弹窗不该在用户手指正落下的那一刻消失，把这次点击
/// 漏给底下的界面。它挡不住"看到弹窗、想两秒才点"—— 那时早放行了；挡的是
/// 判危结果和点击几乎同时到达的那一小段。
const CLASSIFY_GRACE: Duration = Duration::from_millis(200);

/// 一条挂着的询问：应答通道，加上给界面重建弹窗用的详情。
struct PendingEntry {
    /// `None` = 这条询问已经转成挂起（见 [`HostGate::ask`]），没人在原地等。
    /// 它留在表里只为接住"挂起记录交给会话之前"那一小段里的点击：同批
    /// 兄弟可能还要跑几分钟，卡片早就显示出来了。
    tx: Option<oneshot::Sender<PermissionResponse>>,
    detail: PermissionAsk,
    /// 到达序号。HashMap 不保序，快照按它排 —— 乱序重建会让弹窗
    /// 顺序和产生顺序对不上。
    seq: u64,
}

#[derive(Default)]
pub struct PendingAsks {
    map: Mutex<HashMap<String, PendingEntry>>,
    seq: AtomicU64,
    /// 转成挂起之后、交给会话之前收到的答案。会话接手挂起记录时取走。
    early: Mutex<HashMap<String, PermissionResponse>>,
}

impl PendingAsks {
    pub(crate) async fn insert(
        &self,
        id: String,
        tx: oneshot::Sender<PermissionResponse>,
        detail: PermissionAsk,
    ) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        self.map.lock().await.insert(
            id,
            PendingEntry {
                tx: Some(tx),
                detail,
                seq,
            },
        );
    }

    pub async fn resolve(&self, id: &str, response: PermissionResponse) -> bool {
        match self.map.lock().await.remove(id) {
            // 接收端已经走了（超时或取消）。不是错误 —— 用户在超时之后
            // 才点了按钮，这时候什么都不该发生。
            Some(PendingEntry { tx: Some(tx), .. }) => tx.send(response).is_ok(),
            // 已经转成挂起：答案先存着，会话接手挂起记录时取走。
            Some(PendingEntry { tx: None, .. }) => {
                self.early.lock().await.insert(id.to_owned(), response);
                true
            }
            None => false,
        }
    }

    /// 把一条询问标成"已转挂起"：应答通道撤掉，详情留着给快照。
    async fn mark_suspended(&self, id: &str) {
        if let Some(e) = self.map.lock().await.get_mut(id) {
            e.tx = None;
        }
    }

    /// 会话接手挂起记录：摘掉这些询问，交出交接前就收到的答案。
    pub(crate) async fn take_suspended(
        &self,
        ids: &[String],
    ) -> HashMap<String, PermissionResponse> {
        let mut map = self.map.lock().await;
        let mut early = self.early.lock().await;
        let mut out = HashMap::new();
        for id in ids {
            map.remove(id);
            if let Some(r) = early.remove(id) {
                out.insert(id.clone(), r);
            }
        }
        out
    }

    /// 一轮收场时，转了挂起却没交到会话手里的询问（挂起之后这一轮被
    /// 停止了）。摘掉并返回它们的 id，调用方告诉界面收起卡片。
    pub(crate) async fn drop_suspended(&self) -> Vec<String> {
        let mut map = self.map.lock().await;
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, e)| e.tx.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            map.remove(id);
        }
        let mut early = self.early.lock().await;
        for id in &ids {
            early.remove(id);
        }
        ids
    }

    async fn forget(&self, id: &str) {
        self.map.lock().await.remove(id);
    }

    /// 还在等回答的询问，按到达顺序。进会话快照（session.resume）——
    /// `permission_request` 事件只发一次，切走的界面靠这份快照把弹窗
    /// 重建出来，否则那次询问只能等到超时被拒。
    pub async fn snapshot(&self) -> Vec<PendingAsk> {
        let g = self.map.lock().await;
        let early = self.early.lock().await;
        let mut v: Vec<(u64, PendingAsk)> = g
            .iter()
            .filter(|(id, _)| !early.contains_key(*id))
            .map(|(id, e)| {
                (
                    e.seq,
                    PendingAsk {
                        request_id: RequestId::from_raw(id.clone()),
                        detail: e.detail.clone(),
                    },
                )
            })
            .collect();
        v.sort_by_key(|(seq, _)| *seq);
        v.into_iter().map(|(_, a)| a).collect()
    }

    pub(crate) async fn clear(&self) {
        self.map.lock().await.clear();
        self.early.lock().await.clear();
    }
}

/// 一次询问的全部内容，来自 [`PermissionResult::Ask`]。
///
/// 三个字段捆在一起传是因为它们同源:都由决策链在同一处算出。拆成
/// 三个参数散着传，就给了调用点"只带一部分、剩下的现编"的机会 ——
/// `reason` 曾经就是这么被写死成 `Mode` 的。
struct AskSpec {
    /// 弹窗标题。词典键 —— 翻译在前端做。
    message: UiText,
    suggestions: Vec<riot_protocol::permission::PermissionUpdate>,
    reason: DecisionReason,
}

/// 判危竞速的结果。
///
/// 有 [`RaceOutcome::Answered`] 这一支，是因为竞速会**消费**应答通道:
/// oneshot 的值取出来就没了,而 tokio 的 `Receiver` 在取空之后再 poll 是
/// panic。所以"用户先答了"不能表达成"继续等" —— 那个答案必须由这里带
/// 回调用方,由它直接兑现。
pub(crate) enum RaceOutcome {
    /// 分类器判它安全，自动放行。
    Classified(DecisionReason),
    /// 用户在竞速期间答了，答案在这里。
    Answered(PermissionResponse),
    /// 应答通道断了（发送端已经走了），没有人会再回答。
    Disconnected,
    /// 竞速没有结论，照常等用户。
    Pending,
}

impl RaceOutcome {
    fn from_recv(r: Result<PermissionResponse, oneshot::error::RecvError>) -> Self {
        match r {
            Ok(resp) => Self::Answered(resp),
            Err(_) => Self::Disconnected,
        }
    }
}

/// 宿主侧的权限闸。
///
/// 决策链算出 allow/ask/deny，这里负责 ask 那一支 —— 弹窗，然后挂起
/// 回合或原地等待（见 [`HostGate::suspendable`]）。
pub(crate) struct HostGate {
    pub(crate) sink: SessionSink,
    pub(crate) pending: Arc<PendingAsks>,
    pub(crate) ids: Arc<dyn IdGenerator>,
    pub(crate) ctx: PermissionContext,
    /// 和 Session.rules 是同一份。"总是允许"写进这里，同一轮内的
    /// 下一次调用立即生效。
    pub(crate) rules_live: Arc<Mutex<Vec<PermissionRule>>>,
    /// 和 Session.mode 是同一份：权限档。用户在轮次中间换了档，同一轮的
    /// 下一个工具调用就要按新档判定。
    pub(crate) mode_live: Arc<Mutex<PermissionMode>>,
    /// 和 Session.planning 是同一份：在不在规划。用户在 SwitchMode 的卡片上点了
    /// 「切换」，同一轮的下一个工具调用就要按新的工作方式判定。
    pub(crate) planning_live: Arc<Mutex<bool>>,
    pub(crate) cwd: std::path::PathBuf,
    /// 等用户回应的上限，来自配置。见 `crate::session` 的 ASK_TIMEOUT_RANGE。
    /// 只管不挂起的那几条闸（子 agent）。
    pub(crate) ask_timeout: Duration,
    /// 要问人时挂起回合而不是原地等。主 agent 的闸为 true；子 agent 的
    /// 循环状态只在内存里、挂不起来，它们拿一份 false 的（见
    /// [`HostGate::for_subagents`]），照旧原地等、照旧吃超时。
    pub(crate) suspendable: bool,
    /// 续跑回合里已经有答案的调用：tool_use_id → 用户的答案。命中的
    /// 调用不再过 hook 和决策链（挂起之前都过过了），直接按答案放行或拒绝。
    pub(crate) preanswered: std::sync::Mutex<HashMap<String, PermissionResponse>>,
    /// PreToolUse hooks。deny 一票否决、ask 强制询问、allow 只把
    /// "要问"升级成"放行" —— 内置决策链的 Deny 不可被 hook 压过。
    pub(crate) hooks: Arc<crate::hooks::HookEngine>,
    /// 「自动」档的判危分类器。没配便宜档模型时是
    /// [`riot_protocol::permission::NoClassifier`]（永远 Hold），
    /// 该问的照常弹给用户 —— 不会静默放行。
    pub(crate) classifier: Arc<dyn riot_protocol::permission::SafetyClassifier>,
    /// 弹窗预览要读盘：Delete 的预览是**要删掉的正文**前若干行，只给
    /// 路径等于让用户盲签。和工具用的是同一个抽象，不在这里直接碰 std::fs。
    pub(crate) fs: Arc<dyn FileSystem>,
}

#[async_trait::async_trait]
impl PermissionGate for HostGate {
    async fn check(
        &self,
        tool: &dyn Tool,
        input: &serde_json::Value,
        tool_use_id: &riot_protocol::id::ToolUseId,
        cancel: &CancellationToken,
    ) -> GateOutcome {
        // 续跑：这次调用挂起时用户已经答了。hook 和决策链都在挂起之前跑过，
        // 输入也是那时的最终输入 —— 再跑一遍可能问出第二张卡。
        let answered = self
            .preanswered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tool_use_id.as_str());
        if let Some(answer) = answered {
            return self.apply_answer(tool, input, answer).await;
        }

        // ── PreToolUse hooks 先跑 ────────────────────────────────
        // 聚合规则照 CC：deny > ask > allow。deny 直接拒（不再走决策链，
        // 理由发回模型让它换个做法）；ask / allow 记下来和决策链的结果
        // 合成。
        //
        // `[约束]` hook 的 allow **只能免掉例行询问**（Consent /
        // Unverifiable / 模式引起的那些），压不过三样东西：决策链的
        // Deny、安全检查（SafetyCheck，对 bypass 都免疫）、以及用户
        // 自己写的 ask 规则。否则一行 hooks.json 就等于把整套安全
        // 检查关掉 —— 而 hooks.json 是项目目录里的文件，clone 别人的
        // 仓库就可能带一个。
        let mut hook_allow = false;
        let mut hook_ask: Option<String> = None;
        let mut rewritten: Option<serde_json::Value> = None;
        if self.hooks.has_pre_tool_use() {
            for o in self
                .hooks
                .pre_tool_use(tool.name(), input, tool_use_id.as_str())
                .await
            {
                match o {
                    crate::hooks::Outcome::Block { reason } => {
                        return GateOutcome::Deny {
                            message: format!("PreToolUse hook 拒绝了这次调用：{reason}"),
                        };
                    }
                    crate::hooks::Outcome::Ask { reason } => hook_ask = Some(reason),
                    crate::hooks::Outcome::Allow => hook_allow = true,
                    crate::hooks::Outcome::Rewrite { input } => rewritten = Some(input),
                    crate::hooks::Outcome::Context { .. } => {}
                }
            }
        }
        // 改写后的输入从这里开始就是"这次调用"本身：判定、弹窗预览、
        // 最终执行都用它。判定看旧输入而执行跑新输入 = 按 A 授权执行 B。
        let input: &serde_json::Value = rewritten.as_ref().unwrap_or(input);

        // 每次都从共享状态取最新规则和模式，不用构建时的快照 —— 快照
        // 意味着"总是允许"和"批准计划切模式"都要到下一轮才生效。
        //
        // `ctx.rules` 也要换：Bash（前缀规则）、WebFetch / BrowserNavigate（域名）、
        // 机密确认（`SecretUse`）在工具自己的 check_permissions 里读的是它，
        // 不换的话这一轮里点的"总是允许"对它们不生效，同一张卡反复弹。
        let live_rules = self.rules_live.lock().await.clone();
        let rules = RuleSet::new(live_rules.clone());
        let mut ctx = self.ctx.clone();
        ctx.rules = live_rules;
        ctx.mode = PermissionModeState(Some(*self.mode_live.lock().await));
        ctx.planning = *self.planning_live.lock().await;

        let decided = riot_permissions::decide(tool, input, &ctx, &rules);

        // hook 要求强制询问：除非决策链本来就要拒，一律改成问用户。
        let outcome = if let Some(reason) =
            hook_ask.filter(|_| !matches!(decided, PermissionResult::Deny { .. }))
        {
            let spec = AskSpec {
                message: ui_text!("tools.ask.hook", reason = reason),
                suggestions: vec![],
                reason: DecisionReason::Hook {
                    name: "PreToolUse".into(),
                },
            };
            self.ask(tool, input, tool_use_id, cancel, spec).await
        } else {
            match decided {
                PermissionResult::Allow { updated_input, .. } => {
                    GateOutcome::Allow { updated_input }
                }

                PermissionResult::Deny { message, .. } => GateOutcome::Deny { message },

                // Passthrough 到这里说明决策链没能定性。收敛成询问，不是放行 ——
                // 「不知道该不该」和「可以」是两回事。
                PermissionResult::Passthrough if hook_allow => GateOutcome::Allow {
                    updated_input: None,
                },
                PermissionResult::Passthrough => {
                    let spec = AskSpec {
                        message: ui_text!("tools.ask.confirm"),
                        suggestions: vec![],
                        reason: DecisionReason::Unverifiable {
                            what: tool.name().to_owned(),
                        },
                    };
                    self.ask(tool, input, tool_use_id, cancel, spec).await
                }

                PermissionResult::Ask {
                    message,
                    suggestions,
                    reason,
                } => {
                    if hook_allow && hook_may_skip_ask(&reason) {
                        GateOutcome::Allow {
                            updated_input: None,
                        }
                    } else {
                        let spec = AskSpec {
                            message,
                            suggestions,
                            reason,
                        };
                        self.ask(tool, input, tool_use_id, cancel, spec).await
                    }
                }
            }
        };

        // hook 的改写要跟到执行那一步。权限层自己也可能改写（给命令补
        // 安全 flag），那份更靠后、基于改写后的输入算出来的，优先。
        match (outcome, rewritten) {
            (
                GateOutcome::Allow {
                    updated_input: None,
                },
                Some(r),
            ) => GateOutcome::Allow {
                updated_input: Some(r),
            },
            (other, _) => other,
        }
    }
}

/// PreToolUse hook 的 allow 能不能免掉这次询问。
///
/// 能：例行询问（陌生域名的同意、静态分析看不懂的命令、模式引起的确认）
/// —— 这正是 hook 存在的意义，"我这个项目里这类操作没问题"。
///
/// 不能：安全检查（写 SSH 配置、凭证文件、命令注入……对 bypass 都免疫，
/// 更不该被一个脚本压过）和用户自己写的 ask 规则（那是用户明确要求
/// "这个必须问我"，脚本无权替他改主意）。
///
/// 也不能：提问（`UserChoice`，即 `AskUserQuestion` 的选项卡）。这不是
/// 信任问题 —— hook 的 allow 回答不了一道选择题。跳过卡片的话工具拿着
/// 空选择跑，必然以"没有收到用户的选择"失败。
pub(crate) fn hook_may_skip_ask(reason: &DecisionReason) -> bool {
    !matches!(
        reason,
        DecisionReason::SafetyCheck { .. }
            | DecisionReason::Rule { .. }
            | DecisionReason::UserChoice { .. }
    )
}

/// 把用户选中的选项写进工具输入，交给 `AskUserQuestion` 读。
///
/// 走 `updated_input` 而不是另开一条通道：权限层本来就有改写输入的权力
/// （给命令补安全 flag 用的就是它），提问的答案是同一件事的另一种用法。
///
/// 返回 None = 不改输入。空选择必须走这条路：普通的"允许一次"也经过这里，
/// 给每个工具都塞一个空的 `__chosen` 字段会让工具入参多出一个没人要的键。
pub(crate) fn inject_choice(
    input: &serde_json::Value,
    choice: Vec<String>,
) -> Option<serde_json::Value> {
    if choice.is_empty() {
        return None;
    }
    let mut v = input.clone();
    // 非对象的输入没法插字段。走到这里说明工具入参不成形，validate_input
    // 会在后面把它拦下 —— 这里静默不改，不要 panic。
    let obj = v.as_object_mut()?;
    obj.insert(
        riot_tools::tools::ask::CHOSEN_KEY.to_owned(),
        serde_json::Value::Array(choice.into_iter().map(serde_json::Value::String).collect()),
    );
    Some(v)
}

/// 落实"总是允许"里的 AddRule 建议。SetMode 在 [`HostGate::remember`]
/// 处理（要碰会话的 mode_live 和事件通道）；AddWorkingDirectory 仍然
/// 明确不支持 —— 扩围栏牵动的状态面更大，明确不支持好过半支持。
pub(crate) fn apply_remember(
    rules: &mut Vec<PermissionRule>,
    updates: Vec<riot_protocol::permission::PermissionUpdate>,
) {
    for u in updates {
        if let riot_protocol::permission::PermissionUpdate::AddRule {
            tool,
            pattern,
            decision,
            ..
        } = u
        {
            let rule = PermissionRule {
                tool,
                pattern,
                decision,
                source: riot_protocol::permission::RuleSource::Session,
            };
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
    }
}

impl HostGate {
    /// 给子 agent 用的那份：共享规则、模式、待答表，但不挂起 —— 子 agent
    /// 的循环状态只在内存里，挂起了也续不回去。它们照旧原地等、照旧吃
    /// `ask_timeout`。
    pub(crate) fn for_subagents(&self) -> HostGate {
        HostGate {
            sink: self.sink.clone(),
            pending: Arc::clone(&self.pending),
            ids: Arc::clone(&self.ids),
            ctx: self.ctx.clone(),
            rules_live: Arc::clone(&self.rules_live),
            mode_live: Arc::clone(&self.mode_live),
            planning_live: Arc::clone(&self.planning_live),
            cwd: self.cwd.clone(),
            ask_timeout: self.ask_timeout,
            suspendable: false,
            preanswered: Default::default(),
            hooks: Arc::clone(&self.hooks),
            classifier: Arc::clone(&self.classifier),
            fs: Arc::clone(&self.fs),
        }
    }

    /// 续跑回合开工前，把用户的答案按 tool_use_id 挂上。
    pub(crate) fn preanswer(&self, answers: HashMap<String, PermissionResponse>) {
        self.preanswered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(answers);
    }

    async fn remember(&self, updates: Vec<riot_protocol::permission::PermissionUpdate>) {
        if updates.is_empty() {
            return;
        }
        // 工作方式 / 权限档的切换先落。用户在 SwitchMode 的卡片上点「切换」
        // 之后，模型的**下一个**工具调用就要按新的判定 —— check() 每次都从
        // mode_live / planning_live 现读，这里写完立即可见。
        for u in &updates {
            use riot_protocol::permission::PermissionUpdate;
            let changed = match u {
                // 进 / 出规划。权限档不动：那是用户的事。
                PermissionUpdate::SetPlanning { on, .. } => {
                    *self.planning_live.lock().await = *on;
                    true
                }
                // 旧写法：规划挤在权限档里。`Plan` 当成"进规划"，别的是换档。
                PermissionUpdate::SetMode { mode, .. } => {
                    if *mode == PermissionMode::Plan {
                        *self.planning_live.lock().await = true;
                    } else {
                        *self.mode_live.lock().await = *mode;
                    }
                    true
                }
                _ => false,
            };
            if changed {
                let mode = *self.mode_live.lock().await;
                let planning = *self.planning_live.lock().await;
                tracing::info!(?mode, planning, "工作方式已切换（用户在卡片上同意）");
                // 告诉界面。不发的话 composer 还显示「规划模式」，而内核
                // 已经放行编辑 —— 显示得比实际更严是最坏的一种错。
                let _ = self.sink.send(AgentEvent::ModeChanged { mode, planning });
            }
        }
        apply_remember(&mut *self.rules_live.lock().await, updates);
    }

    // 等用户回应用的是真实时钟。禁用列表针对的是内核逻辑 —— 那里的时间
    // 必须可控才能做黄金回放；这里等的是人，回放里根本走不到。
    #[allow(clippy::disallowed_methods)]
    async fn ask(
        &self,
        tool: &dyn Tool,
        input: &serde_json::Value,
        tool_use_id: &riot_protocol::id::ToolUseId,
        cancel: &CancellationToken,
        // `[约束]` `reason` 必须原样来自决策链，不能在这里现编。
        // 曾经这里写死成 `Mode`，于是所有弹窗都自称"由权限模式决定"，
        // 用户看到的解释和实际原因无关：明明是写 `~/.zshrc` 触发的安全
        // 检查，弹窗说的却是模式。那种解释比没有解释更糟 —— 它把人引向
        // 去改模式设置，而改了也没用。
        spec: AskSpec,
    ) -> GateOutcome {
        let request_id = self.ids.next_id("ask");
        // 判危要看这个理由（它是安全边界的判据），而下面它会被 move 进
        // PermissionAsk —— 先留一份。
        let reason = spec.reason.clone();
        let (tx, rx) = oneshot::channel();

        let ask = PermissionAsk {
            tool_use_id: tool_use_id.clone(),
            tool_name: tool.name().to_owned(),
            summary: spec.message,
            // 后台子 agent 的工具带归属（见 subagent::Attributed）；前端拿它
            // 画"后台任务「x」"前缀。summary 是词典键，拼不进去。
            agent_label: tool.agent_label().map(str::to_owned),
            preview: preview_of(tool, input, &self.cwd, self.fs.as_ref()).await,
            suggestions: spec.suggestions,
            reason: spec.reason,
        };
        // 详情和应答通道一起挂着：事件只发一次，界面切走再切回时靠
        // session.resume 的快照重建弹窗（见 PendingAsks::snapshot）。
        self.pending
            .insert(request_id.clone(), tx, ask.clone())
            .await;
        // 挂起记录里也要一份（续跑前界面靠它重建卡片）。
        let ask_detail = ask.clone();

        let sent = self.sink.send(AgentEvent::PermissionRequest {
            request_id: RequestId::from_raw(request_id.clone()),
            detail: Box::new(ask),
        });

        if sent.is_err() {
            self.pending.forget(&request_id).await;
            return GateOutcome::Deny {
                message: "无法向用户请求授权（界面已断开），本次操作未执行".into(),
            };
        }

        // 切模式的询问不吃普通询问的超时：它是"这活要不要先规划"这个决定
        // 本身，用户可能正在读模型给的理由、或者刚离开一会儿 —— 普通超时
        // 默认才 60 秒，到点按拒绝处理的话，模型会在没人点头的情况下直接
        // 把一个大改动做下去，而这正是它建议先规划的原因。上限一小时兜底
        //（人真的走了不能让轮次永远挂着）。
        //
        // 提问（AskUserQuestion）不设超时，和 Claude Code 一样一直等到用户
        // 回答或中断：超时按拒绝是为了"等不到人就别做"这条安全默认，而提问
        // 本身什么都不做，多等没有任何风险；到点作废只会把选项卡换成一段
        // 文字，白丢交互。中断（cancel）照样能随时结束它。
        let timeout = if tool.name() == "AskUserQuestion" {
            None
        } else if tool.name() == riot_tools::tools::names::SWITCH_MODE {
            Some(Duration::from_secs(3600))
        } else {
            Some(self.ask_timeout)
        };

        // 这里等的是**用户**，用真实时钟而不是注入的 Clock。黄金回放里
        // 走不到这条路径（那些用例不弹窗），注入只会多一层没人用的间接。
        //
        // 「自动」档下弹窗和判危并行跑，先有结果的算（见 classify_race）。
        tokio::pin!(rx);
        let answer = match self
            .classify_race(tool, input, &reason, &mut rx, cancel)
            .await
        {
            RaceOutcome::Classified(verdict) => {
                self.pending.forget(&request_id).await;
                // 告诉界面这个弹窗作废了，理由是分类器 —— 不发的话它挂在
                // 那里，用户点"允许"毫无反应（操作早就放行并跑完了）。
                self.resolved(&request_id, verdict);
                return GateOutcome::Allow {
                    updated_input: None,
                };
            }

            // `[约束]` 用户的答案已经从通道里取出来了，这里必须直接消费它。
            //
            // 回归：这一支曾经和 Pending 一样返回"继续等"，于是下面又对同一个
            // receiver `timeout(&mut rx)` poll 了一次 —— 而 oneshot 取空之后
            // 再 poll 是 `panic!("called after complete")`，不是返回 Err。
            // 触发条件很日常:「自动」档 + Bash 这类实现了 classifier_input 的
            // 工具 + 用户在判危模型返回之前点了"允许"。那一 panic 会让整轮
            // 连 Done 都发不出去，会话永久卡在"忙"。
            RaceOutcome::Answered(resp) => resp,

            RaceOutcome::Disconnected => {
                return GateOutcome::Deny {
                    message: "授权请求没有得到回应，本次操作未执行".into(),
                };
            }

            // 主 agent：不在原地等。卡片已经发出去了，回合停下，用户答完再
            // 续跑（见 riot_protocol::suspend）。询问留在表里（撤掉应答通道），
            // 接住挂起记录交给会话之前的那一小段里的点击。
            RaceOutcome::Pending if self.suspendable => {
                self.pending.mark_suspended(&request_id).await;
                return GateOutcome::Suspend {
                    ask: Box::new(riot_protocol::suspend::SuspendedAsk {
                        request_id: RequestId::from_raw(request_id),
                        detail: ask_detail,
                        input: input.clone(),
                    }),
                };
            }

            RaceOutcome::Pending => {
                let waited = tokio::select! {
                    r = async {
                        match timeout {
                            Some(d) => tokio::time::timeout(d, &mut rx).await,
                            None => Ok((&mut rx).await),
                        }
                    } => r,
                    _ = cancel.cancelled() => {
                        self.pending.forget(&request_id).await;
                        self.resolved(&request_id, DecisionReason::UserChoice { remembered: false });
                        return GateOutcome::Deny { message: "用户已中断，本次操作未执行".into() };
                    }
                };

                match waited {
                    Ok(Ok(resp)) => resp,
                    Ok(Err(_)) => {
                        return GateOutcome::Deny {
                            message: "授权请求没有得到回应，本次操作未执行".into(),
                        };
                    }
                    Err(_) => {
                        self.pending.forget(&request_id).await;
                        // 告诉界面这个弹窗已经作废。不发的话它会一直挂在那里，
                        // 用户点"允许"也不会有任何反应 —— 操作早就被拒绝了。
                        self.resolved(&request_id, DecisionReason::Timeout);
                        // `[约束]` 超时按拒绝处理。见 crate::session 里
                        // ASK_TIMEOUT_RANGE 的注释。
                        //
                        // 走到这里 timeout 必然是 Some（None 不会超时）。
                        let secs = timeout.map_or(0, |d| d.as_secs());
                        let message = if tool.name() == riot_tools::tools::names::REQUEST_ENV {
                            format!(
                                "等了 {} 秒没有人填写表单。不要立刻再要一次 —— 用普通回复说明缺哪些\
                                 变量、去哪里拿，告诉用户可以在设置 → 环境变量里配好，然后停下来等他。",
                                secs
                            )
                        } else {
                            format!(
                                "等待授权超过 {} 秒，本次操作未执行。如果仍然需要，请重新提出。",
                                secs
                            )
                        };
                        return GateOutcome::Deny { message };
                    }
                }
            }
        };

        self.apply_answer(tool, input, answer).await
    }

    /// 用户的答案 → 闸的结论。原地等到的答案和续跑时带来的答案共用这一份：
    /// 落实"总是允许"、把选项写进输入、按工具定制拒绝措辞，两条路不会分叉。
    pub(crate) async fn apply_answer(
        &self,
        tool: &dyn Tool,
        input: &serde_json::Value,
        answer: PermissionResponse,
    ) -> GateOutcome {
        match answer {
            PermissionResponse::Allow { remember, choice } => {
                self.remember(remember).await;
                GateOutcome::Allow {
                    updated_input: inject_choice(input, choice),
                }
            }
            PermissionResponse::Deny { message } => GateOutcome::Deny {
                message: match message.as_deref().map(str::trim) {
                    Some(m) if !m.is_empty() => format!("用户拒绝了这次操作：{m}"),
                    // 切模式被拒不是"换个做法再试"：用户就是不想换。措辞
                    // 对照 Cursor（"Do not attempt to switch modes again"）——
                    // 不说这句的话，模型下一步多半是再建议一次。
                    // 跳过表单不是"换个做法"：用户这次不想填。最要紧的是别让
                    // 模型转头在对话里要 —— 那正是这张表单要防的。
                    _ if tool.name() == riot_tools::tools::names::REQUEST_ENV => {
                        "The user skipped the form and did not provide these variables. Do not \
                         ask for them in the chat. Skip the steps that need them, finish what you \
                         can, and say in your reply which variables are missing; the user can add \
                         them later in Settings → Environment Variables."
                            .to_owned()
                    }
                    _ if tool.name() == riot_tools::tools::names::SWITCH_MODE => {
                        "The user declined the mode switch. Do not suggest switching again in \
                         this conversation; stay in the current mode and carry out the request \
                         as asked."
                            .to_owned()
                    }
                    _ => "用户拒绝了这次操作。换一种方式，或者问清楚再动手。".to_owned(),
                },
            },
        }
    }

    /// 「自动」档：判危与弹窗竞速。
    ///
    /// `[约束]` 竞速期间从 `rx` 里取出来的答案必须由 [`RaceOutcome::Answered`]
    /// 交回调用方。丢掉它（哪怕只是 `_ = &mut *rx`）会留下两个坑:调用方
    /// 会再 poll 一次已经取空的 oneshot —— 那是 panic 不是 Err；就算不
    /// panic，用户明明点了"允许"，最后收到的也是"没有得到回应"。
    ///
    /// 三道闸都不满足时返回 [`RaceOutcome::Pending`]，调用方照常等用户。
    ///
    /// # 三道闸
    ///
    /// 1. **权限档**：只有「自动」（[`PermissionMode::BypassPermissions`]）。
    ///    「每次询问」的人就是要自己看每一个；「全部放行」根本不会问到这里。
    ///    「自动」平时也问不到这里（例行询问在决策链里就放行了），问到这里的
    ///    例行询问只有一种来历：这个会话没有沙箱，命令没有东西兜着。
    /// 2. **理由**：只有例行询问（`is_routine_ask()`）。安全检查、用户亲手写
    ///    的 ask 规则、hook、提问对它免疫。**这是小模型判危的安全边界。**
    /// 3. **工具**：只有覆盖了 `classifier_input()` 的工具。没覆盖的返回
    ///    None，等于"这个工具不打算被自动判"，照常问人。
    ///
    /// # 宽限期
    ///
    /// 拿到 Safe 之后不立刻放行，先等 [`CLASSIFY_GRACE`]。这段时间里用户
    /// 的答案仍然优先 —— 弹窗不会在他手指正落下时消失，把点击漏给底下的
    /// 界面。它挡不住"用户看到弹窗、想了两秒才点"（那时早放行了），挡的是
    /// 判危结果和点击几乎同时到达的那一小段。
    #[allow(clippy::disallowed_methods)]
    pub(crate) async fn classify_race(
        &self,
        tool: &dyn Tool,
        input: &serde_json::Value,
        reason: &DecisionReason,
        rx: &mut std::pin::Pin<&mut oneshot::Receiver<PermissionResponse>>,
        cancel: &CancellationToken,
    ) -> RaceOutcome {
        if *self.mode_live.lock().await != PermissionMode::BypassPermissions {
            return RaceOutcome::Pending;
        }
        // 这一行是安全边界。改成 `true` 会让便宜档模型能替用户批准写 SSH
        // 密钥和 shell 启动脚本 —— 而全套测试里只有守着它的那几个会红。
        if !reason.is_routine_ask() {
            return RaceOutcome::Pending;
        }
        let Some(what) = tool.classifier_input(input) else {
            return RaceOutcome::Pending;
        };

        let verdict = tokio::select! {
            v = self.classifier.judge(tool.name(), &what) => v,
            // 用户先答了：判危白跑，把他的答案原样交回去。
            r = &mut *rx => return RaceOutcome::from_recv(r),
            _ = cancel.cancelled() => return RaceOutcome::Pending,
        };

        let SafetyVerdict::Safe { confidence } = verdict else {
            return RaceOutcome::Pending;
        };

        // 宽限期。用户在这段时间里答了就算他的。
        tokio::select! {
            r = &mut *rx => return RaceOutcome::from_recv(r),
            _ = tokio::time::sleep(CLASSIFY_GRACE) => {}
        }

        tracing::info!(
            tool = tool.name(),
            confidence,
            "判危通过，自动放行"
        );
        RaceOutcome::Classified(DecisionReason::Classifier { confidence })
    }

    /// 通知界面某个权限请求已经作废。发送失败无所谓 —— 那说明界面已经断开。
    fn resolved(&self, request_id: &str, reason: DecisionReason) {
        let _ = self.sink.send(AgentEvent::PermissionResolved {
            request_id: RequestId::from_raw(request_id.to_owned()),
            reason,
        });
    }
}

/// 弹窗预览：把工具入参变成用户看得懂的形状。
///
/// 只有 Delete 一支要读盘（要删的正文还在磁盘上，入参里没有）；其余都从
/// 入参现算。读不到就退回只有路径的预览，不因此拒绝弹窗。
pub(crate) async fn preview_of(
    tool: &dyn Tool,
    input: &serde_json::Value,
    cwd: &std::path::Path,
    fs: &dyn FileSystem,
) -> AskPreview {
    match tool.name() {
        "Bash" => AskPreview::Command {
            command: input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned(),
            cwd: cwd.to_path_buf(),
        },
        "Write" => {
            let content = input
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let (preview, lines, truncated) = head_lines(content);
            AskPreview::FileWrite {
                path: tool.target_path(input).unwrap_or_default(),
                bytes: content.len() as u64,
                preview,
                lines,
                truncated,
            }
        }
        // 要删的正文不在入参里，得去盘上读。读不到（刚被别人删了、超过
        // 切片上限不值得读、二进制）就只给路径 —— 工具的 validate_input
        // 本来会把目录 / 二进制拦在弹窗之前，这里只是兜底。
        name if name == riot_tools::tools::names::DELETE => {
            let path = tool.target_path(input).unwrap_or_default();
            let abs = if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(&path)
            };
            let content = match fs.metadata(&abs).await {
                Ok(m) if !m.is_dir && m.len <= crate::checkpoint::MAX_SNAPSHOT_BYTES as u64 => fs
                    .read(&abs)
                    .await
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let (preview, lines, truncated) = head_lines(&content);
            AskPreview::FileDelete {
                path,
                preview,
                lines,
                truncated,
            }
        }
        "Edit" => AskPreview::FileEdit {
            path: tool.target_path(input).unwrap_or_default(),
            diff: format!(
                "- {}\n+ {}",
                input
                    .get("old_string")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                input
                    .get("new_string")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
            ),
        },
        // 模型主动提的问题：把选项原样交给界面渲染成对话里的选项卡。
        // 拆不出来（参数不成形）就退回普通描述 —— validate_input 会在
        // 权限之后把它拦下，这里不该因为参数坏了就崩。
        "AskUserQuestion" => riot_tools::tools::ask::preview_parts(input).map_or_else(
            || AskPreview::Plain {
                text: tool.describe(input),
            },
            |(question, options, allow_multiple)| AskPreview::Choice {
                question,
                options,
                allow_multiple,
            },
        ),
        // 要环境变量：渲染成对话里的表单。值由表单直接存进设置，不经过
        // 这条通道（见 AskPreview::EnvVars）。参数不成形同上，退回描述。
        name if name == riot_tools::tools::names::REQUEST_ENV => {
            riot_tools::tools::env::preview_parts(input).map_or_else(
                || AskPreview::Plain {
                    text: tool.describe(input),
                },
                |(reason, vars, group)| AskPreview::EnvVars { reason, vars, group },
            )
        }
        // 切模式的卡片显示模型给的**理由原文**（"改动面大，先定方案"）——
        // 用户按它决定切不切。原文是模型写的，走 Raw（不查词典）；没给理由
        // 时退回工具描述那句（validate_input 本该把空理由拦在前面）。
        name if name == riot_tools::tools::names::SWITCH_MODE => {
            match riot_tools::tools::mode::explanation_of(input) {
                Some(text) => AskPreview::Raw { text },
                None => AskPreview::Plain {
                    text: tool.describe(input),
                },
            }
        }
        _ => AskPreview::Plain {
            text: tool.describe(input),
        },
    }
}

/// 正文前若干行给弹窗：`(预览, 总行数, 是否截断)`。
///
/// 前 40 行够看清"是个什么东西"，又不至于把整个文件铺进弹窗。Write 和
/// Delete 共用 —— 两边的口径（行数怎么数、截到哪）必须一致。
fn head_lines(content: &str) -> (String, u64, bool) {
    const MAX_LINES: usize = 40;
    let total = content.lines().count();
    let preview = content
        .lines()
        .take(MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    (preview, total as u64, total > MAX_LINES)
}
