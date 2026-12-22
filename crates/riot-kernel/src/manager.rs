//! 内核进程的会话管理器:活会话注册表 + turn 驱动 + 事件出口。
//!
//! 阶段 B 里这是内核 bin 的核心 —— 宿主通过 JSON-RPC 让它建会话、跑轮次,
//! 会话事件经 [`RpcEventSink`] 变成 stdout 上的 `event.agent` 通知回流
//! (见 ARCHITECTURE.md §12)。
//!
//! 职责边界:会话运行时(活 [`Session`]、transcript 落盘、MCP 连接)在这里;
//! UI 元数据(侧边栏索引、标题、会话设置持久化)留宿主。宿主每轮把所需的
//! 配置(模型端点、联网/视觉、limits、mode、会话设置)打进 [`TurnConfig`]
//! 传进来,内核不读 config.json / auth.json。

// 装配层:用真实时钟/文件系统/进程,不参与黄金回放(确定性约束只针对
// riot-core 的主循环)。见 clippy.toml。
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};

use riot_protocol::event::AgentEvent;
use riot_protocol::id::{IdGenerator, NanoIdGenerator, SessionId};
use riot_protocol::message::Message;
use riot_protocol::permission::{PermissionResponse, SafetyClassifier};
use riot_protocol::rpc::{RpcError, RpcErrorCode, RpcNotification};
use riot_protocol::turn::{SandboxKind, TurnConfig, TurnInput as RpcTurnInput};
use riot_protocol::ui_error;

use crate::content::ImageInput;
use crate::session::{
    EventSink, Session, SessionPersist, SinkClosed, TurnCapabilities, TurnInput, TurnLimits,
};

/// 出站通道:序列化好的一行 JSON 交给 serve 的 writer 任务写 stdout。
pub type Outbound = mpsc::UnboundedSender<String>;

/// 把会话事件发成 `event.agent` 通知到 stdout。
///
/// 每个会话在创建时 attach 一个,`session_id` 固定 —— 宿主据此把事件分发到
/// 对应的前端订阅。序列化失败 / 通道断开都回 `SinkClosed`,主循环据此中止
/// (没人听时继续跑只是白烧额度)。
struct RpcEventSink {
    session_id: SessionId,
    out: Outbound,
}

impl EventSink for RpcEventSink {
    fn send(&self, event: AgentEvent) -> Result<(), SinkClosed> {
        let note = RpcNotification::Agent {
            session_id: self.session_id.clone(),
            event: Box::new(event),
        };
        let line = serde_json::to_string(&note).map_err(|_| SinkClosed)?;
        self.out.send(line).map_err(|_| SinkClosed)
    }
}

/// session.resume 的快照：切回会话时界面重建所需的一切。
///
/// 字段一一对应 `RpcResponse::SessionResumed`。做成结构体而不是元组 ——
/// 七个位置参数里有两个 bool 和两个 String，调用点弄错顺序编译器看不出来。
pub struct ResumeSnapshot {
    pub messages: Vec<Message>,
    /// 压缩边界之前的消息。模型看不见，界面画在分割线上面。
    pub archived: Vec<Message>,
    pub busy: bool,
    pub compacting: bool,
    /// 还在等用户回答的权限询问（事件只发一次，弹窗靠快照重建）。
    pub pending_asks: Vec<riot_protocol::permission::PendingAsk>,
    /// 正在流式生成的正文。历史只收完整消息，不带这段的话切回来的
    /// 界面只能从 0 重新攒。
    pub live_text: String,
    /// 正在流式生成的思考。症状同上（思考块的字数清零重数）。
    pub live_thinking: String,
    /// 后台子 agent（跑着的和刚结束的）。事件只在变化时推，面板靠它重建。
    pub tasks: Vec<riot_protocol::task::BackgroundTaskView>,
    /// 有文件切片的用户提问 id。
    pub checkpoint_ids: Vec<String>,
    /// 最近一次 Restore 还能 Redo。
    pub redo_available: bool,
}

/// 关闭时 SessionEnd hooks 合计最多等多久。见 [`SessionManager::shutdown`]。
const SESSION_END_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);

/// 活会话注册表。内核 bin 持有一个。
pub struct SessionManager {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    transcripts: Arc<riot_store::Transcripts>,
    /// 会话摘录写入器（跨会话回忆，见 [`crate::digest`]）。所有会话共享。
    digests: Arc<crate::digest::DigestWriter>,
    /// 会话工件的根目录（见 [`crate::config::artifacts_root`]）。启动时算一次，
    /// 每个会话拿它开自己的子目录。
    artifacts_root: PathBuf,
    mcp: Arc<riot_mcp::McpHub>,
    ids: Arc<NanoIdGenerator>,
    out: Outbound,
    /// 反向 RPC 的桥。每个会话的终端/浏览器代理共享它。
    bridge: Arc<crate::bridge::HostBridge>,
}

