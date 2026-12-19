//! `@` 文件引用：用户在消息里点名的文件，发送时连内容一起带上。
//!
//! ```text
//! 看看 @src/main.rs 里的启动顺序，和 @"docs/设计 稿.md" 对一下
//! ```
//!
//! # 为什么直接塞内容，而不是只给路径
//!
//! 附件按钮（非图片文件）走的是"只给路径、模型自己 Read"那条路，理由是
//! 一个文件几万 token、九成用不上。`@` 引用反过来：用户是**明确点名**
//! 让模型看这个文件的，只给路径就是白白多一次往返 —— 而且模型多半会
//! 把整个文件读进来，省不下任何东西。
//!
//! 但"明确点名"不等于"多大都塞"：超过 [`MAX_FILE_CHARS`] 就只带前面
//! 一段并告诉模型剩下的自己 Read，总量再受 [`MAX_TOTAL_CHARS`] 兜底 ——
//! 用户一句 `@node_modules` 不该把上下文吃光。
//!
//! # 与记忆文件里的 @ 的区别
//!
//! [`crate::memory`] 里的 `@路径` 是**文件内**的 include（AGENTS.md 引用
//! 别的文档），递归展开、静默失败。这里是**用户消息**里的引用：不递归
//! （用户没让你顺着读下去），失败要说出来（用户以为自己附上了）。
//!
//! 豁免理由：宿主层，读的是用户在自己项目里点名的文件。

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use riot_protocol::message::Attachment;
use riot_protocol::tool::{FileState, FileStateCache, FileView};

/// 单个引用最多带多少字符。约等于 600 行代码 —— 再大的文件，用户想让
/// 模型看的多半也只是其中一段。
const MAX_FILE_CHARS: usize = 24 * 1024;

/// 一条消息里所有引用加起来的上限。`@a @b @c` 三个大文件也不该
/// 把这一轮的上下文吃掉一半。
const MAX_TOTAL_CHARS: usize = 64 * 1024;

/// 目录引用最多列几个条目。
const MAX_DIR_ENTRIES: usize = 50;

/// 一条被解析出来的引用。
#[derive(Debug, Clone, PartialEq)]
pub struct Mention {
    /// 用户原样写的那串（不含 `@`），用于回显和报错。
    pub raw: String,
    /// 解析后的绝对路径。
    pub path: PathBuf,
}

/// 界面上选中的引用（已经是路径，不用从文本里认）。
pub fn from_paths(paths: &[String], cwd: &Path) -> Vec<Mention> {
    paths
        .iter()
        .filter_map(|p| {
            resolve(p, cwd).map(|path| Mention {
                raw: p.clone(),
                path,
            })
        })
        .collect()
}

/// 合并两路引用（正文里手打的 + 界面选中的），按解析后的路径去重。
pub fn merge(mut a: Vec<Mention>, b: Vec<Mention>) -> Vec<Mention> {
    for m in b {
        if !a.iter().any(|x| x.path == m.path) {
            a.push(m);
        }
    }
    a
}

/// 从用户消息里挑出 `@` 引用。
///
/// 规则（和 [`crate::memory`] 的行内引用一致，用户在两处的直觉该相同）：
/// - `@` 前面得是边界 —— 挡的是 `user@host` 和邮箱，中文正文里的
///   `读下@src/a.rs` 算（见 [`is_mention_boundary`]）；
/// - 反引号包住的内容不扫 —— 用户在讲 `` `@types/node` `` 这个包名；
/// - `@"带 空格 的/路径"` 用引号括起来；
/// - 裸路径到下一个空白为止，且要长得像路径（含 `/`，或 `.` / `~` 开头，
///   或带扩展名）—— 否则 `@这里` 这种中文口语会被误当引用。
pub fn parse(text: &str, cwd: &Path) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    let mut in_fence = false;

    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        for raw in extract(line) {
            let Some(path) = resolve(&raw, cwd) else {
                continue;
            };
            // 同一条消息里引用两遍同一个文件只带一份。
            if out.iter().any(|m| m.path == path) {
                continue;
            }
            out.push(Mention { raw, path });
        }
    }
    out
}

