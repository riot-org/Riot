//! 跑一轮：开轮前的装配（provider、插件、hooks、沙箱、权限闸、工具、调度器）、会话开头的前导、收尾与唤醒。

use super::*;

/// 轮次收场时队列里还躺着后台任务通知：要不要就地唤起新的一轮送进去。
///
/// 只有**模型正常说完**（`Completed`）的轮次才唤。其余一律攒进
/// `pending_notices` 等下一轮开工：
/// - 用户按停止（`Aborted` / `AbortedTools`）—— 他多半要改说法，这时冒出
///   一轮"收到通知"是在抢话（ARCHITECTURE.md §7.6 的约束）；
/// - 出错（`Error`，以及 `run_inner` 本身失败）—— 再唤一轮多半原样再错；
/// - 跑满步数（`MaxTurns`）/ stop hook 拦下 —— 那是要用户拿主意的收场，
///   不该被一条通知顺手续上；
/// - 没等到 `Done`（事件通道断了）—— 界面那头已经没人在听。
///
/// 纯函数：这个判定改错的表现是"用户刚按停止它又自己开口"或"子 agent
/// 跑完了主 agent 不接手"，两头都不报错，值得单独钉住。
pub(super) fn leftover_notices_wake(
    result: &Result<Option<riot_protocol::event::TerminalReason>, UiError>,
) -> bool {
    matches!(
        result,
        Ok(Some(riot_protocol::event::TerminalReason::Completed))
    )
}

pub(super) fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// 把本轮的外部工具（MCP、Skill、ReloadConfig）并进工具清单。开轮和上下文
/// 明细共用。
///
/// `[约束]` 撞名的外部工具**跳过并告警**，不能 panic —— 内置工具重名
/// 是代码错误（注册表的 expect 管它），外部工具重名是**用户配置**引起
/// 的（两个 MCP 服务器的 id 消毒后相同），配置错误不能把应用带崩。
pub(super) fn merge_extra_tools(tools: &mut Vec<Arc<dyn Tool>>, extra: Vec<Arc<dyn Tool>>) {
    let mut names: std::collections::HashSet<String> = tools
        .iter()
        .flat_map(|t| {
            std::iter::once(t.name().to_owned()).chain(t.aliases().iter().map(|a| (*a).to_owned()))
        })
        .collect();
    for t in extra {
        if names.insert(t.name().to_owned()) {
            tools.push(t);
        } else {
            tracing::warn!(tool = %t.name(), "外部工具与已有工具重名，本轮跳过它");
        }
    }
}

/// 新 MCP 工具续轮的开场通知：告诉模型哪些服务器的工具到了、接着干。
///
/// 只列服务器不列工具：一个服务器几十个工具，全列出来就是把延迟加载
/// 省下的上下文又花回去 —— 模型要用时 ToolSearch 按服务器名就能捞到。
/// 合成消息、只带 system reminder，界面不画成用户气泡。
pub(super) fn mcp_reloaded_notice(
    id: MessageId,
    before: &[Arc<dyn Tool>],
    fresh: &[Arc<dyn Tool>],
) -> Message {
    let old: std::collections::HashSet<&str> = before.iter().map(|t| t.name()).collect();
    let mut servers: Vec<&str> = fresh
        .iter()
        .map(|t| t.name())
        .filter(|n| !old.contains(n))
        .filter_map(|n| n.strip_prefix("mcp__")?.split("__").next())
        .collect();
    servers.sort_unstable();
    servers.dedup();
    let text = format!(
        "MCP servers were reloaded during the previous turn. Their tools are available from \
         this turn on (newly connected: {}; load them with ToolSearch, e.g. query \"+<server> \
         ...\", if they are deferred). This turn was started automatically — the user has not \
         said anything new. Pick up the task you were working on before the reload, using the \
         new tools, without asking the user to repeat their request.",
        if servers.is_empty() {
            "(see tool list)".to_owned()
        } else {
            servers.join(", ")
        },
    );
    Message::User {
        id,
        content: vec![UserContent::Attachment(Attachment::SystemReminder { text })],
        meta: MessageMeta {
            synthetic: true,
            ..Default::default()
        },
    }
}

/// Task 工具通向会话的那条 Weak 引用（见 [`crate::subagent::TaskHost`]）。
///
/// 会话没了（被删、内核在关）就什么都不做：后台子 agent 的收尾撞上一个
/// 已经不存在的会话，正确的反应是安静地丢弃，而不是把结果塞进别处。
pub(super) struct SessionTaskHost {
    pub(super) session: std::sync::Weak<Session>,
}

#[async_trait::async_trait]
impl crate::subagent::TaskHost for SessionTaskHost {
    async fn deliver(&self, notice: Message) {
        match self.session.upgrade() {
            Some(s) => s.deliver_task_notice(notice).await,
            None => tracing::info!("会话已不在，丢弃后台任务通知"),
        }
    }

    async fn fork_job(
        &self,
        agent_id: &riot_protocol::id::AgentId,
        title: &str,
        prompt: &str,
        fork_call: &riot_protocol::id::ToolUseId,
    ) -> Result<crate::subagent::Job, String> {
        match self.session.upgrade() {
            Some(s) => s.fork_job(agent_id, title, prompt, fork_call).await,
            None => Err("会话已不在，不能分叉。".into()),
        }
    }
}

/// Bash `run_in_background` 通向会话的那一头（见 [`riot_protocol::jobs`]）。
///
/// 命令登记进子 agent 的同一张登记表（类型 `shell`）：后台任务面板、停止键、
/// 关会话时一并取消，全都现成。结束时的通知走 [`Session::deliver_task_notice`]
/// —— 会话在跑就排进插话队列，空闲就唤起新的一轮。
///
/// 抓 `Weak`，理由同 [`SessionTaskHost`]：工具注册表在会话里。
pub(super) struct SessionJobs {
    pub(super) tasks: Arc<crate::tasks::BackgroundTasks>,
    pub(super) session: std::sync::Weak<Session>,
    pub(super) ids: Arc<dyn IdGenerator>,
    pub(super) clock: Arc<dyn riot_protocol::tool::Clock>,
}

impl riot_protocol::jobs::BackgroundJobs for SessionJobs {
    fn spawn(
        &self,
        spec: riot_protocol::jobs::JobSpec,
        run: riot_protocol::jobs::JobRun,
    ) -> Result<String, String> {
        use riot_protocol::task::{BackgroundTaskStatus, BackgroundTaskView};

        let id = riot_protocol::id::AgentId::from_raw(self.ids.next_id("job"));
        let cancel = CancellationToken::new();
        self.tasks.start(
            BackgroundTaskView {
                id: id.clone(),
                title: spec.title.clone(),
                kind: crate::subagent::Kind::Shell.as_str().to_owned(),
                model: String::new(),
                background: true,
                tool_use_id: spec.tool_use_id.clone(),
                parent: None,
                status: BackgroundTaskStatus::Running,
                // 面板那一行显示命令本身：命令没有"正在做什么"可直播。
                activity: riot_protocol::ui_text!(
                    "kernel.task.activity.shell",
                    command = spec.command.clone()
                ),
                tool_uses: 0,
                tokens: 0,
                started_at_ms: self.clock.now_ms(),
                finished_at_ms: None,
                todo: None,
            },
            crate::subagent::Kind::Shell,
            cancel.clone(),
            Vec::new(),
            0,
        );

        let tasks = Arc::clone(&self.tasks);
        let session = self.session.clone();
        let ids = Arc::clone(&self.ids);
        let clock = Arc::clone(&self.clock);
        let task_id = id.clone();
        tokio::spawn(async move {
            let report = run(cancel).await;
            let now = clock.now_ms();
            let view = tasks.finish(&task_id, report.status, Vec::new(), 0, 0, now);
            tracing::info!(job = %task_id.as_str(), status = ?report.status, "后台命令结束");
            // 被停止的不通知，理由同后台子 agent：用户亲手按的，他知道。
            if report.status == BackgroundTaskStatus::Cancelled {
                return;
            }
            let (Some(view), Some(session)) = (view, session.upgrade()) else {
                return;
            };
            let notice = crate::tasks::shell_notice_message(
                MessageId::from_raw(ids.next_id("msg")),
                &view,
                &spec.command,
                &report.report,
                now,
            );
            session.deliver_task_notice(notice).await;
        });
        Ok(id.as_str().to_owned())
    }
}

/// 这个事件算不算"这一轮在对话里留下了东西"（决定按停止时撤不撤提问）。
///
/// `[约束]` 只有 [`AgentEvent::Message`] 算，Delta 不算 —— 包括思考和
/// 已经吐出来的半截正文。理由是它们**哪里都没留下**：取消时 provider
/// 直接 return，不会有定稿消息，历史和 transcript 里一个字都没有；界面
/// 收到 Done 也把 streaming/thinking 清空。拿一个转瞬即逝的东西当"有
/// 产出"的凭据，用户按下停止看到的就是：思考没了，而自己那句提问孤零零
/// 留在对话里等一个永远不会来的回答。
///
/// 反过来，只要有一条 Message 落了地（哪怕是被取消的工具的结果），
/// 提问就必须留下 —— 撤了会在上下文里留下一个悬空的回答。
pub(super) fn leaves_a_trace(ev: &AgentEvent) -> bool {
    matches!(ev, AgentEvent::Message(_))
}

/// 本轮的权限闸和它依赖的东西。插件、hooks、沙箱每轮现装。
struct TurnGuard {
    hook_engine: Arc<crate::hooks::HookEngine>,
    plugin_runtime: crate::plugins::Runtime,
    /// `[约束]` 和 `gate` 里的 `sandboxed` 来自同一次 activate（见 turn_guard）。
    sandbox: Option<Arc<riot_runtime::ActiveSandbox>>,
    gate: Arc<HostGate>,
    /// 子 agent 用的那份：问人时原地等，不挂起回合。
    subagent_gate: Arc<dyn PermissionGate>,
}

