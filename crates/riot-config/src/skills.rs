//! Skill 的发现与解析。
//!
//! # 四层来源
//!
//! ```text
//! <项目根>/.riot/skills/<名字>/SKILL.md      项目技能，只在该项目的会话里
//! <配置目录>/skills/<名字>/SKILL.md          全局技能，用户自己写的
//! <插件根>/skills/<名字>/SKILL.md            插件带的，名字前缀 `<插件>:`
//! （编进二进制）                              内置技能，随应用分发
//! ```
//!
//! 同名时**越具体的赢**：项目 > 全局 > 插件 > 内置（和 git 的 local > global
//! 同一直觉）。内置的排最后是刻意的 —— 用户想改内置技能的做法时，写一个
//! 同名的就能盖掉，不需要去找应用包里的文件，也不用等版本更新。
//!
//! 插件的技能带 `<插件>:` 前缀（和 Claude Code 一致），所以它们实际上不会
//! 和用户自己写的撞名 —— 两个插件都带 `review` 是常态，不加前缀的话后装的
//! 静默消失。用户要盖掉插件的技能，写一个带同样前缀名字的即可。
//!
//! # 内置技能为什么编进二进制
//!
//! `[约束]` 内置技能走 `include_str!`，**不走文件系统**。
//!
//! 理由和 Grep 用 ripgrep 的库而不是它的二进制是同一条：桌面应用不能假设
//! 运行时的文件布局。打包后的资源目录、开发时的 target 目录、用户手动挪过
//! 位置的 `.app`，三种情况路径都不一样，而任何一种解析失败的表现都是
//! 「内置技能莫名其妙消失了」—— 那种问题在用户机器上没法复现。
//!
//! 代价是加一个内置技能要改一行 Rust（见 [`BUILTIN_SKILLS`]）。换来的是
//! 「能装上就一定在」。
//!
//! # SKILL.md 格式
//!
//! ```text
//! ---
//! name: 发布流程
//! description: 发布新版本时用。跑测试、打 tag、更新 changelog。
//! ---
//! 正文（Markdown）。可用 $ARGUMENTS 和 ${SKILL_DIR} 占位符。
//! ```
//!
//! frontmatter 认 `key: value` 单行标量和 `>-` / `|` 块标量（Cursor、Claude
//! Code 的技能把 description 写成多行就是后者），列表和嵌套不认；解析在
//! [`crate::frontmatter`]。`description` 必填 —— 它是模型决定"要不要加载"
//! 的唯一依据，没有它的技能等于不存在；缺了不静默跳过，作为"有问题的技能"
//! 报给设置页，用户看得见原因。
//!
//! # 为什么每轮扫描而不是缓存
//!
//! 技能是用户随手编辑的 Markdown。缓存的失效时机（文件监听？手动刷新？）
//! 比扫描本身贵得多 —— 目录里就几个小文件，扫一遍是微秒级的事。
//!
//! 豁免理由：宿主层，读的是用户自己的技能目录。

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use riot_protocol::text::UiError;
use riot_protocol::ui_error;
use riot_protocol::tool::SkillCard;
use serde::Serialize;

/// 单个技能正文的上限。超过的基本是往目录里塞错了东西（数据文件该放
/// 技能目录里让模型按需 Read，不该整个贴进 SKILL.md）。
const MAX_BODY_CHARS: usize = 64 * 1024;

