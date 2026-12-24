//! 应用内文件预览：Office / PDF / 图片 / 文本 / 压缩包在右侧抽屉里直接看。
//!
//! 做成抽屉而不是弹窗（Codex 同款）：预览常常是拿着文档和对话对照着看
//! 的。多文件各占一个工作台标签（标签栏在抽屉顶部，见 Workbench）——
//! 模型交付一批文档时挨个点开，像浏览器一样切着看，不用看一个关一个。
//!
//! 渲染交给 @file-viewer —— 全部在 webview 本地解析（Worker / WASM 自托管），
//! 文件不出机器。字节由宿主的 `read_file_bytes` 命令读进来：不开 Tauri 的
//! asset protocol，webview 依旧只有"经命令授权"这一条文件访问路径。
//! 音视频例外：不整份读进来，由播放器按范围边播边读（见 bridge 的 mediaUrl），
//! 地址同样要经命令领。
//!
//! 样式走宿主接管（styleIsolation: none）：viewer 渲染在普通 DOM 里，
//! styles.css 可以压它的任何内置样式 —— 深浅皮的硬编码、边距、残留
//! 控件都在那边收拾，不 fork 上游。
//!
//! `openFilePreview()` 是模块级入口。文件在聊天引用、改动列表、Markdown
//! 链接好几处出现，逐层穿 props 会弄脏一串中间组件 —— App 订阅这里的
//! 请求去开抽屉，各处一行调用。

import { lazy, Suspense, useContext, useEffect, useRef, useState } from "react";

import { mediaUrl, openPath, readFileBytes, revealInFinder } from "../bridge";
import { requestLineJump } from "../lib/editorJump";
import { useTimedFlag } from "../hooks/useTimedFlag";
import { type Locale, useT } from "../i18n";
import { basename, looksAbsPath, parentOf, relativeTo, tildify } from "../pathDisplay";
import { Resizer } from "./chrome";
// CodeView 组件本身很小可以直接进主 bundle；编辑器（CodeMirror）
// 在它内部按需加载。
import CodeView, { CODE_EXTS } from "./CodeView";
import { FileTree, type TreeTarget } from "./FileTree";
import { ProjectRootContext } from "./Markdown";
// Markdown 用聊天同款 react-markdown（本来就在主 bundle）。
// 为什么不用 file-viewer 的 md 管线：见 MarkdownView 头注释。
import MarkdownView from "./MarkdownView";
import { AudioPlayer } from "./AudioPlayer";
import { ShotViewer } from "./ToolCard";
import { fileUrlOf, openInPanelBrowser } from "../lib/linkIntent";
import { revealInFileManagerLabel } from "../lib/platform";

// 预览器和它的 renderer 管线只在第一次打开预览时加载，
// 启动 bundle 不背这份体积。
const Viewer = lazy(() =>
  import("@file-viewer/react").then((m) => ({ default: m.FileViewer })),
);

/**
 * viewer 配置。`[约束]` 必须是模块级常量：React 包对 options 按**引用**
 * 比较，新引用 = 配置变了 = 重新加载文档。写成内联字面量的话，拖抽屉
 * 宽度导致的每一帧重渲染都会让 PDF 从头解析一遍 —— 表现为"拖着拖着
 * 变成加载中"。引用稳定后，容器尺寸变化由渲染器内部的 ResizeObserver
 * 接手（resize: always），才是"拖多宽内容跟多宽"的实时缩放。
 */
const VIEWER_OPTIONS = {
  // 固定浅色：文档天然是白纸（Quick Look 同款）。深色皮各管线底色
  // 硬编码不一，追着对齐不值得。
  theme: "light",
  // 宿主接管样式：渲染进普通 DOM，styles.css 压内置样式的边距、残留
  // 控件。代价（Riot 全局控件样式渗入）在 styles.css 里就地中和。
  styleIsolation: "none",
  // 只显示内容。翻页用滚动，搜索、打印走头部的"系统应用打开"。
  toolbar: false,
  // `[约束]` 不传全局 fit。fit 是对**所有**渲染器的一刀切指令 ——
  // fit-width 会把几十列的 Excel 整表压进面板宽，列全挤成竖条。
  // 各管线的默认首屏已经是各自的最佳形态：表格原始尺寸 + 横向滚动，
  // PDF 默认贴宽并跟随容器（fork 源码确认），docx 的贴宽预留量和
  // PDF 的一样在 fork 里归零（file-viewer 仓库的 Riot 定制 commit）。
  pdf: { toolbar: false, navigation: false },
  // 拖表头边界调列宽 / 行高。库默认关闭（保持它的历史行为），
  // 但看宽表时把挤住的列拉开是刚需。
  // worker: true —— 不用它的"小文件主线程解析"快捷路径：WKWebView 里
  // 先渲染过 pptx/docx 之后，主线程的同步表格解析会冻结（sheetjs 的
  // read() 悬死，探针钉死过），真 Worker 的干净线程环境没这个问题。
  spreadsheet: { worker: true, resizableColumns: true, resizableRows: true },
} as const;

/**
 * 渲染库的界面语言跟 Riot 的走。它内置 zh-CN / en-US / ja-JP / de-DE：
 * 繁体落到简体、韩文落到英文。每种语言只造一份 options 对象 —— 引用
 * 稳定的约束（见上）要求不能每次渲染都 spread 一个新对象。
 */
