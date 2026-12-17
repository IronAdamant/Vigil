//! Kill a group on the main agent's request (SPEC.md section 7): check
//! identity, announce in its output, TERM then KILL the process group, and
//! prove it is gone. Never silent, never a guess.

use crate::activity;
use crate::evidence;
use crate::model::{Activity, Decision, Group};
use crate::procs::{self, Snapshot};
use crate::store::{self, Store};
use crate::sys;
use std::io::Write;
use std::time::Duration;

pub struct Request<'a> {
    pub id: &'a str,
    /// Who asked: `main`, an agent id, `user`, or `rule: ...`.
    pub by: &'a str,
    pub reason: &'a str,
    /// Allow killing a group no session owns.
    pub unowned: bool,
}

#[derive(Debug)]
pub struct Report {
    pub id: String,
    pub killed: Vec<i32>,
    pub survivors: Vec<i32>,
    pub text: String,
}

/// `2026-12-06 13:08:00Z` for a Unix time.
pub fn utc(t: u64) -> String {
    let days = (t / 86400) as i64;
    let rem = t % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `on main's request`, or `by Vigil's rule (session ended 64 min ago)`.
fn who(by: &str) -> String {
    match by.strip_prefix("rule: ") {
        Some(r) => format!("by Vigil's rule ({r})"),
        None => format!("on {by}'s request"),
    }
}

fn refuse(id: &str, why: String) -> Result<Report, String> {
    Err(format!("vigil: not killed {id}: {why}"))
}

pub fn kill(st: &Store, req: &Request) -> Result<Report, String> {
    let Some(g) = Group::load(st, req.id) else {
        return Err(format!("vigil: no watched group {}", req.id));
    };
    if !g.owned() && !req.unowned {
        return refuse(
            req.id,
            "it is not attributed to any session; pass --unowned (MCP: unowned=true) if you are sure".into(),
        );
    }
    let now = store::now();
    let dec = Decision::load(st, &g.id);
    if dec.kept(now) && req.by.starts_with("rule") {
        return refuse(req.id, "it is kept".into());
    }
    let snap = Snapshot::take().map_err(|e| format!("vigil: cannot read processes: {e}"))?;
    let members: Vec<sys::ProcInfo> = activity::live_members(&g, &snap)
        .into_iter()
        .cloned()
        .collect();
    let mut a = Activity::load(st, &g.id);
    if members.is_empty() && g.pgid > 1 && !snap.group(g.pgid).is_empty() {
        return refuse(
            req.id,
            format!(
                "identity changed: process group {} now holds processes Vigil did not record (pid reuse)",
                g.pgid
            ),
        );
    }
    if members.is_empty() {
        a.gone_at = now;
        let _ = a.save(st);
        return Ok(Report {
            id: g.id.clone(),
            killed: Vec::new(),
            survivors: Vec::new(),
            text: format!("vigil: {} was already gone; nothing signalled", g.id),
        });
    }

    // Identity (section 3).
    let me = std::process::id() as i32;
    let my_pgid = sys::info(me).map(|p| p.pgid).unwrap_or(0);
    if g.pgid == my_pgid {
        return refuse(req.id, "it is Vigil's own process group".into());
    }
    for p in &members {
        if p.uid != snap.uid {
            return refuse(req.id, format!("pid {} belongs to another user", p.pid));
        }
        if p.pid == me || procs::is_claude(p) {
            return refuse(
                req.id,
                format!("pid {} is a Claude Code or Vigil process", p.pid),
            );
        }
    }
    if let Some(leader) = members.iter().find(|p| p.pid == g.pgid) {
        let rec = g.members.iter().find(|m| m.pid == leader.pid);
        if let Some(rec) = rec {
            if !rec.matches(leader) {
                return refuse(
                    req.id,
                    format!(
                        "identity changed: pid {} has a different start time",
                        leader.pid
                    ),
                );
            }
        }
        // pid plus start time is the identity; exec keeps both and changes
        // the argv (`sh -c 'exec node server.js'`), so the argv hash is only
        // checked when the leader's start time was not recorded.
        if rec.is_none() && !g.argv_hash.is_empty() {
            if let Some(av) = sys::argv(leader.pid) {
                if crate::model::argv_hash(&av) != g.argv_hash {
                    return refuse(
                        req.id,
                        format!(
                            "identity changed: pid {} runs a different command",
                            leader.pid
                        ),
                    );
                }
            }
        }
    }

    // Announce in its own output, before the signal (section 7 step 2).
    let last = activity::last_output(&g, &a, 5);
    let hint = evidence::hint(&g, &a, &last).unwrap_or_default();
    let who = who(req.by);
    let unowned = if g.owned() {
        ""
    } else {
        " (not attributed to any session)"
    };
    let line = format!(
        "\n[vigil] killed at {}{} {}: {}.{}\n",
        utc(now),
        unowned,
        who,
        req.reason,
        if hint.is_empty() {
            String::new()
        } else {
            format!(" Narrower: {hint}.")
        }
    );
    let mut targets: Vec<String> = Vec::new();
    if !g.output.is_empty() {
        targets.push(g.output.clone());
    }
    // Only its stdout or stderr: `a.outputs` also lists files it writes
    // itself (a database, a cache), which must never get the line.
    for p in &members {
        if let Some(fds) = sys::fds(p.pid) {
            for (path, _, _) in procs::outputs(&fds) {
                if !targets.contains(&path) {
                    targets.push(path);
                }
            }
        }
    }
    if let Some(t) = targets.iter().find(|t| std::path::Path::new(t).exists()) {
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(t) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    // TERM, 2 s, KILL, prove.
    let pids: Vec<i32> = members.iter().map(|p| p.pid).collect();
    let still = |pids: &[i32]| -> Vec<i32> {
        members
            .iter()
            .filter(|p| pids.contains(&p.pid))
            .filter(|p| sys::info(p.pid).is_some_and(|q| q.identity() == p.identity() && !q.zombie))
            .map(|p| p.pid)
            .collect()
    };
    let signal_tree = |sig: i32| {
        let _ = sys::signal_group(g.pgid, sig);
        let mut sub_pgids = Vec::new();
        for p in &members {
            if p.pgid != g.pgid && p.pgid > 1 {
                if p.pid == p.pgid && !sub_pgids.contains(&p.pgid) {
                    sub_pgids.push(p.pgid);
                } else {
                    let _ = sys::signal(p.pid, sig);
                }
            }
        }
        for pgid in sub_pgids {
            let _ = sys::signal_group(pgid, sig);
        }
    };
    signal_tree(sys::SIGTERM);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut left = still(&pids);
    while !left.is_empty() && std::time::Instant::now() < deadline {
        sys::wait_exits(&left, Duration::from_millis(250));
        left = still(&left);
    }
    if !left.is_empty() {
        signal_tree(sys::SIGKILL);
        for p in &left {
            let _ = sys::signal(*p, sys::SIGKILL);
        }
        sys::wait_exits(&left, Duration::from_secs(1));
        left = still(&left);
    }
    let killed: Vec<i32> = pids.iter().copied().filter(|p| !left.contains(p)).collect();
    if left.is_empty() {
        a.gone_at = store::now();
        let _ = a.save(st);
    }
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load(st, &g.id);
        d.log
            .push(format!("{} kill by {}: {}", now, req.by, req.reason));
        let _ = d.save(st);
    });
    let text = if left.is_empty() {
        format!(
            "vigil: killed {} \"{}\" (process group {}, pids {:?}) {}: {}. Announced in its output.{}",
            g.id,
            g.purpose,
            g.pgid,
            killed,
            who,
            req.reason,
            if hint.is_empty() { String::new() } else { format!(" Narrower: {hint}.") }
        )
    } else {
        format!(
            "vigil: KILL FAILED for {}: pids {:?} are still running after TERM and KILL",
            g.id, left
        )
    };
    Ok(Report {
        id: g.id,
        killed,
        survivors: left,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc(1_796_521_505), "2026-12-06 01:45:05Z");
    }
}
