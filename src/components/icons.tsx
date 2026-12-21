/** 内联 SVG 图标。从 App.tsx 拆出 —— 纯展示，无状态。 */


/*
 * 布局开关（侧栏 / 右侧工作台）：矩形 + 一道分割线，线在哪边就是哪块
 * 面板（VS Code、Cursor、Codex 同一套画法）。终端开关不在这一家，用的是
 * 提示符（见 TerminalIcon）。
 *
 * `on` 时把那块面板填实（VS Code 的 layout-*-off / layout-* 同款）：开没开
 * 看图标本身就知道，不只靠按钮底色 —— 底色在某些主题和悬停态下几乎看
 * 不出差别。
 */

/** 侧边栏开关：矩形 + 左侧一道竖线。 */
export function SidebarToggleIcon({ on = false }: { on?: boolean }) {
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden>
      <rect x="1.5" y="2.5" width="13" height="11" rx="2" stroke="currentColor" strokeWidth="1.3" />
      <path d="M6 2.5v11" stroke="currentColor" strokeWidth="1.3" />
      {on ? <path d="M6 2.5H3.5a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2H6z" fill="currentColor" /> : null}
    </svg>
  );
}

/**
 * 浏览器：Chrome 的轮廓（内置浏览器跑的就是 Chromium）。
 *
 * 圆形在一排矩形图标里本身就够显眼，不用靠颜色 —— 旁边几个都是矩形
 * 加一道线，只差线的方向，扫一眼分不出谁是谁。
 */
export function BrowserIcon() {
  return (
    <svg
      width="15"
      height="15"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      aria-hidden
    >
      <circle cx="12" cy="12" r="9.5" />
      <circle cx="12" cy="12" r="4" />
      <path d="M21.17 8H12M3.95 6.06 8.54 14M10.88 21.94 15.46 14" />
    </svg>
  );
}

/**
 * 终端：提示符 `>_`。顶栏的终端开关和终端面板的标签共用这一个形状。
 *
 * 顶栏开关早先是"矩形 + 底部一道横线"（布局开关那一家）。那只说了"底下
 * 有块面板"，没说是什么；提示符一眼就是终端。
 */
export function TerminalIcon({ size = 15 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M3 4.5l3.5 3.5L3 11.5M8.5 12H13"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** 右侧工作台开关：矩形 + 右侧一道竖线。 */
export function PanelRightIcon({ on = false }: { on?: boolean }) {
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden>
      <rect x="1.5" y="2.5" width="13" height="11" rx="2" stroke="currentColor" strokeWidth="1.3" />
      <path d="M10.5 2.5v11" stroke="currentColor" strokeWidth="1.3" />
      {on ? <path d="M10.5 2.5h2a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2h-2z" fill="currentColor" /> : null}
    </svg>
  );
}

/**
 * Git 改动：折角文档里一个加号、一个减号（GitHub 的 file-diff 同款）。
 * 外形和 FileDocIcon 同一个文档轮廓。
 *
 * 早先是光秃秃的「±」三笔：读起来像打出来的数学符号，而且和旁边的浏览器
 * （整圆）、文件（整个轮廓）摆一列时分量轻得多，空落落的。
 */
export function DiffIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M9.2 1.8H4.5a1 1 0 0 0-1 1v10.4a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1V5.1L9.2 1.8z"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinejoin="round"
      />
      <path
        d="M8 5.8v3.4M6.3 7.5h3.4M6.3 11.3h3.4"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  );
}

/** 文件预览开关：折角文档 + 两行正文。 */
export function FileDocIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M9.2 1.8H4.5a1 1 0 0 0-1 1v10.4a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1V5.1L9.2 1.8z"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinejoin="round"
      />
      <path d="M9 2v3.3h3.4" stroke="currentColor" strokeWidth="1.3" strokeLinejoin="round" />
      <path
        d="M5.6 9h4.8M5.6 11.4h3.2"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  );
}

export function PlusIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path d="M8 3v10M3 8h10" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
    </svg>
  );
}

/**
 * 空会话上方的品牌标记：应用图标里那个 R，只留线条。
 *
 * 用的不是 icons/ 里那张位图 —— 那是给 Dock 和安装包用的立体图标，
 * 摆进这块纯色界面里像贴了一张贴纸。这里跟界面其余图标同一套语言：
 * 描边、圆角端点、颜色跟着 currentColor 走。
 *
 * 三笔各自成类，是为了让它动起来：这个 R 拆开看就是个小人 —— 上面
 * 的半圆是头、竖笔是身子、右下那折是腿，腿要能自己甩（见 .riot-mark）。
 */
