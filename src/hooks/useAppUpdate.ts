import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";

import {
  appVersion,
  checkUpdate,
  type UpdateDownloadProgress,
  type UpdateInfo,
  updateDownload,
  updateInstall,
} from "../bridge";
import { IDLE, type InstallState, downloadPercent, updateAction } from "../lib/appUpdate";

const DISMISSED = "riot.update.dismissed";

/**
 * 下载进度。放在 React 状态之外。
 *
 * `[约束]` 不能进 useAppUpdate 的 state。那个 hook 挂在 App 上，进度一秒来
 * 好几条，每条都 setState 的话整棵树跟着重渲染 —— 下载期间打字、滚动都发涩。
 * 只有显示百分比的那两处（顶部横条、关于页的按钮）订阅这里，而且订的是
 * 取整后的百分比，一次下载最多重渲染一百来次、只动那两个小组件。
 */
let progress: UpdateDownloadProgress = { received: 0, total: null };
const progressListeners = new Set<() => void>();

function setProgress(next: UpdateDownloadProgress) {
  progress = next;
  for (const l of progressListeners) l();
}

function subscribeProgress(l: () => void) {
  progressListeners.add(l);
  return () => {
    progressListeners.delete(l);
  };
}

/** 下载百分比（0–100），不知道总大小时是 null。见 downloadPercent。 */
export function useDownloadPercent(): number | null {
  return useSyncExternalStore(subscribeProgress, () =>
    downloadPercent(progress.received, progress.total),
  );
}

/**
 * 启动查一次 GitHub Release；关于页的「检查更新」走同一份状态。
 *
 * 启动失败保持安静 —— 没网不该挡进应用。手动点检查才把错误亮出来。
 *
 * 有新版且宿主支持时，还管应用内安装的两步：`download`（下载并验签）和
 * `restart`（装上并重启）。走到哪一步见 `install`，该给哪个按钮见 `action`。
 */
export function useAppUpdate(ready: boolean) {
  const [version, setVersion] = useState("");
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const [dismissed, setDismissed] = useState(
    () => (typeof localStorage === "undefined" ? "" : (localStorage.getItem(DISMISSED) ?? "")),
  );
  const [install, setInstall] = useState<InstallState>(IDLE);
  /**
   * 下载或安装正在进行。横条和关于页各有一个按钮，两处连着点、或者一处
   * 双击，都不该发出第二次 —— 用 ref 而不是看 `install`：state 要等下一次
   * 渲染才更新，挡不住同一拍里的两下。
   */
  const working = useRef(false);

  useEffect(() => {
    void appVersion()
      .then(setVersion)
      .catch(() => {});
  }, []);

  const check = useCallback(async (opts?: { quiet?: boolean }) => {
    setChecking(true);
    if (!opts?.quiet) setError(null);
    try {
      const got = await checkUpdate();
      setInfo(got);
      setVersion(got.current);
      setError(null);
      return got;
    } catch (e) {
      if (!opts?.quiet) setError(String(e));
      return null;
    } finally {
      setChecking(false);
    }
  }, []);

  useEffect(() => {
    if (!ready) return;
    void check({ quiet: true });
  }, [ready, check]);

  const download = useCallback(async () => {
    if (working.current) return;
    working.current = true;
    setProgress({ received: 0, total: null });
    setInstall({ phase: "downloading" });
    try {
      const got = await updateDownload(setProgress);
      setInstall({ phase: "ready", version: got });
    } catch (e) {
      setInstall({ phase: "failed", error: String(e) });
    } finally {
      working.current = false;
    }
  }, []);

  const restart = useCallback(async () => {
    if (working.current || install.phase !== "ready") return;
    working.current = true;
    setInstall({ phase: "installing", version: install.version });
    try {
      // 成功的话应用在这之后重启（Windows 上进程直接退出），下面这行多半
      // 跑不到 —— 所以成功路径上不改状态，界面停在「正在安装」直到窗口没了。
      await updateInstall();
    } catch (e) {
      setInstall({ phase: "failed", error: String(e) });
      working.current = false;
    }
  }, [install]);

  const action = updateAction(info, install);
  const banner = info?.newer && info.latest && info.latest !== dismissed ? info : null;

  const dismiss = useCallback(() => {
    if (!info?.latest) return;
    localStorage.setItem(DISMISSED, info.latest);
    setDismissed(info.latest);
  }, [info?.latest]);

  return {
    version,
    info,
    error,
    checking,
    check,
    banner,
    dismiss,
    install,
    action,
    download,
    restart,
  };
}

/** useAppUpdate 回的那一包里，横条和关于页画更新入口要用的部分。 */
export type AppUpdateControls = Pick<
  ReturnType<typeof useAppUpdate>,
  "install" | "action" | "download" | "restart"
>;
