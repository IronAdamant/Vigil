//! Tool-call hooks (`pre_tool`, `post_tool`) and session lifecycle helpers
//! (`ensure_session`, `session_start`) for [`crate::hook`], split into a
//! dedicated module so every file stays under 500 executable code lines.

use crate::detect;
use crate::hook::{hook_form, watch_line, WATCH_LINE};
use crate::hook_agy::host_ancestor;
use crate::hook_detach::{
    detaches, pending_name, pending_records, pid_mark, register_detached, settle_pending, Window,
    PENDING_SECS,
};
use crate::hook_subagent::{hook_checkin, watch_running};
use crate::json::Value;
use crate::model::{Group, HostKind, Session, Waiter};
use crate::shell;
use crate::store::{self, s, u, Store};

pub fn context(event: &str, text: &str) -> String {
    let safe = crate::evidence::defang(text);
    Value::obj(vec![(
        "hookSpecificOutput",
        Value::obj(vec![
            ("hookEventName", Value::str(event)),
            ("additionalContext", Value::String(safe)),
        ]),
    )])
    .to_json()
}

/// Sanitize a host-supplied `backgroundOutputPath` before persisting it on a
/// group record: drops Windows device paths, NTFS ADS, `.git`/`.sigillum`
/// targets, and existing symlinks or Windows reparse points on the leaf or
/// ancestors. (`kill::kill` still independently requires a live member to hold
/// the file open for writing before appending a kill notice.)
fn sanitize_output_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || crate::velum::root::is_windows_device_path(trimmed)
        || crate::root::has_ntfs_ads(trimmed)
        || crate::kill::has_protected_segment(trimmed)
    {
        return String::new();
    }
    let p = std::path::Path::new(trimmed);
    for anc in p.ancestors() {
        if anc.as_os_str().is_empty() {
            continue;
        }
        if cfg!(target_os = "macos") && matches!(anc.to_str(), Some("/tmp" | "/var" | "/etc")) {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(anc) {
            if crate::kill::is_symlink_or_reparse(&meta) {
                return String::new();
            }
        }
    }
    trimmed.to_string()
}

pub fn ensure_session(st: &Store, sid: &str, cwd: &str, now: u64, host: HostKind) -> Session {
    if let Some(mut existing) = Session::load(st, sid) {
        if existing.ended == 0 {
            let mut changed = false;
            if existing.project.is_empty() && !cwd.is_empty() {
                existing.project = cwd.to_string();
                changed = true;
            }
            if existing.host.is_empty()
                || (existing.host == crate::model::HOST_GENERIC && host != HostKind::Generic)
            {
                existing.host = host.as_str().to_string();
                changed = true;
            }
            if existing.effective_pid().0 == 0 {
                if let Some(p) = host_ancestor(host) {
                    existing.set_host_proc(host, Some(&p));
                    changed = true;
                }
            }
            if changed {
                let _ = existing.save(st);
            }
        }
        return existing;
    }
    let mut s = Session {
        id: sid.to_string(),
        project: cwd.to_string(),
        started: now,
        ..Session::default()
    };
    s.set_host_proc(host, host_ancestor(host).as_ref());
    let _ = s.save(st);
    s
}

