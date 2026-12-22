//! 回答里的 HTML / SVG 组件：```widget（HTML，可以带脚本、可以交互）和
//! ```svg 直接画出来，```html 默认仍是代码、可以切到预览。
//!
//! 组件在沙箱 iframe 里跑（页面和隔离方式见 src-tauri/src/widget_frame.rs
//! 和 src-tauri/assets/widget-frame.html）。这边负责：
//!
//! - 把源码和 Riot 的主题色发进去，切主题时跟着换；
//! - 按组件回报的高度撑开 iframe，不出现内层滚动条；
//! - 组件里的按钮调 `sendPrompt` → 作为用户消息发出去（见 acceptPrompt
//!   的把关），点链接 → 系统浏览器；
//! - 组件调 `riot.fetch` → 宿主代取（见 handleFetch：域名同意、限频、
//!   不在屏幕上时暂停）。对话里的组件访问新域名要逐个问；应用不问 ——
//!   能访问哪些域名由清单的声明和权限页的开关定（docs/APPS_PRODUCT.md §10）。
//! - 应用调 `riot.ai` / `riot.notify` / `riot.files` → 见 handleCall：模型由宿主
//!   代调，通知由这边发，文件对话框只认用户刚点过。能不能用由宿主判。

import { type ReactNode, useEffect, useRef, useState } from "react";

import {
  type AppAiRequest,
  type WidgetFetchOutcome,
  appAiComplete,
  appMenubarSet,
  appStorageGet,
  appStorageSet,
  appUse,
  host,
  isHostError,
  notify,
  openInBrowser,
  widgetFetch,
  appAllowDomain,
} from "../bridge";
import { useT } from "../i18n";
import { openOnDesktop, readInBrowser, saveFile } from "../lib/appFileIo";
import { type OpenOptions, type PickedFile, openOptions } from "../lib/appFiles";
import { type Consent, consentOf, decideHost, hostOf, isPrivateHost, useWidgetFetchConsent } from "../lib/widgetFetch";
import { emitWidgetPrompt } from "../lib/widgetPrompt";
import { type Theme, useTheme } from "../theme";
import { CardFoot } from "./Card";

export type WidgetKind = "html" | "svg";

/**
 * 放行了一次 sendPrompt / openLink 之后，把焦点从 iframe 上拿走。
 *
 * `[约束]` 这两个接口只认"用户刚在组件里点过"，判据是焦点在不在 iframe 上。
 * 而焦点是粘的：用户在组件里点过一下之后，只要没点 Riot 别的地方，它就一直
 * 在那儿。不拿走的话，拖过一次滑块的组件此后每隔一个频率限制的间隔就能替
 * 用户发一句话、开一个网址，直到用户点到别处。拿走之后，下一次得用户再在
 * 组件里点一下 —— 一次点击换一次。
 */
function spendFocus(frame: HTMLIFrameElement): void {
  frame.blur();
}

/**
 * 以「应用」身份运行（见 AppsPage）。和对话里的组件同一个沙箱，多出：
 * `riot.storage`（应用自己的持久存储）、清单里的域名直接放行、
 * `sendPrompt` 变成"带着这句话去修改这个应用"。
 */
export interface WidgetAppMode {
  id: string;
  /** 应用的名称。它发的系统通知标题前面带着：通知是哪个应用发的要看得出来。 */
  name: string;
  /** riot.fetch 现在能访问的域名：清单声明了、用户没在权限页关掉的。 */
  domains: readonly string[];
  /** 清单里声明的域名。riot.fetch 只能访问这些，别的直接拒。 */
  declared: readonly string[];
  /** 应用里调了 sendPrompt。 */
  onPrompt: (text: string) => void;
  /** 应用想访问一个声明了、但被用户关掉的域名。应用上方据此提示一句。 */
  onBlocked?: (host: string) => void;
  /** 应用用了一项声明了、但被用户关掉的能力（模型、通知、文件）。同上。 */
  onBlockedKey?: (key: AppUseKey) => void;
  /** 应用的界面脚本报错了。给了它，这里就不自己画那一行（应用上方有「让 Riot 修」）。 */
  onError?: (message: string) => void;
}

