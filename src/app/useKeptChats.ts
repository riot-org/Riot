import { useLayoutEffect, useMemo, useState } from "react";

import type { SessionInfo } from "../bridge";

/** 同时保活的会话树上限。切走不卸 DOM，切回才不是白屏。 */
const KEEP_CHATS = 4;

/**
 * 保活的会话（挂着 DOM 的 Chat）：当前会话加上最近看过的几个（LRU）。这些
 * Chat 卸不掉，切回去是显示/隐藏。
 */
export function useKeptChats(active: string | null, sessions: SessionInfo[]) {
  const [kept, setKept] = useState<string[]>([]);
  useLayoutEffect(() => {
    if (!active) return;
    setKept((prev) => {
      const alive = new Set(sessions.map((s) => s.id));
      const next = [...prev.filter((id) => id !== active && alive.has(id)), active];
      const clipped = next.length > KEEP_CHATS ? next.slice(next.length - KEEP_CHATS) : next;
      if (clipped.length === prev.length && clipped.every((id, i) => id === prev[i])) return prev;
      return clipped;
    });
  }, [active, sessions]);

  const mountedSessions = useMemo(() => {
    const alive = new Set(sessions.map((s) => s.id));
    const ids = kept.filter((id) => alive.has(id));
    if (active && !ids.includes(active)) ids.push(active);
    return ids
      .map((id) => sessions.find((s) => s.id === id))
      .filter((s): s is SessionInfo => !!s);
  }, [kept, sessions, active]);
  return { mountedSessions, setKept };
}
