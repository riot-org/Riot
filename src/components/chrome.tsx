/**
 * 窗口级的 chrome 件：顶部工具栏、拖拽分隔线、全局右键菜单。
 * 从 App.tsx 拆出 —— 布局状态仍在 App，这里只有展示与交互。
 */

import { useEffect, useRef, useState } from "react";

import {
  browserScopeList,
  host,
  type PermissionMode,
  type RepoStatus,
  type SessionInfo,
} from "../bridge";
import { useT } from "../i18n";
import { shortcut } from "../lib/keys";
import { trackChatColWidth } from "../lib/chatColWidth";
import { Chevron } from "./Chevron";
import { useEscLayer } from "./Modal";
import { PermissionMenu } from "./pickers";

/** Overlay 标题栏的红绿灯只在 macOS 占左上角。Windows / Linux 的窗口
 * 控件在右侧，左边不用让位。浏览器里没有红绿灯 —— 哪怕是 Mac 上的
 * Safari，标题栏归浏览器管，页面左上角是空的。 */
export const IS_MAC = host.nativeWindow && navigator.userAgent.includes("Mac");
import {
  BranchIcon,
  EnvIcon,
  GearIcon,
  PanelRightIcon,
  SidebarToggleIcon,
  TerminalIcon,
} from "./icons";

/** 右键 / "…" 菜单。全局单实例，点哪开哪 —— 免得每行都挂一份状态。 */
export interface MenuState {
  x: number;
  y: number;
  /** `hint`：标签下面一行小字（时间、预览）。 */
  entries: { label: string; hint?: string; danger?: boolean; action: () => void }[];
  /** 打开菜单的那一行。鼠标落到菜单上时 :hover 会丢，靠这个保住行高亮。 */
  anchor?: string;
}

/* ── 顶部工具栏 ─────────────────────────────── */

/**
 * 侧栏收起后出现在顶栏左端的展开钮。宽度（含 macOS 红绿灯让位）跟
 * 侧栏壳同一拍、同一条曲线收放。钮自己进文档流会把标题瞬间挤到右边，
 * 折叠时就像先闪一下。
 */
export function SidebarReveal({
  visible,
  onToggle,
}: {
  visible: boolean;
  onToggle: () => void;
}) {
  const { t } = useT();
  return (
    <div
      className={[
        "tb-traffic",
        visible ? "show" : "",
        visible && IS_MAC ? "lights" : "",
      ]
        .filter(Boolean)
        .join(" ")}
    >
      {visible ? (
        <button
          className="tb-btn"
          onClick={onToggle}
          title={t("app.sidebar.expandTitle", { key: shortcut("B") })}
          aria-label={t("app.sidebar.expand")}
        >
          <SidebarToggleIcon />
        </button>
      ) : null}
    </div>
  );
}

/**
 * 主区顶部的工具栏（照 Codex）：左边收放侧栏，中间是当前会话的标题
 * （点开就是会话菜单）和权限下拉，右边是会话设置。整条都是窗口拖拽区。
 *
 * 侧栏开着时开关坐在侧栏顶栏（贴着自己管的那一栏）；收起后才出现在
 * 这条顶栏左端，否则没入口把它打开。终端和侧边面板的开关不在这里：
 * 那两块在窗口的下边和右边，归 [`WindowControls`]。
 */
