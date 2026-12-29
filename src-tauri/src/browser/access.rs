//! 把浏览器子进程接到工具层的 [`BrowserAccess`]。
//!
//! # 一个会话一份，但进程是共享的
//!
//! 这个结构是**会话级**的：标签页清单、活动页、快照编号、面板画面都属于
//! 一个会话。底下那个 CEF 进程则是**全应用一个**，由 [`super::hub`] 管着。
//!
//! `[约束]` 标签页号不在这一层发。号由 hub 独占分配 —— 每个会话各发一套的话
//! 两个会话的"第一页"在子进程那边是同一个 browser，理由见 hub 的模块注释。
//!
//! # 惰性启动
//!
//! `[取舍]` 第一次真的用到才起进程。
//!
//! CEF 起来是六个进程、几百 MB 常驻。大多数会话根本不碰浏览器（改个后端、
//! 看个日志），为它们付这个代价不合理。代价是首次调用要多等一两秒 ——
//! 而那一次本来就要等页面加载，用户感知不到差别。
//!
//! 共享之后这个代价还摊薄了：第二个用到浏览器的会话不必再等一次冷启动，
//! 进程已经在跑了。
//!
//! # 谁负责关
//!
//! 进程活到应用退出，不再跟着会话走 —— 别的会话可能正用着它。会话结束时
//! 由 [`HostBrowser::close_all`] 把它名下的标签页在共享进程里关掉；光把
//! 这个结构 drop 掉是不够的，理由见那个方法。
//!
//! 每次调用后关掉的话，下一次又要付启动成本，而且页面状态（登录、滚动
//! 位置、SPA 的路由）全丢 —— 模型改完一次样式再截图会发现自己回到了首页。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use riot_protocol::browser::{
    Action, BLANK_PAGE, BrowserAccess, BrowserUnavailable, Command, CookieOp, InteractError,
    InterceptOp, MarkedView, Nav, NetQuery, ReplayOptions, TabId, Target, WaitCondition,
};
use riot_protocol::secret::{CapturedSecret, Secret, SecretSource};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::Instant;

use super::{Browser, Tab, ops};

/// 开一个标签页的等待上限。
///
/// 比进程启动那 30 秒短得多:进程已经在跑了，这里等的只是 CEF 建一个
/// browser —— 那是毫秒级的事。等太久的话，一次偶发失败会让"新建标签页"
/// 这个按钮僵住半分钟。
const TAB_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// 滚动手势里相邻两次输入最多隔多久还算"同一段"。见 [`Scrolling`]。
///
/// 面板按帧合并滚轮事件，连续滚动时每 16ms 左右来一次；鼠标滚轮一格一格
/// 慢慢拨则隔得远得多。100ms 把这两种分开。
const SCROLL_GAP: Duration = Duration::from_millis(100);

/// 连着来几次滚动输入才算"在持续滚"。见 [`Scrolling`]。
const SCROLL_STREAK: u32 = 3;

/// 滚动停下多久之后把清晰度补回来。
///
/// 短了的话触控板惯性滚动的尾巴上会来回切（事件越来越稀），长了则是停下
/// 之后画面糊着的时间。200ms 压在"刚好察觉不到在等"的边上。
const SCROLL_QUIET: Duration = Duration::from_millis(200);

/// 持续滚动时一帧的像素预算。见 [`motion_cast`]。
///
/// 实测（M4，60fps，Retina 上 700×900 的面板）一帧从 250 万像素降到这个数：
/// JPEG 从 237KB 到 95KB，抓帧 + 编码 + 传到宿主每帧少 5~6ms。面板那头
/// 解码、上屏的耗时同样跟着像素数走，但那一段在 webview 里，基准量不到。
const MOTION_PIXELS: f64 = 700_000.0;

/// 降清晰度至少要把边长缩到原来的 1/1.4（像素数减半）才值得切。
/// 省不到这么多的话，换来的只是停下时糊→清的那一下跳变。
const MOTION_MIN_SHRINK: f64 = 1.4;

/// 页面自己要求开页时，标签页总数的上限。见 [`HostBrowser::open_popup`]。
///
/// 只管这条路。用户点"新建标签页"和模型开页是明确的意图，不该被拦。
const POPUP_TAB_LIMIT: usize = 24;

/// 一帧画面。
///
/// `data` 是 JPEG 的**原始字节**。CDP 给的是 base64，在这一层就解掉 ——
/// Rust 里解一帧是微秒级；留给前端的话，几百 KB 的字符串要以 JSON 穿过
/// IPC、在 JS 主线程上 parse、再交给 `data:` URL 同步解码，每一步都压在
/// 那条同时要处理输入事件的线程上，帧率一高面板就卡。二进制的打包格式
/// 见 `browser_open`。
#[derive(Debug, Clone)]
pub struct Frame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 工具栏要显示的东西：当前地址，以及前进后退能不能按。
///
/// 三样一起回而不是分三个查询:它们来自同一次 `Page.getNavigationHistory`，
/// 拆开问不但多两次往返，还会撞上"地址已经变了但按钮还是上一页的状态"
/// 这种自己和自己打架的中间态。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavState {
    /// 页面真正所在的地址。空表示浏览器还没起来。
    pub url: String,
    pub can_back: bool,
    pub can_forward: bool,
}

/// 面板"取件"的结果：用户在面板里点中的那个元素。
///
/// `selector` 能直接喂给模型的定位（BrowserClick 等的 selector），
/// `description` 是给用户看的一句话（标签、id、类、截断的文字）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickResult {
    pub selector: String,
    pub description: String,
}

/// 面板转发过来的一次输入。
///
/// 坐标是**页面坐标**（相对视口左上角，CSS 像素）。面板负责把自己的
/// DOM 坐标换算过来 —— 它知道自己的缩放比例，这一层不知道。
///
/// `[约束]` `rename_all_fields` 不能省。容器上的 `rename_all` 只改**变体名**，
/// 变体里的字段照旧是 snake_case —— 于是前端发的 `deltaY` 对不上 `delta_y`，
/// 整条命令在 Tauri 解析参数的阶段就失败了。失败的现象是"滚轮转了没反应"：
/// 前端拿到的是一个 reject 的 Promise，宿主侧连日志都没有。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Input {
    /// 按下并抬起。合成一次完整点击，而不是让前端发两条 —— 中间要是
    /// 丢了一条，页面会停在"按住"状态，后续所有交互都不对。
    Click { x: f64, y: f64, button: String },
    /// 单独的按下 / 抬起。面板转发原生 mousedown/mouseup（而不只是合成的
    /// click），页面里才拖得动滑块、选得中文字。`click_count` 让双击选词、
    /// 三击选段成立。丢一条会停在按住态，但那是真实鼠标本来就有的风险，
    /// 换来的是完整的指针语义。
    Down {
        x: f64,
        y: f64,
        button: String,
        click_count: i64,
    },
    Up {
        x: f64,
        y: f64,
        button: String,
        click_count: i64,
    },
    /// 鼠标移动。`button` 是此刻**按着**的键（没按就不带）。
    ///
    /// `[约束]` 拖动期间必须带。Blink 收到一条"没按键"的移动会直接把
    /// 按下状态清掉（`MouseEventManager::HandleMouseDraggedEvent`），于是
    /// 按住拖动选字、拖滑块在第一下移动时就断了 —— 现象是"点得到、选不中"。
    /// 给模型用的 `ops::drag_between` 一直是带着的，面板转发也得带。
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
    },
    /// 滚轮。两个轴都要带。
    ///
    /// `[约束]` `delta_x` 不能丢。页面比视口宽是常态（面板通常只有半个
    /// 窗口宽，而多数站点的布局有个上千像素的最小宽度），横向滚不动的话
    /// 右边那一截内容永远看不到 —— 而且看起来像是页面被裁掉了，不像是
    /// 输入没送到。
    Scroll {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    },
    /// 输入文本。走 insertText 而不是逐字符 keyDown ——
    /// 中文、emoji 这些没有对应键码，逐字符发根本发不出来。
    Text { text: String },
    /// 输入法正在组字：`text` 是还没上屏的临时内容，空串表示取消。
    ///
    /// 只发最终结果也能用，但页面在整个打字过程中一个字都不显示 ——
    /// 带自动补全的搜索框会一直是空的，直到你按下回车。
    Compose { text: String },
    /// 功能键（Enter、Backspace、方向键之类）。
    Key { key: String },
}

/// 标签栏上的一页。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabInfo {
    pub id: TabId,
    /// 页面地址。空 = 停在空白页，也就是"新标签页"。
    pub url: String,
    /// 页面标题。加载完之前是空的 —— 那时候前端显示"新标签页"。
    pub title: String,
    pub can_back: bool,
    pub can_forward: bool,
}

/// 面板要显示的全部状态。
///
/// 标签栏和工具栏一起回:它们描述的是同一个时刻。分两条查询的话，切标签的
/// 瞬间会出现"标签栏已经高亮了新页、地址栏还是旧页"这种自己和自己打架的
/// 中间态。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelState {
    pub tabs: Vec<TabInfo>,
    /// 当前显示的那一页。没有标签页时是 0（不是合法的号）。
    pub active: TabId,
}

impl PanelState {
    /// 当前显示的那一页。
    ///
    /// 工具栏（地址、前进后退）读的就是这一条。让调用方各自在列表里按号找的
    /// 话，那段查找会在每个用到工具栏的地方重复一遍，而"没找到"的分支各写
    /// 各的 —— 这里统一回一个空的占位:什么都没打开时工具栏本该是空的。
    pub fn active_tab(&self) -> TabInfo {
        self.tabs
            .iter()
            .find(|t| t.id == self.active)
            .cloned()
            .unwrap_or_default()
    }
}

/// 标签页清单。
///
/// 号不在这里发 —— 那是 [`super::hub::BrowserHub`] 的事，见模块注释。
#[derive(Default)]
struct Tabs {
    /// 标签栏上的顺序。
    order: Vec<TabId>,
    /// 当前显示的那一页。0 = 一页都没有（0 不是合法的号）。
    active: TabId,
    /// 临时页：模型自己开的、用户还没看过的页。一轮结束时由
    /// [`HostBrowser::close_scratch`] 收掉。
    ///
    /// `[取舍]` 按"有没有上过屏"判，不另要模型声明用途。面板不会自己弹
    /// 出来（见 ShowBrowser），所以面板关着时模型开的页只可能是它自己在查
    /// 数据、渲染截图；面板开着时用户可能正跟着看，那一页就不算临时的。
    /// 上过一次屏就永久摘掉，之后面板关了也不回到临时。
    scratch: HashSet<TabId>,
}

/// 用户是不是正在面板里**持续**滚动。推流据此临时降清晰度。
///
/// `[取舍]` 滚动中按低分辨率出帧，停下再补一张清晰的。一帧从页面到面板
/// 要过抓帧、JPEG 编码、跨进程、解码，每一步的耗时都跟像素数走；滚动时
/// 整屏都在变，这条链的延迟就是"手动了、画面过一会儿才动"的那一截。
/// 而运动中的文字本来就看不清 —— 拿看不出来的清晰度换看得出来的跟手。
///
/// `[约束]` 只认用户的滚动输入，不看"页面是不是在出帧"。一个转圈的
/// 加载图标、一段自动播放的视频都会让页面一直出帧，按出帧判的话那种页面
/// 永远糊着。
///
/// `[约束]` 要连着来几次才算（[`SCROLL_STREAK`]）。鼠标滚轮慢慢拨是一格
/// 一停，每格都切一次的话画面是"糊一下、清一下"地闪 —— 那种滚法每一步
/// 都是停下来看的，要的恰恰是清晰。触控板和快速拨轮的事件是连着来的，
/// 第三次输入（三十几毫秒后）就进来了。
#[derive(Default)]
struct Scrolling {
    /// 最近一次滚动输入。
    last: Option<Instant>,
    /// 这一段里连着来了几次。
    streak: u32,
    /// 推流此刻是不是按低清晰度在出。
    low: bool,
}

impl Scrolling {
    /// 记一次滚动输入。回"该切到低清晰度了"—— 只在跨过门槛的那一次为真。
    fn note(&mut self, now: Instant) -> bool {
        let same = self
            .last
            .is_some_and(|l| now.saturating_duration_since(l) <= SCROLL_GAP);
        self.streak = if same { self.streak.saturating_add(1) } else { 1 };
        self.last = Some(now);
        if self.low || self.streak < SCROLL_STREAK {
            return false;
        }
        self.low = true;
        true
    }

    /// 什么时候算停下。没在低清晰度上就是 `None`。
    fn settles_at(&self) -> Option<Instant> {
        (self.low).then(|| self.last.map(|l| l + SCROLL_QUIET)).flatten()
    }

    /// 回到正常清晰度。
    fn settle(&mut self) {
        self.low = false;
        self.streak = 0;
    }
}

/// 最近一次快照的编号表连同它的元数据:是在哪个标签页拍的、当时的文档
/// 令牌（判断页面之后有没有重载）、以及编号 → 元素的映射。
type SnapRefs = (TabId, Option<f64>, HashMap<u32, ops::SnapRef>);

/// RAII 守卫：截图期间暂停把 screencast 帧画到面板上，离开作用域自动恢复。
struct PaintFreeze<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for PaintFreeze<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct HostBrowser {
    /// 指回自己。
    ///
    /// `[约束]` 事件循环那个 spawn 的任务需要它。浏览器进程会主动报事情
    /// （某一页关掉了、某个页面要开新标签页），处理这些要用到几乎整个
    /// `HostBrowser`（分号、清单、视口、画面出口），一个个 `Arc` 字段传
    /// 进去等于把这个结构拆散。用 `Weak` 而不是 `Arc`:任务持有强引用会让
    /// 会话结束后这个结构永远不释放，连着 CEF 那六个进程一起留下。
    me: Weak<Self>,
    /// 共享的浏览器进程。进程、profile、标签页号、事件路由都在它那边。
    hub: Arc<super::hub::BrowserHub>,
    /// 会话已经没了（[`Self::close_all`] 跑过）。
    ///
    /// `[约束]` 之后不能再开页。删会话和一次开页可能同时在飞：那次开页
    /// 要么还没发命令（这里拦住），要么正在等 `TabOpened`（等到之后看见
    /// 这个标志、把刚开出来的页关掉）。少了这一道，那一页就留在共享进程里
    /// 没人管 —— 和 `close_all` 要解决的是同一种孤儿，只是晚到了几十毫秒。
    closed: AtomicBool,
    /// 画面出口。面板打开时装上，关闭时摘掉。
    frames: Arc<Mutex<Option<mpsc::UnboundedSender<Frame>>>>,
    tabs: Mutex<Tabs>,
    /// 在等 `TabOpened` 的人。事件流收到就唤醒。
    opening: Arc<Mutex<HashMap<TabId, oneshot::Sender<()>>>>,
    /// 正在推画面的那一页。
    ///
    /// `[约束]` 帧必须按它过滤。切标签是"停旧的、开新的"两条 CDP 命令，
    /// 中间旧页还会再来几帧 —— 不过滤的话，那几帧会画在新标签上，看起来
    /// 像切换失灵或者切错了页。
    streaming: Arc<Mutex<Option<TabId>>>,
    /// 截图期间暂停向面板推帧（`Resize` 截整页或 `screenshot_marked` 叠红框时
    /// 避免面板闪烁）。用计数而不是 bool，允许嵌套保护。
    paint_frozen: std::sync::atomic::AtomicUsize,
    /// 面板最近一次报的视口。新开的标签页直接按它来。
    ///
    /// `[约束]` 必须记住。前端只在尺寸**变化**时才发 resize，而开新标签页
    /// 时尺寸没变 —— 新页于是停在子进程那个 1280×800 的初值上，切过去
    /// 第一眼是带黑边、缩小了的页面，还要等下一次拖动窗口才会纠正。
    view: Mutex<Option<(i32, i32, f32)>>,
    /// screencast JPEG 的物理像素上限 = 面板画面区 × 密度。
    ///
    /// `[约束]` 不能跟 `view` 绑死。Web 模式视口钉在 1280，面板可能只有
    /// 四百宽：按视口出的是 2560 宽的 JPEG，再缩进面板。编码晚一截，
    /// 滚动就有肉眼可见的延迟。模型截图走另一条（整页 PNG/JPEG），
    /// 不受这个上限影响。`None` = 还没收到面板尺寸，用兜底值。
    cast: Mutex<Option<(u32, u32)>>,
    /// 持续滚动时的推流上限（见 [`Scrolling`]、[`motion_cast`]）。`None` =
    /// 这块面板降了也省不了多少，滚动时不切。
    cast_low: Mutex<Option<(u32, u32)>>,
    /// 用户是不是正在持续滚动。
    ///
    /// 用 std 的锁：每次滚轮输入都要碰它，临界区只有几条赋值，不跨 await。
    scrolling: std::sync::Mutex<Scrolling>,
    /// 「没有页就开一页」这件事的互斥锁。
    ///
    /// `[约束]` 检查和创建之间不能有别人插进来。两个并发调用都看到"一页都
    /// 没有"的话，会各开一个 —— 现象是打开面板出现两个空标签页。
    ///
    /// 这在 dev 下是必然发生的:React 的 StrictMode 把 effect 跑两遍，
    /// `browser_open` 连着发两次。生产下少了那一层，但模型的工具和面板同时
    /// 启动是同一个形状的竞态。
    ///
    /// 不能拿 `tabs` 那把锁来兜:开页的过程本身要多次借它（分号、登记），
    /// 全程持有会自锁。
    ensuring: Mutex<()>,
    /// 最近一次快照发出去的元素编号。交互（点击、输入）拿编号来换元素。
    ///
    /// 记着"是在哪个标签页拍的":用户中途切了标签，旧编号指的是另一页
    /// 上的东西 —— 拿去点会点到坐标恰好重合的无关元素。`None` = 还没
    /// 拍过快照。
    ///
    /// 页面自己变了（脚本改 DOM、页内跳转）不主动清:backendDOMNodeId
    /// 跟着节点走，节点还在就照常能点；节点没了 CDP 会报错，那条错误
    /// 会被整形成"重新快照"的提示。
    /// 元组里的 `Option<f64>` 是拍快照那一刻的文档令牌（见 [`ops::document_token`]）。
    /// 交互时拿它和当前文档令牌比:不一致 = 页面在快照之后重载/跳转过，编号
    /// 指的是上一篇文档里的节点，直接提示重拍，而不是等 CDP 报一个费解的错。
    snap_refs: Mutex<Option<SnapRefs>>,
    /// 每个标签页累积的 CDP 事件（抓包、对话框、日志）。见 [`super::taps`]。
    ///
    /// `[约束]` 用 `Arc`:事件循环那个 spawn 的任务要长期持有它往里 `ingest`，
    /// 而工具走 `HostBrowser` 的方法读它 —— 两条路访问同一份状态，只能共享
    /// 所有权。和 `frames`/`streaming` 同一个道理。
    taps: Arc<Mutex<HashMap<TabId, super::taps::EventTaps>>>,
    /// 每个标签页的请求拦截规则。事件循环按它处理 `Fetch.requestPaused`。
    ///
    /// `[约束]` 同样 `Arc`:事件循环要读它来决定放行/拦截，工具要写它来加规则。
    /// 空表 = 没开拦截（那时 `Fetch` 是关的，根本不会有 requestPaused）。
    intercept: Arc<Mutex<HashMap<TabId, Vec<InterceptRule>>>>,
    /// 「页面要求开页」这件事的互斥锁。见 [`HostBrowser::open_popup`]。
    ///
    /// `[约束]` 数页数和开页之间不能有别人插进来。一个页面在 onload 里连开
    /// 几十个的时候，那几十个请求会同时到 —— 各自数一遍都看到"还没到上限"，
    /// 于是上限一条也没拦住。持锁串起来之后，第 25 个数到的是真实的 24。
    popping: Mutex<()>,
    /// 标签清单的变更通知出口。前端的工作台标签栏开着浏览器组时装上。
    ///
    /// `[约束]` 开页 / 关页 / 切页的**瞬间**要 ping 一声。页面标签渲染在
    /// 前端的统一标签栏上，只靠一秒一次的轮询对齐的话，点开新页要等下一拍
    /// 才在标签栏上冒出来 —— 而画面（帧流）是即时的，肉眼看得出谁先谁后。
    /// ping 不带内容:前端收到就重查一次 [`Self::state`]，这边不再算一份
    /// 状态塞进通知里，免得和轮询的回包互相乱序。
    tabs_watch: Mutex<Option<mpsc::UnboundedSender<()>>>,
}

