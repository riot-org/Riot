//! 改历史再跑：重新生成、改了重发、编辑与删除消息、撤回没产出的提问。

use super::*;

/// 重新生成的截断点：指定助手消息前面最近一条用户提示的下标。
pub(super) fn cut_at_user_prompt(history: &[Message], assistant_id: &str) -> Option<usize> {
    let ast = history
        .iter()
        .position(|m| matches!(m, Message::Assistant { .. }) && m.id().as_str() == assistant_id)?;
    history[..ast].iter().rposition(is_user_prompt)
}

/// 编辑后至少要留下字或图。两头都空就不成一条消息。
pub(super) fn edit_has_content(text: &str, images: Option<&[ImageInput]>) -> bool {
    !text.trim().is_empty() || images.is_some_and(|imgs| !imgs.is_empty())
}

pub(super) enum ApplyEditError {
    Empty,
    NoText,
}

pub(super) struct AppliedEdit {
    pub(super) text: String,
    pub(super) images: Option<Vec<riot_store::EditedImage>>,
}

/// 把一条消息的文本（以及可选的附图）换成编辑结果。
pub(super) fn apply_message_edit(
    msg: &mut Message,
    text: &str,
    images: Option<Vec<ImageInput>>,
) -> Result<AppliedEdit, ApplyEditError> {
    if !edit_has_content(text, images.as_deref()) {
        return Err(ApplyEditError::Empty);
    }
    let resolved = if text.trim().is_empty() {
        crate::content::prompt_text("")
    } else {
        text.to_owned()
    };
    if !msg.edit_text(&resolved) {
        return Err(ApplyEditError::NoText);
    }
    let persist_images = if let Some(incoming) = images {
        let existing = match msg {
            Message::User { content, .. } => content.as_slice(),
            _ => &[],
        };
        let atts = crate::content::attachments_for_edit(incoming, existing);
        msg.edit_user_images(atts);
        Some(riot_store::edited_images_of(msg))
    } else {
        None
    };
    Ok(AppliedEdit {
        text: resolved,
        images: persist_images,
    })
}

