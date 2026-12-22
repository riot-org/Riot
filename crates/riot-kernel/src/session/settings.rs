//! 会话级设置：权限档与规划、多任务、采样/思考/提示词覆盖、插件、标题。

use super::*;

impl Session {
    /// 这段对话当前的计划（见 [`crate::plan`]）：整份记录（界面归档 +
    /// 活历史）里最近一次成功的 CreatePlan，内容从磁盘现读。
    ///
    /// `live` 由调用方传：开轮时历史已经克隆出来了（可能刚压缩过），再锁
    /// 一次 `self.history` 读到的不一定是同一份。
    pub(super) async fn current_plan(&self, live: &[Message]) -> Option<crate::plan::CurrentPlan> {
        let plan = {
            let archived = self.ui_archive.lock().await;
            crate::plan::latest_plan(&archived, live)?
        };
        crate::plan::load(&self.cwd, plan).await
    }

    /// 这一轮和计划有关的注入，按顺序：当前计划的内容（有计划、且和活历史里
    /// 上一份不同时才附全文，见 `prompt::current_plan_context`）、规划模式的
    /// 提醒（规划模式下）。跟在用户正文之后、其它提醒之前。
    ///
    /// 规划模式提醒的版本 = **上一轮就在规划模式 && 当前计划存在**（对照
    /// Cursor 的 `prevTurnMode === PLAN`）。两个条件缺一不可：只看"历史里
    /// 出现过 CreatePlan"，同一会话第二次进规划会被告知"去改上一份（早就
    /// 构建完的）计划"，压缩后又退回"还没计划"；只看上一轮模式，上一轮问了
    /// 个澄清问题还没交计划，这一轮就会被告知"计划已存在"。
    pub(super) async fn plan_turn(&self, mode: PermissionMode, live: &[Message]) -> Vec<UserContent> {
        let plan = self.current_plan(live).await;
        let iterating =
            *self.prev_turn_mode.lock().await == Some(PermissionMode::Plan) && plan.is_some();
        let last = crate::plan::last_plan_context(live);
        let mut out = Vec::new();
        out.extend(
            plan.as_ref()
                .and_then(|p| crate::prompt::current_plan_context(p, mode, last)),
        );
        out.extend(crate::prompt::plan_mode_reminder(mode, iterating));
        out
    }

    /// 换权限档。传 `Plan` 是旧写法（规划曾经挤在权限档里）：当成"进规划"，
    /// 权限档不动。
    pub async fn set_mode(&self, m: PermissionMode) {
        if m == PermissionMode::Plan {
            *self.planning.lock().await = true;
        } else {
            *self.mode.lock().await = m;
            riot_tools::user_env::set_unrestricted(self.id.as_str(), m == PermissionMode::Unattended);
        }
    }

    /// 进 / 出规划模式。权限档不动。
    pub async fn set_planning(&self, on: bool) {
        *self.planning.lock().await = on;
    }

    #[cfg(test)]
    pub async fn planning(&self) -> bool {
        *self.planning.lock().await
    }

    /// 给提示词用的"工作方式"：规划中是 `Plan`，否则是权限档。提醒文本只关心
    /// "在不在规划"，`Plan` 在这里是个标签，不是权限档。
    pub(super) async fn work_mode(&self) -> PermissionMode {
        if *self.planning.lock().await {
            PermissionMode::Plan
        } else {
            *self.mode.lock().await
        }
    }

    /// 开/关多任务模式。宿主每轮现设（和 mode 同一条规矩）。
    ///
    /// 边沿才有动作：开 → 下一轮注完整准则；关 → 下一轮说一声退出。
    /// 同值重设什么都不动，否则每轮都会重注一遍完整版。
    pub fn set_multitask(&self, on: bool) {
        let mut m = self.multitask_state();
        *m = match (on, *m) {
            (true, Multitask::Off | Multitask::ExitPending) => Multitask::On { announced: false },
            (false, Multitask::On { .. }) => Multitask::ExitPending,
            (_, same) => same,
        };
    }

    pub fn multitask(&self) -> bool {
        matches!(*self.multitask_state(), Multitask::On { .. })
    }

    fn multitask_state(&self) -> std::sync::MutexGuard<'_, Multitask> {
        self.multitask.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_next_step(&self, on: bool) {
        self.next_step.store(on, Ordering::Relaxed);
    }

