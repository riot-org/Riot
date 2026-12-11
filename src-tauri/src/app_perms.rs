//! 应用的权限：清单里的**声明**、这台电脑的**信任和开关**、用的时候留下的
//! **活动记录**；外加详情页要的封面和占用。产品约定见 docs/APPS_PRODUCT.md §10，
//! 清单格式见 docs/APPS.md §3。
//!
//! 声明在 `app.json` 的 `permissions` 里，随应用分享。信不信这个应用、关掉了
//! 哪几项，记在应用包外的 `apps-consent.json`（apps.rs 的 `AppConsent`），永远
//! 不跟着应用走。
//!
//! 一项权限现在能不能用（[`gate`]）：这台电脑**已信任**这个应用 —— 本机创建的
//! 创建时就是，导入的要过确认页 —— 而且用户没在权限页把它**关掉**。不再有
//! 「用到时询问」：信任的边界是"这是谁的代码"，不是"它连哪个域名"。清单里
//! 没声明的一律用不了 —— 唯一的例外是 riot.fetch 被跳转带到没声明的域名，
//! 界面问一次、允许就记进清单（apps::allow_domain，docs/APPS_PRODUCT.md §10.1）。
//!
//! 开关和告知都按**键**认：
//!
//! | 键 | 含义 | 接上了吗 |
//! |---|---|---|
//! | `network:<域名>` | 界面的 riot.fetch 访问这个域名 | 是 |
//! | `server` | 运行声明的后台服务命令 | 是 |
//! | `ai` | 界面的 riot.ai.complete：Riot 代调模型（见 app_ai） | 是 |
//! | `notifications` | 界面的 riot.notify：发系统通知 | 是 |
//! | `files` | 界面的 riot.files：系统文件对话框，用户选哪个给哪个 | 是 |
//! | `menubar` | 在系统菜单栏 / 托盘放一项（界面的 riot.menubar、后台服务经本机接口） | 是 |
//! | `background` | 后台常驻：后台服务随 Riot 启动、退出了自动拉起（见 app_host） | 是 |
//! | `background.schedule` | 按计划调后台服务 | 还没有 |
//! | `env:<变量>` | 把这个环境变量注入后台服务 | 还没有 |
//! | `clipboard` / `folders` | 同名能力 | 还没有 |
//! | `chat.read` / `chat.send` | 读 / 发对话 | 还没有 |
//! | `exec:<程序>` | 在应用沙箱里跑这个程序 | 还没有 |
//!
//! 还没接上的能声明、能在权限页和确认页看到，没有任何效果（[`is_live`]）。接上
//! 一种时改那里；导入的应用确认时它们记成关着的（[`dormant_keys`]）。
//!
//! 权限变了只告知、不询问（[`changes`] / [`news`] / [`ack`]）：对话里改的由那
//! 一轮的应用更新条说，对话之外变的下次打开应用时说一次。

// 读写活动记录、量目录大小都是真实文件操作。
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::{LazyLock, Mutex, PoisonError};

use riot_protocol::{UiError, ui_error};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::apps::AppConsent;

// ── 声明 ──────────────────────────────────────────────────

/// 清单里的 `permissions`。每项带一句 `reason`，询问时原样给用户看。
///
/// `[约束]` 每个字段都宽松地读（[`lenient`]）：清单是 agent 写的，一项写错了
/// （`"ai": true`、`"network": "x.com"`）不能让整个 `app.json` 读失败 —— 那样
/// 名字、服务端全没了，宿主下次改名还会把它写回成空的。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Declared {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub network: Option<NetworkDecl>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub env: Option<EnvDecl>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub ai: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub notifications: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub clipboard: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub files: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub folders: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub chat: Option<ChatDecl>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub exec: Option<ExecDecl>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub background: Option<BackgroundDecl>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    pub menubar: Option<Reason>,
}