/** 应用里「一项就是一个开关」的那几种能力（宿主 app_perms::USE_KEYS）。 */
export type AppUseKey = "ai" | "notifications" | "files" | "menubar";

/** 沙箱页的地址：桌面版走自定义协议，网页版走远程服务（开发时是 Vite）的路由。 */
function frameUrl(): string {
  if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) {
    return /Win/i.test(navigator.userAgent) ? "http://riot-widget.localhost/" : "riot-widget://localhost/";
  }
  return `${location.origin}/__riot_widget`;
}

/**
 * 应用界面的地址（宿主 app_host）：界面里的相对路径落在这个前缀下，取到
 * 应用目录里的文件、`_server/…` 转给应用的服务端。`token` 为 null（没要到）
 * 时退回普通沙箱页 —— 单文件的应用照样能跑。
 */
export function appFrameUrl(id: string, token: string | null): string {
  if (!token) return frameUrl();
  // 桌面版的前缀以 `/` 结尾，网页版（`/__riot_widget`）没有。
  return `${frameUrl().replace(/\/?$/, "/")}app/${encodeURIComponent(id)}/${token}/`;
}

/**
 * 发进组件的颜色。组件读的是 Riot 自己的 token 名（--bg、--text、--accent
 * ……），另外给几组常见的别名 —— 模型照别处组件的写法用 --text-primary、
 * --surface-1 之类时也能对上，不至于深色主题里一片黑字。
 */
const TOKENS = [
  "--bg",
  "--bg-side",
  "--bg-card",
  "--bg-hover",
  "--border",
  "--border-strong",
  "--text",
  "--text-dim",
  "--text-faint",
  "--accent",
  "--ok",
  "--danger",
  "--warn",
] as const;

const ALIASES: Record<string, (typeof TOKENS)[number]> = {
  "--text-primary": "--text",
  "--text-secondary": "--text-dim",
  "--text-muted": "--text-faint",
  "--text-accent": "--accent",
  "--text-success": "--ok",
  "--text-danger": "--danger",
  "--text-warning": "--warn",
  "--surface-0": "--bg-side",
  "--surface-1": "--bg",
  "--surface-2": "--bg-card",
  "--bg-neutral": "--bg-card",
  "--border-default": "--border",
};

function themeVars(): Record<string, string> {
  const cs = getComputedStyle(document.documentElement);
  const vars: Record<string, string> = {};
  for (const k of TOKENS) vars[k] = cs.getPropertyValue(k).trim();
  for (const [alias, k] of Object.entries(ALIASES)) vars[alias] = vars[k] ?? "";
  return vars;
}

/** 脚本还没跑完时占多高；组件回报了真实高度就按它来（最矮 MIN_H），
 *  最高 MAX_H（再高就在里面滚）。 */
const PLACEHOLDER_H = 48;
const MIN_H = 16;
const MAX_H = 2400;
/** 两次 sendPrompt 至少隔多久。按钮连点、脚本循环调用都挡在这里。 */
const PROMPT_GAP_MS = 1500;
/** 一个组件两次 riot.fetch 至少隔多久。更快的排队等，见 FETCH_QUEUE_MAX。 */
const FETCH_GAP_MS = 1000;
/** 一个组件最多排几个等着发的请求。再多就是写成了死循环，直接拒。 */
const FETCH_QUEUE_MAX = 4;

interface FetchReq {
  id: number;
  url: string;
  headers: Record<string, string>;
}