impl Session {
    // 只有测试用：生产路径是宿主经 turn.submit 起轮（见 [`Self::submit`]）。
    #[cfg(test)]
    /// 跑一轮。事件边产生边推给 `sink`，返回时这一轮已经结束。
    ///
    /// `model` 是宿主对"此刻激活配置"的解析结果（含会话覆盖合并后的
    /// 采样参数）。每轮传入而不是创建时锁死 —— 换模型下一轮就生效。
    pub async fn run_turn(
        self: &Arc<Self>,
        input: TurnInput,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        sink: SessionSink,
        limits: TurnLimits,
    ) -> Result<(), SessionError> {
        let cancel = CancellationToken::new();
        {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return Err(SessionError::Busy);
            }
            *g = Some(cancel.clone());
        }
        self.run_locked(TurnStart::User(input), model, caps, sink, cancel, limits)
            .await
            .map_err(SessionError::Internal)
    }

    /// 丢掉指定助手消息及其后的一切，从它前面那条用户提示再跑一轮。
    ///
    /// 不重复插入用户消息：历史已经以那条提示结尾。忙着的时候拒绝 ——
    /// 截断和正在写的 transcript 打架，界面也会同时出现新旧两段。
    pub async fn regenerate(
        self: &Arc<Self>,
        assistant_id: &str,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        sink: SessionSink,
        limits: TurnLimits,
    ) -> Result<(), SessionError> {
        let cancel = CancellationToken::new();
        {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return Err(SessionError::Busy);
            }
            *g = Some(cancel.clone());
        }
        // 先截历史再写盘：截断会校验目标、水合、停掉子 agent。校验不过
        // 就什么都没动；写盘放在它后面，才不会出现"报了错、文件却已经被
        // 回退、Redo 栈还被清了"的局面。
        let keep_id = match self.rewind_to_prompt(assistant_id).await {
            Ok(id) => id,
            Err(e) => {
                *self.running.lock().await = None;
                return Err(e);
            }
        };
        self.apply_checkpoint_if_present(&keep_id).await;
        self.clear_redo();
        self.spawn_rerun(model, caps, sink, cancel, limits);
        Ok(())
    }

    /// 编辑一条用户提问并从它重新开始（Cursor 编辑气泡后发送的同款语义）：
    /// 替换文本（以及可选的图片）、丢掉它之后的一切、再从它跑一轮。
    ///
    /// 和 [`Self::regenerate`] 是同一条路，只差"截到哪、改不改字"：重新
    /// 生成截到助手消息前面那条提问、不改字；这里截到被编辑的提问本身、
    /// 换掉它的文字。`images` 为 `None` 时图片原位保留；`Some` 整表替换。
    /// `@` 引用不动。忙着的时候拒绝，理由同重新生成。
    // 和 regenerate 同一组轮次参数（model / caps / sink / limits）再加上
    // 编辑内容；打包成 struct 只是把 8 个参数换个地方数。
    #[allow(clippy::too_many_arguments)]
    pub async fn resend_from(
        self: &Arc<Self>,
        message_id: &str,
        text: &str,
        images: Option<Vec<ImageInput>>,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        sink: SessionSink,
        limits: TurnLimits,
    ) -> Result<(), SessionError> {
        if !edit_has_content(text, images.as_deref()) {
            return Err(SessionError::invalid(ui_error!("kernel.history.emptyText")));
        }
        let cancel = CancellationToken::new();
        {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return Err(SessionError::Busy);
            }
            *g = Some(cancel.clone());
        }
        // 顺序同 regenerate：先校验并截断，再按这条提问的切片写盘。
        if let Err(e) = self
            .truncate_to_edited_prompt(message_id, text, images)
            .await
        {
            *self.running.lock().await = None;
            return Err(e);
        }
        self.apply_checkpoint_if_present(message_id).await;
        self.clear_redo();
        self.spawn_rerun(model, caps, sink, cancel, limits);
        Ok(())
    }

    /// 历史已经以提问结尾，起一轮把它重新跑掉。regenerate / resend 共用。
    pub(super) fn spawn_rerun(
        self: &Arc<Self>,
        model: riot_protocol::ModelEndpoint,
        caps: TurnCapabilities,
        sink: SessionSink,
        cancel: CancellationToken,
        limits: TurnLimits,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = this
                .run_locked(
                    TurnStart::Regenerate,
                    model,
                    caps,
                    sink.clone(),
                    cancel,
                    limits,
                )
                .await
            {
                tracing::error!(error = %e, "重新生成失败");
                let _ = sink.send(AgentEvent::Done {
                    reason: riot_protocol::event::TerminalReason::Error {
                        error: riot_protocol::event::AgentError::Internal { error: e },
                    },
                });
            }
        });
    }

    /// 截断活历史到指定用户提问（含）并换掉它的文字（以及可选的图片）；
    /// transcript 记一条截断加一条编辑，重启重放出来和内存一致。
    ///
    /// 只对活历史生效，理由同 [`Self::edit_message`]：归档里的消息模型已经
    /// 看不见，从那里"重新开始"会让活历史变空。
    pub async fn truncate_to_edited_prompt(
        &self,
        message_id: &str,
        text: &str,
        images: Option<Vec<ImageInput>>,
    ) -> Result<(), SessionError> {
        self.hydrate().await;
        let mut live = self.history.lock().await;
        let Some(at) = live.iter().position(|m| m.id().as_str() == message_id) else {
            drop(live);
            return Err(self.missing_message_error(message_id).await);
        };
        if !live[at].is_user_prompt() {
            return Err(SessionError::invalid(ui_error!(
                "kernel.history.resendNotPrompt"
            )));
        }
        let applied = apply_message_edit(&mut live[at], text, images).map_err(|e| {
            SessionError::invalid(match e {
                ApplyEditError::Empty => ui_error!("kernel.history.emptyText"),
                ApplyEditError::NoText => ui_error!("kernel.history.noText"),
            })
        })?;
        live.truncate(at + 1);
        // 重发是一次新的发送：气泡上的时刻跟这次走，不能沿用第一次。
        // 时钟和 run_inner 同源（注入的 Clock trait，不直接碰 SystemTime）。
        let clock: Arc<dyn riot_protocol::tool::Clock> =
            Arc::new(riot_providers::watchdog::TokioClock);
        let sent_at_ms = clock.now_ms();
        live[at].restamp(sent_at_ms);
        let env_seen = crate::env::last_snapshot_text(&live);
        drop(live);

        if let Some(p) = &self.persist {
            // 顺序即重放顺序：先截到这条（含），再把它的文字（和可选的图）换掉。
            p.log.append_rewind(message_id);
            p.log
                .append_edit(message_id, &applied.text, applied.images, Some(sent_at_ms));
        }
        self.after_history_cut(env_seen).await;
        Ok(())
    }

    /// 找到助手消息前面那条用户提示的 id（活历史或归档）。
    pub(super) async fn prompt_before_assistant(&self, assistant_id: &str) -> Result<String, SessionError> {
        self.hydrate().await;
        let live = self.history.lock().await;
        let archived = self.ui_archive.lock().await;
        let mut all = Vec::with_capacity(archived.len() + live.len());
        all.extend_from_slice(&archived);
        all.extend_from_slice(&live);
        let keep = cut_at_user_prompt(&all, assistant_id).ok_or_else(|| {
            SessionError::invalid(if all.iter().any(|m| m.id().as_str() == assistant_id) {
                ui_error!("kernel.history.noPromptBefore")
            } else {
                ui_error!("kernel.history.notInContext")
            })
        })?;
        Ok(all[keep].id().as_str().to_owned())
    }

    /// 截断内存历史（以及 transcript）到指定助手消息前面那条用户提示。
    ///
    /// 归档里的旧回复也能点：截回那条就把压缩后的活历史一并丢掉。
    pub async fn rewind_to_prompt(&self, assistant_id: &str) -> Result<String, SessionError> {
        let keep_id = self.prompt_before_assistant(assistant_id).await?;
        let _ = self.cut_history_to(&keep_id).await?;
        let env_seen = crate::env::last_snapshot_text(&self.history.lock().await);

        if let Some(p) = &self.persist {
            p.log.append_rewind(&keep_id);
        }
        self.after_history_cut(env_seen).await;
        Ok(keep_id)
    }

    /// 历史被截短之后的善后（重新生成、编辑后重发共用）：半截流清空、
    /// 排队插话作废、挂着的询问撤掉、环境指纹与档位归位、多任务完整
    /// 准则下轮重注、后台预压缩作废。
    ///
    /// `env_seen` 是截断后模型还看得见的最后一份快照（不变量同 hydrate）。
    pub(super) async fn after_history_cut(&self, env_seen: Option<String>) {
        *self.live_stream.lock().await = LiveStream::default();
        let _ = self.queue.take_all();
        self.pending_asks.clear().await;
        // 挂起的调用所在的那条 assistant 消息已经被截掉了。
        *self.suspended.lock().await = Default::default();
        self.forget_injected(env_seen).await;
        self.drop_precompact().await;
        // 截掉的历史后面可能还有子 agent 在写文件。不取消的话，回退后它们
        // 会继续往已经"没发生过"的工作区里落盘。
        self.tasks.cancel_all();
    }

    /// 上下文编辑：把一条活历史消息的文本段替换成新文本。
    ///
    /// 文本总是换（见 [`Message::edit_text`]）。思考、工具调用/结果、`@`
    /// 引用原位保留。`images` 为 `Some` 时用户提问的附图整表替换。
    /// 空闲时才能做 —— 和正在写历史的轮子并发，transcript 的追加顺序
    /// 和界面都会打架。
    ///
    /// 只对活历史生效。归档（压缩前）的消息模型已经看不见，改它对上下文
    /// 没有任何效果 —— 与其静默假装成功，不如把这层告诉用户。
    pub async fn edit_message(
        &self,
        message_id: &str,
        text: &str,
        images: Option<Vec<ImageInput>>,
    ) -> Result<(), SessionError> {
        if !edit_has_content(text, images.as_deref()) {
            return Err(SessionError::invalid(ui_error!("kernel.history.emptyText")));
        }
        self.with_idle_lock(async {
            let mut live = self.history.lock().await;
            let Some(msg) = live.iter_mut().find(|m| m.id().as_str() == message_id) else {
                drop(live);
                return Err(self.missing_message_error(message_id).await);
            };
            let applied = apply_message_edit(msg, text, images).map_err(|e| {
                SessionError::invalid(match e {
                    ApplyEditError::Empty => ui_error!("kernel.history.emptyText"),
                    ApplyEditError::NoText => ui_error!("kernel.history.systemNoText"),
                })
            })?;
            drop(live);
            if let Some(p) = &self.persist {
                p.log
                    .append_edit(message_id, &applied.text, applied.images, None);
            }
            // 原地编辑不改条数和末条，指纹抓不住 —— 这里必须显式作废。
            self.drop_precompact().await;
            self.refresh_digest().await;
            Ok(())
        })
        .await
    }

    /// 上下文删除：按"轮"成对删 —— 从这条消息所属的用户提问起，到
    /// 下一条提问之前，整段移除（提问、工具调用、工具结果、回复一起走）。
    ///
    /// 成对是结构的要求，不只是产品选择：只删提问会让前后两段回复贴在
    /// 一起（Anthropic 拒绝的形状），只删回复会留下悬空的工具配对。
    /// 按轮删两个坑都不存在 —— 区间以提问开头、结束在下一条提问前，
    /// 工具配对总在轮内。
    ///
    /// 例外自动成立：提问发出后模型没来得及回应（被停止/出错），这一轮
    /// 只有提问自己，删除也就只删它。
    pub async fn delete_message(&self, message_id: &str) -> Result<(), SessionError> {
        self.with_idle_lock(async {
            let mut live = self.history.lock().await;
            let Some(at) = live.iter().position(|m| m.id().as_str() == message_id) else {
                drop(live);
                return Err(self.missing_message_error(message_id).await);
            };
            if matches!(live[at], Message::System { .. }) {
                return Err(SessionError::invalid(ui_error!(
                    "kernel.history.systemNoDelete"
                )));
            }
            // 轮的起点：目标自己是提问就是它，否则向前找最近的提问；
            // 找不到（历史以回应开头的病态形状）就从目标本身删起。
            // 起点和目标之间不会有别的提问（"最近"保证了这一点），
            // 区间因此恰好罩住目标所在的这一轮。
            let start = (0..=at)
                .rev()
                .find(|&i| live[i].is_user_prompt())
                .unwrap_or(at);
            let end = (at + 1..live.len())
                .find(|&i| live[i].is_user_prompt())
                .unwrap_or(live.len());
            let removed: Vec<String> = live
                .drain(start..end)
                .map(|m| m.id().as_str().to_owned())
                .collect();
            // 环境指纹恢复成剩余历史里的最后一份快照，理由同 rewind_to_prompt
            //（不变量同 hydrate：指纹 = 模型还看得见的那份，两个方向都不能错）。
            let env_seen = crate::env::last_snapshot_text(&live);
            drop(live);
            if let Some(p) = &self.persist {
                for id in &removed {
                    p.log.append_delete(id);
                }
            }
            self.forget_injected(env_seen).await;
            self.drop_precompact().await;
            // 历史形状变了，上次回退截下的尾巴接不回原位（可能接在一条助手
            // 回复后面）。Redo 作废。
            self.clear_redo();
            self.refresh_digest().await;
            Ok(())
        })
        .await
    }

    /// 编辑/删除的目标不在活历史里时，说清它到底去了哪。
    pub(super) async fn missing_message_error(&self, message_id: &str) -> SessionError {
        SessionError::invalid(
            if self
                .ui_archive
                .lock()
                .await
                .iter()
                .any(|m| m.id().as_str() == message_id)
            {
                ui_error!("kernel.history.compacted")
            } else {
                ui_error!("kernel.history.notInContext")
            },
        )
    }

    /// 把半截流里已经吐出来的正文定稿成一条助手消息（历史 + transcript）。
    ///
    /// 用户按停止常常是"够了，别说了"，不是"当你没说过" —— 而取消时
    /// provider 直接结束流，不会再有定稿消息：不接这一手的话，屏幕上
    /// 读了一半的回答会在 `Done` 到达的瞬间整段消失。
    ///
    /// 思考不定稿。它没有签名，回喂给模型是错的（见 INV-9 与降级剥离
    /// 签名那条规矩），而单独留一段没有结论的推理对用户也没有价值。
    ///
    /// 返回 `None` = 没有半截正文可留（模型还没开口，或这一轮正常收尾时
    /// 缓冲已经被 [`fold_live`] 清空了）。
    pub(super) async fn finalize_partial(&self, model: &str, now_ms: u64) -> Option<Message> {
        let text = {
            let mut live = self.live_stream.lock().await;
            live.thinking.clear();
            std::mem::take(&mut live.text)
        };
        if text.trim().is_empty() {
            return None;
        }
        let msg = Message::Assistant {
            id: MessageId::from_raw(self.ids.next_id("msg")),
            content: vec![riot_protocol::message::AssistantContent::Text { text }],
            // 用量随被取消的那次请求一起丢了。报 0 好过报一个编出来的数。
            usage: Default::default(),
            meta: MessageMeta {
                interrupted: true,
                model_origin: Some(model.to_owned()),
                // 时刻由调用方给：这条消息不走事件循环那段打戳逻辑
                //（它是本地合成的），而会话本身没有时钟。
                created_at_ms: Some(now_ms),
                ..Default::default()
            },
        };
        // 这条消息不经过事件循环那段 `AgentEvent::Message` 的追加逻辑
        //（它是本地合成的，不来自 stream），所以历史和 transcript 在
        // 这里自己写。
        self.history.lock().await.push(msg.clone());
        if let Some(p) = &self.persist {
            p.log.append(&msg);
        }
        Some(msg)
    }

    /// 撤回本轮那条用户消息：内存历史和 transcript 都不再有它。
    ///
    /// 只在它还是历史末尾时动手。`None` = 没撤（末尾已经不是它了，说明
    /// 这一轮其实产出过东西，撤掉会在上下文里留下一个悬空的回答）。
    /// `Some(true)` = 撤完这个会话一条消息都不剩。
    pub(super) async fn withdraw_prompt(&self, id: &MessageId) -> Option<bool> {
        let mut live = self.history.lock().await;
        if live.last().map(|m| m.id()) != Some(id) {
            tracing::warn!(session = %self.id.as_str(), "撤回落空：历史末尾已经不是这条提问");
            return None;
        }
        live.pop();
        let empty = live.is_empty() && self.ui_archive.lock().await.is_empty();
        // 环境指纹恢复成剩余历史里的最后一份快照，理由同 rewind_to_prompt
        //（被撤的那条用户消息正是捎带轮首快照的载体，撤回几乎必然动指纹）。
        let env_seen = crate::env::last_snapshot_text(&live);
        drop(live);

        if let Some(p) = &self.persist {
            p.log.append_withdraw(id.as_str());
        }
        // 提问不在了，它的切片也别留成孤儿。
        if let Some(dir) = self.checkpoints_dir() {
            crate::checkpoint::remove_slice(&dir, id.as_str());
        }
        self.forget_injected(env_seen).await;
        self.drop_precompact().await;
        Some(empty)
    }
}
