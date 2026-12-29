//! 反向 RPC:内核 → 宿主的调用契约。
//!
//! 终端面板(PTY)和面板浏览器(Chromium)是**宿主能力** —— 用户看得见、
//! 管得着的东西必须活在宿主进程里(ARCHITECTURE.md §2.4)。内核里的
//! agent 工具要用它们,就得反过来调宿主。
//!
//! # 传输
//!
//! 走同一条 stdio 管道:内核往 stdout 写 `{"jsonrpc","id","method","params"}`
//! (和宿主发请求同形,方向相反),宿主处理后把 `{"jsonrpc","id","result"}`
//! 写回内核 stdin。两个方向的 id 空间各自独立 —— 配对表各自维护,靠
//! "有没有 method 字段"区分请求与应答,不会串。
//!
//! # 为什么不进 generated.ts
//!
//! 这套类型只在两个 Rust 进程之间走,前端不消费 —— 所以不挂 JsonSchema、
//! 不进 schema 根。Rust↔Rust 的一致性由"两边 depend 同一个 crate"保证。

use serde::{Deserialize, Serialize};

use crate::browser::{
    Action, CookieOp, InterceptOp, Nav, NetQuery, ReplayOptions, TabId, Target, WaitCondition,
};
use crate::secret::Secret;
use crate::id::SessionId;
use crate::terminal::TerminalInfo;

/// 内核发给宿主的请求。
///
/// 都带 `session_id`:浏览器实例按会话隔离(profile 目录就是会话 id),
/// 终端 spawn 的 cwd 是会话的项目根 —— 宿主按它查登记表。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum HostRequest {
    /// 在终端面板起一条长期命令(dev server 之类),立刻返回终端号。
    #[serde(rename = "terminal.spawn")]
    TerminalSpawn {
        session_id: SessionId,
        command: String,
        title: String,
    },
    /// 读某个终端最近 `lines` 行输出(已去 ANSI)。
    #[serde(rename = "terminal.read")]
    TerminalRead {
        session_id: SessionId,
        id: u32,
        lines: usize,
    },
    /// 停掉一个终端。幂等。
    #[serde(rename = "terminal.kill")]
    TerminalKill { session_id: SessionId, id: u32 },
    /// 模型起过的终端清单。
    #[serde(rename = "terminal.list")]
    TerminalList { session_id: SessionId },

    /// 浏览器操作。方法多且形状一致(作用于会话的面板浏览器、回一段文本),
    /// 收成一个变体 + [`BrowserCall`] 枚举,不然这里要摊十八个变体。
    #[serde(rename = "browser.call")]
    BrowserCall {
        session_id: SessionId,
        call: BrowserCall,
    },

    /// 环境快照:终端与浏览器现状 + 新告警。内核在轮首采样,差分注入,
    /// 见 docs/ENV_DESIGN.md §3。
    #[serde(rename = "env.snapshot")]
    EnvSnapshot { session_id: SessionId },

    /// 定时任务操作。调度权威在宿主(riot_protocol::schedule 模块头),
    /// 内核的 Schedule 工具经这里转发。session_id 是发起会话:创建
    /// "在本会话续跑"的任务时,宿主拿它当目标;新会话任务拿它查项目根。
    #[serde(rename = "schedule.call")]
    ScheduleCall {
        session_id: SessionId,
        call: ScheduleCall,
    },

    /// 重读 `config.json` 并对齐 MCP。配置是应用级的，不带会话。
    /// 应答是给模型看的一段状态说明（[`HostResponse::Text`]），读不懂 /
    /// 校验不过回 [`HostResponse::Error`]，原因在 message 里。
    #[serde(rename = "config.reload")]
    ConfigReload,

    /// 给一组用户环境变量补写说明（`RequestEnv` 带了 `group_description`、
    /// 而变量都已配好、不出表单时）。说明归宿主存（auth.json 旁的
    /// `env-group:` 键），存完宿主把全量推回内核。应答 [`HostResponse::Ok`]。
    #[serde(rename = "env.describe_group")]
    EnvDescribeGroup { prefix: String, description: String },
}

