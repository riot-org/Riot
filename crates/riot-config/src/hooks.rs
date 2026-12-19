//! Hooks：在 agent 生命周期的固定检查点跑用户配置的脚本。
//!
//! # 配置
//!
//! ```text
//! <配置目录>/riot/hooks.json      全局，所有项目生效
//! <项目根>/.riot/hooks.json       项目级，两层拼接（都跑，不覆盖）
//! <插件根>/hooks/hooks.json       插件带的，同样拼接；命令里的 ${PLUGIN_ROOT}
//!                                 展开成插件根，子进程环境多 PLUGIN_ROOT / PLUGIN_DATA
//! ```
//!
//! 结构与 Claude Code 的 settings.hooks 段同构，方便直接拷贝：
//!
//! ```json
//! {
//!   "PreToolUse": [
//!     { "matcher": "Bash|Write", "hooks": [ { "type": "command", "command": "./check.sh", "timeout": 30 } ] }
//!   ],
//!   "PostToolUse": [...], "Stop": [...], "UserPromptSubmit": [...],
//!   "SessionStart": [ { "matcher": "startup", "hooks": [ ... ] } ],
//!   "SessionEnd": [ { "matcher": "delete", "hooks": [ ... ] } ]
//! }
//! ```
//!
//! 顶层可以直接是事件表，也可以整个包在 `{"hooks": {...}}` 里（CC 用户
//! 把 settings.json 的段落原样拷过来就能用）。
//!
//! 这里只管**配置**：文件在哪、长什么样、设置页怎么列。按检查点执行
//! hooks 的引擎在内核（`riot_kernel::hooks`）。宿主的设置页和信任提示
//! 直接读这里，不用链接内核。
//!
//! 豁免理由：宿主层，读的是用户自己的配置文件。

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use riot_protocol::text::UiError;
use riot_protocol::ui_error;
use serde::Deserialize;

/// 单个 hook 的默认超时。CC 给 10 分钟 —— 桌面应用里一个卡死的检查
/// 脚本挂十分钟等于应用坏了，这里收紧到一分钟。
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
pub const TIMEOUT_RANGE: std::ops::RangeInclusive<u64> = 1..=600;

