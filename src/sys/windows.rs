//! Windows (64-bit): the system process table (`NtQuerySystemInformation`),
//! the process environment block for the command line, folder, environment
//! and standard handles (`ReadProcessMemory`), the TCP owner tables
//! (`GetExtendedTcpTable`), process handles for exit waits, and
//! `TerminateProcess`. kernel32, ntdll, advapi32 and iphlpapi only.
//! Structures are read at fixed byte offsets (x86_64 and aarch64 share the
//! layout); `tests/sys_windows.rs` checks them against live processes.
//!
//! Windows has no process groups, and a process tree does not hold: a
//! program started by Git Bash (MSYS) is the child of a short-lived stub, so
//! Windows shows it as an orphan from its first moment. What every process
//! of one tool call does share is its console. Claude Code starts each shell
//! without a window, which gives the call a console of its own, and children
//! stay attached to it (also after `nohup` or `&`) unless they ask for a new
//! one. So here the group is the console (SPEC.md section 17):
//!
//! - `pgid` of a process attached to a console is the pid of the console's
//!   creator: the parent recorded for its host (`conhost.exe`). The creator
//!   is the call's shell, the leader; when it exits the number stays, as a
//!   leaderless group's does on Unix.
//! - If that pid is not usable (the creator is not attached to the console,
//!   as with Windows Terminal, or the pid was taken by a later process), the
//!   host's own pid stands in.
//! - A process with no console is a group of its own (`pgid == pid`), except
//!   a launcher: a console-less parent of a console's creator with the same
//!   program name (Git's `bin\bash.exe` starts `usr\bin\bash.exe`) joins it.
//! - `ppid` is 1 when the parent is gone or its pid belongs to a younger
//!   process, the same sign Unix gives a re-parented orphan.
//!
//! There is no TERM on Windows: both signals end the process at once.

use super::{Fd, ProcInfo, Program, Usage};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

type Handle = isize;

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn GetProcessTimes(
        h: Handle,
        creation: *mut u64,
        exit: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
    fn GetProcessIoCounters(h: Handle, counters: *mut [u64; 6]) -> i32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn WaitForMultipleObjects(n: u32, handles: *const Handle, all: i32, ms: u32) -> u32;
    fn ReadProcessMemory(
        h: Handle,
        base: usize,
        buffer: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn DuplicateHandle(
        source_process: Handle,
        source: Handle,
        target_process: Handle,
        target: *mut Handle,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    fn GetFileType(h: Handle) -> u32;
    fn QueryFullProcessImageNameW(h: Handle, flags: u32, name: *mut u16, len: *mut u32) -> i32;
    fn GetFinalPathNameByHandleW(h: Handle, buffer: *mut u16, len: u32, flags: u32) -> u32;
    fn GetFileSizeEx(h: Handle, size: *mut i64) -> i32;
    fn GetFileInformationByHandleEx(h: Handle, class: u32, buffer: *mut c_void, size: u32) -> i32;
    fn GetFileInformationByHandle(h: Handle, info: *mut [u32; 13]) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const c_void,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(
        class: u32,
        buffer: *mut c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtQueryInformationProcess(
        h: Handle,
        class: u32,
        buffer: *mut c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtQueryObject(
        h: Handle,
        class: u32,
        buffer: *mut c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtQueryInformationFile(
        h: Handle,
        status: *mut [usize; 2],
        buffer: *mut c_void,
        len: u32,
        class: u32,
    ) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        buffer: *mut c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(
        table: *mut c_void,
        size: *mut u32,
        order: i32,
        family: u32,
        class: u32,
        reserved: u32,
    ) -> u32;
}

const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_VM_READ: u32 = 0x0010;
const PROCESS_DUP_HANDLE: u32 = 0x0040;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const MAX_WAIT_HANDLES: usize = 64;
const DUPLICATE_SAME_ACCESS: u32 = 2;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER: u32 = 1;
const ERROR_ACCESS_DENIED: i32 = 5;

const SYSTEM_PROCESS_INFORMATION: u32 = 5;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const PROCESS_BASIC_INFORMATION: u32 = 0;
const PROCESS_CONSOLE_HOST_PROCESS: u32 = 49;
const PROCESS_HANDLE_INFORMATION: u32 = 51;
const OBJECT_BASIC_INFORMATION: u32 = 0;
const OBJECT_TYPE_INFORMATION: u32 = 2;
const FILE_PROCESS_IDS_USING_FILE_INFORMATION: u32 = 47;

const FILE_TYPE_DISK: u32 = 1;
const FILE_TYPE_PIPE: u32 = 3;
const FILE_STANDARD_INFO: u32 = 1;
const FILE_WRITE_DATA: u32 = 0x0002;
const FILE_APPEND_DATA: u32 = 0x0004;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const FILE_SHARE_ALL: u32 = 7;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const INVALID_HANDLE: Handle = -1;

const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
const TCP_STATE_CLOSED: u32 = 1;
const TCP_STATE_LISTEN: u32 = 2;
const TCP_STATE_DELETE: u32 = 12;

/// 1 January 1601 to 1 January 1970, in 100 ns ticks.
const EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// How long the process table is reused: every `info` of one snapshot reads
/// the same table, and a later look reads a new one.
const TABLE_TTL: Duration = Duration::from_millis(250);

/// How long a query on another process's handle may take. A handle whose
/// owner is blocked in a synchronous read or write on it makes every other
/// call on it wait as long.
const HANDLE_QUERY_LIMIT: Duration = Duration::from_millis(300);

fn rd_u16(b: &[u8], at: usize) -> u16 {
    u16::from_ne_bytes([b[at], b[at + 1]])
}
fn rd_u32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}
fn rd_u64(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}

fn unix_us(ticks: u64) -> u64 {
    ticks.saturating_sub(EPOCH_TICKS) / 10
}

/// A process handle, closed on drop.
struct Proc(Handle);

impl Proc {
    fn open(pid: i32, access: u32) -> Option<Proc> {
        if pid <= 0 {
            return None;
        }
        // SAFETY: OpenProcess takes plain integers.
        let h = unsafe { OpenProcess(access, 0, pid as u32) };
        (h != 0).then_some(Proc(h))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // SAFETY: the handle is ours.
        unsafe { CloseHandle(self.0) };
    }
}

/// One row of the system process table.
#[derive(Debug, Clone)]
struct Row {
    pid: i32,
    /// The parent as Windows recorded it: never updated, perhaps reused.
    raw_ppid: i32,
    start_us: u64,
    comm: String,
    threads: u32,
    stopped: bool,
    /// The pid of the console host, 0 for no console.
    host: i32,
    uid: u32,
    ppid: i32,
    pgid: i32,
}

struct Table {
    at: Instant,
    rows: HashMap<i32, Row>,
}

/// The sid of a process's user, as bytes. `None` when it may not be read
/// (another user's process).
fn user_sid(process: Handle) -> Option<Vec<u8>> {
    let mut token: Handle = 0;
    // SAFETY: token receives a handle we close below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut buf = vec![0u8; 256];
    let mut got = 0u32;
    // SAFETY: buf holds its length; TOKEN_USER is a pointer to the sid, the
    // attributes, then the sid itself, all inside buf.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut got,
        )
    };
    // SAFETY: the token handle is ours.
    unsafe { CloseHandle(token) };
    if ok == 0 || (got as usize) < 24 {
        return None;
    }
    // The sid starts after the SID_AND_ATTRIBUTES (pointer, u32, padding).
    let sid = &buf[16..got as usize];
    let subs = *sid.get(1)? as usize;
    let len = 8 + 4 * subs;
    (sid.len() >= len).then(|| sid[..len].to_vec())
}

/// The last number of a sid (the account's id within its machine or domain).
fn rid(sid: &[u8]) -> u32 {
    if sid.len() < 12 {
        return u32::MAX;
    }
    rd_u32(sid, sid.len() - 4)
}

fn my_sid() -> &'static Option<Vec<u8>> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    // SAFETY: GetCurrentProcess returns a constant pseudo handle.
    SID.get_or_init(|| user_sid(unsafe { GetCurrentProcess() }))
}

/// This user's id: the last number of the account's sid. Processes whose
/// user cannot be read get `u32::MAX`, which is never this.
pub fn my_uid() -> u32 {
    match my_sid() {
        Some(s) => rid(s),
        None => u32::MAX - 1,
    }
}

fn read_system_table() -> io::Result<Vec<u8>> {
    let mut len: u32 = 1 << 20;
    for _ in 0..8 {
        let mut buf = vec![0u8; len as usize];
        let mut need = 0u32;
        // SAFETY: buf holds `len` bytes.
        let st = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION,
                buf.as_mut_ptr().cast(),
                len,
                &mut need,
            )
        };
        if st == STATUS_INFO_LENGTH_MISMATCH {
            len = need.max(len) + (1 << 18);
            continue;
        }
        if st < 0 {
            return Err(io::Error::other(format!(
                "NtQuerySystemInformation failed ({st:#x})"
            )));
        }
        return Ok(buf);
    }
    Err(io::Error::other("the process table keeps growing"))
}

