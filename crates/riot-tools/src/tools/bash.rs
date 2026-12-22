//! Bash 工具。
//!
//! 权限判定不在这里 —— 命令分析、子命令拆分、规则匹配全部委托给
//! `riot_permissions::bash`。这个文件只管三件事:把命令交给子进程、
//! 不让它挂住、把输出裁剪成模型读得下的大小。

use async_trait::async_trait;
use riot_permissions::RuleSet;
use riot_permissions::bash;
use riot_protocol::permission::{
    DecisionReason, PermissionContext, PermissionResult, PermissionUpdate, RuleDecision,
    SafetyKind, UpdateScope,
};
use riot_protocol::text::UiText;
use riot_protocol::tool::{
    InterruptBehavior, ProcessSpec, PromptContext, Tool, ToolContext, ToolOutcome, UiPayload,
    ValidationError,
};
use riot_protocol::ui_text;
use serde::Deserialize;

use super::names::{
    BASH, DELETE, EDIT, GLOB, GREP, READ, Siblings, TERMINAL_KILL, TERMINAL_OUTPUT, WRITE,
};

/// 默认超时。
///
/// 够跑一次中等规模的测试套件。比这更长的命令应该用后台执行,
/// 而不是让模型干等 —— 用户看着一个转圈的 spinner 十分钟是最糟的体验。
const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// 超时上限。模型可以调大,但不能无限。
const MAX_TIMEOUT_MS: u64 = 600_000;

/// 后台命令（`run_in_background`）的默认超时。CI 一跑二三十分钟很平常。
const JOB_DEFAULT_TIMEOUT_MS: u64 = 3_600_000;

/// 后台命令的超时上限。不给无限：忘了结束条件的命令（`gh run watch` 盯错了
/// run）不能在面板上挂一整天。
const JOB_MAX_TIMEOUT_MS: u64 = 4 * 3_600_000;

