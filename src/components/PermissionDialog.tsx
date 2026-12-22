import { useState } from "react";

import {
  envGroupSet,
  envVarSet,
  openInBrowser,
  type PermissionAsk,
  type PermissionMode,
  type PermissionResponse,
  renderUiText,
} from "../bridge";
import { useImeGuard } from "../hooks/useImeGuard";
import { t as translate, useT } from "../i18n";
import { basename } from "../pathDisplay";
import { CardGlyph, CardIcon, CodeWell, TickText } from "./Card";
import { Chevron } from "./Chevron";
import { EyeIcon } from "./icons";
import { Markdown } from "./Markdown";
import { MODE_LABEL_KEY } from "./pickers";

/**
 * 权限确认（Bash、写文件、删文件、联网……）。长在对话流末尾，不弹窗。
 *
 * 照 Claude Code：权限请求是对话里的一步，不是盖住界面的系统对话框。
 * 回合停在等用户决定时（见内核 riot_protocol::suspend）会话是空闲的，
 * 卡片能挂很久、重启后还在 —— 一层遮罩挡住的正是"模型为什么要跑这条
 * 命令"的上下文。
 *
 * `[约束]` 必须显示**将要执行的原文** —— 完整命令、完整路径、完整 diff。
 * 显示摘要等于让用户盲签：他点"允许"时以为批准的是摘要里那件事。
 *
 * 不抢焦点：焦点多半在输入框，回车属于输入框，一个习惯性的回车不该
 * 批准任何东西。焦点在卡片里时 Esc 等于拒绝（键盘用户的捷径）。
 */
export function PermissionCard({
  ask,
  onAnswer,
}: {
  ask: PermissionAsk;
  onAnswer: (r: PermissionResponse) => void;
}) {
  const { t } = useT();
  // 答过一次就锁死所有按钮 —— IPC 慢时连点会重复提交同一个决定。
  const [answered, setAnswered] = useState(false);

  const answer = (r: PermissionResponse) => {
    if (answered) return;
    setAnswered(true);
    onAnswer(r);
  };

  // 内核给出了"可以记住"的规则建议时才显示"总是允许"。没有建议
  // 却显示这个按钮，等于许诺一个不会兑现的行为。
  const rememberable = ask.suggestions.filter((s) => s.type === "add_rule");
  const rules = rememberable
    .map((s) => `${s.tool}${s.pattern ? `(${s.pattern})` : ""}`)
    .join(t("transcript.listSep"));
  // 规则不进按钮：规则长度没有上限，放进按钮会把按钮撑宽、把「允许
  // 一次」挤到下一行。规则就是上面预览里那条命令/路径时干脆不显示；
  // 比这一次更宽（整个工具放行，或带通配符）时在按钮行上方单独一行
  // 写出来、可折行 —— 那是用户点之前必须看见的。完整规则也在 title 里。
  const broad = rememberable.some((s) => !s.pattern || s.pattern.includes("*"));

  const { title, detail, warn } = headline(ask);
  const danger = ask.preview.kind === "file_delete";

  return (
    <div
      className="cc cc-ask"
      role="region"
      aria-label={t("transcript.permission.title")}
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          answer({ decision: "deny" });
        }
      }}
    >
      <div className="cc-title">
        <CardIcon name={danger ? "trash" : "shield"} tone={danger ? "danger" : "warn"} />
        <TickText text={title} />
      </div>
      <div className="cc-meta">
        {[
          ask.agent_label ? t("transcript.permission.task", { label: ask.agent_label }) : "",
          ask.tool_name,
          ...where(ask.preview),
        ]
          .filter(Boolean)
          .join(" · ")}
      </div>

      <div className="cc-body">
        {detail ? (
          <p className={warn ? "cc-text cc-warn" : "cc-text"}>
            <TickText text={detail} />
          </p>
        ) : null}
        <Preview preview={ask.preview} />
        {rememberable.length > 0 && broad ? (
          <p className="cc-hint">
            {t("transcript.permission.alwaysRuleNote")} <code>{rules}</code>
          </p>
        ) : null}
      </div>

      <div className={rememberable.length > 0 ? "cc-acts stack three" : "cc-acts stack"}>
        <button type="button" className="cc-btn quiet" disabled={answered} onClick={() => answer({ decision: "deny" })}>
          {t("transcript.permission.deny")}
        </button>
        {/* 「以后都允许」写的是永久规则：描边的弱按钮，和实心的主操作
            「允许一次」分得开 —— 相邻且等重时误点一下就是持久放权。 */}
        <span className="cc-spacer" />
        {rememberable.length > 0 ? (
          <button
            type="button"
            className="cc-btn"
            title={t("transcript.permission.alwaysTitle", { rules })}
            disabled={answered}
            onClick={() => answer({ decision: "allow", remember: rememberable })}
          >
            {t("transcript.permission.always")}
          </button>
        ) : null}
        <button
          type="button"
          className={danger ? "cc-btn primary danger" : "cc-btn primary"}
          disabled={answered}
          onClick={() => answer({ decision: "allow" })}
        >
          {t("transcript.permission.once")}
        </button>
      </div>
    </div>
  );
}

