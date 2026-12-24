/**
 * 正在流的 Markdown 按顶层块切开，只让最后一块随每帧重新 parse。
 *
 * 整段重 parse 的代价随正文长度线性涨，乘上每帧一次就是平方 —— 一段
 * 几千字、带几个代码块的回答流到后半程，每帧要把前面所有块重新走一遍
 * remark + highlight.js，打字机效果肉眼可见地一顿一顿。切开之后，前面
 * 已经说完的块文字不再变，memo 挡住；每帧只 parse 尾巴那一块。
 *
 * `[约束]` 切分必须**不改变渲染结果**：流完之后这条消息会换成整段 parse
 * 的历史行，两边画得不一样就是落定那一刻跳一下。所以这里只在空行之后、
 * 下一行明确开启一个新的顶层块时才切，拿不准一律不切（多 parse 一点，
 * 不会画错）：
 *
 * - 围栏代码块内部不切（代码里的空行不是块边界）；
 * - 下一行以空白开头不切：可能是列表项的续行、也可能是缩进代码块；
 * - 前面已经有列表时，下一行像列表标记不切：`- a⏎⏎- b` 是**一个**松散
 *   列表，切开就成了两个紧凑列表，间距不一样。列表自己再按项切，见
 *   splitListRuns；
 * - 跨空行的原始 HTML（注释、`<pre>`、`<script>`……）从开头到结束标记不切；
 * - 链接引用定义的作用范围是全文：照常切，定义另外收集（见 splitMarkdown 的 defs），
 *   渲染时补给用得到它的块；
 * - 有脚注定义时整段不切 —— 脚注的编号和位置要看全文。
 *
 * 不隔空行也切的只有解析规则写死的几处：顶层围栏的前后、`#` 标题的前后、
 * 引用和（能打断段落的）列表的前面。模型的思考常常通篇没有空行。
 */

/** 列表里出现这些就不按项切：它们会跨过空行，按行看不出在哪结束。 */
const LIST_RAW_HTML =
  /^\s*(?:(?:[-*+]|\d{1,9}[.)]|>)\s*)*<(?:!|\?|(?:pre|script|style|textarea)(?:\s|>|$))/im;
/** 顶层能跨空行的原始 HTML：开头 → 结束标记（CommonMark 的 HTML 块 1～5 类）。 */
const RAW_HTML: [RegExp, RegExp][] = [
  [/^ {0,3}<(?:pre|script|style|textarea)(?:\s|>|$)/i, /<\/(?:pre|script|style|textarea)>/i],
  [/^ {0,3}<!--/, /-->/],
  [/^ {0,3}<\?/, /\?>/],
  [/^ {0,3}<!\[CDATA\[/, /\]\]>/],
  [/^ {0,3}<![a-z]/i, />/],
];

const FENCE_OPEN = /^ {0,3}(`{3,}|~{3,})/;
const FENCE_CLOSE = /^ {0,3}(`{3,}|~{3,})\s*$/;
/**
 * 像列表项开头的行，含还没打完的（`-`、`12`、`3.`）。宁可多认：认错
 * 只是少切一刀；认漏了，列表在流到一半时会先被切开、再并回去，那几项
 * 重挂载一次、淡入重播。
 */
const LIST_START = /^(?:[-*+]|\d{1,9}[.)]?)(?:\s|$)/;

/** 空行之后的这一行能不能开一个独立的新块。`inList`：当前块里已经有列表。 */
function startsFreshBlock(line: string, inList: boolean): boolean {
  if (/^\s/.test(line)) return false;
  return !inList || !LIST_START.test(line);
}

/** `[x]: ` 开头的行：像引用定义。`[^x]:` 是脚注。 */
const DEF_LIKE = /^ {0,3}\[(?:[^\]\\\n]|\\.)+\]:/;
/** 一行写完的引用定义：地址 + 可选的标题。 */
const DEF =
  /^ {0,3}\[(?:[^[\]\\\n]|\\.)+\]:[ \t]*(?:<[^<>\n]*>|[^\s<]\S*)(?:[ \t]+(?:"[^"\n]*"|'[^'\n]*'|\([^()\n]*\)))?[ \t]*$/;
const HEADING = /^ {0,3}#{1,6}(?:[ \t]|$)/;
/** 不隔空行也能打断段落的列表项：符号项或从 1 数起的编号，且已经有内容。 */
const LIST_INTERRUPT = /^ {0,3}(?:[-*+]|1[.)])[ \t]+\S/;

