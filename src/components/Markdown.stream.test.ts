import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { Markdown } from "./Markdown";

/** 只比画出来的结构：标签之间的空白、没有样式的 class 不算。 */
const html = (text: string, animated: boolean, breaks: boolean) =>
  renderToStaticMarkup(createElement(Markdown, { text, animated, breaks }))
    .replace(' data-md-animated=""', "")
    .replace(/ class="contains-task-list"/g, "")
    .replace(/>\s+</g, "><");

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
});
