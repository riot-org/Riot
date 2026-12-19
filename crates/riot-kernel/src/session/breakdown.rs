//! 上下文占用明细（界面上的占用环和分类）。

use super::*;

/// 一个工具定义折多少 token：名字 + 描述 + schema 的字节，走协议的统一折算。
pub(super) fn spec_tokens(spec: &riot_protocol::ToolSpec) -> u32 {
    let schema = serde_json::to_string(&spec.input_schema).map_or(0, |s| s.len());
    riot_protocol::provider::estimate_tokens(spec.name.len() + spec.description.len() + schema)
}

/// 历史里的记忆文件（首条消息或压缩后重注的那份）。
pub(super) fn memory_items(messages: &[Message]) -> Vec<riot_protocol::ContextItem> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|c| match c {
            UserContent::Attachment(a @ Attachment::Memory { path, .. }) => {
                Some(riot_protocol::ContextItem {
                    name: path.display().to_string(),
                    tokens: riot_protocol::provider::estimate_tokens(
                        a.model_text().map_or(0, |t| t.len()),
                    ),
                })
            }
            _ => None,
        })
        .collect()
}

pub(super) fn sum_items(items: &[riot_protocol::ContextItem]) -> u32 {
    items.iter().map(|i| i.tokens).fold(0, u32::saturating_add)
}

/// 上下文明细的分类与对账（见 [`riot_protocol::context`] 的取舍）。
///
/// 固定部分（系统提示词、工具、记忆文件）按字节估；「消息」取服务方最近
/// 一次报的真实占用减去固定部分，于是各项之和 = 真实占用 + 之后新增的估算。
/// 没有 usage 时全部按内容估。`hidden` 是 ToolSearch 延迟着、没进请求的工具。
pub(super) fn breakdown_of(
    system: &str,
    rules_bytes: usize,
    specs: &[riot_protocol::ToolSpec],
    hidden: &[riot_protocol::ToolSpec],
    history: &[Message],
    provider: &dyn Provider,
) -> riot_protocol::ContextBreakdown {
    use riot_protocol::provider::estimate_tokens;

    let custom_instructions = estimate_tokens(rules_bytes);
    let system_prompt = estimate_tokens(system.len().saturating_sub(rules_bytes));

    let mut system_tools = 0u32;
    let mut skills = 0u32;
    let mut mcp_tools = Vec::new();
    for spec in specs {
        let t = spec_tokens(spec);
        if is_mcp_tool(&spec.name) {
            mcp_tools.push(riot_protocol::ContextItem {
                name: spec.name.clone(),
                tokens: t,
            });
        } else if spec.name == SKILL_TOOL {
            skills = skills.saturating_add(t);
        } else {
            system_tools = system_tools.saturating_add(t);
        }
    }
    let mut deferred_system_tools = 0u32;
    let mut deferred_mcp_tools = Vec::new();
    for spec in hidden {
        let t = spec_tokens(spec);
        if is_mcp_tool(&spec.name) {
            deferred_mcp_tools.push(riot_protocol::ContextItem {
                name: spec.name.clone(),
                tokens: t,
            });
        } else {
            deferred_system_tools = deferred_system_tools.saturating_add(t);
        }
    }

    // 以最近一次 usage 为界：之前的记忆文件已经被服务方数进了真实占用，
    // 之后的还没有 —— 两段各自从对应那一侧扣掉。
    let (split, reported) = riot_protocol::provider::last_usage_checkpoint(history);
    let (before, after) = history.split_at(split);
    let memory_before = memory_items(before);
    let memory_after = memory_items(after);
    let fixed = [system_prompt, custom_instructions, system_tools, skills]
        .into_iter()
        .chain(mcp_tools.iter().map(|i| i.tokens))
        .fold(0, u32::saturating_add);

    let (reported, messages, since_last_update) = if reported > 0 {
        let messages = reported
            .saturating_sub(fixed)
            .saturating_sub(sum_items(&memory_before));
        let since = provider
            .estimate_tokens_of(after)
            .saturating_sub(sum_items(&memory_after));
        (Some(reported), messages, since)
    } else {
        let messages = provider
            .estimate_tokens_of(history)
            .saturating_sub(sum_items(&memory_after));
        (None, messages, 0)
    };

    let mut memory_files = memory_before;
    memory_files.extend(memory_after);
    let total = [fixed, sum_items(&memory_files), messages, since_last_update]
        .into_iter()
        .fold(0, u32::saturating_add);
    riot_protocol::ContextBreakdown {
        reported,
        system_prompt,
        custom_instructions,
        system_tools,
        mcp_tools,
        skills,
        memory_files,
        messages,
        since_last_update,
        deferred_system_tools,
        deferred_mcp_tools,
        total,
    }
}

