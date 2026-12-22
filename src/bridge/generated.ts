/* 由 schemas/protocol.json 生成，勿手改。改 crates/riot-protocol 里的 Rust 类型后跑 pnpm gen */

export type AgentEvent =
  | {
      after?: Transition | null;
      model: string;
      turn: number;
      type: "request_start";
    }
  | AgentEventDelta
  | AgentEventMessage
  | {
      payload: ProgressPayload;
      tool_use_id: string;
      type: "progress";
    }
  | {
      detail: PermissionAsk;
      request_id: string;
      type: "permission_request";
    }
  | {
      reason: DecisionReason;
      request_id: string;
      type: "permission_resolved";
    }
  | {
      type: "compacting";
    }
  | {
      attempt: number;
      max: number;
      type: "retrying";
    }
  | {
      after_tokens: number;
      before_tokens: number;
      strategy: CompactStrategy;
      type: "compacted";
    }
  | {
      mode: PermissionMode;
      planning?: boolean;
      type: "mode_changed";
    }
  | {
      message_id: string;
      /**
       * 撤回之后这个会话一条消息都不剩了。
       *
       * 宿主据此把自动标题一并撤掉：标题正是从这条消息取的，留着就是
       * 一个空会话顶着一句从没发出去的话，而且之后真正的第一句话
       * 再也改不动它了。
       */
      session_empty: boolean;
      type: "prompt_withdrawn";
    }
  | {
      task: BackgroundTaskView;
      type: "background_task";
    }
  | {
      suspension: Suspension;
      type: "suspended";
    }
  | {
      reason: TerminalReason;
      type: "done";
    };
/**
 * 一轮结束后为什么继续。
 *
 * `[约束]` 每次主循环 `continue` 之前必须设置它，并带进下一个
 * [`AgentEvent::RequestStart`]。这是把「恢复路径」变成可观测行为的唯一手段。
 *
 * 放在 protocol 而不是 core，是因为前端也要用 —— 用户需要知道
 * 「转了 30 秒是因为在压缩上下文」，而不是以为卡住了。
 */
export type Transition =
  | "next_turn"
  | "reactive_compact_retry"
  | "output_limit_recovery"
  | "stream_retry"
  | "stop_hook_blocking"
  | "todo_reconcile"
  | "token_budget_nudge"
  | "resumed_after_user";
/**
 * 流式增量。高频（每秒可能上百条），仅用于打字机效果。
 *
 * **不进 transcript，黄金回放测试也会忽略它** —— 断言 Delta
 * 会让用例极其脆弱，改一点流式切分逻辑就全红。
 */
export type AgentEventDelta = StreamDelta & {
  type: "delta";
};
/**
 * 流式增量的种类。
 *
 * `[约束]` tag 必须是 `kind`，不能是 `type`。
 *
 * `AgentEvent::Delta` 是 newtype variant，serde 的 internally-tagged 表示会把
 * 这里的字段**摊平**到 AgentEvent 那一层。两边都叫 `type` 的话，序列化产物是
 * `{"type":"delta","type":"text",...}` —— 重复 key，反序列化直接报
 * `duplicate field`，前端一个 token 都收不到。
 *
 * 由 `every_event_variant_roundtrips` 断言。
 */
export type StreamDelta =
  | {
      kind: "text";
      message_id: string;
      text: string;
    }
  | {
      kind: "thinking";
      message_id: string;
      text: string;
    }
  | {
      kind: "tool_start";
      name: string;
      tool_use_id: string;
    }
  | {
      kind: "tool_input";
      partial_json: string;
      tool_use_id: string;
    };
/**
 * 一条完整消息。可持久化、可回放、可送回模型。
 */
export type AgentEventMessage = Message & {
  type: "message";
};
export type Message =
  | {
      content: UserContent[];
      id: string;
      meta?: MessageMeta;
      role: "user";
    }
  | {
      content: AssistantContent[];
      id: string;
      meta?: MessageMeta;
      role: "assistant";
      usage?: Usage | null;
    }
  | {
      id: string;
      level: SystemLevel;
      role: "system";
      /**
       * 技术细节（服务方原话、hook 输出）。`ui` 在时它是次要信息；
       * 老 transcript 里只有它，界面就原样显示。
       */
      text: string;
      /**
       * 给界面翻译的那句话（词典键）。新写的 System 消息都要带 ——
       * `text` 不翻译。`default` 是为了老 transcript 能读回来。
       */
      ui?: UiText | null;
    };
export type UserContent =
  | {
      text: string;
      type: "text";
    }
  | {
      content: ToolResultContent;
      is_error: boolean;
      tool_use_id: string;
      type: "tool_result";
    }
  | UserContentAttachment;
export type ToolResultContent =
  | {
      text: string;
      type: "text";
    }
  | {
      path: string;
      preview: string;
      total_bytes: number;
      type: "spilled";
    }
  | {
      type: "cleared";
    }
  | {
      data: string;
      /**
       * `data` 的类型（压缩产物通常是 image/jpeg），不一定等于原图类型。
       */
      media_type: string;
      /**
       * 原图的位置：截图落盘的文件，或被读的图片本身。界面优先按它
       * 显示原图（清晰、可另存）；`None` 表示没落成盘，界面显示
       * `data` 里的压缩图兜底。模型不用这个字段。
       */
      path?: string | null;
      type: "image";
    }
  | {
      /**
       * 压缩图。界面在 `path` 缺失时用它兜底显示。
       */
      data: string;
      /**
       * `data` 的类型（压缩产物通常是 image/jpeg），不一定等于原图类型。
       */
      media_type: string;
      /**
       * 原图位置，语义同 [`Image::path`](ToolResultContent::Image)。
       */
      path?: string | null;
      /**
       * 给模型的转述，自带"当作亲眼所见"的使用指示。
       */
      text: string;
      type: "described_image";
    }
  | {
      data: string;
      media_type: string;
      path?: string | null;
      /**
       * 配套文字。Set-of-Marks 场景是编号清单（编号同
       * [`crate::browser::MarkedView`]），MCP 场景是结果的文本内容块。
       */
      text: string;
      type: "marked_image";
    };
/**
 * 文件引用、图片、系统提醒。展开时机由上下文管理层决定。
 */
export type UserContentAttachment = Attachment & {
  type: "attachment";
};
export type Attachment =
  | {
      content: string;
      kind: "memory";
      path: string;
    }
  | {
      content: string;
      kind: "restored_file";
      path: string;
    }
  | {
      content: string;
      kind: "user_file";
      path: string;
    }
  | {
      kind: "environment";
      text: string;
    }
  | {
      kind: "system_reminder";
      text: string;
    }
  | {
      data: string;
      kind: "image";
      media_type: string;
    }
  | {
      data: string;
      kind: "described_image";
      /**
       * `data` 的类型（客户端压缩产物通常是 image/jpeg）。
       */
      media_type: string;
      /**
       * 给模型的转述，自带"当作亲眼所见"的使用指示。
       */
      text: string;
    };
/**
 * 用户在界面上按的一个"推一把"按钮，变成一条塞给模型的带外提醒。
 *
 * 对应 Cursor 的 SimulatedMsgReason：按钮不产生用户的话，只产生一条
 * system_reminder。两条投递路：
 *
 * - **轮中**（`turn.nudge`）：注入到当前轮的下一个安全点 —— 这一批工具
 *   结果就位、模型还没开口的那一刻。按钮说的是"你手上这件事"，等整轮
 *   跑完再给模型看，功能就等于不存在。「转到后台」走这条。
 * - **开轮**（[`TurnInput::nudge`]）：随一条用户消息一起进历史，附在
 *   正文之后。计划做完、回合已经结束，用户点「构建」时没有轮在跑，
 *   提醒只能跟着新开的那一轮走。
 */
export type Nudge = "start_multitasking" | "build_plan" | "build_in_parallel";
/**
 * 后台任务的生命周期。
 *
 * 没有"排队"态：后台子 agent 一登记就开跑 —— 并发数由模型自己克制
 * （Task 工具的提示词里讲了），不做队列。
 */
export type BackgroundTaskStatus = "running" | "completed" | "failed" | "cancelled";
export type AssistantContent =
  | {
      text: string;
      type: "text";
    }
  | {
      /**
       * 这段思考花了多久（毫秒）：从第一个思考增量到模型转去写正文 /
       * 调工具（或消息收尾）。主循环按注入的时钟量（见 agent_loop），
       * provider 不填。
       *
       * 只给界面显示「思考了 12 秒」，**不**回传给模型。量不出来
       * （非流式、时钟没走、旧会话）就是 None，界面不显示时长。
       */
      duration_ms?: number | null;
      /**
       * 签名与模型绑定。换模型前必须剥离，否则 API 400。
       * 由 INV-9 断言保证。
       */
      signature?: string | null;
      text: string;
      type: "thinking";
    }
  | {
      id: string;
      input: unknown;
      name: string;
      type: "tool_use";
    };
export type SystemLevel = "info" | "warning" | "error";
export type ProgressPayload =
  | {
      kind: "line";
      stream: OutputStream;
      text: string;
    }
  | {
      done: number;
      kind: "fraction";
      label: string;
      total: number;
    }
  | {
      kind: "status";
      text: string;
    }
  | {
      kind: "message";
      text: UiText;
    }
  | {
      event: AgentEvent;
      kind: "nested";
    };
