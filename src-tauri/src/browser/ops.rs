//! 浏览器的高层操作。工具层调这里，不直接拼 CDP。
//!
//! 每个函数就是一两条 CDP 命令加一点结果整形。放在这一层而不是工具里，
//! 是因为"用哪个 CDP 方法、参数怎么填"属于浏览器知识，而工具层该只关心
//! "给模型什么"。
//!
//! # 给模型的东西要克制
//!
//! 页面的原始 DOM 动辄几十万字符，截图动辄几 MB。直接塞给模型的结果是
//! 一次调用吃掉整个上下文，后面几轮全靠压缩苟活。所以这里的每个函数都
//! 自带上限，而且宁可截断也不放行。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use reqwest::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH, CONTENT_LOCATION,
    CONTENT_TYPE, COOKIE, HOST, HeaderMap, HeaderName, HeaderValue, LOCATION, PROXY_AUTHORIZATION,
    TRANSFER_ENCODING, USER_AGENT,
};
use riot_protocol::browser::{
    Command, CookieOp, ReplayOptions, ReplayVia, SNAPSHOT_NAME_CHARS, SNAPSHOT_PAGE_LINES,
    redirect_blocked_note,
};
use serde_json::{Value, json};

use super::{BrowserError, Tab};

// 快照分页（[`SNAPSHOT_PAGE_LINES`]）:一个中等复杂的页面过滤后也能有上千
// 行，全给模型是几万 token，所以默认给第一页，模型要后面的再翻。
//
// `[约束]` 按**过滤后的行**计数，不按原始节点。原始 a11y 树里大半是
// generic / StaticText 这类会被滤掉的节点，按它计数的话，页面后半截的
// 按钮和链接还没轮到就被截掉了，而且没有任何办法看到。

/// 快照的一行：编号（能定位的元素才有）和这一行的文本。
pub type SnapLine = (Option<u32>, String);

/// console 一次最多回多少条。
const MAX_CONSOLE: usize = 100;

/// 导航并等页面加载完。
///
/// `[约束]` 必须等页面真的就绪，不能发完 `Page.navigate` 就返回。
///
/// 不等的后果有两层:立刻截图会拍到白屏，而模型会认真地分析那张白屏；
/// 跨文档导航期间 DevTools agent 会短暂脱离，紧接着发的 CDP 命令会以
/// `Not attached to an active page` 失败 —— 那个报错完全不像"页面还没好"。
///
/// 用轮询 `document.readyState` 而不是订阅 `Page.loadEventFired`:事件走的是
/// 另一条通道（不带 id 的 CDP 事件），在这一层拿不到；而轮询只需要现成的
/// 请求/响应，代价是最多多等一个间隔。
pub async fn navigate(tab: Tab<'_>, url: &str) -> Result<(), BrowserError> {
    tab.cdp("Page.enable", json!({})).await?;
    tab.cdp("Page.navigate", json!({ "url": url })).await?;
    wait_until_ready(tab).await
}

/// 页面加载的等待上限。超过就照常返回 —— 有些页面（长轮询、埋点）
/// 永远到不了 complete，为此把整个调用挂死不值得。
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_EVERY: Duration = Duration::from_millis(120);

async fn wait_until_ready(tab: Tab<'_>) -> Result<(), BrowserError> {
    let deadline = tokio::time::Instant::now() + LOAD_TIMEOUT;
    loop {
        // 导航切换文档的瞬间这条会失败（agent 正在换）。那不是错误，
        // 是"还没好"，继续等。
        if let Ok(r) = tab
            .cdp(
                "Runtime.evaluate",
                json!({ "expression": "document.readyState", "returnByValue": true }),
            )
            .await
            && r["result"]["value"].as_str() == Some("complete")
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            // 不当失败。页面可能只是有个长连接，内容早就渲染好了。
            tracing::debug!("页面 {LOAD_TIMEOUT:?} 内没到 complete，按已就绪继续");
            return Ok(());
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// 整页截图的高度上限（CSS 像素）。
///
/// 整页截图靠把离屏表面临时拉到整页高实现（见 [`screenshot`]），高度不设限
/// 的话，一个无限滚动的页面能把渲染进程的显存吃穿。8000 已经是十几屏 ——
/// 比这更长的页面该用 BrowserSnapshot 找目标，而不是靠一张巨图。
const MAX_SHOT_HEIGHT: f64 = 8000.0;

/// 给模型的整页截图，返回 JPEG 的 base64。
///
/// `[取舍]` 拍完整页面而不是只拍视口。模型看视口截图会漏掉折叠下方的
/// 内容，然后自信地说"页面上没有那个按钮"。
///
/// `[约束]` 长页面不能靠 `captureBeyondViewport`，也不能靠 `Emulation`
/// 仿真视口。离屏渲染（OSR）下前者不为视口外的区域真正排版，拿当前视口
/// 的帧重复平铺去填 —— 用户拿到的截图是同一屏内容摞了十几遍（真实发生
/// 过）；后者只改布局视口（`innerHeight` 会变），合成器的表面不跟着走，
/// 出的图同样是坏的。三种做法都被"探针"实测过，唯一出对图的是把**离屏
/// 表面本身**临时拉到整页高（走面板同款的 Resize 命令），截完立刻复原。
/// 代价一:拉高期间面板会闪过几帧被缩小的画面。代价二:`100vh` 定高的
/// 段落会跟着视口变高（这是"视口变大"的正确语义），比例失真好过内容重复。
///
/// `[约束]` 出图恒按 CSS 像素:短页面用 `clip.scale = 1/密度` 抵消面板的
/// Retina 渲染，长页面把表面按 `scale: 1` 拉。跟着面板密度走的话，同一个
/// 页面的截图大小差四倍，而工具那边有体积上限 —— "能不能截图"就变成了
/// 取决于用户把窗口拖到了哪块屏幕上（实测 518 KB 对 1283 KB，肉眼看不出
/// 差别）。
///
/// `[取舍]` JPEG 而不是 PNG。整页 PNG 动辄两三 MB，一张图就撞上限、
/// 或者吃掉小半个上下文窗口。q80 在 1× 下文字仍然清楚，而模型要判断的是
/// 布局、间距、颜色有没有错位，不是发丝级的锐度。
///
/// `deterministic` 为真时，截图前把视觉动态量冻住（见 [`freeze_visuals`]），
/// 截完复原 —— 让两次截图能做像素 diff。默认按原样拍当前一刻。
pub async fn screenshot(
    tab: Tab<'_>,
    deterministic: bool,
    full_page: bool,
    png: bool,
) -> Result<String, BrowserError> {
    if !deterministic {
        return screenshot_inner(tab, full_page, png).await;
    }
    // `[约束]` 冻结样式注在页面 DOM 里，截完**必须**移除 —— 不移除的话，
    // 用户面板里的页面从此没有动画、光标不闪，而且没有任何线索指向截图。
    // 长页面路径中途会 Resize 渲染表面，但那不重载文档，注入的样式照旧生效。
    freeze_visuals(tab).await;
    let shot = screenshot_inner(tab, full_page, png).await;
    unfreeze_visuals(tab).await;
    shot
}

/// 冻结页面里会让每帧都不同的东西:CSS 动画/过渡按 0 时长收尾、光标透明、
/// 平滑滚动关掉，再把正在跑的 Web Animations 暂停。
///
/// 全程 best-effort:冻结失败最多是图里留了个转圈，不该让截图本身失败。
/// 只暂停"此刻在跑"的动画并记在 `window.__riotFrozen__` 上，复原时只恢复
/// 这一批 —— 否则会把页面本来就暂停着的动画错误地放出来。
async fn freeze_visuals(tab: Tab<'_>) {
    const JS: &str = r#"(() => {
        let s = document.getElementById('__riot_freeze__');
        if (!s) {
            s = document.createElement('style');
            s.id = '__riot_freeze__';
            s.textContent = '*,*::before,*::after{animation-duration:0s !important;animation-delay:0s !important;animation-iteration-count:1 !important;transition-duration:0s !important;transition-delay:0s !important;caret-color:transparent !important;scroll-behavior:auto !important;}';
            (document.head || document.documentElement).appendChild(s);
        }
        window.__riotFrozen__ = [];
        try {
            for (const a of document.getAnimations()) {
                if (a.playState === 'running') { try { a.pause(); window.__riotFrozen__.push(a); } catch (e) {} }
            }
        } catch (e) {}
        return true;
    })()"#;
    let _ = tab
        .cdp("Runtime.evaluate", json!({ "expression": JS }))
        .await;
    // 给样式生效、动画停稳一点时间再拍。
    tokio::time::sleep(Duration::from_millis(120)).await;
}

/// 撤销 [`freeze_visuals`]:移掉注入的样式，把我们暂停过的动画放回去。
async fn unfreeze_visuals(tab: Tab<'_>) {
    const JS: &str = r#"(() => {
        const s = document.getElementById('__riot_freeze__');
        if (s) s.remove();
        try { (window.__riotFrozen__ || []).forEach(a => { try { a.play(); } catch (e) {} }); } catch (e) {}
        window.__riotFrozen__ = [];
        return true;
    })()"#;
    let _ = tab
        .cdp("Runtime.evaluate", json!({ "expression": JS }))
        .await;
}

fn shot_params(png: bool, jpeg_quality: u8) -> Value {
    if png {
        json!({ "format": "png" })
    } else {
        json!({ "format": "jpeg", "quality": jpeg_quality })
    }
}

/// 不动渲染表面拍一张（面板一帧都不闪），按 **1×** 出图：图的像素尺寸等于
/// CSS 尺寸，和屏幕密度无关。`height` 给了就只要这个 CSS 高度以内的部分
/// （一屏装得下的短页面，免得下面拖一截空白）。
///
/// `[约束]` 按原生像素拍、拍完在这边缩，不能用 `clip.scale` 让 Chromium 直接
/// 出 1×。`clip.scale` 会让它临时换一个比例重画渲染表面，而推流共用这个表面：
/// 面板会收到一张画面完全不同的帧，用户看到的就是"截图时闪一下"
/// （回归用例 `截图时面板画面不闪`，实测那一帧和正常画面平均差 104/255）。
///
/// 为什么要 1×：2× 屏上原生出图是 1× 的 2.5 倍大（512KB 对 202KB），而截图
/// 主要是给模型看的，多出的像素只是白占体积和上下文。存文件时（`save_to` /
/// 截帧）也更可预期：按 1920×1080 的视口渲染，拿到的就是 1920×1080。
async fn shot_at_1x(tab: Tab<'_>, png: bool, height: Option<f64>) -> Result<String, BrowserError> {
    let vp = viewport(tab).await.ok();
    let r = tab.cdp("Page.captureScreenshot", shot_params(png, 92)).await?;
    let data = r["data"].as_str().unwrap_or_default().to_owned();
    let Some(vp) = vp else {
        return Ok(data);
    };
    if vp.scale <= 1.0 && height.is_none() {
        return Ok(data);
    }
    let css_h = height.unwrap_or(f64::from(vp.height));
    // 解码、缩放、重新编码是 CPU 活（2× 的视口几十毫秒），别占着 async 线程。
    // 失败就交原图：有图比没图好。
    let shrunk = tokio::task::spawn_blocking({
        let data = data.clone();
        move || to_1x(&data, png, vp.width, css_h)
    })
    .await
    .ok()
    .flatten();
    Ok(shrunk.unwrap_or(data))
}

/// 把一张原生像素的截图（base64）裁到 `css_h` 的 CSS 高度、缩到 `css_w` 宽的
/// 1×，按原格式重新编码。密度从图宽和 CSS 宽之比推出来。
fn to_1x(b64: &str, png: bool, css_w: i32, css_h: f64) -> Option<String> {
    use base64::Engine as _;
    use image::{ImageFormat, imageops::FilterType};

    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let css_w = u32::try_from(css_w).ok().filter(|&w| w > 0)?;
    let scale = f64::from(img.width()) / f64::from(css_w);
    let px_h = ((css_h * scale).round() as u32).clamp(1, img.height());
    let out_h = ((f64::from(px_h) / scale).round() as u32).max(1);
    let img = img.crop_imm(0, 0, img.width(), px_h);
    // CatmullRom：文字边缘比 Triangle 利，比 Lanczos3 快，2× → 1× 看不出差别。
    let img = if (img.width(), img.height()) == (css_w, out_h) {
        img
    } else {
        img.resize_exact(css_w, out_h, FilterType::CatmullRom)
    };
    let mut out = std::io::Cursor::new(Vec::new());
    if png {
        img.write_to(&mut out, ImageFormat::Png).ok()?;
    } else {
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92);
        img.to_rgb8().write_with_encoder(enc).ok()?;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(out.into_inner()))
}

async fn screenshot_inner(
    tab: Tab<'_>,
    full_page: bool,
    png: bool,
) -> Result<String, BrowserError> {
    // 默认只截当前视口：不动渲染表面（面板一帧都不闪），按 1× 出高质量 JPEG
    // （或无损 PNG），也不会因超长页面被二次压糊。
    if !full_page {
        return shot_at_1x(tab, png, None).await;
    }

    // 问不出页面尺寸就只拍视口。有图比没图好 —— 而且真到这一步说明页面
    // 本身有问题。
    let Some(content_h) = content_height(tab).await else {
        let r = tab
            .cdp("Page.captureScreenshot", shot_params(png, 92))
            .await?;
        return Ok(r["data"].as_str().unwrap_or_default().to_owned());
    };
    let vp = viewport(tab).await?;

    // 一屏装得下:不动渲染表面（面板一帧都不闪），只拍到内容高度。
    if content_h <= f64::from(vp.height) {
        return shot_at_1x(tab, png, Some(content_h)).await;
    }

    // 长页面:表面拉到整页高（按 1× 出图），拍完复原。
    let target_h = content_h.min(MAX_SHOT_HEIGHT).round() as i32;
    tab.browser.send(&Command::Resize {
        tab: tab.id,
        width: vp.width,
        height: target_h,
        scale: 1.0,
    })?;

    // 等布局跟上（innerHeight 到位），再给合成器一点提交时间。轮询而不是
    // 订阅帧事件 —— 这一层拿不到事件流，和 wait_until_ready 同一个处境。
    // 超时就按当前状态拍:有图比没图好。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(r) = tab
            .cdp(
                "Runtime.evaluate",
                json!({ "expression": "innerHeight", "returnByValue": true }),
            )
            .await
            && r["result"]["value"].as_i64() == Some(i64::from(target_h))
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;

    let shot = tab
        .cdp("Page.captureScreenshot", shot_params(png, 85))
        .await;

    // 无论截没截成，表面必须复原 —— 不复原的话面板从此显示一个被拉长的
    // 页面，滚动和点击的坐标全对不上。期间用户若刚好拖了面板，下一次拖动
    // 会再同步一次尺寸，不会永久错位。
    let _ = tab.browser.send(&Command::Resize {
        tab: tab.id,
        width: vp.width,
        height: vp.height,
        scale: vp.scale,
    });

    // 等布局回到原视口高度再返回，配合外层 paint_frozen 把拉高期间的残帧挡掉。
    let restore_deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    loop {
        if let Ok(r) = tab
            .cdp(
                "Runtime.evaluate",
                json!({ "expression": "innerHeight", "returnByValue": true }),
            )
            .await
            && r["result"]["value"].as_i64() == Some(i64::from(vp.height))
        {
            break;
        }
        if tokio::time::Instant::now() >= restore_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    Ok(shot?["data"].as_str().unwrap_or_default().to_owned())
}

/// 当前渲染表面的尺寸（CSS 像素）和密度。截完图要按它复原。
struct Viewport {
    width: i32,
    height: i32,
    scale: f32,
}

async fn viewport(tab: Tab<'_>) -> Result<Viewport, BrowserError> {
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": "[innerWidth, innerHeight, devicePixelRatio]", "returnByValue": true }),
        )
        .await?;
    let v = &r["result"]["value"];
    Ok(Viewport {
        width: v[0].as_f64().unwrap_or(1280.0).round() as i32,
        height: v[1].as_f64().unwrap_or(800.0).round() as i32,
        scale: v[2].as_f64().unwrap_or(1.0) as f32,
    })
}

/// 页面内容高度（CSS 像素）。
async fn content_height(tab: Tab<'_>) -> Option<f64> {
    let m = tab.cdp("Page.getLayoutMetrics", json!({})).await.ok()?;
    let h = m["cssContentSize"]["height"].as_f64()?;
    (h >= 1.0).then_some(h)
}

