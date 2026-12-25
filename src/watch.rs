//! `vigil watch` (SPEC.md section 10): run by the main agent as a background
//! task, or by Claude Code as an `asyncRewake` hook (`vigil hook watch`).
//! Silent while everything is busy and after a clean finish; ends with the
//! check-in when one is due, so Claude Code's completion notification (or
//! the hook's exit code 2) wakes the agent with it. Also applies the section
//! 9 rule (kill what an ended session left running for an hour, unless
//! kept) and prunes old records (section 13).

use crate::activity;
use crate::detect::{self, Scope};
use crate::evidence;
use crate::kill;
use crate::model::{fmt_duration, Activity, Group, Session, Waiter};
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
    /// Optional resolved project root filter (`--project-root`).
    pub project_root: Option<String>,
    /// One round only, then report (tests and `vigil watch --once`).
    pub once: bool,
    /// Started by the hook form (`vigil hook watch`, an `asyncRewake` hook)
    /// with this many seconds to run before its hook's timeout; `None` when
    /// the agent started it with run_in_background.
    pub hook_budget: Option<u64>,
}

/// Exit code of the hook form that wakes the agent with the text.
pub const REWAKE: i32 = 2;

#[derive(Debug)]
pub struct Outcome {
    pub text: String,
    /// Started by hand: 0 for a check-in or a stop, 1 when a rule kill
    /// failed or a second watcher was refused, 2 when processes cannot be
    /// read. In hook form: 0 says nothing (nothing needs the agent), 2
    /// (`REWAKE`) wakes it with the text, 1 is an error it is not woken for.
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
    let start = sys::info(me).map(|p| p.identity()).unwrap_or(0);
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

fn in_scope(st: &Store, g: &Group, scope: &Scope) -> bool {
    if scope.session.as_ref().is_some_and(|s| *s != g.session) {
        return false;
    }
    if let Some(root) = &scope.project_root {
        return detect::group_in_project(st, g, root);
    }
    true
}

/// Section 9: groups whose session ended an hour ago, still running and not
/// kept, are killed (announced). Unmarked groups are never in the list.
pub fn rule_kills(st: &Store, now: u64) -> (Vec<String>, bool) {
    rule_kills_scoped(st, &Scope::default(), now)
}

/// Scoped variant of [`rule_kills`]: enforces `scope.project_root` and
/// `scope.session` so watching one repository never kills processes in another.
pub fn rule_kills_scoped(st: &Store, scope: &Scope, now: u64) -> (Vec<String>, bool) {
    let mut texts = Vec::new();
    let mut failed = false;
    for (g, mins) in detect::session_ended_due_scoped(
        st,
        scope.session.as_deref(),
        scope.project_root.as_deref(),
        now,
    ) {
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
/// been gone for `KEEP_RECORDS_SECS`, dead polling records, and old delivery
/// marks.
pub fn prune(st: &Store, now: u64) {
    let old = |t: u64| t > 0 && now.saturating_sub(t) >= KEEP_RECORDS_SECS;
    // Detect sessions whose host process exited without firing SessionEnd.
    for s in Session::all(st) {
        if s.ended == 0 {
            let _ = detect::session_alive(st, &s.id, now);
        }
    }
    let mut live_sessions = std::collections::BTreeSet::new();
    for g in Group::all(st) {
        let a = Activity::load(st, &g.id);
        let sess_ended = Session::load(st, &g.session).map(|s| s.ended).unwrap_or(0);
        let gone_at = if g.kind == "monitor" {
            // A Monitor ends at the earliest of its finish, past expiry,
            // owning sub-agent stop, or session end (never pushed forward by a
            // future `expires` deadline after its session already ended).
            let mut ends = Vec::new();
            if g.finished_at > 0 {
                ends.push(g.finished_at);
            }
            if g.expires > 0 && g.expires <= now {
                ends.push(g.expires);
            }
            if sess_ended > 0 {
                ends.push(sess_ended);
            }
            if !g.session.is_empty() && !g.agent.is_empty() && g.agent != "main" {
                let agent_end = Waiter::load(st, &g.session, &g.agent).ended_at;
                if agent_end > 0 {
                    ends.push(agent_end);
                }
            }
            ends.into_iter().min().unwrap_or(0)
        } else if a.gone_at > 0 {
            a.gone_at
        } else if old(sess_ended) {
            // Unsampled or un-refreshed group of an old ended session: if no
            // recorded member (or leader) is still alive, date its end from the
            // session end / last sample so scoped reads still prune it cleanly.
            let still_alive = if g.pgid <= 1 {
                false
            } else if !g.members.is_empty() {
                g.members.iter().any(|m| {
                    let start = if m.start_id != 0 {
                        m.start_id
                    } else {
                        m.start_us
                    };
                    detect::same_process(m.pid, start)
                })
            } else {
                sys::info(g.pgid).is_some()
            };
            if still_alive {
                0
            } else {
                a.sampled_at.max(sess_ended)
            }
        } else {
            0
        };
        let ended = g.session.is_empty() || sess_ended > 0;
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
    for name in st.list("polls") {
        let Some(v) = st.read("polls", &name) else {
            st.remove("polls", &name);
            continue;
        };
        let at = store::u(&v, "at");
        let sid = store::s(&v, "session");
        let agent = store::s(&v, "agent");
        let dead_session = !sid.is_empty() && !detect::session_alive(st, &sid, now);
        let dead_agent = !sid.is_empty()
            && !agent.is_empty()
            && agent != "main"
            && Waiter::load(st, &sid, &agent).ended_at > 0;
        if old(at) || at == 0 || dead_session || dead_agent {
            st.remove("polls", &name);
        }
    }
    for dir in ["told", "throttle", "pending", "agy-queue", "calls"] {
        for name in st.list(dir) {
            let at = st.read(dir, &name).map(|v| store::u(&v, "at")).unwrap_or(0);
            if old(at) || at == 0 {
                st.remove(dir, &name);
            }
        }
    }
}

/// Run [`prune`] at most once every 10 minutes on `list`/`stale` calls (or
/// immediately if many records have accumulated), keeping read calls fast
/// while ensuring old sessions are pruned even when `vigil watch` is not used.
pub fn prune_if_due(st: &Store, now: u64) {
    let last = st
        .read("throttle", "prune")
        .map(|v| store::u(&v, "at"))
        .unwrap_or(0);
    if now.saturating_sub(last) < 600
        && st.list("groups").len() <= 200
        && st.list("polls").len() <= 20
    {
        return;
    }
    let _ = st.write(
        "throttle",
        "prune",
        &crate::json::Value::obj(vec![("at", crate::json::Value::uint(now))]),
    );
    prune(st, now);
}

/// Is anything in scope left to watch? Returns the pids to wait on, and
/// whether a Monitor is still pending.
fn watched(st: &Store, scope: &Scope, snap: &crate::procs::Snapshot, now: u64) -> (Vec<i32>, bool) {
    let mut pids = Vec::new();
    let mut monitors = false;
    for g in Group::all(st)
        .into_iter()
        .filter(|g| in_scope(st, g, scope))
    {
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
    let scan_res = if scope.project_root.is_some() {
        crate::scan::scan_with_project(st, now, scope.project_root.as_deref())
    } else {
        crate::scan::scan_in(st, now, scope.session.as_deref())
    };
    match scan_res {
        Ok(r) if !r.registered.is_empty() => detect::findings(st, scope, Some(snap), now),
        _ => found,
    }
}

/// The main agent stopped while sub-agents it started still run: their
/// shells may start after the watcher looked, so it keeps going.
fn subagents_running(st: &Store, sid: &str) -> bool {
    let w = Waiter::load(st, sid, "main");
    w.stopped_at > 0 && !w.subagents.is_empty()
}

/// What of the scope still runs, not kept: the hook form's watcher names
/// these when its time is up.
fn running_unkept(
    st: &Store,
    scope: &Scope,
    snap: &crate::procs::Snapshot,
    now: u64,
) -> Vec<String> {
    let mut ids: Vec<String> = Group::all(st)
        .into_iter()
        .filter(|g| in_scope(st, g, scope) && g.kind == "shell" && g.pgid != 0)
        .filter(|g| Activity::load(st, &g.id).gone_at == 0)
        .filter(|g| !activity::live_members(g, snap).is_empty())
        .filter(|g| crate::model::Decision::load_checked(st, &g.id).is_ok_and(|d| !d.kept(now)))
        .map(|g| format!("{} \"{}\"", g.id, evidence::defang(&g.purpose)))
        .collect();
    ids.sort();
    ids
}

fn kills_text(kills: &[String]) -> String {
    if kills.is_empty() {
        return String::new();
    }
    let mut text = "vigil: applied the session-ended rule (an hour after a session ended, its leftovers are killed unless kept):\n".to_string();
    for k in kills {
        text.push_str(&format!("  {k}\n"));
    }
    text.push('\n');
    text
}

/// Run the watcher until something needs the main agent.
///
/// It ends only when the agent has something to decide (9 Dec: its exit as
/// a background task woke the agent six times in a day when everything
/// had ended cleanly, though each task's own notification had already said
/// so). Started by hand it stays for the session and watches what comes
/// next; in hook form it ends silently, and the next hook call starts one.
pub fn watch(st: &Store, opts: &Options) -> Outcome {
    let by_hook = opts.hook_budget.is_some();
    // In hook form only `REWAKE` wakes the agent; a silent end says nothing.
    let quiet = |code: i32| out(String::new(), code);
    if let Some(s) = &opts.session {
        if !store::safe_name(s) {
            return out(
                format!("vigil: not a session id: {s:?}"),
                if by_hook { 1 } else { 2 },
            );
        }
    }
    let form = if by_hook {
        evidence::Watcher::ByHook
    } else {
        evidence::Watcher::ByHand
    };
    let scope = Scope {
        session: opts.session.clone(),
        project_root: opts.project_root.clone(),
        include_told: false,
    };
    let name = match (&opts.session, &opts.project_root) {
        (Some(s), _) => s.clone(),
        (None, Some(root)) => format!("proj-{}", crate::model::argv_hash(&[root.clone()])),
        (None, None) => "all".into(),
    };
    let _lock = match lock(st, &name) {
        Ok(l) => l,
        // One watcher per session: in hook form, every later hook call
        // finds the first one running and leaves quietly.
        Err(_) if by_hook => return quiet(0),
        Err(e) => return out(e, 1),
    };
    prune(st, store::now());
    let period = Duration::from_secs(activity::sample_secs());
    let min_gap = Duration::from_secs(activity::min_window());
    let began = Instant::now();
    let mut empty_rounds = 0;
    // Rule kills done and not yet told: they need no decision, so they go
    // with the next check-in instead of waking the agent.
    let mut killed: Vec<String> = Vec::new();
    loop {
        let round = Instant::now();
        let now = store::now();
        if let Some(s) = &opts.session {
            crate::hook::settle_pending(st, s, now);
        }
        let snap = match detect::sample_for_scope(
            st,
            opts.session.as_deref(),
            opts.project_root.as_deref(),
            now,
        ) {
            Ok(s) => s,
            Err(e) => {
                return out(
                    format!("vigil: cannot read processes: {e}"),
                    if by_hook { 1 } else { 2 },
                )
            }
        };
        let (kills, failed) = rule_kills_scoped(st, &scope, now);
        killed.extend(kills);
        let found: Vec<detect::Finding> = findings_checked(st, &scope, &snap, now)
            .into_iter()
            .filter(|f| detect::claim_told(st, &f.key, now))
            .collect();
        if !found.is_empty() || failed {
            let mut text = kills_text(&killed);
            if !found.is_empty() {
                text.push_str(&evidence::checkin(
                    &found,
                    opts.session.as_deref(),
                    now,
                    form,
                ));
            } else {
                text.push_str(
                    "A kill left processes behind (above): decide what to do with them.\n",
                );
            }
            let code = if by_hook { REWAKE } else { i32::from(failed) };
            return out(text, code);
        }
        if let Some(s) = &opts.session {
            if !detect::session_alive(st, s, now) {
                return if by_hook {
                    quiet(0)
                } else {
                    out(format!("vigil: session {s} has ended; watch stopped."), 0)
                };
            }
        }
        if opts.once {
            let mut text = kills_text(&killed);
            text.push_str("vigil: nothing needs a decision.");
            return out(text, 0);
        }
        if let Some(budget) = opts.hook_budget {
            if began.elapsed() >= Duration::from_secs(budget) {
                // Its hook is about to time out. What still runs and is not
                // kept would go unwatched while the agent is quiet: say so.
                let left = running_unkept(st, &scope, &snap, now);
                if left.is_empty() {
                    return quiet(0);
                }
                return out(
                    format!(
                        "{}vigil: the watcher has run for {}, as long as its hook may; these still run and nothing watches them while you are quiet: {}.\nNothing is wrong with them yet. Decide whether each should go on (`vigil keep <id>`, or `vigil expect <id> <duration>`) or end (`vigil kill <id>`); the watcher starts again at your next shell call or stop.\n",
                        kills_text(&killed),
                        fmt_duration(budget),
                        left.join(", ")
                    ),
                    REWAKE,
                );
            }
        }
        let (pids, mut pending) = watched(st, &scope, &snap, now);
        // A background command that detached may still leave children to
        // find (hook::settle_pending): give it its first minute.
        if let Some(s) = &opts.session {
            pending |= detach_pending(st, s, now) || subagents_running(st, s);
        }
        if pids.is_empty() && !pending {
            empty_rounds += 1;
            // Two rounds, so a watcher started just before its task is
            // registered does not stop at once.
            if empty_rounds >= 2 && by_hook {
                // Everything ended cleanly: nothing to say, nobody woken.
                return quiet(0);
            }
            // Started by hand it stays: its exit would wake the agent for
            // nothing, and it watches the session's next background work.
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