export type OutputStream = "stdout" | "stderr";
export type AskPreview =
  | {
      command: string;
      cwd: string;
      kind: "command";
    }
  | {
      diff: string;
      kind: "file_edit";
      path: string;
    }
  | {
      bytes: number;
      kind: "file_write";
      lines: number;
      path: string;
      preview: string;
      truncated: boolean;
    }
  | {
      kind: "file_delete";
      lines: number;
      path: string;
      preview: string;
      truncated: boolean;
    }
  | {
      kind: "network_fetch";
      url: string;
    }
  | {
      kind: "plain";
      text: UiText;
    }
  | {
      kind: "raw";
      text: string;
    }
  | {
      /**
       * 允许选多项。
       */
      allow_multiple: boolean;
      kind: "choice";
      options: AskChoiceOption[];
      question: string;
    }
  | {
      /**
       * 这些变量所属的组（共同前缀，`PERF_SYSTEM`）。模型没给就没有，表单
       * 不出组说明那一栏。
       */
      group?: EnvGroupAsk | null;
      kind: "env_vars";
      /**
       * 模型给的理由原文（为什么要这些变量），不翻译。
       */
      reason: string;
      vars: EnvVarAsk[];
    };
/**
 * 决策理由。UI 的解释、日志、遥测共用同一份数据。
 *
 * 没有理由的决策无法调试 —— 用户报"为什么它问我这个"时，
 * 你需要能立刻回答。
 */
export type DecisionReason =
  | {
      kind: "rule";
      pattern: string;
      source: RuleSource;
    }
  | {
      kind: "mode";
      mode: PermissionMode;
    }
  | {
      kind: "hook";
      name: string;
    }
  | {
      confidence: number;
      kind: "classifier";
    }
  | {
      kind: "safety_check";
      safety: SafetyKind;
    }
  | {
      kind: "sandbox";
    }
  | {
      kind: "preapproved";
      what: string;
    }
  | {
      kind: "consent";
      what: string;
    }
  | {
      kind: "unverifiable";
      what: string;
    }
  | {
      kind: "user_choice";
      remembered: boolean;
    }
  | {
      kind: "timeout";
    };
export type RuleSource = "policy" | "cli_arg" | "session" | "local" | "project" | "user";
/**
 * 权限档：动手之前问不问。界面上是三档，一档一句话：
 *
 * | 界面名 | 变体 | 承诺 |
 * |---|---|---|
 * | 每次询问 | [`Self::Default`] | 改文件、跑会改东西的命令之前都问 |
 * | 自动 | [`Self::BypassPermissions`] | 常规的直接做，只有危险操作才问 |
 * | 全部放行 | [`Self::Unattended`] | 什么都不问 |
 *
 * 早先是五档（每次询问 / 编辑放行 / 自动判危 / 全部放行 / 无人值守），名字和
 * 行为对不上：「全部放行」不是全部（危险操作照问），真正什么都不问的叫
 * 「无人值守」；「自动判危」改文件每次都问、还得先配一个小模型，比「编辑
 * 放行」还严。收成三档时**行为没有挪**，挪的是名字：原来叫「全部放行」的
 * 那一档现在叫「自动」，原来叫「无人值守」的现在叫「全部放行」。
 *
 * `[约束]` 变体名和线上的写法（`bypassPermissions`、`unattended`）是**机制**
 * 的名字，没有跟着界面改。改了的话同一个字符串在新旧数据里是两个意思：
 * 旧索引里的 `bypassPermissions`（危险操作照问）会被读成"什么都不问"——
 * 升级一次就把保护悄悄撤了。所以代码里说 bypass 指的一直是"替用户回答
 * 例行询问、安全检查不让"这层机制，它现在的界面名是「自动」。
 */
export type PermissionMode = "default" | "plan" | "bypassPermissions" | "unattended" | "dontAsk";
export type SafetyKind =
  | "git_internals"
  | "ssh_config"
  | "shell_rc"
  | "agent_config"
  | "toolchain_config"
  | "credentials"
  | "command_injection"
  | "unparseable_command"
  | "out_of_scope"
  | "sandbox_escape";
/**
 * 结构化的"永久同意"。
 */
export type PermissionUpdate =
  | {
      decision: RuleDecision;
      pattern?: string | null;
      scope: UpdateScope;
      tool: string;
      type: "add_rule";
    }
  | {
      mode: PermissionMode;
      scope: UpdateScope;
      type: "set_mode";
    }
  | {
      on: boolean;
      scope: UpdateScope;
      type: "set_planning";
    }
  | {
      path: string;
      scope: UpdateScope;
      type: "add_working_directory";
    };
export type RuleDecision = "allow" | "ask" | "deny";
export type UpdateScope = "session" | "local" | "project" | "user";
export type CompactStrategy = "spill" | "aggregate_budget" | "micro_compact" | "full_summary";
/**
 * 一批调用里的一个位置。顺序和模型发出的调用顺序一致。
 */
export type SuspendSlot =
  | {
      kind: "done";
      result: UserContent;
    }
  | {
      ask: SuspendedAsk;
      kind: "asked";
      name: string;
      tool_use_id: string;
    }
  | {
      input: unknown;
      kind: "deferred";
      name: string;
      tool_use_id: string;
    };
/**
 * 终止原因。
 *
 * 在 TS 版本里这是 AsyncGenerator 的 return 值，控制流与数据流分离。
 * Rust 的 `async_stream::stream!` 要求块返回 `()`，所以降级成事件变体。
 * 好处是终止原因现在可序列化、可持久化、可被回放测试断言。
 * 详见 ARCHITECTURE.md §4.2
 */
export type TerminalReason =
  | {
      reason: "completed";
    }
  | {
      limit: number;
      reason: "max_turns";
    }
  | {
      by: AbortSource;
      reason: "aborted";
    }
  | {
      cancelled: number;
      reason: "aborted_tools";
    }
  | {
      message: string;
      reason: "stop_hook_prevented";
    }
  | {
      asks: number;
      reason: "awaiting_user";
    }
  | {
      error: AgentError;
      reason: "error";
    };
export type AbortSource = "user" | "user_interjection" | "sibling_failure" | "permission_denied" | "shutdown";
/**
 * 一轮为什么以错误收场。前端把它画在对话里。
 *
 * 带文案的变体装的是 [`UiError`]：词典键给界面翻译，`detail` 是服务方
 * 的原话 / HTTP 正文 / 内核的技术细节，前端放在次要位置。这里没有任何
 * 一种语言的文案（见 [`crate::text`]）。
 */
export type AgentError =
  | {
      kind: "context_exhausted";
      limit: number;
      used: number;
    }
  | {
      attempts: number;
      kind: "compact_circuit_open";
    }
  | {
      error: UiError;
      kind: "provider";
      retryable: boolean;
    }
  | {
      error: UiError;
      kind: "internal";
    };
/**
 * 宿主对权限请求的应答。
 */
export type PermissionResponse =
  | {
      /**
       * 用户选中的选项 id（只有 [`AskPreview::Choice`] 会用到）。
       *
       * 空 = 这不是一次提问，或者用户没选任何一项。
       */
      choice?: string[];
      decision: "allow";
      remember?: PermissionUpdate[];
    }
  | {
      decision: "deny";
      /**
       * 用户可以说明理由，会作为 tool_result 喂回模型。
       */
      message?: string | null;
    };
/**
 * Provider 流里的一个事件。
 *
 * 可序列化是为了黄金回放：用例把模型响应存成 JSON，测试时原样喂回主循环。
 */
export type ProviderEvent =
  | ProviderEventDelta
  | ProviderEventMessage
  | ProviderEventUsage
  | {
      attempt: number;
      event: "retrying";
      max: number;
    }
  | ProviderEventError;
export type ProviderEventDelta = StreamDelta & {
  event: "delta";
};
/**
 * 一条完整的助手消息。
 */
export type ProviderEventMessage = Message & {
  event: "message";
};
/**
 * 用量更新。累计值，用 [`Usage::merge`] 合并。
 */
export type ProviderEventUsage = Usage & {
  event: "usage";
};
/**
 * 出错。**流在此结束**，不会再有后续事件。
 */
export type ProviderEventError = ProviderError & {
  event: "error";
};
/**
 * 一次模型调用为什么失败。
 *
 * 变体是**主循环分支的依据**（可恢复 / 不可恢复、要不要压缩），带文案的
 * 变体里装的 [`UiError`] 才是给人看的：键由构造方按它当时知道的原因选
 * （限流、过载、余额不足、模型不存在……都在同一个变体下），`detail` 放
 * 服务方回的原文。`Display` 是日志和模型用的英文表示，不进界面。
 */
export type ProviderError =
  | {
      kind: "context_overflow";
      limit: number;
      used: number;
    }
  | {
      kind: "output_limit";
    }
  | {
      bytes: number;
      kind: "media_too_large";
    }
  | {
      error: UiError;
      kind: "retries_exhausted";
    }
  | {
      error: UiError;
      kind: "auth";
    }
  | {
      error: UiError;
      kind: "transport";
    }
  | {
      error: UiError;
      kind: "refused";
    };
/**
 * 内核 → 宿主，单向推送。
 */
export type RpcNotification =
  | {
      data: {
        event: AgentEvent;
        session_id: string;
      };
      event: "event.agent";
    }
  | {
      data: {
        fatal: boolean;
        message: string;
      };
      event: "event.kernel_error";
    };
/**
 * 宿主 → 内核。有返回值。
 */
