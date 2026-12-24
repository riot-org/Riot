/**
 * Bridge 层 —— 前端与宿主之间唯一的通道。
 *
 * [约束] 这是整个 `src/` 里唯一允许 import `@tauri-apps/api` 的目录。
 * 其余代码只能 import 本模块导出的函数。违反这条会让前端无法在浏览器里
 * 单独跑起来（调试、Storybook、组件测试全部失效），也让 mock 无处下手。
 *
 * 这条约束由 eslint 强制，见 eslint.config.js：静态 import 归
 * no-restricted-imports，`await import(...)` 归 no-restricted-syntax ——
 * 只配前者的话，逃逸会从动态那半漏过去（曾漏进过一处系统通知）。
 *
 * 命令与通道走 `transport/`（桌面是 Tauri IPC，浏览器是 WebSocket），
 * 本文件不直接碰 `@tauri-apps/api/core`。仍直接 import 的只剩桌面独有的
 * 插件（对话框、打开文件、窗口、拖放），每一处都带浏览器里的替代实现。
 */

import {
  type HostAppearance,
  type HostChannel,
  type LinkStatus,
  TransportDisconnected,
  host,
  transport,
  webTransport,
} from "./transport";

export { host, TransportDisconnected };
export type { HostAppearance, LinkStatus };
export {
  HostError,
  describeError,
  isHostError,
  renderUiError,
  renderUiText,
  splitUiError,
} from "./errors";
export type { SplitError, UiErrorPayload, UiTextPayload } from "./errors";
import type { HostCommand } from "./commands";
import { type UiErrorPayload, type UiTextPayload, toHostError } from "./errors";
import { t } from "../i18n";

import type {
  AgentError,
  AgentEvent,
  ApiProtocol,
  ContextBreakdown,
  ContextItem,
  ForkFiles,
  ForkPreview,
  ForkWorktree,
  OpenaiApi as GeneratedOpenaiApi,
  BackgroundTaskStatus as GeneratedBackgroundTaskStatus,
  BackgroundTaskView as GeneratedBackgroundTaskView,
  FileChange,
  GitChanges,
  ImageInput as GeneratedImageInput,
  McpServerStatus as GeneratedMcpServerStatus,
  Message,
  MissedRun,
  Nudge as GeneratedNudge,
  PendingAsk,
  PermissionAsk,
  PermissionMode,
  PermissionResponse,
  QueuedSummary as GeneratedQueuedSummary,
  RestorePreview,
  RestoreResult,
  TurnChanges,
  RunTargetSpec,
  ScheduleDraft,
  ScheduleModel,
  SchedulePatch,
  ScheduleRun,
  ScheduleRunRecord,
  ScheduledTask,
  SkipWindow,
  ThinkingEffort,
  UserEnvGroup,
  ThinkingPolicy as GeneratedThinkingPolicy,
  WhenSpec,
  SessionSecretInfo,
} from "./generated";

export type {
  AgentEvent,
  ContextBreakdown,
  ContextItem,
  ForkFiles,
  ForkWorktree,
  FileChange,
  GitChanges,
  Message,
  MissedRun,
  PendingAsk,
  PermissionAsk,
  PermissionMode,
  PermissionResponse,
  RestorePreview,
  RestoreResult,
  TurnChanges,
  RunTargetSpec,
  ScheduleDraft,
  ScheduleModel,
  SchedulePatch,
  ScheduleRun,
  ScheduleRunRecord,
  ScheduledTask,
  SkipWindow,
  WhenSpec,
};

/* ── IPC 期限 ───────────────────────────────── */

/**
 * 宿主没按时回话。
 *
 * 单独一个类型而不是裸 `Error`：调用方要能分开处理"宿主说不行"和
 * "宿主一声不吭" —— 前者的文案由宿主给（已经是给人看的话），后者
 * 得由前端自己解释，且多半还要提示"这一步的结果不明，可以重试"。
 */
export class IpcTimeoutError extends Error {
  /** 超时的那条命令名。排查时唯一有用的线索，别丢。 */
  readonly command: string;
  readonly timeoutMs: number;

  constructor(command: string, timeoutMs: number) {
    super(t("errors.ipcTimeout", { command, seconds: Math.round(timeoutMs / 1000) }));
    this.name = "IpcTimeoutError";
    this.command = command;
    this.timeoutMs = timeoutMs;
  }

  /** 调用方普遍用 `String(e)` 铺文案；别让用户看到 "IpcTimeoutError: " 前缀。 */
  override toString(): string {
    return this.message;
  }
}

/** 这个错误是不是"宿主没回"。catch 到的是 unknown，收在这里判。 */
export function isIpcTimeout(e: unknown): e is IpcTimeoutError {
  return e instanceof IpcTimeoutError;
}

/**
 * 只碰宿主内存或本地小文件的命令。正常都在毫秒级，15 秒是给
 * 冷启动、磁盘忙、机器在换页留的余量，不是期望值。
 */
const T_FAST = 15_000;
/** 要起进程、走网络、翻整个仓库的命令。 */
const T_SLOW = 60_000;
/** 真会跑很久的（内核拿模型做一次摘要）。仍然给期限，理由见 `invoke`。 */
const T_MODEL = 600_000;
/**
 * 不设期限：这些命令**本来就**在等用户点系统对话框（UAC、授权框），
 * 或者在下载几十上百兆。给它们设期限等于让"用户去倒了杯咖啡"变成
 * 一条错误提示，而后台那件事还在跑。
 */
const NO_DEADLINE = null;

/**
 * 带期限的 `invoke`。
 *
 * `[约束]` bridge 里的每一条命令都必须走这里 —— 名字故意盖住
 * `@tauri-apps/api` 那个原版（它以 `tauriInvoke` 引入），新加的调用
 * 照着周围写就自动有期限，不会悄悄漏一条裸 `invoke` 出去。
 *
 * 为什么必须有期限：Tauri 的 `invoke` 在宿主那头没有回话时**永远不会
 * settle**（内核卡死、命令被 ACL 静默丢掉、宿主任务 panic 在了没人接的
 * 地方）。一个永不 settle 的 promise 意味着调用方的 `finally` 永远不跑，
 * 而这类失败一声不响：最贵的一处是 `useSession` 的 `ensureInflight` ——
 * 那把锁卡住之后，看门狗、切回前台、窗口聚焦三条重连路径同时失效，
 * 界面从此停在「正在生成」，没有任何错误可看。
 *
 * 超时不代表宿主没在做那件事，只代表"前端不再等下去了" —— 所以拿到
 * 这个错误时不能默认"那件事没发生"，见 `useSession` 的 sendFailureText。
 *
 * 定时器必须在 settle 时清掉：这些命令里有每秒一次的轮询（browser_state）
 * 和每帧一次的输入（browser_input），留一串挂着的定时器，页面在后台
 * 被节流时会攒成一批一起烧。
 */
function invoke<T>(
  command: HostCommand,
  args?: Record<string, unknown>,
  timeoutMs: number | null = T_FAST,
): Promise<T> {
  // 宿主的拒绝值是 UiError 的 JSON，这里统一包成 HostError —— 它的
  // `toString()` 就是按当前语言查出来的文案，调用方 `String(e)` 直接上屏。
  const call = transport.invoke<T>(command, args).catch((e: unknown) => {
    throw toHostError(e);
  });
  if (timeoutMs === null) return call;
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(
      () => reject(new IpcTimeoutError(command, timeoutMs)),
      timeoutMs,
    );
    call.then(
      (v) => {
        window.clearTimeout(timer);
        resolve(v);
      },
      (e: unknown) => {
        window.clearTimeout(timer);
        reject(e);
      },
    );
  });
}

/** 服务方协议。决定请求格式、认证头和哪些采样参数可发送。
 * 生成类型的别名，不是第二份定义 —— 手写一份的话，Rust 侧加变体时
 * 这边不会有任何报错，只会在运行时变成一个"未知协议"。 */
export type Protocol = ApiProtocol;

/** OpenAI 协议下的接口形态。生成类型的别名，同 Protocol 的理由。 */
export type OpenaiApi = GeneratedOpenaiApi;

/**
 * 采样参数。每个字段三态，和宿主的 `config::Sampling` 逐字段对应：
 *
 * - 键不在（`undefined`）= 继承下一层（会话 → 模型 → 服务方 → 不发）
 * - `null` = 显式不发这个参数，用模型自己的默认值
 * - 数字 = 就用这个值
 *
 * `[约束]` `undefined` 和 `null` 在这里含义相反，不能用 `??` 抹平 ——
 * 抹平之后"用模型默认"就退化成"继承"，上层设的值会重新漏下来。
 */
export interface Sampling {
  temperature?: number | null;
  topP?: number | null;
  /** 仅 Anthropic 协议发送。 */
  topK?: number | null;
  maxOutputTokens?: number | null;
}

/** 思考力度档。取值与 OpenAI 的 reasoning_effort 对齐，DeepSeek / GLM 也认。
 * 生成类型（riot-protocol 的 ThinkingEffort）的别名，同 Protocol 的理由。 */
export type ThinkingLevel = ThinkingEffort;

/**
 * 会话级思考策略。生成类型的别名（同 Protocol 的理由）：
 * - disabled：显式关闭思考（部分端点不支持，如 GLM-5.3 / OpenAI 官方）；
 * - fixed：每次请求固定档位（默认 high）。
 */
export type ThinkingPolicy = GeneratedThinkingPolicy;

/** 一个模型服务方。**不含 API key** —— 密钥存宿主侧的 auth.json。 */
export interface ProviderConfig {
  id: string;
  name: string;
  protocol: Protocol;
  /**
   * OpenAI 下的接口形态。缺省 = Chat Completions。Anthropic 忽略。
   * 形态决定报文，路径只负责拼 URL。
   */
  openaiApi?: OpenaiApi;
  /** 接口主机，可以带前缀路径。 */
  baseUrl: string;
  /**
   * 接口路径，如 `/v1/chat/completions`。空 = 按主机猜。
   *
   * 可配置的理由:各家的根路径对不上。智谱的对话在
   * `/api/paas/v4/chat/completions`（带 /v1 就 404），而它的完整模型清单偏偏在
   * `/api/paas/v4/v1/models`。猜错的表现是一个 404，报错里没有任何线索指向路径。
   */
  apiPath?: string;
  /** 读 key 的环境变量名，同时是 auth.json 里的存储键。 */
  apiKeyEnv: string;
  /** 已添加的模型（手动或从 /models 接口挑的）。 */
  models: ModelConfig[];
  fallbackModel?: string | null;
  /** 这个服务方的采样参数。会话可以临时覆盖单个字段。 */
  sampling: Sampling;
  /**
   * 每次请求额外带上的 HTTP 头。值里的 `${session_id}` /
   * `${conversation_id}` 会在发请求时换成当前会话 ID。
   */
  extraHeaders?: Record<string, string>;
}

/**
 * 一个模型的配置。
 *
 * 能力和采样参数属于模型，不属于服务方 —— 同一家同时有视觉模型和纯文本模型
 * 是常态（智谱的 glm-4.6v 能看图、glm-5.2 不能）。按服务方记的话，为了把前者
 * 配成视觉兼容模型就得给整家打开，于是和后者聊天时截图也会被当成图片发出去，
 * 服务方回一句「messages.content.type 参数非法」——而那句话完全不指向截图。
 */
export interface ModelConfig {
  /** 发给服务方的模型名。 */
  id: string;
  /** 显示名。空 = 直接显示 id。 */
  name?: string;
  /** 能收图片。 */
  vision?: boolean;
  /**
   * 上下文窗口有多大（token）。省略 = 没填，压缩阈值走设置里那个全局数。
   *
   * 填的是**窗口**而不是压缩阈值：窗口是模型文档上查得到的客观数字，阈值
   * 要先知道内部给回复和总结各留了多少才推得出来。宿主拿窗口减去这两笔
   * 预留算出阈值。
   */
  contextWindow?: number;
  /** 这个模型的采样参数。空字段继承 provider 的。 */
  sampling?: Sampling;
  /** 单价（每百万 token），用来估算会话花费。币种由用户自己定。 */
  price?: ModelPrice;
}

export interface ModelPrice {
  input: number;
  output: number;
  /** 命中缓存的输入。没填按普通输入算。 */
  cacheRead?: number;
}

/**
 * 按单价估算花费。`input` 含命中缓存的部分，`cacheRead` 单独按缓存价算。
 */
export function estimateCost(
  t: { input: number; output: number; cacheRead: number },
  p: ModelPrice,
): number {
  const fresh = Math.max(0, t.input - t.cacheRead);
  const cachePrice = p.cacheRead ?? p.input;
  return (fresh * p.input + t.cacheRead * cachePrice + t.output * p.output) / 1_000_000;
}

/** 联网能力。抓取和搜索分开开关。 */
export interface WebConfig {
  /** 允许 WebFetch 抓网页。 */
  fetchEnabled: boolean;
  /** 允许 WebSearch 搜索。空地址走内置实例。 */
  searchEnabled: boolean;
  /** 覆盖内置 SearXNG 的地址。空 = 用内置。 */
  searxngUrl: string;
  /** 蒸馏网页正文的辅助模型，格式 `providerId/model`。空 = 不蒸馏。 */
  distillModel: string;
}

/**
 * 一个 MCP 服务器（stdio 传输）。
 *
 * `id` 进工具名（`mcp__<id>__…`）和权限规则 —— 改了它等于换了一批工具名，
 * 用户点过的"总是允许"全部失配。
 */
export interface McpServerConfig {
  /** 稳定标识，只能用字母数字、- 和 _。 */
  id: string;
  /** 显示名。空 = 显示 id。 */
  name?: string;
  /** 启动命令，如 `npx`、`uvx` 或可执行文件路径。 */
  command: string;
  args?: string[];
  /** 附加环境变量（API key 之类）。 */
  env?: Record<string, string>;
  /** 关掉 = 进程停掉、工具消失，但配置留着。 */
  enabled?: boolean;
}

/**
 * 一条收藏的提示词。设置里维护，会话设置里挑一条填进「系统提示词」。
 *
 * 会话存的是正文副本而不是这条的 id：改一条预设不该悄悄改掉已有会话的行为。
 */
export interface PromptPreset {
  /** 稳定标识，只用于界面定位。 */
  id: string;
  /** 显示名。宿主在空的时候不发这个字段 —— 界面拿正文首行顶上。 */
  title?: string;
  /** 正文。选中时原样填进会话的系统提示词。 */
  body: string;
}