impl Declared {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Reason {
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkDecl {
    pub domains: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct EnvDecl {
    pub vars: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ChatDecl {
    pub read: bool,
    pub send: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ExecDecl {
    pub programs: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct BackgroundDecl {
    pub resident: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    pub reason: String,
}

/// 宽松地读一项：对象照常读；`true` 当作「要了，没写理由」；`false` /
/// `null` / 写错了的都当没写。
pub fn lenient<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Bool(true) => Some(T::default()),
        serde_json::Value::Null | serde_json::Value::Bool(false) => None,
        other => serde_json::from_value(other).ok(),
    })
}

/// 同 [`lenient`]，给不是 `Option` 的字段：写错了就是默认值。
pub fn lenient_or_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}

// ── 权限列表（详情页、确认页） ─────────────────────────────

/// 一项权限在这台电脑上的状态（docs/APPS_PRODUCT.md §10）。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PermState {
    /// 生效着。
    On,
    /// 用户在权限页关掉了：应用用不了，也不会来问。
    Off,
    /// 这台电脑还没确认过这个应用：什么都不生效。
    Pending,
    /// Riot 还没接上这种权限：能声明、能看，没有任何效果。
    Unsupported,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionItem {
    /// 开关用的键（见模块头）。
    pub key: String,
    /// 种类：`network`、`server`、`env`、`ai`……，界面据此选文案和图标。
    pub kind: &'static str,
    /// 对象：域名、变量名、程序名、后台服务的命令。
    pub target: Option<String>,
    pub reason: String,
    pub state: PermState,
    /// 高危：确认页上排最前、单独说明它实际能做什么。
    pub high_risk: bool,
}

impl PermissionItem {
    /// 用来比较"权限变了没有"的标识。后台服务带上命令：命令改了也算变了。
    fn sig(&self) -> String {
        match (self.kind, &self.target) {
            ("server", Some(cmd)) => format!("server:{cmd}"),
            _ => self.key.clone(),
        }
    }
}

/// 这一项权限真正接上了没有（docs/APPS_PRODUCT.md §10.6）。按键认：后台常驻
/// 接上了，按计划运行（`background.schedule`）还没有，两样同一个种类。
fn is_live(key: &str) -> bool {
    key == "server"
        || key.starts_with("network:")
        || matches!(key, "ai" | "notifications" | "files" | "menubar" | "background")
}

/// 界面要用一项"整项开关"的能力（[`USE_KEYS`]）：清单声明了、这台电脑信任
/// 这个应用、用户没在权限页关掉，才行。联网按域名判、后台服务另有闸，不走
/// 这里（`widget_fetch`、[`crate::apps::server_gate`]）。
///
/// 界面那头也会判，这里是作数的那一次：界面判错了、有人绕过界面直接调命令，
/// 都过不去。
pub fn check_use(root: &Path, id: &str, key: &str) -> Result<(), UiError> {
    if !USE_KEYS.contains(&key) {
        return Err(ui_error!("host.apps.badPermission", key = key));
    }
    let m = crate::apps::manifest(root, id)?;
    let c = crate::apps::consent_of(root, id);
    if !list(&m.permissions, m.server.as_deref(), &c).iter().any(|p| p.key == key) {
        return Err(ui_error!("host.apps.undeclaredPermission", key = key));
    }
    match gate(&c, key) {
        Gate::Ok => Ok(()),
        Gate::Untrusted => Err(ui_error!("host.apps.untrusted")),
        Gate::Off => Err(ui_error!("host.apps.permissionOffKey", key = key)),
    }
}

/// 两条通知之间至少隔多久（按应用）。
pub const NOTIFY_GAP: std::time::Duration = std::time::Duration::from_secs(3);

/// 这个应用现在能不能再发一条通知：离它上一条不到 [`NOTIFY_GAP`] 就拒。
/// 应用是模型写的代码，一个循环里调 `riot.notify` 能把通知中心刷满。
pub fn notify_slot(id: &str) -> Result<(), UiError> {
    notify_slot_at(id, std::time::Instant::now())
}

/// [`notify_slot`]，时刻由调用方给（测试里好拨时间）。
fn notify_slot_at(id: &str, now: std::time::Instant) -> Result<(), UiError> {
    static LAST: LazyLock<Mutex<HashMap<String, std::time::Instant>>> = LazyLock::new(Mutex::default);
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if last.get(id).is_some_and(|t| now.saturating_duration_since(*t) < NOTIFY_GAP) {
        return Err(ui_error!("host.apps.notifyTooFast", secs = NOTIFY_GAP.as_secs()));
    }
    last.insert(id.to_owned(), now);
    Ok(())
}

/// [`check_use`] 认的键：一项就是一个开关、没有对象（域名、变量名）的那几种。
pub const USE_KEYS: [&str; 4] = ["ai", "notifications", "files", "menubar"];

/// 现在能不能用一项权限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Ok,
    /// 这台电脑还没确认过这个应用。
    Untrusted,
    /// 用户在权限页关掉了这一项。
    Off,
}

pub(crate) fn gate(c: &AppConsent, key: &str) -> Gate {
    if !c.trusted {
        Gate::Untrusted
    } else if c.off.iter().any(|k| k == key) {
        Gate::Off
    } else {
        Gate::Ok
    }
}

/// 一个应用的全部权限：清单里声明的每一项，一项不多。没声明的用不了，也就
/// 没有什么可列。
pub(crate) fn list(declared: &Declared, server: Option<&[String]>, c: &AppConsent) -> Vec<PermissionItem> {
    let mut out = Vec::new();
    let mut push = |key: String, kind: &'static str, target: Option<String>, reason: &str, high_risk| {
        let state = if !is_live(&key) {
            PermState::Unsupported
        } else {
            match gate(c, &key) {
                Gate::Ok => PermState::On,
                Gate::Off => PermState::Off,
                Gate::Untrusted => PermState::Pending,
            }
        };
        out.push(PermissionItem { key, kind, target, reason: reason.to_owned(), state, high_risk });
    };
    if let Some(cmd) = server {
        push("server".into(), "server", Some(cmd.join(" ")), "", true);
    }
    let mut declared_hosts: Vec<String> = Vec::new();
    if let Some(n) = &declared.network {
        for d in &n.domains {
            let host = d.trim().to_ascii_lowercase();
            if host.is_empty() || declared_hosts.contains(&host) {
                continue;
            }
            push(format!("network:{host}"), "network", Some(host.clone()), &n.reason, false);
            declared_hosts.push(host);
        }
    }
    if let Some(e) = &declared.env {
        for v in &e.vars {
            push(format!("env:{v}"), "env", Some(v.clone()), &e.reason, true);
        }
    }
    for (decl, key, high) in [
        (&declared.ai, "ai", true),
        (&declared.notifications, "notifications", false),
        (&declared.clipboard, "clipboard", false),
        (&declared.files, "files", false),
        (&declared.folders, "folders", true),
        (&declared.menubar, "menubar", false),
    ] {
        if let Some(r) = decl {
            push(key.into(), key_kind(key), None, &r.reason, high);
        }
    }
    if let Some(ch) = &declared.chat {
        for (on, key) in [(ch.read, "chat.read"), (ch.send, "chat.send")] {
            if on {
                push(key.into(), "chat", Some(key.trim_start_matches("chat.").to_owned()), &ch.reason, true);
            }
        }
    }
    if let Some(x) = &declared.exec {
        for p in &x.programs {
            push(format!("exec:{p}"), "exec", Some(p.clone()), &x.reason, true);
        }
    }
    if let Some(b) = &declared.background {
        // 两样分开列：常驻接上了，按计划运行还没有 —— 合成一项的话，只声明了
        // 计划的应用会显示成「生效着」，而它什么都不会发生。
        if b.resident {
            push("background".into(), "background", Some("resident".to_owned()), &b.reason, true);
        }
        if let Some(s) = b.schedule.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            push("background.schedule".into(), "background", Some(s.to_owned()), &b.reason, true);
        }
    }
    out
}

