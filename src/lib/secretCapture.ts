/**
 * 取值结果（save_as / capture_stdout_as 存下了一个机密值）：从给模型看的结果
 * 文本里认出存成了什么名字，对话里的工具卡片下面挂一行「显示 / 存为永久」。
 *
 * 和计划卡、选择题卡同一个处境（见 lib/plan.ts）：工具的 ui_payload 到不了
 * 前端，只能从结果文本里认。
 *
 * `[约束]` 下面的前缀和 `crates/riot-tools/src/secrets.rs` 的 `capture` 对齐：
 * 结果以 `已存为 ${env:NAME}（会话内临时保存` 开头（replay 前面多一句状态）。
 * 改一边必须改另一边。
 */

const CAPTURED_RE = /已存为 \$\{env:([A-Za-z_][A-Za-z0-9_]*)\}（会话内临时保存/;

/** 结果里存下的名字。不是取值结果时返回 null。 */
export function capturedSecretName(result: string | undefined): string | null {
  if (!result) return null;
  return CAPTURED_RE.exec(result)?.[1] ?? null;
}
