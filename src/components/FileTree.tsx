/**
 * 项目文件树（Codex 同款）：预览面板旁边那一栏，只读浏览，点文件开预览。
 *
 * 逐层懒加载：展开哪个目录才列哪个目录（宿主的 `list_dir` 一次一层，
 * 边界和截断规则见 src-tauri/src/tree.rs）。不整棵预扫 —— 大仓库扫一遍
 * 是秒级，而用户一次只看一两个目录。
 *
 * 写操作一概没有：新建 / 重命名 / 删除交给 agent 走工具链和权限管线，
 * 这里不另开一条绕过权限的写路径。
 *
 * 行可以按住往输入框拖（见 `dragRow` 和 lib/fileDrag）。右键菜单里的
 * "添加到对话"是同一件事的键盘 / 无鼠标路径，两条都留着。
 *
 * 展开状态按会话记在模块级缓存里：预览面板跨会话整块重挂，切回来时
 * 树不该缩回全收起的样子。
 */

import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";

import {
  type ContentMatch,
  type ContentSearchResult,
  type DirEntry,
  listDir,
  searchContent,
  searchFiles,
} from "../bridge";
import { useT } from "../i18n";
import { shortcut } from "../lib/keys";
import { startFileDrag } from "../lib/fileDrag";
import { basename, joinRoot, relativeTo } from "../pathDisplay";
import { Chevron } from "./Chevron";
import { FileIcon } from "./FileIcon";

/** 右键菜单的目标：树里的一项。 */
export interface TreeTarget {
  abs: string;
  rel: string;
  isDir: boolean;
}

/** 一层目录的加载结果。undefined（不在 Map 里）= 还没加载。 */
type Listing = { entries: DirEntry[]; truncated: number } | { error: string };

/** 说明行的内容。文案在渲染时查词典，这里只记"是哪种说明"。 */
type Note =
  | { note: "loading" }
  | { note: "truncated"; count: number }
  | { note: "error"; text: string };

/** 可见行：一个条目，或条目下面的一行说明（加载中 / 出错 / 截断）。 */
type Row =
  | {
      kind: "entry";
      rel: string;
      name: string;
      depth: number;
      isDir: boolean;
      isSymlink: boolean;
      open: boolean;
    }
  | ({ kind: "note"; key: string; depth: number } & Note);

/** 筛选结果最多几条。一屏几十条，滚两屏还找不到就该换关键词了。 */
const FILTER_LIMIT = 200;
/** 全文搜索结果上限。 */
const CONTENT_LIMIT = 150;
/** 搜索输入的防抖。每敲一个字就扫一次仓库没必要。 */
const SEARCH_DEBOUNCE_MS = 180;
/** 搜索时文件名命中先列几条（⌘P 快速打开要靠它），多的点「显示全部」。
 *  主体是下面的内容命中。 */
const NAME_HITS_SHOWN = 6;

/** 每个会话记住的展开集合。key 是会话 id。 */
const expandedBySession = new Map<string, Set<string>>();

/** 已经响应过的 `filterFocus` 计数（原因见组件里那条 effect）。 */
let handledFilterFocus = 0;

/** 相对路径的所有祖先目录（不含自己、不含根）。`a/b/c.rs` → [`a`, `a/b`]。 */
function ancestorsOf(rel: string): string[] {
  const out: string[] = [];
  const segs = rel.split("/");
  for (let i = 1; i < segs.length; i++) out.push(segs.slice(0, i).join("/"));
  return out;
}

function parentOfRel(rel: string): string {
  const i = rel.lastIndexOf("/");
  return i < 0 ? "" : rel.slice(0, i);
}

