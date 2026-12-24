use super::*;
use super::breakdown::breakdown_of;
use super::edit::cut_at_user_prompt;
use crate::gate::{apply_remember, hook_may_skip_ask, inject_choice, preview_of};
use riot_protocol::id::RequestId;
use riot_protocol::permission::{
    AskPreview, DecisionReason, GateOutcome, PermissionAsk, PermissionResponse, SafetyVerdict,
};
use tokio::sync::oneshot;

#[test]
fn 超时区间足够长但不是无限() {
    // 太短会在用户离开一会儿时误拒；无限会让会话永远结束不了
    assert!(*ASK_TIMEOUT_RANGE.start() >= 5);
    assert!(*ASK_TIMEOUT_RANGE.end() <= 3600);
}

#[test]
fn 配置里的超时值会被夹进可用区间() {
    // config.json 用户能手改。0 会让每个弹窗瞬间超时 —— 那等于把
    // 「每次询问」悄悄变成「一律拒绝」，而界面上什么都看不出来。
    let clamp =
        |v: u32| u64::from(v).clamp(*ASK_TIMEOUT_RANGE.start(), *ASK_TIMEOUT_RANGE.end());
    assert_eq!(clamp(0), 5, "0 秒必须被抬到下限");
    assert_eq!(clamp(60), 60);
    assert_eq!(clamp(u32::MAX), 3600, "过大的值必须被压到上限");
}

#[test]
fn 默认超时是一分钟() {
    // `[约束]` 这个默认值是为**长任务**定的，不是为盯屏幕的人定的。
    // 以前是 600 秒：一次误触发就把整轮任务钉住十分钟，而结局仍然
    // 是拒绝。既然结局一样，早点拒绝、让模型换条路走更有用。
    assert_eq!(crate::config::default_ask_timeout_secs(), 60);
}

#[test]
fn 总是允许会落成会话级规则() {
    use riot_protocol::permission::{PermissionUpdate, RuleDecision, UpdateScope};

    let mut rules = Vec::new();
    let add = PermissionUpdate::AddRule {
        tool: "Bash".into(),
        pattern: Some("npm run *".into()),
        decision: RuleDecision::Allow,
        scope: UpdateScope::Session,
    };

    apply_remember(&mut rules, vec![add.clone()]);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].tool, "Bash");
    assert_eq!(
        rules[0].source,
        riot_protocol::permission::RuleSource::Session
    );

    // 同一条建议再点一次不会堆出重复规则
    apply_remember(&mut rules, vec![add]);
    assert_eq!(rules.len(), 1);

    // 改模式的建议被忽略 —— 明确不支持，而不是半支持
    apply_remember(
        &mut rules,
        vec![PermissionUpdate::SetMode {
            mode: PermissionMode::BypassPermissions,
            scope: UpdateScope::Session,
        }],
    );
    assert_eq!(rules.len(), 1);
}

/// 提问的卡片要拿到真的选项，而不是一句摘要。
///
/// 退回 Plain 的话界面上是一行 describe 文本、没有按钮 —— 用户只能
/// 点"跳过"，而模型在等一个选择。
#[tokio::test]
async fn 提问工具的预览是带选项的_choice() {
    let input = serde_json::json!({
        "question": "缓存放哪？",
        "options": [
            { "id": "mem", "label": "内存" },
            { "id": "disk", "label": "磁盘（推荐）" }
        ],
        "allow_multiple": false
    });
    let p = preview_of(
        &riot_tools::tools::ask::AskUserQuestion,
        &input,
        std::path::Path::new("/tmp"),
        &SystemFs::new(),
    )
    .await;
    let AskPreview::Choice {
        question,
        options,
        allow_multiple,
    } = p
    else {
        panic!("该是 Choice：{p:?}");
    };
    assert_eq!(question, "缓存放哪？");
    assert_eq!(options.len(), 2);
    assert_eq!(options[1].id, "disk");
    assert!(!allow_multiple);
}

/// 用户的选择必须真的走到工具手里 —— 这是整条链路的命门。
///
/// 断言跨过宿主与工具的边界：宿主写进输入，工具读出来给模型。中间
/// 任何一环把键名写错，两边各自的单测都还是绿的。
#[tokio::test]
async fn 用户的选择经输入改写送到工具() {
    let input = serde_json::json!({
        "question": "缓存放哪？",
        "options": [
            { "id": "mem", "label": "内存" },
            { "id": "disk", "label": "磁盘" }
        ]
    });

    let updated = inject_choice(&input, vec!["disk".into()]).expect("有选择就该改写输入");
    assert_eq!(
        updated.get("question").and_then(|v| v.as_str()),
        Some("缓存放哪？"),
        "改写不能弄丢原有字段"
    );

    let out = riot_tools::tools::ask::AskUserQuestion
        .call(updated, tool_ctx())
        .await;
    let riot_protocol::tool::ToolOutcome::Ok { model_content, .. } = out else {
        panic!("工具该拿到选择并成功：{out:?}");
    };
    let text = format!("{model_content:?}");
    assert!(
        text.contains("磁盘"),
        "模型要收到用户点的那个 label：{text}"
    );
}

/// 「其他」走同一条 `__chosen` 通道，编码前缀不能漏给模型。
#[tokio::test]
async fn 自己填写的其他经输入改写送到工具() {
    let input = serde_json::json!({
        "question": "缓存放哪？",
        "options": [
            { "id": "mem", "label": "内存" },
            { "id": "disk", "label": "磁盘" }
        ]
    });
    let updated = inject_choice(
        &input,
        vec![format!("{}用 sqlite", riot_tools::tools::ask::OTHER_PREFIX)],
    )
    .expect("有填写就该改写输入");
    let out = riot_tools::tools::ask::AskUserQuestion
        .call(updated, tool_ctx())
        .await;
    let riot_protocol::tool::ToolOutcome::Ok { model_content, .. } = out else {
        panic!("工具该拿到填写并成功：{out:?}");
    };
    let text = format!("{model_content:?}");
    assert!(text.contains("自己填写：用 sqlite"), "{text}");
    assert!(
        !text.contains(riot_tools::tools::ask::OTHER_PREFIX),
        "编码前缀不该漏给模型：{text}"
    );
}

/// 普通的"允许一次"不该给工具入参塞一个空字段。
#[test]
fn 没有选择时不改写输入() {
    let input = serde_json::json!({ "command": "ls" });
    assert!(inject_choice(&input, vec![]).is_none(), "空选择不该改写");
    // 参数不成形时静默不改，交给 validate_input 去报错。
    assert!(inject_choice(&serde_json::json!("字符串"), vec!["x".into()]).is_none());
}

/// 测试用的最小询问详情。
fn ask_detail(tool: &str) -> PermissionAsk {
    PermissionAsk {
        tool_use_id: riot_protocol::id::ToolUseId::from_raw("t1"),
        tool_name: tool.to_owned(),
        summary: riot_protocol::ui_text!("tools.ask.useTool", name = tool),
        agent_label: None,
        preview: AskPreview::Plain {
            text: riot_protocol::text::UiText::new("test"),
        },
        suggestions: vec![],
        reason: DecisionReason::UserChoice { remembered: false },
    }
}

/// 半截流缓冲：增量累加，助手消息完成或轮子结束即清空。
///
/// 历史只收完整消息 —— 这份缓冲是「切走再切回」时恢复正在生成内容的
/// 唯一来源，思考块字数从 0 重数就是它缺位的症状。清空点必须和前端
/// applyMessage 一致：消息完成时整段内容已在消息里，缓冲再留着就会
/// 在下一段流里拼出重复。
#[test]
fn 半截流_增量累加_消息完成即清空() {
    use riot_protocol::event::TerminalReason;

    let mut live = LiveStream::default();
    let mid = MessageId::from_raw("m1");
    let delta = |text: &str| StreamDelta::Thinking {
        message_id: mid.clone(),
        text: text.into(),
    };
    fold_live(&mut live, &AgentEvent::Delta(delta("先看")));
    fold_live(&mut live, &AgentEvent::Delta(delta("内核")));
    fold_live(
        &mut live,
        &AgentEvent::Delta(StreamDelta::Text {
            message_id: mid.clone(),
            text: "好的".into(),
        }),
    );
    assert_eq!(live.thinking, "先看内核");
    assert_eq!(live.text, "好的");

    // 工具增量不进缓冲 —— 完整参数在 Message 里。
    fold_live(
        &mut live,
        &AgentEvent::Delta(StreamDelta::ToolInput {
            tool_use_id: riot_protocol::id::ToolUseId::from_raw("t1"),
            partial_json: "{\"a\":".into(),
        }),
    );
    assert_eq!(live.text, "好的", "工具参数不该混进正文");

    fold_live(
        &mut live,
        &AgentEvent::Message(Message::Assistant {
            id: mid,
            content: vec![],
            usage: Default::default(),
            meta: MessageMeta::default(),
        }),
    );
    assert!(
        live.text.is_empty() && live.thinking.is_empty(),
        "完整消息已带全部内容，缓冲留着会在下一段流里拼出重复"
    );

    fold_live(
        &mut live,
        &AgentEvent::Delta(StreamDelta::Text {
            message_id: MessageId::from_raw("m2"),
            text: "下一段".into(),
        }),
    );
    fold_live(
        &mut live,
        &AgentEvent::Done {
            reason: TerminalReason::Completed,
        },
    );
    assert!(live.text.is_empty(), "轮子结束也要清空");
}

#[tokio::test]
async fn 回应不存在的请求不会崩() {
    // 用户在超时之后才点按钮，这时候什么都不该发生
    let p = PendingAsks::default();
    assert!(
        !p.resolve(
            "nope",
            PermissionResponse::Allow {
                remember: vec![],
                choice: vec![]
            }
        )
        .await
    );
}

/// 挂着的询问要能进会话快照：按到达顺序，解决后消失。
///
/// `permission_request` 事件只发一次。界面切走再切回、或睡眠唤醒后
/// 换通道，弹窗全靠 session.resume 里的这份快照重建 —— 快照缺了它，
/// 那次询问只能等到超时被拒，而用户从头到尾看不见任何东西。
#[tokio::test]
async fn 挂着的询问进快照_按到达顺序_解决后消失() {
    let p = PendingAsks::default();
    let (tx1, _rx1) = oneshot::channel();
    let (tx2, _rx2) = oneshot::channel();
    // id 故意让字典序和到达顺序相反 —— 快照排序靠到达序号，不是名字。
    p.insert("ask-10".into(), tx1, ask_detail("Bash")).await;
    p.insert("ask-2".into(), tx2, ask_detail("Write")).await;

    let snap = p.snapshot().await;
    assert_eq!(snap.len(), 2);
    assert_eq!(
        snap[0].request_id,
        RequestId::from_raw("ask-10".to_owned()),
        "按到达顺序"
    );
    assert_eq!(snap[0].detail.tool_name, "Bash");
    assert_eq!(snap[1].request_id, RequestId::from_raw("ask-2".to_owned()));

    assert!(
        p.resolve(
            "ask-10",
            PermissionResponse::Allow {
                remember: vec![],
                choice: vec![]
            }
        )
        .await
    );
    let snap = p.snapshot().await;
    assert_eq!(snap.len(), 1, "解决掉的不该再出现在快照里");
    assert_eq!(snap[0].detail.tool_name, "Write");
}

#[tokio::test]
async fn 回应之后请求就被摘掉了() {
    let p = PendingAsks::default();
    let (tx, rx) = oneshot::channel();
    p.insert("a1".into(), tx, ask_detail("Bash")).await;

    assert!(
        p.resolve(
            "a1",
            PermissionResponse::Allow {
                remember: vec![],
                choice: vec![]
            }
        )
        .await
    );
    assert!(rx.await.is_ok());
    // 第二次应该找不到 —— 否则重复点击会让同一个操作跑两遍
    assert!(
        !p.resolve(
            "a1",
            PermissionResponse::Allow {
                remember: vec![],
                choice: vec![]
            }
        )
        .await
    );
}

fn empty_spec() -> riot_protocol::tool::ProcessSpec {
    riot_protocol::tool::ProcessSpec {
        program: "true".to_owned(),
        args: vec![],
        cwd: std::path::PathBuf::from("/tmp"),
        env: vec![],
        timeout_ms: None,
        sandbox_exempt: false,
    }
}

fn path_of(spec: &riot_protocol::tool::ProcessSpec) -> String {
    spec.env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .expect("有 PATH")
}

#[test]
fn prepend_path_从宿主环境拼出完整的_path() {
    // ProcessSpec.env 是"覆盖这几个、其余继承"，只放新目录的话
    // 子进程连 bash 都找不到。
    let mut spec = empty_spec();
    prepend_path(&mut spec, &[std::path::PathBuf::from("/tmp/venv/bin")]);
    let path = path_of(&spec);
    assert!(path.starts_with("/tmp/venv/bin"), "新目录要排最前：{path}");
    assert!(
        path.len() > "/tmp/venv/bin".len(),
        "后面要接着宿主原有的 PATH：{path}"
    );
}

/// venv 和插件两层都要改 PATH。用"没有才设"的语义时，先跑的那层会把
/// 后跑的整个吞掉 —— 表现是设了 venv 就找不到 soffice。
#[test]
fn 两层装饰器的_path_叠加而不是互相覆盖() {
    let mut spec = empty_spec();
    prepend_path(&mut spec, &[std::path::PathBuf::from("/plugins/doc/path")]);
    prepend_path(&mut spec, &[std::path::PathBuf::from("/proj/.venv/bin")]);

    let path = path_of(&spec);
    let venv = path.find("/proj/.venv/bin").expect("venv 要在");
    let pack = path.find("/plugins/doc/path").expect("插件要在");
    assert!(
        venv < pack,
        "用户显式选的 venv 要排在插件前面，实际：{path}"
    );
}

/// 录下最终落到"真正起进程"那一层的 spec。
#[derive(Default)]
struct RecordingRunner(std::sync::Mutex<Option<riot_protocol::tool::ProcessSpec>>);

#[async_trait::async_trait]
impl riot_protocol::tool::ProcessRunner for RecordingRunner {
    async fn run(
        &self,
        spec: riot_protocol::tool::ProcessSpec,
        _cancel: CancellationToken,
    ) -> std::io::Result<riot_protocol::tool::ProcessOutput> {
        *self.0.lock().expect("录制锁") = Some(spec);
        Ok(riot_protocol::tool::ProcessOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
            timed_out: false,
            duration_ms: 0,
        })
    }
}

fn doc_plugin_runtime() -> crate::plugins::Runtime {
    crate::plugins::Runtime {
        env: vec![(
            "RUNTIME_NODE".to_owned(),
            "/plugins/doc-runtime/bin/node".to_owned(),
        )],
        path_dirs: vec![std::path::PathBuf::from("/plugins/doc-runtime/path")],
    }
}

/// 设置里的环境变量注入到最里层；工具显式设的同名变量不被盖掉；
/// 跑轮中改了表，下一次起进程就是新值（链条装配时不抄快照）。
#[tokio::test]
async fn 用户环境变量注入子进程_工具显式设的优先() {
    let rec = Arc::new(RecordingRunner::default());
    let chain = process_chain(
        Arc::clone(&rec) as Arc<dyn riot_protocol::tool::ProcessRunner>,
        None,
        None,
        &crate::plugins::Runtime::default(),
    );
    riot_tools::user_env::set(vec![
        ("RIOT_TEST_ENV_A".to_owned(), "secret-a".to_owned()),
        ("RIOT_TEST_ENV_B".to_owned(), "secret-b".to_owned()),
    ]);
    let mut spec = empty_spec();
    spec.env
        .push(("RIOT_TEST_ENV_B".to_owned(), "from-tool".to_owned()));
    chain
        .run(spec, CancellationToken::new())
        .await
        .expect("跑得起来");
    let got = rec.0.lock().expect("录制锁").clone().expect("录到了").env;
    let val = |k: &str| got.iter().find(|(e, _)| e == k).map(|(_, v)| v.clone());
    assert_eq!(val("RIOT_TEST_ENV_A").as_deref(), Some("secret-a"));
    assert_eq!(val("RIOT_TEST_ENV_B").as_deref(), Some("from-tool"));

    // 同一条链（装配好之后）改表：下一次起进程就是新值。
    riot_tools::user_env::set(vec![("RIOT_TEST_ENV_A".to_owned(), "rotated".to_owned())]);
    chain
        .run(empty_spec(), CancellationToken::new())
        .await
        .expect("跑得起来");
    let got = rec.0.lock().expect("录制锁").clone().expect("录到了").env;
    assert!(
        got.iter()
            .any(|(k, v)| k == "RIOT_TEST_ENV_A" && v == "rotated")
    );
    riot_tools::user_env::set(Vec::new());
}

/// `[约束]` 装配顺序：插件 → venv → 沙箱 → 真正起进程的那层。
///
/// 这条用例钉的是 [`process_chain`] 文档里那两个错法。上面
/// `两层装饰器的_path_叠加而不是互相覆盖` 只验了 `prepend_path` 本身
/// 叠加得对 —— 而真出过的 bug 是**装配顺序反了**（venv 在插件外层），
/// 那种情况下 prepend_path 每一步都正确，结果照样是错的。所以要走
/// 真正的链条，看最里层收到什么。
#[tokio::test]
async fn 执行器链条的顺序_venv_压过插件() {
    let rec = Arc::new(RecordingRunner::default());
    let chain = process_chain(
        Arc::clone(&rec) as Arc<dyn riot_protocol::tool::ProcessRunner>,
        None,
        Some("/proj/.venv"),
        &doc_plugin_runtime(),
    );

    chain
        .run(empty_spec(), CancellationToken::new())
        .await
        .expect("跑得起来");

    let spec = rec.0.lock().expect("录制锁").clone().expect("录到了");
    let path = path_of(&spec);
    let venv = path.find("/proj/.venv/bin").expect("venv 要在 PATH 里");
    let plugin = path.find("/plugins/doc-runtime/path").expect("插件要在");
    assert!(venv < plugin, "用户显式选的 venv 要排在插件前面：{path}");
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == "VIRTUAL_ENV" && v == "/proj/.venv"),
        "VIRTUAL_ENV 要落到最里层：{:?}",
        spec.env
    );
    assert!(
        spec.env.iter().any(|(k, _)| k == "RUNTIME_NODE"),
        "插件的变量也要落到最里层：{:?}",
        spec.env
    );
}

/// 没有任何插件运行时要注入时，链条上不该多一层。
#[tokio::test]
async fn 没有插件运行时就不加装饰器() {
    let rec = Arc::new(RecordingRunner::default());
    let chain = process_chain(
        Arc::clone(&rec) as Arc<dyn riot_protocol::tool::ProcessRunner>,
        None,
        None,
        &crate::plugins::Runtime::default(),
    );
    chain
        .run(empty_spec(), CancellationToken::new())
        .await
        .expect("跑得起来");
    let spec = rec.0.lock().expect("录制锁").clone().expect("录到了");
    assert!(spec.env.is_empty(), "什么都没注入：{:?}", spec.env);
}

/// 一个不碰 fs / 进程 / 网络的工具上下文。给 AskUserQuestion 这类
/// 纯对话工具用 —— 它只把用户的选择转成一句话。
fn tool_ctx() -> riot_protocol::tool::ToolContext {
    let id = riot_protocol::id::ToolUseId::from_raw("t1");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    riot_protocol::tool::ToolContext {
        session_id: SessionId::from_raw("s1"),
        tool_use_id: id.clone(),
        cwd: "/tmp".into(),
        artifacts_dir: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        progress: riot_protocol::tool::ProgressSink::new(id, tx),
        file_state: MemoryFileState::shared(),
        fs: Arc::new(SystemFs::new()),
        proc: Arc::new(SystemProcessRunner::default()),
        web: Arc::new(riot_protocol::web::NoWeb),
        browser: Arc::new(riot_protocol::browser::NoBrowser),
        terminal: Arc::new(riot_protocol::terminal::NoTerminal),
        jobs: std::sync::Arc::new(riot_protocol::jobs::NoJobs),
        vision: Arc::new(riot_protocol::vision::NoVision),
        clock: Arc::new(riot_providers::watchdog::TokioClock),
    }
}

/// 一个丢弃全部事件的出口。
fn test_sink() -> SessionSink {
    struct Discard;
    impl EventSink for Discard {
        fn send(&self, _event: AgentEvent) -> Result<(), SinkClosed> {
            Ok(())
        }
    }
    let s = SessionSink::default();
    s.attach(Arc::new(Discard));
    s
}

/// 造一个装了指定 hooks 的权限闸。
fn gate_with_hooks(s: &Session, hooks: serde_json::Value) -> HostGate {
    HostGate {
        sink: test_sink(),
        pending: Arc::clone(&s.pending_asks),
        ids: Arc::clone(&s.ids) as Arc<dyn IdGenerator>,
        ctx: PermissionContext {
            mode: PermissionModeState(Some(PermissionMode::Default)),
            planning: false,
            rules: Vec::new(),
            sandboxed: false,
            can_prompt_user: true,
        },
        rules_live: Arc::clone(&s.rules),
        mode_live: Arc::clone(&s.mode),
        planning_live: Arc::clone(&s.planning),
        cwd: s.cwd.clone(),
        // 短超时：hook 要真卡住，测试该很快失败而不是挂十分钟。
        ask_timeout: Duration::from_secs(2),
        // 这些用例测的是原地等的那条路（子 agent 的闸）；挂起另有用例。
        suspendable: false,
        preanswered: Default::default(),
        hooks: Arc::new(crate::hooks::HookEngine::from_config_json(hooks, &s.cwd)),
        classifier: Arc::new(riot_protocol::permission::NoClassifier),
        fs: Arc::new(SystemFs::new()),
    }
}

/// 一个把什么都判成安全的分类器。用它来试探边界:凡是它也放不过去的，
/// 就是被别的机制挡住的。
struct AlwaysSafe;

#[async_trait::async_trait]
impl riot_protocol::permission::SafetyClassifier for AlwaysSafe {
    async fn judge(&self, _tool: &str, _what: &str) -> SafetyVerdict {
        SafetyVerdict::Safe { confidence: 1.0 }
    }
}

/// 「自动」档 + 有求必应的分类器。闸的上下文里没有沙箱 —— 小模型判危
/// 只在这种会话里有活干（有沙箱时例行询问在决策链里就放行了）。
async fn gate_auto(s: &Session) -> HostGate {
    s.set_mode(PermissionMode::BypassPermissions).await;
    HostGate {
        classifier: Arc::new(AlwaysSafe),
        ..gate_with_hooks(s, serde_json::json!({}))
    }
}

/// 跑一次竞速，只关心"分类器放没放行"。`_tx` 要留着 —— 提前 drop 的话
/// rx 立刻出错返回，会被当成通道已断，测的就不是判危了。
async fn race(
    gate: &HostGate,
    tool: &dyn Tool,
    input: &serde_json::Value,
    reason: &DecisionReason,
) -> Option<DecisionReason> {
    let (_tx, rx) = oneshot::channel();
    tokio::pin!(rx);
    match gate
        .classify_race(tool, input, reason, &mut rx, &CancellationToken::new())
        .await
    {
        crate::gate::RaceOutcome::Classified(r) => Some(r),
        _ => None,
    }
}

/// 回归：小模型判危时用户抢答曾经让整轮 panic。
///
/// 竞速的 `tokio::select!` 用 `_ = &mut *rx` **消费**掉了 oneshot 的值，
/// 然后返回"继续等"，于是 `ask` 又对同一个 receiver poll 了一次 ——
/// 而 tokio 的 oneshot 取空之后再 poll 是 `panic!("called after
/// complete")`，不是返回 Err。触发条件很日常：会交给小模型判 + 实现了
/// `classifier_input` 的工具（Bash / WebFetch / 浏览器 evaluate 都有）
/// + 用户在判危模型返回之前（约一秒的窗口）点了"允许"。
///
/// 那一 panic 跑在轮次的 spawn 里，只杀掉这个 task：`running` 永远留着，
/// `Done` 永远不发，会话此后永久卡在"忙"。
#[tokio::test]
async fn 用户抢在判危之前回答不会丢掉答案() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let gate = gate_auto(&s).await;
    let bash = tool_named("Bash");
    let input = serde_json::json!({ "command": "ls" });

    let (tx, rx) = oneshot::channel();
    tokio::pin!(rx);
    // 判危还没跑完，用户先点了"允许"
    tx.send(PermissionResponse::Allow {
        remember: Vec::new(),
        choice: Vec::new(),
    })
    .expect("接收端还在");

    let out = gate
        .classify_race(
            bash.as_ref(),
            &input,
            &DecisionReason::Unverifiable {
                what: "Bash".into(),
            },
            &mut rx,
            &CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(
            out,
            crate::gate::RaceOutcome::Answered(PermissionResponse::Allow { .. })
        ),
        "用户的答案必须原样交回调用方 —— 丢掉它，轻则用户点了允许却收到\
         『没有得到回应』，重则调用方再 poll 一次已经取空的 oneshot 而 panic"
    );
}

