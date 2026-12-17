//! Vigil: a tool and monitor for the main agent. See SPEC.md.
//!
//! Vigil watches the process groups agents start, measures whether they are
//! doing anything, and tells the main agent when one needs a decision. The
//! agent decides; Vigil executes the kill it asks for, announced and proven.
pub mod activity;
pub mod cli;
pub mod detect;
pub mod evidence;
pub mod hook;
pub mod json;
pub mod kill;
pub mod mcp;
pub mod model;
mod model_session;
pub mod ops;
pub mod paths;
pub mod poll;
pub mod procs;
pub mod ready;
pub mod scan;
pub mod shell;
mod shell_ps;
mod shell_ps_wait;
pub mod store;
pub mod sys;
pub mod tools;
pub mod watch;
