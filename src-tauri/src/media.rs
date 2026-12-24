//! 音视频边播边读。
//!
//! 别的预览是整份读进 webview 再解析（`read_file_bytes`，有大小上限）。音视频
//! 不用：播放器自己会按 `Range` 一段段要，拖进度条就要那一处。所以给它一个
//! 能按范围读的地址，多大的文件都不占内存、点开就能播。
//!
//! 三处端出，逻辑都在这里：桌面走自定义协议 `riot-media://`（Windows 上是
//! `http://riot-media.localhost`），网页版走远程服务的 `/__riot_media/`，
//! 开发时由 Vite 反代到后者。
//!
//! 地址里是一枚随机票，不是路径：`<video>` 带不上远程令牌，票就是门 ——
//! 只发给能调命令的一方（桌面界面、验过身份的远程连接）。地址里不出现路径，
//! 也就不会从日志、历史记录里漏出去。
//!
//! `[约束]` 票换回路径之后，每次读都重新过一遍 [`crate::preview::resolve`]。
//! 只在发票时查的话，之后项目被移除、路径被换成指向围栏外的软链接，旧票
//! 还能接着读。

// 宿主层：读的是用户点开的真实文件。见 clippy.toml。
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use riot_protocol::{UiError, ui_error};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use crate::state::AppState;

/// 桌面协议一次最多回多少。协议的响应只能是一整块内存，播放器要「从这里到
/// 文件尾」时给它前面这一段，它会接着要后面的。
#[cfg(feature = "desktop")]
const DESKTOP_CHUNK: u64 = 2 * 1024 * 1024;

/// 放得了的类型。和前端 FilePreview 的 VIDEO_MIME / AUDIO_MIME 一致。
///
/// `[约束]` 只列音视频。网页版上这些地址和 Riot 界面同源，放进来一个 HTML
/// 或 SVG，单独打开就是在界面的 origin 里跑脚本。
fn mime_of(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        _ => return None,
    })
}

#[derive(Default)]
struct Issued {
    paths: HashMap<String, PathBuf>,
    /// 路径 → 最近一枚票，和发票时文件的样子。
    latest: HashMap<PathBuf, (String, u64, Option<SystemTime>)>,
}

/// 发出去的票。只在内存里，重启就作废。
#[derive(Default)]
pub struct Tickets(Mutex<Issued>);

impl Tickets {
    /// 给一个文件发票。文件没变就还是同一枚 —— 流式回答落定时换组件实例，
    /// 地址不变播放器和封面就不用重来；变了发新的，不然播放器会拿缓存里的旧片子。
    pub async fn issue(&self, state: &AppState, requested: &str) -> Result<String, UiError> {
        let path = crate::preview::resolve(state, requested).await?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| ui_error!("host.file.readFailed"; e))?;
        if !meta.is_file() {
            return Err(ui_error!("host.file.notFile"));
        }
        if mime_of(&path).is_none() {
            return Err(ui_error!("host.file.readFailed"; "not a playable media type"));
        }
        let (len, modified) = (meta.len(), meta.modified().ok());
        let mut issued = self.0.lock().expect("媒体票锁");
        if let Some((ticket, l, m)) = issued.latest.get(&path)
            && (*l, *m) == (len, modified)
        {
            return Ok(ticket.clone());
        }
        let ticket = crate::remote::auth::generate_token();
        issued.paths.insert(ticket.clone(), path.clone());
        issued.latest.insert(path, (ticket.clone(), len, modified));
        Ok(ticket)
    }

    fn path(&self, ticket: &str) -> Option<PathBuf> {
        self.0.lock().expect("媒体票锁").paths.get(ticket).cloned()
    }
}

/// 要回的一段：状态、响应头、已经定位好的文件和还要读多少字节。
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    /// 没有正文（HEAD、出错）时是 None。
    pub body: Option<(tokio::fs::File, u64)>,
}

impl Reply {
    fn empty(status: u16) -> Self {
        Self { status, headers: vec![("Cache-Control", "no-store".into())], body: None }
    }
}