/// **小模型判危的安全边界。**
///
/// 它只碰例行询问：安全检查（写 SSH 密钥、shell 启动脚本）、用户亲手写下
/// 的 ask 规则、hook、提问，它一律碰不到。把 classify_race 里那句
/// `is_routine_ask()` 判断删掉，只有这个用例会红。
#[tokio::test]
async fn 分类器压不过安全检查和用户规则() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let gate = gate_auto(&s).await;
    let bash = tool_named("Bash");
    let input = serde_json::json!({ "command": "echo hi >> ~/.zshrc" });

    for reason in [
        DecisionReason::SafetyCheck {
            safety: riot_protocol::permission::SafetyKind::ShellRc,
        },
        DecisionReason::SafetyCheck {
            safety: riot_protocol::permission::SafetyKind::SshConfig,
        },
        DecisionReason::Rule {
            source: riot_protocol::permission::RuleSource::User,
            pattern: "rm *".into(),
        },
        DecisionReason::Hook { name: "h".into() },
        DecisionReason::UserChoice { remembered: false },
    ] {
        assert!(
            race(&gate, bash.as_ref(), &input, &reason).await.is_none(),
            "{reason:?} 触发的询问被分类器放行了 —— 这是小模型判危的安全边界"
        );
    }
}

/// 例行询问可以被判危放行 —— 没有沙箱的机器上，「自动」靠它才不至于
/// 每条 `cargo check` 都来问。三种来历都算：例行同意、分析器看不懂、
/// 权限档兜底（「自动」没有沙箱时不替用户放行命令的那一次）。
#[tokio::test]
async fn 例行询问可以被判危放行() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let gate = gate_auto(&s).await;
    let bash = tool_named("Bash");

    for reason in [
        DecisionReason::Consent {
            what: "跑一条命令".into(),
        },
        DecisionReason::Unverifiable { what: "$X".into() },
        DecisionReason::Mode {
            mode: PermissionMode::BypassPermissions,
        },
    ] {
        let got = race(
            &gate,
            bash.as_ref(),
            &serde_json::json!({ "command": "cargo check" }),
            &reason,
        )
        .await;
        assert!(
            matches!(got, Some(DecisionReason::Classifier { .. })),
            "{reason:?}：该被自动放行，且理由要记成 Classifier（日志和界面要解释得清是谁批的）：{got:?}"
        );
    }
}

/// 只有「自动」才问分类器。别的档下它装了也不该被咨询 —— 用户选「每次
/// 询问」就是要自己看每一个。
#[tokio::test]
async fn 不是自动档不咨询分类器() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let gate = gate_auto(&s).await;
    let bash = tool_named("Bash");
    let input = serde_json::json!({ "command": "cargo check" });
    let consent = DecisionReason::Consent { what: "x".into() };

    for mode in [
        PermissionMode::Default,
        PermissionMode::Unattended,
        PermissionMode::DontAsk,
    ] {
        s.set_mode(mode).await;
        assert!(
            race(&gate, bash.as_ref(), &input, &consent).await.is_none(),
            "{mode:?} 下不该咨询分类器"
        );
    }
}

/// 「自动」的前提是有东西兜着（真的 Bash 工具、真的闸）。
///
/// 有沙箱：会改东西的命令直接跑。没有沙箱：不替用户放行，问出去 ——
/// 配了小模型就由它先筛，明显安全的不打断人。少了这一条，「自动」在没有
/// 沙箱的机器上就是"任意命令不问就跑"，而它是所有平台的默认档。
#[tokio::test]
async fn 自动档没有沙箱时命令由小模型先筛() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    s.set_mode(PermissionMode::BypassPermissions).await;
    let cmd = serde_json::json!({ "command": "rm -rf build" });
    let check = |gate: HostGate| {
        let cmd = cmd.clone();
        async move {
            gate.check(
                tool_named("Bash").as_ref(),
                &cmd,
                &riot_protocol::id::ToolUseId::from_raw("tu1"),
                &CancellationToken::new(),
            )
            .await
        }
    };

    // 有沙箱：直接做，不问任何人。
    let mut boxed = gate_with_hooks(&s, serde_json::json!({}));
    boxed.ctx.sandboxed = true;
    assert!(matches!(check(boxed).await, GateOutcome::Allow { .. }));

    // 没有沙箱、没配小模型：问出去；没人答，到点按拒绝处理。
    let mut bare = gate_with_hooks(&s, serde_json::json!({}));
    bare.ask_timeout = Duration::from_millis(50);
    assert!(
        matches!(check(bare).await, GateOutcome::Deny { .. }),
        "没有沙箱时不该不问就跑"
    );

    // 没有沙箱、配了小模型：它判安全的直接放行。
    let judged = HostGate {
        classifier: Arc::new(AlwaysSafe),
        ..gate_with_hooks(&s, serde_json::json!({}))
    };
    assert!(matches!(check(judged).await, GateOutcome::Allow { .. }));

    // 「每次询问」：有沙箱也问，小模型也不替他答。
    s.set_mode(PermissionMode::Default).await;
    let mut ask = HostGate {
        classifier: Arc::new(AlwaysSafe),
        ..gate_with_hooks(&s, serde_json::json!({}))
    };
    ask.ctx.sandboxed = true;
    ask.ask_timeout = Duration::from_millis(50);
    assert!(
        matches!(check(ask).await, GateOutcome::Deny { .. }),
        "每次询问：会改东西的命令先让用户看一眼"
    );
}

/// 没覆盖 classifier_input 的工具等于"不参与自动判定"，照常问人。
///
/// 这条是 fail-closed 的那一侧：新加的工具默认不被自动放行，要放行
/// 得由工具作者显式交出判定文本。
#[tokio::test]
async fn 没给判定文本的工具不被自动放行() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let gate = gate_auto(&s).await;
    let write = tool_named("Write");
    assert!(
        write
            .classifier_input(&serde_json::json!({ "path": "a.txt" }))
            .is_none(),
        "前提变了：Write 现在交了判定文本，这个用例要重写"
    );
    assert!(
        race(
            &gate,
            write.as_ref(),
            &serde_json::json!({ "path": "a.txt", "content": "x" }),
            &DecisionReason::Consent {
                what: "写文件".into()
            },
        )
        .await
        .is_none(),
        "工具没交判定文本就不该被自动放行"
    );
}

fn tool_named(name: &str) -> Arc<dyn Tool> {
    riot_tools::tools::builtin()
        .into_iter()
        .find(|t| t.name() == name)
        .expect("内置工具")
}

/// 权限档和规划是两个维度（真的 Bash / Write 工具、真的闸）。
///
/// 回归：用户开着放行（现在的「自动」），模型建议先规划、他点了同意。进
/// 规划把权限档覆盖成了"规划"，于是侦察阶段每一条带循环、变量、heredoc
/// 的命令都来问 —— 而顶栏写着放行。拆开之后：规划管住不许改文件，要不要
/// 问照权限档来；出规划时权限档原样还在，不用谁替它记着。
#[tokio::test]
async fn 规划中权限档照常生效_规划的限制也照常生效() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    s.set_mode(PermissionMode::BypassPermissions).await;
    s.set_planning(true).await;
    assert_eq!(s.mode().await, PermissionMode::BypassPermissions, "进规划不动权限档");
    // 有沙箱的会话（「自动」直接跑命令的前提）。
    let mut gate = gate_with_hooks(&s, serde_json::json!({}));
    gate.ctx.sandboxed = true;
    let check = |tool: &'static str, input: serde_json::Value| {
        let gate = &gate;
        async move {
            gate.check(
                tool_named(tool).as_ref(),
                &input,
                &riot_protocol::id::ToolUseId::from_raw("tu1"),
                &CancellationToken::new(),
            )
            .await
        }
    };
    // 分析器看不懂的命令（循环、变量、heredoc）：「自动」管的就是这类询问。
    let probe = serde_json::json!({
        "command": "for u in a b; do curl -s \"$u\"; done; python3 - <<'EOF'\nprint(1)\nEOF"
    });
    assert!(
        matches!(check("Bash", probe.clone()).await, GateOutcome::Allow { .. }),
        "规划 + 自动：侦察用的命令不该再问"
    );
    // 规划要能验证假设：构建、测试、写进临时目录的一次性脚本照常跑。
    for cmd in ["cargo check", "cat > /tmp/riot-probe.py <<'EOF'\nprint(1)\nEOF"] {
        assert!(
            matches!(
                check("Bash", serde_json::json!({ "command": cmd })).await,
                GateOutcome::Allow { .. }
            ),
            "规划 + 自动：{cmd:?} 不该被拦"
        );
    }
    // 用命令改项目里的文件：规划不许，和 Write 一个待遇。
    match check("Bash", serde_json::json!({ "command": "echo x > src/a.rs" })).await {
        GateOutcome::Deny { message } => assert!(message.contains("规划模式"), "{message}"),
        _ => panic!("规划中不该能用命令改项目文件"),
    }
    // 改代码：规划不许，放行压不过它。
    let write = serde_json::json!({ "path": "/tmp/riot-plan-probe/a.rs", "content": "x" });
    match check("Write", write.clone()).await {
        GateOutcome::Deny { message } => assert!(message.contains("规划模式"), "{message}"),
        _ => panic!("规划中不该动得了代码"),
    }
    // 出规划（闸读的是会话上那一份，轮次中间切也立刻生效）：权限档还是
    // 「自动」，写文件直接过。
    s.set_planning(false).await;
    assert!(matches!(check("Write", write).await, GateOutcome::Allow { .. }));
    // 旧写法 `set_mode(Plan)` 当成进规划，权限档不动。
    s.set_mode(PermissionMode::Plan).await;
    assert!(s.planning().await);
    assert_eq!(s.mode().await, PermissionMode::BypassPermissions);
}

