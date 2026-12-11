import { useEffect, useRef, useState } from "react";

import {
  type CliStatus,
  type SandboxStatus,
  type ToolCheck,
  cliInstall,
  cliStatus,
  sandboxStatus,
  toolchainCheck,
} from "../../bridge";
import { type MessageKey } from "../../i18n";
import { FieldSelect } from "../FieldSelect";
import { LOCALE_NAMES, LOCALES, isLocale, setLocaleChoice, useLocaleChoice, useT } from "../../i18n";
import { isTheme, setThemeChoice, useThemeChoice } from "../../theme";
import { Card, Group, Row } from "./layout";

/** 下拉里"跟随系统"那一项的值。语言代码和主题名里都不会出现，不会撞。 */
const SYSTEM = "system";

export function GeneralPane({
  activeRoot,
  onOpenOnboarding,
}: {
  activeRoot: string | null;
  onOpenOnboarding: () => void;
}) {
  const { t } = useT();
  const choice = useLocaleChoice();
  const theme = useThemeChoice();

  const options = [
    { value: SYSTEM, label: t("settings.general.language.system") },
    ...LOCALES.map((l) => ({ value: l, label: LOCALE_NAMES[l] })),
  ];

  const themeOptions = [
    { value: SYSTEM, label: t("settings.general.theme.system") },
    { value: "light", label: t("settings.general.theme.light") },
    { value: "dark", label: t("settings.general.theme.dark") },
  ];

  return (
    <>
      {/* 第一组不给标题：页面标题已经叫「通用」，再写一遍是重复。 */}
      <Group>
      <Card>
        <Row title={t("settings.general.language")} desc={t("settings.general.language.desc")}>
          <FieldSelect
            value={choice ?? SYSTEM}
            options={options}
            onChange={(v) => setLocaleChoice(isLocale(v) ? v : null)}
          />
        </Row>
        <Row title={t("settings.general.theme")} desc={t("settings.general.theme.desc")}>
          <FieldSelect
            value={theme ?? SYSTEM}
            options={themeOptions}
            onChange={(v) => setThemeChoice(isTheme(v) ? v : null)}
          />
        </Row>
        <Row
          title={t("settings.general.onboarding")}
          desc={t("settings.general.onboarding.short")}
          help={t("settings.general.onboarding.desc")}
        >
          <button onClick={onOpenOnboarding}>{t("settings.general.onboarding.open")}</button>
        </Row>
      </Card>
      </Group>
      <EnvironmentGroup activeRoot={activeRoot} />
    </>
  );
}

/** 各能力依赖的外部程序：缺了不会报错，只是悄悄不可用，所以在这里一次列清。 */
const TOOL_USE: Record<string, MessageKey> = {
  git: "settings.env.tool.git",
  gh: "settings.env.tool.gh",
  node: "settings.env.tool.node",
  "rust-analyzer": "settings.env.tool.lsp",
  "typescript-language-server": "settings.env.tool.lsp",
  pyright: "settings.env.tool.lsp",
};

/**
 * 上一次的检查结果，窗口活着就留着。
 *
 * `[取舍]` 设置页切一次分区这个组件就重挂一次，而整套检查要起七八个
 * 子进程、等上几秒。不留底的话每次点进「通用」都是先一屏「读取中…」、
 * 几秒后卡片再撑高一大截。留一份底，再进来直接摆上次的结果，后台照样
 * 重查一遍，查完哪行变了换哪行。工具那份按项目分开存 —— rust-analyzer
 * 能不能用取决于项目的工具链。
 */
const lastTools = new Map<string, ToolCheck[]>();
let lastSbx: SandboxStatus | null = null;
let lastCli: CliStatus | null = null;

