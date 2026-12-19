//! 模型端点的装配与探测：配置 → Provider 实例，以及设置页的
//! 「拉模型清单」「测试连接」。
//!
//! 从 session.rs 拆出来的独立职责。这里的函数全是**配置期**操作：
//! 不碰会话状态，不进主循环 —— 会话运行时只在装配阶段调一次
//! [`provider_for`]。
//!
//! 命名成 `models` 而不是 `providers`，是为了和外部 crate
//! `riot_providers` 在搜索时区分开：这里管的是"用户配置里的模型
//! 条目"，那边是各协议的流式实现。

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use riot_protocol::id::MessageId;
use riot_protocol::message::{Message, MessageMeta, UserContent};
use riot_protocol::provider::{CacheTtl, Provider};
use riot_protocol::text::UiError;
use riot_protocol::ui_error;
use riot_providers::{
    AnthropicConfig, AnthropicProvider, OpenAiConfig, OpenAiProvider, ReqwestTransport,
};

use crate::config::ResolvedModel;

/// 建不起 Provider 的原因。
///
/// 两个读者：会话把它变成 [`UiError`] 发给前端；宿主的「测试连接」把
/// `Display` 当技术细节带回去（英文）。
#[derive(Debug, thiserror::Error)]
pub enum ProviderSetupError {
    /// 宿主没解析出密钥（环境变量 / auth.json 都没有）。
    #[error("API key is missing for this provider")]
    MissingKey,
    /// HTTP 客户端建不起来（TLS 后端初始化失败之类，极少见）。
    #[error("failed to build HTTP client: {0}")]
    Http(String),
}

impl From<ProviderSetupError> for UiError {
    fn from(e: ProviderSetupError) -> Self {
        match e {
            ProviderSetupError::MissingKey => ui_error!("kernel.provider.missingKey"),
            ProviderSetupError::Http(detail) => ui_error!("kernel.provider.httpClient"; detail),
        }
    }
}

/// 按配置构建 provider。会话和"测试连接"共用 —— 两处各写一遍的话，
/// 测试通过而正式请求失败（或反过来）这种事迟早发生。
///
/// `session_id` 用来展开 `extra_headers` 里的 `${session_id}`。设置页的探测
/// 传 [`crate::config::PROBE_SESSION_ID`]；会话内的调用（子 agent 便宜档、
/// 视觉转述、网页摘要）必须传真实会话 ID —— 网关按这个头分会话、限流、
/// 计费，全传占位符等于把所有会话揉成一个。做成参数而不是在这里写死，
/// 就是不让"探测用的占位符"悄悄流进正式请求。
pub fn provider_for(model: &ResolvedModel, session_id: &str) -> Result<Arc<dyn Provider>, String> {
    let endpoint = model.to_endpoint(session_id).map_err(|e| e.to_string())?;
    provider_from_endpoint(&endpoint).map_err(|e| e.to_string())
}

/// 从一个解析好的端点(含明文 key)建 Provider。
///
/// 这是建 Provider 的核心入口。阶段 B 拆进程后内核走这条:宿主把
/// [`riot_protocol::ModelEndpoint`] 随 RPC 传进来,内核不碰 auth.json。
/// 内嵌期的 [`provider_for`] 也经它 —— 只是多一步从 `ResolvedModel` 把 key
/// 解析出来。两处共用一份建构逻辑,避免"内嵌能连、RPC 连不上"这类分叉。
pub fn provider_from_endpoint(
    model: &riot_protocol::ModelEndpoint,
) -> Result<Arc<dyn Provider>, ProviderSetupError> {
    let key = model.api_key.clone();
    // 空 key = 宿主没解析出密钥(环境变量 / auth.json 都没有)。在这里立即
    // 失败,不建 provider、不发请求 —— 和拆进程前 provider_for 缺 key 的行为
    // 一致(那时靠 ResolvedModel::api_key() 报 MissingKey)。
    if key.trim().is_empty() {
        return Err(ProviderSetupError::MissingKey);
    }
    let transport =
        Arc::new(ReqwestTransport::new().map_err(|e| ProviderSetupError::Http(e.to_string()))?);
    let clock = Arc::new(riot_providers::watchdog::TokioClock);

    let sampling = riot_providers::SamplingParams {
        temperature: model.sampling.temperature,
        top_p: model.sampling.top_p,
        top_k: model.sampling.top_k,
    };
    let provider_sections = crate::adapt::profile_for(model).provider_sections;

    if model.is_anthropic() {
        return Ok(Arc::new(AnthropicProvider::new(
            transport,
            clock,
            provider_sections,
            AnthropicConfig {
                base_url: model.base_url.clone(),
                api_path: model.api_path.clone(),
                api_key: key,
                fallback_model: model.fallback_model.clone(),
                sampling,
                extra_headers: model
                    .extra_headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                ..Default::default()
            },
        )));
    }

    Ok(Arc::new(OpenAiProvider::new(
        transport,
        clock,
        provider_sections,
        OpenAiConfig {
            base_url: model.base_url.clone(),
            api_path: model.api_path.clone(),
            openai_api: model.openai_api,
            api_key: key,
            fallback_model: model.fallback_model.clone(),
            sampling,
            extra_headers: model
                .extra_headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            replay_reasoning: riot_providers::is_deepseek_model(&model.model),
            ..Default::default()
        },
    )))
}

