/// 暴露给前端的命令。
///
/// `[约束]` 这里列出的每一个都必须同时出现在 `capabilities/default.json`
/// 的 `permissions` 里（形式是 `allow-<kebab-case>`），否则前端调用会被
/// ACL 拒绝，报 `<name> not allowed. Command not found`。
///
/// 两处都要改是刻意的：声明"存在"和授予"可用"是两件事。代价是加命令时
/// 容易漏掉一处 —— 所以 `src-tauri/tests/acl.rs` 盯着这两份清单是否一致。
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
const COMMANDS: &[&str] = &[
    "subscribe_session",
    "send_turn",
    "regenerate_turn",
    "resend_turn",
    "edit_message",
    "delete_message",
    "restore_preview",
    "restore_checkpoint",
    "redo_checkpoint",
    "fork_session",
    "fork_preview",
    "worktree_status",
    "orphan_worktrees",
    "discard_orphan_worktree",
    "interrupt",
    "respond_permission",
    "set_permission_mode",
    "set_session_planning",
    "get_config",
    "app_version",
    "set_appearance",
    "check_update",
    "update_download",
    "update_install",
    "native_labels",
    "notify",
    "set_config",
    "set_api_key",
    "env_vars_list",
    "env_var_set",
    "env_var_set_scope",
    "env_groups_list",
    "env_group_set",
    "secrets_list",
    "secrets_reveal",
    "secrets_remove",
    "secrets_set_scope",
    "secrets_promote",
    "add_project",
    "create_session",
    "probe_dirs",
    "path_exists",
    "open_local_path",
    "list_sessions",
    "get_history",
    "delete_session",
    "rename_session",
    "remove_project",
    "test_connection",
    "test_search_backend",
    "list_models",
    "set_session_sampling",
    "detect_venvs",
    "set_session_python_venv",
    "set_session_system_prompt",
    "set_session_thinking",
    "set_session_model",
    "set_session_multitask",
    "turn_nudge",
    "browser_open",
    "browser_close",
    "browser_navigate",
    "browser_history",
    "browser_reload",
    "browser_state",
    "browser_new_tab",
    "browser_close_tab",
    "browser_select_tab",
    "browser_watch_tabs",
    "browser_resize",
    "browser_input",
    "browser_selection",
    "browser_pick",
    "browser_pick_hover",
    "browser_pick_clear",
    "browser_scope_list",
    "browser_scope_revoke",
    "term_open",
    "term_write",
    "term_resize",
    "term_close",
    "term_list",
    "term_attach",
    "term_share",
    "term_busy",
    "read_image",
    "read_file_bytes",
    "write_file_text",
    "clipboard_paths",
    "mcp_status",
    "mcp_restart",
    "mcp_export_json",
    "mcp_import_json",
    "skills_list",
    "sandbox_status",
    "sandbox_install",
    "sandbox_uninstall",
    "plugins_status",
    "plugins_market",
    "plugins_prepare",
    "plugins_commit",
    "plugins_discard",
    "plugins_set_enabled",
    "plugins_uninstall",
    "plugins_update",
    "plugins_set_marketplaces",
    "queue_list",
    "queue_remove",
    "queue_take",
    "task_cancel",
    "task_history",
    "session_compact",
    "session_changes",
    "apply_patch",
    "widget_fetch",
    "apps_list",
    "app_create",
    "app_get",
    "app_update",
    "app_delete",
    "app_storage_get",
    "app_storage_set",
    "app_snapshot",
    "app_versions",
    "app_versions_name",
    "app_restore",
    "app_frame_token",
    "app_server_status",
    "app_server_start",
    "app_server_stop",
    "app_export",
    "app_import",
    "app_permissions",
    "app_permission_set",
    "app_allow_domain",
    "app_server_scope",
    "app_perm_news",
    "app_perm_ack",
    "app_trust",
    "app_opened",
    "app_updates",
    "app_activity",
    "app_server_log",
    "app_cover",
    "app_usage",
    "app_cover_set",
    "app_log_clear",
    "app_storage_clear",
    "app_running",
    "app_ai_complete",
    "app_use",
    "app_file_read",
    "app_file_write",
    "app_menubar_set",
    "session_git_changes",
    "session_context_breakdown",
    "slash_commands",
    "slash_expand",
    "hooks_list",
    "memory_list",
    "memory_save",
    "memory_delete",
    "project_trust_status",
    "project_trust_set",
    "toolchain_check",
    "crash_latest",
    "cli_status",
    "test_vision",
    "cli_install",
    "global_agents_read",
    "global_agents_write",
    "search_files",
    "list_dir",
    "schedule_list",
    "schedule_create",
    "schedule_set_enabled",
    "schedule_update",
    "schedule_delete",
    "schedule_run_now",
    "schedule_missed",
    "schedule_ack_missed",
    "remote_status",
    "remote_rotate_token",
    "browse_dirs",
];

fn main() {
    // 无界面构建（riot-server）没有 Tauri：不嵌 manifest、不生成 ACL，
    // 也没有 comctl32 要延迟加载。
    #[cfg(feature = "desktop")]
    desktop();
}

#[cfg(feature = "desktop")]
fn desktop() {
    // Windows 上延迟加载 comctl32，否则测试二进制根本启动不了。
    //
    // [约束] tauri 栈（tauri-runtime-wry 的对话框、muda）导入 comctl32.dll
    // 的 TaskDialogIndirect。该符号只在 Common-Controls v6 有，而加载器只对
    // manifest 里声明了 v6 依赖的二进制解析 v6：正式 app 的 manifest 由下面
    // 的 tauri-build 嵌入，没事；但 cargo 不给测试二进制任何 manifest ——
    // 加载器退回 v5，进程死于 STATUS_ENTRYPOINT_NOT_FOUND(0xc0000139)，
    // 一个测试都跑不到。/DELAYLOAD 把解析推迟到首次调用：测试不碰 UI，
    // 永远不会解析；app 真弹对话框时 manifest 早已激活 v6，行为不变。
    //
    // [约束] 必须用无后缀的 rustc-link-arg：rustc-link-arg-tests 只覆盖
    // tests/ 下的集成测试，摸不到 lib 单元测试二进制（cargo#10937），
    // 而挂的恰恰是它。MSVC 专属语法，按 target 门控，别的平台一个字不发。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/DELAYLOAD:comctl32.dll");
        println!("cargo:rustc-link-arg=delayimp.lib");
    }

    // 显式声明命令白名单。
    //
    // [约束] 不这么做的话，注册在 invoke_handler 里的自定义命令**默认对所有
    // window/webview 开放**，不受 capability 约束。对一个能执行任意命令的
    // agent 应用，这意味着将来加一个 OAuth window 或 devtools window，
    // 它自动拥有全部命令权限。
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri-build 失败");
}
