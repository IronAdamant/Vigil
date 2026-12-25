//! Detached-child registration and pending-call windows for [`crate::hook`],
//! kept in a dedicated module so every file stays under 500 executable lines.

use crate::activity;
use crate::json::Value;
use crate::model::{Group, Member};
use crate::procs::{self, Snapshot};
use crate::shell;
use crate::store::{self, s, u, Store};
use crate::sys;

/// How long a background command that detaches is watched for children it
/// left behind.
pub const PENDING_SECS: u64 = 600;

/// Pids wrap after 99999 on macOS: a pid less than half the range ahead of
/// another, counting around, was handed out after it.
const PID_RANGE: u64 = 100_000;

/// The command leaves a child running that it does not wait for.
pub fn detaches(tool: &str, cmd: &str) -> bool {
    let ps_detach =
        |c: &str| (c.contains("start-process") && !c.contains("-wait")) || c.contains("start-job");
    if tool == "PowerShell" {
        ps_detach(&cmd.to_ascii_lowercase())
    } else if tool == "run_command" && cfg!(windows) {
        ps_detach(&cmd.to_ascii_lowercase()) || shell::detaches_for(tool, cmd)
    } else {
        shell::detaches_for(tool, cmd)
    }
}

/// The pre-tool hook's pid, when pids are handed out in order (Unix). On
/// Windows they are not, so calls are told apart by time alone.
pub fn pid_mark() -> u64 {
    if cfg!(windows) {
        0
    } else {
        std::process::id() as u64
    }
}

/// Whether pid `a` was handed out at or after pid `b`.
pub fn pid_after(a: u64, b: u64) -> bool {
    (a + PID_RANGE - b % PID_RANGE) % PID_RANGE < PID_RANGE / 2
}

pub fn pending_name(sid: &str, tool_use_id: &str) -> String {
    format!("{sid}-{tool_use_id}")
}

/// Whether a foreground shell call of the session began at or before
/// `started` (seconds) and has not yet returned.
pub fn foreground_in_flight(st: &Store, sid: &str, started: u64, now: u64) -> bool {
    let prefix = format!("{sid}-");
    let fresh = |dir: &str, foreground_only: bool| {
        st.list(dir).into_iter().any(|name| {
            name.starts_with(&prefix)
                && st.read(dir, &name).is_some_and(|r| {
                    let at = u(&r, "at");
                    now.saturating_sub(at) <= PENDING_SECS
                        && at <= started.saturating_add(1)
                        && !(foreground_only && store::b(&r, "background"))
                })
        })
    };
    fresh("calls", true) || fresh("pending", true)
}

/// Which processes a detaching call may claim: those started from `pre`
/// (seconds) and before `until`, in a process group numbered from `mark`
/// and before `next_mark`. 0 marks are unknown.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub pre: u64,
    pub until: u64,
    pub mark: u64,
    pub next_mark: u64,
    /// Only what carries this session's id is taken.
    pub proof_only: bool,
}

impl Window {
    pub fn of(p: &Value, records: &[(String, Value)]) -> Window {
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
            proof_only: false,
        }
    }

    pub fn holds_group(&self, pgid: u64) -> bool {
        (self.mark == 0 || pid_after(pgid, self.mark))
            && (self.next_mark == 0 || !pid_after(pgid, self.next_mark))
    }
}

/// The session's pending detach records.
pub fn pending_records(st: &Store, sid: &str) -> Vec<(String, Value)> {
    let prefix = format!("{sid}-");
    st.list("pending")
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .filter_map(|name| st.read("pending", &name).map(|p| (name, p)))
        .collect()
}