impl Session {
    /// 上下文明细：照开轮的同一套装配估出系统提示词和工具清单，再和历史
    /// 里服务方报过的真实占用对账（见 [`riot_protocol::context`]）。
    ///
    /// 不开轮、不激活沙箱、不碰权限闸：只装出"这一轮如果现在开，请求里会有
    /// 什么"。和真开轮的唯一差别是 Task 工具 —— 它要整套子 agent 依赖才
    /// 造得出来，这里直接取它的描述和 schema（两者都不随依赖变）。
    pub async fn context_breakdown(
        &self,
        model: &riot_protocol::ModelEndpoint,
        extra_tools: Vec<Arc<dyn Tool>>,
        python_venv: Option<&str>,
        extra: Option<&str>,
    ) -> Result<riot_protocol::ContextBreakdown, SessionError> {
        #[cfg(test)]
        let built = match self.test_provider.get() {
            Some(p) => Ok(Arc::clone(p)),
            None => crate::models::provider_from_endpoint(model),
        };
        #[cfg(not(test))]
        let built = crate::models::provider_from_endpoint(model);
        let provider = built.map_err(|e| SessionError::Invalid(e.into()))?;

        self.hydrate().await;
        let plugins = self.load_plugins().await;
        let hook_engine = crate::hooks::HookEngine::load(&self.cwd, self.id.as_str(), &plugins);
        let profile = crate::adapt::profile_for(model);
        let clock = riot_providers::watchdog::TokioClock;
        let today =
            riot_tools::tools::web::date::year_month(riot_protocol::tool::Clock::now_ms(&clock));

        let mut tools = riot_tools::tools::builtin();
        self.drop_disabled_tools(&mut tools);
        crate::code_intel::decorate_edits(&mut tools);
        tools.push(Arc::new(riot_tools::tools::schedule::ScheduleTool::new(
            self.schedule_access(),
        )));
        merge_extra_tools(&mut tools, extra_tools);
        let task = riot_protocol::ToolSpec {
            name: riot_core::todo_nudge::TASK.to_owned(),
            description: crate::subagent::task_prompt(),
            input_schema: serde_json::to_value(crate::subagent::task_input_schema())
                .unwrap_or_else(|_| serde_json::json!({ "type": "object" })),
        };
        let names = |tools: &[Arc<dyn Tool>]| -> Vec<String> {
            tools
                .iter()
                .map(|t| t.name().to_owned())
                .chain(std::iter::once(task.name.clone()))
                .collect()
        };
        // 沙箱只看缓存的那份：激活很贵（见 active_sandbox），而它只影响
        // Bash 描述里几句话。
        let sandboxed = self.sandbox.lock().await.is_some();
        let make_ctx = |sibling_tools: Vec<String>| PromptContext {
            cwd: self.cwd.clone(),
            platform: std::env::consts::OS.to_owned(),
            sandboxed,
            sibling_tools,
            today: today.clone(),
        };
        let render_ctx = make_ctx(names(&tools));
        let deferred = self.defer_tools(&mut tools, &render_ctx);
        let prompt_ctx = make_ctx(names(&tools));
        // 和 Registry::specs 同一份映射（注册表在开轮时已经证明过不撞名）。
        let mut specs: Vec<riot_protocol::ToolSpec> = tools
            .iter()
            .map(|t| riot_protocol::ToolSpec {
                name: t.name().to_owned(),
                description: t.prompt(&prompt_ctx),
                input_schema: serde_json::to_value(t.input_schema())
                    .unwrap_or_else(|_| serde_json::json!({ "type": "object" })),
            })
            .collect();
        let hidden: Vec<riot_protocol::ToolSpec> = match &deferred {
            Some(pool) => {
                let (hidden, shown) = specs.into_iter().partition(|s| pool.is_hidden(&s.name));
                specs = shown;
                hidden
            }
            None => Vec::new(),
        };
        specs.push(task);

        let digests_dir = self.digests_dir();
        let input = self.prompt_input(
            &model.model,
            &today,
            python_venv,
            extra,
            &hook_engine,
            digests_dir.as_deref(),
            profile.flavor,
        );
        let system = crate::prompt::system_prompt(&input);
        let rules = crate::prompt::rules_bytes(&input);

        let history = self.history.lock().await.clone();
        Ok(breakdown_of(
            &system,
            rules,
            &specs,
            &hidden,
            &history,
            provider.as_ref(),
        ))
    }
}
