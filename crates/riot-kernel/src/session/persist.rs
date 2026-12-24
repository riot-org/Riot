//! 会话的落盘与恢复：惰性水合、transcript 写入、摘录、子 agent 记录和文件基线的复原。

use super::*;

impl Session {
    /// 挂上摘录写入器。宿主创建/恢复会话之后调一次。
    pub fn attach_digests(&self, w: Arc<crate::digest::DigestWriter>) {
        let _ = self.links.digests.set(w);
    }

    /// 这个项目的摘录目录 —— 提示词里指给模型的路径。没挂写入器或用户
    /// 关掉了功能就是 None，提示词那一节整个不出现。
    pub(super) fn digests_dir(&self) -> Option<std::path::PathBuf> {
        self.links.digests.get().and_then(|w| w.project_dir(&self.cwd))
    }

    /// 这个会话自己的摘录文件 —— 压缩续接消息里指给模型的路径。不看
    /// 「历史会话回忆」开关（压缩归档不是用户能关的）；没挂写入器（单元
    /// 测试）才是 None，续接消息的措辞退回"只有总结"。
    pub(super) fn digest_path(&self) -> Option<std::path::PathBuf> {
        self.links.digests.get().map(|w| w.path_for(&self.cwd, &self.id))
    }

    /// 重写这个会话的摘录（见 [`crate::digest`] 的触发点清单）。
    ///
    /// 快照在写入器的项目锁里取：界面归档 + 活历史 + 此刻的标题。写失败
    /// 由写入器告警，这里不关心结果 —— 摘录是缓存。
    pub async fn refresh_digest(&self) {
        let Some(w) = self.links.digests.get() else { return };
        // 没水合过的会话历史是空的 —— 不先水合，改一次名字就把摘录当成
        // "历史被删空了"收掉。
        self.hydrate().await;
        w.write_with(&self.cwd, || async {
            let mut messages = self.ui_archive.lock().await.clone();
            messages.extend(self.history.lock().await.iter().cloned());
            let created = match self.created_at_ms.load(Ordering::Relaxed) {
                0 => self
                    .persist
                    .as_ref()
                    .map(|p| p.log.meta().created_at_ms)
                    .unwrap_or(0),
                t => t,
            };
            crate::digest::DigestSnapshot {
                id: self.id.clone(),
                root: self.cwd.clone(),
                title: self.title().await,
                created_at_ms: created,
                messages,
            }
        })
        .await;
    }

    /// 确保历史已从磁盘加载。恰好一次；没有持久化通道时是空操作。
    ///
    /// 必须发生在**任何**读或写历史的路径之前：跑轮次、拉历史、判断
    /// 第一句话。漏一处的表现是"切回会话少了前半段"或"模型失忆"。
    pub(super) async fn hydrate(&self) {
        self.hydrated
            .get_or_init(|| async {
                let Some(p) = &self.persist else { return };
                let parts = p.store.load_parts(&self.id).await;
                if let Some(m) = &parts.meta {
                    self.created_at_ms.store(m.created_at_ms, Ordering::Relaxed);
                }
                self.restore_baselines(&parts.archived, &parts.live);
                self.restore_tasks(&parts.archived, &parts.live).await;
                // 上个进程加载过的延迟工具：历史说"已加载"，请求里就得有。
                // 归档那段也算 —— 压缩不会让加载过的工具失效。
                self.discovered_tools
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(riot_tools::tools::tool_search::loaded_in_history(
                        parts.archived.iter().chain(&parts.live),
                    ));
                // 分叉出来、还停在分叉点：历史的最后一条正是来源记下的那条。
                // 分叉后说过话就不提了 —— 那一轮已经带着提醒进了历史。
                if let Some(o) = parts.forked_from.as_ref().filter(|o| {
                    parts
                        .live
                        .last()
                        .is_some_and(|m| m.id().as_str() == o.message)
                }) {
                    *self
                        .fork_note_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(o.clone());
                }
                *self.ui_archive.lock().await = parts.archived;
                // 上次停在等用户决定：卡片和已收到的答案原样还原，补答完照样续跑。
                *self.suspended.lock().await = parts.suspended.unwrap_or_default();
                if parts.live.is_empty() {
                    return;
                }
                // 环境指纹随水合恢复：上一个进程注入的快照还躺在活历史里，
                // 对模型仍然有效（契约：没有新快照就是没变）。指纹必须指向
                // 它 —— 否则重启后环境变空的那一轮会被"首轮安静跳过"吞掉，
                // 模型拿着昨天的快照当现状（截图里那次 linux.do 翻车）。
                self.env_memory.lock().await.seen = crate::env::last_snapshot_text(&parts.live);
                // 自愈：老索引可能没存自动标题，从水合出来的历史找回。
                {
                    let mut titles = self.titles.lock().await;
                    let auto = &mut titles.auto;
                    if auto.is_none() {
                        *auto = parts.live.iter().find_map(|m| match m {
                            Message::User { content, .. } => content.iter().find_map(|c| match c {
                                UserContent::Text { text } => title_excerpt(text),
                                _ => None,
                            }),
                            _ => None,
                        });
                    }
                }
                *self.history.lock().await = parts.live;
            })
            .await;
    }

