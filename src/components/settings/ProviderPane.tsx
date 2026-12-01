import { useState } from "react";

import {
  type AppConfig,
  type ConfigStatus,
  type ProviderConfig,
  setConfig,
} from "../../bridge";
import { useT } from "../../i18n";
import { FieldSelect } from "../FieldSelect";
import { Card, CardBlock, Group, Row } from "./layout";
import { ProviderEditor } from "./ProviderEditor";
import { type AskConfirm, FormError } from "./shared";

export function ProviderPane({
  status,
  onStatus,
  askConfirm,
  onSaved,
}: {
  status: ConfigStatus;
  onStatus: (s: ConfigStatus) => void;
  askConfirm: AskConfirm;
  onSaved: () => void;
}) {
  const { t } = useT();
  const cfg = status.config;
  const [selId, setSelId] = useState(cfg.activeProvider);
  /** 刚新建的服务方：编辑器聚焦到名称，省得用户自己找第一个待填字段。 */
  const [justAdded, setJustAdded] = useState("");
  const [error, setError] = useState("");

  const sel = cfg.providers.find((p) => p.id === selId) ?? cfg.providers[0];

  const commit = async (next: AppConfig) => {
    setError("");
    try {
      onStatus(await setConfig(next));
      onSaved();
      return true;
    } catch (e) {
      setError(String(e));
      return false;
    }
  };

  // 把成功与否交回给调用方 —— 失焦提交失败时，编辑器要用它决定是否回滚草稿。
  const patchSel = (patch: Partial<ProviderConfig>) => {
    if (!sel) return Promise.resolve(false);
    return commit({
      ...cfg,
      providers: cfg.providers.map((p) => (p.id === sel.id ? { ...p, ...patch } : p)),
    });
  };

  const addProvider = () => {
    const n = cfg.providers.length + 1;
    const id = `custom-${Date.now().toString(36)}`;
    const p: ProviderConfig = {
      id,
      name: t("settings.provider.newName", { n }),
      protocol: "openai",
      baseUrl: "",
      apiKeyEnv: `RIOT_KEY_${n}`,
      models: [],
      fallbackModel: null,
      sampling: {},
    };
    // 第一家服务方直接设为当前。active 留空的话（validate 放行），主界面
    // 显示会拿 providers[0] 兜底，key 状态却按空 id 查 —— 两边说的不是
    // 同一家，表现为「key 已保存，横幅还说没配」。
    void commit({
      ...cfg,
      providers: [...cfg.providers, p],
      ...(cfg.activeProvider ? {} : { activeProvider: id }),
    }).then((ok) => {
      if (ok) {
        setSelId(id);
        setJustAdded(id);
      }
    });
  };

  const removeProvider = () => {
    if (!sel) return;
    const target = sel;
    const last = cfg.providers.length === 1;
    askConfirm({
      title: t("settings.provider.remove.title", { name: target.name }),
      body: last
        ? t("settings.provider.remove.last")
        : target.id === cfg.activeProvider
          ? t("settings.provider.remove.active")
          : t("settings.provider.remove.other"),
      confirmLabel: t("common.delete"),
      action: () => {
        const rest = cfg.providers.filter((p) => p.id !== target.id);
        const next: AppConfig = { ...cfg, providers: rest };
        // 删的是激活中的：切到剩余第一个。一个都不剩就置空 ——
        // 空 active 是宿主认可的合法状态（见 AppConfig::validate），
        // 留着指向已删对象的 id 才会被拒绝保存。
        if (cfg.activeProvider === target.id) {
          const first = rest[0];
          next.activeProvider = first?.id ?? "";
          next.activeModel = first?.models[0]?.id ?? "";
        }
        void commit(next).then((ok) => {
          if (ok) setSelId(next.activeProvider);
        });
      },
    });
  };

  // 一个服务方都没有。不预置出厂数据的代价就是这个空状态必须做好 ——
  // 少了它这里是一片空白，用户看不出是"还没配"还是"设置页坏了"。
  if (!sel) {
    return (
      <Group title={t("settings.tab.provider.title")}>
        <div className="empty-state">
          <p className="empty-title">{t("settings.provider.empty.title")}</p>
          <p className="hint">{t("settings.provider.empty.hint")}</p>
          <button className="primary" onClick={addProvider}>
            {t("settings.provider.add")}
          </button>
        </div>
      </Group>
    );
  }

  return (
    <>
      {/* 全局设置放在最上面，而且不在任何一个服务方的编辑器里面 ——
          放在下面的话它看着就像"当前这家的设置"，而它管的是所有模型。 */}
      <Group title={t("settings.provider.roles")}>
        <Card>
          <VisionFallback cfg={cfg} onCommit={commit} />
          <SubagentModel cfg={cfg} onCommit={commit} />
        </Card>
      </Group>

      <Group title={t("settings.tab.provider.title")} desc={t("settings.provider.list.desc")}>
        <div className="prov-tabs">
          {cfg.providers.map((p) => (
            <button
              key={p.id}
              className={p.id === sel.id ? "prov-tab active" : "prov-tab"}
              onClick={() => {
                setSelId(p.id);
                setJustAdded("");
              }}
            >
              {p.name}
            </button>
          ))}
          <button className="prov-tab add" onClick={addProvider} title={t("settings.provider.add")}>
            +
          </button>
        </div>
      </Group>

      <ProviderEditor
        key={sel.id}
        provider={sel}
        cfg={cfg}
        keySource={status.keyStatus[sel.id] ?? null}
        autoFocusName={sel.id === justAdded}
        onPatch={patchSel}
        onCommit={commit}
        onStatus={onStatus}
        onRemove={removeProvider}
        askConfirm={askConfirm}
        onError={setError}
      />

      {error ? <FormError text={error} /> : null}
    </>
  );
}