/// [`crate::schedule::ScheduleAccess`] 各方法的序列化形状,一一对应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleCall {
    Create { spec: crate::schedule::ScheduleSpec },
    List,
    SetEnabled { id: String, enabled: bool },
    Delete { id: String },
}

/// [`crate::browser::BrowserAccess`] 各方法的序列化形状,一一对应。
/// (tag 叫 `kind` 而不是 `op`:Intercept 变体有个同名字段 `op`,serde
/// 的 internal tag 不允许和变体字段撞名。)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserCall {
    Navigate {
        url: String,
    },
    Screenshot {
        deterministic: bool,
        #[serde(default)]
        full_page: bool,
        #[serde(default)]
        png: bool,
    },
    Snapshot {
        #[serde(default)]
        page: Option<u32>,
    },
    SnapshotMarked,
    Console,
    CurrentUrl,
    Click {
        target: Target,
    },
    TypeText {
        target: Target,
        /// 可能是 `${env:…}` 展开后的密码，见 [`Secret`]。
        text: Secret<String>,
        submit: bool,
    },
    PressKey {
        key: String,
    },
    Scroll {
        delta_y: f64,
    },
    WaitFor {
        cond: WaitCondition,
        timeout_ms: u64,
    },
    Act {
        action: Action,
    },
    Browse {
        nav: Nav,
    },
    Evaluate {
        expr: String,
    },
    SourceOf {
        target: Target,
    },
    SnapshotTab {
        tab: TabId,
        #[serde(default)]
        page: Option<u32>,
    },
    Upload {
        target: Target,
        paths: Vec<String>,
    },
    Cookies {
        #[serde(default)]
        name: Option<String>,
    },
    SetCookie {
        op: CookieOp,
    },
    Network {
        query: NetQuery,
    },
    Replay {
        url: String,
        method: String,
        /// 请求头和请求体可能带令牌，见 [`Secret`]。
        headers: Secret<serde_json::Value>,
        body: Option<Secret<String>>,
        /// 响应体不截断（见 `BrowserAccess::replay`）。老内核不发这个字段。
        #[serde(default)]
        full: bool,
        /// 重放通道与选项。老内核不发这个字段，按默认（宿主 HTTP）处理。
        #[serde(default)]
        opts: ReplayOptions,
    },
    Intercept {
        op: InterceptOp,
    },
    /// 见 `BrowserAccess::fetch_secret`。应答是 [`HostResponse::Secret`]。
    FetchSecret {
        source: crate::secret::SecretSource,
    },
    /// 见 `BrowserAccess::type_guarded`。
    TypeGuarded {
        target: Target,
        text: Secret<String>,
        submit: bool,
        scopes: Vec<Vec<String>>,
    },
    /// 见 `BrowserAccess::set_cookie_guarded`。
    SetCookieGuarded {
        op: CookieOp,
        scopes: Vec<Vec<String>>,
    },
    /// 见 `BrowserAccess::evaluate_with_secrets`。
    EvaluateWithSecrets {
        function: String,
        args: Secret<serde_json::Value>,
        scopes: Vec<Vec<String>>,
    },
}

