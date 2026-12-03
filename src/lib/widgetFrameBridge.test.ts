/**
 * 沙箱页里的桥接脚本（src-tauri/assets/widget-frame.html）给应用的
 * `riot.ai` / `riot.notify` / `riot.files`：参数收成什么样发给父页面、回包怎么
 * 对上。脚本是一段内联的 IIFE，这里把它从页面里取出来在 jsdom 里跑一遍 ——
 * 它没有别的地方能被测到，而应用（模型写的代码）直接照着这些接口写。
 */

import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// 页面原文。`?raw` 由 Vite 读成字符串（类型见 src/vite-env.d.ts）。
import html from "../../src-tauri/assets/widget-frame.html?raw";

interface Posted {
  riotWidget: true;
  type: string;
  id?: number;
  op?: string;
  args?: Record<string, unknown>;
}

interface RiotApi {
  menubar: { set(item: unknown): Promise<void>; clear(): Promise<void> };
  ai: { complete(input: unknown): Promise<string> };
  notify(title: unknown, body?: unknown): Promise<void>;
  files: { open(opts?: unknown): Promise<unknown>; save(opts?: unknown): Promise<boolean> };
}

const posted: Posted[] = [];
let riot: RiotApi;

/** 父页面的回包。 */
function answer(msg: Record<string, unknown>): void {
  window.dispatchEvent(new MessageEvent("message", { data: { riotHost: true, ...msg }, source: window }));
}

/** 最近一次 `call`。 */
function lastCall(): Posted {
  const calls = posted.filter((m) => m.type === "call");
  const last = calls[calls.length - 1];
  if (!last) throw new Error("没有发出 call");
  return last;
}

beforeAll(() => {
  const script = /<script>([\s\S]*?)<\/script>/.exec(html)?.[1];
  if (!script) throw new Error("沙箱页里找不到桥接脚本");
  // jsdom 没有 ResizeObserver；顶层窗口的 parent 就是它自己，postMessage 换成记录。
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe(): void {}
      disconnect(): void {}
    },
  );
  window.postMessage = ((msg: Posted) => {
    posted.push(msg);
  }) as typeof window.postMessage;
  new Function(script)();
  riot = (window as unknown as { riot: RiotApi }).riot;
});

beforeEach(() => {
  posted.length = 0;
});

describe("riot.ai.complete", () => {
  it("一句话 = 一条用户消息；回包里的文字就是结果", async () => {
    const p = riot.ai.complete("点评一下今天的行情");
    const c = lastCall();
    expect(c.op).toBe("ai.complete");
    expect(c.args).toEqual({ messages: [{ role: "user", content: "点评一下今天的行情" }] });
    answer({ type: "call-result", id: c.id, value: "震荡收涨。" });
    await expect(p).resolves.toBe("震荡收涨。");
  });

  it("对象：messages / system / maxTokens 原样带上，prompt 当成一条用户消息", () => {
    void riot.ai.complete({
      system: "你是点评员",
      messages: [{ role: "user", content: "茅台" }, { role: "assistant", content: "涨了" }, { content: 42 }],
      maxTokens: 300.7,
    });
    expect(lastCall().args).toEqual({
      system: "你是点评员",
      messages: [
        { role: "user", content: "茅台" },
        { role: "assistant", content: "涨了" },
        { role: "user", content: "42" },
      ],
      maxTokens: 300,
    });
    void riot.ai.complete({ prompt: "只有一句" });
    expect(lastCall().args).toEqual({ messages: [{ role: "user", content: "只有一句" }] });
  });

  it("父页面说不行：带着原因拒绝", async () => {
    const p = riot.ai.complete("x");
    answer({ type: "call-result", id: lastCall().id, error: "ai 权限已被你关闭。" });
    await expect(p).rejects.toThrow("ai 权限已被你关闭。");
    await expect(riot.ai.complete(42)).rejects.toThrow(TypeError);
  });

  it("回包按 id 对上，不串", async () => {
    const a = riot.ai.complete("A");
    const idA = lastCall().id;
    const b = riot.ai.complete("B");
    const idB = lastCall().id;
    expect(idA).not.toBe(idB);
    answer({ type: "call-result", id: idB, value: "答 B" });
    answer({ type: "call-result", id: idA, value: "答 A" });
    await expect(a).resolves.toBe("答 A");
    await expect(b).resolves.toBe("答 B");
  });
});

