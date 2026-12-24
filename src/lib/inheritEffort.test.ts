import { beforeEach, describe, expect, it, vi } from "vitest";

import type { SessionInfo, ThinkingPolicy } from "../bridge";

const setSessionThinking = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("../bridge", () => ({ setSessionThinking }));

import { inheritEffort } from "./inheritEffort";

const session = (id: string, thinking: ThinkingPolicy) => ({ id, thinking }) as SessionInfo;
const high: ThinkingPolicy = { mode: "fixed", level: "high" };
const max: ThinkingPolicy = { mode: "fixed", level: "max" };

describe("inheritEffort", () => {
  beforeEach(() => {
    setSessionThinking.mockReset().mockResolvedValue(undefined);
  });

  it("copies the previous session's effort, including off", async () => {
    expect((await inheritEffort(session("b", high), session("a", max))).thinking).toEqual(max);
    expect(setSessionThinking).toHaveBeenCalledWith("b", max);
    const off: ThinkingPolicy = { mode: "disabled" };
    expect((await inheritEffort(session("b", high), session("a", off))).thinking).toEqual(off);
  });

  it("does nothing without a previous session or when already equal", async () => {
    const info = session("b", high);
    expect(await inheritEffort(info, null)).toBe(info);
    expect(await inheritEffort(info, session("a", high))).toBe(info);
    expect(setSessionThinking).not.toHaveBeenCalled();
  });

  it("shows what the host really has when saving fails", async () => {
    setSessionThinking.mockRejectedValue(new Error("x"));
    expect((await inheritEffort(session("b", high), session("a", max))).thinking).toEqual(high);
  });
});
