//! 机密值的保险箱：设置层（用户在「设置 → 环境变量」里配的）和会话层
//! （工具在会话里取到、临时存着的）。设计见 `docs/SECRET_FLOW_DESIGN.md`。
//!
//! 这些值**不进上下文**：模型只知道名字，用 `${env:NAME}` / `$NAME` 引用，
//! 值在执行前的最后一步才换进去。万一值出现在工具输出里（`echo $KEY`、
//! `cat .env`、页面把令牌回显出来），出口遮蔽（[`mask`]）把它换成
//! `[已遮蔽：$NAME]` 再交给模型。
//!
//! # 设置层
//!
//! 一份进程级的表：内核一个进程服务所有会话，变量是应用级设置，不分会话。
//! 每个变量带一个范围（见 `riot_protocol::secret`），没写的是「不限」——
//! 和引入范围之前的行为一样。范围里不含 `process` 的变量不注入子进程。
//! 宿主每轮随 `TurnConfig` 带一份全量，设置里改了另外推一次（`env.set`）
//! —— 跑轮中经 `RequestEnv` 表单填的值，下一条命令就要用得上，不能等到
//! 下一轮。设置层的值注入每个子进程（[`snapshot`]，见 riot-kernel 的
//! `UserEnvRunner`）。
//!
//! # 会话层
//!
//! 按会话分开，只在内存里，内核重启就没了（取到的多是登录态令牌，本来就
//! 会过期；不落盘就不用回答"加密存在哪、删会话时清干净没有"）。
//!
//! `[约束]` 会话层的值**不**进 [`snapshot`]，不自动注入子进程：子进程把值
//! 送去哪里，执行方看不到。命令要用它得显式引用，由调用方单独处理。
//!
//! `[约束]` 会话层和设置层**同名时拒绝存**（[`PutError::TakenBySettings`]）。
//! 静默遮盖的话，用户配的 `GITHUB_TOKEN` 会被一次取值悄悄换掉，而命令照样
//! 跑得通。
//!
//! 放在 riot-tools 而不是内核：遮蔽在这一层的调度器里做，内核只负责写入
//! 和注入，几处读同一份。

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

use base64::Engine as _;
use riot_protocol::secret::{Destination, Secret, default_scope, scope_allows, valid_env_name};

/// 设置层的一个变量。
#[derive(Clone)]
struct SettingsVar {
    name: String,
    value: String,
    scope: Vec<String>,
}

/// 设置层：当前生效的变量，按名字排序。
static STORE: LazyLock<RwLock<Vec<SettingsVar>>> = LazyLock::new(|| RwLock::new(Vec::new()));

/// 会话层的一个值。
#[derive(Clone)]
struct SessionVar {
    name: String,
    value: Secret<String>,
    /// 从哪儿取的，给人看（"app.example.com 的 Cookie sid"）。
    source: String,
    /// 允许送到哪儿（见 `riot_protocol::secret`）。
    scope: Vec<String>,
    /// 存入时刻（毫秒）。
    created_ms: u64,
}

/// 按会话 id 分开的表。
type PerSession<T> = LazyLock<RwLock<HashMap<String, Vec<T>>>>;

/// 会话层：会话 id → 这个会话存的值。
static SESSION: PerSession<SessionVar> = LazyLock::new(|| RwLock::new(HashMap::new()));

/// 名字表：会话 id → 存过的 (名字, 来源)。值删了名字还留着 —— 引用找不到值
/// 时，靠它区分"存过、已失效"和"从没存过"，前者能告诉模型上次从哪取的。
static SEEN: PerSession<(String, String)> = LazyLock::new(|| RwLock::new(HashMap::new()));

/// 会话别名：子 agent 的会话 id → 父会话 id。子 agent 取的令牌父会话接着要用，
/// 所以两边读写同一份会话层。
static ALIAS: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

/// 处在「全部放行」档的会话。这些会话里查到的值一律当范围「不限」：
/// 用户选这一档就是要什么都不拦（见 `PermissionMode::Unattended`），
/// 敏感值的去向核对也一并交出去。内核在换档、开新一轮时同步。
static UNRESTRICTED: LazyLock<RwLock<std::collections::HashSet<String>>> =
    LazyLock::new(|| RwLock::new(std::collections::HashSet::new()));