/// 一个元素在视口里的矩形，CSS 像素，左上角是原点。
///
/// `[约束]` 是**视口坐标**，不是文档坐标 —— 已经减掉了滚动偏移（见
/// [`element_rects`]）。点击注入（`Input.dispatchMouseEvent`）和面板叠框
/// 用的都是视口坐标，存文档坐标的话，一滚动全错位。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    /// 和 `vw×vh` 的视口有没有交集。整个落在视口外（上方/下方/两侧）
    /// 就是假 —— 那种元素叠框叠不上、直接点也点不中，得先滚进来。
    pub(crate) fn intersects_viewport(&self, vw: f64, vh: f64) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && self.x < vw
            && self.y < vh
            && self.x + self.w > 0.0
            && self.y + self.h > 0.0
    }
}

/// 快照里一个可指名的元素。
///
/// 编号 → 它的映射由快照产出、交互消费。`label` 跟快照里那一行长得一样
/// （`button "提交"`），交互的结果消息用它 —— 模型（和用户）看到的是
/// "点了什么"，而不是一个裸编号。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapRef {
    /// CDP 的 backendDOMNodeId。交互时拿它换坐标。
    pub backend_id: i64,
    /// 快照行的原文，如 `button "提交"`。
    pub label: String,
    /// 元素在视口里的位置，CSS 像素。`None` = 拿不到几何:虚拟节点、
    /// iframe 内的元素（几何只取主文档），或者 `display:none`。给模型叠
    /// 编号框、以及"要不要先滚动"都看它。
    pub rect: Option<Rect>,
}

/// 页面的可访问性快照。返回**整页**的行和「编号 → 元素」映射；给模型看
/// 哪一页由 [`snapshot_page`] 切。
///
/// 编号覆盖整页、和分页无关:翻到第 3 页看到的 `[812]` 照样能点。
///
/// `[取舍]` 用 a11y 树而不是 DOM。理由是**信噪比**:a11y 树给的是角色、
/// 名字、状态（button "提交"、textbox "邮箱" required），正好是模型要
/// 决策"点哪儿"需要的信息；而 DOM 里九成是 class 名和布局容器。同样的
/// token 预算下，a11y 树能表达的页面结构多一个数量级。
pub async fn snapshot(tab: Tab<'_>) -> Result<(Vec<SnapLine>, HashMap<u32, SnapRef>), BrowserError> {
    tab.cdp("Accessibility.enable", json!({})).await?;
    let r = tab.cdp("Accessibility.getFullAXTree", json!({})).await?;
    let nodes = r["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    // 几何是**增强**，不是快照的前提:拿不到就退化成"只有文本、没有位置"
    // 的老形态，而不是让整条快照失败。所以这里吞掉错误给空表。
    let rects = element_rects(tab).await.unwrap_or_default();
    Ok(render_nodes(nodes, &rects))
}

/// 主文档里每个元素的视口矩形，key 是 `backendNodeId`。
///
/// `[取舍]` 一次 `DOMSnapshot.captureSnapshot` 拿全，而不是对每个元素
/// `DOM.getBoxModel`。后者是几百次往返（一个中等页面就有几百个可交互
/// 元素），前者一次调用给整棵树的布局盒。
///
/// `[约束]` `bounds` 是**文档坐标、忽略滚动**（CDP 的定义，实测过），
/// 这里减掉 `scrollOffset` 换成视口坐标 —— 和点击注入、面板叠框同一个
/// 坐标系。不减的话，页面一滚动，框和元素就整体错位。
///
/// `[取舍]` 只取 `documents[0]`（主文档）。iframe 各有自己的滚动和相对
/// 父页的偏移，跨源的（Cloudflare、Stripe 那些）a11y 树本来也拿不到 ——
/// 它们的元素在这里没有几何，[`SnapRef::rect`] 是 `None`，叠不了框但也
/// 不会错位。
async fn element_rects(tab: Tab<'_>) -> Result<HashMap<i64, Rect>, BrowserError> {
    // `[约束]` bounds 是**物理像素**（CSS×dpr），要除以 dpr 换成 CSS 像素。
    // 实测:Retina 面板上一个 CSS 1069 宽的视口，根节点 bounds 宽 2138。
    // 不除的话，点击坐标和叠框在 Retina 上会整体偏到两倍远 —— 而在
    // 非 Retina（dpr=1）上一切正常，是最容易漏测的那类坑（Codex 的截图
    // 错位 bug 就是同一族的 CSS/DIP 混淆）。
    let dpr = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": "devicePixelRatio", "returnByValue": true }),
        )
        .await
        .ok()
        .and_then(|r| r["result"]["value"].as_f64())
        .filter(|d| *d > 0.0)
        .unwrap_or(1.0);
    // computedStyles 要空数组:样式表很大，而这里只要布局盒。
    let r = tab
        .cdp(
            "DOMSnapshot.captureSnapshot",
            json!({ "computedStyles": [] }),
        )
        .await?;
    let doc = &r["documents"][0];
    let sox = doc["scrollOffsetX"].as_f64().unwrap_or(0.0);
    let soy = doc["scrollOffsetY"].as_f64().unwrap_or(0.0);
    let backend = doc["nodes"]["backendNodeId"].as_array();
    let node_index = doc["layout"]["nodeIndex"].as_array();
    let bounds = doc["layout"]["bounds"].as_array();
    let (Some(backend), Some(node_index), Some(bounds)) = (backend, node_index, bounds) else {
        return Ok(HashMap::new());
    };

    let mut map = HashMap::with_capacity(node_index.len());
    for (i, ni) in node_index.iter().enumerate() {
        // layout 的第 i 项对应 nodes 里第 nodeIndex[i] 个节点。
        let Some(ni) = ni.as_u64().map(|v| v as usize) else {
            continue;
        };
        let Some(bid) = backend.get(ni).and_then(Value::as_i64) else {
            continue;
        };
        let b = &bounds[i];
        let (Some(x), Some(y), Some(w), Some(h)) =
            (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64())
        else {
            continue;
        };
        map.insert(
            bid,
            Rect {
                x: (x - sox) / dpr,
                y: (y - soy) / dpr,
                w: w / dpr,
                h: h / dpr,
            },
        );
    }
    Ok(map)
}

/// 把 a11y 节点整形成给模型的文本，顺手给每个能定位的元素发号。
///
/// 编号按**输出行**连续递增，不是按节点下标 —— 模型看到 `[7]` 就该能用 7，
/// 中间有洞的话它会试着点那些不存在的号。没有 `backendDOMNodeId` 的节点
/// （虚拟节点）不发号:发了也点不了，还占着一个"看起来能点"的位置。
///
/// `[约束]` 按树的深度优先顺序输出（`childIds`），不按 CDP 给的数组顺序。
/// 那个数组是一层一层排的：一个待办列表出来是十一行 listitem 挤在一起，
/// 后面才是一串 checkbox、一串文字 —— 哪个勾选框属于哪一项根本对不上，
/// 模型只好再跑一次脚本去查。没有 `nodeId` 的节点（老数据、测试）按原顺序
/// 排在后面。
///
/// `[约束]` 没有名字的节点用它里面的文字补上（`LabelText "买牛奶"`、
/// `strong "4"`）。文字归给**最近一个会输出的祖先**：那个祖先有名字就不
/// 再补（按钮的名字就是它的文字），这样不新增行、也不重复。只读文字，
/// 不读输入框的值：可编辑区域（输入框、富文本）里的文字整棵跳过 —— 那是
/// 用户填进去的内容，可能是用 `${env:…}` 填的密码，不能经快照回到模型。
fn render_nodes(nodes: &[Value], rects: &HashMap<i64, Rect>) -> (Vec<SnapLine>, HashMap<u32, SnapRef>) {
    let mut out = Vec::new();
    let mut refs = HashMap::new();
    let mut next: u32 = 1;

    for (node, text) in collect_text(nodes, &tree_order(nodes)) {
        let Some((line, label)) = node_line(node, &text) else {
            continue;
        };
        match node["backendDOMNodeId"].as_i64() {
            Some(backend_id) => {
                out.push((Some(next), format!("[{next}] {line}")));
                let rect = rects.get(&backend_id).copied();
                refs.insert(
                    next,
                    SnapRef {
                        backend_id,
                        label,
                        rect,
                    },
                );
                next += 1;
            }
            None => out.push((None, line)),
        }
    }
    (out, refs)
}

/// 节点的深度优先顺序（下标），每个节点带上它的父节点下标。
///
/// 先从根（没有 `parentId`，或父节点不在这批里）往下走；走不到的（没有
/// `nodeId` 的、父子链断开的）按原顺序补在后面。迭代而不是递归：真实页面
/// 的树可以很深。
fn tree_order(nodes: &[Value]) -> Vec<(usize, Option<usize>)> {
    let by_id: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| n["nodeId"].as_str().map(|id| (id, i)))
        .collect();
    let is_root = |n: &Value| {
        n["parentId"]
            .as_str()
            .is_none_or(|p| !by_id.contains_key(p))
    };
    let mut seen = vec![false; nodes.len()];
    let mut order = Vec::with_capacity(nodes.len());
    let walk = |start: usize, seen: &mut Vec<bool>, order: &mut Vec<(usize, Option<usize>)>| {
        let mut stack = vec![(start, None)];
        while let Some((i, parent)) = stack.pop() {
            if seen[i] {
                continue;
            }
            seen[i] = true;
            order.push((i, parent));
            let kids: Vec<usize> = nodes[i]["childIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|c| c.as_str().and_then(|c| by_id.get(c).copied()))
                        .collect()
                })
                .unwrap_or_default();
            // 倒着压栈，弹出来才是原顺序。
            for k in kids.into_iter().rev() {
                stack.push((k, Some(i)));
            }
        }
    };
    for (i, n) in nodes.iter().enumerate() {
        if !seen[i] && is_root(n) {
            walk(i, &mut seen, &mut order);
        }
    }
    for i in 0..nodes.len() {
        if !seen[i] {
            walk(i, &mut seen, &mut order);
        }
    }
    order
}

/// 按 [`tree_order`] 的顺序，把每段可见文字（StaticText）归给它最近一个
/// 会输出、且没有名字的祖先。返回输出顺序的 (节点, 补上的文字)。
fn collect_text<'a>(nodes: &'a [Value], order: &[(usize, Option<usize>)]) -> Vec<(&'a Value, String)> {
    // 每个节点：它的文字该归给谁（输出列表里的下标），以及是不是在可编辑区域里。
    let mut owner: Vec<Option<usize>> = vec![None; nodes.len()];
    let mut blocked = vec![false; nodes.len()];
    let mut out: Vec<(&Value, String)> = Vec::new();

    for &(i, parent) in order {
        let node = &nodes[i];
        let (mut own, mut block) = parent.map_or((None, false), |p| (owner[p], blocked[p]));
        if is_editable(node) {
            block = true;
            own = None;
        }
        let ignored = node["ignored"].as_bool().unwrap_or(false);
        let role = node["role"]["value"].as_str().unwrap_or_default();
        if role == "StaticText" {
            if !ignored
                && !block
                && let Some(o) = own
            {
                let t = node["name"]["value"].as_str().unwrap_or_default();
                let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
                if !t.is_empty() {
                    let slot = &mut out[o].1;
                    if !slot.is_empty() {
                        slot.push(' ');
                    }
                    slot.push_str(&t);
                }
            }
            // 它的子节点（InlineTextBox）只是同一段文字再切一遍。
            owner[i] = None;
            blocked[i] = true;
            continue;
        }
        if renders(node) {
            out.push((node, String::new()));
            let named = !node["name"]["value"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .is_empty();
            own = (!named && !block).then(|| out.len() - 1);
        }
        owner[i] = own;
        blocked[i] = block;
    }
    out
}

/// 这个节点会不会在快照里占一行。
fn renders(node: &Value) -> bool {
    if node["ignored"].as_bool().unwrap_or(false) {
        return false;
    }
    let role = node["role"]["value"].as_str().unwrap_or_default();
    // 纯结构性的容器对"点哪儿"没有帮助，滤掉能省下大量篇幅。
    !matches!(
        role,
        "" | "none" | "generic" | "InlineTextBox" | "StaticText"
    )
}

/// 可编辑区域：输入框和富文本。它里面的文字是用户填的内容，不进快照。
fn is_editable(node: &Value) -> bool {
    let role = node["role"]["value"].as_str().unwrap_or_default();
    matches!(role, "textbox" | "searchbox" | "combobox" | "spinbutton")
        // editable 是 "plaintext" / "richtext"（contenteditable 一类）。
        || prop(node, "editable")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty() && v != "false")
}

/// a11y 节点上某个属性的值（`properties[].value.value`）。
fn prop<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    node["properties"]
        .as_array()?
        .iter()
        .find(|p| p["name"].as_str() == Some(name))
        .map(|p| &p["value"]["value"])
}

/// 布尔或三态属性：`true` / `false` / `"true"` / `"false"` / `"mixed"`。
fn tri(v: &Value) -> Option<&'static str> {
    match (v.as_bool(), v.as_str()) {
        (Some(true), _) | (_, Some("true")) => Some("true"),
        (Some(false), _) | (_, Some("false")) => Some("false"),
        (_, Some("mixed")) => Some("mixed"),
        _ => None,
    }
}

/// 快照一行末尾的状态：勾没勾、选没选、展没展开、能不能用。
///
/// 只写对"下一步怎么做、刚才那步成没成"有用的几项。输入框的值不写 ——
/// 理由同 [`render_nodes`] 里的文字。
fn node_states(node: &Value) -> Vec<&'static str> {
    let mut s = Vec::new();
    let get = |name: &str| prop(node, name).and_then(tri);
    match get("checked") {
        Some("true") => s.push("checked"),
        Some("false") => s.push("unchecked"),
        Some("mixed") => s.push("mixed"),
        _ => {}
    }
    match get("pressed") {
        Some("true") => s.push("pressed"),
        Some("false") => s.push("not pressed"),
        Some("mixed") => s.push("mixed"),
        _ => {}
    }
    if get("selected") == Some("true") {
        s.push("selected");
    }
    match get("expanded") {
        Some("true") => s.push("expanded"),
        Some("false") => s.push("collapsed"),
        _ => {}
    }
    if get("disabled") == Some("true") {
        s.push("disabled");
    }
    if get("required") == Some("true") {
        s.push("required");
    }
    // invalid 是 "false" / "true" / "grammar" / "spelling"。
    if prop(node, "invalid")
        .and_then(Value::as_str)
        .is_some_and(|v| v != "false")
    {
        s.push("invalid");
    }
    if get("focused") == Some("true") {
        s.push("focused");
    }
    s
}

/// 一个 a11y 节点的单行描述（不补文字）。忽略没有信息量的节点。
#[cfg(test)]
fn describe_node(node: &Value) -> Option<String> {
    node_line(node, "").map(|(line, _)| line)
}

/// 一个节点的快照行和它的标签。没有名字时用 `text`（它里面的文字）补。
///
/// 标签（`button "提交"`）不带状态：它进的是"已点击 …"这类结果消息，那时
/// 快照里的状态已经过时了（点之前是 unchecked，点完写着 unchecked 只会误导）。
fn node_line(node: &Value, text: &str) -> Option<(String, String)> {
    if !renders(node) {
        return None;
    }
    let role = node["role"]["value"].as_str().unwrap_or_default();
    let own = node["name"]["value"].as_str().unwrap_or_default().trim();
    let name = if own.is_empty() { text.trim() } else { own };
    let label = if name.is_empty() {
        role.to_owned()
    } else {
        // 名字可能很长（比如一整段说明文字），截断 —— 但必须标出来，不然模型
        // 会把半句话当成完整的标题 / 报错信息。
        let total = name.chars().count();
        if total > SNAPSHOT_NAME_CHARS {
            let cut: String = name.chars().take(SNAPSHOT_NAME_CHARS).collect();
            format!("{role} \"{cut}…\"（名字共 {total} 字，已截断）")
        } else {
            format!("{role} \"{name}\"")
        }
    };
    let states = node_states(node);
    let line = if states.is_empty() {
        label.clone()
    } else {
        format!("{label} ({})", states.join(", "))
    };
    Some((line, label))
}