/// stdout / stderr 各自的字符上限。
const MAX_STREAM_CHARS: usize = 30_000;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Input {
    /// The shell command to run.
    command: String,
    /// What this command does, in 5-10 words, shown to the user.
    //
    // 正文到此为止 —— 下面是给开发者的，不能进 doc comment：schemars 把
    // 整段 `///` concat 进 schema 的 description 发给模型，实现备注混在
    // 参数说明里既费 token 又让模型困惑。
    //
    // 这个字段只在 schema 和 `describe()` 里用到，但必须留着：
    // `deny_unknown_fields` 会把没声明的参数当成错误拒掉。
    #[serde(default)]
    #[allow(dead_code)]
    description: Option<String>,
    /// Timeout in milliseconds. Defaults to 120000, capped at 600000. With
    /// `run_in_background` it defaults to 3600000 and is capped at 14400000.
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Set true for a long-lived service that never exits on its own (dev
    /// server, watch build): the command runs in the user's terminal panel and
    /// returns a terminal id immediately instead of blocking.
    #[serde(default)]
    background: bool,
    /// Set true for a command that WILL exit on its own but takes long
    /// (watching CI, a long test suite or build): it runs detached and returns
    /// immediately; when it exits you are notified with its exit status and
    /// output. End your turn instead of waiting for it.
    #[serde(default)]
    run_in_background: bool,
    /// Set false to run this command OUTSIDE the OS sandbox. Prompts the user
    /// for confirmation.
    ///
    /// Only use it when the command is genuinely blocked by the sandbox
    /// boundary — failures caused by it carry a `[riot:sandbox]` marker.
    /// Omit to run inside the sandbox as usual.
    #[serde(default)]
    sandbox: Option<bool>,
    /// Store the command's stdout as a secret for this session instead of
    /// showing it to you; refer to it later as `${env:NAME}` (or `$NAME` in a
    /// command). Letters, digits and underscores only. Not with background modes.
    #[serde(default)]
    capture_stdout_as: Option<String>,
    /// Store several secrets from one command: stdout must be one JSON object
    /// of strings, `{"NAME": "value", ...}`, and each key is stored like
    /// `capture_stdout_as` (letters, digits and underscores). Use it instead of
    /// one command per value, e.g. all of a site's cookies. Not with
    /// `capture_stdout_as` or background modes.
    #[serde(default)]
    capture_stdout_json: bool,
    /// With `capture_stdout_as` / `capture_stdout_json`: sites the stored value may also be sent to,
    /// besides commands — `web:host` or `web:*.host` (e.g. `web:app.example.com`
    /// for a cookie of that site). Omit and it can only go to commands.
    #[serde(default)]
    capture_scope: Option<Vec<String>>,
}

pub struct Bash;

#[async_trait]
impl Tool for Bash {
    fn name(&self) -> &'static str {
        BASH
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(Input)
    }

    fn prompt(&self, ctx: &PromptContext) -> String {
        // 沙箱那一段只在真的沙箱着时才给。没沙箱还讲一堆边界规则，模型会
        // 把普通的权限错误当成沙箱拦截，然后去申请一个根本不存在的豁免。
        let sandbox = if ctx.sandboxed {
            let writes = if ctx.platform == "windows" {
                "the working directory, the session temp directory and build caches"
            } else {
                "the working directory, temp directories, Desktop, Downloads, build caches \
                 and Riot apps with their data directories (except each app's `.git`)"
            };
            let channels = if ctx.platform == "linux" {
                "Connecting to unix sockets is denied, so tools that talk to a local \
                 daemon — `docker`, `systemctl` — always fail in the sandbox."
            } else {
                "Connecting to unix sockets and sending Apple Events is denied, so tools \
                 that talk to a local daemon or another app — `docker`, `osascript` — always \
                 fail in the sandbox."
            };
            format!(
                "\n\
                 - Commands run inside an **OS sandbox**. Writes are limited to {writes}; \
                 reads are unrestricted. {channels}\n\
                 - When a command fails and its output carries `[riot:sandbox]`, the boundary \
                 MAY be the cause. If the target really is outside the boundary and the \
                 operation is necessary, re-run it with `sandbox: false`: it executes outside \
                 and asks the user to confirm. If the failure is unrelated (wrong path, \
                 missing dependency, a genuinely failing test), fix it normally and do NOT \
                 reach for this parameter — it interrupts the user every single time.\n"
            )
        } else {
            String::new()
        };
        // Windows 上命令不是交给 cmd/PowerShell，而是 Git Bash（见
        // shell_program）。但模型看到「平台：windows」后最自然的联想就是
        // CMD 语法 —— `dir /a`、`2>nul`、用 `&` 顺序执行 —— 在 bash 里
        // 全不成立，其中 `&` 还会把命令放到后台，错得很隐蔽。给出具体的
        // 反例对照，比一句抽象的「用 POSIX 语法」拦截率高得多。
        let windows_note = if ctx.platform == "windows" {
            "- **The syntax is POSIX bash (Git Bash), not cmd.exe or PowerShell**: \
             `dir /a` → `ls -la`, `2>nul` → `2>/dev/null`, `del` / `copy` → `rm` / `cp`, \
             `%VAR%` → `$VAR`. In bash `&` backgrounds the command — use `;` to sequence \
             and `&&` to stop on failure. Quoted Windows paths work as-is \
             (`cd \"D:\\proj\"`), and so does `D:/proj`.\n"
        } else {
            ""
        };
        // 分工声明按会话的实际工具集裁剪。子 agent 拿的是子集 —— 对着一个
        // 缺席的工具指路，模型会照着调、失败、再换参数重试。
        let sib = Siblings::of(ctx);
        let search_note = sib.line(
            GLOB,
            format!(
                "- Searching. Finding files is {GLOB}, searching contents is {GREP}. \
                 Both are faster, need no approval, and are not cut off by the output \
                 cap. If you still end up needing a shell search, STOP and re-read those \
                 two tools first.\n"
            ),
        );
        let file_note = sib.line(
            READ,
            format!(
                "- Reading or writing files. Use {READ}, {WRITE}, {EDIT}. NEVER use \
                 `cat`, `head`, `tail`, `sed -i`, or `echo >` for that — the shell path \
                 skips the read-before-write bookkeeping, so a later {WRITE} is either \
                 rejected or based on content you never saw.\n"
            ),
        );
        // 单文件删除走 Delete：弹窗里能看到要删的正文，而不是只有一行
        // 命令。字面路径的 rm 现在也记基线（bash_effects），但目录 / 二进制 /
        // 批量仍是 rm 的活 —— Delete 自己的描述里说清了。
        let delete_note = sib.line(
            DELETE,
            format!(
                "- Deleting a single source file. Use {DELETE}: the user sees exactly \
                 what is being removed and it is never auto-approved. `rm` remains the \
                 tool for directories, binaries, build output, and bulk removal.\n"
            ),
        );
        format!(
            "Runs one shell command in the working directory.\n\
             {sandbox}\
             \n\
             Usage:\n\
             {windows_note}\
             - Every call is an **independent execution**. `cd` only applies within that \
             one command and does not carry over. Write `cd sub && cmd`, or use paths \
             relative to the working directory.\n\
             - The environment is non-interactive: no stdin, editors and pagers \
             disabled. A command that wants input fails instead of hanging, so pass \
             non-interactive flags (`git commit -m`). `git push` and `ssh` get \
             credentials through the host's GIT_ASKPASS; they never open /dev/tty.\n\
             - Timeout defaults to {}s, capped at {}s.\n\
             - Anything **long-lived** (dev server, watcher, anything that will not exit \
             on its own) MUST set `background: true`: it runs in the user's terminal \
             panel and returns a terminal id immediately. Without it the command either \
             burns the whole timeout or gets killed with the process group at cleanup. \
             Then read its log with {TERMINAL_OUTPUT} and stop it with {TERMINAL_KILL}.\n\
             - A command that **will finish on its own but takes minutes** — waiting for CI \
             (`gh run watch <id> --exit-status`, `gh pr checks --watch`), a long test suite or \
             build — sets `run_in_background: true` instead. It runs detached (no terminal \
             tab; the user sees it in the background-task panel and can stop it), the call \
             returns at once, and when it exits a notification with its exit status and \
             output wakes you. After starting it, END YOUR TURN or move on to independent \
             work: do not poll it, do not `sleep`, and do not run it in `background: true` \
             and wait on {TERMINAL_OUTPUT} — that keeps the turn busy for nothing. Make the \
             command itself block until the condition is met and exit non-zero on failure.\n\
             - Long output keeps the head and the tail and elides the middle. Do not \
             re-run a command just to see the part that was elided; narrow the command.\n\
             - Secrets. Variables the user saved in Settings are already in the \
             environment as `$NAME`. A command that PRINTS a credential you need later \
             (`gh auth token`, `aws sts get-session-token --query ...`) sets \
             `capture_stdout_as: \"NAME\"`: the output is stored for this session without \
             being shown to you. A value stored this way is only passed to a command \
             that names it (`$NAME`), and the user confirms that. If it is meant for a \
             site instead (a cookie or token of that site), also set `capture_scope: \
             [\"web:host\"]` so it can be used there as `${{env:NAME}}`. Several values \
             at once (all of a site's cookies): print one JSON object `{{\"NAME\": \"value\"}}` \
             and set `capture_stdout_json: true` — one command, one approval.\n\
             - Quote paths that contain spaces: `cd \"/a/My Documents\"`, not \
             `cd /a/My Documents`.\n\
             \n\
             ### When NOT to Use\n\
             \n\
             {search_note}\
             {file_note}\
             {delete_note}\
             - Talking to the user. NEVER `echo` explanations, progress, or plans; \
             write them in your reply instead.\n\
             - Destructive or irreversible operations the user did not ask for: \
             `git push --force`, `git reset --hard`, `rm -rf` outside build output. Ask \
             first.\n\
             - Interactive tools (`vim`, `top`, `git rebase -i`, `npm init` without \
             `-y`). They cannot work here. Find the non-interactive flag.\n\
             \n\
             <good-example>\n\
             {BASH}(command: \"cargo test -p riot-tools\", description: \"run tools crate \
             tests\")\n\
             </good-example>\n\
             <reasoning>\n\
             Absolute-scoped command with no `cd`, and a short description so the user \
             can see what is running without reading the command.\n\
             </reasoning>\n\
             \n\
             <bad-example>\n\
             {BASH}(command: \"cd crates/riot-tools && grep -rn 'fn prompt' .\")\n\
             </bad-example>\n\
             <reasoning>\n\
             Two mistakes: the search belongs in {GREP}, and the `cd` suggests an \
             expectation that state persists between calls. It does not.\n\
             </reasoning>",
            DEFAULT_TIMEOUT_MS / 1000,
            MAX_TIMEOUT_MS / 1000,
        )
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        // 模型给的描述是它的原话，原样透传（`tools.raw` 是 "{text}" 的
        // 直通键）—— 它不跟界面语言走，翻译层拿它也没法查词。
        if let Some(d) = input.get("description").and_then(|v| v.as_str())
            && !d.trim().is_empty()
        {
            return ui_text!("tools.raw", text = d);
        }
        match input.get("command").and_then(|v| v.as_str()) {
            Some(c) => ui_text!("tools.bash.run", command = clamp_chars(c.trim(), 60)),
            None => ui_text!("tools.bash.runAny"),
        }
    }

    /// 按命令内容判定,不是按工具判定。
    ///
    /// `ls -la` 和 `rm -rf /` 是同一个工具,但只有前者能和别的工具并行。
    /// 判定逻辑复用权限层的只读白名单 —— 两处用不同标准的话,会出现
    /// "权限层认为要确认、调度器认为可以并发"这种自相矛盾的状态。
    fn is_read_only(&self, input: &serde_json::Value) -> bool {
        let Some(cmd) = input.get("command").and_then(|v| v.as_str()) else {
            return false;
        };
        match bash::analyze(cmd) {
            bash::Analysis::Simple(subs) => bash::is_read_only(&subs),
            // 结构都没看懂,不敢说它只读
            bash::Analysis::TooComplex(_) => false,
        }
    }

    fn is_concurrency_safe(&self, input: &serde_json::Value) -> bool {
        self.is_read_only(input)
    }

    fn is_destructive(&self, input: &serde_json::Value) -> bool {
        !self.is_read_only(input)
    }

    /// `[约束]` 必须是 `true`。见 ARCHITECTURE.md §7.4
    ///
    /// 命令之间常有隐式依赖 —— `mkdir foo` 失败之后并行跑着的
    /// `cd foo && ...` 已经没有意义,继续跑只会产生一堆误导性的错误。
    fn cascades_on_failure(&self) -> bool {
        true
    }

    fn interrupt_behavior(&self) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }

    fn classifier_input(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        let cmd = input.get("command").and_then(|v| v.as_str());
        let mut verdict = command_verdict(input, ctx);
        // 规划模式的规矩套在命令本身的**最终**结论上：按字面要改项目文件的
        // 拒掉，没人表态的改成例行询问交给权限档。套早了，"出沙箱要问"那一步
        // 就认不出规划中的命令了 —— 见 `bash::in_planning` 的 `[约束]`。
        //
        // 套在下面的凭证确认**之前**：规划要拒的命令不该先弹一张凭证卡，
        // 而凭证卡的 `SafetyCheck` 又不能被规划的例行询问盖掉。
        if let Some(cmd) = cmd
            && ctx.is_planning()
        {
            verdict = bash::in_planning(cmd, verdict);
        }
        // 命令显式引用了会话里临时存的值：值要进这条命令的环境，凭证类确认。
        // 拿不到会话 id，按"任何会话里有这个名字"保守地问。
        if !matches!(verdict, PermissionResult::Deny { .. })
            && let Some(cmd) = cmd
        {
            let names: Vec<String> = crate::secrets::shell_refs(cmd)
                .into_iter()
                .filter(|n| crate::user_env::any_session_has(n) && !crate::user_env::is_set(n))
                .collect();
            if let Some(ask) = crate::secrets::consent(
                &names,
                "process",
                riot_protocol::ui_text!("tools.ask.secret.process", names = names.join(", ")),
                ctx,
                true,
            ) {
                return ask;
            }
        }
        verdict
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let parsed: Input = serde_json::from_value(input.clone())
            .map_err(|e| ValidationError::rejected(schema_hint(&e)))?;

        if parsed.command.trim().is_empty() {
            return Err(ValidationError::rejected(
                "`command` 不能为空。请提供要执行的命令。",
            ));
        }
        let session_refs = session_layer_refs(&parsed.command, _ctx);
        if let Some(name) = parsed.capture_stdout_as.as_deref() {
            if !riot_protocol::secret::valid_env_name(name) {
                return Err(ValidationError::rejected(format!(
                    "capture_stdout_as 的名字 {name} 不合法：只能用字母、数字、下划线，且不能以数字开头。"
                )));
            }
            if parsed.background || parsed.run_in_background {
                return Err(ValidationError::rejected(
                    "capture_stdout_as 只能用在前台命令上：后台命令的输出不会回到这里。",
                ));
            }
        }
        if parsed.capture_stdout_json {
            if parsed.capture_stdout_as.is_some() {
                return Err(ValidationError::rejected(
                    "capture_stdout_json 和 capture_stdout_as 二选一：一个存一个值，一个按 JSON 的键存多个。",
                ));
            }
            if parsed.background || parsed.run_in_background {
                return Err(ValidationError::rejected(
                    "capture_stdout_json 只能用在前台命令上：后台命令的输出不会回到这里。",
                ));
            }
        }
        if let Some(scope) = parsed.capture_scope.as_deref() {
            if parsed.capture_stdout_as.is_none() && !parsed.capture_stdout_json {
                return Err(ValidationError::rejected(
                    "capture_scope 要和 capture_stdout_as / capture_stdout_json 一起给：它说的是存下来的值能送到哪儿。",
                ));
            }
            if let Some(bad) = scope.iter().find(|e| !valid_capture_scope_entry(e)) {
                return Err(ValidationError::rejected(format!(
                    "capture_scope 的 {bad} 不行：只能写具体站点，`web:host` 或 `web:*.host`\
                     （如 `web:app.example.com`）。命令行本来就能用，不用写。"
                )));
            }
        }
        if !session_refs.is_empty() && (parsed.background || parsed.run_in_background) {
            return Err(ValidationError::rejected(format!(
                "{} 是会话里临时存的值，只能交给前台命令。",
                session_refs.join("、")
            )));
        }
        for name in &session_refs {
            if let crate::user_env::Lookup::Found { scope, .. } =
                crate::user_env::lookup(_ctx.session_id.as_str(), name)
                && !riot_protocol::secret::scope_allows(&scope, &riot_protocol::secret::Destination::Process)
            {
                return Err(ValidationError::rejected(crate::secrets::out_of_scope_hint(
                    name,
                    &scope,
                    &riot_protocol::secret::Destination::Process,
                )));
            }
        }
        if parsed.background && parsed.run_in_background {
            return Err(ValidationError::rejected(
                "`background` 和 `run_in_background` 只能选一个：会一直跑下去的服务（dev \
                 server）用 `background`；会自己结束、只是要跑很久的（盯 CI、长测试）用 \
                 `run_in_background`。",
            ));
        }
        if parsed.run_in_background {
            if let Some(t) = parsed.timeout_ms
                && t > JOB_MAX_TIMEOUT_MS
            {
                return Err(ValidationError::rejected(format!(
                    "后台命令的 `timeout_ms` 最大 {JOB_MAX_TIMEOUT_MS}（{} 小时）。",
                    JOB_MAX_TIMEOUT_MS / 3_600_000
                )));
            }
            return Ok(());
        }
        if let Some(t) = parsed.timeout_ms
            && t > MAX_TIMEOUT_MS
        {
            return Err(ValidationError::rejected(format!(
                "`timeout_ms` 最大 {MAX_TIMEOUT_MS}（{} 分钟）。更长的任务请拆成几步，\
                 或者先跑一个能快速失败的子集。",
                MAX_TIMEOUT_MS / 60_000
            )));
        }
        Ok(())
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let parsed: Input = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::failed(schema_hint(&e)),
        };

        if parsed.background {
            return spawn_service(&parsed, &ctx).await;
        }
        if parsed.run_in_background {
            return spawn_job(parsed, ctx);
        }

        let timeout_ms = parsed
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .min(MAX_TIMEOUT_MS);

        // 会话层的值只注入**显式引用了它**的命令（设置层的值由进程执行器统一
        // 注入，见 riot-kernel 的 UserEnvRunner）。
        let mut env = non_interactive_env();
        let mut used = Vec::new();
        for name in session_layer_refs(&parsed.command, &ctx) {
            match crate::secrets::expand(
                &ctx,
                &format!("${{env:{name}}}"),
                Some(&riot_protocol::secret::Destination::Process),
                &mut used,
            )
            .await
            {
                Ok(v) => env.push((name, v)),
                Err(hint) => return ToolOutcome::failed(hint),
            }
        }

        let spec = ProcessSpec {
            program: shell_program(),
            // -c 之后不加 -l / -i。登录 shell 会读用户的 rc 文件,
            // 那里可能有 alias 和交互式设置,让同一条命令在不同机器上
            // 表现不同 —— 而模型看不到那些配置。
            args: vec!["-c".to_owned(), parsed.command.clone()],
            cwd: ctx.cwd.clone(),
            env,
            timeout_ms: Some(timeout_ms),
            // 和 `check_permissions` 里抹 sandboxed 的判定同源。走到这里
            // 说明那条路已经放行过了 —— 要么用户点了头，要么命令是只读的。
            sandbox_exempt: parsed.sandbox == Some(false) || bash::escapes_sandbox(&parsed.command),
        };

        // 命令按字面会碰的文件，执行前拍前像、执行后比对，变了的记进会话
        // 基线 —— `cp` 出来的新文件才能进改动栏和回退（见 bash_effects）。
        // 不看退出码：`cp a b && false` 文件照样已经在盘上。
        let pre = super::bash_effects::capture(&parsed.command, &ctx).await;

        let out = match ctx.proc.run(spec, ctx.cancel.clone()).await {
            Ok(o) => o,
            // 进程都没起来，什么都没发生
            Err(e) => return ToolOutcome::failed(spawn_hint(&e)),
        };

        if !pre.is_empty() {
            super::bash_effects::settle(pre, &ctx).await;
        }

        // 会话层的值交给了这条命令：它打印出来的那份要在进模型之前换掉。
        // 调度器那层统一的遮蔽（`user_env::mask`）只换 6 个字符以上的值，
        // 短值只有这里知道。
        if let Some(name) = parsed.capture_stdout_as.as_deref() {
            let scope = capture_scope(parsed.capture_scope.as_deref().unwrap_or_default());
            let outcome = capture_stdout(&ctx, Capture::One(name), &parsed.command, out, timeout_ms, scope).await;
            return crate::secrets::scrub_outcome(outcome, &used);
        }
        if parsed.capture_stdout_json {
            let scope = capture_scope(parsed.capture_scope.as_deref().unwrap_or_default());
            let outcome = capture_stdout(&ctx, Capture::Json, &parsed.command, out, timeout_ms, scope).await;
            return crate::secrets::scrub_outcome(outcome, &used);
        }

        let stdout = clamp_stream(&out.stdout);
        let stderr = clamp_stream(&out.stderr);
        let body = render(&stdout, &stderr, out.exit_code, out.timed_out, timeout_ms);

        let ui = Some(UiPayload::BashOutput {
            stdout: stdout.text.clone(),
            stderr: stderr.text.clone(),
            exit_code: out.exit_code,
            duration_ms: out.duration_ms,
        });

        // 非零退出算失败,但输出照给 —— 模型要靠输出才能诊断。
        //
        // 措辞保持中性:`grep` 没匹配到返回 1、`diff` 有差异返回 1,
        // 这些都是正常结果。说成"命令执行失败"会诱导模型去"修"一个
        // 根本没坏的东西。
        let outcome = if out.timed_out || out.exit_code != 0 {
            ToolOutcome::Failed {
                error_for_model: body,
                ui_payload: ui,
            }
        } else {
            ToolOutcome::Ok {
                model_content: riot_protocol::message::ToolResultContent::text(body),
                ui_payload: ui,
                side_messages: Vec::new(),
            }
        };
        crate::secrets::scrub_outcome(outcome, &used)
    }
}

