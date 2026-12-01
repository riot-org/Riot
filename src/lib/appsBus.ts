/**
 * 应用相关的几条小总线。发的一方在对话树深处（组件、应用卡片、更新条），
 * 收的一方是顶上的 App —— 和 widgetPrompt 同样的做法。
 *
 * "打开这个应用"：对话里的组件「存为应用」之后点「打开」、待确认的应用点
 * 「查看并确认」，App 跳到应用页。
 */

import { useSyncExternalStore } from "react";

/** 去应用页的哪里：不给就是运行页；`detail` 是详情页的某个标签。 */
export interface OpenAppView {
  detail?: "permissions" | "server" | "logs" | "data" | "versions" | "manage";
  /** 日志标签停在哪一段。 */
  logs?: "activity" | "server";
}

const subs = new Set<(id: string, view?: OpenAppView) => void>();

/** 去应用页打开这个应用（运行它，或者看详情的某一页）。 */
export function emitOpenApp(id: string, view?: OpenAppView): void {
  for (const f of subs) f(id, view);
}

/* ── 让 Riot 修（对话里、对话旁边的应用出错了） ───── */

const fixSubs = new Set<(app: { dir: string; name: string }, text: string) => void>();

/**
 * 对话里就地跑着的应用出错了，用户点了「让 Riot 修」：把应用块和报错填进当前
 * 对话的输入框（不发送）。卡片在对话树深处，输入框归 App 管 —— 走总线。
 */
export function emitAppFix(app: { dir: string; name: string }, text: string): void {
  for (const f of fixSubs) f(app, text);
}

export function subscribeAppFix(cb: (app: { dir: string; name: string }, text: string) => void): () => void {
  fixSubs.add(cb);
  return () => {
    fixSubs.delete(cb);
  };
}

/* ── 界面自己改了应用（恢复版本、信任、开关权限） ─── */

const reloadSubs = new Set<() => void>();

/** 应用列表过时了，请 App 重新拉一遍（拉完它会 [`notifyAppsChanged`]）。 */
export function requestAppsReload(): void {
  for (const f of reloadSubs) f();
}

export function subscribeAppsReload(cb: () => void): () => void {
  reloadSubs.add(cb);
  return () => {
    reloadSubs.delete(cb);
  };
}

/* ── 对话里 `@` 了一个应用 ─────────────────────── */

const mentionSubs = new Set<(sessionId: string, appDir: string) => void>();

/** 会话 `sessionId` 发出了一条 `@` 了应用（目录 `appDir`）的消息。App 据此
 *  把这个应用挂到对话旁边、记下对话在用它（见 appBindings）。 */
export function emitAppMention(sessionId: string, appDir: string): void {
  for (const f of mentionSubs) f(sessionId, appDir);
}

export function subscribeAppMention(cb: (sessionId: string, appDir: string) => void): () => void {
  mentionSubs.add(cb);
  return () => {
    mentionSubs.delete(cb);
  };
}

export function subscribeOpenApp(cb: (id: string, view?: OpenAppView) => void): () => void {
  subs.add(cb);
  return () => {
    subs.delete(cb);
  };
}

/* ── 应用可能变了 ─────────────────────────────── */

/**
 * 盘上的应用可能变了（一轮结束、文件改动、回退）。App 在它自己的
 * changesRev 推进时报一声；对话里的 ```app 块不在 App 的组件树里拿不到
 * changesRev，靠这个跟着重读 —— 不然 agent 改完，前面画出来的那块还是旧的。
 */
let appsVersion = 0;
const versionSubs = new Set<() => void>();

export function notifyAppsChanged(): void {
  appsVersion++;
  for (const f of versionSubs) f();
}

export function useAppsVersion(): number {
  return useSyncExternalStore(
    (cb) => {
      versionSubs.add(cb);
      return () => versionSubs.delete(cb);
    },
    () => appsVersion,
    () => appsVersion,
  );
}

/**
 * 这个路径是不是某个应用的源码（`…/riot/apps/app-xxxx/index.html`），是就
 * 给出应用目录。模型拿 PreviewFile / 浏览器去开应用时据此改成在对话里就地
 * 跑 —— 应用离开 Riot 没有主题和 riot.* 接口，画出来是错的。
 *
 * 带上 `riot/` 这一段：应用根固定是 Riot 数据目录下的 `apps/`，只认
 * `apps/app-xxx` 的话，随便哪个项目里同名的目录都会被吞掉预览。
 */
export function appDirOfIndex(path: string): string | null {
  const m = /^(.*[\\/]riot[\\/]apps[\\/]app-[0-9a-z]+)[\\/]index\.html$/i.exec(path.trim());
  return m?.[1] ?? null;
}

/**
 * 两个路径是不是同一个应用目录。模型写进 ```app 块的路径分隔符、末尾
 * 斜杠、大小写都可能和宿主给的不一样（macOS / Windows 默认不分大小写）。
 */
export function sameAppDir(a: string, b: string): boolean {
  const norm = (p: string) => p.trim().replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  return norm(a) === norm(b);
}
