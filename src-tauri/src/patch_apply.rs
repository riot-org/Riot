//! 回答里 ```diff 补丁块的「应用到文件」（前端 components/PatchApply.tsx）。
//!
//! 补丁是模型写的，用户点一下就落到项目文件上 —— 所以先过两道关：
//!
//! - **路径不出项目**：补丁里每个目标路径都必须是相对路径、不含 `..`、
//!   拼到项目根上之后还在项目根下面（符号链接按真实位置算）。模型被网页
//!   内容带偏写出 `../../.ssh/authorized_keys`，这里就拦下。
//! - **整体能应用才应用**：先 `--check`，有一块对不上就一个文件都不动。
//!
//! 应用交给 `git apply`：它不在仓库里也能用（就当 `patch`），能容忍行号
//! 偏移（模型写的 `@@` 行号常常不准），`--recount` 再把块头的行数纠正过来。
//! 撤销就是反向应用同一份补丁。
//!
//! 标准规则不行时再加 `--unidiff-zero` 试一次。模型写补丁常常改完一行就
//! 收尾，块里改动行后面没有上下文；git 会把这种块理解成"改的是文件末尾"，
//! 非要贴在文件最后才肯应用 —— 改的是第 3 行就报 "patch does not apply"。
//! `--unidiff-zero` 去掉这个推断，按行号附近找。先严格后宽松：标准写法的
//! 补丁仍走标准规则；宽松那次照样要求整份都对得上。

#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum PatchOutcome {
    /// 应用（或撤销）成功，改了这些文件（相对项目根）。
    Applied { files: Vec<String> },
    /// 正向应用不上，但反向能 —— 这份补丁已经在文件里了。
    AlreadyApplied { files: Vec<String> },
    /// 应用不上。`reason` 是 git 的原话（截短），给用户看哪一块对不上。
    Failed { reason: String },
}

/// 补丁里的目标文件（新旧路径都算，`/dev/null` 除外），以及要剥掉几层前缀。
///
/// `diff --git a/x b/x`、`--- a/x` / `+++ b/x` 是 git 的写法，剥一层；模型
/// 也常写 `--- src/x.ts` 不带前缀，那就不剥 —— 不然 `src/` 被当成前缀吃掉。
pub fn targets(patch: &str) -> Result<(Vec<String>, u8), String> {
    let mut raw: Vec<String> = Vec::new();
    for line in patch.lines() {
        let path = if let Some(rest) = line.strip_prefix("+++ ") {
            rest
        } else if let Some(rest) = line.strip_prefix("--- ") {
            rest
        } else {
            continue;
        };
        // `--- a/x\t2024-…` 这种带时间戳的写法：路径到制表符为止。
        let path = path.split('\t').next().unwrap_or("").trim();
        if path.is_empty() || path == "/dev/null" {
            continue;
        }
        raw.push(path.to_owned());
    }
    if raw.is_empty() {
        return Err("no file headers".into());
    }
    let prefixed = raw.iter().all(|p| p.starts_with("a/") || p.starts_with("b/"));
    let strip = if prefixed { 1 } else { 0 };
    let mut files: Vec<String> = raw
        .into_iter()
        .map(|p| if prefixed { p[2..].to_owned() } else { p })
        .collect();
    files.sort();
    files.dedup();
    Ok((files, strip))
}

/// 目标路径必须落在项目根下面。
fn check_paths(root: &Path, files: &[String]) -> Result<(), String> {
    let root_real = root.canonicalize().map_err(|e| format!("project root: {e}"))?;
    for f in files {
        let p = Path::new(f);
        if p.is_absolute()
            || p.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir))
        {
            return Err(format!("path outside the project: {f}"));
        }
        // 文件可能还不存在（新建）：找到最近一个存在的祖先，看它的真实位置。
        let mut probe: PathBuf = root.join(p);
        while !probe.exists() {
            match probe.parent() {
                Some(parent) => probe = parent.to_path_buf(),
                None => break,
            }
        }
        let real = probe.canonicalize().map_err(|e| format!("{f}: {e}"))?;
        if !real.starts_with(&root_real) {
            return Err(format!("path outside the project: {f}"));
        }
    }
    Ok(())
}

