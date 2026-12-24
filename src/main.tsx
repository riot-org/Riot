import React from "react";
import ReactDOM from "react-dom/client";

import { App } from "./App";
import { applyBackdrop, backdropHint } from "./backdrop";
import { host } from "./bridge";
import { RemoteGate } from "./components/RemoteGate";
import { isCovered } from "./lib/covered";
// 主题模块加载即生效（挂 data-theme、对齐宿主外观），不等 React 渲染。
// 组件各自也会 import 它，这里显式引一次是把"启动时一定执行"写明。
import "./theme";
import "./styles.css";

/* 侧栏的磨砂底来自窗口那层系统材质：macOS 是 NSVisualEffectView 的
   sidebar（tauri.conf.json 的 windowEffects），Windows 是 DWM 的 mica
   （配置表达不全，由宿主设，见 src-tauri/src/vibrancy.rs）。

   要透出材质，页面得先把自己的背景让开，而这只能在材质真的铺上了的时候
   干：Linux 那层不存在，旧 Windows 上也没有 —— 透掉的像素按预乘 RGB 合成，
   浅色侧栏变成一块深灰。门控挂在 html 上（src/backdrop.ts），配色规则跟着
   这个属性走（见 styles.css 的 [data-vibrancy]）。材质在不在由宿主说：
   建窗时注首帧提示，setAppearance 回话给真值（theme.ts）。

   代价记在这里，因为 JSON 写不下注释：材质要求窗口透明，而 macOS 上
   透明窗口走的是 Tauri 的 `macOSPrivateApi`（私有 API）——用了它就上不了
   Mac App Store。Riot 走 Developer ID 签名 + DMG 自分发，这条路本来
   就没在计划里；哪天要上架，得连着这三处一起撤（配置、这里、CSS）。
   Windows 的 acrylic 不涉及私有 API。

   材质明暗跟窗口外观走，而窗口外观由宿主钉成页面正在用的那一档：界面
   有深浅两套配色（src/theme.ts 解析用户选择，挂成 <html data-theme>），
   页面深色而系统浅色时不钉住，侧栏会翻成系统浅色侧栏那种浅灰；反过来
   页面浅色钉着深色，侧栏就是一块黑。用户选"跟随系统"时解除钉死，材质和
   webview 里的 prefers-color-scheme 一起回到系统设置。tauri.conf.json 的
   theme: Dark 只是建窗时的初值，宿主 setup 里按上次记住的外观重钉，之后
   theme.ts 每次启动 / 切换都调 host.setAppearance 对齐（见
   src-tauri/src/vibrancy.rs）。

   同样记在这里：additionalBrowserArgs 的 --enable-smooth-scrolling
   是 Windows 滚轮的平滑滚动。WebView2 嵌入场景默认不开这个 Chromium
   特性，离散滚轮的每一格就是一次上百像素的硬跳（macOS 触控板是
   像素级增量 + 系统惯性，天生顺滑，不需要它）。注意这个字段一旦
   设置会整体替换 Tauri 的默认参数，所以默认的 --disable-features
   一并写回去了。 */
if (!host.nativeWindow) {
  // 浏览器里没有窗口材质可透。不标 vibrancy，侧栏走实色那套配色 ——
  // 透掉背景只会露出 html 的底色，看着像少了一层。
  document.documentElement.dataset.host = "web";
} else {
  // 首帧按宿主建窗时注入的提示挂；theme.ts 拿到 setAppearance 的回话后
  // 按真值再对一次。
  applyBackdrop(backdropHint());
}

const root = document.getElementById("root");
if (!root) throw new Error("#root element not found");

/* macOS 系统 overlay 滚动条在深色底上偏亮，又不能用 ::-webkit-scrollbar
   改颜色（一写就把 overlay 打成占位槽）。藏掉原生条，滚动时自己画一条
   更暗的滑块，叠在内容上、不占宽度。 */
