//! 上下文压缩：主动 / 被动 / 手动三条路，后台预压缩，以及压缩落地。

use super::*;

/// 一次压缩的产物。事件由调用方按各自的时机发（见
/// [`Session::compact_history`] 上的约束），所以规模数字要一起带出来。
pub(super) struct CompactOutcome {
    /// 压缩后的完整历史：续接消息 + 原样保留的尾巴。
    pub(super) history: Vec<Message>,
    pub(super) before_tokens: u32,
    pub(super) after_tokens: u32,
}

/// 一次后台预压缩：轮刚结束时对历史发起的总结请求（见
/// [`Session::spawn_precompact`]）。
///
/// 这里只有"基于哪份历史、算到哪一步"，没有任何副作用 —— 边界落盘、
/// 记忆重注、归档写文件全部留到换入那一刻（[`Session::finish_compaction`]），
/// 由持有 `running` 的下一轮来做。后台任务只产出一个字符串。
pub(super) struct Precompact {
    /// 总结基于的历史指纹（[`history_fingerprint`]）。换入时对不上就作废。
    pub(super) fingerprint: (usize, String),
    /// 总结覆盖 `history[..split]`，尾巴原样保留。和指纹一起钉住，换入时
    /// 不重算 —— 重算结果理论上相同（纯函数），但两处各算一次没有意义。
    pub(super) split: usize,
    pub(super) cancel: CancellationToken,
    /// `None` = 总结失败（原因已进日志）。
    pub(super) task: tokio::task::JoinHandle<Option<String>>,
}