/// 一条请求拦截规则:URL 含 `needle` 就执行 `action`。
#[derive(Clone)]
struct InterceptRule {
    needle: String,
    action: InterceptAction,
    /// 最近一次没能应用的原因（浏览器拒了我们的改法）。`list` 时报给模型。
    failure: Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Clone)]
enum InterceptAction {
    /// 直接失败（BlockedByClient）。
    Block,
    /// 伪造响应:给定状态码和响应体。
    Fulfill { status: u32, body: String },
    /// 改请求:设置/覆盖头、删除头、整段替换请求体，然后放行。
    Modify {
        set_headers: BTreeMap<String, String>,
        remove_headers: Vec<String>,
        body: Option<String>,
    },
}

impl HostBrowser {
    /// 直接回 `Arc`:hub 的路由表按弱引用记着"这一页归谁"（见 [`Self::me`]），
    /// 而那个引用只能在 `Arc` 建好的同时拿到。
    pub fn new(hub: Arc<super::hub::BrowserHub>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            hub,
            closed: AtomicBool::new(false),
            frames: Arc::default(),
            tabs: Mutex::default(),
            opening: Arc::default(),
            streaming: Arc::default(),
            paint_frozen: std::sync::atomic::AtomicUsize::new(0),
            view: Mutex::default(),
            cast: Mutex::default(),
            cast_low: Mutex::default(),
            scrolling: std::sync::Mutex::default(),
            ensuring: Mutex::default(),
            snap_refs: Mutex::default(),
            taps: Arc::default(),
            intercept: Arc::default(),
            popping: Mutex::default(),
            tabs_watch: Mutex::default(),
        })
    }

    /// 装上标签清单的变更通知出口。已有的直接替换 —— 订阅方只会有一个
    /// （工作台标签栏），旧通道属于它的上一次挂载。
    pub async fn watch_tabs(&self, tx: mpsc::UnboundedSender<()>) {
        *self.tabs_watch.lock().await = Some(tx);
    }

    /// 标签清单变了（开 / 关 / 切页）。发不出去说明前端那头已经没了，
    /// 顺手摘掉，别在每次变更时都对着空处扔。
    async fn ping_tabs(&self) {
        let mut slot = self.tabs_watch.lock().await;
        if let Some(tx) = slot.as_ref()
            && tx.send(()).is_err()
        {
            *slot = None;
        }
    }

    /// 当前活动的标签页；一个都没有就开一个。
    ///
    /// 面板上的每个动作都从这里拿页面。返回进程句柄和号，调用方自己拼
    /// [`Tab`] —— 借用关系让编译器盯着"句柄别比进程活得久"。
    async fn active(&self) -> Result<(Arc<Browser>, TabId), BrowserUnavailable> {
        let b = self.get().await?;
        // 先无锁看一眼。绝大多数调用都走这条 —— 已经有页了，不必去排队。
        if let Some(id) = self.current().await {
            return Ok((b, id));
        }
        // 真的要开页了才排队。见 `ensuring` 的说明:检查和创建之间放进别人，
        // 结果是两个空标签页。
        let _guard = self.ensuring.lock().await;
        if let Some(id) = self.current().await {
            return Ok((b, id));
        }
        // 这条路上开出来的页默认算临时：模型的工具先到就是模型开的；面板
        // 先到的话 start_screencast 紧接着就让它上屏，临时标记随即摘掉。
        let id = self.spawn_tab(&b, None, true, true).await?;
        Ok((b, id))
    }

    /// 当前活动页，一页都没有时是 `None`。
    async fn current(&self) -> Option<TabId> {
        let tabs = self.tabs.lock().await;
        (!tabs.order.is_empty()).then_some(tabs.active)
    }

    /// 开一个标签页并切过去。用户在面板上点「新建标签页」走这条。
    pub async fn open_tab(&self) -> Result<PanelState, BrowserUnavailable> {
        let b = self.get().await?;
        self.spawn_tab(&b, None, true, false).await?;
        self.state().await
    }

    /// 一轮结束 —— 关掉这一轮里模型开的、用户没看过的页（见 [`Tabs::scratch`]）。
    ///
    /// 不为这个起进程：没起来就没有页可关，崩过的那份清单已经由
    /// [`Self::forget_crashed`] 清掉了。
    pub async fn close_scratch(&self) {
        let Some(b) = self.live().await else {
            return;
        };
        let doomed: Vec<TabId> = {
            let tabs = self.tabs.lock().await;
            tabs.order
                .iter()
                .copied()
                .filter(|t| tabs.scratch.contains(t))
                .collect()
        };
        for tab in doomed {
            // 同 [`Self::close_tab`]：先摘再发，用户恰好同时点了关闭也不会
            // 发出第二条。
            if self.forget_tab(tab).await {
                let _ = b.send(&Command::CloseTab { tab });
            }
        }
    }

    /// 这一页上屏了，或者模型明说要交给用户（ShowBrowser、BrowserHandoff）。
    /// 从此不再是临时页。
    async fn keep(&self, tab: TabId) {
        self.tabs.lock().await.scratch.remove(&tab);
    }

    /// 关一个标签页。
    ///
    /// `[取舍]` 不等 `TabClosed`。CEF 的销毁要走一圈（渲染进程收尾、
    /// `on_before_close`），等在这里的话点关闭之后标签要过一两百毫秒才消失。
    /// 而这一层的清单是给界面看的，先摘掉就够。
    ///
    /// 关掉最后一页就是空清单，**不补新页**。面板据此把自己关掉 —— 和浏览器
    /// 关掉最后一个标签页等于关窗口是一个道理。补一页的话，那个关闭按钮
    /// 在只剩一页时会变成"清空当前页"，按下去什么都没发生。
    pub async fn close_tab(&self, tab: TabId) -> Result<PanelState, BrowserUnavailable> {
        let b = self.get().await?;
        // 先从清单里摘掉，再发关闭命令。反过来的话，快速连点两次都会看到它
        // 还在清单里，于是各发一条 CloseTab，第二条在子进程那边以
        // "标签页不存在"报错 —— 一条纯噪音的报错，而且指向的是用户刚刚
        // 正常关掉的那一页。摘掉这一步是持锁做的，第二次进来就什么都不做了。
        if self.forget_tab(tab).await {
            b.send(&Command::CloseTab { tab })
                .map_err(|e| BrowserUnavailable(e.to_string()))?;
        }
        self.state().await
    }

    /// 某一页没了 —— 把这一层记着的它全丢掉，画面挪到还活着的页上。
    ///
    /// `[约束]` 这条路必须能被浏览器进程触发，不能只在用户点关闭时走。页面
    /// 自己 `window.close()`、渲染进程崩掉、脚本开的那一页被关掉，都会让
    /// 一个号在子进程那边消失而这一层不知情 —— 而那个号很可能正是"当前页"。
    /// 之后每条命令都以"标签页不存在"被丢掉，每次 CDP 调用都要等满 30 秒:
    /// 面板卡死，地址栏空着，没有任何一条报错说得出"那一页已经没了"。
    /// hub 收到 [`riot_protocol::browser::Event::TabClosed`] 就调这里。
    ///
    /// 回"清单里本来有它没有"。不认识的号什么都不做 —— 同一页会被清两次
    /// （用户点关闭，然后子进程报 `TabClosed`），[`Self::close_tab`] 还靠
    /// 这个返回值判断该不该真的发关闭命令。
    pub(super) async fn forget_tab(&self, tab: TabId) -> bool {
        // 不走 `get()`:这条路是被事件驱动的，进程要是已经没了，为它再起一个
        // 完全说不通 —— 整份清单会由 [`Self::forget_crashed`] 一起清掉。
        let Some(b) = self.live().await else {
            return false;
        };

        let left = {
            let mut tabs = self.tabs.lock().await;
            let Some(at) = tabs.order.iter().position(|&t| t == tab) else {
                return false;
            };
            tabs.order.remove(at);
            tabs.scratch.remove(&tab);
            if tabs.active == tab {
                // 顶掉右边那个，没有右边就取左边 —— 和常见浏览器一致。
                tabs.active = tabs
                    .order
                    .get(at)
                    .or_else(|| tabs.order.last())
                    .copied()
                    .unwrap_or(0);
            }
            tabs.active
        };

        // 这些表都按标签页号存。留着不清是两件事:一是白占内存（抓包能攒到
        // 几 MB），二是号虽然不复用、但快照编号指向的节点已经跟着页面走了 ——
        // 拿旧编号去点会落在一个不存在的元素上。
        self.taps.lock().await.remove(&tab);
        self.intercept.lock().await.remove(&tab);
        {
            let mut refs = self.snap_refs.lock().await;
            if refs.as_ref().is_some_and(|(t, _, _)| *t == tab) {
                *refs = None;
            }
        }

        // 号从共享的路由表里摘掉。号不复用，所以之后不会再有人认领它 ——
        // 留着只是让这一页的延迟事件继续找到一个已经不管它的会话。
        self.hub.release_tab(tab).await;

        if left == 0 {
            // 没页了，画面也就没有出处。不摘掉的话，下次开页时 stream()
            // 会以为旧页还在推，先对一个已经关掉的页面发 stopScreencast。
            *self.streaming.lock().await = None;
        } else {
            self.stream(&b, left).await;
        }
        self.ping_tabs().await;
        true
    }

    /// 进程崩了 —— 把这一层记着的、属于它的东西全丢掉。
    ///
    /// [`Self::forget_tab`] 的整份版本。由 hub 在重开之前对**每一个**挂着的
    /// 会话调用一遍：崩的是共享进程，所有会话的标签页都跟着没了，而别的
    /// 会话什么都没做、更不会自己发现这件事。
    ///
    /// `[约束]` 标签页清单必须清空。那些号在新进程里一个都不存在，留着的话
    /// 面板会显示一排幻影标签，而发给它们的每条命令都在子进程那边以
    /// "标签页不存在"被丢掉 —— 和 [`Self::forget_tab`] 文档里说的是同一种
    /// 卡死，只是这次整份清单都是死的。
    ///
    /// `[约束]` 不能碰 `view`。它记的是**面板**的尺寸，和进程没关系 ——
    /// 清掉的话，重开后的第一页会停在子进程那个 1280×800 的初值上（前端只在
    /// 尺寸变化时才发 resize，而崩溃前后面板尺寸没变），画面带黑边、字被缩小，
    /// 一直到用户拖一下窗口才纠正。见 [`Self::view`]。
    ///
    /// 同理不碰 `frames`:面板还开着，画面出口照旧有效。新页开出来时
    /// [`Self::stream`] 会照它把 screencast 接上，画面自己就回来了。
    pub(super) async fn forget_crashed(&self) {
        {
            let mut tabs = self.tabs.lock().await;
            tabs.order.clear();
            tabs.scratch.clear();
            tabs.active = 0;
        }
        // 等 `TabOpened` 的人永远等不到了 —— 那条事件本该由旧进程的事件流
        // 送来。drop 掉唤醒端让它们立刻拿到"浏览器进程退出了"，而不是各自
        // 等满 10 秒（见 [`Self::spawn_tab`] 里那个 `Ok(Err(_))` 分支）。
        self.opening.lock().await.clear();
        // 画面没有出处了。不清的话，重开后第一次 [`Self::stream`] 会先对
        // 一个属于死进程的号发 stopScreencast。
        *self.streaming.lock().await = None;
        self.taps.lock().await.clear();
        self.intercept.lock().await.clear();
        *self.snap_refs.lock().await = None;
        self.ping_tabs().await;
    }

    /// 会话没了 —— 关掉它名下所有标签页，把这一层记着的东西全清掉。
    ///
    /// `[约束]` 删会话必须调这个，不能只把句柄 drop 掉。进程是全应用共享的，
    /// 句柄消失不会带走任何东西：那些 CEF browser 会留在进程里，每个几十 MB、
    /// 页面脚本照跑；面板要是还开着，screencast 也不会停 —— hub 对帧的 ack
    /// 是无条件的（在查归属之前就做了），于是一个没人看的页面会一直以几十帧
    /// 每秒编 JPEG、被 ack、被丢掉，直到应用退出。
    ///
    /// 改成共享进程之前不需要这一步：会话独占进程，句柄一 drop 整棵进程树就
    /// 被 `kill_on_drop` 收掉了。共享之后"进程死了页就没了"这条兜底不存在了，
    /// 关页得自己做。
    ///
    /// 不等 `TabClosed`。CEF 的销毁要走一圈，而这个会话已经不存在了，没有人
    /// 需要知道它什么时候关完 —— 路由在这里就摘掉，之后到达的 `TabClosed`
    /// 找不到归属，被 hub 静默丢掉，正是想要的。
    ///
    /// 幂等。`closed` 标志同时挡住之后的开页，见它的说明。
    pub async fn close_all(&self) {
        self.closed.store(true, Ordering::Release);

        let order = {
            let mut tabs = self.tabs.lock().await;
            tabs.active = 0;
            tabs.scratch.clear();
            std::mem::take(&mut tabs.order)
        };
        // 画面出口先摘：此后哪怕还漏进一帧也没人画。
        *self.frames.lock().await = None;
        *self.streaming.lock().await = None;
        // `opening` 刻意不清。正在等 `TabOpened` 的那次开页要自己等到结果，
        // 才知道那一页到底开出来没有 —— 开出来了它会看见 `closed` 然后自己
        // 关掉（见 [`Self::spawn_tab`]）。这里把等待者丢掉的话它立刻拿到
        // "进程退出了"，而页可能正好在下一毫秒开出来，没人收。
        self.taps.lock().await.clear();
        self.intercept.lock().await.clear();
        *self.snap_refs.lock().await = None;

        let live = self.live().await;
        for tab in order {
            self.hub.release_tab(tab).await;
            // 进程已经不在就没有页要关。在的话发关闭命令 —— 发不出去（进程
            // 正好在这一刻退出）也不算错，那些页跟着进程一起没了。
            if let Some(b) = &live {
                let _ = b.send(&Command::CloseTab { tab });
            }
        }
    }

    /// 页面自己要求开一页（`target="_blank"`、`window.open()`）。
    ///
    /// 浏览器进程只报告，开页在这里做 —— 标签页号由宿主分配，见
    /// [`riot_protocol::browser::Event::PopupRequested`]。新页归发起它的那个会话（hub 按 `source`
    /// 路由过来），和"在当前窗口里点开一个链接"是同一件事。
    pub(super) async fn open_popup(&self, source: TabId, url: &str, background: bool) {
        let Some(b) = self.live().await else {
            return;
        };

        // `[约束]` 要有上限，而且数页数和开页要在同一次持锁里做完 ——
        // 见 [`Self::popping`]。开一页就是一个完整的 CEF browser（几十 MB
        // 常驻），而这一整条路是页面上的脚本触发的 —— 广告页在 onload 里
        // 连开几十个不是假想。上限之外只记一条日志:这正是浏览器拦弹窗的
        // 做法，而用户看得见标签栏，知道自己开了多少页。
        let _guard = self.popping.lock().await;
        let full = self.tabs.lock().await.order.len() >= POPUP_TAB_LIMIT;
        if full {
            tracing::warn!(source, url, "标签页已达 {POPUP_TAB_LIMIT} 上限，这一页不开");
            return;
        }

        // 临时页里点出来的还是临时的；用户看着的页里点出来的（含 cmd 点开的
        // 后台页）归用户 —— 它没上过屏，但那是用户自己要开的。
        let scratch = self.tabs.lock().await.scratch.contains(&source);
        let id = match self.spawn_tab(&b, Some(source), !background, scratch).await {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(error = %e, source, url, "页面要求开的标签页没开成");
                return;
            }
        };

        // 空地址就是 `window.open()` 没给地址，新页停在空白页上正是对的。
        if url.is_empty() {
            return;
        }
        // 走 `Command::Navigate` 而不是 `ops::navigate`:后者要等
        // `readyState` 到 complete（最多 20 秒）。这里没人在等结果 ——
        // 用户要的是"标签页立刻出现、然后自己转起来"，和真实浏览器一样。
        if let Err(e) = b.send(&Command::Navigate {
            tab: id,
            url: url.to_owned(),
        }) {
            tracing::warn!(error = %e, tab = id, url, "新标签页导航失败");
        }
    }

    /// 切到某个标签页。
    pub async fn select_tab(&self, tab: TabId) -> Result<PanelState, BrowserUnavailable> {
        let b = self.get().await?;
        {
            let mut tabs = self.tabs.lock().await;
            if !tabs.order.contains(&tab) {
                return Err(BrowserUnavailable(format!("tab {tab} does not exist")));
            }
            tabs.active = tab;
        }
        self.stream(&b, tab).await;
        // 模型切页时（Nav::SelectTab）前端不知情 —— ping 让标签栏的高亮
        // 立刻跟上。面板自己切页走的也是这条，重查一次无妨。
        self.ping_tabs().await;
        self.state().await
    }

    /// 标签栏 + 工具栏要显示的东西。
    ///
    /// `[约束]` 不能为了回答这个把浏览器起起来。面板每秒问一次，而这条命令
    /// 在浏览器还没起来的时候也会被问到（面板刚挂上、screencast 还在启动）
    /// —— 那时候起进程等于把「惰性启动」这个取舍作废掉。崩掉之后同理:重开
    /// 由真实动作驱动（用户点一下面板、模型调一次工具），不由这条每秒一次的
    /// 轮询驱动 —— 否则一个起不来的浏览器会变成每秒一次的 spawn 风暴。
    ///
    /// 于是崩掉之后这里回的是空清单，和"还没起来"同一个形状 —— 面板据此
    /// 显示那个「正在启动」的占位标签，而不是一排点不动的幻影标签页。
    pub async fn state(&self) -> Result<PanelState, BrowserUnavailable> {
        let Some(b) = self.live().await else {
            return Ok(PanelState::default());
        };
        let (order, active) = {
            let tabs = self.tabs.lock().await;
            (tabs.order.clone(), tabs.active)
        };

        // 一页一次往返。看着浪费，但一次是几十字节、几毫秒，而面板同时
        // 在收十几帧 JPEG —— 在那个背景噪音里量不出来。标签页也就几个。
        let mut infos = Vec::with_capacity(order.len());
        for id in order {
            let tab = Tab { browser: &b, id };
            let info = match history(tab).await {
                Ok((entries, index)) => info_at(id, &entries, index),
                // 问不到就给个只有号的占位。页面正在换文档时会这样，
                // 而让整条查询失败会连带把标签栏清空。
                Err(_) => TabInfo {
                    id,
                    ..TabInfo::default()
                },
            };
            infos.push(info);
        }
        Ok(PanelState {
            tabs: infos,
            active,
        })
    }

    /// 真的开一个标签页:发命令、等它就绪、装 console 钩子、切过去。
    ///
    /// `after` 是把新页插在谁的右边，`None` 是排到最后。`focus` 决定要不要
    /// 切过去 —— 一页都没有时它不起作用，那一页必然是当前页。`scratch` 见
    /// [`Tabs::scratch`]；随后上屏的话 [`Self::stream`] 会把它摘掉。
    async fn spawn_tab(
        &self,
        b: &Arc<Browser>,
        after: Option<TabId>,
        focus: bool,
        scratch: bool,
    ) -> Result<TabId, BrowserUnavailable> {
        // 会话已经删了就别开。拿着一个刚从表里摘掉的句柄进来的调用（前端的
        // 最后一次轮询、还在飞的工具调用）会走到这里 —— 开出来的页没人管。
        if self.closed.load(Ordering::Acquire) {
            return Err(BrowserUnavailable("session is closed".into()));
        }

        // 号和路由一起领。`[约束]` 这一步必须在发 `OpenTab` **之前** ——
        // 号是全应用共享的（见 hub 的模块注释），而登记路由晚一步的话，
        // `TabOpened` 可能先到、找不到归属被丢掉，于是下面永远等不到它。
        let id = self.hub.claim_tab(self.me.clone()).await;

        // 登记等待者同理要在发命令之前，理由一样：表现是"新建标签页转半天
        // 然后失败"。
        let (tx, rx) = oneshot::channel();
        self.opening.lock().await.insert(id, tx);
        if let Err(e) = b.send(&Command::OpenTab { tab: id }) {
            self.opening.lock().await.remove(&id);
            self.hub.release_tab(id).await;
            return Err(BrowserUnavailable(e.to_string()));
        }
        let opened = tokio::time::timeout(TAB_OPEN_TIMEOUT, rx).await;
        self.opening.lock().await.remove(&id);
        let failed = match opened {
            Ok(Ok(())) => None,
            Ok(Err(_)) => Some("browser process exited".to_owned()),
            Err(_) => Some(format!("标签页 {TAB_OPEN_TIMEOUT:?} 内没有就绪")),
        };
        if let Some(why) = failed {
            // 这个号已经判定为"没开成"，路由要撤掉 —— 留着的话，之后万一
            // 真的到达的事件会落在一个清单里根本没有这一页的会话上。
            self.hub.release_tab(id).await;
            return Err(BrowserUnavailable(why));
        }

        // 等的这段时间里会话被删了。页已经在 CEF 那边开出来了（`TabOpened`
        // 刚到），而 `close_all` 那时清单里还没有它 —— 这里不收尸就没人收。
        if self.closed.load(Ordering::Acquire) {
            let _ = b.send(&Command::CloseTab { tab: id });
            self.hub.release_tab(id).await;
            return Err(BrowserUnavailable("session is closed".into()));
        }

        let tab = Tab { browser: b, id };

        // console 钩子是**每个页面**一份 —— 它注入的是这个页面的 document。
        // 只在进程启动时装一次的话，后开的标签页 console 工具永远返回空。
        if let Err(e) = ops::install_console_hook(tab).await {
            tracing::warn!(error = %e, tab = id, "装 console 钩子失败，console 工具会返回空");
        }

        let show = {
            // `[约束]` 入列和补视口要在同一次持锁里做完，而且锁的顺序是
            // tabs → view（[`Self::resize`] 也是这个顺序，反过来就会死锁）。
            //
            // 拆开的话中间会漏进一个 resize:它那时候看不到这一页（还没入列），
            // 而这里也还没读到它写下的尺寸 —— 两边都以为对方会管，于是首个
            // 标签页停在子进程那个 1280×800 的初值上，画面带黑边、字被缩小，
            // 一直到用户拖一下窗口才纠正。
            let mut tabs = self.tabs.lock().await;
            let at = after
                .and_then(|src| tabs.order.iter().position(|&t| t == src))
                .map_or(tabs.order.len(), |i| i + 1);
            tabs.order.insert(at, id);
            if scratch {
                tabs.scratch.insert(id);
            }
            // 一页都没有时必须切过去:`active` 那时是 0，那不是个合法的号，
            // 留着它面板会以为"有一页但问不出它的地址"。
            let show = focus || tabs.order.len() == 1;
            if show {
                tabs.active = id;
            }
            if let Some((width, height, scale)) = *self.view.lock().await {
                let _ = b.send(&Command::Resize {
                    tab: id,
                    width,
                    height,
                    scale,
                });
            }
            show
        };
        // 后台页不抢画面。抢了的话 cmd 点链接会让面板跳到新页上，
        // 而"在后台开"这个动作的全部意义就是不打断当前这一页。
        if show {
            self.stream(b, id).await;
        } else {
            // 开在后台的页一出生就按后台的节奏走，不等它先满帧率跑一阵。
            let _ = b.send(&Command::Pace {
                tab: id,
                background: true,
            });
        }
        self.ping_tabs().await;
        Ok(id)
    }

    /// 当前页换成了 `tab`：它回到满帧率，原来那一页降到后台节奏。
    ///
    /// 见 [`Command::Pace`]。"当前页"按 `streaming` 认 —— 面板关着时它记的
    /// 也是"该推哪一页"，正好是会话的活动页。面板关着也照样调：模型的工具
    /// 作用在活动页上，它得是一张正常出帧的页面。
    ///
    /// `[约束]` 要在 [`Self::stream`] 改写 `streaming` **之前**调，否则
    /// 看不到原来是哪一页。
    async fn pace(&self, b: &Arc<Browser>, tab: TabId) {
        let prev = *self.streaming.lock().await;
        if prev == Some(tab) {
            return;
        }
        // 原来那一页可能正是刚关掉的（关页之后顺位接替走的也是这条路）。
        // 对一个已经不在的号发命令，子进程会报一条"标签页不存在"的噪音。
        if let Some(old) = prev
            && self.tabs.lock().await.order.contains(&old)
        {
            let _ = b.send(&Command::Pace {
                tab: old,
                background: true,
            });
        }
        let _ = b.send(&Command::Pace {
            tab,
            background: false,
        });
    }

    /// 把画面切到某一页。面板没开着就什么都不做。
    async fn stream(&self, b: &Arc<Browser>, tab: TabId) {
        self.pace(b, tab).await;
        if self.frames.lock().await.is_none() {
            // 没人看。记下该推哪页，等面板打开时再真的开 —— 那时候
            // start_screencast 会照这个值开。
            *self.streaming.lock().await = Some(tab);
            return;
        }

        // 面板开着，这一页就上屏了。
        self.keep(tab).await;
        let mut cur = self.streaming.lock().await;
        if let Some(old) = *cur
            && old != tab
        {
            // 停不掉也继续。旧页可能已经关了，而那时候"停"本来就没意义。
            let _ = b
                .cdp(old, "Page.stopScreencast", serde_json::json!({}))
                .await;
        }
        *cur = Some(tab);
        let params = screencast_params(self.cast_now().await);
        if let Err(e) = b.cdp(tab, "Page.startScreencast", params).await {
            tracing::warn!(error = %e, tab, "开 screencast 失败");
        }
    }

    /// 开始把画面推到 `sink`。
    ///
    /// `[取舍]` 用 CDP 的 screencast 而不是自己搬 OSR 的像素。
    ///
    /// OSR 给的是 1280×800 的 BGRA，一帧 4MB；screencast 给的是 JPEG，
    /// 同样内容一帧一两百 KB —— 小二十倍，而且编码由 Chromium 做，
    /// 我们连共享内存都不用碰。代价是有损压缩，但面板是给人看的，
    /// 模型要看完整页面时走 BrowserScreenshot（那条是整页、按 CSS 像素出图）。
    pub async fn start_screencast(
        &self,
        sink: mpsc::UnboundedSender<Frame>,
    ) -> Result<(), BrowserUnavailable> {
        let (b, tab) = self.active().await?;
        self.keep(tab).await;
        *self.frames.lock().await = Some(sink);
        *self.streaming.lock().await = Some(tab);
        b.cdp(
            tab,
            "Page.startScreencast",
            screencast_params(self.cast_now().await),
        )
        .await
        .map_err(|e| BrowserUnavailable(e.to_string()))?;
        Ok(())
    }

    /// 让正在推的那一页立刻再出一帧。
    ///
    /// screencast 只在页面有变化时出帧：推流已经在跑、又有一个新观看者
    /// 挂上来（手机端重连、桌面之外再开一个网页），静态页面上它会一直
    /// 黑着。CDP 没有"再给一帧"的命令，但对同一页 stop 再 start 会开一个新
    /// 会话并马上吐出一帧（见 [`stop_for_restart`]），`set_viewport` 改推流
    /// 上限时用的也是这一招。没在推（面板没开、浏览器没起）就什么都不做。
    pub async fn refresh_screencast(&self) {
        if self.frames.lock().await.is_none() {
            return;
        }
        let Some(b) = self.live().await else {
            return;
        };
        let Some(tab) = *self.streaming.lock().await else {
            return;
        };
        let params = screencast_params(self.cast_now().await);
        stop_for_restart(&b, tab);
        if let Err(e) = b.cdp(tab, "Page.startScreencast", params).await {
            tracing::warn!(error = %e, tab, "补发一帧失败");
        }
    }

    /// 视口跟着面板的尺寸走。
    ///
    /// `[约束]` 视口不能钉死在子进程那个 1280×800 的初值。画面是按帧的原始
    /// 比例等比缩放后铺进面板的，比例对不上时短的那一边两侧会空出来 ——
    /// 面板越窄空得越多，1280×800 的帧塞进一块竖着的面板，上下各能留出
    /// 两百多像素的黑边。而且缩小之后页面里 16px 的字只剩九个像素高。
    ///
    /// 走 CEF 的 `was_resized` 而不是 CDP 的 `Emulation.setDeviceMetricsOverride`：
    /// 离屏渲染的画布尺寸本来就由宿主给的 `view_rect` 决定，改视口就是改
    /// 那个矩形。用 emulation 的话是让渲染进程在一块尺寸不符的画布上按另一个
    /// 尺寸排版，两套尺寸对不齐时点击坐标会整体偏。
    ///
    /// `[取舍]` 面板关掉之后不还原尺寸。还原听起来更干净 —— 没人看的时候
    /// 回到标准桌面视口，模型的截图不受用户窗口宽度影响。但关闭和重新打开
    /// 是两条独立的异步命令，快速开关时"还原"可能压在"新尺寸"后面落地，
    /// 于是面板一打开就是带黑边的，而且不会再有第二次尺寸变化来纠正它。
    /// 拿这个换一个模型基本感知不到的差别不值得:它要精确内容时走的是
    /// `captureBeyondViewport` 的整页截图，本来就不受视口高度限制。
    /// `scale` 是面板所在屏幕的像素密度（Retina 上是 2）。
    ///
    /// `[约束]` 它必须由面板给，不能在这一层猜。同一台机器上外接屏和内置屏
    /// 的密度常常不一样，而窗口在哪块屏上只有前端知道 —— 猜错的方向要么是
    /// 糊（按 1 出、按 2 铺），要么是白烧四倍的编码和带宽。
    /// `[取舍]` 尺寸发给**所有**标签页，不只当前那个。
    ///
    /// 后台页也重排一遍是白做的功（几毫秒，而且拖动时面板那头有节流），但省下这一步
    /// 的代价是切过去的第一眼:那一页还按旧尺寸渲染，画面带黑边、字被缩小，
    /// 要等下一次拖动窗口才纠正。
    pub async fn resize(
        &self,
        width: i32,
        height: i32,
        scale: f32,
    ) -> Result<(), BrowserUnavailable> {
        // 测试和旧调用没画面区尺寸：按视口出，行为与改之前一致。
        self.resize_view(width, height, scale, width, height).await
    }

    /// `view_w` / `view_h` 是面板画面区的 CSS 像素。screencast 按它 × 密度
    /// 封顶，页面视口仍是 `width` × `height`（Web 模式的 1280）。
    ///
    /// `scale` 是屏幕密度；页面实际按多大密度渲染由 [`render_scale`] 折算
    /// （画面被缩小显示时用不着满密度），推流上限仍按屏幕密度算。
    pub async fn resize_view(
        &self,
        width: i32,
        height: i32,
        scale: f32,
        view_w: i32,
        view_h: i32,
    ) -> Result<(), BrowserUnavailable> {
        let b = self.get().await?;
        let cast = cast_size(view_w, view_h, scale);
        let screen = scale;
        let scale = render_scale(width, height, scale, view_w, view_h);
        let low = motion_cast(width, height, scale, cast, screen);
        let changed = {
            // 锁的顺序必须是 tabs → view，和 spawn_tab 一致 —— 反过来会死锁。
            // 两者都持着 tabs 做完"记下尺寸"和"发给已有的页"，正在创建的那一页
            // 才不会两头落空，见 spawn_tab 末尾的说明。
            let tabs = self.tabs.lock().await;
            *self.view.lock().await = Some((width, height, scale));
            let old = *self.cast.lock().await;
            *self.cast.lock().await = Some(cast);
            *self.cast_low.lock().await = low;
            for &tab in &tabs.order {
                b.send(&Command::Resize {
                    tab,
                    width,
                    height,
                    scale,
                })
                .map_err(|e| BrowserUnavailable(e.to_string()))?;
            }
            old != Some(cast)
        };
        let recast = changed && self.frames.lock().await.is_some();
        // 推流上限变了要重开 screencast，否则 Web 模式一直按 2560 宽出
        // JPEG。CDP 没有"改参数"，只能 stop 再 start（见 stop_for_restart）。
        if recast && let Some(tab) = *self.streaming.lock().await {
            let params = screencast_params(self.cast_now().await);
            stop_for_restart(&b, tab);
            let _ = b.cdp(tab, "Page.startScreencast", params).await;
        }
        Ok(())
    }

    /// 静止时的推流上限：面板的物理像素。
    async fn cast_max(&self) -> (u32, u32) {
        self.cast.lock().await.unwrap_or(CAST_FALLBACK)
    }

    /// 此刻该按多大推流：持续滚动中用低清晰度的上限，否则是 [`Self::cast_max`]。
    ///
    /// 开推流、切页、补帧、改尺寸都走这一个，滚动中途发生这些事才不会把
    /// 清晰度悄悄切回去（或者停下之后忘了切回来）。
    async fn cast_now(&self) -> (u32, u32) {
        let low = self
            .scrolling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .low;
        if low && let Some(low) = *self.cast_low.lock().await {
            return low;
        }
        self.cast_max().await
    }

    /// 面板上来了一次滚动输入。持续滚起来之后把推流降到低清晰度，并安排
    /// 停下之后补回来。见 [`Scrolling`]。
    async fn note_scroll(&self, b: &Arc<Browser>) {
        let enter = self
            .scrolling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .note(Instant::now());
        if !enter {
            return;
        }
        // 没人看、或者这块面板降了也省不了多少：标记撤回，什么都不切。
        let low = *self.cast_low.lock().await;
        let watching = self.frames.lock().await.is_some();
        let tab = *self.streaming.lock().await;
        let (Some(low), true, Some(tab)) = (low, watching, tab) else {
            self.scrolling
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .settle();
            return;
        };
        // stop 再 start 换成低清晰度的参数（和改面板尺寸时是同一招，见
        // stop_for_restart）。不等响应：这两条排在滚轮事件前面，等它们就是
        // 让滚动晚一拍。
        stop_for_restart(b, tab);
        let _ = b.cdp_no_wait(tab, "Page.startScreencast", screencast_params(low));

        // 停下之后补清晰度。每次醒来看一眼最近一次输入：手势还在继续就
        // 接着睡到新的期限，不为每次输入各起一个任务。
        let me = self.me.clone();
        tokio::spawn(async move {
            loop {
                let Some(host) = me.upgrade() else { return };
                let due = host
                    .scrolling
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .settles_at();
                match due {
                    Some(due) if Instant::now() < due => {
                        drop(host);
                        tokio::time::sleep_until(due).await;
                    }
                    _ => {
                        host.settle_scroll().await;
                        return;
                    }
                }
            }
        });
    }

    /// 滚动停下了：推流回到面板的物理像素，页面立刻补一张清晰的帧。
    ///
    /// `[约束]` 标记无论如何都要清。面板在滚动中途关掉、浏览器恰好崩了，
    /// 这里都发不出命令 —— 标记留着的话，下一次开推流会一直按低清晰度出，
    /// 而没有任何东西再来把它切回去。
    async fn settle_scroll(&self) {
        self.scrolling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .settle();
        if self.frames.lock().await.is_none() {
            return;
        }
        let Some(b) = self.live().await else {
            return;
        };
        let Some(tab) = *self.streaming.lock().await else {
            return;
        };
        // stop 再 start 会马上吐出一帧（见 stop_for_restart），页面这时已经
        // 不动了也能拿到那张清晰的。
        let params = screencast_params(self.cast_max().await);
        stop_for_restart(&b, tab);
        let _ = b.cdp_no_wait(tab, "Page.startScreencast", params);
    }

    /// 面板"取件"：把面板里的一个坐标命中测试成元素的选择器 + 描述。
    ///
    /// 给"用户在面板里点一个元素、交给模型改它"用 —— 用户比划一下就把
    /// 可见元素落成一个 selector，省得用文字跟模型解释"左上角那个蓝按钮"。
    /// 坐标是视口 CSS 坐标（和 [`Self::send_input`] 同一套）。点不到返回 `None`。
    pub async fn pick_at(&self, x: f64, y: f64) -> Result<Option<PickResult>, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        Ok(ops::pick_at(Tab { browser: &b, id }, x, y)
            .await
            .map(|(selector, description)| PickResult {
                selector,
                description,
            }))
    }

    /// 页面里当前选中的文本。没选就是空串。
    ///
    /// 面板的"复制"靠它：页面在另一个进程里渲染，⌘C 落在面板的 webview
    /// 上，得把选区文本取回来写进**面板这一侧**的剪贴板 —— 网页版远程
    /// 用手机看的时候，宿主机的剪贴板对用户毫无意义。
    pub async fn selection_text(&self) -> Result<String, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        ops::selection_text(Tab { browser: &b, id })
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))
    }

    /// 取件模式的悬停高亮:把蓝框移到光标下的元素上。高频调用（跟着
    /// 鼠标动），前端做了节流。
    pub async fn pick_hover(&self, x: f64, y: f64) -> Result<(), BrowserUnavailable> {
        let (b, id) = self.active().await?;
        ops::pick_hover(Tab { browser: &b, id }, x, y).await;
        Ok(())
    }

    /// 撤掉悬停高亮。用 `live()` 不 `active()` —— 只是清理，没有页面就没有
    /// 要清的东西，别为此把浏览器起起来。
    pub async fn pick_clear(&self) {
        if let Some(b) = self.live().await {
            let id = self.tabs.lock().await.active;
            ops::pick_clear(Tab { browser: &b, id }).await;
        }
    }

    /// 把面板上的一次输入打到页面里。
    ///
    /// `[取舍]` 走 CDP 的 `Input.*` 而不是在页面里合成 DOM 事件。
    ///
    /// 合成事件（`element.dispatchEvent(new MouseEvent(...))`）拿不到
    /// `isTrusted`，很多库会忽略它；也走不通原生控件（`<select>` 的下拉、
    /// 文件选择、拖拽）。`Input.*` 是从浏览器输入栈的顶端进去的，页面
    /// 分辨不出和真人操作的区别。
    pub async fn send_input(&self, input: Input) -> Result<(), BrowserUnavailable> {
        let (b, tab) = self.active().await?;
        if matches!(input, Input::Scroll { .. }) {
            self.note_scroll(&b).await;
        }
        let calls: Vec<(&str, serde_json::Value)> = match input {
            Input::Click { x, y, button } => vec![
                (
                    "Input.dispatchMouseEvent",
                    serde_json::json!({
                        "type": "mousePressed", "x": x, "y": y,
                        "button": button, "clickCount": 1,
                    }),
                ),
                (
                    "Input.dispatchMouseEvent",
                    serde_json::json!({
                        "type": "mouseReleased", "x": x, "y": y,
                        "button": button, "clickCount": 1,
                    }),
                ),
            ],
            Input::Down {
                x,
                y,
                button,
                click_count,
            } => vec![(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": "mousePressed", "x": x, "y": y,
                    "button": button, "clickCount": click_count,
                }),
            )],
            Input::Up {
                x,
                y,
                button,
                click_count,
            } => vec![(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": "mouseReleased", "x": x, "y": y,
                    "button": button, "clickCount": click_count,
                }),
            )],
            Input::Move { x, y, button } => {
                let mut ev = serde_json::json!({ "type": "mouseMoved", "x": x, "y": y });
                if let Some(b) = button {
                    // `buttons` 是位掩码（左 1、右 2、中 4），和 `button` 一起给：
                    // 前者供页面的 `event.buttons`，后者供 Blink 的拖拽判定。
                    let mask = match b.as_str() {
                        "left" => 1,
                        "right" => 2,
                        "middle" => 4,
                        _ => 0,
                    };
                    ev["button"] = serde_json::json!(b);
                    ev["buttons"] = serde_json::json!(mask);
                }
                vec![("Input.dispatchMouseEvent", ev)]
            }
            Input::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => vec![(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": "mouseWheel", "x": x, "y": y,
                    "deltaX": delta_x, "deltaY": delta_y,
                }),
            )],
            // insertText 走的是 ImeCommitText，所以它同时也是"确认候选"——
            // 组字进行中发这条，临时内容会被最终结果替掉，不会两份都留下。
            Input::Text { text } => vec![("Input.insertText", serde_json::json!({ "text": text }))],
            Input::Compose { text } => {
                // `[约束]` 取消组字要把选区传 -1。传 0 的话 Chromium 认为
                // 组字还在继续，页面里会留下一段带下划线、删不掉的空文本，
                // 后面所有输入都跟在它后面。
                let caret = if text.is_empty() {
                    -1
                } else {
                    // 偏移按 UTF-16 算 —— Chromium 内部的字符串就是这个编码，
                    // 按字符数算的话，组字里一旦出现代理对，光标会落错位置。
                    i32::try_from(text.encode_utf16().count()).unwrap_or(0)
                };
                vec![(
                    "Input.imeSetComposition",
                    serde_json::json!({
                        "text": text,
                        "selectionStart": caret,
                        "selectionEnd": caret,
                    }),
                )]
            }
            Input::Key { key } => {
                let code = ops::key_code(&key);
                // 回车带 text 的理由见 ops::press —— 表单提交挂在 char
                // 事件上，不带的话面板里按回车搜索框没反应。
                let mut down = serde_json::json!({
                    "type": "keyDown", "key": key, "windowsVirtualKeyCode": code,
                });
                if key == "Enter" {
                    down["text"] = serde_json::json!("\r");
                }
                vec![
                    ("Input.dispatchKeyEvent", down),
                    (
                        "Input.dispatchKeyEvent",
                        serde_json::json!({
                            "type": "keyUp", "key": key, "windowsVirtualKeyCode": code,
                        }),
                    ),
                ]
            }
        };

        for (method, params) in calls {
            // 不等响应。输入事件是连续流，逐个等往返会让打字有明显延迟，
            // 而它们的响应本来就是空的。
            b.cdp_no_wait(tab, method, params)
                .map_err(|e| BrowserUnavailable(e.to_string()))?;
        }
        Ok(())
    }

    /// 在历史里走一步。`delta` 为 -1 是后退，+1 是前进。
    ///
    /// `[约束]` CDP 没有 goBack/goForward，只有「跳到某个历史条目」，而条目
    /// 的 `id` 是 Chromium 自己发的号，和下标不是一回事。拿下标当 id 传的
    /// 话，navigateToHistoryEntry 要么报找不到，要么撞上另一个条目的号 ——
    /// 后一种会跳到一个毫不相干的页面，而且没有任何报错。
    ///
    /// `[取舍]` 不等页面加载完就返回。面板看的是实时画面，加载过程本来就
    /// 在眼前；等在这里只会让按钮按下去之后僵住一两秒。回给前端的状态按
    /// 目标条目算，所以地址栏是立刻对的。
    pub async fn go(&self, delta: i32) -> Result<TabInfo, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        let tab = Tab { browser: &b, id };
        let (entries, index) = history(tab).await?;
        let target = index + i64::from(delta);

        // 越界不当错误。按钮该是灰的，走到这儿说明状态还没同步过来
        // （比如页面自己刚跳了一次），那就什么也不做。
        let Some(entry_id) = usize::try_from(target)
            .ok()
            .and_then(|i| entries.get(i))
            .and_then(|e| e.get("id"))
            .cloned()
        else {
            return Ok(info_at(id, &entries, index));
        };

        tab.cdp(
            "Page.navigateToHistoryEntry",
            serde_json::json!({ "entryId": entry_id }),
        )
        .await
        .map_err(|e| BrowserUnavailable(e.to_string()))?;
        Ok(info_at(id, &entries, target))
    }

    /// 重新加载当前页面。走缓存 —— 用户按的是刷新，不是「清缓存重来」。
    pub async fn reload(&self) -> Result<(), BrowserUnavailable> {
        let (b, tab) = self.active().await?;
        b.cdp(tab, "Page.reload", serde_json::json!({}))
            .await
            .map(|_| ())
            .map_err(|e| BrowserUnavailable(e.to_string()))
    }

    /// 停止推送。面板关掉时调 —— 没人看的时候继续编码 JPEG 是白烧 CPU。
    pub async fn stop_screencast(&self) {
        *self.frames.lock().await = None;
        let Some(b) = self.live().await else {
            return;
        };
        // 停的是"正在推的那一页"，不是"当前活动页"。切标签失败或者正好
        // 卡在中间时这两者会不一样，按后者停等于让前者永远推下去。
        let Some(tab) = self.streaming.lock().await.take() else {
            return;
        };
        let _ = b
            .cdp(tab, "Page.stopScreencast", serde_json::json!({}))
            .await;
    }

    /// 活着的浏览器，`None` = 没起来，或者起过但已经不在了。
    ///
    /// 那些"不为它起进程"的路径都走这里 —— 信息性查询（[`Self::state`]、
    /// `current_url`）和事件驱动的清理（[`Self::forget_tab`]）。走 [`Self::get`]
    /// 的话，一个已经崩掉的进程会被这些本该只是"看一眼"的调用拉起来。
    async fn live(&self) -> Option<Arc<Browser>> {
        self.hub.live().await
    }

    /// 拿到浏览器，没起来就起，崩了就重开。全应用共用那一个进程，所以
    /// 这里只是转给 [`super::hub::BrowserHub::get`]。
    ///
    /// 开页由 `active()` / `open_tab()` 负责，console 钩子也是每页一份、
    /// 跟着开页一起装 —— 进程刚起来的那一刻是没有标签页的。
    async fn get(&self) -> Result<Arc<Browser>, BrowserUnavailable> {
        self.hub.get().await
    }

    // ── hub 派进来的事件 ──────────────────────────────
    //
    // 这几条都由共享进程的事件循环按标签页号找到本会话之后调用，见
    // [`super::hub::BrowserHub::dispatch`]。

    /// 某一页就绪了。唤醒正在等它的 `spawn_tab`。
    pub(super) async fn on_tab_opened(&self, tab: TabId) {
        // 没人等也正常:超时之后那个等待者已经撤了。
        if let Some(w) = self.opening.lock().await.remove(&tab) {
            let _ = w.send(());
        }
    }

    /// 这一页的一条 CDP 事件。
    ///
    /// 走到这里的都是**事件**（不带 id）—— 带 id 的响应在 [`super`] 的
    /// `route_cdp_response` 就被认领走了。对话框和 screencast 的 ack 也
    /// 已经在 hub 那边无条件做完了（那两件事和归属无关，见 `dispatch_cdp`），
    /// 所以这里只管本会话的状态。
    pub(super) async fn on_cdp(&self, browser: &Arc<Browser>, tab: TabId, payload: &Value) {
        let method = payload
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();

        // `[约束]` Fetch 暂停的请求必须**逐一放行**，否则页面卡死。匹配到
        // 规则就拦/伪造，否则一律 continue —— 绝不把一个 paused 请求漏在那里。
        if method == "Fetch.requestPaused" {
            handle_request_paused(browser, &self.intercept, tab, payload).await;
            return;
        }

        // `[约束]` screencast 帧必须在累积之前拦掉。它的 domain 也是 `Page`，
        // 订阅了 Page 的页面会把每秒几十帧的图塞进桶里 —— 内存瞬间爆掉，
        // 而且把真正要看的事件淹了。帧有自己的专门通道，不进桶。
        if method != "Page.screencastFrame" {
            // 只有订阅过 domain 的标签页才有条目;没订阅的这里查不到，直接丢，
            // 不为它建空条目（见 taps 模块"只累积订阅过的"）。
            if let Some(t) = self.taps.lock().await.get_mut(&tab) {
                t.ingest(payload);
            }
            return;
        }

        self.paint(browser, tab, &payload["params"]).await;
    }

    /// 截图期间冻住面板推帧；离开作用域（含提前返回或出错）自动解除。
    fn freeze_paint(&self) -> PaintFreeze<'_> {
        self.paint_frozen.fetch_add(1, Ordering::AcqRel);
        PaintFreeze(&self.paint_frozen)
    }

    /// 把一帧画到面板上。
    ///
    /// 帧的 ack 已经由 hub 发过了 —— 那一步和这里不同，是无条件的：这一帧
    /// 可能属于已经切走的标签页，而那一页之后还会被切回来。
    async fn paint(&self, browser: &Arc<Browser>, tab: TabId, params: &Value) {
        if self.paint_frozen.load(Ordering::Acquire) > 0 {
            return;
        }
        // 不是正在显示的那一页就丢掉。切标签是"停旧的、开新的"两条命令，
        // 中间旧页还会来几帧 —— 画上去的话，新标签会先闪一下旧页面的内容。
        if *self.streaming.lock().await != Some(tab) {
            return;
        }

        let Some(sink) = self.frames.lock().await.clone() else {
            return; // 面板没开，帧丢掉
        };
        let Some(data) = params["data"].as_str() else {
            return;
        };
        // base64 在这儿解成字节，见 [`Frame`] 的说明。解不开就丢这一帧 ——
        // 坏一帧的代价是画面晚 30ms 更新，报错反而没人能处理。
        use base64::Engine as _;
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return;
        };
        let meta = &params["metadata"];
        let frame = Frame {
            data: bytes,
            width: meta["deviceWidth"].as_f64().unwrap_or_default() as u32,
            height: meta["deviceHeight"].as_f64().unwrap_or_default() as u32,
        };
        // 发失败说明面板那头没了，摘掉出口顺便停推送。
        if sink.send(frame).is_err() {
            *self.frames.lock().await = None;
            let _ = browser.cdp_no_wait(tab, "Page.stopScreencast", serde_json::json!({}));
        }
    }

    /// 假装这一页已经开好、进了清单。给 hub 那边的用例用 —— 它们验的是
    /// 路由和崩溃连带，起一整棵 Chromium 只为把一个号塞进清单不划算。
    #[cfg(test)]
    pub(super) async fn 假装开了一页(&self, tab: TabId) {
        let mut tabs = self.tabs.lock().await;
        tabs.order.push(tab);
        tabs.active = tab;
    }

    #[cfg(test)]
    pub(super) async fn 标签页数(&self) -> usize {
        self.tabs.lock().await.order.len()
    }
}