export type RpcRequest =
  | {
      method: "session.create";
      params: {
        cwd: string;
        model: string;
      };
    }
  | {
      method: "session.resume";
      params: {
        cwd: string;
        session_id: string;
      };
    }
  | {
      method: "session.list";
    }
  | {
      method: "session.delete";
      params: {
        session_id: string;
      };
    }
  | {
      method: "turn.submit";
      params: {
        /**
         * 本轮的完整配置:模型端点、联网/视觉、limits、mode、会话设置。
         * Box 是因为它比其它变体大得多,不装箱会把整个 enum 撑大。
         */
        config: TurnConfig;
        /**
         * 用户原始输入(text/images/refs)。图片转述、`@` 展开、hook 都在内核做。
         */
        input: TurnInput;
        session_id: string;
      };
    }
  | {
      method: "turn.regenerate";
      params: {
        config: TurnConfig;
        /**
         * 要点重新生成的助手消息 id（不是界面条目 id）。
         */
        message_id: string;
        session_id: string;
      };
    }
  | {
      method: "turn.resend";
      params: {
        config: TurnConfig;
        /**
         * 新的图片清单。`None` = 图片原位保留（老宿主 / 只改字）；
         * `Some` = 整表替换，空数组就是把图全删掉。`@` 引用不动。
         */
        images?: ImageInput[] | null;
        /**
         * 要改的用户消息 id。必须是活历史里的用户提问。
         */
        message_id: string;
        session_id: string;
        /**
         * 新文本。
         */
        text: string;
      };
    }
  | {
      method: "turn.interrupt";
      params: {
        /**
         * 用户插话时为 true —— UI 不显示"已中断"文案。
         */
        interjection: boolean;
        session_id: string;
      };
    }
  | {
      method: "turn.nudge";
      params: {
        nudge: Nudge;
        session_id: string;
      };
    }
  | {
      method: "queue.list";
      params: {
        session_id: string;
      };
    }
  | {
      method: "queue.remove";
      params: {
        entry_id: string;
        session_id: string;
      };
    }
  | {
      method: "queue.take";
      params: {
        entry_id: string;
        session_id: string;
      };
    }
  | {
      method: "task.cancel";
      params: {
        agent_id: string;
        session_id: string;
      };
    }
  | {
      method: "task.history";
      params: {
        agent_id: string;
        session_id: string;
      };
    }
  | {
      method: "history.edit";
      params: {
        /**
         * 用户提问的新图片清单。`None` = 图片不动；`Some` = 整表替换。
         * 助手消息忽略这个字段。
         */
        images?: ImageInput[] | null;
        /**
         * 内核消息 id（不是界面条目 id）。
         */
        message_id: string;
        session_id: string;
        text: string;
      };
    }
  | {
      method: "history.delete";
      params: {
        message_id: string;
        session_id: string;
      };
    }
  | {
      method: "history.restore_preview";
      params: {
        message_id: string;
        session_id: string;
      };
    }
  | {
      method: "history.restore";
      params: {
        message_id: string;
        session_id: string;
      };
    }
  | {
      method: "history.redo";
      params: {
        session_id: string;
      };
    }
  | {
      method: "session.fork";
      params: {
        /**
         * 内核消息 id（不是界面条目 id）。分叉点是它所在那一轮的结尾。
         */
        message_id: string;
        session_id: string;
        /**
         * 宿主分配好的新会话 id。
         */
        target: string;
        /**
         * 宿主建好的 worktree。新会话的根换到它里面，文件落到分叉点。
         */
        worktree?: ForkWorktree | null;
      };
    }
  | {
      method: "session.fork_preview";
      params: {
        message_id: string;
        session_id: string;
      };
    }
  | {
      method: "session.compact";
      params: {
        model: ModelEndpoint;
        session_id: string;
      };
    }
  | {
      method: "session.changes";
      params: {
        session_id: string;
      };
    }
  | {
      method: "session.turn_changes";
      params: {
        message_id?: string | null;
        session_id: string;
      };
    }
  | {
      method: "session.undo_turn";
      params: {
        message_id: string;
        redo?: boolean;
        session_id: string;
      };
    }
  | {
      method: "session.git_changes";
      params: {
        /**
         * 对比基线。空 = 当前分支 / HEAD。只换对比对象,不 checkout。
         */
        base?: string | null;
        session_id: string;
      };
    }
  | {
      method: "session.context_breakdown";
      params: {
        config: TurnConfig;
        session_id: string;
      };
    }
  | {
      method: "session.set_title";
      params: {
        session_id: string;
        title?: string | null;
      };
    }
  | {
      method: "session.suggest_title";
      params: {
        model: ModelEndpoint;
        /**
         * 会话的第一句话，原文。
         */
        text: string;
      };
    }
  | {
      method: "app.suggest_version_name";
      params: {
        /**
         * 这一版的改动摘要：文件清单和补丁的开头。
         */
        changes: string;
        model: ModelEndpoint;
        /**
         * 那一轮用户说的话。在 Riot 之外改的、早先没记下来的没有。
         */
        said?: string | null;
      };
    }
  | {
      method: "probe.connection";
      params: {
        model: ModelEndpoint;
      };
    }
  | {
      method: "probe.vision";
      params: {
        model: ModelEndpoint;
      };
    }
  | {
      method: "probe.list_models";
      params: {
        provider: ModelEndpoint;
      };
    }
  | {
      method: "probe.search";
      params: {
        base_url: string;
      };
    }
  | {
      method: "app.complete";
      params: {
        /**
         * 输出上限。`None` = 不设，用服务方的默认值（和主对话一样）。
         */
        max_output_tokens?: number | null;
        messages: PlainMessage[];
        model: ModelEndpoint;
        system?: string;
      };
    }
  | {
      method: "session.set_auto_title";
      params: {
        session_id: string;
        title?: string | null;
      };
    }
  | {
      method: "scope.list";
      params: {
        session_id: string;
      };
    }
  | {
      method: "scope.revoke";
      params: {
        host: string;
        session_id: string;
      };
    }
  | {
      method: "secrets.list";
      params: {
        session_id: string;
      };
    }
  | {
      method: "secrets.reveal";
      params: {
        name: string;
        session_id: string;
      };
    }
  | {
      method: "secrets.remove";
      params: {
        name: string;
        session_id: string;
      };
    }
  | {
      method: "secrets.scope";
      params: {
        name: string;
        scope: string[];
        session_id: string;
      };
    }
  | {
      method: "mcp.reconcile";
      params: {
        servers: McpServerSpec[];
      };
    }
  | {
      method: "mcp.status";
    }
  | {
      method: "mcp.restart";
      params: {
        id: string;
      };
    }
  | {
      method: "digest.configure";
      params: {
        enabled: boolean;
      };
    }
  | {
      method: "env.set";
      params: {
        /**
         * 组说明的全量。老宿主不发 = 没有说明。
         */
        groups?: UserEnvGroup[];
        vars: UserEnvVar[];
      };
    }
  | {
      method: "permission.respond";
      params: {
        /**
         * 这轮的配置。回答的是停在等用户决定的卡片、而且答案收齐了，内核
         * 就用它开续跑轮（见 `crate::suspend`）；没给就沿用上一轮的。
         */
        config?: TurnConfig | null;
        request_id: string;
        response: PermissionResponse;
      };
    }
  | {
      method: "config.set_mode";
      params: {
        mode: PermissionMode;
        session_id: string;
      };
    }
  | {
      method: "config.set_planning";
      params: {
        planning: boolean;
        session_id: string;
      };
    }
  | {
      method: "tools.list";
      params: {
        session_id: string;
      };
    }
  | {
      method: "kernel.ping";
    }
  | {
      method: "kernel.shutdown";
    };
/**
 * OpenAI 协议下的接口形态。路径只负责拼 URL，形态决定报文。
 *
 * `[约束]` 不要用路径后缀猜。官方是 `/v1/responses`，中转和 Azure 可以
 * 是任何尾巴；猜错的表现是语焉不详的 400。
 */
export type OpenaiApi = "chat_completions" | "responses";
/**
 * 说话用的协议。决定请求格式与认证头。
 *
 * 和宿主 `config` 里的 `Protocol` 同构 —— 那个是配置侧(会序列化进
 * `config.json`),这个是传输侧(宿主↔内核 RPC)。分开是因为配置类型
 * 属于宿主、不该进 protocol 这个叶子 crate。
 */
export type ApiProtocol = "openai" | "anthropic";
/**
 * 命令的 OS 级隔离强度。和宿主 `config::SandboxMode` 同构。
 */
export type SandboxKind = "workspace_write" | "workspace_write_no_net" | "off";
/**
 * 会话级的思考策略。宿主存这个，主循环每次请求时解析成 [`ThinkingConfig`]。
 *
 * 默认 High：界面上只给 Low / Medium / High / Max / Off 五档，不再有
 * "不发参数"和"自适应"。旧配置里存的 `default` / `adaptive` 读进来按 High
 * 处理（见 [`ThinkingPolicy`] 的 `Deserialize`），存回去时就是新写法。
 */
export type ThinkingPolicy =
  | {
      mode: "disabled";
    }
  | {
      level: ThinkingEffort;
      mode: "fixed";
    };
