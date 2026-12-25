//! Round 6 regression tests: process-tree sensor (Q5), expect +duration (Q3),
//! bounded stale/list + dead findings + idle_secs (R2.6), non-ASCII safety,
//! and PowerShell / Linux / AGY fixes.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

fn plain(p: &Path) -> PathBuf {
    PathBuf::from(vigil::paths::native(&p.to_string_lossy()))
}

fn stall_exe() -> &'static Path {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| {
        let profile = Path::new(env!("CARGO_BIN_EXE_vigil")).parent().unwrap();
        let name = if cfg!(windows) { "stall.exe" } else { "stall" };
        let exe = plain(&profile.join("examples").join(name));
        let mut c = Command::new(env!("CARGO"));
        c.args(["build", "--locked", "--example", "stall"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if profile.file_name().is_some_and(|n| n == "release") {
            c.arg("--release");
        }
        let ok = c.status().expect("cargo runs").success();
        assert!(ok && exe.is_file(), "stall fixture builds at {exe:?}");
        exe
    })
}

struct TreeGuard {
    child: Child,
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        let root = self.child.id() as i32;
        if let Ok(snap) = vigil::procs::Snapshot::take() {
            let mut pids = vec![root];
            let mut i = 0;
            while i < pids.len() {
                let p = pids[i];
                for c in snap.mine() {
                    if c.ppid == p && !pids.contains(&c.pid) {
                        pids.push(c.pid);
                    }
                }
                i += 1;
            }
            for &pid in pids.iter().rev() {
                let _ = vigil::sys::signal(pid, vigil::sys::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_vigil(
    state: &Path,
    dir: &Path,
    args: &[&str],
    stdin: Option<&str>,
) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
    c.args(args)
        .env("VIGIL_STATE_DIR", state)
        .env("VIGIL_SAMPLE_SECS", "1")
        .env("CLAUDE_PID", std::process::id().to_string())
        .env("CLAUDE_CONFIG_DIR", dir.join("no-claude-config"))
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("AGY_PID")
        .env_remove("ANTIGRAVITY_PID")
        .env_remove("VIGIL_HOST_PID")
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        c.stdin(Stdio::piped());
    } else {
        c.stdin(Stdio::null());
    }
    let mut child = c.spawn().unwrap();
    if let Some(body) = stdin {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let o = child.wait_with_output().unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn q5_busy_grandchild_in_own_group_writing_own_log_keeps_parent_busy() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-q5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    let tasks = root
        .join("claude")
        .join("proj")
        .join("sess-q5")
        .join("tasks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&tasks).unwrap();

    let out_path = tasks.join("tq5.output");
    let step_log = dir.join("step1.log");
    let out_file = std::fs::File::create(&out_path).unwrap();

    let mut cmd = Command::new(stall_exe());
    cmd.args(["tree", &step_log.to_string_lossy(), "light"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file.try_clone().unwrap()))
        .stderr(Stdio::from(out_file));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _guard = TreeGuard {
        child: cmd.spawn().unwrap(),
    };

    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    let out_j = vigil::json::Value::str(out_path.display().to_string()).to_json();
    let start =
        format!(r#"{{"session_id":"sess-q5","cwd":{cwd_j},"hook_event_name":"SessionStart"}}"#);
    run_vigil(&state, &dir, &["hook", "session-start"], Some(&start));

    let post = format!(
        r#"{{"session_id":"sess-q5","cwd":{cwd_j},"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"tu-q5","tool_input":{{"command":"bash run.sh","description":"q5 batch","run_in_background":true}},"tool_response":{{"backgroundTaskId":"tq5","backgroundOutputPath":{out_j}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post));

    let stop = format!(
        r#"{{"session_id":"sess-q5","cwd":{cwd_j},"hook_event_name":"Stop","background_tasks":[{{"id":"tq5","status":"running"}}]}}"#
    );
    run_vigil(&state, &dir, &["hook", "stop"], Some(&stop));

    // Wait for child + grandchild to spin up, then take 4 samples 1.1s apart.
    std::thread::sleep(Duration::from_millis(600));
    for _ in 0..4 {
        let _ = run_vigil(&state, &dir, &["list"], None);
        std::thread::sleep(Duration::from_millis(1100));
    }
    let t0 = Instant::now();
    let (_, stale_out, _) = run_vigil(&state, &dir, &["stale", "--session", "sess-q5"], None);
    // Wait a full sample window before `list` so a wall-clock second tick cannot
    // sample a <240ms slice during `stall light`'s sleep phase.
    std::thread::sleep(Duration::from_millis(1100));
    let (_, list_out, _) = run_vigil(&state, &dir, &["list", "--json"], None);
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "took {:?}",
        t0.elapsed()
    );
    assert!(
        !stale_out.contains("tq5"),
        "parent called idle while grandchild works:\n{stale_out}\nlist:\n{list_out}"
    );
    let v = vigil::json::parse(&list_out).unwrap();
    let st_text = v
        .get("groups")
        .and_then(|g| g.as_array())
        .unwrap()
        .iter()
        .find(|g| g.get("id").and_then(|i| i.as_str()) == Some("tq5"))
        .and_then(|g| g.get("state").and_then(|s| s.as_str()))
        .unwrap_or("missing");
    assert!(
        st_text.starts_with("busy"),
        "expected busy, got {st_text}:\n{list_out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn q5_logwriter_grandchild_keeps_parent_busy() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-q5log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    let tasks = root
        .join("claude")
        .join("proj")
        .join("sess-q5log")
        .join("tasks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&tasks).unwrap();

    let out_path = tasks.join("tq5log.output");
    let step_log = dir.join("step1.log");
    let out_file = std::fs::File::create(&out_path).unwrap();

    let mut cmd = Command::new(stall_exe());
    cmd.args(["tree", &step_log.to_string_lossy(), "logwriter"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file.try_clone().unwrap()))
        .stderr(Stdio::from(out_file));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _guard = TreeGuard {
        child: cmd.spawn().unwrap(),
    };

    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    let out_j = vigil::json::Value::str(out_path.display().to_string()).to_json();
    let start =
        format!(r#"{{"session_id":"sess-q5log","cwd":{cwd_j},"hook_event_name":"SessionStart"}}"#);
    run_vigil(&state, &dir, &["hook", "session-start"], Some(&start));
    let post = format!(
        r#"{{"session_id":"sess-q5log","cwd":{cwd_j},"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"tu-q5log","tool_input":{{"command":"bash run.sh","description":"q5 log","run_in_background":true}},"tool_response":{{"backgroundTaskId":"tq5log","backgroundOutputPath":{out_j}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post));
    let stop = format!(
        r#"{{"session_id":"sess-q5log","cwd":{cwd_j},"hook_event_name":"Stop","background_tasks":[{{"id":"tq5log","status":"running"}}]}}"#
    );
    run_vigil(&state, &dir, &["hook", "stop"], Some(&stop));

    std::thread::sleep(Duration::from_millis(600));
    for _ in 0..4 {
        let _ = run_vigil(&state, &dir, &["list"], None);
        std::thread::sleep(Duration::from_millis(1100));
    }
    let (_, stale_out, _) = run_vigil(&state, &dir, &["stale", "--session", "sess-q5log"], None);
    assert!(
        !stale_out.contains("tq5log"),
        "parent called idle while grandchild writes its own log:\n{stale_out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn q3_expect_plus_duration_clock_deadline_and_decide_line() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-q3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);

    let now = 2_000_000_660u64; // 11 minutes after registration
    let reg = now - 11 * 60;
    let g = vigil::model::Group {
        id: "tq3".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-q3".into(),
        agent: "main".into(),
        purpose: "long compile".into(),
        command: "cargo test".into(),
        registered: reg,
        pgid: 99999,
        ..Default::default()
    };
    g.save(&st).unwrap();

    // Check-in decide line states expect <duration> is the run's whole length from its start.
    let f = vigil::detect::Finding {
        kind: vigil::detect::Kind::PairIdle,
        group: g.clone(),
        activity: vigil::model::Activity {
            sampled_at: now,
            last_active: now - 120,
            idle_samples: 4,
            ..Default::default()
        },
        decision: vigil::model::Decision::default(),
        waiters: vec!["main".into()],
        reason: "waited on, and idle 2m".into(),
        key: "k".into(),
    };
    let blk = vigil::evidence::block(&f, now);
    assert!(
        blk.contains("expect <duration>: the run's whole length, from its start"),
        "{blk}"
    );
    assert!(blk.contains("+<duration>"), "{blk}");

    // `expect +12m` means 12 minutes from now (23m total) and prints a clock-time deadline.
    let run_now = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_vigil"))
            .args(args)
            .env("VIGIL_STATE_DIR", &state)
            .env("VIGIL_NOW", now.to_string())
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
        )
    };
    let (code, out_plus) = run_now(&["expect", "tq3", "+12m", "--json"]);
    assert_eq!(code, 0, "{out_plus}");
    let v = vigil::json::parse(&out_plus).unwrap();
    assert_eq!(
        v.get("expect_secs").and_then(|x| x.as_u64()),
        Some(23 * 60),
        "{out_plus}"
    );
    let want_clock = vigil::kill::utc(now + 12 * 60);
    assert_eq!(
        v.get("deadline").and_then(|x| x.as_str()),
        Some(want_clock.as_str()),
        "{out_plus}"
    );
    let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("");
    assert!(text.contains(&want_clock), "{text}");

    // Plain `expect 5m` on an 11m-old run warns that the deadline is already reached.
    let (code2, out_short) = run_now(&["expect", "tq3", "5m"]);
    assert_eq!(code2, 0, "{out_short}");
    assert!(
        out_short.contains("already reached")
            && out_short.contains(&vigil::kill::utc(reg + 5 * 60)),
        "{out_short}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_6_polling_idle_secs_and_findings_die_with_agent_and_session() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-r26-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    let dir = root.join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let st = vigil::store::Store::at(&state);

    let t0 = 2_000_000_000u64;
    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    let hook_at = |event: &str, now: u64, body: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
        c.args(["hook", event])
            .env("VIGIL_STATE_DIR", &state)
            .env("VIGIL_NOW", now.to_string())
            .env("CLAUDE_PID", std::process::id().to_string())
            .env("CLAUDE_CONFIG_DIR", dir.join("no-claude"))
            .env_remove("CLAUDECODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        use std::io::Write;
        ch.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        ch.wait_with_output().unwrap();
    };
    let stale_json = |now: u64| -> vigil::json::Value {
        let o = Command::new(env!("CARGO_BIN_EXE_vigil"))
            .args(["stale", "--json"])
            .env("VIGIL_STATE_DIR", &state)
            .env("VIGIL_NOW", now.to_string())
            .env("CLAUDE_PID", std::process::id().to_string())
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(0));
        vigil::json::parse(&String::from_utf8_lossy(&o.stdout)).unwrap()
    };

    // Start live session s1 and make sub-agent rev1 poll 4 times.
    hook_at(
        "session-start",
        t0,
        &format!(r#"{{"session_id":"s1","cwd":{cwd_j},"hook_event_name":"SessionStart"}}"#),
    );
    for n in 0..4u64 {
        let at = t0 + n * 60;
        let _ = vigil::poll::count(&st, "s1", "rev1", "code-reviewer", "sleep 30 && ls", at);
    }

    // 1. Live sub-agent polling finding has idle_secs == 0 (never the epoch clock ~2_000_000_000).
    let v1 = stale_json(t0 + 200);
    let arr1 = v1.get("stale").and_then(|x| x.as_array()).unwrap();
    assert_eq!(arr1.len(), 1, "{v1:?}");
    assert_eq!(
        arr1[0].get("kind").and_then(|x| x.as_str()),
        Some("polling")
    );
    assert_eq!(
        arr1[0].get("idle_secs").and_then(|x| x.as_u64()),
        Some(0),
        "idle_secs must be a duration (0), not epoch clock: {arr1:?}"
    );

    // 2. When the sub-agent ends (SubagentStop), its polling finding dies.
    hook_at(
        "subagent-stop",
        t0 + 210,
        &format!(
            r#"{{"session_id":"s1","cwd":{cwd_j},"agent_id":"rev1","agent_type":"code-reviewer","hook_event_name":"SubagentStop","background_tasks":[]}}"#
        ),
    );
    let v2 = stale_json(t0 + 220);
    assert!(
        v2.get("stale")
            .and_then(|x| x.as_array())
            .unwrap()
            .is_empty(),
        "polling finding survived SubagentStop: {v2:?}"
    );

    // 3. When a session ends (SessionEnd), its polling findings die.
    hook_at(
        "session-start",
        t0 + 300,
        &format!(r#"{{"session_id":"s2","cwd":{cwd_j},"hook_event_name":"SessionStart"}}"#),
    );
    for n in 0..4u64 {
        let _ = vigil::poll::count(
            &st,
            "s2",
            "rev2",
            "code-reviewer",
            "sleep 30",
            t0 + 300 + n * 10,
        );
    }
    hook_at(
        "session-end",
        t0 + 350,
        &format!(r#"{{"session_id":"s2","cwd":{cwd_j},"hook_event_name":"SessionEnd"}}"#),
    );
    let v3 = stale_json(t0 + 360);
    assert!(
        v3.get("stale")
            .and_then(|x| x.as_array())
            .unwrap()
            .is_empty(),
        "polling finding survived SessionEnd: {v3:?}"
    );

    // 4. Stale polling record older than POLL_WINDOW_SECS (30m) is not reported.
    for n in 0..4u64 {
        let _ = vigil::poll::count(
            &st,
            "s1",
            "rev3",
            "code-reviewer",
            "sleep 30",
            t0 + 400 + n * 10,
        );
    }
    let v4 = stale_json(t0 + 400 + 3600);
    assert!(
        v4.get("stale")
            .and_then(|x| x.as_array())
            .unwrap()
            .is_empty(),
        "expired polling finding still reported: {v4:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_6_bounded_list_and_stale_prunes_old_sessions_and_keeps_cross_fields() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-fast-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);

    let now = 2_000_000_000u64;
    let old = now - 10 * 86400; // 10 days ago (> KEEP_RECORDS_SECS)
    vigil::model::Session {
        id: "old-sess".into(),
        project: "/tmp/p".into(),
        started: old,
        ended: old + 60,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    // Populate 60 dead pgid==0 groups (the exact pattern that caused resolve() O(N*P) hangs).
    for i in 0..60 {
        let id = format!("dead-{i}");
        vigil::model::Group {
            id: id.clone(),
            class: "task".into(),
            kind: "shell".into(),
            session: "old-sess".into(),
            agent: "main".into(),
            command: "echo hi".into(),
            output: "/nonexistent/dead.output".into(),
            registered: old,
            pgid: 0,
            ..Default::default()
        }
        .save(&st)
        .unwrap();
        vigil::model::Activity {
            id,
            gone_at: old + 10,
            ..Default::default()
        }
        .save(&st)
        .unwrap();
    }
    // Plus 1 ended group in a current session within 24h so we verify CROSS.md JSON fields.
    vigil::model::Session {
        id: "cur-sess".into(),
        project: "/tmp/p".into(),
        started: now - 100,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Group {
        id: "recent-1".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "cur-sess".into(),
        agent: "a1".into(),
        agent_type: "builder".into(),
        command: "cargo test".into(),
        registered: now - 60,
        pgid: 1234,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Activity {
        id: "recent-1".into(),
        gone_at: now - 10,
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    let t0 = Instant::now();
    let o = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["list", "--session", "cur-sess", "--all", "--json"])
        .env("VIGIL_STATE_DIR", &state)
        .env("VIGIL_NOW", now.to_string())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0));
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "list took {:?}",
        t0.elapsed()
    );
    let v = vigil::json::parse(&String::from_utf8_lossy(&o.stdout)).unwrap();
    let rows = v.get("groups").and_then(|x| x.as_array()).unwrap();
    assert_eq!(rows.len(), 1);
    for key in [
        "id", "class", "owner", "state", "command", "age_secs", "pgid",
    ] {
        assert!(
            rows[0].get(key).is_some(),
            "missing CROSS.md field {key}: {rows:?}"
        );
    }
    assert_eq!(
        rows[0].get("owner").and_then(|x| x.as_str()),
        Some("builder a1")
    );
    // Old session and its 60 dead groups were pruned!
    assert!(
        vigil::model::Session::load(&st, "old-sess").is_none(),
        "old-sess was not pruned"
    );
    assert!(
        vigil::model::Group::load(&st, "dead-0").is_none(),
        "dead-0 was not pruned"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn finding2_non_ascii_powershell_wait_does_not_panic() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-utf8-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);

    let cmd = r#"while (-not (Test-Path "$été/ready")) { Start-Sleep 2 }"#;
    let env = |_: &str| Some("/tmp".to_string());
    assert!(vigil::shell::is_wait(cmd));
    assert_eq!(vigil::shell::file_wait_env(cmd, "", &env), None);

    // Record it as a live Monitor wait (exact Finding 2 reproduction) and run list, stale, show.
    let now = 2_000_000_000u64;
    vigil::model::Group {
        id: "mon-utf8".into(),
        class: "task".into(),
        kind: "monitor".into(),
        session: "sess-utf8".into(),
        agent: "main".into(),
        command: cmd.into(),
        registered: now - 600,
        expires: now + 600,
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    for args in [&["list"][..], &["stale"][..], &["show", "mon-utf8"][..]] {
        let o = Command::new(env!("CARGO_BIN_EXE_vigil"))
            .args(args)
            .env("VIGIL_STATE_DIR", &state)
            .env("VIGIL_NOW", now.to_string())
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(0),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        assert_eq!(vigil::sys::match_env_entry("é=val", "PATH"), None);
        assert_eq!(
            vigil::sys::match_env_entry("é=val", "é").as_deref(),
            Some("val")
        );
        assert_eq!(
            vigil::sys::match_env_entry("=C:=C:\\work", "=C:").as_deref(),
            Some("C:\\work")
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn finding7_powershell_wait_and_timer_fixes() {
    use vigil::shell::{ends_in_sleep, is_poll, is_timer, is_wait};

    // Start-Sleep -Milli 300 / -Milliseconds 300 is 0.3s, NOT 300s!
    assert!(!is_timer("Start-Sleep -Milli 300"));
    assert!(!is_timer("Start-Sleep -Milliseconds 300"));
    assert!(!is_timer("Start-Sleep -Mi 300"));
    assert!(is_timer("Start-Sleep -Milli 15000"));
    assert!(is_timer("Start-Sleep -Sec 30"));

    // `do { cargo test } until ($LASTEXITCODE -eq 0)` is a retry loop, NOT a wait.
    assert!(!is_wait("do { cargo test } until ($LASTEXITCODE -eq 0)"));
    assert!(is_wait("do { Start-Sleep 2 } until (Test-Path ready.flag)"));

    // PowerShell block comments `<# ... #>` must not trigger wait detection.
    assert!(!is_wait("<# Wait-Process -Id 99 #> cargo test"));

    // PowerShell here-string with apostrophe must not leak its contents as commands.
    assert!(!is_wait(
        "Set-Content out.txt @'\nit's a Wait-Process note\n'@"
    ));
    assert!(!is_wait("Set-Content out.txt @\"\ndon't Wait-Process\n\"@"));

    // Receive-Job -Wait and [Threading.Thread]::Sleep(60000) ARE recognised.
    assert!(is_wait("Receive-Job -Id 1 -Wait"));
    assert!(is_wait("Receive-Job -Job $j -Wait -AutoRemoveJob"));
    assert!(!is_wait("Receive-Job -Id 1"));
    assert!(is_timer("[Threading.Thread]::Sleep(60000)"));
    assert!(is_timer("[System.Threading.Thread]::Sleep(15000)"));
    assert!(!is_timer("[Threading.Thread]::Sleep(500)"));
    assert!(is_poll("[Threading.Thread]::Sleep(60000)", ""));
    assert!(ends_in_sleep(
        "cargo build; [Threading.Thread]::Sleep(60000)"
    ));
    assert!(is_wait(
        "while (-not (Test-Path done)) { [Threading.Thread]::Sleep(2000) }"
    ));
}

#[test]
fn findings_3_5_8_agy_background_ampersand_and_host_neutral_nudges() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-agy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    let dir = root.join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    let now = 2_000_000_000u64;

    let run_hook = |event: &str, at: u64, payload: &str| -> String {
        let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
        c.args(["hook", event])
            .env("VIGIL_STATE_DIR", &state)
            .env("VIGIL_NOW", at.to_string())
            .env("CLAUDE_CONFIG_DIR", dir.join("no-claude"))
            .env_remove("CLAUDECODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        use std::io::Write;
        ch.stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        String::from_utf8_lossy(&ch.wait_with_output().unwrap().stdout)
            .trim()
            .to_string()
    };

    // Finding 8: SessionStart brief, polling nudge, HOLD_TEXT, checkin never name `run_in_background`.
    let start_out = run_hook(
        "session-start",
        now,
        &format!(
            r#"{{"hookEventName":"SessionStart","conversationId":"conv-r6","workspacePaths":[{cwd_j}]}}"#
        ),
    );
    assert!(!start_out.contains("run_in_background"), "{start_out}");
    assert!(!vigil::poll::nudge(4).contains("run_in_background"));
    assert!(!vigil::hook::WATCH_LINE.contains("run_in_background"));
    assert!(!vigil::hook::HOLD_TEXT.contains("run_in_background"));

    // Finding 3: AGY background command (IsDaemon:true, and text response with task id) IS registered.
    let daemon_post = format!(
        r#"{{"hookEventName":"PostToolUse","conversationId":"conv-r6","cwd":{cwd_j},"toolCall":{{"id":"call-d1","name":"run_command","args":{{"CommandLine":"npm run dev","toolSummary":"Dev server","IsDaemon":true}}}}}}"#
    );
    assert_eq!(run_hook("post-tool", now + 1, &daemon_post), "{}");
    let text_bg_post = format!(
        r#"{{"hookEventName":"PostToolUse","conversationId":"conv-r6","cwd":{cwd_j},"toolCall":{{"id":"call-d2","name":"run_command","args":{{"CommandLine":"cargo test","toolSummary":"Run tests"}}}},"toolResponse":"Tool is running as a background task with task id: conv-r6/task-42\nTask logs are available at: file:///C:/tmp/task-42.log"}}"#
    );
    assert_eq!(run_hook("post-tool", now + 2, &text_bg_post), "{}");
    let st = vigil::store::Store::at(&state);
    assert!(
        vigil::model::Group::load(&st, "agy-call-d1").is_some(),
        "IsDaemon command not registered"
    );
    let g2 = vigil::model::Group::load(&st, "conv-r6-task-42")
        .expect("background task id from text response not registered");
    assert!(!g2.output.is_empty(), "log path not extracted: {g2:?}");

    // Finding 5: PowerShell call operator `&` is NOT a POSIX detach; 4 runs trigger polling nudge.
    let ps_cmd = r#"Start-Sleep -Seconds 30; & "C:\tools\gh.exe" pr checks 7"#;
    assert!(!vigil::shell::detaches(ps_cmd));
    let cmd_j = vigil::json::Value::str(ps_cmd).to_json();
    for n in 0..4u64 {
        let at = now + 10 + n * 40;
        let pre = format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"conv-r6","cwd":{cwd_j},"toolCall":{{"id":"ps-{n}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"poll pr"}}}}}}"#
        );
        assert_eq!(run_hook("pre-tool", at, &pre), r#"{"decision":"allow"}"#);
        let post = format!(
            r#"{{"hookEventName":"PostToolUse","conversationId":"conv-r6","cwd":{cwd_j},"toolCall":{{"id":"ps-{n}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"poll pr"}}}}}}"#
        );
        assert_eq!(run_hook("post-tool", at + 30, &post), "{}");
    }
    let pre_inv = format!(
        r#"{{"hookEventName":"PreInvocation","conversationId":"conv-r6","cwd":{cwd_j},"invocationNum":1}}"#
    );
    let reply = run_hook("pre-invocation", now + 200, &pre_inv);
    assert!(
        reply.contains("this is your 4th short wait"),
        "PowerShell & broke polling nudge: {reply}"
    );
    assert!(!reply.contains("run_in_background"), "{reply}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_duration_overflow_and_bounds_rejected_cli_and_mcp() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p1-dur-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);

    let now = 2_000_000_000u64;
    vigil::model::Group {
        id: "twrap".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-wrap".into(),
        agent: "main".into(),
        command: "cargo test".into(),
        registered: now - 60,
        pgid: 99999,
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    for args in [
        &["expect", "twrap", "+5124095576030432h", "--json"][..],
        &["expect", "twrap", "+999999999h"][..],
        &["expect", "twrap", "+0s"][..],
        &["expect", "twrap", "-5m"][..],
        &["expect", "twrap", "++12m"][..],
        &["keep", "twrap", "--until", "18446744073709551615"][..],
        &["snooze", "twrap", "999999999h"][..],
    ] {
        let o = Command::new(env!("CARGO_BIN_EXE_vigil"))
            .args(args)
            .env("VIGIL_STATE_DIR", &state)
            .env("VIGIL_NOW", now.to_string())
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(2),
            "expected error for {args:?}, got stdout={} stderr={}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }

    // MCP vigil_expect also rejects overflow durations cleanly.
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .arg("mcp")
        .env("VIGIL_STATE_DIR", &state)
        .env("VIGIL_NOW", now.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = mcp.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vigil_expect","arguments":{{"id":"twrap","duration":"+5124095576030432h"}}}}}}"#
        )
        .unwrap();
    }
    let out = mcp.wait_with_output().unwrap();
    let line = String::from_utf8_lossy(&out.stdout);
    assert!(line.contains(r#""isError":true"#), "{line}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_powershell_multiline_comments_and_here_strings_never_leak_to_posix() {
    use vigil::shell::is_wait;
    let non_waits = [
        "do {\n  cargo test\n}\nuntil ($LASTEXITCODE -eq 0)",
        "<#\nwait\n#> cargo test",
        "Set-Content out.txt @'\nit's fine\nwait\n'@",
        "$x=@'\nit's fine\nWait-Process -Id 1\n'@",
        "$x=@\"\nit's fine\nwait\n\"@",
    ];
    for cmd in non_waits {
        assert!(!is_wait(cmd), "falsely flagged as wait:\n{cmd}");
    }
    // Positive multiline PowerShell waits still work.
    assert!(is_wait("do {\n  Start-Sleep 2\n}\nuntil (Test-Path ready)"));
    assert!(is_wait("<#\ncomment\n#> Wait-Process -Id 9"));

    // Verify through AGY PreToolUse hook that in_wait_id stays empty for all non-waits.
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p1-ps-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    let dir = root.join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    for (idx, cmd) in non_waits.iter().enumerate() {
        let cmd_j = vigil::json::Value::str(*cmd).to_json();
        let pre = format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"conv-ps","cwd":{cwd_j},"toolCall":{{"id":"c-{idx}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"run"}}}}}}"#
        );
        run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre));
        let w = vigil::model::Waiter::load(&vigil::store::Store::at(&state), "conv-ps", "main");
        assert!(
            w.in_wait_id.is_empty(),
            "in_wait_id falsely set for:\n{cmd}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_agy_is_daemon_without_log_path_resolves_monitors_and_kills() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p1-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    // Spawn a real daemon process with NO redirected log file (Stdio::null).
    let mut cmd = Command::new(stall_exe());
    cmd.args(["light", "agy-daemon-marker-77"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _guard = TreeGuard {
        child: cmd.spawn().unwrap(),
    };

    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    let cmdline = format!("{} light agy-daemon-marker-77", stall_exe().display());
    let cmd_j = vigil::json::Value::str(&cmdline).to_json();
    let post = format!(
        r#"{{"hookEventName":"PostToolUse","conversationId":"conv-d","cwd":{cwd_j},"toolCall":{{"id":"call-d99","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"daemon","IsDaemon":true}}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post));

    // Sample twice 1.1s apart; daemon must resolve (pgid > 0) and read busy.
    let _ = run_vigil(&state, &dir, &["list"], None);
    std::thread::sleep(Duration::from_millis(1100));
    let (_, list_out, _) = run_vigil(&state, &dir, &["list", "--json"], None);
    let v = vigil::json::parse(&list_out).unwrap();
    let row = v
        .get("groups")
        .and_then(|g| g.as_array())
        .unwrap()
        .iter()
        .find(|g| g.get("id").and_then(|x| x.as_str()) == Some("agy-call-d99"))
        .unwrap_or_else(|| panic!("agy-call-d99 missing from list: {list_out}"));
    let pgid = row.get("pgid").and_then(|x| x.as_u64()).unwrap_or(0);
    let st_text = row.get("state").and_then(|x| x.as_str()).unwrap_or("");
    assert!(pgid > 0, "daemon never resolved: {row:?}");
    assert!(st_text.starts_with("busy"), "expected busy, got {row:?}");

    let (code, kill_out, kill_err) = run_vigil(&state, &dir, &["kill", "agy-call-d99"], None);
    assert_eq!(code, 0, "{kill_out}{kill_err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_old_unsampled_session_pruned_and_ended_subagent_monitor_not_waiting() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p1-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    let dir = root.join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let st = vigil::store::Store::at(&state);

    let now = 2_000_000_000u64;
    let old = now - 10 * 86_400;
    vigil::model::Session {
        id: "old-unsampled".into(),
        project: "/tmp/p".into(),
        started: old,
        ended: old + 60,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    // 10 groups with pgid==0 and NO Activity file (gone_at == 0).
    for i in 0..10 {
        vigil::model::Group {
            id: format!("unsamp-{i}"),
            class: "task".into(),
            kind: "shell".into(),
            session: "old-unsampled".into(),
            agent: "main".into(),
            command: "echo hi".into(),
            registered: old,
            pgid: 0,
            ..Default::default()
        }
        .save(&st)
        .unwrap();
    }

    // Also a Monitor owned by a sub-agent that has already stopped (ended_at > 0).
    vigil::model::Session {
        id: "live-s".into(),
        project: dir.display().to_string(),
        started: now - 300,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Group {
        id: "mon-ended-agent".into(),
        class: "task".into(),
        kind: "monitor".into(),
        session: "live-s".into(),
        agent: "sub-1".into(),
        agent_type: "code-reviewer".into(),
        command: "until grep -q DONE x.log; do sleep 2; done".into(),
        registered: now - 200,
        expires: now + 600,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Waiter {
        session: "live-s".into(),
        agent: "sub-1".into(),
        agent_type: "code-reviewer".into(),
        ended_at: now - 50,
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    // Unscoped `list` prunes old-unsampled AND hides ended sub-agent's monitor.
    let o_live = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["list", "--json"])
        .env("VIGIL_STATE_DIR", &state)
        .env("VIGIL_NOW", now.to_string())
        .output()
        .unwrap();
    assert_eq!(o_live.status.code(), Some(0));
    let v_live = vigil::json::parse(&String::from_utf8_lossy(&o_live.stdout)).unwrap();
    assert!(
        v_live
            .get("groups")
            .and_then(|x| x.as_array())
            .unwrap()
            .is_empty(),
        "ended sub-agent monitor shown live: {v_live:?}"
    );
    assert!(
        vigil::model::Session::load(&st, "old-unsampled").is_none(),
        "old-unsampled session was not pruned"
    );
    assert!(
        vigil::model::Group::load(&st, "unsamp-0").is_none(),
        "unsampled group of old ended session was not pruned"
    );

    // `list --all` shows it as ended (agent stopped), NOT waiting.
    let o_all = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["list", "--all", "--json"])
        .env("VIGIL_STATE_DIR", &state)
        .env("VIGIL_NOW", now.to_string())
        .output()
        .unwrap();
    let v_all = vigil::json::parse(&String::from_utf8_lossy(&o_all.stdout)).unwrap();
    let rows = v_all.get("groups").and_then(|x| x.as_array()).unwrap();
    assert_eq!(rows.len(), 1, "{v_all:?}");
    assert_eq!(
        rows[0].get("state").and_then(|x| x.as_str()),
        Some("ended (agent stopped)")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p2_agy_is_daemon_concurrent_quoted_relative_ampersand_and_delayed() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p2-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("dir with spaces");
    let state = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let local_stall = dir.join(if cfg!(windows) { "stall.exe" } else { "stall" });
    std::fs::copy(stall_exe(), &local_stall).unwrap();

    let spawn_stall = |marker: &str| -> TreeGuard {
        let mut cmd = Command::new(&local_stall);
        cmd.args(["light", marker])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        TreeGuard {
            child: cmd.spawn().unwrap(),
        }
    };

    // 1. Two concurrent identical daemons.
    let mut g1 = spawn_stall("p2-same");
    let mut g2 = spawn_stall("p2-same");
    // 2. Quoted path with spaces, `& "path"`, and relative `.\stall.exe`.
    let _g_space = spawn_stall("p2-space");
    let _g_amp = spawn_stall("p2-amp");
    let _g_rel = spawn_stall("p2-rel");
    // 3. Delayed PostToolUse (>2s after spawn, simulating WaitMsBeforeAsync=3500ms).
    let _g_delay = spawn_stall("p2-delay");
    std::thread::sleep(Duration::from_millis(3200));

    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    let path_str = local_stall.display().to_string();
    let post_daemon = |id: &str, cmdline: &str| {
        let cmd_j = vigil::json::Value::str(cmdline).to_json();
        let body = format!(
            r#"{{"hookEventName":"PostToolUse","conversationId":"conv-p2","cwd":{cwd_j},"toolCall":{{"id":"{id}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"daemon","IsDaemon":true}}}}}}"#
        );
        run_vigil(&state, &dir, &["hook", "post-tool"], Some(&body));
    };

    let same_cmd = format!("\"{path_str}\" light p2-same");
    post_daemon("d1", &same_cmd);
    post_daemon("d2", &same_cmd);
    post_daemon("dspace", &format!("\"{path_str}\" light p2-space"));
    post_daemon("damp", &format!("& \"{path_str}\" light p2-amp"));
    let rel_cmd = if cfg!(windows) {
        r".\stall.exe light p2-rel"
    } else {
        "./stall light p2-rel"
    };
    post_daemon("drel", rel_cmd);
    post_daemon("ddelay", &format!("\"{path_str}\" light p2-delay"));

    let (_, list_out, _) = run_vigil(&state, &dir, &["list", "--json"], None);
    let v = vigil::json::parse(&list_out).unwrap();
    let rows = v.get("groups").and_then(|g| g.as_array()).unwrap();
    let pgid_of = |id: &str| -> u64 {
        rows.iter()
            .find(|r| r.get("id").and_then(|x| x.as_str()) == Some(id))
            .and_then(|r| r.get("pgid").and_then(|x| x.as_u64()))
            .unwrap_or(0)
    };
    let p1 = pgid_of("agy-d1");
    let p2 = pgid_of("agy-d2");
    assert!(
        p1 > 0 && p2 > 0 && p1 != p2,
        "concurrent daemons collided: {list_out}"
    );
    assert!(
        pgid_of("agy-dspace") > 0,
        "quoted path with spaces failed: {list_out}"
    );
    assert!(pgid_of("agy-damp") > 0, "& quoted path failed: {list_out}");
    assert!(pgid_of("agy-drel") > 0, "relative path failed: {list_out}");
    assert!(
        pgid_of("agy-ddelay") > 0,
        ">2s WaitMsBeforeAsync failed: {list_out}"
    );

    // Killing agy-d2 kills only its pid and leaves the other concurrent daemon alive.
    let (code, kout, kerr) = run_vigil(&state, &dir, &["kill", "agy-d2"], None);
    assert_eq!(code, 0, "{kout}{kerr}");
    let alive1 = g1.child.try_wait().unwrap().is_none();
    let alive2 = g2.child.try_wait().unwrap().is_none();
    assert!(
        alive1 ^ alive2,
        "expected exactly one of d1/d2 alive: alive1={alive1} alive2={alive2}"
    );
    drop(g1);
    drop(g2);
    drop(_g_space);
    drop(_g_amp);
    drop(_g_rel);
    drop(_g_delay);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p2_powershell_allman_backtick_and_bash_heredoc_wait_dispatch() {
    use vigil::shell::{is_wait, is_wait_for};

    // PowerShell non-waits that must NOT leak into POSIX wait detection.
    let ps_non_waits = [
        "do\n{\n  cargo test\n}\nuntil ($LASTEXITCODE -eq 0)",
        "do {\n  cargo test\n}\nuntil\n($LASTEXITCODE -eq 0)",
        "Write-Host \"a `\"; wait; `\" b\"",
    ];
    for cmd in ps_non_waits {
        assert!(!is_wait(cmd), "PS non-wait leaked:\n{cmd}");
        assert!(
            !is_wait_for("PowerShell", cmd, ""),
            "PS tool leaked:\n{cmd}"
        );
    }

    // Bash waits containing `<#`, `@'`, or `do {` in strings/heredocs/args must STILL be waits.
    let bash_waits = [
        r#"echo "tag \"<# x #>\"" && wait $pid"#,
        "cat <<'EOF'\n<#\nhello\n#>\nEOF\nwait $pid",
        "cat <<'EOF'\n@'\nhello\n'@\nEOF\nwait $pid",
        "echo do { x } && echo until (y) && wait $pid",
    ];
    for cmd in bash_waits {
        assert!(is_wait(cmd), "Bash wait missed in auto:\n{cmd}");
        assert!(
            is_wait_for("Bash", cmd, ""),
            "Bash wait missed for Bash tool:\n{cmd}"
        );
    }

    // Verify through PreToolUse hook for both AGY run_command and Claude Bash.
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p2-disp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    let dir = root.join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let st = vigil::store::Store::at(&state);
    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();

    for (i, cmd) in ps_non_waits.iter().enumerate() {
        let cmd_j = vigil::json::Value::str(*cmd).to_json();
        let pre = format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"conv-nw","cwd":{cwd_j},"toolCall":{{"id":"nw-{i}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"run"}}}}}}"#
        );
        run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre));
        assert!(vigil::model::Waiter::load(&st, "conv-nw", "main")
            .in_wait_id
            .is_empty());
    }
    for (i, cmd) in bash_waits.iter().enumerate() {
        let cmd_j = vigil::json::Value::str(*cmd).to_json();
        let pre = format!(
            r#"{{"session_id":"sess-bw","cwd":{cwd_j},"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"bw-{i}","tool_input":{{"command":{cmd_j}}}}}"#
        );
        run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre));
        assert_eq!(
            vigil::model::Waiter::load(&st, "sess-bw", "main").in_wait_id,
            format!("bw-{i}"),
            "Bash wait missed in PreToolUse:\n{cmd}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p2_prune_old_ended_sessions_with_pgid_and_future_monitor_under_scoped_list() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p2-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);

    let now = 2_000_000_000u64;
    let old = now - 10 * 86_400;

    // 1. Old ended session with a dead pgid > 0 group whose gone_at was never stamped (0).
    vigil::model::Session {
        id: "old-pgid".into(),
        project: "/tmp/p".into(),
        started: old,
        ended: old + 60,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Group {
        id: "g-old-pgid".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "old-pgid".into(),
        agent: "main".into(),
        command: "cargo build".into(),
        registered: old,
        pgid: 999_991,
        members: vec![vigil::model::Member {
            pid: 999_991,
            start_us: 12_345,
            start_id: 0,
        }],
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    // 2. Old ended session with a Monitor whose `expires` is in the future (now + 1d).
    vigil::model::Session {
        id: "old-mon-sess".into(),
        project: "/tmp/p".into(),
        started: old,
        ended: old + 60,
        ..Default::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Group {
        id: "mon-future-exp".into(),
        class: "task".into(),
        kind: "monitor".into(),
        session: "old-mon-sess".into(),
        agent: "main".into(),
        command: "until grep -q DONE x.log; do sleep 2; done".into(),
        registered: old,
        expires: now + 86_400,
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    // Scoped `list --session other-sess` must still prune both old ended sessions!
    let o = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["list", "--session", "other-sess", "--json"])
        .env("VIGIL_STATE_DIR", &state)
        .env("VIGIL_NOW", now.to_string())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0));
    assert!(
        vigil::model::Session::load(&st, "old-pgid").is_none(),
        "old-pgid session was not pruned"
    );
    assert!(
        vigil::model::Group::load(&st, "g-old-pgid").is_none(),
        "g-old-pgid was not pruned"
    );
    assert!(
        vigil::model::Session::load(&st, "old-mon-sess").is_none(),
        "old-mon-sess was not pruned"
    );
    assert!(
        vigil::model::Group::load(&st, "mon-future-exp").is_none(),
        "mon-future-exp was not pruned"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p2_concurrent_expect_preserves_every_decision_log_entry() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p2-conc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);
    vigil::model::Group {
        id: "tconc".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-conc".into(),
        agent: "main".into(),
        command: "cargo test".into(),
        registered: vigil::store::now().saturating_sub(60),
        pgid: 99999,
        ..Default::default()
    }
    .save(&st)
    .unwrap();

    let mut handles = Vec::new();
    for t in 0..4 {
        let s = state.clone();
        handles.push(std::thread::spawn(move || {
            let store = vigil::store::Store::at(&s);
            for i in 0..10 {
                vigil::ops::expect(&store, "tconc", "+10m", &format!("w{t}-{i}")).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let d = vigil::model::Decision::load(&st, "tconc");
    assert_eq!(
        d.log.len(),
        40,
        "lost concurrent decision updates: {}",
        d.log.len()
    );
    // No leftover .tmp or .lock files in decisions/.
    let leftover: Vec<_> = std::fs::read_dir(state.join("decisions"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp") || n.ends_with(".lock"))
        .collect();
    assert!(
        leftover.is_empty(),
        "leftover temp/lock files: {leftover:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p3_bash_backtick_timer_detach_wait_backslash_heredoc_and_ps_winpath() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p3-shell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);
    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();

    // 1. Claude Code Bash background timer with backtick substitution triggers polling.
    let bt_timer = r#"sleep 120 && echo "at `date`""#;
    let bt_timer_j = vigil::json::Value::str(bt_timer).to_json();
    let mut nudged = false;
    for i in 1..=4 {
        let post = format!(
            r#"{{"session_id":"p3-bash-poll","cwd":{cwd_j},"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"tu-bt-{i}","tool_input":{{"command":{bt_timer_j},"run_in_background":true}},"tool_response":{{"backgroundTaskId":"t-bt-{i}"}}}}"#
        );
        let (_, out, _) = run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post));
        if out.contains("short wait") || out.contains("polling") {
            nudged = true;
        }
    }
    assert!(
        !st.list("polls").is_empty() && nudged,
        "Bash backtick timer bypassed polling detection"
    );

    // 2. Claude Code Bash detach with backtick substitution writes pending/.
    let bt_detach = r#"echo "at `date`" && nohup ./srv &"#;
    let bt_detach_j = vigil::json::Value::str(bt_detach).to_json();
    let pre_dt = format!(
        r#"{{"session_id":"p3-bash-dt","cwd":{cwd_j},"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"dt-1","tool_input":{{"command":{bt_detach_j}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre_dt));
    assert!(
        st.read("pending", "p3-bash-dt-dt-1").is_some(),
        "Bash backtick detach did not write pending/"
    );

    // 3. AGY run_command Bash wait with backtick substitution sets in_wait_id.
    let bt_wait = r#"echo "done at `date`" && wait $pid"#;
    let bt_wait_j = vigil::json::Value::str(bt_wait).to_json();
    let pre_agy1 = format!(
        r#"{{"hookEventName":"PreToolUse","conversationId":"p3-agy-bt","cwd":{cwd_j},"toolCall":{{"id":"a1","name":"run_command","args":{{"CommandLine":{bt_wait_j}}}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre_agy1));
    assert_eq!(
        vigil::model::Waiter::load(&st, "p3-agy-bt", "main").in_wait_id,
        "a1",
        "AGY Bash backtick wait did not set in_wait_id"
    );

    // 4. AGY run_command Bash <<\EOF heredoc containing <# ... #> before wait sets in_wait_id.
    let bs_heredoc = "cat <<\\EOF\n<#\nhello\n#>\nEOF\nwait $pid";
    let bs_heredoc_j = vigil::json::Value::str(bs_heredoc).to_json();
    let pre_agy2 = format!(
        r#"{{"hookEventName":"PreToolUse","conversationId":"p3-agy-hd","cwd":{cwd_j},"toolCall":{{"id":"a2","name":"run_command","args":{{"CommandLine":{bs_heredoc_j}}}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre_agy2));
    assert_eq!(
        vigil::model::Waiter::load(&st, "p3-agy-hd", "main").in_wait_id,
        "a2",
        "AGY Bash <<\\EOF heredoc wait did not set in_wait_id"
    );

    // 5. AGY run_command PowerShell Windows path "C:\work\" before <# " ; wait ; " #> is NOT a wait.
    let ps_winpath = r#"Write-Host "C:\work\"; <# " ; wait ; " #>"#;
    let ps_winpath_j = vigil::json::Value::str(ps_winpath).to_json();
    let pre_agy3 = format!(
        r#"{{"hookEventName":"PreToolUse","conversationId":"p3-agy-wp","cwd":{cwd_j},"toolCall":{{"id":"a3","name":"run_command","args":{{"CommandLine":{ps_winpath_j}}}}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre_agy3));
    assert_eq!(
        vigil::model::Waiter::load(&st, "p3-agy-wp", "main").in_wait_id,
        "",
        "PowerShell Windows path before <# ... #> falsely set in_wait_id"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p3_agy_is_daemon_multi_statement_semi_pipe_env_and_cd() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p3-multi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let exe_name = if cfg!(windows) { "stall.exe" } else { "stall" };
    let local_exe = dir.join(exe_name);
    std::fs::copy(stall_exe(), &local_exe).unwrap();

    let rel = if cfg!(windows) {
        format!(".\\{exe_name}")
    } else {
        format!("./{exe_name}")
    };
    let cases = [
        ("p3-semi", format!("\"{rel}\" light p3-semi; echo started")),
        ("p3-pipe", format!("\"{rel}\" light p3-pipe | Out-Null")),
        ("p3-env", format!("$env:FOO='1'; {rel} light p3-env")),
        (
            "p3-cd",
            format!("cd \"{}\"; {rel} light p3-cd", dir.display()),
        ),
    ];

    let mut guards = Vec::new();
    for (tag, _) in &cases {
        let mut cmd = Command::new(&local_exe);
        cmd.args(["light", tag])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        guards.push(TreeGuard {
            child: cmd.spawn().unwrap(),
        });
    }

    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();
    for (tag, cmd_str) in &cases {
        let cmd_j = vigil::json::Value::str(cmd_str.clone()).to_json();
        let pre = format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"sess-p3-multi","cwd":{cwd_j},"toolCall":{{"id":"{tag}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"daemon","IsDaemon":true}}}}}}"#
        );
        run_vigil(&state, &dir, &["hook", "pre-tool"], Some(&pre));
        let post = format!(
            r#"{{"hookEventName":"PostToolUse","conversationId":"sess-p3-multi","cwd":{cwd_j},"toolCall":{{"id":"{tag}","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"daemon","IsDaemon":true}}}}}}"#
        );
        run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post));
    }

    let (_, list_out, _) = run_vigil(
        &state,
        &dir,
        &["list", "--session", "sess-p3-multi", "--json"],
        None,
    );
    let v = vigil::json::parse(&list_out).unwrap();
    let groups = v.get("groups").and_then(|g| g.as_array()).unwrap();
    let mut seen_pgids = std::collections::HashSet::new();
    for (tag, _) in &cases {
        let id = format!("agy-{tag}");
        let row = groups
            .iter()
            .find(|g| g.get("id").and_then(|x| x.as_str()) == Some(id.as_str()))
            .unwrap_or_else(|| panic!("missing {id} in:\n{list_out}"));
        let pgid = row.get("pgid").and_then(|x| x.as_u64()).unwrap_or(0);
        assert!(pgid > 0, "{tag} failed to resolve:\n{list_out}");
        assert!(
            seen_pgids.insert(pgid),
            "{tag} collided on pgid {pgid}:\n{list_out}"
        );
    }
    drop(guards);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p3_prune_calls_subcommand_help_and_host_neutral_tools() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-p3-low-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let st = vigil::store::Store::at(&state);
    let now = vigil::store::now();
    let old = now.saturating_sub(10 * 86_400);

    st.write(
        "calls",
        "old-sess-c1",
        &vigil::json::Value::obj(vec![
            ("at", vigil::json::Value::uint(old)),
            ("background", vigil::json::Value::Bool(true)),
        ]),
    )
    .unwrap();
    let _ = run_vigil(
        &state,
        &dir,
        &["list", "--session", "other-sess", "--json"],
        None,
    );
    assert!(
        st.read("calls", "old-sess-c1").is_none(),
        "10d-old calls/ record was not pruned"
    );

    for args in [
        &["list", "--help"][..],
        &["expect", "--help"][..],
        &["kill", "-h"][..],
    ] {
        let (code, out, err) = run_vigil(&state, &dir, args, None);
        assert_eq!(code, 0, "{args:?} exited {code}: {err}");
        assert!(out.contains("Usage:"), "{args:?} missing usage: {out}");
    }

    for tool in vigil::tools::TOOLS {
        assert!(
            !tool.description.contains("Claude Code") && !tool.description.contains("Bash tool"),
            "tool {} not host-neutral: {}",
            tool.name,
            tool.description
        );
        for p in tool.params {
            assert!(
                !p.description.contains("Claude Code") && !p.description.contains("Bash tool"),
                "param {}.{} not host-neutral: {}",
                tool.name,
                p.name,
                p.description
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn combo1_owner_has_no_leading_space_when_agent_type_empty() {
    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-combo1-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project");
    let state = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let cwd_j = vigil::json::Value::str(dir.display().to_string()).to_json();

    let post_no_type = format!(
        r#"{{"session_id":"sess-own","agent_id":"agent-vigil-1","cwd":{cwd_j},"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"tu-o1","tool_input":{{"command":"sleep 5","description":"no type","run_in_background":true}},"tool_response":{{"backgroundTaskId":"t-o1"}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post_no_type));

    let post_with_type = format!(
        r#"{{"session_id":"sess-own","agent_id":"agent-vigil-2","agent_type":"reviewer","cwd":{cwd_j},"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"tu-o2","tool_input":{{"command":"sleep 5","description":"with type","run_in_background":true}},"tool_response":{{"backgroundTaskId":"t-o2"}}}}"#
    );
    run_vigil(&state, &dir, &["hook", "post-tool"], Some(&post_with_type));

    let (_, list_out, _) = run_vigil(
        &state,
        &dir,
        &["list", "--session", "sess-own", "--all", "--json"],
        None,
    );
    let v = vigil::json::parse(&list_out).unwrap();
    let rows = v.get("groups").and_then(|g| g.as_array()).unwrap();
    let owner_of = |id: &str| {
        rows.iter()
            .find(|r| r.get("id").and_then(|x| x.as_str()) == Some(id))
            .and_then(|r| r.get("owner").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string()
    };
    assert_eq!(owner_of("t-o1"), "agent-vigil-1", "list:\n{list_out}");
    assert_eq!(
        owner_of("t-o2"),
        "reviewer agent-vigil-2",
        "list:\n{list_out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn unix_symlinked_project_sees_leftovers_and_stale() {
    use std::os::unix::process::CommandExt;

    let root = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("r6-symproj-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let real_dir = root.join("real-proj");
    let link_dir = root.join("link-proj");
    let state = root.join("state");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

    let mut cmd = Command::new(stall_exe());
    cmd.args(["light", "sym-leftover-marker"])
        .current_dir(&real_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let _guard = TreeGuard {
        child: cmd.spawn().unwrap(),
    };

    let real_j = vigil::json::Value::str(real_dir.display().to_string()).to_json();
    let link_j = vigil::json::Value::str(link_dir.display().to_string()).to_json();
    let cmdline = format!("{} light sym-leftover-marker", stall_exe().display());
    let cmd_j = vigil::json::Value::str(&cmdline).to_json();

    let start_old = format!(
        r#"{{"session_id":"sess-old-sym","cwd":{real_j},"hook_event_name":"SessionStart"}}"#
    );
    run_vigil(
        &state,
        &real_dir,
        &["hook", "session-start"],
        Some(&start_old),
    );
    let post = format!(
        r#"{{"hookEventName":"PostToolUse","conversationId":"sess-old-sym","cwd":{real_j},"toolCall":{{"id":"sym-bg","name":"run_command","args":{{"CommandLine":{cmd_j},"toolSummary":"leftover","IsDaemon":true}}}}}}"#
    );
    run_vigil(&state, &real_dir, &["hook", "post-tool"], Some(&post));
    // Sample so the leftover resolves and has a live sample before the old session ends.
    let _ = run_vigil(&state, &real_dir, &["list"], None);
    let end_old =
        format!(r#"{{"session_id":"sess-old-sym","cwd":{real_j},"hook_event_name":"SessionEnd"}}"#);
    run_vigil(&state, &real_dir, &["hook", "session-end"], Some(&end_old));

    // New session starts using the symlink alias path (analogous to /tmp vs /private/tmp).
    let start_new = format!(
        r#"{{"session_id":"sess-new-sym","cwd":{link_j},"hook_event_name":"SessionStart"}}"#
    );
    let (_, start_out, _) = run_vigil(
        &state,
        &link_dir,
        &["hook", "session-start"],
        Some(&start_new),
    );
    assert!(
        start_out.contains("agy-sym-bg"),
        "session-start via symlinked cwd missed leftover:\n{start_out}"
    );

    let (_, stale_out, _) = run_vigil(
        &state,
        &link_dir,
        &["stale", "--session", "sess-new-sym", "--json"],
        None,
    );
    assert!(
        stale_out.contains("agy-sym-bg"),
        "stale via symlinked cwd missed leftover:\n{stale_out}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
