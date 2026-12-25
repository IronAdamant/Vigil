//! Pass #1 Adversarial QA regressions for Vigil (`VG1`–`VG5`).

mod standalone_common;

use standalone_common::{
    garr, gbool, gstr, gu64, mcp_text, mcp_tool, run_cli, spawn_isolated_sleeper, tmp_root,
    ChildGuard,
};
use std::process::{Command, Stdio};
use vigil::json::{parse, Value};
use vigil::model::{Group, Session};
use vigil::store::Store;

#[test]
fn pass1_qa_regressions_vg1_to_vg5() {
    let root = tmp_root("qa-vg");
    let state = root.join("state");
    let repo_a = root.join("repo-a");
    let repo_b = root.join("repo-b");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();
    let st = Store::at(&state);
    let now = 2_000_000_000u64;

    // -----------------------------------------------------------------------
    // VG1: `vigil watch --once --project-root <repoA>` must NEVER kill ended-
    // session leftovers belonging to `<repoB>`, while `<repoB>` scope still does.
    // -----------------------------------------------------------------------
    let mut sleeper = spawn_isolated_sleeper(&repo_b);
    let spid = sleeper.0.id() as i32;
    let sinfo = vigil::sys::info(spid).expect("sleeper proc info");
    Session {
        id: "sess-b-ended".into(),
        host: "agy".into(),
        project: repo_b.display().to_string(),
        started: now - 5000,
        ended: now - 4000, // > SESSION_ENDED_KILL_SECS (3600)
        ..Session::default()
    }
    .save(&st)
    .unwrap();
    Group {
        id: "task-det-repoB".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-b-ended".into(),
        agent: "main".into(),
        project: repo_b.display().to_string(),
        command: "ping -n 60 127.0.0.1".into(),
        registered: now - 4500,
        pgid: sinfo.pgid,
        uid: sinfo.uid,
        members: vec![vigil::model::Member::from_proc(&sinfo)],
        ..Group::default()
    }
    .save(&st)
    .unwrap();
    vigil::model::Activity {
        id: "task-det-repoB".into(),
        sampled_at: now - 10,
        first_seen: now - 4500,
        last_active: now - 4000,
        idle_samples: 10,
        ..vigil::model::Activity::default()
    }
    .save(&st)
    .unwrap();

    let (wa_c, wa_out, wa_err) = run_cli(
        &state,
        &repo_a,
        now,
        &[],
        &[
            "watch",
            "--once",
            "--project-root",
            &repo_a.to_string_lossy(),
        ],
        None,
    );
    assert_eq!(wa_c, 0, "{wa_out}{wa_err}");
    assert!(
        sleeper.0.try_wait().unwrap().is_none(),
        "VG1 regression: repoA watch killed repoB process! out={wa_out}"
    );
    assert!(
        !wa_out.contains("task-det-repoB"),
        "VG1 regression: repoA watch touched repoB group: {wa_out}"
    );

    // -----------------------------------------------------------------------
    // VG3: `show`, `expect`, `keep`, `snooze`, `release`, `kill` enforce
    // `--project-root` / `project_root` group membership (CLI & MCP).
    // -----------------------------------------------------------------------
    Session {
        id: "sess-a-live".into(),
        host: "agy".into(),
        project: repo_a.display().to_string(),
        started: now - 200,
        ..Session::default()
    }
    .save(&st)
    .unwrap();
    Group {
        id: "task-repoA".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-a-live".into(),
        agent: "main".into(),
        project: repo_a.display().to_string(),
        command: "cargo test".into(),
        registered: now - 20,
        pgid: 0,
        ..Group::default()
    }
    .save(&st)
    .unwrap();

    let repo_a_str = repo_a.to_string_lossy().into_owned();
    let repo_a_json = Value::str(&repo_a_str).to_json();
    for cli_args in [
        vec![
            "show",
            "task-det-repoB",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
        vec![
            "expect",
            "task-det-repoB",
            "30m",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
        vec![
            "keep",
            "task-det-repoB",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
        vec![
            "snooze",
            "task-det-repoB",
            "10m",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
        vec![
            "release",
            "task-det-repoB",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
        vec![
            "kill",
            "task-det-repoB",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
    ] {
        let (c, out, err) = run_cli(&state, &repo_a, now, &[], &cli_args, None);
        assert_ne!(c, 0, "VG3 CLI {cli_args:?} must fail out of scope: {out}");
        assert!(
            err.contains("outside project_root"),
            "VG3 CLI {cli_args:?} unexpected stderr: {err}"
        );
    }
    for (tool, extra) in [
        ("vigil_show", r#""id":"task-det-repoB","#),
        ("vigil_expect", r#""id":"task-det-repoB","duration":"30m","#),
        ("vigil_keep", r#""id":"task-det-repoB","#),
        ("vigil_snooze", r#""id":"task-det-repoB","duration":"10m","#),
        ("vigil_release", r#""id":"task-det-repoB","#),
        ("vigil_kill", r#""id":"task-det-repoB","#),
    ] {
        let args = format!(r#"{{{extra}"project_root":{repo_a_json}}}"#);
        let res = mcp_tool(&state, &repo_a, now, tool, &args);
        assert_eq!(
            res.get("result").and_then(|r| gbool(r, "isError")),
            Some(true),
            "VG3 MCP {tool} must refuse cross-repo id: {res:?}"
        );
        assert!(
            mcp_text(&res).contains("outside project_root"),
            "VG3 MCP {tool}: {res:?}"
        );
    }
    assert!(
        vigil::model::Decision::load(&st, "task-det-repoB")
            .log
            .is_empty(),
        "VG3 cross-repo calls must never mutate repoB decisions"
    );
    assert!(
        sleeper.0.try_wait().unwrap().is_none(),
        "VG3 cross-repo kill must never kill repoB process"
    );
    // In-scope CLI decision succeeds and stamps project_root.
    let (ok_c, ok_out, ok_err) = run_cli(
        &state,
        &repo_a,
        now,
        &[],
        &[
            "expect",
            "task-repoA",
            "30m",
            "--project-root",
            &repo_a_str,
            "--json",
        ],
        None,
    );
    assert_eq!(ok_c, 0, "{ok_err}");
    assert!(parse(&ok_out).unwrap().get("project_root").is_some());

    // Now verify `watch --once --project-root <repoB>` DOES enforce the rule in-scope.
    let (wb_c, wb_out, wb_err) = run_cli(
        &state,
        &repo_b,
        now,
        &[],
        &[
            "watch",
            "--once",
            "--project-root",
            &repo_b.to_string_lossy(),
        ],
        None,
    );
    assert_eq!(wb_c, 0, "{wb_out}{wb_err}");
    assert!(wb_out.contains("task-det-repoB"), "{wb_out}");
    drop(sleeper);

    // -----------------------------------------------------------------------
    // VG2: `vigil kill` MUST refuse killing another `vigil` / `vigil-mcp` process.
    // -----------------------------------------------------------------------
    let mut vmcp_cmd = Command::new(env!("CARGO_BIN_EXE_vigil-mcp"));
    vmcp_cmd
        .current_dir(&repo_a)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        vmcp_cmd.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        vmcp_cmd.process_group(0);
    }
    let mut vmcp = ChildGuard(vmcp_cmd.spawn().expect("spawn isolated vigil-mcp"));
    let vpid = vmcp.0.id() as i32;
    let vinfo = vigil::sys::info(vpid).expect("vigil-mcp proc info");
    Group {
        id: "task-kill-vigil-mcp".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-a-live".into(),
        agent: "main".into(),
        project: repo_a.display().to_string(),
        command: "vigil-mcp".into(),
        registered: now - 10,
        pgid: vinfo.pgid,
        uid: vinfo.uid,
        members: vec![vigil::model::Member::from_proc(&vinfo)],
        ..Group::default()
    }
    .save(&st)
    .unwrap();
    let (kc, kout, kerr) = run_cli(
        &state,
        &repo_a,
        now,
        &[],
        &["kill", "task-kill-vigil-mcp", "--json"],
        None,
    );
    assert_eq!(
        kc, 1,
        "VG2 must refuse killing vigil-mcp: out={kout} err={kerr}"
    );
    assert!(
        kerr.contains("not killed") && kerr.contains("Vigil"),
        "VG2 stderr: {kerr}"
    );
    assert!(
        vmcp.0.try_wait().unwrap().is_none(),
        "VG2 regression: vigil-mcp was killed!"
    );
    drop(vmcp);

    // -----------------------------------------------------------------------
    // VG4: `resolve_by_command` must NOT adopt Vigil's own / shared console pgid.
    // -----------------------------------------------------------------------
    let mut shared_cmd = if cfg!(windows) {
        let mut c = Command::new("ping");
        c.args(["-n", "30", "127.0.0.1"]);
        c
    } else {
        let mut c = Command::new("sleep");
        c.arg("30");
        c
    };
    let shared_child = ChildGuard(
        shared_cmd
            .current_dir(&repo_a)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn shared-console child"),
    );
    let real_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    Group {
        id: "task-shared-console".into(),
        class: "task".into(),
        kind: "shell".into(),
        session: "sess-a-live".into(),
        agent: "main".into(),
        project: repo_a.display().to_string(),
        command: if cfg!(windows) {
            "ping -n 30 127.0.0.1".into()
        } else {
            "sleep 30".into()
        },
        output: String::new(),
        registered: real_now,
        pgid: 0,
        ..Group::default()
    }
    .save(&st)
    .unwrap();
    let (lc, lout, lerr) = run_cli(
        &state,
        &repo_a,
        real_now,
        &[],
        &["list", "--project-root", &repo_a_str, "--json"],
        None,
    );
    assert_eq!(lc, 0, "{lerr}");
    let ldoc = parse(&lout).unwrap();
    let shared_row = garr(&ldoc, "groups")
        .iter()
        .find(|g| gstr(g, "id") == Some("task-shared-console"))
        .expect("task-shared-console listed");
    assert_eq!(
        gu64(shared_row, "pgid"),
        Some(0),
        "VG4 regression: adopted shared console pgid: {shared_row:?}"
    );
    drop(shared_child);

    // -----------------------------------------------------------------------
    // VG5: `vigil-mcp --version` / `--help` / invalid flags exit promptly.
    // -----------------------------------------------------------------------
    for (flag, expect_code, expect_text) in [
        ("--version", 0, "vigil-mcp "),
        ("-V", 0, "vigil-mcp "),
        ("--help", 0, "Usage:"),
        ("-h", 0, "Usage:"),
        ("--bogus-flag", 2, "unknown argument"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_vigil-mcp"))
            .arg(flag)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run vigil-mcp flag");
        assert_eq!(out.status.code(), Some(expect_code), "flag={flag}");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(combined.contains(expect_text), "flag={flag}: {combined}");
    }

    let _ = std::fs::remove_dir_all(&root);
}