/// The program name without `.exe`, as Unix tools are named.
fn comm_of(image: &str) -> String {
    let lower = image.to_ascii_lowercase();
    match lower.strip_suffix(".exe") {
        Some(_) => image[..image.len() - 4].to_string(),
        None => image.to_string(),
    }
}

fn build_table() -> io::Result<Table> {
    let buf = read_system_table()?;
    let mut rows: HashMap<i32, Row> = HashMap::new();
    let mut at = 0usize;
    loop {
        if at + 256 > buf.len() {
            break;
        }
        let e = &buf[at..];
        let next = rd_u32(e, 0) as usize;
        let threads = rd_u32(e, 4);
        let pid = rd_u64(e, 80) as i32;
        if pid > 0 {
            // The name lives in the same buffer, after the entry.
            let name_len = rd_u16(e, 56) as usize;
            let name_ptr = rd_u64(e, 64) as usize;
            let base = buf.as_ptr() as usize;
            let image = if name_ptr >= base && name_ptr + name_len <= base + buf.len() {
                let s = &buf[name_ptr - base..name_ptr - base + name_len];
                let w: Vec<u16> = s
                    .chunks_exact(2)
                    .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&w)
            } else {
                String::new()
            };
            // Stopped: every thread waits, suspended (state 5, reason 5).
            let mut stopped = threads > 0;
            for t in 0..threads as usize {
                let o = 256 + t * 80;
                if o + 80 > e.len() || rd_u32(e, o + 68) != 5 || rd_u32(e, o + 72) != 5 {
                    stopped = false;
                    break;
                }
            }
            rows.insert(
                pid,
                Row {
                    pid,
                    raw_ppid: rd_u64(e, 88) as i32,
                    start_us: unix_us(rd_u64(e, 32)),
                    comm: comm_of(&image),
                    threads,
                    stopped,
                    host: 0,
                    uid: u32::MAX,
                    ppid: 1,
                    pgid: pid,
                },
            );
        }
        if next == 0 {
            break;
        }
        at += next;
    }

    // Console host and user of each process we may look at.
    let mine = my_sid();
    for r in rows.values_mut() {
        let Some(p) = Proc::open(r.pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
            continue;
        };
        let mut host: usize = 0;
        // SAFETY: host is the pointer-sized value this class returns.
        let st = unsafe {
            NtQueryInformationProcess(
                p.0,
                PROCESS_CONSOLE_HOST_PROCESS,
                (&mut host as *mut usize).cast(),
                8,
                std::ptr::null_mut(),
            )
        };
        if st >= 0 {
            // The low bits are flags.
            r.host = (host & !3) as i32;
        }
        if let Some(sid) = user_sid(p.0) {
            r.uid = if Some(&sid) == mine.as_ref() {
                my_uid()
            } else {
                rid(&sid)
            };
        }
    }

    // Only a console host counts: the value is also set on the host itself
    // (to the process it serves) and on some windowed programs.
    let is_host = |pid: i32| rows.get(&pid).is_some_and(|h| is_console_host(&h.comm));
    let real_hosts: HashMap<i32, i32> = rows
        .values()
        .map(|r| {
            (
                r.pid,
                if is_host(r.host) && !is_host(r.pid) {
                    r.host
                } else {
                    0
                },
            )
        })
        .collect();
    for r in rows.values_mut() {
        r.host = real_hosts[&r.pid];
    }

    // Parents: only a process that was there first can be the parent.
    let parents: HashMap<i32, i32> = rows
        .values()
        .map(|r| {
            let ok = rows
                .get(&r.raw_ppid)
                .is_some_and(|p| p.start_us <= r.start_us && p.pid != r.pid);
            (r.pid, if ok { r.raw_ppid } else { 1 })
        })
        .collect();

    // Each console's group number.
    let mut hosts: Vec<i32> = rows.values().map(|r| r.host).filter(|h| *h > 0).collect();
    hosts.sort_unstable();
    hosts.dedup();
    // Oldest console first, so of two that would share a number the older
    // keeps it.
    hosts.sort_by_key(|h| rows.get(h).map(|r| r.start_us).unwrap_or(0));
    let mut group_of_host: HashMap<i32, i32> = HashMap::new();
    let mut taken: HashSet<i32> = HashSet::new();
    for h in hosts {
        let Some(host) = rows.get(&h) else { continue };
        let creator = host.raw_ppid;
        let pgid = match rows.get(&creator) {
            Some(c) if c.start_us <= host.start_us && c.host == h => creator,
            Some(_) => h,
            None if creator > 4 => creator,
            None => h,
        };
        let pgid = if taken.insert(pgid) { pgid } else { h };
        taken.insert(pgid);
        group_of_host.insert(h, pgid);
    }
    let mut pgids: HashMap<i32, i32> = rows
        .values()
        .map(|r| (r.pid, *group_of_host.get(&r.host).unwrap_or(&r.pid)))
        .collect();
    // A launcher joins the console its child made.
    for r in rows.values() {
        let parent = parents[&r.pid];
        if pgids[&r.pid] != r.pid || parent <= 1 {
            continue; // not a creator
        }
        if let Some(p) = rows.get(&parent) {
            if p.host == 0 && r.host != 0 && p.comm.eq_ignore_ascii_case(&r.comm) {
                pgids.insert(p.pid, r.pid);
            }
        }
    }
    for r in rows.values_mut() {
        r.ppid = parents[&r.pid];
        r.pgid = pgids[&r.pid];
    }
    Ok(Table {
        at: Instant::now(),
        rows,
    })
}

