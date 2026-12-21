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

/// 内容搜索默认最多返回几条命中；调用方传了上限也挡在硬上限以内。
const CONTENT_SEARCH_LIMIT: usize = 150;
const MAX_CONTENT_LIMIT: usize = 500;
/// 单个文件最多报几条：防止一个压缩后的 bundle 文件把全部名额占满。
const MAX_HITS_PER_FILE: usize = 20;
/// 跳过超过 1 MiB 的文件（打包产物、锁文件、数据转储）。
const MAX_CONTENT_FILE_BYTES: u64 = 1_048_576;
/// 每条命中的行摘录上限（字符数）。
const MAX_SNIPPET_CHARS: usize = 160;

/// 不管有没有 .gitignore 都跳过的目录名：装出来的依赖、语言工具的缓存。
/// 没初始化 git、或者 .gitignore 没写全的项目里，它们动辄几万个文件，
/// 搜一个词能被 node_modules 刷满。只收"名字一看就知道不是源码"的；
/// `dist`、`build`、`vendor` 这类有人当源码提交的不在里面，交给 .gitignore。
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "bower_components",
    "jspm_packages",
    ".pnpm-store",
    ".yarn",
    "__pycache__",
    ".venv",
    ".tox",
    ".nox",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".gradle",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".angular",
    ".terraform",
    "Pods",
    "DerivedData",
];

/// 遍历时要不要进这个目录。除了 [`SKIP_DIRS`] 的名字，再认两种标记：
/// - `pyvenv.cfg`：Python 虚拟环境，不管它叫 `venv`、`env` 还是别的。
/// - `CACHEDIR.TAG`：缓存目录的通用标记，Cargo 的 `target/` 就带它。
fn walk_dir_ok(e: &ignore::DirEntry) -> bool {
    if !e.file_type().is_some_and(|t| t.is_dir()) {
        return true;
    }
    if e.depth() == 0 {
        return true;
    }
    let name = e.file_name();
    if SKIP_DIRS.iter().any(|d| name == *d) {
        return false;
    }
    let p = e.path();
    !(p.join("pyvenv.cfg").is_file() || p.join("CACHEDIR.TAG").is_file())
}

/// 一条文件内容搜索命中。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentMatch {
    /// 项目内相对路径（`/` 分隔）。
    pub path: String,
    /// 1-based 行号。
    pub line: usize,
    /// 去掉前导空白并按需裁短后的行文本。
    pub text: String,
    /// 命中子串在 `text` 里的起始偏移（UTF-16 码元，给前端 `.slice` 高亮用）。
    pub match_start: usize,
    /// 命中子串在 `text` 里的长度（UTF-16 码元）。
    pub match_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentSearchResult {
    pub matches: Vec<ContentMatch>,
    pub truncated: bool,
}

/// 项目内全文搜索（不区分大小写，纯子串匹配，不依赖外部 `rg`）。
///
/// 走与 [`walk`] 同一套 `ignore` 遍历规则，跳过二进制和超大文件。
pub async fn search_content(
    root: &Path,
    query: &str,
    limit: Option<usize>,
) -> ContentSearchResult {
    let q = query.trim().to_owned();
    if q.is_empty() {
        return ContentSearchResult {
            matches: Vec::new(),
            truncated: false,
        };
    }
    let limit = limit.unwrap_or(CONTENT_SEARCH_LIMIT).clamp(1, MAX_CONTENT_LIMIT);
    let base = root.to_path_buf();
    tokio::task::spawn_blocking(move || search_content_sync(&base, &q, limit))
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "内容搜索任务没跑成");
            ContentSearchResult {
                matches: Vec::new(),
                truncated: false,
            }
        })
}