impl Precompact {
    fn abandon(self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// 历史的指纹：条数 + 末条 id。
///
/// 用它而不是逐条比较：预压缩和换入之间历史要么原样不动、要么被上下文
/// 编辑/删除/重新生成动过 —— 那几种改动都会让条数或末条变化。同条数、
/// 同末条、中间某条被原地编辑过（`edit_message`）是唯一的漏网情形，
/// 所以那条路径上显式作废（[`Session::drop_precompact`]），不靠指纹。
pub(super) fn history_fingerprint(history: &[Message]) -> (usize, String) {
    (
        history.len(),
        history
            .last()
            .map(|m| m.id().as_str().to_owned())
            .unwrap_or_default(),
    )
}

/// 压缩的切分点（见 [`riot_core::summarize::split_point`]），预算取
/// [`riot_core::summarize::MAX_TAIL_TOKENS`]。提出来是为了让阻塞压缩和后台
/// 预压缩调的是**同一个**函数、同一个预算 —— 两处各写一遍，某天一处改了
/// 预算，预压缩的总结覆盖的范围就和换入时假定的不一样。
///
/// `[约束]` 量尾巴必须用 [`Provider::estimate_tokens_of`]，不能用
/// `count_tokens`。后者拿切片里最后一条 assistant 的 usage 打底，而那个数
/// 是它那次请求时**整个上下文**的大小（几十万）—— 尾巴永远"超预算"，
/// `split_point` 永远返回 `len`，最近一轮次次被总结吞掉。测试替身没有
/// usage 所以看不出来，线上就是"压缩完模型立刻失忆"。
pub(super) fn compaction_split(provider: &dyn Provider, history: &[Message]) -> usize {
    riot_core::summarize::split_point(
        history,
        |m| provider.estimate_tokens_of(m),
        riot_core::summarize::MAX_TAIL_TOKENS,
    )
}

/// 反应式压缩的产物截留器。
///
/// 主循环在 413 上调 [`riot_protocol::compact::Compactor`] 改写自己的
/// `state.messages`，然后只 yield 一个 `Compacted` 事件 —— 事件里没有新
/// 历史。宿主若只翻个标志，内存历史和 transcript 仍是压缩前的全量：本轮
/// 后续消息追加在全量之上，下一轮开工再把全量发出去 → 再 413 → 再花一次
/// 总结。界面上划了"已压缩"的线，实际上什么都没变。
///
/// 这层包装把 `Compacted` 携带的新历史放进槽位，宿主在收到事件时取走并
/// 落地（[`Session::absorb_reactive_compaction`]）。事件紧跟在 `compact`
/// 返回之后 yield，槽位一定先于事件被填上。
pub(super) struct RecordingCompactor {
    pub(super) inner: Arc<dyn riot_protocol::compact::Compactor>,
    pub(super) taken: Arc<std::sync::Mutex<Option<Vec<Message>>>>,
}

#[async_trait::async_trait]
impl riot_protocol::compact::Compactor for RecordingCompactor {
    async fn compact(
        &self,
        messages: Vec<Message>,
        budget: riot_protocol::compact::CompactBudget,
    ) -> riot_protocol::compact::CompactResult {
        let r = self.inner.compact(messages, budget).await;
        if let riot_protocol::compact::CompactResult::Compacted { messages, .. } = &r {
            *self.taken.lock().unwrap_or_else(|e| e.into_inner()) = Some(messages.clone());
        }
        r
    }
}

/// 压缩后重注入的工作集：最近读过的文件（预算对齐 Claude Code：
/// 最多 5 个、单文件 ~5k token、总量 ~25k token）。
///
/// 预算统一按**字节**算 —— 和 `estimate_tokens` 的 4 字节/token 同一口径。
/// 以前单文件按字符数、总量按字节数：中文内容下 20k 字符 ≈ 60k 字节，
/// 一个文件就吃掉大半总预算，"最多 5 个"实际只进得去一两个。
pub(super) fn restored_files(file_state: &dyn riot_protocol::tool::FileStateCache) -> Vec<Attachment> {
    const MAX_FILES: usize = 5;
    const MAX_BYTES_PER_FILE: usize = 20_000;
    const MAX_TOTAL_BYTES: usize = 100_000;

    let mut total = 0usize;
    let mut out = Vec::new();
    for (path, st) in file_state.recent(MAX_FILES) {
        let mut content = st.content;
        if content.len() > MAX_BYTES_PER_FILE {
            // 截在字符边界上：中间劈开一个多字节字符，truncate 直接 panic。
            let mut cut = MAX_BYTES_PER_FILE;
            while !content.is_char_boundary(cut) {
                cut -= 1;
            }
            content.truncate(cut);
            content.push_str("\n\n[文件超长已截断，需要完整内容用 Read 重读]");
        }
        if total + content.len() > MAX_TOTAL_BYTES {
            break;
        }
        total += content.len();
        out.push(Attachment::RestoredFile { path, content });
    }
    out
}

impl Session {
    /// 把一段历史压成摘要：LLM 总结 + 记忆/工作集重注 + 归档落盘 + 边界落盘。
    /// 总结失败返回 None（调用方决定要不要声张）。
    ///
    /// 这是**阻塞**的那条路：调用方等着总结回来。轮内开工前若有后台预压缩
    /// 的产物可用（[`Self::take_precompact`]），走的是不等模型的
    /// [`Self::finish_compaction`]；这里是没有产物、或产物作废时的兜底，
    /// 以及手动 `/compact`。
    ///
    /// `shape` 是本轮主循环请求的形状（system + tools）：轮内的主动压缩传
    /// 得出来 —— 总结请求同形状才能吃前缀缓存；手动 /compact 在空闲时跑、
    /// 没有轮次装配，传 None 走瘦身路径（慢一点、贵一点，但不常用）。
    ///
    /// `[约束]` `Compacted` 事件由**调用方**发，这里只发 `Compacting`。
    /// 手动 `/compact` 必须先把 `running` 放掉再宣布完成 —— 顺序反了的话，
    /// 前端收到事件去拉快照，看到的还是 busy=true（`running` 被压缩占着，
    /// 见 [`Self::compact_now`]），状态行从"正在压缩上下文"变成一个假的
    /// "正在生成"，挂到下一个看门狗周期才消失（真实发生过，12 秒）。
    /// 轮内压缩则相反，要求原地立发。两种时机只有调用方分得清。
    pub(super) async fn compact_history(
        &self,
        provider: &Arc<dyn Provider>,
        model: &str,
        history: &[Message],
        shape: Option<&riot_core::summarize::RequestShape>,
        sink: &SessionSink,
        cancel: CancellationToken,
    ) -> Option<CompactOutcome> {
        let split = compaction_split(provider.as_ref(), history);
        // 先说一声再动手。下面那次总结是一个真实的模型调用，几十秒 ——
        // 期间界面上只有那三个点在动，和"模型正在回答"分不出来。
        self.compacting.store(true, Ordering::Relaxed);
        let _ = sink.send(AgentEvent::Compacting);
        let summary = riot_core::summarize::summarize_history(
            provider,
            model,
            &history[..split],
            shape,
            cancel,
        )
        .await;
        self.compacting.store(false, Ordering::Relaxed);
        match summary {
            Ok(s) => Some(self.finish_compaction(provider, history, split, &s).await),
            Err(e) => {
                tracing::warn!(error = %e, "历史总结失败");
                None
            }
        }
    }

    /// 拿着已经算好的总结把压缩落地：重注记忆/git/工作集、归档原文、
    /// 组续接消息、边界与尾巴落盘、更新界面归档。
    ///
    /// 不调模型 —— 总结来自 [`Self::compact_history`]（刚等回来的）或
    /// 后台预压缩（[`Self::take_precompact`]，早就算好的）。两条路的落地
    /// 逻辑必须是同一份，否则"预压缩换入的会话少了 AGENTS.md"这种 bug 只
    /// 在一条路上出现，另一条路的测试全绿。
    ///
    /// `split` 是总结覆盖的范围：`history[..split]` 被总结吞掉并归档，
    /// `history[split..]` 原样跟在续接消息之后（见
    /// [`riot_core::summarize::split_point`]）。
    ///
    /// `[约束]` 调用方必须持有 `running`：这里改写 transcript 和
    /// `ui_archive`，和跑动中的轮子并发会让两边都乱。
    pub(super) async fn finish_compaction(
        &self,
        provider: &Arc<dyn Provider>,
        history: &[Message],
        split: usize,
        summary: &str,
    ) -> CompactOutcome {
        let (head, tail) = history.split_at(split);
        let before = provider.count_tokens(history);
        // 记忆重注：压缩把带着 AGENTS.md 的首条消息吞了，
        // 不重注的话项目约定从此消失（CC 的 postCompactCleanup 同款）。
        let mut memory: Vec<Attachment> = crate::memory::collect(&self.cwd)
            .into_iter()
            .map(|m| Attachment::Memory {
                path: m.path,
                content: m.content,
            })
            .collect();
        // 会话 id 同理：首条消息被吞了，模型不再知道自己是哪个会话。
        if let Some(note) = self.session_id_note() {
            memory.push(note);
        }
        // SessionStart hook 同理：它给的是"开工前该知道的事"，开头被吞了
        // 就重跑一次（source = compact，脚本可以据此给不同的内容）。
        if let Some(ctx) = self.session_start_context("compact").await {
            memory.push(ctx);
        }
        // git 快照同理，而且重注的这份是**新的** —— 压缩前的那几十轮里
        // 分支和工作区多半已经变了，照抄旧快照比不给还糟。
        if let Some(info) = crate::git::probe(&self.cwd).await {
            memory.push(Attachment::Environment {
                text: crate::git::describe(&info),
            });
        }
        // 环境指纹与档位归零：压缩吞掉了带着旧快照的消息，不归零的话
        // 下一轮差分判定"没变化"，模型从此失明（docs/ENV_DESIGN.md §3.2）。
        // 和记忆/git 重注放同一个函数里 —— 漏一起漏，测试一起钉。
        // 尾巴里若有快照，它在续接消息之后、模型看得见，指纹指回它。
        // 多任务准则的完整版多半被总结吞了，下一轮重注。
        self.forget_injected(crate::env::last_snapshot_text(tail)).await;
        // 原文去哪找：总结是有损的，报错原文、路径、用户原话要有地方可查。
        // 指的是这个会话的摘录（`crate::digest`）—— 它由调用方在换完历史
        // 之后重写（见 [`Self::refresh_digest`]），这里只给路径。
        let archive = self.digest_path();
        // 工作集重注：纯总结不够 —— 压缩后模型立即失去对文件
        // 内容的记忆，下一步就是把刚读过的文件再读一遍。
        let restored = restored_files(self.file_state.as_ref());
        let msg = riot_core::summarize::continuation_message(
            summary,
            memory,
            restored,
            archive.as_deref(),
            MessageId::from_raw(self.ids.next_id("msg")),
        );
        // 尾巴里 assistant 的 usage 必须抹掉。那个数描述的是压缩前那次请求
        // 的整个上下文（几十万），而 `count_tokens` 会拿历史里最后一条带
        // usage 的 assistant 打底 —— 留着它，压缩后的历史量出来还是压缩前
        // 的尺寸：`after` ≈ `before`、环境档位继续报"快满了"、下一轮开工
        // 又判定超阈值再压一次（总结的总结）。代价是界面上这一轮的费用
        // 统计少了几条，换的是压缩后每一处量尺寸的地方都对。
        let tail: Vec<Message> = tail
            .iter()
            .cloned()
            .map(|mut m| {
                m.forget_usage();
                m
            })
            .collect();
        let mut new_history = Vec::with_capacity(1 + tail.len());
        new_history.push(msg.clone());
        new_history.extend_from_slice(&tail);
        let after = provider.count_tokens(&new_history);
        // 边界必须先于续接消息落盘 —— 顺序反了，重启加载会把续接消息
        // 一起丢掉；尾巴跟在续接消息之后重新追加一遍，边界记录里的
        // keep_from 让加载器把边界前的那份从归档里摘掉（见
        // SessionLog::append_boundary）。
        if let Some(p) = &self.persist {
            p.log
                .append_boundary(before, after, tail.first().map(|m| m.id().as_str()));
            p.log.append(&msg);
            for m in &tail {
                p.log.append(m);
            }
        }
        tracing::info!(before, after, kept = tail.len(), "历史压缩完成");
        self.ui_archive.lock().await.extend(head.iter().cloned());
        CompactOutcome {
            history: new_history,
            before_tokens: before,
            after_tokens: after,
        }
    }

    /// 把主循环在 413 上做的反应式压缩落到宿主这边：内存历史、transcript、
    /// 界面归档、环境基线。见 [`RecordingCompactor`]。
    ///
    /// `compacted` 是主循环此后用的完整历史。两种形态：
    /// - 轻档（清旧工具结果）：条数不变、首条 id 还在旧历史里，只是内容
    ///   换了占位符 → 没有头，全部重写。
    /// - 重档（总结 + 尾巴）：首条是新的续接消息 → 它前面对应旧历史里
    ///   到尾巴为止的那段，归档；尾巴的首条若还在旧历史里就是 `keep_from`。
    ///
    /// 两种都用同一条 transcript 记录表达：边界（`keep_from` = 新历史里第一
    /// 条旧历史也有的消息）+ 把新历史逐条重新追加。加载器会把 `keep_from`
    /// 前的那段归档、之后的丢掉，然后读到重新追加的这份 —— 和主动压缩的
    /// 落盘方式一致（[`Self::finish_compaction`]）。
    ///
    /// `[约束]` 只能在持有 `running` 的轮内调用（事件循环里）。
    pub(super) async fn absorb_reactive_compaction(
        &self,
        compacted: Vec<Message>,
        before_tokens: u32,
        after_tokens: u32,
    ) {
        let mut history = self.history.lock().await;
        // 新历史里第一条"旧历史也有"的消息：它之前的旧消息是被吞掉的头。
        let keep_at = compacted.iter().find_map(|m| {
            history
                .iter()
                .position(|h| h.id() == m.id())
                .map(|at| (at, m.id().as_str().to_owned()))
        });
        let head: Vec<Message> = match &keep_at {
            Some((at, _)) => history[..*at].to_vec(),
            None => std::mem::take(&mut *history),
        };
        *history = compacted.clone();
        drop(history);

        if let Some(p) = &self.persist {
            p.log.append_boundary(
                before_tokens,
                after_tokens,
                keep_at.as_ref().map(|(_, id)| id.as_str()),
            );
            for m in &compacted {
                p.log.append(m);
            }
        }
        if !head.is_empty() {
            // 和主动压缩同一套善后：环境指纹归零（吞掉的头里有旧快照，
            // 不归零下一轮差分判"没变化"）。
            self.forget_injected(crate::env::last_snapshot_text(&compacted)).await;
            self.ui_archive.lock().await.extend(head);
        }
        // 续接消息（主循环的 Layered 组的）已经指着摘录路径了，文件得跟上。
        // 轻档（只清结果）也重写：摘录里的工具结果该和模型看到的一致。
        self.refresh_digest().await;
        tracing::info!(
            before = before_tokens,
            after = after_tokens,
            live = compacted.len(),
            "反应式压缩已落地到宿主历史"
        );
    }

    /// 轮刚结束时，历史已经过线的话在后台先把总结算出来。
    ///
    /// 为什么是这个时机而不是下一轮开工：
    /// - 用户不用等。开工时总结要几十秒，期间界面只有三个点在动。
    /// - 更便宜。总结请求和主循环刚发过的请求同形状、同前缀，走 provider
    ///   的前缀缓存 —— 而缓存有生命期（Anthropic 默认 5 分钟）。轮刚结束
    ///   缓存最热；等用户喝完咖啡回来再总结，~100k 的前缀全量重算。
    ///
    /// 后台任务**没有副作用**：不碰历史、不落盘、不发事件、不占 `running`
    /// （占了的话用户就发不了消息，等于没在后台）。它只产出一个字符串，
    /// 由下一轮开工时 [`Self::take_precompact`] 按指纹决定用不用。界面上
    /// 也不显示"正在压缩"—— 那个状态在前端意味着等待，而此刻没人在等。
    ///
    /// 已经有一份在跑就换掉它：新的基于更新的历史，旧的必然作废。
    pub(super) async fn spawn_precompact(
        &self,
        provider: &Arc<dyn Provider>,
        model: &str,
        history: Vec<Message>,
        shape: riot_core::summarize::RequestShape,
    ) {
        let split = compaction_split(provider.as_ref(), &history);
        let fingerprint = history_fingerprint(&history);
        let cancel = CancellationToken::new();
        let task = {
            let provider = Arc::clone(provider);
            let model = model.to_owned();
            let cancel = cancel.clone();
            let session = self.id.clone();
            tokio::spawn(async move {
                match riot_core::summarize::summarize_history(
                    &provider,
                    &model,
                    &history[..split],
                    Some(&shape),
                    cancel,
                )
                .await
                {
                    Ok(s) => {
                        tracing::info!(session = %session.as_str(), "后台预压缩完成");
                        Some(s)
                    }
                    Err(e) => {
                        tracing::warn!(session = %session.as_str(), error = %e, "后台预压缩失败，下一轮开工时再压");
                        None
                    }
                }
            })
        };
        if let Some(old) = self.precompact.lock().await.replace(Precompact {
            fingerprint,
            split,
            cancel,
            task,
        }) {
            old.abandon();
        }
    }

    /// 取走一份匹配当前历史的预压缩总结：`(split, summary)`。
    ///
    /// 指纹对不上（历史被编辑/删除/截断过）就作废返回 None，调用方走阻塞
    /// 路径。还没跑完就等它 —— 它已经跑了一段，剩下的比重新来短；这段
    /// 等待和阻塞压缩一样要让界面知道（`Compacting`），否则用户面对的是
    /// 无声的空白。`cancel` 是本轮的令牌：用户按停止，等待跟着断。
    pub(super) async fn take_precompact(
        &self,
        history: &[Message],
        sink: &SessionSink,
        cancel: &CancellationToken,
    ) -> Option<(usize, String)> {
        let mut pc = self.precompact.lock().await.take()?;
        if pc.fingerprint != history_fingerprint(history) {
            tracing::info!("预压缩基于的历史已变，作废");
            pc.abandon();
            return None;
        }
        if !pc.task.is_finished() {
            self.compacting.store(true, Ordering::Relaxed);
            let _ = sink.send(AgentEvent::Compacting);
        }
        let split = pc.split;
        let summary = tokio::select! {
            r = &mut pc.task => r.ok().flatten(),
            _ = cancel.cancelled() => {
                pc.abandon();
                None
            }
        };
        self.compacting.store(false, Ordering::Relaxed);
        summary.map(|s| (split, s))
    }

    /// 作废后台预压缩。历史被改写的每条路径都要调：指纹能抓住条数或末条
    /// 的变化，抓不住原地编辑（见 [`history_fingerprint`]）。
    pub(super) async fn drop_precompact(&self) {
        if let Some(pc) = self.precompact.lock().await.take() {
            pc.abandon();
        }
    }

    /// 手动压缩（`/compact`）。空闲时才能做 —— 压缩改写历史，
    /// 不能和跑动中的轮子并发。
    pub async fn compact_now(
        &self,
        model: riot_protocol::ModelEndpoint,
        sink: SessionSink,
    ) -> Result<(), SessionError> {
        let provider = crate::models::provider_from_endpoint(&model)
            .map_err(|e| SessionError::Internal(e.into()))?;
        let cancel = CancellationToken::new();
        // 占住 running：期间的插话照常排队，下一轮的收尾 drain 会捞到。
        {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return Err(SessionError::Busy);
            }
            *g = Some(cancel.clone());
        }
        self.hydrate().await;
        let mut history = self.history.lock().await.clone();
        // 和 run() 同一道自愈：历史里若有悬空 tool_use（上次中断/崩溃留下），
        // 总结请求发给严格校验的服务端同样 400，用户看到的只是一句
        // 莫名其妙的"压缩失败"。
        riot_core::repair::repair_tool_pairing(&mut history);
        let result = if history.is_empty() {
            Err(SessionError::invalid(ui_error!("kernel.compact.empty")))
        } else {
            // 后台已经算好一份且对得上就直接用；否则走瘦身路径现算。
            let outcome = match self.take_precompact(&history, &sink, &cancel).await {
                Some((split, summary)) => Some(
                    self.finish_compaction(&provider, &history, split, &summary)
                        .await,
                ),
                None => {
                    self.compact_history(&provider, &model.model, &history, None, &sink, cancel)
                        .await
                }
            };
            match outcome {
                Some(o) => {
                    *self.history.lock().await = o.history;
                    Ok((o.before_tokens, o.after_tokens))
                }
                None => Err(SessionError::Internal(ui_error!("kernel.compact.failed"))),
            }
        };
        if result.is_ok() {
            self.refresh_digest().await;
            // 活历史整段换成了总结，上次回退截下的尾巴没有原位可接。Redo 作废。
            self.clear_redo();
        }
        *self.running.lock().await = None;
        // `[约束]` 宣布完成必须在 running 释放**之后**。前端收到 Compacted
        // 会去拉快照对齐状态 —— 此刻快照必须已经是空闲，否则它把 busy=true
        // 吸进去，没有下一个事件会来清（手动压缩不是轮次，没有 Done），
        // 只能等 12 秒的看门狗兜底。
        result.map(|(before_tokens, after_tokens)| {
            let _ = sink.send(AgentEvent::Compacted {
                before_tokens,
                after_tokens,
                strategy: riot_protocol::event::CompactStrategy::FullSummary,
            });
        })
    }

    /// 工具产物（截图原图、过大工具结果）的落盘目录，会话专属。
    ///
    /// 根目录来自 [`SessionPersist::artifacts_root`]（配置目录下的
    /// `artifacts/`，见 [`crate::config::artifacts_root`]）；放配置目录下而不是
    /// 工作区:截图不是项目文件，出现在用户的 git status 里就是垃圾。没有
    /// 持久化通道的会话（单元测试）落到系统临时目录，绝不能落进用户真实
    /// 的配置目录。（压缩归档以前也在这里，现在并进了会话摘录，见
    /// [`crate::digest`]。）
    ///
    /// 目录建不出来也照常返回路径 —— 工具写不进时自行降级（消息里不带
    /// 路径），链路不断。
    pub(super) fn artifacts_dir(&self) -> std::path::PathBuf {
        let root = match &self.persist {
            Some(p) => p.artifacts_root.clone(),
            None => std::env::temp_dir().join("riot-artifacts"),
        };
        let dir = root.join(self.id.as_str());
        #[allow(clippy::disallowed_methods)]
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(error = %e, dir = %dir.display(), "工件目录建不出来，截图将不落盘");
        }
        dir
    }

