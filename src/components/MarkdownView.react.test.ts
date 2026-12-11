import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../bridge", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../bridge")>()),
  readFileBytes: vi.fn(async () => new ArrayBuffer(4)),
}));

import MarkdownView from "./MarkdownView";

const enc = (s: string) => new TextEncoder().encode(s).buffer as ArrayBuffer;
const wait = async (ms = 50) => {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
};

// 预览面板点「刷新」会重读文件、换一份 buf 进来。React 对同一段 HTML 不重贴，
// 节点还是上一轮换过 src 的那些 —— 这里用真实的挂载把两种情况都走一遍。
describe("MarkdownView 刷新后图片还在", () => {
  beforeEach(() => {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    let n = 0;
    URL.createObjectURL = vi.fn(() => `blob:t/${++n}`);
    URL.revokeObjectURL = vi.fn();
  });
  afterEach(() => vi.restoreAllMocks());

  it.each([
    ["内容不变", "# r\n\n![a](assets/a.png)\n", "# r\n\n![a](assets/a.png)\n"],
    ["内容变了", "# r\n\n![a](assets/a.png)\n", "# r\n\n![a](/proj/r/assets/a.png)\n\nmore\n"],
  ])("%s", async (_name, v1, v2) => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    await act(async () => {
      root.render(createElement(MarkdownView, { buf: enc(v1), path: "/proj/r/报告.md" }));
    });
    await wait(300);
    const srcs = () => Array.from(host.querySelectorAll("img")).map((i) => i.getAttribute("src"));
    const revoked = () => vi.mocked(URL.revokeObjectURL).mock.calls.map((c) => c[0]);
    expect(srcs()[0]).toMatch(/^blob:/);

    await act(async () => {
      root.render(createElement(MarkdownView, { buf: enc(v2), path: "/proj/r/报告.md" }));
    });
    await wait(300);
    const now = srcs()[0];
    expect(now).toMatch(/^blob:/);
    expect(revoked()).not.toContain(now);
    act(() => root.unmount());
  });

  // 切到别的文件再切回来、点刷新但内容没变：父组件重渲染，传进来的是**同一个**
  // buf。React 19 比的是 dangerouslySetInnerHTML 那个对象的引用，不是字符串 ——
  // 每次渲染新建 `{__html}` 就会把整段 HTML 重贴一遍，图片变回裂图。
  it("父组件重渲染（同一个 buf）图片不被冲掉", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    const buf = enc("# r\n\n![a](assets/a.png)\n");
    const view = () => createElement(MarkdownView, { buf, path: "/proj/r/报告.md" });
    await act(async () => root.render(view()));
    await wait(300);
    const first = host.querySelector("img")?.getAttribute("src");
    expect(first).toMatch(/^blob:/);

    await act(async () => root.render(view()));
    await wait(100);
    expect(host.querySelector("img")?.getAttribute("src")).toBe(first);
    act(() => root.unmount());
  });
});
