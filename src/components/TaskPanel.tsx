import { memo, useState } from "react";

import { type BackgroundTaskStatus, type BackgroundTaskView, renderUiText } from "../bridge";
import type { Item } from "../hooks/useSession";
import { type MessageKey, t, useT } from "../i18n";
import { openSubagent } from "../lib/subagentLink";
import { Chevron } from "./Chevron";
import type { TraySection } from "./composer/StatusTray";
import { MultitaskIcon, StopIcon } from "./icons";
import { Markdown } from "./Markdown";
import { SmoothFold } from "./SmoothFold";

type NoticeItem = Extract<Item, { kind: "task_notice" }>;

/** 后台任务全部结束后，托盘里的标签再留多久。够看清"跑完了 / 失败了"，
 *  和输入框上方一次性提示停留的时间一档（ComposerDock 的 NOTE_MS）。 */
const DONE_LINGER_MS = 6000;

/** 状态词。渲染时才查词，调用方所在的组件负责订阅语言。 */
export function statusLabel(s: BackgroundTaskStatus): string {
  switch (s) {
    case "running":
      return t("common.running");
    case "completed":
      return t("transcript.task.status.completed");
    case "failed":
      return t("common.failed");
    case "cancelled":
      return t("transcript.task.status.cancelled");
  }
}

export function kindLabel(kind: string): string {
  switch (kind) {
    case "explore":
      return t("transcript.task.kind.explore");
    case "fork":
      return t("transcript.task.kind.fork");
    case "shell":
      return t("transcript.task.kind.shell");
    default:
      return t("transcript.task.kind.run");
  }
}

/** 通知卡标题："后台任务 + 结束态"，各语言按整句翻。 */
function noticeLabelKey(s: BackgroundTaskStatus): MessageKey {
  switch (s) {
    case "running":
      return "transcript.taskNotice.running";
    case "completed":
      return "transcript.taskNotice.completed";
    case "failed":
      return "transcript.taskNotice.failed";
    case "cancelled":
      return "transcript.taskNotice.cancelled";
  }
}

/**
 * 后台子 agent 的完成通知卡片。
 *
 * 模型收到的是同一份汇报，用户也该看得到 —— 但它不是用户说的话，不能
 * 画成用户气泡；也不是模型说的话。默认折叠：主 agent 被叫醒之后会接着
 * 综合，汇报原文是"证据"，要看再点开。失败的默认展开 —— 失败原因是
 * 用户当下最想知道的。
 */
export const TaskNoticeCard = memo(function TaskNoticeCard({ item }: { item: NoticeItem }) {
  const { t } = useT();
  const [open, setOpen] = useState(item.status === "failed");
  return (
    <div className={`task-notice task-notice-${item.status}`}>
      <button
        type="button"
        className="task-notice-head"
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
      >
        <Chevron open={open} />
        <span className={`task-notice-icon task-notice-icon-${item.status}`} aria-hidden>
          {item.status === "completed" ? "✓" : item.status === "cancelled" ? "◦" : "✕"}
        </span>
        <span className="task-notice-label">{t(noticeLabelKey(item.status))}</span>
        <span className="task-notice-title">
          {item.title}
        </span>
        {/* 点 id 打开那个子 agent 的完整会话（不是展开汇报）。span 而不是
            button：外层已经是 button，button 套 button 是非法 HTML。
            后台命令没有会话，输出就在展开的正文里。 */}
        {item.taskKind === "shell" ? null : (
          <span
            className="task-notice-id task-link"
            role="link"
            tabIndex={0}
            title={t("transcript.task.openSession")}
            onClick={(e) => {
              e.stopPropagation();
              openSubagent(item.agentId, item.title);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.stopPropagation();
                openSubagent(item.agentId, item.title);
              }
            }}
          >
            {t("transcript.taskNotice.view")}
          </span>
        )}
      </button>
      <SmoothFold open={open}>
        <div className="task-notice-body">
          <Markdown text={item.text} breaks />
        </div>
      </SmoothFold>
    </div>
  );
});

/**
 * 托盘里的「后台任务」一类：这个会话里在跑 / 刚跑完的子 agent 和后台命令。
 *
 * 和排队一样放在输入框上方 —— 它们回答同一类问题："除了眼前这条回答，
 * 还有什么在进行"。运行中的一行直播它在做什么（最近调的工具、刚说的第
 * 一句），带停止键；结束的留一行状态。
 *
 * 全部结束后这一类只再留 [`DONE_LINGER_MS`]，然后自己走（正在看它时不走，
 * 见 TraySection.dismiss）：结束的任务在对话里有通知卡片，汇报、子 agent
 * 的会话都从那里看，这里只是状态灯 —— 灯亮过就够了，不该等人来关。想
 * 早点关可以点 ×。还有任务在跑时，结束的陪着一起列，不单独清。
 *
 * 有任务在跑时不给收起键 —— 这里是用户唯一能停掉它们的地方；在跑时也
 * 默认展开（排在任务清单之后，见 TraySection.autoOpen）。
 *
 * 挂载那一刻已经结束的任务视同收起过：登记表跟着会话落盘，重启 / 切回
 * 会话拿到的快照里带着以前所有跑完的后台任务，每打开一个老会话就冒一次
 * "N 个后台任务已结束"是噪音 —— 它们的汇报早就以通知卡片躺在对话里，
 * 子 agent 的会话也从 Task 卡片和通知卡片点得开。挂载时有任务在跑就不
 * 这么做：用户回来是想看全貌，结束的和跑着的一起列。
 */
