//! 轮次控制：发消息（开轮或排队）、插话队列、中断与取消、后台任务通知的投递。

use super::*;

impl Session {
    /// 用户按了停止。返回是否真的有轮子在跑。
    ///
    /// `false` 给前端一个明确信号：宿主已经闲着，该把残留的停止键收掉。
    /// 只记日志的话，界面还转圈，用户连点停止也毫无反应。
    pub async fn interrupt(&self) -> bool {
        if self.cancel_turn(true).await {
            return true;
        }
        // 没有轮在跑，但停在等用户决定：停止键就是"这些都不做了"。收掉
        // 挂起照样回 false —— 那一轮早就以 Done 收过场，不会再有 Done 来。
        let now = riot_protocol::tool::Clock::now_ms(&riot_providers::watchdog::TokioClock);
        self.close_suspension(
            &self.sink(),
            now,
            "The user stopped the task before answering; this call was not run.",
            "The user stopped the task; this call was not run.",
        )
        .await;
        false
    }

    /// 关会话 / 退应用时取消本轮，**连同全部后台子 agent**。
    ///
    /// 和 [`Self::interrupt`] 的差别：一，不算用户按停止 —— 这条路上不撤回
    /// 任何已经发出的消息，用户下次打开必须还看得见自己说过什么；二，后台
    /// 子 agent 一起停。用户按停止只停前台（"把重活移出前台"就是这个意思，
    /// 后台任务有自己的停止键）；关会话则什么都不该留下。此后到达的完成
    /// 通知丢弃（见 `closing`）。
    pub async fn abort_turn(&self) -> bool {
        self.closing.store(true, Ordering::Relaxed);
        self.tasks.cancel_all();
        self.cancel_turn(false).await
    }

    /// 给 `ReloadConfig` 的槽：它重载出新 MCP 工具时填进来。
    pub fn mcp_refresh(&self) -> McpRefresh {
        Arc::clone(&self.mcp_refresh)
    }

    /// 一个后台子 agent 跑完了，把通知送进对话。
    ///
    /// 三种去处，在 `running` 锁下判定（和 [`Self::submit`] 同一条约束：
    /// 判定和置位不在同一次锁里，两边就会各自以为对方在管）：
    /// - 有轮在跑 → 进插话队列，内核在安全点注入，模型这一轮就能看到；
    /// - 空闲且跑过至少一轮 → 用上一轮的配置**唤起新的一轮**，模型被
    ///   叫醒来处理它 —— 这就是"委派完结束回合、完成即通知"的后半段；
    /// - 空闲但从没跑过（理论上到不了：后台任务只能由某一轮开出来）或
    ///   会话在关 → 攒进 `pending_notices` / 丢弃。
    pub async fn deliver_task_notice(self: &Arc<Self>, notice: Message) {
        if self.closing.load(Ordering::Relaxed) {
            tracing::info!(session = %self.id.as_str(), "会话正在关闭，丢弃后台任务通知");
            return;
        }
        let wake = {
            let mut g = self.running.lock().await;
            if g.is_some() {
                self.queue.push(QueuedEntry {
                    id: notice.id().as_str().to_owned(),
                    kind: QueuedKind::TaskNotice,
                    msg: notice,
                });
                tracing::info!(session = %self.id.as_str(), "后台任务通知已排队，安全点注入");
                return;
            }
            // 停在等用户决定：历史末尾是还没有结果的 tool_use，这时塞一条
            // 通知进去序列就非法了。攒着，续跑或下一轮开工时一并注入。
            if self.suspended.lock().await.suspension.is_some() {
                tracing::info!(session = %self.id.as_str(), "会话在等用户决定，通知先攒着");
                self.pending_notices
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(notice);
                return;
            }
            let Some(last) = self.last_turn.lock().await.clone() else {
                tracing::warn!(session = %self.id.as_str(), "没有可沿用的轮次配置，通知先攒着");
                self.pending_notices
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(notice);
                return;
            };
            let cancel = CancellationToken::new();
            *g = Some(cancel.clone());
            Wake {
                notices: vec![notice],
                last,
                cancel,
            }
        };
        tracing::info!(session = %self.id.as_str(), "后台任务通知唤起新的一轮");
        self.spawn_wake(wake, self.sink());
    }

    pub(super) async fn cancel_turn(&self, by_user: bool) -> bool {
        // 这条日志是"按了停止没反应"唯一能自证的地方：要么没到这里
        //（前端/命令层断了），要么到了但没有正在跑的轮子（界面 busy
        // 是假的），要么取消发出去了而下游没理它。三种病因三种药。
        match self.running.lock().await.as_ref() {
            Some(t) => {
                tracing::info!(session = %self.id.as_str(), by_user, "中断：向本轮发出取消");
                // 置位在 cancel 之前：轮子看到取消之后马上就会读这个标志，
                // 反过来写会让"刚好那一瞬"的停止被当成关应用。
                if by_user {
                    self.stopped_by_user.store(true, Ordering::Relaxed);
                }
                t.cancel();
                true
            }
            None => {
                tracing::warn!(
                    session = %self.id.as_str(),
                    "中断：这个会话没有正在跑的轮次（界面显示的 busy 可能是残留）"
                );
                false
            }
        }
    }

