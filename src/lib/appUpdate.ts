/**
 * 应用内更新的状态和「此刻该给用户哪个按钮」。纯逻辑，状态由 useAppUpdate 持有。
 *
 * 一次更新分两下点：先下载（几分钟，一百多 MB），下好了再由用户点重启安装。
 * 不合成一步 —— 重启会掐掉正在跑的任务，而下载什么时候完没法预料。
 */

/** 应用内安装走到哪一步了。 */
export type InstallState =
  | { phase: "idle" }
  /** 进度不在这里：它变得太勤，单独走 useDownloadPercent，免得整棵树跟着重渲染。 */
  | { phase: "downloading" }
  /** 下好并验过签，等用户点重启。`version` 是宿主回的、真正下到的那一版。 */
  | { phase: "ready"; version: string }
  | { phase: "installing"; version: string }
  /** 下载或安装没成。此后只给「去下载」。 */
  | { phase: "failed"; error: string };

export const IDLE: InstallState = { phase: "idle" };

/**
 * 该给哪个动作。
 *
 * - `external`：打开浏览器去下安装包。宿主不支持应用内安装（网页版、dev 构建），
 *   或者应用内这条路刚失败过 —— 失败后不再给「重试」：装不进去多半是权限或
 *   网络环境的问题，原样再来一次不会不同，而手动下载那条路一定走得通。
 * - `download`：在应用里下载。
 * - `downloading` / `installing`：进行中，没有可点的。
 * - `restart`：下好了，重启并安装。
 */
export type UpdateAction =
  | "none"
  | "external"
  | "download"
  | "downloading"
  | "restart"
  | "installing";

export function updateAction(
  info: { newer: boolean; canInstall: boolean } | null,
  install: InstallState,
): UpdateAction {
  // 下好的那份在宿主内存里，和「此刻再查一次有没有新版」无关：查询失败、
  // 或者被限流回了个空结果，都不该把「重启并安装」收走。
  if (install.phase === "ready") return "restart";
  if (install.phase === "installing") return "installing";
  if (install.phase === "downloading") return "downloading";
  if (!info?.newer) return "none";
  if (install.phase === "failed" || !info.canInstall) return "external";
  return "download";
}

/**
 * 下载百分比（0–100 的整数）。服务器没给总大小就是 null —— 那时只能显示
 * 「正在下载」，不能编一个数。
 *
 * 向下取整，并且没收完之前封在 99：四舍五入会在还差一截的时候显示 100%，
 * 而验签要在全部收完之后才做。
 */
export function downloadPercent(received: number, total: number | null): number | null {
  if (total === null || !(total > 0) || !(received >= 0)) return null;
  if (received >= total) return 100;
  return Math.min(99, Math.floor((received / total) * 100));
}