/**
 * 思考力度档。取值刻意与 OpenAI 的 `reasoning_effort` 对齐 ——
 * low/medium/high 是各家（OpenAI / DeepSeek / GLM）都接受的交集，
 * DeepSeek 和 GLM 会把 medium 兼容映射到 high。
 *
 * `Max` 在交集之外：各家最高档的写法不同（DeepSeek `max`、OpenAI
 * `xhigh`、Anthropic `max`），由各协议自己翻译；不认的端点会 400。
 */
export type ThinkingEffort = "low" | "medium" | "high" | "max";
/**
 * 重复规则。
 *
 * `Once` 不带时刻 —— 一次性任务的时刻就是 [`ScheduledTask::next_run_ms`]，
 * 再存一份就有"哪个说了算"的问题。
 */
export type Repeat =
  | {
      kind: "once";
    }
  | {
      kind: "every";
      minutes: number;
    }
  | {
      kind: "daily";
      time: string;
    }
  | {
      kind: "weekdays";
      time: string;
    }
  | {
      kind: "weekly";
      time: string;
      weekday: number;
    };
export type PlainRole = "user" | "assistant";
/**
 * MCP 服务器怎么连。
 *
 * 两种传输的信任模型不同：stdio 是本机起一个子进程；HTTP 是连到一个
 * 远端。前者受进程组 / Job Object 管，后者受网络中断影响。分开成变体
 * 而不是在一个平铺结构里靠"url 非空"猜 —— 猜错的表现是服务器起不来
 * 而报错完全指不到原因。
 */
export type McpTransport =
  | {
      args: string[];
      command: string;
      /**
       * 子进程的工作目录。`None` = 继承宿主。插件带的服务器把它设成
       * 插件根（Agent Plugins 规范 §11.7）：包内相对路径才有意义。
       */
      cwd?: string | null;
      env: [unknown, unknown][];
      kind: "stdio";
    }
  | {
      headers: [unknown, unknown][];
      kind: "http";
      /**
       * 走 2024-11-05 版的 HTTP+SSE（GET 打开事件流、POST 到 endpoint
       * 事件给的地址），而不是 Streamable HTTP。
       */
      legacy_sse?: boolean;
      url: string;
    };
/**
 * 内核 → 宿主，对 [`RpcRequest`] 的应答。
 */
export type RpcResponse =
  | {
      data: {
        session_id: string;
      };
      result: "session_created";
    }
  | {
      data: {
        /**
         * 压缩边界之前的消息。模型看不见,界面画在分割线上面。
         */
        archived: Message[];
        /**
         * 有没有轮子在跑。决定界面显示停止键还是发送键。
         */
        busy: boolean;
        /**
         * 有文件切片的用户提问 id。界面只在这些气泡上画「回退到这里」。
         */
        checkpoint_ids?: string[];
        compacting: boolean;
        /**
         * 正在流式生成的正文。流式增量不进历史 —— 不带这段的话，
         * 切回来的界面只能从 0 重新攒，正文缺头直到消息完成。
         */
        live_text?: string;
        /**
         * 正在流式生成的思考。症状同 `live_text`：思考块的字数清零重数。
         */
        live_thinking?: string;
        messages: Message[];
        /**
         * 还在等用户回答的权限询问。事件只发一次，弹窗跨"切走再切回"
         * 活下来靠这份快照。`default` 兼容旧 transcript 回放。
         */
        pending_asks?: PendingAsk[];
        /**
         * 最近一次 Restore 还能 Redo。
         */
        redo_available?: boolean;
        /**
         * 这个会话的后台子 agent（跑着的和刚结束的）。事件只在变化时推，
         * 切走再切回的面板靠这份快照重建。
         */
        tasks?: BackgroundTaskView[];
      };
      result: "session_resumed";
    }
  | {
      data: RestorePreview;
      result: "restore_preview";
    }
  | {
      data: RestoreResult;
      result: "history_restored";
    }
  | {
      data: RestoreResult;
      result: "history_redone";
    }
  | {
      data: {
        /**
         * worktree 分叉时文件落到分叉点的结果。共用工作区时没有。
         */
        files?: ForkFiles | null;
        message_id: string;
      };
      result: "session_forked";
    }
  | {
      data: ForkPreview;
      result: "fork_previewed";
    }
  | {
      data: {
        sessions: SessionSummary[];
      };
      result: "session_list";
    }
  | {
      data: {
        turn_id: string;
      };
      result: "turn_started";
    }
  | {
      data: {
        queued_id?: string | null;
      };
      result: "turn_submitted";
    }
  | {
      data: {
        entries: QueuedSummary[];
      };
      result: "queue_list";
    }
  | {
      data: {
        input?: TurnInput | null;
      };
      result: "queue_taken";
    }
  | {
      data: {
        removed: boolean;
      };
      result: "removed";
    }
  | {
      data: {
        queued: boolean;
      };
      result: "nudged";
    }
  | {
      data: {
        cancelled: boolean;
      };
      result: "interrupted";
    }
  | {
      data: {
        /**
         * 它派出去的子 agent（含更深层）。它的会话里那些 Task 卡片靠这份
         * 认领自己的子 agent，画法和主对话一致。
         */
        descendants?: BackgroundTaskView[];
        messages: Message[];
        task?: BackgroundTaskView | null;
      };
      result: "task_history";
    }
  | {
      data: {
        changes: FileChange[];
      };
      result: "changes";
    }
  | {
      data: {
        turns: TurnChanges[];
      };
      result: "turn_changes";
    }
  | {
      data: {
        git: GitChanges;
      };
      result: "git_changes";
    }
  | {
      data: ContextBreakdown;
      result: "context_breakdown";
    }
  | {
      data: {
        name?: string | null;
      };
      result: "name_suggested";
    }
  | {
      data: {
        outcome: ProbeOutcome;
      };
      result: "probed";
    }
  | {
      data: {
        input_tokens?: number;
        output_tokens?: number;
        text: string;
      };
      result: "completion";
    }
  | {
      data: {
        hosts: string[];
      };
      result: "scope_hosts";
    }
  | {
      data: {
        servers: McpServerStatus[];
      };
      result: "mcp_statuses";
    }
  | {
      data: {
        items: SessionSecretInfo[];
      };
      result: "secrets";
    }
  | {
      data: {
        value: String;
      };
      result: "secret_value";
    }
  | {
      data: {
        tools: ToolInfo[];
      };
      result: "tools_list";
    }
  | {
      data: {
        version: string;
      };
      result: "pong";
    }
  | {
      data: {
        resumed: boolean;
      };
      result: "permission_responded";
    }
  | {
      result: "ok";
    }
  | {
      data: {
        error: RpcError;
      };
      result: "error";
    };
export type LineKind = "context" | "add" | "del";
export type ChangeStatus = ("created" | "modified" | "deleted") | "renamed";
/**
 * 一轮的改动能不能单独撤销(`session.undo_turn`)。
 */
export type TurnUndo = "ready" | "unavailable" | "undone";
/**
 * 设置页一次探测（`probe.*`）的结论。
 *
 * 失败不走 [`RpcResponse::Error`]：失败原因是一句技术细节（英文，来自服务方
 * 或网络层），"连接正常 / 测试失败"那句由宿主按各自的词典键说。
 */
export type ProbeOutcome =
  | {
      detail: string;
      status: "ok";
    }
  | {
      ids: string[];
      status: "models";
    }
  | {
      detail: string;
      status: "failed";
    };
export type String = string;
export type RpcErrorCode = ("session_not_found" | "invalid_params" | "internal") | "turn_in_progress";
/**
 * 运行目标（编辑面板的"运行于"）。
 */
export type RunTargetSpec =
  | {
      kind: "new_session";
      root: string;
    }
  | {
      id: string;
      kind: "session";
    };
/**
 * 创建任务时对时间的说法。解析与计算在宿主。
 *
 * `After` 存在的理由：模型对"现在几点"没有可靠感知，"90 分钟后"这种
 * 相对说法它不会算错；绝对时间给错了，宿主会报错并附上当前时刻让它自纠。
 */
export type WhenSpec =
  | {
      at: string;
      kind: "once";
    }
  | {
      kind: "after";
      minutes: number;
    }
  | {
      kind: "every";
      minutes: number;
    }
  | {
      kind: "daily";
      time: string;
    }
  | {
      kind: "weekdays";
      time: string;
    }
  | {
      kind: "weekly";
      time: string;
      weekday: number;
    };
export type ScheduleRunPhase = ("started" | "done") | "waiting";

/**
 * 把所有顶层类型收进一个 root，让生成的 schema 共享同一份 `$defs`。
 * 这样下游的 TS 生成器能产出一个类型互相引用的完整文件。
 */