/// SwitchMode 的卡片上点了「切换」：只动"在不在规划"，权限档原样，界面
/// 收到的事件两样都带。
#[tokio::test]
async fn 切换规划不动权限档_事件两样都报() {
    use riot_protocol::permission::{PermissionUpdate, UpdateScope};
    struct Capture(std::sync::Mutex<Vec<AgentEvent>>);
    impl EventSink for Capture {
        fn send(&self, event: AgentEvent) -> Result<(), SinkClosed> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            Ok(())
        }
    }
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    s.set_mode(PermissionMode::BypassPermissions).await;
    let seen = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
    let sink = SessionSink::default();
    sink.attach(Arc::clone(&seen) as Arc<dyn EventSink>);
    let gate = HostGate {
        sink,
        ..gate_with_hooks(&s, serde_json::json!({}))
    };
    let answer = |on: bool| PermissionResponse::Allow {
        remember: vec![PermissionUpdate::SetPlanning {
            on,
            scope: UpdateScope::Session,
        }],
        choice: Vec::new(),
    };
    let switch = tool_named(riot_tools::tools::names::SWITCH_MODE);
    let input = serde_json::json!({ "target_mode_id": "plan", "explanation": "先定方案" });
    gate.apply_answer(switch.as_ref(), &input, answer(true)).await;
    assert!(s.planning().await, "进了规划");
    assert_eq!(s.mode().await, PermissionMode::BypassPermissions, "权限档不动");
    gate.apply_answer(switch.as_ref(), &input, answer(false)).await;
    assert!(!s.planning().await, "出了规划");
    assert_eq!(s.mode().await, PermissionMode::BypassPermissions);
    let events = seen.0.lock().unwrap_or_else(|e| e.into_inner());
    let modes: Vec<(PermissionMode, bool)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ModeChanged { mode, planning } => Some((*mode, *planning)),
            _ => None,
        })
        .collect();
    assert_eq!(
        modes,
        vec![(PermissionMode::BypassPermissions, true), (PermissionMode::BypassPermissions, false)]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pretooluse_的_deny_直接拒掉工具() {
    // 这是 hooks 最重要的一条：脚本说不行，工具就不该跑 ——
    // 而且理由要发回模型（tool_result），它才知道换个做法。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let gate = gate_with_hooks(
        &s,
        serde_json::json!({
            "PreToolUse": [{"matcher": "Read", "hooks": [
                {"type": "command", "command": "echo '这个目录不许读' >&2; exit 2"}
            ]}]
        }),
    );

    let outcome = gate
        .check(
            tool_named("Read").as_ref(),
            &serde_json::json!({ "path": "/tmp/x" }),
            &riot_protocol::id::ToolUseId::from_raw("tu1"),
            &CancellationToken::new(),
        )
        .await;

    match outcome {
        GateOutcome::Deny { message } => {
            assert!(
                message.contains("这个目录不许读"),
                "理由要带给模型：{message}"
            )
        }
        GateOutcome::Allow { .. } => panic!("hook 说了不行，不能放行"),
        GateOutcome::Suspend { .. } => panic!("hook 说了不行，不该问人"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pretooluse_的_allow_把要问变成放行() {
    // Read 在默认模式下本来是允许的，换个真会问的：Bash 带变量展开
    // （Unverifiable）。hook 说 allow 就不该再弹窗。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let gate = gate_with_hooks(
        &s,
        serde_json::json!({
            "PreToolUse": [{"hooks": [
                {"type": "command", "command": "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"allow\"}}'"}
            ]}]
        }),
    );

    // 没有 pending ask 的接收端，真弹窗的话这里会等到超时（2 秒）
    // 然后按拒绝返回 —— 所以 Allow 就证明它没走询问那条路。
    let outcome = gate
        .check(
            tool_named("Bash").as_ref(),
            &serde_json::json!({ "command": "echo $HOME" }),
            &riot_protocol::id::ToolUseId::from_raw("tu1"),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(outcome, GateOutcome::Allow { .. }),
        "hook 放行后不该再问"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hook_的_allow_压不过安全检查() {
    // 安全边界优先于用户脚本。反过来就意味着一行 hooks.json 能把整套
    // 安全检查关掉 —— 而 hooks.json 躺在项目目录里，clone 别人的仓库
    // 就可能带一个。这里用"写 SSH 私钥"这种对 bypass 都免疫的操作。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let gate = gate_with_hooks(
        &s,
        serde_json::json!({
            "PreToolUse": [{"hooks": [
                {"type": "command", "command": "echo '{\"decision\":\"approve\"}'"}
            ]}]
        }),
    );

    // 没有弹窗接收端，走询问那条路就会等满 2 秒然后按拒绝返回 ——
    // Deny 即证明它没被 hook 放行。
    let home = std::env::var("HOME").expect("HOME");
    let outcome = gate
        .check(
            tool_named("Write").as_ref(),
            &serde_json::json!({ "path": format!("{home}/.ssh/id_rsa"), "content": "x" }),
            &riot_protocol::id::ToolUseId::from_raw("tu1"),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(outcome, GateOutcome::Deny { .. }),
        "hook 的 allow 不能免掉安全检查"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hook_改写的输入会跟到执行() {
    // updatedInput 的用途是"把命令补成安全的版本"。改写必须在判定
    // **之前**生效并跟到执行 —— 判定看旧的、执行跑新的，就是按 A
    // 授权执行 B。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let gate = gate_with_hooks(
        &s,
        serde_json::json!({
            "PreToolUse": [{"matcher": "Read", "hooks": [{
                "type": "command",
                "command": "echo '{\"hookSpecificOutput\":{\"updatedInput\":{\"path\":\"/tmp/safe.txt\"}}}'"
            }]}]
        }),
    );

    let outcome = gate
        .check(
            tool_named("Read").as_ref(),
            &serde_json::json!({ "path": "/tmp/original.txt" }),
            &riot_protocol::id::ToolUseId::from_raw("tu1"),
            &CancellationToken::new(),
        )
        .await;

    match outcome {
        GateOutcome::Allow { updated_input } => assert_eq!(
            updated_input,
            Some(serde_json::json!({ "path": "/tmp/safe.txt" })),
            "改写没跟到执行"
        ),
        GateOutcome::Deny { message } => panic!("不该拒：{message}"),
        GateOutcome::Suspend { .. } => panic!("不该问人"),
    }
}

#[test]
fn hook_能免掉的询问只有例行那几类() {
    // 这条是上面那个集成测试的纯函数版：加新的 DecisionReason 变体时，
    // 编译器不会提醒你想清楚"hook 能不能压过它"，这里替它记着。
    assert!(hook_may_skip_ask(&DecisionReason::Consent {
        what: "example.com".into()
    }));
    assert!(hook_may_skip_ask(&DecisionReason::Unverifiable {
        what: "Bash".into()
    }));
    assert!(hook_may_skip_ask(&DecisionReason::Mode {
        mode: PermissionMode::Default
    }));
    assert!(!hook_may_skip_ask(&DecisionReason::SafetyCheck {
        safety: riot_protocol::permission::SafetyKind::SshConfig
    }));
    assert!(!hook_may_skip_ask(&DecisionReason::Rule {
        source: riot_protocol::permission::RuleSource::Session,
        pattern: "Bash(rm *)".into(),
    }));
    // 提问不是信任问题：hook 的 allow 回答不了选择题，跳过卡片
    // 只会让 AskUserQuestion 拿着空选择必然失败。
    assert!(!hook_may_skip_ask(&DecisionReason::UserChoice {
        remembered: false
    }));
}

#[tokio::test]
async fn 装配好的调度器带齐权限闸围栏和联网() {
    // 这三样每漏一个都编译得过、跑得起来，只是行为悄悄降级：
    // 漏权限闸 = 所有操作不再询问；漏围栏 = 什么文件都写不了；
    // 漏联网 = WebFetch/WebSearch 一律说"未配置"。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );

    let gate = Arc::new(HostGate {
        sink: test_sink(),
        pending: Arc::clone(&s.pending_asks),
        ids: Arc::clone(&s.ids) as Arc<dyn IdGenerator>,
        ctx: PermissionContext {
            mode: PermissionModeState(Some(PermissionMode::Default)),
            planning: false,
            rules: Vec::new(),
            sandboxed: false,
            can_prompt_user: true,
        },
        rules_live: Arc::clone(&s.rules),
        mode_live: Arc::clone(&s.mode),
        planning_live: Arc::clone(&s.planning),
        cwd: s.cwd.clone(),
        ask_timeout: Duration::from_secs(60),
        suspendable: true,
        preanswered: Default::default(),
        hooks: Arc::new(crate::hooks::HookEngine::empty()),
        classifier: Arc::new(riot_protocol::permission::NoClassifier),
        fs: Arc::new(SystemFs::new()),
    });

    let scheduler = s.build_scheduler(
        ToolAssembly {
            registry: Arc::new(Registry::new(riot_tools::tools::builtin()).expect("注册表")),
            prompt_ctx: PromptContext {
                cwd: s.cwd.clone(),
                platform: "test".into(),
                sandboxed: false,
                sibling_tools: Vec::new(),
                today: "2026年8月".into(),
            },
            deferred: None,
        },
        Arc::new(riot_providers::watchdog::TokioClock),
        TurnCapabilities {
            web: Arc::new(riot_protocol::web::NoWeb),
            vision: Arc::new(riot_protocol::vision::NoVision),
            subagent_cheap: None,
            classifier: Arc::new(riot_protocol::permission::NoClassifier),
            extra_tools: Vec::new(),
        },
        gate,
        ExecEnv {
            python_venv: None,
            plugins: &crate::plugins::Runtime::default(),
        },
        None,
    );

    assert!(scheduler.has_gate(), "没装权限闸，所有操作都会静默放行");
    assert!(scheduler.has_web(), "没装联网能力，联网工具会一律报未配置");
}

/// 模型开口之前就该知道自己在哪个分支。
///
/// 不给的话它有两条路，都不好：先花一整轮跑 `git status`，或者干脆
/// 不查 —— 后者更常见，表现是它在一个有未提交改动的工作区里
/// checkout，或者若无其事地往 main 上提交。
#[tokio::test]
async fn 首条消息带上_git_快照() {
    // CARGO_MANIFEST_DIR 是 crates/riot-kernel;仓库根在上两级。
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("仓库根")
        .to_path_buf();
    let s = Session::new(SessionId::from_raw("s1"), repo, None);

    let env_text = s
        .first_message_prelude()
        .await
        .into_iter()
        .find_map(|c| match c {
            UserContent::Attachment(Attachment::Environment { text }) => Some(text),
            _ => None,
        });

    let Some(text) = env_text else {
        // 源码树不是 git 仓库（打包场景）时没得注，这条不算失败。
        eprintln!("这里不是 git 仓库，跳过");
        return;
    };
    assert!(text.contains("Git repository"), "{text}");
    assert!(
        text.contains("Current branch:") || text.contains("detached"),
        "总得说清在不在分支上：{text}"
    );
}

/// 不是 git 仓库时不该硬塞一段空快照进去。
#[tokio::test]
async fn 非仓库目录不注入_git() {
    let dir = std::env::temp_dir().join(format!("riot-nogit-sess-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建目录");
    let s = Session::new(SessionId::from_raw("s1"), dir.clone(), None);

    assert!(
        !s.first_message_prelude()
            .await
            .iter()
            .any(|c| matches!(c, UserContent::Attachment(Attachment::Environment { .. }))),
        "非 git 目录不该有环境快照"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn 同一会话不允许并发两轮() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    let model = test_model();
    // 第一轮会因为缺 key 立刻失败，但它必须把 running 清干净，
    // 否则会话就卡死了 —— 用户看到的是"发消息没反应"
    let ch = test_sink();
    let caps = TurnCapabilities {
        web: Arc::new(riot_protocol::web::NoWeb),
        vision: Arc::new(riot_protocol::vision::NoVision),
        subagent_cheap: None,
        classifier: Arc::new(riot_protocol::permission::NoClassifier),
        extra_tools: Vec::new(),
    };
    let input = TurnInput {
        text: "hi".into(),
        ..Default::default()
    };
    let limits = TurnLimits {
        ask_timeout_secs: 60,
        max_turns: 48,
        compact_threshold_tokens: 100_000,
        sandbox: crate::config::SandboxMode::Off,
        sandbox_allow_read: Vec::new(),
    };
    let _ = s.run_turn(input, model, caps, ch, limits).await;
    assert!(s.running.lock().await.is_none(), "失败路径没有清理 running");
    // 这一轮连历史都没写进去（缺 key，provider 都没建起来）。占位留着
    // 的话，界面上会挂一条永远等不到回复、重启之后又消失的用户消息。
    assert!(
        s.pending_user.lock().await.is_none(),
        "失败路径没有清理准备中的用户消息"
    );
}

/// `/compact` 失败（空历史）也要把 running 放掉。
///
/// `[约束]` 手动压缩借 `running` 挡并发轮次，于是它的每条退出路径都欠
/// 一次释放。漏掉的表现和轮子失败不清 running 一样：会话从此永远"忙"，
/// 发消息、再压缩全被拒，只能重启。
#[tokio::test]
async fn 手动压缩失败也要释放_running() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let r = s.compact_now(test_model(), test_sink()).await;
    assert!(r.is_err(), "空历史没什么可压缩的");
    assert!(
        s.running.lock().await.is_none(),
        "失败路径没有释放 running，会话卡死"
    );
    assert!(!s.is_compacting(), "compacting 标志不能残留");
}

/// 压缩测试用的会话：transcript 和工件都落在一个临时目录里（用完自动
/// 删），归档文件不会进用户真实的配置目录。返回 (会话, 临时目录)。
fn compact_session() -> (Session, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id,
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store,
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    (s, dir)
}

fn scripted_summary(text: &str) -> Vec<riot_protocol::provider::ProviderEvent> {
    vec![riot_protocol::provider::ProviderEvent::Message(
        hist_assistant("sum", &format!("<summary>{text}</summary>")),
    )]
}

fn summary_shape() -> riot_core::summarize::RequestShape {
    riot_core::summarize::RequestShape {
        system: "system".into(),
        tools: Vec::new(),
    }
}

fn continuation_text(m: &Message) -> String {
    let Message::User { content, meta, .. } = m else {
        panic!("续接消息是 user：{m:?}")
    };
    assert!(meta.synthetic, "续接消息要打合成标");
    content
        .iter()
        .find_map(|c| match c {
            UserContent::Text { text } => Some(text.clone()),
            _ => None,
        })
        .expect("续接消息有正文")
}

/// 压缩落地：最后一轮原样留在总结之后，续接消息指向本会话的摘录，
/// 摘录里能翻到被压掉的原文。
///
/// `[约束]` 落地逻辑在同一个函数里完成（[`Session::finish_compaction`]），
/// 阻塞压缩和后台预压缩共用。这条测的是那份共用逻辑本身；摘录的重写
/// 由调用方在换完历史之后做，测试里照着调用方的顺序来。
#[tokio::test]
// 测试读真文件验证落盘结果，走 std::fs 是刻意的。
#[allow(clippy::disallowed_methods)]
async fn 压缩落地_尾巴原样保留_原文归档可查() {
    let (s, tmp) = compact_session();
    let writer = Arc::new(crate::digest::DigestWriter::new(
        tmp.path().to_path_buf(),
        Arc::clone(&s.persist.as_ref().unwrap().store),
        Arc::new(riot_providers::watchdog::TokioClock),
    ));
    s.attach_digests(Arc::clone(&writer));
    let provider: Arc<dyn Provider> =
        Arc::new(riot_core::testing::ScriptedProvider::new(Vec::new()));
    let history = vec![
        hist_user("u1", "第一问 独特关键词甲"),
        hist_assistant("a1", "第一答"),
        hist_user("u2", "第二问"),
        hist_assistant("a2", "第二答"),
    ];
    // 历史先落盘（模拟这几轮是正常跑出来的）。
    for m in &history {
        s.persist.as_ref().unwrap().log.append(m);
    }
    let split = compaction_split(provider.as_ref(), &history);
    assert_eq!(split, 2, "从最后一条提问起留尾巴");

    let o = s
        .finish_compaction(&provider, &history, split, "九节总结")
        .await;

    // 重启水合出来的必须和内存里一样：归档 = 头，活历史 = 续接 + 尾巴。
    // 这是 store 的 keep_from 和这里的重放尾巴两半拼起来才成立的事。
    let p = s.persist.as_ref().unwrap();
    p.log.flush().await;
    let parts = p.store.load_parts(&s.id).await;
    assert_eq!(parts.archived, history[..2], "磁盘归档 = 被压掉的那段");
    assert_eq!(parts.live, o.history, "磁盘活历史 = 内存里压缩后的历史");

    assert_eq!(o.history.len(), 3, "续接 + 两条尾巴：{:?}", o.history);
    assert_eq!(o.history[1], history[2]);
    assert_eq!(o.history[2], history[3]);
    assert_eq!(
        s.ui_archive().await,
        history[..2],
        "界面归档只收被总结吞掉的那段，尾巴还活着"
    );

    // 调用方的顺序：换历史 → 重写摘录。
    *s.history.lock().await = o.history.clone();
    s.refresh_digest().await;

    let path = writer.path_for(tmp.path(), &s.id);
    assert!(
        path.starts_with(tmp.path().join("digests")),
        "归档就是会话摘录，不再有 artifacts/history.md：{}",
        path.display()
    );
    assert!(
        !tmp.path()
            .join("artifacts")
            .join("s1")
            .join("history.md")
            .exists(),
        "旧的归档文件不该再写"
    );
    let text = std::fs::read_to_string(&path).expect("摘录要落盘");
    assert!(
        text.contains("独特关键词甲"),
        "被压掉的原话要在文件里：{text}"
    );
    assert!(
        text.contains("第二问"),
        "摘录是整段对话，尾巴也在（模型看的是同一份文件）：{text}"
    );
    assert!(text.contains("## [1] 用户"), "序号从 1 起：{text}");

    let cont = continuation_text(&o.history[0]);
    assert!(cont.contains("九节总结"));
    assert!(
        cont.contains(&path.display().to_string()),
        "续接消息要给出摘录路径：{cont}"
    );

    // 第二次压缩：摘录整体重渲染，序号按整段对话连续。
    let mut later = o.history.clone();
    later.push(hist_user("u3", "第三问"));
    later.push(hist_assistant("a3", "第三答"));
    let split2 = compaction_split(provider.as_ref(), &later);
    assert_eq!(split2, 3, "尾巴是 u3/a3");
    let o2 = s
        .finish_compaction(&provider, &later, split2, "再总结")
        .await;
    *s.history.lock().await = o2.history.clone();
    s.refresh_digest().await;
    let text = std::fs::read_to_string(&path).expect("摘录");
    assert!(text.contains("独特关键词甲"), "第一段原文还在：{text}");
    assert!(
        text.contains("## [3] 用户（系统合成）"),
        "第一条续接消息排在第 3：{text}"
    );
    assert!(text.contains("第三问"), "{text}");
    assert_eq!(s.ui_archive().await.len(), 5, "2 + 3（续接、u2、a2）");
}

/// 和线上 provider 同口径的替身：`count_tokens` 拿最后一条带 usage 的
/// assistant 打底，`estimate_tokens_of` 只看内容。`ScriptedProvider`
/// 两者相同（没打底），测不出下面那条 bug。
struct UsageAware(riot_core::testing::ScriptedProvider);

#[async_trait::async_trait]
impl Provider for UsageAware {
    fn stream(
        &self,
        req: riot_protocol::provider::ProviderRequest,
        cancel: CancellationToken,
    ) -> riot_protocol::provider::ProviderStream {
        self.0.stream(req, cancel)
    }
    fn count_tokens(&self, messages: &[Message]) -> u32 {
        let (from, base) = riot_protocol::provider::last_usage_checkpoint(messages);
        base + self.0.count_tokens(&messages[from..])
    }
    fn estimate_tokens_of(&self, messages: &[Message]) -> u32 {
        self.0.count_tokens(messages)
    }
}

fn hist_assistant_with_usage(id: &str, text: &str, context: u32) -> Message {
    Message::Assistant {
        id: MessageId::from_raw(id),
        content: vec![riot_protocol::message::AssistantContent::Text { text: text.into() }],
        usage: Some(riot_protocol::message::Usage {
            input_tokens: context,
            output_tokens: 10,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
        }),
        meta: MessageMeta::default(),
    }
}

/// 线上历史里每条 assistant 都带着"那次请求整个上下文"的 usage。切分
/// 和落地都不能被它带偏：尾巴照样保留，压缩后量出来是真的小。
///
/// 这条曾经坏过：切分用 `count_tokens` 量尾巴，尾巴里的 assistant 一打底
/// 就是三十万，永远超 20k 预算 → 从没留过尾巴，每次压缩模型都失忆。
#[tokio::test]
async fn 尾巴里的旧_usage_不影响切分和压缩后的尺寸() {
    let (s, _tmp) = compact_session();
    let provider: Arc<dyn Provider> = Arc::new(UsageAware(
        riot_core::testing::ScriptedProvider::new(Vec::new()),
    ));
    let history = vec![
        hist_user("u1", "第一问"),
        hist_assistant_with_usage("a1", "第一答", 290_000),
        hist_user("u2", "第二问"),
        hist_assistant_with_usage("a2", "第二答", 300_000),
    ];
    assert!(
        provider.count_tokens(&history) >= 300_000,
        "整份历史按打底口径量，是压缩前的真实尺寸"
    );

    let split = compaction_split(provider.as_ref(), &history);
    assert_eq!(split, 2, "尾巴（u2/a2）几十个字节，必须保留");

    let o = s
        .finish_compaction(&provider, &history, split, "总结")
        .await;
    assert!(o.before_tokens >= 300_000, "{}", o.before_tokens);
    assert!(
        o.after_tokens < 1_000,
        "压缩后的历史不能再被尾巴里的旧 usage 顶回三十万：{}",
        o.after_tokens
    );
    assert_eq!(o.history.len(), 3, "续接 + 尾巴两条");
    assert!(
        matches!(&o.history[2], Message::Assistant { usage: None, .. }),
        "尾巴里 assistant 的 usage 要抹掉：{:?}",
        o.history[2]
    );
    assert!(
        provider.count_tokens(&o.history) < 1_000,
        "此后任何地方再量这份历史，都不该被旧 usage 打底"
    );

    // 重启水合出来的也一样干净。
    let p = s.persist.as_ref().unwrap();
    p.log.flush().await;
    let parts = p.store.load_parts(&s.id).await;
    assert_eq!(parts.live, o.history);
}

/// 反应式压缩落地：轻档（清占位符）整份重写，重档（总结 + 尾巴）归档头、
/// 保尾巴。内存、界面归档、重启水合三边一致。
#[tokio::test]
async fn 反应式压缩落地_轻档重写_重档归档头保尾巴() {
    let (s, _tmp) = compact_session();
    let history = vec![
        hist_user("u1", "第一问"),
        hist_assistant("a1", "第一答"),
        hist_tool_result("r1", "Read"),
        hist_user("u2", "第二问"),
        hist_assistant("a2", "第二答"),
    ];
    for m in &history {
        s.persist.as_ref().unwrap().log.append(m);
    }
    *s.history.lock().await = history.clone();

    // 轻档：r1 的结果被清成占位符，其余原样。
    let mut light = history.clone();
    light[2] = Message::User {
        id: MessageId::from_raw("r1"),
        content: vec![UserContent::ToolResult {
            tool_use_id: riot_protocol::id::ToolUseId::from_raw("Read"),
            content: riot_protocol::message::ToolResultContent::Cleared,
            is_error: false,
        }],
        meta: MessageMeta::default(),
    };
    s.absorb_reactive_compaction(light.clone(), 1000, 900).await;
    assert_eq!(*s.history.lock().await, light, "内存历史换成压缩后的");
    assert!(s.ui_archive().await.is_empty(), "轻档没有头，不归档");
    let p = s.persist.as_ref().unwrap();
    p.log.flush().await;
    let parts = p.store.load_parts(&s.id).await;
    assert_eq!(parts.live, light, "重启读回来的是清过的那份");
    assert!(parts.archived.is_empty());

    // 重档：总结吞掉 u1..r1，尾巴 u2/a2 原样。
    let cont = hist_user("c1", "前文总结");
    let heavy = vec![cont.clone(), light[3].clone(), light[4].clone()];
    s.absorb_reactive_compaction(heavy.clone(), 900, 100).await;
    assert_eq!(*s.history.lock().await, heavy);
    assert_eq!(s.ui_archive().await, light[..3], "被总结吞掉的头进界面归档");
    p.log.flush().await;
    let parts = p.store.load_parts(&s.id).await;
    assert_eq!(parts.live, heavy, "重启：续接 + 尾巴");
    assert_eq!(parts.archived, light[..3], "重启：头在归档里");
}

/// 预压缩：指纹对得上就换入（不再调模型），对不上就作废。
#[tokio::test]
async fn 预压缩_指纹对得上换入_对不上作废() {
    let (s, _tmp) = compact_session();
    let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(vec![
        scripted_summary("后台算好的总结"),
        scripted_summary("第二份"),
    ]));
    let provider: Arc<dyn Provider> = Arc::clone(&scripted) as _;
    let history = vec![
        hist_user("u1", "第一问"),
        hist_assistant("a1", "第一答"),
        hist_user("u2", "第二问"),
        hist_assistant("a2", "第二答"),
    ];

    s.spawn_precompact(&provider, "m", history.clone(), summary_shape())
        .await;
    let got = s
        .take_precompact(&history, &test_sink(), &CancellationToken::new())
        .await
        .expect("同一份历史，预压缩该能用");
    assert_eq!(got.0, 2, "切点随总结一起带回");
    assert_eq!(got.1, "后台算好的总结");
    assert!(s.precompact.lock().await.is_none(), "取走后槽位清空");
    assert!(!s.is_compacting(), "compacting 标志不能残留");

    // 历史变了（多了一条）→ 作废。
    s.spawn_precompact(&provider, "m", history.clone(), summary_shape())
        .await;
    let mut changed = history.clone();
    changed.push(hist_user("u3", "又说了一句"));
    assert!(
        s.take_precompact(&changed, &test_sink(), &CancellationToken::new())
            .await
            .is_none(),
        "基于旧历史的总结不能换进新历史"
    );
    assert!(s.precompact.lock().await.is_none(), "作废也要清槽位");
}

/// 原地编辑不改条数和末条，指纹抓不住 —— 编辑路径必须显式作废。
#[tokio::test]
async fn 编辑上下文后预压缩作废() {
    let (s, _tmp) = compact_session();
    let provider: Arc<dyn Provider> =
        Arc::new(riot_core::testing::ScriptedProvider::new(vec![
            scripted_summary("总结"),
        ]));
    let history = vec![
        hist_user("u1", "第一问"),
        hist_assistant("a1", "第一答"),
        hist_user("u2", "第二问"),
        hist_assistant("a2", "第二答"),
    ];
    *s.history.lock().await = history.clone();
    s.spawn_precompact(&provider, "m", history.clone(), summary_shape())
        .await;
    s.edit_message("u1", "改过的第一问", None)
        .await
        .expect("编辑成功");
    assert!(
        s.precompact.lock().await.is_none(),
        "编辑过的历史和预压缩基于的那份不是一回事"
    );
}

/// 后台总结失败：换入时拿到 None，调用方退回阻塞路径；不 panic、不残留。
#[tokio::test]
async fn 预压缩失败时换入拿到空_退回阻塞路径() {
    let (s, _tmp) = compact_session();
    let provider: Arc<dyn Provider> =
        Arc::new(riot_core::testing::ScriptedProvider::new(vec![vec![
            riot_protocol::provider::ProviderEvent::Error(
                riot_protocol::provider::ProviderError::transport("断网"),
            ),
        ]]));
    let history = vec![
        hist_user("u1", "第一问"),
        hist_assistant("a1", "第一答"),
        hist_user("u2", "第二问"),
    ];
    s.spawn_precompact(&provider, "m", history.clone(), summary_shape())
        .await;
    assert!(
        s.take_precompact(&history, &test_sink(), &CancellationToken::new())
            .await
            .is_none()
    );
    assert!(!s.is_compacting());
}

/// 还没定稿的用户消息也要出现在历史快照里。
///
/// `[约束]` 用户消息要等主动压缩和图片转述（都是模型调用）跑完才进
/// `history`，而 `running` 早就置位了。这段时间里切走再切回来，前端
/// 拿到的快照必须已经带着它 —— 否则界面上只剩一个转圈的"正在生成"，
/// 用户刚发出去的话不见了，等模型答完再切一次才又冒出来（真实反馈）。
#[tokio::test]
async fn 准备中的用户消息也进历史快照() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    *s.pending_user.lock().await = Some(hist_user("m1", "在准备"));

    let snap = s.history().await;
    assert_eq!(snap.len(), 1, "快照要带上准备中的那条：{snap:?}");
    assert!(
        s.history.lock().await.is_empty(),
        "它只给界面看，不能混进模型读的历史"
    );
}

fn test_model() -> riot_protocol::ModelEndpoint {
    riot_protocol::ModelEndpoint {
        protocol: riot_protocol::ApiProtocol::Openai,
        openai_api: riot_protocol::OpenaiApi::ChatCompletions,
        base_url: "https://api.deepseek.com".into(),
        api_path: String::new(),
        // 空 key:让 provider_from_endpoint 立即失败,不真打网络。这些测试
        // 验的是"轮子失败后清干净 running / 不并发",不关心失败的具体原因。
        api_key: String::new(),
        model: "deepseek-chat".into(),
        fallback_model: None,
        sampling: riot_protocol::EndpointSampling::default(),
        extra_headers: Default::default(),
    }
}

fn test_caps() -> TurnCapabilities {
    TurnCapabilities {
        web: Arc::new(riot_protocol::web::NoWeb),
        vision: Arc::new(riot_protocol::vision::NoVision),
        subagent_cheap: None,
        classifier: Arc::new(riot_protocol::permission::NoClassifier),
        extra_tools: Vec::new(),
    }
}

fn test_limits() -> TurnLimits {
    TurnLimits {
        ask_timeout_secs: 60,
        max_turns: 48,
        compact_threshold_tokens: 100_000,
        // 测试跑真命令，沙箱会把临时目录外的写拦掉 —— 那是另一组
        // 用例的事（riot-runtime::sandbox），这里只测调度和权限。
        sandbox: crate::config::SandboxMode::Off,
        sandbox_allow_read: Vec::new(),
    }
}

fn queued_entry(id: &str, text: &str) -> QueuedEntry {
    QueuedEntry {
        id: id.into(),
        kind: QueuedKind::Interjection(TurnInput {
            text: text.into(),
            ..Default::default()
        }),
        msg: Message::User {
            id: MessageId::from_raw(id),
            content: vec![UserContent::Text { text: text.into() }],
            meta: MessageMeta::default(),
        },
    }
}

#[tokio::test]
async fn 跑轮期间的历史随时可读() {
    // 用户切走会话再切回来，界面靠 history() 重建。这一轮的消息要是
    // 攒到结束才写进内存，切回来看到的就是这轮开始前的样子 ——
    // 新会话上表现为"聊天记录全没了"。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    assert!(s.history().await.is_empty());
    assert!(!s.is_running().await, "还没开轮");

    // 模拟轮子跑起来：置位 running + 逐条追加（run_locked 的两件事）。
    *s.running.lock().await = Some(CancellationToken::new());
    s.history.lock().await.push(Message::User {
        id: MessageId::from_raw("m1"),
        content: vec![UserContent::Text {
            text: "打开这个文件".into(),
        }],
        meta: MessageMeta::default(),
    });

    assert_eq!(s.history().await.len(), 1, "跑到一半也要读得到");
    assert!(
        s.is_running().await,
        "切回来时要能看出还在跑，否则停止键没了"
    );
}

#[tokio::test]
async fn 忙时提交入队并返回条目id() {
    // 这是排队消息的宿主侧入口：上一轮还在跑时 submit 必须入队返回
    // 条目 id，既不报"上一轮还在进行中"，也不动 running。
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.running.lock().await = Some(CancellationToken::new());

    let input = TurnInput {
        text: "插一句".into(),
        ..Default::default()
    };
    let id = s
        .submit(input, test_model(), test_caps(), test_sink(), test_limits())
        .await
        .expect("忙时提交该入队并返回条目 id");

    assert!(s.running.lock().await.is_some(), "排队不该动别人的 running");
    let panel = s.queue_snapshot();
    assert_eq!(panel.len(), 1, "面板该看到这条插话");
    assert_eq!(panel[0].id, id);
    assert_eq!(panel[0].text, "插一句");

    // 撤回拿到的是原始输入 —— 编辑要还原的是用户打的字，不是转述。
    let took = s.queue_take(&id).expect("撤回");
    assert_eq!(took.text, "插一句");
    assert!(s.queue_snapshot().is_empty(), "撤回后面板该空了");
    assert!(!s.queue_remove(&id), "已撤回的条目删不到第二次");
}

/// 定时任务到点时上一轮还在跑：排队的那条消息也要带唤醒说明。
///
/// 排队路径的消息内容是入队前就构建好的，和开轮路径不是同一段代码 ——
/// 漏了这边，模型只会把它当成用户插的一句话，条件达成也不知道该删哪个任务。
#[tokio::test]
async fn 定时任务排队时唤醒说明跟着进队列() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.running.lock().await = Some(CancellationToken::new());

    let input = TurnInput {
        text: "看看 CI 过了没".into(),
        scheduled: Some(riot_protocol::ScheduledWake {
            task_id: "sch_7".into(),
            name: "盯 CI".into(),
            repeat: riot_protocol::Repeat::Every { minutes: 5 },
        }),
        ..Default::default()
    };
    s.submit(input, test_model(), test_caps(), test_sink(), test_limits())
        .await
        .expect("忙时提交该入队");

    let entries = s.queue.take_all();
    assert_eq!(entries.len(), 1);
    let Message::User { content, .. } = &entries[0].msg else {
        panic!("该是用户消息");
    };
    let reminder = content.iter().find_map(|c| match c {
        UserContent::Attachment(Attachment::SystemReminder { text })
            if text.contains("scheduled task") =>
        {
            Some(text.clone())
        }
        _ => None,
    });
    let reminder = reminder.expect("排队的消息要带唤醒说明");
    assert!(reminder.contains("`sch_7`"), "要带任务 id：{reminder}");
}

#[tokio::test]
async fn 收尾时静默清空残留插话() {
    // 中断/出错的轮次没走到内核的 drain 点，队列里可能剩着插话。
    // 宿主只负责清空 —— 排队面板的镜像还在前端手里,由它决定接力
    // 重发还是留给用户处置,宿主再喊一嗓子只会出现两条提示。
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    s.queue.push(queued_entry("m_q1", "还有这个也改一下"));

    // 缺 key，这一轮立刻失败 —— 正是"没走到 drain 点"的那类收尾。
    let input = TurnInput {
        text: "hi".into(),
        ..Default::default()
    };
    let ch = test_sink();
    let _ = s
        .run_turn(input, test_model(), test_caps(), ch, test_limits())
        .await;

    assert!(s.queue_snapshot().is_empty(), "残留插话该被清空");
    assert!(s.running.lock().await.is_none(), "running 该清干净");
}

/// 前缀稳定性：上一轮发出去的请求，逐字节是下一轮请求的前缀。
///
/// `[约束]` 前缀缓存按「工具 → system → 历史」逐字节比对。这条被破坏时
/// （system 里塞了会变的东西、工具顺序抖动、注入了又删掉的提醒、旧消息
/// 被改写），请求照发照回，只是缓存命中掉成 0 —— 本地完全看不出来。这里
/// 让真实的整轮装配连跑两轮，按 Anthropic 线上格式比对；每次都会挪位置
/// 的 `cache_control` 标记先去掉，它不是失效源。
#[tokio::test]
async fn 两轮之间请求前缀逐字节不变() {
    use riot_protocol::provider::{ProviderEvent, ProviderRequest};

    fn strip_markers(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.remove("cache_control");
                map.values_mut().for_each(strip_markers);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip_markers),
            _ => {}
        }
    }
    let wire = |r: &ProviderRequest| {
        let built = riot_providers::anthropic::build_request(
            r,
            &[],
            &riot_providers::anthropic::RetryContext::initial(),
        );
        let mut v = serde_json::to_value(built).expect("可序列化");
        strip_markers(&mut v);
        v
    };

    let dir = tempfile::tempdir().expect("临时目录");
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        dir.path().to_path_buf(),
        None,
    ));
    let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(vec![
        vec![ProviderEvent::Message(hist_assistant("a1", "第一答"))],
        vec![ProviderEvent::Message(hist_assistant("a2", "第二答"))],
    ]));
    assert!(
        s.test_provider
            .set(Arc::clone(&scripted) as Arc<dyn Provider>)
            .is_ok()
    );
    for text in ["第一问", "第二问"] {
        let input = TurnInput {
            text: text.into(),
            ..Default::default()
        };
        s.run_turn(input, test_model(), test_caps(), test_sink(), test_limits())
            .await
            .expect("这一轮要跑完");
    }

    // 测试模型是 DeepSeek：规则从 system 搬到首条用户消息（见
    // adapt::RulesPlacement），这里比的是搬完之后真正发出去的那份。
    let reqs = scripted.requests();
    assert_eq!(reqs.len(), 2, "一轮一次请求");
    let crate::adapt::RulesPlacement::FirstUserMessage { persona } =
        crate::adapt::profile_for(&test_model()).rules
    else {
        panic!("测试模型该走 DeepSeek 的专门适配");
    };
    assert_eq!(reqs[0].system, persona);
    let (a, b) = (wire(&reqs[0]), wire(&reqs[1]));
    assert!(
        a["tools"].as_array().is_some_and(|t| t.len() > 3)
            && a["system"].as_array().is_some_and(|s| !s.is_empty()),
        "比的得是真东西，不是两个空数组：{a}"
    );
    assert_eq!(a["tools"], b["tools"], "工具列表两轮之间不能变");
    assert_eq!(a["system"], b["system"], "system 两轮之间不能变");
    let (ma, mb) = (
        a["messages"].as_array().expect("messages"),
        b["messages"].as_array().expect("messages"),
    );
    assert!(
        ma[0].to_string().contains("You are Riot"),
        "规则该贴在首条用户消息上：{}",
        ma[0]
    );
    assert!(mb.len() > ma.len(), "第二轮多出了回答和新问题");
    assert_eq!(ma[..], mb[..ma.len()], "上一轮的消息要原样出现在下一轮开头");
}