    /// 等待所有已提交的追加落盘（transcript 和子 agent 登记表快照）。退出钩子用。
    pub async fn flush_log(&self) {
        if let Some(p) = &self.persist {
            p.log.flush().await;
        }
        self.tasks.flush().await;
    }

    /// 落盘并关闭 transcript 文件句柄。删除会话前必须调用 ——
    /// Windows 删不掉还开着的文件。
    pub async fn close_log(&self) {
        if let Some(p) = &self.persist {
            p.log.shutdown().await;
        }
    }

    pub(super) fn baselines_path(&self) -> Option<std::path::PathBuf> {
        self.persist
            .as_ref()
            .map(|p| crate::changes::baselines_path(p.store.dir(), self.id.as_str()))
    }

    /// 给工具用的文件状态：本会话的读写缓存，改动基线顺手落盘（会持久化的
    /// 会话）。主 agent 的调度器直接用它；子 agent 只借它记基线 —— 子 agent
    /// 改的文件也是这个会话改的，改动栏要算得上。
    pub(super) fn file_state_for_tools(&self) -> Arc<dyn FileStateCache> {
        match self.baselines_path() {
            Some(p) => Arc::new(crate::changes::PersistingBaselines::new(
                Arc::clone(&self.file_state),
                p,
            )),
            None => Arc::clone(&self.file_state) as Arc<dyn FileStateCache>,
        }
    }

    /// 重启后把子 agent 登记表装回内存（照 Cursor：重启之后子 agent 的会话
    /// 照样能点开）。有快照用快照；盘上有 transcript 却不在快照里的（老
    /// 会话，早于快照）从对话里的 Task 调用推，推出来的当场落盘 —— 和
    /// [`Self::restore_baselines`] 同一个路子。
    pub(super) async fn restore_tasks(&self, archived: &[Message], live: &[Message]) {
        if self.persist.is_none() {
            return;
        }
        let mut views = self.tasks.load_index().await;
        let on_disk: Vec<riot_store::ScannedTranscript> = self
            .tasks
            .scan_transcripts()
            .into_iter()
            .filter(|s| !views.iter().any(|v| v.id.as_str() == s.meta.id.as_str()))
            .collect();
        let rebuilt = !on_disk.is_empty();
        if rebuilt {
            let mut all = Vec::with_capacity(archived.len() + live.len());
            all.extend_from_slice(archived);
            all.extend_from_slice(live);
            views.extend(crate::tasks::reconstruct_views(&all, &on_disk));
        }
        if views.is_empty() {
            return;
        }
        self.tasks.restore(views, rebuilt);
    }

    /// 重启后把改动基线装回内存。有 sidecar 用 sidecar；老会话没有就
    /// 从对话里的 Read / Write / Edit 推。推出来的当场落盘，下次不用再走。
    pub(super) fn restore_baselines(&self, archived: &[Message], live: &[Message]) {
        let Some(path) = self.baselines_path() else {
            return;
        };
        let loaded = crate::changes::load_baselines(&path);
        if !loaded.is_empty() {
            for (p, b) in loaded {
                self.file_state.note_baseline(p, b);
            }
            return;
        }
        if archived.is_empty() && live.is_empty() {
            return;
        }
        let mut all = Vec::with_capacity(archived.len() + live.len());
        all.extend_from_slice(archived);
        all.extend_from_slice(live);
        let recovered = crate::changes::reconstruct_baselines(&self.cwd, &all);
        if recovered.is_empty() {
            return;
        }
        for (p, b) in recovered {
            self.file_state.note_baseline(p, b);
        }
        if let Err(e) = crate::changes::save_baselines(&path, &self.file_state.baselines()) {
            tracing::warn!(error = %e, "恢复的基线没写上盘");
        }
    }

    /// 子 agent transcript 的落盘处：`sessions/subagents/<会话>/`。路径规则
    /// 在 store 那边只有一份（`Transcripts::subagents_of`），删会话时按同一
    /// 份删；登记表读盘也从这里读（见 [`Self::tasks_for`]）。None = 本会话
    /// 不持久化。
    pub(super) fn subagent_transcripts(&self) -> Option<Arc<riot_store::Transcripts>> {
        self.tasks.transcripts()
    }
}