export interface ProtocolRoot {
  agent_event: AgentEvent;
  message: Message;
  missed_run: MissedRun;
  permission_ask: PermissionAsk;
  permission_response: PermissionResponse;
  provider_event: ProviderEvent;
  rpc_notification: RpcNotification;
  rpc_request: RpcRequest;
  rpc_response: RpcResponse;
  schedule_draft: ScheduleDraft;
  schedule_patch: SchedulePatch;
  schedule_run: ScheduleRun;
  scheduled_task: ScheduledTask;
}
export interface MessageMeta {
  /**
   * 该消息由哪个 agent 产生。None = 主 agent。
   */
  agent_id?: string | null;
  /**
   * 这条消息产生的时刻（Unix 毫秒）。只给界面显示用。
   *
   * `None` = 这条消息早于本字段（老 transcript），界面那里不显示时间
   * —— 编一个出来的话，几个月前的对话会全部标成"刚刚"。
   *
   * 由内核在消息进历史/落盘的同一处打上（见 [`Message::stamp`]）。
   * 不在 provider 解码层打：那里拿不到注入的 `Clock`，要打就得让每个
   * provider 都持有一份时钟，顺带把黄金回放的确定性也搭进去。
   */
  created_at_ms?: number | null;
  /**
   * 这条回答是被用户按停止**截断**的，不是模型自己说完的。
   *
   * 只给界面标注用。模型那边不需要额外说明 —— 它看到的就是一句
   * 半截话后面紧跟着用户的下一条消息，而 meta 从来不进 wire 格式。
   */
  interrupted?: boolean;
  /**
   * API 错误产生的消息。**这类消息上绝不能跑 stop hooks**，
   * 否则会形成 error → hook 注入 → 重试 → error 的死循环。
   * 由 INV-6 断言保证。
   */
  is_api_error?: boolean;
  /**
   * 产生这条消息的模型。thinking signature 与模型绑定，
   * 降级换模型时要靠这个字段找出需要剥离签名的消息。
   * 由 INV-9 断言保证。
   *
   * `[约束]` 记的是 provider **发请求时用的** model 名（降级后是降级到的
   * 那个），不是服务端回显的。回显会把别名解析成带日期的快照
   * （`gpt-5` → `gpt-5-2025-08-07`），和会话配的名字按字符串比就永远不等，
   * 自己的签名会被当成外模型的剥掉。
   */
  model_origin?: string | null;
  /**
   * 这条 user 消息是界面上哪个按钮发的（「构建」/「并行构建」）。
   *
   * 对照 Cursor 的 `isPlanExecution` / `simulatedMsgReason`：按钮发的
   * 消息在对话流里不画成用户气泡，画成一张「构建 · 计划标题」的卡。
   * 正文（一句短话）和给模型的指示（`SystemReminder` 附件）都照常在
   * 消息里 —— 这份标记只给界面，模型那边不需要。只有开轮那条路
   * （`TurnInput::nudge`）打上；轮中注入的提醒是合成消息，本来就不显示。
   */
  nudge?: Nudge | null;
  /**
   * 是否为系统合成（而非模型产出或用户输入）。
   */
  synthetic?: boolean;
  /**
   * 这条 user 消息是**后台子 agent 的完成通知**，不是用户说的话。
   *
   * 正文（子 agent 的汇报）在 `SystemReminder` 附件里给模型读；这份
   * 标记给界面画卡片、给轮边界判定（[`Message::is_user_prompt`]）。
   * 只有内核合成通知时打上。
   */
  task_notice?: TaskNotice | null;
}
/**
 * 打在完成通知消息上的标记（`MessageMeta::task_notice`）。
 *
 * 通知本体是一条 user 消息，正文放在 `SystemReminder` 附件里给模型读；
 * 这份标记给界面 —— 靠它把那条消息画成"后台任务完成"卡片而不是
 * 用户气泡。meta 不进 wire 格式，模型只看得到附件里的文字。
 */
export interface TaskNotice {
  agent_id: string;
  /**
   * 登记项的类型（[`BackgroundTaskView::kind`]）。`shell` = 后台命令，
   * 没有会话可点开。老数据没有这个字段，按子 agent 处理。
   */
  kind?: string;
  status: BackgroundTaskStatus;
  title: string;
}
/**
 * Token 用量。
 *
 * 注意：流式 API 报的是**累计值不是增量**。`message_delta` 里的
 * input/cache 字段可能回 0，直接覆盖会抹掉 `message_start` 的真值。
 * 累加时用 [`Usage::merge`]，它对这些字段做了 `> 0` 守卫。
 */
export interface Usage {
  cache_creation_tokens: number;
  cache_read_tokens: number;
  input_tokens: number;
  output_tokens: number;
}
/**
 * 一句给人看的话：词典键 + 占位参数。前端 `t(key, args)` 得到译文。
 */
export interface UiText {
  /**
   * 填进译文 `{name}` 占位符的值。全部是字符串 —— 数字由调用方格式化好。
   */
  args?: {
    [k: string]: string;
  };
  /**
   * 词典键，如 `host.session.missing`。
   */
  key: string;
}
/**
 * 发给 UI 的权限请求详情。
 */
export interface PermissionAsk {
  /**
   * 这次询问来自哪个后台子 agent（任务标题）。`None` = 主对话自己的。
   *
   * 后台任务的弹窗出现时父轮次多半已经结束，用户正在聊别的 —— 一句光秃秃
   * 的 "运行 rm -rf build" 他不知道是谁要干。前端拿它画归属前缀；不塞进
   * `summary`，因为那是词典键，拼不了字符串。
   */
  agent_label?: string | null;
  /**
   * 结构化预览：diff、命令、URL。UI 据此渲染。
   */
  preview: AskPreview;
  reason: DecisionReason;
  suggestions: PermissionUpdate[];
  /**
   * 弹窗标题：给用户看的一句话，如 "是否允许运行 `npm test`？"。
   * 词典键 —— 翻译在前端做。
   */
  summary: UiText;
  tool_name: string;
  tool_use_id: string;
}
/**
 * 结构化提问的一个候选项。
 */
export interface AskChoiceOption {
  /**
   * 回传给模型的稳定标识。用它而不是 label —— label 是给人读的文案，
   * 改一个字就会让模型收到不一样的答案。
   */
  id: string;
  /**
   * 给用户看的文案。
   */
  label: string;
}
/**
 * 表单上的组说明一栏：用户可以改，提交时由表单直接存（宿主的 `env_group_set`）。
 */
export interface EnvGroupAsk {
  /**
   * 设置里已经有说明了。
   */
  described?: boolean;
  /**
   * 预填的说明：设置里已有的优先，没有就用模型写的。空 = 模型也说不准，
   * 请用户写一句。
   */
  description?: string;
  /**
   * 组的前缀，`PERF_SYSTEM`。
   */
  prefix: string;
}
/**
 * 表单里的一个变量。
 */
export interface EnvVarAsk {
  /**
   * 模型写的说明：这是什么、去哪里拿。原文，不翻译。
   */
  description?: string;
  /**
   * 获取这个值的页面（控制台的 API key 页）。
   */
  link?: string | null;
  /**
   * 变量名，`MOSS_API_KEY` 这种。
   */
  name: string;
  /**
   * 可以不填（端口有默认值、私钥没设密码短语这类）。表单上标「可选」，
   * 留空也能提交。
   */
  optional?: boolean;
  /**
   * 设置里已经有了。表单上显示「已配置」，留空就沿用。
   */
  set?: boolean;
}
/**
 * 一个子 agent 在界面上的样子（同步的、后台的都有一份）。
 *
 * 随 [`crate::event::AgentEvent::BackgroundTask`] 每次变化推一份全量；
 * 切回会话时随 `session.resume` 快照整批回来。不进 transcript ——
 * 它描述的是一个活状态，落盘重放会长出永远"运行中"的幽灵；"跑过、
 * 结果是什么"由通知消息（[`TaskNotice`]）和 Task 的 tool_result 记在
 * 历史里。跨越重启靠内核另存的登记表快照（`subagents/<会话>/tasks.json`），
 * 装回来时"运行中"的一律改成已取消。
 *
 * 名字里的 Background 是历史包袱：最初只给后台任务用，后来同步子 agent
 * 也要在 Task 卡片上直播"标题 · 模型 · 正在做什么"，于是全都登记，
 * 靠 `background` 区分该不该进后台任务面板。
 */
export interface BackgroundTaskView {
  /**
   * 最近一行活动（正在调哪个工具、刚说的第一句话、已收场）。面板上滚动
   * 显示。是词典键：工具名和模型原话作为参数带进去，"启动 / 完成 / 失败"
   * 这类状态词由前端翻译。
   */
  activity: UiText;
  /**
   * 后台跑的（进面板、完成时发通知）还是同步跑的（只在 Task 卡片上）。
   */
  background?: boolean;
  finished_at_ms?: number | null;
  id: string;
  /**
   * `explore` / `general-purpose` / `fork`；后台命令是 `shell`。
   */
  kind: string;
  /**
   * 它实际用的模型名（便宜档生效时和主模型不同）。
   */
  model?: string;
  /**
   * 派它的那个子 agent。None = 主 agent 直接派的。界面据此把子子 agent
   * 缩进挂在父 agent 那行下面（嵌套，照 Cursor）。
   */
  parent?: string | null;
  started_at_ms: number;
  status: BackgroundTaskStatus;
  /**
   * 模型给的任务名（Task 工具的 `description`）。续接时可以换。
   */
  title: string;
  /**
   * 它自己的待办清单进度，取自它最近一次 TodoWrite。没用清单是 None。
   *
   * 「转到后台」之后清单跟着活走：前台那份不再更新、面板上也不再显示，
   * 进度改在后台任务那一行看。
   */
  todo?: TodoProgress | null;
  tokens: number;
  /**
   * 把它开出来的那次 Task 调用。卡片靠它认领自己的子 agent。
   */
  tool_use_id?: string;
  tool_uses: number;
}
/**
 * 子 agent 待办清单的进度：几项做完了、一共几项、正在做哪项。
 */
export interface TodoProgress {
  /**
   * 正在做的那项（in_progress 的 activeForm，没有就用 content）。
   */
  current?: string | null;
  done: number;
  total: number;
}
/**
 * 一次挂起的全部内容。
 */