/** 应用配置，整个结构持久化到 config.json。 */
export interface AppConfig {
  providers: ProviderConfig[];
  activeProvider: string;
  activeModel: string;
  /** 最近打开过的项目目录，最近的在前。 */
  projects: string[];
  /** 新会话的默认权限模式。缺字段走宿主的出厂档（`default_permission_mode`）。 */
  defaultMode?: PermissionMode | null;
  /** 权限弹窗等多久算超时（秒）。超时按拒绝处理，宿主侧夹在 5–3600。 */
  askTimeoutSecs: number;
  /** 单轮最多自主往返多少步。到顶停下等用户。宿主侧夹在 1–1000。 */
  maxTurns: number;
  web: WebConfig;
  /** MCP 服务器。连接是应用级的（会话共享），工具每轮快照。 */
  mcpServers: McpServerConfig[];
  /**
   * 插件注册表。前端**不直接改它**（装、卸、启停走 `plugins_*` 命令，
   * 宿主顺带重连 MCP）；这里只是让 `setConfig` 整体回传时不丢字段。
   */
  plugins?: unknown[];
  /** 插件市场列表。改它走 `pluginsSetMarketplaces`。 */
  pluginMarketplaces?: MarketplaceConfig[];
  /** 收藏的提示词。老配置可能没有这个字段。 */
  prompts?: PromptPreset[];
  /** 历史估算超过这个 token 数时自动摘要压缩。宿主侧夹在 8k–1M。 */
  compactThresholdTokens: number;
  /**
   * 视觉兼容模型，格式 `providerId/model`。
   *
   * 主模型收不了图片时，用它把图片转成文字再交给主模型。空 = 不转，
   * 截图工具会直接说去配一下。
   */
  visionModel: string;
  /**
   * 子 agent 的便宜模型，格式 `providerId/model`。空 = 跟主模型。
   *
   * 只有只读侦察（`explore`）会走它 —— 那类任务只汇报不改东西，但吃掉的
   * token 往往比主对话还多。会改代码的 `general-purpose` 始终跟主模型。
   */
  subagentModel: string;
  /**
   * 命令的 OS 级隔离。
   *
   * 不只是安全设置：权限决策链里"沙箱内自动放行"那一档要它开着才成立，
   * 关掉之后每个非只读命令又回到"要么弹窗、要么全部放行"的二选一。
   *
   * 出厂档按平台分（见宿主的 `SandboxMode::default`）：macOS 用系统自带的
   * sandbox-exec，装好就能用，默认隔离；Windows 那套要先提权装一次，没装
   * 的时候开着也激活不了，默认不隔离。没有实现的平台激活时自动降级。
   */
  sandbox: SandboxMode;
  /**
   * 沙箱内额外可读的路径（Windows 的 allowRead，手填，每行一条的语义）。
   * per-user 工具（nvm、conda、`pip install --user`……）沙箱内默认打不开，
   * 需要谁填谁；macOS 读本就全开，用不上。老配置可能没有这个字段。
   */
  sandboxAllowRead?: string[];
  /**
   * 历史会话回忆：系统提示词把本项目的会话摘录目录指给模型。关掉只影响
   * "翻别的会话"；每个会话自己的摘录照常维护（压缩归档靠它）。
   * 默认开。老配置可能没有这个字段（缺 = 开）。
   */
  sessionRecall?: boolean;
  /** 一轮做完时的收尾卡片（NextStep 工具）。默认开。 */
  nextStep?: boolean;
  /**
   * 远程访问（网页版）。老配置可能没有这个字段（缺 = 关）。令牌不在
   * 配置里，看 `remoteStatus()`。
   */
  remote?: RemoteConfig;
}

/** 远程访问服务的配置，对应宿主 `config::RemoteConfig`。 */
export interface RemoteConfig {
  enabled: boolean;
  /** `loopback` 只听 127.0.0.1（配隧道 / 代理）；`lan` 听所有网卡。 */
  bind: "loopback" | "lan";
  port: number;
}

export const DEFAULT_REMOTE: RemoteConfig = { enabled: false, bind: "loopback", port: 7823 };

export type SandboxMode = "workspaceWrite" | "workspaceWriteNoNet" | "off";

/** 侧边栏里的一个会话。会话从创建起绑定 root，永不改变。 */
export interface SessionInfo {
  id: string;
  root: string;
  /**
   * 会话的名字。手动改的优先；否则是模型按第一句话起的名字，起名之前（或
   * 没起出来）是第一句话的开头。还没说过话是 null。模型起的名字晚一两秒
   * 才到，到了宿主会广播 `sessions_changed`。
   */
  title: string | null;
  seq: number;
  /** 会话级采样覆盖。空字段 = 继承模型/服务方那两层。 */
  sampling: Sampling;
  /**
   * 宿主侧的当前权限档（动手之前问不问）。UI 显示必须以它为准，不能拿全局
   * 默认值顶替。从不是 `"plan"` —— 规划是另一个维度，见 `planning`。
   */
  mode: PermissionMode;
  /**
   * 在不在规划模式（工作方式）。和权限档各管各的：进出规划不动权限档，换
   * 权限档也不动它。显示以宿主为准。
   */
  planning: boolean;
  /** 会话级思考策略。 */
  thinking: ThinkingPolicy;
  /** 多任务模式：主 agent 只协调，实质工作交给后台子 agent。显示以宿主为准。 */
  multitask: boolean;
  /** 会话级 Python 虚拟环境（venv 根目录）。null = 宿主默认环境。 */
  pythonVenv: string | null;
  /** 会话级追加的系统提示词。null = 只用内置提示词。 */
  systemPrompt: string | null;
  /** 这个会话用的服务方。显示和发轮必须以它为准，不能拿全局 activeProvider 顶替。 */
  provider: string;
  /** 这个会话用的模型。理由同 provider。 */
  model: string;
  /** 此刻有没有轮子在跑。侧栏给后台忙碌的会话画指示点用。 */
  busy: boolean;
  /** 回合停在等用户决定（权限确认、提问、表单）。侧栏画"等你处理"。 */
  awaitingUser: boolean;
  /** 从哪个会话的哪一轮分叉出来的。不是分叉出来的为 null。 */
  forkedFrom: ForkOrigin | null;
  /** 创建时刻（Unix 毫秒）。 */
  createdAtMs: number;
}

/** 分叉来源。 */
export interface ForkOrigin {
  session: string;
  /** 新会话历史的最后一条（内核消息 id）。 */
  message: string;
  /** 新会话在独立的 git worktree 里。 */
  worktree?: ForkWorktree | null;
}

/** 会话属于哪个项目：worktree 会话的根是 worktree 目录，但它属于原项目。 */
export function projectRootOf(s: Pick<SessionInfo, "root" | "forkedFrom">): string {
  return s.forkedFrom?.worktree?.projectRoot ?? s.root;
}

export interface ConfigStatus {
  config: AppConfig;
  /** provider id → "env" | "saved"。没配 key 的 provider 不出现。 */
  keyStatus: Record<string, string>;
  configPath: string;
  /** 本次启动时配置读不懂，原文件被挪到了这里。正常启动没有这个字段。 */
  configBackup?: string | null;
  /** 官方市场的 id。这一条不能移除（可以停用），设置页据此不给它「移除」键。 */
  officialMarketplace: string;
}

/** 指定服务方有没有可用的 key。不传则看当前全局激活的那家。 */
export function hasActiveKey(s: ConfigStatus, providerId = s.config.activeProvider): boolean {
  return Boolean(s.keyStatus[providerId]);
}

/** 事件流句柄。取消订阅只是停止分发，不会中断内核 —— 中断要显式调 interrupt。 */
export interface Subscription {
  unsubscribe(): void;
  /**
   * 宿主已经挂上这个 channel。之后的事件不会再进旧出口。
   *
   * 拉历史必须等它：并行的话，结束事件可能还打在已经没人听的旧
   * channel 上，而历史快照里 busy 仍是 true —— 界面就停在转圈。
   */
  ready: Promise<void>;
}

/**
 * 订阅序号。每次订阅取一个更大的值，宿主靠它分辨新旧。
 *
 * `[约束]` 必须单调递增，且**全局**唯一（不是每个会话一份）—— 同一个
 * 会话先后两次订阅要能比出先后，这是它唯一的用途。
 */
let subscribeEpoch = 0;

/**
 * 订阅一个会话的事件流。
 *
 * 用 `Channel` 而不是全局 `emit`：后者底层是拼 JS 字符串然后 eval，
 * 官方文档明说不适合高吞吐。Channel 保证有序，且能跨 command 长期持有。
 *
 * `[约束]` 必须带 `epoch`。两次订阅在宿主侧是两个并发任务，落地顺序
 * 没有保证；不带序号的话，先发的那次可能后落地，宿主于是把事件发给
 * 一个前端已经弃用的 channel —— 表现为发完消息永远转圈。见
 * `AppState::attach_sink`。
 */
export function subscribeSession(
  sessionId: string,
  onEvent: (event: AgentEvent) => void,
  onError?: (message: string) => void,
): Subscription {
  let active = true;
  const epoch = ++subscribeEpoch;
  const channel: HostChannel<AgentEvent> = transport.channel<AgentEvent>();
  channel.onmessage = (event) => {
    if (active) onEvent(event);
  };

  // [约束] 这里必须处理失败。之前写的是 `void invoke(...)`，于是订阅被
  // ACL 拒绝时什么都不发生 —— 界面正常显示、发消息也不报错，只是永远
  // 收不到任何事件。那个 bug 藏了整整一个开发回合。
  const ready = invoke("subscribe_session", { sessionId, epoch, onEvent: channel }).then(
    () => undefined,
    (e: unknown) => {
      if (active) onError?.(String(e));
    },
  );

  return {
    unsubscribe() {
      active = false;
      channel.dispose?.();
    },
    ready,
  };
}

/**
 * 发一轮用户输入。
 *
 * 立刻返回，不等这一轮跑完 —— 整轮可能要几分钟，等待期间用户按不了停止键。
 * 结果全部走事件流。
 *
 * 返回排队条目 id：上一轮还在跑时消息进插话队列（排队面板靠这个 id
 * 跟踪它，内核注入后回流的消息也用同一个 id）；`null` = 直接开轮了。
 */
export function sendTurn(
  sessionId: string,
  text: string,
  images: ImageInput[] = [],
  /** 输入框里选中的文件引用（那些块），项目内相对路径。 */
  refs: string[] = [],
  /** 这条消息是哪个按钮发的（「构建」/「并行构建」）。普通发送不传。
   *  内核据此在正文后附指示；正文只是给人看的一句短话。 */
  nudge?: Nudge,
): Promise<string | null> {
  // 宽期限：这条要等宿主把会话历史水合起来（长会话是一次磁盘读 + 反
  // 序列化）。超时会被上层当成"没发出去"，而这条命令误判的代价最大 ——
  // 宁可多等，也不能让一条已经进了队列的消息在界面上显示成失败。
  return invoke<string | null>(
    "send_turn",
    { sessionId, text, images, refs, ...(nudge ? { nudge } : {}) },
    T_SLOW,
  );
}

/** 丢掉这条助手回复及其后的一切，从它前面那条用户消息再跑一轮。 */
export function regenerateTurn(sessionId: string, messageId: string): Promise<void> {
  return invoke("regenerate_turn", { sessionId, messageId }, T_SLOW);
}

/**
 * 编辑一条用户提问并从它重新开始（Cursor 编辑气泡后发送的同款）：换掉
 * 它的文字（以及可选的图片）、丢掉它之后的一切、再跑一轮。
 * `images` 不传则图片原位保留；传了就整表替换（空数组 = 全删）。
 */
export function resendTurn(
  sessionId: string,
  messageId: string,
  text: string,
  images?: ImageInput[],
): Promise<void> {
  return invoke("resend_turn", { sessionId, messageId, text, images }, T_SLOW);
}

/**
 * 上下文编辑：把一条历史消息的文本段替换成新文本。
 *
 * 思考、工具调用/结果、`@` 引用原位保留。`images` 不传则图片不动；
 * 传了就整表替换。之后的轮次模型看到的就是改过的历史。空闲时才能做。
 */
export function editMessage(
  sessionId: string,
  messageId: string,
  text: string,
  images?: ImageInput[],
): Promise<void> {
  return invoke("edit_message", { sessionId, messageId, text, images });
}

/**
 * 上下文删除：按"轮"成对删 —— 这条消息所属的提问，连同它引出的全部
 * 回应（工具调用、结果、回复）一起从历史移除。提问没有得到任何回应
 * （被停止/出错）时就只删提问自己。空闲时才能做，忙时宿主会拒绝。
 */
export function deleteMessage(sessionId: string, messageId: string): Promise<void> {
  return invoke("delete_message", { sessionId, messageId });
}

/** 回退预览：会动哪些文件、有没有手改、哪些跳过。 */
export function restorePreview(
  sessionId: string,
  messageId: string,
): Promise<RestorePreview> {
  return invoke<RestorePreview>("restore_preview", { sessionId, messageId }, T_SLOW);
}

/** 丢掉这条用户提问的回复及之后的对话，文件回到它发出时。提问留下。 */
export function restoreCheckpoint(
  sessionId: string,
  messageId: string,
): Promise<RestoreResult> {
  return invoke<RestoreResult>("restore_checkpoint", { sessionId, messageId }, T_SLOW);
}

/** 把最近一次 Restore 撤回去（文件 + 被截掉的对话）。 */
export function redoCheckpoint(sessionId: string): Promise<RestoreResult> {
  return invoke<RestoreResult>("redo_checkpoint", { sessionId }, T_SLOW);
}

/** 原工作区未提交的状态带进 worktree 的结果。 */
export interface WorktreeCarried {
  copied: number;
  removed: number;
  /** 没带过去的未跟踪文件（太大、太多、嵌套仓库），只列前几个。 */
  skipped: string[];
  skippedCount: number;
}

export interface ForkOut {
  session: SessionInfo;
  /** 进 worktree 时，文件落到分叉点的结果。 */
  files: ForkFiles | null;
  carried: WorktreeCarried | null;
}

/**
 * 从 `messageId`（内核消息 id）所在那一轮的结尾分叉出一个新会话。原会话
 * 不动，跑轮中也能分叉已经结束的轮。`worktree` 时新会话在独立的 git
 * worktree 里，文件回到分叉点。
 */
export function forkSession(
  sessionId: string,
  messageId: string,
  opts: { worktree?: boolean } = {},
): Promise<ForkOut> {
  return invoke<ForkOut>(
    "fork_session",
    { sessionId, messageId, worktree: opts.worktree ?? false },
    T_SLOW,
  );
}

export type ForkPreviewOut = ForkPreview & {
  /** worktree 模式会建的分支。null = 不是 git 仓库（或者还没有提交）。 */
  branch: string | null;
};

/** 分叉确认框要的数字：带几轮、分叉点之后又改过几个文件、worktree 的分支名。 */
export function forkPreview(sessionId: string, messageId: string): Promise<ForkPreviewOut> {
  return invoke<ForkPreviewOut>("fork_preview", { sessionId, messageId }, T_SLOW);
}

/** worktree 会话删之前查一下。 */
export interface WorktreeStatus {
  path: string;
  branch: string;
  exists: boolean;
  /** 没提交的改动（含未跟踪文件）有几处。 */
  dirty: number;
  /** 分叉之后分支上的提交，没被别的分支包含的有几个。 */
  unmerged: number;
}

/** 不是 worktree 会话回 null。 */
export function worktreeStatus(sessionId: string): Promise<WorktreeStatus | null> {
  return invoke<WorktreeStatus | null>("worktree_status", { sessionId }, T_SLOW);
}

export interface OrphanWorktree {
  path: string;
  branch: string | null;
}

/** 应用的 worktrees 目录下没有对应会话的 worktree。 */
export function orphanWorktrees(): Promise<OrphanWorktree[]> {
  return invoke<OrphanWorktree[]>("orphan_worktrees", {}, T_SLOW);
}

/** 删掉一个没有对应会话的 worktree（没提交的改动一起丢掉）。 */
export function discardOrphanWorktree(path: string): Promise<void> {
  return invoke("discard_orphan_worktree", { path }, T_SLOW);
}

/** 一条斜杠命令。模板正文留在宿主，展开走 slashExpand。 */
export interface SlashCommand {
  name: string;
  /** 用户自己在 frontmatter 里写的说明，原样显示。内置命令这里为空。 */
  description: string;
  /** 内置命令的说明（词典键）。只有 `source === "builtin"` 才有。 */
  descriptionText?: UiTextPayload;
  argumentHint?: string;
  /** `builtin` / `project` / `global` / `plugin` / `skill`。 */
  source: string;
  /** 带来它的插件 id（命令来自插件，或技能来自插件）。 */
  plugin?: string;
  /**
   * 敲 `/名字` 时是否就地展开成提示词。
   *
   * 规则是「模型加载不了的才展开」：命令展开；普通技能不展开（把名字发给
   * 模型，由它用 Skill 工具按需加载正文，几 KB 正文不该进用户可见的消息）；
   * 写了 `disable-model-invocation` 的技能展开 —— 模型的清单里没有它。
   */
  expandInline: boolean;
  /**
   * 技能自己的层级（`builtin` / `global` / `project`）。只有 `source === "skill"` 才有。
   *
   * 有它才能在命令页写出「内置技能」而不是光写「技能」—— 后者会让同一个东西
   * 在 Skills 页和命令页显示成两个不同的标签。
   */
  skillSource?: string;
}

/** 可用的斜杠命令（内置 + 项目 + 全局）。root 为 null 时只列内置和全局。 */
export function slashCommands(root: string | null): Promise<SlashCommand[]> {
  return invoke<SlashCommand[]>("slash_commands", { root });
}

/**
 * `@` 补全菜单的文件搜索。返回项目内相对路径；不传 `limit` 是菜单的
 * 十来条，文件树的筛选框传自己的上限。
 */
