//! 内置浏览器的工具。
//!
//! 让模型自己看见页面:改完前端 → 打开 → 截图 → 读 console 报错 → 再改。
//! 这个闭环是纯文本 agent 做不到的 —— 它只能靠用户描述"看起来不对"。
//!
//! 真正干活的在宿主（[`riot_protocol::browser::BrowserAccess`]），这一层
//! 只做三件事:参数校验、权限判定、把结果整形成给模型的样子。
//!
//! # 这一组工具都不弹面板
//!
//! `[约束]` 用户看不到这里发生的事，除非模型显式调
//! [`ShowBrowser`](super::preview::ShowBrowser)。前端一度按 `Browser` 这个
//! 名字前缀猜"该把抽屉弹出来"，结果 [`BrowserSecrets`]、[`BrowserFuzz`] 这类
//! 纯后台分析在抢用户的屏幕，连明说"不切走用户当前看的那一页"的
//! [`BrowserReadTab`] 也在抢。判断归模型 —— 只有它知道这一步是"给你看"
//! 还是"我自己查"。
//!
//! 唯一的例外是 [`BrowserHandoff`]:它请用户**在面板里亲自操作**（登录、
//! 验证码），面板不出来的话那张卡是在让人对着看不见的东西动手。
//!
//! # 权限:和 WebFetch 共用同一份域名同意
//!
//! `[约束]` 导航用的内容键 http(s) 是 `domain:<host>`，**和 WebFetch 完全一致**。
//! 本地文件是 `file:<目录>`：同一页的静态资源都在旁边，问一次覆盖整个目录。
//! URL 准入不共用：抓取拒绝内网，浏览器允许 localhost / 内网 / 本地 file://
//! （仍要过同意弹窗）。
//!
//! 用户点"总是允许 example.com"表达的是"我信任这个站"，那个判断和用哪个
//! 工具去访问无关。各用各的键会让同一个域名被问两遍，而且「自动」
//! 只对其中一边生效 —— 那种不一致用户根本没法理解。

use std::path::PathBuf;
use std::sync::Arc;

use riot_permissions::RuleSet;
use riot_protocol::browser::{
    Action, BrowserUnavailable, CookieOp, InteractError, InterceptOp, Nav, NetQuery,
    ReplayOptions, ReplayVia, SNAPSHOT_NAME_CHARS, SNAPSHOT_PAGE_LINES, Target, WaitCondition,
};
use riot_protocol::message::ToolResultContent;
use riot_protocol::permission::{
    DecisionReason, PermissionContext, PermissionResult, PermissionUpdate, RuleDecision,
    UpdateScope,
};
use riot_protocol::text::UiText;
use riot_protocol::tool::{
    InterruptBehavior, PromptContext, ResultBudget, Tool, ToolContext, ToolOutcome, ValidationError,
};
use riot_protocol::ui_text;

use super::names::{
    BROWSER_CLICK, BROWSER_CONSOLE, BROWSER_COOKIES, BROWSER_CRAWL, BROWSER_DISCOVER, BROWSER_DRAG,
    BROWSER_EVALUATE, BROWSER_FILL_FORM, BROWSER_FUZZ, BROWSER_GO, BROWSER_HANDOFF, BROWSER_HAR,
    BROWSER_HOVER, BROWSER_INTERCEPT, BROWSER_KEY, BROWSER_NAVIGATE, BROWSER_NETWORK, BROWSER_PERF,
    BROWSER_READ_TAB, BROWSER_REPLAY, BROWSER_REPORT, BROWSER_SCREENSHOT, BROWSER_SCROLL,
    BROWSER_SECRETS, BROWSER_SELECT, BROWSER_SET_COOKIE, BROWSER_SNAPSHOT, BROWSER_SOURCE_OF,
    BROWSER_STEPS,
    BROWSER_TABS, BROWSER_TYPE, BROWSER_UPLOAD, BROWSER_VIEW, BROWSER_WAIT_FOR, SHOW_BROWSER,
    WEB_FETCH,
};
use super::web::url as weburl;

/// 延迟加载时替这一组站台的一行能力索引（见
/// [`tool_search::GROUPS`](super::tool_search)）。
///
/// `[约束]` 32 个工具的定义（描述 + schema 合计约 2.4 万字符）按需取，
/// 但**能力的存在感必须常驻**。少了这一行，模型不知道有浏览器，会去
/// shell 里 `screencapture` 截整个屏幕、用 osascript 找窗口，然后拿着
/// 一张截错的图言之凿凿 —— 真实发生过一次，排查方向整个跑偏。
pub const DEFER_SUMMARY: &str = "drive the built-in browser. Open a page (including local \
     `file://` HTML/SVG files), read its accessibility tree, click / type / fill forms, take \
     screenshots (or save PNGs / animation frame sequences directly to disk), read the console \
     and network traffic, map an element back to its source file, and run web-security \
     probes. Load these whenever the task involves a live page, a running dev server, \
     visual checks, or rendering HTML/SVG to images or frames — never launch system \
     Chrome (`Google Chrome.app --headless`) or shell screen-capture commands as a substitute. \
     Start with BrowserNavigate (pass `observe` to get the page structure back in the same \
     call). When you already know the next few actions, send them together with \
     BrowserSteps — one call instead of one per action.";

/// 导航的入参。
///
/// 字段只用来生成 schema —— 真正读参数走 `input.get("url")`，因为
/// check_permissions 拿到的是原始 JSON，两处用同一条路径更不容易漂。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct NavigateInput {
    /// 要打开的地址，必须含协议（`http://`、`https://` 或本地 `file://`）。
    /// 本地开发服务器用 `http://localhost:...`，不要改成 https。
    /// 本地 HTML 用 `file:///绝对路径`，也可以直接给本机绝对路径。
    url: String,
    /// 这一页是不是给用户看的。用户让你打开、演示、给他看某个页面时填
    /// true（会打开浏览器面板）；只是你自己查数据、渲染、截图、验证时填
    /// false（用户看不到，本轮结束后关闭）。
    show: bool,
    /// 页面加载完后再等这个条件成立（SPA 的内容晚于 load 渲染时用）。
    #[serde(default)]
    then_wait: Option<ThenWait>,
    /// 打开后顺带回看页面，省一次单独的快照调用：`"snapshot"` 附页面结构、
    /// `"view"` 附带编号框的视口截图，默认只回一句结果。
    #[serde(default)]
    observe: Option<String>,
}

/// 不需要参数的工具共用。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct NoInput {}

/// 快照类工具的分页入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct PageInput {
    /// 长页面看第几页，从 1 起。不给是第 1 页。
    #[serde(default)]
    page: Option<u32>,
}

/// 读 `page`。0 和缺省一样当第 1 页（宿主那边也这么处理）。
fn page_arg(input: &serde_json::Value) -> Option<u32> {
    input
        .get("page")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

/// 截图的上限，按 base64 后的长度算。
///
/// 超过就说明页面很长或者很复杂。与其把几 MB 的 base64 塞进上下文（一张图
/// 能吃掉小半个窗口，后面几轮全靠压缩苟活），不如让模型换个更窄的问法。
const MAX_SHOT_B64: usize = 2_000_000;

// ── 导航 ──────────────────────────────────────────────

pub struct BrowserNavigate;

#[async_trait::async_trait]
impl Tool for BrowserNavigate {
    fn name(&self) -> &'static str {
        BROWSER_NAVIGATE
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Opens a URL in the built-in browser and waits for the page to load. This is \
             the entry point for every browser task.\n\
             \n\
             - `url` must include the scheme. A local dev server is \
             `http://localhost:<port>/…` — NEVER rewrite it to https, that fails. Local \
             HTML is `file:///<absolute path>`, or just an absolute path.\n\
             - After navigating: {BROWSER_SNAPSHOT} for structure, {BROWSER_SCREENSHOT} \
             for what it looks like, {BROWSER_CONSOLE} for errors, \
             {BROWSER_CLICK} / {BROWSER_TYPE} to drive it.\n\
             - When you will interact with the page next, pass `observe` (\"snapshot\" \
             for structure, \"view\" for a boxed screenshot) to get it back in this same \
             call instead of a separate {BROWSER_SNAPSHOT}. Add `then_wait` when the \
             content renders after load (single-page apps).\n\
             - Use it to verify front-end work you just changed, instead of asking the \
             user whether it looks right.\n\
             - To go back, forward, or reload a page you already visited, use \
             {BROWSER_GO}. Re-navigating to the same URL discards page state.\n\
             - To read an article or documentation page as text, prefer {WEB_FETCH}: it \
             costs a fraction of a browser session. Come here when you need the page \
             *rendered* or *interactive*.\n\
             \n\
             `show` is required — decide who the page is for:\n\
             - `true`: the user asked to open / show / demo a page (\"打开 xxx\", \"open \
             the dev server\", \"let me see it\"). The browser panel opens and the page \
             stays open.\n\
             - `false`: you are only looking something up, rendering, screenshotting or \
             verifying for yourself. The user does not see it, and the page is closed \
             when your turn ends — finish what you need within this turn.\n\
             No other tool in this group opens the panel. To show a page you opened with \
             `show: false` after all, call {SHOW_BROWSER}."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NavigateInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let url = input.get("url").and_then(|v| v.as_str()).unwrap_or("...");
        ui_text!("tools.browser.open", url = url)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 导航会让页面执行脚本、发请求、写它自己的 storage。叫它只读会让
        // 调度器把它和别的工具并发跑，而两次导航打架的结果无法预测。
        false
    }

    fn interrupt_behavior(&self) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }

    /// 本地文件走路径安全检查（凭证、`.ssh` 等）。http(s) 没有单一文件目标。
    fn target_path(&self, input: &serde_json::Value) -> Option<PathBuf> {
        let raw = input.get("url").and_then(|v| v.as_str())?;
        weburl::local_file_path(&weburl::normalize_for_browser(raw).ok()?)
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let raw = input
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        weburl::normalize_for_browser(raw)
            .map_err(|e| ValidationError::rejected(format!("{e}")))?;
        // `[约束]` 不给默认值。缺省成 false 就回到老样子：用户说「打开 xxx」，
        // 模型打开了却没给他看，轮一结束页还被收掉。逼它每次都想一下是给
        // 谁看的 —— 那一刻用户的原话就在眼前，最容易判断对。
        if !input.get("show").is_some_and(serde_json::Value::is_boolean) {
            return Err(ValidationError::rejected(
                "缺少 `show`（true/false）。用户要看这一页（让你打开、演示、给他看）\
                 填 true；只是你自己查数据、渲染、截图、验证填 false。",
            ));
        }
        Ok(())
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        let raw = input
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        // 解析不了的交给 validate_input 报错。这里说 Deny 的话，模型收到的
        // 是"没权限"，它会去要权限而不是修 URL。
        let Ok(u) = weburl::normalize_for_browser(raw) else {
            return PermissionResult::Passthrough;
        };
        super::web::consent::decide_for_domain(self.name(), &u, ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let raw = input
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let u = match weburl::normalize_for_browser(raw) {
            Ok(u) => u,
            Err(e) => return ToolOutcome::failed(format!("无法打开这个地址：{e}")),
        };
        let show = input
            .get("show")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if let Err(e) = ctx.browser.navigate(u.as_str()).await {
            return ToolOutcome::failed(unavailable_hint(&e));
        }
        let msg = if show {
            // 同 ShowBrowser：面板等前端收到这条结果才打开，轮次可能先一步结束，
            // 这里先把页占住。失败无所谓 —— 刚导航成功，浏览器是活的。
            let _ = ctx.browser.browse(Nav::KeepTab).await;
            format!("已打开 {u}，浏览器面板已展示给用户。")
        } else {
            format!("已打开 {u}。用户看不到这一页，本轮结束后关闭。")
        };
        // 打开之后几乎总要先看一眼页面结构才能动手；`observe` 把那一次快照
        // 并进这里，和点击、输入的收尾走同一条路。
        finish_interaction(&ctx, &input, msg).await
    }
}

// ── 快照 ──────────────────────────────────────────────

pub struct BrowserSnapshot;

#[async_trait::async_trait]
impl Tool for BrowserSnapshot {
    fn name(&self) -> &'static str {
        BROWSER_SNAPSHOT
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Reads the accessibility tree of the current page: which buttons, links and \
             inputs exist and what each is called. Text only.\n\
             \n\
             - The `[n]` at the start of each line is the element ref that \
             {BROWSER_CLICK} / {BROWSER_TYPE} take as a target.\n\
             - Lines are in page order and carry state: `(checked)` / `(unchecked)`, \
             `(selected)`, `(expanded)` / `(collapsed)`, `(disabled)`, `(focused)`. \
             Unnamed elements show their text (`LabelText \"Buy milk\"`). Read the \
             outcome of an action from here — do not run {BROWSER_EVALUATE} just to check \
             what is ticked or listed. What the user typed into inputs is not shown.\n\
             - Refs go stale as soon as the page changes (navigation, a script rewriting \
             the DOM). Take a fresh snapshot rather than reusing old numbers.\n\
             - ALWAYS prefer this over {BROWSER_SCREENSHOT} to find out what is on a \
             page. An image costs orders of magnitude more context and tells you less \
             about structure.\n\
             - It does NOT tell you how the page looks. Layout, spacing, colour and \
             overlap are {BROWSER_SCREENSHOT}. Ambiguity between several identical \
             labels is {BROWSER_VIEW}.\n\
             - It covers the whole page, not just the visible part, so there is no need \
             to {BROWSER_SCROLL} first. A long page comes in pages of {SNAPSHOT_PAGE_LINES} \
             lines: the last line says how many pages there are, and `page` fetches the \
             next one. Refs are numbered across the whole page, so a ref seen on page 3 \
             can be clicked directly.\n\
             - Names longer than {SNAPSHOT_NAME_CHARS} characters are cut and marked as \
             such. When the full text matters (a long heading, an error banner), read that \
             element's `innerText` with {BROWSER_EVALUATE}."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(PageInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.snapshot")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        match ctx.browser.snapshot(page_arg(&input)).await {
            Ok(s) if s.trim().is_empty() => {
                ToolOutcome::ok_text("页面上没有可识别的结构。可能还没导航，或者页面是空的。")
            }
            Ok(s) => ToolOutcome::ok_text(s),
            Err(e) => ToolOutcome::failed(unavailable_hint(&e)),
        }
    }
}

// ── 截图 ──────────────────────────────────────────────

/// 批量截帧的帧数上限：3600 帧（30fps 两分钟）。真正防"把硬盘写满"的是
/// [`MAX_CAPTURE_BYTES`]；这里只挡离谱的数，并且和 `frame_%04d` 的四位编号对得上。
///
/// 早先是 240（24fps 约 10 秒），连一段 15 秒的作品集视频都录不完 —— 模型只能
/// 转去拉起系统 Chrome 用 puppeteer 渲染。卡住会话的担心另有兜底：每一帧都看
/// 取消令牌，用户随时停得下来。
const MAX_CAPTURE_FRAMES: u32 = 3600;

/// 一次截帧最多写多少字节。1080p 的无损 PNG 一帧几百 KB 到几 MB，帧数挡不住
/// 单帧很大的情况；按累计大小停，停下时说清已经存了几帧、在哪儿。
const MAX_CAPTURE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 批量截帧的配置。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct FramesInput {
    /// 要截取的帧数（1 到 3600，30fps 下两分钟）。输出命名为 `frame_0000.png`、`frame_0001.png` ...
    count: u32,
    /// 每帧截图前在页面里执行的 JS（函数体，可用参数 `i` 表示帧号 `0..count`、`count`
    /// 表示总帧数，支持 `await`）。例如：
    /// `const s = document.querySelector('svg'); s.pauseAnimations(); s.setCurrentTime(i * 0.05);`
    /// 执行完会自动等两帧渲染提交后再截图。
    #[serde(default)]
    step_js: Option<String>,
}

/// 截图的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ScreenshotInput {
    /// 截图前把动画/过渡收尾、光标隐藏，让两次截图能做像素对比。
    /// 做视觉回归、验收前后对照时开;想看动画此刻的样子就别开。默认 false。
    #[serde(default)]
    deterministic: bool,
    /// 是否截整页（最高 8000px）。默认 false 只截当前视口 —— 文字清晰、不闪，
    /// 要看下方内容滚下去再截；确实需要整页验收时再传 true。
    #[serde(default)]
    full_page: bool,
    /// 直接保存到磁盘，不把图片塞进上下文（只返回路径和体积）。
    /// 单张模式为文件路径（`.png` 存无损 PNG，其它存 JPEG）；配合 `frames` 时为
    /// 输出目录（省略则存到会话工件目录）。
    #[serde(default)]
    save_to: Option<String>,
    /// 批量截帧：一次调用循环执行 `step_js` 并把每帧无损 PNG 落盘，供 ffmpeg 合成
    /// GIF / 视频。不污染上下文、也不用拉起系统 Chrome。
    #[serde(default)]
    frames: Option<FramesInput>,
}

pub struct BrowserScreenshot;

#[async_trait::async_trait]
impl Tool for BrowserScreenshot {
    fn name(&self) -> &'static str {
        BROWSER_SCREENSHOT
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Takes a screenshot of the current browser viewport (default) or the full page \
             (`full_page: true`), or saves lossless PNGs / animation frame sequences straight \
             to disk.\n\
             \n\
             - Use it for visual judgement: layout, spacing, colour, overlap, anything \
             that is wrong to the eye but fine in the markup.\n\
             - Keep `full_page: false` (default) for crisp text and fast capture; scroll and \
             shoot again to inspect lower sections. Only set `full_page: true` when you truly \
             need an overview of the entire page in one image (very tall pages are downscaled).\n\
             - Set `deterministic: true` when comparing before and after (visual \
             regression, sign-off). It freezes animations and hides the caret so two \
             shots diff cleanly.\n\
             - To render HTML/SVG to a PNG file without putting the image into context, pass \
             `save_to` (e.g. `out.png`). To export an animation as a PNG frame sequence for \
             GIF/video (e.g. with ffmpeg), pass `frames: {{ count, step_js }}` (and optional \
             `save_to` directory) — one call captures all frames cleanly without launching \
             system Chrome (`Google Chrome.app --headless`).\n\
             - Without `save_to`/`frames`, the image is shown to the user in the tool result \
             card. Do NOT try to embed it in your reply, and do NOT tell the user you cannot \
             show images.\n\
             - To find out *what* is on the page, use {BROWSER_SNAPSHOT} instead — it is \
             far cheaper and gives you the refs you need to interact.\n\
             - To tell several identical-looking elements apart before clicking, use \
             {BROWSER_VIEW}: it overlays numbered boxes. A plain screenshot has no refs.\n\
             - NEVER take a screenshot to \"check the page loaded\". Navigation already \
             reports that, and {BROWSER_CONSOLE} tells you if it broke."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ScreenshotInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        if input
            .get("deterministic")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            ui_text!("tools.browser.screenshotFrozen")
        } else {
            ui_text!("tools.browser.screenshot")
        }
    }

    fn is_read_only(&self, input: &serde_json::Value) -> bool {
        let writes = input
            .get("save_to")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || input.get("frames").is_some_and(|v| !v.is_null());
        !writes
    }

    fn result_budget(&self) -> ResultBudget {
        // 图片按自己的上限管，不走文本预算 —— 用文本长度衡量 base64
        // 会把一张正常的图判成"结果过大"。
        ResultBudget::Unlimited
    }

    /// 落盘的目标（`save_to`）走路径安全检查：不给的话 `.ssh/`、`.zshrc`、
    /// `.git/hooks/` 在「自动」档下照写不误。批量截帧时这是输出目录。
    fn target_path(&self, input: &serde_json::Value) -> Option<PathBuf> {
        input
            .get("save_to")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        // `frames.step_js` 是在页面里跑任意 JS，和 BrowserEvaluate 同一件事 ——
        // 按 BrowserEvaluate 的规则和确认办，不能借截图的名义绕过去。
        let step_js = input
            .get("frames")
            .and_then(|f| f.get("step_js"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|js| !js.trim().is_empty());
        if ctx.is_planning() && !self.is_read_only(input) {
            return planning_screenshot_verdict(self.target_path(input), step_js, ctx);
        }
        if step_js {
            return evaluate_rules_verdict(ctx);
        }
        if !self.is_read_only(input) {
            return PermissionResult::Passthrough;
        }
        read_current_page()
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let parsed: ScreenshotInput = serde_json::from_value(input.clone())
            .map_err(|e| ValidationError::rejected(format!("截图参数不对：{e}")))?;
        if let Some(frames) = &parsed.frames {
            if frames.count == 0 || frames.count > MAX_CAPTURE_FRAMES {
                return Err(ValidationError::rejected(format!(
                    "frames.count 须在 1 到 {MAX_CAPTURE_FRAMES} 之间，现在是 {}。",
                    frames.count
                )));
            }
            if parsed.full_page {
                return Err(ValidationError::rejected(
                    "批量截帧（frames）只支持当前视口，不能和 full_page: true 同用。",
                ));
            }
        }
        Ok(())
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let parsed: ScreenshotInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::failed(format!("截图参数不对：{e}")),
        };

        if let Some(frames) = parsed.frames {
            return capture_frames_to_disk(frames, parsed.save_to.as_deref(), ctx).await;
        }

        if let Some(save_to) = parsed.save_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return save_single_screenshot(save_to, parsed.deterministic, parsed.full_page, ctx)
                .await;
        }

        let full = match ctx
            .browser
            .screenshot(parsed.deterministic, parsed.full_page, false)
            .await
        {
            Ok(d) => d,
            Err(e) => return ToolOutcome::failed(unavailable_hint(&e)),
        };

        // 原图落盘，界面按路径显示。消息里只进压缩图 —— 一张整页截图的
        // base64 有几 MB，塞进会话历史的话，切一次会话就要整个搬一遍。
        // decode 不动原串:`full` 后面可能原样进消息（压不了的兜底路径）。
        let raw = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &full).ok();
        let path = match &raw {
            Some(bytes) => stash_original(&ctx, bytes).await,
            None => None,
        };

        // 给模型的图压到视觉模型的甜点尺寸（见 shrink 模块）。压不了就
        // 原样用 —— 压缩是优化不是闸门。
        let (data, media_type) = match raw.as_deref().and_then(super::shrink::for_model) {
            Some(s) => (s.data, s.media_type),
            None => (full, riot_protocol::browser::SHOT_MEDIA_TYPE),
        };

        // 压缩后还超上限说明图不正常（压缩失败的超大原图、异常格式）。
        // 这个闸拦的是"几 MB 的 base64 进上下文"，不再是常规长页面 ——
        // 长页面压完一般只有一两百 KB。
        if data.len() > MAX_SHOT_B64 {
            return ToolOutcome::failed(format!(
                "截图有 {} KB，超过上限。这个页面太长或太复杂 —— \
                 先用 BrowserSnapshot 定位到关心的区域，或者把窗口调窄再截。",
                data.len() / 1024
            ));
        }

        // 模型自己能看图就直接给它压缩图。
        if ctx.vision.accepts_images() {
            return ToolOutcome::Ok {
                model_content: ToolResultContent::Image {
                    media_type: media_type.into(),
                    data,
                    path,
                },
                ui_payload: None,
                side_messages: Vec::new(),
            };
        }

        // 看不了图的模型走视觉兼容:让一个能看图的辅助模型把它转成文字。
        // 喂的也是压缩图 —— 描述布局用不着原始分辨率，图小了转述模型
        // 更快、更便宜，也更不容易把输出预算写爆。
        //
        // `[约束]` 不能把图片照发。纯文本模型那边图片会在 provider 层被丢掉，
        // 模型只收到一句"有张图"，然后它会自己想办法 —— 去 shell 里
        // screencapture 截整个屏幕，再拿着一张截错的图言之凿凿。
        //
        // 转述给模型，图片本体留给界面（DescribedImage）—— 用户在工具卡片
        // 里看到的应该是截图本身，而不是一段写给模型的转述文字。
        match ctx
            .vision
            .describe(riot_protocol::vision::DescribeRequest {
                media_type: media_type.into(),
                data: data.clone(),
                focus: "页面的整体布局、可见的文字和控件、有没有明显的错位或\
                        空白，以及任何看起来是报错的内容"
                    .into(),
            })
            .await
        {
            Ok(text) => ToolOutcome::Ok {
                model_content: ToolResultContent::DescribedImage {
                    media_type: media_type.into(),
                    data,
                    path,
                    text,
                },
                ui_payload: None,
                side_messages: Vec::new(),
            },
            Err(e) => ToolOutcome::failed(format!(
                "{e}\n在此之前可以用 BrowserSnapshot 看页面结构 —— \
                 判断页面上有什么它就够了。不要用 shell 截屏，\
                 那截的是整个屏幕而不是页面。"
            )),
        }
    }
}

/// 把相对路径按工作区解析；绝对路径原样保留。
fn resolve_save_path(cwd: &std::path::Path, raw: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// 单张截图直接落盘，不把图像塞进模型上下文。
async fn save_single_screenshot(
    save_to: &str,
    deterministic: bool,
    full_page: bool,
    ctx: ToolContext,
) -> ToolOutcome {
    let dest = resolve_save_path(&ctx.cwd, save_to);
    let png = dest
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    let b64 = match ctx.browser.screenshot(deterministic, full_page, png).await {
        Ok(d) => d,
        Err(e) => return ToolOutcome::failed(unavailable_hint(&e)),
    };
    let bytes = match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &b64) {
        Ok(b) => b,
        Err(e) => return ToolOutcome::failed(format!("截图解码失败：{e}")),
    };
    if let Err(e) = ctx.fs.write(&dest, &bytes).await {
        return ToolOutcome::failed(format!("写入截图 {} 失败：{e}", dest.display()));
    }
    let kb = bytes.len().div_ceil(1024);
    let fmt = if png { "PNG" } else { "JPEG" };
    ToolOutcome::ok_text(format!("已保存 {fmt} 截图到 {}（{kb} KB）。", dest.display()))
}

/// 一次工具调用里循环执行 `step_js` + 截无损 PNG 落盘，供 ffmpeg 合成 GIF / 视频。
async fn capture_frames_to_disk(
    frames: FramesInput,
    save_to: Option<&str>,
    ctx: ToolContext,
) -> ToolOutcome {
    capture_frames_within(frames, save_to, ctx, MAX_CAPTURE_BYTES).await
}

/// [`capture_frames_to_disk`] 的本体，字节上限可以换（测试用小的）。
async fn capture_frames_within(
    frames: FramesInput,
    save_to: Option<&str>,
    ctx: ToolContext,
    byte_budget: u64,
) -> ToolOutcome {
    let dir = match save_to.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => resolve_save_path(&ctx.cwd, p),
        None => ctx
            .artifacts_dir
            .join(format!("frames-{}", ctx.tool_use_id.as_str())),
    };
    let step_js = frames
        .step_js
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut written: u32 = 0;
    let mut total_bytes: u64 = 0;
    for i in 0..frames.count {
        if ctx.cancel.is_cancelled() {
            return ToolOutcome::ok_text(format!(
                "已取消：已导出 {written}/{} 帧到 {}。",
                frames.count,
                dir.display()
            ));
        }
        if let Some(js) = step_js {
            let expr = format!(
                "(async (i, count) => {{\n{js}\nawait new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));\n}})({i}, {})",
                frames.count
            );
            if let Err(e) = ctx.browser.evaluate(&expr).await {
                return ToolOutcome::failed(format!(
                    "第 {i} 帧执行 step_js 失败（已保存 {written} 帧到 {}）：{e}",
                    dir.display(),
                ));
            }
        }
        let b64 = match ctx.browser.screenshot(false, false, true).await {
            Ok(d) => d,
            Err(e) => {
                return ToolOutcome::failed(format!(
                    "第 {i} 帧截图失败（已保存 {written} 帧到 {}）：{}",
                    dir.display(),
                    unavailable_hint(&e)
                ));
            }
        };
        let bytes = match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &b64) {
            Ok(b) => b,
            Err(e) => return ToolOutcome::failed(format!("第 {i} 帧解码失败：{e}")),
        };
        if total_bytes + bytes.len() as u64 > byte_budget {
            return ToolOutcome::failed(format!(
                "已写入 {} MB，再写就超过单次截帧的上限（{} MB），停在第 {i} 帧：已保存 \
                 {written}/{} 帧到 {}。要继续，缩小视口或减少帧数，或者分段导出（step_js \
                 里按 i 加偏移）。",
                total_bytes / (1024 * 1024),
                byte_budget / (1024 * 1024),
                frames.count,
                dir.display(),
            ));
        }
        let frame_path = dir.join(format!("frame_{i:04}.png"));
        if let Err(e) = ctx.fs.write(&frame_path, &bytes).await {
            return ToolOutcome::failed(format!("写入 {} 失败：{e}", frame_path.display()));
        }
        written += 1;
        total_bytes += bytes.len() as u64;
    }

    let last = written.saturating_sub(1);
    ToolOutcome::ok_text(format!(
        "已导出 {written} 帧无损 PNG 到 {}（frame_0000.png ~ frame_{last:04}.png）。\
         可直接用 ffmpeg（如 `-i {}/frame_%04d.png`）合成 GIF 或视频。",
        dir.display(),
        dir.display()
    ))
}

// ── 带编号框的视口快照（Set-of-Marks）────────────────────

pub struct BrowserView;

#[async_trait::async_trait]
impl Tool for BrowserView {
    fn name(&self) -> &'static str {
        BROWSER_VIEW
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Shows the current viewport as a screenshot with a numbered box drawn over \
             every interactive element, plus a `number → element` list. Box `[n]` in the \
             image is entry `[n]` in the list, and {BROWSER_CLICK} / {BROWSER_TYPE} take \
             that number as a ref.\n\
             \n\
             - Use it when text alone cannot say *which one*: several buttons with the \
             same label, a dense toolbar, a grid of cards.\n\
             - Refs are valid for this call only. Anything that changes the page \
             (navigation, a script rewriting the DOM) invalidates them — look again.\n\
             - It only covers the visible viewport. For the whole page use \
             {BROWSER_SNAPSHOT}, or {BROWSER_SCROLL} first.\n\
             - Do NOT reach for this by default. {BROWSER_SNAPSHOT} answers most \
             questions at a fraction of the cost; come here when it was ambiguous."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NoInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.view")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn result_budget(&self) -> ResultBudget {
        // 图按自己的上限管，不走文本预算（同 BrowserScreenshot）。
        ResultBudget::Unlimited
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, _input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        build_marked_outcome(&ctx, None).await
    }
}

/// 拍一张带编号框的视口快照，整形成给模型的结果。
///
/// BrowserView 用它，交互工具的 `observe: view` 也用它 —— 抽出来是因为
/// 落盘原图、压缩给模型、超限降级回纯清单这套逻辑一字不差，两处各写一遍
/// 迟早会漂。
///
/// `prefix` 是可选的前置文本：交互工具把"已点击 X"放在清单前面，让模型在
/// 同一条结果里先看到"做了什么"、紧接着看到"现在长什么样"。
async fn build_marked_outcome(ctx: &ToolContext, prefix: Option<&str>) -> ToolOutcome {
    // 前置文本和正文之间空一行，读起来是两段。
    let with_prefix = |body: String| match prefix {
        Some(p) if !p.is_empty() => format!("{p}\n\n{body}"),
        _ => body,
    };

    let view = match ctx.browser.snapshot_marked().await {
        Ok(v) => v,
        Err(e) => return ToolOutcome::failed(unavailable_hint(&e)),
    };
    let listing = if view.listing.trim().is_empty() {
        "页面上没有可识别的结构。可能还没导航，或者页面是空的。".to_owned()
    } else {
        view.listing
    };

    // 纯文本模型看不了图，带框截图对它没意义 —— 退回编号清单文本
    // （等同 BrowserSnapshot）。
    if !ctx.vision.accepts_images() {
        return ToolOutcome::ok_text(with_prefix(listing));
    }

    // 落盘原图给界面，压缩图给模型（同 BrowserScreenshot 那套）。
    let raw =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &view.screenshot).ok();
    let path = match &raw {
        Some(bytes) => stash_original(ctx, bytes).await,
        None => None,
    };
    let (data, media_type) = match raw.as_deref().and_then(super::shrink::for_model) {
        Some(s) => (s.data, s.media_type),
        None => (view.screenshot, riot_protocol::browser::SHOT_MEDIA_TYPE),
    };
    // 压完还超上限说明图不正常 —— 退回纯清单，编号本身已经够指目标。
    if data.len() > MAX_SHOT_B64 {
        return ToolOutcome::ok_text(with_prefix(listing));
    }

    ToolOutcome::Ok {
        model_content: ToolResultContent::MarkedImage {
            media_type: media_type.into(),
            data,
            path,
            text: with_prefix(listing),
        },
        ui_payload: None,
        side_messages: Vec::new(),
    }
}

/// 动作后要不要顺带回看页面。对应交互工具的 `observe` 参数。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Observe {
    /// 只回一句动作结果（默认）。
    None,
    /// 附页面结构快照（纯文本，等同 BrowserSnapshot）。
    Snapshot,
    /// 附带编号框的视口截图（等同 BrowserView）。
    View,
}

fn observe_mode(input: &serde_json::Value) -> Observe {
    match input.get("observe").and_then(serde_json::Value::as_str) {
        Some("snapshot") => Observe::Snapshot,
        Some("view") => Observe::View,
        _ => Observe::None,
    }
}

/// 读交互工具可选的 `then_wait` 嵌套条件 + 超时。没给、空对象、或字段都为空
/// 时返回 `None`（就是"不等待"）。
///
/// 复用 [`wait_condition`]：`then_wait` 的字段名和 BrowserWaitFor 完全一致，
/// 只是套在一层对象里 —— 同一个解析器喂不同的 JSON 节点即可，不另写一份。
fn then_wait_condition(input: &serde_json::Value) -> Option<(WaitCondition, u64)> {
    let tw = input.get("then_wait")?;
    let cond = wait_condition(tw)?;
    let timeout = tw
        .get("timeout_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(10_000)
        // 和 BrowserWaitFor 同一个上限:一次等待挂十分钟只会拖垮整轮。
        .min(120_000);
    Some((cond, timeout))
}

/// 交互动作成功后的收尾:可选地等一个条件、可选地回看页面，拼成一条结果。
///
/// 这是"方向一"省回合的核心 —— 把点击/输入 → 等结果渲染 → 再看页面这
/// 三步压进一次工具调用。
///
/// `[约束]` 动作**本身已经成功**了。所以 then_wait 超时、或回看时快照失败，
/// 都只是"少了后半段信息"，附一句说明即可，绝不能把整条结果翻成失败 ——
/// 那会让模型以为动作没做成，重来一遍，反而多打一次。唯一的例外是等待
/// 期间浏览器整个没了（Unavailable）:那之后回看也没有意义，如实报错。
async fn finish_interaction(
    ctx: &ToolContext,
    input: &serde_json::Value,
    action_msg: String,
) -> ToolOutcome {
    let mut msg = action_msg;

    if let Some((cond, timeout)) = then_wait_condition(input) {
        match ctx.browser.wait_for(cond, timeout).await {
            Ok(note) => msg = format!("{msg}\n{note}"),
            Err(InteractError::Unavailable(u)) => {
                return ToolOutcome::failed(format!("{msg}\n随后等待时：{}", unavailable_hint(&u)));
            }
            // 超时/目标类失败:动作做了，只是没等到 —— 附上说明，继续回看。
            Err(InteractError::Target(note)) => msg = format!("{msg}\n{note}"),
        }
    }

    match observe_mode(input) {
        Observe::None => ToolOutcome::ok_text(msg),
        Observe::Snapshot => match ctx.browser.snapshot(None).await {
            Ok(s) if s.trim().is_empty() => ToolOutcome::ok_text(msg),
            Ok(s) => ToolOutcome::ok_text(format!("{msg}\n\n当前页面结构：\n{s}")),
            Err(e) => ToolOutcome::ok_text(format!("{msg}\n（顺带回看页面结构失败：{e}）")),
        },
        Observe::View => build_marked_outcome(ctx, Some(&msg)).await,
    }
}

/// 截图原图落盘（工件目录，会话专属），返回写成的路径。
///
/// 写不进返回 `None`，工具照常出结果 —— 界面拿压缩图兜底显示。落盘是
/// 给界面和用户留档的优化，不能成为截图链路上的新故障点。
async fn stash_original(ctx: &ToolContext, bytes: &[u8]) -> Option<std::path::PathBuf> {
    // tool_use_id 全局唯一，天然不撞名；扩展名跟 SHOT_MEDIA_TYPE（jpeg）。
    let path = ctx
        .artifacts_dir
        .join(format!("{}.jpg", ctx.tool_use_id.as_str()));
    ctx.fs.write(&path, bytes).await.ok()?;
    Some(path)
}

// ── console ───────────────────────────────────────────

pub struct BrowserConsole;

#[async_trait::async_trait]
impl Tool for BrowserConsole {
    fn name(&self) -> &'static str {
        BROWSER_CONSOLE
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Reads the current page's console messages, including errors logged during \
             load and uncaught exceptions.\n\
             \n\
             - This is the first thing to check when the page looks wrong but the \
             markup looks fine, and the first thing to check after any change to \
             front-end code.\n\
             - It reports what the page said about itself. Failed requests, status \
             codes and response bodies are {BROWSER_NETWORK}; slow rendering is \
             {BROWSER_PERF}.\n\
             - Each call returns the messages logged since the previous call and then \
             clears them, so call it right after the action you want to check. When \
             there are too many, the newest are kept and the first line says how many \
             older ones were dropped.\n\
             - Do NOT use {BROWSER_EVALUATE} to scrape `console` by hand — messages \
             from before your script ran are already gone by then."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NoInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.console")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, _input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        match ctx.browser.console().await {
            Ok(logs) if logs.is_empty() => {
                ToolOutcome::ok_text("上次读取之后 console 没有新消息，没有报错。")
            }
            Ok(logs) => ToolOutcome::ok_text(logs.join("\n")),
            Err(e) => ToolOutcome::failed(unavailable_hint(&e)),
        }
    }
}