export interface Suspension {
  /**
   * 已完成的调用产生的旁路消息（hook 反馈、图片 metadata），续跑时
   * 跟在 tool_result 后面一起发。
   */
  side_messages?: Message[];
  slots: SuspendSlot[];
}
/**
 * 一条挂起中的询问：卡片详情，加上续跑时要执行的最终输入。
 */
export interface SuspendedAsk {
  detail: PermissionAsk;
  /**
   * hook 改写之后的输入。续跑按它执行 —— 退回原输入等于按 A 授权、
   * 去执行 B。
   */
  input: {
    [k: string]: unknown;
  };
  request_id: string;
}
/**
 * 给人看的错误：一句 [`UiText`]，外加一段可选的技术细节。
 *
 * `detail` 是原始原因 —— 操作系统的错误文本、HTTP 状态、内核的原话。
 * 它不翻译（多半是英文，或者本来就是机器话），前端放在次要位置。
 * 给模型看的那一面也用它：模型读 `detail`，不读词典键。
 */
export interface UiError {
  /**
   * 填进译文 `{name}` 占位符的值。全部是字符串 —— 数字由调用方格式化好。
   */
  args?: {
    [k: string]: string;
  };
  detail?: string | null;
  /**
   * 词典键，如 `host.session.missing`。
   */
  key: string;
}
/**
 * 启动时发现的错过运行（上次 App 没开着，到点没跑成）。
 */
export interface MissedRun {
  /**
   * 错过了几次（关机三天的每日任务就是 3）。
   */
  count: number;
  lastLocal: string;
  /**
   * 最近一次错过的时刻。
   */
  lastMs: number;
  name: string;
  taskId: string;
}
/**
 * 提交一轮所需的完整配置(`turn.submit` 的 RPC 载荷,除用户输入之外的一切)。
 *
 * 宿主从 `AppConfig` + 会话设置解析出它,内核据此现装 provider、联网、视觉、
 * 子 agent、权限。**不含** MCP / Skill 工具:那些是 trait object,不能跨进程,
 * 由内核自己从 MCP hub 和技能目录装配(见 M-B4b)。
 */
export interface TurnConfig {
  /**
   * 只读侦察子 agent 的便宜档;也用于「自动」档的判危分类器。
   * None = 跟主模型。
   */
  cheap_model?: ModelEndpoint | null;
  limits: TurnLimits;
  /**
   * 会话的权限档（动手之前问不问）。
   */
  mode: PermissionMode;
  /**
   * 主模型端点。
   */
  model: ModelEndpoint;
  /**
   * 多任务模式（Cursor Multitask 同款）：主 agent 只协调，实质工作全部
   * 交给后台子 agent，委派完结束回合、由完成通知叫醒。宿主是权威，
   * 每轮现传；内核据此在消息侧注入协调者准则。
   */
  multitask?: boolean;
  /**
   * 一轮做完时的收尾卡片（NextStep 工具）开不开。设置里的开关，默认开。
   * 关掉时内核装配工具时把它摘掉 —— 不发给模型，也不占描述的 token。
   */
  next_step?: boolean;
  /**
   * 会话在不在规划模式。和权限档是两个维度。
   */
  planning?: boolean;
  /**
   * 本轮生效的插件（已安装且启用的），按 id 排序。
   *
   * 宿主是插件注册表的权威（装了什么、开没开都记在它的配置里），内核
   * 只拿到"去哪些目录读"。目录里的 manifest、技能、命令、hooks 由内核
   * 每轮现读 —— 和 SKILL.md、hooks.json 同一条"改完下一轮生效"的规矩。
   * 插件的 MCP 服务器不在这里：连接是应用级的，走 `mcp.reconcile`。
   */
  plugins?: PluginRef[];
  /**
   * 会话级 Python 虚拟环境根目录。
   */
  python_venv?: string | null;
  /**
   * 会话内累积的权限规则("总是允许"等)。
   */
  rules?: PermissionRule[];
  /**
   * 会话级追加系统提示词。
   */
  system_prompt_extra?: string | null;
  /**
   * 会话级思考策略。
   */
  thinking?: ThinkingPolicy;
  /**
   * 用户在「设置 → 环境变量」里配的变量，注入工具子进程，不进上下文
   * （见 riot-tools 的 `user_env`）。每轮带全量：内核重启过也能对上。
   */
  user_env?: UserEnvVar[];
  /**
   * 变量组的说明（「性能测试平台登录」）。内核据此给模型列一份变量目录，
   * 模型才找得到"登录某套环境"该用哪组变量。
   */
  user_env_groups?: UserEnvGroup[];
  vision: VisionSetup;
  web: WebSetup;
}
/**
 * 一个已解析的模型端点:宿主把 provider 配置和明文 key 都填好,内核直接
 * 拿它建 Provider。
 *
 * 这是 `config::ResolvedModel` 的"传输版" —— 区别在于 `api_key` 是**明文**
 * (宿主已从环境变量 / auth.json 解析出来),而不是一个待查的变量名。
 * 拆进程后内核拿不到 auth.json,key 必须在宿主这一侧解析完再传进来。
 */
export interface ModelEndpoint {
  /**
   * 明文密钥。见模块文档的约束。
   */
  api_key: string;
  /**
   * 接口路径,空 = 按主机猜(见 `riot_providers::endpoint`)。
   */
  api_path: string;
  base_url: string;
  /**
   * 已经展开过模板的额外请求头。空 = 只发协议自己的头 + 默认 User-Agent。
   *
   * 缺字段必须能读：老宿主发的 `ModelEndpoint` 没有这一项，新内核
   * 不能因此整轮解析失败。
   */
  extra_headers?: {
    [k: string]: string;
  };
  fallback_model?: string | null;
  model: string;
  /**
   * OpenAI 下选 Chat Completions 还是 Responses。Anthropic 忽略。
   *
   * 缺字段必须能读：老宿主发的 `ModelEndpoint` 没有这一项，按
   * Chat Completions 走 —— 那是缺省之前唯一的 OpenAI 形态。
   */
  openai_api?: OpenaiApi;
  protocol: ApiProtocol;
  sampling?: EndpointSampling;
}
/**
 * 采样参数。`None` = 用端点默认。
 *
 * 独立于 `riot-providers` 的 `SamplingParams`(那个不含 `max_output_tokens`,
 * 因为输出上限在主循环单独走恢复路径)—— 这里是"宿主配置的完整快照",
 * 由内核在建 Provider 和设置输出上限时各取所需。
 */
export interface EndpointSampling {
  max_output_tokens?: number | null;
  temperature?: number | null;
  top_k?: number | null;
  top_p?: number | null;
}
/**
 * 一轮的数值上限与隔离强度。
 */
export interface TurnLimits {
  /**
   * 权限弹窗等多久算超时(秒)。超时按拒绝处理。
   */
  ask_timeout_secs: number;
  /**
   * 历史超过这个 token 数就在开工前做 LLM 总结压缩。
   */
  compact_threshold_tokens: number;
  /**
   * 单轮最多自主往返多少步。
   */
  max_turns: number;
  sandbox?: SandboxKind & string;
  /**
   * 沙箱内额外可读的路径,用户手填。语义对齐上游 sandbox-runtime 的
   * `filesystem.allowRead`:Windows 上翻成 READ|EXECUTE 的 ALLOW ACE;
   * macOS 读本就全开,用不上。per-user 工具(nvm、Scoop、conda……)在
   * 沙箱内默认打不开是上游记档的已知限制,需要谁就填谁 —— **不**自动
   * 扫 PATH 去授权,那会把 anaconda 这类几十万文件的树拖进每次激活。
   */
  sandbox_allow_read?: string[];
}
/**
 * 一个生效中的插件：id 加它的根目录。
 *
 * `root` 是**解析后的绝对路径**。安装的插件在配置目录下，开发者「链接
 * 本地目录」的插件在任何地方 —— 内核不关心区别，两者都只是一个目录。
 */
export interface PluginRef {
  /**
   * 插件 id（manifest 的 `name`）。技能和命令按它加命名空间前缀。
   */
  id: string;
  root: string;
}
export interface PermissionRule {
  decision: RuleDecision;
  /**
   * None = 整工具规则；Some = 内容级规则，如 `npm run *`。
   */
  pattern?: string | null;
  source: RuleSource;
  tool: string;
}
/**
 * 一个用户环境变量。
 *
 * `[约束]` 手写 `Debug`：值是凭证，`TurnConfig` 一旦被 `{:?}` 打进日志就落盘了。
 */
export interface UserEnvVar {
  name: string;
  /**
   * 允许送到哪儿（见 `crate::secret`）。空 = 不限（老宿主不发这个字段）。
   */
  scope?: string[];
  value: string;
}
/**
 * 一组用户环境变量的说明。组由名字前缀界定：`PERF_SYSTEM` 管
 * `PERF_SYSTEM_URL`、`PERF_SYSTEM__USER` 这些（见 [`env_group_of`]）。
 * 说明不是机密，可以进上下文。
 */
export interface UserEnvGroup {
  description: string;
  prefix: string;
}
/**
 * 视觉能力配置。
 */
export interface VisionSetup {
  /**
   * 主模型能否直接收图片。
   */
  accepts_images: boolean;
  /**
   * 视觉兼容模型端点(主模型收不了图时转述)。None = 无,截图工具报未配置。
   */
  describe?: ModelEndpoint | null;
}
/**
 * 联网能力配置(随 turn 传给内核)。
 *
 * 抓取(fetch)不需要第三方服务;搜索(search)默认走内置 SearXNG,用户可覆盖;
 * 蒸馏(distill)要一个辅助模型端点。三者独立开关,和宿主 `WebConfig` 一致。
 */
