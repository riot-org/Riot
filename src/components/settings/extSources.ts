/**
 * 命令、技能、hooks 三个清单按来源分组。
 *
 * 组的顺序固定：内置 → 全局 → 项目 → 各插件（按插件 id 排）。每个插件
 * 单独一组 —— 插件的东西是一整套装进来的，混进「全局」就分不清哪些是
 * 自己写的；全塞进一个「插件」组又得在每行再标一遍是哪个插件。
 */

export type ExtTier = "builtin" | "global" | "project" | "plugin";

export interface ExtSource {
  tier: ExtTier;
  /** `tier === "plugin"` 时是插件 id；插件没报 id 时为空串。 */
  plugin?: string;
}

export interface ExtSourceGroup<T> extends ExtSource {
  /** 折叠状态存盘用的键。 */
  key: string;
  items: T[];
}

const TIER_ORDER: Record<ExtTier, number> = { builtin: 0, global: 1, project: 2, plugin: 3 };

export function sourceKey(s: ExtSource): string {
  return s.tier === "plugin" ? `plugin:${s.plugin ?? ""}` : s.tier;
}

/** 按来源分组，组内保持原顺序（宿主已经排好了）。没有成员的组不出。 */
export function groupBySource<T>(items: T[], sourceOf: (item: T) => ExtSource): ExtSourceGroup<T>[] {
  const groups = new Map<string, ExtSourceGroup<T>>();
  for (const item of items) {
    const s = sourceOf(item);
    const key = sourceKey(s);
    let g = groups.get(key);
    if (!g) {
      g = s.tier === "plugin" ? { key, tier: s.tier, plugin: s.plugin ?? "", items: [] } : { key, tier: s.tier, items: [] };
      groups.set(key, g);
    }
    g.items.push(item);
  }
  return [...groups.values()].sort(
    (a, b) => TIER_ORDER[a.tier] - TIER_ORDER[b.tier] || (a.plugin ?? "").localeCompare(b.plugin ?? ""),
  );
}

/** 宿主给的来源字符串 → 层级。不认识的按「全局」算，和原来的标签一致。 */
export function tierOf(source: string | undefined, plugin?: string): ExtSource {
  switch (source) {
    case "builtin":
    case "project":
      return { tier: source };
    case "plugin":
      return { tier: "plugin", plugin: plugin ?? "" };
    default:
      return { tier: "global" };
  }
}

/** 斜杠命令的来源。技能按技能自己的层级归组（`skillSource`），不另开「技能」组。 */
export function commandSource(c: { source: string; skillSource?: string; plugin?: string }): ExtSource {
  if (c.source === "skill") return tierOf(c.skillSource ?? (c.plugin ? "plugin" : undefined), c.plugin);
  return tierOf(c.source, c.plugin);
}
