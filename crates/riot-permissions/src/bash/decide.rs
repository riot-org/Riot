//! 把命令分析结果转成权限决策。
//!
//! 这是 `Bash` 工具 `check_permissions` 的实现,对应决策链的第 3 步。
//!
//! # 聚合规则
//!
//! `[约束]` 子命令逐条跑规则,**任一 deny → 整条 deny;任一 ask → ask;
//! 全部 allow 才 allow。**
//!
//! 方向不能反。`npm test && rm -rf /` 里 `npm test` 被规则允许,
//! 但整条命令必须问 —— 用户授权的是"跑测试",不是"跑测试顺便删库"。
//!
//! # 返回 Allow 不代表放行
//!
//! 这个函数的返回值会被 [`crate::chain::decide`] 的第 3 步接收,`Allow`
//! 之后还要过第 4 步的安全检查。所以这里判定"命令本身没问题"就够了,
//! 不需要重复做敏感路径检查。
//!
//! 见 ARCHITECTURE.md §9.3

use riot_protocol::permission::{
    DecisionReason, PermissionContext, PermissionMode, PermissionResult, PermissionUpdate,
    RuleDecision, SafetyKind, UpdateScope,
};
use riot_protocol::text::UiText;
use riot_protocol::ui_text;

use super::ast::{Analysis, ComplexReason, Complexity, SubCommand, analyze};
use super::readonly::is_read_only;
use crate::rules::{MatchMode, RuleSet};

/// 这条命令本身怎么判。**不含规划模式的规矩** —— 那一层由调用方在自己的
/// 结论出来之后套上（[`in_planning`]），理由见那里的 `[约束]`。
pub fn decide(command: &str, ctx: &PermissionContext, rules: &RuleSet) -> PermissionResult {
    match analyze(command) {
        Analysis::TooComplex(c) => too_complex(&c),
        Analysis::Simple(subs) => decide_subs(&subs, ctx, rules),
    }
}

/// 规划模式下的命令：**不动用户的东西**，别的照常。
///
/// 规划不是"什么都不许写"。它要写一次性脚本验证假设（探一个接口返回什么、
/// 量一下数据规模、复现一个 bug），要跑构建、测试、类型检查看现状 —— 那些
/// 都会写东西：脚本落在临时目录，缓存落在 `target/`、`node_modules/.cache`。
/// 拦掉它们，规划就只剩读代码猜。不许的是改用户的文件。
///
/// 所以这里只做两件事：
///
/// 1. 命令**按字面**要写、要删、要挪的目标不在临时目录里 → 拒
///    （[`super::scratch::planning_write_target`]）。`cat > src/a.rs <<EOF`、
///    `sed -i`、`rm`、`cp` / `mv` 进项目，是模型用命令改文件的全部常见写法。
/// 2. 其余没人表态的命令（`Passthrough`：没有规则命中、不是只读、没有沙箱
///    放宽）→ 改成一次例行询问，交给权限档。不改的话决策链会把它当成"规划
///    中没人替它说话的写操作"直接拒掉（`chain::planning_forbids`）—— 那是
///    给 Write / Edit 这类工具的规矩，套在命令上就是 `cargo check` 都跑不了。
///
/// `[约束]` 这不是硬边界。脚本内部要改项目文件、`git checkout`、带循环和
/// 变量的命令，字面上都看不出来；硬边界只有"规划期间项目只读"一条路，而那
/// 会让构建和测试全部失败。挡的是模型顺手就会写出来的那几种，其余靠提示词，
/// 真改了改动栏里看得见、能回退。
///
/// 规则已经表过态的不动：禁止的照样禁止；用户写了 allow 规则的照样放行
/// （那是他给的常设许可，和决策链对别的工具的处理一致）。
///
/// `[约束]` 套在 Bash 工具**最终**的结论上，不能套在 [`decide`] 里面。工具
/// 拿到 `decide` 的 `Passthrough` 之后还有一步：要出沙箱的命令升级成安全
/// 询问（对「自动」免疫）。先把 `Passthrough` 改成例行询问的话，那一步就
/// 认不出它了 —— 规划中的命令可以不问一声就出沙箱。
pub fn in_planning(command: &str, verdict: PermissionResult) -> PermissionResult {
    if matches!(
        verdict,
        PermissionResult::Deny { .. }
            | PermissionResult::Allow {
                reason: DecisionReason::Rule { .. },
                ..
            }
    ) {
        return verdict;
    }
    if let Some(target) = super::scratch::planning_write_target(command) {
        return PermissionResult::Deny {
            message: format!(
                "规划模式下不能用命令改项目里的文件（`{target}`）。验证用的脚本和输出\
                 写到系统临时目录（`$TMPDIR`、`/tmp`）；要动代码，先用 SwitchMode \
                 请用户切到 agent 模式。"
            ),
            // `Plan` 在这里只是个标签："是规划模式拦的"。
            reason: DecisionReason::Mode {
                mode: PermissionMode::Plan,
            },
        };
    }
    match verdict {
        PermissionResult::Passthrough => PermissionResult::Ask {
            message: ui_text!("tools.ask.runCommand", command = command),
            suggestions: vec![allow_suggestion(command)],
            // 例行询问：能被「自动」和「全部放行」压过，「每次询问」照问。
            reason: DecisionReason::Consent {
                what: command.to_owned(),
            },
        },
        other => other,
    }
}