export interface WebSetup {
  /**
   * 网页正文蒸馏的辅助模型端点。None = 不蒸馏,抓取返回截断原文。
   */
  distill?: ModelEndpoint | null;
  fetch_enabled: boolean;
  search_enabled: boolean;
  /**
   * 用户覆盖的 SearXNG 地址。空 = 用内置实例。
   */
  searxng_url?: string;
}
/**
 * 用户这一轮发来的原始输入。图片转述、`@` 展开、UserPromptSubmit hook 都在
 * 内核完成 —— 所以这里只传原始三样,内核据此构造最终消息(内核有 vision /
 * mentions / hooks,宿主没有,不能在宿主构造一半)。
 */
export interface TurnInput {
  images?: ImageInput[];
  /**
   * 这条消息是界面上哪个按钮发出来的（「构建」/「并行构建」）。
   * 内核据此在正文之后附一条 system_reminder；正文本身只是给人看的
   * 一句短话（"开始构建计划"），指示全在提醒里。见 [`Nudge`]。
   */
  nudge?: Nudge | null;
  refs?: string[];
  /**
   * 这条消息是定时任务到点发的，不是用户手敲的。内核据此在正文之后附
   * 一条 system_reminder，告诉模型是谁叫醒了它。见 [`ScheduledWake`]。
   */
  scheduled?: ScheduledWake | null;
  text: string;
}
/**
 * 用户随消息附上的一张图。只走内容不走路径(剪贴板截图没有路径)。
 */
export interface ImageInput {
  data: string;
  mediaType: string;
}
/**
 * 叫醒这一轮的定时任务。
 *
 * 没有它的话，到点那一轮收到的是一句和用户手敲的一模一样的话：模型不知道
 * 自己是被定时任务叫醒的，也不知道任务 id —— 「盯到 CI 过就停」这种有限的
 * 盯梢，条件达成后它想把自己删掉都得先 list 再按名字对。带上 id 和重复
 * 规则，它才有办法在目标达成时收尾、在跑不下去时暂停。
 */
export interface ScheduledWake {
  name: string;
  repeat: Repeat;
  taskId: string;
}
/**
 * worktree 分叉：新会话在一个独立检出里干活。
 *
 * 宿主先建好 worktree 再发 `session.fork`；内核负责把文件落到分叉点、把
 * 切片和基线里的路径搬到新根下。整份记进新会话的分叉来源 —— 删会话时
 * 宿主据此收拾 worktree 和分支。
 */
export interface ForkWorktree {
  /**
   * 建 worktree 时的提交。删会话时据此判断分支上有没有新提交。
   */
  base: string;
  /**
   * 检出的分支（`riot/fork-…`）。
   */
  branch: string;
  /**
   * worktree 目录（检出的仓库根）。
   */
  path: string;
  /**
   * 原项目根：侧栏按它分组。分叉的分叉沿用来源记下的那个。
   */
  projectRoot: string;
  /**
   * 原工作区的仓库根，写法跟着原会话的根走（不解析符号链接）。切片、
   * 基线里这个前缀下的路径改写到 `path` 下；之外的不动、也不写回。
   */
  repoRoot: string;
}
/**
 * 一条只有文字的消息（`app.complete` 用）。
 */
export interface PlainMessage {
  role: PlainRole;
  text: string;
}
/**
 * MCP 服务器的启动描述。宿主从设置里组好(过滤掉未启用/没填完的),
 * 内核只管照单连接 —— 内核不读配置文件。
 */
export interface McpServerSpec {
  /**
   * 稳定标识,进工具名(`mcp__<id>__…`),也是权限规则的一部分。
   */
  id: string;
  transport: McpTransport;
}
/**
 * 一条还在等用户回答的权限询问（会话快照用）。
 *
 * `permission_request` 事件只在询问产生那一刻发一次；界面切走的话它发进
 * 没人听的旧通道。快照不带的话，切回来弹窗再也不出现 —— 那次询问只能
 * 等到超时被拒，模型收到"授权请求没有得到回应"。
 */
export interface PendingAsk {
  detail: PermissionAsk;
  request_id: string;
}
/**
 * `history.restore_preview` 的应答：回退前给确认框看的数字。
 */
export interface RestorePreview {
  /**
   * 这条提问之后才第一次动到的文件数（会回到会话 v0 或删除）。
   */
  afterSlice: number;
  /**
   * 上次轮次结束后磁盘又被改过（相对 `head.json`）。
   */
  dirty: boolean;
  /**
   * 会写回或删除的文件数（不含 skipped，磁盘已一致的也不计）。
   */
  files: number;
  messageId: string;
  skipped: RestoreSkip[];
}
/**
 * 回退预览 / 结果里跳过或失败的一个文件。
 */
export interface RestoreSkip {
  path: string;
  /**
   * 稳定键：`binary` / `too_large` / `unreadable`（拍照时跳过）、
   * `store_failed`（正文没存进 blob 库）、`blob_missing`（写回时正文找不到了），
   * 或写盘失败的短描述。
   */
  reason: string;
}
/**
 * `history.restore` / `history.redo` 的应答。
 */
export interface RestoreResult {
  deleted: number;
  failed: RestoreSkip[];
  redoAvailable: boolean;
  restored: number;
  skipped: RestoreSkip[];
}
/**
 * worktree 分叉时文件落到分叉点的结果。
 */
export interface ForkFiles {
  deleted: number;
  failed: RestoreSkip[];
  restored: number;
  skipped: RestoreSkip[];
  /**
   * 没有分叉点那一刻的切片（老会话）：worktree 停在当前工作区的样子，
   * 没往回落。
   */
  stale: boolean;
}
/**
 * `session.fork_preview` 的应答：分叉确认框要的数字。
 */
export interface ForkPreview {
  /**
   * 分叉点之后原会话改过、此刻和分叉点那一刻不一样的文件数。共用工作区
   * 时新会话直接看到的就是这些改动，确认框要提一句。没有切片时是 0。
   */
  changedAfter: number;
  /**
   * 有分叉点那一刻的文件切片：worktree 能把会话动过的文件落回那一刻。
   * 最新一轮不需要切片（此刻的磁盘就是那一刻），也记 true。
   */
  hasSlice: boolean;
  /**
   * 分叉点就是原会话的最新一轮，之后没有别的轮。
   */
  latest: boolean;
  /**
   * 实际的分叉点：新会话历史的最后一条。
   */
  messageId: string;
  /**
   * 带过去几轮（用户提问数，含压缩归档里的）。
   */
  turns: number;
}
export interface SessionSummary {
  cwd: string;
  message_count: number;
  session_id: string;
  title?: string | null;
  updated_at_ms: number;
}
/**
 * 排队面板的一条插话摘要。
 */
export interface QueuedSummary {
  id: string;
  /**
   * 附了几张图。面板只显示个数 —— 全量 base64 回传太重。
   */
  images: number;
  /**
   * 引用的文件路径。面板直接列出来(它们是路径,不重)。
   */
  refs: string[];
  text: string;
}
export interface FileChange {
  added: number;
  /**
   * 二进制文件:没有可读的逐行差异,`hunks` 为空、行数为 0。
   */
  binary?: boolean;
  hunks: Hunk[];
  /**
   * 相对项目根的路径。绝对路径在界面上又长又没有信息量。
   */
  path: string;
  removed: number;
  /**
   * 重命名前的旧路径。仅 status = renamed 时有。
   */
  renamedFrom?: string | null;
  status: ChangeStatus;
  /**
   * 差异太大,`hunks` 只是前一截。
   */
  truncated: boolean;
}
export interface Hunk {
  /**
   * `@@ -1,4 +1,6 @@` 那一行。
   */
  header: string;
  lines: DiffLine[];
}
export interface DiffLine {
  kind: LineKind;
  text: string;
}
/**
 * `session.turn_changes` 的一项:一条提问引出的那一轮改了什么。
 */
export interface TurnChanges {
  changes: FileChange[];
  /**
   * 同一轮里后来注入的插话。界面上它们各起一段,而改动按整轮算,卡片
   * 要落在最后一段的末尾。
   */
  followUps?: string[];
  /**
   * 那条提问的消息 id。
   */
  messageId: string;
  undo: TurnUndo;
}
/**
 * `session.git_changes` 的应答:工作区相对所选基线的差异。
 *
 * 和会话改动(`session.changes`)回答的问题不同:那边是"这个会话经
 * 工具改了什么",commit 之后依然在;这边跟着 git 走。基线默认是
 * 当前分支(等于 HEAD);用户换分支只换对比对象,不 checkout。
 */
export interface GitChanges {
  /**
   * 实际用来 `git diff` 的基线(分支名或 HEAD)。
   */
  base?: string | null;
  /**
   * 当前检出的分支。detached HEAD 时为空。
   */
  branch?: string | null;
  changes: FileChange[];
  /**
   * 下拉里的候选:本地分支 + 远程跟踪分支。
   */
  refs?: string[];
  /**
   * false = 项目目录不是 git 仓库。面板显示引导文案,而不是把
   * "没有仓库"和"工作区干净"混成同一个空列表。
   */
  repo: boolean;
}
/**
 * 一个会话此刻的上下文明细。除注明外都是估算的 token 数。
 */
