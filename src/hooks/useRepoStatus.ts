import { useEffect, useState } from "react";

import { type RepoStatus, sessionRepoStatus } from "../bridge";

/** 按会话缓存最近一次读到的仓库状态：切回看过的会话立刻出结果，不再先闪一帧「读取中…」。 */
const repoCache = new Map<string, RepoStatus | null>();

/**
 * 会话所在仓库的分支和状态（顶栏分支标签、「环境」面板）。
 *
 * 什么时候重读：`refreshKey` 变、切会话。调用方传 changesRev（见 useDiskRev）：
 * 轮次结束、编辑落盘、终端命令跑完、窗口重新拿到焦点都会推它 —— 用户在
 * 终端里切了分支、提交了，切回 Riot 就该是新的。
 * 返回 `undefined` = 还没读到；`null` = 不是 git 仓库。
 */
export function useRepoStatus(
  sessionId: string | null,
  refreshKey: string | number,
): RepoStatus | null | undefined {
  const [entry, setEntry] = useState<{
    id: string | null;
    value: RepoStatus | null | undefined;
  }>(() => ({
    id: sessionId,
    value: sessionId ? repoCache.get(sessionId) : undefined,
  }));

  useEffect(() => {
    if (!sessionId) return;
    let alive = true;
    sessionRepoStatus(sessionId).then(
      (s) => {
        repoCache.set(sessionId, s);
        if (alive) setEntry({ id: sessionId, value: s });
      },
      () => {
        // 读不到（git 没装、会话刚删）按"不是仓库"处理：标签不出现，不弹错。
        repoCache.set(sessionId, null);
        if (alive) setEntry({ id: sessionId, value: null });
      },
    );
    return () => {
      alive = false;
    };
  }, [sessionId, refreshKey]);

  if (!sessionId) return undefined;
  return entry.id === sessionId ? entry.value : repoCache.get(sessionId);
}
