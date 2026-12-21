import { Text } from "@codemirror/state";
import { describe, expect, it } from "vitest";

import { detectIndentUnit, guideLevels, indentWidth } from "./indentGuides";

describe("indentWidth", () => {
  it("空格按列数，tab 展开到下一个制表位", () => {
    expect(indentWidth("    x", 4)).toBe(4);
    expect(indentWidth("\tx", 4)).toBe(4);
    expect(indentWidth("  \tx", 4)).toBe(4);
    expect(indentWidth("x", 4)).toBe(0);
  });
  it("整行空白是 null", () => {
    expect(indentWidth("", 4)).toBeNull();
    expect(indentWidth("   ", 4)).toBeNull();
  });
});

describe("detectIndentUnit", () => {
  it("两空格和四空格的文件各自认出来", () => {
    expect(detectIndentUnit(["a", "  b", "    c", "  d"], 4)).toBe(2);
    expect(detectIndentUnit(["a", "    b", "        c"], 4)).toBe(4);
  });
  it("tab 缩进按 tabSize", () => {
    expect(detectIndentUnit(["a", "\tb", "\t\tc"], 4)).toBe(4);
  });
  it("零星的单空格对齐不算一层一列", () => {
    expect(detectIndentUnit(["/**", " * x", " */", "  a"], 4)).toBe(2);
  });
  it("没有缩进的文件给 tabSize", () => {
    expect(detectIndentUnit(["a", "b"], 4)).toBe(4);
  });
});

describe("guideLevels", () => {
  const doc = Text.of([
    "function f() {", // 1
    "  if (x) {", // 2
    "    a();", // 3
    "", // 4  块内部的空行：取上下较浅的 → 2 层
    "    b();", // 5
    "  }", // 6
    "}", // 7
    "", // 8  两个顶层函数之间：0 层
    "function g() {}", // 9
  ]);
  it("缩进 n 层画 n 根", () => {
    expect(guideLevels(doc, 1, 2, 4)).toBe(0);
    expect(guideLevels(doc, 2, 2, 4)).toBe(1);
    expect(guideLevels(doc, 3, 2, 4)).toBe(2);
  });
  it("空行接上下文，不在顶层之间多出线", () => {
    expect(guideLevels(doc, 4, 2, 4)).toBe(2);
    expect(guideLevels(doc, 8, 2, 4)).toBe(0);
  });
});
