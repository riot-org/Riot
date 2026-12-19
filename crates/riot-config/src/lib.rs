//! 宿主和内核共用的磁盘配置。
//!
//! 设置归宿主（ARCHITECTURE.md §2.2）：设置页、信任提示、插件安装都在宿主
//! 进程里直接读写这些文件；内核每轮现读同一批文件。两个进程都要懂同一份
//! 格式，所以格式放在这个两边都链接的小 crate 里，而不是让宿主去链接整个
//! 内核。
//!
//! 内核把这些模块原样 re-export（`riot_kernel::config` 等旧路径照常可用），
//! 内核内部的 `crate::config::…` 写法不用改。

pub mod auto_memory;
pub mod config;
pub mod frontmatter;
pub mod hooks;
pub mod plugins;
pub mod skills;
pub mod slash;
pub mod trust;
