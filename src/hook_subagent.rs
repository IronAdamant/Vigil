//! Waiter lifecycle, sub-agent stop holds, and hook-time check-ins for
//! [`crate::hook`], split into a dedicated module (`<500` executable lines).

use crate::activity;
use crate::detect::{self, Scope};
use crate::evidence;
use crate::json::Value;
use crate::model::{elapsed_secs, Group, Waiter};
use crate::procs::Snapshot;
use crate::shell;
use crate::store::{self, s, u, Store};

/// Hook-time check-ins for an active main agent: at most this often.
pub const HOOK_CHECK_SECS: u64 = 60;

/// The hold's instructions, after the shells it names.
pub const HOLD_TEXT: &str = "Decide each now: `vigil kill <id>` one you no longer need; `vigil keep <id>` one that must outlive you, and say so in your report; `vigil expect <id> <duration>` one that is only slow. To have the result of one you keep running, start one wait in the background that ends when it does, then end your turn: you will be told when that wait ends. Do not wait in a loop of short waits.";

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
pub fn active(st: &Store, sid: &str, agent: &str) {
    let mut w = Waiter::load(st, sid, agent);
    if w.stopped_at > 0 || w.ended_at > 0 || !w.waiting_on.is_empty() || !w.subagents.is_empty() {
        w.stopped_at = 0;
        w.ended_at = 0;
        w.waiting_on.clear();
        w.subagents.clear();
        let _ = w.save(st);
    }
}

/// Mark every waiter of an ended session as ended and clear pending wait state
/// so no stale waiter from an ended session can ever appear as active.
pub fn end_session_waiters(st: &Store, sid: &str, now: u64) {
    for mut w in Waiter::of_session(st, sid) {
        w.stopped_at = 0;
        w.waiting_on.clear();
        w.subagents.clear();
        w.in_wait_id.clear();
        w.in_wait_command.clear();
        w.in_wait_since = 0;
        if w.ended_at == 0 {
            w.ended_at = now;
        }
        let _ = w.save(st);
    }
}

pub fn stopped(st: &Store, v: &Value, sid: &str, agent: &str, agent_type: &str, now: u64) {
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
        .filter(|id| match Group::load(st, id) {
            Some(g) => g.agent == agent || (agent == "main" && g.agent.is_empty()),
            None => agent == "main",
        })
        .collect();
    let subagents: Vec<String> = tasks
        .iter()
        .filter(|t| s(t, "status") == "running" && s(t, "type") == "subagent")
        .map(|t| s(t, "id"))
        .filter(|id| running.contains(id))
        .collect();
    let mut w = Waiter::load(st, sid, agent);
    w.agent_type = agent_type.to_string();
    if running.is_empty() {
        if w.stopped_at == 0 && w.waiting_on.is_empty() && w.subagents.is_empty() {
            return;
        }
        w.stopped_at = 0;
        w.waiting_on.clear();
        w.subagents.clear();
    } else {
        w.stopped_at = now;
        w.waiting_on = running;
        w.subagents = subagents;
    }
    let _ = w.save(st);
}