const VIEWER_OPTIONS_BY_LOCALE = new Map<Locale, typeof VIEWER_OPTIONS & { locale: string }>();
function viewerOptions(locale: Locale) {
  let o = VIEWER_OPTIONS_BY_LOCALE.get(locale);
  if (!o) {
    const viewerLocale =
      locale === "zh-TW" ? "zh-CN" : locale === "ko-KR" ? "en-US" : locale;
    o = { ...VIEWER_OPTIONS, locale: viewerLocale };
    VIEWER_OPTIONS_BY_LOCALE.set(locale, o);
  }
  return o;
}

/**
 * 走 @file-viewer 渲染的扩展名 —— 有意收窄的白名单，不是渲染库的
 * 能力边界。库还认得 100+ 种格式，但只有验证过体验的才放进来；名单外
 * 的文件不进这条管线：明确的二进制访达定位，其余按纯文本嗅探（见
 * BINARY_EXTS），好过一个半糟的预览。要扩类型往这里加。
 * md 不在这里：走 Riot 自制的 MarkdownView（原因见那个文件的头注释）。
 */
const PREVIEWABLE_EXTS = new Set(["pdf", "docx", "xlsx", "csv", "pptx"]);

/** Markdown：进预览抽屉，但渲染走聊天同款 react-markdown。 */
const MD_EXTS = new Set(["md", "markdown"]);

/** 图片：从聊天里点（引用、链接）不进预览抽屉，全屏放大，和聊天区附图
 *  同一个查看器；从文件树点（[`openInEditor`]）进标签，在编辑区里内嵌显示。 */
const IMAGE_EXTS = new Set(["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp"]);

/**
 * 默认开源码、头部能切到渲染预览的扩展名（VS Code 同款：md 的"打开预览"，
 * svg 源码 ↔ 图片）。预览在编辑区原地换，不另开标签。
 */
const SOURCE_PREVIEW_EXTS = new Set(["md", "markdown", "svg"]);

/** 网页：编辑区里是源码，头部多一个"在内置浏览器打开"看渲染效果。 */
const HTML_EXTS = new Set(["html", "htm", "xhtml"]);

/**
 * 一眼就知道是二进制的扩展名：不读、不嗅探，直接访达定位。读一个
 * 30 MB 的压缩包只为了确认它不是文本，不值。名单外的未知扩展名
 * （`.env`、`Makefile`、`.lock`、没有扩展名的脚本）读进来嗅探：像文本
 * 就按纯文本显示，不像就访达定位。
 */
const BINARY_EXTS = new Set([
  "zip", "gz", "tgz", "tar", "bz2", "xz", "zst", "7z", "rar", "jar", "war",
  "dmg", "pkg", "iso", "exe", "msi", "dll", "so", "dylib", "o", "a", "lib",
  "class", "pyc", "pyo", "wasm", "node", "bin", "dat", "db", "sqlite", "sqlite3",
  "mp3", "mp4", "m4a", "m4v", "mov", "avi", "mkv", "webm", "wav", "flac", "ogg", "aac",
  "ttf", "otf", "woff", "woff2", "eot", "ico", "icns", "psd", "ai", "sketch", "fig",
  "doc", "xls", "ppt", "numbers", "pages", "key", "heic", "tif", "tiff",
]);

/** 嗅探前多少字节。控制字符只要出现在开头一段就够判了。 */
const SNIFF_BYTES = 8192;

/**
 * 像不像文本：开头一段里没有 NUL 就算。UTF-16 带 BOM 的文件会误判成
 * 二进制（BOM 后的每个 ASCII 字符都跟着一个 0x00）—— 这类文件在代码
 * 仓库里少见，误判的结局也只是多点一次"系统应用打开"。
 */
function looksLikeText(buf: ArrayBuffer): boolean {
  const bytes = new Uint8Array(buf, 0, Math.min(buf.byteLength, SNIFF_BYTES));
  return !bytes.includes(0);
}

/**
 * 两段字节一模一样吗。重读之后拿它判"这个文件其实没被动过"。
 *
 * 逐字节比看着笨，但它省下的是整条渲染管线：高亮、Worker、文档解析。
 * 一兆的文件比一遍是毫秒级，而且只发生在用户正看着的那一个标签上。
 */
function sameBytes(a: ArrayBuffer, b: ArrayBuffer): boolean {
  if (a.byteLength !== b.byteLength) return false;
  const x = new Uint8Array(a);
  const y = new Uint8Array(b);
  for (let i = 0; i < x.length; i++) {
    if (x[i] !== y[i]) return false;
  }
  return true;
}

const IMAGE_MIME: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  svg: "image/svg+xml",
  bmp: "image/bmp",
};

/**
 * 按扩展名给出图片的 MIME；不是界面认得的图片类型就 undefined。
 * 和 [`IMAGE_EXTS`] 同一份名单 —— 聊天正文里的 `![](路径)` 用它判断
 * "这能不能当图贴出来"，判不出的退回成文件链接。
 */
export function imageMimeOf(path: string): string | undefined {
  return IMAGE_MIME[extOf(path)];
}

