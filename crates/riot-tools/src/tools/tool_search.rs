//! 工具目录瘦身：延迟加载 + ToolSearch。
//!
//! # 问题
//!
//! 工具描述和 schema 进请求的 tools 数组，每一轮都付费，而大多数轮次
//! 用不到。两个大头：MCP 服务器多了之后堆起来的那些，以及 32 个
//! `Browser*` —— 后者的描述加 schema 约 2.4 万字符，只在真的要开页面
//! 的会话里用得上，纯文本改代码的会话一次都碰不到。
//!
//! # 机制（Claude Code ToolSearchTool 的客户端版本）
//!
//! Claude Code 当前的实现靠 Anthropic 的服务端 beta（`defer_loading`
//! 剥离 + `tool_reference` 展开），Riot 走的是各家通用的 OpenAI 兼容
//! 协议，没有那两样。这里做纯客户端的等价物：
//!
//! - 延迟工具（`Tool::should_defer`，目前是 MCP 工具和 `Browser*`）不进
//!   tools 数组，[`crate::scheduler::Scheduler::specs`] 把它们过滤掉；
//! - 模型从 ToolSearch 的描述里看到它们的**名字**；成组的（`Browser*`）
//!   折成一行能力索引，见 [`GROUPS`]；
//! - `ToolSearch(query: "select:<名字>")` 把完整定义（描述 + 参数 schema）
//!   作为工具结果文本返回，并把该工具标记为"已发现"；
//! - 已发现的工具从下一次请求起进 tools 数组，之后和普通工具无异；成组的
//!   （`Browser*`）只要发现一个就整组进来 —— 工具列表每变一次，整段前缀
//!   缓存就作废一次（见 [`DeferredPool::discover_group_mates`]）；
//! - 未发现就直接调用会被调度器拦下，报错教模型先 ToolSearch ——
//!   模型没见过 schema，编出来的参数不可信（fail-closed）。
//!
//! `[约束]` 只在延迟候选的总量超过 [`DEFER_THRESHOLD_CHARS`] 时启用。
//! 只有两三个工具时，省下的上下文抵不过多一跳 ToolSearch 的往返 ——
//! Claude Code 的 auto 模式（阈值 = 窗口的 10%）是同一个判断。

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::Deserialize;

use riot_protocol::message::{AssistantContent, Message, ToolResultContent, UserContent};
use riot_protocol::text::UiText;
use riot_protocol::tool::{PromptContext, Tool, ToolContext, ToolOutcome, UiPayload};
use riot_protocol::ui_text;

/// 启用延迟加载的门槛（延迟候选的描述 + schema 总字符数）。
///
/// 低于它时全部工具直接进请求，没有 ToolSearch 这一跳 —— 省下的上下文
/// 抵不过多一跳往返。
///
/// 定在 16000（约 4000 token）而不是更高：`Browser*` 一组自己就有约
/// 2.4 万字符，而它们**每个会话都在**、大多数会话一个都不用。按 128k
/// 窗口的 10%（4 万字符，Claude Code auto 模式的比例）设门槛的话，没配
/// MCP 的用户永远跨不过去，等于白摆着一套机制付 32 个工具的常驻税。
pub const DEFER_THRESHOLD_CHARS: usize = 16_000;

/// 成组延迟的工具：`(名字前缀, 能力索引)`。
///
/// 组里的工具在 ToolSearch 的清单里折成一行 —— 32 行名字本身就有
/// 五百字符，而模型需要的只是"有没有这个能力"。
///
/// `[约束]` 定义可以按需取，**能力的存在感必须常驻**。少了这一行，模型
/// 不知道有浏览器，会去 shell 里 `screencapture` 截整个屏幕、用 osascript
/// 找窗口，然后拿着一张截错的图言之凿凿 —— 真实发生过一次，排查方向
/// 整个跑偏。
const GROUPS: &[(&str, &str)] = &[(
    crate::tools::names::BROWSER_PREFIX,
    crate::tools::browser::DEFER_SUMMARY,
)];

/// 这个名字属于某个成组延迟的工具组吗。
///
/// `[取舍]` 组成员靠名字前缀认，而不是让 32 个 `impl Tool` 各写一遍
/// `should_defer`。这样「谁被延迟」和「延迟后模型看到的那行能力索引」
/// 出自同一处声明 —— 加一组工具却忘了给索引（模型于是不知道这个能力
/// 存在）在结构上就不可能发生。
///
/// `Tool::should_defer` 仍然有效，MCP 工具走那条路：它们的名字没有共同
/// 前缀，也不共享一句能力描述。
fn in_deferred_group(name: &str) -> bool {
    GROUPS.iter().any(|(prefix, _)| name.starts_with(prefix))
}

/// 一个延迟工具的完整定义快照。构造时算好 —— prompt / schema 在一轮内
/// 不变，搜索和取回都不需要再碰工具本体。
struct Entry {
    name: String,
    description: String,
    schema_json: String,
    /// 小写的搜索文本（名字拆词 + 描述），打分用。
    search_name_parts: Vec<String>,
    search_description: String,
}