function EnvironmentGroup({ activeRoot }: { activeRoot: string | null }) {
  const { t } = useT();
  const [tools, setTools] = useState<ToolCheck[] | null>(
    () => lastTools.get(activeRoot ?? "") ?? null,
  );
  const [sbx, setSbx] = useState<SandboxStatus | null>(lastSbx);
  const [cli, setCli] = useState<CliStatus | null>(lastCli);
  const [cliError, setCliError] = useState("");
  // 挂上就查，所以起手就是 true —— 不然第一帧会把「还没查」画成「没装」。
  const [busy, setBusy] = useState(true);
  // 只认最后一次发起的检查：切项目、连点刷新时，晚到的旧结果不能盖掉新的。
  const seq = useRef(0);

  const refresh = () => {
    const mine = ++seq.current;
    const live = () => seq.current === mine;
    setBusy(true);
    // 三项各回各的：沙箱和命令行工具是瞬间的事，不该陪着语言服务器的
    // 试跑一起等。
    const jobs = [
      toolchainCheck(activeRoot).then(
        (v) => {
          lastTools.set(activeRoot ?? "", v);
          if (live()) setTools(v);
        },
        () => {
          if (live()) setTools((prev) => prev ?? []);
        },
      ),
      sandboxStatus().then(
        (v) => {
          lastSbx = v;
          if (live()) setSbx(v);
        },
        () => {},
      ),
      cliStatus().then(
        (v) => {
          lastCli = v;
          if (live()) setCli(v);
        },
        () => {},
      ),
    ];
    void Promise.all(jobs).then(() => {
      if (live()) setBusy(false);
    });
  };
  useEffect(refresh, [activeRoot]);

  // 还没有结果、且正在查：画成「待定」，不是「没装」。
  const sbxPending = sbx === null && busy;

  return (
    <Group
      title={t("settings.env.check.title")}
      desc={t("settings.env.check.short")}
      help={t("settings.env.check.desc")}
      action={
        <button className="btn-compact btn-refresh" disabled={busy} onClick={refresh}>
          {busy ? (
            <>
              <span className="btn-spinner" aria-hidden />
              {t("settings.env.check.running")}
            </>
          ) : (
            t("common.refresh")
          )}
        </button>
      }
    >
      <Card>
        <Row
          title={
            <StatusTitle
              ok={sbxPending ? null : !!sbx?.ready}
              name={t("settings.env.check.sandbox")}
            />
          }
          desc={
            sbxPending
              ? t("settings.ext.loading")
              : sbx?.ready
                ? t("settings.env.check.sandbox.ready")
                : t("settings.env.check.sandbox.notReady")
          }
        />
        {cli?.available ? (
          <Row
            title={<StatusTitle ok={cli.installed && cli.onPath} name={t("settings.env.cli")} />}
            desc={
              <>
                {cli.installed
                  ? cli.onPath
                    ? t("settings.env.cli.ready", { path: cli.path })
                    : t("settings.env.cli.notOnPath", { path: cli.path })
                  : t("settings.env.cli.missing")}
                {cli.installed && !cli.onPath && cli.hint ? (
                  <>
                    <br />
                    <code className="env-fix">{cli.hint}</code>
                  </>
                ) : null}
                {cliError ? <span className="form-error"> {cliError}</span> : null}
              </>
            }
          >
            {!cli.installed ? (
              <button
                onClick={() => {
                  setCliError("");
                  void cliInstall()
                    .then((v) => {
                      lastCli = v;
                      setCli(v);
                    })
                    .catch((e: unknown) => setCliError(String(e)));
                }}
              >
                {t("settings.env.cli.install")}
              </button>
            ) : null}
          </Row>
        ) : null}
        {tools === null ? (
          // 头一回还没结果：要查哪几项是定死的，先把行占好（名字 + 用途），
          // 结果回来只补状态和版本，卡片高度不跳。
          Object.entries(TOOL_USE).map(([id, use]) => (
            <Row key={id} title={<StatusTitle ok={null} name={id} />} desc={t(use)} />
          ))
        ) : (
          tools.map((c) => {
            const use = TOOL_USE[c.id];
            return (
              <Row
                key={c.id}
                title={<StatusTitle ok={c.ok} name={c.id} />}
                desc={
                  <>
                    {use ? `${t(use)} · ` : null}
                    {c.detail}
                  </>
                }
              >
                {!c.ok && c.fix ? <code className="env-fix">{c.fix}</code> : null}
              </Row>
            );
          })
        )}
      </Card>
    </Group>
  );
}

/** `ok` 为 `null` 是还在查：给个灰点，别让人以为没装。 */
function StatusTitle({ ok, name }: { ok: boolean | null; name: string }) {
  const state = ok === null ? "pending" : ok ? "ok" : "bad";
  return (
    <span className={`env-status ${state}`}>
      <span aria-hidden>{ok === null ? "·" : ok ? "✓" : "✗"}</span> {name}
    </span>
  );
}