/** 只说「要用某个工具」、没有别的信息的标题。换成更具体的说法不丢东西。 */
const GENERIC_ASKS = new Set(["tools.ask.useTool", "tools.ask.thisCall", "tools.ask.confirm"]);

const squash = (x: string) => x.replace(/\s+/g, " ").trim();

/**
 * 卡片标题，和标题下面要补充的话。
 *
 * 原文已经在代码框里，标题只问要不要做，不再把整条命令抄一遍。
 *
 * `[约束]` 内核给的 summary 里凡是代码框没有的信息都必须显示：在沙箱
 * 外面跑、复合命令里要确认的是哪一段、为什么判断不了、会用到哪个机密值。
 * 只有确认它和命令本身一字不差，或者属于 GENERIC_ASKS，才能省掉。
 */
function headline(ask: PermissionAsk): { title: string; detail?: string; warn?: boolean } {
  const { key, args } = ask.summary;
  const p = ask.preview;
  if (p.kind === "command") {
    const title = translate("transcript.permission.runTitle");
    if (GENERIC_ASKS.has(key)) return { title };
    if (key === "tools.ask.sandboxEscape") {
      return {
        title: translate("transcript.permission.escapeTitle"),
        detail: translate("transcript.permission.escapeNote"),
        warn: true,
      };
    }
    if (key === "tools.ask.runCommand") {
      const part = args?.command ?? "";
      if (squash(part) === squash(p.command)) return { title };
      return { title, detail: translate("transcript.permission.runPart", { command: part }) };
    }
    // 「判断不了」类的说明末尾带着那一段命令。就是整条命令时去掉它。
    if (args?.detail && squash(args.detail) === squash(p.command)) {
      const why = renderUiText({ key, args: { ...args, detail: "" } }).replace(/[`\s]+$/, "");
      return { title, detail: why };
    }
    // 片段太长时内核只给开头 80 字、末尾加省略号。那是一大段代码，下面的
    // 框里有完整的；只留「为什么」。没截断的短片段留着：它指出是哪一处。
    const cut = args?.detail?.endsWith("…") ? squash(args.detail.slice(0, -1)) : "";
    if (cut && squash(p.command).includes(cut)) {
      const why = renderUiText({ key, args: { ...args, detail: "" } }).replace(/[`\s]+$/, "");
      return { title, detail: why };
    }
    return { title, detail: renderUiText(ask.summary).replace(/\n{2,}/g, "\n") };
  }
  if (GENERIC_ASKS.has(key)) {
    if (p.kind === "file_write") return { title: translate("transcript.permission.writeTitle", { name: basename(p.path) }) };
    if (p.kind === "file_edit") return { title: translate("transcript.permission.editTitle", { name: basename(p.path) }) };
    if (p.kind === "file_delete") return { title: translate("transcript.permission.deleteTitle", { name: basename(p.path) }) };
  }
  // 「问句 + 解释」的长标题：问句留作标题，解释放到下面用正文字号。
  const text = renderUiText(ask.summary);
  const m = /^([^\n]+?(?:\uff1f|\?(?=\s)|(?=\n)))\s*([\s\S]+)$/.exec(text);
  return m?.[1] && m[2] ? { title: m[1], detail: m[2] } : { title: text };
}

