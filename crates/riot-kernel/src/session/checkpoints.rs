//! 按用户气泡回退文件：拍照、预览、回退与重做（见 crate::checkpoint）。

use super::*;

impl Session {
    /// 本会话经工具改过的文件，及各自改动前的内容。改动视图用。
    pub async fn changes(&self) -> Vec<crate::changes::FileChange> {
        // 基线在水合时从磁盘（或对话记录）装回来。不先水合的话，
        // 重启后只打开改动面板会看到空的 —— 历史还没加载，基线也没有。
        self.hydrate().await;
        crate::changes::collect(&self.cwd, self.file_state.baselines()).await
    }

    /// 工作区相对所选基线的差异(Git 面板)。跟对话历史无关,
    /// 不用水合 —— 只是以会话的项目目录为根跑 git。
    pub async fn git_changes(&self, base: Option<&str>) -> riot_protocol::GitChanges {
        crate::git_changes::collect(&self.cwd, base).await
    }

    pub(super) fn checkpoints_dir(&self) -> Option<std::path::PathBuf> {
        self.persist
            .as_ref()
            .map(|p| crate::checkpoint::dir_of(p.store.dir(), self.id.as_str()))
    }

    /// 有文件切片的用户提问 id。切回会话时界面靠它决定画不画回退。
    pub fn checkpoint_ids(&self) -> Vec<String> {
        self.checkpoints_dir()
            .map(|d| crate::checkpoint::list_ids(&d))
            .unwrap_or_default()
    }

    /// 还有没走完的 Restore 可以 Redo（栈非空）。
    pub fn redo_available(&self) -> bool {
        self.checkpoints_dir()
            .is_some_and(|d| crate::checkpoint::redo_available(&d))
    }

    pub(super) fn clear_redo(&self) {
        if let Some(dir) = self.checkpoints_dir() {
            crate::checkpoint::clear_redo(&dir);
        }
    }

    pub(super) fn baseline_paths(&self) -> Vec<std::path::PathBuf> {
        self.file_state
            .baselines()
            .into_iter()
            .map(|(p, _)| p)
            .collect()
    }

    pub(super) async fn capture_checkpoint(&self, user_msg_id: &str) {
        let Some(dir) = self.checkpoints_dir() else {
            return;
        };
        // 同一条提问改了重发：上次跑完的终点作废，别拿它和新起点比。
        crate::checkpoint::remove_end(&dir, user_msg_id);
        let snap = crate::checkpoint::capture(&dir, self.baseline_paths()).await;
        if let Err(e) = crate::checkpoint::save_snapshot(
            &crate::checkpoint::slice_path(&dir, user_msg_id),
            &snap,
        ) {
            tracing::warn!(error = %e, "检查点没写上盘");
        }
    }

    /// 轮次结束 / 回退 / 前进之后：刷 head，顺手清掉没人引用的 blob。
    /// 这些时刻都在 `running` 下，和拍切片串行（见 checkpoint 模块文档）。
    /// 返回磁盘和上一份 head 比变了没有。
    pub(super) async fn write_head_checkpoint(&self) -> bool {
        let Some(dir) = self.checkpoints_dir() else {
            return false;
        };
        let last = crate::checkpoint::load_snapshot(&crate::checkpoint::head_path(&dir));
        let snap = crate::checkpoint::capture(&dir, self.baseline_paths()).await;
        if let Err(e) = crate::checkpoint::save_snapshot(&crate::checkpoint::head_path(&dir), &snap)
        {
            tracing::warn!(error = %e, "head 检查点没写上盘");
        }
        crate::checkpoint::gc(&dir);
        !last.is_some_and(|last| crate::checkpoint::same_disk(&last, &snap))
    }