/// 解析 `Range`。`None` = 没给或看不懂，按整个文件回；`Some(None)` = 范围落在
/// 文件外（416）。只认单段，播放器不会要多段。
fn parse_range(header: Option<&str>, len: u64) -> Option<Option<(u64, u64)>> {
    let spec = header?.trim().strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        return Some((n > 0 && len > 0).then(|| (len.saturating_sub(n), len - 1)));
    }
    let start: u64 = a.parse().ok()?;
    let end: u64 = if b.is_empty() { u64::MAX } else { b.parse().ok()? };
    if end < start {
        return None;
    }
    Some((start < len).then(|| (start, end.min(len - 1))))
}

/// 答一个媒体请求。`max` 是一次最多给多少（桌面协议用）；给不满时回 206 加
/// 实际的范围，播放器据此接着要。
pub async fn respond(state: &AppState, method: &str, ticket: &str, range: Option<&str>, max: Option<u64>) -> Reply {
    if method != "GET" && method != "HEAD" {
        return Reply::empty(405);
    }
    let Some(stored) = state.media().path(ticket) else {
        return Reply::empty(404);
    };
    let Ok(path) = crate::preview::resolve(state, &stored.to_string_lossy()).await else {
        return Reply::empty(404);
    };
    let Some(mime) = mime_of(&path) else {
        return Reply::empty(404);
    };
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        return Reply::empty(404);
    };
    let len = match file.metadata().await {
        Ok(m) if m.is_file() => m.len(),
        _ => return Reply::empty(404),
    };

    let asked = parse_range(range, len);
    let (start, mut count, mut partial) = match asked {
        Some(None) => {
            let mut r = Reply::empty(416);
            r.headers.push(("Content-Range", format!("bytes */{len}")));
            return r;
        }
        Some(Some((a, b))) => (a, b - a + 1, true),
        None => (0, len, false),
    };
    if let Some(max) = max
        && count > max
    {
        count = max;
        partial = true;
    }

    let mut headers = vec![
        ("Content-Type", mime.to_owned()),
        ("Accept-Ranges", "bytes".into()),
        ("Content-Length", count.to_string()),
        ("X-Content-Type-Options", "nosniff".into()),
        ("Cache-Control", "no-cache".into()),
    ];
    if partial {
        headers.push(("Content-Range", format!("bytes {start}-{}/{len}", start + count - 1)));
    }
    let status = if partial { 206 } else { 200 };
    if method == "HEAD" {
        return Reply { status, headers, body: None };
    }
    if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return Reply::empty(500);
    }
    Reply { status, headers, body: Some((file, count)) }
}

/// 把正文读进内存（桌面协议、测试）。
pub async fn read_body(body: Option<(tokio::fs::File, u64)>) -> std::io::Result<Vec<u8>> {
    let Some((file, count)) = body else { return Ok(Vec::new()) };
    let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    file.take(count).read_to_end(&mut out).await?;
    Ok(out)
}

