//! 应用界面里的 `riot.ai.complete`：Riot 替应用调模型，密钥不出 Riot
//! （docs/APPS.md §1「给能力，不给秘密」、§4.2）。
//!
//! 这里是宿主这一侧：请求收成能发的样子，用了多少记一笔。真正的调用在内核
//! （`app.complete`，`riot_kernel::complete`），用哪个模型由
//! [`crate::state::AppState::app_complete`] 解析 —— 配了便宜档用便宜档，没配用
//! 默认模型，和起名是同一条规矩。
//!
//! 能不能调只看权限：清单里声明了 `ai`、这台电脑确认过这个应用、用户没在
//! 权限页关掉（`app_perms::check_use`）。
//!
//! `[取舍]` **不设任何额度**（2026-12-02 定的）：没有每天的次数上限，输入多长、
//! 输出多少、同时几个请求都不管 —— 输出上限应用没说就交给服务方的默认值，和
//! 主对话一样。早先有过一组写死的闸（每天 300 次、输入 6 万字符、输出 4096
//! token、同时 2 个），拿掉了。代价要说清楚：应用是模型写的代码，一个写成
//! 死循环的应用会一直花用户的钱，这里没有东西拦它；能拦的是用户在权限页把
//! 「使用模型」关掉。所以用量照记（[`note_call`] / [`note_tokens`]），每一次
//! 调用也都进应用的活动记录 —— 拦不住，至少看得见。
//!
//! 调用不带任何工具（内核那边的 `[约束]`）。

// 读写用量文件是真实文件操作；调用方都放在 spawn_blocking 里。
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use riot_protocol::rpc::{PlainMessage, PlainRole};
use riot_protocol::{UiError, ui_error};
use serde::{Deserialize, Serialize};

const USAGE_FILE: &str = "ai-usage.json";

/// 界面发来的请求（`riot.ai.complete` 的参数，沙箱页的桥接脚本已经收成这个
/// 形状；这里不信它，再收一遍）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Request {
    pub system: String,
    pub messages: Vec<RequestMessage>,
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RequestMessage {
    pub role: String,
    pub content: String,
}

/// 收过的请求：可以发给内核了。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub system: String,
    pub messages: Vec<PlainMessage>,
    /// 应用要的输出上限，原样带上。没说（或给了 0）是 `None`：用服务方的默认值。
    pub max_output_tokens: Option<u32>,
}

fn bad(why: &str) -> UiError {
    ui_error!("host.apps.aiBadRequest"; why)
}

/// 把界面发来的请求收成能发的样子。只查**形状**（发出去服务方也会拒的那几样），
/// 不查大小。不合规矩的报错，错误里说清楚哪里不对（这句话回到应用的脚本里，
/// 也是 agent 排错时读的）。
pub fn prepare(req: Request) -> Result<Prepared, UiError> {
    if req.messages.is_empty() {
        return Err(bad("no messages"));
    }
    let mut messages = Vec::with_capacity(req.messages.len());
    for m in req.messages {
        let role = match m.role.as_str() {
            "user" => PlainRole::User,
            "assistant" => PlainRole::Assistant,
            other => return Err(bad(&format!("unknown role `{other}` (use user or assistant)"))),
        };
        if m.content.trim().is_empty() {
            return Err(bad("a message has no content"));
        }
        messages.push(PlainMessage { role, text: m.content });
    }
    if messages.last().is_none_or(|m| m.role != PlainRole::User) {
        return Err(bad("the last message must be from the user"));
    }
    Ok(Prepared {
        system: req.system,
        messages,
        max_output_tokens: req.max_tokens.filter(|n| *n > 0),
    })
}

/// 一个应用某一天的用量。只是给人看的账，不拦任何东西。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Usage {
    /// 本地日期，`YYYY-MM-DD`。换了一天就从零记。
    pub day: String,
    pub calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// 用量文件的读改写串行：同一个应用的两个请求会同时到。
static USAGE_LOCK: Mutex<()> = Mutex::new(());

fn load(root: &Path, id: &str, day: &str) -> Usage {
    let u: Usage = crate::apps::data_path(root, id, &[USAGE_FILE], false)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if u.day == day { u } else { Usage { day: day.to_owned(), ..Usage::default() } }
}

fn save(root: &Path, id: &str, usage: &Usage) {
    let written = (|| -> Result<(), String> {
        let path = crate::apps::data_path(root, id, &[USAGE_FILE], true)
            .ok_or_else(|| "the app's data directory is not writable".to_owned())?;
        let text = serde_json::to_string(usage).map_err(|e| e.to_string())?;
        crate::apps::write_plain(&path, text).map_err(|e| e.to_string())
    })();
    // 记不上不拦：账是给人看的，不能因为它让应用调不了模型。
    if let Err(e) = written {
        tracing::warn!(app = %id, error = %e, "应用的模型用量没记上");
    }
}