export function searchFiles(sessionId: string, query: string, limit?: number): Promise<string[]> {
  // limit 分开写而不是塞 undefined：exactOptionalPropertyTypes 下两者不同，
  // 而 Tauri 那头 Option<usize> 缺字段和 null 都当 None。
  return invoke<string[]>("search_files", limit == null ? { sessionId, query } : { sessionId, query, limit });
}

/** 一条文件内容搜索命中。 */
export interface ContentMatch {
  path: string;
  line: number;
  text: string;
  matchStart: number;
  matchLen: number;
}

export interface ContentSearchResult {
  matches: ContentMatch[];
  truncated: boolean;
}

/** 项目内全文内容搜索（不区分大小写，跳过二进制与 gitignore）。 */
export function searchContent(
  sessionId: string,
  query: string,
  limit?: number,
): Promise<ContentSearchResult> {
  return invoke<ContentSearchResult>(
    "search_content",
    limit == null ? { sessionId, query } : { sessionId, query, limit },
  );
}

/** 文件树里的一项。 */
export interface DirEntry {
  name: string;
  /** 能展开。指向围栏内目录的符号链接也算。 */
  isDir: boolean;
  isSymlink: boolean;
}

/** 文件树的一层目录。 */
export interface DirListing {
  /** 已排序：目录在前，同类按名字不分大小写。 */
  entries: DirEntry[];
  /** 超出宿主上限（5000 条）被截掉的条数。 */
  truncated: number;
}

/**
 * 列会话根下的一层目录。`rel` 相对会话根、`/` 分隔，空串即根。
 * `.git` 不列；越界、不存在、没权限都 reject，文案已是人话。
 */
export function listDir(sessionId: string, rel: string): Promise<DirListing> {
  // 网络卷、外置盘上一个几千项的目录，stat 一遍要好几秒。
  return invoke<DirListing>("list_dir", { sessionId, rel }, T_SLOW);
}

/** 配置里的一条 hook。error 非空时这条是"配置文件有问题"的提示。 */
export interface HookInfo {
  event: string;
  matcher: string;
  command: string;
  timeoutSecs: number;
  /** `global` / `project` / `plugin`。 */
  source: string;
  /** `source === "plugin"` 时是插件 id。 */
  plugin?: string;
  error?: UiErrorPayload | null;
  /** 项目级 hook，但项目没被信任：列出来，不会运行。 */
  untrusted?: boolean;
}

/** hooks.json 里配了什么（含解析失败的文件）。 */
export function hooksList(root: string | null): Promise<HookInfo[]> {
  return invoke<HookInfo[]>("hooks_list", { root });
}

export interface GlobalAgents {
  path: string;
  content: string;
}

/** 全局约定 `<配置目录>/riot/AGENTS.md`（不存在时 content 为空）。 */
export function globalAgentsRead(): Promise<GlobalAgents> {
  return invoke<GlobalAgents>("global_agents_read");
}

/** 保存全局约定。空内容 = 删掉文件。下一个新会话起生效。 */
export function globalAgentsWrite(content: string): Promise<void> {
  return invoke<void>("global_agents_write", { content });
}

/** 本地 crash.log 的最后一条（没有就是 null）。只读本地文件，不上传。 */
export function crashLatest(): Promise<string | null> {
  return invoke<string | null>("crash_latest");
}

/** 命令行工具 `riot` 的状态。 */
export interface CliStatus {
  /** 安装包里有没有启动器。 */
  available: boolean;
  /** `riot` 入口已经指向这一份应用。 */
  installed: boolean;
  /** 入口所在目录在 PATH 上。 */
  onPath: boolean;
  path: string;
  /** 不在 PATH 上时的建议。 */
  hint?: string | null;
}

export function cliStatus(): Promise<CliStatus> {
  return invoke<CliStatus>("cli_status");
}

/** 装上（或修好）`riot` 命令行入口。 */
export function cliInstall(): Promise<CliStatus> {
  return invoke<CliStatus>("cli_install", undefined, T_SLOW);
}

/** 运行环境检查的一项。 */
export interface ToolCheck {
  /** `git` / `gh` / `node` / `rust-analyzer` / `typescript-language-server` / `pyright`。 */
  id: string;
  ok: boolean;
  /** 版本号或不能用的原因。 */
  detail: string;
  /** 缺了 / 不能用时建议跑的命令。 */
  fix?: string | null;
}

/** git、gh、node 和各语言服务器能不能用。要跑几个外部程序，给慢档超时。 */
export function toolchainCheck(root: string | null): Promise<ToolCheck[]> {
  return invoke<ToolCheck[]>("toolchain_check", { root }, T_SLOW);
}

/** 项目里一项要信任才加载的配置。 */
export interface ProjectConfigItem {
  /** `hooks` / `skills` / `commands`。 */
  kind: string;
  path: string;
  count: number;
}

export interface ProjectTrust {
  trusted: boolean;
  items: ProjectConfigItem[];
}

/** 这个项目信没信任、带了哪些要信任才加载的配置。 */
export function projectTrustStatus(root: string): Promise<ProjectTrust> {
  return invoke<ProjectTrust>("project_trust_status", { root });
}

/** 信任 / 取消信任一个项目。下一轮起生效。 */
export function projectTrustSet(root: string, trusted: boolean): Promise<void> {
  return invoke<void>("project_trust_set", { root, trusted });
}

/** 一条自动记忆。 */
export interface MemoryNote {
  name: string;
  /** `user` / `feedback` / `project` / `reference`；手改坏了时可能为空。 */
  kind: string;
  description: string;
  /** 去掉 frontmatter 的正文。 */
  body: string;
  updatedMs?: number | null;
}

/** 一个项目的全部自动记忆。 */
export interface ProjectMemory {
  /** 项目指纹（目录名）。增删改用它指定项目。 */
  key: string;
  /** 项目根；老记忆没记下时为 null，界面退回显示 key。 */
  root?: string | null;
  /** 记忆目录完整路径（「打开目录」用）。 */
  dir: string;
  notes: MemoryNote[];
}

export interface MemoryOverview {
  /** 当前会话项目对应的 key。 */
  currentKey?: string | null;
  projects: ProjectMemory[];
}

/** 所有有记忆的项目，外加当前项目（即使还是空的）。 */
export function memoryList(root: string | null): Promise<MemoryOverview> {
  return invoke<MemoryOverview>("memory_list", { root });
}

/** 新建或改写一条记忆（同名覆盖）。 */
export function memorySave(args: {
  root: string | null;
  key: string;
  name: string;
  kind: string;
  description: string;
  body: string;
}): Promise<void> {
  return invoke<void>("memory_save", args);
}

export function memoryDelete(key: string, name: string): Promise<void> {
  return invoke<void>("memory_delete", { key, name });
}

/**
 * 展开一条自定义命令：`/name args` → 发给模型的 prompt。
 * null = 没这条命令，或它是内置命令（按 name 特判执行）。
 */
export function slashExpand(
  sessionId: string,
  name: string,
  args: string,
): Promise<string | null> {
  return invoke<string | null>("slash_expand", { sessionId, name, args });
}

/** 手动压缩会话历史（`/compact`）。完成时走事件流的 compacted。 */
export function compactSession(sessionId: string): Promise<void> {
  // 这条在内核里是一次真实的模型调用（给整段历史做摘要），几十秒到
  // 几分钟都正常。期限只用来兜"内核彻底不回话"。
  return invoke("session_compact", { sessionId }, T_MODEL);
}

/** 排队面板的一条插话摘要。images 是图片张数（全量 base64 回传太重）。 */
/** 排队面板的一条插话摘要。生成类型的别名，同 Protocol 的理由。 */
export type QueuedSummary = GeneratedQueuedSummary;

/** 当前排着的插话。切回会话时重建排队面板用。 */
export function queueList(sessionId: string): Promise<QueuedSummary[]> {
  return invoke<QueuedSummary[]>("queue_list", { sessionId });
}

/** 删一条排队插话。false = 条目已经不在（被注入或早被删了）。 */
export function queueRemove(sessionId: string, entryId: string): Promise<boolean> {
  return invoke<boolean>("queue_remove", { sessionId, entryId });
}

/** 撤回一条排队插话，拿回原始输入（放回输入框编辑）。 */
export function queueTake(
  sessionId: string,
  entryId: string,
): Promise<{ text: string; images: ImageInput[]; refs: string[] } | null> {
  return invoke<{ text: string; images: ImageInput[]; refs: string[] } | null>("queue_take", {
    sessionId,
    entryId,
  });
}

/** 一个后台子 agent 在面板上的样子。生成类型的别名。 */
export type BackgroundTaskView = GeneratedBackgroundTaskView;
export type BackgroundTaskStatus = GeneratedBackgroundTaskStatus;

/**
 * 停掉一个后台子 agent（面板上的停止键）。只停它，不碰前台轮次。
 * false = 没这个任务或它已经结束。
 */
export function taskCancel(sessionId: string, agentId: string): Promise<boolean> {
  return invoke<boolean>("task_cancel", { sessionId, agentId });
}

/** 一个子 agent 的会话。`task` 为 null = 内核不认识这个 id（重启后旧 id 失效）。 */
export interface TaskHistory {
  task: BackgroundTaskView | null;
  messages: Message[];
  /** 它派出去的子 agent（含更深层）。它会话里的 Task 卡片靠这份认领。 */
  descendants: BackgroundTaskView[];
}

/**
 * 拉一个子 agent 到此刻为止的会话。跑着的也能拉 —— 右侧抽屉的子 agent
 * 视图靠轮询它追上进度（子 agent 的消息不走主事件流：几个并行的侦察
 * 每秒几十条工具结果，全推给前端只为一个可能没开的面板不值）。
 */
export function taskHistory(sessionId: string, agentId: string): Promise<TaskHistory> {
  return invoke<TaskHistory>("task_history", { sessionId, agentId });
}

/** 随消息附上的一张图。data 是 base64，不含 `data:` 前缀。
 *  生成类型的别名，同 Protocol 的理由。 */
export type ImageInput = GeneratedImageInput;

/** 读一个图片文件（拖进来的、或从对话框选的）。太大或类型不认时 reject。 */
export function readImage(path: string): Promise<ImageInput & { name: string }> {
  return invoke("read_image", { path });
}

/**
 * 读一个文件的原始字节，给应用内预览用。
 *
 * 宿主走 Tauri 的二进制通道返回（不经 JSON / base64），这里拿到的就是
 * ArrayBuffer。超过宿主的预览上限（32 MB）、落在预览围栏之外、或读不到时
 * reject，调用方把错误文案摆出来并给"用系统应用打开"的退路。
 */
export function readFileBytes(path: string): Promise<ArrayBuffer> {
  // 上限 32 MB，从慢盘（外置、网络卷）读满这个量要好几秒。
  return invoke<ArrayBuffer>("read_file_bytes", { path }, T_SLOW);
}

/**
 * 一个音视频文件的播放地址。播放器自己按范围读（宿主 media.rs），不整份
 * 进内存，所以没有大小上限，点开就能播、能拖。文件没变时地址不变。
 *
 * 不在预览围栏里、不存在、不是音视频时 reject。
 */
export async function mediaUrl(path: string): Promise<string> {
  const ticket = await invoke<string>("media_ticket", { path });
  if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) {
    return /Win/i.test(navigator.userAgent)
      ? `http://riot-media.localhost/${ticket}`
      : `riot-media://localhost/${ticket}`;
  }
  return `${location.origin}/__riot_media/${ticket}`;
}

/**
 * 预览编辑器的保存。`base` 是打开（或上次保存）时那份内容的 SHA-256
 * （见 lib/sha256）；磁盘上已经不是那一版时宿主拒绝写入，抛
 * `host.file.changedOnDisk` —— 调用方让用户选载入磁盘版本还是覆盖。
 * 只能改项目 / 会话目录里已有的文件。返回写进去那份的哈希，下次保存当 `base`。
 */
export function writeFileText(path: string, text: string, base: string): Promise<string> {
  return invoke<string>("write_file_text", { path, text, base }, T_SLOW);
}

/**
 * 弹系统的文件选择框，返回绝对路径。
 *
 * 只回路径不回内容:选中的非图片文件在输入框里变成 `@` 引用块，内容由
 * 宿主在发送时按上限读取（见 src-tauri 的 mentions）。这里读内容的话，
 * 一个几 MB 的文件会先在前端过一遍内存、再走一次 IPC，而它多半还要被
 * 截断。
 */
export async function pickFiles(imagesOnly = false): Promise<string[]> {
  if (!host.nativePaths) {
    // 浏览器里选到的是这台设备的文件，没有宿主机上的路径。图片那条路
    // 由 Composer 用 <input type=file> 直接读内容走；引用文件请用 @。
    throw new Error(t("errors.webNoServerFiles"));
  }
  const { open } = await import("@tauri-apps/plugin-dialog");
  // 分开写而不是塞一个 undefined：tsconfig 开了 exactOptionalPropertyTypes，
  // 显式的 undefined 和"不传"是两件事。
  const picked = imagesOnly
    ? await open({
      multiple: true,
      filters: [
        { name: t("errors.dialog.imagesFilter"), extensions: ["png", "jpg", "jpeg", "gif", "webp"] },
      ],
    })
    : await open({ multiple: true });
  if (!picked) return [];
  return Array.isArray(picked) ? picked : [picked];
}

/**
 * 中断当前轮。内核会补齐所有悬空的 tool_result，见 invariants::check_tool_pairing。
 *
 * 返回是否真的取消了一轮。`false` = 宿主已经闲着，界面上的忙碌是残留，
 * 调用方该把停止键收掉。
 */
export function interrupt(sessionId: string): Promise<boolean> {
  return invoke<boolean>("interrupt", { sessionId });
}

/**
 * 本次会话改了哪些文件、哪些行（环境栏和右侧「会话改动」）。
 *
 * 只含经 Edit / Write 落下的改动，基线是会话自己记的 —— 所以 commit
 * 之后它还在，回答的是"这个会话动了什么"，不是"工作区还有什么没提交"。
 */
export function sessionChanges(sessionId: string): Promise<FileChange[]> {
  return invoke<FileChange[]>("session_changes", { sessionId });
}

/**
 * 撤销一轮的文件改动，`redo` 时放回去。对话不动。文件后来又被改过就一个都
 * 不动、报错说明是哪几个。空闲时才能做。
 */
export function undoTurn(sessionId: string, messageId: string, redo: boolean): Promise<void> {
  return invoke("session_undo_turn", { sessionId, messageId, redo }, T_SLOW);
}

/**
 * 各轮各改了什么（每轮末尾的改动卡）。给 `messageId` 就只算那一轮并带逐行
 * 差异；不给是全部轮，只有文件和行数。两轮之间用户自己改的不算。
 */
export function sessionTurnChanges(sessionId: string, messageId?: string): Promise<TurnChanges[]> {
  return invoke<TurnChanges[]>("session_turn_changes", { sessionId, messageId: messageId ?? null });
}

/** 补丁块「应用到文件」的结果（宿主 patch_apply::PatchOutcome）。 */
export type PatchOutcome =
  | { status: "applied"; files: string[] }
  | { status: "alreadyApplied"; files: string[] }
  | { status: "failed"; reason: string };

/* ── 应用（宿主 apps.rs）──────────────────────────── */

/** 一个应用（从组件长成的小工具）。 */
export interface AppInfo {
  id: string;
  name: string;
  description: string;
  /** riot.fetch 现在能访问的域名：应用已信任、清单声明了、用户没在权限页关掉的。 */
  domains: string[];
  /** 清单里声明的域名（小写）。riot.fetch 只能访问这些。 */
  declaredDomains: string[];
  /**
   * 这台电脑确认过这个应用（记在应用目录之外，agent 改不到）。本机创建的创建时
   * 就是；导入的要在确认页点「信任并打开」。没确认过的不能运行。
   */
  trusted: boolean;
  /** 最近用过的时刻（打开过、被改过，取晚的）。应用库按它排，宿主已经排好。 */
  usedMs: number;
  /** 从哪来：`widget` / `new`，早期是一句话。 */
  origin: string;
  createdMs: number;
  /** 源码最后修改的时刻。 */
  updatedMs: number;
  /** 应用目录。 */
  dir: string;
  /** `index.html` 不在了。应用还在，能从版本里恢复。 */
  missingSource: boolean;
  /** 声明的服务端命令（argv）。没有服务端是 null。 */
  server: string[] | null;
  /** 有一张能用的封面（图用 appCover 取）。 */
  hasCover: boolean;
  /** 封面文件的指纹（路径、修改时刻、大小）。换了图就变 —— 界面按它缓存取到的图。 */
  coverRev: string;
}

