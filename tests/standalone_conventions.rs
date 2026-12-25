//! Standalone conventions regression tests for Vigil:
//! 1. Per-call `project_root` (nearest `.git` root & worktree file, `$HOME` /
//!    filesystem-root / NTFS ADS / trailing-dot / `..` hard-refusal,
//!    `allow_home_root`) on CLI and all 8 MCP tools
//! 2. Compact-by-default output (`<= 2-4 KB`, `truncated_count`, `verbose_hint`)
//!    vs `verbose: true` on CLI and MCP
//! 3. Unambiguous 5-state `health` (`UNINDEXED | INDEXING | READY_EMPTY | READY | ERROR`)
//!    alongside legacy fields in `vigil ready --json`

mod standalone_common;

use standalone_common::{
    garr, gbool, gstr, gu64, mcp_text, mcp_tool, run_cli, tmp_root, unwrap_stored_data,
};
use std::path::Path;
use vigil::json::{parse, Value};
use vigil::model::{Group, Session};
use vigil::store::Store;

#[test]
fn project_root_resolves_git_and_refuses_home_and_fs_roots_cli_and_mcp() {
    let root = tmp_root("proj-root");
    let state = root.join("state");
    let repo_a = root.join("repo-a");
    let sub_a = repo_a.join("crates").join("api");
    let repo_b = root.join("repo-b");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(&sub_a).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();
    let st = Store::at(&state);
    let now = 2_000_000_000u64;

    for (id, proj) in [("ga", &sub_a), ("gb", &repo_b)] {
        Group {
            id: id.into(),
            class: "task".into(),
            kind: "shell".into(),
            session: format!("s-{id}"),
            agent: "main".into(),
            project: proj.display().to_string(),
            command: "cargo test".into(),
            registered: now - 30,
            pgid: 0,
            ..Group::default()
        }
        .save(&st)
        .unwrap();
    }

    let (code, out, err) = run_cli(
        &state,
        &root,
        now,
        &[],
        &["list", "--project-root", &sub_a.to_string_lossy(), "--json"],
        None,
    );
    assert_eq!(code, 0, "{err}");
    let doc = parse(&out).unwrap();
    let groups = garr(&doc, "groups");
    assert_eq!(groups.len(), 1, "{out}");
    assert_eq!(gstr(&groups[0], "id"), Some("ga"));
    let want_a = vigil::root::normalize_for_guard(&vigil::paths::real(&repo_a.to_string_lossy()));
    assert!(vigil::paths::same(
        gstr(&doc, "project_root").unwrap(),
        &want_a
    ));

    let home = vigil::paths::home();
    let mut bad_roots: Vec<String> = vec![
        "/".into(),
        r"C:\".into(),
        r"C:\Users\alice".into(),
        r"C:\Users\alice.".into(),
        r"C:\Users\alice\.".into(),
        r"C:\Users\alice\sub\..".into(),
        r"\\?\C:\Users\alice".into(),
        "/Users/alice".into(),
        "/home/bob".into(),
        "/home/bob/sub/..".into(),
        r"C:\repo\dir:stream".into(),
        r"\\?\UNC\srv\share\file:stream".into(),
    ];
    if !home.is_empty() {
        bad_roots.push(home.clone());
    }
    for bad in &bad_roots {
        let (c1, _, e1) = run_cli(
            &state,
            &root,
            now,
            &[],
            &["list", "--project-root", bad],
            None,
        );
        assert_eq!(c1, 2, "CLI list did not refuse {bad}");
        assert!(e1.contains("refusing") || e1.contains("rejected"), "{e1}");
        let (c2, _, _) = run_cli(
            &state,
            &root,
            now,
            &[],
            &["ready", "--project-root", bad, "--json"],
            None,
        );
        assert_eq!(c2, 2, "CLI ready did not refuse {bad}");
    }

    for (tool, extra) in [
        ("vigil_list", ""),
        ("vigil_stale", ""),
        ("vigil_show", r#""id":"ga","#),
        ("vigil_expect", r#""id":"ga","duration":"5m","#),
        ("vigil_keep", r#""id":"ga","#),
        ("vigil_snooze", r#""id":"ga","duration":"5m","#),
        ("vigil_release", r#""id":"ga","#),
        ("vigil_kill", r#""id":"ga","#),
    ] {
        let args = format!(r#"{{{extra}"project_root":"C:\\Users\\alice"}}"#);
        let res = mcp_tool(&state, &root, now, tool, &args);
        assert_eq!(
            res.get("result").and_then(|r| gbool(r, "isError")),
            Some(true),
            "{tool} did not refuse $HOME: {res:?}"
        );
    }

    if !home.is_empty() && Path::new(&home).exists() {
        let (ok_c, _, ok_e) = run_cli(
            &state,
            &root,
            now,
            &[],
            &[
                "ready",
                "--project-root",
                &home,
                "--allow-home-root",
                "--json",
            ],
            None,
        );
        assert_eq!(ok_c, 0, "allow-home-root failed: {ok_e}");
    }
    let (ads_c, _, _) = run_cli(
        &state,
        &root,
        now,
        &[],
        &[
            "list",
            "--project-root",
            r"C:\repo:stream",
            "--allow-home-root",
        ],
        None,
    );
    assert_eq!(
        ads_c, 2,
        "NTFS ADS must be refused even with allow-home-root"
    );

    // `watch --project-root` honors project_root: ignores repo-b findings when scoped to repo-a.
    for (sid, proj) in [("s-wa", &repo_a), ("s-wb", &repo_b)] {
        Session {
            id: sid.into(),
            host: "agy".into(),
            project: proj.display().to_string(),
            started: now - 500,
            ..Session::default()
        }
        .save(&st)
        .unwrap();
    }
    for i in 0..4u64 {
        let _ = vigil::poll::count(
            &st,
            "s-wb",
            "sub-b",
            "reviewer",
            "sleep 30",
            now - 60 + i * 5,
        );
    }
    let (wa_c, wa_out, _) = run_cli(
        &state,
        &root,
        now,
        &[],
        &[
            "watch",
            "--project-root",
            &sub_a.to_string_lossy(),
            "--once",
        ],
        None,
    );
    assert_eq!(wa_c, 0);
    assert!(wa_out.contains("nothing needs a decision"), "{wa_out}");
    let (wb_c, wb_out, _) = run_cli(
        &state,
        &root,
        now,
        &[],
        &[
            "watch",
            "--project-root",
            &repo_b.to_string_lossy(),
            "--once",
        ],
        None,
    );
    assert_eq!(wb_c, 0);
    assert!(wb_out.contains("sub-b"), "{wb_out}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn compact_by_default_stays_under_budget_and_verbose_returns_all() {
    let root = tmp_root("compact");
    let state = root.join("state");
    let repo = root.join("repo");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let st = Store::at(&state);
    let now = 2_000_000_000u64;

    Session {
        id: "s-big".into(),
        host: "agy".into(),
        project: repo.display().to_string(),
        started: now - 1000,
        ..Session::default()
    }
    .save(&st)
    .unwrap();

    for i in 0..30u64 {
        Group {
            id: format!("grp-{i:02}"),
            class: "task".into(),
            kind: "shell".into(),
            session: "s-big".into(),
            agent: "main".into(),
            project: repo.display().to_string(),
            purpose: format!("long running task description number {i} with émoji 🚀"),
            command: format!(
                "cargo test --workspace --package crate_{i} -- --nocapture --exact test_case_{i}_long_name"
            ),
            registered: now - 30 + (i % 5),
            pgid: 0,
            ..Group::default()
        }
        .save(&st)
        .unwrap();
        for n in 0..4u64 {
            let _ = vigil::poll::count(
                &st,
                "s-big",
                &format!("sub-{i:02}"),
                "reviewer",
                &format!(
                    "Start-Sleep -Seconds 30; Get-Content build_{i}.log --extra-long-argument-padding-here"
                ),
                now - 200 + n * 10,
            );
        }
    }

    let list_c = mcp_tool(&state, &repo, now, "vigil_list", "{}");
    let list_c_txt = unwrap_stored_data(mcp_text(&list_c));
    assert!(list_c_txt.len() <= vigil::compact::COMPACT_MAX_BYTES);
    let list_c_doc = parse(list_c_txt).unwrap();
    assert!(gu64(&list_c_doc, "truncated_count").unwrap() > 0);
    assert!(list_c_doc.get("verbose_hint").is_some());

    let list_v = mcp_tool(&state, &repo, now, "vigil_list", r#"{"verbose":true}"#);
    let list_v_txt = unwrap_stored_data(mcp_text(&list_v));
    let list_v_doc = parse(list_v_txt).unwrap();
    assert_eq!(garr(&list_v_doc, "groups").len(), 30);
    assert_eq!(gu64(&list_v_doc, "truncated_count"), Some(0));
    assert!(list_v_txt.len() > vigil::compact::COMPACT_MAX_BYTES);

    let stale_c = mcp_tool(&state, &repo, now, "vigil_stale", "{}");
    let stale_c_txt = unwrap_stored_data(mcp_text(&stale_c));
    assert!(stale_c_txt.len() <= vigil::compact::COMPACT_MAX_BYTES);
    let stale_c_doc = parse(stale_c_txt).unwrap();
    assert!(gu64(&stale_c_doc, "truncated_count").unwrap() > 0);
    assert!(garr(&stale_c_doc, "stale")[0].get("evidence").is_none());

    let stale_v = mcp_tool(&state, &repo, now, "vigil_stale", r#"{"verbose":true}"#);
    let stale_v_txt = unwrap_stored_data(mcp_text(&stale_v));
    let stale_v_doc = parse(stale_v_txt).unwrap();
    assert_eq!(garr(&stale_v_doc, "stale").len(), 30);
    assert_eq!(gu64(&stale_v_doc, "truncated_count"), Some(0));
    assert!(garr(&stale_v_doc, "stale")[0].get("evidence").is_some());

    let (tc, text_c, _) = run_cli(&state, &repo, now, &[], &["stale"], None);
    assert_eq!(tc, 0);
    assert!(text_c.len() <= vigil::compact::COMPACT_TEXT_MAX_BYTES);
    assert!(text_c.contains("--verbose"), "{text_c}");

    let mut dec = vigil::model::Decision::load(&st, "grp-00");
    for d in 0..20u64 {
        dec.log.push(format!(
            "{} expect 20m \"q\\{}\" {}",
            now - d,
            d,
            "x\"\\n".repeat(40)
        ));
    }
    dec.save(&st).unwrap();
    let show_c = mcp_tool(&state, &repo, now, "vigil_show", r#"{"id":"grp-00"}"#);
    let show_c_txt = unwrap_stored_data(mcp_text(&show_c));
    assert!(
        show_c_txt.len() <= vigil::compact::COMPACT_MAX_BYTES,
        "compact show too large: {}",
        show_c_txt.len()
    );
    let show_c_doc = parse(show_c_txt).unwrap();
    assert!(gu64(&show_c_doc, "truncated_count").unwrap() > 0);
    assert!(show_c_doc.get("verbose_hint").is_some());
    let show_v = mcp_tool(
        &state,
        &repo,
        now,
        "vigil_show",
        r#"{"id":"grp-00","verbose":true}"#,
    );
    let show_v_doc = parse(unwrap_stored_data(mcp_text(&show_v))).unwrap();
    assert_eq!(garr(&show_v_doc, "decisions").len(), 20);
    assert_eq!(gu64(&show_v_doc, "truncated_count"), Some(0));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ready_json_emits_honest_five_state_health_alongside_legacy_fields() {
    let root = tmp_root("ready-health");
    let state = root.join("state");
    let repo_a = root.join("repo-a");
    let repo_b = root.join("repo-b");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();
    let now = 2_000_000_000u64;

    let (c1, o1, _) = run_cli(&state, &repo_a, now, &[], &["ready", "--json"], None);
    assert_eq!(c1, 0);
    let v1 = parse(&o1).unwrap();
    assert_eq!(gstr(&v1, "tool"), Some("vigil"));
    assert_eq!(gbool(&v1, "ready"), Some(true));
    assert_eq!(gstr(&v1, "health"), Some("READY_EMPTY"));
    assert_eq!(gstr(&v1, "state"), Some("ready"));
    assert_eq!(gu64(&v1, "live_groups"), Some(0));
    assert_eq!(gu64(&v1, "live_sessions"), Some(0));
    assert!(v1.get("fix").is_some());

    let my_pid = std::process::id().to_string();
    let start_a = Value::obj(vec![
        ("conversationId", Value::str("conv-ready-a")),
        ("cwd", Value::str(repo_a.display().to_string())),
    ])
    .to_json();
    let (hc, _, _) = run_cli(
        &state,
        &repo_a,
        now,
        &[("AGY_PID", &my_pid)],
        &["hook", "--host", "agy", "session-start"],
        Some(&start_a),
    );
    assert_eq!(hc, 0);

    let (_, o2, _) = run_cli(
        &state,
        &repo_a,
        now + 1,
        &[],
        &[
            "ready",
            "--project-root",
            &repo_a.to_string_lossy(),
            "--json",
        ],
        None,
    );
    let v2 = parse(&o2).unwrap();
    assert_eq!(gstr(&v2, "health"), Some("READY"));
    assert_eq!(gu64(&v2, "live_sessions"), Some(1));

    let (_, o3, _) = run_cli(
        &state,
        &repo_b,
        now + 1,
        &[],
        &[
            "ready",
            "--project-root",
            &repo_b.to_string_lossy(),
            "--json",
        ],
        None,
    );
    let v3 = parse(&o3).unwrap();
    assert_eq!(gstr(&v3, "health"), Some("READY_EMPTY"));
    assert_eq!(gu64(&v3, "live_sessions"), Some(0));

    let bad_state = root.join("not-a-dir");
    std::fs::write(&bad_state, "blocker").unwrap();
    let (c4, o4, _) = run_cli(
        &bad_state,
        &repo_a,
        now + 2,
        &[],
        &["ready", "--json"],
        None,
    );
    assert_eq!(c4, 1);
    let v4 = parse(&o4).unwrap();
    assert_eq!(gbool(&v4, "ready"), Some(false));
    assert_eq!(gstr(&v4, "health"), Some("ERROR"));
    assert_eq!(gstr(&v4, "state"), Some("no-store"));
    assert!(gstr(&v4, "fix").is_some());
    let _ = std::fs::remove_dir_all(&root);
}