/// 从整页快照里切出第 `page` 页（从 1 起，`None` / 0 当第 1 页）给模型看。
///
/// 不止一页时结尾注明总行数、这是第几页、下一页怎么要 —— 没有这句，
/// 模型会把第一页当成整个页面。
pub fn snapshot_page(lines: &[SnapLine], page: Option<u32>) -> String {
    let total = lines.len();
    let pages = total.div_ceil(SNAPSHOT_PAGE_LINES).max(1);
    let p = page.unwrap_or(1).max(1) as usize;
    if p > pages {
        return format!("（快照只有 {pages} 页（共 {total} 行），没有第 {p} 页。）");
    }
    let start = (p - 1) * SNAPSHOT_PAGE_LINES;
    let end = (start + SNAPSHOT_PAGE_LINES).min(total);
    let mut out = String::new();
    for (_, line) in &lines[start..end] {
        out.push_str(line);
        out.push('\n');
    }
    if pages > 1 {
        let next = if p < pages {
            format!("后面还有，传 page={} 看下一页。", p + 1)
        } else {
            "这是最后一页。".to_owned()
        };
        out.push_str(&format!(
            "\n（共 {total} 行，这是第 {p}/{pages} 页，第 {}–{end} 行。{next}）\n",
            start + 1
        ));
    }
    out
}

/// 第 1 页里出现的最大编号。`None` = 第 1 页一个编号都没有。
pub fn first_page_max_ref(lines: &[SnapLine]) -> Option<u32> {
    lines
        .iter()
        .take(SNAPSHOT_PAGE_LINES)
        .filter_map(|(n, _)| *n)
        .max()
}

// ── Set-of-Marks:给可交互元素叠编号框 ──────────────────

/// 只给这些"叶子控件"叠框。
///
/// main / navigation / region 这类容器也有 a11y 角色，但框住的是一整块
/// 区域 —— 对"点哪个"没帮助，叠上去只会糊满画面、还和真正的控件框重叠。
const MARKABLE_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "option",
    "spinbutton",
    "listbox",
    "disclosuretriangle",
];

/// 这个快照标签是不是可叠框的可交互控件。
///
/// label 形如 `button "提交"` 或 `button`，取空格/引号前的首词当角色。
pub fn is_markable(label: &str) -> bool {
    let role = label.split([' ', '"']).next().unwrap_or("");
    MARKABLE_ROLES.contains(&role)
}

/// 注入 overlay 的脚本。`__MARKS__` 换成 `[[n,x,y,w,h],...]`。
///
/// `[约束]` 不用 format! 拼:这段 JS 里全是 `{}`，会和 format! 的占位打架。
/// 字面量 + 替换一个哨兵，井水不犯河水。
///
/// overlay 是一个 position:fixed 容器:z-index 顶到天、pointer-events 关掉
/// （不挡后续点击）、aria-hidden（不进 a11y 树）。截完由 [`REMOVE_MARKS`]
/// 撤掉，不留痕。
const INJECT_MARKS: &str = r#"(() => {
  const marks = __MARKS__;
  const ID = '__riot_marks__';
  document.getElementById(ID)?.remove();
  const box = document.createElement('div');
  box.id = ID; box.setAttribute('aria-hidden', 'true');
  box.style.cssText = 'position:fixed;left:0;top:0;width:0;height:0;z-index:2147483647;pointer-events:none';
  for (const [n, x, y, w, h] of marks) {
    const b = document.createElement('div');
    b.style.cssText = `position:fixed;left:${x}px;top:${y}px;width:${w}px;height:${h}px;border:2px solid #ff2d55;box-sizing:border-box;pointer-events:none`;
    const t = document.createElement('div');
    t.textContent = n;
    t.style.cssText = `position:fixed;left:${x}px;top:${Math.max(0, y - 15)}px;background:#ff2d55;color:#fff;font:bold 11px/14px monospace;padding:0 3px;pointer-events:none;white-space:nowrap`;
    box.appendChild(b); box.appendChild(t);
  }
  document.body.appendChild(box);
})()"#;

/// 撤掉 [`INJECT_MARKS`] 注入的 overlay。
const REMOVE_MARKS: &str = "document.getElementById('__riot_marks__')?.remove()";

/// 给一批元素叠编号框、截当前视口、再撤掉框。
///
/// `marks` 是 (编号, 视口矩形 CSS 像素)。截的是**视口**而不是整页 ——
/// Set-of-Marks 对应"现在看到的这屏"，编号框也只在视口内才有意义。
///
/// `[约束]` 无论截图成没成，overlay 都要撤掉。留一份红框在页面上，之后
/// 普通截图、甚至用户看面板都会看到它，而且它还会进后续的 DOM 快照。
pub async fn screenshot_marked(
    tab: Tab<'_>,
    marks: &[(u32, Rect)],
) -> Result<String, BrowserError> {
    let payload: Vec<(u32, f64, f64, f64, f64)> = marks
        .iter()
        .map(|(n, r)| (*n, r.x, r.y, r.w, r.h))
        .collect();
    let json = serde_json::to_string(&payload).unwrap_or_else(|_| "[]".to_owned());
    let inject = INJECT_MARKS.replace("__MARKS__", &json);

    tab.cdp("Runtime.evaluate", json!({ "expression": inject }))
        .await?;
    let shot = tab
        .cdp(
            "Page.captureScreenshot",
            json!({ "format": "jpeg", "quality": 90 }),
        )
        .await;
    let _ = tab
        .cdp("Runtime.evaluate", json!({ "expression": REMOVE_MARKS }))
        .await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    Ok(shot?["data"].as_str().unwrap_or_default().to_owned())
}

// ── 交互原语 ──────────────────────────────────────────
//
// 每个函数一两条 CDP。组合成"点击并报告结果"这种完整动作的是
// access.rs —— 它有编号映射和标签，消息在那边拼。
//
// `[约束]` 这里的输入事件都走**等响应**的 `cdp`，不走面板输入那条
// no_wait 路。面板要的是打字不卡手；这里要的是"做完之后马上查页面
// 反应" —— 不等响应的话，紧跟着的查询会跑在事件前面，看到的是
// 交互之前的页面。

/// 把一个元素换成可点击的视口坐标（CSS 像素）。
///
/// 元素可能在视口外 —— 先滚进来再取几何。顺序不能反:
/// `getContentQuads` 给的是视口坐标，滚动之后旧坐标就作废了。
///
/// `[取舍]` 收敛到 objectId 而不是 backendNodeId。三种定位方式（快照编号、
/// CSS 选择器、文本）本来落在不同 CDP 域上，统一成 objectId 之后，滚动和
/// 取几何都只有一条路 —— 见 [`resolve_backend`]/[`resolve_selector`]/
/// [`resolve_text`]，它们各自把入口方式换成同一种 objectId。
pub async fn locate(tab: Tab<'_>, object_id: &str) -> Result<(f64, f64), BrowserError> {
    // 已经在视口里就不动。每次点击都把目标滚到顶上的话，用户看着
    // 画面会觉得页面在乱跳。
    tab.cdp(
        "DOM.scrollIntoViewIfNeeded",
        json!({ "objectId": object_id }),
    )
    .await?;
    let r = tab
        .cdp("DOM.getContentQuads", json!({ "objectId": object_id }))
        .await?;

    // quad 是四个角的 [x1,y1,...,x4,y4]，中心取平均。取第一个 quad ——
    // 跨行的内联元素会有多个，第一个是首行，点哪个都算点中。
    let quad = r["quads"][0].as_array().cloned().unwrap_or_default();
    if quad.len() != 8 {
        return Err(BrowserError::Cdp {
            method: "DOM.getContentQuads".into(),
            message: "元素没有可见的几何区域（可能被隐藏或折叠）".into(),
        });
    }
    let nums: Vec<f64> = quad.iter().filter_map(Value::as_f64).collect();
    let x = (nums[0] + nums[2] + nums[4] + nums[6]) / 4.0;
    let y = (nums[1] + nums[3] + nums[5] + nums[7]) / 4.0;
    Ok((x, y))
}

/// 把快照编号背后的 backendNodeId 换成 objectId。
///
/// 快照走 a11y 树，给的是 backendNodeId；而交互统一用 objectId（见
/// [`locate`]）。`DOM.resolveNode` 是这两者之间的桥。
pub async fn resolve_backend(tab: Tab<'_>, backend_id: i64) -> Result<String, BrowserError> {
    let r = tab
        .cdp("DOM.resolveNode", json!({ "backendNodeId": backend_id }))
        .await?;
    object_id_of(&r).ok_or_else(|| BrowserError::Cdp {
        method: "DOM.resolveNode".into(),
        message: "元素已不在页面上".into(),
    })
}

/// 用 CSS 选择器找元素，返回它的 objectId。匹配不到是 `Ok(None)`——
/// 那不是错误，是"页面上没有这个东西"，调用方要据此给模型不同的话。
pub async fn resolve_selector(
    tab: Tab<'_>,
    selector: &str,
) -> Result<Option<String>, BrowserError> {
    // 选择器当 JS 字符串字面量嵌进去（JSON 编码防注入和引号问题）。
    // 非法选择器会让 querySelector 抛异常，try/catch 兜成 null —— 当成
    // "没匹配到"，而不是让整条 evaluate 失败。
    let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        "(() => {{ try {{ return document.querySelector({sel}); }} catch (e) {{ return null; }} }})()"
    );
    let r = tab
        .cdp("Runtime.evaluate", json!({ "expression": expr }))
        .await?;
    Ok(object_id_of(&r))
}

/// 按可见文本找最合适的可点击元素，返回它的 objectId。
///
/// "最合适" = 包含这段文字、且**没有子元素也包含它**（叶子最优先），
/// 可见的排在前。这样点"登录"命中的是那个按钮，不是包着它的整个 header。
pub async fn resolve_text(tab: Tab<'_>, text: &str) -> Result<Option<String>, BrowserError> {
    let needle = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        "(() => {{ \
            const t = {needle}; \
            const all = Array.from(document.querySelectorAll('*')); \
            const hit = all.filter(el => el.textContent && el.textContent.includes(t) \
                && !Array.from(el.children).some(c => c.textContent && c.textContent.includes(t))); \
            const vis = hit.filter(el => {{ const r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0; }}); \
            return vis[0] || hit[0] || null; \
        }})()"
    );
    let r = tab
        .cdp("Runtime.evaluate", json!({ "expression": expr }))
        .await?;
    Ok(object_id_of(&r))
}

/// 从 `Runtime.evaluate` / `DOM.resolveNode` 的结果里抠出 objectId。
///
/// 元素在则 `result.objectId`（resolveNode 是 `object.objectId`）；返回 null
/// 时没有 objectId —— 那正是"没匹配到"的信号。
fn object_id_of(r: &Value) -> Option<String> {
    r["result"]["objectId"]
        .as_str()
        .or_else(|| r["object"]["objectId"].as_str())
        .map(ToOwned::to_owned)
}

/// 轮询一个返回布尔的 JS 表达式，直到它为真或超时。返回是否等到了。
///
/// 自动化的等待都落到这里:等元素出现就是 `!!document.querySelector(..)`，
/// 等消失就取反。轮询而不是订阅 DOM 变更 —— 这一层拿不到事件流
/// （和 [`wait_until_ready`] 同一处境），而一个短间隔的 evaluate 很便宜。
pub async fn wait_predicate(
    tab: Tab<'_>,
    expr: &str,
    timeout_ms: u64,
) -> Result<bool, BrowserError> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        // 换文档的瞬间 evaluate 会失败（agent 正在换）——那不是"条件不成立"，
        // 是"这会儿问不到"，继续等。
        if let Ok(r) = tab
            .cdp(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
            )
            .await
            && r["result"]["value"].as_bool() == Some(true)
        {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 在视口坐标上合成一次完整的左键单击。
///
/// 先 move 再按 —— 不少页面靠 hover 态决定点击行为（下拉菜单、
/// 延迟加载的按钮），跳过 move 的点击在那些页面上会落空。
pub async fn click_at(tab: Tab<'_>, x: f64, y: f64) -> Result<(), BrowserError> {
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y }),
    )
    .await?;
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
    )
    .await?;
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
    )
    .await?;
    Ok(())
}

/// 把鼠标移到某个坐标（不按键）。触发 hover 态:下拉菜单、tooltip、
/// 悬停才出现的按钮都靠它。
pub async fn hover_at(tab: Tab<'_>, x: f64, y: f64) -> Result<(), BrowserError> {
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y }),
    )
    .await
    .map(|_| ())
}

/// 双击。clickCount=2 —— 少了它页面收到的是两次独立单击，`dblclick`
/// 事件不会触发（选词、展开这类默认行为就不发生）。
pub async fn double_click_at(tab: Tab<'_>, x: f64, y: f64) -> Result<(), BrowserError> {
    hover_at(tab, x, y).await?;
    for kind in ["mousePressed", "mouseReleased"] {
        tab.cdp(
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 2 }),
        )
        .await?;
    }
    Ok(())
}

/// 右键。用来触发上下文菜单（页面自定义的那种）。
pub async fn right_click_at(tab: Tab<'_>, x: f64, y: f64) -> Result<(), BrowserError> {
    hover_at(tab, x, y).await?;
    for kind in ["mousePressed", "mouseReleased"] {
        tab.cdp(
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "button": "right", "clickCount": 1 }),
        )
        .await?;
    }
    Ok(())
}

/// 从一个坐标拖到另一个坐标:按下、移动几步、松开。
///
/// 中间插几步 mouseMoved 而不是一步到位 —— 靠 HTML5 拖拽的组件（看板、
/// 排序列表）要有连续的移动事件才认，瞬移过去它们当没发生。
pub async fn drag_between(
    tab: Tab<'_>,
    from: (f64, f64),
    to: (f64, f64),
) -> Result<(), BrowserError> {
    let (x1, y1) = from;
    let (x2, y2) = to;
    hover_at(tab, x1, y1).await?;
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({ "type": "mousePressed", "x": x1, "y": y1, "button": "left", "clickCount": 1 }),
    )
    .await?;
    // 五步线性插值。步数不必多，够触发 dragover 序列即可。
    for i in 1..=5 {
        let t = f64::from(i) / 5.0;
        tab.cdp(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseMoved",
                "x": x1 + (x2 - x1) * t,
                "y": y1 + (y2 - y1) * t,
                "button": "left",
            }),
        )
        .await?;
    }
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseReleased", "x": x2, "y": y2, "button": "left", "clickCount": 1 }),
    )
    .await?;
    Ok(())
}

/// 给一个元素设值并派发 input/change 事件。
///
/// `<select>` 的选择、以及 React 那种"必须走事件才认"的受控输入都靠它。
/// 走 [`Runtime.callFunctionOn`] 直接作用在 objectId 上，不必先聚焦。
pub async fn set_value(tab: Tab<'_>, object_id: &str, value: &str) -> Result<(), BrowserError> {
    let func = "function(v){ \
        this.value = v; \
        this.dispatchEvent(new Event('input', { bubbles: true })); \
        this.dispatchEvent(new Event('change', { bubbles: true })); \
    }";
    tab.cdp(
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "functionDeclaration": func,
            "arguments": [{ "value": value }],
        }),
    )
    .await
    .map(|_| ())
}

/// 按一个组合键，如 `Control+a`、`Meta+c`、`Control+Shift+k`。
///
/// `[约束]` 修饰键要走 `modifiers` 位掩码，而不是逐个按下再按主键。
/// Chromium 的快捷键匹配看的是**主键事件上带的修饰位**:全选是"按下 a 时
/// Ctrl 正按着"，拆成四个独立事件它一个也匹配不上 —— 现象是组合键全部
/// 静默失效。位:Alt=1、Ctrl=2、Meta=4、Shift=8。
pub async fn key_chord(tab: Tab<'_>, chord: &str) -> Result<(), BrowserError> {
    let mut modifiers = 0;
    let mut key = "";
    for part in chord.split('+') {
        match part.trim() {
            "Alt" | "Option" => modifiers |= 1,
            "Control" | "Ctrl" => modifiers |= 2,
            "Meta" | "Cmd" | "Command" => modifiers |= 4,
            "Shift" => modifiers |= 8,
            k => key = k,
        }
    }
    if key.is_empty() {
        return Err(BrowserError::Cdp {
            method: "Input.dispatchKeyEvent".into(),
            message: format!("组合键 `{chord}` 里没有主键"),
        });
    }
    let vk = vk_for(key);
    let down = json!({
        "type": "keyDown", "key": key, "modifiers": modifiers,
        "windowsVirtualKeyCode": vk,
    });
    let up = json!({
        "type": "keyUp", "key": key, "modifiers": modifiers,
        "windowsVirtualKeyCode": vk,
    });
    tab.cdp("Input.dispatchKeyEvent", down).await?;
    tab.cdp("Input.dispatchKeyEvent", up).await?;
    Ok(())
}

