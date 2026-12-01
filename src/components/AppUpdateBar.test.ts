import { describe, expect, it } from "vitest";

import type { AppUpdate } from "../bridge";
import { groupUpdatesByTurn } from "./AppUpdateBar";

const NONE = { added: [], removed: [] };

function update(patch: Partial<AppUpdate>): AppUpdate {
  return {
    appId: "app-1",
    appName: "K",
    appDir: "/apps/app-1",
    version: "v",
    prev: "p",
    tsMs: 0,
    latest: false,
    state: "stale",
    permissions: NONE,
    ...patch,
  };
}

const PERM = {
  key: "network:x.com",
  kind: "network" as const,
  target: "x.com",
  reason: "",
  state: "on" as const,
  highRisk: false,
};

describe("groupUpdatesByTurn", () => {
  // 三轮：10s、20s、30s 开始。存版本发生在一轮结束时、下一轮的提问之前。
  const starts = [10_000, 20_000, 30_000];

  it("归到开始时刻不晚于它的最后一轮", () => {
    const got = groupUpdatesByTurn(
      [update({ version: "a", tsMs: 15_000, latest: true }), update({ appId: "app-2", version: "b", tsMs: 35_000, latest: true })],
      starts,
    );
    expect([...got.keys()]).toEqual([0, 2]);
    expect(got.get(0)?.[0]?.version).toBe("a");
  });

  it("只留最新的那条和动了权限的", () => {
    const got = groupUpdatesByTurn(
      [
        update({ version: "old", tsMs: 15_000 }),
        update({ version: "perm", tsMs: 25_000, permissions: { added: [PERM], removed: [] } }),
        update({ version: "new", tsMs: 35_000, latest: true, state: "live" }),
      ],
      starts,
    );
    expect(got.get(0)).toBeUndefined();
    expect(got.get(1)?.map((u) => u.version)).toEqual(["perm"]);
    expect(got.get(2)?.map((u) => u.version)).toEqual(["new"]);
  });

  it("提交时刻只到秒：比这一轮的提问早不到一秒也算这一轮的", () => {
    const got = groupUpdatesByTurn([update({ tsMs: 19_500, latest: true })], starts);
    expect([...got.keys()]).toEqual([1]);
  });

  it("不知道时刻的轮（老记录）跳过，早于所有轮的不显示", () => {
    expect(groupUpdatesByTurn([update({ tsMs: 5_000, latest: true })], starts).size).toBe(0);
    const got = groupUpdatesByTurn([update({ tsMs: 25_000, latest: true })], [10_000, undefined, undefined]);
    expect([...got.keys()]).toEqual([0]);
  });
});