/// 模型的浏览器工具。
///
/// `[约束]` 一律作用在**当前活动的标签页**上，也就是用户此刻看着的那一页。
///
/// 这条是整个面板存在的前提:"你和模型看同一个东西"。给模型一个专属的隐藏
/// 标签页听起来更安全（用户切页不会打断模型），但那样两边就各看一个页面 ——
/// 用户说"把这个按钮改红"，模型截图截到的是另一页，而它没有任何办法察觉。
///
/// 代价是用户在模型干活的中途切标签，模型的下一步会落到新页上。真实使用里
/// 那正是用户想要的（"看这个"），而误切的后果也看得见 —— 画面就在眼前。
#[async_trait]
impl BrowserAccess for HostBrowser {
    async fn navigate(&self, url: &str) -> Result<(), BrowserUnavailable> {
        let (b, id) = self.active().await?;
        ops::navigate(Tab { browser: &b, id }, url)
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))
    }

    async fn screenshot(
        &self,
        deterministic: bool,
        full_page: bool,
        png: bool,
    ) -> Result<String, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        let _freeze = (full_page || deterministic).then(|| self.freeze_paint());
        ops::screenshot(Tab { browser: &b, id }, deterministic, full_page, png)
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))
    }

    async fn snapshot(&self, page: Option<u32>) -> Result<String, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        let tab = Tab { browser: &b, id };
        let (lines, refs) = ops::snapshot(tab)
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))?;
        // 编号跟着最新一次快照走。旧的整份换掉而不是合并 —— 两份快照的
        // 同一个号指向不同元素，合并会让"[3] 到底是谁"没有答案。
        // 一并记下文档令牌:之后交互时用来判断页面重载过没有。
        let token = ops::document_token(tab).await;
        *self.snap_refs.lock().await = Some((id, token, refs));
        Ok(ops::snapshot_page(&lines, page))
    }

    async fn snapshot_marked(&self) -> Result<MarkedView, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        let tab = Tab { browser: &b, id };
        let (lines, refs) = ops::snapshot(tab)
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))?;

        // 视口尺寸（CSS 像素）。没 resize 过就不做视口过滤 —— 宁可多画几个框，
        // 也不因为不知道视口大小而一个都不画。
        let (vw, vh) = (*self.view.lock().await).map_or((f64::MAX, f64::MAX), |(w, h, _)| {
            (f64::from(w), f64::from(h))
        });

        // 只框可交互、有几何、在视口内的；按编号排序，让框的出现顺序和清单一致。
        let mut marks: Vec<(u32, ops::Rect)> = refs
            .iter()
            .filter(|(_, r)| ops::is_markable(&r.label))
            .filter_map(|(n, r)| r.rect.map(|rc| (*n, rc)))
            .filter(|(_, rc)| rc.intersects_viewport(vw, vh))
            .collect();
        marks.sort_by_key(|(n, _)| *n);

        // 清单给第 1 页。图上框出来、却在后面几页的元素补在后面 —— 不然
        // 页面滚下去以后，图上的号在清单里查不到是什么。
        let mut listing = ops::snapshot_page(&lines, None);
        let shown = ops::first_page_max_ref(&lines).unwrap_or(0);
        let beyond: Vec<String> = marks
            .iter()
            .filter(|(n, _)| *n > shown)
            .filter_map(|(n, _)| refs.get(n).map(|r| format!("[{n}] {}", r.label)))
            .collect();
        if !beyond.is_empty() {
            listing.push_str("\n图上框出、在后面几页的元素:\n");
            listing.push_str(&beyond.join("\n"));
            listing.push('\n');
        }

        // 编号跟最新快照走（和 snapshot 一致）——交互方法用的就是这套号。
        // 同样记下文档令牌，重载检测两条快照路径一致。
        let token = ops::document_token(tab).await;
        *self.snap_refs.lock().await = Some((id, token, refs));

        let _freeze = self.freeze_paint();
        let screenshot = ops::screenshot_marked(tab, &marks)
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))?;
        Ok(MarkedView {
            listing,
            screenshot,
        })
    }

    async fn console(&self) -> Result<Vec<String>, BrowserUnavailable> {
        let (b, id) = self.active().await?;
        ops::console(Tab { browser: &b, id })
            .await
            .map_err(|e| BrowserUnavailable(e.to_string()))
    }

    async fn current_url(&self) -> String {
        // 没起来（或者崩了）就不要为了这个把它起起来 —— 这是个信息性查询。
        let Some(b) = self.live().await else {
            return String::new();
        };
        let id = self.tabs.lock().await.active;
        ops::url_of(Tab { browser: &b, id }).await
    }

    async fn click(&self, target: Target) -> Result<String, InteractError> {
        let (b, id, oid, label) = self.resolve(target).await?;
        let tab = Tab { browser: &b, id };

        let before = ops::url_of(tab).await;
        let (x, y) = ops::locate(tab, &oid).await.map_err(stale_target)?;
        self.flash_if_watched(tab, &oid).await;
        ops::click_at(tab, x, y).await.map_err(stale_target)?;
        ops::settle(tab).await;

        Ok(after_action(
            format!("已点击 {label}"),
            &before,
            &ops::url_of(tab).await,
        ))
    }

    async fn type_text(
        &self,
        target: Target,
        text: &str,
        submit: bool,
    ) -> Result<String, InteractError> {
        let resolved = self.resolve(target).await?;
        self.type_resolved(resolved, text, submit).await
    }

    async fn fetch_secret(
        &self,
        source: SecretSource,
    ) -> Result<CapturedSecret, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };
        match source {
            SecretSource::Cookie { name, domain, path } => {
                ops::cookie_secret(tab, &name, domain.as_deref(), path.as_deref())
                    .await
                    .map_err(eval_err)
            }
            SecretSource::Header {
                request_id,
                side,
                header,
            } => {
                self.tap_enable("Network")
                    .await
                    .map_err(InteractError::Unavailable)?;
                let events = self.tap_read("Network").await;
                let Some((value, url)) =
                    super::netlog::header_of(&events, &request_id, &side, &header)
                else {
                    return Err(InteractError::Target(format!(
                        "请求 #{request_id} 没有{} {header}（或者这条请求没抓到）。先用 BrowserNetwork \
                         的 detail 看看它有哪些头。",
                        side_label(&side)
                    )));
                };
                let host = riot_protocol::secret::url_host(&url).unwrap_or_default();
                Ok(CapturedSecret {
                    value: Secret::new(value),
                    scope: host_scope(&host),
                    describe: format!("{host} 的请求 #{request_id} 的{} {header}", side_label(&side)),
                })
            }
            SecretSource::Evaluate { expression } => {
                let host = ops::page_host(tab).await;
                let value = ops::evaluate_string(tab, &expression)
                    .await
                    .map_err(eval_err)?;
                Ok(CapturedSecret {
                    value: Secret::new(value),
                    scope: host_scope(&host),
                    describe: format!("{host} 上脚本的返回值"),
                })
            }
        }
    }

    async fn type_guarded(
        &self,
        target: Target,
        text: &str,
        submit: bool,
        scopes: Vec<Vec<String>>,
    ) -> Result<String, InteractError> {
        let resolved = self.resolve(target).await?;
        // 核对的是目标元素**所在 frame** 的 host，紧挨着输入、用同一个元素句柄：
        // 确认之后页面跳走了、登录框在别家域名的 iframe 里，都在这一步拦下。
        let host = ops::frame_host(
            Tab {
                browser: &resolved.0,
                id: resolved.1,
            },
            &resolved.2,
        )
        .await;
        check_scopes(&scopes, &host)?;
        self.type_resolved(resolved, text, submit).await
    }

    async fn set_cookie_guarded(
        &self,
        op: CookieOp,
        scopes: Vec<Vec<String>>,
    ) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };
        check_scopes(&scopes, &ops::page_host(tab).await)?;
        ops::set_cookie(tab, op).await.map_err(eval_err)
    }

    async fn evaluate_with_secrets(
        &self,
        function: &str,
        args: Secret<Value>,
        scopes: Vec<Vec<String>>,
    ) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };
        check_scopes(&scopes, &ops::page_host(tab).await)?;
        ops::call_with_args(tab, function, args.expose())
            .await
            .map_err(eval_err)
    }

    async fn press_key(&self, key: &str) -> Result<String, InteractError> {
        // 键名在这儿把关，而不是发一个没键码的事件出去 —— 那种事件页面
        // 收得到但什么都不做，模型会以为"按了没用"然后换别的乱试。
        if ops::key_code(key) == 0 {
            return Err(InteractError::Target(format!(
                "不认识 {key} 这个键。支持:Enter、Tab、Escape、Backspace、Delete、\
                 ArrowUp/Down/Left/Right、Home、End、PageUp、PageDown。\
                 要输入文字用 BrowserType。"
            )));
        }
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };

        let before = ops::url_of(tab).await;
        ops::press(tab, key).await.map_err(stale_target)?;
        ops::settle(tab).await;
        Ok(after_action(
            format!("已按 {key}"),
            &before,
            &ops::url_of(tab).await,
        ))
    }

    async fn scroll(&self, delta_y: f64) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };

        let (pos, max) = ops::scroll_by(tab, delta_y).await.map_err(stale_target)?;
        Ok(if max <= 0.0 {
            "页面没有可滚动的空间。".to_owned()
        } else if pos >= max - 1.0 {
            format!("已滚动到页面底部（{pos:.0}px）。")
        } else if pos <= 0.0 {
            "已滚动到页面顶部。".to_owned()
        } else {
            format!("已滚动到 {pos:.0}px / 共 {max:.0}px。")
        })
    }

    async fn wait_for(
        &self,
        cond: WaitCondition,
        timeout_ms: u64,
    ) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };

        // 网络空闲要数在途请求，走累积器，和"轮询一个 JS 谓词"是两条路。
        if let WaitCondition::NetworkIdle = cond {
            return self.wait_network_idle(tab, timeout_ms).await;
        }

        let (expr, desc) = match &cond {
            WaitCondition::Selector(s) => (
                format!("!!document.querySelector({})", js_str(s)),
                format!("元素 `{s}` 出现"),
            ),
            WaitCondition::SelectorGone(s) => (
                format!("!document.querySelector({})", js_str(s)),
                format!("元素 `{s}` 消失"),
            ),
            WaitCondition::Text(t) => (
                format!(
                    "!!(document.body && document.body.innerText.includes({}))",
                    js_str(t)
                ),
                format!("文本 “{t}” 出现"),
            ),
            WaitCondition::UrlContains(u) => (
                format!("location.href.includes({})", js_str(u)),
                format!("地址包含 “{u}”"),
            ),
            WaitCondition::NetworkIdle => unreachable!("上面提前处理了"),
        };
        let ok = ops::wait_predicate(tab, &expr, timeout_ms)
            .await
            .map_err(stale_target)?;
        if ok {
            Ok(format!("等到了:{desc}。"))
        } else {
            Err(InteractError::Target(format!(
                "等了 {timeout_ms}ms，{desc} 仍未发生。\
                 页面可能没走到那个状态，或者选择器/文本不对 —— \
                 用 BrowserSnapshot 看看当前页面。"
            )))
        }
    }

    async fn act(&self, action: Action) -> Result<String, InteractError> {
        match action {
            Action::Hover(t) => {
                let (b, id, oid, label) = self.resolve(t).await?;
                let tab = Tab { browser: &b, id };
                let (x, y) = ops::locate(tab, &oid).await.map_err(stale_target)?;
                self.flash_if_watched(tab, &oid).await;
                ops::hover_at(tab, x, y).await.map_err(stale_target)?;
                Ok(format!("已悬停在 {label}。"))
            }
            Action::DoubleClick(t) => {
                let (b, id, oid, label) = self.resolve(t).await?;
                let tab = Tab { browser: &b, id };
                let before = ops::url_of(tab).await;
                let (x, y) = ops::locate(tab, &oid).await.map_err(stale_target)?;
                self.flash_if_watched(tab, &oid).await;
                ops::double_click_at(tab, x, y)
                    .await
                    .map_err(stale_target)?;
                ops::settle(tab).await;
                Ok(after_action(
                    format!("已双击 {label}"),
                    &before,
                    &ops::url_of(tab).await,
                ))
            }
            Action::RightClick(t) => {
                let (b, id, oid, label) = self.resolve(t).await?;
                let tab = Tab { browser: &b, id };
                let (x, y) = ops::locate(tab, &oid).await.map_err(stale_target)?;
                self.flash_if_watched(tab, &oid).await;
                ops::right_click_at(tab, x, y).await.map_err(stale_target)?;
                Ok(format!("已右键 {label}。"))
            }
            Action::SelectOption { target, value } => {
                let (b, id, oid, label) = self.resolve(target).await?;
                let tab = Tab { browser: &b, id };
                ops::set_value(tab, &oid, &value)
                    .await
                    .map_err(stale_target)?;
                Ok(format!("已把 {label} 设为 {value:?}。"))
            }
            Action::Drag { from, to } => {
                // 两端分别解析。第二次 resolve 不会让第一次的 objectId 失效
                // （只是查询），但两端必须在同一标签页 —— 都走 active()，天然一致。
                let (b, id, oid_from, l_from) = self.resolve(from).await?;
                let (_, _, oid_to, l_to) = self.resolve(to).await?;
                let tab = Tab { browser: &b, id };
                let p1 = ops::locate(tab, &oid_from).await.map_err(stale_target)?;
                let p2 = ops::locate(tab, &oid_to).await.map_err(stale_target)?;
                self.flash_if_watched(tab, &oid_from).await;
                ops::drag_between(tab, p1, p2).await.map_err(stale_target)?;
                ops::settle(tab).await;
                Ok(format!("已把 {l_from} 拖到 {l_to}。"))
            }
            Action::KeyChord(chord) => {
                let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
                let tab = Tab { browser: &b, id };
                let before = ops::url_of(tab).await;
                ops::key_chord(tab, &chord).await.map_err(stale_target)?;
                ops::settle(tab).await;
                Ok(after_action(
                    format!("已按 {chord}"),
                    &before,
                    &ops::url_of(tab).await,
                ))
            }
        }
    }

    async fn browse(&self, nav: Nav) -> Result<String, InteractError> {
        match nav {
            Nav::Back => {
                let info = self.go(-1).await.map_err(InteractError::Unavailable)?;
                Ok(format!("已后退到 {}", tab_line(&info)))
            }
            Nav::Forward => {
                let info = self.go(1).await.map_err(InteractError::Unavailable)?;
                Ok(format!("已前进到 {}", tab_line(&info)))
            }
            Nav::Reload => {
                self.reload().await.map_err(InteractError::Unavailable)?;
                Ok("已重新加载当前页。".to_owned())
            }
            Nav::ListTabs => {
                let st = self.state().await.map_err(InteractError::Unavailable)?;
                if st.tabs.is_empty() {
                    return Ok("当前没有打开的标签页。".to_owned());
                }
                let scratch = self.tabs.lock().await.scratch.clone();
                let mut out = String::from("标签页:\n");
                for t in &st.tabs {
                    let active = if t.id == st.active {
                        "（活动）"
                    } else {
                        ""
                    };
                    let temp = if scratch.contains(&t.id) {
                        "（临时，本轮结束后关闭）"
                    } else {
                        ""
                    };
                    out.push_str(&format!("[{}] {}{active}{temp}\n", t.id, tab_line(t)));
                }
                Ok(out)
            }
            Nav::NewTab => {
                let b = self.get().await.map_err(InteractError::Unavailable)?;
                self.spawn_tab(&b, None, true, true)
                    .await
                    .map_err(InteractError::Unavailable)?;
                Ok("已新开一个空白标签页。用 BrowserNavigate 打开地址。".to_owned())
            }
            // 标签号给错是模型的问题，不是浏览器坏了 —— 归 Target，让它重新
            // ListTabs 拿正确的号，而不是当"浏览器不可用"去改用 WebFetch。
            Nav::SelectTab(id) => {
                self.select_tab(id)
                    .await
                    .map_err(|e| InteractError::Target(e.to_string()))?;
                Ok(format!("已切到标签页 [{id}]。"))
            }
            Nav::KeepTab => {
                if let Some(tab) = self.current().await {
                    self.keep(tab).await;
                }
                Ok(String::new())
            }
            Nav::CloseTab(id) => {
                self.close_tab(id)
                    .await
                    .map_err(|e| InteractError::Target(e.to_string()))?;
                Ok(format!("已关闭标签页 [{id}]。"))
            }
        }
    }

    async fn source_of(&self, target: Target) -> Result<String, InteractError> {
        let (b, id, oid, label) = self.resolve(target).await?;
        let tab = Tab { browser: &b, id };
        let found = ops::source_of(tab, &oid).await.map_err(stale_target)?;
        Ok(format!("{label}\n{found}"))
    }

    async fn snapshot_tab(&self, tab: TabId, page: Option<u32>) -> Result<String, InteractError> {
        let b = self.get().await.map_err(InteractError::Unavailable)?;
        // 先校验号存在:对一个不存在的标签页发 CDP 会一路等到超时，
        // 而这本该是"号给错了"的即时反馈。归 Target，让模型重新列一下。
        if !self.tabs.lock().await.order.contains(&tab) {
            return Err(InteractError::Target(format!(
                "没有标签页 [{tab}]。用 BrowserTabs 的 list 看现在有哪些页。"
            )));
        }
        let (lines, _refs) = ops::snapshot(Tab {
            browser: &b,
            id: tab,
        })
        .await
        .map_err(|e| InteractError::Unavailable(BrowserUnavailable(e.to_string())))?;
        // `[约束]` 不写 snap_refs。那套编号是给**活动页交互**用的:旁观另一页
        // 时把它的编号写进去，下一次对活动页的点击就会拿错页的编号去解析。
        // 所以旁观快照只回文本，不留可交互状态。
        Ok(ops::snapshot_page(&lines, page))
    }

    async fn evaluate(&self, expr: &str) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        ops::evaluate(Tab { browser: &b, id }, expr)
            .await
            .map_err(eval_err)
    }

    async fn upload(&self, target: Target, paths: Vec<String>) -> Result<String, InteractError> {
        let (b, id, oid, label) = self.resolve(target).await?;
        let tab = Tab { browser: &b, id };
        let count = paths.len();
        // setFileInputFiles 直接吃 objectId。文件不存在 / 不是 file input 时
        // CDP 会报错，eval_err 把它整形给模型（不套"重新快照"那句）。
        tab.cdp(
            "DOM.setFileInputFiles",
            serde_json::json!({ "objectId": oid, "files": paths }),
        )
        .await
        .map_err(eval_err)?;
        Ok(format!("已给 {label} 设置 {count} 个待上传文件。"))
    }

    async fn cookies(&self, name: Option<String>) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        ops::cookies(Tab { browser: &b, id }, name.as_deref())
            .await
            .map_err(eval_err)
    }

    async fn set_cookie(&self, op: CookieOp) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        ops::set_cookie(Tab { browser: &b, id }, op)
            .await
            .map_err(eval_err)
    }

    async fn network(&self, query: NetQuery) -> Result<String, InteractError> {
        // 订阅 Network（幂等）。第一次调用只是"开始累积"，所以列表这次多半
        // 是空的 —— 提示语里会说清"再刷新一次"。
        self.tap_enable("Network")
            .await
            .map_err(InteractError::Unavailable)?;
        let events = self.tap_read("Network").await;
        match query {
            NetQuery::List { filter } => Ok(super::netlog::list(&events, filter.as_deref())),
            NetQuery::Detail { request_id } => {
                let Some(headers) = super::netlog::detail_headers(&events, &request_id) else {
                    return Err(InteractError::Target(format!(
                        "没抓到 #{request_id} 这条请求。先用 list 看有哪些，或刷新页面再抓。"
                    )));
                };
                // 响应体要现取:getResponseBody 只在响应还留着时有效。
                let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
                let body = self
                    .response_body(Tab { browser: &b, id }, &request_id)
                    .await;
                Ok(match body {
                    Some(text) => format!("{headers}\n\n响应体:\n{}", truncate_body(&text)),
                    None => format!("{headers}\n\n（响应体取不到:可能已释放，或是二进制/太大。）"),
                })
            }
            NetQuery::Body { request_id } => {
                if super::netlog::detail_headers(&events, &request_id).is_none() {
                    return Err(InteractError::Target(format!(
                        "没抓到 #{request_id} 这条请求。先用 list 看有哪些，或刷新页面再抓。"
                    )));
                }
                let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
                self.response_body(Tab { browser: &b, id }, &request_id)
                    .await
                    .ok_or_else(|| {
                        InteractError::Target(format!(
                            "#{request_id} 的响应体取不到:可能已释放（刷新页面再抓），或是二进制。"
                        ))
                    })
            }
            NetQuery::Audit => {
                let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
                let tab = Tab { browser: &b, id };
                let url = ops::url_of(tab).await;
                let cookies = tab
                    .cdp(
                        "Network.getCookies",
                        serde_json::json!({ "urls": [url] }),
                    )
                    .await
                    .ok()
                    .and_then(|r| r["cookies"].as_array().cloned())
                    .unwrap_or_default();
                Ok(super::netlog::audit(&events, &url, &cookies))
            }
            NetQuery::Endpoints => Ok(super::netlog::endpoints(&events)),
            NetQuery::Har => Ok(super::netlog::har(&events)),
        }
    }

    async fn replay(
        &self,
        url: &str,
        method: &str,
        headers: serde_json::Value,
        body: Option<String>,
        full: bool,
        opts: ReplayOptions,
    ) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        ops::replay(
            Tab { browser: &b, id },
            url,
            method,
            &headers,
            body.as_deref(),
            full,
            &opts,
        )
        .await
        .map_err(eval_err)
    }

    async fn intercept(&self, op: InterceptOp) -> Result<String, InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };
        match op {
            InterceptOp::List => {
                let guard = self.intercept.lock().await;
                let rules = guard.get(&id).map(Vec::as_slice).unwrap_or_default();
                if rules.is_empty() {
                    return Ok("当前没有拦截规则。".to_owned());
                }
                let mut out = String::from("拦截规则:\n");
                for r in rules {
                    let what = match &r.action {
                        InterceptAction::Block => "阻断".to_owned(),
                        InterceptAction::Fulfill { status, .. } => format!("伪造响应 {status}"),
                        InterceptAction::Modify {
                            set_headers,
                            remove_headers,
                            body,
                        } => {
                            let mut parts = Vec::new();
                            if !set_headers.is_empty() {
                                parts.push(format!(
                                    "设置头 {}",
                                    set_headers.keys().cloned().collect::<Vec<_>>().join(",")
                                ));
                            }
                            if !remove_headers.is_empty() {
                                parts.push(format!("删除头 {}", remove_headers.join(",")));
                            }
                            if body.is_some() {
                                parts.push("替换请求体".to_owned());
                            }
                            format!("改请求（{}）", parts.join("；"))
                        }
                    };
                    out.push_str(&format!("- URL 含 `{}` → {what}\n", r.needle));
                    if let Some(why) = r.failure.lock().ok().and_then(|f| f.clone()) {
                        out.push_str(&format!(
                            "  ⚠ 这条规则没能应用，匹配的请求被掐断了，没有发给服务器：{why}\n"
                        ));
                    }
                }
                Ok(out)
            }
            InterceptOp::Clear => {
                let had = { self.intercept.lock().await.remove(&id).is_some() };
                if had {
                    // 关掉 Fetch，被暂停的请求随之恢复。关不掉也不算错 ——
                    // 页面可能已经走了。
                    let _ = tab.cdp("Fetch.disable", serde_json::json!({})).await;
                }
                Ok("已清空拦截规则。".to_owned())
            }
            InterceptOp::Block { url_pattern } => {
                self.add_rule(
                    id,
                    tab,
                    InterceptRule {
                        needle: url_pattern.clone(),
                        action: InterceptAction::Block,
                        failure: Arc::default(),
                    },
                )
                .await?;
                Ok(format!("已加规则:阻断 URL 含 `{url_pattern}` 的请求。"))
            }
            InterceptOp::Fulfill {
                url_pattern,
                status,
                body,
            } => {
                self.add_rule(
                    id,
                    tab,
                    InterceptRule {
                        needle: url_pattern.clone(),
                        action: InterceptAction::Fulfill { status, body },
                        failure: Arc::default(),
                    },
                )
                .await?;
                Ok(format!(
                    "已加规则:对 URL 含 `{url_pattern}` 的请求伪造 {status} 响应。"
                ))
            }
            InterceptOp::Modify {
                url_pattern,
                set_headers,
                remove_headers,
                body,
            } => {
                let mut parts: Vec<String> = Vec::new();
                if !set_headers.is_empty() {
                    parts.push(format!(
                        "设置 {} 个头（{}）",
                        set_headers.len(),
                        set_headers.keys().cloned().collect::<Vec<_>>().join(",")
                    ));
                }
                if !remove_headers.is_empty() {
                    parts.push(format!("删除 {} 个头（{}）", remove_headers.len(), remove_headers.join(",")));
                }
                if body.is_some() {
                    parts.push("替换请求体".to_owned());
                }
                self.add_rule(
                    id,
                    tab,
                    InterceptRule {
                        needle: url_pattern.clone(),
                        action: InterceptAction::Modify {
                            set_headers,
                            remove_headers,
                            body,
                        },
                        failure: Arc::default(),
                    },
                )
                .await?;
                Ok(format!(
                    "已加规则:修改 URL 含 `{url_pattern}` 的请求（{}）。",
                    parts.join("；")
                ))
            }
        }
    }
}

