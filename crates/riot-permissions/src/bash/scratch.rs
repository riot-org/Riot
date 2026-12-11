//! 规划模式下，一条命令按字面要动的文件是不是"用户的东西"。
//!
//! 规划期间不改用户的文件，但要能写一次性的东西：验证假设的脚本、命令的
//! 输出、临时数据。两者的分界是**落在哪**：系统临时目录里的随便写，别处的
//! 不许动。判定由 [`super::decide::in_planning`] 调用。
//!
//! 数据来自 [`super::effects::file_effects`] —— 改动栏用来认"终端里改了哪些
//! 文件"的同一份字面分析：`>` / `>>` 的目标，`cp` / `mv` / `touch` / `tee` /
//! `rm` / `sed -i` 的路径参数。它看不懂的（变量、命令替换、控制流）整条返回
//! 空，这里也就什么都不拦 —— 那些命令照常走权限档的询问。
//!
//! `[约束]` 方向是"认得出才拦"，不是"认不出就拦"。反过来的话规划里每一条带
//! `$TMPDIR` 的命令都会被拒，而把输出存进 `"$TMPDIR/out.txt"` 正是我们要它
//! 用的写法。

use std::path::Path;

use super::effects::{FileOp, file_effects};
use crate::safety::is_plan_document;

/// 规划期间这条命令按字面要写 / 删 / 挪走的第一个**不该动**的目标。
/// `None` = 字面上没有（要么只碰临时文件和计划文件，要么看不懂）。
pub fn planning_write_target(command: &str) -> Option<String> {
    file_effects(command).into_iter().find_map(|op| match op {
        FileOp::Write(p) | FileOp::Remove(p) => (!is_fair_game(&p)).then_some(p),
        FileOp::Transfer {
            sources,
            dest,
            moves,
        } => {
            // 目标是目录时真正写的是 `目标/源文件名`，都在目标之下，判目标就够。
            if !is_fair_game(&dest) {
                Some(dest)
            } else if moves {
                // `mv src/a.rs /tmp/`：目标在临时目录，但源文件从项目里消失了。
                sources.into_iter().find(|s| !is_fair_game(s))
            } else {
                None
            }
        }
    })
}

/// 规划期间可以写的地方：临时目录里的文件，和计划文件本身。带展开的目标
/// 也放过 —— 不知道它落在哪。
fn is_fair_game(path: &str) -> bool {
    has_expansion(path) || is_scratch(path) || is_plan_document(Path::new(path))
}

/// 目标里带变量或命令替换。重定向的目标写在引号里时（`> "$TMPDIR/out.txt"`）
/// 字面分析会把 `$TMPDIR/out.txt` 原样交出来；它运行时才知道是哪个文件，
/// 按"认得出才拦"不拦。
fn has_expansion(path: &str) -> bool {
    path.contains('$') || path.contains('`')
}

/// 是不是临时目录里的路径。只认**绝对路径**：相对路径落在工作目录（项目）里，
/// `~` 开头的是家目录，都不是。
///
/// 按字面比，不解析符号链接、不看磁盘（这一层是纯函数）。按字符串比而不用
/// `Path`：命令里的路径是 shell 的写法，Windows 上 Git Bash 写的也是
/// `/tmp/x`，而 `Path::is_absolute` 在那里不认它；检查不分平台，各平台的
/// 测试才跑得到同一批用例（理由同 `safety::fold_for_match`）。
///
/// 带 `..` 的一律不认 —— `/tmp/../Users/me/proj/a.rs` 字面上以 `/tmp` 开头。
///
/// 公开给别的写盘工具用（截图的 `save_to`）：规划期间"哪里算可以随便写"
/// 全应用只有这一份判据。
pub fn is_scratch(path: &str) -> bool {
    let p = fold(path);
    if p.split('/').any(|seg| seg == "..") {
        return false;
    }
    scratch_roots()
        .iter()
        .any(|root| p.strip_prefix(root.as_str()).is_some_and(|rest| rest.starts_with('/')))
}

/// 比较用的形态：反斜杠归一、大小写折叠（APFS 和 NTFS 默认不分大小写）、
/// 去掉末尾的斜杠。
fn fold(path: &str) -> String {
    let p = path.replace('\\', "/").to_lowercase();
    p.trim_end_matches('/').to_owned()
}