    /// 收尾卡片关着时，从这一轮的工具里摘掉 NextStep。
    pub(super) fn drop_disabled_tools(&self, tools: &mut Vec<Arc<dyn Tool>>) {
        if !self.next_step.load(Ordering::Relaxed) {
            tools.retain(|t| t.name() != riot_tools::tools::names::NEXT_STEP);
        }
    }

    /// 历史被改写了（压缩、截断、删除、撤回）：之前注入的上下文不再都在
    /// 模型眼前。环境指纹指回 `env_seen`（改写后模型还看得见的最后一份
    /// 快照）、用量档位归零、多任务准则下一轮重注完整版。
    ///
    /// `[约束]` 这几样要一起重置，漏一样就是模型以为自己还知道、其实已经
    /// 看不见了（docs/ENV_DESIGN.md §3.2）。
    pub(super) async fn forget_injected(&self, env_seen: Option<String>) {
        *self.env_memory.lock().await = EnvMemory {
            seen: env_seen,
            band: 0,
        };
        self.forget_multitask_announce();
    }

    /// 历史被动过（压缩、回退、撤回）：完整准则可能不在了，下一轮重注。
    pub(super) fn forget_multitask_announce(&self) {
        let mut m = self.multitask_state();
        if let Multitask::On { .. } = *m {
            *m = Multitask::On { announced: false };
        }
    }

    /// 这一轮该附哪种多任务提醒。跟在用户正文之后，和规划模式提醒同位。
    ///
    /// 有副作用（翻 announced / exit_pending 的状态），每轮只能调一次。
    pub(super) fn multitask_note(&self) -> Option<UserContent> {
        use crate::prompt::{MultitaskNote, multitask_reminder};
        let mut m = self.multitask_state();
        let note = match *m {
            Multitask::On { announced: true } => MultitaskNote::Short,
            Multitask::On { announced: false } => MultitaskNote::Full,
            Multitask::ExitPending => MultitaskNote::Exit,
            Multitask::Off => return None,
        };
        *m = match *m {
            Multitask::On { .. } => Multitask::On { announced: true },
            _ => Multitask::Off,
        };
        Some(multitask_reminder(note))
    }

    /// 界面上的按钮（转到后台 / 并行构建）→ 一条带外提醒塞进当前轮。
    ///
    /// 走队列的**带外**那一半（[`QueuedKind::Nudge`]，面板看不见），内核在
    /// 下一个安全点注入 —— 正是"这一批工具结果全部就位、模型还没开口"
    /// 的那一刻，所以最迟一次工具调用之后就生效，不必等整轮跑完。没有轮
    /// 在跑返回 false：按钮的语义是对正在进行的工作说话，闲着时没有对象。
    ///
    /// 「并行构建」顺手把会话切进多任务模式（Cursor 同款：点它就算进入
    /// Multitask）；宿主那边的开关由前端同步，下一轮 TurnConfig 传回来
    /// 是同一个值。
    ///
    /// 「构建」/「并行构建」如今在回合结束后才出现，正常走的是开轮那条路
    /// （[`TurnInput::nudge`]）；这里仍然接住它们 —— 轮中收到就按轮中处理。
    pub async fn nudge(&self, nudge: riot_protocol::Nudge) -> bool {
        use riot_protocol::Nudge;
        let g = self.running.lock().await;
        if g.is_none() {
            return false;
        }
        if matches!(nudge, Nudge::BuildInParallel) {
            // 进多任务模式，完整准则跟着这条一起进去（并行构建的提醒引用了它）。
            *self.multitask_state() = Multitask::On { announced: true };
        }
        let mut msg_content = Vec::new();
        if matches!(nudge, Nudge::BuildInParallel) {
            msg_content.push(crate::prompt::multitask_reminder(
                crate::prompt::MultitaskNote::Full,
            ));
        }
        msg_content.push(crate::prompt::nudge_reminder(nudge));
        let id = self.ids.next_id("msg");
        self.queue.push(QueuedEntry {
            id: id.clone(),
            kind: QueuedKind::Nudge,
            msg: Message::User {
                id: MessageId::from_raw(id),
                content: msg_content,
                meta: MessageMeta {
                    synthetic: true,
                    ..Default::default()
                },
            },
        });
        tracing::info!(session = %self.id.as_str(), ?nudge, "界面提醒已排队，下一批工具结果就位时注入");
        true
    }

    #[cfg(test)]
    pub async fn mode(&self) -> PermissionMode {
        *self.mode.lock().await
    }