    /// 主动压缩：历史超阈值就先总结再开工。
    ///
    /// 反应式（413 重试）是保命；这条是"到线就处理"—— 不主动的话，
    /// 会话会一直顶着窗口上限跑，每轮都在 413 的边缘反复横跳。
    /// 调用方放在追加本轮新消息**之前**：压的是旧账，新话骑在压缩后的历史上。
    ///
    /// 上一轮结束时若已在后台把总结算好（spawn_precompact），这里直接
    /// 落地，不等模型；没有或作废了才走阻塞的 compact_history。
    /// 失败不拦路：继续用完整历史，真溢出时反应式路径兜底。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn proactive_compact(
        &self,
        provider: &Arc<dyn Provider>,
        model: &str,
        history: &mut Vec<Message>,
        summary_shape: &riot_core::summarize::RequestShape,
        sink: &SessionSink,
        cancel: &CancellationToken,
        limits: &TurnLimits,
    ) {
        let history_tokens = provider.count_tokens(history);
        if history.is_empty() || history_tokens < limits.compact_threshold_tokens {
            return;
        }
        let outcome = match self.take_precompact(history, sink, cancel).await {
            Some((split, summary)) => {
                tracing::info!("换入后台预压缩的总结");
                Some(
                    self.finish_compaction(provider, history, split, &summary)
                        .await,
                )
            }
            None => {
                self.compact_history(
                    provider,
                    model,
                    history,
                    Some(summary_shape),
                    sink,
                    cancel.child_token(),
                )
                .await
            }
        };
        match outcome {
            Some(o) => {
                *history = o.history;
                *self.history.lock().await = history.clone();
                // 续接消息指着摘录，文件必须在请求发出之前是新的 ——
                // 这里在换完历史之后、主循环开跑之前同步写。
                self.refresh_digest().await;
                // 轮内原地宣布：轮子接着跑，busy 本来就该保持，
                // 而且 Compacted 后紧跟 RequestStart 的顺序有回放钉着。
                let _ = sink.send(AgentEvent::Compacted {
                    before_tokens: o.before_tokens,
                    after_tokens: o.after_tokens,
                    strategy: riot_protocol::event::CompactStrategy::FullSummary,
                });
            }
            None => tracing::warn!("主动压缩失败，本轮用完整历史"),
        }
    }
}
