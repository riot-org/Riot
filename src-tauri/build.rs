/// 暴露给前端的命令：读 `src/command_table.rs`（lib.rs 也 include 同一份）。
///
/// 这里只要名字。lib.rs 那边同一个文件由过程宏读，生成处理函数注册和远程
/// 分发；两边看到的是同一份清单。
macro_rules! command_table {
    (shared { $($s:ident),* $(,)? } desktop { $($d:ident),* $(,)? }) => {
        #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
        const COMMANDS: &[&str] = &[$(stringify!($s),)* $(stringify!($d),)*];
    };
}
include!("src/command_table.rs");

/// 内容变了才写。tauri-build 和 cargo 都按修改时间判断要不要重跑，每次都写
/// 会让每一次构建都从头来。
#[cfg(feature = "desktop")]
// 豁免理由：构建脚本写的是仓库里的生成物，不是被测代码的文件系统。
#[allow(clippy::disallowed_methods)]
fn write_if_changed(path: &std::path::Path, text: &str) {
    if std::fs::read_to_string(path).ok().as_deref() == Some(text) {
        return;
    }
    std::fs::write(path, text).unwrap_or_else(|e| panic!("写不了 {}：{e}", path.display()));
}

// 由命令表生成的两个文件（ACL 权限集、前端命令名类型）。tests/acl.rs 也
// include 这一份，比对版本库里的文件是不是最新的。
include!("command_gen.rs");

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
    println!("cargo:rerun-if-changed=src/command_table.rs");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    write_if_changed(&root.join("permissions/commands.toml"), &permission_set(COMMANDS));
    write_if_changed(&root.join("../src/bridge/commands.ts"), &ts_commands(COMMANDS));

    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri-build 失败");
}
