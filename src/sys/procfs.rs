//! Pure-Rust parsers for Linux `/proc` files.
//!
//! Kept platform-independent so unit tests execute on every host OS (Windows,
//! macOS and Linux) while [`super::linux`] performs the actual `/proc` reads
//! and syscalls.

use std::collections::HashMap;

/// Fields extracted from `/proc/<pid>/stat` (see `proc(5)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    pub pid: i32,
    pub comm: String,
    pub state: char,
    pub ppid: i32,
    pub pgid: i32,
    /// User-mode CPU time, clock ticks (field 14).
    pub utime: u64,
    /// Kernel-mode CPU time, clock ticks (field 15).
    pub stime: u64,
    /// Waited-for children user-mode CPU time, clock ticks (field 16).
    pub cutime: u64,
    /// Waited-for children kernel-mode CPU time, clock ticks (field 17).
    pub cstime: u64,
    /// Process start time in clock ticks after system boot (field 22).
    pub starttime: u64,
}

impl ProcStat {
    pub fn is_zombie(&self) -> bool {
        matches!(self.state, 'Z' | 'X')
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self.state, 'T' | 't')
    }

    /// Start time as microseconds since the Unix epoch.
    pub fn start_us(&self, btime_secs: u64, clk_tck: u64) -> u64 {
        let hz = clk_tck.max(1) as u128;
        let offset_us = (self.starttime as u128 * 1_000_000 / hz) as u64;
        btime_secs
            .saturating_mul(1_000_000)
            .saturating_add(offset_us)
    }

    /// Cumulative CPU time (user + system, including reaped children), in nanoseconds.
    pub fn cpu_ns(&self, clk_tck: u64) -> u64 {
        let hz = clk_tck.max(1) as u128;
        let ticks = self
            .utime
            .saturating_add(self.stime)
            .saturating_add(self.cutime)
            .saturating_add(self.cstime);
        (ticks as u128 * 1_000_000_000 / hz) as u64
    }
}

/// Parse a numeric `/proc` directory entry name as a positive pid.
pub fn parse_pid_name(name: &str) -> Option<i32> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    name.parse::<i32>().ok().filter(|&p| p > 0)
}

/// Parse `/proc/<pid>/stat`.
///
/// The process name (`comm`, field 2) is enclosed in parentheses and may itself
/// contain spaces or `)` characters, so parsing anchors on the first `(` and
/// the last `)` before splitting the remaining fields (starting at field 3,
/// `state`).
pub fn parse_stat(text: &str) -> Option<ProcStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = text[..open].trim().parse::<i32>().ok()?;
    let comm = text[open + 1..close].to_string();
    let fields: Vec<&str> = text[close + 1..].split_ascii_whitespace().collect();
    // fields[0] is field 3 (state); field 22 (starttime) is fields[19].
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0].chars().next()?;
    let ppid = fields[1].parse::<i32>().ok()?;
    let pgid = fields[2].parse::<i32>().ok()?;
    let utime = fields[11].parse::<u64>().ok()?;
    let stime = fields[12].parse::<u64>().ok()?;
    let cutime = fields[13].parse::<i64>().ok()?.max(0) as u64;
    let cstime = fields[14].parse::<i64>().ok()?.max(0) as u64;
    let starttime = fields[19].parse::<u64>().ok()?;
    Some(ProcStat {
        pid,
        comm,
        state,
        ppid,
        pgid,
        utime,
        stime,
        cutime,
        cstime,
        starttime,
    })
}

/// Parse system boot time (`btime <unix-secs>`) from `/proc/stat`.
pub fn parse_btime(proc_stat: &str) -> Option<u64> {
    for line in proc_stat.lines() {
        if let Some(rest) = line.strip_prefix("btime ") {
            if let Ok(secs) = rest.trim().parse::<u64>() {
                return Some(secs);
            }
        }
    }
    None
}

/// Stable per-boot process identity token built from `/proc/sys/kernel/random/boot_id`
/// and `/proc/<pid>/stat` field 22 (`starttime` in monotonic ticks since boot).
/// Immune to wall-clock steps (`btime` shifts in `/proc/stat`), while changing on
/// pid reuse or reboot.
pub fn start_id(boot_id: &str, starttime: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in boot_id.trim().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for b in starttime.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.max(1)
}

