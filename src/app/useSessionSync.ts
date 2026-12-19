import { useEffect } from "react";

import {
  type ConfigStatus,
  getConfig,
  listSessions,
  type SessionInfo,
  subscribeConfigChanges,
  subscribeSessionsChanges,
} from "../bridge";

/**
 * 会话列表和配置跟宿主对齐：另一端改了就重拉，有会话在跑时轮询忙碌状态。
 */
export function useSessionSync(
  sessions: SessionInfo[],
  applySessions: (next: SessionInfo[]) => void,
  setConfig: (c: ConfigStatus) => void,
) {
  // 会话表：另一端（网页版 / 另一窗口）新建、删除、改名时重拉。
  // 顺带刷新 config —— 项目分组在那里，加项目不开会话也要跟上。
  useEffect(() => {
    const offSessions = subscribeSessionsChanges(() => {
      listSessions()
        .then(applySessions)
        .catch(() => {});
      getConfig()
        .then(setConfig)
        .catch(() => {});
    });
    const offConfig = subscribeConfigChanges(() => {
      getConfig()
        .then(setConfig)
        .catch(() => {});
    });
    return () => {
      offSessions();
      offConfig();
    };
  }, [applySessions, setConfig]);

  // 后台会话的忙碌状态没有事件可订阅（只有挂载中的会话有事件流），
  // 侧栏的"正在跑"指示点只能靠轮询对齐。只在确实有会话在跑时才轮 ——
  // 全员空闲时一次都不发。
  const anyBusy = sessions.some((s) => s.busy);
  useEffect(() => {
    if (!anyBusy) return;
    const t = setInterval(() => {
      listSessions()
        .then(applySessions)
        .catch(() => {});
    }, 5000);
    return () => clearInterval(t);
  }, [anyBusy, applySessions]);
}