    /// 提交一轮输入：没有轮在跑就把轮子 spawn 到后台并返回 `None`；
    /// 有轮在跑就入队并返回**条目 id** —— 内核在当前任务跑完时注入
    /// （Cursor 语义，不夹进工具轮之间），事件流把它当普通消息推回来，
    /// 消息的 id 就是这个条目 id，前端靠它把排队面板的条目转成对话气泡。
    ///
    /// `[约束]` "排队还是开轮"的判定和 `running` 的置位在**同一次锁**下。
    /// 分开做的话，两次几乎同时的发送会一个开轮、一个报"上一轮还在
    /// 进行中" —— 用户快速连发两条消息就会随机丢一条。
    ///
    /// 竞态窗口：构建消息内容（图片转述是要调 LLM 的慢活，在锁外做）
    /// 期间轮子可能恰好结束。二次检查兜住它：还在跑就入队；不跑了就
    /// 拿原始输入回去抢开轮。入队和 [`Self::run_locked`] 收尾的残留
    /// 清理都以 `running` 锁定序，消息不会滑进一个没人 drain 的队列。
    pub async fn submit(
        self: &Arc<Self>,
        input: TurnInput,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        sink: SessionSink,
        limits: TurnLimits,
    ) -> Option<String> {
        let cancel = CancellationToken::new();
        loop {
            {
                let mut g = self.running.lock().await;
                if g.is_none() {
                    *g = Some(cancel.clone());
                    break;
                }
            }
            let id = self.ids.next_id("msg");
            let mut content = crate::content::user_content(
                input.clone(),
                caps.vision.as_ref(),
                self.mention_ctx(),
                &CancellationToken::new(),
            )
            .await;
            // 按钮消息极少排队（「构建」只在闲时出现），但排上了指示也不能丢：
            // 少了它，模型收到的只是一句"开始构建计划"，不知道该读哪个文件。
            content.extend(input.nudge.map(crate::prompt::nudge_reminder));
            // 定时任务到点时上一轮还在跑就会排到这里；提醒同样不能丢，
            // 否则模型只当它是用户插的一句话，条件达成也不知道该删哪个任务。
            content.extend(
                input
                    .scheduled
                    .as_ref()
                    .map(crate::prompt::scheduled_wake_reminder),
            );
            let msg = Message::User {
                id: MessageId::from_raw(id.clone()),
                content,
                meta: MessageMeta {
                    nudge: input.nudge,
                    ..Default::default()
                },
            };
            {
                let g = self.running.lock().await;
                if g.is_some() {
                    self.queue.push(QueuedEntry {
                        id: id.clone(),
                        kind: QueuedKind::Interjection(input),
                        msg,
                    });
                    return Some(id);
                }
            }
            // 构建内容期间轮子恰好结束 —— 回去抢开轮。
        }

        // 抢到跑者：轮子丢后台，命令立刻返回 —— 整轮可能要几分钟，
        // 阻塞在这里用户就按不了停止键了。
        let this = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = this
                .run_locked(
                    TurnStart::User(input),
                    model,
                    caps,
                    sink.clone(),
                    cancel,
                    limits,
                )
                .await
            {
                tracing::error!(error = %e, "本轮失败");
                // 把失败也送到 UI。静默失败的表现是"发了消息没反应"，
                // 那种情况用户只会以为程序坏了。
                let _ = sink.send(AgentEvent::Done {
                    reason: riot_protocol::event::TerminalReason::Error {
                        error: riot_protocol::event::AgentError::Internal { error: e },
                    },
                });
            }
        });
        None
    }

    /// `@` 引用展开的上下文：相对路径以项目根为准，读到的文件登记进
    /// 工作集（模型可以直接改，不用再 Read 一遍）。
    pub(super) fn mention_ctx(&self) -> MentionCtx<'_> {
        MentionCtx {
            cwd: &self.cwd,
            file_state: Some(self.file_state.as_ref() as &dyn riot_protocol::tool::FileStateCache),
        }
    }

    /// 排队面板要显示的插话清单。
    pub fn queue_snapshot(&self) -> Vec<QueuedSummary> {
        self.queue.snapshot()
    }

    /// 删掉一条排队插话。返回是否真的删到了（条目可能已被注入）。
    pub fn queue_remove(&self, id: &str) -> bool {
        self.queue.remove(id)
    }

    /// 撤回一条排队插话，还给调用方原始输入（放回输入框编辑用）。
    /// `None` = 条目已经不在了（被注入或被删）。
    pub fn queue_take(&self, id: &str) -> Option<TurnInput> {
        self.queue.take(id)
    }

    /// 占住 `running` 跑一段短操作（上下文编辑/删除）。
    ///
    /// 和 [`Self::compact_now`] 同一个理由：改写历史不能和跑动中的轮子
    /// 并发。期间到达的插话照常排队，下一轮的收尾 drain 会捞到。
    pub(super) async fn with_idle_lock<T>(
        &self,
        op: impl Future<Output = Result<T, SessionError>>,
    ) -> Result<T, SessionError> {
        {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return Err(SessionError::Busy);
            }
            *g = Some(CancellationToken::new());
        }
        self.hydrate().await;
        let result = op.await;
        *self.running.lock().await = None;
        result
    }
}