/// 从历史里认出已经加载过的工具：直接调用过的，和 ToolSearch 取回过定义的。
///
/// "已发现"集合只在内存里，进程重启就空了，而历史里那句"已加载，可以直接调用"
/// 还在。不找回来的话模型信了历史、请求里却没有这个工具 —— 真实发生过：它一心要
/// 调 `BrowserNavigate`，发出去的却是 `Bash`，空转了十八步才想起再查一次。
///
/// 结果里可能混进常驻工具的名字，无害：只有池里的工具才看这份集合。同组成员
/// 不在这里补，见 [`DeferredPool::new`]。
pub fn loaded_in_history<'a>(messages: impl IntoIterator<Item = &'a Message>) -> HashSet<String> {
    let mut loaded = HashSet::new();
    let mut searches = HashSet::new();
    for m in messages {
        match m {
            Message::Assistant { content, .. } => {
                for c in content {
                    if let AssistantContent::ToolUse { id, name, .. } = c {
                        if name == crate::tools::names::TOOL_SEARCH {
                            searches.insert(id);
                        }
                        loaded.insert(name.clone());
                    }
                }
            }
            Message::User { content, .. } => {
                for c in content {
                    if let UserContent::ToolResult {
                        tool_use_id,
                        content: ToolResultContent::Text { text },
                        is_error: false,
                    } = c
                        && searches.contains(tool_use_id)
                    {
                        loaded.extend(names_in_result(text));
                    }
                }
            }
            Message::System { .. } => {}
        }
    }
    loaded
}

/// [`ToolSearch::render_matches`] 的反函数：结果文本里给了定义的那些名字。
fn names_in_result(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines()
        .skip_while(|l| *l != "<functions>")
        .skip(1)
        .take_while(|l| *l != "</functions>")
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("name")?.as_str().map(ToOwned::to_owned))
}

/// 本轮的延迟工具池 + 会话级的"已发现"集合。
///
/// 池每轮重建（工具集可能变了）；`discovered` 由会话持有、跨轮共享 ——
/// 模型这一轮加载过的工具，下一轮不该要求它再加载一遍。
pub struct DeferredPool {
    entries: Vec<Entry>,
    /// 不延迟的工具的名字 —— 它们一直在 tools 数组里，本来就能直接调。
    ///
    /// `[约束]` 这份名单必须留着，否则 `select:` 一个常驻工具只会撞上
    /// "没找到" 加一份**延迟**工具清单，而模型据此判定那个工具不存在。
    /// 真实发生过一次：`BrowserNavigate` 的描述指路 `ShowBrowser`，而模型
    /// 刚用 ToolSearch 捞过整组 `Browser*`，于是顺手也来 select 它 ——
    /// `ShowBrowser` 不在池里（名字不以 `Browser` 开头，也不 `should_defer`），
    /// 报错读起来就是"没有这个工具"。模型放弃调用，浏览器面板一次都没弹出来。
    ///
    /// 只存名字，不存描述 —— 省下的那份上下文正是这套机制的全部意义。
    resident: Vec<String>,
    discovered: Arc<RwLock<HashSet<String>>>,
}

impl DeferredPool {
    /// 从工具集里挑出延迟候选建池。`discovered` 是会话级集合。
    ///
    /// 集合里有某组的任何一个成员，就把全组补齐：从历史找回来的只有用过的那几个
    /// （见 [`loaded_in_history`]），而组是整组进出的。
    pub fn new(
        tools: &[Arc<dyn Tool>],
        ctx: &PromptContext,
        discovered: Arc<RwLock<HashSet<String>>>,
    ) -> Self {
        let mut entries = Vec::new();
        let mut resident = Vec::new();
        for t in tools {
            let name = t.name().to_owned();
            if !(t.should_defer() || in_deferred_group(&name)) {
                resident.push(name);
                continue;
            }
            let description = t.prompt(ctx);
            let schema_json =
                serde_json::to_string(&t.input_schema()).unwrap_or_else(|_| "{}".into());
            entries.push(Entry {
                search_name_parts: split_name(&name),
                search_description: description.to_lowercase(),
                name,
                description,
                schema_json,
            });
        }
        let pool = Self {
            entries,
            resident,
            discovered,
        };
        let known: Vec<String> = pool
            .discovered
            .read()
            .expect("discovered 锁不该中毒")
            .iter()
            .cloned()
            .collect();
        pool.discover_group_mates(&known.iter().map(String::as_str).collect::<Vec<_>>());
        pool
    }

