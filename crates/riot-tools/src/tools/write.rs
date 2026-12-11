//! Write 工具。
//!
//! 覆盖或创建一个文件。
//!
//! `[约束]` 覆盖已存在的文件同样要走先读后写协议。这一点容易被认为
//! 多余 —— "反正是全量覆盖,读不读有什么关系" —— 但要防的恰恰是全量
//! 覆盖:模型基于半小时前的印象重写整个文件,把这期间用户的改动、
//! 以及它自己前几步的改动一起抹掉。

use std::path::PathBuf;

use async_trait::async_trait;
use riot_protocol::message::ToolResultContent;
use riot_protocol::permission::{PermissionContext, PermissionResult};
use riot_protocol::text::UiText;
use riot_protocol::tool::{
    FileState, FileView, PromptContext, Tool, ToolContext, ToolOutcome, UiPayload, ValidationError,
};
use riot_protocol::ui_text;
use serde::Deserialize;

use super::names::{BASH, EDIT, GLOB, GREP, READ, WRITE};
use super::path;
use super::precondition::{check_fresh, verify_unchanged};
use super::text::{self, Newline};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Input {
    /// Path of the file to write. May be relative to the working directory.
    path: String,
    /// The complete content of the file. Replaces whatever was there before.
    content: String,
    /// Set true to replace `${env:NAME}` in `content` with stored secrets
    /// (saved with `save_as`, or set in Settings → Environment Variables) when
    /// writing, e.g. a `.env` file. Without it `${env:…}` is written literally.
    /// The user confirms, and each secret's scope must allow this file.
    #[serde(default)]
    expand_secrets: bool,
}

/// 打开了 `expand_secrets` 时 content 里引用的名字。
fn secret_names(input: &serde_json::Value, field: &str) -> Vec<String> {
    if input.get("expand_secrets").and_then(|v| v.as_bool()) != Some(true) {
        return Vec::new();
    }
    crate::secrets::names_in(input.get(field).and_then(|v| v.as_str()).unwrap_or(""))
}

pub struct Write;

