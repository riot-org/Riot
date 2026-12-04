import { useCallback, useEffect, useRef, useState } from "react";

import {
  type BrowserFrame,
  type BrowserInput,
  type PanelState,
  type TabInfo,
  browserHistory,
  browserInput,
  browserNavigate,
  browserPick,
  browserPickClear,
  browserPickHover,
  browserReload,
  browserResize,
  browserSelection,
  encodePickForComposer,
  openBrowser,
} from "../bridge";
import { useHostReconnectTick } from "../hooks/useHostLink";
import { useT } from "../i18n";

/**
 * 内置浏览器面板。
 *
 * 画面是宿主推来的 JPEG 帧，输入原路打回页面。看起来像内嵌了一个浏览器，
 * 实际是另一个进程在渲染 —— 那个进程跑的是 CEF，而它必须活在自己的
 * `.app` 里（见 crates/riot-browser）。
 *
 * 页面标签不在这里：它们展开在抽屉顶部的工作台标签栏上（见 Workbench），
 * 页面状态由 App 级的 useBrowserPanel 持有、经 props 传进来 —— 面板只在
 * 激活时挂载，状态跟着面板走的话，切去别的标签页面标签就消失了。
 * 这里剩下的是画面、地址栏和输入转发。
 *
 * # 为什么不用 iframe
 *
 * iframe 只能显示，读不到跨域页面的 DOM、截不了图、也拿不到 console。
 * 而这个面板存在的意义正是"你和模型看同一个东西" —— 模型那边靠 CDP，
 * 面板这边靠帧流，两者看的是同一个渲染结果。
 */
