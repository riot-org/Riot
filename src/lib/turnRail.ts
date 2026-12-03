//! 轮次导航（对话流左侧那一列刻度，见 components/TurnRail）用到的纯函数：
//! 哪些轮算一格、悬停卡片里显示什么、此刻哪几轮算"眼前"、指针附近的刻度
//! 鼓起来多少。
//!
//! 单放一个文件是为了能测：组件那边全是 DOM 和观察器，这里只有数据进、
//! 数据出。

import type { Nudge } from "../bridge";
import type { Block } from "../components/ProcessFold";
import { extractAppSpans, extractElemSpans } from "./promptText";
import { lastAssistantIndex } from "./turnHeight";

/** 少于这么多轮不画：只有一轮时没有地方可跳。 */
export const MIN_RAIL_TURNS = 2;

/** 悬停卡片里的一轮：提问是什么、回答开头说了什么。 */
export interface TurnPeek {
  /** 提问的纯文字（块的标记换成了人话，见 promptExcerpt）。空 = 没有文字。 */
  prompt: string;
  /** 这一轮是「构建」/「并行构建」按钮发的（对话里画成构建卡，不是气泡）。 */
  nudge?: Nudge;
  /** 构建的那份计划的标题。 */
  planName?: string;
  /** 提问里附了几张图。只有图没有字的提问靠它说明。 */
  images: number;
  /** 这一轮最后一条回答的开头。空 = 还没有正文（刚开始跑，或者只动了工具）。 */
  reply: string;
}

/**
 * 这一轮算不算一格：由用户提问开头的才算。历史里第一条提问之前可能
 * 有自成一轮的东西（压缩分隔线、上次的报错，见 Transcript 的 groupTurns），
 * 它们不是"一轮对话"。
 */
export function isUserTurn(blocks: Block[]): boolean {
  const first = blocks[0];
  return first?.kind === "row" && first.item.kind === "user";
}

/** 按码点截，超出补省略号（slice 按 UTF-16 单元，会把表情切成两半）。 */
function clip(text: string, max: number): string {
  const chars = Array.from(text);
  return chars.length > max ? `${chars.slice(0, max).join("").trimEnd()}…` : text;
}

/**
 * 提问的预览：应用块、页面元素块在正文里留的是给模型看的标记（目录、CSS
 * 选择器），换成气泡里色块上的那个名字；`@路径`、`/命令` 本来就读得懂，
 * 原样留着。空白折成一个空格 —— 卡片里只有两行。
 */
export function promptExcerpt(text: string, max = 200): string {
  const spans = [
    ...extractElemSpans(text).map((e) => ({ index: e.index, length: e.length, label: e.label })),
    ...extractAppSpans(text).map((a) => ({ index: a.index, length: a.length, label: `@${a.name}` })),
  ].sort((a, b) => a.index - b.index);
  let plain = "";
  let at = 0;
  for (const s of spans) {
    if (s.index < at) continue;
    plain += text.slice(at, s.index) + s.label;
    at = s.index + s.length;
  }
  plain += text.slice(at);
  return clip(plain.replace(/\s+/g, " ").trim(), max);
}

/**
 * 回答的预览：markdown 去掉记号，剩下读得通的一段话。
 *
 * 不走真正的解析器：卡片是悬停才出的，只要开头三行，为它把整条回答解析
 * 一遍不值得。这里按行抹掉记号 —— 代码块整块跳过（预览里一段没有排版的
 * 代码只是噪音），表格的分隔行去掉，其余只剥记号、留文字。
 */
export function replyExcerpt(markdown: string, max = 280): string {
  // 只看开头一截：回答可能有几万字，而卡片里放不下三百个。截在代码块
  // 中间也没关系，没闭合的围栏按"一直到结尾"算。
  const head = markdown.slice(0, 4000);
  const lines: string[] = [];
  let fenced = false;
  for (const raw of head.split("\n")) {
    if (/^\s*(```|~~~)/.test(raw)) {
      fenced = !fenced;
      continue;
    }
    if (fenced) continue;
    // 表格的分隔行（|---|:-:|）和分隔线（---）：整行只有这几个记号。
    if (/^[\s|:-]*-[\s|:-]*$/.test(raw)) continue;
    lines.push(
      raw
        .replace(/^\s{0,3}#{1,6}\s+/, "")
        .replace(/^\s*>+\s?/, "")
        .replace(/^\s*(?:[-*+]|\d+[.)])\s+(?:\[[ xX]\]\s+)?/, "")
        .replace(/!\[([^\]]*)\]\([^)]*\)/g, "$1")
        .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
        .replace(/<\/?[a-zA-Z][^>]*>/g, "")
        // 强调记号。不用后行断言：WKWebView 要到 Safari 16.4 才认，老系统上
        // 整个模块会在解析正则时报错。
        .replace(/(\*\*|__|~~)(\S(?:.*?\S)?)\1/g, "$2")
        .replace(/(^|[^\w*])\*(\S(?:[^*]*?\S)?)\*(?![\w*])/g, "$1$2")
        .replace(/`+([^`]+)`+/g, "$1")
        .replace(/\|/g, " "),
    );
  }
  return clip(lines.join(" ").replace(/\s+/g, " ").trim(), max);
}

/** 一轮在悬停卡片里的内容。不是用户开头的轮返回 null。 */
export function turnPeek(blocks: Block[]): TurnPeek | null {
  const first = blocks[0];
  if (first?.kind !== "row" || first.item.kind !== "user") return null;
  const user = first.item;
  const at = lastAssistantIndex(blocks);
  const last = at >= 0 ? blocks[at] : undefined;
  const reply = last?.kind === "row" && last.item.kind === "assistant" ? last.item.text : "";
  return {
    prompt: promptExcerpt(user.text),
    ...(user.nudge ? { nudge: user.nudge } : {}),
    ...(user.planName ? { planName: user.planName } : {}),
    images: user.images?.length ?? 0,
    reply: replyExcerpt(reply),
  };
}

/**
 * 眼前是哪几轮：露在视口里的那些轮的序号 → 首尾（含）。一个都没露着返回 null。
 *
 * 亮的是一段而不是一格（Codex 同款）：这一列是对话的缩略图，亮着的那段
 * 就是视口。早先只亮一格（最靠上的那轮，贴底时取最后一轮），规则本身就
 * 绕，还带出一个毛病 —— 点最后几轮时它们滚不到视口顶上，亮的是别的格，
 * 看着像点错了，得再记一笔"刚点过谁"去盖住。亮一段就没有这些事：点过去
 * 的那一轮必然露着，也就必然亮着。
 */
export function visibleRange(visible: Iterable<number>): [number, number] | null {
  let from = Infinity;
  let to = -Infinity;
  for (const i of visible) {
    if (i < from) from = i;
    if (i > to) to = i;
  }
  return from <= to ? [from, to] : null;
}

/**
 * 指针附近的刻度鼓起来多少（0–1）。`rows` 是这一格的中心离指针有几格远，
 * 可以是小数 —— 指针每挪一个像素长度都跟着变，不是按格跳的。
 *
 * 形状照 Codex：正指着的那格拉满，往外每格掉三成左右，三格半开外不动
 * （它是 1 / 0.7 / 0.4 / 0.2 四档，这里取一条经过这几个点附近的曲线）。
 * 指针停在两格中间时两边一样长，往哪边偏一点哪边就长一点。
 */
export function tickSwell(rows: number): number {
  return Math.max(0, 1 - Math.abs(rows) / 3.5) ** 1.15;
}
