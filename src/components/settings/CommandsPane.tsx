import { useEffect, useState } from "react";

import {
  type ConfigStatus,
  type SlashCommand,
  revealInFinder,
  slashCommands,
} from "../../bridge";
import { type MessageKey, useT } from "../../i18n";
import { Card, CardBlock, Group, Row } from "./layout";
import { RefreshButton } from "./shared";

/** 技能在命令页的层级前缀。和 Skills 页用同一套词。 */
const SKILL_TIER: Record<string, MessageKey> = {
  builtin: "settings.ext.tier.builtin",
  plugin: "settings.ext.tier.plugin",
  global: "settings.ext.tier.global",
  project: "settings.ext.tier.project",
};

/** 「内置技能」「项目技能」…；层级不认识就只写「技能」。 */
function skillSourceLabel(source: string | undefined, t: ReturnType<typeof useT>["t"]): string {
  const tier = SKILL_TIER[source ?? ""];
  return tier ? t("settings.commands.skillTier", { tier: t(tier) }) : t("settings.commands.skill");
}

export function CommandsPane({ status, activeRoot }: { status: ConfigStatus; activeRoot: string | null }) {
  const { t, tx } = useT();
  const [commands, setCommands] = useState<SlashCommand[] | null>(null);
  const [loadError, setLoadError] = useState("");
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());

  const toggle = (name: string) =>
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  const configDir = status.configPath.replace(/\/[^/]*$/, "");

  const refresh = async (): Promise<boolean> => {
    setLoadError("");
    try {
      setCommands(await slashCommands(activeRoot));
      return true;
    } catch (e) {
      setCommands(null);
      setLoadError(String(e));
      return false;
    }
  };
  useEffect(() => {
    void refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeRoot]);

  return (
    <>
      <Group
        title={t("settings.ext.howTo")}
        desc={tx("settings.commands.howTo.short", { slash: <code>/</code> })}
        help={tx("settings.commands.howTo.desc", {
          slash: <code>/</code>,
          args: <code>$ARGUMENTS</code>,
          positional: <code>$1 $2</code>,
          example: (
            <>
              <code>git/pr.md</code> → <code>/git:pr</code>
            </>
          ),
          priority: <strong>{t("settings.commands.howTo.priority")}</strong>,
        })}
      >
        <Card>
          <Row
            title={t("settings.commands.globalDir")}
            desc={<code>{t("settings.commands.dirPattern", { dir: `${configDir}/commands` })}</code>}
          >
            <button onClick={() => void revealInFinder(configDir)}>{t("settings.ext.openDir")}</button>
          </Row>
          {activeRoot ? (
            <Row
              title={t("settings.commands.projectDir")}
              desc={<code>{t("settings.commands.dirPattern", { dir: `${activeRoot}/.riot/commands` })}</code>}
            >
              <button onClick={() => void revealInFinder(activeRoot)}>{t("settings.ext.openProject")}</button>
            </Row>
          ) : null}
        </Card>
      </Group>

      <Group
        title={t("settings.commands.available")}
        action={<RefreshButton onRefresh={refresh} />}
      >
        {loadError ? (
          <div className="empty-state">
            <p className="form-error" style={{ margin: 0 }}>
              {t("settings.ext.loadFailed", { error: loadError })}
            </p>
            <button onClick={() => void refresh()}>{t("common.retry")}</button>
          </div>
        ) : commands === null ? (
          <Card>
            <CardBlock>
              <p className="hint" style={{ margin: 0 }}>
                {t("settings.ext.loading")}
              </p>
            </CardBlock>
          </Card>
        ) : commands.length === 0 ? (
          <div className="empty-state">
            <p className="empty-title">{t("settings.commands.empty.title")}</p>
            <p className="hint">{tx("settings.commands.empty.hint", { ext: <code>.md</code> })}</p>
            <pre className="skill-example">{t("settings.commands.example")}</pre>
          </div>
        ) : (
          <ul className="skill-list">
            {commands.map((c) => {
              const isOpen = expanded.has(c.name);
              const head = (
                <div className="skill-item-head">
                  <span className="skill-name">/{c.name}</span>
                  {c.argumentHint ? <code className="hook-matcher">{c.argumentHint}</code> : null}
                  {/* 技能带上自己的层级 —— 只写「技能」的话，同一个
                      extend-riot 在 Skills 页是「内置」、这里是「技能」，
                      同一个东西两套说法。 */}
                  <span className="skill-source">
                    {c.source === "builtin"
                      ? t("settings.ext.tier.builtin")
                      : c.source === "skill"
                        ? skillSourceLabel(c.skillSource, t)
                        : c.source === "plugin"
                          ? t("settings.ext.tier.pluginNamed", { plugin: c.plugin ?? "" })
                          : c.source === "project"
                            ? t("settings.ext.tier.project")
                            : t("settings.ext.tier.global")}
                  </span>
                </div>
              );
              return (
                <li key={c.name} className="skill-item">
                  {c.description ? (
                    <button
                      type="button"
                      className="skill-item-btn"
                      aria-expanded={isOpen}
                      onClick={() => toggle(c.name)}
                    >
                      {head}
                      <p className={isOpen ? "skill-desc" : "skill-desc clamped"}>
                        {c.description}
                      </p>
                    </button>
                  ) : (
                    head
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </Group>
    </>
  );
}