/// 装好的工具清单，以及分叉种子要的那份（见 assemble_tools）。
struct TurnTools {
    registry: Arc<Registry>,
    prompt_ctx: PromptContext,
    deferred: Option<Arc<riot_tools::tools::tool_search::DeferredPool>>,
    /// 同一份工具，只把 Task 换成深度 1 的那份。
    fork_tools: Vec<Arc<dyn Tool>>,
    task_index: usize,
    fork_subagent_deps: crate::subagent::SubagentDeps,
    /// 本轮的"今天"（到月）。系统提示词和工具 prompt 共用这一份。
    today: String,
}

/// 分叉种子里和工具有关的那几样（见 ForkSeed）。
struct ForkTools {
    tools: Vec<Arc<dyn Tool>>,
    task_index: usize,
    subagent_deps: crate::subagent::SubagentDeps,
    prompt_ctx: PromptContext,
    deferred: Option<Arc<riot_tools::tools::tool_search::DeferredPool>>,
}

/// 准备历史和驱动主循环都要用的本轮上下文。
struct TurnCtx<'a> {
    provider: &'a Arc<dyn Provider>,
    model: &'a str,
    summary_shape: &'a riot_core::summarize::RequestShape,
    sink: &'a SessionSink,
    cancel: &'a CancellationToken,
    limits: &'a TurnLimits,
    clock: &'a Arc<dyn riot_protocol::tool::Clock>,
    /// 给提示词用的工作方式（规划中是 `Plan`）。
    mode: PermissionMode,
    vision: &'a dyn riot_protocol::vision::VisionAccess,
}

impl Session {
    /// 跑一轮的主体。调用方必须已经把 `running` 置成本轮的令牌 ——
    /// 这里负责跑完、清 `running`、清残留插话。
    ///
    /// 起点见 [`TurnStart`]。
    pub(super) async fn run_locked(
        self: &Arc<Self>,
        input: TurnStart,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        sink: SessionSink,
        cancel: CancellationToken,
        limits: TurnLimits,
    ) -> Result<(), UiError> {
        // 上一轮的停止不能算到这一轮头上。清在这里而不是置 `running` 那几处：
        // 那是三个入口，漏一个的表现是"上次按过停止，这次没按也把话撤了"。
        self.stopped_by_user.store(false, Ordering::Relaxed);
        // 水合在 running 置位之后：并发的第二轮已经被挡在排队那条路上，
        // 这里的加载不会和另一轮的写历史交错。
        self.hydrate().await;

        // `[约束]` 下面的清理必须无条件发生，`run_inner` panic 也不例外。
        //
        // 整轮跑在 `submit` 的 `tokio::spawn` 里，而 panic 是 unwind ——
        // 它只杀掉这个 task。清理被跳过的后果不是"这一轮失败"，而是
        // **会话永久卡死**:`running` 永远是 `Some`，`Done` 永远不发，
        // 此后发消息、重新生成、`/compact`、上下文编辑全被"正在跑一轮"
        // 拒掉，界面一直转圈；`interrupt()` 还会返回 true（令牌还在），
        // 让前端以为中断成功了。
        //
        // 用 catch_unwind 而不是 Drop guard:清理要 await 两把锁，
        // 而 Drop 里没法 await。
        let inner = std::panic::AssertUnwindSafe(self.run_inner(
            input,
            model,
            caps,
            sink.clone(),
            cancel,
            limits,
        ));
        let result = match futures::FutureExt::catch_unwind(inner).await {
            Ok(r) => r,
            Err(_) => {
                tracing::error!("轮次 panic，已收束成一次失败");
                Err(ui_error!("kernel.turn.panicked"))
            }
        };

        let wake = self.settle_turn(&result, &sink).await;
        // 唤醒轮放在摘录写完之后再起：它开工就要读历史，别和写摘录抢锁。
        // running 已经是它的令牌，这期间到的用户消息会照常排队。
        if let Some(wake) = wake {
            tracing::info!(
                session = %self.id.as_str(),
                count = wake.notices.len(),
                "轮次收场时有通知或新 MCP 工具，就地唤起新的一轮"
            );
            self.spawn_wake(wake, sink);
        } else if matches!(
            result,
            Ok(Some(
                riot_protocol::event::TerminalReason::AwaitingUser { .. }
            ))
        ) {
            // 挂起记录交给会话之前用户就答完了（同批兄弟跑得久，卡片早就
            // 显示出来）：不用再等，直接续跑。
            self.resume(None, sink).await;
        }
        result.map(|_| ())
    }

