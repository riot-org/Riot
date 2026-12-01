//! Bash 命令分析。
//!
//! 见 ARCHITECTURE.md §9.3、§9.4

pub mod ast;
pub mod decide;
pub mod delegation;
pub mod effects;
pub mod readonly;
pub mod scratch;
pub mod write_targets;

pub use ast::{Analysis, ComplexReason, Complexity, SubCommand, analyze};
pub use decide::{decide, in_planning};
pub use delegation::escapes_sandbox;
pub use effects::{FileOp, file_effects};
pub use readonly::is_read_only;

#[cfg(test)]
mod tests;
