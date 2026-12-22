//! Riot 协议层：宿主、内核、前端三方共享的契约。
//!
//! 这个 crate 是依赖图的叶子 —— 它不依赖 workspace 内任何其它 crate。
//! 所有类型都 derive [`schemars::JsonSchema`]，构建时生成 JSON Schema
//! 与 TypeScript 类型定义。
//!
//! **TS 类型必须是生成的，不允许手写。** 见 docs/VERIFICATION.md §2

pub mod app_mark;
pub mod browser;
pub mod changes;
pub mod compact;
pub mod context;
pub mod env;
pub mod event;
pub mod fork;
pub mod hook;
pub mod hostcall;
pub mod id;
pub mod jobs;
pub mod message;
pub mod permission;
pub mod provider;
pub mod rpc;
pub mod runner;
pub mod schedule;
pub mod secret;
pub mod suspend;
pub mod task;
pub mod terminal;
pub mod text;
pub mod tool;
pub mod turn;
pub mod vision;
pub mod web;

pub use browser::{
    Action as BrowserAction, BrowserAccess, BrowserUnavailable, Command as BrowserCommand, CookieOp,
    Event as BrowserEvent, InteractError, InterceptOp, Nav as BrowserNav, NetQuery, NoBrowser,
    Target as BrowserTarget, WaitCondition,
};
pub use changes::{
    ChangeStatus, DiffLine, FileChange, GitChanges, Hunk, LineKind, RestorePreview, RestoreResult,
    RestoreSkip, TurnChanges, TurnUndo,
};
pub use compact::{CompactBudget, CompactResult, Compactor};
pub use context::{ContextBreakdown, ContextItem};
pub use env::{BrowserGlance, EnvAlert, EnvProbe, EnvSnapshot, NoEnvProbe};
pub use event::{
    AbortSource, AgentError, AgentEvent, CompactStrategy, ProgressPayload, StreamDelta,
    TerminalReason, Transition,
};
pub use fork::{ForkFiles, ForkPreview, ForkWorktree};
pub use id::{
    AgentId, IdGenerator, MessageId, NanoIdGenerator, RequestId, SessionId, ToolUseId, TurnId,
};
pub use message::{
    AssistantContent, Attachment, Message, MessageMeta, SystemLevel, ToolResultContent, Usage,
    UserContent,
};
pub use permission::{
    AskPreview, DecisionReason, EnvGroupAsk, EnvVarAsk, PermissionAsk, PermissionContext, PermissionMode,
    PermissionResponse, PermissionResult, PermissionRule, PermissionUpdate, RuleDecision,
    RuleSource, SafetyKind, UpdateScope,
};
pub use provider::{
    Provider, ProviderError, ProviderEvent, ProviderRequest, ProviderStream, ThinkingConfig,
    ThinkingEffort, ThinkingPolicy, ToolSpec,
};
pub use rpc::{RpcEnvelope, RpcError, RpcErrorCode, RpcNotification, RpcRequest, RpcResponse};
pub use schedule::{
    MissedRun, NoSchedule, Repeat, RunTargetSpec, ScheduleAccess, ScheduleDraft, ScheduleError,
    ScheduleModel, SchedulePatch, ScheduleRun, ScheduleRunPhase, ScheduleSpec, ScheduledTask,
    SkipWindow, WhenSpec,
};
pub use task::{BackgroundTaskStatus, BackgroundTaskView, TaskNotice};
pub use text::{UiError, UiText};
pub use tool::{
    Clock, FileMeta, FileState, FileStateCache, FileSystem, FileView, InterruptBehavior,
    ProcessOutput, ProcessRunner, ProcessSpec, ProgressSink, PromptContext, ResultBudget, Tool,
    ToolContext, ToolOutcome, UiPayload, ValidationError,
};
pub use turn::{
    ApiProtocol, EndpointSampling, ImageInput, ModelEndpoint, Nudge, OpenaiApi, PluginRef,
    QueuedSummary, SandboxKind, ScheduledWake, TurnConfig, TurnInput, TurnLimits, UserEnvGroup,
    UserEnvVar, VisionSetup, WebSetup, env_group_of,
};
pub use vision::{DescribeRequest, NoVision, VisionAccess, VisionError};
pub use web::{
    DistillRequest, NoWeb, SearchHit, SearchQuery, WebAccess, WebError, WebRequest, WebResponse,
};