/** 切好的块，加上全文的引用定义（没有是空串）。块按原文拼回去一字不差。 */
export interface MarkdownBlocks {
  blocks: string[];
  defs: string;
}

export function splitMarkdown(text: string): MarkdownBlocks {
  const lines = text.split("\n");
  const blocks: string[] = [];
  const defs: string[] = [];
  let cur: string[] = [];
  let fence: { ch: string; len: number } | null = null;
  let html: RegExp | null = null;
  let afterBlank = false;
  let inList = false;
  /** 当前块里有 `<` / `>` 开头的行：原始 HTML、引用，里面的行不能按顶层看。 */
  let raw = false;
  let quote = false;
  /** 上一行自成一块（标题、闭合的围栏），下一行必定是新块。 */
  let ended = false;
  let prevDef = false;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i] ?? "";
    if (fence) {
      cur.push(line);
      const mark = FENCE_CLOSE.exec(line)?.[1];
      if (mark && mark[0] === fence.ch && mark.length >= fence.len) {
        fence = null;
        ended = !inList && !raw;
      }
      continue;
    }
    if (html) {
      cur.push(line);
      if (html.test(line)) html = null;
      continue;
    }
    const blank = line.trim() === "";
    const open = FENCE_OPEN.exec(line)?.[1];
    const heading = HEADING.test(line);
    const quoted = /^ {0,3}>/.test(line);
    if (!blank && cur.length > 0) {
      const fresh = afterBlank || ended;
      const interrupts =
        !inList && !raw && (!!open || heading || (quoted && !quote) || LIST_INTERRUPT.test(line));
      // 标题、围栏后面那一行照样要顶格：缩进的可能是缩进代码块，另起一块
      // 也不会错，但空行之后的缩进行归谁要看前面，仍然不切。
      if ((fresh && startsFreshBlock(line, inList)) || interrupts) {
        blocks.push(cur.join("\n"));
        cur = [];
        inList = false;
        raw = false;
        quote = false;
      }
    }
    if (DEF_LIKE.test(line) && (cur.length === 0 || afterBlank || ended || prevDef)) {
      const next = lines[i + 1];
      if (/^ {0,3}\[\^/.test(line)) return { blocks: [text], defs: "" };
      if (DEF.test(line)) {
        // 标题可以写在下一行，那样这一行不完整。
        if (next !== undefined && /^\s*["'(]/.test(next)) return { blocks: [text], defs: "" };
        defs.push(line.trim());
        prevDef = true;
      } else if (next !== undefined && !/^ {0,3}\[[^\]\n]+\]:[ \t]*\S+[ \t]+[^\s"'(]/.test(line)) {
        // 地址或标题断在下一行。
        return { blocks: [text], defs: "" };
      } else {
        prevDef = false;
      }
    } else {
      prevDef = false;
    }
    cur.push(line);
    if (!blank) ended = false;
    afterBlank = blank;
    if (blank) continue;
    if (LIST_START.test(line.replace(/^ {1,3}/, ""))) inList = true;
    if (/^ {0,3}</.test(line)) raw = true;
    if (quoted) quote = true;
    if (open) {
      fence = { ch: open[0] ?? "`", len: open.length };
    } else if (heading) {
      ended = !inList && !raw;
    } else {
      const kind = RAW_HTML.find(([start]) => start.test(line));
      // 结束标记可以就在同一行；`<!-->` 这种自成一体的也算。
      if (kind && !kind[1].test(line)) html = kind[1];
    }
  }
  blocks.push(cur.join("\n"));
  return { blocks, defs: defs.join("\n") };
}

export function splitMarkdownBlocks(text: string): string[] {
  return splitMarkdown(text).blocks;
}

/** 围栏代码块拆成几部分；不是（或者里面还夹着别的）就返回 null。 */
export interface FenceBlock {
  /** info string 的第一个词。 */
  lang: string;
  /** 代码正文，和整段 parse 出来的一样。 */
  code: string;
  closed: boolean;
}

/** 只认顶格的、语言名是普通字符的围栏。别的写法交给完整解析。 */
const PLAIN_FENCE = /^(`{3,}|~{3,})[ \t]*([\w+#.-]*)[ \t]*$/;

export function parseFence(block: string): FenceBlock | null {
  const nl = block.indexOf("\n");
  if (nl < 0) return null;
  const m = PLAIN_FENCE.exec(block.slice(0, nl));
  const mark = m?.[1];
  if (!m || !mark) return null;
  const body = block.slice(nl + 1).split("\n");
  const end = body.findIndex((l) => {
    const c = FENCE_CLOSE.exec(l)?.[1];
    return !!c && c[0] === mark[0] && c.length >= mark.length;
  });
  if (end >= 0 && body.slice(end + 1).some((l) => l.trim())) return null;
  const code = (end < 0 ? body : body.slice(0, end)).join("\n");
  return { lang: m[2] ?? "", code: end < 0 ? code.replace(/\n$/, "") : code, closed: end >= 0 };
}

/** 一张表的表头（连分隔行）和按行分好的几截表体。 */
export interface TableParts {
  head: string;
  groups: string[];
}

/** 每截表体多少行。截内每帧重 parse，太大就慢；太小则截数太多。 */
const TABLE_GROUP = 20;
const pipes = (s: string) => s.replace(/\\./g, "").split("|").length;

/**
 * 整块就是一张表时按行切开。表格解析的代价随行数超线性涨（1600 行实测
 * 0.75 秒一次），切开之后只重 parse 最后一截。每行都以 `|` 开头才认。
 */
export function splitTable(block: string): TableParts | null {
  const lines = block.replace(/\n+$/, "").split("\n");
  const [head, rule] = lines;
  if (!head?.startsWith("|") || !rule || !/^\|(?:[ \t]*:?-+:?[ \t]*\|)+[ \t]*$/.test(rule)) return null;
  if (!/[^\\]\|[ \t]*$/.test(head) || pipes(head) !== pipes(rule)) return null;
  const rows = lines.slice(2);
  if (rows.some((r) => !r.startsWith("|"))) return null;
  const groups: string[] = [];
  for (let i = 0; i < rows.length; i += TABLE_GROUP) groups.push(rows.slice(i, i + TABLE_GROUP).join("\n"));
  return { head: `${head}\n${rule}`, groups };
}

/** 一段话里出现这种行，这一块就不只是一段话（或者整段会变成标题）。 */
const NOT_PARAGRAPH =
  /^\s*(?:=+[ \t]*$|-+[ \t]*$|(?:[-*_][ \t]*){3,}$|#{1,6}(?:[ \t]|$)|>|`{3}|~{3}|<[a-z!?/]|[-*+][ \t]+\S|\d{1,9}[.)][ \t]+\S|[|:\- \t]*-[|:\- \t]*$)/i;