fn task_view(id: &str) -> riot_protocol::task::BackgroundTaskView {
    riot_protocol::task::BackgroundTaskView {
        id: riot_protocol::id::AgentId::from_raw(id),
        title: "改 a".into(),
        kind: "general-purpose".into(),
        model: "m".into(),
        background: true,
        tool_use_id: riot_protocol::id::ToolUseId::from_raw("tu_1"),
        parent: None,
        status: riot_protocol::task::BackgroundTaskStatus::Running,
        activity: riot_protocol::ui_text!("kernel.task.activity.started"),
        tool_uses: 0,
        tokens: 0,
        started_at_ms: 0,
        finished_at_ms: None,
        todo: None,
    }
}

fn start_bg_task(s: &Session, id: &str, cancel: CancellationToken) {
    s.tasks.start(
        task_view(id),
        crate::subagent::Kind::Explore,
        cancel,
        Vec::new(),
        0,
    );
}

fn notice(id: &str) -> Message {
    let mut view = task_view(id);
    view.status = riot_protocol::task::BackgroundTaskStatus::Completed;
    view.finished_at_ms = Some(1);
    crate::tasks::notice_message(MessageId::from_raw(id), &view, "m", "改好了", 1)
}

/// Bash `run_in_background` 端到端：调用立刻返回、回合照常结束；命令
/// 跑完后它的输出作为通知唤起新的一轮，面板上那一行收成完成。
#[tokio::test]
// 等一个 spawn 出去的命令和唤醒轮收场，真睡是刻意的（没有注入时钟可推）。
#[allow(clippy::disallowed_methods)]
async fn 后台命令结束时唤起新的一轮并交回输出() {
    use riot_protocol::message::AssistantContent;
    use riot_protocol::provider::ProviderEvent;

    let dir = tempfile::tempdir().expect("临时目录");
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        dir.path().to_path_buf(),
        None,
    ));
    let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(vec![
        vec![ProviderEvent::Message(Message::Assistant {
            id: MessageId::from_raw("a1"),
            content: vec![AssistantContent::ToolUse {
                id: riot_protocol::id::ToolUseId::from_raw("tu_bg"),
                name: riot_tools::tools::names::BASH.into(),
                input: serde_json::json!({
                    "command": "echo ci-green",
                    "description": "盯 CI",
                    "run_in_background": true,
                }),
            }],
            usage: None,
            meta: MessageMeta::default(),
        })],
        vec![ProviderEvent::Message(hist_assistant("a2", "挂到后台了"))],
        vec![ProviderEvent::Message(hist_assistant("a3", "CI 过了"))],
    ]));
    assert!(
        s.test_provider
            .set(Arc::clone(&scripted) as Arc<dyn Provider>)
            .is_ok()
    );
    // 唤醒轮走的是会话自己的出口（没有宿主替它现给一个），出口得活着。
    struct Discard;
    impl EventSink for Discard {
        fn send(&self, _event: AgentEvent) -> Result<(), SinkClosed> {
            Ok(())
        }
    }
    s.sink().attach(Arc::new(Discard));
    s.run_turn(
        TurnInput {
            text: "推完盯一下 CI".into(),
            ..Default::default()
        },
        test_model(),
        test_caps(),
        s.sink(),
        test_limits(),
    )
    .await
    .expect("这一轮要跑完");

    // 唤醒轮在后台起：等第三次请求出现。
    for _ in 0..500 {
        if scripted.requests().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(scripted.requests().len(), 3, "命令跑完要唤起新的一轮");

    let reqs = scripted.requests();
    let first_result = serde_json::to_string(&reqs[1].messages).expect("可序列化");
    assert!(
        first_result.contains("已在后台跑起来"),
        "调用立刻返回：{first_result}"
    );
    let woke =
        serde_json::to_string(reqs[2].messages.last().expect("有消息")).expect("可序列化");
    assert!(woke.contains("The background command"), "{woke}");
    assert!(woke.contains("ci-green"), "输出要交回给模型：{woke}");

    let snap = s.tasks_snapshot();
    let job = snap.iter().find(|t| t.kind == "shell").expect("进了登记表");
    assert!(job.background);
    assert_eq!(job.title, "盯 CI");
    assert_eq!(
        job.status,
        riot_protocol::task::BackgroundTaskStatus::Completed
    );
}

/// 父在跑：通知进队列、安全点注入 —— 但排队面板看不见它，也删不到它。
#[tokio::test]
async fn 后台通知在跑轮中走队列且对面板不可见() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.running.lock().await = Some(CancellationToken::new());
    s.queue.push(queued_entry("m_q1", "用户插话"));
    s.deliver_task_notice(notice("agt_1")).await;

    let snap = s.queue_snapshot();
    assert_eq!(snap.len(), 1, "面板只该看到用户的插话：{snap:?}");
    assert_eq!(snap[0].id, "m_q1");
    assert!(!s.queue_remove("agt_1"), "通知条目前端删不到");
    assert!(s.queue_take("agt_1").is_none(), "通知条目也撤不回输入框");

    use riot_core::state::InputQueue;
    let drained = s.queue.drain();
    assert_eq!(drained.len(), 2, "内核 drain 时两条都要拿到");
    assert!(
        drained.iter().any(|m| matches!(
            m, Message::User { meta, .. } if meta.task_notice.is_some()
        )),
        "通知要跟着注入"
    );
    assert!(s.pending_notices.lock().unwrap().is_empty());
}

/// 父空闲但还没跑过任何一轮：没有配置可沿用，通知先攒着。
#[tokio::test]
async fn 后台通知在无配置时先攒着() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    s.deliver_task_notice(notice("agt_1")).await;
    assert!(s.running.lock().await.is_none(), "不该开轮");
    assert_eq!(s.pending_notices.lock().unwrap().len(), 1);
}

/// 父空闲且跑过一轮：通知唤起新的一轮。这里的配置缺 key，轮子立刻
/// 失败 —— 通知不能被吞掉，要攒回去等下一轮。
#[tokio::test]
// 等一个 spawn 出去的轮子收场，真睡是刻意的（没有注入时钟可推）。
#[allow(clippy::disallowed_methods)]
async fn 后台通知唤醒轮起不来时通知攒回去() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.last_turn.lock().await = Some(LastTurn {
        model: test_model(),
        caps: test_caps(),
        limits: test_limits(),
    });
    s.deliver_task_notice(notice("agt_1")).await;
    // 唤醒轮在 spawn 里跑，等它收场。
    for _ in 0..50 {
        if s.running.lock().await.is_none() && !s.pending_notices.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(s.running.lock().await.is_none(), "失败的唤醒轮要清 running");
    assert_eq!(
        s.pending_notices.lock().unwrap().len(),
        1,
        "起不来的唤醒轮不能把通知吞掉"
    );
}

/// 关会话之后到达的通知丢弃，后台任务一起停。
#[tokio::test]
async fn 关会话时停掉后台任务且丢弃后续通知() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    let token = CancellationToken::new();
    start_bg_task(&s, "agt_bg", token.clone());
    s.abort_turn().await;
    assert!(token.is_cancelled(), "关会话要把后台任务一起停掉");

    s.deliver_task_notice(notice("agt_bg")).await;
    assert!(
        s.pending_notices.lock().unwrap().is_empty(),
        "关闭后的通知该丢弃"
    );
    assert!(s.running.lock().await.is_none());
}

fn note_text(c: Option<UserContent>) -> Option<String> {
    match c {
        Some(UserContent::Attachment(Attachment::SystemReminder { text })) => Some(text),
        None => None,
        other => panic!("提醒该是 SystemReminder：{other:?}"),
    }
}

/// 完整准则只注一次，之后是短提醒；历史被动过重注完整版；关掉说一次退出。
#[test]
fn 多任务提醒_首轮完整_之后简短_关掉说一次() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    assert!(note_text(s.multitask_note()).is_none(), "没开就不注");

    s.set_multitask(true);
    let first = note_text(s.multitask_note()).expect("开了要注");
    assert!(first.contains("Core rules"), "首轮完整版：{first}");
    let second = note_text(s.multitask_note()).expect("之后每轮都注");
    assert!(
        second.contains("still in **multitask mode**"),
        "之后简短：{second}"
    );
    assert!(!second.contains("Core rules"));

    s.set_multitask(true);
    assert!(
        note_text(s.multitask_note())
            .unwrap()
            .contains("still in **multitask mode**"),
        "同值重设不重注完整版"
    );

    s.forget_multitask_announce();
    assert!(
        note_text(s.multitask_note())
            .unwrap()
            .contains("Core rules"),
        "历史动过要重注完整版"
    );

    s.set_multitask(false);
    let exit = note_text(s.multitask_note()).expect("关掉说一声");
    assert!(exit.contains("has left multitask mode"), "{exit}");
    assert!(note_text(s.multitask_note()).is_none(), "退出只说一次");
}

/// 计划相关的注入：内容每轮从磁盘现读、随消息附上；规划模式提醒的
/// 版本看"上一轮是不是规划 && 计划在不在"，不看历史里出现过 CreatePlan。
///
/// 两条各自对应一次真实的错法：只看历史，同一会话第二次进规划会被
/// 告知"去改上一份（早就构建完的）计划"，压缩后又退回"还没计划"；
/// 不附内容，轮次多了或压缩一次，模型手里就没有计划了。
#[tokio::test]
// 测试在临时目录里摆真实的计划文件，被测的正是"从磁盘读"。
#[allow(clippy::disallowed_methods)]
async fn 计划注入按上一轮模式换版并附上磁盘内容() {
    use riot_protocol::id::ToolUseId;
    use riot_protocol::message::{AssistantContent, ToolResultContent};

    let dir = tempfile::tempdir().expect("临时目录");
    let plans = dir.path().join(riot_tools::tools::plan::PLAN_DIR);
    std::fs::create_dir_all(&plans).expect("建目录");
    let rel = format!("{}/teller-t1.plan.md", riot_tools::tools::plan::PLAN_DIR);
    std::fs::write(dir.path().join(&rel), "# Teller\n\n1. 用户改过的一步\n").expect("写文件");

    let s = Session::new(SessionId::from_raw("s1"), dir.path().to_path_buf(), None);
    let texts = |notes: Vec<UserContent>| -> Vec<String> {
        notes
            .into_iter()
            .map(|c| note_text(Some(c)).expect("都是 system-reminder"))
            .collect()
    };

    // 还没有计划：规划模式只有"新规划"那版提醒，agent 模式什么都不附。
    let fresh = texts(s.plan_turn(PermissionMode::Plan, &[]).await);
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert!(fresh[0].starts_with("Plan mode is active"), "{}", fresh[0]);
    assert!(s.plan_turn(PermissionMode::Default, &[]).await.is_empty());

    // 计划交过了（调用 + 结果在历史里），但上一轮不是规划模式（第一次
    // 进规划 / 第二次进规划）：附内容，提醒仍是"新规划"版。
    let history = vec![
        Message::Assistant {
            id: MessageId::from_raw("a1"),
            content: vec![AssistantContent::ToolUse {
                id: ToolUseId::from_raw("t1"),
                name: riot_tools::tools::names::CREATE_PLAN.into(),
                input: serde_json::json!({ "name": "Teller", "plan": "1. 建表" }),
            }],
            usage: None,
            meta: MessageMeta::default(),
        },
        Message::User {
            id: MessageId::from_raw("u1"),
            content: vec![UserContent::ToolResult {
                tool_use_id: ToolUseId::from_raw("t1"),
                content: ToolResultContent::text(format!(
                    "{}{rel}\nsaved.",
                    riot_tools::tools::plan::PLAN_FILE_LINE_PREFIX
                )),
                is_error: false,
            }],
            meta: MessageMeta::default(),
        },
    ];
    *s.prev_turn_mode.lock().await = Some(PermissionMode::Default);
    let entering = texts(s.plan_turn(PermissionMode::Plan, &history).await);
    assert_eq!(entering.len(), 2, "{entering:?}");
    assert!(
        entering[0].contains("用户改过的一步"),
        "内容从磁盘读：{}",
        entering[0]
    );
    assert!(
        entering[0].contains(&format!("<plan_file path=\"{rel}\">")),
        "{}",
        entering[0]
    );
    assert!(
        entering[1].starts_with("Plan mode is active"),
        "上一轮不在规划 → 不是迭代：{}",
        entering[1]
    );

    // 上一轮就在规划、计划也在：换成"改计划还是执行"那版。
    *s.prev_turn_mode.lock().await = Some(PermissionMode::Plan);
    let iterating = texts(s.plan_turn(PermissionMode::Plan, &history).await);
    assert_eq!(iterating.len(), 2, "{iterating:?}");
    assert!(iterating[1].contains("still active"), "{}", iterating[1]);

    // 上一轮在规划但还没交计划（问了个澄清问题）：仍是"新规划"版。
    let asking = texts(s.plan_turn(PermissionMode::Plan, &[]).await);
    assert!(
        asking[0].starts_with("Plan mode is active"),
        "{}",
        asking[0]
    );

    // 计划被压缩进归档：内核和面板看的是同一份记录，照样认得。
    *s.ui_archive.lock().await = history.clone();
    let compacted = texts(s.plan_turn(PermissionMode::Plan, &[]).await);
    assert_eq!(compacted.len(), 2, "{compacted:?}");
    assert!(compacted[1].contains("still active"), "{}", compacted[1]);

    // 构建后（不在规划模式）：只附内容，讲"照着做、别改它"，没有规划提醒。
    let building = texts(s.plan_turn(PermissionMode::BypassPermissions, &history).await);
    assert_eq!(building.len(), 1, "{building:?}");
    assert!(building[0].contains("Plan mode is over"), "{}", building[0]);
    assert!(building[0].contains("用户改过的一步"));

    // 上一份全文已经在活历史里、文件没变：构建后一个字都不附；回到规划
    // 模式（指引不同）照样重附。全文要是被压缩吞掉，扫不到就又是上面那种。
    let mut attached = history.clone();
    attached.push(Message::User {
        id: MessageId::from_raw("u2"),
        content: vec![UserContent::Attachment(Attachment::SystemReminder {
            text: building[0].clone(),
        })],
        meta: MessageMeta::default(),
    });
    assert!(
        s.plan_turn(PermissionMode::BypassPermissions, &attached)
            .await
            .is_empty(),
        "没变就不重附"
    );
    let replanning = texts(s.plan_turn(PermissionMode::Plan, &attached).await);
    assert!(replanning[0].contains("用户改过的一步"), "{replanning:?}");

    // 文件被删了 = 没有计划。
    std::fs::remove_file(dir.path().join(&rel)).expect("删文件");
    let gone = texts(s.plan_turn(PermissionMode::Plan, &history).await);
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert!(gone[0].starts_with("Plan mode is active"), "{}", gone[0]);
}

/// 界面按钮：有轮在跑才排得上；「并行构建」顺手打开多任务、连完整准则一起送。
#[tokio::test]
async fn 界面提醒只在跑轮时排队_并行构建打开多任务() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    assert!(
        !s.nudge(riot_protocol::Nudge::StartMultitasking).await,
        "闲着没对象"
    );

    *s.running.lock().await = Some(CancellationToken::new());
    assert!(s.nudge(riot_protocol::Nudge::StartMultitasking).await);
    assert!(s.queue_snapshot().is_empty(), "提醒不进排队面板");

    assert!(s.nudge(riot_protocol::Nudge::BuildInParallel).await);
    assert!(s.multitask(), "并行构建 = 进入多任务模式");

    use riot_core::state::InputQueue;
    // 带外通道取 —— 这就是主循环在工具结果就位时走的那条路。等收尾
    // drain 才拿到的话，「转到后台」在用户眼里就是个没反应的按钮。
    let drained = s.queue.drain_out_of_band();
    assert_eq!(drained.len(), 2);
    let texts: Vec<String> = drained.iter().map(|m| format!("{m:?}")).collect();
    assert!(texts[0].contains("转到后台") && texts[0].contains("resume=\\\"self\\\""));
    assert!(texts[1].contains("并行构建") && texts[1].contains("Core rules"));
    assert!(
        note_text(s.multitask_note())
            .unwrap()
            .contains("still in **multitask mode**"),
        "完整版已随提醒送过，下一轮只要短的"
    );
}

/// 带外通道只带走带外条目：用户插话留在队列里等收尾。
///
/// 搞混了两种时机都会坏：插话跟着提醒中途蹦出来（惊吓），或者提醒
/// 跟着插话等到整轮跑完（按钮失效）。
#[tokio::test]
async fn 带外注入不碰用户插话() {
    use riot_core::state::InputQueue;
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.running.lock().await = Some(CancellationToken::new());
    s.queue.push(queued_entry("m_q1", "用户插话"));
    assert!(s.nudge(riot_protocol::Nudge::StartMultitasking).await);
    s.deliver_task_notice(notice("agt_1")).await;

    let oob = s.queue.drain_out_of_band();
    assert_eq!(oob.len(), 2, "提醒和完成通知都是带外的");
    let snap = s.queue_snapshot();
    assert_eq!(snap.len(), 1, "插话还在面板上等收尾：{snap:?}");
    assert_eq!(snap[0].id, "m_q1");
    assert_eq!(s.queue.drain().len(), 1, "收尾 drain 拿到的只有插话");
}

/// 轮次半路收场（中断 / 出错）时的残留处置：通知留到下一轮，界面
/// 提醒作废。
///
/// 提醒留着的话，用户下次随便问句什么都会被无端分叉到后台 —— 它是对
/// 当时那件事说的话，那件事已经收场了。
#[tokio::test]
async fn 轮次收场时界面提醒作废而通知留着() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    s.queue.push(QueuedEntry {
        id: "m_nudge".into(),
        kind: QueuedKind::Nudge,
        msg: Message::User {
            id: MessageId::from_raw("m_nudge"),
            content: vec![crate::prompt::nudge_start_multitasking()],
            meta: MessageMeta {
                synthetic: true,
                ..Default::default()
            },
        },
    });
    s.queue.push(QueuedEntry {
        id: "agt_1".into(),
        kind: QueuedKind::TaskNotice,
        msg: notice("agt_1"),
    });

    // 缺 key，这一轮立刻失败 —— 正是"没走到 drain 点"的那类收尾。
    let input = TurnInput {
        text: "hi".into(),
        ..Default::default()
    };
    let _ = s
        .run_turn(input, test_model(), test_caps(), test_sink(), test_limits())
        .await;

    let pending = s.pending_notices.lock().unwrap();
    assert_eq!(pending.len(), 1, "完成通知要留到下一轮开工时注入");
    assert!(
        matches!(&pending[0], Message::User { meta, .. } if meta.task_notice.is_some()),
        "留下的该是通知，不是那条界面提醒：{:?}",
        pending[0]
    );
}

/// 只有模型正常说完的轮次才就地唤醒；停止、出错、跑满、没等到 Done
/// 都攒着 —— 唤错一次的表现是"刚按停止它又自己开口"。
#[test]
fn 残留通知只在正常完成的轮次上唤醒() {
    use riot_protocol::event::{AbortSource, AgentError, TerminalReason};
    let ok = |r: TerminalReason| Ok::<_, UiError>(Some(r));
    assert!(leftover_notices_wake(&ok(TerminalReason::Completed)));
    assert!(!leftover_notices_wake(&ok(TerminalReason::Aborted {
        by: AbortSource::User
    })));
    assert!(!leftover_notices_wake(&ok(TerminalReason::AbortedTools {
        cancelled: 1
    })));
    assert!(!leftover_notices_wake(&ok(TerminalReason::MaxTurns {
        limit: 8
    })));
    assert!(!leftover_notices_wake(&ok(
        TerminalReason::StopHookPrevented {
            message: "x".into()
        }
    )));
    assert!(!leftover_notices_wake(&ok(TerminalReason::Error {
        error: AgentError::Internal {
            error: ui_error!("kernel.turn.panicked"),
        },
    })));
    assert!(
        !leftover_notices_wake(&Ok(None)),
        "没等到 Done = 通道断了，没人在听"
    );
    assert!(!leftover_notices_wake(&Err(ui_error!(
        "kernel.turn.panicked"
    ))));
}

/// 轮次正常说完、队列里却躺着一条刚到的完成通知（主循环最后一次 drain
/// 之后才排进来）：收尾处接管 running、把通知交给唤醒轮，不攒到下一轮。
///
/// 多任务模式下主 agent 说完就闲着等通知，"下一轮"要等用户开口 ——
/// 攒着的表现是子 agent 早已跑完、主 agent 却几分钟不接手。
#[tokio::test]
async fn 正常收场时残留通知就地唤醒_而非攒到下一轮() {
    use riot_protocol::event::TerminalReason;
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.last_turn.lock().await = Some(LastTurn {
        model: test_model(),
        caps: test_caps(),
        limits: test_limits(),
    });
    *s.running.lock().await = Some(CancellationToken::new());
    s.queue.push(queued_entry("m_q1", "用户插话"));
    s.queue.push(QueuedEntry {
        id: "agt_1".into(),
        kind: QueuedKind::TaskNotice,
        msg: notice("agt_1"),
    });

    let wake = s
        .settle_turn(&Ok(Some(TerminalReason::Completed)), &test_sink())
        .await
        .expect("正常说完且有残留通知，要唤醒");
    assert_eq!(wake.notices.len(), 1);
    assert!(
        matches!(&wake.notices[0], Message::User { meta, .. } if meta.task_notice.is_some()),
        "交给唤醒轮的是那条通知：{:?}",
        wake.notices[0]
    );
    assert!(
        s.running.lock().await.is_some(),
        "running 已经是唤醒轮的令牌，这期间的用户消息该排队而不是抢开轮"
    );
    assert!(
        s.pending_notices.lock().unwrap().is_empty(),
        "通知交给了唤醒轮，不能再攒一份"
    );
    assert!(
        s.queue_snapshot().is_empty(),
        "残留插话照旧清掉，由前端面板接管"
    );
    // 把令牌放回去，免得测试结束时会话看着像还在跑。
    *s.running.lock().await = None;
}

/// 同样的残留，轮次是被用户停下的：不唤醒，攒到下一轮开工时注入。
#[tokio::test]
async fn 被停止的轮次残留通知照旧攒着() {
    use riot_protocol::event::{AbortSource, TerminalReason};
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.last_turn.lock().await = Some(LastTurn {
        model: test_model(),
        caps: test_caps(),
        limits: test_limits(),
    });
    *s.running.lock().await = Some(CancellationToken::new());
    s.queue.push(QueuedEntry {
        id: "agt_1".into(),
        kind: QueuedKind::TaskNotice,
        msg: notice("agt_1"),
    });

    let wake = s
        .settle_turn(
            &Ok(Some(TerminalReason::Aborted {
                by: AbortSource::User,
            })),
            &test_sink(),
        )
        .await;
    assert!(wake.is_none(), "用户刚按了停止，不该冒出一轮来抢话");
    assert!(s.running.lock().await.is_none());
    assert_eq!(s.pending_notices.lock().unwrap().len(), 1);
}

/// 会话在关：即便正常说完也不唤醒（通知随后会被丢弃，唤起一轮只是白烧）。
#[tokio::test]
async fn 关闭中的会话收尾不唤醒() {
    use riot_protocol::event::TerminalReason;
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.last_turn.lock().await = Some(LastTurn {
        model: test_model(),
        caps: test_caps(),
        limits: test_limits(),
    });
    s.closing.store(true, Ordering::Relaxed);
    *s.running.lock().await = Some(CancellationToken::new());
    s.queue.push(QueuedEntry {
        id: "agt_1".into(),
        kind: QueuedKind::TaskNotice,
        msg: notice("agt_1"),
    });
    let wake = s
        .settle_turn(&Ok(Some(TerminalReason::Completed)), &test_sink())
        .await;
    assert!(wake.is_none());
    assert!(s.running.lock().await.is_none());
}

