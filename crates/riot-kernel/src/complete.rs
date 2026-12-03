//! 一次不带工具的模型调用：应用界面里的 `riot.ai.complete`。
//!
//! 应用要用模型，由 Riot 替它调、把结果给它 —— 密钥不出 Riot（见
//! docs/APPS.md §1 的「给能力，不给秘密」）。能不能调（清单声明了没有、这台
//! 电脑信不信这个应用、用户关没关这一项、今天的额度用完没有）由宿主在发
//! `app.complete` 之前判；这里只管把请求发出去、把回答收回来。
//!
//! 和 [`crate::naming`] 是同一个路子（复用 [`Provider`] 的重试、退避、看门狗），
//! 差别在失败要说清楚：起名起不出来就留着原来的截断，而应用等的就是这个
//! 回答 —— 缺密钥、超时、被拒绝，都要把原因交回去。
//!
//! 不设总时长上限，也不替应用定输出上限（`max_output_tokens` 是 `None` 时用
//! 服务方的默认值）：回答多长由应用和模型定，宿主那边同样不设额度
//! （`src-tauri/src/app_ai.rs` 的 `[取舍]`）。卡住的请求由 [`Provider`] 自己的
//! 看门狗收 —— 等不到响应头、流静默太久都会以带原因的错误结束。
//!
//! `[约束]` 不给工具。材料是应用（模型写的代码）拼的，里面可以有任何东西；
//! 这次调用的模型拿到工具，就是一条"一段文字能触发本地执行"的路。

use std::sync::Arc;

use futures::StreamExt;
use riot_protocol::id::MessageId;
use riot_protocol::message::{AssistantContent, Message, MessageMeta, Usage, UserContent};
use riot_protocol::provider::{Provider, ProviderEvent, ProviderRequest, ThinkingConfig};
use riot_protocol::rpc::{PlainMessage, PlainRole};
use riot_protocol::{UiError, ui_error};
use tokio_util::sync::CancellationToken;

/// 模型的回答，和这一次用了多少 token（服务方没报就是 0）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub text: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
}

/// 发一次请求，收回整段回答。
pub async fn complete(
    provider: Arc<dyn Provider>,
    model: &str,
    system: &str,
    messages: &[PlainMessage],
    max_output_tokens: Option<u32>,
) -> Result<Completion, UiError> {
    let request = ProviderRequest {
        model: model.to_owned(),
        messages: messages.iter().enumerate().map(|(i, m)| to_message(i, m)).collect(),
        system: system.into(),
        tools: Vec::new(),
        max_output_tokens,
        thinking: ThinkingConfig::Off,
        cache_ttl: Default::default(),
    };

    let stream = provider.stream(request, CancellationToken::new());
    futures::pin_mut!(stream);
    let mut text = String::new();
    let mut used = Usage::default();
    while let Some(ev) = stream.next().await {
        match ev {
            // 只收完整消息，不拼 Delta —— 两个都收会让文本重复一遍。
            ProviderEvent::Message(Message::Assistant { content, usage, .. }) => {
                for c in content {
                    if let AssistantContent::Text { text: t } = c {
                        text.push_str(&t);
                    }
                }
                if let Some(u) = usage {
                    used = u;
                }
            }
            ProviderEvent::Error(e) => return Err(e.ui_error()),
            _ => {}
        }
    }
    if text.trim().is_empty() {
        return Err(ui_error!("kernel.complete.empty"));
    }
    Ok(Completion {
        text,
        input_tokens: used.input_tokens,
        output_tokens: used.output_tokens,
    })
}

