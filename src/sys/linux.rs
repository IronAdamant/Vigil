//! Linux: `/proc` for process metadata, CPU/disk counters, descriptors,
//! executable identity, command lines and environment; `/proc/net/tcp*` for
//! TCP sockets; `pidfd_open` + `poll` for exit wake-ups; and `killpg` /
//! `pidfd_send_signal` for signalling (SPEC.md section 14). Std only, no
//! `libc` crate.

use super::procfs::{self, FdTarget, TcpEntry};
use super::{Fd, ProcInfo, Program, Usage};
use std::collections::HashMap;
use std::ffi::{c_int, c_long, c_ulong, c_void};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

extern "C" {
    fn getuid() -> u32;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn killpg(pgrp: c_int, sig: c_int) -> c_int;
    fn sysconf(name: c_int) -> c_long;
    fn syscall(num: c_long, ...) -> c_long;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

const SC_CLK_TCK: c_int = 2;
const POLLIN: i16 = 0x0001;
const POLLERR: i16 = 0x0008;
const POLLHUP: i16 = 0x0010;
const POLLNVAL: i16 = 0x0020;

const EPERM: i32 = 1;
const ESRCH: i32 = 3;
const EINTR: i32 = 4;
const ENOSYS: i32 = 38;

// Unified Linux syscall numbers (Linux 5.1 / 5.3+) across standard arches.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "riscv32",
    target_arch = "powerpc64",
    target_arch = "s390x",
    target_arch = "loongarch64"
))]
const SYS_PIDFD_SEND_SIGNAL: c_long = 424;
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "riscv32",
    target_arch = "powerpc64",
    target_arch = "s390x",
    target_arch = "loongarch64"
)))]
const SYS_PIDFD_SEND_SIGNAL: c_long = -1;

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "riscv32",
    target_arch = "powerpc64",
    target_arch = "s390x",
    target_arch = "loongarch64"
))]
const SYS_PIDFD_OPEN: c_long = 434;
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "riscv32",
    target_arch = "powerpc64",
    target_arch = "s390x",
    target_arch = "loongarch64"
)))]
const SYS_PIDFD_OPEN: c_long = -1;

fn clk_tck() -> u64 {
    static HZ: OnceLock<u64> = OnceLock::new();
    *HZ.get_or_init(|| {
        // SAFETY: sysconf(_SC_CLK_TCK) takes a plain integer constant.
        let v = unsafe { sysconf(SC_CLK_TCK) };
        if v > 0 {
            v as u64
        } else {
            100
        }
    })
}

fn boot_time() -> u64 {
    static BTIME: OnceLock<u64> = OnceLock::new();
    *BTIME.get_or_init(|| {
        fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|t| procfs::parse_btime(&t))
            .unwrap_or(0)
    })
}

fn boot_id() -> &'static str {
    static BOOT_ID: OnceLock<String> = OnceLock::new();
    BOOT_ID
        .get_or_init(|| {
            fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        })
        .as_str()
}

/// This user's uid.
pub fn my_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { getuid() }
}

/// Every pid currently visible in `/proc`.
pub fn all_pids() -> io::Result<Vec<i32>> {
    let mut pids = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if let Some(pid) = name.to_str().and_then(procfs::parse_pid_name) {
            pids.push(pid);
        }
    }
    Ok(pids)
}

/// One process's identity and place in the tree. `None` if gone or unreadable.
pub fn info(pid: i32) -> Option<ProcInfo> {
    if pid <= 0 {
        return None;
    }
    let dir = format!("/proc/{pid}");
    let uid = fs::metadata(&dir).ok()?.uid();
    let text = fs::read_to_string(format!("{dir}/stat")).ok()?;
    let st = procfs::parse_stat(&text)?;
    Some(ProcInfo {
        pid: st.pid,
        ppid: st.ppid,
        pgid: st.pgid,
        uid,
        start_us: st.start_us(boot_time(), clk_tck()),
        start_id: procfs::start_id(boot_id(), st.starttime),
        comm: st.comm.clone(),
        zombie: st.is_zombie(),
        stopped: st.is_stopped(),
    })
}

/// The running executable behind `/proc/<pid>/exe`, even after deletion or
/// replacement by a reinstall.
pub fn program(pid: i32) -> Option<Program> {
    if pid <= 0 {
        return None;
    }
    let exe = format!("/proc/{pid}/exe");
    let target = fs::read_link(&exe).ok()?;
    let (path, _) = procfs::strip_deleted(&target.to_string_lossy());
    if path.is_empty() {
        return None;
    }
    let meta = fs::metadata(&exe).ok()?;
    Some(Program {
        path,
        dev: meta.dev(),
        ino: meta.ino(),
        links: meta.nlink() as u32,
    })
}

