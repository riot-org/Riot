//! 用户气泡检查点：每个提问发出时的文件切片，用来按对话回退。
//!
//! 切片不进 transcript —— transcript 只记对话事实；文件底稿可能有整份
//! 源码那么大，而且和基线一样是给界面 / 回退用的对照，不是模型要看的历史。
//!
//! 目录：`sessions/<id>.checkpoints/`
//! - `<userMsgId>.json`：这条提问发出时、工具还没跑的磁盘切片
//! - `<userMsgId>.end.json`：这条提问引出的那一轮跑完时的磁盘。和上面那份
//!   一比就是这一轮的净改动（见 [`turn_changes`]）。老会话没有
//! - `head.json`：最近一轮结束后的磁盘（脏检查用）
//! - `redo.json`：Restore 栈（每次回退压一层现场；前进弹一层）。
//!   连续回退再前进，更早那次回退还能再前进。
//!   `[不变量]` 文件存在 ⇔ 栈非空。`redo_available` 只看存在性，不解析 ——
//!   每次切回会话都要问一遍。
//! - `undo-notes`：用户撤销了哪几轮、还没告诉模型的（见 [`UndoNote`]）
//! - `blobs/<sha256>`：文件正文，内容寻址。
//!
//! # 为什么内容寻址
//!
//! 切片按提问拍，而两条提问之间绝大多数基线文件根本没动。正文内联的话，
//! 会话摸过 50 个文件、聊了 200 轮，`sessions/` 里就是上百 MB 一模一样的
//! 文本。所以切片 / head / redo 层里只记 `(路径, 哈希)`，正文按哈希存一份；
//! 同一份内容不管出现在多少个切片里，盘上只有一个 blob。切片文件本身
//! 于是只有几 KB，`redo.json` 也不再随基线文件数膨胀。
//!
//! blob 只增不改（同哈希同内容）。删靠 [`gc`]：扫一遍目录里所有 JSON 收集
//! 引用，没人引用的 blob 删掉。所有写入都在 `running` 下串行，gc 也在那里跑
//! （轮次结束、Restore / Redo 之后），不会和一次正在写的切片打架。
//!
//! 老格式（正文内联的 `text` 条目）只读不写：读回来照样能回退，之后拍的
//! 切片一律走 blob。
//!
//! 豁免理由：读写的是用户项目里的真实文件和会话目录下的旁路切片，和
//! `changes.rs` 的基线一样不参与黄金回放。

#![allow(clippy::disallowed_methods)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use riot_protocol::changes::{
    ChangeStatus, FileChange, RestorePreview, RestoreResult, RestoreSkip, TurnChanges, TurnUndo,
};
use riot_protocol::message::Message;
use riot_protocol::tool::FileStateCache;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

// 目录位置、体积上限和整目录删除在 riot-store（宿主删会话时也要用）。
pub use riot_store::side::{
    MAX_SNAPSHOT_BYTES, checkpoints_dir as dir_of, remove_checkpoints as remove_all,
};

pub const HEAD_NAME: &str = "head.json";
pub const REDO_NAME: &str = "redo.json";
pub const BLOBS_DIR: &str = "blobs";

const BINARY_PROBE: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FileEntry {
    /// 正文在 `blobs/<hash>`。拍照只写这种。
    Blob {
        hash: String,
    },
    /// 老格式：正文内联。只读不写。
    Text {
        content: String,
    },
    Missing,
    Skipped {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapFile {
    pub path: PathBuf,
    pub entry: FileEntry,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    #[serde(default)]
    pub files: Vec<SnapFile>,
    /// 只用在 `<id>.end.json` 上：用户在改动卡上撤销了这一轮（见 [`undo_turn`]）。
    /// 记在这里而不单独存，终点作废、分叉复制时它跟着走。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undone: bool,
}

/// 基线表里的一项：v0 正文也走 blob。`None` = 会话开始时文件不存在。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineRef {
    pub path: PathBuf,
    pub before: Option<String>,
}

/// Restore 之前的现场：磁盘切片 + 基线表 + 被截掉的对话。对话要另存一份，
/// 因为活会话里 Rewind 已经把它们从内存摘掉；重启重放靠 transcript 里的
/// `Unrewind`，不必再读这里。
///
/// 基线表也要带：回退会把「切片之后才新建」的文件删掉并 `forget_baseline`，
/// 前进只把文件写回来是不够的 —— 基线不回来，改动栏里它就永远消失了。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RedoDump {
    pub files: FileSnapshot,
    #[serde(default)]
    pub baselines: Vec<BaselineRef>,
    #[serde(default)]
    pub discarded_live: Vec<Message>,
    #[serde(default)]
    pub discarded_archived: Vec<Message>,
}

impl FileEntry {
    /// 正文哈希。内联的老格式现算，好和 blob 条目 / 磁盘状态直接比。
    fn hash(&self) -> Option<String> {
        match self {
            FileEntry::Blob { hash } => Some(hash.clone()),
            FileEntry::Text { content } => Some(hash_bytes(content.as_bytes())),
            FileEntry::Missing | FileEntry::Skipped { .. } => None,
        }
    }

    /// 两个状态是否等价：正文按哈希比，其余按变体比。
    fn same_as(&self, other: &FileEntry) -> bool {
        match (self, other) {
            (FileEntry::Missing, FileEntry::Missing) => true,
            (FileEntry::Skipped { reason: a }, FileEntry::Skipped { reason: b }) => a == b,
            (a, b) => match (a.hash(), b.hash()) {
                (Some(x), Some(y)) => x == y,
                _ => false,
            },
        }
    }
}

impl FileSnapshot {
    pub fn get(&self, path: &Path) -> Option<&FileEntry> {
        self.files.iter().find(|f| f.path == path).map(|f| &f.entry)
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|f| f.path.as_path())
    }

    /// 路径按 `map` 换一遍（分叉进 worktree：同一批文件换了个根）。`map`
    /// 返回 None 的条目丢掉。
    pub fn relocated(&self, map: impl Fn(&Path) -> Option<PathBuf>) -> FileSnapshot {
        let mut files: Vec<SnapFile> = self
            .files
            .iter()
            .filter_map(|f| {
                map(&f.path).map(|path| SnapFile {
                    path,
                    entry: f.entry.clone(),
                })
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        FileSnapshot {
            files,
            undone: self.undone,
        }
    }

    fn blob_hashes(&self) -> impl Iterator<Item = &str> {
        self.files.iter().filter_map(|f| match &f.entry {
            FileEntry::Blob { hash } => Some(hash.as_str()),
            _ => None,
        })
    }
}

pub fn slice_path(dir: &Path, user_msg_id: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_id(user_msg_id)))
}

