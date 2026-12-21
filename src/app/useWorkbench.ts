import {
  type Dispatch,
  type MutableRefObject,
  type SetStateAction,
  useCallback,
  useEffect,
  useRef,
  useState,
} from "react";

import type { ConfirmRequest } from "../components/ConfirmDialog";
import { openInEditor } from "../components/FilePreview";
import { EMPTY_WORKBENCH, tabId, type WorkbenchState, type WorkbenchTab } from "../components/Workbench";
import { useT } from "../i18n";
import { hasUnsaved } from "../lib/unsavedEdits";
import { basename } from "../pathDisplay";

/**
 * 右侧工作台的标签组和对它的操作：开 / 关标签、收起 / 展开抽屉、文件树开关。
 * 标签共存不互斥（Codex 同款），浏览器 / Git 改动 / 每个预览文件各占一个。
 *
 * 每个会话一份，切会话时整存整取（见 [`useWorkbenchSessionSwitch`]）。
 */
export function useWorkbench(setConfirm: Dispatch<SetStateAction<ConfirmRequest | null>>) {
  const { t } = useT();
  /** 右侧工作台：标签组 + 激活项 + 抽屉开合。标签共存不互斥（Codex
   *  同款），浏览器 / Git 改动 / 每个预览文件各占一个，点着切换。 */
  const [wb, setWb] = useState<WorkbenchState>(EMPTY_WORKBENCH);
  /** 每个会话自己的工作台（工具窗跟会话走：浏览器内容、预览标签本来
   *  就是会话的）。切会话整存整取；会话删除时由 dropSessionWorkbench
   *  清掉。 */
  const workbenchBySession = useRef(new Map<string, WorkbenchState>());
  /** 最近真正看过的预览文件。激活标签不是预览时，保活着的预览面板仍
   *  需要一个"当前文件"定住各 body 的 display —— 用它，免得隐藏的
   *  面板里乱切一通（渲染器会白做适配）。 */
  const lastPreview = useRef<string | null>(null);

  /** 打开（或激活）一个标签，抽屉随之展开。用户点标签、快捷键、"+"菜单，
   *  以及模型用起浏览器/预览工具，都走这一条。 */
  const openTab = useCallback((tab: WorkbenchTab) => {
    setWb((prev) => {
      const id = tabId(tab);
      if (prev.tabs.some((t) => tabId(t) === id)) {
        return { ...prev, active: id, open: true };
      }
      // 正看着"文件"标签（树 + 占位）时开出第一个预览：预览原位接管这个
      // 标签，而不是在它旁边再开一个。否则那枚"文件"永远空着 —— 用户是
      // 从树里点过来的，树钉在预览旁边继续用，占位页没有存在的必要了。
      // 想要回到"只有树"的形态，⌘⇧E / "+"菜单随时能再开一枚。
      if (
        tab.kind === "preview" &&
        prev.active === "files" &&
        prev.tabs.some((t) => t.kind === "files")
      ) {
        return {
          ...prev,
          tabs: prev.tabs.map((t) => (t.kind === "files" ? tab : t)),
          active: id,
          open: true,
          tree: true,
        };
      }
      return { ...prev, tabs: [...prev.tabs, tab], active: id, open: true };
    });
  }, []);

  /** 关一个标签。关的是激活的就让右邻顶上（没有则左邻，浏览器同款）；
   *  关掉最后一个连抽屉一起收 —— 空状态是"添加面板"的菜单，而刚关完最后
   *  一个标签的人是想腾地方，不是想再加一个，把半个屏幕留给一张没人要的
   *  菜单还得再点一次关。想要那张菜单，顶栏开关展开就有。 */
  const closeTab = useCallback(
    (id: string) => {
      const idx = wb.tabs.findIndex((t) => tabId(t) === id);
      if (idx < 0) return;
      const doClose = () => {
        const tabs = wb.tabs.filter((t) => tabId(t) !== id);
        let active = wb.active;
        if (active === id) {
          const neighbor = tabs[Math.min(idx, tabs.length - 1)];
          active = neighbor ? tabId(neighbor) : null;
        }
        setWb({ ...wb, tabs, active, open: tabs.length > 0 && wb.open });
      };
      // 预览编辑器里改了没存：关标签就是丢掉这些修改，先问一句。
      const tab = wb.tabs[idx];
      if (tab?.kind === "preview" && hasUnsaved(tab.path)) {
        setConfirm({
          title: t("app.workbench.unsavedTitle", { name: basename(tab.path) }),
          body: t("app.workbench.unsavedBody"),
          confirmLabel: t("app.workbench.closeDiscard"),
          action: doClose,
        });
        return;
      }
      doClose();
    },
    [setConfirm, wb, t],
  );

  /** 一次关掉几个标签（右键菜单的「关闭其他」「关闭右侧」）。`keep` 是
   *  右键的那个标签：关完它当激活项。里面有没存的文件就先问一次，确认后
   *  一起丢掉。 */
  const closeTabs = useCallback(
    (ids: string[], keep: string) => {
      const drop = new Set(ids);
      const closing = wb.tabs.filter((t) => drop.has(tabId(t)));
      if (closing.length === 0) return;
      const doClose = () => {
        const tabs = wb.tabs.filter((t) => !drop.has(tabId(t)));
        const active = tabs.some((t) => tabId(t) === keep) ? keep : (tabs[0] ? tabId(tabs[0]) : null);
        setWb({ ...wb, tabs, active, open: tabs.length > 0 && wb.open });
      };
      const dirty = closing.filter((t) => t.kind === "preview" && hasUnsaved(t.path));
      if (dirty.length > 0) {
        setConfirm({
          title:
            dirty.length === 1 && dirty[0]?.kind === "preview"
              ? t("app.workbench.unsavedTitle", { name: basename(dirty[0].path) })
              : t("app.workbench.unsavedManyTitle", { count: dirty.length }),
          body: t("app.workbench.unsavedBody"),
          confirmLabel: t("app.workbench.closeDiscard"),
          action: doClose,
        });
        return;
      }
      doClose();
    },
    [setConfirm, wb, t],
  );

  /** 收起抽屉（标签保留，激活项记着，再展开回到原处）。 */
  const collapseDrawer = useCallback(() => {
    setWb((prev) => ({ ...prev, open: false }));
  }, []);

  /** 展开抽屉。标签组原样回来；一个标签都没有就是空状态（添加面板的菜单）。 */
  const openDrawer = useCallback(() => {
    setWb((prev) => ({ ...prev, open: true }));
  }, []);

  /** 预览头部的树开关。 */
  const toggleTree = useCallback(() => {
    setWb((prev) => ({ ...prev, tree: !prev.tree }));
  }, []);

  /** 树里点了一个文件。开成预览标签之余把树钉住 —— 用户正是从树里
   *  点过来的，文件一开树就没了等于把他刚用的东西收走。图片也开成标签
   *  在编辑区里看（不弹大图）；预览不了的走访达，不碰树。 */
  const openFromTree = useCallback((abs: string, line?: number) => {
    if (openInEditor(abs, line) === "preview") {
      setWb((prev) => (prev.tree ? prev : { ...prev, tree: true }));
    }
  }, []);

  /** 子 agent 面板拉到真名后改标签上的字（打开时可能只知道 id）。 */
  const retitleSubagent = useCallback((agentId: string, title: string) => {
    setWb((prev) => {
      let changed = false;
      const tabs = prev.tabs.map((t) => {
        if (t.kind !== "subagent" || t.agentId !== agentId || t.title === title) return t;
        changed = true;
        return { ...t, title };
      });
      return changed ? { ...prev, tabs } : prev;
    });
  }, []);

  return {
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
  };
}

