//! 敏感值的地基：不会被打进日志的包装，和 `${env:NAME}` 引用的解析 / 展开。
//!
//! 设计见 `docs/SECRET_FLOW_DESIGN.md`。这里只放两边（内核、宿主、工具层）
//! 都要用、且必须口径一致的东西：
//!
//! - [`Secret`]：真值在进程之间、模块之间传递时的包装。序列化成原样（线上
//!   格式不变），但 `Debug` 不出值。
//! - `${env:NAME}` 的解析与展开。以前工具层（浏览器填表）和内核（MCP / SSH
//!   配置）各有一份，规则差一点点 —— 同一个引用在一处展开、在另一处原样
//!   留着，排查起来没有头绪。现在只有这一份。

use serde::{Deserialize, Serialize};

/// 敏感值的包装。
///
/// `[约束]` `Debug` 只写 `Secret(<已隐藏>)`。derive 了 `Debug` 的结构体（hostcall
/// 的 `BrowserCall` 之类）一旦被 `{:?}` 打进日志或错误信息，里面的密码、令牌
/// 就落了盘 —— 日志走 stderr，宿主会接进 tracing。包一层之后，外层照常
/// derive，值自己不露。
///
/// 序列化透明：线上格式和直接放 `T` 完全一样，老内核 / 老宿主互通不受影响。
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// 取出真值。调用处就是值离开保护的地方 —— 只在真要用它的那一刻调。
    pub fn expose(&self) -> &T {
        &self.0
    }

    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> std::fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<已隐藏>)")
    }
}

impl<T: schemars::JsonSchema> schemars::JsonSchema for Secret<T> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        T::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        T::json_schema(generator)
    }
}

impl<T> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

/// 引用的开头。只认 `${env:…}`、不认 `$NAME`：页面上真要输入一段 `$FOO`
/// 文本、配置里真要写一个 `$HOME` 的时候，不该被当成变量引用。
pub const ENV_REF_OPEN: &str = "${env:";

