import { useEffect } from "react";

import { openInBrowser } from "../bridge";

// `[约束]` 链接点击的全局兜底，堵"整窗被导航走"的逃逸口。
//
// 预览面板渲染的 markdown / PDF 注释 / PPT 超链接是第三方库自己的
// <a>，没有组件替它 preventDefault —— webview 的默认行为是把**主窗口
// 整个导航到目标网址**：Riot 瞬间变成一个无边框浏览器，关掉它等于
// 关掉应用。挂在 bubble 末端而不是 capture：聊天里的 MdLink 等组件
// 自己处理过的点击（defaultPrevented）在这里直接放过，不会双开。
export function useLinkGuard() {
  useEffect(() => {
    const onClick = (e: MouseEvent) => {
      if (e.defaultPrevented) return;
      const a = e
        .composedPath()
        .find(
          (el): el is HTMLAnchorElement =>
            el instanceof HTMLAnchorElement && el.hasAttribute("href"),
        );
      if (!a) return;
      const href = a.getAttribute("href") ?? "";
      // 文档内锚点（目录跳转）不产生真实导航，放行。
      if (href.startsWith("#")) return;
      // 其余一律不许在应用 webview 里发生导航。
      e.preventDefault();
      if (/^https?:\/\//i.test(href) || href.startsWith("mailto:")) {
        void openInBrowser(href);
      }
      // 相对路径 / file: 静默拦下：导航过去只会是 404 白屏或裸文件页。
    };
    window.addEventListener("click", onClick);
    return () => window.removeEventListener("click", onClick);
  }, []);
}