/** 在哪儿、动哪个文件。`[约束]` 路径写全，不截断。 */
function where(p: PermissionAsk["preview"]): string[] {
  switch (p.kind) {
    case "command":
      return [translate("transcript.preview.runIn", { cwd: p.cwd })];
    case "file_write":
      return [translate("transcript.preview.writeSize", { lines: p.lines, bytes: p.bytes }), p.path];
    case "file_delete":
      return [p.lines > 0 ? translate("common.lines", { count: p.lines }) : "", p.path];
    case "file_edit":
      return [p.path];
    default:
      return [];
  }
}

/**
 * 与 `ask.rs` 的 `OTHER_PREFIX` 对齐。用户点「其他」自己填写时，这段话
 * 编进 `choice` 数组；工具侧剥掉前缀再送给模型。改一边必须改另一边。
 */
const OTHER_PREFIX = "__other:";

/**
 * 模型主动提问（AskUserQuestion）。长在对话流里，不弹窗。
 *
 * 选择题不是危险操作，糊一层遮罩会把正在读的对话挡掉，也打断输入。
 * 交互对齐 Cursor：现成选项点一下就交；「其他」展开输入框，用户自己写。
 *
 * 不绑 Esc、不抢焦点 —— 那是权限弹窗的规矩。这张卡跟在工具卡后面，
 * 用户可能还想回头看上面的上下文，焦点留在输入框更合适。
 */
export function AskChoiceCard({
  ask,
  onAnswer,
}: {
  ask: PermissionAsk;
  onAnswer: (r: PermissionResponse) => void;
}) {
  const { t } = useT();
  const q = ask.preview.kind === "choice" ? ask.preview : null;
  const [picked, setPicked] = useState<string[]>([]);
  const [otherOn, setOtherOn] = useState(false);
  const [other, setOther] = useState("");
  const [answered, setAnswered] = useState(false);
  const ime = useImeGuard();

  if (!q) return null;

  const submit = (ids: string[], includeOther: boolean) => {
    if (answered) return;
    const choice = [...ids];
    if (includeOther) {
      const custom = other.trim();
      if (custom) choice.push(`${OTHER_PREFIX}${custom}`);
    }
    if (choice.length === 0) return;
    setAnswered(true);
    // 输入内容到提交才算用完 —— 收起「其他」时清掉会把半段话静默丢弃
    setOther("");
    onAnswer({ decision: "allow", choice });
  };

  const deny = () => {
    if (answered) return;
    setAnswered(true);
    onAnswer({ decision: "deny" });
  };

  const toggle = (id: string) =>
    setPicked((prev) => (prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]));

  const canSubmit = picked.length > 0 || other.trim().length > 0;
  const needConfirm = q.allow_multiple || otherOn;

  return (
    <div className="cc cc-ask" role="region" aria-label={t("transcript.ask.ariaLabel")}>
      {/* 「跳过」在标题右边：单选题点一下选项就交了，底部只剩它一个的话
          要白占一整行。 */}
      <div className="cc-head">
        <div className="cc-title">
          <CardIcon name="ask" tone="accent" />
          {q.question}
        </div>
        <button type="button" className="cc-btn quiet cc-skip" disabled={answered} onClick={deny}>
          {t("transcript.ask.skip")}
        </button>
      </div>

      <div className="cc-body">
        <div className="cc-opts">
          {q.options.map((o) =>
            q.allow_multiple ? (
              <button
                key={o.id}
                type="button"
                role="checkbox"
                aria-checked={picked.includes(o.id)}
                className="cc-opt multi"
                disabled={answered}
                onClick={() => toggle(o.id)}
              >
                <span className="cc-box" aria-hidden>
                  <CardGlyph name="ok" size={12} />
                </span>
                <span>{o.label}</span>
              </button>
            ) : (
              <button
                key={o.id}
                type="button"
                className="cc-opt"
                disabled={answered}
                onClick={() => submit([o.id], false)}
              >
                <span>{o.label}</span>
                <Chevron />
              </button>
            ),
          )}
          <button
            type="button"
            className="cc-opt other"
            disabled={answered}
            aria-expanded={otherOn}
            onClick={() => setOtherOn((v) => !v)}
          >
            <span>{t("transcript.ask.other")}</span>
            <Chevron open={otherOn} />
          </button>
          {otherOn ? (
            <div className="cc-other">
              <textarea
                className="cc-input"
                value={other}
                onChange={(e) => setOther(e.target.value)}
                onCompositionStart={ime.onCompositionStart}
                onCompositionEnd={ime.onCompositionEnd}
                onKeyDown={(e) => {
                  // 组字中的回车是确认候选词，不是提交。
                  if (e.key === "Enter" && !e.shiftKey && !ime.isComposing(e)) {
                    e.preventDefault();
                    if (canSubmit) submit(q.allow_multiple ? picked : [], true);
                  }
                }}
                placeholder={t("transcript.ask.otherPlaceholder")}
                aria-label={t("transcript.ask.other")}
                rows={2}
                spellCheck={false}
                autoFocus
              />
            </div>
          ) : null}
        </div>
      </div>

      {needConfirm ? (
        <div className="cc-acts">
          <span className="cc-spacer" />
          <button
            type="button"
            className="cc-btn primary"
            disabled={answered || !canSubmit}
            onClick={() => submit(q.allow_multiple ? picked : [], true)}
          >
            {t("common.ok")}
          </button>
        </div>
      ) : null}
    </div>
  );
}

