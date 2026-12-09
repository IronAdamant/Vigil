//! Which check-ins are due (SPEC.md section 5), from the stored records and
//! the last samples. Nothing here signals a process.

use crate::activity;
use crate::json::Value;
use crate::model::{fmt_duration, Activity, Decision, Group, Session, Waiter};
use crate::procs::Snapshot;
use crate::shell;
use crate::store::{self, Store};
use crate::sys;
use std::path::Path;

/// Idle samples (30 s apart) before a waited-on group with no expectation is
/// brought to the main agent: one minute.
pub const PAIR_IDLE_SAMPLES: u64 = 2;

/// Idle long enough to bring to the main agent: `PAIR_IDLE_SAMPLES` idle
/// samples and as long in time. Samples also come early, when a member of any
/// watched group exits (at most every `min_window`), so counting samples
/// alone made "a minute" about 15 s when many short tasks finished together
/// (adversarial run 2, 6 Dec).
///
/// One idle sample is enough when it measured the whole time: the counters
/// are compared with the last sample's, so a sample taken that long after
/// the last activity saw nothing happen in between. Without it a session
/// with no watcher, where samples come only with hook calls, stopped beside
/// a task idle for 76 s and was not held back (8 Dec).
pub fn idle_enough(a: &Activity, now: u64) -> bool {
    let need = PAIR_IDLE_SAMPLES * activity::sample_secs();
    a.idle_for(now) >= need
        && (a.idle_samples >= PAIR_IDLE_SAMPLES
            || (a.idle_samples >= 1 && a.sampled_at.saturating_sub(a.last_active) >= need))
}
/// Owned groups nobody waits on are brought up again after this long idle
/// (maintainer's decision, 6 Dec).
pub const LEFTOVER_REVIEW_SECS: u64 = 45 * 60;
/// Idle samples before an owned group nobody waits on is first brought to
/// the main agent: five minutes at the 30 s period (maintainer's decision,
/// 8 Dec: 45 minutes left stale shells for a person to find and close).
pub const LEFTOVER_FIRST_SAMPLES: u64 = 10;
/// A wait that looks hopeless is held back this many samples while another
/// group of its session is busy and may be its producer, then reported with
/// that said (8 Dec: one long busy task hid a dead wait for good).
pub const CANNOT_HOLD_SAMPLES: u64 = 10;
/// Groups of an ended session are killed this long after it ended (section 9).
pub const SESSION_ENDED_KILL_SECS: u64 = 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The waiter waits for something no process can produce.
    CannotArrive,
    /// An agent waits on a group that has gone idle.
    PairIdle,
    /// Past the agent's own expectation and idle.
    PastExpected,
    /// Owned, nobody waiting, idle for the review period.
    Leftover,
    /// Still running from a session that has ended.
    PreviousSession,
    /// Idle, not yet due a check-in (shown by `vigil stale` and `show`).
    Idle,
    /// Busy (shown by `vigil show` only).
    Busy,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::CannotArrive => "cannot-arrive",
            Kind::PairIdle => "waited-on-and-idle",
            Kind::PastExpected => "past-expected-and-idle",
            Kind::Leftover => "leftover-review",
            Kind::PreviousSession => "previous-session",
            Kind::Idle => "idle",
            Kind::Busy => "busy",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub kind: Kind,
    pub group: Group,
    pub activity: Activity,
    pub decision: Decision,
    /// Agents waiting on it, as `main` or `<type> <id>`.
    pub waiters: Vec<String>,
    pub reason: String,
    /// What makes this finding new: told once per key.
    pub key: String,
}

/// Which groups a caller looks at.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Only this session's groups, plus ended sessions' leftovers in the same
    /// project.
    pub session: Option<String>,
    /// Also return findings already told (`vigil stale`): a read, not a
    /// delivery.
    pub include_told: bool,
}

/// Is the session still running? Records `ended` the first time it is seen
/// gone.
pub fn session_alive(st: &Store, id: &str, now: u64) -> bool {
    let Some(mut s) = Session::load(st, id) else {
        return true;
    };
    if s.ended > 0 {
        return false;
    }
    if s.claude_pid > 0 {
        let same = sys::info(s.claude_pid)
            .is_some_and(|p| s.claude_start_us == 0 || p.start_us == s.claude_start_us);
        if !same {
            s.ended = now;
            let _ = s.save(st);
            return false;
        }
    }
    true
}

