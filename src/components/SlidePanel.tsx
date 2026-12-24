/**
 * 布局面板（侧栏 / 抽屉 / 终端）的开合动画壳。
 *
 * - 尺寸动画只发生在壳上（width/height 在 0 与定值之间过渡），内容躺在
 *   **固定尺寸**的内层里被裁切 —— 不跟着重排：面板内部不变形，终端的
 *   xterm 也不会在动画中反复 fit。
 * - 关闭后拖一拍再卸载（退出动画要看得见）；期间渲染最后一帧的内容 ——
 *   调用方在关闭时往往已经拿不出内容了（详情面板的任务被取消选中）。
 * - transition 挂在 CSS 里、常驻，拖动时由 `.rz.dragging` / `[data-resizing]`
 *   摘掉（见 styles.css 的 .slide-panel）。所以这里只管尺寸，不碰 class、
 *   不强制重排 —— 尺寸在哪一拍变，过渡就在哪一拍起。
 */

import { type RefObject, useEffect, useLayoutEffect, useRef, useState } from "react";

/** 壳的过渡时长。必须和 styles.css 的 `--dur-panel` 一致 —— 短了的话
 *  内容会在收起动画播完之前就被卸掉，看到的是空壳在滑。 */
const SLIDE_MS = 500;

/** 面板开合动画肯定已经播完的时刻（多留一点余量）。 */
export const PANEL_SETTLE_MS = SLIDE_MS + 40;

/** open 翻 false 后再撑一拍（给退出动画留时间）。 */
export function usePresence(open: boolean, ms: number = PANEL_SETTLE_MS): boolean {
  const [present, setPresent] = useState(open);
  useEffect(() => {
    if (open) {
      setPresent(true);
      return;
    }
    const t = window.setTimeout(() => setPresent(false), ms);
    return () => window.clearTimeout(t);
  }, [open, ms]);
  return present || open;
}

/**
 * 所在面板的开合动画播完了没有。不在面板里、或者面板没在动，一挂上就是 true。
 *
 * 给"挂载那一下很重"的内容用（现在是 MarkdownView：整篇 HTML 一次贴进
 * DOM）：没播完就先画占位，播完再把几千个节点贴进来。虚拟化渲染的内容
 * 不需要它 —— 代码预览换成 CodeMirror 之后就拿掉了，见 CodeView。
 *
 * `[约束]` 重活不能和开合动画抢同一段主线程。抽屉的 500ms 过渡里一次贴进
 * 几千上万个节点，排版和绘制正好压在动画中段，抽屉滑到一半顿住。延后到
 * 播完再做，代价只是占位多显示几百毫秒 —— 那几百毫秒抽屉本来就还没停稳。
 *
 * 用 `getAnimations()` 而不是按挂载时刻计时：在已经开着的抽屉里切文件
 * 时根本没有动画，不该白等 500ms。它会先冲刷待定的样式，所以和壳改尺寸
 * 同一次提交挂上的内容也能看到刚起步的那条过渡。
 */
export function useSlideSettled(ref: RefObject<HTMLElement | null>): boolean {
  const [settled, setSettled] = useState(false);
  useLayoutEffect(() => {
    if (settled) return;
    const shell = ref.current?.closest(".slide-panel");
    const running = shell?.getAnimations().filter((a) => a.playState === "running") ?? [];
    if (running.length === 0) {
      setSettled(true);
      return;
    }
    let live = true;
    // 过渡被打断（播到一半又关上 / 又打开）时 finished 会 reject：同样算
    // 停了 —— 再等下去占位就一直挂着。
    void Promise.allSettled(running.map((a) => a.finished)).then(() => {
      if (live) setSettled(true);
    });
    return () => {
      live = false;
    };
  }, [ref, settled]);
  return settled;
}

/**
 * [`useSlideSettled`] 的命令式版本：等这一拍的提交落地，再等所有面板壳
 * 正在播的开合动画播完。给事件回调里"刚把面板打开、接着要做一串重活"
 * 的场合用 —— 道理同上：重活压在动画中段，抽屉滑到一半顿住。
 *
 * 先等一帧：调用时 React 往往还没提交（`openTab` 只是 setState），壳的
 * 尺寸还没变，这时看不到过渡。没有在动的面板就下一帧放行，不白等。
 */
