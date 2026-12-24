import type { Dispatch, MutableRefObject, SetStateAction } from "react";

import {
  addProject,
  type ConfigStatus,
  createSession,
  deleteSession,
  getConfig,
  listSessions,
  type PermissionMode,
  projectRootOf,
  removeProject,
  renameSession,
  revealInFinder,
  type SessionInfo,
  worktreeStatus,
} from "../bridge";
import type { MenuState } from "../components/chrome";
import { forgetComposerSession } from "../components/Composer";
import type { ConfirmRequest } from "../components/ConfirmDialog";
import { closeSessionTerminals } from "../components/TerminalPanel";
import { transcriptView } from "../components/Transcript";
import type { WorkbenchState } from "../components/Workbench";
import { forgetSession } from "../hooks/useSession";
import { useT } from "../i18n";
import { inheritEffort } from "../lib/inheritEffort";
import type { PlanState } from "../lib/plan";
import { revealInFileManagerLabel } from "../lib/platform";
import { isMissingProjectError } from "../lib/sessionList";
import { basename } from "../pathDisplay";

/**
 * 会话 / 项目操作：删会话（含 worktree 的去留）、改名、移除项目、给失效项目
 * 换目录，以及会话、项目、worktree 的右键菜单。
 *
 * 都是每次渲染现建的普通函数（菜单存进 state 之后一直挂在屏幕上，执行时读
 * 最新列表靠的是 `sessionsRef` 和函数式更新，见各处注释）。
 */