// 切会话：工作台整组随会话切换（每个会话一份）。把当前组存回 Map、
// 换上目标会话的组；目标会话没存过就是全收起 —— 新会话不该继承上
// 一个会话临走前开着的面板。
//
// `[约束]` 在 App 里的调用位置要排在"记住最近看过的预览"和"预览面板显示过"
// 那两个 effect **之后**：切会话那一拍它们读到的还是旧会话，这里随后把
// lastPreview / previewWarm 清掉。反过来的话清完又被旧会话的值写回去，新
// 会话的预览面板会在 display:none 里首挂（渲染器做不了首屏适配）。
//
// 返回上一次（即当前）挂着工作台的会话 id，`@` 应用时判断写进哪一份用。
export function useWorkbenchSessionSwitch(
  activeId: string | null,
  wb: WorkbenchState,
  setWb: Dispatch<SetStateAction<WorkbenchState>>,
  workbenchBySession: MutableRefObject<Map<string, WorkbenchState>>,
  lastPreview: MutableRefObject<string | null>,
  setPreviewWarm: Dispatch<SetStateAction<boolean>>,
): MutableRefObject<string | null> {
  const prevSessionId = useRef<string | null>(null);
  useEffect(() => {
    const prev = prevSessionId.current;
    const next = activeId;
    if (prev === next) return;
    if (prev) workbenchBySession.current.set(prev, wb);
    prevSessionId.current = next;
    setWb((next ? workbenchBySession.current.get(next) : undefined) ?? EMPTY_WORKBENCH);
    lastPreview.current = null;
    setPreviewWarm(false);
    // wb 是被保存的对象而不是触发条件 —— 只在会话切换那一刻读它当时的值。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeId]);
  return prevSessionId;
}
