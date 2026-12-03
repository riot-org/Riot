import { describe, expect, it } from "vitest";

import type { Block } from "../components/ProcessFold";
import type { Item } from "../hooks/useSession";
import { isUserTurn, promptExcerpt, replyExcerpt, tickSwell, turnPeek, visibleRange } from "./turnRail";

const row = (item: Item): Block => ({ kind: "row", item });
const user = (text: string, over: Partial<Extract<Item, { kind: "user" }>> = {}): Block =>
  row({ kind: "user", id: `u-${text}`, text, ...over });
const reply = (text: string): Block => row({ kind: "assistant", id: `a-${text}`, text });
const fold: Block = { kind: "fold", id: "f", items: [], live: false };

describe("isUserTurn", () => {
  it("only counts turns opened by a user prompt", () => {
    expect(isUserTurn([user("问"), reply("答")])).toBe(true);
    // 第一条提问之前自成一轮的东西：压缩分隔线、上次的报错。
    expect(isUserTurn([row({ kind: "compact", id: "c" })])).toBe(false);
    expect(isUserTurn([row({ kind: "error", id: "e", text: "坏了" })])).toBe(false);
    expect(isUserTurn([])).toBe(false);
  });
});

describe("promptExcerpt", () => {
  it("collapses whitespace so two card lines hold as much as possible", () => {
    expect(promptExcerpt("  第一行\n\n  第二行\t尾巴 ")).toBe("第一行 第二行 尾巴");
  });

  it("shows chip markers the way the bubble does", () => {
    const app =
      "改一下 the Riot app “记账本” (/Users/me/apps/ledger — read its AGENTS.md first; to show it, write a ```app block containing this directory) 的配色";
    expect(promptExcerpt(app)).toBe("改一下 @记账本 的配色");
    expect(promptExcerpt("把【登录按钮】`#login > button.primary`改成蓝色")).toBe("把登录按钮改成蓝色");
  });

  it("leaves file mentions and slash commands readable as they are", () => {
    expect(promptExcerpt("/review 看看 @src/App.tsx")).toBe("/review 看看 @src/App.tsx");
  });

  it("clips by code point and marks the cut", () => {
    expect(promptExcerpt("字".repeat(10), 4)).toBe("字字字字…");
    expect(promptExcerpt("😀😀😀", 2)).toBe("😀😀…");
    expect(promptExcerpt("刚好", 2)).toBe("刚好");
  });
});

describe("replyExcerpt", () => {
  it("strips markdown markers and keeps the words", () => {
    const md = [
      "## 结论",
      "",
      "改好了，**两处**需要你*确认*：",
      "",
      "- 第一处在 `src/a.ts`",
      "1. 第二处见 [文档](https://example.com/doc)",
      "> 引用的一句",
      "- [x] 做完的事",
    ].join("\n");
    expect(replyExcerpt(md)).toBe(
      "结论 改好了，两处需要你确认： 第一处在 src/a.ts 第二处见 文档 引用的一句 做完的事",
    );
  });

  it("skips code blocks, including one cut off before its closing fence", () => {
    expect(replyExcerpt("先看代码：\n```ts\nconst a = 1;\n```\n就这样。")).toBe("先看代码： 就这样。");
    expect(replyExcerpt("开头\n```\n一直到结尾都是代码")).toBe("开头");
  });

  it("flattens tables and drops the separator row", () => {
    expect(replyExcerpt("| 名字 | 数量 |\n|---|:-:|\n| 苹果 | 3 |")).toBe("名字 数量 苹果 3");
  });

  it("does not eat underscores or asterisks that are not emphasis", () => {
    expect(replyExcerpt("变量 snake_case_name 和 2 * 3 * 4")).toBe("变量 snake_case_name 和 2 * 3 * 4");
  });

  it("clips long replies", () => {
    const out = replyExcerpt("字".repeat(500), 20);
    expect(Array.from(out)).toHaveLength(21);
    expect(out.endsWith("…")).toBe(true);
  });
});

describe("turnPeek", () => {
  it("pairs the prompt with the last answer of the turn", () => {
    // 中间那句是过渡（"我先看看"），卡片里要的是这一轮最后给出的回答。
    expect(turnPeek([user("帮我改"), reply("我先看看"), fold, reply("改好了")])).toEqual({
      prompt: "帮我改",
      images: 0,
      reply: "改好了",
    });
  });

  it("has no reply while the turn has produced no text yet", () => {
    expect(turnPeek([user("帮我改"), fold])).toEqual({ prompt: "帮我改", images: 0, reply: "" });
  });

  it("carries what an image-only prompt and a build card need", () => {
    expect(turnPeek([user("", { images: ["data:a", "data:b"] })])).toMatchObject({ prompt: "", images: 2 });
    expect(turnPeek([user("", { nudge: "build_plan", planName: "重做首页" })])).toMatchObject({
      nudge: "build_plan",
      planName: "重做首页",
    });
  });

  it("is null for a turn that is not a user turn", () => {
    expect(turnPeek([row({ kind: "compact", id: "c" })])).toBeNull();
  });
});

describe("visibleRange", () => {
  it("spans from the first to the last visible turn, whatever order they arrive in", () => {
    expect(visibleRange([4, 2, 3])).toEqual([2, 4]);
    expect(visibleRange(new Set([7]))).toEqual([7, 7]);
  });

  it("has no answer when nothing is visible", () => {
    expect(visibleRange([])).toBeNull();
  });
});

describe("tickSwell", () => {
  it("is full under the pointer and gone three and a half rows away", () => {
    expect(tickSwell(0)).toBe(1);
    expect(tickSwell(3.5)).toBe(0);
    expect(tickSwell(10)).toBe(0);
  });

  it("falls off steadily, the same on both sides", () => {
    const steps = [0, 0.5, 1, 2, 3].map(tickSwell);
    expect(steps).toEqual([...steps].sort((a, b) => b - a));
    expect(tickSwell(-2)).toBe(tickSwell(2));
    // Codex 的四档是 1 / 0.7 / 0.4 / 0.2，这条曲线在邻近两格上和它差不到 0.05。
    expect(tickSwell(1)).toBeCloseTo(0.7, 1);
    expect(tickSwell(2)).toBeCloseTo(0.4, 1);
  });
});
