//! 工具层用保险箱（[`crate::user_env`]）的共用逻辑。设计见 `docs/SECRET_FLOW_DESIGN.md`。
//!
//! - **取值**（[`capture`]）：值存进会话层，模型只拿到名字和一份不含值的说明。
//! - **填值**（[`expand`]）：把 `${env:NAME}` 换成真值，同时核对每个值的范围
//!   允不允许送到这次的去向。
//! - **确认**（[`consent`]）：凭证类确认，「自动」档压不过；范围内的去向可以选
//!   「本会话总是允许」。
//!
//! `[约束]` 每个能写 `${env:}` 的字段都走 [`expand`]，不各写各的。散开的话，
//! 总有一处忘了核对范围，而那一处不会有任何报错。

use std::path::Path;

use base64::Engine as _;
use riot_protocol::permission::{
    DecisionReason, PermissionContext, PermissionResult, PermissionUpdate, RuleDecision,
    SafetyKind, UpdateScope,
};
use riot_protocol::secret::{Destination, describe_scope, env_refs, expand_env_refs, scope_allows};
use riot_protocol::tool::ToolContext;

use crate::user_env::{self, Layer, Lookup, PutError};

/// 「本会话总是允许」记成的规则里用的工具名。规则的 pattern 是 `名字@去向种类`。
pub const SECRET_RULE_TOOL: &str = "SecretUse";

/// 会话产物目录里的名字表文件：只有名字和来源，没有值。内核重启后会话层清空，
/// 靠它认出「存过、已失效」。
const NAMES_FILE: &str = "secret-names.json";

/// 一次展开里用到的一个值。
#[derive(Debug, Clone)]
pub struct Used {
    pub name: String,
    pub value: String,
    pub scope: Vec<String>,
    pub layer: Layer,
}

/// 文本里引用到的名字（合法的、去重）。
pub fn names_in(text: &str) -> Vec<String> {
    env_refs(text).into_iter().map(ToOwned::to_owned).collect()
}

/// 命令里写成 `$NAME` / `${NAME}` 的变量名（去重、按出现顺序）。单引号里的
/// 也算 —— 宁可多问一次，也不漏掉一个真被展开的引用。
pub fn shell_refs(command: &str) -> Vec<String> {
    let bytes = command.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if bytes.get(j) == Some(&b'{') {
            j += 1;
        }
        let start = j;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        let name = &command[start..j];
        if !name.is_empty()
            && riot_protocol::secret::valid_env_name(name)
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_owned());
        }
        i = j.max(i + 1);
    }
    out
}

/// 把 `${env:NAME}` 换成真值，用到的记进 `used`（留给回执清洗）。
///
/// `dest` 是这次要送到的地方。给了就当场核对范围；去向要到执行那一刻才知道的
/// （浏览器的当前页面）传 `None`，由宿主在执行时核对 —— 调用方要把
/// `used` 里每个值的范围交给宿主。
///
/// 有值取不到、或范围不允许时返回给模型的提示，什么都不展开。
pub async fn expand(
    ctx: &ToolContext,
    text: &str,
    dest: Option<&Destination>,
    used: &mut Vec<Used>,
) -> Result<String, String> {
    let names = names_in(text);
    if names.is_empty() {
        return Ok(text.to_owned());
    }
    let mut found: Vec<Used> = Vec::new();
    for name in &names {
        match user_env::lookup(ctx.session_id.as_str(), name) {
            Lookup::Found {
                value,
                scope,
                layer,
                ..
            } => {
                if let Some(d) = dest
                    && !scope_allows(&scope, d)
                {
                    return Err(out_of_scope_hint(name, &scope, d));
                }
                found.push(Used {
                    name: name.clone(),
                    value: value.into_inner(),
                    scope,
                    layer,
                });
            }
            Lookup::Expired { source } => return Err(expired_hint(name, &source)),
            Lookup::Missing => {
                return Err(match persisted_source(ctx, name).await {
                    Some(source) => expired_hint(name, &source),
                    None => missing_hint(name),
                });
            }
        }
    }
    let out = expand_env_refs(text, |n| {
        found
            .iter()
            .find(|u| u.name == n)
            .map(|u| u.value.as_str())
    })
    .map_err(|missing| missing_hint(missing.first().map_or("", String::as_str)))?;
    for u in found {
        if !used.iter().any(|x| x.name == u.name) {
            used.push(u);
        }
    }
    Ok(out)
}