fn cache() -> &'static Mutex<Option<Arc<Table>>> {
    static CACHE: OnceLock<Mutex<Option<Arc<Table>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn table(fresh: bool) -> io::Result<Arc<Table>> {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    if !fresh {
        if let Some(t) = c.as_ref() {
            if t.at.elapsed() < TABLE_TTL {
                return Ok(t.clone());
            }
        }
    }
    let t = Arc::new(build_table()?);
    *c = Some(t.clone());
    Ok(t)
}

/// Every pid on the machine. Reads the process table anew.
pub fn all_pids() -> io::Result<Vec<i32>> {
    // A console host serves a group and is no part of it: it is never
    // listed, so it is never registered, counted or signalled.
    Ok(table(true)?
        .rows
        .values()
        .filter(|r| !is_console_host(&r.comm))
        .map(|r| r.pid)
        .collect())
}

fn is_console_host(comm: &str) -> bool {
    comm.eq_ignore_ascii_case("conhost") || comm.eq_ignore_ascii_case("OpenConsole")
}

/// Has the process behind this pid ended? `None` when it cannot be opened.
fn ended(pid: i32) -> Option<bool> {
    let p = Proc::open(pid, SYNCHRONIZE)?;
    // SAFETY: a zero wait only reads the state.
    Some(unsafe { WaitForSingleObject(p.0, 0) } == WAIT_OBJECT_0)
}

/// One process's identity and place among the others. `None` if it is gone
/// or cannot be read.
pub fn info(pid: i32) -> Option<ProcInfo> {
    // The table may be a moment old: a process that has ended since is
    // gone, and one that started since is read anew.
    if !alive(pid) {
        return None;
    }
    let mut t = table(false).ok()?;
    if !t.rows.contains_key(&pid) {
        t = table(true).ok()?;
    }
    let r = t.rows.get(&pid)?;
    Some(ProcInfo {
        pid: r.pid,
        ppid: r.ppid,
        pgid: r.pgid,
        uid: r.uid,
        start_us: r.start_us,
        start_id: r.start_us,
        comm: r.comm.clone(),
        zombie: r.threads == 0,
        stopped: r.stopped,
    })
}

