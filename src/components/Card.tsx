//! 对话里所有卡片共用的零件：图标、状态图标、带折叠的代码框。样式在
//! cards.css（前缀 cc-），设计稿是 docs/cards-redesign.html。
//!
//! 图标一律放在标题文字的最前面、和字同一行，不单独占一列 —— 占列的话
//! 标题一折行、下面一有正文，图标底下就空出一条，左边留白比右边宽一截。

import { type ReactNode, useLayoutEffect, useRef, useState } from "react";

import { useT } from "../i18n";
import "./cards.css";

const PATHS = {
  shield: "M8 1.8 13 3.6v4c0 3.2-2.1 5.4-5 6.6-2.9-1.2-5-3.4-5-6.6v-4zM8 5.2v3.2M8 10.7h.01",
  ask: "M14.2 8A6.2 6.2 0 1 1 1.8 8a6.2 6.2 0 0 1 12.4 0zM6.2 6.3a1.9 1.9 0 1 1 2.6 1.8c-.5.2-.8.6-.8 1.1M8 11.3h.01",
  trash: "M2.8 4.2h10.4M6.2 4V2.6h3.6V4M4.2 4.4l.6 9h6.4l.6-9M6.6 7v4M9.4 7v4",
  key: "M8.1 10.8a2.9 2.9 0 1 1-5.8 0 2.9 2.9 0 0 1 5.8 0zM7.4 8.6l5.8-5.8M10.6 5.4l2 2",
  swap: "M2.5 5.5h10M10 3l2.5 2.5L10 8M13.5 10.5h-10M6 8l-2.5 2.5L6 13",
  flag: "M14.2 8A6.2 6.2 0 1 1 1.8 8a6.2 6.2 0 0 1 12.4 0zM5.3 8.2l1.9 1.9 3.6-4",
  plan: "M2.6 4.4h.01M6 4.4h7.4M2.6 8h.01M6 8h7.4M2.6 11.6h.01M6 11.6h7.4",
  warn: "M8 2.2 14.2 13H1.8zM8 6.4v3.2M8 11.3h.01",
  info: "M14.2 8A6.2 6.2 0 1 1 1.8 8a6.2 6.2 0 0 1 12.4 0zM8 7.4v3.6M8 5h.01",
  ok: "m3.2 8.6 3.1 3.1 6.5-7",
  error: "m4 4 8 8M12 4l-8 8",
  running: "M8 2a6 6 0 1 0 6 6",
  stopped: "M13.6 8A5.6 5.6 0 1 1 2.4 8a5.6 5.6 0 0 1 11.2 0zM5.6 8h4.8",
  ring: "M12.5 8a4.5 4.5 0 1 1-9 0 4.5 4.5 0 0 1 9 0z",
} as const;

export type CardIconName = keyof typeof PATHS;

export function CardGlyph({ name, size = 16 }: { name: CardIconName; size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" fill="none" aria-hidden>
      <path d={PATHS[name]} stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

/** 标题最前面的图标。颜色只说一件事：这张卡是什么性质。 */
export function CardIcon({
  name,
  tone,
}: {
  name: CardIconName;
  tone?: "accent" | "warn" | "danger" | "ok";
}) {
  return (
    <span className={tone ? `cc-ico cc-${tone}` : "cc-ico"} aria-hidden>
      <CardGlyph name={name} />
    </span>
  );
}

export type CardStatus = "running" | "ok" | "error" | "stopped";

const STATUS_TONE = { running: "cc-warn cc-spin", ok: "cc-ok", error: "cc-danger", stopped: "" } as const;

export function StatusIcon({ status }: { status: CardStatus }) {
  return (
    <span className={`cc-ico ${STATUS_TONE[status]}`} aria-hidden>
      <CardGlyph name={status} />
    </span>
  );
}

/** 收起时露几行。行高和 cards.css 的 `.cc-well pre` 一致。 */
const FOLD_LINES = 8;
const LINE_PX = 20;

/**
 * 将要执行 / 写入的原文。长的先收起，并写明一共多少行。
 *
 * `[约束]` 收起必须看得出来：早先是限高、框内滚动，macOS 的滚动条平时
 * 不显示，用户以为看到的就是全部，等于让他盲签。只多出一两行的不收，
 * 为两行让人点一下不值。
 */
export function CodeWell({
  text,
  note,
  children,
}: {
  text: string;
  /** 给到手的就不是全文（内核截过）时的说明。常显，收起时也看得到。 */
  note?: string;
  children?: ReactNode;
}) {
  const { t, tn } = useT();
  const ref = useRef<HTMLPreElement>(null);
  const [long, setLong] = useState(false);
  const [open, setOpen] = useState(false);

  // 折行之后才知道占几行，所以量高度；列宽变了（拖侧栏）要重量。
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const measure = () => setLong(el.scrollHeight > (FOLD_LINES + 2) * LINE_PX + 18);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [text]);

  const lines = text.split("\n").length;
  return (
    <div className={long ? (open ? "cc-well open" : "cc-well folded") : "cc-well"}>
      <pre ref={ref}>{children ?? text}</pre>
      {note ? <div className="cc-well-note">{note}</div> : null}
      {long ? (
        <button type="button" className="cc-more" onClick={() => setOpen((v) => !v)} aria-expanded={open}>
          {open
            ? t("common.less")
            : note
              ? t("common.expand")
              : lines > FOLD_LINES
                ? tn("transcript.preview.showAll", lines)
                : t("transcript.preview.showAllText")}
        </button>
      ) : null}
    </div>
  );
}

/**
 * 代码块 / 组件底部的条：一句话 + 右侧的按钮。图标同样并进文字行，话长了
 * 折行回到左边缘；窄栏里按钮换到下一行。
 */
export function CardFoot({
  icon,
  tone,
  state,
  warn = false,
  boxed = false,
  label,
  actions,
  children,
}: {
  /** 图标名；`live` 是运行中的呼吸点。 */
  icon: CardIconName | "live";
  tone?: "accent" | "warn" | "danger" | "ok";
  state?: string;
  /** 高风险确认：铺一条淡黄底。 */
  warn?: boolean;
  /** 不在代码块里、自己带框（组件的询问条）。 */
  boxed?: boolean;
  /** 有就是一个要用户回答的询问，读屏按 alertdialog 念。 */
  label?: string;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div
      className={["cc-foot", warn && "warn", boxed && "boxed"].filter(Boolean).join(" ")}
      data-state={state}
      {...(label ? { role: "alertdialog", "aria-label": label } : {})}
    >
      <div className="cc-foot-text">
        {icon === "live" ? (
          <span className="cc-ico" aria-hidden>
            <span className="run-dot" />
          </span>
        ) : (
          <CardIcon name={icon} {...(tone ? { tone } : {})} />
        )}
        {children}
      </div>
      {actions ? <div className="cc-foot-acts">{actions}</div> : null}
    </div>
  );
}

/** 把界面文案里的 `反引号` 画成等宽字。别的 markdown 一律按原文显示。 */
export function TickText({ text }: { text: string }) {
  return (
    <>
      {text.split(/(`[^`\n]+`)/).map((part, i) =>
        part.length > 2 && part.startsWith("`") && part.endsWith("`") ? <code key={i}>{part.slice(1, -1)}</code> : part,
      )}
    </>
  );
}
