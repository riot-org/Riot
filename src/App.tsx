import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import {
  addProject,
  type AppInfo,
  appsList,
  onAppsChanged,
  browserCloseTab,
  browserNavigate,
  browserNewTab,
  browserReload,
  browserSelectTab,
  browserState,
  type ConfigStatus,
  createSession,
  describeError,
  discardOrphanWorktree,
  encodePlainForComposer,
  type ForkOut,
  forkSession,
  encodeRefForComposer,
  getConfig,
  listSessions,
  type OrphanWorktree,
  orphanWorktrees,
  type PermissionMode,
  pickFiles,
  projectRootOf,
  revealInFinder,
  scheduleDelete,
  sessionBranches,
  type SessionInfo,
  sessionSwitchBranch,
  setConfig as saveConfig,
  setSessionModel,
  setWindowTitle,
  nativeLabels,
} from "./bridge";
import { ForkDialog, type ForkRequest } from "./components/ForkDialog";
import { OrphanWorktreesDialog } from "./components/OrphanWorktreesDialog";
import type { ForkChild } from "./components/Transcript";
import { SessionSettings } from "./components/SessionSettings";
import { ConfirmDialog, type ConfirmRequest } from "./components/ConfirmDialog";
import { useDirectoryPicker } from "./components/DirPicker";
import {
  ImageLightboxHost,
  openFilePreview,
  subscribeFilePreview,
} from "./components/FilePreview";
import type { TreeTarget } from "./components/FileTree";
import { markBranchSwitched, subscribeChangeReveal } from "./components/GitChangesPanel";
import { EnvSide } from "./components/EnvPanel";
import { MissingProjectDialog } from "./components/MissingProjectDialog";
import { ProjectRootContext, SessionIdContext } from "./components/Markdown";
import { Settings, type SettingsTab } from "./components/Settings";
import { Onboarding, onboardingSkipped } from "./components/Onboarding";
import { TerminalPanel } from "./components/TerminalPanel";
import { UpdateBanner } from "./components/UpdateBanner";
import { useAppUpdate } from "./hooks/useAppUpdate";
import { usePanelLayout } from "./hooks/usePanelLayout";
import { useSchedules } from "./hooks/useSchedules";
import { useRepoStatus } from "./hooks/useRepoStatus";
import { useSessionRecency } from "./hooks/useSessionRecency";
import { useBrowserPanel } from "./hooks/useBrowserPanel";
import { useT } from "./i18n";
import { trackChatColWidth } from "./lib/chatColWidth";
import { MODE_LABEL_KEY, MODE_WARN_KEY, PERMISSION_MODES, unattendedConfirm } from "./components/pickers";
import { planPanelOpen, subscribePanelBrowser } from "./lib/linkIntent";
import { subscribePlanOpen } from "./lib/plan";
import { titleExcerpt } from "./lib/promptText";
import { nativeMenuLabels } from "./lib/nativeMenu";
import { newPresetId } from "./lib/prompts";
import { inheritedSampling } from "./lib/sampling";
import { subscribeSessionOpen } from "./lib/sessionLink";
import { subscribeSubagentOpen } from "./lib/subagentLink";
import {
  openAgentTerminal,
  subscribeAgentTerminalOpen,
  useRunningAgentTerminals,
} from "./lib/agentTerminals";
import { subscribeRunRequests, subscribeRunShare } from "./lib/terminalRuns";
import {
  ContextMenu,
  IS_MAC,
  type MenuState,
  Resizer,
  TopBar,
  WindowControls,
} from "./components/chrome";
import { AppPickDialog, AppsPage } from "./components/AppsPage";
import { boundApp } from "./lib/appBindings";
import {
  type OpenAppView,
  appDirOfIndex,
  notifyAppsChanged,
  subscribeAppsReload,
} from "./lib/appsBus";
import { tabId } from "./components/Workbench";
import {
  isDoneSchedule,
  ScheduleCreatePanel,
  ScheduleDetail,
  SchedulesPage,
} from "./components/SchedulesPage";
import { Sidebar } from "./components/Sidebar";
import { PANEL_SETTLE_MS, SlidePanel, slidesSettled, usePresence } from "./components/SlidePanel";
import { Welcome } from "./components/Welcome";
import { type PermissionPick } from "./components/Composer";
import { asDirRef, basename, looksAbsPath, relativeTo } from "./pathDisplay";
import {
  LS,
  SCHED_DETAIL,
  SIDEBAR,
  TERM,
  clamp,
  DRAWER_MIN,
  ENV_DOCK_MIN,
  MAIN_MIN,
  SIDEBAR_PUSH_FLOOR_LIGHTS,
  drawerDefault,
  drawerDragLayout,
  rightPanelMax,
  rightShare,
  savePx,
  sidebarDragMax,
  sidebarPushCollapses,
} from "./lib/layout";
import {
  isMissingProjectError,
  patchApplied,
  sessionListEq,
} from "./lib/sessionList";
import { Chat } from "./components/Chat";
import { useAppActions } from "./app/useAppActions";
import { useAppShortcuts } from "./app/useAppShortcuts";
import { useWorkbench, useWorkbenchSessionSwitch } from "./app/useWorkbench";
import { WorkbenchDrawer } from "./app/WorkbenchDrawer";
import { useDiskRev } from "./app/useDiskRev";
import { notifyDiskChanged } from "./lib/diskChanged";
import { inheritEffort } from "./lib/inheritEffort";
import { useKeptChats } from "./app/useKeptChats";
import { useLinkGuard } from "./app/useLinkGuard";
import { useMissingRoots } from "./app/useMissingRoots";
import { usePageSwitch } from "./app/usePageSwitch";
import { usePlans } from "./app/usePlans";
import { useRunStates } from "./app/useRunStates";
import { useScheduleActions } from "./app/useScheduleActions";
import { useSessionActions } from "./app/useSessionActions";
import { useSessionSync } from "./app/useSessionSync";
import { revealInFileManagerLabel } from "./lib/platform";

/**
 * 布局照着 Codex 桌面端：左侧按项目分组的会话列表（可拖宽、可收起），
 * 主区顶部一条工具栏，中间是对话流，右侧一个多标签工作台（浏览器 /
 * Git 改动 / 每个预览文件各占一个标签，共存不互斥，点着切换；以后的
 * 新面板就是新的一种标签），底部一条终端面板。附属面板的尺寸都能拖，
 * 且记住上次的位置。
 *
 * 没有"当前工作区"这个全局概念 —— 每个会话在创建时绑定自己的项目
 * 目录，之后永不改变。多项目并行时谁也不影响谁；"换了目录代码还写进
 * 旧目录"那类 bug 在这个模型下没有生存空间。
 */
/**
 * 分叉会话的来源：原会话还在就能点回去（落到分叉点那条消息）；删了只剩一句
 * "原会话已删除"。分隔线画在 `message`（新会话继承来的最后一条）那一轮。
 */
function forkOriginOf(
  from: { session: string; message: string },
  sessions: SessionInfo[],
  open: (id: string, messageId: string) => void,
): { messageId: string; title: string | null; onOpen?: () => void } {
  const src = sessions.find((s) => s.id === from.session);
  if (!src) return { messageId: from.message, title: null };
  return {
    messageId: from.message,
    title: src.title ?? "",
    onOpen: () => open(src.id, from.message),
  };
}

/** 顶栏切分支的菜单最多列几个（最近有提交的在前）。再多的分支从终端切。 */
const BRANCH_MENU_MAX = 20;

/** 每个会话分出去的会话，按原会话分组。内容没变的组沿用上一次的数组 —— Transcript 是 memo 的。 */
function forkChildren(
  sessions: SessionInfo[],
  prev: ReadonlyMap<string, ForkChild[]>,
): Map<string, ForkChild[]> {
  const next = new Map<string, ForkChild[]>();
  for (const s of sessions) {
    const from = s.forkedFrom;
    if (!from) continue;
    const list = next.get(from.session) ?? [];
    list.push({
      id: s.id,
      title: s.title,
      createdAtMs: s.createdAtMs,
      message: from.message,
      branch: from.worktree?.branch ?? null,
    });
    next.set(from.session, list);
  }
  for (const [id, list] of next) {
    const old = prev.get(id);
    if (old && sameForks(old, list)) next.set(id, old);
  }
  return next;
}

function sameForks(a: readonly ForkChild[], b: readonly ForkChild[]): boolean {
  return (
    a.length === b.length &&
    a.every((f, i) => {
      const g = b[i];
      return (
        g !== undefined &&
        f.id === g.id &&
        f.title === g.title &&
        f.createdAtMs === g.createdAtMs &&
        f.message === g.message &&
        f.branch === g.branch
      );
    })
  );
}

