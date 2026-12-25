//! macOS: libproc (`proc_pidinfo`, `proc_pidfdinfo`, `proc_pid_rusage`),
//! `sysctl(KERN_PROCARGS2)`, kqueue and signals. All of these are in
//! libSystem, which std already links. Structures are read at fixed byte
//! offsets from `<sys/proc_info.h>` and `<sys/resource.h>` (arm64 and
//! x86_64 share the layout); `tests/sys_macos.rs` checks them against live
//! processes.

use super::{Fd, ProcInfo, Program, Usage};
use std::ffi::{c_int, c_void};
use std::io;
use std::sync::OnceLock;
use std::time::Duration;

extern "C" {
    fn proc_listallpids(buffer: *mut c_void, buffersize: c_int) -> c_int;
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pidfdinfo(
        pid: c_int,
        fd: c_int,
        flavor: c_int,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    fn mach_timebase_info(info: *mut [u32; 2]) -> c_int;
    fn sysctl(
        name: *const c_int,
        namelen: u32,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn killpg(pgrp: c_int, sig: c_int) -> c_int;
    fn getuid() -> u32;
    fn kqueue() -> c_int;
    fn kevent(
        kq: c_int,
        changelist: *const KEvent,
        nchanges: c_int,
        eventlist: *mut KEvent,
        nevents: c_int,
        timeout: *const Timespec,
    ) -> c_int;
    fn close(fd: c_int) -> c_int;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KEvent {
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: isize,
    udata: *mut c_void,
}

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PIDVNODEPATHINFO: c_int = 9;
const PROC_PIDFDVNODEPATHINFO: c_int = 2;
const PROC_PIDFDSOCKETINFO: c_int = 3;
const RUSAGE_INFO_V2: c_int = 2;

const BSDINFO_SIZE: usize = 136;
const VNODE_FDINFO_SIZE: usize = 1200;
const VNODEPATHINFO_SIZE: usize = 2352;
const SOCKET_FDINFO_BUF: usize = 1024;

const FDTYPE_VNODE: u32 = 1;
const FDTYPE_SOCKET: u32 = 2;
const FDTYPE_PIPE: u32 = 6;

const SSTOP: u32 = 4;
const SZOMB: u32 = 5;
const FWRITE: u32 = 2;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_CLOSED: i32 = 0;
const TSI_S_LISTEN: i32 = 1;

const EVFILT_PROC: i16 = -5;
const EV_ADD: u16 = 0x1;
const EV_ONESHOT: u16 = 0x10;
const NOTE_EXIT: u32 = 0x8000_0000;

fn rd_u16(b: &[u8], at: usize) -> u16 {
    u16::from_ne_bytes([b[at], b[at + 1]])
}
fn rd_u32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}
fn rd_i32(b: &[u8], at: usize) -> i32 {
    rd_u32(b, at) as i32
}
fn rd_u64(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}
fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// This user's uid.
pub fn my_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { getuid() }
}

/// Every pid on the machine.
pub fn all_pids() -> io::Result<Vec<i32>> {
    // SAFETY: a null buffer asks for the count only.
    let n = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0i32; n as usize + 256];
    let bytes = (buf.len() * 4) as c_int;
    // SAFETY: buf holds `bytes` bytes.
    let got = unsafe { proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
    if got <= 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate((got as usize).min(buf.len()));
    buf.retain(|p| *p > 0);
    Ok(buf)
}

/// One process's identity and place in the tree. `None` if it is gone or
/// cannot be read.
pub fn info(pid: i32) -> Option<ProcInfo> {
    let mut b = [0u8; BSDINFO_SIZE];
    // SAFETY: b holds BSDINFO_SIZE bytes.
    let n = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDTBSDINFO,
            0,
            b.as_mut_ptr().cast(),
            BSDINFO_SIZE as c_int,
        )
    };
    if n as usize != BSDINFO_SIZE {
        return None;
    }
    let sec = rd_u64(&b, 120);
    let usec = rd_u64(&b, 128);
    let start_us = sec * 1_000_000 + usec;
    Some(ProcInfo {
        pid: rd_u32(&b, 12) as i32,
        ppid: rd_u32(&b, 16) as i32,
        pgid: rd_u32(&b, 100) as i32,
        uid: rd_u32(&b, 20),
        start_us,
        start_id: start_us,
        comm: cstr(&b[48..64]),
        zombie: rd_u32(&b, 4) == SZOMB,
        stopped: rd_u32(&b, 4) == SSTOP,
    })
}

fn timebase() -> (u64, u64) {
    static TB: OnceLock<(u64, u64)> = OnceLock::new();
    *TB.get_or_init(|| {
        let mut t = [0u32; 2];
        // SAFETY: t is the two-u32 struct mach_timebase_info fills.
        unsafe { mach_timebase_info(&mut t) };
        if t[1] == 0 {
            (1, 1)
        } else {
            (t[0] as u64, t[1] as u64)
        }
    })
}

