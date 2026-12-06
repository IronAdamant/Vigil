//! `vigil hook <event>`: Claude Code hook input on stdin, local file writes
//! only (SPEC.md section 12). A hook never fails Claude: on any problem it
//! prints `{}` and exits 0.
//!
//! The fields `backgroundTaskId`, `backgroundOutputPath` (Bash
//! tool_response) and `background_tasks` (Stop, SubagentStop) are not in
//! Claude Code's public docs; they were seen in 2.1.337. Without them the
//! scan (`vigil scan`) still finds task shells by their output files.

use crate::activity;
use crate::detect::{self, Scope};
use crate::evidence;
use crate::json::{self, Value};
use crate::model::{Group, Member, Session, Waiter};
use crate::procs::{self, Snapshot};
use crate::shell;
use crate::store::{self, s, u, Store};
use crate::sys;

/// Hook-time check-ins for an active main agent: at most this often.
pub const HOOK_CHECK_SECS: u64 = 60;

pub const WATCH_LINE: &str = "Vigil watches the background processes of this session. When you start background work, also run `vigil watch --session {sid}` with run_in_background: it stays silent while things are busy and finishes with a check-in when something needs your decision (an idle process an agent waits on, a wait that cannot complete, a leftover). Decide, then start it again.";

fn context(event: &str, text: &str) -> String {
    Value::obj(vec![(
        "hookSpecificOutput",
        Value::obj(vec![
            ("hookEventName", Value::str(event)),
            ("additionalContext", Value::str(text)),
        ]),
    )])
    .to_json()
}

/// Run one hook. Returns what to print.
pub fn run(event: &str, stdin: &str) -> String {
    let st = Store::open();
    let out = std::panic::catch_unwind(|| handle(&st, event, stdin))
        .ok()
        .flatten();
    out.unwrap_or_else(|| "{}".to_string())
}

fn handle(st: &Store, event: &str, stdin: &str) -> Option<String> {
    let v = json::parse(stdin).ok()?;
    let sid = s(&v, "session_id");
    if !store::safe_name(&sid) {
        return None;
    }
    let now = store::now();
    let agent = match s(&v, "agent_id") {
        a if a.is_empty() => "main".to_string(),
        a if store::safe_name(&a) => a,
        _ => return None,
    };
    let agent_type = s(&v, "agent_type");
    let cwd = s(&v, "cwd");
    match event {
        "session-start" => session_start(st, &sid, &cwd, now),
        "session-end" => {
            if let Some(mut ss) = Session::load(st, &sid) {
                ss.ended = now;
                let _ = ss.save(st);
            }
            None
        }
        "pre-tool" => {
            active(st, &sid, &agent);
            pre_tool(st, &v, &sid, &agent, &agent_type, now);
            None
        }
        "post-tool" => {
            active(st, &sid, &agent);
            post_tool(st, &v, &sid, &agent, &agent_type, &cwd, now)
        }
        "stop" | "subagent-stop" => {
            if event == "subagent-stop" && agent_type.is_empty() {
                return None; // Claude Code's own helper agents
            }
            stopped(st, &v, &sid, &agent, &agent_type, now);
            None
        }
        "prompt-submit" => {
            let prompt = s(&v, "prompt");
            if let Some((task, status)) = notification(&prompt) {
                if let Some(mut g) = store::safe_name(&task)
                    .then(|| Group::load(st, &task))
                    .flatten()
                {
                    g.finished = status;
                    g.finished_at = now;
                    let _ = g.save(st);
                }
            }
            active(st, &sid, "main");
            hook_checkin(st, &sid, now).map(|t| context("UserPromptSubmit", &t))
        }
        _ => None,
    }
}

/// `<task-id>` and `<status>` of a `<task-notification>` prompt.
pub fn notification(prompt: &str) -> Option<(String, String)> {
    if !prompt.trim_start().starts_with("<task-notification>") {
        return None;
    }
    let tag = |name: &str| -> Option<String> {
        let open = format!("<{name}>");
        let close = format!("</{name}>");
        let a = prompt.find(&open)? + open.len();
        let b = prompt[a..].find(&close)? + a;
        Some(prompt[a..b].trim().to_string())
    };
    let task = tag("task-id")?;
    let status = tag("status").unwrap_or_else(|| "event".into());
    Some((task, status))
}

/// The agent is working again: it no longer waits.
fn active(st: &Store, sid: &str, agent: &str) {
    let mut w = Waiter::load(st, sid, agent);
    if w.stopped_at > 0 || !w.waiting_on.is_empty() {
        w.stopped_at = 0;
        w.waiting_on.clear();
        let _ = w.save(st);
    }
}