impl HostBrowser {
    /// 把一个 [`Target`] 解析成当前页面上那个元素:返回进程句柄、标签页号、
    /// 元素的 objectId、给模型看的标签。三种定位方式在这里收敛到同一种
    /// objectId（见 [`ops::locate`] 的说明）。
    /// 面板有人看时，在即将操作的元素上闪一下高亮（意图预览）。没人看
    /// （headless / 面板没开）就跳过 —— 不给自动化平白加延迟。
    async fn flash_if_watched(&self, tab: Tab<'_>, object_id: &str) {
        if self.frames.lock().await.is_some() {
            ops::flash_target(tab, object_id).await;
        }
    }

    /// 已经定位好的元素里输入文字（`type_text` / `type_guarded` 共用）。
    async fn type_resolved(
        &self,
        (b, id, oid, label): (Arc<Browser>, TabId, String, String),
        text: &str,
        submit: bool,
    ) -> Result<String, InteractError> {
        let tab = Tab { browser: &b, id };

        // 点一下拿焦点。比 DOM.focus 多一步，但和真人操作一致 ——
        // 不少输入框在 click 上才初始化（日期选择器、代码编辑器）。
        let (x, y) = ops::locate(tab, &oid).await.map_err(stale_target)?;
        self.flash_if_watched(tab, &oid).await;
        ops::click_at(tab, x, y).await.map_err(stale_target)?;

        if !ops::focused_editable(tab).await.map_err(stale_target)? {
            return Err(InteractError::Target(format!(
                "{label} 不是文本输入框（点击后焦点不在可编辑元素上）。\
                 只是想点它的话用 BrowserClick。"
            )));
        }

        // 全选 + 插入 = 替换原值。insertText 走 IME 提交路径，会把选区
        // 整个换掉；框本来是空的时全选就是空操作。
        ops::select_all(tab).await.map_err(stale_target)?;
        ops::insert_text(tab, text).await.map_err(stale_target)?;

        let mut msg = format!("已在 {label} 输入 {text:?}");
        if submit {
            let before = ops::url_of(tab).await;
            ops::press(tab, "Enter").await.map_err(stale_target)?;
            ops::settle(tab).await;
            msg = after_action(
                format!("{msg} 并按了回车"),
                &before,
                &ops::url_of(tab).await,
            );
        }
        Ok(msg)
    }

