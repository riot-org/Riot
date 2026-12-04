//! 应用更新：对照 GitHub Release 看有没有新版本，桌面正式版还能在应用里
//! 把它下载、装上、重启。
//!
//! 两件事走两条路，刻意不合并：
//!
//! - [`check`] 问 GitHub 的 Release API：「当前是不是旧的」「更新说明」
//!   「去哪手动下」。网页版和桌面都用它。CSP 不许前端直连 api.github.com，
//!   所以检查必须走宿主。
//! - [`download`] / [`install`]（只在桌面构建里有）走 Tauri 的 updater 插件：
//!   读发版流程挂在 Release 上的 `latest.json`，下载、验签、替换、重启。
//!   清单由 `scripts/updater-manifest.py` 生成，见 `.github/workflows/release.yml`。
//!
//! `[约束]` 应用内安装任何一步不成（清单里没有这个平台、下载断了、装不进去），
//! 前端都要退回 [`UpdateInfo::url`] 让用户手动下载 —— 所以 `check` 不能依赖
//! `latest.json`，那份清单坏了的时候恰恰是最需要这条退路的时候。
//!
//! `[取舍]` 更新是用户点了才下，不在后台悄悄拉：安装包带着整个内置浏览器，
//! 一百多 MB，不该替用户决定什么时候花这份流量。下完也不自己重启 —— 重启会
//! 掐掉正在跑的任务，什么时候装由用户点（见 [`install`]）。

use riot_protocol::ui_error;
use serde::{Deserialize, Serialize};

use crate::HostResult;

const RELEASES_LATEST: &str = "https://api.github.com/repos/riot-org/Riot/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/riot-org/Riot/releases";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current: String,
    pub latest: Option<String>,
    pub notes: Option<String>,
    /// 优先给当前平台的安装包，没有就给 Release 页。
    pub url: String,
    pub newer: bool,
    /// 这份宿主能不能在应用里直接装（[`download`] + [`install`]）。不能的时候
    /// 前端只给「去下载」。
    pub can_install: bool,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

/// `can_install`：调用方说了算 —— 桌面窗口传 [`installable`]，远程观看者一律
/// `false`（换的是宿主机上那份应用，不该由不在机器前的人触发重启）。
pub async fn check(current: &str, can_install: bool) -> HostResult<UpdateInfo> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent(format!("Riot/{current} (update-check)"))
        .build()
        .map_err(|e| ui_error!("host.update.failed"; e))?;

    let res = client
        .get(RELEASES_LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| ui_error!("host.update.failed"; e))?;

    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(UpdateInfo {
            current: current.to_owned(),
            latest: None,
            notes: None,
            url: RELEASES_PAGE.into(),
            newer: false,
            can_install,
        });
    }
    if !res.status().is_success() {
        return Err(
            ui_error!("host.update.failed"; format!("GitHub returned HTTP {}", res.status()))
                .into(),
        );
    }

    let body = res
        .text()
        .await
        .map_err(|e| ui_error!("host.update.failed"; e))?;
    let rel: GhRelease = serde_json::from_str(&body)
        .map_err(|e| ui_error!("host.update.failed"; format!("unexpected GitHub response: {e}")))?;

    Ok(UpdateInfo {
        can_install,
        ..from_release(current, &rel)
    })
}

fn from_release(current: &str, rel: &GhRelease) -> UpdateInfo {
    let latest = normalize_version(&rel.tag_name);
    let url = pick_asset(&rel.assets)
        .map(|a| a.browser_download_url.clone())
        .unwrap_or_else(|| rel.html_url.clone());
    let notes = rel
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    UpdateInfo {
        newer: is_newer(&latest, current),
        current: current.to_owned(),
        latest: Some(latest),
        notes,
        url,
        can_install: false,
    }
}

/// `Riot_0.1.0` / `v0.1.0` / `0.1.0` → `0.1.0`
pub fn normalize_version(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("Riot_").unwrap_or(s);
    let s = s
        .strip_prefix('v')
        .or_else(|| s.strip_prefix('V'))
        .unwrap_or(s);
    s.trim().to_owned()
}