impl SessionManager {
    pub fn new(
        out: Outbound,
        sessions_dir: PathBuf,
        bridge: Arc<crate::bridge::HostBridge>,
    ) -> Self {
        let transcripts = Arc::new(riot_store::Transcripts::new(&sessions_dir));
        let group_bridge = Arc::clone(&bridge);
        riot_tools::user_env::install_group_writer(Arc::new(move |prefix, description| {
            let b = Arc::clone(&group_bridge);
            Box::pin(async move {
                match b
                    .call(riot_protocol::hostcall::HostRequest::EnvDescribeGroup {
                        prefix,
                        description,
                    })
                    .await
                {
                    Ok(riot_protocol::hostcall::HostResponse::Ok) => Ok(()),
                    Ok(riot_protocol::hostcall::HostResponse::Error { message, .. }) => {
                        Err(message)
                    }
                    Ok(other) => Err(format!("unexpected host response: {other:?}")),
                    Err(e) => Err(format!("应用没有响应：{e}")),
                }
            })
        }));

        Self {
            sessions: Mutex::new(HashMap::new()),
            digests: Arc::new(crate::digest::DigestWriter::new(
                sessions_dir,
                Arc::clone(&transcripts),
                Arc::new(riot_providers::watchdog::TokioClock),
            )),
            transcripts,
            artifacts_root: crate::config::artifacts_root(&crate::config::config_path()),
            mcp: Arc::new(riot_mcp::McpHub::new()),
            ids: Arc::new(NanoIdGenerator),
            out,
            bridge,
        }
    }

    /// 给一个新建/水合的会话挂上宿主能力的远程代理。
    /// 终端、浏览器、环境探针都在宿主进程 —— 这些代理把 trait 调用变成反向 RPC。
    fn attach_host_proxies(&self, session: &Session, id: &SessionId) {
        session.attach_terminal(Arc::new(crate::bridge::RemoteTerminal {
            session_id: id.clone(),
            bridge: Arc::clone(&self.bridge),
        }));
        session.attach_browser(Arc::new(crate::bridge::RemoteBrowser {
            session_id: id.clone(),
            bridge: Arc::clone(&self.bridge),
        }));
        session.attach_env(Arc::new(crate::bridge::RemoteEnv {
            session_id: id.clone(),
            bridge: Arc::clone(&self.bridge),
        }));
        session.attach_schedule(Arc::new(crate::bridge::RemoteSchedule {
            session_id: id.clone(),
            bridge: Arc::clone(&self.bridge),
        }));
        session.attach_digests(Arc::clone(&self.digests));
    }

