import { useEffect, useState } from "react";

import type { RunState } from "../app/useRunStates";

import {
  type BackgroundTaskView,
  type FileChange,
  getConfig,
  mcpStatus,
  memoryList,
  projectRootOf,
  renderUiText,
  type RepoStatus,
  revealInFinder,
  type SessionInfo,
  sessionChanges,
  subscribeConfigChanges,
  type TermSummary,
  termList,
  termWrite,
} from "../bridge";
import { openAgentTerminal, useRunningAgentTerminals } from "../lib/agentTerminals";
import { openSubagent } from "../lib/subagentLink";
import { useTimedFlag } from "../hooks/useTimedFlag";
import { useT } from "../i18n";
import { revealInFileManagerLabel } from "../lib/platform";
import { basename, parentOf, tildify } from "../pathDisplay";
import { showChanges } from "./GitChangesPanel";
import {
  BranchIcon,
  CopiedCheck,
  CopyIcon,
  DiffIcon,
  FolderIcon,
  ForkIcon,
  PencilIcon,
  StopIcon,
  TerminalIcon,
  TrashIcon,
} from "./icons";
import { kindLabel, statusLabel } from "./TaskPanel";
import type { SettingsTab } from "./Settings";

/**
 * 「环境」栏：对话右边常驻的一栏，顶栏设置左边的按钮开合（照 Claude 桌面版
 * 的 Environment）。挤窄对话而不是浮在上面 —— 盖住的正好是对话每行的末尾。
 * 也不进右侧工作台：工作台是干活的地方（浏览器、文件、改动），环境是边聊边
 * 瞄一眼的信息，两样同时开着很常见。
 */
export function EnvSide({
  open,
  present,
  swap,
  session,
  run,
  repo,
  refreshKey,
  envRev,
  onOpenSettings,
  onOpenSessionSettings,
}: {
  open: boolean;
  /** 还在画面上（含收起动画）。动画播完再卸载内部 EnvPanel。 */
  present: boolean;
  /** 正在和工作台抽屉换场：只淡入淡出，不横滑。 */
  swap: boolean;
  session: SessionInfo | null;
  /** 后台任务、排队插话（Chat 上报，见 useRunStates）。还没上报过是 undefined。 */
  run: RunState | undefined;
  /** App 给顶栏读的那份仓库状态（见 useRepoStatus），这里不再另跑一次 git status。 */
  repo: RepoStatus | null | undefined;
  refreshKey: number;
  /** 关设置页时 App 推它：记忆、MCP、服务方名重读。 */
  envRev: number;
  onOpenSettings: (tab: SettingsTab) => void;
  /** 打开会话设置（Python 环境那一行）。 */
  onOpenSessionSettings: () => void;
}) {
  const { t } = useT();
  return (
    <>
      {/* 占位槽：停靠展开时占 300px 把对话挤窄，收起或悬浮时缩到 0。与右侧抽屉走
          同一条 --dur-panel 曲线，对话列宽度单调过渡，不先挤窄再弹回。 */}
      <div className="env-slot" data-open={open ? "" : undefined} aria-hidden />
      <aside
        className="env-side"
        data-open={open ? "" : undefined}
        data-swap={swap ? "" : undefined}
        aria-label={t("app.topbar.env")}
        aria-hidden={!open}
      >
        {present && session ? (
          <EnvPanel
            session={session}
            run={run}
            repo={repo}
            refreshKey={refreshKey}
            envRev={envRev}
            onOpenSettings={onOpenSettings}
            onOpenSessionSettings={onOpenSessionSettings}
          />
        ) : null}
      </aside>
    </>
  );
}

/** 一直卡在 connecting 的 MCP 服务器，最多再轮询几次（每次隔 1.5s）。 */
const MCP_POLL_MAX = 20;

/** 模块级快照缓存：开关环境栏或切回看过的会话时首帧就有数，不闪、不顶跳。 */
const changesCache = new Map<string, FileChange[]>();
const memoriesCache = new Map<string, number>();
const namesCache = new Map<string, { provider: string; model: string }>();
let mcpCache: { connected: number; total: number } | null = null;