export function useTasksSection(
  tasks: BackgroundTaskView[],
  onCancel: (agentId: string) => void,
): TraySection | null {
  const { t, tn } = useT();
  const [dismissedAt, setDismissedAt] = useState<number | null>(() =>
    tasks.some((x) => x.background && x.status === "running") ? null : Date.now(),
  );
  // 只列后台的：同步子 agent 在对话流里有自己的 Task 卡片直播，再进来是重复。
  const background = tasks.filter((x) => x.background);
  const running = background.filter((x) => x.status === "running");
  // "收起"只收结束的：记下收起那一刻，之后结束的任务照常出现。
  const shown = background.filter(
    (x) =>
      x.status === "running" ||
      dismissedAt === null ||
      (x.finished_at_ms ?? 0) > dismissedAt,
  );
  if (shown.length === 0) return null;

  return {
    id: "tasks",
    icon: <MultitaskIcon />,
    // 「在跑」由图标上的呼吸点表达，标签只写「后台 N」；完整说法在悬停提示里。
    label:
      running.length > 0
        ? t("transcript.tray.background", { count: running.length })
        : t("transcript.tray.backgroundDone", { count: shown.length }),
    hint:
      running.length > 0
        ? tn("transcript.taskPanel.running", running.length)
        : tn("transcript.taskPanel.finished", shown.length),
    live: running.length > 0,
    autoOpen: running.length > 0,
    body: (
      <div className="task-panel">
        {shown.map((task) => (
          <TaskRow key={task.id} task={task} onCancel={onCancel} />
        ))}
      </div>
    ),
    ...(running.length === 0
      ? {
          dismiss: {
            title: t("transcript.taskPanel.dismissTitle"),
            onClick: () => setDismissedAt(Date.now()),
            autoAfterMs: DONE_LINGER_MS,
          },
        }
      : {}),
  };
}

/** 一个后台任务的一行。 */
function TaskRow({
  task,
  onCancel,
}: {
  task: BackgroundTaskView;
  onCancel: (agentId: string) => void;
}) {
  const { t, tn } = useT();
  return (
    <div className={`queue-row task-row task-row-${task.status}`}>
      <span
        className={task.status === "running" ? "task-dot tool-icon-spin" : "task-dot"}
        aria-hidden
      >
        {task.status === "running" ? "◐" : task.status === "completed" ? "✓" : "✕"}
      </span>
      <span className="task-kind">{kindLabel(task.kind)}</span>
      {/* 后台命令没有会话可点开：标题只是标题，活动列显示命令本身。 */}
      {task.kind === "shell" ? (
        <span className="task-title">
          <span className="task-title-text">{task.title}</span>
        </span>
      ) : (
        <button
          type="button"
          className="task-title task-link"
          title={t("transcript.task.openSession")}
          onClick={() => openSubagent(task.id, task.title)}
        >
          {/* 流光挂在里层 span 上：挂在 button 自己身上的话，全局
              button:hover 的 background 简写会把 background-clip:text
              重置掉，而字的填充色还是透明 —— 悬停时字直接消失。 */}
          <span className="task-title-text">{task.title}</span>
        </button>
      )}
      {/* 它自己的清单进度。「转到后台」之后前台不再显示那份清单
          （见 TodoPanel），进度就看这里。 */}
      {task.status === "running" && task.todo ? (
        <span
          className="task-todo"
          title={t("transcript.task.todoProgress", {
            done: task.todo.done,
            total: task.todo.total,
          })}
        >
          <span className="task-todo-count">
            {task.todo.done}/{task.todo.total}
          </span>
          {task.todo.current ? <span className="task-todo-current">{task.todo.current}</span> : null}
        </span>
      ) : null}
      <span className="task-activity">
        {task.status === "running" ? renderUiText(task.activity) : statusLabel(task.status)}
      </span>
      <span className="task-meta">{task.tool_uses > 0 ? tn("transcript.steps", task.tool_uses) : ""}</span>
      {task.status === "running" ? (
        <span className="queue-actions task-actions">
          <button
            type="button"
            title={t("transcript.taskPanel.stopTitle")}
            aria-label={t("common.stop")}
            onClick={() => onCancel(task.id)}
          >
            <StopIcon />
          </button>
        </span>
      ) : null}
    </div>
  );
}