/// 组合键里主键的 Windows 虚拟键码。
///
/// 命名键复用 [`key_code`]；单个字母/数字按 ASCII 大写（`a` → 65），这正是
/// Chromium 给字母键的 vk。给不出就 0 —— 那对纯修饰组合是对的。
fn vk_for(key: &str) -> u32 {
    let named = key_code(key);
    if named != 0 {
        return named;
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => u32::from(c.to_ascii_uppercase() as u8),
        _ => 0,
    }
}

/// 当前聚焦的元素能不能接受文本输入。
///
/// 往不可编辑的元素里 insertText 不报错、也不产生任何效果 —— 静默
/// 什么都没发生是最难排查的失败，所以在输入前把它变成一个明确的回答。
pub async fn focused_editable(tab: Tab<'_>) -> Result<bool, BrowserError> {
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({
                "expression": "(() => { \
                    const e = document.activeElement; \
                    if (!e) return false; \
                    if (e.isContentEditable) return true; \
                    return e.tagName === 'INPUT' || e.tagName === 'TEXTAREA'; \
                })()",
                "returnByValue": true,
            }),
        )
        .await?;
    Ok(r["result"]["value"].as_bool().unwrap_or(false))
}

/// 页面里当前选中的文本。没选就是空串。
///
/// 输入框里的选区要单独取：`getSelection()` 对 `<input>`/`<textarea>` 内部
/// 的选区在 Chromium 上能给出文本，但那是实现细节而非规范保证，按
/// `selectionStart/End` 切 `value` 更稳。跨域 iframe 里的选区拿不到 ——
/// 那是同源策略，不是 bug。
pub async fn selection_text(tab: Tab<'_>) -> Result<String, BrowserError> {
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({
                "expression": "(() => { \
                    const e = document.activeElement; \
                    if (e && (e.tagName === 'INPUT' || e.tagName === 'TEXTAREA') \
                        && typeof e.selectionStart === 'number' \
                        && e.selectionEnd > e.selectionStart) { \
                        return e.value.slice(e.selectionStart, e.selectionEnd); \
                    } \
                    const s = window.getSelection && window.getSelection(); \
                    return s ? String(s) : ''; \
                })()",
                "returnByValue": true,
            }),
        )
        .await?;
    Ok(r["result"]["value"].as_str().unwrap_or("").to_owned())
}

/// 全选聚焦元素里的内容。配合 insertText 实现"替换原值"——
/// insertText 走的是 IME 提交路径，会把选区整个换成新文本。
pub async fn select_all(tab: Tab<'_>) -> Result<(), BrowserError> {
    tab.cdp(
        "Runtime.evaluate",
        json!({ "expression": "document.execCommand('selectAll')" }),
    )
    .await
    .map(|_| ())
}

/// 往聚焦元素里插入文本。
///
/// 走 insertText 而不是逐字符 keyDown —— 中文、emoji 没有对应键码，
/// 逐字符发根本发不出来。和面板输入的 [`super::access::Input::Text`]
/// 是同一条 CDP，语义一致。
pub async fn insert_text(tab: Tab<'_>, text: &str) -> Result<(), BrowserError> {
    tab.cdp("Input.insertText", json!({ "text": text }))
        .await
        .map(|_| ())
}

/// 按一个功能键（keyDown + keyUp）。
pub async fn press(tab: Tab<'_>, key: &str) -> Result<(), BrowserError> {
    let code = key_code(key);
    let mut down = json!({ "type": "keyDown", "key": key, "windowsVirtualKeyCode": code });
    // `[约束]` 回车必须带 text。"提交表单 / 换行"这些默认行为挂在 char
    // 事件上，而 CDP 只在 keyDown 带 text 时才生成 char —— 只发键码的
    // 回车，页面收得到 keydown，表单却纹丝不动（实测）。别的功能键
    // （退格、方向键）的默认行为走 keydown，不需要。
    if key == "Enter" {
        down["text"] = json!("\r");
    }
    tab.cdp("Input.dispatchKeyEvent", down).await?;
    tab.cdp(
        "Input.dispatchKeyEvent",
        json!({ "type": "keyUp", "key": key, "windowsVirtualKeyCode": code }),
    )
    .await?;
    Ok(())
}

/// 功能键的 Windows 虚拟键码。
///
/// `[约束]` 这几个键必须带键码。只发 `key` 字符串的话，Chromium 收得到
/// 事件但不会执行默认行为 —— 回车不提交表单、退格不删字符。看起来像
/// "按了没反应"，而事件其实是送到了的。
///
/// 只列常用的。列表外的键当普通文本处理，那对单字符键是对的。
pub fn key_code(key: &str) -> u32 {
    match key {
        "Enter" => 13,
        "Backspace" => 8,
        "Tab" => 9,
        "Escape" => 27,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Delete" => 46,
        "Home" => 36,
        "End" => 35,
        "PageUp" => 33,
        "PageDown" => 34,
        _ => 0,
    }
}

/// 在视口中心合成一次滚轮，返回滚完后的（位置，可滚上限），CSS 像素。
///
/// 用滚轮而不是 `window.scrollBy`:滚轮落在中心点下方的元素上，页面里
/// 的内嵌滚动区（代码块、聊天列表）会正确接住它 —— JS 滚动只动最外层。
/// 位置回读等一小拍:滚轮经过合成器，落地不是同步的。
pub async fn scroll_by(tab: Tab<'_>, delta_y: f64) -> Result<(f64, f64), BrowserError> {
    let vp = viewport(tab).await?;
    tab.cdp(
        "Input.dispatchMouseEvent",
        json!({
            "type": "mouseWheel",
            "x": f64::from(vp.width) / 2.0,
            "y": f64::from(vp.height) / 2.0,
            "deltaX": 0.0,
            "deltaY": delta_y,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({
                "expression": "[scrollY, Math.max(0, document.documentElement.scrollHeight - innerHeight)]",
                "returnByValue": true,
            }),
        )
        .await?;
    let v = &r["result"]["value"];
    Ok((
        v[0].as_f64().unwrap_or_default(),
        v[1].as_f64().unwrap_or_default(),
    ))
}

/// 交互之后等页面稳一稳。
///
/// 点击可能触发导航。先给同步跳转（`location.href = ...`、表单提交）
/// 一小拍时间把 readyState 打回 loading；真在加载就按导航的等法等到
/// 加载完 —— 不等的话，紧接着的截图拍到的是半张白屏。
pub async fn settle(tab: Tab<'_>) {
    tokio::time::sleep(Duration::from_millis(150)).await;
    let ready = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": "document.readyState", "returnByValue": true }),
        )
        .await;
    match ready {
        Ok(r) if r["result"]["value"].as_str() == Some("complete") => {}
        // loading，或者 agent 正在换文档（evaluate 会失败）—— 按导航等。
        _ => {
            let _ = wait_until_ready(tab).await;
        }
    }
}

/// 当前地址。问不到（还没有文档、正在换文档）就是空串。
pub async fn url_of(tab: Tab<'_>) -> String {
    tab.cdp(
        "Runtime.evaluate",
        json!({ "expression": "location.href", "returnByValue": true }),
    )
    .await
    .ok()
    .and_then(|v| v["result"]["value"].as_str().map(ToOwned::to_owned))
    .unwrap_or_default()
}

/// 命中测试用的函数:给视口坐标，返回那儿元素的 CSS 选择器 + 一句描述。
///
/// `document.elementFromPoint` 收的是视口 CSS 坐标 —— 面板转发的输入坐标
/// 正是这个（相对视口左上角）。选择器优先用 `#id`，否则往上拼 `tag:nth-of-type`
/// 链（最多 5 层，够定位又不至于长得没法用）。
const PICK_FN: &str = r#"(px, py) => {
    const el = document.elementFromPoint(px, py);
    if (!el || el.nodeType !== 1) return null;
    const esc = (s) => (window.CSS && CSS.escape) ? CSS.escape(String(s)) : String(s);
    const parts = [];
    let e = el;
    while (e && e.nodeType === 1 && parts.length < 5) {
        if (e.id) { parts.unshift('#' + esc(e.id)); break; }
        let part = e.tagName.toLowerCase();
        const p = e.parentElement;
        if (p) {
            const same = Array.prototype.filter.call(p.children, c => c.tagName === e.tagName);
            if (same.length > 1) part += ':nth-of-type(' + (same.indexOf(e) + 1) + ')';
        }
        parts.unshift(part);
        e = e.parentElement;
    }
    const selector = parts.join(' > ');
    const tag = el.tagName.toLowerCase();
    const idPart = el.id ? ('#' + el.id) : '';
    let clsPart = '';
    if (typeof el.className === 'string' && el.className.trim()) clsPart = '.' + el.className.trim().split(/\s+/).join('.');
    const text = (el.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 60);
    const description = tag + idPart + clsPart + (text ? ' — "' + text + '"' : '');
    return { selector, description };
}"#;

/// 取件模式的悬停高亮:在页面里盖一个半透明蓝框到光标下的元素上（像
/// DevTools 的元素审查）。框走 `position:fixed` + `pointer-events:none`——
/// 不占布局、不参与命中测试（否则会把自己盖住的元素挡掉），随下一帧
/// screencast 一起画出来，前端不用做任何坐标换算。
///
/// 用一个常驻的 overlay div 反复挪位置，不是每次新建 —— 移动是高频操作。
const PICK_HOVER_FN: &str = r#"(px, py) => {
    let ov = document.getElementById('__riot_pick_ov__');
    if (!ov) {
        ov = document.createElement('div');
        ov.id = '__riot_pick_ov__';
        ov.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;box-sizing:border-box;background:rgba(90,141,214,0.25);border:1px solid rgba(90,141,214,0.9);border-radius:2px;';
        document.documentElement.appendChild(ov);
    }
    const el = document.elementFromPoint(px, py);
    if (!el || el.id === '__riot_pick_ov__') { ov.style.display = 'none'; return; }
    const r = el.getBoundingClientRect();
    ov.style.display = 'block';
    ov.style.left = r.left + 'px';
    ov.style.top = r.top + 'px';
    ov.style.width = r.width + 'px';
    ov.style.height = r.height + 'px';
}"#;

/// 把高亮框移到 (x,y) 下的元素上。best-effort。
pub async fn pick_hover(tab: Tab<'_>, x: f64, y: f64) {
    let expr = format!("({PICK_HOVER_FN})({x}, {y})");
    let _ = tab
        .cdp("Runtime.evaluate", json!({ "expression": expr }))
        .await;
}

/// 撤掉悬停高亮框。退出取件模式、鼠标离开画面、或点选完成时调。
pub async fn pick_clear(tab: Tab<'_>) {
    let _ = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": "document.getElementById('__riot_pick_ov__')?.remove()" }),
        )
        .await;
}

/// 命中测试:视口坐标 → (选择器, 描述)。点不到元素返回 `None`。
///
/// `[取舍]` 走 `elementFromPoint` 一次 evaluate，不走 `DOM.getNodeForLocation`
/// 配 resolveNode 那套:前者一条命令拿到元素并当场算好选择器，后者要两三次
/// 往返、还得把节点搬进 Runtime 才能读属性。命中测试是用户点一下就要有反馈
/// 的交互，越短越好。
///
/// `format!` 里 `{PICK_FN}` 是把常量的**值**填进去（值里的 `{}` 不会被再解析），
/// 只有 `{x}`/`{y}` 是真正的格式参数。
pub async fn pick_at(tab: Tab<'_>, x: f64, y: f64) -> Option<(String, String)> {
    let expr = format!("({PICK_FN})({x}, {y})");
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true }),
        )
        .await
        .ok()?;
    let v = &r["result"]["value"];
    if v.is_null() {
        return None;
    }
    let selector = v["selector"].as_str()?.to_owned();
    let description = v["description"].as_str().unwrap_or(&selector).to_owned();
    Some((selector, description))
}

/// 在即将操作的元素上闪一下红色高亮框，让盯着面板的用户看清模型接下来
/// 要动哪个元素（意图预览）。
///
/// `[取舍]` 直接 `callFunctionOn` 作用在这个 objectId 上，不靠选择器 ——
/// 对象就是马上要点的那个，不会框错。改的是内联 `outline`（不占布局、
/// 不引起重排），把原值存在 dataset 里、结束再还原。全程 best-effort:
/// 闪失败最多是少个提示，绝不能挡住真正的操作。
///
/// `[约束]` 只由 [`HostBrowser`] 在**面板有人看**时调用。没人看还闪，等于
/// 给 headless 自动化平白加一次 sleep —— 而那正是这个项目引以为傲的速度。
pub async fn flash_target(tab: Tab<'_>, object_id: &str) {
    const ADD: &str = "function(){\
        this.dataset.riotFlashOutline = this.style.outline || '';\
        this.dataset.riotFlashOffset = this.style.outlineOffset || '';\
        this.style.outline = '3px solid #ff3b30';\
        this.style.outlineOffset = '2px';\
    }";
    if tab
        .cdp(
            "Runtime.callFunctionOn",
            json!({ "objectId": object_id, "functionDeclaration": ADD }),
        )
        .await
        .is_err()
    {
        return; // 加不上就别等、也别费第二次调用去移除。
    }
    // 让高亮停留一瞬，肉眼能看见"要点这里"。这点延迟只在面板开着时付。
    tokio::time::sleep(Duration::from_millis(140)).await;
    const REMOVE: &str = "function(){\
        this.style.outline = this.dataset.riotFlashOutline || '';\
        this.style.outlineOffset = this.dataset.riotFlashOffset || '';\
        delete this.dataset.riotFlashOutline;\
        delete this.dataset.riotFlashOffset;\
    }";
    let _ = tab
        .cdp(
            "Runtime.callFunctionOn",
            json!({ "objectId": object_id, "functionDeclaration": REMOVE }),
        )
        .await;
}

/// 读一个元素对应的源码位置（文件:行）和组件名。作用在 objectId 上。
///
/// `[取舍]` 依赖开发构建里保留的调试信息，多框架各试一遍:
/// - React:DOM 节点上的 `__reactFiber$*`，沿 fiber 往上找带 `_debugSource`
///   的那层（`@babel/plugin-transform-react-jsx-source` 在 dev 下自动注入）；
///   找不到 source 就退而给组件名。
/// - Vue 3:`__vueParentComponent.type.__file`；Vue 2:`__vue__.$options.__file`。
///
/// 生产构建把这些都抹了 —— 那时返回 null，上层照实说"这个构建没有源码信息"，
/// 不猜。返回的是一个只含基本类型的小对象，`returnByValue` 安全（不会把整个
/// fiber 拖回来）。
const SOURCE_FN: &str = r#"function(){
    const el = this;
    const rk = Object.keys(el).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
    if (rk) {
        let f = el[rk];
        for (let i = 0; i < 12 && f; i++) {
            const s = f._debugSource;
            if (s && s.fileName) {
                let comp = null;
                const o = f._debugOwner;
                if (o && o.type) comp = o.type.displayName || o.type.name || null;
                if (!comp && typeof f.type === 'function') comp = f.type.displayName || f.type.name || null;
                return { framework: 'react', file: s.fileName, line: s.lineNumber || null, column: s.columnNumber || null, component: comp };
            }
            f = f.return;
        }
        let g = el[rk];
        for (let i = 0; i < 12 && g; i++) {
            if (typeof g.type === 'function') return { framework: 'react', file: null, line: null, column: null, component: g.type.displayName || g.type.name || '(匿名组件)' };
            g = g.return;
        }
    }
    if (el.__vueParentComponent) {
        const t = el.__vueParentComponent.type || {};
        return { framework: 'vue', file: t.__file || null, line: null, column: null, component: t.name || t.__name || null };
    }
    if (el.__vue__) {
        const o = (el.__vue__.$options) || {};
        return { framework: 'vue2', file: o.__file || null, line: null, column: null, component: o.name || null };
    }
    return null;
}"#;

pub async fn source_of(tab: Tab<'_>, object_id: &str) -> Result<String, BrowserError> {
    let r = tab
        .cdp(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": SOURCE_FN,
                "returnByValue": true,
            }),
        )
        .await?;
    let v = &r["result"]["value"];
    if v.is_null() {
        return Ok(
            "没找到源码信息。这个页面多半是生产构建（去掉了组件调试数据），\
                   或者不是 React / Vue —— 源码映射只在开发构建里有。"
                .to_owned(),
        );
    }
    let fw = v["framework"].as_str().unwrap_or("?");
    let comp = v["component"].as_str();
    let file = v["file"].as_str();
    let line = v["line"].as_i64();
    let col = v["column"].as_i64();

    let mut out = String::new();
    if let Some(c) = comp {
        out.push_str(&format!("组件：{c}\n"));
    }
    match (file, line) {
        (Some(f), Some(l)) => {
            let c = col.map(|c| format!(":{c}")).unwrap_or_default();
            out.push_str(&format!("源码：{f}:{l}{c}"));
        }
        (Some(f), None) => out.push_str(&format!("源码文件：{f}")),
        (None, _) => out.push_str(&format!(
            "框架：{fw}（这个构建没保留文件位置，只能给到组件名）"
        )),
    }
    Ok(out)
}