/// 这个应用的后台服务现在该不该常驻：声明了 `background.resident`，这台电脑
/// 信任它，「后台常驻」和「后台服务」两项用户都没关。没声明 `server` 的没有
/// 东西可常驻（界面不常驻，见 docs/APPS.md §6）。
pub(crate) fn resident(declared: &Declared, server: Option<&[String]>, c: &AppConsent) -> bool {
    server.is_some()
        && declared.background.as_ref().is_some_and(|b| b.resident)
        && gate(c, "background") == Gate::Ok
        && gate(c, "server") == Gate::Ok
}

fn key_kind(key: &str) -> &'static str {
    match key {
        "ai" => "ai",
        "notifications" => "notifications",
        "clipboard" => "clipboard",
        "files" => "files",
        "folders" => "folders",
        "menubar" => "menubar",
        _ => "other",
    }
}

/// 声明了的、真正接上了的权限的键（记录过渡时逐项对旧的允许 / 拒绝）。
pub(crate) fn live_keys(declared: &Declared, server: Option<&[String]>) -> Vec<String> {
    list(declared, server, &AppConsent::default())
        .into_iter()
        .filter(|p| is_live(&p.key))
        .map(|p| p.key)
        .collect()
}

/// 声明了、但 Riot 还没接上的权限的键。导入的应用确认时把它们记成关着的
/// （见 [`crate::apps::trust`]）。
pub(crate) fn dormant_keys(declared: &Declared, server: Option<&[String]>) -> Vec<String> {
    list(declared, server, &AppConsent::default())
        .into_iter()
        .filter(|p| !is_live(&p.key))
        .map(|p| p.key)
        .collect()
}

/// riot.fetch 现在能访问的域名：应用已信任、清单声明了、用户没关掉的。
pub(crate) fn allowed_domains(declared: &Declared, c: &AppConsent) -> Vec<String> {
    crate::apps::declared_domains(declared)
        .into_iter()
        .filter(|h| gate(c, &format!("network:{h}")) == Gate::Ok)
        .collect()
}

/// 权限页上开 / 关一项。只有已信任的应用、声明了的、真正接上了的权限能动。
pub fn set(root: &Path, id: &str, key: &str, on: bool) -> Result<(), UiError> {
    let m = crate::apps::manifest(root, id)?;
    let c = crate::apps::consent_of(root, id);
    if !c.trusted {
        return Err(ui_error!("host.apps.untrusted"));
    }
    let known = list(&m.permissions, m.server.as_deref(), &c)
        .iter()
        .any(|p| p.key == key && is_live(&p.key));
    if !known {
        return Err(ui_error!("host.apps.badPermission", key = key));
    }
    crate::apps::edit_consent(root, id, |c| {
        c.off.retain(|k| k != key);
        if !on {
            c.off.push(key.to_owned());
            c.off.sort();
        }
    })?;
    record(root, id, "permission", key, if on { "on" } else { "off" });
    Ok(())
}

/// 一个应用的权限列表（详情页、确认页）。
pub fn of(root: &Path, id: &str) -> Result<Vec<PermissionItem>, UiError> {
    let m = crate::apps::manifest(root, id)?;
    Ok(list(&m.permissions, m.server.as_deref(), &crate::apps::consent_of(root, id)))
}

// ── 权限变了要告诉用户 ────────────────────────────────────

/// 权限声明的一次变化：多了哪些、少了哪些。后台服务换了命令 = 少了旧的那条、
/// 多了新的那条（界面合成一句「命令改成了…」）。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermChanges {
    pub added: Vec<PermissionItem>,
    pub removed: Vec<PermissionItem>,
}