/**
 * 能在聊天正文里直接播放的视频（`![](demo.mp4)`）。只收 WebView 自己
 * 解得开的容器；mkv / avi 之类给了也放不出来，还是按文件链接走。
 */
const VIDEO_MIME: Record<string, string> = {
  mp4: "video/mp4",
  m4v: "video/mp4",
  mov: "video/quicktime",
  webm: "video/webm",
  ogv: "video/ogg",
};

export function videoMimeOf(path: string): string | undefined {
  return VIDEO_MIME[extOf(path)];
}

/**
 * 能在聊天正文里直接播放的音频（`![](a.mp3)` 或 `[a.mp3](a.mp3)`）。
 * 同样只收 WebView 自己解得开的格式。
 */
const AUDIO_MIME: Record<string, string> = {
  mp3: "audio/mpeg",
  m4a: "audio/mp4",
  aac: "audio/aac",
  wav: "audio/wav",
  ogg: "audio/ogg",
  oga: "audio/ogg",
  opus: "audio/ogg",
  flac: "audio/flac",
};

export function audioMimeOf(path: string): string | undefined {
  return AUDIO_MIME[extOf(path)];
}

function extOf(path: string): string {
  const name = basename(path);
  const dot = name.lastIndexOf(".");
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
}

let listener: ((path: string) => void) | null = null;
let imageListener: ((path: string) => void) | null = null;

/** `openFilePreview` 把文件送去了哪条路。 */
export type PreviewRoute = "preview" | "image" | "reveal";

/**
 * 打开一个文件。传绝对路径。按类型分流：白名单文档和代码进预览
 * 抽屉（代码走自制高亮视图），音视频进抽屉播放，图片开全屏查看，明确的二进制访达定位，
 * 剩下的未知类型先读进来嗅探：像文本进抽屉，不像也访达定位（见
 * [`sniffThenOpen`]）—— 调用方（聊天
 * 引用、改动列表、Markdown 链接、文档互链、文件树）不用各自判断。
 * 返回走了哪条路，文件树据此决定要不要把树钉住。嗅探的那条要等读完才知道
 * 结果，先按"preview"报 —— 最坏是树多钉了一次。
 */
export function openFilePreview(path: string): PreviewRoute {
  const ext = extOf(path);
  if (IMAGE_EXTS.has(ext)) {
    imageListener?.(path);
    return "image";
  }
  // WebView 放得了的音视频进标签直接播（mp4 / mp3 这些也在 BINARY_EXTS
  // 里，所以要排在它前面）；mkv / avi 之类放不了的照旧访达定位。
  if (VIDEO_MIME[ext] || AUDIO_MIME[ext]) {
    listener?.(path);
    return "preview";
  }
  if (BINARY_EXTS.has(ext)) {
    void revealInFinder(path);
    return "reveal";
  }
  if (PREVIEWABLE_EXTS.has(ext) || MD_EXTS.has(ext) || CODE_EXTS.has(ext)) {
    listener?.(path);
    return "preview";
  }
  void sniffThenOpen(path);
  return "preview";
}

/**
 * 从文件树打开：和 [`openFilePreview`] 一样分流，只是图片（含 svg）也进
 * 标签，在编辑区里内嵌看 —— 树是"编辑器"的入口，点一张图就弹全屏遮住
 * 树和对话不对劲（VS Code 同款）。聊天里点图片仍走弹窗。
 */
export function openInEditor(path: string, line?: number): PreviewRoute {
  if (line !== undefined) requestLineJump(path, line);
  if (IMAGE_EXTS.has(extOf(path))) {
    listener?.(path);
    return "preview";
  }
  return openFilePreview(path);
}

/**
 * 名单外的扩展名先嗅探再决定：像文本才开预览标签，不像就在文件夹中
 * 显示 —— 预览不了的文件开一个只写着"二进制文件"的标签，用户还得
 * 自己再点一下、再关掉标签。读不到（路径不存在、越界）照样开标签，
 * 让面板把真实的错误说出来。
 */
async function sniffThenOpen(path: string) {
  let text = true;
  try {
    text = looksLikeText(await readFileBytes(path));
  } catch {
    // 交给面板报错。
  }
  if (text) listener?.(path);
  else void revealInFinder(path).catch(() => listener?.(path));
}

/**
 * 磁盘图片的全屏查看。App 顶层挂一次。字节走 read_file_bytes 转
 * blob URL —— 不复用 read_image（那是给附件发送用的，带大小上限
 * 和类型白名单，svg 就不在里面）。
 */
export function ImageLightboxHost() {
  const [path, setPath] = useState<string | null>(null);
  const [src, setSrc] = useState<string | null>(null);

  useEffect(() => {
    imageListener = setPath;
    return () => {
      imageListener = null;
    };
  }, []);

  useEffect(() => {
    if (!path) {
      setSrc(null);
      return;
    }
    let stale = false;
    let url: string | null = null;
    readFileBytes(path).then(
      (buf) => {
        if (stale) return;
        url = URL.createObjectURL(
          new Blob([buf], { type: IMAGE_MIME[extOf(path)] ?? "application/octet-stream" }),
        );
        setSrc(url);
      },
      () => {
        // 读不到（超限 / 已删除）退到访达定位，点击不能悄无声息。
        if (!stale) {
          setPath(null);
          void revealInFinder(path);
        }
      },
    );
    return () => {
      stale = true;
      if (url) URL.revokeObjectURL(url);
    };
  }, [path]);

  if (!path || !src) return null;
  return <ShotViewer src={src} alt={basename(path)} onClose={() => setPath(null)} />;
}

