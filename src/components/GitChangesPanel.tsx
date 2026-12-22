import { useEffect, useState } from "react";

import {
  type FileChange,
  type GitChanges,
  sessionChanges,
  sessionGitChanges,
  sessionTurnChanges,
} from "../bridge";
import { useT } from "../i18n";
import { FieldSelect } from "./FieldSelect";
import { FileChangeList } from "./FileChangeList";

/* ── 从别处定位到某个文件的 diff ─────────────
 * 每轮末尾的改动卡只列文件，点一行要在这里的「这一轮」打开那份 diff。App
 * 订阅请求去开标签（和 FilePreview 的 subscribeFilePreview 同一个做法）；
 * 面板此刻可能还没挂上（标签刚开），所以请求先记在模块里，面板挂上后自己取。 */

/** 面板里看哪一份改动。 */
export type ChangesView = "git" | "session" | "turn";

/** 看哪个会话的哪一轮（那条提问的消息 id）。 */
type TurnRef = { sessionId: string; messageId: string };

/** 一次"打开改动面板"的请求：看哪一页，要不要定位到某个文件。 */
type ChangesRequest = { view: "git" | "session" } | { view: "turn"; turn: TurnRef; path?: string };

let openListener: (() => void) | null = null;
let requestListener: ((r: ChangesRequest) => void) | null = null;
/** 还没被面板取走的请求（面板还没挂上时发的）。 */
let pending: ChangesRequest | null = null;

function request(r: ChangesRequest) {
  pending = r;
  openListener?.();
  requestListener?.(r);
}

/** 打开右侧「改动」标签看某一轮的改动，给了 `path`（相对项目根，和改动列表
 *  同一种写法）就定位到那个文件。 */
export function showTurnChanges(sessionId: string, messageId: string, path?: string) {
  request({ view: "turn", turn: { sessionId, messageId }, ...(path ? { path } : {}) });
}

/** 打开右侧「改动」标签的某一页（「环境」面板的"查看"）。 */
export function showChanges(view: "git" | "session") {
  request({ view });
}

/** 在 Riot 里切过分支的会话 → 切到的分支。会话改动的基线是会话第一次改
 *  那个文件之前的内容，换了分支后磁盘上整个变了，diff 会把分支差异也算进来，
 *  面板顶上提示一句。只记这次运行期间的。 */
const switchedBranch = new Map<string, string>();

export function markBranchSwitched(sessionId: string, branch: string) {
  switchedBranch.set(sessionId, branch);
}

/** App 订阅：有定位请求就把抽屉切到「改动」标签。 */
export function subscribeChangeReveal(cb: () => void): () => void {
  openListener = cb;
  return () => {
    if (openListener === cb) openListener = null;
  };
}

/**
 * 侧边抽屉的「改动」，几份分开看：
 *
 * - **Git 改动**：工作区相对 HEAD（或选的分支）的差异。跟着 git 走 ——
 *   用户手改、bash 写盘、重命名检测都在，commit 之后清零。
 * - **会话改动**：**这个会话**经工具动了什么（基线是会话第一次改那个文件
 *   之前的内容，见内核 changes.rs）。commit 了还在，不混别人的改动，不是
 *   git 仓库也能看。
 * - **这一轮**：从某一轮末尾的改动卡点过来才有这一页，只看那一轮改了什么。
 *
 * 各自回答的是不同的问题，不合成一份：合起来就分不清哪些行是这个会话改的。
 *
 * 做成抽屉而不是弹窗：review 是拿着 diff 和对话对照着看的，弹窗把对话
 * 挡住，等于逼人记住一边再去看另一边。
 */