/// Cumulative CPU and disk I/O counters for one process.
pub fn usage(pid: i32) -> Option<Usage> {
    if pid <= 0 {
        return None;
    }
    let stat_text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let st = procfs::parse_stat(&stat_text)?;
    let disk_bytes = fs::read_to_string(format!("/proc/{pid}/io"))
        .ok()
        .map(|t| procfs::parse_io_bytes(&t))
        .unwrap_or(0);
    Some(Usage {
        cpu_ns: st.cpu_ns(clk_tck()),
        disk_bytes,
    })
}

fn load_tcp_table(pid: i32) -> HashMap<u64, TcpEntry> {
    let mut map = HashMap::new();
    for suffix in ["tcp", "tcp6"] {
        let per_pid = format!("/proc/{pid}/net/{suffix}");
        let text = fs::read_to_string(&per_pid)
            .or_else(|_| fs::read_to_string(format!("/proc/net/{suffix}")));
        if let Ok(t) = text {
            procfs::parse_proc_net_tcp(&t, &mut map);
        }
    }
    map
}

/// Open descriptors of `pid` from `/proc/<pid>/fd`, `/proc/<pid>/fdinfo`, and
/// `/proc/<pid>/net/tcp*`.
pub fn fds(pid: i32) -> Option<Vec<Fd>> {
    if pid <= 0 {
        return None;
    }
    let rd = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut tcp: Option<HashMap<u64, TcpEntry>> = None;
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(fd) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let entry_path = entry.path();
        let Ok(link) = fs::read_link(&entry_path) else {
            continue;
        };
        let target = link.to_string_lossy();
        match procfs::classify_fd_target(&target) {
            FdTarget::Pipe => out.push(Fd::Pipe { fd }),
            FdTarget::Socket(inode) => {
                let table = tcp.get_or_insert_with(|| load_tcp_table(pid));
                if let Some(s) = table.get(&inode) {
                    out.push(Fd::Socket {
                        fd,
                        listen: s.listen,
                        connected: s.connected,
                        local_port: s.local_port,
                        remote_port: s.remote_port,
                    });
                } else {
                    out.push(Fd::Other { fd });
                }
            }
            FdTarget::Path { path, deleted } => {
                let Ok(meta) = fs::metadata(&entry_path) else {
                    out.push(Fd::Other { fd });
                    continue;
                };
                if !meta.is_file() {
                    out.push(Fd::Other { fd });
                    continue;
                }
                let write = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}"))
                    .ok()
                    .is_some_and(|t| procfs::parse_fdinfo_writable(&t));
                out.push(Fd::File {
                    fd,
                    path,
                    write,
                    size: meta.len(),
                    unlinked: deleted || meta.nlink() == 0,
                });
            }
            FdTarget::Other => out.push(Fd::Other { fd }),
        }
    }
    Some(out)
}

/// The process's current working directory.
pub fn cwd(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let target = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    let (path, _) = procfs::strip_deleted(&target.to_string_lossy());
    (!path.is_empty()).then_some(path)
}

/// The process's argument vector from `/proc/<pid>/cmdline`.
pub fn argv(pid: i32) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    procfs::parse_cmdline(&bytes)
}

/// One environment variable of `pid` from `/proc/<pid>/environ`.
pub fn env_var(pid: i32, name: &str) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let bytes = fs::read(format!("/proc/{pid}/environ")).ok()?;
    procfs::parse_env_var(&bytes, name)
}

/// True if a process with this pid exists (ours or not).
pub fn alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks existence and permission only.
    let rc = unsafe { kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(EPERM)
}

/// Send `sig` to every process in process group `pgid`.
pub fn signal_group(pgid: i32, sig: i32) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal process group 0 or 1",
        ));
    }
    if info(std::process::id() as i32).is_some_and(|p| p.pgid == pgid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to signal own process group",
        ));
    }
    // SAFETY: killpg takes plain integers.
    if unsafe { killpg(pgid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_pidfd(pid: i32) -> io::Result<c_int> {
    if SYS_PIDFD_OPEN < 0 {
        return Err(io::Error::from_raw_os_error(ENOSYS));
    }
    // SAFETY: pidfd_open(pid, 0) takes two integer arguments and returns an fd or -1.
    let fd = unsafe { syscall(SYS_PIDFD_OPEN, pid as c_long, 0 as c_long) as c_int };
    if fd >= 0 {
        Ok(fd)
    } else {
        Err(io::Error::last_os_error())
    }
}

struct OwnedFd(c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: self.0 is a descriptor opened by this module.
            unsafe { close(self.0) };
        }
    }
}