/** App 订阅预览请求（用来把右侧抽屉切到预览）。返回退订函数。 */
export function subscribeFilePreview(cb: (path: string) => void): () => void {
  listener = cb;
  return () => {
    if (listener === cb) listener = null;
  };
}

/** 文件树栏的宽度：持久化键、默认与上下限。上限按面板宽的比例在拖时算。 */
const TREE_W_KEY = "riot.layout.tree";
const TREE_W = { def: 220, min: 150 } as const;

function loadTreeW(): number {
  const v = Number(localStorage.getItem(TREE_W_KEY));
  return Number.isFinite(v) && v >= TREE_W.min ? v : TREE_W.def;
}

/**
 * 右侧抽屉里的预览面板：项目文件树（见 FileTree）在左、当前文件（操作行
 * + 渲染区）在右，两列并排。"文件"标签（active 为 null）时右边是一句
 * 占位。
 *
 * 标签属于抽屉顶部的统一标签栏（见 Workbench）—— 每个文件是一个顶层
 * 工作台标签，和浏览器 / Git 改动平级。这里不再自带标签行，但仍然
 * 一次性挂着**全部**打开的文件（见下方保活注释），visible 只控 display：
 * 切去别的标签（哪怕是浏览器）再切回来，渲染器和滚动位置都在原地。
 *
 * 树只有这一份实例，展开状态、滚动位置在两种标签之间共用。
 */