/// 文档身份令牌:`performance.timeOrigin` 在同一篇文档里恒定，跨导航/重载
/// 必变（新文档 = 新 origin）。
///
/// `[取舍]` 用它、不数 `LoadEnd` 事件来判断"页面在快照之后重载没有"。
/// 事件走异步事件流（子进程 → stdout → 宿主事件循环），可能晚于紧跟着
/// 快照来的那次交互到达 —— 那样会误报"页面重载过"。这个令牌是在**交互
/// 同一条 CDP 通道**上现读的，和快照记的那次同源，不存在这种竞态。
/// 问不到就返回 `None`（没有文档、正在换文档），调用方按"未知"处理。
pub async fn document_token(tab: Tab<'_>) -> Option<f64> {
    tab.cdp(
        "Runtime.evaluate",
        json!({ "expression": "performance.timeOrigin", "returnByValue": true }),
    )
    .await
    .ok()
    .and_then(|v| v["result"]["value"].as_f64())
}

/// evaluate 结果的文本上限。
///
/// 模型经常一不小心 `evaluate("document.body.innerHTML")` 把整页 DOM 拉回来。
/// 给个上限截断，比让它吃掉半个上下文强。
const MAX_EVAL_LEN: usize = 20_000;

/// 重放 `full` 时响应体的硬上限（字）。存文件用，不进上下文；封顶只为
/// 别让一个几百 MB 的下载把 CDP 那条 WebSocket 和内存一起撑爆。
const MAX_REPLAY_FULL: usize = 32 * 1024 * 1024;

/// 在页面里跑一段 JS，把结果整形成文本。
///
/// `[取舍]` `returnByValue` + `awaitPromise`:模型写 `await fetch(...)` 这种
/// 也能拿到值。结果按 JSON 回来，序列化成紧凑文本；非 JSON 值（函数、
/// DOM 节点）退回它的 `description`。脚本抛异常时把异常信息当错误抛出 ——
/// 那是模型的脚本错了，得让它看见。
pub async fn evaluate(tab: Tab<'_>, expr: &str) -> Result<String, BrowserError> {
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "returnByValue": true,
                "awaitPromise": true,
                // 页面自己的死循环不该把工具永久挂住（外层还有 CDP_TIMEOUT 兜底）。
                "timeout": 5000,
            }),
        )
        .await?;

    if let Some(exc) = r.get("exceptionDetails") {
        let msg = exc["exception"]["description"]
            .as_str()
            .or_else(|| exc["exception"]["value"].as_str())
            .or_else(|| exc["text"].as_str())
            .unwrap_or("脚本抛出异常");
        return Err(BrowserError::Cdp {
            method: "Runtime.evaluate".into(),
            message: msg.to_owned(),
        });
    }

    let result = &r["result"];
    let text = if result.get("value").is_some() {
        // 字符串直接给（不加引号，模型要的是内容）；其它 JSON 紧凑序列化。
        match &result["value"] {
            Value::String(s) => s.clone(),
            v => serde_json::to_string(v).unwrap_or_else(|_| v.to_string()),
        }
    } else {
        // 没有 value:undefined、函数、DOM 节点这类。给个描述聊胜于无。
        result["description"]
            .as_str()
            .unwrap_or(result["type"].as_str().unwrap_or("undefined"))
            .to_owned()
    };

    Ok(truncate_chars(&text, MAX_EVAL_LEN))
}

/// 在页面里跑一段 JS，要求结果是字符串，**原样**返回（不截断、不整形）。
///
/// 给取值（`fetch_secret`）用：值进保险箱、不进上下文，所以没有截断的理由；
/// 截了反而存进去一个坏令牌。
pub async fn evaluate_string(tab: Tab<'_>, expr: &str) -> Result<String, BrowserError> {
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true, "awaitPromise": true, "timeout": 5000 }),
        )
        .await?;
    script_string(&r, "Runtime.evaluate")
}

/// 在页面全局对象上调用 `function`，`args` 作为唯一参数传入。值走 CDP 的
/// 参数通道，不拼进脚本文本 —— 脚本文本会出现在确认弹窗和 transcript 里。
pub async fn call_with_args(tab: Tab<'_>, function: &str, args: &Value) -> Result<String, BrowserError> {
    let g = tab
        .cdp("Runtime.evaluate", json!({ "expression": "globalThis" }))
        .await?;
    let Some(object_id) = g["result"]["objectId"].as_str() else {
        return Err(BrowserError::Cdp {
            method: "Runtime.evaluate".into(),
            message: "拿不到页面的全局对象".into(),
        });
    };
    let r = tab
        .cdp(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": function,
                "arguments": [{ "value": args }],
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )
        .await?;
    if let Some(exc) = r.get("exceptionDetails") {
        let msg = exc["exception"]["description"]
            .as_str()
            .or_else(|| exc["text"].as_str())
            .unwrap_or("脚本抛出异常");
        return Err(BrowserError::Cdp {
            method: "Runtime.callFunctionOn".into(),
            message: msg.to_owned(),
        });
    }
    let result = &r["result"];
    let text = match result.get("value") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => serde_json::to_string(v).unwrap_or_default(),
        None => result["description"]
            .as_str()
            .unwrap_or(result["type"].as_str().unwrap_or("undefined"))
            .to_owned(),
    };
    Ok(truncate_chars(&text, MAX_EVAL_LEN))
}

/// CDP 应答里的字符串结果；异常或不是字符串时报错（错误里不带值）。
fn script_string(r: &Value, method: &str) -> Result<String, BrowserError> {
    if let Some(exc) = r.get("exceptionDetails") {
        let msg = exc["exception"]["description"]
            .as_str()
            .or_else(|| exc["text"].as_str())
            .unwrap_or("脚本抛出异常");
        return Err(BrowserError::Cdp {
            method: method.into(),
            message: msg.to_owned(),
        });
    }
    match &r["result"]["value"] {
        Value::String(s) => Ok(s.clone()),
        _ => Err(BrowserError::Cdp {
            method: method.into(),
            message: format!(
                "脚本的结果不是字符串（是 {}）。存值要的是一个字符串，比如 `localStorage.getItem('token')`。",
                r["result"]["type"].as_str().unwrap_or("未知类型")
            ),
        }),
    }
}

/// 元素所在文档（frame）的 host。登录框嵌在别家域名的 iframe 里时，这才是值
/// 真正要去的地方。拿不到（跨进程 iframe 之类）返回空串 —— 调用方按"不在
/// 范围内"处理。
pub async fn frame_host(tab: Tab<'_>, object_id: &str) -> String {
    tab.cdp(
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "functionDeclaration": "function () { try { return this.ownerDocument.location.hostname.toLowerCase(); } catch (e) { return ''; } }",
            "returnByValue": true,
        }),
    )
    .await
    .ok()
    .and_then(|r| r["result"]["value"].as_str().map(ToOwned::to_owned))
    .unwrap_or_default()
}

/// 当前页面的 host。不是 http(s) 页面时是空串。
pub async fn page_host(tab: Tab<'_>) -> String {
    http_host(&url_of(tab).await).unwrap_or_default()
}

/// 当前页面的一条 Cookie 的值，连同它的出处和默认范围。
pub async fn cookie_secret(
    tab: Tab<'_>,
    name: &str,
    domain: Option<&str>,
    path: Option<&str>,
) -> Result<riot_protocol::secret::CapturedSecret, BrowserError> {
    let url = url_of(tab).await;
    let host = http_host(&url).unwrap_or_default();
    let r = tab
        .cdp("Network.getCookies", json!({ "urls": [url] }))
        .await?;
    let list = r["cookies"].as_array().cloned().unwrap_or_default();
    let hits = matching_cookies(&list, name, domain, path);
    let c = match hits.as_slice() {
        [] => {
            return Err(cookie_refused(format!(
                "当前页面（{host}）没有名为 {name} 的 Cookie。先用 BrowserCookies 看有哪些。"
            )));
        }
        [one] => *one,
        many => {
            let which: Vec<String> = many
                .iter()
                .map(|c| {
                    format!(
                        "domain={} path={}",
                        c["domain"].as_str().unwrap_or(""),
                        c["path"].as_str().unwrap_or("")
                    )
                })
                .collect();
            return Err(cookie_refused(format!(
                "当前页面有 {} 条名为 {name} 的 Cookie（{}）。用 domain / path 指定存哪一条。",
                many.len(),
                which.join("；")
            )));
        }
    };
    let cookie_domain = c["domain"].as_str().unwrap_or(&host).to_owned();
    let mut attrs = Vec::new();
    if c["httpOnly"].as_bool() == Some(true) {
        attrs.push("HttpOnly".to_owned());
    }
    if c["secure"].as_bool() == Some(true) {
        attrs.push("Secure".to_owned());
    }
    if let Some(ss) = c["sameSite"].as_str() {
        attrs.push(format!("SameSite={ss}"));
    }
    let attrs = if attrs.is_empty() {
        String::new()
    } else {
        format!("（{}）", attrs.join(", "))
    };
    Ok(riot_protocol::secret::CapturedSecret {
        value: riot_protocol::secret::Secret::new(c["value"].as_str().unwrap_or_default().to_owned()),
        scope: riot_protocol::secret::web_scope_for(&cookie_domain),
        describe: format!("{cookie_domain} 的 Cookie {name}{attrs}"),
    })
}

/// 当前页面的 Cookie，整形成一行一条、带安全属性的文本。
///
/// 走 `Network.getCookies` 拿完整属性（含 HttpOnly，那是 `document.cookie`
/// 读不到的）。不给 `name` 时值可能是长长的 JWT，截断显示；给了 `name`
/// 只列同名的几条，值完整给出。
pub async fn cookies(tab: Tab<'_>, name: Option<&str>) -> Result<String, BrowserError> {
    let url = url_of(tab).await;
    let r = tab
        .cdp("Network.getCookies", json!({ "urls": [url] }))
        .await?;
    let list = r["cookies"].as_array().cloned().unwrap_or_default();
    Ok(format_cookies(&list, name))
}

/// 列表模式下每条值最多显示多少字。
const COOKIE_PREVIEW_LEN: usize = 60;

/// [`cookies`] 的整形部分，拆出来好测。
fn format_cookies(list: &[Value], name: Option<&str>) -> String {
    let Some(name) = name else {
        if list.is_empty() {
            return "当前页面没有 Cookie。".to_owned();
        }
        let mut out = String::new();
        let mut cut = false;
        for c in list {
            let raw = c["value"].as_str().unwrap_or("");
            cut |= raw.chars().count() > COOKIE_PREVIEW_LEN;
            out.push_str(&cookie_line(c, &truncate_chars(raw, COOKIE_PREVIEW_LEN), false));
        }
        if cut {
            out.push_str("（截断的值，用 name 参数按名字取完整值。）\n");
        }
        return out;
    };

    let hits = matching_cookies(list, name, None, None);
    if hits.is_empty() {
        let names: Vec<&str> = list.iter().filter_map(|c| c["name"].as_str()).collect();
        return if names.is_empty() {
            format!("当前页面没有名为 {name} 的 Cookie（当前页面没有 Cookie）。")
        } else {
            format!(
                "当前页面没有名为 {name} 的 Cookie。现有的:{}",
                names.join("、")
            )
        };
    }
    // 同名多条时带上 path，才分得清是哪一条。
    hits.iter()
        .map(|c| cookie_line(c, c["value"].as_str().unwrap_or(""), true))
        .collect()
}

/// 一条 Cookie 一行:`name = value  [属性...]`。
fn cookie_line(c: &Value, value: &str, with_path: bool) -> String {
    let name = c["name"].as_str().unwrap_or("");
    let mut attrs = Vec::new();
    if c["httpOnly"].as_bool() == Some(true) {
        attrs.push("HttpOnly".to_owned());
    }
    if c["secure"].as_bool() == Some(true) {
        attrs.push("Secure".to_owned());
    }
    if let Some(ss) = c["sameSite"].as_str() {
        attrs.push(format!("SameSite={ss}"));
    }
    if let Some(d) = c["domain"].as_str() {
        attrs.push(format!("domain={d}"));
    }
    if with_path && let Some(p) = c["path"].as_str() {
        attrs.push(format!("path={p}"));
    }
    let mut line = format!("{name} = {value}");
    if !attrs.is_empty() {
        line.push_str(&format!("  [{}]", attrs.join(", ")));
    }
    line.push('\n');
    line
}

/// 写入或删除当前页面的一条 Cookie。
///
/// 走 `Network.setCookie` / `Network.deleteCookies`，HttpOnly 的也能动 ——
/// 那是页面脚本（`document.cookie`）碰不到的。
///
/// `[约束]` 回执里不带 cookie 的值:它是凭证，回执会进对话记录。
pub async fn set_cookie(tab: Tab<'_>, op: CookieOp) -> Result<String, BrowserError> {
    let url = url_of(tab).await;
    let Some(host) = http_host(&url) else {
        return Err(cookie_refused(
            "当前页面不是 http(s) 页面，没有可以写 Cookie 的站点。先导航到目标站点。",
        ));
    };
    let (name, domain, path) = match &op {
        CookieOp::Set {
            name, domain, path, ..
        }
        | CookieOp::Delete { name, domain, path } => {
            (name.as_str(), domain.as_deref(), path.as_deref())
        }
    };
    if name.is_empty() {
        return Err(cookie_refused("要给 Cookie 的 name。"));
    }
    if let Some(d) = domain
        && !domain_covers(&host, d)
    {
        return Err(cookie_refused(format!(
            "domain `{d}` 和当前页面 {host} 不匹配。只能改当前页面用得上的 Cookie —— \
             要改别的站点的，先导航过去。"
        )));
    }

    let r = tab
        .cdp("Network.getCookies", json!({ "urls": [url] }))
        .await?;
    let list = r["cookies"].as_array().cloned().unwrap_or_default();
    let hits = matching_cookies(&list, name, domain, path);
    if hits.len() > 1 {
        let which: Vec<String> = hits
            .iter()
            .map(|c| {
                format!(
                    "domain={} path={}",
                    c["domain"].as_str().unwrap_or(""),
                    c["path"].as_str().unwrap_or("")
                )
            })
            .collect();
        return Err(cookie_refused(format!(
            "当前页面有 {} 条名为 {name} 的 Cookie（{}）。用 domain / path 指定要动哪一条。",
            hits.len(),
            which.join("；")
        )));
    }
    let existing = hits.first().copied();

    match &op {
        CookieOp::Set { .. } => {
            let params = set_cookie_params(existing, &op, &url);
            let r = tab.cdp("Network.setCookie", params.clone()).await?;
            if r["success"].as_bool() == Some(false) {
                return Err(cookie_refused(
                    "浏览器拒绝了这条 Cookie。常见原因:SameSite=None 却没有 Secure；\
                     在 http 页面上写 Secure 的 Cookie；domain 是公共后缀；\
                     `__Host-` / `__Secure-` 前缀的属性要求没满足。",
                ));
            }
            let verb = if existing.is_some() { "修改" } else { "新建" };
            Ok(format!(
                "已{verb} Cookie {name}{}",
                cookie_attrs_suffix(&params)
            ))
        }
        CookieOp::Delete { .. } => {
            let Some(c) = existing else {
                return Ok(format!("当前页面没有名为 {name} 的 Cookie，无需删除。"));
            };
            // 用查到的那一条的 domain / path 原样去删:deleteCookies 按它们
            // 精确匹配，自己拼的话带不带前导点一错就删空。
            let mut params = json!({ "name": name, "domain": c["domain"], "path": c["path"] });
            if !c["partitionKey"].is_null() {
                params["partitionKey"] = c["partitionKey"].clone();
            }
            tab.cdp("Network.deleteCookies", params.clone()).await?;
            Ok(format!(
                "已删除 Cookie {name}{}",
                cookie_attrs_suffix(&params)
            ))
        }
    }
}

fn cookie_refused(message: impl Into<String>) -> BrowserError {
    BrowserError::Cdp {
        method: "Network.setCookie".to_owned(),
        message: message.into(),
    }
}

/// http(s) 地址的 host（小写）。别的协议（about:、data:、file:）没有 cookie
/// 可言，返回 `None`。
fn http_host(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    u.host_str().map(str::to_ascii_lowercase)
}