/// Register children a returned call left running (`&`, `nohup`, `disown`,
/// `Start-Process`, or orphaned children carrying this session's id).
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
        if cfg!(windows) {
            return crate::paths::real(&p.to_string_lossy());
        }
        std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string_lossy().into_owned())
    };
    let mut folders = vec![cwd.to_string(), real(std::path::Path::new(cwd))];
    for d in shell::cd_dirs(cmd) {
        let p = if let Some(rest) = d.strip_prefix("~/") {
            let h = crate::paths::home();
            if h.is_empty() {
                std::path::PathBuf::new()
            } else {
                std::path::PathBuf::from(h).join(rest)
            }
        } else if cfg!(windows) {
            std::path::PathBuf::from(if crate::paths::is_abs(&d) {
                crate::paths::native(&d)
            } else {
                crate::paths::join(cwd, &d)
            })
        } else {
            std::path::Path::new(cwd).join(&d)
        };
        if !p.as_os_str().is_empty() {
            folders.push(real(&p));
        }
    }
    folders.retain(|f| !f.is_empty());
    let task_marker = format!("/{sid}/tasks/");
    let known: std::collections::BTreeSet<i32> = Group::all(st)
        .into_iter()
        .filter(|g| crate::model::Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    // Never claim Vigil's own process, its ancestors, their process groups, or
    // any group holding a host agent. On Windows under Windows Terminal, the
    // console host (`OpenConsole.exe`) is omitted from `snap.procs`, so the
    // interactive host console otherwise looks leaderless.
    let me = std::process::id() as i32;
    let mut own_pids = std::collections::HashSet::new();
    let mut own_pgids = std::collections::HashSet::new();
    let mut cur = me;
    for _ in 0..32 {
        if !own_pids.insert(cur) {
            break;
        }
        let Some(info) = snap.procs.get(&cur) else {
            break;
        };
        if info.pgid > 0 {
            own_pgids.insert(info.pgid);
        }
        if info.ppid <= 1 {
            break;
        }
        cur = info.ppid;
    }
    let mut groups: std::collections::BTreeMap<i32, Vec<&sys::ProcInfo>> = Default::default();
    for p in snap.mine() {
        if p.start_us < since_us
            || p.pgid <= 0
            || own_pids.contains(&p.pid)
            || own_pgids.contains(&p.pgid)
            || procs::is_host_agent(p)
            || (window.proof_only && known.contains(&p.pgid))
            || !window.holds_group(p.pgid as u64)
            || (p.ppid > 1 && snap.procs.get(&p.ppid).is_some_and(|pp| pp.pgid != p.pgid))
        {
            continue;
        }
        let this_session = sys::env_var(p.pid, "CLAUDE_CODE_SESSION_ID").as_deref() == Some(sid)
            || sys::env_var(p.pid, "ANTIGRAVITY_CONVERSATION_ID").as_deref() == Some(sid);
        if p.start_us >= until_us && !(window.mark == 0 && cfg!(windows) && this_session) {
            continue;
        }
        if snap.procs.contains_key(&p.pgid) && !(p.pgid == p.pid && p.ppid == 1 && this_session) {
            continue;
        }
        let here = this_session
            || (!window.proof_only
                && sys::cwd(p.pid)
                    .is_some_and(|c| folders.iter().any(|f| crate::paths::same(f, &c))));
        let ours = sys::fds(p.pid).is_some_and(|f| {
            procs::outputs(&f).iter().any(|(path, _, _)| {
                if cfg!(windows) {
                    path.replace('\\', "/").contains(&task_marker)
                } else {
                    path.contains(&task_marker)
                }
            })
        });
        if here || (ours && !window.proof_only) {
            groups.entry(p.pgid).or_default().push(p);
        }
    }
    let mut n = 0;
    for (pgid, members) in groups {
        if snap
            .group(pgid)
            .iter()
            .any(|m| own_pids.contains(&m.pid) || procs::is_host_agent(m))
        {
            continue;
        }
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
            members: members.iter().map(|p| Member::from_proc(p)).collect(),
            ..Group::default()
        };
        if g.save(st).is_ok() {
            activity::sample(st, &g, &snap, now);
            n += 1;
        }
    }
    n
}

/// Settle pending background detach records whose children outlived their shell.
pub fn settle_pending(st: &Store, sid: &str, now: u64) -> usize {
    let records = pending_records(st, sid);
    let mut n = 0;
    for (name, p) in &records {
        let name = name.as_str();
        let at = u(p, "at");
        let age = now.saturating_sub(at);
        if !store::b(p, "background") {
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

#[cfg(test)]
mod tests {
    use super::{pid_after, Value, Window};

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
        assert_eq!(a.until, u64::MAX);
        assert!(a.holds_group(23176) && !b.holds_group(23176));
        assert!(!a.holds_group(23182) && b.holds_group(23182));
        assert!(!a.holds_group(23100));
    }

    #[test]
    fn pids_wrap_and_times_split_without_marks() {
        assert!(pid_after(5, 99_990));
        assert!(!pid_after(99_990, 5));
        let records = vec![rec(100, 99_990), rec(101, 12)];
        let a = Window::of(&records[0].1, &records);
        assert_eq!(a.next_mark, 12);
        assert!(a.holds_group(99_995) && a.holds_group(3) && !a.holds_group(20));

        let no_marks = vec![rec(100, 0), rec(130, 0)];
        let w = Window::of(&no_marks[0].1, &no_marks);
        assert_eq!((w.until, w.next_mark), (130, 0));
        assert!(w.holds_group(1));
    }
}
