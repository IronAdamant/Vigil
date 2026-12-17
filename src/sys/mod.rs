//! The only OS calls in Vigil. Every other module is plain std.
//!
//! macOS, Linux and 64-bit Windows are implemented (SPEC.md section 14).
//! Other platforms compile against [`unsupported`], whose calls return an
//! error that names the platform, so a caller always reports it instead of
//! reading it as "no processes".

pub mod procfs;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(all(windows, target_pointer_width = "64"))]
mod windows;
#[cfg(all(windows, target_pointer_width = "64"))]
pub use windows::*;

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_pointer_width = "64")
)))]
mod unsupported;
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_pointer_width = "64")
)))]
pub use unsupported::*;

/// One process, as listed by the OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub uid: u32,
    /// Start time, microseconds since the Unix epoch. With `pid` it is the
    /// identity on macOS and Windows.
    pub start_us: u64,
    /// Stable process identity token across wall-clock steps: on Linux built
    /// from `boot_id` and monotonic `/proc/<pid>/stat` field 22 (`starttime`);
    /// on macOS and Windows equal to `start_us` (or 0 in synthetic structs).
    pub start_id: u64,
    /// Short command name (at most 16 bytes on macOS).
    pub comm: String,
    /// True for a zombie: exited, not yet reaped by its parent.
    pub zombie: bool,
    /// True for a stopped process (SIGSTOP, SIGTSTP, ctrl-Z): it runs again
    /// only after SIGCONT.
    pub stopped: bool,
}

impl ProcInfo {
    /// Stable start token for identity comparisons (immune to wall-clock steps).
    pub fn identity(&self) -> u64 {
        if self.start_id != 0 {
            self.start_id
        } else {
            self.start_us
        }
    }
}

/// Cumulative counters for one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    /// User plus system CPU time, nanoseconds, including reaped children.
    pub cpu_ns: u64,
    /// Bytes read from and written to storage, including reaped children
    /// where the OS counts them.
    pub disk_bytes: u64,
}

/// One open file descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fd {
    File {
        fd: i32,
        path: String,
        /// Opened for writing.
        write: bool,
        size: u64,
        /// The file has no names left (deleted while open).
        unlinked: bool,
    },
    Socket {
        fd: i32,
        /// A TCP socket in the LISTEN state.
        listen: bool,
        /// A TCP connection with a peer (any state but LISTEN and CLOSED).
        connected: bool,
        local_port: u16,
        remote_port: u16,
    },
    Pipe {
        fd: i32,
    },
    Other {
        fd: i32,
    },
}

impl Fd {
    pub fn number(&self) -> i32 {
        match self {
            Fd::File { fd, .. } | Fd::Socket { fd, .. } | Fd::Pipe { fd } | Fd::Other { fd } => *fd,
        }
    }
}

/// The program file a process runs, as the kernel holds it: the file
/// itself, not whatever has its name now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// The name it had when the process started (kept after a delete or a
    /// replace).
    pub path: String,
    pub dev: u64,
    pub ino: u64,
    /// Names the file has left: 0 once it was deleted, or replaced by a
    /// rename over it (a reinstall).
    pub links: u32,
}

pub const SIGTERM: i32 = 15;
pub const SIGKILL: i32 = 9;
