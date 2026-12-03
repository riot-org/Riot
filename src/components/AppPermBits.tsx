/**
 * 权限相关的几块小东西，详情页、确认页、运行页的告知条、对话里的应用更新条
 * 共用（docs/APPS_PRODUCT.md §10）：
 *
 * - `PERM_GLYPHS` / `Glyph` / `usePermLabel`：一项权限的图标和那句话。
 * - `useServerScope` / `ServerScopeText`：后台服务在这台电脑上实际能做什么。
 * - `useChangesText`：权限的一次变化说成一句话。
 * - `AppNotice`：应用上方的一条（出错、被关闭的权限、权限有变化）。
 */

import { type ReactNode, useEffect, useState } from "react";

import { type AppPermChanges, type AppPermission, type AppServerScope, appServerScope } from "../bridge";
import { useT } from "../i18n";

/** 每种权限一个小图标：一列权限扫下去，先认出"是哪一类"，再读那句话。 */
export const PERM_GLYPHS: Record<AppPermission["kind"], ReactNode> = {
  network: (
    <>
      <circle cx="8" cy="8" r="6" />
      <path d="M8 2c1.8 1.7 2.7 3.7 2.7 6S9.8 12.3 8 14M8 2C6.2 3.7 5.3 5.7 5.3 8s.9 4.3 2.7 6M2.2 8h11.6" />
    </>
  ),
  server: (
    <>
      <rect x="2.5" y="2.8" width="11" height="4.4" rx="1.3" />
      <rect x="2.5" y="8.8" width="11" height="4.4" rx="1.3" />
      <path d="M5.2 5h.01M5.2 11h.01" strokeWidth="1.8" />
    </>
  ),
  env: (
    <>
      <circle cx="5.4" cy="10.6" r="2.6" />
      <path d="M7.3 8.7l5.4-5.4M10.4 5.6l1.8 1.8" />
    </>
  ),
  ai: (
    <path d="M8 2.2l1.3 3.6c.15.42.48.75.9.9L13.8 8l-3.6 1.3c-.42.15-.75.48-.9.9L8 13.8l-1.3-3.6a1.5 1.5 0 0 0-.9-.9L2.2 8l3.6-1.3c.42-.15.75-.48.9-.9L8 2.2z" />
  ),
  notifications: (
    <path d="M8 2.3a3.8 3.8 0 0 0-3.8 3.8v2.6L3 11.2h10l-1.2-2.5V6.1A3.8 3.8 0 0 0 8 2.3zM6.5 13.2a1.6 1.6 0 0 0 3 0" />
  ),
  clipboard: (
    <>
      <path d="M5.8 3H4.6a1.1 1.1 0 0 0-1.1 1.1v8.8A1.1 1.1 0 0 0 4.6 14h6.8a1.1 1.1 0 0 0 1.1-1.1V4.1A1.1 1.1 0 0 0 11.4 3h-1.2" />
      <rect x="5.8" y="1.9" width="4.4" height="2.3" rx="0.8" />
    </>
  ),
  files: (
    <>
      <path d="M9.2 1.8H4.5a1 1 0 0 0-1 1v10.4a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1V5.1L9.2 1.8z" />
      <path d="M9 2v3.3h3.4" />
    </>
  ),
  folders: (
    <path d="M1.8 4.2a1 1 0 0 1 1-1h2.9l1.5 1.5h6a1 1 0 0 1 1 1v6.1a1 1 0 0 1-1 1H2.8a1 1 0 0 1-1-1V4.2z" />
  ),
  chat: (
    <path d="M3 4.2A1.2 1.2 0 0 1 4.2 3h7.6A1.2 1.2 0 0 1 13 4.2v5.6a1.2 1.2 0 0 1-1.2 1.2H7.2l-2.8 2.3V11h-.2A1.2 1.2 0 0 1 3 9.8V4.2z" />
  ),
  exec: <path d="M3 4.5l3.5 3.5L3 11.5M8.5 12H13" />,
  background: (
    <>
      <circle cx="8" cy="8" r="6" />
      <path d="M8 4.8V8l2.2 1.6" />
    </>
  ),
  menubar: (
    <>
      <rect x="1.8" y="3" width="12.4" height="10" rx="1.6" />
      <path d="M1.8 6h12.4M9.2 4.5h3" />
    </>
  ),
  other: <path d="M8 1.9l4.8 1.8v3.7c0 3-2 5.4-4.8 6.7-2.8-1.3-4.8-3.7-4.8-6.7V3.7L8 1.9z" />,
};

export function Glyph({ children }: { children: ReactNode }) {
  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.3"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden
    >
      {children}
    </svg>
  );
}