/// Parse storage bytes (`read_bytes + write_bytes`) from `/proc/<pid>/io`.
///
/// Using storage-layer `read_bytes`/`write_bytes` rather than `rchar`/`wchar`
/// matches macOS `proc_pid_rusage` storage counters so pipes, sockets and
/// page-cache reads in a poll loop do not look like disk activity.
pub fn parse_io_bytes(text: &str) -> u64 {
    let mut read_bytes = 0u64;
    let mut write_bytes = 0u64;
    for line in text.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let n = val.trim().parse::<u64>().unwrap_or(0);
        match key.trim() {
            "read_bytes" => read_bytes = n,
            "write_bytes" => write_bytes = n,
            _ => {}
        }
    }
    read_bytes.saturating_add(write_bytes)
}

/// Parse `/proc/<pid>/fdinfo/<fd>` and return whether the descriptor was opened
/// with write access (`O_WRONLY = 1` or `O_RDWR = 2` in octal `flags:`).
pub fn parse_fdinfo_writable(text: &str) -> bool {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("flags:") {
            if let Ok(flags) = u32::from_str_radix(rest.trim(), 8) {
                return (flags & 0o3) != 0;
            }
        }
    }
    false
}

/// Strip Linux's ` (deleted)` suffix from `/proc/<pid>/exe`, `/cwd`, or `/fd/*`
/// symlink targets, returning `(clean_path, was_deleted)`.
pub fn strip_deleted(target: &str) -> (String, bool) {
    match target.strip_suffix(" (deleted)") {
        Some(path) => (path.to_string(), true),
        None => (target.to_string(), false),
    }
}

/// Classification of a `/proc/<pid>/fd/<n>` symlink target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FdTarget {
    Pipe,
    Socket(u64),
    Path { path: String, deleted: bool },
    Other,
}

/// Classify the target string returned by `readlink("/proc/<pid>/fd/<n>")`.
pub fn classify_fd_target(target: &str) -> FdTarget {
    if target.starts_with("pipe:[") {
        return FdTarget::Pipe;
    }
    if let Some(rest) = target.strip_prefix("socket:[") {
        if let Some(ino_str) = rest.strip_suffix(']') {
            if let Ok(ino) = ino_str.parse::<u64>() {
                return FdTarget::Socket(ino);
            }
        }
        return FdTarget::Other;
    }
    if target.starts_with('/') {
        let (path, deleted) = strip_deleted(target);
        return FdTarget::Path { path, deleted };
    }
    FdTarget::Other
}

/// One TCP socket entry from `/proc/net/tcp` or `/proc/net/tcp6`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpEntry {
    pub listen: bool,
    pub connected: bool,
    pub local_port: u16,
    pub remote_port: u16,
}

fn parse_hex_port(addr: &str) -> Option<u16> {
    let (_, port_hex) = addr.rsplit_once(':')?;
    u16::from_str_radix(port_hex, 16).ok()
}

/// Parse `/proc/net/tcp` or `/proc/net/tcp6` into an `inode -> TcpEntry` map.
///
/// Linux TCP states (`include/net/tcp_states.h`): `0x0A` is `TCP_LISTEN` and
/// `0x07` is `TCP_CLOSE`; every other state represents a socket with a peer.
pub fn parse_proc_net_tcp(text: &str, out: &mut HashMap<u64, TcpEntry>) {
    const TCP_CLOSE: u8 = 0x07;
    const TCP_LISTEN: u8 = 0x0A;

    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_ascii_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        let Some(local_port) = parse_hex_port(cols[1]) else {
            continue;
        };
        let Some(remote_port) = parse_hex_port(cols[2]) else {
            continue;
        };
        let Ok(state) = u8::from_str_radix(cols[3], 16) else {
            continue;
        };
        let Ok(inode) = cols[9].parse::<u64>() else {
            continue;
        };
        if inode == 0 {
            continue;
        }
        out.insert(
            inode,
            TcpEntry {
                listen: state == TCP_LISTEN,
                connected: state != TCP_LISTEN && state != TCP_CLOSE,
                local_port,
                remote_port,
            },
        );
    }
}

