//! The records Vigil keeps (SPEC.md sections 2, 3, 6) and how they are
//! stored. Each struct maps to one file kind in `store`.

use crate::json::Value;
use crate::store::{self, b, i, opt_u, s, str_array, strs, u, Store};

/// One process of a group, with the start identity that makes it unique.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Member {
    pub pid: i32,
    pub start_us: u64,
    /// Stable start token when different from `start_us` (Linux `boot_id` +
    /// monotonic `/proc/<pid>/stat` field 22, immune to wall-clock steps).
    pub start_id: u64,
}

impl Member {
    pub fn from_proc(p: &crate::sys::ProcInfo) -> Member {
        Member {
            pid: p.pid,
            start_us: p.start_us,
            start_id: if p.start_id != 0 && p.start_id != p.start_us {
                p.start_id
            } else {
                0
            },
        }
    }

    pub fn matches(&self, p: &crate::sys::ProcInfo) -> bool {
        if self.pid != p.pid {
            return false;
        }
        if self.start_id != 0 && p.start_id != 0 {
            self.start_id == p.start_id
        } else {
            self.start_us == p.start_us
        }
    }
}

/// A watched process group (`groups/<id>.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    pub id: String,
    /// `task`, `detached` or `unmarked`.
    pub class: String,
    /// `shell` or `monitor`.
    pub kind: String,
    pub session: String,
    /// `main` or a sub-agent id.
    pub agent: String,
    pub agent_type: String,
    pub project: String,
    pub purpose: String,
    pub command: String,
    /// Claude Code's output file for the task, if any.
    pub output: String,
    pub registered: u64,
    /// Process group id, 0 until resolved.
    pub pgid: i32,
    pub uid: u32,
    /// The members seen at registration or resolution (identity).
    pub members: Vec<Member>,
    /// Hash of the leader's argv, when the leader was seen.
    pub argv_hash: String,
    /// Set from a task notification: `completed`, `failed`, `killed`, ...
    pub finished: String,
    pub finished_at: u64,
    /// A Monitor's deadline (registration plus its timeout); 0 for shells.
    pub expires: u64,
}

impl Group {
    pub fn owned(&self) -> bool {
        self.class == "task" || self.class == "detached"
    }

    pub fn to_value(&self) -> Value {
        let members = Value::Array(
            self.members
                .iter()
                .map(|m| {
                    let mut fields = vec![
                        ("pid", Value::int(m.pid as i64)),
                        ("start_us", Value::uint(m.start_us)),
                    ];
                    if m.start_id != 0 {
                        fields.push(("start_id", Value::uint(m.start_id)));
                    }
                    Value::obj(fields)
                })
                .collect(),
        );
        Value::obj(vec![
            ("id", Value::str(&self.id)),
            ("class", Value::str(&self.class)),
            ("kind", Value::str(&self.kind)),
            ("session", Value::str(&self.session)),
            ("agent", Value::str(&self.agent)),
            ("agent_type", Value::str(&self.agent_type)),
            ("project", Value::str(&self.project)),
            ("purpose", Value::str(&self.purpose)),
            ("command", Value::str(&self.command)),
            ("output", Value::str(&self.output)),
            ("registered", Value::uint(self.registered)),
            ("pgid", Value::int(self.pgid as i64)),
            ("uid", Value::uint(self.uid as u64)),
            ("members", members),
            ("argv_hash", Value::str(&self.argv_hash)),
            ("finished", Value::str(&self.finished)),
            ("finished_at", Value::uint(self.finished_at)),
            ("expires", Value::uint(self.expires)),
        ])
    }