export function TopBar({
  sidebarOpen,
  onToggleSidebar,
  session,
  permission,
  onPermission,
  onSessionMenu,
  sessionCfgOpen,
  sessionCfgEnabled,
  onToggleSessionCfg,
  onOpenBrowser,
  reserveControls,
  onWorktreeMenu,
  repo,
  onOpenEnv,
  envOpen = false,
  onBranchMenu,
}: {
  sidebarOpen: boolean;
  onToggleSidebar: () => void;
  session: SessionInfo | null;
  /** 当前会话生效中的权限档。它是会话级状态，和标题、会话设置同一行；
   *  放输入框工具栏会和"每条消息都可能切"的工作方式混成一类。 */
  permission: PermissionMode | null;
  /** 用户在顶栏下拉里选了新档。落地和回滚由 Composer 做。 */
  onPermission: (m: PermissionMode) => void;
  onSessionMenu: (e: React.MouseEvent, s: SessionInfo) => void;
  sessionCfgOpen: boolean;
  /** 会话设置管的是单个会话的参数，没有会话时置灰。 */
  sessionCfgEnabled: boolean;
  onToggleSessionCfg: () => void;
  /** 渗透授权角标要能直达浏览器标签 —— 撤销入口（ScopePanel）在那里。 */
  onOpenBrowser: () => void;
  /** 抽屉收起后窗口开关钉在右上角，顶栏用空槽给设置钮让位。 */
  reserveControls?: boolean;
  /** worktree 会话的分支标签被点了：在访达里显示、在终端打开、复制路径。 */
  onWorktreeMenu?: (e: React.MouseEvent, s: SessionInfo) => void;
  /** 会话所在仓库的分支和状态。undefined = 还没读到，null = 不是仓库。 */
  repo?: RepoStatus | null | undefined;
  /** 打开 / 收起「环境」栏（设置左边那个按钮）。 */
  onOpenEnv?: () => void;
  envOpen?: boolean;
  /** 分支标签被点了：弹出切换分支的菜单。 */
  onBranchMenu?: (e: React.MouseEvent) => void;
}) {
  const { t } = useT();
  const worktree = session?.forkedFrom?.worktree;
  return (
    <header className="topbar" data-tauri-drag-region ref={trackChatColWidth}>
      <SidebarReveal visible={!sidebarOpen} onToggle={onToggleSidebar} />

      {session ? (
        <button
          className="tb-title"
          onClick={(e) => onSessionMenu(e, session)}
          title={session.title ?? undefined}
        >
          <span className="tb-title-text">{session.title ?? t("app.newSession")}</span>
          <Chevron down />
        </button>
      ) : null}
      {session && worktree && onWorktreeMenu ? (
        <button
          className="tb-branch"
          onClick={(e) => onWorktreeMenu(e, session)}
          title={t("app.worktree.badgeTitle", { path: worktree.path })}
          aria-haspopup="menu"
        >
          <BranchIcon size={12} />
          <span className="tb-branch-name">{worktree.branch}</span>
        </button>
      ) : session && repo && onBranchMenu ? (
        // 普通会话（不在 worktree 里）也要看得到自己在哪个分支上，点开切分支。
        // 后面跟未提交文件数和领先 / 落后上游的提交数，都是 0 时只剩分支名。
        // 游离 HEAD 也显示（写"游离 HEAD"），不然没处切回某个分支。
        <button
          className="tb-branch"
          onClick={onBranchMenu}
          title={t("app.topbar.branchTitle", { branch: repo.branch ?? t("panels.env.detached") })}
          aria-haspopup="menu"
        >
          <BranchIcon size={12} />
          <span className="tb-branch-name">{repo.branch ?? t("panels.env.detached")}</span>
          {repo.dirty ? <span className="tb-branch-dirty">+{repo.dirty}</span> : null}
          {repo.ahead ? <span className="tb-branch-ab">↑{repo.ahead}</span> : null}
          {repo.behind ? <span className="tb-branch-ab">↓{repo.behind}</span> : null}
        </button>
      ) : null}
      {session && permission ? <PermissionMenu mode={permission} onChange={onPermission} /> : null}

      <div className="tb-spacer" data-tauri-drag-region />

      {/* 渗透授权常驻角标：授权列表原本只在浏览器标签里可见，标签一关，
          "允许对哪些站做侵入性操作"就从界面上彻底消失 —— 授权还生效着，
          它的可见性不能跟着面板走。 */}
      {session ? <ScopeBadge sessionId={session.id} onOpen={onOpenBrowser} /> : null}

      {session && onOpenEnv ? (
        <button
          className={envOpen ? "tb-btn active" : "tb-btn"}
          onClick={onOpenEnv}
          title={t("app.topbar.env")}
          aria-label={t("app.topbar.env")}
          aria-expanded={envOpen}
        >
          <EnvIcon />
        </button>
      ) : null}

      <button
        className={sessionCfgOpen ? "tb-btn active" : "tb-btn"}
        onClick={onToggleSessionCfg}
        disabled={!sessionCfgEnabled}
        title={sessionCfgEnabled ? t("app.topbar.sessionSettings") : t("app.topbar.needSession")}
        aria-label={t("app.topbar.sessionSettings")}
      >
        <GearIcon />
      </button>
      <div className={reserveControls ? "tb-win-slot show" : "tb-win-slot"} />
    </header>
  );
}

