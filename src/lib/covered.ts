/**
 * 一个元素是不是整个被别的东西盖住了（设置页、弹窗、引导页铺在上面）。
 *
 * 在它的可见范围里取几个点，看点中的是不是它自己或它里面的东西。有一处
 * 点得中就不算盖住：浮在上面的按钮、菜单只挡一小块。多数时候第一个点就中。
 */
export function isCovered(el: Element, rect: DOMRect): boolean {
  const left = Math.max(0, rect.left);
  const right = Math.min(window.innerWidth, rect.right);
  const top = Math.max(0, rect.top);
  const bottom = Math.min(window.innerHeight, rect.bottom);
  if (right <= left || bottom <= top) return true;
  for (const fx of [0.5, 0.1, 0.9]) {
    for (const fy of [0.5, 0.1, 0.9]) {
      const hit = document.elementFromPoint(left + (right - left) * fx, top + (bottom - top) * fy);
      if (hit && el.contains(hit)) return false;
    }
  }
  return true;
}
