/**
 * 应用详情（卡片菜单、运行页顶栏的「详情」进来）：封面和说明，下面按分区看
 * 这个应用的权限、后台服务、日志、本机数据、版本，以及导出 / 删除。产品约定见
 * docs/APPS_PRODUCT.md §12。
 *
 * 这是管理的地方，不在「打开应用」的路上：点卡片直接运行，要管的时候才进来。
 * 权限这一页是逐项的开关 —— 应用不再用到一项问一项，信不信整个应用在确认页
 * 定（见 AppConsent）。
 */

import { type CSSProperties, type KeyboardEvent, useEffect, useRef, useState } from "react";

import {
  type AppInfo,
  type AppNote,
  type AppPermission,
  type AppServerInfo,
  type AppUsage,
  type AppVersion,
  type ProviderConfig,
  type ScheduleModel,
  type SessionInfo,
  appActivity,
  type AppActivityPage,
  type AppLogPage,
  appLogClear,
  appNameVersions,
  appCover,
  appCoverSet,
  appExport,
  appPermissionSet,
  appPermissions,
  appRestore,
  appServerLog,
  appServerStart,
  appServerStatus,
  appServerStop,
  appStorageClear,
  appUpdate,
  appUsage,
  appVersions,
  host,
  onAppsChanged,
  revealInFinder,
} from "../bridge";
import { dateTimeFormat, useT } from "../i18n";
import { editPlace } from "../lib/appBindings";
import { COVER_ACCEPT, coverDataUrl } from "../lib/appCover";
import { type OpenAppView, requestAppsReload } from "../lib/appsBus";
import { basename } from "../pathDisplay";
import { AppNotice, Glyph, PERM_GLYPHS, ServerScopeText, usePermLabel, useServerScope } from "./AppPermBits";
import { SidebarReveal } from "./chrome";
import { FieldSelect } from "./FieldSelect";
import { formatDuration } from "./ProcessFold";
import { ModelRow, SessionPicker, effectiveModel } from "./SchedulesPage";
import { Switch } from "./settings/shared";
import { BackIcon, FolderIcon, PencilIcon, PlayIcon, TrashIcon } from "./icons";

/** 在哪个对话里做：某个项目的新会话，或一个现有会话。 */
export type AppEditTarget =
  | { kind: "new"; root: string; model: ScheduleModel | null }
  | { kind: "session"; id: string };

const WHEN: Intl.DateTimeFormatOptions = {
  month: "numeric",
  day: "numeric",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
};

/** 头部那句「…修改」：到分钟就够，秒留给版本和活动记录。 */
const WHEN_SHORT: Intl.DateTimeFormatOptions = {
  month: "numeric",
  day: "numeric",
  hour: "2-digit",
  minute: "2-digit",
};

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

/* ── 封面 ─────────────────────────────────────────── */

/**
 * 取过的封面（data: 网址），按应用和封面文件的指纹（`coverRev`）记。
 *
 * `[约束]` 键里不能用 `updatedMs`：那是 `index.html` 的修改时刻，agent 只换
 * 了图、或在详情页换封面时它都不变，缓存就一直给旧图。
 */
const coverCache = new Map<string, Promise<string | null>>();

/**
 * 卡片和详情页的封面：清单里声明了就用它；没有就画一张占位图 —— 淡淡的
 * 主题色底上一枚带名称首字的"应用图标"（色相由 id 算，同一个应用每次
 * 一样；怎么画在 styles.css 的 .app-cover-placeholder）。自动截图是后面的阶段。
 */
export function AppCover({ app, className }: { app: AppInfo; className?: string }) {
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!app.hasCover) {
      setUrl(null);
      return;
    }
    const key = `${app.id}:${app.coverRev}`;
    let p = coverCache.get(key);
    if (!p) {
      // 取失败的不留在缓存里：下次进来再试，别一直是占位图。
      p = appCover(app.id).catch(() => {
        coverCache.delete(key);
        return null;
      });
      coverCache.set(key, p);
    }
    let alive = true;
    void p.then((u) => alive && setUrl(u));
    return () => {
      alive = false;
    };
  }, [app.id, app.hasCover, app.coverRev]);
  const cls = ["app-cover", className ?? ""].filter(Boolean).join(" ");
  if (url) return <img className={cls} src={url} alt="" draggable={false} />;
  let h = 0;
  for (const c of app.id) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  const initial = (Array.from(app.name.trim())[0] ?? "?").toUpperCase();
  return (
    <div className={`${cls} app-cover-placeholder`} style={{ "--app-hue": h % 360 } as CSSProperties} aria-hidden>
      <span className="app-cover-glyph">{initial}</span>
    </div>
  );
}

/* ── 「在哪里」弹层 ──────────────────────────────────── */

/** 上次选的位置。下次默认还是它（多半是同一个项目、同一个对话）。 */
const TARGET_KEY = "riot.apps.editTarget";

type SavedTarget = Partial<{ kind: string; root: string; id: string; model: ScheduleModel }>;

function loadTarget(): SavedTarget {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(TARGET_KEY) ?? "{}");
    return v && typeof v === "object" ? (v as SavedTarget) : {};
  } catch {
    return {};
  }
}

export interface TargetChoices {
  projects: string[];
  sessions: SessionInfo[];
  /** 新会话默认放在哪个项目（当前会话的项目）。 */
  defaultRoot: string | null;
  /** 新会话可选的模型（和定时任务同一份）。 */
  providers: ProviderConfig[];
  /** 新会话默认用的模型（当前会话正用的那个）。 */
  defaultModel: ScheduleModel | null;
}

/**
 * 「在哪里」：和定时任务的「运行于」同一套 —— 某个项目的新会话，或一个
 * 现有会话。`ask` = 应用里点了 sendPrompt，要问的是"发到哪个对话"而不是
 * "在哪里修改"。
 *
 * 两种摆法：工具栏里（应用库的「新建」、运行页的「修改」）是挂在按钮下面的
 * 弹层，点外面收起；详情页（`inline`）是头部下面展开的一块，几项横着排 ——
 * 那里有地方，弹层反而盖住下面的分区。
 */
