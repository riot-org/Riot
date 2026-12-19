//! 会话 transcript 的落盘与重放。
//!
//! # 形态：append-only JSONL，每会话一个文件
//!
//! 这是 Claude Code 和 Codex 各自演化后收敛到的同一个结构，两边的理由都成立：
//!
//! - **首行是 [`Record::Meta`]**（会话的不变事实），之后每行一条进入历史的
//!   消息 —— Codex rollout 的布局。文件自带身份，索引丢了也能凭它重建列表。
//! - **消息边产生边追加**，由后台任务写盘，不阻塞 agent 主循环 —— 两家都这么做。
//!   崩溃或强杀最多丢通道里还没落盘的几条，而不是整轮。
//! - **加载时坏行跳过**：JSONL 的局部损坏只吞掉那一行；换成单个大 JSON 的话，
//!   同样的损坏吞掉的是整个会话。
//!
//! `[取舍]` 不是 SQLite（尽管 ARCHITECTURE.md 早期规划这么标过）。两个成熟实现
//! 的实践都是"正文放 JSONL 文件，数据库只做索引"：文件天然 append-only、可 grep、
//! 可单独备份，没有 schema 迁移问题。以后要快速检索，在旁边补索引即可，正文格式
//! 不用动。
//!
//! `[约束]` 一个会话同一时刻只能有一个 [`SessionLog`]。两个句柄各持一个 append
//! fd 时，POSIX 只保证单次 write 不撕裂，行与行的顺序没有保证。这条由调用方的
//! 所有权结构保证（宿主的 Session 独占句柄），这里不加锁 —— 锁也只能防同进程。
//!
//! # 为什么这里直接用真实文件系统
//!
//! clippy 的禁用清单（FileSystem trait）是给内核逻辑做黄金回放用的；持久化层
//! 正是那个抽象的"真实一侧"，mock 它没有意义。测试用临时目录注入路径。

pub mod digests;
pub mod side;
mod task_index;

pub use task_index::TaskIndex;

use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};

use riot_protocol::id::SessionId;
use riot_protocol::message::{Attachment, Message, UserContent};
use riot_protocol::permission::PermissionResponse;
use riot_protocol::suspend::{SuspendState, Suspension};

/// transcript 里的一行。
///
/// `[约束]` 用 `type` 标签区分。将来加新记录类型（压缩边界、检查点）时，
/// 旧版本的加载器会把不认识的行当坏行跳过而不是整个文件读不了 ——
/// 这正是"坏行跳过"策略额外买到的向前兼容。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// 首行：会话的不变事实。
    Meta(TranscriptMeta),
    /// 一条进入历史的消息。
    Message { message: Box<Message> },
    /// 压缩边界（Codex rollout 的 Compacted 同款语义）：**活历史从这里
    /// 重新开始**。加载时丢弃它之前累积的消息 —— 边界后的第一条通常是
    /// 带总结的续接消息。边界之前的内容留在文件里可审计，只是不再进
    /// 内存和请求。
    CompactBoundary {
        /// 压缩前后的规模，诊断用。
        before_tokens: u32,
        after_tokens: u32,
        /// 压缩时原样保留的尾巴从哪条消息开始（含）。
        ///
        /// 内核压缩时会把最后一轮问答留在总结**之后**，而 transcript 是
        /// 追加的：那几条早就写在边界前面了，边界后重新追加一遍才能让
        /// 加载出来的顺序是"续接消息 → 尾巴"。加载时这段**不进归档**
        /// （否则界面上同一轮出现两遍），也不留在活历史（边界后的重放
        /// 会再补上）。`None` = 老格式 / 没留尾巴，边界前全归档。
        ///
        /// 旧版本读到这个字段会当成普通边界：尾巴既进归档又被重放，界面
        /// 上那一轮显示两遍，模型看到的历史仍然正确。向前兼容到此为止。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_from: Option<String>,
    },
    /// 重新生成：丢掉 `keep_until` 之后的历史。
    ///
    /// 加载时截断到这条消息（含）。之后继续追加的是新生成的回复。
    /// 旧加载器不认识这个类型会当坏行跳过 —— 那会把本该丢掉的回复
    /// 读回来，所以新版本必须处理它，不能靠"坏行跳过"凑合。
    Rewind { keep_until: String },
    /// 撤消最近一次 [`Self::Rewind`]：把被截掉的尾巴接回活历史。
    ///
    /// 尾巴仍在文件里（Rewind 只改加载，不删行）。加载时用栈把上次
    /// Rewind 丢掉的消息推回去。旧加载器不认识这行会当坏行跳过 ——
    /// 那会让 Redo 之后重启仍停在回退点，所以新版本必须处理它。
    Unrewind,
    /// 撤回：丢掉 `id` 这条消息**及其之后**的一切。
    ///
    /// 用户在模型开口之前按了停止，那句话回到了输入框，不该留在记录里。
    /// 和 [`Self::Rewind`] 的差别只在边界含不含自己 —— 分成两个记录而不是
    /// 复用一个，是因为被撤的可能是会话的**第一条**消息，那时没有任何
    /// "保留到这里"的锚点可用。
    Withdraw { id: String },
    /// 上下文编辑：把 `id` 这条消息的文本段替换成 `text`。
    ///
    /// 加载时经 `Message::edit_text` 重放 —— 和内核编辑当刻的内存操作是
    /// 同一个函数，重启后的历史必须和编辑时看到的一字不差。
    /// `images` 有值时再走 `edit_user_images`（`None` = 老记录，图片不动）。
    /// `created_at_ms` 有值 = 重发，换上这次发送的时刻；`None` = 只改字，
    /// 时间不动（保存原文 / 老记录）。
    /// 旧加载器不认识这行会当坏行跳过，代价是编辑丢失（原文回来），
    /// 不会读出损坏的历史。
    Edit {
        id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        images: Option<Vec<EditedImage>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at_ms: Option<u64>,
    },
    /// 上下文删除：整条移除 `id` 这条消息。
    ///
    /// 删除按"轮"成对做（提问连同它引出的全部回应），轮边界由**内核**
    /// 判定（`Message::is_user_prompt`），这里每条记录只负责移除一条
    /// 消息 —— 内核把一轮拆成 N 条 Delete 逐条落盘。边界逻辑不进 store：
    /// 记录写下的是"删了哪些"这个**结果**，重放不需要再判定一遍；
    /// 判定逻辑将来变了，旧记录的重放结果也不会跟着漂移。
    Delete { id: String },
    /// 回合停在等用户决定（见 `riot_protocol::suspend`）。
    ///
    /// 不另记"续跑完了"：续跑那一轮写出的 tool_result 本身就说明挂起已经
    /// 结束。加载时只认最后一条，且只在那些 tool_use 还在活历史里、又都
    /// 没有结果时才还原 —— 回滚、编辑、停止都会让它自然作废。
    /// 旧加载器不认识这行会当坏行跳过：卡片丢了，悬空的 tool_use 由内核
    /// 的历史自愈补上，会话照样能用。
    Suspend { suspension: Box<Suspension> },
    /// 挂起期间收到的一条答案。重启后补答剩下的，不用把已答的再答一遍。
    SuspendAnswer {
        request_id: String,
        response: PermissionResponse,
    },
    /// 这个会话是从别的会话分叉出来的（见 [`Transcripts::write_fork`]）。
    /// 紧跟在 Meta 后面，只出现一次。
    ///
    /// 不放进 [`TranscriptMeta`]：那是会话的身份，到处都在构造；血缘只有
    /// 分叉这一处写、水合和索引重建两处读。旧加载器不认识这行会当坏行
    /// 跳过，丢的只是"从哪来"，对话本身完整。
    ForkOrigin(ForkOrigin),
}

/// 分叉的来源：哪个会话、到哪条消息为止。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkOrigin {
    pub session: SessionId,
    /// 分叉点：新会话历史的最后一条消息（原会话里那一轮的结尾）。
    pub message: String,
    /// 新会话在自己的 worktree 里（见 [`riot_protocol::ForkWorktree`]）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<riot_protocol::ForkWorktree>,
}

/// transcript 里记下的一张用户附图。`text` 有值 = 当时是视觉兼容的转述图。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditedImage {
    pub media_type: String,
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl EditedImage {
    pub fn from_attachment(a: &Attachment) -> Option<Self> {
        match a {
            Attachment::Image { media_type, data } => Some(Self {
                media_type: media_type.clone(),
                data: data.clone(),
                text: None,
            }),
            Attachment::DescribedImage {
                media_type,
                data,
                text,
            } => Some(Self {
                media_type: media_type.clone(),
                data: data.clone(),
                text: Some(text.clone()),
            }),
            _ => None,
        }
    }

    fn into_attachment(self) -> Attachment {
        match self.text {
            Some(text) => Attachment::DescribedImage {
                media_type: self.media_type,
                data: self.data,
                text,
            },
            None => Attachment::Image {
                media_type: self.media_type,
                data: self.data,
            },
        }
    }
}