/** 一项权限（宿主 app_perms::PermissionItem）。见 docs/APPS_PRODUCT.md §10。 */
export interface AppPermission {
  /** 开关用的键：`network:<域名>`、`server`、`env:<变量>`、`ai`、`chat.read`…… */
  key: string;
  kind:
    | "network"
    | "server"
    | "env"
    | "ai"
    | "notifications"
    | "clipboard"
    | "files"
    | "folders"
    | "chat"
    | "exec"
    | "background"
    | "menubar"
    | "other";
  /** 对象：域名、变量名、程序名、服务端命令…… */
  target: string | null;
  reason: string;
  /**
   * `on` 生效着；`off` 用户在权限页关掉了；`pending` 这台电脑还没确认过这个
   * 应用；`unsupported` Riot 还没接上这种权限，声明了也没有效果。
   */
  state: "on" | "off" | "pending" | "unsupported";
  highRisk: boolean;
}

/** 权限声明的一次变化（宿主 app_perms::PermChanges）。 */
export interface AppPermChanges {
  added: AppPermission[];
  /** 已经不在清单里的项：只认得出种类和对象，没有理由。 */
  removed: AppPermission[];
}

/** 后台服务在这台电脑上实际能做什么（宿主 app_host::ServerScope）。 */
export interface AppServerScope {
  /** 在沙箱里跑，只能改写自己的数据目录。false = 用户关了命令隔离，不受限制。 */
  sandboxed: boolean;
  /** 能读这台电脑上的文件。 */
  readsFiles: boolean;
  /** 能联网，而且不受清单里域名列表的限制。 */
  network: boolean;
}

/** 活动记录的一条（宿主 app_perms::Activity）。 */
export interface AppActivity {
  tsMs: number;
  kind: string;
  target: string;
  detail: string;
}

export interface AppUsage {
  packageBytes: number;
  historyBytes: number;
  dataBytes: number;
  /** 本机数据目录。 */
  dataDir: string;
}

export function appPermissions(id: string): Promise<AppPermission[]> {
  return invoke<AppPermission[]>("app_permissions", { id });
}

/** 权限页上开 / 关一项。返回改完的列表。 */
/** 应用跳转到了没声明的域名，用户点了「允许」：记进它的清单，之后照常访问。 */
export function appAllowDomain(id: string, host: string): Promise<void> {
  return invoke("app_allow_domain", { id, host });
}

export function appPermissionSet(id: string, key: string, on: boolean): Promise<AppPermission[]> {
  return invoke<AppPermission[]>("app_permission_set", { id, key, on });
}

export function appServerScope(): Promise<AppServerScope> {
  return invoke<AppServerScope>("app_server_scope");
}

/** 已信任的应用，权限声明和用户上次知道的不一样了（在对话之外被改的）。 */
export function appPermNews(id: string): Promise<AppPermChanges> {
  return invoke<AppPermChanges>("app_perm_news", { id });
}

/** 用户看到了权限的变化（点了「知道了」）。 */
export function appPermAck(id: string): Promise<void> {
  return invoke<void>("app_perm_ack", { id });
}

/** 确认页的「信任并打开」：这台电脑从此信任这个应用。 */
export function appTrust(id: string): Promise<AppInfo> {
  return invoke<AppInfo>("app_trust", { id });
}

/** 用户打开了这个应用（应用库按最近用过排）。 */
export function appOpened(id: string): Promise<void> {
  return invoke<void>("app_opened", { id });
}

/** 一页活动记录（新的在前）和总条数。 */
export interface AppActivityPage {
  items: AppActivity[];
  total: number;
}

export function appActivity(id: string, offset = 0, limit = 50): Promise<AppActivityPage> {
  return invoke<AppActivityPage>("app_activity", { id, offset, limit });
}

/** 一页服务端输出。`page` 从 1 起，1 是最新的；页内按时间先后。 */
export interface AppLogPage {
  text: string;
  page: number;
  pages: number;
  /** 一共多少行。 */
  lines: number;
}

export function appServerLog(id: string, page = 1, perPage = 300): Promise<AppLogPage> {
  return invoke<AppLogPage>("app_server_log", { id, page, perPage });
}

/** 清除日志：活动记录，或服务端输出（服务端在跑也行，之后的输出接着写）。 */
export function appLogClear(id: string, which: "activity" | "server"): Promise<void> {
  return invoke("app_log_clear", { id, which });
}

/** 清单里声明的封面（data: 网址）。没有是 null。 */
export function appCover(id: string): Promise<string | null> {
  return invoke<string | null>("app_cover", { id });
}

/**
 * 换封面（`data` 是图片的 data: 网址，PNG / JPEG / WebP / GIF）或移除封面
 * （null，回到占位图）。图片存进应用包，随应用分享。
 */
export function appCoverSet(id: string, data: string | null): Promise<AppInfo> {
  return invoke<AppInfo>("app_cover_set", { id, data }, T_SLOW);
}

export function appUsage(id: string): Promise<AppUsage> {
  return invoke<AppUsage>("app_usage", { id });
}

/** 清空 riot.storage。 */
export function appStorageClear(id: string): Promise<void> {
  return invoke<void>("app_storage_clear", { id });
}

/** 服务端正在跑的应用 id。 */
export function appRunning(): Promise<string[]> {
  return invoke<string[]>("app_running");
}

/** 一版是怎么来的（宿主 apps::Note）。界面按当前语言翻。 */
export type AppNote =
  | { kind: "none" }
  | { kind: "created"; origin: string }
  /** `said`：那一轮用户说的话（第一行，截短过）。早先的版本没有。 */
  | { kind: "session"; sessionId: string; said: string | null }
  /** `version`：回到的那一版的提交号。早先的回退没有。 */
  | { kind: "restore"; tsMs: number; version: string | null }
  /** 早期写进去的人话，原样显示。 */
  | { kind: "text"; text: string };

/** 一个历史版本（应用目录 git 仓库里的一次提交）。 */
export interface AppVersion {
  /** 提交号。回退时传回去。 */
  id: string;
  tsMs: number;
  note: AppNote;
  /**
   * 这一版的名字：模型按改动起的一句话（「新增板块排行面板」）。版本页显示它。
   * 还没起、起不出来的没有，退回按 `note` 说。名字晚于版本才有：存完版本
   * 宿主再去问模型，起好了广播 `apps_changed`。
   */
  name?: string | null;
}

export function appsList(): Promise<AppInfo[]> {
  return invoke<AppInfo[]>("apps_list");
}

export function appCreate(args: {
  name: string;
  description: string;
  source: string;
  domains: string[];
  origin: string;
}): Promise<AppInfo> {
  return invoke<AppInfo>("app_create", args);
}

/** 应用的信息和当前源码。 */
export function appGet(id: string): Promise<[AppInfo, string]> {
  return invoke<[AppInfo, string]>("app_get", { id });
}

export function appUpdate(id: string, patch: { name?: string; description?: string }): Promise<AppInfo> {
  return invoke<AppInfo>("app_update", {
    id,
    name: patch.name ?? null,
    description: patch.description ?? null,
  });
}

export function appDelete(id: string): Promise<void> {
  return invoke<void>("app_delete", { id });
}

export function appStorageGet(id: string): Promise<Record<string, unknown>> {
  return invoke<Record<string, unknown>>("app_storage_get", { id });
}

/** 写一个键；`value` 为 null 删掉它。 */
export function appStorageSet(id: string, key: string, value: unknown): Promise<void> {
  return invoke<void>("app_storage_set", { id, key, value: value ?? null });
}

/**
 * 把没记录的改动收进一版（返回提交了没有）。点「修改」前调；一轮里的
 * 改动由宿主在轮次结束时存，不用前端管。
 */
export function appSnapshot(id: string): Promise<boolean> {
  return invoke<boolean>("app_snapshot", { id });
}

export function appVersions(id: string): Promise<AppVersion[]> {
  return invoke<AppVersion[]>("app_versions", { id });
}

/**
 * 给这个应用以前的版本补名字（版本页打开时调）。立刻返回，起名在宿主后台做：
 * 每个版本问一次模型，起好一个广播一次 `apps_changed`。一次最多补 20 个，
 * 新的先补；起不出来不报错。
 */
export function appNameVersions(id: string): Promise<void> {
  return invoke<void>("app_versions_name", { id });
}

/** 回到某个版本（回退本身也记成一版）。权限声明和后台服务命令跟着回去，名称、说明、封面不动。 */
export function appRestore(id: string, version: string): Promise<AppInfo> {
  return invoke<AppInfo>("app_restore", { id, version });
}

/** 应用更新条（宿主 apps::AppUpdate）：某个会话的一轮改了某个应用。 */
export interface AppUpdate {
  appId: string;
  appName: string;
  /** 应用目录（在对话旁边打开它用）。 */
  appDir: string;
  /** 这一轮存下的那一版。「重做」回到它。 */
  version: string;
  /** 这一轮之前的那一版。「撤销这次修改」回到它；应用的第一版没有。 */
  prev: string | null;
  tsMs: number;
  /** 是不是这个应用最新的一次修改。只有它能撤销。 */
  latest: boolean;
  /** 应用现在停在哪：这一轮改完的样子 / 已撤销回这一轮之前 / 别的版本。 */
  state: "live" | "undone" | "stale";
  /** 这一轮对权限声明的改动。 */
  permissions: AppPermChanges;
}

/** 某个会话改过哪些应用，旧的在前。 */
export function appUpdates(sessionId: string): Promise<AppUpdate[]> {
  return invoke<AppUpdate[]>("app_updates", { sessionId });
}

/** 宿主在一轮结束、给改过的应用存完版本之后广播（应用列表和更新条要重拉）。 */
export function onAppsChanged(cb: (e: { sessionId: string; ids: string[] }) => void): () => void {
  return listenGlobal<{ sessionId: string; ids: string[] }>("apps_changed", cb);
}

/**
 * 应用界面地址里的令牌（宿主 app_host）。有了它，界面里的相对路径能取到
 * 应用目录里的文件、`_server/…` 能到应用的服务端。
 */
export function appFrameToken(id: string): Promise<string> {
  return invoke<string>("app_frame_token", { id });
}

/** 应用服务端的状态（宿主 app_host::ServerInfo）。`log` 是日志文件。 */
export type AppServerInfo = {
  log: string;
  /** 后台常驻：随 Riot 启动、退出了自动拉起（清单声明了、用户没关）。 */
  resident: boolean;
} & (
  | { state: "none" }
  /** 这台电脑还没确认过这个应用：不起。 */
  | { state: "untrusted"; command: string[] }
  /** 用户在权限页把后台服务关掉了：不起。 */
  | { state: "off"; command: string[] }
  | { state: "stopped"; command: string[] }
  | { state: "running"; command: string[]; port: number; sinceMs: number }
  | { state: "exited"; command: string[]; code: number | null }
);

/** 只看状态，不起也不停（详情页）。 */
export function appServerStatus(id: string): Promise<AppServerInfo> {
  return invoke<AppServerInfo>("app_server_status", { id });
}

/** 应用已信任、后台服务没被关掉就起（在跑就不动），否则只回状态。界面打开时调。 */
export function appServerStart(id: string): Promise<AppServerInfo> {
  return invoke<AppServerInfo>("app_server_start", { id });
}

export function appServerStop(id: string): Promise<AppServerInfo> {
  return invoke<AppServerInfo>("app_server_stop", { id });
}

/**
 * 导出应用：先选保存位置，再让宿主打包（只有跟踪的文件，见 apps::export）。
 * 返回存到了哪里；用户取消返回 null。只有桌面版能用（路径是宿主机上的）。
 */
export async function appExport(id: string, name: string): Promise<string | null> {
  const { save } = await import("@tauri-apps/plugin-dialog");
  const path = await save({
    defaultPath: `${name.replace(/[\\/:*?"<>|]+/g, " ").trim() || id}.zip`,
    filters: [{ name: "Zip", extensions: ["zip"] }],
  });
  if (!path) return null;
  await invoke<void>("app_export", { id, path });
  return path;
}

/** 导入应用：选一个导出的 zip，建成新应用。用户取消返回 null。只有桌面版。 */
export async function appImport(): Promise<AppInfo | null> {
  const { open } = await import("@tauri-apps/plugin-dialog");
  const path = await open({ multiple: false, filters: [{ name: "Zip", extensions: ["zip"] }] });
  if (!path || Array.isArray(path)) return null;
  return invoke<AppInfo>("app_import", { path });
}

/** `riot.ai.complete` 的请求（沙箱页的桥接收成的形状；宿主 app_ai::Request 再收一遍）。 */
export interface AppAiRequest {
  system?: string;
  messages: { role: string; content: string }[];
  maxTokens?: number;
}

/**
 * 应用界面里的 `riot.ai.complete`：Riot 替应用调一次模型，回答是一段文字。
 * 清单声明了没有、用户关没关由宿主判（见 src-tauri 的 app_ai）；次数、大小不设上限。
 */
export function appAiComplete(id: string, request: AppAiRequest): Promise<string> {
  // 不设超时：回答多长由应用和模型定。卡住的请求由内核那边 provider 的看门狗
  // 收，带着原因回来。
  return invoke<string>("app_ai_complete", { id, request }, null);
}

/**
 * 应用界面要用一项整项开关的能力、而真正动手的是界面自己（发系统通知、网页版
 * 的文件选择）：动手之前问宿主一声。没声明、没信任、被关掉的会抛错；用了由
 * 宿主记进活动记录。`target` 是给活动记录看的（通知的标题、文件名）。
 */
export function appUse(
  id: string,
  key: "notifications" | "files",
  target?: string,
  detail?: "open" | "save",
): Promise<void> {
  return invoke<void>("app_use", { id, key, target: target ?? null, detail: detail ?? null });
}

/**
 * 应用界面里的 `riot.menubar.set` / `.clear`：在系统菜单栏（Windows 是托盘）放
 * 一项、换一项；`title` 给 null 就收走。界面卸载时也调一次收走。
 */
export function appMenubarSet(id: string, title: string | null, tooltip?: string): Promise<void> {
  return invoke<void>("app_menubar_set", { id, title, tooltip: tooltip ?? null });
}

/** 用户点了某个应用在菜单栏上的那一项：打开这个应用（只有桌面版会发）。 */
export function onAppOpenRequest(cb: (e: { id: string }) => void): () => void {
  return listenGlobal<{ id: string }>("app_open", cb);
}

/** 桌面版：读用户在系统对话框里选中的文件（`riot.files.open`）。 */
export function appFileRead(id: string, path: string): Promise<ArrayBuffer> {
  return invoke<ArrayBuffer>("app_file_read", { id, path }, T_SLOW);
}

/** 桌面版：把内容（base64）写到用户在保存对话框里选的位置（`riot.files.save`）。 */
export function appFileWrite(id: string, path: string, data: string): Promise<void> {
  return invoke<void>("app_file_write", { id, path, data }, T_SLOW);
}

/**
 * 桌面版：弹系统的打开对话框，给应用的 `riot.files.open` 选文件。返回宿主机上的
 * 路径（只在界面和宿主之间传，不交给应用）；取消是 null。
 */
export async function pickOpenPaths(extensions: string[], multiple: boolean): Promise<string[] | null> {
  const { open } = await import("@tauri-apps/plugin-dialog");
  const chosen = await open({
    multiple,
    ...(extensions.length ? { filters: [{ name: extensions.join(", "), extensions }] } : {}),
  });
  if (!chosen) return null;
  return Array.isArray(chosen) ? chosen : [chosen];
}

/** 桌面版：弹系统的保存对话框（`riot.files.save`）。取消是 null。 */
export async function pickSavePath(defaultName: string): Promise<string | null> {
  const { save } = await import("@tauri-apps/plugin-dialog");
  return (await save({ defaultPath: defaultName })) ?? null;
}

