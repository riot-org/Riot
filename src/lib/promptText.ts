//! 输入文本的纯解析层：段落（Seg）、斜杠命令、`@` 文件引用。
//!
//! 从 App.tsx 拆出。这里只有字符串进字符串出的纯函数 —— 输入框的
//! contenteditable DOM 操作在 Composer 里，气泡渲染在 Transcript 里，
//! 两边共用这一份解析规则：**解析和渲染分居两处时，规则必须只有一份**，
//! 否则"发出去的引用"和"画回来的引用"迟早对不上。

/**
 * 输入框里的一段内容：一截文字、一个文件引用块，或一条斜杠命令/技能块。
 *
 * 输入框是 contenteditable 而不是 textarea —— 引用块要和文字**排在
 * 同一行**（用户是在句子中间点名文件的："打开 [index.html] 看看"），
 * 而 textarea 只能装纯文本，块只能堆到框外面去，读起来就和正文脱节了。
 *
 * 命令/技能同样不能是一段可被改坏的 `/compact` 字符串：选中之后变成
 * 色块，退格整块删掉，和普通输入一眼能分开。
 */
export type Seg =
  | { kind: "text"; value: string }
  | { kind: "ref"; value: string }
  | { kind: "cmd"; value: string }
  // 浏览器"取件"点中的页面元素：`value` 是 CSS 选择器（发给模型的），
  // `label` 是给用户看的短描述（色块上显示的）。发出去时只留选择器。
  | { kind: "elem"; value: string; label: string }
  // 粘贴进来的一大段文字（日志、报错、整个文件）：收成一块，不铺满输入框。
  // `value` 就是原文，发出去原样展开（见 segsToPrompt）。
  | { kind: "paste"; value: string }
  // `@` 选中的应用（见 AppsPage）：`value` 是应用目录（发给模型的），`label`
  // 是应用名（色块上显示的）。发出去展开成"应用在哪、先读 AGENTS.md"。
  | { kind: "app"; value: string; label: string };

/** 斜杠名：字母数字、中文、冒号命名空间。名字里不含 `/`，免得把 /usr/bin 认成命令。 */
export const SLASH_CH = String.raw`[\w\p{L}\p{N}:-]`;
export const SLASH_LEAD_RE = new RegExp(`^/(${SLASH_CH}+)(\\s)([\\s\\S]*)$`, "u");
export const SLASH_SUBMIT_RE = new RegExp(`^/(${SLASH_CH}+)\\s*([\\s\\S]*)$`, "u");

/**
 * 正文里的 `/名字` 标记：技能块发出去就是这样（见 [`segsToPrompt`]），
 * 句首句中一个规则。只认 `names` 里的名字，前面是行首或空白、后面是
 * 空白或结尾 —— `/tmp`、`a/b`、`/usr/bin` 都不算。`index`/`length` 覆盖
 * `/名字` 本身，不含前面那个空白。
 */
export function extractSlashSpans(
  text: string,
  names: ReadonlySet<string>,
): { name: string; index: number; length: number }[] {
  if (names.size === 0) return [];
  const re = new RegExp(`(^|\\s)/(${SLASH_CH}+)(?=\\s|$)`, "gu");
  const out: { name: string; index: number; length: number }[] = [];
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    const name = m[2] ?? "";
    if (!names.has(name)) continue;
    out.push({ name, index: m.index + (m[1] ?? "").length, length: name.length + 1 });
  }
  return out;
}

/** 粘贴这么多就收成一个粘贴块（见 Seg 的 `paste`）：20 行或 2000 字。 */
export function isLongPaste(text: string): boolean {
  if (text.length >= 2000) return true;
  let lines = 1;
  for (let i = text.indexOf("\n"); i >= 0 && lines < 20; i = text.indexOf("\n", i + 1)) lines++;
  return lines >= 20;
}

/** 段落序列里的纯文字部分（补全菜单、空判断用）。 */
export function segsText(segs: Seg[]): string {
  return segs.map((s) => (s.kind === "text" ? s.value : "")).join("");
}

/**
 * 段落序列 → 发出去的消息文本：引用块在**原位**留下 `@路径`。
 *
 * `[约束]` 不能把块的位置丢掉。"把 @a.css 的样式抄给 @b.css" 抹掉标记
 * 之后是"把 的样式抄给"，模型看到的是一句指代不明的话 —— 附件里有那
 * 两个文件也救不回来，它不知道谁抄给谁。顺带，界面重建气泡时也是靠
 * 这些标记把块画回原来的位置。
 */
export function segsToPrompt(segs: Seg[]): string {
  let out = "";
  segs.forEach((s, i) => {
    out += segToken(s, i, segs, out);
  });
  return out;
}