fn git_apply(root: &Path, patch: &str, strip: u8, directory: Option<&str>, extra: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(root)
        // 不许 git 顺手改换行：Windows 版默认开着 core.autocrlf，写出来的文件
        // 会被换成 CRLF —— 用户文件原来是什么换行就该还是什么。
        .args(["-c", "core.autocrlf=false"])
        .arg("apply")
        .arg(format!("-p{strip}"))
        .args(["--recount", "--whitespace=nowarn", "--ignore-whitespace"])
        .args(extra);
    if let Some(dir) = directory {
        cmd.arg(format!("--directory={dir}"));
    }
    cmd.arg("-")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot run git: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // 补丁末尾没换行时 git 会报 "corrupt patch"。
        let mut body = patch.to_owned();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        stdin.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr);
        let short: String = msg.lines().take(4).collect::<Vec<_>>().join("\n");
        Err(if short.is_empty() { "git apply failed".into() } else { short })
    }
}

/// 项目根在仓库里的哪个子目录（`git rev-parse --show-prefix`）。
///
/// 在仓库里，`git apply` 的路径是相对**仓库顶层**的；而模型写的路径相对
/// 项目根。项目根是仓库的子目录时，要用 `--directory` 把这段前缀补上。
/// 不在仓库里返回 None（那时 `git apply` 就按当前目录解释路径）。
fn repo_prefix(root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-prefix"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let p = String::from_utf8_lossy(&out.stdout).trim().trim_end_matches('/').to_owned();
    (!p.is_empty()).then_some(p)
}

/// 补丁的每一块（`@@` 开头的一段）是不是都有新增行。见 [`apply`] 里判
/// "已经应用过"那一处。
fn every_hunk_adds(patch: &str) -> bool {
    let mut hunks = 0usize;
    // 当前这一块见没见过新增行。`None` = 不在块里（文件头那几行）。
    let mut adds: Option<bool> = None;
    let mut lines = patch.lines().peekable();
    while let Some(line) = lines.next() {
        let header = line.starts_with("diff --git ")
            || (line.starts_with("--- ") && lines.peek().is_some_and(|n| n.starts_with("+++ ")));
        if line.starts_with("@@") || header {
            if adds == Some(false) {
                return false;
            }
            adds = line.starts_with("@@").then_some(false);
            hunks += usize::from(adds.is_some());
        } else if line.starts_with('+') && adds.is_some() {
            adds = Some(true);
        }
    }
    hunks > 0 && adds != Some(false)
}