function installMacOverlayScrollbar() {
  // 网页版也画这条：那边的原生条被整体藏掉了（理由见 styles.css 顶部），
  // 不画的话滚动时没有任何位置指示。
  const { vibrancy, host: hostKind } = document.documentElement.dataset;
  if (vibrancy !== "mac" && hostKind !== "web") return;
  document.querySelector(".riot-osb")?.remove();

  const thumb = document.createElement("div");
  thumb.className = "riot-osb";
  thumb.setAttribute("aria-hidden", "true");
  document.body.appendChild(thumb);

  let hide = 0;

  /** 立刻藏，不走淡出：容器在变形时滑块留在旧位置上慢慢淡掉，看着就是一条
   *  拖影。下一次 show 再把淡出接回来。 */
  const hideNow = () => {
    window.clearTimeout(hide);
    thumb.classList.add("snap");
    thumb.classList.remove("show");
  };

  /* 侧栏 / 抽屉 / 终端正在开合（SlidePanel 的宽高过渡）。这期间别画：切会话
     时对话流会程序化滚动，滑块按抽屉还开着时的右缘画出来；接着抽屉收起，
     贴底逻辑在动画里一帧帧发 scroll，又把它点亮在旧位置上。值是起跑时刻 ——
     面板在过渡中途被卸掉时收不到 transitionend，过了一个动画的时长就不算。 */
  const moving = new Map<EventTarget, number>();
  const isPanel = (e: TransitionEvent) =>
    e.target instanceof Element &&
    e.target.classList.contains("slide-panel") &&
    (e.propertyName === "width" || e.propertyName === "height");
  document.addEventListener("transitionrun", (e) => {
    if (!isPanel(e) || !e.target) return;
    moving.set(e.target, performance.now());
    hideNow();
  });
  const settled = (e: TransitionEvent) => {
    if (isPanel(e) && e.target) moving.delete(e.target);
  };
  document.addEventListener("transitionend", settled);
  document.addEventListener("transitioncancel", settled);
  const panelsMoving = () => {
    const now = performance.now();
    for (const [el, t0] of moving) if (now - t0 > 1500) moving.delete(el);
    return moving.size > 0;
  };

  /* 滑块位置只在 scroll 事件里算一次。拖抽屉 / 拖终端高度时容器在
     变形，右缘持续移动却不再来 scroll 事件 —— 滑块会滞留在旧右缘，
     看起来像一条拖影。观察显示中的容器，尺寸一变立即藏：变形期间
     滚动指示本来就没意义。 */
  let watched: HTMLElement | null = null;
  let baseW = -1;
  let baseH = -1;
  const ro = new ResizeObserver((entries) => {
    const rect = entries[entries.length - 1]?.contentRect;
    if (!rect) return;
    if (baseW < 0) {
      // observe() 的首次回调是基准，不算"变形"。
      baseW = rect.width;
      baseH = rect.height;
      return;
    }
    if (rect.width !== baseW || rect.height !== baseH) {
      baseW = rect.width;
      baseH = rect.height;
      hideNow();
    }
  });

  const show = (el: EventTarget | null) => {
    if (!(el instanceof HTMLElement)) return;
    if (el === document.documentElement || el === document.body) return;
    // 自己声明不要滚动条的容器（轮次导航那一列刻度）：窄得放不下一条滑块，
    // 而且它一滚就把对话流的滑块抢走了。
    if (el.hasAttribute("data-no-scrollbar")) return;
    // 拖分隔条时聊天区贴底逻辑会程序化滚动、连发 scroll 事件，而容器
    // 右缘正在移动 —— 滑块跟不上就是一条拖影。拖动期间整个静默。
    if (document.querySelector(".rz.dragging")) return;
    if (panelsMoving()) return;
    const style = getComputedStyle(el);
    const overflowY = style.overflowY;
    if (overflowY !== "auto" && overflowY !== "scroll" && overflowY !== "overlay") {
      return;
    }
    const { scrollTop, scrollHeight, clientHeight } = el;
    if (scrollHeight - clientHeight < 2) {
      thumb.classList.remove("show");
      return;
    }
    const r = el.getBoundingClientRect();
    // 滑块画在最顶层。设置页、弹窗铺在对话上时，对话还在跟着流式输出往下滚
    // —— 不拦的话滑块会穿到上面那一页，还把那一页自己的滑块抢走。
    if (isCovered(el, r)) {
      if (watched === el) hideNow();
      return;
    }
    if (watched !== el) {
      if (watched) ro.unobserve(watched);
      watched = el;
      baseW = -1;
      baseH = -1;
      ro.observe(el);
    }
    const pad = 3;
    // 自制拉伸角在右下 16px，滑块别压上去（设置里的提示词和任务详情共用）。
    const grip = el.closest(".ta-resize") ? 16 : 0;
    const track = Math.max(0, r.height - pad * 2 - grip);
    const h = Math.min(track, Math.max(18, (clientHeight / scrollHeight) * track));
    const max = scrollHeight - clientHeight;
    // 倒排滚动容器（对话流是 column-reverse）原点在底部、scrollTop ≤ 0，
    // 归一成"离顶距离"再画滑块。
    const fromTop = style.flexDirection === "column-reverse" ? max + scrollTop : scrollTop;
    const top = r.top + pad + (Math.max(0, Math.min(max, fromTop)) / max) * (track - h);
    thumb.style.height = `${h}px`;
    thumb.style.transform = `translate(${Math.round(r.right - 7)}px, ${Math.round(top)}px)`;
    thumb.classList.remove("snap");
    thumb.classList.add("show");
    window.clearTimeout(hide);
    hide = window.setTimeout(() => thumb.classList.remove("show"), 680);
  };

  document.addEventListener("scroll", (e) => show(e.target), {
    capture: true,
    passive: true,
  });
}

installMacOverlayScrollbar();

ReactDOM.createRoot(root).render(
  <React.StrictMode>
    <RemoteGate>
      <App />
    </RemoteGate>
  </React.StrictMode>,
);