/// CPU and I/O counters. `None` if the process is gone or not ours. The
/// byte counter holds everything the process read and wrote: files, pipes
/// and sockets.
pub fn usage(pid: i32) -> Option<Usage> {
    let p = Proc::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: four FILETIME-sized values.
    if unsafe { GetProcessTimes(p.0, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    let mut io = [0u64; 6];
    // SAFETY: IO_COUNTERS is six u64.
    let bytes = if unsafe { GetProcessIoCounters(p.0, &mut io) } != 0 {
        io[3].saturating_add(io[4])
    } else {
        0
    };
    Some(Usage {
        cpu_ns: k.saturating_add(u).saturating_mul(100),
        disk_bytes: bytes,
    })
}

fn read_mem(p: &Proc, at: usize, len: usize) -> Option<Vec<u8>> {
    if at == 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    let mut got = 0usize;
    // SAFETY: buf holds `len` bytes; a bad address in the other process
    // fails the call, it does not fault here.
    let ok = unsafe { ReadProcessMemory(p.0, at, buf.as_mut_ptr().cast(), len, &mut got) };
    (ok != 0 && got == len).then_some(buf)
}

fn utf16(b: &[u8]) -> String {
    let w: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_ne_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&w)
}

/// The process's start-up parameters (`RTL_USER_PROCESS_PARAMETERS`), its
/// first 0x400 bytes.
fn params(p: &Proc) -> Option<Vec<u8>> {
    let mut pbi = [0usize; 6];
    // SAFETY: PROCESS_BASIC_INFORMATION is six pointer-sized fields.
    let st = unsafe {
        NtQueryInformationProcess(
            p.0,
            PROCESS_BASIC_INFORMATION,
            pbi.as_mut_ptr().cast(),
            48,
            std::ptr::null_mut(),
        )
    };
    if st < 0 {
        return None;
    }
    let peb = read_mem(p, pbi[1], 0x28)?;
    read_mem(p, rd_u64(&peb, 0x20) as usize, 0x400)
}

/// A counted string of the parameters block, at most `cap` bytes.
fn param_string(p: &Proc, params: &[u8], at: usize, cap: usize) -> Option<String> {
    let len = (rd_u16(params, at) as usize).min(cap);
    if len == 0 {
        return Some(String::new());
    }
    read_mem(p, rd_u64(params, at + 8) as usize, len).map(|b| utf16(&b))
}

fn open_read(pid: i32) -> Option<Proc> {
    Proc::open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ)
}

/// The file now at `path`: volume serial number, file index, link count.
pub fn file_id(path: &str) -> Option<(u64, u64, u32)> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide is NUL-terminated; no security attributes or template.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if h == INVALID_HANDLE || h == 0 {
        return None;
    }
    let file = OwnFile(h);
    // BY_HANDLE_FILE_INFORMATION: thirteen 32-bit fields; the volume serial
    // number is the eighth, the link count the eleventh, the index the last
    // two.
    let mut info = [0u32; 13];
    // SAFETY: file.0 is a live handle; info is the structure's size.
    if unsafe { GetFileInformationByHandle(file.0, &mut info) } == 0 {
        return None;
    }
    Some((
        info[7] as u64,
        (info[11] as u64) << 32 | info[12] as u64,
        info[10],
    ))
}

