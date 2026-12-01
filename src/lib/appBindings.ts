/**
 * 哪个对话在改哪个应用（应用页「修改」、对话里 `@应用` 时记下）。
 *
 * 用处：再打开这个对话（包括重启之后）时，工作台自动挂回这个应用的预览；
 * 工作台「+」菜单里把它排在最前面，标「正在修改」。工作台本身不跨重启
 * 保存，不记这一份的话，关掉预览或重启之后就和应用断了联系。
 *
 * 纯界面状态，存 localStorage。封个顶：删掉的会话没人来清。
 */

const KEY = "riot.apps.sessionBinding";
const MAX = 300;

function load(): Record<string, string> {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(KEY) ?? "{}");
    return v && typeof v === "object" ? (v as Record<string, string>) : {};
  } catch {
    return {};
  }
}

/** 这个对话在改的应用 id。没有就是 null。 */
export function boundApp(sessionId: string): string | null {
  const v = load()[sessionId];
  return typeof v === "string" ? v : null;
}

export function bindApp(sessionId: string, appId: string): void {
  try {
    const all = load();
    delete all[sessionId];
    all[sessionId] = appId;
    // 插入顺序即新旧顺序，超了从最老的砍。
    const keys = Object.keys(all);
    for (const k of keys.slice(0, Math.max(0, keys.length - MAX))) delete all[k];
    localStorage.setItem(KEY, JSON.stringify(all));
  } catch {
    // 存不下就只是少了自动挂回，不影响别的。
  }
  setEditPlace(appId, sessionId);
}

/* ── 应用的修改位置 ───────────────────────────── */

/**
 * 每个应用上一次是在哪个对话里改的（docs/APPS_PRODUCT.md §9.2）。点「修改」
 * 直接回到那里接着改：小修小补最需要的是"它记得上次做了什么"。
 *
 * 和上面那份方向相反（应用 → 对话），所以另存一份：一个对话只在改一个应用，
 * 一个应用却可能在好几个对话里被改过，要的是最后那个。
 */
const PLACE_KEY = "riot.apps.editPlace";

function loadPlaces(): Record<string, string> {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(PLACE_KEY) ?? "{}");
    return v && typeof v === "object" ? (v as Record<string, string>) : {};
  } catch {
    return {};
  }
}

/** 这个应用的修改位置（会话 id）。没改过就是 null；那个对话还在不在由调用方看。 */
export function editPlace(appId: string): string | null {
  const v = loadPlaces()[appId];
  return typeof v === "string" ? v : null;
}

export function setEditPlace(appId: string, sessionId: string): void {
  try {
    const all = loadPlaces();
    delete all[appId];
    all[appId] = sessionId;
    const keys = Object.keys(all);
    for (const k of keys.slice(0, Math.max(0, keys.length - MAX))) delete all[k];
    localStorage.setItem(PLACE_KEY, JSON.stringify(all));
  } catch {
    // 存不下就是下次点「修改」要再选一次位置。
  }
}
