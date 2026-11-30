//! zrsh — POSIX.1-2024 shell (skeleton).

pub mod ast;
pub mod parser;

pub use parser::parse;
pub use ast::{Program, Stmt};