export function FilePreviewPanel({
  sessionId,
  paths,
  active,
  visible,
  tree,
  onToggleTree,
  refreshKey,
  onOpen,
  onTreeContextMenu,
  onPickFromDisk,
  filterFocus,
}: {
  sessionId: string;
  /** 打开着的所有文件（绝对路径），即标签顺序。 */
  paths: string[];
  /** 正在看（或上次看）的那个。在 paths 里；null = 激活的是"文件"标签。 */
  active: string | null;
  /** 激活的工作台标签是不是预览 / 文件。不是的话整个面板 display:none 保活。 */
  visible: boolean;
  /** 预览文件时显不显示树栏（"文件"标签下不看这个，总显示）。 */
  tree: boolean;
  onToggleTree: () => void;
  /**
   * 递增一次就重新读一遍磁盘：树重列已展开的目录，正在看的那个标签
   * 重新读字节。外层在编辑落盘、轮次结束、回退时推 —— 跑轮当中改完
   * 的文件，开着的预览必须跟着换成新内容。
   */
  refreshKey: number;
  /** 树里点了一个文件。 */
  onOpen: (abs: string, line?: number) => void;
  onTreeContextMenu: (e: React.MouseEvent, target: TreeTarget) => void;
  /** 树栏里"从磁盘打开"（系统选择框，能选项目外的文件）。 */
  onPickFromDisk: () => void;
  /** 变一次就把焦点放进树的筛选框（⌘P）。 */
  filterFocus: number;
}) {
  const { t } = useT();
  const [openErr, flashOpenErr] = useTimedFlag(false, 2000);
  const root = useContext(ProjectRootContext);
  const [treeW, setTreeW] = useState(loadTreeW);
  const panelRef = useRef<HTMLDivElement>(null);
  const dragFrom = useRef(0);
  const dragLive = useRef(0);
  /**
   * 手动刷新的次数，叠到 refreshKey 上往下传。自动重读覆盖不到的情况
   * （Riot 在前台时后台进程改了文件）靠它兜底。两个数都只增不减，和也
   * 只增不减，每点一次就是一版新的 rev。
   */
  const [manualRev, setManualRev] = useState(0);
  /** 点了之后图标转一圈（回包通常比动画快，转完就算刷完）。 */
  const [spin, setSpin] = useState(0);
  const rev = refreshKey + manualRev;
  /** md / svg 里切到了预览的那些（按路径记，切标签回来还是那个态）。
   *  默认不在 = 源码。 */
  const [previewing, setPreviewing] = useState<ReadonlySet<string>>(() => new Set());
  const canPreview = active !== null && SOURCE_PREVIEW_EXTS.has(extOf(active));
  const activePreviewing = active !== null && previewing.has(active);
  const isHtml = active !== null && HTML_EXTS.has(extOf(active));
  /** 开进内置浏览器（已经开着同一地址就切过去并刷新，见 planPanelOpen）。
   *  没有浏览器面板可用时退到系统应用打开。 */
  const openInBrowserPanel = () => {
    if (!active) return;
    if (!openInPanelBrowser(fileUrlOf(active))) sysOpen();
  };
  const togglePreview = () => {
    if (!active) return;
    setPreviewing((prev) => {
      const next = new Set(prev);
      if (next.has(active)) next.delete(active);
      else next.add(active);
      return next;
    });
  };

  const sysOpen = () => {
    if (active) openPath(active).catch(() => flashOpenErr(true));
  };

  /** 树和正文同一级并排，不浮在正文上 —— 盖住的那一截正好是每行的开头。
   *  代价是开合树时正文跟着重排（渲染器的 ResizeObserver 接得住）。 */
  const showTree = active === null || tree;

  return (
    <div
      ref={panelRef}
      className="preview-panel"
      style={visible ? undefined : { display: "none" }}
    >
      {/* 头部横跨整个面板（Codex 同款），树栏从头部下方开始。树开关在
          最左 —— 正好压在它管的那一栏上方；作用于当前文件的按钮贴右缘。 */}
      {active ? (
        <div className="preview-panel-head">
          <button
            type="button"
            className={tree ? "icon on" : "icon"}
            onClick={onToggleTree}
            title={tree ? t("panels.filePreview.hideTree") : t("panels.filePreview.showTree")}
            aria-pressed={tree}
          >
            <TreeIcon />
          </button>
          <PathCrumbs path={active} root={root} />
          <span className="preview-panel-spacer" />
          {openErr ? (
            <span className="preview-panel-err" role="status">
              {t("panels.filePreview.openFailed")}
            </span>
          ) : null}
          {isHtml ? (
            <button
              type="button"
              className="icon"
              onClick={openInBrowserPanel}
              title={t("panels.filePreview.openInBrowser")}
              aria-label={t("panels.filePreview.openInBrowser")}
            >
              <GlobeIcon />
            </button>
          ) : null}
          {canPreview ? (
            <button
              type="button"
              className={activePreviewing ? "icon on" : "icon"}
              onClick={togglePreview}
              title={
                activePreviewing
                  ? t("panels.filePreview.showSource")
                  : t("panels.filePreview.showPreview")
              }
              aria-label={
                activePreviewing
                  ? t("panels.filePreview.showSource")
                  : t("panels.filePreview.showPreview")
              }
              aria-pressed={activePreviewing}
            >
              <PreviewIcon />
            </button>
          ) : null}
          <button
            type="button"
            className="icon"
            onClick={() => {
              setManualRev((n) => n + 1);
              setSpin((n) => n + 1);
            }}
            title={t("panels.filePreview.refresh")}
            aria-label={t("panels.filePreview.refresh")}
          >
            {/* key 变一次就重挂一次 svg，转圈动画从头播。 */}
            <RefreshIcon key={spin} spinning={spin > 0} />
          </button>
          <button
            type="button"
            className="icon"
            onClick={sysOpen}
            title={t("common.openInSystemApp")}
          >
            <LaunchIcon />
          </button>
          <button
            type="button"
            className="icon"
            onClick={() => void revealInFinder(active)}
            title={revealInFileManagerLabel()}
          >
            <RevealIcon />
          </button>
        </div>
      ) : null}

      <div className="preview-split">
        {showTree ? (
          <div className="file-tree-overlay" style={{ width: treeW }}>
            <div className="file-tree-col">
              <FileTree
                sessionId={sessionId}
                root={root}
                selected={active}
                refreshKey={rev}
                onOpen={onOpen}
                onContextMenu={onTreeContextMenu}
                onPickFromDisk={onPickFromDisk}
                filterFocus={filterFocus}
              />
            </div>
            <Resizer
              axis="x"
              onStart={() => {
                dragFrom.current = treeW;
                dragLive.current = treeW;
              }}
              onDelta={(d) => {
                // 拖的是树栏的右缘：往右（正位移）变宽。最多占面板六成，
                // 右边总得给正文留一截。
                const max = Math.max(
                  TREE_W.min,
                  (panelRef.current?.clientWidth ?? 600) * 0.6,
                );
                const w = Math.min(Math.max(dragFrom.current + d, TREE_W.min), max);
                dragLive.current = w;
                setTreeW(w);
              }}
              onEnd={() =>
                localStorage.setItem(TREE_W_KEY, String(Math.round(dragLive.current)))
              }
              onReset={() => {
                setTreeW(TREE_W.def);
                localStorage.setItem(TREE_W_KEY, String(TREE_W.def));
              }}
            />
          </div>
        ) : null}
        <div className="preview-main">
          {active ? null : (
            <div className="preview-panel-state">{t("panels.filePreview.pickOne")}</div>
          )}

          {/* 全部标签保活：切换只切 display（终端面板同款手法）。渲染器、
              滚动位置、表格列宽都留在原地，切回即所见；关闭标签才卸载
              释放。首次挂载一定处于激活态（新标签即激活），不会在
              display:none 里做首屏贴宽；切回时渲染器自己的 ResizeObserver
              收到尺寸恢复会重新适配。内存由标签数量自然约束 —— 标签是
              用户手动开的，真出现大量大文件常驻再上 LRU 上限。 */}
          {paths.map((p) => (
            <PreviewBody
              key={p}
              path={p}
              visible={p === active}
              rev={rev}
              showPreview={previewing.has(p)}
            />
          ))}
        </div>
      </div>
    </div>
  );
}

/**
 * 单个标签的渲染区。挂载后常驻（见上方保活注释），visible 只控 display。
 *
 * `rev` 变一次就重新读一遍盘。文件是活的，外层在编辑落盘时推 rev，
 * 正在看的标签跟着换成新内容；没在看的标签切回来再补读。
 */