/// 应用（`reverse` 时撤销）一份补丁到 `root` 下。
pub fn apply(root: &Path, patch: &str, reverse: bool) -> PatchOutcome {
    let (files, strip) = match targets(patch) {
        Ok(t) => t,
        Err(e) => return PatchOutcome::Failed { reason: e },
    };
    if let Err(e) = check_paths(root, &files) {
        return PatchOutcome::Failed { reason: e };
    }
    let dir = repo_prefix(root);
    let dir = dir.as_deref();
    let fwd: &[&'static str] = if reverse { &["-R"] } else { &[] };
    let back: &[&'static str] = if reverse { &[] } else { &["-R"] };
    // 先按标准规则试，`lenient_ok` 时不行再加 `--unidiff-zero` 试一次（见
    // lenient）。返回能用的那组参数。
    let usable = |base: &[&'static str], lenient_ok: bool| -> Result<Vec<&'static str>, String> {
        let mut first_err = None;
        for lenient in [false, true] {
            if lenient && !lenient_ok {
                break;
            }
            let mut args = base.to_vec();
            if lenient {
                args.push("--unidiff-zero");
            }
            let mut check = args.clone();
            check.push("--check");
            match git_apply(root, patch, strip, dir, &check) {
                Ok(()) => return Ok(args),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.unwrap_or_else(|| "git apply failed".into()))
    };
    match usable(fwd, true) {
        Ok(args) => match git_apply(root, patch, strip, dir, &args) {
            Ok(()) => PatchOutcome::Applied { files },
            Err(reason) => PatchOutcome::Failed { reason },
        },
        Err(reason) => {
            // 反方向能应用 = 已经是目标状态了（应用过 / 撤销过）。
            //
            // `[约束]` 这一问里，宽松规则只在每一块都有新增行时才用。宽松规则
            // 不要求改动行后面的上下文对得上：一个只删行的块，反过来就是"在前面
            // 那几行上下文之后插入"，只要前面的上下文在文件里就算能应用 ——
            // 要删的那行根本不在文件里的补丁，也会被说成"已经应用过了"。有新增
            // 行的块反过来要先在文件里找到那些行，找到了才是真的应用过。
            if !reverse && usable(back, every_hunk_adds(patch)).is_ok() {
                PatchOutcome::AlreadyApplied { files }
            } else {
                PatchOutcome::Failed { reason }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "--- a/hello.txt\n+++ b/hello.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n";

    fn project() -> tempfile::TempDir {
        let d = tempfile::tempdir().expect("tmp");
        std::fs::write(d.path().join("hello.txt"), "one\ntwo\nthree\n").expect("写");
        d
    }

    #[test]
    fn 解析目标路径和前缀层数() {
        assert_eq!(targets(PATCH).expect("ok"), (vec!["hello.txt".to_owned()], 1));
        let bare = "--- src/x.ts\n+++ src/x.ts\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(targets(bare).expect("ok"), (vec!["src/x.ts".to_owned()], 0));
        let new_file = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hi\n";
        assert_eq!(targets(new_file).expect("ok").0, vec!["new.txt".to_owned()]);
        assert!(targets("-a\n+b\n").is_err(), "没有文件头的补丁不知道改哪个文件");
    }

    #[test]
    fn 应用撤销和重复应用() {
        let d = project();
        assert_eq!(apply(d.path(), PATCH, false), PatchOutcome::Applied { files: vec!["hello.txt".into()] });
        assert_eq!(std::fs::read_to_string(d.path().join("hello.txt")).expect("读"), "one\nTWO\nthree\n");
        assert!(matches!(apply(d.path(), PATCH, false), PatchOutcome::AlreadyApplied { .. }));
        assert!(matches!(apply(d.path(), PATCH, true), PatchOutcome::Applied { .. }));
        assert_eq!(std::fs::read_to_string(d.path().join("hello.txt")).expect("读"), "one\ntwo\nthree\n");
    }

    #[test]
    fn 行号不准也能应用() {
        let d = project();
        let off = PATCH.replace("@@ -1,3 +1,3 @@", "@@ -7,9 +7,9 @@");
        assert!(matches!(apply(d.path(), &off, false), PatchOutcome::Applied { .. }));
    }

    #[test]
    fn 对不上就一个文件都不动() {
        let d = project();
        std::fs::write(d.path().join("b.txt"), "x\n").expect("写");
        let two = format!("{PATCH}--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-nope\n+y\n");
        assert!(matches!(apply(d.path(), &two, false), PatchOutcome::Failed { .. }));
        assert_eq!(std::fs::read_to_string(d.path().join("hello.txt")).expect("读"), "one\ntwo\nthree\n");
    }

    #[test]
    fn 路径出了项目就拒绝() {
        let d = project();
        let evil = "--- a/../evil.txt\n+++ b/../evil.txt\n@@ -0,0 +1 @@\n+x\n";
        assert!(matches!(apply(d.path(), evil, false), PatchOutcome::Failed { .. }));
        let abs = "--- /etc/hosts\n+++ /etc/hosts\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(matches!(apply(d.path(), abs, false), PatchOutcome::Failed { .. }));
        assert!(!d.path().parent().expect("p").join("evil.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn 符号链接指出项目也拒绝() {
        let d = project();
        let outside = tempfile::tempdir().expect("tmp");
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).expect("链接");
        let p = "--- /dev/null\n+++ b/link/x.txt\n@@ -0,0 +1 @@\n+x\n";
        assert!(matches!(apply(d.path(), p, false), PatchOutcome::Failed { .. }));
        assert!(!outside.path().join("x.txt").exists());
    }

    #[test]
    fn 改动行后面没有上下文也能应用() {
        let d = tempfile::tempdir().expect("tmp");
        std::fs::write(d.path().join("doc.md"), "# 标题\n\n第一段。\n\n第二段。\n").expect("写");
        // 前面两行上下文、后面一行没有：git 默认当成"贴在文件末尾"。
        let p = "--- a/doc.md\n+++ b/doc.md\n@@ -1,3 +1,3 @@\n # 标题\n \n-第一段。\n+第一段（改）。\n";
        assert!(matches!(apply(d.path(), p, false), PatchOutcome::Applied { .. }));
        assert_eq!(
            std::fs::read_to_string(d.path().join("doc.md")).expect("读"),
            "# 标题\n\n第一段（改）。\n\n第二段。\n"
        );
        assert!(matches!(apply(d.path(), p, false), PatchOutcome::AlreadyApplied { .. }));
        assert!(matches!(apply(d.path(), p, true), PatchOutcome::Applied { .. }));
        assert_eq!(
            std::fs::read_to_string(d.path().join("doc.md")).expect("读"),
            "# 标题\n\n第一段。\n\n第二段。\n"
        );
    }

    /// 只删行、后面没有上下文的块对不上时是"应用不上"，不是"已经应用过"。
    ///
    /// 宽松规则下这种块反过来就是"在前面的上下文之后插入"，前面的上下文在
    /// 文件里就算能应用 —— 早先因此把一份根本对不上的补丁说成了已应用。
    #[test]
    fn 只删行的块对不上不算已应用() {
        let d = tempfile::tempdir().expect("tmp");
        let body = "# T\n\npara one.\n\npara two.\n";
        std::fs::write(d.path().join("doc.md"), body).expect("写");
        let p = "--- a/doc.md\n+++ b/doc.md\n@@ -1,3 +1,2 @@\n # T\n \n-not in file.\n";
        assert!(matches!(apply(d.path(), p, false), PatchOutcome::Failed { .. }));
        assert_eq!(std::fs::read_to_string(d.path().join("doc.md")).expect("读"), body);

        assert!(!every_hunk_adds(p));
        assert!(every_hunk_adds(PATCH));
        // 两块里有一块只删行：整份都不走宽松的"已应用"判断。
        let mixed = format!("{PATCH}@@ -9,2 +9,1 @@\n x\n-y\n");
        assert!(!every_hunk_adds(&mixed));
        // 第二个文件的文件头不算进上一块；`+++` 那行也不是新增行。
        let two = format!("{PATCH}--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(every_hunk_adds(&two));
        let two_del = format!("{PATCH}--- a/b.txt\n+++ b/b.txt\n@@ -1 +0,0 @@\n-a\n");
        assert!(!every_hunk_adds(&two_del));
        assert!(!every_hunk_adds("--- a/x\n+++ b/x\n"), "没有块");
    }

    #[test]
    fn 新建文件() {
        let d = project();
        let p = "--- /dev/null\n+++ b/sub/new.txt\n@@ -0,0 +1,2 @@\n+hi\n+there\n";
        assert!(matches!(apply(d.path(), p, false), PatchOutcome::Applied { .. }));
        assert_eq!(std::fs::read_to_string(d.path().join("sub/new.txt")).expect("读"), "hi\nthere\n");
    }
}