/// 现在声明的全部权限的标识（[`PermissionItem::sig`]），排过序。记在本机的
/// `seen` 里：下次声明和它不一样，就是有变化要告知。
pub(crate) fn signature(declared: &Declared, server: Option<&[String]>) -> Vec<String> {
    let mut v: Vec<String> = list(declared, server, &AppConsent::default()).iter().map(PermissionItem::sig).collect();
    v.sort();
    v.dedup();
    v
}

/// 从 `old`（一份 [`signature`]）到现在这份声明，变了什么。
pub(crate) fn changes(old: &[String], declared: &Declared, server: Option<&[String]>) -> PermChanges {
    // 状态对「变了什么」没有意义，统一按已信任、全开来列。
    let all_on = AppConsent { trusted: true, ..AppConsent::default() };
    let now = list(declared, server, &all_on);
    let now_sigs: Vec<String> = now.iter().map(PermissionItem::sig).collect();
    PermChanges {
        added: now.into_iter().filter(|p| !old.contains(&p.sig())).collect(),
        removed: old.iter().filter(|s| !now_sigs.contains(s)).map(|s| item_of_sig(s)).collect(),
    }
}

/// 一个已经不在清单里的权限：只剩标识，种类和对象从它上面认回来，理由没有了。
fn item_of_sig(sig: &str) -> PermissionItem {
    let (key, kind, target, high_risk): (String, &'static str, Option<String>, bool) =
        if let Some(cmd) = sig.strip_prefix("server:") {
            ("server".into(), "server", Some(cmd.to_owned()), true)
        } else if let Some(host) = sig.strip_prefix("network:") {
            (sig.to_owned(), "network", Some(host.to_owned()), false)
        } else if let Some(var) = sig.strip_prefix("env:") {
            (sig.to_owned(), "env", Some(var.to_owned()), true)
        } else if let Some(program) = sig.strip_prefix("exec:") {
            (sig.to_owned(), "exec", Some(program.to_owned()), true)
        } else if let Some(what) = sig.strip_prefix("chat.") {
            (sig.to_owned(), "chat", Some(what.to_owned()), true)
        } else if sig == "background" {
            (sig.to_owned(), "background", Some("resident".to_owned()), true)
        } else if sig == "background.schedule" {
            // 计划本身不在标识里，只知道"曾经有过一个"。
            (sig.to_owned(), "background", Some("…".to_owned()), true)
        } else if sig == "server" {
            (sig.to_owned(), "server", None, true)
        } else {
            (sig.to_owned(), key_kind(sig), None, matches!(sig, "ai" | "folders"))
        };
    PermissionItem { key, kind, target, reason: String::new(), state: PermState::Unsupported, high_risk }
}

/// 已信任的应用，清单里的权限和用户上次知道的不一样了（在对话之外被改的：
/// 用户自己动了文件、别的程序动了清单）。运行页据此在应用上方告知一次
/// （docs/APPS_PRODUCT.md §10.5）。待确认的应用不算：它整个还没被看过。
pub fn news(root: &Path, id: &str) -> Result<PermChanges, UiError> {
    let m = crate::apps::manifest(root, id)?;
    let c = crate::apps::consent_of(root, id);
    if !c.trusted {
        return Ok(PermChanges::default());
    }
    Ok(changes(&c.seen, &m.permissions, m.server.as_deref()))
}

/// 用户看到了现在的权限（点了「知道了」）。
pub fn ack(root: &Path, id: &str) -> Result<(), UiError> {
    let m = crate::apps::manifest(root, id)?;
    let seen = signature(&m.permissions, m.server.as_deref());
    crate::apps::edit_consent(root, id, |c| {
        if c.trusted {
            c.seen = seen;
        }
    })
}

// ── 活动记录 ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub ts_ms: u64,
    /// `network`、`server`、`permission`……
    pub kind: String,
    /// 对象：域名、命令、权限键……
    pub target: String,
    /// 结果或补充：HTTP 状态、`start` / `stop`、`allowed`……
    pub detail: String,
}

/// 活动记录最多多大。满了丢掉早的一半。
const ACTIVITY_MAX: u64 = 512 * 1024;
/// 同一个应用、同一种、同一个对象，多久最多记一次。轮询行情的应用每几秒一次
/// 请求，一条不落地记就把记录刷成了一面墙，真正要看的那几条反而找不到。
const ACTIVITY_THROTTLE_MS: u64 = 60_000;

const ACTIVITY_FILE: &str = "activity.jsonl";

