/**
 * 应用界面里的 `riot.files`（见 components/Widget.tsx 的 handleCall）：系统的
 * 文件对话框，用户选哪个给哪个。应用拿到的只有文件名和内容，拿不到路径。
 *
 * 两条路：
 *
 * - 桌面版：系统对话框选出路径，宿主读 / 写（`app_file_read` / `app_file_write`，
 *   能不能用、多大、写到哪由宿主判，见 src-tauri 的 app_files）。
 * - 网页版：没有宿主机的对话框，文件在用户这台设备上 —— 浏览器自己的文件
 *   选择和下载，不经宿主；动手之前问宿主一声（`app_use`），用了记进活动记录。
 *
 * 这里只放纯的部分：参数怎么收、内容怎么编码。碰宿主和对话框的在
 * lib/appFileIo.ts，弹对话框的时机（只认用户刚点过）在 Widget.tsx。
 */

/** 一个文件最多多大（和宿主 app_files::MAX_BYTES 一致；网页版在这里挡）。 */
export const APP_FILE_MAX = 20 * 1024 * 1024;

/** `riot.files.open` 的参数，沙箱页的桥接已经收过一遍；这里不信它，再收。 */
export interface OpenOptions {
  /** 扩展名，不带点、小写。空 = 不限。 */
  extensions: string[];
  multiple: boolean;
  as: "text" | "base64";
}

/** 交给应用的一个文件。 */
export interface PickedFile {
  name: string;
  size: number;
  text?: string;
  base64?: string;
}

/** `[".CSV", "json", "*.txt", "image/png"]` → `["csv", "json", "txt"]`。认不出的丢掉。 */
export function normalizeExtensions(accept: unknown): string[] {
  if (!Array.isArray(accept)) return [];
  const out: string[] = [];
  for (const raw of accept) {
    if (typeof raw !== "string") continue;
    const ext = raw.trim().toLowerCase().replace(/^\*?\./, "");
    if (/^[a-z0-9]{1,12}$/.test(ext) && !out.includes(ext)) out.push(ext);
  }
  return out.slice(0, 30);
}

export function openOptions(args: unknown): OpenOptions {
  const a = (args && typeof args === "object" ? args : {}) as Record<string, unknown>;
  return {
    extensions: normalizeExtensions(a.accept),
    multiple: a.multiple === true,
    as: a.as === "base64" ? "base64" : "text",
  };
}

/**
 * 应用建议的文件名 → 能放进保存对话框的名字：只留最后一段，去掉路径分隔符和
 * 各平台不许用的字符。应用给的是 `../../.zshrc` 这种，出来的也只是个名字 ——
 * 存到哪由用户在对话框里定。
 */
export function safeFileName(name: unknown): string {
  const base = (typeof name === "string" ? name : "").split(/[\\/]/).pop() ?? "";
  // eslint-disable-next-line no-control-regex
  const clean = base.replace(/[\u0000-\u001f<>:"|?*]+/g, " ").replace(/^\.+/, "").trim();
  return clean.slice(0, 120) || "untitled.txt";
}

/** 字节 → base64。分块拼：`String.fromCharCode(...大数组)` 会爆栈。 */
export function toBase64(bytes: Uint8Array): string {
  let s = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    s += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
  }
  return btoa(s);
}

/** base64 → 字节。不是合法的 base64 抛错。 */
export function fromBase64(b64: string): Uint8Array {
  const s = atob(b64.replace(/\s+/g, ""));
  const out = new Uint8Array(s.length);
  for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
  return out;
}

/** `riot.files.save` 的内容：`{ text }` 或 `{ base64 }` → 字节。 */
export function saveBytes(args: unknown): Uint8Array {
  const a = (args && typeof args === "object" ? args : {}) as Record<string, unknown>;
  if (typeof a.base64 === "string") return fromBase64(a.base64);
  return new TextEncoder().encode(typeof a.text === "string" ? a.text : "");
}

/** 一个文件的名字和内容 → 交给应用的那个对象。 */
export function pickedFile(name: string, bytes: Uint8Array, as: OpenOptions["as"]): PickedFile {
  return as === "base64"
    ? { name, size: bytes.length, base64: toBase64(bytes) }
    : { name, size: bytes.length, text: new TextDecoder().decode(bytes) };
}