/// 消息 id 里不会有点（见 [`sanitize_id`]），`.end` 不会和别的提问撞名。
const END_SUFFIX: &str = ".end";

pub fn end_path(dir: &Path, user_msg_id: &str) -> PathBuf {
    dir.join(format!("{}{END_SUFFIX}.json", sanitize_id(user_msg_id)))
}

pub fn head_path(dir: &Path) -> PathBuf {
    dir.join(HEAD_NAME)
}

pub fn redo_path(dir: &Path) -> PathBuf {
    dir.join(REDO_NAME)
}

fn blobs_dir(dir: &Path) -> PathBuf {
    dir.join(BLOBS_DIR)
}

fn blob_path(dir: &Path, hash: &str) -> PathBuf {
    blobs_dir(dir).join(hash)
}

fn sanitize_id(id: &str) -> &str {
    if id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !id.is_empty()
    {
        id
    } else {
        "_"
    }
}

fn hash_bytes(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ── blob 存取 ──────────────────────────────────────────────────

/// 存一份正文，返回哈希。
fn store_blob(dir: &Path, bytes: &[u8]) -> std::io::Result<String> {
    let hash = hash_bytes(bytes);
    store_blob_as(dir, &hash, bytes)?;
    Ok(hash)
}

/// 已有同哈希的就不再写 —— 这正是去重的落点。
fn store_blob_as(dir: &Path, hash: &str, bytes: &[u8]) -> std::io::Result<()> {
    let path = blob_path(dir, hash);
    if path.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(blobs_dir(dir))?;
    // 临时名带哈希：同一份内容不会和别的内容抢同一个临时文件。
    let tmp = blobs_dir(dir).join(format!("{hash}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)
}

fn read_blob(dir: &Path, hash: &str) -> std::io::Result<String> {
    std::fs::read_to_string(blob_path(dir, hash))
}

/// 条目的正文。`Ok(None)` = 这条不是正文（缺失 / 跳过）。blob 丢了报错，
/// 调用方要把它当成一次失败报出来，不能装成功。
fn content_of(dir: &Path, entry: &FileEntry) -> std::io::Result<Option<String>> {
    match entry {
        FileEntry::Blob { hash } => read_blob(dir, hash).map(Some),
        FileEntry::Text { content } => Ok(Some(content.clone())),
        FileEntry::Missing | FileEntry::Skipped { .. } => Ok(None),
    }
}

/// 基线表落成 blob 引用（v0 正文按哈希存一份）。存不上的那条降级成
/// `None` 会撒谎（"会话开始时不存在"），所以直接跳过并记日志。
pub fn store_baselines(dir: &Path, baselines: &[(PathBuf, Option<String>)]) -> Vec<BaselineRef> {
    let mut out = Vec::with_capacity(baselines.len());
    for (path, before) in baselines {
        let before = match before {
            None => None,
            Some(v0) => match store_blob(dir, v0.as_bytes()) {
                Ok(hash) => Some(hash),
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "基线 v0 没存进 blob，redo 层里不带它");
                    continue;
                }
            },
        };
        out.push(BaselineRef {
            path: path.clone(),
            before,
        });
    }
    out
}

/// [`store_baselines`] 的反向。blob 丢了的那条跳过（补一个错的 v0 比不补更糟）。
pub fn resolve_baselines(dir: &Path, refs: &[BaselineRef]) -> Vec<(PathBuf, Option<String>)> {
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let before = match &r.before {
            None => None,
            Some(hash) => match read_blob(dir, hash) {
                Ok(v0) => Some(v0),
                Err(e) => {
                    tracing::warn!(error = %e, path = %r.path.display(), "基线 v0 的 blob 读不到，跳过这条");
                    continue;
                }
            },
        };
        out.push((r.path.clone(), before));
    }
    out
}

/// 删掉没人引用的 blob。引用 = 目录里所有 JSON（切片、head、redo 各层）
/// 提到的哈希。任何一个 JSON 读不出来就整轮放弃 —— 一次瞬时读错换来
/// 一批被误删的正文，回退就会莫名失败；漏删一轮没有任何代价。
pub fn gc(dir: &Path) {
    let blobs = blobs_dir(dir);
    let Ok(rd) = std::fs::read_dir(&blobs) else {
        return;
    };
    let Some(referenced) = referenced_hashes(dir) else {
        tracing::warn!(dir = %dir.display(), "检查点目录里有读不出的 JSON，这轮不清 blob");
        return;
    };
    let mut removed = 0usize;
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // 半截临时文件（上次写到一半崩了）也一起清：写入和 gc 在同一把锁下
        // 串行，此刻还在的 .tmp 不可能是正在写的。
        if !name.ends_with(".tmp") && referenced.contains(name) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) => tracing::warn!(error = %e, path = %path.display(), "孤儿 blob 没删掉"),
        }
    }
    if removed > 0 {
        tracing::debug!(dir = %dir.display(), removed, "清掉了没人引用的 blob");
    }
}

fn referenced_hashes(dir: &Path) -> Option<HashSet<String>> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut out = HashSet::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).ok()?;
        if path.file_name().and_then(|n| n.to_str()) == Some(REDO_NAME) {
            let stack = parse_redo_stack(&raw)?;
            for dump in &stack {
                out.extend(dump.files.blob_hashes().map(str::to_owned));
                out.extend(dump.baselines.iter().filter_map(|b| b.before.clone()));
            }
        } else {
            let snap: FileSnapshot = serde_json::from_str(&raw).ok()?;
            out.extend(snap.blob_hashes().map(str::to_owned));
        }
    }
    Some(out)
}

// ── 切片 / redo 栈落盘 ─────────────────────────────────────────

pub fn save_snapshot(path: &Path, snap: &FileSnapshot) -> std::io::Result<()> {
    write_json(path, snap)
}

pub fn load_snapshot(path: &Path) -> Option<FileSnapshot> {
    read_json(path)
}

/// 压一层现场。盘上是数组；老格式单对象当只有一层。
pub fn push_redo(dir: &Path, dump: &RedoDump) -> std::io::Result<()> {
    let mut stack = load_redo_stack(dir);
    stack.push(dump.clone());
    write_json(&redo_path(dir), &stack)
}

/// 弹出最近一层。空了就删文件 —— 读不懂的文件也删，否则 `redo_available`
/// 会一直说有、前进却一直失败。
pub fn pop_redo(dir: &Path) -> Option<RedoDump> {
    let mut stack = load_redo_stack(dir);
    let dump = stack.pop();
    if stack.is_empty() {
        clear_redo(dir);
    } else if let Err(e) = write_json(&redo_path(dir), &stack) {
        tracing::warn!(error = %e, "redo 栈写回失败，前进之后可能丢更早的层");
    }
    dump
}