/// CPU and disk counters. `None` if the process is gone or not ours.
pub fn usage(pid: i32) -> Option<Usage> {
    let mut b = [0u8; 512];
    // SAFETY: 512 bytes is larger than rusage_info_v2 (160 bytes).
    let rc = unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V2, b.as_mut_ptr().cast()) };
    if rc != 0 {
        return None;
    }
    let (numer, denom) = timebase();
    let ticks = rd_u64(&b, 16)
        .saturating_add(rd_u64(&b, 24))
        .saturating_add(rd_u64(&b, 96))
        .saturating_add(rd_u64(&b, 104));
    let cpu_ns = (ticks as u128 * numer as u128 / denom as u128) as u64;
    Some(Usage {
        cpu_ns,
        disk_bytes: rd_u64(&b, 144).saturating_add(rd_u64(&b, 152)),
    })
}

/// The process's open descriptors. `None` if it is gone or not ours.
pub fn fds(pid: i32) -> Option<Vec<Fd>> {
    // SAFETY: a null buffer asks for the size.
    let need = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return None;
    }
    let mut list = vec![0u8; need as usize + 32 * 8];
    // SAFETY: list holds its length in bytes.
    let got = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDLISTFDS,
            0,
            list.as_mut_ptr().cast(),
            list.len() as c_int,
        )
    };
    if got <= 0 {
        return None;
    }
    let mut out = Vec::new();
    for entry in list[..got as usize].chunks_exact(8) {
        let fd = rd_i32(entry, 0);
        let kind = rd_u32(entry, 4);
        out.push(match kind {
            FDTYPE_VNODE => vnode(pid, fd).unwrap_or(Fd::Other { fd }),
            FDTYPE_SOCKET => socket(pid, fd).unwrap_or(Fd::Other { fd }),
            FDTYPE_PIPE => Fd::Pipe { fd },
            _ => Fd::Other { fd },
        });
    }
    Some(out)
}

fn vnode(pid: i32, fd: i32) -> Option<Fd> {
    let mut b = vec![0u8; VNODE_FDINFO_SIZE];
    // SAFETY: b holds VNODE_FDINFO_SIZE bytes.
    let n = unsafe {
        proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            b.as_mut_ptr().cast(),
            VNODE_FDINFO_SIZE as c_int,
        )
    };
    if n as usize != VNODE_FDINFO_SIZE {
        return None;
    }
    let path = cstr(&b[176..]);
    if path.is_empty() {
        return Some(Fd::Other { fd });
    }
    Some(Fd::File {
        fd,
        write: rd_u32(&b, 0) & FWRITE != 0,
        size: rd_u64(&b, 112),
        unlinked: rd_u16(&b, 30) == 0,
        path,
    })
}

fn socket(pid: i32, fd: i32) -> Option<Fd> {
    let mut b = vec![0u8; SOCKET_FDINFO_BUF];
    // SAFETY: b is larger than struct socket_fdinfo.
    let n = unsafe {
        proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            b.as_mut_ptr().cast(),
            SOCKET_FDINFO_BUF as c_int,
        )
    };
    if n <= 0 {
        return None;
    }
    if rd_i32(&b, 256) != SOCKINFO_TCP {
        return Some(Fd::Other { fd });
    }
    let port = |at: usize| u16::from_be(rd_u32(&b, at) as u16);
    let state = rd_i32(&b, 344);
    Some(Fd::Socket {
        fd,
        listen: state == TSI_S_LISTEN,
        connected: state != TSI_S_LISTEN && state != TSI_S_CLOSED,
        local_port: port(268),
        remote_port: port(264),
    })
}

/// The process's current directory.
pub fn cwd(pid: i32) -> Option<String> {
    let mut b = vec![0u8; VNODEPATHINFO_SIZE];
    // SAFETY: b holds VNODEPATHINFO_SIZE bytes.
    let n = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDVNODEPATHINFO,
            0,
            b.as_mut_ptr().cast(),
            VNODEPATHINFO_SIZE as c_int,
        )
    };
    if n as usize != VNODEPATHINFO_SIZE {
        return None;
    }
    let p = cstr(&b[152..152 + 1024]);
    (!p.is_empty()).then_some(p)
}

/// The program file the process runs: the file behind its first
/// file-backed memory region (`PROC_PIDREGIONPATHINFO2` from address 0),
/// which is the executable's text. Its device, inode and link count are the
/// mapped file's own, so a program deleted or replaced while it runs is
/// seen as such (checked on 8 December 2026 against copies of Vigil deleted
/// and replaced by `mv` while they ran). The region's path must match
/// `proc_pidpath`, or `proc_pidpath` must fail as it does for a deleted
/// file; otherwise the region is not trusted to be the executable.
pub fn program(pid: i32) -> Option<Program> {
    const PROC_PIDREGIONPATHINFO2: c_int = 22;
    // struct proc_regionwithpathinfo: proc_regioninfo (96 bytes), then one
    // vnode_info_path (half of proc_vnodepathinfo).
    const REGION: usize = 96;
    const SIZE: usize = REGION + VNODEPATHINFO_SIZE / 2;
    let mut b = vec![0u8; SIZE];
    // SAFETY: b holds SIZE bytes, the size passed.
    let n = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDREGIONPATHINFO2,
            0,
            b.as_mut_ptr().cast(),
            SIZE as c_int,
        )
    };
    if n as usize != SIZE {
        return None;
    }
    // vnode_info: vinfo_stat (vst_dev u32, vst_mode u16, vst_nlink u16,
    // vst_ino u64, ...) then the path at 152.
    let path = cstr(&b[REGION + 152..SIZE]);
    if path.is_empty() {
        return None;
    }
    let mut p = vec![0u8; 4096];
    // SAFETY: p holds 4096 bytes, the size passed.
    let m = unsafe { proc_pidpath(pid, p.as_mut_ptr().cast(), p.len() as u32) };
    if m > 0 && cstr(&p[..(m as usize).min(p.len())]) != path {
        return None;
    }
    Some(Program {
        path,
        dev: rd_u32(&b, REGION) as u64,
        ino: rd_u64(&b, REGION + 8),
        links: rd_u16(&b, REGION + 6) as u32,
    })
}