/// 只查不换：每个名字都取得到、范围允许 `dest`。给 `validate_input` 在问用户
/// 之前先拒掉注定失败的调用。
pub async fn precheck(ctx: &ToolContext, names: &[String], dest: &Destination) -> Result<(), String> {
    for name in names {
        match user_env::lookup(ctx.session_id.as_str(), name) {
            Lookup::Found { scope, .. } => {
                if !scope_allows(&scope, dest) {
                    return Err(out_of_scope_hint(name, &scope, dest));
                }
            }
            Lookup::Expired { source } => return Err(expired_hint(name, &source)),
            Lookup::Missing => {
                return Err(match persisted_source(ctx, name).await {
                    Some(source) => expired_hint(name, &source),
                    None => missing_hint(name),
                });
            }
        }
    }
    Ok(())
}

/// 只展开保险箱里**有**的名字，不认识的 `${env:…}` 原样留着。给没法加开关的
/// 落点（MCP 工具的参数由服务器定义）用：参数里本来就可能有这样的字面量。
/// 有的名字照样核对范围。
pub fn expand_known(
    session: &str,
    text: &str,
    dest: &Destination,
    used: &mut Vec<Used>,
) -> Result<String, String> {
    let mut found: Vec<Used> = Vec::new();
    for name in names_in(text) {
        if let Lookup::Found {
            value,
            scope,
            layer,
            ..
        } = user_env::lookup(session, &name)
        {
            if !scope_allows(&scope, dest) {
                return Err(out_of_scope_hint(&name, &scope, dest));
            }
            found.push(Used {
                name,
                value: value.into_inner(),
                scope,
                layer,
            });
        }
    }
    if found.is_empty() {
        return Ok(text.to_owned());
    }
    // 一遍扫完：换进去的值里碰巧也有 `${env:…}` 时不再展开。
    let open = riot_protocol::secret::ENV_REF_OPEN;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(open) {
        out.push_str(&rest[..i]);
        let after = &rest[i + open.len()..];
        match after
            .find('}')
            .and_then(|end| found.iter().find(|u| u.name == after[..end]).map(|u| (u, end)))
        {
            Some((u, end)) => {
                out.push_str(&u.value);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(open);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    for u in found {
        if !used.iter().any(|x| x.name == u.name) {
            used.push(u);
        }
    }
    Ok(out)
}

/// 名字在保险箱里（设置层或任何会话）有没有。拿不到会话 id 的权限判断用。
pub fn known_anywhere(name: &str) -> bool {
    user_env::is_set(name) || user_env::any_session_has(name)
}

/// 交给宿主复核的范围：每个用到的值一份。全是「不限」时返回空 —— 调用方
/// 走原来不复核的路径，行为和引入范围之前一致。
pub fn scopes_for_host(used: &[Used]) -> Vec<Vec<String>> {
    if used.iter().all(|u| u.scope.iter().any(|e| e == "*")) {
        return Vec::new();
    }
    used.iter().map(|u| u.scope.clone()).collect()
}

/// 回执里出现刚填进去的值时换回 `${env:NAME}`，不论长短 —— 出口遮蔽对短于
/// 6 字的值放行，而短密码一样是密码。长的先换。
pub fn scrub(text: &str, used: &[Used]) -> String {
    let mut sorted: Vec<&Used> = used.iter().collect();
    sorted.sort_by_key(|u| std::cmp::Reverse(u.value.len()));
    let mut out = text.to_owned();
    for u in sorted {
        if !u.value.is_empty() {
            out = out.replace(u.value.as_str(), &format!("${{env:{}}}", u.name));
        }
    }
    out
}

/// [`scrub`] 套到工具结果上（模型看到的文本和失败信息）。
pub fn scrub_outcome(
    outcome: riot_protocol::tool::ToolOutcome,
    used: &[Used],
) -> riot_protocol::tool::ToolOutcome {
    use riot_protocol::message::ToolResultContent;
    use riot_protocol::tool::ToolOutcome;
    if used.is_empty() {
        return outcome;
    }
    match outcome {
        ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ui_payload,
            side_messages,
        } => ToolOutcome::Ok {
            model_content: ToolResultContent::Text {
                text: scrub(&text, used),
            },
            ui_payload,
            side_messages,
        },
        ToolOutcome::Failed {
            error_for_model,
            ui_payload,
        } => ToolOutcome::Failed {
            error_for_model: scrub(&error_for_model, used),
            ui_payload,
        },
        other => other,
    }
}

pub fn missing_hint(name: &str) -> String {
    format!(
        "环境变量 {name} 还没有配置，什么都没做。先用 RequestEnv 请用户填写，或者从页面 / \
         接口 / 命令里用 save_as 存下来，再用 `${{env:{name}}}` 重试；不要让用户把值发在对话里。"
    )
}

pub fn expired_hint(name: &str, source: &str) -> String {
    format!(
        "{name} 是之前在这个会话里临时存的（来源：{source}），已经失效（应用重启过，或者用户\
         删了它），什么都没做。从原来的地方重新取一次（save_as）再用 `${{env:{name}}}`；不要\
         让用户把值发在对话里。"
    )
}

pub fn out_of_scope_hint(name: &str, scope: &[String], dest: &Destination) -> String {
    format!(
        "{name} 只允许送到：{}。这次要送到 {}，不在范围内，什么都没做。确实需要的话，请用户\
         在会话设置的「敏感值」（设置层的变量在「设置 → 环境变量」）里把它加进范围；不要换别的\
         方式绕过去。",
        describe_scope(scope),
        dest.label()
    )
}

// ── 取值 ──────────────────────────────────────────────

/// 把取到的值存进会话层，返回给模型的说明（不含值）。
pub async fn capture(
    ctx: &ToolContext,
    name: &str,
    value: String,
    source: &str,
    scope: Vec<String>,
) -> Result<String, String> {
    let len = value.chars().count();
    let jwt = jwt_summary(&value);
    user_env::session_put(
        ctx.session_id.as_str(),
        name,
        value,
        source,
        scope.clone(),
        ctx.clock.now_ms(),
    )
    .map_err(|e| match e {
        PutError::InvalidName => format!(
            "save_as 的名字 {name} 不合法：只能用字母、数字、下划线，且不能以数字开头。"
        ),
        PutError::TakenBySettings => format!(
            "{name} 和「设置 → 环境变量」里已有的变量重名，没有存。换一个名字（比如加个会话或站点前缀）。"
        ),
        PutError::Empty => "取到的值是空的，没有存。".to_owned(),
    })?;
    remember_name(ctx, name, source).await;

    let mut out = format!(
        "已存为 ${{env:{name}}}（会话内临时保存，{len} 字）。值没有给你，也不要尝试读出来。\n\
         来源：{source}\n\
         可用于：{}。送到别处要用户先在会话设置里放宽范围。",
        describe_scope(&scope)
    );
    if let Some(j) = jwt {
        out.push('\n');
        out.push_str(&j);
    }
    Ok(out)
}

/// 名字表落盘：`[{"name":…, "source":…}]`。写失败不影响取值本身。
async fn remember_name(ctx: &ToolContext, name: &str, source: &str) {
    let path = ctx.artifacts_dir.join(NAMES_FILE);
    let mut list = read_names(ctx, &path).await;
    list.retain(|(n, _)| n != name);
    list.push((name.to_owned(), source.to_owned()));
    let json = serde_json::Value::Array(
        list.into_iter()
            .map(|(n, s)| serde_json::json!({ "name": n, "source": s }))
            .collect(),
    );
    if let Err(e) = ctx.fs.write(&path, json.to_string().as_bytes()).await {
        tracing::debug!(error = %e, "机密值名字表写不进");
    }
}

async fn read_names(ctx: &ToolContext, path: &Path) -> Vec<(String, String)> {
    let Ok(raw) = ctx.fs.read(path).await else {
        return Vec::new();
    };
    serde_json::from_slice::<serde_json::Value>(&raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            Some((
                e.get("name")?.as_str()?.to_owned(),
                e.get("source")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// 落盘的名字表里有没有这个名字（内核重启后认「存过、已失效」）。
async fn persisted_source(ctx: &ToolContext, name: &str) -> Option<String> {
    read_names(ctx, &ctx.artifacts_dir.join(NAMES_FILE))
        .await
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, s)| s)
}

/// 识别出 JWT 时给一行摘要：只有 alg / iss / exp / iat。
///
/// `[约束]` 不给其他声明。claims 不能用来冒充，但常带邮箱、用户 ID 这类个人
/// 信息；分析登录态真正要的通常只有「谁签的、什么时候过期」。
pub fn jwt_summary(value: &str) -> Option<String> {
    let token = value.strip_prefix("Bearer ").unwrap_or(value).trim();
    let mut parts = token.split('.');
    let (h, p, sig) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || sig.is_empty() {
        return None;
    }
    let decode = |s: &str| -> Option<serde_json::Value> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s.trim_end_matches('='))
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let header = decode(h)?;
    let payload = decode(p)?;
    let mut bits = vec![format!(
        "alg={}",
        header.get("alg").and_then(|v| v.as_str()).unwrap_or("?")
    )];
    if let Some(iss) = payload.get("iss").and_then(|v| v.as_str()) {
        bits.push(format!("签发方 {iss}"));
    }
    if let Some(iat) = payload.get("iat").and_then(serde_json::Value::as_i64) {
        bits.push(format!("{} 签发", utc_minute(iat)));
    }
    if let Some(exp) = payload.get("exp").and_then(serde_json::Value::as_i64) {
        bits.push(format!("{} 过期", utc_minute(exp)));
    }
    Some(format!("看起来是 JWT：{}。", bits.join("，")))
}

/// Unix 秒 → `2026-12-09 10:30 UTC`。
fn utc_minute(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant 的 civil_from_days。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, rem % 3600 / 60)
}

// ── 确认 ──────────────────────────────────────────────

/// 写文件类工具用：路径命中用户写的内容级 deny 规则时直接拒。
///
/// 机密值的询问是工具自己发的安全检查，决策链拿到它就地兑现，走不到后面的
/// 内容级 deny —— 用户禁掉的路径不能因为"多问了一句"就变成可以点允许。
pub fn path_denied(tool: &str, path: &str, ctx: &PermissionContext) -> Option<PermissionResult> {
    let rules = riot_permissions::RuleSet::new(ctx.rules.clone());
    rules
        .content_rule(tool, path, RuleDecision::Deny, riot_permissions::MatchMode::Raw)
        .map(|r| PermissionResult::Deny {
            message: format!("`{tool}` 的这次调用被规则禁止"),
            reason: DecisionReason::Rule {
                source: r.source,
                pattern: r.pattern.clone().unwrap_or_default(),
            },
        })
}

/// 用到机密值的调用要不要问用户。`names` 为空时返回 `None`（不归这里管）。
///
/// - 每个名字都有「本会话总是允许」（`SecretUse(名字@种类)`）时返回 `None`；
/// - 否则凭证类确认（`SafetyCheck`，「自动」档压不过），范围内可选总是允许。
///
/// `allow_always = false` 的调用（evaluate 传值）每次都问：脚本拿到值以后
/// 送去哪，执行方看不到。
///
/// 越界的去向到不了这里：`validate_input` 里的 [`expand`] 预检、或宿主执行时
/// 的复核会先拒绝。所以这里的「总是允许」只放行范围内的去向。
///
/// `[约束]` 范围是「不限」的值（设置层的默认）**永远不给**「总是允许」。页面
/// 内容可能是提示注入，能让模型把 `${env:BANK_PASSWORD}` 填进攻击者页面上的一个
/// 普通文本框 —— 范围不限时没有任何东西拦它，只剩每次确认这一道。
///
/// `[约束]` 规划模式**不**跳过。规划里照样能用到机密：只读 / 例行询问的
/// Bash（「自动」替用户答掉）、BrowserEvaluate、写计划文件时的
/// `expand_secrets`。跳过就是这几条路不问一声就把值交出去。
pub fn consent(
    names: &[String],
    dest_kind: &str,
    message: riot_protocol::text::UiText,
    ctx: &PermissionContext,
    allow_always: bool,
) -> Option<PermissionResult> {
    if names.is_empty() {
        return None;
    }
    let allow_always = allow_always && names.iter().all(|n| user_env::bounded(n));
    let pattern = |n: &str| format!("{n}@{dest_kind}");
    if allow_always
        && names.iter().all(|n| {
            ctx.rules.iter().any(|r| {
                r.tool == SECRET_RULE_TOOL
                    && r.decision == RuleDecision::Allow
                    && r.pattern.as_deref() == Some(pattern(n).as_str())
            })
        })
    {
        return None;
    }
    let suggestions = if allow_always {
        names
            .iter()
            .map(|n| PermissionUpdate::AddRule {
                tool: SECRET_RULE_TOOL.to_owned(),
                pattern: Some(pattern(n)),
                decision: RuleDecision::Allow,
                scope: UpdateScope::Session,
            })
            .collect()
    } else {
        Vec::new()
    };
    Some(PermissionResult::Ask {
        message,
        suggestions,
        reason: DecisionReason::SafetyCheck {
            safety: SafetyKind::Credentials,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 只展开认识的名字_核对范围() {
        let _g = user_env::test_lock();
        user_env::clear_sessions();
        user_env::set(Vec::new());
        user_env::session_put("s1", "GH", "ghp-xyz-123".into(), "测试", vec!["mcp:gh".into()], 1)
            .expect("存");
        let mut used = Vec::new();
        let dest = Destination::Mcp("gh".into());
        assert_eq!(
            expand_known("s1", "token=${env:GH} home=${env:HOME}", &dest, &mut used).unwrap(),
            "token=ghp-xyz-123 home=${env:HOME}",
            "不认识的原样留"
        );
        assert_eq!(used.len(), 1);
        let err = expand_known("s1", "${env:GH}", &Destination::Mcp("other".into()), &mut Vec::new())
            .unwrap_err();
        assert!(err.contains("不在范围内"), "{err}");
        user_env::clear_sessions();
    }

    #[test]
    fn 命令里的变量引用() {
        assert_eq!(
            shell_refs("curl -H \"Authorization: Bearer $TOKEN\" ${API_URL}/x $1 ${A:-b} $TOKEN"),
            ["TOKEN", "API_URL", "A"],
            "带默认值的 `${{A:-b}}` 也算引用"
        );
        assert!(shell_refs("echo hi").is_empty());
    }

    #[test]
    fn jwt_摘要只给四项() {
        let enc = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        let token = format!(
            "{}.{}.sig",
            enc(serde_json::json!({ "alg": "HS256", "typ": "JWT" })),
            enc(serde_json::json!({
                "iss": "auth.a.com", "exp": 1_796_812_200, "iat": 1_796_808_600,
                "email": "alice@a.com", "sub": "u-123"
            }))
        );
        let s = jwt_summary(&format!("Bearer {token}")).expect("认得出");
        assert!(s.contains("alg=HS256") && s.contains("签发方 auth.a.com"), "{s}");
        assert!(s.contains("2026-12-09 10:30 UTC 过期"), "{s}");
        assert!(!s.contains("alice") && !s.contains("u-123"), "其他声明不给：{s}");
        assert!(jwt_summary("not.a.jwt").is_none());
        assert!(jwt_summary("plain-token").is_none());
    }

    #[test]
    fn 回执清洗_长的先换_短值也换() {
        let used = vec![
            Used { name: "P".into(), value: "pw1".into(), scope: vec![], layer: Layer::Settings },
            Used { name: "T".into(), value: "pw1-long".into(), scope: vec![], layer: Layer::Session },
        ];
        assert_eq!(scrub("a pw1-long b pw1", &used), "a ${env:T} b ${env:P}");
    }

    #[test]
    fn 全是不限就不交给宿主复核() {
        let any = Used { name: "A".into(), value: "x".into(), scope: vec!["*".into()], layer: Layer::Settings };
        let web = Used { name: "B".into(), value: "y".into(), scope: vec!["web:a.com".into()], layer: Layer::Session };
        assert!(scopes_for_host(std::slice::from_ref(&any)).is_empty());
        assert_eq!(scopes_for_host(&[any, web]), vec![vec!["*".to_owned()], vec!["web:a.com".to_owned()]]);
    }

    #[test]
    fn 确认_总是允许按名字和种类记_evaluate不给() {
        let _g = user_env::test_lock();
        user_env::clear_sessions();
        user_env::set(Vec::new());
        user_env::session_put("s1", "SID", "sid-value".into(), "测试", vec!["web:a.com".into()], 1)
            .expect("存");
        let msg = || riot_protocol::ui_text!("tools.ask.secret.web", names = "SID");
        let names = vec!["SID".to_owned()];
        let ctx = PermissionContext::default();
        match consent(&names, "web", msg(), &ctx, true) {
            Some(PermissionResult::Ask { suggestions, reason, .. }) => {
                assert!(matches!(reason, DecisionReason::SafetyCheck { .. }));
                assert!(matches!(&suggestions[..], [PermissionUpdate::AddRule { tool, pattern: Some(p), .. }]
                    if tool == SECRET_RULE_TOOL && p == "SID@web"));
            }
            other => panic!("{other:?}"),
        }
        match consent(&names, "web", msg(), &ctx, false) {
            Some(PermissionResult::Ask { suggestions, .. }) => assert!(suggestions.is_empty()),
            other => panic!("{other:?}"),
        }
        let remembered = PermissionContext {
            rules: vec![riot_protocol::permission::PermissionRule {
                tool: SECRET_RULE_TOOL.into(),
                pattern: Some("SID@web".into()),
                decision: RuleDecision::Allow,
                source: riot_protocol::permission::RuleSource::Session,
            }],
            ..PermissionContext::default()
        };
        assert!(consent(&names, "web", msg(), &remembered, true).is_none());
        assert!(consent(&names, "process", msg(), &remembered, true).is_some(), "种类不同要再问");
        assert!(consent(&names, "web", msg(), &remembered, false).is_some(), "不许总是允许的照问");
        assert!(consent(&[], "web", msg(), &ctx, true).is_none());

        // 范围不限的（设置层默认）永远不给总是允许，规则在也照问。
        user_env::set(vec![("BANK_PASSWORD".into(), "hunter2-bank".into())]);
        let bank = vec!["BANK_PASSWORD".to_owned()];
        match consent(&bank, "web", msg(), &ctx, true) {
            Some(PermissionResult::Ask { suggestions, .. }) => assert!(suggestions.is_empty()),
            other => panic!("{other:?}"),
        }
        let stale_rule = PermissionContext {
            rules: vec![riot_protocol::permission::PermissionRule {
                tool: SECRET_RULE_TOOL.into(),
                pattern: Some("BANK_PASSWORD@web".into()),
                decision: RuleDecision::Allow,
                source: riot_protocol::permission::RuleSource::Session,
            }],
            ..PermissionContext::default()
        };
        assert!(consent(&bank, "web", msg(), &stale_rule, true).is_some());
        user_env::set(Vec::new());
        user_env::clear_sessions();
    }
}