export function TargetPop({
  projects,
  sessions,
  defaultRoot,
  providers,
  defaultModel,
  ask,
  create = false,
  inline = false,
  preferSession,
  onGo,
  onClose,
}: TargetChoices & {
  ask: boolean;
  /**
   * 默认选哪个现有对话。不给：沿用上次在这里选的（新建应用）。给了会话 id：
   * 选它（应用上次修改用的对话）。`null`：默认「新对话」，项目和模型仍沿用上次的
   * —— 上次选的现有对话多半是在改别的应用，不该把这个应用带进去。
   */
  preferSession?: string | null;
  /** 在应用库新建：按钮写「开始」，不是「开始修改」。 */
  create?: boolean;
  /** 就地展开（详情页），不是弹层。 */
  inline?: boolean;
  onGo: (target: AppEditTarget) => void;
  onClose: () => void;
}) {
  const { t } = useT();
  const stored = loadTarget();
  const saved: SavedTarget =
    preferSession === undefined
      ? stored
      : preferSession && sessions.some((s) => s.id === preferSession)
        ? { ...stored, kind: "session", id: preferSession }
        : { ...stored, kind: "new" };
  const [runIn, setRunIn] = useState<"new" | "session">(
    saved.kind === "session" && sessions.some((s) => s.id === saved.id) ? "session" : "new",
  );
  const [root, setRoot] = useState(
    saved.root && projects.includes(saved.root)
      ? saved.root
      : defaultRoot && projects.includes(defaultRoot)
        ? defaultRoot
        : (projects[0] ?? ""),
  );
  const [sid, setSid] = useState<string | null>(
    saved.kind === "session" && saved.id && sessions.some((s) => s.id === saved.id) ? saved.id : null,
  );
  // 默认：上次在这里选的；没有就当前会话正用的；都不在配置里了就模型列表第一个。
  const [model, setModel] = useState<ScheduleModel | null>(() =>
    effectiveModel(providers, saved.model ?? defaultModel),
  );
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    // 就地展开的那块不是弹层：点别处不收，按「取消」或 Esc 才收。
    if (inline) return;
    const onDown = (e: PointerEvent) => {
      // 会话选择器的下拉在弹层里面；项目下拉（FieldSelect）是 portal 到
      // body 的 —— 点它们都不算点外面。
      const el = e.target;
      if (!(el instanceof Element) || !box.current) return;
      if (box.current.contains(el) || el.closest(".field-select-menu")) return;
      onClose();
    };
    window.addEventListener("pointerdown", onDown);
    return () => window.removeEventListener("pointerdown", onDown);
  }, [onClose, inline]);

  const target: AppEditTarget | null =
    runIn === "new" ? (root ? { kind: "new", root, model } : null) : sid ? { kind: "session", id: sid } : null;
  const title = ask ? t("apps.sendWhere") : t("apps.editWhere");

  return (
    <div
      className={inline ? "app-edit-panel" : "app-edit-pop"}
      ref={box}
      role={inline ? "group" : "dialog"}
      aria-label={title}
      onKeyDown={(e) => {
        if (e.key === "Escape" && !e.defaultPrevented) onClose();
      }}
    >
      {/* 就地展开的那块紧挨着「修改」按钮，不用再说一遍"在哪里修改"。 */}
      {inline ? null : <div className="app-edit-title">{title}</div>}
      <div className="sp-d-group">
        <div className="sp-d-row">
          <span>{t("schedules.form.runIn")}</span>
          <FieldSelect
            className="sp-d-field"
            value={runIn}
            onChange={(v) => setRunIn(v as "new" | "session")}
            options={[
              { value: "new", label: t("schedules.newSession") },
              { value: "session", label: t("schedules.existingSession") },
            ]}
          />
        </div>
        {runIn === "session" ? (
          <div className="sp-d-row">
            <span>{t("schedules.form.session")}</span>
            <SessionPicker sessions={sessions} value={sid} onPick={setSid} />
          </div>
        ) : projects.length === 0 ? (
          // 新会话要挂在某个项目下。一个项目都没有时按钮是灰的 —— 得说为什么。
          <div className="sp-d-row app-edit-hint">{t("apps.noProjects")}</div>
        ) : (
          <div className="sp-d-row">
            <span>{t("schedules.form.project")}</span>
            <FieldSelect
              className="sp-d-field"
              value={root}
              onChange={setRoot}
              menuMinWidth={220}
              options={projects.map((p) => ({ value: p, label: basename(p) }))}
            />
          </div>
        )}
        {/* 现有会话沿用它自己的模型；只有新会话要选。 */}
        {runIn === "new" && projects.length ? <ModelRow providers={providers} value={model} onChange={setModel} /> : null}
      </div>
      <div className="app-edit-foot">
        <button type="button" className="app-btn" onClick={onClose}>
          {t("common.cancel")}
        </button>
        <button
          type="button"
          className="app-btn primary"
          disabled={!target}
          onClick={() => {
            if (!target) return;
            try {
              localStorage.setItem(
                TARGET_KEY,
                JSON.stringify(
                  target.kind === "new"
                    ? { kind: "new", root: target.root, model: target.model }
                    : { kind: "session", id: target.id },
                ),
              );
            } catch {
              // 存不下就下次从默认开始。
            }
            onGo(target);
          }}
        >
          {ask ? t("apps.sendStart") : create ? t("apps.createStart") : t("apps.editStart")}
        </button>
      </div>
    </div>
  );
}

/* ── 版本说明 ──────────────────────────────────────── */

/** 应用从哪来 → 当前语言的一句话。早期存的是一句话，原样给。 */
export function useOriginText(): (origin: string) => string {
  const { t } = useT();
  return (origin) =>
    origin === "widget"
      ? t("apps.originWidget")
      : origin === "new"
        ? t("apps.originNew")
        : origin === "import"
          ? t("apps.originImport")
          : origin;
}

/** 版本说明 → 当前语言的一句话。 */
function useNoteText(sessions: SessionInfo[]): (note: AppNote) => string {
  const { t } = useT();
  const origin = useOriginText();
  const when = dateTimeFormat(WHEN_SHORT);
  return (note) => {
    switch (note.kind) {
      case "none":
        return t("apps.noteNone");
      case "created":
        return origin(note.origin) || t("apps.noteNone");
      case "session": {
        // 那一轮用户说的话最能说明这一版改了什么；早先的版本没记，退回说在哪个对话里改的。
        if (note.said) return note.said;
        const s = sessions.find((x) => x.id === note.sessionId);
        return s
          ? t("apps.noteEditIn", { title: s.title ?? t("schedules.newSession") })
          : t("apps.noteEditInGone");
      }
      case "restore":
        return t("apps.noteRestore", { time: when.format(new Date(note.tsMs)) });
      case "text":
        return note.text;
    }
  };
}

/* ── 详情 ─────────────────────────────────────────── */

type Tab = NonNullable<OpenAppView["detail"]>;

/**
 * 「修改」按钮（docs/APPS_PRODUCT.md §9.2）。这个应用上次在哪个对话里改的还
 * 记着、那个对话也还在：点了直接过去接着改，旁边的小箭头才是「在别处修改…」。
 * 没有（导入的应用第一次改、原来的对话删了）：点了展开「在哪里」。
 *
 * `[取舍]` 默认接着上次的对话而不是每次都问：小修小补最需要的是"它记得上次
 * 做了什么"；想另起一个，点箭头选一次，新对话就成了默认。
 */