/** 能当一截开头的行：单独拿出来解析也还是普通文字。 */
const PLAIN_START = /^(?:[\p{L}\p{Pi}\p{Ps}“‘「『（《【]|\*\*[\p{L}\p{N}]|`[^`])/u;
/** 一截至少这么多行；凑到行首行尾的标记都闭合才切。 */
const PARA_LINES = 8;

/**
 * 一段只有单换行的长文字切成几截（渲染时仍在同一个 `<p>` 里）。
 *
 * `[约束]` 加粗、行内代码、链接都能跨行。只在一截里的标记确定全都自己配好
 * 对时才切；配不上的往后并，宁可不切。
 *
 * 短段落也返回（只有一截），不是 null：从头就走同一条渲染路径，长到要切的
 * 那一刻不会重挂载、淡入也不会重播。
 */
export function splitParagraph(block: string): string[] | null {
  const lines = block.replace(/\n+$/, "").split("\n");
  if (!PLAIN_START.test(lines[0] ?? "")) return null;
  if (lines.some((l) => !l.trim() || NOT_PARAGRAPH.test(l) || DEF_LIKE.test(l))) return null;
  const out: string[] = [];
  let from = 0;
  let size = PARA_LINES;
  while (from + size < lines.length) {
    const at = from + size;
    const last = lines[at - 1] ?? "";
    const piece = lines.slice(from, at).join("\n");
    // 行尾两个空格或反斜杠是硬换行，要和下一行一起解析。
    if (!/(?: {2}|\\|\t)$/.test(last) && PLAIN_START.test(lines[at] ?? "") && inlineClosed(piece)) {
      out.push(piece);
      from = at;
      size = PARA_LINES;
    } else {
      // 翻倍而不是逐行加：一直配不上时总开销仍是线性的。
      size *= 2;
    }
  }
  out.push(lines.slice(from).join("\n"));
  return out;
}