export function usePermLabel(): (p: Pick<AppPermission, "kind" | "target" | "key">) => string {
  const { t } = useT();
  return (p) => {
    const target = p.target ?? "";
    switch (p.kind) {
      case "network":
        return t("apps.perm.network", { target });
      case "server":
        return t("apps.perm.server");
      case "env":
        return t("apps.perm.env", { target });
      case "ai":
        return t("apps.perm.ai");
      case "notifications":
        return t("apps.perm.notifications");
      case "clipboard":
        return t("apps.perm.clipboard");
      case "files":
        return t("apps.perm.files");
      case "folders":
        return t("apps.perm.folders");
      case "chat":
        return target === "send" ? t("apps.perm.chatSend") : t("apps.perm.chatRead");
      case "exec":
        return t("apps.perm.exec", { target });
      case "background":
        return target && target !== "resident"
          ? t("apps.perm.backgroundSchedule", { target })
          : t("apps.perm.background");
      case "menubar":
        return t("apps.perm.menubar");
      case "other":
        return p.key;
    }
  };
}

/* ── 后台服务实际能做什么 ───────────────────────────── */

/**
 * 后台服务在这台电脑上实际能做什么（看命令隔离的设置和平台，宿主算好的）。
 * 每次挂载都问一遍：用户可能刚在设置里改了命令隔离。没问到是 null。
 */
export function useServerScope(): AppServerScope | null {
  const [scope, setScope] = useState<AppServerScope | null>(null);
  useEffect(() => {
    let alive = true;
    appServerScope().then(
      (s) => alive && setScope(s),
      () => {},
    );
    return () => {
      alive = false;
    };
  }, []);
  return scope;
}

/**
 * 「运行后台服务」下面那段说明：它是什么、在这台电脑上实际能做什么。
 *
 * `[约束]` 这段话是用户决定信不信一个应用的依据，每一句都得是真的 —— 句子按
 * 宿主回的 `scope` 拼，不在这里猜平台和设置。还没问到时只说它是什么。
 */
export function ServerScopeText({ scope }: { scope: AppServerScope | null }) {
  const { t } = useT();
  // 句子之间：中文、日文直接接上，英文、韩文要一个空格。
  const sep = t("apps.scope.sep");
  if (!scope) return <>{t("apps.scope.lead")}</>;
  if (!scope.sandboxed) {
    return (
      <>
        {t("apps.scope.lead")}
        {sep}
        <strong className="app-scope-warn">{t("apps.scope.unsandboxed")}</strong>
      </>
    );
  }
  return (
    <>
      {[
        t("apps.scope.lead"),
        t("apps.scope.sandboxed"),
        scope.readsFiles ? t("apps.scope.reads") : "",
        scope.network ? t("apps.scope.network") : t("apps.scope.noNetwork"),
      ]
        .filter(Boolean)
        .join(sep)}
    </>
  );
}

/* ── 权限变了说成一句话 ─────────────────────────────── */

/** 一次变化拆成几段：新增了什么、不再需要什么、后台服务的命令改成了什么。 */
export interface ChangesText {
  added: string;
  removed: string;
  /** 后台服务换了命令（少了旧的、多了新的）：新的那条命令。 */
  serverCommand: string | null;
}

export function useChangesParts(): (c: AppPermChanges) => ChangesText {
  const { t } = useT();
  const label = usePermLabel();
  return (c) => {
    const newServer = c.added.find((p) => p.kind === "server");
    const oldServer = c.removed.find((p) => p.kind === "server");
    // 后台服务两边都有 = 换了命令，单独说；不算一增一减。
    const swapped = newServer && oldServer;
    const sep = t("transcript.listSep");
    const say = (list: AppPermission[], withReason: boolean) =>
      list
        .filter((p) => !(swapped && p.kind === "server"))
        .map((p) => (withReason && p.reason ? t("apps.changes.withReason", { label: label(p), reason: p.reason }) : label(p)))
        .join(sep);
    return {
      added: say(c.added, true),
      removed: say(c.removed, false),
      serverCommand: swapped ? (newServer.target ?? "") : null,
    };
  };
}

/** 运行页告知条上的那一句：「新增 访问 x.com；不再需要 访问 y.com」。 */
export function useChangesText(): (c: AppPermChanges) => string {
  const { t } = useT();
  const parts = useChangesParts();
  return (c) => {
    const p = parts(c);
    return [
      p.added ? t("apps.changes.added", { list: p.added }) : "",
      p.removed ? t("apps.changes.removed", { list: p.removed }) : "",
      p.serverCommand !== null ? t("apps.changes.serverCommand", { command: p.serverCommand }) : "",
    ]
      .filter(Boolean)
      .join(t("apps.changes.sep"));
  };
}

export function hasChanges(c: AppPermChanges): boolean {
  return c.added.length > 0 || c.removed.length > 0;
}

/* ── 应用上方的一条 ────────────────────────────────── */

/**
 * 应用上方的一条说明：出了什么状况、能做什么（docs/APPS_PRODUCT.md §8 的表）。
 * 不挡应用，按钮在右边。`tone`：`bad` 出错了，`warn` 有东西被关着，
 * `info` 只是告知。
 */
export function AppNotice({
  tone,
  children,
  actions,
}: {
  tone: "bad" | "warn" | "info";
  children: ReactNode;
  actions: ReactNode;
}) {
  return (
    <div className={`app-notice ${tone}`} role={tone === "bad" ? "alert" : "status"}>
      <span className="app-notice-text">{children}</span>
      <span className="app-notice-actions">{actions}</span>
    </div>
  );
}
