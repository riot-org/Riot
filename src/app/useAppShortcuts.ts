import { type Dispatch, type SetStateAction, useEffect } from "react";

import { onMenuCommand, type SessionInfo } from "../bridge";
import type { SettingsTab } from "../components/Settings";
import type { WorkbenchState, WorkbenchTab } from "../components/Workbench";
import { isModKey, terminalOwnsKey } from "../lib/keys";
import type { MenuCommand } from "../lib/nativeMenu";

type TabKind = WorkbenchTab["kind"];

/**
 * 全局 ⌘ 快捷键（Windows / Linux 上是 Ctrl，见 lib/keys）。macOS 用户带着
 * Finder/浏览器的肌肉记忆来 —— ⌘N 新会话、⌘, 设置、⌘B 侧栏、⌘J 终端。
 *
 * `[约束]` Windows / Linux 上焦点在终端里时一个都不拦：Ctrl+W / P / N / B /
 * J 都是 shell 的键，拦下来就是在终端里删个词却关掉了标签。
 *
 * `[约束]` ⌘W 必须拦下来 preventDefault，否则 WKWebView 默认会关掉整个
 * 窗口 —— 用户想关的多半是一个面板，不是整个应用。这里把它接住当"收起
 * 当前抽屉/终端"，没有可收的就静默吃掉，绝不放它去关窗。
 */
export function useAppShortcuts({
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
}: {
  activeSession: SessionInfo | null;
  projects: string[];
  newSession: (root: string) => Promise<void>;
  openProject: () => Promise<void>;
  checkForUpdate: () => Promise<unknown>;
  openSchedules: () => void;
  openApps: () => void;
  toggleSidebar: () => void;
  wb: WorkbenchState;
  activeKind: TabKind | null;
  openTab: (tab: WorkbenchTab) => void;
  collapseDrawer: () => void;
  pickAndPreview: () => void;
  closeTab: (id: string) => void;
  /** 浏览器标签栏上的页面：有哪些、哪一页在前台。 */
  browserPages: { tabs: readonly unknown[]; active: number };
  closeBrowserPage: (pageId: number) => void;
  appsPage: boolean;
  setSettingsTab: Dispatch<SetStateAction<SettingsTab | undefined>>;
  setShowSettings: Dispatch<SetStateAction<boolean>>;
  setShowTerm: Dispatch<SetStateAction<boolean>>;
  setTreeFilterFocus: Dispatch<SetStateAction<number>>;
}) {
  useEffect(() => {
    // 应用页上不画工作台抽屉，但 `wb` 原样留着（回到对话时还是原来那几个
    // 标签）。开关抽屉、关标签的命令在那里都不该生效 —— 画面上什么都没变，
    // 被关掉的却是当前会话看不见的浏览器页和预览。
    const drawerHidden = appsPage;
    const drawerOpen = wb.open && !drawerHidden;
    const run = (cmd: MenuCommand) => {
      switch (cmd) {
        case "newSession": {
          const root = activeSession?.root ?? projects[0];
          if (root) void newSession(root);
          return;
        }
        case "openDir":
          void openProject();
          return;
        case "settings":
          setSettingsTab(undefined);
          setShowSettings(true);
          return;
        case "checkUpdate":
          setSettingsTab("about");
          setShowSettings(true);
          void checkForUpdate();
          return;
        case "toggleSidebar":
          toggleSidebar();
          return;
        case "toggleTerminal":
          // 终端组跟着会话走，欢迎页上没有归属可言 —— 不开。
          if (activeSession) setShowTerm((v) => !v);
          return;
        case "toggleBrowser":
          if (!activeSession || drawerHidden) return;
          if (activeKind === "browser") collapseDrawer();
          else openTab({ kind: "browser" });
          return;
        case "toggleChanges":
          if (!activeSession || drawerHidden) return;
          if (activeKind === "changes") collapseDrawer();
          else openTab({ kind: "changes" });
          return;
        case "toggleFiles":
          if (!activeSession || drawerHidden) return;
          if (activeKind === "files") collapseDrawer();
          else openTab({ kind: "files" });
          return;
        case "quickOpen":
          // 快速打开（VS Code 同键）：开出文件树、光标落进筛选框，直接敲文件名。
          if (!activeSession || drawerHidden) return;
          openTab({ kind: "files" });
          setTreeFilterFocus((n) => n + 1);
          return;
        case "openFile":
          // 系统文件选择框。项目里的文件走快速打开更快，这条留给项目外的文件。
          if (activeSession && !drawerHidden) pickAndPreview();
          return;
        case "closeTab":
          // 浏览器在前台时关的是当前页面（Chrome 肌肉记忆），最后一页连带
          // 收掉浏览器标签；其余情况关激活的工作台标签；空状态收抽屉；没
          // 抽屉就收终端；都没有就什么都不做（绝不关窗）。
          if (drawerOpen && wb.active === "browser" && browserPages.tabs.length > 0) {
            closeBrowserPage(browserPages.active);
          } else if (drawerOpen && wb.active) {
            closeTab(wb.active);
          } else if (drawerOpen) {
            collapseDrawer();
          } else {
            setShowTerm((v) => (v ? false : v));
          }
          return;
        case "schedules":
          openSchedules();
          return;
        case "apps":
          openApps();
          return;
      }
    };
    /**
     * 按键 → 命令。带不带 shift 是两条命令：⌘⇧G / ⌘⇧E 让开了不带 shift 的
     * "查找下一个""用选区查找"这类惯例。
     *
     * 拦下的键一律 preventDefault：⌘W 不能去关窗口、⌘P 不能去打印；macOS 上
     * 页面拦下的键也不会再派给应用菜单，同一条命令不会跑两次。
     */
    const onKey = (e: KeyboardEvent) => {
      if (!isModKey(e) || e.altKey || terminalOwnsKey(e.target)) return;
      const k = e.key.toLowerCase();
      const cmd: MenuCommand | null = e.shiftKey
        ? ({ o: "openDir", g: "toggleChanges", e: "toggleFiles" } as const)[k] ?? null
        : (
            {
              n: "newSession",
              ",": "settings",
              b: "toggleSidebar",
              j: "toggleTerminal",
              t: "toggleBrowser",
              p: "quickOpen",
              o: "openFile",
              w: "closeTab",
            } as const
          )[k] ?? null;
      if (!cmd) return;
      e.preventDefault();
      run(cmd);
    };
    window.addEventListener("keydown", onKey);
    const offMenu = onMenuCommand((cmd) => run(cmd as MenuCommand));
    return () => {
      window.removeEventListener("keydown", onKey);
      offMenu();
    };
  }, [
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
  ]);
}