fn load_redo_stack(dir: &Path) -> Vec<RedoDump> {
    let path = redo_path(dir);
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "redo.json 读失败");
            return Vec::new();
        }
    };
    match parse_redo_stack(&raw) {
        Some(stack) => stack,
        None => {
            tracing::warn!(path = %path.display(), "redo.json 读不懂");
            Vec::new()
        }
    }
}

fn parse_redo_stack(raw: &str) -> Option<Vec<RedoDump>> {
    if let Ok(stack) = serde_json::from_str::<Vec<RedoDump>>(raw) {
        return Some(stack);
    }
    serde_json::from_str::<RedoDump>(raw)
        .ok()
        .map(|one| vec![one])
}

/// 只看文件在不在（见模块文档的不变量）。`push_redo` 只在写成功时留下
/// 文件，`pop_redo` 弹空或读不懂就删，所以存在 ⇔ 有层可弹。
pub fn redo_available(dir: &Path) -> bool {
    redo_path(dir).is_file()
}

pub fn clear_redo(dir: &Path) {
    let path = redo_path(dir);
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, path = %path.display(), "redo.json 没删掉");
    }
}

/// 删掉一条提问的切片。提问被撤回（模型没开口就停）时用：消息不在了，
/// 切片留着只是孤儿。它引用的 blob 留给下一次 [`gc`]。
pub fn remove_slice(dir: &Path, user_msg_id: &str) {
    remove_json(&slice_path(dir, user_msg_id));
    remove_end(dir, user_msg_id);
}

pub fn remove_end(dir: &Path, user_msg_id: &str) {
    remove_json(&end_path(dir, user_msg_id));
}

fn remove_json(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, path = %path.display(), "作废的切片没删掉");
    }
}

pub fn list_ids(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == "head" || stem == "redo" || stem == "_" || stem.ends_with(END_SUFFIX) {
            continue;
        }
        out.push(stem.to_owned());
    }
    out.sort();
    out
}

/// 分叉：把 `ids` 这些提问的切片连同它们引用的 blob 复制到 `dst`。返回
/// 复制了几张。没有切片的 id 跳过（老会话、当时没存上）。
///
/// blob 先试硬链接：blob 只增不改、按哈希命名，两个目录共享同一个 inode
/// 不会互相影响，某一边 gc 删掉的只是自己那个名字。跨文件系统再退回拷贝。
/// head / redo 不复制 —— 前者是新会话自己看到的磁盘，后者是原会话的操作
/// 历史。
///
/// `map` 改写切片里的路径（分叉进 worktree）；共用工作区时原样返回。
pub fn copy_slices(
    src: &Path,
    dst: &Path,
    ids: &[String],
    map: impl Fn(&Path) -> PathBuf,
) -> usize {
    let mut copied = 0usize;
    for id in ids {
        if copy_snapshot(src, dst, &slice_path(src, id), &slice_path(dst, id), &map) {
            copied += 1;
            // 终点跟着走，新会话里那几轮的改动卡才还在。没有（老会话）就算了。
            copy_snapshot(src, dst, &end_path(src, id), &end_path(dst, id), &map);
        }
    }
    copied
}

fn copy_snapshot(
    src: &Path,
    dst: &Path,
    from: &Path,
    to: &Path,
    map: impl Fn(&Path) -> PathBuf,
) -> bool {
    let Some(snap) = load_snapshot(from) else {
        return false;
    };
    let snap = snap.relocated(|p| Some(map(p)));
    for hash in snap.blob_hashes() {
        if let Err(e) = link_blob(src, dst, hash) {
            tracing::warn!(error = %e, path = %from.display(), "分叉时切片的 blob 没带过去，这条不复制");
            return false;
        }
    }
    match save_snapshot(to, &snap) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, path = %to.display(), "分叉时切片没写上");
            false
        }
    }
}

fn link_blob(src: &Path, dst: &Path, hash: &str) -> std::io::Result<()> {
    let to = blob_path(dst, hash);
    if to.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(blobs_dir(dst))?;
    let from = blob_path(src, hash);
    if std::fs::hard_link(&from, &to).is_ok() {
        return Ok(());
    }
    let tmp = blobs_dir(dst).join(format!("{hash}.tmp"));
    std::fs::copy(&from, &tmp)?;
    std::fs::rename(&tmp, &to)
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string(value).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "检查点读失败");
            return None;
        }
    };
    match serde_json::from_str(&raw) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "检查点读不懂");
            None
        }
    }
}

// ── 每轮的净改动 ───────────────────────────────────────────────

/// 算过的行数：(改前哈希, 改后哈希) → (加, 减)。轮次跑完就不再变，而界面
/// 每轮结束都重取一遍全部轮 —— 不记的话，长会话每次都要把所有历史改动
/// 重新逐行比一遍。
pub type StatMemo = std::sync::Mutex<HashMap<(String, String), (usize, usize)>>;

/// 一轮的起点：有切片的提问，以及同一轮里后来注入的插话（没有切片）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRef {
    pub prompt: String,
    pub follow_ups: Vec<String>,
}

/// 各轮的净改动。`turns` 按对话顺序。
///
/// 起点是提问的切片；切片里没有的文件是这一轮才第一次动的，起点取会话
/// 基线 v0（正是第一次动它之前的内容）。
///
/// 终点取 `<id>.end.json`。老会话没有，退回下一条提问的切片；最后一轮
/// 退回 head，但只在 head 比切片新时 —— 旧的 head 是上一轮的，这一轮还在
/// 跑或者中途崩了，说不清就不给。
///
/// `only` 只算那一轮并带逐行差异；否则全部轮，`hunks` 一律为空。
pub fn turn_changes(
    dir: &Path,
    root: &Path,
    turns: &[TurnRef],
    baselines: &HashMap<PathBuf, Option<String>>,
    only: Option<&str>,
    memo: &StatMemo,
) -> Vec<TurnChanges> {
    let mut out = Vec::new();
    for (i, turn) in turns.iter().enumerate() {
        let id = &turn.prompt;
        if only.is_some_and(|o| o != id) {
            continue;
        }
        let start_path = slice_path(dir, id);
        let Some(start) = load_snapshot(&start_path) else {
            continue;
        };
        let end = load_snapshot(&end_path(dir, id)).or_else(|| match turns.get(i + 1) {
            Some(next) => load_snapshot(&slice_path(dir, &next.prompt)),
            None => {
                let head = head_path(dir);
                newer(&head, &start_path)
                    .then(|| load_snapshot(&head))
                    .flatten()
            }
        });
        let Some(end) = end else { continue };
        let files = moved(&start, &end, baselines);
        let changes: Vec<FileChange> = files
            .iter()
            .filter_map(|f| file_change(dir, root, f, only.is_some(), memo))
            .collect();
        out.push(TurnChanges {
            message_id: id.clone(),
            follow_ups: turn.follow_ups.clone(),
            undo: undo_state(&files, &end, end_path(dir, id).is_file()),
            changes,
        });
    }
    out
}