/// 命令里显式引用的、在**这个会话**的会话层里的名字（设置层同名的不算 ——
/// 那由进程执行器统一注入）。
fn session_layer_refs(command: &str, ctx: &ToolContext) -> Vec<String> {
    crate::secrets::shell_refs(command)
        .into_iter()
        .filter(|n| {
            matches!(
                crate::user_env::lookup(ctx.session_id.as_str(), n),
                crate::user_env::Lookup::Found {
                    layer: crate::user_env::Layer::Session,
                    ..
                }
            )
        })
        .collect()
}

/// `capture_scope` 的一条写得行不行。只收具体站点：范围是模型自己报的，
/// `*`、`file:`、`mcp:` 这类宽口子不能由它开 —— 那等于把去向核对整个拆掉。
/// `web:*.com` 这种只到顶级域的通配同理。
fn valid_capture_scope_entry(entry: &str) -> bool {
    let Some(host) = entry.strip_prefix("web:") else {
        return false;
    };
    riot_protocol::secret::valid_scope_entry(entry)
        && host.strip_prefix("*.").unwrap_or(host).contains('.')
}

/// 存下来的值能去哪儿：命令行（它本来就是命令的输出）加上模型报的站点。
fn capture_scope(sites: &[String]) -> Vec<String> {
    let mut scope = vec!["process".to_owned()];
    for s in sites {
        let s = s.to_ascii_lowercase();
        if !scope.contains(&s) {
            scope.push(s);
        }
    }
    scope
}

