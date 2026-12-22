import { StrictMode, act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { AgentEvent, HistorySnapshot } from "../bridge";

const wire = vi.hoisted(() => ({ emit: null as ((e: unknown) => void) | null }));

vi.mock("../bridge", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../bridge")>()),
  subscribeSession: (_id: string, onEvent: (e: unknown) => void) => {
    wire.emit = onEvent;
    return { ready: Promise.resolve(), unsubscribe: () => {} };
  },
  getHistory: async (): Promise<HistorySnapshot> => ({
    messages: [],
    archived: [],
    busy: true,
    compacting: false,
    pendingAsks: [],
    liveText: "",
    liveThinking: "",
    tasks: [],
  }),
  queueList: async () => [],
}));

import { type SessionState, forgetSession, useSession } from "./useSession";

const delta = (kind: "text" | "thinking", text: string): AgentEvent => ({
  type: "delta",
  kind,
  message_id: "m1",
  text,
});
const toolStart = (id: string): AgentEvent => ({
  type: "delta",
  kind: "tool_start",
  tool_use_id: id,
  name: "Bash",
});

/** 一次模型请求：想一下、说一句、调两个工具，最后给完整消息。 */
const request: AgentEvent[] = [
  { type: "request_start", turn: 0 } as AgentEvent,
  delta("thinking", "hmm"),
  delta("text", "Running ls"),
  toolStart("t1"),
  toolStart("t2"),
  {
    type: "message",
    role: "assistant",
    id: "a1",
    content: [
      { type: "thinking", text: "hmm" },
      { type: "text", text: "Running ls" },
      { type: "tool_use", id: "t1", name: "Bash", input: { command: "ls" } },
      { type: "tool_use", id: "t2", name: "Bash", input: { command: "pwd" } },
    ],
  },
];

describe("useSession 工具卡前就地落定的话不重复", () => {
  let seen: SessionState | null = null;
  let unmount = () => {};

  beforeEach(async () => {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const Probe = () => {
      seen = useSession("s1");
      return null;
    };
    const root = createRoot(document.createElement("div"));
    await act(async () => {
      root.render(createElement(StrictMode, null, createElement(Probe)));
    });
    unmount = () => act(() => root.unmount());
  });
  afterEach(() => {
    unmount();
    forgetSession("s1");
  });

  const kinds = () => seen?.items.map((it) => it.kind);
  const want = ["thinking", "assistant", "tool", "tool"];

  // 模型一次吐完、或主线程忙时，几条事件会挤在同一次渲染之前。
  it("事件挤在一次渲染里到达", async () => {
    await act(async () => {
      for (const e of request) wire.emit?.(e);
    });
    expect(kinds()).toEqual(want);
    expect(seen?.streaming).toBe("");
  });

  it("每条事件之间都渲染过", async () => {
    for (const e of request) {
      await act(async () => wire.emit?.(e));
    }
    expect(kinds()).toEqual(want);
  });

  it("下一次请求说同样的话照常显示", async () => {
    await act(async () => {
      for (const e of request) wire.emit?.(e);
      wire.emit?.({ type: "request_start", turn: 1 } as AgentEvent);
      wire.emit?.({
        type: "message",
        role: "assistant",
        id: "a2",
        content: [{ type: "text", text: "Running ls" }],
      });
    });
    expect(kinds()).toEqual([...want, "assistant"]);
  });
});
