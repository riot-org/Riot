//! 应用界面里的 `riot.files`：系统的文件对话框，用户选哪个给哪个
//! （docs/APPS.md §4.2）。
//!
//! 对话框由 Riot 自己的界面弹（桌面版是系统对话框，网页版是浏览器的文件
//! 选择），应用拿到的只有用户选中那个文件的**名字和内容**，拿不到路径，也
//! 没有办法自己指定读哪里、写哪里。这里是桌面版落盘的那一半：界面把对话框
//! 选出来的路径交过来，宿主读 / 写。
//!
//! `[约束]` 路径只能来自对话框。这两个命令不开放给远程（网页版走浏览器自己
//! 的文件选择，不经宿主）—— 不然连得上远程端口的人就能借它读写宿主机上的
//! 任意文件。应用自己发不出路径：沙箱页的桥接只转发过滤条件和建议的文件名。

// 读写用户选的文件是真实文件操作；调用方都放在 spawn_blocking 里。
#![allow(clippy::disallowed_methods)]

use std::path::Path;

use riot_protocol::{UiError, ui_error};

/// 一个文件最多多大（读和写都是）。应用处理的是表格、文档、图片，不是数据集；
/// 内容还要过一遍界面和沙箱页之间的消息通道。
pub const MAX_BYTES: u64 = 20 * 1024 * 1024;

fn name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// 读用户在对话框里选中的文件。
pub fn read(root: &Path, id: &str, path: &Path) -> Result<Vec<u8>, UiError> {
    crate::app_perms::check_use(root, id, "files")?;
    let meta = std::fs::metadata(path).map_err(|e| ui_error!("host.file.readFailed"; e))?;
    if !meta.is_file() {
        return Err(ui_error!("host.file.notFile"));
    }
    if meta.len() > MAX_BYTES {
        return Err(ui_error!("host.apps.fileTooBig", mb = MAX_BYTES / (1024 * 1024)));
    }
    let bytes = std::fs::read(path).map_err(|e| ui_error!("host.file.readFailed"; e))?;
    crate::app_perms::record(root, id, "files", &name_of(path), "open");
    Ok(bytes)
}