/// 标准输出怎么存。
#[derive(Clone, Copy)]
enum Capture<'a> {
    /// 整段存成这一个名字（`capture_stdout_as`）。
    One(&'a str),
    /// 一个 JSON 对象，每个键存一个（`capture_stdout_json`）。
    Json,
}

/// 把 `capture_stdout_json` 的输出拆成（名字, 值）。全部合法才返回：存一半
/// 比一个都不存更难收拾。错误信息里不带值。
fn parse_capture_json(stdout: &str) -> Result<Vec<(String, String)>, String> {
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|_| "标准输出不是一个 JSON 对象，什么都没存。输出要是 {\"NAME\": \"值\", ...}。".to_owned())?;
    let Some(obj) = parsed.as_object().filter(|o| !o.is_empty()) else {
        return Err("标准输出要是一个非空的 JSON 对象 {\"NAME\": \"值\", ...}，什么都没存。".to_owned());
    };
    let mut out = Vec::with_capacity(obj.len());
    for (k, v) in obj {
        if !riot_protocol::secret::valid_env_name(k) {
            return Err(format!(
                "键 {k} 不能当名字：只能用字母、数字、下划线，且不能以数字开头。什么都没存。"
            ));
        }
        let Some(v) = v.as_str() else {
            return Err(format!("键 {k} 的值不是字符串，什么都没存。"));
        };
        out.push((k.clone(), v.to_owned()));
    }
    Ok(out)
}