/**
 * 模型要几个环境变量（RequestEnv 工具）：API key、密码这类不该进对话的值。
 * 长在对话流里，和选择题卡同一个壳。
 *
 * `[约束]` 值**不走** `onAnswer`。每个填了的变量先经 `envVarSet` 直接存进
 * 设置（宿主写 auth.json，内核随即拿到、注入命令），回答里只带存好的
 * 名字 —— 走 ask 通道的话值会进工具输入，进而进 transcript 和模型上下文。
 *
 * 已经配过的变量显示「已配置」，留空就沿用；填了就覆盖。
 */
export function EnvVarsCard({
  ask,
  onAnswer,
}: {
  ask: PermissionAsk;
  onAnswer: (r: PermissionResponse) => void;
}) {
  const { t } = useT();
  const form = ask.preview.kind === "env_vars" ? ask.preview : null;
  const [values, setValues] = useState<Record<string, string>>({});
  const [groupDesc, setGroupDesc] = useState(() => form?.group?.description ?? "");
  const [shown, setShown] = useState<Record<string, boolean>>({});
  const [saving, setSaving] = useState(false);
  const [answered, setAnswered] = useState(false);
  const [error, setError] = useState("");

  if (!form) return null;

  const filled = (name: string) => (values[name] ?? "").trim() !== "";
  // 能提交：每个必填、还没配过的变量都填了。已配过的留空沿用，可选的留空跳过。
  const ready = form.vars.every((v) => v.set || v.optional || filled(v.name));

  const submit = async () => {
    if (answered || saving || !ready) return;
    setSaving(true);
    setError("");
    try {
      for (const v of form.vars) {
        const value = (values[v.name] ?? "").trim();
        if (value) await envVarSet(v.name, value);
      }
      if (form.group) {
        const desc = groupDesc.trim();
        const prev = form.group.described ? (form.group.description ?? "") : "";
        if (desc !== prev && (desc !== "" || form.group.described)) {
          await envGroupSet(form.group.prefix, desc);
        }
      }
    } catch (e) {
      setError(String(e));
      setSaving(false);
      return;
    }
    setAnswered(true);
    setSaving(false);
    // 值在宿主那边了，这里不再留着（下面 setValues 清空）。
    // 只报真有值的：可选留空的不在里面，内核据此告诉模型「用户跳过了」。
    const saved = form.vars.filter((v) => v.set || filled(v.name)).map((v) => v.name);
    setValues({});
    onAnswer({ decision: "allow", choice: saved });
  };

  const skip = () => {
    if (answered || saving) return;
    setAnswered(true);
    setValues({});
    onAnswer({ decision: "deny" });
  };

  const busy = answered || saving;

  return (
    <div className="cc cc-ask" role="region" aria-label={t("transcript.env.ariaLabel")}>
      <div className="cc-title">
        <CardIcon name="key" tone="accent" />
        {form.reason}
      </div>

      <div className="cc-body">
        {form.group ? (
          <label className="cc-field">
            <span className="cc-field-label">
              <code>{form.group.prefix}</code>
              <span>{t("transcript.env.groupDesc")}</span>
            </span>
            <input
              type="text"
              className="cc-input"
              value={groupDesc}
              onChange={(e) => setGroupDesc(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  void submit();
                }
              }}
              placeholder={t("transcript.env.groupDescPlaceholder")}
              maxLength={120}
              disabled={busy}
            />
          </label>
        ) : null}
        {form.vars.map((v, i) => (
          <label className="cc-field" key={v.name}>
            <span className="cc-field-label">
              <code>{v.name}</code>
              {v.set ? <span className="cc-ok">{t("transcript.env.alreadySet")}</span> : null}
              {!v.set && v.optional ? (
                <span>{t("transcript.env.optional")}</span>
              ) : null}
              {v.link ? (
                <button
                  type="button"
                  className="cc-field-link"
                  onClick={(e) => {
                    e.preventDefault();
                    void openInBrowser(v.link!);
                  }}
                >
                  {t("transcript.env.getIt")}
                </button>
              ) : null}
            </span>
            {v.description ? <span className="cc-field-desc">{v.description}</span> : null}
            <span className="cc-secret">
              <input
                className="cc-input"
                type={shown[v.name] ? "text" : "password"}
                value={values[v.name] ?? ""}
                onChange={(e) => setValues((s) => ({ ...s, [v.name]: e.target.value }))}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    void submit();
                  }
                }}
                placeholder={
                  v.set
                    ? t("transcript.env.keepPlaceholder")
                    : v.optional
                      ? t("transcript.env.optionalPlaceholder")
                      : t("transcript.env.placeholder")
                }
                autoComplete="off"
                spellCheck={false}
                disabled={busy}
                // 第一个空着的框拿焦点：卡片冒出来就能直接粘贴。
                autoFocus={i === form.vars.findIndex((x) => !x.set)}
              />
              <button
                type="button"
                className="cc-eye"
                aria-pressed={!!shown[v.name]}
                onClick={(e) => {
                  e.preventDefault();
                  setShown((s) => ({ ...s, [v.name]: !s[v.name] }));
                }}
                aria-label={shown[v.name] ? t("transcript.env.hide") : t("transcript.env.show")}
                title={shown[v.name] ? t("transcript.env.hide") : t("transcript.env.show")}
                disabled={busy}
              >
                <EyeIcon />
              </button>
            </span>
          </label>
        ))}
        {error ? <p className="cc-hint cc-danger">{error}</p> : null}
        <p className="cc-hint">{t("transcript.env.note")}</p>
      </div>

      <div className="cc-acts">
        <button type="button" className="cc-btn quiet" disabled={busy} onClick={skip}>
          {t("transcript.ask.skip")}
        </button>
        <span className="cc-spacer" />
        <button type="button" className="cc-btn primary" disabled={busy || !ready} onClick={() => void submit()}>
          {saving ? t("transcript.env.saving") : t("transcript.env.save")}
        </button>
      </div>
    </div>
  );
}

