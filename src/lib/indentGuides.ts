/**
 * 缩进参考线（作用域线，VS Code 同款）：每一层缩进画一根淡竖线，嵌套
 * 多深一眼看得出来。
 *
 * 不引第三方包，做法是给每行挂一个行装饰，用背景图画竖线：
 * - 折行（编辑器开了 lineWrapping）时，一行的背景覆盖它折出来的所有
 *   视觉行，竖线自然一路接下去，不用另算位置。
 * - 只处理视口里的行，大文件也只算几十行。
 *
 * 规则：缩进 n 层的行在第 0…n-1 层的位置各画一根（顶格的行不画）。空行
 * 没有自己的缩进，取上下最近的非空行里较浅的那个 —— 块内部的空行线不断，
 * 两个顶层函数之间的空行不会多出线来。
 */

import { type Extension, RangeSetBuilder, type Text } from "@codemirror/state";
import {
  Decoration,
  type DecorationSet,
  EditorView,
  ViewPlugin,
  type ViewUpdate,
} from "@codemirror/view";

/** 最多画几层。再深的嵌套线已经密得看不清了，背景图层数也有上限。 */
const MAX_LEVELS = 16;
/** 空行往上下找非空行最多找多远（成片的空行不值得扫到底）。 */
const BLANK_SCAN = 200;
/** 推断缩进宽度时看多少行。 */
const SAMPLE_LINES = 2000;

/** 一行开头的缩进宽度（列数），tab 按 tabSize 展开到下一个制表位。
 *  整行是空白返回 null。 */
export function indentWidth(text: string, tabSize: number): number | null {
  let col = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text.charCodeAt(i);
    if (c === 32) col++;
    else if (c === 9) col += tabSize - (col % tabSize);
    else return col;
  }
  return null;
}

/**
 * 这份文件一层缩进几列：取抽样行缩进宽度的最大公约数，落在 2…8 之间。
 * 编辑器的 indentUnit 是写入用的默认值（两个空格），不代表别人写的
 * 文件 —— 四空格的 Python 按 2 画就是每层两根线。
 */
export function detectIndentUnit(lines: Iterable<string>, tabSize: number): number {
  let g = 0;
  let n = 0;
  for (const line of lines) {
    if (++n > SAMPLE_LINES) break;
    const w = indentWidth(line, tabSize);
    if (!w) continue;
    g = gcd(g, w);
    if (g === 1) break;
  }
  // 1 多半是对齐用的零星空格（续行参数、注释里的星号），不是真的一层一列。
  if (g < 2) return g === 1 ? 2 : tabSize;
  return Math.min(g, 8);
}

function gcd(a: number, b: number): number {
  while (b) [a, b] = [b, a % b];
  return a;
}

/** 第 `lineNo` 行（1 起）要画几层线。 */
export function guideLevels(doc: Text, lineNo: number, unit: number, tabSize: number): number {
  const own = indentWidth(doc.line(lineNo).text, tabSize);
  if (own !== null) return Math.min(Math.floor(own / unit), MAX_LEVELS);
  const near = (step: 1 | -1) => {
    for (let i = 1; i <= BLANK_SCAN; i++) {
      const no = lineNo + step * i;
      if (no < 1 || no > doc.lines) return 0;
      const w = indentWidth(doc.line(no).text, tabSize);
      if (w !== null) return w;
    }
    return 0;
  };
  return Math.min(Math.floor(Math.min(near(-1), near(1)) / unit), MAX_LEVELS);
}

/** n 层线的背景：每层一根 1px 的竖线。按层数缓存，装饰对象能复用。 */
function guideDeco(levels: number, unit: number, padLeft: string): Decoration {
  const key = `${levels}:${unit}`;
  let d = decoCache.get(key);
  if (!d) {
    const layers: string[] = [];
    const pos: string[] = [];
    for (let i = 0; i < levels; i++) {
      layers.push("linear-gradient(var(--cm-indent-guide), var(--cm-indent-guide))");
      pos.push(`calc(${padLeft} + ${i * unit}ch) 0`);
    }
    d = Decoration.line({
      attributes: {
        style:
          `background-image: ${layers.join(", ")}; ` +
          `background-size: 1px 100%; background-repeat: no-repeat; ` +
          `background-position: ${pos.join(", ")};`,
      },
    });
    decoCache.set(key, d);
  }
  return d;
}
const decoCache = new Map<string, Decoration>();

/**
 * `padLeft`：.cm-line 的左内边距（背景从内边距外缘起画，竖线要往里挪这么多
 * 才对得上字符列）。
 */
export function indentGuides(padLeft: string): Extension {
  const plugin = ViewPlugin.fromClass(
    class {
      decorations: DecorationSet;
      unit: number;
      constructor(view: EditorView) {
        this.unit = this.detect(view);
        this.decorations = this.build(view);
      }
      detect(view: EditorView): number {
        return detectIndentUnit(view.state.doc.iterLines(), view.state.tabSize);
      }
      update(u: ViewUpdate) {
        if (u.docChanged) this.unit = this.detect(u.view);
        if (u.docChanged || u.viewportChanged) this.decorations = this.build(u.view);
      }
      build(view: EditorView): DecorationSet {
        const { doc, tabSize } = view.state;
        const b = new RangeSetBuilder<Decoration>();
        // 折叠会把可见区切成几段，相邻两段可能落在同一行上：同一行只挂一次。
        let done = 0;
        for (const { from, to } of view.visibleRanges) {
          const first = Math.max(doc.lineAt(from).number, done + 1);
          const last = doc.lineAt(to).number;
          for (let no = first; no <= last; no++) {
            const levels = guideLevels(doc, no, this.unit, tabSize);
            if (levels > 0) b.add(doc.line(no).from, doc.line(no).from, guideDeco(levels, this.unit, padLeft));
          }
          done = Math.max(done, last);
        }
        return b.finish();
      }
    },
    { decorations: (v) => v.decorations },
  );
  return [
    plugin,
    EditorView.theme({
      "&": { "--cm-indent-guide": "color-mix(in srgb, var(--text) 18%, transparent)" },
    }),
  ];
}