    pub fn from_value(v: &Value) -> Group {
        let members = v
            .get("members")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|m| Member {
                        pid: i(m, "pid") as i32,
                        start_us: u(m, "start_us"),
                        start_id: u(m, "start_id"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Group {
            id: s(v, "id"),
            class: s(v, "class"),
            kind: s(v, "kind"),
            session: s(v, "session"),
            agent: s(v, "agent"),
            agent_type: s(v, "agent_type"),
            project: s(v, "project"),
            purpose: s(v, "purpose"),
            command: s(v, "command"),
            output: s(v, "output"),
            registered: u(v, "registered"),
            pgid: i(v, "pgid") as i32,
            uid: u(v, "uid") as u32,
            members,
            argv_hash: s(v, "argv_hash"),
            finished: s(v, "finished"),
            finished_at: u(v, "finished_at"),
            expires: u(v, "expires"),
        }
    }

    pub fn load(st: &Store, id: &str) -> Option<Group> {
        st.read("groups", id).map(|v| Group::from_value(&v))
    }

    pub fn save(&self, st: &Store) -> std::io::Result<()> {
        st.write("groups", &self.id, &self.to_value())
    }

    pub fn all(st: &Store) -> Vec<Group> {
        st.list("groups")
            .iter()
            .filter_map(|id| Group::load(st, id))
            .collect()
    }
}

/// The main agent's decisions about a group (`decisions/<id>.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Decision {
    pub id: String,
    /// Expected total running time, seconds; 0 = none given.
    pub expect_secs: u64,
    pub keep: bool,
    /// 0 = kept until released.
    pub keep_until: u64,
    pub snooze_until: u64,
    /// One line per decision: `<time> <verb> <detail>`.
    pub log: Vec<String>,
}

impl Decision {
    pub fn kept(&self, now: u64) -> bool {
        self.keep && (self.keep_until == 0 || now < self.keep_until)
    }

    pub fn snoozed(&self, now: u64) -> bool {
        now < self.snooze_until
    }

    pub fn load(st: &Store, id: &str) -> Decision {
        match st.read("decisions", id) {
            Some(v) => Decision {
                id: id.to_string(),
                expect_secs: u(&v, "expect_secs"),
                keep: b(&v, "keep"),
                keep_until: u(&v, "keep_until"),
                snooze_until: u(&v, "snooze_until"),
                log: strs(&v, "log"),
            },
            None => Decision {
                id: id.to_string(),
                ..Decision::default()
            },
        }
    }

    pub fn save(&self, st: &Store) -> std::io::Result<()> {
        st.write(
            "decisions",
            &self.id,
            &Value::obj(vec![
                ("id", Value::str(&self.id)),
                ("expect_secs", Value::uint(self.expect_secs)),
                ("keep", Value::Bool(self.keep)),
                ("keep_until", Value::uint(self.keep_until)),
                ("snooze_until", Value::uint(self.snooze_until)),
                ("log", str_array(&self.log)),
            ]),
        )
    }
}

/// The idle clock and what has been told (`activity/<id>.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Activity {
    pub id: String,
    pub sampled_at: u64,
    pub first_seen: u64,
    pub last_active: u64,
    /// Which signal was last seen: `output`, `cpu`, `disk`, `network`, `start`.
    pub last_signal: String,
    /// Consecutive idle samples.
    pub idle_samples: u64,
    pub cpu_ns: u64,
    pub disk_bytes: u64,
    /// `path=size` for every output file of the group.
    pub outputs: Vec<String>,
    /// `local-remote` port pairs of connected sockets.
    pub conns: Vec<String>,
    pub listening: Vec<String>,
    /// Pids alive at the last sample (`pid:start_us`).
    pub alive: Vec<String>,
    pub output_unlinked: bool,
    pub orphaned: bool,
    /// Pids stopped by a signal at the last sample.
    pub stopped: Vec<String>,
    /// When the `sleep` the group sits in ends (seconds since the epoch),
    /// if a `sleep` and shells were all it ran at the last sample; else 0.
    pub sleep_until: u64,
    /// That `sleep`'s arguments, for the evidence.
    pub sleep_args: String,
    pub gone_at: u64,
    /// Last CPU share over the last window, in hundredths of a percent.
    pub cpu_bp: u64,
    /// What was told: `<kind>@<spell>` entries, and when.
    pub told: Vec<String>,
    pub told_at: u64,
    /// The cargo lock its last output line says it waits for (`build
    /// directory`, `package cache`), at the last sample; empty otherwise.
    pub lock_wait: String,
    /// The cargo and rustc processes outside the group that may hold that
    /// lock, with their children (`pid:start_us:cpu_ns:io_bytes:name`).
    pub lock_procs: Vec<String>,
    /// When those processes were last seen busy; 0 if never.
    pub lock_active: u64,
}

