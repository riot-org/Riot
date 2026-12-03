/**
 * 应用页（侧栏「应用」进入，主区整页）。产品约定见 docs/APPS_PRODUCT.md。
 *
 * 应用是从回答里的组件长成的小工具（宿主 apps.rs）：存下来、随时打开、
 * 让 agent 接着改。这页三种状态：
 *
 * - **应用库**：没选中应用时。卡片网格：封面、名称、说明、状态角标。点卡片
 *   **直接打开** —— 最常做的事不经过管理页。
 * - **运行**：整页给应用跑，顶栏：返回应用库、修改、刷新、详情。这台电脑还没
 *   确认过的应用（导入的、拷进来的）在这里先过确认页（见 AppConsent）。
 * - **详情**（见 AppDetail）：权限、后台服务、日志、数据、版本、导出 / 删除。
 *   从卡片菜单或运行页顶栏进，返回时回到来的地方。
 *
 * 「修改」去对话里改：这个应用上次在哪个对话里改的还记着就直接过去，没有就先
 * 问在哪里（见 AppDetail 的 EditButton / TargetPop）。App 切过去，抽屉里挂上这个
 * 应用的实时预览（见 AppRunner，工作台的 app 标签也用它），输入框里放好应用块。
 */

import { useEffect, useRef, useState } from "react";

import {
  type AppInfo,
  type AppPermChanges,
  type AppServerInfo,
  appExport,
  appFrameToken,
  appGet,
  appImport,
  appOpened,
  appPermAck,
  appPermNews,
  appPermissionSet,
  appRunning,
  appServerStart,
  appServerStatus,
  appsList,
  host,
  revealInFinder,
} from "../bridge";
import { dateTimeFormat, useT } from "../i18n";
import { editPlace } from "../lib/appBindings";
import {
  type OpenAppView,
  emitAppFix,
  emitAppMention,
  emitOpenApp,
  requestAppsReload,
  sameAppDir,
  useAppsVersion,
} from "../lib/appsBus";
import { emitWidgetPrompt } from "../lib/widgetPrompt";
import { AppConfirm } from "./AppConsent";
import {
  AppCover,
  AppDetail,
  type AppEditTarget,
  EditButton,
  type TargetChoices,
  TargetPop,
  useFixText,
} from "./AppDetail";
import { AppNotice, hasChanges, useChangesText, usePermLabel } from "./AppPermBits";
import { ContextMenu, type MenuState, SidebarReveal } from "./chrome";
import { BackIcon, PlusIcon } from "./icons";
import { Modal } from "./Modal";
import { type AppUseKey, WidgetFrame, WidgetPending, appFrameUrl } from "./Widget";

export type { AppEditTarget } from "./AppDetail";

const WHEN: Intl.DateTimeFormatOptions = {
  month: "numeric",
  day: "numeric",
  hour: "2-digit",
  minute: "2-digit",
};

/** 应用在哪里跑：应用页整页、对话旁边的抽屉、对话里的应用卡片（高度跟内容走）。 */
type Surface = "page" | "side" | "inline";

interface RunnerProps {
  app: AppInfo;
  surface: Surface;
  refreshKey: string | number;
  /** 手动刷新：变一次就重挂一次。 */
  force?: number;
  /** 应用里调了 sendPrompt（用户点了按钮，要把这句话交给 Riot）。 */
  onPrompt: (text: string) => void;
  /** 应用信息变了（信任了、打开了一项权限）：重新拉列表。 */
  onChanged: () => void;
  /** 「让 Riot 修」：把这段话（报错、日志末尾）带进对话的输入框。 */
  onFix: (text: string) => void;
  /** 去详情页的某一页。只有应用页整页运行时给；别处走总线去应用页。 */
  onDetail?: (view: OpenAppView) => void;
  /** 删除应用（确认页上的按钮）。只有应用页整页运行时给。 */
  onDelete?: () => void;
  onError?: (what: string, e: unknown) => void;
}

/**
 * 跑一个应用。这台电脑还没确认过的不跑（docs/APPS_PRODUCT.md §10.3）：应用页上
 * 是整页的确认页，对话旁边和对话里只是一行，点了去应用页确认。
 */
export function AppRunner(props: RunnerProps) {
  const { t } = useT();
  const { app, surface } = props;
  if (app.trusted) return <AppRunning {...props} />;
  if (surface === "page" && props.onDelete) {
    return (
      <AppConfirm
        app={app}
        onTrusted={props.onChanged}
        onDelete={props.onDelete}
        onError={props.onError ?? (() => {})}
      />
    );
  }
  return (
    <div className={surface === "inline" ? "app-inline-body" : "app-runner"}>
      <AppNotice
        tone="warn"
        actions={
          <button type="button" className="app-btn primary" onClick={() => emitOpenApp(app.id)}>
            {t("apps.perm.confirmGo")}
          </button>
        }
      >
        {t("apps.confirm.inline")}
      </AppNotice>
    </div>
  );
}

