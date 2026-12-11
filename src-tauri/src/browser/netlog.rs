//! 把累积的 `Network.*` CDP 事件整形成给模型看的文本。
//!
//! 纯函数:输入是 [`super::taps`] 攒下的事件数组，输出是文本。抓包、看细节、
//! 安全审计都在这里，好单独测 —— 而"开 Network.enable、取响应体"这些要跟
//! 浏览器打交道的活留在 [`super::access`]。
//!
//! # 事件形状
//!
//! - `Network.requestWillBeSent`：`params.requestId`、`params.request.{url,method,headers}`
//! - `Network.responseReceived`：`params.requestId`、`params.response.{url,status,headers,mimeType}`
//! - `Network.loadingFinished`：`params.requestId`、`params.encodedDataLength`

use std::collections::HashMap;

use serde_json::Value;

/// list 一次最多列多少条。太多会把上下文冲垮，而模型要的通常是"最近发生
/// 了哪些请求"。
const MAX_LIST: usize = 200;

/// 响应体在 detail 里最多显示多少字。
pub const MAX_BODY: usize = 4000;

/// 一条请求从事件里攒起来的样子。
#[derive(Default)]
struct Req {
    method: String,
    url: String,
    status: Option<i64>,
    mime: String,
    size: Option<f64>,
}

/// 把事件按 requestId 归拢成请求表，保留首次出现的顺序。
fn assemble(events: &[Value]) -> Vec<(String, Req)> {
    let mut map: HashMap<String, Req> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for e in events {
        let id = e["params"]["requestId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            continue;
        }
        let method = e["method"].as_str().unwrap_or_default();
        let entry = map.entry(id.clone()).or_insert_with(|| {
            order.push(id.clone());
            Req::default()
        });
        match method {
            "Network.requestWillBeSent" => {
                let req = &e["params"]["request"];
                if entry.url.is_empty() {
                    entry.url = req["url"].as_str().unwrap_or_default().to_owned();
                }
                if entry.method.is_empty() {
                    entry.method = req["method"].as_str().unwrap_or("GET").to_owned();
                }
            }
            "Network.responseReceived" => {
                let resp = &e["params"]["response"];
                entry.status = resp["status"].as_i64();
                entry.mime = resp["mimeType"].as_str().unwrap_or_default().to_owned();
                if entry.url.is_empty() {
                    entry.url = resp["url"].as_str().unwrap_or_default().to_owned();
                }
            }
            "Network.loadingFinished" => {
                entry.size = e["params"]["encodedDataLength"].as_f64();
            }
            _ => {}
        }
    }

    order
        .into_iter()
        .filter_map(|id| map.remove(&id).map(|r| (id, r)))
        .collect()
}

/// 列出抓到的请求。`filter` 是 URL 子串（大小写不敏感）。
pub fn list(events: &[Value], filter: Option<&str>) -> String {
    let reqs = assemble(events);
    if reqs.is_empty() {
        return "还没抓到网络请求。先调一次这个工具开着累积，再刷新或操作页面。".to_owned();
    }
    let needle = filter.map(str::to_ascii_lowercase);
    let mut shown = 0;
    let mut out = String::new();
    for (id, r) in &reqs {
        if let Some(n) = &needle
            && !r.url.to_ascii_lowercase().contains(n.as_str())
        {
            continue;
        }
        if shown >= MAX_LIST {
            out.push_str("…（更多请求已略去，用 filter 缩小范围）\n");
            break;
        }
        let status = r.status.map_or_else(|| "…".to_owned(), |s| s.to_string());
        let size = r
            .size
            .map_or_else(String::new, |b| format!(" {}B", b as i64));
        let mime = if r.mime.is_empty() {
            String::new()
        } else {
            format!(" {}", r.mime)
        };
        out.push_str(&format!(
            "#{id} {} {} {status}{mime}{size}\n",
            r.method, r.url
        ));
        shown += 1;
    }
    if out.is_empty() {
        return format!("抓到 {} 条请求，但没有匹配 filter 的。", reqs.len());
    }
    out
}