/// 内核同步会话的权限档：`on` = 在「全部放行」。子 agent 跟着父会话走
/// （查值时按 [`resolve`] 换成父会话的 id）。
pub fn set_unrestricted(session: &str, on: bool) {
    let mut set = UNRESTRICTED.write().unwrap_or_else(|e| e.into_inner());
    if on {
        set.insert(session.to_owned());
    } else {
        set.remove(session);
    }
}

/// 这个会话（已经 resolve 过的 id）在不在「全部放行」。
fn unrestricted(session: &str) -> bool {
    UNRESTRICTED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session)
}

/// 返回给调用方的范围：「全部放行」的会话里一律「不限」。
fn effective_scope(session: &str, scope: &[String]) -> Vec<String> {
    if unrestricted(session) {
        vec!["*".to_owned()]
    } else {
        scope.to_vec()
    }
}

/// 比这短的值不遮：`1`、`true`、`dev` 这类会在输出里到处误伤，而它们
/// 本来也不是机密。
const MIN_MASK_LEN: usize = 6;

/// 整表替换，范围一律「不限」。空名字、空值丢掉。
pub fn set(vars: Vec<(String, String)>) {
    set_scoped(vars.into_iter().map(|(k, v)| (k, v, Vec::new())).collect());
}

/// 整表替换，带范围。范围为空的当「不限」（老宿主不发范围）。
pub fn set_scoped(vars: Vec<(String, String, Vec<String>)>) {
    let mut vars: Vec<SettingsVar> = vars
        .into_iter()
        .filter(|(k, v, _)| !k.trim().is_empty() && !v.is_empty())
        .map(|(name, value, scope)| SettingsVar {
            name,
            value,
            scope: if scope.is_empty() { default_scope() } else { scope },
        })
        .collect();
    vars.sort_by(|a, b| a.name.cmp(&b.name));
    vars.dedup_by(|a, b| a.name == b.name);
    *STORE.write().unwrap_or_else(|e| e.into_inner()) = vars;
}

/// 设置层里允许注入子进程的变量，给进程执行器用。**不含会话层**（见模块注释）。
pub fn snapshot() -> Vec<(String, String)> {
    STORE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|v| scope_allows(&v.scope, &Destination::Process))
        .map(|v| (v.name.clone(), v.value.clone()))
        .collect()
}

/// 设置层里配了没有。
pub fn is_set(name: &str) -> bool {
    STORE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|v| v.name == name)
}

/// 设置层全部变量的名字和「进不进子进程」，按名字排序。给变量目录用，不含值。
pub fn settings_names() -> Vec<(String, bool)> {
    STORE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|v| (v.name.clone(), scope_allows(&v.scope, &Destination::Process)))
        .collect()
}

// ── 组说明 ──────────────────────────────────────────────────
//
// 组说明（「PERF_SYSTEM：性能测试平台登录」）归宿主存，和变量一起推过来。
// 模型补写说明时经 [`describe_group`] 交回宿主 —— riot-tools 没有宿主通道，
// 由内核启动时装一个写入器（[`install_group_writer`]）。

/// 当前生效的组说明。
static GROUPS: LazyLock<RwLock<Vec<riot_protocol::UserEnvGroup>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));

/// 把一条组说明交给宿主存下的函数。
pub type GroupWriter = std::sync::Arc<
    dyn Fn(
            String,
            String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

static WRITER: LazyLock<RwLock<Option<GroupWriter>>> = LazyLock::new(|| RwLock::new(None));

/// 整表替换组说明。
pub fn set_groups(groups: Vec<riot_protocol::UserEnvGroup>) {
    *GROUPS.write().unwrap_or_else(|e| e.into_inner()) = groups;
}

/// 当前全部组说明。
pub fn groups() -> Vec<riot_protocol::UserEnvGroup> {
    GROUPS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 某个组现有的说明。
pub fn group_description(prefix: &str) -> Option<String> {
    GROUPS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|g| g.prefix == prefix)
        .map(|g| g.description.clone())
}

pub fn install_group_writer(writer: GroupWriter) {
    *WRITER.write().unwrap_or_else(|e| e.into_inner()) = Some(writer);
}

/// 存一条组说明：交给宿主落盘，成功后本地表立刻跟上（宿主随后还会推全量）。
pub async fn describe_group(prefix: &str, description: &str) -> Result<(), String> {
    let writer = WRITER.read().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(writer) = writer else {
        return Err("这个环境存不了组说明（没有连着应用）".to_owned());
    };
    writer(prefix.to_owned(), description.to_owned()).await?;
    let mut groups = GROUPS.write().unwrap_or_else(|e| e.into_inner());
    groups.retain(|g| g.prefix != prefix);
    groups.push(riot_protocol::UserEnvGroup {
        prefix: prefix.to_owned(),
        description: description.to_owned(),
    });
    groups.sort_by(|a, b| a.prefix.cmp(&b.prefix));
    Ok(())
}

/// 子 agent 的会话层就是父会话的那一份。
pub fn session_alias(child: &str, parent: &str) {
    if child == parent {
        return;
    }
    let parent = resolve(parent);
    ALIAS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(child.to_owned(), parent);
}

/// 别名解析到真正存值的那个会话。
fn resolve(session: &str) -> String {
    ALIAS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(session)
        .cloned()
        .unwrap_or_else(|| session.to_owned())
}

/// 往会话层存值失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutError {
    /// 名字不合法（见 [`valid_env_name`]）。
    InvalidName,
    /// 设置层已有同名变量。换个名字。
    TakenBySettings,
    /// 值是空的。
    Empty,
}

