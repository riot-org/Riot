import { describe, expect, it, vi } from "vitest";

import { createLiveTextStore, liveGap } from "./liveText";

describe("createLiveTextStore", () => {
  it("notifies subscribers only when a field actually changes", () => {
    const store = createLiveTextStore({ text: "", thinking: "" });
    const fn = vi.fn();
    const off = store.subscribe(fn);
    store.set({ text: "a", thinking: "" });
    store.set({ text: "a", thinking: "" });
    expect(fn).toHaveBeenCalledTimes(1);
    store.set({ text: "a", thinking: "b" });
    expect(fn).toHaveBeenCalledTimes(2);
    expect(store.get()).toEqual({ text: "a", thinking: "b" });
    off();
    store.set({ text: "ab", thinking: "b" });
    expect(fn).toHaveBeenCalledTimes(2);
  });
});

describe("liveGap", () => {
  it("renders every frame while cheap and backs off in proportion when expensive", () => {
    expect(liveGap(2)).toBe(0);
    expect(liveGap(40)).toBe(200);
  });
});