/// 宿主对 [`HostRequest`] 的应答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum HostResponse {
    /// terminal.spawn:新终端的号。
    TerminalId { id: u32 },
    /// terminal.list。
    Terminals { items: Vec<TerminalInfo> },
    /// 文本结果(terminal.read 和大多数浏览器方法)。
    Text { text: String },
    /// browser.console。
    Lines { lines: Vec<String> },
    /// browser.fetch_secret:取到的机密值。值包在 [`Secret`] 里，`{:?}` 不出值。
    Secret {
        secret: crate::secret::CapturedSecret,
    },
    /// browser.snapshot_marked:编号清单 + 带框视口截图(base64 JPEG)。
    Marked { listing: String, screenshot: String },
    /// env.snapshot。
    Env { snapshot: crate::env::EnvSnapshot },
    /// schedule.call 的 create / set_enabled:操作后的任务视图。装箱:任务视图
    /// 比其它变体大一截,内联的话整个枚举都按它分配(clippy large_enum_variant)。
    /// serde 对 Box 透明,线上格式不变。
    Schedule {
        task: Box<crate::schedule::ScheduledTask>,
    },
    /// schedule.call 的 list。
    Schedules {
        tasks: Vec<crate::schedule::ScheduledTask>,
    },
    /// 无返回数据的成功(terminal.kill、browser.navigate、schedule 删除)。
    Ok,
    /// 失败。`kind` 必须区分开 —— 工具层对两种失败给模型的指引相反:
    /// 不可用 → 别重试、换别的工具;目标失效 → 重拍快照再来。
    Error {
        kind: HostCallErrorKind,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCallErrorKind {
    /// 能力整个不可用(没装配/没打包/进程没起来)。
    Unavailable,
    /// 目标指不到(编号过期、元素消失、终端号不存在)。
    Target,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 请求走点分方法名_便于宿主按前缀分发() {
        let req = HostRequest::TerminalList {
            session_id: SessionId::from_raw("s1"),
        };
        let v = serde_json::to_value(&req).expect("序列化");
        assert_eq!(v["method"], "terminal.list");
        assert_eq!(v["params"]["session_id"], "s1");
    }

    #[test]
    fn 浏览器调用带完整目标参数() {
        let req = HostRequest::BrowserCall {
            session_id: SessionId::from_raw("s1"),
            call: BrowserCall::Click {
                target: Target::Ref(3),
            },
        };
        let line = serde_json::to_string(&req).expect("序列化");
        let back: HostRequest = serde_json::from_str(&line).expect("往返");
        assert_eq!(back, req, "跨进程往返不能丢信息");
    }

    #[test]
    fn 不带参数的请求经信封往返() {
        // 内核发出去的信封里 params 是 null，宿主照原样拼回来再解析。
        let v = serde_json::to_value(HostRequest::ConfigReload).expect("序列化");
        assert_eq!(v["method"], "config.reload");
        let envelope = serde_json::json!({ "method": v.get("method"), "params": v.get("params") });
        let back: HostRequest = serde_json::from_value(envelope).expect("宿主能解析");
        assert_eq!(back, HostRequest::ConfigReload);
    }

    #[test]
    fn 错误应答分得清不可用和目标失效() {
        // 工具层对这两种失败的指引相反,kind 混了会把模型引进死胡同。
        let e = HostResponse::Error {
            kind: HostCallErrorKind::Target,
            message: "编号 [3] 不在最近一次快照里".into(),
        };
        let v = serde_json::to_value(&e).expect("序列化");
        assert_eq!(v["data"]["kind"], "target");
    }

    /// 带真值的变体 `{:?}` 不出值，线上 JSON 和改之前一样（老内核 / 老宿主互通）。
    #[test]
    fn 带值的调用_debug不出值_线上格式不变() {
        let call = BrowserCall::TypeText {
            target: Target::Selector("#p".into()),
            text: Secret::new("hunter2-pass".into()),
            submit: false,
        };
        assert!(!format!("{call:?}").contains("hunter2"), "{call:?}");
        let v = serde_json::to_value(&call).expect("序列化");
        assert_eq!(v["text"], "hunter2-pass");

        let replay = BrowserCall::Replay {
            url: "https://a.test/api".into(),
            method: "POST".into(),
            headers: Secret::new(serde_json::json!({ "authorization": "Bearer tok-xyz" })),
            body: Some(Secret::new("pw=hunter2".into())),
            full: false,
            opts: ReplayOptions::default(),
        };
        let dbg = format!("{replay:?}");
        assert!(!dbg.contains("tok-xyz") && !dbg.contains("hunter2"), "{dbg}");
        let v = serde_json::to_value(&replay).expect("序列化");
        assert_eq!(v["headers"]["authorization"], "Bearer tok-xyz");
        assert_eq!(v["body"], "pw=hunter2");
        let back: BrowserCall = serde_json::from_value(v.clone()).expect("反序列化");
        assert_eq!(back, replay);
        // 老内核不发 opts：仍按默认（宿主 HTTP）解析。
        let mut legacy = v;
        legacy.as_object_mut().expect("对象").remove("opts");
        let legacy_back: BrowserCall = serde_json::from_value(legacy).expect("老格式");
        assert_eq!(legacy_back, replay);
    }
}