/// 临时目录的根（已折成比较形态）。Unix 上那几个固定的，加上这个进程自己的
/// 临时目录（macOS 的 `$TMPDIR` 在 `/var/folders/…/T/`，Windows 的在用户
/// 目录下）。
fn scratch_roots() -> Vec<String> {
    let mut roots: Vec<String> = [
        "/tmp",
        "/private/tmp",
        "/var/tmp",
        "/private/var/tmp",
        "/var/folders",
        "/private/var/folders",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let own = fold(&std::env::temp_dir().to_string_lossy());
    // 进程的临时目录解析成根目录或空的话不收：那会让整个盘都算临时目录。
    if own.matches('/').count() >= 1 && own.len() > 3 {
        roots.push(own);
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(cmd: &str) -> Option<String> {
        planning_write_target(cmd)
    }

    /// 模型用命令改文件的常见写法，规划里都认得出、都指向项目。
    #[test]
    fn 字面上改项目文件的命令认得出() {
        for (cmd, hit) in [
            ("echo x > src/a.rs", "src/a.rs"),
            ("cat > src/a.rs <<'EOF'\nfn main() {}\nEOF", "src/a.rs"),
            ("cargo test > test.log 2>&1", "test.log"),
            ("sed -i 's/a/b/' src/a.rs", "src/a.rs"),
            ("sed -i '' 's/a/b/' src/a.rs", "src/a.rs"),
            ("rm -rf build", "build"),
            ("touch NEW.md", "NEW.md"),
            ("printf x | tee notes.txt", "notes.txt"),
            ("cp /tmp/gen.rs src/gen.rs", "src/gen.rs"),
            ("mv src/a.rs src/b.rs", "src/b.rs"),
            // 绝对路径、家目录：不在临时目录里就是用户的东西。
            ("echo x > /Users/me/proj/a.rs", "/Users/me/proj/a.rs"),
            ("echo x > '~/notes.txt'", "~/notes.txt"),
            // `cd` 到项目里再写相对路径。
            ("cd /Users/me/proj && echo x > a.rs", "/Users/me/proj/a.rs"),
        ] {
            assert_eq!(target(cmd).as_deref(), Some(hit), "{cmd}");
        }
    }

    /// 挪走也是动：目标在临时目录不算数，源文件从项目里没了。
    #[test]
    fn 把项目文件挪进临时目录也算() {
        assert_eq!(
            target("mv src/a.rs /tmp/a.rs").as_deref(),
            Some("src/a.rs")
        );
        // 复制出去不动原件。
        assert_eq!(target("cp src/a.rs /tmp/a.rs"), None);
    }

    /// 规划要它用的写法：脚本、输出都落在临时目录。一条都不能拦。
    #[test]
    fn 临时目录里随便写() {
        for cmd in [
            "cat > /tmp/probe.py <<'EOF'\nprint(1)\nEOF",
            "python3 /tmp/probe.py > /tmp/out.txt 2>&1",
            "cd /tmp && echo x > probe.txt",
            "mkdir -p /tmp/riot-probe && cd /tmp/riot-probe && touch a b && rm a",
            "cp src/a.rs /private/tmp/a.rs && sed -i 's/a/b/' /private/tmp/a.rs",
            "sed -i '' 's/a/b/' /tmp/a.txt",
            "echo x > /var/folders/r6/abc/T/probe.txt",
            // 丢弃输出不写文件。
            "cargo check 2>/dev/null",
            "ls > /dev/null",
        ] {
            assert_eq!(target(cmd), None, "{cmd}");
        }
    }

    /// 不写文件的、分析器看不懂的，这里都不拦 —— 它们照常走权限档的询问。
    #[test]
    fn 认不出的不拦() {
        for cmd in [
            "cargo check",
            "npm test",
            "python3 - <<'EOF'\nprint(1)\nEOF",
            // 变量：把输出存进临时目录的标准写法。带不带引号都不拦。
            "cargo test > \"$TMPDIR/out.txt\" 2>&1",
            "cargo test > $TMPDIR/out.txt 2>&1",
            "for f in *.rs; do wc -l \"$f\"; done",
        ] {
            assert_eq!(target(cmd), None, "{cmd}");
        }
    }

    /// 以临时目录开头、其实绕出去的路径不算临时文件。
    #[test]
    fn 绕出临时目录的路径不算() {
        assert_eq!(
            target("echo x > /tmp/../Users/me/proj/a.rs").as_deref(),
            Some("/tmp/../Users/me/proj/a.rs")
        );
        // 前缀相同的别的目录是真目录。
        assert_eq!(
            target("echo x > /tmpfiles/a.rs").as_deref(),
            Some("/tmpfiles/a.rs")
        );
    }

    /// 计划文件是规划的产物，用命令写它也不拦（和 Write / Edit 一个判据）。
    #[test]
    fn 计划文件可以写() {
        assert_eq!(target("echo '# 计划' > .riot/plans/x.plan.md"), None);
        assert_eq!(
            target("echo x > .riot/plans/run.sh").as_deref(),
            Some(".riot/plans/run.sh"),
            "只认 .md"
        );
    }
}
