import { micromark } from "micromark";
import { gfm, gfmHtml } from "micromark-extension-gfm";
import { describe, expect, it } from "vitest";

import { inlineClosed, parseFence, splitListRuns, splitMarkdown, splitMarkdownBlocks, splitParagraph, splitTable } from "./mdBlocks";

const html = (md: string) =>
  micromark(md, { extensions: [gfm()], htmlExtensions: [gfmHtml()] })
    .replace(/\n+/g, "\n")
    .trim();

const CASES = [
  "# Title\n\nPara one\nline two\n\n- a\n- b\n\n- c\n\nAfter list\n\n1. x\n\n2. y\n\n   continued\n\nend",
  "Text\n\n```js\nconst a = 1;\n\n\nconst b = 2;\n```\n\nAfter code\n\n~~~\n```\n\nstill code\n~~~\n\nDone",
  "| a | b |\n|---|---|\n| 1 | 2 |\n\nNext para\n\n> quote\n\n> quote2\n\n---\n\nhr above",
  "Para\n\n    indented code\n\n    more\n\nPara2\n\n* item\n\n  item para\n\n* item2",
  "see [x][1]\n\n[1]: http://a.com\n\ntext",
  "中文段落。\n\n## 小标题\n\n- 列表\n  - 嵌套\n\n  续行\n\n结尾",
  "1. step\n   ```bash\n   echo hi\n\n   echo there\n   ```\n\n2. step two\n\nok",
];

describe("splitMarkdownBlocks", () => {
  // 流式渲染按块切开后，拼起来的结果必须和整段解析一模一样 —— 否则
  // 落定那一刻画面会跳。逐个前缀验一遍，等价于把整段"流"一次。
  it.each(CASES)("renders every streaming prefix identically to the whole text (%#)", (md) => {
    for (let n = 1; n <= md.length; n++) {
      const text = md.slice(0, n);
      const parts = splitMarkdownBlocks(text);
      expect(parts.join("\n")).toBe(text);
      const { defs } = splitMarkdown(text);
      const joined = parts.map((p) => html(defs ? `${defs}\n\n${p}` : p)).join("\n").replace(/\n+/g, "\n").trim();
      expect(joined, `prefix ${JSON.stringify(text)}`).toBe(html(text));
    }
  });

  it("splits plain paragraphs but never between list items", () => {
    // 已经在列表里时，列表项前面不切：可能是同一个松散列表的下一项。
    expect(splitMarkdownBlocks("a\n\nb\n\n- x\n\n- y")).toEqual(["a\n", "b\n", "- x\n\n- y"]);
    expect(splitMarkdownBlocks("- x\n\nafter")).toEqual(["- x\n", "after"]);
  });

  it("splits around reference definitions and hands them back separately", () => {
    expect(splitMarkdown("[a][1]\n\n[1]: http://x")).toEqual({
      blocks: ["[a][1]\n", "[1]: http://x"],
      defs: "[1]: http://x",
    });
  });

  it("keeps splitting when HTML tags only appear inside code", () => {
    expect(splitMarkdownBlocks("说到 `<script>`\n\nb\n\nc")).toHaveLength(3);
    expect(splitMarkdownBlocks("```\n<!-- x\n```\n\nb\n\nc")).toHaveLength(3);
  });
});

describe("splitListRuns", () => {
  it("cuts a loose list per blank-separated item so earlier items stay memoized", () => {
    expect(splitListRuns("3. a\n\n   more\n\n4. b\n5. c")).toEqual([
      { kind: "list", ordered: true, start: 3, segs: ["3. a\n\n   more\n", "4. b", "5. c"], loose: true },
    ]);
  });

  it("starts a new list when the marker type changes", () => {
    expect(splitListRuns("1. a\n- x\n- y\n\n2. b")?.map((r) => r.kind === "list" && r.start)).toEqual([1, 1, 2]);
  });

  it("returns null for anything that does not start with a list", () => {
    expect(splitListRuns("para\n- a")).toBeNull();
    expect(splitListRuns("- - -")).toBeNull();
  });
});

describe("long single blocks", () => {
  const many = (n: number, f: (i: number) => string) => Array.from({ length: n }, (_, i) => f(i));

  it("cuts tables into row groups", () => {
    const t = splitTable(["| a | b |", "|---|---|", ...many(45, (i) => `| ${i} | x |`)].join("\n"));
    expect(t?.groups.map((g) => g.split("\n").length)).toEqual([20, 20, 5]);
    expect(splitTable("| a |\n|---|---|\n| 1 |")).toBeNull();
  });

  it("cuts long paragraphs only where inline marks are balanced", () => {
    expect(splitParagraph(many(30, (i) => `第${i}句`).join("\n"))?.length).toBeGreaterThan(2);
    expect(splitParagraph(["**开", ...many(30, (i) => `第${i}句`)].join("\n"))).toHaveLength(1);
    expect(inlineClosed("a **b** `c*` [d](e)")).toBe(true);
    expect(inlineClosed("a **b")).toBe(false);
    expect(inlineClosed("a `b")).toBe(false);
  });

  it("reads plain fences", () => {
    expect(parseFence("```js\na\n```")).toEqual({ lang: "js", code: "a", closed: true });
    expect(parseFence("```js\na\n")).toEqual({ lang: "js", code: "a", closed: false });
    expect(parseFence("```12:14:src/a.rs\na")).toBeNull();
  });
});