// ────────────────────────────────────────────────────────────
// 配置
// ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Default)]
pub struct HooksFile {
    #[serde(default, rename = "PreToolUse")]
    pub pre_tool_use: Vec<MatcherGroup>,
    #[serde(default, rename = "PostToolUse")]
    pub post_tool_use: Vec<MatcherGroup>,
    #[serde(default, rename = "Stop")]
    pub stop: Vec<MatcherGroup>,
    #[serde(default, rename = "UserPromptSubmit")]
    pub user_prompt_submit: Vec<MatcherGroup>,
    #[serde(default, rename = "SessionStart")]
    pub session_start: Vec<MatcherGroup>,
    #[serde(default, rename = "SessionEnd")]
    pub session_end: Vec<MatcherGroup>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MatcherGroup {
    /// 工具名匹配：空/`*` = 全部；`A|B` = 精确列表；其它 = 正则。
    /// SessionStart 匹配的是 source（`startup` / `compact`），SessionEnd 匹配
    /// reason（`delete` / `shutdown`）。
    /// Stop / UserPromptSubmit 没有匹配对象，这个字段被忽略。
    #[serde(default)]
    pub matcher: String,
    #[serde(default)]
    pub hooks: Vec<HookDef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HookDef {
    /// 只支持 "command"。别的类型（prompt/agent/http）解析不报错，
    /// 执行时跳过 —— 拷贝过来的 CC 配置不该在这里炸。
    #[serde(default = "default_type", rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub command: String,
    /// 秒。缺省 60，夹在 1..=600。
    #[serde(default)]
    pub timeout: Option<u64>,
    /// 额外注入子进程的环境变量。不从配置里读 —— 只有插件带的 hook 有
    /// （`PLUGIN_ROOT` / `PLUGIN_DATA`，加载时由插件层填）。
    #[serde(skip)]
    pub env: Vec<(String, String)>,
    /// 带来它的插件 id。给设置页标来源。
    #[serde(skip)]
    pub plugin: Option<String>,
}

fn default_type() -> String {
    "command".into()
}

/// 配置文件解析问题（给设置页/日志）。
pub struct Problem {
    pub path: PathBuf,
    /// 设置页要显示的原因（词典键 + 解析器原话）。
    pub reason: UiError,
}

/// 设置页看的一条 hook。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookInfo {
    /// `PreToolUse` / `PostToolUse` / `Stop` / `UserPromptSubmit` /
    /// `SessionStart` / `SessionEnd`。
    pub event: String,
    /// 空 = 匹配全部工具（或该事件没有匹配对象）。
    pub matcher: String,
    pub command: String,
    pub timeout_secs: u64,
    /// `global` / `project` / `plugin`。
    pub source: String,
    /// `source == "plugin"` 时是插件 id。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// 配置文件级的问题（这条不是 hook，是一条错误提示）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<UiError>,
    /// 项目级 hook，但项目没被信任 —— 列出来，但不会运行（见 [`crate::trust`]）。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub untrusted: bool,
}

/// 设置页的 hooks 清单：各层配置里配了什么，加上解析失败的文件。
pub fn list(project_root: Option<&Path>, plugins: &[crate::plugins::Loaded]) -> Vec<HookInfo> {
    let mut problems = Vec::new();
    let mut out = Vec::new();
    let project_untrusted = project_root.is_some_and(|r| !crate::trust::is_trusted(r));
    let mut take = |f: HooksFile, source: &str, plugin: Option<&str>| {
        for (event, groups) in [
            ("PreToolUse", f.pre_tool_use),
            ("PostToolUse", f.post_tool_use),
            ("Stop", f.stop),
            ("UserPromptSubmit", f.user_prompt_submit),
            ("SessionStart", f.session_start),
            ("SessionEnd", f.session_end),
        ] {
            for g in groups {
                for h in g.hooks {
                    out.push(HookInfo {
                        event: event.to_owned(),
                        matcher: g.matcher.clone(),
                        command: h.command,
                        timeout_secs: h
                            .timeout
                            .unwrap_or(DEFAULT_TIMEOUT_SECS)
                            .clamp(*TIMEOUT_RANGE.start(), *TIMEOUT_RANGE.end()),
                        source: source.to_owned(),
                        plugin: plugin.map(str::to_owned),
                        error: None,
                        untrusted: source == "project" && project_untrusted,
                    });
                }
            }
        }
    };
    take(load_file(&global_path(), &mut problems), "global", None);
    if let Some(root) = project_root {
        take(
            load_file(&project_path(root), &mut problems),
            "project",
            None,
        );
    }
    for p in plugins {
        take(plugin_hooks(p, &mut problems), "plugin", Some(&p.id));
    }
    out.extend(problems.into_iter().map(|p| HookInfo {
        event: String::new(),
        matcher: String::new(),
        command: p.path.display().to_string(),
        timeout_secs: 0,
        source: "global".into(),
        plugin: None,
        error: Some(p.reason),
        untrusted: false,
    }));
    out
}

/// 一个插件的全部 hooks（几份来源拼起来），命令里的占位符已展开，每条
/// 都带上子进程要的 `PLUGIN_ROOT` / `PLUGIN_DATA`。
pub fn plugin_hooks(p: &crate::plugins::Loaded, problems: &mut Vec<Problem>) -> HooksFile {
    let mut merged = HooksFile::default();
    for src in &p.hooks {
        let mut f = parse_value(src.value.clone(), &src.path, problems);
        let env = p.vars.env();
        for group in f
            .pre_tool_use
            .iter_mut()
            .chain(f.post_tool_use.iter_mut())
            .chain(f.stop.iter_mut())
            .chain(f.user_prompt_submit.iter_mut())
            .chain(f.session_start.iter_mut())
            .chain(f.session_end.iter_mut())
        {
            for h in &mut group.hooks {
                h.command = p.vars.expand(&h.command);
                h.env = env.clone();
                h.plugin = Some(p.id.clone());
            }
        }
        merged = merge(merged, f);
    }
    merged
}

/// 全局 hooks.json 的路径。
pub fn global_path() -> PathBuf {
    crate::config::config_path()
        .parent()
        .unwrap_or(Path::new("."))
        .join("hooks.json")
}

/// 一份 hooks.json 里配了几条 hook（信任提示里报数用）。坏文件算 0。
pub fn count_in_file(path: &Path) -> usize {
    let mut problems = Vec::new();
    let f = load_file(path, &mut problems);
    [
        &f.pre_tool_use,
        &f.post_tool_use,
        &f.stop,
        &f.user_prompt_submit,
        &f.session_start,
        &f.session_end,
    ]
    .iter()
    .flat_map(|groups| groups.iter())
    .map(|g| g.hooks.len())
    .sum()
}

/// 项目级 hooks.json 的路径。
pub fn project_path(root: &Path) -> PathBuf {
    root.join(".riot").join("hooks.json")
}

pub fn load_file(path: &Path, problems: &mut Vec<Problem>) -> HooksFile {
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HooksFile::default(),
        Err(e) => {
            problems.push(Problem {
                path: path.to_path_buf(),
                reason: ui_error!("kernel.config.unreadable"; e),
            });
            return HooksFile::default();
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            problems.push(Problem {
                path: path.to_path_buf(),
                reason: ui_error!("kernel.config.badJson"; e),
            });
            return HooksFile::default();
        }
    };
    parse_value(value, path, problems)
}

/// 把一份 JSON 解析成事件表。顶层允许 `{"hooks": {...}}`（CC settings.json
/// 原样拷贝）或直接事件表。形状不对记问题、返回空表。
pub fn parse_value(value: serde_json::Value, path: &Path, problems: &mut Vec<Problem>) -> HooksFile {
    let table = match value.get("hooks") {
        Some(inner) => inner.clone(),
        None => value,
    };
    match serde_json::from_value(table) {
        Ok(f) => f,
        Err(e) => {
            problems.push(Problem {
                path: path.to_path_buf(),
                reason: ui_error!("kernel.hook.badShape"; e),
            });
            HooksFile::default()
        }
    }
}

pub fn merge(mut a: HooksFile, b: HooksFile) -> HooksFile {
    a.pre_tool_use.extend(b.pre_tool_use);
    a.post_tool_use.extend(b.post_tool_use);
    a.stop.extend(b.stop);
    a.user_prompt_submit.extend(b.user_prompt_submit);
    a.session_start.extend(b.session_start);
    a.session_end.extend(b.session_end);
    a
}

