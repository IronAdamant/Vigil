//! Vigil: a tool and monitor for the main agent. See SPEC.md.
//!
//! Vigil watches the process groups agents start, measures whether they are
//! doing anything, and tells the main agent when one needs a decision. The
//! agent decides; Vigil executes the kill it asks for, announced and proven.
pub mod activity;
pub mod cli;
pub mod compact;
pub mod detect;
mod detect_cannot;
mod detect_session;
pub mod evidence;
pub mod hook;
mod hook_agy;
mod hook_detach;
mod hook_subagent;
mod hook_tool;
pub mod json;
pub mod kill;
pub mod legatus_groups;
pub mod mcp;
pub mod model;
mod model_session;
pub mod ops;
mod ops_decide;
mod ops_stale;
pub mod paths;
pub mod poll;
pub mod procs;
pub mod ready;
pub mod root;
pub mod scan;
pub mod shell;
mod shell_ps;
mod shell_ps_wait;
pub mod store;
pub mod sys;
pub mod tools;
pub mod velum;
pub mod watch;