/// 主 agent 可能要等后台任务时，把请求的缓存时长偏好调成一小时（见
/// [`CacheTtl::Extended`]）。
///
/// 多任务模式下主 agent 委派完就收尾、等通知叫醒；子 agent 一般要跑好几
/// 分钟，默认 5 分钟的缓存等不到它回来，被叫醒那一轮要把整段历史重写一遍。
/// 只包主循环的 provider：子 agent、压缩总结的请求之间没有这种空档，照旧
/// 用默认 —— 1 小时的写入价是 2 倍，没有空档时纯属多花。
///
/// 后台任务数每次请求现查：任务在轮中启动，委派之后那一次请求（模型写
/// "已派出、等通知"的那句）正是被叫醒时要读的缓存。
pub(crate) struct WaitAwareCache {
    pub inner: Arc<dyn Provider>,
    /// 本轮开始时是不是多任务模式（宿主每轮现设）。
    pub multitask: bool,
    pub tasks: Arc<crate::tasks::BackgroundTasks>,
}

impl Provider for WaitAwareCache {
    fn stream(
        &self,
        mut req: riot_protocol::provider::ProviderRequest,
        cancel: CancellationToken,
    ) -> riot_protocol::provider::ProviderStream {
        if self.multitask || self.tasks.running_count() > 0 {
            req.cache_ttl = CacheTtl::Extended;
        }
        self.inner.stream(req, cancel)
    }

    fn count_tokens(&self, messages: &[Message]) -> u32 {
        self.inner.count_tokens(messages)
    }

    fn estimate_tokens_of(&self, messages: &[Message]) -> u32 {
        self.inner.estimate_tokens_of(messages)
    }
}

