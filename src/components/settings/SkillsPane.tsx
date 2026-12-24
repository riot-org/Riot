import { useEffect, useState } from "react";

import {
  type ConfigStatus,
  type SkillInfo,
  renderUiError,
  revealInFinder,
  skillsList,
} from "../../bridge";
import { useT } from "../../i18n";
import { ExtItem, ExtSourceList } from "./ExtSourceList";
import { groupBySource, tierOf } from "./extSources";
import { Card, CardBlock, Group, Row } from "./layout";
import { RefreshButton } from "./shared";

/**
 * 技能清单（只读）。技能就是磁盘上的 SKILL.md，编辑器比表单好用 ——
 * 这页只负责"有哪些、哪个坏了、目录在哪"。
 */
export function SkillsPane({ status, activeRoot }: { status: ConfigStatus; activeRoot: string | null }) {
  const { t, tx } = useT();
  const [skills, setSkills] = useState<SkillInfo[] | null>(null);
  const [loadError, setLoadError] = useState("");
  const configDir = status.configPath.replace(/\/[^/]*$/, "");
  const globalDir = `${configDir}/skills`;

  const refresh = async (): Promise<boolean> => {
    setLoadError("");
    try {
      setSkills(await skillsList(activeRoot));
      return true;
    } catch (e) {
      // 读失败不能装成"还没有技能"：空状态会引导用户去建目录，而不是去修权限
      setSkills(null);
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
        desc={tx("settings.skills.howTo.short", { skillMd: <code>SKILL.md</code> })}
        help={tx("settings.skills.howTo.desc", {
          skillMd: <code>SKILL.md</code>,
          priority: <strong>{t("settings.skills.howTo.priority")}</strong>,
          slash: <code>/</code>,
        })}
      >
        <Card>
          <Row
            title={t("settings.skills.globalDir")}
            desc={<code>{t("settings.skills.dirPattern", { dir: globalDir })}</code>}
          >
            <button onClick={() => void revealInFinder(globalDir)}>{t("settings.ext.openDir")}</button>
          </Row>
          {activeRoot ? (
            <Row
              title={t("settings.skills.projectDir")}
              desc={<code>{t("settings.skills.dirPattern", { dir: `${activeRoot}/.riot/skills` })}</code>}
            >
              <button onClick={() => void revealInFinder(activeRoot)}>{t("settings.ext.openProject")}</button>
            </Row>
          ) : null}
        </Card>
      </Group>

      <Group
        title={t("settings.skills.found")}
        action={<RefreshButton onRefresh={refresh} />}
      >
        {loadError ? (
          <div className="empty-state">
            <p className="form-error" style={{ margin: 0 }}>
              {t("settings.ext.loadFailed", { error: loadError })}
            </p>
            <button onClick={() => void refresh()}>{t("common.retry")}</button>
          </div>
        ) : skills === null ? (
          <Card>
            <CardBlock>
              <p className="hint" style={{ margin: 0 }}>
                {t("settings.ext.loading")}
              </p>
            </CardBlock>
          </Card>
        ) : skills.length === 0 ? (
          <div className="empty-state">
            <p className="empty-title">{t("settings.skills.empty.title")}</p>
            <p className="hint">{t("settings.skills.empty.hint")}</p>
            <pre className="skill-example">{t("settings.skills.example")}</pre>
          </div>
        ) : (
          <ExtSourceList
            list="skills"
            groups={groupBySource(skills, (s) => tierOf(s.source, s.plugin))}
            itemKey={(s) => s.path || `builtin-${s.name}`}
            peekName={(s) => s.name}
            renderItem={(s) => (
              <ExtItem
                name={s.name}
                desc={s.description}
                warn={s.cut ? t("settings.skills.cut", { cut: s.cut }) : undefined}
                error={s.error ? renderUiError(s.error) : undefined}
              />
            )}
          />
        )}
      </Group>
    </>
  );
}