/// `capture_stdout_as` / `capture_stdout_json`：命令成功时把标准输出存进会话层，
/// 不给模型看。失败时什么都不存，照常给出错误输出（标准输出也不给 —— 里面
/// 可能已经是半个令牌）。
async fn capture_stdout(
    ctx: &ToolContext,
    how: Capture<'_>,
    command: &str,
    out: riot_protocol::tool::ProcessOutput,
    timeout_ms: u64,
    scope: Vec<String>,
) -> ToolOutcome {
    let hidden = Clamped {
        text: match how {
            Capture::One(name) => format!("（标准输出要存为 ${name}，不显示）"),
            Capture::Json => "（标准输出要按 JSON 的键存成机密值，不显示）".to_owned(),
        },
        total_lines: 1,
        truncated: false,
    };
    let stderr = clamp_stream(&out.stderr);
    let ui = Some(UiPayload::BashOutput {
        stdout: hidden.text.clone(),
        stderr: stderr.text.clone(),
        exit_code: out.exit_code,
        duration_ms: out.duration_ms,
    });
    if out.timed_out || out.exit_code != 0 {
        return ToolOutcome::Failed {
            error_for_model: format!(
                "{}\n没有存：命令没有成功结束。",
                render(&hidden, &stderr, out.exit_code, out.timed_out, timeout_ms)
            ),
            ui_payload: ui,
        };
    }
    let pairs = match how {
        Capture::One(name) => vec![(name.to_owned(), out.stdout.trim_end_matches(['\n', '\r']).to_owned())],
        Capture::Json => match parse_capture_json(&out.stdout) {
            Ok(p) => p,
            Err(e) => {
                return ToolOutcome::Failed {
                    error_for_model: e,
                    ui_payload: ui,
                };
            }
        },
    };
    let short: String = command.chars().take(60).collect();
    let source = if command.chars().count() > 60 {
        format!("命令 `{short}…` 的输出")
    } else {
        format!("命令 `{short}` 的输出")
    };
    let mut texts = Vec::with_capacity(pairs.len());
    for (name, value) in pairs {
        match crate::secrets::capture(ctx, &name, value, &source, scope.clone()).await {
            Ok(text) => texts.push(text),
            Err(e) => {
                let mut msg = e;
                if !texts.is_empty() {
                    msg.push_str(&format!("\n\n在它之前已经存下的：\n{}", texts.join("\n\n")));
                }
                return ToolOutcome::Failed {
                    error_for_model: msg,
                    ui_payload: ui,
                };
            }
        }
    }
    match Ok::<_, String>(texts.join("\n\n")) {
        Ok(text) => {
            let mut body = text;
            if !stderr.text.trim().is_empty() {
                body.push_str(&format!("\n\nstderr:\n{}", stderr.text));
            }
            ToolOutcome::Ok {
                model_content: riot_protocol::message::ToolResultContent::text(body),
                ui_payload: ui,
                side_messages: Vec::new(),
            }
        }
        Err(e) => ToolOutcome::Failed {
            error_for_model: e,
            ui_payload: ui,
        },
    }
}

/// Bash 的可执行文件。
#[cfg(not(windows))]
fn shell_program() -> String {
    "bash".to_owned()
}

/// Bash 的可执行文件。
///
/// # 为什么不能把 `"bash"` 直接交给 PATH
///
/// 只要启用过 WSL 功能，`C:\Windows\System32\bash.exe` 就在 PATH 里而且排
/// 得很前 —— 那是 WSL 的启动器，不是 bash。它会跳到 Linux 那侧的文件系统
/// 里执行，工作目录 `D:\…` 在那边并不存在，于是报 `execvpe(/bin/bash)
/// failed: No such file or directory`：看着像"没装 bash"，其实是"找错了
/// bash"。
///
/// 所以显式去找 Git for Windows 自带的那个。装了 git 就有，而这个应用本来
/// 就依赖 git。
#[cfg(windows)]
fn shell_program() -> String {
    static RESOLVED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RESOLVED.get_or_init(resolve_windows_bash).clone()
}

