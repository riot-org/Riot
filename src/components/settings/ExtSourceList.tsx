import { useState, type ReactNode } from "react";

import { useT } from "../../i18n";
import { Chevron } from "../Chevron";
import { SmoothFold } from "../SmoothFold";
import type { ExtSourceGroup } from "./extSources";

/**
 * 命令 / 技能 / hooks 清单：按来源分组、可折叠，每项两行。
 *
 * 组头给组名和个数；收起时再把组里的名字摊成一行灰字，不展开也认得出
 * 里面有什么。每项两行：名字，下面一行截断的说明，点开看全文。
 */

/** 收起的组，按清单分开存。没存过 = 全部展开：头一次来要看到东西。 */
const collapsedKey = (list: string) => `riot.settings.${list}.collapsedGroups`;

function loadCollapsed(list: string): Set<string> {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(collapsedKey(list)) ?? "[]");
    return new Set(Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : []);
  } catch {
    return new Set();
  }
}

function saveCollapsed(list: string, collapsed: Set<string>) {
  try {
    localStorage.setItem(collapsedKey(list), JSON.stringify([...collapsed]));
  } catch {
    // 存不下只是下次又全展开，不影响使用。
  }
}

export function ExtSourceList<T>({
  list,
  groups,
  itemKey,
  peekName,
  renderItem,
}: {
  /** 存折叠状态用的清单名（`skills` / `commands` / `hooks`）。 */
  list: string;
  groups: ExtSourceGroup<T>[];
  itemKey: (item: T, index: number) => string;
  /** 组收起时摊在组头的名字。 */
  peekName: (item: T) => string;
  renderItem: (item: T) => ReactNode;
}) {
  const { t } = useT();
  const [collapsed, setCollapsed] = useState(() => loadCollapsed(list));

  const toggle = (key: string) => {
    const next = new Set(collapsed);
    if (next.has(key)) next.delete(key);
    else next.add(key);
    setCollapsed(next);
    saveCollapsed(list, next);
  };

  return (
    <div className="ext-groups">
      {groups.map((g) => {
        const isOpen = !collapsed.has(g.key);
        const title =
          g.tier === "plugin"
            ? g.plugin
              ? t("settings.ext.tier.pluginNamed", { plugin: g.plugin })
              : t("settings.ext.tier.plugin")
            : t(`settings.ext.tier.${g.tier}`);
        return (
          <div key={g.key} className={isOpen ? "ext-group open" : "ext-group"}>
            <button type="button" className="ext-group-head" aria-expanded={isOpen} onClick={() => toggle(g.key)}>
              <Chevron open={isOpen} />
              <span className="ext-group-title">{title}</span>
              <span className="ext-group-count">{g.items.length}</span>
              {isOpen ? null : <span className="ext-group-peek">{g.items.map(peekName).join(" · ")}</span>}
            </button>
            <SmoothFold open={isOpen}>
              <ul className="set-card ext-group-body">
                {g.items.map((item, i) => (
                  <li key={itemKey(item, i)}>{renderItem(item)}</li>
                ))}
              </ul>
            </SmoothFold>
          </div>
        );
      })}
    </div>
  );
}

/**
 * 清单里的一项：名字（带标签）一行，说明一行截断（悬停看全文）；
 * 点开说明换行摊开，`detail` 也在这时才出。没有可展开的内容就不是按钮。
 */
export function ExtItem({
  name,
  tags,
  desc,
  detail,
  warn,
  error,
  mono,
}: {
  name: ReactNode;
  tags?: ReactNode;
  desc?: string;
  /** 展开后才显示的补充说明。 */
  detail?: ReactNode;
  /** 能用但有毛病：不用展开就看得见。 */
  warn?: string | undefined;
  /** 有就是坏的一项：标红，原因直接摊开。 */
  error?: ReactNode;
  /** 描述用等宽字（hooks 的命令行）。 */
  mono?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const descCls = mono ? "ext-item-desc mono" : "ext-item-desc";

  const head = (
    <span className="ext-item-head">
      <span className="ext-item-name" title={typeof name === "string" ? name : undefined}>
        {name}
      </span>
      {tags}
    </span>
  );

  if (error) {
    return (
      <div className="ext-item bad">
        {head}
        <span className="form-error ext-item-body">{error}</span>
      </div>
    );
  }

  if (!desc && !detail) return <div className="ext-item">{head}</div>;
  return (
    <button
      type="button"
      className={open ? "ext-item ext-item-btn open" : "ext-item ext-item-btn"}
      aria-expanded={open}
      onClick={() => setOpen((v) => !v)}
    >
      {head}
      <span className="ext-item-body">
        {desc ? (
          <span className={descCls} title={open ? undefined : desc}>
            {desc}
          </span>
        ) : null}
        {warn ? <span className="ext-item-warn">{warn}</span> : null}
        {open && detail ? <span className="ext-item-detail">{detail}</span> : null}
      </span>
    </button>
  );
}