/**
 * 窗口级的分栏开关：底部终端、右侧面板。
 *
 * `[约束]` 它们停的是**窗口**的右上角，不是某一栏的右上角。这两个键改的
 * 是整个窗口怎么分块，钉在窗口右上角（见 .win-controls.docked）。
 * 不进顶栏 / 抽屉的文档流 —— 换座位会在开合时闪一下。
 *
 * 侧栏开关不在这里：开着时在侧栏顶栏，收起后回到主区顶栏左端。
 * 会话设置也不在，它管的是单个会话的参数，留在消息栏。
 */
export function WindowControls({
  terminalOpen,
  terminalEnabled,
  terminalRunning = 0,
  onToggleTerminal,
  drawerOpen,
  drawerEnabled,
  onToggleDrawer,
}: {
  terminalOpen: boolean;
  /** 终端组跟着会话走（每个会话一份），没有会话时置灰。 */
  terminalEnabled: boolean;
  /** 当前会话里模型起的、还在跑的终端数。>0 时按钮上带个计数 —— 认领
   *  不再弹面板，这是"后台有服务在跑"的唯一线索。 */
  terminalRunning?: number;
  onToggleTerminal: () => void;
  /** 右侧工作台抽屉。里面装什么由抽屉自己的标签栏 / 空状态管，
   *  这里只有总开关（Codex 同款）。 */
  drawerOpen: boolean;
  drawerEnabled: boolean;
  onToggleDrawer: () => void;
}) {
  const { t } = useT();
  return (
    // 按钮之间的缝也归窗口拖拽 —— 顶栏其余空白处都是这么用的，
    // 到了这一组突然拖不动会显得这块是"别的东西"。
    <div className="win-controls docked" data-tauri-drag-region>
      <button
        className={terminalOpen ? "tb-btn active" : "tb-btn"}
        onClick={onToggleTerminal}
        disabled={!terminalEnabled}
        title={terminalEnabled ? t("app.win.terminalTitle", { key: shortcut("J") }) : t("app.win.terminalNeedSession")}
        aria-label={t("app.win.terminal")}
        aria-pressed={terminalOpen}
      >
        <TerminalIcon />
        {terminalRunning > 0 ? (
          <span
            className="tb-count"
            aria-label={t("app.win.terminalRunning", { count: terminalRunning })}
          >
            {terminalRunning}
          </span>
        ) : null}
      </button>
      <button
        className={drawerOpen ? "tb-btn active" : "tb-btn"}
        onClick={onToggleDrawer}
        disabled={!drawerEnabled}
        title={drawerEnabled ? t("app.win.drawer") : t("app.topbar.needSession")}
        aria-label={t("app.win.drawer")}
        aria-pressed={drawerOpen}
      >
        <PanelRightIcon on={drawerOpen} />
      </button>
    </div>
  );
}

/**
 * 顶栏的渗透授权角标。有生效的 scope 授权时亮起（盾牌 + 数量），
 * 点击激活浏览器标签 —— 撤销入口（ScopePanel）在那里。
 * 没有授权时整个不渲染，颗粒无声。
 */
function ScopeBadge({
  sessionId,
  onOpen,
}: {
  sessionId: string;
  onOpen: () => void;
}) {
  const { tn } = useT();
  const [count, setCount] = useState(0);

  useEffect(() => {
    let alive = true;
    const pull = () => {
      browserScopeList(sessionId)
        .then((hs) => {
          if (alive) setCount(hs.length);
        })
        .catch(() => {
          // 浏览器还没起来。下一拍再问。
        });
    };
    pull();
    const t = setInterval(pull, 3000);
    return () => {
      alive = false;
      clearInterval(t);
    };
  }, [sessionId]);

  if (count === 0) return null;
  return (
    <button
      className="tb-btn scope-badge"
      onClick={onOpen}
      title={tn("app.scopeBadge.title", count)}
      aria-label={tn("app.scopeBadge.label", count)}
    >
      <ShieldIcon />
      <span className="scope-badge-count">{count}</span>
    </button>
  );
}

function ShieldIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M8 1.8l5 1.8v3.9c0 3.2-2.1 5.6-5 6.7-2.9-1.1-5-3.5-5-6.7V3.6L8 1.8z"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/* ── 拖拽分隔线 ─────────────────────────────── */

