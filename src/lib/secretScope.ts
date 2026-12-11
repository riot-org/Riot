/**
 * 机密值的「范围」：允许送到哪些地方。和 `crates/riot-protocol/src/secret.rs`
 * 同一套写法和校验规则 —— 界面先挡一道，宿主 / 内核保存时还会再校验一遍。
 *
 * - `*`               不限
 * - `web:app.a.com`   只这一个 host；`web:*.a.com` 含所有子域
 * - `process`         注入命令行
 * - `file:/abs/dir`   写进这个目录下的文件；`file:*` 任意文件
 * - `mcp:server-id`   交给这个 MCP 服务器；`mcp:*` 任意服务器
 */

const HOST_RE = /^[A-Za-z0-9.-]+$/;

/** 范围条目写得对不对。与 Rust 的 `valid_scope_entry` 一致。 */
export function validScopeEntry(entry: string): boolean {
  if (entry === "*" || entry === "process") return true;
  if (entry.startsWith("web:")) {
    let h = entry.slice(4);
    if (h.startsWith("*.")) h = h.slice(2);
    return h !== "" && HOST_RE.test(h) && !h.startsWith(".") && !h.endsWith(".");
  }
  if (entry.startsWith("file:")) {
    const p = entry.slice(5);
    return p === "*" || p.startsWith("/") || (p.length > 2 && p[1] === ":");
  }
  if (entry.startsWith("mcp:")) return entry.length > 4;
  return false;
}

/**
 * 用户手输的一条整理成范围条目：没写前缀、看着像域名的当网站。整理不出合法
 * 条目时返回 null。
 */
export function normalizeScopeInput(raw: string): string | null {
  const s = raw.trim();
  if (!s) return null;
  if (s === "*" || s === "process") return s;
  if (/^(web|file|mcp):/.test(s)) return validScopeEntry(s) ? s : null;
  // 粘进来的是完整网址：取 host。
  const url = /^https?:\/\/([^/?#:]+)/i.exec(s);
  const host = (url?.[1] ?? s).toLowerCase();
  const entry = `web:${host}`;
  return validScopeEntry(entry) ? entry : null;
}

export type ScopeKind = "any" | "web" | "process" | "file" | "mcp";

export function scopeKind(entry: string): ScopeKind {
  if (entry === "*") return "any";
  if (entry === "process") return "process";
  if (entry.startsWith("file:")) return "file";
  if (entry.startsWith("mcp:")) return "mcp";
  return "web";
}

/** 条目去掉前缀后的部分（给人看）。 */
export function scopeTarget(entry: string): string {
  const i = entry.indexOf(":");
  return i < 0 ? entry : entry.slice(i + 1);
}

/** 范围是不是「不限」（空也算：老数据没写范围）。 */
export function isUnbounded(scope: string[] | undefined): boolean {
  return !scope || scope.length === 0 || scope.includes("*");
}
