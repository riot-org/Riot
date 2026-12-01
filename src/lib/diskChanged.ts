/**
 * "盘上的文件可能变了"：预览、改动条、Git 面板该重读了。
 *
 * agent 的工具改文件、一轮结束，App 自己知道（Chat 的 onFilesChanged /
 * onTurnEnd）。剩下几条路它看不见，由发生的地方报一声：
 *
 * - 回答里补丁的「应用」「撤销」（PatchApply）；
 * - 内置终端里一条命令跑完（OSC 133 的 D，或一键运行收尾）；
 * - 切回窗口（用户在外部编辑器改完回来，见 App）。
 *
 * 不做文件监听：上面几条已经覆盖了绝大多数"我改了、回来看"的情况，监听
 * 要管生命周期、大目录还会刷屏，不划算。
 */

const subs = new Set<() => void>();

export function notifyDiskChanged(): void {
  for (const f of subs) f();
}

export function subscribeDiskChanged(cb: () => void): () => void {
  subs.add(cb);
  return () => {
    subs.delete(cb);
  };
}
