//! Pass #2 Adversarial QA regression tests (`VG-P2-3`, `VG-P2-4`, `VG-P2-5`):
//! - VG-P2-3: Corrupt JSON detection in `ready` (exit 1) & fail-closed decisions
//! - VG-P2-4: 4-process `agy-queue` 16/16 concurrency, atomic `Store::create`,
//!   and `Store::with_lock` returning `TimedOut` instead of running unlocked
//! - VG-P2-5: Unconditional Windows device-path refusal & drive-relative `C:foo`

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::Duration;
use vigil::json::{parse, Value};
use vigil::model::{Activity, Group, Member, Session};
use vigil::store::Store;

fn tmp_root(name: &str) -> PathBuf {
    let base = PathBuf::from(vigil::paths::native(
        &std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
            .unwrap()
            .to_string_lossy(),
    ))
    .join(format!("p2-qa-sr-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn run_cli(
    state: &Path,
    cwd: &Path,
    now: u64,
    extra_env: &[(&str, &str)],
    args: &[&str],
    stdin: Option<&str>,
) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
    c.args(args)
        .env("VIGIL_STATE_DIR", state)
        .env("VIGIL_NOW", now.to_string())
        .env("VIGIL_SAMPLE_SECS", "1")
        .env("CLAUDE_CONFIG_DIR", cwd.join("no-claude-cfg"))
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("AGY_PID")
        .env_remove("ANTIGRAVITY_PID")
        .env_remove("VIGIL_HOST_PID")
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    for (k, v) in extra_env {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap();
    if let Some(body) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_sleeper(cwd: &Path) -> ChildGuard {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("ping");
        c.args(["-n", "60", "127.0.0.1"]);
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(unix)]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sleep");
        c.arg("60");
        c.process_group(0);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ChildGuard(cmd.spawn().expect("spawn isolated sleeper"))
}

#[test]
fn vg_p2_3_corrupt_state_ready_exit_1_and_fail_closed_decisions() {
    let root = tmp_root("vg3");
    let state = root.join("state");
    let repo = root.join("repo");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let st = Store::at(&state);
    let now = 2_000_000_000u64;

    // 1. `Store::read_checked` distinguishes NotFound from corrupt JSON.
    assert_eq!(st.read_checked("groups", "missing"), Ok(None));
    for dir in ["groups", "decisions", "sessions", "activity"] {
        std::fs::create_dir_all(state.join(dir)).unwrap();
    }
    std::fs::write(
        state.join("groups").join("g1.json"),
        r#"{"id":"g1","class":"task","trunc"#,
    )
    .unwrap();
    std::fs::write(
        state.join("decisions").join("g1.json"),
        r#"{"id":"g1","keep":tr"#,
    )
    .unwrap();
    std::fs::write(state.join("sessions").join("s1.json"), "{broken").unwrap();
    std::fs::write(state.join("activity").join("a1.json"), "not-json").unwrap();

    assert!(st.read_checked("groups", "g1").is_err());
    assert!(st.read_checked("decisions", "g1").is_err());
    assert!(st.read_checked("sessions", "s1").is_err());
    assert!(st.read_checked("activity", "a1").is_err());

    // 2. `vigil ready --json` exits 1 with health=ERROR, state=corrupt, naming files.
    let (rc, out, err) = run_cli(&state, &repo, now, &[], &["ready", "--json"], None);
    assert_eq!(rc, 1, "ready must exit 1 on corrupt state: {out}{err}");
    let doc = parse(&out).unwrap();
    assert_eq!(doc.get("ready").and_then(Value::as_bool), Some(false));
    assert_eq!(doc.get("health").and_then(Value::as_str), Some("ERROR"));
    assert_eq!(doc.get("state").and_then(Value::as_str), Some("corrupt"));
    let summary = doc.get("summary").and_then(Value::as_str).unwrap();
    for want in [
        "groups/g1.json",
        "decisions/g1.json",
        "sessions/s1.json",
        "activity/a1.json",
    ] {
        assert!(
            summary.contains(want),
            "missing {want} in summary: {summary}"
        );
    }

    // 3. Fail-closed automatic kill when decisions/<id>.json is corrupt.
    let state2 = root.join("state2");
    std::fs::create_dir_all(state2.join("decisions")).unwrap();
    let st2 = Store::at(&state2);
    let mut sleeper = spawn_sleeper(&repo);
    let sinfo = vigil::sys::info(sleeper.0.id() as i32).expect("sleeper proc info");
    Session {
        id: "sess-old".into(),
        host: "agy".into(),
        project: repo.display().to_string(),
        started: now - 5000,
        ended: now - 4000,
        ..Session::default()
    }
    .save(&st2)
    .unwrap();
    Group {
        id: "g-corrupt-dec".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-old".into(),
        agent: "main".into(),
        project: repo.display().to_string(),
        command: "ping -n 60 127.0.0.1".into(),
        registered: now - 4500,
        pgid: sinfo.pgid,
        uid: sinfo.uid,
        members: vec![Member::from_proc(&sinfo)],
        ..Group::default()
    }
    .save(&st2)
    .unwrap();
    Activity {
        id: "g-corrupt-dec".into(),
        sampled_at: now - 10,
        first_seen: now - 4500,
        last_active: now - 4000,
        idle_samples: 10,
        ..Activity::default()
    }
    .save(&st2)
    .unwrap();
    std::fs::write(
        state2.join("decisions").join("g-corrupt-dec.json"),
        r#"{"id":"g-corrupt-dec","keep":tr"#,
    )
    .unwrap();

    assert!(vigil::detect::session_ended_due(&st2, now).is_empty());
    assert!(vigil::kill::kill(
        &st2,
        &vigil::kill::Request {
            id: "g-corrupt-dec",
            by: "rule: session ended 1h",
            reason: "ended",
            unowned: false,
        },
    )
    .is_err());
    let (wc, wout, werr) = run_cli(&state2, &repo, now, &[], &["watch", "--once"], None);
    assert_eq!(wc, 0, "{wout}{werr}");
    assert!(
        sleeper.0.try_wait().unwrap().is_none(),
        "watch --once killed process despite corrupt decision file!"
    );

    drop(sleeper);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn vg_p2_4_agy_queue_4proc_concurrency_atomic_create_and_with_lock_timeout() {
    let root = tmp_root("vg4");
    let state = root.join("state");
    let repo = root.join("repo");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let st = Store::at(&state);
    let now = 2_000_000_000u64;

    // 1. 4 concurrent `vigil hook --host agy post-tool` workers x 4 items = 16/16.
    st.write(
        "polls",
        "sess-race-main",
        &Value::obj(vec![
            ("session", Value::str("sess-race")),
            ("agent", Value::str("main")),
            ("agent_type", Value::str("")),
            ("at", Value::uint(now - 5)),
            (
                "times",
                Value::Array(vec![
                    Value::str((now - 10).to_string()),
                    Value::str((now - 5).to_string()),
                ]),
            ),
            ("last", Value::str("sleep 10")),
            ("flagged_at", Value::uint(now - 5)),
            ("flagged_n", Value::uint(2)),
            ("n", Value::uint(2)),
        ]),
    )
    .unwrap();
    Session {
        id: "sess-race".into(),
        host: "agy".into(),
        project: repo.display().to_string(),
        started: now - 100,
        nudged: true,
        ..Session::default()
    }
    .save(&st)
    .unwrap();

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for worker in 0..4usize {
        let state_w = state.clone();
        let repo_w = repo.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            for iter in 0..4usize {
                let tid = format!("w{worker}-i{iter}");
                let payload = Value::obj(vec![
                    ("hookEventName", Value::str("PostToolUse")),
                    ("conversationId", Value::str("sess-race")),
                    ("cwd", Value::str(repo_w.display().to_string())),
                    (
                        "toolCall",
                        Value::obj(vec![
                            ("id", Value::str(&tid)),
                            ("name", Value::str("run_command")),
                            (
                                "args",
                                Value::obj(vec![
                                    ("CommandLine", Value::str("sleep 10")),
                                    ("IsDaemon", Value::Bool(true)),
                                ]),
                            ),
                        ]),
                    ),
                ])
                .to_json();
                let (code, _, err) = run_cli(
                    &state_w,
                    &repo_w,
                    now,
                    &[("VIGIL_POLL_COUNT", "2")],
                    &["hook", "--host", "agy", "post-tool"],
                    Some(&payload),
                );
                assert_eq!(code, 0, "worker {worker} iter {iter}: {err}");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let q = st
        .read_checked("agy-queue", "sess-race")
        .expect("agy-queue must be valid JSON")
        .expect("agy-queue must exist");
    let items = vigil::store::strs(&q, "items");
    assert_eq!(items.len(), 16, "lost updates: {}/16", items.len());

    // 2. Atomic `Store::create`: strictly 1 winner and zero partial reads.
    let val = Value::obj(vec![
        ("key", Value::str("atomic-test")),
        ("pad", Value::str("x".repeat(4096))),
    ]);
    let b2 = Arc::new(Barrier::new(6));
    let mut creators = Vec::new();
    for _ in 0..4 {
        let st_c = st.clone();
        let v_c = val.clone();
        let b = Arc::clone(&b2);
        creators.push(std::thread::spawn(move || {
            b.wait();
            st_c.create("told", "atomic-key", &v_c).unwrap()
        }));
    }
    let mut readers = Vec::new();
    for _ in 0..2 {
        let st_r = st.clone();
        let b = Arc::clone(&b2);
        readers.push(std::thread::spawn(move || {
            b.wait();
            for _ in 0..50 {
                assert!(st_r.read_checked("told", "atomic-key").is_ok());
            }
        }));
    }
    let wins = creators
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&ok| ok)
        .count();
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(wins, 1, "expected strictly one Store::create winner");

    // 3. `Store::with_lock` returns `TimedOut` and NEVER runs closure unlocked.
    std::fs::create_dir_all(state.join("decisions")).unwrap();
    std::fs::write(state.join("decisions").join("held-lock.lock"), b"").unwrap();
    let mut ran_unlocked = false;
    let lock_err = st
        .with_lock_timeout("decisions", "held-lock", Duration::from_millis(60), || {
            ran_unlocked = true;
        })
        .unwrap_err();
    assert_eq!(lock_err.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        !ran_unlocked,
        "with_lock ran closure unlocked after timeout!"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn vg_p2_5_root_device_paths_unconditional_and_drive_relative() {
    let root = tmp_root("vg5");
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let now = 2_000_000_000u64;

    let mut devices: Vec<&str> = vec![r"\\?\CON", "//?/CON", r"\\.\NUL", "//./NUL"];
    if cfg!(windows) {
        devices.extend(["CONIN$", "CONOUT$", "CLOCK$", "NUL"]);
    }
    for dev in devices {
        for allow in [false, true] {
            let mut args = vec!["ready", "--project-root", dev, "--json"];
            if allow {
                args.push("--allow-home-root");
            }
            let (code, _, err) = run_cli(&state, &root, now, &[], &args, None);
            assert_eq!(code, 2, "device {dev} (allow={allow}) must exit 2: {err}");
            assert!(
                err.contains("Windows device path"),
                "device {dev} (allow={allow}) unexpected error: {err}"
            );
            assert!(
                !err.contains("$HOME") && !err.contains("does not exist"),
                "device {dev} (allow={allow}) fell through guard: {err}"
            );
        }
    }

    assert_eq!(vigil::root::normalize_for_guard("C:foo"), "C:foo");
    assert_eq!(vigil::root::normalize_for_guard("c:foo/bar"), r"C:foo\bar");
    let _ = std::fs::remove_dir_all(&root);
}