/// 一条用户消息此刻的附图，按编辑落盘的形状。
pub fn edited_images_of(msg: &Message) -> Vec<EditedImage> {
    match msg {
        Message::User { content, .. } => content
            .iter()
            .filter_map(|c| match c {
                UserContent::Attachment(a) => EditedImage::from_attachment(a),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 会话的不变事实，写在 transcript 首行。
///
/// 索引（宿主的 index.json）损坏时靠它重建会话列表 —— **transcript 是事实
/// 来源，索引只是缓存**（Codex 的 SQLite index + reconcile 同一哲学）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptMeta {
    pub id: SessionId,
    /// 会话绑定的项目根（创建时已规范化）。
    pub root: PathBuf,
    /// 创建时刻（Unix 毫秒）。由调用方传入 —— store 自己不碰时钟，
    /// 测试才能给出确定的值。
    pub created_at_ms: u64,
}

/// 一次读盘的拆分结果：模型看 `live`，界面看 `archived` + 分割线 + `live`。
#[derive(Debug, Clone, Default)]
pub struct LoadedTranscript {
    pub meta: Option<TranscriptMeta>,
    /// 最后一条压缩边界之后的活历史。
    pub live: Vec<Message>,
    /// 边界之前的消息。文件里还在，只是不再进模型上下文。
    pub archived: Vec<Message>,
    /// 还在等用户决定的挂起（见 [`Record::Suspend`]）。
    pub suspended: Option<SuspendState>,
    /// 分叉来源（见 [`Record::ForkOrigin`]）。不是分叉出来的会话为 None。
    pub forked_from: Option<ForkOrigin>,
}

/// 挂起记录还作不作数：它的调用都还在活历史里，而且一个结果都没有。
/// 续跑写了结果、停止补了结果、回滚截掉了那条 assistant 消息，都让它作废。
fn suspension_is_open(st: &SuspendState, live: &[Message]) -> bool {
    let Some(s) = &st.suspension else {
        return false;
    };
    let ids = s.tool_use_ids();
    let uses: std::collections::HashSet<_> = live.iter().flat_map(|m| m.tool_use_ids()).collect();
    let results: std::collections::HashSet<_> =
        live.iter().flat_map(|m| m.tool_result_ids()).collect();
    !ids.is_empty()
        && ids.iter().all(|id| uses.contains(id))
        && !ids.iter().any(|id| results.contains(id))
}

/// 扫描一个 transcript 得到的摘要。索引重建用。
#[derive(Debug, Clone)]
pub struct ScannedTranscript {
    pub meta: TranscriptMeta,
    /// 第一条用户消息的文本。标题重建用；没说过话就是 None。
    pub first_prompt: Option<String>,
    /// 分叉来源（见 [`Record::ForkOrigin`]）。索引重建后侧栏照样认得出分叉。
    pub forked_from: Option<ForkOrigin>,
}

/// 一个目录下所有会话的 transcript。
pub struct Transcripts {
    dir: PathBuf,
}

impl Transcripts {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 一个会话的 transcript 文件路径。公开给摘录对账比 mtime 用。
    pub fn path_of(&self, id: &SessionId) -> PathBuf {
        // id 是 nanoid（URL-safe 字符集），直接当文件名是安全的。
        self.dir.join(format!("{}.jsonl", id.as_str()))
    }

    /// 拿到一个会话的追加句柄。
    ///
    /// 此刻**不创建文件**，首次真正追加时才建（Claude Code 的做法）：
    /// 否则每个"点了 + 又没说话"的会话都在磁盘上留一个只有元数据的空壳。
    pub fn open(&self, meta: TranscriptMeta) -> SessionLog {
        SessionLog {
            path: self.path_of(&meta.id),
            meta,
            tx: OnceLock::new(),
        }
    }

    /// 读回一个会话的全部消息。文件不存在 = 还没说过话，不是错误。
    ///
    /// `[约束]` 坏行跳过，不让单行损坏吞掉整个会话。最常见的坏行是崩溃时
    /// 写了一半的最后一行 —— 跳过它等于恢复到最后一条完整消息，正是想要
    /// 的语义。跳过要留日志：静默丢历史和静默丢配置一样，是最难排查的
    /// 一类"我的东西没了"。
    pub async fn load(&self, id: &SessionId) -> (Option<TranscriptMeta>, Vec<Message>) {
        let parts = self.load_parts(id).await;
        (parts.meta, parts.live)
    }

    /// 一次读盘拆出活历史和压缩前的归档。
    ///
    /// 模型只看 `live`（边界之后）。界面要画完整对话流，归档还在文件里，
    /// 丢掉的话用户切回会话只能看到一条"已压缩"，以为聊天记录没了。
    pub async fn load_parts(&self, id: &SessionId) -> LoadedTranscript {
        let empty = LoadedTranscript {
            meta: None,
            live: Vec::new(),
            archived: Vec::new(),
            suspended: None,
            forked_from: None,
        };
        let path = self.path_of(id);
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return empty,
            Err(e) => {
                tracing::error!(error = %e, path = %path.display(), "transcript 读不出来，本次按空历史处理");
                return empty;
            }
        };

        let mut meta = None;
        let mut live = Vec::new();
        let mut archived = Vec::new();
        let mut rewind_stack = Vec::new();
        let mut suspended: Option<SuspendState> = None;
        let mut forked_from = None;
        let mut skipped = 0usize;
        for (i, line) in bytes.split(|&b| b == b'\n').enumerate() {
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<Record>(line) {
                // 只认第一个 Meta。正常文件只有首行一个；损坏后修复的文件
                // 理论上可能出现第二个，后到的不能顶掉会话的真实身份。
                Ok(Record::Meta(m)) => {
                    if meta.is_none() {
                        meta = Some(m);
                    }
                }
                Ok(Record::Message { message }) => live.push(*message),
                Ok(Record::CompactBoundary { keep_from, .. }) => {
                    apply_boundary(&mut live, &mut archived, keep_from.as_deref());
                }
                Ok(Record::Rewind { keep_until }) => {
                    apply_rewind(&mut live, &mut archived, &keep_until, &mut rewind_stack);
                }
                Ok(Record::Unrewind) => {
                    apply_unrewind(&mut live, &mut archived, &mut rewind_stack);
                }
                Ok(Record::Withdraw { id }) => {
                    apply_withdraw(&mut live, &mut archived, &id);
                }
                Ok(Record::Edit {
                    id,
                    text,
                    images,
                    created_at_ms,
                }) => {
                    apply_edit(
                        &mut live,
                        &mut archived,
                        &id,
                        &text,
                        images.as_deref(),
                        created_at_ms,
                    );
                }
                Ok(Record::Delete { id }) => {
                    apply_delete(&mut live, &mut archived, &id);
                }
                Ok(Record::Suspend { suspension }) => {
                    suspended = Some(SuspendState::new(*suspension));
                }
                Ok(Record::SuspendAnswer {
                    request_id,
                    response,
                }) => {
                    if let Some(st) = suspended.as_mut().filter(|st| st.awaits(&request_id)) {
                        st.answers.insert(request_id, response);
                    }
                }
                Ok(Record::ForkOrigin(o)) => {
                    if forked_from.is_none() {
                        forked_from = Some(o);
                    }
                }
                Err(e) => {
                    skipped += 1;
                    tracing::debug!(line = i + 1, error = %e, "transcript 有读不懂的行");
                }
            }
        }
        if skipped > 0 {
            tracing::warn!(
                path = %path.display(),
                skipped,
                "transcript 里有 {skipped} 行读不懂，已跳过（多半是上次崩溃留下的半行）"
            );
        }
        let suspended = suspended.filter(|st| suspension_is_open(st, &live));
        LoadedTranscript {
            meta,
            live,
            archived,
            suspended,
            forked_from,
        }
    }

    /// 写一份分叉出来的 transcript：Meta、来源、`archived`、（有归档时）
    /// 一条压缩边界、`live`。
    ///
    /// 写的是**加载结果**，不是原文件的逐行副本：Rewind / Edit / Delete 都已经
    /// 应用好，新文件里没有要重放的编辑记录，加载出来和传进来的逐条相同。
    /// 多次压缩合成一条边界 —— [`Self::load_parts`] 本来就把归档并成一份。
    ///
    /// `rewrite` = 把每行序列化结果里的 `from` 换成 `to`（按 JSON 转义后的
    /// 形式匹配）。给工件路径用：消息里引用的是原会话的工件目录。
    ///
    /// 先写临时文件再改名，目标已存在就报 `AlreadyExists` —— 分叉绝不能
    /// 盖掉一个会话。
    // 豁免理由：持久化层就是 FileSystem 抽象的真实一侧（见模块文档）。
    #[allow(clippy::disallowed_methods)]
    pub async fn write_fork(
        &self,
        meta: &TranscriptMeta,
        origin: &ForkOrigin,
        archived: &[Message],
        live: &[Message],
        rewrite: Option<(&str, &str)>,
    ) -> std::io::Result<()> {
        let path = self.path_of(&meta.id);
        if tokio::fs::try_exists(&path).await? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} 已存在", path.display()),
            ));
        }
        let rewrite = match rewrite {
            Some((from, to)) => Some((json_escaped(from)?, json_escaped(to)?)),
            None => None,
        };
        let mut records = Vec::with_capacity(archived.len() + live.len() + 3);
        records.push(Record::Meta(meta.clone()));
        records.push(Record::ForkOrigin(origin.clone()));
        let message = |m: &Message| Record::Message {
            message: Box::new(m.clone()),
        };
        records.extend(archived.iter().map(message));
        if !archived.is_empty() {
            // token 数只是诊断，原会话最后一次压缩的数加载结果里没有。
            records.push(Record::CompactBoundary {
                before_tokens: 0,
                after_tokens: 0,
                keep_from: None,
            });
        }
        records.extend(live.iter().map(message));

        let mut out = String::new();
        for r in &records {
            let line = serde_json::to_string(r).map_err(std::io::Error::other)?;
            match &rewrite {
                Some((from, to)) => out.push_str(&line.replace(from.as_str(), to)),
                None => out.push_str(&line),
            }
            out.push('\n');
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        let tmp = path.with_extension("jsonl.tmp");
        tokio::fs::write(&tmp, out).await?;
        tokio::fs::rename(&tmp, &path).await
    }

    /// 扫描目录里所有 transcript 的首行元数据和第一句用户输入。
    ///
    /// 索引丢失/损坏时重建列表靠它。每个文件只读到第一条消息为止，
    /// 不 parse 全文 —— 这条路径只在恢复场景走，但也不该为它扫几百 MB。
    pub fn scan(&self) -> Vec<ScannedTranscript> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            match scan_one(&path) {
                Some(s) => out.push(s),
                // 首行都读不出来的文件没法安全恢复（不知道 root），跳过但
                // 保留文件 —— 删数据的决定永远留给用户。
                None => {
                    tracing::warn!(path = %path.display(), "transcript 首行不是元数据，无法恢复这个会话")
                }
            }
        }
        out
    }

    /// 删掉一个会话的 transcript。不存在不是错误 —— 和 delete_session 的
    /// 幂等语义对齐。
    ///
    /// `[约束]` 调用前必须先 [`SessionLog::shutdown`]。Windows 上删除还被
    /// 打开的文件会失败。
    pub async fn remove(&self, id: &SessionId) -> std::io::Result<()> {
        match tokio::fs::remove_file(self.path_of(id)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// 所有会话的子 agent transcript 都在这个目录下，一个会话一个子目录
    /// （以会话 id 命名），见 [`Self::subagents_of`]。
    ///
    /// 放在主目录**下面一层**而不是混在一起：[`Self::scan`] 只扫主目录里的
    /// `.jsonl`，混进去的子 agent 记录会在索引重建时被当成会话捞回来。
    ///
    /// `[约束]` 推导规则只能有这一份。内核按它开子 agent 的日志、删会话时
    /// 按它删目录、宿主启动时按它收孤儿 —— 各写各的话，改一处就会留下
    /// 一地删不掉的目录，而每个是几百 KB 到几 MB 的工具输出。
    pub fn subagents_dir(&self) -> PathBuf {
        self.dir.join("subagents")
    }

    /// 一个会话的子 agent transcript 目录。里面每个 `.jsonl` 是一个子 agent，
    /// 外加一份登记表快照（见 [`Self::task_index`]）。
    pub fn subagents_of(&self, id: &SessionId) -> Transcripts {
        Transcripts::new(self.subagents_dir().join(id.as_str()))
    }

    /// 这个目录下的子 agent 登记表快照（`tasks.json`，见 [`TaskIndex`]）。
    /// 只对 [`Self::subagents_of`] 返回的目录有意义。
    pub fn task_index(&self) -> TaskIndex {
        TaskIndex::new(&self.dir)
    }

    /// 删掉一个会话的全部子 agent transcript。不存在不是错误。
    ///
    /// 这一步以前是漏的：子 agent 的日志由 [`Self::subagents_of`] 单独落盘，
    /// 而 [`Self::remove`] 只删主 transcript 那一个文件 —— 于是删掉的会话在
    /// `subagents/` 下留一个永远没人认领的目录，一次侦察子 agent 的历史动辄
    /// 几百 KB，多任务模式一个会话能开十几个。它刻意躲开了索引重建（见
    /// [`Self::subagents_dir`]），所以用户从界面上完全看不到这笔泄漏。
    ///
    /// `[约束]` 要在子 agent 都停下之后调。正在跑的子 agent 还握着它的日志
    /// 句柄，Windows 上删不掉打开着的文件 —— 删不掉只告警，残留的那份由
    /// 宿主下次启动的孤儿清理收。
    pub async fn remove_subagents(&self, id: &SessionId) -> std::io::Result<()> {
        match tokio::fs::remove_dir_all(self.subagents_of(id).dir()).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// 加载时应用一条 rewind：先在活历史里找，找不到再看归档。
/// 找不到就不动（文件坏了也不该把整份历史扔掉）。
/// 压缩边界：活历史从这里重新开始，归档留下给界面画分割线上面的记录。
///
/// 带 `keep_from` 时，那条（含）之后的尾巴既不进归档也不留在活历史 ——
/// 内核在边界之后会把它们重新追加一遍。找不到那条 id（transcript 损坏、
/// 或尾巴恰好被更早的记录删了）就按普通边界处理：宁可界面上多显示一轮，
/// 不能让加载到的活历史缺一截。
fn apply_boundary(live: &mut Vec<Message>, archived: &mut Vec<Message>, keep_from: Option<&str>) {
    let tail_at = keep_from.and_then(|id| live.iter().position(|m| m.id().as_str() == id));
    match tail_at {
        Some(i) => {
            live.truncate(i);
            archived.append(live);
        }
        None => archived.append(live),
    }
}

/// 一次 Rewind 从活历史 / 归档里摘掉的尾巴。Unrewind 按栈把它接回去。
struct RewindCut {
    live_tail: Vec<Message>,
    archived_tail: Vec<Message>,
    /// 锚点在归档里：当时把整份活历史一起摘掉了。
    cleared_live: bool,
}

fn apply_rewind(
    live: &mut Vec<Message>,
    archived: &mut Vec<Message>,
    keep_until: &str,
    stack: &mut Vec<RewindCut>,
) {
    if let Some(i) = live.iter().position(|m| m.id().as_str() == keep_until) {
        stack.push(RewindCut {
            live_tail: live.split_off(i + 1),
            archived_tail: Vec::new(),
            cleared_live: false,
        });
        return;
    }
    if let Some(i) = archived.iter().position(|m| m.id().as_str() == keep_until) {
        stack.push(RewindCut {
            live_tail: std::mem::take(live),
            archived_tail: archived.split_off(i + 1),
            cleared_live: true,
        });
    }
}

fn apply_unrewind(
    live: &mut Vec<Message>,
    archived: &mut Vec<Message>,
    stack: &mut Vec<RewindCut>,
) {
    let Some(cut) = stack.pop() else { return };
    if cut.cleared_live {
        archived.extend(cut.archived_tail);
        *live = cut.live_tail;
    } else {
        live.extend(cut.live_tail);
    }
}

/// 加载时应用一条撤回：连这条消息一起丢掉。找不到就不动。
fn apply_withdraw(live: &mut Vec<Message>, archived: &mut Vec<Message>, id: &str) {
    if let Some(i) = live.iter().position(|m| m.id().as_str() == id) {
        live.truncate(i);
        return;
    }
    if let Some(i) = archived.iter().position(|m| m.id().as_str() == id) {
        archived.truncate(i);
        live.clear();
    }
}

/// 加载时应用一条上下文编辑。写入时消息一定在活历史里（内核只允许编辑
/// 活历史），归档那边是防御：坏行跳过后顺序可能错乱，找得到就照改。
/// 找不到就不动（文件坏了也不该把整份历史扔掉）。
fn apply_edit(
    live: &mut [Message],
    archived: &mut [Message],
    id: &str,
    text: &str,
    images: Option<&[EditedImage]>,
    created_at_ms: Option<u64>,
) {
    for list in [live, archived] {
        if let Some(m) = list.iter_mut().find(|m| m.id().as_str() == id) {
            m.edit_text(text);
            if let Some(images) = images {
                m.edit_user_images(
                    images
                        .iter()
                        .cloned()
                        .map(EditedImage::into_attachment)
                        .collect(),
                );
            }
            if let Some(at) = created_at_ms {
                m.restamp(at);
            }
            return;
        }
    }
}

/// 加载时应用一条上下文删除：整条移除。找不到就不动。
fn apply_delete(live: &mut Vec<Message>, archived: &mut Vec<Message>, id: &str) {
    for list in [live, archived] {
        if let Some(i) = list.iter().position(|m| m.id().as_str() == id) {
            list.remove(i);
            return;
        }
    }
}

/// 一段文本在 JSON 字符串里的样子（不带两边引号）。Windows 路径的反斜杠
/// 序列化后是双写的，拿原文去匹配序列化结果会落空。
fn json_escaped(s: &str) -> std::io::Result<String> {
    let quoted = serde_json::to_string(s).map_err(std::io::Error::other)?;
    Ok(quoted[1..quoted.len() - 1].to_owned())
}

fn scan_one(path: &Path) -> Option<ScannedTranscript> {
    let f = std::fs::File::open(path).ok()?;
    let mut lines = std::io::BufReader::new(f).lines();

    let first = lines.next()?.ok()?;
    let Ok(Record::Meta(meta)) = serde_json::from_str::<Record>(&first) else {
        return None;
    };

    // 找第一条消息。正常情况它就是第二行（历史总以用户消息开头）；
    // 上限兜住"前面塞了一堆坏行"的病态文件，别在重建路径上读到天荒地老。
    let mut first_prompt = None;
    let mut forked_from = None;
    for line in lines.take(50) {
        let Ok(line) = line else { break };
        let record = serde_json::from_str::<Record>(&line);
        if let Ok(Record::ForkOrigin(o)) = record {
            forked_from = Some(o);
            continue;
        }
        if let Ok(Record::Message { message }) = record {
            if let Message::User { content, .. } = message.as_ref() {
                first_prompt = content.iter().find_map(|c| match c {
                    UserContent::Text { text } => {
                        let t = text.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    }
                    _ => None,
                });
            }
            break;
        }
    }
    Some(ScannedTranscript {
        meta,
        first_prompt,
        forked_from,
    })
}

enum Cmd {
    Append(Box<Message>),
    /// 压缩边界。
    Boundary {
        before_tokens: u32,
        after_tokens: u32,
        keep_from: Option<String>,
    },
    /// 重新生成：截断到这条消息。
    Rewind {
        keep_until: String,
    },
    /// 撤消最近一次截断。
    Unrewind,
    /// 撤回：连这条消息一起丢掉。
    Withdraw {
        id: String,
    },
    /// 上下文编辑：替换这条消息的文本段，可选同时换图、换时刻。
    Edit {
        id: String,
        text: String,
        images: Option<Vec<EditedImage>>,
        created_at_ms: Option<u64>,
    },
    /// 上下文删除：抹掉这条消息的可见内容。
    Delete {
        id: String,
    },
    Suspend(Box<Suspension>),
    SuspendAnswer {
        request_id: String,
        response: PermissionResponse,
    },
    /// 等所有已提交的追加真正写进文件。
    Flush(oneshot::Sender<()>),
    /// 写完手上的、关掉文件句柄、此后 append 静默丢弃。
    Shutdown(oneshot::Sender<()>),
}

/// 一个会话的追加句柄。
///
/// 写盘在后台任务里（Codex `RolloutWriterTask` 的形状）：`append` 只是往
/// 通道里放一条命令，agent 主循环不等磁盘。任务惰性启动 —— 恢复会话表
/// 发生在 tokio runtime 起来之前，那时只造句柄不 spawn。
pub struct SessionLog {
    path: PathBuf,
    meta: TranscriptMeta,
    tx: OnceLock<mpsc::UnboundedSender<Cmd>>,
}

impl SessionLog {
    /// 打开这个句柄时给的元数据。注意对**已存在**的文件它不一定等于首行
    /// 里的那份（恢复会话时调用方并不知道原始创建时刻）—— 要准确的值
    /// 读 [`Transcripts::load_parts`] 返回的 meta。
    pub fn meta(&self) -> &TranscriptMeta {
        &self.meta
    }

    fn sender(&self) -> &mpsc::UnboundedSender<Cmd> {
        self.tx.get_or_init(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(write_loop(self.path.clone(), self.meta.clone(), rx));
            tx
        })
    }

    /// 追加一条消息。立刻返回，真正的写盘在后台。
    ///
    /// `[约束]` 写失败只告警不上抛。持久化故障不该打断正在跑的轮次 ——
    /// 代价是这之后的历史重启找不回，但日志里有痕迹，而对话此刻还活着。
    pub fn append(&self, m: &Message) {
        if self
            .sender()
            .send(Cmd::Append(Box::new(m.clone())))
            .is_err()
        {
            // shutdown 之后还有消息到达：会话正在被删除，丢弃是正确行为。
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃一条追加");
        }
    }

    /// 追加一条压缩边界：告诉未来的加载者"活历史从下一条消息重新开始"。
    ///
    /// 必须在续接消息 `append` **之前**调用 —— 顺序反了的话，重启加载
    /// 会把续接消息也一起丢掉，会话醒来就是一片空白。
    ///
    /// `keep_from` 是原样保留的尾巴的首条 id（见 [`Record::CompactBoundary`]）。
    /// 给了它，调用方要在续接消息之后把尾巴逐条重新 `append` —— 边界记录
    /// 只负责让加载器把旧的那份从归档里摘掉。
    pub fn append_boundary(&self, before_tokens: u32, after_tokens: u32, keep_from: Option<&str>) {
        let tx = self.sender();
        if tx
            .send(Cmd::Boundary {
                before_tokens,
                after_tokens,
                keep_from: keep_from.map(str::to_owned),
            })
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃压缩边界");
        }
    }

    /// 记下一次重新生成的截断点。必须在内存历史已经截完之后调用。
    pub fn append_rewind(&self, keep_until: &str) {
        if self
            .sender()
            .send(Cmd::Rewind {
                keep_until: keep_until.to_owned(),
            })
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃截断记录");
        }
    }

    /// 记下一次 Redo：撤消最近的截断。必须在内存历史已经接回之后调用。
    pub fn append_unrewind(&self) {
        if self.sender().send(Cmd::Unrewind).is_err() {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃撤消截断记录");
        }
    }

    /// 记下一次撤回：这条消息（及其之后）不再属于这个会话。
    /// 必须在内存历史已经去掉它之后调用。
    pub fn append_withdraw(&self, id: &str) {
        if self
            .sender()
            .send(Cmd::Withdraw { id: id.to_owned() })
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃撤回记录");
        }
    }

    /// 记下一次上下文编辑。必须在内存历史已经改完之后调用。
    /// `images` = `None` 重放时只换字；`Some` 连图一起换。
    /// `created_at_ms` = `Some` 重发放上这次发送的时刻；`None` 时间不动。
    pub fn append_edit(
        &self,
        id: &str,
        text: &str,
        images: Option<Vec<EditedImage>>,
        created_at_ms: Option<u64>,
    ) {
        if self
            .sender()
            .send(Cmd::Edit {
                id: id.to_owned(),
                text: text.to_owned(),
                images,
                created_at_ms,
            })
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃编辑记录");
        }
    }

    /// 记下一次上下文删除。必须在内存历史已经删完之后调用。
    pub fn append_delete(&self, id: &str) {
        if self
            .sender()
            .send(Cmd::Delete { id: id.to_owned() })
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃删除记录");
        }
    }

    /// 记下一次挂起。必须在那条 assistant 消息 `append` 之后调用。
    pub fn append_suspend(&self, suspension: &Suspension) {
        if self
            .sender()
            .send(Cmd::Suspend(Box::new(suspension.clone())))
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃挂起记录");
        }
    }

    /// 记下挂起期间收到的一条答案。
    pub fn append_suspend_answer(&self, request_id: &str, response: &PermissionResponse) {
        if self
            .sender()
            .send(Cmd::SuspendAnswer {
                request_id: request_id.to_owned(),
                response: response.clone(),
            })
            .is_err()
        {
            tracing::debug!(path = %self.path.display(), "写入任务已关闭，丢弃挂起答案");
        }
    }

    /// 等所有已提交的追加落盘。退出钩子用；从没写过东西时是空操作。
    pub async fn flush(&self) {
        self.ack(Cmd::Flush).await;
    }

    /// 落盘并关闭文件句柄。删除会话前必须调用（Windows 删不掉开着的文件）。
    pub async fn shutdown(&self) {
        self.ack(Cmd::Shutdown).await;
    }

    async fn ack(&self, make: impl FnOnce(oneshot::Sender<()>) -> Cmd) {
        // 任务都没启动过 = 一条消息都没写过，没有要等的东西。
        let Some(tx) = self.tx.get() else { return };
        let (ack_tx, ack_rx) = oneshot::channel();
        if tx.send(make(ack_tx)).is_ok() {
            // 任务崩了（不该发生）也只是收不到 ack，不能让调用方挂死。
            let _ = ack_rx.await;
        }
    }
}