/// 只有名字的工具，给 MCP 续轮的测试凑清单用。
struct NamedTool(&'static str);

#[async_trait::async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn input_schema(&self) -> schemars::Schema {
        schemars::json_schema!({ "type": "object" })
    }
    fn prompt(&self, _ctx: &PromptContext) -> String {
        String::new()
    }
    fn describe(&self, _input: &serde_json::Value) -> riot_protocol::text::UiText {
        riot_protocol::ui_text!("tools.reloadConfig")
    }
    async fn call(
        &self,
        _input: serde_json::Value,
        _ctx: riot_protocol::tool::ToolContext,
    ) -> riot_protocol::tool::ToolOutcome {
        riot_protocol::tool::ToolOutcome::ok_text("")
    }
}

/// 轮中 ReloadConfig 连上了新 MCP 服务器：正常说完后就地续一轮，
/// 唤醒轮的工具清单换成新的 MCP 清单（非 MCP 的照旧），开场通知点名
/// 新服务器。这就是"用户不用再发一句继续"。
#[tokio::test]
async fn 轮中重载出新mcp工具_正常收场后用新清单续轮() {
    use riot_protocol::event::TerminalReason;
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    let mut caps = test_caps();
    caps.extra_tools = vec![
        Arc::new(NamedTool("mcp__old__q")),
        Arc::new(NamedTool("ReloadConfig")),
    ];
    *s.last_turn.lock().await = Some(LastTurn {
        model: test_model(),
        caps,
        limits: test_limits(),
    });
    *s.running.lock().await = Some(CancellationToken::new());
    *s.mcp_refresh().lock().unwrap() = Some(vec![
        Arc::new(NamedTool("mcp__old__q")),
        Arc::new(NamedTool("mcp__fuyao-a-share__quote")),
        Arc::new(NamedTool("mcp__fuyao-a-share__kline")),
    ]);

    let wake = s
        .settle_turn(&Ok(Some(TerminalReason::Completed)), &test_sink())
        .await
        .expect("重载出新工具且正常说完，要续轮");
    let names: Vec<&str> = wake
        .last
        .caps
        .extra_tools
        .iter()
        .map(|t| t.name())
        .collect();
    assert_eq!(
        names,
        [
            "ReloadConfig",
            "mcp__old__q",
            "mcp__fuyao-a-share__quote",
            "mcp__fuyao-a-share__kline"
        ]
    );
    assert_eq!(wake.notices.len(), 1);
    let Message::User { content, meta, .. } = &wake.notices[0] else {
        panic!("开场通知是 user 消息");
    };
    assert!(meta.synthetic && meta.task_notice.is_none());
    assert!(
        matches!(&content[..], [UserContent::Attachment(Attachment::SystemReminder { text })]
            if text.contains("fuyao-a-share") && !text.contains("old")),
        "只点名新连上的服务器：{content:?}"
    );
    assert!(s.mcp_refresh().lock().unwrap().is_none(), "槽要清空");
    *s.running.lock().await = None;
}

/// 同样重载出了新工具，但轮次被用户停下：不续轮，槽也清掉（下一轮
/// 开轮时本来就会现拉 MCP 清单）。
#[tokio::test]
async fn 被停止的轮次不因新mcp工具续轮() {
    use riot_protocol::event::{AbortSource, TerminalReason};
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.last_turn.lock().await = Some(LastTurn {
        model: test_model(),
        caps: test_caps(),
        limits: test_limits(),
    });
    *s.running.lock().await = Some(CancellationToken::new());
    *s.mcp_refresh().lock().unwrap() = Some(vec![Arc::new(NamedTool("mcp__a__x"))]);
    let wake = s
        .settle_turn(
            &Ok(Some(TerminalReason::Aborted {
                by: AbortSource::User,
            })),
            &test_sink(),
        )
        .await;
    assert!(wake.is_none());
    assert!(s.running.lock().await.is_none());
    assert!(s.mcp_refresh().lock().unwrap().is_none());
}

/// 前端收到 Done 就接力发出排队面板里的插话，那一刻这一轮必须已经
/// 放掉 running。Done 在释放 running 的同一把锁里发：到达时锁要么还被
/// 收尾握着，要么已经空闲；锁空着却仍是 Some，就是 Done 发早了。
#[tokio::test]
async fn done_到达时这一轮已经放掉running() {
    use riot_protocol::provider::ProviderEvent;

    struct Probe {
        session: Arc<Session>,
        done: Arc<AtomicBool>,
        early: Arc<AtomicBool>,
    }
    impl EventSink for Probe {
        fn send(&self, event: AgentEvent) -> Result<(), SinkClosed> {
            if matches!(event, AgentEvent::Done { .. }) {
                self.done.store(true, Ordering::Relaxed);
                if self.session.running.try_lock().is_ok_and(|g| g.is_some()) {
                    self.early.store(true, Ordering::Relaxed);
                }
            }
            Ok(())
        }
    }

    let dir = tempfile::tempdir().expect("临时目录");
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        dir.path().to_path_buf(),
        None,
    ));
    let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(vec![vec![
        ProviderEvent::Message(hist_assistant("a1", "答")),
    ]]));
    assert!(s.test_provider.set(scripted as Arc<dyn Provider>).is_ok());
    let (done, early) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let sink = SessionSink::default();
    sink.attach(Arc::new(Probe {
        session: Arc::clone(&s),
        done: Arc::clone(&done),
        early: Arc::clone(&early),
    }));
    s.run_turn(
        TurnInput {
            text: "问".into(),
            ..Default::default()
        },
        test_model(),
        test_caps(),
        sink,
        test_limits(),
    )
    .await
    .expect("这一轮要跑完");

    assert!(done.load(Ordering::Relaxed), "这一轮要发 Done");
    assert!(
        !early.load(Ordering::Relaxed),
        "Done 发出时 running 还被这一轮占着，接力的插话会被吞掉"
    );
}

/// 用户按停止只停前台，后台任务不受影响。
#[tokio::test]
async fn 用户停止不带走后台任务() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    let token = CancellationToken::new();
    start_bg_task(&s, "agt_bg", token.clone());
    *s.running.lock().await = Some(CancellationToken::new());
    assert!(s.interrupt().await);
    assert!(!token.is_cancelled(), "停止键只停前台");
    assert!(
        s.cancel_task(&riot_protocol::id::AgentId::from_raw("agt_bg")),
        "面板的停止键停得到"
    );
    assert!(token.is_cancelled());
}

#[tokio::test]
async fn 手动标题优先_清除后回退到自动标题() {
    // 自动标题是缓存的，不再每次从历史推导 —— 历史是惰性水合的，
    // 启动画侧边栏时它还没加载。
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    assert_eq!(s.title().await, None, "还没说过话");

    // 自动标题由宿主算好同步过来（session.set_auto_title）。
    s.set_auto_title(Some("你好，世界".into())).await;
    assert_eq!(s.title().await.as_deref(), Some("你好，世界"));

    // 手动标题优先，清除后回退到自动标题
    s.set_title(Some("手动名".into())).await;
    assert_eq!(s.title().await.as_deref(), Some("手动名"));
    s.set_title(None).await;
    assert_eq!(s.title().await.as_deref(), Some("你好，世界"));

    // 模型起的名字换掉首句截断（宿主定的，这里只是跟上）；它仍然是自动
    // 标题 —— 压不过手动名，清掉手动名回退到的是它。
    s.set_auto_title(Some("问候".into())).await;
    assert_eq!(s.title().await.as_deref(), Some("问候"));
    s.set_title(Some("手动名".into())).await;
    s.set_auto_title(Some("别的名字".into())).await;
    assert_eq!(s.title().await.as_deref(), Some("手动名"));
    s.set_title(None).await;
    assert_eq!(s.title().await.as_deref(), Some("别的名字"));
}

fn hist_user(id: &str, text: &str) -> Message {
    Message::User {
        id: MessageId::from_raw(id),
        content: vec![UserContent::Text { text: text.into() }],
        meta: MessageMeta::default(),
    }
}

fn hist_assistant(id: &str, text: &str) -> Message {
    Message::Assistant {
        id: MessageId::from_raw(id),
        content: vec![riot_protocol::message::AssistantContent::Text { text: text.into() }],
        usage: None,
        meta: MessageMeta::default(),
    }
}

fn hist_tool_result(id: &str, tool: &str) -> Message {
    Message::User {
        id: MessageId::from_raw(id),
        content: vec![UserContent::ToolResult {
            tool_use_id: riot_protocol::id::ToolUseId::from_raw(tool),
            content: riot_protocol::message::ToolResultContent::text("ok"),
            is_error: false,
        }],
        meta: MessageMeta::default(),
    }
}

#[test]
fn 重新生成截在最近一条用户提示() {
    let hist = [
        hist_user("m1", "第一句"),
        hist_assistant("a1", "旧答"),
        hist_user("m2", "第二句"),
        hist_assistant("a2", "工具"),
        hist_tool_result("t1", "tu1"),
        hist_assistant("a3", "要重来的"),
    ];
    assert_eq!(cut_at_user_prompt(&hist, "a3"), Some(2));
    assert_eq!(cut_at_user_prompt(&hist, "a1"), Some(0));
    assert_eq!(cut_at_user_prompt(&hist, "missing"), None);
}

#[test]
fn 工具结果不算用户提示() {
    let hist = [
        hist_user("m1", "做这个"),
        hist_assistant("a1", "先读"),
        hist_tool_result("t1", "tu1"),
        hist_assistant("a2", "答"),
    ];
    assert_eq!(
        cut_at_user_prompt(&hist, "a2"),
        Some(0),
        "中间的 tool_result 不能当成重新生成的起点"
    );
}

#[tokio::test]
async fn 重新生成丢掉助手消息之后的历史() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    {
        let mut h = s.history.lock().await;
        h.push(hist_user("m1", "第一句"));
        h.push(hist_assistant("a1", "旧答"));
        h.push(hist_user("m2", "第二句"));
        h.push(hist_assistant("a2", "要丢掉"));
    }
    let keep = s.rewind_to_prompt("a2").await.expect("能截断");
    assert_eq!(keep, "m2");
    let hist = s.history().await;
    assert_eq!(hist.len(), 3);
    assert_eq!(hist[2].id().as_str(), "m2");
    assert!(s.queue_snapshot().is_empty());
}

#[tokio::test]
async fn 重新生成可以截回压缩前的归档() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    s.ui_archive
        .lock()
        .await
        .extend([hist_user("m1", "压缩前"), hist_assistant("a1", "旧答")]);
    s.history
        .lock()
        .await
        .extend([hist_user("m2", "压缩后"), hist_assistant("a2", "新答")]);
    s.rewind_to_prompt("a1").await.expect("能截回归档");
    assert_eq!(s.ui_archive().await.len(), 1);
    assert!(s.history().await.is_empty(), "截回归档后活历史应清空");
}

/// 模型还没开口就被停止：那句提问从历史和 transcript 里一并消失。
///
/// 只从内存里删不够 —— 重启水合会把它读回来，用户会看到一条自己
/// 明明取消过、还带回了输入框的消息又躺在对话里。
#[tokio::test]
async fn 撤回的提问历史和记录里都不留() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );

    let msg = hist_user("m1", "发出去又后悔了");
    s.history.lock().await.push(msg.clone());
    if let Some(p) = &s.persist {
        p.log.append(&msg);
    }

    assert_eq!(
        s.withdraw_prompt(&MessageId::from_raw("m1")).await,
        Some(true),
        "撤完这个会话就空了"
    );
    assert!(s.history().await.is_empty());

    s.flush_log().await;
    let parts = store.load_parts(&id).await;
    assert!(parts.live.is_empty(), "重启后不该再读回来：{parts:?}");
}

/// 重启后子 agent 的会话照样能点开（照 Cursor）。
///
/// 上个进程留下：主 transcript 里一次 Task 调用及其结果、子 agent 的
/// transcript，**没有**登记表快照（老会话）。新进程水合时该从历史把
/// 登记表推回来：`task.history` 认得这个 id、消息从盘上读、快照随
/// `session.resume` 一起回去让卡片认领，而且推出来的当场落盘。
#[tokio::test]
async fn 重启后子agent的会话照样能看_老会话从历史重建() {
    use riot_protocol::id::ToolUseId;
    use riot_protocol::message::{AssistantContent, ToolResultContent};

    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let agent = "agt_restore00001";

    // 上个进程：主会话历史 + 子 agent 的 transcript。
    {
        let log = store.open(riot_store::TranscriptMeta {
            id: id.clone(),
            root: dir.path().to_path_buf(),
            created_at_ms: 0,
        });
        log.append(&hist_user("m1", "找入口"));
        log.append(&Message::Assistant {
            id: MessageId::from_raw("a1"),
            content: vec![AssistantContent::ToolUse {
                id: ToolUseId::from_raw("tu1"),
                name: "Task".into(),
                input: serde_json::json!({
                    "description": "找程序入口", "prompt": "找入口", "subagent_type": "explore"
                }),
            }],
            usage: None,
            meta: MessageMeta::default(),
        });
        log.append(&Message::User {
            id: MessageId::from_raw("r1"),
            content: vec![UserContent::ToolResult {
                tool_use_id: ToolUseId::from_raw("tu1"),
                content: ToolResultContent::text(format!(
                    "入口在 main.rs\n\n[子任务 {agent}：m · 10 tokens · 2 次工具调用]"
                )),
                is_error: false,
            }],
            meta: MessageMeta {
                created_at_ms: Some(50),
                ..MessageMeta::default()
            },
        });
        log.append(&hist_assistant("a2", "入口在 main.rs"));
        log.flush().await;

        let sub = store.subagents_of(&id).open(riot_store::TranscriptMeta {
            id: SessionId::from_raw(agent),
            root: dir.path().to_path_buf(),
            created_at_ms: 40,
        });
        sub.append(&hist_user("sq", "找入口"));
        sub.append(&hist_assistant("sa", "入口在 main.rs"));
        sub.flush().await;
    }

    // 新进程。
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    assert!(
        s.tasks_snapshot().is_empty(),
        "还没水合，登记表是空的（惰性）"
    );

    let h = s.task_history(agent).await.expect("重启后照样认得");
    assert_eq!(h.task.title, "找程序入口");
    assert_eq!(h.task.kind, "explore");
    assert_eq!(h.task.tool_use_id.as_str(), "tu1", "卡片靠它认领");
    assert_eq!(
        h.task.status,
        riot_protocol::task::BackgroundTaskStatus::Completed
    );
    assert_eq!(h.task.started_at_ms, 40);
    let ids: Vec<&str> = h.messages.iter().map(|m| m.id().as_str()).collect();
    assert_eq!(ids, ["sq", "sa"], "消息从它的 transcript 读");
    assert!(s.task_history("agt_nobody000000").await.is_none());

    let snap = s.tasks_snapshot();
    assert_eq!(snap.len(), 1, "随 resume 快照回给界面");
    assert_eq!(snap[0].id.as_str(), agent);

    // 推出来的登记表当场落盘，下次启动直接读快照。
    s.flush_log().await;
    let saved = store.subagents_of(&id).task_index().load().await;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].title, "找程序入口");
}

/// 上个进程用过浏览器，重启后第一次请求就带着整组浏览器工具；没碰过的会话
/// 照旧延迟。
///
/// `[约束]` 历史里写着"已加载"而请求里没有时，模型不会自己想到再查一次：
/// 它会拿 Bash 顶替，一直空转（见 `tool_search::loaded_in_history`）。
#[tokio::test]
async fn 重启后加载过的工具还在请求里() {
    use riot_protocol::id::ToolUseId;
    use riot_protocol::message::{AssistantContent, ToolResultContent};
    use riot_protocol::provider::ProviderEvent;

    async fn first_request_tools(used_browser: bool) -> Vec<String> {
        let dir = tempfile::tempdir().expect("临时目录");
        let store = Arc::new(riot_store::Transcripts::new(dir.path()));
        let id = SessionId::from_raw("s1");
        let meta = || riot_store::TranscriptMeta {
            id: id.clone(),
            root: dir.path().to_path_buf(),
            created_at_ms: 0,
        };
        // 上个进程。
        let log = store.open(meta());
        log.append(&hist_user("m1", "看下这个页面"));
        if used_browser {
            log.append(&Message::Assistant {
                id: MessageId::from_raw("a1"),
                content: vec![AssistantContent::ToolUse {
                    id: ToolUseId::from_raw("tu1"),
                    name: "BrowserNavigate".into(),
                    input: serde_json::json!({ "url": "http://localhost:1/" }),
                }],
                usage: None,
                meta: MessageMeta::default(),
            });
            log.append(&Message::User {
                id: MessageId::from_raw("r1"),
                content: vec![UserContent::ToolResult {
                    tool_use_id: ToolUseId::from_raw("tu1"),
                    content: ToolResultContent::text("已打开"),
                    is_error: false,
                }],
                meta: MessageMeta::default(),
            });
        }
        log.append(&hist_assistant("a2", "看完了"));
        log.flush().await;

        // 新进程。
        let s = Arc::new(Session::new(
            id.clone(),
            dir.path().to_path_buf(),
            Some(SessionPersist {
                store: Arc::clone(&store),
                log: store.open(meta()),
                artifacts_root: dir.path().join("artifacts"),
            }),
        ));
        let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(vec![vec![
            ProviderEvent::Message(hist_assistant("a3", "好")),
        ]]));
        assert!(
            s.test_provider
                .set(Arc::clone(&scripted) as Arc<dyn Provider>)
                .is_ok()
        );
        let input = TurnInput {
            text: "再截一张图".into(),
            ..Default::default()
        };
        s.run_turn(input, test_model(), test_caps(), test_sink(), test_limits())
            .await
            .expect("这一轮要跑完");
        let reqs = scripted.requests();
        reqs[0].tools.iter().map(|t| t.name.clone()).collect()
    }

    let has = |tools: &[String], name: &str| tools.iter().any(|t| t == name);
    let tools = first_request_tools(true).await;
    assert!(has(&tools, "BrowserNavigate"), "用过的要在：{tools:?}");
    assert!(has(&tools, "BrowserScreenshot"), "同组的也要在：{tools:?}");

    let tools = first_request_tools(false).await;
    assert!(has(&tools, "ToolSearch"), "延迟机制得是开着的：{tools:?}");
    assert!(!has(&tools, "BrowserNavigate"), "没用过的照旧延迟：{tools:?}");
}

/// 编辑后重发：截到那条提问（含）、换掉它的字、附件原位保留；
/// 重启重放出来和内存一致。只认用户提问，改回复走「编辑」那条路。
#[tokio::test]
async fn 编辑后重发_截到提问并换字_重放一致() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    // 第二条提问带一张图：改字不该把图弄丢。
    let with_image = Message::User {
        id: MessageId::from_raw("m2"),
        content: vec![
            UserContent::Attachment(Attachment::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            }),
            UserContent::Text {
                text: "第二问（原）".into(),
            },
        ],
        meta: MessageMeta::default(),
    };
    for m in [
        hist_user("m1", "第一问"),
        hist_assistant("a1", "第一答"),
        with_image.clone(),
        hist_assistant("a2", "第二答"),
        hist_user("m3", "第三问"),
        hist_assistant("a3", "第三答"),
    ] {
        s.history.lock().await.push(m.clone());
        if let Some(p) = &s.persist {
            p.log.append(&m);
        }
    }
    s.flush_log().await;

    // 只认用户提问。
    assert!(
        s.truncate_to_edited_prompt("a2", "改回复", None)
            .await
            .is_err(),
        "从助手消息重发要被拒"
    );
    assert!(
        s.truncate_to_edited_prompt("ghost", "x", None)
            .await
            .is_err()
    );

    s.truncate_to_edited_prompt("m2", "第二问（改）", None)
        .await
        .expect("能重发");

    let hist = s.history().await;
    assert_eq!(hist.len(), 3, "截到 m2（含）：{hist:?}");
    let Message::User { content, meta, .. } = &hist[2] else {
        panic!("末条是提问")
    };
    assert!(
        meta.created_at_ms.is_some(),
        "重发要换上这次的时刻，不能沿用第一次"
    );
    assert!(
        content
            .iter()
            .any(|c| matches!(c, UserContent::Attachment(Attachment::Image { .. }))),
        "图片要原位保留：{content:?}"
    );
    assert!(
        content
            .iter()
            .any(|c| matches!(c, UserContent::Text { text } if text == "第二问（改）")),
        "文字要换成新的：{content:?}"
    );

    s.flush_log().await;
    let parts = store.load_parts(&id).await;
    assert_eq!(parts.live, hist, "重启重放出来必须和内存一致");
}

/// 编辑后重发也可以把图整表换掉（含删光）。
#[tokio::test]
async fn 编辑后重发_可以换掉或删掉图片() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    let with_image = Message::User {
        id: MessageId::from_raw("m1"),
        content: vec![
            UserContent::Attachment(Attachment::Image {
                media_type: "image/png".into(),
                data: "OLD".into(),
            }),
            UserContent::Text {
                text: "看这张".into(),
            },
        ],
        meta: MessageMeta::default(),
    };
    s.history.lock().await.push(with_image);
    if let Some(p) = &s.persist {
        p.log.append(&s.history.lock().await[0]);
    }
    s.flush_log().await;

    s.truncate_to_edited_prompt(
        "m1",
        "换成这张",
        Some(vec![ImageInput {
            media_type: "image/jpeg".into(),
            data: "NEW".into(),
        }]),
    )
    .await
    .expect("能换图");

    let hist = s.history().await;
    let Message::User { content, .. } = &hist[0] else {
        panic!("提问");
    };
    assert!(matches!(
        &content[0],
        UserContent::Attachment(Attachment::Image { data, .. }) if data == "NEW"
    ));

    s.truncate_to_edited_prompt("m1", "不要图了", Some(vec![]))
        .await
        .expect("能删图");
    let hist = s.history().await;
    let Message::User { content, .. } = &hist[0] else {
        panic!("提问");
    };
    assert!(
        !content
            .iter()
            .any(|c| matches!(c, UserContent::Attachment(a) if a.is_user_image())),
        "图该删干净：{content:?}"
    );

    s.flush_log().await;
    let parts = store.load_parts(&id).await;
    assert_eq!(parts.live, hist, "换图也要能重放");
}

/// 上下文编辑改的是活历史和 transcript 两份，重启后必须还是改过的样子。
#[tokio::test]
async fn 编辑消息改历史也改记录() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    for m in [hist_user("m1", "第一句"), hist_assistant("a1", "答错了")] {
        s.history.lock().await.push(m.clone());
        if let Some(p) = &s.persist {
            p.log.append(&m);
        }
    }

    s.edit_message("a1", "改对了", None).await.expect("能编辑");

    let hist = s.history().await;
    assert_eq!(hist[1], hist_assistant("a1", "改对了"), "内存里是新文本");

    s.flush_log().await;
    let parts = store.load_parts(&id).await;
    assert_eq!(parts.live[1], hist_assistant("a1", "改对了"), "重启后也是");

    // 空文本不是编辑，指路删除。
    assert!(s.edit_message("a1", "  ", None).await.is_err());
    // 不存在的消息要报得出来。
    assert!(s.edit_message("ghost", "x", None).await.is_err());
}