function PreviewBody({
  path,
  visible,
  rev,
  showPreview,
}: {
  path: string;
  visible: boolean;
  rev: number;
  /** md / svg 显示渲染预览而不是源码。别的类型不看这个。 */
  showPreview: boolean;
}) {
  const { t, locale } = useT();
  const ext = extOf(path);
  const isMedia = !!(VIDEO_MIME[ext] || AUDIO_MIME[ext]);
  const [buf, setBuf] = useState<ArrayBuffer | null>(null);
  /** 音视频的播放地址。文件没变时重新领到的是同一个，播放不会被打断。 */
  const [mediaSrc, setMediaSrc] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  /** 错误态"系统应用打开"的失败提示。 */
  const [openErr, flashOpenErr] = useTimedFlag(false, 2000);
  /** 最后一次发出去的那次读取是哪一版 rev。null = 还没读过。 */
  const reqRev = useRef<number | null>(null);

  /** md / svg 的源码编辑器里的当前内容（含没存的修改），切预览时取一份。 */
  const editorText = useRef<(() => string) | null>(null);
  /** 预览渲染的那一份字节。编辑器里的内容优先：刚改完没存就切过去看效果
   *  是最常见的用法。磁盘版本变了（buf 换了）也重取一次。 */
  const [previewBuf, setPreviewBuf] = useState<ArrayBuffer | null>(null);
  useEffect(() => {
    if (!showPreview || !buf) {
      setPreviewBuf(null);
      return;
    }
    const text = editorText.current?.();
    setPreviewBuf(text === undefined ? buf : (new TextEncoder().encode(text).buffer as ArrayBuffer));
  }, [showPreview, buf]);

  const sysOpen = () => {
    openPath(path).catch(() => flashOpenErr(true));
  };

  // 藏着的标签不跟着刷 —— 开了八个标签的话，每次落盘就是八次全量读盘，
  // 而其中七个用户根本没在看。切回来时 visible 一翻这个 effect 会再跑
  // 一次，那一刻才补读，看到的照样是最新的。
  //
  // path 不进"读过没有"的记账：这个组件按 path 做 key（见上面的 map），
  // 换文件是换实例，不是换 prop。
  //
  // `[约束]` 不要加"cleanup 里置 stale、回来丢弃过期结果"的守卫（文件树
  // 那边同样的坑，见 FileTree 的 fetchDir）。这个 effect 是**带记账的**：
  // reqRev 记住"这一版已经发过请求了"。cleanup 一旦把飞行中的那次作废，
  // 记账又不许重发，两下一夹就是永远停在"正在读取文件…" —— StrictMode
  // 的挂-拆-挂会当场触发，切走再切回来（visible 翻两下）在正式包里也会。
  // 过期结果改由 reqRev 自己认：回包时它已经不是最后一次请求就丢掉。
  useEffect(() => {
    if (!visible || reqRev.current === rev) return;
    // 只有第一次才清空。重读时旧内容留到新的到位为止 —— 清一下就是
    // "内容整块消失 → 正在读取 → 回来"，滚动位置也跟着回到顶部，而
    // 十有八九这个文件这一轮压根没被动过。
    if (reqRev.current === null) {
      setBuf(null);
      setErr(null);
    }
    reqRev.current = rev;
    if (isMedia) {
      mediaUrl(path).then(
        (url) => {
          if (reqRev.current !== rev) return;
          setErr(null);
          setMediaSrc(url);
        },
        (e: unknown) => {
          if (reqRev.current === rev) setErr(String(e));
        },
      );
      return;
    }
    readFileBytes(path).then(
      (b) => {
        if (reqRev.current !== rev) return;
        setErr(null);
        // 内容真没变就不换引用。换了的话下游全得重来一遍：CodeView 重新
        // 解码 + 重新高亮，@file-viewer 连 Worker 带文档重新解析一次。
        setBuf((cur) => (cur && sameBytes(cur, b) ? cur : b));
      },
      (e: unknown) => {
        if (reqRev.current === rev) setErr(String(e));
      },
    );
  }, [path, visible, rev, isMedia]);

  // 文档里的**本地相对链接**（md 互链、file: 链接）按当前文件所在目录
  // 解析成真实路径，开成新预览标签 —— 文档之间就能接着点。React 的
  // 合成事件先于 window 上的全局链接兜底触发，preventDefault 之后
  // 兜底会放过这次点击；http(s)/mailto 这里不碰，冒上去由兜底转交
  // 系统浏览器。
  const onBodyClick = (e: React.MouseEvent) => {
    if (e.defaultPrevented) return;
    const a = (e.target as Element).closest?.("a[href]");
    if (!a) return;
    // getAttribute 拿的是原始书写（"./other.md"），.href 属性会被
    // webview 解析成 http://localhost:1420/... —— 那正是要避开的。
    const href = a.getAttribute("href") ?? "";
    if (!href || href.startsWith("#") || /^https?:|^mailto:/i.test(href)) return;
    e.preventDefault();
    const target = resolveDocLink(href, path);
    if (target) openFilePreview(target);
  };

  return (
    <div
      className="preview-panel-body"
      style={visible ? undefined : { display: "none" }}
      onClick={onBodyClick}
    >
      {err ? (
        <div className="preview-panel-state">
          <p>{err}</p>
          {openErr ? (
            <span className="preview-panel-err" role="status">
              {t("panels.filePreview.openFailed")}
            </span>
          ) : null}
          <button type="button" className="preview-panel-fallback" onClick={sysOpen}>
            {t("common.openInSystemApp")}
          </button>
        </div>
      ) : mediaSrc ? (
        <MediaView src={mediaSrc} path={path} visible={visible} />
      ) : buf ? (
        SOURCE_PREVIEW_EXTS.has(ext) ? (
          // md / svg：默认源码（能改能存），头部按钮切到渲染预览。编辑器
          // 切走也一直挂着 —— 卸了就把没存的修改、光标、滚动位置都扔了。
          <>
            <div style={{ display: showPreview ? "none" : "contents" }}>
              <CodeView
                key={path}
                buf={buf}
                name={basename(path)}
                path={path}
                textRef={editorText}
              />
            </div>
            {showPreview && previewBuf ? (
              ext === "svg" ? (
                <ImageView buf={previewBuf} path={path} />
              ) : (
                <MarkdownView key={path} buf={previewBuf} path={path} />
              )
            ) : null}
          </>
        ) : IMAGE_EXTS.has(ext) ? (
          <ImageView buf={buf} path={path} />
        ) : CODE_EXTS.has(extOf(path)) ? (
          // 代码走 CodeView：CodeMirror 编辑器，能改能存，配色和聊天代码块同一套。
          <CodeView key={path} buf={buf} name={basename(path)} path={path} />
        ) : PREVIEWABLE_EXTS.has(extOf(path)) ? (
          <Suspense
            fallback={
              <div className="preview-panel-state">{t("panels.filePreview.loadingViewer")}</div>
            }
          >
            <Viewer
              // 换文件整个重挂：renderer 管线各自管理 Worker / 缓存，
              // 重挂比原地换 source 走的路径少得多。
              key={path}
              className="preview-panel-viewer"
              file={buf}
              filename={basename(path)}
              options={viewerOptions(locale)}
            />
          </Suspense>
        ) : looksLikeText(buf) ? (
          // 名单外的扩展名（.env、Makefile、.lock、无后缀脚本）：像文本就
          // 当纯文本看。文件名认得出的（Makefile、Dockerfile）照样高亮。
          <CodeView key={path} buf={buf} name={basename(path)} path={path} />
        ) : (
          <div className="preview-panel-state">
            <p>{t("panels.filePreview.binary")}</p>
            {openErr ? (
              <span className="preview-panel-err" role="status">
                {t("panels.filePreview.openFailed")}
              </span>
            ) : null}
            <button type="button" className="preview-panel-fallback" onClick={sysOpen}>
              {t("common.openInSystemApp")}
            </button>
          </div>
        )
      ) : (
        <div className="preview-panel-state">{t("panels.filePreview.reading")}</div>
      )}
    </div>
  );
}