    /// 轮次结束：把刚写的 head 另存成这一轮的终点，每轮的改动卡靠它。
    ///
    /// 不能用下一条提问的切片代替：两轮之间用户自己改的内容会算到这一轮
    /// 头上。`submitted` 是本轮追加的提问；没有（后台任务唤醒、续跑、重新
    /// 生成）就算在最近那条提问上 —— 界面上它们也接在那一轮后面。
    /// `disk_changed` 是 [`Self::write_head_checkpoint`] 的返回值。
    pub(super) async fn write_turn_end(&self, submitted: Option<&MessageId>, disk_changed: bool) {
        let Some(dir) = self.checkpoints_dir() else {
            return;
        };
        let id = match submitted {
            // 切片不在了 = 提问已经撤回，这一轮不存在。
            Some(id) => Some(id.as_str().to_owned())
                .filter(|id| crate::checkpoint::slice_path(&dir, id).is_file()),
            None => self.turn_refs(&dir).await.pop().map(|t| t.prompt),
        };
        let Some(id) = id else { return };
        let Some(head) = crate::checkpoint::load_snapshot(&crate::checkpoint::head_path(&dir))
        else {
            return;
        };
        // 被唤醒的一轮什么都没改：终点照旧。用户在它之前撤销过的话，重写会把
        // 撤销算成这一轮的改动，卡片上的「恢复」也跟着没了。
        if submitted.is_none() && !disk_changed && crate::checkpoint::end_path(&dir, &id).is_file()
        {
            return;
        }
        if let Err(e) =
            crate::checkpoint::save_snapshot(&crate::checkpoint::end_path(&dir, &id), &head)
        {
            tracing::warn!(error = %e, "这一轮的终点没写上盘");
        }
    }

    /// 各轮的起点，按对话顺序（含压缩前归档的）。
    async fn turn_refs(&self, dir: &std::path::Path) -> Vec<crate::checkpoint::TurnRef> {
        let have: std::collections::HashSet<String> =
            crate::checkpoint::list_ids(dir).into_iter().collect();
        let live = self.history.lock().await;
        let archived = self.ui_archive.lock().await;
        let mut out: Vec<crate::checkpoint::TurnRef> = Vec::new();
        for m in archived.iter().chain(live.iter()) {
            if !m.is_user_prompt() {
                continue;
            }
            let id = m.id().as_str().to_owned();
            if have.contains(&id) {
                out.push(crate::checkpoint::TurnRef {
                    prompt: id,
                    follow_ups: Vec::new(),
                });
            } else if let Some(turn) = out.last_mut() {
                turn.follow_ups.push(id);
            }
        }
        out
    }