async fn write_loop(path: PathBuf, meta: TranscriptMeta, mut rx: mpsc::UnboundedReceiver<Cmd>) {
    let mut file: Option<tokio::fs::File> = None;
    let mut batch: Vec<Cmd> = Vec::new();
    loop {
        batch.clear();
        // 合批：流式输出快时一次醒来写一整批，一次 write 一次 flush。
        let n = rx.recv_many(&mut batch, 256).await;
        if n == 0 {
            break; // 所有发送端没了：会话被 drop，手上没有未写的东西
        }

        let mut lines = String::new();
        let mut acks: Vec<oneshot::Sender<()>> = Vec::new();
        let mut shutdown = false;
        for cmd in batch.drain(..) {
            let record = match cmd {
                Cmd::Append(m) => Some(Record::Message { message: m }),
                Cmd::Boundary {
                    before_tokens,
                    after_tokens,
                    keep_from,
                } => Some(Record::CompactBoundary {
                    before_tokens,
                    after_tokens,
                    keep_from,
                }),
                Cmd::Rewind { keep_until } => Some(Record::Rewind { keep_until }),
                Cmd::Unrewind => Some(Record::Unrewind),
                Cmd::Withdraw { id } => Some(Record::Withdraw { id }),
                Cmd::Edit {
                    id,
                    text,
                    images,
                    created_at_ms,
                } => Some(Record::Edit {
                    id,
                    text,
                    images,
                    created_at_ms,
                }),
                Cmd::Delete { id } => Some(Record::Delete { id }),
                Cmd::Suspend(suspension) => Some(Record::Suspend { suspension }),
                Cmd::SuspendAnswer {
                    request_id,
                    response,
                } => Some(Record::SuspendAnswer {
                    request_id,
                    response,
                }),
                Cmd::Flush(ack) => {
                    acks.push(ack);
                    None
                }
                Cmd::Shutdown(ack) => {
                    acks.push(ack);
                    shutdown = true;
                    None
                }
            };
            if let Some(r) = record {
                match serde_json::to_string(&r) {
                    Ok(s) => {
                        lines.push_str(&s);
                        lines.push('\n');
                    }
                    // Record 全是可序列化的普通数据，走到这里是代码错误，
                    // 但持久化层不能 panic —— 丢这一条并留痕。
                    Err(e) => tracing::error!(error = %e, "记录序列化失败，这条不落盘"),
                }
            }
        }

        if !lines.is_empty() {
            match ensure_file(&mut file, &path, &meta).await {
                Ok(f) => {
                    if let Err(e) = f.write_all(lines.as_bytes()).await {
                        tracing::error!(error = %e, path = %path.display(), "transcript 追加失败，这批消息重启后找不回");
                    // `[约束]` write_all 之后必须 flush。
                    //
                    // tokio 的 File 只是把写排进阻塞线程池就返回 ——
                    // 字节还没交给操作系统。少了这一步，下面的 ack 就在
                    // 撒谎："已提交的追加都落盘了"其实是"都排队了"，
                    // 退出钩子等到的 ack 挡不住数据丢失，机器越忙窗口越大。
                    //
                    // 这不是 fsync：只保证交给了 OS，不保证扛断电。
                    } else if let Err(e) = f.flush().await {
                        tracing::error!(error = %e, path = %path.display(), "transcript 刷盘失败，这批消息重启后找不回");
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, path = %path.display(), "transcript 打不开，这批消息重启后找不回");
                }
            }
        }

        // ack 在写完之后发 —— flush 的语义是"到此为止的都在盘上了"。
        for ack in acks {
            let _ = ack.send(());
        }
        if shutdown {
            break; // file 随之 drop，句柄关闭，之后文件可以被安全删除
        }
    }
}

