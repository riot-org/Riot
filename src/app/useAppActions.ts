import {
  type Dispatch,
  type MutableRefObject,
  type SetStateAction,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import {
  appCreate,
  appDelete,
  type AppInfo,
  appSnapshot,
  createSession,
  encodeAppForComposer,
  onAppOpenRequest,
  type SessionInfo,
  setSessionModel,
} from "../bridge";
import type { AppEditTarget } from "../components/AppsPage";
import type { ConfirmRequest } from "../components/ConfirmDialog";
import { EMPTY_WORKBENCH, tabId, type WorkbenchState, type WorkbenchTab } from "../components/Workbench";
import { useT } from "../i18n";
import { bindApp, boundApp } from "../lib/appBindings";
import { inheritEffort } from "../lib/inheritEffort";
import {
  emitOpenApp,
  type OpenAppView,
  sameAppDir,
  subscribeAppFix,
  subscribeAppMention,
  subscribeOpenApp,
} from "../lib/appsBus";

/**
 * 应用（见 components/AppsPage）在对话这边的操作：在某个对话里修改 / 新建
 * 应用、对话旁边挂应用的预览、`@` 了应用时把它记到这个对话上、删除应用，
 * 以及从别处跳到应用页。
 *
 * `[约束]` 在 App 里的调用位置要在"切会话换工作台"那个 effect 之后：换回
 * 一个在改应用的对话时，这里补标签的 effect 必须排在工作台整组换上**之后**
 * 跑，反过来的话补上的标签会被整组换掉。
 */
export function useAppActions({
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
}: {
  apps: AppInfo[];
  reloadApps: () => void;
  activeSession: SessionInfo | null;
  active: string | null;
  setActive: Dispatch<SetStateAction<string | null>>;
  setPage: Dispatch<SetStateAction<"chat" | "schedules" | "apps">>;
  setSessions: Dispatch<SetStateAction<SessionInfo[]>>;
  touchSession: (id: string) => void;
  setWb: Dispatch<SetStateAction<WorkbenchState>>;
  workbenchBySession: MutableRefObject<Map<string, WorkbenchState>>;
  prevSessionId: MutableRefObject<string | null>;
  openTab: (tab: WorkbenchTab) => void;
  setSelectedApp: Dispatch<SetStateAction<string | null>>;
  setAppView: Dispatch<SetStateAction<{ id: string; view: OpenAppView; seq: number } | null>>;
  setSchedSnippet: Dispatch<SetStateAction<string | null>>;
  setConfirm: Dispatch<SetStateAction<ConfirmRequest | null>>;
  noteError: (title: string, e: unknown) => void;
}) {
  const { t } = useT();
  // 只在建会话那一刻读，不进 editApp 的依赖：会话对象每有动静就换新的。
  const activeSessionRef = useRef(activeSession);
  activeSessionRef.current = activeSession;
  /**
   * 修改应用：在用户选的对话里改（和定时任务的「运行在」同一套：某个项目
   * 的新会话，或一个现有会话）。工作台挂上这个应用的实时预览，边说边看；
   * 输入框里放好应用块（`@名称`），光标在后面，用户直接说要改什么 —— 应用块
   * 发给模型时自带目录和「先读 AGENTS.md」，不用再预填一句带路径的话
   * （docs/APPS_PRODUCT.md §9.3）。`text` 是要跟在应用块后面的话：应用里
   * sendPrompt 的那句、「让 Riot 修」的报错和日志。都不自动发送。
   */
  const editApp = useCallback(
    async (app: AppInfo, target: AppEditTarget, text?: string) => {
      // 改之前没记录的改动先收进一版：这一轮改坏了能回到这里。
      void appSnapshot(app.id).catch(() => {});
      let sid: string;
      if (target.kind === "session") {
        sid = target.id;
      } else {
        try {
          let info = await createSession(target.root);
          // 选了和全局默认不同的模型：建好就换（和定时任务、「新会话」同一种做法）。
          const m = target.model;
          if (m && (m.provider !== info.provider || m.model !== info.model)) {
            try {
              await setSessionModel(info.id, m.provider, m.model);
              info = { ...info, provider: m.provider, model: m.model };
            } catch {
              // 会话已经建好了，模型停在创建时的全局默认上。
            }
          }
          info = await inheritEffort(info, activeSessionRef.current);
          setSessions((prev) => [...prev, info]);
          sid = info.id;
        } catch (e) {
          noteError(t("app.error.createSession"), e);
          return;
        }
      }
      const tab: WorkbenchTab = { kind: "app", appId: app.id, title: app.name };
      const id = tabId(tab);
      const put = (st: WorkbenchState): WorkbenchState => ({
        ...st,
        tabs: st.tabs.some((x) => tabId(x) === id)
          ? st.tabs.map((x) => (tabId(x) === id ? tab : x))
          : [...st.tabs, tab],
        active: id,
        open: true,
      });
      // 工作台按会话整存整取（见切会话的 effect）：目标不是当前会话时，
      // 先把标签写进它存着的那份，切过去时一起换上。
      if (sid === active) setWb(put);
      else workbenchBySession.current.set(sid, put(workbenchBySession.current.get(sid) ?? EMPTY_WORKBENCH));
      // 记下这个对话在改它：再回来（包括重启后）工作台里补回它的标签，「+」里排最前。
      bindApp(sid, app.id);
      setActive(sid);
      touchSession(sid);
      setPage("chat");
      const chip = encodeAppForComposer({ dir: app.dir, name: app.name, ...(text ? { text } : {}) });
      // 等会话挂上之后再预填：新会话挂载那一刻就带着 insertText 的话，开发
      // 模式（StrictMode 挂两次）会插两遍；晚一拍是"已挂好的输入框收到一段
      // 新文本"，和终端引用同一条路径。
      window.setTimeout(() => setSchedSnippet(chip), 50);
    },
    [active, noteError, setActive, setPage, setSchedSnippet, setSessions, setWb, t, touchSession, workbenchBySession],
  );

  // 对话里就地跑着的应用出错了，点了「让 Riot 修」：应用块和报错填进当前对话的
  // 输入框（不发送）。
  useEffect(
    () => subscribeAppFix((app, text) => setSchedSnippet(encodeAppForComposer({ ...app, text }))),
    [setSchedSnippet],
  );

  /** 在当前对话旁边打开一个应用（工作台「+」菜单、空状态里选的）。 */
  const openAppTab = useCallback(
    (app: AppInfo) => openTab({ kind: "app", appId: app.id, title: app.name }),
    [openTab],
  );

  /**
   * 打开一个在改应用的对话时，工作台里没有这个应用的标签就补上。
   *
   * 只补标签，不打开抽屉：切个会话抽屉就自己弹出来、把对话挤窄，用户没要。
   * 抽屉开着的话标签就在那里；关着的话等用户自己打开时它已经在了（工作台
   * 本来没有选中的标签才选中它，不抢用户正在看的那个）。
   *
   * 只在"换到这个对话"那一下做一次：同一次打开里用户自己关掉了这个标签，
   * 不追着再补。应用列表是异步拉的 —— 还没到就先不算处理过，等它到了再补。
   */
  const appRestoredFor = useRef<string | null>(null);
  useEffect(() => {
    const sid = activeSession?.id ?? null;
    if (!sid || appRestoredFor.current === sid) return;
    const appId = boundApp(sid);
    if (!appId) {
      appRestoredFor.current = sid;
      return;
    }
    const app = apps.find((a) => a.id === appId);
    if (!app) {
      if (apps.length) appRestoredFor.current = sid; // 列表到了还没有：应用已删
      return;
    }
    appRestoredFor.current = sid;
    const tab: WorkbenchTab = { kind: "app", appId: app.id, title: app.name };
    setWb((prev) =>
      prev.tabs.some((x) => tabId(x) === tabId(tab))
        ? prev
        : { ...prev, tabs: [...prev.tabs, tab], active: prev.active ?? tabId(tab) },
    );
  }, [activeSession?.id, apps, setWb]);

  // 对话里 `@` 了一个应用：和从应用页「修改」进来一样 —— 记下这个对话在用
  // 它，工作台挂上它的预览。发消息的不一定是当前会话（排队、切走得快），
  // 不是的话写进它存着的那份工作台，切过去时一起换上。
  const appsRef = useRef(apps);
  appsRef.current = apps;
  useEffect(
    () =>
      subscribeAppMention((sid, dir) => {
        const app = appsRef.current.find((a) => sameAppDir(a.dir, dir));
        if (!app) {
          reloadApps();
          return;
        }
        bindApp(sid, app.id);
        const tab: WorkbenchTab = { kind: "app", appId: app.id, title: app.name };
        const id = tabId(tab);
        const put = (st: WorkbenchState): WorkbenchState =>
          st.tabs.some((x) => tabId(x) === id)
            ? { ...st, active: id, open: true }
            : { ...st, tabs: [...st.tabs, tab], active: id, open: true };
        if (sid === prevSessionId.current) setWb(put);
        else workbenchBySession.current.set(sid, put(workbenchBySession.current.get(sid) ?? EMPTY_WORKBENCH));
      }),
    [prevSessionId, reloadApps, setWb, workbenchBySession],
  );

  /** 工作台「+」菜单 / 空状态里列的应用：这个对话在改的那个排最前，其余按最近修改，最多几个。 */
  const appChoices = useMemo(() => {
    const bound = activeSession ? boundApp(activeSession.id) : null;
    const first = apps.filter((a) => a.id === bound);
    const rest = apps.filter((a) => a.id !== bound);
    return [...first, ...rest].slice(0, 6).map((a) => ({ app: a, editing: a.id === bound }));
  }, [apps, activeSession]);
  /** 「全部应用…」弹窗：挑一个挂到当前对话旁边。 */
  const [appPick, setAppPick] = useState(false);
  const openAppsPage = useCallback(() => {
    reloadApps();
    setSelectedApp(null);
    setAppView(null);
    setPage("apps");
  }, [reloadApps, setAppView, setPage, setSelectedApp]);

  /**
   * 新建一个空应用，直接去选好的对话里把它做出来。用户先选了位置才建 ——
   * 在「在哪里」那一步取消，盘上不会留下一个空壳。
   */
  const createApp = useCallback(
    async (target: AppEditTarget) => {
      try {
        const app = await appCreate({
          name: t("apps.untitled"),
          description: "",
          source: `<div style="padding:32px;color:var(--text-dim);font-size:14px">${t("apps.templateBody")}</div>`,
          domains: [],
          origin: "new",
        });
        reloadApps();
        await editApp(app, target);
      } catch (e) {
        noteError(t("host.apps.failed"), e);
      }
    },
    [editApp, noteError, reloadApps, t],
  );

  const deleteApp = useCallback(
    (app: AppInfo) => {
      setConfirm({
        title: t("apps.deleteTitle", { name: app.name }),
        body: t("apps.deleteBody"),
        confirmLabel: t("apps.delete"),
        action: () =>
          void appDelete(app.id)
            .then(() => {
              setSelectedApp(null);
              reloadApps();
            })
            .catch((e: unknown) => noteError(t("host.apps.failed"), e)),
      });
    },
    [noteError, reloadApps, setConfirm, setSelectedApp, t],
  );

  // 对话里的组件「存为应用」之后点「打开」、待确认的应用点「查看并确认」：
  // 跳到应用页运行它（待确认的在那里先过确认页）。带了 `view` 的是要看详情的
  // 某一页（对话旁边的应用点了「查看日志」「查看权限」）。
  const appViewSeq = useRef(0);
  useEffect(
    () =>
      subscribeOpenApp((id, view) => {
        reloadApps();
        setSelectedApp(id);
        setAppView(view ? { id, view, seq: ++appViewSeq.current } : null);
        setPage("apps");
      }),
    [reloadApps, setAppView, setPage, setSelectedApp],
  );

  // 用户点了某个应用在菜单栏上的那一项：打开它（和别处「去应用页」同一条路）。
  useEffect(() => onAppOpenRequest(({ id }) => emitOpenApp(id)), []);

  return {
    editApp,
    openAppTab,
    appChoices,
    appPick,
    setAppPick,
    openAppsPage,
    createApp,
    deleteApp,
  };
}
