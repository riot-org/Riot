import { type SessionInfo, setSessionThinking } from "../bridge";
import { effortKey } from "./effort";

/**
 * 新会话沿用上一个会话（`src`，建它时开着的那个）的思考力度。
 *
 * 和模型同一个道理：刚把 Effort 调成 Max，点「新会话」又退回默认档，得
 * 每次重调。没有上一个会话就停在默认档。
 */
export async function inheritEffort(
  info: SessionInfo,
  src: SessionInfo | null | undefined,
): Promise<SessionInfo> {
  if (!src || effortKey(src.thinking) === effortKey(info.thinking)) return info;
  try {
    await setSessionThinking(info.id, src.thinking);
    return { ...info, thinking: src.thinking };
  } catch {
    // 会话已经建好了，力度停在默认档上。
    return info;
  }
}