    async fn resolve(
        &self,
        target: Target,
    ) -> Result<(Arc<Browser>, TabId, String, String), InteractError> {
        let (b, id) = self.active().await.map_err(InteractError::Unavailable)?;
        let tab = Tab { browser: &b, id };
        let (object_id, label) = match target {
            Target::Ref(n) => {
                let r = self.ref_of(tab, n).await?;
                let oid = ops::resolve_backend(tab, r.backend_id)
                    .await
                    .map_err(stale_target)?;
                (oid, r.label)
            }
            Target::Selector(ref s) => {
                let oid = ops::resolve_selector(tab, s)
                    .await
                    .map_err(stale_target)?
                    .ok_or_else(|| {
                        InteractError::Target(format!(
                            "选择器 `{s}` 在当前页面没匹配到任何元素。\
                             用 BrowserSnapshot 看看页面上有什么。"
                        ))
                    })?;
                (oid, target.describe())
            }
            Target::Text(ref t) => {
                let oid = ops::resolve_text(tab, t)
                    .await
                    .map_err(stale_target)?
                    .ok_or_else(|| {
                        InteractError::Target(format!(
                            "页面上找不到包含文本 “{t}” 的可点击元素。\
                             换个更短的关键词，或用 BrowserSnapshot 看结构。"
                        ))
                    })?;
                (oid, target.describe())
            }
        };
        Ok((Arc::clone(&b), id, object_id, label))
    }