/**
 * 编辑区里内嵌看图（VS Code 同款）：居中，比区域大就等比缩到放得下，
 * 小图按原尺寸不放大。棋盘格底让透明图、深色线条的 svg 在深色皮下也
 * 看得见。svg 走 <img> 渲染 —— 里面的脚本不执行。
 */
function ImageView({ buf, path }: { buf: ArrayBuffer; path: string }) {
  const imgRef = useRef<HTMLImageElement>(null);
  useEffect(() => {
    const img = imgRef.current;
    if (!img) return;
    const url = URL.createObjectURL(
      new Blob([buf], { type: IMAGE_MIME[extOf(path)] ?? "application/octet-stream" }),
    );
    img.src = url;
    return () => URL.revokeObjectURL(url);
  }, [buf, path]);
  return (
    <div className="preview-image">
      <img ref={imgRef} alt={basename(path)} draggable={false} />
    </div>
  );
}

/**
 * 编辑区里放音视频（VS Code 同款）。视频用原生控件、居中适应区域；音频用
 * 聊天同款播放条。切去别的标签时暂停 —— 标签藏着（display:none）还在响，
 * 用户找不到哪儿在出声。边播边读，不受预览大小上限约束。
 */
function MediaView({ src, path, visible }: { src: string; path: string; visible: boolean }) {
  const video = !!VIDEO_MIME[extOf(path)];
  const wrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (visible) return;
    wrapRef.current?.querySelectorAll("video, audio").forEach((m) => {
      (m as HTMLMediaElement).pause();
    });
  }, [visible]);

  return (
    <div ref={wrapRef} className={video ? "preview-media preview-media-video" : "preview-media"}>
      {video ? (
        <video src={src} controls preload="metadata" playsInline title={path} />
      ) : (
        <div className="preview-media-audio" title={path}>
          <span className="preview-media-name">{basename(path)}</span>
          <AudioPlayer src={src} label={basename(path)} />
        </div>
      )}
    </div>
  );
}

/**
 * 把文档里的本地链接解析成绝对文件路径。`fromDoc` 是当前预览文件。
 * 支持 file: URL、绝对路径和相对路径（含 `..`）；带的 ?query / #锚点
 * 一律剪掉 —— 目标是磁盘文件不是网页。解析不出来返回 null，调用方
 * 静默放弃（点了没反应好过跳去一个 404）。
 */