describe("riot.notify", () => {
  it("标题和正文截短了发出去；两种写法都行", async () => {
    const p = riot.notify("到价提醒", "茅台到 1800 了");
    const c = lastCall();
    expect([c.op, c.args]).toEqual(["notify", { title: "到价提醒", body: "茅台到 1800 了" }]);
    answer({ type: "call-result", id: c.id, value: null });
    await expect(p).resolves.toBeUndefined();

    void riot.notify({ title: "长".repeat(500), body: "文".repeat(2000) });
    const long = lastCall().args as { title: string; body: string };
    expect([long.title.length, long.body.length]).toEqual([120, 500]);
    void riot.notify("只有标题");
    expect(lastCall().args).toEqual({ title: "只有标题", body: "" });
  });

  it("没有标题不发", async () => {
    await expect(riot.notify("   ")).rejects.toThrow(TypeError);
    await expect(riot.notify(undefined)).rejects.toThrow(TypeError);
    expect(posted.filter((m) => m.type === "call")).toEqual([]);
  });
});

describe("riot.files", () => {
  it("open：过滤条件收一遍，默认单选、按文字读", async () => {
    const p = riot.files.open({ accept: [".csv", 42, ".json"], multiple: "yes", as: "path" });
    const c = lastCall();
    expect([c.op, c.args]).toEqual(["files.open", { accept: [".csv", ".json"], multiple: false, as: "text" }]);
    answer({ type: "call-result", id: c.id, value: { name: "a.csv", size: 3, text: "1,2" } });
    await expect(p).resolves.toEqual({ name: "a.csv", size: 3, text: "1,2" });

    void riot.files.open();
    expect(lastCall().args).toEqual({ accept: [], multiple: false, as: "text" });
    void riot.files.open({ multiple: true, as: "base64" });
    expect(lastCall().args).toEqual({ accept: [], multiple: true, as: "base64" });
  });

  it("open：用户取消是 null", async () => {
    const p = riot.files.open();
    answer({ type: "call-result", id: lastCall().id, value: null });
    await expect(p).resolves.toBeNull();
  });

  it("save：文字或 base64；结果是存了没有", async () => {
    const p = riot.files.save({ name: "report.csv", text: "a,b" });
    const c = lastCall();
    expect([c.op, c.args]).toEqual(["files.save", { name: "report.csv", text: "a,b" }]);
    answer({ type: "call-result", id: c.id, value: true });
    await expect(p).resolves.toBe(true);

    const cancelled = riot.files.save({ name: "x.png", base64: "AQID" });
    expect(lastCall().args).toEqual({ name: "x.png", base64: "AQID" });
    answer({ type: "call-result", id: lastCall().id, value: false });
    await expect(cancelled).resolves.toBe(false);
  });

  it("只认用户刚点过：没有用户操作时不发", async () => {
    vi.stubGlobal("navigator", { userActivation: { isActive: false } });
    try {
      await expect(riot.files.open()).rejects.toThrow("riot.files.open");
      await expect(riot.files.save({ name: "a", text: "b" })).rejects.toThrow("riot.files.save");
      expect(posted.filter((m) => m.type === "call")).toEqual([]);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

describe("riot.menubar", () => {
  it("一段文字或 { title, tooltip }；太长的先截一道", async () => {
    const p = riot.menubar.set("1800.5 ▲");
    const c = lastCall();
    expect([c.op, c.args]).toEqual(["menubar.set", { title: "1800.5 ▲", tooltip: "" }]);
    answer({ type: "call-result", id: c.id, value: null });
    await expect(p).resolves.toBeUndefined();

    void riot.menubar.set({ title: 1800.5, tooltip: "贵州茅台" });
    expect(lastCall().args).toEqual({ title: "1800.5", tooltip: "贵州茅台" });
    void riot.menubar.set({ title: "长".repeat(500), tooltip: "文".repeat(500) });
    const long = lastCall().args as { title: string; tooltip: string };
    expect([long.title.length, long.tooltip.length]).toEqual([80, 200]);
    void riot.menubar.set({ title: null });
    expect(lastCall().args).toEqual({ title: "", tooltip: "" });
  });

  it("clear 是单独的一种调用；宿主说不行就带着原因拒绝", async () => {
    const p = riot.menubar.clear();
    const c = lastCall();
    expect(c.op).toBe("menubar.clear");
    answer({ type: "call-result", id: c.id, error: "这台电脑上的 Riot 不支持菜单栏项" });
    await expect(p).rejects.toThrow("不支持菜单栏项");
  });
});