    /// 校验快照编号并取回它对应的元素。三种查无此号的情况各说各的话 ——
    /// "没拍过快照"、"快照是别的标签页的"、"号不在这份快照里"，模型要做的
    /// 下一步都一样（重新快照），但知道差在哪能少走一步弯路。
    async fn ref_of(&self, tab: Tab<'_>, n: u32) -> Result<ops::SnapRef, InteractError> {
        let id = tab.id;
        // 先在交互这条 CDP 通道上现读当前文档令牌，再拿快照锁 —— 避免持锁
        // 跨 await 去拿另一把锁（和 snapshot 那边的加锁顺序相反会死锁）。
        let cur_token = ops::document_token(tab).await;
        let guard = self.snap_refs.lock().await;
        let Some((snap_tab, snap_token, refs)) = guard.as_ref() else {
            return Err(InteractError::Target(
                "还没有拍过页面快照，元素编号无从谈起。\
                 先用 BrowserSnapshot 看页面、拿到 [n] 编号。"
                    .into(),
            ));
        };
        if *snap_tab != id {
            return Err(InteractError::Target(
                "上次快照是在另一个标签页拍的，编号对不上当前页面。\
                 用 BrowserSnapshot 在当前页重新拿编号。"
                    .into(),
            ));
        }
        // 两次都读到令牌、且不一致 = 页面在快照之后整篇换过（重载/跳转）。
        // 读不到（任一为 None）就不武断报错 —— 交给下面按号解析，解析失败
        // 那条 CDP 错误照样会被整形成"重新快照"的提示（保留原有的反应式兜底）。
        if let (Some(cur), Some(snap)) = (cur_token, *snap_token)
            && (cur - snap).abs() > f64::EPSILON
        {
            return Err(InteractError::Target(
                "页面在上次快照之后重新加载过（或跳转到了新页面），\
                 编号已经失效。用 BrowserSnapshot 在当前页重新拿编号。"
                    .into(),
            ));
        }
        refs.get(&n).cloned().ok_or_else(|| {
            InteractError::Target(format!(
                "编号 [{n}] 不在最近一次快照里（有效编号是 1 到 {}）。\
                 页面可能变了，用 BrowserSnapshot 重新拿编号。",
                refs.len()
            ))
        })
    }

    /// 等网络空闲:一小段时间内没有在途请求。SPA 点一下常常紧跟一串
    /// 数据请求，`document.readyState` 早就 complete 了，真正的内容还在飞。
    async fn wait_network_idle(
        &self,
        _tab: Tab<'_>,
        timeout_ms: u64,
    ) -> Result<String, InteractError> {
        self.tap_enable("Network")
            .await
            .map_err(InteractError::Unavailable)?;

        // 空闲要"持续"一小拍才算数。刚发完一个请求、下一个还没起的瞬间
        // 在途数也可能短暂归零，不设静默窗的话会误判成空闲。
        let quiet_window = Duration::from_millis(500);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut quiet_since: Option<tokio::time::Instant> = None;
        loop {
            let inflight = self.network_inflight().await;
            if inflight == 0 {
                let since = *quiet_since.get_or_insert_with(tokio::time::Instant::now);
                if since.elapsed() >= quiet_window {
                    return Ok("网络已空闲。".to_owned());
                }
            } else {
                quiet_since = None;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(InteractError::Target(format!(
                    "等了 {timeout_ms}ms 网络仍未空闲（还有 {inflight} 个在途请求）。"
                )));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// 当前累积到的在途请求数 = 已发起 − 已结束（完成或失败）。
    async fn network_inflight(&self) -> usize {
        let events = self.tap_read("Network").await;
        let mut started = std::collections::HashSet::new();
        let mut done = std::collections::HashSet::new();
        for e in &events {
            let rid = e["params"]["requestId"].as_str().unwrap_or_default();
            match e["method"].as_str().unwrap_or_default() {
                "Network.requestWillBeSent" => {
                    started.insert(rid.to_owned());
                }
                "Network.loadingFinished" | "Network.loadingFailed" => {
                    done.insert(rid.to_owned());
                }
                _ => {}
            }
        }
        started.difference(&done).count()
    }

    // ── CDP 事件累积器的内部 API ──────────────────────
    //
    // 抓包（Network）、对话框（Page）、日志（Log）这些"要留住过去一段时间
    // 发生了什么"的能力都走这里。阶段 0 先把地基铺好，工具在阶段 2 起接上。
    //
    // `[约束]` 订阅、读、清都作用在**当前活动标签页**上，和别的浏览器工具
    // 一致（见 BrowserAccess 的实现说明）—— 事件累积的语义必须和用户看着的
    // 那一页对齐，否则模型抓到的是另一页的流量。

    /// 订阅某 domain 的 CDP 事件并开始累积。幂等。
    ///
    /// 第一次订阅时发一条无参 `<Domain>.enable`（Network / Log / Runtime /
    /// Page 都是这个形状）。`Fetch.enable` 带 patterns 参数、语义也不同
    /// （要逐条放行），不走这里，由拦截那条路自己发。
    async fn tap_enable(&self, domain: &str) -> Result<(), BrowserUnavailable> {
        let (b, id) = self.active().await?;
        let fresh = {
            let mut taps = self.taps.lock().await;
            taps.entry(id).or_default().subscribe(domain)
        };
        if fresh {
            Tab { browser: &b, id }
                .cdp(&format!("{domain}.enable"), serde_json::json!({}))
                .await
                .map_err(|e| BrowserUnavailable(e.to_string()))?;
        }
        Ok(())
    }

    /// 读回当前标签页某 domain 累积的事件。没订阅过就是空。
    async fn tap_read(&self, domain: &str) -> Vec<serde_json::Value> {
        let Some(id) = self.current().await else {
            return Vec::new();
        };
        self.taps
            .lock()
            .await
            .get(&id)
            .map(|t| t.read(domain))
            .unwrap_or_default()
    }

    /// 加一条拦截规则;第一条规则时才开 `Fetch.enable`。
    ///
    /// `[约束]` Fetch 一开会暂停每个请求（要靠事件循环逐一放行）。所以只在
    /// 真的有规则时开 —— 没规则时保持关闭，零风险。
    async fn add_rule(
        &self,
        id: TabId,
        tab: Tab<'_>,
        rule: InterceptRule,
    ) -> Result<(), InteractError> {
        let first = {
            let mut guard = self.intercept.lock().await;
            let rules = guard.entry(id).or_default();
            let was_empty = rules.is_empty();
            rules.push(rule);
            was_empty
        };
        if first {
            // 空 patterns = 拦截所有请求。事件循环对不匹配规则的一律
            // continue，所以"拦所有再逐条放行"是安全的，也是唯一能覆盖
            // 任意 URL 的开法。
            tab.cdp(
                "Fetch.enable",
                serde_json::json!({ "patterns": [{ "urlPattern": "*" }] }),
            )
            .await
            .map_err(|e| InteractError::Unavailable(BrowserUnavailable(e.to_string())))?;
        }
        Ok(())
    }

    /// 取某条请求的完整响应体（文本）。取不到（已释放、二进制）返回
    /// `None` —— 调用方据此给一句说明，而不是把错误抛给模型。截不截断
    /// 由调用方定（detail 截，Body 不截）。
    async fn response_body(&self, tab: Tab<'_>, request_id: &str) -> Option<String> {
        let r = tab
            .cdp(
                "Network.getResponseBody",
                serde_json::json!({ "requestId": request_id }),
            )
            .await
            .ok()?;
        // base64 编码的多半是二进制，跳过 —— 塞给模型一堆 base64 没意义。
        if r["base64Encoded"].as_bool() == Some(true) {
            return None;
        }
        r["body"].as_str().map(ToOwned::to_owned)
    }

    /// 清空当前标签页某 domain 的累积历史，但保留订阅。
    #[allow(dead_code)] // 阶段 2 起有调用者
    async fn tap_clear(&self, domain: &str) {
        let Some(id) = self.current().await else {
            return;
        };
        if let Some(t) = self.taps.lock().await.get_mut(&id) {
            t.clear(domain);
        }
    }
}

/// detail 里给模型看的响应体：超过 [`super::netlog::MAX_BODY`] 字截断，
/// 并提示完整的可以存成文件。
fn truncate_body(body: &str) -> String {
    let total = body.chars().count();
    if total <= super::netlog::MAX_BODY {
        return body.to_owned();
    }
    let cut: String = body.chars().take(super::netlog::MAX_BODY).collect();
    format!("{cut}…（已截断，共 {total} 字。要完整数据用 `save: true` 存成文件）")
}

/// 一个标签页在结果里显示成什么:标题优先，退到地址，都空就写"空白页"。
fn tab_line(info: &TabInfo) -> String {
    if !info.title.is_empty() {
        format!("{} — {}", info.title, info.url)
    } else if !info.url.is_empty() {
        info.url.clone()
    } else {
        "空白页".to_owned()
    }
}

/// 把一段文本变成能安全嵌进 JS 的字符串字面量（含引号）。
///
/// 等待条件里的选择器/文本要拼进 `document.querySelector(...)` 这种表达式，
/// 直接插会被引号和特殊字符打断。JSON 编码正好是合法的 JS 字符串字面量。
fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// 动作完成后的结果消息:页面因此跳转了就带上新地址。
///
/// 跳转是点击最重要的副作用 —— 不说的话，模型的下一步还以为自己在旧页上。
fn after_action(done: String, before: &str, after: &str) -> String {
    if after != before && !after.is_empty() {
        format!("{done}，页面跳到了 {after}")
    } else {
        format!("{done}。")
    }
}

/// evaluate / cookies 的错误整形。
///
/// 和 [`stale_target`] 分开:脚本抛异常是"模型的脚本错了"，指引它改脚本，
/// 而不是"重新快照"（那条对 evaluate 毫无意义，只会把模型带偏）。
/// 请求头 / 响应头的中文叫法。
fn side_label(side: &str) -> &'static str {
    if side == "request" { "请求头" } else { "响应头" }
}

/// 从这个 host 取到的值默认能送回哪儿。不是网页（host 为空）的什么都不许。
fn host_scope(host: &str) -> Vec<String> {
    if host.is_empty() {
        Vec::new()
    } else {
        riot_protocol::secret::web_scope_for(host)
    }
}

/// 机密值要送到 `host`：每一个用到的值的范围都得允许，否则拒绝，什么都不做。
fn check_scopes(scopes: &[Vec<String>], host: &str) -> Result<(), InteractError> {
    let dest = riot_protocol::secret::Destination::Web(host.to_owned());
    if scopes
        .iter()
        .all(|s| riot_protocol::secret::scope_allows(s, &dest))
    {
        return Ok(());
    }
    let shown = if host.is_empty() { "（不是网页）" } else { host };
    Err(InteractError::Target(format!(
        "目标在 {shown}，不在要用的机密值允许的范围内，什么都没做。要送到这里，请用户在\
         会话设置的「敏感值」里把 {shown} 加进这个值的范围；不要换别的方式绕过去。"
    )))
}

fn eval_err(e: super::BrowserError) -> InteractError {
    match e {
        super::BrowserError::Cdp { message, .. } => InteractError::Target(message),
        other => InteractError::Unavailable(BrowserUnavailable(other.to_string())),
    }
}

/// 把交互路上的 CDP 错误整形给模型。
///
/// CDP 报错（找不到节点、没有几何）几乎都指向同一件事:快照过期了。
/// 进程级失败（没起来、超时）才是"浏览器不可用"。分错类的代价见
/// [`InteractError`] 的说明。
fn stale_target(e: super::BrowserError) -> InteractError {
    match e {
        super::BrowserError::Cdp { .. } => InteractError::Target(format!(
            "{e}\n元素可能已经不在页面上（页面变了、或被移除）。\
             用 BrowserSnapshot 重新拿编号再试。"
        )),
        other => InteractError::Unavailable(BrowserUnavailable(other.to_string())),
    }
}

/// 还没收到面板尺寸时的 screencast 上限。
const CAST_FALLBACK: (u32, u32) = (4000, 3000);

/// 面板画面区（CSS）× 密度 → JPEG 物理像素上限。
fn cast_size(view_w: i32, view_h: i32, scale: f32) -> (u32, u32) {
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 3.0)
    } else {
        1.0
    };
    let w = ((view_w.max(1) as f32) * scale).round() as u32;
    let h = ((view_h.max(1) as f32) * scale).round() as u32;
    (w.clamp(80, CAST_FALLBACK.0), h.clamp(80, CAST_FALLBACK.1))
}