/**
 * 「环境」的内容：这个会话跑在什么环境里，一页看全（照 Claude 桌面版的
 * Environment）。
 *
 * 只放**这个会话**的东西：项目、分支、worktree、模型、记忆、MCP，加上两份
 * 改动的规模。远程访问是全局设置、权限档顶栏已经有，都不放 —— 放进来会被
 * 当成"只对这个会话生效"。每一行能点的都直达管它的地方（访达、设置页、
 * 改动面板），这页自己不改任何东西。
 */
export function EnvPanel({
  session,
  run,
  repo,
  refreshKey,
  envRev,
  onOpenSettings,
  onOpenSessionSettings,
}: {
  session: SessionInfo;
  run?: RunState | undefined;
  /** 仓库状态。undefined = 还没读到，null = 不是 git 仓库。 */
  repo: RepoStatus | null | undefined;
  /** 轮次结束、编辑落盘时外层递增：会话改动数、后台终端跟着刷新。 */
  refreshKey: number;
  /** 关设置页时外层递增：记忆、MCP、服务方名重读。 */
  envRev: number;
  onOpenSettings: (tab: SettingsTab) => void;
  onOpenSessionSettings: () => void;
}) {
  const { t } = useT();
  const projectRoot = projectRootOf(session);
  const worktree = session.forkedFrom?.worktree ?? null;
  const nameKey = `${session.provider}\0${session.model}`;

  const [changesEntry, setChangesEntry] = useState<{
    id: string;
    value: FileChange[] | null | undefined;
  }>(() => ({
    id: session.id,
    value: changesCache.get(session.id),
  }));
  const [memoriesEntry, setMemoriesEntry] = useState<{
    root: string;
    value: number | null;
  }>(() => ({
    root: projectRoot,
    value: memoriesCache.get(projectRoot) ?? null,
  }));
  const [mcp, setMcp] = useState<{ connected: number; total: number } | null>(() => mcpCache);
  const [copied, flashCopied] = useTimedFlag(false, 1500);
  /** 服务方和模型的显示名。会话里存的是 id（自定义服务方是一串随机字符）。 */
  const [namesEntry, setNamesEntry] = useState<{
    key: string;
    value: { provider: string; model: string } | null;
  }>(() => ({
    key: nameKey,
    value: namesCache.get(nameKey) ?? null,
  }));
  const [configRev, setConfigRev] = useState(0);

  const changes =
    changesEntry.id === session.id ? changesEntry.value : changesCache.get(session.id);
  const memories =
    memoriesEntry.root === projectRoot
      ? memoriesEntry.value
      : (memoriesCache.get(projectRoot) ?? null);
  const names =
    namesEntry.key === nameKey ? namesEntry.value : (namesCache.get(nameKey) ?? null);

  // 配置变了（设置页切 MCP 开关、agent 调 ReloadConfig、远程改配置）立刻重读。
  useEffect(() => subscribeConfigChanges(() => setConfigRev((n) => n + 1)), []);

  useEffect(() => {
    let alive = true;
    getConfig().then(
      (c) => {
        if (!alive) return;
        const p = c.config.providers.find((x) => x.id === session.provider);
        const m = p?.models.find((x) => x.id === session.model);
        const next = { provider: p?.name || session.provider, model: m?.name?.trim() || session.model };
        namesCache.set(nameKey, next);
        setNamesEntry({ key: nameKey, value: next });
      },
      () => alive && setNamesEntry({ key: nameKey, value: null }),
    );
    return () => {
      alive = false;
    };
  }, [session.provider, session.model, nameKey, envRev, configRev]);

  useEffect(() => {
    let alive = true;
    sessionChanges(session.id).then(
      (c) => {
        changesCache.set(session.id, c);
        if (alive) setChangesEntry({ id: session.id, value: c });
      },
      () => alive && setChangesEntry({ id: session.id, value: null }),
    );
    return () => {
      alive = false;
    };
  }, [session.id, refreshKey]);

  // 记忆：模型只在轮次里写记忆，所以轮次开始、结束各读一次就够（busy 翻转），
  // 不跟每次编辑落盘的 refreshKey 走。设置页里删改的由 envRev 兜住。
  useEffect(() => {
    let alive = true;
    memoryList(projectRoot).then(
      (o) => {
        if (!alive) return;
        const cur = o.projects.find((p) => p.key === o.currentKey);
        const count = cur?.notes.length ?? 0;
        memoriesCache.set(projectRoot, count);
        setMemoriesEntry({ root: projectRoot, value: count });
      },
      () => alive && setMemoriesEntry({ root: projectRoot, value: null }),
    );
    return () => {
      alive = false;
    };
  }, [projectRoot, envRev, session.busy]);

  useEffect(() => {
    let alive = true;
    let pollTimer: number | null = null;
    let polls = 0;
    // MCP 启停和握手是异步的：如果还有服务器在 connecting，隔 1.5s 再查一次，
    // 全部落定后停。一直卡在 connecting 的服务器最多再查 MCP_POLL_MAX 次，
    // 不让环境栏开着就无限轮询；之后靠配置变化、关设置页再读。
    const pullMcp = () => {
      mcpStatus().then(
        (list) => {
          if (!alive) return;
          const next = { connected: list.filter((s) => s.state === "connected").length, total: list.length };
          mcpCache = next;
          setMcp(next);
          if (list.some((s) => s.state === "connecting") && polls < MCP_POLL_MAX) {
            polls += 1;
            pollTimer = window.setTimeout(pullMcp, 1500);
          }
        },
        () => alive && setMcp(null),
      );
    };
    pullMcp();
    return () => {
      alive = false;
      if (pollTimer !== null) window.clearTimeout(pollTimer);
    };
  }, [envRev, configRev]);

  const sessionTotal = changes?.reduce(
    (acc, c) => ({ added: acc.added + c.added, removed: acc.removed + c.removed }),
    { added: 0, removed: 0 },
  );

  const branchSub = (() => {
    if (!repo) return null;
    if (!repo.upstream) return t("panels.env.noUpstream");
    if (repo.ahead && repo.behind) {
      return t("panels.env.aheadBehind", { upstream: repo.upstream, ahead: repo.ahead, behind: repo.behind });
    }
    if (repo.ahead) return t("panels.env.ahead", { upstream: repo.upstream, count: repo.ahead });
    if (repo.behind) return t("panels.env.behind", { upstream: repo.upstream, count: repo.behind });
    return t("panels.env.synced", { upstream: repo.upstream });
  })();

  const copyBranch = () => {
    if (!repo?.branch) return;
    void navigator.clipboard.writeText(repo.branch).then(() => flashCopied(true));
  };

  return (
    <div className="env-panel">
      <div className="env-section-title">{t("panels.env.environment")}</div>

      <button
        type="button"
        className="env-row"
        onClick={() => void revealInFinder(projectRoot)}
        title={`${revealInFileManagerLabel()}\n${projectRoot}`}
      >
        <span className="env-row-icon">
          <FolderIcon />
        </span>
        <span className="env-row-main">
          {basename(projectRoot)}
          <span className="env-row-dim"> · {tildify(parentOf(projectRoot))}</span>
        </span>
      </button>

      <div className="env-row">
        <span className="env-row-icon">
          <BranchIcon size={14} />
        </span>
        {repo === undefined ? (
          <span className="env-row-main env-row-dim">{t("panels.env.reading")}</span>
        ) : repo === null ? (
          <span className="env-row-main env-row-dim">{t("panels.env.notRepo")}</span>
        ) : (
          <>
            <span className="env-row-main">
              <span className="env-mono">{repo.branch ?? t("panels.env.detached")}</span>
              {branchSub ? <span className="env-row-sub">{branchSub}</span> : null}
            </span>
            {repo.branch ? (
              <button
                type="button"
                className={copied ? "env-row-action done" : "env-row-action"}
                onClick={copyBranch}
                title={copied ? t("panels.env.copied") : t("panels.env.copyBranch")}
                aria-label={t("panels.env.copyBranch")}
              >
                {copied ? <CopiedCheck /> : <CopyIcon />}
              </button>
            ) : null}
          </>
        )}
      </div>

      {/* 不是仓库（或还在读取）时不显示 worktree 行，避免「主工作区」闪一下又收起。 */}
      {!repo ? null : (
        <div className="env-row" title={worktree ? worktree.path : undefined}>
          <span className="env-row-icon">
            <ForkIcon />
          </span>
          <span className="env-row-main">
            {worktree ? (
              <>
                {t("panels.env.worktree")}
                <span className="env-row-sub">{tildify(worktree.path)}</span>
              </>
            ) : (
              <span className="env-row-dim">{t("panels.env.mainWorkspace")}</span>
            )}
          </span>
        </div>
      )}

      <div className="env-row">
        <span className="env-row-icon">
          <ModelIcon />
        </span>
        <span className="env-row-main">
          <span className="env-mono">{names?.model ?? session.model}</span>
          <span className="env-row-dim"> · {names?.provider ?? session.provider}</span>
        </span>
      </div>

      {/* Python 虚拟环境：会话设置里配的，bash 里的 python / pip 落在这里。
          项目里的写相对路径（.venv），项目外的写 ~ 开头的全路径。 */}
      <button
        type="button"
        className="env-row"
        onClick={onOpenSessionSettings}
        title={session.pythonVenv ?? t("panels.env.pythonDefault")}
      >
        <span className="env-row-icon">
          <PythonIcon />
        </span>
        <span className="env-row-main">
          {t("panels.env.python")}
          {session.pythonVenv ? (
            <span className="env-row-sub env-mono">{venvLabel(session.pythonVenv, session.root)}</span>
          ) : null}
        </span>
        {session.pythonVenv ? null : (
          <span className="env-row-end">{t("panels.env.pythonDefault")}</span>
        )}
      </button>

      <button type="button" className="env-row" onClick={() => onOpenSettings("memory")}>
        <span className="env-row-icon">
          <MemoryIcon />
        </span>
        <span className="env-row-main">{t("panels.env.memory")}</span>
        <span className="env-row-end">
          {memories === null ? "" : t("panels.env.memoryCount", { count: memories })}
        </span>
      </button>

      <button type="button" className="env-row" onClick={() => onOpenSettings("mcp")}>
        <span className="env-row-icon">
          <PlugIcon />
        </span>
        <span className="env-row-main">MCP</span>
        <span className="env-row-end">
          {mcp === null
            ? ""
            : mcp.total === 0
              ? t("panels.env.mcpNone")
              : t("panels.env.mcpCount", { connected: mcp.connected, total: mcp.total })}
        </span>
      </button>

      {(repo && repo.dirty > 0) || (changes && changes.length > 0) ? (
        <>
          <div className="env-divider" />
          <div className="env-section-title">{t("panels.env.changes")}</div>

          {repo && repo.dirty > 0 ? (
            <button type="button" className="env-row" onClick={() => showChanges("git")}>
              <span className="env-row-icon">
                <DiffIcon />
              </span>
              <span className="env-row-main">
                {t("panels.env.uncommitted", { count: repo.dirty })}
              </span>
              <span className="env-row-end env-link">{t("panels.env.view")}</span>
            </button>
          ) : null}

          {changes && changes.length > 0 ? (
            <button type="button" className="env-row" onClick={() => showChanges("session")}>
              <span className="env-row-icon">
                <PencilIcon />
              </span>
              <span className="env-row-main">
                {t("panels.env.sessionChanges", { count: changes.length })}{" "}
                <span className="add">+{sessionTotal?.added}</span>{" "}
                <span className="del">−{sessionTotal?.removed}</span>
              </span>
              <span className="env-row-end env-link">{t("panels.env.view")}</span>
            </button>
          ) : null}
        </>
      ) : null}

      {/* 首次打开未缓存的会话时，等改动数到位再一起画下方后台任务，避免后台任务先出现再被顶下去。 */}
      {repo !== undefined && changes !== undefined ? (
        <RunningSection sessionId={session.id} run={run} refreshKey={refreshKey} />
      ) : null}
    </div>
  );
}

