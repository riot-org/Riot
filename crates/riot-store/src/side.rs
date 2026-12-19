//! 会话目录里 transcript 旁边的旁路文件：检查点切片目录和文件基线。
//!
//! 写它们的是内核（`riot_kernel::checkpoint` / `riot_kernel::changes`），
//! 但删会话时宿主也要清（内核不在时宿主自己删），所以「文件叫什么、
//! 放在哪」定在这里，两边共用一份。

use std::path::{Path, PathBuf};

/// 单个文件超过这个体积就不进切片。回退不是备份工具，大文件 / 二进制
/// 留给用户自己处理，但必须标出来，不能假装回退成功。
///
/// 宿主分叉 worktree 时带未跟踪文件也按这条线（同一种"太大就不带"）。
pub const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;

/// 一个会话的检查点目录。
pub fn checkpoints_dir(sessions_dir: &Path, id: &str) -> PathBuf {
    sessions_dir.join(format!("{id}.checkpoints"))
}

/// 一个会话的文件基线（改动面板的"改之前"）。
pub fn baselines_path(sessions_dir: &Path, id: &str) -> PathBuf {
    sessions_dir.join(format!("{id}.baselines.json"))
}

/// 删整个检查点目录。不存在不算错。
pub fn remove_checkpoints(dir: &Path) {
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, path = %dir.display(), "检查点目录没删干净");
    }
}

/// 删基线文件。不存在不算错。
pub fn remove_baselines(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, path = %path.display(), "基线文件没删掉");
    }
}