/// For a group with no session record (found by a scan): treat the session
/// as ended once the group is orphaned and its output file was deleted
/// (Claude Code removes a session's task files when it ends).
fn note_unknown_session_end(st: &Store, g: &Group, a: &Activity, now: u64) {
    if g.session.is_empty() || !store::safe_name(&g.session) {
        return;
    }
    if Session::load(st, &g.session).is_none() && a.orphaned && a.output_unlinked {
        let s = Session {
            id: g.session.clone(),
            project: g.project.clone(),
            ended: now,
            ..Session::default()
        };
        let _ = s.save(st);
    }
}

pub fn waiters_of(st: &Store, g: &Group) -> Vec<String> {
    if g.session.is_empty() {
        return Vec::new();
    }
    let ws = Waiter::of_session(st, &g.session);
    let name = |w: &Waiter| {
        if w.agent == "main" {
            "main".to_string()
        } else {
            format!("{} {}", w.agent_type, w.agent)
        }
    };
    let mut out: Vec<String> = ws
        .iter()
        .filter(|w| w.stopped_at > 0 && w.waiting_on.iter().any(|t| *t == g.id))
        .map(name)
        .collect();
    // The main agent waiting on the sub-agent that owns this group waits on
    // it too (investigation i2: main -> sub-agent -> dead watcher).
    if g.agent != "main" && !g.agent.is_empty() {
        for w in &ws {
            if w.stopped_at > 0 && w.waiting_on.iter().any(|t| *t == g.agent) {
                let n = format!("{} (through {} {})", name(w), g.agent_type, g.agent);
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    out
}

pub fn told(st: &Store, key: &str) -> bool {
    st.read("told", &crate::model::argv_hash(&[key.to_string()]))
        .is_some()
}

/// Remember that a finding was delivered, so it is not repeated.
pub fn mark_told(st: &Store, key: &str, now: u64) {
    let _ = st.write(
        "told",
        &crate::model::argv_hash(&[key.to_string()]),
        &Value::obj(vec![("key", Value::str(key)), ("at", Value::uint(now))]),
    );
}

/// Mark a finding as delivered unless another deliverer did first: true when
/// this caller is the one to tell it. With the hook form, the watcher and
/// the Stop hook start at the same moment and must not both tell it.
pub fn claim_told(st: &Store, key: &str, now: u64) -> bool {
    st.create(
        "told",
        &crate::model::argv_hash(&[key.to_string()]),
        &Value::obj(vec![("key", Value::str(key)), ("at", Value::uint(now))]),
    )
    .unwrap_or(true)
}

/// Another live group writes to the same output and is busy.
pub fn busy_relative(st: &Store, g: &Group, a: &Activity) -> bool {
    let mine: Vec<&str> = std::iter::once(g.output.as_str())
        .filter(|p| !p.is_empty())
        .chain(
            a.outputs
                .iter()
                .filter_map(|e| e.rsplit_once('=').map(|(p, _)| p)),
        )
        .collect();
    if mine.is_empty() {
        return false;
    }
    Group::all(st).iter().any(|o| {
        if o.id == g.id || o.kind == "monitor" {
            return false;
        }
        let oa = Activity::load(st, &o.id);
        oa.gone_at == 0
            && oa.sampled_at > 0
            && oa.idle_samples == 0
            && (mine.contains(&o.output.as_str())
                || oa
                    .outputs
                    .iter()
                    .filter_map(|e| e.rsplit_once('=').map(|(p, _)| p))
                    .any(|p| mine.contains(&p)))
    })
}

/// Another live group of the same session is busy: it may be the producer,
/// even if it writes the awaited file only now and then (`echo ... >> log`).
pub fn others_busy(st: &Store, g: &Group) -> bool {
    if g.session.is_empty() {
        return false;
    }
    Group::all(st).iter().any(|o| {
        if o.id == g.id || o.session != g.session || o.kind == "monitor" {
            return false;
        }
        let a = Activity::load(st, &o.id);
        a.gone_at == 0 && a.sampled_at > 0 && a.idle_samples == 0
    })
}

/// Why this group's file wait cannot complete, if it cannot: the pattern is
/// absent, nobody holds the file open for writing, the file has been still
/// for two sample periods, and no other group of its session is busy
/// (adversarial run, 6 Dec: an append-only producer was taken for dead).
pub fn cannot_arrive_for(st: &Store, g: &Group, snap: &Snapshot, now: u64) -> Option<String> {
    let busy = others_busy(st, g);
    if busy
        && Activity::load(st, &g.id).idle_for(now) < CANNOT_HOLD_SAMPLES * activity::sample_secs()
    {
        return None;
    }
    // Variables in the wait's file names are read from a member of the
    // group: the shell that waits inherited them.
    let env = |name: &str| {
        g.members
            .iter()
            .find_map(|m| crate::sys::env_var(m.pid, name))
            .filter(|v| !v.is_empty())
    };
    let judged = cannot_arrive(
        &g.command,
        &g.project,
        snap,
        g.registered,
        now,
        Some(&env),
        None,
    );
    let why = match judged {
        Some(why) => why,
        None if g.members.iter().any(|m| env_shown(m.pid)) => return None,
        // macOS hides the environment of its own binaries, and every shell
        // Claude Code runs (`/bin/zsh`, `/bin/bash`, `/bin/sh`) is one
        // (8 Dec). The nearest ancestor that shows its environment (Claude
        // Code, for a Bash call) is where the shell's came from.
        None => {
            let (pid, comm) = env_ancestor(g, snap)?;
            let env = |name: &str| crate::sys::env_var(pid, name).filter(|v| !v.is_empty());
            let from = format!("{comm} (pid {pid})");
            cannot_arrive(
                &g.command,
                &g.project,
                snap,
                g.registered,
                now,
                Some(&env),
                Some(&from),
            )?
        }
    };
    Some(if busy {
        format!("{why}; another task of this session is busy and may still be its producer: check that one first")
    } else {
        why
    })
}

/// Whether the OS shows this process's environment: one with no `PATH` is
/// taken as hidden.
fn env_shown(pid: i32) -> bool {
    crate::sys::env_var(pid, "PATH").is_some()
}

/// The nearest ancestor of the group's processes, of the same user, whose
/// environment the OS shows: its pid and name.
fn env_ancestor(g: &Group, snap: &Snapshot) -> Option<(i32, String)> {
    let mut p = g.members.iter().find_map(|m| snap.procs.get(&m.pid))?;
    // At most a few steps up: a chain of parents is short.
    for _ in 0..8 {
        let up = snap.procs.get(&p.ppid)?;
        if up.pid <= 1 || up.uid != snap.uid || up.zombie {
            return None;
        }
        if env_shown(up.pid) {
            return Some((up.pid, up.comm.clone()));
        }
        p = up;
    }
    None
}

/// Why a file wait cannot complete, if it cannot. `since` is when the
/// waiter started (a file that does not exist yet is judged from then).
/// `borrowed` names the process `env` reads when it is not the waiting
/// shell: its values are a likely guess, not the shell's own, so then a
/// file that does not exist is not judged (a wrong guess names one), and
/// the answer says where the values came from.
pub fn cannot_arrive(
    cmd: &str,
    cwd: &str,
    snap: &Snapshot,
    since: u64,
    now: u64,
    env: Option<shell::Env>,
    borrowed: Option<&str>,
) -> Option<String> {
    let still = 2 * activity::sample_secs();
    let fw = match env {
        Some(env) => shell::file_wait_env(cmd, cwd, env)?,
        None => shell::file_wait_at(cmd, cwd)?,
    };
    if !fw.pattern.is_empty() && !shell::literal(&fw.pattern) {
        return None;
    }
    let mut reasons = Vec::new();
    let mut shown = Vec::new();
    // Relative paths are the folder's the command `cd`s into (adversarial
    // run 4, 6 Dec: `cd sample && until grep -rq X .` judged the call's
    // own folder).
    let base = shell::folder_after_cds(cmd, cwd);
    for f in &fw.files {
        let p = if crate::paths::is_abs(f) {
            Path::new(&crate::paths::native(f)).to_path_buf()
        } else if crate::paths::is_abs(&base) {
            Path::new(&crate::paths::join(&base, f)).to_path_buf()
        } else {
            return None; // where it runs is not known
        };
        let full_s = crate::paths::real(&p.to_string_lossy());
        let full = Path::new(&full_s).to_path_buf();
        if fw.pattern.is_empty() {
            // A file-exists wait: only "cannot" if nothing could create it,
            // which a scan cannot prove. Not judged.
            return None;
        }
        let (has, changed, writers) = if full.is_dir() {
            // `grep -r X dir`: the files inside it are what change.
            let Some(d) = dir_state(&full, &fw.pattern) else {
                return None; // too large to judge
            };
            let w = crate::procs::holders_under(snap, &full_s);
            (d.has, d.changed.unwrap_or(since), w)
        } else {
            let has = std::fs::read(&full)
                .ok()
                .map(|t| String::from_utf8_lossy(&t).contains(&fw.pattern));
            let changed = std::fs::metadata(&full)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(since);
            (has, changed, crate::procs::holders(snap, &full_s))
        };
        if has == Some(true) {
            return None; // already there: the waiter will see it
        }
        if borrowed.is_some() && !full.exists() {
            return None; // perhaps not the shell's value of a variable
        }
        if now.saturating_sub(changed) < still {
            return None; // written to (or waited on) too recently to judge
        }
        if writers.iter().any(|(_, w)| *w) {
            return None;
        }
        let f = &full_s;
        reasons.push(if full.is_dir() {
            format!("nothing in {f} has changed for {still}s and no process has a file in it open for writing")
        } else {
            format!("no process has {f} open for writing")
        });
        shown.push(full_s.clone());
    }
    if reasons.is_empty() {
        return None;
    }
    let mut why = format!(
        "waiting for \"{}\" in {}; it is not there and {}",
        fw.pattern,
        shown.join(", "),
        reasons.join("; ")
    );
    if let Some(from) = borrowed {
        why.push_str(&format!(
            "; the file name's variables were read from {from}, as the waiting shell's environment is hidden"
        ));
    }
    Some(why)
}

/// What a folder a `grep -r` wait reads holds: whether the pattern is in
/// it (`None` when its files are too large to read) and when anything in
/// it last changed. `None` when it has more entries than are worth walking.
struct DirState {
    has: Option<bool>,
    changed: Option<u64>,
}

const DIR_ENTRIES: usize = 20_000;
const DIR_READ_BYTES: u64 = 8 << 20;

fn dir_state(dir: &Path, pattern: &str) -> Option<DirState> {
    let secs = |m: &std::fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
    };
    let mut changed = std::fs::symlink_metadata(dir).ok().and_then(|m| secs(&m));
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut todo = vec![dir.to_path_buf()];
    let mut seen = 0usize;
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            seen += 1;
            if seen > DIR_ENTRIES {
                return None;
            }
            let Ok(m) = e.metadata() else { continue };
            changed = changed.max(secs(&m));
            if m.is_dir() {
                todo.push(e.path());
            } else if m.is_file() {
                bytes += m.len();
                files.push(e.path());
            }
        }
    }
    let has = (bytes <= DIR_READ_BYTES).then(|| {
        files.iter().any(|f| {
            std::fs::read(f)
                .map(|t| String::from_utf8_lossy(&t).contains(pattern))
                .unwrap_or(false)
        })
    });
    Some(DirState { has, changed })
}