fn activity_path(root: &Path, id: &str) -> std::path::PathBuf {
    crate::apps::data_dir(root, id).join(ACTIVITY_FILE)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 记一条。失败只打日志 —— 记录是给人看的，不能挡住应用干活。
pub fn record(root: &Path, id: &str, kind: &str, target: &str, detail: &str) {
    static LAST: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);
    if crate::apps::check_id(id).is_err() {
        return;
    }
    let now = now_ms();
    {
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        let k = format!("{id}\u{1f}{kind}\u{1f}{target}\u{1f}{detail}");
        if last.get(&k).is_some_and(|t| now.saturating_sub(*t) < ACTIVITY_THROTTLE_MS) {
            return;
        }
        last.insert(k, now);
    }
    let line = Activity { ts_ms: now, kind: kind.into(), target: target.into(), detail: detail.into() };
    let Ok(mut text) = serde_json::to_string(&line) else { return };
    text.push('\n');
    let written = (|| -> std::io::Result<()> {
        // 数据目录在沙箱里可写：路径上的符号链接先摘掉，不然这一行就追加到
        // 链接那头的文件里去了（见 apps::data_path）。
        let path = crate::apps::data_path(root, id, &[ACTIVITY_FILE], true)
            .ok_or_else(|| std::io::Error::other("the app's data directory is not writable"))?;
        if fs::metadata(&path).is_ok_and(|m| m.len() > ACTIVITY_MAX) {
            let all = fs::read_to_string(&path)?;
            let lines: Vec<&str> = all.lines().collect();
            let keep = lines[lines.len() / 2..].join("\n") + "\n";
            fs::write(&path, keep)?;
        }
        fs::OpenOptions::new().create(true).append(true).open(&path)?.write_all(text.as_bytes())
    })();
    if let Err(e) = written {
        tracing::warn!(app = %id, error = %e, "应用活动记录没写上");
    }
}

/// 一页活动记录。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActivityPage {
    /// 这一页，新的在前。
    pub items: Vec<Activity>,
    /// 一共多少条。
    pub total: usize,
}

/// 活动记录的一页：从最新的往前数，跳过 `offset` 条、取 `limit` 条。文件有
/// 上限（[`ACTIVITY_MAX`]），整份读进来再切就行。
pub fn activity(root: &Path, id: &str, offset: usize, limit: usize) -> Result<ActivityPage, UiError> {
    crate::apps::check_id(id)?;
    // 路径上有符号链接的不读（见 apps::data_path）。
    let text = crate::apps::data_path(root, id, &[ACTIVITY_FILE], false)
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default();
    let all: Vec<Activity> = text.lines().rev().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let total = all.len();
    Ok(ActivityPage { items: all.into_iter().skip(offset).take(limit).collect(), total })
}

/// 清空活动记录（详情页「日志 → 清除」）。
pub fn activity_clear(root: &Path, id: &str) -> Result<(), UiError> {
    crate::apps::check_id(id)?;
    match fs::remove_file(activity_path(root, id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(ui_error!("host.apps.io"; e)),
        _ => Ok(()),
    }
}

// ── 封面、占用 ────────────────────────────────────────────

/// 封面最大多少。卡片上一张缩略图，不是原图。
pub(crate) const COVER_MAX: u64 = 2 * 1024 * 1024;

/// 清单里 `cover` 指的文件，能当封面用才给：在应用包里（能分享）、按扩展名
/// 是图片、不超上限。卡片上「有没有封面」和取图走同一个判断，两边不会一个说
/// 有、一个取不到。
pub(crate) fn cover_file(root: &Path, id: &str, rel: &str) -> Option<std::path::PathBuf> {
    let rel = rel.trim();
    let path = crate::apps::package_file(root, id, rel.trim_start_matches("./"))?;
    let image = crate::app_host::content_type(&path).starts_with("image/");
    (image && fs::metadata(&path).is_ok_and(|m| m.len() <= COVER_MAX)).then_some(path)
}

/// 清单里声明的封面，作 `data:` 网址。只认应用包里能分享的图片文件。
pub fn cover(root: &Path, id: &str) -> Result<Option<String>, UiError> {
    use base64::Engine as _;
    let m = crate::apps::manifest(root, id)?;
    let Some(path) = m.cover.as_deref().and_then(|rel| cover_file(root, id, rel)) else {
        return Ok(None);
    };
    let mime = crate::app_host::content_type(&path);
    let bytes = fs::read(&path).map_err(|e| ui_error!("host.apps.io"; e))?;
    Ok(Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))))
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// 应用包（不含版本历史）。依赖目录（node_modules）也算 —— 它确实占着盘。
    pub package_bytes: u64,
    /// 版本历史（`.git`）。
    pub history_bytes: u64,
    /// 本机数据（riot.storage、服务端数据、日志、活动记录）。
    pub data_bytes: u64,
    /// 本机数据目录（「在访达中显示」）。
    pub data_dir: String,
}

pub fn usage(root: &Path, id: &str) -> Result<Usage, UiError> {
    let m = crate::apps::manifest(root, id)?;
    let history = dir_size(&m.dir.join(".git"));
    Ok(Usage {
        package_bytes: dir_size(&m.dir).saturating_sub(history),
        history_bytes: history,
        data_bytes: dir_size(&crate::apps::data_dir(root, id)),
        data_dir: crate::apps::data_dir(root, id).to_string_lossy().into_owned(),
    })
}

