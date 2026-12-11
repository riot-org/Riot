//! Markdown 文件预览。解析跑在 Worker（见 lib/markdown.worker.ts 的
//! 头注释：主线程在大表格解析后的 JIT 降速窗口里跑不动重解析），
//! 主线程只贴 HTML。
//!
//! 链接点击不需要本组件操心：预览面板容器的 onBodyClick 把本地相对
//! 链接按"当前文件所在目录"解析成新预览标签，window 级兜底把外部
//! 链接转交系统浏览器 —— 纯 HTML 输出正好落在这两层防线里。

import { useContext, useEffect, useMemo, useRef, useState } from "react";

import { readFileBytes } from "../bridge";
import { useT } from "../i18n";
import { joinRoot, looksAbsPath } from "../pathDisplay";
import { imageMimeOf } from "./FilePreview";
import { ProjectRootContext } from "./Markdown";
import { useSlideSettled } from "./SlidePanel";

/** 超过这个字节数截断渲染。整页 DOM 一次性挂几 MB 文本会卡渲染。 */
const RENDER_MAX = 1024 * 1024;

let worker: Worker | null = null;
let workerBroken = false;
let nextId = 1;
const pending = new Map<number, { resolve: (html: string) => void; reject: (e: Error) => void }>();

/** Worker 挂了（脚本加载失败 / 超时）就永久回退主线程，别反复撞墙。 */
function markWorkerBroken(reason: unknown) {
  if (workerBroken) return;
  workerBroken = true;
  console.warn("[markdown] Worker unavailable, falling back to main-thread rendering", reason);
  worker?.terminate();
  worker = null;
  // 在途的每一个都要拒掉：它们的 3 秒兜底一看表里没了就什么都不做，只清表
  // 的话这些 Promise 永远不结束，预览永远停在"正在渲染"、也走不到主线程回退。
  const waiting = [...pending.values()];
  pending.clear();
  for (const p of waiting) p.reject(new Error("worker unavailable"));
}

/** Worker 常驻单例：md 预览是高频操作，每次开一个 Worker 不值得。 */
function renderViaWorker(text: string): Promise<string> {
  if (!worker) {
    worker = new Worker(new URL("../lib/markdown.worker.ts", import.meta.url), {
      type: "module",
    });
    worker.onmessage = (e: MessageEvent<{ id: number; html: string }>) => {
      pending.get(e.data.id)?.resolve(e.data.html);
      pending.delete(e.data.id);
    };
    worker.onerror = (e) => markWorkerBroken(e.message || e);
  }
  const id = nextId++;
  return new Promise((resolve, reject) => {
    // 3 秒兜底：Worker 静默失败（模块加载被拦等）时不能让界面
    // 永远停在"正在渲染"。
    const timer = setTimeout(() => {
      if (pending.delete(id)) {
        reject(new Error("worker timeout"));
        markWorkerBroken("timeout");
      }
    }, 3000);
    pending.set(id, {
      resolve: (html) => {
        clearTimeout(timer);
        resolve(html);
      },
      reject: (e) => {
        clearTimeout(timer);
        reject(e);
      },
    });
    worker?.postMessage({ id, text });
  });
}

/** 主线程渲染。micromark 很轻（几十 KB、状态机解析），即使处在大表格
 *  解析后的 JIT 降速窗口里，也远好于 react-markdown 的全套管线。 */
async function renderOnMainThread(text: string): Promise<string> {
  const [{ micromark }, { gfm, gfmHtml }] = await Promise.all([
    import("micromark"),
    import("micromark-extension-gfm"),
  ]);
  try {
    return micromark(text, { extensions: [gfm()], htmlExtensions: [gfmHtml()] });
  } catch {
    const escaped = text
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;");
    return `<pre>${escaped}</pre>`;
  }
}

async function renderMarkdown(text: string): Promise<string> {
  if (!workerBroken) {
    try {
      return await renderViaWorker(text);
    } catch {
      /* 已标记 broken，走主线程 */
    }
  }
  return renderOnMainThread(text);
}

/** 文件所在目录（分隔符照原样）。 */
function dirOf(path: string): string {
  const i = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  return i > 0 ? path.slice(0, i) : path;
}

/** 文件名里真有孤立 `%` 时 decodeURIComponent 会抛 —— 那就按原样用。 */
function decodePath(s: string): string {
  try {
    return decodeURIComponent(s);
  } catch {
    return s;
  }
}

/**
 * 正文里的本地图片读进来换成 blob 地址。
 *
 * `[约束]` 不能把 src 原样留给 `<img>`：webview 不加载 `file://`，相对路径
 * 会按应用自己的 origin 解析 —— 文件预览里引用本地图片的 Markdown 一张都显示
 * 不出来。和对话里的图片（Markdown.tsx 的 MdImage）同一条路：经
 * `read_file_bytes` 读盘，同一道预览围栏。
 *
 * 相对路径先按 Markdown 的规矩，相对**文件所在目录**；找不到再相对**项目
 * 根**试一次 —— 对话里的路径按项目根解析，模型写进报告里的图片路径常常沿用
 * 那个习惯（`reports/x/assets/a.png` 而不是 `assets/a.png`）。
 *
 * 远程（http/https）的不碰：CSP 不放行远程图片，也不该借预览外传数据。
 * 返回清理函数，回收建过的 blob。
 */