fn search_content_sync(root: &Path, query: &str, limit: usize) -> ContentSearchResult {
    let q_lower = query.to_lowercase();
    let q_ascii = query.is_ascii();
    let q_bytes = q_lower.as_bytes();
    let mut matches = Vec::new();
    let mut truncated = false;

    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(walk_dir_ok)
        .build();

    'files: for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if entry
            .metadata()
            .ok()
            .is_none_or(|m| m.len() == 0 || m.len() > MAX_CONTENT_FILE_BYTES)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.iter().take(4096).any(|&b| b == 0) {
            continue;
        }
        let Ok(content) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Some(rel) = path.strip_prefix(root).ok() else {
            continue;
        };
        let rel_str = {
            let s = rel.to_string_lossy();
            if cfg!(windows) {
                s.replace('\\', "/")
            } else {
                s.into_owned()
            }
        };

        let mut file_hits = 0usize;
        for (idx, raw_line) in content.lines().enumerate() {
            let found = if q_ascii {
                find_ascii_ci(raw_line, q_bytes)
            } else {
                find_unicode_ci(raw_line, &q_lower)
            };
            let Some((byte_start, byte_len)) = found else {
                continue;
            };
            if matches.len() >= limit {
                truncated = true;
                break 'files;
            }
            let (text, match_start, match_len) =
                build_snippet(raw_line, byte_start, byte_len);
            matches.push(ContentMatch {
                path: rel_str.clone(),
                line: idx + 1,
                text,
                match_start,
                match_len,
            });
            file_hits += 1;
            if file_hits >= MAX_HITS_PER_FILE {
                break;
            }
        }
    }

    ContentSearchResult { matches, truncated }
}

/// ASCII 不区分大小写子串搜索，返回原串里的 `(byte_start, byte_len)`。
fn find_ascii_ci(haystack: &str, needle_lower: &[u8]) -> Option<(usize, usize)> {
    let hb = haystack.as_bytes();
    let n = needle_lower.len();
    if n == 0 || n > hb.len() {
        return None;
    }
    hb.windows(n)
        .position(|w| w.eq_ignore_ascii_case(needle_lower))
        .map(|pos| (pos, n))
}

/// 非 ASCII 查询的不区分大小写搜索，返回原串里的 `(byte_start, byte_len)`。
fn find_unicode_ci(haystack: &str, needle_lower: &str) -> Option<(usize, usize)> {
    // 逐字符对齐：极少数 Unicode 字符小写化会变长（如 `İ`），按原串字符边界
    // 映射回去，避免用小写串的字节偏移直接切原串 panic。
    let mut lower = String::with_capacity(haystack.len());
    let mut orig_offsets: Vec<usize> = Vec::with_capacity(haystack.len());
    for (orig_i, ch) in haystack.char_indices() {
        for lc in ch.to_lowercase() {
            let start = lower.len();
            lower.push(lc);
            for _ in start..lower.len() {
                orig_offsets.push(orig_i);
            }
        }
    }
    let pos = lower.find(needle_lower)?;
    let byte_start = orig_offsets[pos];
    let end_idx = pos + needle_lower.len();
    let byte_end = if end_idx < orig_offsets.len() {
        orig_offsets[end_idx]
    } else {
        haystack.len()
    };
    Some((byte_start, byte_end.saturating_sub(byte_start)))
}