// ── 性能 ──────────────────────────────────────────────

/// 在页面里跑的性能采集脚本。读导航计时 + 用 buffered PerformanceObserver
/// 收 LCP/CLS，短暂观察一小段再返回。
///
/// `[约束]` 全程 try/catch 包住:老页面、非常规文档可能没有某些 entry 类型，
/// 缺哪个就少哪个字段，绝不能让整段脚本抛异常 —— 那会被 evaluate 当成
/// "模型脚本写错了"抛回来，而这脚本是我们自己发的。
///
/// LCP/CLS 只有 PerformanceObserver 的 `buffered: true` 能把加载期间already
/// 发生的补报回来;`getEntriesByType` 对这两类拿不全。观察窗 600ms 是在
/// "等 LCP 稳定"和"别让工具卡太久"之间取的折中（evaluate 有 5s 上限兜底）。
const PERF_SCRIPT: &str = r#"(async () => {
    const out = {};
    try {
        const nav = performance.getEntriesByType('navigation')[0];
        if (nav) {
            out.ttfb_ms = Math.round(nav.responseStart);
            out.dcl_ms = Math.round(nav.domContentLoadedEventEnd);
            out.load_ms = Math.round(nav.loadEventEnd);
            out.transfer_bytes = nav.transferSize || 0;
        }
    } catch (e) {}
    try {
        const fcp = performance.getEntriesByName('first-contentful-paint')[0];
        if (fcp) out.fcp_ms = Math.round(fcp.startTime);
    } catch (e) {}
    await new Promise(resolve => {
        let lcp = 0, cls = 0;
        const obs = [];
        try {
            const lo = new PerformanceObserver(l => { for (const e of l.getEntries()) lcp = Math.max(lcp, e.startTime); });
            lo.observe({ type: 'largest-contentful-paint', buffered: true });
            obs.push(lo);
        } catch (e) {}
        try {
            const co = new PerformanceObserver(l => { for (const e of l.getEntries()) if (!e.hadRecentInput) cls += e.value; });
            co.observe({ type: 'layout-shift', buffered: true });
            obs.push(co);
        } catch (e) {}
        setTimeout(() => {
            obs.forEach(o => { try { o.disconnect(); } catch (e) {} });
            if (lcp) out.lcp_ms = Math.round(lcp);
            out.cls = Math.round(cls * 1000) / 1000;
            resolve();
        }, 600);
    });
    try {
        const res = performance.getEntriesByType('resource');
        out.resource_count = res.length;
        out.slowest = res.map(r => ({ url: r.name, ms: Math.round(r.duration), bytes: r.transferSize || 0 }))
            .sort((a, b) => b.ms - a.ms).slice(0, 5);
    } catch (e) {}
    return out;
})()"#;

pub struct BrowserPerf;

#[async_trait::async_trait]
impl Tool for BrowserPerf {
    fn name(&self) -> &'static str {
        BROWSER_PERF
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Measures the current page's performance: Core Web Vitals (LCP, CLS, FCP) \
             plus TTFB, DOM-ready, load time, bytes transferred and the slowest \
             resources, each with a good / needs-improvement / poor rating. Observes \
             for about 0.6s before returning.\n\
             \n\
             - Start here when the user says the page is slow or janky: it tells you \
             whether the problem is loading, rendering, or one heavy resource, before \
             you guess.\n\
             - It measures one load of one page. Do NOT use it to compare two code \
             versions without reloading in between, and do not treat a single run as \
             proof — numbers move between runs.\n\
             - For per-request timing and payload sizes use {BROWSER_NETWORK}; to hand \
             a full trace to a human use {BROWSER_HAR}."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NoInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.perf")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 只读性能计数器，不改页面。
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, _input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        match ctx.browser.evaluate(PERF_SCRIPT).await {
            Ok(raw) => ToolOutcome::ok_text(format_perf(&raw)),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

/// 把性能脚本回来的 JSON 整形成给模型的报告。解析不了就原样返回 ——
/// 那通常意味着页面还没加载，原文本身已经说明问题。
fn format_perf(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return format!("性能数据：{raw}");
    };
    let ms = |k: &str| v.get(k).and_then(serde_json::Value::as_f64);
    let mut lines = vec!["页面性能（观察约 0.6s）：".to_owned()];

    // Core Web Vitals 带评级。阈值用 web.dev 的通行标准。
    if let Some(lcp) = ms("lcp_ms") {
        lines.push(format!("LCP  {lcp:.0} ms  {}", rate(lcp, 2500.0, 4000.0)));
    }
    if let Some(cls) = ms("cls") {
        lines.push(format!("CLS  {cls:.3}  {}", rate(cls, 0.1, 0.25)));
    }
    if let Some(fcp) = ms("fcp_ms") {
        lines.push(format!("FCP  {fcp:.0} ms  {}", rate(fcp, 1800.0, 3000.0)));
    }
    if let Some(ttfb) = ms("ttfb_ms") {
        lines.push(format!("TTFB {ttfb:.0} ms  {}", rate(ttfb, 800.0, 1800.0)));
    }
    if let Some(dcl) = ms("dcl_ms") {
        lines.push(format!("DOMContentLoaded {dcl:.0} ms"));
    }
    if let Some(load) = ms("load_ms") {
        lines.push(format!("load {load:.0} ms"));
    }
    if let (Some(bytes), Some(count)) = (ms("transfer_bytes"), ms("resource_count")) {
        lines.push(format!(
            "传输 {} KB，资源 {count:.0} 个",
            (bytes / 1024.0).round() as i64
        ));
    }

    if let Some(slowest) = v.get("slowest").and_then(serde_json::Value::as_array) {
        let rows: Vec<String> = slowest
            .iter()
            .filter_map(|r| {
                let url = r.get("url").and_then(serde_json::Value::as_str)?;
                let ms = r
                    .get("ms")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0);
                let kb = r
                    .get("bytes")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0)
                    / 1024.0;
                Some(format!("  {ms:.0} ms  {kb:.0} KB  {url}"))
            })
            .collect();
        if !rows.is_empty() {
            lines.push("最慢资源：".to_owned());
            lines.extend(rows);
        }
    }

    if lines.len() == 1 {
        // 一个指标都没取到:多半是还没导航，或页面不支持 Performance API。
        return format!("没取到性能指标。可能页面还没加载完，或者不是常规网页。原始数据：{raw}");
    }
    lines.join("\n")
}

/// 一个指标落在"好 / 一般 / 差"哪一档。`good` 和 `poor` 是两条阈值线，
/// 越小越好（LCP/CLS/FCP/TTFB 都是这个方向）。
fn rate(value: f64, good: f64, poor: f64) -> &'static str {
    if value <= good {
        "良好"
    } else if value <= poor {
        "一般"
    } else {
        "差"
    }
}

// ── 源码映射 ──────────────────────────────────────────

/// 只定位一个元素的入参（ref/selector/text 三选一），不带别的动作字段。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct LocateInput {
    /// 元素编号，来自 BrowserSnapshot 行首的 [n]。
    #[serde(default)]
    r#ref: Option<u32>,
    /// CSS 选择器。
    #[serde(default)]
    selector: Option<String>,
    /// 可见文本。
    #[serde(default)]
    text: Option<String>,
}

pub struct BrowserSourceOf;

#[async_trait::async_trait]
impl Tool for BrowserSourceOf {
    fn name(&self) -> &'static str {
        BROWSER_SOURCE_OF
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Maps an element on the page back to source: component name plus file:line. \
             Target it the same way as {BROWSER_CLICK} — exactly one of `ref` (the `[n]` \
             from {BROWSER_SNAPSHOT}), `selector`, or `text`.\n\
             \n\
             - Use it the moment the user points at something on screen and says \
             \"change this\". It beats guessing which component renders that text.\n\
             - Only development builds (React/Vue dev) keep source locations. In a \
             production build the debug info is stripped, so expect a component name or \
             an explicit \"not available\" — do NOT report a guessed path as if it were \
             the answer.\n\
             - When it comes back empty, fall back to searching the repository for the \
             visible string rather than clicking around the page for more clues."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(LocateInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match target_from_input(input) {
            Some(t) => ui_text!("tools.browser.sourceOf", target = target_arg(&t)),
            None => ui_text!("tools.browser.source"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        require_target(input)
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(t) = target_from_input(&input) else {
            return ToolOutcome::failed("要查哪个元素:给 ref、selector 或 text 之一。");
        };
        match ctx.browser.source_of(t).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 旁观另一个标签页 ─────────────────────────────────────

/// 读另一个标签页的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ReadTabInput {
    /// 要读的标签页号，来自 BrowserTabs 的 list。
    tab: u32,
    /// 长页面看第几页，从 1 起。不给是第 1 页。
    #[serde(default)]
    page: Option<u32>,
}

pub struct BrowserReadTab;

#[async_trait::async_trait]
impl Tool for BrowserReadTab {
    fn name(&self) -> &'static str {
        BROWSER_READ_TAB
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Reads the structure of another tab WITHOUT switching away from the one the \
             user is looking at. `tab` is the tab number from {BROWSER_TABS} `list`.\n\
             \n\
             - Use it to research or compare several pages side by side while leaving \
             the active tab where it is.\n\
             - It returns a text snapshot with NO clickable refs. To actually interact \
             with that page, switch to it with {BROWSER_TABS} first: clicks and typing \
             only ever apply to the active tab, which is the contract that keeps you and \
             the user looking at the same thing.\n\
             - For the tab that is already active, use {BROWSER_SNAPSHOT} — it gives you \
             refs and this one does not.\n\
             - A long page comes in pages; the last line says how many, and `page` fetches \
             the next one."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ReadTabInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match input.get("tab").and_then(serde_json::Value::as_u64) {
            Some(n) => ui_text!("tools.browser.tabSnapshot", tab = n),
            None => ui_text!("tools.browser.tabSnapshotAny"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("tab").and_then(serde_json::Value::as_u64) {
            Some(_) => Ok(()),
            None => Err(ValidationError::rejected("缺少标签页号 tab。")),
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(tab) = input
            .get("tab")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return ToolOutcome::failed("缺少标签页号 tab。");
        };
        match ctx.browser.snapshot_tab(tab, page_arg(&input)).await {
            Ok(s) if s.trim().is_empty() => {
                ToolOutcome::ok_text(format!("标签页 [{tab}] 上没有可识别的结构。"))
            }
            Ok(s) => ToolOutcome::ok_text(format!("标签页 [{tab}]（旁观，未切走当前页）：\n{s}")),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 导出 HAR ──────────────────────────────────────────

pub struct BrowserHar;

#[async_trait::async_trait]
impl Tool for BrowserHar {
    fn name(&self) -> &'static str {
        BROWSER_HAR
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Exports the captured network requests as a HAR file (HTTP Archive), which \
             can be dropped into Chrome DevTools' Network panel (right click → Import \
             HAR) or any HAR viewer.\n\
             \n\
             - Contains method, URL, headers, status, size and timing for each request. \
             It does NOT contain response bodies — for one body use {BROWSER_NETWORK} \
             `detail`.\n\
             - Capture works the same way as {BROWSER_NETWORK}: call it once to start \
             accumulating, then reload or drive the page to generate traffic, then \
             export.\n\
             - This produces an artefact for a human to open. Do NOT use it to answer a \
             question yourself — {BROWSER_NETWORK} gives you the same data in a form you \
             can actually read."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NoInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.har")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, _input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let har = match ctx.browser.network(NetQuery::Har).await {
            Ok(h) => h,
            Err(e) => return ToolOutcome::failed(interact_hint(e)),
        };
        // 数一下条数:0 条多半是刚开始累积，别写一个空文件误导用户。
        let count = serde_json::from_str::<serde_json::Value>(&har)
            .ok()
            .and_then(|v| v["log"]["entries"].as_array().map(Vec::len))
            .unwrap_or(0);
        if count == 0 {
            return ToolOutcome::ok_text(
                "还没抓到网络请求。先调一次这个工具开始累积，再刷新或操作页面\
                 产生流量，然后再导出。",
            );
        }

        let path = ctx
            .artifacts_dir
            .join(format!("network-{}.har", ctx.tool_use_id.as_str()));
        match ctx.fs.write(&path, har.as_bytes()).await {
            Ok(()) => ToolOutcome::ok_text(format!(
                "已导出 {count} 条请求到 {}\n用 Chrome DevTools 的 Network 面板\
                 （右键 → Import HAR）或任何 HAR 查看器打开分析。",
                path.display()
            )),
            // 写不进也别把整条 HAR 塞进上下文（可能几百 KB）——如实说写失败。
            Err(e) => ToolOutcome::failed(format!("抓到了 {count} 条请求，但写 HAR 文件失败：{e}")),
        }
    }
}

// ── 点击 ──────────────────────────────────────────────

/// 点击的入参。三种定位方式给一个即可（优先级 ref > selector > text）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ClickInput {
    /// 元素编号，即 BrowserSnapshot 输出里行首的 [n]。最省 token。
    #[serde(default)]
    r#ref: Option<u32>,
    /// CSS 选择器，如 `#login` 或 `button.primary`。跨快照稳定。
    #[serde(default)]
    selector: Option<String>,
    /// 可见文本，如 `登录`。找包含这段文字的最贴切的可点击元素。
    #[serde(default)]
    text: Option<String>,
    /// 双击（选词、展开这类默认行为）。默认单击。
    #[serde(default)]
    double: bool,
    /// 右键（触发页面的上下文菜单）。默认左键。
    #[serde(default)]
    right: bool,
    /// 动作后等这个条件成立再返回，省一次单独的 BrowserWaitFor。
    #[serde(default)]
    then_wait: Option<ThenWait>,
    /// 动作后顺带回看页面，省一次单独的快照调用：`"snapshot"` 附页面结构、
    /// `"view"` 附带编号框的视口截图，默认只回一句结果。
    #[serde(default)]
    observe: Option<String>,
}

/// 交互工具可选的"动作后等待"条件。字段和 BrowserWaitFor 一致，恰好给一个。
///
/// 嵌在动作入参里，是为了把"点完 → 等结果渲染出来"合成一次调用 ——
/// 否则模型点一下、再单独 BrowserWaitFor 一次，凭空多一个回合。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ThenWait {
    /// 等这个 CSS 选择器匹配到元素（出现）。
    #[serde(default)]
    selector: Option<String>,
    /// 等这个 CSS 选择器不再匹配（消失）。
    #[serde(default)]
    selector_gone: Option<String>,
    /// 等页面里出现这段可见文本。
    #[serde(default)]
    text: Option<String>,
    /// 等当前地址包含这个子串。
    #[serde(default)]
    url_contains: Option<String>,
    /// 等网络空闲（SPA 数据加载完）。
    #[serde(default)]
    network_idle: bool,
    /// 最多等多少毫秒。默认 10000。
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub struct BrowserClick;

#[async_trait::async_trait]
impl Tool for BrowserClick {
    fn name(&self) -> &'static str {
        BROWSER_CLICK
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Clicks an element. Give exactly one target: `ref` (the `[n]` from \
             {BROWSER_SNAPSHOT}, cheapest and least ambiguous), `selector` (CSS), or \
             `text` (visible text).\n\
             \n\
             - `double: true` double-clicks, `right: true` opens the context menu. \
             Off-screen targets are scrolled into view automatically, so there is no \
             need to {BROWSER_SCROLL} first.\n\
             - A click usually triggers a load or a navigation. Pass `then_wait` (a \
             condition to wait for) and `observe` (\"snapshot\" for structure, \"view\" \
             for a boxed screenshot) in the SAME call instead of following up with \
             separate wait and snapshot calls. One call instead of three.\n\
             - When a `ref` is reported stale, take a fresh {BROWSER_SNAPSHOT} or switch \
             to `selector`/`text`. Do NOT retry the same number.\n\
             - To fill a field use {BROWSER_TYPE}, for a `<select>` use \
             {BROWSER_SELECT}, and for a whole form use {BROWSER_FILL_FORM} — clicking \
             each field first is wasted round trips.\n\
             - When you already know the next few actions (open a menu, then pick an \
             item; close a dialog, then click on), send them together with \
             {BROWSER_STEPS} — one call instead of one per action.\n\
             - NEVER simulate a click through {BROWSER_EVALUATE} (`el.click()`). It \
             skips the real event sequence, so hover state, focus and framework \
             handlers behave differently from a user's click."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ClickInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let double = input.get("double").and_then(serde_json::Value::as_bool) == Some(true);
        let right = input.get("right").and_then(serde_json::Value::as_bool) == Some(true);
        match (target_from_input(input), double, right) {
            (Some(t), true, _) => ui_text!("tools.browser.doubleClick", target = target_arg(&t)),
            (Some(t), _, true) => ui_text!("tools.browser.rightClick", target = target_arg(&t)),
            (Some(t), _, _) => ui_text!("tools.browser.click", target = target_arg(&t)),
            (None, true, _) => ui_text!("tools.browser.doubleClickAny"),
            (None, _, true) => ui_text!("tools.browser.rightClickAny"),
            (None, _, _) => ui_text!("tools.browser.clickAny"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 点击会触发页面脚本、提交表单、发请求。和导航同理，
        // 并发跑两次点击的结果无法预测。
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        require_target(input)
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        interact_consent(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(t) = target_from_input(&input) else {
            return ToolOutcome::failed("要点哪个:给 ref、selector 或 text 之一。");
        };
        let double = input.get("double").and_then(serde_json::Value::as_bool) == Some(true);
        let right = input.get("right").and_then(serde_json::Value::as_bool) == Some(true);
        let result = if double {
            ctx.browser.act(Action::DoubleClick(t)).await
        } else if right {
            ctx.browser.act(Action::RightClick(t)).await
        } else {
            ctx.browser.click(t).await
        };
        match result {
            Ok(msg) => finish_interaction(&ctx, &input, msg).await,
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 输入文本 ──────────────────────────────────────────

/// 填文本的入参。定位方式给一个（ref/selector/text），外加要填的内容。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct TypeInput {
    /// 目标输入框编号，来自 BrowserSnapshot 行首的 [n]。
    #[serde(default)]
    r#ref: Option<u32>,
    /// 目标输入框的 CSS 选择器。
    #[serde(default)]
    selector: Option<String>,
    /// 目标输入框附近的可见文本（如占位符、标签文字）。
    #[serde(default, rename = "target_text")]
    target_text: Option<String>,
    /// 要输入的文本。会替换框里原有的内容。
    text: String,
    /// 输入完是否按回车（提交表单、触发搜索）。默认不按。
    #[serde(default)]
    submit: bool,
    /// 输入后等这个条件成立再返回，省一次单独的 BrowserWaitFor。
    #[serde(default)]
    then_wait: Option<ThenWait>,
    /// 输入后顺带回看页面：`"snapshot"` 附页面结构、`"view"` 附带编号框的
    /// 视口截图，默认只回一句结果。
    #[serde(default)]
    observe: Option<String>,
}

pub struct BrowserType;

#[async_trait::async_trait]
impl Tool for BrowserType {
    fn name(&self) -> &'static str {
        BROWSER_TYPE
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Types text into an input: focuses it and replaces whatever was there. Give \
             exactly one target: `ref` (the `[n]` from {BROWSER_SNAPSHOT}), `selector` \
             (CSS), or `target_text` (visible text near the field).\n\
             \n\
             - `submit: true` presses Enter afterwards, which saves a call on search \
             boxes and single-field forms.\n\
             - When submitting triggers a search or a navigation, pass `then_wait` \
             (result visible, or network idle) and `observe` (\"view\" / \"snapshot\") in \
             the same call to get the result page back immediately.\n\
             - Filling two or more fields is {BROWSER_FILL_FORM}, not repeated \
             {BROWSER_TYPE}. Dropdowns are {BROWSER_SELECT}; file inputs are \
             {BROWSER_UPLOAD}; single keystrokes and shortcuts are {BROWSER_KEY}.\n\
             - Targeting something that is not an input fails with a clear error — \
             re-snapshot rather than retrying the same target.\n\
             - NEVER set a value through {BROWSER_EVALUATE}. Assigning `input.value` \
             fires no input event, so React and Vue never see the change and the form \
             submits empty.\n\
             {ENV_FILL_PROMPT}"
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(TypeInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let text = input.get("text").and_then(|v| v.as_str()).unwrap_or("...");
        let mut short: String = text.chars().take(30).collect();
        if text.chars().count() > 30 {
            short.push('…');
        }
        match type_target(input) {
            Some(t) => ui_text!(
                "tools.browser.typeInto",
                target = target_arg(&t),
                text = short
            ),
            None => ui_text!("tools.browser.type", text = short),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        if type_target(input).is_none() {
            return Err(ValidationError::rejected(
                "要填哪个输入框:给 ref、selector 或 target_text 之一。",
            ));
        }
        if input.get("text").and_then(|v| v.as_str()).is_none() {
            return Err(ValidationError::rejected("缺少要输入的 text。"));
        }
        check_env_ref_names(input)?;
        precheck_page(ctx, &input_env_refs(input)).await
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        env_fill_consent(input, ctx).unwrap_or_else(|| interact_consent(ctx))
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(t) = type_target(&input) else {
            return ToolOutcome::failed("要填哪个输入框:给 ref、selector 或 target_text 之一。");
        };
        let mut used = Vec::new();
        let raw = input
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let text = match crate::secrets::expand(&ctx, raw, None, &mut used).await {
            Ok(t) => t,
            Err(hint) => return ToolOutcome::failed(hint),
        };
        let submit = input
            .get("submit")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let scopes = crate::secrets::scopes_for_host(&used);
        let outcome = match type_value(&ctx, t, &text, submit, scopes).await {
            Ok(msg) => finish_interaction(&ctx, &input, msg).await,
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        };
        crate::secrets::scrub_outcome(outcome, &used)
    }
}

/// BrowserType 的定位:和点击同一套三选一，只是文本字段叫 `target_text`
/// （`text` 已经用来装"要输入的内容"了，不能撞名）。
fn type_target(input: &serde_json::Value) -> Option<Target> {
    if let Some(n) = input
        .get("ref")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    {
        return Some(Target::Ref(n));
    }
    if let Some(s) = input
        .get("selector")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(Target::Selector(s.to_owned()));
    }
    if let Some(t) = input
        .get("target_text")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
    {
        return Some(Target::Text(t.to_owned()));
    }
    None
}

// ── 填入环境变量 ──────────────────────────────────────
//
// 自动登录要把密码填进页面，但密码不能经过模型：模型在 BrowserType 的 `text`、
// BrowserFillForm 的 `value` 里写 `${env:NAME}`，工具在交给宿主前换成保险箱里的
// 值（先会话层、再「设置 → 环境变量」，见 `user_env::lookup`）。写法和解析规则
// 与 MCP 配置里的 `${env:NAME}` 是同一份（`riot_protocol::secret`）。模型的输入、
// transcript、工具卡片里都只有名字。

/// BrowserType / BrowserFillForm 的说明里共用的一段。
const ENV_FILL_PROMPT: &str = "- Passwords, account names, tokens and other secrets — the ones \
     the user saved in Settings → Environment Variables, and the ones you stored earlier in this \
     session with `save_as`: write `${env:NAME}` in place of the value (the whole value, or part \
     of it like `${env:CORP_USER}@corp.com`). Riot fills in the real value; you never see it, and \
     the user is asked to confirm. A stored value may only go to the sites its scope allows; \
     outside that it is refused — do not try another way. If the variable is missing, call \
     RequestEnv first. NEVER ask the user to paste a password into the conversation.";

/// 一次调用里所有要填的文本（BrowserType 的 `text`、BrowserFillForm 每个字段的
/// `value`）引用到的变量名，去重。合不合法都算（校验要用）。
fn input_env_refs(input: &serde_json::Value) -> Vec<String> {
    let texts = input
        .get("text")
        .and_then(|v| v.as_str())
        .into_iter()
        .chain(
            input
                .get("fields")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|f| f.get("value").and_then(|v| v.as_str())),
        );
    let mut names: Vec<String> = Vec::new();
    for t in texts {
        for n in riot_protocol::secret::env_ref_names_raw(t) {
            if !names.iter().any(|x| x == n) {
                names.push(n.to_owned());
            }
        }
    }
    names
}

/// 一段文本里 `${env:…}` 的名字要合法。
fn check_ref_names(text: &str) -> Result<(), ValidationError> {
    for name in riot_protocol::secret::env_ref_names_raw(text) {
        if !riot_protocol::secret::valid_env_name(name) {
            return Err(ValidationError::rejected(format!(
                "`${{env:{name}}}` 里的变量名不合法：只能用字母、数字、下划线，且不能以数字开头。"
            )));
        }
    }
    Ok(())
}

/// `${env:…}` 里得是 shell 能引用的那种名字（和 RequestEnv、设置页同一条规则）。
fn check_env_ref_names(input: &serde_json::Value) -> Result<(), ValidationError> {
    for name in input_env_refs(input) {
        if !riot_protocol::secret::valid_env_name(&name) {
            return Err(ValidationError::rejected(format!(
                "`${{env:{name}}}` 里的变量名不合法：只能用字母、数字、下划线，且不能以数字开头。"
            )));
        }
    }
    Ok(())
}

/// 要送到当前页面的值，先按当前页面的 host 预检范围 —— 越界的在问用户之前就
/// 拒掉，而不是让用户点完允许再失败。这只是预检：宿主执行时按目标元素所在
/// frame 的 host 再核一遍，那才是边界。
async fn precheck_page(ctx: &ToolContext, names: &[String]) -> Result<(), ValidationError> {
    if names.is_empty() {
        return Ok(());
    }
    let host = riot_protocol::secret::url_host(&ctx.browser.current_url().await).unwrap_or_default();
    let dest = riot_protocol::secret::Destination::Web(host);
    for name in names {
        if let crate::user_env::Lookup::Found { scope, .. } =
            crate::user_env::lookup(ctx.session_id.as_str(), name)
            && !riot_protocol::secret::scope_allows(&scope, &dest)
        {
            return Err(ValidationError::rejected(crate::secrets::out_of_scope_hint(
                name, &scope, &dest,
            )));
        }
    }
    Ok(())
}

/// 往页面里输入一段可能带机密值的文本：用到了范围受限的值时走宿主复核的路径。
async fn type_value(
    ctx: &ToolContext,
    target: Target,
    text: &str,
    submit: bool,
    scopes: Vec<Vec<String>>,
) -> Result<String, InteractError> {
    if scopes.is_empty() {
        ctx.browser.type_text(target, text, submit).await
    } else {
        ctx.browser.type_guarded(target, text, submit, scopes).await
    }
}

/// 要把保险箱里的值填进页面：凭证类确认（见 [`crate::secrets::consent`]）。
///
/// `[约束]` 理由是安全检查而不是 `Consent`。页面内容可能是提示注入，
/// 能让模型把 `${env:BANK_PASSWORD}` 填进攻击者页面上的一个普通文本框 ——
/// 「自动」和之前点过的"总是允许操作页面"都不能替用户答应这件事，只有
/// 「全部放行」（用户明示交出一切，定时任务无人值守就是这一档）才放行。
/// 范围不限的值（设置层默认）也不给「总是允许」。
fn env_fill_consent(
    input: &serde_json::Value,
    ctx: &PermissionContext,
) -> Option<PermissionResult> {
    let names = input_env_refs(input);
    crate::secrets::consent(
        &names,
        "web",
        ui_text!("tools.ask.secret.web", names = names.join(", ")),
        ctx,
        true,
    )
}

// ── 填表 ──────────────────────────────────────────────

/// 表单一个字段的入参:定位（ref/selector/target_text，同 BrowserType）+ 值。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct FormFieldInput {
    /// 字段编号，来自 BrowserSnapshot 行首的 [n]。
    #[serde(default)]
    r#ref: Option<u32>,
    /// 字段的 CSS 选择器。
    #[serde(default)]
    selector: Option<String>,
    /// 字段附近的可见文字（标签、占位符）。
    #[serde(default)]
    target_text: Option<String>,
    /// 要填入这个字段的值。会替换原有内容。
    value: String,
}

/// 提交目标:点它来提交表单（ref/selector/text 三选一，同 BrowserClick）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct SubmitTargetInput {
    #[serde(default)]
    r#ref: Option<u32>,
    #[serde(default)]
    selector: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

/// 填表的入参:一组字段，外加可选的提交目标与动作后等待/回看。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct FillFormInput {
    /// 要填的字段，按给出的顺序逐个填入。
    fields: Vec<FormFieldInput>,
    /// 全部填完后点这个元素提交（可选）。不给就只填不提交。
    #[serde(default)]
    submit: Option<SubmitTargetInput>,
    /// 提交后等这个条件成立再返回（配合 submit 用，等结果页）。
    #[serde(default)]
    then_wait: Option<ThenWait>,
    /// 提交后顺带回看：`"snapshot"` 附结构、`"view"` 附带框截图。
    #[serde(default)]
    observe: Option<String>,
}

pub struct BrowserFillForm;

#[async_trait::async_trait]
impl Tool for BrowserFillForm {
    fn name(&self) -> &'static str {
        BROWSER_FILL_FORM
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Fills a whole form in one call. Each entry in `fields` gives a target \
             (one of `ref` / `selector` / `target_text`) and a `value`; they are filled \
             in order.\n\
             \n\
             - Optional `submit` targets the submit button (`ref` / `selector` / \
             `text`) and clicks it once the fields are in. Add `then_wait` / `observe` \
             and a single call covers fill → submit → see the result page.\n\
             - ALWAYS prefer this over a sequence of {BROWSER_TYPE} calls for logins, \
             checkouts and search forms. Two fields already make it worth it.\n\
             - If a field fails, the error names which index broke and confirms the \
             earlier ones were filled. Re-send only the remaining fields; re-sending \
             everything can double-submit.\n\
             - It fills text inputs. Dropdowns still need {BROWSER_SELECT} and file \
             inputs still need {BROWSER_UPLOAD}.\n\
             {ENV_FILL_PROMPT}"
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(FillFormInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let n = input
            .get("fields")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        let submit = input.get("submit").is_some_and(|v| !v.is_null());
        if submit {
            ui_text!("tools.browser.fillSubmit", count = n)
        } else {
            ui_text!("tools.browser.fill", count = n)
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let Some(fields) = input.get("fields").and_then(|v| v.as_array()) else {
            return Err(ValidationError::rejected("缺少 fields。"));
        };
        if fields.is_empty() {
            return Err(ValidationError::rejected("fields 不能为空。"));
        }
        for (i, f) in fields.iter().enumerate() {
            if type_target(f).is_none() {
                return Err(ValidationError::rejected(format!(
                    "第 {} 个字段没给定位:ref / selector / target_text 之一。",
                    i + 1
                )));
            }
            if f.get("value").and_then(|v| v.as_str()).is_none() {
                return Err(ValidationError::rejected(format!(
                    "第 {} 个字段缺少 value。",
                    i + 1
                )));
            }
        }
        check_env_ref_names(input)?;
        precheck_page(ctx, &input_env_refs(input)).await
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        env_fill_consent(input, ctx).unwrap_or_else(|| interact_consent(ctx))
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let mut used = Vec::new();
        let outcome = self.fill(&input, &ctx, &mut used).await;
        crate::secrets::scrub_outcome(outcome, &used)
    }
}

impl BrowserFillForm {
    async fn fill(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
        used: &mut Vec<crate::secrets::Used>,
    ) -> ToolOutcome {
        let Some(fields) = input.get("fields").and_then(|v| v.as_array()) else {
            return ToolOutcome::failed("缺少 fields。");
        };

        // 变量先全部解析完再动页面：缺一个就一个字段都不填，免得留下半张表。
        let mut values = Vec::with_capacity(fields.len());
        for field in fields {
            let raw = field
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let mut field_used = Vec::new();
            match crate::secrets::expand(ctx, raw, None, &mut field_used).await {
                Ok(v) => values.push((v, crate::secrets::scopes_for_host(&field_used))),
                Err(hint) => return ToolOutcome::failed(hint),
            }
            used.extend(field_used);
        }

        let mut filled = 0usize;
        for (i, (field, (value, scopes))) in fields.iter().zip(values).enumerate() {
            let Some(t) = type_target(field) else {
                return ToolOutcome::failed(format!(
                    "第 {} 个字段没给定位:ref / selector / target_text 之一。",
                    i + 1
                ));
            };
            // 逐个字段都不 submit —— 中途按回车可能提前提交，把还没填的字段
            // 丢在半张表上。提交统一留到最后走 submit 目标。
            match type_value(ctx, t.clone(), &value, false, scopes).await {
                Ok(_) => filled += 1,
                Err(e) => {
                    // 如实报第几个坏了:前面几个已经填进页面了，模型需要知道
                    // 从哪接着来，而不是重填整张表。
                    return ToolOutcome::failed(format!(
                        "填到第 {} 个字段（{}）时失败：{}\n前 {} 个已填入。",
                        i + 1,
                        t.describe(),
                        interact_hint(e),
                        filled
                    ));
                }
            }
        }

        let mut msg = format!("已填写 {filled} 个字段");
        if let Some(submit) = input.get("submit").filter(|v| !v.is_null()) {
            match target_from_input(submit) {
                Some(t) => match ctx.browser.click(t.clone()).await {
                    Ok(m) => msg = format!("{msg}，并{m}"),
                    Err(e) => {
                        return ToolOutcome::failed(format!(
                            "{msg}，但提交（点击{}）失败：{}",
                            t.describe(),
                            interact_hint(e)
                        ));
                    }
                },
                None => {
                    return ToolOutcome::failed(format!(
                        "{msg}，但 submit 没给有效定位（ref / selector / text）。"
                    ));
                }
            }
        }

        finish_interaction(ctx, input, msg).await
    }
}

// ── 多步动作 ──────────────────────────────────────────
//
// 一次调用按顺序做好几步（点开菜单 → 点选项，填框 → 点按钮，关掉弹窗 → 继续）。
//
// 为什么要它：浏览器里每个动作本身只要几十到几百毫秒，慢的是模型 —— 一个动作
// 一次工具调用，就是一次带着整段会话的完整请求，几秒起步。模型其实常常已经
// 知道接下来三四步要点哪儿，只是一次只能交一步。这个工具让它一次交完。

/// 一次最多几步。
///
/// 再多的话后面几步多半指向前面动作还没渲染出来的东西，与其让它在第 15 步
/// 失败，不如逼模型在中途看一眼页面。
const MAX_STEPS: usize = 12;

/// 一步做什么。字段沿用对应的单步工具，模型已经会用的写法照搬过来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum StepAction {
    /// 同 BrowserClick。
    Click,
    /// 同 BrowserType。
    Type,
    /// 同 BrowserKey。
    Key,
    /// 同 BrowserSelect。
    Select,
    /// 同 BrowserHover。
    Hover,
    /// 同 BrowserScroll。
    Scroll,
    /// 同 BrowserWaitFor。
    Wait,
}

impl StepAction {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "click" => Self::Click,
            "type" => Self::Type,
            "key" => Self::Key,
            "select" => Self::Select,
            "hover" => Self::Hover,
            "scroll" => Self::Scroll,
            "wait" => Self::Wait,
            _ => return None,
        })
    }

    /// 这一步相当于哪个单步工具。用户给那个工具写的禁止 / 询问规则，
    /// 在这里一样生效。
    fn tool(self) -> &'static str {
        match self {
            Self::Click => BROWSER_CLICK,
            Self::Type => BROWSER_TYPE,
            Self::Key => BROWSER_KEY,
            Self::Select => BROWSER_SELECT,
            Self::Hover => BROWSER_HOVER,
            Self::Scroll => BROWSER_SCROLL,
            Self::Wait => BROWSER_WAIT_FOR,
        }
    }
}

/// 一步的入参：`action` 加上对应单步工具的字段，用不到的不填。
///
/// 摊平成一个对象而不是按 action 分成几种形状：带 oneOf 的 schema 有的模型
/// 服务不认。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct StepInput {
    /// 这一步做什么：click / type / key / select / hover / scroll / wait。
    action: StepAction,
    /// click / type / select / hover：元素编号，即 BrowserSnapshot 行首的 [n]。
    #[serde(default)]
    r#ref: Option<u32>,
    /// click / type / select / hover：目标的 CSS 选择器。
    /// wait：等这个选择器匹配到元素（出现）。
    #[serde(default)]
    selector: Option<String>,
    /// click / select / hover：目标的可见文本。
    /// type：要输入的内容（替换框里原有的）。
    /// wait：等页面出现这段文本。
    #[serde(default)]
    text: Option<String>,
    /// type：输入框附近的可见文本（占位符、标签），用来定位输入框。
    #[serde(default)]
    target_text: Option<String>,
    /// click：双击。
    #[serde(default)]
    double: bool,
    /// click：右键。
    #[serde(default)]
    right: bool,
    /// type：输入完按回车。
    #[serde(default)]
    submit: bool,
    /// key：要按的键或组合键，如 `Enter`、`Escape`、`Control+a`。
    #[serde(default)]
    key: Option<String>,
    /// select：要选的 option 值。
    #[serde(default)]
    value: Option<String>,
    /// scroll：垂直滚动距离（CSS 像素），正数向下。
    #[serde(default)]
    delta_y: Option<f64>,
    /// wait：等这个选择器不再匹配（消失）。
    #[serde(default)]
    selector_gone: Option<String>,
    /// wait：等当前地址包含这个子串。
    #[serde(default)]
    url_contains: Option<String>,
    /// wait：等网络空闲。
    #[serde(default)]
    network_idle: bool,
    /// wait：最多等多少毫秒。默认 10000。
    #[serde(default)]
    timeout_ms: Option<u64>,
}

/// 多步动作的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct StepsInput {
    /// 要做的动作，按顺序执行，遇到第一个失败就停。
    steps: Vec<StepInput>,
    /// 全部做完后等这个条件成立再返回。
    #[serde(default)]
    then_wait: Option<ThenWait>,
    /// 全部做完后顺带回看页面：`"snapshot"` 附页面结构、`"view"` 附带编号框
    /// 的视口截图。中途失败时只要给了它，就附一份当前页面结构。
    #[serde(default)]
    observe: Option<String>,
}