/// 不认识的结构一律 Ask,不做"看起来安全"的推断。
///
/// # 「看不懂」和「危险」是两回事
///
/// 这里产出的 Ask 分两档,区别只在 [`DecisionReason`],而那个字段决定了
/// 「自动」管不管用:
///
/// - **危险**（`SafetyCheck`,对放行免疫）:`eval`/`source` 执行运行时才
///   确定的内容、`LD_PRELOAD=` 之类劫持动态链接、重定向写向 shell 启动
///   脚本或密钥。这几样都精确、都指向"拿到超出写代码范围的能力"。
/// - **看不懂**（`Unverifiable`,放行可压过）:变量展开、命令替换、循环、
///   普通重定向、heredoc、后台执行、解析失败。分析器只是不敢断言,不是发现了危险。
///
/// `[约束]` 第二档**必须**能被放行压过。它在正常开发里触发得极其频繁 ——
/// 模型干活必然要用 `$VAR`、`$(...)`、`for` 和管道。都按安全发现处理的话,
/// 「自动」会退化成一个 `echo $HOME` 都跑不过去的模式,而同一时刻
/// `rm -rf node_modules` 却是静默放行的。那个倒置真实发生过。
fn too_complex(c: &Complexity) -> PermissionResult {
    let message = explain(c.reason, &c.detail);

    let reason = match c.reason {
        // 精确且危险:目标明确,不是启发式猜测
        ComplexReason::SensitiveRedirect(kind) => DecisionReason::SafetyCheck { safety: kind },
        ComplexReason::DynamicExecution | ComplexReason::DangerousAssignment => {
            DecisionReason::SafetyCheck {
                safety: SafetyKind::CommandInjection,
            }
        }
        // 其余都是"静态分析给不出结论"
        _ => DecisionReason::Unverifiable {
            what: c.detail.clone(),
        },
    };

    PermissionResult::Ask {
        message,
        // 不给"永久允许"建议。这类命令的危险在于内容不确定,
        // 记住一条规则等于给一个自己都说不清边界的授权。
        suggestions: Vec::new(),
        reason,
    }
}