/// The program file a process runs. Windows refuses to delete a running
/// program's file but lets it be renamed, which is how a reinstall replaces
/// it: the process then reports the file's new name, while its parameters
/// keep the name it was started under. `path` is the name it was started
/// under; the numbers are those of the file it runs (checked on 8 December
/// 2026 against a copy of the fixture renamed and replaced while it ran).
pub fn program(pid: i32) -> Option<Program> {
    let p = open_read(pid)?;
    let mut buf = vec![0u16; 0x8000];
    let mut len = buf.len() as u32;
    // SAFETY: buf holds len characters; len is updated to those written.
    if unsafe { QueryFullProcessImageNameW(p.0, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let now = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    let (dev, ino, links) = file_id(&now)?;
    // RTL_USER_PROCESS_PARAMETERS.ImagePathName.
    let started = params(&p)
        .and_then(|pr| param_string(&p, &pr, 0x60, 0x8000))
        .filter(|s| !s.is_empty())
        .map(|s| plain_path(&s))
        .unwrap_or_else(|| now.clone());
    Some(Program {
        path: started,
        dev,
        ino,
        links,
    })
}

/// The process's current directory, without a trailing separator.
pub fn cwd(pid: i32) -> Option<String> {
    let p = open_read(pid)?;
    let pr = params(&p)?;
    let mut s = param_string(&p, &pr, 0x38, 0x8000)?;
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    (!s.is_empty()).then_some(s)
}

/// Split a command line the way the C runtime does: quotes group, a
/// backslash escapes only before a quote, and the program name ends at its
/// closing quote or the first blank.
pub fn split_command_line(line: &str) -> Vec<String> {
    let c: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // The program name: no escapes.
    let mut prog = String::new();
    if c.first() == Some(&'"') {
        i = 1;
        while i < c.len() && c[i] != '"' {
            prog.push(c[i]);
            i += 1;
        }
        i += 1;
    } else {
        while i < c.len() && c[i] != ' ' && c[i] != '\t' {
            prog.push(c[i]);
            i += 1;
        }
    }
    out.push(prog);
    loop {
        while i < c.len() && (c[i] == ' ' || c[i] == '\t') {
            i += 1;
        }
        if i >= c.len() {
            break;
        }
        let mut arg = String::new();
        let mut quoted = false;
        while i < c.len() {
            match c[i] {
                '\\' => {
                    let mut n = 0;
                    while i < c.len() && c[i] == '\\' {
                        n += 1;
                        i += 1;
                    }
                    if i < c.len() && c[i] == '"' {
                        arg.extend(std::iter::repeat('\\').take(n / 2));
                        if n % 2 == 1 {
                            arg.push('"');
                            i += 1;
                        }
                    } else {
                        arg.extend(std::iter::repeat('\\').take(n));
                    }
                }
                '"' => {
                    if quoted && c.get(i + 1) == Some(&'"') {
                        arg.push('"');
                        i += 1;
                    } else {
                        quoted = !quoted;
                    }
                    i += 1;
                }
                ' ' | '\t' if !quoted => break,
                ch => {
                    arg.push(ch);
                    i += 1;
                }
            }
        }
        out.push(arg);
    }
    out
}

/// The process's arguments, from its command line.
pub fn argv(pid: i32) -> Option<Vec<String>> {
    let p = open_read(pid)?;
    let pr = params(&p)?;
    let line = param_string(&p, &pr, 0x70, 0xFFFE)?;
    (!line.is_empty()).then(|| split_command_line(&line))
}

/// One variable of the process's environment, as it is now. Names are
/// compared without case, as Windows does.
pub fn env_var(pid: i32, name: &str) -> Option<String> {
    const CAP: usize = 1 << 20;
    let p = open_read(pid)?;
    let pr = params(&p)?;
    let at = rd_u64(&pr, 0x80) as usize;
    let size = (rd_u64(&pr, 0x3F0) as usize).min(CAP);
    let block = if size >= 4 {
        read_mem(&p, at, size)?
    } else {
        // No size recorded: read up to the first unreadable page.
        let mut b = Vec::new();
        while b.len() < CAP {
            match read_mem(&p, at + b.len(), 0x1000) {
                Some(more) => b.extend(more),
                None => break,
            }
        }
        b
    };
    let w: Vec<u16> = block
        .chunks_exact(2)
        .map(|c| u16::from_ne_bytes([c[0], c[1]]))
        .collect();
    for entry in w.split(|c| *c == 0) {
        if entry.is_empty() {
            break; // the empty string ends the block
        }
        let e = String::from_utf16_lossy(entry);
        if let Some(val) = match_env_entry(&e, name) {
            return Some(val);
        }
    }
    None
}

/// Match one `NAME=VALUE` environment block entry without case (a leading `=`
/// belongs to the name, as in `=C:=C:\x`). Safe on non-ASCII variable names.
pub fn match_env_entry(e: &str, name: &str) -> Option<String> {
    let start = usize::from(e.starts_with('='));
    let rel = e[start..].find('=')?;
    let eq = start + rel;
    (eq > 0 && e[..eq].eq_ignore_ascii_case(name)).then(|| e[eq + 1..].to_string())
}

/// Handles of other processes on which a query did not come back: never
/// asked again.
fn hung() -> &'static Mutex<HashSet<(i32, usize)>> {
    static HUNG: OnceLock<Mutex<HashSet<(i32, usize)>>> = OnceLock::new();
    HUNG.get_or_init(|| Mutex::new(HashSet::new()))
}

/// What a duplicated handle is.
#[derive(Debug, Clone)]
enum Seen {
    Disk {
        path: String,
        size: u64,
        unlinked: bool,
        /// Volume serial number and file index: the file's identity.
        id: (u32, u64),
    },
    Pipe,
    Other,
}

/// Strip the `\\?\` form `GetFinalPathNameByHandle` returns.
fn plain_path(p: &str) -> String {
    if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        p.to_string()
    }
}