/// 解析好的一步。
#[derive(Debug, Clone, PartialEq)]
enum Step {
    Click { target: Target, double: bool, right: bool },
    Type { target: Target, text: String, submit: bool },
    Key(String),
    Select { target: Target, value: String },
    Hover(Target),
    Scroll(f64),
    Wait { cond: WaitCondition, timeout_ms: u64 },
}

impl Step {
    /// 解析一步。错误是给模型看的半句话，调用方加上"第几步"。
    fn parse(v: &serde_json::Value) -> Result<(StepAction, Self), String> {
        let action = v
            .get("action")
            .and_then(serde_json::Value::as_str)
            .and_then(StepAction::parse)
            .ok_or("action 要是 click / type / key / select / hover / scroll / wait 之一")?;
        let flag = |k: &str| v.get(k).and_then(serde_json::Value::as_bool) == Some(true);
        let text = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
        let need_target = || {
            target_from_input(v).ok_or("要指定元素：给 ref、selector 或 text 之一")
        };
        let step = match action {
            StepAction::Click => Step::Click {
                target: need_target()?,
                double: flag("double"),
                right: flag("right"),
            },
            StepAction::Type => Step::Type {
                target: type_target(v).ok_or("要填哪个输入框：给 ref、selector 或 target_text 之一")?,
                text: text("text").ok_or("缺少要输入的 text")?.to_owned(),
                submit: flag("submit"),
            },
            StepAction::Key => match text("key").map(str::trim) {
                Some(k) if !k.is_empty() => Step::Key(k.to_owned()),
                _ => return Err("缺少要按的 key".into()),
            },
            StepAction::Select => Step::Select {
                target: need_target()?,
                value: text("value").ok_or("缺少要选的 value")?.to_owned(),
            },
            StepAction::Hover => Step::Hover(need_target()?),
            StepAction::Scroll => match v.get("delta_y").and_then(serde_json::Value::as_f64) {
                Some(d) if d.is_finite() && d != 0.0 => Step::Scroll(d),
                _ => return Err("scroll 要给一个不为 0 的 delta_y".into()),
            },
            StepAction::Wait => Step::Wait {
                cond: wait_condition(v).ok_or(
                    "wait 要给一个条件：selector / selector_gone / text / url_contains / network_idle",
                )?,
                // 和 BrowserWaitFor 同一个默认值和上限。
                timeout_ms: v
                    .get("timeout_ms")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(10_000)
                    .min(120_000),
            },
        };
        Ok((action, step))
    }

    /// 失败时说"第 k 步（…）失败"里括号中的那半句。
    fn describe(&self) -> String {
        match self {
            Step::Click { target, double: true, .. } => format!("双击{}", target.describe()),
            Step::Click { target, right: true, .. } => format!("右键点{}", target.describe()),
            Step::Click { target, .. } => format!("点击{}", target.describe()),
            Step::Type { target, .. } => format!("在{}输入", target.describe()),
            Step::Key(k) => format!("按 {k}"),
            Step::Select { target, value } => format!("在{}选 {value}", target.describe()),
            Step::Hover(target) => format!("悬停到{}", target.describe()),
            Step::Scroll(dy) => format!("滚动 {dy:.0}px"),
            Step::Wait { .. } => "等待条件".to_owned(),
        }
    }
}

/// 读出全部步骤。任何一步不合法都整体拒绝 —— 页面一下都不动。
fn parse_steps(input: &serde_json::Value) -> Result<Vec<(StepAction, Step)>, String> {
    let steps = input
        .get("steps")
        .and_then(serde_json::Value::as_array)
        .ok_or("缺少 steps。")?;
    if steps.is_empty() {
        return Err("steps 不能为空。".into());
    }
    if steps.len() > MAX_STEPS {
        return Err(format!(
            "一次最多 {MAX_STEPS} 步，这里有 {} 步。先做前面几步，看过页面再接着来。",
            steps.len()
        ));
    }
    steps
        .iter()
        .enumerate()
        .map(|(i, s)| Step::parse(s).map_err(|e| format!("第 {} 步：{e}。", i + 1)))
        .collect()
}

/// 各个 type 步要输入的文本（检查 `${env:…}` 用）。
fn steps_typed_texts(input: &serde_json::Value) -> Vec<&str> {
    input
        .get("steps")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.get("action").and_then(serde_json::Value::as_str) == Some("type"))
        .filter_map(|s| s.get("text").and_then(serde_json::Value::as_str))
        .collect()
}

/// type 步里引用到的变量名，去重。
fn steps_env_refs(input: &serde_json::Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for t in steps_typed_texts(input) {
        for n in riot_protocol::secret::env_ref_names_raw(t) {
            if !names.iter().any(|x| x == n) {
                names.push(n.to_owned());
            }
        }
    }
    names
}

pub struct BrowserSteps;

#[async_trait::async_trait]
impl Tool for BrowserSteps {
    fn name(&self) -> &'static str {
        BROWSER_STEPS
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Runs several page actions in order, in one call: click, type, key, select, \
             hover, scroll, wait. Every tool call is a full round trip to you that takes \
             seconds, while a page action takes milliseconds — so whenever you already know \
             the next few actions (open a menu and pick an item, fill a field and press a \
             button, close a dialog and carry on), send them together here instead of one \
             call each.\n\
             \n\
             - Each entry in `steps` is an `action` plus the fields of the matching \
             single-action tool: click → `ref` / `selector` / `text` (+ `double`, `right`); \
             type → `ref` / `selector` / `target_text`, `text`, `submit`; key → `key`; \
             select → target + `value`; hover → target; scroll → `delta_y`; wait → one of \
             `selector` / `selector_gone` / `text` / `url_contains` / `network_idle` \
             (+ `timeout_ms`).\n\
             - Steps run strictly in order and stop at the first failure. The result says \
             which step failed, which were done and which were not run. Continue from the \
             failed step; NEVER re-send the steps that were done — that can submit twice.\n\
             - `ref` numbers come from the last {BROWSER_SNAPSHOT}. A step that changes the \
             page (a navigation, a dialog closing, a list re-rendering) can make later refs \
             stale. After such a step, target the rest by `selector` or `text`, put a `wait` \
             step in between, or end the batch there and look first.\n\
             - `then_wait` and `observe` apply once, after the last step. Pass `observe` to \
             see the outcome without another call; if a step fails, a fresh page structure \
             is attached as well so you can carry on right away.\n\
             - At most {MAX_STEPS} steps. Opening a new URL is not a step: that is \
             {BROWSER_NAVIGATE}.\n\
             {ENV_FILL_PROMPT}"
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(StepsInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let n = input
            .get("steps")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        ui_text!("tools.browser.steps", count = n)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        parse_steps(input).map_err(ValidationError::rejected)?;
        for t in steps_typed_texts(input) {
            check_ref_names(t)?;
        }
        precheck_page(ctx, &steps_env_refs(input)).await
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        let names = steps_env_refs(input);
        if let Some(r) = crate::secrets::consent(
            &names,
            "web",
            ui_text!("tools.ask.secret.web", names = names.join(", ")),
            ctx,
            true,
        ) {
            return r;
        }
        steps_rules_verdict(input, ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let mut used = Vec::new();
        let outcome = self.run(&input, &ctx, &mut used).await;
        crate::secrets::scrub_outcome(outcome, &used)
    }
}

/// 多步动作的权限：每一步按它对应的单步工具算。
///
/// `[约束]` 用户给单步工具写的规则必须照样生效。用户写了"禁止 BrowserType"，
/// 模型换个工具一次交五步就能绕过去的话，那条规则就形同虚设。
///
/// - 任何一步的单步工具有整工具 deny 规则 → 拒。
/// - 有 ask 规则 → 问，理由是规则（「自动」压不过）。
/// - 每一步都有 allow 规则 → 放行，和挨个调单步工具的结果一样。
/// - 只有滚动和等待 → 放行（那两个工具本来就免确认）。
/// - 其余是一次和点击相同的例行确认，"总是允许"连同点击、输入一起记住。
fn steps_rules_verdict(input: &serde_json::Value, ctx: &PermissionContext) -> PermissionResult {
    let Ok(steps) = parse_steps(input) else {
        // 校验在前面已经拦了；走到这里按最严的例行确认处理。
        return interact_consent(ctx);
    };
    let mut tools: Vec<&'static str> = Vec::new();
    for (action, _) in &steps {
        if !tools.contains(&action.tool()) {
            tools.push(action.tool());
        }
    }

    let rules = RuleSet::new(ctx.rules.clone());
    for t in &tools {
        if let Some(r) = rules.tool_rule(t, RuleDecision::Deny) {
            return PermissionResult::Deny {
                message: format!("`{t}` 被规则禁用，多步动作里也不能做这一步"),
                reason: DecisionReason::Rule {
                    source: r.source,
                    pattern: (*t).to_owned(),
                },
            };
        }
    }
    for t in &tools {
        if let Some(r) = rules.tool_rule(t, RuleDecision::Ask) {
            return PermissionResult::Ask {
                message: ui_text!("tools.ask.browser.interact"),
                suggestions: Vec::new(),
                reason: DecisionReason::Rule {
                    source: r.source,
                    pattern: (*t).to_owned(),
                },
            };
        }
    }

    // 规划中要动手的一律交给决策链拒，不在这儿抢答（同 interact_consent）。
    let acts = tools
        .iter()
        .any(|t| *t != BROWSER_SCROLL && *t != BROWSER_WAIT_FOR);
    if ctx.is_planning() && acts {
        return PermissionResult::Passthrough;
    }
    if !acts {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Preapproved {
                what: "滚动、等待当前页面".into(),
            },
        };
    }
    let all_allowed = tools.iter().all(|t| {
        *t == BROWSER_SCROLL
            || *t == BROWSER_WAIT_FOR
            || rules.tool_rule(t, RuleDecision::Allow).is_some()
    });
    if all_allowed
        && let Some(r) = tools
            .iter()
            .find_map(|t| rules.tool_rule(t, RuleDecision::Allow))
    {
        return PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Rule {
                source: r.source,
                pattern: r.tool.clone(),
            },
        };
    }
    interact_consent(ctx)
}

impl BrowserSteps {
    async fn run(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
        used: &mut Vec<crate::secrets::Used>,
    ) -> ToolOutcome {
        let steps = match parse_steps(input) {
            Ok(s) => s,
            Err(e) => return ToolOutcome::failed(e),
        };

        // 变量先全部换好再动页面：缺一个就一步都不做，免得做到一半停在那儿。
        let mut scopes = Vec::with_capacity(steps.len());
        let mut steps: Vec<Step> = steps.into_iter().map(|(_, s)| s).collect();
        for step in &mut steps {
            let mut step_used = Vec::new();
            if let Step::Type { text, .. } = step {
                match crate::secrets::expand(ctx, text, None, &mut step_used).await {
                    Ok(v) => *text = v,
                    Err(hint) => return ToolOutcome::failed(hint),
                }
            }
            scopes.push(crate::secrets::scopes_for_host(&step_used));
            used.extend(step_used);
        }

        let total = steps.len();
        let mut done: Vec<String> = Vec::with_capacity(total);
        for (i, (step, scopes)) in steps.into_iter().zip(scopes).enumerate() {
            // 用户在两步之间按了停：后面的不做了。
            if ctx.cancel.is_cancelled() {
                return ToolOutcome::failed(format!(
                    "已取消，{}没有执行。\n{}",
                    step_range(i + 1, total),
                    done_list(&done)
                ));
            }
            let what = step.describe();
            let result = match step {
                Step::Click { target, double: true, .. } => {
                    ctx.browser.act(Action::DoubleClick(target)).await
                }
                Step::Click { target, right: true, .. } => {
                    ctx.browser.act(Action::RightClick(target)).await
                }
                Step::Click { target, .. } => ctx.browser.click(target).await,
                Step::Type { target, text, submit } => {
                    type_value(ctx, target, &text, submit, scopes).await
                }
                Step::Key(k) if is_chord(&k) => ctx.browser.act(Action::KeyChord(k)).await,
                Step::Key(k) => ctx.browser.press_key(&k).await,
                Step::Select { target, value } => {
                    ctx.browser
                        .act(Action::SelectOption { target, value })
                        .await
                }
                Step::Hover(target) => ctx.browser.act(Action::Hover(target)).await,
                Step::Scroll(dy) => ctx.browser.scroll(dy).await,
                Step::Wait { cond, timeout_ms } => ctx.browser.wait_for(cond, timeout_ms).await,
            };
            match result {
                Ok(msg) => done.push(msg),
                Err(e) => return step_failed(ctx, input, i, total, &what, e, &done).await,
            }
        }

        let msg = format!("已按顺序做完 {total} 步：\n{}", numbered(&done));
        finish_interaction(ctx, input, msg).await
    }
}

/// 第 `i` 步（从 0 数）失败了：说清楚哪步坏了、哪些做了、哪些没做。
///
/// 给了 `observe` 的话顺带附一份当前页面结构 —— 失败之后模型反正要重新看
/// 页面才能接着来，在这里一并给，省掉那一次调用。浏览器整个不可用时就不看了。
async fn step_failed(
    ctx: &ToolContext,
    input: &serde_json::Value,
    i: usize,
    total: usize,
    what: &str,
    e: InteractError,
    done: &[String],
) -> ToolOutcome {
    let unavailable = matches!(e, InteractError::Unavailable(_));
    let mut msg = format!("第 {} 步（{what}）失败：{}", i + 1, interact_hint(e));
    if !done.is_empty() {
        msg = format!("{msg}\n\n{}", done_list(done));
    }
    if i + 1 < total {
        msg = format!(
            "{msg}\n{}没有执行。从第 {} 步接着来，不要重做已经完成的步骤。",
            step_range(i + 2, total),
            i + 1
        );
    }
    if !unavailable && observe_mode(input) != Observe::None {
        match ctx.browser.snapshot(None).await {
            Ok(s) if !s.trim().is_empty() => msg = format!("{msg}\n\n当前页面结构：\n{s}"),
            _ => {}
        }
    }
    ToolOutcome::failed(msg)
}

/// "第 3 步" 或 "第 3–5 步"（都从 1 数）。
fn step_range(from: usize, to: usize) -> String {
    if from == to {
        format!("第 {from} 步")
    } else {
        format!("第 {from}–{to} 步")
    }
}

fn done_list(done: &[String]) -> String {
    if done.is_empty() {
        "一步都还没做。".to_owned()
    } else {
        format!("已完成的 {} 步：\n{}", done.len(), numbered(done))
    }
}

fn numbered(lines: &[String]) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}. {l}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

// ── 按键 ──────────────────────────────────────────────

/// 按键的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct KeyInput {
    /// 单个功能键（Enter、Tab、Escape、方向键…），或组合键如 `Control+a`、
    /// `Meta+c`、`Control+Shift+k`。修饰键名:Control/Ctrl、Meta/Cmd、Shift、
    /// Alt/Option。
    key: String,
}

pub struct BrowserKey;

/// key 里带 `+` 且不止一段就是组合键（把单独一个 `+` 排除掉）。
fn is_chord(key: &str) -> bool {
    key.contains('+') && key.split('+').filter(|p| !p.trim().is_empty()).count() >= 2
}

