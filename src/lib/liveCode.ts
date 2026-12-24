import hljs from "highlight.js/lib/common";

/**
 * 正在流的长代码块：增量高亮。
 *
 * 整块重新高亮的代价随行数涨（800 行约 50ms），而代码只在末尾长。这里把
 * 已经写完的行一截截冻住，只重新高亮最后一截。
 *
 * `[约束]` 只在高亮器回到语言顶层的地方下刀：停在块注释、模板字符串中间
 * 就切，下一截会从头当普通代码染色，和落定后的整段高亮对不上。
 */

/** 一截多少行。最后一截最多两倍这么长。 */
const CHUNK_LINES = 40;

/** 语言认不认识。不认识的不高亮，和 rehype-highlight 的 ignoreMissing 一样。 */
export function canHighlight(lang: string): boolean {
  return !!lang && !!hljs.getLanguage(lang);
}

export interface CodeCuts {
  lang: string;
  /** 已经冻住的几截，每截以换行结尾。 */
  frozen: string[];
  /** 已冻住的总长度。 */
  length: number;
  /** 最后一截试到第几行还没找到能切的地方，下次从更长的地方试。 */
  tried: number;
}

export const newCuts = (lang: string): CodeCuts => ({ lang, frozen: [], length: 0, tried: 0 });

/**
 * 在 `prev` 的基础上接着切。返回新对象（或没变时原样返回），不改 `prev` ——
 * 渲染期会调它，重复调用结果要一样。
 */
export function advanceCuts(prev: CodeCuts, lang: string, code: string): CodeCuts {
  const same = prev.lang === lang && code.startsWith(prev.frozen.join(""));
  let cuts = same ? prev : newCuts(lang);
  for (;;) {
    const tail = code.slice(cuts.length);
    const want = cuts.tried + CHUNK_LINES;
    let at = 0;
    let n = 0;
    while (n < want) {
      const nl = tail.indexOf("\n", at);
      if (nl < 0) break;
      at = nl + 1;
      n++;
    }
    // 后面至少还要有一截：正在写的那几行不冻。
    if (n < want || countLines(tail.slice(at)) < CHUNK_LINES / 2) return cuts;
    const piece = tail.slice(0, at);
    cuts = endsAtTop(piece, lang)
      ? { lang, frozen: [...cuts.frozen, piece], length: cuts.length + at, tried: 0 }
      : { ...cuts, tried: want };
  }
}

function countLines(s: string): number {
  let n = 0;
  for (let i = s.indexOf("\n"); i >= 0; i = s.indexOf("\n", i + 1)) n++;
  return n;
}

function endsAtTop(piece: string, lang: string): boolean {
  if (!canHighlight(lang)) return true;
  const top = hljs.highlight(piece, { language: lang, ignoreIllegals: true })._top;
  return !!top && !(top as { parent?: unknown }).parent;
}

/** 高亮结果：一串文字和带类名的片段。 */
export type CodeNode = string | { cls: string; kids: CodeNode[] };

const ENTITIES: Record<string, string> = {
  "&amp;": "&",
  "&lt;": "<",
  "&gt;": ">",
  "&quot;": '"',
  "&#x27;": "'",
};

/**
 * highlight.js 只给 HTML 字符串。它的输出只有 `<span class>`、`</span>` 和
 * 五种实体，拆成节点树交给 React 画 —— 不用 innerHTML，画出来的 DOM 也和
 * 落定后一样。
 */
export function highlightNodes(code: string, lang: string): CodeNode[] {
  if (!canHighlight(lang)) return [code];
  const html = hljs.highlight(code, { language: lang, ignoreIllegals: true }).value;
  const root: CodeNode[] = [];
  const stack: CodeNode[][] = [root];
  for (const m of html.matchAll(/<span class="([^"]*)">|<\/span>|[^<]+/g)) {
    const kids = stack[stack.length - 1] ?? root;
    if (m[1] !== undefined) {
      const node = { cls: m[1], kids: [] as CodeNode[] };
      kids.push(node);
      stack.push(node.kids);
    } else if (m[0] === "</span>") {
      stack.pop();
    } else {
      kids.push(m[0].replace(/&(?:amp|lt|gt|quot|#x27);/g, (e) => ENTITIES[e] ?? e));
    }
  }
  return root;
}