fn to_message(index: usize, m: &PlainMessage) -> Message {
    let id = MessageId::from_raw(format!("msg_complete_{index}"));
    match m.role {
        PlainRole::User => Message::User {
            id,
            content: vec![UserContent::Text { text: m.text.clone() }],
            meta: MessageMeta {
                synthetic: true,
                ..Default::default()
            },
        },
        PlainRole::Assistant => Message::Assistant {
            id,
            content: vec![AssistantContent::Text { text: m.text.clone() }],
            usage: None,
            meta: MessageMeta::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riot_protocol::provider::ProviderStream;

    /// 记下收到的请求，回固定的事件。
    struct Spy {
        seen: std::sync::Mutex<Option<ProviderRequest>>,
        reply: Vec<ProviderEvent>,
    }

    impl Provider for Spy {
        fn stream(&self, req: ProviderRequest, _c: CancellationToken) -> ProviderStream {
            *self.seen.lock().expect("锁") = Some(req);
            Box::pin(futures::stream::iter(self.reply.clone()))
        }
        fn count_tokens(&self, _m: &[Message]) -> u32 {
            0
        }
    }

    fn spy(reply: Vec<ProviderEvent>) -> Arc<Spy> {
        Arc::new(Spy { seen: std::sync::Mutex::new(None), reply })
    }

    fn says(text: &str, usage: Option<Usage>) -> ProviderEvent {
        ProviderEvent::Message(Message::Assistant {
            id: MessageId::from_raw("m"),
            content: vec![AssistantContent::Text { text: text.into() }],
            usage,
            meta: MessageMeta::default(),
        })
    }

    fn user(text: &str) -> PlainMessage {
        PlainMessage { role: PlainRole::User, text: text.into() }
    }

    /// 请求的形状：不带工具、不开思考、多轮对话按原样的角色发过去。
    #[tokio::test]
    async fn 请求不带工具_回答和用量照实交回() {
        let usage = Usage { input_tokens: 12, output_tokens: 3, ..Default::default() };
        let p = spy(vec![says("收盘上涨。", Some(usage))]);
        let messages = vec![
            user("今天怎么样"),
            PlainMessage { role: PlainRole::Assistant, text: "你指哪只".into() },
            user("茅台"),
        ];
        let got = complete(Arc::clone(&p) as Arc<dyn Provider>, "small", "你是点评员", &messages, Some(256))
            .await
            .expect("该成功");
        assert_eq!(got, Completion { text: "收盘上涨。".into(), input_tokens: 12, output_tokens: 3 });

        let seen = p.seen.lock().expect("锁").clone().expect("请求");
        assert!(seen.tools.is_empty(), "应用的模型调用不能拿到任何工具");
        assert_eq!(seen.thinking, ThinkingConfig::Off);
        assert_eq!(seen.model, "small");
        assert_eq!(seen.max_output_tokens, Some(256));
        assert!(seen.system.contains("点评员"));
        let roles: Vec<&str> = seen
            .messages
            .iter()
            .map(|m| match m {
                Message::User { .. } => "user",
                Message::Assistant { .. } => "assistant",
                _ => "other",
            })
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
    }

    /// 应用没说输出上限：不替它定一个，交给服务方的默认值。
    #[tokio::test]
    async fn 没给输出上限就不设() {
        let p = spy(vec![says("好。", None)]);
        complete(Arc::clone(&p) as Arc<dyn Provider>, "m", "", &[user("x")], None).await.expect("该成功");
        assert_eq!(p.seen.lock().expect("锁").clone().expect("请求").max_output_tokens, None);
    }

    /// 应用等的就是这个回答：失败要带着原因，不能是一个空串。
    #[tokio::test]
    async fn 失败带着原因() {
        let auth = ProviderEvent::Error(riot_protocol::provider::ProviderError::Auth {
            error: ui_error!("kernel.provider.auth"; "key 不对"),
        });
        let err = complete(spy(vec![auth]), "m", "", &[user("x")], Some(64)).await.expect_err("该失败");
        assert_eq!(err.key(), "kernel.provider.auth");

        for reply in [vec![], vec![says("  \n ", None)]] {
            let err = complete(spy(reply), "m", "", &[user("x")], None).await.expect_err("空回答算失败");
            assert_eq!(err.key(), "kernel.complete.empty");
        }
    }
}