/// Parse NUL-delimited `/proc/<pid>/cmdline` bytes into argument strings.
pub fn parse_cmdline(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.is_empty() || bytes.iter().all(|&b| b == 0) {
        return None;
    }
    let body = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    let args: Vec<String> = body
        .split(|&b| b == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

/// Look up `name` in NUL-delimited `/proc/<pid>/environ` bytes.
pub fn parse_env_var(bytes: &[u8], name: &str) -> Option<String> {
    if name.is_empty() || bytes.is_empty() {
        return None;
    }
    let prefix = name.as_bytes();
    for entry in bytes.split(|&b| b == 0) {
        if let Some(rest) = entry.strip_prefix(prefix) {
            if let Some(val) = rest.strip_prefix(b"=") {
                return Some(String::from_utf8_lossy(val).into_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pid_names() {
        assert_eq!(parse_pid_name("1"), Some(1));
        assert_eq!(parse_pid_name("4194304"), Some(4_194_304));
        assert_eq!(parse_pid_name("0"), None);
        assert_eq!(parse_pid_name("-5"), None);
        assert_eq!(parse_pid_name("self"), None);
        assert_eq!(parse_pid_name("123a"), None);
        assert_eq!(parse_pid_name(""), None);
    }

    #[test]
    fn parses_stat_with_spaces_and_parens_in_comm() {
        let line = "4210 (my (weird) proc) S 100 4210 4210 0 -1 4194304 10 0 0 0 150 50 25 10 20 0 1 0 98765 123456 100\n";
        let st = parse_stat(line).expect("stat");
        assert_eq!(st.pid, 4210);
        assert_eq!(st.comm, "my (weird) proc");
        assert_eq!(st.state, 'S');
        assert_eq!(st.ppid, 100);
        assert_eq!(st.pgid, 4210);
        assert_eq!(
            (st.utime, st.stime, st.cutime, st.cstime),
            (150, 50, 25, 10)
        );
        assert_eq!(st.starttime, 98765);
        assert!(!st.is_zombie());
        assert!(!st.is_stopped());
        assert_eq!(st.start_us(1_700_000_000, 100), 1_700_000_987_650_000);
        assert_eq!(st.cpu_ns(100), 2_350_000_000);
    }

    #[test]
    fn recognizes_zombie_and_stopped_states() {
        let z = parse_stat("12 (dead) Z 1 12 12 0 -1 0 0 0 0 0 0 0 -1 -1 20 0 1 0 10\n").unwrap();
        assert!(z.is_zombie());
        assert!(!z.is_stopped());
        assert_eq!((z.cutime, z.cstime), (0, 0));

        let t = parse_stat("13 (paused) T 1 13 13 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 10\n").unwrap();
        assert!(!t.is_zombie());
        assert!(t.is_stopped());

        let tr = parse_stat("14 (traced) t 1 14 14 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 10\n").unwrap();
        assert!(tr.is_stopped());
    }

    #[test]
    fn parses_btime_and_io() {
        let proc_stat = "cpu  10 0 5 1000\nintr 123\nbtime 1765000000\nprocesses 500\n";
        assert_eq!(parse_btime(proc_stat), Some(1_765_000_000));
        assert_eq!(parse_btime("cpu 1 2 3\n"), None);

        let io = "\
rchar: 999999
wchar: 888888
syscr: 40
syscw: 20
read_bytes: 4096
write_bytes: 12288
cancelled_write_bytes: 0
";
        assert_eq!(parse_io_bytes(io), 16_384);
    }

    #[test]
    fn parses_fdinfo_and_fd_targets() {
        assert!(!parse_fdinfo_writable("pos:\t0\nflags:\t0100000\n"));
        assert!(parse_fdinfo_writable("pos:\t0\nflags:\t0100001\n"));
        assert!(parse_fdinfo_writable("pos:\t12\nflags:\t0102002\n"));
        assert!(!parse_fdinfo_writable("pos:\t0\n"));

        assert_eq!(classify_fd_target("pipe:[98765]"), FdTarget::Pipe);
        assert_eq!(
            classify_fd_target("socket:[123456]"),
            FdTarget::Socket(123456)
        );
        assert_eq!(
            classify_fd_target("/tmp/claude-1000/p/s/tasks/t1.output"),
            FdTarget::Path {
                path: "/tmp/claude-1000/p/s/tasks/t1.output".into(),
                deleted: false,
            }
        );
        assert_eq!(
            classify_fd_target("/tmp/out.log (deleted)"),
            FdTarget::Path {
                path: "/tmp/out.log".into(),
                deleted: true,
            }
        );
        assert_eq!(
            classify_fd_target("anon_inode:[eventpoll]"),
            FdTarget::Other
        );
    }

    #[test]
    fn parses_proc_net_tcp_and_tcp6() {
        let tcp4 = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 55101 1 0000000000000000 100 0 0 10 0
   1: 0100007F:C350 0100007F:1435 01 00000000:00000000 00:00000000 00000000  1000        0 55102 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:C351 0100007F:1435 07 00000000:00000000 00:00000000 00000000  1000        0 55103 1 0000000000000000 20 4 30 10 -1
   3: 0100007F:C352 0100007F:1435 06 00000000:00000000 00:00000000 00000000     0        0 0 1 0000000000000000
";
        let tcp6 = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 66201 1 0000000000000000 100 0 0 10 0
";
        let mut map = HashMap::new();
        parse_proc_net_tcp(tcp4, &mut map);
        parse_proc_net_tcp(tcp6, &mut map);

        assert_eq!(
            map.get(&55101),
            Some(&TcpEntry {
                listen: true,
                connected: false,
                local_port: 5173,
                remote_port: 0,
            })
        );
        assert_eq!(
            map.get(&55102),
            Some(&TcpEntry {
                listen: false,
                connected: true,
                local_port: 50000,
                remote_port: 5173,
            })
        );
        assert_eq!(
            map.get(&55103),
            Some(&TcpEntry {
                listen: false,
                connected: false,
                local_port: 50001,
                remote_port: 5173,
            })
        );
        assert!(!map.contains_key(&0));
        assert_eq!(
            map.get(&66201),
            Some(&TcpEntry {
                listen: true,
                connected: false,
                local_port: 8080,
                remote_port: 0,
            })
        );
    }

    #[test]
    fn parses_cmdline_and_environ() {
        assert_eq!(
            parse_cmdline(b"/bin/sleep\x0030\0"),
            Some(vec!["/bin/sleep".into(), "30".into()])
        );
        assert_eq!(
            parse_cmdline(b"sh\0-c\0\0"),
            Some(vec!["sh".into(), "-c".into(), String::new()])
        );
        assert_eq!(parse_cmdline(b""), None);
        assert_eq!(parse_cmdline(b"\0\0"), None);

        let env =
            b"PATH=/usr/bin\0CLAUDE_CODE_SESSION_ID=abc=123\0CLAUDE_CODE_SESSION_ID_EXTRA=no\0";
        assert_eq!(parse_env_var(env, "PATH").as_deref(), Some("/usr/bin"));
        assert_eq!(
            parse_env_var(env, "CLAUDE_CODE_SESSION_ID").as_deref(),
            Some("abc=123")
        );
        assert_eq!(parse_env_var(env, "CLAUDE_CODE_SESSION"), None);
        assert_eq!(parse_env_var(env, "MISSING"), None);
    }

    #[test]
    fn start_id_is_immune_to_wall_clock_step() {
        let line =
            "4210 (bash) S 100 4210 4210 0 -1 4194304 10 0 0 0 0 0 0 0 20 0 1 0 98765 123456 100\n";
        let st = parse_stat(line).unwrap();
        let boot = "11111111-2222-3333-4444-555555555555";
        let us_before = st.start_us(1_700_000_000, 100);
        let us_after_step = st.start_us(1_700_003_600, 100);
        assert_ne!(us_before, us_after_step);
        // Identity token depends only on boot_id and monotonic starttime ticks.
        let id1 = start_id(boot, st.starttime);
        let id2 = start_id(boot, st.starttime);
        assert_eq!(id1, id2);
        assert_ne!(id1, 0);
        assert_ne!(id1, start_id(boot, st.starttime + 1));
        assert_ne!(
            id1,
            start_id("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", st.starttime)
        );
    }
}