/**
 * 模型建议换工作方式（SwitchMode 工具）。长在对话流里，不弹窗（Cursor 同款）。
 *
 * 两个方向：agent → plan（"这活改动面大，先定方案"）和 plan → agent
 * （用户在聊天里说"开始做吧"，模型请他确认）。卡上放模型给的理由原文，
 * 用户看着理由决定；「切换」把 set_planning 一并交回内核 —— 同一轮内立即
 * 生效，模型的下一个工具调用已经按新的工作方式判定。
 *
 * 切的只是工作方式。权限档是另一个维度，进出规划都不动它：用户开着「自动」
 * 进的规划，规划中、出来之后都还是「自动」（卡上那句"按 XX 执行"说的就是它）。
 *
 * 不绑 Esc、不抢焦点 —— 那是权限弹窗的规矩。这张卡不是危险操作，用户
 * 可能还想回头看上面的上下文。
 */
export function ModeSwitchCard({
  ask,
  execMode,
  onAnswer,
}: {
  ask: PermissionAsk;
  /** 这个会话的权限档。只用来在卡上说一句"出规划后按哪一档执行"。 */
  execMode: PermissionMode;
  onAnswer: (r: PermissionResponse) => void;
}) {
  const { t } = useT();
  const [answered, setAnswered] = useState(false);
  // 建议里说的是进还是出规划。旧会话里挂着的卡片可能还是 set_mode 的写法。
  const planning = ask.suggestions.find((s) => s.type === "set_planning");
  const legacy = ask.suggestions.find((s) => s.type === "set_mode");
  const toPlan = planning ? planning.on : (legacy?.mode ?? "plan") === "plan";
  // 理由是模型原文（raw）；plain 是词典键，只在模型没给理由时出现。
  const why =
    ask.preview.kind === "raw"
      ? ask.preview.text
      : ask.preview.kind === "plain"
        ? renderUiText(ask.preview.text)
        : "";
  const execLabelKey = MODE_LABEL_KEY[execMode];
  const execLabel = execLabelKey ? t(execLabelKey) : execMode;

  const answer = (r: PermissionResponse) => {
    if (answered) return;
    setAnswered(true);
    onAnswer(r);
  };

  return (
    <div className="cc cc-ask" role="region" aria-label={t("transcript.mode.ariaLabel")}>
      <div className="cc-title">
        <CardIcon name="swap" tone="accent" />
        {toPlan ? t("transcript.mode.toPlanTitle") : t("transcript.mode.toAgentTitle")}
      </div>
      <div className="cc-meta">
        {toPlan ? t("transcript.mode.switchPlanSub") : t("transcript.mode.switchAgentSub", { mode: execLabel })}
      </div>

      {why ? (
        <div className="cc-body">
          <div className="cc-text">
            <Markdown text={why} />
          </div>
        </div>
      ) : null}

      <div className="cc-acts">
        <button type="button" className="cc-btn quiet" disabled={answered} onClick={() => answer({ decision: "deny" })}>
          {toPlan ? t("transcript.mode.stayAgent") : t("transcript.mode.stayPlan")}
        </button>
        <span className="cc-spacer" />
        <button
          type="button"
          className="cc-btn primary"
          disabled={answered}
          onClick={() =>
            answer({
              decision: "allow",
              remember: [{ type: "set_planning", on: toPlan, scope: "session" }],
            })
          }
        >
          {toPlan ? t("transcript.mode.switchPlan") : t("transcript.mode.switchAgent")}
        </button>
      </div>
    </div>
  );
}

