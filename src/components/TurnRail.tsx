/**
 * 轮次导航：对话流左缘竖着的一列刻度，一轮对话一格。眼前这几轮是亮的；
 * 指上去附近的刻度像 Dock 一样鼓起来，旁边出一张卡片（问了什么、回答
 * 开头说了什么、第几轮），点一下跳过去。长会话里找"我那句话在哪"不用
 * 再一路往上翻。
 *
 * 形态照 Codex 桌面端（从它的安装包里读出来的）：平时是一列很淡的短横，
 * 不跟正文抢眼；轮数多了限高，这一列自己滚，上下渐隐。和它不一样的一处：
 * 它的放大是按格跳的四档，这里按指针离每一格有多远连续地算 —— 指针在
 * 这一列上滑的时候，鼓起来的那个包是跟着手走的。
 *
 * 早先照 Antigravity 画成一列圆点，试过，不好看：几十个一样大的实心点
 * 排成一串很抢眼，像一条虚线贴在正文旁边；指上去只有一个点变大，反馈也
 * 弱。短横平时几乎隐形，要用的时候才长出来。
 *
 * 哪些轮算一格、卡片里显示什么、哪几轮算眼前、鼓多少，这些不碰 DOM 的
 * 规则在 lib/turnRail。这里只管观察、定位和交互。
 */