fn extract(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_tick = false;
    // `@` 前面得是"边界"才算引用。行首默认是。
    let mut prev_is_boundary = true;

    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            in_tick = !in_tick;
            prev_is_boundary = true;
            i += 1;
            continue;
        }
        if in_tick || c != '@' || !prev_is_boundary {
            prev_is_boundary = is_mention_boundary(c);
            i += 1;
            continue;
        }

        // 引号形式：@"..." —— 路径里有空格时唯一的写法。
        if chars.get(i + 1) == Some(&'"') {
            let start = i + 2;
            if let Some(end) = (start..chars.len()).find(|&j| chars[j] == '"') {
                let raw: String = chars[start..end].iter().collect();
                if !raw.trim().is_empty() {
                    out.push(raw);
                }
                i = end + 1;
                prev_is_boundary = false;
                continue;
            }
        }

        let raw: String = chars[i + 1..]
            .iter()
            .take_while(|c| !c.is_whitespace() && !is_stop_punct(**c))
            .collect();
        let cleaned = trim_trailing_punctuation(&raw);
        if looks_like_path(cleaned) {
            out.push(cleaned.to_owned());
        }
        i += 1 + raw.chars().count();
        prev_is_boundary = false;
    }
    out
}

/// `@` 前面这个字符算不算边界。
///
/// 反着定义：只有 ASCII 标识符字符（外加邮箱本地部分能出现的那几个）
/// 才**不是**边界 —— 那正是 `me@example.com`、`user@host` 的形状，也是
/// 这条规则唯一要挡的东西。
///
/// `[约束]` 中文不写空格。"读下@src/a.rs" 里 `下` 必须算边界，否则中文
/// 用户不在 `@` 前面敲个空格就引用不了文件 —— 而输入框里的引用块发出去
/// 就是这个形状，块紧贴着前一个字是常态。
fn is_mention_boundary(c: char) -> bool {
    !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-'))
}

/// 中文标点不是空白，`@src/main.rs，还有` 会把半句话吞进路径 —— 这些
/// 字符在路径里几乎不可能出现，遇到就断开。
fn is_stop_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '；'
            | '：'
            | '、'
            | '！'
            | '？'
            | '）'
            | '（'
            | '「'
            | '」'
            | '《'
            | '》'
            | '“'
            | '”'
    )
}

/// 引用常出现在句子里（"看看 @src/main.rs."），句读不算路径的一部分。
fn trim_trailing_punctuation(s: &str) -> &str {
    s.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\''])
}

/// 长得像不像路径。挡的是中文口语（`@这里`、`@我`）——它们不是引用，
/// 展开成"读不到这个路径"的提示只会给模型添乱。
fn looks_like_path(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.contains('/') || s.starts_with('.') || s.starts_with('~') {
        return true;
    }
    // 不带斜杠的裸名（`@README.md`、`@src`）：限定 ASCII 路径字符。
    // 中文文件名要引用，写成 `@目录/文件` 或 `@"中文名.md"`。
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// `~/x` / `~\x` 去掉开头的 `~` 和分隔符，剩下相对主目录的部分。
///
/// `[约束]` 主目录走 `riot_runtime::sandbox::home_dir`，不读 `HOME`：GUI 启动的
/// Windows 进程环境里通常没有 `HOME`（约定是 `USERPROFILE`），读它的话
/// Windows 上所有 `@~/…` 引用都解析失败。
pub(crate) fn strip_home_prefix(raw: &str) -> Option<&str> {
    raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
}

/// 相对路径以**项目根**为基准（不是文件所在目录 —— 用户是在项目语境里
/// 说话）。`~/` 展开成 HOME，绝对路径原样。
fn resolve(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rel) = strip_home_prefix(raw) {
        return Some(riot_runtime::sandbox::home_dir()?.join(rel));
    }
    let p = Path::new(raw);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    })
}