const SPACE = /^\s?$/;
const PUNCT = /^[\p{P}\p{S}]$/u;

/** 这段文字里的行内标记是不是全都自己配好了对。拿不准就说没有。 */
export function inlineClosed(s: string): boolean {
  const stack: string[] = [];
  let i = 0;
  while (i < s.length) {
    const c = s[i] ?? "";
    if (c === "\\") {
      i += 2;
    } else if (c === "`") {
      const run = /^`+/.exec(s.slice(i, i + 64))?.[0] ?? c;
      let j = i + run.length;
      for (;;) {
        j = s.indexOf(run, j);
        if (j < 0) return false;
        let k = j;
        while (s[k] === "`") k++;
        if (k - j === run.length) break;
        j = k;
      }
      i = j + run.length;
    } else if (c === "*" || c === "_" || c === "~") {
      let j = i;
      while (s[j] === c) j++;
      const run = s.slice(i, j);
      const before = s[i - 1] ?? "";
      const after = s[j] ?? "";
      i = j;
      if (SPACE.test(before) && SPACE.test(after)) continue;
      // 单词中间的下划线不是标记。
      if (c === "_" && /\w/.test(before) && /\w/.test(after)) continue;
      // 两侧和标点、空白的关系决定它能开还是能关；只认两边都没有歧义的。
      const opens = !SPACE.test(after) && (!PUNCT.test(after) || SPACE.test(before));
      const closes = !SPACE.test(before) && (!PUNCT.test(before) || SPACE.test(after));
      if (closes && stack[stack.length - 1] === run) stack.pop();
      else if (opens && !stack.includes(run)) stack.push(run);
      else return false;
    } else if (c === "[") {
      stack.push(c);
      i++;
    } else if (c === "]") {
      if (stack.includes("[")) {
        if (stack.pop() !== "[") return false;
        // 链接地址可以断行。
        if (s[i + 1] === "(") {
          const m = /^\([^()\s]*\)/.exec(s.slice(i + 1));
          if (!m) return false;
          i += m[0].length;
        }
      }
      i++;
    } else if (c === "<" && /[a-z!?/]/i.test(s[i + 1] ?? "")) {
      const m = /^<[^<>\n]*>/.exec(s.slice(i));
      if (!m) return false;
      i += m[0].length;
    } else {
      i++;
    }
  }
  return stack.length === 0;
}

/**
 * 列表块里的一段：同一个列表的若干截（`segs`，每截是一项或几项），或者
 * 夹在列表之间的别的内容。
 */
export type ListRun =
  | {
      kind: "list";
      ordered: boolean;
      start: number;
      segs: string[];
      /** 项之间隔着空行：每一截都要按松散列表画。 */
      loose: boolean;
    }
  | { kind: "text"; text: string };

