/**
 * 编辑器行号跳转信号：文件树内容搜索点击某条命中时，通知对应的 CodeView
 * 滚动并定位到该行（无论是刚打开的新标签，还是已经开着的标签）。
 */

type Listener = (line: number) => void;

const listeners = new Map<string, Set<Listener>>();
let pending: { path: string; line: number } | null = null;

/** 请求某个已打开或即将打开的文件跳转到指定 1-based 行号。 */
export function requestLineJump(path: string, line: number): void {
  const subs = listeners.get(path);
  if (subs && subs.size > 0) {
    pending = null;
    for (const fn of subs) fn(line);
  } else {
    pending = { path, line };
  }
}

/** CodeView 挂载就绪时取走待执行的跳转（若有）。 */
export function consumeLineJump(path: string): number | null {
  if (pending && pending.path === path) {
    const line = pending.line;
    pending = null;
    return line;
  }
  return null;
}

/** 订阅针对某个路径的后续跳转。 */
export function subscribeLineJump(path: string, fn: Listener): () => void {
  let set = listeners.get(path);
  if (!set) {
    set = new Set();
    listeners.set(path, set);
  }
  set.add(fn);
  return () => {
    set.delete(fn);
    if (set.size === 0) listeners.delete(path);
  };
}