/// cookie 的 domain 属性去掉前导点、转小写 —— 比较用。
fn bare_domain(domain: &str) -> String {
    domain.trim_start_matches('.').to_ascii_lowercase()
}

/// 一个 domain 属性的 cookie 会不会发给 `host`:相等，或 host 是它的子域。
fn domain_covers(host: &str, domain: &str) -> bool {
    let d = bare_domain(domain);
    !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
}

/// 列表里同名、且符合给定 domain / path 的那几条。
fn matching_cookies<'a>(
    list: &'a [Value],
    name: &str,
    domain: Option<&str>,
    path: Option<&str>,
) -> Vec<&'a Value> {
    list.iter()
        .filter(|c| {
            c["name"].as_str() == Some(name)
                && domain.is_none_or(|d| {
                    c["domain"]
                        .as_str()
                        .is_some_and(|cd| bare_domain(cd) == bare_domain(d))
                })
                && path.is_none_or(|p| c["path"].as_str() == Some(p))
        })
        .collect()
}

/// 拼 `Network.setCookie` 的参数。
///
/// `[约束]` 没给的属性沿用已有那条的。setCookie 是整条覆盖，不沿用的话
/// "只改个值"会把 HttpOnly / Secure / SameSite / 过期时间全部打回默认 ——
/// 会话 cookie 悄悄变成脚本可读的，正是最不该发生的那种副作用。
fn set_cookie_params(existing: Option<&Value>, op: &CookieOp, page_url: &str) -> Value {
    let CookieOp::Set {
        name,
        value,
        domain,
        path,
        http_only,
        secure,
        same_site,
        expires,
    } = op
    else {
        return Value::Null;
    };
    let old = |key: &str| existing.map(|c| c[key].clone()).filter(|v| !v.is_null());

    let mut p = json!({ "name": name, "value": value });
    // 没有 domain 时给 url，让浏览器建一条只属于当前 host 的 cookie。
    match domain.as_ref().map(|d| json!(d)).or_else(|| old("domain")) {
        Some(d) => p["domain"] = d,
        None => p["url"] = json!(page_url),
    }
    p["path"] = path
        .as_ref()
        .map(|v| json!(v))
        .or_else(|| old("path"))
        .unwrap_or_else(|| json!("/"));
    if let Some(v) = http_only.map(|v| json!(v)).or_else(|| old("httpOnly")) {
        p["httpOnly"] = v;
    }
    if let Some(v) = secure.map(|v| json!(v)).or_else(|| old("secure")) {
        p["secure"] = v;
    }
    if let Some(v) = same_site
        .as_ref()
        .map(|v| json!(v))
        .or_else(|| old("sameSite"))
    {
        p["sameSite"] = v;
    }
    // 已有那条是会话 cookie 时 expires 是 -1，不能原样传回去（那是"已过期"）。
    let old_expires = old("expires").filter(|v| v.as_f64().is_some_and(|t| t > 0.0));
    if let Some(v) = expires.map(|v| json!(v)).or(old_expires) {
        p["expires"] = v;
    }
    if let Some(v) = old("partitionKey") {
        p["partitionKey"] = v;
    }
    p
}

/// 回执末尾的属性摘要，如 `  [HttpOnly, Secure, domain=.a.com, path=/]`。不含值。
fn cookie_attrs_suffix(params: &Value) -> String {
    let mut attrs = Vec::new();
    if params["httpOnly"].as_bool() == Some(true) {
        attrs.push("HttpOnly".to_owned());
    }
    if params["secure"].as_bool() == Some(true) {
        attrs.push("Secure".to_owned());
    }
    if let Some(ss) = params["sameSite"].as_str() {
        attrs.push(format!("SameSite={ss}"));
    }
    if let Some(d) = params["domain"].as_str() {
        attrs.push(format!("domain={d}"));
    }
    if let Some(p) = params["path"].as_str() {
        attrs.push(format!("path={p}"));
    }
    if attrs.is_empty() {
        "。".to_owned()
    } else {
        format!("  [{}]", attrs.join(", "))
    }
}

/// 重放入口：默认走宿主 HTTP 客户端，跳过页面 CORS 与禁止请求头限制；
/// `via: page` 或非 http(s) 地址（`data:`、`file:` 等）仍走页面内 `fetch`。
pub async fn replay(
    tab: Tab<'_>,
    url: &str,
    method: &str,
    headers: &Value,
    body: Option<&str>,
    full: bool,
    opts: &ReplayOptions,
) -> Result<String, BrowserError> {
    let http = reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    if opts.via == ReplayVia::Host && http {
        host_replay(tab, url, method, headers, body, full, opts).await
    } else {
        page_replay(tab, url, method, headers, body, full, opts.carries_secret).await
    }
}

/// 页面上下文里重放一个请求（`via: page` 或非 http(s) 地址的兜底）。
///
/// 页面里发请求天然带当前会话的 cookie（`credentials: include`），但受同源
/// 策略和浏览器禁止头限制 —— 跨源会撞 CORS，结果里的 error 会说清楚。
///
/// `[约束]` 带机密值（`carries_secret`）时不跟重定向。`fetch` 默认会跟，而且
/// 跳去别的站点时照样带着请求体（对方放行 CORS 的话连自定义头也带），页面里
/// 又没有办法先看一眼去向再决定。
async fn page_replay(
    tab: Tab<'_>,
    url: &str,
    method: &str,
    headers: &Value,
    body: Option<&str>,
    full: bool,
    carries_secret: bool,
) -> Result<String, BrowserError> {
    // init 对象整个用 JSON 拼，避免手工拼 JS 出引号/转义问题。
    let mut init = serde_json::Map::new();
    init.insert("method".into(), Value::String(method.to_owned()));
    init.insert("credentials".into(), Value::String("include".into()));
    if headers.is_object() {
        init.insert("headers".into(), headers.clone());
    }
    if let Some(b) = body {
        init.insert("body".into(), Value::String(b.to_owned()));
    }
    if carries_secret {
        init.insert("redirect".into(), Value::String("manual".into()));
    }
    let init_json = Value::Object(init);
    // 两种失败的说明都写进 `error`：展示和存文件两条路拿到的是同一句。
    let js_str = |s: &str| Value::String(s.to_owned()).to_string();
    let redirected = js_str(
        "请求已经发出，服务器返回了重定向。请求里带着保险箱里的值，页面通道又看不到要跳去哪里，\
         所以没有跟随。换默认的宿主通道（via: \"host\"）能看到 3xx 和 Location。",
    );
    let cors_hint = js_str(
        "\n（页面通道里跨源请求会撞 CORS；换默认的宿主通道（via: \"host\"）没有这个限制。）",
    );

    let expr = format!(
        "(async () => {{ \
            try {{ \
                const r = await fetch({}, {}); \
                if (r.type === 'opaqueredirect') return JSON.stringify({{ error: {redirected} }}); \
                const text = await r.text(); \
                const h = {{}}; r.headers.forEach((v, k) => h[k] = v); \
                return JSON.stringify({{ status: r.status, headers: h, body: text.slice(0, {cap}), truncated: text.length > {cap}, url: r.url }}); \
            }} catch (e) {{ return JSON.stringify({{ error: String(e) + {cors_hint} }}); }} \
        }})()",
        serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into()),
        init_json,
        cap = if full { MAX_REPLAY_FULL } else { MAX_EVAL_LEN },
    );

    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
        )
        .await?;
    let raw = r["result"]["value"].as_str().unwrap_or("{}");
    if full {
        // 原样交给调用方（工具层存文件、自己挑给模型看的部分）。
        return Ok(raw.to_owned());
    }
    let parsed: Value = serde_json::from_str(raw).unwrap_or(Value::Null);

    if let Some(err) = parsed.get("error").and_then(Value::as_str) {
        return Ok(format!("重放失败:{err}"));
    }
    let status = parsed["status"].as_i64().unwrap_or(0);
    let headers = parsed["headers"].as_object();
    let body = parsed["body"].as_str().unwrap_or_default();

    let mut out = format!("状态:{status}\n响应头:\n");
    if let Some(h) = headers {
        let mut lines: Vec<String> = h
            .iter()
            .map(|(k, v)| format!("  {k}: {}", v.as_str().unwrap_or_default()))
            .collect();
        lines.sort();
        out.push_str(&lines.join("\n"));
    }
    out.push_str(&format!(
        "\n响应体:\n{}",
        truncate_chars(body, MAX_EVAL_LEN)
    ));
    Ok(out)
}

/// 宿主 HTTP 重放的响应体上限（字节）。存文件用，不进上下文。
const MAX_REPLAY_FULL_BYTES: usize = 32 * 1024 * 1024;
/// 展示模式先读这么多字节再按字符截断。
const MAX_REPLAY_HEAD_BYTES: usize = 256 * 1024;
const MAX_REPLAY_REDIRECTS: usize = 5;
const DEFAULT_REPLAY_TIMEOUT_MS: u64 = 30_000;
const MAX_REPLAY_TIMEOUT_MS: u64 = 120_000;

/// 宿主 HTTP 重放：不走页面 `fetch`，所以不受 CORS 与浏览器禁止头限制。
///
/// cookie 从浏览器 profile 按当前跳的 URL 取（保持已登录态）；用户显式给了
/// Cookie 头就以用户给的为准。重定向默认不跟，保留 3xx 与 `Location`；
/// 需要跟随时手动逐跳处理：每跳重新取 cookie；跨 origin 时用户显式给的凭证头
/// 不带过去，带机密值的请求干脆停下（见 [`ReplayOptions::carries_secret`]）。
async fn host_replay(
    tab: Tab<'_>,
    url: &str,
    method: &str,
    headers: &Value,
    body: Option<&str>,
    full: bool,
    opts: &ReplayOptions,
) -> Result<String, BrowserError> {
    let started = Instant::now();
    let mut base_headers = match header_map_from_json(headers) {
        Ok(h) => h,
        Err(e) => return Ok(replay_error(full, &e, 0)),
    };
    // Content-Length 交给 reqwest 按实际 body 计算，避免抄来的值对不上。
    base_headers.remove(CONTENT_LENGTH);
    let mut explicit_cookie = base_headers.get(COOKIE).cloned();
    let has_ua = base_headers.contains_key(USER_AGENT);
    let ua = if has_ua {
        None
    } else {
        browser_user_agent(tab).await
    };

    let timeout_ms = opts
        .timeout_ms
        .unwrap_or(DEFAULT_REPLAY_TIMEOUT_MS)
        .clamp(100, MAX_REPLAY_TIMEOUT_MS);
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(opts.insecure)
        .timeout(Duration::from_millis(timeout_ms))
        .connect_timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return Ok(replay_error(
                full,
                &format!("建 HTTP 客户端失败：{e}"),
                started.elapsed().as_millis() as u64,
            ));
        }
    };

    let mut current_url = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(e) => return Ok(replay_error(full, &format!("URL 不合法：{e}"), 0)),
    };
    let mut current_method =
        match reqwest::Method::from_bytes(method.trim().to_ascii_uppercase().as_bytes()) {
            Ok(m) => m,
            Err(_) => {
                return Ok(replay_error(
                    full,
                    &format!("不支持的 HTTP 方法：{method}"),
                    started.elapsed().as_millis() as u64,
                ));
            }
        };
    let mut current_body: Option<String> = body.map(ToOwned::to_owned);
    let mut hops: Vec<String> = Vec::new();
    let mut blocked: Option<String> = None;

    let (mut resp, final_url) = loop {
        let mut req_headers = base_headers.clone();
        req_headers.remove(COOKIE);
        if let Some(c) = &explicit_cookie {
            req_headers.insert(COOKIE, c.clone());
        } else {
            let jar = cookies_for_url(tab, current_url.as_str()).await;
            if !jar.is_empty()
                && let Ok(v) = HeaderValue::from_str(&jar.join("; "))
            {
                req_headers.insert(COOKIE, v);
            }
        }
        if !has_ua
            && let Some(ua) = ua.as_deref()
            && let Ok(v) = HeaderValue::from_str(ua)
        {
            req_headers.insert(USER_AGENT, v);
        }
        let mut builder = client
            .request(current_method.clone(), current_url.clone())
            .headers(req_headers);
        if let Some(b) = &current_body {
            builder = builder.body(b.clone());
        }
        let resp = match builder.send().await {
            Ok(r) => r,
            Err(e) => {
                return Ok(replay_error(
                    full,
                    &describe_reqwest_error(&e),
                    started.elapsed().as_millis() as u64,
                ));
            }
        };
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
        if opts.follow_redirects && is_redirect && location.is_some() {
            if hops.len() >= MAX_REPLAY_REDIRECTS {
                return Ok(replay_error(
                    full,
                    &format!("重定向次数超过 {MAX_REPLAY_REDIRECTS} 跳"),
                    started.elapsed().as_millis() as u64,
                ));
            }
            let Ok(next_url) = current_url.join(location.as_deref().unwrap_or_default()) else {
                // Location 解析不了：按最终响应返回。
                break (resp, current_url);
            };
            let cross_origin = origin_of(&next_url) != origin_of(&current_url);
            if cross_origin && opts.carries_secret {
                blocked = Some(next_url.to_string());
                break (resp, current_url);
            }
            hops.push(current_url.to_string());
            if status == 303
                || (matches!(status, 301 | 302) && current_method == reqwest::Method::POST)
            {
                current_method = reqwest::Method::GET;
                current_body = None;
                // 描述请求体的头跟着请求体一起丢。
                for h in [
                    CONTENT_TYPE,
                    CONTENT_ENCODING,
                    CONTENT_LANGUAGE,
                    CONTENT_LOCATION,
                    TRANSFER_ENCODING,
                ] {
                    base_headers.remove(h);
                }
            }
            if cross_origin {
                // 给原站的凭证不带去别的站点；下一跳的 cookie 按它自己的
                // URL 从浏览器里取。Host 是写给原站的，留着只会对不上。
                explicit_cookie = None;
                for h in [AUTHORIZATION, PROXY_AUTHORIZATION, HOST] {
                    base_headers.remove(h);
                }
            }
            current_url = next_url;
            continue;
        }
        break (resp, current_url);
    };

    let mut body_bytes: Vec<u8> = Vec::new();
    let cap = if full {
        MAX_REPLAY_FULL_BYTES
    } else {
        MAX_REPLAY_HEAD_BYTES
    };
    let mut truncated = false;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if body_bytes.len() + chunk.len() > cap {
                    let take = cap.saturating_sub(body_bytes.len());
                    body_bytes.extend_from_slice(&chunk[..take]);
                    truncated = true;
                    break;
                }
                body_bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                return Ok(replay_error(
                    full,
                    &describe_reqwest_error(&e),
                    started.elapsed().as_millis() as u64,
                ));
            }
        }
    }
    let status = resp.status().as_u16() as i64;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let text = String::from_utf8_lossy(&body_bytes).into_owned();
    let mut resp_headers: Vec<(String, String)> = Vec::new();
    for (k, v) in resp.headers() {
        let key = k.as_str().to_ascii_lowercase();
        let val = v.to_str().unwrap_or_default().to_owned();
        if let Some((_, existing)) = resp_headers.iter_mut().find(|(kk, _)| *kk == key) {
            if !existing.is_empty() {
                existing.push_str(", ");
            }
            existing.push_str(&val);
        } else {
            resp_headers.push((key, val));
        }
    }
    resp_headers.sort_by(|a, b| a.0.cmp(&b.0));

    if full {
        let mut hm = serde_json::Map::new();
        for (k, v) in &resp_headers {
            hm.insert(k.clone(), Value::String(v.clone()));
        }
        return Ok(json!({
            "status": status,
            "headers": Value::Object(hm),
            "body": text,
            "truncated": truncated,
            "elapsed_ms": elapsed_ms,
            "url": final_url.as_str(),
            "redirects": hops,
            "redirect_blocked": blocked,
        })
        .to_string());
    }

    let mut out = format!("状态:{status}\n耗时:{elapsed_ms}ms\n");
    if !hops.is_empty() {
        out.push_str(&format!("跳转:{} -> {final_url}\n", hops.join(" -> ")));
    }
    if let Some(to) = &blocked {
        out.push_str(&format!("{}\n", redirect_blocked_note(to)));
    }
    out.push_str("响应头:\n");
    let lines: Vec<String> = resp_headers
        .iter()
        .map(|(k, v)| format!("  {k}: {v}"))
        .collect();
    out.push_str(&lines.join("\n"));
    out.push_str(&format!("\n响应体:\n{}", clip_replay_body(&text, truncated)));
    Ok(out)
}