/// 把引用读成附件。
///
/// `file_state` 是可选的工作集登记：登记之后模型可以直接 Edit 这个文件，
/// 不用先 Read 一遍（先读后写协议认这份缓存）。截断过的内容登记成
/// `Partial`（给模型看的范围），缓存里仍是全文。
pub fn expand(mentions: &[Mention], file_state: Option<&dyn FileStateCache>) -> Vec<Attachment> {
    let mut out = Vec::new();
    let mut budget = MAX_TOTAL_CHARS;

    for m in mentions {
        let meta = match std::fs::metadata(&m.path) {
            Ok(meta) => meta,
            Err(e) => {
                out.push(note(format!(
                    "The user wrote @{} in their message, but that path cannot be read ({e}). If \
                     you need it, ask them to confirm the path — do NOT guess one, since a \
                     guessed path silently gives you the wrong file.",
                    m.raw
                )));
                continue;
            }
        };

        if meta.is_dir() {
            out.push(note(list_dir(&m.path)));
            continue;
        }

        if budget == 0 {
            out.push(note(format!(
                "The user also referenced {}, but this message already carries enough files, so \
                 it was not attached. Read it with the Read tool if you need it.",
                m.path.display()
            )));
            continue;
        }

        let content = match std::fs::read_to_string(&m.path) {
            Ok(c) => c,
            Err(e) => {
                // 二进制（xlsx 等）也要落成 UserFile：界面靠 `kind: user_file`
                // 在气泡里画出引用块。只发 SystemReminder 的话，切回会话
                // 就只剩正文里一串 `@路径` 纯文字。
                out.push(Attachment::UserFile {
                    path: m.path.clone(),
                    content: format!(
                        "Could not be read as text ({e}); it is probably a binary file. Use Read \
                         on it if you need its contents."
                    ),
                });
                continue;
            }
        };

        let cap = MAX_FILE_CHARS.min(budget);
        let total = content.chars().count();
        let truncated = total > cap;
        let body: String = if truncated {
            content.chars().take(cap).collect()
        } else {
            content.clone()
        };
        budget = budget.saturating_sub(body.chars().count());

        if let Some(fs) = file_state {
            // 登记进工作集：模型可以直接改。截断只影响给模型看的那段，
            // 缓存里是全文，Edit 按全文做唯一性检查。
            let view = if truncated {
                FileView::Partial {
                    offset: 0,
                    limit: body.lines().count(),
                }
            } else {
                FileView::Full
            };
            fs.put(
                m.path.clone(),
                FileState {
                    content: content.clone(),
                    mtime_ms: mtime_ms(&meta),
                    view,
                },
            );
        }

        let tail = if truncated {
            format!(
                "\n\n[Only the first {} characters are attached, out of {total}. Read the rest \
                 with Read as you need it.]",
                body.chars().count()
            )
        } else {
            String::new()
        };
        out.push(Attachment::UserFile {
            path: m.path.clone(),
            content: format!("{body}{tail}"),
        });
    }
    out
}

fn note(text: String) -> Attachment {
    Attachment::SystemReminder { text }
}

fn list_dir(dir: &Path) -> String {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return format!(
            "The user referenced the directory {}, but it could not be listed.",
            dir.display()
        );
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() {
                format!("{name}/")
            } else {
                name
            }
        })
        .collect();
    names.sort();
    let total = names.len();
    names.truncate(MAX_DIR_ENTRIES);
    let more = if total > MAX_DIR_ENTRIES {
        format!("\n… and {} more entries", total - MAX_DIR_ENTRIES)
    } else {
        String::new()
    };
    format!(
        "The user referenced the directory {}, which contains:\n{}{more}",
        dir.display(),
        names.join("\n")
    )
}

