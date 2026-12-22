import { useEffect, useLayoutEffect, useRef, useState } from "react";

/**
 * 正在流的正文和思考，单独放一个小 store。
 *
 * `[约束]` 不能作为 prop 一路传给 Transcript。流式期间它每帧都在变，
 * 作为 prop 就是整个 Transcript 每帧重跑一遍：几百个 memo 行逐个比对、
 * 分组和各个 effect 的依赖也跟着重新求值 —— 开销跟会话长度成正比，越
 * 长的会话生成时越卡。Claude 桌面版的做法：对话列表结构在流式期间保持
 * 不变，正在长的那段文字放在列表外面，只有画它的那个叶子组件订阅。这里
 * 照做：Transcript 只拿"有没有在流"两个布尔值，正文 / 思考由
 * LiveMarkdown 这类叶子各自订阅（见 useLiveText）。
 */
export interface LiveText {
  text: string;
  thinking: string;
}

export interface LiveTextStore {
  get(): LiveText;
  set(next: LiveText): void;
  subscribe(fn: () => void): () => void;
}

export function createLiveTextStore(initial: LiveText): LiveTextStore {
  let cur = initial;
  const subs = new Set<() => void>();
  return {
    get: () => cur,
    set(next) {
      if (next.text === cur.text && next.thinking === cur.thinking) return;
      cur = next;
      for (const fn of subs) fn();
    },
    subscribe(fn) {
      subs.add(fn);
      return () => subs.delete(fn);
    },
  };
}

/** 画一次在这个数（毫秒）以内，就跟着每帧画。 */
const CHEAP_MS = 6;
/** 画一次很贵时，两次之间至少空出它的几倍时间，留给滚动和点击。 */
const REST_RATIO = 5;

/** 上一次画花了 `cost` 毫秒，下一次至少隔多久再画。 */
export function liveGap(cost: number): number {
  return cost <= CHEAP_MS ? 0 : cost * REST_RATIO;
}

/**
 * 订阅 store 里的一个字段。只在这个字段变了时重渲染。
 *
 * 画得便宜时每帧都画。有些内容切不开（几百行的代码块、带原始 HTML 的长
 * 文），每次都要整块重新 parse，每帧来一遍主线程就满了，页面滚不动 ——
 * 这时按实测的耗时自动放慢，字一撮一撮地出，但滚动始终跟手。
 */
export function useLiveText(store: LiveTextStore, field: keyof LiveText): string {
  const [text, setText] = useState(() => store.get()[field]);
  const startedAt = useRef(0);
  const cost = useRef(0);
  const doneAt = useRef(0);

  useEffect(() => {
    let timer = 0;
    const push = () => {
      timer = 0;
      startedAt.current = performance.now();
      setText(store.get()[field]);
    };
    const onChange = () => {
      const next = store.get()[field];
      const wait = doneAt.current + liveGap(cost.current) - performance.now();
      // 清空是落定，不能拖：拖着的话落定的条目和直播块会同时出现。
      if (!next || wait <= 0) {
        window.clearTimeout(timer);
        push();
      } else if (!timer) {
        timer = window.setTimeout(push, wait);
      }
    };
    // 首次渲染到订阅之间可能已经又来了字。
    if (store.get()[field] !== text) onChange();
    const off = store.subscribe(onChange);
    return () => {
      off();
      window.clearTimeout(timer);
    };
    // text 只用来补订阅前漏掉的那一下，不该让它重新订阅。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [store, field]);

  // 孩子和这里在同一次提交里画完，这时量到的就是整块的耗时。
  useLayoutEffect(() => {
    if (!startedAt.current) return;
    doneAt.current = performance.now();
    cost.current = doneAt.current - startedAt.current;
    startedAt.current = 0;
  }, [text]);

  return text;
}