impl Activity {
    pub fn load(st: &Store, id: &str) -> Activity {
        match st.read("activity", id) {
            Some(v) => Activity {
                id: id.to_string(),
                sampled_at: u(&v, "sampled_at"),
                first_seen: u(&v, "first_seen"),
                last_active: u(&v, "last_active"),
                last_signal: s(&v, "last_signal"),
                idle_samples: u(&v, "idle_samples"),
                cpu_ns: u(&v, "cpu_ns"),
                disk_bytes: u(&v, "disk_bytes"),
                outputs: strs(&v, "outputs"),
                conns: strs(&v, "conns"),
                listening: strs(&v, "listening"),
                alive: strs(&v, "alive"),
                output_unlinked: b(&v, "output_unlinked"),
                orphaned: b(&v, "orphaned"),
                stopped: strs(&v, "stopped"),
                sleep_until: u(&v, "sleep_until"),
                sleep_args: s(&v, "sleep_args"),
                gone_at: u(&v, "gone_at"),
                cpu_bp: u(&v, "cpu_bp"),
                told: strs(&v, "told"),
                told_at: u(&v, "told_at"),
                lock_wait: s(&v, "lock_wait"),
                lock_procs: strs(&v, "lock_procs"),
                lock_active: u(&v, "lock_active"),
            },
            None => Activity {
                id: id.to_string(),
                ..Activity::default()
            },
        }
    }

    pub fn save(&self, st: &Store) -> std::io::Result<()> {
        st.write(
            "activity",
            &self.id,
            &Value::obj(vec![
                ("id", Value::str(&self.id)),
                ("sampled_at", Value::uint(self.sampled_at)),
                ("first_seen", Value::uint(self.first_seen)),
                ("last_active", Value::uint(self.last_active)),
                ("last_signal", Value::str(&self.last_signal)),
                ("idle_samples", Value::uint(self.idle_samples)),
                ("cpu_ns", Value::uint(self.cpu_ns)),
                ("disk_bytes", Value::uint(self.disk_bytes)),
                ("outputs", str_array(&self.outputs)),
                ("conns", str_array(&self.conns)),
                ("listening", str_array(&self.listening)),
                ("alive", str_array(&self.alive)),
                ("output_unlinked", Value::Bool(self.output_unlinked)),
                ("orphaned", Value::Bool(self.orphaned)),
                ("stopped", str_array(&self.stopped)),
                ("sleep_until", Value::uint(self.sleep_until)),
                ("sleep_args", Value::str(&self.sleep_args)),
                ("gone_at", Value::uint(self.gone_at)),
                ("cpu_bp", Value::uint(self.cpu_bp)),
                ("told", str_array(&self.told)),
                ("told_at", Value::uint(self.told_at)),
                ("lock_wait", Value::str(&self.lock_wait)),
                ("lock_procs", str_array(&self.lock_procs)),
                ("lock_active", Value::uint(self.lock_active)),
            ]),
        )
    }

    /// Seconds since the group was last active (0 when never sampled).
    pub fn idle_for(&self, now: u64) -> u64 {
        if self.last_active == 0 {
            0
        } else {
            now.saturating_sub(self.last_active)
        }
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
        self.stopped_at > 0 && !self.waiting_on.is_empty() || !self.in_wait_command.is_empty()
    }
}

/// A Claude Code session (`sessions/<session>.json`).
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
pub fn parse_duration(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(n) = t.parse::<u64>() {
        return Some(n);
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
        total += n * match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => return None,
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Some(90));
        assert_eq!(parse_duration("20m"), Some(1200));
        assert_eq!(parse_duration("1h30m"), Some(5400));
        assert_eq!(parse_duration("2x"), None);
        assert_eq!(parse_duration("5m3"), None);
        assert_eq!(fmt_duration(90), "1m30s");
        assert_eq!(fmt_duration(7200), "2h");
        assert_eq!(fmt_duration(0), "0s");
    }

    #[test]
    fn group_round_trips() {
        let g = Group {
            id: "b1".into(),
            class: "task".into(),
            members: vec![Member {
                pid: 42,
                start_us: 7,
                start_id: 0,
            }],
            pgid: 42,
            ..Group::default()
        };
        assert_eq!(Group::from_value(&g.to_value()), g);
    }

    #[test]
    fn argv_hash_differs() {
        assert_ne!(
            argv_hash(&["a".into(), "b".into()]),
            argv_hash(&["ab".into()])
        );
    }
}