export function loadLocalImages(body: Element, filePath: string, root: string): () => void {
  let alive = true;
  const urls: string[] = [];
  for (const img of Array.from(body.querySelectorAll("img"))) {
    // `[约束]` 原始路径记在节点上，之后每次都从它读，不看当前的 src。
    // 文件刷新后内容没变时，React 不会重贴同一段 HTML：节点还是上一轮换过的
    // 那些，src 已经是上一轮的 blob —— 而上一轮的清理刚把它回收。按 src 判断
    // 的话这一轮会把它们当"带协议的"跳过，整页图变成裂图（点刷新就坏）。
    const raw = img.dataset.localSrc ?? img.getAttribute("src") ?? "";
    img.dataset.localSrc = raw;
    // 带协议的（http、data、blob……）不碰；协议名至少两个字母，免得把
    // Windows 盘符 `C:/…` 当成协议。
    if (!raw || (/^[a-z][a-z0-9+.-]+:/i.test(raw) && !/^file:/i.test(raw))) continue;
    const rel = decodePath(raw.replace(/^file:\/\//i, "").replace(/[?#].*$/, ""));
    const mime = imageMimeOf(rel);
    if (!mime) continue;
    const tries = looksAbsPath(rel)
      ? [rel]
      : [joinRoot(dirOf(filePath), rel), ...(root ? [joinRoot(root, rel)] : [])];
    img.removeAttribute("src");
    void (async () => {
      for (const p of tries) {
        try {
          const bytes = await readFileBytes(p);
          if (!alive) return;
          const url = URL.createObjectURL(new Blob([bytes], { type: mime }));
          urls.push(url);
          img.src = url;
          return;
        } catch {
          // 下一个候选；都找不到就留着 alt，浏览器画成裂图加说明。
        }
      }
    })();
  }
  return () => {
    alive = false;
    for (const u of urls) URL.revokeObjectURL(u);
  };
}

export default function MarkdownView({ buf, path }: { buf: ArrayBuffer; path: string }) {
  const { t } = useT();
  const root = useContext(ProjectRootContext);
  /** 渲染好的一份。截断提示和 HTML 一起换 —— 分成两个 state 的话，重读
   *  时提示先跟着新字节翻转、正文还是旧的。null = 还没渲染出来。 */
  const [doc, setDoc] = useState<{ html: string; truncated: boolean } | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  // 解析在 Worker 里，抽屉滑着也照算；只有贴 HTML 这一步等抽屉停稳
  // （见 useSlideSettled）—— 长文档几千个节点的排版是主线程的活。
  const settled = useSlideSettled(rootRef);

  useEffect(() => {
    let stale = false;
    // 不先清空。文件被 agent 改了会原地重读（见 FilePreview 的
    // PreviewBody），清一下就是"正文整块消失 → 正在渲染 → 回来"，
    // 滚动位置跟着回顶。旧内容留到新的渲染好为止。
    const truncated = buf.byteLength > RENDER_MAX;
    const text = new TextDecoder("utf-8", { fatal: false }).decode(
      truncated ? buf.slice(0, RENDER_MAX) : buf,
    );
    void renderMarkdown(text).then((out) => {
      if (!stale) setDoc({ html: out, truncated });
    });
    return () => {
      stale = true;
    };
  }, [buf, path]);

  // `[约束]` 给 dangerouslySetInnerHTML 的对象跟着 doc 走，不能每次渲染新建。
  // React 19 比的是这个对象的**引用**、不是里面的字符串：新建一次就整段 innerHTML
  // 重贴一次 —— 切到别的文件再切回来、点刷新，父组件一重渲染，下面换好的图片全被
  // 冲回原始的相对路径，变成裂图（而换图的 effect 依赖没变，不会再跑）。
  const inner = useMemo(() => (doc ? { __html: doc.html } : null), [doc]);

  // 贴好 HTML 之后再换图：图片节点是 dangerouslySetInnerHTML 建的，换 doc 就整块重建。
  const ready = doc !== null && settled;
  useEffect(() => {
    if (!ready) return;
    const body = rootRef.current?.querySelector(".markdown-doc-body");
    if (!body) return;
    return loadLocalImages(body, path, root);
  }, [ready, doc, path, root]);

  return (
    <div ref={rootRef} className="markdown-doc">
      {doc?.truncated ? (
        <div className="code-view-note">{t("transcript.preview.tooLarge", { size: "1 MB" })}</div>
      ) : null}
      {doc === null || !settled ? (
        <div className="preview-panel-state">{t("transcript.preview.rendering")}</div>
      ) : (
        // micromark 默认转义原始 HTML（allowDangerousHtml 未开），
        // 输出里不会有文件自带的 <script> 之类，可直接贴。
        <div className="md markdown-doc-body" dangerouslySetInnerHTML={inner ?? { __html: "" }} />
      )}
    </div>
  );
}