/// Due check-ins for the scope. Groups are sampled first by the caller.
pub fn findings(st: &Store, scope: &Scope, snap: Option<&Snapshot>, now: u64) -> Vec<Finding> {
    let mut out = Vec::new();
    let current_project = scope
        .session
        .as_ref()
        .and_then(|s| Session::load(st, s))
        .map(|s| s.project);
    for g in Group::all(st) {
        let a = Activity::load(st, &g.id);
        if g.kind == "monitor" {
            // A Monitor is a waiter: judged on what it waits for, until its
            // deadline or its notification.
            let done = !g.finished.is_empty() || (g.expires > 0 && now >= g.expires);
            let ours = scope.session.as_ref().is_none_or(|s| *s == g.session);
            if done || !ours {
                continue;
            }
            if let Some(snap) = snap {
                if let Some(why) = cannot_arrive_for(st, &g, snap, now) {
                    let key = format!("cannot@{}", g.id);
                    if scope.include_told || !told(st, &key) {
                        let owner = if g.agent == "main" {
                            "main".to_string()
                        } else {
                            format!("{} {}", g.agent_type, g.agent)
                        };
                        out.push(Finding {
                            kind: Kind::CannotArrive,
                            activity: Activity::load(st, &g.id),
                            decision: Decision::load(st, &g.id),
                            waiters: vec![format!("{owner} (through this Monitor)")],
                            reason: why,
                            key,
                            group: g.clone(),
                        });
                    }
                }
            }
            continue;
        }
        if a.gone_at > 0 || a.sampled_at == 0 {
            continue;
        }
        note_unknown_session_end(st, &g, &a, now);
        let ours = scope.session.as_ref().is_none_or(|s| *s == g.session);
        let alive = session_alive(st, &g.session, now);
        let same_project = current_project
            .as_ref()
            .is_some_and(|p| !p.is_empty() && *p == g.project);
        if !ours && (!same_project || alive) {
            continue;
        }
        let d = Decision::load(st, &g.id);
        if d.kept(now) || d.snoozed(now) {
            continue;
        }
        // Busy by proxy: a group sharing its output (a child that left with
        // `setsid`, found by a scan) is busy, so the work goes on. Bytes on
        // an open connection are measured only here, when it would be
        // reported (adversarial run, 6 Dec: a slow download read idle).
        let mut a = a;
        if ours
            && a.idle_samples > 0
            && (busy_relative(st, &g, &a)
                || (snap.is_some() && activity::network_active(st, &mut a, now)))
        {
            continue;
        }
        let waiters = waiters_of(st, &g);
        let mk = |kind: Kind, reason: String, key: String| Finding {
            kind,
            group: g.clone(),
            activity: a.clone(),
            decision: d.clone(),
            waiters: waiters.clone(),
            reason,
            key,
        };

        // A previous session's group, seen from a new session: listed once.
        if !ours {
            let key = format!(
                "previous@{}@{}",
                scope.session.clone().unwrap_or_default(),
                g.id
            );
            if scope.include_told || !told(st, &key) {
                out.push(mk(
                    Kind::PreviousSession,
                    format!(
                        "its session {} has ended; it is still running",
                        short(&g.session)
                    ),
                    key,
                ));
            }
            continue;
        }

        // The waiting group's own command cannot complete.
        if let Some(snap) = snap.filter(|_| shell::is_wait_at(&g.command, &g.project)) {
            if let Some(why) = cannot_arrive_for(st, &g, snap, now) {
                let key = format!("cannot@{}", g.id);
                if scope.include_told || !told(st, &key) {
                    out.push(mk(Kind::CannotArrive, why, key));
                }
                continue;
            }
        }
        if a.idle_samples == 0 {
            continue; // busy: quiet
        }
        // Told that it cannot complete: saying it is idle adds nothing. A
        // hook judges without a process snapshot, so it does not see the
        // wait as one that cannot complete and gave the weaker finding a
        // moment after the watcher gave the stronger (8 Dec).
        if !scope.include_told && told(st, &format!("cannot@{}", g.id)) {
            continue;
        }

        let running = now.saturating_sub(g.registered);
        let server = !a.listening.is_empty();
        if !waiters.is_empty() {
            let due = if d.expect_secs > 0 {
                running >= d.expect_secs && idle_enough(&a, now)
            } else {
                idle_enough(&a, now)
            };
            if due {
                let key = format!("idle@{}@{}@{}", g.id, a.last_active, d.expect_secs);
                if scope.include_told || !told(st, &key) {
                    let why = if d.expect_secs > 0 {
                        format!(
                            "running {}, past the {} you expected, and idle {}",
                            fmt_duration(running),
                            fmt_duration(d.expect_secs),
                            fmt_duration(a.idle_for(now))
                        )
                    } else {
                        format!("waited on, and idle {}", fmt_duration(a.idle_for(now)))
                    };
                    out.push(mk(Kind::PairIdle, why, key));
                }
            }
            continue;
        }
        if d.expect_secs > 0 && running >= d.expect_secs && idle_enough(&a, now) {
            let key = format!("idle@{}@{}@{}", g.id, a.last_active, d.expect_secs);
            if scope.include_told || !told(st, &key) {
                out.push(mk(
                    Kind::PastExpected,
                    format!(
                        "running {}, past the {} you expected, and idle {}",
                        fmt_duration(running),
                        fmt_duration(d.expect_secs),
                        fmt_duration(a.idle_for(now))
                    ),
                    key,
                ));
            }
            continue;
        }
        if server && alive {
            continue; // a server is quiet on purpose while its session lives
        }
        if d.expect_secs > 0 && running < d.expect_secs {
            continue; // inside the time its owner gave it
        }
        let idle = a.idle_for(now);
        if g.owned()
            && idle_enough(&a, now)
            && idle >= LEFTOVER_FIRST_SAMPLES * activity::sample_secs()
        {
            // Told once when first due, then again every review period.
            let round = idle / LEFTOVER_REVIEW_SECS;
            let key = format!("leftover@{}@{}@{}", g.id, a.last_active, round);
            if scope.include_told || !told(st, &key) {
                out.push(mk(
                    Kind::Leftover,
                    format!(
                        "nobody is waiting on it and it has been idle {}",
                        fmt_duration(idle)
                    ),
                    key,
                ));
            }
        }
    }
    out.sort_by_key(|f| (f.kind as u8, f.group.registered));
    out
}