export function RiotMark() {
  return (
    <svg className="riot-mark" width="42" height="42" viewBox="0 0 24 24" fill="none" aria-hidden>
      <g stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round">
        <path className="riot-mark-body" d="M7.4 4.2v15.6" />
        <path className="riot-mark-head" d="M7.4 4.2h5A4.2 4.2 0 0 1 12.4 12.6H7.4" />
        <path className="riot-mark-leg" d="M11.6 12.6l5 4.9-2.7 2.3" />
      </g>
    </svg>
  );
}

/** R 的笔画上等距取的 16 个点（viewBox 坐标）。改 R 的路径时要按新路径重新采样。 */
const R_DOTS: readonly (readonly [number, number])[] = [
  [7.4, 19.8], [7.4, 16.51], [7.4, 13.22], [7.4, 9.93], [7.4, 6.64], [8.25, 4.2],
  [11.54, 4.2], [14.69, 4.88], [16.51, 7.52], [15.93, 10.68], [13.29, 12.5],
  [10.01, 12.6], [12.09, 13.08], [14.43, 15.38], [16.4, 17.67], [13.9, 19.8],
];

/** 星点离开笔画时飘多远（viewBox 单位，R 所在的画布是 24 格）。 */
const DOT_DRIFT = 5;
/** 入场时粒子从多远的地方飞来（同上单位），远在 R 的轮廓之外。 */
const DOT_FAR = 14;
/** 入场：16 颗按打乱的顺序先后起飞，每颗间隔 0.04s（单颗飞行时长见 CSS）。 */
const DOT_IN_STEP = 0.04;
/** 飘动一个来回的时长，和 .riot-twinkle circle 里的 2s 一致。 */
const DOT_PERIOD = 2;

/**
 * 每个点的方向、飘动相位和入场时机。方向按黄金角 137.5° 递增，四面八方
 * 散得均匀，又每次都一样（不用运行时随机）。模块加载时算一次。
 *
 * - 飘动（riot-twinkle）：负的 delay，一挂上就各在周期的不同位置；0.37 和
 *   周期 2 不成整数比，相邻的点不会同进同出。
 * - 入场（riot-dot-in）：叠加在飘动上，不替换它 —— 粒子飞进来就直接落进
 *   「飘动中」的状态，不先拼成一个整齐的 R。起飞顺序用 i×7 mod 16 打乱。
 */
const DOT_STYLES: readonly React.CSSProperties[] = R_DOTS.map(([x, y], i) => {
  const a = (i * 137.5 * Math.PI) / 180;
  const start = ((i * 7) % R_DOTS.length) * DOT_IN_STEP;
  return {
    "--dx": `${(Math.cos(a) * DOT_DRIFT).toFixed(2)}px`,
    "--dy": `${(Math.sin(a) * DOT_DRIFT).toFixed(2)}px`,
    "--fx": `${(Math.cos(a) * DOT_FAR).toFixed(2)}px`,
    "--fy": `${(Math.sin(a) * DOT_FAR).toFixed(2)}px`,
    // 缩放绕点自己的圆心，不是绕画布原点（transform-box: view-box 下的 0,0）。
    transformOrigin: `${x}px ${y}px`,
    // 三条动画：飘动、入场位移、入场淡入（后两条同一时刻起飞）。
    animationDelay: `${-((i * 0.37) % DOT_PERIOD).toFixed(2)}s, ${start.toFixed(2)}s, ${start.toFixed(2)}s`,
  } as React.CSSProperties;
});

/**
 * 生成中指示（对话末尾的等待行、回到底部按钮里）。一挂上，粒子从虚空
 * 里先后浮现、飞进来，直接落进飘动中的状态；每个点此起彼伏地变暗、往外
 * 飘开，再变亮、落回笔画上 —— 星点闪烁和粒子汇聚的结合：R 整体一直认得出，局部总有点在离开、
 * 有点在落位，像正在被算出来（照 Claude 用自己的标志做生成动画）。
 * 动画见 .riot-twinkle。
 */