/// 把应用给的内容写到用户在保存对话框里选的位置。
///
/// `[约束]` 写下去就等于交出执行权的位置（shell 启动脚本、SSH 配置、git 钩子、
/// agent 配置……）不写，判据和权限层拦 agent 写文件用的是同一份。位置是用户
/// 在对话框里点的，但文件名是应用建议的、内容是应用给的 —— 一个建议存成
/// `.zshrc` 的应用，不该靠用户多看一眼来挡。
pub fn write(root: &Path, id: &str, path: &Path, bytes: &[u8]) -> Result<(), UiError> {
    crate::app_perms::check_use(root, id, "files")?;
    if !path.is_absolute() {
        return Err(ui_error!("host.apps.fileBadTarget"; "not an absolute path"));
    }
    if bytes.len() as u64 > MAX_BYTES {
        return Err(ui_error!("host.apps.fileTooBig", mb = MAX_BYTES / (1024 * 1024)));
    }
    if riot_permissions::safety::write_target_risk(path, false).is_some() {
        return Err(ui_error!("host.apps.fileBadTarget"; name_of(path)));
    }
    std::fs::write(path, bytes).map_err(|e| ui_error!("host.apps.io"; e))?;
    crate::app_perms::record(root, id, "files", &name_of(path), "save");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(permissions: &str) -> (tempfile::TempDir, std::path::PathBuf, String) {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("apps");
        std::fs::create_dir_all(&root).expect("建");
        let a = crate::apps::create(&root, "x", "", "<p/>", vec![], "new").expect("建");
        std::fs::write(
            Path::new(&a.dir).join("app.json"),
            format!(r#"{{"name":"x","permissions":{permissions}}}"#),
        )
        .expect("写");
        (tmp, root, a.id)
    }

    #[test]
    fn 读写用户选的文件_记进活动记录() {
        let (t, root, id) = app(r#"{"files":{"reason":"导入持仓"}}"#);
        let picked = t.path().join("持仓.csv");
        std::fs::write(&picked, "code,qty\n600519,100\n").expect("写");
        assert_eq!(read(&root, &id, &picked).expect("读"), b"code,qty\n600519,100\n");

        let out = t.path().join("report.txt");
        write(&root, &id, &out, b"done").expect("写");
        assert_eq!(std::fs::read(&out).expect("读"), b"done");

        let acts = crate::app_perms::activity(&root, &id, 0, 10).expect("记录").items;
        let got: Vec<(&str, &str, &str)> =
            acts.iter().map(|a| (a.kind.as_str(), a.target.as_str(), a.detail.as_str())).collect();
        assert_eq!(got, vec![("files", "report.txt", "save"), ("files", "持仓.csv", "open")], "只记文件名");
    }

    /// 没声明的、被关掉的、还没确认的应用都用不了。
    #[test]
    fn 没有这项权限的应用读写不了() {
        let (t, root, id) = app("{}");
        let f = t.path().join("a.txt");
        std::fs::write(&f, "secret").expect("写");
        assert_eq!(read(&root, &id, &f).expect_err("没声明").key(), "host.apps.undeclaredPermission");
        assert_eq!(write(&root, &id, &f, b"x").expect_err("没声明").key(), "host.apps.undeclaredPermission");
        assert_eq!(std::fs::read(&f).expect("读"), b"secret", "没被改写");

        let (t, root, id) = app(r#"{"files":{}}"#);
        let f = t.path().join("a.txt");
        std::fs::write(&f, "secret").expect("写");
        crate::app_perms::set(&root, &id, "files", false).expect("关掉");
        assert_eq!(read(&root, &id, &f).expect_err("关了").key(), "host.apps.permissionOffKey");
        crate::app_perms::set(&root, &id, "files", true).expect("打开");
        crate::apps::edit_consent(&root, &id, |c| c.trusted = false).expect("当成导入的");
        assert_eq!(read(&root, &id, &f).expect_err("没确认").key(), "host.apps.untrusted");
    }

    #[test]
    fn 读写有大小上限_只读文件() {
        let (t, root, id) = app(r#"{"files":{}}"#);
        assert_eq!(read(&root, &id, t.path()).expect_err("目录").key(), "host.file.notFile");
        let big = t.path().join("big.bin");
        let f = std::fs::File::create(&big).expect("建");
        f.set_len(MAX_BYTES + 1).expect("撑大");
        assert_eq!(read(&root, &id, &big).expect_err("太大").key(), "host.apps.fileTooBig");
        let too_much = vec![0u8; MAX_BYTES as usize + 1];
        let out = t.path().join("out.bin");
        assert_eq!(write(&root, &id, &out, &too_much).expect_err("太大").key(), "host.apps.fileTooBig");
        assert!(!out.exists());
    }

    /// 写下去就等于交出执行权的位置不写 —— 哪怕是用户在对话框里点的。
    #[test]
    fn 不往执行面上写() {
        let (t, root, id) = app(r#"{"files":{}}"#);
        for bad in [".zshrc", ".ssh/authorized_keys", "proj/.git/hooks/pre-commit", "proj/.riot/hooks.json"] {
            let target = t.path().join(bad);
            std::fs::create_dir_all(target.parent().expect("父")).expect("建");
            let err = write(&root, &id, &target, b"x").expect_err(bad);
            assert_eq!(err.key(), "host.apps.fileBadTarget", "{bad}");
            assert!(!target.exists(), "{bad}");
        }
        assert_eq!(
            write(&root, &id, Path::new("relative.txt"), b"x").expect_err("相对路径").key(),
            "host.apps.fileBadTarget"
        );
    }
}