/// 随应用分发的技能。源文件在 `crates/riot-kernel/builtin/skills/<名字>/SKILL.md`。
///
/// 加一个：放好文件，然后在这里加一行。见模块文档「为什么编进二进制」。
///
/// `[约束]` 只放**在任何项目里都成立**的东西。这个清单会跟着应用装到每台
/// 机器上，往里塞 Riot 自己仓库的规矩（怎么跑 `cargo clippy -p riot-tools`、
/// `Tool` trait 怎么实现）等于给所有用户的所有项目发一份用不上的说明书。
/// 那类东西属于 Riot 仓库的 `.riot/skills/`。
const BUILTIN_SKILLS: &[(&str, &str)] = &[
    ("init", include_str!("../builtin/skills/init/SKILL.md")),
    (
        "extend-riot",
        include_str!("../builtin/skills/extend-riot/SKILL.md"),
    ),
    // 正文后半截和每个应用目录里的 AGENTS.md 是同一份（见 [`app_guide`]）。
    (
        APP_SKILL,
        concat!(
            include_str!("../builtin/skills/riot-app/SKILL.md"),
            "\n",
            include_str!("../builtin/app-guide.md")
        ),
    ),
    (
        "add-mcp",
        include_str!("../builtin/skills/add-mcp/SKILL.md"),
    ),
    ("commit", include_str!("../builtin/skills/commit/SKILL.md")),
    // 名字和 Claude Code 对齐（`/code-review`），从那边过来的用户不用重新记。
    (
        "code-review",
        include_str!("../builtin/skills/code-review/SKILL.md"),
    ),
    ("verify", include_str!("../builtin/skills/verify/SKILL.md")),
    ("debug", include_str!("../builtin/skills/debug/SKILL.md")),
    ("retro", include_str!("../builtin/skills/retro/SKILL.md")),
    (
        "create-plugin",
        include_str!("../builtin/skills/create-plugin/SKILL.md"),
    ),
    // GitHub 闭环：开 PR、修 CI、处理审查评论。都靠 gh CLI，经 Bash 走
    // 正常的权限确认 —— 不另开一条直连 GitHub API 的通道。
    ("pr", include_str!("../builtin/skills/pr/SKILL.md")),
    ("fix-ci", include_str!("../builtin/skills/fix-ci/SKILL.md")),
    (
        "address-comments",
        include_str!("../builtin/skills/address-comments/SKILL.md"),
    ),
];

/// 讲怎么写 Riot 应用的内置技能。
const APP_SKILL: &str = "riot-app";

/// Riot 应用的约定（目录、清单、权限、服务端、界面接口），给模型看的。
///
/// 两处用同一份：宿主写进每个应用的 `AGENTS.md`，内置技能 `riot-app` 接在自己
/// 的正文后面。只有前者的话，用户在普通对话里说「写个 Riot 应用」时应用目录
/// 还不存在，模型没有任何地方能读到这些 —— 真出过，它是靠翻本机恰好有的
/// Riot 源码做出来的。
pub fn app_guide(data_dir: &str) -> String {
    include_str!("../builtin/app-guide.md").replace("<DATA_DIR>", data_dir)
}

/// 发现结果：能用的进工具，有问题的报给设置页。
#[derive(Default)]
pub struct Discovered {
    /// 全部可用技能。**包含**只给用户的那些 —— 它们要出现在 `/` 菜单里。
    pub cards: Vec<SkillCard>,
    pub problems: Vec<Problem>,
    /// frontmatter 写了 `disable-model-invocation: true` 的技能名。
    ///
    /// 这些只出现在 `/` 菜单里，不进 Skill 工具的清单。用途是"我想有个
    /// 快捷入口，但不希望模型自己去调它" —— 比如一个会改动很多文件的流程。
    pub slash_only: std::collections::HashSet<String>,
    /// 最终生效的这一份是内置技能（不是用户写的）。
    ///
    /// 记「最终生效的」而不是「存在同名内置」：用户写了同名的就以他为准，
    /// 这时这个名字不该再被标成内置 —— 设置页要显示的是**实际在用的那份**
    /// 来自哪里。
    pub builtin: std::collections::HashSet<String>,
    /// 技能名 → 带来它的插件 id。只有最终生效的那份是插件带的才记。
    pub plugin_of: std::collections::HashMap<String, String>,
}

impl Discovered {
    /// 模型能主动调的那些。
    ///
    /// `[约束]` Skill 工具只该拿到这一份。拿全量的话 `disable-model-invocation`
    /// 就成了一个骗人的开关 —— 它写在 frontmatter 里，用户会以为生效了。
    pub fn model_cards(&self) -> Vec<SkillCard> {
        self.cards
            .iter()
            .filter(|c| !self.slash_only.contains(&c.name))
            .cloned()
            .collect()
    }
}

#[derive(Clone)]
pub struct Problem {
    pub path: PathBuf,
    /// 设置页要显示的原因（词典键 + 细节）。
    pub reason: UiError,
}

/// 给设置页看的技能清单条目。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// SKILL.md 的完整路径。内置技能没有路径（编进了二进制），给空串。
    pub path: String,
    /// `builtin` / `plugin` / `global` / `project`。
    pub source: String,
    /// `source == "plugin"` 时是插件 id。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// 描述里模型看不到的那段（超出清单上限被截掉的）。触发词落在这里，模型就
    /// 想不起用它，而设置页显示的是全文、看不出问题 —— 所以要单独说。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<String>,
    /// 解析失败的原因（词典键 + 细节）。None = 这个技能可用。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<UiError>,
}

