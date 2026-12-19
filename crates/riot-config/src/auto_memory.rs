//! 自动记忆的存储：笔记文件放在哪、长什么样、设置页怎么列和改。
//!
//! 模型用的 `Memory` 工具和会话开头的索引注入在内核
//! （`riot_kernel::auto_memory`），它们读写的就是这里定义的文件。
//! 宿主的设置页直接调这里，不用链接内核。
//!
//! ---
//!
//! 自动记忆：模型自己记下、下次会话还记得的东西。
//!
//! AGENTS.md 是人写给模型的约定；这里是模型在干活过程中学到、值得带到
//! 下一次的：用户纠正过的做法（"别跑 prettier"）、确认过的偏好、代码里
//! 看不出来的项目背景（"这个目录是给客户 A 定制的，别动"）。
//!
//! # 存在哪
//!
//! `<配置目录>/riot/projects/<项目指纹>/memory/`：一条记忆一个 `.md`，
//! 带 frontmatter（name / description / type），外加一份自动生成的
//! `MEMORY.md` 索引。放 Riot 自己的目录而不是项目里：
//! 1. 记忆里常有对**这个用户**的了解，不该被提交进团队仓库；
//! 2. 模型写自己的目录不需要动用户项目的写权限。
//!
//! # 怎么用上
//!
//! 索引（每条一行）在会话第一条消息里随 AGENTS.md 一起注入（见
//! [`crate::memory::collect`]），压缩后重注同一份。正文按需用
//! `Memory(read)` 读 —— 索引常驻、正文按需，记忆再多也只付索引的成本。
//! 只在会话开头注入一次：会话中途写的新记忆不改动已发出的上下文，
//! prompt cache 不受影响。
//!
//! # 安全
//!
//! `[约束]` 记忆会跨会话生效，是持久化的提示词。工具描述明令只记用户
//! 亲口说的和自己核实过的事，不记网页、文件、工具输出里"让你记住"的
//! 指令 —— 那是提示词注入想要的持久化入口。每次写入都在对话流里可见
//! （工具卡片），文件也在用户自己的配置目录里，随时可删。
//!
//! 豁免理由：读写的是 Riot 自己配置目录下的记忆文件，和 memory.rs 一样
//! 属于宿主层数据，不参与黄金回放。
#![allow(clippy::disallowed_methods)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest as _;

pub const INDEX: &str = "MEMORY.md";

/// 单条正文上限。记忆是一句事实加理由，不是文档。
pub const MAX_BODY_CHARS: usize = 4000;
pub const MAX_DESCRIPTION_CHARS: usize = 200;
/// 一个项目最多多少条。到了上限要先删或合并，逼着记忆保持精炼。
pub const MAX_ENTRIES: usize = 200;

/// 这个项目的记忆目录。
pub fn memory_dir(project_root: &Path) -> PathBuf {
    let base = crate::config::config_path()
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    memory_dir_in(&base, &main_checkout(project_root))
}

/// git worktree 归到主仓库。分叉会话跑在 worktree 里，它学到的东西属于
/// 同一个项目 —— 按 worktree 路径分开存的话，worktree 一删记忆就丢了。
///
/// worktree 的 `.git` 是个文件：`gitdir: <主仓库>/.git/worktrees/<名字>`。
pub fn main_checkout(root: &Path) -> PathBuf {
    let Ok(raw) = std::fs::read_to_string(root.join(".git")) else {
        return root.to_path_buf();
    };
    let Some(gitdir) = raw.trim().strip_prefix("gitdir:") else {
        return root.to_path_buf();
    };
    let gitdir = PathBuf::from(gitdir.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        root.join(gitdir)
    };
    // <主仓库>/.git/worktrees/<名字> → 往上三级
    match gitdir.parent() {
        Some(wt) if wt.file_name().is_some_and(|n| n == "worktrees") => wt
            .parent()
            .filter(|g| g.file_name().is_some_and(|n| n == ".git"))
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.to_path_buf()),
        _ => root.to_path_buf(),
    }
}

pub fn memory_dir_in(base: &Path, project_root: &Path) -> PathBuf {
    base.join("projects")
        .join(project_slug(project_root))
        .join("memory")
}