/// 取某条请求的请求头/响应头（从事件里）。响应体由调用方另取后拼进来。
/// 返回 `None` 表示这个 id 没抓到。
pub fn detail_headers(events: &[Value], request_id: &str) -> Option<String> {
    let mut req_line = String::new();
    let mut req_headers = String::new();
    let mut resp_line = String::new();
    let mut resp_headers = String::new();

    for e in events {
        if e["params"]["requestId"].as_str() != Some(request_id) {
            continue;
        }
        match e["method"].as_str().unwrap_or_default() {
            "Network.requestWillBeSent" => {
                let req = &e["params"]["request"];
                req_line = format!(
                    "{} {}",
                    req["method"].as_str().unwrap_or("GET"),
                    req["url"].as_str().unwrap_or_default()
                );
                req_headers = fmt_headers(&req["headers"]);
            }
            "Network.responseReceived" => {
                let resp = &e["params"]["response"];
                resp_line = format!(
                    "{} {}",
                    resp["status"].as_i64().unwrap_or(0),
                    resp["statusText"].as_str().unwrap_or("")
                );
                resp_headers = fmt_headers(&resp["headers"]);
            }
            _ => {}
        }
    }

    if req_line.is_empty() && resp_line.is_empty() {
        return None;
    }
    let mut out = String::new();
    out.push_str(&format!("请求: {req_line}\n{req_headers}\n"));
    out.push_str(&format!("响应: {resp_line}\n{resp_headers}"));
    Some(out)
}

/// 某条请求的一个请求头（`side == "request"`）或响应头的原值，连同请求的 URL。
/// 头名不分大小写。没抓到这条请求、或没有这个头时返回 `None`。
///
/// 给取值用：值进保险箱，不经过 [`detail_headers`] 那种给人看的整形文本。
pub fn header_of(
    events: &[Value],
    request_id: &str,
    side: &str,
    header: &str,
) -> Option<(String, String)> {
    let want = header.to_ascii_lowercase();
    let mut url = String::new();
    let mut found = None;
    for e in events {
        if e["params"]["requestId"].as_str() != Some(request_id) {
            continue;
        }
        let (headers, this_url) = match (e["method"].as_str().unwrap_or_default(), side) {
            ("Network.requestWillBeSent", _) => {
                let req = &e["params"]["request"];
                (&req["headers"], req["url"].as_str())
            }
            ("Network.responseReceived", _) => {
                let resp = &e["params"]["response"];
                (&resp["headers"], resp["url"].as_str())
            }
            _ => continue,
        };
        if url.is_empty()
            && let Some(u) = this_url
        {
            url = u.to_owned();
        }
        let is_side = matches!(
            (e["method"].as_str().unwrap_or_default(), side),
            ("Network.requestWillBeSent", "request") | ("Network.responseReceived", "response")
        );
        if !is_side {
            continue;
        }
        if let Some(obj) = headers.as_object()
            && let Some((_, v)) = obj.iter().find(|(k, _)| k.to_ascii_lowercase() == want)
        {
            found = v.as_str().map(ToOwned::to_owned);
        }
    }
    found.map(|v| (v, url))
}

/// CDP 的 headers 是一个 `{name: value}` 对象。排序输出，稳定好读。
fn fmt_headers(headers: &Value) -> String {
    let Some(obj) = headers.as_object() else {
        return String::new();
    };
    let mut lines: Vec<String> = obj
        .iter()
        .map(|(k, v)| format!("  {k}: {}", v.as_str().unwrap_or_default()))
        .collect();
    lines.sort();
    lines.join("\n")
}

