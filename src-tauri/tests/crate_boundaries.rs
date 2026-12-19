//! 进程边界的守护：宿主不链接内核逻辑（见 ARCHITECTURE.md §2.2、§3.1）。
//!
//! 宿主要的内核能力走 RPC，两边共用的磁盘格式进 `riot-config`。这条规矩
//! 不靠编译器保证 —— 往 Cargo.toml 里加一行 `riot-kernel` 照样能编、功能
//! 照样对，只是内核逻辑悄悄回到了宿主进程。所以在这里盯着清单。
//!
//! 豁免理由：读的是仓库里的 Cargo.toml，不是被测代码的文件系统。
#![allow(clippy::disallowed_methods)]

use std::path::Path;

/// 一个 Cargo.toml 的 `[dependencies]` 段里列了哪些包（不含 dev / build）。
fn normal_deps(manifest: &Path) -> Vec<String> {
    let raw = std::fs::read_to_string(manifest).expect("读 Cargo.toml");
    let mut in_deps = false;
    let mut out = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            // `[dependencies]` 和按平台的 `[target.'cfg(..)'.dependencies]` 都算。
            in_deps = t == "[dependencies]" || (t.starts_with("[target.") && t.ends_with(".dependencies]"));
            continue;
        }
        if !in_deps || t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some((name, _)) = t.split_once('=') {
            // `riot-kernel.workspace = true` 和 `riot-kernel = { ... }` 两种写法。
            let name = name.trim();
            let name = name.split_once('.').map_or(name, |(n, _)| n);
            out.push(name.trim().to_owned());
        }
    }
    out
}

fn check(manifest: &str, forbidden: &[&str], why: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("仓库根");
    let deps = normal_deps(&root.join(manifest));
    assert!(!deps.is_empty(), "{manifest} 一个依赖都没读到，解析坏了");
    for f in forbidden {
        assert!(!deps.iter().any(|d| d == f), "{manifest} 不该依赖 {f}：{why}");
    }
}

#[test]
fn 宿主不链接内核逻辑() {
    check(
        "src-tauri/Cargo.toml",
        &["riot-kernel", "riot-core", "riot-providers", "riot-mcp"],
        "内核能力走 RPC（kernel/client.rs），共享的磁盘格式放 riot-config",
    );
}

#[test]
fn 配置crate保持轻() {
    check(
        "crates/riot-config/Cargo.toml",
        &["riot-kernel", "riot-core", "riot-providers", "riot-mcp", "riot-tools"],
        "它只管文件格式；要共享的数据结构放 riot-protocol",
    );
}