    /// 延迟候选的总体积。低于阈值就别启用 —— 省的不如多跳一次的贵。
    pub fn total_chars(&self) -> usize {
        self.entries
            .iter()
            .map(|e| e.name.len() + e.description.len() + e.schema_json.len())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 这个工具此刻是否应该对模型**隐藏**（延迟中且还没被发现）。
    pub fn is_hidden(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
            && !self
                .discovered
                .read()
                .expect("discovered 锁不该中毒")
                .contains(name)
    }

    fn discover(&self, name: &str) {
        self.discovered
            .write()
            .expect("discovered 锁不该中毒")
            .insert(name.to_owned());
    }

    /// `names` 里有成组工具时，把同组其余成员一并标成已发现；返回这次新
    /// 加进来的那些（`names` 自己不算）。
    ///
    /// `[取舍]` 整组一次加载，而不是要哪个给哪个。工具定义排在请求的最前面，
    /// 工具列表变一次，后面的 system 和整段历史的前缀缓存全部作废 —— 浏览器
    /// 任务常常分好几次各捞一两个，每捞一次就把整段对话重写一遍（Anthropic
    /// 按 1.25 倍写入、DeepSeek 按未命中计费）。整组约 2.4 万字符，进了请求
    /// 之后每次都按缓存价读，比反复重写便宜得多。MCP 工具不成组，照旧按个加载。
    fn discover_group_mates(&self, names: &[&str]) -> Vec<&str> {
        let prefixes: Vec<&str> = GROUPS
            .iter()
            .map(|(prefix, _)| *prefix)
            .filter(|p| names.iter().any(|n| n.starts_with(p)))
            .collect();
        if prefixes.is_empty() {
            return Vec::new();
        }
        let mut discovered = self.discovered.write().expect("discovered 锁不该中毒");
        self.entries
            .iter()
            .filter(|e| prefixes.iter().any(|p| e.name.starts_with(p)))
            .filter(|e| !names.contains(&e.name.as_str()))
            .filter(|e| discovered.insert(e.name.clone()))
            .map(|e| e.name.as_str())
            .collect()
    }

    fn names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.name.as_str()).collect()
    }

    fn get(&self, name: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }

    /// 这个名字是常驻工具吗（一直在 tools 数组里，不需要加载）。
    ///
    /// 回的是**注册时的写法**，好在回话里照它的正式大小写说 —— 模型拿这句
    /// 话去调用，名字差一个字母就是另一次失败。
    fn resident_hit(&self, name: &str) -> Option<&str> {
        self.resident
            .iter()
            .find(|n| n.eq_ignore_ascii_case(name))
            .map(String::as_str)
    }
}