/** 组件 `riot.fetch` 的结果（宿主 widget_fetch::FetchOutcome）。 */
export type WidgetFetchOutcome =
  | { status: "ok"; code: number; contentType: string; body: string; truncated: boolean }
  | { status: "failed"; reason: string }
  /** 应用的请求跳转到了清单没声明的域名：问用户一次（见 appAllowDomain）。 */
  | { status: "needsDomain"; host: string };

/**
 * 代回答里的组件 GET 一个公网地址（宿主拒绝本机 / 内网地址、不带 cookie、
 * 限时限大小）。域名同意和频率限制在调用方（components/Widget.tsx）。
 */
export function widgetFetch(
  url: string,
  headers?: Record<string, string>,
  /** 发起请求的应用 id（对话里的组件不给）：宿主记进它的活动记录。 */
  app?: string,
): Promise<WidgetFetchOutcome> {
  return invoke<WidgetFetchOutcome>("widget_fetch", { url, headers: headers ?? null, app: app ?? null });
}

/**
 * 把回答里的一份补丁应用到会话的项目里（`reverse` 时撤销）。路径出了
 * 项目根、有一块对不上，都不动任何文件（见宿主 patch_apply）。
 */
export function applyPatch(sessionId: string, patch: string, reverse = false): Promise<PatchOutcome> {
  return invoke<PatchOutcome>("apply_patch", { sessionId, patch, reverse });
}

/** 会话所在仓库此刻的样子（「环境」面板、顶栏分支标签）。 */
export interface RepoStatus {
  /** 当前分支。detached HEAD 时为 null。 */
  branch: string | null;
  /** 跟踪的远端分支（`origin/master`）。没设上游为 null。 */
  upstream: string | null;
  /** 比上游多 / 少几个提交。没有上游都是 0。 */
  ahead: number;
  behind: number;
  /** 没提交的文件（含未跟踪）有几个。 */
  dirty: number;
}

/** 会话目录所在仓库的分支和状态。不是 git 仓库回 null。只跑一次
 *  `git status`，不算 diff，每轮刷新用得起。 */
export function sessionRepoStatus(sessionId: string): Promise<RepoStatus | null> {
  return invoke<RepoStatus | null>("session_repo_status", { sessionId }, T_SLOW);
}

/** 会话所在仓库的本地分支，最近有提交的在前（顶栏切分支的菜单）。 */
export function sessionBranches(sessionId: string): Promise<string[]> {
  return invoke<string[]>("session_branches", { sessionId }, T_SLOW);
}

/** 把会话目录切到另一个本地分支（`git switch`）。会冲突时 git 拒绝，文件不动。 */
export function sessionSwitchBranch(sessionId: string, branch: string): Promise<void> {
  return invoke<void>("session_switch_branch", { sessionId, branch }, T_SLOW);
}

/**
 * 工作区相对所选基线的差异（侧边抽屉的 Git 面板）。
 *
 * `base` 空 = 当前分支 / HEAD。只换对比对象，不 checkout。
 * 跟着 git 走：包含用户自己的手改、bash 写盘、重命名检测。
 * 会话视角的净改动看上面的 `sessionChanges`。
 */
export function sessionGitChanges(sessionId: string, base?: string): Promise<GitChanges> {
  // 大仓库上这是一次全量 diff，冷缓存时以秒计。
  return invoke<GitChanges>(
    "session_git_changes",
    base ? { sessionId, base } : { sessionId },
    T_SLOW,
  );
}

/**
 * 上下文明细（输入框右下角的浮层）：当前占用按系统提示词、工具、记忆文件、
 * 消息等拆开。除服务方报的总数外都是估算，「消息」是总数减其它各项。
 */
export function sessionContextBreakdown(sessionId: string): Promise<ContextBreakdown> {
  return invoke<ContextBreakdown>("session_context_breakdown", { sessionId });
}

/** 回应一个权限询问。askId 来自 PermissionRequest 事件。 */
export function respondPermission(
  sessionId: string,
  askId: string,
  response: PermissionResponse,
): Promise<void> {
  return invoke("respond_permission", { sessionId, askId, response });
}

/** 会话级采样覆盖。空字段继承下面几层，`null` 表示这一项干脆不发；下一轮生效。 */
export function setSessionSampling(sessionId: string, sampling: Sampling): Promise<void> {
  return invoke("set_session_sampling", { sessionId, sampling });
}

/**
 * 探测会话根目录下的常见虚拟环境（.venv / venv）。
 * 系统选择框默认藏起点开头的目录，探测结果用来做一键填入。
 */
export function detectVenvs(sessionId: string): Promise<string[]> {
  return invoke<string[]>("detect_venvs", { sessionId });
}

/**
 * 会话的 Python 虚拟环境。空字符串清除；下一轮生效。
 * 宿主会验证目录里有没有 `bin/python`，不像 venv 时 reject。
 */
export function setSessionPythonVenv(sessionId: string, path: string): Promise<void> {
  return invoke("set_session_python_venv", { sessionId, path });
}

/** 会话级追加的系统提示词（附在内置提示词之后）。空字符串清除；下一轮生效。 */
export function setSessionSystemPrompt(sessionId: string, prompt: string): Promise<void> {
  return invoke("set_session_system_prompt", { sessionId, prompt });
}

/** 会话级思考策略。下一轮生效。 */
export function setSessionThinking(sessionId: string, thinking: ThinkingPolicy): Promise<void> {
  return invoke("set_session_thinking", { sessionId, thinking });
}

/** 这个会话用的服务方 / 模型。下一轮生效。只改这一个会话。 */
export function setSessionModel(
  sessionId: string,
  provider: string,
  model: string,
): Promise<void> {
  return invoke("set_session_model", { sessionId, provider, model });
}

/** 会话的多任务模式开关。下一轮生效。 */
export function setSessionMultitask(sessionId: string, on: boolean): Promise<void> {
  return invoke("set_session_multitask", { sessionId, on });
}

/** 界面按钮：转到后台 / 构建 / 并行构建。生成类型的别名。 */
export type Nudge = GeneratedNudge;

/**
 * 往当前轮塞一条带外提醒（转到后台）。内核在下一个安全点注入 ——
 * 手头这批工具跑完、模型下次开口之前，不等整轮结束。
 * false = 此刻没有轮在跑，按钮落空。
 *
 * 「构建」/「并行构建」不走这条：计划做完回合已结束，它们随新一轮的
 * 用户消息一起发（见 `sendTurn` 的 `nudge` 参数）。
 */
export function turnNudge(sessionId: string, nudge: Nudge): Promise<boolean> {
  return invoke<boolean>("turn_nudge", { sessionId, nudge });
}

/** 换这个会话的权限档（动手之前问不问）。不动"在不在规划"。 */
export function setPermissionMode(
  sessionId: string,
  mode: PermissionMode,
): Promise<void> {
  return invoke("set_permission_mode", { sessionId, mode });
}

/** 进 / 出规划模式。不动权限档 —— 两个维度各有各的命令。 */
export function setSessionPlanning(sessionId: string, planning: boolean): Promise<void> {
  return invoke("set_session_planning", { sessionId, planning });
}

/** 当前安装的版本，和 `tauri.conf.json` 同一份。 */
export function appVersion(): Promise<string> {
  return invoke<string>("app_version");
}

/** 对照 GitHub 最新正式 Release。 */
export interface UpdateInfo {
  current: string;
  latest: string | null;
  notes: string | null;
  /** 当前平台的安装包，没有就给 Release 页。 */
  url: string;
  newer: boolean;
  /**
   * 宿主能不能在应用里直接装（updateDownload + updateInstall）。只有桌面
   * 正式版是 true；网页版和 dev 构建是 false，只能去 `url` 手动下。
   */
  canInstall: boolean;
}

export function checkUpdate(): Promise<UpdateInfo> {
  // 走网络（GitHub Release）。
  return invoke<UpdateInfo>("check_update", undefined, T_SLOW);
}

/** 应用内下载的进度。`total` 是响应头给的总字节数，没给就是 null。 */
export interface UpdateDownloadProgress {
  received: number;
  total: number | null;
}

/**
 * 在应用里下载新版本并验签，回下到的版本号。下完留在宿主内存里，不会
 * 自己安装 —— 等 updateInstall。只在 `UpdateInfo.canInstall` 为 true 时可用。
 */
export function updateDownload(
  onProgress: (p: UpdateDownloadProgress) => void,
): Promise<string> {
  const channel: HostChannel<UpdateDownloadProgress> = transport.channel<UpdateDownloadProgress>();
  channel.onmessage = onProgress;
  // 不设期限：一百多 MB，慢网上要很久。卡没卡看进度。
  return invoke<string>("update_download", { onProgress: channel }, NO_DEADLINE).finally(() =>
    channel.dispose?.(),
  );
}

/**
 * 把 updateDownload 下好的那份装上并重启应用。成功的话应用随即重启，
 * 这个 Promise 之后的代码多半来不及跑；reject 才是需要处理的情况。
 */
export function updateInstall(): Promise<void> {
  // 解包几百 MB，macOS 上还可能停在系统的管理员授权框上等用户。
  return invoke("update_install", undefined, NO_DEADLINE);
}

export function getConfig(): Promise<ConfigStatus> {
  return invoke<ConfigStatus>("get_config");
}

export function setConfig(config: AppConfig): Promise<ConfigStatus> {
  // 保存会顺带把 MCP 服务器按新配置重建（起进程 + 一次握手）。
  return invoke<ConfigStatus>("set_config", { config }, T_SLOW);
}

let configChain: Promise<unknown> = Promise.resolve();

/**
 * 只改配置里的几项：现取最新的整份配置、套上 `patch`、整份存回。
 *
 * 各设置页原来用渲染时手里那份 `status.config` 拼整份去存 —— 连点两个开关，
 * 第二次存的那份里第一个开关还是旧值，前一次改动被悄悄盖掉。这里排成一条
 * 队，每次都在上一次存完之后现取，拼出来的永远是最新的。
 */
export function updateConfig(patch: (config: AppConfig) => AppConfig): Promise<ConfigStatus> {
  const run = configChain.then(async () => setConfig(patch((await getConfig()).config)));
  configChain = run.catch(() => {});
  return run;
}

/** 设置 → 环境变量里的一行：名字和打码后的值。整值从不到前端来。 */
export interface UserEnvEntry {
  name: string;
  masked: string;
  /** `env` 里用 `${env:NAME}` 引用了它的 MCP 服务器 id。 */
  usedBy?: string[];
  /** 允许送到哪儿（见 lib/secretScope）。没有 = 不限。 */
  scope?: string[];
}

/** 用户配的环境变量（名字 + 打码值）。 */
export function envVarsList(): Promise<UserEnvEntry[]> {
  return invoke<UserEnvEntry[]>("env_vars_list");
}

/**
 * 写一个环境变量（空值删除），回新的清单。值直接进宿主的 auth.json、
 * 注入之后的每条命令 —— 不经过模型，不进对话。
 */
export function envVarSet(name: string, value: string): Promise<UserEnvEntry[]> {
  return invoke<UserEnvEntry[]>("env_var_set", { name, value });
}

/** 改一个环境变量的范围，回新的清单。范围含 `*` 或为空 = 不限。 */
export function envVarSetScope(name: string, scope: string[]): Promise<UserEnvEntry[]> {
  return invoke<UserEnvEntry[]>("env_var_set_scope", { name, scope });
}

export type { UserEnvGroup };

/** 环境变量组的说明清单（按前缀排序）。 */
export function envGroupsList(): Promise<UserEnvGroup[]> {
  return invoke<UserEnvGroup[]>("env_groups_list");
}

/** 写或删一条环境变量组的说明（空 = 删除），回新的清单。 */
export function envGroupSet(prefix: string, description: string): Promise<UserEnvGroup[]> {
  return invoke<UserEnvGroup[]>("env_group_set", { prefix, description });
}

export type { SessionSecretInfo };

/** 会话里临时存的机密值（模型用 save_as 存的），不含值。 */
export function secretsList(sessionId: string): Promise<SessionSecretInfo[]> {
  return invoke<SessionSecretInfo[]>("secrets_list", { sessionId });
}

/** 一个会话层机密值的真值。只给「显示」「复制」用，用完别留在状态里。 */
export function secretsReveal(sessionId: string, name: string): Promise<string> {
  return invoke<string>("secrets_reveal", { sessionId, name });
}

export function secretsRemove(sessionId: string, name: string): Promise<SessionSecretInfo[]> {
  return invoke<SessionSecretInfo[]>("secrets_remove", { sessionId, name });
}

export function secretsSetScope(
  sessionId: string,
  name: string,
  scope: string[],
): Promise<SessionSecretInfo[]> {
  return invoke<SessionSecretInfo[]>("secrets_set_scope", { sessionId, name, scope });
}

/** 存为永久：移到「设置 → 环境变量」（同名覆盖），回新的会话列表。 */
export function secretsPromote(sessionId: string, name: string): Promise<SessionSecretInfo[]> {
  return invoke<SessionSecretInfo[]>("secrets_promote", { sessionId, name });
}

/** 保存某个 provider 的 API key（宿主写进 0600 的 auth.json）。空字符串删除。 */
export function setApiKey(providerId: string, key: string): Promise<ConfigStatus> {
  return invoke<ConfigStatus>("set_api_key", { providerId, key });
}

/** 拉取某个 provider 的可用模型列表（GET /v1/models）。 */
export function listModels(providerId: string): Promise<string[]> {
  // 走网络。
  return invoke<string[]>("list_models", { providerId }, T_SLOW);
}

/* ── MCP 与 Skills ─────────────────────────── */

/** 一个 MCP 服务器此刻的连接状态。 */
/**
 * MCP 连接状态快照，给设置页看。
 *
 * 从生成类型派生而不是另写一份：字段增删跟着 `pnpm gen` 走。只把
 * `state` 收窄成三个字面量 —— Rust 那边是个 enum，但 JSON Schema
 * 落到 TS 只剩 `string`，界面要靠它分支画状态点。
 */
export type McpServerStatus = Omit<GeneratedMcpServerStatus, "state"> & {
  state: "connecting" | "connected" | "failed";
};

/** MCP 服务器的连接状态。设置页轮询它显示状态点和工具数。 */
export function mcpStatus(): Promise<McpServerStatus[]> {
  return invoke<McpServerStatus[]>("mcp_status");
}

/** 手动重连一个 MCP 服务器。 */
export function mcpRestart(serverId: string): Promise<void> {
  // 起进程 + 握手，`npx`/`uvx` 第一次还要下包。
  return invoke("mcp_restart", { serverId }, T_SLOW);
}

/** 当前 MCP 服务器的标准 JSON（`{"mcpServers": {...}}`，各家 README 的通用格式）。 */
export function mcpExportJson(): Promise<string> {
  return invoke<string>("mcp_export_json");
}

/**
 * 用标准 JSON 整体替换 MCP 服务器配置。宿主负责解析与校验；
 * 支持 Claude Desktop / Cursor / Cline / VS Code 的形状。
 */
export function mcpImportJson(raw: string): Promise<ConfigStatus> {
  // 同 setConfig：导入之后这批服务器会被重建。
  return invoke<ConfigStatus>("mcp_import_json", { raw }, T_SLOW);
}

/** 一个技能（或一个解析失败的 SKILL.md，带原因）。 */
export interface SkillInfo {
  name: string;
  description: string;
  /** SKILL.md 的完整路径。内置技能编在二进制里，没有路径，给空串。 */
  path: string;
  /** `builtin` 随应用分发；`plugin` 来自插件；`global` / `project` 是用户写的。 */
  source: "builtin" | "plugin" | "global" | "project";
  /** `source === "plugin"` 时是插件 id。 */
  plugin?: string;
  /** 描述里超出清单上限、模型看不到的那段。没超就没有。 */
  cut?: string;
  /** 解析失败的原因。没有 = 可用。 */
  error?: UiErrorPayload | null;
}

/** 当前可用的技能清单。`root` 传当前会话的项目根；null 只列全局。 */
export function skillsList(root: string | null): Promise<SkillInfo[]> {
  return invoke<SkillInfo[]>("skills_list", { root });
}