/// The process's arguments (argv). macOS shows them for any process of the
/// same user, platform binaries included (their environment is hidden).
pub fn argv(pid: i32) -> Option<Vec<String>> {
    procargs(pid).map(|(argv, _)| argv)
}

/// One variable of the process's environment, as it was at exec. `None`
/// when it is not set or cannot be read (platform binaries such as
/// `/bin/sleep` hide their environment).
pub fn env_var(pid: i32, name: &str) -> Option<String> {
    let (_, env) = procargs(pid)?;
    env.into_iter().find_map(|e| {
        e.strip_prefix(name)
            .and_then(|r| r.strip_prefix('='))
            .map(str::to_string)
    })
}

/// argv and the environment from `KERN_PROCARGS2`.
fn procargs(pid: i32) -> Option<(Vec<String>, Vec<String>)> {
    let mut size: usize = 1 << 20;
    let mut buf = vec![0u8; size];
    let mib = [1 as c_int, 49, pid]; // CTL_KERN, KERN_PROCARGS2
                                     // SAFETY: buf holds `size` bytes; sysctl writes at most that and
                                     // updates `size`.
    let rc = unsafe {
        sysctl(
            mib.as_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = rd_i32(&buf, 0).max(0) as usize;
    let mut i = 4;
    // The executable path, then NUL padding.
    while i < buf.len() && buf[i] != 0 {
        i += 1;
    }
    while i < buf.len() && buf[i] == 0 {
        i += 1;
    }
    let word = |i: &mut usize| {
        let start = *i;
        while *i < buf.len() && buf[*i] != 0 {
            *i += 1;
        }
        let w = String::from_utf8_lossy(&buf[start..*i]).into_owned();
        *i += 1;
        w
    };
    let mut argv = Vec::with_capacity(argc);
    while argv.len() < argc && i < buf.len() {
        argv.push(word(&mut i));
    }
    // The environment follows, ended by an empty string.
    let mut env = Vec::new();
    while i < buf.len() {
        let w = word(&mut i);
        if w.is_empty() {
            break;
        }
        env.push(w);
    }
    Some((argv, env))
}

/// True if a process with this pid exists (ours or not).
pub fn alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence and permission.
    let rc = unsafe { kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
}

/// Send `sig` to every process in the group.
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

/// Send `sig` to one process.
pub fn signal(pid: i32, sig: i32) -> io::Result<()> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal pid 0 or 1",
        ));
    }
    // SAFETY: kill takes plain integers.
    if unsafe { kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Sleep until one of `pids` exits or `timeout` passes, without polling
/// (kqueue `EVFILT_PROC` / `NOTE_EXIT`; it works for processes that are not
/// our children, including ones re-parented to launchd). Returns the pids
/// seen to exit, including any already gone when called.
pub fn wait_exits(pids: &[i32], timeout: Duration) -> Vec<i32> {
    // SAFETY: kqueue takes no arguments.
    let kq = unsafe { kqueue() };
    if kq < 0 {
        std::thread::sleep(timeout);
        return pids.iter().copied().filter(|p| !alive(*p)).collect();
    }
    let mut gone = Vec::new();
    let mut watched = 0;
    for &pid in pids {
        let ev = KEvent {
            ident: pid as usize,
            filter: EVFILT_PROC,
            flags: EV_ADD | EV_ONESHOT,
            fflags: NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change, no events out.
        let rc = unsafe { kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 {
            gone.push(pid);
        } else {
            watched += 1;
        }
    }
    if gone.is_empty() && watched > 0 {
        let ts = Timespec {
            sec: timeout.as_secs() as i64,
            nsec: timeout.subsec_nanos() as i64,
        };
        let mut out = vec![
            KEvent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            watched
        ];
        // SAFETY: out holds `watched` events.
        let n = unsafe {
            kevent(
                kq,
                std::ptr::null(),
                0,
                out.as_mut_ptr(),
                watched as c_int,
                &ts,
            )
        };
        for e in out.iter().take(n.max(0) as usize) {
            gone.push(e.ident as i32);
        }
    } else if watched == 0 && gone.is_empty() {
        std::thread::sleep(timeout);
    }
    // SAFETY: kq is our descriptor.
    unsafe { close(kq) };
    gone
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
    }
}