/**
 * 面板之间的拖拽分隔线。
 *
 * 拖动用 pointer capture：按下之后事件全部路由到这条线上，滑得再快、
 * 划出面板都不丢 —— 挂 window mousemove 的写法会和浏览器面板的鼠标
 * 转发打架（拖着拖着页面开始收到 move 事件）。双击回到默认尺寸。
 */
export function Resizer({
  axis,
  onStart,
  onDelta,
  onEnd,
  onReset,
}: {
  axis: "x" | "y";
  onStart: () => void;
  /** 相对按下点的位移，往右/往下为正。方向语义由调用方决定。 */
  onDelta: (d: number) => void;
  onEnd: () => void;
  onReset: () => void;
}) {
  const { t } = useT();
  const [dragging, setDragging] = useState(false);
  return (
    <div
      className={`rz ${axis === "x" ? "rz-x" : "rz-y"}${dragging ? " dragging" : ""}`}
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        e.preventDefault();
        const from = axis === "x" ? e.clientX : e.clientY;
        onStart();
        setDragging(true);
        // capture 能防止快速拖动时指针飘出条外丢事件；但监听挂 window ——
        // 分隔条只有几像素宽，capture 万一失败（或 pointercancel 边界）
        // 也不能让拖拽卡死在"dragging"状态。
        try {
          e.currentTarget.setPointerCapture(e.pointerId);
        } catch {
          /* 没有活跃指针（如合成事件）时会抛，忽略 */
        }
        const move = (ev: PointerEvent) =>
          onDelta((axis === "x" ? ev.clientX : ev.clientY) - from);
        const up = () => {
          window.removeEventListener("pointermove", move);
          window.removeEventListener("pointerup", up);
          window.removeEventListener("pointercancel", up);
          setDragging(false);
          onEnd();
        };
        window.addEventListener("pointermove", move);
        window.addEventListener("pointerup", up);
        window.addEventListener("pointercancel", up);
      }}
      onDoubleClick={onReset}
      title={t("app.resizer.title")}
    />
  );
}

/** 全局唯一的上下文菜单。透明遮罩负责"点外面关闭"。 */
export function ContextMenu({ menu, onClose }: { menu: MenuState; onClose: () => void }) {
  // Esc 走公共栈：菜单叠在弹窗上时只关菜单，不连带关底下的。
  useEscLayer(onClose);
  const boxRef = useRef<HTMLDivElement>(null);
  /** 键盘高亮到第几项。-1 = 还没用键盘。 */
  const [pick, setPick] = useState(-1);

  // 贴近视口边缘时往回顶，别让菜单被截掉。右缘按典型菜单宽估算 ——
  // 菜单还没渲染，量不到自己。
  const rows = menu.entries.reduce((n, en) => n + (en.hint ? 1.6 : 1), 0);
  const top = Math.max(8, Math.min(menu.y, window.innerHeight - rows * 34 - 16));
  const left = Math.min(menu.x, window.innerWidth - CTX_MENU_W - 8);

  return (
    <div
      className="ctx-backdrop"
      onMouseDown={onClose}
      onContextMenu={(e) => {
        e.preventDefault();
        onClose();
      }}
    >
      <div
        className="ctx-menu"
        role="menu"
        ref={boxRef}
        style={{ left, top }}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          // 上下键 + Enter：右键菜单的标配键盘模型。
          const n = menu.entries.length;
          if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            const next =
              e.key === "ArrowDown" ? (pick + 1) % n : (pick - 1 + n) % n;
            setPick(next);
            boxRef.current?.querySelectorAll("button")[next]?.focus();
          }
        }}
      >
        {menu.entries.map((en, i) => (
          <button
            // 标签可以重名（同名的分叉），按位置认。
            key={i}
            role="menuitem"
            className={en.danger ? "ctx-item danger" : "ctx-item"}
            // 打开时聚焦第一项，键盘直接能用
            autoFocus={i === 0}
            onFocus={() => setPick(i)}
            onClick={() => {
              onClose();
              en.action();
            }}
          >
            {en.hint ? (
              <>
                <span className="ctx-label">{en.label}</span>
                <span className="ctx-hint">{en.hint}</span>
              </>
            ) : (
              en.label
            )}
          </button>
        ))}
      </div>
    </div>
  );
}

/** 上下文菜单的估算宽度（clamp 右缘用）。和 .ctx-menu 的 CSS 保持一致。 */
export const CTX_MENU_W = 180;