/// 展示模式的响应体截断。`partial` = 只读了前 [`MAX_REPLAY_HEAD_BYTES`]，
/// 这时总长度是不知道的，不能拿读到的那一段去报"共多少字"。
fn clip_replay_body(text: &str, partial: bool) -> String {
    if !partial {
        return truncate_chars(text, MAX_EVAL_LEN);
    }
    let head: String = text.chars().take(MAX_EVAL_LEN).collect();
    format!(
        "{head}…（已截断，只显示前 {} 字；响应体超过 {} KB，需要全文请用 save: true。）",
        head.chars().count(),
        MAX_REPLAY_HEAD_BYTES / 1024
    )
}

fn header_map_from_json(headers: &Value) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    let Some(obj) = headers.as_object() else {
        return Ok(map);
    };
    for (k, v) in obj {
        let Some(s) = v.as_str() else {
            return Err(format!("请求头 {k} 的值要是字符串。"));
        };
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| format!("请求头名不合法：{k}"))?;
        let val = HeaderValue::from_str(s)
            .map_err(|_| format!("请求头 {k} 的值不合法（含换行等控制字符）。"))?;
        map.append(name, val);
    }
    Ok(map)
}

/// 从浏览器 profile 取该 URL 匹配的 cookie，拼成 `a=1; b=2`。
async fn cookies_for_url(tab: Tab<'_>, url: &str) -> Vec<String> {
    let Ok(r) = tab
        .cdp("Network.getCookies", json!({ "urls": [url] }))
        .await
    else {
        return Vec::new();
    };
    r["cookies"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|c| {
                    let name = c["name"].as_str()?;
                    let value = c["value"].as_str()?;
                    Some(format!("{name}={value}"))
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn browser_user_agent(tab: Tab<'_>) -> Option<String> {
    let r = tab
        .cdp(
            "Runtime.evaluate",
            json!({ "expression": "navigator.userAgent", "returnByValue": true }),
        )
        .await
        .ok()?;
    r["result"]["value"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn origin_of(u: &reqwest::Url) -> (String, Option<String>, Option<u16>) {
    (
        u.scheme().to_owned(),
        u.host_str().map(ToOwned::to_owned),
        u.port_or_known_default(),
    )
}

fn replay_error(full: bool, message: &str, elapsed_ms: u64) -> String {
    if full {
        json!({ "error": message, "elapsed_ms": elapsed_ms }).to_string()
    } else {
        format!("重放失败:{message}")
    }
}

fn describe_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "请求超时".to_owned()
    } else if e.is_connect() {
        format!("连接失败：{e}")
    } else {
        e.to_string()
    }
}

/// 按**字符**（不是字节）截断，避免把多字节字符切成半个。
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…（已截断，共 {} 字）", s.chars().count())
}

/// 取出 console 里**上次读之后**新攒的消息，并清空缓冲区。
///
/// `[约束]` 读完即清。不清的话缓冲区只增不减，日志多的页面每次读回来都是
/// 同一批旧消息，模型点完按钮后想看的新报错永远排不进来。
///
/// `[约束]` 超出 [`MAX_CONSOLE`] 时留**最新**的，并在开头说明略去了几条 ——
/// 最新的才是"刚才那个操作"引起的。
pub async fn console(tab: Tab<'_>) -> Result<Vec<String>, BrowserError> {
    let r = tab.cdp("Runtime.evaluate", json!({
        // CDP 没有"把历史 console 拿回来"的方法，Log.entryAdded 是推送式的。
        // 这里读的是注入脚本攒下的缓冲区（见 install_console_hook），没注入过
        // 就是空的。取和清在同一段脚本里，中间不会漏掉新来的消息。
        "expression": "(() => { \
            const b = globalThis.__riotConsole; \
            if (!b) return '{\"lines\":[],\"dropped\":0}'; \
            const out = JSON.stringify({ lines: b.slice(), dropped: globalThis.__riotConsoleDropped || 0 }); \
            b.length = 0; globalThis.__riotConsoleDropped = 0; \
            return out; \
        })()",
        "returnByValue": true,
    })).await?;

    let raw = r["result"]["value"].as_str().unwrap_or("{}");
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let lines: Vec<String> = v["lines"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(ToOwned::to_owned)).collect())
        .unwrap_or_default();
    let dropped = v["dropped"].as_u64().unwrap_or(0);
    Ok(newest_console(lines, dropped))
}

/// 只留最新的 [`MAX_CONSOLE`] 条；丢了的（页面里缓冲区溢出的 + 这里截掉的）
/// 在开头说一句。
fn newest_console(mut lines: Vec<String>, dropped_in_page: u64) -> Vec<String> {
    let excess = lines.len().saturating_sub(MAX_CONSOLE);
    lines.drain(..excess);
    let dropped = dropped_in_page + excess as u64;
    if dropped > 0 {
        lines.insert(0, format!("（更早的 {dropped} 条已略去，下面是最新的 {} 条。）", lines.len()));
    }
    lines
}

/// 禁掉页面滚到边缘时的橡皮筋回弹。
///
/// `[约束]` 只能靠往每个文档注 CSS，别的路都不通:macOS 上 Chromium 的
/// 回弹跟随系统偏好、代码里对 Apple 平台**写死启用**（见 Chromium
/// `ui_base_switches_util.cc` 的 `IsElasticOverscrollEnabled`），
/// `--disable-features=ElasticOverscroll` 只对 Windows/Android 生效。
///
/// 为什么要禁:面板的画面是远程帧，回弹发生在另一个进程的合成器里 ——
/// 用户这边没有触控板的手感配合，看到的只是"整页在窗口里晃了一下再弹
/// 回去"，像画面故障。更糟的是回弹瞬间会把布局视口外的内容拽进画面，
/// 排查显示问题时它制造过一整条假线索（"平时看不到的输入框闪出来了"）。
///
/// `[约束]` `html` 和 `body` 都要钉。viewport 的 overscroll-behavior 传播
/// 历史上从 body 读过（和 overflow 的兼容行为一族），只钉 html 等于赌
/// Chromium 版本行为。`!important` 是防页面自己的样式把它翻回去。
///
/// `[约束]` 要处理 `documentElement` 还是 null 的情况。
/// `addScriptToEvaluateOnNewDocument` 跑在新文档的 DOM 建立**之前** ——
/// 那一刻 appendChild 直接抛异常，样式一个字都没进去，而且没有任何报错
/// 冒到宿主（console 钩子不碰 DOM，所以同一条注入路上它毫发无损，
/// 很容易误以为这条路对 DOM 也是安全的）。等 DOMContentLoaded 再钉。
const NO_BOUNCE: &str = r#"(() => {
  const ID = '__riot_no_bounce__';
  const pin = () => {
    if (!document.documentElement || document.getElementById(ID)) return;
    const s = document.createElement('style');
    s.id = ID;
    s.textContent = 'html, body { overscroll-behavior: none !important; }';
    document.documentElement.appendChild(s);
  };
  if (document.documentElement) pin();
  else addEventListener('DOMContentLoaded', pin);
})()"#;

