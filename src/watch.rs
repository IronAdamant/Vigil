//! `vigil watch` (SPEC.md section 10): run by the main agent as a background
//! task. Silent while everything is busy; exits with the check-in as its
//! output when one is due, so Claude Code's completion notification wakes the
//! agent with it. Also applies the section 9 rule (kill what an ended session
//! left running for an hour, unless kept) and prunes old records (section 13).

use crate::activity;
use crate::detect::{self, Scope};
use crate::evidence;
use crate::kill;
use crate::model::{fmt_duration, Activity, Group, Session};
use crate::store::{self, Store};
use crate::sys;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Records of ended sessions are removed this long after their last group
/// is gone (section 13).
pub const KEEP_RECORDS_SECS: u64 = 7 * 24 * 3600;

pub struct Options {
    pub session: Option<String>,
    /// One round only, then report (tests and `vigil watch --once`).
    pub once: bool,
}

#[derive(Debug)]
pub struct Outcome {
    pub text: String,
    /// 0 for a check-in or a clean stop; 1 when a rule kill failed or a
    /// second watcher was refused; 2 when processes cannot be read.
    pub code: i32,
}

fn out(text: String, code: i32) -> Outcome {
    Outcome { text, code }
}

/// The lock of one watcher: `watch/<session>.lock` holding `pid start_us`.
/// Removed on drop if it is still ours.
struct Lock {
    path: PathBuf,
    mine: String,
}

impl Drop for Lock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).is_ok_and(|t| t == self.mine) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn holder(path: &PathBuf) -> Option<i32> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace();
    let pid: i32 = it.next()?.parse().ok()?;
    let start: u64 = it.next()?.parse().ok()?;
    detect::same_process(pid, start).then_some(pid)
}

fn lock(st: &Store, name: &str) -> Result<Lock, String> {
    let path = st.file(&format!("watch/{name}.lock"));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("vigil: cannot write {dir:?}: {e}"))?;
    }
    let me = std::process::id() as i32;
    let start = sys::info(me).map(|p| p.start_us).unwrap_or(0);
    let mine = format!("{me} {start}");
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(mine.as_bytes())
                    .map_err(|e| format!("vigil: cannot write the watch lock: {e}"))?;
                return Ok(Lock { path, mine });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Some(pid) = holder(&path) {
                    return Err(format!(
                        "vigil: a watcher for {name} is already running (pid {pid}); it will report. Not starting a second one."
                    ));
                }
                // Left by a watcher that was killed: take it over.
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => return Err(format!("vigil: cannot write the watch lock: {e}")),
        }
    }
    Err("vigil: cannot take the watch lock".into())
}

fn in_scope(g: &Group, scope: &Scope) -> bool {
    scope.session.as_ref().is_none_or(|s| *s == g.session)
}

/// Section 9: groups whose session ended an hour ago, still running and not
/// kept, are killed (announced). Unmarked groups are never in the list.
pub fn rule_kills(st: &Store, now: u64) -> (Vec<String>, bool) {
    let mut texts = Vec::new();
    let mut failed = false;
    for (g, mins) in detect::session_ended_due(st, now) {
        let reason = format!(
            "its session {} ended {} ago and no session claimed it",
            detect::short(&g.session),
            fmt_duration(mins * 60)
        );
        let by = format!("rule: session ended {}", fmt_duration(mins * 60));
        let req = kill::Request {
            id: &g.id,
            by: &by,
            reason: &reason,
            unowned: false,
        };
        match kill::kill(st, &req) {
            Ok(r) => {
                failed |= !r.survivors.is_empty();
                if !r.killed.is_empty() || !r.survivors.is_empty() {
                    texts.push(r.text);
                }
            }
            Err(e) => texts.push(e),
        }
    }
    (texts, failed)
}

/// Remove the records of sessions that ended, once all their groups have
/// been gone for `KEEP_RECORDS_SECS`, and old delivery marks.
pub fn prune(st: &Store, now: u64) {
    let old = |t: u64| t > 0 && now.saturating_sub(t) >= KEEP_RECORDS_SECS;
    let mut live_sessions = std::collections::BTreeSet::new();
    for g in Group::all(st) {
        let a = Activity::load(st, &g.id);
        let gone_at = if g.kind == "monitor" {
            g.finished_at.max(g.expires)
        } else {
            a.gone_at
        };
        let ended =
            g.session.is_empty() || Session::load(st, &g.session).is_some_and(|s| s.ended > 0);
        if ended && old(gone_at) {
            st.remove("groups", &g.id);
            st.remove("activity", &g.id);
            st.remove("decisions", &g.id);
        } else {
            live_sessions.insert(g.session.clone());
        }
    }
    for s in Session::all(st) {
        if old(s.ended) && !live_sessions.contains(&s.id) && store::safe_name(&s.id) {
            st.remove("sessions", &s.id);
            let _ = std::fs::remove_dir_all(st.file(&format!("agents/{}", s.id)));
            let _ = std::fs::remove_file(st.file(&format!("watch/{}.lock", s.id)));
        }
    }
    for dir in ["told", "throttle", "pending"] {
        for name in st.list(dir) {
            let at = st.read(dir, &name).map(|v| store::u(&v, "at")).unwrap_or(0);
            if old(at) || at == 0 {
                st.remove(dir, &name);
            }
        }
    }
}

