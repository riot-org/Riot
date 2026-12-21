/**
 * 主窗口布局：各面板的尺寸约束、持久化键和读写。纯 UI 状态，存
 * localStorage，不进宿主配置。
 */

/** 布局尺寸的持久化键。存 localStorage —— 纯 UI 状态，不值得进宿主配置。 */
export const LS = {
  sidebar: "riot.layout.sidebar",
  sidebarOpen: "riot.layout.sidebarOpen",
  drawer: "riot.layout.drawer",
  term: "riot.layout.term",
  schedDetail: "riot.layout.schedDetail",
  recency: "riot.session.recency",
};

/** 侧栏按「最近聊过」排。纯 UI 顺序，不进宿主索引。 */
export function loadRecency(): Record<string, number> {
  try {
    const raw = localStorage.getItem(LS.recency);
    if (!raw) return {};
    const v: unknown = JSON.parse(raw);
    if (!v || typeof v !== "object") return {};
    const out: Record<string, number> = {};
    for (const [k, n] of Object.entries(v as Record<string, unknown>)) {
      if (typeof n === "number" && Number.isFinite(n)) out[k] = n;
    }
    return out;
  } catch {
    return {};
  }
}




export const SIDEBAR = { def: 280, min: 180, max: 420 };
/** 抽屉窄过这个值页面就没法看了，浏览器面板自己也有同样的下限。 */
export const DRAWER_MIN = 320;
export const TERM = { def: 260, min: 110 };
/** 定时任务详情（占用系统右侧栏的位置，宽度独立于工作台抽屉）。 */
export const SCHED_DETAIL = { def: 612, min: 500, max: 1008 };
/** 主区挤到底还要留的宽度。跟 .main 的 min-width 是同一个数。 */
export const MAIN_MIN = 500;
/** 环境栏宽度，跟 styles.css 的 `.env-side` width 一致。 */
export const ENV_SIDE_W = 300;
/** 工作区低于这个宽度时，扣掉环境栏后会话区不足 MAIN_MIN，环境栏改为右上角悬浮。 */
export const ENV_DOCK_MIN = MAIN_MIN + ENV_SIDE_W;

/** 抽屉的默认宽度跟着窗口走 —— 固定像素在小窗口上会把对话挤没。 */
export const drawerDefault = () => Math.round(window.innerWidth * 0.42);

/**
 * 右侧面板（工作台抽屉 / 任务详情）能拖到多宽。
 *
 * `[约束]` 上限必须按剩余空间算，不能只取窗口的一个比例。面板壳是
 * flex-shrink:0（开合动画得靠固定尺寸撑着），拖过头它不会被挤扁，而是把
 * 右缘顶出窗口、再被 .shell 的 overflow:hidden 裁掉 —— 表现就是面板跑到
 * 屏幕外面去了。所以得减掉左边两列真正占住的位置：侧栏（收起时为 0）
 * 加主区的下限。窗口窄到连 min 都塞不下时以 min 为准，让位给可用性。
 */
export function rightPanelMax(sidebar: number, min: number): number {
  return Math.max(min, window.innerWidth - sidebar - MAIN_MIN);
}

/**
 * 拖左栏时右列这一帧该多宽：按下时右列占「窗口 − 左栏」的比例保持不变。
 *
 * 只让主区吸收左栏的变化的话，主区先被挤到下限、右列才开始让（还是被
 * resize 的 fit 硬压的），往回拖时多出来的宽度又全给了主区 —— 两栏一先
 * 一后，看着像右列卡住了。按比例分，主区和右列一起变、一起回来。
 *
 * 结果夹在右列自己的下限和「主区留够 MAIN_MIN」之间；`max` 是右列自己
 * 的上限（任务详情有，工作台抽屉没有）。
 */
export function rightShare(ratio: number, sidebar: number, min: number, max = Infinity): number {
  const avail = window.innerWidth - sidebar;
  return clamp(Math.round(ratio * avail), min, Math.min(max, rightPanelMax(sidebar, min)));
}

/**
 * 左栏最宽能拖到多少：右列开着时要给主区和右列都留够下限。不然左栏
 * 还能往右拖，可主区和右列都已经到底了 —— 右列只能被顶出窗口裁掉。
 * `rightMin` 为 0 表示右列没开。窗口窄到连 SIDEBAR.min 都留不出时，
 * 以 SIDEBAR.min 为准。
 */
export function sidebarDragMax(rightMin: number): number {
  return clamp(window.innerWidth - MAIN_MIN - rightMin, SIDEBAR.min, SIDEBAR.max);
}

/** macOS 红绿灯占住的那一段（窗口左缘起）。左栏被推到比这还窄时，红绿灯
 *  就压到主区顶栏的标题上了 —— 推挤到这里为止，剩下的交给松手后的动画。
 *  和 styles.css 里 `.tb-traffic.show.lights` 的 84 是同一个数。 */
export const SIDEBAR_PUSH_FLOOR_LIGHTS = 84;

/**
 * 拖抽屉左缘时这一帧的布局。往左拖是加宽。
 *
 * 加到主区下限（`rightPanelMax`）之前只改抽屉。顶到下限还继续往左，并且
 * `canPush`（左栏开着、不是窄屏浮层），就改成**推左栏**：主区宽度钉在
 * `MAIN_MIN` 不动，左栏的可见宽度跟指针 1:1 变窄（`sidebarShown`），最窄到
 * `floor`。主区不变宽，正文就不会在某一帧整块重排；往回拖左栏跟着回来。
 *
 * `sidebarShown` 只是这一次拖动的临时值，不改侧栏宽度、不写盘。收不收
 * 由松手时的 `sidebarPushCollapses` 决定。不在推挤时它是 null。
 */
export function drawerDragLayout(
  desired: number,
  /** 左栏的完整宽度。收起时为 0。 */
  sidebar: number,
  canPush: boolean,
  /** 推挤时左栏最窄留多少。 */
  floor = 0,
): { drawer: number; sidebarShown: number | null } {
  const max = rightPanelMax(sidebar, DRAWER_MIN);
  if (!canPush || sidebar <= 0 || desired <= max) {
    return { drawer: clamp(desired, DRAWER_MIN, max), sidebarShown: null };
  }
  const room = window.innerWidth - MAIN_MIN;
  const shown = clamp(room - desired, Math.min(floor, sidebar), sidebar);
  return { drawer: Math.max(DRAWER_MIN, room - shown), sidebarShown: shown };
}

/** 松手时被推的左栏收不收：露出来的不到一半就收，否则弹回全宽。 */
export function sidebarPushCollapses(shown: number, sidebar: number): boolean {
  return shown < sidebar / 2;
}

export function loadPx(key: string, fallback: number): number {
  const v = Number(localStorage.getItem(key));
  return Number.isFinite(v) && v > 0 ? v : fallback;
}

export function savePx(key: string, v: number) {
  localStorage.setItem(key, String(Math.round(v)));
}

export function clamp(v: number, lo: number, hi: number): number {
  return Math.min(Math.max(v, lo), hi);
}