/// Hold a sub-agent back once if shells it started still run and will not wake
/// it or may never end.
pub fn subagent_hold(st: &Store, v: &Value, sid: &str, agent: &str, now: u64) -> Option<String> {
    if agent == "main" || store::b(v, "stop_hook_active") {
        return None;
    }
    let tasks = v
        .get("background_tasks")
        .and_then(Value::as_array)
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let listed_running = |id: &str| {
        tasks
            .iter()
            .any(|t| s(t, "id") == id && s(t, "status") == "running")
    };
    let mine: Vec<Group> = Group::all(st)
        .into_iter()
        .filter(|g| g.session == sid && g.agent == agent && g.kind == "shell")
        .filter(|g| g.finished.is_empty())
        .filter(|g| {
            let d = crate::model::Decision::load(st, &g.id);
            !d.kept(now) && d.expect_secs == 0
        })
        .collect();
    if mine.is_empty() {
        return None;
    }
    let snap = Snapshot::take().ok()?;
    let all = Group::all(st);
    let mut claimed: std::collections::HashSet<i32> = all
        .iter()
        .filter(|g| g.pgid > 0 && crate::model::Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    let mut left: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for mut g in mine {
        if crate::model::Activity::load(st, &g.id).gone_at > 0 && !listed_running(&g.id) {
            continue;
        }
        if g.pgid == 0 && activity::resolve_with_claimed(&mut g, &snap, &claimed) {
            if g.pgid > 0 {
                claimed.insert(g.pgid);
            }
            let _ = g.save(st);
        }
        let alive = !activity::live_members(&g, &snap).is_empty();
        if !alive && !listed_running(&g.id) {
            continue;
        }
        let a = if alive {
            activity::sample(st, &g, &snap, now)
        } else {
            crate::model::Activity::load(st, &g.id)
        };
        let why = if !listed_running(&g.id) || activity::exit_code(&g).is_some() {
            "it will not wake you: it is not a running background task of yours (a detached leftover, or what a task whose shell exited left behind)".to_string()
        } else if let Some(c) = shell::is_wait_at(&g.command, &g.project)
            .then(|| detect::cannot_arrive_for(st, &g, &snap, now))
            .flatten()
        {
            format!("it may never end: {c}")
        } else if alive
            && a.sampled_at > 0
            && a.idle_samples > 0
            && detect::idle_enough(&a, now)
            && detect::held_busy(st, &all, &g, now).is_none()
            && !detect::busy_relative(st, &g, &a)
        {
            format!(
                "it may never end: idle {}",
                crate::model::fmt_duration(a.idle_for(now))
            )
        } else {
            continue;
        };
        ids.push(g.id.clone());
        left.push(format!(
            "{} \"{}\" (running {}): {why}",
            g.id,
            evidence::defang(&g.purpose),
            crate::model::fmt_duration(elapsed_secs(now, g.registered))
        ));
    }
    if left.is_empty() {
        return None;
    }
    left.sort();
    ids.sort();
    let key = format!("subhold@{sid}@{agent}@{}", ids.join(","));
    if !detect::claim_told(st, &key, now) {
        return None;
    }
    Some(format!(
        "You are ending while shells you started still run that will not wake you or may never end: {}. {HOLD_TEXT}",
        left.join("; ")
    ))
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
pub fn hook_checkin(
    st: &Store,
    sid: &str,
    cwd: &str,
    now: u64,
    at_stop: bool,
    agy: bool,
) -> Option<String> {
    if watch_running(st, sid) {
        return None;
    }
    let mark = format!("hookcheck-{sid}");
    let last = st.read("throttle", &mark).map(|v| u(&v, "at")).unwrap_or(0);
    if !at_stop && now.saturating_sub(last) < HOOK_CHECK_SECS {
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
    let prefix = format!("{sid}-");
    let polling = st.list("polls").iter().any(|n| n.starts_with(&prefix));
    if groups.is_empty() && !polling {
        return None;
    }
    let snap = if groups.is_empty() {
        None
    } else {
        Some(Snapshot::take().ok()?)
    };
    let mut claimed: std::collections::HashSet<i32> = groups
        .iter()
        .filter(|g| g.pgid > 0 && crate::model::Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    for mut g in groups {
        let Some(snap) = &snap else { break };
        if crate::model::Activity::load(st, &g.id).gone_at > 0 {
            continue;
        }
        if (g.pgid == 0 && activity::resolve_with_claimed(&mut g, snap, &claimed))
            || (g.pgid != 0 && activity::resolve_again(&mut g, snap))
        {
            if g.pgid > 0 {
                claimed.insert(g.pgid);
            }
            let _ = g.save(st);
        }
        activity::sample(st, &g, snap, now);
    }
    let scope = Scope {
        session: Some(sid.to_string()),
        project_root: None,
        include_told: false,
    };
    let found: Vec<detect::Finding> = detect::findings(st, &scope, None, now)
        .into_iter()
        .filter(|f| detect::claim_told(st, &f.key, now))
        .collect();
    if found.is_empty() {
        return None;
    }
    let form = if !agy && crate::hook::hook_form(cwd) {
        evidence::Watcher::ByHook
    } else {
        evidence::Watcher::ByHand
    };
    Some(evidence::checkin(&found, Some(sid), now, form))
}

#[cfg(test)]
mod tests {
    use super::notification;

    #[test]
    fn parses_notifications() {
        let p = "<task-notification>\n<task-id>bape5dm9o</task-id>\n<tool-use-id>t</tool-use-id>\n<status>killed</status>\n</task-notification>";
        assert_eq!(notification(p), Some(("bape5dm9o".into(), "killed".into())));
        assert_eq!(notification("hello"), None);
    }
}