/// 去掉前导空白，超长行按命中居中裁剪，并算出 UTF-16 偏移给前端高亮。
fn build_snippet(raw_line: &str, byte_start: usize, byte_len: usize) -> (String, usize, usize) {
    let trimmed = raw_line.trim_start();
    let lead_bytes = raw_line.len() - trimmed.len();
    let rel_start = byte_start.saturating_sub(lead_bytes);
    let rel_end = (byte_start + byte_len).saturating_sub(lead_bytes).min(trimmed.len());

    let char_count = trimmed.chars().count();
    if char_count <= MAX_SNIPPET_CHARS {
        let m_start = trimmed[..rel_start].encode_utf16().count();
        let m_len = trimmed[rel_start..rel_end].encode_utf16().count();
        return (trimmed.to_owned(), m_start, m_len);
    }

    let match_char_start = trimmed[..rel_start].chars().count();
    let match_char_end = trimmed[..rel_end].chars().count();
    let half = MAX_SNIPPET_CHARS / 2;
    let win_start = match_char_start.saturating_sub(half);
    let win_end = (win_start + MAX_SNIPPET_CHARS).min(char_count);
    let win_start = win_end.saturating_sub(MAX_SNIPPET_CHARS);

    let mut out = String::new();
    if win_start > 0 {
        out.push('…');
    }
    let slice_start = trimmed
        .char_indices()
        .nth(win_start)
        .map_or(trimmed.len(), |(i, _)| i);
    let slice_end = trimmed
        .char_indices()
        .nth(win_end)
        .map_or(trimmed.len(), |(i, _)| i);
    let prefix_u16 = out.encode_utf16().count();
    let window = &trimmed[slice_start..slice_end];
    out.push_str(window);
    if win_end < char_count {
        out.push('…');
    }

    let clamp_start = match_char_start.saturating_sub(win_start);
    let clamp_end = match_char_end.min(win_end).saturating_sub(win_start);
    let w_start_b = window
        .char_indices()
        .nth(clamp_start)
        .map_or(window.len(), |(i, _)| i);
    let w_end_b = window
        .char_indices()
        .nth(clamp_end)
        .map_or(window.len(), |(i, _)| i);
    let m_start = prefix_u16 + window[..w_start_b].encode_utf16().count();
    let m_len = window[w_start_b..w_end_b].encode_utf16().count();
    (out, m_start, m_len)
}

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
        .filter_entry(walk_dir_ok)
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

    #[tokio::test]
    async fn 没有_gitignore_也跳过依赖和缓存目录() {
        let t = tempfile::tempdir().expect("目录");
        let root = t.path();
        let put = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).expect("建目录");
            std::fs::write(p, body).expect("写");
        };
        put("src/app.js", "needle");
        put("node_modules/lib/index.js", "needle");
        put("web/node_modules/x.js", "needle");
        put("env/pyvenv.cfg", "home = /usr");
        put("env/lib/site.py", "needle");
        put("target/CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55");
        put("target/debug/out.txt", "needle");
        put("__pycache__/m.pyc", "needle");
        put("dist/bundle.js", "needle");

        let files = walk(root);
        let mut files_sorted = files.clone();
        files_sorted.sort();
        assert_eq!(files_sorted, ["dist/bundle.js", "src/app.js"], "{files:?}");

        let res = search_content(root, "needle", None).await;
        let mut paths: Vec<_> = res.matches.iter().map(|m| m.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["dist/bundle.js", "src/app.js"]);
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

    #[tokio::test]
    async fn 内容搜索不区分大小写_跳过二进制和gitignore_偏移精确() {
        let t = tempfile::tempdir().expect("目录");
        let root = t.path();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").expect("写");
        std::fs::write(root.join("ignored.txt"), "width: 300px;\n").expect("写");
        std::fs::write(root.join("bin.dat"), b"width: 300px\0binary").expect("写");
        std::fs::write(
            root.join("styles.css"),
            "/* 环境栏 */\n.env-side {\n  width: 300px;\n}\n",
        )
        .expect("写");
        std::fs::write(root.join("zh.txt"), "  你好 世界 width: 300PX 结束\n").expect("写");

        let res = search_content(root, "width: 300px", None).await;
        assert!(!res.truncated);
        assert_eq!(res.matches.len(), 2, "{:?}", res.matches);

        let css = res.matches.iter().find(|m| m.path == "styles.css").unwrap();
        assert_eq!(css.line, 3);
        assert_eq!(css.text, "width: 300px;");
        assert_eq!(css.match_start, 0);
        assert_eq!(css.match_len, "width: 300px".len());

        let zh = res.matches.iter().find(|m| m.path == "zh.txt").unwrap();
        assert_eq!(zh.line, 1);
        let u16: Vec<u16> = zh.text.encode_utf16().collect();
        let slice = String::from_utf16(&u16[zh.match_start..zh.match_start + zh.match_len]).unwrap();
        assert_eq!(slice, "width: 300PX");
    }
}