export function WidgetFrame({
  kind,
  source,
  hidden = false,
  onMounted,
  app,
  onFetchHost,
  fill = false,
  src,
}: {
  kind: WidgetKind;
  source: string;
  /**
   * 藏起来但照常排版（visibility: hidden + 绝对定位，宽度不变）：切到源码时
   * 组件不卸载、状态都在；从源码切到预览时先在后台渲染、量好高度再露出来，
   * 页面只变一次，不会先塌成占位再一截截长高。不能用 display: none ——
   * 那样里面量不到尺寸，回报的高度是错的。
   */
  hidden?: boolean;
  /** 组件脚本跑完、高度已经回报过。 */
  onMounted?: () => void;
  /** 以应用身份运行。不给就是对话里的普通组件。 */
  app?: WidgetAppMode;
  /** 组件实际访问了某个（已同意的）域名。「存为应用」时据此预填清单。 */
  onFetchHost?: (host: string) => void;
  /** 高度不再按内容撑开，铺满父容器（应用页里用）。 */
  fill?: boolean;
  /** 沙箱页的地址。应用用 [`appFrameUrl`]，组件不给。 */
  src?: string;
}) {
  const { t } = useT();
  const theme = useTheme();
  const ref = useRef<HTMLIFrameElement>(null);
  const [height, setHeight] = useState(PLACEHOLDER_H);
  const [mounted, setMounted] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const lastPrompt = useRef(0);
  const sourceRef = useRef(source);
  sourceRef.current = source;
  const mountedRef = useRef(onMounted);
  mountedRef.current = onMounted;
  const appRef = useRef(app);
  appRef.current = app;
  const fetchHostRef = useRef(onFetchHost);
  fetchHostRef.current = onFetchHost;
  /**
   * 应用不问：声明了、没被关掉的就放行，别的都拒。不沿用全局的同意（对话里
   * 的组件同意过的域名）—— 那是另一回事，沿用了没声明的域名也能用。
   */
  const consentFor = (host: string): Consent => {
    const a = appRef.current;
    if (!a) return consentOf(host);
    return a.domains.includes(host) || redirectGranted.current.has(host) ? "allowed" : "denied";
  };
  /** 对话里的组件的同意条点了「允许 / 拒绝」。应用没有同意条，走不到这里。 */
  const allowHost = (host: string, allow: boolean) => decideHost(host, allow);
  /** 等用户同意的域名（同意条上显示的是第一个）。 */
  const [asking, setAsking] = useState<string[]>([]);
  /**
   * 应用的请求跳转到了清单没声明的域名，等用户点头的（第一个显示在同意条上）。
   * 应用平时不问（声明即同意），只有这一种例外：API 跳到 CDN、对象存储是
   * 正常用法，直接拒的话应用莫名其妙就坏了。允许 = 记进清单，权限页能关。
   */
  const [redirectAsk, setRedirectAsk] = useState<string[]>([]);
  const redirectWaiting = useRef(new Map<string, FetchReq[]>());
  /** 这次运行里拒过的跳转域名：轮询的应用不该每几秒问一遍。 */
  const redirectDenied = useRef(new Set<string>());
  /** 这次运行里刚允许的：父级的应用信息刷新之前，直接访问它也要认。 */
  const redirectGranted = useRef(new Set<string>());
  const consentVersion = useWidgetFetchConsent();
  /** 等同意的请求，按域名分。 */
  const waiting = useRef(new Map<string, FetchReq[]>());
  /** 上一次（或已排上的最后一次）发出的时刻。 */
  const nextSlot = useRef(0);
  const queued = useRef(0);
  const timers = useRef(new Set<number>());
  /** 在不在屏幕上。不在时请求先压着（只留最新一个），回来再发。 */
  const onScreen = useRef(true);
  const held = useRef<FetchReq | null>(null);

  const post = (msg: Record<string, unknown>) =>
    ref.current?.contentWindow?.postMessage({ riotHost: true, ...msg }, "*");

  const replyFetch = (id: number, r: WidgetFetchOutcome) => {
    if (r.status === "ok") {
      post({ type: "fetch-result", id, code: r.code, contentType: r.contentType, body: r.body, truncated: r.truncated });
    } else if (r.status === "failed") {
      post({ type: "fetch-result", id, error: r.reason });
    } else {
      post({ type: "fetch-result", id, error: t("transcript.widget.fetchDenied", { host: r.host }) });
    }
  };

  /** 宿主说跳转落到了没声明的域名：拒过的直接回拒，否则排进去等用户。 */
  const askRedirect = (req: FetchReq, host: string) => {
    if (redirectDenied.current.has(host)) {
      replyFetch(req.id, { status: "needsDomain", host });
      return;
    }
    const list = redirectWaiting.current.get(host) ?? [];
    list.push(req);
    redirectWaiting.current.set(host, list);
    setRedirectAsk((prev) => (prev.includes(host) ? prev : [...prev, host]));
  };

  /** 同意条上点了允许 / 拒绝。允许先记进清单，记上了再把等着的重发。 */
  const answerRedirect = (host: string, allow: boolean) => {
    const reqs = redirectWaiting.current.get(host) ?? [];
    redirectWaiting.current.delete(host);
    setRedirectAsk((prev) => prev.filter((h) => h !== host));
    const a = appRef.current;
    if (!allow || !a) {
      redirectDenied.current.add(host);
      for (const req of reqs) replyFetch(req.id, { status: "needsDomain", host });
      return;
    }
    appAllowDomain(a.id, host).then(
      () => {
        redirectGranted.current.add(host);
        for (const req of reqs) sendFetch(req);
      },
      (e: unknown) => {
        for (const req of reqs) replyFetch(req.id, { status: "failed", reason: String(e) });
      },
    );
  };

  /** 已同意的请求：限频排队，不在屏幕上就压着。 */
  const sendFetch = (req: FetchReq) => {
    const host = hostOf(req.url);
    if (host) fetchHostRef.current?.(host);
    if (!onScreen.current || document.hidden) {
      // 只留最新一个：轮询的组件回到屏幕上时要的是最新数据，不是攒下的一串。
      if (held.current) replyFetch(held.current.id, { status: "failed", reason: "paused" });
      held.current = req;
      return;
    }
    if (queued.current >= FETCH_QUEUE_MAX) {
      replyFetch(req.id, { status: "failed", reason: t("transcript.widget.fetchTooFast") });
      return;
    }
    const now = Date.now();
    const slot = Math.max(now, nextSlot.current);
    nextSlot.current = slot + FETCH_GAP_MS;
    queued.current++;
    const timer = window.setTimeout(() => {
      timers.current.delete(timer);
      widgetFetch(req.url, req.headers, appRef.current?.id).then(
        (r) => {
          queued.current--;
          if (r.status === "needsDomain") askRedirect(req, r.host);
          else replyFetch(req.id, r);
        },
        (e: unknown) => {
          queued.current--;
          replyFetch(req.id, { status: "failed", reason: String(e) });
        },
      );
    }, slot - now);
    timers.current.add(timer);
  };

  const handleFetch = (req: FetchReq) => {
    const host = hostOf(req.url);
    if (!host) {
      replyFetch(req.id, { status: "failed", reason: t("transcript.widget.fetchBadUrl") });
      return;
    }
    // 本机 / 内网直接拒，不拿去问用户：宿主反正会拒，问了反而像是可以放行。
    if (isPrivateHost(host)) {
      replyFetch(req.id, { status: "failed", reason: t("transcript.widget.fetchPrivate") });
      return;
    }
    // 应用：清单里没声明的直接拒；声明了但被用户在权限页关掉的也拒，并告诉
    // 应用页一声（应用上方提示「已被你关闭」，不然用户只看到应用莫名其妙坏了）。
    const a = appRef.current;
    const granted = redirectGranted.current.has(host);
    if (a && !granted && !a.declared.includes(host)) {
      replyFetch(req.id, { status: "failed", reason: t("host.apps.undeclaredDomain", { host }) });
      return;
    }
    if (a && !granted && !a.domains.includes(host)) {
      replyFetch(req.id, { status: "failed", reason: t("host.apps.permissionOff", { host }) });
      a.onBlocked?.(host);
      return;
    }
    const c = consentFor(host);
    if (c === "allowed") sendFetch(req);
    else if (c === "denied") replyFetch(req.id, { status: "failed", reason: t("transcript.widget.fetchDenied", { host }) });
    else {
      const list = waiting.current.get(host) ?? [];
      list.push(req);
      waiting.current.set(host, list);
      setAsking((prev) => (prev.includes(host) ? prev : [...prev, host]));
    }
  };

  /** riot.storage：只有应用有自己的存储；普通组件调用直接报错并说明。 */
  const handleStorage = (m: Record<string, unknown>) => {
    const id = Number(m.id);
    if (!Number.isFinite(id)) return;
    const reply = (r: { value?: unknown; error?: string }) => post({ type: "storage-result", id, ...r });
    const a = appRef.current;
    if (!a) {
      reply({ error: t("transcript.widget.storageNeedsApp") });
      return;
    }
    const key = typeof m.key === "string" ? m.key : "";
    const fail = (e: unknown) => reply({ error: String(e) });
    if (m.op === "all") appStorageGet(a.id).then((v) => reply({ value: v }), fail);
    else if (m.op === "get") appStorageGet(a.id).then((v) => reply({ value: v[key] ?? null }), fail);
    else if (m.op === "set") appStorageSet(a.id, key, m.value ?? null).then(() => reply({ value: null }), fail);
    else reply({ error: "unknown op" });
  };
  const handleStorageRef = useRef(handleStorage);
  handleStorageRef.current = handleStorage;

  /**
   * 网页版的 `riot.files.open`：没有宿主机的对话框，文件选择得由用户在 Riot
   * 自己的界面上点一下才打得开（浏览器只认本页面里的点击）。应用上方出一条，
   * 等用户点「选择文件」。
   */
  const [picking, setPicking] = useState<{ id: number; opts: OpenOptions } | null>(null);
  const pickingRef = useRef(picking);
  pickingRef.current = picking;

  /**
   * `riot.ai.complete` / `riot.notify` / `riot.files.*`：只有应用能用，而且
   * 清单里要声明对应的权限。这里只管转给宿主（能不能用由它判）和弹对话框；
   * 对话里的普通组件调用直接报错并说明。
   */
  const handleCall = (frame: HTMLIFrameElement, m: Record<string, unknown>) => {
    const id = Number(m.id);
    if (!Number.isFinite(id) || typeof m.op !== "string") return;
    const reply = (r: { value?: unknown; error?: string }) => post({ type: "call-result", id, ...r });
    const api = `riot.${m.op}`;
    const a = appRef.current;
    if (!a) {
      reply({ error: t("transcript.widget.needsApp", { api }) });
      return;
    }
    /** 失败：原因交回应用。是「这一项被你关了」的话告诉应用页一声，上方出一条。 */
    const fail = (key: AppUseKey) => (e: unknown) => {
      if (isHostError(e) && e.is("host.apps.permissionOffKey")) a.onBlockedKey?.(key);
      reply({ error: String(e) });
    };
    /**
     * 文件对话框只认用户刚在应用里点过（和 sendPrompt 同一道关，一次点击换
     * 一次）：脚本一加载就弹系统对话框，是在骗用户选文件。
     */
    const clicked = (): boolean => {
      if (document.activeElement !== frame) {
        reply({ error: t("transcript.widget.needsClick", { api }) });
        return false;
      }
      spendFocus(frame);
      return true;
    };
    switch (m.op) {
      case "ai.complete":
        // 参数是沙箱页发来的，形状不对由宿主拒（app_ai::prepare）；序列化不了的
        // 在 then 里抛，一样走 fail。
        Promise.resolve()
          .then(() => appAiComplete(a.id, (m.args ?? {}) as AppAiRequest))
          .then((text) => reply({ value: text }), fail("ai"));
        break;
      case "notify": {
        const args = (m.args ?? {}) as { title?: unknown; body?: unknown };
        const title = String(args.title ?? "").slice(0, 120);
        const body = String(args.body ?? "").slice(0, 500);
        // 先问宿主（声明、开关、频率），过了才发。标题前面带应用名。
        appUse(a.id, "notifications", title)
          .then(() => notify(`${a.name} · ${title}`, body))
          .then(() => reply({ value: null }), fail("notifications"));
        break;
      }
      case "files.open": {
        if (!clicked()) break;
        const opts = openOptions(m.args);
        if (host.nativePaths) {
          openOnDesktop(a.id, opts).then((files) => reply({ value: pickedValue(files, opts) }), fail("files"));
          break;
        }
        // 上一个还没选的作废（当成取消），只留最新这一个。
        const prev = pickingRef.current;
        if (prev) post({ type: "call-result", id: prev.id, value: null });
        setPicking({ id, opts });
        break;
      }
      case "menubar.set": {
        const args = (m.args ?? {}) as { title?: unknown; tooltip?: unknown };
        const title = String(args.title ?? "").trim();
        // 记下这个界面在菜单栏上放过东西：卸载时收走（见下面的 effect）。
        menubarApp.current = title ? a.id : null;
        appMenubarSet(a.id, title || null, String(args.tooltip ?? "")).then(() => reply({ value: null }), fail("menubar"));
        break;
      }
      case "menubar.clear":
        menubarApp.current = null;
        appMenubarSet(a.id, null).then(() => reply({ value: null }), fail("menubar"));
        break;
      case "files.save":
        if (!clicked()) break;
        Promise.resolve()
          .then(() => saveFile(a.id, m.args))
          .then((saved) => reply({ value: saved }), fail("files"));
        break;
      default:
        reply({ error: `unknown call: ${m.op}` });
    }
  };
  const handleCallRef = useRef(handleCall);
  handleCallRef.current = handleCall;

  /**
   * 这个界面在菜单栏上放了一项的话，是哪个应用的。界面卸载（离开应用页、关掉
   * 抽屉、重挂）时收走：那一项是界面设的，界面不在了没人再更新它，留着就是
   * 一个停住的数字。后台服务设的不归这里管（宿主按"谁设的谁收"分着记）。
   */
  const menubarApp = useRef<string | null>(null);
  useEffect(
    () => () => {
      const id = menubarApp.current;
      if (id) void appMenubarSet(id, null).catch(() => {});
    },
    [],
  );

  /** 网页版：用户在那一条上点了「选择文件」/「取消」。 */
  const finishPicking = (choose: boolean) => {
    const p = pickingRef.current;
    const a = appRef.current;
    setPicking(null);
    if (!p) return;
    const reply = (r: { value?: unknown; error?: string }) => post({ type: "call-result", id: p.id, ...r });
    if (!choose || !a) {
      reply({ value: null });
      return;
    }
    const input = document.createElement("input");
    input.type = "file";
    input.multiple = p.opts.multiple;
    if (p.opts.extensions.length) input.accept = p.opts.extensions.map((x) => `.${x}`).join(",");
    input.addEventListener("cancel", () => reply({ value: null }));
    input.addEventListener("change", () => {
      readInBrowser(a.id, Array.from(input.files ?? []), p.opts).then(
        (files) => reply({ value: pickedValue(files, p.opts) }),
        (e: unknown) => {
          if (isHostError(e) && e.is("host.apps.permissionOffKey")) a.onBlockedKey?.("files");
          reply({ error: String(e) });
        },
      );
    });
    input.click();
  };

  // 消息监听只在挂载时绑一次，经 ref 调最新的那份（文案跟着语言变）。
  const handleFetchRef = useRef(handleFetch);
  handleFetchRef.current = handleFetch;

  // 同意状态变了（这里点的，或别的组件里点的）：把等着的放行 / 拒掉。
  useEffect(() => {
    for (const [host, reqs] of waiting.current) {
      const c = consentFor(host);
      if (c === "ask") continue;
      waiting.current.delete(host);
      for (const req of reqs) {
        if (c === "allowed") sendFetch(req);
        else replyFetch(req.id, { status: "failed", reason: t("transcript.widget.fetchDenied", { host }) });
      }
    }
    setAsking((prev) => {
      const next = prev.filter((h) => consentFor(h) === "ask");
      return next.length === prev.length ? prev : next;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [consentVersion]);

  // 在不在屏幕上：滚出对话区、切到别的会话（祖先 display:none）都算不在。
  useEffect(() => {
    const frame = ref.current;
    if (!frame) return;
    const resume = () => {
      if (onScreen.current && !document.hidden && held.current) {
        const req = held.current;
        held.current = null;
        sendFetch(req);
      }
    };
    const io = new IntersectionObserver(([entry]) => {
      onScreen.current = entry?.isIntersecting ?? true;
      resume();
    });
    io.observe(frame);
    document.addEventListener("visibilitychange", resume);
    const pending = timers.current;
    return () => {
      io.disconnect();
      document.removeEventListener("visibilitychange", resume);
      for (const id of pending) window.clearTimeout(id);
      pending.clear();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const onMessage = (e: MessageEvent) => {
      const frame = ref.current;
      // 只认自己这个 iframe 发来的：对话里可能有好几个组件。
      if (!frame || e.source !== frame.contentWindow) return;
      const m = e.data as { riotWidget?: boolean; type?: string } & Record<string, unknown>;
      if (!m || m.riotWidget !== true) return;
      switch (m.type) {
        case "ready":
          post({
            type: "render",
            kind,
            source: sourceRef.current,
            vars: themeVars(),
            scheme: document.documentElement.dataset.theme ?? "dark",
          });
          break;
        case "height": {
          const h = Number(m.height);
          if (Number.isFinite(h)) setHeight(Math.min(MAX_H, Math.max(MIN_H, Math.ceil(h))));
          break;
        }
        case "mounted":
          setMounted(true);
          mountedRef.current?.();
          break;
        case "error": {
          const message = String(m.message ?? "").slice(0, 200);
          setError((prev) => prev ?? message);
          appRef.current?.onError?.(message);
          break;
        }
        case "prompt":
          if (typeof m.text === "string") acceptPrompt(frame, m.text);
          break;
        case "open":
          if (typeof m.url === "string" && /^https?:\/\//i.test(m.url)) acceptOpen(frame, m.url);
          break;
        case "storage":
          handleStorageRef.current(m);
          break;
        case "call":
          handleCallRef.current(frame, m);
          break;
        case "fetch": {
          const id = Number(m.id);
          if (!Number.isFinite(id) || typeof m.url !== "string") break;
          const headers: Record<string, string> = {};
          if (m.headers && typeof m.headers === "object") {
            for (const [k, v] of Object.entries(m.headers as Record<string, unknown>)) {
              if (typeof v === "string") headers[k] = v;
            }
          }
          handleFetchRef.current({ id, url: m.url, headers });
          break;
        }
      }
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
    // kind 不会变（变了是另一个组件），源码变化不重挂（见 sourceRef）。
  }, [kind]);

  /**
   * 组件要替用户发一句话。
   *
   * 组件是模型写的，而模型可能被网页、文件里的内容带偏 —— 不能让一段脚本
   * 加载完就自己替用户发消息。所以只认「用户刚在这个组件里点过」：点进
   * iframe 时焦点会落到它身上，脚本自己做不到这一点（跨源 iframe 不能在
   * 没有用户操作时抢焦点）。再加一道频率限制。
   *
   * 一次点击只换一次：放行之后把焦点从 iframe 上拿走（见 spendFocus）。
   */
  const acceptPrompt = (frame: HTMLIFrameElement, text: string) => {
    if (document.activeElement !== frame) return;
    const now = Date.now();
    if (now - lastPrompt.current < PROMPT_GAP_MS) return;
    lastPrompt.current = now;
    spendFocus(frame);
    // 应用不在对话里，没有"下一条消息"可发 —— 交给应用页（带着这句话去修改它）。
    if (appRef.current) appRef.current.onPrompt(text.trim());
    else emitWidgetPrompt(text.trim());
  };

  /**
   * 组件要用系统浏览器开一个网址。和 sendPrompt 同一道关：只认用户刚在
   * 组件里点过。不拦的话，脚本一加载就能带着数据（应用存的东西、取到的
   * 行情）去开任意网址 —— 那是绕过域名同意的外带通道，而且会接连弹浏览器。
   */
  const lastOpen = useRef(0);
  const acceptOpen = (frame: HTMLIFrameElement, url: string) => {
    if (document.activeElement !== frame) return;
    const now = Date.now();
    if (now - lastOpen.current < PROMPT_GAP_MS) return;
    lastOpen.current = now;
    spendFocus(frame);
    void openInBrowser(url).catch(() => {});
  };

  // 切主题：颜色 token 换了，发进去。组件不重挂，状态（滑块、输入）都还在。
  useEffect(() => {
    if (!mounted) return;
    post({ type: "theme", vars: themeVars(), scheme: theme satisfies Theme });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [theme]);

  return (
    <div
      className={["widget-body", hidden ? "widget-hidden" : "", fill ? "widget-fill" : ""].filter(Boolean).join(" ")}
      aria-hidden={hidden || undefined}
    >
      <iframe
        ref={ref}
        className={mounted ? "widget-frame ready" : "widget-frame"}
        src={src ?? frameUrl()}
        // 只给脚本。没有 allow-same-origin：不透明 origin，碰不到 Riot 的界面
        // 和存储；没有 allow-popups / allow-forms / allow-top-navigation。
        sandbox="allow-scripts"
        referrerPolicy="no-referrer"
        title={t("transcript.widget.title")}
        style={fill ? undefined : { height }}
      />
      {asking.length && !hidden && !app ? (
        <CardFoot
          icon="info"
          boxed
          label={t("transcript.widget.fetchAsk", { host: asking[0] ?? "" })}
          actions={
            <>
              <button type="button" className="run-btn" onClick={() => allowHost(asking[0] ?? "", false)}>
                {t("transcript.widget.fetchDeny")}
              </button>
              <button type="button" className="run-btn primary" onClick={() => allowHost(asking[0] ?? "", true)}>
                {t("transcript.widget.fetchAllow")}
              </button>
            </>
          }
        >
          {t("transcript.widget.fetchAsk", { host: asking[0] ?? "" })}
        </CardFoot>
      ) : null}
      {redirectAsk.length && !hidden && app ? (
        <CardFoot
          icon="info"
          boxed
          label={t("transcript.widget.appRedirectAsk", { host: redirectAsk[0] ?? "" })}
          actions={
            <>
              <button type="button" className="run-btn" onClick={() => answerRedirect(redirectAsk[0] ?? "", false)}>
                {t("transcript.widget.fetchDeny")}
              </button>
              <button type="button" className="run-btn primary" onClick={() => answerRedirect(redirectAsk[0] ?? "", true)}>
                {t("transcript.widget.fetchAllow")}
              </button>
            </>
          }
        >
          {t("transcript.widget.appRedirectAsk", { host: redirectAsk[0] ?? "" })}
        </CardFoot>
      ) : null}
      {picking && !hidden && app ? (
        <CardFoot
          icon="info"
          boxed
          label={t("transcript.widget.filePick")}
          actions={
            <>
              <button type="button" className="run-btn" onClick={() => finishPicking(false)}>
                {t("common.cancel")}
              </button>
              <button type="button" className="run-btn primary" onClick={() => finishPicking(true)}>
                {t("transcript.widget.fileChoose")}
              </button>
            </>
          }
        >
          {t("transcript.widget.filePick")}
        </CardFoot>
      ) : null}
      {error && !app?.onError ? <div className="widget-error">{t("transcript.widget.error", { message: error })}</div> : null}
    </div>
  );
}

/** `riot.files.open` 交回应用的值：取消是 null；单选给一个文件，多选给数组。 */
function pickedValue(files: PickedFile[] | null, opts: OpenOptions): PickedFile | PickedFile[] | null {
  if (files === null) return null;
  return opts.multiple ? files : (files[0] ?? null);
}

/** 组件还在写（围栏没闭合）时的占位：不把几百行源码刷一遍给用户看。 */
export function WidgetPending({ lines }: { lines: number }): ReactNode {
  const { t } = useT();
  return (
    <div className="widget-pending" role="status">
      <span className="run-dot" aria-hidden />
      {t("transcript.widget.pending", { n: lines })}
    </div>
  );
}