/// Groups of sessions that ended at least an hour ago, still running, not
/// kept (SPEC.md section 9). Returns (group, minutes since the session ended).
pub fn session_ended_due(st: &Store, now: u64) -> Vec<(Group, u64)> {
    let mut out = Vec::new();
    for g in Group::all(st) {
        if !g.owned() {
            continue;
        }
        let a = Activity::load(st, &g.id);
        if a.gone_at > 0 || a.sampled_at == 0 {
            continue;
        }
        if session_alive(st, &g.session, now) {
            continue;
        }
        let Some(s) = Session::load(st, &g.session) else {
            continue;
        };
        if s.ended == 0 || now.saturating_sub(s.ended) < SESSION_ENDED_KILL_SECS {
            continue;
        }
        if Decision::load(st, &g.id).kept(now) {
            continue;
        }
        out.push((g, now.saturating_sub(s.ended) / 60));
    }
    out
}

pub fn short(id: &str) -> &str {
    let end = id.char_indices().nth(8).map(|(i, _)| i).unwrap_or(id.len());
    &id[..end]
}

/// Sample every group still running. Returns the snapshot used.
pub fn sample_all(st: &Store, now: u64) -> std::io::Result<Snapshot> {
    let snap = Snapshot::take()?;
    for mut g in Group::all(st) {
        if g.kind == "monitor" {
            continue;
        }
        if g.pgid == 0 {
            if activity::resolve(&mut g, &snap) {
                let _ = g.save(st);
            } else {
                unresolved(st, &g, now);
                continue;
            }
        } else if Activity::load(st, &g.id).gone_at == 0 && activity::resolve_again(&mut g, &snap) {
            let _ = g.save(st);
        }
        activity::sample(st, &g, &snap, now);
    }
    Ok(snap)
}

