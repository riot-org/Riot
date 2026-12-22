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
 * - 正文里有链接引用定义 / 脚注定义 / 跨空行的原始 HTML 时整段不切 ——
 *   它们的作用范围跨块，切开就解析不到。
 */

/** 作用范围跨空行的东西：出现就整段不切。 */
const UNSPLITTABLE = /^ {0,3}\[[^\]\n]+\]:|<(?:!--|pre\b|script\b|style\b|textarea\b)/im;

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

export function splitMarkdownBlocks(text: string): string[] {
  if (!text.includes("\n\n") || UNSPLITTABLE.test(text)) return [text];
  const lines = text.split("\n");
  const blocks: string[] = [];
  let cur: string[] = [];
  let fence: { ch: string; len: number } | null = null;
  let afterBlank = false;
  let inList = false;
  for (const line of lines) {
    if (fence) {
      cur.push(line);
      const m = FENCE_CLOSE.exec(line);
      const mark = m?.[1];
      if (mark && mark[0] === fence.ch && mark.length >= fence.len) fence = null;
      continue;
    }
    const blank = line.trim() === "";
    if (!blank && afterBlank && cur.length > 0 && startsFreshBlock(line, inList)) {
      blocks.push(cur.join("\n"));
      cur = [];
      inList = false;
    }
    cur.push(line);
    afterBlank = blank;
    if (LIST_START.test(line.replace(/^ {1,3}/, ""))) inList = true;
    const open = FENCE_OPEN.exec(line)?.[1];
    if (open) fence = { ch: open[0] ?? "`", len: open.length };
  }
  blocks.push(cur.join("\n"));
  return blocks;
}

/**
 * 列表块里的一段：同一个列表的若干截（`segs`，每截是一项或几项），或者
 * 夹在列表之间的别的内容。
 */
export type ListRun =
  | { kind: "list"; ordered: boolean; start: number; segs: string[] }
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
 * 后面页面就滚不动了。这里只在「空行 + 同类标记」处切，前面的项不再变。
 *
 * 同一个列表切成两截以上，说明项之间有空行，它就是松散列表：渲染时每一截
 * 都要按松散画（见 Markdown 的 MdBlock），否则和整段 parse 的间距不一样。
 */
export function splitListRuns(block: string): ListRun[] | null {
  const lines = block.split("\n");
  if (!MARKER.test(lines[0] ?? "") || THEMATIC.test(lines[0] ?? "") || UNSPLITTABLE.test(block)) {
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

  const flush = () => {
    if (!run) return;
    if (run.kind === "list") run.segs.push(buf.join("\n"));
    else run.text = buf.join("\n");
    buf = [];
  };
  const open = (next: ListRun) => {
    flush();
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
        if (afterBlank) flush();
      } else if (breaks) {
        open({ kind: "list", ordered: !m[1], start: Number(m[2] ?? 1), segs: [] });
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
    buf.push(line);
    afterBlank = blank;
    const mark = /^\s*(?:(?:[-*+]|\d{1,9}[.)])\s+)*(`{3,}|~{3,})/.exec(line)?.[1];
    if (mark) fence = { ch: mark[0] ?? "`", len: mark.length };
  }
  flush();
  return runs;
}
