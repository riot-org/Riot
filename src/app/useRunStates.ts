import { useCallback, useState } from "react";

import type { BackgroundTaskView } from "../bridge";
import type { QueuedItem } from "../hooks/session/types";

/**
 * 一个会话"除了眼前这条回答，还有什么在进行"：后台任务、排队的插话，
 * 加上操作它们的两个入口。真相在 Chat 的 useSession 里，Chat 上报到这里，
 * 「环境」栏的「运行中」区从这里画（和计划面板同一个做法，见 usePlans）。
 */
export interface RunState {
  tasks: BackgroundTaskView[];
  queued: QueuedItem[];
  cancelTask: (agentId: string) => void;
  queueDelete: (id: string) => void;
}

export function useRunStates() {
  const [runs, setRuns] = useState<Record<string, RunState>>({});
  /** `next` 为 null：那个会话的 Chat 卸载了（会话删了、被换出），记录清掉。 */
  const onRunChange = useCallback((sessionId: string, next: RunState | null) => {
    setRuns((prev) => {
      const cur = prev[sessionId];
      if (!next) {
        if (!cur) return prev;
        const rest = { ...prev };
        delete rest[sessionId];
        return rest;
      }
      // 按引用比：useSession 只在任务表、队列真变了时才换数组，两个入口是
      // useCallback 的稳定引用。没变就不动 App —— 它重渲染一次代价不小。
      if (
        cur &&
        cur.tasks === next.tasks &&
        cur.queued === next.queued &&
        cur.cancelTask === next.cancelTask &&
        cur.queueDelete === next.queueDelete
      ) {
        return prev;
      }
      return { ...prev, [sessionId]: next };
    });
  }, []);
  return { runs, onRunChange };
}