export function slidesSettled(): Promise<void> {
  return new Promise((resolve) => {
    requestAnimationFrame(() => {
      const running = [...document.querySelectorAll(".slide-panel")].flatMap((el) =>
        el.getAnimations().filter((a) => a.playState === "running"),
      );
      void Promise.allSettled(running.map((a) => a.finished)).then(() => resolve());
    });
  });
}

export function SlidePanel({
  open,
  size,
  shown,
  axis,
  anchor = "start",
  keepMounted,
  className,
  onVisualOpen,
  children,
}: {
  open: boolean;
  /** 展开后的宽（axis=x）或高（axis=y）。拖宽时它高频变化，瞬时跟随。 */
  size: number;
  /** 开着时壳只露出这么多（内层仍是 `size`，按 anchor 裁掉一侧）。拖抽屉
   *  推左栏时用：左栏被一点点推出窗口，松手前不改它的真实宽度。 */
  shown?: number | null;
  axis: "x" | "y";
  /** 裁哪一边。右侧抽屉 / 底栏必须 `end`：壳变窄时贴着窗口外缘，
   *  裁的是靠主区的那一侧。默认 `start` 是左侧栏。 */
  anchor?: "start" | "end";
  /** 关死后也不卸载内容（终端要保住 xterm 的回滚缓冲），只把壳收到 0。 */
  keepMounted?: boolean;
  className?: string;
  /** 壳改尺寸的那一拍。顶栏红绿灯让位跟着它走，两边同一帧起步、
   *  同一条曲线，中间不会有"侧栏还在、让位已经加上"的错帧。 */
  onVisualOpen?: (open: boolean) => void;
  children: React.ReactNode;
}) {
  const present = usePresence(open);
  const onVisualOpenRef = useRef(onVisualOpen);
  onVisualOpenRef.current = onVisualOpen;
  const last = useRef(children);
  if (open && children != null) last.current = children;

  // 壳的尺寸和 `open` 同一拍变（下面直接读 open），所以这一拍就是"真正
  // 开始改尺寸"的那一拍 —— 顶栏让位跟着它走才不会先挤到一边再弹回来。
  // layout effect 里通知：调用方的重渲染仍在 paint 之前，画面上同帧。
  //
  // 挂载时也会通知一次。调用方的初值本来就等于 open（见 App 的
  // sidebarVisual / drawerVisual），同值 setState 被 React 挡掉，
  // 所以不用像早先那样专门留一个 first ref 去跳过首次。
  useLayoutEffect(() => {
    onVisualOpenRef.current?.(open);
  }, [open]);

  if (!present && !keepMounted) return null;

  const cls = [
    "slide-panel",
    axis === "x" ? "ax" : "ay",
    anchor === "end" ? "end" : "",
    className ?? "",
  ]
    .filter(Boolean)
    .join(" ");
  // 直接读 open，不再经一层 state 延后一拍。新挂载的元素没有"变化前"的
  // 值，不会播过渡 —— 启动时就开着的面板照旧安静地在那儿。
  const extent = open ? (shown ?? size) : 0;
  const shellStyle = axis === "x" ? { width: extent } : { height: extent };
  const innerStyle = axis === "x" ? { width: size } : { height: size };
  // 有现场 children 就用（侧栏 / 终端 keepMounted 一直有）。
  // 父级已经卸掉内容时（抽屉、任务详情关了），退出动画用最后一帧。
  const live = children != null && (open || keepMounted);
  const body = live ? children : present ? last.current : null;

  return (
    // data-open 给移动端样式用：窄屏上壳不再靠宽度开合，而是整块
    // 浮在主区上面平移进出（见 styles.css 的 @media (max-width: 720px)），
    // 那套规则要能读到"开着还是关着"。
    <div className={cls} style={shellStyle} data-open={open ? "" : undefined}>
      <div className="slide-panel-inner" style={innerStyle}>
        {body}
      </div>
    </div>
  );
}
