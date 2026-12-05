//! zrsh — POSIX.1-2024 shell (first execution slice).

pub mod ast;
pub mod bytes;
mod editor;
pub mod exec;
pub mod parser;

pub use ast::{Program, Stmt};
pub use exec::{Flow, FlowKind, Options, Profile, Shell};
pub use parser::parse;
