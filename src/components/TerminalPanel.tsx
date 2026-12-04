import { useEffect, useRef, useState } from "react";

import { FitAddon } from "@xterm/addon-fit";
import { type IMarker, type ITheme, Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";

import {
  type TermEvent,
  onHostReconnect,
  termAttach,
  termBusy,
  termClose,
  termList,
  termOpen,
  termResize,
  termShare,
  termWrite,
} from "../bridge";
import { type ConfirmRequest, ConfirmDialog } from "./ConfirmDialog";
import { TerminalIcon } from "./icons";
import { t as msg, useT } from "../i18n";
import { setRunningAgentTerminals, subscribeAgentTerminalOpen } from "../lib/agentTerminals";
import { shellPlatform } from "../lib/commandRun";
import { notifyDiskChanged } from "../lib/diskChanged";
import {
  type RunRequest,
  getRun,
  patchRun,
  putRun,
  setRunSession,
  subscribeRunRequests,
} from "../lib/terminalRuns";
import { basename } from "../pathDisplay";
import { type Theme, getTheme, useTheme } from "../theme";

/** 会话删除的广播口。面板是单例、常驻挂载，模块级单听者足够。 */
let sessionGoneListener: ((sessionId: string) => void) | null = null;

/**
 * 会话被删除：关掉它组里的全部终端（shell 进程一起终止）。
 * 不关的话它们成了永远不可达的孤儿 —— 组只随会话显示，会话没了。
 */
export function closeSessionTerminals(sessionId: string) {
  sessionGoneListener?.(sessionId);
}

/**
 * 底部终端面板。布局照 Codex：标签栏一行（目录名做标题），下面是终端。
 *
 * 画面是 xterm.js 画的，shell 是宿主里的真 PTY —— 输出按字节流推过来，
 * 键盘原样打回去。标签按会话分组，只显示当前会话的组。
 *
 * `[约束]` 这个组件**常驻挂载**，收起面板只是 display:none。卸载会杀掉
 * xterm 实例，而回滚缓冲和正在跑的进程状态就存在实例里 —— 用户收起面板
 * 再打开，dev server 的日志不该消失。shell 进程本身在宿主里，跟组件
 * 生死无关，但"看到的历史"在这边。
 */
export function TerminalPanel({
  visible,
  height,
  sessionId,
  defaultRoot,
  onHide,
  onSendSelection,
}: {
  visible: boolean;
  height: number;
  /** 当前会话。终端标签按会话分组（每个会话一份工作台），切会话只换
   *  显示的组 —— xterm 实例和 shell 进程全部保活，切回原样。 */
  sessionId: string | null;
  /** 新标签在哪个目录开 shell。null = 家目录。 */
  defaultRoot: string | null;
  /** 用户收面板、或最后一个标签关闭。shell 不一定死，见组件注释。 */
  onHide: () => void;
  /** 把选中的输出交给输入框。用户的终端模型读不到，要给就这么给。 */
  onSendSelection?: (text: string) => void;
}) {
  const { t } = useT();
  const theme = useTheme();
  const [state, setState] = useState<{ tabs: Tab[]; active: string | null }>({
    tabs: [],
    active: null,
  });
  // 会话删除的清理闭包要读"此刻"的标签表，ref 兜最新值。
  const stateRef = useRef(state);
  stateRef.current = state;
  /** 本会话可见的标签组。其余会话的标签留在 state 里保活，只是不画。 */
  const groupTabs = state.tabs.filter((t) => t.sessionId === sessionId);
  // scan 认领等长寿闭包要读最新会话，ref 兜住。
  const sessionRef = useRef(sessionId);
  sessionRef.current = sessionId;
  /** 每个会话上次活跃的标签，切回来还站在原处。 */
  const lastActiveBySession = useRef(new Map<string | null, string>());
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  /** 共享开关被宿主拒绝。不给一行字的话，用户会以为已经共享上了。 */
  const [shareError, setShareError] = useState(false);
  const shareErrTimer = useRef<number | undefined>(undefined);
  /** 当前有选区的标签。"发给模型"按钮据此禁用 —— 没选中时点了
   *  悄无声息什么都不发生，比灰掉更让人困惑。 */
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const instances = useRef(new Map<string, Inst>());
  /** 自动收掉的模型终端（宿主条目留着给模型读）。认领轮询见到它们不再捡回来。 */
  const dismissed = useRef(new Set<number>());
  /**
   * 关标签的收尾。exit 事件（shell 自己退出）也走这条路。
   *
   * `keepHost`：只收界面，不发 termClose —— 模型起的服务退出后自动收标签
   * 用它：宿主那份最后的输出模型还要读（见下面 onEvent 的注释）。
   */
  const closeTab = (uid: string, opts?: { hostDead?: boolean; keepHost?: boolean }) => {
    const inst = instances.current.get(uid);
    // 代码块那头还挂着"正在运行"的话，标签一关就永远等不到结果了。
    const pend = pendingRuns.current.get(uid);
    if (pend) {
      pendingRuns.current.delete(uid);
      patchRun(pend.sid, pend.req.command, { phase: "done", exitCode: null, endedAt: Date.now() });
    }
    if (inst?.run) settleRun(inst, null);
    if (inst) {
      inst.ro.disconnect();
      // 排着队的 fit 必须撤掉：安静期里关标签的话，它会打在已经
      // dispose 的 term 上。
      window.clearTimeout(inst.fitTimer);
      // 先立标记再 dispose：下面那句 termClose 要等宿主处理完才会停止
      // 推送，这中间到达的 data 事件全靠这个标记挡住（见 onEvent）。
      inst.disposed = true;
      inst.term.dispose();
      // shell 自己退出（exit/崩溃）时宿主已经收过尸，再发 close 只是
      // 对一个不存在的 id 的无操作 —— 但没必要发。
      if (opts?.keepHost && inst.hostId != null) dismissed.current.add(inst.hostId);
      else if (!opts?.hostDead && inst.hostId != null) void termClose(inst.hostId);
      instances.current.delete(uid);
    }
    setSelected((prev) => {
      if (!prev.has(uid)) return prev;
      const next = new Set(prev);
      next.delete(uid);
      return next;
    });
    setState((prev) => {
      const closed = prev.tabs.find((t) => t.uid === uid);
      if (!closed) return prev;
      const tabs = prev.tabs.filter((t) => t.uid !== uid);
      const group = tabs.filter((t) => t.sessionId === closed.sessionId);
      if (group.length === 0 && closed.sessionId === sessionRef.current) {
        // 本会话最后一个标签关掉 = 收起面板（别的会话的组不受影响）。
        onHide();
        return { tabs, active: null };
      }
      // 关的是正在看的：激活同组相邻标签（原顺序里被关标签的近邻）。
      let active = prev.active;
      if (prev.active === uid) {
        const groupBefore = prev.tabs.filter((t) => t.sessionId === closed.sessionId);
        const gi = groupBefore.findIndex((t) => t.uid === uid);
        active = group[Math.min(gi, group.length - 1)]?.uid ?? null;
      }
      return { tabs, active };
    });
  };
  // closeTab 被 termOpen 的回调闭包长期持有，而它内部引用了 onHide ——
  // 用 ref 兜住最新值，免得回调里捕获的是旧 props。
  const closeRef = useRef(closeTab);
  closeRef.current = closeTab;

  // 会话被删除 → 它的终端组整个关掉（进程终止）。不问"忙不忙"：
  // 删除会话本身已经过确认，工作台跟着走。
  useEffect(() => {
    sessionGoneListener = (sid) => {
      const doomed = stateRef.current.tabs.filter((t) => t.sessionId === sid);
      for (const t of doomed) closeRef.current(t.uid);
      lastActiveBySession.current.delete(sid);
    };
    return () => {
      sessionGoneListener = null;
    };
  }, []);

  /**
   * 用户点关闭。和 closeTab 分开：closeTab 是无条件收尾（exit 事件也走它），
   * 这条路先问宿主"前台有没有东西在跑" —— 一键杀掉正忙的 dev server
   * 不该是无声的。问不到（宿主没起来等）就当不忙，别把关闭堵死。
   */
  const requestClose = (tab: Tab) => {
    const doClose = () => closeTab(tab.uid);
    if (tab.hostId == null) {
      // PTY 还没落地，shell 里不可能跑着东西
      doClose();
      return;
    }
    termBusy(tab.hostId).then((busy) => {
      if (!busy) {
        doClose();
        return;
      }
      setConfirm({
        title: t("panels.terminal.closeConfirm.title", { title: tab.title }),
        body: tab.fromAgent
          ? t("panels.terminal.closeConfirm.agentBody")
          : t("panels.terminal.closeConfirm.body"),
        confirmLabel: t("panels.terminal.closeConfirm.confirm"),
        action: doClose,
      });
    }, doClose);
  };

  const addTab = (root: string | null) => {
    // 标题去重要看现有标签，所以 mkTab 挪进 updater 里拿最新的 tabs。
    // 去重只看本会话的组 —— 别的会话里的同名标签互相看不见，撞了无碍。
    setState((prev) => {
      const sid = sessionRef.current;
      const tab = mkTab(
        root,
        prev.tabs.filter((t) => t.sessionId === sid),
        sid,
      );
      return { tabs: [...prev.tabs, tab], active: tab.uid };
    });
  };

  /** 新开来跑命令的标签：等它的 shell 出提示符再把命令写进去（见 mount）。 */
  const pendingRuns = useRef(new Map<string, { sid: string | null; req: RunRequest & { kind: "run" } }>());
  const defaultRootRef = useRef(defaultRoot);
  defaultRootRef.current = defaultRoot;

  /**
   * 回答里点了「运行」：挑一个能用的标签把命令写进去，没有就新开一个。
   *
   * 能用 = 本会话组里用户自己的 shell（不是模型起的服务）、目录就是这次
   * 要的目录、前台没在跑东西、也没挂着别的运行。正看着的那个优先 ——
   * 命令出现在用户眼前的那个终端里最自然。
   */
  const startRun = async (req: RunRequest & { kind: "run" }) => {
    const sid = sessionRef.current;
    // 欢迎页没有会话，终端组无处归属（见上面自动开标签的 effect）。
    if (sid == null) return;
    const root = req.root || defaultRootRef.current;
    const prev = req.execute ? getRun(sid, req.command) : undefined;
    if (prev && prev.phase !== "done") {
      // 连点两下不该跑两遍：还在跑就只是切过去看。
      if (prev.tabUid) setState((p) => ({ ...p, active: prev.tabUid ?? p.active }));
      return;
    }
    const active = stateRef.current.active;
    const candidates = stateRef.current.tabs
      .filter(
        (t) =>
          t.sessionId === sid &&
          !t.fromAgent &&
          !t.exited &&
          t.hostId != null &&
          (t.root ?? null) === (root ?? null),
      )
      .sort((a, b) => Number(b.uid === active) - Number(a.uid === active));
    for (const tab of candidates) {
      const inst = instances.current.get(tab.uid);
      if (!inst || inst.disposed || inst.run || inst.hostId == null) continue;
      const busy = await termBusy(inst.hostId).catch(() => true);
      // 等待期间这个标签可能被别的运行占了 / 关了。
      if (busy || inst.disposed || inst.run) continue;
      setState((p) => ({ ...p, active: tab.uid }));
      sendRun(tab.uid, sid, req);
      return;
    }
    const tab = mkTab(
      root,
      stateRef.current.tabs.filter((t) => t.sessionId === sid),
      sid,
    );
    pendingRuns.current.set(tab.uid, { sid, req });
    if (req.execute) {
      putRun(sid, {
        command: req.command,
        phase: "starting",
        exitCode: null,
        startedAt: Date.now(),
        tabUid: tab.uid,
        tabTitle: tab.title,
      });
    }
    setState((p) => ({ tabs: [...p.tabs, tab], active: tab.uid }));
  };

  /**
   * 把命令写进 shell。整段一次写完：分几次 IPC 的话宿主那边可能乱序。
   *
   * - 先发 Ctrl-U 清掉提示符上没敲完的半截，不然会拼到命令前面。
   * - shell 开着括号粘贴（zsh、bash 5）就按粘贴送：多行命令整段进编辑区，
   *   一次回车整段执行，不会前几行先跑起来。
   * - 没开（macOS 自带的 bash 3.2）的多行命令包进 `{ … }`：shell 读到右
   *   括号才执行，算一条命令，退出码也只有一个。
   */
  const sendRun = (uid: string, sid: string | null, req: RunRequest & { kind: "run" }) => {
    const inst = instances.current.get(uid);
    if (!inst || inst.disposed || inst.hostId == null) return;
    const unix = shellPlatform() === "unix";
    const cmd = req.command;
    const bracketed = inst.term.modes.bracketedPasteMode;
    let body = cmd.replace(/\r?\n/g, "\r");
    if (unix && req.execute && !bracketed && cmd.includes("\n")) body = `{\r${body}\r}`;
    const data =
      (unix ? "\x15" : "") +
      (bracketed ? `\x1b[200~${body}\x1b[201~` : body) +
      (req.execute ? "\r" : "");
    if (req.execute) {
      const title = stateRef.current.tabs.find((t) => t.uid === uid)?.title;
      inst.run = {
        sid,
        command: cmd,
        start: inst.term.registerMarker(0),
        precise: false,
        sentAt: Date.now(),
        sawBusy: false,
        poll: 0,
      };
      putRun(sid, {
        command: cmd,
        phase: "running",
        exitCode: null,
        startedAt: Date.now(),
        tabUid: uid,
        ...(title ? { tabTitle: title } : {}),
      });
      pollRun(inst);
    }
    void termWrite(inst.hostId, data).catch(() => {
      if (inst.run?.command === cmd) settleRun(inst, null);
    });
  };

  /**
   * 盯着命令跑完。装了 shell 集成的终端靠 OSC 133 的 D 拿到准确的结束点
   * 和退出码（见 mount 里的 registerOscHandler），这里只兜底：
   *
   * - 没装集成（fish、sh、PowerShell，或者用户关了）：看前台进程 ——
   *   忙过又闲下来就是跑完了；一直没忙起来（`echo` 这种瞬间结束的）
   *   过一会儿也算跑完。拿不到退出码。
   * - 装了集成却一直没等到命令开始的标记（整段只有注释、被 shell 吞了）：
   *   不能一直挂着"运行中"，同样按前台进程判。
   */
  const pollRun = (inst: Inst) => {
    const run = inst.run;
    if (!run || inst.hostId == null) return;
    const id = inst.hostId;
    run.poll = window.setTimeout(() => {
      if (inst.run !== run || inst.disposed) return;
      void termBusy(id)
        .catch(() => false)
        .then((busy) => {
          if (inst.run !== run || inst.disposed) return;
          if (busy) run.sawBusy = true;
          const idleFor = Date.now() - run.sentAt;
          const done = !busy && (run.sawBusy || idleFor > 1500);
          if (done && !run.precise) {
            settleRun(inst, null);
            return;
          }
          pollRun(inst);
        });
    }, 500);
  };

  // 模型起的终端退出后自己收掉，不然一次次跑下来标签越攒越多。留一小会儿
  // 让"已退出"被看见。正看着的那个也收 —— 它常常是组里唯一的标签，等用户
  // "切走"就永远等不到；最后的输出模型照样读得到（宿主条目留着），有结论
  // 它会说。最后一个收掉时面板跟着收起（见 closeTab）。点 × 仍是原来的语义
  //（连宿主条目一起删）。
  useEffect(() => {
    const timers = state.tabs
      .filter((x) => x.fromAgent && x.exited)
      .map((x) =>
        window.setTimeout(
          () => closeRef.current(x.uid, { keepHost: true }),
          Math.max(0, (x.exitedAt ?? 0) + AGENT_EXIT_LINGER_MS - Date.now()),
        ),
      );
    return () => timers.forEach((id) => window.clearTimeout(id));
  }, [state.tabs]);

  // 在跑的模型终端推给顶栏计数和工具卡片（见 lib/agentTerminals）。
  useEffect(() => {
    setRunningAgentTerminals(
      state.tabs.flatMap((x) =>
        x.fromAgent && !x.exited && x.hostId != null
          ? [{ hostId: x.hostId, sessionId: x.sessionId }]
          : [],
      ),
    );
  }, [state.tabs]);

  // 点顶栏计数 / 工具卡片：切到那个模型终端（开面板是 App 的事）。没指定
  // 就切到当前会话最近认领的那个。不在当前会话组里的不切 —— 切过去也看不见。
  useEffect(
    () =>
      subscribeAgentTerminalOpen((hostId) => {
        setState((prev) => {
          const own = prev.tabs.filter(
            (x) => x.fromAgent && !x.exited && x.sessionId === sessionRef.current,
          );
          const target =
            hostId == null ? own[own.length - 1] : own.find((x) => x.hostId === hostId);
          return target && target.uid !== prev.active ? { ...prev, active: target.uid } : prev;
        });
      }),
    [],
  );

  // 代码块那头按会话读运行状态。
  useEffect(() => setRunSession(sessionId), [sessionId]);

  // 回答里的「运行 / 停止 / 查看终端」（开面板是 App 的事）。回调走 ref：
  // 订阅只挂一次，而 startRun 每次渲染都是新的闭包。
  const startRunRef = useRef(startRun);
  startRunRef.current = startRun;
  useEffect(
    () =>
      subscribeRunRequests((r) => {
        const run = r.kind === "run" ? undefined : getRun(sessionRef.current, r.command);
        if (r.kind === "run") {
          void startRunRef.current(r);
        } else if (r.kind === "stop") {
          const inst = run?.tabUid ? instances.current.get(run.tabUid) : undefined;
          if (inst?.hostId != null && inst.run) void termWrite(inst.hostId, "\x03").catch(() => {});
        } else if (run?.tabUid) {
          const uid = run.tabUid;
          setState((p) => (p.tabs.some((t) => t.uid === uid) ? { ...p, active: uid } : p));
        }
      }),
    [],
  );

  // 模型起的服务：宿主那边已经在跑了，这里认领过来变成一个标签。
  //
  // 轮询而不是等事件：起服务发生在一轮的中间，等轮次结束才出现的话，
  // 顶栏的计数要滞后几分钟。三秒一次 IPC 返回几个小结构。
  //
  // 认领**不弹面板**：大部分时候用户不关心服务日志，弹出来是打断。线索
  // 在顶栏终端按钮的计数和工具卡片的"查看终端"上，点了才开。
  useEffect(() => {
    let alive = true;
    const scan = () => {
      void termList()
        .then((list) => {
          if (!alive) return;
          const known = new Set(
            [...instances.current.values()].flatMap((i) => (i.hostId == null ? [] : [i.hostId])),
          );
          // 已经退出的不认领：要么是自动收掉过的，要么在认领之前就跑完了 ——
          // 只为了显示一个"已退出"再收掉它，是白闪一下。
          const fresh = list.filter(
            (t) =>
              t.command != null && t.running && !known.has(t.id) && !dismissed.current.has(t.id),
          );
          if (fresh.length === 0) return;
          setState((prev) => {
            // 已经认领过的不再来一遍：hostId 落地有一拍延迟，
            // 光看 instances 会在那一拍里重复建标签。
            const claimed = new Set(prev.tabs.flatMap((t) => (t.hostId == null ? [] : [t.hostId])));
            const add = fresh
              .filter((t) => !claimed.has(t.id))
              // 服务归它的会话（宿主记的 owner）。owner 缺失时归当前
              // 会话 —— 至少让用户立刻看得见，好过丢进不可见的组。
              .map((t) =>
                adoptTab(t.id, t.title ?? msg("panels.terminal.title"), t.owner ?? sessionRef.current),
              );
            if (add.length === 0) return prev;
            // 不抢 active —— 用户正看着/用着当前标签，服务在后台认领即可。
            // 只有当前会话的组原本空着、且新服务就属于当前会话时才切过去
            // （面板收着时也这么做：用户点开时第一眼就是它）。
            const sid = sessionRef.current;
            const groupHasActive = prev.tabs.some(
              (t) => t.sessionId === sid && t.uid === prev.active,
            );
            const lastOwn = [...add].reverse().find((t) => t.sessionId === sid);
            const active = !groupHasActive && lastOwn ? lastOwn.uid : prev.active;
            return { tabs: [...prev.tabs, ...add], active };
          });
        })
        .catch(() => {
          // 宿主还没起来 / 命令被拒。下一轮再说。
        });
    };
    scan();
    const timer = setInterval(scan, 3000);
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, []);

  // 面板打开且本会话组一个标签都没有 → 自动开一个。第一次点开就该
  // 能用，而不是先看到一个空面板再去找"+"。欢迎页（无会话）不开 ——
  // 终端组必须归属某个会话。
  //
  // 守卫写在函数式更新里：StrictMode 会把 effect 连跑两遍，第二遍的
  // updater 看到的是第一遍之后的状态（组里已经有了）—— 直接在 effect
  // 体里调 addTab 的写法会开出两个终端。
  useEffect(() => {
    if (!visible || sessionId == null) return;
    setState((prev) => {
      const sid = sessionRef.current;
      const group = prev.tabs.filter((t) => t.sessionId === sid);
      if (group.length > 0) return prev;
      const tab = mkTab(defaultRoot, [], sid);
      return { tabs: [...prev.tabs, tab], active: tab.uid };
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visible, sessionId, groupTabs.length]);

  // 切会话：active 校正到目标会话的组里 —— 上次在那个会话看的标签，
  // 没有记录就取组内最后一个，组空就置空（上面的 effect 会自动开新的）。
  useEffect(() => {
    setState((prev) => {
      const cur = prev.tabs.find((t) => t.uid === prev.active);
      if (cur && cur.sessionId === sessionId) return prev;
      const group = prev.tabs.filter((t) => t.sessionId === sessionId);
      const remembered = lastActiveBySession.current.get(sessionId);
      const target =
        (remembered && group.some((t) => t.uid === remembered) && remembered) ||
        group[group.length - 1]?.uid ||
        null;
      return { ...prev, active: target };
    });
  }, [sessionId]);

  // 记住每个会话正看着哪个标签，切回来还站在原处。
  useEffect(() => {
    if (!state.active) return;
    const tab = state.tabs.find((t) => t.uid === state.active);
    if (tab && tab.sessionId === sessionId) {
      lastActiveBySession.current.set(sessionId, state.active);
    }
  }, [state.active, state.tabs, sessionId]);

  // 显示/切标签之后立刻重新量尺寸。display:none 期间 xterm 量不到自己，
  // 切回来那一拍必须补一次 fit，否则列数还是上次的 —— 这一拍要即时，
  // 不能走 scheduleFit 的安静期，慢 80ms 是看得见的错位。
  //
  // 高度变化不在这里：`.term-slot` 跟着面板尺寸走，拖分隔线时 ResizeObserver
  // 自己会响，而那条路是防抖的（见 FIT_QUIET_MS）。把 height 挂进依赖等于
  // 绕过防抖，每帧一次全量 fit。
  useEffect(() => {
    if (!visible || !state.active) return;
    const inst = instances.current.get(state.active);
    if (!inst) return;
    const raf = requestAnimationFrame(() => safeFit(inst));
    return () => cancelAnimationFrame(raf);
  }, [visible, state.active]);

  // 网页版重连：每个已落地的终端重新挂上去。宿主的 attach 会把输出缓冲
  // 整段回放，所以先 reset 屏幕再挂 —— 否则断线前已经画着的内容会再叠
  // 一遍。用户自己开的 shell 和模型起的服务都在宿主那边活着，这里只是
  // 重新接上出口。
  useEffect(
    () =>
      onHostReconnect(() => {
        for (const inst of instances.current.values()) {
          if (inst.disposed || inst.hostId == null || !inst.onEvent) continue;
          const id = inst.hostId;
          inst.term.reset();
          termAttach(id, inst.onEvent)
            .then(() => void termResize(id, inst.term.cols, inst.term.rows).catch(() => {}))
            .catch(() => {
              if (inst.disposed) return;
              inst.term.write(`\r\n\x1b[31m${t("panels.terminal.reattachFailed")}\x1b[0m\r\n`);
            });
        }
      }),
    // t 是模块级函数，身份稳定 —— 依赖里列它只为满足 lint，效果仍是挂载时订阅一次。
    [t],
  );

  // 主题切换：每个活着的 xterm 换一套配色。xterm 读不了 CSS 变量，页面的
  // token 翻过去了它不会跟 —— 不改的话浅色页面里嵌着一块深色终端。
  // 新建的实例在 mount 里按 getTheme() 取当前主题，这里只管已经存在的。
  useEffect(() => {
    for (const inst of instances.current.values()) {
      if (!inst.disposed) inst.term.options.theme = THEMES[theme];
    }
  }, [theme]);

  // 聚焦只跟"打开面板/切标签"走，不跟高度走 —— 用户在输入框打字时
  // 拖终端分隔线，焦点不该被抢过来。
  //
  // 守卫：焦点正在别的可编辑元素上（对话输入框、地址栏）时不抢 ——
  // 模型在后台起了服务触发面板弹出，不该把用户正打的字劫进终端。
  useEffect(() => {
    if (!visible || !state.active) return;
    const el = document.activeElement;
    const editingElsewhere =
      el instanceof HTMLElement &&
      (el.isContentEditable ||
        el.tagName === "INPUT" ||
        el.tagName === "TEXTAREA") &&
      !el.closest(".term-panel");
    if (editingElsewhere) return;
    instances.current.get(state.active)?.term.focus();
  }, [visible, state.active]);

  /**
   * 给一个标签建 xterm + PTY。ref 回调每次渲染都会来一遍（内联箭头函数），
   * 靠 instances 去重 —— StrictMode 的双挂载也被同一个守卫挡住。
   */
  const mount = (tab: Tab, el: HTMLDivElement) => {
    if (instances.current.has(tab.uid)) return;

    const term = new Terminal({
      // 和 styles.css 的 --mono 一致。自带的 Riot Mono 在前 ——
      // 打包的 WKWebView 会把 ui-monospace 错误解析成非等宽字体，
      // 终端里 ls 的列对齐全花（dev 下看不出来，只在安装包里出现）。
      fontFamily: '"Riot Mono", Menlo, ui-monospace, monospace',
      fontSize: 12,
      scrollback: 5000,
      // 读模块级的当前值而不是闭包里的 theme：mount 是 ref 回调，用户切了
      // 主题之后新开的标签要按新主题建，已有实例由上面的 effect 改。
      theme: THEMES[getTheme()],
    });
    const fit = new FitAddon();
    term.loadAddon(fit);

    const inst: Inst = {
      term,
      fit,
      hostId: null,
      pending: [],
      ro: new ResizeObserver(() => scheduleFit(inst)),
      fitTimer: 0,
      disposed: false,
      onEvent: null,
      integrated: false,
      atPrompt: false,
      onReady: null,
      readyTimer: 0,
      run: null,
    };
    instances.current.set(tab.uid, inst);

    // shell 集成（宿主起 zsh/bash 时注入，见 src-tauri/src/shell_integration.rs）
    // 打的 OSC 133 标记：A 提示符出来了，C 命令开始输出，D;<码> 命令结束。
    // 一键运行靠它拿准确的结束点、退出码和这条命令自己的输出。
    term.parser.registerOscHandler(133, (data) => {
      const [kind, arg] = data.split(";");
      if (kind === "A") {
        inst.integrated = true;
        inst.atPrompt = true;
        fireReady(inst);
      } else if (kind === "C") {
        inst.atPrompt = false;
        const run = inst.run;
        if (run && !run.precise) {
          run.precise = true;
          run.start.dispose();
          run.start = term.registerMarker(0);
        }
      } else if (kind === "D") {
        const code = Number(arg);
        if (inst.run?.precise) settleRun(inst, Number.isFinite(code) ? code : null);
        // 用户自己敲的命令也算：git checkout、格式化……都可能改了正在预览的文件。
        else notifyDiskChanged();
      }
      return true;
    });

    // 字体就绪后再 open：xterm 在 open 时量字符格宽度，早于字体加载的话
    // 量的是回退字体，列数和渲染宽度都会错一截。字体是本地资源，这里
    // 等的通常是几毫秒；加载失败也照常打开（回退 Menlo）。
    const fontsReady: Promise<unknown> =
      "fonts" in document ? document.fonts.load('12px "Riot Mono"') : Promise.resolve();
    void fontsReady.catch(() => {}).then(() => {
      // 等待期间标签可能已经被关掉，实例没了就别再画
      if (!instances.current.has(tab.uid)) return;
      term.open(el);
      safeFit(inst);
      inst.ro.observe(el);
    });

    // PTY 还没落地时敲的字先攒着。丢掉的话，面板刚开就打字的人会看到
    // 开头缺了几个字符 —— 而那正是最常见的使用方式。
    term.onData((d) => {
      if (inst.hostId == null) inst.pending.push(d);
      else void termWrite(inst.hostId, d).catch(() => {});
    });
    term.onResize(({ cols, rows }) => {
      if (inst.hostId != null) void termResize(inst.hostId, cols, rows).catch(() => {});
    });
    // 选区变化喂给"发给模型"按钮的禁用态。只在有无之间翻转时更新，
    // 拖选过程中每个字符都触发这个事件，不守着会白渲染一片。
    term.onSelectionChange(() => {
      const has = term.getSelection().trim().length > 0;
      setSelected((prev) => {
        if (prev.has(tab.uid) === has) return prev;
        const next = new Set(prev);
        if (has) next.add(tab.uid);
        else next.delete(tab.uid);
        return next;
      });
    });

    // attach 对已死终端会立刻补一条 Exit，读线程退出时又发一条 ——
    // 两条都到时"已退出"那行别写两遍。
    let sawExit = false;
    const onEvent = (ev: TermEvent) => {
      // `[约束]` 这一句不能省。Channel 的解绑要等宿主处理完 termClose，
      // 关标签到真正停推之间还会来几条 data —— 往 dispose 过的 xterm 写
      // 会抛，而这里是 Channel 回调，外面没有任何人接这个异常。
      if (inst.disposed) return;
      if (ev.kind === "data") {
        term.write(b64ToBytes(ev.data));
        // 等着跑命令、又没有集成标记可等：输出安静下来就当提示符出来了。
        if (inst.onReady && !inst.integrated) armReady(inst, READY_QUIET_MS);
        return;
      }
      if (sawExit) return;
      sawExit = true;
      if (tab.fromAgent) {
        // 模型起的服务退出后，宿主**保留**条目（模型要读最后的报错），
        // 只有 termClose 才移除。标签先标成已退出，过一会儿由下面的
        // 自动收尾只收界面（keepHost），并记进 dismissed —— 不然 3 秒一次
        // 的认领轮询又把它捡回来，表现为标签几秒闪现一次。
        term.write(`\r\n\x1b[2m${t("panels.terminal.processExited")}\x1b[0m\r\n`);
        setState((prev) => ({
          ...prev,
          tabs: prev.tabs.map((t) =>
            t.uid === tab.uid ? { ...t, exited: true, exitedAt: Date.now() } : t,
          ),
        }));
      } else {
        // 用户自己的 shell：exit/崩溃时宿主已把条目摘掉，这里只收尾界面。
        closeRef.current(tab.uid, { hostDead: true });
      }
    };
    inst.onEvent = onEvent;

    // 模型起的服务已经在宿主那边跑着了：挂上去接住后续输出，顺便回放
    // 它已经打出来的那些。不是新开一个 shell。
    if (tab.hostId != null) {
      const id = tab.hostId;
      inst.hostId = id;
      termAttach(id, onEvent)
        .then(() => void termResize(id, term.cols, term.rows).catch(() => {}))
        .catch((e: unknown) => {
          // 等待期间标签可能已经关了，同 onEvent 的理由。
          if (inst.disposed) return;
          const text = t("errors.withDetail", {
            text: t("panels.terminal.attachFailed"),
            detail: String(e),
          });
          term.write(`\r\n\x1b[31m${text}\x1b[0m\r\n`);
        });
      return;
    }

    termOpen(tab.root, term.cols, term.rows, onEvent)
      .then((id) => {
        // 等待期间用户把标签关了：实例已不在，宿主那个 shell 没人认领，杀掉
        if (!instances.current.has(tab.uid)) {
          void termClose(id);
          return;
        }
        inst.hostId = id;
        // 也回写进标签：共享开关和关闭前的"忙不忙"都读 tab.hostId，
        // 只记在 inst 上的话它们永远看不到这个 PTY。
        setState((prev) => ({
          ...prev,
          tabs: prev.tabs.map((t) => (t.uid === tab.uid ? { ...t, hostId: id } : t)),
        }));
        for (const d of inst.pending) void termWrite(id, d).catch(() => {});
        inst.pending = [];
        // 等待期间尺寸可能变了，按现在的实际列数对齐一次
        void termResize(id, term.cols, term.rows).catch(() => {});
        // 为跑命令开的标签：等提示符出来再写（rc 文件还在加载时写进去的
        // 字，有的 shell 会吞掉）。
        const pend = pendingRuns.current.get(tab.uid);
        if (pend) {
          pendingRuns.current.delete(tab.uid);
          inst.onReady = () => sendRun(tab.uid, pend.sid, pend.req);
          if (inst.atPrompt) fireReady(inst);
          else armReady(inst, READY_MAX_MS);
        }
      })
      .catch((e: unknown) => {
        const pend = pendingRuns.current.get(tab.uid);
        if (pend) {
          pendingRuns.current.delete(tab.uid);
          patchRun(pend.sid, pend.req.command, { phase: "done", exitCode: null, endedAt: Date.now() });
        }
        if (inst.disposed) return;
        const text = t("errors.withDetail", {
          text: t("panels.terminal.startFailed"),
          detail: String(e),
        });
        term.write(`\r\n\x1b[31m${text}\x1b[0m\r\n`);
      });
  };

  const activeTab = state.tabs.find((t) => t.uid === state.active);
  const hasSelection = state.active != null && selected.has(state.active);

  /** 共享开关。宿主是真相，本地状态只为了让按钮立刻亮起来。 */
  const toggleShare = (tab: Tab) => {
    if (tab.hostId == null) return;
    const next = !tab.shared;
    void termShare(tab.hostId, next).then(
      () =>
        setState((prev) => ({
          ...prev,
          tabs: prev.tabs.map((t) => (t.uid === tab.uid ? { ...t, shared: next } : t)),
        })),
      () => {
        // 宿主没接受就别改按钮 —— 显示成"已共享"而实际没共享是最坏的错。
        // 但按钮纹丝不动也不行，用户会当作点上了：给一行短暂的红字。
        setShareError(true);
        window.clearTimeout(shareErrTimer.current);
        shareErrTimer.current = window.setTimeout(() => setShareError(false), 3000);
      },
    );
  };

  return (
    <div
      className="term-panel"
      style={{ height, display: visible ? undefined : "none" }}
    >
      <div
        className="term-tabs"
        onWheel={(e) => {
          // 这条栏只能横向滚，普通鼠标的纵向滚轮在这里原本是死的 ——
          // 转成横向，被挤出去的标签才滚得回来。
          if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) e.currentTarget.scrollLeft += e.deltaY;
        }}
      >
        {groupTabs.map((tab) => (
          <button
            key={tab.uid}
            className={tab.uid === state.active ? "term-tab active" : "term-tab"}
            onClick={() => setState((prev) => ({ ...prev, active: tab.uid }))}
            onAuxClick={(e) => {
              // 中键关标签（浏览器惯例）。照样走 requestClose ——
              // 中键点到正在跑东西的标签，确认一步不能省。
              if (e.button === 1) {
                e.preventDefault();
                requestClose(tab);
              }
            }}
            title={
              tab.fromAgent
                ? t("panels.terminal.agentTabTitle", { title: tab.title })
                : (tab.root ?? "~")
            }
          >
            {/* 标出哪些不是自己开的。用户看到一个没印象的标签在跑东西，
                第一反应是"这哪来的" —— 这个点直接回答它。
                判据是 fromAgent 而不是 hostId：用户自己的 shell 落地后
                同样有 hostId，拿它区分会把每个终端都标成"模型"。 */}
            {tab.fromAgent ? (
              <span className={tab.exited ? "term-tab-badge exited" : "term-tab-badge"}>
                {tab.exited ? t("panels.terminal.badge.exited") : t("panels.terminal.badge.agent")}
              </span>
            ) : (
              <TerminalIcon size={12} />
            )}
            <span className="term-tab-title">{tab.title}</span>
            {/* span 而不是嵌套 button —— button 套 button 是非法 HTML，
                浏览器会把内层拆出去，点击行为不可预料。tabIndex + 键盘触发
                自己补：role 只是声明，键盘可达要真做。 */}
            <span
              className="term-tab-close"
              role="button"
              tabIndex={0}
              aria-label={t("panels.terminal.closeTab")}
              onClick={(e) => {
                e.stopPropagation();
                requestClose(tab);
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  e.stopPropagation();
                  requestClose(tab);
                }
              }}
            >
              <CloseIcon />
            </span>
          </button>
        ))}
        <button className="icon" onClick={() => addTab(defaultRoot)} title={t("panels.terminal.newTab")}>
          <PlusIcon />
        </button>
        <span className="term-tabs-spacer" />
        {/* 把整个终端交给模型看。默认关 —— 用户自己的 shell 里有他敲过的
            密码和与本次任务无关的一切。开了之后模型能读这里的输出（但停不掉
            这个终端），省掉「我的 dev server 报错了」时手动复制几十行日志。
            模型起的服务不需要这个开关，它本来就读得到自己起的。 */}
        {shareError ? (
          <span className="term-share-error">{t("panels.terminal.share.failed")}</span>
        ) : null}
        {activeTab && !activeTab.fromAgent && activeTab.hostId != null ? (
          <button
            className={activeTab.shared ? "icon term-share on" : "icon term-share"}
            onClick={() => toggleShare(activeTab)}
            aria-pressed={!!activeTab.shared}
            title={
              activeTab.shared ? t("panels.terminal.share.on") : t("panels.terminal.share.off")
            }
          >
            <ShareIcon />
            {/* 隐私开关不能只靠图标变色表达 —— 亮出文字，色弱也看得清 */}
            {activeTab.shared ? (
              <span className="term-share-mark">{t("panels.terminal.share.mark")}</span>
            ) : null}
          </button>
        ) : null}
        {/* 只想给一小段而不是整个终端时用这个 —— 给什么完全由用户决定。 */}
        {onSendSelection ? (
          <button
            className="icon"
            disabled={!hasSelection}
            onClick={() => {
              const sel = state.active
                ? instances.current.get(state.active)?.term.getSelection().trim()
                : "";
              if (sel) onSendSelection(sel);
            }}
            title={
              hasSelection
                ? t("panels.terminal.sendSelection")
                : t("panels.terminal.sendSelection.hint")
            }
          >
            <SendUpIcon />
          </button>
        ) : null}
        {/* 收起 ≠ 关闭：shell 继续活着，再点开还是原样 */}
        <button className="icon" onClick={onHide} title={t("panels.terminal.hide")}>
          <ChevronDownIcon />
        </button>
      </div>

      <div className="term-body">
        {/* slot 渲染**全部**标签（含别的会话的）：xterm 实例和回滚缓冲
            都活在 DOM 里，跨会话也保活，切回原样。显示只认"本组且激活"。 */}
        {state.tabs.map((t) => (
          <div
            key={t.uid}
            className="term-slot"
            style={{
              display:
                t.uid === state.active && t.sessionId === sessionId ? undefined : "none",
            }}
            ref={(el) => {
              if (el) mount(t, el);
            }}
          />
        ))}
      </div>
      {confirm ? <ConfirmDialog c={confirm} onClose={() => setConfirm(null)} /> : null}
    </div>
  );
}

interface Tab {
  uid: string;
  title: string;
  root: string | null;
  /** 归属的会话（每个会话一份终端组）。null = 没有会话时开的。 */
  sessionId: string | null;
  /** 宿主侧的终端 id。模型起的服务建标签时就有（挂上去而不是新开），
   *  用户自己的 shell 等 termOpen 落地后回写 —— 共享开关和关闭前的
   *  "忙不忙"都读它，缺了它这两件事对用户的终端就永远不会发生。 */
  hostId?: number;
  /** 模型起的服务（不是用户自己开的 shell）。 */
  fromAgent?: boolean;
  /** 服务进程已退出，标签只剩日志。宿主侧条目还在，点 × 才真正移除；
   *  不点的话过一会儿自动收掉界面（宿主条目留着给模型读）。 */
  exited?: boolean;
  /** 退出的时刻（自动收标签从这里起算）。 */
  exitedAt?: number;
  /** 用户把这个终端共享给模型了。只对自己开的 shell 有意义。 */
  shared?: boolean;
}

/** 模型终端退出后标签再留多久（毫秒）。 */
const AGENT_EXIT_LINGER_MS = 5000;

function mkTab(root: string | null, existing: Tab[], sessionId: string | null): Tab {
  // 同目录开出来的标签标题一模一样，撞了就加序号 —— 三个"Riot"
  // 并排时用户只能挨个点开猜哪个是哪个。
  const base = (root ? basename(root) : "") || msg("panels.terminal.title");
  let title = base;
  for (let n = 2; existing.some((t) => t.title === title); n++) title = `${base} ${n}`;
  return {
    uid: `t-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
    title,
    root,
    sessionId,
  };
}

/** 认领一个模型起的终端，归进它所属会话的组。 */
function adoptTab(hostId: number, title: string, sessionId: string | null): Tab {
  return {
    uid: `t-agent-${hostId}`,
    title,
    root: null,
    sessionId,
    hostId,
    fromAgent: true,
  };
}

interface Inst {
  term: Terminal;
  fit: FitAddon;
  /** 宿主侧的终端 id。termOpen 落地前是 null。 */
  hostId: number | null;
  /** PTY 落地前攒下的键盘输入。 */
  pending: string[];
  ro: ResizeObserver;
  /** scheduleFit 的安静期计时器。0 = 没有排着队的 fit。 */
  fitTimer: number;
  /**
   * `term` 已经 dispose，别再往它写东西。
   *
   * 光靠 `instances` 里有没有这条记录判断不住：宿主还在往这个 Channel
   * 推数据，而 onEvent 闭包持有的是 term 本身，不查 Map。
   */
  disposed: boolean;
  /**
   * 宿主事件的处理函数。留在实例上是为了网页版重连后能用同一个回调重新
   * `termAttach` —— 那时旧通道已经作废，输出得从新通道进来。
   */
  onEvent: ((ev: TermEvent) => void) | null;
  /** 见过 shell 集成的 OSC 133 标记。没见过的按前台进程猜（见 pollRun）。 */
  integrated: boolean;
  /** 停在提示符上（最近一个标记是 A）。 */
  atPrompt: boolean;
  /** 提示符出来后要做的事（新开标签上等着写的命令）。只做一次。 */
  onReady: (() => void) | null;
  readyTimer: number;
  /** 正在这个终端里跑的、从回答里点出来的命令。 */
  run: ActiveRun | null;
}

interface ActiveRun {
  sid: string | null;
  command: string;
  /** 输出从哪一行开始。写命令时先标在当前行，等到 C 再挪到真正的起点。 */
  start: IMarker;
  /** 见到了 C：结束点和退出码以 D 为准，不再按前台进程猜。 */
  precise: boolean;
  sentAt: number;
  sawBusy: boolean;
  poll: number;
}

/** 新开的 shell 最多等这么久出提示符（rc 文件慢的机器上 oh-my-zsh 要一两秒）。 */
const READY_MAX_MS = 5000;
/** 没有集成标记时，输出安静这么久就当提示符出来了。 */
const READY_QUIET_MS = 400;

function fireReady(inst: Inst) {
  const fn = inst.onReady;
  if (!fn || inst.hostId == null) return;
  inst.onReady = null;
  window.clearTimeout(inst.readyTimer);
  fn();
}

function armReady(inst: Inst, ms: number) {
  window.clearTimeout(inst.readyTimer);
  inst.readyTimer = window.setTimeout(() => fireReady(inst), ms);
}

/**
 * 一条运行收尾：读出它的输出，推给代码块。
 *
 * 输出取标记行到光标行。准的（见过 C）从命令真正开始输出的那行起，不含
 * 回显；猜的从写命令那行起，含回显，最后一行是新的提示符，去掉。
 */
function settleRun(inst: Inst, exitCode: number | null) {
  const run = inst.run;
  if (!run) return;
  inst.run = null;
  window.clearTimeout(run.poll);
  notifyDiskChanged();
  let output = "";
  if (!inst.disposed) {
    const buf = inst.term.buffer.active;
    const from = Math.max(0, run.start.line);
    const to = buf.baseY + buf.cursorY;
    const lines: string[] = [];
    for (let y = from; y <= to; y++) {
      const line = buf.getLine(y);
      if (!line) continue;
      const text = line.translateToString(true);
      // 软折行接回上一行，"发给 agent"时不该在终端宽度处断开。
      if (line.isWrapped && lines.length) lines[lines.length - 1] += text;
      else lines.push(text);
    }
    if (!run.precise) lines.pop();
    output = lines.join("\n").replace(/\s+$/, "");
  }
  run.start.dispose();
  patchRun(run.sid, run.command, { phase: "done", exitCode, endedAt: Date.now(), output });
}

/**
 * 尺寸稳定多久之后才真的 fit。
 *
 * `[约束]` 不能跟着 ResizeObserver 每帧 fit。侧栏 500ms 的开合动画里
 * `.main` 每帧变宽，终端容器跟着变，而一次 fit 是「按新宽度重排整个
 * 5000 行回滚缓冲」外加一次 termResize IPC（宿主 ioctl TIOCSWINSZ、
 * 给 shell 发 SIGWINCH）—— 十几帧连着做，动画整个卡住。拖分隔线同理。
 *
 * 代价是变形期间画面按旧列数停一拍。BrowserPanel 的视口同步是节流
 * （拖动中也跟着发，见它的 RESIZE_GAP_MS）；这里仍是防抖，因为一次 fit
 * 要重排整个回滚缓冲。
 */
const FIT_QUIET_MS = 80;

/** 安静期结束再 fit。连续变形（开合动画、拖分隔线）只在停下时做一次。 */
function scheduleFit(inst: Inst) {
  window.clearTimeout(inst.fitTimer);
  inst.fitTimer = window.setTimeout(() => {
    inst.fitTimer = 0;
    safeFit(inst);
  }, FIT_QUIET_MS);
}

/**
 * 量得出尺寸才 fit。面板 display:none 时容器是 0×0，这时候 fit 会把
 * 终端缩成 1 列 —— 切回来之前的所有输出都按 1 列折行，historial 全花。
 */
function safeFit(inst: Inst) {
  if (inst.disposed) return;
  const dims = inst.fit.proposeDimensions();
  if (dims && dims.cols > 2 && dims.rows > 1) inst.fit.fit();
}

/** base64 → 字节。xterm 自带跨 chunk 的 UTF-8 解码，给它字节即可。 */
function b64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/**
 * 两套配色，对齐 styles.css 里 `:root` 和 `html[data-theme='light']` 的 token。
 * xterm 读不了 CSS 变量，只能抄一份；主题切换时由上面的 effect 对每个实例
 * 改 `options.theme`。
 *
 * `scrollbarSlider*` 必须在这里给：xterm 6 的滚动条是自绘的 div，颜色由它
 * 自己注入一段 `<style>`，样式表里写什么都抢不过。默认值是前景色 20%
 * 透明度 —— 深底上是一条很亮的灰，白底上是一条很黑的灰。
 */
const THEMES: Record<Theme, ITheme> = {
  dark: {
    // 和聊天区同底（--bg）。曾经用侧栏的 #121212，深一档的结果是终端、
    // 抽屉、主区三种灰凑在一屏上。
    background: "#181818",
    foreground: "#ececf1",
    cursor: "#ececf1",
    cursorAccent: "#181818",
    selectionBackground: "#3d3d3d",
    // ANSI black 不能和背景同色：TUI 拿它画分隔和填充。
    black: "#121212",
    red: "#f87171",
    green: "#4ade80",
    yellow: "#fbbf24",
    blue: "#7cb3ff",
    magenta: "#c792ea",
    cyan: "#7fdbca",
    white: "#ececf1",
    brightBlack: "#6e6e78",
    brightRed: "#fca5a5",
    brightGreen: "#86efac",
    brightYellow: "#fde68a",
    brightBlue: "#a5c8ff",
    brightMagenta: "#ddb6f2",
    brightCyan: "#a2e8dd",
    brightWhite: "#ffffff",
    // 半透明而不是实色：滑块压在输出上，底下的字还得看得见
    scrollbarSliderBackground: "#ffffff10",
    scrollbarSliderHoverBackground: "#ffffff1c",
    scrollbarSliderActiveBackground: "#ffffff28",
  },
  light: {
    // 同样和聊天区同底（浅色的 --bg 是纯白），前景是浅色的 --text。
    background: "#ffffff",
    foreground: "#1a1a1a",
    cursor: "#1a1a1a",
    cursorAccent: "#ffffff",
    // 淡蓝灰。纯灰的选区在白底上和"禁用"一个观感。
    selectionBackground: "#d3e0f2",
    // ANSI 色按 GitHub Light 的终端调色板：那套是照着白底可读性挑的。
    // 尤其黄色 —— 深色那套的 #fbbf24 在白底上对比度不到 2:1，读不出来；
    // 这里用偏棕的琥珀色，牺牲一点"黄"换可读。亮色系同理，在白底上要
    // 更深而不是更亮，否则 bold 文字反而更淡。
    black: "#24292f",
    red: "#cf222e",
    green: "#1a7f37",
    yellow: "#9a6700",
    blue: "#0969da",
    magenta: "#8250df",
    cyan: "#1b7c83",
    // ANSI white 不能和背景同色：ls 的某些配色、TUI 的次要文字用它。
    white: "#6e7781",
    brightBlack: "#57606a",
    brightRed: "#a40e26",
    brightGreen: "#116329",
    brightYellow: "#7d4e00",
    brightBlue: "#218bff",
    brightMagenta: "#a475f9",
    brightCyan: "#3192aa",
    brightWhite: "#8c959f",
    scrollbarSliderBackground: "#00000014",
    scrollbarSliderHoverBackground: "#00000022",
    scrollbarSliderActiveBackground: "#00000030",
  },
};

/* ── 图标 ───────────────────────────────────── */

function PlusIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path d="M8 3v10M3 8h10" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
    </svg>
  );
}

function CloseIcon() {
  return (
    <svg width="11" height="11" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M4 4l8 8M12 4l-8 8"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
      />
    </svg>
  );
}

/** 共享给 agent：一只眼睛 —— 开关管的是"agent 看得见这个终端吗"，
 *  不是把什么东西送出去。方框带箭头那种是"在外部打开"的通用记号，
 *  放在这里会被读成"弹到新窗口"。 */
function ShareIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M1.6 8s2.5-4.6 6.4-4.6S14.4 8 14.4 8s-2.5 4.6-6.4 4.6S1.6 8 1.6 8z"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinejoin="round"
      />
      <circle cx="8" cy="8" r="2" stroke="currentColor" strokeWidth="1.4" />
    </svg>
  );
}

/** 把选中的输出送去输入框。 */
function SendUpIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M8 13V3.5M4 7.5L8 3.5l4 4"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** 收起面板（往下收）。 */
function ChevronDownIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M3.5 6l4.5 4.5L12.5 6"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
