import { useEffect, useState } from "react";

/**
 * 刚换了页、还没画完第一帧。这一拍右侧栏（抽屉 / 任务详情）跟着页面开合
 * 时不播动画，直接到位：切页是整块换内容，新页面一边出来、主区一边被
 * 抽屉慢慢让宽，应用库的卡片网格会跟着一帧帧重排，看着是在抽动。
 *
 * `[约束]` 必须在渲染里算、和面板尺寸同一次提交上 DOM（见 .shell.page-switch）。
 * 放到 effect 里再加类就晚了：尺寸先变，过渡已经起跑。
 */
export function usePageSwitch<P>(page: P): boolean {
  const [settledPage, setSettledPage] = useState(page);
  const pageSwitching = settledPage !== page;
  useEffect(() => {
    if (!pageSwitching) return;
    let inner = 0;
    const outer = requestAnimationFrame(() => {
      inner = requestAnimationFrame(() => setSettledPage(page));
    });
    return () => {
      cancelAnimationFrame(outer);
      cancelAnimationFrame(inner);
    };
  }, [page, pageSwitching]);
  return pageSwitching;
}