/** 平台支持 OS 级隔离、但当前用不了的原因。 */
export type SandboxBlocker =
  /** 差一次需要管理员的一次性安装。前端据此显示安装入口。 */
  | { kind: "needsElevatedInstall" }
  /** 装过但探测不通（找不到 srt-win、装了一半）。原因原样端出来，否则没法查。 */
  | { kind: "broken"; error: string };

/**
 * OS 级隔离在这台机器上**现在**能不能用。
 *
 * 和配置里的 `sandbox` 字段是两回事：那个是意图，这个是现实。Windows 上
 * 没装时两者会分叉 —— 意图开着、现实没有，命令照常裸跑（安全，但用户会
 * 莫名其妙多点很多确认框）。
 */
export interface SandboxStatus {
  /** 这个平台实现了没有。false = 代码里就没这一半，和用户装没装无关。 */
  implemented: boolean;
  /** 现在这一刻能不能真隔离。 */
  ready: boolean;
  /** 「隔离并断网」那档能不能真断网。false 时选它会整档退回不隔离。 */
  networkIsolation: boolean;
  /** `implemented && !ready` 时差的是什么。 */
  blocker: SandboxBlocker | null;
}

/** 探一次沙箱的真实可用性。只查不改，随时可调。 */
export function sandboxStatus(): Promise<SandboxStatus> {
  // 探测要起一次辅助进程。
  return invoke<SandboxStatus>("sandbox_status", undefined, T_SLOW);
}

/**
 * 跑那次一次性的提权安装。**会弹两次系统权限确认（UAC）。**
 *
 * 两步是分开提权的：第一步建专用账户，第二步摘掉出网栅栏（不摘的话沙箱内
 * 彻底断网）。调用前要让用户知道会弹两次，否则第二个弹窗看起来像出了问题。
 *
 * 慢，而且慢在等用户点对话框 —— 没有超时，取消会以一条给人看的话 reject。
 */
export function sandboxInstall(): Promise<void> {
  // 不设期限：全程都在等用户点那两个系统权限确认框。
  return invoke("sandbox_install", undefined, NO_DEADLINE);
}

/**
 * 卸载命令隔离：删掉沙箱专用账户与凭证。Windows 上会弹一次 UAC。
 *
 * 和安装一样慢在等用户点对话框；取消会以一条给人看的话 reject。
 */
export function sandboxUninstall(): Promise<void> {
  // 同 sandboxInstall：等的是用户点 UAC。
  return invoke("sandbox_uninstall", undefined, NO_DEADLINE);
}

// ── 插件 ──────────────────────────────────────────────

/** 插件清单元数据（各家格式收成一个形状）。 */
export interface PluginMeta {
  name: string;
  displayName?: string;
  version?: string;
  description?: string;
  author?: string;
  homepage?: string;
  repository?: string;
  license?: string;
  keywords?: string[];
}

/** Riot 暂不支持的组件。设置页要列出来，不能静默丢。 */
export interface PluginUnsupported {
  /** `agents` / `rules` / `lspServers` / `hookEvent:SessionStart` … */
  component: string;
  detail: string;
}

/** 插件带了什么，名字都是装完之后对外的样子。 */
export interface PluginComponents {
  skills: string[];
  commands: string[];
  hooks: { event: string; matcher: string; command: string }[];
  mcpServers: { id: string; transport: "stdio" | "http"; detail: string }[];
  pathDirs: string[];
  envKeys: string[];
  selfChecks: string[];
}

/** 一个已登记（或待安装）的插件。 */
export interface PluginStatus {
  id: string;
  enabled: boolean;
  version: string;
  root: string;
  /** 链接的本地目录（开发模式）。 */
  linked: boolean;
  source: { kind: "local" | "git" | "archive" | "legacy"; detail: string; commit?: string };
  marketplace?: string;
  meta?: PluginMeta;
  format?: "agent-plugins" | "claude-code" | "cursor";
  /** 清单整个读不了的原因。 */
  fatal?: UiErrorPayload;
  problems: { path: string; error: UiErrorPayload }[];
  unsupported: PluginUnsupported[];
  platformOk: boolean;
  components: PluginComponents;
  /** 市场里的可装版本；和 `version` 不同 = 可升级。 */
  availableVersion?: string;
}

/** 市场里的一条。 */
export interface MarketEntry {
  marketplace: string;
  name: string;
  description?: string;
  version?: string;
  author?: string;
  homepage?: string;
  category?: string;
  tags?: string[];
  source:
    | { kind: "git"; url: string; gitRef?: string; subdir?: string }
    | { kind: "archive"; platforms: Record<string, { url: string; sha256: string; size: number; installedSize: number }> };
  supported: boolean;
  downloadSize: number;
  installedSize: number;
}

/** 一个市场拉下来的样子。拉失败时 `error` 有值、`plugins` 为空。 */
export interface Marketplace {
  id: string;
  source: string;
  name: string;
  plugins: MarketEntry[];
  error?: UiErrorPayload;
}

/** 配置里的一条市场。 */
export interface MarketplaceConfig {
  id: string;
  source: string;
  enabled: boolean;
}

/** 前端发来的"装这个"。 */
export type PluginSourceRequest =
  | { kind: "local"; path: string }
  | { kind: "git"; url: string; gitRef?: string; subdir?: string }
  | { kind: "market"; marketplace: string; name: string };

/** 确认页要的预览。 */
export interface PluginPreview {
  token: string;
  plugin: PluginStatus;
  /** 内容已经真的读过了（git / 本地），还是只有市场说的（压缩包）。 */
  contentsVerified: boolean;
  downloadSize: number;
  installedSize: number;
  /** 同 id 已装的版本；有值 = 这次是覆盖/升级。 */
  replacesVersion?: string;
}

/**
 * 安装进度。各阶段耗时差着数量级，所以分开报而不是合成一个百分比。
 * `starting` 是前端自己造的占位：命令已经发出、宿主还没推第一条进度
 * 的那一两秒 —— 宿主从不发它。
 */
export type PluginProgress =
  | { kind: "starting" }
  | { kind: "cloning" }
  | { kind: "downloading"; received: number; total: number }
  | { kind: "verifying" }
  | { kind: "extracting" }
  | { kind: "selfCheck" }
  | { kind: "done"; version: string }
  | { kind: "failed"; error: UiErrorPayload };

/** 已登记的插件清单。读的是本地目录，不走网络。 */
export function pluginsStatus(): Promise<PluginStatus[]> {
  return invoke<PluginStatus[]>("plugins_status", undefined, T_SLOW);
}

/** 市场清单。`refresh` 强制重拉，否则有缓存用缓存。 */
export function pluginsMarket(refresh: boolean): Promise<Marketplace[]> {
  // 要拉远端清单（拉不到时宿主装进各自的 error，不 reject）。
  return invoke<Marketplace[]>("plugins_market", { refresh }, T_SLOW);
}

/** 准备安装：取下来、读清单、给确认页一份预览。git 来源要 clone，可能慢。 */
export function pluginsPrepare(source: PluginSourceRequest): Promise<PluginPreview> {
  return invoke<PluginPreview>("plugins_prepare", { source }, NO_DEADLINE);
}

/** 用户确认后真的装。装完即可用，不需要重启。 */
export function pluginsCommit(token: string, onProgress: (p: PluginProgress) => void): Promise<void> {
  const channel: HostChannel<PluginProgress> = transport.channel<PluginProgress>();
  channel.onmessage = onProgress;
  // 不设期限：几十上百兆的下载 + 解压 + 自检，慢网上十几分钟都可能。
  // 进度有自己的通道，卡没卡从进度条上看得出来，不需要期限来兜。
  return invoke<void>("plugins_commit", { token, onProgress: channel }, NO_DEADLINE).finally(() =>
    channel.dispose?.(),
  );
}

/** 放弃一次准备好的安装（确认页点了取消）。 */
export function pluginsDiscard(token: string): Promise<void> {
  return invoke("plugins_discard", { token });
}

/** 启停一个插件。 */
export function pluginsSetEnabled(id: string, enabled: boolean): Promise<void> {
  return invoke("plugins_set_enabled", { id, enabled }, T_SLOW);
}

/** 卸载一个插件，连带摘掉它带的 MCP 服务器。 */
export function pluginsUninstall(id: string): Promise<void> {
  // 删几万个小文件，机械盘上不快。
  return invoke("plugins_uninstall", { id }, T_SLOW);
}

/** 升级到来源里的最新版。 */
export function pluginsUpdate(id: string, onProgress: (p: PluginProgress) => void): Promise<void> {
  const channel: HostChannel<PluginProgress> = transport.channel<PluginProgress>();
  channel.onmessage = onProgress;
  return invoke<void>("plugins_update", { id, onProgress: channel }, NO_DEADLINE).finally(() =>
    channel.dispose?.(),
  );
}

/** 整体替换市场列表。回保存后的配置，调用方拿它刷新 `ConfigStatus`。 */
export function pluginsSetMarketplaces(marketplaces: MarketplaceConfig[]): Promise<ConfigStatus> {
  return invoke<ConfigStatus>("plugins_set_marketplaces", { marketplaces });
}

/** 登记一个项目目录（验证并规范化），返回 canonical 根。不创建会话。 */
export function addProject(path: string): Promise<string> {
  return invoke<string>("add_project", { path });
}

/** 在某个项目下开新会话。返回的会话从创建起绑定这个目录。 */
export function createSession(root: string): Promise<SessionInfo> {
  return invoke<SessionInfo>("create_session", { root });
}

/** 哪些路径现在不是目录。只看、不改配置。侧栏用来标失效项目。 */
export function probeDirs(paths: string[]): Promise<string[]> {
  return invoke<string[]>("probe_dirs", { paths });
}

/**
 * 哪些路径现在是目录。引用块靠它决定画文件夹图标。
 *
 * 复用 `probe_dirs`（它本就是 `!is_dir` 的过滤），不另开命令。
 */
export async function existingDirs(paths: string[]): Promise<Set<string>> {
  if (paths.length === 0) return new Set();
  const notDir = new Set(await probeDirs(paths));
  return new Set(paths.filter((p) => !notDir.has(p)));
}

/** 所有活着的会话。启动或刷新后用它对齐侧边栏。 */
export function listSessions(): Promise<SessionInfo[]> {
  return invoke<SessionInfo[]>("list_sessions");
}

/**
 * 一个会话的完整历史 + 此刻是否有轮子在跑。切回会话时重建对话流。
 *
 * 忙碌状态跟着历史一起回：分两次问会在中间留一个窗口，那一瞬间界面
 * 显示空闲（没有停止键），而模型正在干活。
 */
export interface HistorySnapshot {
  messages: Message[];
  /** 压缩边界之前的消息。模型看不见，界面画在分割线上面。 */
  archived: Message[];
  busy: boolean;
  compacting: boolean;
  /** 还在等用户回答的权限询问。切回会话时靠它重建弹窗。 */
  pendingAsks: PendingAsk[];
  /** 正在流式生成的正文。流式增量不进历史，切回来靠它接着显示。 */
  liveText: string;
  /** 正在流式生成的思考。缺了它思考块的字数会清零重数。 */
  liveThinking: string;
  /** 后台子 agent（跑着的和刚结束的）。事件只在变化时推，面板靠它重建。 */
  tasks: BackgroundTaskView[];
  /**
   * 最近一轮的失败。它不在历史里（失败是会话状态，不是对话内容），切回
   * 会话时靠这个把红卡画回末尾；宿主在下一轮开始时清掉。缺省/空 = 没有。
   */
  lastError?: AgentError | null;
  /** 有文件切片的用户提问 id。界面只在这些气泡上画回退。 */
  checkpointIds?: string[];
  /** 最近一次 Restore 还能 Redo。 */
  redoAvailable?: boolean;
}

export function getHistory(sessionId: string): Promise<HistorySnapshot> {
  // 首次访问要把 transcript 从盘上水合起来，长会话是一次大反序列化。
  return invoke<HistorySnapshot>("get_history", { sessionId }, T_SLOW);
}

/**
 * 删除会话（正在跑的轮子会被中断）。幂等。worktree 会话：`discardWorktree`
 * 为 true 连 worktree 和分支一起删，false 留着，不给就干净才删。
 */
export function deleteSession(sessionId: string, discardWorktree?: boolean): Promise<void> {
  // 要等正在跑的那一轮真正收尾（内核补齐悬空的 tool_result）。
  return invoke("delete_session", { sessionId, discardWorktree: discardWorktree ?? null }, T_SLOW);
}

/** 重命名会话。空标题清除手动名，回退到第一条消息。 */
export function renameSession(sessionId: string, title: string): Promise<void> {
  return invoke("rename_session", { sessionId, title });
}

/**
 * 把项目从列表移除，连带关闭它下面的会话。**不删磁盘上的目录。**
 * 返回被关闭的会话 id。
 */
export function removeProject(root: string): Promise<string[]> {
  // 连带关掉这个项目下的每个会话，同 deleteSession 的理由。
  return invoke<string[]>("remove_project", { root }, T_SLOW);
}

/* ── 内置浏览器面板 ─────────────────────────── */

/** 一帧画面。`data` 是 JPEG 的原始字节;宽高是 CSS 像素（坐标换算用它）。 */
export interface BrowserFrame {
  /** 标注 ArrayBuffer 后端:默认的 ArrayBufferLike 进不了 Blob（TS 5.7+）。 */
  data: Uint8Array<ArrayBuffer>;
  width: number;
  height: number;
}

/**
 * 面板发给页面的输入。
 *
 * 坐标是**页面坐标**（相对视口左上角的 CSS 像素）。面板负责把自己的 DOM
 * 坐标换算过来 —— 它知道当前缩放比例，宿主不知道。
 */
export type BrowserInput =
  | { kind: "click"; x: number; y: number; button: string }
  /** 鼠标按下/抬起。面板转发这两条（而不是合成的 click），页面里才能
   *  拖拽选字、拖滑块、双击选词。clickCount 让双击/三击成立。 */
  | { kind: "down"; x: number; y: number; button: string; clickCount: number }
  | { kind: "up"; x: number; y: number; button: string; clickCount: number }
  /** `button` 是此刻按着的键。拖动期间必须带 —— Blink 收到"没按键"的移动
   *  会把按下状态清掉，拖选、拖滑块在第一下移动就断。 */
  | { kind: "move"; x: number; y: number; button?: string }
  /** 两个轴都要发。页面通常比面板宽，只发 deltaY 的话右边那截永远看不到。 */
  | { kind: "scroll"; x: number; y: number; deltaX: number; deltaY: number }
  | { kind: "text"; text: string }
  /** 输入法正在组字，text 是还没上屏的临时内容；空串表示取消。 */
  | { kind: "compose"; text: string }
  | { kind: "key"; key: string };

/** 标签栏上的一页。 */
export interface TabInfo {
  id: number;
  /** 页面地址。空 = 停在空白页，也就是"新标签页"。 */
  url: string;
  /** 页面标题。加载完之前是空的。 */
  title: string;
  canBack: boolean;
  canForward: boolean;
}

/**
 * 面板要显示的全部状态。
 *
 * 标签栏和工具栏一起回:它们描述的是同一个时刻。分两条查询的话，切标签的
 * 瞬间会出现"标签栏已经高亮了新页、地址栏还是旧页"这种自相矛盾的中间态。
 */
export interface PanelState {
  tabs: TabInfo[];
  /** 当前显示的那一页。没有标签页时是 0。 */
  active: number;
}

/** 面板的画面订阅。 */
export interface BrowserSubscription extends Subscription {
  /**
   * 让宿主停掉**这一次**订阅的出口（最后一个观看者走了才真的停编码 ——
   * 没人看的时候继续推是白烧 CPU）。`unsubscribe` 只停本地分发，两个都要调。
   */
  close(): Promise<void>;
}

/**
 * 画面订阅的序号。和 `subscribeEpoch` 同一个用法：单调递增、全局唯一。
 *
 * `[约束]` open 和它对应的 close 必须带同一个数。两者在宿主侧是并发任务，
 * 落地顺序没有保证；桌面窗口在宿主眼里又只是同一个观看者 —— 不带序号的
 * 话，晚到的旧 close 会把新订阅刚装上的通道摘掉（推流被停），或者旧 open
 * 用一条已经弃用的通道盖掉新的（帧全进死通道）。两种终态面板都永远停在
 * 「浏览器启动中…」。dev 下 StrictMode 每次挂载都连发 open → close → open，
 * 三条稍一乱序就中。见宿主 `AppState::browser_open_for`。
 */
