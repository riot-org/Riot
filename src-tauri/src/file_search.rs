//! `@` 补全菜单的文件搜索：项目里有哪些文件、按输入的字模糊匹配。
//!
//! 只有界面用（输入框里敲 `@` 之后），所以放在宿主；模型那边按路径解析
//! `@引用` 的逻辑在内核（`riot_kernel::mentions`）。
//!
//! 豁免理由：宿主层，遍历的是用户真实的项目目录。
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

/// 补全菜单一次最多给几条。
const SEARCH_LIMIT: usize = 12;

/// 文件清单的缓存寿命。`@` 之后每敲一个字都要搜一次，每次都 spawn
/// 一遍 ripgrep 在大仓库上会让菜单发飘；文件增删几秒后才出现在菜单里
/// 是可以接受的代价。
const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

type FileCache = std::sync::Mutex<Option<(PathBuf, std::time::Instant, Vec<String>)>>;

static FILES: std::sync::LazyLock<FileCache> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// 一次最多收多少个路径。大仓库全量收下来只会让菜单变慢，而用户
/// 要找的文件几乎不可能排在第五万个。
const MAX_FILES: usize = 50_000;

/// 给 `@` 补全菜单用的文件搜索：返回项目内相对路径。
///
/// `limit` 是最多几条；`None` 用补全菜单的默认（十来条）。文件树的筛选
/// 框也走这条，那边一屏能摆几十上百条，传自己的上限。
///
/// `[约束]` 走 `ignore` crate 自己遍历，**不 spawn ripgrep**。工具层的
/// Glob/Grep 依赖外部 rg 是另一回事（那边失败了模型看得到错误，能换
/// 个做法）；补全菜单没有这种余地 —— 用户机器上没装 rg 的话，敲 `@`
/// 会毫无反应，而且看不出为什么。`ignore` 正是 ripgrep 的遍历引擎，
/// .gitignore / .ignore / 全局 gitignore 的语义一致。
pub async fn search_files(root: &Path, query: &str, limit: Option<usize>) -> Vec<String> {
    let limit = limit.unwrap_or(SEARCH_LIMIT);
    let all = file_list(root).await;
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return all.into_iter().take(limit).collect();
    }

    // 子序列匹配（`smrs` 能命中 `src/main.rs`），排序按"匹配得紧不紧"
    // 再按路径短优先 —— 顶层文件通常比深处的更可能是用户要的。
    let mut hits: Vec<(usize, usize, String)> = all
        .into_iter()
        .filter_map(|p| {
            let lower = p.to_lowercase();
            // 直接子串命中算最紧（span = 查询长度）。
            let span = match lower.find(&q) {
                Some(_) => q.len(),
                None => subsequence_span(&lower, &q)?,
            };
            Some((span, p.len(), p))
        })
        .collect();
    hits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    hits.into_iter().take(limit).map(|(_, _, p)| p).collect()
}

/// 把 `query` 当子序列去匹配，返回跨度（越小越紧）。匹配不上是 None。
///
/// `smrs` 能命中 `src/main.rs`；跨度用来排序 —— 字符挨得越近，越像
/// 用户想找的那个。
fn subsequence_span(haystack: &str, query: &str) -> Option<usize> {
    let mut start = None;
    let mut chars = query.chars();
    let mut want = chars.next()?;
    for (i, c) in haystack.char_indices() {
        if c != want {
            continue;
        }
        let first = *start.get_or_insert(i);
        match chars.next() {
            Some(next) => want = next,
            None => return Some(i - first + 1),
        }
    }
    None
}

async fn file_list(root: &Path) -> Vec<String> {
    if let Some((cached_root, at, files)) = FILES.lock().expect("文件缓存锁不该中毒").as_ref()
        && cached_root == root
        && at.elapsed() < CACHE_TTL
    {
        return files.clone();
    }

    // 遍历是同步阻塞的（几万次 stat），扔给阻塞线程池 —— 占着 async
    // 线程扫一个大仓库，界面上表现为整个应用卡住。
    let base = root.to_path_buf();
    let files = tokio::task::spawn_blocking(move || walk(&base))
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "遍历任务没跑成，@ 补全菜单这次是空的");
            Vec::new()
        });

    *FILES.lock().expect("文件缓存锁不该中毒") =
        Some((root.to_path_buf(), std::time::Instant::now(), files.clone()));
    files
}

/// 走一遍项目目录，返回相对路径。
fn walk(root: &Path) -> Vec<String> {
    ignore::WalkBuilder::new(root)
        // 点文件要进：`.github/workflows/ci.yml`、`.cargo/config.toml`
        // 都是用户会引用的。`.git/` 单独排掉（下面的 filter_entry）。
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| {
            let rel = e.path().strip_prefix(root).ok()?;
            let s = rel.to_string_lossy();
            // 分隔符统一成 `/`。这串字符串既是菜单项也是 `@` 引用的原文，
            // Windows 的 `\` 会让补全出来的路径和用户手敲的 `/` 对不上 ——
            // 同一个文件两种写法，缓存、搜索、解析都得跟着糊。join 的时候
            // `/` 在 Windows 上照样好使，反过来不成立。
            Some(if cfg!(windows) {
                s.replace('\\', "/")
            } else {
                s.into_owned()
            })
        })
        .take(MAX_FILES)
        .collect()
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[tokio::test]
    async fn 遍历尊重_gitignore_且不依赖外部程序() {
        // 这个用例存在的理由：第一版 spawn `rg`，而用户机器上没装 ——
        // 敲 @ 毫无反应，还看不出为什么。补全菜单不能依赖外部二进制。
        let t = tempfile::tempdir().expect("目录");
        let root = t.path();
        std::fs::write(root.join(".gitignore"), "ignored.txt\ntarget/\n").expect("写");
        std::fs::write(root.join("keep.rs"), "x").expect("写");
        std::fs::write(root.join("ignored.txt"), "x").expect("写");
        std::fs::create_dir_all(root.join("target")).expect("建目录");
        std::fs::write(root.join("target/big.o"), "x").expect("写");
        std::fs::create_dir_all(root.join(".git")).expect("建目录");
        std::fs::write(root.join(".git/HEAD"), "x").expect("写");
        std::fs::create_dir_all(root.join(".github/workflows")).expect("建目录");
        std::fs::write(root.join(".github/workflows/ci.yml"), "x").expect("写");

        let got = walk(root);
        assert!(got.contains(&"keep.rs".to_owned()));
        assert!(
            got.contains(&".github/workflows/ci.yml".to_owned()),
            "点开头的目录要进 —— 用户会引用 CI 配置：{got:?}"
        );
        assert!(!got.contains(&"ignored.txt".to_owned()), "gitignore 要生效");
        assert!(
            !got.iter().any(|p| p.starts_with("target/")),
            "构建产物不该进菜单"
        );
        assert!(
            !got.iter().any(|p| p.starts_with(".git/")),
            ".git 内部不该进菜单"
        );

        // 缓存这一层也要通：搜索走的是它。
        let hits = search_files(root, "keep", None).await;
        assert_eq!(hits, vec!["keep.rs".to_owned()]);
    }

    #[test]
    fn 子序列匹配与紧凑度() {
        assert_eq!(subsequence_span("src/main.rs", "smrs"), Some(11));
        assert_eq!(
            subsequence_span("src/main.rs", "main"),
            Some(4),
            "连着的跨度最小"
        );
        assert_eq!(subsequence_span("src/main.rs", "xyz"), None);
        assert_eq!(subsequence_span("abc", ""), None, "空查询不该冒充匹配");
    }
}