/// 全局技能目录（`<配置目录>/riot/skills`）。
pub fn global_dir() -> PathBuf {
    crate::config::config_path()
        .parent()
        .unwrap_or(Path::new("."))
        .join("skills")
}

/// 项目技能目录。
pub fn project_dir(root: &Path) -> PathBuf {
    root.join(".riot").join("skills")
}

/// 扫描一个项目的可用技能：项目级 > 全局 > 插件 > 内置（同名先到先得）。
///
/// `plugins` 是本轮生效的插件（宿主给的清单，已按 id 排序）。直接扫插件
/// 目录而不是安装时把技能拷贝（或软链）到全局目录：拷贝要在卸载时记得清，
/// 软链在 Windows 上还要开开发者模式，而两者都会让"插件里有什么技能"和
/// "全局目录里有什么"漂移。就地扫的话，装上即出现、卸掉即消失。
pub fn discover(project_root: &Path, plugins: &[crate::plugins::Loaded]) -> Discovered {
    // 项目技能要项目被信任才加载（见 crate::trust）。不信任时指向一个不
    // 存在的目录，其余（全局、插件、内置）照常。
    let project = project_dir(project_root);
    let project = if project.is_dir() && !crate::trust::allow_project_config(project_root, "skills") {
        PathBuf::from("/nonexistent-untrusted-project-skills")
    } else {
        project
    };
    discover_in(&project, &global_dir(), plugins)
}

/// 没有活跃项目时（设置页）也要能列：全局 + 插件 + 内置。
///
/// 内置技能不依赖项目，少了它们设置页会显示"还没有技能"，而它们明明装着。
pub fn discover_opt(project_root: Option<&Path>, plugins: &[crate::plugins::Loaded]) -> Discovered {
    match project_root {
        Some(root) => discover(root, plugins),
        None => discover_in(Path::new("/nonexistent-no-project"), &global_dir(), plugins),
    }
}

fn discover_in(project: &Path, global: &Path, plugins: &[crate::plugins::Loaded]) -> Discovered {
    let mut out = discover_dirs(project, global);
    for p in plugins {
        for dir in &p.skill_dirs {
            scan_skill_dir(dir, Some(&p.id), &mut out);
        }
    }
    // 内置**最后**扫：同名先到先得，所以用户写的那份赢。
    scan_builtin(&mut out);
    out
}

/// 只扫两个目录，不含内置。
///
/// 单独留一个入口是给测试用的：目录扫描的规则（同名优先级、顺序稳定、
/// 解析失败进 problems）和内置那一层无关，混在一起测的话每加一个内置技能
/// 都要去改一堆断言里的数字。
fn discover_dirs(project: &Path, global: &Path) -> Discovered {
    let mut out = Discovered::default();
    scan_dir(project, &mut out);
    scan_dir(global, &mut out);
    out
}

fn scan_dir(dir: &Path, out: &mut Discovered) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return; // 目录不存在 = 没有技能，不是错误
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    // 排序让清单顺序稳定 —— 工具 prompt 进缓存前缀，read_dir 的随机顺序
    // 会让同一份技能集在两轮之间打碎 prompt cache。
    entries.sort();

    for entry in entries {
        scan_skill_dir(&entry, None, out);
    }
}

/// 读一个技能目录（含 `SKILL.md` 的那一层）。`plugin` 有值时名字加
/// `<插件>:` 前缀，并记下归属。
fn scan_skill_dir(entry: &Path, plugin: Option<&str>, out: &mut Discovered) {
    let skill_md = entry.join("SKILL.md");
    if !skill_md.is_file() {
        return;
    }
    let raw = match std::fs::read_to_string(&skill_md) {
        Ok(r) => r,
        Err(e) => {
            out.problems.push(Problem {
                path: skill_md,
                reason: ui_error!("kernel.config.unreadable"; e),
            });
            return;
        }
    };
    let fallback_name = entry
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unnamed")
        .to_owned();
    match parse_skill(&raw, &fallback_name, entry) {
        Ok((mut card, slash_only)) => {
            if let Some(p) = plugin {
                card.name = format!("{p}:{}", card.name);
            }
            // 同名先到先得：项目目录先扫，所以项目级赢。
            if out.cards.iter().any(|c| c.name == card.name) {
                tracing::debug!(name = %card.name, "同名技能已存在（项目级优先），跳过");
            } else {
                if slash_only {
                    out.slash_only.insert(card.name.clone());
                }
                if let Some(p) = plugin {
                    out.plugin_of.insert(card.name.clone(), p.to_owned());
                }
                out.cards.push(card);
            }
        }
        Err(reason) => out.problems.push(Problem {
            path: skill_md,
            reason,
        }),
    }
}

