//! 远程连接的命令分发：命令名 + JSON 参数 → 调 lib.rs 里**同一个**处理函数。
//!
//! 分发表不在这里手写，由命令表（`src/command_table.rs`）生成
//! （`crate::dispatch_command`）：
//! - 共用命令的处理函数标了 `#[host_command]`，宏按签名生成拆包函数 ——
//!   参数名、顺序、类型都来自签名，桌面和远程走的是同一份代码；
//! - 桌面专用命令对远程观看者语义不同，远程版本手写在 [`super::desktop`]。
//!
//! 这里只有两样：参数袋 [`Call`]（拆包函数从它取值），和把结果包成帧的
//! [`ok`] / [`val`] / [`raw`]。
//!
//! 参数名按 Tauri 的约定：Rust 的 `session_id` 在 JSON 里是 `sessionId`。
//! 前端 bridge 已经按这个约定在传，两条线共用同一份调用代码。

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::conn::ConnCtx;
use super::protocol::channel_id;
use super::{HostCtx, Remote};
use crate::ipc::{Channel, InvokeResponseBody, IpcResponse, Response, State};
use crate::state::AppState;
use crate::term::Terminals;
use crate::HostResult;
use riot_protocol::{UiError, ui_error};

/// 一条命令的结果。
pub enum Outcome {
    Json(Value),
    /// 对应 Tauri 的 `ipc::Response`：原样是字节，不经 JSON。
    Raw(Vec<u8>),
}

/// 一次远程调用：宿主状态、这条连接、参数袋。
///
/// 参数按名取一个就从袋里拿走，取错类型报一句带参数名的话。
pub struct Call<'c> {
    host: &'c HostCtx,
    remote: &'c Remote,
    ctx: &'c ConnCtx,
    map: serde_json::Map<String, Value>,
}

impl<'c> Call<'c> {
    pub fn state(&self) -> State<'c, AppState> {
        State::from_ref(&self.host.state)
    }

    pub fn terms(&self) -> State<'c, Terminals> {
        State::from_ref(&self.host.terms)
    }

    pub fn remote(&self) -> State<'c, Remote> {
        State::from_ref(self.remote)
    }

    /// 这条连接的观看者号（订阅、终端、浏览器面板按它区分谁在看）。
    pub fn viewer(&self) -> &'c str {
        self.ctx.viewer.as_str()
    }

    /// 宿主的版本号。
    pub fn version(&self) -> &'c str {
        &self.host.version
    }

    /// 取一个普通参数。缺的当 `null`（`Option<T>` 因此能省略），和 Tauri 一致。
    pub fn take<T: DeserializeOwned>(&mut self, key: &str) -> Result<T, UiError> {
        let v = self.map.remove(key).unwrap_or(Value::Null);
        serde_json::from_value(v).map_err(|e| ui_error!("host.remote.badParam", name = key; e))
    }

    /// 取一个通道参数：占位串 → 挂在这条连接上的 [`Channel`]。
    pub fn chan<T>(&mut self, key: &str) -> Result<Channel<T>, UiError> {
        let v = self.map.remove(key).unwrap_or(Value::Null);
        let id = channel_id(&v).ok_or_else(|| ui_error!("host.remote.badParam", name = key))?;
        Ok(self.ctx.channel(id))
    }
}

/// `HostResult<T>` → 结果帧。错误按 [`crate::HostError::to_ui`]，和桌面那边
/// `serde::Serialize for HostError` 给前端的是同一份结构。
pub fn ok<T: Serialize>(r: HostResult<T>) -> Result<Outcome, UiError> {
    match r {
        Ok(v) => val(v),
        Err(e) => Err(e.to_ui()),
    }
}

/// 不会失败的返回值。
pub fn val<T: Serialize>(v: T) -> Result<Outcome, UiError> {
    serde_json::to_value(v)
        .map(Outcome::Json)
        .map_err(|e| ui_error!("host.remote.encode"; e))
}