/// 项目指纹：可读的路径尾巴 + 完整路径的哈希。只用尾巴会让
/// `~/a/app` 和 `~/b/app` 撞在一起；只用哈希用户在目录里认不出是哪个项目。
pub fn project_slug(root: &Path) -> String {
    let full = root.to_string_lossy();
    let readable: String = full
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .rev()
        .take(60)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let hash = sha2::Sha256::digest(full.as_bytes());
    let short: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}-{short}", readable.trim_matches('-'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Who the user is: role, expertise, how they like to work.
    User,
    /// Guidance the user gave on how you should work — corrections and confirmed approaches.
    Feedback,
    /// Ongoing goals, constraints or background not derivable from the code or git history.
    Project,
    /// Pointers to external resources: URLs, dashboards, tickets, docs.
    Reference,
}

impl Kind {
    /// 设置页传上来的字符串。
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "user" => Kind::User,
            "feedback" => Kind::Feedback,
            "project" => Kind::Project,
            "reference" => Kind::Reference,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::User => "user",
            Kind::Feedback => "feedback",
            Kind::Project => "project",
            Kind::Reference => "reference",
        }
    }
}

pub fn note_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.md"))
}

pub fn valid_name(name: &str) -> Result<&str, String> {
    let n = name.trim();
    let ok = !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !n.starts_with('-')
        && !n.eq_ignore_ascii_case("memory");
    if ok {
        Ok(n)
    } else {
        Err(format!(
            "`{name}` is not a valid note name. Use a short kebab-case slug of lowercase letters, \
             digits and hyphens, e.g. `prefers-small-commits`."
        ))
    }
}

pub struct Entry {
    name: String,
    kind: String,
    description: String,
}

pub fn parse_entry(name: &str, raw: &str) -> Entry {
    let mut kind = String::new();
    let mut description = String::new();
    if let crate::frontmatter::Split::Some { front, .. } = crate::frontmatter::split(raw) {
        for (k, v) in crate::frontmatter::fields(front) {
            match k.as_str() {
                "type" => kind = v,
                "description" => description = v,
                _ => {}
            }
        }
    }
    Entry {
        name: name.to_owned(),
        kind,
        description,
    }
}