/// 扫内置技能（编进二进制的那些）。
///
/// 解析失败进 `problems` 而不是 panic：一个写坏的内置技能不该让应用起不来。
/// 真正防它的是 `内置技能都能解析` 那个用例 —— 在 CI 里拦住，不在用户机器上。
fn scan_builtin(out: &mut Discovered) {
    for (name, raw) in BUILTIN_SKILLS {
        // 内置技能没有目录：它不在文件系统上，也就不可能有同目录的数据文件。
        // 因此 `${SKILL_DIR}` 对它没有意义（有用例守着这一点）。
        match parse_skill(raw, name, Path::new("")) {
            Ok((mut card, slash_only)) => {
                if *name == APP_SKILL {
                    card.body = fill_config_dir(&card.body, &global_dir());
                }
                if out.cards.iter().any(|c| c.name == card.name) {
                    tracing::debug!(name = %card.name, "用户写了同名技能，内置的那份让位");
                } else {
                    if slash_only {
                        out.slash_only.insert(card.name.clone());
                    }
                    out.builtin.insert(card.name.clone());
                    out.cards.push(card);
                }
            }
            Err(reason) => out.problems.push(Problem {
                path: PathBuf::from(format!("<builtin {name}>")),
                reason,
            }),
        }
    }
}

/// 把 `<配置目录>` 换成这台机器上的真实路径。
///
/// `[取舍]` 只对 [`APP_SKILL`] 做。那个技能要模型往配置目录里**写**东西，只给
/// 推断规则（设没设 XDG、各平台在哪）时实测会猜错：机器上两处都有 `riot/`，它
/// 挑了看着更像的那个。别的技能里 `<配置目录>` 是在讲布局，留着占位更清楚。
fn fill_config_dir(body: &str, skills_dir: &Path) -> String {
    let dir = skills_dir.parent().unwrap_or(Path::new("."));
    body.replace("<配置目录>", &dir.display().to_string())
}

/// 解析一个 SKILL.md。返回 `(卡片, 是否只给用户调)`。
fn parse_skill(raw: &str, fallback_name: &str, dir: &Path) -> Result<(SkillCard, bool), UiError> {
    use crate::frontmatter::Split;
    let (front, body) = match crate::frontmatter::split(raw) {
        Split::Some { front, body } => (front, body),
        Split::None => return Err(ui_error!("kernel.skill.noFrontmatter")),
        Split::Unterminated => return Err(ui_error!("kernel.skill.unterminatedFrontmatter")),
    };

    let mut name = None;
    let mut description = None;
    let mut slash_only = false;
    for (key, value) in crate::frontmatter::fields(front) {
        match key.as_str() {
            "name" => name = Some(value),
            "description" => description = Some(value),
            // 只给用户 `/` 调，不进 Skill 工具。
            "disable-model-invocation" => slash_only = value.eq_ignore_ascii_case("true"),
            _ => {} // allowed-tools / model 等字段先不支持，忽略而不是报错
        }
    }

    let description = description
        .filter(|d| !d.is_empty())
        .ok_or_else(|| ui_error!("kernel.skill.noDescription"))?;
    let name = name
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| fallback_name.to_owned());

    let mut body = body.trim_start_matches('\n').to_owned();
    if body.chars().count() > MAX_BODY_CHARS {
        body = body.chars().take(MAX_BODY_CHARS).collect();
        body.push_str("\n\n[正文超长已截断。数据文件应该放在技能目录里让模型按需读取，而不是全部写进 SKILL.md]");
    }
    if body.trim().is_empty() {
        return Err(ui_error!("kernel.skill.emptyBody"));
    }

    Ok((
        SkillCard {
            name,
            description,
            dir: dir.to_path_buf(),
            body,
        },
        slash_only,
    ))
}