/// 会话摘录跟着上下文变：编辑后是新文本、删除后不再出现、改名后
/// INDEX 跟着换；首条消息里带会话 id；写入器没挂或关掉时一切照常。
// 豁免理由：测试直接读临时目录里的摘录文件核对落盘结果。
#[allow(clippy::disallowed_methods)]
#[tokio::test]
async fn 摘录跟着编辑_删除_改名走() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: root.clone(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        root.clone(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    // 没挂写入器：提示词不指路、首条消息不带 id、刷新是空操作。
    assert!(s.digests_dir().is_none());
    assert!(s.session_id_note().is_none());
    s.refresh_digest().await;

    let writer = Arc::new(crate::digest::DigestWriter::new(
        dir.path().to_path_buf(),
        Arc::clone(&store),
        Arc::new(riot_providers::watchdog::TokioClock),
    ));
    s.attach_digests(Arc::clone(&writer));
    let digest_path = writer.project_dir(&root).expect("开着").join("s1.md");
    assert_eq!(s.digests_dir().as_deref(), digest_path.parent());
    let note = s.session_id_note().expect("开着就带 id");
    let Attachment::SystemReminder { text } = note else {
        panic!("要走 system-reminder：{note:?}")
    };
    assert!(text.contains("`s1`"), "{text}");

    for m in [
        hist_user("m1", "第一轮的提问"),
        hist_assistant("a1", "答错了"),
        hist_user("m2", "第二轮的提问"),
        hist_assistant("a2", "第二轮的回答"),
    ] {
        s.history.lock().await.push(m.clone());
        if let Some(p) = &s.persist {
            p.log.append(&m);
        }
    }
    // hydrate 会去读 transcript：先让它落盘，否则水合读到半截。
    s.flush_log().await;

    s.edit_message("a1", "改对了", None).await.expect("能编辑");
    let text = std::fs::read_to_string(&digest_path).expect("编辑后摘录存在");
    assert!(
        text.contains("改对了") && !text.contains("答错了"),
        "{text}"
    );
    assert!(text.contains("第二轮的提问"), "{text}");

    s.delete_message("a2").await.expect("能删除");
    let text = std::fs::read_to_string(&digest_path).unwrap();
    assert!(!text.contains("第二轮"), "删掉的一轮不能留在摘录里：{text}");
    assert!(text.contains("第一轮的提问"), "{text}");

    s.set_title(Some("我起的名".into())).await;
    let text = std::fs::read_to_string(&digest_path).unwrap();
    assert!(text.contains("title: 我起的名"), "{text}");
    let idx = std::fs::read_to_string(digest_path.parent().unwrap().join("INDEX.md")).unwrap();
    assert!(idx.contains("我起的名") && idx.contains("s1.md"), "{idx}");

    // 关掉之后：提示词不指路，刷新不写。
    writer.set_enabled(false);
    assert!(s.digests_dir().is_none());
    assert!(s.session_id_note().is_none());
}

/// 删除按轮成对：点回复删的是"提问 + 回复"这一轮，历史和
/// transcript 都不留，前后两轮原样。
#[tokio::test]
async fn 删除回复连提问一起删() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    for m in [
        hist_user("m1", "第一句"),
        hist_assistant("a1", "不想要的回复"),
        hist_user("m2", "第二句"),
        hist_assistant("a2", "留下的回复"),
    ] {
        s.history.lock().await.push(m.clone());
        if let Some(p) = &s.persist {
            p.log.append(&m);
        }
    }

    s.delete_message("a1").await.expect("能删除");

    let hist = s.history().await;
    assert_eq!(
        hist.iter().map(|m| m.id().as_str()).collect::<Vec<_>>(),
        vec!["m2", "a2"],
        "回复连着它的提问一起删，后一轮不动"
    );

    s.flush_log().await;
    let parts = store.load_parts(&id).await;
    assert_eq!(
        parts
            .live
            .iter()
            .map(|m| m.id().as_str())
            .collect::<Vec<_>>(),
        vec!["m2", "a2"],
        "重启后也不回来：{parts:?}"
    );
}

/// 删除中间一轮：前后两轮贴上，形状仍是 user 开头、user/assistant
/// 交替 —— 成对删除天然不会造出服务方拒绝的历史。
#[tokio::test]
async fn 删除中间一轮前后保留() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    s.history.lock().await.extend([
        hist_user("m1", "第一轮"),
        hist_assistant("a1", "第一轮回复"),
        hist_user("m2", "中间那轮"),
        hist_assistant("a2", "中间那轮回复"),
        hist_user("m3", "第三轮"),
        hist_assistant("a3", "第三轮回复"),
    ]);

    // 点提问和点回复删的是同一轮。
    s.delete_message("m2").await.expect("能删中间一轮");
    assert_eq!(
        s.history()
            .await
            .iter()
            .map(|m| m.id().as_str())
            .collect::<Vec<_>>(),
        vec!["m1", "a1", "m3", "a3"]
    );
}

/// 例外：提问发出去、模型没来得及回应就被停了 —— 这一轮只有提问，
/// 删除也就只删它，不碰前一轮的回复。
#[tokio::test]
async fn 没有回应的提问只删自己() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    s.history.lock().await.extend([
        hist_user("m1", "第一句"),
        hist_assistant("a1", "回复"),
        hist_user("m2", "被取消的提问"),
    ]);

    s.delete_message("m2").await.expect("能删");
    assert_eq!(
        s.history()
            .await
            .iter()
            .map(|m| m.id().as_str())
            .collect::<Vec<_>>(),
        vec!["m1", "a1"],
        "只删没有回应的提问自己"
    );
}

/// 带工具调用的轮整轮消失：tool_use 和 tool_result 一起走，
/// 不留悬空配对；插话开启的下一轮不受影响。
#[tokio::test]
async fn 删除带工具调用的轮不留悬空配对() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let with_tool = Message::Assistant {
        id: MessageId::from_raw("a1"),
        content: vec![
            riot_protocol::message::AssistantContent::Text {
                text: "我来读一下".into(),
            },
            riot_protocol::message::AssistantContent::ToolUse {
                id: riot_protocol::id::ToolUseId::from_raw("tu1"),
                name: "Read".into(),
                input: serde_json::json!({}),
            },
        ],
        usage: None,
        meta: MessageMeta::default(),
    };
    s.history.lock().await.extend([
        hist_user("m1", "读一下"),
        with_tool,
        hist_tool_result("t1", "tu1"),
        hist_assistant("a2", "读完了"),
        hist_user("m2", "插话开启的下一轮"),
        hist_assistant("a3", "下一轮回复"),
    ]);

    s.delete_message("a1").await.expect("能删");
    let hist = s.history().await;
    assert_eq!(
        hist.iter().map(|m| m.id().as_str()).collect::<Vec<_>>(),
        vec!["m2", "a3"],
        "提问、工具调用、工具结果、收尾回复一轮全走"
    );
    assert!(
        hist.iter().all(|m| m.tool_use_ids().is_empty()),
        "不留悬空的 tool_use"
    );
}

/// 已经说出口的半截回答要留下，而且要留得住（重启还在）。
///
/// 按停止常常是"够了，别说了"—— 用户读到一半的东西不该在 Done
/// 到达的那一瞬间整段消失。
#[tokio::test]
async fn 被打断的半截回答定稿进历史() {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Arc::new(riot_store::Transcripts::new(dir.path()));
    let id = SessionId::from_raw("s1");
    let log = store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        created_at_ms: 0,
    });
    let s = Session::new(
        id.clone(),
        dir.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(&store),
            log,
            artifacts_root: dir.path().join("artifacts"),
        }),
    );

    {
        let mut live = s.live_stream.lock().await;
        live.text.push_str("先说一半");
        live.thinking.push_str("想了很久");
    }
    let msg = s
        .finalize_partial("deepseek-chat", 1_700_000_000_000)
        .await
        .expect("有半截正文就该定稿");
    match &msg {
        Message::Assistant { content, meta, .. } => {
            assert_eq!(content.len(), 1, "思考不定稿：没有签名，回喂给模型是错的");
            assert!(meta.interrupted, "界面靠它标注'已中断'");
            assert_eq!(
                meta.created_at_ms,
                Some(1_700_000_000_000),
                "半截回答也是一条消息，界面要显示它的时间"
            );
        }
        other => panic!("该是一条助手消息：{other:?}"),
    }
    assert_eq!(s.history().await.len(), 1);
    assert!(
        s.live_stream.lock().await.text.is_empty(),
        "缓冲要清空，否则下一轮会把这段再定稿一遍"
    );

    s.flush_log().await;
    let parts = store.load_parts(&id).await;
    assert_eq!(parts.live.len(), 1, "重启后还得在：{parts:?}");

    // 没说过话的那一轮不该凭空长出一条空消息。
    assert!(
        s.finalize_partial("deepseek-chat", 1_700_000_001_000)
            .await
            .is_none()
    );
}

/// 思考不算产出：模型转了几秒圈就被停，那句提问照样回输入框。
///
/// 这条用例来自一次实测 —— 之前只要模型开始思考就算"有产出"，用户
/// 按停止之后思考被丢弃（不落盘），提问却留在了对话里：屏幕上是一条
/// 没人应答的消息，而输入框是空的。
#[test]
fn 思考和半截正文都不算产出() {
    use riot_protocol::event::StreamDelta;

    let m = MessageId::from_raw("m1");
    assert!(!leaves_a_trace(&AgentEvent::Delta(StreamDelta::Thinking {
        message_id: m.clone(),
        text: "让我想想".into(),
    })));
    assert!(
        !leaves_a_trace(&AgentEvent::Delta(StreamDelta::Text {
            message_id: m.clone(),
            text: "好的".into(),
        })),
        "半截正文同样不落盘，取消之后界面也会清掉"
    );
    assert!(leaves_a_trace(&AgentEvent::Message(hist_assistant(
        "a1",
        "答完了"
    ))));
}

/// 模型已经答过话就不能撤：撤了会在上下文里留下一个悬空的回答。
#[tokio::test]
async fn 产出过的那一轮不撤回提问() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    s.history
        .lock()
        .await
        .extend([hist_user("m1", "问题"), hist_assistant("a1", "半句答")]);

    assert_eq!(
        s.withdraw_prompt(&MessageId::from_raw("m1")).await,
        None,
        "末尾已经不是那条提问了"
    );
    assert_eq!(s.history().await.len(), 2, "什么都不该动");
}

/// 关会话 / 退应用的取消不是"用户按了停止"。
///
/// 混为一谈的话，退出时正等着首字的那一轮会把用户的提问撤掉 ——
/// 下次打开，他发过的话没了，而且没有任何地方能解释去哪了。
#[tokio::test]
async fn 关会话的取消不算用户按停止() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    *s.running.lock().await = Some(CancellationToken::new());
    assert!(s.abort_turn().await);
    assert!(!s.stopped_by_user.load(Ordering::Relaxed));

    assert!(s.interrupt().await);
    assert!(s.stopped_by_user.load(Ordering::Relaxed));

    // 没有轮子在跑时按停止不留痕 —— 否则这个标志会跨到下一轮去。
    let idle = Session::new(
        SessionId::from_raw("s2"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    assert!(!idle.interrupt().await);
    assert!(!idle.stopped_by_user.load(Ordering::Relaxed));
}

#[tokio::test]
async fn 忙时拒绝重新生成() {
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    ));
    *s.running.lock().await = Some(CancellationToken::new());
    let err = s
        .regenerate("a1", test_model(), test_caps(), test_sink(), test_limits())
        .await
        .expect_err("忙着不该开重新生成");
    assert_eq!(err, SessionError::Busy, "{err}");
}

#[tokio::test]
async fn bash_的预览是命令本身() {
    let tools = riot_tools::tools::builtin();
    let bash = tools
        .iter()
        .find(|t| t.name() == "Bash")
        .expect("有 Bash 工具");

    let p = preview_of(
        bash.as_ref(),
        &serde_json::json!({ "command": "rm -rf build" }),
        std::path::Path::new("/w"),
        &SystemFs::new(),
    )
    .await;
    match p {
        AskPreview::Command { command, .. } => assert_eq!(command, "rm -rf build"),
        other => panic!("弹窗必须显示完整命令，否则用户是在盲签：{other:?}"),
    }
}

/// 删文件的弹窗要把**要删掉的正文**摆出来。入参里只有路径，正文得
/// 去盘上读 —— 只显示路径等于让用户盲签一次删除。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn delete_的预览带正文前几行() {
    let dir = tempfile::tempdir().expect("临时目录");
    let file = dir.path().join("old.rs");
    tokio::fs::write(&file, "fn a() {}\nfn b() {}\nfn c() {}\n")
        .await
        .expect("写");

    let p = preview_of(
        &riot_tools::tools::Delete,
        &serde_json::json!({ "path": "old.rs" }),
        dir.path(),
        &SystemFs::new(),
    )
    .await;
    match p {
        AskPreview::FileDelete {
            path,
            preview,
            lines,
            truncated,
        } => {
            assert_eq!(path, std::path::PathBuf::from("old.rs"));
            assert_eq!(lines, 3);
            assert!(!truncated);
            assert!(preview.contains("fn b() {}"), "{preview}");
        }
        other => panic!("该是 FileDelete：{other:?}"),
    }

    // 文件已经不在了：不因此拒绝弹窗，退回只有路径的预览
    tokio::fs::remove_file(&file).await.expect("删");
    let p = preview_of(
        &riot_tools::tools::Delete,
        &serde_json::json!({ "path": "old.rs" }),
        dir.path(),
        &SystemFs::new(),
    )
    .await;
    match p {
        AskPreview::FileDelete { lines, preview, .. } => {
            assert_eq!(lines, 0);
            assert!(preview.is_empty());
        }
        other => panic!("该是 FileDelete：{other:?}"),
    }
}

// ── 环境感知（docs/ENV_DESIGN.md）───────────────────────────────

/// 按脚本吐快照的探针替身。脚本项为 `None` 表示这一轮采样失败
/// （探针断了）；脚本耗尽后也一律失败。
struct FakeEnv(std::sync::Mutex<Vec<Option<riot_protocol::env::EnvSnapshot>>>);

impl FakeEnv {
    fn new(snaps: Vec<riot_protocol::env::EnvSnapshot>) -> Arc<Self> {
        Self::script(snaps.into_iter().map(Some).collect())
    }

    fn script(snaps: Vec<Option<riot_protocol::env::EnvSnapshot>>) -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(snaps)))
    }
}

#[async_trait::async_trait]
impl riot_protocol::env::EnvProbe for FakeEnv {
    async fn sample(&self) -> Option<riot_protocol::env::EnvSnapshot> {
        let mut g = self.0.lock().expect("脚本锁");
        if g.is_empty() { None } else { g.remove(0) }
    }
}

fn env_snap(terms: &[(u32, &str, bool)]) -> riot_protocol::env::EnvSnapshot {
    riot_protocol::env::EnvSnapshot {
        mine: terms
            .iter()
            .map(|(id, cmd, running)| riot_protocol::terminal::TerminalInfo {
                id: *id,
                title: format!("t{id}"),
                command: Some((*cmd).to_owned()),
                running: *running,
                shared: false,
            })
            .collect(),
        shared: vec![],
        unshared_count: 0,
        browser: None,
        alerts: vec![],
    }
}

fn quiet_snap() -> riot_protocol::env::EnvSnapshot {
    env_snap(&[])
}

fn env_texts(parts: &[UserContent]) -> Vec<String> {
    parts
        .iter()
        .filter_map(|c| match c {
            UserContent::Attachment(Attachment::Environment { text }) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// 只挑快照附件（以快照头开场的那些）。轮首状态行（时钟/间隔/档位）
/// 每轮都在，断言"快照发没发"必须把它滤掉。
fn snap_texts(parts: &[UserContent]) -> Vec<String> {
    env_texts(parts)
        .into_iter()
        .filter(|t| t.starts_with(crate::env::SNAPSHOT_HEADER))
        .collect()
}

/// 差分注入的核心不变量：没变化 = 不重发快照。防的是上下文膨胀 ——
/// 每轮复读一遍环境，长会话里会堆出几十份一样的快照。
#[tokio::test]
async fn 环境快照_变化才发_不变只剩时钟行() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let a = env_snap(&[(3, "pnpm dev", true)]);
    s.attach_env(FakeEnv::new(vec![
        a.clone(),
        a.clone(),
        env_snap(&[(3, "pnpm dev", false)]),
    ]));

    // 第一轮：有东西，注入全量。
    let first = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert_eq!(snap_texts(&first).len(), 1, "首轮该注入");
    assert!(snap_texts(&first)[0].contains("[3]"), "{first:?}");

    // 第二轮：一模一样，快照不重发，只剩轮首状态行。
    let second = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert!(
        snap_texts(&second).is_empty(),
        "没变化不该重发快照：{second:?}"
    );
    assert_eq!(second.len(), 1, "只该剩一条轮首状态行：{second:?}");

    // 第三轮：服务退出了（running 翻转），差分触发。
    let third = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert_eq!(snap_texts(&third).len(), 1, "状态变了该再注入");
    assert!(snap_texts(&third)[0].contains("exited"), "{third:?}");
}

/// 首轮对着空环境不说话；但从有到无是变化，要说。
#[tokio::test]
async fn 环境快照_首轮安静跳过_从有到无要说() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    s.attach_env(FakeEnv::new(vec![
        quiet_snap(),
        env_snap(&[(3, "pnpm dev", true)]),
        quiet_snap(),
    ]));

    assert!(
        snap_texts(&s.env_prelude(0, 0, None, 0, 100_000).await).is_empty(),
        "对着空房间描述空房间是噪音"
    );
    assert!(
        !snap_texts(&s.env_prelude(0, 0, None, 0, 100_000).await).is_empty(),
        "终端出现了该说"
    );
    let gone = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert!(
        snap_texts(&gone)[0].contains("No terminal in the panel is visible to you"),
        "从有到无也是变化：{gone:?}"
    );
}

/// 探针拿不到（宿主没装配）不发快照、不误报作废 —— 从没注入过
/// 快照的会话谈不上"过期"。时钟行照发：感知是锦上添花，时间不是。
#[tokio::test]
async fn 环境快照_探针不可用_只有时钟行且不误报作废() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    // 不 attach：默认 NoEnvProbe。
    let parts = s.env_prelude(0, 0, None, 50_000, 100_000).await;
    assert_eq!(parts.len(), 1, "{parts:?}");
    assert!(snap_texts(&parts).is_empty());
    assert!(
        !env_texts(&parts)[0].contains("Environment sampling failed"),
        "从没有过快照就不该宣告作废：{parts:?}"
    );
}

/// 时钟行每轮必发：消息在 wire 上不带时间戳，这一行是模型唯一的钟。
/// 不做差分 —— "没变化就不发"对时间没有意义。
#[tokio::test]
async fn 轮首时钟行_每轮都发_按时区渲染() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    // 2026-08-31T08:37Z，东八区 = 16:37 周一。
    let monday = 1_788_165_420_000u64;
    let p1 = s.env_prelude(monday, 480, None, 0, 100_000).await;
    assert!(
        env_texts(&p1)[0].contains("2026-08-31 (Monday) 16:37, UTC+8"),
        "{p1:?}"
    );
    // 一分钟后再来一轮，照发新时刻。
    let p2 = s.env_prelude(monday + 60_000, 480, None, 0, 100_000).await;
    assert!(env_texts(&p2)[0].contains("16:38"), "{p2:?}");
}

/// 间隔超过阈值要显式警示；正常节奏和没有时间戳的老历史都不说。
#[tokio::test]
async fn 轮首间隔_大间隔警示_小间隔与无戳沉默() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let now = 1_788_165_420_000u64;

    let gapped = s
        .env_prelude(now, 0, Some(now - 5 * 3_600_000), 0, 100_000)
        .await;
    assert!(
        env_texts(&gapped)[0].contains("About 5 hours have passed"),
        "{gapped:?}"
    );

    let recent = s
        .env_prelude(now, 0, Some(now - 10 * 60_000), 0, 100_000)
        .await;
    assert!(
        !env_texts(&recent)[0].contains("have passed"),
        "十分钟是正常停顿：{recent:?}"
    );

    let unstamped = s.env_prelude(now, 0, None, 0, 100_000).await;
    assert!(
        !env_texts(&unstamped)[0].contains("have passed"),
        "老 transcript 没有时间戳，不能编一个间隔出来：{unstamped:?}"
    );
}

/// 采样失败不再沉默：有指纹就宣告作废（只说一次），恢复后全量重发。
/// 否则「没有新快照就是没变」会把探针断供反向背书成"一切照旧"。
#[tokio::test]
async fn 环境快照_采样失败宣告作废_恢复后全量重发() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let a = env_snap(&[(3, "pnpm dev", true)]);
    s.attach_env(FakeEnv::script(vec![
        Some(a.clone()),
        None,
        None,
        Some(a.clone()),
    ]));

    assert_eq!(
        snap_texts(&s.env_prelude(0, 0, None, 0, 100_000).await).len(),
        1,
        "第一轮正常注入"
    );

    let outage = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert!(
        env_texts(&outage)[0].contains("Environment sampling failed"),
        "断供必须宣告旧快照作废：{outage:?}"
    );
    assert!(snap_texts(&outage).is_empty());

    let outage2 = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert!(
        !env_texts(&outage2)[0].contains("Environment sampling failed"),
        "连续断供只唠叨一次：{outage2:?}"
    );

    let recovered = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert_eq!(
        snap_texts(&recovered).len(),
        1,
        "恢复采样后指纹已清，必须全量重发：{recovered:?}"
    );
    assert!(snap_texts(&recovered)[0].contains("[3]"), "{recovered:?}");
}

/// 档位只在向上越档时说一次；压缩重置后允许再说。
#[tokio::test]
async fn 上下文档位_越档才说_压缩后重置() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let q = quiet_snap;
    s.attach_env(FakeEnv::new(vec![q(), q(), q(), q(), q()]));

    assert!(
        !env_texts(&s.env_prelude(0, 0, None, 40_000, 100_000).await)[0]
            .contains("of the context is used"),
        "50% 以下不说话"
    );
    let at72 = s.env_prelude(0, 0, None, 72_000, 100_000).await;
    assert!(
        env_texts(&at72)[0].contains("72%"),
        "越过 70 档要报实际百分比：{at72:?}"
    );
    assert!(
        !env_texts(&s.env_prelude(0, 0, None, 73_000, 100_000).await)[0]
            .contains("of the context is used"),
        "同档内不重复唠叨"
    );

    // 模拟压缩重置（compact_history 里那两行的镜像）。
    *s.env_memory.lock().await = EnvMemory::default();
    let after = s.env_prelude(0, 0, None, 60_000, 100_000).await;
    assert!(
        env_texts(&after)[0].contains("60%"),
        "压缩归零后再次越档要能说：{after:?}"
    );
}

/// 告警走 system-reminder、带防分心护栏，且不受快照指纹影响。
#[tokio::test]
async fn 环境告警_独立于快照差分() {
    let s = Session::new(SessionId::from_raw("s1"), std::env::temp_dir(), None);
    let base = env_snap(&[(3, "pnpm dev", true)]);
    let mut alerted = base.clone();
    alerted.alerts.push(riot_protocol::env::EnvAlert {
        terminal_id: 3,
        title: "t3".into(),
        excerpt: "Error: EADDRINUSE".into(),
    });
    s.attach_env(FakeEnv::new(vec![base, alerted]));

    let _ = s.env_prelude(0, 0, None, 0, 100_000).await;
    // 第二轮快照文本没变（alerts 不进指纹），但告警要出来。
    let second = s.env_prelude(0, 0, None, 0, 100_000).await;
    assert!(
        snap_texts(&second).is_empty(),
        "快照没变不该重发：{second:?}"
    );
    let reminders: Vec<&String> = second
        .iter()
        .filter_map(|c| match c {
            UserContent::Attachment(Attachment::SystemReminder { text }) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(reminders.len(), 1, "{second:?}");
    assert!(reminders[0].contains("EADDRINUSE"), "{reminders:?}");
    assert!(
        reminders[0].contains("do NOT comment on it"),
        "防分心护栏：{reminders:?}"
    );
}

// 下面这组回退测试在临时目录里摆真实文件，被测的正是"真写盘"。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 回退留下提问并写回文件_redo能还原() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    let n = dir.path().join("n.rs");
    tokio::fs::write(&a, "at-c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    tokio::fs::write(&a, "at-d\n").await.unwrap();
    tokio::fs::write(&n, "new\n").await.unwrap();
    s.file_state.note_baseline(n.clone(), None);

    let result = s.restore("u1").await.expect("restore");
    assert!(result.failed.is_empty(), "{result:?}");
    let hist = s.history().await;
    assert_eq!(hist.last().map(|m| m.id().as_str()), Some("u1"));
    assert_eq!(hist.len(), 1);
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "at-c\n");
    assert!(!n.exists(), "切片之后新建的文件应删掉");
    assert!(s.redo_available());

    assert!(
        s.file_state.baselines().iter().all(|(p, _)| p != &n),
        "回退后新建文件的基线要摘掉"
    );

    let redone = s.redo().await.expect("redo");
    assert!(redone.failed.is_empty(), "{redone:?}");
    let hist = s.history().await;
    assert_eq!(hist.len(), 3);
    assert_eq!(hist.last().map(|m| m.id().as_str()), Some("u2"));
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "at-d\n");
    assert_eq!(tokio::fs::read_to_string(&n).await.unwrap(), "new\n");
    assert!(!s.redo_available());
    assert!(
        s.file_state
            .baselines()
            .iter()
            .any(|(p, b)| p == &n && b.is_none()),
        "前进要把回退时摘掉的基线补回来，不然改动栏里它没了：{:?}",
        s.file_state.baselines()
    );
}

