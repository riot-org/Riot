//! 具体工具。
//!
//! 共享的三块基础设施先看:
//!
//! - [`text`] —— 编码与换行。读-改-写链路上信息保不住就拒绝，不猜。
//! - [`path`] —— 路径解析与围栏复查。执行时再查一遍防 TOCTOU。
//! - [`precondition`] —— 先读后写协议。

pub mod ask;
pub mod bash;
pub(crate) mod bash_effects;
pub mod browser;
pub mod data_shape;
pub mod delete;
pub mod diagnostics;
pub mod edit;
pub mod env;
#[cfg(any(test, feature = "testing"))]
pub mod fakeproc;
pub mod glob;
pub mod grep;
#[cfg(any(test, feature = "testing"))]
pub mod memfs;
pub mod mode;
pub mod names;
pub mod next_step;
pub mod path;
pub mod pentest;
pub mod plan;
pub mod precondition;
pub mod preview;
pub mod read;
pub mod schedule;
pub mod search;
pub mod shrink;
pub mod skill;
pub mod terminal;
pub mod text;
pub mod todo;
pub mod tool_search;
pub mod web;
pub mod write;

pub use bash::Bash;
pub use delete::Delete;
pub use edit::Edit;
pub use glob::Glob;
pub use grep::Grep;
pub use read::Read;
pub use web::{WebFetch, WebSearch};
pub use write::Write;

use std::sync::Arc;

use riot_protocol::tool::Tool;

/// 内建工具集。
///
/// 顺序就是发给模型的顺序，而这个顺序进 prompt cache 的前缀。改动它会让
/// 所有活跃会话的缓存失效 —— 追加放末尾，不要往中间插。
///
/// Read 排在最前面是因为 Write 和 Edit 都要求"先读过"。工具描述在上下文里
/// 的先后顺序会影响模型的调用习惯。
pub fn builtin() -> Vec<Arc<dyn Tool>> {
    // 两个联网工具共用一份抓取缓存：WebSearch 里出现过的链接，模型接着
    // 用 WebFetch 去读时不该再发一次请求。
    let page_cache = Arc::new(web::PageCache::default());

    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(Read),
        Arc::new(Edit),
        Arc::new(Write),
        Arc::new(Bash),
        Arc::new(Grep),
        Arc::new(Glob),
        Arc::new(WebSearch),
        Arc::new(WebFetch::new(page_cache)),
    ];
    // 浏览器工具单独一组:它们依赖宿主注入 BrowserAccess，没注入时
    // 会明确说"用不了"，而不是悄悄换个行为。
    tools.extend(browser::tools());
    // 追加在末尾（prompt cache 前缀稳定性，见函数注释）。
    tools.push(Arc::new(todo::TodoWrite));
    // 长期服务的读与停。起服务在 Bash 的 background 参数上 —— 那是同一件事
    // 的入口，不该再多一个工具。
    tools.push(Arc::new(terminal::TerminalOutput));
    tools.push(Arc::new(terminal::TerminalKill));
    // 让模型能把决定交回给用户。放末尾同上：追加不动前缀。
    tools.push(Arc::new(ask::AskUserQuestion));
    tools.push(Arc::new(diagnostics::Diagnostics));
    // 可见终端的清单（自己起的 + 用户共享的）。追加在末尾，不动前缀。
    tools.push(Arc::new(terminal::TerminalList));
    // 把东西摆到用户眼前（右侧面板）。追加在末尾，不动前缀。
    tools.push(Arc::new(preview::PreviewFile));
    tools.push(Arc::new(preview::ShowBrowser));
    // 工作方式：模型建议换模式、规划模式交计划。两个都常驻（不按模式
    // 增减，理由见 plan.rs 模块文档），追加在末尾，不动前缀。
    tools.push(Arc::new(mode::SwitchMode));
    tools.push(Arc::new(plan::CreatePlan));
    // 删文件。和 Write / Edit 一样记基线，回退 / 改动栏才看得见删除 ——
    // Bash 的 rm 看不见。追加在末尾，不动前缀。
    tools.push(Arc::new(Delete));
    // 向用户要环境变量（API key、密码）：表单收值、注入命令、不进上下文。
    // 追加在末尾，不动前缀。
    tools.push(Arc::new(env::RequestEnv));
    // 一轮做完时的收尾卡片（小结 + 待决的问题）。设置里能关，关掉时会话
    // 装配工具时把它摘掉（见 riot-kernel 的 Session::next_step）。追加在
    // 末尾，不动前缀。
    tools.push(Arc::new(next_step::NextStep));
    tools
}

#[cfg(test)]
mod bash_tests;
#[cfg(test)]
mod glob_tests;
#[cfg(test)]
mod grep_tests;
#[cfg(test)]
mod tests;