/// 页面的渲染密度：屏幕密度封顶，画面缩小显示时按"显示得下"的量给。
///
/// `[约束]` 不能无条件用屏幕密度。Web 模式视口钉在 1280 宽，面板常常只有
/// 四五百宽：按 2× 渲染是 2560 宽的表面，推流时再缩回面板的一千来个物理
/// 像素 —— 多出来的像素全在缩小时丢掉，而光栅化、合成、抓帧都按那块大
/// 表面付费。现象是 Web 模式滚动明显比自适应模式卡，同一个页面、同一块
/// 面板。按 1× 渲染的 1280 像素已经铺得满，渲染量是四分之一。
///
/// `shrink` 是 contain 缩放比（画面区 ÷ 视口，取短边）。不缩小（自适应模式
/// 两者相等，或面板比视口还大）就原样用屏幕密度 —— 那时每个物理像素都
/// 用得上。
///
/// `[取舍]` 向上取到 0.5 一档，而不是用算出来的精确值。面板拖一下比例就
/// 变一点，精确值意味着每次拖动都换一个 1.37 之类的密度：整页重新光栅化，
/// 而且非常规密度下页面的 1px 边线容易忽粗忽细。向上取保证不比显示需要
/// 的少（不糊），代价是最多多渲染半档。下限 1 和子进程的密度下限一致。
fn render_scale(width: i32, height: i32, scale: f32, view_w: i32, view_h: i32) -> f32 {
    let shrink = (view_w.max(1) as f32 / width.max(1) as f32)
        .min(view_h.max(1) as f32 / height.max(1) as f32);
    if shrink >= 1.0 || !scale.is_finite() {
        return scale;
    }
    let screen = scale.clamp(1.0, 3.0);
    ((screen * shrink * 2.0).ceil() / 2.0).clamp(1.0, screen)
}

/// 持续滚动时的推流上限。`None` = 不值得切。
///
/// 把一帧的像素数压到 [`MOTION_PIXELS`] 上下。先算出静止时一帧实际多大
/// （渲染表面按比例缩进 `cast`，不放大），再按预算折一个缩小倍数。
///
/// `[约束]` 缩小倍数不超过屏幕密度 —— 也就是最低降到"面板的每个 CSS 像素
/// 一个帧像素"。再往下，文字在运动里也认不出来了；而普通屏（密度 1）上
/// 这条让它整个不生效：那里一帧本来就不大，降了只剩模糊。
///
/// `[取舍]` 倍数不到 [`MOTION_MIN_SHRINK`] 就不切。Web 模式的窄面板是典型：
/// 页面按 1× 渲染后一帧才一百万像素，再降省不了几毫秒，却要付停下时
/// "糊 → 清"的那一下跳变。
fn motion_cast(
    width: i32,
    height: i32,
    render: f32,
    cast: (u32, u32),
    screen: f32,
) -> Option<(u32, u32)> {
    if !render.is_finite() || !screen.is_finite() {
        return None;
    }
    let (sw, sh) = (
        f64::from(width.max(1)) * f64::from(render),
        f64::from(height.max(1)) * f64::from(render),
    );
    let fit = (f64::from(cast.0) / sw).min(f64::from(cast.1) / sh).min(1.0);
    let (fw, fh) = (sw * fit, sh * fit);
    let shrink = (fw * fh / MOTION_PIXELS)
        .sqrt()
        .min(f64::from(screen.clamp(1.0, 3.0)));
    if shrink < MOTION_MIN_SHRINK {
        return None;
    }
    Some((
        ((fw / shrink).round() as u32).max(80),
        ((fh / shrink).round() as u32).max(80),
    ))
}

/// 换掉正在推的 screencast：先 stop，调用方紧跟着发 start。
///
/// `[约束]` 不能只对进行中的会话重发 `Page.startScreencast`。早先以为那样会
/// "换掉当前会话并马上吐一帧"，实测不可靠：Chromium 151 上面板放大后时灵时
/// 不灵（5 次挂 3 次），Chromium 158 上再也不生效 —— 参数不换、也不出新帧，
/// 表现是滚动降清晰度之后画面卡住、拖大面板之后画面一直是旧尺寸的糊图。
/// stop + start 是一个新会话，start 之后马上出一帧，静止的页面也有。
///
/// 两条命令走同一条 CDP 通道、按发出顺序执行，stop 不用等响应。
fn stop_for_restart(b: &Browser, tab: TabId) {
    let _ = b.cdp_no_wait(tab, "Page.stopScreencast", serde_json::json!({}));
}

/// screencast 的参数。开页、切页、改推流上限都用这一套。
fn screencast_params((max_width, max_height): (u32, u32)) -> serde_json::Value {
    serde_json::json!({
        "format": "jpeg",
        // 60 在文字页面上已经看不出压缩痕迹，再高只是白涨体积。
        "quality": 60,
        // `[约束]` 这两个数是**物理像素**。按面板画面区给，而不是页面
        // 视口：Web 模式视口 1280、面板 400 宽时，按视口出 2560 的帧
        // 再缩小，编码本身就比滚动慢。模型截图不走这条。
        "maxWidth": max_width,
        "maxHeight": max_height,
    })
}

/// 取一次导航历史，返回（条目表，当前下标）。
///
/// 页面正在换文档时这条会失败。那不是"没有历史"，是"这会儿问不到" ——
/// 所以往上抛错误而不是回一个空状态，让面板保持上一次的显示。空状态会
/// 让地址栏和按钮在每次导航中间闪一下。
async fn history(tab: Tab<'_>) -> Result<(Vec<serde_json::Value>, i64), BrowserUnavailable> {
    let h = tab
        .cdp("Page.getNavigationHistory", serde_json::json!({}))
        .await
        .map_err(|e| BrowserUnavailable(e.to_string()))?;
    let index = h["currentIndex"].as_i64().unwrap_or(-1);
    let entries = h["entries"].as_array().cloned().unwrap_or_default();
    Ok((entries, index))
}

/// 站在历史的第 `index` 条上时，这一页在界面上是什么样。
fn info_at(id: TabId, entries: &[serde_json::Value], index: i64) -> TabInfo {
    let at = |i: i64| usize::try_from(i).ok().and_then(|i| entries.get(i));
    // 下标落在表外说明历史还没建立起来。这时候除了号什么都不给，
    // 而不是让 can_forward 去看第 0 条 —— 那会让一个空页面的前进键亮着。
    let Some(current) = at(index) else {
        return TabInfo {
            id,
            ..TabInfo::default()
        };
    };
    let url = displayable(current["url"].as_str().unwrap_or_default());
    TabInfo {
        id,
        url: url.to_owned(),
        // 空白页的标题是那串 data URL 本身，不能给用户看 —— 地址已经抹成
        // 空了，标题再漏出来是同一个问题换个地方冒出来。
        title: if url.is_empty() {
            String::new()
        } else {
            current["title"].as_str().unwrap_or_default().to_owned()
        },
        can_back: at(index - 1).is_some(),
        can_forward: at(index + 1).is_some(),
    }
}

/// 能摆进地址栏的地址。空白页返回空串。
///
/// `[约束]` 空白页的地址不能给到界面上。它是实现细节（一个 `data:` URL，
/// 见 [`BLANK_PAGE`]），显示出来的效果是"打开面板第一眼，地址栏里一串
/// 看不懂的东西"，而且看着像个能访问的地方。
///
/// 在这一层抹掉而不是让前端认:这个常量是协议里的，前端拿不到，抄一份过去
/// 就会变成改了一边忘了另一边。
fn displayable(url: &str) -> &str {
    // about:blank 也算 —— 页面自己可能跳到那儿（比如 target=_blank 的中间态）。
    if url == BLANK_PAGE || url == "about:blank" {
        return "";
    }
    url
}