pub fn session_start(st: &Store, sid: &str, cwd: &str, now: u64, host: HostKind) -> Option<String> {
    let agy = host == HostKind::Agy;
    let mut s = Session::load(st, sid).unwrap_or(Session {
        id: sid.to_string(),
        started: now,
        ..Session::default()
    });
    if !cwd.is_empty() {
        s.project = cwd.to_string();
    }
    s.ended = 0;
    s.set_host_proc(host, host_ancestor(host).as_ref());
    let _ = s.save(st);
    for name in st.list("calls") {
        let at = st.read("calls", &name).map(|c| u(&c, "at")).unwrap_or(0);
        if now.saturating_sub(at) > PENDING_SECS {
            st.remove("calls", &name);
        }
    }
    let mut text = watch_line(!agy && hook_form(cwd), sid);
    let mine: Vec<String> = Group::all(st)
        .into_iter()
        .filter(|g| g.session == sid && g.kind == "shell")
        .filter(|g| {
            let a = crate::model::Activity::load(st, &g.id);
            a.gone_at == 0 && g.finished.is_empty()
        })
        .map(|g| format!("{} \"{}\"", g.id, g.purpose))
        .collect();
    text.push_str(&format!(
        "\n\nAs of {}: {}",
        crate::kill::utc(now),
        if mine.is_empty() {
            "nothing of this session is being watched.".to_string()
        } else {
            format!(
                "this session still has {} running (`vigil list` shows their state): {}.",
                mine.len(),
                mine.join(", ")
            )
        }
    ));
    let cwd_real = crate::paths::real(cwd);
    let mut left = Vec::new();
    for g in Group::all(st) {
        if g.session == sid
            || g.project.is_empty()
            || cwd_real.is_empty()
            || !crate::paths::same(&crate::paths::real(&g.project), &cwd_real)
        {
            continue;
        }
        let a = crate::model::Activity::load(st, &g.id);
        if a.gone_at > 0 || a.sampled_at == 0 || detect::session_alive(st, &g.session, now) {
            continue;
        }
        let alive = a.alive.iter().any(|e| {
            let mut it = e.split(':');
            let pid: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let start_us: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let start_id: u64 = it
                .nth(2)
                .and_then(|x| x.parse().ok())
                .filter(|&v| v != 0)
                .unwrap_or(start_us);
            detect::same_process(pid, start_id)
        });
        if alive {
            left.push(format!(
                "- {} \"{}\" ({}, session {} ended), idle {}",
                g.id,
                g.purpose,
                g.class,
                detect::short(&g.session),
                crate::model::fmt_duration(a.idle_for(now))
            ));
        }
    }
    if !left.is_empty() {
        text.push_str("\n\nStill running from earlier sessions in this project; decide whether each is stuck (`vigil show <id>`, then `vigil keep <id>` or `vigil kill <id>`):\n");
        text.push_str(&left.join("\n"));
    }
    Some(context("SessionStart", &text))
}

fn shell_tool(tool: &str) -> bool {
    tool == "Bash" || tool == "PowerShell" || tool == "run_command"
}

