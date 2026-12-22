import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { FileChange, TurnChanges } from "../bridge";

const host = vi.hoisted(() => ({ fetch: vi.fn(), undo: vi.fn() }));
vi.mock("../bridge", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../bridge")>()),
  sessionTurnChanges: host.fetch,
  undoTurn: host.undo,
}));

import { setLocaleChoice } from "../i18n";
import { subscribeDiskChanged } from "../lib/diskChanged";
import {
  placeTurnChanges,
  TurnChangesCard,
  type TurnChangesState,
  useTurnChanges,
} from "./TurnChangesCard";

const file = (path: string, added = 1, removed = 0): FileChange => ({
  path,
  status: "modified",
  added,
  removed,
  hunks: [],
  truncated: false,
});
const turn = (messageId: string, changes: FileChange[], followUps: string[] = []): TurnChanges => ({
  messageId,
  followUps,
  undo: "ready",
  changes,
});

describe("placeTurnChanges", () => {
  const place = (list: TurnChanges[], ids: (string | undefined)[], answered = ids.map(() => true)) =>
    [...placeTurnChanges(list, ids, answered)].map(([i, t]) => [i, t.messageId]);

  it("落在自己那一轮，认得历史和实时两种条目 id，没改文件的不画", () => {
    const list = [turn("m1", [file("a")]), turn("m2", []), turn("m3", [file("b")])];
    expect(place(list, ["m1-u0", "m2-u4", "m3"])).toEqual([
      [0, "m1"],
      [2, "m3"],
    ]);
  });

  it("轮中有插话时落在最后一段末尾；后面新开的一轮不会把它带走", () => {
    const list = [turn("m1", [file("a")], ["more"])];
    expect(place(list, ["m1", "more", "local-9"])).toEqual([[1, "m1"]]);
  });

  it("回退之后只剩提问的那一轮不画", () => {
    expect(place([turn("m1", [file("a")])], ["m1"], [false])).toEqual([]);
  });
});

describe("界面", () => {
  let el: HTMLElement;
  let root: ReturnType<typeof createRoot>;
  beforeEach(() => {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    setLocaleChoice("zh-CN");
    el = document.createElement("div");
    root = createRoot(el);
  });
  afterEach(() => {
    act(() => root.unmount());
    setLocaleChoice(null);
    host.fetch.mockReset();
    host.undo.mockReset();
  });

  it("文件多时先列五个，点开列全", () => {
    const changes = Array.from({ length: 8 }, (_, i) => file(`f${i}.ts`, 2, 1));
    act(() => root.render(createElement(TurnChangesCard, { sessionId: "s", turn: turn("m", changes), busy: false })));
    expect(el.textContent).toContain("改了 8 个文件");
    expect(el.textContent).toContain("+16");
    expect(el.querySelectorAll(".change")).toHaveLength(5);
    const more = el.querySelector<HTMLButtonElement>(".cc-more");
    expect(more?.textContent).toBe("另外 3 个文件");
    act(() => more?.click());
    expect(el.querySelectorAll(".change")).toHaveLength(8);
  });

  it("撤销和恢复：成了通知重读，不成把原因摆在卡片上；存不全的不给撤", async () => {
    const changed = vi.fn();
    const off = subscribeDiskChanged(changed);
    const render = (undo: TurnChanges["undo"], busy = false) =>
      act(() =>
        root.render(
          createElement(TurnChangesCard, { sessionId: "s", turn: { ...turn("m", [file("a")]), undo }, busy }),
        ),
      );
    const button = (label: string) =>
      [...el.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent === label);
    const click = (label: string) => act(async () => button(label)?.click());

    render("ready");
    host.undo.mockResolvedValueOnce(undefined);
    await click("撤销");
    expect(host.undo).toHaveBeenLastCalledWith("s", "m", false);
    expect(changed).toHaveBeenCalledTimes(1);

    render("undone");
    expect(el.textContent).toContain("已撤销 1 个文件的改动");
    host.undo.mockRejectedValueOnce("a 后来又被改过");
    await click("恢复");
    expect(host.undo).toHaveBeenLastCalledWith("s", "m", true);
    expect(el.textContent).toContain("a 后来又被改过");
    expect(changed).toHaveBeenCalledTimes(1);

    render("ready", true);
    expect(button("撤销")?.disabled).toBe(true);
    render("unavailable");
    expect(button("撤销")).toBeUndefined();
    off();
  });

  it("只在空闲时取；重新跑起来后最后一轮先不画，跑完取到新的才画", async () => {
    let seen: TurnChangesState | null = null;
    const Probe = ({ busy }: { busy: boolean }) => {
      seen = useTurnChanges({ sessionId: "s", busy, rev: 0, visible: true });
      return null;
    };
    const render = (busy: boolean) => act(async () => root.render(createElement(Probe, { busy })));
    host.fetch.mockResolvedValue([turn("m1", [file("old")])]);
    await render(false);
    expect(seen).toMatchObject({ tailReady: true, turns: [{ messageId: "m1" }] });
    await render(true);
    expect(host.fetch).toHaveBeenCalledTimes(1);
    expect(seen).toMatchObject({ tailReady: false, turns: [{ messageId: "m1" }] });
    host.fetch.mockResolvedValue([turn("m1", [file("new")])]);
    await render(false);
    expect(seen).toMatchObject({ tailReady: true, turns: [{ changes: [{ path: "new" }] }] });
  });
});
