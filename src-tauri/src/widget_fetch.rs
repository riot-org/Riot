//! 回答里组件的 `riot.fetch`（前端 components/Widget.tsx、沙箱页
//! assets/widget-frame.html）：组件自己不能联网（沙箱 CSP 是
//! `connect-src 'none'`），要实时数据就请宿主代取。
//!
//! 组件是模型写的代码，这个口子等于让它能替用户上网，所以收得很紧：
//!
//! - **只许 GET**：取数用，不许提交、不许改东西。
//! - **只许公网 http(s)**：本机和内网地址一律拒绝 —— 不然组件能去碰
//!   用户本机的开发服务、路由器后台。两层：网址字面（IP、localhost）在
//!   [`check_url`]；域名**解析出来**的地址在 [`PublicOnly`] —— `localtest.me`
//!   这类公网域名解析到 127.0.0.1，同意框上只看得到一个正常的域名。
//!   连接时用的就是过滤后的地址，DNS 重绑定也一并挡住。
//!
//!   `[取舍]` 走系统代理时，连接目标由代理去解析，[`PublicOnly`] 不经手。
//!   发请求前自己再解析一次（[`ensure_public_dns`]）兜住静态指向内网的
//!   域名；代理 + 重绑定、代理 + 跳转到内网域名这两条是残余。不关代理：
//!   国内用户访问境外行情接口常常离不开它。
//! - **不带 cookie、不带用户的登录态**：reqwest 默认不存 cookie，请求头里
//!   的 Cookie / Authorization / Host 丢掉 —— 组件拿到的只能是公开数据。
//! - **限时、限大小**：10 秒超时，响应最多 2MB，超了截断并告诉组件。
//!
//! 域名同意、频率限制、组件不可见时暂停都在前端（它知道是哪个组件、
//! 在不在屏幕上）。

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde::Serialize;

/// 响应体最多读多少字节。行情、JSON 接口远小于这个数。
const MAX_BYTES: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
/// 组件不许设的请求头：登录态、改目标主机。
const DROPPED_HEADERS: [&str; 4] = ["cookie", "authorization", "host", "proxy-authorization"];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
// rename_all 只管变体名（ok / failed），字段名要 rename_all_fields 才会变成
// contentType —— 前端按驼峰读。
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", tag = "status")]
pub enum FetchOutcome {
    Ok {
        code: u16,
        content_type: String,
        body: String,
        /// 超过 [`MAX_BYTES`] 截断了。
        truncated: bool,
    },
    Failed {
        reason: String,
    },
    /// 应用的请求跳转到了清单没声明的域名。界面问用户一次（允许就记进清单，
    /// 见 apps::allow_domain），点了允许再重发。
    NeedsDomain {
        host: String,
    },
}

/// 应用的请求能落到哪些域名（见 [`fetch`]）。
pub struct AppHosts<'a> {
    /// 声明了、用户没关掉的：直接跟过去。
    pub allowed: &'a [String],
    /// 声明了的（含被关掉的）。跳到被关掉的照拒 —— 用户亲手关的，不再问。
    pub declared: &'a [String],
}

