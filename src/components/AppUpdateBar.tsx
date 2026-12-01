/**
 * 应用更新条（docs/APPS_PRODUCT.md §9.4）：一轮结束时，这一轮改过的每个应用在
 * 对话末尾出一条 ——
 *
 *     看盘程序  已保存新版本                      撤销这次修改
 *     新增权限：访问 api.example.com（拉取资讯）
 *
 * 两件事靠它：
 *
 * - **改坏了一步退回**。「撤销这次修改」把应用恢复到这一轮之前的版本（恢复本身
 *   也是一版，所以还能「重做」）。只有这个应用最新的一次修改能撤销；更早的状态
 *   去版本页找。
 * - **权限变了让用户看到**。应用不再用到一项问一项（§10），智能体往清单里加的
 *   权限直接生效 —— 这一行是告知，不需要点。任何项目的对话都能写应用目录，
 *   所以更新条出在改它的那个对话里：谁改的，就在谁那里说。
 *
 * 数据不另存：存版本时提交说明里记着会话 id，宿主按它从应用的版本历史里读回来
 * （apps.rs 的 `updates`）。重开对话、重启之后都还在。
 */

import { useEffect, useState } from "react";

import { type AppUpdate, appRestore, appUpdates } from "../bridge";
import { useT } from "../i18n";
import { emitAppMention, requestAppsReload, useAppsVersion } from "../lib/appsBus";
import { hasChanges, useChangesParts } from "./AppPermBits";

const NONE: AppUpdate[] = [];

/** 应用变了之后隔多久再去读一遍。agent 一轮里连着改文件，每改一次都读是白读。 */
const REFETCH_DELAY_MS = 400;

/**
 * 这个会话改过哪些应用。应用可能变了（一轮结束存了版本、撤销、恢复）就重读。
 * `active` = 这个对话正在屏幕上；不在的不读，切回来时再读。
 */
export function useAppUpdates(sessionId: string, active: boolean): AppUpdate[] {
  const version = useAppsVersion();
  const [list, setList] = useState<AppUpdate[]>(NONE);
  useEffect(() => {
    if (!active || !sessionId) return;
    let alive = true;
    const timer = window.setTimeout(() => {
      appUpdates(sessionId).then(
        (u) => alive && setList(u.length ? u : NONE),
        () => {},
      );
    }, REFETCH_DELAY_MS);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [sessionId, active, version]);
  return list;
}

/** 提交时刻只到秒，比真实时刻最多早不到一秒：归到哪一轮时让这么多。 */
const SLACK_MS = 1000;

/**
 * 把更新条归到各轮：一条归到「开始时刻不晚于它」的最后一轮（存版本发生在那
 * 一轮结束时，下一轮的提问之前）。`starts[i]` 是第 i 轮提问的时刻，不知道的
 * （老记录、不是提问开头的轮）是 undefined。只留要显示的：最新的那条，和动了
 * 权限的（留着作记录）。
 */
export function groupUpdatesByTurn(updates: AppUpdate[], starts: (number | undefined)[]): Map<number, AppUpdate[]> {
  const out = new Map<number, AppUpdate[]>();
  for (const u of updates) {
    if (!u.latest && !hasChanges(u.permissions)) continue;
    let hit = -1;
    starts.forEach((s, i) => {
      if (s !== undefined && s <= u.tsMs + SLACK_MS) hit = i;
    });
    if (hit < 0) continue;
    const list = out.get(hit);
    if (list) list.push(u);
    else out.set(hit, [u]);
  }
  return out;
}

export function AppUpdateBars({ sessionId, updates }: { sessionId: string; updates: AppUpdate[] }) {
  return (
    <div className="app-updates">
      {updates.map((u) => (
        <AppUpdateBar key={`${u.appId}:${u.version}`} sessionId={sessionId} update={u} />
      ))}
    </div>
  );
}

function AppUpdateBar({ sessionId, update: u }: { sessionId: string; update: AppUpdate }) {
  const { t } = useT();
  const parts = useChangesParts();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 回到某一版（撤销 = 这一轮之前的那版，重做 = 这一轮存下的那版），然后让各处重读。 */
  const restore = (version: string) => {
    setBusy(true);
    setError(null);
    appRestore(u.appId, version)
      .then(requestAppsReload, (e: unknown) => setError(String(e)))
      .finally(() => setBusy(false));
  };
  const changed = parts(u.permissions);
  const perms = [
    changed.added ? t("apps.update.permsAdded", { list: changed.added }) : "",
    changed.removed ? t("apps.update.permsRemoved", { list: changed.removed }) : "",
    changed.serverCommand !== null ? t("apps.update.serverCommand", { command: changed.serverCommand }) : "",
  ].filter(Boolean);
  const undone = u.latest && u.state === "undone";
  return (
    <div className={undone ? "app-update undone" : "app-update"} role="status">
      <div className="app-update-row">
        <button
          type="button"
          className="app-update-name"
          title={t("apps.update.open", { name: u.appName })}
          onClick={() => emitAppMention(sessionId, u.appDir)}
        >
          {u.appName}
        </button>
        <span className="app-update-text">{undone ? t("apps.update.undone") : t("apps.update.saved")}</span>
        <span className="app-update-spacer" />
        {u.latest && u.state === "live" && u.prev ? (
          <button type="button" className="app-update-act" disabled={busy} onClick={() => restore(u.prev ?? "")}>
            {t("apps.update.undo")}
          </button>
        ) : null}
        {undone ? (
          <button type="button" className="app-update-act" disabled={busy} onClick={() => restore(u.version)}>
            {t("apps.update.redo")}
          </button>
        ) : null}
      </div>
      {perms.length ? <div className="app-update-perms">{perms.join(t("apps.changes.sep"))}</div> : null}
      {error ? <div className="app-update-error">{error}</div> : null}
    </div>
  );
}
