//! Session and agent waiter records, plus duration parsing/formatting and
//! argv hashing, re-exported through [`crate::model`].

use crate::json::Value;
use crate::store::{self, b, i, opt_u, s, str_array, strs, u, Store};

/// Maximum duration accepted by [`parse_duration`] (10 years): prevents
/// arithmetic overflow and nonsensical far-future deadlines.
pub const MAX_DURATION_SECS: u64 = 10 * 365 * 86_400;

/// One agent's waiting state (`agents/<session>/<agent>.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Waiter {
    pub session: String,
    pub agent: String,
    pub agent_type: String,
    /// Set when the agent stopped with tasks running; 0 when it is active.
    pub stopped_at: u64,
    /// Ids of the tasks it stopped with, still running.
    pub waiting_on: Vec<String>,
    /// Of those, the sub-agents (`background_tasks` entries of type
    /// `subagent`): their shells may start after the agent stopped.
    pub subagents: Vec<String>,
    /// A foreground wait the agent is inside right now.
    pub in_wait_id: String,
    pub in_wait_command: String,
    pub in_wait_since: u64,
    /// Set when a sub-agent ended (not waiting on tasks to resume it); 0 when active.
    pub ended_at: u64,
}

impl Waiter {
    fn dir(session: &str) -> String {
        format!("agents/{session}")
    }

    pub fn load(st: &Store, session: &str, agent: &str) -> Waiter {
        let mut w = st
            .read(&Waiter::dir(session), agent)
            .map(|v| Waiter {
                session: s(&v, "session"),
                agent: s(&v, "agent"),
                agent_type: s(&v, "agent_type"),
                stopped_at: u(&v, "stopped_at"),
                waiting_on: strs(&v, "waiting_on"),
                subagents: strs(&v, "subagents"),
                in_wait_id: s(&v, "in_wait_id"),
                in_wait_command: s(&v, "in_wait_command"),
                in_wait_since: u(&v, "in_wait_since"),
                ended_at: u(&v, "ended_at"),
            })
            .unwrap_or_default();
        w.session = session.to_string();
        w.agent = agent.to_string();
        w
    }

    pub fn save(&self, st: &Store) -> std::io::Result<()> {
        if !store::safe_name(&self.session) {
            return Ok(());
        }
        st.write(
            &Waiter::dir(&self.session),
            &self.agent,
            &Value::obj(vec![
                ("session", Value::str(&self.session)),
                ("agent", Value::str(&self.agent)),
                ("agent_type", Value::str(&self.agent_type)),
                ("stopped_at", Value::uint(self.stopped_at)),
                ("waiting_on", str_array(&self.waiting_on)),
                ("subagents", str_array(&self.subagents)),
                ("in_wait_id", Value::str(&self.in_wait_id)),
                ("in_wait_command", Value::str(&self.in_wait_command)),
                ("in_wait_since", Value::uint(self.in_wait_since)),
                ("ended_at", Value::uint(self.ended_at)),
            ]),
        )
    }

    pub fn of_session(st: &Store, session: &str) -> Vec<Waiter> {
        if !store::safe_name(session) {
            return Vec::new();
        }
        st.list(&Waiter::dir(session))
            .iter()
            .map(|a| Waiter::load(st, session, a))
            .collect()
    }

    pub fn waits(&self) -> bool {
        self.stopped_at > 0 && !self.waiting_on.is_empty() || !self.in_wait_command.is_empty()
    }
}

/// A host session (`sessions/<session>.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub id: String,
    pub project: String,
    pub claude_pid: i32,
    pub claude_start_us: u64,
    pub claude_start_id: u64,
    pub started: u64,
    pub ended: u64,
    /// The one-line `vigil watch` nudge was given.
    pub nudged: bool,
    /// Leftovers from earlier sessions were listed at its start.
    pub reviewed_previous: bool,
}

impl Session {
    pub fn load(st: &Store, id: &str) -> Option<Session> {
        st.read("sessions", id).map(|v| Session {
            id: s(&v, "id"),
            project: s(&v, "project"),
            claude_pid: i(&v, "claude_pid") as i32,
            claude_start_us: u(&v, "claude_start_us"),
            claude_start_id: u(&v, "claude_start_id"),
            started: u(&v, "started"),
            ended: u(&v, "ended"),
            nudged: b(&v, "nudged"),
            reviewed_previous: b(&v, "reviewed_previous"),
        })
    }

    pub fn save(&self, st: &Store) -> std::io::Result<()> {
        st.write(
            "sessions",
            &self.id,
            &Value::obj(vec![
                ("id", Value::str(&self.id)),
                ("project", Value::str(&self.project)),
                ("claude_pid", Value::int(self.claude_pid as i64)),
                ("claude_start_us", Value::uint(self.claude_start_us)),
                ("claude_start_id", Value::uint(self.claude_start_id)),
                ("started", Value::uint(self.started)),
                ("ended", Value::uint(self.ended)),
                ("nudged", Value::Bool(self.nudged)),
                ("reviewed_previous", Value::Bool(self.reviewed_previous)),
            ]),
        )
    }

    pub fn all(st: &Store) -> Vec<Session> {
        st.list("sessions")
            .iter()
            .filter_map(|id| Session::load(st, id))
            .collect()
    }

    pub fn opt_ended(v: &Value) -> Option<u64> {
        opt_u(v, "ended")
    }
}

/// FNV-1a over the argv, as hex: enough to notice a different command line
/// under a reused pid.
pub fn argv_hash(argv: &[String]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for a in argv {
        for byte in a.bytes().chain(std::iter::once(0)) {
            h ^= byte as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// Parse a duration like `90s`, `20m`, `2h`, `1h30m` or plain seconds.
/// Rejects overflow and durations above [`MAX_DURATION_SECS`].
pub fn parse_duration(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<u64>().ok().filter(|&n| n <= MAX_DURATION_SECS);
    }
    let mut total = 0u64;
    let mut num = String::new();
    for c in t.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        let mul = match c {
            's' => 1u64,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return None,
        };
        let part = n.checked_mul(mul)?;
        total = total.checked_add(part)?;
        if total > MAX_DURATION_SECS {
            return None;
        }
    }
    if !num.is_empty() {
        return None;
    }
    Some(total)
}

/// `90` -> `1m30s`, `7200` -> `2h`.
pub fn fmt_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}