/// `HostResult<ipc::Response>` → 原样的字节（大文件不走 JSON）。
pub fn raw(r: HostResult<Response>) -> Result<Outcome, UiError> {
    match r {
        Ok(resp) => match resp.body() {
            Ok(InvokeResponseBody::Raw(bytes)) => Ok(Outcome::Raw(bytes)),
            Ok(InvokeResponseBody::Json(s)) => serde_json::from_str(&s)
                .map(Outcome::Json)
                .map_err(|e| ui_error!("host.remote.encode"; e)),
            Err(e) => Err(ui_error!("host.remote.encode"; e)),
        },
        Err(e) => Err(e.to_ui()),
    }
}

/// 分发一条命令。
pub async fn dispatch(
    host: &HostCtx,
    remote: &Remote,
    ctx: &ConnCtx,
    cmd: &str,
    args: Value,
) -> Result<Outcome, UiError> {
    let map = match args {
        Value::Object(m) => m,
        Value::Null => serde_json::Map::new(),
        _ => return Err(ui_error!("host.remote.badParam", name = "args")),
    };
    let mut call = Call {
        host,
        remote,
        ctx,
        map,
    };
    crate::dispatch_command(cmd, &mut call).await
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoAssets;
    impl super::super::Assets for NoAssets {
        fn get(&self, _: &str) -> Option<super::super::Asset> {
            None
        }
    }

    async fn run(cmd: &str, args: Value) -> Result<Outcome, UiError> {
        let dir = std::env::temp_dir().join(format!(
            "riot-dispatch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        #[allow(clippy::disallowed_methods)]
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::with_config_path(dir.join("config.json"));
        let host = HostCtx {
            terms: state.terminals(),
            state,
            version: "9.9.9".into(),
            assets: std::sync::Arc::new(NoAssets),
        };
        let remote = Remote::default();
        let ctx = ConnCtx::detached("v1");
        dispatch(&host, &remote, &ctx, cmd, args).await
    }

    fn json(o: Result<Outcome, UiError>) -> Value {
        match o {
            Ok(Outcome::Json(v)) => v,
            Ok(Outcome::Raw(_)) => panic!("该是 JSON"),
            Err(e) => panic!("不该失败：{}", e.text.key),
        }
    }

    fn key(o: Result<Outcome, UiError>) -> String {
        match o {
            Err(e) => e.text.key,
            Ok(_) => panic!("该失败"),
        }
    }

    #[tokio::test]
    async fn 未知命令明说() {
        assert_eq!(key(run("no_such_thing", Value::Null).await), "host.remote.unknownCommand");
    }

    #[tokio::test]
    async fn 桌面专用命令走手写的远程版本() {
        assert_eq!(json(run("app_version", Value::Null).await), "9.9.9");
        assert_eq!(json(run("clipboard_paths", Value::Null).await), serde_json::json!([]));
        assert_eq!(key(run("secrets_reveal", Value::Null).await), "host.secrets.remoteReveal");
    }

    /// 共用命令的拆包从签名生成：参数按 camelCase 名取（`session_id` →
    /// `sessionId`）。缺参数报参数错；参数齐了才走到命令本身（这里是"没有
    /// 这个会话"）。
    #[tokio::test]
    async fn 共用命令按签名取参数() {
        let missing = run("set_session_planning", serde_json::json!({ "planning": true })).await;
        assert_eq!(key(missing), "host.remote.badParam");
        let wrong_name = run(
            "set_session_planning",
            serde_json::json!({ "session_id": "s1", "planning": true }),
        )
        .await;
        assert_eq!(key(wrong_name), "host.remote.badParam", "参数名是 sessionId 不是 session_id");
        let ok = run(
            "set_session_planning",
            serde_json::json!({ "sessionId": "s1", "planning": true }),
        )
        .await;
        assert_ne!(key(ok), "host.remote.badParam", "参数齐了该走到命令本身");
    }

    /// 同步命令、无状态参数也能分发。
    #[tokio::test]
    async fn 同步命令照样分发() {
        let v = json(run("probe_dirs", serde_json::json!({ "paths": [] })).await);
        assert_eq!(v, serde_json::json!([]));
    }
}