let browserEpoch = 0;

/**
 * 打开面板，开始接收画面。
 *
 * 返回的 unsubscribe 只停止本地分发；要让宿主停止编码必须调返回值上的
 * {@link BrowserSubscription.close}。
 */
export function openBrowser(
  sessionId: string,
  onFrame: (f: BrowserFrame) => void,
  /**
   * 浏览器就绪时的标签栏状态。
   *
   * 有它才不用等下一次定时同步 —— 浏览器起来要一秒，再叠一个轮询间隔的话，
   * 用户看到的是"开了面板、空等两秒、才冒出一个标签页"。
   */
  onReady?: (s: PanelState) => void,
): BrowserSubscription {
  let active = true;
  const epoch = ++browserEpoch;
  // 帧是二进制:8 字节小端头（宽、高，各 u32）+ JPEG 字节，和宿主的
  // browser_open 对齐。不走 JSON —— 每帧几百 KB 的 base64 要在主线程上
  // JSON.parse，正是滚动时和输入事件抢时间的那一刀。
  const channel: HostChannel<ArrayBuffer> = transport.channel<ArrayBuffer>();
  channel.onmessage = (buf) => {
    if (!active) return;
    const head = new DataView(buf);
    onFrame({
      width: head.getUint32(0, true),
      height: head.getUint32(4, true),
      data: new Uint8Array(buf, 8),
    });
  };
  // 宽期限：第一次开要拉起整个浏览器进程。
  const ready = invoke<PanelState>(
    "browser_open",
    { sessionId, epoch, onFrame: channel },
    T_SLOW,
  ).then(
    (s) => {
      if (active) onReady?.(s);
    },
    (e: unknown) => {
      if (active) console.error("Failed to open browser panel", e);
    },
  );
  return {
    unsubscribe() {
      active = false;
      channel.dispose?.();
    },
    ready,
    close() {
      return invoke("browser_close", { sessionId, epoch });
    },
  };
}

export function browserNavigate(sessionId: string, url: string): Promise<void> {
  // 下面三条都要等页面加载完，慢站点上几十秒是常态。
  return invoke("browser_navigate", { sessionId, url }, T_SLOW);
}

/** 在历史里走一步：-1 后退，+1 前进。返回当前页走完之后的状态。 */
export function browserHistory(sessionId: string, delta: number): Promise<TabInfo> {
  return invoke<TabInfo>("browser_history", { sessionId, delta }, T_SLOW);
}

export function browserReload(sessionId: string): Promise<void> {
  return invoke("browser_reload", { sessionId }, T_SLOW);
}

/** 标签栏 + 工具栏的状态。页面自己跳转时只能靠问，没有通知。 */
export function browserState(sessionId: string): Promise<PanelState> {
  return invoke<PanelState>("browser_state", { sessionId });
}

/** 新开一个标签页并切过去。 */
export function browserNewTab(sessionId: string): Promise<PanelState> {
  return invoke<PanelState>("browser_new_tab", { sessionId });
}

/** 关一个标签页。关掉最后一个就是空清单，不补新页 —— 界面据此收掉
 *  浏览器标签。 */
export function browserCloseTab(sessionId: string, tab: number): Promise<PanelState> {
  return invoke<PanelState>("browser_close_tab", { sessionId, tab });
}

/** 切到某个标签页。画面、工具栏和模型的浏览器工具都跟着它。 */
export function browserSelectTab(sessionId: string, tab: number): Promise<PanelState> {
  return invoke<PanelState>("browser_select_tab", { sessionId, tab });
}

/**
 * 订阅标签清单的变更（开 / 关 / 切页）。通知不带内容 —— 收到就该立刻
 * 重查一次 {@link browserState}，新标签才能和画面同时出现，不用等下
 * 一拍轮询。返回退订函数（只停本地分发；宿主的通道在下次订阅时替换，
 * 取舍见宿主 browser_watch_tabs 的说明）。
 */
export function watchBrowserTabs(sessionId: string, onChange: () => void): () => void {
  let live = true;
  const channel: HostChannel<boolean> = transport.channel<boolean>();
  channel.onmessage = () => {
    if (live) onChange();
  };
  invoke("browser_watch_tabs", { sessionId, onChange: channel }).catch((e: unknown) => {
    // 会话没了、浏览器起不来 —— 标签栏退化成纯轮询，不值得打扰用户。
    console.warn("Failed to subscribe to browser tab changes", e);
  });
  return () => {
    live = false;
    channel.dispose?.();
  };
}

/**
 * 告诉宿主画面区现在多大（CSS 像素）以及屏幕的像素密度，页面视口会跟着变。
 *
 * 尺寸不同步的话，帧的比例和面板的比例对不上，画面周围会留出黑边 —— 而且
 * 页面是被整体缩小塞进来的，字会小到看不清。
 *
 * 密度不同步的话，尺寸和比例都是对的，只是糊:帧按一倍出，面板要按两倍铺，
 * 中间那次放大让所有文字的边缘发虚。
 */
export function browserResize(
  sessionId: string,
  width: number,
  height: number,
  scale: number,
  /** 面板画面区 CSS 像素。推流按它封顶，页面视口仍是 width×height。 */
  viewWidth: number,
  viewHeight: number,
): Promise<void> {
  return invoke("browser_resize", {
    sessionId,
    width,
    height,
    scale,
    viewWidth,
    viewHeight,
  });
}

export function browserInput(sessionId: string, input: BrowserInput): Promise<void> {
  return invoke("browser_input", { sessionId, input });
}

/** 页面里当前选中的文本。没选是空串。面板的"复制"用它把选区取回本侧。 */
export function browserSelection(sessionId: string): Promise<string> {
  return invoke<string>("browser_selection", { sessionId });
}

/** 面板取件的结果：用户在面板里点中的那个元素。 */
export interface PickResult {
  /** 能直接喂给模型的 CSS 选择器。 */
  selector: string;
  /** 给用户看的一句话（标签、id、类、截断的文字）。 */
  description: string;
}

/**
 * 取件结果借用 Composer 现成的 `insertText` 通道送进输入框（省得再从
 * App 往下多穿一层 prop）。用一个不可能出现在正常文本里的前缀把结构化的
 * PickResult 编进字符串，Composer 认出前缀就渲染成"元素色块"，认不出就
 * 照旧当普通文本插入。前缀用 NUL —— 用户不可能打出来。
 */
const PICK_SENTINEL = "\u0000riot-pick\u0000";
const PLAIN_SENTINEL = "\u0000riot-plain\u0000";
/** 文件树"添加到对话"：一个 `@` 引用块，值是项目内相对路径。 */
const REF_SENTINEL = "\u0000riot-ref\u0000";

export function encodePickForComposer(p: PickResult): string {
  return PICK_SENTINEL + JSON.stringify(p);
}

export function encodeRefForComposer(rel: string): string {
  return REF_SENTINEL + rel;
}

export function decodeRefFromComposer(s: string): string | null {
  if (!s.startsWith(REF_SENTINEL)) return null;
  return s.slice(REF_SENTINEL.length) || null;
}

/** 一个应用块（`@应用`），后面可以跟一段话。 */
const APP_SENTINEL = "\u0000riot-app\u0000";

/**
 * 「修改」「让 Riot 修」带进输入框的东西：一个应用块，加可选的一段话（报错、
 * 应用里 sendPrompt 的那句）。应用块发给模型时自带目录和「先读 AGENTS.md」
 * （见 promptText 的 appMark），用户看到的只是 `@名称`。
 */
export interface ComposerApp {
  dir: string;
  name: string;
  text?: string;
}

export function encodeAppForComposer(a: ComposerApp): string {
  return APP_SENTINEL + JSON.stringify(a);
}

export function decodeAppFromComposer(s: string): ComposerApp | null {
  if (!s.startsWith(APP_SENTINEL)) return null;
  try {
    return JSON.parse(s.slice(APP_SENTINEL.length)) as ComposerApp;
  } catch {
    return null;
  }
}

/** 定时任务开场白：原样进输入框，不要包代码围栏（那是终端选区用的）。 */
export function encodePlainForComposer(s: string): string {
  return PLAIN_SENTINEL + s;
}

export function decodePlainFromComposer(s: string): string | null {
  if (!s.startsWith(PLAIN_SENTINEL)) return null;
  return s.slice(PLAIN_SENTINEL.length);
}

/** 认不出前缀返回 null（那就是普通 insertText，走原来的围栏逻辑）。 */
export function decodePickFromComposer(s: string): PickResult | null {
  if (!s.startsWith(PICK_SENTINEL)) return null;
  try {
    return JSON.parse(s.slice(PICK_SENTINEL.length)) as PickResult;
  } catch {
    return null;
  }
}

/**
 * 面板取件：把面板里的一个坐标命中测试成元素的选择器 + 描述。
 * 坐标是视口 CSS 坐标（和 browserInput 同一套）。点不到元素返回 null。
 */
export function browserPick(
  sessionId: string,
  x: number,
  y: number,
): Promise<PickResult | null> {
  return invoke<PickResult | null>("browser_pick", { sessionId, x, y });
}

/** 取件模式下鼠标移动：把高亮框移到光标下的元素上（前端节流后再调）。 */
export function browserPickHover(sessionId: string, x: number, y: number): Promise<void> {
  return invoke("browser_pick_hover", { sessionId, x, y });
}

/** 撤掉取件高亮框（退出取件模式 / 鼠标离开画面 / 点选完成）。 */
export function browserPickClear(sessionId: string): Promise<void> {
  return invoke("browser_pick_clear", { sessionId });
}

/** 本会话已授权的渗透 scope（host 列表）。给 scope 管理面板看。 */
export function browserScopeList(sessionId: string): Promise<string[]> {
  return invoke<string[]>("browser_scope_list", { sessionId });
}

/** 撤销一个渗透 scope 授权。之后对该目标的侵入性动作会重新要求授权。 */
export function browserScopeRevoke(sessionId: string, host: string): Promise<void> {
  return invoke("browser_scope_revoke", { sessionId, host });
}

/* ── 底部终端面板 ───────────────────────────── */

/**
 * 宿主推来的终端事件。
 *
 * `data` 是 base64 的原始字节 —— 输出的 chunk 边界随时可能切在一个 UTF-8
 * 序列中间，按字符串传会把半个字变成替换符。解码成 Uint8Array 交给 xterm，
 * 它自带跨 chunk 的解码器。
 */
export type TermEvent = { kind: "data"; data: string } | { kind: "exit" };

/**
 * 开一个终端：在 `root` 目录起用户的默认 shell。返回终端 id。
 *
 * `root` 传 null 或目录不存在时退回家目录 —— 终端还是要开，只是位置
 * 不理想。开不出来（PTY 分配失败）才 reject。
 */
export function termOpen(
  root: string | null,
  cols: number,
  rows: number,
  onEvent: (ev: TermEvent) => void,
): Promise<number> {
  const channel: HostChannel<TermEvent> = transport.channel<TermEvent>();
  channel.onmessage = onEvent;
  return invoke<number>("term_open", { root, cols, rows, onEvent: channel });
}

/** 一个已经存在的终端。 */
export interface TermSummary {
  id: number;
  /** 模型起的服务带它给的标题；用户自己开的 shell 是 null，默认名由前端按语言起。 */
  title: string | null;
  /** 起它的命令。模型起的服务才有；用户自己开的 shell 是 null。 */
  command: string | null;
  running: boolean;
  /** 用户把这个终端交给模型看了。 */
  shared: boolean;
  /** 起它的会话（模型起的服务才有）。用户自己开的 shell 是 null。 */
  owner: string | null;
}

/**
 * 把一个终端交给模型看 / 收回来。
 *
 * 只有用户能调这条路 —— 模型侧没有对应接口，它不能给自己开权限。
 * 共享只给读：它读得到输出，但停不掉这个终端。
 */
export function termShare(id: number, shared: boolean): Promise<void> {
  return invoke("term_share", { id, shared });
}

/** 现有的终端。面板重建标签栏、发现模型起了新服务，都靠它。 */
export function termList(): Promise<TermSummary[]> {
  return invoke<TermSummary[]>("term_list");
}

/**
 * 挂到一个已经在跑的终端上，并回放它已有的输出。
 *
 * 模型起的服务在面板打开之前就在跑了 —— 没有这条，那些输出永远到不了
 * 用户眼前。
 */
export function termAttach(id: number, onEvent: (ev: TermEvent) => void): Promise<void> {
  const channel: HostChannel<TermEvent> = transport.channel<TermEvent>();
  channel.onmessage = onEvent;
  return invoke("term_attach", { id, onEvent: channel });
}

/** 键盘输入原样打进 shell。`data` 是 xterm 的 onData 给的串（含控制序列）。 */
export function termWrite(id: number, data: string): Promise<void> {
  return invoke("term_write", { id, data });
}

/** 终端区尺寸变了，PTY 跟着变 —— 不同步的话 shell 按旧宽度折行。 */
export function termResize(id: number, cols: number, rows: number): Promise<void> {
  return invoke("term_resize", { id, cols, rows });
}

/** 关一个终端（杀掉 shell）。幂等。 */
export function termClose(id: number): Promise<void> {
  return invoke("term_close", { id });
}

/** 这个终端的前台有没有正在跑的进程。关标签前的确认用。 */
export function termBusy(id: number): Promise<boolean> {
  return invoke<boolean>("term_busy", { id });
}

/** 在系统文件管理器（访达/资源管理器）里显示这个目录。 */
export async function revealInFinder(path: string): Promise<void> {
  // 网页版里没有"这台机器"可打开。所有本地打开类操作统一用这句拒绝。
  if (!host.openLocal) throw new Error(t("errors.webNoLocalOpen"));
  const { revealItemInDir } = await import("@tauri-apps/plugin-opener");
  await revealItemInDir(path);
}

/** 用系统默认应用打开路径。失败会抛，调用方自己决定怎么告诉用户。 */
export async function openPath(path: string): Promise<"opened" | "revealed"> {
  if (!host.openLocal) throw new Error(t("errors.webNoLocalOpen"));
  // 宿主自己开：先查存在（opener 分离式启动，不存在也报成功），可执行类
  // 文件不打开、改成在文件夹里显示。不走 opener 插件的 open_path —— 它按
  // 目录划范围，Windows 上 D 盘项目里的文件全被拒（见 src-tauri/src/open_local.rs）。
  return invoke<"opened" | "revealed">("open_local_path", { path });
}

/** 用系统浏览器打开网址。失败会抛。浏览器里就是开个新标签。 */
export async function openInBrowser(url: string): Promise<void> {
  if (!host.openLocal) {
    // noopener：新页面拿不到 window.opener，别让外站摸到这个页面。
    if (!window.open(url, "_blank", "noopener,noreferrer")) {
      throw new Error(t("errors.popupBlocked"));
    }
    return;
  }
  const { openUrl } = await import("@tauri-apps/plugin-opener");
  await openUrl(url);
}

/**
 * 发一条系统通知。
 *
 * 桌面上交给宿主发（`notify` 命令）：Windows 的横幅要挂在应用自己的
 * AppUserModelID 下才会显示 Riot 的名字和图标，这件事只有 Rust 侧做得了
 * —— 通知插件的 JS 接口在 dev 目录下跑时会把通知挂到 PowerShell 名下。
 * 宿主那边失败只记日志，不回错。
 *
 * 失败静默：通知是锦上添花，平台不支持、用户拒绝都不值得打断调用方。
 * 文案由调用方给，这层只负责把能力接出来。
 */
export async function notify(title: string, body: string): Promise<void> {
  try {
    if (!host.nativeWindow) {
      // 浏览器的通知 API。权限只在第一次要 —— 被拒绝就永远沉默，不反复
      // 骚扰。非安全上下文（http://192.168.…）下多半不可用，静默跳过和
      // 被拒绝是同一种结局。
      if (typeof Notification === "undefined") return;
      let perm = Notification.permission;
      if (perm === "default") perm = await Notification.requestPermission();
      if (perm === "granted") new Notification(title, { body });
      return;
    }
    await invoke<void>("notify", { title, body });
  } catch {
    // 平台不支持或用户拒绝 —— 无声跳过
  }
}