/// 描述超出清单上限的那段，没超是 None。
fn cut_part(description: &str) -> Option<String> {
    let rest: String = description.chars().skip(riot_protocol::tool::SKILL_DESC_MAX).collect();
    (!rest.trim().is_empty()).then_some(rest)
}

/// 设置页的技能清单：可用的和有问题的都列出来。
pub fn list(project_root: Option<&Path>, plugins: &[crate::plugins::Loaded]) -> Vec<SkillInfo> {
    let global = global_dir();
    let d = discover_opt(project_root, plugins);
    // 问题条目按路径归属插件：解析失败的 SKILL.md 没进 cards，只能按目录判。
    let plugin_by_path = |path: &Path| -> Option<String> {
        plugins
            .iter()
            .find(|p| path.starts_with(&p.root))
            .map(|p| p.id.clone())
    };

    let mut out: Vec<SkillInfo> = d
        .cards
        .iter()
        .map(|c| {
            // 内置的先判：它的 dir 是空路径，落到下面的前缀判断会被误认成
            // "project"（空路径不以全局目录开头）。
            let builtin = d.builtin.contains(&c.name);
            let plugin = d.plugin_of.get(&c.name).cloned();
            let source = if builtin {
                "builtin"
            } else if plugin.is_some() {
                "plugin"
            } else if c.dir.starts_with(&global) {
                "global"
            } else {
                "project"
            };
            SkillInfo {
                name: c.name.clone(),
                description: c.description.clone(),
                // 内置技能不在文件系统上，没有路径可给。
                path: if builtin {
                    String::new()
                } else {
                    c.dir.join("SKILL.md").display().to_string()
                },
                source: source.into(),
                plugin,
                // 只给用户 `/` 调的不进清单，描述多长都不影响。
                cut: if d.slash_only.contains(&c.name) {
                    None
                } else {
                    cut_part(&c.description)
                },
                error: None,
            }
        })
        .collect();
    out.extend(d.problems.iter().cloned().map(|p| {
        let plugin = plugin_by_path(&p.path);
        SkillInfo {
            name: p
                .path
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("?")
                .to_owned(),
            description: String::new(),
            source: if plugin.is_some() {
                "plugin"
            } else if p.path.starts_with(&global) {
                "global"
            } else {
                "project"
            }
            .into(),
            plugin,
            path: p.path.display().to_string(),
            cut: None,
            error: Some(p.reason),
        }
    }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(base: &Path, name: &str, content: &str) {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).expect("建技能目录");
        std::fs::write(dir.join("SKILL.md"), content).expect("写 SKILL.md");
    }

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().expect("临时目录");
        let project = t.path().join("proj/.riot/skills");
        let global = t.path().join("global/skills");
        std::fs::create_dir_all(&project).expect("建目录");
        std::fs::create_dir_all(&global).expect("建目录");
        (t, project, global)
    }

    /// 插件带的技能加 `<插件>:` 前缀，并记下归属。
    ///
    /// 两个插件都带 `review` 是常态。不加前缀的话后装的静默消失，而设置页
    /// 两条都列着 —— 用户看到的是"装了但不生效"。
    #[test]
    fn 插件技能带前缀并记归属() {
        let (_t, project, global) = dirs();
        let t2 = tempfile::tempdir().expect("插件目录");
        let mk = |name: &str| {
            let root = t2.path().join(name);
            std::fs::create_dir_all(&root).expect("建根");
            std::fs::write(
                root.join("plugin.json"),
                format!(
                    r#"{{ "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json", "name": "{name}" }}"#
                ),
            )
            .expect("写清单");
            write_skill(
                &root.join("skills"),
                "review",
                &format!("---\nname: review\ndescription: {name} 的审查\n---\n正文\n"),
            );
            crate::plugins::load(&root, &t2.path().join("data")).expect("能读")
        };
        let a = mk("aaa");
        let b = mk("bbb");

        let d = discover_in(&project, &global, &[a, b]);
        let names: Vec<&str> = d
            .cards
            .iter()
            .map(|c| c.name.as_str())
            // 只看带前缀的：插件技能各带前缀，和内置的、别的同名的区分开。
            .filter(|n| n.ends_with(":review"))
            .collect();
        assert_eq!(
            names,
            vec!["aaa:review", "bbb:review"],
            "两个都在，各带前缀"
        );
        assert_eq!(
            d.plugin_of.get("aaa:review").map(String::as_str),
            Some("aaa")
        );

        let listed = list(None, &[]);
        assert!(
            listed.iter().all(|s| s.source != "plugin"),
            "没传插件就没有插件技能"
        );
    }

    #[test]
    fn 解析_frontmatter_和正文() {
        let (_t, project, global) = dirs();
        write_skill(
            &global,
            "release",
            "---\nname: 发布\ndescription: \"发布新版本时用\"\n---\n第一步：跑测试。\n",
        );

        let d = discover_dirs(&project, &global);
        assert!(
            d.problems.is_empty(),
            "{:?}",
            d.problems.first().map(|p| &p.reason)
        );
        assert_eq!(d.cards.len(), 1);
        assert_eq!(d.cards[0].name, "发布");
        assert_eq!(d.cards[0].description, "发布新版本时用", "引号要剥掉");
        assert!(d.cards[0].body.contains("第一步"));
    }

    #[test]
    fn 缺_description_报问题而不是静默消失() {
        // 静默跳过的话，用户写了技能却看不到它，也不知道为什么 ——
        // 设置页要能显示原因。
        let (_t, project, global) = dirs();
        write_skill(&global, "bad", "---\nname: x\n---\n正文\n");

        let d = discover_dirs(&project, &global);
        assert!(d.cards.is_empty());
        assert_eq!(d.problems.len(), 1);
        assert_eq!(
            d.problems[0].reason.key(),
            "kernel.skill.noDescription",
            "{}",
            d.problems[0].reason
        );
    }

    /// Cursor / Claude Code 生态的 SKILL.md 把 description 写成 `>-` 加缩进
    /// 多行。老解析读出来的是字面的 `>-`：非空、过校验、静默进模型清单 ——
    /// 用户从别处拷一个技能目录过来，清单里就多一行 `- foo: >-`。
    #[test]
    fn 多行_description_按块标量解析() {
        let (_t, project, global) = dirs();
        write_skill(
            &global,
            "code-changes",
            "---\n\
             name: code-changes\n\
             description: >-\n\
             \x20 When the user asks for a new code project or app, a feature, a bug fix, a\n\
             \x20 refactor; also for anything involving the `origin` CLI.\n\
             ---\n\
             # Code changes\n\
             正文\n",
        );

        let d = discover_dirs(&project, &global);
        assert!(
            d.problems.is_empty(),
            "{:?}",
            d.problems.first().map(|p| &p.reason)
        );
        assert_eq!(d.cards.len(), 1);
        assert_eq!(
            d.cards[0].description,
            "When the user asks for a new code project or app, a feature, a bug fix, a \
             refactor; also for anything involving the `origin` CLI.",
            "折叠成一段，不能是字面的 `>-`"
        );
        assert!(
            d.cards[0].body.starts_with("# Code changes"),
            "正文不受影响"
        );
    }

    #[test]
    fn 名字缺省用目录名() {
        let (_t, project, global) = dirs();
        write_skill(&global, "deploy", "---\ndescription: d\n---\n正文\n");
        let d = discover_dirs(&project, &global);
        assert_eq!(d.cards[0].name, "deploy");
    }

    #[test]
    fn 项目级覆盖同名全局技能() {
        // 项目里的约定比全局偏好更具体。反过来的话，用户在项目里
        // 定制的流程会被全局那份悄悄顶掉。
        let (_t, project, global) = dirs();
        write_skill(
            &global,
            "release",
            "---\nname: 发布\ndescription: 全局\n---\n全局做法\n",
        );
        write_skill(
            &project,
            "release",
            "---\nname: 发布\ndescription: 项目\n---\n项目做法\n",
        );

        let d = discover_dirs(&project, &global);
        assert_eq!(d.cards.len(), 1);
        assert_eq!(d.cards[0].description, "项目", "项目级必须赢");
    }

    #[test]
    fn 没有技能目录不是错误() {
        let t = tempfile::tempdir().expect("临时目录");
        let d = discover_dirs(&t.path().join("nope1"), &t.path().join("nope2"));
        assert!(d.cards.is_empty());
        assert!(d.problems.is_empty());
    }

    #[test]
    fn 没有_frontmatter_的文件报问题() {
        let (_t, project, global) = dirs();
        write_skill(&global, "plain", "就是一段普通 markdown\n");
        let d = discover_dirs(&project, &global);
        assert!(d.cards.is_empty());
        assert_eq!(
            d.problems[0].reason.key(),
            "kernel.skill.noFrontmatter",
            "{}",
            d.problems[0].reason
        );
    }

    /// 内置技能必须全部能解析。
    ///
    /// 这是 `BUILTIN_SKILLS` 存在的前提：它们编进了二进制，装到每台机器上，
    /// 而一个 frontmatter 写坏的内置技能不会让任何东西编译失败 —— 只会让那条
    /// 流程在**所有用户**那里静默地不存在。要在 CI 拦住，不能等用户发现。
    #[test]
    fn 内置技能都能解析() {
        let mut out = Discovered::default();
        scan_builtin(&mut out);

        assert!(
            out.problems.is_empty(),
            "内置技能解析失败：{:?}",
            out.problems
                .iter()
                .map(|p| (&p.path, &p.reason))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            out.cards.len(),
            BUILTIN_SKILLS.len(),
            "清单里的每一条都该出来"
        );
        assert_eq!(out.builtin.len(), BUILTIN_SKILLS.len(), "都该被标成内置");

        for c in &out.cards {
            // 清单进工具 prompt，单条描述硬顶 250 字符（见 skill.rs）。
            assert!(
                c.description.chars().count() <= riot_protocol::tool::SKILL_DESC_MAX,
                "内置技能「{}」的 description 有 {} 字，会被截断",
                c.name,
                c.description.chars().count()
            );
            assert!(
                !c.body.trim().is_empty(),
                "内置技能「{}」正文是空的",
                c.name
            );
        }

        // 刻意**不**断言正文里没有 `${SKILL_DIR}`：内置技能没有目录，但
        // 「扩展 Riot」那个正是在讲解这个占位符，文本里出现它是对的。
        // 真正要守的是"没有目录时不做替换"，那是 skill.rs 的职责，
        // 用例在 `riot-tools` 那边（搜 `没有目录的技能不替换占位符`）。
    }

    /// 普通对话里新建应用时，应用目录和它的 AGENTS.md 都还不存在，模型只有
    /// 这个技能可读：约定正文必须整份带着，不能只剩一句"去看 AGENTS.md"。
    #[test]
    fn 描述超长时给出被截掉的那段() {
        let max = riot_protocol::tool::SKILL_DESC_MAX;
        assert_eq!(cut_part(&"长".repeat(max)), None, "刚好到顶不算超");
        assert_eq!(cut_part(&format!("{}剪一下", "长".repeat(max))).as_deref(), Some("剪一下"));
    }

    #[test]
    fn 应用技能带着整份应用约定() {
        let mut out = Discovered::default();
        scan_builtin(&mut out);
        let c = out.cards.iter().find(|c| c.name == APP_SKILL).expect("有应用技能");
        assert!(c.body.contains(app_guide("<DATA_DIR>").trim()), "和 AGENTS.md 用同一份正文");
        for must in ["index.html", "riot.fetch", "`cover`", "16:9", "2 MB", "信任并打开"] {
            assert!(c.body.contains(must), "应用技能里少了 {must}");
        }
        let apps = global_dir().with_file_name("apps");
        assert!(c.body.contains(&apps.display().to_string()), "要直接给出应用目录的真实路径");
        assert!(!c.body.contains("<配置目录>"), "不能留着让模型自己推断");

        let g = app_guide("/data/app-1");
        assert!(g.contains("`/data/app-1/logs/server.log`") && !g.contains("<DATA_DIR>"), "数据目录要填成真实路径");
    }

    /// 用户写的同名技能要盖掉内置的。
    ///
    /// 这是内置技能排最后扫的全部意义：想改内置流程的做法时，写一个同名的
    /// 就行，不用去翻应用包里的文件，也不用等版本更新。
    #[test]
    fn 用户的同名技能盖掉内置的() {
        let name = BUILTIN_SKILLS[0].0;
        let (_t, project, global) = dirs();
        write_skill(
            &project,
            name,
            &format!("---\nname: {name}\ndescription: 我自己的版本\n---\n我的做法\n"),
        );

        let d = discover_in(&project, &global, &[]);
        let hit: Vec<&SkillCard> = d.cards.iter().filter(|c| c.name == name).collect();
        assert_eq!(hit.len(), 1, "不该出现两条同名");
        assert_eq!(hit[0].description, "我自己的版本", "用户的那份必须赢");
        assert!(
            !d.builtin.contains(name),
            "被盖掉之后不该再标成内置 —— 设置页要显示实际在用的那份来自哪里"
        );
    }

    /// 没有活跃项目时（设置页刚打开、还没建会话）也要列出内置技能。
    ///
    /// 少了这条，设置页会显示"还没有技能"，而它们明明装着。
    #[test]
    fn 没有项目也能列出内置技能() {
        let list = list(None, &[]);
        assert!(
            list.iter().any(|s| s.source == "builtin"),
            "没有项目时该列出内置技能，实际：{:?}",
            list.iter()
                .map(|s| (&s.name, &s.source))
                .collect::<Vec<_>>()
        );
        assert!(
            list.iter()
                .filter(|s| s.source == "builtin")
                .all(|s| s.path.is_empty()),
            "内置技能不在文件系统上，不该给出路径"
        );
    }

    /// 仓库自带的技能必须全部能解析。
    ///
    /// 它们是"机制之外的内容"—— 一个 frontmatter 写坏的 SKILL.md 不会让
    /// 任何东西编译失败，只会让那条流程**静默地不存在**，而模型照旧在没有
    /// 它的情况下干活，谁都不会注意到。
    #[test]
    fn 仓库自带的技能都能解析() {
        // CARGO_MANIFEST_DIR 是 crates/riot-kernel;仓库根在上两级。
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("crates/riot-kernel 的上两级是仓库根");
        let d = discover_dirs(&project_dir(repo), Path::new("/nonexistent-no-global"));

        assert!(
            d.problems.is_empty(),
            "自带技能解析失败：{:?}",
            d.problems
                .iter()
                .map(|p| (&p.path, &p.reason))
                .collect::<Vec<_>>()
        );
        assert!(
            !d.cards.is_empty(),
            "仓库该自带技能，一个都没扫到说明目录没跟着走"
        );
        for c in &d.cards {
            // 清单进工具 prompt，单条描述硬顶 250 字符（见 skill.rs）。
            // 超了会被截断，模型就是在残句上做"要不要加载"的判断。
            assert!(
                c.description.chars().count() <= riot_protocol::tool::SKILL_DESC_MAX,
                "技能「{}」的 description 有 {} 字，会被截断",
                c.name,
                c.description.chars().count()
            );
        }
    }

    /// `disable-model-invocation` 必须真的把技能从模型那侧摘掉。
    ///
    /// 只解析不生效是最坏的一种：用户在 frontmatter 里写了它，设置页也
    /// 列着这个技能，而模型照样能调 —— 没有任何迹象表明开关没生效。
    #[test]
    fn 只给用户调的技能不进模型清单() {
        let (_t, project, global) = dirs();
        write_skill(
            &global,
            "danger",
            "---\nname: danger\ndescription: d\ndisable-model-invocation: true\n---\n正文\n",
        );
        write_skill(
            &global,
            "normal",
            "---\nname: normal\ndescription: d\n---\n正文\n",
        );

        let d = discover_dirs(&project, &global);
        assert!(
            d.problems.is_empty(),
            "{:?}",
            d.problems.first().map(|p| &p.reason)
        );
        assert_eq!(d.cards.len(), 2, "两个都该被发现（`/` 菜单要用全量）");

        let model = d.model_cards();
        let names: Vec<&str> = model.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["normal"], "写了开关的不该进模型清单");
    }

    #[test]
    fn 开关只认_true() {
        let (_t, project, global) = dirs();
        // 写成别的值按"没关"算 —— fail-open 的方向在这里是对的：
        // 拼错一个值不该让技能从模型那侧静默消失。
        write_skill(
            &global,
            "s",
            "---\nname: s\ndescription: d\ndisable-model-invocation: no\n---\n正文\n",
        );
        let d = discover_dirs(&project, &global);
        assert_eq!(d.model_cards().len(), 1, "「no」不是 true，该照常给模型");
        assert!(d.slash_only.is_empty());
    }

    #[test]
    fn 清单顺序稳定() {
        // 工具 prompt 进缓存前缀。read_dir 顺序随机的话，同一份技能集
        // 两轮之间会打碎 prompt cache。
        let (_t, project, global) = dirs();
        write_skill(&global, "bbb", "---\ndescription: b\n---\nx\n");
        write_skill(&global, "aaa", "---\ndescription: a\n---\nx\n");
        let names: Vec<String> = discover_dirs(&project, &global)
            .cards
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["aaa", "bbb"]);
    }
}
