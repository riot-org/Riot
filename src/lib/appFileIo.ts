/**
 * `riot.files` 碰宿主和对话框的那一半（纯的部分在 lib/appFiles.ts）。
 */

import { appFileRead, appFileWrite, appUse, host, pickOpenPaths, pickSavePath } from "../bridge";
import { APP_FILE_MAX, type OpenOptions, type PickedFile, pickedFile, safeFileName, saveBytes, toBase64 } from "./appFiles";

/** 路径的最后一段（桌面版对话框给的是宿主机的路径，两种分隔符都可能）。 */
function baseName(path: string): string {
  return path.split(/[\\/]/).pop() ?? path;
}

/**
 * 桌面版：弹系统的打开对话框，读用户选中的文件。取消是 null。
 * 能不能用由宿主在读的时候判（`app_file_read`）。
 */
export async function openOnDesktop(appId: string, opts: OpenOptions): Promise<PickedFile[] | null> {
  const paths = await pickOpenPaths(opts.extensions, opts.multiple);
  if (!paths) return null;
  const out: PickedFile[] = [];
  for (const path of paths) {
    out.push(pickedFile(baseName(path), new Uint8Array(await appFileRead(appId, path)), opts.as));
  }
  return out;
}

/** 网页版：用户在浏览器的文件选择里选好了，读进来。先问宿主能不能用。 */
export async function readInBrowser(appId: string, files: File[], opts: OpenOptions): Promise<PickedFile[]> {
  const out: PickedFile[] = [];
  for (const f of files) {
    if (f.size > APP_FILE_MAX) throw new Error(`${f.name}: file too large (max ${APP_FILE_MAX / 1024 / 1024} MB)`);
    await appUse(appId, "files", f.name, "open");
    out.push(pickedFile(f.name, new Uint8Array(await f.arrayBuffer()), opts.as));
  }
  return out;
}

/**
 * 把应用给的内容存成文件。桌面版弹系统的保存对话框、宿主落盘；网页版交给
 * 浏览器下载。返回存了没有（用户取消是 false）。
 */
export async function saveFile(appId: string, args: unknown): Promise<boolean> {
  const a = (args && typeof args === "object" ? args : {}) as Record<string, unknown>;
  const name = safeFileName(a.name);
  const bytes = saveBytes(args);
  if (bytes.length > APP_FILE_MAX) throw new Error(`file too large (max ${APP_FILE_MAX / 1024 / 1024} MB)`);
  if (host.nativePaths) {
    const path = await pickSavePath(name);
    if (!path) return false;
    await appFileWrite(appId, path, toBase64(bytes));
    return true;
  }
  await appUse(appId, "files", name, "save");
  // 复制一份到独立的 ArrayBuffer：Blob 的类型不收 SharedArrayBuffer 背后的视图。
  const url = URL.createObjectURL(new Blob([bytes.slice().buffer]));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  window.setTimeout(() => URL.revokeObjectURL(url), 10_000);
  return true;
}