/// Send `sig` to one process, preferring `pidfd_open` + `pidfd_send_signal`
/// (SPEC.md section 14) with a fallback to `kill(2)` on older kernels.
pub fn signal(pid: i32, sig: i32) -> io::Result<()> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal pid 0 or 1",
        ));
    }
    if SYS_PIDFD_SEND_SIGNAL >= 0 {
        match open_pidfd(pid) {
            Ok(raw) => {
                let fd = OwnedFd(raw);
                // SAFETY: pidfd_send_signal(pidfd, sig, NULL, 0) takes fd, signal, null info, 0 flags.
                let rc = unsafe {
                    syscall(
                        SYS_PIDFD_SEND_SIGNAL,
                        fd.0 as c_long,
                        sig as c_long,
                        std::ptr::null::<c_void>(),
                        0 as c_long,
                    )
                };
                if rc == 0 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ENOSYS) {
                    return Err(err);
                }
            }
            Err(e) if e.raw_os_error() == Some(ENOSYS) => {}
            Err(e) => return Err(e),
        }
    }
    // SAFETY: kill takes plain integers.
    if unsafe { kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn exited_now(pid: i32) -> bool {
    match info(pid) {
        Some(p) => p.zombie,
        None => !alive(pid),
    }
}

fn wait_exits_poll_fallback(pids: &[i32], timeout: Duration) -> Vec<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        let gone: Vec<i32> = pids.iter().copied().filter(|&p| exited_now(p)).collect();
        if !gone.is_empty() {
            return gone;
        }
        let now = Instant::now();
        if now >= deadline {
            return Vec::new();
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

/// Sleep until one of `pids` exits or `timeout` passes, using `pidfd_open` +
/// `poll(2)` (no polling loop on Linux 5.3+, with a safe fallback when
/// `pidfd_open` is unavailable).
pub fn wait_exits(pids: &[i32], timeout: Duration) -> Vec<i32> {
    if pids.is_empty() {
        std::thread::sleep(timeout);
        return Vec::new();
    }
    let mut gone = Vec::new();
    let mut owned: Vec<(i32, OwnedFd)> = Vec::new();
    let mut need_fallback = false;

    for &pid in pids {
        if pid <= 0 {
            gone.push(pid);
            continue;
        }
        match open_pidfd(pid) {
            Ok(fd) => owned.push((pid, OwnedFd(fd))),
            Err(e) if e.raw_os_error() == Some(ESRCH) => gone.push(pid),
            Err(_) => {
                need_fallback = true;
                break;
            }
        }
    }
    if !gone.is_empty() {
        return gone;
    }
    if need_fallback {
        drop(owned);
        return wait_exits_poll_fallback(pids, timeout);
    }
    if owned.is_empty() {
        std::thread::sleep(timeout);
        return Vec::new();
    }

    let mut pfds: Vec<PollFd> = owned
        .iter()
        .map(|(_, fd)| PollFd {
            fd: fd.0,
            events: POLLIN,
            revents: 0,
        })
        .collect();
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let ms = rem.as_millis().min(i32::MAX as u128) as c_int;
        // SAFETY: pfds is a valid mutable slice of PollFd of length pfds.len().
        let n = unsafe { poll(pfds.as_mut_ptr(), pfds.len() as c_ulong, ms) };
        if n > 0 {
            for ((pid, _), pfd) in owned.iter().zip(pfds.iter()) {
                if pfd.revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL) != 0 {
                    gone.push(*pid);
                }
            }
            return gone;
        }
        if n == 0 || Instant::now() >= deadline {
            return Vec::new();
        }
        if io::Error::last_os_error().raw_os_error() != Some(EINTR) {
            drop(owned);
            return wait_exits_poll_fallback(
                pids,
                deadline.saturating_duration_since(Instant::now()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_this_process() {
        let me = std::process::id() as i32;
        let i = info(me).expect("own process info");
        assert_eq!(i.pid, me);
        assert_eq!(i.uid, my_uid());
        assert!(i.start_us > 1_600_000_000_000_000);
        assert!(usage(me).is_some());
        assert!(cwd(me).is_some());
        let a = argv(me).expect("own argv");
        assert!(!a.is_empty());
        assert!(program(me).is_some());
        assert!(alive(me));
    }
}