/** 列表标记（去掉行首缩进后）：符号或「数字 + 分隔符」、后面的空格、内容。 */
const MARKER = /^(?:([-*+])|(\d{1,9})([.)]))(?:( +)(.*))?$/;
const THEMATIC = /^([-*_])(?:[ \t]*\1){2,}[ \t]*$/;
/** 不隔空行也能结束列表的块：标题、引用、围栏。 */
const INTERRUPTS = /^(?:#{1,6}(?:\s|$)|>|`{3}|~{3})/;

/**
 * 把一个以列表开头的块按列表项切开。不是列表就返回 null。
 *
 * 模型的长思考常常是一条几千上万字的编号清单，项之间隔着空行。按块切
 * 时整条清单算一块，每帧都要从头 parse（2 万字实测 40ms 一帧），流到
 * 后面页面就滚不动了。这里在每个同类标记处切，前面的项不再变。
 *
 * 松散还是紧凑看整个列表：项之间有空行就是松散（`loose`），每一截都要按
 * 松散画（见 Markdown 的 MdBlock），否则和整段 parse 的间距不一样。空行只
 * 出现在某一项里面时，算不算松散要看它是不是夹在子列表里 —— 拿不准，这个
 * 列表就不切。
 */
export function splitListRuns(block: string): ListRun[] | null {
  const lines = block.split("\n");
  if (!MARKER.test(lines[0] ?? "") || THEMATIC.test(lines[0] ?? "") || LIST_RAW_HTML.test(block)) {
    return null;
  }
  const runs: ListRun[] = [];
  let run: ListRun | null = null;
  let type = "";
  /** 当前项的内容从第几列开始：空行之后缩进不够这么多，就不在列表里了。 */
  let width = 0;
  let buf: string[] = [];
  let fence: { ch: string; len: number } | null = null;
  let afterBlank = false;
  /** 当前列表里有夹在某一项内部的空行。 */
  let innerBlank = false;

  const flush = () => {
    if (!run) return;
    if (run.kind === "list") run.segs.push(buf.join("\n"));
    else run.text = buf.join("\n");
    buf = [];
  };
  const finish = () => {
    flush();
    if (run?.kind === "list" && innerBlank && !run.loose) run.segs = [run.segs.join("\n")];
    innerBlank = false;
  };
  const open = (next: ListRun) => {
    finish();
    run = next;
    runs.push(next);
  };

  for (const line of lines) {
    const indent = /^\s*/.exec(line)?.[0].replace(/\t/g, "    ").length ?? 0;
    const blank = line.trim() === "";
    if (fence) {
      if (blank || indent >= width) {
        buf.push(line);
        const mark = /^\s*(`{3,}|~{3,})\s*$/.exec(line)?.[1];
        if (mark && mark[0] === fence.ch && mark.length >= fence.len) fence = null;
        afterBlank = false;
        continue;
      }
      fence = null;
    }
    const inList: boolean = (run as ListRun | null)?.kind === "list";
    // 缩进不够当前项的内容列，就是顶层的东西。`10. x` 下面只缩进 3 格的
    // `- y` 也是：它不是子项，而是另起一个列表。
    const top = indent <= 3 && (!inList || indent < width);
    const bare = line.trimStart();
    const m: RegExpExecArray | null = !top || THEMATIC.test(bare) ? null : MARKER.exec(bare);
    if (m) {
      const t = m[1] ?? m[3] ?? "";
      const filled = !!m[5]?.trim();
      // 顶格的标记总能结束前一个列表、引用、标题；但在普通段落后面、不隔空行时，只有
      // 有内容的符号项和从 1 数起的编号算新列表，其余的是段落的续行。
      const breaks =
        !run || inList || afterBlank || INTERRUPTS.test(buf[buf.length - 1]?.trimStart() ?? "") ||
        (filled && (!!m[1] || Number(m[2]) === 1));
      if (inList && t === type) {
        flush();
        const list = run as ListRun | null;
        if (afterBlank && list?.kind === "list") list.loose = true;
      } else if (breaks) {
        open({ kind: "list", ordered: !m[1], start: Number(m[2] ?? 1), segs: [], loose: false });
        type = t;
      }
      const gap = m[4]?.length ?? 0;
      width = indent + (m[1] ?? `${m[2]}${m[3]}`).length + (filled && gap <= 4 ? gap : 1);
    } else if (inList && !blank && indent < width) {
      // 空行之后缩进不够，或者是能打断段落的块：列表到此为止。
      if (afterBlank || (top && (THEMATIC.test(bare) || INTERRUPTS.test(bare)))) {
        open({ kind: "text", text: "" });
        width = 0;
      }
    }
    if (afterBlank && !blank && !m && (run as ListRun | null)?.kind === "list") innerBlank = true;
    buf.push(line);
    afterBlank = blank;
    const mark = /^\s*(?:(?:[-*+]|\d{1,9}[.)])\s+)*(`{3,}|~{3,})/.exec(line)?.[1];
    if (mark) fence = { ch: mark[0] ?? "`", len: mark.length };
  }
  finish();
  return runs;
}