export function EditButton({
  app,
  sessions,
  variant,
  expanded,
  onGo,
  onChoose,
}: {
  app: AppInfo;
  sessions: SessionInfo[];
  /** `hero` 详情页头部的大按钮；`bar` 运行页顶栏的主按钮。 */
  variant: "hero" | "bar";
  /** 「在哪里」开着没有。 */
  expanded: boolean;
  /** 直接去修改位置。 */
  onGo: (target: AppEditTarget) => void;
  /** 展开 / 收起「在哪里」。 */
  onChoose: () => void;
}) {
  const { t } = useT();
  const place = sessions.find((x) => x.id === editPlace(app.id));
  const cls = variant === "hero" ? "app-btn big" : "app-bar-btn primary";
  if (!place) {
    return (
      <button type="button" className={cls} aria-expanded={expanded} onClick={onChoose}>
        <PencilIcon />
        {t("apps.edit")}
      </button>
    );
  }
  return (
    <span className={`app-split in-${variant}`}>
      <button
        type="button"
        className={cls}
        title={t("apps.editIn", { title: place.title ?? t("schedules.newSession") })}
        onClick={() => onGo({ kind: "session", id: place.id })}
      >
        <PencilIcon />
        {t("apps.edit")}
      </button>
      <button
        type="button"
        className={`${cls} caret`}
        title={t("apps.editElsewhere")}
        aria-label={t("apps.editElsewhere")}
        aria-expanded={expanded}
        onClick={onChoose}
      >
        <svg width="10" height="10" viewBox="0 0 16 16" fill="none" aria-hidden>
          <path d="M4 6l4 4 4-4" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      </button>
    </span>
  );
}