/// 桌面版的自定义协议。
///
/// 带 `Access-Control-Allow-Origin`：协议和界面不同源，没有这一行，播放器的
/// 画面就画不进 canvas，视频封面和暂停截图都取不出来。
#[cfg(feature = "desktop")]
pub async fn serve(state: &AppState, req: tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let ticket = req.uri().path().trim_start_matches('/');
    let range = req.headers().get("range").and_then(|v| v.to_str().ok());
    let mut reply = respond(state, req.method().as_str(), ticket, range, Some(DESKTOP_CHUNK)).await;
    let body = match read_body(reply.body.take()).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "media read failed");
            reply = Reply::empty(500);
            Vec::new()
        }
    };
    let mut b = tauri::http::Response::builder()
        .status(reply.status)
        .header("Access-Control-Allow-Origin", "*")
        .header("Access-Control-Expose-Headers", "Content-Range, Content-Length, Accept-Ranges");
    for (k, v) in &reply.headers {
        b = b.header(*k, v.as_str());
    }
    b.body(body).unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 范围解析() {
        let r = |s| parse_range(Some(s), 100);
        assert_eq!(parse_range(None, 100), None);
        assert_eq!(r("bytes=0-1"), Some(Some((0, 1))));
        assert_eq!(r("bytes=10-"), Some(Some((10, 99))));
        assert_eq!(r("bytes=90-500"), Some(Some((90, 99))), "超出文件尾按文件尾");
        assert_eq!(r("bytes=-10"), Some(Some((90, 99))));
        assert_eq!(r("bytes=-500"), Some(Some((0, 99))));
        assert_eq!(r("bytes=100-"), Some(None), "从文件尾之后开始");
        assert_eq!(r("bytes=-0"), Some(None));
        assert_eq!(r("bytes=5-2"), None);
        assert_eq!(r("bytes=0-1,5-6"), None, "多段不支持，按整个文件回");
        assert_eq!(parse_range(Some("bytes=0-"), 0), Some(None), "空文件");
    }

    fn state(name: &str) -> (tempfile::TempDir, AppState) {
        let dir = tempfile::Builder::new().prefix(name).tempdir().expect("临时目录");
        let state = AppState::restore_at(dir.path().join("config.json"));
        (dir, state)
    }

    /// 临时目录本来就在预览围栏里，测试文件放那儿就能点开。
    #[tokio::test]
    async fn 只读要的那一段() {
        let (dir, state) = state("media-range");
        let file = dir.path().join("a.mp4");
        let bytes: Vec<u8> = (0..=255).cycle().take(5000).collect();
        std::fs::write(&file, &bytes).expect("写");
        let ticket = state.media().issue(&state, &file.to_string_lossy()).await.expect("票");
        assert!(!ticket.contains("a.mp4"), "地址里不带路径");

        let r = respond(&state, "GET", &ticket, Some("bytes=1000-1099"), None).await;
        assert_eq!(r.status, 206);
        assert!(r.headers.contains(&("Content-Range", "bytes 1000-1099/5000".into())));
        assert!(r.headers.contains(&("Content-Type", "video/mp4".into())));
        assert_eq!(read_body(r.body).await.expect("读"), &bytes[1000..1100]);

        let r = respond(&state, "GET", &ticket, Some("bytes=4000-"), Some(100)).await;
        assert!(r.headers.contains(&("Content-Range", "bytes 4000-4099/5000".into())), "给不满时报实际范围");
        assert_eq!(read_body(r.body).await.expect("读"), &bytes[4000..4100]);

        let r = respond(&state, "GET", &ticket, None, None).await;
        assert_eq!((r.status, read_body(r.body).await.expect("读").len()), (200, 5000));
        assert_eq!(respond(&state, "GET", &ticket, Some("bytes=5000-"), None).await.status, 416);
        assert_eq!(respond(&state, "POST", &ticket, None, None).await.status, 405);
        assert_eq!(respond(&state, "GET", "nope", None, None).await.status, 404);
    }

    #[tokio::test]
    async fn 文件没变票不变_变了换新票() {
        let (dir, state) = state("media-ticket");
        let file = dir.path().join("a.mp3");
        std::fs::write(&file, "1").expect("写");
        let p = file.to_string_lossy().into_owned();
        let one = state.media().issue(&state, &p).await.expect("票");
        assert_eq!(state.media().issue(&state, &p).await.expect("票"), one);
        std::fs::write(&file, "22").expect("改");
        assert_ne!(state.media().issue(&state, &p).await.expect("票"), one);
    }

    /// 网页版上这些地址和界面同源，HTML / SVG 混进来就能在界面里跑脚本。
    #[tokio::test]
    async fn 不是音视频不发票() {
        let (dir, state) = state("media-type");
        for name in ["x.html", "x.svg", "x.txt", "noext"] {
            let file = dir.path().join(name);
            std::fs::write(&file, "x").expect("写");
            assert!(state.media().issue(&state, &file.to_string_lossy()).await.is_err(), "{name}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 发票后换成指向围栏外的软链接读不到() {
        let (dir, state) = state("media-link");
        let file = dir.path().join("a.mp4");
        std::fs::write(&file, "ok").expect("写");
        let ticket = state.media().issue(&state, &file.to_string_lossy()).await.expect("票");
        std::fs::remove_file(&file).expect("删");
        std::os::unix::fs::symlink("/etc/hosts", &file).expect("链");
        assert_eq!(respond(&state, "GET", &ticket, None, None).await.status, 404);
    }
}
