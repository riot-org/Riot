//! 挂起的询问：轮子停在一个要人拍板的地方，重启后接着等、答了接着跑。

use super::*;

impl Session {
    /// 挂起中还没回答的询问，并进快照给界面重建卡片。
    pub async fn suspended_asks(&self) -> Vec<riot_protocol::permission::PendingAsk> {
        self.suspended
            .lock()
            .await
            .unanswered()
            .into_iter()
            .map(|a| riot_protocol::permission::PendingAsk {
                request_id: a.request_id,
                detail: a.detail,
            })
            .collect()
    }

    /// 接手主循环交来的挂起记录：落盘，取走交接前就收到的答案。
    pub(super) async fn adopt_suspension(&self, suspension: riot_protocol::suspend::Suspension) {
        let ids: Vec<String> = suspension
            .asks()
            .map(|a| a.request_id.as_str().to_owned())
            .collect();
        if let Some(p) = &self.persist {
            p.log.append_suspend(&suspension);
        }
        // `[约束]` 先拿住 `suspended` 再从待答表摘询问，一直持到写回。摘掉之后、
        // 写回之前到的答案：`PendingAsks::resolve` 已经找不到它，转去
        // `answer_suspended` —— 那边要等这把锁，等到时挂起记录已经在了。
        // 先摘后锁的话，这段空窗里的答案两边都落空，界面收了卡片、会话却
        // 永远停在等用户。
        let mut slot = self.suspended.lock().await;
        let early = self.pending_asks.take_suspended(&ids).await;
        let mut st = riot_protocol::suspend::SuspendState::new(suspension);
        for (id, response) in early {
            if let Some(p) = &self.persist {
                p.log.append_suspend_answer(&id, &response);
            }
            st.answers.insert(id, response);
        }
        tracing::info!(
            session = %self.id.as_str(),
            asks = ids.len(),
            answered = st.answers.len(),
            "回合停在等用户决定"
        );
        *slot = st;
    }

    /// 用户回答了一张挂起的卡片。`None` = 不是这个会话的；`Some(true)` =
    /// 答案收齐了，调用方该续跑（见 [`Self::resume`]）。
    pub async fn answer_suspended(
        &self,
        request_id: &str,
        response: riot_protocol::permission::PermissionResponse,
    ) -> Option<bool> {
        let mut st = self.suspended.lock().await;
        if !st.awaits(request_id) {
            return None;
        }
        if let Some(p) = &self.persist {
            p.log.append_suspend_answer(request_id, &response);
        }
        st.answers.insert(request_id.to_owned(), response);
        Some(st.complete())
    }

    /// 答案收齐了就开一轮续跑。`cfg` 是宿主现给的这轮配置；没给（老宿主、
    /// 挂起交接前就答完了）沿用上一轮的。返回是否真的开了轮。
    pub async fn resume(
        self: &Arc<Self>,
        cfg: Option<(riot_protocol::ModelEndpoint, TurnCapabilities, TurnLimits)>,
        sink: SessionSink,
    ) -> bool {
        if !self.suspended.lock().await.complete() {
            return false;
        }
        let cfg = match cfg {
            Some(c) => Some(c),
            None => self
                .last_turn
                .lock()
                .await
                .clone()
                .map(|l| (l.model, l.caps, l.limits)),
        };
        let Some((model, caps, limits)) = cfg else {
            tracing::warn!(session = %self.id.as_str(), "答案收齐了，但没有可用的轮次配置，等下一次操作");
            return false;
        };
        let cancel = CancellationToken::new();
        {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return false;
            }
            *g = Some(cancel.clone());
        }
        tracing::info!(session = %self.id.as_str(), "答案收齐，续跑");
        self.spawn_resume(model, caps, limits, cancel, sink);
        true
    }

    /// 起续跑轮。调用方必须已经把 `running` 置成 `cancel`。
    ///
    /// 同步函数而不是在 [`Self::resume`] 里直接 spawn：`run_locked` 收场时
    /// 会 await `resume`，`resume` 再 spawn `run_locked` —— async 里互相
    /// 嵌套，编译器推不出 Send（和 [`Self::spawn_wake`] 同一个理由）。
    pub(super) fn spawn_resume(
        self: &Arc<Self>,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        limits: TurnLimits,
        cancel: CancellationToken,
        sink: SessionSink,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = this
                .run_locked(TurnStart::Resume, model, caps, sink.clone(), cancel, limits)
                .await
            {
                tracing::error!(error = %e, "续跑失败");
                let _ = sink.send(AgentEvent::Done {
                    reason: riot_protocol::event::TerminalReason::Error {
                        error: riot_protocol::event::AgentError::Internal { error: e },
                    },
                });
            }
        });
    }

    /// 不等用户答完就收掉挂起：用户直接发了新消息，或者按了停止。
    ///
    /// 已完成的结果原样保留；没回答的、答了还没执行的、推迟的，都换成
    /// 说明原因的错误结果，拼成一条 tool_result 消息进历史 —— 同一条
    /// assistant 消息的结果必须一次给全。卡片收起。返回是否真有挂起。
    pub(super) async fn close_suspension(
        &self,
        sink: &SessionSink,
        now_ms: u64,
        asked: &str,
        deferred: &str,
    ) -> bool {
        let st = std::mem::take(&mut *self.suspended.lock().await);
        let Some(suspension) = st.suspension else {
            return false;
        };
        let request_ids: Vec<_> = suspension.asks().map(|a| a.request_id.clone()).collect();
        let (mut results, sides) = suspension.close_with(
            MessageId::from_raw(self.ids.next_id("msg")),
            asked,
            deferred,
        );
        results.stamp(now_ms);
        let mut history = self.history.lock().await;
        for mut m in std::iter::once(results).chain(sides) {
            m.stamp(now_ms);
            if let Some(p) = &self.persist {
                p.log.append(&m);
            }
            history.push(m.clone());
            let _ = sink.send(AgentEvent::Message(m));
        }
        drop(history);
        for request_id in request_ids {
            let _ = sink.send(AgentEvent::PermissionResolved {
                request_id,
                reason: riot_protocol::permission::DecisionReason::UserChoice { remembered: false },
            });
        }
        tracing::info!(session = %self.id.as_str(), "挂起被收掉，没回答的调用不执行");
        true
    }
}
