/**
 * 正在等用户回答的那次提问（选择题、要环境变量），值是工具调用 id。
 *
 * 对话底部已经有一张可点的卡，工具行再把同一个问题写一遍就是重复，
 * ToolCard 据此先不画；答完之后工具行照常出来。
 */
import { createContext } from "react";

export const PendingAskContext = createContext<string | null>(null);
