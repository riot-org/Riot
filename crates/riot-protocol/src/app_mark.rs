//! 用户正文里的约定：应用标记、会话标题的截断规则。
//!
//! 前端把输入框里的应用块发成一句给模型看的话；宿主（索引、应用版本说明）
//! 和内核（自动标题、历史推导、摘录）都要把它认回来。三方共用同一份约定，
//! 所以放在协议层。

/// 这么短的第一句话本身就是个标题，不用问模型。
///
/// 「修复登录页的报错」拿去总结，回来的还是这几个字 —— 白花一次请求。
pub const SHORT_ENOUGH_CHARS: usize = 20;

/// 标题截断规则：应用标记换成 `@名称`（见 [`map_app_marks`]），去空白、取前
/// 40 个字符。
///
/// 提出来共享是因为三处要用同一条规则（自动标题、索引重建、历史推导）——
/// 各写一遍的话，重建出来的标题和原来的差一个字符宽度都算 bug。
pub fn title_excerpt(text: &str) -> Option<String> {
    let plain = map_app_marks(text, |name| format!("@{name}"));
    let t = plain.trim();
    (!t.is_empty()).then(|| t.chars().take(40).collect())
}

/// 把正文里的应用标记换成 `f(名称)`。
///
/// 界面把输入框里的应用块发成一句给模型看的话（前端 promptText 的 `appMark`）：
/// `the Riot app “名称” (目录 — read its AGENTS.md first; to show it, write a
/// ```app block containing this directory)`。给人看的地方（会话标题、应用的
/// 版本说明）原样用它，就是一长串路径。
///
/// `[约束]` 格式和前端 `extractAppSpans` 的正则是同一份约定，改一边要改另一边。
/// 后半句（`; to show it…`）可有可无：早先发出去的标记没有它。
pub fn map_app_marks(text: &str, f: impl Fn(&str) -> String) -> String {
    const HEAD: &str = "the Riot app “";
    const MID: &str = " — read its AGENTS.md first";
    const TAIL: &str = "; to show it, write a ```app block containing this directory";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(HEAD) {
        let after = &rest[at + HEAD.len()..];
        let parsed = (|| {
            let (name, tail) = after.split_once('”')?;
            let tail = tail.strip_prefix(" (")?;
            let mid = tail.find(MID)?;
            if mid == 0 || name.contains('\n') || tail[..mid].contains('\n') {
                return None;
            }
            let tail = &tail[mid + MID.len()..];
            let tail = tail.strip_prefix(TAIL).unwrap_or(tail);
            Some((name, tail.strip_prefix(')')?))
        })();
        match parsed {
            Some((name, tail)) => {
                out.push_str(&rest[..at]);
                out.push_str(&f(name));
                rest = tail;
            }
            // 只是恰好出现了这几个词：原样留着，从它后面接着找。
            None => {
                out.push_str(&rest[..at + HEAD.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 这句话要不要请模型起会话标题。够短、只有一行的不用 —— 它自己就是标题。
///
/// 宿主在发 `session.suggest_title` 之前先问这里，省一次往返。
pub fn title_needs_model(first_prompt: &str) -> bool {
    let plain = map_app_marks(first_prompt, |name| format!("@{name}"));
    let plain = plain.trim();
    !plain.is_empty() && (plain.contains('\n') || plain.chars().count() > SHORT_ENOUGH_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 标题截断规则() {
        assert_eq!(title_excerpt("   "), None, "空白不算标题");
        assert_eq!(title_excerpt(" 你好 ").as_deref(), Some("你好"));
        let long: String = "字".repeat(50);
        assert_eq!(title_excerpt(&long).map(|t| t.chars().count()), Some(40));
    }

    /// 输入框里的应用块发出去是一句带目录的话；标题里只留 `@名称`。
    #[test]
    fn 标题里的应用标记只留名称() {
        let dir = "/Users/x/Library/Application Support/riot/apps/app-mwx92dbl";
        let full = format!(
            "the Riot app “看盘程序” ({dir} — read its AGENTS.md first; to show it, write a ```app block containing this directory) 分时图加上均线"
        );
        assert_eq!(title_excerpt(&full).as_deref(), Some("@看盘程序 分时图加上均线"));
        // 早先的标记没有后半句。
        let old = format!("改一下 the Riot app “K” ({dir} — read its AGENTS.md first)：换个颜色");
        assert_eq!(map_app_marks(&old, |_| String::new()), "改一下 ：换个颜色");
        // 只是提到这几个词，不是标记：原样。
        let not = "the Riot app “K” is nice, the Riot app “";
        assert_eq!(map_app_marks(not, |n| format!("@{n}")), not);
        // 一句里两个。
        let two = "the Riot app “A” (/a — read its AGENTS.md first) 和 the Riot app “B” (/b — read its AGENTS.md first)";
        assert_eq!(map_app_marks(two, |n| format!("@{n}")), "@A 和 @B");
    }

    /// 够短的第一句话自己就是标题，不花这次请求。
    #[test]
    fn 短句不问模型() {
        assert!(!title_needs_model("修复登录页的报错"));
        assert!(!title_needs_model("  fix the login bug  "));
        assert!(!title_needs_model(""));
        assert!(title_needs_model(&"长".repeat(SHORT_ENOUGH_CHARS + 1)));
        assert!(title_needs_model("看一下\n这个报错"), "多行的要收成一行");
        // 应用块按 `@名称` 算长度，不按发给模型的那一长串标记算。
        let mark = "the Riot app “看盘” (/Users/u/Library/Application Support/riot/apps/kanpan — read \
                    its AGENTS.md first; to show it, write a ```app block containing this directory)";
        assert!(!title_needs_model(&format!("{mark} 加个深色模式")));
    }
}