fn newer(a: &Path, b: &Path) -> bool {
    let at = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    matches!((at(a), at(b)), (Some(x), Some(y)) if x >= y)
}

/// 一轮里状态变了的一个文件。
pub struct Moved {
    path: PathBuf,
    before: FileEntry,
    after: FileEntry,
}

/// 起点和终点之间变了的文件，按路径排。
fn moved(
    start: &FileSnapshot,
    end: &FileSnapshot,
    baselines: &HashMap<PathBuf, Option<String>>,
) -> Vec<Moved> {
    let mut out: Vec<Moved> = end
        .files
        .iter()
        .filter_map(|f| {
            let before = match start.get(&f.path) {
                Some(e) => e.clone(),
                None => match baselines.get(&f.path)? {
                    None => FileEntry::Missing,
                    Some(v0) => FileEntry::Text {
                        content: v0.clone(),
                    },
                },
            };
            (!before.same_as(&f.entry)).then(|| Moved {
                path: f.path.clone(),
                before,
                after: f.entry.clone(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn file_change(
    dir: &Path,
    root: &Path,
    file: &Moved,
    with_hunks: bool,
    memo: &StatMemo,
) -> Option<FileChange> {
    let Moved {
        path,
        before,
        after,
    } = file;
    let status = match (before, after) {
        (FileEntry::Missing, _) => ChangeStatus::Created,
        (_, FileEntry::Missing) => ChangeStatus::Deleted,
        _ => ChangeStatus::Modified,
    };
    let bare = |added, removed| FileChange {
        path: rel(root, path),
        status,
        added,
        removed,
        hunks: Vec::new(),
        truncated: false,
        renamed_from: None,
        binary: false,
    };
    // 没存正文的（二进制、太大）只能说"动过"，给不出行。读不到的那种连
    // 动没动都不知道，不列。
    for e in [before, after] {
        if let FileEntry::Skipped { reason } = e {
            return match reason.as_str() {
                "binary" => Some(FileChange {
                    binary: true,
                    ..bare(0, 0)
                }),
                "too_large" => Some(FileChange {
                    truncated: true,
                    ..bare(0, 0)
                }),
                _ => None,
            };
        }
    }
    let key = (
        before.hash().unwrap_or_default(),
        after.hash().unwrap_or_default(),
    );
    if !with_hunks {
        let hit = memo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied();
        if let Some((added, removed)) = hit {
            return Some(bare(added, removed));
        }
    }
    let read = |e: &FileEntry| match content_of(dir, e) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "切片正文读不到，这个文件不列进改动");
            None
        }
    };
    let (b, a) = (read(before)?, read(after)?);
    let mut change = crate::changes::diff_one(root, path, b.as_deref(), a.as_deref())?;
    memo.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, (change.added, change.removed));
    if !with_hunks {
        change.hunks = Vec::new();
        change.truncated = false;
    }
    Some(change)
}

// ── 撤销一轮 ───────────────────────────────────────────────────

/// 这一轮能不能撤销、撤没撤。
///
/// 没有自己的终点（老会话）不给撤：那时的终点是拿别的切片凑的，可能混着
/// 用户手改的内容，撤销会连它一起抹掉。没存正文的（二进制、太大）写不回来，
/// 有一个就整轮不给 —— 撤一半比不能撤更难收拾。
///
/// 记着撤过、盘上却又全是终点的样子 = 之后的「回退」把它带回来了，不算撤过。
fn undo_state(files: &[Moved], end: &FileSnapshot, own_end: bool) -> TurnUndo {
    let skipped = |e: &FileEntry| matches!(e, FileEntry::Skipped { .. });
    if !own_end
        || files.is_empty()
        || files
            .iter()
            .any(|f| skipped(&f.before) || skipped(&f.after))
    {
        return TurnUndo::Unavailable;
    }
    if end.undone
        && !files
            .iter()
            .all(|f| f.after.same_as(&read_entry_blocking(&f.path)))
    {
        TurnUndo::Undone
    } else {
        TurnUndo::Ready
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum UndoError {
    /// 没有这一轮的终点，或有文件没存正文。
    Unavailable,
    /// 这些文件后来又变了，写回去会盖掉那些改动。一个都没动。
    Conflict(Vec<String>),
    /// 写盘失败，已经写了的退回去了。
    Write { path: String, error: String },
}

/// 把一轮的改动撤掉（`redo` 时重新放回去），返回写了哪些文件。对话不动。
///
/// `[不变量]` 要么全做要么不做。每个文件必须还是这一轮留下的样子才动它
/// （已经是目标样子的跳过）：后面的轮次或用户又改过的话，整份写回会把那些
/// 改动一起抹掉。
pub async fn undo_turn(
    dir: &Path,
    root: &Path,
    id: &str,
    baselines: &HashMap<PathBuf, Option<String>>,
    cache: &dyn FileStateCache,
    redo: bool,
) -> Result<Vec<String>, UndoError> {
    let (Some(start), Some(mut end)) = (
        load_snapshot(&slice_path(dir, id)),
        load_snapshot(&end_path(dir, id)),
    ) else {
        return Err(UndoError::Unavailable);
    };
    let files = moved(&start, &end, baselines);
    if files.is_empty() {
        return Err(UndoError::Unavailable);
    }
    let text = |e: &FileEntry| match e {
        FileEntry::Skipped { .. } => Err(UndoError::Unavailable),
        e => content_of(dir, e).map_err(|e| {
            tracing::warn!(error = %e, "撤销要用的正文读不到");
            UndoError::Unavailable
        }),
    };
    let mut work = Vec::new();
    let mut conflicts = Vec::new();
    for f in &files {
        let (from, to) = if redo {
            (&f.before, &f.after)
        } else {
            (&f.after, &f.before)
        };
        // 正文先全读出来：写到一半才发现缺一份就晚了。
        let (from_text, to_text) = (text(from)?, text(to)?);
        let disk = read_entry(&f.path).await;
        if disk.same_as(to) {
            continue;
        }
        if disk.same_as(from) {
            work.push((&f.path, from_text, to_text));
        } else {
            conflicts.push(rel(root, &f.path));
        }
    }
    if !conflicts.is_empty() {
        return Err(UndoError::Conflict(conflicts));
    }
    for (i, (path, _, to)) in work.iter().enumerate() {
        if let Err(e) = put(path, to.as_deref()).await {
            for (path, from, _) in &work[..=i] {
                if let Err(e) = put(path, from.as_deref()).await {
                    tracing::warn!(error = %e, path = %path.display(), "撤销失败后没能退回原样");
                }
            }
            return Err(UndoError::Write {
                path: rel(root, path),
                error: e.to_string(),
            });
        }
        cache.invalidate(path);
    }
    end.undone = !redo;
    if let Err(e) = save_snapshot(&end_path(dir, id), &end) {
        tracing::warn!(error = %e, "撤销标记没写上盘");
    }
    Ok(work.iter().map(|(p, _, _)| rel(root, p)).collect())
}

async fn put(path: &Path, content: Option<&str>) -> std::io::Result<bool> {
    match content {
        Some(c) => write_text(path, c).await,
        None => remove_file(path).await,
    }
}

/// 两份切片记的是不是同一个磁盘状态。
pub fn same_disk(a: &FileSnapshot, b: &FileSnapshot) -> bool {
    a.files.len() == b.files.len()
        && a.files
            .iter()
            .all(|f| b.get(&f.path).is_some_and(|e| e.same_as(&f.entry)))
}

/// 用户撤销 / 恢复了一轮、模型还不知道。下一条提问时说一声
/// （见 [`take_undo_notes`]），不然它以为那些改动还在。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoNote {
    pub message_id: String,
    pub undone: bool,
    pub files: Vec<String>,
}

/// `[约束]` 不能叫 `.json`：[`gc`] 和 [`list_ids`] 把目录里的 JSON 都当切片。
const UNDO_NOTES: &str = "undo-notes";

fn load_undo_notes(dir: &Path) -> Vec<UndoNote> {
    std::fs::read_to_string(dir.join(UNDO_NOTES))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn push_undo_note(dir: &Path, note: UndoNote) {
    let mut notes = load_undo_notes(dir);
    let had = notes.len();
    notes.retain(|n| n.message_id != note.message_id);
    // 撤了又恢复、中间模型没说过话：等于没发生。
    if notes.len() == had {
        notes.push(note);
    }
    if notes.is_empty() {
        clear_undo_notes(dir);
    } else if let Err(e) = write_json(&dir.join(UNDO_NOTES), &notes) {
        tracing::warn!(error = %e, "撤销记录没写上盘，模型不会知道这次撤销");
    }
}

pub fn take_undo_notes(dir: &Path) -> Vec<UndoNote> {
    let notes = load_undo_notes(dir);
    if !notes.is_empty() {
        clear_undo_notes(dir);
    }
    notes
}

/// 文件整体回到某条提问时，没说出口的撤销就不作数了。
pub fn clear_undo_notes(dir: &Path) {
    remove_json(&dir.join(UNDO_NOTES));
}

// ── 拍照 / 比对 / 写回 ─────────────────────────────────────────

/// 按当前基线路径拍一张磁盘切片，正文存进 `dir` 的 blob 库。
pub async fn capture(dir: &Path, paths: impl IntoIterator<Item = PathBuf>) -> FileSnapshot {
    let mut files = Vec::new();
    for path in paths {
        let entry = capture_entry(dir, &path).await;
        files.push(SnapFile { entry, path });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    FileSnapshot {
        files,
        undone: false,
    }
}

/// [`read_entry`] 加落盘：是正文就存进 blob 库。
async fn capture_entry(dir: &Path, path: &Path) -> FileEntry {
    let bytes = match tokio::fs::read(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileEntry::Missing,
        Err(_) => {
            return FileEntry::Skipped {
                reason: "unreadable".into(),
            };
        }
        Ok(bytes) => bytes,
    };
    match classify_bytes(&bytes) {
        FileEntry::Blob { hash } => match store_blob_as(dir, &hash, &bytes) {
            Ok(()) => FileEntry::Blob { hash },
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "正文没存进 blob");
                FileEntry::Skipped {
                    reason: "store_failed".into(),
                }
            }
        },
        other => other,
    }
}

/// 磁盘上这个文件此刻的状态。正文只算哈希、不落盘 —— 比对用。
async fn read_entry(path: &Path) -> FileEntry {
    match tokio::fs::read(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileEntry::Missing,
        Err(_) => FileEntry::Skipped {
            reason: "unreadable".into(),
        },
        Ok(bytes) => classify_bytes(&bytes),
    }
}

/// [`read_entry`] 的同步版，给阻塞线程里的 [`turn_changes`] 用。
fn read_entry_blocking(path: &Path) -> FileEntry {
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileEntry::Missing,
        Err(_) => FileEntry::Skipped {
            reason: "unreadable".into(),
        },
        Ok(bytes) => classify_bytes(&bytes),
    }
}

fn classify_bytes(bytes: &[u8]) -> FileEntry {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return FileEntry::Skipped {
            reason: "too_large".into(),
        };
    }
    if looks_binary(bytes) || std::str::from_utf8(bytes).is_err() {
        return FileEntry::Skipped {
            reason: "binary".into(),
        };
    }
    FileEntry::Blob {
        hash: hash_bytes(bytes),
    }
}

fn looks_binary(bytes: &[u8]) -> bool {
    let n = bytes.len().min(BINARY_PROBE);
    bytes[..n].contains(&0)
}

/// 回退前给确认框的数字。`head` 没有时 `dirty` 为 false。只比哈希，不读 blob。
pub async fn preview(
    message_id: &str,
    snap: &FileSnapshot,
    current: &[(PathBuf, Option<String>)],
    head: Option<&FileSnapshot>,
    root: &Path,
) -> RestorePreview {
    let mut skipped = Vec::new();
    let mut files = 0usize;
    let mut after_slice = 0usize;
    let snap_paths: HashSet<&Path> = snap.paths().collect();

    for f in &snap.files {
        match &f.entry {
            FileEntry::Skipped { reason } => skipped.push(RestoreSkip {
                path: rel(root, &f.path),
                reason: reason.clone(),
            }),
            want => {
                if !want.same_as(&read_entry(&f.path).await) {
                    files += 1;
                }
            }
        }
    }

    for (path, before) in current {
        if snap_paths.contains(path.as_path()) {
            continue;
        }
        after_slice += 1;
        let disk = tokio::fs::read_to_string(path).await.ok();
        if disk.as_deref() != before.as_deref() {
            files += 1;
        }
    }

    RestorePreview {
        message_id: message_id.to_owned(),
        files,
        dirty: is_dirty(head, current).await,
        skipped,
        after_slice,
    }
}

async fn is_dirty(head: Option<&FileSnapshot>, current: &[(PathBuf, Option<String>)]) -> bool {
    let Some(head) = head else {
        return false;
    };
    let mut paths: HashSet<PathBuf> = head.files.iter().map(|f| f.path.clone()).collect();
    for (p, _) in current {
        paths.insert(p.clone());
    }
    for path in paths {
        let want = head.get(&path).cloned().unwrap_or(FileEntry::Missing);
        if !want.same_as(&read_entry(&path).await) {
            return true;
        }
    }
    false
}

/// 把切片写回磁盘，切片外的基线文件回到会话 v0（或删除）。
pub async fn apply(
    dir: &Path,
    snap: &FileSnapshot,
    current: &[(PathBuf, Option<String>)],
    cache: &dyn FileStateCache,
    root: &Path,
) -> RestoreResult {
    let mut restored = 0usize;
    let mut deleted = 0usize;
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    let snap_paths: HashSet<&Path> = snap.paths().collect();

    for f in &snap.files {
        match &f.entry {
            FileEntry::Skipped { reason } => {
                skipped.push(RestoreSkip {
                    path: rel(root, &f.path),
                    reason: reason.clone(),
                });
            }
            FileEntry::Missing => match remove_file(&f.path).await {
                Ok(true) => {
                    cache.invalidate(&f.path);
                    deleted += 1;
                }
                Ok(false) => {}
                Err(e) => failed.push(RestoreSkip {
                    path: rel(root, &f.path),
                    reason: e.to_string(),
                }),
            },
            entry => {
                let content = match content_of(dir, entry) {
                    Ok(Some(c)) => c,
                    Ok(None) => continue,
                    Err(e) => {
                        tracing::warn!(error = %e, path = %f.path.display(), "切片正文的 blob 读不到");
                        failed.push(RestoreSkip {
                            path: rel(root, &f.path),
                            reason: "blob_missing".into(),
                        });
                        continue;
                    }
                };
                match write_text(&f.path, &content).await {
                    Ok(true) => {
                        cache.invalidate(&f.path);
                        restored += 1;
                    }
                    Ok(false) => {}
                    Err(e) => failed.push(RestoreSkip {
                        path: rel(root, &f.path),
                        reason: e.to_string(),
                    }),
                }
            }
        }
    }

    for (path, before) in current {
        if snap_paths.contains(path.as_path()) {
            continue;
        }
        match before {
            None => match remove_file(path).await {
                Ok(true) => {
                    cache.invalidate(path);
                    cache.forget_baseline(path);
                    deleted += 1;
                }
                Ok(false) => {
                    cache.forget_baseline(path);
                }
                Err(e) => failed.push(RestoreSkip {
                    path: rel(root, path),
                    reason: e.to_string(),
                }),
            },
            Some(v0) => match write_text(path, v0).await {
                Ok(true) => {
                    cache.invalidate(path);
                    restored += 1;
                }
                Ok(false) => {}
                Err(e) => failed.push(RestoreSkip {
                    path: rel(root, path),
                    reason: e.to_string(),
                }),
            },
        }
    }

    RestoreResult {
        restored,
        deleted,
        skipped,
        failed,
        redo_available: false,
    }
}

/// 磁盘已经一样就不写：`restored` 和预览里的 `files` 口径一致，也不白刷
/// mtime 去惊动 watcher / 增量构建。返回是否真写了。
async fn write_text(path: &Path, content: &str) -> std::io::Result<bool> {
    if let Ok(disk) = tokio::fs::read(path).await
        && disk == content.as_bytes()
    {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(path, content.as_bytes()).await?;
    Ok(true)
}

async fn remove_file(path: &Path) -> std::io::Result<bool> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use riot_runtime::MemoryFileState;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("临时目录")
    }

    fn blob(s: &str) -> FileEntry {
        FileEntry::Blob {
            hash: hash_bytes(s.as_bytes()),
        }
    }

    fn text(s: &str) -> FileEntry {
        FileEntry::Text { content: s.into() }
    }

    fn blob_count(ck: &Path) -> usize {
        std::fs::read_dir(blobs_dir(ck))
            .map(|rd| rd.flatten().count())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn 拍照能认出文本缺失和过大() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let text_file = dir.path().join("a.rs");
        let gone = dir.path().join("gone.rs");
        let big = dir.path().join("big.bin");
        tokio::fs::write(&text_file, "hello\n").await.unwrap();
        tokio::fs::write(&big, vec![b'x'; MAX_SNAPSHOT_BYTES + 8])
            .await
            .unwrap();

        let snap = capture(&ck, [text_file.clone(), gone.clone(), big.clone()]).await;
        assert_eq!(snap.get(&text_file), Some(&blob("hello\n")));
        assert_eq!(
            read_blob(&ck, &hash_bytes(b"hello\n")).unwrap(),
            "hello\n",
            "正文要真的在 blob 库里"
        );
        assert_eq!(snap.get(&gone), Some(&FileEntry::Missing));
        assert_eq!(
            snap.get(&big),
            Some(&FileEntry::Skipped {
                reason: "too_large".into()
            })
        );
        assert_eq!(blob_count(&ck), 1, "缺失和过大的不占 blob");
    }

    #[tokio::test]
    async fn 二进制按开头nul跳过() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let path = dir.path().join("pic.png");
        tokio::fs::write(&path, [0x89, 0x50, 0x4e, 0x47, 0x00, 0x01])
            .await
            .unwrap();
        let snap = capture(&ck, [path.clone()]).await;
        assert_eq!(
            snap.get(&path),
            Some(&FileEntry::Skipped {
                reason: "binary".into()
            })
        );
    }

    #[tokio::test]
    async fn 同一份内容只存一个blob() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let a = dir.path().join("a.rs");
        let b = dir.path().join("b.rs");
        tokio::fs::write(&a, "same\n").await.unwrap();
        tokio::fs::write(&b, "same\n").await.unwrap();

        let s1 = capture(&ck, [a.clone(), b.clone()]).await;
        let s2 = capture(&ck, [a.clone(), b.clone()]).await;
        assert_eq!(s1, s2, "内容没变，两次切片一字不差");
        assert_eq!(
            blob_count(&ck),
            1,
            "两个文件、两次切片、同一份内容 = 一个 blob"
        );

        tokio::fs::write(&a, "changed\n").await.unwrap();
        let s3 = capture(&ck, [a.clone(), b.clone()]).await;
        assert_eq!(blob_count(&ck), 2, "只有变了的内容多占一个 blob");
        assert_eq!(s3.get(&a), Some(&blob("changed\n")));
        assert_eq!(s3.get(&b), Some(&blob("same\n")));
    }

    #[tokio::test]
    async fn 写回切片内修改新建删除() {
        let dir = tmp();
        let root = dir.path();
        let ck = dir_of(root, "s1");
        let edited = root.join("a.rs");
        let created = root.join("n.rs");
        let deleted = root.join("g.rs");
        tokio::fs::write(&edited, "old\n").await.unwrap();
        tokio::fs::write(&deleted, "keep\n").await.unwrap();

        let snap = capture(&ck, [edited.clone(), deleted.clone()]).await;

        tokio::fs::write(&edited, "new\n").await.unwrap();
        tokio::fs::write(&created, "fresh\n").await.unwrap();
        tokio::fs::remove_file(&deleted).await.unwrap();

        let cache = MemoryFileState::shared();
        cache.note_baseline(edited.clone(), Some("v0\n".into()));
        cache.note_baseline(created.clone(), None);
        cache.note_baseline(deleted.clone(), Some("keep\n".into()));

        let report = apply(&ck, &snap, &cache.baselines(), cache.as_ref(), root).await;
        assert_eq!(report.failed.len(), 0, "{report:?}");
        assert_eq!(tokio::fs::read_to_string(&edited).await.unwrap(), "old\n");
        assert!(!created.exists(), "切片之后新建的文件应删掉");
        assert_eq!(tokio::fs::read_to_string(&deleted).await.unwrap(), "keep\n");
        assert!(
            cache.baselines().iter().all(|(p, _)| p != &created),
            "切片之后才出现的新建文件基线要摘掉"
        );
    }

    #[tokio::test]
    async fn 老格式内联正文照样能写回和比对() {
        let dir = tmp();
        let root = dir.path();
        let ck = dir_of(root, "s1");
        let a = root.join("a.rs");
        tokio::fs::write(&a, "now\n").await.unwrap();
        let snap = FileSnapshot {
            files: vec![SnapFile {
                path: a.clone(),
                entry: text("old\n"),
            }],
            ..Default::default()
        };

        let p = preview("u1", &snap, &[], None, root).await;
        assert_eq!(p.files, 1, "内联正文和磁盘不同，算一个要改的");

        let cache = MemoryFileState::shared();
        let report = apply(&ck, &snap, &[], cache.as_ref(), root).await;
        assert_eq!(report.failed.len(), 0, "{report:?}");
        assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "old\n");
        assert!(
            text("old\n").same_as(&blob("old\n")),
            "老格式和 blob 条目按哈希等价"
        );
    }

    #[tokio::test]
    async fn blob丢了写回报失败不装成功() {
        let dir = tmp();
        let root = dir.path();
        let ck = dir_of(root, "s1");
        let a = root.join("a.rs");
        tokio::fs::write(&a, "now\n").await.unwrap();
        let snap = FileSnapshot {
            files: vec![SnapFile {
                path: a.clone(),
                entry: blob("never-stored\n"),
            }],
            ..Default::default()
        };
        let cache = MemoryFileState::shared();
        let report = apply(&ck, &snap, &[], cache.as_ref(), root).await;
        assert_eq!(report.restored, 0);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].reason, "blob_missing");
        assert_eq!(
            tokio::fs::read_to_string(&a).await.unwrap(),
            "now\n",
            "写不回去就别动"
        );
    }

    #[tokio::test]
    async fn 切片外的文件回到会话v0() {
        let dir = tmp();
        let root = dir.path();
        let ck = dir_of(root, "s1");
        let later = root.join("later.rs");
        tokio::fs::write(&later, "after-c\n").await.unwrap();

        let cache = MemoryFileState::shared();
        cache.note_baseline(later.clone(), Some("v0\n".into()));

        let snap = FileSnapshot::default();
        let report = apply(&ck, &snap, &cache.baselines(), cache.as_ref(), root).await;
        assert_eq!(report.failed.len(), 0);
        assert_eq!(tokio::fs::read_to_string(&later).await.unwrap(), "v0\n");
        assert!(
            cache.baselines().iter().any(|(p, _)| p == &later),
            "会话开始就有的文件基线保留，改动栏会发现它回到了 v0"
        );
    }

    #[tokio::test]
    async fn 脏检查对着head() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let path = dir.path().join("a.rs");
        tokio::fs::write(&path, "done\n").await.unwrap();
        let head = capture(&ck, [path.clone()]).await;
        assert!(!is_dirty(Some(&head), &[(path.clone(), Some("v0\n".into()))]).await);

        tokio::fs::write(&path, "hand\n").await.unwrap();
        assert!(is_dirty(Some(&head), &[(path.clone(), Some("v0\n".into()))]).await);
        assert!(!is_dirty(None, &[(path, Some("v0\n".into()))]).await);
    }

    #[test]
    fn 落盘能读回且列出用户切片() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let snap = FileSnapshot {
            files: vec![SnapFile {
                path: PathBuf::from("/work/a.rs"),
                entry: blob("x\n"),
            }],
            ..Default::default()
        };
        save_snapshot(&slice_path(&ck, "u1"), &snap).unwrap();
        save_snapshot(&head_path(&ck), &FileSnapshot::default()).unwrap();
        push_redo(&ck, &RedoDump::default()).unwrap();
        std::fs::create_dir_all(blobs_dir(&ck)).unwrap();

        assert_eq!(load_snapshot(&slice_path(&ck, "u1")).unwrap(), snap);
        assert_eq!(
            list_ids(&ck),
            vec!["u1".to_string()],
            "head / redo / blobs 目录都不算提问切片"
        );
        assert!(redo_available(&ck));
        clear_redo(&ck);
        assert!(!redo_available(&ck));
        remove_all(&ck);
        assert!(!ck.exists(), "删会话要把整个检查点目录摘掉");
    }

    #[test]
    fn 连续回退压栈_前进只弹一层() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let dump = |tag: &str| RedoDump {
            files: FileSnapshot {
                files: vec![SnapFile {
                    path: PathBuf::from("/work/a.rs"),
                    entry: blob(tag),
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        push_redo(&ck, &dump("first")).unwrap();
        push_redo(&ck, &dump("second")).unwrap();
        assert!(redo_available(&ck));
        let popped = pop_redo(&ck).expect("有一层");
        assert_eq!(
            popped.files.get(Path::new("/work/a.rs")),
            Some(&blob("second"))
        );
        assert!(redo_available(&ck), "更早那层还在");
        let popped = pop_redo(&ck).expect("还有一层");
        assert_eq!(
            popped.files.get(Path::new("/work/a.rs")),
            Some(&blob("first"))
        );
        assert!(!redo_available(&ck));
    }

    #[test]
    fn 老格式单对象redo仍能读成一层() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        std::fs::create_dir_all(&ck).unwrap();
        let one = RedoDump::default();
        write_json(&redo_path(&ck), &one).unwrap();
        assert!(redo_available(&ck));
        assert!(pop_redo(&ck).is_some());
        assert!(!redo_available(&ck));
    }

    #[test]
    fn 读不懂的redo弹一次就清掉() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        std::fs::create_dir_all(&ck).unwrap();
        std::fs::write(redo_path(&ck), "{not json").unwrap();
        assert!(redo_available(&ck), "文件在就先说有，交给 pop 去判");
        assert!(pop_redo(&ck).is_none());
        assert!(
            !redo_available(&ck),
            "坏文件必须删掉，否则界面一直画前进、点了一直失败"
        );
    }

    #[test]
    fn 撤回删切片() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        save_snapshot(&slice_path(&ck, "u1"), &FileSnapshot::default()).unwrap();
        save_snapshot(&slice_path(&ck, "u2"), &FileSnapshot::default()).unwrap();
        remove_slice(&ck, "u1");
        remove_slice(&ck, "never-there");
        assert_eq!(list_ids(&ck), vec!["u2".to_string()]);
    }

    #[test]
    fn 基线v0走blob并能解析回来() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let baselines = vec![
            (PathBuf::from("/work/a.rs"), Some("v0\n".to_owned())),
            (PathBuf::from("/work/n.rs"), None),
        ];
        let refs = store_baselines(&ck, &baselines);
        assert_eq!(refs.len(), 2);
        assert_eq!(
            refs[0].before.as_deref(),
            Some(hash_bytes(b"v0\n").as_str())
        );
        assert_eq!(refs[1].before, None);
        assert_eq!(resolve_baselines(&ck, &refs), baselines);

        // blob 没了的那条跳过，不能补一个错的 v0。
        std::fs::remove_file(blob_path(&ck, &hash_bytes(b"v0\n"))).unwrap();
        assert_eq!(
            resolve_baselines(&ck, &refs),
            vec![(PathBuf::from("/work/n.rs"), None)]
        );
    }

    #[test]
    fn gc只删没人引用的blob() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let h_slice = store_blob(&ck, b"in slice\n").unwrap();
        let h_head = store_blob(&ck, b"in head\n").unwrap();
        let h_redo = store_blob(&ck, b"in redo\n").unwrap();
        let h_v0 = store_blob(&ck, b"redo v0\n").unwrap();
        let h_orphan = store_blob(&ck, b"orphan\n").unwrap();
        std::fs::write(blobs_dir(&ck).join(format!("{h_orphan}.tmp")), b"half").unwrap();

        let snap = |hash: &str| FileSnapshot {
            files: vec![SnapFile {
                path: PathBuf::from("/work/a.rs"),
                entry: FileEntry::Blob {
                    hash: hash.to_owned(),
                },
            }],
            ..Default::default()
        };
        save_snapshot(&slice_path(&ck, "u1"), &snap(&h_slice)).unwrap();
        save_snapshot(&head_path(&ck), &snap(&h_head)).unwrap();
        push_redo(
            &ck,
            &RedoDump {
                files: snap(&h_redo),
                baselines: vec![BaselineRef {
                    path: PathBuf::from("/work/b.rs"),
                    before: Some(h_v0.clone()),
                }],
                ..Default::default()
            },
        )
        .unwrap();

        gc(&ck);

        for h in [&h_slice, &h_head, &h_redo, &h_v0] {
            assert!(blob_path(&ck, h).is_file(), "有人引用的不能删：{h}");
        }
        assert!(!blob_path(&ck, &h_orphan).is_file(), "孤儿要删");
        assert_eq!(blob_count(&ck), 4, "半截临时文件也要清");
    }

    #[test]
    fn 有读不懂的json时gc整轮放弃() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let h_orphan = store_blob(&ck, b"orphan\n").unwrap();
        std::fs::write(slice_path(&ck, "u1"), "{broken").unwrap();

        gc(&ck);

        assert!(
            blob_path(&ck, &h_orphan).is_file(),
            "一个 JSON 读不出来就不知道谁被引用，宁可漏删也不能误删"
        );
    }

    #[tokio::test]
    async fn 磁盘已一致的文件不重写也不计数() {
        let dir = tmp();
        let root = dir.path();
        let ck = dir_of(root, "s1");
        let same = root.join("same.rs");
        let diff = root.join("diff.rs");
        tokio::fs::write(&same, "x\n").await.unwrap();
        tokio::fs::write(&diff, "y\n").await.unwrap();
        store_blob(&ck, b"x\n").unwrap();
        let snap = FileSnapshot {
            files: vec![
                SnapFile {
                    path: same.clone(),
                    entry: blob("x\n"),
                },
                SnapFile {
                    path: diff.clone(),
                    entry: blob("x\n"),
                },
            ],
            ..Default::default()
        };
        let before = std::fs::metadata(&same).unwrap().modified().unwrap();
        let cache = MemoryFileState::shared();
        let report = apply(&ck, &snap, &[], cache.as_ref(), root).await;
        assert_eq!(report.restored, 1, "只有真变了的那个算写回：{report:?}");
        assert_eq!(
            std::fs::metadata(&same).unwrap().modified().unwrap(),
            before
        );
        assert_eq!(tokio::fs::read_to_string(&diff).await.unwrap(), "x\n");
    }

    #[test]
    fn 非法id不会写出路径穿越() {
        let dir = tmp();
        let ck = dir_of(dir.path(), "s1");
        let path = slice_path(&ck, "../evil");
        assert_eq!(path.file_name().unwrap(), "_.json");
    }

    #[tokio::test]
    async fn 预览会计切片外和跳过() {
        let dir = tmp();
        let root = dir.path();
        let a = root.join("a.rs");
        let later = root.join("later.rs");
        tokio::fs::write(&a, "now\n").await.unwrap();
        tokio::fs::write(&later, "d\n").await.unwrap();

        let snap = FileSnapshot {
            files: vec![
                SnapFile {
                    path: a.clone(),
                    entry: blob("c\n"),
                },
                SnapFile {
                    path: root.join("pic.png"),
                    entry: FileEntry::Skipped {
                        reason: "binary".into(),
                    },
                },
            ],
            ..Default::default()
        };
        let current = vec![(a, Some("v0\n".into())), (later, None)];
        let p = preview("u1", &snap, &current, None, root).await;
        assert_eq!(p.files, 2);
        assert_eq!(p.after_slice, 1);
        assert_eq!(p.skipped.len(), 1);
        assert!(!p.dirty);
    }
}
