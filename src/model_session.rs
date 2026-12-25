//! Session and agent waiter records, host-kind metadata, safe elapsed-time
//! arithmetic, duration parsing/formatting, and argv hashing, re-exported
//! through [`crate::model`].

use crate::json::Value;
use crate::store::{self, b, i, opt_u, s, str_array, strs, u, Store};

/// Maximum duration accepted by [`parse_duration`] (10 years): prevents
/// arithmetic overflow and nonsensical far-future deadlines.
pub const MAX_DURATION_SECS: u64 = 10 * 365 * 86_400;

/// Canonical host identifiers recorded on [`Session`].
pub const HOST_AGY: &str = "agy";
pub const HOST_CLAUDE: &str = "claude";
pub const HOST_GENERIC: &str = "generic";

/// Supported coding-assistant host kinds for hooks and session tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKind {
    Agy,
    Claude,
    Generic,
}

impl HostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HostKind::Agy => HOST_AGY,
            HostKind::Claude => HOST_CLAUDE,
            HostKind::Generic => HOST_GENERIC,
        }
    }

    pub fn parse(raw: &str) -> Option<HostKind> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agy" | "antigravity" => Some(HostKind::Agy),
            "claude" | "claude-code" => Some(HostKind::Claude),
            "generic" => Some(HostKind::Generic),
            _ => None,
        }
    }
}

/// Safe elapsed seconds between `since` and `now`.
///
/// First-principles invariant: an uninitialized timestamp (`since == 0`) or a
/// timestamp ahead of `now` represents "not yet started / unknown", NEVER
/// "elapsed since the 1970 Unix epoch". Returning `0` prevents reporting raw
/// epoch timestamps (e.g. `1797420861`) as bogus idle or running durations.
pub fn elapsed_secs(now: u64, since: u64) -> u64 {
    if since == 0 || since >= now {
        0
    } else {
        now - since
    }
}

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
        self.ended_at == 0
            && ((self.stopped_at > 0 && !self.waiting_on.is_empty())
                || !self.in_wait_command.is_empty())
    }

    /// Elapsed seconds in the current foreground wait (`0` when not waiting,
    /// ended, or when `in_wait_since == 0`).
    pub fn in_wait_for(&self, now: u64) -> u64 {
        if self.ended_at > 0 || self.in_wait_command.is_empty() {
            0
        } else {
            elapsed_secs(now, self.in_wait_since)
        }
    }
}

/// A host session (`sessions/<session>.json`).
///
/// Generalized beyond Claude-only assumptions: records `host` (`"agy"`,
/// `"claude"`, or `"generic"`) and generalized `host_pid` / `host_start_us` /
/// `host_start_id` while retaining full backwards-compatible JSON
/// deserialization and serialization of legacy `claude_pid` fields.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub id: String,
    pub host: String,
    pub project: String,
    pub host_pid: i32,
    pub host_start_us: u64,
    pub host_start_id: u64,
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
    /// Canonical host label for this session (`"agy"`, `"claude"`, or
    /// `"generic"`), inferring `"claude"` for legacy records that only carry
    /// `claude_pid`.
    pub fn effective_host(&self) -> &str {
        if !self.host.is_empty() {
            &self.host
        } else if self.claude_pid > 0 {
            HOST_CLAUDE
        } else {
            HOST_GENERIC
        }
    }

    /// Host process identity `(pid, start_us, start_id)` preferring generalized
    /// `host_pid` and falling back to legacy `claude_pid`.
    pub fn effective_pid(&self) -> (i32, u64, u64) {
        if self.host_pid > 0 {
            (self.host_pid, self.host_start_us, self.host_start_id)
        } else {
            (self.claude_pid, self.claude_start_us, self.claude_start_id)
        }
    }

    /// Update host identity metadata from a detected ancestor/env process.
    pub fn set_host_proc(&mut self, host: HostKind, proc_info: Option<&crate::sys::ProcInfo>) {
        self.host = host.as_str().to_string();
        if let Some(p) = proc_info {
            self.host_pid = p.pid;
            self.host_start_us = p.start_us;
            self.host_start_id = p.identity();
            if host == HostKind::Claude {
                self.claude_pid = p.pid;
                self.claude_start_us = p.start_us;
                self.claude_start_id = p.identity();
            }
        }
    }

    pub fn load(st: &Store, id: &str) -> Option<Session> {
        st.read("sessions", id).map(|v| {
            let claude_pid = i(&v, "claude_pid") as i32;
            let claude_start_us = u(&v, "claude_start_us");
            let claude_start_id = u(&v, "claude_start_id");
            let raw_host_pid = i(&v, "host_pid") as i32;
            let (host_pid, host_start_us, host_start_id) = if raw_host_pid > 0 {
                (raw_host_pid, u(&v, "host_start_us"), u(&v, "host_start_id"))
            } else {
                (claude_pid, claude_start_us, claude_start_id)
            };
            let raw_host = s(&v, "host");
            let host = if !raw_host.is_empty() {
                raw_host
            } else if claude_pid > 0 {
                HOST_CLAUDE.to_string()
            } else {
                HOST_GENERIC.to_string()
            };
            Session {
                id: s(&v, "id"),
                host,
                project: s(&v, "project"),
                host_pid,
                host_start_us,
                host_start_id,
                claude_pid,
                claude_start_us,
                claude_start_id,
                started: u(&v, "started"),
                ended: u(&v, "ended"),
                nudged: b(&v, "nudged"),
                reviewed_previous: b(&v, "reviewed_previous"),
            }
        })
    }

    pub fn save(&self, st: &Store) -> std::io::Result<()> {
        let (pid, start_us, start_id) = self.effective_pid();
        let host = self.effective_host();
        let (cpid, cus, cid) = if host == HOST_CLAUDE {
            (pid, start_us, start_id)
        } else {
            (self.claude_pid, self.claude_start_us, self.claude_start_id)
        };
        st.write(
            "sessions",
            &self.id,
            &Value::obj(vec![
                ("id", Value::str(&self.id)),
                ("host", Value::str(host)),
                ("project", Value::str(&self.project)),
                ("host_pid", Value::int(pid as i64)),
                ("host_start_us", Value::uint(start_us)),
                ("host_start_id", Value::uint(start_id)),
                ("claude_pid", Value::int(cpid as i64)),
                ("claude_start_us", Value::uint(cus)),
                ("claude_start_id", Value::uint(cid)),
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