fn version_key(raw: &str) -> Option<Vec<u64>> {
    let s = normalize_version(raw);
    let mut parts = Vec::new();
    for p in s.split('.') {
        let digits = p
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>();
        if digits.is_empty() {
            return None;
        }
        parts.push(digits.parse().ok()?);
        if parts.len() == 3 {
            break;
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (version_key(latest), version_key(current)) {
        (Some(a), Some(b)) => a > b,
        _ => normalize_version(latest) != normalize_version(current),
    }
}

fn pick_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    let prefer: &[&str] = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &["aarch64.dmg", ".dmg"]
        } else {
            &["x64.dmg", ".dmg"]
        }
    } else if cfg!(target_os = "windows") {
        &["x64-setup.exe", "-setup.exe", ".exe"]
    } else {
        &[]
    };
    for suffix in prefer {
        if let Some(a) = assets.iter().find(|a| a.name.ends_with(suffix)) {
            return Some(a);
        }
    }
    None
}

/// 这份构建能不能自己换自己。
///
/// dev 构建不行：`tauri dev` 跑的是 `target/debug/` 下的裸二进制，不在 `.app`
/// 或安装目录里，没有「把自己换成新版」这回事。
#[cfg(feature = "desktop")]
pub fn installable() -> bool {
    !cfg!(debug_assertions)
}

/// 下载进度。`total` 取自响应头，服务器没给就是 `None`。
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub received: u64,
    pub total: Option<u64>,
}

/// 进度至少隔这么多字节才报一次。插件按网络分片回调，一百多 MB 的包是上万
/// 次；逐片转给前端的话 IPC 比下载本身还忙。
#[cfg(feature = "desktop")]
const PROGRESS_STEP: u64 = 512 * 1024;

/// 下载好、验过签、等用户点「重启并安装」的那一份。
///
/// `[取舍]` 整包留在内存里（一百多 MB），不落盘。落盘要多管一个临时文件的
/// 生命周期，而且装之前得重新验签 —— 磁盘上的文件在等待期间可能被换掉。
/// 应用一退出这份就没了，下次启动重新下。
#[cfg(feature = "desktop")]
#[derive(Default)]
pub struct Pending(tokio::sync::Mutex<Option<Downloaded>>);

#[cfg(feature = "desktop")]
struct Downloaded {
    update: tauri_plugin_updater::Update,
    bytes: Vec<u8>,
}

/// 下载新版本并验签，存进 `pending`。回新版本号。
///
/// 重复调用是安全的：已经下好了直接回版本号；正在下就报 `host.update.busy`
/// （锁一直握到下载结束）。
///
/// `before_exit` 只在 Windows 上会被调到：那边的安装是「起安装器，然后本进程
/// 立刻 `exit(0)`」，不经过 Tauri 的退出事件，会话落盘、收子进程这些得在
/// 这个钩子里做。macOS 上包换好之后走正常的重启流程，用不着它。
#[cfg(feature = "desktop")]
pub async fn download(
    app: &tauri::AppHandle,
    pending: &Pending,
    before_exit: impl Fn() + Send + Sync + 'static,
    on_progress: impl Fn(DownloadProgress),
) -> HostResult<String> {
    use tauri_plugin_updater::UpdaterExt;

    if !installable() {
        return Err(ui_error!("host.update.unavailable"; "dev build").into());
    }
    let mut slot = pending
        .0
        .try_lock()
        .map_err(|_| ui_error!("host.update.busy"))?;
    if let Some(done) = slot.as_ref() {
        return Ok(done.update.version.clone());
    }

    let updater = app
        .updater_builder()
        .on_before_exit(before_exit)
        .build()
        .map_err(|e| ui_error!("host.update.unavailable"; e))?;
    let update = updater
        .check()
        .await
        .map_err(|e| ui_error!("host.update.unavailable"; e))?
        // 清单里的版本不比当前新。Release API 说有新版而清单没跟上时会到这里
        // （清单是发版最后一步才挂上去的）。
        .ok_or_else(|| ui_error!("host.update.unavailable"; "no newer version in latest.json"))?;

    let mut received = 0u64;
    let mut reported = 0u64;
    let bytes = update
        .download(
            |chunk, total| {
                received += chunk as u64;
                // 头一片立刻报（进度条马上动起来），之后按步长报，最后一片必报。
                let done = total.is_some_and(|t| received >= t);
                if reported == 0 || received - reported >= PROGRESS_STEP || done {
                    reported = received;
                    on_progress(DownloadProgress { received, total });
                }
            },
            || {},
        )
        .await
        .map_err(|e| ui_error!("host.update.downloadFailed"; e))?;

    let version = update.version.clone();
    tracing::info!(version, bytes = bytes.len(), "update downloaded and verified");
    *slot = Some(Downloaded { update, bytes });
    Ok(version)
}