export function FileTree({
  sessionId,
  root,
  selected,
  refreshKey,
  onOpen,
  onContextMenu,
  onPickFromDisk,
  filterFocus,
}: {
  sessionId: string;
  /** 项目根（绝对路径）。树的相对路径都拼在它上面。 */
  root: string;
  /** 正在预览的文件（绝对路径）。树里高亮它，并把它的祖先展开、滚到可见。 */
  selected: string | null;
  /** 递增一次就把已展开的目录全部重新列一遍（轮次结束后模型可能建了新文件）。 */
  refreshKey: number;
  onOpen: (abs: string, line?: number) => void;
  onContextMenu?: (e: React.MouseEvent, target: TreeTarget) => void;
  /** 筛选框旁的"从磁盘打开"：系统选择框，树够不着的项目外文件走这里。 */
  onPickFromDisk?: () => void;
  /** 变一次就把焦点放进筛选框并全选（⌘P 快速打开）。 */
  filterFocus?: number;
}) {
  const { t, tn } = useT();
  const [listings, setListings] = useState<Map<string, Listing>>(() => new Map());
  const [expanded, setExpanded] = useState<Set<string>>(
    () => new Set(expandedBySession.get(sessionId) ?? []),
  );
  /** 键盘光标落在哪一行（entry 的 rel）。null = 还没用过键盘。 */
  const [cursor, setCursor] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  /** 文件名命中展开成全部（默认只列前 NAME_HITS_SHOWN 条）。换搜索词时收回。 */
  const [allNameHits, setAllNameHits] = useState(false);
  /** 防抖后的筛选词。空 = 树模式。 */
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<string[] | null>(null);
  const [contentRes, setContentRes] = useState<ContentSearchResult | null>(null);
  const [contentLoading, setContentLoading] = useState(false);
  const listRef = useRef<HTMLDivElement>(null);
  const filterRef = useRef<HTMLInputElement>(null);
  /** 正在请求中的目录，防重复发。 */
  const inflight = useRef(new Set<string>());
  /** 上次已经滚到可见的那个 selected（相对路径）。同一个文件不反复滚。 */
  const revealed = useRef<string | null>(null);
  const uid = useId().replace(/[^a-zA-Z0-9]/g, "");

  useEffect(() => {
    expandedBySession.set(sessionId, expanded);
  }, [sessionId, expanded]);

  // ⌘P：焦点进筛选框、全选旧词直接覆盖着打。已处理过的计数记在模块级 ——
  // 树是按会话重挂的，光比对 prop 变化的话，用户点"文件"标签把树挂出来
  // 时会拿着上一次 ⌘P 留下的旧值再抢一次焦点。
  useEffect(() => {
    if (filterFocus === undefined || filterFocus <= handledFilterFocus) return;
    handledFilterFocus = filterFocus;
    filterRef.current?.focus();
    filterRef.current?.select();
  }, [filterFocus]);

  // 不做"卸载后丢弃过期结果"的守卫。`[约束]` 别用"卸载时计数器 +1、
  // 回来比对"那种写法：StrictMode 在开发模式下会把 effect 挂一遍、拆一遍、
  // 再挂一遍，拆那一下把计数加了 1，首屏唯一的一次请求回来就被当成过期
  // 丢掉，而 inflight 去重又不许再发 —— 树永远停在"正在读取"。真出过。
  // 组件按会话 key 重挂，跨会话串不了；React 18+ 对已卸载组件 setState
  // 是空操作，不需要守卫。
  const fetchDir = useCallback(
    (rel: string) => {
      if (inflight.current.has(rel)) return;
      inflight.current.add(rel);
      listDir(sessionId, rel).then(
        (l) => {
          inflight.current.delete(rel);
          setListings((prev) => {
            const next = new Map(prev);
            next.set(rel, { entries: l.entries, truncated: l.truncated });
            return next;
          });
        },
        (e: unknown) => {
          inflight.current.delete(rel);
          setListings((prev) => {
            const next = new Map(prev);
            next.set(rel, { error: String(e) });
            return next;
          });
        },
      );
    },
    [sessionId],
  );

  // 根和所有展开着的目录都要有内容；没有的补拉。listings 变化也要跑 ——
  // 刷新时旧内容被换掉，或者展开一个从没列过的目录。
  useEffect(() => {
    if (!listings.has("")) fetchDir("");
    for (const rel of expanded) {
      if (!listings.has(rel)) fetchDir(rel);
    }
  }, [expanded, listings, fetchDir]);

  // 轮次结束：把已展开的目录全部重列。旧内容留着直到新的到位，不闪。
  const firstRefresh = useRef(true);
  useEffect(() => {
    if (firstRefresh.current) {
      firstRefresh.current = false;
      return;
    }
    fetchDir("");
    for (const rel of expanded) fetchDir(rel);
    // expanded 只是刷新时的读取对象，不是触发条件。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshKey, fetchDir]);

  // 预览换了文件：展开它的祖先。滚到可见在下面的 layout effect 里 ——
  // 行要等祖先列出来才存在。
  useEffect(() => {
    if (!selected) return;
    const rel = relativeTo(root, selected);
    if (rel === null || rel === "") return;
    const anc = ancestorsOf(rel);
    setExpanded((prev) => {
      if (anc.every((a) => prev.has(a))) return prev;
      const next = new Set(prev);
      for (const a of anc) next.add(a);
      return next;
    });
  }, [selected, root]);

  // 搜索词防抖 → 搜索。
  useEffect(() => {
    const q = filter.trim();
    const timer = window.setTimeout(() => setQuery(q), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [filter]);

  useEffect(() => {
    if (!query) {
      setHits(null);
      setContentRes(null);
      setContentLoading(false);
      return;
    }
    // 一个框同时搜文件名和内容：没有模式切换，⌘P 敲文件名照样能找到。
    let stale = false;
    setAllNameHits(false);
    searchFiles(sessionId, query, FILTER_LIMIT).then(
      (r) => {
        if (!stale) setHits(r);
      },
      () => {
        if (!stale) setHits([]);
      },
    );
    setContentLoading(true);
    searchContent(sessionId, query, CONTENT_LIMIT).then(
      (r) => {
        if (!stale) {
          setContentRes(r);
          setContentLoading(false);
        }
      },
      () => {
        if (!stale) {
          setContentRes({ matches: [], truncated: false });
          setContentLoading(false);
        }
      },
    );
    return () => {
      stale = true;
    };
  }, [sessionId, query]);

  /** 按文件分组的内容命中（保持后端返回顺序）。 */
  const contentGroups = useMemo(() => {
    if (!contentRes) return null;
    const map = new Map<string, ContentMatch[]>();
    for (const m of contentRes.matches) {
      const list = map.get(m.path);
      if (list) list.push(m);
      else map.set(m.path, [m]);
    }
    return [...map.entries()].map(([path, items]) => ({ path, items }));
  }, [contentRes]);

  const toggleDir = useCallback(
    (rel: string) => {
      const opening = !expanded.has(rel);
      setExpanded((prev) => {
        const next = new Set(prev);
        if (opening) next.add(rel);
        else next.delete(rel);
        return next;
      });
      // 展开就重列一次：收着的时候模型可能在里面建了文件，而轮次结束的
      // 刷新只顾得上当时展开着的目录。旧内容先显示，新的到了原地换掉。
      if (opening) fetchDir(rel);
    },
    [expanded, fetchDir],
  );

  const selectedRel = selected ? relativeTo(root, selected) : null;

  /** 树模式的可见行：从根开始按展开状态展平。 */
  const rows = useMemo<Row[]>(() => {
    const out: Row[] = [];
    const walk = (dir: string, depth: number) => {
      const l = listings.get(dir);
      if (!l) {
        out.push({ kind: "note", key: `${dir}\u0000loading`, depth, note: "loading" });
        return;
      }
      if ("error" in l) {
        out.push({ kind: "note", key: `${dir}\u0000error`, depth, note: "error", text: l.error });
        return;
      }
      for (const e of l.entries) {
        const rel = dir ? `${dir}/${e.name}` : e.name;
        const open = e.isDir && expanded.has(rel);
        out.push({
          kind: "entry",
          rel,
          name: e.name,
          depth,
          isDir: e.isDir,
          isSymlink: e.isSymlink,
          open,
        });
        if (open) walk(rel, depth + 1);
      }
      if (l.truncated > 0) {
        out.push({
          kind: "note",
          key: `${dir}\u0000more`,
          depth,
          note: "truncated",
          count: l.truncated,
        });
      }
    };
    walk("", 0);
    return out;
  }, [listings, expanded]);

  /** 搜索时列出来的文件名命中（默认只列前几条）。 */
  const shownHits = useMemo(
    () => (hits && !allNameHits ? hits.slice(0, NAME_HITS_SHOWN) : hits),
    [hits, allNameHits],
  );

  /** 键盘能停留的行（搜索时是文件名命中，树模式是条目）。 */
  const navRels = useMemo<string[]>(
    () =>
      query ? (shownHits ?? []) : rows.flatMap((r) => (r.kind === "entry" ? [r.rel] : [])),
    [query, shownHits, rows],
  );

  // 正在预览的文件一进树就滚到可见。每次渲染都试：它的行可能要等祖先
  // 展开、目录列出来之后才存在，哪次渲染出来了就哪次滚。用 layout
  // effect 是为了在绘制前滚，不会先看到旧位置再跳一下。
  useLayoutEffect(() => {
    if (!selectedRel || query || revealed.current === selectedRel) return;
    const el = listRef.current?.querySelector<HTMLElement>(
      `[data-rel="${cssEscape(selectedRel)}"]`,
    );
    if (!el) return;
    revealed.current = selectedRel;
    el.scrollIntoView({ block: "nearest" });
  });

  const openRel = (rel: string, line?: number) => onOpen(joinRoot(root, rel), line);

  const activate = (rel: string) => {
    if (hits) {
      openRel(rel);
      return;
    }
    const row = rows.find((r) => r.kind === "entry" && r.rel === rel);
    if (!row || row.kind !== "entry") return;
    if (row.isDir) toggleDir(rel);
    else openRel(rel);
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (navRels.length === 0) return;
    const idx = cursor ? navRels.indexOf(cursor) : -1;
    const moveTo = (i: number) => {
      const next = navRels[Math.max(0, Math.min(navRels.length - 1, i))];
      if (next === undefined) return;
      setCursor(next);
      listRef.current
        ?.querySelector<HTMLElement>(`[data-rel="${cssEscape(next)}"]`)
        ?.scrollIntoView({ block: "nearest" });
    };
    switch (e.key) {
      case "ArrowDown":
        e.preventDefault();
        moveTo(idx + 1);
        break;
      case "ArrowUp":
        e.preventDefault();
        moveTo(idx <= 0 ? 0 : idx - 1);
        break;
      case "Home":
        e.preventDefault();
        moveTo(0);
        break;
      case "End":
        e.preventDefault();
        moveTo(navRels.length - 1);
        break;
      case "ArrowRight": {
        if (hits || !cursor) return;
        e.preventDefault();
        const row = rows.find((r) => r.kind === "entry" && r.rel === cursor);
        if (!row || row.kind !== "entry" || !row.isDir) return;
        // 收着就展开；已展开就进到第一个孩子（VS Code 同款）。
        if (!row.open) toggleDir(cursor);
        else moveTo(idx + 1);
        break;
      }
      case "ArrowLeft": {
        if (hits || !cursor) return;
        e.preventDefault();
        const row = rows.find((r) => r.kind === "entry" && r.rel === cursor);
        if (!row || row.kind !== "entry") return;
        // 展开着的目录先收；文件或收着的目录跳回父目录。
        if (row.isDir && row.open) {
          toggleDir(cursor);
        } else {
          const parent = parentOfRel(cursor);
          if (parent) moveTo(navRels.indexOf(parent));
        }
        break;
      }
      case "Enter":
      case " ":
        if (!cursor) return;
        e.preventDefault();
        activate(cursor);
        break;
      default:
    }
  };

  const target = (rel: string, isDir: boolean): TreeTarget => ({
    abs: joinRoot(root, rel),
    rel,
    isDir,
  });

  /**
   * 按住一行往外拖 = 把它放进输入框（落点在 Composer，机械见 lib/fileDrag）。
   *
   * 走出几像素才算拖，所以单击照旧是"打开预览 / 展开目录"。给的是绝对
   * 路径 —— 输入框那边和从访达拖进来的走同一条收件路径，拖一张图进去
   * 一样会变成待发的图片而不是一个引用块。
   */
  const dragRow = (e: React.PointerEvent<HTMLElement>, rel: string) => {
    startFileDrag(e, { abs: joinRoot(root, rel) }, e.currentTarget);
  };

  return (
    <div className="file-tree">
      <div className="file-tree-filter">
        <SearchIcon />
        <input
          ref={filterRef}
          type="text"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape" && filter) {
              e.preventDefault();
              e.stopPropagation();
              setFilter("");
            } else if (e.key === "ArrowDown" || e.key === "Enter") {
              // 从输入框直接下到列表：第一条命中就是最想要的那条。
              e.preventDefault();
              // 回车：有文件名命中开第一个（⌘P 的用法），没有就开第一条内容命中。
              const first = navRels[0];
              if (e.key === "Enter" && query && first === undefined && contentRes?.matches[0]) {
                const m = contentRes.matches[0];
                openRel(m.path, m.line);
                return;
              }
              listRef.current?.focus();
              if (first !== undefined) {
                if (e.key === "Enter" && query) openRel(first);
                else setCursor(first);
              }
            }
          }}
          placeholder={t("panels.fileTree.search.placeholder")}
          aria-label={t("panels.fileTree.filter")}
          spellCheck={false}
        />
        {filter ? (
          <button
            type="button"
            className="icon file-tree-clear"
            onClick={() => setFilter("")}
            title={t("panels.fileTree.clear")}
          >
            <ClearIcon />
          </button>
        ) : null}
        {onPickFromDisk ? (
          <button
            type="button"
            className="icon file-tree-disk"
            onClick={onPickFromDisk}
            title={t("panels.fileTree.openFromDisk.title", { key: shortcut("O") })}
            aria-label={t("panels.fileTree.openFromDisk")}
          >
            <DiskOpenIcon />
          </button>
        ) : null}
      </div>

      <div
        ref={listRef}
        className="file-tree-list"
        role="tree"
        tabIndex={0}
        aria-label={t("panels.fileTree.label")}
        aria-activedescendant={cursor ? `${uid}-${idFor(cursor)}` : undefined}
        onKeyDown={onKeyDown}
      >
        {query ? (
          <>
            {hits && hits.length > 0 ? (
              <>
                <div className="tree-search-section">{t("panels.fileTree.section.files")}</div>
                {(shownHits ?? []).map((rel) => (
                <div
                  key={rel}
                  id={`${uid}-${idFor(rel)}`}
                  role="treeitem"
                  aria-selected={rel === selectedRel}
                  className={rowClass(rel === selectedRel, rel === cursor)}
                  data-rel={rel}
                  title={rel}
                  onPointerDown={(e) => dragRow(e, rel)}
                  onClick={() => {
                    setCursor(rel);
                    openRel(rel);
                  }}
                  onContextMenu={(e) => onContextMenu?.(e, target(rel, false))}
                >
                  <span className="tree-slot">
                    <FileIcon path={rel} />
                  </span>
                  <span className="tree-name">{basename(rel)}</span>
                  <span className="tree-dir">{parentOfRel(rel)}</span>
                </div>
                ))}
                {hits.length > NAME_HITS_SHOWN && !allNameHits ? (
                  <button
                    type="button"
                    className="tree-search-more"
                    onClick={() => setAllNameHits(true)}
                  >
                    {t("panels.fileTree.moreFiles", { count: hits.length })}
                  </button>
                ) : null}
                <div className="tree-search-section">{t("panels.fileTree.section.content")}</div>
              </>
            ) : null}
            {contentLoading && !contentGroups ? (
              <div className="file-tree-empty">{t("panels.fileTree.content.searching")}</div>
            ) : !contentGroups || contentGroups.length === 0 ? (
              <div className="file-tree-empty">
                {hits && hits.length > 0
                  ? t("panels.fileTree.content.noMatch")
                  : t("panels.fileTree.noMatch")}
              </div>
            ) : (
              <>
              {contentGroups.map((g) => (
                <div key={g.path} className="tree-search-group">
                  <div
                    role="treeitem"
                    aria-selected={g.path === selectedRel}
                    className={
                      g.path === selectedRel
                        ? "tree-row tree-search-file selected"
                        : "tree-row tree-search-file"
                    }
                    title={g.path}
                    onPointerDown={(e) => dragRow(e, g.path)}
                    onClick={() => openRel(g.path, g.items[0]?.line)}
                    onContextMenu={(e) => onContextMenu?.(e, target(g.path, false))}
                  >
                    <span className="tree-slot">
                      <FileIcon path={g.path} />
                    </span>
                    <span className="tree-name">{basename(g.path)}</span>
                    <span className="tree-dir">{parentOfRel(g.path)}</span>
                    <span className="tree-search-count">{g.items.length}</span>
                  </div>
                  {g.items.map((m) => (
                    <button
                      key={`${m.path}:${m.line}:${m.matchStart}`}
                      type="button"
                      className="tree-search-hit"
                      title={`${m.path}:${m.line}\n${m.text}`}
                      onClick={() => openRel(m.path, m.line)}
                    >
                      <span className="tree-search-line">{m.line}</span>
                      <span className="tree-search-snippet">
                        {m.text.slice(0, m.matchStart)}
                        <mark>{m.text.slice(m.matchStart, m.matchStart + m.matchLen)}</mark>
                        {m.text.slice(m.matchStart + m.matchLen)}
                      </span>
                    </button>
                  ))}
                </div>
              ))}
              {contentRes?.truncated ? (
                <div className="tree-note">
                  {t("panels.fileTree.content.truncated", { count: contentRes.matches.length })}
                </div>
              ) : null}
              </>
            )}
          </>
        ) : (
          rows.map((r) =>
            r.kind === "note" ? (
              <div
                key={r.key}
                className={r.note === "error" ? "tree-note error" : "tree-note"}
                style={rowStyle(r.depth)}
              >
                {r.note === "loading"
                  ? t("panels.fileTree.loading")
                  : r.note === "truncated"
                    ? tn("panels.fileTree.truncated", r.count)
                    : r.text}
              </div>
            ) : (
              <div
                key={r.rel}
                id={`${uid}-${idFor(r.rel)}`}
                role="treeitem"
                aria-level={r.depth + 1}
                aria-expanded={r.isDir ? r.open : undefined}
                aria-selected={r.rel === selectedRel}
                className={rowClass(r.rel === selectedRel, r.rel === cursor)}
                style={rowStyle(r.depth)}
                data-rel={r.rel}
                title={r.rel}
                onPointerDown={(e) => dragRow(e, r.rel)}
                onClick={() => {
                  setCursor(r.rel);
                  activate(r.rel);
                }}
                onContextMenu={(e) => onContextMenu?.(e, target(r.rel, r.isDir))}
              >
                <span className="tree-slot">
                  {r.isDir ? <Chevron open={r.open} /> : <FileIcon path={r.name} />}
                </span>
                <span className="tree-name">{r.name}</span>
                {r.isSymlink ? (
                  <span
                    className="tree-link"
                    title={t("panels.fileTree.symlink")}
                    aria-label={t("panels.fileTree.symlink")}
                  >
                    ↗
                  </span>
                ) : null}
              </div>
            ),
          )
        )}
      </div>
    </div>
  );
}

/**
 * 每层缩进 10px（照 Claude 桌面端量的）。抽屉横向空间紧，14px 一层的话
 * 五六层深的文件名就被挤成省略号。
 *
 * `[约束]` 引导线按这组数画（styles.css 的 `.tree-row::before`）：竖线落在
 * 每一级父目录箭头的中心上，x = 根层左边距 4 + 图标槛半宽 9 + 层数 × 10。
 * 改这里的任何一个数，那边的 `left` / 渐变周期要跟着改。
 */
const INDENT_BASE = 4;
const INDENT_STEP = 10;

function rowStyle(depth: number): React.CSSProperties {
  return {
    paddingLeft: INDENT_BASE + depth * INDENT_STEP,
    // 引导线的条数 = 这一行有几层祖先。
    ["--depth" as string]: depth,
  };
}

function rowClass(selected: boolean, cursor: boolean): string {
  let cls = "tree-row";
  if (selected) cls += " selected";
  if (cursor) cls += " cursor";
  return cls;
}

/** 相对路径 → 能当 DOM id 用的串。id 只要唯一，不用可读。 */
function idFor(rel: string): string {
  let h = 0;
  for (let i = 0; i < rel.length; i++) h = (h * 31 + rel.charCodeAt(i)) | 0;
  return `r${(h >>> 0).toString(36)}${rel.length}`;
}

/** 放进 `[data-rel="…"]` 引号里的转义：只有引号和反斜杠需要处理。 */
function cssEscape(s: string): string {
  return s.replace(/["\\]/g, "\\$&");
}

function SearchIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden>
      <circle cx="7" cy="7" r="4.4" stroke="currentColor" strokeWidth="1.4" />
      <path d="M10.3 10.3L14 14" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
    </svg>
  );
}

function ClearIcon() {
  return (
    <svg width="10" height="10" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path d="M4 4l8 8M12 4l-8 8" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
    </svg>
  );
}

/**
 * 从磁盘打开：一个翻开的文件夹（后片带页签，前片斜着打开）—— 系统和
 * 编辑器里"打开…"的通用画法。早先画的是文件夹加一支往外指的箭头（本意是
 * "去项目外面找"），读起来却像"导出 / 移出"，和 ⌘O 的意思正好反着。
 */
function DiskOpenIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden>
      <path
        d="M2 12.5V3.5a1 1 0 011-1h2.8l1.4 1.5h5.3a1 1 0 011 1v1.5"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M2 12.5l1.9-5.1a1 1 0 01.94-.65h9.1a.6.6 0 01.56.81l-1.75 4.3a1 1 0 01-.93.64H2z"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinejoin="round"
      />
    </svg>
  );
}