fn claude_ancestor() -> Option<sys::ProcInfo> {
    if let Some(pid) = std::env::var("CLAUDE_PID")
        .ok()
        .and_then(|p| p.parse().ok())
    {
        if let Some(p) = sys::info(pid) {
            return Some(p);
        }
    }
    let mut pid = std::process::id() as i32;
    for _ in 0..8 {
        let p = sys::info(pid)?;
        if p.ppid <= 1 {
            return None;
        }
        let parent = sys::info(p.ppid)?;
        if procs::is_claude(&parent) {
            return Some(parent);
        }
        pid = parent.pid;
    }
    None
}

fn ensure_session(st: &Store, sid: &str, cwd: &str, now: u64) -> Session {
    if let Some(s) = Session::load(st, sid) {
        return s;
    }
    let c = claude_ancestor();
    let s = Session {
        id: sid.to_string(),
        project: cwd.to_string(),
        claude_pid: c.as_ref().map(|p| p.pid).unwrap_or(0),
        claude_start_us: c.as_ref().map(|p| p.start_us).unwrap_or(0),
        started: now,
        ..Session::default()
    };
    let _ = s.save(st);
    s
}

fn session_start(st: &Store, sid: &str, cwd: &str, now: u64) -> Option<String> {
    let c = claude_ancestor();
    let mut s = Session::load(st, sid).unwrap_or(Session {
        id: sid.to_string(),
        started: now,
        ..Session::default()
    });
    s.project = cwd.to_string();
    s.ended = 0;
    if let Some(c) = c {
        s.claude_pid = c.pid;
        s.claude_start_us = c.start_us;
    }
    let _ = s.save(st);
    let mut text = WATCH_LINE.replace("{sid}", sid);
    // Leftovers of ended sessions in this project, from their last samples.
    let mut left = Vec::new();
    for g in Group::all(st) {
        if g.session == sid || g.project != cwd || g.project.is_empty() {
            continue;
        }
        let a = crate::model::Activity::load(st, &g.id);
        if a.gone_at > 0 || a.sampled_at == 0 {
            continue;
        }
        if detect::session_alive(st, &g.session, now) {
            continue;
        }
        let alive = a.alive.iter().any(|e| {
            let mut it = e.split(':');
            let pid: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let start: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            detect::same_process(pid, start)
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

fn pending_name(sid: &str, tool_use_id: &str) -> String {
    format!("{sid}-{tool_use_id}")
}

fn pre_tool(st: &Store, v: &Value, sid: &str, agent: &str, agent_type: &str, now: u64) {
    if s(v, "tool_name") != "Bash" {
        return;
    }
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let cmd = s(&input, "command");
    let tid = s(v, "tool_use_id");
    let background = input
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if shell::detaches(&cmd) && store::safe_name(&pending_name(sid, &tid)) {
        let _ = st.write(
            "pending",
            &pending_name(sid, &tid),
            &Value::obj(vec![
                ("at", Value::uint(now)),
                // Pids are handed out in order: the call's shell, and so its
                // process group, comes after this hook's pid.
                ("mark", Value::uint(std::process::id() as u64)),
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
    if !background && shell::is_wait_at(&cmd, &s(v, "cwd")) {
        let mut w = Waiter::load(st, sid, agent);
        w.agent_type = agent_type.to_string();
        w.in_wait_id = tid;
        w.in_wait_command = cmd;
        w.in_wait_since = now;
        let _ = w.save(st);
    }
}

fn post_tool(
    st: &Store,
    v: &Value,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cwd: &str,
    now: u64,
) -> Option<String> {
    let tool = s(v, "tool_name");
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let resp = v.get("tool_response").cloned().unwrap_or(Value::Null);
    let tid = s(v, "tool_use_id");
    let mut registered = false;
    if tool == "Bash" {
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
            let s0 = ensure_session(st, sid, cwd, now);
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
                output: s(&resp, "backgroundOutputPath"),
                registered: now,
                ..Group::default()
            };
            if Group::load(st, &task).is_none() {
                let _ = g.save(st);
                registered = true;
            }
        } else if shell::detaches(&cmd) {
            let own = pending_name(sid, &tid);
            let records = pending_records(st, sid);
            let window = match records.iter().find(|(n, _)| *n == own) {
                Some((_, p)) => Window::of(p, &records),
                None => Window {
                    pre: now.saturating_sub(600),
                    until: u64::MAX,
                    mark: 0,
                    next_mark: 0,
                },
            };
            st.remove("pending", &own);
            ensure_session(st, sid, cwd, now);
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
        }
    } else if tool == "Monitor" {
        let task = s(&resp, "taskId");
        if store::safe_name(&task) && Group::load(st, &task).is_none() {
            let s0 = ensure_session(st, sid, cwd, now);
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
    // Older background calls' records after this call's own: what this call
    // left running is its own (adversarial run 3, 6 Dec: a later call's
    // worker was claimed by an earlier record and given its command).
    registered |= settle_pending(st, sid, now) > 0;
    if agent != "main" {
        return None;
    }
    let mut lines = Vec::new();
    if registered {
        if let Some(mut s0) = Session::load(st, sid) {
            if !s0.nudged && !watch_running(st, sid) {
                s0.nudged = true;
                let _ = s0.save(st);
                lines.push(WATCH_LINE.replace("{sid}", sid));
            }
        }
    }
    if let Some(t) = hook_checkin(st, sid, now) {
        lines.push(t);
    }
    (!lines.is_empty()).then(|| context("PostToolUse", &lines.join("\n\n")))
}

/// Which processes a detaching call may claim: those started from `pre`
/// (seconds) and before `until`, in a process group numbered from `mark`
/// (the pre-tool hook's pid) and before `next_mark` (the session's next
/// detaching call's). 0 marks are unknown.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub pre: u64,
    pub until: u64,
    pub mark: u64,
    pub next_mark: u64,
}

impl Window {
    /// The window of pending record `p` among the session's `records`. With
    /// marks, process groups tell the calls apart (adversarial run 4, 6 Dec:
    /// a background call's `sleep 8 && nohup server &` started its server
    /// during a later call, which took it); without, start times do.
    fn of(p: &Value, records: &[(String, Value)]) -> Window {
        let at = u(p, "at");
        let mark = u(p, "mark");
        let later = |q: &&(String, Value)| {
            let (t, m) = (u(&q.1, "at"), u(&q.1, "mark"));
            if mark > 0 && m > 0 {
                m != mark && pid_after(m, mark)
            } else {
                t > at
            }
        };
        let next_mark = records
            .iter()
            .filter(later)
            .map(|q| u(&q.1, "mark"))
            .filter(|&m| m > 0 && mark > 0)
            .min_by_key(|&m| (m + PID_RANGE - mark % PID_RANGE) % PID_RANGE)
            .unwrap_or(0);
        let until = if mark > 0 {
            u64::MAX
        } else {
            records
                .iter()
                .filter(later)
                .map(|q| u(&q.1, "at"))
                .min()
                .unwrap_or(u64::MAX)
        };
        Window {
            pre: at,
            until,
            mark,
            next_mark,
        }
    }

    fn holds_group(&self, pgid: u64) -> bool {
        (self.mark == 0 || pid_after(pgid, self.mark))
            && (self.next_mark == 0 || !pid_after(pgid, self.next_mark))
    }
}

/// Pids wrap after 99999 on macOS: a pid less than half the range ahead of
/// another, counting around, was handed out after it.
const PID_RANGE: u64 = 100_000;

/// Whether pid `a` was handed out at or after pid `b`.
fn pid_after(a: u64, b: u64) -> bool {
    (a + PID_RANGE - b % PID_RANGE) % PID_RANGE < PID_RANGE / 2
}

/// The session's pending detach records.
fn pending_records(st: &Store, sid: &str) -> Vec<(String, Value)> {
    let prefix = format!("{sid}-");
    st.list("pending")
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .filter_map(|name| st.read("pending", &name).map(|p| (name, p)))
        .collect()
}

/// Register children a returned call left running (maintainer's decision, 6 Dec:
/// `&`, `nohup`, `disown` children are the agent's). Survivors are
/// processes started in the call's window, now orphaned, whose process
/// group leader is gone (or that lead their own group, `setsid`), and that
/// run in the call's folder, write to this session's task files, or carry
/// this session's `CLAUDE_CODE_SESSION_ID`.
#[allow(clippy::too_many_arguments)]
pub fn register_detached(
    st: &Store,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cwd: &str,
    cmd: &str,
    purpose: &str,
    window: Window,
    now: u64,
) -> usize {
    let Ok(snap) = Snapshot::take() else { return 0 };
    let since_us = window.pre.saturating_sub(1) * 1_000_000;
    let until_us = window.until.saturating_mul(1_000_000);
    let real = |p: &std::path::Path| {
        std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string_lossy().into_owned())
    };
    // The call's folder, and every folder the command `cd`s into.
    let mut folders = vec![cwd.to_string(), real(std::path::Path::new(cwd))];
    for d in shell::cd_dirs(cmd) {
        let p = if let Some(rest) = d.strip_prefix("~/") {
            std::env::var_os("HOME")
                .map(|h| std::path::PathBuf::from(h).join(rest))
                .unwrap_or_default()
        } else {
            std::path::Path::new(cwd).join(&d)
        };
        if !p.as_os_str().is_empty() {
            folders.push(real(&p));
        }
    }
    folders.retain(|f| !f.is_empty());
    let mut groups: std::collections::BTreeMap<i32, Vec<&sys::ProcInfo>> = Default::default();
    for p in snap.mine() {
        if p.start_us < since_us
            || p.start_us >= until_us
            || p.pgid <= 0
            || !window.holds_group(p.pgid as u64)
            || (p.ppid > 1 && snap.procs.get(&p.ppid).is_some_and(|pp| pp.pgid != p.pgid))
        {
            continue;
        }
        // This session's id in its environment is proof it came from here.
        // Another id is not proof against: the variable is fixed at exec and
        // need not follow `/clear` or a resume.
        let this_session = sys::env_var(p.pid, "CLAUDE_CODE_SESSION_ID").as_deref() == Some(sid);
        if snap.procs.contains_key(&p.pgid) && !(p.pgid == p.pid && p.ppid == 1 && this_session) {
            // Its group leader is alive: not left behind, unless it is that
            // leader, orphaned, and of this session (a `setsid` daemon).
            continue;
        }
        let here = this_session || sys::cwd(p.pid).is_some_and(|c| folders.contains(&c));
        let ours = sys::fds(p.pid).is_some_and(|f| {
            procs::outputs(&f)
                .iter()
                .any(|(path, _, _)| path.contains(&format!("/{sid}/tasks/")))
        });
        if here || ours {
            groups.entry(p.pgid).or_default().push(p);
        }
    }
    let mut n = 0;
    for (pgid, members) in groups {
        let first = members.iter().map(|p| p.start_us).min().unwrap_or(0);
        let id = format!("g{pgid}-{}", first / 1_000_000);
        if Group::load(st, &id).is_some() {
            continue;
        }
        let g = Group {
            id,
            class: "detached".into(),
            kind: "shell".into(),
            session: sid.to_string(),
            agent: agent.to_string(),
            agent_type: agent_type.to_string(),
            project: cwd.to_string(),
            purpose: if purpose.is_empty() {
                "detached by a returned command".into()
            } else {
                purpose.to_string()
            },
            command: cmd.to_string(),
            registered: now,
            pgid,
            uid: snap.uid,
            members: members
                .iter()
                .map(|p| Member {
                    pid: p.pid,
                    start_us: p.start_us,
                })
                .collect(),
            ..Group::default()
        };
        if g.save(st).is_ok() {
            activity::sample(st, &g, &snap, now);
            n += 1;
        }
    }
    n
}

/// How long a background command that detaches is watched for children it
/// left behind.
const PENDING_SECS: u64 = 600;

/// Background commands that detach (`cd dir && nohup server & disown` with
/// run_in_background): their task shell returns at once and its children
/// outlive it in a group whose leader is gone, often never touching the task
/// file. Nothing is left to find at PostToolUse, so the pending record stays
/// and each later hook call and watcher round looks again: orphaned groups
/// started since the command, in its folders. Cheap when nothing is pending
/// (one directory read). Returns how many groups it registered.
pub fn settle_pending(st: &Store, sid: &str, now: u64) -> usize {
    let records = pending_records(st, sid);
    let mut n = 0;
    for (name, p) in &records {
        let name = name.as_str();
        let at = u(p, "at");
        let age = now.saturating_sub(at);
        if !store::b(p, "background") {
            // A foreground call's record is settled by its own PostToolUse;
            // one left behind (the call was cut off) is dropped.
            if age > PENDING_SECS {
                st.remove("pending", name);
            }
            continue;
        }
        if age >= 2 {
            n += register_detached(
                st,
                sid,
                &s(p, "agent"),
                &s(p, "agent_type"),
                &s(p, "cwd"),
                &s(p, "command"),
                &s(p, "purpose"),
                Window::of(p, &records),
                now,
            );
        }
        if age > PENDING_SECS {
            st.remove("pending", name);
        }
    }
    n
}

fn stopped(st: &Store, v: &Value, sid: &str, agent: &str, agent_type: &str, now: u64) {
    let tasks = v
        .get("background_tasks")
        .and_then(Value::as_array)
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let running: Vec<String> = tasks
        .iter()
        .filter(|t| s(t, "status") == "running")
        .map(|t| s(t, "id"))
        .filter(|id| store::safe_name(id) && id != agent)
        .filter(|id| {
            // The list is the whole session's; keep what this agent waits on:
            // its own groups, and (for the main agent) its sub-agents.
            match Group::load(st, id) {
                Some(g) => g.agent == agent || (agent == "main" && g.agent.is_empty()),
                None => agent == "main",
            }
        })
        .collect();
    let mut w = Waiter::load(st, sid, agent);
    w.agent_type = agent_type.to_string();
    if running.is_empty() {
        if w.stopped_at == 0 && w.waiting_on.is_empty() {
            return;
        }
        w.stopped_at = 0;
        w.waiting_on.clear();
    } else {
        w.stopped_at = now;
        w.waiting_on = running;
    }
    let _ = w.save(st);
}

/// Is a `vigil watch` running for this session?
pub fn watch_running(st: &Store, sid: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(st.file(&format!("watch/{sid}.lock"))) else {
        return false;
    };
    let mut it = text.split_whitespace();
    let pid: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let start: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    detect::same_process(pid, start)
}

/// Check-ins for an active main agent when no watcher is running: sample
/// this session's groups, at most once a minute, and tell what is due.
fn hook_checkin(st: &Store, sid: &str, now: u64) -> Option<String> {
    if watch_running(st, sid) {
        return None;
    }
    let mark = format!("hookcheck-{sid}");
    let last = st.read("throttle", &mark).map(|v| u(&v, "at")).unwrap_or(0);
    if now.saturating_sub(last) < HOOK_CHECK_SECS {
        return None;
    }
    let _ = st.write(
        "throttle",
        &mark,
        &Value::obj(vec![("at", Value::uint(now))]),
    );
    let groups: Vec<Group> = Group::all(st)
        .into_iter()
        .filter(|g| g.session == sid && g.kind == "shell")
        .collect();
    if groups.is_empty() {
        return None;
    }
    let snap = Snapshot::take().ok()?;
    for mut g in groups {
        if g.pgid == 0 && activity::resolve(&mut g, &snap) {
            let _ = g.save(st);
        }
        activity::sample(st, &g, &snap, now);
    }
    let scope = Scope {
        session: Some(sid.to_string()),
        include_told: false,
    };
    let found = detect::findings(st, &scope, None, now);
    if found.is_empty() {
        return None;
    }
    for f in &found {
        detect::mark_told(st, &f.key, now);
    }
    Some(evidence::checkin(&found, Some(sid), now))
}

#[cfg(test)]
mod tests {
    use super::{notification, Value, Window};

    #[test]
    fn parses_notifications() {
        let p = "<task-notification>\n<task-id>bape5dm9o</task-id>\n<tool-use-id>t</tool-use-id>\n<status>killed</status>\n</task-notification>";
        assert_eq!(notification(p), Some(("bape5dm9o".into(), "killed".into())));
        assert_eq!(notification("hello"), None);
    }

    fn rec(at: u64, mark: u64) -> (String, Value) {
        (
            format!("s-{at}-{mark}"),
            Value::obj(vec![("at", Value::uint(at)), ("mark", Value::uint(mark))]),
        )
    }

    #[test]
    fn calls_own_the_groups_numbered_after_them() {
        let records = vec![rec(100, 23170), rec(101, 23180)];
        let a = Window::of(&records[0].1, &records);
        let b = Window::of(&records[1].1, &records);
        assert_eq!((a.next_mark, b.next_mark), (23180, 0));
        assert_eq!(a.until, u64::MAX); // marks, not times, split them
                                       // A's shell (23176) started A's server during B's call.
        assert!(a.holds_group(23176) && !b.holds_group(23176));
        assert!(!a.holds_group(23182) && b.holds_group(23182));
        assert!(!a.holds_group(23100));
    }

    #[test]
    fn pids_wrap() {
        assert!(super::pid_after(5, 99_990));
        assert!(!super::pid_after(99_990, 5));
        let records = vec![rec(100, 99_990), rec(101, 12)];
        let a = Window::of(&records[0].1, &records);
        assert_eq!(a.next_mark, 12);
        assert!(a.holds_group(99_995) && a.holds_group(3) && !a.holds_group(20));
    }

    #[test]
    fn without_marks_start_times_split_them() {
        let records = vec![rec(100, 0), rec(130, 0)];
        let a = Window::of(&records[0].1, &records);
        assert_eq!((a.until, a.next_mark), (130, 0));
        assert!(a.holds_group(1));
    }
}
