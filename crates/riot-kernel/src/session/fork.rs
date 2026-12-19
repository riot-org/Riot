//! 分叉：从某条消息起一个新会话（可带 worktree），以及子 agent 的自我分叉。

use super::*;

/// 把目录 `src` 整棵复制到 `dst`：文件先试硬链接，不行再拷贝。分叉复制
/// 工件目录用 —— 截图原图动辄几 MB，而它们写下之后不再改。
/// `Ok(false)` = `src` 不存在，没东西可带。
#[allow(clippy::disallowed_methods)]
pub(super) fn link_tree(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<bool> {
    let rd = match std::fs::read_dir(src) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(dst)?;
    for entry in rd {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            link_tree(&from, &to)?;
        } else if std::fs::hard_link(&from, &to).is_err() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(true)
}

/// `cut_history_to` 的产物：锚点还在，尾巴留给 Redo。
pub(super) struct HistoryCut {
    pub(super) keep_id: String,
    pub(super) discarded_live: Vec<Message>,
    pub(super) discarded_archived: Vec<Message>,
}

/// 分叉点算出来的样子（见 `Session::fork_point`）。
pub(super) struct ForkPoint {
    pub(super) archived: Vec<Message>,
    pub(super) kept: Vec<Message>,
    /// 分叉点后面那条提问：它的切片就是分叉点那一刻的文件。最新一轮没有。
    pub(super) next_prompt: Option<String>,
    /// 分叉点就是原会话的最新一轮。
    pub(super) latest: bool,
}

impl ForkPoint {
    /// 新会话历史的最后一条。
    fn end_id(&self) -> String {
        self.kept
            .last()
            .map(|m| m.id().as_str().to_owned())
            .unwrap_or_default()
    }
}

/// 自我分叉的种子：父这一轮的请求形状 + 造调度器要的零件。
///
/// 分叉出的子 agent 要和父**同 system、同工具清单**（前缀缓存命中的前提，
/// 见 `subagent` 模块文档），所以这些东西在 run_inner 装配完就存一份，
/// Task 工具收到 `resume: "self"` 时从这里取。工具清单里 Task 已经换成了
/// 深度 1 的那份（同名同形，只是不能再分叉）。
///
/// 不放 `Arc<Registry>`：父的注册表里有深度 0 的 Task 工具，而它的 deps
/// 能摸到会话 —— 存回来就是引用环。存工具列表，用时现建注册表（便宜）。
#[derive(Clone)]
pub(super) struct ForkSeed {
    pub(super) system: String,
    /// 父的工具清单，`task_index` 位置是一个占位的深度 1 Task。分叉时用
    /// 带上分叉 agent id（作为 parent）的那份换掉 —— 同形，只是登记时知道
    /// 自己派的子 agent 该挂在谁下面。
    pub(super) tools: Vec<Arc<dyn Tool>>,
    pub(super) task_index: usize,
    pub(super) subagent_deps: crate::subagent::SubagentDeps,
    pub(super) prompt_ctx: PromptContext,
    pub(super) deferred: Option<Arc<riot_tools::tools::tool_search::DeferredPool>>,
    pub(super) gate: Arc<dyn PermissionGate>,
    pub(super) provider: Arc<dyn Provider>,
    pub(super) model: String,
    pub(super) max_turns: u32,
    pub(super) thinking: riot_protocol::ThinkingPolicy,
    pub(super) max_output_tokens_override: Option<u32>,
}

impl Session {
    /// 算分叉点：新会话要带的 (归档, 活历史)，以及分叉点后面那条提问。
    ///
    /// 不要求空闲：分叉点必须是已经结束的一轮，而跑轮期间历史只往后长，
    /// 前面那段是稳定的。正在跑、停在等用户决定的那一轮不行 —— 它还没有
    /// 结尾。
    pub(super) async fn fork_point(&self, message_id: &str) -> Result<ForkPoint, SessionError> {
        self.hydrate().await;
        // 先看有没有轮在跑，再锁历史：别的路径是先 running 后 history，
        // 两把一起拿的话顺序要一致。这中间开了新一轮也无妨 —— 新提问只会
        // 让下面算出的结尾更早落定。
        let turn_open =
            self.running.lock().await.is_some() || self.suspended.lock().await.suspension.is_some();
        let live = self.history.lock().await;
        let Some(i) = live.iter().position(|m| m.id().as_str() == message_id) else {
            drop(live);
            let compacted = self
                .ui_archive
                .lock()
                .await
                .iter()
                .any(|m| m.id().as_str() == message_id);
            return Err(SessionError::invalid(if compacted {
                ui_error!("kernel.fork.compacted")
            } else {
                ui_error!("kernel.history.notInContext")
            }));
        };
        // 这一轮的结尾：下一条提问之前的最后一条。
        let next = live[i + 1..]
            .iter()
            .position(|m| m.is_user_prompt())
            .map(|k| i + 1 + k);
        if next.is_none() && turn_open {
            return Err(SessionError::invalid(ui_error!("kernel.fork.turnOpen")));
        }
        let end = next.map_or(live.len() - 1, |n| n - 1);
        let kept = live[..=end].to_vec();
        let next_prompt = next.map(|n| live[n].id().as_str().to_owned());
        drop(live);
        let archived = self.ui_archive.lock().await.clone();
        Ok(ForkPoint {
            archived,
            kept,
            latest: next_prompt.is_none(),
            next_prompt,
        })
    }

    /// 分叉确认框要的数字（见 [`riot_protocol::ForkPreview`]）。只读，不占 `running`。
    pub async fn fork_preview(
        &self,
        message_id: &str,
    ) -> Result<riot_protocol::ForkPreview, SessionError> {
        let point = self.fork_point(message_id).await?;
        let turns = point
            .archived
            .iter()
            .chain(&point.kept)
            .filter(|m| m.is_user_prompt())
            .count();
        let slice = match (&point.next_prompt, self.checkpoints_dir()) {
            (Some(id), Some(dir)) => {
                crate::checkpoint::load_snapshot(&crate::checkpoint::slice_path(&dir, id))
            }
            _ => None,
        };
        let changed_after = match (&slice, &point.next_prompt) {
            (Some(snap), Some(id)) => {
                crate::checkpoint::preview(id, snap, &self.file_state.baselines(), None, &self.cwd)
                    .await
                    .files
            }
            _ => 0,
        };
        Ok(riot_protocol::ForkPreview {
            message_id: point.end_id(),
            turns,
            latest: point.latest,
            changed_after,
            has_slice: point.latest || slice.is_some(),
        })
    }

    /// 把到分叉点为止的对话复制成会话 `target`（见 docs/FORK_DESIGN.md）。
    ///
    /// 原会话一个字节都不动。新会话的东西全是复制出来的（transcript、切片、
    /// 基线、子 agent、工件），不引用原会话的任何文件：原会话删了它照样能用。
    /// transcript 最后写 —— 它在盘上就等于会话存在，前面哪步没做成都还能
    /// 收拾干净。
    ///
    /// `worktree` 有值时宿主已经把 worktree 建好、带上了原工作区的未提交
    /// 状态；这里把会话动过的文件落回分叉点那一刻（和回退同一套写回），
    /// 切片和基线里的路径搬到 worktree 下。仓库之外的路径不搬也不写。
    pub async fn fork_into(
        &self,
        message_id: &str,
        target: &SessionId,
        worktree: Option<&riot_protocol::ForkWorktree>,
    ) -> Result<Forked, SessionError> {
        let Some(p) = &self.persist else {
            return Err(SessionError::Internal(ui_error!("kernel.fork.failed")));
        };
        let point = self.fork_point(message_id).await?;
        let end_id = point.end_id();
        let ForkPoint {
            archived,
            kept,
            next_prompt,
            latest,
        } = point;
        if p.store.path_of(target).exists() {
            return Err(SessionError::Internal(ui_error!("kernel.fork.failed")));
        }
        let relocate = |path: &std::path::Path| match worktree {
            Some(w) => w.relocate(path),
            None => path.to_path_buf(),
        };
        let root = relocate(&self.cwd);

        // 切片：只带留下的那些提问的。head 对新会话自己的基线重拍（见下）。
        let src_ckpt = crate::checkpoint::dir_of(p.store.dir(), self.id.as_str());
        let dst_ckpt = crate::checkpoint::dir_of(p.store.dir(), target.as_str());
        let prompt_ids: Vec<String> = kept
            .iter()
            .filter(|m| m.is_user_prompt())
            .map(|m| m.id().as_str().to_owned())
            .collect();
        crate::checkpoint::copy_slices(&src_ckpt, &dst_ckpt, &prompt_ids, relocate);

        // 分叉点后面那条提问发出时拍的切片 = 分叉点那一刻的文件。它列的也正是
        // 那一刻的基线集合。
        let slice = next_prompt.as_deref().and_then(|id| {
            crate::checkpoint::load_snapshot(&crate::checkpoint::slice_path(&src_ckpt, id))
        });
        let all_baselines = self.file_state.baselines();

        // worktree 里的文件落回分叉点：切片里的写回去，分叉点之后才动的回到
        // v0（或删掉）—— 和回退一样。最新一轮不用落，此刻的就是那一刻的。
        let files = match worktree {
            None => None,
            Some(w) => Some(match (&slice, latest) {
                (_, true) => riot_protocol::ForkFiles::default(),
                (Some(snap), false) => {
                    let snap = snap.relocated(|path| w.covers(path).then(|| w.relocate(path)));
                    let current: Vec<(std::path::PathBuf, Option<String>)> = all_baselines
                        .iter()
                        .filter(|(path, _)| w.covers(path))
                        .map(|(path, v0)| (w.relocate(path), v0.clone()))
                        .collect();
                    // 新会话还没有文件状态缓存（它还没开张），写回要失效的缓存给个空的。
                    let cache = riot_runtime::MemoryFileState::shared();
                    let r =
                        crate::checkpoint::apply(&src_ckpt, &snap, &current, cache.as_ref(), &root)
                            .await;
                    riot_protocol::ForkFiles {
                        restored: r.restored,
                        deleted: r.deleted,
                        skipped: r.skipped,
                        failed: r.failed,
                        stale: false,
                    }
                }
                (None, false) => riot_protocol::ForkFiles {
                    stale: true,
                    ..Default::default()
                },
            }),
        };

        // 改动基线：只带分叉点之前已经登记过的文件。分叉点就是最新一轮时全带。
        // 切片缺了也全带 —— 多显示几个文件，好过漏掉。
        let mut baselines = all_baselines;
        if let Some(snap) = &slice {
            let known: std::collections::HashSet<&std::path::Path> = snap.paths().collect();
            baselines.retain(|(path, _)| known.contains(path.as_path()));
        }
        let baselines: Vec<(std::path::PathBuf, Option<String>)> = baselines
            .into_iter()
            .map(|(path, v0)| (relocate(&path), v0))
            .collect();
        if !baselines.is_empty() {
            let path = crate::changes::baselines_path(p.store.dir(), target.as_str());
            if let Err(e) = crate::changes::save_baselines(&path, &baselines) {
                tracing::warn!(error = %e, "分叉的改动基线没写上，新会话的改动栏会是空的");
            }
        }
        // head 是脏检查的对照：新会话"上一轮结束后"看到的磁盘就是此刻的磁盘
        // （进 worktree 的话，是刚落回分叉点的那份）。
        let head_paths: Vec<std::path::PathBuf> =
            baselines.iter().map(|(path, _)| path.clone()).collect();
        let head = crate::checkpoint::capture(&dst_ckpt, head_paths).await;
        if let Err(e) =
            crate::checkpoint::save_snapshot(&crate::checkpoint::head_path(&dst_ckpt), &head)
        {
            tracing::warn!(error = %e, "分叉的 head 检查点没写上");
        }

        // 子 agent：只带留下的历史里那些 Task 调用开出来的。
        let calls: std::collections::HashSet<&riot_protocol::id::ToolUseId> = archived
            .iter()
            .chain(&kept)
            .flat_map(|m| m.tool_use_ids())
            .collect();
        let dst_subagents = p.store.subagents_of(target);
        self.tasks.copy_for_fork(&dst_subagents, &calls).await;

        // 工件：消息里按绝对路径引用原会话的工件目录。整个目录链接过去，
        // 写 transcript 时把路径前缀换成新会话的。
        let src_art = p.artifacts_root.join(self.id.as_str());
        let dst_art = p.artifacts_root.join(target.as_str());
        let rewrite = match link_tree(&src_art, &dst_art) {
            Ok(true) => Some((
                src_art.to_string_lossy().into_owned(),
                dst_art.to_string_lossy().into_owned(),
            )),
            Ok(false) => None,
            Err(e) => {
                tracing::warn!(error = %e, "分叉的工件没带过去，新会话里截图和大结果的路径指向原会话");
                None
            }
        };

        let clock: Arc<dyn riot_protocol::tool::Clock> =
            Arc::new(riot_providers::watchdog::TokioClock);
        let meta = riot_store::TranscriptMeta {
            id: target.clone(),
            root,
            created_at_ms: clock.now_ms(),
        };
        let origin = riot_store::ForkOrigin {
            session: self.id.clone(),
            message: end_id.clone(),
            worktree: worktree.cloned(),
        };
        let written = p
            .store
            .write_fork(
                &meta,
                &origin,
                &archived,
                &kept,
                rewrite.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
            )
            .await;
        if let Err(e) = written {
            tracing::error!(error = %e, "分叉的 transcript 没写上");
            crate::checkpoint::remove_all(&dst_ckpt);
            crate::changes::remove_baselines(&crate::changes::baselines_path(
                p.store.dir(),
                target.as_str(),
            ));
            let _ = p.store.remove_subagents(target).await;
            #[allow(clippy::disallowed_methods)]
            let _ = std::fs::remove_dir_all(&dst_art);
            return Err(SessionError::Internal(ui_error!("kernel.fork.failed")));
        }
        tracing::info!(
            from = %self.id.as_str(),
            to = %target.as_str(),
            turns = prompt_ids.len(),
            worktree = worktree.is_some(),
            "分叉了一个会话"
        );
        Ok(Forked { end: end_id, files })
    }

    /// 截断内存历史到 `keep_id`（含）。不落盘、不做善后。
    pub(super) async fn cut_history_to(&self, keep_id: &str) -> Result<HistoryCut, SessionError> {
        let mut live = self.history.lock().await;
        let mut archived = self.ui_archive.lock().await;
        if let Some(i) = live.iter().position(|m| m.id().as_str() == keep_id) {
            return Ok(HistoryCut {
                keep_id: keep_id.to_owned(),
                discarded_live: live.split_off(i + 1),
                discarded_archived: Vec::new(),
            });
        }
        if let Some(i) = archived.iter().position(|m| m.id().as_str() == keep_id) {
            return Ok(HistoryCut {
                keep_id: keep_id.to_owned(),
                discarded_live: std::mem::take(&mut *live),
                discarded_archived: archived.split_off(i + 1),
            });
        }
        drop(live);
        drop(archived);
        Err(self.missing_message_error(keep_id).await)
    }

    /// 分叉出来之后的第一轮：告诉模型它现在是另一个会话。
    ///
    /// 历史是从原会话原样抄来的：里面可能有一句"你是会话 X"（回忆开着时
    /// 首条消息带的），也有对文件的旧印象。两件事都要说 —— 身份换了；
    /// 工作区和原会话共用时，分叉点之后原会话可能又改过文件；进了 worktree
    /// 时，历史里的路径都还指着原工作区。只说一次。
    pub(super) fn fork_note(&self) -> Option<UserContent> {
        let origin = self
            .fork_note_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        let mut text = String::from(
            "This conversation was forked from another session at the point where the history \
             above ends. It is now a separate conversation; the original one goes on by itself.",
        );
        if self.digests_dir().is_some() {
            text.push_str(&format!(
                " You are now session `{}`, forked from `{}`; earlier mentions of a session id \
                 refer to the original.",
                self.id.as_str(),
                origin.session.as_str()
            ));
        }
        match &origin.worktree {
            // 历史里的路径都指着原工作区。改写消息正文会把工具调用的原文也改掉，
            // 不如明说一句对应关系。
            Some(w) => text.push_str(&format!(
                " Your working directory is now `{}`, a separate git worktree on branch `{}`. \
                 Paths under `{}` in earlier messages refer to the same files here; do not edit \
                 `{}`.",
                self.cwd.display(),
                w.branch,
                w.repo_root.display(),
                w.repo_root.display()
            )),
            None => text.push_str(
                " Both sessions work in the same workspace, so files may have changed after the \
                 fork point. Read a file again before you edit it.",
            ),
        }
        Some(UserContent::Attachment(Attachment::SystemReminder { text }))
    }

    /// 自我分叉：用本轮的种子造一个和父同形的子 agent 任务。
    ///
    /// 历史取**此刻**的活历史 —— 含把它分叉出来的那条 assistant 消息；末尾
    /// 悬空的 tool_use 由 [`crate::subagent::fork_prelude`] 补齐。调度器用
    /// 和父同一条装配路（`build_scheduler`）：同一个文件状态缓存（分叉
    /// 继承了父读过什么，改动追踪也要记在同一本账上）、同一个沙箱、同一个
    /// 权限闸。
    ///
    /// `[取舍]` 浏览器和终端面板也共享。它们是会话级独占资源，分叉和父
    /// 同时操作会打架 —— 但分叉的本意是接管实质工作、父退到协调，真正
    /// 并发驾驶浏览器的情形靠 Task 的提示词约束。给分叉 NoBrowser 会让它
    /// 面对一段"刚才浏览器里看到……"的历史却没有浏览器，更糟。
    pub(super) async fn fork_job(
        &self,
        agent_id: &riot_protocol::id::AgentId,
        title: &str,
        prompt: &str,
        fork_call: &riot_protocol::id::ToolUseId,
    ) -> Result<crate::subagent::Job, String> {
        if self.closing.load(Ordering::Relaxed) {
            return Err("会话正在关闭，不能分叉。".into());
        }
        let seed = self
            .fork_seed
            .lock()
            .await
            .clone()
            .ok_or("这一轮还没装配完，暂时不能分叉；稍后再试。")?;
        let last = self
            .last_turn
            .lock()
            .await
            .clone()
            .ok_or("这个会话还没跑过完整的一轮，不能分叉。")?;

        // 分叉里的 Task 要知道自己住在哪个 agent 里（它派的子 agent 挂在
        // 这个 id 下面）。占位那份换成带真 id 的，形状不变。
        let mut tools = seed.tools.clone();
        tools[seed.task_index] = Arc::new(crate::subagent::TaskTool::nested(
            seed.subagent_deps.clone(),
            agent_id.clone(),
        ));
        // 分叉总在后台跑，权限弹窗要带归属（见 subagent::Attributed）。
        // 只改 describe，工具清单的 name / schema / prompt 和父一致。
        // 标签就是任务标题本身，"后台任务「…」"那层措辞由前端按语言给。
        let registry = Registry::new(crate::subagent::Attributed::wrap_all(tools, title))
            .map(Arc::new)
            .map_err(|e| format!("分叉的工具装配失败：{e}"))?;
        let sandbox = self
            .sandbox
            .lock()
            .await
            .as_ref()
            .map(|c| Arc::clone(&c.active));
        let python_venv = self.python_venv().await;
        let plugin_runtime = crate::plugins::runtime_of(&self.load_plugins().await);
        let clock: Arc<dyn riot_protocol::tool::Clock> =
            Arc::new(riot_providers::watchdog::TokioClock);
        let scheduler = self.build_scheduler(
            ToolAssembly {
                registry,
                prompt_ctx: seed.prompt_ctx.clone(),
                deferred: seed.deferred.clone(),
            },
            Arc::clone(&clock),
            last.caps,
            Arc::clone(&seed.gate),
            ExecEnv {
                python_venv: python_venv.as_deref(),
                plugins: &plugin_runtime,
            },
            sandbox,
        );

        self.hydrate().await;
        let mut messages = self.history.lock().await.clone();
        let logged = messages.len();
        messages.push(crate::subagent::fork_prelude(
            &messages, agent_id, fork_call, prompt,
        ));

        let log = self.subagent_transcripts().map(|t| {
            t.open(riot_store::TranscriptMeta {
                id: SessionId::from_raw(agent_id.as_str().to_owned()),
                root: self.cwd.clone(),
                created_at_ms: clock.now_ms(),
            })
        });

        Ok(crate::subagent::Job {
            agent_id: agent_id.clone(),
            kind: crate::subagent::Kind::Fork,
            title: title.to_owned(),
            provider: seed.provider,
            model: seed.model,
            system: seed.system,
            tools: Arc::new(scheduler),
            messages,
            max_turns: seed.max_turns,
            thinking: seed.thinking,
            max_output_tokens_override: seed.max_output_tokens_override,
            log,
            logged,
            // 界面从分叉说明那条看起：前面是父会话的对话，用户正对着它。
            view_from: logged,
        })
    }
}
