import { useEffect, useMemo, useState } from "react";

import { probeDirs, projectRootOf, type SessionInfo } from "../bridge";
import { sameSet } from "../lib/sessionList";

/** 探测过、确认不存在的项目根。用来在侧栏和欢迎页标「已失效」。 */
export function useMissingRoots(projectList: readonly string[] | undefined, sessions: SessionInfo[]) {
  const [missing, setMissing] = useState<Set<string>>(() => new Set());
  /**
   * 要探测的目录。会话在这里只贡献一个 `root`，其余字段与探测无关 ——
   * 挂在整个 `sessions` 上的话，忙碌时每 5 秒一次的 busy 翻转都会让下面
   * 那个 effect 整个重跑：一次 probeDirs，外加解绑重绑两个窗口事件。
   *
   * 先算成一个字符串键、再从键还原数组：内容一样时数组的引用就不动。
   * 分隔符用 NUL —— 路径里不可能有它。
   */
  const rootsKey = useMemo(
    () =>
      [
        ...new Set([
          ...(projectList ?? []),
          ...sessions.map((s) => s.root),
          ...sessions.map(projectRootOf),
        ]),
      ].join("\u0000"),
    [projectList, sessions],
  );
  const probeRoots = useMemo(() => (rootsKey ? rootsKey.split("\u0000") : []), [rootsKey]);

  // 项目列表不会因为用户在访达里删了文件夹而自己更新。启动和窗口
  // 回到前台时探一次，侧栏才能把失效项标出来，而不必等点「新会话」才知道。
  useEffect(() => {
    if (probeRoots.length === 0) {
      setMissing((prev) => (prev.size === 0 ? prev : new Set()));
      return;
    }
    const scan = () => {
      probeDirs(probeRoots)
        .then((gone) => {
          // 结果几乎永远不变（目录被删是罕见事件）。每次都换一个新 Set
          // 的话，光是切回窗口就会让整棵树重渲染一遍。
          const next = new Set(gone);
          setMissing((prev) => (sameSet(prev, next) ? prev : next));
        })
        .catch(() => {});
    };
    scan();
    const onVisible = () => {
      if (document.visibilityState === "visible") scan();
    };
    document.addEventListener("visibilitychange", onVisible);
    window.addEventListener("focus", scan);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("focus", scan);
    };
  }, [probeRoots]);
  return { missing, setMissing };
}
