//! Phase 1D session & ended-waiter regression tests:
//! 1. `review-1216/vigil-stale-old-session`: ended-session waiters & epoch `idle_secs`
//! 2. First-class AGY session tracking (`Session.host`, `host_pid`, `--host agy`,
//!    `conversationId`, `workspacePaths`, `subagentId`, `toolCall`, legacy `claude_pid`)

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use vigil::json::{parse, Value};
use vigil::model::{Activity, Group, Session, Waiter};
use vigil::store::Store;

fn plain(p: &Path) -> PathBuf {
    PathBuf::from(vigil::paths::native(&p.to_string_lossy()))
}

fn tmp_root(name: &str) -> PathBuf {
    let base = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("p1d-sess-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn gstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn gu64(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

fn gbool(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(Value::as_bool)
}

fn garr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).unwrap()
}

fn mcp_text(res: &Value) -> &str {
    res.get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap()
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
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("AGY_PID")
        .env_remove("ANTIGRAVITY_PID")
        .env_remove("VIGIL_HOST_PID")
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        c.env(k, v);
    }
    if stdin.is_some() {
        c.stdin(Stdio::piped());
    } else {
        c.stdin(Stdio::null());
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

fn call_mcp(state: &Path, cwd: &Path, now: u64, req_json: &str) -> Value {
    let (code, stdout, stderr) = run_cli(state, cwd, now, &[], &["mcp"], Some(req_json));
    assert_eq!(code, 0, "mcp failed: {stderr}");
    parse(stdout.trim()).unwrap_or_else(|e| panic!("bad mcp json ({e}): {stdout}"))
}

#[test]
fn review_1216_ended_session_never_reports_epoch_idle_secs_or_dead_waiters() {
    let root = tmp_root("r1216");
    let state = root.join("state");
    let repo = root.join("repo");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let st = Store::at(&state);
    let now = 1_797_420_861u64;

    Session {
        id: "ended-s1".into(),
        host: "agy".into(),
        project: repo.display().to_string(),
        started: now - 3600,
        ended: now - 1200,
        ..Session::default()
    }
    .save(&st)
    .unwrap();
    let w_ended = Waiter {
        session: "ended-s1".into(),
        agent: "sub-old".into(),
        agent_type: "reviewer".into(),
        stopped_at: now - 1500,
        waiting_on: vec!["g-old-live".into()],
        in_wait_id: "w-1".into(),
        in_wait_command: "until grep -q DONE x.log; do sleep 2; done".into(),
        in_wait_since: 0,
        ended_at: 0,
        ..Waiter::default()
    };
    assert_eq!(w_ended.in_wait_for(now), 0);
    w_ended.save(&st).unwrap();

    let my_pid = std::process::id() as i32;
    let me = vigil::sys::info(my_pid).expect("current process info");
    Group {
        id: "g-old-live".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "ended-s1".into(),
        agent: "sub-old".into(),
        agent_type: "reviewer".into(),
        project: repo.display().to_string(),
        purpose: "ended session task".into(),
        command: "sleep 600".into(),
        registered: 0,
        pgid: me.pgid,
        uid: me.uid,
        members: vec![vigil::model::Member::from_proc(&me)],
        ..Group::default()
    }
    .save(&st)
    .unwrap();
    Activity {
        id: "g-old-live".into(),
        sampled_at: now - 1,
        first_seen: now - 120,
        last_active: 0,
        idle_samples: 5,
        ..Activity::default()
    }
    .save(&st)
    .unwrap();
    Group {
        id: "mon-old".into(),
        class: "task".into(),
        kind: "monitor".into(),
        session: "ended-s1".into(),
        agent: "sub-old".into(),
        project: repo.display().to_string(),
        command: "until grep -q OK missing.log; do sleep 2; done".into(),
        registered: now - 1800,
        expires: now + 3600,
        ..Group::default()
    }
    .save(&st)
    .unwrap();
    for i in 0..4u64 {
        let _ = vigil::poll::count(
            &st,
            "ended-s1",
            "sub-old",
            "reviewer",
            "sleep 30",
            now - 200 + i * 10,
        );
    }

    let (code, out, err) = run_cli(&state, &repo, now, &[], &["stale", "--json"], None);
    assert_eq!(code, 0, "{err}");
    let doc = parse(&out).unwrap();
    let arr = garr(&doc, "stale");
    assert_eq!(
        arr.len(),
        1,
        "expected only previous-session finding: {out}"
    );
    assert_eq!(gstr(&arr[0], "id"), Some("g-old-live"));
    assert_eq!(gstr(&arr[0], "kind"), Some("previous-session"));
    assert_eq!(gu64(&arr[0], "idle_secs"), Some(0));
    assert!(garr(&arr[0], "waiters").is_empty(), "waiter leaked: {out}");
    assert!(!out.contains("1797420861"), "epoch leaked: {out}");

    let mcp = call_mcp(
        &state,
        &repo,
        now,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vigil_stale","arguments":{}}}"#,
    );
    let body = mcp_text(&mcp);
    assert!(!body.contains("1797420861"), "epoch leaked via MCP: {body}");
    assert!(body.contains("previous-session"), "{body}");
    assert!(body.contains(r#""waiters":[]"#), "{body}");

    Waiter {
        session: "ephemeral-s2".into(),
        agent: "sub-2".into(),
        stopped_at: now - 30,
        waiting_on: vec!["t-x".into()],
        in_wait_command: "sleep 5".into(),
        in_wait_since: 0,
        ..Waiter::default()
    }
    .save(&st)
    .unwrap();
    let end_in = r#"{"hookEventName":"SessionEnd","conversationId":"ephemeral-s2"}"#;
    let (ec, _, _) = run_cli(
        &state,
        &repo,
        now,
        &[],
        &["hook", "--host", "agy", "session-end"],
        Some(end_in),
    );
    assert_eq!(ec, 0);
    assert_eq!(Session::load(&st, "ephemeral-s2").unwrap().ended, now);
    let ended_w2 = Waiter::load(&st, "ephemeral-s2", "sub-2");
    assert_eq!(ended_w2.ended_at, now);
    assert!(ended_w2.waiting_on.is_empty() && ended_w2.in_wait_command.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn agy_host_hook_tracks_live_sessions_subagents_and_legacy_claude_pid() {
    let root = tmp_root("agy-host");
    let state = root.join("state");
    let repo = root.join("my-repo");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let claude_dir = repo.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        claude_dir.join("settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook watch","asyncRewake":true}]}]}}"#,
    )
    .unwrap();
    let st = Store::at(&state);
    let now = 2_000_000_000u64;
    let my_pid = std::process::id().to_string();

    let (bad_code, _, bad_err) = run_cli(
        &state,
        &repo,
        now,
        &[],
        &["hook", "--host", "bogus", "session-start"],
        Some("{}"),
    );
    assert_eq!(bad_code, 2);
    assert!(bad_err.contains("unknown host"), "{bad_err}");

    let start_payload = Value::obj(vec![
        ("conversationId", Value::str("conv-agy-live")),
        ("cwd", Value::str(r"C:\Users\alice")),
        (
            "workspacePaths",
            Value::Array(vec![
                Value::str(r"C:\Users\alice"),
                Value::str(repo.display().to_string()),
            ]),
        ),
    ])
    .to_json();
    let (sc, sout, serr) = run_cli(
        &state,
        &repo,
        now,
        &[("AGY_PID", &my_pid)],
        &["hook", "--host", "agy", "session-start"],
        Some(&start_payload),
    );
    assert_eq!(sc, 0, "{serr}");
    assert!(
        sout.contains("vigil watch --session conv-agy-live"),
        "{sout}"
    );
    assert!(
        !sout.contains("Do not run `vigil watch` yourself"),
        "{sout}"
    );

    let sess = Session::load(&st, "conv-agy-live").expect("AGY session recorded");
    assert_eq!(sess.effective_host(), "agy");
    assert_eq!(sess.host_pid, std::process::id() as i32);
    assert_eq!(sess.ended, 0);
    let want_repo = vigil::root::normalize_for_guard(&vigil::paths::real(&repo.to_string_lossy()));
    assert!(vigil::paths::same(&sess.project, &want_repo));

    let (rc, rout, _) = run_cli(&state, &repo, now + 5, &[], &["ready", "--json"], None);
    assert_eq!(rc, 0);
    let rdoc = parse(&rout).unwrap();
    assert_eq!(gbool(&rdoc, "ready"), Some(true));
    assert_eq!(gstr(&rdoc, "health"), Some("READY"));
    assert_eq!(gstr(&rdoc, "state"), Some("ready"));
    assert_eq!(gu64(&rdoc, "live_sessions"), Some(1));
    assert_eq!(
        rdoc.get("sessions_by_host").and_then(|h| gu64(h, "agy")),
        Some(1)
    );
    assert!(gstr(&rdoc, "summary")
        .unwrap()
        .contains("1 live session seen by the hooks"));

    let pre_sub = Value::obj(vec![
        ("conversationId", Value::str("conv-agy-live")),
        ("cwd", Value::str(repo.display().to_string())),
        ("subagentId", Value::str("verifier-9")),
        ("subagentType", Value::str("verifier")),
        (
            "toolCall",
            Value::obj(vec![
                ("id", Value::str("tc-sub-1")),
                ("name", Value::str("run_command")),
                (
                    "args",
                    Value::obj(vec![(
                        "CommandLine",
                        Value::str("while (-not (Test-Path done)) { Start-Sleep -Seconds 2 }"),
                    )]),
                ),
            ]),
        ),
    ])
    .to_json();
    let (pc, pout, _) = run_cli(
        &state,
        &repo,
        now + 10,
        &[("AGY_PID", &my_pid)],
        &["hook", "--host=agy", "pre-tool"],
        Some(&pre_sub),
    );
    assert_eq!(pc, 0);
    assert_eq!(pout.trim(), r#"{"decision":"allow"}"#);
    let w = Waiter::load(&st, "conv-agy-live", "verifier-9");
    assert_eq!(w.in_wait_id, "tc-sub-1");
    assert_eq!(w.agent_type, "verifier");

    for extra in [
        ("terminationReason", Value::str("USER_CANCELED")),
        ("continuationActive", Value::Bool(true)),
        ("terminationReason", Value::str("NO_TOOL_CALL")),
    ] {
        let stop_in = Value::obj(vec![
            ("hookEventName", Value::str("Stop")),
            ("conversationId", Value::str("conv-agy-live")),
            ("cwd", Value::str(repo.display().to_string())),
            extra,
        ])
        .to_json();
        let (_, stop_out, _) = run_cli(
            &state,
            &repo,
            now + 12,
            &[],
            &["hook", "--host", "agy", "stop"],
            Some(&stop_in),
        );
        assert_eq!(gstr(&parse(&stop_out).unwrap(), "decision"), Some("allow"));
    }

    st.write(
        "sessions",
        "legacy-claude-1",
        &Value::obj(vec![
            ("id", Value::str("legacy-claude-1")),
            ("project", Value::str(repo.display().to_string())),
            ("claude_pid", Value::int(999_991)),
            ("claude_start_us", Value::uint(12345)),
            ("claude_start_id", Value::uint(12345)),
            ("started", Value::uint(now - 500)),
            ("ended", Value::uint(0)),
        ]),
    )
    .unwrap();
    let legacy = Session::load(&st, "legacy-claude-1").unwrap();
    assert_eq!(legacy.effective_host(), "claude");
    assert_eq!(legacy.effective_pid().0, 999_991);
    assert!(!vigil::detect::session_alive(
        &st,
        "legacy-claude-1",
        now + 20
    ));
    assert_eq!(
        Session::load(&st, "legacy-claude-1").unwrap().ended,
        now + 20
    );
    let _ = std::fs::remove_dir_all(&root);
}
