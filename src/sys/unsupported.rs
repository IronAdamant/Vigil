//! Platforms Vigil does not support: everything but macOS and 64-bit
//! Windows. Linux is left to forks (SPEC.md section 14). Every call fails or reports nothing in a way the caller
//! turns into an error naming the platform; nothing is read as "no
//! processes".

use super::{Fd, ProcInfo, Program, Usage};
use std::io;
use std::time::Duration;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "vigil cannot read processes on {}; it supports macOS and 64-bit Windows only",
            std::env::consts::OS
        ),
    )
}

pub fn my_uid() -> u32 {
    0
}

pub fn all_pids() -> io::Result<Vec<i32>> {
    Err(unsupported())
}

pub fn info(_pid: i32) -> Option<ProcInfo> {
    None
}

pub fn program(_pid: i32) -> Option<Program> {
    None
}

pub fn usage(_pid: i32) -> Option<Usage> {
    None
}

pub fn fds(_pid: i32) -> Option<Vec<Fd>> {
    None
}

pub fn cwd(_pid: i32) -> Option<String> {
    None
}

pub fn argv(_pid: i32) -> Option<Vec<String>> {
    None
}

pub fn env_var(_pid: i32, _name: &str) -> Option<String> {
    None
}

pub fn alive(_pid: i32) -> bool {
    false
}

pub fn signal_group(_pgid: i32, _sig: i32) -> io::Result<()> {
    Err(unsupported())
}

pub fn signal(_pid: i32, _sig: i32) -> io::Result<()> {
    Err(unsupported())
}

pub fn wait_exits(_pids: &[i32], timeout: Duration) -> Vec<i32> {
    std::thread::sleep(timeout);
    Vec::new()
}