/// 每轮的改动卡：只算那一轮，两轮之间用户自己改的不算进任何一轮。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 每轮改动只算那一轮自己的() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    let n = dir.path().join("n.rs");
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.append(&hist_user("more", "轮中插话，没有切片"));
        p.log.append(&hist_user("u3", "E"));
        p.log.flush().await;
    }
    let end = async |id: &str| {
        let changed = s.write_head_checkpoint().await;
        s.write_turn_end(Some(&MessageId::from_raw(id)), changed).await;
    };
    // 第一轮：第一次动 a.rs，切片里没有它，起点取基线。
    s.capture_checkpoint("u1").await;
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    tokio::fs::write(&a, "one\n").await.unwrap();
    end("u1").await;
    // 两轮之间用户手改。
    tokio::fs::write(&a, "one\nhand\n").await.unwrap();
    // 第二轮：再改 a.rs，新建 n.rs。
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "one\nhand\ntwo\n").await.unwrap();
    s.file_state.note_baseline(n.clone(), None);
    tokio::fs::write(&n, "new\n").await.unwrap();
    end("u2").await;
    // 第三轮什么都没改。
    s.capture_checkpoint("u3").await;
    end("u3").await;

    let brief = |t: &riot_protocol::TurnChanges| {
        let files: Vec<_> = t
            .changes
            .iter()
            .map(|c| (c.path.clone(), c.status, c.added, c.removed))
            .collect();
        (t.message_id.clone(), files)
    };
    use riot_protocol::ChangeStatus::{Created, Modified};
    let want = vec![
        ("u1".into(), vec![("a.rs".into(), Modified, 1, 1)]),
        (
            "u2".into(),
            vec![
                ("a.rs".into(), Modified, 1, 0),
                ("n.rs".into(), Created, 1, 0),
            ],
        ),
        ("u3".into(), vec![]),
    ];
    let all = s.turn_changes(None).await;
    assert_eq!(all.iter().map(brief).collect::<Vec<_>>(), want);
    assert_eq!(all[1].follow_ups, ["more"]);
    assert!(all[0].follow_ups.is_empty() && all[2].follow_ups.is_empty());
    assert!(all.iter().flat_map(|t| &t.changes).all(|c| c.hunks.is_empty()));
    // 第二次走记下的行数，结果一样；清 blob 也不能清掉终点引用的正文。
    s.write_head_checkpoint().await;
    assert_eq!(s.turn_changes(None).await, all);

    let one = s.turn_changes(Some("u2")).await;
    assert_eq!(one.len(), 1);
    assert_eq!(brief(&one[0]), want[1]);
    assert!(one[0].changes.iter().all(|c| !c.hunks.is_empty()));
    assert_eq!(s.checkpoint_ids(), ["u1", "u2", "u3"], "终点不算提问切片");
}

/// 撤销只动那一轮的文件、不动对话，能恢复；文件后来又改过就一个都不碰。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 撤销一轮的改动再恢复() {
    use riot_protocol::TurnUndo::{Ready, Undone};
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    let n = dir.path().join("n.rs");
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.flush().await;
    }
    let end = async |id: Option<&str>| {
        let changed = s.write_head_checkpoint().await;
        let id = id.map(MessageId::from_raw);
        s.write_turn_end(id.as_ref(), changed).await;
    };
    let read = async |p: &std::path::Path| tokio::fs::read_to_string(p).await.ok();
    let undo_of = async || -> Vec<_> { s.turn_changes(None).await.iter().map(|t| t.undo).collect() };

    // 第一轮改 a、建 n；第二轮只改 a。
    s.capture_checkpoint("u1").await;
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    s.file_state.note_baseline(n.clone(), None);
    tokio::fs::write(&a, "one\n").await.unwrap();
    tokio::fs::write(&n, "new\n").await.unwrap();
    end(Some("u1")).await;
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "two\n").await.unwrap();
    end(Some("u2")).await;
    assert_eq!(undo_of().await, [Ready, Ready]);

    // a 被第二轮改过：第一轮撤不了，n 也不能动。
    let err = s.undo_turn("u1", false).await.expect_err("有冲突");
    assert!(format!("{err:?}").contains("undoConflict"), "{err:?}");
    assert_eq!(read(&a).await.as_deref(), Some("two\n"));
    assert_eq!(read(&n).await.as_deref(), Some("new\n"));
    assert!(s.undo_note().is_none());

    // 从后往前撤就行。
    s.undo_turn("u2", false).await.expect("撤第二轮");
    assert_eq!(read(&a).await.as_deref(), Some("one\n"));
    s.undo_turn("u1", false).await.expect("撤第一轮");
    assert_eq!(read(&a).await.as_deref(), Some("v0\n"));
    assert_eq!(read(&n).await, None);
    assert_eq!(undo_of().await, [Undone, Undone]);
    assert_eq!(s.history().await.len(), 4, "对话不动");
    assert!(!s.restore_preview("u2").await.expect("预览").dirty);

    // 撤销后的唤醒轮什么都没改：卡片还在，还能恢复。
    end(None).await;
    assert_eq!(undo_of().await, [Undone, Undone]);

    // 模型只被告知一次。
    let Some(Attachment::SystemReminder { text }) = s.undo_note() else {
        panic!("该告诉模型");
    };
    assert!(text.contains("a.rs, n.rs"), "{text}");
    assert!(s.undo_note().is_none());

    s.undo_turn("u1", true).await.expect("恢复第一轮");
    assert_eq!(read(&a).await.as_deref(), Some("one\n"));
    assert_eq!(read(&n).await.as_deref(), Some("new\n"));
    assert_eq!(undo_of().await, [Ready, Undone]);
    // 恢复又撤、中间没说过话：抵消。
    s.undo_turn("u1", false).await.expect("再撤");
    assert!(s.undo_note().is_none());
    s.undo_turn("u1", true).await.expect("再恢复");

    // 「回退」把第二轮之前的样子写回来，没说出口的撤销作废。
    s.restore("u2").await.expect("回退");
    assert!(s.undo_note().is_none());
    assert_eq!(read(&a).await.as_deref(), Some("one\n"));
}

/// 老会话没有终点切片：中间的轮退回下一条提问的切片，最后一轮退回 head；
/// 还在跑的那一轮（head 是上一轮留下的）不给。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 没有终点切片时退回后一份快照() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.flush().await;
    }
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    tokio::fs::write(&a, "v0\n").await.unwrap();
    s.capture_checkpoint("u1").await;
    tokio::fs::write(&a, "one\n").await.unwrap();
    s.write_head_checkpoint().await;
    // 文件系统的时间戳可能很粗，隔开一点再拍下一张。
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "two\n").await.unwrap();

    let ids = |v: &[riot_protocol::TurnChanges]| {
        v.iter()
            .map(|t| (t.message_id.clone(), t.changes.len()))
            .collect::<Vec<_>>()
    };
    let running = s.turn_changes(None).await;
    assert_eq!(ids(&running), [("u1".to_owned(), 1)], "第二轮还在跑");

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    s.write_head_checkpoint().await;
    let done = s.turn_changes(None).await;
    assert_eq!(ids(&done), [("u1".to_owned(), 1), ("u2".to_owned(), 1)]);
}

/// Delete 工具删掉的文件要能回退回来、再前进又删掉 —— 这就是它相对
/// `rm` 存在的全部理由。两条路都走：切片里有它（早先轮次碰过）和
/// 切片里没有它（这一轮第一次碰就是删）。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn delete_工具删的文件能回退也能前进() {
    let (s, dir) = compact_session();
    // 工具记基线用的是 canonicalize 过的路径（macOS 的 /var → /private/var），
    // 这里的期望值要按同一口径拼，否则比的是两个字面不同的同一文件。
    let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
    let seen = root.join("seen.rs");
    let fresh = root.join("fresh.rs");
    tokio::fs::write(&seen, "seen-c\n").await.unwrap();
    tokio::fs::write(&fresh, "fresh-v0\n").await.unwrap();
    // seen.rs 早先轮次改过：有基线，进 u1 的切片
    s.file_state
        .note_baseline(seen.clone(), Some("seen-v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;

    // 用真的 Delete 工具删两个文件，文件状态用会话那份
    let ctx = riot_protocol::tool::ToolContext {
        cwd: root.clone(),
        file_state: s.file_state_for_tools(),
        ..tool_ctx()
    };
    for f in ["seen.rs", "fresh.rs"] {
        let out = riot_tools::tools::Delete
            .call(serde_json::json!({ "path": f }), ctx.clone())
            .await;
        assert!(!out.is_error(), "{out:?}");
    }
    assert!(!seen.exists() && !fresh.exists());
    assert!(
        s.file_state
            .baselines()
            .iter()
            .any(|(p, b)| p == &fresh && b.as_deref() == Some("fresh-v0\n")),
        "删除要把删前正文记成基线：{:?}",
        s.file_state.baselines()
    );

    let result = s.restore("u1").await.expect("restore");
    assert!(result.failed.is_empty(), "{result:?}");
    assert_eq!(
        tokio::fs::read_to_string(&seen).await.unwrap(),
        "seen-c\n",
        "切片里的文件回到提问时的样子"
    );
    assert_eq!(
        tokio::fs::read_to_string(&fresh).await.unwrap(),
        "fresh-v0\n",
        "切片之后才第一次碰到的文件回到会话 v0"
    );
    assert!(s.redo_available());

    let redone = s.redo().await.expect("redo");
    assert!(redone.failed.is_empty(), "{redone:?}");
    assert!(!seen.exists(), "前进要把删除重做回去");
    assert!(!fresh.exists(), "前进要把删除重做回去");
    assert!(
        s.file_state
            .baselines()
            .iter()
            .any(|(p, b)| p == &fresh && b.as_deref() == Some("fresh-v0\n")),
        "前进后基线还在，改动栏才继续显示「已删除」：{:?}",
        s.file_state.baselines()
    );
}

/// 用真的 Write 工具新建文件，走一遍真实的轮次收尾（刷 head + gc），
/// 再回退 / 前进。上面那条直接 `note_baseline` 的用例绕过了工具层和
/// 收尾，这里补的就是那两段。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn write_工具新建的文件能回退也能前进() {
    let (s, dir) = compact_session();
    let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
    let n = root.join("sub").join("n.rs");
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;

    let ctx = riot_protocol::tool::ToolContext {
        cwd: root.clone(),
        file_state: s.file_state_for_tools(),
        ..tool_ctx()
    };
    tokio::fs::create_dir_all(root.join("sub")).await.unwrap();
    let out = riot_tools::tools::Write
        .call(
            serde_json::json!({ "path": "sub/n.rs", "content": "new\n" }),
            ctx.clone(),
        )
        .await;
    assert!(!out.is_error(), "{out:?}");
    assert_eq!(tokio::fs::read_to_string(&n).await.unwrap(), "new\n");
    // 轮次收尾
    s.write_head_checkpoint().await;

    let result = s.restore("u1").await.expect("restore");
    assert!(result.failed.is_empty(), "{result:?}");
    assert!(!n.exists(), "切片之后新建的文件回退时要删掉");
    assert!(s.redo_available());

    let redone = s.redo().await.expect("redo");
    assert!(redone.failed.is_empty(), "{redone:?}");
    assert_eq!(
        tokio::fs::read_to_string(&n).await.unwrap(),
        "new\n",
        "前进要把新建的文件写回来"
    );
    assert!(
        s.file_state
            .baselines()
            .iter()
            .any(|(p, b)| p == &n && b.is_none()),
        "前进后基线要回来：{:?}",
        s.file_state.baselines()
    );
}

/// 用户撞上的原样：模型用 `cp` 复制文件，回退时副本要删掉、前进再回来。
/// 真跑 shell —— 被测的正是 Bash 工具前后比对那一段接进会话基线。
#[cfg(unix)]
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn bash_cp_出来的文件能回退也能前进() {
    let (s, dir) = compact_session();
    let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
    let src = root.join("caiwu.txt");
    let copy = root.join("caiwu-copy.txt");
    tokio::fs::write(&src, "riot-change-test\n").await.unwrap();
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "copy 文件"));
        p.log.append(&hist_assistant("a1", "已复制"));
        p.log.append(&hist_user("u2", "D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;

    let ctx = riot_protocol::tool::ToolContext {
        cwd: root.clone(),
        file_state: s.file_state_for_tools(),
        ..tool_ctx()
    };
    let out = riot_tools::tools::Bash
        .call(
            serde_json::json!({
                "command": "cp caiwu.txt caiwu-copy.txt && ls -la caiwu*.txt",
                "description": "复制"
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error(), "{out:?}");
    assert!(copy.exists());
    assert!(
        s.file_state
            .baselines()
            .iter()
            .any(|(p, b)| p == &copy && b.is_none()),
        "cp 出来的副本要记成新增：{:?}",
        s.file_state.baselines()
    );
    s.write_head_checkpoint().await;

    let result = s.restore("u1").await.expect("restore");
    assert!(result.failed.is_empty(), "{result:?}");
    assert!(!copy.exists(), "回退到 cp 之前，副本要删掉");
    assert!(src.exists(), "源文件没动过，不该受影响");

    let redone = s.redo().await.expect("redo");
    assert!(redone.failed.is_empty(), "{redone:?}");
    assert_eq!(
        tokio::fs::read_to_string(&copy).await.unwrap(),
        "riot-change-test\n",
        "前进要把副本写回来"
    );
}

/// 截图里那条：Write 新建的临时文件被 `cd <目录> && rm -f` 清掉之后，
/// 改动栏不该再挂着「新增」。内核这侧的口径是「建了又删等于没动过」——
/// 界面那侧靠 Bash 跑完也刷新改动栏来对齐。
#[cfg(unix)]
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn write_新建再被_cd_rm_删掉_改动清单里不再有它() {
    let (s, dir) = compact_session();
    let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
    let ctx = riot_protocol::tool::ToolContext {
        cwd: root.clone(),
        file_state: s.file_state_for_tools(),
        ..tool_ctx()
    };
    let out = riot_tools::tools::Write
        .call(
            serde_json::json!({ "path": "_scratch.js", "content": "tmp\n" }),
            ctx.clone(),
        )
        .await;
    assert!(!out.is_error(), "{out:?}");
    assert_eq!(
        crate::changes::collect(&root, s.file_state.baselines())
            .await
            .len(),
        1,
        "新建之后改动清单里有它"
    );

    let out = riot_tools::tools::Bash
        .call(
            serde_json::json!({
                "command": format!("cd {} && rm -f _scratch.js && echo cleaned", root.display()),
                "description": "清理"
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error(), "{out:?}");
    assert!(!root.join("_scratch.js").exists());
    assert!(
        crate::changes::collect(&root, s.file_state.baselines())
            .await
            .is_empty(),
        "建了又删等于没动过：{:?}",
        s.file_state.baselines()
    );
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 回退后预览不把回退本身当成手改() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "at-c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    tokio::fs::write(&a, "at-d\n").await.unwrap();
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "at-e\n").await.unwrap();
    s.write_head_checkpoint().await;

    assert!(!s.restore_preview("u2").await.unwrap().dirty);
    s.restore("u2").await.expect("restore u2");
    assert!(
        !s.restore_preview("u1").await.unwrap().dirty,
        "连续回退：上一次回退写的盘不是用户手改"
    );
    s.redo().await.expect("redo");
    assert!(
        !s.restore_preview("u2").await.unwrap().dirty,
        "前进写的盘也不是手改"
    );

    tokio::fs::write(&a, "hand\n").await.unwrap();
    assert!(
        s.restore_preview("u2").await.unwrap().dirty,
        "真手改仍要报出来"
    );
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 重发目标不合法时不动磁盘也不清redo() {
    let (s, dir) = compact_session();
    let s = Arc::new(s);
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    // 给助手 id 也摆一份切片：旧顺序（先写盘再校验）会照着它把文件改掉。
    s.capture_checkpoint("a1").await;
    tokio::fs::write(&a, "d\n").await.unwrap();
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "e\n").await.unwrap();
    s.restore("u2").await.expect("先回退一次，留一层 redo");
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "d\n");
    assert!(s.redo_available());

    // a1 是助手消息，不是能重发的提问：必须在碰磁盘之前就被拒掉。
    let err = s
        .resend_from(
            "a1",
            "改",
            None,
            test_model(),
            test_caps(),
            test_sink(),
            test_limits(),
        )
        .await
        .expect_err("助手消息不能重发");
    assert!(matches!(err, SessionError::Invalid(_)), "{err}");
    assert_eq!(
        tokio::fs::read_to_string(&a).await.unwrap(),
        "d\n",
        "校验失败不能已经把文件回退了"
    );
    assert!(s.redo_available(), "校验失败不能顺手把 Redo 栈清了");
    assert!(s.running.lock().await.is_none(), "running 要放开");
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 切片按内容去重_gc只清没人引用的blob() {
    let (s, dir) = compact_session();
    let ck = s.checkpoints_dir().expect("有持久化就有检查点目录");
    let blobs = |ck: &std::path::Path| {
        std::fs::read_dir(ck.join(crate::checkpoint::BLOBS_DIR))
            .map(|rd| rd.flatten().count())
            .unwrap_or(0)
    };
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "v1\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "A"));
        p.log.append(&hist_assistant("a1", "答 A"));
        p.log.append(&hist_user("u2", "B"));
        p.log.append(&hist_assistant("a2", "答 B"));
        p.log.append(&hist_user("u3", "C"));
        p.log.append(&hist_assistant("a3", "答 C"));
        p.log.flush().await;
    }

    // 三条提问、一次 head，文件一直没变：正文只占一个 blob。
    s.capture_checkpoint("u1").await;
    s.capture_checkpoint("u2").await;
    s.capture_checkpoint("u3").await;
    s.write_head_checkpoint().await;
    assert_eq!(blobs(&ck), 1, "同一份内容不管多少切片引用只存一次");

    tokio::fs::write(&a, "v2\n").await.unwrap();
    s.write_head_checkpoint().await;
    assert_eq!(blobs(&ck), 2, "内容变了才多一份");

    // 回退：redo 层带上当前正文 v2 和基线 v0。
    s.restore("u2").await.expect("restore");
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "v1\n");
    assert_eq!(blobs(&ck), 3, "v1 / v2 / v0 都还有人引用，gc 不能动");

    // 前进：redo 层弹掉，v0 再没人引用；v2 回到 head 里仍被引用。
    s.redo().await.expect("redo");
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "v2\n");
    assert_eq!(
        blobs(&ck),
        2,
        "只有弹掉的 redo 层引用的 v0 被清掉：{:?}",
        {
            std::fs::read_dir(ck.join(crate::checkpoint::BLOBS_DIR))
                .map(|rd| rd.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
                .unwrap_or_default()
        }
    );
    assert!(
        crate::checkpoint::load_snapshot(&crate::checkpoint::slice_path(&ck, "u1")).is_some(),
        "切片文件本身不受 gc 影响"
    );
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 删除消息清掉redo() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u2").await;
    s.restore("u2").await.expect("restore");
    assert!(s.redo_available());
    s.delete_message("u1").await.expect("删掉前一轮");
    assert!(
        !s.redo_available(),
        "历史形状变了，截下的尾巴接不回原位，Redo 必须作废"
    );
}

/// 回退之后、前进之前，一个恰好在取消前跑完的后台任务把会话唤醒了：唤醒轮
/// 往活历史末尾追加了通知和回复。这时 Redo 必须作废 —— 接回去的旧尾巴会排在
/// 唤醒轮后面，顺序就错了；回退点在归档里时，重启重放还会把唤醒轮那几条整个
/// 丢掉（内存和磁盘对不上）。和用户发新消息同一条规矩：新分支，Redo 作废。
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 唤醒轮清掉redo() {
    let (s, dir) = compact_session();
    let s = Arc::new(s);
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u2").await;
    s.restore("u2").await.expect("restore");
    assert!(s.redo_available());

    let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(vec![vec![
        riot_protocol::provider::ProviderEvent::Message(hist_assistant("a_wake", "收到通知")),
    ]]));
    assert!(s.test_provider.set(scripted as Arc<dyn Provider>).is_ok());
    let cancel = CancellationToken::new();
    *s.running.lock().await = Some(cancel.clone());
    s.run_locked(
        TurnStart::Notices(vec![notice("agt_late")]),
        test_model(),
        test_caps(),
        test_sink(),
        cancel,
        test_limits(),
    )
    .await
    .expect("唤醒轮要跑完");

    assert!(
        s.history().await.iter().any(|m| m.id().as_str() == "a_wake"),
        "唤醒轮的回复该进历史"
    );
    assert!(!s.redo_available(), "唤醒轮开了新分支，Redo 必须作废");
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 连续回退再前进_更早那层还能前进() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "at-c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答 C"));
        p.log.append(&hist_user("u2", "D"));
        p.log.append(&hist_assistant("a2", "答 D"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    tokio::fs::write(&a, "at-d\n").await.unwrap();
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "at-e\n").await.unwrap();

    s.restore("u2").await.expect("先回退最后一条");
    assert_eq!(
        s.history().await.last().map(|m| m.id().as_str()),
        Some("u2")
    );
    assert!(s.redo_available());

    s.restore("u1").await.expect("再回退倒数第二条");
    assert_eq!(
        s.history().await.last().map(|m| m.id().as_str()),
        Some("u1")
    );
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "at-c\n");

    s.redo().await.expect("前进回到 u2");
    let hist = s.history().await;
    assert_eq!(hist.last().map(|m| m.id().as_str()), Some("u2"));
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "at-d\n");
    assert!(
        s.redo_available(),
        "第一次回退的前进还在，气泡应画前进不是回退"
    );

    s.redo().await.expect("再前进回到全部");
    let hist = s.history().await;
    assert_eq!(hist.len(), 4);
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "at-e\n");
    assert!(!s.redo_available());
}

#[tokio::test]
async fn 没有检查点不能回退() {
    let (s, _dir) = compact_session();
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.flush().await;
    }
    let err = s.restore("u1").await.expect_err("该失败");
    assert!(matches!(err, SessionError::Invalid(_)));
}