/// Look at a handle of our own. Blocks while its owner is in a synchronous
/// call on it, so it runs on a thread of its own (`look`).
fn inspect(h: Handle) -> Seen {
    // SAFETY: h is a live handle of this process for the whole call.
    unsafe {
        match GetFileType(h) {
            FILE_TYPE_DISK => {}
            FILE_TYPE_PIPE => return Seen::Pipe,
            _ => return Seen::Other,
        }
        let mut info = [0u32; 13];
        let id = if GetFileInformationByHandle(h, &mut info) != 0 {
            (info[7], (info[11] as u64) << 32 | info[12] as u64)
        } else {
            (0, 0)
        };
        let mut std_info = [0u8; 24];
        let unlinked = GetFileInformationByHandleEx(
            h,
            FILE_STANDARD_INFO,
            std_info.as_mut_ptr().cast(),
            std_info.len() as u32,
        ) != 0
            && (rd_u32(&std_info, 16) == 0 || std_info[20] != 0);
        let mut size = 0i64;
        if GetFileSizeEx(h, &mut size) == 0 {
            size = 0;
        }
        let mut name = vec![0u16; 1024];
        let mut n = GetFinalPathNameByHandleW(h, name.as_mut_ptr(), name.len() as u32, 0) as usize;
        if n > name.len() {
            name = vec![0u16; n + 1];
            n = GetFinalPathNameByHandleW(h, name.as_mut_ptr(), name.len() as u32, 0) as usize;
        }
        if n == 0 || n > name.len() {
            // No name left: deleted while open.
            return Seen::Disk {
                path: String::new(),
                size: size.max(0) as u64,
                unlinked: true,
                id,
            };
        }
        // NTFS keeps a file deleted while open under `$Extend\$Deleted`.
        let path = plain_path(&String::from_utf16_lossy(&name[..n]));
        let unlinked = unlinked
            || path
                .get(1..)
                .is_some_and(|p| p.starts_with(r":\$Extend\$Deleted\"));
        Seen::Disk {
            path,
            size: size.max(0) as u64,
            unlinked,
            id,
        }
    }
}

/// The access rights a handle was opened with, and whether it is a file
/// object (a disk file, a pipe, a device). Neither query can block.
fn handle_kind(h: Handle) -> Option<(u32, bool)> {
    let mut basic = [0u8; 56];
    // SAFETY: OBJECT_BASIC_INFORMATION is 56 bytes.
    let st = unsafe {
        NtQueryObject(
            h,
            OBJECT_BASIC_INFORMATION,
            basic.as_mut_ptr().cast(),
            56,
            std::ptr::null_mut(),
        )
    };
    if st < 0 {
        return None;
    }
    let mut ty = vec![0u8; 512];
    // SAFETY: ty holds its length; the type name points into it.
    let st = unsafe {
        NtQueryObject(
            h,
            OBJECT_TYPE_INFORMATION,
            ty.as_mut_ptr().cast(),
            ty.len() as u32,
            std::ptr::null_mut(),
        )
    };
    if st < 0 {
        return None;
    }
    let len = rd_u16(&ty, 0) as usize;
    let ptr = rd_u64(&ty, 8) as usize;
    let base = ty.as_ptr() as usize;
    let is_file = ptr >= base
        && ptr + len <= base + ty.len()
        && utf16(&ty[ptr - base..ptr - base + len]) == "File";
    Some((rd_u32(&basic, 4), is_file))
}

/// Duplicate handle `value` of process `p` and say what it is, with the
/// rights it was opened with. `None` when it cannot be duplicated.
fn look(p: &Proc, pid: i32, value: usize) -> Option<(Seen, u32)> {
    if value == 0 || value as isize == -1 {
        return None;
    }
    if hung()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(pid, value))
    {
        return Some((Seen::Pipe, 0));
    }
    let mut dup: Handle = 0;
    // SAFETY: dup receives a handle of ours, closed below or by the worker.
    let ok = unsafe {
        DuplicateHandle(
            p.0,
            value as Handle,
            GetCurrentProcess(),
            &mut dup,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return None;
    }
    let Some((access, is_file)) = handle_kind(dup) else {
        // SAFETY: dup is ours.
        unsafe { CloseHandle(dup) };
        return None;
    };
    if !is_file {
        // SAFETY: dup is ours.
        unsafe { CloseHandle(dup) };
        return Some((Seen::Other, access));
    }
    // Check file type directly before spawning a thread: pipes and console/char
    // handles never need GetFinalPathNameByHandleW and must not pay a thread
    // spawn or 300 ms wait.
    // SAFETY: dup is a live handle of this process.
    match unsafe { GetFileType(dup) } {
        FILE_TYPE_PIPE => {
            unsafe { CloseHandle(dup) };
            return Some((Seen::Pipe, access));
        }
        FILE_TYPE_DISK => {}
        _ => {
            unsafe { CloseHandle(dup) };
            return Some((Seen::Other, access));
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            let seen = inspect(dup);
            // SAFETY: dup is ours; nobody else closes it.
            unsafe { CloseHandle(dup) };
            let _ = tx.send(seen);
        });
    if spawned.is_err() {
        // SAFETY: the worker never started, so dup is still ours to close.
        unsafe { CloseHandle(dup) };
        return None;
    }
    match rx.recv_timeout(HANDLE_QUERY_LIMIT) {
        Ok(seen) => Some((seen, access)),
        Err(_) => {
            // Its owner is blocked on it: a pipe in all but name. The worker
            // ends when the owner's call does.
            hung()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((pid, value));
            Some((Seen::Pipe, access))
        }
    }
}

fn writes(access: u32) -> bool {
    access & (FILE_WRITE_DATA | FILE_APPEND_DATA | GENERIC_WRITE) != 0
}

/// One row of a TCP owner table.
#[derive(Debug, Clone, Copy)]
struct Tcp {
    pid: i32,
    state: u32,
    local_port: u16,
    remote_port: u16,
}

fn tcp_family(family: u32, row: usize, at: [usize; 4]) -> Vec<Tcp> {
    let mut size = 0u32;
    // SAFETY: a null table asks for the size.
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            family,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    for _ in 0..4 {
        size += 4096;
        let mut buf = vec![0u8; size as usize];
        // SAFETY: buf holds `size` bytes.
        let rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if rc == 122 {
            continue; // grew meanwhile
        }
        if rc != 0 || buf.len() < 4 {
            return Vec::new();
        }
        let n = rd_u32(&buf, 0) as usize;
        let port = |v: u32| u16::from_be(v as u16);
        return (0..n)
            .map(|i| 4 + i * row)
            .take_while(|o| o + row <= buf.len())
            .map(|o| Tcp {
                state: rd_u32(&buf, o + at[0]),
                local_port: port(rd_u32(&buf, o + at[1])),
                remote_port: port(rd_u32(&buf, o + at[2])),
                pid: rd_u32(&buf, o + at[3]) as i32,
            })
            .collect();
    }
    Vec::new()
}

/// Every TCP socket with its owner, IPv4 and IPv6, reused for as long as the
/// process table is.
fn tcp_table() -> Arc<Vec<Tcp>> {
    type Cached = Option<(Instant, Arc<Vec<Tcp>>)>;
    static CACHE: OnceLock<Mutex<Cached>> = OnceLock::new();
    let mut c = CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((at, t)) = c.as_ref() {
        if at.elapsed() < TABLE_TTL {
            return t.clone();
        }
    }
    // MIB_TCPROW_OWNER_PID: state, local address, local port, remote
    // address, remote port, pid. MIB_TCP6ROW_OWNER_PID: local address (16),
    // scope, local port, remote address (16), scope, remote port, state, pid.
    let mut all = tcp_family(AF_INET, 24, [0, 8, 16, 20]);
    all.extend(tcp_family(AF_INET6, 56, [48, 20, 44, 52]));
    let t = Arc::new(all);
    *c = Some((Instant::now(), t.clone()));
    t
}

/// What the process has open, as far as Windows shows it without touching
/// every handle: its standard output and error (as descriptors 1 and 2) and
/// its TCP sockets (numbered from 1000). `None` if it is gone or not ours.
pub fn fds(pid: i32) -> Option<Vec<Fd>> {
    let p = Proc::open(
        pid,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ | PROCESS_DUP_HANDLE,
    )?;
    let pr = params(&p)?;
    let mut out = Vec::new();
    let mut seen: Vec<(usize, Option<(Seen, u32)>)> = Vec::new();
    for (fd, at) in [(1, 0x28), (2, 0x30)] {
        let value = rd_u64(&pr, at) as usize;
        let known = seen
            .iter()
            .find(|(v, _)| *v == value)
            .map(|(_, s)| s.clone());
        let s = match known {
            Some(s) => s,
            None => {
                let s = look(&p, pid, value);
                seen.push((value, s.clone()));
                s
            }
        };
        match s {
            Some((
                Seen::Disk {
                    path,
                    size,
                    unlinked,
                    ..
                },
                access,
            )) => out.push(Fd::File {
                fd,
                path,
                write: writes(access),
                size,
                unlinked,
            }),
            Some((Seen::Pipe, _)) => out.push(Fd::Pipe { fd }),
            Some((Seen::Other, _)) => out.push(Fd::Other { fd }),
            None => {}
        }
    }
    for (i, t) in tcp_table().iter().filter(|t| t.pid == pid).enumerate() {
        out.push(Fd::Socket {
            fd: 1000 + i as i32,
            listen: t.state == TCP_STATE_LISTEN,
            connected: t.state != TCP_STATE_LISTEN
                && t.state != TCP_STATE_CLOSED
                && t.state != TCP_STATE_DELETE,
            local_port: t.local_port,
            remote_port: if t.state == TCP_STATE_LISTEN {
                0
            } else {
                t.remote_port
            },
        });
    }
    Some(out)
}

/// A file handle of our own, closed on drop.
struct OwnFile(Handle);

impl Drop for OwnFile {
    fn drop(&mut self) {
        // SAFETY: the handle is ours.
        unsafe { CloseHandle(self.0) };
    }
}

/// The handle table of a process: (handle value, rights, object type index).
fn handle_table(p: &Proc) -> Option<Vec<(usize, u32, u32)>> {
    let mut len: u32 = 1 << 16;
    for _ in 0..8 {
        let mut buf = vec![0u8; len as usize];
        let mut need = 0u32;
        // SAFETY: buf holds `len` bytes.
        let st = unsafe {
            NtQueryInformationProcess(
                p.0,
                PROCESS_HANDLE_INFORMATION,
                buf.as_mut_ptr().cast(),
                len,
                &mut need,
            )
        };
        if st == STATUS_INFO_LENGTH_MISMATCH {
            len = need.max(len) + (1 << 14);
            continue;
        }
        if st < 0 {
            return None;
        }
        let n = rd_u64(&buf, 0) as usize;
        return Some(
            (0..n)
                .map(|i| 16 + i * 40)
                .take_while(|o| o + 40 <= buf.len())
                .map(|o| {
                    (
                        rd_u64(&buf, o) as usize,
                        rd_u32(&buf, o + 24),
                        rd_u32(&buf, o + 28),
                    )
                })
                .collect(),
        );
    }
    None
}

/// Pids (other than ours) that hold the file at `path` open, in one kernel query.
pub fn file_holder_pids(path: &str) -> Vec<i32> {
    let Some((_, pids)) = open_file_holders(path) else {
        return Vec::new();
    };
    pids
}

fn open_file_holders(path: &str) -> Option<(OwnFile, Vec<i32>)> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide is NUL-terminated; no security attributes or template.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if h == INVALID_HANDLE || h == 0 {
        return None;
    }
    let file = OwnFile(h);
    let mut buf = vec![0u8; 16 * 1024];
    let mut status = [0usize; 2];
    // SAFETY: buf holds its length; status is an IO_STATUS_BLOCK.
    let st = unsafe {
        NtQueryInformationFile(
            file.0,
            &mut status,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            FILE_PROCESS_IDS_USING_FILE_INFORMATION,
        )
    };
    if st < 0 {
        return None;
    }
    let me = std::process::id() as i32;
    let n = rd_u32(&buf, 0) as usize;
    let pids: Vec<i32> = (0..n)
        .map(|i| 8 + i * 8)
        .take_while(|o| o + 8 <= buf.len())
        .map(|o| rd_u64(&buf, o) as i32)
        .filter(|p| *p != me)
        .collect();
    Some((file, pids))
}

/// Processes that hold the file at `path` open, and whether for writing.
/// Windows keeps the list of pids per file; the rights come from each
/// holder's handle table. Our own handle is left out. Empty when the file
/// does not exist or cannot be opened.
pub fn file_holders(path: &str) -> Vec<(i32, bool)> {
    let Some((file, pids)) = open_file_holders(path) else {
        return Vec::new();
    };
    if pids.is_empty() {
        return Vec::new();
    }
    let me = std::process::id() as i32;
    let Seen::Disk { id: want, .. } = inspect(file.0) else {
        return pids.into_iter().map(|p| (p, false)).collect();
    };
    // The object type index of a file, from our own handle.
    let own = Proc::open(me, PROCESS_QUERY_INFORMATION);
    let file_type = own
        .as_ref()
        .and_then(handle_table)
        .and_then(|t| t.into_iter().find(|(v, _, _)| *v == file.0 as usize))
        .map(|(_, _, ty)| ty);
    let deadline = Instant::now() + Duration::from_millis(500);
    pids.into_iter()
        .map(|pid| {
            if Instant::now() >= deadline {
                return (pid, true);
            }
            let write = (|| {
                let p = Proc::open(pid, PROCESS_QUERY_INFORMATION | PROCESS_DUP_HANDLE)?;
                for (value, access, ty) in handle_table(&p)?.into_iter().take(512) {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    if !writes(access) || file_type.is_some_and(|f| f != ty) {
                        continue;
                    }
                    if let Some((Seen::Disk { id, .. }, _)) = look(&p, pid, value) {
                        if id == want {
                            return Some(true);
                        }
                    }
                }
                Some(false)
            })();
            // A holder we may not look into could be writing: say so, so a
            // wait is never called hopeless on a guess.
            (pid, write.unwrap_or(true))
        })
        .collect()
}

/// True if a process with this pid exists (ours or not) and has not ended.
pub fn alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    match ended(pid) {
        Some(e) => !e,
        None => io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED),
    }
}