/// 打开（或创建）transcript 文件。新文件先写 Meta 首行。
async fn ensure_file<'a>(
    slot: &'a mut Option<tokio::fs::File>,
    path: &Path,
    meta: &TranscriptMeta,
) -> std::io::Result<&'a mut tokio::fs::File> {
    if slot.is_none() {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let file = match tokio::fs::OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)
            .await
        {
            Ok(mut f) => {
                let line = serde_json::to_string(&Record::Meta(meta.clone()))
                    .map_err(std::io::Error::other)?;
                f.write_all(format!("{line}\n").as_bytes()).await?;
                f
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut f = tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .await?;
                repair_tail(&mut f, path, meta).await?;
                f
            }
            Err(e) => return Err(e),
        };
        *slot = Some(file);
    }
    Ok(slot.as_mut().expect("上面刚放进去"))
}

/// 续写已有文件前的两个修复（Codex recorder 的做法）：
///
/// - 上次崩溃可能留下没有换行的半行。先补一个换行把残行隔离掉 ——
///   加载器把它当坏行跳过；不补的话新消息会粘在残行后面，**两条**一起变坏。
/// - 文件被外力清空过（长度 0）的话，Meta 首行也没了，重写一个 ——
///   否则这个会话从此再也进不了索引重建。
async fn repair_tail(
    f: &mut tokio::fs::File,
    path: &Path,
    meta: &TranscriptMeta,
) -> std::io::Result<()> {
    let len = f.metadata().await?.len();
    if len == 0 {
        let line =
            serde_json::to_string(&Record::Meta(meta.clone())).map_err(std::io::Error::other)?;
        f.write_all(format!("{line}\n").as_bytes()).await?;
        return Ok(());
    }

    // 读最后一个字节。用独立的读句柄 —— 追加句柄的游标语义在各平台不一致。
    let mut reader = tokio::fs::File::open(path).await?;
    reader.seek(std::io::SeekFrom::End(-1)).await?;
    let mut last = [0u8; 1];
    use tokio::io::AsyncReadExt as _;
    reader.read_exact(&mut last).await?;
    if last[0] != b'\n' {
        tracing::warn!(path = %path.display(), "transcript 尾部有半行（上次没退干净），已隔离");
        f.write_all(b"\n").await?;
    }
    Ok(())
}

