/**
 * 对话流往输入区（`.composer-dock`）底下伸多深，写成 `.chat` 上的
 * `--dock-tuck` 给 CSS 用（用到它的几处见 styles.css 的 `.chat`）。
 *
 * 对话流是从输入区背后穿过去的，它被裁掉的那条线得藏起来 —— 藏在 dock 里
 * 第一块**铺满整行**的实底身后：有提示条就是提示条，否则是输入框。深度 =
 * 那一块的上沿 + 它的圆角：圆角里露出来的还是内容，直边以下才盖得住。
 *
 * 状态托盘不算数：它两侧各缩进 18px，裁切线会从那两条里露出来。早先深度
 * 是写死的 28px（dock 的上内边距 + 输入框的圆角），托盘一出现，裁切线就
 * 落在它半腰上，只好在托盘两侧各垫一块页面底色 —— 白底的组件滚到那里，
 * 托盘旁边就凭空多出一块带圆角的深色。托盘多高由内容定（展开一类能到
 * 42vh），CSS 里拿不到，所以在这里量。
 *
 * 和 chatColWidth 一样直接写 DOM、不走 React 状态：ResizeObserver 在布局
 * 之后、绘制之前回调，改完浏览器在同一帧里重排，看不到中间态。
 */

/** 能把裁切线挡住的块。按文档顺序取第一个：提示条都排在输入框前面。 */
const COVER = ".key-banner, .composer";

/**
 * `.composer-dock` 的 ref 回调（模块级的同一个函数，React 只在挂载 / 卸载
 * 时调它）。变量写在它的父级 `.chat` 上：对话流和 dock 是兄弟，都得读到。
 */
export function trackDockTuck(dock: HTMLDivElement | null) {
  const chat = dock?.parentElement;
  if (!dock || !chat) return;
  let last = "";
  const sync = () => {
    const cover = dock.querySelector<HTMLElement>(COVER);
    const from = dock.getBoundingClientRect();
    // 没排出来（高度为 0）时量到的数没有意义，留着上一次的值。
    if (!cover || from.height === 0) return;
    const radius = parseFloat(getComputedStyle(cover).borderTopLeftRadius) || 0;
    // 往上取整：裁切线宁可多藏进去一点，也不能从圆角里露出来。减掉的那
    // 一点是浮点误差，免得整数被凑成下一个整数。
    const depth = Math.ceil(cover.getBoundingClientRect().top - from.top + radius - 0.01);
    const tuck = `${depth}px`;
    // dock 的宽度变了也会到这里（拖窗口时每帧一次），值没变就不碰样式。
    if (tuck === last) return;
    last = tuck;
    chat.style.setProperty("--dock-tuck", tuck);
  };
  // 首帧就要对：等 ResizeObserver 的第一次回调也来得及，但那之前已经按
  // 默认值排过一遍了。
  sync();
  // 输入框上面的东西（提示条、托盘）出现、消失、变高，dock 的高度都跟着变。
  const ro = new ResizeObserver(sync);
  ro.observe(dock);
  return () => ro.disconnect();
}