/// 往会话层存一个值。同名的会话层值直接覆盖（重新取一次令牌是常事）。
pub fn session_put(
    session: &str,
    name: &str,
    value: String,
    source: &str,
    scope: Vec<String>,
    now_ms: u64,
) -> Result<(), PutError> {
    if !valid_env_name(name) {
        return Err(PutError::InvalidName);
    }
    if value.is_empty() {
        return Err(PutError::Empty);
    }
    if is_set(name) {
        return Err(PutError::TakenBySettings);
    }
    let session = resolve(session);
    {
        let mut all = SESSION.write().unwrap_or_else(|e| e.into_inner());
        let vars = all.entry(session.clone()).or_default();
        vars.retain(|v| v.name != name);
        vars.push(SessionVar {
            name: name.to_owned(),
            value: Secret::new(value),
            source: source.to_owned(),
            scope,
            created_ms: now_ms,
        });
    }
    let mut seen = SEEN.write().unwrap_or_else(|e| e.into_inner());
    let names = seen.entry(session).or_default();
    names.retain(|(n, _)| n != name);
    names.push((name.to_owned(), source.to_owned()));
    Ok(())
}

/// 删掉会话层的一个值（用户在面板里删的）。名字表里留着。返回删没删到。
pub fn session_remove(session: &str, name: &str) -> bool {
    let session = resolve(session);
    let mut all = SESSION.write().unwrap_or_else(|e| e.into_inner());
    let Some(vars) = all.get_mut(&session) else {
        return false;
    };
    let before = vars.len();
    vars.retain(|v| v.name != name);
    before != vars.len()
}

/// 改会话层一个值的范围。返回改没改到。
pub fn session_set_scope(session: &str, name: &str, scope: Vec<String>) -> bool {
    let session = resolve(session);
    let mut all = SESSION.write().unwrap_or_else(|e| e.into_inner());
    match all
        .get_mut(&session)
        .and_then(|vars| vars.iter_mut().find(|v| v.name == name))
    {
        Some(v) => {
            v.scope = scope;
            true
        }
        None => false,
    }
}

/// 会话层一个值的真值。只给界面的「显示」「存为永久」用 —— 它们是用户自己
/// 的操作，不经过模型。
pub fn session_reveal(session: &str, name: &str) -> Option<Secret<String>> {
    let session = resolve(session);
    SESSION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .and_then(|vars| vars.iter().find(|v| v.name == name))
        .map(|v| v.value.clone())
}

/// 会话删除：值、名字表、别名一起清掉。
pub fn session_drop(session: &str) {
    ALIAS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|child, parent| child != session && parent != session);
    SESSION
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session);
    SEEN.write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session);
}

/// 分叉会话：把 `from` 的会话层复制一份给 `to`。此后两边各自独立。
pub fn session_fork(from: &str, to: &str) {
    let from = resolve(from);
    let vars = SESSION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&from)
        .cloned();
    if let Some(vars) = vars {
        SESSION
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(to.to_owned(), vars);
    }
    let names = SEEN
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&from)
        .cloned();
    if let Some(names) = names {
        SEEN.write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(to.to_owned(), names);
    }
}

/// 会话层一个值的样子（给界面和提示用，不含值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionVarInfo {
    pub name: String,
    pub source: String,
    pub scope: Vec<String>,
    /// 值的字数。
    pub len: usize,
    pub created_ms: u64,
}