/**
 * 原生菜单的文案：托盘菜单（Windows / Linux）和应用菜单（macOS）。键见
 * `lib/nativeMenu`。浏览器里两样都没有，不调。
 */
export async function nativeLabels(labels: Record<string, string>): Promise<void> {
  if (!host.nativeWindow) return;
  await invoke<void>("native_labels", { labels });
}

/** macOS 应用菜单里点了一项（帮助菜单的链接宿主自己开，不会来这里）。 */
export function onMenuCommand(cb: (command: string) => void): () => void {
  return listenGlobal<string>("menu_command", cb);
}

/* ── 定时任务 ───────────────────────────────── */

/** 全部定时任务，next_run 近的在前。 */
export async function scheduleList(): Promise<ScheduledTask[]> {
  return invoke("schedule_list");
}

/** 表单手动创建。宿主校验并返回新任务；时间给错了错误信息里带当前时刻。 */
export async function scheduleCreate(draft: ScheduleDraft): Promise<ScheduledTask> {
  return invoke("schedule_create", { draft });
}

/** 暂停 / 恢复。返回更新后的任务（恢复会重算下次运行）。 */
export async function scheduleSetEnabled(id: string, enabled: boolean): Promise<ScheduledTask> {
  return invoke("schedule_set_enabled", { id, enabled });
}

/** 编辑任务（详情面板的保存）。补丁里没给的项不动。 */
export async function scheduleUpdate(id: string, patch: SchedulePatch): Promise<ScheduledTask> {
  return invoke("schedule_update", { id, patch });
}

export async function scheduleDelete(id: string): Promise<void> {
  return invoke("schedule_delete", { id });
}

/** 立即跑一次（「立即运行」与错过补跑共用），不影响周期任务的节奏。 */
export async function scheduleRunNow(id: string): Promise<void> {
  return invoke("schedule_run_now", { id });
}

/** 启动时发现的错过运行（App 关着时到点没跑成的）。 */
export async function scheduleMissed(): Promise<MissedRun[]> {
  return invoke("schedule_missed");
}

/** 用户看过错过提示了（补跑或算了都一样），清掉别再弹。 */
export async function scheduleAckMissed(): Promise<void> {
  return invoke("schedule_ack_missed");
}

/**
 * 定时任务开跑 / 跑完的全局事件。前端拿它立即刷新会话列表
 * （后台新会话要马上出现在侧栏）和任务面板。
 */
export function subscribeScheduleRuns(cb: (run: ScheduleRun) => void): () => void {
  return listenGlobal<ScheduleRun>("schedule_run", cb);
}

/**
 * 任务表变更（创建 / 暂停恢复 / 删除）。变更多半来自模型调工具 ——
 * 不订阅它的话，侧栏要等到任务首次运行才看得见刚创建的任务。
 */
export function subscribeScheduleChanges(cb: () => void): () => void {
  return listenGlobal<unknown>("schedule_changed", () => cb());
}

/**
 * 会话表变更（创建 / 删除 / 改名 / 标题 / 忙碌 / 项目列表）。
 *
 * 桌面窗口和网页版是同一宿主的两个观看者 —— 一端新建的会话另一端要
 * 立刻出现在侧栏。没有这条的话，另一端只能等到重启或忙碌轮询碰巧
 * 跑一次。收到后调 listSessions（顺带 getConfig，项目分组也在那里）。
 */
export function subscribeSessionsChanges(cb: () => void): () => void {
  return listenGlobal<unknown>("sessions_changed", () => cb());
}

/**
 * 订阅"config.json 被应用之外的东西改了、宿主已重新读入"。收到后
 * getConfig —— 不跟上的话，设置页下一次保存会把那份外部修改冲掉。
 */
export function subscribeConfigChanges(cb: () => void): () => void {
  return listenGlobal<unknown>("config_changed", () => cb());
}

/** 全局事件订阅的公共形状：同步返回退订函数，订阅本身异步落地。 */
function listenGlobal<T>(event: string, cb: (payload: T) => void): () => void {
  let stopped = false;
  let unlisten: (() => void) | undefined;
  void transport
    .listen<T>(event, (p) => {
      if (!stopped) cb(p);
    })
    .then((off) => {
      unlisten = off;
      if (stopped) off();
    })
    .catch(() => {
      // 监听挂不上（组件测试里没有宿主）就没有这类事件。
    });
  return () => {
    stopped = true;
    unlisten?.();
  };
}

/**
 * 与宿主的连接状态。桌面永远是 open；浏览器里会在断线 / 重连 / 要令牌
 * 之间切。立刻用当前状态回调一次。
 */
export function subscribeHostLink(cb: (s: LinkStatus) => void): () => void {
  return transport.onStatus(cb);
}

/**
 * 连接**重新**建立了。宿主侧绑在旧连接上的一切（会话事件出口、终端
 * 出口、浏览器面板）已随旧连接作废，订阅方要重新订阅、按快照对账。
 * 桌面永不触发。
 */
export function onHostReconnect(cb: () => void): () => void {
  return transport.onReconnect(cb);
}

/** 浏览器里：用一枚令牌（重新）连接宿主。桌面里无操作。 */
export function remoteSetToken(token: string): void {
  webTransport?.setToken(token);
}

/** 浏览器里：忘掉令牌并断开。桌面里无操作。 */
export function remoteClearToken(): void {
  webTransport?.clearToken();
}

/**
 * 浏览器里：上一次被宿主拒绝的原因（"令牌不对"、"尝试太频繁"），给令牌
 * 表单显示。没被拒过、或被拒后又成功连上过就是 null。桌面里永远 null。
 */
export function remoteDeniedReason(): UiTextPayload | null {
  return webTransport?.deniedReason() ?? null;
}

/** 远程访问服务的状态（设置页）。 */
export interface RemoteStatus {
  enabled: boolean;
  /** 宿主是无界面的 riot-server：监听地址由启动参数定，设置页不给开关、端口和绑定。 */
  managed: boolean;
  running: boolean;
  bind: "loopback" | "lan";
  port: number;
  listenAddr: string | null;
  urls: string[];
  loginUrl: string | null;
  qrSvg: string | null;
  token: string | null;
  connections: number;
  error: UiErrorPayload | null;
}

export function remoteStatus(): Promise<RemoteStatus> {
  return invoke<RemoteStatus>("remote_status");
}

/** 换一枚新令牌。旧链接和二维码即刻作废。返回新令牌。 */
export function remoteRotateToken(): Promise<string> {
  return invoke<string>("remote_rotate_token");
}

/** 宿主机的一层目录（网页版的目录选择器用）。 */
export interface DirBrowse {
  path: string;
  parent: string | null;
  entries: { name: string; path: string }[];
  error: UiErrorPayload | null;
  /** 请求的路径不存在，这次列的是退回去的家目录；值是原路径，界面要说明。 */
  missing: string | null;
}

/** 列出宿主机上 `path` 的子目录。不传从家目录开始。 */
export function browseDirs(path?: string | null): Promise<DirBrowse> {
  return invoke<DirBrowse>("browse_dirs", { path: path ?? null });
}

/**
 * 弹系统的目录选择框。`defaultPath` 指定起始目录（如会话根）。
 *
 * 只在桌面可用。浏览器里没有宿主机的目录对话框 —— 那边走
 * `useDirectoryPicker`（应用内的目录选择器，底层是 `browseDirs`）。
 */
export async function pickDirectory(defaultPath?: string): Promise<string | null> {
  if (!host.nativePaths) {
    throw new Error(t("errors.webUseInAppDirPicker"));
  }
  const { open } = await import("@tauri-apps/plugin-dialog");
  const picked = await open({
    directory: true,
    multiple: false,
    ...(defaultPath ? { defaultPath } : {}),
  });
  return typeof picked === "string" ? picked : null;
}

/**
 * 发一个最小请求，验证 base URL / key / 模型名。不传参数测当前激活的；
 * 设置页传"正在编辑的那个"。成功返回一句人话；失败时错误信息里已带原因。
 */
/**
 * 测一个模型能不能看图：发一张纯红色小图问颜色，答不出红色就算失败。
 * 引导页配视觉兼容时用 —— 只测「连得上」的话，看不了图的模型也会通过。
 */
export function testVision(providerId: string, model: string): Promise<string> {
  // 比内核那边的 60 秒上限多等一截：让内核自己的「60 秒内没有回答」先到，
  // 而不是前端先超时、只能说一句含糊的「宿主没有响应」。
  return invoke<string>("test_vision", { providerId, model }, 90_000);
}

export function testConnection(providerId?: string, model?: string): Promise<string> {
  // 真发一次请求，走网络。
  return invoke<string>(
    "test_connection",
    { providerId: providerId ?? null, model: model ?? null },
    T_SLOW,
  );
}

/**
 * 测搜索后端通不通。传正在编辑的地址；空 = 测内置，不用先保存。
 *
 * 会真发一次查询而不是只打首页 —— 首页 200 说明不了 JSON 输出开没开，
 * 而那正是最容易配错的一处。
 */
export function testSearchBackend(baseUrl: string): Promise<string> {
  // 同 testConnection：走网络。
  return invoke<string>("test_search_backend", { baseUrl }, T_SLOW);
}

/**
 * 剪贴板上的文件（绝对路径）。没有文件、或不是 macOS 时是空数组。
 *
 * 为什么不用 `ClipboardEvent.clipboardData`:那里的 `File` 对象没有磁盘
 * 路径，webview 出于沙箱安全从不给。而非图片文件要变成 `@引用`,引用认
 * 的就是路径。
 */
export function clipboardPaths(): Promise<string[]> {
  return invoke<string[]>("clipboard_paths");
}

/**
 * 拖到窗口上的那一批文件。
 *
 * 桌面：`paths` 是宿主机上的路径，`files` 空。
 * 浏览器：没有路径可言，`files` 是拖进来的 `File`（只在 drop 时有）——
 * 图片能直接读内容进附件条，别的文件没法变成引用，由 Composer 说明。
 * `paths` 和 `files` 都空 = 拖来的东西不是文件。
 */
export interface DragDrop {
  kind: "enter" | "over" | "leave" | "drop";
  paths: string[];
  files: File[];
}

/**
 * 窗口级的文件拖放（整个窗口都是落点，不只是输入框那一条）。
 *
 * 桌面走 Tauri 的原生拖放事件而不是 HTML5 的 `ondrop`:后者给的 `File` 没有
 * 磁盘路径，非图片文件就没法变成引用。代价是 webview 里的 HTML5 拖放事件
 * 全被原生层吃掉 —— 从浏览器直接拖一张图（磁盘上没有那个文件）这条路
 * 断了，那种图改用复制粘贴，见 `clipboardPaths`。
 *
 * 浏览器里正好反过来：只有 HTML5 那条路，只有 `File`。
 */
export function subscribeDragDrop(cb: (e: DragDrop) => void): () => void {
  if (!host.nativePaths) return subscribeHtmlDragDrop(cb);
  let stopped = false;
  let unlisten: (() => void) | undefined;
  void (async () => {
    try {
      const { getCurrentWebview } = await import("@tauri-apps/api/webview");
      unlisten = await getCurrentWebview().onDragDropEvent((e) => {
        if (stopped) return;
        const p = e.payload;
        cb({
          kind: p.type,
          paths: p.type === "enter" || p.type === "drop" ? p.paths : [],
          files: [],
        });
      });
      if (stopped) unlisten();
    } catch {
      // 不在 Tauri 里（组件测试）就没有拖放。
    }
  })();
  return () => {
    stopped = true;
    unlisten?.();
  };
}

/** HTML5 拖放，整个 window 是落点。enter/leave 用计数配对：子元素之间移动会连发 enter/leave。 */
function subscribeHtmlDragDrop(cb: (e: DragDrop) => void): () => void {
  let depth = 0;
  const hasFiles = (e: DragEvent) => Array.from(e.dataTransfer?.types ?? []).includes("Files");
  const onEnter = (e: DragEvent) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    depth += 1;
    if (depth === 1) cb({ kind: "enter", paths: [], files: [] });
  };
  const onOver = (e: DragEvent) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
    cb({ kind: "over", paths: [], files: [] });
  };
  const onLeave = (e: DragEvent) => {
    if (!hasFiles(e)) return;
    depth = Math.max(0, depth - 1);
    if (depth === 0) cb({ kind: "leave", paths: [], files: [] });
  };
  const onDrop = (e: DragEvent) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    depth = 0;
    cb({ kind: "drop", paths: [], files: Array.from(e.dataTransfer?.files ?? []) });
  };
  window.addEventListener("dragenter", onEnter);
  window.addEventListener("dragover", onOver);
  window.addEventListener("dragleave", onLeave);
  window.addEventListener("drop", onDrop);
  return () => {
    window.removeEventListener("dragenter", onEnter);
    window.removeEventListener("dragover", onOver);
    window.removeEventListener("dragleave", onLeave);
    window.removeEventListener("drop", onDrop);
  };
}

/** 窗口标题跟随当前项目 —— 多开窗口时用户靠标题分辨哪个是哪个。 */
export async function setWindowTitle(title: string): Promise<void> {
  if (!host.nativeWindow) {
    document.title = title;
    return;
  }
  const { getCurrentWindow } = await import("@tauri-apps/api/window");
  await getCurrentWindow().setTitle(title);
}

/**
 * 窗口是否处于系统全屏。
 *
 * macOS Overlay 标题栏的红绿灯只在窗口态占左上角；进全屏它们消失，
 * 侧栏收起时那 84px 让位就成了空白。尺寸变化时重问一次 —— Tauri 没有
 * 单独的 fullscreen 事件，resize 覆盖进/出全屏。
 */
export function subscribeFullscreen(cb: (full: boolean) => void): () => void {
  // 浏览器里没有红绿灯要让位，一律按"不是全屏"处理。
  if (!host.nativeWindow) return () => {};
  let stopped = false;
  let unlisten: (() => void) | undefined;
  void (async () => {
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      const win = getCurrentWindow();
      const emit = async () => {
        if (stopped) return;
        cb(await win.isFullscreen());
      };
      await emit();
      unlisten = await win.onResized(() => void emit());
      if (stopped) unlisten();
    } catch {
      // 不在 Tauri 里（纯浏览器、组件测试）就当没全屏。
    }
  })();
  return () => {
    stopped = true;
    unlisten?.();
  };
}

/**
 * 把窗口切进 / 切出系统全屏，返回切之前是不是已经全屏。浏览器里不管
 * （返回 null）—— 那里走页面自己的 requestFullscreen。
 *
 * 给视频全屏用（见 MediaControls 的 useVideoFullscreen）：桌面版不用
 * WebKit 的元素全屏，窗口全屏 + 页面里把播放器铺满，和 Electron 一样。
 */
export async function setWindowFullscreen(on: boolean): Promise<boolean | null> {
  if (!host.nativeWindow) return null;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const win = getCurrentWindow();
    const was = await win.isFullscreen();
    if (was !== on) await win.setFullscreen(on);
    return was;
  } catch {
    return null;
  }
}

/**
 * 原生窗口焦点变化。比 window 的 "focus" 事件多覆盖一类场景：
 * 睡眠唤醒时 WebView 可能不发 DOM focus（窗口一直"可见"），
 * 只有 Tauri 层这个事件可靠。
 */
export function subscribeWindowFocus(cb: (focused: boolean) => void): () => void {
  // 浏览器里只有 DOM 的 focus 事件，调用方已经在听它了。
  if (!host.nativeWindow) return () => {};
  let stopped = false;
  let unlisten: (() => void) | undefined;
  void (async () => {
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      unlisten = await getCurrentWindow().onFocusChanged(({ payload }) => {
        if (!stopped) cb(payload);
      });
      if (stopped) unlisten();
    } catch {
      // 不在 Tauri 里（纯浏览器、组件测试）。DOM 的 focus 监听兜底。
    }
  })();
  return () => {
    stopped = true;
    unlisten?.();
  };
}
