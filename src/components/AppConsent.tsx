/**
 * 确认页（docs/APPS_PRODUCT.md §10.3）：导入之后、或打开一个这台电脑还没确认过
 * 的应用时，占满运行区。列出这个应用声明的全部权限、后台服务实际能做什么；
 * 点了「信任并打开」才运行。
 *
 * 早先这里是运行时的授权面板（用到一项问一项）。信任的边界是「这是谁的代码」，
 * 不是「它连哪个域名」：自己做的应用不问，导入的在这里问一次。
 *
 * `[取舍]` 页上不能逐项勾选：多数人不会在还没用过时逐项判断；想关某一项，
 * 信任之后去权限页关。
 */

import { useEffect, useState } from "react";

import { type AppInfo, type AppPermission, appPermissions, appTrust } from "../bridge";
import { useT } from "../i18n";
import { AppCover, useOriginText } from "./AppDetail";
import { Glyph, PERM_GLYPHS, ServerScopeText, usePermLabel, useServerScope } from "./AppPermBits";

/** 域名多了先摆这么多个，其余收在「还有 N 个」里。 */
const DOMAINS_SHOWN = 5;

export function AppConfirm({
  app,
  onTrusted,
  onDelete,
  onError,
}: {
  app: AppInfo;
  /** 信任好了（应用信息已经变了，重新拉列表）。 */
  onTrusted: () => void;
  onDelete: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const label = usePermLabel();
  const origin = useOriginText();
  const scope = useServerScope();
  const [list, setList] = useState<AppPermission[] | null>(null);
  const [allDomains, setAllDomains] = useState(false);
  const [busy, setBusy] = useState(false);
  /** 权限列表没取到。和"取到了、是空的"不是一回事：没取到就不知道它要什么。 */
  const [failed, setFailed] = useState(false);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let alive = true;
    setFailed(false);
    appPermissions(app.id).then(
      (l) => alive && setList(l),
      // 不能当成空列表：那样页面写着"没有申请任何权限"，「信任并打开」还能点，
      // 用户就在没看到声明的情况下放行了后台服务和联网。
      () => {
        if (!alive) return;
        setList(null);
        setFailed(true);
      },
    );
    return () => {
      alive = false;
    };
  }, [app.id, app.updatedMs, attempt]);

  const server = list?.find((p) => p.kind === "server");
  const domains = list?.filter((p) => p.kind === "network") ?? [];
  const rest = list?.filter((p) => p.kind !== "server" && p.kind !== "network") ?? [];
  // 高危的排前面，暂未支持的排最后。
  const others = [...rest].sort(
    (a, b) =>
      Number(a.state === "unsupported") - Number(b.state === "unsupported") || Number(b.highRisk) - Number(a.highRisk),
  );
  const sep = t("transcript.listSep");
  const shownDomains = allDomains ? domains : domains.slice(0, DOMAINS_SHOWN);

  return (
    <div className="app-confirm">
      <div className="app-confirm-inner">
        <header className="app-confirm-head">
          <AppCover app={app} className="app-confirm-cover" />
          <div className="app-confirm-meta">
            <h2 className="app-confirm-name">{app.name}</h2>
            {app.description ? <p className="app-confirm-desc">{app.description}</p> : null}
            {app.origin ? <p className="app-confirm-origin">{origin(app.origin)}</p> : null}
          </div>
        </header>

        <h3 className="app-confirm-title">{t("apps.confirm.title")}</h3>
        {failed ? (
          <div className="app-tab-empty">
            {t("apps.confirm.loadFailed")}{" "}
            <button type="button" className="app-confirm-more" onClick={() => setAttempt((n) => n + 1)}>
              {t("common.retry")}
            </button>
          </div>
        ) : list === null ? (
          <div className="app-tab-empty">{t("apps.loading")}</div>
        ) : list.length === 0 ? (
          <div className="app-tab-empty">{t("apps.confirm.none")}</div>
        ) : (
          <div className="app-panel">
            {server ? (
              <div className="app-item">
                <span className="app-item-icon warn">
                  <Glyph>{PERM_GLYPHS.server}</Glyph>
                </span>
                <div className="app-item-main">
                  <div className="app-item-title">
                    {label(server)}
                    <span className="app-chip warn">{t("apps.perm.highRisk")}</span>
                    {server.target ? <code className="app-code">{server.target}</code> : null}
                  </div>
                  <div className="app-item-desc">
                    <ServerScopeText scope={scope} />
                  </div>
                </div>
              </div>
            ) : null}
            {domains.length ? (
              <div className="app-item">
                <span className="app-item-icon">
                  <Glyph>{PERM_GLYPHS.network}</Glyph>
                </span>
                <div className="app-item-main">
                  <div className="app-item-title">
                    <span className="app-confirm-domains">
                      {t("apps.confirm.domains", { domains: shownDomains.map((d) => d.target ?? "").join(sep) })}
                    </span>
                    {domains.length > DOMAINS_SHOWN ? (
                      <button type="button" className="app-confirm-more" onClick={() => setAllDomains(!allDomains)}>
                        {allDomains
                          ? t("apps.confirm.fewerDomains")
                          : t("apps.confirm.moreDomains", { n: domains.length - DOMAINS_SHOWN })}
                      </button>
                    ) : null}
                  </div>
                  {domains[0]?.reason ? <div className="app-item-desc">{domains[0].reason}</div> : null}
                </div>
              </div>
            ) : null}
            {others.map((p) => (
              <div key={p.key} className={p.state === "unsupported" ? "app-item dim" : "app-item"}>
                <span className={p.highRisk && p.state !== "unsupported" ? "app-item-icon warn" : "app-item-icon"}>
                  <Glyph>{PERM_GLYPHS[p.kind]}</Glyph>
                </span>
                <div className="app-item-main">
                  <div className="app-item-title">
                    {label(p)}
                    {p.state === "unsupported" ? (
                      <span className="app-chip">{t("apps.perm.unsupported")}</span>
                    ) : p.highRisk ? (
                      <span className="app-chip warn">{t("apps.perm.highRisk")}</span>
                    ) : null}
                  </div>
                  <div className="app-item-desc">
                    {p.state === "unsupported" ? t("apps.confirm.unsupportedNote") : p.reason}
                  </div>
                </div>
              </div>
            ))}
          </div>
        )}

        <p className="app-confirm-note">{t("apps.confirm.note")}</p>
        <div className="app-confirm-actions">
          <button type="button" className="app-btn danger big" disabled={busy} onClick={onDelete}>
            {t("apps.delete")}
          </button>
          <button
            type="button"
            className="app-btn solid big"
            disabled={busy || list === null}
            onClick={() => {
              setBusy(true);
              appTrust(app.id)
                .then(onTrusted, (e: unknown) => onError(t("apps.confirm.trust"), e))
                .finally(() => setBusy(false));
            }}
          >
            {t("apps.confirm.trust")}
          </button>
        </div>
      </div>
    </div>
  );
}
