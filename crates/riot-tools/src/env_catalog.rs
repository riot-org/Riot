//! 用户环境变量的目录：按组列出名字和组说明，进系统提示词。
//!
//! 没有它的时候模型看不到设置里配了什么：用户说「登录性能测试环境」，模型
//! 不知道有 `PERF_SYSTEM_*` 这一套，只能猜个名字去调 `RequestEnv`，猜不中就
//! 再问用户要一遍。目录里只有名字和说明，**没有值**。
//!
//! 分组规则和设置页（`src/components/settings/envGroups.ts`）是同一套，两边
//! 改要一起改 —— 模型说的「PERF_SYSTEM 组」得是用户在设置页看到的那一组：
//! 1. 有说明的组先认领：名字以 `前缀_` 开头的归它，最长的赢
//!    （[`riot_protocol::env_group_of`]）。
//! 2. 名字里有 `__`：前面那段就是组。
//! 3. 其余取至少两个变量共有的最长 `_` 前缀；凑不出两个的不成组。

use riot_protocol::{UserEnvGroup, env_group_of};

/// 一组变量。`prefix` 为 `None` 的是没归进任何组的那些。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub prefix: Option<String>,
    pub names: Vec<String>,
}

/// 把变量名分组。输出按前缀排序，没成组的放最后。
pub fn group_names(names: &[String], described: &[UserEnvGroup]) -> Vec<Group> {
    let mut groups: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut rest: Vec<&String> = Vec::new();

    let noted: Vec<&str> = described.iter().map(|g| g.prefix.as_str()).collect();
    for n in names {
        if let Some(p) = env_group_of(n, noted.iter().copied()) {
            groups.entry(p.to_owned()).or_default().push(n.clone());
        } else if let Some(i) = n.find("__").filter(|i| *i > 0) {
            groups.entry(n[..i].to_owned()).or_default().push(n.clone());
        } else {
            rest.push(n);
        }
    }

    let mut inferred: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut loose: Vec<String> = Vec::new();
    for n in &rest {
        match shared_prefix(n, &rest) {
            Some(p) => inferred.entry(p).or_default().push((*n).clone()),
            None => loose.push((*n).clone()),
        }
    }
    // 各取最长前缀后可能落单（`A_B_C`、`A_B_D`、`A_E` 里的 `A_E`）。
    for (p, items) in inferred {
        if items.len() < 2 && !groups.contains_key(&p) {
            loose.extend(items);
        } else {
            groups.entry(p).or_default().extend(items);
        }
    }

    let mut out: Vec<Group> = groups
        .into_iter()
        .map(|(p, mut names)| {
            names.sort();
            Group {
                prefix: Some(p),
                names,
            }
        })
        .collect();
    if !loose.is_empty() {
        loose.sort();
        out.push(Group {
            prefix: None,
            names: loose,
        });
    }
    out
}

/// `name` 和 `pool` 里至少另一个变量共有的最长 `_` 前缀。
fn shared_prefix(name: &str, pool: &[&String]) -> Option<String> {
    let tokens: Vec<&str> = name.split('_').collect();
    for k in (1..tokens.len()).rev() {
        let prefix = tokens[..k].join("_");
        if prefix.is_empty() {
            continue;
        }
        let head = format!("{prefix}_");
        if pool.iter().any(|o| o.as_str() != name && o.starts_with(&head)) {
            return Some(prefix);
        }
    }
    None
}

/// 系统提示词里的变量目录。设置里一个变量都没有时为 `None`，整节不出现。
pub fn render() -> Option<String> {
    render_from(&crate::user_env::settings_names(), &crate::user_env::groups())
}