/// 把累积的 `Network.*` 事件导成 HAR 1.2（JSON 文本）。
///
/// `[取舍]` 不含响应体。响应体要逐条 `Network.getResponseBody` 现取，几十条
/// 请求就是几十次往返，而 HAR 的主要用途（时序、头、状态、大小分析）不依赖
/// 它。需要某条的响应体时用 `network` 的 detail 单看。
///
/// 时间戳来自 `requestWillBeSent` 的 `wallTime`（epoch 秒）。`timings` 一律给
/// -1（HAR 允许的"未知"），`time` 尽量用响应的 `receiveHeadersEnd`。
pub fn har(events: &[Value]) -> String {
    #[derive(Default)]
    struct E {
        method: String,
        url: String,
        req_headers: Value,
        wall_time: Option<f64>,
        status: Option<i64>,
        status_text: String,
        resp_headers: Value,
        mime: String,
        size: Option<f64>,
        time_ms: Option<f64>,
    }

    let mut map: HashMap<String, E> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for e in events {
        let id = e["params"]["requestId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            continue;
        }
        let entry = map.entry(id.clone()).or_insert_with(|| {
            order.push(id.clone());
            E::default()
        });
        match e["method"].as_str().unwrap_or_default() {
            "Network.requestWillBeSent" => {
                let req = &e["params"]["request"];
                if entry.url.is_empty() {
                    entry.url = req["url"].as_str().unwrap_or_default().to_owned();
                }
                if entry.method.is_empty() {
                    entry.method = req["method"].as_str().unwrap_or("GET").to_owned();
                }
                if entry.req_headers.is_null() {
                    entry.req_headers = req["headers"].clone();
                }
                if entry.wall_time.is_none() {
                    entry.wall_time = e["params"]["wallTime"].as_f64();
                }
            }
            "Network.responseReceived" => {
                let resp = &e["params"]["response"];
                entry.status = resp["status"].as_i64();
                entry.status_text = resp["statusText"].as_str().unwrap_or_default().to_owned();
                entry.resp_headers = resp["headers"].clone();
                entry.mime = resp["mimeType"].as_str().unwrap_or_default().to_owned();
                if entry.url.is_empty() {
                    entry.url = resp["url"].as_str().unwrap_or_default().to_owned();
                }
                if let Some(t) = resp["timing"]["receiveHeadersEnd"].as_f64() {
                    entry.time_ms = Some(t);
                }
            }
            "Network.loadingFinished" => {
                entry.size = e["params"]["encodedDataLength"].as_f64();
            }
            _ => {}
        }
    }

    let entries: Vec<Value> = order
        .iter()
        .filter_map(|id| map.get(id))
        .map(|e| {
            serde_json::json!({
                "startedDateTime": e.wall_time.map_or_else(
                    || "1970-01-01T00:00:00.000Z".to_owned(),
                    iso8601_utc,
                ),
                "time": e.time_ms.unwrap_or(-1.0),
                "request": {
                    "method": e.method,
                    "url": e.url,
                    "httpVersion": "HTTP/1.1",
                    "headers": har_headers(&e.req_headers),
                    "queryString": [],
                    "cookies": [],
                    "headersSize": -1,
                    "bodySize": -1,
                },
                "response": {
                    "status": e.status.unwrap_or(0),
                    "statusText": e.status_text,
                    "httpVersion": "HTTP/1.1",
                    "headers": har_headers(&e.resp_headers),
                    "cookies": [],
                    "content": { "size": e.size.unwrap_or(0.0), "mimeType": e.mime },
                    "redirectURL": "",
                    "headersSize": -1,
                    "bodySize": e.size.unwrap_or(-1.0),
                },
                "cache": {},
                "timings": { "send": -1, "wait": -1, "receive": -1 },
            })
        })
        .collect();

    let doc = serde_json::json!({
        "log": {
            "version": "1.2",
            "creator": { "name": "Riot", "version": env!("CARGO_PKG_VERSION") },
            "entries": entries,
        }
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_owned())
}

/// CDP 的 `{name: value}` 头对象 → HAR 的 `[{name, value}]` 数组。
fn har_headers(headers: &Value) -> Vec<Value> {
    headers
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| serde_json::json!({ "name": k, "value": v.as_str().unwrap_or_default() }))
                .collect()
        })
        .unwrap_or_default()
}