export function App() {
  const { t, tn, locale } = useT();
  useEffect(() => {
    nativeLabels(nativeMenuLabels()).catch((e: unknown) => {
      console.warn("Failed to update native menu labels", e);
    });
  }, [locale]);
  const [config, setConfig] = useState<ConfigStatus | null>(null);
  const [bootError, setBootError] = useState<string | null>(null);
  const [sessions, setSessions] = useState<SessionInfo[]>([]);
  /**
   * 会话列表的"此刻"那一份。
   *
   * 右键菜单存进 `menu` 之后会一直挂在屏幕上，它里面的删除动作执行时，
   * 建菜单那次渲染的闭包早就过期了 —— 期间 5 秒轮询和定时任务都在换
   * 整份列表。列表本身的修改一律走函数式更新；这个 ref 只给那些"要拿
   * 列表算点别的"（切哪个会话、哪些要清缓存）的地方读。
   */
  const sessionsRef = useRef(sessions);
  sessionsRef.current = sessions;
  /**
   * 覆盖整份会话列表（拉全量的那几条路共用）。
   *
   * `[约束]` 内容没变就不换引用。`listSessions` 每次都产出全新的数组和
   * 全新的元素对象，而忙碌时每 5 秒就拉一次 —— 不比一遍的话，每一拍都
   * 会重跑探测 effect（一次 probeDirs、解绑重绑 visibilitychange/focus）、
   * 换掉 `activeSession` 的对象身份、连带全局快捷键监听重绑，最后整棵树
   * 重渲染一次。这些全和流式输出的每帧 setState 挤同一条主线程。
   * 范式同 useBrowserPanel 的 panelEq。
   */
  const applySessions = useCallback((next: SessionInfo[]) => {
    setSessions((prev) => (sessionListEq(prev, next) ? prev : next));
  }, []);
  const [active, setActive] = useState<string | null>(null);
  const [booting, setBooting] = useState(true);
  const { recency, touchSession } = useSessionRecency(sessions, booting);
  const [showSettings, setShowSettings] = useState(false);
  /** 设置页打开时停在哪个分区（菜单的「检查更新」直达关于页）。 */
  const [settingsTab, setSettingsTab] = useState<SettingsTab | undefined>(undefined);
  /** 引导页。没配任何服务方时自动打开一次（用户点过「先跳过」就不再自动开）。 */
  const [showOnboarding, setShowOnboarding] = useState(false);
  // 只在配置第一次读到时判断一次：按「有没有服务方」而不是「看过没有」，
  // 老用户升级不会被打扰；用户中途关掉也不会在下一次配置刷新时又弹出来。
  const onboardingChecked = useRef(false);
  useEffect(() => {
    if (!config || onboardingChecked.current) return;
    onboardingChecked.current = true;
    if (config.config.providers.length === 0 && !onboardingSkipped()) {
      setShowOnboarding(true);
    }
  }, [config]);
  /**
   * 主区在前台的是哪一页：会话（chat）、定时任务页、应用页。后两者从侧栏
   * 一级菜单进入，选会话退出。
   */
  const [page, setPage] = useState<"chat" | "schedules" | "apps">("chat");
  const schedulePage = page === "schedules";
  const appsPage = page === "apps";
  /** 主区被整页占用（任务页 / 应用页），会话不在前台。 */
  const offChat = page !== "chat";
  const pageSwitching = usePageSwitch(page);
  /** 应用（应用页的列表、修改会话的归属）。见 components/AppsPage。 */
  const [apps, setApps] = useState<AppInfo[]>([]);
  /** 应用页上正在运行的应用。null = 列表。 */
  const [selectedApp, setSelectedApp] = useState<string | null>(null);
  /** 别处（对话旁边、对话里的应用）要求看某个应用详情的哪一页。见 AppsPage 的 requested。 */
  const [appView, setAppView] = useState<{ id: string; view: OpenAppView; seq: number } | null>(null);
  const reloadApps = useCallback(() => {
    appsList().then(
      (list) => {
        setApps(list);
        // 对话里的应用卡片、应用更新条不在这棵树上，靠总线跟着重读。
        notifyAppsChanged();
      },
      () => {},
    );
  }, []);
  useEffect(() => {
    reloadApps();
  }, [reloadApps]);
  // 宿主在一轮结束、给改过的应用存完版本之后说一声：应用列表、对话里的应用
  // 更新条都要等版本存完才读得到（存版本在「一轮结束」之后才开始）。
  useEffect(() => onAppsChanged(() => reloadApps()), [reloadApps]);
  // 界面自己改了应用（对话里撤销了一次修改、版本页恢复、信任、开关权限）。
  useEffect(() => subscribeAppsReload(reloadApps), [reloadApps]);
  /**
   * 切过去之后要定位到的那条消息（分叉会话点回原会话）。`nonce` 让连点
   * 同一条也重新滑一次。切去别的会话就作废 —— 不然那边历史晚到，回来时
   * 冷不丁跳一下。
   */
  const [jump, setJump] = useState<{ sessionId: string; messageId: string; nonce: number } | null>(
    null,
  );
  useEffect(() => {
    if (jump && jump.sessionId !== active) setJump(null);
  }, [active, jump]);
  const clearJump = useCallback(() => setJump(null), []);
  const openAt = useCallback((sessionId: string, messageId: string) => {
    setActive(sessionId);
    setPage("chat");
    setJump({ sessionId, messageId, nonce: Date.now() });
  }, []);
  const openSession = useCallback((sessionId: string) => {
    setActive(sessionId);
    setPage("chat");
  }, []);
  /** 详情面板正看着的任务。详情占用系统右侧栏（工作台抽屉的位置）。 */
  const [selectedSchedule, setSelectedSchedule] = useState<string | null>(null);
  const {
    schedules,
    setSchedules,
    missedSchedules,
    setMissedSchedules,
    reloadSchedules,
    settleMissed,
  } = useSchedules(applySessions);
  /** 创建定时任务的开场白。走 Composer 的 insertText 通道。 */
  const [schedSnippet, setSchedSnippet] = useState<string | null>(null);
  /** 手动创建定时任务的表单在右侧栏展开着。和 selectedSchedule 互斥 ——
   *  两者占的是同一块地方。 */
  const [schedCreating, setSchedCreating] = useState(false);
  const [menu, setMenu] = useState<MenuState | null>(null);
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  /** 分叉确认框（共用工作区 / 新 worktree）。 */
  const [forkReq, setForkReq] = useState<ForkRequest | null>(null);
  /** 没有会话认领的 worktree：会话删了、worktree 因为有改动留下的。 */
  const [orphans, setOrphans] = useState<OrphanWorktree[]>([]);
  const [showOrphans, setShowOrphans] = useState(false);
  /** 目录已不在磁盘上、等用户决定怎么处理的那个项目。 */
  const [goneRoot, setGoneRoot] = useState<string | null>(null);
  const [renaming, setRenaming] = useState<string | null>(null);
  const {
    wb,
    setWb,
    workbenchBySession,
    lastPreview,
    openTab,
    closeTab,
    closeTabs,
    collapseDrawer,
    openDrawer,
    toggleTree,
    openFromTree,
    retitleSubagent,
  } = useWorkbench(setConfirm);
  const [showTerm, setShowTerm] = useState(false);
  const runningAgentTerms = useRunningAgentTerminals();
  const [showSessionCfg, setShowSessionCfg] = useState(false);
  /**
   * 每个会话生效中的权限档，由 Composer 上报。SessionInfo.mode 是宿主侧
   * 的 PermissionMode，规划中它是 "plan"，而弹窗要显示的是"批准后按哪档
   * 执行" —— 那个值只有 Composer 知道。
   */
  const [execModes, setExecModes] = useState<Record<string, PermissionMode>>({});
  /** 会话设置弹窗选的权限档，送去给 Composer 落地。 */
  const [permPick, setPermPick] = useState<{ id: string; pick: PermissionPick } | null>(null);
  /** 递增一次，改动面板 / 预览抽屉重新读盘。编辑落盘、轮次结束、回退时推。 */
  const [changesRev, setChangesRev] = useDiskRev();
  // 盘上可能变了（agent 改了文件、一轮改完、切回窗口）就重新拉应用列表：名称、
  // 说明、封面、声明的域名都在清单里，agent 随时会改 —— 对话旁边的预览要按新
  // 声明的域名放行请求，不能等到切去应用页。拉完经 appsBus 通知对话里的
  // ```app 块（它们拿不到 changesRev）。
  useEffect(() => {
    if (changesRev) reloadApps();
  }, [changesRev, reloadApps]);
  const { plans, setPlans, onPlanChange } = usePlans();
  const { runs, onRunChange } = useRunStates();
  /** 用户从终端选中、要交给模型的一段输出。塞进输入框而不是直接发送 ——
   *  他多半还要在前面补一句"这个报错怎么回事"。 */
  const [termSnippet, setTermSnippet] = useState<string | null>(null);
  /** 用户在浏览器面板"取件"点中的元素选择器。同样塞进输入框而不是直接发 ——
   *  他还要补一句"把它改成…"。和 termSnippet 共用 Composer 的 insertText 通道。 */
  const [pickSnippet, setPickSnippet] = useState<string | null>(null);
  const {
    isMobile,
    sidebarOpen,
    setSidebarOpen,
    sidebarVisual,
    setSidebarVisual,
    closeSidebarIfMobile,
    toggleSidebar,
    collapseSidebar,
    sidebarW,
    setSidebarW,
    drawerW,
    setDrawerW,
    termH,
    setTermH,
    schedDetailW,
    setSchedDetailW,
    fullscreen,
    dragFrom,
    dragLive,
  } = usePanelLayout();
  /** 终端收起动画那一拍里内容还要显示（见 TerminalPanel 的 visible）。
   *  放在状态区：App 有条件早退，hook 不能出现在那之后。 */
  const termPresent = usePresence(showTerm);
  /** 任务详情占着右侧栏时，工作台抽屉让位。hook 必须在早退之前。 */
  const scheduleDetailOpen = Boolean(
    schedulePage && selectedSchedule && schedules.some((t) => t.id === selectedSchedule),
  );
  // 应用页整页给应用：工作台抽屉不出来（不收起，回到会话时原样还在）。
  const rightDrawerOpen = Boolean(active && wb.open && !scheduleDetailOpen && !appsPage);
  /** 抽屉还在画面上（含收起动画）。内容要留着，否则是空壳在滑。 */
  const drawerPresent = usePresence(rightDrawerOpen);
  /** 收起动画那 500ms 里，空状态定格在收起前的样子。关掉最后一个标签是
   *  「标签清空」和「抽屉收起」同一拍发生，照 wb.tabs 直接判的话，"添加
   *  面板"那张菜单会在抽屉往外滑的途中冒出来亮一下 —— 用户刚关完东西，
   *  看到的却是一张新菜单飘走。抽屉 keepMounted，SlidePanel 的"最后一帧"
   *  兜不到这里（那条路只在 children 为 null 时走），所以自己记一个。 */
  const emptyShown = useRef(false);
  if (rightDrawerOpen) emptyShown.current = wb.tabs.length === 0;
  const showWorkbenchEmpty = rightDrawerOpen ? wb.tabs.length === 0 : emptyShown.current;

  // 右侧栏打开（或开着时窗口缩窄），三列塞不下 —— 左栏 + 主区下限 + 右侧栏
  // 下限 > 窗口：先收起左栏。usePanelLayout 的 fit 只会把右侧栏压到它自己
  // 的下限为止，再不够它就被 .shell 裁掉右缘（面板内容切掉一截）。
  // 只在右侧栏打开和窗口变化时判断，不跟着 sidebarOpen：用户自己再展开
  // 左栏是他的选择，不和他抢。临时收起，不写进侧栏的开合偏好。
  const rightMin = rightDrawerOpen ? DRAWER_MIN : scheduleDetailOpen ? SCHED_DETAIL.min : 0;
  const fitLeft = useRef({ sidebarOpen, sidebarW, isMobile });
  fitLeft.current = { sidebarOpen, sidebarW, isMobile };
  useEffect(() => {
    if (!rightMin) return;
    const fit = () => {
      const { sidebarOpen: open, sidebarW: w, isMobile: mobile } = fitLeft.current;
      if (mobile || !open) return;
      if (w + MAIN_MIN + rightMin > window.innerWidth) setSidebarOpen(false);
    };
    fit();
    window.addEventListener("resize", fit);
    return () => window.removeEventListener("resize", fit);
  }, [rightMin, setSidebarOpen]);
  /** 壳真正开始改宽度的那一拍。窗口开关跟这个走：跟收起动画对齐
   *  坐回顶栏，设置钮才不会先被主区拽到窗口右缘、再被开关挤回来。 */
  const [drawerVisual, setDrawerVisual] = useState(false);
  /** 拖抽屉把左栏往外推时，左栏这一刻露出的宽度。只在那次拖动里有值，
   *  松手就清掉（收起或弹回），见 drawerDragLayout。 */
  const [sidebarShown, setSidebarShown] = useState<number | null>(null);
  const sidebarShownLive = useRef<number | null>(null);
  /** 拖左栏时右列跟着按比例变（见 rightShare）：按下那一刻是哪个右列、
   *  占「窗口 − 左栏」的比例，以及拖动中的最新宽度（松手写盘用）。
   *  右列没开、或窄屏浮层时为 null。 */
  const sidebarDragRight = useRef<{ kind: "drawer" | "sched"; ratio: number; live: number } | null>(
    null,
  );

  useEffect(() => {
    // 必须 catch。没有它的话，任何一次失败都表现为永远停在"启动中" ——
    // 而那种状态不给用户任何可操作的信息，是最糟的一种失败。
    getConfig()
      .then(async (c) => {
        setConfig(c);
        // 宿主还活着的话（前端刷新、HMR），把它内存里的会话捞回来。
        const live = await listSessions().catch(() => [] as SessionInfo[]);
        setSessions(live);
        const last = live[live.length - 1];
        if (last) setActive(last.id);
      })
      .catch((e: unknown) => setBootError(String(e)))
      .finally(() => setBooting(false));
  }, []);

  const projectList = config?.config.projects;
  // 走 useMemo 而不是就地 `?? []`：后者每次渲染都产出新数组，而快捷键
  // effect 依赖它 —— 等于每渲染一次就把 window 的 keydown 解绑重绑一次。
  const projects = useMemo(() => projectList ?? [], [projectList]);
  const activeSession = sessions.find((s) => s.id === active) ?? null;
  /** 顶栏分支标签和「环境」栏共用这一份（只跑一次 git status）。 */
  const repoStatus = useRepoStatus(activeSession?.id ?? null, changesRev);
  /**
   * 正在跑、而且和 `s` 踩在同一份检出上的会话（含 `s` 自己）。不在 worktree
   * 里的会话共用一个目录，根相同或一个在另一个里面（子目录会话）就算同一份。
   * 宿主切分支前按真实的仓库顶层再查一遍，这里只是先挡住、给句人话。
   */
  const busyOnCheckout = (s: SessionInfo): SessionInfo | null => {
    const norm = (p: string) => p.replace(/\\/g, "/").replace(/\/+$/, "");
    const inside = (a: string, b: string) => norm(a) === norm(b) || norm(a).startsWith(`${norm(b)}/`);
    return (
      sessionsRef.current.find(
        (x) =>
          x.busy &&
          (x.id === s.id ||
            (!x.forkedFrom?.worktree &&
              !s.forkedFrom?.worktree &&
              (inside(x.root, s.root) || inside(s.root, x.root)))),
      ) ?? null
    );
  };
  const busyLabel = (s: SessionInfo, busy: SessionInfo) =>
    busy.id === s.id
      ? t("app.topbar.branchBusy")
      : t("app.topbar.branchBusyOther", { title: busy.title ?? t("app.newSession") });
  /**
   * 顶栏分支标签的菜单：本地分支（最近有提交的在前），点一个就切过去。
   *
   * 同一份检出上有会话在跑时不给切：agent 正改着文件，脚下的分支换掉，它后面
   * 的编辑就落到了另一个分支上。打开菜单时查一次，点分支时再查一次（菜单开着
   * 的时候可能刚发了消息）。切失败（会和没提交的改动冲突）把 git 的原话报出来，
   * git 自己保证这种时候什么都没动。
   */
  const branchMenu = (e: React.MouseEvent) => {
    const s = activeSession;
    if (!s) return;
    const r = e.currentTarget.getBoundingClientRect();
    openBranchMenu(s, { x: r.left, y: r.bottom + 4 });
  };
  const openBranchMenu = (s: SessionInfo, at: { x: number; y: number }) => {
    const busyNow = busyOnCheckout(s);
    if (busyNow) {
      setMenu({ ...at, entries: [{ label: busyLabel(s, busyNow), action: () => {} }] });
      return;
    }
    const current = repoStatus?.branch ?? null;
    const fail = (b: string, body: string) =>
      setConfirm({
        title: t("app.topbar.switchFailed", { branch: b }),
        body,
        confirmLabel: t("common.ok"),
        danger: false,
        action: () => {},
      });
    void sessionBranches(s.id)
      .catch(() => [] as string[])
      .then((list) => {
        const entries = list.slice(0, BRANCH_MENU_MAX).map((b) =>
          b === current
            ? { label: b, hint: t("app.topbar.currentBranch"), action: () => {} }
            : {
                label: b,
                action: () => {
                  const busy = busyOnCheckout(s);
                  if (busy) {
                    fail(b, busyLabel(s, busy));
                    return;
                  }
                  sessionSwitchBranch(s.id, b).then(
                    () => {
                      markBranchSwitched(s.id, b);
                      // 切完盘上的文件全变了：改动面板、预览、分支标签一起重读。
                      setChangesRev((n) => n + 1);
                    },
                    (err: unknown) => fail(b, describeError(err)),
                  );
                },
              },
        );
        if (entries.length > 0) setMenu({ ...at, entries });
      });
  };
  /** 「环境」栏自己的刷新计数：关设置页时推它（删了记忆、关了 MCP），不去推
   *  changesRev —— 那个会连带 Git 改动面板的全量 diff、文件树一起重读。 */
  const [envRev, setEnvRev] = useState(0);
  /** 「环境」栏开没开（顶栏设置左边的按钮、分支标签）。不跟会话走：切会话
   *  时开着就继续开着，内容换成新会话的。还没开聊的会话例外，见 envBlankFor。 */
  const [envOpen, setEnvOpen] = useState(false);
  /** 还没开聊的会话不显示环境栏（空白页只留输入框），发出第一条消息才展开。
   *  用户在空白页自己点开的，记下是哪个会话。没标题就是还没开聊。 */
  const [envBlankFor, setEnvBlankFor] = useState<string | null>(null);
  const envBlank = activeSession != null && activeSession.title == null;
  const envShown = envBlank ? envBlankFor === activeSession.id : envOpen;
  /** 右侧工作台面板打开时自动收起环境栏，关闭后再恢复；期间用户手动点过
   *  环境按钮则放弃自动恢复，尊重显式操作。 */
  const [prevWbOpen, setPrevWbOpen] = useState(wb.open);
  const [envRestoreAfterDrawer, setEnvRestoreAfterDrawer] = useState(false);
  /** 环境栏正在和工作台抽屉换场：这段时间它只淡入淡出、不横滑（见 styles.css
   *  的 `.env-side[data-swap]`）。让位期间一直留着（恢复时才有
   *  透明的起点可淡入），恢复后停稳了、或用户手动开关时清掉，手动仍走横滑。 */
  const [envSwap, setEnvSwap] = useState(false);
  useEffect(() => {
    if (!envSwap || !envShown) return;
    const timer = window.setTimeout(() => setEnvSwap(false), PANEL_SETTLE_MS);
    return () => window.clearTimeout(timer);
  }, [envSwap, envShown]);
  if (wb.open !== prevWbOpen) {
    setPrevWbOpen(wb.open);
    if (wb.open) {
      if (envShown) setEnvSwap(true);
      setEnvBlankFor(null);
      if (envOpen) {
        setEnvRestoreAfterDrawer(true);
        setEnvOpen(false);
      }
    } else if (envRestoreAfterDrawer) {
      setEnvRestoreAfterDrawer(false);
      setEnvSwap(true);
      setEnvOpen(true);
    }
  }
  const toggleEnv = () => {
    setEnvSwap(false);
    if (envBlank) {
      setEnvBlankFor(envShown ? null : activeSession.id);
      return;
    }
    setEnvRestoreAfterDrawer(false);
    setEnvOpen((v) => !v);
  };
  /**
   * 会话开聊了，展开环境栏。放不下（会变成盖在对话上的浮层）和手机上不自动
   * 展开，除非用户在空白页已经自己点开了；右侧面板开着就等它关了再展开。
   */
  const openEnvOnStart = (sessionId: string) => {
    if (sessionId !== activeSession?.id) return;
    const { sidebarOpen: open, sidebarW: w, isMobile: mobile } = fitLeft.current;
    const fits = !mobile && window.innerWidth - (open ? w : 0) >= ENV_DOCK_MIN;
    if (envShown) setEnvOpen(true);
    else if (!fits) setEnvOpen(false);
    else if (wb.open) setEnvRestoreAfterDrawer(true);
    else {
      setEnvSwap(false);
      setEnvOpen(true);
    }
    setEnvBlankFor(null);
  };
  const openEnvOnStartRef = useRef(openEnvOnStart);
  openEnvOnStartRef.current = openEnvOnStart;
  const envVisible = Boolean(envShown && activeSession && !offChat);
  /** 收起动画那一拍里内容还要留着，滑完/淡出后再卸载 EnvPanel。 */
  const envPresent = usePresence(envVisible);

  const workareaEl = useRef<HTMLDivElement | null>(null);
  const prevEnvVisible = useRef(envVisible);
  // 按面板的「目标宽度」算工作区最终会不会窄于 ENV_DOCK_MIN，而不是用
  // ResizeObserver 盯当前帧宽度：抽屉 / 侧栏开合动画第一帧（paint 之前）
  // 就切好 data-env-float，.env-slot 和抽屉用同一条 --dur-panel 曲线反向
  // 过渡，对话列宽度单调变化，不会中途被挤窄再突然弹宽回来。
  const workareaOccupied = isMobile
    ? 0
    : (sidebarShown ?? (sidebarOpen ? sidebarW : 0)) +
      (rightDrawerOpen
        ? drawerW
        : scheduleDetailOpen || (schedulePage && schedCreating)
          ? schedDetailW
          : 0);
  const workareaOccupiedRef = useRef(workareaOccupied);
  workareaOccupiedRef.current = workareaOccupied;
  const bindWorkarea = useCallback((el: HTMLDivElement | null) => {
    workareaEl.current = el;
    if (el) {
      el.toggleAttribute(
        "data-env-float",
        window.innerWidth - workareaOccupiedRef.current < ENV_DOCK_MIN,
      );
    }
  }, []);
  useLayoutEffect(() => {
    const wasVisible = prevEnvVisible.current;
    prevEnvVisible.current = envVisible;
    const el = workareaEl.current;
    // 环境栏正在收起动画中：保持收起前的停靠/悬浮形态直到退场结束，
    // 避免停靠栏自动收起时中途变形为悬浮卡片。
    if (el && (envVisible || !envPresent)) {
      const nextFloat = window.innerWidth - workareaOccupied < ENV_DOCK_MIN;
      const prevFloat = el.hasAttribute("data-env-float");
      if (!wasVisible && envVisible && nextFloat !== prevFloat) {
        // 从完全隐藏态展开且形态刚好切换（例如抽屉关掉自动恢复停靠栏）：
        // 先无过渡落到新形态的闭合起点，再起 data-open 过渡，避免从悬浮
        // 闭合态（高 460 / 透明）变形展开。
        const side = el.querySelector<HTMLElement>(".env-side");
        if (side) {
          side.style.transition = "none";
          side.removeAttribute("data-open");
          el.toggleAttribute("data-env-float", nextFloat);
          void side.offsetWidth;
          side.style.transition = "";
          side.setAttribute("data-open", "");
        } else {
          el.toggleAttribute("data-env-float", nextFloat);
        }
      } else {
        el.toggleAttribute("data-env-float", nextFloat);
      }
    }
    const onResize = () => {
      if (!envVisible && envPresent) return;
      workareaEl.current?.toggleAttribute(
        "data-env-float",
        window.innerWidth - workareaOccupied < ENV_DOCK_MIN,
      );
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [workareaOccupied, envVisible, envPresent]);
  /** 当前会话里模型起的、还在跑的终端数。顶栏终端按钮上的计数。 */
  const agentTermsHere = runningAgentTerms.filter((x) => x.sessionId === active).length;
  /** 当前会话的权限档，顶栏标记和会话设置弹窗共用。Composer 还没上报时用
   *  宿主侧的值 —— 宿主那边权限档和在不在规划是分开存的，这里一直是权限档。 */
  const activePermission: PermissionMode | null = activeSession
    ? (execModes[activeSession.id] ?? activeSession.mode)
    : null;
  /** 顶栏下拉选了新档 → 排给当前会话的 Composer 落地。 */
  const pickPermission = (m: PermissionMode) => {
    if (!activeSession) return;
    const id = activeSession.id;
    setPermPick((prev) => ({ id, pick: { mode: m, seq: (prev?.pick.seq ?? 0) + 1 } }));
  };
  /**
   * 顶栏标题的菜单。手机宽度下分支标签和权限下拉不画（styles.css 的
   * `.topbar[data-phone]`），改成菜单最前面的两项，点开是同样的选择。
   */
  const topbarSessionMenu = (e: React.MouseEvent, s: SessionInfo) => {
    const bar = e.currentTarget.closest(".topbar");
    if (!bar?.hasAttribute("data-phone")) {
      sessionMenu(e, s);
      return;
    }
    const r = e.currentTarget.getBoundingClientRect();
    const at = { x: r.left, y: r.bottom + 4 };
    const lead: MenuState["entries"] = [];
    const worktree = s.forkedFrom?.worktree;
    if (worktree || repoStatus) {
      const branch = worktree?.branch ?? repoStatus?.branch ?? t("panels.env.detached");
      const extra = worktree
        ? ""
        : [
            repoStatus?.dirty ? `+${repoStatus.dirty}` : "",
            repoStatus?.ahead ? `↑${repoStatus.ahead}` : "",
            repoStatus?.behind ? `↓${repoStatus.behind}` : "",
          ].join(" ").trim();
      lead.push({
        label: t("app.topbar.currentBranch"),
        hint: extra ? `${branch}  ${extra}` : branch,
        // worktree 会话钉在自己的分支上，不给切；它的几个动作就在下面。
        action: () => {
          if (!worktree) openBranchMenu(s, at);
        },
      });
    }
    if (activePermission) {
      const labelOf = (m: PermissionMode) => {
        const key = MODE_LABEL_KEY[m];
        return key ? t(key) : m;
      };
      lead.push({
        label: t("composer.perm.group"),
        hint: labelOf(activePermission),
        action: () =>
          setMenu({
            ...at,
            entries: PERMISSION_MODES.map((m) => {
              const warn = MODE_WARN_KEY[m];
              const hint = m === activePermission ? t("apps.versionCurrent") : warn ? t(warn) : "";
              return {
                label: labelOf(m),
                ...(hint ? { hint } : {}),
                action: () => {
                  if (m === activePermission) return;
                  if (m === "unattended") setConfirm(unattendedConfirm(t, () => pickPermission(m)));
                  else pickPermission(m);
                },
              };
            }),
          }),
      });
    }
    sessionMenu(e, s, { lead, at });
  };
  const update = useAppUpdate(!booting && !bootError);
  const updateNotice = update.banner;

  /** 激活的工作台标签。抽屉的渲染分支和顶栏开关的亮灭都从它派生。 */
  const activeTab = wb.tabs.find((t) => tabId(t) === wb.active) ?? null;
  /** 正显示着的标签种类。抽屉收起时是 null —— 开关状态别亮着。
   *  这是**逻辑**状态（开关亮灭、快捷键的"再按一次收起"都看它），
   *  渲染分支不要用它，用下面的 shownKind。 */
  const activeKind = wb.open ? (activeTab?.kind ?? null) : null;
  /**
   * 抽屉还在画面上时（含收起动画）该渲染哪一类面板。
   *
   * `[约束]` 渲染分支必须走这个，不能走 activeKind。activeKind 挂在
   * wb.open 上，一点收起就立刻变 null，面板在动画第一帧就被卸掉/隐藏 ——
   * 标签栏以下只剩一块底色跟着滑出去（症状：刚点收起，浏览器画面就
   * 整块消失了，然后才看到抽屉在动）。drawerPresent 会多撑一拍（见
   * usePresence），正好覆盖这段动画。
   *
   * 切标签时它跟 activeKind 同步变（drawerPresent 一直是 true），所以
   * "浏览器切走就停帧流"那条优化不受影响 —— 多留的只是收起动画这
   * 半秒。
   */
  const shownKind = drawerPresent ? (activeTab?.kind ?? null) : null;
  /** 预览面板在前台：预览某个文件，或"文件"标签（树 + 占位）。两种
   *  标签落在同一个面板实例上，树只有一份。 */
  const previewPanelShown = shownKind === "preview" || shownKind === "files";
  /** 打开着的预览文件（kind=preview 的标签），即预览面板的保活集合。 */
  const previewPaths = useMemo(
    () => wb.tabs.flatMap((t) => (t.kind === "preview" ? [t.path] : [])),
    [wb.tabs],
  );
  const hasFilesTab = wb.tabs.some((t) => t.kind === "files");
  /** 浏览器标签开着没有（不管在不在前台）。页面状态的轮询跟着它走 ——
   *  页面标签展开在统一标签栏上，浏览器在后台时标签也得是活的。 */
  const hasBrowserTab = wb.tabs.some((t) => t.kind === "browser");
  const {
    panel: browserPages,
    apply: applyBrowserPanel,
    patchTab: patchBrowserTab,
  } = useBrowserPanel(activeSession?.id ?? null, hasBrowserTab);

  // 记住最近真正看过的预览文件。effect 不带依赖数组没问题 —— 每次
  // 渲染就一次 ref 赋值，比精确依赖便宜也不会错。
  useEffect(() => {
    if (activeTab?.kind === "preview") lastPreview.current = activeTab.path;
  });
  /** 预览面板这个会话里显示过没有。面板的保活是"显示过之后切走不卸"，
   *  而不是"一恢复会话就在 display:none 里首挂" —— 文档渲染器的首屏
   *  适配必须发生在看得见的容器里（见 FilePreviewPanel 的保活注释）。 */
  const [previewWarm, setPreviewWarm] = useState(false);
  useEffect(() => {
    if (previewPanelShown) setPreviewWarm(true);
  }, [previewPanelShown]);
  /** 预览面板此刻该显示的文件：激活标签是预览就是它；是"文件"标签就
   *  没有（占位 + 树）；面板在后台保活时停在最近看过的那个，别的标签
   *  切来切去不动它。 */
  const activePreviewPath =
    activeTab?.kind === "preview"
      ? activeTab.path
      : shownKind === "files"
        ? null
        : lastPreview.current && previewPaths.includes(lastPreview.current)
          ? lastPreview.current
          : (previewPaths[previewPaths.length - 1] ?? null);


  /** 系统文件选择框 → 预览标签。文件树的"从磁盘打开"按钮和 ⌘O 共用这一条。
   *  和文件树的区别只有一点：能打开项目外的文件。
   *  openFilePreview 自带分流：可预览的开成标签，图片开大图，其余访达定位。 */
  const pickAndPreview = useCallback(() => {
    void pickFiles().then((paths) => {
      for (const p of paths) openFilePreview(p);
    });
  }, []);

  /** 每按一次 ⌘P 加一。文件树看到它变了就把焦点放进筛选框。计数而不是
   *  布尔：树可能还没挂载（"文件"标签是这一下才开的），用布尔的话得再
   *  写一手"用完复位"的往返。 */
  const [treeFilterFocus, setTreeFilterFocus] = useState(0);


  /** 文件树的右键菜单。只读浏览：没有新建 / 改名 / 删除 —— 那些交给
   *  agent 走工具链和权限管线。 */
  const treeMenu = (e: React.MouseEvent, target: TreeTarget) => {
    e.preventDefault();
    e.stopPropagation();
    const entries: MenuState["entries"] = [];
    if (!target.isDir) {
      entries.push({ label: t("app.treeMenu.preview"), action: () => openFromTree(target.abs) });
    }
    entries.push({
      label: t("app.treeMenu.addToChat"),
      // 目录引用带结尾 `/`，和 `@` 菜单选目录同一约定（见 pathDisplay.isDirRef）。
      action: () =>
        setPickSnippet(encodeRefForComposer(target.isDir ? asDirRef(target.rel) : target.rel)),
    });
    entries.push({
      label: t("app.treeMenu.copyRelPath"),
      action: () => void navigator.clipboard.writeText(target.rel),
    });
    entries.push({
      label: t("app.treeMenu.copyFullPath"),
      action: () => void navigator.clipboard.writeText(target.abs),
    });
    entries.push({
      label: revealInFileManagerLabel(),
      action: () => void revealInFinder(target.abs),
    });
    setMenu({ x: e.clientX, y: e.clientY, entries });
  };

  /** 工作台标签的右键菜单：换掉系统自带的「查询 / 翻译 / 拷贝」。文件标签
   *  多给文件树那几项（加进对话、复制路径、访达），所有标签都有关闭三件套。 */
  const tabMenu = (e: React.MouseEvent, id: string) => {
    const idx = wb.tabs.findIndex((x) => tabId(x) === id);
    const tab = wb.tabs[idx];
    if (!tab) return;
    const entries: MenuState["entries"] = [];
    if (tab.kind === "preview") {
      const abs = tab.path;
      const rel = (activeSession && relativeTo(activeSession.root, abs)) || abs;
      entries.push(
        { label: t("app.treeMenu.addToChat"), action: () => setPickSnippet(encodeRefForComposer(rel)) },
        { label: t("app.treeMenu.copyRelPath"), action: () => void navigator.clipboard.writeText(rel) },
        { label: t("app.treeMenu.copyFullPath"), action: () => void navigator.clipboard.writeText(abs) },
        { label: revealInFileManagerLabel(), action: () => void revealInFinder(abs) },
      );
    }
    const others = wb.tabs.filter((x) => tabId(x) !== id).map(tabId);
    const right = wb.tabs.slice(idx + 1).map(tabId);
    entries.push({ label: t("app.tabMenu.close"), action: () => closeTab(id) });
    if (others.length > 0) {
      entries.push({ label: t("app.tabMenu.closeOthers"), action: () => closeTabs(others, id) });
    }
    if (right.length > 0) {
      entries.push({ label: t("app.tabMenu.closeRight"), action: () => closeTabs(right, id) });
    }
    setMenu({ x: e.clientX, y: e.clientY, entries });
  };

  /** 浏览器页面标签的右键菜单。 */
  const pageMenu = (e: React.MouseEvent, pageId: number) => {
    const page = browserPages.tabs.find((p) => p.id === pageId);
    const entries: MenuState["entries"] = [];
    if (page?.url) {
      const url = page.url;
      entries.push({ label: t("app.tabMenu.copyUrl"), action: () => void navigator.clipboard.writeText(url) });
    }
    entries.push({ label: t("app.tabMenu.close"), action: () => closeBrowserPage(pageId) });
    setMenu({ x: e.clientX, y: e.clientY, entries });
  };

  /** 点了标签栏上的某个浏览器页面：把浏览器带到前台并切到那一页。 */
  const selectBrowserPage = (pageId: number) => {
    openTab({ kind: "browser" });
    if (activeSession) {
      void browserSelectTab(activeSession.id, pageId)
        .then(applyBrowserPanel)
        .catch(() => {});
    }
  };

  /** 关一个浏览器页面。最后一页关掉 = 收掉整个浏览器标签（和浏览器里
   *  关最后一个标签页等于关窗口一个道理）。宿主的进程和授权都留着，
   *  模型下次用到会现开一页。 */
  const closeBrowserPage = useCallback(
    (pageId: number) => {
      if (!activeSession) return;
      void browserCloseTab(activeSession.id, pageId)
        .then((s) => {
          applyBrowserPanel(s);
          if (s.tabs.length === 0) closeTab("browser");
        })
        .catch(() => {});
    },
    [activeSession, applyBrowserPanel, closeTab],
  );

  // 预览请求来自聊天引用、改动列表、Markdown 链接的模块级入口。
  // 已开过的文件只激活标签不重复开。标签共存，不再有"顶掉谁、回到谁"。
  useEffect(
    () => subscribeFilePreview((p) => openTab({ kind: "preview", path: p })),
    [openTab],
  );
  // 每轮末尾的改动卡点了一个文件：diff 开到「改动」标签的那一轮（定位由面板自己取）。
  useEffect(() => subscribeChangeReveal(() => openTab({ kind: "changes" })), [openTab]);
  // 回答里的 `browser:` 链接（见 lib/linkIntent）：在内置浏览器里开。
  // 先问宿主手上有哪些页 —— 面板没开时 browserPages 是空的，可模型的
  // 浏览器工具可能早开过页了。切页、就地导航还是新开，见 planPanelOpen。
  // 就地导航时宿主会自己开第一页，和面板挂载时的 browser_open 在宿主
  // 那边排同一把锁，不会多出一个空白页。
  //
  // 这一串等抽屉滑完再发：切页、刷新会把 App 整棵树重渲染几次，页面
  // 重载又带来一阵帧，压在开合动画中段就是一帧卡上百毫秒（实测 106ms，
  // 点右上角开关只开面板时是 18ms）。面板本来就开着时没有动画，不等。
  useEffect(() => {
    const sid = activeSession?.id;
    if (!sid) return;
    return subscribePanelBrowser((url) => {
      openTab({ kind: "browser" });
      void slidesSettled()
        .then(() => browserStateWithTab(sid))
        .then(async (s) => {
          const plan = planPanelOpen(s, url);
          if (plan.kind === "select") {
            applyBrowserPanel(await browserSelectTab(sid, plan.tab));
            if (plan.reload) await browserReload(sid);
            return;
          }
          if (plan.kind === "newTab") applyBrowserPanel(await browserNewTab(sid));
          await browserNavigate(sid, url);
        })
        .catch((e: unknown) => console.warn("Failed to open link in browser panel", e));
    });
  }, [activeSession?.id, openTab, applyBrowserPanel]);
  // 子 agent 会话：Task 卡片、后台任务面板、回答里的 `agent:` 链接都走
  // 这一条。同一个 agent 只开一个标签（tabId 按 agentId）。
  useEffect(
    () =>
      subscribeSubagentOpen(({ agentId, title }) =>
        openTab({ kind: "subagent", agentId, title }),
      ),
    [openTab],
  );
  // 模型起的终端：顶栏计数、工具卡片的"查看终端"。选哪个标签是
  // TerminalPanel 的事，这里只管把面板打开。
  useEffect(() => subscribeAgentTerminalOpen(() => setShowTerm(true)), []);
  // 回答里的命令点了运行 / 查看终端：面板弹出来（挑标签、写命令是
  // TerminalPanel 的事）。停止不弹 —— 用户只是想让它停。
  useEffect(
    () =>
      subscribeRunRequests((r) => {
        if (r.kind !== "stop") setShowTerm(true);
      }),
    [],
  );
  // 运行结果「发给 agent」：和终端选中内容同一条路，塞进输入框不直接发。
  useEffect(
    () => subscribeRunShare((text) => setTermSnippet(encodePlainForComposer(text))),
    [],
  );
  // 计划面板：对话里的计划卡点开它。
  useEffect(() => subscribePlanOpen(() => openTab({ kind: "plan" })), [openTab]);
  // 历史会话：回答里的 `riot://session/<id>` 链接。会话已删就告诉链接
  // "没切成"，它自己提示 —— 点了没反应比一句"已删除"糟得多。
  useEffect(
    () =>
      subscribeSessionOpen((id) => {
        if (!sessions.some((s) => s.id === id)) return false;
        setActive(id);
        setPage("chat");
        return true;
      }),
    [sessions],
  );

  const prevSessionId = useWorkbenchSessionSwitch(
    activeSession?.id ?? null,
    wb,
    setWb,
    workbenchBySession,
    lastPreview,
    setPreviewWarm,
  );

  // 欢迎页没有工作台：终端跟着会话走，最后一个会话删掉后收起。右侧
  // 抽屉不用管 —— 它按会话整存整取，没有会话就不渲染，上面的切换
  // effect 也已经把状态清成空。
  useEffect(() => {
    if (activeSession) return;
    setShowTerm(false);
  }, [activeSession]);

  useLinkGuard();

  /** 探测过、确认不存在的项目根。用来在侧栏和欢迎页标「已失效」。 */
  const { missing, setMissing } = useMissingRoots(projectList, sessions);

  const { mountedSessions, setKept } = useKeptChats(active, sessions);

  // 窗口标题跟随项目。多窗口/多桌面时，标题栏是用户分辨"哪个是哪个"
  // 的唯一线索。worktree 会话按原项目算 —— worktree 目录名是会话 id。
  const titleRoot = activeSession ? projectRootOf(activeSession) : undefined;
  useEffect(() => {
    const name = titleRoot ? basename(titleRoot) : undefined;
    setWindowTitle(name ? `${name} — Riot` : "Riot").catch(() => {});
  }, [titleRoot]);

  const noteError = useCallback((title: string, e: unknown) => {
    setConfirm({
      title,
      body: String(e),
      confirmLabel: t("app.dialog.gotIt"),
      danger: false,
      action: () => {},
    });
  }, [t]);

  const newSession = useCallback(async (root: string) => {
    try {
      let info = await createSession(root);
      // 开新会话跟当前正在看的那份模型和思考力度走，而不是全局默认。否则
      // 刚在 A 里换成便宜模型，点「新会话」又跳回设置页那个贵的。
      const src = sessionsRef.current.find((s) => s.id === active);
      if (src && (src.provider || src.model)) {
        const provider = src.provider;
        const model = src.model;
        if (provider !== info.provider || model !== info.model) {
          try {
            await setSessionModel(info.id, provider, model);
            info = { ...info, provider, model };
          } catch {
            // 会话已经建好了，模型停在创建时钉的全局默认上。
          }
        }
      }
      info = await inheritEffort(info, src);
      setMissing((prev) => {
        if (!prev.has(root)) return prev;
        const next = new Set(prev);
        next.delete(root);
        return next;
      });
      setSessions((prev) => [...prev, info]);
      setActive(info.id);
      touchSession(info.id);
      setPage("chat");
    } catch (e) {
      // 目录被删是可恢复的：问要不要从列表拿掉或另选，别整页「出错了」。
      if (isMissingProjectError(e)) {
        setMissing((prev) => new Set(prev).add(root));
        setGoneRoot(root);
        return;
      }
      noteError(t("app.error.createSession"), e);
    }
  }, [active, noteError, setMissing, touchSession, t]);

  const {
    editApp,
    openAppTab,
    appChoices,
    appPick,
    setAppPick,
    openAppsPage,
    createApp,
    deleteApp,
  } = useAppActions({
    apps,
    reloadApps,
    activeSession,
    active,
    setActive,
    setPage,
    setSessions,
    touchSession,
    setWb,
    workbenchBySession,
    prevSessionId,
    openTab,
    setSelectedApp,
    setAppView,
    setSchedSnippet,
    setConfirm,
    noteError,
  });

  /** 分叉先过确认框（共用工作区还是开 worktree），框里点了才真的分。 */
  const forkFrom = useCallback((sessionId: string, messageId: string) => {
    setForkReq({ sessionId, messageId });
  }, []);

  /** 分叉之后要用户知道的：没落回分叉点的文件、没带进 worktree 的未跟踪文件。 */
  const forkNotes = useCallback(
    (out: ForkOut): string[] => {
      const notes: string[] = [];
      const failed = out.files?.failed ?? [];
      if (failed.length) {
        notes.push(
          t("app.fork.failedFiles", { files: failed.map((f) => f.path).join(t("transcript.listSep")) }),
        );
      }
      const carried = out.carried;
      if (carried && carried.skippedCount > 0) {
        notes.push(
          tn("app.fork.skippedUntracked", carried.skippedCount, {
            files: carried.skipped.join(t("transcript.listSep")),
          }),
        );
      }
      return notes;
    },
    [t, tn],
  );

  /** 确认框里点了分叉。出错抛给框，留在框里显示。 */
  const doFork = useCallback(
    async (req: ForkRequest, worktree: boolean) => {
      const out = await forkSession(req.sessionId, req.messageId, { worktree });
      const info = out.session;
      // 宿主写完索引会广播一次列表变化，那次刷新可能先到。
      setSessions((prev) => (prev.some((s) => s.id === info.id) ? prev : [...prev, info]));
      setActive(info.id);
      touchSession(info.id);
      setPage("chat");
      setForkReq(null);
      const notes = forkNotes(out);
      if (notes.length) {
        setConfirm({
          title: t("app.fork.noticeTitle"),
          body: notes.map((n, i) => (
            <span key={i} className="confirm-line">
              {n}
            </span>
          )),
          confirmLabel: t("app.dialog.gotIt"),
          danger: false,
          action: () => {},
        });
      }
    },
    [forkNotes, touchSession, t],
  );

  const refreshOrphans = useCallback(() => {
    orphanWorktrees()
      .then((list) =>
        setOrphans((prev) =>
          prev.length === list.length && prev.every((o, i) => o.path === list[i]?.path) ? prev : list,
        ),
      )
      .catch(() => {});
  }, []);
  useEffect(() => {
    if (!booting) refreshOrphans();
  }, [booting, refreshOrphans]);

  // 每个会话分出去的会话。上一份留在 ref 里，内容没变的组沿用旧数组。
  const forkKids = useRef<Map<string, ForkChild[]>>(new Map());
  const forksBySession = useMemo(() => {
    forkKids.current = forkChildren(sessions, forkKids.current);
    return forkKids.current;
  }, [sessions]);

  const dirPicker = useDirectoryPicker();
  const pickDir = dirPicker.pick;
  const openProject = useCallback(async () => {
    const dir = await pickDir();
    if (!dir) return;
    try {
      const root = await addProject(dir);
      // 宿主更新了 projects 列表，重新拉一份而不是本地拼 —— 规范化
      // 和去重的规则在宿主那边，两边各写一遍迟早不一致。
      setConfig(await getConfig());
      await newSession(root);
    } catch (e) {
      if (isMissingProjectError(e)) {
        setMissing((prev) => new Set(prev).add(dir));
        setGoneRoot(dir);
        return;
      }
      noteError(t("app.error.openDir"), e);
    }
  }, [newSession, noteError, pickDir, setMissing, t]);

  /**
   * 会话发出第一条消息后补标题。宿主那边同时定下同一个首句截断，随后请模型
   * 按这句话起个名字换上（`sessions_changed` 到了侧栏就跟上）；这里只为发出
   * 的那一瞬间侧栏不空着。
   */
  const onFirstMessage = useCallback((sessionId: string, text: string) => {
    // 每次发送都会走到这里，没标题的才是第一条。
    if (sessionsRef.current.find((s) => s.id === sessionId)?.title == null) {
      openEnvOnStartRef.current(sessionId);
    }
    setSessions((prev) =>
      prev.map((s) =>
        s.id === sessionId && !s.title ? { ...s, title: titleExcerpt(text) } : s,
      ),
    );
  }, []);

  /**
   * 唯一那条提问被撤回了（模型没开口就停了），会话空了。
   *
   * 标题正是从那句话取的，得跟着撤 —— 宿主同步在做同一件事（见
   * `HostNotice::PromptWithdrawn`），这里只是让侧栏当场跟上，不然要
   * 等下一次拉列表才对。
   */
  const onSessionEmptied = useCallback((sessionId: string) => {
    setSessions((prev) => prev.map((s) => (s.id === sessionId ? { ...s, title: null } : s)));
  }, []);

  /** 会话设置提交成功后回写列表。listSessions 只在启动时拉一次，
   *  不回写的话，弹窗关掉再打开显示的就是旧值。 */
  const patchSession = useCallback((id: string, patch: Partial<SessionInfo>) => {
    setSessions((prev) => {
      const cur = prev.find((s) => s.id === id);
      // 值原本就是这个就不换引用。Chat 挂载时会把当时的 busy 原样报一次，
      // 而 KEEP_CHATS 保活着四个 —— 每次都产出新列表的话，切一次会话就是
      // 几次整树白重渲染。
      if (!cur || patchApplied(cur, patch)) return prev;
      return prev.map((s) => (s.id === id ? { ...s, ...patch } : s));
    });
  }, []);

  /**
   * 会话设置里的「存为提示词」：把当前正文追加进提示词库。
   *
   * 不带标题存 —— 界面会拿正文首行顶上。写提示词的那一刻让人先给它
   * 取个名，是在打断他手头正在做的事；想改名去设置里改。
   */
  const savePromptPreset = useCallback(
    async (body: string) => {
      const cfg = config?.config;
      if (!cfg) return;
      const list = cfg.prompts ?? [];
      setConfig(
        await saveConfig({ ...cfg, prompts: [...list, { id: newPresetId(list), body }] }),
      );
    },
    [config],
  );

  useSessionSync(sessions, applySessions, setConfig);

  const openSchedules = useCallback(() => {
    // 任务详情要占用右侧栏 —— 工作台开着就先收起来。
    // 进菜单不记住上次打开的详情，每次都从列表开始。
    collapseDrawer();
    setSelectedSchedule(null);
    setSchedCreating(false);
    setPage("schedules");
    closeSidebarIfMobile();
  }, [collapseDrawer, closeSidebarIfMobile]);
  const openApps = useCallback(() => {
    reloadApps();
    setSelectedApp(null);
    setPage("apps");
    closeSidebarIfMobile();
  }, [reloadApps, closeSidebarIfMobile]);
  const checkForUpdate = update.check;

  useAppShortcuts({
    activeSession,
    projects,
    newSession,
    openProject,
    checkForUpdate,
    openSchedules,
    openApps,
    toggleSidebar,
    wb,
    activeKind,
    openTab,
    collapseDrawer,
    pickAndPreview,
    closeTab,
    browserPages,
    closeBrowserPage,
    appsPage,
    setSettingsTab,
    setShowSettings,
    setShowTerm,
    setTreeFilterFocus,
  });

  const {
    doRename,
    doRemoveProject,
    relocateGone,
    worktreeMenu,
    sessionMenu,
    projectMenu,
  } = useSessionActions({
    sessions,
    active,
    sessionsRef,
    setSessions,
    applySessions,
    setActive,
    setPage,
    setConfig,
    setBootError,
    setRenaming,
    setMissing,
    goneRoot,
    setGoneRoot,
    setKept,
    setExecModes,
    setPlans,
    workbenchBySession,
    setShowTerm,
    setSidebarOpen,
    setMenu,
    setConfirm,
    refreshOrphans,
    pickDir,
    touchSession,
    newSession,
    noteError,
  });

  const {
    scheduleMenu,
    scheduleCompose,
    scheduleCreateMenu,
    rerunMissed,
    dismissAllMissed,
  } = useScheduleActions({
    sessions,
    activeSession,
    missedSchedules,
    setMissedSchedules,
    settleMissed,
    reloadSchedules,
    setActive,
    setPage,
    setSchedSnippet,
    setSelectedSchedule,
    setSchedCreating,
    setMenu,
    setConfirm,
    noteError,
  });

  /** 工作台标签栏的"+"菜单：往抽屉里添一个标签。已开着的项只是激活。
   *  以后的新面板在这里加一行，再到抽屉里加一个渲染分支。 */
  const workbenchAddMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    setMenu({
      x: e.clientX,
      y: e.clientY,
      entries: [
        {
          label: t("app.workbench.browser"),
          action: () => {
            // 已经开着就再开一页（浏览器"+"的直觉）；还没开就先开起来，
            // 第一页宿主自己建。
            const had = wb.tabs.some((x) => x.kind === "browser");
            openTab({ kind: "browser" });
            if (had && browserPages.tabs.length > 0 && activeSession) {
              void browserNewTab(activeSession.id)
                .then(applyBrowserPanel)
                .catch(() => {});
            }
          },
        },
        { label: t("app.workbench.changes"), action: () => openTab({ kind: "changes" }) },
        { label: t("app.workbench.files"), action: () => openTab({ kind: "files" }) },
        // 应用和浏览器、文件同一级：挂在对话旁边边用边看。在改的那个标出来。
        ...appChoices.map(({ app, editing }) => ({
          label: app.name,
          hint: editing ? t("apps.editingHint") : t("apps.appHint"),
          action: () => openAppTab(app),
        })),
        { label: t("apps.allApps"), action: () => setAppPick(true) },
      ],
    });
  };

  if (bootError) {
    return (
      <div className="boot-fail">
        <h1>{t("app.boot.failed")}</h1>
        <pre className="boot-error">{bootError}</pre>
        <button className="primary" onClick={() => window.location.reload()}>
          {t("app.boot.reload")}
        </button>
      </div>
    );
  }

  if (booting || !config) {
    // 冷启动那一两秒别留纯白屏 —— 给个品牌骨架，让"在启动"看得出来。
    return (
      <div className="booting">
        <div className="booting-logo">Riot</div>
        <div className="booting-spinner" aria-label={t("app.boot.starting")} />
      </div>
    );
  }

  /** 抽屉逻辑上开着。窗口右上角归谁看 drawerPresent（含收起动画）。 */
  const drawerVisible = activeSession !== null && wb.open;
  /** 任务详情占用的就是抽屉这个位置：任务页前台 + 选中了任务才有。 */
  const selSchedule = schedulePage
    ? (schedules.find((t) => t.id === selectedSchedule) ?? null)
    : null;
  /** 右侧栏归定时任务：看详情，或填创建表单。 */
  const schedRailOpen = selSchedule !== null || (schedulePage && schedCreating);
  /** 窗口级分栏开关。钉在 .shell 右上角，不进顶栏 / 抽屉文档流。 */
  const windowControls = (
    <WindowControls
      terminalOpen={showTerm}
      terminalEnabled={activeSession !== null}
      terminalRunning={agentTermsHere}
      // 收着、且有模型的服务在跑：打开时直接切到它 —— 计数就是在说"这里
      // 有东西"，点开却落在一个空 shell 上等于答非所问。
      onToggleTerminal={() =>
        !showTerm && agentTermsHere > 0 ? openAgentTerminal() : setShowTerm((v) => !v)
      }
      drawerOpen={wb.open}
      drawerEnabled={activeSession !== null}
      onToggleDrawer={() => {
        if (wb.open) collapseDrawer();
        else openDrawer();
      }}
    />
  );

  return (
    <ProjectRootContext.Provider value={activeSession?.root ?? ""}>
    <SessionIdContext.Provider value={activeSession?.id ?? ""}>
    <div
      className={pageSwitching ? "shell page-switch" : "shell"}
      data-fullscreen={fullscreen ? "" : undefined}
    >
      {/* anchor=end：内层贴壳的**右**缘。侧栏的左缘钉死在窗口左边，
          收起时动的是右缘 —— 内层跟着右缘走，整条侧栏才是被主区往左
          推出屏幕；贴左缘的话它原地不动、只是被从右往左啃掉，而主区
          左缘在移动，两样东西速度不一致，看起来就成了"主区盖上去"。
          详见 styles.css 的 .slide-panel.end。 */}
      {/* 窄屏：侧栏是浮在对话上的抽屉，点遮罩收起。桌面上不渲染这层。 */}
      {isMobile && sidebarOpen ? (
        <div className="mobile-backdrop" onClick={toggleSidebar} aria-hidden />
      ) : null}
      <SlidePanel
        axis="x"
        anchor="end"
        className="side"
        open={sidebarOpen}
        size={sidebarW}
        shown={sidebarShown}
        keepMounted
        onVisualOpen={setSidebarVisual}
      >
          <Sidebar
            width={sidebarW}
            projects={projects}
            missing={missing}
            sessions={sessions}
            active={active}
            renaming={renaming}
            onSelect={(id) => {
              setActive(id);
              setPage("chat");
              closeSidebarIfMobile();
            }}
            recency={recency}
            onNewSession={(root) => {
              closeSidebarIfMobile();
              return newSession(root);
            }}
            onOpenProject={openProject}
            onSettings={() => {
              closeSidebarIfMobile();
              setShowSettings(true);
            }}
            onSchedules={openSchedules}
            schedulesActive={schedulePage}
            onApps={openApps}
            appsActive={appsPage}
            missedSchedules={missedSchedules.length}
            onSessionMenu={sessionMenu}
            onProjectMenu={projectMenu}
            menuAnchor={menu?.anchor ?? null}
            onRenameSubmit={doRename}
            onRenameCancel={() => setRenaming(null)}
            onCollapse={toggleSidebar}
            orphanWorktrees={orphans.length}
            onOrphanWorktrees={() => setShowOrphans(true)}
          />
      </SlidePanel>
      {sidebarOpen ? (
        <Resizer
          axis="x"
          onStart={() => {
            dragFrom.current = sidebarW;
            dragLive.current = sidebarW;
            const avail = window.innerWidth - sidebarW;
            const right = isMobile
              ? null
              : schedRailOpen
                ? { kind: "sched" as const, w: schedDetailW }
                : rightDrawerOpen
                  ? { kind: "drawer" as const, w: drawerW }
                  : null;
            sidebarDragRight.current =
              right && avail > 0 ? { kind: right.kind, ratio: right.w / avail, live: right.w } : null;
          }}
          onDelta={(d) => {
            // 左栏变宽变窄时，主区和右列按按下那一刻的比例一起让、一起回来
            // （见 rightShare）。右列开着时左栏最多拖到给两者都留够下限。
            const right = sidebarDragRight.current;
            const rightMin = right ? (right.kind === "sched" ? SCHED_DETAIL.min : DRAWER_MIN) : 0;
            const w = clamp(dragFrom.current + d, SIDEBAR.min, sidebarDragMax(rightMin));
            dragLive.current = w;
            setSidebarW(w);
            if (right?.kind === "drawer") {
              right.live = rightShare(right.ratio, w, DRAWER_MIN);
              setDrawerW(right.live);
            } else if (right?.kind === "sched") {
              right.live = rightShare(right.ratio, w, SCHED_DETAIL.min, SCHED_DETAIL.max);
              setSchedDetailW(right.live);
            }
          }}
          onEnd={() => {
            savePx(LS.sidebar, dragLive.current);
            const right = sidebarDragRight.current;
            sidebarDragRight.current = null;
            if (right) savePx(right.kind === "sched" ? LS.schedDetail : LS.drawer, right.live);
          }}
          onReset={() => {
            setSidebarW(SIDEBAR.def);
            savePx(LS.sidebar, SIDEBAR.def);
          }}
        />
      ) : null}

      <div className="main">
        {/* 任务页不要这条会话工具栏 —— 标题、设置、面板开关管的都是
            会话。侧栏收起时开关由任务页顶部区承接，开着时在侧栏顶栏。 */}
        {offChat ? null : (
          <TopBar
            sidebarOpen={sidebarVisual}
            onToggleSidebar={toggleSidebar}
            session={activeSession}
            permission={activePermission}
            onPermission={pickPermission}
            onSessionMenu={topbarSessionMenu}
            sessionCfgOpen={showSessionCfg}
            sessionCfgEnabled={activeSession !== null}
            onToggleSessionCfg={() => setShowSessionCfg((v) => !v)}
            onOpenBrowser={() => openTab({ kind: "browser" })}
            reserveControls={!drawerVisual}
            onWorktreeMenu={worktreeMenu}
            repo={repoStatus}
            onOpenEnv={toggleEnv}
            envOpen={envShown}
            onBranchMenu={branchMenu}
          />
        )}

        {updateNotice ? (
          <UpdateBanner info={updateNotice} controls={update} onDismiss={update.dismiss} />
        ) : null}

        <div className="workarea" ref={bindWorkarea}>
          <div className="chat-col" ref={trackChatColWidth}>
            {schedulePage ? (
              <SchedulesPage
                schedules={schedules}
                missed={missedSchedules}
                selected={selectedSchedule}
                onSelect={(id) => {
                  // 点开一条任务的详情就把创建表单收掉：同一块地方。
                  if (id) setSchedCreating(false);
                  setSelectedSchedule(id);
                }}
                sidebarOpen={sidebarVisual}
                onToggleSidebar={toggleSidebar}
                onMenu={scheduleMenu}
                menuAnchor={menu?.anchor ?? null}
                onCreate={scheduleCreateMenu}
                onClearDone={() => {
                  const done = schedules.filter(isDoneSchedule);
                  if (done.length === 0) return;
                  setConfirm({
                    title: tn("app.schedules.clearDoneTitle", done.length),
                    body: t("app.schedules.clearDoneBody"),
                    confirmLabel: t("app.schedules.clearDone"),
                    action: () =>
                      void Promise.all(done.map((t) => scheduleDelete(t.id)))
                        .then(() => {
                          setSelectedSchedule((id) =>
                            id && done.some((t) => t.id === id) ? null : id,
                          );
                          reloadSchedules();
                        })
                        .catch((err: unknown) => noteError(t("app.error.clearDone"), err)),
                  });
                }}
                onSuggest={scheduleCompose}
                onRerunMissed={rerunMissed}
                onDismissMissed={dismissAllMissed}
              />
            ) : null}
            {appsPage ? (
              <AppsPage
                apps={apps}
                selected={selectedApp}
                requested={appView}
                onSelect={(id) => {
                  setSelectedApp(id);
                  // 用户自己换了地方：之前"去看详情的某一页"的请求作废，不然应用页
                  // 下次挂载（从对话切回来）会把那一页又打开一遍。
                  setAppView(null);
                }}
                onCreate={createApp}
                onEdit={(a, target, text) => void editApp(a, target, text)}
                projects={projects}
                sessions={sessions}
                defaultRoot={activeSession?.root ?? projects[0] ?? null}
                providers={config?.config.providers ?? []}
                defaultModel={
                  activeSession?.provider && activeSession.model
                    ? { provider: activeSession.provider, model: activeSession.model }
                    : null
                }
                onDelete={deleteApp}
                onChanged={reloadApps}
                onImported={(a) => {
                  reloadApps();
                  setSelectedApp(a.id);
                }}
                onError={noteError}
                refreshKey={changesRev}
                sidebarOpen={sidebarVisual}
                onToggleSidebar={toggleSidebar}
              />
            ) : null}
            {activeSession ? (
              mountedSessions.map((s) => {
                const visible = !offChat && s.id === activeSession.id;
                const kids = forksBySession.get(s.id);
                return (
                  <div
                    key={s.id}
                    className={visible ? "chat-pane" : "chat-pane is-hidden"}
                    aria-hidden={!visible}
                    inert={!visible}
                  >
                    <Chat
                      sessionId={s.id}
                      visible={visible}
                      expectHistory={s.title != null}
                      config={config}
                      workspace={s.root}
                      workspaceMissing={missing.has(s.root)}
                      onMissingWorkspace={() =>
                        // worktree 没了不等于项目没了：别把用户带去「移除项目」。
                        s.forkedFrom?.worktree
                          ? noteError(t("app.worktree.goneTitle"), t("app.worktree.gone", { path: s.root }))
                          : setGoneRoot(s.root)
                      }
                      initialMode={s.mode}
                      initialPlanning={s.planning}
                      initialMultitask={s.multitask}
                      sessionProvider={s.provider ?? ""}
                      sessionModel={s.model ?? ""}
                      onSessionEndpoint={(provider, model) =>
                        patchSession(s.id, { provider, model })
                      }
                      sessionThinking={s.thinking}
                      onSessionThinking={(thinking) => patchSession(s.id, { thinking })}
                      onConfig={setConfig}
                      onOpenSettings={() => setShowSettings(true)}
                      permissionPick={permPick?.id === s.id ? permPick.pick : null}
                      onPermissionChange={(m) =>
                        setExecModes((prev) => (prev[s.id] === m ? prev : { ...prev, [s.id]: m }))
                      }
                      execMode={execModes[s.id] ?? s.mode}
                      onFirstMessage={onFirstMessage}
                      onSessionEmptied={onSessionEmptied}
                      onAgentBrowser={() => {
                        if (!visible) return;
                        openTab({ kind: "browser" });
                      }}
                      onAgentPreview={(p) => {
                        // 后台会话不抢前台的预览面板 —— 切回来时不补开，
                        // 和浏览器同一个取舍。
                        if (!visible) return;
                        // 模型可能传相对路径（内核按会话目录解析成功了），
                        // 前端拿到的是原文，同样按会话根目录拼绝对路径。
                        const abs = looksAbsPath(p)
                          ? p
                          : `${s.root.replace(/[\\/]+$/, "")}/${p}`;
                        // 开的是应用的源码：对话里那张卡下面已经在就地跑它了
                        // （见 ToolCard），右侧不再开一个画错的网页预览。
                        if (appDirOfIndex(abs)) return;
                        openFilePreview(abs);
                      }}
                      onFork={(messageId) => forkFrom(s.id, messageId)}
                      {...(kids ? { forks: kids, onOpenSession: openSession } : {})}
                      {...(s.forkedFrom
                        ? { forkOrigin: forkOriginOf(s.forkedFrom, sessions, openAt) }
                        : {})}
                      {...(jump?.sessionId === s.id ? { jumpTo: jump, onJumped: clearJump } : {})}
                      onTurnEnd={() => setChangesRev((n) => n + 1)}
                      // 一轮里连着改很多文件时并成每秒一次重读（见 useDiskRev）。
                      onFilesChanged={notifyDiskChanged}
                      onBusy={(b) => patchSession(s.id, { busy: b })}
                      onPlanChange={onPlanChange}
                      onRunChange={onRunChange}
                      onPlanOpen={() => openTab({ kind: "plan" })}
                      insertText={visible ? (termSnippet ?? pickSnippet ?? schedSnippet) : null}
                      onInserted={() => {
                        setTermSnippet(null);
                        setPickSnippet(null);
                        setSchedSnippet(null);
                      }}
                    />
                  </div>
                );
              })
            ) : !offChat ? (
              <Welcome
                projects={projects}
                missing={missing}
                onNewSession={newSession}
                onOpenProject={openProject}
                onSetup={() => setShowOnboarding(true)}
              />
            ) : null}
          </div>
          {/* 「环境」常驻在对话右边一栏：壳常挂以便首次展开就有滑入/弹出
              过渡，内容跟 envPresent 走（收起动画播完再卸载）。 */}
          <EnvSide
            open={envVisible}
            present={envPresent}
            swap={envSwap}
            session={activeSession}
            run={activeSession ? runs[activeSession.id] : undefined}
            repo={repoStatus}
            refreshKey={changesRev}
            envRev={envRev}
            onOpenSessionSettings={() => setShowSessionCfg(true)}
            onOpenSettings={(tab) => {
              setSettingsTab(tab);
              setShowSettings(true);
            }}
          />
        </div>

        {showTerm ? (
          <Resizer
            axis="y"
            onStart={() => {
              dragFrom.current = termH;
              dragLive.current = termH;
            }}
            onDelta={(d) => {
              // 终端拖的是上缘：往上（负位移）变高
              const h = clamp(
                dragFrom.current - d,
                TERM.min,
                Math.round(window.innerHeight * 0.65),
              );
              dragLive.current = h;
              setTermH(h);
            }}
            onEnd={() => savePx(LS.term, dragLive.current)}
            onReset={() => {
              setTermH(TERM.def);
              savePx(LS.term, TERM.def);
            }}
          />
        ) : null}
        {/* 常驻挂载（keepMounted）：收起只是壳收到 0，shell 和回滚缓冲
            都留着。visible 用 termPresent —— 收起动画那一拍里内容还得
            显示着，不然是内容先消失、空壳再收起。

            anchor 用默认的 start（内层贴壳顶）：底栏的下缘钉在窗口底，
            收起时动的是上缘，内层贴住上缘才会整块随壳往下滑出窗口。
            规则和取舍见 styles.css 的 .slide-panel.end。
            `[约束]` 这里**不能**用 end。那是"从顶上裁"，而终端的标签栏和
            输出全在上半截：收到一半时它们已经被吃光，剩下一块和对话区
            同色的空矩形在缩，看起来就是"直接消失"而不是收起来了。 */}
        <SlidePanel axis="y" open={showTerm} size={termH} keepMounted>
          <TerminalPanel
            visible={termPresent}
            height={termH}
            sessionId={activeSession?.id ?? null}
            defaultRoot={activeSession?.root ?? projects[0] ?? null}
            onHide={() => setShowTerm(false)}
            onSendSelection={setTermSnippet}
          />
        </SlidePanel>
      </div>

      {/* 抽屉是 main 的兄弟：整列全高（Codex 同款），terminal 只垫在对话
          下面。抽屉和对话共享同一个会话 —— 这正是它存在的意义：你和模型
          看同一个页面。

          里面是多标签工作台：顶部一条统一标签栏，浏览器 / Git 改动 /
          每个预览文件各占一个标签，共存不互斥。整列同一时刻仍只显示
          一个标签的内容 —— 并排铺开会把对话挤成一条缝。宽度所有标签
          共享，拖过一次全都记住。

          任务页前台时这个位置归定时任务（详情或创建表单；进入任务页时
          工作台已被收起，见侧栏的 onSchedules）。 */}
      {schedRailOpen ? (
        <Resizer
          axis="x"
          onStart={() => {
            dragFrom.current = schedDetailW;
            dragLive.current = schedDetailW;
          }}
          onDelta={(d) => {
            // 详情拖的是左缘：往左（负位移）变宽
            const w = clamp(
              dragFrom.current - d,
              SCHED_DETAIL.min,
              Math.min(
                SCHED_DETAIL.max,
                rightPanelMax(sidebarOpen ? sidebarW : 0, SCHED_DETAIL.min),
              ),
            );
            dragLive.current = w;
            setSchedDetailW(w);
          }}
          onEnd={() => savePx(LS.schedDetail, dragLive.current)}
          onReset={() => {
            setSchedDetailW(SCHED_DETAIL.def);
            savePx(LS.schedDetail, SCHED_DETAIL.def);
          }}
        />
      ) : null}
      <SlidePanel
        axis="x"
        className="rail"
        open={schedRailOpen}
        size={schedDetailW}
        keepMounted
      >
        {selSchedule ? (
          <ScheduleDetail
            key={selSchedule.id}
            task={selSchedule}
            width={schedDetailW}
            sessions={sessions}
            projects={projects}
            providers={config?.config.providers ?? []}
            onClose={() => setSelectedSchedule(null)}
            onMenu={scheduleMenu}
            onError={noteError}
            onOpenSession={(id) => {
              setActive(id);
              setSelectedSchedule(null);
              setPage("chat");
            }}
          />
        ) : schedulePage && schedCreating ? (
          <ScheduleCreatePanel
            width={schedDetailW}
            sessions={sessions}
            projects={projects}
            providers={config?.config.providers ?? []}
            defaultRoot={activeSession?.root ?? null}
            onClose={() => setSchedCreating(false)}
            onCreated={(t) => {
              // 宿主也会广播 schedule_changed，这里先把新任务放进列表并
              // 选中：面板原地从表单换成它的详情，不用等那一拍。
              setSchedules((prev) => [...prev.filter((x) => x.id !== t.id), t]);
              setSchedCreating(false);
              setSelectedSchedule(t.id);
              reloadSchedules();
            }}
          />
        ) : null}
      </SlidePanel>

      {!schedRailOpen && drawerVisible && activeSession ? (
        <Resizer
          axis="x"
          onStart={() => {
            dragFrom.current = drawerW;
            dragLive.current = drawerW;
          }}
          onDelta={(d) => {
            // 抽屉拖的是左缘：往左（负位移）变宽。顶到主区下限还继续往左，
            // 就把左栏一点点推出窗口（主区宽度不动），往回拖它跟着回来。
            // 推到红绿灯那一段为止，免得红绿灯压到顶栏标题上。
            const { drawer, sidebarShown: shown } = drawerDragLayout(
              dragFrom.current - d,
              sidebarOpen ? sidebarW : 0,
              sidebarOpen && !isMobile,
              IS_MAC && !fullscreen ? SIDEBAR_PUSH_FLOOR_LIGHTS : 0,
            );
            dragLive.current = drawer;
            sidebarShownLive.current = shown;
            setDrawerW(drawer);
            setSidebarShown(shown);
          }}
          onEnd={() => {
            // 松手时决定被推的左栏去留。这一拍 .dragging 跟着摘掉，面板
            // 过渡恢复，两种结局都从当前位置沿面板曲线走完，不跳。
            const shown = sidebarShownLive.current;
            if (shown !== null) {
              sidebarShownLive.current = null;
              setSidebarShown(null);
              if (sidebarPushCollapses(shown, sidebarW)) {
                // 抽屉留在原宽；左栏收到 0，主区接住腾出来的宽度。
                collapseSidebar();
              } else {
                // 弹回：左栏回全宽，抽屉同步退回主区下限那一档。
                dragLive.current = rightPanelMax(sidebarW, DRAWER_MIN);
                setDrawerW(dragLive.current);
              }
            }
            savePx(LS.drawer, dragLive.current);
          }}
          onReset={() => {
            const w = drawerDefault();
            setDrawerW(w);
            savePx(LS.drawer, w);
          }}
        />
      ) : null}
      {/* anchor 用默认的 start：右列的右缘钉死在窗口右边，收起时动的是
          左缘 —— 内层跟着左缘走，整块才是被主区往右推出去（和侧栏对称）。
          代价是标签栏会从窗口角上那组分栏开关底下滑过，靠开关的渐变底
          接住，见 styles.css 的 .win-controls.docked::before。 */}
      <SlidePanel
        axis="x"
        className="rail"
        open={rightDrawerOpen}
        size={drawerW}
        keepMounted
        onVisualOpen={setDrawerVisual}
      >
        {drawerPresent && activeSession ? (
          <WorkbenchDrawer
            session={activeSession}
            width={drawerW}
            wb={wb}
            activeTab={activeTab}
            shownKind={shownKind}
            plan={plans[activeSession.id]}
            changesRev={changesRev}
            browserPages={browserPages}
            applyBrowserPanel={applyBrowserPanel}
            patchBrowserTab={patchBrowserTab}
            selectBrowserPage={selectBrowserPage}
            closeBrowserPage={closeBrowserPage}
            openTab={openTab}
            closeTab={closeTab}
            workbenchAddMenu={workbenchAddMenu}
            showEmpty={showWorkbenchEmpty}
            apps={apps}
            appChoices={appChoices}
            openAppTab={openAppTab}
            onAllApps={() => setAppPick(true)}
            reloadApps={reloadApps}
            setPickSnippet={setPickSnippet}
            setSchedSnippet={setSchedSnippet}
            retitleSubagent={retitleSubagent}
            previewPanelShown={previewPanelShown}
            previewWarm={previewWarm}
            activePreviewPath={activePreviewPath}
            hasFilesTab={hasFilesTab}
            previewPaths={previewPaths}
            toggleTree={toggleTree}
            openFromTree={openFromTree}
            treeMenu={treeMenu}
            tabMenu={tabMenu}
            pageMenu={pageMenu}
            pickAndPreview={pickAndPreview}
            treeFilterFocus={treeFilterFocus}
          />
        ) : null}
      </SlidePanel>

      {/* 钉在窗口右上角。任务页没有这条会话工具栏，开关也不露。 */}
      {offChat ? null : windowControls}

      {appPick && activeSession ? (
        <AppPickDialog
          apps={apps}
          editingId={boundApp(activeSession.id)}
          onPick={(app) => {
            setAppPick(false);
            openAppTab(app);
          }}
          onManage={() => {
            setAppPick(false);
            openAppsPage();
          }}
          onClose={() => setAppPick(false)}
        />
      ) : null}

      {showOnboarding && config ? (
        <Onboarding
          status={config}
          onStatus={setConfig}
          onClose={() => setShowOnboarding(false)}
          onOpenProject={() => void openProject()}
        />
      ) : null}

      {showSettings ? (
        <Settings
          initialTab={settingsTab}
          status={config}
          onStatus={setConfig}
          onOpenOnboarding={() => {
            setShowSettings(false);
            setShowOnboarding(true);
          }}
          onClose={() => {
            setShowSettings(false);
            // 设置页里删了记忆、关了 MCP、改了服务方名，右侧「环境」栏全程
            // 挂着没卸载，关设置时推一下让它重读。
            setEnvRev((n) => n + 1);
          }}
          activeRoot={activeSession?.root ?? null}
          appVersion={update.version}
          update={update.info}
          updateChecking={update.checking}
          updateError={update.error}
          updateControls={update}
          onCheckUpdate={() => void update.check()}
          navWidth={sidebarW}
        />
      ) : null}

      {activeSession && showSessionCfg ? (
        // key 让切换会话时弹窗重挂载，草稿不会串到另一个会话头上。
        <SessionSettings
          key={activeSession.id}
          session={activeSession}
          // 会话继承到的是"模型叠在服务方之上"的结果，和宿主 resolve() 同序。
          // 只传服务方的话，模型上单独设过的字段在这里会显示成另一个数。
          inherited={inheritedSampling(
            config.config,
            activeSession.provider || undefined,
            activeSession.model || undefined,
          )}
          presets={config.config.prompts ?? []}
          onSavePreset={savePromptPreset}
          onPatch={(patch) => patchSession(activeSession.id, patch)}
          onClose={() => setShowSessionCfg(false)}
        />
      ) : null}

      {menu ? <ContextMenu menu={menu} onClose={() => setMenu(null)} /> : null}
      <ImageLightboxHost />
      {dirPicker.element}
      {confirm ? <ConfirmDialog c={confirm} onClose={() => setConfirm(null)} /> : null}
      {forkReq ? (
        <ForkDialog
          key={`${forkReq.sessionId}\n${forkReq.messageId}`}
          req={forkReq}
          onClose={() => setForkReq(null)}
          onFork={(worktree) => doFork(forkReq, worktree)}
        />
      ) : null}
      {showOrphans ? (
        <OrphanWorktreesDialog
          orphans={orphans}
          onDiscard={async (path) => {
            await discardOrphanWorktree(path);
            refreshOrphans();
          }}
          onClose={() => setShowOrphans(false)}
        />
      ) : null}
      {goneRoot ? (
        <MissingProjectDialog
          root={goneRoot}
          onClose={() => setGoneRoot(null)}
          onRemove={() =>
            void doRemoveProject(goneRoot).catch((err: unknown) =>
              noteError(t("app.error.removeProject"), err),
            )
          }
          onRelocate={() => void relocateGone(goneRoot)}
        />
      ) : null}
    </div>
    </SessionIdContext.Provider>
    </ProjectRootContext.Provider>
  );
}

/**
 * 内置浏览器的状态，但等它至少有一页。
 *
 * 面板第一次打开时，挂载那边的 browser_open 会建一个空白的「新标签页」。
 * 链接这边若在那之前就看到「一页都没有」、发出导航，导航落在宿主自己开
 * 的第一页上，随后又被面板建的空白页顶成激活页 —— 表现是点了链接面板开
 * 了，却停在新标签页。等第一页出现再按 planPanelOpen 走（激活页是空白
 * 新标签就在它上面导航），两边就不抢了。浏览器起不来时最多等 8 秒，照
 * 原来的路子走。
 */
async function browserStateWithTab(sid: string) {
  for (let i = 0; i < 40; i++) {
    const s = await browserState(sid).catch(() => null);
    if (s && s.tabs.length > 0) return s;
    await new Promise((r) => setTimeout(r, 200));
  }
  return browserState(sid);
}
