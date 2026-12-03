import { describe, expect, it } from "vitest";

import { fromBase64, normalizeExtensions, openOptions, safeFileName, saveBytes, toBase64 } from "./appFiles";

describe("riot.files 的参数", () => {
  it("扩展名收成不带点的小写，认不出的丢掉", () => {
    expect(normalizeExtensions([".CSV", "json", "*.txt", "image/png", 42, "", ".csv"])).toEqual(["csv", "json", "txt"]);
    expect(normalizeExtensions("csv")).toEqual([]);
    expect(normalizeExtensions(undefined)).toEqual([]);
  });

  it("打开的参数：默认单选、按文字读", () => {
    expect(openOptions(undefined)).toEqual({ extensions: [], multiple: false, as: "text" });
    expect(openOptions({ accept: [".png"], multiple: true, as: "base64" })).toEqual({
      extensions: ["png"],
      multiple: true,
      as: "base64",
    });
    // 不认识的取值落回默认，不照单全收。
    expect(openOptions({ multiple: "yes", as: "path" })).toEqual({ extensions: [], multiple: false, as: "text" });
  });

  it("建议的文件名只留一个名字：存到哪由用户在对话框里定", () => {
    expect(safeFileName("report.csv")).toBe("report.csv");
    expect(safeFileName("../../.zshrc")).toBe("zshrc");
    expect(safeFileName("C:\\Users\\me\\.ssh\\authorized_keys")).toBe("authorized_keys");
    expect(safeFileName("/etc/passwd")).toBe("passwd");
    expect(safeFileName('a<b>:"c|d?*.txt')).toBe("a b c d .txt");
    expect(safeFileName("")).toBe("untitled.txt");
    expect(safeFileName("...")).toBe("untitled.txt");
    expect(safeFileName(undefined)).toBe("untitled.txt");
    expect(safeFileName("x".repeat(300)).length).toBe(120);
  });
});

describe("内容的编码", () => {
  it("base64 来回不走样，大块也不爆栈", () => {
    const bytes = new Uint8Array(200_000).map((_, i) => i % 251);
    const back = fromBase64(toBase64(bytes));
    expect(back.length).toBe(bytes.length);
    expect(back.every((b, i) => b === bytes[i])).toBe(true);
    expect(toBase64(new Uint8Array())).toBe("");
  });

  it("保存的内容：文字按 UTF-8，base64 解出来", () => {
    expect(Array.from(saveBytes({ text: "收盘" }))).toEqual([0xe6, 0x94, 0xb6, 0xe7, 0x9b, 0x98]);
    expect(Array.from(saveBytes({ base64: "AQID" }))).toEqual([1, 2, 3]);
    expect(saveBytes({}).length).toBe(0);
    expect(() => saveBytes({ base64: "不是 base64" })).toThrow();
  });
});