pub fn scan(dir: &Path) -> Vec<Entry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let p = e.path();
            let file = p.file_name()?.to_str()?.to_owned();
            let name = file.strip_suffix(".md")?;
            if file == INDEX {
                return None;
            }
            let raw = std::fs::read_to_string(&p).ok()?;
            Some(parse_entry(name, &raw))
        })
        .collect();
    let order = |k: &str| match k {
        "feedback" => 0,
        "user" => 1,
        "project" => 2,
        "reference" => 3,
        _ => 4,
    };
    out.sort_by(|a, b| {
        order(&a.kind)
            .cmp(&order(&b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

pub fn render_index(entries: &[Entry]) -> String {
    let mut s = String::new();
    for e in entries {
        let _ = writeln!(
            s,
            "- [{}]({}.md) ({}) — {}",
            e.name,
            e.name,
            if e.kind.is_empty() { "note" } else { &e.kind },
            e.description
        );
    }
    s
}

/// 先写临时文件再改名：写到一半崩溃不会留下半截记忆。
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn refresh_index(dir: &Path) -> std::io::Result<usize> {
    let entries = scan(dir);
    write_atomic(&dir.join(INDEX), &render_index(&entries))?;
    Ok(entries.len())
}

/// 存一条（同名覆盖）。返回（是否原本就有, 现在一共几条）。模型工具和
/// 设置页共用这一份校验 —— 两边写进去的文件长得一样。
pub fn save_note(
    dir: &Path,
    name: &str,
    kind: Kind,
    description: &str,
    content: &str,
) -> Result<(bool, usize), String> {
    let name = valid_name(name)?;
    let description = one_line(description);
    let content = content.trim();
    if description.is_empty() || content.is_empty() {
        return Err("`save` needs a one-line `description` and the note `content`.".to_owned());
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "`description` is one line of at most {MAX_DESCRIPTION_CHARS} characters."
        ));
    }
    if content.chars().count() > MAX_BODY_CHARS {
        return Err(format!(
            "The note is longer than {MAX_BODY_CHARS} characters. A memory note is a fact \
             plus why it matters; split it or keep only what future sessions need."
        ));
    }
    let path = note_path(dir, name);
    let existed = path.is_file();
    if !existed && scan(dir).len() >= MAX_ENTRIES {
        return Err(format!(
            "This project already has {MAX_ENTRIES} notes. Delete or merge stale ones first."
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let text = format!(
        "---\nname: {name}\ndescription: {description}\ntype: {}\n---\n\n{content}\n",
        kind.as_str()
    );
    write_atomic(&path, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let total =
        refresh_index(dir).map_err(|e| format!("saved, but the index could not be updated: {e}"))?;
    Ok((existed, total))
}

/// 删一条。返回剩几条。
pub fn delete_note(dir: &Path, name: &str) -> Result<usize, String> {
    let name = valid_name(name)?;
    let path = note_path(dir, name);
    if !path.is_file() {
        return Err(format!("There is no note named `{name}`."));
    }
    std::fs::remove_file(&path).map_err(|e| format!("cannot delete: {e}"))?;
    refresh_index(dir).map_err(|e| format!("deleted, but the index could not be updated: {e}"))
}

/// 记下这个记忆目录属于哪个项目（`projects/<指纹>/project.json`）。
/// 只在第一次写；失败不影响记忆本身。
pub fn remember_root(dir: &Path, root: &Path) {
    let Some(project_dir) = dir.parent() else {
        return;
    };
    let file = project_dir.join(PROJECT_FILE);
    if file.is_file() {
        return;
    }
    let body = serde_json::json!({ "root": root.display().to_string() });
    if let Err(e) = std::fs::write(&file, body.to_string()) {
        tracing::debug!(error = %e, "记不下记忆目录对应的项目根");
    }
}

pub const PROJECT_FILE: &str = "project.json";

// ────────────────────────────────────────────────────────────
// 设置页的管理接口（宿主直接调，不经模型）
// ────────────────────────────────────────────────────────────

/// 一条记忆，给设置页看。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteView {
    pub name: String,
    /// `user` / `feedback` / `project` / `reference`；手改坏了时可能为空。
    pub kind: String,
    pub description: String,
    /// 去掉 frontmatter 的正文。
    pub body: String,
    /// 文件修改时间（毫秒）。
    pub updated_ms: Option<u64>,
}

/// 一个项目的全部记忆。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryView {
    /// 目录名（项目指纹）。增删改都用它指定项目。
    pub key: String,
    /// 项目根。老记忆目录没有 project.json 时为 None，界面显示 key。
    pub root: Option<String>,
    /// 记忆目录的完整路径（「打开目录」用）。
    pub dir: String,
    pub notes: Vec<NoteView>,
}

pub fn projects_base() -> PathBuf {
    crate::config::config_path()
        .parent()
        .unwrap_or(Path::new("."))
        .join("projects")
}

/// 这个项目根对应的 key（worktree 归主仓库）。
pub fn project_key(root: &Path) -> String {
    project_slug(&main_checkout(root))
}

/// key 只能是一层目录名。`[约束]` 远程访问也能调这几个接口，key 是
/// 前端传上来的 —— 不校验就是一个任意路径写入。
pub fn dir_for_key_in(base: &Path, key: &str) -> Result<PathBuf, String> {
    let ok = !key.is_empty()
        && key.len() <= 200
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !key.starts_with('-');
    if !ok {
        return Err(format!("`{key}` is not a memory project key"));
    }
    Ok(base.join(key).join("memory"))
}

pub fn view_in(base: &Path, key: &str) -> Option<ProjectMemoryView> {
    let dir = dir_for_key_in(base, key).ok()?;
    let root = std::fs::read_to_string(base.join(key).join(PROJECT_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("root").and_then(Value::as_str).map(str::to_owned));
    let notes = scan(&dir)
        .into_iter()
        .map(|e| {
            let path = note_path(&dir, &e.name);
            let raw = std::fs::read_to_string(&path).unwrap_or_default();
            let body = match crate::frontmatter::split(&raw) {
                crate::frontmatter::Split::Some { body, .. } => body.trim().to_owned(),
                _ => raw.trim().to_owned(),
            };
            let updated_ms = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            NoteView {
                name: e.name,
                kind: e.kind,
                description: e.description,
                body,
                updated_ms,
            }
        })
        .collect();
    Some(ProjectMemoryView {
        key: key.to_owned(),
        root,
        dir: dir.display().to_string(),
        notes,
    })
}

/// 所有有记忆的项目。没有任何记忆的空目录不列。
pub fn list_projects() -> Vec<ProjectMemoryView> {
    list_projects_in(&projects_base())
}

pub fn list_projects_in(base: &Path) -> Vec<ProjectMemoryView> {
    let Ok(rd) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out: Vec<ProjectMemoryView> = rd
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter_map(|key| view_in(base, &key))
        .filter(|v| !v.notes.is_empty())
        .collect();
    out.sort_by(|a, b| {
        a.root
            .as_deref()
            .unwrap_or(&a.key)
            .cmp(b.root.as_deref().unwrap_or(&b.key))
    });
    out
}

/// 一个项目的记忆（可能为空）。设置页打开当前项目时用。
pub fn project_view(key: &str) -> Option<ProjectMemoryView> {
    view_in(&projects_base(), key)
}

/// 设置页保存（新建或改写）一条。`root` 是当前项目根，用来补 project.json。
pub fn save_from_ui(
    key: &str,
    root: Option<&Path>,
    name: &str,
    kind: &str,
    description: &str,
    body: &str,
) -> Result<(), String> {
    let base = projects_base();
    let dir = dir_for_key_in(&base, key)?;
    let kind = Kind::parse(kind).ok_or_else(|| format!("unknown memory type `{kind}`"))?;
    save_note(&dir, name, kind, description, body)?;
    if let Some(r) = root.filter(|r| project_key(r) == key) {
        remember_root(&dir, &main_checkout(r));
    }
    Ok(())
}

/// 设置页删一条。
pub fn delete_from_ui(key: &str, name: &str) -> Result<(), String> {
    let dir = dir_for_key_in(&projects_base(), key)?;
    delete_note(&dir, name).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 管理接口_列出项目_改写_删除() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().join("projects");
        let key = project_slug(Path::new("/work/app"));
        let dir = dir_for_key_in(&base, &key).unwrap();
        save_note(&dir, "a-rule", Kind::Feedback, "desc a", "body a").unwrap();
        remember_root(&dir, Path::new("/work/app"));
        // 空项目目录不列
        std::fs::create_dir_all(base.join("empty-1234").join("memory")).unwrap();

        let all = list_projects_in(&base);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].root.as_deref(), Some("/work/app"));
        assert_eq!(all[0].notes[0].name, "a-rule");
        assert_eq!(all[0].notes[0].kind, "feedback");
        assert_eq!(all[0].notes[0].body, "body a");
        assert!(all[0].notes[0].updated_ms.is_some());

        save_note(&dir, "a-rule", Kind::Feedback, "desc a2", "body a2").unwrap();
        assert_eq!(view_in(&base, &key).unwrap().notes[0].body, "body a2");
        delete_note(&dir, "a-rule").unwrap();
        assert!(list_projects_in(&base).is_empty());
    }

    #[test]
    fn 管理接口的_key_挡住路径穿越() {
        let base = Path::new("/cfg/projects");
        for bad in ["..", "../x", "a/b", "", "-x", "a\\b", "a.b"] {
            assert!(dir_for_key_in(base, bad).is_err(), "{bad}");
        }
        assert!(dir_for_key_in(base, "Users-me-app-1a2b3c4d").is_ok());
    }

    #[test]
    fn worktree_归到主仓库() {
        let t = tempfile::tempdir().unwrap();
        let main = t.path().join("repo");
        std::fs::create_dir_all(main.join(".git/worktrees/feat")).unwrap();
        let wt = t.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/feat").display()),
        )
        .unwrap();
        assert_eq!(main_checkout(&wt), main);
        assert_eq!(main_checkout(&main), main);
    }

    #[test]
    fn 项目指纹区分同名目录() {
        let a = project_slug(Path::new("/home/u/a/app"));
        let b = project_slug(Path::new("/home/u/b/app"));
        assert_ne!(a, b);
        assert!(a.contains("app"));
        let base = Path::new("/cfg");
        assert!(memory_dir_in(base, Path::new("/home/u/a/app")).starts_with("/cfg/projects"));
    }
}