/// 地址栏能不能跳到这个地址。
///
/// `file://` **在**放行之列。地址栏里输一个本地路径去看一份 HTML 是这个
/// 面板的既有用法（前端的 `normalize()` 专门为它拼 `file://`），模型侧的
/// Browser 工具也按设计支持它。
///
/// `[取舍]` 拿掉 `file://` 换不来安全。同一个威胁模型 —— webview 里有能
/// 发 IPC 的注入点 —— 下面，攻击者手上还有 `term_open`（任意 cwd 起登录
/// shell）加 `term_write`，那是完整的代码执行。挡住读文件的一条支路、
/// 留着执行任意命令的主路，只是把一个真实功能换成了假的安心感。
///
/// 真正没有正当用途的是 `javascript:` 和 `data:`:地址栏里输前者是经典的
/// 自我 XSS，后者能凭空造一个页面冒充站点。用白名单而不是黑名单，是为了
/// 让 `chrome://`、`devtools://` 这些将来才出现的 scheme 默认不通。
pub fn panel_navigable(url: &str) -> bool {
    // 按前缀比而不是"取 `:` 前面那段"：后者会把 `https:/\/\evil` 这类
    // 畸形串判成 https，而真正解析它的是 CEF，不是我们。
    //
    // 比的是字节。按 `&url[..7]` 切字符串的话，地址栏里打一个中文就会切在
    // 字符中间 —— 那是一条 panic，不是一次拒绝。
    let u = url.as_bytes();
    ["http://", "https://", "file://"]
        .iter()
        .any(|p| u.len() > p.len() && u[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
}

/// 处理一个被 Fetch 暂停的请求:匹配规则就拦/伪造，否则放行。
///
/// `[约束]` 每条路径最后都要给 CDP 一个确定的答复（fail / fulfill /
/// continue）。任何一条漏掉，那个请求就永远挂着，页面随之卡死。
///
/// 掐断和原样放行没有可拒的参数，用 `cdp_no_wait` 发完就走。伪造和改包的
/// 参数来自规则，浏览器可能不收（不许改的头、不认识的状态码）—— 不收就等于
/// 没答复，所以要看回音，见 [`answer_paused`]。
async fn handle_request_paused(
    browser: &Arc<Browser>,
    intercept: &Arc<Mutex<HashMap<TabId, Vec<InterceptRule>>>>,
    tab: TabId,
    payload: &serde_json::Value,
) {
    let params = &payload["params"];
    let Some(request_id) = params["requestId"].as_str() else {
        return;
    };
    let url = params["request"]["url"].as_str().unwrap_or_default();

    let matched = {
        let guard = intercept.lock().await;
        guard
            .get(&tab)
            .and_then(|rules| rules.iter().find(|r| url.contains(&r.needle)).cloned())
    };
    let (action, failure) = match matched {
        Some(r) => (Some(r.action), r.failure),
        None => (None, Arc::default()),
    };

    match action {
        Some(InterceptAction::Block) => {
            let _ = browser.cdp_no_wait(
                tab,
                "Fetch.failRequest",
                serde_json::json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
            );
        }
        Some(InterceptAction::Fulfill { status, body }) => {
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
            // 状态短语要自己给：Chromium 只认得标准状态码，299、520 这类不给
            // 短语就直接拒掉。
            let phrase = u16::try_from(status)
                .ok()
                .and_then(|s| reqwest::StatusCode::from_u16(s).ok())
                .and_then(|s| s.canonical_reason())
                .unwrap_or("Unknown");
            answer_paused(
                browser,
                tab,
                request_id,
                "Fetch.fulfillRequest",
                serde_json::json!({
                    "requestId": request_id,
                    "responseCode": status,
                    "responsePhrase": phrase,
                    "body": b64,
                }),
                failure,
            );
        }
        Some(InterceptAction::Modify {
            set_headers,
            remove_headers,
            body,
        }) => {
            let empty = serde_json::Map::new();
            let original = params["request"]["headers"]
                .as_object()
                .unwrap_or(&empty);
            let send_headers =
                !original.is_empty() || !set_headers.is_empty() || !remove_headers.is_empty();
            let mut req = serde_json::json!({ "requestId": request_id });
            if send_headers {
                req["headers"] = serde_json::Value::Array(modify_request_headers(
                    original,
                    &set_headers,
                    &remove_headers,
                    body.is_some(),
                ));
            }
            if let Some(b) = body {
                use base64::Engine as _;
                req["postData"] = serde_json::Value::String(
                    base64::engine::general_purpose::STANDARD.encode(b.as_bytes()),
                );
            }
            answer_paused(browser, tab, request_id, "Fetch.continueRequest", req, failure);
        }
        // 不匹配任何规则:原样放行。绝不把它漏在 paused。
        None => {
            let _ = browser.cdp_no_wait(
                tab,
                "Fetch.continueRequest",
                serde_json::json!({ "requestId": request_id }),
            );
        }
    }
}

/// 答复一个 paused 请求并看回音：浏览器不收就把请求掐断，原因记到规则上。
///
/// 掐断而不是原样放行：放行的话页面看起来一切正常，而模型以为改动已经生效 ——
/// "删掉鉴权头照样 200"会被当成漏洞报上去。掐断在页面上是一个看得见的网络错误。
///
/// `[约束]` 单开任务去等。这里跑在事件循环上，等一条回音就会耽误后面所有
/// 标签页的事件。
fn answer_paused(
    browser: &Arc<Browser>,
    tab: TabId,
    request_id: &str,
    method: &'static str,
    params: serde_json::Value,
    failure: Arc<std::sync::Mutex<Option<String>>>,
) {
    let browser = Arc::clone(browser);
    let request_id = request_id.to_owned();
    tokio::spawn(async move {
        let Err(e) = browser.cdp(tab, method, params).await else {
            return;
        };
        let why = match e {
            // 等答复期间页面走了、或规则被清空，请求已经不在了，不是规则的错。
            super::BrowserError::Cdp { message, .. } if message.contains("InterceptionId") => return,
            super::BrowserError::Cdp { message, .. } => message,
            other => other.to_string(),
        };
        tracing::warn!(method, %why, "拦截规则没能应用，掐断这个请求");
        if let Ok(mut f) = failure.lock() {
            *f = Some(why);
        }
        let _ = browser.cdp_no_wait(
            tab,
            "Fetch.failRequest",
            serde_json::json!({ "requestId": request_id, "errorReason": "Failed" }),
        );
    });
}

/// 按 Modify 规则合并 `Fetch.requestPaused` 里的请求头（增删改，不分大小写）。
///
/// 输出是 CDP `Fetch.continueRequest` 要的 `[{name, value}]` 数组。
/// 改请求体时顺手去掉旧的 Content-Length，交给浏览器按新 body 重算。
fn modify_request_headers(
    original: &serde_json::Map<String, serde_json::Value>,
    set_headers: &BTreeMap<String, String>,
    remove_headers: &[String],
    body_changed: bool,
) -> Vec<serde_json::Value> {
    let removed: Vec<String> = remove_headers
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .collect();
    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in original {
        let lk = k.to_ascii_lowercase();
        if removed.contains(&lk) || (body_changed && lk == "content-length") {
            continue;
        }
        headers.push((k.clone(), v.as_str().unwrap_or_default().to_owned()));
    }
    for (k, v) in set_headers {
        if let Some(slot) = headers
            .iter_mut()
            .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
        {
            slot.0 = k.clone();
            slot.1 = v.clone();
        } else {
            headers.push((k.clone(), v.clone()));
        }
    }
    headers
        .into_iter()
        .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
        .collect()
}

fn is_browser_bundle(path: &std::path::Path) -> bool {
    // 判据 = 里面的可执行文件存在，与 Browser::spawn 同源（executable_in）。
    // 只查目录存在的话，CI 为了过 tauri-build 资源检查造的空占位目录
    // 会被当成"有浏览器"，会话装上一个永远起不来的 HostBrowser。
    path.is_dir() && super::executable_in(path).is_file()
}

/// 打包好的浏览器在哪儿。
///
/// 开发时在 crate 的 target 下（`scripts/build-browser.sh` /
/// `scripts/build-browser.ps1` 的产物），发版后跟着主程序走。找不到时
/// 返回 `None` —— 调用方据此装 `NoBrowser`，工具会明确说用不了。
///
/// `RIOT_BROWSER_DIR` 优先：服务器上浏览器包常常和 riot-server 分开放
/// （单独一层镜像、系统包管理器装的目录）。给了但里面没有可执行文件就
/// 当没给 —— 和找不到一样装 `NoBrowser`，而不是去猜别的位置。
pub fn locate_app() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RIOT_BROWSER_DIR").filter(|s| !s.is_empty()) {
        let dir = PathBuf::from(dir);
        return is_browser_bundle(&dir).then(|| dir.canonicalize().unwrap_or(dir));
    }
    // 发版布局:macOS 在 Riot.app/Contents/Resources/riot-browser.app;
    // Windows / Linux 没有 bundle，整个目录铺在主程序旁边的 riot-browser/ 里。
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        #[cfg(not(target_os = "macos"))]
        let bundled = dir.join("riot-browser");
        #[cfg(target_os = "macos")]
        let bundled = dir.join("../Resources/riot-browser.app");
        if is_browser_bundle(&bundled) {
            return bundled.canonicalize().ok();
        }
    }
    // 开发布局（打包脚本的默认输出位置）
    #[cfg(not(target_os = "macos"))]
    const DEV_BUNDLE: &str = "../crates/riot-browser/target/bundle/riot-browser";
    #[cfg(target_os = "macos")]
    const DEV_BUNDLE: &str = "../crates/riot-browser/target/bundle/riot-browser.app";
    let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(DEV_BUNDLE);
    is_browser_bundle(&dev).then(|| dev.canonicalize().unwrap_or(dev))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// 面板发的每一种输入都要解析得了。
    ///
    /// 这几条 JSON 是照着 `src/bridge/index.ts` 里的 `BrowserInput` 抄的，
    /// 改字段名的话两边要一起改。盯着的是同一类失败：类型对不上时**编译不会
    /// 报错**，运行时也只是命令悄悄 reject —— 上一次的现象是滚轮完全不动，
    /// 而点击和打字都正常，看起来像 CDP 不支持滚动。
    #[test]
    fn 面板输入按前端的字段名解析() {
        let cases = json!([
            { "kind": "click", "x": 10.0, "y": 20.0, "button": "left" },
            { "kind": "move", "x": 10.0, "y": 20.0 },
            // 拖动中的移动带着按住的键；不带是"悬停"，两种都得认。
            { "kind": "move", "x": 10.0, "y": 20.0, "button": "left" },
            { "kind": "scroll", "x": 10.0, "y": 20.0, "deltaX": 0.0, "deltaY": -120.0 },
            { "kind": "text", "text": "你好" },
            { "kind": "compose", "text": "ni" },
            { "kind": "compose", "text": "" },
            { "kind": "key", "key": "Enter" },
        ]);
        for case in cases.as_array().expect("是数组") {
            serde_json::from_value::<Input>(case.clone())
                .unwrap_or_else(|e| panic!("{case} 解析失败：{e}"));
        }
    }

    /// Web 模式下面板比视口窄，渲染密度要跟着降，推流上限不能跟着降。
    ///
    /// 两头都是真实出过的问题：密度不降，Web 模式按 2560 宽渲染再缩回
    /// 一千像素，滚动比自适应模式卡一截；推流上限跟着密度一起降，面板上
    /// 的画面就只有一半的物理像素，糊。
    #[test]
    fn 缩小显示时渲染密度按显示得下的量给() {
        // Retina 上 1280 宽的页面缩进 500 宽的面板：屏幕上只有 1000 个物理
        // 像素，1× 渲染出的 1280 已经够。
        assert_eq!(render_scale(1280, 1500, 2.0, 500, 900), 1.0);
        // 面板宽一些：需要 1.25×，向上取到 1.5 这一档。
        assert_eq!(render_scale(1280, 1440, 2.0, 800, 900), 1.5);
        // 接近原尺寸就回到屏幕密度，不能糊。
        assert_eq!(render_scale(1280, 800, 2.0, 1100, 688), 2.0);
        // 高度顶到下限的宽扁面板：短边是高，按它算。
        assert_eq!(render_scale(1280, 600, 2.0, 1200, 300), 1.0);
        // 推流上限始终是面板的物理像素，和渲染密度无关。
        assert_eq!(cast_size(500, 900, 2.0), (1000, 1800));
    }

    /// 持续滚动时推流降到多大，以及哪些面板不降。
    #[test]
    fn 滚动时的推流上限按像素预算折() {
        // Retina 上 700×900 的自适应面板：静止 1400×1800（250 万像素），
        // 滚动时压到 70 万上下，比例不变。
        let (w, h) = motion_cast(700, 900, 2.0, (1400, 1800), 2.0).expect("该降");
        assert!((690_000..=710_000).contains(&(w * h)), "{w}x{h}");
        assert!((w as f64 / h as f64 - 700.0 / 900.0).abs() < 0.01);
        // 大面板：按预算要缩 2.6 倍，但最多缩到屏幕密度（每个 CSS 像素
        // 一个帧像素），再低文字就认不出了。
        assert_eq!(
            motion_cast(1200, 1000, 2.0, (2400, 2000), 2.0),
            Some((1200, 1000))
        );
        // 普通屏：一帧本来就是 1×，不降。
        assert_eq!(motion_cast(1200, 900, 1.0, (1200, 900), 1.0), None);
        // Web 模式的窄面板：页面按 1× 渲染，一帧 1236×773 不到一百万像素，
        // 省不了多少，不降。
        assert_eq!(motion_cast(1280, 800, 1.0, (1236, 1832), 2.0), None);
    }

    /// 连着滚才降清晰度；一格一格慢慢拨不降。
    #[test]
    fn 持续滚动才切到低清晰度() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // 触控板：每帧一次。第三次跨过门槛，之后不重复报。
        let mut s = Scrolling::default();
        assert!(!s.note(ms(0)));
        assert!(!s.note(ms(16)));
        assert!(s.note(ms(33)), "连着三次该切了");
        assert!(!s.note(ms(50)), "已经切过，不该再报一次");
        assert_eq!(s.settles_at(), Some(ms(50) + SCROLL_QUIET));

        // 停下之后回到正常，下一段手势重新数。
        s.settle();
        assert_eq!(s.settles_at(), None);
        assert!(!s.note(ms(1000)));

        // 鼠标滚轮慢慢拨：每格隔得比 SCROLL_GAP 远，永远数不到三。
        let mut s = Scrolling::default();
        for i in 0..10 {
            assert!(!s.note(ms(i * 250)), "第 {i} 格不该切");
        }
        assert_eq!(s.settles_at(), None);
    }

    /// 不缩小显示的时候，密度原样用屏幕的。
    ///
    /// 自适应模式视口和画面区相等，走的就是这条 —— 这次改动不该碰到它。
    #[test]
    fn 不缩小显示时渲染密度就是屏幕密度() {
        assert_eq!(render_scale(700, 900, 2.0, 700, 900), 2.0);
        assert_eq!(render_scale(700, 900, 1.25, 700, 900), 1.25);
        // 面板比视口还大（Web 模式开在宽屏上）：放大显示，更不能降。
        assert_eq!(render_scale(1280, 800, 2.0, 1600, 1000), 2.0);
        // 普通屏已经是下限，缩多少都还是 1。
        assert_eq!(render_scale(1280, 1500, 1.0, 500, 900), 1.0);
    }

    #[test]
    fn 两个轴的滚动距离都原样传下去() {
        // 方向也要对。取反的话页面会往相反方向滚，而那种错很容易被
        // 当成"触控板设置反了"放过去。
        //
        // 横轴是后补的。补之前这一层收都不收 deltaX，宿主往 CDP 里写死
        // 一个 0 —— 现象是竖着能滚、横着纹丝不动，看起来像页面本身
        // 没有横向滚动条。
        let input = serde_json::from_value::<Input>(json!({
            "kind": "scroll", "x": 1.0, "y": 2.0, "deltaX": 40.0, "deltaY": -120.0,
        }))
        .expect("解析");
        let Input::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } = input
        else {
            panic!("应当是 Scroll");
        };
        assert_eq!((x, y, delta_x, delta_y), (1.0, 2.0, 40.0, -120.0));
    }

    /// 摆一个"用过一阵子"的 `HostBrowser`，但不真的起进程。
    ///
    /// 启动是惰性的（第一次用到才 spawn），所以路径不存在无所谓 ——
    /// 这几个用例测的是崩溃之后这一层怎么收拾自己记着的状态。
    fn 用过的() -> Arc<HostBrowser> {
        let hub = crate::browser::hub::BrowserHub::new(
            PathBuf::from("/nonexistent/riot-browser.app"),
            PathBuf::from("/nonexistent/profile"),
        );
        let host = HostBrowser::new(hub);
        {
            let mut tabs = host.tabs.try_lock().expect("刚建好，没人抢");
            tabs.order = vec![1, 2, 3];
            tabs.active = 2;
            tabs.scratch = HashSet::from([2, 3]);
        }
        host
    }

    /// ShowBrowser 摆给用户的那一页从此不是临时页；别的临时页照旧。
    ///
    /// 盯着的是"模型说了给你看、轮一结束页没了"：面板要等前端收到工具
    /// 结果才打开，轮次常常先一步结束，等不到上屏那一下。
    #[tokio::test]
    async fn 交给用户的当前页不再是临时页() {
        let host = 用过的();
        let out = host.browse(Nav::KeepTab).await.expect("不需要浏览器进程");
        assert!(out.is_empty());
        assert_eq!(host.tabs.lock().await.scratch, HashSet::from([3]));
    }

    /// 崩溃之后，按标签页号存的东西必须一个不留。
    ///
    /// 盯着的是"面板上有标签、点了全都没反应"这一类:那些号在新进程里
    /// 一个都不存在，发过去的每条命令都在子进程那边被丢掉，而没有任何一条
    /// 报错说得出"那些页早就没了"。
    #[tokio::test]
    async fn 崩溃清理丢掉所有标签页号() {
        let host = 用过的();
        *host.streaming.lock().await = Some(2);
        host.taps
            .lock()
            .await
            .insert(1, crate::browser::taps::EventTaps::default());
        host.intercept.lock().await.insert(1, Vec::new());
        *host.snap_refs.lock().await = Some((1, None, HashMap::new()));

        host.forget_crashed().await;

        {
            let tabs = host.tabs.lock().await;
            assert!(
                tabs.order.is_empty(),
                "幻影标签页会让面板上每一下点击都静默失败"
            );
            assert_eq!(tabs.active, 0, "0 不是合法的号，正是「什么都没打开」");
            assert!(tabs.scratch.is_empty(), "号不复用，留着只是白占");
        }
        assert!(host.streaming.lock().await.is_none());
        assert!(host.taps.lock().await.is_empty());
        assert!(host.intercept.lock().await.is_empty());
        assert!(host.snap_refs.lock().await.is_none());
    }

    /// 面板尺寸要留着。
    ///
    /// 清掉的话，重开后的第一页会停在子进程那个 1280×800 的初值上 ——
    /// 前端只在尺寸**变化**时才发 resize，而崩溃前后面板尺寸没变，于是
    /// 没有任何一次 resize 来纠正它:画面带黑边、页面里的字被缩小，
    /// 一直到用户拖一下窗口。
    #[tokio::test]
    async fn 崩溃清理不碰面板尺寸() {
        let host = 用过的();
        *host.view.lock().await = Some((800, 600, 2.0));
        host.forget_crashed().await;
        assert_eq!(*host.view.lock().await, Some((800, 600, 2.0)));
    }

    /// 等开页的人要立刻收到坏消息。
    ///
    /// 那条 `TabOpened` 本该由已经没了的那个进程送来，永远不会到。不叫醒
    /// 的话它们各自等满 10 秒，而那十秒里"新建标签页"这个按钮只是僵着。
    #[tokio::test]
    async fn 崩溃清理叫醒等开页的人() {
        let host = 用过的();
        let (tx, rx) = oneshot::channel();
        host.opening.lock().await.insert(9, tx);

        host.forget_crashed().await;

        assert!(rx.await.is_err(), "唤醒端要被丢掉，等待者才会立刻失败");
        assert!(host.opening.lock().await.is_empty());
    }

    /// 历史两头的按钮要是灰的。
    ///
    /// 不灰的后果不是"按了没反应"这么轻:后退键在第一条上按下去，如果
    /// 越界没拦住而是按下标去取 id，取到的会是别的条目 —— 页面跳到一个
    /// 用户没去过的地方。
    #[test]
    fn 历史两头的前进后退是灰的() {
        let entries = vec![
            json!({ "id": 1, "url": "https://a.example/" }),
            json!({ "id": 2, "url": "https://b.example/" }),
            json!({ "id": 3, "url": "https://c.example/" }),
        ];

        let first = info_at(1, &entries, 0);
        assert_eq!(first.url, "https://a.example/");
        assert!(!first.can_back, "第一条不该能后退");
        assert!(first.can_forward);

        let middle = info_at(1, &entries, 1);
        assert!(middle.can_back && middle.can_forward, "中间两头都能走");

        let last = info_at(1, &entries, 2);
        assert!(last.can_back);
        assert!(!last.can_forward, "最后一条不该能前进");
    }

    #[test]
    fn 地址栏认_http_https_和本地文件() {
        assert!(panel_navigable("https://example.com"));
        assert!(panel_navigable("http://localhost:5173/x"));
        assert!(panel_navigable("HTTPS://Example.COM"), "协议名大小写不敏感");
        // 输一个本地路径看 HTML 是这个面板的既有用法，前端的 normalize()
        // 专门为它拼 file://。拒掉它只会让那两行变成死代码。
        assert!(panel_navigable("file:///Users/me/page.html"));

        for bad in [
            // 地址栏里输它就是自我 XSS
            "javascript:alert(1)",
            // 凭空造一个页面冒充站点
            "data:text/html,<script>fetch('//evil')</script>",
            // 用白名单的理由：这些默认就不通，不用逐个想起来去堵
            "chrome://net-internals",
            "devtools://devtools/bundled/x.html",
            "about:blank",
            // 协议后面什么都没有，CEF 会怎么补是它的事，不该由这里替它猜。
            "http://",
            "https://",
            "file://",
            "",
            // 地址栏里打中文（搜索词、或者粘错东西）。按字节比之前这里是
            // 一条 panic —— 切在字符中间。
            "中文搜索词",
            "ht中tp://x",
        ] {
            assert!(!panel_navigable(bad), "{bad} 不该放行");
        }
    }

    /// 起始空白页在地址栏里是空的。
    ///
    /// 漏掉这一层的现象:打开面板第一眼，地址栏里躺着一串 `data:text/html,`
    /// —— 用户会以为那是刚才自己输错的东西，或者以为面板坏了。
    #[test]
    fn 空白页不出现在地址栏里() {
        for blank in [BLANK_PAGE, "about:blank"] {
            let entries = vec![json!({ "id": 1, "url": blank })];
            assert_eq!(info_at(1, &entries, 0).url, "", "{blank} 该显示成空");
        }
        // 真实地址一个字都不能动 —— 包括那些恰好也是 data: 的。
        let real = "data:text/html,<h1>hi</h1>";
        let entries = vec![json!({ "id": 1, "url": real })];
        assert_eq!(info_at(1, &entries, 0).url, real);
    }

    #[test]
    fn 没有历史时工具栏整个是空的() {
        // currentIndex 在浏览器刚起来、还没有任何文档时会是 -1。
        // 那时候拿它去索引会 panic，或者（更隐蔽）折回表尾拿到最后一条。
        assert_eq!(
            info_at(1, &[], -1),
            TabInfo {
                id: 1,
                ..TabInfo::default()
            }
        );
        assert_eq!(
            info_at(1, &[json!({ "url": "x" })], -1),
            TabInfo {
                id: 1,
                ..TabInfo::default()
            }
        );
    }

    /// 机密值送到某个 host：每个用到的值的范围都得允许；有一个不允许就拒，
    /// 拒绝信息里只有 host，没有值。
    #[test]
    fn 范围复核要每个值都允许() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert!(check_scopes(&[s(&["web:app.test"]), s(&["*"])], "app.test").is_ok());
        assert!(check_scopes(&[s(&["web:*.app.test"])], "login.app.test").is_ok());
        let err = check_scopes(&[s(&["web:app.test"]), s(&["web:other.test"])], "app.test")
            .expect_err("第二个值不许去 app.test");
        assert!(matches!(&err, InteractError::Target(m) if m.contains("app.test")), "{err:?}");
        assert!(check_scopes(&[s(&["web:app.test"])], "").is_err(), "不是网页的不许");
    }

    #[test]
    fn 改包合并请求头并去掉旧长度() {
        let orig = json!({
            "Accept": "application/json",
            "X-Old": "1",
            "Content-Length": "12",
        });
        let orig = orig.as_object().expect("对象");
        let set: BTreeMap<String, String> = BTreeMap::from([
            ("x-old".to_owned(), "2".to_owned()),
            ("X-New".to_owned(), "yes".to_owned()),
        ]);
        let out = modify_request_headers(orig, &set, &["accept".to_owned()], true);
        let pairs: Vec<(String, String)> = out
            .iter()
            .map(|h| {
                (
                    h["name"].as_str().unwrap_or_default().to_owned(),
                    h["value"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        assert!(!pairs.iter().any(|(k, _)| k.eq_ignore_ascii_case("accept")));
        assert!(!pairs
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length")));
        assert!(pairs.contains(&("x-old".to_owned(), "2".to_owned())));
        assert!(pairs.contains(&("X-New".to_owned(), "yes".to_owned())));
    }
}