export function useSessionActions({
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
}: {
  sessions: SessionInfo[];
  active: string | null;
  sessionsRef: MutableRefObject<SessionInfo[]>;
  setSessions: Dispatch<SetStateAction<SessionInfo[]>>;
  applySessions: (next: SessionInfo[]) => void;
  setActive: Dispatch<SetStateAction<string | null>>;
  setPage: Dispatch<SetStateAction<"chat" | "schedules" | "apps">>;
  setConfig: Dispatch<SetStateAction<ConfigStatus | null>>;
  setBootError: Dispatch<SetStateAction<string | null>>;
  setRenaming: Dispatch<SetStateAction<string | null>>;
  setMissing: Dispatch<SetStateAction<Set<string>>>;
  goneRoot: string | null;
  setGoneRoot: Dispatch<SetStateAction<string | null>>;
  setKept: Dispatch<SetStateAction<string[]>>;
  setExecModes: Dispatch<SetStateAction<Record<string, PermissionMode>>>;
  setPlans: Dispatch<SetStateAction<Record<string, PlanState>>>;
  workbenchBySession: MutableRefObject<Map<string, WorkbenchState>>;
  setShowTerm: Dispatch<SetStateAction<boolean>>;
  setSidebarOpen: (open: boolean) => void;
  setMenu: Dispatch<SetStateAction<MenuState | null>>;
  setConfirm: Dispatch<SetStateAction<ConfirmRequest | null>>;
  refreshOrphans: () => void;
  pickDir: () => Promise<string | null>;
  touchSession: (id: string) => void;
  newSession: (root: string) => Promise<void>;
  noteError: (title: string, e: unknown) => void;
}) {
  const { t, tn } = useT();
  /**
   * 会话没了，它在前端留下的一切跟着走：内存里的对话、滚动位置、
   * 输入框草稿与待发图、终端组、预览标签组。
   *
   * 收在一个函数里而不是在每个删除路径上各写一遍 —— 这些缓存都挂在
   * 模块级 Map 上，漏掉一处不会有任何报错，只是那份数据（含 base64
   * 图片）再也没人回收。删除会话有三条路径，以前每条都得记住三行。
   */
  const dropSessionWorkbench = (id: string) => {
    forgetSession(id);
    transcriptView.delete(id);
    forgetComposerSession(id);
    closeSessionTerminals(id);
    workbenchBySession.current.delete(id);
    setExecModes((prev) => {
      if (!(id in prev)) return prev;
      const { [id]: _gone, ...rest } = prev;
      return rest;
    });
    setPlans((prev) => {
      if (!(id in prev)) return prev;
      const { [id]: _gone, ...rest } = prev;
      return rest;
    });
  };

  /** `discardWorktree`：worktree 会话的去留（见 deleteSession）。 */
  const doDeleteSession = async (id: string, discardWorktree?: boolean) => {
    const hadWorktree = !!sessionsRef.current.find((s) => s.id === id)?.forkedFrom?.worktree;
    await deleteSession(id, discardWorktree);
    // 留下来的 worktree 从此没有会话认领，去孤儿列表里排队。
    if (hadWorktree) refreshOrphans();
    dropSessionWorkbench(id);
    setKept((prev) => prev.filter((x) => x !== id));
    // `[约束]` 必须函数式更新。菜单是存进 `menu` state 之后一直挂在屏幕上
    // 的，从弹出到点「删除」之间，5 秒轮询和定时任务都可能换上一份新列表 ——
    // 拿建菜单那次渲染的快照去覆盖，等于把这期间新建的会话（比如后台
    // 定时任务刚开的那个）整条抹掉，侧栏凭空少一项。
    setSessions((prev) => prev.filter((s) => s.id !== id));
    // 切哪个会话也要读最新的列表，同样的理由。优先同项目最近的，
    // 没有就全局最近，再没有就回欢迎页。
    const live = sessionsRef.current;
    const victim = live.find((s) => s.id === id);
    const rest = live.filter((s) => s.id !== id);
    const sibling = victim
      ? [...rest].reverse().find((s) => projectRootOf(s) === projectRootOf(victim))
      : undefined;
    const fallback = (sibling ?? rest[rest.length - 1])?.id ?? null;
    // 删的不是正看着的那个就别动焦点 —— `active` 同样可能在菜单挂着的
    // 期间被用户换过。
    setActive((cur) => (cur === id ? fallback : cur));
  };

  const doRename = async (id: string, title: string) => {
    setRenaming(null);
    try {
      await renameSession(id, title);
      // 空标题会回退到"第一条消息"，那个值只有宿主知道 —— 重新拉列表
      // 而不是本地猜
      applySessions(await listSessions());
    } catch (e) {
      setBootError(String(e));
    }
  };

  const doRemoveProject = async (root: string) => {
    const closed = await removeProject(root);
    // 留着改动的 worktree 会变成孤儿。
    if (sessionsRef.current.some((s) => s.forkedFrom?.worktree && projectRootOf(s) === root)) {
      refreshOrphans();
    }
    const dead = (s: SessionInfo) => projectRootOf(s) === root || closed.includes(s.id);
    // 读最新那份列表，不是建菜单那次渲染的快照（理由见 doDeleteSession）。
    // 中间隔着 await，所以是个函数：用一次算一次。
    const deadIds = () =>
      new Set([...closed, ...sessionsRef.current.filter(dead).map((s) => s.id)]);
    const gone = deadIds();
    for (const id of gone) {
      dropSessionWorkbench(id);
    }
    setKept((prev) => prev.filter((id) => !gone.has(id)));
    setConfig(await getConfig());
    setSessions((prev) => prev.filter((s) => !dead(s)));
    setMissing((prev) => {
      if (!prev.has(root)) return prev;
      const n = new Set(prev);
      n.delete(root);
      return n;
    });
    if (goneRoot === root) setGoneRoot(null);
    // 上面那次 await 之后列表可能又变了，这里重新读一次。
    const rest = sessionsRef.current.filter((s) => !dead(s));
    const fallback = rest[rest.length - 1]?.id ?? null;
    const removed = deadIds();
    setActive((cur) => (cur !== null && removed.has(cur) ? fallback : cur));
  };

  /**
   * 失效项目换一个还在的目录。先打开新的，再把旧的从列表拿掉 ——
   * 反过来的话，选目录失败会先丢掉旧会话。
   */
  const relocateGone = async (oldRoot: string) => {
    const dir = await pickDir();
    if (!dir) return;
    try {
      const root = await addProject(dir);
      const prevSession = sessionsRef.current.find((s) => s.id === active);
      const info = await inheritEffort(await createSession(root), prevSession);
      const closed = root === oldRoot ? [] : await removeProject(oldRoot);
      const dropped = new Set(closed);
      for (const id of dropped) {
        dropSessionWorkbench(id);
      }
      setKept((prev) => prev.filter((id) => !dropped.has(id)));
      setConfig(await getConfig());
      setSessions((prev) => [
        ...prev.filter((s) => projectRootOf(s) !== oldRoot && !dropped.has(s.id)),
        info,
      ]);
      setActive(info.id);
      touchSession(info.id);
      setMissing((prev) => {
        const n = new Set(prev);
        n.delete(root);
        n.delete(oldRoot);
        return n;
      });
    } catch (e) {
      if (isMissingProjectError(e)) {
        setMissing((prev) => new Set(prev).add(dir));
        setGoneRoot(dir);
        return;
      }
      noteError(t("app.error.openDir"), e);
    }
  };

  /** worktree 会话的三个入口。顶栏的分支标签和会话菜单共用。 */
  const worktreeEntries = (s: SessionInfo): MenuState["entries"] => {
    const w = s.forkedFrom?.worktree;
    if (!w) return [];
    return [
      { label: revealInFileManagerLabel(), action: () => void revealInFinder(w.path) },
      {
        label: t("app.worktree.openTerminal"),
        action: () => {
          // 终端跟着前台会话开在它的目录里。
          setActive(s.id);
          setPage("chat");
          setShowTerm(true);
        },
      },
      { label: t("app.worktree.copyPath"), action: () => void navigator.clipboard.writeText(w.path) },
    ];
  };

  const worktreeMenu = (e: React.MouseEvent, s: SessionInfo) => {
    e.preventDefault();
    e.stopPropagation();
    const r = e.currentTarget.getBoundingClientRect();
    setMenu({ x: r.left, y: r.bottom + 4, entries: worktreeEntries(s) });
  };

  /**
   * 删会话。worktree 会话先看 worktree：干净的（没改动、提交都合进别的分支了）
   * 跟着删；不干净的问一句留不留，默认留 —— 留下的会进「没有会话的 worktree」。
   */
  const confirmDeleteSession = async (s: SessionInfo) => {
    const title = t("app.sessionMenu.deleteTitle");
    const body = t("app.sessionMenu.deleteBody", { title: s.title ?? t("app.newSession") });
    const run = (discard?: boolean) =>
      void doDeleteSession(s.id, discard).catch((err: unknown) => setBootError(String(err)));
    const st = s.forkedFrom?.worktree ? await worktreeStatus(s.id).catch(() => null) : null;
    if (!st?.exists) {
      setConfirm({ title, body, confirmLabel: t("common.delete"), action: () => run() });
      return;
    }
    const lines = (extra: (string | null)[]) =>
      [body, ...extra].flatMap((line, i) =>
        line ? [<span key={i} className="confirm-line">{line}</span>] : [],
      );
    if (st.dirty === 0 && st.unmerged === 0) {
      setConfirm({
        title,
        body: lines([t("app.sessionMenu.worktreeClean", { branch: st.branch })]),
        confirmLabel: t("common.delete"),
        action: () => run(true),
      });
      return;
    }
    setConfirm({
      title,
      body: lines([
        st.dirty > 0 ? tn("app.sessionMenu.worktreeDirty", st.dirty) : null,
        st.unmerged > 0 ? tn("app.sessionMenu.worktreeUnmerged", st.unmerged, { branch: st.branch }) : null,
      ]),
      confirmLabel: t("common.delete"),
      choices: [
        {
          id: "keep",
          label: t("app.sessionMenu.keepWorktree"),
          hint: t("app.sessionMenu.keepWorktreeHint", { path: st.path }),
        },
        {
          id: "discard",
          label: t("app.sessionMenu.discardWorktree"),
          hint: t("app.sessionMenu.discardWorktreeHint", { branch: st.branch }),
        },
      ],
      choice: "keep",
      action: (choice) => run(choice === "discard"),
    });
  };

  /**
   * `lead`：排在最前面的几项，手机顶栏放不下的分支和权限从这里进。
   * `at`：菜单左上角，默认跟着指针。
   */
  const sessionMenu = (
    e: React.MouseEvent,
    s: SessionInfo,
    { lead = [], at }: { lead?: MenuState["entries"]; at?: { x: number; y: number } } = {},
  ) => {
    e.preventDefault();
    e.stopPropagation();
    setMenu({
      x: at?.x ?? e.clientX,
      y: at?.y ?? e.clientY,
      anchor: `session:${s.id}`,
      entries: [
        ...lead,
        {
          label: t("app.sessionMenu.rename"),
          action: () => {
            // 改名的输入框在侧栏里。从顶栏标题进来的时候侧栏可能是
            // 收起的 —— 不展开的话点了像没反应。
            setSidebarOpen(true);
            setRenaming(s.id);
          },
        },
        ...worktreeEntries(s),
        {
          label: t("app.sessionMenu.delete"),
          danger: true,
          action: () => void confirmDeleteSession(s),
        },
      ],
    });
  };

  const projectMenu = (e: React.MouseEvent, root: string) => {
    e.preventDefault();
    e.stopPropagation();
    const name = basename(root) || root;
    const count = sessions.filter((s) => projectRootOf(s) === root).length;
    setMenu({
      x: e.clientX,
      y: e.clientY,
      anchor: `project:${root}`,
      entries: [
        { label: t("app.newSession"), action: () => void newSession(root) },
        { label: revealInFileManagerLabel(), action: () => void revealInFinder(root) },
        {
          label: t("app.projectMenu.copyPath"),
          action: () => void navigator.clipboard.writeText(root),
        },
        {
          label: t("app.project.removeFromList"),
          danger: true,
          action: () =>
            setConfirm({
              title: t("app.projectMenu.removeTitle", { name }),
              body:
                count > 0
                  ? tn("app.projectMenu.removeBodyCount", count)
                  : t("app.projectMenu.removeBody"),
              confirmLabel: t("common.remove"),
              action: () => void doRemoveProject(root).catch((err: unknown) => setBootError(String(err))),
            }),
        },
      ],
    });
  };

  return {
    doRename,
    doRemoveProject,
    relocateGone,
    worktreeMenu,
    sessionMenu,
    projectMenu,
  };
}