/// 把工具名拆成可搜索的词。`mcp__github__create_issue` →
/// ["mcp","github","create","issue"]；CamelCase 同理拆开。
fn split_name(name: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(name.len() + 8);
    let mut prev_lower = false;
    for c in name.chars() {
        if c == '_' || c == '-' {
            spaced.push(' ');
            prev_lower = false;
        } else if c.is_ascii_uppercase() && prev_lower {
            spaced.push(' ');
            spaced.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            spaced.push(c.to_ascii_lowercase());
        }
    }
    spaced.split_whitespace().map(ToOwned::to_owned).collect()
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Input {
    /// `select:<名字>`（可逗号分隔多个）精确取回；或若干关键词做搜索。
    query: String,
    /// 关键词搜索最多返回几个。默认 5。
    #[serde(default)]
    max_results: Option<usize>,
}

/// 见模块文档。
pub struct ToolSearch {
    pool: Arc<DeferredPool>,
}

impl ToolSearch {
    pub fn new(pool: Arc<DeferredPool>) -> Self {
        Self { pool }
    }

    /// 把命中的工具渲染成结果文本并标记为已发现。
    /// 给模型的定义文本，和这次真正加载了的全部名字（`names` 在前，同组
    /// 一并带进来的在后 —— 卡片上照实说加载了几个）。
    fn render_matches<'a>(&'a self, names: &[&'a str]) -> (String, Vec<&'a str>) {
        let mut out =
            String::from("以下工具已加载，从下一步起可以直接调用（定义如下）：\n\n<functions>\n");
        for name in names {
            let Some(e) = self.pool.get(name) else {
                continue;
            };
            self.pool.discover(&e.name);
            // 和请求里 tools 数组的字段一致（name/description/parameters），
            // 模型见过这个形状。
            let line = serde_json::json!({
                "name": e.name,
                "description": e.description,
                "parameters": serde_json::from_str::<serde_json::Value>(&e.schema_json)
                    .unwrap_or(serde_json::Value::Null),
            });
            out.push_str(&line.to_string());
            out.push('\n');
        }
        out.push_str("</functions>");
        // 同组的不贴定义：它们从下一次请求起就在工具列表里，这里再贴一遍
        // 只是把两万多字符塞进历史。
        let mates = self.pool.discover_group_mates(names);
        if !mates.is_empty() {
            out.push_str(&format!(
                "\n\n同组的另外 {} 个工具也一并加载了，从下一步起同样可以直接调用，\
                 定义见工具列表：{}",
                mates.len(),
                mates.join("、"),
            ));
        }
        let mut loaded = names.to_vec();
        loaded.extend(mates);
        (out, loaded)
    }
}

#[async_trait]
impl Tool for ToolSearch {
    fn name(&self) -> &str {
        crate::tools::names::TOOL_SEARCH
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(Input)
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        let mut p = String::from(
            "Retrieves the full definition of a deferred tool.\n\n\
             The tools below EXIST but are NOT loaded: you have their names only, with \
             no parameter schema. Calling one before loading it is rejected.\n\n\
             Not loaded yet:\n",
        );

        let all = self.pool.names();
        // 成组的折成一行能力索引，散的逐个列名字。
        for (prefix, summary) in GROUPS {
            let n = all.iter().filter(|name| name.starts_with(prefix)).count();
            if n == 0 {
                continue;
            }
            p.push_str(&format!("- `{prefix}*` ({n} tools): {summary}\n"));
        }
        for name in all.iter().filter(|name| !in_deferred_group(name)) {
            p.push_str("- ");
            p.push_str(name);
            p.push('\n');
        }

        p.push_str(
            "\nUsage:\n\
             - `select:Name`, or `select:NameA,NameB` — exact retrieval by name. Use \
             this when you know what you want (`select:BrowserNavigate,BrowserSnapshot`). \
             Loading any member of a grouped family (`Browser*` above) loads the whole \
             family: the result names the rest, and they are callable from your next \
             step too.\n\
             - Anything else — keyword search over names and descriptions, returns the \
             closest matches.\n\
             - Retrieve everything you expect to need in one call. Tools returned in \
             the <functions> block are callable from your next step onward and stay \
             callable for the rest of the session, so there is no reason to load them \
             one at a time.\n\
             - NEVER invent arguments for a tool you have not retrieved. You have not \
             seen its schema, so the call is rejected rather than guessed at.",
        );
        p
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let q = input.get("query").and_then(|v| v.as_str()).unwrap_or("?");
        ui_text!("tools.toolSearch.query", query = q)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn is_concurrency_safe(&self, _input: &serde_json::Value) -> bool {
        true
    }

    async fn call(&self, input: serde_json::Value, _ctx: ToolContext) -> ToolOutcome {
        let input: Input = match serde_json::from_value(input) {
            Ok(i) => i,
            Err(e) => return ToolOutcome::failed(format!("参数不对：{e}")),
        };
        let query = input.query.trim();
        let max_results = input.max_results.unwrap_or(5).clamp(1, 20);

        // select: 精确取回（支持逗号分隔多选）。
        // 名字打错时报可用清单 —— 不报的话模型只会换个错法再试。
        if let Some(rest) = query.strip_prefix("select:") {
            let mut found: Vec<&str> = Vec::new();
            // 常驻工具：不是"没找到"，是"不用找"。混进 missing 的后果见
            // `DeferredPool::resident` 的说明。
            let mut resident: Vec<&str> = Vec::new();
            let mut missing: Vec<&str> = Vec::new();
            for raw in rest.split(',') {
                let raw = raw.trim();
                if raw.is_empty() {
                    continue;
                }
                match self.pool.get(raw) {
                    Some(e) => found.push(e.name.as_str()),
                    None => match self.pool.resident_hit(raw) {
                        Some(n) => resident.push(n),
                        None => missing.push(raw),
                    },
                }
            }
            if found.is_empty() && resident.is_empty() {
                return ToolOutcome::failed(format!(
                    "没找到：{}。可用的延迟工具：{}",
                    missing.join("、"),
                    self.pool.names().join("、"),
                ));
            }
            let (mut text, loaded) = if found.is_empty() {
                (String::new(), Vec::new())
            } else {
                self.render_matches(&found)
            };
            if !resident.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&resident_note(&resident));
            }
            if !missing.is_empty() {
                text.push_str(&format!("\n\n（没找到：{}）", missing.join("、")));
            }
            return ToolOutcome::Ok {
                ui_payload: Some(UiPayload::Message {
                    // 真加载了东西就照实说几个；一个都没加载（全是常驻的）
                    // 时说"已加载 0 个工具"是句假话。
                    text: if loaded.is_empty() {
                        resident_message(&resident)
                    } else {
                        loaded_message(&loaded)
                    },
                }),
                model_content: riot_protocol::message::ToolResultContent::text(text),
                side_messages: Vec::new(),
            };
        }

        // 裸名字精确命中的快速通道：模型（尤其是压缩后）经常直接用名字
        // 而不带 select: 前缀，能认出来就别逼它重试。
        if let Some(e) = self.pool.get(query) {
            let (text, loaded) = self.render_matches(&[e.name.as_str()]);
            return ToolOutcome::Ok {
                ui_payload: Some(UiPayload::Message {
                    text: loaded_message(&loaded),
                }),
                model_content: riot_protocol::message::ToolResultContent::text(text),
                side_messages: Vec::new(),
            };
        }

        // 裸名字命中一个常驻工具。同上一条快速通道的理由，只是答案是
        // "它本来就在"。放在关键词搜索之前：整名精确相等不会误伤搜索
        // （搜 "browser" 不等于 "ShowBrowser"）。
        if let Some(name) = self.pool.resident_hit(query) {
            return ToolOutcome::Ok {
                ui_payload: Some(UiPayload::Message {
                    text: resident_message(&[name]),
                }),
                model_content: riot_protocol::message::ToolResultContent::text(resident_note(&[
                    name,
                ])),
                side_messages: Vec::new(),
            };
        }

        // 关键词搜索：名字整词命中权重最高，名字部分命中次之，描述再次。
        let terms: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        if terms.is_empty() {
            return ToolOutcome::failed(format!(
                "query 是空的。用 select:名字 精确取回，或给关键词。可用：{}",
                self.pool.names().join("、"),
            ));
        }

        let mut scored: Vec<(usize, &Entry)> = self
            .pool
            .entries
            .iter()
            .map(|e| {
                let mut score = 0usize;
                for term in &terms {
                    if e.search_name_parts.iter().any(|p| p == term) {
                        score += 10;
                    } else if e
                        .search_name_parts
                        .iter()
                        .any(|p| p.contains(term.as_str()))
                    {
                        score += 5;
                    }
                    if e.search_description.contains(term.as_str()) {
                        score += 2;
                    }
                }
                (score, e)
            })
            .filter(|(s, _)| *s > 0)
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));

        if scored.is_empty() {
            return ToolOutcome::failed(format!(
                "没有匹配「{query}」的工具。可用的延迟工具：{}。\
                 换关键词再搜，或直接 select: 其中一个。",
                self.pool.names().join("、"),
            ));
        }

        let names: Vec<&str> = scored
            .iter()
            .take(max_results)
            .map(|(_, e)| e.name.as_str())
            .collect();
        let (text, loaded) = self.render_matches(&names);
        ToolOutcome::Ok {
            ui_payload: Some(UiPayload::Message {
                text: loaded_message(&loaded),
            }),
            model_content: riot_protocol::message::ToolResultContent::text(text),
            side_messages: Vec::new(),
        }
    }
}