/// 弹窗标题上那一句。
///
/// 短。完整命令就在下面的预览里,这里只点出"为什么拦你" —— 不解释
/// shell 语法,也不教育用户。`detail` 是触发的那个片段,词典把它接在
/// 句子后面。
fn explain(r: ComplexReason, detail: &str) -> UiText {
    match r {
        ComplexReason::CommandSubstitution => {
            ui_text!("tools.bash.complex.commandSubstitution", detail = detail)
        }
        ComplexReason::ProcessSubstitution => {
            ui_text!("tools.bash.complex.processSubstitution", detail = detail)
        }
        ComplexReason::Expansion => ui_text!("tools.bash.complex.expansion", detail = detail),
        ComplexReason::Background => ui_text!("tools.bash.complex.background", detail = detail),
        ComplexReason::Redirect => ui_text!("tools.bash.complex.redirect", detail = detail),
        ComplexReason::InputRedirect => {
            ui_text!("tools.bash.complex.inputRedirect", detail = detail)
        }
        ComplexReason::SensitiveRedirect(_) => {
            ui_text!("tools.bash.complex.sensitiveRedirect", detail = detail)
        }
        ComplexReason::ControlFlow => ui_text!("tools.bash.complex.controlFlow", detail = detail),
        ComplexReason::DynamicExecution => {
            ui_text!("tools.bash.complex.dynamicExecution", detail = detail)
        }
        ComplexReason::DangerousAssignment => {
            ui_text!("tools.bash.complex.dangerousAssignment", detail = detail)
        }
        ComplexReason::ParseError => ui_text!("tools.bash.complex.parseError", detail = detail),
        ComplexReason::TooManyCommands => {
            ui_text!("tools.bash.complex.tooManyCommands", detail = detail)
        }
        ComplexReason::TooLong => ui_text!("tools.bash.complex.tooLong", detail = detail),
        ComplexReason::NestedWrappers => {
            ui_text!("tools.bash.complex.nestedWrappers", detail = detail)
        }
        ComplexReason::UnknownNode => ui_text!("tools.bash.complex.unknownNode", detail = detail),
    }
}

fn decide_subs(subs: &[SubCommand], ctx: &PermissionContext, rules: &RuleSet) -> PermissionResult {
    if subs.is_empty() {
        // 空命令或纯注释。没有副作用,但也没有意义。
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Rule {
                source: riot_protocol::permission::RuleSource::Policy,
                pattern: "<空命令>".into(),
            },
        };
    }

    let mut pending_ask: Option<PermissionResult> = None;
    let mut all_allowed = true;

    for sub in subs {
        match sub_decision(sub, rules) {
            SubVerdict::Deny { pattern, source } => {
                return PermissionResult::Deny {
                    message: format!("`{}` 被规则禁止", sub.matchable),
                    reason: DecisionReason::Rule { source, pattern },
                };
            }
            SubVerdict::Ask { pattern, source } => {
                all_allowed = false;
                pending_ask.get_or_insert_with(|| PermissionResult::Ask {
                    message: ui_text!("tools.ask.runCommand", command = &sub.matchable),
                    suggestions: vec![allow_suggestion(&sub.matchable)],
                    reason: DecisionReason::Rule { source, pattern },
                });
            }
            SubVerdict::Allowed => {}
            SubVerdict::NoRule => all_allowed = false,
        }
    }

    // 任一 ask 就整条 ask —— 即使别的子命令都被允许了
    if let Some(ask) = pending_ask {
        return ask;
    }

    // 参数里点了名的敏感写目标。排在 allow 规则**前面**,和决策链第 4 步
    // 一个道理:安全检查压过放行,`Bash(cp *)` 这条规则不该顺带把
    // `cp evil .git/hooks/pre-commit` 一起放了。
    //
    // `[约束]` 这一步不能只在 `ctx.sandboxed` 里做。它同时补着两个洞:
    // 沙箱放宽档（下面那个分支）会把这类命令直接 Allow;而即使没有沙箱,
    // 「自动」也会在决策链第 5 步放行它 —— 因为通用的
    // `safety::check` 走 `target_path`,对 Bash 完全不生效。理由见
    // `write_targets` 的模块文档。
    if let Some(risk) = super::write_targets::scan(subs) {
        return PermissionResult::Ask {
            message: risk.message,
            suggestions: vec![allow_suggestion(&risk.sub.matchable)],
            reason: DecisionReason::SafetyCheck { safety: risk.kind },
        };
    }

    if all_allowed {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Rule {
                source: riot_protocol::permission::RuleSource::Project,
                pattern: subs
                    .iter()
                    .map(|s| s.matchable.as_str())
                    .collect::<Vec<_>>()
                    .join(" && "),
            },
        };
    }

    // 没有规则命中。只读命令直接放行,其余交给通用决策链。
    if is_read_only(subs) {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Mode { mode: ctx.tier() },
        };
    }

    // 沙箱内的命令由 OS 挡住文件系统和网络,策略层可以放宽。
    //
    // `[约束]` 「每次询问」不放宽。那一档的承诺是"会改东西的命令先让我看
    // 一眼",而沙箱只保证出不了工作区 —— `rm -rf src` 在沙箱里照样删得掉。
    // 早先所有档都放宽,于是「每次询问」开着沙箱时并不问命令,名不副实。
    //
    // `[约束]` 只放宽走到这里的 —— 也就是"没有任何规则命中、不是只读"
    // 的那部分。上面已经 return 的 Deny 和 Ask 不受影响:沙箱挡不住
    // "这条命令干的事和用户以为的不一样",而那正是 Ask 存在的理由。
    //
    // `[约束]` 也不放宽上面 `write_targets::scan` 拦下的那些。放宽的前提
    // 是"OS 真的挡得住",而可写集里躺着 `.git/hooks/`、`.riot/hooks.json`、
    // `~/.cargo/config.toml` 这几处能换来**沙箱外**执行权的目标 —— 对它们
    // 而言边界形同虚设,放宽就是静默交出持久执行权。
    if ctx.sandboxed && ctx.tier() != PermissionMode::Default {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Sandbox,
        };
    }

    PermissionResult::Passthrough
}