/// 目录总大小。不跟符号链接（链出去的东西不算这个应用的）。
fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(Result::ok) {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => total += e.metadata().map_or(0, |m| m.len()),
                _ => {}
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("apps");
        fs::create_dir_all(&root).expect("建");
        (tmp, root)
    }

    fn write_manifest(dir: &str, json: &str) {
        fs::write(Path::new(dir).join("app.json"), json).expect("写");
    }

    /// agent 写错一项权限，不能让整个清单读失败（名字、服务端跟着没了）。
    #[test]
    fn 清单里写错的权限不连累别的字段() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        write_manifest(
            &a.dir,
            r#"{"name":"看盘","server":{"command":["node","s.js"]},
               "permissions":{"ai":true,"network":"x.com","env":{"vars":["K"]},"exec":42}}"#,
        );
        let info = crate::apps::list(&root).remove(0);
        assert_eq!(info.name, "看盘");
        assert_eq!(info.server, Some(vec!["node".to_owned(), "s.js".to_owned()]));
        let keys: Vec<String> = of(&root, &a.id).expect("列").into_iter().map(|p| p.key).collect();
        assert_eq!(keys, vec!["server", "env:K", "ai"], "写对的留下，写错的当没写");
    }

    #[test]
    fn 没声明的域名开不了() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        assert!(set(&root, &a.id, "network:evil.com", true).is_err());
        assert!(crate::apps::list(&root)[0].domains.is_empty());
    }

    /// 跳转到没声明的域名、用户点了允许：记进清单，权限页列着、能关，也不再
    /// 弹"权限变了"。本机 / 内网的名字不收。
    #[test]
    fn 跳转域名允许后记进清单() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec!["api.com".into()], "").expect("建");
        crate::apps::allow_domain(&root, &a.id, "CDN.example.com.").expect("允许");
        let info = crate::apps::list(&root).remove(0);
        assert!(info.declared_domains.contains(&"cdn.example.com".to_owned()), "{:?}", info.declared_domains);
        assert!(info.domains.contains(&"cdn.example.com".to_owned()));
        assert!(of(&root, &a.id).expect("列").iter().any(|p| p.key == "network:cdn.example.com"));
        let n = news(&root, &a.id).expect("新");
        assert!(n.added.is_empty() && n.removed.is_empty(), "用户刚点头加的，不该再告知");

        assert!(crate::apps::allow_domain(&root, &a.id, "localhost").is_err());
        assert!(crate::apps::allow_domain(&root, &a.id, "192.168.1.1").is_err());
    }

    #[test]
    fn 组件存成应用时访问过的域名算声明() {
        let (_t, root) = root();
        crate::apps::create(&root, "x", "", "<p/>", vec!["Q.com".into()], "widget").expect("建");
        let info = crate::apps::list(&root).remove(0);
        assert_eq!(info.declared_domains, vec!["q.com".to_owned()]);
        assert_eq!(info.domains, vec!["q.com".to_owned()]);
    }

    /// 已信任的应用：声明的、接上了的权限直接生效，用户可以逐项关；还没接上的
    /// 种类只是列着。
    #[test]
    fn 声明即生效_逐项开关() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        write_manifest(
            &a.dir,
            r#"{"name":"x","server":{"command":["node","s.js"]},"permissions":{
                "network":{"domains":["A.com","b.com"],"reason":"行情"},
                "env":{"vars":["TOKEN"]},
                "chat":{"read":true,"reason":"读对话"},
                "files":{"reason":"导入"}}}"#,
        );
        let state = |k: &str| of(&root, &a.id).expect("列").into_iter().find(|p| p.key == k).map(|p| p.state);
        assert_eq!(state("server"), Some(PermState::On));
        assert_eq!(state("network:a.com"), Some(PermState::On));
        assert_eq!(state("env:TOKEN"), Some(PermState::Unsupported));
        assert_eq!(state("chat.read"), Some(PermState::Unsupported));
        assert_eq!(state("chat.send"), None, "没声明的不列");
        assert_eq!(state("files"), Some(PermState::On), "文件对话框接上了：声明即生效");

        set(&root, &a.id, "network:a.com", false).expect("关");
        assert_eq!(state("network:a.com"), Some(PermState::Off));
        assert_eq!(crate::apps::list(&root)[0].domains, vec!["b.com".to_owned()], "riot.fetch 用的同一份");
        assert_eq!(crate::apps::list(&root)[0].declared_domains.len(), 2, "关掉不删声明");
        set(&root, &a.id, "network:a.com", true).expect("再打开");
        assert_eq!(state("network:a.com"), Some(PermState::On));
        set(&root, &a.id, "server", false).expect("关后台服务");
        assert_eq!(crate::apps::server_gate(&root, &a.id), Gate::Off);
        assert!(set(&root, &a.id, "env:TOKEN", true).is_err(), "还没接上的种类没有开关");
        assert!(set(&root, &a.id, "rm -rf", true).is_err(), "不认的键拒绝");

        let acts = activity(&root, &a.id, 0, 10).expect("记录").items;
        let got: Vec<(&str, &str)> = acts.iter().map(|x| (x.target.as_str(), x.detail.as_str())).collect();
        assert_eq!(got, vec![("server", "off"), ("network:a.com", "on"), ("network:a.com", "off")]);
    }

    /// 模型、通知、文件对话框：清单声明了、应用已信任、用户没关，才能用。
    /// 这是宿主作数的那一次判断 —— 界面判错了、有人绕过界面直接调命令，都过不去。
    #[test]
    fn 整项开关的能力_声明了没关才能用() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        let key = |r: Result<(), UiError>| r.err().map(|e| e.key().to_owned());
        for k in USE_KEYS {
            assert_eq!(key(check_use(&root, &a.id, k)).as_deref(), Some("host.apps.undeclaredPermission"), "{k}");
        }
        write_manifest(
            &a.dir,
            r#"{"name":"x","permissions":{"ai":{"reason":"点评"},"notifications":true,"files":{},"menubar":{}}}"#,
        );
        for k in USE_KEYS {
            assert_eq!(check_use(&root, &a.id, k), Ok(()), "{k}：声明即生效");
        }
        // 用户关掉一项：只有那一项用不了。
        set(&root, &a.id, "ai", false).expect("关");
        assert_eq!(key(check_use(&root, &a.id, "ai")).as_deref(), Some("host.apps.permissionOffKey"));
        assert_eq!(check_use(&root, &a.id, "notifications"), Ok(()));
        // 这台电脑没确认过的应用：什么都用不了。
        crate::apps::edit_consent(&root, &a.id, |c| c.trusted = false).expect("当成导入的");
        assert_eq!(key(check_use(&root, &a.id, "files")).as_deref(), Some("host.apps.untrusted"));
        // 不归这里管的键（联网按域名判、后台服务另有闸）不放行。
        crate::apps::edit_consent(&root, &a.id, |c| c.trusted = true).expect("信任");
        for k in ["network:a.com", "server", "clipboard", "exec:ffmpeg", ""] {
            assert_eq!(key(check_use(&root, &a.id, k)).as_deref(), Some("host.apps.badPermission"), "{k}");
        }
    }

    /// 后台常驻接上了，按计划运行还没有：两样分开列，各是各的状态。
    #[test]
    fn 后台常驻和按计划运行分开列() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        write_manifest(
            &a.dir,
            r#"{"name":"x","server":{"command":["node","s.js"]},"permissions":{
                "background":{"resident":true,"schedule":"0 16 * * 1-5","reason":"盯盘"},
                "menubar":{"reason":"显示现价"}}}"#,
        );
        let items = of(&root, &a.id).expect("列");
        let state = |k: &str| items.iter().find(|p| p.key == k).map(|p| (p.state, p.target.clone()));
        assert_eq!(state("background"), Some((PermState::On, Some("resident".to_owned()))));
        assert_eq!(
            state("background.schedule"),
            Some((PermState::Unsupported, Some("0 16 * * 1-5".to_owned()))),
            "按计划运行还没接上，不能显示成生效着"
        );
        assert_eq!(state("menubar"), Some((PermState::On, None)));
        assert!(set(&root, &a.id, "background.schedule", false).is_err(), "没接上的没有开关");

        // 只声明了计划的应用：没有「后台常驻」那一项，也不常驻。
        write_manifest(
            &a.dir,
            r#"{"name":"x","server":{"command":["node","s.js"]},"permissions":{"background":{"schedule":"0 16 * * 1-5"}}}"#,
        );
        let keys: Vec<String> = of(&root, &a.id).expect("列").into_iter().map(|p| p.key).collect();
        assert_eq!(keys, vec!["server", "background.schedule"]);
        assert!(!crate::apps::is_resident(&root, &a.id));
    }

    /// 常驻要四样都成立：声明了、有后台服务、应用已信任、两项开关都没关。
    #[test]
    fn 什么时候算常驻() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        let resident = || crate::apps::is_resident(&root, &a.id);
        write_manifest(&a.dir, r#"{"name":"x","permissions":{"background":{"resident":true}}}"#);
        assert!(!resident(), "没有后台服务，没有东西可常驻");
        write_manifest(&a.dir, r#"{"name":"x","server":{"command":["node","s.js"]}}"#);
        assert!(!resident(), "没声明常驻");
        write_manifest(
            &a.dir,
            r#"{"name":"x","server":{"command":["node","s.js"]},"permissions":{"background":{"resident":true}}}"#,
        );
        assert!(resident());
        assert_eq!(crate::apps::resident_ids(&root), vec![a.id.clone()]);
        set(&root, &a.id, "background", false).expect("关常驻");
        assert!(!resident(), "用户关了常驻");
        set(&root, &a.id, "background", true).expect("开");
        set(&root, &a.id, "server", false).expect("关后台服务");
        assert!(!resident(), "后台服务被关了");
        set(&root, &a.id, "server", true).expect("开");
        crate::apps::edit_consent(&root, &a.id, |c| c.trusted = false).expect("当成导入的");
        assert!(!resident(), "这台电脑没确认过的应用不常驻");
        assert!(crate::apps::resident_ids(&root).is_empty());
    }

    #[test]
    fn 通知有最小间隔_各应用各算各的() {
        let t0 = std::time::Instant::now();
        let id = "app-notify-gap-test";
        assert_eq!(notify_slot_at(id, t0), Ok(()));
        let soon = notify_slot_at(id, t0 + NOTIFY_GAP / 2).expect_err("太快");
        assert_eq!(soon.key(), "host.apps.notifyTooFast");
        assert_eq!(notify_slot_at("app-notify-gap-other", t0 + NOTIFY_GAP / 2), Ok(()), "别的应用不受影响");
        assert_eq!(notify_slot_at(id, t0 + NOTIFY_GAP), Ok(()), "隔够了");
        // 被拒的那一次不往后推间隔。
        assert_eq!(notify_slot_at(id, t0 + NOTIFY_GAP * 2), Ok(()));
    }

    /// 导入的应用：确认时已经接上的能力随信任生效，还没接上的记成关着的。
    #[test]
    fn 导入的应用_接上的随信任生效_没接上的默认关() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        write_manifest(&a.dir, r#"{"name":"x","permissions":{"ai":{},"files":{},"clipboard":{}}}"#);
        crate::apps::edit_consent(&root, &a.id, |c| *c = AppConsent::default()).expect("当成导入的");
        crate::apps::trust(&root, &a.id).expect("信任");
        assert_eq!(check_use(&root, &a.id, "ai"), Ok(()));
        assert_eq!(check_use(&root, &a.id, "files"), Ok(()));
        assert_eq!(crate::apps::consent_of(&root, &a.id).off, vec!["clipboard".to_owned()]);
    }

    /// 待确认的应用什么都不生效，开关也动不了；确认之后全部生效。
    #[test]
    fn 待确认的应用什么都不生效() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec!["a.com".into()], "").expect("建");
        crate::apps::edit_consent(&root, &a.id, |c| *c = AppConsent::default()).expect("当成导入的");
        let list = of(&root, &a.id).expect("列");
        assert!(list.iter().all(|p| p.state == PermState::Pending), "{list:?}");
        assert!(crate::apps::list(&root)[0].domains.is_empty());
        assert_eq!(set(&root, &a.id, "network:a.com", true).expect_err("动不了").key(), "host.apps.untrusted");
        assert_eq!(news(&root, &a.id).expect("变化"), PermChanges::default(), "整个还没看过，谈不上变化");
        crate::apps::trust(&root, &a.id).expect("信任");
        assert_eq!(crate::apps::list(&root)[0].domains, vec!["a.com".to_owned()]);
    }

    /// 权限在对话之外变了（没经过一轮结束的存版本）：告知一次，点了「知道了」就不再说。
    #[test]
    fn 权限变了告知一次() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec!["a.com".into()], "").expect("建");
        assert_eq!(news(&root, &a.id).expect("变化"), PermChanges::default());
        write_manifest(
            &a.dir,
            r#"{"name":"x","server":{"command":["node","s.js"]},
                "permissions":{"network":{"domains":["b.com"],"reason":"新行情"}}}"#,
        );
        let n = news(&root, &a.id).expect("变化");
        let keys = |v: &[PermissionItem]| v.iter().map(|p| (p.key.clone(), p.target.clone().unwrap_or_default())).collect::<Vec<_>>();
        assert_eq!(keys(&n.added), vec![("server".into(), "node s.js".into()), ("network:b.com".into(), "b.com".into())]);
        assert_eq!(n.added[1].reason, "新行情");
        assert_eq!(keys(&n.removed), vec![("network:a.com".into(), "a.com".into())]);
        ack(&root, &a.id).expect("知道了");
        assert_eq!(news(&root, &a.id).expect("变化"), PermChanges::default());
        // 后台服务换了命令：少了旧的那条、多了新的那条。
        write_manifest(
            &a.dir,
            r#"{"name":"x","server":{"command":["node","other.js"]},"permissions":{"network":{"domains":["b.com"]}}}"#,
        );
        let n = news(&root, &a.id).expect("变化");
        assert_eq!(keys(&n.added), vec![("server".into(), "node other.js".into())]);
        assert_eq!(keys(&n.removed), vec![("server".into(), "node s.js".into())]);
    }

    #[test]
    fn 活动记录限频且新的在前() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        for _ in 0..5 {
            record(&root, &a.id, "network", "a.com", "200");
        }
        record(&root, &a.id, "network", "b.com", "200");
        let acts = activity(&root, &a.id, 0, 10).expect("记录").items;
        assert_eq!(acts.iter().map(|x| x.target.as_str()).collect::<Vec<_>>(), vec!["b.com", "a.com"]);
        let page = activity(&root, &a.id, 1, 10).expect("第二页");
        assert_eq!((page.total, page.items.len(), page.items[0].target.as_str()), (2, 1, "a.com"));
        activity_clear(&root, &a.id).expect("清除");
        assert_eq!(activity(&root, &a.id, 0, 10).expect("记录").total, 0);
        activity_clear(&root, &a.id).expect("没有也不报错");
    }

    #[test]
    fn 封面只认包里的图片() {
        let (_t, root) = root();
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "").expect("建");
        assert_eq!(cover(&root, &a.id).expect("读"), None);
        fs::write(Path::new(&a.dir).join("cover.png"), b"\x89PNG").expect("写");
        write_manifest(&a.dir, r#"{"name":"x","cover":"./cover.png"}"#);
        assert!(cover(&root, &a.id).expect("读").is_some_and(|u| u.starts_with("data:image/png;base64,")));
        assert!(crate::apps::list(&root)[0].has_cover);
        write_manifest(&a.dir, r#"{"name":"x","cover":"../../apps-consent.json"}"#);
        assert_eq!(cover(&root, &a.id).expect("读"), None, "跳出应用包的不给");
        assert!(!crate::apps::list(&root)[0].has_cover, "取不到的不算有封面");
        write_manifest(&a.dir, r#"{"name":"x","cover":"index.html"}"#);
        assert_eq!(cover(&root, &a.id).expect("读"), None, "不是图片不给");
    }
}