import {
  memo,
  type KeyboardEvent,
  type PointerEvent,
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import { useT } from "../i18n";
import { MIN_RAIL_TURNS, tickSwell, type TurnPeek, visibleRange } from "../lib/turnRail";

/** 这一列（按刻度拉满时的宽度算）和正文之间至少留这么宽。不够就整列不画。 */
const MIN_GAP = 6;
/** 对话区矮过这个数也不画：放不下几格，卡片也没地方出。 */
const MIN_HEIGHT = 160;
/** 指上去多久才出卡片。指针只是路过这一列时不该一路闪卡片。 */
const OPEN_DELAY_MS = 80;
/** 指针上下各几格以内的刻度要重算（tickSwell 在三格半开外就是 0 了）。 */
const SWELL_REACH = 4;

/** 事件落在哪一格上。 */
function tickKey(target: EventTarget | null): string | null {
  return target instanceof Element
    ? (target.closest<HTMLElement>("[data-turn-tick]")?.dataset["turnTick"] ?? null)
    : null;
}

/**
 * 那一列刻度。单拆出来并 memo：卡片开合、换一格悬停都只动外层的状态，
 * 几百格不该跟着重画。鼓起来的长度也不经过这里 —— 那是直接写在每一格
 * 上的 CSS 变量（见 TurnRail 的 swell）。
 */
const Ticks = memo(function Ticks({
  keys,
  from,
  to,
  label,
}: {
  keys: readonly string[];
  /** 眼前这几轮的首尾（含）。 */
  from: number;
  to: number;
  label: (index: number) => string;
}) {
  return (
    <>
      {keys.map((key, i) => (
        <li key={key}>
          <button
            type="button"
            className="turn-rail-tick"
            data-turn-tick={key}
            aria-label={label(i)}
            aria-current={i >= from && i <= to ? "true" : undefined}
            // 整列只占一个 Tab 位（眼前的第一轮），列内用 ↑ / ↓ 走。每一格
            // 都能 Tab 到的话，一百轮的会话要按一百下才出得去。
            tabIndex={i === from ? 0 : -1}
          >
            <span aria-hidden />
          </button>
        </li>
      ))}
    </>
  );
});

export const TurnRail = memo(function TurnRail({
  box,
  turnKeys,
  peek,
  onJump,
}: {
  /** 对话流的滚动容器。 */
  box: RefObject<HTMLElement | null>;
  /**
   * 算一格的那些轮的 key，按对话顺序（就是 `.turn` 上的 data-turn-key）。
   * `[约束]` 引用要稳定，只在轮的集合变了时换 —— 生成中 Transcript 每帧
   * 重渲染，每次给个新数组的话这里的观察器就每帧重建一遍。
   */
  turnKeys: readonly string[];
  /** 取一轮在卡片里的内容。悬停时才调，所以不用跟着对话内容更新。 */
  peek: (key: string) => TurnPeek | null;
  /** 跳到这一轮。 */
  onJump: (key: string) => void;
}) {
  const { t } = useT();
  const navRef = useRef<HTMLElement>(null);
  const listRef = useRef<HTMLOListElement>(null);
  const cardRef = useRef<HTMLDivElement>(null);
  const total = turnKeys.length;
  const enough = total >= MIN_RAIL_TURNS;

  /** 眼前是哪几轮（序号的首尾）。没量出来之前按最后一轮：会话打开时停在底部。 */
  const [seen, setSeen] = useState<readonly [number, number] | null>(null);
  // 轮的集合刚变、观察器还没回话的那一拍，记着的序号可能已经越界。
  const from = Math.min(seen?.[0] ?? total - 1, total - 1);
  const to = Math.min(seen?.[1] ?? total - 1, total - 1);

  useEffect(() => {
    const scroller = box.current;
    if (!scroller || !enough || typeof IntersectionObserver !== "function") return;
    const index = new Map<Element, number>();
    const visible = new Set<number>();
    // 顶上让出 48px：上一轮只剩最后一两行还露着时，它已经不算眼前的了。
    // 底下让出压在输入区后面的那一截（styles.css 的 --dock-tuck，经
    // scroll-padding-bottom 读出来是像素值）：露在那里的看不见。
    const tuck = Math.round(parseFloat(getComputedStyle(scroller).scrollPaddingBottom) || 0);
    const io = new IntersectionObserver(
      (entries) => {
        for (const e of entries) {
          const i = index.get(e.target);
          if (i === undefined) continue;
          if (e.isIntersecting) visible.add(i);
          else visible.delete(i);
        }
        // 一轮都没露着（面板隐藏着、正滚过第一条提问之前的东西）：留着上一次的。
        const next = visibleRange(visible);
        if (next) setSeen((was) => (was && was[0] === next[0] && was[1] === next[1] ? was : next));
      },
      { root: scroller, rootMargin: `-48px 0px -${tuck}px 0px` },
    );
    const order = new Map(turnKeys.map((key, i) => [key, i]));
    for (const el of scroller.querySelectorAll<HTMLElement>(".turn[data-turn-key]")) {
      const i = order.get(el.dataset["turnKey"] ?? "");
      if (i === undefined) continue;
      index.set(el, i);
      io.observe(el);
    }
    return () => io.disconnect();
  }, [box, turnKeys, enough]);

  /** 这一列放不下、自己在滚时，上下哪头还有刻度没露出来（CSS 按它画渐隐）。 */
  const syncFade = useCallback(() => {
    const list = listRef.current;
    if (!list) return;
    const max = list.scrollHeight - list.clientHeight;
    const above = max > 1 && list.scrollTop > 1;
    const below = max > 1 && list.scrollTop < max - 1;
    const fade = above && below ? "both" : above ? "top" : below ? "bottom" : "";
    if (fade) list.dataset["fade"] = fade;
    else delete list.dataset["fade"];
  }, []);

  // 放不放得下。直接写 DOM 属性、不走状态（同 lib/chatColWidth）：拖侧栏、
  // 拖窗口时宽度每帧在变。ResizeObserver 在布局之后、绘制之前回调，同一
  // 帧里就藏掉 / 露出来。
  useLayoutEffect(() => {
    const nav = navRef.current;
    const scroller = box.current;
    const col = scroller?.querySelector(".thread-col");
    if (!nav || !scroller || !col) return;
    const sync = () => {
      const rail = nav.getBoundingClientRect();
      const gap = col.getBoundingClientRect().left - rail.right;
      nav.dataset["fits"] = String(gap >= MIN_GAP && rail.height >= MIN_HEIGHT);
      syncFade();
    };
    sync();
    const ro = new ResizeObserver(sync);
    // 正文那一列是居中的：对话区变宽时它自己的尺寸不变，只是往右挪了，
    // 所以滚动容器也要看着。这一列的高度跟着对话区走，看它自己就行。
    ro.observe(scroller);
    ro.observe(col);
    ro.observe(nav);
    return () => ro.disconnect();
  }, [box, enough, syncFade]);

  /** 指针在这一列上的竖直位置（视口坐标）。null = 不在这一列上。 */
  const pointerY = useRef<number | null>(null);

  // 眼前的那几轮换了：这一列在滚的话，把亮着的那段带进来放到中间。指针
  // 正停在这一列上时不动 —— 手正要点的那一格不能自己跑掉。
  useLayoutEffect(() => {
    const list = listRef.current;
    const first = list?.children[from];
    const last = list?.children[to];
    // 两样都看：记着的位置可能是过期的（指针在这一列被藏起来的那一刻还在
    // 上面，收不到 pointerleave），那样的话这一列就再也不跟着滚了。
    const pointing = pointerY.current !== null && !!list?.matches(":hover");
    if (list && first instanceof HTMLElement && last instanceof HTMLElement && !pointing) {
      const max = list.scrollHeight - list.clientHeight;
      const edge = 20;
      const top = first.offsetTop;
      const bottom = last.offsetTop + last.offsetHeight;
      const inView =
        top >= list.scrollTop + (list.scrollTop > 0 ? edge : 0) &&
        bottom <= list.scrollTop + list.clientHeight - (list.scrollTop < max ? edge : 0);
      if (max > 1 && !inView) {
        list.scrollTop = Math.max(0, Math.min(max, (top + bottom) / 2 - list.clientHeight / 2));
      }
    }
    syncFade();
  }, [from, to, total, syncFade]);

  /** 上一次鼓起来的是第几格到第几格（下次先把落在外面的收回去）。 */
  const swollen = useRef<readonly [number, number] | null>(null);
  /**
   * 把 `pos`（第几格，带小数：2.5 是第三格的正中）附近的刻度鼓起来；null =
   * 全收回去。写的是每一格上的 `--near`（0–1），长度和亮度由 CSS 按它算。
   *
   * 直接写 DOM、不走状态：指针每挪一下都要算，走状态就是每次指针事件
   * 重渲染一遍。React 不管这个属性，重渲染也不会把它冲掉。
   */
  const swell = useCallback((pos: number | null) => {
    const rows = listRef.current?.children;
    if (!rows) return;
    const lo = pos === null ? 0 : Math.max(0, Math.floor(pos - SWELL_REACH));
    const hi = pos === null ? -1 : Math.min(rows.length - 1, Math.ceil(pos + SWELL_REACH));
    const was = swollen.current;
    if (was) {
      for (let i = was[0]; i <= was[1]; i++) {
        const row = rows[i];
        if ((i < lo || i > hi) && row instanceof HTMLElement) row.style.removeProperty("--near");
      }
    }
    if (pos !== null) {
      for (let i = lo; i <= hi; i++) {
        const row = rows[i];
        if (row instanceof HTMLElement) row.style.setProperty("--near", tickSwell(i + 0.5 - pos).toFixed(3));
      }
    }
    swollen.current = lo <= hi ? [lo, hi] : null;
  }, []);

  /** 卡片开在哪一格上。 */
  const [open, setOpen] = useState<string | null>(null);
  const openTimer = useRef(0);
  /** 指针此刻停在哪一格上（卡片可能还在等那 80ms，没开）。 */
  const hovered = useRef<string | null>(null);
  const closeCard = useCallback(() => {
    window.clearTimeout(openTimer.current);
    hovered.current = null;
    setOpen(null);
  }, []);
  useEffect(() => () => window.clearTimeout(openTimer.current), []);

  const openIndex = open === null ? -1 : turnKeys.indexOf(open);
  const card = useMemo(
    () => (open !== null && openIndex >= 0 ? peek(open) : null),
    [open, openIndex, peek],
  );

  // 卡片竖直方向对着它的那一格，又不出对话区：靠近上下两头时卡片往里收。
  // 卡片多高要排完才知道，所以在绘制之前量了再写位置。
  useLayoutEffect(() => {
    const nav = navRef.current;
    const el = cardRef.current;
    const row = listRef.current?.children[openIndex];
    if (!nav || !el || !row) return;
    const rail = nav.getBoundingClientRect();
    const r = row.getBoundingClientRect();
    const h = el.offsetHeight;
    const top = Math.max(8, Math.min(r.top + r.height / 2 - rail.top - h / 2, rail.height - h - 8));
    el.style.top = `${Math.round(top)}px`;
  }, [openIndex, card]);

  /**
   * 按指针此刻的位置更新：哪几格鼓起来、卡片开在哪一格。指针挪了、或者
   * 这一列在指针底下滚了，都走这里。
   */
  const track = () => {
    const list = listRef.current;
    const y = pointerY.current;
    if (!list || y === null) return;
    // 一格多高从 DOM 上量，不在这里再写一遍 CSS 里的数。
    const row = (list.firstElementChild as HTMLElement | null)?.offsetHeight || 10;
    const pos = (y - list.getBoundingClientRect().top + list.scrollTop) / row;
    swell(pos);
    const key = turnKeys[Math.max(0, Math.min(total - 1, Math.floor(pos)))] ?? null;
    if (key === hovered.current) return;
    hovered.current = key;
    window.clearTimeout(openTimer.current);
    // 卡片已经开着：沿着这一列滑过去时立刻换，再等一遍反而像卡住了。
    if (open !== null) setOpen(key);
    else openTimer.current = window.setTimeout(() => setOpen(key), OPEN_DELAY_MS);
  };

  const leave = () => {
    pointerY.current = null;
    swell(null);
    closeCard();
  };

  const onPointerMove = (e: PointerEvent) => {
    // 触屏没有悬停：点一下就是跳，不先鼓起来出卡片。
    if (e.pointerType !== "mouse") return;
    pointerY.current = e.clientY;
    track();
  };

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.altKey || e.metaKey || e.ctrlKey || e.shiftKey) return;
    if (!["ArrowUp", "ArrowDown", "Home", "End"].includes(e.key)) return;
    const ticks = Array.from(listRef.current?.querySelectorAll<HTMLElement>("[data-turn-tick]") ?? []);
    const at = ticks.indexOf(document.activeElement as HTMLElement);
    if (at < 0) return;
    e.preventDefault();
    const next =
      e.key === "ArrowUp" ? at - 1 : e.key === "ArrowDown" ? at + 1 : e.key === "Home" ? 0 : ticks.length - 1;
    ticks[Math.max(0, Math.min(ticks.length - 1, next))]?.focus();
  };

  const label = useCallback(
    (index: number) => t("transcript.turnRail.jump", { n: index + 1, total }),
    [t, total],
  );

  if (!enough) return null;

  return (
    <nav className="turn-rail" ref={navRef} aria-label={t("transcript.turnRail.label")}>
      {/* 事件挂在列表上、按落点认是哪一格，不给几百格各挂一组。 */}
      <ol
        className="turn-rail-list"
        ref={listRef}
        // 这一列自己的滚动不画滚动条（见 main.tsx 的 overlay 滚动条）。
        data-no-scrollbar=""
        onPointerMove={onPointerMove}
        onPointerLeave={leave}
        onClick={(e) => {
          const key = tickKey(e.target);
          if (key === null) return;
          // 收掉卡片，并记着指针还停在这一格上：不然手稍微一抖，刚收掉的
          // 卡片又在落点旁边弹出来。挪到别的格才重新出。
          window.clearTimeout(openTimer.current);
          hovered.current = key;
          setOpen(null);
          onJump(key);
        }}
        // 键盘走到的那一格同样鼓起来、出卡片。只认键盘来的焦点：鼠标点过
        // 的格子会留着焦点，卡片就一直挂在那儿。
        onFocus={(e) => {
          const key = tickKey(e.target);
          if (key === null || !e.target.matches(":focus-visible")) return;
          swell(turnKeys.indexOf(key) + 0.5);
          setOpen(key);
        }}
        onBlur={(e) => {
          if (e.currentTarget.contains(e.relatedTarget)) return;
          // 指针还在这一列上的话，鼓起来的那个包归指针管。
          if (pointerY.current === null) swell(null);
          closeCard();
        }}
        onKeyDown={onKeyDown}
        onScroll={() => {
          syncFade();
          // 刻度在指针底下滚走了：指着的已经是另一格。
          track();
        }}
      >
        <Ticks keys={turnKeys} from={from} to={to} label={label} />
      </ol>
      {card ? (
        <div className="turn-rail-card" ref={cardRef} role="tooltip">
          <TurnCardPrompt peek={card} />
          {card.reply ? <div className="turn-rail-card-reply">{card.reply}</div> : null}
          <div className="turn-rail-card-foot">
            {openIndex + 1} / {total}
          </div>
        </div>
      ) : null}
    </nav>
  );
});

/**
 * 卡片第一行：这一轮问了什么。和气泡里看到的对得上 —— 「构建」按钮发的
 * 那条在对话里是一张构建卡，这里也写"构建 · 计划名"，不显示它发给模型的
 * 那句话；只有图没有字的提问说一声是图片。
 */
function TurnCardPrompt({ peek }: { peek: TurnPeek }) {
  const { t } = useT();
  if (peek.nudge) {
    const badge = t(peek.nudge === "build_in_parallel" ? "composer.build.parallel" : "composer.build");
    return (
      <div className="turn-rail-card-prompt">
        {badge} · {peek.planName ?? t("transcript.plan.untitled")}
      </div>
    );
  }
  if (peek.prompt) return <div className="turn-rail-card-prompt">{peek.prompt}</div>;
  return (
    <div className="turn-rail-card-prompt empty">
      {t(peek.images > 0 ? "transcript.turnRail.imageOnly" : "transcript.turnRail.noText")}
    </div>
  );
}