/// Grace for a task whose process group is not found yet, seconds.
pub const RESOLVE_GRACE_SECS: u64 = 60;

/// A task shell holds its output file open for its whole life. If no
/// process holds it after the grace (or the task already finished), the
/// task is gone; stop looking for it.
fn unresolved(st: &Store, g: &Group, now: u64) {
    let mut a = Activity::load(st, &g.id);
    if a.gone_at > 0 {
        return;
    }
    if !g.finished.is_empty() || now.saturating_sub(g.registered) >= RESOLVE_GRACE_SECS {
        a.gone_at = now;
        let _ = a.save(st);
    }
}

/// Whether `pid` with `start_us` is still the same process.
pub fn same_process(pid: i32, start_us: u64) -> bool {
    sys::info(pid).is_some_and(|p| p.start_us == start_us)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_means_a_minute() {
        // Two idle samples taken close together (members of other groups
        // exiting) are not yet a minute.
        let a = Activity {
            idle_samples: 2,
            last_active: 1000,
            ..Activity::default()
        };
        if activity::sample_secs() == activity::SAMPLE_SECS {
            assert!(!idle_enough(&a, 1015));
            assert!(idle_enough(&a, 1060));
        }
        let one = Activity {
            idle_samples: 1,
            ..a
        };
        assert!(!idle_enough(&one, 5000));
    }
}
