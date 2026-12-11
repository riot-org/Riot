import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// 只有这两个路径"在盘上"。
const ON_DISK = new Set([
  "/proj/reports/r1/assets/a.png",
  "/proj/reports/r1/assets/b.png",
]);
vi.mock("../bridge", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../bridge")>()),
  readFileBytes: vi.fn(async (p: string) => {
    if (ON_DISK.has(p)) return new ArrayBuffer(4);
    throw new Error(`not found: ${p}`);
  }),
}));

import { readFileBytes } from "../bridge";
import { loadLocalImages } from "./MarkdownView";

const flush = () => new Promise((r) => setTimeout(r, 0));

describe("Markdown 预览里的本地图片", () => {
  beforeEach(() => {
    let n = 0;
    URL.createObjectURL = vi.fn(() => `blob:test/${++n}`);
    URL.revokeObjectURL = vi.fn();
    vi.mocked(readFileBytes).mockClear();
  });
  afterEach(() => vi.restoreAllMocks());

  it("相对文件目录、相对项目根都能显示，远程的不碰", async () => {
    const body = document.createElement("div");
    body.innerHTML = [
      // 按 Markdown 的规矩：相对文件所在目录。
      '<img src="assets/a.png" alt="a">',
      // 模型沿用对话里的习惯：相对项目根。
      '<img src="reports/r1/assets/b.png" alt="b">',
      '<img src="https://example.com/x.png" alt="remote">',
      '<img src="assets/missing.png" alt="missing">',
    ].join("");
    const cleanup = loadLocalImages(body, "/proj/reports/r1/报告.md", "/proj");
    await flush();
    await flush();

    const [a, b, remote, missing] = Array.from(body.querySelectorAll("img"));
    expect(a?.getAttribute("src")).toMatch(/^blob:/);
    expect(b?.getAttribute("src")).toMatch(/^blob:/);
    expect(remote?.getAttribute("src")).toBe("https://example.com/x.png");
    // 找不到的不留应用 origin 下的假地址（那会请求 tauri://localhost/assets/…）。
    expect(missing?.hasAttribute("src")).toBe(false);
    // 先试文件目录，再试项目根。
    expect(vi.mocked(readFileBytes).mock.calls.map((c) => c[0])).toContain(
      "/proj/reports/r1/reports/r1/assets/b.png",
    );

    cleanup();
    expect(URL.revokeObjectURL).toHaveBeenCalledTimes(2);
  });

  it("同一批节点再处理一次（刷新后 HTML 没变、React 没重贴）照样换上新图", async () => {
    const body = document.createElement("div");
    body.innerHTML = '<img src="assets/a.png" alt="a">';
    const first = loadLocalImages(body, "/proj/reports/r1/报告.md", "/proj");
    await flush();
    const img = body.querySelector("img");
    const before = img?.getAttribute("src");
    expect(before).toMatch(/^blob:/);

    // 刷新：旧的清理回收了 blob，节点原封不动地再处理一次。
    first();
    const second = loadLocalImages(body, "/proj/reports/r1/报告.md", "/proj");
    await flush();
    const after = img?.getAttribute("src");
    expect(after).toMatch(/^blob:/);
    expect(after).not.toBe(before);
    second();
  });
});