    /// 一轮跑完后的收束：释放 `running`、处置队列残留、撤占位、记轮末模式、
    /// 刷摘录。返回值非空 = 要接着起一轮唤醒轮（调用方 spawn，见
    /// [`Self::spawn_wake`]），`running` 已经是那一轮的令牌。
    ///
    /// 残留插话：这一轮被中断/出错，没走到内核的 drain 点。宿主侧
    /// 静默清掉 —— 前端的排队面板留着这些条目，由它决定接力重发
    /// （中断后自动续，出错后停下等用户）。清空必须和 running 置空在
    /// **同一次锁**里：分开的话，一次恰好挤进缝隙的入队会既被这里
    /// 清掉、又让前端以为它还排着 —— 消息就真丢了。
    ///
    /// 三种残留三种处置：
    /// - 用户插话由前端面板接管（中断后自动续、出错后停下等用户）；
    /// - 后台任务的通知前端看不见。轮次**正常说完**的，就地唤起新的
    ///   一轮把它们送进去（见 [`leftover_notices_wake`]）—— 这和
    ///   `deliver_task_notice` 撞上空闲会话时做的是同一件事，只是通知
    ///   到得早了几毫秒（主循环最后一次 drain 之后、running 释放之前），
    ///   排进了一个再没人取的队列。攒到下一轮的话，多任务模式下主 agent
    ///   本来就闲着等通知，"下一轮"要等用户开口 —— 用户看到的是子 agent
    ///   早已跑完、主 agent 却一直不接手。被中断 / 出错的轮次照旧攒着：
    ///   用户刚按了停止，多半是要改说法，这时候冒出一轮"收到通知"的
    ///   对话是在和他抢话；出错的再唤一轮多半原样再错一次。
    /// - 界面按钮的提醒**作废**。「转到后台」说的是"你手上这件事挪到
    ///   后台去"，而这件事已经收场了 —— 留到下一轮，用户下次随便问句
    ///   什么都会被无端分叉到后台。
    ///
    /// `[约束]` "唤不唤"的判定和 running 的接管在同一次锁里（和 `submit` /
    /// `deliver_task_notice` 同一条约束）：分开的话，用户恰好这时发的一句
    /// 会和唤醒轮抢开轮，一个开成、一个报"上一轮还在进行中"。
    ///
    /// `[约束]` 本轮的 Done 也在这把锁里发，不随事件流早发。前端收到 Done
    /// 立刻接力发出排队面板里的插话；早发的话（收尾还在写检查点），那条
    /// 插话撞上还占着的 running，进了这里刚清空过的队列 —— 宿主以为前端
    /// 接管，前端以为它在排队，谁都不发，界面转圈到看门狗兜底。锁里发
    /// 还保证它排在唤醒轮、以及锁一放就可能开起来的下一轮的任何事件之前。
    pub(super) async fn settle_turn(
        &self,
        result: &Result<Option<riot_protocol::event::TerminalReason>, UiError>,
        sink: &SessionSink,
    ) -> Option<Wake> {
        // 轮中重载出了新 MCP 工具：槽无论如何都清掉（中断 / 出错的轮次
        // 不续，理由同 leftover_notices_wake —— 用户刚按了停止，冒出一轮
        // 续接就是在抢话），正常说完的才用新清单续一轮。
        let refreshed = self
            .mcp_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|_| leftover_notices_wake(result));
        let mut notices = Vec::new();
        let (mut interjections, mut nudges) = (0usize, 0usize);
        let wake = {
            let mut g = self.running.lock().await;
            *g = None;
            for e in self.queue.take_all() {
                match e.kind {
                    QueuedKind::TaskNotice => notices.push(e.msg),
                    QueuedKind::Interjection(_) => interjections += 1,
                    QueuedKind::Nudge => nudges += 1,
                }
            }
            let mut wake = None;
            if (refreshed.is_some() || (!notices.is_empty() && leftover_notices_wake(result)))
                && !self.closing.load(Ordering::Relaxed)
                && let Some(mut last) = self.last_turn.lock().await.clone()
            {
                let mut wake_notices = std::mem::take(&mut notices);
                if let Some(fresh) = refreshed {
                    wake_notices.push(mcp_reloaded_notice(
                        MessageId::from_raw(self.ids.next_id("msg")),
                        &last.caps.extra_tools,
                        &fresh,
                    ));
                    // 只换 MCP 那部分；ReloadConfig、Skill 这些照旧。
                    last.caps.extra_tools.retain(|t| !is_mcp_tool(t.name()));
                    last.caps.extra_tools.extend(fresh);
                }
                let cancel = CancellationToken::new();
                *g = Some(cancel.clone());
                wake = Some(Wake {
                    notices: wake_notices,
                    last,
                    cancel,
                });
            }
            if let Ok(Some(reason)) = result {
                let _ = sink.send(AgentEvent::Done {
                    reason: reason.clone(),
                });
            }
            wake
        };
        // 转了挂起却没交到会话手里的询问（挂起之后这一轮被停止了）：卡片收起。
        for id in self.pending_asks.drop_suspended().await {
            let _ = self.sink.send(AgentEvent::PermissionResolved {
                request_id: riot_protocol::id::RequestId::from_raw(id),
                reason: riot_protocol::permission::DecisionReason::UserChoice { remembered: false },
            });
        }
        // 占位在正常路径上定稿时就撤了；这里兜住半路失败的那条（比如缺
        // key，消息根本没进历史也没落盘）。留着的话，界面上会挂着一条
        // 永远等不到回复、重启之后又消失的用户消息。
        *self.pending_user.lock().await = None;
        if !notices.is_empty() {
            tracing::info!(
                count = notices.len(),
                "没赶上安全点的后台任务通知，留到下一轮"
            );
            self.pending_notices
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(notices);
        }
        if interjections > 0 {
            tracing::debug!(count = interjections, "清掉没赶上收尾的插话，前端面板接管");
        }
        if nudges > 0 {
            tracing::info!(count = nudges, "轮次已收场，界面提醒作废");
        }
        // 这一轮收场时的模式，给下一轮的规划提醒换版用（见 `plan_turn`）。
        // 取轮末：轮中经 SwitchMode 切进规划的那一轮，结束时已经是规划模式。
        *self.prev_turn_mode.lock().await = Some(self.work_mode().await);
        // 一轮的历史定下来了，摘录跟上。放在 running 释放之后：写摘录要
        // 拿历史锁，不该让"这一轮结束了"的判定多等一次磁盘。
        self.refresh_digest().await;
        wake
    }

    /// 起一轮由后台任务通知唤起的轮次。调用方必须已经把 `running` 置成
    /// `wake.cancel`（[`Self::deliver_task_notice`] 和 [`Self::settle_turn`]
    /// 都在自己的锁里做了这件事）。
    pub(super) fn spawn_wake(self: &Arc<Self>, wake: Wake, sink: SessionSink) {
        let Wake {
            notices,
            last,
            cancel,
        } = wake;
        let this = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = this
                .run_locked(
                    TurnStart::Notices(notices),
                    last.model,
                    last.caps,
                    sink.clone(),
                    cancel,
                    last.limits,
                )
                .await
            {
                tracing::error!(error = %e, "唤醒轮失败");
                let _ = sink.send(AgentEvent::Done {
                    reason: riot_protocol::event::TerminalReason::Error {
                        error: riot_protocol::event::AgentError::Internal { error: e },
                    },
                });
            }
        });
    }

    /// 会话第一条用户消息前面垫的东西：项目约定 + git 快照。
    ///
    /// 只在第一条注入 —— 它随消息进历史和 transcript，往后每轮自然带着；
    /// 每轮都注的话，同一份内容会在上下文里堆出 N 份。压缩会把这条消息
    /// 吞掉，那时由 [`Self::compact_history`] 重注一份新的。
    ///
    /// 提成函数是为了能测：漏了不会报错，只会让模型少知道一些，而
    /// "它为什么不知道自己在哪个分支"从日志里看不出来。
    pub(super) async fn first_message_prelude(&self) -> Vec<UserContent> {
        let mut out: Vec<UserContent> = crate::memory::collect(&self.cwd)
            .into_iter()
            .map(|m| {
                UserContent::Attachment(Attachment::Memory {
                    path: m.path,
                    content: m.content,
                })
            })
            .collect();
        if !out.is_empty() {
            tracing::info!(count = out.len(), "注入记忆文件");
        }
        if let Some(note) = self.session_id_note() {
            out.push(UserContent::Attachment(note));
        }
        if let Some(ctx) = self.session_start_context("startup").await {
            out.push(UserContent::Attachment(ctx));
        }

        // git 快照放这里而不是 system prompt：分支和工作区脏不脏是会变的，
        // 而 system prompt 是 prompt cache 的前缀 —— 把变化的东西写进去，
        // 每切一次分支就让整个缓存作废。
        if let Some(info) = crate::git::probe(&self.cwd).await {
            tracing::info!(branch = %info.branch, dirty = info.dirty, "注入 git 快照");
            out.push(UserContent::Attachment(Attachment::Environment {
                text: crate::git::describe(&info),
            }));
        }
        out
    }

    /// 跑 SessionEnd hooks。只收尾：输出不进任何地方，block 只记日志。
    pub async fn run_session_end(&self, reason: &str, transcript: Option<&std::path::Path>) {
        let plugins = self.load_plugins().await;
        crate::hooks::session_end_for(&self.cwd, self.id.as_str(), &plugins, reason, transcript)
            .await;
    }

    /// 跑 SessionStart hooks，把输出收成一段给模型的上下文。
    ///
    /// 拦不住会话：exit 2 / block 只记日志 —— 用户已经发出了消息，
    /// 一个检查脚本把整个会话挡在门外只会让人以为应用坏了。
    pub(super) async fn session_start_context(&self, source: &str) -> Option<Attachment> {
        let plugins = self.load_plugins().await;
        let engine = crate::hooks::HookEngine::load(&self.cwd, self.id.as_str(), &plugins);
        if !engine.has_session_start() {
            return None;
        }
        let texts: Vec<String> = engine
            .session_start(source)
            .await
            .into_iter()
            .filter_map(|o| match o {
                crate::hooks::Outcome::Context { text } => Some(text),
                crate::hooks::Outcome::Block { reason } => {
                    tracing::warn!(%reason, "SessionStart hook 想阻断会话；它拦不住，只记日志");
                    None
                }
                _ => None,
            })
            .filter(|t| !t.trim().is_empty())
            .collect();
        if texts.is_empty() {
            return None;
        }
        tracing::info!(count = texts.len(), source, "注入 SessionStart hook 上下文");
        Some(Attachment::SystemReminder {
            text: format!(
                "Context from the SessionStart hook ({source}):\n{}",
                texts.join("\n\n")
            ),
        })
    }

    /// 「你是哪个会话」—— 历史会话回忆开着时，首条消息（和压缩后的续接
    /// 消息）里带一句会话 id。
    ///
    /// 走消息侧而不是 system prompt：id 逐会话不同，写进 system prompt 会让
    /// 同一项目的不同会话连项目块的缓存都共享不了。模型要它做两件事：
    /// 翻 INDEX 时认出自己、引用别的会话时不把自己也引一遍。
    pub(super) fn session_id_note(&self) -> Option<Attachment> {
        self.digests_dir()?;
        Some(Attachment::SystemReminder {
            text: format!(
                "This conversation is session `{}`. Its digest in the past-sessions directory \
                 is just what you already have in context — skip it when you look through \
                 earlier conversations.",
                self.id.as_str()
            ),
        })
    }

    /// 环境感知的轮首注入（docs/ENV_DESIGN.md §3）：时钟行 + 间隔警示 +
    /// 快照差分 + 告警 + 档位。
    ///
    /// 时钟行每轮必发：wire 格式里消息不带时间戳，模型对「这轮离上轮隔了
    /// 多久」零感知（真实翻过车：拿上午的浏览器快照回答下午的提问）。轮首
    /// 追加只出现在新消息里，缓存前缀（system + 工具 + 旧历史）不动，
    /// 十几个 token 买断整类时间盲。间隔超过阈值再补一句显式警示。
    ///
    /// 其余内容各自独立：快照全文只在渲染结果和上次指纹不同时注入（零变化
    /// = 只有时钟行）；档位行只在向上越档时说一次；告警由宿主去重，来了就注。
    /// 采样失败（宿主没装配 / 传输断了）不挡轮次，但**不再沉默**：手里有
    /// 指纹就宣告旧快照作废，然后清掉指纹 ——「没有新快照就是没变」的契约
    /// 会把沉默反向背书成"一切照旧"，而清指纹让恢复采样的那一轮必然全量重发。
    pub(super) async fn env_prelude(
        &self,
        now_ms: u64,
        tz_offset_minutes: i32,
        last_msg_ms: Option<u64>,
        history_tokens: u32,
        compact_threshold: u32,
    ) -> Vec<UserContent> {
        let mut status = vec![crate::env::clock_line(now_ms, tz_offset_minutes)];
        if let Some(line) = last_msg_ms.and_then(|t| crate::env::gap_line(now_ms.saturating_sub(t)))
        {
            status.push(line);
        }

        let mut snapshot = None;
        let mut alerts = Vec::new();
        match self.env_probe().sample().await {
            Some(snap) => {
                let text = crate::env::render(&snap);
                let mut mem = self.env_memory.lock().await;
                let seen = &mut mem.seen;
                // 首轮对着空环境不说话：对着空房间描述空房间是噪音。
                // 记下指纹 —— 之后第一个终端出现时，差分自然触发。
                let skip = seen.is_none() && snap.is_quiet();
                let changed = seen.as_deref() != Some(text.as_str());
                *seen = Some(text.clone());
                if changed && !skip {
                    snapshot = Some(text);
                }
                alerts = snap.alerts;
            }
            None => {
                if self.env_memory.lock().await.seen.take().is_some() {
                    status.push(crate::env::STALE_NOTICE.to_owned());
                }
            }
        }

        // 自我状态档位（P3）。阈值为 0 说明配置坏了，跳过而不是除零。
        if compact_threshold > 0 {
            let pct = ((u64::from(history_tokens) * 100) / u64::from(compact_threshold)) as u32;
            let band = crate::env::usage_band(pct);
            let mut mem = self.env_memory.lock().await;
            if band > mem.band {
                mem.band = band;
                status.push(crate::env::band_line(pct));
            }
        }

        let mut out = vec![UserContent::Attachment(Attachment::Environment {
            text: status.join("\n"),
        })];
        // 快照独立成条，内容逐字节等于指纹 —— 水合恢复（hydrate）靠这一点
        // 从 transcript 里原样捞回指纹，别把档位线之类的拼进来。
        if let Some(text) = snapshot {
            out.push(UserContent::Attachment(Attachment::Environment { text }));
        }
        // 条数上限宿主已经守了，这里再夹一次当保险。
        for a in alerts.iter().take(3) {
            out.push(UserContent::Attachment(Attachment::SystemReminder {
                text: crate::env::alert_text(a),
            }));
        }
        if out.len() > 1 {
            tracing::info!(parts = out.len(), alerts = alerts.len(), "注入环境快照");
        }
        out
    }

    /// 这个会话的 OS 沙箱，跨轮复用。`None` = 这台机器上做不到，或者
    /// 用户关了它。
    ///
    /// `[约束]` 不能每轮 activate 一次。Windows 上激活要给可写目录打 Low
    /// 标签，而 `SetNamedSecurityInfoW` 会把可继承 ACE **传播到已有子对象**
    /// —— `~/.cargo` 的 registry 缓存动辄十万个文件，每轮打一次撤一次是
    /// 实打实的卡顿，还在用户文件上反复重写安全描述符。macOS 那侧也有一笔：
    /// 激活时的 profile 冒烟要 spawn 一次进程。
    ///
    /// 策略变了才重新激活（用户在设置里换档）。比较的是 [`SandboxPolicy`]
    /// 本身而不是 [`crate::config::SandboxMode`]：可写集是按 cwd 和"哪些
    /// 缓存目录真实存在"算出来的，装完 rustup 之后同一个 Mode 也该重打标签。
    pub(super) async fn active_sandbox(
        &self,
        mode: crate::config::SandboxMode,
        allow_read: &[String],
    ) -> Option<Arc<riot_runtime::ActiveSandbox>> {
        let policy = mode.policy(&self.cwd, allow_read);
        let mut slot = self.sandbox.lock().await;

        if let Some(cached) = slot.as_ref() {
            if cached.policy == policy {
                return Some(Arc::clone(&cached.active));
            }
            // 策略换了，放掉旧的、激活新的。
            //
            // 注意：Windows 那侧 Drop **不再**即时撤授权（holder 是内核 pid、
            // 多会话共享，会话级撤会连累并发会话 —— 见 riot_runtime 的
            // sandbox_win::WinSandbox 的 Drop）。所以换档后旧授权会留到内核
            // 退出（或下次启动 recover）才撤，这中间可写面是新旧两套之和。
            // 对单用户桌面有界、可接受；要即时收窄得引入进程级引用计数（未做）。
            *slot = None;
        }

        // `[约束]` 必须 `spawn_blocking`。`activate()` 从头到尾是同步阻塞:
        // Windows 上它起 `srt-win` 子进程、等 `acl grant` 把可继承 ACE 传播
        // 到工作区**每一个已存在的文件**（带 target/ 和 node_modules 的仓库
        // 是几十万个），macOS 上也要 spawn 一次冒烟。直接在 async 里调 = 占死
        // 一个 tokio 工作线程,而线程池是整个宿主共用的 —— 实测的表现不是
        // "第一条命令慢",是**连消息都读不出来**,因为 IPC 的 handler 也在
        // 同一个池子里排队。
        //
        // 挪到阻塞池之后,慢还是慢（那是另一回事,见 sandbox_win 的授权成本），
        // 但界面是活的:用户能看到进度、能去设置里把隔离关掉。
        let for_activate = policy.clone();
        let active = tokio::task::spawn_blocking(move || for_activate.activate())
            .await
            .unwrap_or_else(|e| {
                // JoinError 只可能是 panic 或取消。当成"这台机器上做不到"
                // 处理 —— 决策链会退回逐条询问,而不是当成有边界。
                tracing::warn!(error = %e, "沙箱激活任务没跑完,本轮不隔离");
                None
            })?;
        let active = Arc::new(active);
        *slot = Some(CachedSandbox {
            policy,
            active: Arc::clone(&active),
        });
        Some(active)
    }

    /// 装配这一轮的工具调度器。
    ///
    /// 单独提出来是为了能被测到。`with_*` 系列每漏一个都是静默降级 ——
    /// 漏 `with_gate` 是所有操作不再询问，漏 `with_web` 是联网工具一律
    /// 报"未配置"。两者都编译得过，都要跑起来才发现。
    pub(super) fn build_scheduler(
        &self,
        tools: ToolAssembly,
        clock: Arc<dyn riot_protocol::tool::Clock>,
        caps: TurnCapabilities,
        gate: Arc<dyn PermissionGate>,
        exec: ExecEnv<'_>,
        sandbox: Option<Arc<riot_runtime::ActiveSandbox>>,
    ) -> Scheduler {
        // venv 和插件都每轮现装（和 caps 一个道理）：用户中途在设置里换
        // 环境、或者刚装完一个插件，下一轮就生效，不用重启。
        let proc = process_chain(
            Arc::new(SystemProcessRunner::default()),
            sandbox,
            exec.python_venv,
            exec.plugins,
        );
        let scheduler = Scheduler::new(
            tools.registry,
            tools.prompt_ctx,
            Arc::new(SystemFs::new()),
            proc,
            self.file_state_for_tools(),
            Arc::clone(&self.ids) as Arc<dyn IdGenerator>,
            clock,
        )
        .with_web(caps.web)
        .with_browser(self.browser())
        .with_terminal(self.terminal())
        .with_vision(caps.vision)
        .with_gate(gate)
        .with_artifacts_dir(self.artifacts_dir());
        match tools.deferred {
            Some(pool) => scheduler.with_deferred(pool),
            None => scheduler,
        }
    }

    /// 返回这一轮的终止原因（主循环发的那条 `Done`）。`None` = 没等到
    /// `Done` 就散场了（事件通道断开提前 break）。[`Self::run_locked`] 据此
    /// 决定残留的后台任务通知怎么处置。
    /// 装配系统提示词的输入。开轮和上下文明细共用 —— 两边差一个字段，
    /// 明细估出来的就是另一份提示词。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prompt_input<'a>(
        &'a self,
        model: &'a str,
        today: &'a str,
        python_venv: Option<&'a str>,
        extra: Option<&'a str>,
        hooks: &crate::hooks::HookEngine,
        digests_dir: Option<&'a std::path::Path>,
        flavor: crate::prompt::Flavor,
    ) -> crate::prompt::SystemPromptInput<'a> {
        crate::prompt::SystemPromptInput {
            cwd: &self.cwd,
            model,
            today,
            python_venv,
            extra,
            has_hooks: hooks.has_pre_tool_use() || hooks.has_post_tool_use() || hooks.has_stop(),
            digests_dir,
            env_catalog: riot_tools::env_catalog::render(),
            flavor,
        }
    }

    /// 工具目录瘦身：延迟候选（MCP 工具、浏览器组）的定义总量超过阈值才
    /// 启用 ToolSearch，并把它加进 `tools`。开轮和上下文明细共用。
    pub(super) fn defer_tools(
        &self,
        tools: &mut Vec<Arc<dyn Tool>>,
        render_ctx: &PromptContext,
    ) -> Option<Arc<riot_tools::tools::tool_search::DeferredPool>> {
        let pool = riot_tools::tools::tool_search::DeferredPool::new(
            tools,
            render_ctx,
            Arc::clone(&self.discovered_tools),
        );
        if pool.is_empty()
            || pool.total_chars() < riot_tools::tools::tool_search::DEFER_THRESHOLD_CHARS
        {
            return None;
        }
        let pool = Arc::new(pool);
        tools.push(Arc::new(riot_tools::tools::tool_search::ToolSearch::new(
            Arc::clone(&pool),
        )));
        Some(pool)
    }

    /// 跑一轮：装配 → 准备历史 → 驱动主循环 → 收尾。
    ///
    /// 每一步拆成下面一个函数，这里只按顺序把它们串起来；各步之间传什么
    /// 都写在参数上，不靠共享的局部变量。
    pub(super) async fn run_inner(
        self: &Arc<Self>,
        input: TurnStart,
        model: riot_protocol::ModelEndpoint,
        mut caps: TurnCapabilities,
        sink: SessionSink,
        cancel: CancellationToken,
        limits: TurnLimits,
    ) -> Result<Option<riot_protocol::event::TerminalReason>, UiError> {
        // 这次运行里真的对话过（SessionEnd 的 shutdown 只对这些会话跑）。
        self.talked.store(true, Ordering::Relaxed);
        let provider = match self.turn_provider(&model) {
            Ok(p) => p,
            Err(e) => {
                // 唤醒轮起不来（配置坏了、密钥没了）不能把通知吞掉：攒回去，
                // 用户下一条消息带着它进历史。
                if let TurnStart::Notices(notices) = input {
                    self.pending_notices
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend(notices);
                }
                return Err(e.into());
            }
        };
        // 这一轮的配置留一份给唤醒轮沿用（见 LastTurn）。放在 provider 建成
        // 之后、工具装配之前：建不起 provider 的配置（缺 key）不该被沿用，
        // 而装配阶段的失败和配置无关。
        *self.last_turn.lock().await = Some(LastTurn {
            model: model.clone(),
            caps: caps.clone(),
            limits: limits.clone(),
        });
        let clock: Arc<dyn riot_protocol::tool::Clock> =
            Arc::new(riot_providers::watchdog::TokioClock);

        let guard = self.turn_guard(&sink, &caps, &limits).await;
        // 给下面的提示词用的工作方式（规划中是 `Plan`）；闸拿到的是拆开的
        // 两样 —— 权限档和在不在规划。
        let mode = self.work_mode().await;
        let resume = match self
            .resume_or_close(matches!(input, TurnStart::Resume), &guard.gate, &sink, clock.now_ms())
            .await
        {
            Some(r) => r,
            None => return Ok(None),
        };

        let profile = crate::adapt::profile_for(&model);
        let tools = self.assemble_tools(&model, &provider, &mut caps, &guard, &clock, &limits, &profile);
        let today = tools.today.clone();

        // 附件要用同一份图片能力（模型收不了图时靠它转成文字），而 caps
        // 马上要被 scheduler 拿走 —— 先留一份。
        let vision = Arc::clone(&caps.vision);
        let python_venv = self.python_venv().await;
        let fork_gate: Arc<dyn PermissionGate> = Arc::clone(&guard.subagent_gate);
        let (tools_runner, fork) = self.turn_runner(tools, &clock, caps, &guard, python_venv.as_deref());

        // system prompt 在这里就定下来，而不是 run_agent 前夕 —— 主动/反应式
        // 压缩的总结请求要用**同一份**：同形状（system + tools 逐字节一致）
        // 的总结请求才能吃到 provider 的前缀缓存，~100k 的输入走 cache_read。
        let digests_dir = self.digests_dir();
        let extra = self.system_prompt_extra().await;
        let system = crate::prompt::system_prompt(&self.prompt_input(
            &model.model,
            &today,
            python_venv.as_deref(),
            extra.as_deref(),
            &guard.hook_engine,
            digests_dir.as_deref(),
            profile.flavor,
        ));
        // specs 取轮首快照。轮中 ToolSearch 发现新工具时主循环的 tools 会变
        //（那本来就会断缓存），总结形状不跟 —— 只影响命中率，不影响正确性。
        let summary_shape = riot_core::summarize::RequestShape {
            system: system.clone(),
            tools: tools_runner.specs(),
        };

        // 分叉种子：父这一轮的请求形状。Task 收到 resume="self" 时从这里造
        // 一个同 system、同工具清单的子 agent（见 ForkSeed / fork_job）。
        let thinking = self.thinking().await;
        *self.fork_seed.lock().await = Some(ForkSeed {
            system: system.clone(),
            tools: fork.tools,
            task_index: fork.task_index,
            subagent_deps: fork.subagent_deps,
            prompt_ctx: fork.prompt_ctx,
            deferred: fork.deferred,
            gate: fork_gate,
            provider: Arc::clone(&provider),
            model: model.model.clone(),
            max_turns: limits
                .max_turns
                .clamp(*MAX_TURNS_RANGE.start(), *MAX_TURNS_RANGE.end()),
            thinking,
            max_output_tokens_override: model.sampling.max_output_tokens,
        });

        // 反应式压缩的产物槽：主循环压完只发事件不发历史，宿主从这里取。
        let reactive_compacted: Arc<std::sync::Mutex<Option<Vec<Message>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let deps = self.agent_deps(
            &provider,
            &profile,
            &model.model,
            &summary_shape,
            &cancel,
            &clock,
            tools_runner,
            &guard.hook_engine,
            &reactive_compacted,
        );

        let turn = TurnCtx {
            provider: &provider,
            model: &model.model,
            summary_shape: &summary_shape,
            sink: &sink,
            cancel: &cancel,
            limits: &limits,
            clock: &clock,
            mode,
            vision: vision.as_ref(),
        };
        let (history, submitted) = self.open_history(input, resume.as_ref(), &turn).await?;

        let state = AgentState::new(self.id.clone(), model.model.clone())
            .with_messages(history)
            // 再夹一次。配置加载时已经夹过（config::normalize），但这里是唯一
            // 真正用到它的地方，最后一道防线 —— 和 ask_timeout 同样的处理。
            .with_max_turns(
                limits
                    .max_turns
                    .clamp(*MAX_TURNS_RANGE.start(), *MAX_TURNS_RANGE.end()),
            );

        let state = AgentState {
            // 构建提前到了工具装配之后（见 summary_shape），这里只是接住。
            system,
            max_output_tokens_override: model.sampling.max_output_tokens,
            thinking: self.thinking().await,
            resume,
            ..state
        };

        // `[约束]` 内存历史必须**边跑边更新**，不能等整轮结束再覆盖。
        //
        // 前端切走一个会话时会丢掉它的界面状态，切回来靠 history() 重建。
        // 而这一轮的消息在轮子结束前只存在于事件流里 —— 攒到最后才写的
        // 话，跑到一半切走再切回来，看到的是这一轮开始前的样子（新会话
        // 就是一片空白，用户以为聊天记录没了）。落盘那边本来就是逐条追加
        // 的，内存这边没有理由不一致。
        *self.history.lock().await = state.messages.clone();
        // 定稿版已经进历史，占位撤掉 —— 留着的话历史末尾会多出一条重复的
        // 用户消息。撤在写历史**之后**：反过来的话中间那一瞬两边都没有。
        *self.pending_user.lock().await = None;
        // 半截流从零开始。正常情况下上一轮的 Done 已经清过，这里兜住
        // 通道断开提前 break 的那条路 —— 不清的话残留会拼进这一轮。
        *self.live_stream.lock().await = LiveStream::default();

        let prompt_id = submitted.clone();
        let stream = run_agent(state, deps, cancel.clone());
        let terminal = self
            .drive_turn(stream, &turn, submitted, &reactive_compacted)
            .await;

        // ── 后台预压缩：这一轮结束后历史已经过线，趁缓存还热先把总结算好 ──
        // 被取消的轮次不做：用户按了停止多半是要改说法，或者应用在退出。
        // 阈值和开工时的判定同一个 —— 这里算好的正是下一轮开工时要等的那份。
        if !cancel.is_cancelled() {
            let history = self.history.lock().await.clone();
            if !history.is_empty()
                && provider.count_tokens(&history) >= limits.compact_threshold_tokens
            {
                self.spawn_precompact(&provider, &model.model, history, summary_shape)
                    .await;
            }
        }

        // 含取消定稿：head 是"这一轮结束后磁盘什么样"，脏检查对着它。
        let disk_changed = self.write_head_checkpoint().await;
        self.write_turn_end(prompt_id.as_ref(), disk_changed).await;

        Ok(terminal)
    }

    /// 按端点建本轮的 provider。测试可以换成脚本化的替身（整轮装配照真的跑）。
    fn turn_provider(
        &self,
        model: &riot_protocol::ModelEndpoint,
    ) -> Result<Arc<dyn Provider>, crate::models::ProviderSetupError> {
        #[cfg(test)]
        if let Some(p) = self.test_provider.get() {
            return Ok(Arc::clone(p));
        }
        crate::models::provider_from_endpoint(model)
    }

    /// 插件、hooks、沙箱和权限闸。每轮现装：插件目录、hooks.json 中途改了，
    /// 下一轮生效。
    async fn turn_guard(
        &self,
        sink: &SessionSink,
        caps: &TurnCapabilities,
        limits: &TurnLimits,
    ) -> TurnGuard {
        // 插件目录每轮现读（清单、hooks、运行时注入都从这一份来）。
        let plugins = self.load_plugins().await;
        // Hooks 引擎每轮现装（和 caps 一条规矩：hooks.json 中途改了，
        // 下一轮生效）。没配置时各检查点都是零开销的空实现。
        let hook_engine = Arc::new(crate::hooks::HookEngine::load(
            &self.cwd,
            self.id.as_str(),
            &plugins,
        ));
        let plugin_runtime = crate::plugins::runtime_of(&plugins);

        // 沙箱先算出来：它同时决定"命令怎么跑"（build_scheduler）和"策略层
        // 敢不敢放松"（紧接着的 PermissionContext）。
        //
        // `[约束]` 两处必须来自**同一次** activate。分别判断的话，一边以为
        // 有边界、另一边其实没套上 —— 那正好是最坏的组合：决策链按"OS 挡着"
        // 放行了命令，而实际上什么都没挡。
        let sandbox = self
            .active_sandbox(limits.sandbox, &limits.sandbox_allow_read)
            .await;
        if sandbox.is_none() && limits.sandbox != crate::config::SandboxMode::Off {
            // 说一声。静默降级的话，用户以为自己开着沙箱。
            //
            // 不写死原因：降级的现场按平台各不相同（macOS 缺
            // `sandbox-exec` 或 profile 没通过；Windows 是打标签失败、
            // 建令牌失败，或 NoNet 档的诚实降级）。真正的原因由
            // `riot_runtime` 那侧带上下文打日志，这里只负责让用户知道
            // "你以为开着的那层现在没开"。
            tracing::warn!(
                session = %self.id.as_str(),
                mode = ?limits.sandbox,
                "这台机器上沙箱没能激活，本轮不隔离（决策链回到逐条询问）"
            );
        }

        // 「全部放行」连敏感值的去向核对也不做（见 user_env::set_unrestricted）。
        // 换档时 set_mode 会同步，这里开轮时再对一次：会话可能是带着这一档
        // 恢复出来的，从没走过 set_mode。
        riot_tools::user_env::set_unrestricted(
            self.id.as_str(),
            *self.mode.lock().await == PermissionMode::Unattended,
        );

        // 权限闸先装：工具装配就要用它（Task 子 agent 与父共用同一个闸）。
        let gate = Arc::new(HostGate {
            sink: sink.clone(),
            pending: Arc::clone(&self.pending_asks),
            ids: Arc::clone(&self.ids) as Arc<dyn IdGenerator>,
            ctx: PermissionContext {
                mode: PermissionModeState(Some(*self.mode.lock().await)),
                planning: *self.planning.lock().await,
                rules: self.rules.lock().await.clone(),
                sandboxed: sandbox.is_some(),
                can_prompt_user: true,
            },
            rules_live: Arc::clone(&self.rules),
            mode_live: Arc::clone(&self.mode),
            planning_live: Arc::clone(&self.planning),
            cwd: self.cwd.clone(),
            // 再夹一次。配置加载时已经夹过，但这里是唯一真正用到它的
            // 地方 —— 上游多一条没走 normalize 的路，这里就是最后一道。
            ask_timeout: Duration::from_secs(
                u64::from(limits.ask_timeout_secs)
                    .clamp(*ASK_TIMEOUT_RANGE.start(), *ASK_TIMEOUT_RANGE.end()),
            ),
            // 主 agent 要问人时挂起回合（见 riot_protocol::suspend）；子 agent
            // 拿的是 for_subagents() 那份，照旧原地等。
            suspendable: true,
            preanswered: Default::default(),
            hooks: Arc::clone(&hook_engine),
            classifier: Arc::clone(&caps.classifier),
            fs: Arc::new(SystemFs::new()),
        });
        let subagent_gate: Arc<dyn PermissionGate> = Arc::new(gate.for_subagents());
        TurnGuard {
            hook_engine,
            plugin_runtime,
            sandbox,
            gate,
            subagent_gate,
        }
    }

    /// 续跑：取出挂起记录，答案按 tool_use_id 挂到闸上（命中的调用直接按
    /// 答案走，不再过 hook 和决策链）。其他起点先把挂起收掉 —— 用户没回答、
    /// 直接发了新消息（重新生成走不到这里：截历史时已经清了）。
    ///
    /// 外层 `None` = 要续跑但挂起记录已经不在了，这一轮不用跑。
    async fn resume_or_close(
        &self,
        resuming: bool,
        gate: &HostGate,
        sink: &SessionSink,
        now_ms: u64,
    ) -> Option<Option<riot_protocol::suspend::Suspension>> {
        if resuming {
            let st = std::mem::take(&mut *self.suspended.lock().await);
            let Some(suspension) = st.suspension else {
                tracing::warn!(session = %self.id.as_str(), "续跑时挂起记录已经不在了");
                return None;
            };
            let answers = suspension
                .asks()
                .filter_map(|a| {
                    st.answers
                        .get(a.request_id.as_str())
                        .map(|r| (a.detail.tool_use_id.as_str().to_owned(), r.clone()))
                })
                .collect();
            gate.preanswer(answers);
            Some(Some(suspension))
        } else {
            self.close_suspension(
                sink,
                now_ms,
                "The user did not answer and sent a new message instead (see the next \
                 message); this call was not run.",
                "The user sent a new message before this call could run; it was not run.",
            )
            .await;
            Some(None)
        }
    }

    /// 本轮的工具 = 内置 + 子 agent + 外部（MCP、Skill），以及分叉要用的那份。
    ///
    /// `[约束]` 撞名的外部工具**跳过并告警**，不能 panic —— 内置工具重名
    /// 是代码错误（下面的 expect 管它），外部工具重名是**用户配置**引起
    /// 的（两个 MCP 服务器的 id 消毒后相同），配置错误不能把应用带崩。
    #[allow(clippy::too_many_arguments)]
    fn assemble_tools(
        self: &Arc<Self>,
        model: &riot_protocol::ModelEndpoint,
        provider: &Arc<dyn Provider>,
        caps: &mut TurnCapabilities,
        guard: &TurnGuard,
        clock: &Arc<dyn riot_protocol::tool::Clock>,
        limits: &TurnLimits,
        profile: &crate::adapt::PromptProfile,
    ) -> TurnTools {
        let mut tools = riot_tools::tools::builtin();
        self.drop_disabled_tools(&mut tools);
        crate::code_intel::decorate_edits(&mut tools);
        let subagent_deps = crate::subagent::SubagentDeps {
            provider: Arc::clone(provider),
            model: model.model.clone(),
            cheap: caps.subagent_cheap.clone(),
            gate: Arc::clone(&guard.subagent_gate),
            // 和闸来自同一次 activate。缺了它，子 agent 的命令在宿主上裸跑
            // 而闸里写着 sandboxed: true。
            sandbox: guard.sandbox.clone(),
            web: Arc::clone(&caps.web),
            vision: Arc::clone(&caps.vision),
            clock: Arc::clone(clock),
            ids: Arc::clone(&self.ids) as Arc<dyn IdGenerator>,
            cwd: self.cwd.clone(),
            artifacts_dir: self.artifacts_dir(),
            flavor: profile.flavor,
            max_turns: limits.max_turns,
            transcripts: self.subagent_transcripts(),
            tasks: Arc::clone(&self.tasks),
            // Weak：注册表持有工具、工具持有 deps —— 抓 Arc 就是引用环。
            host: Arc::new(SessionTaskHost {
                session: Arc::downgrade(self),
            }),
            baselines: self.file_state_for_tools(),
        };
        // 分叉里用的那份 Task：同名同形、深度 1。这里的 parent 是占位 ——
        // 分叉的 agent id 到分叉那一刻才有，fork_job 会换成真的。
        let forked_task: Arc<dyn Tool> = Arc::new(crate::subagent::TaskTool::nested(
            subagent_deps.clone(),
            riot_protocol::id::AgentId::from_raw("fork-placeholder"),
        ));
        let task_index = tools.len();
        let fork_subagent_deps = subagent_deps.clone();
        tools.push(Arc::new(crate::subagent::TaskTool::new(subagent_deps)));
        // 定时任务。永远注册（和浏览器/终端工具同一条惯例）：没挂宿主
        // 代理时是 NoSchedule，工具明说用不了，而不是从清单里消失 ——
        // 有条件注册会让工具列表在环境之间抖动，prompt 前缀跟着变。
        tools.push(Arc::new(riot_tools::tools::schedule::ScheduleTool::new(
            self.schedule_access(),
        )));
        merge_extra_tools(&mut tools, std::mem::take(&mut caps.extra_tools));

        // 模型对"今天"没有概念，它的年份停在训练截止那天。不注入的话它
        // 搜"最新版本"会带上一个两年前的年份，然后拿着过期结果言之凿凿；
        // 聊天里问「最近」「今年」也一样。系统提示词和工具 prompt 共用
        // 这一份，粒度（只到月，为缓存）见 tools::web::date。
        let today = riot_tools::tools::web::date::year_month(clock.now_ms());
        let sandboxed = guard.sandbox.is_some();
        let make_ctx = |sibling_tools: Vec<String>| PromptContext {
            cwd: self.cwd.clone(),
            platform: std::env::consts::OS.to_owned(),
            // 和 PermissionContext 里那个是同一次 activate 的结果。
            // 工具描述照它变（Bash 会讲清边界和出沙箱的办法）。
            sandboxed,
            // 全部正式名。工具的 prompt 靠它写清分工（"有 X 就别用我"）。
            sibling_tools,
            today: today.clone(),
        };

        // CreatePlan / SwitchMode 在 builtin() 里常驻，不按模式增减：模型在
        // 轮中经 SwitchMode 切进规划模式后，同一轮就要能调 CreatePlan ——
        // 工具清单是开轮时定死的，按模式注册的话这条路走不通（而且清单
        // 随模式变，前缀缓存跟着作废）。不在规划模式时 CreatePlan 由自己
        // 的 check_permissions 拒掉并指路 SwitchMode。

        // 工具目录瘦身：延迟候选（MCP 工具）的定义总量超过阈值才启用 ——
        // 只有几个工具时，省下的上下文抵不过多一跳 ToolSearch 的往返。
        // 已发现集合是会话级的，这一轮加载过的下一轮不用再加载。
        let render_ctx = make_ctx(tools.iter().map(|t| t.name().to_owned()).collect());
        let deferred = self.defer_tools(&mut tools, &render_ctx);
        if let Some(pool) = &deferred {
            tracing::info!(
                chars = pool.total_chars(),
                "延迟工具定义超过阈值，启用 ToolSearch"
            );
        }

        let prompt_ctx = make_ctx(tools.iter().map(|t| t.name().to_owned()).collect());

        // 分叉种子要的工具清单：同一份，只把 Task 换成深度 1 的那份。
        // 在 Registry 吃掉 `tools` 之前留一份（Arc 克隆，便宜）。
        let mut fork_tools = tools.clone();
        fork_tools[task_index] = forked_task;

        // 注册失败说明内置工具有重名或别名冲突 —— 那是代码错误，不是
        // 运行时状况（外部工具的撞名已经在上面被摘掉了）。
        let registry = Arc::new(Registry::new(tools).expect("内置工具注册表有冲突"));
        TurnTools {
            registry,
            prompt_ctx,
            deferred,
            fork_tools,
            task_index,
            fork_subagent_deps,
            today,
        }
    }

    /// 调度器：工具执行管线（沙箱、子进程环境、PostToolUse hooks、后台任务）。
    /// 同时交回分叉种子要的那份工具清单。
    fn turn_runner(
        self: &Arc<Self>,
        tools: TurnTools,
        clock: &Arc<dyn riot_protocol::tool::Clock>,
        caps: TurnCapabilities,
        guard: &TurnGuard,
        python_venv: Option<&str>,
    ) -> (Arc<dyn riot_core::state::ToolRunner>, ForkTools) {
        let fork = ForkTools {
            tools: tools.fork_tools,
            task_index: tools.task_index,
            subagent_deps: tools.fork_subagent_deps,
            // 分叉种子里也要 prompt_ctx 和 deferred，装配前先留一份。
            prompt_ctx: tools.prompt_ctx.clone(),
            deferred: tools.deferred.clone(),
        };
        let scheduler = self.build_scheduler(
            ToolAssembly {
                registry: tools.registry,
                prompt_ctx: tools.prompt_ctx,
                deferred: tools.deferred,
            },
            clock.clone(),
            caps,
            Arc::clone(&guard.gate) as Arc<dyn PermissionGate>,
            ExecEnv {
                python_venv,
                plugins: &guard.plugin_runtime,
            },
            guard.sandbox.clone(),
        );
        // PostToolUse hooks：只在真配了的时候装 —— enabled() 为 false 时
        // 调度器连 hook 参数（input 克隆）都不准备。
        let scheduler = if guard.hook_engine.has_post_tool_use() {
            scheduler.with_hooks(Arc::new(crate::hooks::HookToolHooks(Arc::clone(
                &guard.hook_engine,
            ))))
        } else {
            scheduler
        };
        // 后台命令登记进本会话的后台任务面板，结束时走子 agent 同一条通知。
        // 只装在主 agent 这里：分叉 / 子 agent 的调度器不另装，它们开的后台
        // 命令没有一个"该被唤醒"的回合可交。
        let scheduler = scheduler.with_jobs(Arc::new(SessionJobs {
            tasks: Arc::clone(&self.tasks),
            session: Arc::downgrade(self),
            ids: Arc::clone(&self.ids) as Arc<dyn IdGenerator>,
            clock: clock.clone(),
        }));
        (Arc::new(scheduler), fork)
    }

    /// 主循环的依赖：provider（按模型适配包过）、反应式压缩阶梯、工具、
    /// 插话队列、Stop hooks。
    #[allow(clippy::too_many_arguments)]
    fn agent_deps(
        &self,
        provider: &Arc<dyn Provider>,
        profile: &crate::adapt::PromptProfile,
        model: &str,
        summary_shape: &riot_core::summarize::RequestShape,
        cancel: &CancellationToken,
        clock: &Arc<dyn riot_protocol::tool::Clock>,
        tools: Arc<dyn riot_core::state::ToolRunner>,
        hook_engine: &Arc<crate::hooks::HookEngine>,
        reactive_compacted: &Arc<std::sync::Mutex<Option<Vec<Message>>>>,
    ) -> AgentDeps {
        // Stop hooks：没配置时给 NoStopGate —— 收尾零开销。
        let stop_gate: Arc<dyn riot_core::state::StopGate> = if hook_engine.has_stop() {
            Arc::new(crate::hooks::HookStopGate(Arc::clone(hook_engine)))
        } else {
            Arc::new(riot_core::state::NoStopGate)
        };
        AgentDeps {
            // 主循环这一份按"是不是在等后台任务"挑缓存时长、按模型适配决定
            // 规则放在哪；压缩、分叉、子 agent 用的是没包过的那份（见
            // models::WaitAwareCache、adapt::RulesPlacement）。
            provider: profile.rules.wrap(Arc::new(crate::models::WaitAwareCache {
                inner: Arc::clone(provider),
                multitask: self.multitask(),
                tasks: Arc::clone(&self.tasks),
            })),
            // 反应式（413）路径的完整阶梯：清旧工具结果 → LLM 总结。
            // 只挂 ClearOldResults 的话，"对话本身超长"的会话一溢出就死。
            compactor: Arc::new(RecordingCompactor {
                inner: Arc::new(
                    riot_core::Layered::new(
                        Arc::clone(provider),
                        model.to_owned(),
                        summary_shape.clone(),
                        Arc::clone(&self.ids) as Arc<dyn IdGenerator>,
                        cancel.child_token(),
                    )
                    // 反应式总结的续接消息也指向摘录；文件由
                    // absorb_reactive_compaction 在 Compacted 事件到达时重写。
                    .with_archive(self.digest_path()),
                ),
                taken: Arc::clone(reactive_compacted),
            }),
            clock: Arc::clone(clock),
            ids: Arc::clone(&self.ids) as Arc<dyn IdGenerator>,
            tools,
            queue: Arc::clone(&self.queue) as Arc<dyn riot_core::state::InputQueue>,
            // Stop hooks 接在这里（每轮现装，配置中途改了下一轮生效）。
            stop_gate,
        }
    }

    /// 这一轮交给主循环的历史：修好悬空的 tool_use，按起点追加本轮的消息
    /// （用户消息、唤醒通知，或什么都不加）。
    ///
    /// 第二个返回值是本轮追加的那条用户消息。模型一个字都没给出就被停止时，
    /// 它要被撤回（见 AgentEvent::PromptWithdrawn）。重新生成这一路没有它。
    async fn open_history(
        &self,
        input: TurnStart,
        resume: Option<&riot_protocol::suspend::Suspension>,
        turn: &TurnCtx<'_>,
    ) -> Result<(Vec<Message>, Option<MessageId>), UiError> {
        let mut history = self.history.lock().await.clone();

        // 自愈：历史里可能残留悬空的 tool_use —— 流中途断开时被持久化的
        // 半截 assistant 消息、工具执行途中崩溃/强杀、或旧版本留下的脏
        // transcript。带着孤儿 tool_calls 组请求，严格校验的服务端
        //（DeepSeek 等）会对**每一次**请求 400，会话永久废掉；宽松的
        // 服务端（智谱等）能跑，于是表现成"换个模型就好了"。就地补上
        // 错误结果。transcript 不回写：修复是幂等且确定的，每次组请求
        // 前重修一遍，重启后加载的脏历史同样在这里被治好。
        // 续跑的那批调用此刻正该没有结果（主循环马上补上），不能当孤儿修掉。
        let repaired = match resume {
            Some(r) => {
                riot_core::repair::repair_tool_pairing_except(&mut history, &r.tool_use_ids())
            }
            None => riot_core::repair::repair_tool_pairing(&mut history),
        };
        if repaired > 0 {
            tracing::warn!(
                session = %self.id.as_str(),
                repaired,
                "历史里有 {repaired} 个悬空的 tool_use（上次中断/崩溃留下），已就地补上错误结果"
            );
        }

        // 攒着的后台任务通知（上一轮没赶上安全点、或到得太早）跟着这一轮
        // 进历史。重新生成不夹带：那一轮是"把上一个回答重来"，历史已经截到
        // 提问，塞通知进去会改变被重来的那个问题 —— 留到再下一轮。
        // 续跑也不夹带：历史末尾是还没有结果的 tool_use，通知插进去序列就
        // 非法了 —— 留到下一轮。
        let pending_notices = match &input {
            TurnStart::Regenerate | TurnStart::Resume => Vec::new(),
            _ => std::mem::take(
                &mut *self
                    .pending_notices
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            ),
        };

        match input {
            TurnStart::Resume => Ok((history, None)),
            TurnStart::Regenerate => {
                if history.is_empty() {
                    return Err(ui_error!("kernel.history.noPromptBefore"));
                }
                Ok((history, None))
            }
            TurnStart::Notices(notices) => {
                self.proactive_compact(
                    turn.provider,
                    turn.model,
                    &mut history,
                    turn.summary_shape,
                    turn.sink,
                    turn.cancel,
                    turn.limits,
                )
                .await;
                let now = turn.clock.now_ms();
                let mut all: Vec<Message> = pending_notices.into_iter().chain(notices).collect();
                // 当前计划和规划模式的约束跟在最后一条通知末尾，和用户消息
                // 同一个位置逻辑（并行构建的唤醒轮正要照着计划派下一批）。
                let plan_notes = self.plan_turn(turn.mode, &history).await;
                if let Some(Message::User { content, .. }) = all.last_mut() {
                    content.extend(plan_notes);
                    // 唤醒轮也要记得自己是协调者：被通知叫醒后接着综合、
                    // 启动下一批，而不是顺手自己干起来。
                    content.extend(self.multitask_note());
                }
                for m in all {
                    self.push_notice(&mut history, m, now);
                }
                // 和用户发新消息同一条规矩：历史往前长了，是一条新分支，之前
                // 那次 Restore 的 Redo 作废 —— 接回去的旧尾巴会排在这一轮后面。
                // （回退会停掉后台任务，但恰好在取消前跑完的那个照样会来通知。）
                self.clear_redo();
                Ok((history, None))
            }
            TurnStart::User(input) => {
                let id = self
                    .push_user_message(input, pending_notices, &mut history, turn)
                    .await;
                Ok((history, Some(id)))
            }
        }
    }

    /// 通知进历史：打戳、落盘、追加。攒着的和本轮的走同一条路。
    fn push_notice(&self, history: &mut Vec<Message>, mut m: Message, now_ms: u64) {
        m.stamp(now_ms);
        if let Some(p) = &self.persist {
            p.log.append(&m);
        }
        history.push(m);
    }

    /// 用户发的一条消息：先立占位推给界面，再（主动压缩、图片转述、`@`
    /// 展开、记忆与环境注入、本轮注解）组成定稿版追加进历史，拍检查点。
    async fn push_user_message(
        &self,
        input: TurnInput,
        pending_notices: Vec<Message>,
        history: &mut Vec<Message>,
        turn: &TurnCtx<'_>,
    ) -> MessageId {
        // 这条消息的 id 先定下来：占位版和定稿版用同一个，前端认 id。
        let user_id = MessageId::from_raw(self.ids.next_id("msg"));
        // 时刻也在这里定下来，占位版和定稿版共用。定稿要等主动压缩、
        // 图片转述、`@` 展开跑完，慢的时候十几秒 —— 各取各的时钟，
        // 界面上同一条消息会在定稿那一刻跳掉一分钟。
        let sent_at_ms = turn.clock.now_ms();
        // 按钮发的消息带上标记（界面画成「构建」卡而不是气泡）。占位版
        // 和定稿版都要带：前端认 id 换掉乐观气泡时用的是占位版。
        let meta = MessageMeta {
            created_at_ms: Some(sent_at_ms),
            nudge: input.nudge,
            ..Default::default()
        };
        // 占位先立起来 —— 底下压缩和转述都是模型调用，这段时间里切走
        // 再切回来必须还看得见自己刚发的话（见 `pending_user`）。
        let pending = Message::User {
            id: user_id.clone(),
            content: crate::content::pending_user_content(&input),
            meta: meta.clone(),
        };
        *self.pending_user.lock().await = Some(pending.clone());
        // `[约束]` 必须立刻推给前端。发送端自己靠乐观气泡，但其它
        // 观看者（网页版 / 另一窗口）只听事件流 —— 不推的话它们
        // 只能看到助手回复，用户那句永远不出现。定稿版（带记忆/
        // 环境注入）只进历史给模型看，不重推：界面要的是用户发了
        // 什么，不是模型收到了什么。
        let _ = turn.sink.send(AgentEvent::Message(pending));

        self.proactive_compact(
            turn.provider,
            turn.model,
            history,
            turn.summary_shape,
            turn.sink,
            turn.cancel,
            turn.limits,
        )
        .await;
        // 攒着的通知排在用户这句话**前面**：它们确实先发生。
        for m in pending_notices {
            self.push_notice(history, m, sent_at_ms);
        }
        // 按钮指示排在所有提醒**之后**（见下）：它是这一轮最具体的
        // 指令，离对话越近权重越高；「并行构建」还引用了多任务准则，
        // 准则在前、指示在后读起来才顺。
        let nudge = input.nudge;
        let scheduled = input.scheduled.clone();
        let mut content =
            crate::content::user_content(input, turn.vision, self.mention_ctx(), turn.cancel)
                .await;
        // 记忆注入：会话的**第一条**用户消息前置 AGENTS.md（全局 + 项目）。
        // 只注入一次 —— 它随消息进历史和 transcript，往后每轮自然带着；
        // 每轮都注的话，同一份内容会在上下文里堆出 N 份。
        let first_message = history.is_empty();
        let mut prelude = if first_message {
            self.first_message_prelude().await
        } else {
            Vec::new()
        };
        // 环境感知：轮首采样、差分注入（docs/ENV_DESIGN.md）。顺序放在
        // 记忆之后、用户正文之前 —— 身份和约定先于状态，状态先于问题。
        // token 数取压缩之后的历史：档位说的是本轮真实的余量。
        // 间隔的参照是最后一条带时间戳的消息；老 transcript 可能一条
        // 都没有（created_at_ms 晚于它们），那就不编间隔，只报时刻。
        let last_msg_ms = history.iter().rev().find_map(|m| match m {
            Message::User { meta, .. } | Message::Assistant { meta, .. } => meta.created_at_ms,
            Message::System { .. } => None,
        });
        prelude.extend(
            self.env_prelude(
                sent_at_ms,
                turn.clock.tz_offset_minutes(),
                last_msg_ms,
                turn.provider.count_tokens(history),
                turn.limits.compact_threshold_tokens,
            )
            .await,
        );
        prelude.extend(self.fork_note());
        prelude.extend(self.undo_note().map(UserContent::Attachment));
        if !prelude.is_empty() {
            prelude.append(&mut content);
            content = prelude;
        }
        // 当前计划的内容和规划模式的约束跟在消息**末尾**（用户正文之后）：
        // 它们是对本轮状态的注解，不是消息本身，和 extra_context 同一个
        // 位置逻辑。为什么不进 system prompt，见 plan_mode_reminder 的
        // 取舍注释；版本怎么选见 plan_turn。
        content.extend(self.plan_turn(turn.mode, history).await);
        // agent 模式的对应物：这活要不要先规划。只在会话首条消息上附
        // （见 prompt::agent_mode_reminder 的取舍）—— 任务是在第一句话
        // 里定下来的，之后每条都催一遍只会让中等任务也弹卡。
        if first_message {
            content.extend(crate::prompt::agent_mode_reminder(turn.mode, nudge));
        }
        // 多任务模式的准则同位（见 prompt::multitask_reminder）。
        content.extend(self.multitask_note());
        // 定时任务的唤醒说明（见 prompt::scheduled_wake_reminder）：
        // 它讲的是"谁叫醒了你、目标达成怎么收尾"，是对本轮的注解，
        // 和上面几条同位。按钮指示和它不会同时出现（到点发的消息
        // 不带按钮）。
        content.extend(
            scheduled
                .as_ref()
                .map(crate::prompt::scheduled_wake_reminder),
        );
        content.extend(nudge.map(crate::prompt::nudge_reminder));
        let user_msg = Message::User {
            id: user_id.clone(),
            content,
            meta,
        };
        // 边产生边追加（两家共识）：轮次结束才写盘的话，中途崩溃丢的是
        // 整轮对话；这里丢的最多是后台通道里还没落盘的几条。
        if let Some(p) = &self.persist {
            p.log.append(&user_msg);
        }
        history.push(user_msg);
        // 新提问是一条新的对话分支：之前那次 Restore 的 Redo 作废。
        self.clear_redo();
        self.capture_checkpoint(user_id.as_str()).await;
        user_id
    }

    /// 驱动主循环的事件流：打戳、落盘、跟上内存历史和半截流缓冲、转给界面。
    /// 返回本轮怎么收场。
    ///
    /// `submitted` 是本轮追加的用户消息：被停止时一个字都没留下，就撤回它。
    async fn drive_turn(
        &self,
        stream: impl futures::Stream<Item = AgentEvent>,
        turn: &TurnCtx<'_>,
        mut submitted: Option<MessageId>,
        reactive_compacted: &Arc<std::sync::Mutex<Option<Vec<Message>>>>,
    ) -> Option<riot_protocol::event::TerminalReason> {
        futures::pin_mut!(stream);

        // 这一轮有没有留下东西。决定被停止时那句提问是撤回还是留下。
        let mut produced = false;
        let mut terminal = None;

        use futures::StreamExt;
        while let Some(mut ev) = stream.next().await {
            // 打戳打在这里：内核是消息流上唯一一个既有注入时钟、又能看到
            // **全部**消息（模型产出、合成、错误）的位置。往下走它同时进
            // 前端、内存历史和磁盘，三边拿到的是同一个数。
            if let AgentEvent::Message(m) = &mut ev {
                m.stamp(turn.clock.now_ms());
            }
            // 挂起记录只给宿主：落盘、收着，界面不用它（卡片已经由
            // PermissionRequest 发过了）。紧跟着就是 Done { AwaitingUser }。
            if let AgentEvent::Suspended { suspension } = ev {
                produced = true;
                self.adopt_suspension(*suspension).await;
                continue;
            }
            if leaves_a_trace(&ev) {
                produced = true;
            }
            // 每轮怎么收场都记一笔。"按了停止没反应"的排查里，这条能
            // 区分"内核没收到取消"和"收到了但界面没更新"。
            if let AgentEvent::Done { reason } = &ev {
                tracing::info!(session = %self.id.as_str(), ?reason, "本轮结束");
                terminal = Some(reason.clone());
                self.compacting.store(false, Ordering::Relaxed);
                // 已经说出口的半截话先定稿。排在撤回判定**之前**：它一旦
                // 落地，这一轮就算有产出，提问不能再撤（撤了那半截回答
                // 就悬空了）。
                if let Some(m) = self.finalize_partial(turn.model, turn.clock.now_ms()).await {
                    produced = true;
                    let _ = turn.sink.send(AgentEvent::Message(m));
                }
                // 用户按了停止，而这一轮什么都没留下 —— 那句提问从没被
                // 回答过，留在历史里只会在下一轮原样再发一次。撤回它，
                // 界面把原文放回输入框。
                //
                // 排在 Done **之前**发：Done 是流的最后一个事件（INV-4），
                // 而且前端收到 Done 就会去接力排队的插话。
                if !produced
                    && self.stopped_by_user.load(Ordering::Relaxed)
                    && let Some(id) = submitted.take()
                    && let Some(empty) = self.withdraw_prompt(&id).await
                {
                    let _ = turn.sink.send(AgentEvent::PromptWithdrawn {
                        message_id: id,
                        session_empty: empty,
                    });
                }
            }
            if let AgentEvent::Compacting = &ev {
                self.compacting.store(true, Ordering::Relaxed);
            }
            if let AgentEvent::Compacted {
                before_tokens,
                after_tokens,
                ..
            } = &ev
            {
                self.compacting.store(false, Ordering::Relaxed);
                // 主循环压缩后的历史只在它自己的 state 里，宿主这边必须跟上，
                // 否则本轮后续消息叠在压缩前的全量上、下一轮再溢出一次。
                let taken = reactive_compacted
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(compacted) = taken {
                    self.absorb_reactive_compaction(compacted, *before_tokens, *after_tokens)
                        .await;
                }
            }
            if let AgentEvent::Message(m) = &ev {
                // 磁盘和内存在同一处追加 —— 两边各攒各的迟早分叉
                //（"重启后少半段"）。
                self.history.lock().await.push(m.clone());
                if let Some(p) = &self.persist {
                    p.log.append(m);
                }
            }
            // 半截流缓冲：切回会话的快照要能带上正在生成的正文/思考，
            // 否则界面只能从 0 重新攒（历史只收完整消息）。
            fold_live(&mut *self.live_stream.lock().await, &ev);
            // Done 扣下，由 settle_turn 在释放 running 的同一把锁里发。
            if matches!(ev, AgentEvent::Done { .. }) {
                continue;
            }
            // 发送失败说明前端窗口没了。继续跑完只会白烧 API 额度。
            if turn.sink.send(ev).is_err() {
                tracing::warn!("事件通道已断开，中止本轮");
                turn.cancel.cancel();
                break;
            }
        }
        terminal
    }
}
