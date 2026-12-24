import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { Markdown } from "./Markdown";

/** 只比画出来的结构：标签之间的空白、没有样式的 class 不算。 */
const html = (text: string, animated: boolean, breaks: boolean) =>
  renderToStaticMarkup(createElement(Markdown, { text, animated, breaks }))
    .replace(' data-md-animated=""', "")
    .replace(/ class="contains-task-list"/g, "")
    // 思考的长段落按行分块，块的边界就是一个断行。
    .replace(/<\/span><span data-lines="" style="display:block">/g, "<br/>\n")
    .replace(/<p><span data-lines="" style="display:block">/g, "<p>")
    .replace(/<\/span><\/p>/g, "</p>")
    .replace(/>\s+</g, "><")
    // 块和裸文字（没闭合的原始 HTML）之间的换行，浏览器不显示。
    .replace(/(<\/(?:p|div|pre|ul|ol|h\d)>)\n+/g, "$1")
    .replace(/\n+(<(?:p|div|pre|ul|ol|h\d)[ >])/g, "$1");

const CASES = [
  "引子：\n\n1. 第一项\n\n   续行\n\n2. 第二项\n\n   - 子项\n   - 子项二\n\n3. 第三项\n\n结尾",
  "1. foo\n- bar\n- baz\n\n2. qux\n- a\n\n- b\n\n3. end",
  "- a\n- b\n\n- c\nlazy\n\n* other\n\n* list\n\npara",
  "- [ ] todo\n\n- [x] done\n\nafter\n\n5. five\n\n6. six",
  "1. code\n\n   ```js\n   const a = 1;\n\n   const b = 2;\n   ```\n\n2. next\n\n- - -\n\n- x\n\n  > quote\n\n- y",
  "- a\n\n outside\n\n- b\n\n- c",
  "- a\n2. b\n3. c\n\n4. d\n> q\n5. e\n\n6. f\n# h\n- z\n\n- w",
  // 两位数编号下面只缩进 3 格：子项其实不在这一项里。模型常这么写。
  "9. a\n\n   - x\n\n10. b\n\n   - y\n   - z\n\n11. c\n   - w\n\n   tail\n\n12. d",
  " - a\n\n- b\n\n  - c\n\n - d\n\n   e\n\n1. f\n\n  g",
];

/** 各种长块：每一种都有自己的增量切法，行数要够多才切得起来。 */
const rows = (n: number, f: (i: number) => string) => Array.from({ length: n }, (_, i) => f(i)).join("\n");
const LONG_CASES: Record<string, string> = {
  "inline script tag": "说到 `<script>` 标签\n\n第二段\n\n```css\n<style>\n<!-- x\n```\n\n结尾",
  "raw html": "a\n\n<!-- x\n\ny -->\n\nb\n\n<pre>\n\nq\n</pre>\n\nc\n<script>\n\n1\n</script>\n\nd",
  "reference links": '看 [甲][1] 和 [乙]\n\n- [甲][1]\n- x\n\n[1]: http://a.com "t"\n[乙]: http://b.com\n\n再看 [甲][1]\n\n```js\nlet a = [1]',
  "definition title on next line": "[a]\n\n[a]: http://a.com\n\"title\"\n\nend [a]",
  "many definitions": "看 [a3]\n\n" + rows(18, (i) => `[a${i}]: http://a.com/${i}`) + "\n\n尾 [a9]",
  "numbers inside a paragraph": "想\n2. 二\n3. 三\n" + rows(18, (i) => `句${i}`),
  footnote: "x[^1]\n\ny\n\n[^1]: note\n\nz",
  "no blank lines": "先看\n# 标题\n正文\n```js\nlet a = 1;\n```\n接着\n> 引用\n续行\n\n- 项\n- 项二\n## 又一个\n1. a\n2. b\n尾巴",
  "setext after fence": "```\na\n```\nT\n===\nb\n---\nc",
  "tight list": rows(6, (i) => `- 第 ${i} 项 **粗** \`c\``) + "\n  续行\n  - 子\n- 尾",
  "inner blank only": "- a\n\n  b\n- c\n- d\n\nend",
  "nested loose": "- a\n  - x\n\n  - y\n- b\n- c",
  table: "| 名 | 值 |\n| :-- | --: |\n" + rows(23, (i) => `| r${i} | \`${i}\` |`) + "\n\n之后",
  "ragged table": "| a | b |\n|---|---|\n" + rows(21, (i) => (i % 5 ? `| ${i} |` : `| ${i} | x \\| y | z |`)) + "\n尾行",
  paragraph: rows(20, (i) => `第${i}句 **粗${i}** 和 \`c${i}\`，[l](http://a.com/${i})`),
  "spanning marks": rows(9, (i) => `甲${i}`) + " **开\n" + rows(9, (i) => `乙${i}`) + "** 关\n" + rows(9, (i) => `丙${i}`),
  "paragraph to setext": rows(18, (i) => `行${i}`) + "\n---\n后",
};
const LONG_CODE =
  "```ts\n" + rows(45, (i) => `const a${i} = "x"; // ${i}`) + "\n/* 注释\n" + rows(42, (i) => `  let ${i} <&> "`) +
  "\n*/\n" + rows(50, (i) => `f(\`t${i}\`);`) + "\n```\n\n后面";

describe("streaming Markdown", () => {
  // 落定时直播块换成整段 parse 的历史行，两边画得不一样就会跳一下。
  // 逐个前缀比，等于把整段流一遍。
  it.each(CASES)("renders every prefix the same as the settled text (%#)", (md) => {
    for (const breaks of [false, true]) {
      for (let n = 1; n <= md.length; n++) {
        const text = md.slice(0, n);
        expect(html(text, true, breaks), JSON.stringify(text)).toBe(html(text, false, breaks));
      }
    }
  });

  it.each(Object.keys(LONG_CASES))("matches the settled text at every prefix: %s", (name) => {
    const md = LONG_CASES[name] ?? "";
    for (const breaks of [false, true]) {
      for (let n = 1; n <= md.length; n++) {
        const text = md.slice(0, n);
        expect(html(text, true, breaks), JSON.stringify(text)).toBe(html(text, false, breaks));
      }
    }
  }, 30_000);

  it("highlights a long code block the same as the settled text", () => {
    for (let n = 1; n <= LONG_CODE.length; n += 7) {
      const text = LONG_CODE.slice(0, n);
      expect(html(text, true, false), JSON.stringify(text.slice(-80))).toBe(html(text, false, false));
    }
    expect(html(LONG_CODE, true, false)).toBe(html(LONG_CODE, false, false));
  }, 30_000);
});