#[cfg(windows)]
fn resolve_windows_bash() -> String {
    use std::path::{Path, PathBuf};

    // 逃生舱：装在非常规位置，或者用户就是想指定某一个。
    if let Some(p) = std::env::var_os("RIOT_BASH") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }

    // Git for Windows：git.exe 在 `<root>\cmd\`，bash 在 `<root>\bin\`。
    // 顺着 PATH 里的 git 反推比猜安装目录准 —— 用户可能装在别的盘。
    for git in path_lookup("git.exe") {
        if let Some(found) = git.parent().and_then(Path::parent).and_then(git_bash_under) {
            return found;
        }
    }

    // 常见安装位置。git 不在 PATH 上时（只装了 GUI 客户端）还能捞回来。
    for var in [
        "ProgramFiles",
        "ProgramW6432",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
    ] {
        let Some(base) = std::env::var_os(var) else {
            continue;
        };
        for sub in ["Git", r"Programs\Git"] {
            if let Some(found) = git_bash_under(&Path::new(&base).join(sub)) {
                return found;
            }
        }
    }

    // PATH 里别的 bash（MSYS2、Cygwin）。跳过 WSL 启动器。
    for cand in path_lookup("bash.exe") {
        if !is_wsl_launcher(&cand) {
            return cand.to_string_lossy().into_owned();
        }
    }

    // 都没找到。保持裸名字 —— spawn 失败时的系统报错比这里编一个更准确。
    "bash".to_owned()
}

/// `<root>\bin\bash.exe` 排在 `usr\bin` 前面：前者是 Git for Windows 的
/// 包装器，会把 MSYS 环境准备好。
#[cfg(windows)]
fn git_bash_under(root: &std::path::Path) -> Option<String> {
    [r"bin\bash.exe", r"usr\bin\bash.exe"]
        .iter()
        .map(|rel| root.join(rel))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(windows)]
fn path_lookup(exe: &str) -> Vec<std::path::PathBuf> {
    std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(exe))
                .filter(|p| p.is_file())
                .collect()
        })
        .unwrap_or_default()
}