/// 卡片上那句"已加载 N 个工具：…"。名字用逗号连，不按语言变。
fn loaded_message(names: &[&str]) -> UiText {
    ui_text!(
        "tools.toolSearch.loaded",
        count = names.len(),
        names = names.join(", ")
    )
}

/// 卡片上那句"这些工具本来就能用"。
fn resident_message(names: &[&str]) -> UiText {
    ui_text!(
        "tools.toolSearch.resident",
        count = names.len(),
        names = names.join(", ")
    )
}

/// 回给模型的那句"不用加载"。
///
/// 要把话说满：光说"已经加载过了"会被读成"你上一轮加载的，但我不记得了"，
/// 模型于是再搜一次。说清它**从头到尾都在**，下一步才会直接调。
fn resident_note(names: &[&str]) -> String {
    format!(
        "{} 不需要加载：它们从会话开始就在你的工具列表里，现在就能直接调用。\
         ToolSearch 只负责那些还没加载的工具。",
        names.join("、"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FixedClock, NullFileState, NullFs, NullProc};
    use riot_protocol::id::{SessionId, ToolUseId};
    use riot_protocol::permission::PermissionResult;
    use riot_protocol::tool::ProgressSink;
    use std::path::PathBuf;

    /// 一个可配置的假工具。`defer` 决定它进池还是进常驻名单。
    struct Fake {
        name: String,
        desc: String,
        defer: bool,
    }

    #[async_trait]
    impl Tool for Fake {
        fn name(&self) -> &str {
            &self.name
        }
        fn input_schema(&self) -> schemars::Schema {
            schemars::json_schema!({ "type": "object", "properties": { "x": { "type": "string" } } })
        }
        fn prompt(&self, _: &PromptContext) -> String {
            self.desc.clone()
        }
        fn describe(&self, _: &serde_json::Value) -> UiText {
            UiText::new("d")
        }
        fn should_defer(&self) -> bool {
            self.defer
        }
        fn check_permissions(
            &self,
            _: &serde_json::Value,
            _: &riot_protocol::permission::PermissionContext,
        ) -> PermissionResult {
            PermissionResult::Passthrough
        }
        async fn call(&self, _: serde_json::Value, _: ToolContext) -> ToolOutcome {
            ToolOutcome::ok_text("ran")
        }
    }

    fn tool(name: &str, desc: &str) -> Arc<dyn Tool> {
        Arc::new(Fake {
            name: name.into(),
            desc: desc.into(),
            defer: true,
        })
    }

    /// 一直在 tools 数组里的工具 —— 不进池，模型无需加载就能调。
    fn resident(name: &str) -> Arc<dyn Tool> {
        Arc::new(Fake {
            name: name.into(),
            desc: "常驻".into(),
            defer: false,
        })
    }

    fn prompt_ctx() -> PromptContext {
        PromptContext {
            cwd: PathBuf::from("/w"),
            platform: "test".into(),
            sandboxed: false,
            sibling_tools: Vec::new(),
            today: "2026年8月".into(),
        }
    }

    fn pool(tools: &[Arc<dyn Tool>]) -> Arc<DeferredPool> {
        Arc::new(DeferredPool::new(
            tools,
            &prompt_ctx(),
            Arc::new(RwLock::new(HashSet::new())),
        ))
    }

    fn ctx() -> ToolContext {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let id = ToolUseId::from_raw("t1");
        ToolContext {
            session_id: SessionId::from_raw("s1"),
            tool_use_id: id.clone(),
            cwd: "/w".into(),
            artifacts_dir: "/a".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            progress: ProgressSink::new(id, tx),
            file_state: Arc::new(NullFileState),
            fs: Arc::new(NullFs),
            proc: Arc::new(NullProc),
            web: Arc::new(riot_protocol::web::NoWeb),
            browser: Arc::new(riot_protocol::browser::NoBrowser),
            terminal: Arc::new(riot_protocol::terminal::NoTerminal),
            jobs: std::sync::Arc::new(riot_protocol::jobs::NoJobs),
            vision: Arc::new(riot_protocol::vision::NoVision),
            clock: Arc::new(FixedClock::default()),
        }
    }

    fn ok_text(out: ToolOutcome) -> String {
        match out {
            ToolOutcome::Ok { model_content, .. } => format!("{model_content:?}"),
            other => panic!("该成功：{other:?}"),
        }
    }

    #[tokio::test]
    async fn select_取回定义并标记已发现() {
        let tools = [tool("mcp__gh__create_issue", "在 GitHub 上建 issue")];
        let p = pool(&tools);
        assert!(p.is_hidden("mcp__gh__create_issue"), "取回前对模型隐藏");

        let ts = ToolSearch::new(Arc::clone(&p));
        let text = ok_text(
            ts.call(
                serde_json::json!({ "query": "select:mcp__gh__create_issue" }),
                ctx(),
            )
            .await,
        );
        assert!(text.contains("create_issue"), "要有名字");
        assert!(text.contains("GitHub"), "要有描述");
        assert!(text.contains("properties"), "要有参数 schema：{text}");
        assert!(!p.is_hidden("mcp__gh__create_issue"), "取回后不再隐藏");
    }

    /// 重启后从历史找回：取回过定义但没用过的、直接用过的都算；
    /// 别的工具输出里长得像定义的不算数。成组的补齐全组。
    #[tokio::test]
    async fn 历史里加载过的工具能找回来() {
        use riot_protocol::id::MessageId;
        use riot_protocol::message::MessageMeta;

        let tools = [
            tool("mcp__a__x", "da"),
            tool("mcp__b__y", "db"),
            tool("mcp__c__z", "dc"),
            tool("BrowserNavigate", "nav"),
            tool("BrowserClick", "click"),
        ];
        let ts = ToolSearch::new(pool(&tools));
        let result = |out: ToolOutcome| match out {
            ToolOutcome::Ok { model_content, .. } => model_content,
            other => panic!("该成功：{other:?}"),
        };
        let found = result(ts.call(serde_json::json!({ "query": "select:mcp__a__x" }), ctx()).await);
        let fake = result(ts.call(serde_json::json!({ "query": "select:mcp__b__y" }), ctx()).await);

        let call = |id: &str, name: &str| AssistantContent::ToolUse {
            id: ToolUseId::from_raw(id),
            name: name.into(),
            input: serde_json::json!({}),
        };
        let answer = |id: &str, content| UserContent::ToolResult {
            tool_use_id: ToolUseId::from_raw(id),
            content,
            is_error: false,
        };
        let history = [
            Message::Assistant {
                id: MessageId::from_raw("a"),
                content: vec![
                    call("1", "ToolSearch"),
                    call("2", "Read"),
                    call("3", "BrowserNavigate"),
                ],
                usage: None,
                meta: MessageMeta::default(),
            },
            Message::User {
                id: MessageId::from_raw("u"),
                content: vec![answer("1", found), answer("2", fake)],
                meta: MessageMeta::default(),
            },
        ];

        let p = DeferredPool::new(
            &tools,
            &prompt_ctx(),
            Arc::new(RwLock::new(loaded_in_history(&history))),
        );
        assert!(!p.is_hidden("mcp__a__x"), "取回过定义，没用过也算");
        assert!(!p.is_hidden("BrowserNavigate"), "用过的算");
        assert!(!p.is_hidden("BrowserClick"), "同组的一起回来");
        assert!(p.is_hidden("mcp__b__y"), "别的工具读出来的同款文本不算");
        assert!(p.is_hidden("mcp__c__z"), "没碰过的照旧藏着");
    }

    #[tokio::test]
    async fn select_支持多选和部分命中() {
        let tools = [tool("mcp__a__x", "da"), tool("mcp__b__y", "db")];
        let p = pool(&tools);
        let ts = ToolSearch::new(Arc::clone(&p));

        let text = ok_text(
            ts.call(
                serde_json::json!({ "query": "select:mcp__a__x, mcp__nope__z" }),
                ctx(),
            )
            .await,
        );
        assert!(text.contains("da"), "命中的要返回");
        assert!(
            text.contains("没找到") && text.contains("mcp__nope__z"),
            "缺的要点名：{text}"
        );
        assert!(!p.is_hidden("mcp__a__x"));
        assert!(p.is_hidden("mcp__b__y"), "没选的不该被顺带发现");
    }

    /// select 一个常驻工具，不能报"没找到"。
    ///
    /// 盯着的是一次真实事故：`BrowserNavigate` 的描述末尾写着"想让用户看到
    /// 页面就调 ShowBrowser"，而模型刚用 ToolSearch 把整组 `Browser*` 捞出来，
    /// 于是顺手也 select 了 `ShowBrowser`。它不在池里（名字不以 `Browser`
    /// 开头），旧代码回的是"没找到：ShowBrowser。可用的延迟工具：Browser…"
    /// —— 模型把这句读成"这个工具不存在"，再没调过它，浏览器面板于是
    /// 一次都没弹出来，而用户要的正是"在浏览器里打开给我看"。
    #[tokio::test]
    async fn select_常驻工具时说清它本来就能调() {
        let tools = [tool("BrowserNavigate", "开页"), resident("ShowBrowser")];
        let ts = ToolSearch::new(pool(&tools));

        let text = ok_text(
            ts.call(serde_json::json!({ "query": "select:ShowBrowser" }), ctx())
                .await,
        );
        assert!(text.contains("ShowBrowser"), "要点名：{text}");
        assert!(
            text.contains("不需要加载") && text.contains("直接调用"),
            "要说清它本来就能调，否则模型只会换个法子再找一遍：{text}"
        );
        assert!(
            !text.contains("没找到"),
            "一个能调的工具被说成没找到，模型就当它不存在了：{text}"
        );
    }

    /// 一半要加载、一半本来就在：两件事都要说，而且分得清。
    #[tokio::test]
    async fn select_混着延迟和常驻时两边都交代() {
        let tools = [tool("BrowserNavigate", "开页"), resident("ShowBrowser")];
        let p = pool(&tools);
        let ts = ToolSearch::new(Arc::clone(&p));

        let text = ok_text(
            ts.call(
                serde_json::json!({ "query": "select:BrowserNavigate,ShowBrowser" }),
                ctx(),
            )
            .await,
        );
        assert!(text.contains("开页"), "延迟的那个要给出定义：{text}");
        assert!(text.contains("不需要加载"), "常驻的那个要交代：{text}");
        assert!(!p.is_hidden("BrowserNavigate"), "取回后不再隐藏");
    }

    /// 常驻名单不能把真正的错名也一起兜住 —— 打错字还是要报错指路。
    #[tokio::test]
    async fn select_不存在的名字照旧报清单() {
        let tools = [tool("BrowserNavigate", "开页"), resident("ShowBrowser")];
        let ts = ToolSearch::new(pool(&tools));
        match ts
            .call(serde_json::json!({ "query": "select:ShowBowser" }), ctx())
            .await
        {
            ToolOutcome::Failed {
                error_for_model, ..
            } => assert!(
                error_for_model.contains("BrowserNavigate"),
                "要带清单：{error_for_model}"
            ),
            other => panic!("拼错的名字该失败：{other:?}"),
        }
    }

    /// 不带 `select:` 前缀直接给常驻工具名，走同一条答案。
    #[tokio::test]
    async fn 裸名字命中常驻工具也说清() {
        let tools = [tool("BrowserNavigate", "开页"), resident("ShowBrowser")];
        let ts = ToolSearch::new(pool(&tools));
        let text = ok_text(
            ts.call(serde_json::json!({ "query": "ShowBrowser" }), ctx())
                .await,
        );
        assert!(text.contains("不需要加载"), "{text}");
    }

    /// 常驻名单只按整名匹配，不能把关键词搜索劫走。
    #[tokio::test]
    async fn 关键词不会被常驻名单劫持() {
        let tools = [tool("BrowserNavigate", "开页"), resident("ShowBrowser")];
        let ts = ToolSearch::new(pool(&tools));
        let text = ok_text(
            ts.call(serde_json::json!({ "query": "browser" }), ctx())
                .await,
        );
        assert!(
            text.contains("BrowserNavigate"),
            "「browser」是搜索词，不是 ShowBrowser 这个名字：{text}"
        );
    }

    /// 拿**真实**的内建工具集走一遍。
    ///
    /// 假工具测的是分支逻辑，测不出配置漂移：哪天有人给 `ShowBrowser` 改个
    /// 名字、或者给某个常驻工具加上 `Browser` 前缀，它就会悄悄掉进延迟池，
    /// 而这条链路上没有任何编译错误。这里点名的三个都是**延迟工具的描述里
    /// 提到过**的（`BrowserNavigate` 指路 `ShowBrowser` 和 `WebFetch`），
    /// 也就是模型最可能顺手去 select 的那几个。
    #[tokio::test]
    async fn 真实工具集里被指路的常驻工具都答得上来() {
        let tools = crate::tools::builtin();
        let ts = ToolSearch::new(pool(&tools));

        for name in ["ShowBrowser", "WebFetch", "PreviewFile"] {
            let text = ok_text(
                ts.call(
                    serde_json::json!({ "query": format!("select:{name}") }),
                    ctx(),
                )
                .await,
            );
            assert!(
                text.contains("不需要加载"),
                "{name} 一直在工具列表里，不能被说成没找到：{text}"
            );
        }

        // 反过来：真正延迟的那组照旧要能取回完整定义。
        let text = ok_text(
            ts.call(
                serde_json::json!({ "query": "select:BrowserNavigate" }),
                ctx(),
            )
            .await,
        );
        assert!(text.contains("properties"), "延迟工具要给出 schema：{text}");
    }

    #[tokio::test]
    async fn 裸名字精确命中不需要前缀() {
        // 压缩后模型经常直接给名字。认不出来的话它要多一轮重试。
        let tools = [tool("mcp__gh__create_issue", "d")];
        let p = pool(&tools);
        let ts = ToolSearch::new(Arc::clone(&p));
        ok_text(
            ts.call(
                serde_json::json!({ "query": "mcp__gh__create_issue" }),
                ctx(),
            )
            .await,
        );
        assert!(!p.is_hidden("mcp__gh__create_issue"));
    }

    #[tokio::test]
    async fn 关键词搜索按名字和描述打分() {
        let tools = [
            tool("mcp__gh__create_issue", "在仓库里创建 issue"),
            tool("mcp__gh__list_repos", "列出仓库"),
            tool("mcp__slack__send_message", "发 Slack 消息"),
        ];
        let p = pool(&tools);
        let ts = ToolSearch::new(Arc::clone(&p));

        let text = ok_text(
            ts.call(
                serde_json::json!({ "query": "issue create", "max_results": 1 }),
                ctx(),
            )
            .await,
        );
        assert!(
            text.contains("create_issue"),
            "名字整词双命中该排第一：{text}"
        );
        assert!(!text.contains("slack"), "无关的不该进结果");
    }

    #[tokio::test]
    async fn 搜不到时报可用清单() {
        let tools = [tool("mcp__a__x", "d")];
        let ts = ToolSearch::new(pool(&tools));
        match ts
            .call(serde_json::json!({ "query": "毫无关系的词" }), ctx())
            .await
        {
            ToolOutcome::Failed {
                error_for_model, ..
            } => {
                assert!(
                    error_for_model.contains("mcp__a__x"),
                    "要带清单，否则模型只会换个错词再搜：{error_for_model}"
                );
            }
            other => panic!("该失败：{other:?}"),
        }
    }

    #[tokio::test]
    async fn 发现状态跨池共享() {
        // discovered 是会话级的：下一轮重建池之后，上一轮加载过的工具
        // 必须还是"已发现"—— 否则模型每轮都要重新加载一遍。
        let discovered = Arc::new(RwLock::new(HashSet::new()));
        let tools = [tool("mcp__a__x", "d")];

        let p1 = Arc::new(DeferredPool::new(
            &tools,
            &prompt_ctx(),
            Arc::clone(&discovered),
        ));
        ToolSearch::new(Arc::clone(&p1))
            .call(serde_json::json!({ "query": "select:mcp__a__x" }), ctx())
            .await;

        let p2 = DeferredPool::new(&tools, &prompt_ctx(), discovered);
        assert!(!p2.is_hidden("mcp__a__x"), "新一轮的池要认上一轮的发现");
    }

    /// 成组工具发现一个就整组加载：工具列表每变一次，整段前缀缓存就作废
    /// 一次，分几次各捞一两个等于把整段对话重写好几遍。
    ///
    /// 同组的只报名字不贴定义（下一次请求它们就在工具列表里）；不成组的
    /// MCP 工具不受牵连；已经整组进来之后再捞，不再重复报。
    #[tokio::test]
    async fn 成组工具发现一个就整组加载() {
        let tools = [
            tool("BrowserNavigate", "开页"),
            tool("BrowserClick", "点击某个元素"),
            tool("BrowserSnapshot", "读无障碍树"),
            tool("mcp__a__x", "别的服务器"),
        ];
        let p = pool(&tools);
        let ts = ToolSearch::new(Arc::clone(&p));

        let out = ts
            .call(
                serde_json::json!({ "query": "select:BrowserNavigate" }),
                ctx(),
            )
            .await;
        let ToolOutcome::Ok {
            ui_payload: Some(UiPayload::Message { text: card }),
            ..
        } = &out
        else {
            panic!("该成功并带卡片文案：{out:?}");
        };
        assert_eq!(
            card,
            &loaded_message(&["BrowserNavigate", "BrowserClick", "BrowserSnapshot"])
        );
        let text = ok_text(out);
        for name in ["BrowserNavigate", "BrowserClick", "BrowserSnapshot"] {
            assert!(!p.is_hidden(name), "{name} 该随组加载");
        }
        assert!(p.is_hidden("mcp__a__x"), "不成组的不该被顺带发现");
        assert!(
            text.contains("同组的另外 2 个工具") && text.contains("BrowserClick"),
            "要点名一并加载了哪些：{text}"
        );
        assert!(!text.contains("点击某个元素"), "同组的不贴定义：{text}");

        let again = ok_text(
            ts.call(serde_json::json!({ "query": "select:BrowserClick" }), ctx())
                .await,
        );
        assert!(!again.contains("同组的另外"), "已经整组进来了：{again}");
    }

    #[test]
    fn 名字清单进_prompt_定义不进() {
        let tools = [tool(
            "mcp__gh__create_issue",
            "这段描述很长不该出现在清单里",
        )];
        let ts = ToolSearch::new(pool(&tools));
        let p = ts.prompt(&prompt_ctx());
        assert!(p.contains("mcp__gh__create_issue"), "名字要在");
        assert!(
            !p.contains("这段描述"),
            "描述绝不能进清单 —— 那正是要省的东西"
        );
    }

    #[test]
    fn 拆词覆盖_mcp_和驼峰() {
        assert_eq!(
            split_name("mcp__gh__create_issue"),
            vec!["mcp", "gh", "create", "issue"]
        );
        assert_eq!(split_name("WebSearch"), vec!["web", "search"]);
    }

    #[test]
    fn 阈值统计包含名字描述和schema() {
        let tools = [tool("mcp__a__x", "描述")];
        let p = pool(&tools);
        assert!(p.total_chars() > "mcp__a__x描述".len(), "schema 也要算进去");
    }
}
