import { type MouseEvent, useEffect, useRef, useState } from "react";

import "./secrets.css";

import {
  type SessionSecretInfo,
  secretsList,
  secretsPromote,
  secretsRemove,
  secretsReveal,
  secretsSetScope,
} from "../bridge";
import { useT } from "../i18n";
import { CTX_MENU_W, ContextMenu, type MenuState } from "./chrome";
import { CopyIcon, DotsIcon, EyeIcon } from "./icons";
import { ScopeEditor, ScopePills } from "./ScopeEditor";

/** 「显示」之后多久自动收起。 */
const REVEAL_MS = 8000;

/**
 * 会话设置里的「敏感值」：模型在这个会话里用 save_as / capture_stdout_as 存下来的
 * 令牌、Cookie、key。值只在内存里，应用重启就没了。
 *
 * 这里的操作都是用户自己的，不经过模型：看一眼真值、复制、改能送到哪儿、
 * 存成永久的环境变量、删掉。
 */
export function SessionSecrets({ sessionId }: { sessionId: string }) {
  const { t } = useT();
  const [items, setItems] = useState<SessionSecretInfo[] | null>(null);
  const [error, setError] = useState("");
  /** 正在显示真值的那一个。值只放在这里，收起时清掉。 */
  const [shown, setShown] = useState<{ name: string; value: string } | null>(null);
  const [scoping, setScoping] = useState<string | null>(null);
  /** 等第二次点击确认的危险操作。 */
  const [confirming, setConfirming] = useState<{ name: string; kind: "remove" | "promote" } | null>(
    null,
  );
  const [copied, setCopied] = useState<string | null>(null);
  const [menu, setMenu] = useState<MenuState | null>(null);
  const hideTimer = useRef(0);

  useEffect(() => {
    secretsList(sessionId)
      .then(setItems)
      .catch((e) => setError(String(e)));
    return () => window.clearTimeout(hideTimer.current);
  }, [sessionId]);

  const run = async (op: () => Promise<SessionSecretInfo[]>) => {
    setError("");
    try {
      setItems(await op());
    } catch (e) {
      setError(String(e));
    }
  };

  const reveal = async (name: string) => {
    setError("");
    try {
      const value = await secretsReveal(sessionId, name);
      setShown({ name, value });
      window.clearTimeout(hideTimer.current);
      hideTimer.current = window.setTimeout(() => setShown(null), REVEAL_MS);
    } catch (e) {
      setError(String(e));
    }
  };

  const copy = async (name: string) => {
    setError("");
    try {
      await navigator.clipboard.writeText(await secretsReveal(sessionId, name));
      setCopied(name);
      window.setTimeout(() => setCopied((c) => (c === name ? null : c)), 1800);
    } catch (e) {
      setError(String(e));
    }
  };

  if (items === null) return error ? <p className="form-error">{error}</p> : null;

  const openMenu = (e: MouseEvent<HTMLButtonElement>, v: SessionSecretInfo) => {
    const r = e.currentTarget.getBoundingClientRect();
    setMenu({
      x: r.right - CTX_MENU_W,
      y: r.bottom + 4,
      entries: [
        { label: t("secrets.scope.editLong"), action: () => setScoping(v.name) },
        {
          label: t("secrets.session.promote"),
          hint: t("secrets.session.promoteShort"),
          action: () => setConfirming({ name: v.name, kind: "promote" }),
        },
        {
          label: t("common.delete"),
          danger: true,
          action: () => setConfirming({ name: v.name, kind: "remove" }),
        },
      ],
    });
  };

  return (
    <div className="session-secrets">
      {items.length === 0 ? (
        <p className="hint">{t("secrets.session.empty")}</p>
      ) : (
        <div className="secret-list">
          {items.map((v) => {
            const confirm = confirming?.name === v.name ? confirming.kind : null;
            const editing = scoping === v.name;
            const showing = shown?.name === v.name;
            return (
              <div key={v.name} className="secret-row">
                <div className="secret-row-main">
                  <div className="secret-row-text">
                    <div className="secret-row-head">
                      <code className="secret-name">${v.name}</code>
                      <span className="secret-len">{t("secrets.session.len", { n: v.len })}</span>
                    </div>
                    <div className="secret-row-meta">
                      <span className="secret-source" title={v.source}>
                        {v.source}
                      </span>
                      <ScopePills scope={v.scope} />
                    </div>
                  </div>
                  {editing || confirm ? null : (
                    <div className="secret-actions">
                      <button
                        type="button"
                        className={showing ? "on" : undefined}
                        title={showing ? t("secrets.session.hide") : t("secrets.session.show")}
                        aria-label={`${showing ? t("secrets.session.hide") : t("secrets.session.show")} ${v.name}`}
                        aria-pressed={showing}
                        onClick={() => (showing ? setShown(null) : void reveal(v.name))}
                      >
                        <EyeIcon />
                      </button>
                      <button
                        type="button"
                        className={copied === v.name ? "on" : undefined}
                        title={copied === v.name ? t("secrets.session.copied") : t("secrets.session.copy")}
                        aria-label={`${t("secrets.session.copy")} ${v.name}`}
                        onClick={() => void copy(v.name)}
                      >
                        <CopyIcon />
                      </button>
                      <button
                        type="button"
                        title={t("secrets.session.more")}
                        aria-label={`${t("secrets.session.more")} ${v.name}`}
                        onClick={(e) => openMenu(e, v)}
                      >
                        <DotsIcon />
                      </button>
                    </div>
                  )}
                </div>
                {showing ? (
                  <code className="secret-value" role="status">
                    {shown.value}
                  </code>
                ) : null}
                {confirm ? (
                  <div className={confirm === "remove" ? "secret-confirm danger" : "secret-confirm"}>
                    <span>
                      {confirm === "remove"
                        ? t("secrets.session.removeAsk", { name: v.name })
                        : t("secrets.session.promoteAsk", { name: v.name })}
                    </span>
                    <button type="button" onClick={() => setConfirming(null)}>
                      {t("common.cancel")}
                    </button>
                    <button
                      type="button"
                      className={confirm === "remove" ? "btn-danger" : "primary"}
                      autoFocus
                      onClick={() => {
                        setConfirming(null);
                        if (confirm === "remove") {
                          if (showing) setShown(null);
                          void run(() => secretsRemove(sessionId, v.name));
                        } else {
                          void run(() => secretsPromote(sessionId, v.name));
                        }
                      }}
                    >
                      {confirm === "remove" ? t("common.delete") : t("secrets.session.promote")}
                    </button>
                  </div>
                ) : null}
                {editing ? (
                  <ScopeEditor
                    scope={v.scope}
                    allowAny
                    onSave={async (scope) => {
                      await run(() => secretsSetScope(sessionId, v.name, scope));
                      setScoping(null);
                    }}
                    onCancel={() => setScoping(null)}
                  />
                ) : null}
              </div>
            );
          })}
        </div>
      )}
      {error ? <p className="form-error">{error}</p> : null}
      {menu ? <ContextMenu menu={menu} onClose={() => setMenu(null)} /> : null}
    </div>
  );
}