pub fn pre_tool(st: &Store, v: &Value, sid: &str, agent: &str, agent_type: &str, now: u64) {
    let tool = s(v, "tool_name");
    if !shell_tool(&tool) {
        return;
    }
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let cmd = s(&input, "command");
    let tid = s(v, "tool_use_id");
    let background = input
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !detaches(&tool, &cmd) && store::safe_name(&pending_name(sid, &tid)) {
        let _ = st.write(
            "calls",
            &pending_name(sid, &tid),
            &Value::obj(vec![
                ("at", Value::uint(now)),
                ("background", Value::Bool(background)),
            ]),
        );
    }
    if detaches(&tool, &cmd) && store::safe_name(&pending_name(sid, &tid)) {
        let _ = st.write(
            "pending",
            &pending_name(sid, &tid),
            &Value::obj(vec![
                ("at", Value::uint(now)),
                ("mark", Value::uint(pid_mark())),
                ("session", Value::str(sid)),
                ("agent", Value::str(agent)),
                ("agent_type", Value::str(agent_type)),
                ("cwd", Value::str(s(v, "cwd"))),
                ("command", Value::str(&cmd)),
                ("purpose", Value::str(s(&input, "description"))),
                ("background", Value::Bool(background)),
            ]),
        );
    }
    if !background && shell_tool(&tool) && shell::is_wait_for(&tool, &cmd, &s(v, "cwd")) {
        let mut w = Waiter::load(st, sid, agent);
        w.agent_type = agent_type.to_string();
        w.in_wait_id = tid;
        w.in_wait_command = cmd;
        w.in_wait_since = now;
        let _ = w.save(st);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn post_tool(
    st: &Store,
    v: &Value,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cwd: &str,
    now: u64,
    host: HostKind,
) -> Option<String> {
    let agy = host == HostKind::Agy;
    let tool = s(v, "tool_name");
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let resp = v.get("tool_response").cloned().unwrap_or(Value::Null);
    let tid = s(v, "tool_use_id");
    let mut registered = false;
    let mut poll_note = None;
    if shell_tool(&tool) {
        let call_rec = st.read("calls", &pending_name(sid, &tid));
        let call_began = call_rec.as_ref().map(|c| u(c, "at")).unwrap_or(0);
        let call_was_bg = call_rec.as_ref().is_some_and(|c| store::b(c, "background"));
        let mut w = Waiter::load(st, sid, agent);
        if !w.in_wait_id.is_empty() && w.in_wait_id == tid {
            w.in_wait_id.clear();
            w.in_wait_command.clear();
            w.in_wait_since = 0;
            let _ = w.save(st);
        }
        let task = s(&resp, "backgroundTaskId");
        let cmd = s(&input, "command");
        if shell::runs_vigil_watch(&cmd) {
            // Vigil's own watcher: not a watched group.
        } else if store::safe_name(&task) {
            let s0 = ensure_session(st, sid, cwd, now, host);
            let g = Group {
                id: task.clone(),
                class: "task".into(),
                kind: "shell".into(),
                session: sid.to_string(),
                agent: agent.to_string(),
                agent_type: agent_type.to_string(),
                project: if cwd.is_empty() {
                    s0.project
                } else {
                    cwd.to_string()
                },
                purpose: s(&input, "description"),
                command: cmd.clone(),
                output: sanitize_output_path(&s(&resp, "backgroundOutputPath")),
                registered: if call_began > 0 { call_began } else { now },
                ..Group::default()
            };
            st.remove("calls", &pending_name(sid, &tid));
            if Group::load(st, &task).is_none() {
                let _ = g.save(st);
                registered = true;
            }
        } else if detaches(&tool, &cmd) {
            let own = pending_name(sid, &tid);
            let records = pending_records(st, sid);
            let window = match records.iter().find(|(n, _)| *n == own) {
                Some((_, p)) => Window::of(p, &records),
                None => Window {
                    pre: now.saturating_sub(600),
                    until: u64::MAX,
                    mark: 0,
                    next_mark: 0,
                    proof_only: false,
                },
            };
            st.remove("pending", &own);
            ensure_session(st, sid, cwd, now, host);
            registered = register_detached(
                st,
                sid,
                agent,
                agent_type,
                cwd,
                &cmd,
                &s(&input, "description"),
                window,
                now,
            ) > 0;
        } else {
            let own = pending_name(sid, &tid);
            let began = st.read("calls", &own).map(|c| u(&c, "at")).unwrap_or(0);
            st.remove("calls", &own);
            if began > 0 {
                ensure_session(st, sid, cwd, now, host);
                registered = register_detached(
                    st,
                    sid,
                    agent,
                    agent_type,
                    cwd,
                    &cmd,
                    &s(&input, "description"),
                    Window {
                        pre: began,
                        until: u64::MAX,
                        mark: 0,
                        next_mark: 0,
                        proof_only: true,
                    },
                    now,
                ) > 0;
            }
        }
        let timer_in_background = (store::safe_name(&task)
            || store::b(&input, "run_in_background"))
            && shell::is_timer_for(&tool, &cmd);
        let short_wait = call_began > 0
            && !call_was_bg
            && now.saturating_sub(call_began) < crate::poll::short()
            && shell::is_poll_for(&tool, &cmd, cwd);
        if timer_in_background || short_wait {
            poll_note = crate::poll::count(st, sid, agent, agent_type, &cmd, now);
        }
    } else if tool == "Monitor" {
        let task = s(&resp, "taskId");
        if store::safe_name(&task) && Group::load(st, &task).is_none() {
            let s0 = ensure_session(st, sid, cwd, now, host);
            let timeout = u(&resp, "timeoutMs").max(u(&input, "timeout_ms"));
            let g = Group {
                id: task,
                class: "task".into(),
                kind: "monitor".into(),
                session: sid.to_string(),
                agent: agent.to_string(),
                agent_type: agent_type.to_string(),
                project: if cwd.is_empty() {
                    s0.project
                } else {
                    cwd.to_string()
                },
                purpose: s(&input, "description"),
                command: s(&input, "command"),
                registered: now,
                expires: if timeout > 0 { now + timeout / 1000 } else { 0 },
                ..Group::default()
            };
            let _ = g.save(st);
        }
    }
    registered |= settle_pending(st, sid, now) > 0;
    if agent != "main" {
        return poll_note.map(|t| context("PostToolUse", &t));
    }
    let mut lines: Vec<String> = poll_note.into_iter().collect();
    if registered {
        if let Some(mut s0) = Session::load(st, sid) {
            if !s0.nudged && !watch_running(st, sid) && (agy || !hook_form(cwd)) {
                s0.nudged = true;
                let _ = s0.save(st);
                lines.push(WATCH_LINE.replace("{sid}", sid));
            }
        }
    }
    if let Some(t) = hook_checkin(st, sid, cwd, now, false, agy) {
        lines.push(t);
    }
    (!lines.is_empty()).then(|| context("PostToolUse", &lines.join("\n\n")))
}