/// Is anything in scope left to watch? Returns the pids to wait on, and
/// whether a Monitor is still pending.
fn watched(st: &Store, scope: &Scope, snap: &crate::procs::Snapshot, now: u64) -> (Vec<i32>, bool) {
    let mut pids = Vec::new();
    let mut monitors = false;
    for g in Group::all(st).into_iter().filter(|g| in_scope(g, scope)) {
        if g.kind == "monitor" {
            monitors |= g.finished.is_empty() && (g.expires == 0 || now < g.expires);
            continue;
        }
        if Activity::load(st, &g.id).gone_at > 0 {
            continue;
        }
        if g.pgid == 0 {
            monitors = true; // not resolved yet: still in its grace
            continue;
        }
        pids.extend(activity::live_members(&g, snap).iter().map(|p| p.pid));
    }
    (pids, monitors)
}

fn detach_pending(st: &Store, sid: &str, now: u64) -> bool {
    let prefix = format!("{sid}-");
    st.list("pending").iter().any(|n| {
        n.starts_with(&prefix)
            && st.read("pending", n).is_some_and(|p| {
                store::b(&p, "background") && now.saturating_sub(store::u(&p, "at")) < 60
            })
    })
}

/// Findings, after a scan for children that left their group (`setsid`,
/// `start_new_session`) while still writing to its output: a busy one makes
/// its parent busy by proxy (`detect::busy_relative`). The scan runs only
/// when something idle would be reported, not every sample.
pub fn findings_checked(
    st: &Store,
    scope: &Scope,
    snap: &crate::procs::Snapshot,
    now: u64,
) -> Vec<detect::Finding> {
    let found = detect::findings(st, scope, Some(snap), now);
    let idle = found.iter().any(|f| {
        matches!(
            f.kind,
            detect::Kind::PairIdle | detect::Kind::PastExpected | detect::Kind::Leftover
        )
    });
    if !idle {
        return found;
    }
    match crate::scan::scan_in(st, now, scope.session.as_deref()) {
        Ok(r) if !r.registered.is_empty() => detect::findings(st, scope, Some(snap), now),
        _ => found,
    }
}

/// Run the watcher until something needs the main agent.
pub fn watch(st: &Store, opts: &Options) -> Outcome {
    if let Some(s) = &opts.session {
        if !store::safe_name(s) {
            return out(format!("vigil: not a session id: {s:?}"), 2);
        }
    }
    let scope = Scope {
        session: opts.session.clone(),
        include_told: false,
    };
    let name = opts.session.clone().unwrap_or_else(|| "all".into());
    let _lock = match lock(st, &name) {
        Ok(l) => l,
        Err(e) => return out(e, 1),
    };
    prune(st, store::now());
    let period = Duration::from_secs(activity::sample_secs());
    let min_gap = Duration::from_secs(activity::min_window());
    let mut empty_rounds = 0;
    loop {
        let round = Instant::now();
        let now = store::now();
        if let Some(s) = &opts.session {
            crate::hook::settle_pending(st, s, now);
        }
        let snap = match detect::sample_all(st, now) {
            Ok(s) => s,
            Err(e) => return out(format!("vigil: cannot read processes: {e}"), 2),
        };
        let (kills, failed) = rule_kills(st, now);
        let found = findings_checked(st, &scope, &snap, now);
        if !found.is_empty() || !kills.is_empty() {
            for f in &found {
                detect::mark_told(st, &f.key, now);
            }
            let mut text = String::new();
            if !kills.is_empty() {
                text.push_str("vigil: applied the session-ended rule (an hour after a session ended, its leftovers are killed unless kept):\n");
                for k in &kills {
                    text.push_str(&format!("  {k}\n"));
                }
                text.push('\n');
            }
            if !found.is_empty() {
                text.push_str(&evidence::checkin(&found, opts.session.as_deref(), now));
            } else if let Some(s) = &opts.session {
                text.push_str(&format!(
                    "Start `vigil watch --session {s}` again with run_in_background, so you are told about the next one.\n"
                ));
            }
            return out(text, i32::from(failed));
        }
        if let Some(s) = &opts.session {
            if !detect::session_alive(st, s, now) {
                return out(format!("vigil: session {s} has ended; watch stopped."), 0);
            }
        }
        if opts.once {
            return out("vigil: nothing needs a decision.".into(), 0);
        }
        let (pids, mut pending) = watched(st, &scope, &snap, now);
        // A background command that detached may still leave children to
        // find (hook::settle_pending): give it its first minute.
        if let Some(s) = &opts.session {
            pending |= detach_pending(st, s, now);
        }
        if pids.is_empty() && !pending {
            empty_rounds += 1;
            // Two rounds, so a watcher started just before its task is
            // registered does not stop at once.
            if empty_rounds >= 2 {
                let again = match &opts.session {
                    Some(s) => format!(
                        " Start `vigil watch --session {s}` again with your next background work."
                    ),
                    None => String::new(),
                };
                return out(
                    format!(
                        "vigil: nothing left to watch; all watched processes have ended.{again}"
                    ),
                    0,
                );
            }
        } else {
            empty_rounds = 0;
        }
        if pids.is_empty() {
            std::thread::sleep(period);
        } else {
            sys::wait_exits(&pids, period);
            // An exit wakes us early; still keep samples apart.
            let spent = round.elapsed();
            if spent < min_gap {
                std::thread::sleep(min_gap - spent);
            }
        }
    }
}
