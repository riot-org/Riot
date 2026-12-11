import { useState } from "react";

import "./secrets.css";

import { useT } from "../i18n";
import { isUnbounded, normalizeScopeInput, scopeKind, scopeTarget } from "../lib/secretScope";
import { Toggle } from "./settings/shared";

/** 范围的一条，给人看的样子。 */
export function useScopeLabel(): (entry: string) => string {
  const { t } = useT();
  return (entry) => {
    switch (scopeKind(entry)) {
      case "any":
        return t("secrets.scope.any");
      case "process":
        return t("secrets.scope.process");
      case "file":
        return t("secrets.scope.file", { target: scopeTarget(entry) });
      case "mcp":
        return t("secrets.scope.mcp", { target: scopeTarget(entry) });
      default:
        return scopeTarget(entry);
    }
  };
}

/** 整个范围的一行摘要：「不限」或条目用分隔符连起来。 */
export function ScopeSummary({ scope }: { scope: string[] | undefined }) {
  const { t } = useT();
  const label = useScopeLabel();
  if (isUnbounded(scope)) return <span className="scope-summary any">{t("secrets.scope.any")}</span>;
  if (!scope || scope.length === 0) {
    return <span className="scope-summary none">{t("secrets.scope.nowhere")}</span>;
  }
  return <span className="scope-summary">{scope.map(label).join(t("transcript.listSep"))}</span>;
}

/** 范围的每一条画成一个小标签；不限的画成醒目的一个。 */
export function ScopePills({ scope }: { scope: string[] | undefined }) {
  const { t } = useT();
  const label = useScopeLabel();
  if (isUnbounded(scope)) {
    return (
      <span className="scope-pills">
        <span className="scope-pill any">{t("secrets.scope.any")}</span>
      </span>
    );
  }
  if (!scope || scope.length === 0) {
    return (
      <span className="scope-pills">
        <span className="scope-pill none">{t("secrets.scope.nowhere")}</span>
      </span>
    );
  }
  return (
    <span className="scope-pills" title={t("secrets.scope.title")}>
      {scope.map((e) => (
        <span key={e} className="scope-pill">
          {label(e)}
        </span>
      ))}
    </span>
  );
}

/**
 * 编辑一个机密值的范围：允许送到哪些网站、命令行、文件、MCP 服务器。
 *
 * `allowAny`：设置层的变量可以选「不限」（引入范围之前的行为，每次使用都要确认）；
 * 会话里取到的值也允许，但会提示这等于放开了来源站点的限制。
 */
export function ScopeEditor({
  scope,
  allowAny,
  onSave,
  onCancel,
}: {
  scope: string[] | undefined;
  allowAny: boolean;
  onSave: (scope: string[]) => void | Promise<void>;
  onCancel: () => void;
}) {
  const { t } = useT();
  const label = useScopeLabel();
  const [any, setAny] = useState(isUnbounded(scope) && allowAny);
  const [items, setItems] = useState<string[]>(() => (scope ?? []).filter((e) => e !== "*"));
  const [input, setInput] = useState("");
  const [bad, setBad] = useState(false);

  const add = (raw: string) => {
    const entry = normalizeScopeInput(raw);
    if (!entry) {
      setBad(true);
      return;
    }
    setBad(false);
    if (entry === "*") {
      setAny(true);
    } else if (!items.includes(entry)) {
      setItems([...items, entry]);
    }
    setInput("");
  };

  return (
    <div className="scope-editor">
      {/* 用设置页同一个开关：裸复选框会吃到全局 input 样式（圆角、内边距、深底），
          画出来是一块看不出勾没勾上的暗色药丸。 */}
      {allowAny ? <Toggle on={any} onChange={setAny} label={t("secrets.scope.anyToggle")} /> : null}
      {any ? (
        <p className="hint">{t("secrets.scope.anyHint")}</p>
      ) : (
        <>
          <div className="scope-chips">
            {items.length === 0 ? <span className="hint">{t("secrets.scope.nowhere")}</span> : null}
            {items.map((e) => (
              <span key={e} className="scope-chip" title={e}>
                {label(e)}
                <button
                  type="button"
                  className="ghost"
                  aria-label={t("secrets.scope.removeEntry", { entry: label(e) })}
                  onClick={() => setItems(items.filter((x) => x !== e))}
                >
                  ✕
                </button>
              </span>
            ))}
          </div>
          <div className="key-row">
            <input
              value={input}
              onChange={(e) => {
                setInput(e.target.value);
                setBad(false);
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter") add(input);
                if (e.key === "Escape") onCancel();
              }}
              placeholder={t("secrets.scope.placeholder")}
              aria-label={t("secrets.scope.placeholder")}
              spellCheck={false}
              autoComplete="off"
            />
            <button type="button" onClick={() => add(input)} disabled={!input.trim()}>
              {t("secrets.scope.add")}
            </button>
            {items.includes("process") ? null : (
              <button type="button" className="ghost" onClick={() => add("process")}>
                + {t("secrets.scope.process")}
              </button>
            )}
          </div>
          {bad ? <p className="form-error">{t("secrets.scope.bad")}</p> : null}
        </>
      )}
      <div className="scope-editor-foot">
        <button type="button" onClick={onCancel}>
          {t("common.cancel")}
        </button>
        <button type="button" className="primary" onClick={() => void onSave(any ? ["*"] : items)}>
          {t("common.save")}
        </button>
      </div>
    </div>
  );
}