/// 拉取服务方的可用模型列表（`GET /v1/models`，两个协议的响应
/// 恰好都是 `{"data":[{"id":...}]}`）。
///
/// 独立于 Provider trait：列模型是配置期操作，不该走流式管线。
///
/// `p` 是不带模型的端点（`model` 为空）：宿主已经把密钥解析好、请求头模板
/// 展开好了（见 `ProviderConfig::probe_endpoint`）。
pub async fn list_models(p: &riot_protocol::ModelEndpoint) -> Result<Vec<String>, String> {
    if p.api_key.trim().is_empty() {
        return Err(ProviderSetupError::MissingKey.to_string());
    }
    let key = p.api_key.clone();
    let client = reqwest::Client::new();

    let mut ids: Vec<String> = Vec::new();
    let mut first_error: Option<String> = None;

    for url in model_list_urls(&p.base_url, &p.api_path) {
        let req = match p.protocol {
            riot_protocol::ApiProtocol::Openai => client.get(&url).bearer_auth(key.clone()),
            riot_protocol::ApiProtocol::Anthropic => client
                .get(&url)
                .header("x-api-key", key.clone())
                .header("anthropic-version", "2023-06-01"),
        };
        let req = apply_extra_headers(req, &p.extra_headers);
        match fetch_models(req).await {
            Ok(found) => ids.extend(found),
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }

    if ids.is_empty() {
        // 一个都没问到才算失败。报第一条错 —— 它来自最规范的那个路径，
        // 而后面那个只是补充。
        return Err(first_error.unwrap_or_else(|| "the provider returned no models".to_owned()));
    }

    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// 模型清单可能在哪几个地址上。
///
/// `[约束]` 要问不止一个路径。各家的"清单"和"对话"不一定在同一层:智谱的
/// `/api/paas/v4/models` 只列 8 个模型，而 `/api/paas/v4/v1/models` 列 14 个
/// （视觉模型全在后者里），两个都通 —— 而对话**必须**走不带 `/v1` 的那个，
/// 带上就 404。
///
/// 只问一个的后果是"能用的模型在列表里看不见":用户在设置里找不到
/// `glm-4.6v`，而它明明能对话。实测过这两个路径的返回。
///
/// `[取舍]` 合并两份清单，代价是可能列出对话端点不认的模型。那个由模型弹窗
/// 里的「测试模型」兜底 —— 一次点击就能确认，比"看不见"好排查得多。
fn model_list_urls(base: &str, api_path: &str) -> Vec<String> {
    let root = base.trim().trim_end_matches('/');
    let mut urls = Vec::new();

    // 用户配了对话路径的话，清单大概率和它同一层:把接口那一段换成 models。
    // `/v1/chat/completions` → `/v1/models`。
    //
    // `[约束]` 要按**已知的接口尾巴**剥，不能只剥最后一段。OpenAI 的尾巴是
    // 两段（`chat/completions`），只剥一段会拼出 `/v1/chat/models`。
    if let Some(prefix) = strip_endpoint_tail(api_path)
        && !prefix.is_empty()
    {
        urls.push(format!("{root}/{prefix}/models"));
    }

    urls.push(riot_providers::endpoint::api_url(base, "v1", "models"));
    // 再试一次在同一个根上多接一层 `v1`（智谱那种把 OpenAI 兼容清单挂在
    // `<根>/v1/models` 的布局）。
    urls.push(format!("{root}/v1/models"));

    urls.dedup();
    // 去重要按值，不只是相邻 —— 上面三条在常见配置下会两两相同。
    let mut seen = std::collections::HashSet::new();
    urls.retain(|u| seen.insert(u.clone()));
    urls
}

/// 把对话路径末尾那个接口名剥掉，留下它所在的那一层。
///
/// 认得出的尾巴优先（两个协议各一个）；都不匹配时退回"去掉最后一段"，
/// 那对自定义网关是个合理的猜测。
fn strip_endpoint_tail(api_path: &str) -> Option<&str> {
    let p = api_path
        .trim()
        .trim_start_matches('/')
        .trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    for tail in ["chat/completions", "messages", "completions", "responses"] {
        if let Some(rest) = p.strip_suffix(tail) {
            return Some(rest.trim_end_matches('/'));
        }
    }
    p.rsplit_once('/').map(|(head, _)| head)
}

/// 把服务方配置的额外头（含默认 User-Agent）接到清单请求上。
///
/// 和对话请求同一套合并规则：认证头不能被覆盖，没配 User-Agent 就带
/// `Riot/{version}`。模板用探测会话 ID 展开 —— 拉清单没有真实对话。
fn apply_extra_headers(
    mut req: reqwest::RequestBuilder,
    extra: &std::collections::BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    // 模板已经在宿主展开过（端点里的就是最终值）。
    let merged = riot_providers::headers::merge_headers(
        Vec::new(),
        &extra.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>(),
    );
    for (k, v) in merged {
        req = req.header(k, v);
    }
    req
}

/// 发一次清单请求。
async fn fetch_models(req: reqwest::RequestBuilder) -> Result<Vec<String>, String> {
    // 等外部服务，真实时钟
    #[allow(clippy::disallowed_methods)]
    let resp = req
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;

    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("failed to read response: {e}"))?;
    if !status.is_success() {
        // 错误体里常有有用的说明（key 无效、路径不对），截断后带给用户
        let hint: String = body.chars().take(200).collect();
        return Err(format!("HTTP {status}: {hint}"));
    }

    #[derive(serde::Deserialize)]
    struct ModelEntry {
        id: String,
    }
    #[derive(serde::Deserialize)]
    struct ModelList {
        data: Vec<ModelEntry>,
    }

    let list: ModelList =
        serde_json::from_str(&body).map_err(|e| format!("response is not a model list: {e}"))?;
    Ok(list.data.into_iter().map(|m| m.id).collect())
}

/// 用当前配置发一个最小请求，验证 base URL、key、模型名这条链路通不通。
///
/// 这是设置页"测试连接"按钮的后端。没有它的话，配置错误的表现是
/// "发消息后转圈很久然后报一长串"—— 用户分不清是网络、key 还是模型名的锅。
///
/// 两边都是**技术细节**，不带界面文案：`Ok` 是 `模型 @ 地址`，`Err` 是
/// 英文原因。"连接正常 / 测试失败"那句话由宿主按词典键说（它包这个结果）。
pub async fn test_connection(model: &riot_protocol::ModelEndpoint) -> Result<String, String> {
    use riot_protocol::provider::{ProviderEvent, ProviderRequest};

    let provider = provider_from_endpoint(model).map_err(|e| e.to_string())?;
    let req = ProviderRequest {
        model: model.model.clone(),
        messages: vec![Message::User {
            id: MessageId::from_raw("msg_conn_test"),
            content: vec![UserContent::Text {
                text: "ping".into(),
            }],
            meta: MessageMeta::default(),
        }],
        system: String::new(),
        tools: Vec::new(),
        // 要的是"链路通"，不是回答质量 —— 别让用户为一次握手付整段生成的钱
        max_output_tokens: Some(16),
        thinking: Default::default(),
        cache_ttl: Default::default(),
    };

    let cancel = CancellationToken::new();
    let mut stream = provider.stream(req, cancel.clone());

    use futures::StreamExt;
    // 等的是外部服务，真实时钟。30 秒等不来第一个事件就是链路有问题。
    #[allow(clippy::disallowed_methods)]
    let verdict = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(ev) = stream.next().await {
            match ev {
                ProviderEvent::Message(_) | ProviderEvent::Usage(_) => {
                    return Ok(());
                }
                ProviderEvent::Error(e) => return Err(format!("{e}")),
                _ => {}
            }
        }
        Err("connection closed before any response arrived".to_owned())
    })
    .await;

    cancel.cancel();
    match verdict {
        Ok(Ok(())) => Ok(format!("{} @ {}", model.model, model.base_url)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("no response within 30 seconds; check the base URL and network".to_owned()),
    }
}