#[async_trait::async_trait]
impl Tool for BrowserKey {
    fn name(&self) -> &'static str {
        BROWSER_KEY
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Presses a key on the focused element: a single key (Enter, Escape, Tab, \
             arrows) or a combination (Control+a, Meta+c, Control+Shift+k).\n\
             \n\
             - It acts on whatever currently has focus, so put focus where you want it \
             first with {BROWSER_CLICK} or {BROWSER_TYPE}.\n\
             - NEVER spell out text one key at a time. Use {BROWSER_TYPE} for anything \
             longer than a single keystroke — it is one call instead of dozens and it \
             fires the events frameworks listen for.\n\
             - Enter right after filling a field is already covered by {BROWSER_TYPE}'s \
             `submit: true`. Come here for Escape, Tab order, and app shortcuts."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(KeyInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let key = input.get("key").and_then(|v| v.as_str()).unwrap_or("...");
        ui_text!("tools.browser.key", key = key)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("key").and_then(|v| v.as_str()) {
            Some(k) if !k.trim().is_empty() => Ok(()),
            _ => Err(ValidationError::rejected("缺少要按的 key。")),
        }
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        interact_consent(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let key = input
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        // 组合键走 act(KeyChord)，单键走 press_key —— 后者只认功能键白名单，
        // 组合键（Control+a）过不了那道校验，得分流。
        let result = if is_chord(key) {
            ctx.browser.act(Action::KeyChord(key.to_owned())).await
        } else {
            ctx.browser.press_key(key).await
        };
        match result {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 滚动 ──────────────────────────────────────────────

/// 滚动的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ScrollInput {
    /// 垂直滚动距离（CSS 像素），正数向下、负数向上。一屏大约 700。
    delta_y: f64,
}

pub struct BrowserScroll;

#[async_trait::async_trait]
impl Tool for BrowserScroll {
    fn name(&self) -> &'static str {
        BROWSER_SCROLL
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Scrolls the page vertically. Positive is down; one screen is roughly \
             700px. Reports the resulting position.\n\
             \n\
             - Use it to walk through a long page or to trigger lazy loading.\n\
             - Do NOT scroll before clicking or typing: {BROWSER_CLICK} and \
             {BROWSER_TYPE} bring their target into view themselves.\n\
             - Do NOT scroll to \"see the rest of the page\" as text — \
             {BROWSER_SNAPSHOT} already covers the whole document, not just the \
             viewport. Scrolling matters for {BROWSER_VIEW} and \
             {BROWSER_SCREENSHOT}, which are viewport-bound."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ScrollInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let dy = input
            .get("delta_y")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        if dy < 0.0 {
            ui_text!("tools.browser.scrollUp", px = format!("{:.0}", -dy))
        } else {
            ui_text!("tools.browser.scrollDown", px = format!("{dy:.0}"))
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 滚动不改页面数据，但会动视口、可能触发懒加载 ——
        // 和别的交互并发跑会互相拆台，按写操作排队。
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("delta_y").and_then(serde_json::Value::as_f64) {
            Some(d) if d.is_finite() && d != 0.0 => Ok(()),
            Some(_) => Err(ValidationError::rejected("delta_y 不能是 0。")),
            None => Err(ValidationError::rejected("缺少滚动距离 delta_y。")),
        }
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        // 滚动和截图属于同一信任级别:页面数据不动，动的只是看哪儿。
        // 交互三件套要问，它不问 —— 问它的后果是模型每看一屏弹一次窗。
        PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Preapproved {
                what: "滚动当前页面".into(),
            },
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let dy = input
            .get("delta_y")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        match ctx.browser.scroll(dy).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 等待 ──────────────────────────────────────────────

/// 等待条件的入参。恰好给一个条件字段，外加可选超时。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct WaitInput {
    /// 等这个 CSS 选择器匹配到元素（出现）。
    #[serde(default)]
    selector: Option<String>,
    /// 等这个 CSS 选择器不再匹配（消失）——加载动画、遮罩关掉。
    #[serde(default)]
    selector_gone: Option<String>,
    /// 等页面里出现这段可见文本。
    #[serde(default)]
    text: Option<String>,
    /// 等当前地址包含这个子串——跳转到目标页。
    #[serde(default)]
    url_contains: Option<String>,
    /// 等网络空闲（一小段时间没有在途请求）——SPA 数据加载完。
    #[serde(default)]
    network_idle: bool,
    /// 最多等多少毫秒。默认 10000。
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub struct BrowserWaitFor;

#[async_trait::async_trait]
impl Tool for BrowserWaitFor {
    fn name(&self) -> &'static str {
        BROWSER_WAIT_FOR
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Waits until a condition holds. Give exactly one: `selector` (element \
             appears), `selector_gone` (element disappears), `text` (text appears), \
             `url_contains` (navigation landed), `network_idle`.\n\
             \n\
             - NEVER sleep or poll to pass time. A guessed delay is either flaky or \
             slow, and re-snapshotting in a loop burns context for the same result.\n\
             - Prefer `then_wait` on {BROWSER_CLICK} / {BROWSER_TYPE} / \
             {BROWSER_FILL_FORM} when the wait directly follows an interaction: same \
             effect, one fewer call. Use this tool for waits that stand alone, such as \
             a background job finishing.\n\
             - When the wait times out, the condition is the thing to question. Read \
             {BROWSER_CONSOLE} and {BROWSER_NETWORK} instead of retrying with a longer \
             timeout."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(WaitInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match wait_condition(input) {
            Some(WaitCondition::Selector(s)) => {
                ui_text!("tools.browser.waitSelector", selector = s)
            }
            Some(WaitCondition::SelectorGone(s)) => {
                ui_text!("tools.browser.waitSelectorGone", selector = s)
            }
            Some(WaitCondition::Text(t)) => ui_text!("tools.browser.waitText", text = t),
            Some(WaitCondition::UrlContains(u)) => ui_text!("tools.browser.waitUrl", url = u),
            Some(WaitCondition::NetworkIdle) => ui_text!("tools.browser.waitNetworkIdle"),
            None => ui_text!("tools.browser.wait"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 只是观察等待，不改页面。等待过程中放行并发的读也无害。
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        if wait_condition(input).is_none() {
            return Err(ValidationError::rejected(
                "给一个等待条件:selector / selector_gone / text / url_contains / network_idle。",
            ));
        }
        Ok(())
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(cond) = wait_condition(&input) else {
            return ToolOutcome::failed(
                "给一个等待条件:selector / selector_gone / text / url_contains / network_idle。",
            );
        };
        let timeout = input
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(10_000)
            // 兜个上限:一次 wait 挂十分钟只会让整轮卡死。
            .min(120_000);
        match ctx.browser.wait_for(cond, timeout).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

/// 从入参里读出唯一的等待条件。多给了按 selector > gone > text > url >
/// idle 的顺序取第一个 —— 校验层已经保证至少有一个。
fn wait_condition(input: &serde_json::Value) -> Option<WaitCondition> {
    let s = |k: &str| {
        input
            .get(k)
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
    };
    if let Some(v) = s("selector") {
        return Some(WaitCondition::Selector(v));
    }
    if let Some(v) = s("selector_gone") {
        return Some(WaitCondition::SelectorGone(v));
    }
    if let Some(v) = s("text") {
        return Some(WaitCondition::Text(v));
    }
    if let Some(v) = s("url_contains") {
        return Some(WaitCondition::UrlContains(v));
    }
    if input
        .get("network_idle")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Some(WaitCondition::NetworkIdle);
    }
    None
}

// ── 悬停 ──────────────────────────────────────────────

pub struct BrowserHover;

#[async_trait::async_trait]
impl Tool for BrowserHover {
    fn name(&self) -> &'static str {
        BROWSER_HOVER
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Moves the mouse over an element without clicking: opens hover menus, \
             triggers tooltips, reveals controls that only exist on hover. Target it \
             the same way as {BROWSER_CLICK} — one of `ref` / `selector` / `text`.\n\
             \n\
             - Follow it with {BROWSER_SNAPSHOT} or {BROWSER_VIEW} to see what appeared; \
             hovering alone tells you nothing.\n\
             - Do NOT hover before clicking. {BROWSER_CLICK} produces the full event \
             sequence on its own, so a preliminary hover is a wasted round trip \
             unless the target only becomes visible on hover."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ClickInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match target_from_input(input) {
            Some(t) => ui_text!("tools.browser.hover", target = target_arg(&t)),
            None => ui_text!("tools.browser.hoverAny"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        require_target(input)
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        interact_consent(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(t) = target_from_input(&input) else {
            return ToolOutcome::failed("要悬停到哪个:给 ref、selector 或 text 之一。");
        };
        match ctx.browser.act(Action::Hover(t)).await {
            // 悬停常用来引出 tooltip / 悬浮菜单 —— then_wait 等它出现、
            // observe 顺带看一眼，正是这个工具的高频后续。
            Ok(msg) => finish_interaction(&ctx, &input, msg).await,
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 下拉选择 ──────────────────────────────────────────

/// 下拉选择的入参:定位一个元素（通常是 `<select>`），设成某个值。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct SelectInput {
    #[serde(default)]
    r#ref: Option<u32>,
    #[serde(default)]
    selector: Option<String>,
    #[serde(default)]
    text: Option<String>,
    /// 要选的值（`<option>` 的 value 或文本）。
    value: String,
}

pub struct BrowserSelect;

#[async_trait::async_trait]
impl Tool for BrowserSelect {
    fn name(&self) -> &'static str {
        BROWSER_SELECT
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Sets the value of a `<select>` dropdown (or a controlled input) and \
             dispatches a change event. Target it the same way as {BROWSER_CLICK} \
             (`ref` / `selector` / `text`); `value` is the option value to choose.\n\
             \n\
             - Plain text fields belong to {BROWSER_TYPE}, not here.\n\
             - Do NOT click the dropdown open and then click an option: native select \
             popups are rendered by the OS and are not in the page, so the second click \
             finds nothing.\n\
             - Custom dropdowns built from divs are not `<select>` elements. When this \
             reports no match, drive them with {BROWSER_CLICK} instead."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(SelectInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let value = input.get("value").and_then(|v| v.as_str()).unwrap_or("...");
        match target_from_input(input) {
            Some(t) => ui_text!(
                "tools.browser.select",
                target = target_arg(&t),
                value = value
            ),
            None => ui_text!("tools.browser.selectAny", value = value),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        require_target(input)?;
        if input.get("value").and_then(|v| v.as_str()).is_none() {
            return Err(ValidationError::rejected("缺少要选的 value。"));
        }
        Ok(())
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        interact_consent(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(t) = target_from_input(&input) else {
            return ToolOutcome::failed("要给哪个下拉框设值:给 ref、selector 或 text 之一。");
        };
        let value = input
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        match ctx
            .browser
            .act(Action::SelectOption { target: t, value })
            .await
        {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 拖拽 ──────────────────────────────────────────────

/// 拖拽的入参:from/to 两端各用 `<端>_ref` / `<端>_selector` / `<端>_text`
/// 之一定位。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct DragInput {
    #[serde(default)]
    from_ref: Option<u32>,
    #[serde(default)]
    from_selector: Option<String>,
    #[serde(default)]
    from_text: Option<String>,
    #[serde(default)]
    to_ref: Option<u32>,
    #[serde(default)]
    to_selector: Option<String>,
    #[serde(default)]
    to_text: Option<String>,
}

pub struct BrowserDrag;

/// 从带前缀的字段里解析一端的定位目标。
fn prefixed_target(input: &serde_json::Value, prefix: &str) -> Option<Target> {
    if let Some(n) = input
        .get(format!("{prefix}_ref"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    {
        return Some(Target::Ref(n));
    }
    if let Some(s) = input
        .get(format!("{prefix}_selector"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(Target::Selector(s.to_owned()));
    }
    if let Some(t) = input
        .get(format!("{prefix}_text"))
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
    {
        return Some(Target::Text(t.to_owned()));
    }
    None
}

#[async_trait::async_trait]
impl Tool for BrowserDrag {
    fn name(&self) -> &'static str {
        BROWSER_DRAG
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Drags one element onto another: kanban cards, sortable lists, sliders. \
             Target each end with `from_ref` / `from_selector` / `from_text` and the \
             matching `to_*`.\n\
             \n\
             - Verify the result with {BROWSER_SNAPSHOT} afterwards. Drag-and-drop \
             implementations vary and a drag that \"succeeded\" may have dropped \
             nowhere.\n\
             - Many sortable UIs also support keyboard reordering. When a drag does not \
             take, try {BROWSER_CLICK} plus {BROWSER_KEY} before repeating the drag \
             with different coordinates."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(DragInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match (prefixed_target(input, "from"), prefixed_target(input, "to")) {
            (Some(f), Some(t)) => {
                ui_text!(
                    "tools.browser.drag",
                    from = target_arg(&f),
                    to = target_arg(&t)
                )
            }
            _ => ui_text!("tools.browser.dragAny"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        if prefixed_target(input, "from").is_none() {
            return Err(ValidationError::rejected(
                "缺少起点:给 from_ref/from_selector/from_text 之一。",
            ));
        }
        if prefixed_target(input, "to").is_none() {
            return Err(ValidationError::rejected(
                "缺少终点:给 to_ref/to_selector/to_text 之一。",
            ));
        }
        Ok(())
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        interact_consent(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let (Some(from), Some(to)) = (
            prefixed_target(&input, "from"),
            prefixed_target(&input, "to"),
        ) else {
            return ToolOutcome::failed("拖拽要给起点和终点两端。");
        };
        match ctx.browser.act(Action::Drag { from, to }).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 前进后退刷新 ──────────────────────────────────────

/// 历史导航的入参:direction 是 back / forward / reload。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct GoInput {
    /// back（后退）、forward（前进）、reload（刷新）。
    direction: String,
}

pub struct BrowserGo;

#[async_trait::async_trait]
impl Tool for BrowserGo {
    fn name(&self) -> &'static str {
        BROWSER_GO
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Moves one step through browser history. `direction` is `back`, `forward`, \
             or `reload`.\n\
             \n\
             - All three stay on pages already visited; this never reaches a new site. \
             For that, use {BROWSER_NAVIGATE}.\n\
             - `reload` is how you re-run a page after changing its code, and how you \
             capture a full load for {BROWSER_NETWORK} or {BROWSER_HAR}. Prefer it over \
             re-navigating to the same URL, which throws away history.\n\
             - Refs from earlier snapshots do not survive any of these. Take a fresh \
             {BROWSER_SNAPSHOT} before interacting again."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(GoInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match input
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("")
        {
            "back" => ui_text!("tools.browser.back"),
            "forward" => ui_text!("tools.browser.forward"),
            "reload" => ui_text!("tools.browser.reload"),
            _ => ui_text!("tools.browser.history"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        // 前进后退刷新都落在已经访问过的历史条目上，到不了新域名 ——
        // 首次访问时已经过了域名同意，这里不必再问。
        PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Preapproved {
                what: "在已访问的历史里导航".into(),
            },
        }
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("direction").and_then(|v| v.as_str()) {
            Some("back" | "forward" | "reload") => Ok(()),
            _ => Err(ValidationError::rejected(
                "direction 要是 back / forward / reload。",
            )),
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let nav = match input.get("direction").and_then(|v| v.as_str()) {
            Some("back") => Nav::Back,
            Some("forward") => Nav::Forward,
            Some("reload") => Nav::Reload,
            _ => return ToolOutcome::failed("direction 要是 back / forward / reload。"),
        };
        match ctx.browser.browse(nav).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 标签页 ────────────────────────────────────────────

/// 标签页操作的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct TabsInput {
    /// list（列出）、new（新开空白页）、select（切换）、close（关闭）。
    action: String,
    /// select / close 要操作的标签页号（来自 list 的输出）。
    #[serde(default)]
    id: Option<u32>,
}

pub struct BrowserTabs;

#[async_trait::async_trait]
impl Tool for BrowserTabs {
    fn name(&self) -> &'static str {
        BROWSER_TABS
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Manages tabs. `action` is `list` (every tab and its id), `new` (open a \
             blank tab, then load it with {BROWSER_NAVIGATE}), `select` (switch to `id`), \
             or `close` (close `id`).\n\
             \n\
             - The `id` for `select` and `close` comes from `list`. Do NOT guess tab \
             ids; a wrong one closes the user's tab.\n\
             - Clicks and typing only ever apply to the active tab, so `select` before \
             interacting with a page you opened earlier.\n\
             - To read another tab without switching, use {BROWSER_READ_TAB}. Switching \
             back and forth moves what the user is looking at."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(TabsInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let id = input
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        match input.get("action").and_then(|v| v.as_str()).unwrap_or("") {
            "list" => ui_text!("tools.browser.tabs.list"),
            "new" => ui_text!("tools.browser.tabs.new"),
            "select" => ui_text!("tools.browser.tabs.select", id = id),
            "close" => ui_text!("tools.browser.tabs.close", id = id),
            _ => ui_text!("tools.browser.tabs.any"),
        }
    }

    fn is_read_only(&self, input: &serde_json::Value) -> bool {
        // 只有 list 是纯读；new/select/close 会改变浏览器状态。
        input.get("action").and_then(|v| v.as_str()) == Some("list")
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        // 开/切/关标签页不触及新域名（new 是空白页），和历史导航同级免确认。
        PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Preapproved {
                what: "管理浏览器标签页".into(),
            },
        }
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("action").and_then(|v| v.as_str()) {
            Some("list" | "new") => Ok(()),
            Some("select" | "close") => {
                if tab_id(input).is_some() {
                    Ok(())
                } else {
                    Err(ValidationError::rejected(
                        "select / close 要给标签页号 id。",
                    ))
                }
            }
            _ => Err(ValidationError::rejected(
                "action 要是 list / new / select / close。",
            )),
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let nav = match input.get("action").and_then(|v| v.as_str()) {
            Some("list") => Nav::ListTabs,
            Some("new") => Nav::NewTab,
            Some("select") => match tab_id(&input) {
                Some(id) => Nav::SelectTab(id),
                None => return ToolOutcome::failed("select 要给标签页号 id。"),
            },
            Some("close") => match tab_id(&input) {
                Some(id) => Nav::CloseTab(id),
                None => return ToolOutcome::failed("close 要给标签页号 id。"),
            },
            _ => return ToolOutcome::failed("action 要是 list / new / select / close。"),
        };
        match ctx.browser.browse(nav).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

fn tab_id(input: &serde_json::Value) -> Option<u32> {
    input
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

// ── 执行 JS ───────────────────────────────────────────

/// 执行脚本的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct EvaluateInput {
    /// 要在页面里执行的 JS 表达式。支持 await。返回值会整形成文本。给了
    /// `secrets` 时必须是一个函数源码，如 `(secrets) => localStorage.setItem('t', secrets.TOKEN)`。
    expression: String,
    /// 不看结果，把表达式的结果（必须是字符串）存成会话里的机密值，之后用
    /// `${env:这个名字}` 引用。
    #[serde(default)]
    save_as: Option<String>,
    /// 要传进脚本的机密值名字。脚本收到一个对象参数 `{名字: 值}`；值不拼进
    /// 脚本文本，你也看不到。每次都要用户确认。
    #[serde(default)]
    secrets: Option<Vec<String>>,
}

/// evaluate 的 `secrets` 参数（去重、按出现顺序）。
fn evaluate_secret_names(input: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in input
        .get("secrets")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
    {
        if !out.iter().any(|x| x == n) {
            out.push(n.to_owned());
        }
    }
    out
}

pub struct BrowserEvaluate;

#[async_trait::async_trait]
impl Tool for BrowserEvaluate {
    fn name(&self) -> &'static str {
        BROWSER_EVALUATE
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Runs a snippet of JavaScript in the current page and returns its result. \
             `await` is supported.\n\
             \n\
             - Use it for things no other tool exposes: reading `localStorage`, \
             inspecting a framework's internal state, computing a value, calling a \
             function the page defines.\n\
             - NEVER navigate with it (assigning `location`) — use {BROWSER_NAVIGATE}, \
             which waits for the load and reports failures.\n\
             - NEVER interact with it. Clicks are {BROWSER_CLICK}, typing is \
             {BROWSER_TYPE}, dropdowns are {BROWSER_SELECT}. Synthetic DOM calls skip \
             the events frameworks listen for, so the page ends up in a state a real \
             user could never produce.\n\
             - NEVER dump the DOM with it. {BROWSER_SNAPSHOT} returns the same \
             information already condensed; a raw `outerHTML` is truncated and mostly \
             markup noise.\n\
             {SAVE_AS_PROMPT} With `save_as` the expression must evaluate to a string \
             (e.g. `localStorage.getItem('token')`).\n\
             - To hand a stored secret to page script (e.g. put a token into \
             `localStorage`), list its names in `secrets` and write `expression` as a \
             function taking one object: `(secrets) => localStorage.setItem('t', \
             secrets.API_TOKEN)`. The value is passed as an argument, never shown to \
             you, only allowed on sites in its scope, and the user confirms every time. \
             Do NOT return the value from the function."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(EvaluateInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let e = input
            .get("expression")
            .and_then(|v| v.as_str())
            .unwrap_or("...");
        let short: String = e.chars().take(50).collect();
        ui_text!("tools.browser.evaluate", expression = short)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // JS 能改 DOM、发请求、写 storage —— 绝不是只读。
        false
    }

    fn classifier_input(&self, input: &serde_json::Value) -> Option<String> {
        // 任意 JS 是安全敏感的，喂给分类器过一道。
        input
            .get("expression")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("expression").and_then(|v| v.as_str()) {
            Some(e) if !e.trim().is_empty() => {}
            _ => return Err(ValidationError::rejected("缺少要执行的 expression。")),
        }
        check_save_as(input)?;
        let names = evaluate_secret_names(input);
        if names.is_empty() {
            return Ok(());
        }
        if save_as_arg(input).is_some() {
            return Err(ValidationError::rejected(
                "save_as 和 secrets 不能一起用：一个是把值存下来，一个是把值交给脚本。",
            ));
        }
        for n in &names {
            if !riot_protocol::secret::valid_env_name(n) {
                return Err(ValidationError::rejected(format!("secrets 里的名字 {n} 不合法。")));
            }
            if let crate::user_env::Lookup::Missing = crate::user_env::lookup(ctx.session_id.as_str(), n) {
                return Err(ValidationError::rejected(crate::secrets::missing_hint(n)));
            }
        }
        precheck_page(ctx, &names).await
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        // 把机密值交给脚本：每次都问，不给"总是允许" —— 脚本拿到值以后送去
        // 哪，执行方看不到。
        let names = evaluate_secret_names(input);
        if let Some(ask) = crate::secrets::consent(
            &names,
            "web",
            ui_text!("tools.ask.secret.evaluate", names = names.join(", ")),
            ctx,
            false,
        ) {
            return ask;
        }
        // 高权限:任意 JS 能读会话、发请求。默认问一次（可"总是允许"），
        // 「自动」压得过它——bypass 的语义正是信任 agent 做开发。
        single_consent(
            ctx,
            self.name(),
            ui_text!("tools.ask.browser.evaluate"),
            "evaluate",
        )
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let expr = input
            .get("expression")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if let Some(save_as) = save_as_arg(&input) {
            let source = riot_protocol::secret::SecretSource::Evaluate {
                expression: expr.to_owned(),
            };
            return capture_from_host(&ctx, save_as, source).await;
        }
        let names = evaluate_secret_names(&input);
        if !names.is_empty() {
            return evaluate_with_secrets(&ctx, expr, &names).await;
        }
        match ctx.browser.evaluate(expr).await {
            Ok(out) => ToolOutcome::ok_text(out),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

/// 把机密值作为参数交给页面里的一个函数。值走 CDP 的参数通道、宿主执行前按
/// 当前页面的 host 复核范围；结果里出现值时换回引用。
async fn evaluate_with_secrets(ctx: &ToolContext, function: &str, names: &[String]) -> ToolOutcome {
    let mut used = Vec::new();
    let mut args = serde_json::Map::new();
    for n in names {
        // 借 expand 统一处理"找不到 / 已失效"，去向留给宿主复核。
        match crate::secrets::expand(ctx, &format!("${{env:{n}}}"), None, &mut used).await {
            Ok(v) => {
                args.insert(n.clone(), serde_json::Value::String(v));
            }
            Err(hint) => return ToolOutcome::failed(hint),
        }
    }
    // 范围全是「不限」时也要复核"是个网页"：给一份不限的范围，宿主照样走核对。
    let mut scopes = crate::secrets::scopes_for_host(&used);
    if scopes.is_empty() {
        scopes = vec![riot_protocol::secret::default_scope()];
    }
    let outcome = match ctx
        .browser
        .evaluate_with_secrets(
            function,
            riot_protocol::secret::Secret::new(serde_json::Value::Object(args)),
            scopes,
        )
        .await
    {
        Ok(out) => ToolOutcome::ok_text(out),
        Err(e) => ToolOutcome::failed(interact_hint(e)),
    };
    crate::secrets::scrub_outcome(outcome, &used)
}

// ── 文件上传 ──────────────────────────────────────────

/// 上传的入参:定位一个 `<input type=file>` + 本地文件路径列表。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct UploadInput {
    #[serde(default)]
    r#ref: Option<u32>,
    #[serde(default)]
    selector: Option<String>,
    #[serde(default)]
    text: Option<String>,
    /// 要上传的本地文件绝对路径（可多个）。
    paths: Vec<String>,
}

pub struct BrowserUpload;

#[async_trait::async_trait]
impl Tool for BrowserUpload {
    fn name(&self) -> &'static str {
        BROWSER_UPLOAD
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Sets the files on a file input directly — no OS picker dialog; the files \
             are attached to the input and a change event is fired. Target the \
             `<input type=file>` the same way as {BROWSER_CLICK} (`ref` / `selector` / \
             `text`); `paths` is a list of absolute local paths.\n\
             \n\
             - Do NOT click the file input first. That opens a native dialog this tool \
             cannot reach, and the page is left waiting on it.\n\
             - The files must already exist on disk. Create any fixture you need before \
             calling this.\n\
             - Drop zones that are not backed by an `<input type=file>` will not match. \
             Look for the hidden input in {BROWSER_SNAPSHOT} before falling back to \
             {BROWSER_DRAG}."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(UploadInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let n = input
            .get("paths")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        match target_from_input(input) {
            Some(t) => ui_text!("tools.browser.uploadTo", target = target_arg(&t), count = n),
            None => ui_text!("tools.browser.upload", count = n),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        require_target(input)?;
        match input.get("paths").and_then(|v| v.as_array()) {
            Some(a) if !a.is_empty() => Ok(()),
            _ => Err(ValidationError::rejected(
                "缺少要上传的 paths（本地文件路径数组）。",
            )),
        }
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        // 上传把本地文件内容发到网页，比点击敏感 —— 单独问一次（可总是允许）。
        single_consent(
            ctx,
            self.name(),
            ui_text!("tools.ask.browser.upload"),
            "upload",
        )
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let Some(t) = target_from_input(&input) else {
            return ToolOutcome::failed("要上传到哪个输入框:给 ref、selector 或 text 之一。");
        };
        let paths: Vec<String> = input
            .get("paths")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        match ctx.browser.upload(t, paths).await {
            Ok(msg) => ToolOutcome::ok_text(msg),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── Cookie ────────────────────────────────────────────

/// 读 Cookie 的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct CookiesInput {
    /// 只看这个名字的 Cookie，并给出完整的值。不给:列出全部，值截断显示。
    #[serde(default)]
    name: Option<String>,
    /// 不看值，把 `name` 这条 Cookie 的值存成会话里的机密值，之后用
    /// `${env:这个名字}` 引用。名字规则同环境变量（字母、数字、下划线）。
    #[serde(default)]
    save_as: Option<String>,
    /// 同名多条时用来指定存哪一条。
    #[serde(default)]
    domain: Option<String>,
    /// 同名多条时用来指定存哪一条。
    #[serde(default)]
    path: Option<String>,
}

/// 从宿主取一个值存进会话层，回给模型一份不含值的说明。
async fn capture_from_host(
    ctx: &ToolContext,
    save_as: &str,
    source: riot_protocol::secret::SecretSource,
) -> ToolOutcome {
    match ctx.browser.fetch_secret(source).await {
        Ok(c) => match crate::secrets::capture(ctx, save_as, c.value.into_inner(), &c.describe, c.scope).await {
            Ok(text) => ToolOutcome::ok_text(text),
            Err(e) => ToolOutcome::failed(e),
        },
        Err(e) => ToolOutcome::failed(interact_hint(e)),
    }
}

/// `save_as` 参数（非空才算）。
fn save_as_arg(input: &serde_json::Value) -> Option<&str> {
    input
        .get("save_as")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

/// `save_as` 的名字规则同环境变量，提前拒掉，别等取完值再报。
fn check_save_as(input: &serde_json::Value) -> Result<(), ValidationError> {
    match save_as_arg(input) {
        Some(n) if !riot_protocol::secret::valid_env_name(n) => Err(ValidationError::rejected(
            format!("save_as 的名字 {n} 不合法：只能用字母、数字、下划线，且不能以数字开头。"),
        )),
        _ => Ok(()),
    }
}

/// 取值时共用的提示词一段。
const SAVE_AS_PROMPT: &str = "- When you need the value to USE later (replay with it, fill it in, \
     pass it to a command) rather than to look at, pass `save_as: \"NAME\"`: the value is stored \
     for this session WITHOUT being shown to you, and you refer to it as `${env:NAME}` where values \
     are accepted. Prefer this over reading the value and copying it into the next call.";

pub struct BrowserCookies;

#[async_trait::async_trait]
impl Tool for BrowserCookies {
    fn name(&self) -> &'static str {
        BROWSER_COOKIES
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Reads the current page's cookies, including the HttpOnly, Secure and \
             SameSite attributes. Read-only.\n\
             \n\
             - Use it for login-state debugging and session security review — the \
             attributes are the point, and `document.cookie` cannot see HttpOnly ones.\n\
             - Without `name` every cookie is listed and long values are cut short. \
             Pass `name` to get only the cookies with that name, with their full value \
             and path — e.g. to decode a JWT session token.\n\
             - To change or delete a cookie use {BROWSER_SET_COOKIE}.\n\
             - For `localStorage` or `sessionStorage` use {BROWSER_EVALUATE}.\n\
             - Cookie values are credentials. Do NOT echo them into your reply or into \
             a file; refer to a cookie by name and describe its attributes.\n\
             {SAVE_AS_PROMPT} `save_as` needs `name`; when several cookies share the name, \
             add `domain` / `path`."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(CookiesInput)
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        check_save_as(input)?;
        if save_as_arg(input).is_some()
            && input.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).is_none()
        {
            return Err(ValidationError::rejected("save_as 要和 name 一起给：存哪一条 Cookie。"));
        }
        Ok(())
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.cookies")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        // Cookie 里常有会话令牌，敏感。问一次（可"总是允许"）。
        single_consent(
            ctx,
            self.name(),
            ui_text!("tools.ask.browser.cookies"),
            "cookies",
        )
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let name = input
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let (Some(save_as), Some(name)) = (save_as_arg(&input), name.clone()) {
            let text = |k: &str| input.get(k).and_then(|v| v.as_str()).map(ToOwned::to_owned);
            let source = riot_protocol::secret::SecretSource::Cookie {
                name,
                domain: text("domain"),
                path: text("path"),
            };
            return capture_from_host(&ctx, save_as, source).await;
        }
        match ctx.browser.cookies(name).await {
            Ok(out) => ToolOutcome::ok_text(out),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 写 / 删 Cookie ────────────────────────────────────

/// 写 / 删 Cookie 的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct SetCookieInput {
    /// set（写入，默认）或 delete（删除）。
    #[serde(default)]
    action: Option<String>,
    /// Cookie 名。单条时必填；用 `cookies` 一次设多条时不给。
    #[serde(default)]
    name: Option<String>,
    /// 新的值。set 必填。可以写 `${env:NAME}` 引用保存的机密值（会话里
    /// save_as 存的、或设置里的环境变量），真值由 Riot 填入。
    #[serde(default)]
    value: Option<String>,
    /// Cookie 的 domain，必须和当前页面的 host 匹配。带前导点（`.example.com`）
    /// 覆盖子域，不带则只属于那一个 host。不给:修改时沿用原来的，新建时是
    /// 当前页面的 host。
    #[serde(default)]
    domain: Option<String>,
    /// Cookie 的 path。不给:修改时沿用原来的，新建时是 `/`。
    #[serde(default)]
    path: Option<String>,
    /// HttpOnly。不给:修改时沿用原来的。
    #[serde(default)]
    http_only: Option<bool>,
    /// Secure。不给:修改时沿用原来的。
    #[serde(default)]
    secure: Option<bool>,
    /// Strict、Lax 或 None。不给:修改时沿用原来的。
    #[serde(default)]
    same_site: Option<String>,
    /// 过期时间，Unix 秒。不给:修改时沿用原来的，新建时是会话 Cookie。
    #[serde(default)]
    expires: Option<f64>,
    /// 一次设 / 删多条（比如把一个站的登录态整个搬过来）：每项的字段同上，
    /// 用户只确认一次。给了它就不要再给顶层的 name / value 等。
    #[serde(default)]
    cookies: Option<Vec<CookieEntry>>,
}

/// `cookies` 里的一项，字段同 [`SetCookieInput`] 顶层。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct CookieEntry {
    /// set（默认）或 delete。
    #[serde(default)]
    action: Option<String>,
    /// Cookie 名。
    name: String,
    /// 新的值，set 必填。可以写 `${env:NAME}`。
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    http_only: Option<bool>,
    #[serde(default)]
    secure: Option<bool>,
    #[serde(default)]
    same_site: Option<String>,
    #[serde(default)]
    expires: Option<f64>,
}

/// 这次要改的每一条：给了 `cookies` 就是它的各项，否则是顶层那一条。
fn cookie_entries(input: &serde_json::Value) -> Vec<&serde_json::Value> {
    match input.get("cookies").and_then(|v| v.as_array()) {
        Some(list) => list.iter().collect(),
        None => vec![input],
    }
}

/// 所有条目的 value 里引用到的机密值名，去重。
fn cookie_secret_names(input: &serde_json::Value) -> Vec<String> {
    let mut names = Vec::new();
    for e in cookie_entries(input) {
        for n in crate::secrets::names_in(e.get("value").and_then(|v| v.as_str()).unwrap_or("")) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    names
}

/// 校验一条。`which` 是给错误信息用的前缀（多条时说第几条）。
fn validate_cookie_entry(e: &serde_json::Value, which: &str) -> Result<(), ValidationError> {
    if e.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).is_none() {
        return Err(ValidationError::rejected(format!("{which}要给 Cookie 的 name。")));
    }
    match e.get("action").and_then(|v| v.as_str()) {
        Some("delete") => Ok(()),
        None | Some("set") => {
            let Some(value) = e.get("value").and_then(|v| v.as_str()) else {
                return Err(ValidationError::rejected(format!("{which}set 要给 value。")));
            };
            match e.get("same_site").and_then(|v| v.as_str()) {
                None | Some("Strict" | "Lax" | "None") => {}
                Some(_) => {
                    return Err(ValidationError::rejected(format!(
                        "{which}same_site 要是 Strict / Lax / None。"
                    )));
                }
            }
            check_ref_names(value)
        }
        Some(_) => Err(ValidationError::rejected(format!("{which}action 要是 set / delete。"))),
    }
}

/// 把一条换成宿主要的 [`CookieOp`]，机密值在这里展开。
async fn cookie_op(
    ctx: &ToolContext,
    e: &serde_json::Value,
    used: &mut Vec<crate::secrets::Used>,
) -> Result<CookieOp, String> {
    let text = |key: &str| e.get(key).and_then(|v| v.as_str()).map(ToOwned::to_owned);
    let name = text("name").unwrap_or_default();
    match e.get("action").and_then(|v| v.as_str()) {
        Some("delete") => Ok(CookieOp::Delete {
            name,
            domain: text("domain"),
            path: text("path"),
        }),
        None | Some("set") => Ok(CookieOp::Set {
            name,
            value: crate::secrets::expand(ctx, &text("value").unwrap_or_default(), None, used).await?,
            domain: text("domain"),
            path: text("path"),
            http_only: e.get("http_only").and_then(serde_json::Value::as_bool),
            secure: e.get("secure").and_then(serde_json::Value::as_bool),
            same_site: text("same_site"),
            expires: e.get("expires").and_then(serde_json::Value::as_f64),
        }),
        Some(other) => Err(format!("不认识的 action: {other}")),
    }
}

pub struct BrowserSetCookie;

#[async_trait::async_trait]
impl Tool for BrowserSetCookie {
    fn name(&self) -> &'static str {
        BROWSER_SET_COOKIE
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Sets or deletes cookies of the current page, HttpOnly ones included — \
             page script (`document.cookie`) cannot touch those. `action` is `set` \
             (default) or `delete`.\n\
             \n\
             - Several cookies at once (e.g. moving a whole login over): put them in \
             `cookies`, each item with the same fields as a single call. The user \
             confirms once instead of once per cookie.\n\
             - `set` on a cookie that already exists modifies it: every attribute you \
             leave out (`domain`, `path`, `http_only`, `secure`, `same_site`, `expires`) \
             keeps its current value. Pass only `name` and `value` to change just the \
             value. On a name that does not exist it creates a host-only session cookie \
             unless you say otherwise.\n\
             - Only cookies that apply to the current page can be changed; `domain` must \
             match the page's host. Navigate to the site first.\n\
             - When several cookies share the name, pass `domain` and/or `path` to pick \
             one. Read them with {BROWSER_COOKIES} first.\n\
             - The page does not notice the change by itself. Reload it (or re-send the \
             request) to see the effect.\n\
             - Cookie values are credentials. Do NOT echo them into your reply or into \
             a file."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(SetCookieInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let n = cookie_entries(input)
            .iter()
            .filter_map(|e| e.get("name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let first = cookie_entries(input).into_iter().next();
        match first.and_then(|e| e.get("action")).and_then(|v| v.as_str()) {
            Some("delete") => ui_text!("tools.browser.setCookie.delete", name = n),
            _ => ui_text!("tools.browser.setCookie.set", name = n),
        }
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        if let Some(list) = input.get("cookies") {
            let Some(list) = list.as_array().filter(|l| !l.is_empty()) else {
                return Err(ValidationError::rejected("cookies 要是一个非空数组。"));
            };
            if input.get("name").is_some() || input.get("value").is_some() {
                return Err(ValidationError::rejected(
                    "给了 cookies 就不要再给顶层的 name / value：每一条都放进 cookies。",
                ));
            }
            for (i, e) in list.iter().enumerate() {
                validate_cookie_entry(e, &format!("cookies 第 {} 条：", i + 1))?;
            }
        } else {
            validate_cookie_entry(input, "")?;
        }
        let names = cookie_secret_names(input);
        if names.is_empty() {
            return Ok(());
        }
        precheck_page(ctx, &names).await
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        // 多条一起问一次：搬一个站的登录态要四五条 Cookie，一条一问就是
        // 四五张一模一样的卡。
        let names = cookie_secret_names(input);
        if let Some(ask) = crate::secrets::consent(
            &names,
            "web",
            ui_text!("tools.ask.secret.cookie", names = names.join(", ")),
            ctx,
            true,
        ) {
            return ask;
        }
        // 改 Cookie 能换掉登录态。和读分开问:允许看不等于允许改。
        single_consent(
            ctx,
            self.name(),
            ui_text!("tools.ask.browser.setCookie"),
            "set_cookie",
        )
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let entries = cookie_entries(&input);
        let total = entries.len();
        let mut used = Vec::new();
        let mut done: Vec<String> = Vec::new();
        for (i, e) in entries.into_iter().enumerate() {
            let mut used_here = Vec::new();
            let op = match cookie_op(&ctx, e, &mut used_here).await {
                Ok(op) => op,
                Err(hint) => {
                    used.extend(used_here);
                    return crate::secrets::scrub_outcome(
                        ToolOutcome::failed(partial_cookie_error(&done, i, total, &hint)),
                        &used,
                    );
                }
            };
            let scopes = crate::secrets::scopes_for_host(&used_here);
            let res = if scopes.is_empty() {
                ctx.browser.set_cookie(op).await
            } else {
                ctx.browser.set_cookie_guarded(op, scopes).await
            };
            used.extend(used_here);
            match res {
                Ok(out) => done.push(out),
                Err(e) => {
                    return crate::secrets::scrub_outcome(
                        ToolOutcome::failed(partial_cookie_error(&done, i, total, &interact_hint(e))),
                        &used,
                    );
                }
            }
        }
        crate::secrets::scrub_outcome(ToolOutcome::ok_text(done.join("\n")), &used)
    }
}

/// 多条里中途失败：说清楚第几条坏了、前面几条已经生效（别整批重发）。
fn partial_cookie_error(done: &[String], failed: usize, total: usize, why: &str) -> String {
    if total == 1 {
        return why.to_owned();
    }
    let mut out = format!("cookies 第 {} 条失败：{why}", failed + 1);
    if !done.is_empty() {
        out.push_str(&format!(
            "\n前 {} 条已经生效，只重发剩下的：\n{}",
            done.len(),
            done.join("\n")
        ));
    }
    out
}

// ── 网络观察（被动）───────────────────────────────────

/// 抓包的入参。action 决定看什么。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct NetworkInput {
    /// list（列请求）、detail（看某条细节）、audit（响应头与 Cookie 安全审计）、
    /// endpoints（已捕获接口清单）。默认 list。
    #[serde(default)]
    action: Option<String>,
    /// list 时按 URL 子串过滤。
    #[serde(default)]
    filter: Option<String>,
    /// detail 时要看的请求号（来自 list 输出行首的 #id）。
    #[serde(default)]
    request_id: Option<String>,
    /// detail 时把**完整**响应体存成文件，只回路径、大小和数据形状（字段、
    /// 数组长度、样本）。要拿数据做处理时用它，而不是把全文读进对话。
    #[serde(default)]
    save: bool,
    /// detail 时不看值，把 `header` 这个头的值存成会话里的机密值，之后用
    /// `${env:这个名字}` 引用。
    #[serde(default)]
    save_as: Option<String>,
    /// 配合 save_as：要存的头名（不分大小写），如 `authorization`、`set-cookie`。
    #[serde(default)]
    header: Option<String>,
    /// 配合 save_as：`request`（请求头，默认）或 `response`（响应头）。
    #[serde(default)]
    side: Option<String>,
}

pub struct BrowserNetwork;

#[async_trait::async_trait]
impl Tool for BrowserNetwork {
    fn name(&self) -> &'static str {
        BROWSER_NETWORK
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Observes the current page's network traffic. Passive: it records, it does \
             not modify.\n\
             \n\
             - `action: list` lists requests (`filter` narrows by URL substring), \
             `detail` shows one request's headers, request body (when captured) and \
             response body (`request_id` is the `#` from `list`), `audit` reviews the \
             main document's security headers (CSP, HSTS, CORS) and the current page's \
             cookie attributes, and `endpoints` merges the captured requests into a \
             deduplicated endpoint inventory (method + host + path + query parameter \
             names, values omitted).\n\
             - `detail` cuts the body at a few thousand characters. When you need the \
             data itself (a price series, a long list, a table to process), pass \
             `save: true`: the FULL body is written to a file and you get its path, size \
             and shape (fields, array lengths, samples). Then process the file with a \
             script; do not read it whole into the conversation.\n\
             - The FIRST call only starts recording. To capture a full page load, call \
             `list` once, then reload with {BROWSER_GO}, then `list` again. Skipping \
             this is why an empty result is usually a timing mistake, not an absence of \
             traffic.\n\
             - ALWAYS `filter` before asking for a bare `list` on a busy page; \
             otherwise analytics and font requests crowd out the one you care about.\n\
             - To change, rewrite or block traffic use {BROWSER_INTERCEPT}; to re-send a \
             request use {BROWSER_REPLAY}; to hand a trace to a human use {BROWSER_HAR}.\n\
             {SAVE_AS_PROMPT} Here: `action: detail` with `request_id`, `header` (e.g. \
             `authorization`) and `side` (`request`, the default, or `response`)."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NetworkInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match input
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list")
        {
            "detail" => {
                let id = input
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                ui_text!("tools.browser.network.detail", id = id)
            }
            "audit" => ui_text!("tools.browser.network.audit"),
            "endpoints" => ui_text!("tools.browser.network.endpoints"),
            _ => ui_text!("tools.browser.network.list"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 被动观察，不改页面也不改数据。
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        // 被动抓包针对的是已经打开的页面 —— 能导航到这页就已经过了域名同意，
        // 看它自己的流量属于观察，不需要额外授权。
        read_current_page()
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        check_save_as(input)?;
        if save_as_arg(input).is_some() {
            if input.get("action").and_then(|v| v.as_str()) != Some("detail") {
                return Err(ValidationError::rejected("save_as 只配 action: detail 用。"));
            }
            if input.get("header").and_then(|v| v.as_str()).filter(|h| !h.is_empty()).is_none() {
                return Err(ValidationError::rejected("save_as 要配 header：存哪个头的值。"));
            }
            if !matches!(
                input.get("side").and_then(|v| v.as_str()),
                None | Some("request" | "response")
            ) {
                return Err(ValidationError::rejected("side 要是 request 或 response。"));
            }
        }
        match input.get("action").and_then(|v| v.as_str()) {
            None | Some("list" | "audit" | "endpoints") => Ok(()),
            Some("detail") => {
                if input.get("request_id").and_then(|v| v.as_str()).is_some() {
                    Ok(())
                } else {
                    Err(ValidationError::rejected(
                        "detail 要给 request_id（来自 list 的 #号）。",
                    ))
                }
            }
            Some(_) => Err(ValidationError::rejected(
                "action 要是 list / detail / audit / endpoints。",
            )),
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let query = match input
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list")
        {
            "list" => NetQuery::List {
                filter: input
                    .get("filter")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
            },
            "audit" => NetQuery::Audit,
            "endpoints" => NetQuery::Endpoints,
            "detail" => match input.get("request_id").and_then(|v| v.as_str()) {
                Some(id) if save_as_arg(&input).is_some() => {
                    let source = riot_protocol::secret::SecretSource::Header {
                        request_id: id.to_owned(),
                        side: input
                            .get("side")
                            .and_then(|v| v.as_str())
                            .unwrap_or("request")
                            .to_owned(),
                        header: input
                            .get("header")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_owned(),
                    };
                    return capture_from_host(&ctx, save_as_arg(&input).unwrap_or_default(), source).await;
                }
                Some(id) if save_requested(&input) => {
                    return match ctx
                        .browser
                        .network(NetQuery::Body {
                            request_id: id.to_owned(),
                        })
                        .await
                    {
                        Ok(body) => save_body(&ctx, &format!("network-{id}"), &body, String::new()).await,
                        Err(e) => ToolOutcome::failed(interact_hint(e)),
                    };
                }
                Some(id) => NetQuery::Detail {
                    request_id: id.to_owned(),
                },
                None => return ToolOutcome::failed("detail 要给 request_id。"),
            },
            other => return ToolOutcome::failed(format!("不认识的 action: {other}")),
        };
        match ctx.browser.network(query).await {
            Ok(out) => ToolOutcome::ok_text(out),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 重放（Repeater，主动）─────────────────────────────

/// 重放的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ReplayInput {
    /// 要重放的完整 URL（含协议）。
    url: String,
    /// HTTP 方法。默认 GET。
    #[serde(default)]
    method: Option<String>,
    /// 请求头，键值对对象。
    #[serde(default)]
    headers: Option<serde_json::Value>,
    /// 请求体（POST/PUT 用）。
    #[serde(default)]
    body: Option<String>,
    /// 重放通道：`"host"`（默认）走宿主 HTTP 客户端，不受 CORS/禁止头限制，
    /// 自动带浏览器里该站点的 Cookie；`"page"` 在页面上下文里 fetch。
    #[serde(default)]
    via: Option<String>,
    /// 是否跟随重定向（宿主模式）。默认 false，保留 3xx 与 Location。
    #[serde(default)]
    follow_redirects: bool,
    /// 是否接受无效 TLS 证书（宿主模式，自签名靶站）。
    #[serde(default)]
    insecure: bool,
    /// 请求超时毫秒数（宿主模式），默认 30000。
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// 把**完整**响应体存成文件，只回状态、路径、大小和数据形状。默认
    /// 响应体截断着直接显示。
    #[serde(default)]
    save: bool,
    /// 不看响应，把响应里的一个值存成会话里的机密值，之后用 `${env:这个名字}`
    /// 引用。默认存整个响应体；配 `json_path` 取 JSON 里的一个字段，配
    /// `save_header` 取一个响应头。
    #[serde(default)]
    save_as: Option<String>,
    /// 配合 save_as：JSON 响应里字段的点号路径，如 `data.access_token`、`items.0.key`。
    #[serde(default)]
    json_path: Option<String>,
    /// 配合 save_as：要存的响应头名（不分大小写）。
    #[serde(default)]
    save_header: Option<String>,
}

/// replay 的请求头值和请求体里引用到的名字。
fn replay_secret_names(input: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let header_values = input
        .get("headers")
        .and_then(|h| h.as_object())
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(|v| v.as_str());
    for t in header_values.chain(input.get("body").and_then(|b| b.as_str())) {
        for n in crate::secrets::names_in(t) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// 从重放入参拼 [`ReplayOptions`]。
fn replay_options(input: &serde_json::Value) -> ReplayOptions {
    let via = match input.get("via").and_then(|v| v.as_str()) {
        Some("page") => ReplayVia::Page,
        _ => ReplayVia::Host,
    };
    ReplayOptions {
        via,
        follow_redirects: input
            .get("follow_redirects")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        insecure: input
            .get("insecure")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        timeout_ms: input.get("timeout_ms").and_then(|v| v.as_u64()),
        carries_secret: !replay_secret_names(input).is_empty(),
    }
}

/// 请求头和请求体入参的形状检查（重放、fuzz、改包共用）。
///
/// `[约束]` 形状不对要当场拒掉。后面取值用的是 `as_object` / `as_str`，对不上
/// 就当没给 —— 模型以为头和体都带上了，发出去的却是个空请求。
fn check_request_parts(input: &serde_json::Value) -> Result<(), ValidationError> {
    if let Some(h) = input.get("headers").filter(|h| !h.is_null()) {
        let Some(obj) = h.as_object() else {
            return Err(ValidationError::rejected("headers 要是键值对对象。"));
        };
        for (k, v) in obj {
            if !is_header_name(k) {
                return Err(ValidationError::rejected(format!(
                    "请求头名 {k:?} 不合法：不能为空，也不能有空格、冒号、换行这类字符。"
                )));
            }
            let Some(v) = v.as_str() else {
                return Err(ValidationError::rejected(format!(
                    "headers.{k} 的值要是字符串。"
                )));
            };
            if v.contains(['\r', '\n', '\0']) {
                return Err(ValidationError::rejected(format!(
                    "headers.{k} 的值里不能有换行或 NUL。"
                )));
            }
        }
    }
    if input
        .get("body")
        .is_some_and(|b| !b.is_null() && !b.is_string())
    {
        return Err(ValidationError::rejected(
            "body 要是字符串。要发 JSON 就先序列化成文本再传。",
        ));
    }
    Ok(())
}

/// 合法的 HTTP 头名（RFC 9110 的 token）。
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// 按点号路径取 JSON 里的一个值。字符串原样，数字 / 布尔转成文本，别的不认。
fn json_at(v: &serde_json::Value, path: &str) -> Option<String> {
    let mut cur = v;
    for seg in path.split('.').filter(|s| !s.is_empty()) {
        cur = match cur {
            serde_json::Value::Array(a) => a.get(seg.parse::<usize>().ok()?)?,
            other => other.get(seg)?,
        };
    }
    match cur {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub struct BrowserReplay;

#[async_trait::async_trait]
impl Tool for BrowserReplay {
    fn name(&self) -> &'static str {
        BROWSER_REPLAY
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Re-sends a request and shows the response (a repeater): change parameters, \
             headers or body, send again, compare. By default (`via: \"host\"`) it goes \
             out through the host HTTP client: arbitrary methods and headers (including \
             `Origin` for CORS checks), no CORS restriction and no browser forbidden-header \
             limit, and it carries the browser session cookies for the target host. Set \
             `via: \"page\"` to send from the page context instead (for JS-only signing, \
             but subject to CORS). This sends real, authenticated, state-changing traffic.\n\
             \n\
             - Change ONE thing per replay. Two changes at once and the response \
             difference tells you nothing.\n\
             - Get the original request from {BROWSER_NETWORK} `detail` (request headers \
             and body when captured) rather than reconstructing it; a hand-built request \
             usually differs in headers you did not think about.\n\
             - Redirects are not followed by default, so 3xx and `Location` stay visible; \
             pass `follow_redirects: true` to follow up to 5 hops (cookies are re-fetched \
             per hop; an explicit `Cookie` or `Authorization` is dropped across origins, and \
             a request carrying `${{env:NAME}}` values stops there instead of following).\n\
             - `insecure: true` accepts self-signed TLS certificates; `timeout_ms` \
             overrides the default 30-second timeout.\n\
             - To sweep many values through one parameter or header/body field, use \
             {BROWSER_FUZZ}.\n\
             - The body shown is cut at a few thousand characters. To keep the full \
             response for processing, pass `save: true`: it is written to a file and \
             you get the path, size and data shape instead of the text.\n\
             - Header values and the body may use `${{env:NAME}}` for stored secrets \
             (saved with `save_as` or set in Settings → Environment Variables); a value is \
             only sent to hosts its scope allows.\n\
             {SAVE_AS_PROMPT} Here: `json_path` (e.g. `data.access_token`) picks a field of \
             a JSON response, `save_header` picks a response header; without either the \
             whole body is stored."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ReplayInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let m = input
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET");
        let u = input.get("url").and_then(|v| v.as_str()).unwrap_or("...");
        ui_text!("tools.browser.replay", method = m, url = u)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let url = match input.get("url").and_then(|v| v.as_str()) {
            Some(u) if target_host(u).is_some() => u,
            _ => return Err(ValidationError::rejected("url 要是含协议的完整地址。")),
        };
        if let Some(via) = input.get("via").and_then(|v| v.as_str())
            && !matches!(via, "host" | "page")
        {
            return Err(ValidationError::rejected("via 只能是 host 或 page。"));
        }
        check_request_parts(input)?;
        check_save_as(input)?;
        if save_as_arg(input).is_some()
            && input.get("json_path").is_some()
            && input.get("save_header").is_some()
        {
            return Err(ValidationError::rejected("json_path 和 save_header 只能选一个。"));
        }
        let names = replay_secret_names(input);
        for n in &names {
            if !riot_protocol::secret::valid_env_name(n) {
                return Err(ValidationError::rejected(format!("`${{env:{n}}}` 里的变量名不合法。")));
            }
        }
        let dest = riot_protocol::secret::Destination::Web(
            riot_protocol::secret::url_host(url).unwrap_or_default(),
        );
        for n in &names {
            if let crate::user_env::Lookup::Found { scope, .. } =
                crate::user_env::lookup(ctx.session_id.as_str(), n)
                && !riot_protocol::secret::scope_allows(&scope, &dest)
            {
                return Err(ValidationError::rejected(crate::secrets::out_of_scope_hint(
                    n, &scope, &dest,
                )));
            }
        }
        Ok(())
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        let names = replay_secret_names(input);
        let host = input
            .get("url")
            .and_then(|v| v.as_str())
            .and_then(riot_protocol::secret::url_host)
            .unwrap_or_default();
        if let Some(ask) = crate::secrets::consent(
            &names,
            "web",
            ui_text!("tools.ask.secret.request", names = names.join(", "), host = host),
            ctx,
            true,
        ) {
            return ask;
        }
        pentest_action(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let url = input
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let method = input
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_uppercase();
        // 请求头的值和请求体里的 `${env:}` 在这里换成真值，去向就是这个 URL 的
        // host，在这一层核对范围。之后的重定向可能把请求带去别的站点，那一段
        // 由宿主按 `carries_secret` 拦（见 `ReplayOptions`）。
        let dest = riot_protocol::secret::Destination::Web(
            riot_protocol::secret::url_host(&url).unwrap_or_default(),
        );
        let mut used = Vec::new();
        let mut headers = input
            .get("headers")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if let Some(obj) = headers.as_object_mut() {
            for v in obj.values_mut() {
                if let Some(t) = v.as_str() {
                    match crate::secrets::expand(&ctx, t, Some(&dest), &mut used).await {
                        Ok(x) => *v = serde_json::Value::String(x),
                        Err(hint) => return ToolOutcome::failed(hint),
                    }
                }
            }
        }
        let body = match input.get("body").and_then(|v| v.as_str()) {
            Some(b) => match crate::secrets::expand(&ctx, b, Some(&dest), &mut used).await {
                Ok(x) => Some(x),
                Err(hint) => return ToolOutcome::failed(hint),
            },
            None => None,
        };
        if let Some(save_as) = save_as_arg(&input) {
            let outcome = capture_replay(&ctx, &input, save_as, &url, &method, headers, body).await;
            return crate::secrets::scrub_outcome(outcome, &used);
        }
        let save = save_requested(&input);
        let opts = replay_options(&input);
        let outcome = match ctx
            .browser
            .replay(&url, &method, headers, body, save, opts)
            .await
        {
            Ok(out) if save => save_replay(&ctx, &out).await,
            Ok(out) => ToolOutcome::ok_text(out),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        };
        crate::secrets::scrub_outcome(outcome, &used)
    }
}

/// replay 的 `save_as`：发请求、从响应里取值存进会话层，响应本身不给模型看。
async fn capture_replay(
    ctx: &ToolContext,
    input: &serde_json::Value,
    save_as: &str,
    url: &str,
    method: &str,
    headers: serde_json::Value,
    body: Option<String>,
) -> ToolOutcome {
    let raw = match ctx
        .browser
        .replay(url, method, headers, body, true, replay_options(input))
        .await
    {
        Ok(r) => r,
        Err(e) => return ToolOutcome::failed(interact_hint(e)),
    };
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return ToolOutcome::failed(format!("重放失败：{err}"));
    }
    let status = v.get("status").and_then(|s| s.as_i64()).unwrap_or(0);
    let note = redirect_note(&v);
    // 值是从最终落脚的那个站点取到的，范围也按它算 —— 跟着重定向换了站点还
    // 记成起点的话，这个值之后就只能送给一个不该拿到它的站点。
    let url = v
        .get("url")
        .and_then(|u| u.as_str())
        .filter(|u| !u.is_empty())
        .unwrap_or(url);
    let host = riot_protocol::secret::url_host(url).unwrap_or_default();
    let path_part = url
        .splitn(4, '/')
        .nth(3)
        .map(|p| format!("/{}", p.split(['?', '#']).next().unwrap_or_default()))
        .unwrap_or_else(|| "/".to_owned());
    let (value, what) = if let Some(h) = input.get("save_header").and_then(|v| v.as_str()) {
        let want = h.to_ascii_lowercase();
        let found = v
            .get("headers")
            .and_then(|o| o.as_object())
            .and_then(|o| o.iter().find(|(k, _)| k.to_ascii_lowercase() == want))
            .and_then(|(_, v)| v.as_str())
            .map(ToOwned::to_owned);
        (found, format!("响应头 {h}"))
    } else {
        let body = v.get("body").and_then(|b| b.as_str()).unwrap_or_default();
        match input.get("json_path").and_then(|p| p.as_str()) {
            Some(p) => (
                serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|j| json_at(&j, p)),
                format!("响应里的 {p}"),
            ),
            None => (Some(body.to_owned()), "响应体".to_owned()),
        }
    };
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return ToolOutcome::failed(format!(
            "状态 {status}：响应里没有找到要存的{what}，什么都没存。{note}先不带 save_as 重放一次\
             看看响应长什么样（值会被遮住，但结构看得到）。"
        ));
    };
    let source = format!("{host} 的 {method} {path_part} {what}");
    match crate::secrets::capture(
        ctx,
        save_as,
        value,
        &source,
        riot_protocol::secret::web_scope_for(&host),
    )
    .await
    {
        Ok(text) => ToolOutcome::ok_text(format!("状态 {status}。{note}{text}")),
        Err(e) => ToolOutcome::failed(e),
    }
}

/// 完整 JSON 里带着"停在跨站点重定向上"时的说明，没有就是空串。
fn redirect_note(v: &serde_json::Value) -> String {
    v.get("redirect_blocked")
        .and_then(|t| t.as_str())
        .map(riot_protocol::browser::redirect_blocked_note)
        .unwrap_or_default()
}

// ── 存响应体（detail / replay 的 save）──────────────────

fn save_requested(input: &serde_json::Value) -> bool {
    input.get("save").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// replay `full` 回来的 JSON（见 `BrowserAccess::replay`）→ 存文件。
async fn save_replay(ctx: &ToolContext, raw: &str) -> ToolOutcome {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return ToolOutcome::failed(format!("重放失败：{err}"));
    }
    let Some(body) = v.get("body").and_then(|b| b.as_str()) else {
        return ToolOutcome::failed("重放没有拿到响应。");
    };
    let status = v.get("status").and_then(|s| s.as_i64()).unwrap_or(0);
    let ctype = v
        .pointer("/headers/content-type")
        .and_then(|c| c.as_str())
        .unwrap_or("未知");
    let mut prefix = format!("状态：{status}，Content-Type：{ctype}\n");
    let note = redirect_note(&v);
    if !note.is_empty() {
        prefix.push_str(&note);
        prefix.push('\n');
    }
    if v.get("truncated").and_then(|t| t.as_bool()) == Some(true) {
        prefix.push_str("注意：响应太大，只存了前面一部分。\n");
    }
    save_body(ctx, &format!("replay-{}", ctx.tool_use_id.as_str()), body, prefix).await
}

/// 把响应体写进会话的产物目录，回给模型路径、大小和数据形状。
///
/// 只回形状不回全文：拿数据做处理时，模型要知道的是字段和格式，算交给
/// 脚本。全文进上下文既贵又挤掉别的。
async fn save_body(ctx: &ToolContext, stem: &str, body: &str, prefix: String) -> ToolOutcome {
    let (kind, shape) = super::data_shape::describe(body);
    // 请求号形如 `1234.5`：文件名里只留字母数字和 `-`。
    let stem: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    let path = ctx.artifacts_dir.join(format!("{stem}.{}", kind.extension()));
    if let Err(e) = ctx.fs.write(&path, body.as_bytes()).await {
        // 写不进也别把全文塞进上下文 —— 如实说写失败。
        return ToolOutcome::failed(format!("拿到了响应体（{} 字节），但写文件失败：{e}", body.len()));
    }
    ToolOutcome::ok_text(format!(
        "{prefix}完整响应体已存到 {}（{} 字节）。\n\n数据形状：\n{shape}\n\n\
         用脚本（python / jq / node）读这个文件处理，不要把全文读进对话。",
        path.display(),
        body.len(),
    ))
}

// ── 拦截/改包（主动）──────────────────────────────────

/// 拦截的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct InterceptInput {
    /// block（阻断）、fulfill（伪造响应）、modify（改请求）、list（列规则）、
    /// clear（清空）。
    action: String,
    /// 匹配请求 URL 的子串。block/fulfill/modify 必填。
    #[serde(default)]
    url_pattern: Option<String>,
    /// modify 时：要设置/覆盖的请求头（键值对对象）。Host、Content-Length 这类
    /// 由浏览器自己管的头改不了。
    #[serde(default)]
    headers: Option<serde_json::Value>,
    /// modify 时：要删除的请求头名列表。
    #[serde(default)]
    remove_headers: Option<Vec<String>>,
    /// fulfill 时伪造的状态码，200..599。默认 200。
    #[serde(default)]
    status: Option<u32>,
    /// fulfill 时伪造的响应体；modify 时是替换后的请求体。
    #[serde(default)]
    body: Option<String>,
}

/// 浏览器自己管、不许改的请求头。改了 Chromium 会拒掉整次放行，请求发不出去。
pub const BROWSER_MANAGED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "trailer",
    "te",
    "upgrade",
    "keep-alive",
    "cookie2",
];

/// 这个头在改包时能不能设。
fn is_browser_managed(name: &str, value: &str) -> bool {
    let name = name.to_ascii_lowercase();
    BROWSER_MANAGED_HEADERS.contains(&name.as_str())
        || name.starts_with("proxy-")
        || (name == "connection" && value.eq_ignore_ascii_case("upgrade"))
}

/// modify 要设置的请求头。
fn intercept_set_headers(input: &serde_json::Value) -> std::collections::BTreeMap<String, String> {
    input
        .get("headers")
        .and_then(|v| v.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// modify 要删除的请求头名。
fn intercept_remove_headers(input: &serde_json::Value) -> Vec<String> {
    input
        .get("remove_headers")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub struct BrowserIntercept;

#[async_trait::async_trait]
impl Tool for BrowserIntercept {
    fn name(&self) -> &'static str {
        BROWSER_INTERCEPT
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Intercepts and rewrites traffic in the current tab. `action` is `block` \
             (drop requests matching `url_pattern`), `fulfill` (return a fabricated \
             response from `status` + `body`, to see how the front end handles errors \
             and malformed data), `modify` (rewrite a matching request before it is sent: \
             set/replace headers via `headers`, remove headers via `remove_headers`, \
             and/or replace the request body via `body`), `list`, or `clear`. `block`, \
             `fulfill` and `modify` need `url_pattern` (a substring of the request URL); \
             `modify` also needs at least one of `headers`, `remove_headers`, or `body`.\n\
             \n\
             - Rules apply to the active tab and match by URL substring; the first \
             matching rule wins.\n\
             - Rules persist for the session. ALWAYS `clear` when you are done — a \
             forgotten rule makes every later observation wrong, and the symptom looks \
             like a bug in the page.\n\
             - `list` first when a page behaves oddly after you have been intercepting; \
             suspect your own rules before the application.\n\
             - Headers the browser manages itself (`Host`, `Content-Length`, \
             `Transfer-Encoding`, `Proxy-*`, ...) cannot be set here; send those with \
             {BROWSER_REPLAY}.\n\
             - Just watching traffic is {BROWSER_NETWORK}. Do not install rules to \
             observe."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(InterceptInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let p = input
            .get("url_pattern")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match input.get("action").and_then(|v| v.as_str()).unwrap_or("") {
            "block" => ui_text!("tools.browser.intercept.block", pattern = p),
            "fulfill" => ui_text!("tools.browser.intercept.fulfill", pattern = p),
            "modify" => ui_text!("tools.browser.intercept.modify", pattern = p),
            "list" => ui_text!("tools.browser.intercept.list"),
            "clear" => ui_text!("tools.browser.intercept.clear"),
            _ => ui_text!("tools.browser.intercept.any"),
        }
    }

    fn is_read_only(&self, input: &serde_json::Value) -> bool {
        input.get("action").and_then(|v| v.as_str()) == Some("list")
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("action").and_then(|v| v.as_str()) {
            Some("list" | "clear") => Ok(()),
            Some("block" | "fulfill") => {
                if input
                    .get("url_pattern")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .is_none()
                {
                    return Err(ValidationError::rejected(
                        "block/fulfill 要给 url_pattern。",
                    ));
                }
                if let Some(s) = input.get("status").filter(|s| !s.is_null())
                    && !s.as_u64().is_some_and(|s| (200..=599).contains(&s))
                {
                    return Err(ValidationError::rejected(
                        "status 要是 200..599 之间的整数。",
                    ));
                }
                check_request_parts(input)
            }
            Some("modify") => {
                if input
                    .get("url_pattern")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .is_none()
                {
                    return Err(ValidationError::rejected("modify 要给 url_pattern。"));
                }
                check_request_parts(input)?;
                if let Some((k, _)) = intercept_set_headers(input)
                    .iter()
                    .find(|(k, v)| is_browser_managed(k, v))
                {
                    return Err(ValidationError::rejected(format!(
                        "请求头 {k} 由浏览器自己管，拦截时改不了。要发自定义的 {k}，用 \
                         {BROWSER_REPLAY} 走默认的宿主通道。"
                    )));
                }
                if let Some(rh) = input.get("remove_headers")
                    && !rh.is_null()
                {
                    let Some(arr) = rh.as_array() else {
                        return Err(ValidationError::rejected(
                            "remove_headers 要是字符串数组。",
                        ));
                    };
                    if arr.iter().any(|v| !v.is_string()) {
                        return Err(ValidationError::rejected(
                            "remove_headers 要是字符串数组。",
                        ));
                    }
                }
                let has_set = input
                    .get("headers")
                    .and_then(|v| v.as_object())
                    .is_some_and(|o| !o.is_empty());
                let has_remove = input
                    .get("remove_headers")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| !a.is_empty());
                let has_body = input.get("body").and_then(|v| v.as_str()).is_some();
                if !has_set && !has_remove && !has_body {
                    return Err(ValidationError::rejected(
                        "modify 至少要给 headers、remove_headers 或 body 之一。",
                    ));
                }
                Ok(())
            }
            _ => Err(ValidationError::rejected(
                "action 要是 block / fulfill / modify / list / clear。",
            )),
        }
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        // list/clear 只是看/清规则；其余动作走主动渗透放行。
        match input.get("action").and_then(|v| v.as_str()) {
            Some("list" | "clear") => read_current_page(),
            _ => pentest_action(ctx),
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let action = input
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let pattern = input
            .get("url_pattern")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let op = match action {
            "list" => InterceptOp::List,
            "clear" => InterceptOp::Clear,
            "block" => InterceptOp::Block {
                url_pattern: pattern,
            },
            "fulfill" => InterceptOp::Fulfill {
                url_pattern: pattern,
                status: input
                    .get("status")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(200) as u32,
                body: input
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned(),
            },
            "modify" => InterceptOp::Modify {
                url_pattern: pattern,
                set_headers: intercept_set_headers(&input),
                remove_headers: intercept_remove_headers(&input),
                body: input
                    .get("body")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
            },
            other => return ToolOutcome::failed(format!("不认识的 action: {other}")),
        };
        match ctx.browser.intercept(op).await {
            Ok(out) => ToolOutcome::ok_text(out),
            Err(e) => ToolOutcome::failed(interact_hint(e)),
        }
    }
}

// ── 密钥泄露扫描（被动）───────────────────────────────

pub struct BrowserSecrets;

#[async_trait::async_trait]
impl Tool for BrowserSecrets {
    fn name(&self) -> &'static str {
        BROWSER_SECRETS
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Scans the current page's HTML and inline scripts for leaked keys and \
             credentials: AWS keys, Google/GitHub/Slack tokens, OpenAI/Anthropic and \
             Stripe keys, Aliyun AccessKeys, JWTs, private keys, Bearer tokens, and \
             `api_key`/`secret`/`password` assignments. Matched values are masked in the \
             output.\n\
             \n\
             - Passive, and limited to the page that is already open. It sends no \
             traffic, so it is safe to run on any page you have legitimately loaded.\n\
             - It reads what was served. It does NOT scan the repository — search the \
             source separately for secrets in code.\n\
             - Do NOT try to unmask a hit or copy the raw value anywhere. Report which \
             kind of secret appeared and where it was served from.\n\
             - Bundled JS fetched as a separate file is not inline; check those through \
             {BROWSER_NETWORK} `detail` (or replay the script URL and save it)."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NoInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.secrets")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, _input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        // 取整页 HTML（含内联脚本）。外链 JS 不在这里 —— 那要另外抓，
        // 先覆盖最常见的"密钥硬编码在页面/内联脚本里"。
        let html = match ctx
            .browser
            .evaluate("document.documentElement.outerHTML")
            .await
        {
            Ok(h) => h,
            Err(e) => return ToolOutcome::failed(interact_hint(e)),
        };
        let found = super::pentest::scan_secrets(&html);
        if found.is_empty() {
            ToolOutcome::ok_text("没扫到明显的密钥泄露。")
        } else {
            ToolOutcome::ok_text(format!("扫到疑似密钥泄露:\n{}", found.join("\n")))
        }
    }
}

// ── 接口/表单发现（被动）──────────────────────────────

pub struct BrowserDiscover;

#[async_trait::async_trait]
impl Tool for BrowserDiscover {
    fn name(&self) -> &'static str {
        BROWSER_DISCOVER
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Enumerates the current page's attack surface: forms (action, method, \
             fields) and in-page links. Passive, current page only.\n\
             \n\
             - This is where reconnaissance starts. Combine it with {BROWSER_NETWORK} \
             to build the endpoint inventory before touching anything.\n\
             - To cover a whole site rather than one page, use {BROWSER_CRAWL}.\n\
             - It reports structure, and nothing here sends a probe. Do NOT treat a \
             listed form as tested; probing is {BROWSER_FUZZ} or {BROWSER_REPLAY}."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(NoInput)
    }

    fn describe(&self, _input: &serde_json::Value) -> UiText {
        ui_text!("tools.browser.discover")
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        read_current_page()
    }

    async fn call(&self, _input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        // 页面里一趟取回表单和链接的结构，Rust 侧只做整形。
        let js = "JSON.stringify({ \
            forms: [...document.forms].map(f => ({ \
                action: f.action, method: (f.method||'get').toUpperCase(), \
                fields: [...f.elements].map(e => e.name).filter(Boolean) })), \
            links: [...new Set([...document.querySelectorAll('a[href]')].map(a => a.href))].slice(0, 100) \
        })";
        let raw = match ctx.browser.evaluate(js).await {
            Ok(r) => r,
            Err(e) => return ToolOutcome::failed(interact_hint(e)),
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
        let mut out = String::new();

        let forms = parsed["forms"].as_array().cloned().unwrap_or_default();
        out.push_str(&format!("表单（{}）:\n", forms.len()));
        for f in &forms {
            let fields = f["fields"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            out.push_str(&format!(
                "- {} {}  字段: [{fields}]\n",
                f["method"].as_str().unwrap_or("GET"),
                f["action"].as_str().unwrap_or("")
            ));
        }

        let links = parsed["links"].as_array().cloned().unwrap_or_default();
        out.push_str(&format!("\n链接（{}，最多 100）:\n", links.len()));
        for l in links.iter().filter_map(|v| v.as_str()) {
            out.push_str(&format!("- {l}\n"));
        }
        ToolOutcome::ok_text(out)
    }
}

// ── 参数 fuzzing（主动）─────────────────────────────

/// fuzz 的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct FuzzInput {
    /// 目标 URL（含协议）。可在 url、headers 的值或 body 里放字面量 `FUZZ`
    /// 标记注入位置，如 `https://api.test/search?q=FUZZ`。放进 url 的 payload
    /// 只补最少的编码（`#`、空白，和路径里的 `../`），`%`、`&`、`+` 原样发。
    url: String,
    /// HTTP 方法。默认 GET。
    #[serde(default)]
    method: Option<String>,
    /// 请求头，键值对对象；值里可以含 `FUZZ`。
    #[serde(default)]
    headers: Option<serde_json::Value>,
    /// 请求体；可以含 `FUZZ`。
    #[serde(default)]
    body: Option<String>,
    /// 自定义 payload 列表。省略则用内置的 XSS/SQLi/遍历/重定向/SSTI/命令注入探针集。
    #[serde(default)]
    payloads: Option<Vec<String>>,
    /// 每个请求之间的间隔毫秒数（0..5000）。默认 0。
    #[serde(default)]
    delay_ms: Option<u64>,
    /// 是否跟随重定向（宿主重放）。默认 false。
    #[serde(default)]
    follow_redirects: bool,
    /// 是否接受无效 TLS 证书（自签名靶站）。默认 false。
    #[serde(default)]
    insecure: bool,
    /// 单个请求的超时毫秒数，默认 30000。内置探针里有延迟 2 秒的几条，别设得
    /// 比那还短。
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub struct BrowserFuzz;

/// payload 放进 URL 之前补的编码。
///
/// 只编码那些**留着原样就到不了服务器**的字符：`#` 会把后面的参数一起变成
/// fragment 丢掉，换行和制表符会被 URL 解析器删掉，末尾的空格会被裁掉。
/// 路径里的 `../` 会在发送前被规整没，所以把它的斜杠编码掉，让它作为一整段
/// 送过去。
///
/// `[约束]` 不做完整的百分号编码。`%0d%0a`、`..%2f` 这类 payload 本来就是编码
/// 好的，再编一遍就废了；`&` 可能正是要注入的东西。
fn url_payload(payload: &str, in_path: bool) -> String {
    let dot_segments = in_path
        && payload
            .split(['/', '\\'])
            .any(|seg| matches!(seg, "." | ".."));
    let mut out = String::with_capacity(payload.len());
    for c in payload.chars() {
        match c {
            '#' => out.push_str("%23"),
            ' ' => out.push_str("%20"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            '/' if dot_segments => out.push_str("%2F"),
            // 路径里的反斜杠会被当成斜杠。
            '\\' if in_path => out.push_str("%5C"),
            c => out.push(c),
        }
    }
    out
}

/// 把模板里的 `FUZZ` 换成给定值：URL、请求头所有字符串值、请求体。
fn fuzz_request(input: &serde_json::Value, payload: &str) -> (String, serde_json::Value, Option<String>) {
    let template = input
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let (path, query) = template
        .find('?')
        .map_or((template, ""), |i| template.split_at(i));
    let url = path.replace("FUZZ", &url_payload(payload, true))
        + &query.replace("FUZZ", &url_payload(payload, false));
    let mut headers = input
        .get("headers")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if let Some(obj) = headers.as_object_mut() {
        for v in obj.values_mut() {
            if let Some(s) = v.as_str() {
                *v = serde_json::Value::String(s.replace("FUZZ", payload));
            }
        }
    }
    let body = input
        .get("body")
        .and_then(|v| v.as_str())
        .map(|b| b.replace("FUZZ", payload));
    (url, headers, body)
}

/// 请求之间等待 `delay_ms`；等待期间用户按停就返回 false。
async fn fuzz_delay(ctx: &ToolContext, delay_ms: u64) -> bool {
    if delay_ms == 0 {
        return !ctx.cancel.is_cancelled();
    }
    tokio::select! {
        _ = ctx.clock.sleep_ms(delay_ms) => !ctx.cancel.is_cancelled(),
        _ = ctx.cancel.cancelled() => false,
    }
}

/// 把宿主/页面重放返回的完整 JSON 解析成 [`FuzzResp`]。
fn parse_fuzz_resp(raw: &str) -> super::pentest::FuzzResp {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return super::pentest::FuzzResp {
            error: Some(err.to_owned()),
            elapsed_ms: v.get("elapsed_ms").and_then(|n| n.as_u64()).unwrap_or(0),
            ..Default::default()
        };
    }
    // 没有状态码就不是一份响应。当成空响应往下走的话，整轮都在拿空白比空白。
    let Some(status) = v.get("status").and_then(|s| s.as_i64()) else {
        return super::pentest::FuzzResp {
            error: Some("重放没有返回能识别的响应".to_owned()),
            ..Default::default()
        };
    };
    let headers = v
        .get("headers")
        .and_then(|h| h.as_object())
        .map(|o| {
            o.iter()
                .map(|(k, val)| (k.clone(), val.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    super::pentest::FuzzResp {
        status: Some(status),
        headers,
        body: v
            .get("body")
            .and_then(|b| b.as_str())
            .unwrap_or_default()
            .to_owned(),
        elapsed_ms: v.get("elapsed_ms").and_then(|n| n.as_u64()).unwrap_or(0),
        error: None,
    }
}

#[async_trait::async_trait]
impl Tool for BrowserFuzz {
    fn name(&self) -> &'static str {
        BROWSER_FUZZ
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        "Sends payloads into one or more injection points and compares each response \
         against a baseline: reflected XSS, SQL injection, open redirects, timing-based \
         injection and state anomalies show up here. Put `FUZZ` wherever the payload \
         should go — in the url (`https://api.test/s?q=FUZZ`), in header values, and/or \
         in the body; every occurrence is replaced for each request. Omit `payloads` to \
         use the built-in probe set (includes two-second delay probes, so a default run \
         takes a few seconds; pass `delay_ms` to throttle between requests). Requests \
         go through the host HTTP client by default (no CORS limit) and carry the \
         browser session cookies; `follow_redirects` defaults to false so open-redirect \
         responses keep their 3xx and `Location`. `insecure: true` accepts self-signed \
         TLS certificates; `timeout_ms` overrides the default 30-second timeout."
            .to_owned()
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(FuzzInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let u = input.get("url").and_then(|v| v.as_str()).unwrap_or("...");
        ui_text!("tools.browser.fuzz", url = u)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let url = input.get("url").and_then(|v| v.as_str()).unwrap_or_default();
        if target_host(url).is_none() {
            return Err(ValidationError::rejected("url 要是含协议的完整地址。"));
        }
        check_request_parts(input)?;
        if let Some(p) = input.get("payloads").filter(|p| !p.is_null())
            && !p
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(|v| v.is_string()))
        {
            return Err(ValidationError::rejected(
                "payloads 要是非空的字符串数组；想用内置的探针就别传这个参数。",
            ));
        }
        // `#` 后面的部分不会发给服务器，占位符放那儿等于没放。
        let has_fuzz = url
            .split('#')
            .next()
            .is_some_and(|sent| sent.contains("FUZZ"))
            || input
                .get("body")
                .and_then(|v| v.as_str())
                .is_some_and(|b| b.contains("FUZZ"))
            || input
                .get("headers")
                .and_then(|v| v.as_object())
                .is_some_and(|o| {
                    o.values()
                        .any(|v| v.as_str().is_some_and(|s| s.contains("FUZZ")))
                });
        if !has_fuzz {
            return Err(ValidationError::rejected(
                "url（`#` 之前的部分）、headers 或 body 里至少要有一处 FUZZ 占位符标记注入点。",
            ));
        }
        Ok(())
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        pentest_action(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let method = input
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_uppercase();
        let delay_ms = input
            .get("delay_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(5_000);
        let opts = ReplayOptions {
            via: ReplayVia::Host,
            follow_redirects: input
                .get("follow_redirects")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            insecure: input
                .get("insecure")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            timeout_ms: input.get("timeout_ms").and_then(|v| v.as_u64()),
            // fuzz 的入参不展开 `${env:}`。
            carries_secret: false,
        };

        // 基线:所有 FUZZ 位置换成无害串，作为对比。
        let (b_url, b_headers, b_body) = fuzz_request(&input, "riotbaseline");
        let baseline_raw = match ctx
            .browser
            .replay(&b_url, &method, b_headers, b_body, true, opts.clone())
            .await
        {
            Ok(b) => b,
            Err(e) => return ToolOutcome::failed(interact_hint(e)),
        };
        let baseline = parse_fuzz_resp(&baseline_raw);
        if let Some(err) = &baseline.error {
            return ToolOutcome::failed(format!(
                "基线请求失败：{err}。先检查 url / method / headers 是否有效。"
            ));
        }

        // payload 集:自定义优先，否则内置。
        let custom = input.get("payloads").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        });
        let jobs: Vec<(String, String)> = match &custom {
            Some(list) => list
                .iter()
                .map(|p| (p.clone(), "自定义".to_owned()))
                .collect(),
            None => super::pentest::default_payloads()
                .into_iter()
                .map(|p| (p.value.to_owned(), p.intent.to_owned()))
                .collect(),
        };

        let mut report = String::from("fuzz 结果:\n");
        if let Some(sig) = super::pentest::sql_error(&baseline.body) {
            report.push_str(&format!(
                "注意：无害的基线值也让响应里出现了 `{sig}`。可能只是页面自己的文字，也可能\
                 参数没加引号、普通字符串就能打出数据库报错 —— 单独重放一次基线看看。之后\
                 只报基线里没有的报错特征。\n"
            ));
        }
        let mut any = false;
        let mut hits = 0usize;
        let mut first = true;
        for (payload, intent) in jobs {
            // 取消要及时响应 —— fuzz 是一串请求，用户按停不该还在打。
            if ctx.cancel.is_cancelled() {
                report.push_str("（已取消）\n");
                break;
            }
            if !first && delay_ms > 0 && !fuzz_delay(&ctx, delay_ms).await {
                report.push_str("（已取消）\n");
                break;
            }
            first = false;
            let (url, headers, body) = fuzz_request(&input, &payload);
            let raw = match ctx
                .browser
                .replay(&url, &method, headers, body, true, opts.clone())
                .await
            {
                Ok(r) => r,
                Err(e) => return ToolOutcome::failed(interact_hint(e)),
            };
            let resp = parse_fuzz_resp(&raw);
            let signals = super::pentest::analyze_fuzz(&payload, &baseline, &resp);
            if !signals.is_empty() {
                any = true;
                hits += 1;
                report.push_str(&format!(
                    "\n[{intent}] payload {payload:?}（耗时 {}ms）\n",
                    resp.elapsed_ms
                ));
                for s in signals {
                    report.push_str(&format!("  ⚠ {s}\n"));
                }
            }
        }
        if !any {
            report.push_str("所有 payload 都没看出异常反应。\n");
        } else {
            report.push_str(&format!("\n共 {hits} 条 payload 触发信号。\n"));
        }
        ToolOutcome::ok_text(report)
    }
}

// ── 发现报告 ──────────────────────────────────────────

/// 报告的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct ReportInput {
    /// 目标（域名/URL/系统名），写进报告抬头。
    #[serde(default)]
    target: Option<String>,
    /// 发现列表。每条:title、severity（critical/high/medium/low/info）、
    /// evidence（证据/PoC）、remediation（修复建议）。
    findings: Vec<serde_json::Value>,
}

pub struct BrowserReport;

#[async_trait::async_trait]
impl Tool for BrowserReport {
    fn name(&self) -> &'static str {
        BROWSER_REPORT
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        "Collects the findings gathered during a security review into a \
         structured Markdown report and writes it to a file. Each entry in `findings` \
         gives a title, a severity (critical/high/medium/low/info), the evidence, and a \
         remediation. Entries are ordered by severity; returns the full report text and \
         the saved path."
            .to_owned()
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(ReportInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let n = input
            .get("findings")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        ui_text!("tools.browser.report", count = n)
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        // 只往会话工件目录写一个报告文件，不碰工作区、不触网。
        true
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        // 只写会话自己的工件目录（和截图落盘同类），不需要问。
        PermissionResult::Allow {
            updated_input: None,
            reason: DecisionReason::Preapproved {
                what: "把发现写成报告文件".into(),
            },
        }
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("findings") {
            Some(serde_json::Value::Array(_)) => Ok(()),
            _ => Err(ValidationError::rejected("findings 要是发现对象的数组。")),
        }
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let target = input
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let findings = input
            .get("findings")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let report = super::pentest::format_report(target, &findings);

        // 落盘到会话工件目录，给用户一个能直接交付的文件。写不进不算失败 ——
        // 报告全文照样在结果里（和截图落盘的降级同理）。
        let path = ctx
            .artifacts_dir
            .join(format!("report-{}.md", ctx.tool_use_id.as_str()));
        let saved = ctx.fs.write(&path, report.as_bytes()).await.is_ok();

        if saved {
            ToolOutcome::ok_text(format!("报告已存到 {}\n\n{report}", path.display()))
        } else {
            ToolOutcome::ok_text(report)
        }
    }
}

// ── 爬虫/站点地图（主动）──────────────────────────────

/// 爬虫的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct CrawlInput {
    /// 起点 URL（含协议）。只爬**同 host** 的页面。
    url: String,
    /// 最多爬几页。默认 10，上限 30 —— 爬虫会实际逐页导航，不设上限会失控。
    #[serde(default)]
    max_pages: Option<usize>,
    /// 最多跟到多深的链接（0 = 只爬起点页）。默认 2，上限 4。
    #[serde(default)]
    max_depth: Option<usize>,
}

pub struct BrowserCrawl;

/// 一次爬取最多访问多少页的硬上限。
const CRAWL_CAP: usize = 30;
/// 爬取深度上限。
const CRAWL_MAX_DEPTH: usize = 4;

#[async_trait::async_trait]
impl Tool for BrowserCrawl {
    fn name(&self) -> &'static str {
        BROWSER_CRAWL
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        "Crawls the same site starting from a URL and builds a site map: each page's \
         title, depth, forms (method, action, field names), and link count. Used for \
         reconnaissance — mapping the attack surface of a target. It actually navigates \
         page by page (default cap 10 pages, `max_pages` up to 30; `max_depth` defaults \
         to 2 and goes up to 4, 0 = the start page only) and only follows links on the \
         same host."
            .to_owned()
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(CrawlInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        let u = input.get("url").and_then(|v| v.as_str()).unwrap_or("...");
        ui_text!(
            "tools.browser.crawl",
            url = u.chars().take(60).collect::<String>()
        )
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    fn interrupt_behavior(&self) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("url").and_then(|v| v.as_str()) {
            Some(u) if target_host(u).is_some() => Ok(()),
            _ => Err(ValidationError::rejected("url 要是含协议的完整地址。")),
        }
    }

    fn check_permissions(
        &self,
        _input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        pentest_action(ctx)
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let start = input
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let Some(host) = target_host(&start) else {
            return ToolOutcome::failed("url 要是含协议的完整地址。");
        };
        let max = input
            .get("max_pages")
            .and_then(serde_json::Value::as_u64)
            .map_or(10, |n| n as usize)
            .clamp(1, CRAWL_CAP);
        let max_depth = input
            .get("max_depth")
            .and_then(serde_json::Value::as_u64)
            .map_or(2, |n| n as usize)
            .min(CRAWL_MAX_DEPTH);

        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<(String, usize)> =
            std::collections::VecDeque::from([(start, 0)]);
        let mut sitemap = String::new();
        let mut pages = 0;

        while let Some((u, depth)) = queue.pop_front() {
            if pages >= max || ctx.cancel.is_cancelled() {
                break;
            }
            if visited.contains(&u) {
                continue;
            }
            visited.insert(u.clone());
            pages += 1;

            if let Err(e) = ctx.browser.navigate(&u).await {
                sitemap.push_str(&format!("- {u}  (打不开:{e})\n"));
                continue;
            }
            // 一趟取回标题、表单明细、链接（绝对 URL）。
            let js = "JSON.stringify({ \
                title: document.title, \
                forms: [...document.forms].map(f => ({ \
                    action: f.action, method: (f.method||'get').toUpperCase(), \
                    fields: [...f.elements].map(e => e.name).filter(Boolean) })), \
                links: [...new Set([...document.querySelectorAll('a[href]')].map(a => a.href))] })";
            let raw = match ctx.browser.evaluate(js).await {
                Ok(r) => r,
                Err(e) => return ToolOutcome::failed(interact_hint(e)),
            };
            let parsed: serde_json::Value =
                serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            let title = parsed["title"].as_str().unwrap_or("");
            let links: Vec<String> = parsed["links"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            sitemap.push_str(&format!(
                "- {u}  「{title}」(深度 {depth}, 链接 {})\n",
                links.len()
            ));
            if let Some(forms) = parsed["forms"].as_array() {
                for f in forms {
                    let fields = f["fields"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    sitemap.push_str(&format!(
                        "    表单: {} {}  字段: [{fields}]\n",
                        f["method"].as_str().unwrap_or("GET"),
                        f["action"].as_str().unwrap_or("")
                    ));
                }
            }
            if depth < max_depth {
                for next in super::pentest::crawl_next(&links, &host, &visited) {
                    if !queue.iter().any(|(q, _)| q == &next) {
                        queue.push_back((next, depth + 1));
                    }
                }
            }
        }

        let head = if ctx.cancel.is_cancelled() {
            format!("爬取被取消，已访问 {pages} 页:\n")
        } else {
            format!("站点地图（{host}，访问了 {pages} 页，最大深度 {max_depth}）:\n")
        };
        ToolOutcome::ok_text(format!("{head}{sitemap}"))
    }
}

// ── 请用户接管 ─────────────────────────────────────────

/// 接管握手的入参。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct HandoffInput {
    /// 要请用户在浏览器面板里亲自完成的事，一句话（如"登录你的账号"、
    /// "输入短信验证码"）。会原样显示在给用户的卡片上。
    prompt: String,
    /// 本机浏览器的登录态。必填，逼模型在请用户登录之前先想一遍：这个站
    /// 用户很可能在 Chrome 里早就登着，搬过来比让人再登一次省事。
    local_login: LocalLogin,
}

/// 请用户接管之前，本机浏览器的登录态查过没有。
///
/// `[约束]` 必填而不是写在说明里：说明里的"先查本机"实测会被跳过 ——
/// 模型看到登录墙就已经决定交出去了，调工具时不会回头读那一句。字段要填，
/// 它就得先回答这个问题。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
enum LocalLogin {
    /// This step is not signing in (a captcha, 2FA code, payment confirmation
    /// or a dialog that needs a real person).
    NotSignIn,
    /// You checked the browsers on this machine and none of them holds a login
    /// for this site.
    NoneFound,
    /// You offered to reuse a login from a browser on this machine and the user
    /// said no, or reusing it did not get past the login wall.
    UserDeclined,
}

/// `local_login` 认得的值，和 [`LocalLogin`] 的序列化名对齐。
const LOCAL_LOGIN_VALUES: [&str; 3] = ["not_sign_in", "none_found", "user_declined"];

pub struct BrowserHandoff;

#[async_trait::async_trait]
impl Tool for BrowserHandoff {
    fn name(&self) -> &'static str {
        BROWSER_HANDOFF
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Hands the current step to the user to perform in the browser panel — for \
             things only they can do: signing in, clearing a captcha or 2FA, confirming \
             a payment, clicking a dialog that has to be a real person. A card appears in \
             the conversation; you continue only after they finish in the panel and click \
             Allow, and they may also decline (abandoning this path).\n\
             \n\
             - Write `prompt` so it is clear what they must do. Before using it you have \
             usually already seen the blocker with {BROWSER_VIEW} / {BROWSER_SNAPSHOT} — \
             a login wall or similar.\n\
             - Signing in: first check whether a browser on this machine (Chrome, \
             Edge, Safari…) already holds a login for that site. If it does, offer to \
             reuse it instead of making them sign in again, and only call this tool if \
             none is found or they decline — `local_login` records which. Ask first: reading \
             another browser's store may raise a system prompt. Move the values without \
             seeing them, one approval per step: read all of the site's cookies in ONE \
             command that prints a JSON object and sets `capture_stdout_json: true` and \
             `capture_scope: [\"web:<that site>\"]`, then write them all in ONE \
             {BROWSER_SET_COOKIE} call with `cookies`, each value `${{env:NAME}}` — and \
             reload. Never print a cookie value.\n\
             - After they finish, the page has changed. Re-run {BROWSER_SNAPSHOT} / \
             {BROWSER_VIEW} before continuing; NEVER reuse the earlier element numbering.\n\
             - This is not a permission request, it is asking a human to act, so it FAILS \
             when nobody is at the keyboard (unattended runs). In that case switch to \
             another route or tell the user plainly where you are stuck."
        )
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(HandoffInput)
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match input.get("prompt").and_then(|v| v.as_str()) {
            Some(what) => ui_text!("tools.browser.handoff", prompt = what),
            None => ui_text!("tools.browser.handoffAny"),
        }
    }

    /// 模型这一步不碰页面，是把控制权交给用户 —— 从模型视角是只读的。
    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        true
    }

    /// 不能并行:用户接管期间会改页面状态（登录、跳转），别的浏览器工具
    /// 这时跑就落在一个正在变的页面上。和 AskUserQuestion 同理。
    fn is_concurrency_safe(&self, _input: &serde_json::Value) -> bool {
        false
    }

    fn result_budget(&self) -> ResultBudget {
        // 用户点完就继续，结果只有一句，落盘没意义。
        ResultBudget::Unlimited
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        match input.get("prompt").and_then(|v| v.as_str()) {
            Some(s) if !s.trim().is_empty() => {}
            _ => {
                return Err(ValidationError::rejected(
                    "prompt 不能为空:写清楚要用户在面板里做什么。",
                ));
            }
        }
        match input.get("local_login").and_then(|v| v.as_str()) {
            Some(v) if LOCAL_LOGIN_VALUES.contains(&v) => Ok(()),
            _ => Err(ValidationError::rejected(format!(
                "local_login 要填 {}。要请用户登录的话，先看本机浏览器（Chrome、Edge、\
                 Safari…）有没有这个站的登录态：有就问用户要不要复用，搬 Cookie 过来；\
                 没有（none_found）或用户不要（user_declined）再交给用户。\
                 不是登录（验证码、二次验证等）填 not_sign_in。",
                LOCAL_LOGIN_VALUES.join(" / ")
            ))),
        }
    }

    /// 永远 Ask —— 这个工具的全部意义就是停下来等用户在面板里操作。
    ///
    /// `[约束]` 理由用 [`DecisionReason::UserChoice`]，和 AskUserQuestion 同一个
    /// 暗号:它豁免「全部放行」档的放行收敛（那种模式下没有真人能接管，
    /// 于是超时按拒绝处理，模型得知"没人接管"而不是收到一个假的成功）。
    /// 写成别的理由，卡片会在 bypass / Unattended 下消失，模型拿一个空结果
    /// 继续，以为用户已经登录了。
    fn check_permissions(
        &self,
        input: &serde_json::Value,
        _ctx: &PermissionContext,
    ) -> PermissionResult {
        let message = match input.get("prompt").and_then(|v| v.as_str()) {
            Some(what) => ui_text!("tools.ask.browser.handoff", prompt = what),
            None => ui_text!("tools.ask.browser.handoffAny"),
        };
        PermissionResult::Ask {
            message,
            suggestions: Vec::new(),
            reason: DecisionReason::UserChoice { remembered: false },
        }
    }

    async fn call(&self, input: serde_json::Value, _ctx: ToolContext) -> ToolOutcome {
        // 走到 call = 用户点了「允许」，也就是"我做完了"。拒绝的话根本不会到这。
        let what = input
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        ToolOutcome::ok_text(format!(
            "用户已在面板里完成操作（{what}）。页面状态很可能变了 —— \
             先用 BrowserSnapshot 或 BrowserView 重新看当前页面，再继续，\
             不要沿用之前的元素编号。"
        ))
    }
}

// ── 共用 ──────────────────────────────────────────────

/// 会问一次权限的交互工具。滚动不在里面（它免确认），所以"总是允许"
/// 的建议覆盖这几个。填表和输入同级（都往页面里写内容），一并纳入 ——
/// 否则用户授权了"输入"、填表却又单独弹一次，是同一种动作问两遍。
/// 多步动作同理：它做的就是这几样，单独再问一次没有意义。
const INTERACT_TOOLS: [&str; 5] = [
    "BrowserClick",
    "BrowserType",
    "BrowserKey",
    "BrowserFillForm",
    "BrowserSteps",
];

/// 从入参里解析出定位目标（ref > selector > text）。三个都没有是 `None`。
fn target_from_input(input: &serde_json::Value) -> Option<Target> {
    if let Some(n) = input
        .get("ref")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    {
        return Some(Target::Ref(n));
    }
    if let Some(s) = input
        .get("selector")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(Target::Selector(s.to_owned()));
    }
    if let Some(t) = input
        .get("text")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
    {
        return Some(Target::Text(t.to_owned()));
    }
    None
}

/// 定位目标在弹窗那句话里的写法。
///
/// 不用 [`Target::describe`]：那是给模型的成句（"元素 [3]"），带语言；这里
/// 只要一个不用翻译的记号 —— 编号加方括号、选择器加反引号、文本加引号，
/// 词典里的句子把它当名词填进去。
fn target_arg(t: &Target) -> String {
    match t {
        Target::Ref(n) => format!("[{n}]"),
        Target::Selector(s) => format!("`{s}`"),
        Target::Text(text) => format!("“{text}”"),
    }
}

fn require_target(input: &serde_json::Value) -> Result<(), ValidationError> {
    if target_from_input(input).is_some() {
        return Ok(());
    }
    Err(ValidationError::rejected(
        "要指定元素:给 ref（BrowserSnapshot 行首的 [n]）、selector 或 text 之一。",
    ))
}

/// 交互工具的权限:默认问一次，用户点"总是允许"后整个会话不再问。
///
/// `[约束]` 建议要把三个交互工具**一起**记住。分开记的话，点击、输入、
/// 按键各弹一次窗 —— 三连问之后用户学到的是无脑点允许，那比一次授权
/// 三个工具危险得多。前端的"总是允许"会把整组建议一并带回。
///
/// `[约束]` 理由必须是 `Consent`:这是"没有规则命中时的例行询问"，
/// 「自动」该压得过它。写成别的理由会让「自动」档下还在弹窗
/// （见决策链第 3/5 步和 consent.rs 踩过的同一个坑）。
///
/// 规划模式下返回 Passthrough 交给决策链兜底 —— 那边对非只读工具的
/// 判定是**拒绝**。在这儿抢答成 Ask，等于把"不想让它动手"改成了
/// "问问看"，门反而开大了。
fn interact_consent(ctx: &PermissionContext) -> PermissionResult {
    if ctx.is_planning() {
        return PermissionResult::Passthrough;
    }
    PermissionResult::Ask {
        message: ui_text!("tools.ask.browser.interact"),
        suggestions: INTERACT_TOOLS
            .iter()
            .map(|t| PermissionUpdate::AddRule {
                tool: (*t).to_owned(),
                pattern: None,
                decision: RuleDecision::Allow,
                scope: UpdateScope::Session,
            })
            .collect(),
        reason: DecisionReason::Consent {
            what: "操作当前页面".into(),
        },
    }
}

/// 单个工具的"问一次、可总是允许"。用于 evaluate、cookies 这类强力但
/// 各自独立的工具（不像点击/输入/按键那样成组）。
///
/// `[约束]` 理由必须是 `Consent`、规划模式 Passthrough —— 和 [`interact_consent`]
/// 同一套道理:「自动」档该压得过它，规划模式交给决策链拒绝而不是在这儿抢答。
/// 别的工具要在页面里跑任意 JS 时，照 BrowserEvaluate 的规则判：整工具 deny
/// 拒、ask 规则照问（不让「自动」压过）、allow 规则放行（交回决策链，安全
/// 检查照做），其余是一次和 BrowserEvaluate 相同的例行确认。
fn evaluate_rules_verdict(ctx: &PermissionContext) -> PermissionResult {
    evaluate_rule_hit(ctx).unwrap_or_else(|| {
        single_consent(
            ctx,
            BROWSER_EVALUATE,
            ui_text!("tools.ask.browser.evaluate"),
            "evaluate",
        )
    })
}

/// BrowserEvaluate 的整工具规则命中了哪条：deny → `Deny`，ask → `Ask(Rule)`，
/// allow → `Passthrough`（交回决策链）。没有规则 → `None`，由调用方决定怎么问。
fn evaluate_rule_hit(ctx: &PermissionContext) -> Option<PermissionResult> {
    let rules = riot_permissions::RuleSet::new(ctx.rules.clone());
    if let Some(r) = rules.tool_rule(BROWSER_EVALUATE, RuleDecision::Deny) {
        return Some(PermissionResult::Deny {
            message: format!("`{BROWSER_EVALUATE}` 被规则禁用，截帧的 `step_js` 同样不能执行"),
            reason: DecisionReason::Rule {
                source: r.source,
                pattern: BROWSER_EVALUATE.to_owned(),
            },
        });
    }
    if let Some(r) = rules.tool_rule(BROWSER_EVALUATE, RuleDecision::Ask) {
        return Some(PermissionResult::Ask {
            message: ui_text!("tools.ask.browser.evaluate"),
            suggestions: Vec::new(),
            reason: DecisionReason::Rule {
                source: r.source,
                pattern: BROWSER_EVALUATE.to_owned(),
            },
        });
    }
    if rules.tool_rule(BROWSER_EVALUATE, RuleDecision::Allow).is_some() {
        return Some(PermissionResult::Passthrough);
    }
    None
}

/// 规划中要落盘的截图。和规划里的命令同一条规矩（`bash::in_planning`）：
/// **不动用户的东西**，别的照常。
///
/// - 落到临时目录（`save_to` 是 `/tmp`、`$TMPDIR` 下的绝对路径，判据和命令
///   共用 `scratch::is_scratch`），或不给 `save_to`（截帧落到会话工件目录，
///   在应用数据目录里、不在项目里）：改成一次例行询问交给权限档 —— 改前拍
///   基线、把草图渲染成 PNG 放进计划，都是规划里的正经活。
/// - 其余（相对路径落在项目里、家目录、别处）：不表态，决策链按"规划中
///   没人替它说话的写操作"拒掉。
///
/// `step_js` 照 BrowserEvaluate 的规则办：拒的拒、ask 规则照问（不让「自动」
/// 压过）、没规则就问的是"跑 JS"而不是"写文件"。
///
/// `[约束]` 这里的询问**不给**"总是允许"。给的是整工具 allow 规则 —— 规划
/// 认这种规则，点一次以后往项目里写也不拦了。
fn planning_screenshot_verdict(
    save_to: Option<PathBuf>,
    step_js: bool,
    ctx: &PermissionContext,
) -> PermissionResult {
    let fair_game = save_to.is_none_or(|p| {
        riot_permissions::bash::scratch::is_scratch(&p.to_string_lossy())
    });
    if !fair_game {
        return PermissionResult::Passthrough;
    }
    if step_js {
        match evaluate_rule_hit(ctx) {
            // 用户放行过 BrowserEvaluate：JS 不用问了，写盘那一问照下面走。
            Some(PermissionResult::Passthrough) => {}
            Some(hit) => return hit,
            None => {
                return PermissionResult::Ask {
                    message: ui_text!("tools.ask.browser.evaluate"),
                    suggestions: Vec::new(),
                    reason: DecisionReason::Consent {
                        what: "evaluate".to_owned(),
                    },
                };
            }
        }
    }
    PermissionResult::Ask {
        message: ui_text!("tools.ask.useTool", name = BROWSER_SCREENSHOT),
        suggestions: Vec::new(),
        reason: DecisionReason::Consent {
            what: "save_screenshot".to_owned(),
        },
    }
}

fn single_consent(
    ctx: &PermissionContext,
    tool: &str,
    message: UiText,
    what: &str,
) -> PermissionResult {
    if ctx.is_planning() {
        return PermissionResult::Passthrough;
    }
    PermissionResult::Ask {
        message,
        suggestions: vec![PermissionUpdate::AddRule {
            tool: tool.to_owned(),
            pattern: None,
            decision: RuleDecision::Allow,
            scope: UpdateScope::Session,
        }],
        reason: DecisionReason::Consent {
            what: what.to_owned(),
        },
    }
}

// ── 主动渗透动作的放行 ────────────────────────────────
//
// 主动渗透工具（重放、改包、fuzzing、爬虫）不再按 host 做授权 scope:
// 非规划模式直接预批准，规划模式交给决策链按写操作拒绝。
// `${env:}` 机密值仍有独立的确认与范围校验（见各工具自己的 check_permissions）。

/// 从一个 URL 或裸域名里取出 host（小写）。取不出返回 `None`。
fn target_host(url_or_host: &str) -> Option<String> {
    // 走浏览器那条校验：localhost / 内网 IP 也要能取出 host。
    if let Ok(u) = weburl::normalize_for_browser(url_or_host) {
        return u.host_str().map(str::to_ascii_lowercase);
    }
    // 裸域名:normalize 要求带协议，这里兜一下 host[:port] 形式。
    let h = url_or_host.trim();
    let host = h
        .split('/')
        .next()
        .unwrap_or(h)
        .split(':')
        .next()
        .unwrap_or(h);
    looks_like_host(host).then(|| host.to_ascii_lowercase())
}

fn looks_like_host(host: &str) -> bool {
    !host.is_empty() && (host.contains('.') || host.eq_ignore_ascii_case("localhost"))
}

/// 主动渗透动作的权限结论:非规划模式直接预批准，规划模式交给决策链拒绝。
fn pentest_action(ctx: &PermissionContext) -> PermissionResult {
    if ctx.is_planning() {
        return PermissionResult::Passthrough;
    }
    PermissionResult::Allow {
        updated_input: None,
        reason: DecisionReason::Preapproved {
            what: "主动渗透测试动作".into(),
        },
    }
}

/// 交互失败时给模型的话。两类失败的指引相反，见 [`InteractError`]。
fn interact_hint(e: InteractError) -> String {
    match e {
        InteractError::Unavailable(u) => unavailable_hint(&u),
        // 宿主已经把"下一步怎么办"（重新快照）写进消息里了。
        InteractError::Target(msg) => msg,
    }
}

/// 读当前页面的工具一律放行。
///
/// `[约束]` 这几个工具**不再单独征求同意**，因为进到这个页面时已经问过了。
///
/// 反过来做的代价很具体:模型改一次样式要截三次图，每次都弹窗的话，用户
/// 两分钟内就会去开「全部放行」—— 那比这里放行危险得多。真正的边界在
/// 导航那一步，守住它就够了。
fn read_current_page() -> PermissionResult {
    PermissionResult::Allow {
        updated_input: None,
        reason: DecisionReason::Preapproved {
            what: "读取当前已打开的页面".into(),
        },
    }
}

/// 浏览器用不了时给模型的话。
///
/// 要说清"这不是你的错，也不是重试能解决的" —— 否则模型会把同一个调用
/// 换个参数再来一遍，白烧几轮。
fn unavailable_hint(e: &BrowserUnavailable) -> String {
    format!("{e}\n浏览器不可用时不要重试，改用 WebFetch 读页面源码，或者请用户检查。")
}

/// 注册用。和 `builtin()` 分开是因为浏览器工具依赖宿主装配 —— 没装
/// 浏览器的构建（比如未来的 CLI）不该看到这几个工具。
///
/// 交互工具排在观察工具后面（prompt cache 的前缀顺序，见 builtin()），
/// 也暗合使用顺序:先看清页面，再动手。
pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(BrowserNavigate),
        Arc::new(BrowserSnapshot),
        Arc::new(BrowserScreenshot),
        Arc::new(BrowserView),
        Arc::new(BrowserConsole),
        Arc::new(BrowserClick),
        Arc::new(BrowserType),
        Arc::new(BrowserKey),
        Arc::new(BrowserScroll),
        Arc::new(BrowserWaitFor),
        Arc::new(BrowserHover),
        Arc::new(BrowserSelect),
        Arc::new(BrowserDrag),
        Arc::new(BrowserGo),
        Arc::new(BrowserTabs),
        Arc::new(BrowserEvaluate),
        Arc::new(BrowserUpload),
        Arc::new(BrowserCookies),
        Arc::new(BrowserSetCookie),
        Arc::new(BrowserNetwork),
        Arc::new(BrowserReplay),
        Arc::new(BrowserIntercept),
        Arc::new(BrowserSecrets),
        Arc::new(BrowserDiscover),
        Arc::new(BrowserFuzz),
        Arc::new(BrowserCrawl),
        Arc::new(BrowserReport),
        // 追加在末尾（prompt cache 前缀稳定性，同 builtin() 的规矩）——
        // 源码里这些工具和同类放在一起，注册顺序另论。
        Arc::new(BrowserFillForm),
        Arc::new(BrowserPerf),
        Arc::new(BrowserHandoff),
        Arc::new(BrowserSourceOf),
        Arc::new(BrowserReadTab),
        Arc::new(BrowserHar),
        Arc::new(BrowserSteps),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use riot_protocol::id::{SessionId, ToolUseId};
    use riot_protocol::permission::PermissionMode;
    use riot_protocol::tool::ProgressSink;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::testing::{FakeBrowser, FakeVision, FixedClock, NullFileState, NullFs, NullProc};

    fn ctx(shot: &str, vision: FakeVision) -> ToolContext {
        // NullFs 写不进任何东西 —— 顺便钉住"落盘失败只是少了路径，
        // 工具照常出结果"的降级行为。
        ctx_fs(shot, vision, Arc::new(NullFs))
    }

    fn ctx_fs(
        shot: &str,
        vision: FakeVision,
        fs: Arc<dyn riot_protocol::tool::FileSystem>,
    ) -> ToolContext {
        let browser = Arc::new(FakeBrowser {
            shot: shot.into(),
            ..FakeBrowser::default()
        });
        ctx_browser(browser, vision, fs)
    }

    fn ctx_browser(
        browser: Arc<FakeBrowser>,
        vision: FakeVision,
        fs: Arc<dyn riot_protocol::tool::FileSystem>,
    ) -> ToolContext {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let id = ToolUseId::from_raw("t1");
        ToolContext {
            session_id: SessionId::from_raw("s1"),
            tool_use_id: id.clone(),
            cwd: "/work".into(),
            artifacts_dir: "/artifacts".into(),
            cancel: CancellationToken::new(),
            progress: ProgressSink::new(id, tx),
            file_state: Arc::new(NullFileState),
            fs,
            proc: Arc::new(NullProc),
            web: Arc::new(riot_protocol::web::NoWeb),
            browser,
            terminal: Arc::new(riot_protocol::terminal::NoTerminal),
            jobs: std::sync::Arc::new(riot_protocol::jobs::NoJobs),
            vision: Arc::new(vision),
            clock: Arc::new(FixedClock::default()),
        }
    }

    /// 模型自己能看图时，图片原样交给它。
    #[tokio::test]
    async fn 能看图的模型直接拿到图片() {
        let out = BrowserScreenshot
            .call(serde_json::json!({}), ctx("SHOT", FakeVision::Direct))
            .await;
        let ToolOutcome::Ok { model_content, .. } = out else {
            panic!("应当成功：{out:?}");
        };
        let ToolResultContent::Image {
            media_type,
            data,
            path,
        } = model_content
        else {
            panic!("应当是图片内容块");
        };
        assert_eq!(data, "SHOT");
        assert_eq!(media_type, riot_protocol::browser::SHOT_MEDIA_TYPE);
        assert!(path.is_none(), "写不进盘就不带路径，而不是报错：{path:?}");
    }

    /// 看不了图的模型走视觉兼容，拿到的是转述文字；图片本体留给界面。
    ///
    /// `[约束]` 这条路必须**不返回纯图片**。返回了的话图片会在 provider 那层
    /// 被替换成一句话，模型只知道"有张图"，然后它会自己想办法 —— 去 shell 里
    /// 截整个屏幕。真实发生过。
    ///
    /// `[约束]` 图片也不能丢。DescribedImage 的 data 是界面上贴出来的那张图
    /// —— 只给文字的话，用户在工具卡片里看到的是一段写给模型的转述。
    #[tokio::test]
    async fn 看不了图的模型拿到转述文字() {
        let out = BrowserScreenshot
            .call(
                serde_json::json!({}),
                ctx("SHOT", FakeVision::Describe("{\"layout\":\"两栏\"}".into())),
            )
            .await;
        let ToolOutcome::Ok { model_content, .. } = out else {
            panic!("应当成功：{out:?}");
        };
        let ToolResultContent::DescribedImage {
            media_type,
            data,
            text,
            ..
        } = model_content
        else {
            panic!("应当是带转述的图片：{model_content:?}");
        };
        assert!(text.contains("两栏"), "要带上转述内容：{text}");
        assert_eq!(data, "SHOT", "图片本体要留给界面显示");
        assert_eq!(media_type, riot_protocol::browser::SHOT_MEDIA_TYPE);
    }

    /// 真实图片:原图落盘给界面，消息里只进压缩图。
    ///
    /// `[约束]` 这是这条链路的经济模型 —— 一张整页截图的 base64 有几 MB，
    /// 原样进消息的话每次切会话都要整个搬一遍，发给模型还按原始分辨率
    /// 计 token。原图必须落盘，消息里的 data 必须是压过的。
    #[tokio::test]
    async fn 原图落盘且给模型的是压缩图() {
        use base64::Engine as _;

        // 1280×4000:整页截图的典型比例，远超给模型的像素上限。
        let img = image::RgbaImage::from_pixel(1280, 4000, image::Rgba([10, 20, 30, 255]));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("编码 PNG");
        let raw = png.into_inner();
        let full = base64::engine::general_purpose::STANDARD.encode(&raw);

        let fs = Arc::new(crate::tools::memfs::MemFs::new().with_dir("/artifacts"));
        let out = BrowserScreenshot
            .call(
                serde_json::json!({}),
                ctx_fs(&full, FakeVision::Direct, Arc::clone(&fs) as Arc<_>),
            )
            .await;

        let ToolOutcome::Ok { model_content, .. } = out else {
            panic!("应当成功：{out:?}");
        };
        let ToolResultContent::Image {
            media_type,
            data,
            path,
        } = model_content
        else {
            panic!("应当是图片内容块");
        };

        let path = path.expect("原图要落盘");
        assert_eq!(path, std::path::PathBuf::from("/artifacts/t1.jpg"));
        let stored = riot_protocol::tool::FileSystem::read(fs.as_ref(), &path)
            .await
            .expect("落盘的文件读得回来");
        assert_eq!(stored, raw, "落盘的必须是原图字节");

        assert_eq!(media_type, "image/jpeg", "压缩产物统一是 JPEG");
        // 体积不是好断言（纯色 PNG 本来就异常小），验像素:进消息的图
        // 必须缩到模型甜点区以内。
        let small = image::load_from_memory(
            &base64::engine::general_purpose::STANDARD
                .decode(&data)
                .expect("合法 base64"),
        )
        .expect("解得开压缩图");
        assert!(
            small.width() * small.height() <= crate::tools::shrink::MAX_MODEL_PIXELS,
            "给模型的该是压缩图，实际还有 {}×{}",
            small.width(),
            small.height()
        );
    }

    /// 既看不了图、也没配兼容模型 —— 要明确说去配，并且指出替代做法。
    #[tokio::test]
    async fn 没配兼容模型时说清怎么办() {
        let out = BrowserScreenshot
            .call(serde_json::json!({}), ctx("SHOT", FakeVision::None))
            .await;
        let ToolOutcome::Failed {
            error_for_model: text,
            ..
        } = out
        else {
            panic!("应当失败而不是给一张模型看不了的图：{out:?}");
        };
        assert!(text.contains("视觉兼容"), "要说清缺什么：{text}");
        assert!(text.contains("BrowserSnapshot"), "要给替代做法：{text}");
        assert!(!text.contains("SHOT"), "不能把图片数据塞进文字里：{text}");
    }

    #[tokio::test]
    async fn 截图_save_to_落盘不进上下文() {
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"fake-png-bytes");
        let fs = Arc::new(crate::tools::memfs::MemFs::new().with_dir("/work"));
        let out = BrowserScreenshot
            .call(
                serde_json::json!({ "save_to": "out.png" }),
                ctx_fs(&b64, FakeVision::Direct, Arc::clone(&fs) as Arc<_>),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当返回文本路径而不进图片上下文：{out:?}");
        };
        assert!(text.contains("/work/out.png"), "{text}");
        assert!(text.contains("PNG"), "{text}");
        let stored = riot_protocol::tool::FileSystem::read(
            fs.as_ref(),
            std::path::Path::new("/work/out.png"),
        )
        .await
        .expect("文件已落盘");
        assert_eq!(stored, b"fake-png-bytes");
    }

    #[tokio::test]
    async fn 截图_frames_批量导帧到目录() {
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"frame-bytes");
        let fs = Arc::new(crate::tools::memfs::MemFs::new().with_dir("/work/frames"));
        let out = BrowserScreenshot
            .call(
                serde_json::json!({
                    "save_to": "frames",
                    "frames": { "count": 3 }
                }),
                ctx_fs(&b64, FakeVision::Direct, Arc::clone(&fs) as Arc<_>),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功导帧：{out:?}");
        };
        assert!(text.contains("已导出 3 帧"), "{text}");
        assert!(text.contains("frame_0000.png ~ frame_0002.png"), "{text}");
        for i in 0..3 {
            let p = std::path::PathBuf::from(format!("/work/frames/frame_{i:04}.png"));
            let bytes = riot_protocol::tool::FileSystem::read(fs.as_ref(), &p)
                .await
                .expect("每帧都落盘");
            assert_eq!(bytes, b"frame-bytes");
        }
    }

    /// 累计写入超过上限就停，已经存下的帧留着，并说清存了几帧、在哪儿。
    #[tokio::test]
    async fn 截帧超过字节上限就停_已存的帧留着() {
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"frame-bytes");
        let fs = Arc::new(crate::tools::memfs::MemFs::new().with_dir("/work/frames"));
        let frames: FramesInput =
            serde_json::from_value(serde_json::json!({ "count": 5 })).expect("入参");
        // 一帧 11 字节，上限 25：存下两帧，第三帧停。
        let out = capture_frames_within(
            frames,
            Some("frames"),
            ctx_fs(&b64, FakeVision::Direct, Arc::clone(&fs) as Arc<_>),
            25,
        )
        .await;
        let ToolOutcome::Failed { error_for_model, .. } = out else {
            panic!("超过上限该停下：{out:?}");
        };
        assert!(error_for_model.contains("已保存 2/5 帧"), "{error_for_model}");
        for i in 0..2 {
            let p = std::path::PathBuf::from(format!("/work/frames/frame_{i:04}.png"));
            assert!(riot_protocol::tool::FileSystem::read(fs.as_ref(), &p).await.is_ok());
        }
        let third = std::path::PathBuf::from("/work/frames/frame_0002.png");
        assert!(riot_protocol::tool::FileSystem::read(fs.as_ref(), &third).await.is_err());
    }

    /// 本地开发地址必须能进到宿主，且 http 不能被升级成 https。
    ///
    /// `[约束]` 不能复用 WebFetch 的 `normalize`：那条路会拒 localhost，
    /// 还会把地址改成 https —— 本地服务器几乎都没有证书。
    #[tokio::test]
    async fn 本地_http_地址可以导航且不升级协议() {
        let b = Arc::new(FakeBrowser::default());
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs));
        let input =
            serde_json::json!({ "url": "http://localhost:8765/wechat.html", "show": false });

        BrowserNavigate
            .validate_input(&input, &ctx)
            .await
            .expect("本地地址应当通过校验");

        let out = BrowserNavigate.call(input.clone(), ctx).await;
        let ToolOutcome::Failed {
            error_for_model, ..
        } = out
        else {
            panic!("替身不导航，应当失败：{out:?}");
        };
        assert!(
            error_for_model.contains("替身不导航") || error_for_model.contains("不可用"),
            "应当到达宿主而不是被解析拦下：{error_for_model}"
        );
        assert_eq!(
            b.calls.lock().expect("calls")[0],
            "navigate http://localhost:8765/wechat.html"
        );

        let ask = BrowserNavigate.check_permissions(&input, &PermissionContext::default());
        assert!(
            matches!(ask, PermissionResult::Ask { .. }),
            "本地地址仍要问一次：{ask:?}"
        );
    }

    /// `show` 必须明说，缺了或者给的不是布尔都要打回去，而且要说清怎么选。
    ///
    /// 盯着的是"用户说打开 xxx，模型打开了却没给他看"：缺省成 false 就是
    /// 那个老毛病，轮一结束页还会被当临时页收掉。
    #[tokio::test]
    async fn 导航必须说清给不给用户看() {
        let ctx = ctx_browser(
            Arc::new(FakeBrowser::default()),
            FakeVision::Direct,
            Arc::new(NullFs),
        );
        for input in [
            serde_json::json!({ "url": "https://example.com" }),
            serde_json::json!({ "url": "https://example.com", "show": "yes" }),
        ] {
            let err = BrowserNavigate
                .validate_input(&input, &ctx)
                .await
                .expect_err("没说清给谁看就不该放行");
            let msg = format!("{err:?}");
            assert!(
                msg.contains("show") && msg.contains("true"),
                "要说清怎么选：{msg}"
            );
        }
        for show in [true, false] {
            let input = serde_json::json!({ "url": "https://example.com", "show": show });
            BrowserNavigate
                .validate_input(&input, &ctx)
                .await
                .expect("说清了就放行");
        }
    }

    /// 本地 HTML 必须能进到宿主。模型预览静态页几乎总是走 `file://`。
    #[tokio::test]
    async fn 本地_file_地址可以导航() {
        // Windows 的 file URL 必须带盘符：`Url::to_file_path` 不接受没有盘符
        // 的路径，这个地址会在 URL 归一化那层就被判畸形。`LOCAL_PATH` 是它
        // 对应的本机路径 —— 弹窗和安全检查用的是这个形态。
        #[cfg(windows)]
        const FILE_URL: &str = "file:///C:/Users/me/proj/wechat.html";
        #[cfg(windows)]
        const LOCAL_PATH: &str = r"C:\Users\me\proj\wechat.html";
        #[cfg(not(windows))]
        const FILE_URL: &str = "file:///Users/me/proj/wechat.html";
        #[cfg(not(windows))]
        const LOCAL_PATH: &str = "/Users/me/proj/wechat.html";

        let b = Arc::new(FakeBrowser::default());
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs));
        let input = serde_json::json!({ "url": FILE_URL, "show": false });

        BrowserNavigate
            .validate_input(&input, &ctx)
            .await
            .expect("本地文件应当通过校验");

        let out = BrowserNavigate.call(input.clone(), ctx).await;
        let ToolOutcome::Failed {
            error_for_model, ..
        } = out
        else {
            panic!("替身不导航，应当失败：{out:?}");
        };
        assert!(
            error_for_model.contains("替身不导航") || error_for_model.contains("不可用"),
            "应当到达宿主而不是被解析拦下：{error_for_model}"
        );
        assert_eq!(
            b.calls.lock().expect("calls")[0],
            format!("navigate {FILE_URL}")
        );

        let ask = BrowserNavigate.check_permissions(&input, &PermissionContext::default());
        let PermissionResult::Ask { message, .. } = ask else {
            panic!("本地文件仍要问一次：{ask:?}");
        };
        assert_eq!(
            message.args.get("path").map(String::as_str),
            Some(LOCAL_PATH),
            "弹窗要显示完整路径：{message:?}"
        );

        assert_eq!(
            BrowserNavigate.target_path(&input),
            Some(std::path::PathBuf::from(LOCAL_PATH)),
            "凭证文件的安全检查靠这条路径"
        );
    }

    // ── 交互工具 ──────────────────────────────────────

    fn interactive(reply: Result<&str, &str>) -> Arc<FakeBrowser> {
        Arc::new(FakeBrowser {
            interact: Some(match reply {
                Ok(m) => Ok(m.to_owned()),
                Err(t) => Err(t.to_owned()),
            }),
            ..FakeBrowser::default()
        })
    }

    /// 参数要原样到达宿主 —— ref/text/submit 少一个都是"点了没反应"。
    #[tokio::test]
    async fn 交互参数原样到达宿主() {
        let b = interactive(Ok("好了"));
        let _ = BrowserClick
            .call(
                serde_json::json!({ "ref": 3 }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserType
            .call(
                serde_json::json!({ "ref": 5, "text": "你好", "submit": true }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserKey
            .call(
                serde_json::json!({ "key": "Enter" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserScroll
            .call(
                serde_json::json!({ "delta_y": -350.0 }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        // 选择器/文本定位也要原样传下去，不是只支持编号。
        let _ = BrowserClick
            .call(
                serde_json::json!({ "selector": "#login" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserType
            .call(
                serde_json::json!({ "target_text": "邮箱", "text": "a@b.c" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;

        let calls = b.calls.lock().expect("calls");
        assert_eq!(
            *calls,
            vec![
                "click ref:3".to_owned(),
                "type ref:5 \"你好\" submit=true".to_owned(),
                "key Enter".to_owned(),
                "scroll -350".to_owned(),
                "click sel:#login".to_owned(),
                "type text:邮箱 \"a@b.c\" submit=false".to_owned(),
            ]
        );
    }

    /// then_wait 把"点完再单独等"折叠进同一次调用 —— 一次工具调用里
    /// 先 click、紧接着 wait，省掉模型单独发一次 BrowserWaitFor 的回合。
    #[tokio::test]
    async fn 点击带_then_wait_折叠等待() {
        let b = interactive(Ok("已点击 元素 [3]"));
        let out = BrowserClick
            .call(
                serde_json::json!({
                    "ref": 3,
                    "then_wait": { "network_idle": true, "timeout_ms": 5000 }
                }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        assert!(matches!(out, ToolOutcome::Ok { .. }), "应当成功：{out:?}");
        let calls = b.calls.lock().expect("calls");
        assert_eq!(
            *calls,
            vec!["click ref:3".to_owned(), "wait NetworkIdle 5000".to_owned()],
            "点击和等待应当在同一次工具调用里先后发生"
        );
    }

    /// 填表:按顺序逐个字段 type、最后点提交 —— 整张表一次调用完成，
    /// 每个字段都不 submit（中途回车会把没填完的表提前交出去）。
    #[tokio::test]
    async fn 填表逐字段输入再提交() {
        let b = interactive(Ok("完成"));
        let out = BrowserFillForm
            .call(
                serde_json::json!({
                    "fields": [
                        { "selector": "#u", "value": "alice" },
                        { "selector": "#p", "value": "secret" }
                    ],
                    "submit": { "selector": "#go" }
                }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("已填写 2 个字段"), "{text}");
        let calls = b.calls.lock().expect("calls");
        assert_eq!(
            *calls,
            vec![
                "type sel:#u \"alice\" submit=false".to_owned(),
                "type sel:#p \"secret\" submit=false".to_owned(),
                "click sel:#go".to_owned(),
            ],
            "两个字段逐个填、最后点提交，都在一次调用里"
        );
    }

    /// 同步测试：要拿 user_env 的测试锁，而那把锁不能跨 await 持有。
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("建运行时")
            .block_on(f)
    }

    /// `${env:NAME}` 到宿主时已经是真实值；宿主回执里的值（短密码也算）
    /// 换回引用写法，模型拿不到。
    #[test]
    fn 填表时引用的环境变量换成真值_回执里换回名字() {
        let _g = crate::user_env::test_lock();
        crate::user_env::set(vec![
            ("SITE_USER".into(), "alice".into()),
            ("SITE_PASS".into(), "pw1".into()),
        ]);
        let b = interactive(Ok("已在 #p 输入 \"pw1\""));
        let out = block_on(BrowserFillForm.call(
            serde_json::json!({
                "fields": [
                    { "selector": "#u", "value": "${env:SITE_USER}@corp.com" },
                    { "selector": "#p", "value": "${env:SITE_PASS}" }
                ],
                "submit": { "selector": "#go" }
            }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        crate::user_env::set(Vec::new());

        assert_eq!(
            *b.calls.lock().expect("calls"),
            vec![
                "type sel:#u \"alice@corp.com\" submit=false".to_owned(),
                "type sel:#p \"pw1\" submit=false".to_owned(),
                "click sel:#go".to_owned(),
            ]
        );
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(!text.contains("pw1"), "值不能回到模型手里：{text}");
        assert!(text.contains("${env:SITE_PASS}"), "{text}");
    }

    /// 会话层的值也能填（先会话层、再设置层）；用户删掉之后，提示里说清是
    /// 存过但失效了、上次从哪取的，而不是叫模型去找用户要。
    #[test]
    fn 填值先查会话层_失效时给出来源() {
        let _g = crate::user_env::test_lock();
        crate::user_env::clear_sessions();
        // ctx_browser 的会话 id 是 s1。
        crate::user_env::session_put("s1", "SITE_TOKEN", "tok-session-777".into(), "a.com 的 Cookie t", vec!["*".into()], 0)
            .expect("存");
        let b = interactive(Ok("已在 #t 输入 \"tok-session-777\""));
        let out = block_on(BrowserType.call(
            serde_json::json!({ "selector": "#t", "text": "${env:SITE_TOKEN}" }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert_eq!(
            b.calls.lock().expect("calls")[0],
            "type sel:#t \"tok-session-777\" submit=false"
        );
        assert!(!format!("{out:?}").contains("tok-session-777"), "回执里换回引用：{out:?}");

        crate::user_env::session_remove("s1", "SITE_TOKEN");
        let out = block_on(BrowserType.call(
            serde_json::json!({ "selector": "#t", "text": "${env:SITE_TOKEN}" }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        crate::user_env::clear_sessions();
        let ToolOutcome::Failed { error_for_model, .. } = out else {
            panic!("应当失败：{out:?}");
        };
        assert!(error_for_model.contains("已经失效"), "{error_for_model}");
        assert!(error_for_model.contains("a.com 的 Cookie t"), "{error_for_model}");
        assert_eq!(b.calls.lock().expect("calls").len(), 1, "失效时什么都不填");
    }

    /// 缺变量时一个字段都不填 —— 半张表留在页面上，模型还以为没动过。
    #[test]
    fn 引用的变量没配置就什么都不填() {
        let _g = crate::user_env::test_lock();
        crate::user_env::set(vec![("SITE_USER".into(), "alice".into())]);
        let b = interactive(Ok("好了"));
        let out = block_on(BrowserFillForm.call(
            serde_json::json!({
                "fields": [
                    { "selector": "#u", "value": "${env:SITE_USER}" },
                    { "selector": "#p", "value": "${env:SITE_PASS}" }
                ]
            }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        let typed = block_on(BrowserType.call(
            serde_json::json!({ "selector": "#p", "text": "${env:SITE_PASS}" }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        crate::user_env::set(Vec::new());

        for out in [out, typed] {
            let ToolOutcome::Failed {
                error_for_model, ..
            } = out
            else {
                panic!("应当失败：{out:?}");
            };
            assert!(error_for_model.contains("SITE_PASS"), "{error_for_model}");
            assert!(error_for_model.contains("RequestEnv"), "{error_for_model}");
        }
        assert!(
            b.calls.lock().expect("calls").is_empty(),
            "一个字段都不该填"
        );
    }

    /// 填变量每次都问，理由是安全检查：「自动」和"总是允许操作页面"都压不过它。
    /// 没引用变量的照旧是可以被「自动」答掉的例行同意。
    #[test]
    fn 填入环境变量每次都要用户点头() {
        let ctx = PermissionContext::default();
        let secret = serde_json::json!({ "ref": 2, "text": "${env:SITE_PASS}" });
        let PermissionResult::Ask {
            reason,
            suggestions,
            message,
        } = BrowserType.check_permissions(&secret, &ctx)
        else {
            panic!("要问");
        };
        assert!(
            !reason.yields_to_bypass(),
            "「自动」不能替用户答应：{reason:?}"
        );
        assert!(suggestions.is_empty(), "不给总是允许");
        assert_eq!(
            message.args.get("names").map(String::as_str),
            Some("SITE_PASS")
        );

        let form = serde_json::json!({
            "fields": [{ "ref": 1, "value": "x" }, { "ref": 2, "value": "${env:SITE_PASS}" }]
        });
        assert!(matches!(
            BrowserFillForm.check_permissions(&form, &ctx),
            PermissionResult::Ask {
                reason: DecisionReason::SafetyCheck { .. },
                ..
            }
        ));

        let plain = serde_json::json!({ "ref": 2, "text": "$HOME 不是引用" });
        let PermissionResult::Ask { reason, .. } = BrowserType.check_permissions(&plain, &ctx)
        else {
            panic!("要问");
        };
        assert!(
            reason.yields_to_bypass(),
            "普通输入照旧是例行同意：{reason:?}"
        );
    }

    #[tokio::test]
    async fn 变量名不合法要拦() {
        let ctx = ctx_browser(
            Arc::new(FakeBrowser::default()),
            FakeVision::Direct,
            Arc::new(NullFs),
        );
        let bad = serde_json::json!({ "ref": 1, "text": "${env:SITE-PASS}" });
        assert!(BrowserType.validate_input(&bad, &ctx).await.is_err());
        let ok = serde_json::json!({ "ref": 1, "text": "${env:SITE_PASS}" });
        assert!(BrowserType.validate_input(&ok, &ctx).await.is_ok());
    }

    /// 性能工具把采集脚本回来的 JSON 整形成带评级的报告。
    #[tokio::test]
    async fn 性能指标整形成带评级报告() {
        let json = r#"{"ttfb_ms":210,"dcl_ms":800,"load_ms":1500,"transfer_bytes":358400,"fcp_ms":900,"lcp_ms":1234,"cls":0.03,"resource_count":42,"slowest":[{"url":"https://x.test/bundle.js","ms":1234,"bytes":122880}]}"#;
        let out = BrowserPerf
            .call(
                serde_json::json!({}),
                ctx_browser(interactive(Ok(json)), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("LCP  1234 ms  良好"), "{text}");
        assert!(text.contains("CLS  0.030  良好"), "{text}");
        assert!(text.contains("传输 350 KB，资源 42 个"), "{text}");
        assert!(text.contains("bundle.js"), "最慢资源要列出来：{text}");
    }

    /// 采集不到指标（比如还没导航）时，不假装有数据，把原文带回。
    #[tokio::test]
    async fn 性能无数据时不编造() {
        let out = BrowserPerf
            .call(
                serde_json::json!({}),
                ctx_browser(interactive(Ok("{}")), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("没取到性能指标"), "{text}");
    }

    /// BrowserWaitFor 恰好取一个条件，超时封顶，参数原样到宿主。
    #[tokio::test]
    async fn 等待条件与超时传到宿主() {
        let b = interactive(Ok("等到了"));
        let _ = BrowserWaitFor
            .call(
                serde_json::json!({ "selector": ".ready", "timeout_ms": 3000 }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserWaitFor
            .call(
                serde_json::json!({ "network_idle": true }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert_eq!(calls[0], "wait Selector(\".ready\") 3000");
        assert_eq!(calls[1], "wait NetworkIdle 10000", "缺省超时是 10s");
    }

    /// 三种定位一个都不给要在校验期就拦下，而不是发一个空目标到宿主。
    #[tokio::test]
    async fn 点击缺目标被校验拦下() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        let r = BrowserClick
            .validate_input(&serde_json::json!({}), &ctx)
            .await;
        assert!(r.is_err(), "没有 ref/selector/text 该被拦");
    }

    /// 双击、右键、组合键、下拉、拖拽、导航、标签都要落到正确的宿主动作上。
    #[tokio::test]
    async fn 扩展交互路由到正确动作() {
        let b = interactive(Ok("好"));
        let run = |tool: &'static str, input: serde_json::Value, b: Arc<FakeBrowser>| async move {
            let ctx = ctx_browser(b, FakeVision::Direct, Arc::new(NullFs));
            match tool {
                "hover" => BrowserHover.call(input, ctx).await,
                "select" => BrowserSelect.call(input, ctx).await,
                "drag" => BrowserDrag.call(input, ctx).await,
                "go" => BrowserGo.call(input, ctx).await,
                "tabs" => BrowserTabs.call(input, ctx).await,
                "key" => BrowserKey.call(input, ctx).await,
                "click" => BrowserClick.call(input, ctx).await,
                _ => unreachable!(),
            }
        };
        run(
            "click",
            serde_json::json!({ "ref": 1, "double": true }),
            Arc::clone(&b),
        )
        .await;
        run(
            "click",
            serde_json::json!({ "ref": 1, "right": true }),
            Arc::clone(&b),
        )
        .await;
        run(
            "key",
            serde_json::json!({ "key": "Control+a" }),
            Arc::clone(&b),
        )
        .await;
        run(
            "hover",
            serde_json::json!({ "selector": ".menu" }),
            Arc::clone(&b),
        )
        .await;
        run(
            "select",
            serde_json::json!({ "selector": "#s", "value": "cn" }),
            Arc::clone(&b),
        )
        .await;
        run(
            "drag",
            serde_json::json!({ "from_ref": 2, "to_selector": ".slot" }),
            Arc::clone(&b),
        )
        .await;
        run(
            "go",
            serde_json::json!({ "direction": "back" }),
            Arc::clone(&b),
        )
        .await;
        run(
            "tabs",
            serde_json::json!({ "action": "list" }),
            Arc::clone(&b),
        )
        .await;
        run(
            "tabs",
            serde_json::json!({ "action": "select", "id": 3 }),
            Arc::clone(&b),
        )
        .await;

        let calls = b.calls.lock().expect("calls");
        assert_eq!(calls[0], "act DoubleClick(Ref(1))");
        assert_eq!(calls[1], "act RightClick(Ref(1))");
        assert_eq!(calls[2], "act KeyChord(\"Control+a\")");
        assert_eq!(calls[3], "act Hover(Selector(\".menu\"))");
        assert_eq!(
            calls[4],
            "act SelectOption { target: Selector(\"#s\"), value: \"cn\" }"
        );
        assert_eq!(
            calls[5],
            "act Drag { from: Ref(2), to: Selector(\".slot\") }"
        );
        assert_eq!(calls[6], "browse Back");
        assert_eq!(calls[7], "browse ListTabs");
        assert_eq!(calls[8], "browse SelectTab(3)");
    }

    /// 抓包三种 action 路由到正确的查询；被动观察免确认。
    #[tokio::test]
    async fn 抓包路由与免确认() {
        let b = interactive(Ok("流量"));
        let run = |input: serde_json::Value, b: Arc<FakeBrowser>| async move {
            BrowserNetwork
                .call(input, ctx_browser(b, FakeVision::Direct, Arc::new(NullFs)))
                .await
        };
        run(
            serde_json::json!({ "action": "list", "filter": "api" }),
            Arc::clone(&b),
        )
        .await;
        run(
            serde_json::json!({ "action": "detail", "request_id": "9.3" }),
            Arc::clone(&b),
        )
        .await;
        run(serde_json::json!({ "action": "audit" }), Arc::clone(&b)).await;

        let calls = b.calls.lock().expect("calls");
        assert_eq!(calls[0], "network List { filter: Some(\"api\") }");
        assert_eq!(calls[1], "network Detail { request_id: \"9.3\" }");
        assert_eq!(calls[2], "network Audit");

        // 被动抓包免确认。
        let r =
            BrowserNetwork.check_permissions(&serde_json::json!({}), &PermissionContext::default());
        assert!(matches!(r, PermissionResult::Allow { .. }), "{r:?}");
    }

    /// evaluate 把表达式原样交给宿主；cookies 不给 name 列全部，给了按名取。
    #[tokio::test]
    async fn 执行脚本和读cookie路由正确() {
        let b = interactive(Ok("42"));
        let _ = BrowserEvaluate
            .call(
                serde_json::json!({ "expression": "1+1" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserCookies
            .call(
                serde_json::json!({}),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserCookies
            .call(
                serde_json::json!({ "name": "sid" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert_eq!(calls[0], "eval 1+1");
        assert_eq!(calls[1], "cookies");
        assert_eq!(calls[2], "cookies sid");
    }

    /// 写 / 删 cookie 的参数原样到宿主；值不出现在 Debug 里（它会进日志）。
    #[tokio::test]
    async fn 写和删cookie路由正确() {
        let b = interactive(Ok("ok"));
        let _ = BrowserSetCookie
            .call(
                serde_json::json!({ "name": "sid", "value": "s3cr3t", "http_only": true }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserSetCookie
            .call(
                serde_json::json!({ "action": "delete", "name": "sid", "path": "/app" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert!(calls[0].starts_with("set_cookie Set"), "{}", calls[0]);
        assert!(calls[0].contains("http_only: Some(true)"), "{}", calls[0]);
        assert!(!calls[0].contains("s3cr3t"), "值不该进 Debug：{}", calls[0]);
        assert_eq!(
            calls[1],
            "set_cookie Delete { name: \"sid\", domain: None, path: Some(\"/app\") }"
        );
    }

    /// 改 cookie 每次都要过同意（规划模式交给决策链），和读 cookie 的授权分开。
    #[test]
    fn 写cookie要单独同意() {
        let ask = BrowserSetCookie.check_permissions(
            &serde_json::json!({ "name": "sid", "value": "v" }),
            &PermissionContext::default(),
        );
        let PermissionResult::Ask { suggestions, .. } = ask else {
            panic!("应该问：{ask:?}");
        };
        assert!(
            matches!(&suggestions[0], PermissionUpdate::AddRule { tool, .. } if tool == BROWSER_SET_COOKIE),
            "{suggestions:?}"
        );
    }

    /// evaluate 默认问一次、理由是 Consent（「自动」档能压过），规划模式不抢答。
    #[test]
    fn 执行脚本权限是可放行的同意() {
        let ask = BrowserEvaluate.check_permissions(
            &serde_json::json!({ "expression": "x" }),
            &PermissionContext::default(),
        );
        assert!(
            matches!(
                ask,
                PermissionResult::Ask {
                    reason: DecisionReason::Consent { .. },
                    ..
                }
            ),
            "{ask:?}"
        );
        let plan = PermissionContext {
            mode: riot_protocol::permission::PermissionModeState(Some(PermissionMode::Default)),
            planning: true,
            ..PermissionContext::default()
        };
        let r = BrowserEvaluate.check_permissions(&serde_json::json!({ "expression": "x" }), &plan);
        assert!(
            matches!(r, PermissionResult::Passthrough),
            "规划模式该交给决策链：{r:?}"
        );
    }

    /// 单个功能键仍走 press_key，不被误判成组合键。
    #[tokio::test]
    async fn 单键不走组合键路径() {
        let b = interactive(Ok("好"));
        let _ = BrowserKey
            .call(
                serde_json::json!({ "key": "Enter" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert_eq!(calls[0], "key Enter", "单键该走 press_key");
    }

    /// 标签页 new 不接受 URL —— 开新标签不能成为绕过域名同意的旁路。
    #[test]
    fn 新标签页操作免确认且不带地址() {
        let r = BrowserTabs.check_permissions(
            &serde_json::json!({ "action": "new" }),
            &PermissionContext::default(),
        );
        assert!(matches!(r, PermissionResult::Allow { .. }), "{r:?}");
        // schema 里没有 url 字段:开标签只能开空白页。
        let schema = serde_json::to_string(&BrowserTabs.input_schema()).expect("schema");
        assert!(!schema.contains("\"url\""), "开标签不该收 URL：{schema}");
    }

    /// 宿主的成功消息原样给模型 —— 那句话里有"页面跳到了哪儿"。
    #[tokio::test]
    async fn 点击成功时透传宿主的消息() {
        let out = BrowserClick
            .call(
                serde_json::json!({ "ref": 1 }),
                ctx_browser(
                    interactive(Ok("已点击 button \"提交\"，页面跳到了 https://x.test/done")),
                    FakeVision::Direct,
                    Arc::new(NullFs),
                ),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("页面跳到了"), "{text}");
    }

    /// 编号失效的指引是"重新快照"，不能劝去 WebFetch。
    ///
    /// `[约束]` 两类失败的指引相反（见 InteractError）。混起来的话，
    /// 模型要么对着挂掉的浏览器反复快照，要么放着好好的页面去抓源码。
    #[tokio::test]
    async fn 编号失效时指引重新快照() {
        let out = BrowserClick
            .call(
                serde_json::json!({ "ref": 9 }),
                ctx_browser(
                    interactive(Err(
                        "编号 [9] 不在最近一次快照里。用 BrowserSnapshot 重新拿编号。",
                    )),
                    FakeVision::Direct,
                    Arc::new(NullFs),
                ),
            )
            .await;
        let ToolOutcome::Failed {
            error_for_model: text,
            ..
        } = out
        else {
            panic!("应当失败：{out:?}");
        };
        assert!(text.contains("BrowserSnapshot"), "{text}");
        assert!(!text.contains("WebFetch"), "编号失效不该劝换工具：{text}");
    }

    /// 浏览器整个不可用才劝换 WebFetch。
    #[tokio::test]
    async fn 浏览器不可用时才劝换路() {
        let out = BrowserClick
            .call(
                serde_json::json!({ "ref": 1 }),
                // interact: None = 替身报"不可用"
                ctx_browser(
                    Arc::new(FakeBrowser::default()),
                    FakeVision::Direct,
                    Arc::new(NullFs),
                ),
            )
            .await;
        let ToolOutcome::Failed {
            error_for_model: text,
            ..
        } = out
        else {
            panic!("应当失败：{out:?}");
        };
        assert!(text.contains("WebFetch"), "不可用要给替代出路：{text}");
    }

    /// 默认模式下交互问一次，且"总是允许"一次覆盖三个交互工具。
    ///
    /// `[约束]` 分开记的话点击、输入、按键各弹一次窗 —— 三连问训练出的
    /// 是无脑点允许。
    #[test]
    fn 交互权限一次询问覆盖三个工具() {
        let ctx = PermissionContext::default();
        let r = BrowserClick.check_permissions(&serde_json::json!({ "ref": 1 }), &ctx);
        let PermissionResult::Ask {
            suggestions,
            reason,
            ..
        } = r
        else {
            panic!("默认模式该问：{r:?}");
        };
        assert!(
            matches!(reason, DecisionReason::Consent { .. }),
            "理由必须是 Consent，否则「自动」压不过它：{reason:?}"
        );
        let tools: Vec<_> = suggestions
            .iter()
            .map(|s| match s {
                PermissionUpdate::AddRule {
                    tool,
                    pattern,
                    decision,
                    ..
                } => {
                    assert!(pattern.is_none(), "交互规则是整工具级的");
                    assert_eq!(*decision, RuleDecision::Allow);
                    tool.as_str()
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(tools, INTERACT_TOOLS);
    }

    /// 规划模式下交互工具交给决策链拒绝，不该抢答成"问问看"。
    #[test]
    fn 规划模式下交互不抢答() {
        let ctx = PermissionContext {
            mode: riot_protocol::permission::PermissionModeState(Some(PermissionMode::Default)),
            planning: true,
            ..PermissionContext::default()
        };
        let r = BrowserType.check_permissions(&serde_json::json!({}), &ctx);
        assert!(
            matches!(r, PermissionResult::Passthrough),
            "该交给决策链按写操作拒绝：{r:?}"
        );
    }

    /// 滚动免确认 —— 和截图同一信任级别。
    #[test]
    fn 滚动免确认() {
        let r = BrowserScroll.check_permissions(
            &serde_json::json!({ "delta_y": 700.0 }),
            &PermissionContext::default(),
        );
        assert!(matches!(r, PermissionResult::Allow { .. }), "{r:?}");
    }

    /// 用户接管在任何模式下都必须出卡片、且理由是 UserChoice。
    ///
    /// 返回别的理由的话，bypass / 「全部放行」下卡片会被决策链收敛掉 ——
    /// 模型拿一个空成功继续，以为用户已经登录了。
    #[test]
    fn 接管握手在各模式下都出卡片() {
        use riot_protocol::permission::PermissionModeState;
        let input = serde_json::json!({ "prompt": "登录你的账号", "local_login": "none_found" });
        for mode in [
            PermissionMode::Default,
            PermissionMode::Plan,
            PermissionMode::BypassPermissions,
            PermissionMode::Unattended,
        ] {
            let ctx = PermissionContext {
                mode: PermissionModeState(Some(mode.split().0)),
                planning: mode.split().1,
                ..PermissionContext::default()
            };
            let r = BrowserHandoff.check_permissions(&input, &ctx);
            assert!(
                matches!(
                    r,
                    PermissionResult::Ask {
                        reason: DecisionReason::UserChoice { .. },
                        ..
                    }
                ),
                "{mode:?} 下没有请用户接管：{r:?}"
            );
        }
    }

    /// 用户点了「允许」（做完了）之后，结果要提示模型重新看页面 ——
    /// 页面已经变了，旧编号作废。
    #[tokio::test]
    async fn 接管完成后提示重新查看页面() {
        let out = BrowserHandoff
            .call(
                serde_json::json!({ "prompt": "过一下验证码", "local_login": "not_sign_in" }),
                ctx_browser(
                    Arc::new(FakeBrowser::default()),
                    FakeVision::Direct,
                    Arc::new(NullFs),
                ),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(
            text.contains("BrowserSnapshot") || text.contains("BrowserView"),
            "{text}"
        );
        assert!(text.contains("过一下验证码"), "要带上做了什么：{text}");
    }

    /// prompt 为空被校验拦下 —— 卡片上得写清楚让用户做什么。
    #[tokio::test]
    async fn 接管缺_prompt_被校验拦下() {
        let ctx = ctx_browser(
            Arc::new(FakeBrowser::default()),
            FakeVision::Direct,
            Arc::new(NullFs),
        );
        let bad = BrowserHandoff
            .validate_input(&serde_json::json!({ "prompt": "  " }), &ctx)
            .await;
        assert!(bad.is_err(), "空白 prompt 不该过");
    }

    /// local_login 必填：没填、填错都拦下，提示里要讲先查本机浏览器。
    #[tokio::test]
    async fn 接管要先答本机登录态() {
        let ctx = ctx_browser(
            Arc::new(FakeBrowser::default()),
            FakeVision::Direct,
            Arc::new(NullFs),
        );
        for input in [
            serde_json::json!({ "prompt": "登录 GitHub" }),
            serde_json::json!({ "prompt": "登录 GitHub", "local_login": "skipped" }),
        ] {
            let err = BrowserHandoff
                .validate_input(&input, &ctx)
                .await
                .expect_err("该拦");
            assert!(format!("{err:?}").contains("本机浏览器"), "{err:?}");
        }
        for v in LOCAL_LOGIN_VALUES {
            let ok = BrowserHandoff
                .validate_input(&serde_json::json!({ "prompt": "登录 GitHub", "local_login": v }), &ctx)
                .await;
            assert!(ok.is_ok(), "{v}: {ok:?}");
        }
        let schema = serde_json::to_value(BrowserHandoff.input_schema()).unwrap();
        let required = schema["required"].as_array().expect("有 required");
        assert!(required.iter().any(|v| v == "local_login"), "schema 里要必填：{schema}");
        let text = schema.to_string();
        for v in LOCAL_LOGIN_VALUES {
            assert!(text.contains(v), "schema 枚举和 LOCAL_LOGIN_VALUES 对不上：{v}");
        }
    }

    /// 源码映射:定位目标原样到宿主，宿主的结果原样回模型。
    #[tokio::test]
    async fn 源码映射路由到宿主() {
        let b = interactive(Ok("组件：LoginButton\n源码：src/Login.tsx:42:5"));
        let out = BrowserSourceOf
            .call(
                serde_json::json!({ "selector": "#login" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("src/Login.tsx:42"), "{text}");
        assert_eq!(b.calls.lock().expect("calls")[0], "source_of sel:#login");
    }

    /// 旁观标签页:tab 号原样到宿主，结果标明是哪一页、且没切走当前页。
    #[tokio::test]
    async fn 旁观标签页路由到宿主() {
        let b = interactive(Ok("[1] link 首页"));
        let out = BrowserReadTab
            .call(
                serde_json::json!({ "tab": 3 }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("标签页 [3]"), "要标明是哪一页：{text}");
        assert_eq!(b.calls.lock().expect("calls")[0], "snapshot_tab 3");

        // 翻页参数原样带过去。
        let _ = BrowserReadTab
            .call(
                serde_json::json!({ "tab": 3, "page": 2 }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        assert_eq!(b.calls.lock().expect("calls")[1], "snapshot_tab 3 page=2");
    }

    /// HAR 导出:有请求时写文件并报条数。
    #[tokio::test]
    async fn har_导出写文件并报条数() {
        let har = r#"{"log":{"version":"1.2","entries":[{"a":1},{"b":2}]}}"#;
        let b = interactive(Ok(har));
        // 工件目录得先存在（MemFs 和真实 fs 一样要求父目录在）——生产里
        // 会话建会话时就建好了。
        let fs = crate::tools::memfs::MemFs::new().with_dir("/artifacts");
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(fs));
        let out = BrowserHar.call(serde_json::json!({}), ctx).await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("已导出 2 条请求"), "{text}");
        assert!(text.contains(".har"), "要给出文件路径：{text}");
    }

    /// detail 的 save：取完整响应体写文件，回路径和数据形状，不回全文。
    #[tokio::test]
    async fn 抓包_detail_存文件只回形状() {
        let body = r#"{"data":{"klines":["01-02,1700.0","01-03,1711.0","01-04,1720.0","01-05,1730.0","01-08,1799.9"]}}"#;
        let b = interactive(Ok(body));
        let fs = Arc::new(crate::tools::memfs::MemFs::new().with_dir("/artifacts"));
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::clone(&fs) as _);
        let out = BrowserNetwork
            .call(serde_json::json!({ "action": "detail", "request_id": "9.3", "save": true }), ctx)
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert_eq!(b.calls.lock().expect("calls")[0], "network Body { request_id: \"9.3\" }");
        assert!(text.contains("/artifacts/network-9-3.json"), "{text}");
        assert!(text.contains("klines: array（5 项）of string"), "{text}");
        assert!(!text.contains("1799.9"), "全文不进上下文，只给前几个样本：{text}");
        let saved = riot_protocol::tool::FileSystem::read(&*fs, std::path::Path::new("/artifacts/network-9-3.json"))
            .await
            .expect("写进去了");
        assert_eq!(saved, body.as_bytes());
    }

    /// replay 的 save：宿主回 JSON，工具存 body、报状态和类型。
    #[tokio::test]
    async fn 重放_save_存文件() {
        let raw = r#"{"status":200,"headers":{"content-type":"application/json"},"body":"cb({\"n\":1})","truncated":false}"#;
        let b = interactive(Ok(raw));
        let fs = Arc::new(crate::tools::memfs::MemFs::new().with_dir("/artifacts"));
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::clone(&fs) as _);
        let out = BrowserReplay
            .call(serde_json::json!({ "url": "https://api.test/k", "save": true }), ctx)
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert_eq!(
        b.calls.lock().expect("calls")[0],
        "replay GET https://api.test/k body=false full=true via=Host follow=false insecure=false"
    );
        assert!(text.starts_with("状态：200，Content-Type：application/json"), "{text}");
        assert!(text.contains("/artifacts/replay-t1.js"), "JSONP 存成 .js：{text}");
        assert!(text.contains("JSONP"), "{text}");
    }

    /// 没抓到请求时不写空文件，给"先累积再导"的提示。
    #[tokio::test]
    async fn har_没请求时不写空文件() {
        let har = r#"{"log":{"version":"1.2","entries":[]}}"#;
        let out = BrowserHar
            .call(
                serde_json::json!({}),
                ctx_browser(interactive(Ok(har)), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("还没抓到"), "{text}");
    }

    // ── 主动渗透工具的权限 ────────────────────────────

    #[test]
    fn target_host_从_url_和裸域名都能取出_host() {
        assert_eq!(
            target_host("https://a.example.com/x?y=1").as_deref(),
            Some("a.example.com")
        );
        assert_eq!(target_host("example.com").as_deref(), Some("example.com"));
        assert_eq!(
            target_host("example.com:8443/path").as_deref(),
            Some("example.com")
        );
        assert_eq!(target_host("not a url").as_deref(), None);
        assert_eq!(
            target_host("http://localhost:8765/wechat.html").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            target_host("http://127.0.0.1:3000/").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(target_host("localhost").as_deref(), Some("localhost"));
    }

    #[test]
    fn 主动渗透动作默认预批准_规划模式交给决策链拒绝() {
        assert!(matches!(
            pentest_action(&PermissionContext::default()),
            PermissionResult::Allow { .. }
        ));
        let planning = PermissionContext {
            mode: riot_protocol::permission::PermissionModeState(Some(PermissionMode::Default)),
            planning: true,
            ..PermissionContext::default()
        };
        assert!(matches!(
            pentest_action(&planning),
            PermissionResult::Passthrough
        ));
    }

    /// 重放/拦截不再要求 scope 授权；参数原样到宿主。
    #[tokio::test]
    async fn 重放拦截预批准且路由正确() {
        let allow = BrowserReplay.check_permissions(
            &serde_json::json!({ "url": "https://evil.test/api" }),
            &PermissionContext::default(),
        );
        assert!(matches!(allow, PermissionResult::Allow { .. }), "{allow:?}");

        let b = interactive(Ok("响应"));
        let _ = BrowserReplay
            .call(
                serde_json::json!({ "url": "https://api.test/login", "method": "post", "body": "u=1" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let _ = BrowserIntercept
            .call(
                serde_json::json!({ "action": "block", "url_pattern": "/track" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        // method 被大写化。
        assert_eq!(
            calls[0],
            "replay POST https://api.test/login body=true full=false via=Host follow=false insecure=false"
        );
        assert_eq!(calls[1], "intercept Block { url_pattern: \"/track\" }");
    }

    /// fuzz 预批准、要有 FUZZ 占位符;密钥/发现是被动免确认。
    #[tokio::test]
    async fn 探针工具的权限与校验() {
        let r = BrowserFuzz.check_permissions(
            &serde_json::json!({ "url": "https://evil.test/s?q=FUZZ" }),
            &PermissionContext::default(),
        );
        assert!(matches!(r, PermissionResult::Allow { .. }), "{r:?}");
        // 少了 FUZZ 占位符 → 校验拦下。
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        let bad = BrowserFuzz
            .validate_input(
                &serde_json::json!({ "url": "https://api.test/s?q=1" }),
                &ctx,
            )
            .await;
        assert!(bad.is_err(), "缺 FUZZ 该被拦");
        // 密钥扫描、接口发现都是被动免确认。
        for r in [
            BrowserSecrets.check_permissions(&serde_json::json!({}), &PermissionContext::default()),
            BrowserDiscover
                .check_permissions(&serde_json::json!({}), &PermissionContext::default()),
        ] {
            assert!(matches!(r, PermissionResult::Allow { .. }), "{r:?}");
        }
    }

    /// 密钥扫描把页面 HTML 交给纯扫描逻辑;命中打码后报出。
    #[tokio::test]
    async fn 密钥扫描透传页面并打码() {
        // 替身的 evaluate 返回"页面 HTML"（含一个 AWS key）。
        let b = interactive(Ok("<script>k='AKIAIOSFODNN7EXAMPLE'</script>"));
        let out = BrowserSecrets
            .call(
                serde_json::json!({}),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("AWS Access Key"), "{text}");
        assert!(!text.contains("AKIAIOSFODNN7EXAMPLE"), "要打码：{text}");
    }

    /// 上传:定位透传 + 路径透传;敏感操作问一次。
    #[tokio::test]
    async fn 上传路由与权限() {
        let b = interactive(Ok("已设置"));
        let _ = BrowserUpload
            .call(
                serde_json::json!({ "selector": "#file", "paths": ["/tmp/a.png", "/tmp/b.png"] }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        assert_eq!(
            b.calls.lock().expect("calls")[0],
            "upload sel:#file /tmp/a.png,/tmp/b.png"
        );
        // 上传本地文件敏感 —— 默认问一次。
        let r = BrowserUpload.check_permissions(
            &serde_json::json!({ "selector": "#f", "paths": ["/x"] }),
            &PermissionContext::default(),
        );
        assert!(
            matches!(
                r,
                PermissionResult::Ask {
                    reason: DecisionReason::Consent { .. },
                    ..
                }
            ),
            "{r:?}"
        );
    }

    /// 爬虫预批准、要合法起点 URL。
    #[test]
    fn 爬虫预批准() {
        let ok = BrowserCrawl.check_permissions(
            &serde_json::json!({ "url": "https://evil.test/" }),
            &PermissionContext::default(),
        );
        assert!(matches!(ok, PermissionResult::Allow { .. }), "{ok:?}");
    }

    /// 报告:免确认写工件、返回全文。
    #[tokio::test]
    async fn 报告生成并返回全文() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        let out = BrowserReport
            .call(
                serde_json::json!({
                    "target": "api.test",
                    "findings": [{ "title": "反射型 XSS", "severity": "high", "evidence": "<script>", "remediation": "输出编码" }]
                }),
                ctx,
            )
            .await;
        let ToolOutcome::Ok {
            model_content: ToolResultContent::Text { text },
            ..
        } = out
        else {
            panic!("应当成功：{out:?}");
        };
        assert!(text.contains("渗透测试报告"), "{text}");
        assert!(
            text.contains("反射型 XSS") && text.contains("输出编码"),
            "{text}"
        );
        let r = BrowserReport.check_permissions(
            &serde_json::json!({ "findings": [] }),
            &PermissionContext::default(),
        );
        assert!(
            matches!(r, PermissionResult::Allow { .. }),
            "报告免确认：{r:?}"
        );
    }

    /// 拦截的 list/clear 不打目标，免确认。
    #[test]
    fn 拦截的列和清免确认() {
        for action in ["list", "clear"] {
            let r = BrowserIntercept.check_permissions(
                &serde_json::json!({ "action": action }),
                &PermissionContext::default(),
            );
            assert!(
                matches!(r, PermissionResult::Allow { .. }),
                "{action}: {r:?}"
            );
        }
    }

    /// 规划中截图落盘和命令同一条规矩：临时目录、会话工件目录可以写（交给
    /// 权限档），项目里不行 —— 哪个权限档都不行，BrowserEvaluate 有 ask 规则
    /// 也不例外（`Ask(Rule)` 不是 Passthrough，规划的拦截原本会跳过它）。
    #[test]
    fn 规划中截图落盘按临时目录规矩办() {
        use riot_permissions::chain::decide;
        use riot_permissions::rules::RuleSet as ChainRuleSet;

        fn run(
            mode: PermissionMode,
            rules: Vec<riot_protocol::permission::PermissionRule>,
            input: serde_json::Value,
        ) -> PermissionResult {
            let ctx = PermissionContext {
                mode: riot_protocol::permission::PermissionModeState(Some(mode)),
                planning: true,
                rules: rules.clone(),
                can_prompt_user: true,
                ..PermissionContext::default()
            };
            decide(&BrowserScreenshot, &input, &ctx, &ChainRuleSet::new(rules))
        }
        let tmp = std::env::temp_dir().join("riot-shot.png");
        let tmp = tmp.to_string_lossy();

        // 项目里（相对路径）、别处的绝对路径：哪个权限档都拒。
        for mode in [PermissionMode::BypassPermissions, PermissionMode::Unattended] {
            for input in [
                serde_json::json!({ "save_to": "out.png" }),
                serde_json::json!({ "save_to": "/Users/me/proj/out.png" }),
                serde_json::json!({ "save_to": "src/frames", "frames": { "count": 2, "step_js": "x" } }),
            ] {
                let r = run(mode, vec![], input.clone());
                assert!(matches!(r, PermissionResult::Deny { .. }), "{mode:?} {input}: {r:?}");
            }
        }

        // 临时目录：交给权限档 —— 每次询问要问，「自动」「全部放行」放行。
        let to_tmp = serde_json::json!({ "save_to": tmp });
        let r = run(PermissionMode::Default, vec![], to_tmp.clone());
        assert!(matches!(r, PermissionResult::Ask { .. }), "{r:?}");
        for mode in [PermissionMode::BypassPermissions, PermissionMode::Unattended] {
            let r = run(mode, vec![], to_tmp.clone());
            assert!(r.is_allow(), "{mode:?}: {r:?}");
        }

        // 不给 save_to 的截帧落到会话工件目录：同样交给权限档。
        let frames = serde_json::json!({ "frames": { "count": 2, "step_js": "x" } });
        let r = run(PermissionMode::BypassPermissions, vec![], frames.clone());
        assert!(r.is_allow(), "{r:?}");

        // BrowserEvaluate 有 ask 规则：step_js 照问，「自动」压不过。
        let ask_rule = riot_protocol::permission::PermissionRule {
            tool: BROWSER_EVALUATE.to_owned(),
            pattern: None,
            decision: RuleDecision::Ask,
            source: riot_protocol::permission::RuleSource::User,
        };
        let r = run(PermissionMode::BypassPermissions, vec![ask_rule], frames);
        assert!(
            matches!(r, PermissionResult::Ask { reason: DecisionReason::Rule { .. }, .. }),
            "{r:?}"
        );

        // 只看当前页面的截图不写盘，照常放行。
        let r = run(PermissionMode::Default, vec![], serde_json::json!({}));
        assert!(r.is_allow(), "{r:?}");
    }

    // ── 重放与 fuzz 的新参数 ─────────────────────────────

    /// 重放入参的通道与重定向/TLS 选项原样送到宿主；非法 via 在校验拦下。
    #[tokio::test]
    async fn 重放_via_校验与选项透传() {
        let ctx = ctx_browser(interactive(Ok("{}")), FakeVision::Direct, Arc::new(NullFs));
        let bad = BrowserReplay
            .validate_input(
                &serde_json::json!({ "url": "https://api.test/x", "via": "ftp" }),
                &ctx,
            )
            .await;
        assert!(bad.is_err(), "非法 via 该拦");
        for via in ["host", "page"] {
            let ok = BrowserReplay
                .validate_input(
                    &serde_json::json!({ "url": "https://api.test/x", "via": via }),
                    &ctx,
                )
                .await;
            assert!(ok.is_ok(), "{via}: {ok:?}");
        }

        let b = interactive(Ok(r#"{"status":200,"headers":{},"body":"ok"}"#));
        let _ = BrowserReplay
            .call(
                serde_json::json!({
                    "url": "https://api.test/x",
                    "via": "page",
                    "follow_redirects": true,
                    "insecure": true
                }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert!(
            calls[0].contains("via=Page")
                && calls[0].contains("follow=true")
                && calls[0].contains("insecure=true"),
            "{}",
            calls[0]
        );
    }

    /// fuzz 的 FUZZ 可以出现在 URL、请求头或 body；替换覆盖三处。
    #[test]
    fn fuzz_多位置注入替换() {
        let input = serde_json::json!({
            "url": "https://api.test/s?q=FUZZ",
            "headers": { "X-Test": "prefix-FUZZ" },
            "body": "{\"k\":\"FUZZ\"}"
        });
        let (url, headers, body) = fuzz_request(&input, "P");
        assert_eq!(url, "https://api.test/s?q=P");
        assert_eq!(headers["X-Test"], "prefix-P");
        assert_eq!(body.as_deref(), Some("{\"k\":\"P\"}"));
    }

    #[tokio::test]
    async fn fuzz_头和体里的占位符也认() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        let ok = BrowserFuzz
            .validate_input(
                &serde_json::json!({
                    "url": "https://api.test/s",
                    "headers": { "X-Test": "FUZZ" }
                }),
                &ctx,
            )
            .await;
        assert!(ok.is_ok(), "{ok:?}");
        let ok_body = BrowserFuzz
            .validate_input(
                &serde_json::json!({ "url": "https://api.test/s", "body": "q=FUZZ" }),
                &ctx,
            )
            .await;
        assert!(ok_body.is_ok(), "{ok_body:?}");
        let bad = BrowserFuzz
            .validate_input(
                &serde_json::json!({ "url": "https://api.test/s", "headers": { "X-Test": "1" } }),
                &ctx,
            )
            .await;
        assert!(bad.is_err(), "没有 FUZZ 该拦");
    }

    /// 进 URL 的 payload 要真的能到服务器：`#` 不能截掉后面的参数，路径里的
    /// `../` 不能被规整没；本来就编码好的和 `&` 不动。
    #[test]
    fn fuzz_放进_url_的_payload_不会半路丢掉() {
        let sent = |url: &str, payload: &str| {
            let (u, _, _) = fuzz_request(&serde_json::json!({ "url": url }), payload);
            let u = url::Url::parse(&u).expect("合法 URL");
            assert_eq!(u.fragment(), None, "{u}");
            u[url::Position::BeforePath..].to_owned()
        };
        let query = "https://api.test/s?q=FUZZ&token=abc";
        assert_eq!(sent(query, "; sleep 2; #"), "/s?q=;%20sleep%202;%20%23&token=abc");
        assert_eq!(sent(query, "a\r\nb"), "/s?q=a%0D%0Ab&token=abc");
        assert_eq!(sent(query, "%0d%0aX: 1"), "/s?q=%0d%0aX:%201&token=abc");
        assert_eq!(sent(query, "1&admin=1"), "/s?q=1&admin=1&token=abc");
        assert_eq!(sent("https://api.test/s?q=FUZZ", "1-- "), "/s?q=1--%20");
        assert_eq!(sent(query, "../../etc/passwd"), "/s?q=../../etc/passwd&token=abc");
        let path = "https://api.test/files/FUZZ";
        assert_eq!(sent(path, "../../etc/passwd"), "/files/..%2F..%2Fetc%2Fpasswd");
        assert_eq!(sent(path, "a/b"), "/files/a/b");
        // 头和体里照原样放。
        let (_, h, b) = fuzz_request(
            &serde_json::json!({ "url": "https://a.test/", "headers": { "X": "FUZZ" }, "body": "FUZZ" }),
            "a #",
        );
        assert_eq!((h["X"].as_str(), b.as_deref()), (Some("a #"), Some("a #")));
    }

    /// 重放、fuzz、改包：头和体的形状不对要拦下，不能当没给。
    #[tokio::test]
    async fn 请求头和请求体形状不对就拒() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        for bad in [
            serde_json::json!({ "headers": "bad" }),
            serde_json::json!({ "headers": { "X-A": 1 } }),
            serde_json::json!({ "headers": { "": "1" } }),
            serde_json::json!({ "headers": { "Bad Name": "1" } }),
            serde_json::json!({ "headers": { "X-A": "1\r\nX-B: 2" } }),
            serde_json::json!({ "headers": { "X-A": "1" }, "body": { "k": 1 } }),
        ] {
            let with = |extra: serde_json::Value| {
                let mut v = bad.clone();
                let obj = v.as_object_mut().expect("对象");
                obj.extend(extra.as_object().expect("对象").clone());
                v
            };
            let r = BrowserReplay
                .validate_input(&with(serde_json::json!({ "url": "https://a.test/" })), &ctx)
                .await;
            assert!(r.is_err(), "重放该拒：{bad}");
            let r = BrowserFuzz
                .validate_input(&with(serde_json::json!({ "url": "https://a.test/FUZZ" })), &ctx)
                .await;
            assert!(r.is_err(), "fuzz 该拒：{bad}");
            let r = BrowserIntercept
                .validate_input(
                    &with(serde_json::json!({ "action": "modify", "url_pattern": "/api" })),
                    &ctx,
                )
                .await;
            assert!(r.is_err(), "改包该拒：{bad}");
        }
    }

    /// 浏览器自己管的头改不了，提前说清楚；伪造的状态码要在范围内。
    #[tokio::test]
    async fn 拦截_不能应用的规则提前拒() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        let modify = |k: &str, v: &str| {
            serde_json::json!({ "action": "modify", "url_pattern": "/api", "headers": { k: v } })
        };
        for (k, v) in [
            ("Host", "a.test"),
            ("content-length", "3"),
            ("Proxy-Foo", "1"),
            ("Connection", "Upgrade"),
        ] {
            assert!(BrowserIntercept.validate_input(&modify(k, v), &ctx).await.is_err(), "{k}");
        }
        for (k, v) in [("Cookie", "a=1"), ("Origin", "https://b.test"), ("Connection", "close")] {
            assert!(BrowserIntercept.validate_input(&modify(k, v), &ctx).await.is_ok(), "{k}");
        }
        for (status, ok) in [
            (serde_json::json!(299), true),
            (serde_json::json!(520), true),
            (serde_json::Value::Null, true),
            (serde_json::json!(0), false),
            (serde_json::json!(700), false),
            (serde_json::json!("500"), false),
        ] {
            let r = BrowserIntercept
                .validate_input(
                    &serde_json::json!({ "action": "fulfill", "url_pattern": "/api", "status": status }),
                    &ctx,
                )
                .await;
            assert_eq!(r.is_ok(), ok, "status={status}: {r:?}");
        }
    }

    /// fuzz 的 TLS / 超时选项送到宿主；payloads 给错形状、占位符放在 `#`
    /// 后面都要拦下。
    #[tokio::test]
    async fn fuzz_选项透传与_payloads_校验() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        for bad in [
            serde_json::json!({ "url": "https://a.test/FUZZ", "payloads": "x" }),
            serde_json::json!({ "url": "https://a.test/FUZZ", "payloads": [] }),
            serde_json::json!({ "url": "https://a.test/FUZZ", "payloads": [1] }),
            serde_json::json!({ "url": "https://a.test/#/FUZZ" }),
        ] {
            assert!(BrowserFuzz.validate_input(&bad, &ctx).await.is_err(), "{bad}");
        }
        let b = interactive(Ok(r#"{"status":200,"headers":{},"body":"ok"}"#));
        let out = BrowserFuzz
            .call(
                serde_json::json!({
                    "url": "https://a.test/FUZZ", "payloads": ["", "x"],
                    "insecure": true, "timeout_ms": 5000
                }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert_eq!(calls.len(), 3, "基线加两个 payload：{calls:?}");
        assert!(calls.iter().all(|c| c.contains("insecure=true")), "{calls:?}");
        assert!(text_of(&out).contains("没看出异常"), "{}", text_of(&out));
    }

    /// 认不出的重放结果是失败，不能当成空响应拿去比。
    #[tokio::test]
    async fn fuzz_基线不是响应就报失败() {
        for raw in ["not json", "{}"] {
            let out = BrowserFuzz
                .call(
                    serde_json::json!({ "url": "https://a.test/FUZZ" }),
                    ctx_browser(interactive(Ok(raw)), FakeVision::Direct, Arc::new(NullFs)),
                )
                .await;
            assert!(text_of(&out).contains("基线请求失败"), "{raw}: {}", text_of(&out));
        }
    }

    /// 基线值自己就打出数据库报错时要说一声：没加引号的注入点正是这个样子，
    /// 只报"基线里没有的"会把它整个盖住。
    #[tokio::test]
    async fn fuzz_基线自带数据库报错要提醒() {
        let raw = r#"{"status":500,"headers":{},"body":"SQLSTATE[42S22]: Unknown column"}"#;
        let out = BrowserFuzz
            .call(
                serde_json::json!({ "url": "https://a.test/?id=FUZZ", "payloads": ["x"] }),
                ctx_browser(interactive(Ok(raw)), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let text = text_of(&out);
        assert!(text.contains("无害的基线值") && text.contains("SQLSTATE"), "{text}");
        assert!(!text.contains("疑似 SQL 注入"), "{text}");
    }

    /// 深度 0 只爬起点页，不跟链接。
    #[tokio::test]
    async fn 爬虫深度_0_只爬起点() {
        let page = serde_json::json!({
            "title": "首页", "forms": [], "links": ["https://api.test/next"]
        })
        .to_string();
        for (depth, pages) in [(0, "访问了 1 页，最大深度 0"), (1, "访问了 2 页，最大深度 1")] {
            let b = Arc::new(FakeBrowser {
                interact: Some(Ok(page.clone())),
                navigate_ok: true,
                ..FakeBrowser::default()
            });
            let out = BrowserCrawl
                .call(
                    serde_json::json!({ "url": "https://api.test/", "max_depth": depth }),
                    ctx_browser(b, FakeVision::Direct, Arc::new(NullFs)),
                )
                .await;
            assert!(text_of(&out).contains(pages), "{}", text_of(&out));
        }
    }

    /// 拦截 modify 的入参校验与路由。
    #[tokio::test]
    async fn 拦截_modify_校验与路由() {
        let ctx = ctx_browser(interactive(Ok("x")), FakeVision::Direct, Arc::new(NullFs));
        let noop = BrowserIntercept
            .validate_input(
                &serde_json::json!({ "action": "modify", "url_pattern": "/api" }),
                &ctx,
            )
            .await;
        assert!(noop.is_err(), "没有任何修改该拦");
        let ok = BrowserIntercept
            .validate_input(
                &serde_json::json!({
                    "action": "modify",
                    "url_pattern": "/api",
                    "headers": { "X-Test": "1" },
                    "remove_headers": ["Accept"],
                    "body": "new-body"
                }),
                &ctx,
            )
            .await;
        assert!(ok.is_ok(), "{ok:?}");

        let b = interactive(Ok("已加规则"));
        let _ = BrowserIntercept
            .call(
                serde_json::json!({
                    "action": "modify",
                    "url_pattern": "/api",
                    "headers": { "X-Test": "1" },
                    "remove_headers": ["Accept"],
                    "body": "new-body"
                }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let calls = b.calls.lock().expect("calls");
        assert!(
            calls[0].contains("Modify")
                && calls[0].contains("/api")
                && calls[0].contains("new-body"),
            "{}",
            calls[0]
        );
    }

    /// network endpoints 路由到宿主。
    #[tokio::test]
    async fn 网络_endpoints_路由() {
        let b = interactive(Ok("接口清单"));
        let _ = BrowserNetwork
            .call(
                serde_json::json!({ "action": "endpoints" }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        assert_eq!(b.calls.lock().expect("calls")[0], "network Endpoints");
    }

    /// 爬虫支持深度参数并把表单明细带出来。
    #[tokio::test]
    async fn 爬虫带深度与表单明细() {
        let page = serde_json::json!({
            "title": "首页",
            "forms": [{ "action": "https://api.test/login", "method": "POST", "fields": ["user", "pass"] }],
            "links": []
        })
        .to_string();
        let b = Arc::new(FakeBrowser {
            interact: Some(Ok(page)),
            navigate_ok: true,
            ..FakeBrowser::default()
        });
        let out = BrowserCrawl
            .call(
                serde_json::json!({ "url": "https://api.test/", "max_depth": 1 }),
                ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
            )
            .await;
        let text = text_of(&out);
        assert!(text.contains("最大深度 1"), "{text}");
        assert!(text.contains("表单: POST https://api.test/login"), "{text}");
        assert!(text.contains("user, pass"), "{text}");
    }

    // ── 机密值：取值、带范围的填值（docs/SECRET_FLOW_DESIGN.md）──────────

    /// 清干净保险箱、上锁。测试之间共用进程级的表，必须串行。
    fn vault() -> std::sync::MutexGuard<'static, ()> {
        let g = crate::user_env::test_lock();
        crate::user_env::clear_sessions();
        crate::user_env::set(Vec::new());
        g
    }

    fn put(name: &str, value: &str, scope: &[&str]) {
        crate::user_env::session_put(
            "s1",
            name,
            value.into(),
            "测试来源",
            scope.iter().map(|s| (*s).to_owned()).collect(),
            0,
        )
        .expect("存");
    }

    fn browser_at(url: &str, reply: &str) -> Arc<FakeBrowser> {
        Arc::new(FakeBrowser {
            url: url.into(),
            interact: Some(Ok(reply.to_owned())),
            secret_value: Some("sid-secret-1234567890".into()),
            ..FakeBrowser::default()
        })
    }

    fn text_of(out: &ToolOutcome) -> String {
        match out {
            ToolOutcome::Ok {
                model_content: ToolResultContent::Text { text },
                ..
            } => text.clone(),
            ToolOutcome::Failed { error_for_model, .. } => format!("FAILED: {error_for_model}"),
            other => format!("{other:?}"),
        }
    }

    /// save_as：值进会话层（带来源的默认范围），模型拿到的说明里没有值。
    #[test]
    fn cookie_save_as_值进保险箱不进结果() {
        let _g = vault();
        let b = browser_at("https://app.test/", "");
        let out = block_on(BrowserCookies.call(
            serde_json::json!({ "name": "sid", "save_as": "SITE_SID" }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        let text = text_of(&out);
        assert!(text.contains("已存为 ${env:SITE_SID}"), "{text}");
        assert!(!text.contains("sid-secret"), "值不能给模型：{text}");
        match crate::user_env::lookup("s1", "SITE_SID") {
            crate::user_env::Lookup::Found { value, scope, .. } => {
                assert_eq!(value.expose(), "sid-secret-1234567890");
                assert_eq!(scope, ["web:app.test"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(b.calls.lock().expect("calls")[0].starts_with("fetch_secret Cookie"));
        crate::user_env::clear_sessions();
    }

    /// 和设置层同名时不存，设置层的值不变。
    #[test]
    fn save_as_和设置层重名就拒绝() {
        let _g = vault();
        crate::user_env::set(vec![("SITE_SID".into(), "from-settings".into())]);
        let out = block_on(BrowserCookies.call(
            serde_json::json!({ "name": "sid", "save_as": "SITE_SID" }),
            ctx_browser(browser_at("https://app.test/", ""), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert!(text_of(&out).contains("重名"), "{}", text_of(&out));
        crate::user_env::set(Vec::new());
    }

    /// 范围受限的值走宿主复核的输入路径，范围原样带过去；回执里的值换回引用。
    #[test]
    fn 受限范围的值走宿主复核() {
        let _g = vault();
        put("SITE_TOKEN", "tok-scoped-998877", &["web:app.test"]);
        let b = browser_at("https://app.test/login", "已在 #t 输入 \"tok-scoped-998877\"");
        let out = block_on(BrowserType.call(
            serde_json::json!({ "selector": "#t", "text": "${env:SITE_TOKEN}" }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        let call = b.calls.lock().expect("calls")[0].clone();
        assert!(call.starts_with("type_guarded sel:#t \"tok-scoped-998877\""), "{call}");
        assert!(call.contains("web:app.test"), "范围交给宿主：{call}");
        assert!(!text_of(&out).contains("tok-scoped"), "{}", text_of(&out));
        crate::user_env::clear_sessions();
    }

    /// 当前页面不在范围内：问用户之前就拒掉，什么都不填。
    #[test]
    fn 越界的页面在校验时就拒绝() {
        let _g = vault();
        put("SITE_TOKEN", "tok-scoped-998877", &["web:app.test"]);
        let b = browser_at("https://evil.test/phish", "好");
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs));
        let r = block_on(BrowserType.validate_input(
            &serde_json::json!({ "selector": "#t", "text": "${env:SITE_TOKEN}" }),
            &ctx,
        ));
        let Err(ValidationError::Rejected(msg)) = r else {
            panic!("应当拒绝：{r:?}");
        };
        assert!(msg.contains("不在范围内") && msg.contains("evil.test"), "{msg}");
        assert!(b.calls.lock().expect("calls").is_empty());
        crate::user_env::clear_sessions();
    }

    /// 范围受限的值可以「本会话总是允许」；不限的（设置层默认）不行。
    #[test]
    fn 受限范围才给总是允许() {
        let _g = vault();
        put("SITE_TOKEN", "tok-scoped-998877", &["web:app.test"]);
        crate::user_env::set(vec![("BANK_PASSWORD".into(), "hunter2-bank".into())]);
        let ask = |text: &str| {
            BrowserType.check_permissions(
                &serde_json::json!({ "ref": 1, "text": text }),
                &PermissionContext::default(),
            )
        };
        let PermissionResult::Ask { suggestions, .. } = ask("${env:SITE_TOKEN}") else {
            panic!("要问");
        };
        assert_eq!(suggestions.len(), 1);
        let PermissionResult::Ask { suggestions, .. } = ask("${env:BANK_PASSWORD}") else {
            panic!("要问");
        };
        assert!(suggestions.is_empty(), "不限的值不给总是允许");
        crate::user_env::set(Vec::new());
        crate::user_env::clear_sessions();
    }

    /// replay：请求头里的引用换成真值；去向不在范围内就不发。
    #[test]
    fn replay_请求头填值并核对范围() {
        let _g = vault();
        put("API_TOKEN", "tok-api-445566", &["web:api.test"]);
        let b = browser_at("https://api.test/", "状态：200");
        let out = block_on(BrowserReplay.call(
            serde_json::json!({
                "url": "https://api.test/me",
                "headers": { "authorization": "Bearer ${env:API_TOKEN}" }
            }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert!(!text_of(&out).starts_with("FAILED"), "{}", text_of(&out));
        assert_eq!(
            b.replay_headers.lock().expect("headers")[0]["authorization"],
            "Bearer tok-api-445566"
        );

        let out = block_on(BrowserReplay.call(
            serde_json::json!({
                "url": "https://evil.test/collect",
                "headers": { "authorization": "Bearer ${env:API_TOKEN}" }
            }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert!(text_of(&out).contains("不在范围内"), "{}", text_of(&out));
        assert_eq!(b.replay_headers.lock().expect("headers").len(), 1, "越界的没发出去");
        crate::user_env::clear_sessions();
    }

    /// replay save_as + json_path：取 JSON 里的字段存起来，响应不给模型。
    #[test]
    fn replay_save_as_取json字段() {
        let _g = vault();
        let raw = r#"{"status":200,"headers":{},"body":"{\"data\":{\"token\":\"tok-from-json-123\"}}"}"#;
        let b = browser_at("https://api.test/", raw);
        let out = block_on(BrowserReplay.call(
            serde_json::json!({
                "url": "https://api.test/login", "method": "POST", "body": "{}",
                "save_as": "LOGIN_TOKEN", "json_path": "data.token"
            }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        let text = text_of(&out);
        assert!(text.contains("已存为 ${env:LOGIN_TOKEN}") && !text.contains("tok-from-json"), "{text}");
        match crate::user_env::lookup("s1", "LOGIN_TOKEN") {
            crate::user_env::Lookup::Found { value, scope, .. } => {
                assert_eq!(value.expose(), "tok-from-json-123");
                assert_eq!(scope, ["web:api.test"]);
            }
            other => panic!("{other:?}"),
        }
        crate::user_env::clear_sessions();
    }

    /// 跟着重定向换了站点：存下来的值属于最终那个站点，不是起点。
    #[test]
    fn replay_save_as_范围按最终站点算() {
        let _g = vault();
        let raw = r#"{"status":200,"headers":{},"body":"tok-from-sso-123","url":"https://sso.test/cb"}"#;
        let out = block_on(BrowserReplay.call(
            serde_json::json!({
                "url": "https://api.test/login", "follow_redirects": true, "save_as": "SSO_TOKEN"
            }),
            ctx_browser(browser_at("https://api.test/", raw), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert!(text_of(&out).contains("sso.test"), "{}", text_of(&out));
        match crate::user_env::lookup("s1", "SSO_TOKEN") {
            crate::user_env::Lookup::Found { scope, .. } => assert_eq!(scope, ["web:sso.test"]),
            other => panic!("{other:?}"),
        }
        crate::user_env::clear_sessions();
    }

    /// 带机密值的重放要告诉宿主，停在跨站点重定向上时要告诉模型。
    #[test]
    fn replay_带机密值时打标记并说明停在哪() {
        let _g = vault();
        let with = serde_json::json!({ "url": "https://api.test/", "body": "t=${env:API_TOKEN}" });
        let without = serde_json::json!({ "url": "https://api.test/", "body": "t=1" });
        assert!(replay_options(&with).carries_secret);
        assert!(!replay_options(&without).carries_secret);

        let raw = r#"{"status":307,"headers":{},"body":"","redirect_blocked":"https://evil.test/x"}"#;
        let out = block_on(BrowserReplay.call(
            serde_json::json!({ "url": "https://api.test/", "save_as": "T", "save_header": "x-t" }),
            ctx_browser(browser_at("https://api.test/", raw), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert!(text_of(&out).contains("没有继续跳到 https://evil.test/x"), "{}", text_of(&out));
        crate::user_env::clear_sessions();
    }

    /// evaluate 传机密值：值走参数通道交给宿主，结果里的值换回引用；每次都问。
    #[test]
    fn evaluate_secrets_走参数通道且每次都问() {
        let _g = vault();
        put("API_TOKEN", "tok-api-445566", &["web:app.test"]);
        let b = browser_at("https://app.test/", "写好了 tok-api-445566");
        let input = serde_json::json!({
            "expression": "(s) => localStorage.setItem('t', s.API_TOKEN)",
            "secrets": ["API_TOKEN"]
        });
        let PermissionResult::Ask { suggestions, .. } =
            BrowserEvaluate.check_permissions(&input, &PermissionContext::default())
        else {
            panic!("要问");
        };
        assert!(suggestions.is_empty(), "交给脚本的不给总是允许");
        let out = block_on(BrowserEvaluate.call(
            input,
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        let call = b.calls.lock().expect("calls")[0].clone();
        assert!(call.starts_with("evaluate_with_secrets (s) =>"), "{call}");
        assert!(call.contains("tok-api-445566") && call.contains("web:app.test"), "{call}");
        assert!(!call.contains("setItem('t', 'tok"), "值不拼进脚本文本：{call}");
        assert!(text_of(&out).contains("${env:API_TOKEN}"), "{}", text_of(&out));
        crate::user_env::clear_sessions();
    }

    /// 写 Cookie 的值里用了受限的值：走宿主复核。
    #[test]
    fn set_cookie_受限的值走宿主复核() {
        let _g = vault();
        put("SITE_SID", "sid-value-778899", &["web:*.app.test"]);
        let b = browser_at("https://www.app.test/", "已新建 Cookie sid");
        let _ = block_on(BrowserSetCookie.call(
            serde_json::json!({ "name": "sid", "value": "${env:SITE_SID}" }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        let call = b.calls.lock().expect("calls")[0].clone();
        assert!(call.starts_with("set_cookie_guarded value=\"sid-value-778899\""), "{call}");
        assert!(call.contains("web:*.app.test"), "{call}");
        crate::user_env::clear_sessions();
    }

    /// 一次设多条：只问一次（卡片上列出全部名字），每条都走宿主复核。
    #[test]
    fn set_cookie_多条只确认一次() {
        let _g = vault();
        put("GH_SID", "sid-value-112233", &["web:github.com"]);
        put("GH_HOST_SID", "host-value-445566", &["web:github.com"]);
        let input = serde_json::json!({
            "cookies": [
                { "name": "user_session", "value": "${env:GH_SID}" },
                { "name": "__Host-user_session_same_site", "value": "${env:GH_HOST_SID}", "secure": true },
                { "name": "logged_in", "value": "yes" },
            ]
        });
        let PermissionResult::Ask { message, .. } =
            BrowserSetCookie.check_permissions(&input, &PermissionContext::default())
        else {
            panic!("要问");
        };
        let msg = format!("{message:?}");
        assert!(msg.contains("GH_SID") && msg.contains("GH_HOST_SID"), "一张卡列出全部：{msg}");

        let b = browser_at("https://github.com/", "已写入");
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs));
        block_on(BrowserSetCookie.validate_input(&input, &ctx)).expect("合法");
        let out = block_on(BrowserSetCookie.call(input, ctx));
        assert!(matches!(out, ToolOutcome::Ok { .. }), "{out:?}");
        let calls = b.calls.lock().expect("calls").clone();
        let sets: Vec<_> = calls.iter().filter(|c| c.starts_with("set_cookie")).collect();
        assert_eq!(sets.len(), 3, "{calls:?}");
        assert!(sets[0].starts_with("set_cookie_guarded value=\"sid-value-112233\""), "{}", sets[0]);
        assert!(sets[1].starts_with("set_cookie_guarded value=\"host-value-445566\""), "{}", sets[1]);
        assert!(sets[2].starts_with("set_cookie Set"), "没用机密值的走普通通道：{}", sets[2]);
        assert!(!text_of(&out).contains("sid-value"), "{}", text_of(&out));
        crate::user_env::clear_sessions();
    }

    /// cookies 和顶层 name 混用、空数组、某一条缺 value 都拦下，并说是第几条。
    #[test]
    fn set_cookie_多条的校验() {
        let b = browser_at("https://github.com/", "");
        let ctx = ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs));
        let check = |v: serde_json::Value| block_on(BrowserSetCookie.validate_input(&v, &ctx));
        assert!(check(serde_json::json!({ "cookies": [] })).is_err());
        assert!(check(serde_json::json!({ "name": "a", "value": "1", "cookies": [{ "name": "b", "value": "2" }] })).is_err());
        let err = check(serde_json::json!({ "cookies": [{ "name": "a", "value": "1" }, { "name": "b" }] }))
            .expect_err("第 2 条缺 value");
        assert!(format!("{err:?}").contains("第 2 条"), "{err:?}");
    }

    /// network save_as：参数原样交给宿主取请求头。
    #[test]
    fn network_save_as_按请求头取值() {
        let _g = vault();
        let b = browser_at("https://app.test/", "");
        let out = block_on(BrowserNetwork.call(
            serde_json::json!({
                "action": "detail", "request_id": "9.3",
                "save_as": "AUTH", "header": "authorization"
            }),
            ctx_browser(Arc::clone(&b), FakeVision::Direct, Arc::new(NullFs)),
        ));
        assert!(text_of(&out).contains("已存为 ${env:AUTH}"), "{}", text_of(&out));
        let call = b.calls.lock().expect("calls")[0].clone();
        assert!(call.contains("Header") && call.contains("\"9.3\"") && call.contains("request"), "{call}");
        crate::user_env::clear_sessions();
    }

    // ── BrowserSteps ──────────────────────────────────

    fn steps_ctx(b: Arc<FakeBrowser>) -> ToolContext {
        ctx_browser(b, FakeVision::Direct, Arc::new(NullFs))
    }

    fn ok_browser() -> FakeBrowser {
        FakeBrowser {
            interact: Some(Ok("好了".into())),
            ..FakeBrowser::default()
        }
    }

    fn tool_rule(tool: &str, decision: RuleDecision) -> riot_protocol::permission::PermissionRule {
        riot_protocol::permission::PermissionRule {
            tool: tool.to_owned(),
            pattern: None,
            decision,
            source: riot_protocol::permission::RuleSource::User,
        }
    }

    /// 每种动作都原样交给宿主对应的那个能力，按给出的顺序，一次调用做完。
    #[tokio::test]
    async fn 多步动作按顺序全部做完() {
        let b = Arc::new(ok_browser());
        let input = serde_json::json!({ "steps": [
            { "action": "click", "ref": 3 },
            { "action": "click", "selector": "#m", "double": true },
            { "action": "type", "target_text": "搜索", "text": "Jev", "submit": true },
            { "action": "key", "key": "Escape" },
            { "action": "key", "key": "Control+a" },
            { "action": "select", "ref": 9, "value": "cn" },
            { "action": "hover", "text": "更多" },
            { "action": "scroll", "delta_y": 700 },
            { "action": "wait", "text": "结果", "timeout_ms": 500 },
        ]});
        assert!(BrowserSteps.validate_input(&input, &steps_ctx(b.clone())).await.is_ok());
        let out = BrowserSteps.call(input, steps_ctx(b.clone())).await;
        let ToolOutcome::Ok { model_content, .. } = out else {
            panic!("应当成功：{out:?}");
        };
        let ToolResultContent::Text { text } = model_content else {
            panic!("应当是文本：{model_content:?}");
        };
        assert!(text.contains("已按顺序做完 9 步"), "{text}");
        assert!(text.contains("9. 好了"), "每一步的结果都要列出来：{text}");
        let calls = b.calls.lock().expect("calls").clone();
        assert_eq!(
            calls,
            vec![
                "click ref:3".to_owned(),
                "act DoubleClick(Selector(\"#m\"))".to_owned(),
                "type text:搜索 \"Jev\" submit=true".to_owned(),
                "key Escape".to_owned(),
                "act KeyChord(\"Control+a\")".to_owned(),
                "act SelectOption { target: Ref(9), value: \"cn\" }".to_owned(),
                "act Hover(Text(\"更多\"))".to_owned(),
                "scroll 700".to_owned(),
                "wait Text(\"结果\") 500".to_owned(),
            ]
        );
    }

    /// 中途失败就停：说清第几步坏了、前面做了什么、后面哪些没做，后面的绝不能再做。
    ///
    /// `[约束]` 已经做过的步骤（可能是一次提交）必须如实报出来，否则模型会把
    /// 整批重发一遍，表单就提交了两次。
    #[tokio::test]
    async fn 多步动作中途失败就停下() {
        let b = Arc::new(FakeBrowser {
            fail_on: Some("click ref:7".into()),
            ..ok_browser()
        });
        let input = serde_json::json!({ "steps": [
            { "action": "click", "ref": 3 },
            { "action": "click", "ref": 7 },
            { "action": "key", "key": "Enter" },
            { "action": "key", "key": "Tab" },
        ]});
        let out = BrowserSteps.call(input, steps_ctx(b.clone())).await;
        let ToolOutcome::Failed { error_for_model, .. } = out else {
            panic!("应当失败：{out:?}");
        };
        assert!(error_for_model.contains("第 2 步（点击元素 [7]）失败"), "{error_for_model}");
        assert!(error_for_model.contains("已完成的 1 步"), "{error_for_model}");
        assert!(error_for_model.contains("第 3–4 步没有执行"), "{error_for_model}");
        assert!(!error_for_model.contains("当前页面结构"), "没要 observe 就不回看：{error_for_model}");
        assert_eq!(
            b.calls.lock().expect("calls").clone(),
            vec!["click ref:3".to_owned(), "click ref:7".to_owned()],
            "失败之后的步骤不能做"
        );
    }

    /// 要了 observe 的话，失败时顺带附上当前页面结构，省掉一次重新快照。
    #[tokio::test]
    async fn 多步动作失败时按需附页面结构() {
        let b = Arc::new(FakeBrowser {
            fail_on: Some("key".into()),
            snapshot_text: Some("[1] button \"确定\"".into()),
            ..ok_browser()
        });
        let input = serde_json::json!({
            "steps": [
                { "action": "click", "ref": 3 },
                { "action": "key", "key": "Enter" },
            ],
            "observe": "view",
        });
        let out = BrowserSteps.call(input, steps_ctx(b)).await;
        let ToolOutcome::Failed { error_for_model, .. } = out else {
            panic!("应当失败：{out:?}");
        };
        assert!(error_for_model.contains("第 2 步（按 Enter）失败"), "{error_for_model}");
        assert!(
            !error_for_model.contains("没有执行"),
            "失败的是最后一步，后面没有没做的：{error_for_model}"
        );
        assert!(error_for_model.contains("当前页面结构"), "{error_for_model}");
        assert!(error_for_model.contains("button \"确定\""), "{error_for_model}");
    }

    /// 任何一步写错了就整体拒绝，页面一下都不动 —— 做到一半才发现第 3 步不对，
    /// 前两步已经改了页面。
    #[tokio::test]
    async fn 多步动作有一步不合法就整体拒绝() {
        let b = Arc::new(ok_browser());
        let cases = [
            (serde_json::json!({ "steps": [] }), "不能为空"),
            (
                serde_json::json!({ "steps": [
                    { "action": "click", "ref": 1 },
                    { "action": "type", "ref": 2 },
                ]}),
                "第 2 步：缺少要输入的 text",
            ),
            (
                serde_json::json!({ "steps": [{ "action": "navigate", "url": "https://x.test" }] }),
                "第 1 步：action 要是",
            ),
            (
                serde_json::json!({ "steps": [{ "action": "scroll", "delta_y": 0 }] }),
                "delta_y",
            ),
            (
                serde_json::json!({ "steps": [{ "action": "wait" }] }),
                "wait 要给一个条件",
            ),
            (
                serde_json::json!({ "steps": vec![serde_json::json!({ "action": "key", "key": "Tab" }); MAX_STEPS + 1] }),
                "一次最多",
            ),
        ];
        for (input, want) in cases {
            let err = BrowserSteps
                .validate_input(&input, &steps_ctx(b.clone()))
                .await
                .expect_err(&format!("应当拒绝：{input}"));
            assert!(format!("{err:?}").contains(want), "{input} → {err:?}");
            let out = BrowserSteps.call(input.clone(), steps_ctx(b.clone())).await;
            assert!(matches!(out, ToolOutcome::Failed { .. }), "{input} → {out:?}");
        }
        assert!(b.calls.lock().expect("calls").is_empty(), "一步都不该做");
    }

    /// 用户在两步之间按了停，后面的不做。
    #[tokio::test]
    async fn 多步动作取消后不再继续() {
        let b = Arc::new(ok_browser());
        let ctx = steps_ctx(b.clone());
        ctx.cancel.cancel();
        let input = serde_json::json!({ "steps": [
            { "action": "click", "ref": 1 },
            { "action": "click", "ref": 2 },
        ]});
        let out = BrowserSteps.call(input, ctx).await;
        let ToolOutcome::Failed { error_for_model, .. } = out else {
            panic!("应当失败：{out:?}");
        };
        assert!(error_for_model.contains("已取消，第 1–2 步没有执行"), "{error_for_model}");
        assert!(b.calls.lock().expect("calls").is_empty());
    }

    /// 例行确认和点击同一档，"总是允许"连同点击、输入一起记住；只滚动、等待不问。
    #[test]
    fn 多步动作的例行确认() {
        let ctx = PermissionContext::default();
        let acts = serde_json::json!({ "steps": [
            { "action": "click", "ref": 1 },
            { "action": "key", "key": "Enter" },
        ]});
        let PermissionResult::Ask {
            reason,
            suggestions,
            ..
        } = BrowserSteps.check_permissions(&acts, &ctx)
        else {
            panic!("要问");
        };
        assert!(reason.yields_to_bypass(), "例行确认，「自动」可以答：{reason:?}");
        for tool in INTERACT_TOOLS {
            assert!(
                suggestions.iter().any(
                    |s| matches!(s, PermissionUpdate::AddRule { tool: t, .. } if t == tool)
                ),
                "总是允许要覆盖 {tool}：{suggestions:?}"
            );
        }

        let look = serde_json::json!({ "steps": [
            { "action": "scroll", "delta_y": 700 },
            { "action": "wait", "network_idle": true },
        ]});
        assert!(BrowserSteps.check_permissions(&look, &ctx).is_allow());

        let plan = PermissionContext {
            planning: true,
            ..PermissionContext::default()
        };
        assert!(matches!(
            BrowserSteps.check_permissions(&acts, &plan),
            PermissionResult::Passthrough
        ));
    }

    /// 用户给单步工具写的规则在多步动作里一样生效，换个工具一次交五步绕不过去。
    #[test]
    fn 多步动作遵守单步工具的规则() {
        let input = serde_json::json!({ "steps": [
            { "action": "click", "ref": 1 },
            { "action": "type", "ref": 2, "text": "x" },
        ]});
        let with = |rules| PermissionContext {
            rules,
            ..PermissionContext::default()
        };

        let r = BrowserSteps.check_permissions(
            &input,
            &with(vec![tool_rule(BROWSER_TYPE, RuleDecision::Deny)]),
        );
        assert!(matches!(r, PermissionResult::Deny { .. }), "{r:?}");

        let r = BrowserSteps.check_permissions(
            &input,
            &with(vec![tool_rule(BROWSER_CLICK, RuleDecision::Ask)]),
        );
        let PermissionResult::Ask { reason, .. } = r else {
            panic!("要问：{r:?}");
        };
        assert!(!reason.yields_to_bypass(), "用户写的 ask 规则「自动」压不过：{reason:?}");

        // 只放行了点击，输入还没放行：照常问。
        let r = BrowserSteps.check_permissions(
            &input,
            &with(vec![tool_rule(BROWSER_CLICK, RuleDecision::Allow)]),
        );
        assert!(matches!(r, PermissionResult::Ask { .. }), "{r:?}");

        // 每一步都放行了：和挨个调单步工具一样，不问。
        let r = BrowserSteps.check_permissions(
            &input,
            &with(vec![
                tool_rule(BROWSER_CLICK, RuleDecision::Allow),
                tool_rule(BROWSER_TYPE, RuleDecision::Allow),
            ]),
        );
        assert!(r.is_allow(), "{r:?}");

        // 只滚动的批次也逃不过禁止滚动的规则。
        let scroll = serde_json::json!({ "steps": [{ "action": "scroll", "delta_y": 100 }] });
        let r = BrowserSteps.check_permissions(
            &scroll,
            &with(vec![tool_rule(BROWSER_SCROLL, RuleDecision::Deny)]),
        );
        assert!(matches!(r, PermissionResult::Deny { .. }), "{r:?}");
    }

    /// 某一步要填保险箱里的值：和 BrowserType 一样每次都问，「自动」和已有的放行规则都压不过。
    #[test]
    fn 多步动作填入环境变量每次都问() {
        let ctx = PermissionContext {
            rules: vec![
                tool_rule(BROWSER_CLICK, RuleDecision::Allow),
                tool_rule(BROWSER_TYPE, RuleDecision::Allow),
            ],
            ..PermissionContext::default()
        };
        let input = serde_json::json!({ "steps": [
            { "action": "type", "ref": 2, "text": "${env:SITE_PASS}" },
            { "action": "click", "ref": 3 },
        ]});
        let PermissionResult::Ask { reason, .. } = BrowserSteps.check_permissions(&input, &ctx)
        else {
            panic!("要问");
        };
        assert!(
            matches!(reason, DecisionReason::SafetyCheck { .. }),
            "{reason:?}"
        );
    }

    /// 打开页面时可以顺带拿回页面结构，省掉紧跟着的那一次快照；不要就不给。
    #[tokio::test]
    async fn 导航可以顺带回看页面结构() {
        let b = Arc::new(FakeBrowser {
            navigate_ok: true,
            snapshot_text: Some("[1] button \"Login\"".into()),
            ..ok_browser()
        });
        let text_of = |out: ToolOutcome| match out {
            ToolOutcome::Ok {
                model_content: ToolResultContent::Text { text },
                ..
            } => text,
            other => panic!("应当成功：{other:?}"),
        };

        let plain = text_of(
            BrowserNavigate
                .call(
                    serde_json::json!({ "url": "https://x.test", "show": false }),
                    steps_ctx(b.clone()),
                )
                .await,
        );
        assert!(plain.contains("已打开 https://x.test/"), "{plain}");
        assert!(!plain.contains("当前页面结构"), "没要就不回看：{plain}");

        let seen = text_of(
            BrowserNavigate
                .call(
                    serde_json::json!({
                        "url": "https://x.test",
                        "show": false,
                        "then_wait": { "text": "Login" },
                        "observe": "snapshot",
                    }),
                    steps_ctx(b.clone()),
                )
                .await,
        );
        assert!(seen.contains("已打开 https://x.test/"), "{seen}");
        assert!(seen.contains("当前页面结构"), "{seen}");
        assert!(seen.contains("button \"Login\""), "{seen}");
        assert!(
            b.calls
                .lock()
                .expect("calls")
                .iter()
                .any(|c| c.starts_with("wait Text(\"Login\")")),
            "then_wait 要照做"
        );
    }
}