    /// 本会话已授权的渗透 scope（host 列表）。
    ///
    /// scope 表达为伪工具 `Pentest` 的 `scope:<host>` allow 规则（见
    /// riot-tools 的 browser scope 判定）。这里把它们从会话规则里挑出来、
    /// 剥掉前缀，给前端展示。
    pub async fn scope_hosts(&self) -> Vec<String> {
        self.rules
            .lock()
            .await
            .iter()
            .filter(|r| r.tool == "Pentest")
            .filter_map(|r| r.pattern.as_deref())
            .filter_map(|p| p.strip_prefix("scope:"))
            .map(ToOwned::to_owned)
            .collect()
    }

    /// 撤销一个渗透 scope 授权。撤销后该目标的侵入性动作会重新要求授权
    /// （`HostGate` 和这里共享同一份规则 Arc，下次判定立刻生效）。
    pub async fn revoke_scope(&self, host: &str) {
        let want = format!("scope:{host}");
        self.rules
            .lock()
            .await
            .retain(|r| !(r.tool == "Pentest" && r.pattern.as_deref() == Some(want.as_str())));
    }

    /// 设置 Python 虚拟环境。None 表示清除，回到宿主默认环境。
    pub async fn set_python_venv(&self, venv: Option<String>) {
        *self.python_venv.lock().await = venv.filter(|v| !v.trim().is_empty());
    }

    pub async fn python_venv(&self) -> Option<String> {
        self.python_venv.lock().await.clone()
    }

    /// 宿主每轮传来的生效插件清单。
    pub async fn set_plugins(&self, plugins: Vec<riot_protocol::PluginRef>) {
        *self.plugins.lock().await = plugins;
    }

    /// 读一遍本轮生效的插件目录。每次调用都现读 —— 和 SKILL.md、hooks.json
    /// 同一条规矩：目录里的东西改了下一轮生效，不缓存。
    pub async fn load_plugins(&self) -> Vec<crate::plugins::Loaded> {
        let refs = self.plugins.lock().await.clone();
        let data_root = crate::plugins::data_root(&crate::config::config_path());
        crate::plugins::load_all(&refs, &data_root)
    }

    /// 设置会话级追加提示词。None 或空白表示清除，只用内置提示词。
    pub async fn set_system_prompt(&self, prompt: Option<String>) {
        *self.system_prompt_extra.lock().await = prompt.filter(|p| !p.trim().is_empty());
    }

    /// 设置会话级思考策略。下一轮生效。
    pub async fn set_thinking(&self, policy: riot_protocol::ThinkingPolicy) {
        *self.thinking_override.lock().await = policy;
    }

    pub async fn thinking(&self) -> riot_protocol::ThinkingPolicy {
        *self.thinking_override.lock().await
    }

    pub async fn system_prompt_extra(&self) -> Option<String> {
        self.system_prompt_extra.lock().await.clone()
    }

    /// 手动设置标题。None 或空串表示清除，回退到自动标题。
    ///
    /// 标题在摘录头部和 INDEX 里都有，改了要跟上 —— 这和下面的
    /// [`Self::set_auto_title`] 是仅有的两个不在 `running` 保护下的触发点，
    /// 写入器的"锁里取快照"就是为它们准备的。
    pub async fn set_title(&self, title: Option<String>) {
        self.titles.lock().await.custom = title.filter(|t| !t.trim().is_empty());
        self.refresh_digest().await;
    }

    /// 宿主换上了新的自动标题（模型起的名字，见 [`crate::naming`]）。
    ///
    /// 多半到得比第一轮结束早（起名只要一两秒），那时摘录会在轮次结束时
    /// 带着新名字重写；但第一轮很短、起名的模型又慢的话，名字到的时候轮次
    /// 已经结束了 —— 所以这里和手动改名一样当场重写一次，不等下一轮。
    pub async fn set_auto_title(&self, title: Option<String>) {
        self.titles.lock().await.auto = title.filter(|t| !t.trim().is_empty());
        self.refresh_digest().await;
    }

    /// 会话标题：手动改过的优先，其次自动标题（第一句用户输入的截断，或者
    /// 模型按那句话起的名字，见 [`crate::naming`]）。都没有就是 None（还没
    /// 说过话）。
    pub async fn title(&self) -> Option<String> {
        let t = self.titles.lock().await;
        t.custom.clone().or_else(|| t.auto.clone())
    }
}
