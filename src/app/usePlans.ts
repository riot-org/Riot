import { useCallback, useState } from "react";

import { type PlanState, samePlan, sameTodos } from "../lib/plan";

/** 每个会话的计划（从对话条目派生，由 Chat 上报）。右侧抽屉的计划
 *  面板、标签上的标题都从这里取。 */
export function usePlans() {
  const [plans, setPlans] = useState<Record<string, PlanState>>({});
  const onPlanChange = useCallback((sessionId: string, state: PlanState) => {
    setPlans((prev) => {
      const cur = prev[sessionId];
      // 按内容比：流式期间 Chat 每帧派生一份新对象，按引用比的话整个 App
      // 会跟着每个 token 重渲染一次。
      if (
        cur &&
        samePlan(cur.plan, state.plan) &&
        sameTodos(cur.todos, state.todos) &&
        cur.streaming === state.streaming &&
        cur.canBuild === state.canBuild &&
        cur.edits === state.edits
      ) {
        return prev;
      }
      // 内容没变的部分沿用旧对象，PlanPanel 的依赖不白翻。
      const plan = cur && samePlan(cur.plan, state.plan) ? cur.plan : state.plan;
      const todos = cur && sameTodos(cur.todos, state.todos) ? cur.todos : state.todos;
      return { ...prev, [sessionId]: { ...state, plan, todos } };
    });
  }, []);
  return { plans, setPlans, onPlanChange };
}