/// epoch 秒（UTC）→ ISO8601（`YYYY-MM-DDTHH:MM:SS.mmmZ`）。
///
/// 自己算而不是拉个日期库:整个 host 没有 chrono/jiff，为一个时间戳引一个
/// 依赖不值当。用的是 Howard Hinnant 的 civil-from-days（对格里高利历精确）。
fn iso8601_utc(epoch_secs: f64) -> String {
    let total = epoch_secs.floor() as i64;
    let millis = ((epoch_secs - total as f64) * 1000.0)
        .round()
        .clamp(0.0, 999.0) as i64;
    let days = total.div_euclid(86400);
    let rem = total.rem_euclid(86400);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // days 从 1970-01-01 起算，换算成年月日。
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

/// 安全审计:找主文档的响应头，检查该有而没有的安全头、以及明显的弱配置。
///
/// `page_url` 用来认出哪条是主文档（导航到的那个地址）。
pub fn audit(events: &[Value], page_url: &str) -> String {
    // 主文档:type=Document 的响应，退而求其次用 URL 匹配。
    let doc = events.iter().find(|e| {
        e["method"].as_str() == Some("Network.responseReceived")
            && (e["params"]["type"].as_str() == Some("Document")
                || e["params"]["response"]["url"].as_str() == Some(page_url))
    });
    let Some(doc) = doc else {
        return "还没抓到主文档的响应。先开着抓包再刷新页面，然后再审计。".to_owned();
    };

    let headers = &doc["params"]["response"]["headers"];
    // 头名大小写不敏感，统一小写来查。
    let lower: HashMap<String, String> = headers
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| {
                    (
                        k.to_ascii_lowercase(),
                        v.as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let has = |k: &str| lower.contains_key(k);
    let get = |k: &str| lower.get(k).cloned().unwrap_or_default();

    let mut findings: Vec<String> = Vec::new();

    if !has("content-security-policy") {
        findings.push("缺少 Content-Security-Policy:没有 CSP，XSS 少了一道纵深防线。".into());
    }
    if !has("strict-transport-security") {
        findings.push("缺少 Strict-Transport-Security (HSTS):可能被降级到 HTTP 中间人。".into());
    }
    if !has("x-frame-options") && !get("content-security-policy").contains("frame-ancestors") {
        findings
            .push("缺少 X-Frame-Options / frame-ancestors:可能被点击劫持（iframe 套壳）。".into());
    }
    if !has("x-content-type-options") {
        findings.push("缺少 X-Content-Type-Options: nosniff:浏览器可能按内容猜类型。".into());
    }
    if !has("referrer-policy") {
        findings.push("缺少 Referrer-Policy:跳转外链时可能泄露完整来源 URL。".into());
    }
    let acao = get("access-control-allow-origin");
    if acao == "*" {
        let creds = get("access-control-allow-credentials");
        if creds.eq_ignore_ascii_case("true") {
            findings.push(
                "CORS 高危:Access-Control-Allow-Origin: * 同时 Allow-Credentials: true——\
                 规范上不该同时出现，多半是配置错误，可能导致带凭证的跨源读取。"
                    .into(),
            );
        } else {
            findings.push("CORS 宽松:Access-Control-Allow-Origin: *（任意源可读响应）。".into());
        }
    }

    if findings.is_empty() {
        return "主文档响应头的安全配置没发现明显问题。".to_owned();
    }
    let mut out = String::from("响应头安全审计发现:\n");
    for (i, f) in findings.iter().enumerate() {
        out.push_str(&format!("{}. {f}\n", i + 1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sent(id: &str, method: &str, url: &str) -> Value {
        json!({
            "method": "Network.requestWillBeSent",
            "params": { "requestId": id, "request": { "url": url, "method": method, "headers": { "Accept": "*/*" } } }
        })
    }
    fn recv(id: &str, status: i64, mime: &str, url: &str, headers: Value) -> Value {
        json!({
            "method": "Network.responseReceived",
            "params": { "requestId": id, "type": "Document",
                "response": { "url": url, "status": status, "statusText": "OK", "mimeType": mime, "headers": headers } }
        })
    }

    #[test]
    fn list_按请求归拢并显示状态() {
        let events = vec![
            sent("1", "GET", "https://x.test/"),
            recv("1", 200, "text/html", "https://x.test/", json!({})),
            sent("2", "POST", "https://x.test/api/login"),
            recv(
                "2",
                401,
                "application/json",
                "https://x.test/api/login",
                json!({}),
            ),
        ];
        let out = list(&events, None);
        assert!(out.contains("#1 GET https://x.test/ 200"), "{out}");
        assert!(
            out.contains("#2 POST https://x.test/api/login 401"),
            "{out}"
        );
    }

    #[test]
    fn list_按_url_子串过滤() {
        let events = vec![
            sent("1", "GET", "https://x.test/style.css"),
            sent("2", "POST", "https://x.test/api/login"),
        ];
        let out = list(&events, Some("api"));
        assert!(out.contains("/api/login"), "{out}");
        assert!(!out.contains("style.css"), "过滤该排除掉不匹配的：{out}");
    }

    #[test]
    fn detail_给出请求和响应头() {
        let events = vec![
            sent("7", "GET", "https://x.test/"),
            recv(
                "7",
                200,
                "text/html",
                "https://x.test/",
                json!({ "Server": "nginx" }),
            ),
        ];
        let d = detail_headers(&events, "7").expect("有这条");
        assert!(d.contains("GET https://x.test/"), "{d}");
        assert!(d.contains("Server: nginx"), "{d}");
        assert!(
            detail_headers(&events, "999").is_none(),
            "没有的 id 返回 None"
        );
    }

    #[test]
    fn audit_挑出缺失的安全头() {
        // 一个啥安全头都没有的响应，应当把几条主要的都点出来。
        let events = vec![recv("1", 200, "text/html", "https://x.test/", json!({}))];
        let out = audit(&events, "https://x.test/");
        assert!(out.contains("Content-Security-Policy"), "{out}");
        assert!(out.contains("HSTS"), "{out}");
        assert!(out.contains("X-Frame-Options"), "{out}");
    }

    #[test]
    fn audit_识别_cors_高危组合() {
        let headers = json!({
            "Access-Control-Allow-Origin": "*",
            "Access-Control-Allow-Credentials": "true",
        });
        let events = vec![recv("1", 200, "text/html", "https://x.test/", headers)];
        let out = audit(&events, "https://x.test/");
        assert!(
            out.contains("CORS 高危"),
            "带凭证的通配 CORS 要标高危：{out}"
        );
    }

    fn finished(id: &str, bytes: i64) -> Value {
        json!({ "method": "Network.loadingFinished", "params": { "requestId": id, "encodedDataLength": bytes } })
    }

    #[test]
    fn har_导出成合法的_har_结构() {
        let events = vec![
            sent("1", "GET", "https://x.test/"),
            recv(
                "1",
                200,
                "text/html",
                "https://x.test/",
                json!({ "Server": "nginx" }),
            ),
            finished("1", 1234),
        ];
        let out = har(&events);
        let v: Value = serde_json::from_str(&out).expect("HAR 必须是合法 JSON");
        assert_eq!(v["log"]["version"], "1.2");
        let entries = v["log"]["entries"].as_array().expect("有 entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["request"]["method"], "GET");
        assert_eq!(entries[0]["request"]["url"], "https://x.test/");
        assert_eq!(entries[0]["response"]["status"], 200);
        assert_eq!(entries[0]["response"]["content"]["size"], 1234.0);
        // CDP 的 {name:value} 头对象要转成 HAR 的 [{name,value}]。
        let rh = entries[0]["response"]["headers"]
            .as_array()
            .expect("头是数组");
        assert!(
            rh.iter()
                .any(|h| h["name"] == "Server" && h["value"] == "nginx"),
            "响应头要带过来：{rh:?}"
        );
    }

    #[test]
    fn iso8601_按已知时间点换算() {
        // 2021-01-01T00:00:00Z 的 epoch 是 1609459200。算错年月日这里会红。
        assert_eq!(iso8601_utc(1_609_459_200.0), "2021-01-01T00:00:00.000Z");
        // 带毫秒。
        assert_eq!(iso8601_utc(1_609_459_200.5), "2021-01-01T00:00:00.500Z");
    }

    #[test]
    fn audit_配置齐全时不误报() {
        let headers = json!({
            "Content-Security-Policy": "default-src 'self'; frame-ancestors 'none'",
            "Strict-Transport-Security": "max-age=63072000",
            "X-Frame-Options": "DENY",
            "X-Content-Type-Options": "nosniff",
            "Referrer-Policy": "no-referrer",
        });
        let events = vec![recv("1", 200, "text/html", "https://x.test/", headers)];
        let out = audit(&events, "https://x.test/");
        assert!(out.contains("没发现明显问题"), "{out}");
    }

    /// 取值用的原始头：按请求 / 响应分开找，头名不分大小写，连同请求 URL。
    #[test]
    fn 取请求头和响应头的原值() {
        let events = vec![
            json!({ "method": "Network.requestWillBeSent", "params": { "requestId": "7",
                "request": { "method": "GET", "url": "https://api.test/me",
                             "headers": { "Authorization": "Bearer tok-1" } } } }),
            json!({ "method": "Network.responseReceived", "params": { "requestId": "7",
                "response": { "url": "https://api.test/me", "status": 200,
                              "headers": { "set-cookie": "sid=abc; HttpOnly" } } } }),
        ];
        assert_eq!(
            header_of(&events, "7", "request", "authorization"),
            Some(("Bearer tok-1".to_owned(), "https://api.test/me".to_owned()))
        );
        assert_eq!(
            header_of(&events, "7", "response", "Set-Cookie").map(|(v, _)| v),
            Some("sid=abc; HttpOnly".to_owned())
        );
        assert_eq!(header_of(&events, "7", "response", "authorization"), None, "不跨边找");
        assert_eq!(header_of(&events, "8", "request", "authorization"), None);
    }
}
