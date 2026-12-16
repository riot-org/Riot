import { useEffect, useState } from "react";

import {
  type ConfigStatus,
  type SlashCommand,
  revealInFinder,
  slashCommands,
} from "../../bridge";
import { useT } from "../../i18n";
import { ExtItem, ExtSourceList } from "./ExtSourceList";
import { commandSource, groupBySource } from "./extSources";
import { Card, CardBlock, Group, Row } from "./layout";
import { RefreshButton } from "./shared";

export function CommandsPane({
  status,
  activeRoot,
  onOpenSkills,
}: {
  status: ConfigStatus;
  activeRoot: string | null;
  /** 跳到技能页。 */
  onOpenSkills: () => void;
}) {
  const { t, tx } = useT();
  const [commands, setCommands] = useState<SlashCommand[] | null>(null);
  const [loadError, setLoadError] = useState("");
  // 技能也能敲 /名字 调用，宿主的清单里带着它们（输入框的 / 菜单要用）。
  // 这页只列命令：技能在技能页已经有一份，这里再列一遍就成了两页重复，
  // 只在底下说一句有几个、去哪看。
  const own = commands?.filter((c) => c.source !== "skill") ?? null;
  const skillCount = commands ? commands.length - (own?.length ?? 0) : 0;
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
        ) : own === null ? (
          <Card>
            <CardBlock>
              <p className="hint" style={{ margin: 0 }}>
                {t("settings.ext.loading")}
              </p>
            </CardBlock>
          </Card>
        ) : own.length === 0 ? (
          <div className="empty-state">
            <p className="empty-title">{t("settings.commands.empty.title")}</p>
            <p className="hint">{tx("settings.commands.empty.hint", { ext: <code>.md</code> })}</p>
            <pre className="skill-example">{t("settings.commands.example")}</pre>
          </div>
        ) : (
          <ExtSourceList
            list="commands"
            groups={groupBySource(own, commandSource)}
            itemKey={(c) => c.name}
            peekName={(c) => `/${c.name}`}
            renderItem={(c) => (
              <ExtItem
                name={`/${c.name}`}
                tags={c.argumentHint ? <code className="hook-matcher">{c.argumentHint}</code> : undefined}
                desc={c.description}
              />
            )}
          />
        )}
        {skillCount > 0 ? (
          <p className="hint ext-list-note">
            {tx("settings.commands.skillsNote", {
              count: skillCount,
              slash: <code>/</code>,
              skills: (
                <button type="button" className="link-button" onClick={onOpenSkills}>
                  {t("settings.commands.skillsNote.link")}
                </button>
              ),
            })}
          </p>
        ) : null}
      </Group>
    </>
  );
}