    /// 各轮各改了什么：比每轮起点和终点的两份切片。给 `message_id` 就只算
    /// 那一轮并带逐行差异；不给是全部轮，只有文件和行数。
    pub async fn turn_changes(&self, message_id: Option<&str>) -> Vec<riot_protocol::TurnChanges> {
        self.hydrate().await;
        let Some(dir) = self.checkpoints_dir() else {
            return Vec::new();
        };
        let turns = self.turn_refs(&dir).await;
        let baselines = self.file_state.baselines().into_iter().collect();
        let (root, only) = (self.cwd.clone(), message_id.map(str::to_owned));
        let memo = Arc::clone(&self.turn_stats);
        // 读盘加逐行比对，长会话要算几十上百轮，不占异步线程。
        tokio::task::spawn_blocking(move || {
            crate::checkpoint::turn_changes(&dir, &root, &turns, &baselines, only.as_deref(), &memo)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "各轮改动没算出来");
            Vec::new()
        })
    }

    /// 撤销一轮的文件改动（`redo` 时放回去）。对话不动 —— 要连对话一起退用
    /// [`Self::restore`]。模型在下一条提问时会被告知（见 [`Self::undo_note`]）。
    pub async fn undo_turn(&self, message_id: &str, redo: bool) -> Result<(), SessionError> {
        use crate::checkpoint::UndoError;
        self.with_idle_lock(async {
            let unavailable = || SessionError::invalid(ui_error!("kernel.history.undoUnavailable"));
            let Some(dir) = self.checkpoints_dir() else {
                return Err(unavailable());
            };
            if !self
                .turn_refs(&dir)
                .await
                .iter()
                .any(|t| t.prompt == message_id)
            {
                return Err(unavailable());
            }
            let files = crate::checkpoint::undo_turn(
                &dir,
                &self.cwd,
                message_id,
                &self.file_state.baselines().into_iter().collect(),
                self.file_state_for_tools().as_ref(),
                redo,
            )
            .await
            .map_err(|e| match e {
                UndoError::Unavailable => unavailable(),
                UndoError::Conflict(files) => SessionError::invalid(ui_error!(
                    "kernel.history.undoConflict",
                    files = files.join(", ")
                )),
                UndoError::Write { path, error } => SessionError::invalid(ui_error!(
                    "kernel.history.undoWriteFailed",
                    path = path,
                    error = error
                )),
            })?;
            if !files.is_empty() {
                crate::checkpoint::push_undo_note(
                    &dir,
                    crate::checkpoint::UndoNote {
                        message_id: message_id.to_owned(),
                        undone: !redo,
                        files,
                    },
                );
            }
            // head 是「回退」脏检查的对照，不刷的话这次撤销会被当成用户手改。
            self.write_head_checkpoint().await;
            Ok(())
        })
        .await
    }

    /// 上次说话之后用户撤销 / 恢复了哪些改动。说过一次就清。
    pub(super) fn undo_note(&self) -> Option<Attachment> {
        let notes = crate::checkpoint::take_undo_notes(&self.checkpoints_dir()?);
        crate::prompt::undo_reminder(&notes)
    }

    pub(super) async fn apply_snapshot(
        &self,
        dir: &std::path::Path,
        snap: &crate::checkpoint::FileSnapshot,
    ) -> RestoreResult {
        crate::checkpoint::apply(
            dir,
            snap,
            &self.file_state.baselines(),
            self.file_state_for_tools().as_ref(),
            &self.cwd,
        )
        .await
    }

    pub(super) async fn apply_checkpoint_if_present(&self, user_msg_id: &str) {
        let Some(dir) = self.checkpoints_dir() else {
            return;
        };
        let Some(snap) =
            crate::checkpoint::load_snapshot(&crate::checkpoint::slice_path(&dir, user_msg_id))
        else {
            return;
        };
        crate::checkpoint::clear_undo_notes(&dir);
        // 这一轮要重来：上次的终点（连同撤没撤过）作废。
        crate::checkpoint::remove_end(&dir, user_msg_id);
        let report = self.apply_snapshot(&dir, &snap).await;
        if !report.failed.is_empty() {
            tracing::warn!(failed = report.failed.len(), "重发前写回检查点有文件失败");
        }
    }

    pub(super) async fn require_live_user_prompt(&self, message_id: &str) -> Result<(), SessionError> {
        let live = self.history.lock().await;
        let Some(m) = live.iter().find(|m| m.id().as_str() == message_id) else {
            drop(live);
            return Err(self.missing_message_error(message_id).await);
        };
        if !m.is_user_prompt() {
            return Err(SessionError::invalid(ui_error!(
                "kernel.history.resendNotPrompt"
            )));
        }
        Ok(())
    }

    /// 回退预览：会动哪些文件、有没有手改、哪些跳过。不占 `running`。
    pub async fn restore_preview(
        &self,
        message_id: &str,
    ) -> Result<riot_protocol::RestorePreview, SessionError> {
        self.hydrate().await;
        self.require_live_user_prompt(message_id).await?;
        let Some(dir) = self.checkpoints_dir() else {
            return Err(SessionError::invalid(ui_error!(
                "kernel.history.noCheckpoint"
            )));
        };
        let Some(snap) =
            crate::checkpoint::load_snapshot(&crate::checkpoint::slice_path(&dir, message_id))
        else {
            return Err(SessionError::invalid(ui_error!(
                "kernel.history.noCheckpoint"
            )));
        };
        let head = crate::checkpoint::load_snapshot(&crate::checkpoint::head_path(&dir));
        Ok(crate::checkpoint::preview(
            message_id,
            &snap,
            &self.file_state.baselines(),
            head.as_ref(),
            &self.cwd,
        )
        .await)
    }

    /// 丢掉这条用户提问的回复及之后的对话，文件回到它发出时。提问留下。
    pub async fn restore(&self, message_id: &str) -> Result<RestoreResult, SessionError> {
        self.with_idle_lock(async {
            self.require_live_user_prompt(message_id).await?;
            let Some(dir) = self.checkpoints_dir() else {
                return Err(SessionError::invalid(ui_error!(
                    "kernel.history.noCheckpoint"
                )));
            };
            let Some(snap) =
                crate::checkpoint::load_snapshot(&crate::checkpoint::slice_path(&dir, message_id))
            else {
                return Err(SessionError::invalid(ui_error!(
                    "kernel.history.noCheckpoint"
                )));
            };
            // 校验都过了才动手。先停子 agent 再拍现场、再写盘：被截掉的轮次
            // 后面可能还有子 agent 在往这些文件里写，晚一步它就把刚写回的
            // 内容又盖掉（cancel 只是令牌，尽力而为；after_history_cut 里
            // 还会再喊一次，幂等）。
            self.tasks.cancel_all();
            let files = crate::checkpoint::capture(&dir, self.baseline_paths()).await;
            let baselines = crate::checkpoint::store_baselines(&dir, &self.file_state.baselines());
            let cut = self.cut_history_to(message_id).await?;
            if let Err(e) = crate::checkpoint::push_redo(
                &dir,
                &crate::checkpoint::RedoDump {
                    files,
                    baselines,
                    discarded_live: cut.discarded_live,
                    discarded_archived: cut.discarded_archived,
                },
            ) {
                tracing::warn!(error = %e, "redo 栈没写上盘，这次回退将无法 Redo");
            }
            crate::checkpoint::clear_undo_notes(&dir);
            let mut result = self.apply_snapshot(&dir, &snap).await;
            // head 是脏检查的对照。回退刚把磁盘换成切片，不刷的话下一次
            // 预览会把这次回退本身当成"用户手改过"报出来。
            self.write_head_checkpoint().await;
            if let Some(p) = &self.persist {
                p.log.append_rewind(&cut.keep_id);
            }
            let env_seen = crate::env::last_snapshot_text(&self.history.lock().await);
            self.after_history_cut(env_seen).await;
            result.redo_available = crate::checkpoint::redo_available(&dir);
            Ok(result)
        })
        .await
    }

    /// 把最近一次 Restore 撤回去。
    pub async fn redo(&self) -> Result<RestoreResult, SessionError> {
        self.with_idle_lock(async {
            let Some(dir) = self.checkpoints_dir() else {
                return Err(SessionError::invalid(ui_error!("kernel.history.noRedo")));
            };
            let Some(dump) = crate::checkpoint::pop_redo(&dir) else {
                return Err(SessionError::invalid(ui_error!("kernel.history.noRedo")));
            };
            let mut result = self.apply_snapshot(&dir, &dump.files).await;
            // 回退时被 forget 掉的基线（切片之后新建的文件）补回来，不然
            // 文件在盘上、改动栏里却没了。`note_baseline` 只补空缺，已有的
            // 不会被盖；只挑缺的补是为了少写几次基线 sidecar。
            {
                let have: std::collections::HashSet<std::path::PathBuf> =
                    self.baseline_paths().into_iter().collect();
                let cache = self.file_state_for_tools();
                for (path, before) in crate::checkpoint::resolve_baselines(&dir, &dump.baselines) {
                    if !have.contains(&path) {
                        cache.note_baseline(path, before);
                    }
                }
            }
            // `[约束]` 必须在上面读完这层的正文和 v0 之后：弹掉的层不再被
            // redo.json 引用，这里面的 gc 会把只有它引用的 blob 删掉。
            self.write_head_checkpoint().await;
            {
                let mut live = self.history.lock().await;
                let mut archived = self.ui_archive.lock().await;
                archived.extend(dump.discarded_archived);
                live.extend(dump.discarded_live);
            }
            if let Some(p) = &self.persist {
                p.log.append_unrewind();
            }
            result.redo_available = crate::checkpoint::redo_available(&dir);
            let env_seen = crate::env::last_snapshot_text(&self.history.lock().await);
            *self.live_stream.lock().await = LiveStream::default();
            // 只换指纹，档位和多任务准则不重置：forget_injected 防的是"模型
            // 以为还看得见、其实被截掉了"，而 Redo 把截掉的原样接回来，历史只
            // 多不少。前面那次 Restore 已经把它们重置过，留着只会让下一轮多注
            // 一次，不会少注。接回的位置对不对靠 Redo 栈的作废规则保证：任何
            // 让历史往前长或改形状的操作都会清掉它（发消息、唤醒轮、重新生成、
            // 改了重发、删除、手动压缩）。
            self.env_memory.lock().await.seen = env_seen;
            Ok(result)
        })
        .await
    }
}
