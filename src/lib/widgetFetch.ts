/**
 * 组件 `riot.fetch` 的域名同意（components/Widget.tsx 用）。
 *
 * 组件是模型写的代码，它要连哪个域名得用户先点头。同意按**域名**记、
 * 落盘（同一个行情接口每次打开会话都问一遍没意义）；拒绝只记在这次运行
 * 里 —— 点错了重开 Riot 就能再选。
 */

import { useSyncExternalStore } from "react";

const ALLOWED_KEY = "riot.widgetFetch.allowed";
/** 最多记多少个域名。封个顶，免得无限长。 */
const ALLOWED_MAX = 200;

function load(): string[] {
  try {
    const raw = localStorage.getItem(ALLOWED_KEY);
    const v: unknown = raw ? JSON.parse(raw) : [];
    return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
  } catch {
    return [];
  }
}

let allowed = new Set(load());
const denied = new Set<string>();
const subs = new Set<() => void>();
let version = 0;

function changed() {
  version++;
  for (const f of subs) f();
}

export type Consent = "allowed" | "denied" | "ask";

export function consentOf(host: string): Consent {
  if (allowed.has(host)) return "allowed";
  if (denied.has(host)) return "denied";
  return "ask";
}

export function decideHost(host: string, allow: boolean): void {
  if (allow) {
    denied.delete(host);
    allowed = new Set([...allowed].filter((h) => h !== host).concat(host).slice(-ALLOWED_MAX));
    try {
      localStorage.setItem(ALLOWED_KEY, JSON.stringify([...allowed]));
    } catch {
      // 存不下就只在这次运行里生效。
    }
  } else {
    denied.add(host);
  }
  changed();
}

/** 同意状态变了就重渲染（别的组件里点了允许，这边排着的请求也该放行）。 */
export function useWidgetFetchConsent(): number {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => version,
    () => version,
  );
}

/** `riot.fetch` 的地址 → 域名。不是 http(s) 返回 null。 */
export function hostOf(url: string): string | null {
  try {
    const u = new URL(url);
    return u.protocol === "http:" || u.protocol === "https:" ? u.hostname.toLowerCase() : null;
  } catch {
    return null;
  }
}

/**
 * 本机 / 局域网地址。和宿主 widget_fetch.rs 的 `check_url` 同一套字面判断
 * —— 宿主那道才是关；这里提前拦，免得拿一个注定会被拒的地址去问用户。
 */
export function isPrivateHost(host: string): boolean {
  const h = host.toLowerCase().replace(/\.$/, "").replace(/^\[|\]$/g, "");
  if (h === "localhost" || h.endsWith(".localhost") || h.endsWith(".local")) return true;
  const v4 = /^(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(h);
  if (v4) {
    const [a, b, c] = [Number(v4[1]), Number(v4[2]), Number(v4[3])];
    return (
      a === 0 ||
      a === 10 ||
      a === 127 ||
      a >= 224 ||
      (a === 169 && b === 254) ||
      (a === 172 && b >= 16 && b <= 31) ||
      (a === 192 && b === 168) ||
      (a === 192 && b === 0 && c === 0) ||
      // 198.18/15 不拦：代理 fake-ip 段，见宿主 widget_fetch.rs 的 is_public。
      (a === 100 && b >= 64 && b <= 127)
    );
  }
  if (h.includes(":")) {
    return (
      h === "::1" ||
      h === "::" ||
      /^f[cd]/.test(h) ||
      /^fe[89ab]/.test(h) ||
      /^ff/.test(h) ||
      h.startsWith("::ffff:") ||
      h.startsWith("64:ff9b::") ||
      // ::a.b.c.d 或 URL 规范化后的 ::7f00:1 —— 前 96 位全零装着一个 v4。
      /^::[0-9a-f]{1,4}(:[0-9a-f]{1,4}|\.\d)/.test(h)
    );
  }
  // 域名解析到哪儿这里看不见，由宿主那道（widget_fetch.rs 的 PublicOnly）管。
  return false;
}
