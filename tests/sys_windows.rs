//! Check the Windows structure offsets and the console grouping against live
//! processes we start.
#![cfg(all(windows, target_pointer_width = "64"))]

use std::io::Write;
use std::net::TcpListener;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use vigil::sys::{self, Fd};

/// No window, and so a console of its own: how Claude Code starts a shell.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn system32(name: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32\{name}")
}

/// A child that only waits (about `secs` seconds), with its own console.
fn waiter(secs: u32) -> Command {
    let mut c = Command::new(system32("cmd.exe"));
    c.args(["/d", "/c"])
        .raw_arg(format!(
            "\"{}\" -n {} 127.0.0.1 >nul",
            system32("ping.exe"),
            secs + 1
        ))
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    c
}

fn wait_for<T>(what: &str, f: impl Fn() -> Option<T>) -> T {
    for _ in 0..100 {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out: {what}");
}

#[test]
fn child_identity_argv_and_cwd() {
    let dir = std::env::temp_dir();
    let mut child = waiter(30).current_dir(&dir).spawn().unwrap();
    let pid = child.id() as i32;
    let i = sys::info(pid).unwrap();
    assert_eq!(i.ppid, std::process::id() as i32);
    assert_eq!(i.comm, "cmd");
    assert_eq!(i.uid, sys::my_uid());
    let argv = sys::argv(pid).unwrap();
    assert!(
        argv[0].to_ascii_lowercase().ends_with("cmd.exe"),
        "{argv:?}"
    );
    assert_eq!(&argv[1..3], ["/d", "/c"]);
    let cwd = sys::cwd(pid).unwrap();
    assert!(
        vigil::paths::same(&cwd, &dir.to_string_lossy()),
        "{cwd} is not {dir:?}"
    );
    assert_eq!(
        sys::env_var(pid, "SystemRoot"),
        std::env::var("SystemRoot").ok()
    );
    assert_eq!(sys::env_var(pid, "VIGIL_NOT_SET_ANYWHERE"), None);
    child.kill().unwrap();
    child.wait().unwrap();
}

// The shell is killed and waited for below; on a failed look before that it
// ends by itself within half a minute.
#[allow(clippy::zombie_processes)]
#[test]
fn a_console_is_a_group_that_outlives_its_shell() {
    let mut shell = waiter(30).spawn().unwrap();
    let pid = shell.id() as i32;
    // The shell made the console: it leads, and its child is in its group.
    let ping = wait_for("ping starts", || {
        let pids = sys::all_pids().ok()?;
        pids.into_iter()
            .filter_map(sys::info)
            .find(|p| p.comm.eq_ignore_ascii_case("ping") && p.ppid == pid)
    });
    let leader = sys::info(pid);
    let me = sys::info(std::process::id() as i32);
    // The shell goes; the group keeps its number, and the child is an orphan.
    shell.kill().unwrap();
    shell.wait().unwrap();
    assert_eq!(leader.unwrap().pgid, pid);
    assert_eq!(ping.pgid, pid);
    // This test's own process is in another group.
    assert_ne!(me.unwrap().pgid, pid);
    let left = wait_for("the shell is gone", || {
        sys::all_pids().ok()?;
        match sys::info(pid) {
            None => sys::info(ping.pid),
            Some(_) => None,
        }
    });
    assert_eq!(left.pgid, pid);
    assert_eq!(left.ppid, 1);
    // Ending the group ends the child.
    sys::signal_group(pid, sys::SIGTERM).unwrap();
    let gone = sys::wait_exits(&[ping.pid], Duration::from_secs(5));
    assert_eq!(gone, vec![ping.pid]);
    assert!(!sys::alive(ping.pid));
}

#[test]
fn file_fds_show_path_size_and_write() {
    let dir = std::env::temp_dir().join(format!("vigil-sys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.log");
    let mut f = std::fs::File::create(&out).unwrap();
    f.write_all(b"hello\n").unwrap();
    let mut child = Command::new(system32("ping.exe"))
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(f.try_clone().unwrap()))
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let fds = sys::fds(pid).unwrap();
    match fds.iter().find(|d| d.number() == 1).unwrap() {
        Fd::File {
            path,
            write,
            size,
            unlinked,
            ..
        } => {
            assert!(
                // The temp folder may be named in its short form.
                vigil::paths::same(path, &vigil::paths::real(&out.to_string_lossy())),
                "{path} is not {out:?}"
            );
            assert!(*write);
            assert!(*size >= 6);
            assert!(!*unlinked);
        }
        other => panic!("fd 1 is {other:?}"),
    }
    // The file's holders: the child writes it (this test's own handle is
    // left out).
    let holders = sys::file_holders(&out.to_string_lossy());
    assert!(holders.contains(&(pid, true)), "{holders:?}");
    child.kill().unwrap();
    child.wait().unwrap();
    // A reader is a holder that does not write.
    let mut reader = Command::new(system32("ping.exe"))
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::from(std::fs::File::open(&out).unwrap()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    drop(f);
    let holders = sys::file_holders(&out.to_string_lossy());
    assert_eq!(holders, vec![(reader.id() as i32, false)]);
    reader.kill().unwrap();
    reader.wait().unwrap();
    assert!(sys::file_holders(&out.to_string_lossy()).is_empty());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_pipe_with_a_blocked_reader_does_not_hang_the_look() {
    // The child reads its standard input, a pipe nobody writes to: a query
    // on that handle would wait for the read. Its output is the same kind
    // of pipe. Looking must come back.
    let mut child = Command::new(system32("findstr.exe"))
        .arg("x")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t = std::time::Instant::now();
    let fds = sys::fds(child.id() as i32).unwrap();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert!(
        matches!(fds.iter().find(|d| d.number() == 1), Some(Fd::Pipe { .. })),
        "{fds:?}"
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn sockets_show_listen_and_connected_ports() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let (_s, _) = l.accept().unwrap();
    let l6 = TcpListener::bind("[::1]:0").ok();
    std::thread::sleep(Duration::from_millis(300)); // past the table's reuse
    let me = std::process::id() as i32;
    let socks: Vec<Fd> = sys::fds(me)
        .unwrap()
        .into_iter()
        .filter(|d| matches!(d, Fd::Socket { .. }))
        .collect();
    assert!(
        socks.iter().any(
            |d| matches!(d, Fd::Socket { listen: true, local_port, .. } if *local_port == port)
        ),
        "{socks:?}"
    );
    let cport = c.local_addr().unwrap().port();
    assert!(
        socks.iter().any(|d| matches!(d, Fd::Socket { connected: true, local_port, remote_port, .. } if *local_port == cport && *remote_port == port)),
        "{socks:?}"
    );
    if let Some(l6) = l6 {
        let p6 = l6.local_addr().unwrap().port();
        assert!(
            socks.iter().any(
                |d| matches!(d, Fd::Socket { listen: true, local_port, .. } if *local_port == p6)
            ),
            "{socks:?}"
        );
    }
}

#[test]
fn usage_counts_cpu_and_the_wait_sees_exit() {
    // This process burns CPU and writes a file: both counters move.
    let before = sys::usage(std::process::id() as i32).unwrap();
    let end = std::time::Instant::now() + Duration::from_millis(300);
    let mut x = 0u64;
    while std::time::Instant::now() < end {
        x = std::hint::black_box(x.wrapping_add(1));
    }
    let f = std::env::temp_dir().join(format!("vigil-usage-{}", std::process::id()));
    std::fs::write(&f, vec![b'x'; 100_000]).unwrap();
    std::fs::remove_file(&f).ok();
    let after = sys::usage(std::process::id() as i32).unwrap();
    assert!(
        after.cpu_ns - before.cpu_ns > 100_000_000,
        "cpu {}",
        after.cpu_ns - before.cpu_ns
    );
    assert!(after.disk_bytes - before.disk_bytes >= 100_000);

    let child = waiter(1).spawn().unwrap();
    let pid = child.id() as i32;
    let t = std::time::Instant::now();
    let gone = sys::wait_exits(&[pid], Duration::from_secs(10));
    assert_eq!(gone, vec![pid]);
    assert!(t.elapsed() < Duration::from_secs(8));
    assert!(sys::info(pid).is_none());
    drop(child);
    // A pid that never was is gone at once; nothing to wait on sleeps.
    let t = std::time::Instant::now();
    assert!(sys::wait_exits(&[], Duration::from_millis(200)).is_empty());
    assert!(t.elapsed() >= Duration::from_millis(150));
}

#[test]
fn console_hosts_are_not_listed() {
    // A console host serves a group and is no member of it: listed, it was
    // registered as a second leftover of the call whose shell had gone.
    let mut shell = waiter(5).spawn().unwrap();
    let listed = sys::all_pids().unwrap();
    let hosts: Vec<_> = listed
        .iter()
        .filter_map(|p| sys::info(*p))
        .filter(|p| p.comm.eq_ignore_ascii_case("conhost"))
        .collect();
    shell.kill().unwrap();
    shell.wait().unwrap();
    assert!(listed.contains(&(shell.id() as i32)));
    assert!(hosts.is_empty(), "{hosts:?}");
}

// A reinstall on Windows renames the running program's file away and puts
// the new build at its name: the process is then known to run an old build.
#[test]
fn a_replaced_program_is_seen_as_replaced() {
    use vigil::procs::{exe, Exe};
    let dir = std::env::temp_dir().join(format!("vigil-prog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ping = system32("ping.exe");
    let at = dir.join("tool.exe");
    std::fs::copy(&ping, &at).unwrap();
    let mut child = Command::new(&at)
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let before = sys::program(pid).expect("the program is read");
    assert!(
        // The name it was started under, which may be in the short form.
        vigil::paths::same(
            &vigil::paths::real(&before.path),
            &vigil::paths::real(&at.to_string_lossy())
        ),
        "{before:?}"
    );
    assert_eq!(exe(pid), Exe::Current);
    // Renamed away with nothing at its name: nothing is claimed.
    std::fs::rename(&at, dir.join("tool.old.exe")).unwrap();
    assert_eq!(exe(pid), Exe::Unknown);
    // The new build takes the name.
    std::fs::copy(&ping, &at).unwrap();
    assert_eq!(exe(pid), Exe::Replaced);
    let after = sys::program(pid).unwrap();
    assert!(vigil::paths::same(&after.path, &before.path), "{after:?}");
    assert_eq!((after.dev, after.ino), (before.dev, before.ino));
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// A file deleted while a process still writes to it is shown as unlinked.
#[test]
fn a_file_deleted_while_open_is_unlinked() {
    let dir = std::env::temp_dir().join(format!("vigil-unlink-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("gone.log");
    let f = std::fs::File::create(&out).unwrap();
    let mut child = Command::new(system32("ping.exe"))
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(f))
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    std::fs::remove_file(&out).unwrap();
    let fds = sys::fds(pid).unwrap();
    match fds.iter().find(|d| d.number() == 1) {
        Some(Fd::File { unlinked, .. }) => assert!(*unlinked, "{fds:?}"),
        other => panic!("fd 1 is {other:?}"),
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn signal_group_refuses_own_console_group() {
    let me = sys::info(std::process::id() as i32).expect("own process info");
    let err = sys::signal_group(me.pgid, sys::SIGKILL)
        .expect_err("must never terminate own/host console group");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
}