    /// 宿主同步「历史会话回忆」开关。第一次开启时顺带做一次启动对账
    /// （后台、低优先级）。
    pub async fn digest_configure(&self, enabled: bool) {
        self.digests.set_enabled(enabled);
        if enabled {
            self.digests.reconcile().await;
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    async fn get(&self, session_id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().await.get(session_id).map(Arc::clone)
    }

    /// 建一个绑定 `cwd` 的活会话,attach 好事件出口。
    pub async fn create(&self, cwd: PathBuf) -> SessionId {
        let id = self.ids.session_id();
        let log = self.transcripts.open(riot_store::TranscriptMeta {
            id: id.clone(),
            root: cwd.clone(),
            created_at_ms: Self::now_ms(),
        });
        let session = Arc::new(Session::new(
            id.clone(),
            cwd,
            Some(SessionPersist {
                store: Arc::clone(&self.transcripts),
                log,
                artifacts_root: self.artifacts_root.clone(),
            }),
        ));
        session.attach_sink(Arc::new(RpcEventSink {
            session_id: id.clone(),
            out: self.out.clone(),
        }));
        self.attach_host_proxies(&session, &id);
        self.sessions
            .lock()
            .await
            .insert(id.as_str().to_owned(), session);
        id
    }

    /// 恢复/查询一个会话。已在内存就直接回快照(切回会话是高频操作,幂等);
    /// 不在就建活会话并从 transcript 水合历史。
    ///
    /// 会话设置(mode/venv/system prompt 等)不在这里恢复 —— 它们由宿主持有,
    /// 随每轮 TurnConfig 传入;自定义标题走 session.set_title。
    pub async fn resume(&self, session_id: &str, cwd: PathBuf) -> ResumeSnapshot {
        if let Some(s) = self.get(session_id).await {
            let (live_text, live_thinking) = s.live_stream().await;
            return ResumeSnapshot {
                messages: s.history().await,
                archived: s.ui_archive().await,
                busy: s.is_running().await,
                compacting: s.is_compacting(),
                // 还挂着的权限询问。事件只发一次，切回来的界面靠快照
                // 把弹窗重建出来。停在等用户决定的那些也在里面。
                pending_asks: {
                    let mut asks = s.pending_asks().snapshot().await;
                    asks.extend(s.suspended_asks().await);
                    asks
                },
                live_text,
                live_thinking,
                tasks: s.tasks_snapshot(),
                checkpoint_ids: s.checkpoint_ids(),
                redo_available: s.redo_available(),
            };
        }
        let id = SessionId::from_raw(session_id.to_owned());
        let log = self.transcripts.open(riot_store::TranscriptMeta {
            id: id.clone(),
            root: cwd.clone(),
            created_at_ms: Self::now_ms(),
        });
        let session = Arc::new(Session::new(
            id.clone(),
            cwd,
            Some(SessionPersist {
                store: Arc::clone(&self.transcripts),
                log,
                artifacts_root: self.artifacts_root.clone(),
            }),
        ));
        session.attach_sink(Arc::new(RpcEventSink {
            session_id: id.clone(),
            out: self.out.clone(),
        }));
        self.attach_host_proxies(&session, &id);
        let history = session.history().await;
        let archived = session.ui_archive().await;
        // 上次停在等用户决定：卡片随水合一起回来。
        let pending_asks = session.suspended_asks().await;
        // 子 agent 登记表随水合一起从盘上回来：Task 卡片要靖它认领自己的
        // 子 agent，重启后才点得开。
        let tasks = session.tasks_snapshot();
        let checkpoint_ids = session.checkpoint_ids();
        let redo_available = session.redo_available();
        self.sessions
            .lock()
            .await
            .insert(session_id.to_owned(), session);
        // 刚水合的会话没有轮子在跑：没有原地等的询问，也没有半截流；
        // 只可能有停在等用户决定的。
        ResumeSnapshot {
            messages: history,
            archived,
            busy: false,
            compacting: false,
            pending_asks,
            live_text: String::new(),
            live_thinking: String::new(),
            tasks,
            checkpoint_ids,
            redo_available,
        }
    }

    /// 停掉一个后台子 agent。false = 会话不存在 / 没这个任务 / 已结束。
    pub async fn cancel_task(
        &self,
        session_id: &str,
        agent_id: &riot_protocol::id::AgentId,
    ) -> bool {
        match self.get(session_id).await {
            Some(s) => s.cancel_task(agent_id),
            None => false,
        }
    }

    /// 界面按钮 → 带外提醒。false = 会话不存在或此刻没有轮在跑。
    pub async fn nudge(&self, session_id: &str, nudge: riot_protocol::Nudge) -> bool {
        match self.get(session_id).await {
            Some(s) => s.nudge(nudge).await,
            None => false,
        }
    }

    /// 一个子 agent 的会话。None = 会话或子 agent 不存在。
    pub async fn task_history(
        &self,
        session_id: &str,
        agent_id: &riot_protocol::id::AgentId,
    ) -> Option<crate::tasks::TaskHistory> {
        self.get(session_id)
            .await?
            .task_history(agent_id.as_str())
            .await
    }

    pub async fn delete(&self, session_id: &str) {
        let removed = self.sessions.lock().await.remove(session_id);
        let id = SessionId::from_raw(session_id.to_owned());
        // 摘录目录按项目分，删之前得知道项目根：活会话直接有；不活的从
        // transcript 首行读。先读再删 transcript，顺序反了就找不到目录。
        let root = match &removed {
            Some(s) => Some(s.cwd.clone()),
            None => self.transcripts.load_parts(&id).await.meta.map(|m| m.root),
        };
        if let Some(s) = &removed {
            s.abort_turn().await;
            s.close_log().await;
        }
        // SessionEnd 在删文件**之前**跑：脚本最常做的就是把 transcript
        // 归档到别处，删完再跑它就无物可存了。
        let transcript = self.transcripts.path_of(&id);
        match (&removed, &root) {
            (Some(s), _) => s.run_session_end("delete", Some(&transcript)).await,
            (None, Some(root)) => {
                crate::hooks::session_end_for(root, session_id, &[], "delete", Some(&transcript))
                    .await;
            }
            (None, None) => {}
        }
        // 不在内存的会话也要删文件：没打开过就没有句柄，直接删是安全的。
        // 以前这里只删活会话的，删一个没点开过的会话会把 transcript 留在
        // 盘上，下次启动被索引收编回来 —— 用户看到的是"删了又冒出来"。
        if let Err(e) = self.transcripts.remove(&id).await {
            tracing::warn!(error = %e, "transcript 删除失败");
        }
        // 子 agent 的日志在另一个目录，主 transcript 那一下删不到它。
        // `abort_turn` 已经把后台子 agent 都取消了，但取消是异步的 —— 某个
        // 正在收尾的子 agent 可能还握着句柄。Unix 上无所谓（unlink 之后
        // 它写完就释放），Windows 上会删不掉；那份残留由宿主下次启动收。
        if let Err(e) = self.transcripts.remove_subagents(&id).await {
            tracing::warn!(error = %e, "子 agent transcript 目录没删干净，下次启动再收");
        }
        if let Some(root) = root {
            self.digests.remove(&root, &id).await;
        }
        crate::checkpoint::remove_all(&crate::checkpoint::dir_of(
            self.transcripts.dir(),
            session_id,
        ));
        // 会话里临时存的机密值和它的名字表一起清掉。
        riot_tools::user_env::session_drop(session_id);
    }

    pub async fn interrupt(&self, session_id: &str) -> bool {
        match self.get(session_id).await {
            Some(s) => s.interrupt().await,
            None => false,
        }
    }

    /// 回应一个权限请求。request_id 属于哪个会话未知,逐个尝试 resolve ——
    /// 命中一个即返回(request_id 全局唯一,只可能落在一个会话的待答表里)。
    ///
    /// 先找原地等的(子 agent、主 agent 挂起交接前的那一小段),再找停在
    /// 等用户决定的挂起记录。挂起的答案收齐了就续跑:`config` 是宿主现给的
    /// 这轮配置,没给就沿用上一轮。返回是否开了续跑轮(宿主据此置忙)。
    pub async fn respond_permission(
        &self,
        request_id: &str,
        response: PermissionResponse,
        config: Option<TurnConfig>,
    ) -> bool {
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .await
            .values()
            .map(Arc::clone)
            .collect();
        for s in &sessions {
            if s.pending_asks().resolve(request_id, response.clone()).await {
                return false;
            }
        }
        for s in sessions {
            match s.answer_suspended(request_id, response.clone()).await {
                None => continue,
                Some(false) => return false,
                Some(true) => {
                    let cfg = match config {
                        Some(c) => {
                            let (caps, limits) = self.setup_turn(&s, &c).await;
                            Some((c.model, caps, limits))
                        }
                        None => None,
                    };
                    let sink = s.sink();
                    return s.resume(cfg, sink).await;
                }
            }
        }
        false
    }

    /// 会话设置 + 本轮能力。submit / regenerate 共用。
    async fn setup_turn(
        &self,
        session: &Session,
        config: &TurnConfig,
    ) -> (TurnCapabilities, TurnLimits) {
        // 会话设置:宿主是权威,每轮现设。SwitchMode 在内核改的工作方式会经
        // ModeChanged 事件回流宿主,下一轮再传回来。权限档和在不在规划是两个
        // 维度,各设各的;`mode` 里的 `Plan` 是旧写法,当成"在规划"。
        let (tier, legacy_plan) = config.mode.split();
        session.set_mode(tier).await;
        session.set_planning(config.planning || legacy_plan).await;
        session.set_python_venv(config.python_venv.clone()).await;
        crate::set_user_env(config.user_env.clone(), config.user_env_groups.clone());
        session
            .set_system_prompt(config.system_prompt_extra.clone())
            .await;
        session.set_thinking(config.thinking).await;
        session.set_multitask(config.multitask);
        session.set_next_step(config.next_step);
        session.set_plugins(config.plugins.clone()).await;

        // 能力现装(和内嵌期 send_turn 同一套,只是从 setup 而非 AppConfig)。
        let web = Arc::new(crate::web::HostWeb::from_setup(&config.web));
        let vision = Arc::new(crate::vision::HostVision::from_setup(&config.vision));
        let cheap = crate::subagent::CheapModel::from_endpoint(config.cheap_model.as_ref());
        let classifier: Arc<dyn SafetyClassifier> =
            crate::classifier::HostClassifier::from_cheap(cheap.as_ref())
                .map(|c| Arc::new(c) as Arc<dyn SafetyClassifier>)
                .unwrap_or_else(|| Arc::new(riot_protocol::permission::NoClassifier));

        let extra_tools = self.extra_tools(session).await;

        let caps = TurnCapabilities {
            web,
            vision,
            subagent_cheap: cheap,
            classifier,
            extra_tools,
        };
        let limits = TurnLimits {
            ask_timeout_secs: config.limits.ask_timeout_secs,
            max_turns: config.limits.max_turns,
            compact_threshold_tokens: config.limits.compact_threshold_tokens,
            sandbox: sandbox_mode(config.limits.sandbox),
            sandbox_allow_read: config.limits.sandbox_allow_read.clone(),
        };
        (caps, limits)
    }

    /// 本轮的外部工具：MCP、ReloadConfig、Skill。开轮和上下文明细共用。
    async fn extra_tools(&self, session: &Session) -> Vec<Arc<dyn riot_protocol::Tool>> {
        let mut extra_tools = self.mcp.tools().await;
        let known_mcp = extra_tools.iter().map(|t| t.name().to_owned()).collect();
        extra_tools.push(Arc::new(crate::reload_config::ReloadConfigTool::new(
            Arc::clone(&self.bridge),
            Arc::clone(&self.mcp),
            known_mcp,
            session.mcp_refresh(),
        )));
        // 代码智能。永远注册（没装服务器时调用会明说怎么装），追加在
        // 末尾不动前缀。
        extra_tools.push(crate::code_intel::tool());
        // 自动记忆：按项目分目录（worktree 归主仓库）。
        extra_tools.push(Arc::new(crate::auto_memory::MemoryTool::for_project(
            &session.cwd,
        )));
        let plugins = session.load_plugins().await;
        let skills = crate::skills::discover(&session.cwd, &plugins);
        let model_cards = skills.model_cards();
        if !model_cards.is_empty() {
            extra_tools.push(Arc::new(riot_tools::tools::skill::SkillTool::new(
                model_cards,
            )));
        }

        extra_tools
    }

    /// 上下文明细（输入框右下角的浮层）。和开轮同一套外部工具与会话设置，
    /// 但不改会话里的模式等状态 —— 只有插件清单要先对齐，技能和 hooks 都
    /// 从它来，而还没开过轮的会话手里没有这份清单。
    pub async fn context_breakdown(
        &self,
        session_id: &str,
        config: TurnConfig,
    ) -> Result<riot_protocol::ContextBreakdown, RpcError> {
        let session = self.require(session_id).await?;
        session.set_plugins(config.plugins.clone()).await;
        let extra_tools = self.extra_tools(&session).await;
        Ok(session
            .context_breakdown(
                &config.model,
                extra_tools,
                config
                    .python_venv
                    .as_deref()
                    .filter(|v| !v.trim().is_empty()),
                config
                    .system_prompt_extra
                    .as_deref()
                    .filter(|p| !p.trim().is_empty()),
            )
            .await?)
    }

    /// 按 id 找活会话；不在就是一条 `SessionNotFound`。
    async fn require(&self, session_id: &str) -> Result<Arc<Session>, RpcError> {
        self.get(session_id).await.ok_or_else(|| {
            RpcError::new(
                RpcErrorCode::SessionNotFound,
                ui_error!("kernel.session.notFound", id = session_id),
            )
        })
    }

    /// 提交一轮:从 [`TurnConfig`] 现装能力,跑主循环,事件经出口回流。
    /// 返回 `Some(条目 id)` = 上一轮在跑、进了插话队列;`None` = 直接开轮。
    pub async fn submit(
        &self,
        session_id: &str,
        input: RpcTurnInput,
        config: TurnConfig,
    ) -> Result<Option<String>, RpcError> {
        let session = self.require(session_id).await?;
        let (caps, limits) = self.setup_turn(&session, &config).await;

        // UserPromptSubmit hooks:能拦下这条消息或给它附加上下文。
        let mut extra_context = Vec::new();
        let engine =
            crate::hooks::HookEngine::load(&session.cwd, session_id, &session.load_plugins().await);
        if engine.has_user_prompt_submit() {
            for o in engine.user_prompt_submit(&input.text).await {
                match o {
                    crate::hooks::Outcome::Block { reason } => {
                        // 理由是用户自己 hook 脚本的输出，作为参数原样带上。
                        return Err(RpcError::invalid_params(ui_error!(
                            "kernel.hook.promptBlocked",
                            reason = reason
                        )));
                    }
                    crate::hooks::Outcome::Context { text } => extra_context.push(text),
                    _ => {}
                }
            }
        }

        let session_input = TurnInput {
            text: input.text,
            images: input
                .images
                .into_iter()
                .map(|i| ImageInput {
                    media_type: i.media_type,
                    data: i.data,
                })
                .collect(),
            refs: input.refs,
            extra_context,
            nudge: input.nudge,
            scheduled: input.scheduled,
        };
        let sink = session.sink();
        Ok(session
            .submit(session_input, config.model, caps, sink, limits)
            .await)
    }

    /// 丢掉指定助手消息及其后的一切，从它前面那条用户提示再跑一轮。
    pub async fn regenerate(
        &self,
        session_id: &str,
        message_id: &str,
        config: TurnConfig,
    ) -> Result<(), RpcError> {
        let session = self.require(session_id).await?;
        let (caps, limits) = self.setup_turn(&session, &config).await;
        let sink = session.sink();
        Ok(session
            .regenerate(message_id, config.model, caps, sink, limits)
            .await?)
    }

    /// 编辑一条用户提问并从它重新开始：换文字（以及可选的图片）、丢掉之后的一切、再跑一轮。
    pub async fn resend(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        images: Option<Vec<riot_protocol::ImageInput>>,
        config: TurnConfig,
    ) -> Result<(), RpcError> {
        let session = self.require(session_id).await?;
        let (caps, limits) = self.setup_turn(&session, &config).await;
        let sink = session.sink();
        let images = images.map(|imgs| {
            imgs.into_iter()
                .map(|i| ImageInput {
                    media_type: i.media_type,
                    data: i.data,
                })
                .collect()
        });
        Ok(session
            .resend_from(message_id, text, images, config.model, caps, sink, limits)
            .await?)
    }

    /// 手动压缩(/compact)。空闲时才能做,session 内部会拒绝并发。
    pub async fn compact(
        &self,
        session_id: &str,
        model: riot_protocol::ModelEndpoint,
    ) -> Result<(), RpcError> {
        let s = self.require(session_id).await?;
        let sink = s.sink();
        Ok(s.compact_now(model, sink).await?)
    }

    /// 上下文编辑:替换一条活历史消息的文本段（以及可选的图片）。空闲时才能做。
    pub async fn edit_message(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        images: Option<Vec<riot_protocol::ImageInput>>,
    ) -> Result<(), RpcError> {
        let s = self.require(session_id).await?;
        let images = images.map(|imgs| {
            imgs.into_iter()
                .map(|i| ImageInput {
                    media_type: i.media_type,
                    data: i.data,
                })
                .collect()
        });
        Ok(s.edit_message(message_id, text, images).await?)
    }

    /// 上下文删除:抹掉一条活历史消息的可见内容,空心则整条移除。
    /// 空闲时才能做。
    pub async fn delete_message(&self, session_id: &str, message_id: &str) -> Result<(), RpcError> {
        let s = self.require(session_id).await?;
        Ok(s.delete_message(message_id).await?)
    }

    pub async fn restore_preview(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<riot_protocol::RestorePreview, RpcError> {
        let s = self.require(session_id).await?;
        Ok(s.restore_preview(message_id).await?)
    }

    pub async fn restore(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<riot_protocol::RestoreResult, RpcError> {
        let s = self.require(session_id).await?;
        Ok(s.restore(message_id).await?)
    }

    pub async fn redo(&self, session_id: &str) -> Result<riot_protocol::RestoreResult, RpcError> {
        let s = self.require(session_id).await?;
        Ok(s.redo().await?)
    }

    /// 分叉成新会话 `target`。新会话不进内存 —— 宿主切过去时照常 resume，
    /// 从刚写好的 transcript 水合。
    pub async fn fork(
        &self,
        session_id: &str,
        message_id: &str,
        target: &SessionId,
        worktree: Option<&riot_protocol::ForkWorktree>,
    ) -> Result<crate::session::Forked, RpcError> {
        let s = self.require(session_id).await?;
        let forked = s.fork_into(message_id, target, worktree).await?;
        // 会话里临时存的机密值复制一份给新会话，此后两边各自独立。
        riot_tools::user_env::session_fork(session_id, target.as_str());
        Ok(forked)
    }

    pub async fn fork_preview(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<riot_protocol::ForkPreview, RpcError> {
        let s = self.require(session_id).await?;
        Ok(s.fork_preview(message_id).await?)
    }

    pub async fn queue_list(&self, session_id: &str) -> Vec<riot_protocol::QueuedSummary> {
        match self.get(session_id).await {
            Some(s) => s.queue_snapshot(),
            None => Vec::new(),
        }
    }

    pub async fn queue_remove(&self, session_id: &str, entry_id: &str) -> bool {
        match self.get(session_id).await {
            Some(s) => s.queue_remove(entry_id),
            None => false,
        }
    }

    /// 撤回一条排队插话,还原始输入。hook 附加的上下文不带回 —— 放回
    /// 输入框编辑后重新提交时会重跑 hook。按钮标记和定时任务标记也不带回：
    /// 撤回到输入框的是一句普通的话，用户改完再发就是普通消息。
    pub async fn queue_take(&self, session_id: &str, entry_id: &str) -> Option<RpcTurnInput> {
        let s = self.get(session_id).await?;
        let input = s.queue_take(entry_id)?;
        Some(RpcTurnInput {
            text: input.text,
            images: input
                .images
                .into_iter()
                .map(|i| riot_protocol::ImageInput {
                    media_type: i.media_type,
                    data: i.data,
                })
                .collect(),
            refs: input.refs,
            nudge: None,
            scheduled: None,
        })
    }

    pub async fn changes(&self, session_id: &str) -> Vec<riot_protocol::FileChange> {
        match self.get(session_id).await {
            Some(s) => s.changes().await,
            None => Vec::new(),
        }
    }

    pub async fn turn_changes(
        &self,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Vec<riot_protocol::TurnChanges> {
        match self.get(session_id).await {
            Some(s) => s.turn_changes(message_id).await,
            None => Vec::new(),
        }
    }

    pub async fn undo_turn(
        &self,
        session_id: &str,
        message_id: &str,
        redo: bool,
    ) -> Result<(), RpcError> {
        let s = self.require(session_id).await?;
        Ok(s.undo_turn(message_id, redo).await?)
    }

    pub async fn git_changes(
        &self,
        session_id: &str,
        base: Option<&str>,
    ) -> riot_protocol::GitChanges {
        match self.get(session_id).await {
            Some(s) => s.git_changes(base).await,
            None => riot_protocol::GitChanges {
                repo: false,
                changes: Vec::new(),
                branch: None,
                base: None,
                refs: Vec::new(),
            },
        }
    }

    pub async fn set_mode(&self, session_id: &str, mode: riot_protocol::PermissionMode) {
        if let Some(s) = self.get(session_id).await {
            s.set_mode(mode).await;
        }
    }

    pub async fn set_planning(&self, session_id: &str, planning: bool) {
        if let Some(s) = self.get(session_id).await {
            s.set_planning(planning).await;
        }
    }

    /// 请模型按会话的第一句话起个名字（见 [`crate::naming`]）。
    ///
    /// 起不出来（建不出客户端、请求失败、超时、输出不像标题）是 `None`，不是
    /// 错误：宿主留着首句截断，用户什么都不会看到。
    pub async fn suggest_title(
        &self,
        model: &riot_protocol::ModelEndpoint,
        text: &str,
    ) -> Option<String> {
        let provider = Self::naming_provider(model)?;
        crate::naming::session_title(provider, &model.model, text).await
    }

    /// 请模型给应用的一版起个名字：按这一版的改动，说改了什么。`None` 的含义
    /// 同 [`Self::suggest_title`]。
    pub async fn suggest_version_name(
        &self,
        model: &riot_protocol::ModelEndpoint,
        said: Option<&str>,
        changes: &str,
    ) -> Option<String> {
        let provider = Self::naming_provider(model)?;
        crate::naming::version_name(provider, &model.model, said, changes).await
    }

    /// 应用的一次模型调用（见 [`crate::complete`]）。和起名不同，失败带着原因
    /// 回去：应用的界面在等这个回答。
    pub async fn complete(
        &self,
        model: &riot_protocol::ModelEndpoint,
        system: &str,
        messages: &[riot_protocol::rpc::PlainMessage],
        max_output_tokens: Option<u32>,
    ) -> Result<crate::complete::Completion, riot_protocol::UiError> {
        let provider = crate::models::provider_from_endpoint(model)?;
        crate::complete::complete(provider, &model.model, system, messages, max_output_tokens).await
    }

    fn naming_provider(
        model: &riot_protocol::ModelEndpoint,
    ) -> Option<Arc<dyn riot_protocol::provider::Provider>> {
        crate::models::provider_from_endpoint(model)
            .inspect_err(|e| tracing::debug!(error = %e, "起名用的模型建不出客户端，名字留着原来的截断"))
            .ok()
    }

    /// 宿主换上了新的自动标题（模型起的那个）。活会话记下来、重写摘录；不活
    /// 的直接从 transcript 回放重写一份 —— 标题由 `write_from_disk` 自己去
    /// 读宿主的索引（宿主是先落索引、再发这条的）。
    pub async fn set_auto_title(&self, session_id: &str, title: Option<String>) {
        match self.get(session_id).await {
            Some(s) => s.set_auto_title(title).await,
            None => {
                let id = SessionId::from_raw(session_id.to_owned());
                self.digests.write_from_disk(&id, None).await;
            }
        }
    }

    /// 宿主改了标题。活会话记下来（顺带重写摘录）；不活的会话内存里没有，
    /// 但摘录头部和 INDEX 里有它的名字 —— 直接从 transcript 回放重写一份。
    pub async fn set_title(&self, session_id: &str, title: Option<String>) {
        match self.get(session_id).await {
            Some(s) => s.set_title(title).await,
            None => {
                let id = SessionId::from_raw(session_id.to_owned());
                // 清除手动名（None）时标题退回宿主索引里的自动名，
                // write_from_disk 会自己去读；这里只把有值的传下去。
                self.digests
                    .write_from_disk(&id, title.filter(|t| !t.trim().is_empty()))
                    .await;
            }
        }
    }

    pub async fn scope_hosts(&self, session_id: &str) -> Vec<String> {
        match self.get(session_id).await {
            Some(s) => s.scope_hosts().await,
            None => Vec::new(),
        }
    }

    pub async fn revoke_scope(&self, session_id: &str, host: &str) {
        if let Some(s) = self.get(session_id).await {
            s.revoke_scope(host).await;
        }
    }

    /// 让 MCP 连接对齐宿主传来的服务器清单。
    pub async fn mcp_reconcile(&self, servers: Vec<riot_protocol::rpc::McpServerSpec>) {
        let specs = servers
            .into_iter()
            .map(|s| riot_mcp::ServerSpec {
                id: s.id,
                transport: s.transport,
            })
            .collect();
        self.mcp.reconcile(specs).await;
    }

    pub async fn mcp_statuses(&self) -> Vec<riot_protocol::rpc::McpServerStatus> {
        self.mcp
            .statuses()
            .await
            .into_iter()
            .map(|s| riot_protocol::rpc::McpServerStatus {
                id: s.id,
                state: s.state,
                detail: s.detail,
                error: s.error,
                tools: s.tools,
            })
            .collect()
    }

    /// 手动重连一个 MCP 服务器。false = 没有这个 id。
    pub async fn mcp_restart(&self, id: &str) -> bool {
        self.mcp.restart(id).await
    }

    /// 关闭:中断所有会话、flush、收 MCP。宿主 kernel.shutdown 调它。
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .await
            .values()
            .map(Arc::clone)
            .collect();
        for s in &sessions {
            s.abort_turn().await;
        }
        for s in &sessions {
            s.flush_log().await;
        }
        // SessionEnd：只对这次运行里对话过的会话，全部并行，合计最多等
        // SESSION_END_BUDGET。宿主只给内核 5 秒退出（ARCHITECTURE.md §2.3），
        // 超过就被强杀 —— 那样 MCP 和沙箱的收尾也一起没了。
        let ends = sessions.iter().filter(|s| s.talked()).map(|s| {
            let transcript = self.transcripts.path_of(&s.id);
            let s = Arc::clone(s);
            async move { s.run_session_end("shutdown", Some(&transcript)).await }
        });
        if tokio::time::timeout(SESSION_END_BUDGET, futures::future::join_all(ends))
            .await
            .is_err()
        {
            tracing::warn!("SessionEnd hooks 没在时限内跑完，不等了");
        }
        self.mcp.shutdown().await;
        crate::code_intel::shutdown().await;
        // 回收本进程写下的沙箱授权。会话级（沙箱 Drop）不再各自撤 —— Windows
        // 上 holder 是内核 pid、多会话共享，会话级撤会连累并发会话（见
        // riot_runtime 的 sandbox_win）。所以在这里、所有 turn 都停掉之后撤
        // 一次，撤的是本内核名下全部；强杀路径由下次启动的 recover 兜底。
        // 起 srt-win 子进程 + 遍历 ACL，放阻塞池，别堵住关闭用的 runtime。
        let _ = tokio::task::spawn_blocking(riot_runtime::revoke_all_sandbox_grants).await;
    }
}

fn sandbox_mode(kind: SandboxKind) -> crate::config::SandboxMode {
    match kind {
        SandboxKind::WorkspaceWrite => crate::config::SandboxMode::WorkspaceWrite,
        SandboxKind::WorkspaceWriteNoNet => crate::config::SandboxMode::WorkspaceWriteNoNet,
        SandboxKind::Off => crate::config::SandboxMode::Off,
    }
}