/// 地址能不能给组件访问。不能的话给出原因。
pub fn check_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw).map_err(|_| format!("不是合法网址：{raw}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("只支持 http / https".into());
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return Err("网址缺主机名".into());
    }
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return Err("不能访问本机或局域网地址".into());
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>()
        && !is_public(ip)
    {
        return Err("不能访问本机或局域网地址".into());
    }
    Ok(url)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // 0/8「本网络」、240/4 保留。
                || a == 0
                || a >= 240
                // 100.64/10：运营商级 NAT，也常见于 Tailscale 这类内网。
                || (a == 100 && (b & 0xc0) == 64)
                // 192.0.0/24 IETF 协议分配。
                || (a == 192 && b == 0 && c == 0))
            // `[约束]` 198.18/15 不能拦。Clash / Surge 的 fake-ip 模式把**每个**
            // 域名都解析到这一段，连过去由代理按域名转到真实目标 —— 拦了它，
            // 开着代理的机器上所有 riot.fetch 都失败。这一段没有真实主机，
            // 放行不打开通往本机或内网的路。
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            // 把 v4 地址装在里面的几种写法：NAT64（64:ff9b::/96）、
            // 已废弃的 IPv4 兼容地址（::a.b.c.d）。按里面那个 v4 判。
            if (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0; 4]) || s[..6] == [0; 6] {
                let o = v6.octets();
                return is_public(IpAddr::from([o[12], o[13], o[14], o[15]]));
            }
            // fc00::/7 唯一本地、fe80::/10 链路本地。
            !((s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// 只把公网地址交给连接的解析器。一个地址都不剩就报错，不连。
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = public_addrs(&host, 0).await?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

async fn public_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
    let all: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    let public: Vec<SocketAddr> = all.iter().copied().filter(|a| is_public(a.ip())).collect();
    if public.is_empty() {
        return Err(if all.is_empty() {
            format!("{host} 解析不到地址").into()
        } else {
            PRIVATE_DNS.into()
        });
    }
    Ok(public)
}

const PRIVATE_DNS: &str = "域名解析到了本机或局域网地址";

/// 发请求前自己解析一次：一个公网地址都没有就拒绝。走代理时连接不经过
/// [`PublicOnly`]，靠这一道（见模块头的取舍）。网址是 IP 字面量的已经由
/// [`check_url`] 判过。
///
/// 判据和 [`PublicOnly`] 一样（有公网地址就行），不是「有一个内网地址就拒」：
/// 代理的 fake-ip 常常 v4、v6 各给一个，v6 那个落在 fc00::/7 —— 按后者判，
/// 开着代理的机器上一样全军覆没。
async fn ensure_public_dns(url: &reqwest::Url) -> Result<(), String> {
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    if host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    public_addrs(host, port).await.map(drop).map_err(|e| e.to_string())
}

/// 全部组件共用一个客户端：轮询的组件每秒一次，不复用连接就是每秒一次
/// TLS 握手。构造失败（TLS 后端起不来）留着错误，每次请求照实报。
static CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .dns_resolver(Arc::new(PublicOnly))
        // 跳转到哪儿都要再过一遍地址检查：公网地址 302 到 127.0.0.1 也算本机。
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("跳转太多")
            } else if check_url(attempt.url().as_str()).is_err() {
                attempt.error("跳转到了本机或局域网地址")
            } else {
                attempt.follow()
            }
        }))
        // 一些行情接口拒绝没有浏览器 UA 的请求。
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Riot-Widget")
        .build()
        .map_err(|e| e.to_string())
});

/// 应用用的客户端：不自动跟跳转，由 [`fetch_inner`] 自己跟 —— 每一跳都要
/// 再对一遍应用声明的域名，而 reqwest 的跳转策略是全局的，拿不到"这次是
/// 哪个应用、它声明了什么"。
static MANUAL_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .dns_resolver(Arc::new(PublicOnly))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Riot-Widget")
        .build()
        .map_err(|e| e.to_string())
});

/// 跳转最多跟几次（两个客户端一致）。
const MAX_REDIRECTS: usize = 5;

/// 代组件取一次。永远返回 `FetchOutcome`（失败也是），组件那边统一按结果处理。
///
/// `app`：给了就是应用发的请求，**每一跳**的主机都要在它的清单里。只查首跳
/// 的话，声明域名上的一个开放跳转就能把请求带到任意公网地址，而确认页上
/// "会访问这些域名"成了假话。跳到没声明的域名不直接报错，回
/// [`FetchOutcome::NeedsDomain`] 让界面问用户一次 —— API 跳到 CDN 是正常用法。
pub async fn fetch(
    raw_url: &str,
    headers: &serde_json::Map<String, serde_json::Value>,
    app: Option<AppHosts<'_>>,
) -> FetchOutcome {
    match fetch_inner(raw_url, headers, app).await {
        Ok(o) => o,
        Err(reason) => FetchOutcome::Failed { reason },
    }
}

fn host_of(url: &reqwest::Url) -> String {
    url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase()
}

fn build_request(
    client: &reqwest::Client,
    url: reqwest::Url,
    headers: &serde_json::Map<String, serde_json::Value>,
) -> reqwest::RequestBuilder {
    let mut req = client.get(url);
    for (k, v) in headers {
        let Some(v) = v.as_str() else { continue };
        if DROPPED_HEADERS.contains(&k.to_ascii_lowercase().as_str()) {
            continue;
        }
        req = req.header(k.as_str(), v);
    }
    req
}