/// 在页面里装一个 console 缓冲区。
///
/// `[约束]` 必须用 `Page.addScriptToEvaluateOnNewDocument` 而不是直接
/// `Runtime.evaluate`:后者注入的东西活不过下一次导航，而 console 报错
/// 恰恰最常出现在页面加载阶段 —— 等模型想起来看的时候早就没了。
pub async fn install_console_hook(tab: Tab<'_>) -> Result<(), BrowserError> {
    const HOOK: &str = r"
        (() => {
          if (globalThis.__riotConsole) return;
          const buf = globalThis.__riotConsole = [];
          globalThis.__riotConsoleDropped = 0;
          // 满了丢最旧的、记个数:最新的消息才是刚才那个操作引起的。
          const push = line => {
            buf.push(line);
            if (buf.length > 500) {
              buf.shift();
              globalThis.__riotConsoleDropped = (globalThis.__riotConsoleDropped || 0) + 1;
            }
          };
          for (const level of ['log', 'info', 'warn', 'error']) {
            const orig = console[level].bind(console);
            console[level] = (...args) => {
              push(level + ': ' + args.map(a => {
                try { return typeof a === 'string' ? a : JSON.stringify(a); }
                catch { return String(a); }
              }).join(' '));
              orig(...args);
            };
          }
          addEventListener('error', e => { push('error: ' + e.message); });
          addEventListener('unhandledrejection', e => {
            push('error: unhandled rejection: ' + e.reason);
          });
        })()
    ";
    tab.cdp(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": HOOK }),
    )
    .await?;
    // 当前这个文档是在注入之前加载的，补一次。
    tab.cdp("Runtime.evaluate", json!({ "expression": HOOK }))
        .await?;

    // 禁回弹和 console 钩子同款:每个新文档注一遍 + 当前文档补一次。
    // 这个函数本就是"每个标签页一次的初始化"，搭同一趟车。
    tab.cdp(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": NO_BOUNCE }),
    )
    .await?;
    tab.cdp("Runtime.evaluate", json!({ "expression": NO_BOUNCE }))
        .await?;

    // 顺手开 Page 域。JS 对话框（alert/confirm/beforeunload）的事件只在
    // Page.enable 之后才推送，而事件循环要靠它来自动放行对话框 ——
    // 不开的话，页面弹一个 confirm 就把自动化永久卡住（见 access 的事件
    // 循环）。装 console 钩子本就是每个标签页一次的初始化，搭这一趟车。
    tab.cdp("Page.enable", json!({})).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只读了开头一段时不能拿那一段的长度冒充总长度。
    #[test]
    fn 重放响应体截断提示说实话() {
        let big = "a".repeat(MAX_REPLAY_HEAD_BYTES);
        let partial = clip_replay_body(&big, true);
        assert!(partial.contains("超过 256 KB") && partial.contains("save: true"), "提示要全");
        assert!(!partial.contains("共"), "总长度未知，不能报");
        assert!(clip_replay_body(&big, false).contains("共 262144 字"));
        assert_eq!(clip_replay_body("短的", false), "短的");
    }

    fn set_value(name: &str, value: &str) -> CookieOp {
        CookieOp::Set {
            name: name.into(),
            value: value.into(),
            domain: None,
            path: None,
            http_only: None,
            secure: None,
            same_site: None,
            expires: None,
        }
    }

    /// 只改值时，已有 cookie 的安全属性必须原样带回去 —— setCookie 是整条
    /// 覆盖，漏带一个 HttpOnly，会话令牌就变成页面脚本可读的了。
    #[test]
    fn 改cookie的值不丢原有属性() {
        let old = json!({
            "name": "sid", "value": "old", "domain": ".a.com", "path": "/app",
            "httpOnly": true, "secure": true, "sameSite": "Lax", "expires": 1_900_000_000.0,
        });
        let p = set_cookie_params(Some(&old), &set_value("sid", "new"), "https://www.a.com/");
        assert_eq!(p["value"], "new");
        assert_eq!(p["domain"], ".a.com");
        assert_eq!(p["path"], "/app");
        assert_eq!(p["httpOnly"], true);
        assert_eq!(p["secure"], true);
        assert_eq!(p["sameSite"], "Lax");
        assert_eq!(p["expires"], 1_900_000_000.0);
        assert!(p["url"].is_null(), "有 domain 就不该再给 url");
    }

    /// 显式给的属性压过原有的；会话 cookie 的 expires=-1 不能传回去。
    #[test]
    fn 显式属性覆盖原值且会话cookie不带过期() {
        let old = json!({
            "name": "sid", "value": "old", "domain": "a.com", "path": "/",
            "httpOnly": true, "secure": true, "expires": -1, "session": true,
        });
        let op = CookieOp::Set {
            name: "sid".into(),
            value: "v".into(),
            domain: None,
            path: None,
            http_only: Some(false),
            secure: None,
            same_site: Some("Strict".into()),
            expires: None,
        };
        let p = set_cookie_params(Some(&old), &op, "https://a.com/");
        assert_eq!(p["httpOnly"], false);
        assert_eq!(p["secure"], true);
        assert_eq!(p["sameSite"], "Strict");
        assert!(p["expires"].is_null(), "{p}");
    }

    /// 新建时落在当前页面的 host 上（给 url，不给 domain），path 默认 `/`。
    #[test]
    fn 新建cookie落在当前页面() {
        let p = set_cookie_params(None, &set_value("k", "v"), "https://a.com/x/y");
        assert_eq!(p["url"], "https://a.com/x/y");
        assert!(p["domain"].is_null());
        assert_eq!(p["path"], "/");
        assert!(p["httpOnly"].is_null());
    }

    #[test]
    fn domain只能是当前页面用得上的() {
        assert!(domain_covers("www.a.com", ".a.com"));
        assert!(domain_covers("www.a.com", "A.com"));
        assert!(domain_covers("a.com", "a.com"));
        assert!(!domain_covers("a.com", "www.a.com"));
        assert!(!domain_covers("evila.com", "a.com"));
        assert!(!domain_covers("a.com", "b.com"));
        assert!(!domain_covers("a.com", "."));
        assert_eq!(http_host("https://WWW.a.com:8443/p").as_deref(), Some("www.a.com"));
        assert_eq!(http_host("data:text/html,x"), None);
        assert_eq!(http_host("about:blank"), None);
    }

    /// 同名多条时靠 domain / path 缩到一条；domain 比较不看前导点。
    #[test]
    fn 同名cookie按domain和path区分() {
        let list = vec![
            json!({ "name": "t", "domain": ".a.com", "path": "/" }),
            json!({ "name": "t", "domain": "www.a.com", "path": "/" }),
            json!({ "name": "t", "domain": "www.a.com", "path": "/app" }),
            json!({ "name": "other", "domain": ".a.com", "path": "/" }),
        ];
        assert_eq!(matching_cookies(&list, "t", None, None).len(), 3);
        assert_eq!(matching_cookies(&list, "t", Some("a.com"), None).len(), 1);
        assert_eq!(matching_cookies(&list, "t", Some("www.a.com"), Some("/app")).len(), 1);
        assert!(matching_cookies(&list, "none", None, None).is_empty());
    }

    /// 列表模式截断长值并提示按名取；按名取给完整值和 path，同名多条都列出。
    #[test]
    fn 读cookie按名字给完整值() {
        let jwt = "a".repeat(200);
        let list = vec![
            json!({ "name": "sid", "value": jwt, "httpOnly": true, "domain": ".a.com", "path": "/" }),
            json!({ "name": "sid", "value": "short", "domain": "www.a.com", "path": "/app" }),
            json!({ "name": "theme", "value": "dark", "domain": "www.a.com", "path": "/" }),
        ];

        let all = format_cookies(&list, None);
        assert!(!all.contains(&jwt), "{all}");
        assert!(all.contains("已截断，共 200 字"), "{all}");
        assert!(all.contains("用 name 参数"), "{all}");
        assert!(all.contains("theme = dark"), "{all}");

        let one = format_cookies(&list, Some("sid"));
        assert!(one.contains(&format!("sid = {jwt}  [HttpOnly, domain=.a.com, path=/]")), "{one}");
        assert!(one.contains("sid = short  [domain=www.a.com, path=/app]"), "{one}");
        assert!(!one.contains("theme"), "{one}");
        assert!(!one.contains("已截断"), "{one}");

        let none = format_cookies(&list, Some("nope"));
        assert!(none.contains("没有名为 nope"), "{none}");
        assert!(none.contains("theme"), "{none}");

        // 都不长就不加提示。
        let short = format_cookies(&list[1..], None);
        assert!(!short.contains("用 name 参数"), "{short}");
    }

    /// 回执只报属性，绝不带值。
    #[test]
    fn 回执不含cookie的值() {
        let p = json!({
            "name": "sid", "value": "s3cr3t-token", "domain": ".a.com", "path": "/",
            "httpOnly": true,
        });
        let s = cookie_attrs_suffix(&p);
        assert!(s.contains("HttpOnly") && s.contains("domain=.a.com"), "{s}");
        assert!(!s.contains("s3cr3t"), "{s}");
    }

    #[test]
    fn 结构性节点被滤掉() {
        // 一个页面里 generic / StaticText 能占到八成节点，全留下来的话
        // a11y 快照会比 DOM 还长，那这个取舍就白做了。
        for role in ["generic", "none", "InlineTextBox", "StaticText"] {
            let n = json!({ "role": { "value": role }, "name": { "value": "x" } });
            assert!(describe_node(&n).is_none(), "{role} 应当被滤掉");
        }
    }

    #[test]
    fn 可交互节点带上名字() {
        let n = json!({
            "role": { "value": "button" },
            "name": { "value": "提交" },
        });
        assert_eq!(describe_node(&n).as_deref(), Some(r#"button "提交""#));
    }

    #[test]
    fn 超长的名字会被截断() {
        // 一整段说明文字挂在某个节点上是常见的，不截断的话单个节点
        // 就能吃掉几百 token。
        let long = "很".repeat(300);
        let n = json!({ "role": { "value": "link" }, "name": { "value": long } });
        let out = describe_node(&n).expect("有描述");
        assert!(
            out.chars().count() < SNAPSHOT_NAME_CHARS + 30,
            "应当截断，实际 {} 字",
            out.chars().count()
        );
    }

    #[test]
    fn 被忽略的节点不出现() {
        let n = json!({
            "ignored": true,
            "role": { "value": "button" },
            "name": { "value": "隐藏的" },
        });
        assert!(describe_node(&n).is_none());
    }

    /// 编号必须连续，而且和映射一一对应。
    ///
    /// 编号是模型的操作句柄:文本里写 `[2]` 而映射里没有 2，模型的点击
    /// 会得到"编号无效"——它没有任何办法知道是自己错了还是快照错了。
    #[test]
    fn 编号连续且和映射对得上() {
        let nodes = vec![
            json!({ "role": { "value": "button" }, "name": { "value": "提交" },
                    "backendDOMNodeId": 11 }),
            // 被滤掉的节点不占号
            json!({ "role": { "value": "generic" }, "name": { "value": "x" },
                    "backendDOMNodeId": 12 }),
            json!({ "role": { "value": "textbox" }, "name": { "value": "邮箱" },
                    "backendDOMNodeId": 13 }),
        ];
        let (lines, refs) = render_nodes(&nodes, &HashMap::new());
        let text = snapshot_page(&lines, None);

        assert!(text.contains("[1] button \"提交\""), "{text}");
        assert!(text.contains("[2] textbox \"邮箱\""), "{text}");
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[&1].backend_id, 11);
        assert_eq!(refs[&2].backend_id, 13);
        assert_eq!(refs[&2].label, "textbox \"邮箱\"");
    }

    /// 没有 backendDOMNodeId 的节点不发号。
    ///
    /// 发了也点不了 —— 模型会拿着一个"看起来能点"的编号反复撞墙。
    #[test]
    fn 定位不了的节点不发号() {
        let nodes = vec![
            json!({ "role": { "value": "heading" }, "name": { "value": "标题" } }),
            json!({ "role": { "value": "button" }, "name": { "value": "好" },
                    "backendDOMNodeId": 7 }),
        ];
        let (lines, refs) = render_nodes(&nodes, &HashMap::new());
        let text = snapshot_page(&lines, None);

        assert!(
            text.contains("heading \"标题\"\n"),
            "无号节点原样输出：{text}"
        );
        assert!(!text.contains("[1] heading"), "不能给它发号：{text}");
        assert!(
            text.contains("[1] button \"好\""),
            "号从能点的第一个开始：{text}"
        );
        assert_eq!(refs[&1].backend_id, 7);
    }

    /// 按过滤后的行分页:被滤掉的节点不占页；编号跨页连续；结尾说清第几页、
    /// 怎么翻；翻过头给明确说明。
    #[test]
    fn 快照按过滤后的行分页() {
        // 每个按钮前面垫一个会被滤掉的 generic —— 旧实现按原始节点数截，
        // 这种页面一半的名额被它们吃掉。
        let mut nodes = Vec::new();
        let n = SNAPSHOT_PAGE_LINES + 10;
        for i in 0..n {
            nodes.push(json!({ "role": { "value": "generic" } }));
            nodes.push(json!({ "role": { "value": "button" }, "name": { "value": format!("b{i}") },
                               "backendDOMNodeId": i }));
        }
        let (lines, refs) = render_nodes(&nodes, &HashMap::new());
        assert_eq!(lines.len(), n, "generic 不该占行");
        assert_eq!(refs.len(), n, "整页都要发号，不只第一页");

        let p1 = snapshot_page(&lines, None);
        assert!(p1.contains(&format!("[{SNAPSHOT_PAGE_LINES}] button")), "{p1}");
        assert!(!p1.contains(&format!("[{}] button", SNAPSHOT_PAGE_LINES + 1)));
        assert!(p1.contains("第 1/2 页") && p1.contains("page=2"), "{p1}");
        assert_eq!(first_page_max_ref(&lines), Some(SNAPSHOT_PAGE_LINES as u32));

        let p2 = snapshot_page(&lines, Some(2));
        assert!(p2.contains(&format!("[{n}] button \"b{}\"", n - 1)), "{p2}");
        assert!(p2.contains("这是最后一页"), "{p2}");

        assert!(snapshot_page(&lines, Some(3)).contains("没有第 3 页"));
        assert_eq!(snapshot_page(&lines, Some(0)), p1, "0 当第 1 页");

        // 一页装得下就不加页脚。
        let short = snapshot_page(&lines[..3], None);
        assert!(!short.contains("页"), "{short}");
    }

    /// 一个 a11y 节点（带 nodeId / 父子关系），测树形快照用。
    fn ax(id: &str, parent: Option<&str>, role: &str, name: &str, kids: &[&str]) -> Value {
        let mut n = json!({
            "nodeId": id,
            "role": { "value": role },
            "name": { "value": name },
            "childIds": kids,
        });
        if let Some(p) = parent {
            n["parentId"] = json!(p);
        }
        n
    }

    fn with_backend(mut n: Value, id: i64) -> Value {
        n["backendDOMNodeId"] = json!(id);
        n
    }

    fn with_props(mut n: Value, props: Value) -> Value {
        n["properties"] = props;
        n
    }

    /// 仿 TodoMVC：两条待办（一条勾上）、底部「4 items left」、一个按钮。
    /// 数组故意按层排（CDP 给的就是这样），输出要按树的顺序。
    fn todo_tree() -> Vec<Value> {
        let checked = |v: bool| json!([{ "name": "checked", "value": { "type": "tristate", "value": v.to_string() } }]);
        vec![
            ax("1", None, "RootWebArea", "TodoMVC", &["2", "3", "20"]),
            ax("2", Some("1"), "list", "", &["4", "5"]),
            ax("3", Some("1"), "contentinfo", "", &["10"]),
            with_backend(ax("4", Some("2"), "listitem", "", &["6", "7"]), 104),
            with_backend(ax("5", Some("2"), "listitem", "", &["8", "9"]), 105),
            ax("10", Some("3"), "generic", "", &["11", "12"]),
            with_backend(with_props(ax("6", Some("4"), "checkbox", "Toggle Todo", &[]), checked(true)), 106),
            with_backend(ax("7", Some("4"), "LabelText", "", &["14", "16"]), 107),
            with_backend(with_props(ax("8", Some("5"), "checkbox", "Toggle Todo", &[]), checked(false)), 108),
            with_backend(ax("9", Some("5"), "LabelText", "", &["15"]), 109),
            with_backend(ax("11", Some("10"), "strong", "", &["13"]), 111),
            ax("12", Some("10"), "StaticText", " items  left", &[]),
            ax("13", Some("11"), "StaticText", "4", &[]),
            ax("14", Some("7"), "StaticText", "写周报", &["17"]),
            ax("15", Some("9"), "StaticText", "买牛奶", &[]),
            // aria-hidden 的文字不能补进去。
            {
                let mut n = ax("16", Some("7"), "StaticText", "（隐藏）", &[]);
                n["ignored"] = json!(true);
                n
            },
            ax("17", Some("14"), "InlineTextBox", "写周报", &[]),
            with_backend(ax("20", Some("1"), "button", "Clear completed", &["21"]), 120),
            ax("21", Some("20"), "StaticText", "Clear completed", &[]),
        ]
    }

    /// 按树的顺序输出：每个勾选框紧跟着它那一项的文字，而不是十一行 listitem
    /// 挤在一起、后面再来一串 checkbox。
    #[test]
    fn 快照按树的顺序输出() {
        let (lines, _) = render_nodes(&todo_tree(), &HashMap::new());
        let got: Vec<&str> = lines.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(
            got,
            vec![
                "RootWebArea \"TodoMVC\"",
                "list",
                "[1] listitem",
                "[2] checkbox \"Toggle Todo\" (checked)",
                "[3] LabelText \"写周报\"",
                "[4] listitem",
                "[5] checkbox \"Toggle Todo\" (unchecked)",
                "[6] LabelText \"买牛奶\"",
                "contentinfo \"items left\"",
                "[7] strong \"4\"",
                "[8] button \"Clear completed\"",
            ]
        );
    }

    /// 结果消息用的标签不带状态：点之前的 unchecked 写进"已点击 …"只会误导。
    #[test]
    fn 编号标签不带状态() {
        let (_, refs) = render_nodes(&todo_tree(), &HashMap::new());
        assert_eq!(refs[&2].label, "checkbox \"Toggle Todo\"");
        assert_eq!(refs[&3].label, "LabelText \"写周报\"");
        assert_eq!(refs[&2].backend_id, 106);
        assert!(is_markable(&refs[&2].label));
    }

    /// 输入框、富文本里的文字是用户填的内容（可能是 `${env:…}` 填的密码），
    /// 不能经快照回到模型 —— 没有名字的输入框也不能拿它的值当名字。
    #[test]
    fn 快照不带输入框里的内容() {
        let nodes = vec![
            ax("1", None, "RootWebArea", "登录", &["2", "5"]),
            with_backend(ax("2", Some("1"), "textbox", "", &["3"]), 2),
            ax("3", Some("2"), "generic", "", &["4"]),
            ax("4", Some("3"), "StaticText", "s3cr3t-pass", &[]),
            ax("5", Some("1"), "paragraph", "", &["6", "8"]),
            with_props(
                ax("6", Some("5"), "generic", "", &["7"]),
                json!([{ "name": "editable", "value": { "type": "token", "value": "richtext" } }]),
            ),
            ax("7", Some("6"), "StaticText", "私密草稿", &[]),
            ax("8", Some("5"), "StaticText", "说明文字", &[]),
        ];
        let (lines, _) = render_nodes(&nodes, &HashMap::new());
        let text = snapshot_page(&lines, None);
        assert!(!text.contains("s3cr3t"), "{text}");
        assert!(!text.contains("私密草稿"), "{text}");
        assert!(text.contains("[1] textbox\n"), "{text}");
        assert!(text.contains("paragraph \"说明文字\""), "可编辑区域外的文字照常补：{text}");
    }

    /// 只写有用的状态；invalid=false 这类默认值不写。
    #[test]
    fn 快照行带上状态() {
        let props = json!([
            { "name": "expanded", "value": { "type": "booleanOrUndefined", "value": false } },
            { "name": "disabled", "value": { "type": "boolean", "value": true } },
            { "name": "invalid", "value": { "type": "token", "value": "false" } },
            { "name": "focusable", "value": { "type": "boolean", "value": true } },
        ]);
        let n = with_props(json!({ "role": { "value": "button" }, "name": { "value": "菜单" } }), props);
        assert_eq!(describe_node(&n).as_deref(), Some("button \"菜单\" (collapsed, disabled)"));

        let n = with_props(
            json!({ "role": { "value": "tab" }, "name": { "value": "设置" } }),
            json!([
                { "name": "selected", "value": { "type": "boolean", "value": true } },
                { "name": "invalid", "value": { "type": "token", "value": "spelling" } },
            ]),
        );
        assert_eq!(describe_node(&n).as_deref(), Some("tab \"设置\" (selected, invalid)"));
    }

    /// 长名字截断时必须标出来，短名字原样。
    #[test]
    fn 长元素名截断要标出来() {
        let long = "错".repeat(SNAPSHOT_NAME_CHARS + 20);
        let line = describe_node(&json!({ "role": { "value": "alert" }, "name": { "value": long } }))
            .expect("alert 要输出");
        assert!(line.contains(&format!("共 {} 字，已截断", SNAPSHOT_NAME_CHARS + 20)), "{line}");
        assert!(!line.contains(&long), "{line}");
        let short = describe_node(&json!({ "role": { "value": "button" }, "name": { "value": "好" } }));
        assert_eq!(short.as_deref(), Some("button \"好\""));
    }

    /// console 超量时留最新的，并说明丢了几条（页面里溢出的也算上）。
    #[test]
    fn console_留最新的并说明略去() {
        let lines: Vec<String> = (0..MAX_CONSOLE + 5).map(|i| format!("log: {i}")).collect();
        let out = newest_console(lines, 7);
        assert_eq!(out.len(), MAX_CONSOLE + 1, "提示一行 + 最新的 MAX_CONSOLE 条");
        assert!(out[0].contains("更早的 12 条已略去"), "{}", out[0]);
        assert_eq!(out[1], "log: 5");
        assert_eq!(out.last().map(String::as_str), Some(format!("log: {}", MAX_CONSOLE + 4).as_str()));

        let few = newest_console(vec!["error: x".into()], 0);
        assert_eq!(few, vec!["error: x".to_owned()], "没丢就不加提示");
    }

    /// 有几何的元素带上视口矩形，拿不到的留空而不是崩。
    ///
    /// `rect` 是给模型叠编号框、判断"要不要先滚动"用的。按 `backendDOMNodeId`
    /// 关联 —— iframe 内、`display:none` 的元素在几何表里没有条目，那时
    /// `rect` 必须是 `None`，而不是一个零矩形（零矩形会让框叠在左上角）。
    #[test]
    fn 编号元素带上几何() {
        let nodes = vec![
            json!({ "role": { "value": "button" }, "name": { "value": "提交" },
                    "backendDOMNodeId": 11 }),
            json!({ "role": { "value": "link" }, "name": { "value": "关于" },
                    "backendDOMNodeId": 99 }),
        ];
        let mut rects = HashMap::new();
        rects.insert(
            11_i64,
            Rect {
                x: 10.0,
                y: 20.0,
                w: 80.0,
                h: 30.0,
            },
        );
        // 99 号故意不给几何 —— iframe 内 / display:none 的形态。

        let (_text, refs) = render_nodes(&nodes, &rects);

        assert_eq!(
            refs[&1].rect,
            Some(Rect {
                x: 10.0,
                y: 20.0,
                w: 80.0,
                h: 30.0
            })
        );
        assert_eq!(refs[&2].rect, None, "拿不到几何的元素 rect 该是 None");
    }

    /// Set-of-Marks 只框可交互控件，容器角色不框。
    ///
    /// 框住 main / navigation 这类整块容器对"点哪个"没帮助，还会糊满画面、
    /// 和真正的控件框叠在一起。label 形如 `button "提交"`，取首词当角色。
    #[test]
    fn 可交互角色才叠框() {
        assert!(is_markable("button \"提交\""));
        assert!(is_markable("link \"帮助\""));
        assert!(is_markable("textbox \"邮箱\""));
        assert!(is_markable("checkbox"), "无名字的控件也要框");
        assert!(!is_markable("main"), "容器不叠框");
        assert!(!is_markable("navigation \"侧栏\""), "容器不叠框");
        assert!(!is_markable("heading \"标题\""), "标题不是可交互控件");
    }

    #[test]
    fn 功能键都有键码() {
        // 键码是 0 的功能键会"按了没反应"——事件送到了，默认行为不执行。
        for key in [
            "Enter",
            "Backspace",
            "Tab",
            "Escape",
            "ArrowLeft",
            "ArrowUp",
            "ArrowRight",
            "ArrowDown",
            "Delete",
            "Home",
            "End",
            "PageUp",
            "PageDown",
        ] {
            assert_ne!(key_code(key), 0, "{key} 缺键码");
        }
        assert_eq!(key_code("F13"), 0, "列表外的键不硬编");
    }

    /// 2× 的截图缩回 CSS 尺寸；给了内容高度就先裁掉下面多出来的部分。
    #[test]
    fn 截图缩到_1x_并按内容高度裁() {
        use base64::Engine as _;
        let src = image::RgbImage::from_pixel(1400, 1800, image::Rgb([30, 136, 229]));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(src)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("编码");
        let b64 = base64::engine::general_purpose::STANDARD.encode(png.into_inner());

        let size = |out: &str| {
            let bytes = base64::engine::general_purpose::STANDARD.decode(out).expect("base64");
            let img = image::load_from_memory(&bytes).expect("解码");
            (img.width(), img.height())
        };
        assert_eq!(size(&to_1x(&b64, true, 700, 900.0).expect("缩")), (700, 900));
        assert_eq!(size(&to_1x(&b64, false, 700, 400.0).expect("裁")), (700, 400));
    }
}