export function RiotTwinkle() {
  return (
    <svg className="riot-twinkle" width="16" height="16" viewBox="0 0 24 24" aria-hidden>
      {R_DOTS.map(([x, y], i) => (
        <circle key={i} cx={x} cy={y} r={1.25} fill="currentColor" style={DOT_STYLES[i]} />
      ))}
    </svg>
  );
}

export function FolderIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M1.5 4a1 1 0 011-1h3l1.5 1.5h6a1 1 0 011 1V12a1 1 0 01-1 1h-11a1 1 0 01-1-1V4z"
        stroke="currentColor"
        strokeWidth="1.2"
      />
    </svg>
  );
}

export function GearIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" aria-hidden>
      <circle cx="12" cy="12" r="3" stroke="currentColor" strokeWidth="2" />
      <path
        d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.38a2 2 0 0 0-.73-2.73l-.15-.1a2 2 0 0 1-1-1.74v-.47a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/**
 * 复制成功的对勾。挂上时一笔画出来（pathLength=1，dashoffset 1 → 0），
 * 不是直接换图标 —— 看得出"刚刚成功了"。动画见 .copied-check。
 * 消息操作栏、文件改动列表、代码块三处的复制反馈共用这一个。
 */
export function CopiedCheck() {
  return (
    <svg className="copied-check" width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        pathLength={1}
        d="M3.5 8.2L6.6 11.2 12.5 4.8"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function ArrowUpIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M8 13V3M3.5 7.5L8 3l4.5 4.5"
        stroke="currentColor"
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** 返回：朝左的折线箭头。 */
export function BackIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M10 3.5L5.5 8L10 12.5"
        stroke="currentColor"
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function StopIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden>
      <rect x="1.5" y="1.5" width="9" height="9" rx="1.5" fill="currentColor" />
    </svg>
  );
}

/** 「构建」键的三角：计划审完，开始跑。 */
export function PlayIcon() {
  return (
    <svg width="11" height="11" viewBox="0 0 12 12" aria-hidden>
      <path d="M3 1.8v8.4c0 .5.5.8.9.55l6.3-4.2a.65.65 0 0 0 0-1.1L3.9 1.25A.6.6 0 0 0 3 1.8z" fill="currentColor" />
    </svg>
  );
}

export function PencilIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M11.3 2.2a1.6 1.6 0 0 1 2.3 2.3l-8 8-3.1.8.8-3.1 8-8z"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function TrashIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M2.5 4.5h11M5.5 4.5V3a1 1 0 0 1 1-1h3a1 1 0 0 1 1 1v1.5M4 4.5l.7 8.6a1 1 0 0 0 1 .9h4.6a1 1 0 0 0 1-.9l.7-8.6"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** 允许范围（环境变量行操作）。 */
export function ShieldIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M8 1.8 13 3.7v3.8c0 3.2-2.1 5.6-5 6.7-2.9-1.1-5-3.5-5-6.7V3.7L8 1.8Z"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function DotsIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor" aria-hidden>
      <circle cx="3.5" cy="8" r="1.3" />
      <circle cx="8" cy="8" r="1.3" />
      <circle cx="12.5" cy="8" r="1.3" />
    </svg>
  );
}

/** 定时任务（侧栏一级菜单）。 */
export function ClockIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <circle cx="8" cy="8" r="6" stroke="currentColor" strokeWidth="1.5" />
      <path
        d="M8 4.8V8l2.2 1.6"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
/** 跳到另一处（任务详情里打开对应会话）。 */
export function ArrowOutIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M6 3.5H4.2A1.2 1.2 0 003 4.7v7.1c0 .66.54 1.2 1.2 1.2h7.1c.66 0 1.2-.54 1.2-1.2V10"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
      <path
        d="M9 3.5h3.5V7M12.5 3.5L8 8"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function EyeIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M1.8 8s2.4-4.5 6.2-4.5S14.2 8 14.2 8s-2.4 4.5-6.2 4.5S1.8 8 1.8 8z"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinejoin="round"
      />
      <circle cx="8" cy="8" r="1.9" stroke="currentColor" strokeWidth="1.3" />
    </svg>
  );
}

/** 复制：两张错开叠放的纸。 */
export function CopyIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden>
      <rect x="5.2" y="5.2" width="8.3" height="8.3" rx="1.8" stroke="currentColor" strokeWidth="1.3" />
      <path
        d="M10.8 3.4V3.3c0-1-.8-1.8-1.8-1.8H4.3c-1 0-1.8.8-1.8 1.8V8c0 1 .8 1.8 1.8 1.8h.1"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  );
}