/** 将要执行 / 写入 / 删除的原文。路径和目录在标题下面那行（见 where）。 */
function Preview({ preview }: { preview: PermissionAsk["preview"] }) {
  const { tn } = useT();
  switch (preview.kind) {
    case "command":
      return <CodeWell text={preview.command} />;

    // 写入内容 / 要删的正文只有前 N 行（内核截的）—— 只给路径和字节数等于
    // 让用户盲签。空文件、读不到正文时没有框。
    case "file_write":
    case "file_delete": {
      if (!preview.preview) return null;
      const add = preview.kind === "file_write";
      return (
        <CodeWell
          text={preview.preview}
          {...(preview.truncated ? { note: tn("transcript.preview.truncated", preview.lines) } : {})}
        >
          {preview.preview.split("\n").map((line, i) => (
            <div key={i} className={add ? "add" : "del"}>
              {add ? "+" : "-"} {line}
            </div>
          ))}
        </CodeWell>
      );
    }

    case "file_edit":
      return (
        <CodeWell text={preview.diff}>
          {preview.diff.split("\n").map((line, i) => (
            <div key={i} className={line.startsWith("+") ? "add" : line.startsWith("-") ? "del" : undefined}>
              {line || "\u00a0"}
            </div>
          ))}
        </CodeWell>
      );

    case "network_fetch":
      return <CodeWell text={preview.url} />;

    // choice / env_vars 由对话里的内联卡渲染，权限卡走不到这里。
    case "choice":
    case "env_vars":
      return null;

    case "plain":
      return <CodeWell text={renderUiText(preview.text)} />;

    default:
      return <CodeWell text={preview.text} />;
  }
}
