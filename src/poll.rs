//! Polling (SPEC.md section 17, 11 December): an agent that starts short
//! waits again and again. Each wait alone looks healthy, so nothing else in
//! Vigil sees it (11 Dec: a reviewer sub-agent made 35 short wait loops, one
//! model turn every two and a half minutes for an hour and a half, and the
//! owner noticed before the lead). The agent is told at the moment, through
//! the hook that sees its call; the main agent is told once per agent.

use crate::detect::{told, Finding, Kind, Scope};
use crate::json::Value;
use crate::model::{fmt_duration, parse_duration, Activity, Decision, Group};
use crate::store::{self, s, strs, u, Store};

/// Short waits in the window that make polling, by default.
pub const POLL_COUNT: u64 = 4;
/// The window they are counted in, by default.
pub const POLL_WINDOW_SECS: u64 = 30 * 60;
/// A foreground wait that returned sooner than this is short, by default.
pub const POLL_SHORT_SECS: u64 = 5 * 60;

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| parse_duration(&v))
        .unwrap_or(default)
}

/// `VIGIL_POLL_COUNT`, at least 2.
pub fn count_min() -> u64 {
    setting("VIGIL_POLL_COUNT", POLL_COUNT).max(2)
}

/// `VIGIL_POLL_WINDOW`.
pub fn window() -> u64 {
    setting("VIGIL_POLL_WINDOW", POLL_WINDOW_SECS).max(1)
}

/// `VIGIL_POLL_SHORT`.
pub fn short() -> u64 {
    setting("VIGIL_POLL_SHORT", POLL_SHORT_SECS)
}

const DIR: &str = "polls";

fn ordinal(n: u64) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// What the agent is told at its `n`th short wait in the window.
pub fn nudge(n: u64) -> String {
    format!(
        "vigil: this is your {} short wait in the last {}, and each one costs you another turn. Stop polling: start one wait in the background that ends when what you wait for is done, then end your turn; you will be told when it ends.",
        ordinal(n),
        fmt_duration(window())
    )
}

/// Remove any polling record for `agent` in `sid` (the agent has ended).
pub fn clear_agent(st: &Store, sid: &str, agent: &str) {
    let name = format!("{sid}-{agent}");
    if store::safe_name(&name) {
        st.remove(DIR, &name);
    }
}

/// Remove every polling record belonging to an ended session `sid`.
pub fn clear_session(st: &Store, sid: &str) {
    let prefix = format!("{sid}-");
    for name in st.list(DIR) {
        if name.starts_with(&prefix) {
            st.remove(DIR, &name);
        }
    }
}

/// Count one short wait of `agent` (a foreground wait that returned within
/// `short()`, or a timer started in the background). Returns what to tell
/// the agent when it is its `count_min()`th or later in the window. The
/// first time, the main agent's finding is armed (`findings`).
pub fn count(
    st: &Store,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cmd: &str,
    now: u64,
) -> Option<String> {
    let name = format!("{sid}-{agent}");
    if !store::safe_name(sid) || !store::safe_name(agent) || !store::safe_name(&name) {
        return None;
    }
    st.with_lock(DIR, &name, || {
        let rec = st.read(DIR, &name);
        let mut times: Vec<u64> = rec
            .as_ref()
            .map(|r| strs(r, "times"))
            .unwrap_or_default()
            .iter()
            .filter_map(|t| t.parse().ok())
            .filter(|t: &u64| now.saturating_sub(*t) < window())
            .collect();
        times.push(now);
        let n = times.len() as u64;
        let mut flagged_at = rec.as_ref().map(|r| u(r, "flagged_at")).unwrap_or(0);
        let mut flagged_n = rec.as_ref().map(|r| u(r, "flagged_n")).unwrap_or(0);
        let due = n >= count_min();
        if due && flagged_at == 0 {
            flagged_at = now;
            flagged_n = n;
        }
        let _ = st.write(
            DIR,
            &name,
            &Value::obj(vec![
                ("session", Value::str(sid)),
                ("agent", Value::str(agent)),
                ("agent_type", Value::str(agent_type)),
                ("at", Value::uint(now)),
                (
                    "times",
                    Value::Array(times.iter().map(|t| Value::str(t.to_string())).collect()),
                ),
                ("last", Value::str(cmd)),
                ("flagged_at", Value::uint(flagged_at)),
                ("flagged_n", Value::uint(flagged_n)),
                // How many the agent had made by the latest count, for the lead.
                ("n", Value::uint(n)),
            ]),
        );
        due.then(|| nudge(n))
    })
    .ok()
    .flatten()
}

/// The main agent's findings: each live sub-agent found polling within the
/// current window, once (its key is per agent and session). Findings die with
/// their agent and their session.
pub fn findings(st: &Store, scope: &Scope, now: u64) -> Vec<Finding> {
    let mut out = Vec::new();
    for name in st.list(DIR) {
        let Some(r) = st.read(DIR, &name) else {
            continue;
        };
        let (sid, agent) = (s(&r, "session"), s(&r, "agent"));
        let flagged_at = u(&r, "flagged_at");
        if sid.is_empty() {
            st.remove(DIR, &name);
            continue;
        }
        if flagged_at == 0 || agent == "main" || agent.is_empty() {
            continue;
        }
        if !crate::detect::session_alive(st, &sid, now) {
            st.remove(DIR, &name);
            continue;
        }
        if crate::model::Waiter::load(st, &sid, &agent).ended_at > 0 {
            st.remove(DIR, &name);
            continue;
        }
        let at = u(&r, "at");
        if at == 0 || now.saturating_sub(at) >= window() {
            continue;
        }
        if scope.session.as_ref().is_some_and(|x| *x != sid) {
            continue;
        }
        if let Some(root) = &scope.project_root {
            let sess_proj = crate::model::Session::load(st, &sid)
                .map(|ss| ss.project)
                .unwrap_or_default();
            if !crate::detect::path_in_project(&sess_proj, root) {
                continue;
            }
        }
        let key = format!("polling@{sid}@{agent}");
        if !scope.include_told && told(st, &key) {
            continue;
        }
        let n = u(&r, "n").max(u(&r, "flagged_n"));
        let agent_type = s(&r, "agent_type");
        let last = crate::evidence::defang(&s(&r, "last"));
        out.push(Finding {
            kind: Kind::Polling,
            group: Group {
                id: agent.clone(),
                class: "agent".into(),
                kind: "polling".into(),
                session: sid,
                agent: agent.clone(),
                agent_type: agent_type.clone(),
                purpose: "short waits, again and again".into(),
                command: last.clone(),
                registered: flagged_at,
                ..Group::default()
            },
            activity: Activity::default(),
            decision: Decision::default(),
            waiters: Vec::new(),
            reason: format!(
                "{} short waits within {}, each one a turn of its own: it polls instead of waiting once (the latest: `{}`). It was told at its {} to start one wait in the background and end its turn.",
                n,
                fmt_duration(window()),
                crate::evidence::defang(&crate::evidence::cut(&last, 100)),
                ordinal(u(&r, "flagged_n").max(count_min())),
            ),
            key,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn ordinals() {
        let got: Vec<String> = [1, 2, 3, 4, 11, 12, 13, 21, 22, 35, 111]
            .iter()
            .map(|&n| super::ordinal(n))
            .collect();
        assert_eq!(
            got,
            ["1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "35th", "111th"]
        );
    }
}