/// 会话层现有的值，按存入顺序。
pub fn session_list(session: &str) -> Vec<SessionVarInfo> {
    let session = resolve(session);
    SESSION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .map(|vars| {
            vars.iter()
                .map(|v| SessionVarInfo {
                    name: v.name.clone(),
                    source: v.source.clone(),
                    scope: v.scope.clone(),
                    len: v.value.expose().chars().count(),
                    created_ms: v.created_ms,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 值在哪一层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Settings,
    Session,
}

/// 按名字找值的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup {
    /// 找到了。
    Found {
        value: Secret<String>,
        scope: Vec<String>,
        layer: Layer,
        /// 给人看的来源（设置层是「设置」）。
        source: String,
    },
    /// 这个会话存过，但值已经没了（用户删了）。带上次的来源，好让模型重取。
    Expired { source: String },
    /// 哪层都没有，也没存过。
    Missing,
}

/// 按名字找值：先会话层，再设置层。
pub fn lookup(session: &str, name: &str) -> Lookup {
    let session = resolve(session);
    if let Some(v) = SESSION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .and_then(|vars| vars.iter().find(|v| v.name == name))
    {
        return Lookup::Found {
            value: v.value.clone(),
            scope: effective_scope(&session, &v.scope),
            layer: Layer::Session,
            source: v.source.clone(),
        };
    }
    if let Some(v) = STORE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|v| v.name == name)
    {
        return Lookup::Found {
            value: Secret::new(v.value.clone()),
            scope: effective_scope(&session, &v.scope),
            layer: Layer::Settings,
            source: "设置".to_owned(),
        };
    }
    match SEEN
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .and_then(|names| names.iter().find(|(n, _)| n == name))
    {
        Some((_, source)) => Lookup::Expired {
            source: source.clone(),
        },
        None => Lookup::Missing,
    }
}

/// 这个名字的值是不是**确定**受范围限制：至少有一份（设置层或任何会话），且
/// 每一份的范围都不是「不限」。拿不到会话 id 的权限判断用它保守地判断 ——
/// 没找到、或者有一份不限，都不算。
pub fn bounded(name: &str) -> bool {
    let unbounded = |scope: &[String]| scope.iter().any(|e| e == "*");
    let store = STORE.read().unwrap_or_else(|e| e.into_inner());
    let sessions = SESSION.read().unwrap_or_else(|e| e.into_inner());
    let scopes: Vec<&Vec<String>> = store
        .iter()
        .filter(|v| v.name == name)
        .map(|v| &v.scope)
        .chain(
            sessions
                .values()
                .flatten()
                .filter(|v| v.name == name)
                .map(|v| &v.scope),
        )
        .collect();
    !scopes.is_empty() && scopes.iter().all(|s| !unbounded(s))
}

/// 会话层里有没有这个名字（任何会话）。给拿不到会话 id 的地方保守判断用。
pub fn any_session_has(name: &str) -> bool {
    SESSION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .flatten()
        .any(|v| v.name == name)
}

/// 一个值在输出里可能出现的样子：原文，和几种常见编码。
///
/// `Authorization: Basic …`、query 里的令牌、JSON 里转义过的密码，都是值
/// 原样出现之外最常见的形态。和原文一样的编码形式不重复列。
fn variants(value: &str) -> Vec<String> {
    let mut out = vec![value.to_owned()];
    let mut add = |v: String| {
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    };
    add(base64::engine::general_purpose::STANDARD.encode(value));
    add(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value));
    add(url::form_urlencoded::byte_serialize(value.as_bytes()).collect());
    if let Ok(json) = serde_json::to_string(value) {
        add(json[1..json.len() - 1].to_owned());
    }
    out
}

/// 把文本里出现的机密值换成 `[已遮蔽：$NAME]`。没命中返回 None。
///
/// 名单是设置层 + **所有会话**的会话层：两个会话可能开着同一个站点，会话 2
/// 读到会话 1 存过的令牌也该遮掉。遮多了的代价是模型看到一个占位符，遮少了
/// 的代价是泄漏。
///
/// 长的先换：一个值是另一个值的子串时，先换短的会把长的那个切碎、剩下半截
/// 漏出去。
pub fn mask(text: &str) -> Option<String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    {
        let store = STORE.read().unwrap_or_else(|e| e.into_inner());
        let sessions = SESSION.read().unwrap_or_else(|e| e.into_inner());
        let all = store
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .chain(
                sessions
                    .values()
                    .flatten()
                    .map(|v| (v.name.as_str(), v.value.expose().as_str())),
            );
        for (k, v) in all {
            if v.chars().count() < MIN_MASK_LEN {
                continue;
            }
            for form in variants(v) {
                pairs.push((form, k.to_owned()));
            }
        }
    }
    if pairs.is_empty() {
        return None;
    }
    pairs.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
    let mut out: Option<String> = None;
    for (v, k) in pairs {
        let cur = out.as_deref().unwrap_or(text);
        if cur.contains(v.as_str()) {
            out = Some(cur.replace(v.as_str(), &format!("[已遮蔽：${k}]")));
        }
    }
    out
}