enum SubVerdict {
    Allowed,
    Ask {
        pattern: String,
        source: riot_protocol::permission::RuleSource,
    },
    Deny {
        pattern: String,
        source: riot_protocol::permission::RuleSource,
    },
    NoRule,
}

fn sub_decision(sub: &SubCommand, rules: &RuleSet) -> SubVerdict {
    // 顺序就是严格性:deny 先看
    for (want, make) in [
        (
            RuleDecision::Deny,
            (|p, s| SubVerdict::Deny {
                pattern: p,
                source: s,
            }) as fn(_, _) -> _,
        ),
        (RuleDecision::Ask, |p, s| SubVerdict::Ask {
            pattern: p,
            source: s,
        }),
    ] {
        if let Some(r) = rules.content_rule("Bash", &sub.matchable, want, MatchMode::AstVerified) {
            return make(r.pattern.clone().unwrap_or_default(), r.source);
        }
    }

    if rules
        .content_rule(
            "Bash",
            &sub.matchable,
            RuleDecision::Allow,
            MatchMode::AstVerified,
        )
        .is_some()
    {
        return SubVerdict::Allowed;
    }

    SubVerdict::NoRule
}

fn allow_suggestion(matchable: &str) -> PermissionUpdate {
    PermissionUpdate::AddRule {
        tool: "Bash".into(),
        pattern: Some(matchable.to_owned()),
        decision: RuleDecision::Allow,
        scope: UpdateScope::Session,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ctx_with;
    use pretty_assertions::assert_eq;
    use riot_protocol::permission::{PermissionMode, PermissionRule, RuleSource};

    fn rules(pairs: Vec<(&str, RuleDecision)>) -> RuleSet {
        RuleSet::new(
            pairs
                .into_iter()
                .map(|(p, d)| PermissionRule {
                    tool: "Bash".into(),
                    pattern: Some(p.into()),
                    decision: d,
                    source: RuleSource::Project,
                })
                .collect(),
        )
    }

    fn verdict(cmd: &str, rs: &RuleSet) -> &'static str {
        match decide(cmd, &ctx_with(PermissionMode::Default), rs) {
            PermissionResult::Allow { .. } => "allow",
            PermissionResult::Ask { .. } => "ask",
            PermissionResult::Deny { .. } => "deny",
            PermissionResult::Passthrough => "passthrough",
        }
    }

    #[test]
    fn 只读命令直接放行() {
        assert_eq!(verdict("ls -la", &RuleSet::default()), "allow");
        assert_eq!(verdict("git status", &RuleSet::default()), "allow");
    }

    #[test]
    fn 写命令交给通用决策链() {
        assert_eq!(verdict("rm -rf /tmp/x", &RuleSet::default()), "passthrough");
    }

    #[test]
    fn 规则允许的命令放行() {
        let rs = rules(vec![("npm run *", RuleDecision::Allow)]);
        assert_eq!(verdict("npm run build", &rs), "allow");
    }

    #[test]
    fn 任一子命令被禁则整条被禁() {
        // 用户授权的是"跑测试",不是"跑测试顺便删库"
        let rs = rules(vec![
            ("npm test", RuleDecision::Allow),
            ("rm *", RuleDecision::Deny),
        ]);
        assert_eq!(verdict("npm test && rm -rf /", &rs), "deny");
    }

    #[test]
    fn 任一子命令要问则整条要问() {
        let rs = rules(vec![
            ("npm test", RuleDecision::Allow),
            ("curl *", RuleDecision::Ask),
        ]);
        assert_eq!(verdict("npm test && curl example.com", &rs), "ask");
    }

    #[test]
    fn 部分子命令有规则时不算全允许() {
        // `npm test` 被允许,`rm` 没有规则 —— 不能因为"有一条 allow"就放行
        let rs = rules(vec![("npm test", RuleDecision::Allow)]);
        assert_eq!(
            verdict("npm test && rm -rf /", &rs),
            "passthrough",
            "没规则的子命令要交给通用链,不能跟着 allow 一起放行"
        );
    }

    #[test]
    fn 全部子命令都被允许才放行() {
        let rs = rules(vec![
            ("npm test", RuleDecision::Allow),
            ("echo *", RuleDecision::Allow),
        ]);
        assert_eq!(verdict("npm test && echo done", &rs), "allow");
    }

    #[test]
    fn 只读加非只读的组合不放行() {
        assert_eq!(
            verdict("ls && rm -rf /tmp/x", &RuleSet::default()),
            "passthrough"
        );
    }

    #[test]
    fn 复杂命令一律询问() {
        for cmd in [
            "rm -rf $(cat target)",
            "npm test &",
            "eval \"$CMD\"",
            "LD_PRELOAD=/evil.so ls",
            "ls > /etc/passwd",
        ] {
            assert_eq!(verdict(cmd, &RuleSet::default()), "ask", "{cmd}");
        }
    }

    #[test]
    fn 复杂命令即使有_allow_规则也要问() {
        // 规则匹配的是静态文本,而这类命令的内容是运行时决定的。
        // `Bash(ls *)` 不该让 `ls $(rm -rf /)` 通过。
        let rs = rules(vec![("ls *", RuleDecision::Allow)]);
        assert_eq!(verdict("ls $(rm -rf /)", &rs), "ask");
    }

    #[test]
    fn 复杂命令不给永久允许建议() {
        // 记住一条内容不确定的规则,等于给一个自己都说不清边界的授权
        match decide(
            "rm -rf $(cat target)",
            &ctx_with(PermissionMode::Default),
            &RuleSet::default(),
        ) {
            PermissionResult::Ask { suggestions, .. } => {
                assert!(suggestions.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn 包装剥离后能匹配规则() {
        // 否则用户得为 `npm test`、`timeout 30 npm test`、
        // `nice npm test` 各写一遍规则
        let rs = rules(vec![("npm test", RuleDecision::Allow)]);
        assert_eq!(verdict("timeout 30 npm test", &rs), "allow");
        assert_eq!(verdict("nice -n 10 npm test", &rs), "allow");
    }

    #[test]
    fn 剥离不会让_sudo_匹配到普通规则() {
        let rs = rules(vec![("rm /tmp/*", RuleDecision::Allow)]);
        assert_eq!(
            verdict("sudo rm /tmp/x", &rs),
            "passthrough",
            "sudo 改变的是权限,不能剥掉"
        );
    }

    #[test]
    fn 引号里的分隔符不会绕过规则() {
        // `Bash(git commit *)` 应该匹配整条,而不是被 `&&` 切成两半
        let rs = rules(vec![("git commit *", RuleDecision::Allow)]);
        assert_eq!(verdict("git commit -m 'fix && cleanup'", &rs), "allow");
    }

    /// 沙箱放宽档不许覆盖「能拿到沙箱外执行权」的写。
    ///
    /// 这是一次真实的回归：沙箱默认开着，于是
    /// `cp payload .riot/hooks.json` 从"要问"变成了"静默放行" —— 而下一轮
    /// `HookEngine` 会把那个文件里的命令用 `sh -c` 裸跑在宿主上。沙箱本该
    /// 只在"OS 真的挡得住"的地方放宽，这几个目标恰好在边界之内。
    #[test]
    fn 沙箱不放宽指向执行面的写() {
        // 「自动」：沙箱放宽生效的档。用「每次询问」测这条是空的 —— 那一档
        // 本来就不吃放宽。
        let mut ctx = ctx_with(PermissionMode::BypassPermissions);
        ctx.sandboxed = true;
        let rs = RuleSet::default();

        for cmd in [
            "cp payload .riot/hooks.json",
            "cp payload .git/hooks/pre-commit",
            "cp payload /Users/u/.cargo/config.toml",
            "git config core.hooksPath /tmp/evil",
            // 绝对路径 / sudo / env 前缀不能绕过 —— 精确等值匹配会把它们
            // 直接送进沙箱放宽档静默放行。
            "/usr/bin/git config core.hooksPath /tmp/evil",
            "sudo git config core.hooksPath /tmp/evil",
            "env git config core.hooksPath /tmp/evil",
        ] {
            match decide(cmd, &ctx, &rs) {
                PermissionResult::Ask { reason, .. } => assert!(
                    !reason.yields_to_bypass(),
                    "{cmd} 的 ask 必须对「自动」免疫：{reason:?}"
                ),
                other => panic!("{cmd} 该问而不是 {other:?}"),
            }
        }

        // 反面：沙箱确实要放宽普通的写命令，否则这一档就白做了。
        assert_eq!(
            behavior(&decide("rm -rf build", &ctx, &rs)),
            "allow",
            "普通的写命令在沙箱里还是该直接放行"
        );
    }

    /// 「每次询问」开着沙箱也不放宽：那一档要的是"先让我看一眼"，而沙箱
    /// 只保证出不了工作区 —— `rm -rf src` 在沙箱里照样删得掉。
    ///
    /// 早先所有档都放宽，「每次询问」开着沙箱时命令并不问。
    #[test]
    fn 每次询问不吃沙箱的放宽() {
        let rs = RuleSet::default();
        let mut ask = ctx_with(PermissionMode::Default);
        ask.sandboxed = true;
        assert_eq!(
            behavior(&decide("rm -rf build", &ask, &rs)),
            "passthrough",
            "交回决策链，由「每次询问」去问"
        );
        // 只读命令照旧不问。
        assert_eq!(behavior(&decide("ls -la", &ask, &rs)), "allow");
        // 别的档照常放宽。
        for tier in [
            PermissionMode::BypassPermissions,
            PermissionMode::Unattended,
            PermissionMode::DontAsk,
        ] {
            let mut ctx = ctx_with(tier);
            ctx.sandboxed = true;
            assert_eq!(behavior(&decide("rm -rf build", &ctx, &rs)), "allow", "{tier:?}");
        }
    }

    // ── 规划模式下的命令 ──────────────────────────────

    fn planned(cmd: &str, ctx: &PermissionContext) -> PermissionResult {
        in_planning(cmd, decide(cmd, ctx, &RuleSet::default()))
    }

    /// 规划不许用命令改项目里的文件 —— 哪一档、开不开沙箱都一样。
    #[test]
    fn 规划中按字面改项目文件的命令被拒() {
        for tier in [
            PermissionMode::Default,
            PermissionMode::BypassPermissions,
            PermissionMode::Unattended,
        ] {
            for sandboxed in [false, true] {
                let mut ctx = crate::testing::planning_with(tier);
                ctx.sandboxed = sandboxed;
                for cmd in [
                    "echo x > src/a.rs",
                    "cat > src/a.rs <<'EOF'\nfn main() {}\nEOF",
                    "sed -i 's/a/b/' src/a.rs",
                    "rm -rf build",
                    "cp /tmp/gen.rs src/gen.rs",
                    "mv src/a.rs /tmp/a.rs",
                ] {
                    match planned(cmd, &ctx) {
                        PermissionResult::Deny { message, reason } => {
                            assert!(message.contains("规划模式"), "{message}");
                            assert!(message.contains("临时目录"), "得告诉它该写到哪：{message}");
                            assert_eq!(
                                reason,
                                DecisionReason::Mode {
                                    mode: PermissionMode::Plan
                                }
                            );
                        }
                        other => panic!("{tier:?} sandboxed={sandboxed}：`{cmd}` 该拒，得到 {other:?}"),
                    }
                }
            }
        }
    }

    /// 规划要能跑构建和测试、要能写一次性脚本 —— 这些不拒，交给权限档。
    #[test]
    fn 规划中构建测试和临时脚本交给权限档() {
        let mut boxed = crate::testing::planning_with(PermissionMode::BypassPermissions);
        boxed.sandboxed = true;
        let bare = crate::testing::planning_with(PermissionMode::Default);

        // 没人表态的命令：改成例行询问。留着 Passthrough 的话决策链会把它
        // 当成"规划中没人替它说话的写操作"直接拒掉，`cargo check` 都跑不了。
        for cmd in ["cargo check", "npm test", "python3 /tmp/probe.py"] {
            match planned(cmd, &bare) {
                PermissionResult::Ask { reason, .. } => {
                    assert!(reason.yields_to_bypass(), "{cmd}：例行询问，{reason:?}");
                }
                other => panic!("`{cmd}` 该交给权限档去问，得到 {other:?}"),
            }
            // 「自动」+ 沙箱：命令本来就在沙箱里直接跑，规划不改这一点。
            assert_eq!(behavior(&planned(cmd, &boxed)), "allow", "{cmd}");
        }
        // 写进临时目录的不拦。
        assert_eq!(
            behavior(&planned("cargo test > /tmp/out.txt 2>&1", &boxed)),
            "ask",
            "重定向照常是看不懂的那一档，由权限档压过"
        );
        // 只读的照旧。
        assert_eq!(behavior(&planned("git status", &bare)), "allow");
    }

    /// 规则已经表过态的，规划不改：禁止的照样禁止，用户写了 allow 规则的
    /// 照样放行（和决策链对别的工具的处理一致）。
    #[test]
    fn 规划不改规则的结论() {
        let ctx = crate::testing::planning_with(PermissionMode::Default);
        let allow = rules(vec![("rm *", RuleDecision::Allow)]);
        assert_eq!(
            behavior(&in_planning("rm -rf build", decide("rm -rf build", &ctx, &allow))),
            "allow"
        );
        let deny = rules(vec![("cargo *", RuleDecision::Deny)]);
        assert_eq!(
            behavior(&in_planning("cargo check", decide("cargo check", &ctx, &deny))),
            "deny"
        );
    }

    /// 安全发现在规划里照样是安全发现：不被改写成例行询问。
    #[test]
    fn 规划不稀释安全发现() {
        let ctx = crate::testing::planning_with(PermissionMode::BypassPermissions);
        match planned("eval \"$CMD\"", &ctx) {
            PermissionResult::Ask { reason, .. } => assert!(!reason.yields_to_bypass(), "{reason:?}"),
            other => panic!("{other:?}"),
        }
    }

    /// allow 规则压不过安全检查 —— 和决策链第 4 步一个道理。
    #[test]
    fn allow_规则压不过参数里的敏感目标() {
        let rs = rules(vec![("cp *", RuleDecision::Allow)]);
        assert_eq!(verdict("cp evil .git/hooks/pre-commit", &rs), "ask");
        assert_eq!(verdict("cp a.rs b.rs", &rs), "allow", "普通拷贝照常放行");
    }

    /// 只读命令读敏感文件不该被 `write_targets::scan` 拦成 Ask。
    ///
    /// scan 曾经硬编码 `read_only=false`,`cat .git/config` 这种读操作被拦成
    /// 一个对 bypass 免疫、又不给「总是允许」建议的 Ask —— 而同一个读走
    /// Write 工具是放行的。只读命令必须走到下面的 is_read_only 分支放行。
    #[test]
    fn 只读命令读敏感文件不被拦() {
        let rs = RuleSet::default();
        for cmd in [
            "cat .git/config",
            "cat /home/u/.zshrc",
            "grep foo .git/config",
        ] {
            assert_eq!(verdict(cmd, &rs), "allow", "{cmd}");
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

    #[test]
    fn deny_规则压过只读判定() {
        // 只读不等于用户想让它跑
        let rs = rules(vec![("ls *", RuleDecision::Deny)]);
        assert_eq!(verdict("ls -la", &rs), "deny");
    }
}