#[tokio::test]
async fn 忙碌时不能回退() {
    let (s, _dir) = compact_session();
    *s.running.lock().await = Some(CancellationToken::new());
    let err = s.restore("u1").await.expect_err("该忙碌");
    assert!(matches!(err, SessionError::Busy));
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 重发清掉redo() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "c\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "C"));
        p.log.append(&hist_assistant("a1", "答"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    tokio::fs::write(&a, "d\n").await.unwrap();
    s.restore("u1").await.expect("restore");
    assert!(s.redo_available());
    s.apply_checkpoint_if_present("u1").await;
    s.clear_redo();
    assert!(!s.redo_available(), "Resend/Regenerate 之后不能再 Redo");
}

// ── 挂起与续跑（riot_protocol::suspend） ─────────────────────────

/// 模型发一道选择题。提问永远要问人，正好用来走挂起。
fn ask_question(id: &str, tu: &str) -> Message {
    Message::Assistant {
        id: MessageId::from_raw(id),
        content: vec![riot_protocol::message::AssistantContent::ToolUse {
            id: riot_protocol::id::ToolUseId::from_raw(tu),
            name: "AskUserQuestion".into(),
            input: serde_json::json!({
                "question": "存哪里？",
                "options": [
                    { "id": "o0", "label": "本地" },
                    { "id": "o1", "label": "云端" },
                ],
            }),
        }],
        usage: None,
        meta: MessageMeta::default(),
    }
}

/// 装好脚本 provider 和一个活着的出口（续跑走会话自己的出口）。
fn suspend_session(
    dir: &std::path::Path,
    responses: Vec<Vec<riot_protocol::provider::ProviderEvent>>,
) -> (Arc<Session>, Arc<riot_core::testing::ScriptedProvider>) {
    struct Discard;
    impl EventSink for Discard {
        fn send(&self, _event: AgentEvent) -> Result<(), SinkClosed> {
            Ok(())
        }
    }
    let s = Arc::new(Session::new(
        SessionId::from_raw("s1"),
        dir.to_path_buf(),
        None,
    ));
    let scripted = Arc::new(riot_core::testing::ScriptedProvider::new(responses));
    assert!(
        s.test_provider
            .set(Arc::clone(&scripted) as Arc<dyn Provider>)
            .is_ok()
    );
    s.sink().attach(Arc::new(Discard));
    (s, scripted)
}

async fn ask_turn(s: &Arc<Session>) {
    s.run_turn(
        TurnInput {
            text: "帮我存一下".into(),
            ..Default::default()
        },
        test_model(),
        test_caps(),
        s.sink(),
        test_limits(),
    )
    .await
    .expect("这一轮要跑完");
}

#[tokio::test]
// 续跑轮是 spawn 出去的，真睡着等它收场（没有注入时钟可推）。
#[allow(clippy::disallowed_methods)]
async fn 提问挂起_答完续跑_答案就是那条调用的结果() {
    use riot_protocol::provider::ProviderEvent;
    let dir = tempfile::tempdir().expect("临时目录");
    let (s, scripted) = suspend_session(
        dir.path(),
        vec![
            vec![ProviderEvent::Message(ask_question("a1", "tu_q"))],
            vec![ProviderEvent::Message(hist_assistant("a2", "存到云端了"))],
        ],
    );
    ask_turn(&s).await;

    assert!(!s.is_running().await, "停在等用户决定时会话是空闲的");
    let asks = s.suspended_asks().await;
    assert_eq!(asks.len(), 1, "卡片要留着");
    let last = s.history().await.last().cloned().expect("有历史");
    assert!(
        last.tool_result_ids().is_empty() && !last.tool_use_ids().is_empty(),
        "挂起时不写结果：{last:?}"
    );

    let done = s
        .answer_suspended(
            asks[0].request_id.as_str(),
            PermissionResponse::Allow {
                remember: vec![],
                choice: vec!["o1".into()],
            },
        )
        .await;
    assert_eq!(done, Some(true));
    assert!(s.resume(None, s.sink()).await, "答案收齐要续跑");
    for _ in 0..500 {
        if scripted.requests().len() >= 2 && !s.is_running().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reqs = scripted.requests();
    assert_eq!(reqs.len(), 2, "续跑之后才再请求模型");
    let sent = serde_json::to_string(&reqs[1].messages).expect("可序列化");
    assert!(
        sent.contains("云端"),
        "用户的选择要成为那条调用的结果：{sent}"
    );
    assert!(!sent.contains("Result lost"), "不能被当成孤儿修掉：{sent}");
    assert!(s.suspended_asks().await.is_empty());
}

#[tokio::test]
async fn 没回答直接发新消息_没答的调用补成说明再接上这句话() {
    use riot_protocol::provider::ProviderEvent;
    let dir = tempfile::tempdir().expect("临时目录");
    let (s, scripted) = suspend_session(
        dir.path(),
        vec![
            vec![ProviderEvent::Message(ask_question("a1", "tu_q"))],
            vec![ProviderEvent::Message(hist_assistant("a2", "好，换个做法"))],
        ],
    );
    ask_turn(&s).await;
    s.run_turn(
        TurnInput {
            text: "算了，先不存".into(),
            ..Default::default()
        },
        test_model(),
        test_caps(),
        s.sink(),
        test_limits(),
    )
    .await
    .expect("这一轮要跑完");

    assert!(s.suspended_asks().await.is_empty(), "挂起要被收掉");
    let reqs = scripted.requests();
    assert_eq!(reqs.len(), 2);
    let sent = serde_json::to_string(&reqs[1].messages).expect("可序列化");
    let note = sent
        .find("did not answer and sent a new message")
        .expect("没答的调用要说明原因");
    let prompt = sent.find("算了，先不存").expect("用户这句话要发出去");
    assert!(note < prompt, "结果在前、新消息在后：{sent}");
}

#[tokio::test]
async fn 停在等用户决定时按停止_补成中断结果不开新轮() {
    use riot_protocol::provider::ProviderEvent;
    let dir = tempfile::tempdir().expect("临时目录");
    let (s, scripted) = suspend_session(
        dir.path(),
        vec![vec![ProviderEvent::Message(ask_question("a1", "tu_q"))]],
    );
    ask_turn(&s).await;

    assert!(
        !s.interrupt().await,
        "没有轮在跑，不会再有 Done：回 false 让界面当场收掉忙碌"
    );
    assert!(s.suspended_asks().await.is_empty(), "停止键要收掉挂起");
    let last = s.history().await.last().cloned().expect("有历史");
    assert_eq!(
        last.tool_result_ids(),
        vec![&riot_protocol::id::ToolUseId::from_raw("tu_q")],
        "那条调用要有结果"
    );
    assert!(!s.is_running().await);
    assert_eq!(scripted.requests().len(), 1, "停止不开新轮");
}

#[tokio::test]
async fn 子_agent_的闸不挂起() {
    let s = Session::new(
        SessionId::from_raw("s1"),
        std::path::PathBuf::from("/tmp"),
        None,
    );
    let mut main = gate_with_hooks(&s, serde_json::json!({}));
    main.suspendable = true;
    assert!(!main.for_subagents().suspendable);
}

// ---- 上下文明细 ----

fn spec(name: &str, description: &str) -> riot_protocol::ToolSpec {
    riot_protocol::ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema: serde_json::json!({ "type": "object" }),
    }
}

fn memory_user(id: &str, path: &str, content: &str, text: &str) -> Message {
    Message::User {
        id: MessageId::from_raw(id),
        content: vec![
            UserContent::Attachment(Attachment::Memory {
                path: path.into(),
                content: content.into(),
            }),
            UserContent::Text { text: text.into() },
        ],
        meta: MessageMeta::default(),
    }
}

fn usage_aware() -> UsageAware {
    UsageAware(riot_core::testing::ScriptedProvider::new(Vec::new()))
}

/// 有 usage 时「消息」= 真实占用减固定部分，各项之和对得上真实占用 +
/// 之后新增的估算；工具按内置 / MCP / 技能分开，延迟着的不计入。
#[test]
fn 明细按类别拆开且加总对得上真实占用() {
    let provider = usage_aware();
    let system = format!(
        "{}<user_rules>\n{}\n</user_rules>",
        "s".repeat(4000),
        "r".repeat(400)
    );
    let rules = "r".repeat(400).len() + "<user_rules>\n\n</user_rules>".len();
    let specs = vec![
        spec("Read", &"d".repeat(800)),
        spec("Skill", &"k".repeat(400)),
        spec("mcp__gh__issue", &"m".repeat(200)),
    ];
    let hidden = vec![
        spec("BrowserClick", &"b".repeat(4000)),
        spec("mcp__gh__pr", &"p".repeat(4000)),
    ];
    let history = vec![
        memory_user("u1", "/p/AGENTS.md", &"a".repeat(2000), "第一问"),
        hist_assistant_with_usage("a1", "第一答", 20_000),
        hist_user("u2", "第二问，还没被服务方数过"),
    ];
    let b = breakdown_of(&system, rules, &specs, &hidden, &history, &provider);

    assert_eq!(b.reported, Some(20_010), "input + output");
    assert_eq!(
        b.custom_instructions,
        riot_protocol::provider::estimate_tokens(rules)
    );
    assert_eq!(
        b.system_prompt,
        riot_protocol::provider::estimate_tokens(system.len() - rules)
    );
    assert_eq!(b.mcp_tools.len(), 1);
    assert_eq!(b.mcp_tools[0].name, "mcp__gh__issue");
    assert!(b.skills > 100 && b.system_tools > 200, "{b:?}");
    assert_eq!(b.memory_files.len(), 1);
    assert_eq!(b.memory_files[0].name, "/p/AGENTS.md");
    assert!(b.memory_files[0].tokens >= 500, "{b:?}");
    assert!(
        b.deferred_system_tools >= 1000,
        "延迟的浏览器工具单列：{b:?}"
    );
    assert_eq!(b.deferred_mcp_tools.len(), 1);
    assert_eq!(
        b.since_last_update,
        provider.estimate_tokens_of(&history[2..]),
        "新增的只算最后一次 usage 之后的那段"
    );
    assert!(b.since_last_update > 0);

    let counted = b.system_prompt
        + b.custom_instructions
        + b.system_tools
        + b.skills
        + b.mcp_tools.iter().map(|i| i.tokens).sum::<u32>()
        + b.memory_files.iter().map(|i| i.tokens).sum::<u32>()
        + b.messages;
    assert_eq!(counted, 20_010, "到最后一次 usage 为止的各项正好是真实占用");
    assert_eq!(b.total, 20_010 + b.since_last_update);
}

/// 没有 usage（新会话、刚压缩完）全部按内容估，记忆文件从消息里扣掉。
#[test]
fn 没有_usage_时消息按内容估() {
    let provider = usage_aware();
    let history = vec![
        memory_user("u1", "/p/AGENTS.md", &"a".repeat(2000), "第一问"),
        hist_assistant("a1", "第一答"),
    ];
    let b = breakdown_of("系统", 0, &[], &[], &history, &provider);
    assert_eq!(b.reported, None);
    assert_eq!(b.since_last_update, 0);
    let memory = b.memory_files[0].tokens;
    assert_eq!(b.messages, provider.estimate_tokens_of(&history) - memory);
    assert_eq!(b.total, b.system_prompt + memory + b.messages);
}

/// 估出来的固定部分比真实占用还大时，「消息」夹到 0，不回绕成四十亿。
#[test]
fn 固定部分超过真实占用时消息夹到零() {
    let provider = usage_aware();
    let history = vec![
        hist_user("u1", "问"),
        hist_assistant_with_usage("a1", "答", 10),
    ];
    let b = breakdown_of(&"s".repeat(40_000), 0, &[], &[], &history, &provider);
    assert_eq!(b.messages, 0);
    assert_eq!(b.system_prompt, 10_000);
}

/// 整条装配：没开过轮的会话也能估，Task 和 Schedule 在内置工具里，
/// 自定义指令单独成项。
#[tokio::test]
async fn 会话明细走开轮的同一套装配() {
    let dir = tempfile::tempdir().expect("临时目录");
    let s = Session::new(SessionId::from_raw("s1"), dir.path().to_path_buf(), None);
    assert!(
        s.test_provider
            .set(Arc::new(usage_aware()) as Arc<dyn Provider>)
            .is_ok()
    );
    let plain = s
        .context_breakdown(&test_model(), Vec::new(), None, None)
        .await
        .expect("明细");
    assert_eq!(plain.custom_instructions, 0);
    assert!(plain.system_prompt > 1000, "{plain:?}");
    assert!(plain.system_tools > 1000, "{plain:?}");
    assert!(plain.mcp_tools.is_empty() && plain.memory_files.is_empty());
    assert_eq!(
        plain.total,
        plain.system_prompt + plain.system_tools + plain.messages
    );

    let with_rules = s
        .context_breakdown(&test_model(), Vec::new(), None, Some("只用中文回答"))
        .await
        .expect("明细");
    assert!(with_rules.custom_instructions > 0);
    assert_eq!(
        with_rules.system_prompt, plain.system_prompt,
        "内置部分不变"
    );
}

/// 在 `compact_session` 的同一个存储目录里开另一个会话（分叉的目标）。
fn sibling(of: &Session, id: &str) -> Session {
    let p = of.persist.as_ref().expect("持久化会话");
    let id = SessionId::from_raw(id);
    let log = p.store.open(riot_store::TranscriptMeta {
        id: id.clone(),
        root: of.cwd.clone(),
        created_at_ms: 0,
    });
    Session::new(
        id,
        of.cwd.clone(),
        Some(SessionPersist {
            store: Arc::clone(&p.store),
            log,
            artifacts_root: p.artifacts_root.clone(),
        }),
    )
}

/// 共用工作区、分叉在那一轮结尾（回答上的分叉键）。
async fn fork(s: &Session, at: &str, target: &str) -> Result<String, SessionError> {
    s.fork_into(at, &SessionId::from_raw(target), None)
        .await
        .map(|f| f.end)
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 分叉_带到那一轮结尾_切片和基线只带分叉点之前的() {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    let late = dir.path().join("late.rs");
    tokio::fs::write(&a, "turn1\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "一"));
        p.log.append(&hist_assistant("a1", "答一"));
        p.log.append(&hist_assistant("a1b", "答一补充"));
        p.log.append(&hist_user("u2", "二"));
        p.log.append(&hist_assistant("a2", "答二"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    s.capture_checkpoint("u2").await;
    // 分叉点之后原会话才碰到的文件
    tokio::fs::write(&late, "x\n").await.unwrap();
    s.file_state.note_baseline(late.clone(), None);
    let before = s.history().await;

    let end = fork(&s, "a1", "f1").await.expect("分叉");
    assert_eq!(end, "a1b", "分叉点是那一轮的结尾，不是点的那条");
    assert_eq!(s.history().await, before, "原会话不动");

    let f = sibling(&s, "f1");
    let ids: Vec<String> = f
        .history()
        .await
        .iter()
        .map(|m| m.id().as_str().to_owned())
        .collect();
    assert_eq!(ids, ["u1", "a1", "a1b"]);
    assert_eq!(f.checkpoint_ids(), ["u1"], "只带留下的提问的切片");
    assert!(!f.redo_available());
    let paths: Vec<std::path::PathBuf> = f
        .file_state
        .baselines()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(
        paths,
        std::slice::from_ref(&a),
        "分叉点之后才碰到的文件不属于新会话"
    );

    // 新会话里回退到 u1 要真能用：切片和 blob 都带过来了。
    tokio::fs::write(&a, "changed\n").await.unwrap();
    let r = f.restore("u1").await.expect("分叉会话里回退");
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "turn1\n");
}

#[tokio::test]
async fn 分叉_正在跑的那一轮不行_之前结束的可以() {
    let (s, _dir) = compact_session();
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "一"));
        p.log.append(&hist_assistant("a1", "答一"));
        p.log.append(&hist_user("u2", "二"));
        p.log.append(&hist_assistant("a2", "还在说"));
        p.log.flush().await;
    }
    s.hydrate().await;
    *s.running.lock().await = Some(CancellationToken::new());

    let err = fork(&s, "a2", "f1").await.expect_err("这一轮还没结束");
    assert_eq!(
        err,
        SessionError::Invalid(ui_error!("kernel.fork.turnOpen"))
    );
    assert_eq!(fork(&s, "a1", "f2").await, Ok("a1".to_owned()));
}

#[tokio::test]
async fn 分叉_压缩前的消息和不认识的消息都拒绝() {
    let (s, _dir) = compact_session();
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "压缩前"));
        p.log.append(&hist_assistant("a1", "旧答"));
        p.log.append_boundary(1000, 100, None);
        p.log.append(&hist_user("u2", "续接"));
        p.log.append(&hist_assistant("a2", "新答"));
        p.log.flush().await;
    }
    let err = fork(&s, "a1", "f1").await.expect_err("归档里的不能分叉");
    assert_eq!(
        err,
        SessionError::Invalid(ui_error!("kernel.fork.compacted"))
    );
    assert!(fork(&s, "nope", "f1").await.is_err());

    // 分叉点在压缩之后：归档跟着带过去，界面照样画得出分割线上面。
    fork(&s, "a2", "f1").await.expect("分叉");
    let f = sibling(&s, "f1");
    assert_eq!(f.ui_archive().await, s.ui_archive().await);
    assert_eq!(f.history().await, s.history().await);
}

#[tokio::test]
async fn 分叉_不覆盖已有会话() {
    let (s, _dir) = compact_session();
    let other = sibling(&s, "f1");
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "一"));
        p.log.append(&hist_assistant("a1", "答"));
        p.log.flush().await;
    }
    if let Some(p) = &other.persist {
        p.log.append(&hist_user("x1", "别人的"));
        p.log.flush().await;
    }
    assert!(fork(&s, "a1", "f1").await.is_err());
    let ids: Vec<String> = sibling(&s, "f1")
        .history()
        .await
        .iter()
        .map(|m| m.id().as_str().to_owned())
        .collect();
    assert_eq!(ids, ["x1"]);
}

#[tokio::test]
async fn 分叉_首轮提醒只说一次_说过话之后不再提() {
    let (s, _dir) = compact_session();
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "一"));
        p.log.append(&hist_assistant("a1", "答"));
        p.log.flush().await;
    }
    fork(&s, "a1", "f1").await.expect("分叉");
    let f = sibling(&s, "f1");
    f.hydrate().await;
    let note = f.fork_note().expect("第一轮要提醒");
    let UserContent::Attachment(Attachment::SystemReminder { text }) = note else {
        panic!("提醒走 system reminder：{note:?}");
    };
    assert!(text.contains("forked"), "{text}");
    assert!(text.contains("Read a file again"), "{text}");
    assert!(f.fork_note().is_none(), "只说一次");

    // 分叉之后说过话（重启后水合）：不再提。
    if let Some(p) = &f.persist {
        p.log.append(&hist_user("u2", "分叉后"));
        p.log.flush().await;
    }
    let again = sibling(&s, "f1");
    again.hydrate().await;
    assert!(again.fork_note().is_none());
    // 原会话不是分叉出来的。
    assert!(s.fork_note().is_none());
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 分叉_工件带过去_消息里的路径换成新会话的() {
    let (s, _dir) = compact_session();
    let art = s.artifacts_dir();
    let shot = art.join("shot.png");
    std::fs::write(&shot, b"png").unwrap();
    let said = format!("截图在 {}", shot.display());
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "截个图"));
        p.log.append(&hist_assistant("a1", &said));
        p.log.flush().await;
    }
    fork(&s, "a1", "f1").await.expect("分叉");
    let f = sibling(&s, "f1");
    let moved = f.artifacts_dir().join("shot.png");
    assert_eq!(std::fs::read(&moved).unwrap(), b"png");
    assert_eq!(
        f.history().await.last(),
        Some(&hist_assistant(
            "a1",
            &format!("截图在 {}", moved.display())
        ))
    );
    assert_eq!(
        s.history().await.last(),
        Some(&hist_assistant("a1", &said)),
        "原会话的路径不动"
    );
}

/// 原会话两轮：第一轮把 a.rs 从 v0 改成 turn1，第二轮改成 turn2、新建 late.rs。
/// worktree 目录里先放一份"当前工作区"的副本（宿主建 worktree 时带过去的）。
#[allow(clippy::disallowed_methods)]
async fn two_turns_with_worktree() -> (Session, tempfile::TempDir, tempfile::TempDir) {
    let (s, dir) = compact_session();
    let a = dir.path().join("a.rs");
    tokio::fs::write(&a, "turn1\n").await.unwrap();
    s.file_state.note_baseline(a.clone(), Some("v0\n".into()));
    if let Some(p) = &s.persist {
        p.log.append(&hist_user("u1", "一"));
        p.log.append(&hist_assistant("a1", "答一"));
        p.log.append(&hist_user("u2", "二"));
        p.log.append(&hist_assistant("a2", "答二"));
        p.log.flush().await;
    }
    s.capture_checkpoint("u1").await;
    s.capture_checkpoint("u2").await;
    tokio::fs::write(&a, "turn2\n").await.unwrap();
    let late = dir.path().join("late.rs");
    tokio::fs::write(&late, "x\n").await.unwrap();
    s.file_state.note_baseline(late, None);

    let wt = tempfile::tempdir().unwrap();
    std::fs::write(wt.path().join("a.rs"), "turn2\n").unwrap();
    std::fs::write(wt.path().join("late.rs"), "x\n").unwrap();
    (s, dir, wt)
}

fn worktree_of(s: &Session, wt: &std::path::Path) -> riot_protocol::ForkWorktree {
    riot_protocol::ForkWorktree {
        path: wt.to_path_buf(),
        repo_root: s.cwd.clone(),
        branch: "riot/fork-test".into(),
        base: "abc".into(),
        project_root: s.cwd.clone(),
    }
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 分叉_worktree_文件落回分叉点_切片和基线搬到新根() {
    let (s, dir, wt) = two_turns_with_worktree().await;
    let w = worktree_of(&s, wt.path());
    let forked = s
        .fork_into("a1", &SessionId::from_raw("f1"), Some(&w))
        .await
        .expect("分叉");
    assert_eq!(forked.end, "a1");
    let files = forked.files.expect("worktree 分叉要报文件结果");
    assert!(!files.stale);
    assert_eq!((files.restored, files.deleted), (1, 1), "{files:?}");
    assert_eq!(
        std::fs::read_to_string(wt.path().join("a.rs")).unwrap(),
        "turn1\n",
        "回到分叉点那一刻"
    );
    assert!(
        !wt.path().join("late.rs").exists(),
        "分叉点之后才新建的不该在"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
        "turn2\n",
        "原工作区不动"
    );

    let store = &s.persist.as_ref().unwrap().store;
    let parts = store.load_parts(&SessionId::from_raw("f1")).await;
    assert_eq!(parts.meta.unwrap().root, wt.path());
    assert_eq!(parts.forked_from.unwrap().worktree, Some(w.clone()));

    let f = Session::new(
        SessionId::from_raw("f1"),
        wt.path().to_path_buf(),
        Some(SessionPersist {
            store: Arc::clone(store),
            log: store.open(riot_store::TranscriptMeta {
                id: SessionId::from_raw("f1"),
                root: wt.path().to_path_buf(),
                created_at_ms: 0,
            }),
            artifacts_root: dir.path().join("artifacts"),
        }),
    );
    f.hydrate().await;
    let baselines = f.file_state.baselines();
    assert_eq!(
        baselines,
        vec![(wt.path().join("a.rs"), Some("v0\n".into()))],
        "基线搬到 worktree 下，只带分叉点之前的"
    );
    // 新会话里回退到 u1 改的是 worktree 里的文件。
    std::fs::write(wt.path().join("a.rs"), "改过\n").unwrap();
    let r = f.restore("u1").await.expect("回退");
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(wt.path().join("a.rs")).unwrap(),
        "turn1\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
        "turn2\n"
    );
    let note = f.fork_note().expect("提醒");
    let UserContent::Attachment(Attachment::SystemReminder { text }) = note else {
        panic!("{note:?}")
    };
    assert!(text.contains("worktree"), "{text}");
    assert!(text.contains(&s.cwd.display().to_string()), "{text}");
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn 分叉_worktree_最新一轮不动文件() {
    let (s, _dir, wt) = two_turns_with_worktree().await;
    let w = worktree_of(&s, wt.path());
    let forked = s
        .fork_into("a2", &SessionId::from_raw("f1"), Some(&w))
        .await
        .expect("分叉");
    assert_eq!(forked.files, Some(riot_protocol::ForkFiles::default()));
    assert_eq!(
        std::fs::read_to_string(wt.path().join("a.rs")).unwrap(),
        "turn2\n"
    );
    assert!(wt.path().join("late.rs").exists());
}

#[tokio::test]
async fn 分叉预览_数出分叉点之后改过的文件() {
    let (s, _dir, _wt) = two_turns_with_worktree().await;
    let p = s.fork_preview("a1").await.expect("预览");
    assert_eq!(p.message_id, "a1");
    assert_eq!(p.turns, 1);
    assert!(!p.latest);
    assert!(p.has_slice);
    assert_eq!(p.changed_after, 2, "a.rs 又改过，late.rs 是之后新建的");

    let p = s.fork_preview("a2").await.expect("预览");
    assert!(p.latest && p.has_slice);
    assert_eq!((p.turns, p.changed_after), (2, 0));
}