/// End one process. Windows has no TERM: either signal ends it at once.
pub fn signal(pid: i32, _sig: i32) -> io::Result<()> {
    if pid <= 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal pid 0 or 4",
        ));
    }
    let p = Proc::open(pid, PROCESS_TERMINATE).ok_or_else(io::Error::last_os_error)?;
    // SAFETY: the handle is open with the right to terminate.
    if unsafe { TerminateProcess(p.0, 1) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Process groups belonging to this process or any live ancestor: on Windows
/// a group is a console, so signalling one of these would kill the caller's
/// own parent shell, test runner, or host terminal.
fn protected_pgids(t: &Table, me: i32) -> HashSet<i32> {
    let mut seen = HashSet::new();
    let mut pgids = HashSet::new();
    let mut cur = me;
    for _ in 0..32 {
        if !seen.insert(cur) {
            break;
        }
        let Some(r) = t.rows.get(&cur) else {
            break;
        };
        if r.pgid > 0 {
            pgids.insert(r.pgid);
        }
        if r.ppid <= 1 {
            break;
        }
        cur = r.ppid;
    }
    pgids
}

/// End every process of this user in the group, looking again for members
/// started meanwhile. The console host is not a member and is left to end
/// by itself.
pub fn signal_group(pgid: i32, sig: i32) -> io::Result<()> {
    if pgid <= 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal process group 0 or 4",
        ));
    }
    let me = std::process::id() as i32;
    let uid = my_uid();
    let mut any = false;
    let mut last = None;
    for _ in 0..3 {
        let t = table(true)?;
        if protected_pgids(&t, me).contains(&pgid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to signal own or ancestor process group",
            ));
        }
        let members: Vec<i32> = t
            .rows
            .values()
            .filter(|r| r.pgid == pgid && r.uid == uid && r.pid != me && r.threads > 0)
            .map(|r| r.pid)
            .collect();
        if members.is_empty() {
            break;
        }
        for pid in &members {
            match signal(*pid, sig) {
                Ok(()) => any = true,
                Err(e) => last = Some(e),
            }
        }
        wait_exits(&members, Duration::from_millis(100));
    }
    match (any, last) {
        (false, Some(e)) => Err(e),
        (false, None) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no process in the group",
        )),
        _ => Ok(()),
    }
}