export function AppDetail({
  app,
  choices,
  refreshKey,
  view,
  sidebarOpen,
  onToggleSidebar,
  onBack,
  onRun,
  onEdit,
  onDelete,
  onChanged,
  onError,
}: {
  app: AppInfo;
  choices: TargetChoices;
  refreshKey: string | number;
  /** 进来时停在哪个标签（运行页的「查看日志」「查看权限」带过来的）。 */
  view?: OpenAppView & { editing?: boolean };
  sidebarOpen: boolean;
  onToggleSidebar: () => void;
  /** 回到来的地方（应用库或运行页）。 */
  onBack: () => void;
  /** 打开（整页运行）。 */
  onRun: () => void;
  /** 去对话里改。`text` 是要带进输入框的话（「让 Riot 修」的报错）。 */
  onEdit: (target: AppEditTarget, text?: string) => void;
  onDelete: () => void;
  /** 应用信息变了（改名、回退、权限），重新拉列表。 */
  onChanged: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const [tab, setTab] = useState<Tab>(view?.detail ?? "permissions");
  /** 「在哪里」开着没有；`text` 是选好之后要带进输入框的话。 */
  const [editing, setEditing] = useState<{ text?: string } | null>(view?.editing ? {} : null);
  const origin = useOriginText();
  const when = dateTimeFormat(WHEN_SHORT);

  const save = (patch: { name?: string; description?: string }) =>
    appUpdate(app.id, patch).then(onChanged, (e: unknown) => onError(t("apps.rename"), e));

  /** 「让 Riot 修」：有修改位置就直接过去，没有先问在哪里。 */
  const fix = (text: string) => {
    const place = choices.sessions.find((x) => x.id === editPlace(app.id));
    if (place) onEdit({ kind: "session", id: place.id }, text);
    else setEditing({ text });
  };

  // 没有后台服务的应用不摆「后台服务」这一页：空着的标签只是多一处要点开才知道没东西的地方。
  const tabs: { id: Tab; label: string }[] = [
    { id: "permissions" as const, label: t("apps.tab.permissions") },
    ...(app.server ? [{ id: "server" as const, label: t("apps.tab.server") }] : []),
    { id: "logs" as const, label: t("apps.tab.logs") },
    { id: "data" as const, label: t("apps.tab.data") },
    { id: "versions" as const, label: t("apps.versions") },
    { id: "manage" as const, label: t("apps.tab.manage") },
  ];
  const shown = tabs.some((x) => x.id === tab) ? tab : "permissions";

  return (
    <div className="apps-page app-detail">
      <div className="sp-chrome app-bar" data-tauri-drag-region>
        <SidebarReveal visible={!sidebarOpen} onToggle={onToggleSidebar} />
        <button type="button" className="app-bar-back" onClick={onBack}>
          <BackIcon />
          {t("apps.backShort")}
        </button>
        <span className="app-bar-spacer" data-tauri-drag-region />
      </div>
      <div className="sp-scroll">
        <div className="app-detail-inner">
          <div className="app-hero">
            <HeroCover app={app} onChanged={onChanged} onError={onError} />
            <div className="app-hero-meta">
              <h2 className="app-hero-title">
                <EditableText
                  className="app-hero-name"
                  value={app.name}
                  label={t("apps.rename")}
                  onSave={(n) => n && void save({ name: n })}
                />
              </h2>
              <EditableText
                className="app-hero-desc"
                value={app.description}
                placeholder={t("apps.describeAdd")}
                label={t("apps.describeHint")}
                multiline
                onSave={(d) => void save({ description: d })}
              />
              <div className="app-hero-facts">
                {app.origin ? <span>{origin(app.origin)}</span> : null}
                <span>{t("apps.updated", { time: when.format(new Date(app.updatedMs)) })}</span>
                {app.missingSource ? <span className="app-fact-bad">{t("apps.missingSource")}</span> : null}
              </div>
              <div className="app-hero-actions">
                <button type="button" className="app-btn solid big" onClick={onRun}>
                  <PlayIcon />
                  {t("apps.open")}
                </button>
                <EditButton
                  app={app}
                  sessions={choices.sessions}
                  variant="hero"
                  expanded={!!editing}
                  onGo={(target) => onEdit(target)}
                  onChoose={() => setEditing(editing ? null : {})}
                />
              </div>
            </div>
          </div>
          {editing ? (
            <TargetPop
              {...choices}
              ask={false}
              inline
              preferSession={null}
              onClose={() => setEditing(null)}
              onGo={(target) => {
                const text = editing.text;
                setEditing(null);
                onEdit(target, text);
              }}
            />
          ) : null}
          <div className="app-tabs" role="tablist">
            {tabs.map((x) => (
              <button
                key={x.id}
                type="button"
                role="tab"
                aria-selected={shown === x.id}
                className={shown === x.id ? "app-tab active" : "app-tab"}
                onClick={() => setTab(x.id)}
              >
                {x.label}
              </button>
            ))}
          </div>
          <div className="app-tab-body">
            {shown === "permissions" ? (
              <PermissionsTab app={app} onChanged={onChanged} onConfirm={onRun} onError={onError} />
            ) : null}
            {shown === "server" ? (
              <ServerTab
                app={app}
                refreshKey={refreshKey}
                onFix={fix}
                onPermissions={() => setTab("permissions")}
                onError={onError}
              />
            ) : null}
            {shown === "logs" ? <LogsTab app={app} initial={view?.logs} onError={onError} /> : null}
            {shown === "data" ? <DataTab app={app} onError={onError} /> : null}
            {shown === "versions" ? (
              <VersionsTab app={app} sessions={choices.sessions} onChanged={onChanged} onError={onError} />
            ) : null}
            {shown === "manage" ? <ManageTab app={app} onDelete={onDelete} onError={onError} /> : null}
          </div>
        </div>
      </div>
    </div>
  );
}

/* ── 头部：封面、名称、说明 ─────────────────────────── */

/**
 * 详情页头部的封面。鼠标移上去（或键盘走到）露出「更换封面」；已经有封面的
 * 再多一个移除，回到占位图。图在界面这边选好、缩好（见 lib/appCover），
 * 交给宿主存进应用包。
 */
function HeroCover({
  app,
  onChanged,
  onError,
}: {
  app: AppInfo;
  onChanged: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const input = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const apply = (data: Promise<string | null>) => {
    setBusy(true);
    data
      .then((d) => appCoverSet(app.id, d))
      .then(
        // 宿主回的应用信息里 coverRev 变了，列表一刷新卡片和头部就重取。
        onChanged,
        (e: unknown) => onError(t("apps.cover.change"), e),
      )
      .finally(() => setBusy(false));
  };
  return (
    <div className={busy ? "app-hero-cover busy" : "app-hero-cover"}>
      <AppCover app={app} />
      <div className="app-cover-tools">
        <button type="button" className="app-cover-btn" disabled={busy} onClick={() => input.current?.click()}>
          <Glyph>
            <rect x="2" y="3" width="12" height="10" rx="2" />
            <circle cx="5.8" cy="6.6" r="1.1" />
            <path d="M2.4 11.4l3.2-3 2.3 2 2.2-2.4 3.5 3.4" />
          </Glyph>
          {t("apps.cover.change")}
        </button>
        {app.hasCover ? (
          <button
            type="button"
            className="app-cover-btn icon"
            disabled={busy}
            title={t("apps.cover.remove")}
            aria-label={t("apps.cover.remove")}
            onClick={() => apply(Promise.resolve(null))}
          >
            <TrashIcon />
          </button>
        ) : null}
      </div>
      <input
        ref={input}
        type="file"
        accept={COVER_ACCEPT}
        hidden
        onChange={(e) => {
          const file = e.currentTarget.files?.[0];
          // 清掉，不然再选同一个文件不触发 change。
          e.currentTarget.value = "";
          if (file) apply(coverDataUrl(file));
        }}
      />
    </div>
  );
}

/**
 * 点一下就地改的一段字（名称、说明）。平时是一段字，鼠标移上去底色抬一档、
 * 光标变成 I 形；点了原地变成输入框 —— 字号、行高、内边距和那段字完全一样，
 * 所以字不会跳。Enter / 点别处保存，Esc 放弃；多行的 Shift+Enter 换行。
 */
function EditableText({
  value,
  placeholder,
  label,
  className,
  multiline = false,
  onSave,
}: {
  value: string;
  /** 空着的时候显示什么（淡色）。 */
  placeholder?: string;
  /** 悬停提示和无障碍名（「改名」「编辑说明」）。 */
  label: string;
  /** 字的样式（字号、字重）；显示和编辑两个状态都挂。 */
  className: string;
  multiline?: boolean;
  /** 改了才调；传进来的已经去掉首尾空白。 */
  onSave: (next: string) => void;
}) {
  const [editing, setEditing] = useState(false);
  /** Esc 放弃：输入框卸载时浏览器可能还会补一个 blur，别把它当成保存。 */
  const cancelled = useRef(false);
  /** 多行的跟着内容长高。 */
  const fit = (el: HTMLTextAreaElement) => {
    el.style.height = "auto";
    el.style.height = `${el.scrollHeight + 2}px`;
  };
  if (!editing) {
    return (
      <button
        type="button"
        className={`app-editable ${className}${value ? "" : " empty"}`}
        title={label}
        aria-label={value ? `${label}: ${value}` : label}
        onClick={() => {
          cancelled.current = false;
          setEditing(true);
        }}
      >
        {value || placeholder}
      </button>
    );
  }
  const common = {
    className: `app-editable editing ${className}`,
    defaultValue: value,
    placeholder,
    autoFocus: true,
    spellCheck: false,
    "aria-label": label,
    onBlur: (e: { currentTarget: HTMLInputElement | HTMLTextAreaElement }) => {
      setEditing(false);
      const next = e.currentTarget.value.trim();
      if (!cancelled.current && next !== value) onSave(next);
    },
    onKeyDown: (e: KeyboardEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      // 输入法选字时的 Enter / Esc 是给输入法的。
      if (e.nativeEvent.isComposing) return;
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        e.currentTarget.blur();
      } else if (e.key === "Escape") {
        e.preventDefault();
        cancelled.current = true;
        setEditing(false);
      }
    },
  };
  return multiline ? (
    <textarea
      {...common}
      rows={1}
      ref={(el) => {
        if (el) fit(el);
      }}
      onInput={(e) => fit(e.currentTarget)}
      onFocus={(e) => e.currentTarget.setSelectionRange(e.currentTarget.value.length, e.currentTarget.value.length)}
    />
  ) : (
    <input {...common} onFocus={(e) => e.currentTarget.select()} />
  );
}

/* ── 权限 ─────────────────────────────────────────── */

/**
 * 清单里声明的每一项，右边一个开关（docs/APPS_PRODUCT.md §10.4）。已信任的应用
 * 声明即生效，这里是逐项关掉的地方：关了的应用用不了，也不会来问。待确认的
 * 应用什么都没生效，不给开关，顶上一条带去确认页。Riot 还没接上的种类只列着。
 */
function PermissionsTab({
  app,
  onChanged,
  onConfirm,
  onError,
}: {
  app: AppInfo;
  onChanged: () => void;
  /** 去确认页（打开一个待确认的应用就是确认页）。 */
  onConfirm: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const label = usePermLabel();
  const scope = useServerScope();
  const [list, setList] = useState<AppPermission[] | null>(null);
  useEffect(() => {
    let alive = true;
    appPermissions(app.id).then(
      (l) => alive && setList(l),
      () => alive && setList([]),
    );
    return () => {
      alive = false;
    };
  }, [app.id, app.updatedMs, app.trusted, app.domains.length]);
  const set = (key: string, on: boolean) =>
    appPermissionSet(app.id, key, on).then(
      (l) => {
        setList(l);
        onChanged();
      },
      (e: unknown) => onError(t("apps.tab.permissions"), e),
    );

  if (list === null) return <div className="app-tab-empty">{t("apps.loading")}</div>;
  if (list.length === 0) return <div className="app-tab-empty">{t("apps.perm.none")}</div>;
  return (
    <div className="app-perms-tab">
      {app.trusted ? null : (
        <AppNotice
          tone="warn"
          actions={
            <button type="button" className="app-btn primary" onClick={onConfirm}>
              {t("apps.perm.confirmGo")}
            </button>
          }
        >
          {t("apps.perm.pendingNote")}
        </AppNotice>
      )}
      <div className="app-panel">
        {list.map((p) => (
          <div key={p.key} className={p.state === "unsupported" ? "app-item dim" : "app-item"}>
            <span className={p.highRisk && p.state !== "unsupported" ? "app-item-icon warn" : "app-item-icon"}>
              <Glyph>{PERM_GLYPHS[p.kind]}</Glyph>
            </span>
            <div className="app-item-main">
              <div className="app-item-title">
                {label(p)}
                {p.highRisk && p.state !== "unsupported" ? (
                  <span className="app-chip warn">{t("apps.perm.highRisk")}</span>
                ) : null}
                {p.kind === "server" && p.target ? <code className="app-code">{p.target}</code> : null}
              </div>
              {/* 后台服务没有"理由"可写，写的是它在这台电脑上实际能做什么。 */}
              {p.kind === "server" ? (
                <div className="app-item-desc">
                  <ServerScopeText scope={scope} />
                </div>
              ) : p.reason ? (
                <div className="app-item-desc">{p.reason}</div>
              ) : null}
            </div>
            <div className="app-item-side">
              {p.state === "unsupported" ? (
                <span className="app-chip">{t("apps.perm.unsupported")}</span>
              ) : p.state === "pending" ? (
                <span className="app-chip warn">{t("apps.perm.pending")}</span>
              ) : (
                <Switch on={p.state === "on"} label={label(p)} onChange={(on) => void set(p.key, on)} />
              )}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

/* ── 后台服务 ──────────────────────────────────────── */

function ServerTab({
  app,
  refreshKey,
  onFix,
  onPermissions,
  onError,
}: {
  app: AppInfo;
  refreshKey: string | number;
  /** 「让 Riot 修」：带着这段话（退出码、日志末尾）去对话里。 */
  onFix: (text: string) => void;
  /** 去权限页（后台服务被关着的时候）。 */
  onPermissions: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const fixText = useFixText();
  const [info, setInfo] = useState<AppServerInfo | null>(null);
  const [, tick] = useState(0);
  useEffect(() => {
    if (!app.server) return;
    let alive = true;
    // 只看状态：起服务端是「打开」和下面那几个按钮的事，看详情不该有副作用。
    appServerStatus(app.id).then(
      (s) => alive && setInfo(s),
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [app.id, app.server, app.trusted, refreshKey]);
  // 运行时长每秒走一下。
  useEffect(() => {
    if (info?.state !== "running") return;
    const id = setInterval(() => tick((n) => n + 1), 1000);
    return () => clearInterval(id);
  }, [info?.state]);

  if (!app.server) return <div className="app-tab-empty">{t("apps.server.none")}</div>;
  const act = (p: Promise<AppServerInfo>) => p.then(setInfo, (e: unknown) => onError(t("apps.tab.server"), e));
  const state = info?.state ?? "stopped";
  const status =
    info?.state === "running"
      ? t("apps.server.running", { port: info.port, uptime: formatDuration(Date.now() - info.sinceMs) })
      : info?.state === "exited"
        ? t("apps.server.exited", { code: info.code ?? "?" })
        : info?.state === "off"
          ? t("apps.server.off")
          : info?.state === "untrusted"
            ? t("apps.server.untrusted")
            : t("apps.server.stopped");
  const tone = state === "running" ? "ok" : state === "exited" ? "bad" : state === "off" || state === "untrusted" ? "warn" : "";
  return (
    <div className="app-panel">
      <div className="app-item">
        <span className={`app-item-icon ${tone}`}>
          <Glyph>{PERM_GLYPHS.server}</Glyph>
        </span>
        <div className="app-item-main">
          <div className="app-item-title">
            <span className={`app-state plain ${state}`}>{status}</span>
          </div>
        </div>
        <div className="app-item-side">
          {state === "off" || state === "untrusted" ? (
            <button type="button" className="app-btn" onClick={onPermissions}>
              {t("apps.server.toPerms")}
            </button>
          ) : state === "running" ? (
            <>
              <button type="button" className="app-btn" onClick={() => void act(appServerStop(app.id))}>
                {t("apps.server.stop")}
              </button>
              <button
                type="button"
                className="app-btn"
                onClick={() => void act(appServerStop(app.id).then(() => appServerStart(app.id)))}
              >
                {t("apps.serverRetry")}
              </button>
            </>
          ) : (
            <>
              {info?.state === "exited" ? (
                <button
                  type="button"
                  className="app-btn"
                  onClick={() => void fixText(app, t("apps.serverExited", { code: info.code ?? "?" }), true).then(onFix)}
                >
                  {t("apps.fix")}
                </button>
              ) : null}
              <button type="button" className="app-btn primary" onClick={() => void act(appServerStart(app.id))}>
                <PlayIcon />
                {t("apps.server.start")}
              </button>
            </>
          )}
        </div>
      </div>
      <div className="app-field">
        <span>{t("apps.server.command")}</span>
        <code className="app-code">{app.server.join(" ")}</code>
      </div>
      <div className="app-field">
        <span>{t("apps.server.mode")}</span>
        <span>{info?.resident ? t("apps.server.modeResident") : t("apps.server.modeOnOpen")}</span>
      </div>
    </div>
  );
}

/** 日志最后带多少行给 Riot。 */
const FIX_LOG_LINES = 40;

/**
 * 「让 Riot 修」带进输入框的那段话（docs/APPS_PRODUCT.md §8）：一句「出错了：」、
 * 报错原文；后台服务的问题再附上日志最后几行。用户不用自己去翻日志文件。
 */
export function useFixText(): (app: AppInfo, message: string, withLog: boolean) => Promise<string> {
  const { t } = useT();
  return async (app, message, withLog) => {
    let out = `${t("apps.fix.prompt")}${message}`;
    if (withLog && app.server) {
      const log = await appServerLog(app.id, 1, FIX_LOG_LINES).catch(() => null);
      const text = log?.text.trim();
      if (text) out += `\n\n${t("apps.fix.log")}\n\`\`\`\n${text}\n\`\`\``;
    }
    return `${out}\n`;
  };
}

/* ── 日志 ─────────────────────────────────────────── */

/** 活动记录一页多少条；服务端输出一页多少行。 */
const ACTS_PER_PAGE = 50;
const LOG_LINES_PER_PAGE = 300;

/**
 * 翻页条：左边「第 1–50 条，共 312 条」，右边「上一页 / 下一页」。日志新的在前：
 * 第一页是最新的，下一页是更早的。
 */
function Pager({
  label,
  hasPrev,
  hasNext,
  onPrev,
  onNext,
}: {
  label: string;
  hasPrev: boolean;
  hasNext: boolean;
  onPrev: () => void;
  onNext: () => void;
}) {
  const { t } = useT();
  return (
    <div className="app-pager">
      <span className="app-pager-label">{label}</span>
      <button type="button" className="app-btn" disabled={!hasPrev} onClick={onPrev}>
        {t("apps.logs.prev")}
      </button>
      <button type="button" className="app-btn" disabled={!hasNext} onClick={onNext}>
        {t("apps.logs.next")}
      </button>
    </div>
  );
}

/**
 * 活动记录的一行说成人话（docs/APPS_PRODUCT.md §12）：宿主记的是给程序读的
 * 值（`network:x.com`、`start`、`off`），原样摆出来用户得猜。认不得的原样给。
 */
function useActivityText(): (a: { kind: string; target: string; detail: string }) => { kind: string; target: string; detail: string } {
  const { t } = useT();
  const label = usePermLabel();
  /** 权限的键 → 那句话（`network:x.com` → 「访问 x.com」）。 */
  const permLabel = (key: string): string => {
    const [head, ...rest] = key.split(":");
    const target = rest.join(":");
    if (key === "server") return label({ kind: "server", target: null, key });
    if (head === "network" || head === "env" || head === "exec") return label({ kind: head, target, key });
    if (key === "chat.read" || key === "chat.send") return label({ kind: "chat", target: key.slice(5), key });
    if (key === "ai" || key === "notifications" || key === "clipboard" || key === "files" || key === "folders" || key === "menubar") {
      return label({ kind: key, target: null, key });
    }
    if (key === "background") return label({ kind: "background", target: "resident", key });
    return key;
  };
  const DETAILS = new Set(["start", "stop", "on", "off", "allowed", "denied", "reset", "failed", "ok", "sent", "open", "save", "set"]);
  return (a) => {
    const kind =
      a.kind === "network" || a.kind === "server" || a.kind === "permission"
        ? t(`apps.activity.${a.kind}`)
        : a.kind === "ai" || a.kind === "notifications" || a.kind === "files" || a.kind === "menubar"
          ? // 模型、通知、文件、菜单栏：那一列直接说这项权限的那句话。
            label({ kind: a.kind, target: null, key: a.kind })
          : a.kind;
    if (a.kind === "permission" && a.target === "trust") {
      return { kind, target: t("apps.activity.detail.trust"), detail: "" };
    }
    return {
      kind,
      target: a.kind === "permission" ? permLabel(a.target) : a.target,
      detail: DETAILS.has(a.detail) ? t(`apps.activity.detail.${a.detail}` as "apps.activity.detail.start") : a.detail,
    };
  };
}

function LogsTab({
  app,
  initial,
  onError,
}: {
  app: AppInfo;
  /** 进来时停在哪一段（运行页的「查看日志」带过来的是后台服务输出）。 */
  initial?: "activity" | "server" | undefined;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const say = useActivityText();
  // 没有后台服务的应用只有活动记录这一段。
  const hasServer = app.server !== null;
  const [picked, setWhich] = useState<"activity" | "server">(initial ?? "activity");
  const which = hasServer ? picked : "activity";
  /** 活动记录从第几条起（0 = 最新那条）；服务端输出第几页（1 = 最新那页）。 */
  const [offset, setOffset] = useState(0);
  const [page, setPage] = useState(1);
  const [acts, setActs] = useState<AppActivityPage | null>(null);
  const [log, setLog] = useState<AppLogPage | null>(null);
  const [gen, setGen] = useState(0);
  const [confirming, setConfirming] = useState(false);
  const when = dateTimeFormat(WHEN);
  useEffect(() => {
    let alive = true;
    if (which === "server") {
      appServerLog(app.id, page, LOG_LINES_PER_PAGE).then(
        (l) => alive && setLog(l),
        () => alive && setLog({ text: "", page: 1, pages: 1, lines: 0 }),
      );
    } else {
      appActivity(app.id, offset, ACTS_PER_PAGE).then(
        (a) => alive && setActs(a),
        () => alive && setActs({ items: [], total: 0 }),
      );
    }
    return () => {
      alive = false;
    };
  }, [app.id, which, offset, page, gen]);
  // 换了一边、换了应用：确认收起，回到最新的一页。
  useEffect(() => {
    setConfirming(false);
    setOffset(0);
    setPage(1);
  }, [which, app.id]);
  const empty = which === "server" ? !log || log.lines === 0 : !acts || acts.total === 0;
  const clear = () => {
    setConfirming(false);
    appLogClear(app.id, which).then(
      () => {
        setOffset(0);
        setPage(1);
        setGen((g) => g + 1);
      },
      (e: unknown) => onError(t("apps.logs.clear"), e),
    );
  };
  return (
    <div className="app-logs">
      <div className="app-logs-bar">
        {hasServer ? (
          <div className="app-seg" role="tablist">
            {(["activity", "server"] as const).map((w) => (
              <button
                key={w}
                type="button"
                role="tab"
                aria-selected={which === w}
                className={which === w ? "app-seg-btn active" : "app-seg-btn"}
                onClick={() => setWhich(w)}
              >
                {w === "activity" ? t("apps.logs.activity") : t("apps.logs.server")}
              </button>
            ))}
          </div>
        ) : (
          <span className="app-logs-title">{t("apps.logs.activity")}</span>
        )}
        <div className="app-logs-actions">
          {confirming ? (
            <>
              <span className="app-logs-confirm">
                {which === "activity" ? t("apps.logs.clearActivity") : t("apps.logs.clearServer")}
              </span>
              <button type="button" className="app-btn" onClick={() => setConfirming(false)}>
                {t("common.cancel")}
              </button>
              <button type="button" className="app-btn danger" autoFocus onClick={clear}>
                {t("apps.logs.clear")}
              </button>
            </>
          ) : (
            <>
              <button type="button" className="app-btn" onClick={() => setGen((g) => g + 1)}>
                {t("apps.reload")}
              </button>
              <button type="button" className="app-btn danger" disabled={empty} onClick={() => setConfirming(true)}>
                {t("apps.logs.clear")}
              </button>
            </>
          )}
        </div>
      </div>
      {which === "server" ? (
        log && log.lines > 0 ? (
          <>
            <pre className="app-log-pre">{log.text}</pre>
            {log.pages > 1 ? (
              <Pager
                label={t("apps.logs.pageOf", { page: log.page, pages: log.pages, total: log.lines })}
                hasPrev={log.page > 1}
                hasNext={log.page < log.pages}
                onPrev={() => setPage(log.page - 1)}
                onNext={() => setPage(log.page + 1)}
              />
            ) : null}
          </>
        ) : (
          <div className="app-tab-empty">{log ? t("apps.logs.empty") : t("apps.loading")}</div>
        )
      ) : acts && acts.items.length ? (
        <>
          <div className="app-panel">
            {acts.items.map((a, i) => {
              const said = say(a);
              return (
                <div key={`${a.tsMs}:${offset + i}`} className="app-activity-row">
                  <span className="app-activity-when">{when.format(new Date(a.tsMs))}</span>
                  <span className="app-activity-kind">{said.kind}</span>
                  <span className="app-activity-target">{said.target}</span>
                  <span className="app-activity-detail">{said.detail}</span>
                </div>
              );
            })}
          </div>
          {acts.total > ACTS_PER_PAGE ? (
            <Pager
              label={t("apps.logs.range", {
                from: offset + 1,
                to: offset + acts.items.length,
                total: acts.total,
              })}
              hasPrev={offset > 0}
              hasNext={offset + acts.items.length < acts.total}
              onPrev={() => setOffset(Math.max(0, offset - ACTS_PER_PAGE))}
              onNext={() => setOffset(offset + ACTS_PER_PAGE)}
            />
          ) : null}
        </>
      ) : (
        <div className="app-tab-empty">{acts ? t("apps.logs.empty") : t("apps.loading")}</div>
      )}
    </div>
  );
}

/* ── 数据 ─────────────────────────────────────────── */

function DataTab({ app, onError }: { app: AppInfo; onError: (what: string, e: unknown) => void }) {
  const { t } = useT();
  const [usage, setUsage] = useState<AppUsage | null>(null);
  const [confirming, setConfirming] = useState(false);
  const [gen, setGen] = useState(0);
  useEffect(() => {
    let alive = true;
    appUsage(app.id).then((u) => alive && setUsage(u), () => {});
    return () => {
      alive = false;
    };
  }, [app.id, gen]);
  const stats: [string, number | undefined][] = [
    [t("apps.data.package"), usage?.packageBytes],
    [t("apps.data.history"), usage?.historyBytes],
    [t("apps.data.local"), usage?.dataBytes],
  ];
  return (
    <div className="app-data-tab">
      <div className="app-stats">
        {stats.map(([name, bytes]) => (
          <div key={name} className="app-stat">
            <span className="app-stat-label">{name}</span>
            <span className="app-stat-value">{bytes === undefined ? "…" : fmtBytes(bytes)}</span>
          </div>
        ))}
      </div>
      <div className="app-panel">
        <div className="app-item">
          <span className="app-item-icon">
            <FolderIcon />
          </span>
          <div className="app-item-main">
            <div className="app-item-title">{t("apps.data.local")}</div>
            <div className="app-item-desc">{t("apps.data.note")}</div>
          </div>
          {host.openLocal && usage ? (
            <div className="app-item-side">
              <button type="button" className="app-btn" onClick={() => void revealInFinder(usage.dataDir).catch(() => {})}>
                {t("apps.data.reveal")}
              </button>
            </div>
          ) : null}
        </div>
        <div className="app-item">
          <span className="app-item-icon">
            <TrashIcon />
          </span>
          <div className="app-item-main">
            <div className="app-item-title">{t("apps.data.clear")}</div>
            <div className="app-item-desc">{t("apps.data.clearConfirm")}</div>
          </div>
          <div className="app-item-side">
            {confirming ? (
              <>
                <button type="button" className="app-btn" onClick={() => setConfirming(false)}>
                  {t("common.cancel")}
                </button>
                <button
                  type="button"
                  className="app-btn danger"
                  autoFocus
                  onClick={() => {
                    setConfirming(false);
                    appStorageClear(app.id).then(
                      () => setGen((g) => g + 1),
                      (e: unknown) => onError(t("apps.data.clear"), e),
                    );
                  }}
                >
                  {t("common.confirm")}
                </button>
              </>
            ) : (
              <button type="button" className="app-btn danger" onClick={() => setConfirming(true)}>
                {t("apps.data.clear")}
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

/* ── 版本 ─────────────────────────────────────────── */

/** 哪一天（本地时区）。 */
function dayKey(ms: number): string {
  const d = new Date(ms);
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

const DAY_MS = 24 * 60 * 60 * 1000;

/**
 * 版本页（docs/APPS_PRODUCT.md §11.2）。每轮对话存一版，一个晚上就是十几行 ——
 * 不加新概念，靠两处让它读得下去：
 *
 * - 每一版有个名字：模型按这一版的改动起的一句话（「新增板块排行面板」）。
 *   名字晚于版本才有 —— 宿主存完版本再去问模型，起好了广播 `apps_changed`，
 *   这里跟着刷新；以前的版本没有名字的，打开这一页时请宿主补（一次最多 20
 *   个）。还没起、起不出来的，退回显示那一轮用户说的话（见 useNoteText）。
 *   早先只显示那句话：点「构建」那一轮是「开始构建计划」，定时任务那一轮是
 *   提示词的开头，都看不出这一版改了什么。
 * - 回退记录说的是回到了哪一版：那一版有名字就用名字（「恢复到「新增板块
 *   排行面板」」），没有才说时刻。
 * - 按天分组：当前版本所在的那天、今天、昨天默认展开；更早的每天收成一行
 *   「11 月 26 日 · 7 次修改」。每一天的标题都能点：展开、再收回去。
 *
 * 恢复不弹确认框 —— 恢复本身也是一版，能撤回；点完顶上提示一句，带「撤销」。
 */
function VersionsTab({
  app,
  sessions,
  onChanged,
  onError,
}: {
  app: AppInfo;
  sessions: SessionInfo[];
  onChanged: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const noteText = useNoteText(sessions);
  const clock = dateTimeFormat({ hour: "2-digit", minute: "2-digit" });
  const dayName = dateTimeFormat({ month: "long", day: "numeric" });
  const when = dateTimeFormat(WHEN_SHORT);
  const [versions, setVersions] = useState<AppVersion[] | { error: string } | null>(null);
  const [gen, setGen] = useState(0);
  /** 用户自己点过的那些天：展开还是收起。没点过的按默认（见下面的 open）。 */
  const [folds, setFolds] = useState<ReadonlyMap<string, boolean>>(new Map());
  /** 刚恢复过：回到的是哪一版（名字，没有就说时刻）、撤销要回到哪一版（恢复之前的那一版）。 */
  const [restored, setRestored] = useState<{ tsMs: number; name: string | null; undo: string } | null>(null);
  useEffect(() => {
    let alive = true;
    appVersions(app.id).then(
      (v) => alive && setVersions(v),
      (e: unknown) => alive && setVersions({ error: String(e) }),
    );
    return () => {
      alive = false;
    };
  }, [app.id, app.updatedMs, gen]);
  useEffect(() => setRestored(null), [app.id]);
  // 版本的名字是后到的（宿主问完模型才有），而它不动应用的文件 —— 上面那个
  // 按 updatedMs 重拉的效果看不到。宿主每起好一个广播一次，这里跟着重拉。
  useEffect(
    () =>
      onAppsChanged((e) => {
        if (e.ids.includes(app.id)) setGen((g) => g + 1);
      }),
    [app.id],
  );
  // 以前的版本没有名字的，请宿主补。每个应用进这一页只请一次：宿主一次最多
  // 补 20 个，起不出来的它自己记着不再问，这里不用反复催。
  const askedNames = useRef<string | null>(null);
  const missingNames =
    Array.isArray(versions) && versions.some((v) => !v.name && (v.note.kind === "session" || v.note.kind === "none"));
  useEffect(() => {
    if (!missingNames || askedNames.current === app.id) return;
    askedNames.current = app.id;
    appNameVersions(app.id).catch(() => {});
  }, [missingNames, app.id]);
  if (versions === null) return <div className="app-tab-empty">{t("apps.loading")}</div>;
  if ("error" in versions) return <div className="app-tab-empty">{versions.error}</div>;
  if (versions.length === 0) return <div className="app-tab-empty">{t("apps.versionsNone")}</div>;

  const current = versions[0]?.id;
  const byId = new Map(versions.map((v) => [v.id, v]));
  /** 回退记录最终回到的那一版（回退的回退顺着找下去）。早先的回退没记版本号，找不到。 */
  const restoreTarget = (v: AppVersion): AppVersion | undefined => {
    let at: AppVersion | undefined = v;
    for (let i = 0; i < versions.length && at?.note.kind === "restore"; i++) {
      at = at.note.version ? byId.get(at.note.version) : undefined;
    }
    return at === v ? undefined : at;
  };
  /** 一版显示成什么：模型起的名字优先；回退说回到了哪一版；都没有按提交说明说。 */
  const labelOf = (v: AppVersion): string => {
    if (v.name) return v.name;
    const target = v.note.kind === "restore" ? restoreTarget(v) : undefined;
    if (target?.name) return t("apps.noteRestoreNamed", { name: target.name });
    return noteText(v.note);
  };
  const restore = (to: string, note: { tsMs: number; name: string | null; undo: string } | null) =>
    appRestore(app.id, to).then(
      () => {
        setRestored(note);
        onChanged();
        // 对话里的应用更新条、对话旁边的预览也要跟上。
        requestAppsReload();
        setGen((g) => g + 1);
      },
      (e: unknown) => onError(t("apps.restore"), e),
    );

  // 连着的同一天收成一组（列表本来就是新的在前）。
  const groups: { key: string; items: AppVersion[] }[] = [];
  for (const v of versions) {
    const key = dayKey(v.tsMs);
    const last = groups[groups.length - 1];
    if (last && last.key === key) last.items.push(v);
    else groups.push({ key, items: [v] });
  }
  const today = dayKey(Date.now());
  const yesterday = dayKey(Date.now() - DAY_MS);
  const label = (g: { key: string; items: AppVersion[] }) =>
    g.key === today
      ? t("apps.today")
      : g.key === yesterday
        ? t("apps.yesterday")
        : dayName.format(new Date(g.items[0]?.tsMs ?? 0));

  return (
    <div className="app-versions-tab">
      {restored ? (
        <AppNotice
          tone="info"
          actions={
            <button type="button" className="app-btn" onClick={() => void restore(restored.undo, null)}>
              {t("apps.undo")}
            </button>
          }
        >
          {restored.name
            ? t("apps.restoredNamed", { name: restored.name })
            : t("apps.restored", { time: when.format(new Date(restored.tsMs)) })}
        </AppNotice>
      ) : null}
      {groups.map((g, gi) => {
        // 默认：当前版本所在的那天（进来第一眼得看得到「当前」是哪一版）、今天、
        // 昨天展开，更早的收着。每一天的标题都是开关 —— 点开了要能再收回去。
        const open = folds.get(g.key) ?? (gi === 0 || g.key === today || g.key === yesterday);
        return (
          <section key={`${g.key}:${gi}`} className="app-version-day">
            <button
              type="button"
              className="app-version-day-head"
              aria-expanded={open}
              onClick={() => setFolds(new Map(folds).set(g.key, !open))}
            >
              <svg width="10" height="10" viewBox="0 0 16 16" fill="none" aria-hidden>
                <path d="M6 4l4 4-4 4" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
              </svg>
              {t("apps.versionDay", { day: label(g), n: g.items.length })}
            </button>
            {open ? (
              <div className="app-panel app-timeline">
                {g.items.map((v) => (
                  <div key={v.id} className={v.id === current ? "app-version-row current" : "app-version-row"}>
                    <span className="app-version-text">
                      <span className="app-version-msg">{labelOf(v)}</span>
                      <span className="app-version-when">{clock.format(new Date(v.tsMs))}</span>
                    </span>
                    {v.id === current ? (
                      <span className="app-chip">{t("apps.versionCurrent")}</span>
                    ) : (
                      <button
                        type="button"
                        className="app-btn"
                        onClick={() =>
                          void restore(
                            v.id,
                            current
                              ? { tsMs: v.tsMs, name: v.name ?? restoreTarget(v)?.name ?? null, undo: current }
                              : null,
                          )
                        }
                      >
                        {t("apps.restore")}
                      </button>
                    )}
                  </div>
                ))}
              </div>
            ) : null}
          </section>
        );
      })}
    </div>
  );
}

/* ── 管理（导出、删除） ─────────────────────────────── */

function ManageTab({
  app,
  onDelete,
  onError,
}: {
  app: AppInfo;
  onDelete: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  /** 刚导出到了哪里（给一句反馈，带「在访达中显示」）。 */
  const [exported, setExported] = useState<string | null>(null);
  useEffect(() => setExported(null), [app.id]);
  return (
    <div className="app-manage-tab">
      {host.nativePaths ? (
        <div className="app-panel">
          <div className="app-item">
            <span className="app-item-icon">
              <Glyph>
                <path d="M8 10V2.6M5.2 5.2L8 2.4l2.8 2.8M3 9.6v2.6a1.2 1.2 0 0 0 1.2 1.2h7.6a1.2 1.2 0 0 0 1.2-1.2V9.6" />
              </Glyph>
            </span>
            <div className="app-item-main">
              <div className="app-item-title">{t("apps.export")}</div>
              <div className="app-item-desc">{t("apps.exportHint")}</div>
              {exported ? (
                <div className="app-item-done" role="status">
                  {t("apps.exported")}
                  {host.openLocal ? (
                    <button type="button" className="app-link" onClick={() => void revealInFinder(exported).catch(() => {})}>
                      {t("apps.data.reveal")}
                    </button>
                  ) : null}
                </div>
              ) : null}
            </div>
            <div className="app-item-side">
              <button
                type="button"
                className="app-btn"
                onClick={() =>
                  void appExport(app.id, app.name).then(
                    (path) => path && setExported(path),
                    (e: unknown) => onError(t("apps.export"), e),
                  )
                }
              >
                {t("apps.export")}
              </button>
            </div>
          </div>
        </div>
      ) : null}
      <div className="app-panel danger">
        <div className="app-item">
          <span className="app-item-icon bad">
            <TrashIcon />
          </span>
          <div className="app-item-main">
            <div className="app-item-title">{t("apps.delete")}</div>
            <div className="app-item-desc">{t("apps.deleteBody")}</div>
          </div>
          <div className="app-item-side">
            <button type="button" className="app-btn danger" onClick={onDelete}>
              {t("apps.delete")}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