async fn fetch_inner(
    raw_url: &str,
    headers: &serde_json::Map<String, serde_json::Value>,
    app: Option<AppHosts<'_>>,
) -> Result<FetchOutcome, String> {
    let url = check_url(raw_url)?;
    ensure_public_dns(&url).await?;
    let mut res = match app {
        None => {
            let client = CLIENT.as_ref().map_err(Clone::clone)?;
            build_request(client, url, headers)
                .send()
                .await
                .map_err(|e| describe_error(&e))?
        }
        Some(app) => {
            let client = MANUAL_CLIENT.as_ref().map_err(Clone::clone)?;
            let mut url = url;
            let mut hops = 0usize;
            loop {
                let host = host_of(&url);
                if !app.allowed.iter().any(|a| a == &host) {
                    if app.declared.iter().any(|d| d == &host) {
                        return Err(format!("跳转到了 {host}，你在权限页关掉了它"));
                    }
                    return Ok(FetchOutcome::NeedsDomain { host });
                }
                let res = build_request(client, url.clone(), headers)
                    .send()
                    .await
                    .map_err(|e| describe_error(&e))?;
                if !res.status().is_redirection() {
                    break res;
                }
                let Some(next) = res
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|loc| url.join(loc).ok())
                else {
                    // 304 之类没有去处的 3xx：照原样交给应用。
                    break res;
                };
                hops += 1;
                if hops > MAX_REDIRECTS {
                    return Err("跳转被拒绝：跳转太多".into());
                }
                let next = check_url(next.as_str())
                    .map_err(|_| "跳转被拒绝：跳转到了本机或局域网地址".to_owned())?;
                ensure_public_dns(&next).await?;
                url = next;
            }
        }
    };
    let code = res.status().as_u16();
    let content_type = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut bytes: Vec<u8> = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = res.chunk().await.map_err(|e| describe_error(&e))? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            bytes.extend_from_slice(&chunk[..MAX_BYTES - bytes.len()]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(FetchOutcome::Ok {
        code,
        body: decode(&bytes, &content_type),
        content_type,
        truncated,
    })
}

fn describe_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "请求超时".into()
    } else if e.is_redirect() {
        format!("跳转被拒绝：{e}")
    } else {
        // reqwest 的 Display 只有一句"error sending request"，真正的原因
        // （DNS 失败、连接被拒、证书错误）在 source 链里。
        let mut msg = e.to_string();
        let mut src = std::error::Error::source(e);
        while let Some(inner) = src {
            msg.push('：');
            msg.push_str(&inner.to_string());
            src = inner.source();
        }
        msg
    }
}

/// 按 Content-Type 的 charset 解码（新浪行情这类接口是 GBK），没写就当 UTF-8。
fn decode(bytes: &[u8], content_type: &str) -> String {
    let label = content_type
        .split(';')
        .filter_map(|p| p.trim().strip_prefix("charset="))
        .next()
        .map(|s| s.trim_matches('"'));
    let enc = label
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    enc.decode(bytes).0.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 本机和内网地址拒绝() {
        for bad in [
            "http://localhost:3000/x",
            "http://api.localhost/",
            "http://127.0.0.1/",
            "http://10.0.0.8/",
            "http://192.168.1.1/admin",
            "http://172.16.3.4/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.1.2/",
            "http://[::1]:8080/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0/",
            "http://printer.local/",
            "http://224.0.0.1/",
            "http://240.0.0.1/",
            "http://[64:ff9b::7f00:1]/",
            "http://[::127.0.0.1]/",
            "http://[ff02::1]/",
            "http://2130706433/",
            "file:///etc/passwd",
            "ftp://example.com/",
            "not a url",
        ] {
            assert!(check_url(bad).is_err(), "{bad} 应当被拒");
        }
    }

    #[test]
    fn 公网地址放行() {
        for ok in [
            "https://push2his.eastmoney.com/api/qt/stock/kline/get?secid=1.600519",
            "http://hq.sinajs.cn/list=sh600519",
            "https://8.8.8.8/",
            // 代理 fake-ip 段：开着 Clash / Surge 时每个域名都解析到这里。
            "http://198.18.0.5/",
            "https://[2606:4700:4700::1111]/",
        ] {
            assert!(check_url(ok).is_ok(), "{ok} 应当放行");
        }
    }

    /// 域名本身看着正常、解析出来是本机：字面检查放过，解析这一道要拦住。
    /// 拿 `localhost` 当探针（离线也能解析），绕开 check_url 直接测这一层。
    #[tokio::test]
    async fn 解析到内网的域名拒绝() {
        let err = public_addrs("localhost", 80).await.expect_err("该拒");
        assert_eq!(err.to_string(), PRIVATE_DNS);
        let url = reqwest::Url::parse("http://localhost/").expect("网址");
        assert_eq!(ensure_public_dns(&url).await, Err(PRIVATE_DNS.to_owned()));
        let ip = reqwest::Url::parse("https://8.8.8.8/").expect("网址");
        assert_eq!(ensure_public_dns(&ip).await, Ok(()), "IP 字面量不解析");
    }

    #[test]
    fn 字段名是驼峰() {
        let o = FetchOutcome::Ok { code: 200, content_type: "a".into(), body: String::new(), truncated: false };
        let v = serde_json::to_value(o).expect("序列化");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["contentType"], "a");
    }

    #[test]
    fn 按_charset_解码() {
        let (gbk, _, _) = encoding_rs::GBK.encode("贵州茅台");
        assert_eq!(decode(&gbk, "application/javascript; charset=GBK"), "贵州茅台");
        assert_eq!(decode("价格".as_bytes(), "application/json"), "价格");
        assert_eq!(decode("价格".as_bytes(), "text/plain; charset=\"utf-8\""), "价格");
    }
}