/**
 * 跑一个已信任的应用。源码按需重读：`refreshKey` 变了（agent 改了文件、回退了
 * 版本、手动刷新）就重新取一次，内容真变了才重挂 iframe —— 应用里的状态（滚动、
 * 输入）不会被一次无关的刷新清掉。`force` 变了无条件重挂。
 *
 * 应用上方可能有几条说明（docs/APPS_PRODUCT.md §8 的表）：后台服务起不来 /
 * 退出了、界面脚本报错、用到了被用户关掉的权限、权限在对话之外变了。出错的
 * 那几条都带「让 Riot 修」—— 出问题的地方就是修的入口。
 */
function AppRunning({ app, surface, refreshKey, force = 0, onPrompt, onChanged, onFix, onDetail }: RunnerProps) {
  const { t } = useT();
  const label = usePermLabel();
  const fixText = useFixText();
  const changesText = useChangesText();
  const [source, setSource] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [gen, setGen] = useState(0);
  const last = useRef<string | null>(null);
  /** 上一次取源码时应用包的修改时刻。`null` = 还没取过。 */
  const lastUpdated = useRef<number | null>(null);
  /** 上一次处理过的 force：它变了就是用户点了刷新（或回退了版本），不管内容变没变都重挂。 */
  const lastForce = useRef(force);
  /** 界面地址里的令牌。`undefined` = 还在要；null = 网页版没有。 */
  const [token, setToken] = useState<string | null | undefined>(undefined);
  const [server, setServer] = useState<AppServerInfo | null>(null);
  const [serverError, setServerError] = useState<string | null>(null);
  /** 界面脚本报的错。记着是哪一次挂载的：重挂之后旧的错就不算了。 */
  const [uiError, setUiError] = useState<{ gen: number; message: string } | null>(null);
  /** 应用想访问、但被用户在权限页关掉的域名。 */
  const [blocked, setBlocked] = useState<string[]>([]);
  /** 应用用了、但被用户在权限页关掉的能力（模型、通知、文件）。 */
  const [blockedKeys, setBlockedKeys] = useState<AppUseKey[]>([]);
  /** 「不再提示」点过的那几条（只管这一次打开）。 */
  const [muted, setMuted] = useState<ReadonlySet<"network" | "server" | "use">>(new Set());
  /** 权限在对话之外变了（用户还没看到过）。 */
  const [news, setNews] = useState<AppPermChanges | null>(null);
  const genRef = useRef(gen);
  genRef.current = gen;
  const inline = surface === "inline";
  const goDetail = (view: OpenAppView) => (onDetail ? onDetail(view) : emitOpenApp(app.id, view));

  useEffect(() => {
    setBlocked([]);
    setBlockedKeys([]);
    setMuted(new Set());
    // 记一下打开过（应用库按最近用过排）。失败无所谓。
    void appOpened(app.id).catch(() => {});
    let alive = true;
    // 只在打开这一下查：对话旁边的预览在 agent 改清单的那一轮里一直挂着，那一轮的
    // 权限变化由对话里的应用更新条说，不在这里抢着再说一遍。
    appPermNews(app.id).then(
      (n) => alive && setNews(hasChanges(n) ? n : null),
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [app.id]);

  useEffect(() => {
    let alive = true;
    appFrameToken(app.id).then(
      (tk) => alive && setToken(tk),
      () => alive && setToken(null),
    );
    return () => {
      alive = false;
    };
  }, [app.id]);

  // 有后台服务的应用：打开时、用户手动刷新时要求宿主起它。被用户关掉的宿主
  // 只回状态，下面有一条说明。
  //
  // 不跟 `refreshKey`：它是"盘上的文件可能变了"（agent 落盘、切回窗口、终端
  // 命令结束……），一天里要变很多次。跟着它起服务的话，用户在详情页点了
  // 「停止」、或者服务崩了正等人看日志，下一次信号就把它悄悄拉了起来。代码
  // 变了要重启是宿主的事（一轮结束存了版本时 `restart_if_running`，只重启
  // 本来在跑的）。
  const hasServer = app.server !== null;
  useEffect(() => {
    if (!hasServer) {
      setServer(null);
      setServerError(null);
      return;
    }
    let alive = true;
    appServerStart(app.id).then(
      (s) => {
        if (!alive) return;
        setServer(s);
        setServerError(null);
      },
      (e: unknown) => alive && setServerError(String(e)),
    );
    return () => {
      alive = false;
    };
  }, [app.id, hasServer, force]);

  // `refreshKey` 变了只看一眼状态（宿主那边可能刚重启过它、它可能刚退出），
  // 不起它。
  useEffect(() => {
    if (!hasServer) return;
    let alive = true;
    appServerStatus(app.id).then(
      (s) => alive && setServer(s),
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [app.id, hasServer, refreshKey]);

  const serverAct = (p: Promise<AppServerInfo>) =>
    p.then(
      (s) => {
        setServer(s);
        setServerError(null);
        setGen((g) => g + 1);
      },
      (e: unknown) => setServerError(String(e)),
    );

  useEffect(() => {
    let alive = true;
    const forced = force !== lastForce.current;
    lastForce.current = force;
    // 刷新 / 回退都要重新读源码：回退改的就是源码，光重挂 iframe 还是旧的。
    appGet(app.id).then(
      ([info, src]) => {
        if (!alive) return;
        setError(null);
        // 入口没变、包里别的文件变了（`app.js`、`style.css`）也要重挂：应用是
        // 多文件的，iframe 里跑着的是旧脚本。`updatedMs` 是整个包最晚的修改
        // 时刻（宿主 apps::content_mtime_ms）。
        const touched = lastUpdated.current !== null && info.updatedMs !== lastUpdated.current;
        lastUpdated.current = info.updatedMs;
        if (forced || touched || src !== last.current) {
          last.current = src;
          setSource(src);
          setGen((g) => g + 1);
        }
      },
      (e: unknown) => {
        if (alive) setError(String(e));
      },
    );
    return () => {
      alive = false;
    };
    // updatedMs：界面自己恢复了版本（对话里的「撤销这次修改」）时 refreshKey 不变，靠它跟上。
  }, [app.id, app.updatedMs, refreshKey, force]);

  if (app.missingSource) {
    return (
      <div className="app-runner-state">
        <span>{t("apps.missingSource")}</span>
        <button type="button" className="app-btn primary" onClick={() => goDetail({ detail: "versions" })}>
          {t("apps.missingSourceGo")}
        </button>
      </div>
    );
  }
  if (error) return <div className="app-runner-state">{error}</div>;
  if (source === null || token === undefined) return <div className="app-runner-state">{t("apps.loading")}</div>;

  const fix = (message: string, withLog: boolean) => void fixText(app, message, withLog).then(onFix);
  const logsButton = (
    <button type="button" className="app-btn" onClick={() => goDetail({ detail: "logs", logs: "server" })}>
      {t("apps.serverLog")}
    </button>
  );
  const restartButton = (
    <button type="button" className="app-btn" onClick={() => void serverAct(appServerStart(app.id))}>
      {t("apps.serverRetry")}
    </button>
  );
  const fixButton = (message: string, withLog: boolean) => (
    <button type="button" className="app-btn primary" onClick={() => fix(message, withLog)}>
      {t("apps.fix")}
    </button>
  );
  /** 打开被关掉的权限，然后重新拉列表（界面那份「能访问的域名」跟着变）。 */
  const turnOn = (keys: string[], then?: () => void) =>
    void Promise.all(keys.map((k) => appPermissionSet(app.id, k, true))).then(
      () => {
        onChanged();
        then?.();
      },
      () => {},
    );
  const mute = (what: "network" | "server" | "use") => setMuted((prev) => new Set(prev).add(what));

  const exited = server?.state === "exited" ? t("apps.serverExited", { code: server.code ?? "?" }) : null;
  const ui = uiError && uiError.gen === gen ? uiError.message : null;
  // 用户刚把它打开了的不再算。
  const stillBlocked = blocked.filter((h) => !app.domains.includes(h));
  const sep = t("transcript.listSep");
  return (
    <div className={inline ? "app-inline-body" : "app-runner"}>
      {serverError ? (
        <AppNotice
          tone="bad"
          actions={
            <>
              {logsButton}
              {restartButton}
              {fixButton(serverError, true)}
            </>
          }
        >
          {serverError}
        </AppNotice>
      ) : exited ? (
        <AppNotice
          tone="bad"
          actions={
            <>
              {logsButton}
              {restartButton}
              {fixButton(exited, true)}
            </>
          }
        >
          {exited}
        </AppNotice>
      ) : null}
      {ui ? (
        <AppNotice
          tone="bad"
          actions={
            <>
              <button type="button" className="app-btn" onClick={() => setGen((g) => g + 1)}>
                {t("apps.reload")}
              </button>
              {fixButton(ui, false)}
            </>
          }
        >
          {t("apps.error.ui", { message: ui })}
        </AppNotice>
      ) : null}
      {server?.state === "off" && !muted.has("server") ? (
        <AppNotice
          tone="warn"
          actions={
            <>
              <button type="button" className="app-btn" onClick={() => mute("server")}>
                {t("apps.notice.dismiss")}
              </button>
              <button
                type="button"
                className="app-btn primary"
                onClick={() => turnOn(["server"], () => void serverAct(appServerStart(app.id)))}
              >
                {t("apps.notice.turnOn")}
              </button>
            </>
          }
        >
          {t("apps.notice.off", { what: label({ kind: "server", target: null, key: "server" }) })}
        </AppNotice>
      ) : null}
      {stillBlocked.length && !muted.has("network") ? (
        <AppNotice
          tone="warn"
          actions={
            <>
              <button type="button" className="app-btn" onClick={() => mute("network")}>
                {t("apps.notice.dismiss")}
              </button>
              <button
                type="button"
                className="app-btn primary"
                onClick={() =>
                  turnOn(
                    stillBlocked.map((h) => `network:${h}`),
                    () => setGen((g) => g + 1),
                  )
                }
              >
                {t("apps.notice.turnOn")}
              </button>
            </>
          }
        >
          {t("apps.notice.off", {
            what: label({ kind: "network", target: stillBlocked.join(sep), key: "network" }),
          })}
        </AppNotice>
      ) : null}
      {blockedKeys.length && !muted.has("use") ? (
        <AppNotice
          tone="warn"
          actions={
            <>
              <button type="button" className="app-btn" onClick={() => mute("use")}>
                {t("apps.notice.dismiss")}
              </button>
              <button type="button" className="app-btn primary" onClick={() => turnOn(blockedKeys, () => setBlockedKeys([]))}>
                {t("apps.notice.turnOn")}
              </button>
            </>
          }
        >
          {t("apps.notice.off", {
            what: blockedKeys.map((k) => label({ kind: k, target: null, key: k })).join(sep),
          })}
        </AppNotice>
      ) : null}
      {news ? (
        <AppNotice
          tone="info"
          actions={
            <>
              <button
                type="button"
                className="app-btn"
                onClick={() => {
                  setNews(null);
                  void appPermAck(app.id).catch(() => {});
                  goDetail({ detail: "permissions" });
                }}
              >
                {t("apps.notice.viewPerms")}
              </button>
              <button
                type="button"
                className="app-btn primary"
                onClick={() => {
                  setNews(null);
                  void appPermAck(app.id).catch(() => {});
                }}
              >
                {t("apps.notice.ok")}
              </button>
            </>
          }
        >
          {t("apps.notice.changed", { changes: changesText(news) })}
        </AppNotice>
      ) : null}
      <WidgetFrame
        key={`${app.id}:${gen}`}
        kind="html"
        src={appFrameUrl(app.id, token)}
        source={source}
        fill={!inline}
        app={{
          id: app.id,
          name: app.name,
          domains: app.domains,
          declared: app.declaredDomains,
          onPrompt,
          onBlocked: (h) => setBlocked((prev) => (prev.includes(h) ? prev : [...prev, h])),
          onBlockedKey: (k) => setBlockedKeys((prev) => (prev.includes(k) ? prev : [...prev, k])),
          onError: (message) => setUiError({ gen: genRef.current, message }),
        }}
      />
    </div>
  );
}

/** 办过的最后一次「去看详情的某一页」请求（见 AppsPage 的 requested）。跨挂载记着。 */
let handledRequest = 0;

/** 详情页开着：是哪个应用的、从哪来的（返回时回哪）、停在哪一页。 */
interface DetailView {
  id: string;
  from: "gallery" | "run";
  view?: OpenAppView & { editing?: boolean };
}

export function AppsPage({
  apps,
  selected,
  requested,
  onSelect,
  onCreate,
  onEdit,
  onDelete,
  onChanged,
  onImported,
  onError,
  refreshKey,
  sidebarOpen,
  onToggleSidebar,
  projects,
  sessions,
  defaultRoot,
  providers,
  defaultModel,
}: TargetChoices & {
  apps: AppInfo[];
  /** 选中的应用（运行或详情）。null = 应用库。 */
  selected: string | null;
  /**
   * 别处（对话旁边、对话里的应用）要求看这个应用详情的某一页。`seq` 每次
   * 请求都变：同一页连着请求两次也算数。
   */
  requested: { id: string; view: OpenAppView; seq: number } | null;
  onSelect: (id: string | null) => void;
  /** 新建一个应用，在选定的对话里把它做出来。 */
  onCreate: (target: AppEditTarget) => void;
  /**
   * 在选定的对话里接着做。`text` 是要带进输入框的话：应用里 sendPrompt 的那句、
   * 「让 Riot 修」的报错。
   */
  onEdit: (app: AppInfo, target: AppEditTarget, text?: string) => void;
  onDelete: (app: AppInfo) => void;
  /** 应用信息变了（改名、回退、权限），重新拉列表。 */
  onChanged: () => void;
  /** 导入了一个应用：拉列表、打开它（先过确认页）。 */
  onImported: (app: AppInfo) => void;
  /** 操作失败（`what` 是哪个操作）。 */
  onError: (what: string, e: unknown) => void;
  refreshKey: string | number;
  sidebarOpen: boolean;
  onToggleSidebar: () => void;
}) {
  const app = selected ? (apps.find((a) => a.id === selected) ?? null) : null;
  const choices: TargetChoices = { projects, sessions, defaultRoot, providers, defaultModel };
  const [detail, setDetail] = useState<DetailView | null>(null);
  const seq = requested?.seq;
  useEffect(() => {
    // 一次请求只办一次。应用页切走再回来会重新挂载，而那次请求还留在 App 那里 ——
    // 不记着办过的话，回来又把那一页打开一遍。
    if (!requested || requested.seq === handledRequest) return;
    handledRequest = requested.seq;
    setDetail({ id: requested.id, from: "run", view: requested.view });
    // 只认新的一次请求（seq），不跟着对象身份跑。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [seq]);

  if (app && detail?.id === app.id) {
    return (
      <AppDetail
        // 换一页进来（查看日志 → 查看权限）要落在新的那一页上。
        key={`${app.id}:${detail.view?.detail ?? ""}:${detail.view?.logs ?? ""}`}
        app={app}
        choices={choices}
        refreshKey={refreshKey}
        {...(detail.view ? { view: detail.view } : {})}
        sidebarOpen={sidebarOpen}
        onToggleSidebar={onToggleSidebar}
        onBack={() => {
          setDetail(null);
          if (detail.from === "gallery") onSelect(null);
        }}
        onRun={() => setDetail(null)}
        onEdit={(target, text) => onEdit(app, target, text)}
        onDelete={() => onDelete(app)}
        onChanged={onChanged}
        onError={onError}
      />
    );
  }
  if (app) {
    return (
      <AppRunPage
        app={app}
        choices={choices}
        refreshKey={refreshKey}
        sidebarOpen={sidebarOpen}
        onToggleSidebar={onToggleSidebar}
        onBack={() => onSelect(null)}
        onDetail={(view) => setDetail({ id: app.id, from: "run", view })}
        onEdit={(target, text) => onEdit(app, target, text)}
        onDelete={() => onDelete(app)}
        onChanged={onChanged}
        onError={onError}
      />
    );
  }
  return (
    <AppGallery
      apps={apps}
      choices={choices}
      refreshKey={refreshKey}
      sidebarOpen={sidebarOpen}
      onToggleSidebar={onToggleSidebar}
      onOpen={(id) => {
        setDetail(null);
        onSelect(id);
      }}
      onDetail={(id, view) => {
        setDetail({ id, from: "gallery", ...(view ? { view } : {}) });
        onSelect(id);
      }}
      onEdit={onEdit}
      onDelete={onDelete}
      onCreate={onCreate}
      onImported={onImported}
      onError={onError}
    />
  );
}

/** 应用库：卡片网格。点卡片直接打开；管理的事在卡片菜单里。 */
function AppGallery({
  apps,
  choices,
  refreshKey,
  sidebarOpen,
  onToggleSidebar,
  onOpen,
  onDetail,
  onEdit,
  onDelete,
  onCreate,
  onImported,
  onError,
}: {
  apps: AppInfo[];
  choices: TargetChoices;
  refreshKey: string | number;
  sidebarOpen: boolean;
  onToggleSidebar: () => void;
  /** 打开（运行）。 */
  onOpen: (id: string) => void;
  /** 去详情页。`view.editing`：进去就把「在哪里修改」展开。 */
  onDetail: (id: string, view?: OpenAppView & { editing?: boolean }) => void;
  onEdit: (app: AppInfo, target: AppEditTarget) => void;
  onDelete: (app: AppInfo) => void;
  onCreate: (target: AppEditTarget) => void;
  onImported: (app: AppInfo) => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const [query, setQuery] = useState("");
  const [creating, setCreating] = useState(false);
  const [running, setRunning] = useState<Set<string>>(new Set());
  const [menu, setMenu] = useState<MenuState | null>(null);
  /** 刚从卡片菜单导出了哪个应用、存到了哪里（给一句反馈）。 */
  const [exported, setExported] = useState<{ name: string; path: string } | null>(null);
  const when = dateTimeFormat(WHEN);
  useEffect(() => {
    let alive = true;
    appRunning().then(
      (ids) => alive && setRunning(new Set(ids)),
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [refreshKey, apps]);

  /** 卡片菜单（「⋯」和右键）：管理的事都在这里，不占打开的路。 */
  const openMenu = (a: AppInfo, x: number, y: number) => {
    const place = choices.sessions.find((s) => s.id === editPlace(a.id));
    setMenu({
      x,
      y,
      entries: [
        {
          label: t("apps.edit"),
          ...(place ? { hint: t("apps.editIn", { title: place.title ?? t("schedules.newSession") }) } : {}),
          // 上次在哪个对话里改的还记着就直接过去；没有就去详情页，把「在哪里修改」展开。
          action: () => (place ? onEdit(a, { kind: "session", id: place.id }) : onDetail(a.id, { editing: true })),
        },
        { label: t("apps.detail"), action: () => onDetail(a.id) },
        ...(host.nativePaths
          ? [
              {
                label: t("apps.export"),
                action: () =>
                  void appExport(a.id, a.name).then(
                    (path) => path && setExported({ name: a.name, path }),
                    (e: unknown) => onError(t("apps.export"), e),
                  ),
              },
            ]
          : []),
        { label: t("apps.deleteShort"), danger: true, action: () => onDelete(a) },
      ],
    });
  };

  const q = query.trim().toLowerCase();
  const shown = q
    ? apps.filter((a) => a.name.toLowerCase().includes(q) || a.description.toLowerCase().includes(q))
    : apps;
  return (
    <div className="apps-page sched-page">
      <div className="sp-main-col">
        <div className="sp-chrome" data-tauri-drag-region>
          <SidebarReveal visible={!sidebarOpen} onToggle={onToggleSidebar} />
        </div>
        <div className="sp-scroll">
          <div className="sp-inner app-gallery-inner">
            <div className="sp-head">
              <h2>{t("apps.title")}</h2>
              <p className="sp-sub">{t("apps.subtitle")}</p>
            </div>
            <div className="sp-bar">
              <input
                className="sp-search"
                type="search"
                placeholder={t("apps.search")}
                value={query}
                onChange={(e) => setQuery(e.currentTarget.value)}
              />
              <div className="sp-actions app-bar-menu">
                {host.nativePaths ? (
                  <button
                    className="sp-clear"
                    title={t("apps.importHint")}
                    onClick={() =>
                      void appImport().then(
                        (a) => a && onImported(a),
                        (e: unknown) => onError(t("apps.import"), e),
                      )
                    }
                  >
                    {t("apps.import")}
                  </button>
                ) : null}
                {/* 先问在哪里做，选好了才建：取消的话盘上不留一个空壳应用。 */}
                <button className="sp-create" aria-expanded={creating} onClick={() => setCreating(!creating)}>
                  <PlusIcon />
                  {t("apps.create")}
                </button>
                {creating ? (
                  <TargetPop
                    {...choices}
                    ask={false}
                    create
                    onClose={() => setCreating(false)}
                    onGo={(target) => {
                      setCreating(false);
                      onCreate(target);
                    }}
                  />
                ) : null}
              </div>
            </div>
            {exported ? (
              <AppNotice
                tone="info"
                actions={
                  <>
                    {host.openLocal ? (
                      <button
                        type="button"
                        className="app-btn"
                        onClick={() => void revealInFinder(exported.path).catch(() => {})}
                      >
                        {t("apps.data.reveal")}
                      </button>
                    ) : null}
                    <button type="button" className="app-btn" onClick={() => setExported(null)}>
                      {t("apps.notice.ok")}
                    </button>
                  </>
                }
              >
                {t("apps.exportedNamed", { name: exported.name })}
              </AppNotice>
            ) : null}
            {apps.length === 0 ? (
              <div className="app-empty">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
                  <rect x="3.5" y="3.5" width="7" height="7" rx="2" />
                  <rect x="13.5" y="3.5" width="7" height="7" rx="2" />
                  <rect x="3.5" y="13.5" width="7" height="7" rx="2" />
                  <path d="M17 14v6M14 17h6" strokeLinecap="round" />
                </svg>
                {t("apps.empty")}
              </div>
            ) : shown.length === 0 ? (
              <div className="sp-empty">{t("apps.noMatch")}</div>
            ) : (
              <div className="app-grid">
                {shown.map((a) => (
                  // 卡片里还有一个「⋯」按钮，所以卡片本身不能是 <button>（按钮不能套按钮）。
                  <div
                    key={a.id}
                    className="app-card"
                    role="button"
                    tabIndex={0}
                    onClick={() => onOpen(a.id)}
                    onKeyDown={(e) => {
                      if (e.target !== e.currentTarget) return;
                      if (e.key === "Enter" || e.key === " ") {
                        e.preventDefault();
                        onOpen(a.id);
                      }
                    }}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      openMenu(a, e.clientX, e.clientY);
                    }}
                  >
                    <AppCover app={a} className="app-card-cover" />
                    <button
                      type="button"
                      className="app-card-more"
                      title={t("apps.more")}
                      aria-label={t("apps.more")}
                      aria-haspopup="menu"
                      onClick={(e) => {
                        e.stopPropagation();
                        const r = e.currentTarget.getBoundingClientRect();
                        openMenu(a, r.left, r.bottom + 4);
                      }}
                    >
                      <svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden>
                        <circle cx="3.5" cy="8" r="1.3" />
                        <circle cx="8" cy="8" r="1.3" />
                        <circle cx="12.5" cy="8" r="1.3" />
                      </svg>
                    </button>
                    <span className="app-card-body">
                      <span className="app-card-name">{a.name}</span>
                      <span className={a.description ? "app-card-desc" : "app-card-desc empty"}>
                        {a.description || t("apps.describeEmpty")}
                      </span>
                      <span className="app-card-foot">
                        {running.has(a.id) ? <span className="app-state ok">{t("apps.badge.running")}</span> : null}
                        {a.trusted ? null : <span className="app-chip warn">{t("apps.badge.pending")}</span>}
                        {a.missingSource ? <span className="app-chip bad">{t("apps.badge.broken")}</span> : null}
                        <span className="app-card-when">{when.format(new Date(a.updatedMs))}</span>
                      </span>
                    </span>
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>
      </div>
      {menu ? <ContextMenu menu={menu} onClose={() => setMenu(null)} /> : null}
    </div>
  );
}

/** 运行：整页给应用跑。顶栏：返回应用库、名称、修改、刷新、详情。 */
function AppRunPage({
  app,
  choices,
  refreshKey,
  sidebarOpen,
  onToggleSidebar,
  onBack,
  onDetail,
  onEdit,
  onDelete,
  onChanged,
  onError,
}: {
  app: AppInfo;
  choices: TargetChoices;
  refreshKey: string | number;
  sidebarOpen: boolean;
  onToggleSidebar: () => void;
  /** 回应用库。 */
  onBack: () => void;
  onDetail: (view: OpenAppView) => void;
  onEdit: (target: AppEditTarget, text?: string) => void;
  onDelete: () => void;
  onChanged: () => void;
  onError: (what: string, e: unknown) => void;
}) {
  const { t } = useT();
  const [force, setForce] = useState(0);
  /**
   * 「在哪里」弹层开着没有。`text` 是选好之后要带进输入框的话；`ask` = 这句话是
   * 应用里 sendPrompt 带过来的（问的是"发到哪个对话"，不是"在哪里修改"）。
   */
  const [editing, setEditing] = useState<{ text?: string; ask?: boolean } | null>(null);
  const place = choices.sessions.find((s) => s.id === editPlace(app.id));
  return (
    <div className="apps-page running">
      <div className="sp-chrome app-bar" data-tauri-drag-region>
        <SidebarReveal visible={!sidebarOpen} onToggle={onToggleSidebar} />
        <button type="button" className="app-bar-back" onClick={onBack} title={t("apps.back")}>
          <BackIcon />
          {t("apps.title")}
        </button>
        <span className="app-bar-title">{app.name}</span>
        <span className="app-bar-spacer" data-tauri-drag-region />
        <div className="app-bar-menu">
          <EditButton
            app={app}
            sessions={choices.sessions}
            variant="bar"
            expanded={!!editing}
            onGo={(target) => onEdit(target)}
            onChoose={() => setEditing(editing ? null : {})}
          />
          {editing ? (
            <TargetPop
              {...choices}
              ask={editing.ask === true}
              // 应用里点了「发给 Riot」：默认发到这个应用上次修改用的对话。别的情况
              // （在别处修改、第一次修改）默认开一个新对话。
              preferSession={editing.ask && place ? place.id : null}
              onClose={() => setEditing(null)}
              onGo={(target) => {
                const text = editing.text;
                setEditing(null);
                onEdit(target, text);
              }}
            />
          ) : null}
        </div>
        <button type="button" className="app-bar-btn" onClick={() => setForce((n) => n + 1)}>
          {t("apps.reload")}
        </button>
        <button type="button" className="app-bar-btn" onClick={() => onDetail({})}>
          {t("apps.detail")}
        </button>
      </div>
      <AppRunner
        app={app}
        surface="page"
        refreshKey={refreshKey}
        force={force}
        // 应用页不在任何对话里：点了 sendPrompt 先问发到哪个对话。
        onPrompt={(text) => setEditing({ text, ask: true })}
        onChanged={onChanged}
        // 让 Riot 修：这个应用上次在哪个对话里改的还记着就直接过去，没有先问在哪里。
        onFix={(text) => (place ? onEdit({ kind: "session", id: place.id }, text) : setEditing({ text }))}
        onDetail={onDetail}
        onDelete={onDelete}
        onError={onError}
      />
    </div>
  );
}

/**
 * 挑一个应用挂到当前对话旁边（工作台「+」菜单 / 空状态里的「全部应用…」）。
 * 菜单里只放得下最近几个，应用多了得能搜；改名、删除、看版本去应用页
 * （「管理应用」）。
 */
export function AppPickDialog({
  apps,
  editingId,
  onPick,
  onManage,
  onClose,
}: {
  apps: AppInfo[];
  /** 这个对话在改的应用，标出来。 */
  editingId: string | null;
  onPick: (app: AppInfo) => void;
  /** 去应用页（改名、删除、版本、新建）。 */
  onManage: () => void;
  onClose: () => void;
}) {
  const { t } = useT();
  const [q, setQ] = useState("");
  const needle = q.trim().toLowerCase();
  const shown = needle
    ? apps.filter((a) => a.name.toLowerCase().includes(needle) || a.description.toLowerCase().includes(needle))
    : apps;
  return (
    <Modal className="app-picker" label={t("apps.pickTitle")} portal onClose={onClose}>
      <div className="app-picker-head">
        <span>{t("apps.pickTitle")}</span>
        <button type="button" className="app-picker-manage" onClick={onManage}>
          {t("apps.manage")}
        </button>
      </div>
      <input
        className="sp-search"
        type="search"
        autoFocus
        placeholder={t("apps.search")}
        value={q}
        onChange={(e) => setQ(e.currentTarget.value)}
        onKeyDown={(e) => {
          const first = shown[0];
          if (e.key === "Enter" && !e.nativeEvent.isComposing && first) onPick(first);
        }}
      />
      <div className="app-picker-list">
        {shown.length === 0 ? (
          <div className="sp-empty">{apps.length === 0 ? t("apps.empty") : t("apps.noMatch")}</div>
        ) : (
          shown.map((a) => (
            <button type="button" key={a.id} className="app-row" onClick={() => onPick(a)}>
              <span className="app-row-name">{a.name}</span>
              {a.description ? <span className="app-row-desc">{a.description}</span> : null}
              <span className="app-row-when">{a.id === editingId ? t("apps.editingHint") : null}</span>
            </button>
          ))
        )}
      </div>
    </Modal>
  );
}

/**
 * 对话里的 ```app 围栏：就地跑一个应用（内容是应用目录，也认应用 id）。
 *
 * 模型要"给用户看看这个应用"时写它 —— 应用离开 Riot 没有主题变量、没有
 * riot.* 接口，拿浏览器开 file:// 只会画错。这里和应用页跑的是同一个东西：
 * 同一份源码、同一份存储、同一份权限。标题条上「在旁边打开」把它挂到工作台，
 * 记下这个对话在用它。
 *
 * 应用里点了 sendPrompt：和对话里的组件一样，作为这个对话的下一条消息发出。
 * 出错了点「让 Riot 修」：应用块和报错填进这个对话的输入框（不发送）。
 */
export function AppInline({ target, open, sessionId }: { target: string; open: boolean; sessionId: string }) {
  const { t } = useT();
  const [apps, setApps] = useState<AppInfo[] | null>(null);
  const want = target.trim();
  // 应用可能被改了（这一轮 agent 刚改完、改了名）：跟着重读。
  const version = useAppsVersion();
  useEffect(() => {
    if (open) return;
    let alive = true;
    appsList().then(
      (a) => alive && setApps(a),
      () => alive && setApps([]),
    );
    return () => {
      alive = false;
    };
  }, [open, want, version]);
  if (open) return <WidgetPending lines={1} />;
  if (apps === null) return null;
  const app = apps.find((a) => a.id === want || sameAppDir(a.dir, want));
  if (!app) {
    return (
      <div className="codeblock">
        <div className="codeblock-bar">
          <span className="codeblock-lang">{t("apps.appHint")}</span>
        </div>
        <div className="app-inline-missing">{t("apps.notFound", { target: want })}</div>
      </div>
    );
  }
  return (
    <div className="codeblock widget-block is-rendered app-inline">
      <div className="codeblock-bar">
        <span className="codeblock-lang">
          {t("apps.appHint")} · {app.name}
        </span>
        <span className="codeblock-actions">
          {sessionId ? (
            <button type="button" className="codeblock-copy" onClick={() => emitAppMention(sessionId, app.dir)}>
              {t("apps.openBeside")}
            </button>
          ) : null}
        </span>
      </div>
      <AppRunner
        app={app}
        surface="inline"
        refreshKey={version}
        onPrompt={emitWidgetPrompt}
        onChanged={requestAppsReload}
        onFix={(text) => emitAppFix({ dir: app.dir, name: app.name }, text)}
      />
    </div>
  );
}