/// 32×16 的两色 PNG：左半蓝、右半黄。视觉测试用。
///
/// `[取舍]` 不用纯色图：纯红是看不了图的模型最常「蒙」的答案，单色测试
/// 会把它们放过去。要求按左右顺序说出蓝和黄，不看图基本不可能碰对。
const TEST_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAIAAAD4YuoOAAAAIklEQVR4nGOQC7hDEvpwQoQkxDBqwagFoxaMWjBqwVCwAAAvsRYuY6L+dwAAAABJRU5ErkJggg==";

/// 验证一个模型真的能看图：发一张左蓝右黄的小图，问左右各是什么颜色。
///
/// 只测"连得上"不够 —— 很多服务方对不支持图片的模型照样返回 200，然后
/// 无视图片瞎答，或者回一句"我看不到图片"。用户把它配成视觉兼容模型之后，
/// 表现是截图工具转述出一堆和画面无关的东西，而没有任何报错。
pub async fn test_vision(model: &riot_protocol::ModelEndpoint) -> Result<String, String> {
    use futures::StreamExt;
    use riot_protocol::message::{AssistantContent, Attachment};
    use riot_protocol::provider::{ProviderEvent, ProviderRequest};

    let provider = provider_from_endpoint(model).map_err(|e| e.to_string())?;
    let req = ProviderRequest {
        model: model.model.clone(),
        messages: vec![Message::User {
            id: MessageId::from_raw("msg_vision_test"),
            content: vec![
                UserContent::Text {
                    text: "This image has two colored halves. Name the color of the left half, then the right half, as two English words.".into(),
                },
                UserContent::Attachment(Attachment::Image {
                    media_type: "image/png".into(),
                    data: TEST_PNG.into(),
                }),
            ],
            meta: MessageMeta::default(),
        }],
        system: String::new(),
        tools: Vec::new(),
        // 推理模型会先想一会儿，16 个 token 不够它说出答案。
        max_output_tokens: Some(256),
        thinking: Default::default(),
        cache_ttl: Default::default(),
    };
    let cancel = CancellationToken::new();
    let mut stream = provider.stream(req, cancel.clone());
    #[allow(clippy::disallowed_methods)]
    // 等的是外部服务，真实时钟。
    let answer = tokio::time::timeout(Duration::from_secs(60), async {
        let mut out = String::new();
        while let Some(ev) = stream.next().await {
            match ev {
                ProviderEvent::Message(Message::Assistant { content, .. }) => {
                    for c in content {
                        if let AssistantContent::Text { text } = c {
                            out.push_str(&text);
                        }
                    }
                }
                ProviderEvent::Error(e) => return Err(format!("{e}")),
                _ => {}
            }
        }
        Ok(out)
    })
    .await;
    cancel.cancel();
    let text = match answer {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("no answer within 60 seconds".to_owned()),
    };
    if sees_test_image(&text) {
        Ok(format!("{} @ {}", model.model, model.base_url))
    } else {
        Err(format!(
            "the model answered \"{}\" for a blue-and-yellow test image, so it does not seem to see images",
            text.trim().chars().take(80).collect::<String>()
        ))
    }
}

