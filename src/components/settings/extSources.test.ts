import { describe, expect, it } from "vitest";

import { commandSource, groupBySource, tierOf } from "./extSources";

const shape = <T extends { name: string }>(groups: ReturnType<typeof groupBySource<T>>) =>
  groups.map((g) => [g.key, g.items.map((i) => i.name)]);

describe("groupBySource", () => {
  it("内置 → 全局 → 项目 → 插件（按 id），组内保持原顺序", () => {
    const items = [
      { name: "doc:pdf", source: "plugin", plugin: "riot-plugin-doc" },
      { name: "b", source: "project" },
      { name: "a-share", source: "global" },
      { name: "x:y", source: "plugin", plugin: "alpha" },
      { name: "extend-riot", source: "builtin" },
      { name: "video", source: "global" },
      { name: "doc:docx", source: "plugin", plugin: "riot-plugin-doc" },
    ];
    expect(shape(groupBySource(items, (i) => tierOf(i.source, i.plugin)))).toEqual([
      ["builtin", ["extend-riot"]],
      ["global", ["a-share", "video"]],
      ["project", ["b"]],
      ["plugin:alpha", ["x:y"]],
      ["plugin:riot-plugin-doc", ["doc:pdf", "doc:docx"]],
    ]);
  });

  it("不认识的来源归全局", () => {
    expect(tierOf("whatever")).toEqual({ tier: "global" });
    expect(tierOf(undefined)).toEqual({ tier: "global" });
  });
});

describe("commandSource", () => {
  it("技能按自己的层级归组", () => {
    expect(commandSource({ source: "skill", skillSource: "builtin" })).toEqual({ tier: "builtin" });
    expect(commandSource({ source: "skill", skillSource: "project" })).toEqual({ tier: "project" });
    expect(commandSource({ source: "skill", skillSource: "plugin", plugin: "p" })).toEqual({
      tier: "plugin",
      plugin: "p",
    });
  });

  it("老宿主没给 skillSource：有插件归插件，否则归全局", () => {
    expect(commandSource({ source: "skill", plugin: "p" })).toEqual({ tier: "plugin", plugin: "p" });
    expect(commandSource({ source: "skill" })).toEqual({ tier: "global" });
  });

  it("命令文件按 source 归组", () => {
    expect(commandSource({ source: "builtin" })).toEqual({ tier: "builtin" });
    expect(commandSource({ source: "plugin", plugin: "p" })).toEqual({ tier: "plugin", plugin: "p" });
    expect(commandSource({ source: "global" })).toEqual({ tier: "global" });
  });
});