export interface ContextBreakdown {
  /**
   * 用户为这个会话补充的指令（系统提示词里单独一节）。
   */
  custom_instructions: number;
  /**
   * ToolSearch 延迟着、还没加载的 MCP 工具。**不计入占用**。
   */
  deferred_mcp_tools: ContextItem[];
  /**
   * ToolSearch 延迟着、还没加载的内置工具。**不计入占用**。
   */
  deferred_system_tools: number;
  /**
   * 进了请求的 MCP 工具，逐个列出。
   */
  mcp_tools: ContextItem[];
  /**
   * 记忆文件（AGENTS.md 等），随首条消息注入。
   */
  memory_files: ContextItem[];
  /**
   * 对话消息：真实占用减去其它各项；没有 usage 时按内容估。
   */
  messages: number;
  /**
   * 服务方最近一次报的真实占用。`None` = 还没有 usage（新会话、刚压缩完），
   * 下面全是估算。
   */
  reported?: number | null;
  /**
   * 最近一次 usage 之后新增的消息（还没被服务方数过）。
   */
  since_last_update: number;
  /**
   * Skill 工具（技能清单就写在它的描述里）。
   */
  skills: number;
  /**
   * 内置的系统提示词（不含自定义指令）。
   */
  system_prompt: number;
  /**
   * 内置工具的定义（描述 + schema），不含 Skill 和 MCP。
   */
  system_tools: number;
  /**
   * 计入占用的各项之和 —— 有 usage 时就是真实占用加上新增那段。
   */
  total: number;
}
/**
 * 可展开类别里的一项（一个 MCP 工具、一份记忆文件）。
 */
export interface ContextItem {
  /**
   * MCP 工具是完整工具名（`mcp__<服务器>__<工具>`），记忆文件是路径。
   */
  name: string;
  tokens: number;
}
/**
 * MCP 连接状态快照,给设置页看。
 */
export interface McpServerStatus {
  /**
   * connected 时是服务器自报的名字和版本(原样显示,不翻译);其余状态为空。
   */
  detail: string;
  /**
   * failed 时的原因(词典键 + 技术细节)。其余状态为 None。
   */
  error?: UiError | null;
  id: string;
  /**
   * `connecting` / `connected` / `failed`
   */
  state: string;
  /**
   * 对外的完整工具名(`mcp__…`)。
   */
  tools: string[];
}
/**
 * 会话层一个值的样子（会话设置里的「敏感值」列表用），不含值。
 */
export interface SessionSecretInfo {
  createdMs: number;
  /**
   * 值的字数。
   */
  len: number;
  name: string;
  /**
   * 允许送到哪儿（范围条目，见本模块顶部）。
   */
  scope: string[];
  /**
   * 从哪儿取的，给人看。
   */
  source: string;
}
export interface ToolInfo {
  enabled: boolean;
  name: string;
  user_facing_name: string;
}
/**
 * 内核回给宿主的错误。
 *
 * `code` 给宿主分支用（比如"这一轮还在跑"要不要重试）；`error` 是给前端
 * 翻译的键和参数，见 [`crate::text`]。这里没有任何一种语言的文案。
 */
export interface RpcError {
  /**
   * 填进译文 `{name}` 占位符的值。全部是字符串 —— 数字由调用方格式化好。
   */
  args?: {
    [k: string]: string;
  };
  code: RpcErrorCode;
  detail?: string | null;
  /**
   * 词典键，如 `host.session.missing`。
   */
  key: string;
}
/**
 * 前端表单手动创建一个任务的完整说法。
 *
 * 和模型用的 [`ScheduleSpec`] 差在目标：模型只能说"在这个会话 / 新会话"
 * （发起会话就是上下文），表单没有发起会话，目标得显式给出。
 */
export interface ScheduleDraft {
  /**
   * 新开会话用的模型。None = 没选，到点用模型列表第一个。
   */
  model?: ScheduleModel | null;
  name: string;
  prompt: string;
  /**
   * 跳过时段。空 = 不跳过。
   */
  skipWindows?: SkipWindow[];
  target: RunTargetSpec;
  when: WhenSpec;
}
/**
 * 新开会话跑任务时用哪个模型。
 *
 * 只管"每次新开会话"的任务 —— 续跑型任务用的就是那个会话自己钉的
 * 模型，这里改它等于替用户换了对话的模型。到点时这一对在配置里找不到
 * （服务方删了、模型下架了）或者压根没选，宿主退回模型列表第一个。
 */
export interface ScheduleModel {
  model: string;
  provider: string;
}
/**
 * 跳过时段：周期任务到点时落在这里就不跑（不开对话、不补跑）。
 *
 * 典型用途是盯盘任务避开午休、收盘后和周末 —— 不设的话，到点照样把
 * 长提示词发给模型，模型只回一句"午休，跳过"，白烧 token。
 *
 * 语义（本地墙钟，宿主判定，见宿主 `schedule::in_skip_window`）：
 * - 区间左闭右开：`start` 那一刻算在内，`end` 那一刻不算（11:30–13:00
 *   里 11:30 跳过、13:00 照跑）。
 * - `start > end` 是跨午夜：15:00–09:30 = 当天 15:00 之后 + 当天 09:30 之前。
 * - `start == end` 是全天（00:00–00:00 配周六日 = 周末全天）。
 * - `weekdays` 按**此刻所在的那一天**判，不按时段起点那天：15:00–09:30
 *   配周一到周五，周五 15:00 后跳过，周六凌晨不归它管。空 = 每天。
 * - 只管周期任务；一次性任务跳过就等于丢了，宿主不对它生效。
 */
export interface SkipWindow {
  /**
   * 结束，本地时间 "HH:MM"（不含）。比 start 早 = 跨午夜；相等 = 全天。
   */
  end: string;
  /**
   * 开始，本地时间 "HH:MM"（含）。
   */
  start: string;
  /**
   * 只在这些星期生效（1=周一 … 7=周日）。空 = 每天。
   */
  weekdays?: number[];
}
/**
 * 编辑任务的补丁（前端详情面板保存时用）。None = 那一项不动。
 */
export interface SchedulePatch {
  model?: ScheduleModel | null;
  name?: string | null;
  prompt?: string | null;
  /**
   * 整组替换跳过时段。Some(空) = 清空。
   */
  skipWindows?: SkipWindow[] | null;
  target?: RunTargetSpec | null;
  /**
   * 重设时间。宿主重算下次运行；已跑完的一次性任务借此复活。
   */
  when?: WhenSpec | null;
}
/**
 * 宿主 → 前端的全局事件：某个定时任务开跑了 / 跑完了。
 * 前端靠它刷新会话列表（新会话要立即出现在侧栏）和任务面板。
 */
export interface ScheduleRun {
  /**
   * 开跑失败时的原因（会话没了、模型没配好）。phase=Done 且它为
   * Some 时，前端把它当失败显示。
   */
  error?: UiError | null;
  name: string;
  phase: ScheduleRunPhase;
  sessionId: string;
  taskId: string;
}
/**
 * 一个定时任务的视图。宿主是唯一生产者。
 */
export interface ScheduledTask {
  createdAtMs: number;
  /**
   * false = 暂停中（或一次性任务已跑完）。
   */
  enabled: boolean;
  id: string;
  lastRunLocal?: string | null;
  lastRunMs?: number | null;
  /**
   * 上次运行产生（或续跑）的会话，前端点它跳过去看结果。
   */
  lastSessionId?: string | null;
  /**
   * 新开会话用的模型。None = 没选（老任务），到点用模型列表第一个。
   */
  model?: ScheduleModel | null;
  name: string;
  /**
   * `next_run_ms` 的本地时间文字（宿主现算，如 "2026-08-31 15:30"）。
   */
  nextRunLocal?: string | null;
  /**
   * 下次运行的 Unix 毫秒。None = 不会再跑。
   */
  nextRunMs?: number | null;
  prompt: string;
  repeat: Repeat;
  /**
   * 新开会话时绑定的项目根。
   */
  root: string;
  /**
   * 运行历史，新的在前。宿主只留最近若干条（见宿主的上限）。
   */
  runs?: ScheduleRunRecord[];
  /**
   * Some = 到点在这个会话里续跑；None = 每次新开会话。
   */
  sessionId?: string | null;
  /**
   * 跳过时段。空 = 不跳过（老任务没有这个字段）。
   */
  skipWindows?: SkipWindow[];
}
/**
 * 运行历史里的一条：这个任务的某一次执行。
 *
 * 周期任务是**一个**任务反复跑，"跑过哪几次、哪次失败了"得有地方看 ——
 * 没有它，用户只能靠侧栏里一串同名会话回忆。
 */
export interface ScheduleRunRecord {
  /**
   * 失败原因。Some = 这次没跑成。
   */
  error?: UiError | null;
  /**
   * 跑完的时刻。None = 还在跑（或 App 中途退出，没等到结束）。
   */
  finishedAtMs?: number | null;
  /**
   * 这次跑在哪个会话里。开跑就失败（建不了会话）时没有。
   */
  sessionId?: string | null;
  /**
   * true = 到点落在跳过时段里，没开对话（没有会话、不算失败）。
   */
  skipped?: boolean;
  /**
   * `started_at_ms` 的本地时间文字（宿主现算）。
   */
  startedAtLocal: string;
  startedAtMs: number;
}