/**
 * 视觉兼容:给收不了图片的模型配一个"眼睛"。
 *
 * 放在服务方这一页而不是联网页:它和「支持图片」那个开关是一对，两者分开
 * 摆的话，用户勾了开关却不知道还有个兜底可以配。
 *
 * `[约束]` 常驻显示，不跟当前激活模型联动。早先当前模型能看图时把选择器
 * 藏起来，结果"全局配置随着切换模型时隐时现"更像 bug —— 生效与否由内核
 * 判（`vision_target`），界面只负责说明"只对没勾「看图」的模型生效"。
 */
function VisionFallback({
  cfg,
  onCommit,
}: {
  cfg: AppConfig;
  onCommit: (next: AppConfig) => Promise<boolean>;
}) {
  const { t, tx } = useT();
  // 候选只列**勾了「看图」的模型** —— 让用户从纯文本模型里挑一个当"眼睛"，
  // 选完之后每次截图都是一个 400，而报错会在另一个地方冒出来。
  const options = cfg.providers.flatMap((p) =>
    p.models
      .filter((m) => m.vision)
      .map((m) => ({
        value: `${p.id}/${m.id}`,
        label: `${p.name} · ${m.name?.trim() || m.id}`,
      })),
  );
  const known = options.some((o) => o.value === cfg.visionModel);

  return (
    <>
      <Row
        title={t("settings.provider.vision")}
        desc={t("settings.provider.vision.short")}
        help={t("settings.provider.vision.desc")}
      >
        <FieldSelect
          value={known ? cfg.visionModel : ""}
          onChange={(v) => void onCommit({ ...cfg, visionModel: v })}
          disabled={options.length === 0}
          options={[{ value: "", label: t("settings.provider.vision.none") }, ...options]}
        />
      </Row>
      {options.length === 0 ? (
        <CardBlock>
          <p className="hint" style={{ margin: 0 }}>
            {t("settings.provider.vision.noCandidates")}
          </p>
        </CardBlock>
      ) : null}
      {cfg.visionModel && !known ? (
        <CardBlock>
          <p className="key-state warn" style={{ margin: 0 }}>
            {tx("settings.provider.vision.gone", { model: <code>{cfg.visionModel}</code> })}
          </p>
        </CardBlock>
      ) : null}
    </>
  );
}

/**
 * 子 agent 的便宜档。
 *
 * 和视觉兼容摆在一起:两者都是"主模型之外再指一个模型"，形状一样
 * （`providerId/model`），失效方式也一样（指向的模型被删掉）。
 */
function SubagentModel({
  cfg,
  onCommit,
}: {
  cfg: AppConfig;
  onCommit: (next: AppConfig) => Promise<boolean>;
}) {
  const { t, tx } = useT();
  // 这里不筛模型：任何模型都能读文件、写报告。视觉兼容要筛是因为
  // 挑错了每次截图都是个 400，而这里挑错了只是慢一点或笨一点。
  // 也不把对话正在用的主模型从候选里剔掉。「跟主模型」和「钉死在 X 上」
  // 是两回事 —— 前者随输入框上的切换走，后者不动；而且早先剔掉的写法在
  // 用户把主模型切成已选的那个 X 时，下拉会显示成一片空白。
  const options = cfg.providers.flatMap((p) =>
    p.models.map((m) => ({
      value: `${p.id}/${m.id}`,
      label: `${p.name} · ${m.name?.trim() || m.id}`,
    })),
  );
  const known = options.some((o) => o.value === cfg.subagentModel);

  return (
    <>
      <Row
        title={t("settings.provider.subagent")}
        desc={t("settings.provider.subagent.short")}
        help={t("settings.provider.subagent.desc")}
      >
        <FieldSelect
          value={known ? cfg.subagentModel : ""}
          onChange={(v) => void onCommit({ ...cfg, subagentModel: v })}
          disabled={options.length === 0}
          options={[{ value: "", label: t("settings.provider.subagent.main") }, ...options]}
        />
      </Row>
      {cfg.subagentModel && !known ? (
        <CardBlock>
          <p className="key-state warn" style={{ margin: 0 }}>
            {tx("settings.provider.subagent.gone", { model: <code>{cfg.subagentModel}</code> })}
          </p>
        </CardBlock>
      ) : null}
    </>
  );
}