/// 测试用：清空会话层、名字表和别名。
#[cfg(test)]
pub(crate) fn clear_sessions() {
    SESSION.write().unwrap_or_else(|e| e.into_inner()).clear();
    SEEN.write().unwrap_or_else(|e| e.into_inner()).clear();
    ALIAS.write().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(v: &str) -> Secret<String> {
        Secret::new(v.to_owned())
    }

    fn value_of(l: Lookup) -> Option<Secret<String>> {
        match l {
            Lookup::Found { value, .. } => Some(value),
            _ => None,
        }
    }

    fn put(session: &str, name: &str, value: &str) -> Result<(), PutError> {
        session_put(session, name, value.into(), "测试", vec!["web:a.com".into()], 1)
    }

    #[test]
    fn 全部放行的会话_范围一律不限_子agent跟父会话走_切回恢复() {
        let _g = test_lock();
        clear_sessions();
        put("ses_full", "X_TOKEN", "tok-123").unwrap();
        let scope_of = |s: &str| match lookup(s, "X_TOKEN") {
            Lookup::Found { scope, .. } => scope,
            _ => panic!("该找到"),
        };
        assert_eq!(scope_of("ses_full"), vec!["web:a.com".to_owned()]);

        set_unrestricted("ses_full", true);
        assert_eq!(scope_of("ses_full"), vec!["*".to_owned()]);
        session_alias("agent_1", "ses_full");
        assert_eq!(scope_of("agent_1"), vec!["*".to_owned()], "子 agent 跟父会话的档");

        set_unrestricted("ses_full", false);
        assert_eq!(scope_of("ses_full"), vec!["web:a.com".to_owned()], "换回别的档范围照旧");
        clear_sessions();
    }

    #[test]
    fn 值被换成名字_短值不遮() {
        let _g = test_lock();
        set(vec![
            ("MOSS_API_KEY".into(), "sk-moss-1234567890".into()),
            ("DEBUG".into(), "1".into()),
        ]);
        let got = mask("key=sk-moss-1234567890 debug=1").expect("该遮");
        assert_eq!(got, "key=[已遮蔽：$MOSS_API_KEY] debug=1");
        assert!(mask("nothing here").is_none());
        set(Vec::new());
    }

    #[test]
    fn 长值先换_不被短值切碎() {
        let _g = test_lock();
        set(vec![
            ("SHORT".into(), "abcdef".into()),
            ("LONG".into(), "abcdef-123456".into()),
        ]);
        assert_eq!(mask("x abcdef-123456 y").unwrap(), "x [已遮蔽：$LONG] y");
        set(Vec::new());
    }

    #[test]
    fn 整表替换_空值丢掉_按名字认() {
        let _g = test_lock();
        set(vec![
            ("B".into(), "2".into()),
            ("A".into(), "".into()),
            ("C".into(), "3".into()),
        ]);
        assert!(is_set("B") && is_set("C") && !is_set("A"));
        assert_eq!(
            snapshot()
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            ["B", "C"]
        );
        set(Vec::new());
        assert!(!is_set("B"));
    }

    #[test]
    fn 设置层范围不含命令行的不注入子进程() {
        let _g = test_lock();
        set_scoped(vec![
            ("ANY".into(), "v1".into(), Vec::new()),
            ("WEB_ONLY".into(), "v2".into(), vec!["web:a.com".into()]),
            ("PROC".into(), "v3".into(), vec!["process".into()]),
        ]);
        let names: Vec<String> = snapshot().into_iter().map(|(k, _)| k).collect();
        assert_eq!(names, ["ANY", "PROC"]);
        assert!(is_set("WEB_ONLY"), "不注入不等于没配置");
        match lookup("s", "WEB_ONLY") {
            Lookup::Found { scope, layer, .. } => {
                assert_eq!(scope, ["web:a.com"]);
                assert_eq!(layer, Layer::Settings);
            }
            other => panic!("{other:?}"),
        }
        set(Vec::new());
    }

    #[test]
    fn 会话层_先查会话再查设置_同名拒绝() {
        let _g = test_lock();
        clear_sessions();
        set(vec![("GITHUB_TOKEN".into(), "ghp_settings_value".into())]);

        assert_eq!(put("s1", "GITHUB_TOKEN", "xxxxxxxxxx"), Err(PutError::TakenBySettings));
        assert_eq!(value_of(lookup("s1", "GITHUB_TOKEN")), Some(found("ghp_settings_value")));
        assert_eq!(put("s1", "bad-name", "v"), Err(PutError::InvalidName));
        assert_eq!(put("s1", "EMPTY", ""), Err(PutError::Empty));

        put("s1", "SITE_SID", "sid-value-123").expect("存");
        assert_eq!(value_of(lookup("s1", "SITE_SID")), Some(found("sid-value-123")));
        assert_eq!(lookup("s2", "SITE_SID"), Lookup::Missing, "会话之间互不可见");
        assert!(snapshot().iter().all(|(k, _)| k != "SITE_SID"), "会话层不进进程注入的快照");

        put("s1", "SITE_SID", "sid-value-456").expect("覆盖");
        assert_eq!(session_reveal("s1", "SITE_SID"), Some(found("sid-value-456")));
        let list = session_list("s1");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].len, 13);
        assert_eq!(list[0].scope, ["web:a.com"]);

        assert!(session_set_scope("s1", "SITE_SID", vec!["web:*.a.com".into()]));
        assert_eq!(session_list("s1")[0].scope, ["web:*.a.com"]);
        assert!(!session_set_scope("s1", "NOPE", Vec::new()));

        set(Vec::new());
        clear_sessions();
    }

    #[test]
    fn 会话层_删了算失效_删会话全清_分叉复制_子agent共用() {
        let _g = test_lock();
        clear_sessions();
        put("s1", "TOKEN", "token-value-1").expect("存");

        session_alias("s1-sub", "s1");
        assert_eq!(value_of(lookup("s1-sub", "TOKEN")), Some(found("token-value-1")), "子 agent 读得到");
        put("s1-sub", "SUB_TOKEN", "sub-token-xyz").expect("子 agent 存");
        assert_eq!(value_of(lookup("s1", "SUB_TOKEN")), Some(found("sub-token-xyz")), "父会话接着用");

        session_fork("s1", "s1-fork");
        assert!(session_remove("s1", "TOKEN"));
        assert_eq!(
            lookup("s1", "TOKEN"),
            Lookup::Expired { source: "测试".into() },
            "删了要能认出是存过的"
        );
        assert_eq!(value_of(lookup("s1-fork", "TOKEN")), Some(found("token-value-1")), "分叉的那份不受影响");

        session_drop("s1");
        assert_eq!(lookup("s1", "TOKEN"), Lookup::Missing, "删会话连名字表一起清");
        assert_eq!(lookup("s1-sub", "SUB_TOKEN"), Lookup::Missing, "别名也清掉");
        clear_sessions();
    }

    #[test]
    fn 遮蔽覆盖所有会话的会话层和常见编码() {
        let _g = test_lock();
        clear_sessions();
        let v = "p@ss word/+=?&";
        put("s1", "PASS", v).expect("存");

        let b64 = base64::engine::general_purpose::STANDARD.encode(v);
        let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        let urlenc: String = url::form_urlencoded::byte_serialize(v.as_bytes()).collect();
        for form in [v.to_owned(), b64, b64url, urlenc] {
            let got = mask(&format!("x {form} y")).unwrap_or_default();
            assert_eq!(got, "x [已遮蔽：$PASS] y", "形式 {form} 要遮");
        }
        let json = serde_json::json!({ "p": "a\"b-secret" }).to_string();
        put("s2", "QUOTED", "a\"b-secret").expect("存");
        assert!(mask(&json).unwrap_or_default().contains("[已遮蔽：$QUOTED]"), "JSON 转义过的也遮，且跨会话");
        clear_sessions();
    }
}