/// `System32\bash.exe`（32 位视图下是 `SysWOW64`）是 WSL 启动器。
#[cfg(windows)]
fn is_wsl_launcher(p: &std::path::Path) -> bool {
    let s = p.to_string_lossy().to_ascii_lowercase();
    s.contains(r"\windows\system32\") || s.contains(r"\windows\syswow64\")
}

/// 让子进程跑在非交互模式下。
///
/// 交互式命令是 agent 执行 shell 时最常见的挂死原因:`git commit` без `-m`
/// 会开编辑器,`git log` 会开分页器,两者都等一个永远不会来的按键。超时能
/// 兜底,但那意味着用户白等两分钟才拿到一个没有信息量的失败。
fn non_interactive_env() -> Vec<(String, String)> {
    [
        // 编辑器:`true` 是一个立即成功退出的程序,于是 git 认为
        // "编辑器已保存退出",按已有内容继续。
        ("GIT_EDITOR", "true"),
        ("EDITOR", "true"),
        ("VISUAL", "true"),
        // 分页器
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
        // ANSI 转义序列对模型是纯噪音,还占 token
        ("NO_COLOR", "1"),
        // 没有控制终端。不关的话 git 会去开 /dev/tty，报
        // "Device not configured"。关了之后走 GIT_ASKPASS（宿主已装），
        // 助手不在就立刻失败，而不是挂死。
        ("GIT_TERMINAL_PROMPT", "0"),
        // OpenSSH 默认"有 tty 才提问"。这里没有 tty，force 让它走 SSH_ASKPASS。
        ("SSH_ASKPASS_REQUIRE", "force"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

struct Clamped {
    text: String,
    /// 原始行数。截断时要告诉模型省了多少。
    total_lines: usize,
    truncated: bool,
}

/// 截断保留**头和尾**。
///
/// `[约束]` 不能只保留开头。命令输出里最有价值的部分通常在末尾:编译器的
/// "error: aborting due to 3 previous errors"、测试框架的失败汇总、脚本的
/// 最后一条日志。只保头部的话,模型看到的是一堆无关的编译进度,而真正的
/// 错误原因被丢掉了。
fn clamp_stream(s: &str) -> Clamped {
    if s.chars().count() <= MAX_STREAM_CHARS {
        return Clamped {
            text: s.to_owned(),
            total_lines: s.lines().count(),
            truncated: false,
        };
    }

    let lines: Vec<&str> = s.lines().collect();
    let total_lines = lines.len();

    // 头 60% 尾 40%。头部多一点是因为它常包含命令的上下文(在做什么),
    // 但尾部的密度更高,所以不能太少。
    let head_budget = MAX_STREAM_CHARS * 6 / 10;
    let tail_budget = MAX_STREAM_CHARS - head_budget;

    let mut head = Vec::new();
    let mut used = 0usize;
    for l in &lines {
        let n = l.chars().count() + 1;
        if used + n > head_budget {
            break;
        }
        used += n;
        head.push(*l);
    }

    let mut tail = std::collections::VecDeque::new();
    let mut used = 0usize;
    for l in lines.iter().rev() {
        let n = l.chars().count() + 1;
        if used + n > tail_budget {
            break;
        }
        used += n;
        tail.push_front(*l);
    }

    let omitted = total_lines.saturating_sub(head.len() + tail.len());
    if omitted == 0 {
        return Clamped {
            text: s.to_owned(),
            total_lines,
            truncated: false,
        };
    }

    let text = format!(
        "{}\n\n… 中间省略 {omitted} 行 …\n\n{}",
        head.join("\n"),
        tail.iter().copied().collect::<Vec<_>>().join("\n")
    );

    Clamped {
        text,
        total_lines,
        truncated: true,
    }
}

fn render(
    stdout: &Clamped,
    stderr: &Clamped,
    exit_code: i32,
    timed_out: bool,
    timeout_ms: u64,
) -> String {
    let mut parts = Vec::new();

    if timed_out {
        // 超时前的输出照样给。它往往正好指出卡在哪一步 ——
        // 只说"超时了"等于让模型从零开始猜。
        // 不给下一步的话，模型最常见的反应是原样重跑一遍，然后再超时一次。
        // 三条出路按适用场景排：长期服务、慢但会结束、以及缩小范围。
        parts.push(format!(
            "命令在 {}s 后超时，已被终止。\n\
             下一步选一条，别原样重跑：\n\
             - 这是长期服务（dev server、watch）→ 用 `background: true` 重跑，\
               然后用 TerminalOutput 的 `wait_for` 等它就绪；\n\
             - 确实需要跑更久、但会自己结束（盯 CI、长测试）→ 用 `run_in_background: true` \
               重跑，它结束时你会收到通知，不用干等；\n\
             - 只是范围太大 → 缩小它（跑单个测试、单个包）。\n\
             以下是超时前的输出，它通常直接指出卡在哪一步：",
            timeout_ms / 1000
        ));
    }

    if !stdout.text.is_empty() {
        parts.push(stdout.text.clone());
    }
    if !stderr.text.is_empty() {
        // 标出来源。混在一起的话,模型无法判断一段文字是正常输出还是错误 ——
        // 很多工具把进度信息写到 stderr。
        parts.push(format!("stderr:\n{}", stderr.text));
    }

    if stdout.text.is_empty() && stderr.text.is_empty() {
        // `[约束]` 空输出必须显式说明。返回空字符串的话模型会
        // 以为工具坏了,然后原样重试一遍。
        parts.push(if timed_out {
            "（超时前没有任何输出）".to_owned()
        } else if exit_code == 0 {
            "命令执行成功，没有输出。".to_owned()
        } else {
            format!("命令退出码 {exit_code}，没有输出。")
        });
    } else if !timed_out && exit_code != 0 {
        parts.push(format!("命令退出码 {exit_code}。"));
    }

    let mut notes = Vec::new();
    if stdout.truncated {
        notes.push(format!(
            "stdout 共 {} 行，已省略中间部分",
            stdout.total_lines
        ));
    }
    if stderr.truncated {
        notes.push(format!(
            "stderr 共 {} 行，已省略中间部分",
            stderr.total_lines
        ));
    }
    if !notes.is_empty() {
        parts.push(format!(
            "<system-reminder>{}。需要完整输出请把结果重定向到文件后用 Read 分段查看。\
             </system-reminder>",
            notes.join("；")
        ));
    }

    parts.join("\n")
}

fn clamp_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_owned();
    }
    format!("{}…", s.chars().take(n).collect::<String>())
}

/// 这次调用本身怎么判。规划模式的规矩另算，由 `check_permissions` 套在这个
/// 结论上。
fn command_verdict(input: &serde_json::Value, ctx: &PermissionContext) -> PermissionResult {
    let Some(cmd) = input.get("command").and_then(|v| v.as_str()) else {
        // schema 校验会先拦住这种输入。走到这里说明有人绕过了管线,
        // 那就按最保守的处理。
        return PermissionResult::Deny {
            message: "Bash 缺少 `command` 参数".to_owned(),
            reason: DecisionReason::SafetyCheck {
                safety: SafetyKind::UnparseableCommand,
            },
        };
    };

    let rules = RuleSet::new(ctx.rules.clone());

    // `[约束]` 有三类命令不经过沙箱,对它们**必须**抹掉 sandboxed。否则
    // 决策链会基于"OS 挡着文件系统和网络"放行一批写命令,而它们实际在无
    // 沙箱的宿主上裸跑(正是 sandbox.rs 模块头 [约束] 说的:谎报 sandboxed
    // 会静默放行本该询问的命令)。抹掉之后它们退回逐条询问 / 通用决策链。
    //
    // - background:走 spawn_service → 宿主终端面板(见 `call`),而
    //   `SandboxedRunner` 只套在 `ctx.proc` 上。
    // - 模型显式申请出沙箱(`sandbox: false`)。
    // - 已知在沙箱内必然失败的命令(`bash::escapes_sandbox`),省掉一次
    //   注定失败的往返。
    //
    // 后两类由 `call` 给 spec 打上 `sandbox_exempt`,判定必须和这里同源,
    // 所以读的是同一个函数 / 同一个字段。
    //
    // 用 as_bool():非法值(如字符串)当成没给,不误放宽 —— 真要执行时
    // `call` 的 serde 解析会先拒掉它。
    let background = input
        .get("background")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let escapes = wants_out_of_sandbox(input) || bash::escapes_sandbox(cmd);

    if !ctx.sandboxed || !(background || escapes) {
        return bash::decide(cmd, ctx, &rules);
    }

    let mut relaxed = ctx.clone();
    relaxed.sandboxed = false;
    let verdict = bash::decide(cmd, &relaxed, &rules);

    // `[约束]` 出沙箱这件事本身要用户点头,而且**对「自动」免疫**。
    //
    // 开着沙箱的会话里,沙箱是最后一道边界。让模型自己关掉它、还不用问
    // 一声,等于 bypass 模式下根本没有边界 —— 而用户选 bypass 的意思是
    // "信任你做常规开发",不是"你可以自行退出隔离"。所以只把**兜底**
    // 那一档(Passthrough,即没有规则命中、也不是只读)升级成安全询问:
    // 只读查询照常免打扰,用户写过的 allow 规则照常生效(那是他自己给的
    // 常设豁免,等价于 Claude Code 的 excludedCommands)。
    //
    // background 不进这一档:它历来就在宿主上跑,而且跑在用户看得见的
    // 终端面板里,退出边界是副作用不是目的。给 dev server 每次弹窗只会
    // 让人把沙箱关掉。
    //
    // 「能被「自动」压过的询问」（看不懂的 `$VAR` / `>` / `$(...)`、例行同意）
    // 也要升级：它们在决策链里会让步给「自动」，而那一步看的是会话的
    // `ctx.sandboxed`（开着）—— 不升级的话，`sandbox: false` 加一个 `$X`
    // 就能不问一声出沙箱。
    let yields = match &verdict {
        PermissionResult::Passthrough => true,
        PermissionResult::Ask { reason, .. } => reason.yields_to_bypass(),
        _ => false,
    };
    if escapes && yields {
        return PermissionResult::Ask {
            message: ui_text!("tools.ask.sandboxEscape", command = cmd),
            suggestions: vec![PermissionUpdate::AddRule {
                tool: "Bash".to_owned(),
                pattern: Some(cmd.to_owned()),
                decision: RuleDecision::Allow,
                scope: UpdateScope::Session,
            }],
            reason: DecisionReason::SafetyCheck {
                safety: SafetyKind::SandboxEscape,
            },
        };
    }
    verdict
}

/// 模型有没有在这次输入里申请出沙箱。
///
/// 读原始 JSON 而不是解析后的 `Input`：`check_permissions` 拿到的是未解析
/// 的输入，而它和 `call` 必须得出同一个答案。
fn wants_out_of_sandbox(input: &serde_json::Value) -> bool {
    input
        .get("sandbox")
        .and_then(serde_json::Value::as_bool)
        .is_some_and(|on| !on)
}

fn spawn_hint(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => {
            "找不到 bash。这台机器上没有可用的 shell，无法执行命令。".to_owned()
        }
        std::io::ErrorKind::PermissionDenied => "没有执行命令的权限。".to_owned(),
        _ => format!("启动命令失败：{e}"),
    }
}

/// 把一条会自己结束、但要跑很久的命令放到后台（`run_in_background`）。
///
/// 执行和前台同一条路：同一个 `ctx.proc`（沙箱照套）、同一套非交互环境、
/// 同一种输出裁剪 —— 差别只在不等它，结果改由会话在它结束时以通知交给
/// 模型（见 `riot_protocol::jobs`）。取消用会话给的令牌，不用本次调用的：
/// 调用一返回、回合一结束，本次调用的令牌就作废了。
fn spawn_job(parsed: Input, ctx: ToolContext) -> ToolOutcome {
    let title = parsed
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map_or_else(|| clamp_chars(parsed.command.trim(), 30), str::to_owned);
    let timeout_ms = parsed
        .timeout_ms
        .unwrap_or(JOB_DEFAULT_TIMEOUT_MS)
        .min(JOB_MAX_TIMEOUT_MS);
    let command = parsed.command.clone();
    let spec = ProcessSpec {
        program: shell_program(),
        args: vec!["-c".to_owned(), parsed.command.clone()],
        cwd: ctx.cwd.clone(),
        env: non_interactive_env(),
        timeout_ms: Some(timeout_ms),
        sandbox_exempt: parsed.sandbox == Some(false) || bash::escapes_sandbox(&parsed.command),
    };
    let jobs = std::sync::Arc::clone(&ctx.jobs);
    let run_ctx = ctx.clone();
    let run: riot_protocol::jobs::JobRun = Box::new(move |cancel| {
        Box::pin(async move {
            use riot_protocol::task::BackgroundTaskStatus;
            let pre = super::bash_effects::capture(&command, &run_ctx).await;
            let out = match run_ctx.proc.run(spec, cancel.clone()).await {
                Ok(o) => o,
                Err(e) => {
                    return riot_protocol::jobs::JobReport {
                        status: BackgroundTaskStatus::Failed,
                        report: spawn_hint(&e),
                    };
                }
            };
            if !pre.is_empty() {
                super::bash_effects::settle(pre, &run_ctx).await;
            }
            let status = if cancel.is_cancelled() {
                BackgroundTaskStatus::Cancelled
            } else if out.timed_out || out.exit_code != 0 {
                BackgroundTaskStatus::Failed
            } else {
                BackgroundTaskStatus::Completed
            };
            let report = render(
                &clamp_stream(&out.stdout),
                &clamp_stream(&out.stderr),
                out.exit_code,
                out.timed_out,
                timeout_ms,
            );
            // 汇报不走调度器（会话在它结束时以通知注入），那层统一的凭证遮蔽
            // 在这里补上 —— 否则 `env`、`printenv` 之类的输出明文进上下文。
            let report = crate::scheduler::redact(&report).unwrap_or(report);
            riot_protocol::jobs::JobReport { status, report }
        })
    });

    match jobs.spawn(
        riot_protocol::jobs::JobSpec {
            title,
            command: parsed.command.clone(),
            tool_use_id: ctx.tool_use_id.clone(),
        },
        run,
    ) {
        Ok(id) => ToolOutcome::Ok {
            model_content: riot_protocol::message::ToolResultContent::text(format!(
                "已在后台跑起来（id {id}）：{}\n\
                 它结束时你会收到一条通知，里面有退出码和输出。现在不要等它、不要轮询、\
                 不要 sleep：结束本轮回复，或者去做别的独立的事。用户在后台任务面板里看得到它，\
                 也能自己停掉。",
                parsed.command.trim()
            )),
            ui_payload: None,
            side_messages: Vec::new(),
        },
        Err(e) => ToolOutcome::failed(e),
    }
}

/// 把长期服务交给终端面板。
///
/// 不能走 `ctx.proc`：那条路收尾时会清掉整个进程组（见 riot-runtime 的
/// proc），dev server 活不过这一次调用。而模型为了让它活下来只能 `setsid`
/// 逃出去 —— 那就成了谁都管不着的幽灵进程。放进终端面板，用户看得见、
/// 能 Ctrl-C，模型能读能停。
async fn spawn_service(parsed: &Input, ctx: &ToolContext) -> ToolOutcome {
    let title = parsed
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map_or_else(|| clamp_chars(parsed.command.trim(), 30), str::to_owned);

    match ctx.terminal.spawn(&parsed.command, &title).await {
        Ok(id) => ToolOutcome::Ok {
            model_content: riot_protocol::message::ToolResultContent::text(format!(
                "已在终端 {id} 起了：{}\n\
                 它在用户的终端面板里跑着（用户能看到、也能自己停）。\
                 用 TerminalOutput(id={id}) 读输出，TerminalKill(id={id}) 停掉。\n\
                 服务通常要几秒才就绪，别立刻去读。",
                parsed.command.trim()
            )),
            ui_payload: None,
            side_messages: Vec::new(),
        },
        Err(e) => ToolOutcome::failed(e.0),
    }
}

fn schema_hint(e: &serde_json::Error) -> String {
    let raw = e.to_string();
    if raw.contains("missing field `command`") {
        return "缺少必需参数 `command`。请提供要执行的 shell 命令。".to_owned();
    }
    if raw.contains("unknown field") {
        return format!(
            "Bash 只接受 `command`、`description`、`timeout_ms`、`background`、\
             `run_in_background`、`sandbox`、`capture_stdout_as` 这几个参数。（{raw}）"
        );
    }
    format!("参数格式不对：{raw}。请检查参数类型。")
}
