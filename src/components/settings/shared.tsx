import { type KeyboardEvent, useEffect, useRef, useState } from "react";

import { useT } from "../../i18n";
import type { ConfirmRequest } from "../ConfirmDialog";
import { CopiedCheck } from "../icons";

/**
 * 设置各分区共用的小件。只放「两个以上分区都要」的东西 ——
 * 单一分区自己的辅助函数留在各自文件里。
 */

/** 分区向壳请求二次确认的回调形状。 */
export type AskConfirm = (req: ConfirmRequest) => void;

/**
 * 离开当前分区前的拦截：返回 null 放行，返回确认内容则先问一句。
 * 目前只有 MCP 的 JSON 视图用 —— 那里可能躺着用户刚粘贴、还没保存的
 * 一整段配置，Esc/点遮罩/切标签任何一条路都不该无声地丢掉它。
 */
export type LeaveGuard = () => Omit<ConfirmRequest, "action"> | null;

/** "失焦提交"的单行输入统一支持回车：Enter → blur，提交仍走 onBlur 一条路。 */
export function blurOnEnter(e: KeyboardEvent<HTMLInputElement>) {
  if (e.key === "Enter") e.currentTarget.blur();
}

/** 底部错误行。出现时滚进视野 —— 长页面里它可能在两屏之外，等于没报。 */
export function FormError({ text }: { text: string }) {
  const ref = useRef<HTMLParagraphElement>(null);
  useEffect(() => {
    ref.current?.scrollIntoView({ block: "nearest" });
  }, [text]);
  return (
    <p ref={ref} className="form-error">
      {text}
    </p>
  );
}

export function Toggle({ on, onChange, label }: { on: boolean; onChange: (v: boolean) => void; label: string }) {
  return (
    <button className="toggle-row" onClick={() => onChange(!on)} role="switch" aria-checked={on}>
      <span className={on ? "toggle-track on" : "toggle-track"}>
        <span className="toggle-knob" />
      </span>
      <span className="toggle-label">{label}</span>
    </button>
  );
}

/**
 * 只有开关本体的版本，给 `Row` 的右列用 —— 名字已经在行的左边了，
 * 再挂一遍标签就是同一句话说两次。读屏靠 `aria-label` 拿到它。
 */
export function Switch({
  on,
  onChange,
  label,
  disabled,
}: {
  on: boolean;
  onChange: (v: boolean) => void;
  label: string;
  disabled?: boolean;
}) {
  return (
    <button
      className="switch"
      role="switch"
      aria-checked={on}
      aria-label={label}
      disabled={disabled}
      onClick={() => onChange(!on)}
    >
      <span className={on ? "toggle-track on" : "toggle-track"}>
        <span className="toggle-knob" />
      </span>
    </button>
  );
}

/**
 * 设置页各分区的「刷新」键：
 * - 跑着的时候显示旋转小圈 +「刷新中…」；
 * - 手动点完成功后亮 1.2 秒绿勾「已刷新」，再退回「刷新」—— 读本地文件的
 *   刷新几毫秒就完了，没有完成态用户分不清点没点上。
 */
export function RefreshButton({
  onRefresh,
  busy = false,
  className = "btn-compact",
}: {
  /** 返回 false 表示这次失败了（外面已经报了错），不亮「已刷新」。 */
  onRefresh: () => Promise<boolean | void> | boolean | void;
  busy?: boolean;
  className?: string;
}) {
  const { t } = useT();
  const [running, setRunning] = useState(false);
  const [done, setDone] = useState(false);
  const timer = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timer.current !== null) window.clearTimeout(timer.current);
    },
    [],
  );

  const active = busy || running;

  const click = async () => {
    if (active) return;
    if (timer.current !== null) {
      window.clearTimeout(timer.current);
      timer.current = null;
    }
    setDone(false);
    setRunning(true);
    try {
      const ok = await onRefresh();
      if (ok !== false) {
        setDone(true);
        timer.current = window.setTimeout(() => {
          setDone(false);
          timer.current = null;
        }, 1200);
      }
    } finally {
      setRunning(false);
    }
  };

  return (
    <button
      type="button"
      className={`${className} btn-refresh${done ? " done" : ""}`}
      disabled={active}
      onClick={() => void click()}
    >
      {active ? (
        <>
          <span className="btn-spinner" aria-hidden />
          {t("common.refreshing")}
        </>
      ) : done ? (
        <>
          <CopiedCheck />
          {t("common.refreshed")}
        </>
      ) : (
        t("common.refresh")
      )}
    </button>
  );
}