/// Sleep until one of `pids` exits or `timeout` passes, without polling
/// (a wait on their process handles; at most 64 are waited on, the rest are
/// looked at when it returns). Returns the pids seen to exit, including any
/// already gone when called.
pub fn wait_exits(pids: &[i32], timeout: Duration) -> Vec<i32> {
    let mut gone = Vec::new();
    let mut open: Vec<(i32, Proc)> = Vec::new();
    for &pid in pids {
        match Proc::open(pid, SYNCHRONIZE) {
            Some(p) => open.push((pid, p)),
            None => {
                if !alive(pid) {
                    gone.push(pid);
                }
            }
        }
    }
    let ended_now = |open: &[(i32, Proc)], gone: &mut Vec<i32>| {
        for (pid, p) in open {
            // SAFETY: a zero wait only reads the state.
            if unsafe { WaitForSingleObject(p.0, 0) } == WAIT_OBJECT_0 && !gone.contains(pid) {
                gone.push(*pid);
            }
        }
    };
    ended_now(&open, &mut gone);
    if !gone.is_empty() {
        return gone;
    }
    if open.is_empty() {
        std::thread::sleep(timeout);
        return gone;
    }
    let handles: Vec<Handle> = open
        .iter()
        .take(MAX_WAIT_HANDLES)
        .map(|(_, p)| p.0)
        .collect();
    let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    // SAFETY: handles holds that many live handles.
    let rc = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms) };
    if rc != WAIT_TIMEOUT {
        ended_now(&open, &mut gone);
    }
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
        assert!(!i.zombie && !i.stopped);
        assert!(usage(me).is_some());
        assert!(cwd(me).is_some());
        let a = argv(me).expect("own argv");
        assert!(!a.is_empty());
        assert_eq!(env_var(me, "path"), std::env::var("PATH").ok());
    }

    #[test]
    fn command_lines_split_as_the_c_runtime_does() {
        let v = |s: &str| split_command_line(s);
        assert_eq!(
            v(r#""C:\Program Files\Git\bin\bash.exe" -c "echo hi""#),
            [r"C:\Program Files\Git\bin\bash.exe", "-c", "echo hi"]
        );
        assert_eq!(
            v(r#"a.exe "b \"c\" d" e\f "g\\" h"#),
            ["a.exe", r#"b "c" d"#, r"e\f", r"g\", "h"]
        );
        assert_eq!(v("sleep.exe   30"), ["sleep.exe", "30"]);
        assert_eq!(v(r#"x "" y"#), ["x", "", "y"]);
    }

    #[test]
    fn verbatim_paths_are_made_plain() {
        assert_eq!(plain_path(r"\\?\C:\a\b.log"), r"C:\a\b.log");
        assert_eq!(plain_path(r"\\?\UNC\host\share\f"), r"\\host\share\f");
    }
}