// 豁免理由：测试直接读写临时目录里的文件来制造损坏、验证落盘结果。
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use riot_protocol::id::MessageId;
    use riot_protocol::message::MessageMeta;

    fn meta(id: &str) -> TranscriptMeta {
        TranscriptMeta {
            id: SessionId::from_raw(id),
            root: PathBuf::from("/tmp/proj"),
            created_at_ms: 1_000,
        }
    }

    fn user(id: &str, text: &str) -> Message {
        Message::User {
            id: MessageId::from_raw(id),
            content: vec![UserContent::Text { text: text.into() }],
            meta: MessageMeta::default(),
        }
    }

    fn assistant(id: &str, text: &str) -> Message {
        Message::Assistant {
            id: MessageId::from_raw(id),
            content: vec![riot_protocol::message::AssistantContent::Text { text: text.into() }],
            usage: None,
            meta: MessageMeta::default(),
        }
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("临时目录")
    }

    #[tokio::test]
    async fn 追加的消息能原样读回() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));

        log.append(&user("m1", "你好"));
        log.append(&user("m2", "第二句"));
        log.flush().await;

        let (m, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(m, Some(meta("s1")), "首行元数据要读得回来");
        assert_eq!(msgs, vec![user("m1", "你好"), user("m2", "第二句")]);
    }

    #[tokio::test]
    async fn 追加前不建文件() {
        // 每个"点了 + 又没说话"的会话都留一个空壳文件的话，
        // 目录会越积越多，索引重建也要一个个扫它们。
        let d = dir();
        let store = Transcripts::new(d.path());
        let _log = store.open(meta("s1"));
        assert!(
            !d.path().join("s1.jsonl").exists(),
            "没写过东西就不该有文件"
        );
    }

    #[tokio::test]
    async fn 没有文件时加载为空() {
        let store = Transcripts::new(dir().path());
        let (m, msgs) = store.load(&SessionId::from_raw("ghost")).await;
        assert!(m.is_none());
        assert!(msgs.is_empty(), "没说过话不是错误");
    }

    /// 子 agent 的日志落在主目录**下面一层**，索引重建扫不到它们。
    ///
    /// 混进主目录的话，每个子 agent 都会在重建时被当成一个会话捞回来 ——
    /// 用户看到的是侧栏里冒出一堆没见过的对话。
    #[tokio::test]
    async fn 子agent日志躲开索引重建() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let main = store.open(meta("s1"));
        main.append(&user("m1", "主会话"));
        main.flush().await;

        let sub = store.subagents_of(&SessionId::from_raw("s1"));
        let log = sub.open(meta("agent-a"));
        log.append(&user("m1", "子 agent"));
        log.flush().await;

        assert!(
            d.path().join("subagents/s1/agent-a.jsonl").is_file(),
            "路径形状是 subagents/<会话>/<agent>.jsonl"
        );
        let ids: Vec<String> = store
            .scan()
            .into_iter()
            .map(|s| s.meta.id.as_str().to_owned())
            .collect();
        assert_eq!(ids, vec!["s1"], "重建只该看到主会话");
    }

    /// 删会话要连子 agent 的日志一起删，而且只删它自己的。
    ///
    /// 这一步以前是漏的：`remove` 只删主 transcript 那一个文件，`subagents/`
    /// 下的目录永远没人认领。它又刻意躲开了索引重建，所以用户在界面上
    /// 看不到这笔泄漏 —— 一次侦察子 agent 的历史动辄几百 KB。
    #[tokio::test]
    async fn 删子agent日志只删自己那份且幂等() {
        let d = dir();
        let store = Transcripts::new(d.path());
        for (session, agent) in [("s1", "a"), ("s1", "b"), ("s2", "c")] {
            let log = store
                .subagents_of(&SessionId::from_raw(session))
                .open(meta(agent));
            log.append(&user("m1", "x"));
            log.flush().await;
        }

        store
            .remove_subagents(&SessionId::from_raw("s1"))
            .await
            .expect("删 s1 的");

        assert!(
            !d.path().join("subagents/s1").exists(),
            "s1 的整个目录该没了"
        );
        assert!(
            d.path().join("subagents/s2/c.jsonl").is_file(),
            "别的会话的日志不能被连累"
        );
        // 再删一次是成功，不是错误 —— 和 delete_session 的幂等语义对齐。
        store
            .remove_subagents(&SessionId::from_raw("s1"))
            .await
            .expect("目录不在了也不算错");
        store
            .remove_subagents(&SessionId::from_raw("从没有过"))
            .await
            .expect("从没开过子 agent 的会话同理");
    }

    #[tokio::test]
    async fn 截断的尾行被跳过() {
        // 崩溃时最后一行只写了一半是最常见的损坏。它只该吞掉自己，
        // 前面的完整消息一条不能少。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "完整的一条"));
        log.flush().await;

        let path = d.path().join("s1.jsonl");
        let mut raw = std::fs::read_to_string(&path).expect("读原文");
        raw.push_str(r#"{"type":"message","message":{"role":"user","id":"m2","co"#);
        std::fs::write(&path, raw).expect("写截断");

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m1", "完整的一条")]);
    }

    #[tokio::test]
    async fn 中间的坏行不影响后面的() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "前"));
        log.flush().await;

        let path = d.path().join("s1.jsonl");
        let mut raw = std::fs::read_to_string(&path).expect("读原文");
        raw.push_str("{坏行}\n");
        std::fs::write(&path, raw).expect("写坏行");

        let log = store.open(meta("s1"));
        log.append(&user("m2", "后"));
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m1", "前"), user("m2", "后")]);
    }

    #[tokio::test]
    async fn 续写截断的文件先隔离残行() {
        // 不隔离的话，新消息粘在残行后面，两条一起变坏 ——
        // 用户丢的就不只是崩溃前的半句，还有崩溃后的新对话。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "崩溃前"));
        log.flush().await;

        let path = d.path().join("s1.jsonl");
        let mut raw = std::fs::read_to_string(&path).expect("读原文");
        raw.push_str(r#"{"type":"message","mess"#); // 半行，没有换行
        std::fs::write(&path, raw).expect("写截断");

        let log = store.open(meta("s1"));
        log.append(&user("m2", "崩溃后"));
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m1", "崩溃前"), user("m2", "崩溃后")]);
    }

    #[tokio::test]
    async fn 清空过的文件续写时补回元数据首行() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "x"));
        log.flush().await;

        std::fs::write(d.path().join("s1.jsonl"), "").expect("清空");

        let log = store.open(meta("s1"));
        log.append(&user("m2", "重来"));
        log.flush().await;

        let (m, msgs) = store.load(&SessionId::from_raw("s1")).await;
        // 断言消息带上文件原文：这个用例在重负载下偶发过一次失败，没抓到
        // 现场。写失败在 store 里是"告警 + 继续"（设计如此），所以万一再
        // 偶发，唯一能定位的证据就是盘上到底写进了什么。
        let raw = std::fs::read_to_string(d.path().join("s1.jsonl")).unwrap_or_default();
        assert_eq!(
            m,
            Some(meta("s1")),
            "元数据首行要补回来，否则索引重建永远看不见它。文件原文：{raw:?}"
        );
        assert_eq!(msgs, vec![user("m2", "重来")], "文件原文：{raw:?}");
    }

    #[tokio::test]
    async fn 扫描读出元数据和第一句话() {
        let d = dir();
        let store = Transcripts::new(d.path());

        let log = store.open(meta("s1"));
        log.append(&user("m1", "  第一句  "));
        log.append(&user("m2", "第二句"));
        log.flush().await;

        let scanned = store.scan();
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].meta, meta("s1"));
        assert_eq!(
            scanned[0].first_prompt.as_deref(),
            Some("第一句"),
            "标题重建要拿到去掉空白的第一句"
        );
    }

    #[tokio::test]
    async fn 扫描跳过首行损坏的文件但不删它() {
        let d = dir();
        std::fs::write(d.path().join("bad.jsonl"), "{不是元数据}\n").expect("写坏文件");
        let store = Transcripts::new(d.path());
        assert!(store.scan().is_empty(), "首行读不出 root，没法安全恢复");
        assert!(
            d.path().join("bad.jsonl").exists(),
            "删数据的决定要留给用户"
        );
    }

    #[tokio::test]
    async fn 删除是幂等的() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "x"));
        log.shutdown().await;

        store
            .remove(&SessionId::from_raw("s1"))
            .await
            .expect("第一次删");
        store
            .remove(&SessionId::from_raw("s1"))
            .await
            .expect("再删一次不是错误");
        assert!(!d.path().join("s1.jsonl").exists());
    }

    #[tokio::test]
    async fn 关闭后追加静默丢弃不恐慌() {
        // 删除会话和收尾的轮次是并发的：轮子最后几条消息可能在 shutdown
        // 之后到达。它们该被丢弃（会话都要删了），但绝不能 panic。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "x"));
        log.shutdown().await;
        log.append(&user("m2", "迟到的"));
        log.flush().await; // 也不能挂死

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m1", "x")]);
    }

    #[tokio::test]
    async fn 压缩边界之后活历史重新开始() {
        // 边界前的消息已被总结吞并。一起加载的话，总结 + 原文双份内容
        // 会把上下文撑得比压缩前还大 —— 压缩等于白做。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "压缩前的旧话"));
        log.append(&user("m2", "也被总结吞掉"));
        log.append_boundary(10_000, 800, None);
        log.append(&user("m3", "带总结的续接消息"));
        log.append(&user("m4", "压缩后的新对话"));
        log.flush().await;

        let (m, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(m, Some(meta("s1")), "元数据不受边界影响");
        assert_eq!(
            msgs,
            vec![user("m3", "带总结的续接消息"), user("m4", "压缩后的新对话")],
            "边界之前的消息不进活历史（文件里仍在，可审计）"
        );

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(
            parts.archived,
            vec![user("m1", "压缩前的旧话"), user("m2", "也被总结吞掉")],
            "界面要能画出压缩前的记录"
        );
        assert_eq!(parts.live, msgs);

        // 原文还在盘上 —— 边界丢的是加载，不是数据
        let raw = std::fs::read_to_string(d.path().join("s1.jsonl")).expect("读原文");
        assert!(raw.contains("压缩前的旧话"), "旧消息留在文件里可审计");
        assert!(raw.contains("compact_boundary"), "边界记录本身要落盘");
    }

    #[tokio::test]
    async fn 重新生成截断点之后的消息不再进活历史() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "第一句"));
        log.append(&assistant("a1", "旧答"));
        log.append(&user("m2", "第二句"));
        log.append(&assistant("a2", "要丢掉的"));
        log.append_rewind("m2");
        log.append(&assistant("a3", "新答"));
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(
            parts.live,
            vec![
                user("m1", "第一句"),
                assistant("a1", "旧答"),
                user("m2", "第二句"),
                assistant("a3", "新答"),
            ],
            "截断点之后、新追加之前的那条助手消息不该再出现"
        );
        assert!(parts.archived.is_empty());
    }

    #[tokio::test]
    async fn 撤消截断把丢掉的尾巴接回() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "第一句"));
        log.append(&assistant("a1", "旧答"));
        log.append(&user("m2", "第二句"));
        log.append(&assistant("a2", "要丢掉再接回的"));
        log.append_rewind("m2");
        log.append_unrewind();
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(
            parts.live,
            vec![
                user("m1", "第一句"),
                assistant("a1", "旧答"),
                user("m2", "第二句"),
                assistant("a2", "要丢掉再接回的"),
            ],
            "Unrewind 应把 Rewind 丢掉的助手回复接回来"
        );
        assert!(parts.archived.is_empty());
    }

    #[tokio::test]
    async fn 撤消之后再截断只留下最后一次() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "一"));
        log.append(&assistant("a1", "答一"));
        log.append(&user("m2", "二"));
        log.append(&assistant("a2", "答二"));
        log.append_rewind("m1");
        log.append_unrewind();
        log.append_rewind("m1");
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(
            parts.live,
            vec![user("m1", "一")],
            "最后一次 Rewind 之后没有 Unrewind，尾巴不该回来"
        );
    }

    #[tokio::test]
    async fn 重新生成可以截回压缩边界之前() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "压缩前"));
        log.append(&assistant("a1", "旧答"));
        log.append_boundary(1000, 100, None);
        log.append(&user("m2", "压缩后"));
        log.append(&assistant("a2", "新答"));
        log.append_rewind("m1");
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(parts.archived, vec![user("m1", "压缩前")]);
        assert!(parts.live.is_empty(), "截回归档之后活历史应清空");
    }

    /// 带尾巴的压缩：边界前的最后一轮原样留在总结之后。
    ///
    /// `[约束]` 尾巴在文件里出现两次（边界前的原件、边界后的重放），加载
    /// 结果里只能有一份，而且在续接消息**之后**。归档里多一份 → 界面同一
    /// 轮显示两遍；活历史里少一份 → 模型丢了刚刚那一轮。
    #[tokio::test]
    async fn 压缩边界保留尾巴时尾巴只出现一次且在总结之后() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "很早的话"));
        log.append(&assistant("a1", "很早的答"));
        log.append(&user("m2", "最后一问"));
        log.append(&assistant("a2", "最后一答"));
        log.append_boundary(10_000, 800, Some("m2"));
        log.append(&user("c1", "续接消息"));
        log.append(&user("m2", "最后一问"));
        log.append(&assistant("a2", "最后一答"));
        log.append(&user("m3", "压缩后的新话"));
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(
            parts.archived,
            vec![user("m1", "很早的话"), assistant("a1", "很早的答")],
            "尾巴不进归档"
        );
        assert_eq!(
            parts.live,
            vec![
                user("c1", "续接消息"),
                user("m2", "最后一问"),
                assistant("a2", "最后一答"),
                user("m3", "压缩后的新话"),
            ],
            "活历史 = 续接 → 尾巴 → 新话"
        );
    }

    /// `keep_from` 指向一条不存在的消息：退成普通边界，不能让活历史缺一截。
    #[tokio::test]
    async fn 压缩边界的_keep_from_找不到时按普通边界处理() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "旧话"));
        log.append_boundary(1000, 100, Some("ghost"));
        log.append(&user("c1", "续接"));
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(parts.archived, vec![user("m1", "旧话")]);
        assert_eq!(parts.live, vec![user("c1", "续接")]);
    }

    /// 老格式的边界记录（没有 keep_from 字段）照样能读。
    #[tokio::test]
    async fn 老格式的压缩边界照样能读() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let path = d.path().join("s1.jsonl");
        let lines = [
            serde_json::to_string(&Record::Meta(meta("s1"))).unwrap(),
            serde_json::to_string(&Record::Message {
                message: Box::new(user("m1", "旧话")),
            })
            .unwrap(),
            r#"{"type":"compact_boundary","before_tokens":1000,"after_tokens":100}"#.to_owned(),
            serde_json::to_string(&Record::Message {
                message: Box::new(user("c1", "续接")),
            })
            .unwrap(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").expect("写文件");

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(parts.archived, vec![user("m1", "旧话")]);
        assert_eq!(parts.live, vec![user("c1", "续接")]);
    }

    #[tokio::test]
    async fn 撤回的消息重启后不会回来() {
        // 被撤回的是**会话的第一条**消息 —— 没有任何"保留到这里"的锚点，
        // rewind 那条路在这里是走不通的。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "发出去又后悔了"));
        log.append_withdraw("m1");
        log.append(&user("m2", "改好之后重新发的"));
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert_eq!(parts.live, vec![user("m2", "改好之后重新发的")]);
        assert!(parts.archived.is_empty());
    }

    fn tool_use_msg(id: &str, tool_id: &str) -> Message {
        Message::Assistant {
            id: riot_protocol::id::MessageId::from_raw(id),
            content: vec![riot_protocol::message::AssistantContent::ToolUse {
                id: riot_protocol::id::ToolUseId::from_raw(tool_id),
                name: "Bash".into(),
                input: serde_json::json!({ "command": "ls" }),
            }],
            usage: None,
            meta: Default::default(),
        }
    }

    fn suspension_of(tool_id: &str) -> Suspension {
        use riot_protocol::permission::{AskPreview, DecisionReason, PermissionAsk};
        use riot_protocol::suspend::{SuspendSlot, SuspendedAsk};
        let id = riot_protocol::id::ToolUseId::from_raw(tool_id);
        Suspension {
            slots: vec![SuspendSlot::Asked {
                tool_use_id: id.clone(),
                name: "Bash".into(),
                ask: Box::new(SuspendedAsk {
                    request_id: riot_protocol::id::RequestId::from_raw("r1"),
                    detail: PermissionAsk {
                        tool_use_id: id,
                        tool_name: "Bash".into(),
                        summary: riot_protocol::text::UiText::new("x"),
                        agent_label: None,
                        preview: AskPreview::Plain {
                            text: riot_protocol::text::UiText::new("x"),
                        },
                        suggestions: vec![],
                        reason: DecisionReason::UserChoice { remembered: false },
                    },
                    input: serde_json::json!({ "command": "ls" }),
                }),
            }],
            side_messages: vec![],
        }
    }

    #[tokio::test]
    async fn 挂起和已收到的答案重启后还在() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "跑一下"));
        log.append(&tool_use_msg("m2", "t1"));
        log.append_suspend(&suspension_of("t1"));
        log.append_suspend_answer("r1", &PermissionResponse::Deny { message: None });
        // 不属于这次挂起的答案不认。
        log.append_suspend_answer("r-other", &PermissionResponse::Deny { message: None });
        log.flush().await;

        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        let st = parts.suspended.expect("挂起要还原");
        assert_eq!(st.answers.len(), 1);
        assert!(st.complete());
    }

    #[tokio::test]
    async fn 调用有了结果或被截掉后挂起作废() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "跑一下"));
        log.append(&tool_use_msg("m2", "t1"));
        log.append_suspend(&suspension_of("t1"));
        log.append(&Message::User {
            id: riot_protocol::id::MessageId::from_raw("m3"),
            content: vec![UserContent::ToolResult {
                tool_use_id: riot_protocol::id::ToolUseId::from_raw("t1"),
                content: riot_protocol::message::ToolResultContent::text("续跑的结果"),
                is_error: false,
            }],
            meta: Default::default(),
        });
        log.flush().await;
        let parts = store.load_parts(&SessionId::from_raw("s1")).await;
        assert!(parts.suspended.is_none(), "续跑写了结果，挂起就结束了");

        let log = store.open(meta("s2"));
        log.append(&user("m1", "跑一下"));
        log.append(&tool_use_msg("m2", "t1"));
        log.append_suspend(&suspension_of("t1"));
        log.append_rewind("m1");
        log.flush().await;
        let parts = store.load_parts(&SessionId::from_raw("s2")).await;
        assert!(parts.suspended.is_none(), "那条 assistant 消息被截掉了");
    }

    #[tokio::test]
    async fn 从未写过时flush和shutdown是空操作() {
        let store = Transcripts::new(dir().path());
        let log = store.open(meta("s1"));
        log.flush().await;
        log.shutdown().await;
    }

    #[tokio::test]
    async fn 编辑过的消息重启后是新文本() {
        // 编辑记录是 append-only 的重放，不改原来那行 —— 原文留在文件里
        // 可审计，加载出来的必须已经是编辑后的样子。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "第一句"));
        log.append(&assistant("a1", "答错了的回复"));
        log.append_edit("a1", "改对之后的回复", None, None);
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(
            msgs,
            vec![user("m1", "第一句"), assistant("a1", "改对之后的回复")]
        );

        let raw = std::fs::read_to_string(d.path().join("s1.jsonl")).expect("读原文");
        assert!(raw.contains("答错了的回复"), "原文留在文件里可审计");
    }

    #[tokio::test]
    async fn 老格式编辑记录没有_images_字段也能读() {
        let d = dir();
        let path = d.path().join("s1.jsonl");
        let meta = serde_json::to_string(&Record::Meta(meta("s1"))).unwrap();
        let msg = serde_json::to_string(&Record::Message {
            message: Box::new(user("m1", "旧话")),
        })
        .unwrap();
        std::fs::write(
            &path,
            format!("{meta}\n{msg}\n{{\"type\":\"edit\",\"id\":\"m1\",\"text\":\"新话\"}}\n"),
        )
        .unwrap();

        let store = Transcripts::new(d.path());
        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m1", "新话")]);
    }

    #[tokio::test]
    async fn 重发编辑记录重放后换上新时刻() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        let first = Message::User {
            id: riot_protocol::id::MessageId::from_raw("m1"),
            content: vec![UserContent::Text {
                text: "旧话".into(),
            }],
            meta: MessageMeta {
                created_at_ms: Some(1_000),
                ..Default::default()
            },
        };
        log.append(&first);
        log.append_edit("m1", "新话", None, Some(9_999));
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        let Message::User { meta, .. } = &msgs[0] else {
            panic!("用户消息");
        };
        assert_eq!(meta.created_at_ms, Some(9_999));
    }

    #[tokio::test]
    async fn 编辑记录带图重放后替换附图() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        let with_image = Message::User {
            id: riot_protocol::id::MessageId::from_raw("m1"),
            content: vec![
                UserContent::Attachment(Attachment::Image {
                    media_type: "image/png".into(),
                    data: "old".into(),
                }),
                UserContent::Text {
                    text: "旧话".into(),
                },
            ],
            meta: riot_protocol::message::MessageMeta::default(),
        };
        log.append(&with_image);
        log.append_edit(
            "m1",
            "新话",
            Some(vec![EditedImage {
                media_type: "image/jpeg".into(),
                data: "new".into(),
                text: None,
            }]),
            None,
        );
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        let Message::User { content, .. } = &msgs[0] else {
            panic!("用户消息");
        };
        assert!(matches!(
            &content[0],
            UserContent::Attachment(Attachment::Image { data, .. }) if data == "new"
        ));
        assert!(matches!(&content[1], UserContent::Text { text } if text == "新话"));
    }

    #[tokio::test]
    async fn 删除的纯文本消息重启后不再出现() {
        // 与 Withdraw 的区别：只删自己这一条，后面的对话原样保留。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        log.append(&user("m1", "第一句"));
        log.append(&assistant("a1", "要删掉的回复"));
        log.append(&user("m2", "第二句"));
        log.append_delete("a1");
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m1", "第一句"), user("m2", "第二句")]);
    }

    #[tokio::test]
    async fn 成对删除的一轮逐条落记录重放后整轮消失() {
        // 内核按轮删（提问 + 工具调用 + 工具结果 + 回复），每条一个
        // Delete 记录。重放必须把整轮收干净 —— 少删一条工具消息，
        // 悬空的配对会让下一轮请求 400。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("s1"));
        let with_tool = Message::Assistant {
            id: MessageId::from_raw("a1"),
            content: vec![riot_protocol::message::AssistantContent::ToolUse {
                id: riot_protocol::id::ToolUseId::from_raw("t1"),
                name: "Read".into(),
                input: serde_json::json!({}),
            }],
            usage: None,
            meta: MessageMeta::default(),
        };
        log.append(&user("m1", "读一下"));
        log.append(&with_tool);
        log.append(&user("r1", "结果"));
        log.append(&assistant("a2", "读完了"));
        log.append(&user("m2", "下一轮"));
        for id in ["m1", "a1", "r1", "a2"] {
            log.append_delete(id);
        }
        log.flush().await;

        let (_, msgs) = store.load(&SessionId::from_raw("s1")).await;
        assert_eq!(msgs, vec![user("m2", "下一轮")], "整轮消失，后面的保留");
    }

    fn origin(session: &str, message: &str) -> ForkOrigin {
        ForkOrigin {
            session: SessionId::from_raw(session),
            message: message.into(),
            worktree: None,
        }
    }

    #[tokio::test]
    async fn 分叉写出的会话加载结果和传进去的一样() {
        // 原会话压缩过、回退过、改过字：分叉写的是加载结果，新文件里不该再有
        // 任何要重放的编辑记录，加载出来逐条相同，归档仍在分割线上面。
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("src"));
        log.append(&user("m1", "压缩前"));
        log.append(&assistant("a1", "旧答"));
        log.append_boundary(1000, 100, None);
        log.append(&user("m2", "压缩后"));
        log.append(&assistant("a2", "要丢掉的"));
        log.append_rewind("m2");
        log.append(&assistant("a3", "新答"));
        log.append_edit("a3", "改过的新答", None, None);
        log.append(&user("m3", "分叉点之后"));
        log.flush().await;
        let src = store.load_parts(&SessionId::from_raw("src")).await;

        let kept = &src.live[..2];
        store
            .write_fork(
                &meta("dst"),
                &origin("src", "a3"),
                &src.archived,
                kept,
                None,
            )
            .await
            .expect("写分叉");

        let fork = store.load_parts(&SessionId::from_raw("dst")).await;
        assert_eq!(fork.meta, Some(meta("dst")));
        assert_eq!(fork.forked_from, Some(origin("src", "a3")));
        assert_eq!(fork.archived, src.archived, "归档原样带过去");
        assert_eq!(
            fork.live,
            vec![user("m2", "压缩后"), assistant("a3", "改过的新答")]
        );
        let raw = std::fs::read_to_string(d.path().join("dst.jsonl")).expect("读");
        assert!(
            !raw.contains("rewind") && !raw.contains("\"type\":\"edit\""),
            "{raw}"
        );
        assert!(!raw.contains("要丢掉的"), "截掉的尾巴不该被带进新会话");

        // 原会话一个字节都不动
        assert!(
            store
                .load_parts(&SessionId::from_raw("src"))
                .await
                .forked_from
                .is_none()
        );
    }

    #[tokio::test]
    async fn 分叉没有归档时不写压缩边界() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let live = vec![user("m1", "一"), assistant("a1", "答")];
        store
            .write_fork(&meta("dst"), &origin("src", "a1"), &[], &live, None)
            .await
            .expect("写分叉");
        let raw = std::fs::read_to_string(d.path().join("dst.jsonl")).expect("读");
        assert!(!raw.contains("compact_boundary"));
        let fork = store.load_parts(&SessionId::from_raw("dst")).await;
        assert!(fork.archived.is_empty());
        assert_eq!(fork.live, live);
    }

    #[tokio::test]
    async fn 分叉之后新会话照常追加() {
        // 新会话的句柄打开的是已经存在的文件：不能再写一遍 Meta，也不能
        // 把来源那行冲掉。
        let d = dir();
        let store = Transcripts::new(d.path());
        store
            .write_fork(
                &meta("dst"),
                &origin("src", "a1"),
                &[],
                &[user("m1", "一")],
                None,
            )
            .await
            .expect("写分叉");
        let log = store.open(meta("dst"));
        log.append(&user("m2", "分叉后的第一句"));
        log.flush().await;

        let fork = store.load_parts(&SessionId::from_raw("dst")).await;
        assert_eq!(
            fork.live,
            vec![user("m1", "一"), user("m2", "分叉后的第一句")]
        );
        assert_eq!(fork.forked_from, Some(origin("src", "a1")));
        let raw = std::fs::read_to_string(d.path().join("dst.jsonl")).expect("读");
        assert_eq!(raw.matches("\"type\":\"meta\"").count(), 1);
    }

    #[tokio::test]
    async fn 分叉不覆盖已有会话() {
        let d = dir();
        let store = Transcripts::new(d.path());
        let log = store.open(meta("dst"));
        log.append(&user("m1", "原有的"));
        log.flush().await;

        let err = store
            .write_fork(
                &meta("dst"),
                &origin("src", "a1"),
                &[],
                &[user("x", "新")],
                None,
            )
            .await
            .expect_err("目标已存在必须拒绝");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        let (_, msgs) = store.load(&SessionId::from_raw("dst")).await;
        assert_eq!(msgs, vec![user("m1", "原有的")]);
    }

    #[tokio::test]
    async fn 分叉改写只命中给定的文本() {
        // 带反斜杠的路径序列化后是双写的：按原文去匹配会一条都换不到。
        let d = dir();
        let store = Transcripts::new(d.path());
        let live = vec![user("m1", r"截图在 C:\art\src\a.png，别处的 src 不动")];
        store
            .write_fork(
                &meta("dst"),
                &origin("src", "m1"),
                &[],
                &live,
                Some((r"C:\art\src", r"C:\art\dst")),
            )
            .await
            .expect("写分叉");
        let (_, msgs) = store.load(&SessionId::from_raw("dst")).await;
        assert_eq!(
            msgs,
            vec![user("m1", r"截图在 C:\art\dst\a.png，别处的 src 不动")]
        );
    }
}
