import { useEffect, useState } from "react";

import { subscribeDiskChanged } from "../lib/diskChanged";

/** "盘上的文件可能变了"连着来时，最多这么久推一次 changesRev。 */
const DISK_BUMP_MS = 1000;

/**
 * 改动面板 / 预览抽屉的重读计数：递增一次，它们就重新读盘。编辑落盘、轮次
 * 结束、回退时由调用方推；补丁应用、终端命令跑完、切回窗口时这里自己推。
 */
export function useDiskRev() {
  const [changesRev, setChangesRev] = useState(0);
  // 别处报"盘上的文件可能变了"（补丁应用、终端命令跑完、切回窗口），
  // 也推一次 changesRev。见 lib/diskChanged.ts。
  //
  // 切回窗口只认真的离开过：焦点进了页面里的 iframe（回答里的组件）
  // 也会让 window 失焦，再点回来不算。连着来的按 DISK_BUMP_MS 并成一次 ——
  // 推一次就是一次 App 重渲染加几次读盘。
  useEffect(() => {
    let last = 0;
    let timer = 0;
    const bump = () => {
      const wait = last + DISK_BUMP_MS - Date.now();
      if (wait > 0) {
        if (!timer) timer = window.setTimeout(() => ((timer = 0), bump()), wait);
        return;
      }
      last = Date.now();
      setChangesRev((n) => n + 1);
    };
    let away = false;
    const onBlur = () => {
      // 失焦那一刻 activeElement 还没换好，下一拍再看焦点去了哪。
      window.setTimeout(() => {
        away = !(document.activeElement instanceof HTMLIFrameElement);
      }, 0);
    };
    const onFocus = () => {
      if (away) bump();
      away = false;
    };
    const onVisible = () => {
      if (document.visibilityState === "visible") bump();
    };
    const off = subscribeDiskChanged(bump);
    window.addEventListener("blur", onBlur);
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      off();
      window.clearTimeout(timer);
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, []);
  return [changesRev, setChangesRev] as const;
}