fn render_from(vars: &[(String, bool)], described: &[UserEnvGroup]) -> Option<String> {
    if vars.is_empty() {
        return None;
    }
    let names: Vec<String> = vars.iter().map(|(n, _)| n.clone()).collect();
    let label = |n: &String| {
        let in_process = vars.iter().any(|(v, p)| v == n && *p);
        if in_process {
            n.clone()
        } else {
            format!("{n} (browser/MCP only, not in commands)")
        }
    };
    let mut lines: Vec<String> = Vec::new();
    let mut undescribed = false;
    for g in group_names(&names, described) {
        let list = g.names.iter().map(label).collect::<Vec<_>>().join(", ");
        match &g.prefix {
            Some(p) => match described.iter().find(|d| &d.prefix == p) {
                Some(d) => lines.push(format!("- {p} — {}: {list}", d.description)),
                None => {
                    undescribed = true;
                    lines.push(format!("- {p} (no description): {list}"));
                }
            },
            None => {
                undescribed = true;
                lines.push(format!("- Ungrouped: {list}"));
            }
        }
    }

    let mut text = String::from(
        "The user has configured these environment variables in Settings. Commands you run \
         already have them; you only ever see names, never values. Reference them as `$NAME` \
         in commands and scripts, and as `${env:NAME}` in browser typing/forms and MCP config. \
         When a task means logging in somewhere, connecting to a server or calling an API, look \
         here for the matching group first and use it; call RequestEnv only for what is \
         genuinely missing.\n\n",
    );
    text.push_str(&lines.join("\n"));
    if undescribed {
        text.push_str(
            "\n\nSome variables have no description. Once you actually know what one is for — \
             the user told you, or you just used it successfully for a specific system — record \
             it: call RequestEnv with `group` (the prefix), `group_description` and that \
             group's existing variables. Everything is already set, so this saves silently \
             without a form. Do not guess from the name alone; if unsure, ask the user.",
        );
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    fn note(p: &str, d: &str) -> UserEnvGroup {
        UserEnvGroup {
            prefix: p.into(),
            description: d.into(),
        }
    }

    #[test]
    fn 分组规则和设置页一致() {
        let names = s(&[
            "PERF_SYSTEM_URL",
            "PERF_SYSTEM_USER",
            "SSH_PROD__HOST",
            "MOSS_API_KEY",
            "FUYAO_API_KEY",
        ]);
        let g = group_names(&names, &[]);
        assert_eq!(
            g,
            vec![
                Group {
                    prefix: Some("PERF_SYSTEM".into()),
                    names: s(&["PERF_SYSTEM_URL", "PERF_SYSTEM_USER"]),
                },
                Group {
                    prefix: Some("SSH_PROD".into()),
                    names: s(&["SSH_PROD__HOST"]),
                },
                Group {
                    prefix: None,
                    names: s(&["FUYAO_API_KEY", "MOSS_API_KEY"]),
                },
            ]
        );
    }

    #[test]
    fn 有说明的组先认领_单个变量也成组() {
        let names = s(&["MOSS_API_KEY", "FUYAO_API_KEY", "SSH_A_HOST", "SSH_A_USER"]);
        let g = group_names(&names, &[note("MOSS", "语音合成"), note("SSH", "跳板机")]);
        let prefixes: Vec<_> = g.iter().map(|g| g.prefix.clone()).collect();
        assert_eq!(
            prefixes,
            vec![Some("MOSS".into()), Some("SSH".into()), None],
            "SSH 有说明就整组归 SSH，不再推断出 SSH_A"
        );
    }

    #[test]
    fn 目录有名字和说明_没有值() {
        let vars = vec![
            ("PERF_SYSTEM_URL".to_owned(), true),
            ("PERF_SYSTEM_USER".to_owned(), true),
            ("GH_TOKEN".to_owned(), false),
        ];
        let text = render_from(&vars, &[note("PERF_SYSTEM", "性能测试平台登录")]).unwrap();
        assert!(
            text.contains("- PERF_SYSTEM — 性能测试平台登录: PERF_SYSTEM_URL, PERF_SYSTEM_USER"),
            "{text}"
        );
        assert!(text.contains("GH_TOKEN (browser/MCP only"), "{text}");
        assert!(text.contains("no description") || text.contains("Ungrouped"), "{text}");
        assert!(render_from(&[], &[]).is_none());
    }

    #[test]
    fn 全都有说明时不提补写() {
        let vars = vec![("MOSS_API_KEY".to_owned(), true)];
        let text = render_from(&vars, &[note("MOSS", "语音合成")]).unwrap();
        assert!(!text.contains("Some variables have no description"), "{text}");
    }
}