/** 已结束的后台任务最多列几个（最近结束的在前）。更早的在对话里有通知卡片。 */
const FINISHED_MAX = 5;

/**
 * 「运行中」：除了眼前这条回答，这个会话还有什么在进行或刚跑完。
 *
 * - **后台任务**：跑着的子 agent / 后台命令带停止键，点标题开它的会话；
 *   结束的留最近几个。输入框上方的托盘只在跑着时出现、跑完几秒就走，
 *   这里不走 —— 想回头看"刚才那个跑成功没有"时有地方看。
 * - **后台终端**：模型起的、还在跑的服务（dev server 之类），点开终端面板
 *   并切到那个标签。
 * - **排队插话**：模型跑动中发的、还没送进对话的话，能删；要改从输入框上方
 *   的排队面板改。
 *
 * 三样都没有时只留一行"没有在跑的"：区块本身不消失，位置不跳。
 */
function RunningSection({
  sessionId,
  run,
  refreshKey,
}: {
  sessionId: string;
  run: RunState | undefined;
  /** 终端命令跑完等时机外层递增：终端标题可能变了，跟着重读。 */
  refreshKey: number;
}) {
  const { t } = useT();
  const background = (run?.tasks ?? []).filter((x) => x.background);
  const running = background.filter((x) => x.status === "running");
  const finished = background
    .filter((x) => x.status !== "running")
    .sort((a, b) => (b.finished_at_ms ?? 0) - (a.finished_at_ms ?? 0));
  const shownFinished = finished.slice(0, FINISHED_MAX);
  const queued = run?.queued ?? [];

  const liveTerms = useRunningAgentTerminals().filter((x) => x.sessionId === sessionId);
  // 标题、命令要另问宿主（agentTerminals 那份只有 id）。在跑的那几个变了才问。
  const termKey = liveTerms.map((x) => x.hostId).join(",");
  const [termInfo, setTermInfo] = useState<Map<number, TermSummary>>(new Map());
  useEffect(() => {
    if (!termKey) return;
    let alive = true;
    termList().then(
      (list) => alive && setTermInfo(new Map(list.map((x) => [x.id, x]))),
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [termKey, refreshKey]);

  const empty =
    running.length === 0 && shownFinished.length === 0 && liveTerms.length === 0 && queued.length === 0;
  if (empty) return null;

  return (
    <>
      <div className="env-divider" />
      <div className="env-section-title">{t("panels.env.running")}</div>

      {[...running, ...shownFinished].map((task) => (
        <TaskLine key={task.id} task={task} onCancel={run?.cancelTask} />
      ))}
      {finished.length > FINISHED_MAX ? (
        <div className="env-note">
          {t("panels.env.tasksMore", { count: finished.length - FINISHED_MAX })}
        </div>
      ) : null}

      {liveTerms.map((x) => {
        const info = termInfo.get(x.hostId);
        const title = info?.title || info?.command || t("panels.env.terminal", { id: x.hostId });
        // 和后台任务一行同一个结构：左边整块点开终端，右端的停止键另算
        // （按钮不能套按钮）。停止 = 往终端发 Ctrl-C，和回答里命令块的
        // 「停止」一样；服务退出后终端面板自己把它从在跑的列表里撤掉。
        return (
          <div className="env-row env-task" key={x.hostId} title={info?.command ?? title}>
            <button
              type="button"
              className="env-task-open"
              onClick={() => openAgentTerminal(x.hostId)}
            >
              <span className="env-row-icon">
                <TerminalIcon size={14} />
              </span>
              <span className="env-row-main">{title}</span>
            </button>
            <button
              type="button"
              className="env-row-action"
              onClick={() => void termWrite(x.hostId, "\x03").catch(() => {})}
              title={t("panels.env.stopTerminal")}
              aria-label={t("panels.env.stopTerminal")}
            >
              <StopIcon />
            </button>
          </div>
        );
      })}

      {queued.map((q) => (
        <div className="env-row" key={q.id}>
          <span className="env-row-icon">
            <QueueIcon />
          </span>
          <span className="env-row-main" title={t("panels.env.queued")}>
            {q.text.split("\n", 1)[0] || t("panels.env.queuedImages", { count: q.images.length })}
          </span>
          {run ? (
            <button
              type="button"
              className="env-row-action"
              onClick={() => run.queueDelete(q.id)}
              title={t("panels.env.removeQueued")}
              aria-label={t("panels.env.removeQueued")}
            >
              <TrashIcon />
            </button>
          ) : null}
        </div>
      ))}
    </>
  );
}

/** 「运行中」里的一个后台任务。 */
function TaskLine({
  task,
  onCancel,
}: {
  task: BackgroundTaskView;
  onCancel: ((agentId: string) => void) | undefined;
}) {
  const { t } = useT();
  const live = task.status === "running";
  // 后台命令没有会话可开：整行不可点。
  const openable = task.kind !== "shell";
  // 一行只放标题，状态看左边的图标；类型、状态、正在做什么放悬停提示里。
  const detail = `${task.title}\n${kindLabel(task.kind)} · ${
    live ? renderUiText(task.activity) : statusLabel(task.status)
  }`;
  const body = (
    <>
      <span
        className={`env-row-icon env-task-dot env-task-${task.status}`}
        role="img"
        aria-label={statusLabel(task.status)}
      >
        <TaskStatusIcon status={task.status} />
      </span>
      <span className="env-row-main">{task.title}</span>
    </>
  );
  return (
    <div className="env-row env-task" title={detail}>
      {openable ? (
        <button
          type="button"
          className="env-task-open"
          onClick={() => openSubagent(task.id, task.title)}
          aria-label={`${t("transcript.task.openSession")}: ${task.title}`}
        >
          {body}
        </button>
      ) : (
        <span className="env-task-open">{body}</span>
      )}
      {live && onCancel ? (
        <button
          type="button"
          className="env-row-action"
          onClick={() => onCancel(task.id)}
          title={t("transcript.taskPanel.stopTitle")}
          aria-label={t("common.stop")}
        >
          <StopIcon />
        </button>
      ) : null}
    </div>
  );
}

/** 后台任务的状态图标：跑着是转圈，完成打勾，失败打叉，停止是一个方块。 */
function TaskStatusIcon({ status }: { status: BackgroundTaskView["status"] }) {
  if (status === "running") {
    return (
      <svg className="env-spin" width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
        <circle cx="8" cy="8" r="5.5" stroke="currentColor" strokeOpacity="0.25" strokeWidth="1.5" />
        <path d="M8 2.5a5.5 5.5 0 0 1 5.5 5.5" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
      </svg>
    );
  }
  if (status === "completed") {
    return (
      <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
        <path d="m3.5 8.5 3 3 6-7" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
    );
  }
  if (status === "failed") {
    return (
      <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
        <path d="m4.5 4.5 7 7m0-7-7 7" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
      </svg>
    );
  }
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <rect x="4.5" y="4.5" width="7" height="7" rx="1.5" stroke="currentColor" strokeWidth="1.5" />
    </svg>
  );
}

/** venv 路径的显示：在会话根里面的写相对路径，否则 ~ 开头的全路径。 */
function venvLabel(venv: string, root: string): string {
  const norm = (p: string) => p.replace(/\\/g, "/").replace(/\/+$/, "");
  const v = norm(venv);
  const r = norm(root);
  return v.startsWith(`${r}/`) ? v.slice(r.length + 1) : tildify(venv);
}

function PythonIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M8 1.8c-2.6 0-2.9 1-2.9 2V5.6H8.2v.6H3.6c-1.1 0-1.9.9-1.9 2.6 0 1.8.8 2.7 1.9 2.7h1.3V9.8c0-1.1.9-2 2-2h2.9c.9 0 1.6-.7 1.6-1.6V3.8c0-1-.9-2-3.4-2Z"
        stroke="currentColor"
        strokeWidth="1.1"
        strokeLinejoin="round"
      />
      <path
        d="M8 14.2c2.6 0 2.9-1 2.9-2v-1.8H7.8v-.6h4.6c1.1 0 1.9-.9 1.9-2.6 0-1.8-.8-2.7-1.9-2.7h-1.3"
        stroke="currentColor"
        strokeWidth="1.1"
        strokeLinejoin="round"
      />
      <circle cx="6.4" cy="3.6" r=".6" fill="currentColor" />
      <circle cx="9.6" cy="12.4" r=".6" fill="currentColor" />
    </svg>
  );
}

function QueueIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path d="M2.5 4h11M2.5 8h11M2.5 12h7" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
    </svg>
  );
}

function ModelIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <rect x="4" y="4" width="8" height="8" rx="1.5" stroke="currentColor" strokeWidth="1.2" />
      <path
        d="M6.5 1.8V4M9.5 1.8V4M6.5 12v2.2M9.5 12v2.2M1.8 6.5H4M1.8 9.5H4M12 6.5h2.2M12 9.5h2.2"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
      />
    </svg>
  );
}

function MemoryIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M3.5 2.5h7l2 2v9h-9v-11Z"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinejoin="round"
      />
      <path d="M5.5 7h5M5.5 9.5h5M5.5 12h3" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
    </svg>
  );
}

function PlugIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M6 1.8v3M10 1.8v3M4.2 4.8h7.6v2.6A3.8 3.8 0 0 1 8 11.2a3.8 3.8 0 0 1-3.8-3.8V4.8ZM8 11.2v3"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