/// 今天的用量。
pub fn usage(root: &Path, id: &str, day: &str) -> Usage {
    let _g = USAGE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    load(root, id, day)
}

/// 要发一次请求了：次数记一笔。发之前记 —— 失败的请求多半也花了钱。
pub fn note_call(root: &Path, id: &str, day: &str) {
    let _g = USAGE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut u = load(root, id, day);
    u.calls = u.calls.saturating_add(1);
    save(root, id, &u);
}

/// 请求回来了：把这一次用的 token 记上。
pub fn note_tokens(root: &Path, id: &str, day: &str, input_tokens: u32, output_tokens: u32) {
    let _g = USAGE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut u = load(root, id, day);
    u.input_tokens = u.input_tokens.saturating_add(u64::from(input_tokens));
    u.output_tokens = u.output_tokens.saturating_add(u64::from(output_tokens));
    save(root, id, &u);
}

/// 今天的本地日期。
pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> RequestMessage {
        RequestMessage { role: role.into(), content: content.into() }
    }

    #[test]
    fn 请求收成能发的样子() {
        let ok = prepare(Request {
            system: "你是点评员".into(),
            messages: vec![msg("user", "今天怎么样"), msg("assistant", "哪只"), msg("user", "茅台")],
            max_tokens: None,
        })
        .expect("该通过");
        assert_eq!(ok.max_output_tokens, None, "应用没说：交给服务方的默认值");
        assert_eq!(ok.messages.len(), 3);
        assert_eq!(ok.messages[1].role, PlainRole::Assistant);

        let zero = prepare(Request { messages: vec![msg("user", "x")], max_tokens: Some(0), ..Request::default() })
            .expect("该通过");
        assert_eq!(zero.max_output_tokens, None, "0 不是一个上限，当成没说");
    }

    /// 不设任何额度：多长的输入、多少条消息、要多少输出，都原样过。
    #[test]
    fn 大小不设上限() {
        let long = "字".repeat(1_000_000);
        let many: Vec<RequestMessage> = (0..500).map(|_| msg("user", "x")).collect();
        let big = prepare(Request { system: long.clone(), messages: vec![msg("user", &long)], max_tokens: Some(1_000_000) })
            .expect("再长也过");
        assert_eq!(big.max_output_tokens, Some(1_000_000), "应用要多少就是多少");
        assert_eq!(big.messages[0].text.chars().count(), 1_000_000);
        assert_eq!(prepare(Request { messages: many, ..Request::default() }).expect("再多也过").messages.len(), 500);
    }

    #[test]
    fn 形状不对的请求说清楚哪里不对() {
        let why = |req: Request| prepare(req).expect_err("该拒").detail.unwrap_or_default();
        assert!(why(Request::default()).contains("no messages"));
        assert!(why(Request { messages: vec![msg("system", "x")], ..Request::default() }).contains("unknown role"));
        assert!(why(Request { messages: vec![msg("user", "  ")], ..Request::default() }).contains("no content"));
        assert!(
            why(Request { messages: vec![msg("user", "x"), msg("assistant", "y")], ..Request::default() })
                .contains("last message"),
            "最后一条得是用户说的"
        );
        assert_eq!(prepare(Request::default()).expect_err("该拒").key(), "host.apps.aiBadRequest");
    }

    fn root() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("apps");
        std::fs::create_dir_all(&root).expect("建");
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "new").expect("建");
        (tmp, root, a.id)
    }

    /// 用量只是记账：多少次都记得上，换了一天从零记。
    #[test]
    fn 用量照记_不拦() {
        let (_t, root, id) = root();
        for _ in 0..1000 {
            note_call(&root, &id, "2026-12-02");
        }
        note_tokens(&root, &id, "2026-12-02", 120, 30);
        note_tokens(&root, &id, "2026-12-02", 80, 20);
        assert_eq!(
            usage(&root, &id, "2026-12-02"),
            Usage { day: "2026-12-02".into(), calls: 1000, input_tokens: 200, output_tokens: 50 }
        );
        note_call(&root, &id, "2026-12-03");
        assert_eq!(usage(&root, &id, "2026-12-03").calls, 1, "第二天从零记");
    }

    /// 用量文件在应用的数据目录里（沙箱里可写）：被换成符号链接时不往那头写。
    #[cfg(unix)]
    #[test]
    fn 用量文件不跟着符号链接走() {
        let (t, root, id) = root();
        let victim = t.path().join("victim");
        std::fs::write(&victim, "keep").expect("写");
        let file = crate::apps::data_dir(&root, &id).join(USAGE_FILE);
        std::os::unix::fs::symlink(&victim, &file).expect("链接");
        note_call(&root, &id, "2026-12-02");
        assert_eq!(std::fs::read_to_string(&victim).expect("读"), "keep");
        assert_eq!(usage(&root, &id, "2026-12-02").calls, 1);
    }
}