#[async_trait]
impl Tool for Write {
    fn name(&self) -> &'static str {
        WRITE
    }

    fn input_schema(&self) -> schemars::Schema {
        schemars::schema_for!(Input)
    }

    fn prompt(&self, _ctx: &PromptContext) -> String {
        format!(
            "Writes a file to disk. The content you provide replaces the whole file.\n\
             \n\
             Usage:\n\
             - You MUST have read an existing file with {READ} earlier in this session \
             before overwriting it. The call is rejected otherwise, and it is also \
             rejected if the file changed on disk since that read.\n\
             - Creating a file that does not exist yet needs no prior {READ}.\n\
             - Pass the complete final content. There is no append mode and no partial write.\n\
             - Match the surrounding conventions: indentation, line endings, and whether \
             the file ends with a newline.\n\
             \n\
             ### When to Use\n\
             \n\
             1. Creating a file that does not exist yet.\n\
             2. Rewriting a file you have just read in full, where most lines change.\n\
             3. Regenerating a file whose entire content is derived from one source \
             (a lockfile, a generated client, a fixture).\n\
             \n\
             ### When NOT to Use\n\
             \n\
             1. Changing part of a file — use {EDIT}. A full overwrite silently drops \
             anything that was not in your context: an edit made by the user while you \
             were working, a section past the {READ} line limit, or a change you yourself \
             made earlier in this session.\n\
             2. Writing a file you have only seen through {GREP} or {GLOB} output. Those \
             return matching lines and paths, not file contents. Read it first or use {EDIT}.\n\
             3. Writing a file longer than one {READ} call returned. You have not seen all \
             of it. Either use {EDIT}, or read the remaining ranges with `offset` first.\n\
             4. NEVER proactively create documentation, README, or example files. Create \
             them only when the user asks for them.\n\
             5. Creating a scratch file to feed a shell command — pipe into {BASH} instead \
             and leave no artifact behind.\n\
             6. Reverting your own change: re-{EDIT} the specific lines rather than \
             rewriting the file from memory.\n\
             \n\
             <good-example>\n\
             {READ}(path: \"src/config.rs\")   → 240 lines, whole file returned\n\
             {WRITE}(path: \"src/config.rs\", content: <complete rewritten file>)\n\
             </good-example>\n\
             <reasoning>\n\
             The file was read in full in this session, so the overwrite cannot drop \
             content you never saw.\n\
             </reasoning>\n\
             \n\
             <bad-example>\n\
             {GREP}(pattern: \"timeout_ms\", path: \"src/config.rs\")   → 3 matching lines\n\
             {WRITE}(path: \"src/config.rs\", content: <file rebuilt from those 3 lines>)\n\
             </bad-example>\n\
             <reasoning>\n\
             {GREP} shows matches, not the file. Everything that did not match is deleted, \
             and nothing reports the loss. {EDIT} the three lines instead.\n\
             </reasoning>\n\
             \n\
             <bad-example>\n\
             {WRITE}(path: \"src/auth.rs\", content: <900 lines, one of them changed>)\n\
             </bad-example>\n\
             <reasoning>\n\
             A one-line change is an {EDIT}. Re-emitting the file burns output tokens and \
             risks reintroducing an older version of the other 899 lines.\n\
             </reasoning>"
        )
    }

    fn describe(&self, input: &serde_json::Value) -> UiText {
        match input.get("path").and_then(|v| v.as_str()) {
            Some(p) => ui_text!("tools.write.file", path = p),
            None => ui_text!("tools.write.any"),
        }
    }

    fn is_read_only(&self, _input: &serde_json::Value) -> bool {
        false
    }

    fn is_concurrency_safe(&self, _input: &serde_json::Value) -> bool {
        false
    }

    fn target_path(&self, input: &serde_json::Value) -> Option<PathBuf> {
        input
            .get("path")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
    }

    fn check_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &PermissionContext,
    ) -> PermissionResult {
        let names = secret_names(input, "content");
        if names.is_empty() {
            return PermissionResult::Passthrough;
        }
        let path = input.get("path").and_then(|v| v.as_str()).unwrap_or_default();
        if let Some(deny) = crate::secrets::path_denied(self.name(), path, ctx) {
            return deny;
        }
        crate::secrets::consent(
            &names,
            "file",
            ui_text!("tools.ask.secret.file", names = names.join(", "), path = path),
            ctx,
            true,
        )
        .unwrap_or(PermissionResult::Passthrough)
    }

    async fn validate_input(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<(), ValidationError> {
        let parsed: Input = serde_json::from_value(input.clone())
            .map_err(|e| ValidationError::rejected(schema_hint(&e)))?;

        // must_exist = false：新文件也要过围栏
        let resolved = path::resolve(&parsed.path, ctx, false)
            .await
            .map_err(|e| ValidationError::rejected(e.for_model()))?;

        // 文件已存在才需要先读后写
        if ctx.fs.metadata(&resolved).await.is_ok() {
            check_fresh(&resolved, ctx)
                .await
                .map_err(|s| ValidationError::rejected(s.for_model(&parsed.path)))?;
        }

        let names = secret_names(input, "content");
        if !names.is_empty() {
            let dest = riot_protocol::secret::Destination::File(resolved.to_string_lossy().into_owned());
            crate::secrets::precheck(ctx, &names, &dest)
                .await
                .map_err(ValidationError::rejected)?;
        }

        Ok(())
    }

    async fn call(&self, input: serde_json::Value, ctx: ToolContext) -> ToolOutcome {
        let parsed: Input = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::failed(schema_hint(&e)),
        };

        let resolved = match path::resolve(&parsed.path, &ctx, false).await {
            Ok(p) => p,
            Err(e) => return ToolOutcome::failed(e.for_model()),
        };

        if let Some(msg) = path::detour_risk(&parsed.path, &resolved, &ctx.cwd, false) {
            return ToolOutcome::failed(msg);
        }

        let existing = ctx.fs.metadata(&resolved).await.ok();
        let created = existing.is_none();

        // 覆盖之前的样子。新建时是 None —— 会话改动视图靠它区分"新增文件"
        // 和"改了文件"。
        let mut before: Option<String> = None;

        // 已存在的文件：复查先读后写 + TOCTOU
        let (newline, bom) = if existing.is_some() {
            let state = match check_fresh(&resolved, &ctx).await {
                Ok(s) => s,
                Err(stale) => return ToolOutcome::failed(stale.for_model(&parsed.path)),
            };

            if let Err(msg) = verify_unchanged(&resolved, &state.content, &ctx).await {
                return ToolOutcome::failed(msg);
            }
            before = Some(state.content.clone());

            // 保持原文件的换行风格和 BOM。用户的文件是 CRLF 的话，
            // 全量覆盖成 LF 会让整个文件进 diff。
            match ctx.fs.read(&resolved).await.map(|b| text::decode(&b)) {
                Ok(Ok(f)) => (f.newline, f.bom),
                // 原来是二进制，现在要写文本 —— 用平台默认风格
                _ => (Newline::Lf, false),
            }
        } else {
            (Newline::Lf, false)
        };

        // `expand_secrets`：盘上是真值，模型的入参、transcript、回执里只有引用。
        // 读回来时出口遮蔽会把值换成占位符。
        let mut used = Vec::new();
        let content = if parsed.expand_secrets {
            let dest = riot_protocol::secret::Destination::File(resolved.to_string_lossy().into_owned());
            match crate::secrets::expand(&ctx, &parsed.content, Some(&dest), &mut used).await {
                Ok(c) => c,
                Err(hint) => return ToolOutcome::failed(hint),
            }
        } else {
            parsed.content.clone()
        };
        let bytes = text::encode(&content, newline, bom);
        let len = bytes.len() as u64;

        if let Err(e) = ctx.fs.write(&resolved, &bytes).await {
            return ToolOutcome::failed(write_hint(&parsed.path, &e, created));
        }

        let mtime_ms = ctx
            .fs
            .metadata(&resolved)
            .await
            .map(|m| m.mtime_ms)
            .unwrap_or(0);

        ctx.file_state.note_baseline(resolved.clone(), before);

        // 写完就是最新状态，直接进缓存 —— 否则模型写完还得再 Read
        // 一次才能 Edit，白白多一轮。
        ctx.file_state.put(
            resolved.clone(),
            FileState {
                content: content.clone(),
                mtime_ms,
                view: FileView::Full,
            },
        );

        // `[约束]` 「已创建」这个开头前端认（ProcessFold 的 WRITE_CREATED，
        // 过程组摘要据此分「创建 / 编辑」），改措辞两边一起改。
        let verb = if created { "创建" } else { "覆盖" };
        ToolOutcome::Ok {
            model_content: ToolResultContent::text(format!(
                "已{verb} {}（{} 行）。",
                parsed.path,
                text::line_count(&parsed.content)
            )),
            ui_payload: Some(UiPayload::FileWrite {
                path: resolved,
                bytes: len,
                created,
            }),
            side_messages: Vec::new(),
        }
    }
}

fn schema_hint(e: &serde_json::Error) -> String {
    let raw = e.to_string();
    if raw.contains("missing field `path`") {
        return "缺少必需参数 `path`。请提供要写入的文件路径。".to_owned();
    }
    if raw.contains("missing field `content`") {
        return "缺少必需参数 `content`。请提供文件的完整内容。".to_owned();
    }
    format!("参数格式不对：{raw}。")
}

fn write_hint(path: &str, e: &std::io::Error, created: bool) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => format!("没有写入 {path} 的权限。"),
        std::io::ErrorKind::NotFound if created => {
            format!("{path} 的上级目录不存在。请先创建目录，或者检查路径是否正确。")
        }
        _ => format!("写入 {path} 失败：{e}"),
    }
}