/// 变量名合不合法：字母或下划线开头，后面字母、数字、下划线。shell 里
/// 引用不了的名字（带横杠、空格）存了也用不上。
pub fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 文本里**所有**写成 `${env:…}` 的名字（去重、按出现顺序），合不合法都算。
///
/// 给入参校验用：模型写了 `${env:my-key}`，要明确告诉它名字不合法，而不是
/// 按 [`env_refs`] 的规则当普通文本原样填进页面。没闭合的 `${env:` 不算。
pub fn env_ref_names_raw(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(ENV_REF_OPEN) {
        let after = &rest[i + ENV_REF_OPEN.len()..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        if !out.contains(&name) {
            out.push(name);
        }
        rest = &after[end + 1..];
    }
    out
}

/// 文本里引用到的变量名（去重、按出现顺序）。名字不合法的不算引用，原样留着。
pub fn env_refs(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(ENV_REF_OPEN) {
        let after = &rest[i + ENV_REF_OPEN.len()..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        if valid_env_name(name) {
            if !out.contains(&name) {
                out.push(name);
            }
            rest = &after[end + 1..];
        } else {
            rest = after;
        }
    }
    out
}

/// 把文本里的 `${env:NAME}` 换成 `lookup` 给的值。
///
/// 有引用查不到时返回缺的名字，**一个都不换** —— 半展开的值交出去只会换来
/// 一个更难懂的失败（认证失败、填了一半的密码）。
///
/// `[约束]` 一遍扫完：换进去的值里碰巧也有 `${env:…}` 时不能再展开它。否则
/// 一个值就能把别的变量"引用"出来。
pub fn expand_env_refs<F, S>(text: &str, lookup: F) -> Result<String, Vec<String>>
where
    F: Fn(&str) -> Option<S>,
    S: AsRef<str>,
{
    let mut found: Vec<(&str, S)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for name in env_refs(text) {
        match lookup(name) {
            Some(v) => found.push((name, v)),
            None => missing.push(name.to_owned()),
        }
    }
    if !missing.is_empty() {
        return Err(missing);
    }
    let value_of = |name: &str| {
        found
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_ref())
            .unwrap_or_default()
    };

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(ENV_REF_OPEN) {
        out.push_str(&rest[..i]);
        let after = &rest[i + ENV_REF_OPEN.len()..];
        match after.find('}').map(|end| (&after[..end], end)) {
            Some((name, end)) if valid_env_name(name) => {
                out.push_str(value_of(name));
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str(ENV_REF_OPEN);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

// ── 去向与范围 ─────────────────────────────────────────
//
// 每个机密值带一个「范围」：允许送到哪些地方。范围是一串字符串，存盘、走线、
// 进权限规则都用同一种写法：
//
// - `*`                 不限（设置层的默认，和引入范围之前的行为一致）
// - `web:app.a.com`     只这一个 host
// - `web:*.a.com`       a.com 和它的所有子域
// - `process`           注入命令行子进程
// - `file:/abs/dir`     写进这个目录（含子目录）下的文件；`file:*` 任意文件
// - `mcp:server-id`     作为参数交给这个 MCP 服务器；`mcp:*` 任意服务器
//
// `[约束]` 范围判定只认这一份实现。工具层预判、宿主执行时复核、界面显示，
// 口径不一致的话，"界面说能送、宿主拒绝"或者反过来都会发生。

/// 一个机密值实际要被送到的地方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// 网页：页面 / 请求的 host（不含端口）。
    Web(String),
    /// 命令行子进程的环境变量。
    Process,
    /// 写进这个文件（绝对路径）。
    File(String),
    /// 作为参数交给这个 MCP 服务器。
    Mcp(String),
}

impl Destination {
    /// 给人看、也给权限规则用的写法（和范围条目同形）。
    pub fn label(&self) -> String {
        match self {
            Self::Web(h) => format!("web:{h}"),
            Self::Process => "process".to_owned(),
            Self::File(p) => format!("file:{p}"),
            Self::Mcp(s) => format!("mcp:{s}"),
        }
    }

    /// 去向的种类（`web` / `process` / `file` / `mcp`）。「本会话总是允许」的
    /// 规则按种类记：具体到哪个 host 由范围管，规则只管"这一类要不要再问"。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Web(_) => "web",
            Self::Process => "process",
            Self::File(_) => "file",
            Self::Mcp(_) => "mcp",
        }
    }
}

/// 设置层没写范围时的默认：不限。
pub fn default_scope() -> Vec<String> {
    vec!["*".to_owned()]
}

/// 范围条目写得对不对。界面保存、取值时生成都过一遍。
pub fn valid_scope_entry(entry: &str) -> bool {
    if entry == "*" || entry == "process" {
        return true;
    }
    if let Some(h) = entry.strip_prefix("web:") {
        let h = h.strip_prefix("*.").unwrap_or(h);
        return !h.is_empty()
            && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            && !h.starts_with('.')
            && !h.ends_with('.');
    }
    if let Some(p) = entry.strip_prefix("file:") {
        return p == "*" || p.starts_with('/') || (p.len() > 2 && p.as_bytes()[1] == b':');
    }
    if let Some(s) = entry.strip_prefix("mcp:") {
        return !s.is_empty();
    }
    false
}

/// 一条范围条目允不允许这个去向。
fn entry_allows(entry: &str, dest: &Destination) -> bool {
    if entry == "*" {
        return true;
    }
    match dest {
        Destination::Process => entry == "process",
        Destination::Web(host) => {
            let host = host.to_ascii_lowercase();
            let Some(pat) = entry.strip_prefix("web:") else {
                return false;
            };
            let pat = pat.to_ascii_lowercase();
            match pat.strip_prefix("*.") {
                Some(base) => host == base || host.ends_with(&format!(".{base}")),
                None => host == pat,
            }
        }
        Destination::File(path) => {
            let Some(pat) = entry.strip_prefix("file:") else {
                return false;
            };
            if pat == "*" {
                return true;
            }
            let pat = pat.trim_end_matches(['/', '\\']);
            path == pat
                || path
                    .strip_prefix(pat)
                    .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
        }
        Destination::Mcp(server) => match entry.strip_prefix("mcp:") {
            Some("*") => true,
            Some(s) => s == server,
            None => false,
        },
    }
}

/// 范围允不允许这个去向。空范围什么都不允许。
pub fn scope_allows(scope: &[String], dest: &Destination) -> bool {
    scope.iter().any(|e| entry_allows(e, dest))
}

/// 范围给人看的样子：`不限`，或者用顿号连起来的条目。
pub fn describe_scope(scope: &[String]) -> String {
    if scope.iter().any(|e| e == "*") {
        return "不限".to_owned();
    }
    if scope.is_empty() {
        return "哪里都不能送".to_owned();
    }
    scope
        .iter()
        .map(|e| match e.as_str() {
            "process" => "命令行".to_owned(),
            e => e
                .strip_prefix("web:")
                .map(ToOwned::to_owned)
                .or_else(|| e.strip_prefix("file:").map(|p| format!("文件 {p}")))
                .or_else(|| e.strip_prefix("mcp:").map(|s| format!("MCP {s}")))
                .unwrap_or_else(|| e.to_owned()),
        })
        .collect::<Vec<_>>()
        .join("、")
}

/// 从一个 host 取到的值，默认只能送回哪儿。Cookie 的 domain 带前导点时按
/// Cookie 规则覆盖子域。
pub fn web_scope_for(host_or_cookie_domain: &str) -> Vec<String> {
    let d = host_or_cookie_domain.trim().to_ascii_lowercase();
    match d.strip_prefix('.') {
        Some(base) => vec![format!("web:*.{base}")],
        None => vec![format!("web:{d}")],
    }
}

/// URL 的 host（小写、不含端口）。不是 http(s) 的返回 None。
///
/// `[约束]` `\` 和 `/` 一样算分隔符。真正发请求的那一方（Chromium、reqwest）
/// 按 WHATWG 规则这么解析；这里不跟着的话，`https://evil.test\@app.test/`
/// 会被当成去 app.test，机密值的范围核对就放它过去了。
pub fn url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next()?.to_owned()
    } else {
        host_port.split(':').next()?.to_owned()
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

// ── 取值 ──────────────────────────────────────────────

/// 宿主从哪儿取一个机密值（见 `BrowserAccess::fetch_secret`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum SecretSource {
    /// 当前页面的一条 Cookie。同名多条时要 domain / path 缩到一条。
    Cookie {
        name: String,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    /// 抓到的某条请求的一个请求头 / 响应头。
    Header {
        request_id: String,
        /// `request` 或 `response`。
        side: String,
        header: String,
    },
    /// 在当前页面执行一段 JS，结果必须是字符串。
    Evaluate { expression: String },
}

/// 会话层一个值的样子（会话设置里的「敏感值」列表用），不含值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionSecretInfo {
    pub name: String,
    /// 从哪儿取的，给人看。
    pub source: String,
    /// 允许送到哪儿（范围条目，见本模块顶部）。
    pub scope: Vec<String>,
    /// 值的字数。
    pub len: u32,
    pub created_ms: u64,
}

/// 宿主取到的值和它的出处。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapturedSecret {
    pub value: Secret<String>,
    /// 默认范围（见 [`web_scope_for`]）。
    pub scope: Vec<String>,
    /// 给人看的来源，如 `app.a.com 的 Cookie sid（HttpOnly, Secure）`。
    pub describe: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_不出值_序列化透明() {
        let s = Secret::new("hunter2-very-secret".to_owned());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("hunter2"), "{dbg}");

        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Outer {
            text: Secret<String>,
        }
        let o = Outer { text: s.clone() };
        assert!(!format!("{o:?}").contains("hunter2"), "外层 derive 的 Debug 也不出值");
        let json = serde_json::to_string(&o).expect("序列化");
        assert_eq!(json, r#"{"text":"hunter2-very-secret"}"#, "线上格式不变");
        let back: Outer = serde_json::from_str(&json).expect("反序列化");
        assert_eq!(back, o);
    }

    #[test]
    fn env_引用_展开_缺的报名字_不合法的原样留() {
        let vars = [("SSH_PROD__PASSWORD", "p@ss"), ("TOKEN", "${env:X}")];
        let look = |n: &str| vars.iter().find(|(k, _)| *k == n).map(|(_, v)| *v);

        assert_eq!(
            expand_env_refs("${env:SSH_PROD__PASSWORD}", look).unwrap(),
            "p@ss"
        );
        assert_eq!(
            expand_env_refs("Bearer ${env:TOKEN} / ${env:TOKEN}", look).unwrap(),
            "Bearer ${env:X} / ${env:X}",
            "换进去的值不再展开"
        );
        assert_eq!(
            expand_env_refs("${HOME} ${env:bad-name} ${env:", look).unwrap(),
            "${HOME} ${env:bad-name} ${env:"
        );
        assert_eq!(
            expand_env_refs("${env:A}${env:TOKEN}${env:B}${env:A}", look).unwrap_err(),
            ["A", "B"]
        );
        assert_eq!(env_refs("x ${env:A} ${env:A} ${env:B}"), ["A", "B"]);
    }

    #[test]
    fn lookup_可以返回自有字符串() {
        let look = |n: &str| (n == "U").then(|| "alice".to_owned());
        assert_eq!(
            expand_env_refs("${env:U}@corp.com", look).unwrap(),
            "alice@corp.com"
        );
    }

    #[test]
    fn 原始名字_含不合法的_不闭合的不算() {
        assert_eq!(
            env_ref_names_raw("${env:my-key} ${env:OK} ${env:OK} ${env:"),
            ["my-key", "OK"]
        );
    }

    #[test]
    fn 名字规则() {
        assert!(valid_env_name("MOSS_API_KEY") && valid_env_name("_x1"));
        assert!(!valid_env_name("1ABC") && !valid_env_name("A-B") && !valid_env_name(""));
    }

    #[test]
    fn 范围匹配() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let web = |h: &str| Destination::Web(h.into());
        assert!(scope_allows(&s(&["*"]), &Destination::Process));
        assert!(scope_allows(&s(&["web:a.com"]), &web("a.com")));
        assert!(!scope_allows(&s(&["web:a.com"]), &web("www.a.com")), "精确 host 不含子域");
        assert!(scope_allows(&s(&["web:*.a.com"]), &web("a.com")));
        assert!(scope_allows(&s(&["web:*.a.com"]), &web("x.y.a.com")));
        assert!(!scope_allows(&s(&["web:*.a.com"]), &web("evila.com")), "后缀要按点对齐");
        assert!(!scope_allows(&s(&["web:a.com"]), &Destination::Process));
        assert!(scope_allows(&s(&["process"]), &Destination::Process));
        assert!(scope_allows(&s(&["file:/p/app"]), &Destination::File("/p/app/.env".into())));
        assert!(!scope_allows(&s(&["file:/p/app"]), &Destination::File("/p/apple/.env".into())));
        assert!(scope_allows(&s(&["mcp:gh"]), &Destination::Mcp("gh".into())));
        assert!(!scope_allows(&s(&["mcp:gh"]), &Destination::Mcp("other".into())));
        assert!(!scope_allows(&[], &Destination::Process));
        assert_eq!(web_scope_for(".a.com"), ["web:*.a.com"]);
        assert_eq!(web_scope_for("App.A.com"), ["web:app.a.com"]);
    }

    #[test]
    fn 范围条目校验与描述() {
        for ok in ["*", "process", "web:a.com", "web:*.a.com", "file:/x", "file:*", "mcp:gh"] {
            assert!(valid_scope_entry(ok), "{ok}");
        }
        for bad in ["", "web:", "web:a com", "web:.a.com", "file:rel/x", "mcp:", "ftp:x"] {
            assert!(!valid_scope_entry(bad), "{bad}");
        }
        assert_eq!(describe_scope(&["web:a.com".into(), "process".into()]), "a.com、命令行");
        assert_eq!(describe_scope(&default_scope()), "不限");
    }

    #[test]
    fn url_的host() {
        assert_eq!(url_host("https://User@App.a.com:8443/x?y").as_deref(), Some("app.a.com"));
        assert_eq!(url_host("http://[::1]:3000/").as_deref(), Some("::1"));
        assert_eq!(url_host("data:text/html,x"), None);
        // 反斜杠等同斜杠：请求实际去的是 evil.test。
        assert_eq!(url_host("https://evil.test\\@app.test/x").as_deref(), Some("evil.test"));
    }
}
