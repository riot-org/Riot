import type { Dispatch, SetStateAction } from "react";

import {
  encodePlainForComposer,
  type MissedRun,
  scheduleAckMissed,
  scheduleDelete,
  type ScheduledTask,
  scheduleRunNow,
  scheduleSetEnabled,
  type SessionInfo,
} from "../bridge";
import type { MenuState } from "../components/chrome";
import type { ConfirmRequest } from "../components/ConfirmDialog";
import { useT } from "../i18n";

/**
 * 定时任务页的操作：任务行的「…」/ 右键菜单、「创建」按钮的菜单、错过的补跑
 * 和忽略，以及把开场白送回对话的输入框。
 */
export function useScheduleActions({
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
}: {
  sessions: SessionInfo[];
  activeSession: SessionInfo | null;
  missedSchedules: MissedRun[];
  setMissedSchedules: Dispatch<SetStateAction<MissedRun[]>>;
  settleMissed: (taskId: string) => void;
  reloadSchedules: () => void;
  setActive: Dispatch<SetStateAction<string | null>>;
  setPage: Dispatch<SetStateAction<"chat" | "schedules" | "apps">>;
  setSchedSnippet: Dispatch<SetStateAction<string | null>>;
  setSelectedSchedule: Dispatch<SetStateAction<string | null>>;
  setSchedCreating: Dispatch<SetStateAction<boolean>>;
  setMenu: Dispatch<SetStateAction<MenuState | null>>;
  setConfirm: Dispatch<SetStateAction<ConfirmRequest | null>>;
  noteError: (title: string, e: unknown) => void;
}) {
  const { t, tn } = useT();
  /** 定时任务行的「…」/ 右键菜单。操作全收在这里，行本身只负责跳转。 */
  const scheduleMenu = (e: React.MouseEvent, task: ScheduledTask) => {
    e.preventDefault();
    e.stopPropagation();
    const missed = missedSchedules.find((m) => m.taskId === task.id);
    const entries: MenuState["entries"] = [];
    if (missed) {
      entries.push({
        label: tn("app.scheduleMenu.rerunMissed", missed.count),
        action: () => {
          settleMissed(task.id);
          void scheduleRunNow(task.id).catch((err: unknown) =>
            noteError(t("app.error.rerun"), err),
          );
        },
      });
      entries.push({ label: t("app.scheduleMenu.ignoreMissed"), action: () => settleMissed(task.id) });
    }
    entries.push({
      label: t("app.scheduleMenu.runNow"),
      action: () =>
        void scheduleRunNow(task.id).catch((err: unknown) => noteError(t("app.error.runNow"), err)),
    });
    // 一次性任务跑完就没有"恢复"可言 —— 时刻已经过了，恢复了也不会再跑。
    const spent = task.repeat.kind === "once" && !task.enabled && !task.nextRunMs;
    if (!spent) {
      entries.push({
        label: task.enabled ? t("app.scheduleMenu.pause") : t("app.scheduleMenu.resume"),
        action: () =>
          void scheduleSetEnabled(task.id, !task.enabled)
            .then(reloadSchedules)
            .catch((err: unknown) =>
              noteError(task.enabled ? t("app.error.pause") : t("app.error.resume"), err),
            ),
      });
    }
    // 和点击行同一个判定：会话还活着才给入口，跳到已删除的会话
    // 只会退回欢迎页，看起来像点坏了。
    if (task.lastSessionId && sessions.some((s) => s.id === task.lastSessionId)) {
      const sid = task.lastSessionId;
      entries.push({
        label: t("app.scheduleMenu.viewLastRun"),
        action: () => {
          setActive(sid);
          setPage("chat");
        },
      });
    }
    entries.push({
      label: t("app.scheduleMenu.delete"),
      danger: true,
      action: () =>
        setConfirm({
          title: t("app.scheduleMenu.deleteTitle", { name: task.name }),
          body: t("app.scheduleMenu.deleteBody"),
          confirmLabel: t("common.delete"),
          action: () =>
            void scheduleDelete(task.id)
              .then(reloadSchedules)
              .catch((err: unknown) => noteError(t("app.error.delete"), err)),
        }),
    });
    setMenu({ x: e.clientX, y: e.clientY, anchor: `schedule:${task.id}`, entries });
  };

  /**
   * 把一段开场白送回输入框（创建的主入口是对话）。任务页会退到后台，
   * 让会话接手 —— 没有活跃会话就什么都不做。
   */
  const scheduleCompose = (snippet: string) => {
    if (!activeSession) return;
    setSchedSnippet(encodePlainForComposer(snippet));
    setPage("chat");
  };

  /** 任务页「创建」按钮的菜单：手动填表，或交给对话里的 agent。
   *  后者需要一个活跃会话把话送进去，没有就不列。 */
  const scheduleCreateMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    const entries: MenuState["entries"] = [
      {
        label: t("app.scheduleCreate.manual"),
        action: () => {
          setSelectedSchedule(null);
          setSchedCreating(true);
        },
      },
    ];
    if (activeSession) {
      entries.push({
        label: t("app.scheduleCreate.byRiot"),
        action: () => scheduleCompose(t("app.scheduleCreate.prompt")),
      });
    }
    setMenu({ x: e.clientX, y: e.clientY, anchor: "schedule:create", entries });
  };

  /** 错过补跑：立即跑一次并把这条错过消掉。 */
  const rerunMissed = (m: MissedRun) => {
    settleMissed(m.taskId);
    void scheduleRunNow(m.taskId).catch((err: unknown) => noteError(t("app.error.rerun"), err));
  };

  /** 错过全部忽略。 */
  const dismissAllMissed = () => {
    setMissedSchedules([]);
    void scheduleAckMissed().catch(() => {});
  };

  return {
    scheduleMenu,
    scheduleCompose,
    scheduleCreateMenu,
    rerunMissed,
    dismissAllMissed,
  };
}