function segToken(s: Seg, i: number, segs: Seg[], before: string): string {
  if (s.kind === "text") return s.value;
  // 命令/技能块两侧必须是空白，否则认不回来（见 [`extractSlashSpans`]）：
  // 用户删掉块后面那个空格接着打字，发出去就是 `/技能创建`。缺哪边补哪边。
  if (s.kind === "cmd") {
    const next = segs[i + 1];
    const padL = before && !/\s$/.test(before) ? " " : "";
    const padR = next && !(next.kind === "text" && /^\s/.test(next.value)) ? " " : "";
    return `${padL}/${s.value}${padR}`;
  }
  if (s.kind === "paste") return s.value;
  // 应用块：告诉模型应用在哪个目录、写法说明在哪 —— 和应用页「修改」预填
  // 的是同一件事，只是可以在任何一句话里点名。
  if (s.kind === "app") return appMark(s.label, s.value);
  // 元素色块:发出去带一个可回认的标记 —— 气泡里据此重新画成同一个
  // 绿色色块（见 Transcript 的 ELEM_MARK_RE）。选择器用反引号裹（选择器
  // 里不会有反引号，最稳），友好描述用【】裹（先滤掉【】和反引号免得
  // 打架）。模型看到的是"【描述】`选择器`"，一眼能懂是哪个元素、选择器多少。
  if (s.kind === "elem") {
    const label = s.label.replace(/[【】`]/g, "").trim();
    // eslint-disable-next-line no-restricted-syntax -- 发给模型的文本，不随界面语言
    return `【${label}】\`${s.value}\``;
  }
  const next = segs[i + 1];
  return mentionToken(s.value, next?.kind === "text" ? next.value : "");
}

/**
 * 把开头的 `/已知名字 ` 收成色块。名字还不完整，原样返回。
 *
 * `exclusive` 是"一条消息只能有一个"的那类名字（可执行 / 可展开的命令）：
 * 已经有一个这样的块时不再收第二个。技能不在其中，几个都行。
 */
export function promoteLeadingCmd(
  segs: Seg[],
  known: Set<string>,
  exclusive: Set<string>,
): Seg[] | null {
  const first = segs[0];
  if (first?.kind !== "text") return null;
  const m = SLASH_LEAD_RE.exec(first.value);
  const [, name, gap, rest] = m ?? [];
  if (name === undefined || gap === undefined || rest === undefined) return null;
  if (!known.has(name)) return null;
  if (exclusive.has(name) && segs.some((s) => s.kind === "cmd" && exclusive.has(s.value))) {
    return null;
  }
  return [{ kind: "cmd", value: name }, { kind: "text", value: gap + rest }, ...segs.slice(1)];
}

/**
 * 引用块 → 正文里的 `@路径`。裸写法认不回来就加引号。
 *
 * 断在哪里由解析器说了算，所以这里直接**拿解析器试一遍**：路径带空格
 * （`@/tmp/报表 (1).xlsx`）、或者后面紧跟着别的字（`@src/a.rs然后改` ——
 * 中文不写空格，这很常见）都会被吞掉半截，只有引号形式才回得来。
 */
export function mentionToken(path: string, after = ""): string {
  const bare = `@${path}`;
  const [span] = extractMentionSpans(bare + after);
  const intact = span?.path === path && span.index === 0 && span.length === bare.length;
  return intact ? bare : `@"${path}"`;
}

/** 与 `mentions.rs` 的 `is_stop_punct` 对齐：这些字符在路径里几乎不会出现。 */
// eslint-disable-next-line no-restricted-syntax -- 解析规则用的标点集合（与内核对齐），不是界面文案
const MENTION_STOP = new Set("，。；：、！？）（「」《》“”");

/**
 * `@` 前面这个字符算不算边界（与 `mentions.rs` 的 `is_mention_boundary`
 * 对齐 —— 内核认不认和界面画不画必须是同一条规则）。
 *
 * 反着定义：只有 ASCII 标识符字符才**不是**边界，那正是 `me@example.com`
 * 的形状。中文不写空格，"读下@src/a.rs" 里的 `下` 必须算边界。
 */
const MENTION_GLUE = /[A-Za-z0-9._%+-]/;

/**
 * 正文里一段 `@路径` 标记。`index`/`length` 覆盖整段 token（含 `@` 和引号）。
 *
 * 规则跟内核 `mentions::extract` 对齐：邮箱、行内代码、中文口语不当引用。
 */
export interface MentionSpan {
  path: string;
  index: number;
  length: number;
}

/** 长得像路径才画成块 —— `@这里` 这种口语必须留在原文里。 */
export function mentionLooksLikePath(s: string): boolean {
  if (!s) return false;
  if (s.includes("/") || s.includes("\\") || s.startsWith(".") || s.startsWith("~")) return true;
  return /^[A-Za-z0-9_.-]+$/.test(s);
}

export function mentionTrimPunct(s: string): string {
  return s.replace(/[.,;:!?)"']+$/, "");
}

/**
 * 从用户气泡正文里挑出 `@路径` 标记，好把块画回原位。
 *
 * 发送时乐观气泡带着 `files`；切会话后界面按历史重画。二进制、目录、
 * 读失败的引用不会落成 `user_file` 附件，`files` 就是空的 —— 但标记还
 * 在正文里（见 segsToPrompt），靠它重建，不能只拿附件当白名单。
 */
export function extractMentionSpans(text: string): MentionSpan[] {
  const spans: MentionSpan[] = [];
  let inFence = false;
  let offset = 0;
  const lines = text.split("\n");
  for (let li = 0; li < lines.length; li++) {
    const line = lines[li] ?? "";
    if (line.trimStart().startsWith("```")) {
      inFence = !inFence;
    } else if (!inFence) {
      let i = 0;
      let inTick = false;
      let prevBoundary = true;
      while (i < line.length) {
        const c = line[i] ?? "";
        if (c === "`") {
          inTick = !inTick;
          prevBoundary = true;
          i += 1;
          continue;
        }
        if (inTick || c !== "@" || !prevBoundary) {
          prevBoundary = !MENTION_GLUE.test(c);
          i += 1;
          continue;
        }
        if (line[i + 1] === '"') {
          const start = i + 2;
          const end = line.indexOf('"', start);
          if (end >= 0) {
            const raw = line.slice(start, end);
            if (raw.trim()) {
              spans.push({ path: raw, index: offset + i, length: end + 1 - i });
            }
            i = end + 1;
            prevBoundary = false;
            continue;
          }
        }
        let j = i + 1;
        while (j < line.length) {
          const ch = line[j] ?? "";
          if (/\s/u.test(ch) || MENTION_STOP.has(ch)) break;
          j += 1;
        }
        const raw = line.slice(i + 1, j);
        const cleaned = mentionTrimPunct(raw);
        if (mentionLooksLikePath(cleaned)) {
          spans.push({ path: cleaned, index: offset + i, length: 1 + cleaned.length });
        }
        i += 1 + raw.length;
        prevBoundary = false;
      }
    }
    offset += line.length + 1;
  }
  return spans;
}

/** 正文里一段"页面元素"标记 `【描述】\`选择器\``（见 [`segsToPrompt`]）。 */
export interface ElemSpan {
  label: string;
  selector: string;
  index: number;
  length: number;
}

/**
 * 从正文里挑出元素标记，好把色块画/放回原位。
 *
 * `[约束]` 只有这一份实现。输入框放回（[`promptToSegs`]）和气泡渲染
 * （Transcript）都用它 —— 两处各写一份正则，改了标记格式只会有一边跟上，
 * 表现是"发出去能显示、撤回回来变裸文字"（真出过）。
 *
 * 正则每次新建:带 `g` 的正则有 `lastIndex` 状态，做成模块级常量给两个
 * 调用方共用，交错调用时会互相把游标顶掉。
 */
export function extractElemSpans(text: string): ElemSpan[] {
  const re = /【([^】]*)】`([^`]+)`/g;
  const out: ElemSpan[] = [];
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    out.push({
      label: m[1] ?? "",
      selector: m[2] ?? "",
      index: m.index,
      length: m[0].length,
    });
  }
  return out;
}

/**
 * 应用块发出去的样子：模型看得懂的一句话，同时是一个认得回来的标记
 * （见 [`extractAppSpans`]，气泡、放回输入框都靠它画回色块）。
 */
function appMark(name: string, dir: string): string {
  const clean = name.replace(/[“”]/g, "").trim();
  // 怎么展示直接写在这里：不指望模型记得 AGENTS.md（读过的旧版、没读的都有），
  // 不写的话它会拿 PreviewFile / 浏览器开 index.html，离开 Riot 就画错。
  return `the Riot app “${clean}” (${dir} — read its AGENTS.md first; to show it, write a \`\`\`app block containing this directory)`;
}

/** 正文里一段应用标记（见 [`appMark`]）。 */
export interface AppSpan {
  name: string;
  dir: string;
  index: number;
  length: number;
}

/** 从正文里挑出应用标记。正则每次新建，理由同 [`extractElemSpans`]。 */
export function extractAppSpans(text: string): AppSpan[] {
  // 尾巴可有可无：早先发出去的标记没有"怎么展示"那半句，也得认得回来。
  const re = /the Riot app “([^”\n]*)” \(([^\n]+?) — read its AGENTS\.md first(?:; to show it, write a `{3}app block containing this directory)?\)/g;
  const out: AppSpan[] = [];
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    out.push({ name: m[1] ?? "", dir: m[2] ?? "", index: m.index, length: m[0].length });
  }
  return out;
}

/**
 * 会话标题的首句截断：应用块的标记换成 `@名称`，去首尾空白，取前 40 个字符。
 *
 * 和宿主的 `title_excerpt`（crates/riot-kernel/src/session.rs）是同一条规则。
 * 发出第一句的瞬间界面先自己填一个标题，等宿主的会话表回来再对齐 —— 两边
 * 规则不一样的话，侧栏会先闪一下 `the Riot app “…” (/Users/…` 那串给模型看
 * 的标记。之后宿主还会请模型按这句话起个名字换上，那时侧栏再变一次。
 */
export function titleExcerpt(text: string): string | null {
  let plain = "";
  let at = 0;
  for (const span of extractAppSpans(text)) {
    plain += `${text.slice(at, span.index)}@${span.name}`;
    at = span.index + span.length;
  }
  plain += text.slice(at);
  const t = plain.trim();
  // 按码点截，和 Rust 的 `chars().take(40)` 一致（slice 是按 UTF-16 单元）。
  return t ? Array.from(t).slice(0, 40).join("") : null;
}

/**
 * 发出去的正文 → 段落：块在原位留下的标记（见 [`segsToPrompt`]）还原成块。
 *
 * `[约束]` 文本 → 块只有这一个入口。气泡渲染（Transcript 的 UserText）、
 * 放回输入框（撤回、改排队项）、改已发消息都走这里 —— 三处各认各的，
 * 结果是同一条消息气泡里是块、撤回回来变裸文字，或者反过来（都真出过）。
 *
 * - 元素标记最先切：选择器里可能有 `@`、`/`，不能让后两层吃进去。
 * - `/名字` 只认 `slashNames` 里的（可以出现在正文里的技能，见
 *   hooks/useSlashNames），句首句中一个规则。可执行的命令不在名单里：
 *   它们发出去的是展开结果，正文里不会留下 `/名字`。
 * - `@路径` 按 [`extractMentionSpans`]。
 * - `refs` 里正文没留下标记的引用（老消息、用户把标记删了）补在末尾 ——
 *   丢掉的话模型就看不到那个文件了。`skip` 里的不补（放回输入框时草稿
 *   里已经有的）。
 *
 * 粘贴块不还原：发出去就是原文，认不回边界。
 */
export function promptToSegs(
  text: string,
  opts: { refs?: string[]; skip?: string[]; slashNames?: ReadonlySet<string> } = {},
): Seg[] {
  const { refs = [], skip = [], slashNames = new Set<string>() } = opts;
  const segs: Seg[] = [];
  const seen = new Set<string>();

  const pushText = (src: string) => {
    const spans = [
      ...extractSlashSpans(src, slashNames).map((m) => ({
        index: m.index,
        length: m.length,
        seg: { kind: "cmd", value: m.name } as Seg,
      })),
      ...extractMentionSpans(src).map((m) => ({
        index: m.index,
        length: m.length,
        seg: { kind: "ref", value: m.path } as Seg,
      })),
    ].sort((a, b) => a.index - b.index);
    let last = 0;
    for (const m of spans) {
      if (m.index < last) continue;
      if (m.index > last) segs.push({ kind: "text", value: src.slice(last, m.index) });
      segs.push(m.seg);
      if (m.seg.kind === "ref") seen.add(m.seg.value);
      last = m.index + m.length;
    }
    if (last < src.length) segs.push({ kind: "text", value: src.slice(last) });
  };

  // 元素和应用两种标记一起按位置排：一条消息里可能都有。
  const blocks: { index: number; length: number; seg: Seg }[] = [
    ...extractElemSpans(text).map((e) => ({
      index: e.index,
      length: e.length,
      seg: { kind: "elem", value: e.selector, label: e.label } as Seg,
    })),
    ...extractAppSpans(text).map((a) => ({
      index: a.index,
      length: a.length,
      seg: { kind: "app", value: a.dir, label: a.name } as Seg,
    })),
  ].sort((a, b) => a.index - b.index);
  let last = 0;
  for (const b of blocks) {
    if (b.index < last) continue;
    if (b.index > last) pushText(text.slice(last, b.index));
    segs.push(b.seg);
    last = b.index + b.length;
  }
  if (last < text.length) pushText(text.slice(last));

  for (const r of refs) {
    if (!mentionCovers(seen, r) && !skip.includes(r)) segs.push({ kind: "ref", value: r });
  }
  return segs;
}

/** 历史附件里的绝对路径，和正文里的相对 `@src/a.rs` 算同一个文件。 */
export function mentionCovers(seen: Set<string>, file: string): boolean {
  if (seen.has(file)) return true;
  for (const p of seen) {
    if (file.endsWith(`/${p}`) || file.endsWith(`\\${p}`) || p.endsWith(`/${file}`) || p.endsWith(`\\${file}`)) {
      return true;
    }
  }
  return false;
}