export function BrowserPanel({
  sessionId,
  panel,
  onPanel,
  onPatchTab,
  onSendToComposer,
}: {
  sessionId: string;
  /** 页面状态（App 持有）。地址栏、前进后退的可用性都从它派生。 */
  panel: PanelState;
  /** 整个状态的回写（openBrowser 的首推走这里）。 */
  onPanel: (s: PanelState) => void;
  /** 单页信息的回写（前进后退的回值，作用在激活页上）。 */
  onPatchTab: (info: TabInfo) => void;
  /** 取件命中的元素文本塞进对话输入框（不直接发 —— 用户还要补指令）。
   *  没传就退回复制到剪贴板。 */
  onSendToComposer?: (text: string) => void;
}) {
  const { t } = useT();
  /**
   * 收到过画面没有。只在第一帧翻一次 —— 帧本身不进 React 状态。
   *
   * `[约束]` 不能每帧 setState。一帧就是一次整棵子树的重渲染，15~30fps
   * 下主线程全花在 React 提交上，输入事件被挤在后面，表现就是"看着卡、
   * 点着也卡"。画面走 canvas 直绘（见 paint），React 只管空状态的切换。
   */
  const [hasFrame, setHasFrame] = useState(false);
  /** 画布。帧解码完直接画上来，不经过 React。 */
  const canvasRef = useRef<HTMLCanvasElement>(null);
  /** 最近一帧的 CSS 尺寸。toPage 的坐标换算靠它。 */
  const frameSize = useRef<{ w: number; h: number } | null>(null);
  /** 正在解码一帧。期间到的新帧放 nextFrame，解完立刻画它。 */
  const painting = useRef(false);
  /**
   * 等着画的下一帧。永远只留最新的一帧 —— 解码追不上推流时，追着播
   * 旧帧只会让画面越来越落后于手上的操作。丢帧丢的是中间过程，
   * 最终画面永远是最新的。
   */
  const nextFrame = useRef<BrowserFrame | null>(null);
  const [address, setAddress] = useState("");
  const [busy, setBusy] = useState(false);
  /**
   * 取件模式。开着时，鼠标移到哪个元素上就在页面里高亮哪个（像 DevTools
   * 的元素审查），点一下把它的选择器交给模型（见 browserPick）——用户
   * 比划一下就能把可见元素落成 selector，省得用文字描述"左上角那个蓝按钮"。
   *
   * 高亮画在页面里（宿主注入的 overlay，随 screencast 一起来），不在面板上
   * 加任何横条 —— 横条会把画面往下挤，一开一关地抖。
   */
  const [pickMode, setPickMode] = useState(false);
  /** 导航失败给一行原因 —— 之前 go() 无 catch，慢站/打不开时画面停在原地，
   *  用户分不清"在加载/挂了/没点上"。 */
  const [navError, setNavError] = useState("");
  const viewRef = useRef<HTMLDivElement>(null);
  const imeRef = useRef<HTMLTextAreaElement>(null);
  /** 上一次点击的位置。输入法的候选窗口贴着它弹。 */
  const [caret, setCaret] = useState({ x: 0, y: 0 });
  const addressRef = useRef<HTMLInputElement>(null);
  /**
   * 地址栏 IME：确认候选/上屏英文时，keydown(Enter) 常在 compositionend
   * 之后到达，此时 isComposing 已是 false，会被误当成导航。用 ref 盖住
   * 这一拍 —— 和对话输入同一套坑。
   */
  const addressIme = useRef(false);
  /**
   * 视口模式。自适应＝页面按面板的实际尺寸渲染（所见即面板）；Web＝按
   * 桌面宽度渲染，再整体缩小塞进面板。
   *
   * 面板窄的时候页面会切进移动端布局，模型的整页截图也跟着变窄 ——
   * 而用户常常正想确认"桌面版长什么样"。Web 模式把渲染宽度和面板宽度
   * 解耦，用户和模型看到的都是桌面版。
   */
  const [viewMode, setViewMode] = useState<ViewMode>(() =>
    localStorage.getItem(VIEW_MODE_KEY) === "web" ? "web" : "fit",
  );

  /** 换模式并记住。这是"怎么看页面"的个人偏好，跨会话、跨重启生效。 */
  const switchMode = (mode: ViewMode) => {
    setViewMode(mode);
    localStorage.setItem(VIEW_MODE_KEY, mode);
  };

  /**
   * 地址栏跟着激活页走（panel 是 App 持有的 props，轮询也在那边）。
   *
   * `[约束]` 地址栏有焦点的时候一个字都不能动 —— 那时候它属于用户。
   *
   * 判据必须是**真实焦点**，不能是自己记的一个"正在编辑"标志。之前记标志
   * 的版本在提交地址时把它清掉了（想着"提交完就该跟页面走"），可输入框还
   * 握着焦点 —— 于是用户接着打的每一个字都被一秒一次的同步冲掉，地址栏
   * 像有人在抢着输入，而且怎么都打不完一个地址。
   */
  useEffect(() => {
    const url = panel.tabs.find((t) => t.id === panel.active)?.url ?? "";
    if (document.activeElement !== addressRef.current) setAddress(url);
  }, [panel]);

  /**
   * 把一帧画到 canvas 上。
   *
   * `createImageBitmap` 的解码是异步的、不占布局和绘制的档期 ——
   * 这正是不用 `<img src="data:...">` 的原因:data URL 每帧都要在主线程
   * 上解析几百 KB 的字符串再同步解码 JPEG，滚动时一卡一卡的就是它。
   *
   * `[约束]` 一次只解一帧。解码期间来的新帧放进 nextFrame（只留最新），
   * 解完接着画 —— 不排队。排队的话，解码一旦慢于推流，队伍只会越来越长，
   * 画面对操作的延迟跟着一路涨。
   */
  const paint = useCallback((f: BrowserFrame) => {
    painting.current = true;
    createImageBitmap(new Blob([f.data], { type: "image/jpeg" }))
      .then((bmp) => {
        const canvas = canvasRef.current;
        if (canvas) {
          // 改尺寸会清空画布，所以只在真的变了的时候改。
          if (canvas.width !== bmp.width || canvas.height !== bmp.height) {
            canvas.width = bmp.width;
            canvas.height = bmp.height;
          }
          canvas.getContext("2d")?.drawImage(bmp, 0, 0);
          frameSize.current = { w: f.width, h: f.height };
        }
        bmp.close();
      })
      .catch(() => {
        // 坏一帧就丢一帧。下一帧马上就到，报错没人能做什么。
      })
      .finally(() => {
        painting.current = false;
        const next = nextFrame.current;
        nextFrame.current = null;
        if (next) paint(next);
      });
  }, []);

  const onFrame = useCallback(
    (f: BrowserFrame) => {
      setHasFrame(true); // 同值 setState 会被 React 跳过，不会每帧重渲染
      if (painting.current) {
        nextFrame.current = f;
      } else {
        paint(f);
      }
    },
    [paint],
  );

  // 网页版重连后帧通道已作废：靠它把 open/close 这一对重跑一遍。
  const reconnectTick = useHostReconnectTick();
  useEffect(() => {
    // 第三个参数让标签组在浏览器就绪的那一刻就填上，不用等下一次定时同步 ——
    // 浏览器起来本身就要一秒，再叠一个轮询间隔就是两秒的空白。
    const sub = openBrowser(sessionId, onFrame, onPanel);
    return () => {
      sub.unsubscribe();
      // 只停宿主的 JPEG 编码 —— 没人看的时候继续推是白烧 CPU。
      // 浏览器进程和标签页都留着：收起面板 ≠ 关浏览器，切去看一眼
      // 改动再切回来，页面还是原样。
      // 关的是**这一次**订阅（带序号）：StrictMode 下这个 cleanup 和紧跟的
      // 下一次 openBrowser 在宿主侧是并发的，不带序号会把新的一并关掉。
      void sub.close().catch(() => {});
    };
  }, [sessionId, onPanel, onFrame, reconnectTick]);

  /**
   * 让页面的视口和画面区一样大、一样清晰。
   *
   * `[约束]` 画面区尺寸变了必须同步过去。页面按 1280×800 渲染、而面板是
   * 竖着的一条时，等比缩放后上下会各留出两百多像素的黑边 —— 用户看到的是
   * "页面只占中间一条"，而且整页被缩到六成，16px 的字只剩九个像素高。
   * 同步之后帧和面板同比例，正好铺满，页面也是 1:1 显示。
   *
   * `[约束]` 像素密度也要一起给。Retina 上面板占的是两倍物理像素，帧却是
   * 按一倍出的 —— 浏览器把它放大一倍铺上去，文字边缘全是虚的。这种糊
   * 尤其难归因：内容、比例、点击位置全对，看起来只像是画质差。
   *
   * Web 模式下宽度不跟面板，钉在 WEB_WIDTH 上；高度按面板比例折算，
   * 但不超过桌面屏的比例（见 WEB_MAX_HEIGHT 的说明）。面板比那更高时
   * 画面铺满宽度、上下居中留空；坐标换算在 toPage 里按内容矩形做，
   * 不受影响。
   */
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;

    let timer: number | undefined;
    let last = "";
    /** 上一条尺寸还没回来。期间又变了只记一笔（stale），回来再发最新的。 */
    let busy = false;
    let stale = false;
    let sentAt = 0;
    let alive = true;
    /** 量一次、有变化就上报。没什么可报的（太小、和上次一样）返回 null。 */
    const push = (): Promise<void> | null => {
      const vw = view.clientWidth;
      const vh = view.clientHeight;
      // 刚挂上还没布局时量到的是 0。0 尺寸的视口在 CEF 那边等同于"看不见"，
      // 从此不再出帧 —— 画面会停在最后一帧，而且不报错。
      if (vw < MIN_VIEWPORT || vh < MIN_VIEWPORT) return null;
      const scale = window.devicePixelRatio || 1;
      const web = viewMode === "web";
      const width = web ? WEB_WIDTH : vw;
      const height = web
        ? Math.min(
            WEB_MAX_HEIGHT,
            Math.max(WEB_MIN_HEIGHT, Math.round((vh / vw) * WEB_WIDTH)),
          )
        : vh;
      // `[约束]` 画面区尺寸也要进去重的 key。Web 模式下视口宽钉死、高度常常
      // 顶在上限，面板拖宽拖窄时前三个数一个都不变 —— 不带 vw/vh 就不会
      // 再上报，而宿主的推流上限和渲染密度都是按画面区算的，会一直停在
      // 旧面板的值上（拖宽了糊，拖窄了白渲染）。自适应模式下两组数相等。
      const key = `${width}x${height}@${scale}/${vw}x${vh}`;
      if (key === last) return null;
      last = key;
      return browserResize(sessionId, width, height, scale, vw, vh).catch(() => {});
    };

    // 节流，不是防抖。拖分隔线 / 拖窗口时 ResizeObserver 每帧都回调：
    // - 防抖（等尺寸停稳再报）的话，拖动全程一条都发不出去，页面要到松手
    //   才跟上，中间一直是旧尺寸的帧缩在画面区里、两边留空；
    // - 每帧都报的话，页面一直在重排，画面反而整个卡住。
    // 所以是"起手立发、拖动中按固定间隔发最新值、停下再补一条"。
    //
    // `[约束]` 同一时刻只许一条在路上（busy）。每条尺寸在宿主那边是一次
    // 重排外加重开推流，页面重的时候一条要几十毫秒 —— 不等它回来就接着
    // 发，命令会在宿主那头排起队，画面对手上动作的延迟一路涨，松手之后
    // 还要把攒下的旧尺寸挨个过一遍。回来之后直接量最新的，中间的全跳过。
    const sync = () => {
      if (busy) {
        stale = true;
        return;
      }
      const wait = sentAt + RESIZE_GAP_MS - performance.now();
      if (wait > 0) {
        // 已经约了就不再约：到点时 push 现量，拿到的本来就是最新尺寸。
        timer ??= window.setTimeout(() => {
          timer = undefined;
          sync();
        }, wait);
        return;
      }
      const sent = push();
      if (!sent) return;
      busy = true;
      sentAt = performance.now();
      void sent.then(() => {
        busy = false;
        if (alive && stale) {
          stale = false;
          sync();
        }
      });
    };

    const observer = new ResizeObserver(sync);
    observer.observe(view);

    // 窗口从外接屏拖回内置屏时，CSS 尺寸一点没变，只有密度变了 ——
    // ResizeObserver 不会响。没有这条监听的话，画面会一直按上一块屏的
    // 密度出，直到下一次拖动窗口。
    //
    // 每次变完要重新挂：这个查询问的是"密度还是不是 X"，而 X 是挂的那一刻
    // 的值。不重挂的话，1.5 换到 3 这种两头都不等于 X 的跳变一声不响。
    let media: MediaQueryList | null = null;
    const onDensity = () => {
      sync();
      watchDensity();
    };
    const watchDensity = () => {
      media?.removeEventListener("change", onDensity);
      media = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
      media.addEventListener("change", onDensity);
    };
    watchDensity();

    sync();

    return () => {
      alive = false;
      observer.disconnect();
      media?.removeEventListener("change", onDensity);
      window.clearTimeout(timer);
    };
    // reconnectTick：重连后宿主可能重起了推流，尺寸要再推一次（`last` 归零）。
  }, [sessionId, viewMode, reconnectTick]);

  /**
   * DOM 坐标 → 页面坐标。
   *
   * `[约束]` 必须按帧的真实尺寸换算，不能直接用鼠标事件的 offsetX/Y。
   * 画面是等比缩放后铺在面板里的，两者的比例通常不是 1 —— 不换算的话
   * 点击会系统性地偏，而且窗口越窄偏得越多。
   *
   * `[约束]` 换算的参照系是 contain 之后的**内容矩形**，不是 img 的元素框。
   * 两者在帧和面板同比例时重合（自适应模式的常态），但 Web 模式下帧是
   * 桌面比例、面板是竖条，contain 会居中留边 —— 按元素框算的话，留边
   * 越宽点击偏得越多。
   *
   * `[约束]` 内容矩形的位置要和样式里的 `object-position: center` 对齐：
   * 两个方向都居中。两边各算各的话，画面在一处、点击按另一处算，整页的
   * 点击都偏出半条留边。
   */
  const toPage = useCallback((e: { clientX: number; clientY: number }): {
    x: number;
    y: number;
    s: number;
  } | null => {
    const canvas = canvasRef.current;
    const size = frameSize.current;
    if (!canvas || !size || !size.w || !size.h) return null;
    const r = canvas.getBoundingClientRect();
    if (r.width === 0 || r.height === 0) return null;
    // 比例用 CSS 尺寸算。canvas 的位图是物理像素（CSS × 密度），
    // 两者同比，而页面坐标要的是 CSS 像素。
    const s = Math.min(r.width / size.w, r.height / size.h);
    const left = r.left + (r.width - size.w * s) / 2;
    const top = r.top + (r.height - size.h * s) / 2;
    const x = (e.clientX - left) / s;
    const y = (e.clientY - top) / s;
    // 点在留边上不算点在页面里。硬夹回页面范围的话，点黑边会命中
    // 页面边缘的元素 —— 用户明明什么都没点到，页面却有反应。
    if (x < 0 || y < 0 || x > size.w || y > size.h) return null;
    return { x, y, s };
  }, []);

  const send = useCallback(
    (input: BrowserInput) => void browserInput(sessionId, input).catch(() => {}),
    [sessionId],
  );

  /**
   * 攒着还没发的移动/滚轮。
   *
   * `[约束]` 这两类不能逐事件发。触控板一秒出上百个事件，每个都是一次
   * IPC 往返，和帧传输挤同一条主线程 —— 滚得越快画面越卡，正好和用户的
   * 预期相反。节流的形状是"起手立发、帧内合并"（见 scheduleFlush）:
   * 滚轮增量累加、位置取最新，页面收到的滚动总量一点不少。
   * 按下/抬起/按键不合并 —— 它们是离散动作，丢一个语义就变了。
   */
  const pending = useRef<{
    move?: { x: number; y: number; button?: string };
    scroll?: { x: number; y: number; deltaX: number; deltaY: number };
  }>({});
  const flushTimer = useRef<number | undefined>(undefined);

  /**
   * 把攒着的立刻发出去。
   *
   * `[约束]` 按下/抬起之前必须调它。页面看到的顺序得是"移到那儿、再按下"
   * —— 攒着的移动排在按下后面的话，拖拽的起点就偏了。
   */
  const flushInputs = useCallback(() => {
    if (flushTimer.current !== undefined) {
      cancelAnimationFrame(flushTimer.current);
      flushTimer.current = undefined;
    }
    const p = pending.current;
    pending.current = {};
    if (p.move) send({ kind: "move", ...p.move });
    if (p.scroll) send({ kind: "scroll", ...p.scroll });
  }, [send]);

  const scheduleFlush = useCallback(() => {
    // 帧内的后续事件只累积，等尾巴上的 rAF 一起走。
    if (flushTimer.current !== undefined) return;
    // 一段手势的**第一个**事件立刻发,不等 rAF —— 攒到下一帧平白多
    // 0~16ms,而"跟手"恰恰取决于手指刚动那一下画面多快响应。代价是
    // 持续滚动时每帧最多两次 IPC(头一次+尾一次),量级无碍。
    flushInputs();
    flushTimer.current = requestAnimationFrame(() => {
      flushTimer.current = undefined;
      flushInputs();
    });
  }, [flushInputs]);

  /**
   * 取件模式的悬停高亮节流。mousemove 一秒几十上百个，每个都打一次
   * 命中测试太费 —— 每帧最多发一次，坐标取最新（和滚动/移动同一套思路）。
   */
  const hoverRaf = useRef<number | undefined>(undefined);
  const hoverPos = useRef<{ x: number; y: number } | null>(null);
  /** 取件的这一下 mousedown 已经消费掉了，别让紧跟的 mouseup 作为裸抬起
   *  转发给页面（取件时没发过 down，孤零零一个 up 语义不对）。 */
  const pickedDown = useRef(false);
  /**
   * 正在进行的单指拖动。手机上手指滑动只产生 touch 事件，不产生 wheel ——
   * 这里把它折成滚轮增量走同一条 scroll 通道，页面才会跟着滚。
   * `moved` 记录有没有越过点按抖动阈值：没越过的是点按，交给浏览器合成
   * 的 mousedown/mouseup（现有链路），这里不插手。
   */
  const touch = useRef<{ id: number; x: number; y: number; moved: boolean } | null>(null);
  /**
   * 此刻按着的鼠标键（面板坐标系里的 down 之后、up 之前）。移动事件要带上
   * 它页面才认拖动（见 bridge 的 `move` 说明）。同时记住最后一个页面坐标：
   * 手指/鼠标拖出面板再松开时，抬起落不到面板上，得在那个位置补一个 up，
   * 否则页面停在"按住"态 —— 下一次点击变成拖选的延续。
   */
  const held = useRef<{ button: string; x: number; y: number } | null>(null);
  const scheduleHover = useCallback(() => {
    if (hoverRaf.current !== undefined) return;
    hoverRaf.current = requestAnimationFrame(() => {
      hoverRaf.current = undefined;
      const p = hoverPos.current;
      if (p) void browserPickHover(sessionId, p.x, p.y).catch(() => {});
    });
  }, [sessionId]);

  // 退出取件模式（或面板卸载）时撤掉页面里的高亮框。点选完成也走这条
  // —— 点完会 setPickMode(false)，cleanup 顺带清掉高亮。
  useEffect(() => {
    if (!pickMode) return;
    return () => {
      if (hoverRaf.current !== undefined) {
        cancelAnimationFrame(hoverRaf.current);
        hoverRaf.current = undefined;
      }
      void browserPickClear(sessionId).catch(() => {});
    };
  }, [pickMode, sessionId]);

  // 卸载时把没发完的丢掉 —— 面板都没了，页面不需要最后那半下滚动。
  useEffect(
    () => () => {
      if (flushTimer.current !== undefined) cancelAnimationFrame(flushTimer.current);
    },
    [],
  );

  // `[约束]` 画面区里不许发生外壳 webview 的文字选区。
  //
  // 画面是一整张 canvas。macOS 的 WebKit 在右键时会**先把光标下的元素选中**
  // 当作菜单目标（源码里那一步的注释是 "context menu events are always
  // allowed to perform a selection"，连 canvas 上的 user-select:none 都拦
  // 不住），而被选中的替换元素会被画上一层半透明蓝色。菜单本身在
  // onContextMenu 里拦掉了，选中态却留下 —— 现象是右键一下整个页面蒙上
  // 一层蓝，怎么点都不消，看起来像页面坏了。
  //
  // 这条路上唯一可取消的事件是 selectstart（React 没有对应的合成事件，
  // 只能挂原生监听）。掐掉它，选区根本不会建立。
  useEffect(() => {
    const el = viewRef.current;
    if (!el) return;
    const stop = (e: Event) => e.preventDefault();
    el.addEventListener("selectstart", stop);
    return () => el.removeEventListener("selectstart", stop);
  }, []);

  // 拖出面板再松手：抬起落在别处，面板的 onMouseUp 收不到。这里在 window
  // 上兜一手，按最后一个页面坐标补一个 up。面板内的抬起先经 React 根节点
  // 处理、把 held 清掉，到这儿已经是 null，不会发两次。
  useEffect(() => {
    const onUp = (e: MouseEvent) => {
      const h = held.current;
      if (!h) return;
      held.current = null;
      flushInputs();
      send({ kind: "up", x: h.x, y: h.y, button: mouseButton(e.button), clickCount: 1 });
    };
    window.addEventListener("mouseup", onUp);
    return () => window.removeEventListener("mouseup", onUp);
  }, [flushInputs, send]);

  /**
   * 把页面里选中的文本复制到**面板这一侧**的剪贴板。⌘C / Ctrl+C 走这里。
   *
   * `[约束]` 剪贴板写入必须在用户手势的同一个调用栈里**同步发起**。选区
   * 文本要跨进程去取，等它回来再 writeText，WebKit 已经不认这是用户
   * 手势（NotAllowedError）。给 ClipboardItem 传一个 Promise 能两全：
   * 写入同步发起，内容异步到位。Promise 一拒绝写入就整体作废、剪贴板
   * 原样不动 —— 页面里什么都没选时靠这条避免把用户剪贴板清空。
   * 不支持 ClipboardItem 的环境退回 writeText（那时手势约束通常也松）。
   */
  const copySelection = useCallback(() => {
    const text = browserSelection(sessionId).then((t) => {
      if (!t) throw new Error("empty");
      return t;
    });
    // 没选中（text 拒绝）或写不进剪贴板都静默：和原生浏览器里对着空选区
    // 按 ⌘C 一样，什么都不发生。
    if (typeof ClipboardItem !== "undefined" && navigator.clipboard?.write) {
      const blob = text.then((t) => new Blob([t], { type: "text/plain" }));
      void navigator.clipboard.write([new ClipboardItem({ "text/plain": blob })]).catch(() => {});
    } else {
      void text.then((t) => navigator.clipboard.writeText(t)).catch(() => {});
    }
  }, [sessionId]);

  const go = async () => {
    const url = normalize(address);
    if (!url) return;
    // 先把补全后的地址显示出来。之后交给同步 —— 用户输的是意图，该显示的
    // 是真的落在哪儿（重定向之后的地址、跳转到的登录页）。
    setAddress(url);
    setBusy(true);
    setNavError("");
    try {
      await browserNavigate(sessionId, url);
    } catch (e) {
      // DNS 错、拒绝连接 —— 画面停在原地，不给一行原因用户会以为是自己的问题。
      setNavError(t("panels.browser.navFailed", { error: String(e) }));
    } finally {
      setBusy(false);
    }
  };

  const step = (delta: number) =>
    void browserHistory(sessionId, delta).then(onPatchTab).catch(() => {});

  const active = panel.tabs.find((t) => t.id === panel.active);
  /** 画面该不该露出来。没画面、或停在空白页（且不在导航中）时给空状态。 */
  const showFrame = hasFrame && (Boolean(active?.url) || busy);
  /** 浏览器还在起（CEF 六个进程要一秒左右）。地址栏禁用并给出提示；
   *  工作台标签栏那边同一时刻显示占位标签（见 Workbench）。 */
  const starting = panel.tabs.length === 0;

  return (
    <div className="browser-panel">
      <div className="browser-bar">
        <button
          className="icon"
          onClick={() => step(-1)}
          disabled={!active?.canBack}
          title={t("panels.browser.back")}
        >
          <BackIcon />
        </button>
        <button
          className="icon"
          onClick={() => step(1)}
          disabled={!active?.canForward}
          title={t("panels.browser.forward")}
        >
          <ForwardIcon />
        </button>
        <button
          className="icon"
          onClick={() => void browserReload(sessionId).catch(() => {})}
          disabled={!active?.url}
          title={t("common.refresh")}
        >
          <ReloadIcon />
        </button>
        <div className="browser-address">
          {/* 加载中转个圈 —— 慢站上除此之外画面没有任何"在加载"的迹象 */}
          {busy ? <span className="browser-spinner" aria-label={t("common.loading")} /> : null}
          <input
            ref={addressRef}
            value={address}
            onChange={(e) => setAddress(e.target.value)}
            onFocus={(e) => e.currentTarget.select()}
            onCompositionStart={() => {
              addressIme.current = true;
            }}
            onCompositionEnd={() => {
              // compositionend 与确认用的 Enter 可能跨到下一个宏任务，
              // microtask 不够，用 setTimeout(0) 盖住这一拍。
              setTimeout(() => {
                addressIme.current = false;
              }, 0);
            }}
            onKeyDown={(e) => {
              // 229 = IME 处理中的占位 keyCode，部分 WebView 上比 isComposing 更准
              const composing =
                e.nativeEvent.isComposing || e.keyCode === 229 || addressIme.current;
              // 组字中的回车是上屏（拼音/候选），不是导航。
              if (e.key === "Enter" && !composing) {
                // 回车之后把焦点交出去。地址栏这才重新开始跟着页面走，而键盘
                // 也回到页面上 —— 打完地址接着就能在页面里打字。
                void go();
                e.currentTarget.blur();
              }
              // Esc 放弃这次编辑：立即把真实地址填回来（不等下一拍轮询），
              // 再失焦 —— 否则这一秒里地址栏显示的是打了一半的"假地址"。
              // 组字中的 Esc 是取消候选，别连地址一起清掉。
              if (e.key === "Escape" && !composing) {
                setAddress(active?.url ?? "");
                e.currentTarget.blur();
              }
            }}
            // 启动期导航会静默失败 —— 与其让人输完地址没反应，不如先禁掉
            disabled={starting}
            placeholder={
              starting ? t("panels.browser.starting") : t("panels.browser.address.placeholder")
            }
            aria-label={t("panels.browser.address")}
            spellCheck={false}
          />
          <button
            className="icon"
            onClick={() => void go()}
            disabled={starting || busy || !address.trim()}
            title={t("common.open")}
          >
            <OpenIcon />
          </button>
        </div>
        {/*
         * 视口模式。挨着地址栏 —— 它决定"页面以多宽渲染"，和导航一族。
         * 用图标不用文字:面板可以窄到 320px，见上面三个导航键的说明。
         */}
        <div className="browser-mode" role="group" aria-label={t("panels.browser.viewMode")}>
          <button
            className={viewMode === "fit" ? "icon active" : "icon"}
            aria-pressed={viewMode === "fit"}
            onClick={() => switchMode("fit")}
            title={t("panels.browser.viewMode.fit")}
          >
            <FitIcon />
          </button>
          <button
            className={viewMode === "web" ? "icon active" : "icon"}
            aria-pressed={viewMode === "web"}
            onClick={() => switchMode("web")}
            title={t("panels.browser.viewMode.web", { width: WEB_WIDTH })}
          >
            <WebIcon />
          </button>
        </div>
        {/* 取件：点面板里的元素，拿到它的选择器交给模型（“点这个、改那个”）。 */}
        <div className="browser-mode" role="group" aria-label={t("panels.browser.pick")}>
          <button
            className={pickMode ? "icon active" : "icon"}
            aria-pressed={pickMode}
            onClick={() => setPickMode((v) => !v)}
            title={t("panels.browser.pick.title")}
          >
            <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
              <circle
                cx="8"
                cy="8"
                r="3.2"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.4"
              />
              <line x1="8" y1="0.5" x2="8" y2="3" stroke="currentColor" strokeWidth="1.4" />
              <line x1="8" y1="13" x2="8" y2="15.5" stroke="currentColor" strokeWidth="1.4" />
              <line x1="0.5" y1="8" x2="3" y2="8" stroke="currentColor" strokeWidth="1.4" />
              <line x1="13" y1="8" x2="15.5" y2="8" stroke="currentColor" strokeWidth="1.4" />
            </svg>
          </button>
        </div>
      </div>
      {navError ? <div className="browser-nav-error">{navError}</div> : null}

      <div
        className={pickMode ? "browser-view picking" : "browser-view"}
        ref={viewRef}
        onMouseDown={(e) => {
          // 取件模式:这一下不是操作页面，而是"指给模型看"。命中测试成
          // 一个选择器、复制进剪贴板，然后退出取件模式 —— 不往页面转发。
          if (pickMode) {
            e.preventDefault();
            pickedDown.current = true; // 抑制紧跟的 mouseup
            const p = toPage(e);
            if (p) {
              setNavError("");
              void browserPick(sessionId, p.x, p.y)
                .then((r) => {
                  if (!r) {
                    // 命中测试没点到元素（点在空白/留边上）——给一句反馈，
                    // 而不是静默。
                    setNavError(t("panels.browser.pick.miss"));
                    return;
                  }
                  // 塞进对话输入框（渲染成一个元素色块，用户还要补
                  // "把它改成…"）；没有这条通道时退回剪贴板，至少能粘出去。
                  if (onSendToComposer) {
                    onSendToComposer(encodePickForComposer(r));
                  } else {
                    void navigator.clipboard?.writeText(r.selector).catch(() => {});
                  }
                })
                // 别再静默吞错 —— 之前 catch 空实现，权限没放行时点了毫无反应。
                .catch((err) => setNavError(t("panels.browser.pick.failed", { error: String(err) })));
            }
            // 退出取件模式 —— pickMode 的 effect 会顺手撤掉页面里的高亮框。
            setPickMode(false);
            return;
          }
          // `[约束]` 必须拦掉 mousedown 的默认行为。默认行为是"把焦点移给
          // 被点的元素"，而画面区不可聚焦 —— WebKit（Tauri 在 macOS 上的
          // 引擎）会在处理器返回之后把焦点清到 body，正好把下面那句 focus()
          // 的结果抹掉。表现是"页面里点了输入框却一个字都打不进去"，而且
          // 只在 WKWebView 里发生，Chromium 系（含 dev 里常用来对照的
          // Chrome）会尊重处理器里刚设的焦点，怎么测都测不出来。
          e.preventDefault();
          // 转发原生 down（带 button 和 clickCount）而不是等 onClick 合成 ——
          // 页面里选字、拖滑块、双击选词、三击选段全靠这条真实的按下序列。
          const p = toPage(e);
          if (p) {
            flushInputs(); // 攒着的移动要排在按下前面，拖拽起点才不偏
            const button = mouseButton(e.button);
            held.current = { button, x: p.x, y: p.y };
            send({
              kind: "down",
              x: p.x,
              y: p.y,
              button,
              clickCount: e.detail || 1,
            });
          }
          // 焦点交给下面那个隐藏的 textarea，键盘的事都由它接。
          const r = viewRef.current?.getBoundingClientRect();
          if (r) setCaret({ x: e.clientX - r.left, y: e.clientY - r.top });
          imeRef.current?.focus();
        }}
        onMouseUp={(e) => {
          // 取件消费掉的那次点击，抬起也一并吞掉（此刻 pickMode 可能已翻回
          // false —— 点选时 onMouseDown 同步关掉了它，所以单看 pickMode 不够）。
          if (pickMode || pickedDown.current) {
            pickedDown.current = false;
            return;
          }
          // 松在留边上（toPage 给 null）也得把 up 送出去，否则页面停在按住态：
          // 退回按下时记的最后一个页面坐标。
          const p = toPage(e) ?? held.current;
          held.current = null;
          if (p) {
            flushInputs(); // 拖拽的最后一段移动要先落地，抬起的位置才对
            send({
              kind: "up",
              x: p.x,
              y: p.y,
              button: mouseButton(e.button),
              clickCount: e.detail || 1,
            });
          }
        }}
        onContextMenu={(e) => {
          // 右键已经作为 down/up 转发给页面了。这里拦掉外壳 webview 自己的
          // 上下文菜单，否则会弹出 Tauri 的菜单穿帮。
          e.preventDefault();
          // WebKit 在派发这个事件**之前**就把菜单目标选中了（见上面
          // selectstart 那段）。selectstart 拦住了就到不了这里；没拦住的话
          // 选区已经在了，就地清掉 —— 只清落在画面区里的，别动别处的选区。
          const sel = window.getSelection();
          if (sel && sel.rangeCount > 0 && viewRef.current?.contains(sel.anchorNode)) {
            sel.removeAllRanges();
          }
        }}
        onMouseMove={(e) => {
          if (pickMode) {
            // 取件模式不转发移动，而是把光标下的元素在页面里高亮出来。
            const p = toPage(e);
            if (p) {
              hoverPos.current = { x: p.x, y: p.y };
              scheduleHover();
            }
            return;
          }
          const p = toPage(e);
          if (p) {
            const h = held.current;
            if (h) {
              h.x = p.x;
              h.y = p.y;
            }
            // 只留最新位置。按着键时带上它，页面才把这串移动当拖动。
            pending.current.move = h ? { x: p.x, y: p.y, button: h.button } : { x: p.x, y: p.y };
            scheduleFlush();
          }
        }}
        onMouseLeave={() => {
          // 鼠标移出画面就撤掉高亮，别把最后停的那个框留在页面上。
          if (pickMode) void browserPickClear(sessionId).catch(() => {});
        }}
        onWheel={(e) => {
          // 两个轴都转发，不自己判断方向。macOS 上按住 shift 滚轮时
          // 系统已经把量放进了 deltaX，这里再换一次就换回去了。
          const p = toPage(e);
          if (p) {
            const prev = pending.current.scroll;
            // `[约束]` 滚轮增量必须按 contain 缩放折到页面坐标。
            // 事件给的是面板像素；Web 模式页面按 1280 渲染再缩小塞进
            // 面板，s 常是 0.3~0.5。原样转发的话，手指滑 100px，页面
            // 只走 100 个 CSS 像素，缩回去只动三四十像素 —— 自适应
            // 看着跟手，Web 模式整段慢半拍，像卡。除以 s 让"滑多少
            // 画面走多少"。自适应下 s≈1，这条是空操作。
            pending.current.scroll = {
              x: p.x,
              y: p.y,
              deltaX: (prev?.deltaX ?? 0) + e.deltaX / p.s,
              deltaY: (prev?.deltaY ?? 0) + e.deltaY / p.s,
            };
            scheduleFlush();
          }
        }}
        // 手机：单指拖动 = 滚动。`.browser-view` 上有 touch-action: none，
        // 外壳页面不会跟着平移/缩放，所以这里不需要 preventDefault（React
        // 把 touch 监听注册成 passive，想拦也拦不住）。点按不在这儿处理：
        // 手指没怎么动就抬起时，浏览器会合成 mousedown/mouseup，走上面的
        // 鼠标链路；一旦滑过阈值，浏览器就不再合成点击，两边不会打架。
        onTouchStart={(e) => {
          if (pickMode || e.touches.length !== 1) {
            touch.current = null;
            return;
          }
          const t = e.touches[0];
          if (!t) return;
          touch.current = { id: t.identifier, x: t.clientX, y: t.clientY, moved: false };
        }}
        onTouchMove={(e) => {
          const cur = touch.current;
          if (!cur) return;
          const t = Array.from(e.changedTouches).find((c) => c.identifier === cur.id);
          if (!t) return;
          const dx = t.clientX - cur.x;
          const dy = t.clientY - cur.y;
          if (!cur.moved && Math.hypot(dx, dy) < TOUCH_SLOP) return;
          cur.moved = true;
          cur.x = t.clientX;
          cur.y = t.clientY;
          const p = toPage(t);
          if (!p) return;
          // 手指往上滑是想看下面的内容，即页面往下滚：增量取反。
          // 和滚轮一样按 contain 缩放折到页面坐标（见 onWheel 的说明）。
          const prev = pending.current.scroll;
          pending.current.scroll = {
            x: p.x,
            y: p.y,
            deltaX: (prev?.deltaX ?? 0) - dx / p.s,
            deltaY: (prev?.deltaY ?? 0) - dy / p.s,
          };
          scheduleFlush();
        }}
        onTouchEnd={() => {
          touch.current = null;
        }}
        onTouchCancel={() => {
          touch.current = null;
        }}
      >
        {/*
         * 键盘的落点。
         *
         * `[约束]` 必须是个真的可编辑元素，不能把 tabIndex 挂在上面那个 div 上。
         * 输入法只在有文本输入上下文的地方才挂得上来 —— div 拿不到组字，
         * 于是拼音的原始字母被当成普通字符送进页面，表现是"只能输入英文"。
         *
         * 位置跟着上一次点击走。它是透明的 1 像素，看不见，但候选窗口是贴着
         * 它弹的 —— 钉死在角上的话，你在页面中间打字、候选词在左上角。
         */}
        <textarea
          className="browser-ime"
          ref={imeRef}
          aria-label={t("panels.browser.keyboard")}
          style={{ left: caret.x, top: caret.y }}
          // 输入法自己有候选和纠错，浏览器再插一手只会打架。
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          onPaste={(e) => {
            // 粘贴不能走 onInput：InputEvent.data 对粘贴常是 null，
            // 整段剪贴板内容会一声不响地丢掉。这里显式读出来发走，
            // 再拦掉默认行为，防止 onInput 那条路再来一遍造成重复。
            const text = e.clipboardData.getData("text/plain");
            e.preventDefault();
            if (text) send({ kind: "text", text });
          }}
          onInput={(e) => {
            const ev = e.nativeEvent as InputEvent;
            // 组字中间态交给 composition 那条路。这里也收的话，一个字会
            // 进去两次 —— 一次临时的、一次最终的。
            if (ev.isComposing) return;
            const text = ev.data;
            // 清空。留着的话它会一直攒，而我们要的只是这一次的增量。
            e.currentTarget.value = "";
            if (text) send({ kind: "text", text });
          }}
          onCompositionUpdate={(e) => send({ kind: "compose", text: e.data })}
          onCompositionEnd={(e) => {
            e.currentTarget.value = "";
            // 有内容就是确认，没内容就是取消（按了 Esc 或者删空了拼音）。
            send(e.data ? { kind: "text", text: e.data } : { kind: "compose", text: "" });
          }}
          onKeyDown={(e) => {
            // 组字期间的按键属于输入法：回车是"选定候选"、退格是"删拼音"。
            // 一并转给页面的话，回车会把表单提前提交掉。
            if (e.nativeEvent.isComposing) return;
            // ⌘C / Ctrl+C：复制的是**页面里**的选区，不是这个空 textarea。
            // 默认行为会拿 textarea 的空内容去覆盖剪贴板，得拦掉。
            if ((e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "c") {
              e.preventDefault();
              copySelection();
              return;
            }
            // 普通字符不在这儿发 —— 它们会变成 input 事件，那条路连中文、
            // emoji 和粘贴一起管了。
            if (FUNCTION_KEYS.has(e.key)) {
              e.preventDefault();
              send({ kind: "key", key: e.key });
            }
          }}
        />

        {/*
         * 画面画在这块 canvas 上（见 paint 的说明）。
         *
         * `[约束]` canvas 要一直挂着，藏是用 visibility 藏。卸掉再挂回来
         * 画布是空的，而静止页面不会再推新帧 —— 空白要一直留到用户碰一下
         * 页面为止。留着的话，最后一帧还在画布里，切回来立刻就能看。
         */}
        <canvas
          ref={canvasRef}
          style={{ visibility: showFrame ? "visible" : "hidden" }}
        />
        {/*
         * 空标签页给一句人话，而不是把空白页的画面摆上来。
         *
         * 空白页渲染出来是一整片纯色 —— 和"画面没出来"、"页面白屏"长得
         * 一模一样，用户没法分辨面板是在等还是坏了。
         *
         * `busy` 期间不显示:那时候导航已经发出去了，但地址要等页面提交才
         * 更新（最多一秒）。不看这个标志的话，输完地址回车会先看到一秒
         * "开始浏览"，像是没接收到。
         */}
        {showFrame ? null : (
          <div className="browser-empty">
            {hasFrame ? (
              <>
                <GlobeIcon size={30} />
                <p className="browser-empty-title">{t("panels.browser.empty.title")}</p>
                <p className="hint">{t("panels.browser.empty.hint")}</p>
              </>
            ) : (
              <p className="hint">{t("panels.browser.starting")}</p>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

/** 小于这个尺寸不同步 —— 那种尺寸下的页面没法看，而且 0 会让 CEF 停止出帧。 */
const MIN_VIEWPORT = 80;

/**
 * 连续变形（拖分隔线、拖窗口）时两次尺寸同步的最小间隔。
 *
 * `[取舍]` 约 30 次/秒，推流上限（60 帧）的一半。一条尺寸是整页重排外加
 * 重开推流，比出一帧贵得多，没必要帧帧都报；这个间隔下每秒拖 500px 时
 * 相邻两次差 16px 左右。页面重排跟不上这个节奏时不靠它兜底：同一时刻只有
 * 一条在路上（见 sync 的 busy），实际频率会自己降到页面跟得上的档位。
 */
const RESIZE_GAP_MS = 32;

/**
 * 手指移动多少 CSS 像素之前仍算点按，不当滚动。手指落下时天然会抖一两个
 * 像素，没有这道阈值的话每次点按都会先把页面挪一下。8px 是各平台触控
 * 系统常用的量级。
 */
const TOUCH_SLOP = 8;

/** 视口模式:自适应＝跟着面板尺寸走，Web＝按桌面宽度渲染再缩放显示。 */
type ViewMode = "fit" | "web";

/** 视口模式存这里。跨会话共享 —— 这是人的偏好，不是某个会话的状态。 */
const VIEW_MODE_KEY = "riot.browser.viewMode";

/**
 * Web 模式的渲染宽度（CSS 像素）。
 *
 * 1280 是桌面站点最普遍的设计宽度:比它窄的视口常被响应式断点切进
 * 平板/移动布局 —— 那正是这个模式要避开的。模型整页截图的宽度就是
 * 当前视口宽（见宿主 ops::screenshot），所以这个数同时决定了模型
 * 眼里"桌面版"的宽度。
 */
const WEB_WIDTH = 1280;

/**
 * Web 模式视口高度的上下限（CSS 像素）。
 *
 * 上限 800 = 1280×800，常见的 16:10 桌面屏。面板比它更扁时高度跟着面板
 * 比例折算（像一个没最大化的浏览器窗口），帧与画面区同比例、正好铺满。
 *
 * `[取舍]` 面板比 16:10 更高时**不再**跟着面板拉高，停在 800：画面铺满
 * 宽度、上下居中，两头留空。跟着拉的话，竖条面板折算出的是 1280×1900
 * 这种竖屏视口 —— 没有哪块桌面屏长这样，`100vh` 的首屏被拉成一大片
 * 留白，用户和模型看到的都不是"桌面版长什么样"，而那正是这个模式存在
 * 的理由。（之前的上限是 1500，同样会顶到，表现是画面上下各一条空边。）
 *
 * 下限挡的是又宽又扁的面板：折算出两三百像素高的视口，页面没法看。
 * 顶到下限后左右留边，点击换算见 toPage。
 */
const WEB_MIN_HEIGHT = 600;
const WEB_MAX_HEIGHT = 800;

/** DOM 的 MouseEvent.button（0/1/2）→ CDP 认的名字。 */
function mouseButton(b: number): string {
  return b === 2 ? "right" : b === 1 ? "middle" : "left";
}

/** 交给宿主处理的功能键。列表外的组合键留给系统。 */
const FUNCTION_KEYS = new Set([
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
]);

/**
 * 补全用户输入的地址。
 *
 * 直接把 `example.com` 传下去的话，CDP 会当成相对路径而导航到一个不存在
 * 的地方，页面白屏但不报错。本地绝对路径不要补 https —— 那会变成
 * `https:///Users/...`，同样白屏。
 */
function normalize(raw: string): string | null {
  const s = raw.trim();
  if (!s) return null;
  if (/^[a-z][a-z0-9+.-]*:/i.test(s)) return s;
  if (s.startsWith("/")) return `file://${s}`;
  if (/^[a-zA-Z]:[\\/]/.test(s)) return `file:///${s.replace(/\\/g, "/")}`;
  return `https://${s}`;
}

/* ── 图标 ───────────────────────────────────── */

/** 空状态用的地球（页面标签的同款画在 Workbench 里）。 */
function GlobeIcon({ size = 12 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" fill="none" aria-hidden>
      <circle cx="8" cy="8" r="6" stroke="currentColor" strokeWidth="1.3" />
      <path
        d="M2 8h12M8 2c1.8 2 1.8 10 0 12M8 2C6.2 4 6.2 12 8 14"
        stroke="currentColor"
        strokeWidth="1.3"
      />
    </svg>
  );
}

/** 自适应模式:两边的箭头把页面撑到面板边上。 */
function FitIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M2.5 3.5v9M13.5 3.5v9"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
      <path
        d="M5 8h6M6.8 6.2 5 8l1.8 1.8M9.2 6.2 11 8l-1.8 1.8"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** Web 模式:一台桌面显示器。 */
function WebIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <rect
        x="1.5"
        y="3"
        width="13"
        height="8.5"
        rx="1.5"
        stroke="currentColor"
        strokeWidth="1.3"
      />
      <path
        d="M5.5 13.5h5M8 11.5v2"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  );
}

/** 地址栏右端的"打开"。斜向上的箭头 —— 和回车一个意思。 */
function OpenIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M5 11L11 5M11 5H6.5M11 5v4.5"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function BackIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M10 3L5 8l5 5"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function ForwardIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M6 3l5 5-5 5"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function ReloadIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M14 8a6 6 0 1 1-6-6c1.68 0 3.29.71 4.45 1.86L14 5.33M14 2v3.33h-3.33"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