/// 把下载好的那份装上，然后重启进新版本。
///
/// - macOS：解包、把 `.app` 整个换掉（目录不可写时系统会弹一次管理员授权），
///   再请求重启。重启走 Tauri 的退出事件，会话落盘和平时退出一样。
/// - Windows：起 NSIS 安装器后本进程立刻退出，这个函数不会返回；安装器装完
///   自己把应用拉起来。
///
/// 失败时下载的那份已经用掉了：装不进去多半是权限或磁盘问题，原样再试一次
/// 不会有不同结果，前端该退回手动下载。
#[cfg(feature = "desktop")]
pub async fn install(app: &tauri::AppHandle, pending: &Pending) -> HostResult<()> {
    let done = pending
        .0
        .lock()
        .await
        .take()
        .ok_or_else(|| ui_error!("host.update.installFailed"; "nothing downloaded"))?;
    let version = done.update.version.clone();
    // 解包几百 MB 是阻塞活，别占着异步线程。
    tauri::async_runtime::spawn_blocking(move || done.update.install(&done.bytes))
        .await
        .map_err(|e| ui_error!("host.update.installFailed"; e))?
        .map_err(|e| ui_error!("host.update.installFailed"; e))?;
    tracing::info!(version, "update installed; restarting");
    // `restart()` 在非主线程上会原地睡死等退出，占住一个异步线程；
    // `request_restart()` 发完请求就回来，退出事件照常触发。
    app.request_restart();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_都能收到三段版本号() {
        assert_eq!(normalize_version("Riot_0.1.0"), "0.1.0");
        assert_eq!(normalize_version("v0.2.1"), "0.2.1");
        assert_eq!(normalize_version("0.1.0"), "0.1.0");
    }

    #[test]
    fn 新版本比当前高才算有更新() {
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("Riot_0.2.0", "0.1.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.1.1"));
    }

    #[test]
    fn 没发布过就当没有更新() {
        let info = from_release(
            "0.1.0",
            &GhRelease {
                tag_name: "Riot_0.1.0".into(),
                html_url: RELEASES_PAGE.into(),
                body: None,
                assets: vec![],
            },
        );
        assert!(!info.newer);
        assert_eq!(info.latest.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn 有更高的tag就算有更新() {
        let info = from_release(
            "0.1.0",
            &GhRelease {
                tag_name: "Riot_0.1.1".into(),
                html_url: "https://github.com/riot-org/Riot/releases/tag/Riot_0.1.1".into(),
                body: Some("修复".into()),
                assets: vec![GhAsset {
                    name: "Riot_0.1.1_aarch64.dmg".into(),
                    browser_download_url: "https://example.test/Riot.dmg".into(),
                }],
            },
        );
        assert!(info.newer);
        assert_eq!(info.latest.as_deref(), Some("0.1.1"));
        assert_eq!(info.notes.as_deref(), Some("修复"));
    }

    #[test]
    fn 能不能应用内安装由调用方给() {
        let rel = GhRelease {
            tag_name: "Riot_0.1.1".into(),
            html_url: RELEASES_PAGE.into(),
            body: None,
            assets: vec![],
        };
        // from_release 自己不知道跑在哪，一律先给 false。
        assert!(!from_release("0.1.0", &rel).can_install);
        let json = serde_json::to_value(UpdateInfo {
            can_install: true,
            ..from_release("0.1.0", &rel)
        })
        .unwrap();
        // 前端按 camelCase 读。
        assert_eq!(json["canInstall"], serde_json::json!(true));
    }

    /// `scripts/updater-manifest.py` 产出的 `latest.json` 必须是 updater 插件
    /// 认的形状，而且键要对得上插件查的那两种：`{os}-{arch}-{installer}`
    /// 和 `{os}-{arch}`。这里用插件自己的类型解一遍 —— 脚本那头改了键名，
    /// 这条不会自己红，但改插件版本、或有人照着这份样例改脚本时它在。
    #[cfg(feature = "desktop")]
    #[test]
    fn 发版清单是_updater_插件认的形状() {
        let manifest = r#"{
          "version": "0.1.25",
          "notes": "",
          "pub_date": "2026-12-05T08:00:00Z",
          "platforms": {
            "darwin-aarch64": {
              "signature": "c2ln",
              "url": "https://github.com/riot-org/Riot/releases/download/Riot_0.1.25/Riot_0.1.25_aarch64.app.tar.gz"
            },
            "darwin-aarch64-app": {
              "signature": "c2ln",
              "url": "https://github.com/riot-org/Riot/releases/download/Riot_0.1.25/Riot_0.1.25_aarch64.app.tar.gz"
            },
            "windows-x86_64": {
              "signature": "c2ln",
              "url": "https://github.com/riot-org/Riot/releases/download/Riot_0.1.25/Riot_0.1.25_x64-setup.exe"
            },
            "windows-x86_64-nsis": {
              "signature": "c2ln",
              "url": "https://github.com/riot-org/Riot/releases/download/Riot_0.1.25/Riot_0.1.25_x64-setup.exe"
            }
          }
        }"#;
        let rel: tauri_plugin_updater::RemoteRelease = serde_json::from_str(manifest).unwrap();
        assert_eq!(rel.version.to_string(), "0.1.25");
        for target in [
            "darwin-aarch64",
            "darwin-aarch64-app",
            "windows-x86_64",
            "windows-x86_64-nsis",
        ] {
            let url = rel.download_url(target).unwrap();
            assert!(url.as_str().contains("/releases/download/Riot_0.1.25/"), "{target}: {url}");
            assert_eq!(rel.signature(target).unwrap(), "c2ln");
        }
        // 没发的平台必须查不到，而不是落到别的平台的包上。
        assert!(rel.download_url("darwin-x86_64").is_err());
    }

    /// `tauri.conf.json` 里的 updater 配置要能被插件解开。
    ///
    /// 插件在应用启动时解这一段，解不开整个应用起不来 —— 而这种错（少个字段、
    /// 地址写成 http、公钥粘坏了）编译期看不出来，得等用户装上新版双击才发现。
    #[cfg(feature = "desktop")]
    #[test]
    fn tauri_conf_里的_updater_配置插件解得开() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;

        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let cfg: tauri_plugin_updater::Config =
            serde_json::from_value(conf["plugins"]["updater"].clone()).unwrap();

        // release 构建里非 https 的地址会被插件拒掉；清单的名字和发版脚本对齐。
        assert!(!cfg.endpoints.is_empty());
        for url in &cfg.endpoints {
            assert_eq!(url.scheme(), "https", "{url}");
            assert!(url.path().ends_with("/releases/latest/download/latest.json"), "{url}");
        }

        // 公钥是 base64 包着的 minisign 公钥文件：一行注释 + 一行
        // base64（2 字节算法标记 "Ed" + 8 字节 key id + 32 字节公钥）。
        let text = String::from_utf8(STANDARD.decode(cfg.pubkey.trim()).unwrap()).unwrap();
        let mut lines = text.lines();
        assert!(lines.next().unwrap().starts_with("untrusted comment:"));
        let key = STANDARD.decode(lines.next().unwrap().trim()).unwrap();
        assert_eq!(key.len(), 42);
        assert_eq!(&key[..2], b"Ed");

        // 更新包只在发版时出（tauri.updater.conf.json）。这个开关进了基础配置的话，
        // 没有签名私钥的机器上 `pnpm tauri build` 会在最后一步失败。
        assert!(conf["bundle"].get("createUpdaterArtifacts").is_none());
        let release: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.updater.conf.json")).unwrap();
        assert_eq!(release["bundle"]["createUpdaterArtifacts"], serde_json::json!(true));
    }
}