fn mtime_ms(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 主目录前缀认两种分隔符() {
        assert_eq!(strip_home_prefix("~/docs/a.md"), Some("docs/a.md"));
        assert_eq!(
            strip_home_prefix(r"~\docs\a.md"),
            Some(r"docs\a.md"),
            "Windows 写法"
        );
        assert_eq!(strip_home_prefix("~user/a"), None, "别人的主目录不展开");
        assert_eq!(strip_home_prefix("./~/a"), None);
    }

    #[test]
    fn 波浪号引用落到主目录() {
        let home = riot_runtime::sandbox::home_dir().expect("测试机有主目录");
        assert_eq!(
            resolve("~/a.md", Path::new("/proj")),
            Some(home.join("a.md"))
        );
    }

    fn raws(text: &str) -> Vec<String> {
        parse(text, Path::new("/proj"))
            .into_iter()
            .map(|m| m.raw)
            .collect()
    }

    #[test]
    fn 认出常见写法() {
        assert_eq!(raws("看看 @src/main.rs"), vec!["src/main.rs"]);
        assert_eq!(
            raws("@README.md 里写了"),
            vec!["README.md"],
            "带扩展名的裸文件名也算"
        );
        assert_eq!(
            raws("对比 @./a/b.txt 和 @/etc/hosts"),
            vec!["./a/b.txt", "/etc/hosts"]
        );
        assert_eq!(
            raws("@\"docs/设计 稿.md\" 看下"),
            vec!["docs/设计 稿.md"],
            "引号裹住带空格的"
        );
    }

    #[test]
    fn 中文不打空格也认() {
        // 中文正文里没有空格的习惯，而输入框里的引用块紧贴着前一个字
        // 发出去就是这个形状 —— 不认的话气泡里剩一串裸路径。
        assert_eq!(raws("读下@src/main.rs"), vec!["src/main.rs"]);
        assert_eq!(
            raws("读下@\"/tmp/报表 (1).xlsx\""),
            vec!["/tmp/报表 (1).xlsx"],
            "引号形式同理"
        );
        // 后面紧贴着中文是另一回事：路径里本来就可能有中文
        //（`@docs/设计.md`），断不了。界面发出去的块因此会加引号，
        // 见 App.tsx 的 `mentionToken`。
        assert_eq!(raws("看@\"docs/设计.md\"再说"), vec!["docs/设计.md"]);
    }

    #[test]
    fn 不该被误当引用的() {
        assert!(
            raws("联系 me@example.com").is_empty(),
            "邮箱不算 —— @ 紧跟在 ASCII 标识符后面"
        );
        assert!(raws("ssh user@host").is_empty(), "user@host 同理");
        assert!(
            raws("装 `@types/node` 这个包").is_empty(),
            "行内代码里的不算"
        );
        assert!(raws("@这里 改一下").is_empty(), "中文口语不像路径");
        assert!(raws("```\n@src/main.rs\n```").is_empty(), "代码块整段跳过");
    }

    #[test]
    fn 句读不算路径的一部分() {
        // 中文标点不是空白，不特判的话半句话都会被当成路径。
        assert_eq!(raws("见 @src/main.rs。"), vec!["src/main.rs"]);
        assert_eq!(raws("见 @src/main.rs，还有别的"), vec!["src/main.rs"]);
        assert_eq!(
            raws("见 @src/main.rs、@a/b.rs"),
            vec!["src/main.rs", "a/b.rs"]
        );
        assert_eq!(raws("看 @docs/a.md."), vec!["docs/a.md"]);
    }

    #[test]
    fn 不带斜杠的裸名也认_但中文口语不认() {
        assert_eq!(raws("@src 目录看下"), vec!["src"], "目录名常常不带斜杠");
        assert!(raws("@这里 改一下").is_empty());
        assert!(raws("@我 来处理").is_empty());
    }

    #[test]
    fn 相对路径以项目根为准_同一文件只带一次() {
        let ms = parse("@src/a.rs 和 @src/a.rs", Path::new("/proj"));
        assert_eq!(ms.len(), 1, "重复引用只带一份");
        assert_eq!(ms[0].path, PathBuf::from("/proj/src/a.rs"));
    }

    #[test]
    fn 界面选中的引用与手打的合并去重() {
        // 同一个文件既在文本里写了 @、又在界面上选了块，只能带一份 ——
        // 带两份就是同样的内容在上下文里堆两遍。
        let cwd = Path::new("/proj");
        let typed = parse("看看 @src/a.rs", cwd);
        let picked = from_paths(&["src/a.rs".into(), "src/b.rs".into()], cwd);
        let merged = merge(typed, picked);

        let paths: Vec<_> = merged.iter().map(|m| m.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/proj/src/a.rs"),
                PathBuf::from("/proj/src/b.rs")
            ]
        );
    }

    #[test]
    fn 读进内容并登记工作集() {
        let t = tempfile::tempdir().expect("目录");
        let f = t.path().join("a.txt");
        std::fs::write(&f, "hello").expect("写");

        let state = riot_runtime::MemoryFileState::shared();
        let got = expand(
            &parse("@a.txt", t.path()),
            Some(state.as_ref() as &dyn FileStateCache),
        );

        match &got[..] {
            [Attachment::UserFile { path, content }] => {
                assert_eq!(path, &f);
                assert_eq!(content, "hello");
            }
            other => panic!("该是一个 UserFile：{other:?}"),
        }
        let cached = state
            .get(&f)
            .expect("该登记进工作集，否则模型要再 Read 一遍");
        assert_eq!(cached.view, FileView::Full);
    }

    #[test]
    fn 超大文件截断且标成部分视图() {
        // 给模型看的那段被截断，缓存仍登记成 Partial。
        let t = tempfile::tempdir().expect("目录");
        let f = t.path().join("big.txt");
        std::fs::write(&f, "x".repeat(MAX_FILE_CHARS + 100)).expect("写");

        let state = riot_runtime::MemoryFileState::shared();
        let got = expand(
            &parse("@big.txt", t.path()),
            Some(state.as_ref() as &dyn FileStateCache),
        );
        match &got[..] {
            [Attachment::UserFile { content, .. }] => {
                assert!(
                    content.contains("Read the rest with Read"),
                    "要告诉模型还有后文"
                );
            }
            other => panic!("该是一个 UserFile：{other:?}"),
        }
        assert!(
            matches!(state.get(&f).expect("有").view, FileView::Partial { .. }),
            "截断过的必须是 Partial，否则模型会以为看过全文"
        );
    }

    #[test]
    fn 读不到的引用要说出来() {
        // 静默跳过的话，用户以为附上了，模型却说"你没给我文件"。
        let t = tempfile::tempdir().expect("目录");
        let got = expand(&parse("@nope.txt", t.path()), None);
        match &got[..] {
            [Attachment::SystemReminder { text }] => assert!(text.contains("nope.txt")),
            other => panic!("该有一条说明：{other:?}"),
        }
    }

    #[test]
    fn 二进制引用也落成_user_file() {
        // 只发 SystemReminder 的话，切回会话前端找不到 user_file，
        // 气泡里的引用块会退回一串 `@路径` 纯文字。
        let t = tempfile::tempdir().expect("目录");
        let f = t.path().join("a.xlsx");
        std::fs::write(&f, [0xff, 0xfe, 0x00, 0x01]).expect("写");
        let got = expand(
            &[Mention {
                raw: "a.xlsx".into(),
                path: f.clone(),
            }],
            None,
        );
        match &got[..] {
            [Attachment::UserFile { path, content }] => {
                assert_eq!(path, &f);
                assert!(content.contains("Could not be read as text"), "{content}");
            }
            other => panic!("该是一个 UserFile：{other:?}"),
        }
    }

    #[test]
    fn 目录引用列出条目() {
        let t = tempfile::tempdir().expect("目录");
        std::fs::create_dir(t.path().join("sub")).expect("建目录");
        std::fs::write(t.path().join("sub/a.txt"), "x").expect("写");
        let got = expand(&parse("@sub", t.path()), None);
        match &got[..] {
            [Attachment::SystemReminder { text }] => assert!(text.contains("a.txt")),
            other => panic!("该列目录：{other:?}"),
        }
    }

    #[test]
    fn 总量有上限() {
        let t = tempfile::tempdir().expect("目录");
        let big = "y".repeat(MAX_FILE_CHARS);
        for i in 0..4 {
            std::fs::write(t.path().join(format!("f{i}.txt")), &big).expect("写");
        }
        let got = expand(&parse("@f0.txt @f1.txt @f2.txt @f3.txt", t.path()), None);
        let total: usize = got
            .iter()
            .filter_map(|a| match a {
                Attachment::UserFile { content, .. } => Some(content.chars().count()),
                _ => None,
            })
            .sum();
        assert!(total <= MAX_TOTAL_CHARS + 200, "总量要有兜底，实际 {total}");
        assert!(
            got.iter().any(|a| matches!(a, Attachment::SystemReminder { text } if text.contains("was not attached"))),
            "被挡下的要告诉模型"
        );
    }
}