function resolveDocLink(href: string, fromDoc: string): string | null {
  let raw = href.split(/[?#]/, 1)[0] ?? "";
  try {
    raw = decodeURIComponent(raw);
  } catch {
    // 文件名里真有孤立 % 时按原样用
  }
  if (!raw) return null;

  if (raw.startsWith("file://")) {
    try {
      let p = decodeURIComponent(new URL(raw).pathname);
      if (/^\/[A-Za-z]:/.test(p)) p = p.slice(1);
      return p || null;
    } catch {
      return null;
    }
  }
  if (looksAbsPath(raw)) return raw;

  // 相对路径：从当前文件所在目录出发逐段归一，`..` 往上走。
  const sep = fromDoc.includes("\\") ? "\\" : "/";
  const segs = parentOf(fromDoc).split(/[\\/]/).filter(Boolean);
  for (const part of raw.split(/[\\/]/)) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (segs.length > 0) segs.pop();
      continue;
    }
    segs.push(part);
  }
  if (segs.length === 0) return null;
  const joined = segs.join(sep);
  // Unix 绝对路径要补回根斜杠；Windows 的 `C:` 已在首段里。
  return sep === "/" ? `/${joined}` : joined;
}

/**
 * 头部的路径面包屑（Codex 同款）：项目内的文件按段显示，目录段淡、
 * 文件名亮；项目外的文件退回 `~/…` 整条路径 —— 没有"相对谁"可言。
 * 整条路径仍放在 title 里，悬停能看全。
 */
function PathCrumbs({ path, root }: { path: string; root: string }) {
  const rel = relativeTo(root, path);
  if (rel === null || rel === "") {
    return (
      <span className="preview-panel-path" title={path}>
        {tildify(path)}
      </span>
    );
  }
  const segs = rel.split("/");
  const name = segs.pop() ?? rel;
  return (
    <span className="preview-panel-path preview-crumbs" title={path}>
      {/* 所有段收在一个 LTR 内层里：外层为了"从头截断"设成 RTL，段要是
          各自成一个盒子，会被按从右到左排（见 .preview-crumbs 注释）。 */}
      <span className="preview-crumbs-inner">
        {segs.map((s, i) => (
          // 目录段可能重名（a/x/a/y），key 带上下标。
          <span key={`${i}:${s}`}>
            {s}
            <span className="preview-crumb-sep" aria-hidden>
              ›
            </span>
          </span>
        ))}
        <span className="preview-crumb-name">{name}</span>
      </span>
    </span>
  );
}

/** 系统应用打开：一个往外飞的箭头。 */
function RefreshIcon({ spinning }: { spinning: boolean }) {
  return (
    <svg
      width="14"
      height="14"
      viewBox="0 0 16 16"
      fill="none"
      aria-hidden
      className={spinning ? "preview-refresh-spin" : undefined}
    >
      <path
        d="M13 8a5 5 0 1 1-1.46-3.54"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
      <path d="M11.8 2.2v2.6H9.2" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function LaunchIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M6.5 3.5H4a1.5 1.5 0 0 0-1.5 1.5v7A1.5 1.5 0 0 0 4 13.5h7A1.5 1.5 0 0 0 12.5 12V9.5"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
      <path
        d="M9.5 2.5h4v4M13.2 2.8 8.2 7.8"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** 在内置浏览器打开：一个地球。 */
function GlobeIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <circle cx="8" cy="8" r="6.3" stroke="currentColor" strokeWidth="1.2" />
      <path
        d="M1.8 8h12.4M8 1.7c1.7 1.8 2.5 3.9 2.5 6.3S9.7 12.5 8 14.3M8 1.7C6.3 3.5 5.5 5.6 5.5 8s.8 4.5 2.5 6.3"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
      />
    </svg>
  );
}

/** 源码 ↔ 预览开关：一只眼睛（按下态表示正在看预览）。 */
function PreviewIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M1.5 8s2.4-4.5 6.5-4.5S14.5 8 14.5 8s-2.4 4.5-6.5 4.5S1.5 8 1.5 8z"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinejoin="round"
      />
      <circle cx="8" cy="8" r="2" stroke="currentColor" strokeWidth="1.2" />
    </svg>
  );
}

/**
 * 在访达中显示：文件夹 + 放大镜（"在所在的文件夹里找到它"）。早先是文件夹
 * 里一个圆点，读起来像相机。
 */
function RevealIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M14.5 7.5V5.5a1 1 0 00-1-1h-6L6 3H2.5a1 1 0 00-1 1v8a1 1 0 001 1h4.5"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="11" cy="11" r="2.3" stroke="currentColor" strokeWidth="1.2" />
      <path d="M12.7 12.7l1.8 1.8" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
    </svg>
  );
}

/**
 * 文件树开关：父项一行、两条折线拉到缩进的子项 —— 画的就是"树"。
 *
 * 不用文件夹：这一块已经有"从磁盘打开"（翻开的文件夹）和"在访达中显示"
 * （文件夹 + 放大镜），三个文件夹并排分不清谁是谁。也不用侧栏开关那个
 * "矩形 + 竖线"：窗口左上角的应用侧栏开关就是它，同一个图标管两样东西。
 */
function TreeIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M7 3.5h7.5M9 8h5.5M9 12.5h5.5M2.5 3.5v2.5a2 2 0 002 2H7M2.5 6v4.5a2 2 0 002 2H7"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="2.5" cy="3.5" r=".4" fill="currentColor" />
    </svg>
  );
}

