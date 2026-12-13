//! Check the Linux `/proc` and `pidfd_open` backend against live processes.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::Duration;
use vigil::sys::{self, Fd};

#[test]
fn child_identity_argv_and_cwd() {
    let dir = std::env::temp_dir();
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .current_dir(&dir)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let i = sys::info(pid).unwrap();
    assert_eq!(i.ppid, std::process::id() as i32);
    assert_eq!(i.comm, "sleep");
    assert_eq!(sys::argv(pid).unwrap(), vec!["/bin/sleep", "30"]);
    let cwd = sys::cwd(pid).unwrap();
    let want = std::fs::canonicalize(&dir).unwrap();
    assert_eq!(std::path::Path::new(&cwd), want.as_path());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn file_fds_show_path_size_write_and_unlink() {
    let dir = std::env::temp_dir().join(format!("vigil-sys-linux-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.log");
    let mut f = std::fs::File::create(&out).unwrap();
    f.write_all(b"hello\n").unwrap();
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .stdout(Stdio::from(f.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let real = std::fs::canonicalize(&out).unwrap();
    let find = || {
        sys::fds(pid)
            .unwrap()
            .into_iter()
            .find(|d| d.number() == 1)
            .unwrap()
    };
    match find() {
        Fd::File {
            path,
            write,
            size,
            unlinked,
            ..
        } => {
            assert_eq!(std::path::Path::new(&path), real.as_path());
            assert!(write);
            assert_eq!(size, 6);
            assert!(!unlinked);
        }
        other => panic!("fd 1 is {other:?}"),
    }
    std::fs::remove_file(&out).unwrap();
    match find() {
        Fd::File { unlinked, .. } => assert!(unlinked),
        other => panic!("fd 1 is {other:?}"),
    }
    child.kill().unwrap();
    child.wait().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn sockets_show_listen_and_connected_ports() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let (_s, _) = l.accept().unwrap();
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
}

#[test]
fn usage_counts_cpu_and_pidfd_sees_exit() {
    let mut busy = Command::new("/bin/sh")
        .args(["-c", "i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done"])
        .spawn()
        .unwrap();
    let pid = busy.id() as i32;
    std::thread::sleep(Duration::from_millis(300));
    let u = sys::usage(pid).unwrap();
    assert!(u.cpu_ns > 50_000_000, "cpu {}", u.cpu_ns);
    busy.kill().unwrap();
    busy.wait().unwrap();

    let mut child = Command::new("/bin/sleep").arg("1").spawn().unwrap();
    let pid = child.id() as i32;
    let t = std::time::Instant::now();
    let gone = sys::wait_exits(&[pid], Duration::from_secs(5));
    assert_eq!(gone, vec![pid]);
    assert!(t.elapsed() < Duration::from_secs(3));
    let _ = child.wait();
}

#[test]
fn program_is_the_exe_even_once_deleted() {
    let dir = std::env::temp_dir().join(format!("vigil-exe-linux-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let prog = dir.join("vigil-copy");
    std::fs::copy(env!("CARGO_BIN_EXE_vigil"), &prog).unwrap();
    let mut child = Command::new(&prog)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    std::thread::sleep(Duration::from_millis(200));
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(&prog).unwrap();
    let p = sys::program(pid).unwrap();
    assert_eq!(std::path::Path::new(&p.path), prog.as_path());
    assert_eq!((p.dev, p.ino, p.links), (m.dev(), m.ino(), 1));
    std::fs::remove_file(&prog).unwrap();
    let p = sys::program(pid).unwrap();
    assert_eq!((p.ino, p.links), (m.ino(), 0));
    assert_eq!(std::path::Path::new(&p.path), prog.as_path());
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(sys::program(pid), None);
    std::fs::remove_dir_all(&dir).ok();
}
