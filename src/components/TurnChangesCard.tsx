/**
 * 每轮末尾的改动卡：这一轮改了哪些文件，点一个在右侧看这一轮的 diff。
 *
 * 只说"刚才这一轮"。整个会话累计改了什么、工作区还有什么没提交，在环境栏
 * 和右侧「改动」里看 —— 早先输入框上方还有一个会话累计的标签，和环境栏
 * 是同一份数字，去掉了。
 *
 * 数据由内核比这一轮起点和终点的两份检查点切片得来（见内核 checkpoint.rs
 * 的 turn_changes），重启之后还在，两轮之间用户自己改的不算。
 *
 * 「撤销」只还原这一轮的文件，对话留着；要连对话一起退是提问上的「回退」。
 * 不弹确认：撤完原地就能恢复，文件后来又改过的话内核一个都不动。
 */

import { useEffect, useState } from "react";

import { type FileChange, sessionTurnChanges, type TurnChanges, undoTurn } from "../bridge";
import { useT } from "../i18n";
import { notifyDiskChanged, subscribeDiskChanged } from "../lib/diskChanged";
import { CardFoot } from "./Card";
import { FileChangeList } from "./FileChangeList";
import { showTurnChanges } from "./GitChangesPanel";
import "./cards.css";

const NONE: TurnChanges[] = [];

export interface TurnChangesState {
  turns: TurnChanges[];
  /** 最后一轮的数据是它跑完之后取的。false 时最后一轮先不画：重发同一条
   *  提问时手里那份还是上一次的。 */
  tailReady: boolean;
}

/**
 * 这个会话各轮的改动。空闲时取：一轮跑完、回退 / 重做（`rev` 变）、切回来、
 * 撤销或盘上的文件可能变了（撤没撤要看盘上，见内核 undo_state）。
 */
export function useTurnChanges({
  sessionId,
  busy,
  rev,
  visible,
}: {
  sessionId: string;
  busy: boolean;
  rev: number;
  visible: boolean;
}): TurnChangesState {
  const [state, setState] = useState<TurnChangesState>({ turns: NONE, tailReady: false });
  const [disk, setDisk] = useState(0);
  useEffect(() => subscribeDiskChanged(() => setDisk((n) => n + 1)), []);
  useEffect(() => {
    if (busy) {
      setState((s) => (s.tailReady ? { ...s, tailReady: false } : s));
      return;
    }
    if (!visible) return;
    let alive = true;
    sessionTurnChanges(sessionId).then(
      (turns) => alive && setState({ turns, tailReady: true }),
      // 新会话还没进内核，或者宿主断开：没有卡片就是了，不值得报错。
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [sessionId, busy, rev, visible, disk]);
  return state;
}

/**
 * 每张卡落在界面的第几轮末尾。`userIds[i]` 是第 i 轮开头那条用户消息的
 * 条目 id（消息 id，或加 `-u3` 后缀），不是提问开头的是 undefined；
 * `answered[i]` 是这一轮除了提问还有没有别的 —— 回退之后只剩提问，改动
 * 已经撤掉了，不画。
 */
export function placeTurnChanges(
  list: TurnChanges[],
  userIds: (string | undefined)[],
  answered: boolean[],
): Map<number, TurnChanges> {
  const at = new Map<string, number>();
  userIds.forEach((id, i) => {
    if (id) at.set(id.replace(/-u\d*$/, ""), i);
  });
  const out = new Map<number, TurnChanges>();
  for (const tc of list) {
    if (tc.changes.length === 0) continue;
    const spans = [tc.messageId, ...(tc.followUps ?? [])].flatMap((id) => at.get(id) ?? []);
    if (!spans.some((i) => answered[i])) continue;
    out.set(Math.max(...spans), tc);
  }
  return out;
}

/** 先列几个，更多的收起。只多出一个的不收：为一行让人点一下不值。 */
const SHOWN = 5;

function shownCount(total: number): number {
  return total > SHOWN + 1 ? SHOWN : total;
}

/** 卡片大概多高，给还没渲染过的轮估占位高度用（见 Transcript 的 turnHeights）。 */
export function turnChangesHeight(tc: TurnChanges): number {
  const n = tc.changes.length;
  return 62 + shownCount(n) * 28 + (shownCount(n) < n ? 32 : 0);
}

export function sumChanges(changes: FileChange[]): { added: number; removed: number } {
  return changes.reduce((acc, c) => ({ added: acc.added + c.added, removed: acc.removed + c.removed }), {
    added: 0,
    removed: 0,
  });
}

export function TurnChangesCard({
  sessionId,
  turn,
  busy,
}: {
  sessionId: string;
  turn: TurnChanges;
  /** 会话在跑轮：这时动文件会和模型打架，内核也会拒绝。 */
  busy: boolean;
}) {
  const { t, tn } = useT();
  const [all, setAll] = useState(false);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState("");
  const { changes, messageId, undo } = turn;
  const undone = undo === "undone";
  // 重取过数据，上次为什么没成就过时了（比如挡着的那一轮已经撤掉）。
  useEffect(() => setError(""), [turn]);
  const total = sumChanges(changes);
  const shown = all ? changes.length : shownCount(changes.length);
  const rest = changes.length - shownCount(changes.length);
  const toggle = () => {
    if (working) return;
    setWorking(true);
    setError("");
    undoTurn(sessionId, messageId, undone)
      // 卡片、右侧的改动和预览、环境栏都从盘上重读。
      .then(notifyDiskChanged, (e: unknown) => setError(String(e)))
      .finally(() => setWorking(false));
  };
  return (
    <div className="cc cc-changes" data-undone={undone ? "" : undefined}>
      <div className="cc-changes-head">
        <span className="cc-changes-title">
          {tn(undone ? "transcript.turnChanges.undone" : "transcript.turnChanges.title", changes.length)}
        </span>
        <span className="change-stat">
          <span className="add">+{total.added}</span> <span className="del">−{total.removed}</span>
        </span>
        <span className="cc-spacer" />
        {undo === "unavailable" ? null : (
          <button
            type="button"
            className="cc-changes-view"
            disabled={busy}
            aria-busy={working}
            title={
              busy
                ? t("transcript.turnChanges.undoBusy")
                : undone
                  ? t("transcript.turnChanges.redoTitle")
                  : t("transcript.turnChanges.undoTitle")
            }
            onClick={toggle}
          >
            {undone ? t("transcript.turnChanges.redo") : t("transcript.turnChanges.undo")}
          </button>
        )}
        <button type="button" className="cc-changes-view" onClick={() => showTurnChanges(sessionId, messageId)}>
          {t("transcript.turnChanges.view")}
        </button>
      </div>
      <div className="cc-changes-list">
        <FileChangeList
          changes={changes.slice(0, shown)}
          onOpen={(path) => showTurnChanges(sessionId, messageId, path)}
        />
      </div>
      {rest > 0 ? (
        <button type="button" className="cc-more" onClick={() => setAll((v) => !v)} aria-expanded={all}>
          {all ? t("common.less") : tn("transcript.turnChanges.more", rest)}
        </button>
      ) : null}
      {error ? (
        <CardFoot icon="error" tone="danger" state="fail">
          {error}
        </CardFoot>
      ) : null}
    </div>
  );
}