export function GitChangesPanel({
  sessionId,
  /** 变一次就重新拉一次。轮次结束时由外层递增 —— 抽屉是常驻的，
   *  不跟着刷新的话，模型改完文件这里还是上一轮的样子。 */
  refreshKey,
}: {
  sessionId: string;
  refreshKey: number;
}) {
  const { t, tn } = useT();
  const [git, setGit] = useState<GitChanges | null>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  // 手动刷新走同一个 effect —— 两份加载逻辑迟早分叉。
  const [manual, setManual] = useState(0);
  /** 用户选的对比基线。null = 还没选,跟当前分支走。切会话要清掉,
   *  不然上个仓库的分支名会拿去对新仓库 diff。 */
  const [base, setBase] = useState<string | null>(null);
  /** 要定位的文件。nonce 让同一个文件再点一次也能重新滚过去。 */
  // 挂载时取走面板还没挂上时发来的请求（标签刚被它打开）。
  const [initial] = useState(() => {
    const r = pending;
    pending = null;
    return r;
  });
  const [focus, setFocus] = useState<{ path: string; nonce: number } | null>(
    initial?.view === "turn" && initial.path ? { path: initial.path, nonce: 0 } : null,
  );
  /** 从改动卡点过来的落在那一轮；从菜单 / 快捷键开的落在 Git 改动。 */
  const [picked, setView] = useState<ChangesView>(initial?.view ?? "git");
  /** 点过来看的那一轮。切到别的会话就不算数了，这一页跟着收掉。 */
  const [turnRef, setTurnRef] = useState<TurnRef | null>(initial?.view === "turn" ? initial.turn : null);
  const turnId = turnRef?.sessionId === sessionId ? turnRef.messageId : null;
  const view: ChangesView = picked === "turn" && !turnId ? "session" : picked;
  /** 那一轮的改动，带着是哪一轮的：换一轮时不拿旧的顶着。 */
  const [turn, setTurn] = useState<{ id: string; changes: FileChange[] } | null>(null);
  const [turnErr, setTurnErr] = useState("");
  /** 会话改动。只在切到那一页时拉；null = 还没拉到。 */
  const [session, setSession] = useState<FileChange[] | null>(null);
  const [sessionErr, setSessionErr] = useState("");

  useEffect(() => {
    const cb = (r: ChangesRequest) => {
      pending = null;
      setView(r.view);
      if (r.view !== "turn") return;
      setTurnRef(r.turn);
      const path = r.path;
      // 没指定文件就清掉：上一次定位的文件在这一轮里可能也有，不该又被展开。
      setFocus((cur) => (path ? { path, nonce: (cur?.nonce ?? 0) + 1 } : null));
    };
    requestListener = cb;
    return () => {
      if (requestListener === cb) requestListener = null;
    };
  }, []);

  useEffect(() => {
    setBase(null);
  }, [sessionId]);

  useEffect(() => {
    if (view !== "session") return;
    let alive = true;
    setLoading(true);
    sessionChanges(sessionId)
      .then((c) => {
        if (!alive) return;
        setSession(c);
        setSessionErr("");
      })
      .catch((e: unknown) => {
        if (alive) setSessionErr(String(e));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [view, sessionId, refreshKey, manual]);

  useEffect(() => {
    if (view !== "turn" || !turnId) return;
    let alive = true;
    setLoading(true);
    sessionTurnChanges(sessionId, turnId)
      .then((list) => {
        if (!alive) return;
        setTurn({ id: turnId, changes: list[0]?.changes ?? [] });
        setTurnErr("");
      })
      .catch((e: unknown) => {
        if (alive) setTurnErr(String(e));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [view, sessionId, turnId, refreshKey, manual]);

  useEffect(() => {
    if (view !== "git") return;
    // alive 防的是快速切会话：先发的请求后返回，会把新会话的改动
    // 覆盖成旧会话的。
    let alive = true;
    setLoading(true);
    sessionGitChanges(sessionId, base ?? undefined)
      .then((g) => {
        if (!alive) return;
        setGit(g);
        setError("");
        // 第一次回包把实际基线记下来,下拉才有选中项。
        setBase((cur) => cur ?? g.base ?? null);
      })
      .catch((e: unknown) => {
        if (alive) setError(String(e));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [view, sessionId, refreshKey, manual, base]);

  const turnChanges = turn && turn.id === turnId ? turn.changes : null;
  const changes =
    view === "session" ? session : view === "turn" ? turnChanges : git?.repo ? git.changes : null;
  const total = changes?.reduce(
    (acc, c) => ({ added: acc.added + c.added, removed: acc.removed + c.removed }),
    { added: 0, removed: 0 },
  );
  /**
   * 已经问清楚了：这个目录不是 git 仓库。
   *
   * 这时头部只留 Git / 会话 切换（会话改动不靠 git，照样能看）。分支下拉
   * 和统计本来就是空的，只剩一个
   * "重新比对" —— 而这里没有任何可比对的东西，按多少次都是同一句话。
   * 一个按不出结果的按钮配一道分割线，比干净的空面板更让人费解。
   * `git init` 之后不用手动点：轮次结束会刷新，切走再切回来也会重问。
   */
  const notRepo = view === "git" && Boolean(git && !git.repo);

  return (
    <div className="changes-panel">
      <div className="changes-head">
        <div className="app-seg changes-seg" role="tablist">
          {(turnId ? (["git", "session", "turn"] as const) : (["git", "session"] as const)).map((v) => (
            <button
              key={v}
              type="button"
              role="tab"
              aria-selected={view === v}
              className={view === v ? "app-seg-btn active" : "app-seg-btn"}
              onClick={() => setView(v)}
            >
              {v === "git"
                ? t("panels.changes.git")
                : v === "session"
                  ? t("panels.changes.session")
                  : t("panels.changes.turn")}
            </button>
          ))}
        </div>
        {notRepo ? null : (
          <>
            {view === "git" && git?.repo && git.refs?.length ? (
              <FieldSelect
                className="changes-branch"
                title={t("panels.git.base.title")}
                menuMinWidth={240}
                value={base ?? git.base ?? git.refs[0] ?? ""}
                options={git.refs.map((r) =>
                  r === git.branch
                    ? { value: r, label: r, hint: t("panels.git.currentBranch") }
                    : { value: r, label: r },
                )}
                onChange={setBase}
                disabled={loading}
              />
            ) : null}
            {changes?.length && total ? (
              <span className="changes-total">
                {tn("common.files", changes.length)} <span className="add">+{total.added}</span>{" "}
                <span className="del">−{total.removed}</span>
              </span>
            ) : null}
            <span className="changes-head-spacer" />
            <button
              className={loading ? "icon loading" : "icon"}
              onClick={() => setManual((n) => n + 1)}
              disabled={loading}
              title={t("panels.git.recompare")}
            >
              <RefreshIcon />
            </button>
          </>
        )}
      </div>

      {view === "session" ? (
        <div className="changes-body">
          {sessionErr ? (
            <div className="msg error">{t("panels.git.failed", { error: sessionErr })}</div>
          ) : null}
          {!session && !sessionErr ? (
            <div className="changes-empty">{t("panels.git.comparing")}</div>
          ) : null}
          {session?.length === 0 ? (
            <div className="changes-empty">
              {t("panels.changes.sessionEmpty")}
              <div className="changes-hint">{t("panels.changes.sessionScope")}</div>
            </div>
          ) : null}
          {session?.length && switchedBranch.has(sessionId) ? (
            <div className="changes-hint changes-focus-miss">
              {t("panels.changes.branchSwitched", { branch: switchedBranch.get(sessionId) ?? "" })}
            </div>
          ) : null}
          {session?.length ? <FileChangeList changes={session} /> : null}
        </div>
      ) : view === "turn" ? (
        <div className="changes-body">
          {turnErr ? <div className="msg error">{t("panels.git.failed", { error: turnErr })}</div> : null}
          {!turnChanges && !turnErr ? (
            <div className="changes-empty">{t("panels.git.comparing")}</div>
          ) : null}
          {turnChanges?.length === 0 ? (
            <div className="changes-empty">{t("panels.changes.turnEmpty")}</div>
          ) : null}
          {turnChanges?.length ? (
            <FileChangeList key={turnId} changes={turnChanges} focus={focus} />
          ) : null}
        </div>
      ) : (
        <div className="changes-body">
          {error ? (
            <div className="msg error">
              {t("panels.git.failed", { error })}
              {/* 失败不清旧列表（旧的也比空白有用），但得说清下面是旧的 */}
              {git ? <div className="changes-stale">{t("panels.git.stale")}</div> : null}
            </div>
          ) : null}
          {!git && !error ? <div className="changes-empty">{t("panels.git.comparing")}</div> : null}
          {git && !git.repo ? (
            <div className="changes-empty">
              {t("panels.git.notRepo")}
              <div className="changes-hint">{t("panels.git.notRepo.hint")}</div>
            </div>
          ) : null}
          {changes?.length === 0 ? (
            <div className="changes-empty">
              {git?.base && git.base !== git.branch
                ? t("panels.git.noDiffAgainst", { base: git.base })
                : t("panels.git.clean")}
              <div className="changes-hint" title={t("panels.git.scope.title")}>
                {git?.base
                  ? t("panels.git.baseLabel", { base: git.base })
                  : t("panels.git.allUncommitted")}
              </div>
            </div>
          ) : null}
          {changes?.length ? <FileChangeList changes={changes} /> : null}
        </div>
      )}
    </div>
  );
}

function RefreshIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M13.5 8a5.5 5.5 0 1 1-1.6-3.9"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
      <path
        d="M13.5 2v3h-3"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