/** 普通 agent：无穷符号（Cursor 同款）—— 边看边做，不设限地跑下去。 */
export function AgentModeIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" aria-hidden>
      <path
        d="M12 12c-2-2.67-4-4-6-4a4 4 0 1 0 0 8c2 0 4-1.33 6-4Zm0 0c2 2.67 4 4 6 4a4 4 0 0 0 0-8c-2 0-4 1.33-6 4Z"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/**
 * 多任务：一根主干分出两条支线（fork）。
 *
 * 不用 ⑂ 字形：主字体里没有这个字符，回退字体的基线和主字体对不上，
 * 行盒被撑高，pill 就比 Agent / Plan 高出一两像素。三个记号都走 SVG，
 * 盒子尺寸才真正一致。
 */
export function MultitaskIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <g stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
        <path d="M8 13.2V8.4" />
        <path d="M8 8.4 4.2 4.6M8 8.4l3.8-3.8" />
        <circle cx="4.2" cy="3.4" r="1.3" />
        <circle cx="11.8" cy="3.4" r="1.3" />
        <circle cx="8" cy="13.3" r="1.3" />
      </g>
    </svg>
  );
}

/** 规划模式：条目清单。只在 pill 上标状态。 */
export function PlanModeIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <g stroke="currentColor" strokeWidth="1.4" strokeLinecap="round">
        <path d="M2.6 4.4h.01M6 4.4h7.4" />
        <path d="M2.6 8h.01M6 8h7.4" />
        <path d="M2.6 11.6h.01M6 11.6h7.4" />
      </g>
    </svg>
  );
}

/** 下拉菜单选中项右侧的勾（Cursor 同款）。未选中时占位但不可见，保持各行对齐。 */
export function MenuPickCheck({ active }: { active: boolean }) {
  return (
    <svg
      className={active ? "menu-pick-check" : "menu-pick-check menu-pick-check--empty"}
      width="12"
      height="12"
      viewBox="0 0 12 12"
      aria-hidden
    >
      {active ? (
        <path
          d="M2.25 6.1 4.65 8.5 9.75 3.5"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.5"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      ) : null}
    </svg>
  );
}

/**
 * 分叉出来的会话（从别的会话某一轮另开的一条线）。和子 agent 的 ForkIcon
 * 刻意画得不一样：一根主干上岔出一枝，是 git 分支的样子 —— 子 agent 是
 * 一分为二、各干各的，分叉会话是"从这里起换条路走"。
 */
/** 「环境」标签：一个立方体（会话跑在什么环境里）。 */
export function EnvIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M8 1.8 13.5 4.8v6.4L8 14.2 2.5 11.2V4.8L8 1.8Z"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinejoin="round"
      />
      <path
        d="M2.7 4.9 8 7.9l5.3-3M8 7.9v6.1"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function BranchIcon({ size = 13 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" fill="none" aria-hidden>
      <circle cx="4.5" cy="3.5" r="1.6" stroke="currentColor" strokeWidth="1.3" />
      <circle cx="4.5" cy="12.5" r="1.6" stroke="currentColor" strokeWidth="1.3" />
      <circle cx="11.5" cy="4.5" r="1.6" stroke="currentColor" strokeWidth="1.3" />
      <path
        d="M4.5 5.1v5.8M11.5 6.1c0 2.4-1.6 3.4-4 3.8-1.3.2-2.4.7-3 1.3"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  );
}

/**
 * 子 agent（子任务）。工作台标签、回答里的子任务链接共用这一枚，
 * 看到它就知道"这是一个子 agent"。不用 ⑂ 字形：主字体里没有这个字符，
 * 回退字体的笔画粗细和基线都和界面对不上。
 */
export function ForkIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden>
      <circle cx="4" cy="3.5" r="1.7" stroke="currentColor" strokeWidth="1.3" />
      <circle cx="12" cy="3.5" r="1.7" stroke="currentColor" strokeWidth="1.3" />
      <circle cx="8" cy="12.5" r="1.7" stroke="currentColor" strokeWidth="1.3" />
      <path
        d="M4 5.2v1.3c0 1.2.8 2 2 2h4c1.2 0 2-.8 2-2V5.2M8 8.5v2.3"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  );
}