/// 回答里先出现蓝、后出现黄（顺序对才算，左右是题目的一部分）。
fn sees_test_image(answer: &str) -> bool {
    let a = answer.to_lowercase();
    let first = |words: &[&str]| words.iter().filter_map(|w| a.find(w)).min();
    match (first(&["blue", "蓝"]), first(&["yellow", "黄"])) {
        (Some(b), Some(y)) => b < y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 视觉测试要按左右说出蓝和黄() {
        assert!(sees_test_image("Blue, Yellow"));
        assert!(sees_test_image("左边是蓝色，右边是黄色"));
        assert!(sees_test_image("blue yellow"));
        assert!(!sees_test_image("Yellow, blue"), "左右反了");
        assert!(!sees_test_image("Red"), "纯色瞎猜不算");
        assert!(!sees_test_image("I can't see any image."));
    }

    /// 拉模型清单要问两个路径。
    ///
    /// `[约束]` 这条盯的是"能用的模型在列表里看不见"。智谱把 OpenAI 兼容的
    /// 清单挂在 `<根>/v1/models`（14 个，视觉模型全在里面），而它自己的
    /// `<根>/models` 只有 8 个 —— 对话却必须走不带 `/v1` 的根。只问一个路径，
    /// 用户就永远找不到 `glm-4.6v`，而那个模型明明能对话。
    #[test]
    fn 模型清单问两个路径() {
        let urls = model_list_urls("https://open.bigmodel.cn/api/paas/v4", "");
        assert_eq!(
            urls,
            vec![
                "https://open.bigmodel.cn/api/paas/v4/models".to_owned(),
                "https://open.bigmodel.cn/api/paas/v4/v1/models".to_owned(),
            ]
        );

        // 只有主机名时两条会撞成同一个地址，那就只问一次 —— 同一个请求发两遍
        // 只是白等一次超时。
        assert_eq!(
            model_list_urls("https://api.deepseek.com", ""),
            vec!["https://api.deepseek.com/v1/models".to_owned()]
        );
        // 尾斜杠不该产生双斜杠，有些网关把 `//` 当成另一个路径。
        assert_eq!(
            model_list_urls("https://api.deepseek.com/", ""),
            vec!["https://api.deepseek.com/v1/models".to_owned()]
        );
    }

    /// 用户配了对话路径时，清单先按同一层去问。
    ///
    /// `[约束]` 自建网关常常把两个接口挂在同一个前缀下（`/openai/v1/...`），
    /// 而那个前缀我们猜不出来。不跟着用户配的路径走的话，他明明能对话，
    /// 「从 API 获取」却一直失败。
    #[test]
    fn 配了路径时清单跟着同一层去问() {
        let urls = model_list_urls("https://gw.test", "/openai/v1/chat/completions");
        assert_eq!(urls[0], "https://gw.test/openai/v1/models");

        let urls = model_list_urls("https://gw.test", "/openai/v1/responses");
        assert_eq!(urls[0], "https://gw.test/openai/v1/models");
        // 后面两条兜底照旧留着 —— 有些网关的清单确实不在那一层。
        assert!(urls.contains(&"https://gw.test/v1/models".to_owned()));

        // 路径只有一段时没有"上一层"，跳过它别拼出 `//models`。
        let urls = model_list_urls("https://gw.test/api", "/completions");
        assert!(
            urls.iter().all(|u| !u.contains("//models")),
            "不该拼出双斜杠：{urls:?}"
        );
    }
}
