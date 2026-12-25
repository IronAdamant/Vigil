//! Which check-ins are due (SPEC.md section 5), from the stored records and
//! the last samples. Nothing here signals a process.

use crate::activity;
use crate::detect_session::note_unknown_session_end;
use crate::json::Value;
use crate::model::{elapsed_secs, fmt_duration, Activity, Decision, Group, Session, Waiter};
use crate::procs::Snapshot;
use crate::shell;
use crate::store::Store;

pub use crate::detect_cannot::{
    cannot_arrive, cannot_arrive_for, cannot_min_age, CANNOT_HOLD_SAMPLES, CANNOT_MIN_AGE_SAMPLES,
};
pub use crate::detect_session::{
    group_in_project, path_in_project, same_process, sample_all, sample_for_scope, sample_scoped,
    session_alive, session_ended_due, session_ended_due_scoped, short, waiters_of, waiters_of_at,
    RESOLVE_GRACE_SECS, SESSION_ENDED_KILL_SECS,
};

/// Idle samples (30 s apart) before a waited-on group with no expectation is
/// brought to the main agent: one minute.
pub const PAIR_IDLE_SAMPLES: u64 = 2;

/// Idle long enough to bring to the main agent: `PAIR_IDLE_SAMPLES` idle
/// samples and as long in time.
pub fn idle_enough(a: &Activity, now: u64) -> bool {
    let need = PAIR_IDLE_SAMPLES * activity::sample_secs();
    a.idle_for(now) >= need
        && (a.idle_samples >= PAIR_IDLE_SAMPLES
            || (a.idle_samples >= 1
                && a.last_active > 0
                && a.sampled_at.saturating_sub(a.last_active) >= need))
}

/// Owned groups nobody waits on are brought up again after this long idle.
pub const LEFTOVER_REVIEW_SECS: u64 = 45 * 60;
/// Idle samples before an owned group nobody waits on is first brought up.
pub const LEFTOVER_FIRST_SAMPLES: u64 = 10;
/// How long a remote watcher (`gh run watch`, `gh pr checks --watch`) is
/// counted busy, by default.
pub const REMOTE_WATCH_LIMIT_SECS: u64 = 2 * 3600;

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| crate::model::parse_duration(&v))
        .unwrap_or(default)
}

/// How long a remote watcher is counted busy: `VIGIL_REMOTE_WATCH_LIMIT`,
/// else `REMOTE_WATCH_LIMIT_SECS`.
pub fn remote_watch_limit() -> u64 {
    setting("VIGIL_REMOTE_WATCH_LIMIT", REMOTE_WATCH_LIMIT_SECS)
}

/// Why a group that reads idle is counted busy all the same, if it is.
pub fn held_busy(st: &Store, all: &[Group], g: &Group, now: u64) -> Option<String> {
    if let Some(what) = shell::remote_watch(&g.command) {
        if elapsed_secs(now, g.registered) < remote_watch_limit() {
            return Some(format!("remote watcher ({what})"));
        }
    }
    let wait = g.kind == "monitor" || shell::is_wait_at(&g.command, &g.project);
    if wait {
        if let Some(id) = owner_task(st, all, g, now) {
            return Some(format!("beside {id}"));
        }
    }
    None
}

/// Another live task of the wait's owner, which may be what it waits for.
pub fn owner_task(st: &Store, all: &[Group], g: &Group, now: u64) -> Option<String> {
    if g.session.is_empty() || g.agent.is_empty() {
        return None;
    }
    all.iter()
        .filter(|o| o.id != g.id && o.session == g.session && o.kind == "shell" && o.owned())
        .filter(|o| o.agent == g.agent)
        .find(|o| {
            let a = Activity::load(st, &o.id);
            if a.gone_at > 0 {
                return false;
            }
            if a.sampled_at == 0 {
                return o.registered > 0 && elapsed_secs(now, o.registered) < RESOLVE_GRACE_SECS;
            }
            !shell::is_wait_at(&o.command, &o.project) || a.idle_samples == 0
        })
        .map(|o| o.id.clone())
}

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
    /// A sub-agent starts short waits again and again (`poll`).
    Polling,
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
            Kind::Polling => "polling",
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
    /// Only this session's groups, plus ended sessions' leftovers in the same project.
    pub session: Option<String>,
    /// Optional resolved project root filter (`--project-root` / MCP `project_root`).
    pub project_root: Option<String>,
    /// Also return findings already told (`vigil stale`).
    pub include_told: bool,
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

/// Mark a finding as delivered unless another deliverer did first.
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

/// Another live group of the same session is busy: it may be the producer.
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

/// Due check-ins for the scope. Groups are sampled first by the caller.
pub fn findings(st: &Store, scope: &Scope, snap: Option<&Snapshot>, now: u64) -> Vec<Finding> {
    let mut out = Vec::new();
    let current_project = scope
        .session
        .as_ref()
        .and_then(|s| Session::load(st, s))
        .map(|s| s.project)
        .filter(|p| !p.is_empty())
        .map(|p| crate::paths::real(&p));
    let all = Group::all(st);
    let mut live_groups: Vec<Group> = Vec::new();
    let mut acts = std::collections::HashMap::new();
    for g in all {
        let a = Activity::load(st, &g.id);
        if g.kind == "monitor" {
            let done = !g.finished.is_empty() || (g.expires > 0 && now >= g.expires);
            if !done {
                acts.insert(g.id.clone(), a);
                live_groups.push(g);
            }
        } else if a.gone_at == 0 {
            acts.insert(g.id.clone(), a);
            live_groups.push(g);
        }
    }
    let mut net_probes = 0usize;
    for g in live_groups.iter().cloned() {
        if let Some(root) = &scope.project_root {
            if !group_in_project(st, &g, root) {
                continue;
            }
        }
        let a = acts.get(&g.id).cloned().unwrap_or_default();
        if g.kind == "monitor" {
            let ours = scope.session.as_ref().is_none_or(|s| *s == g.session);
            let owner_ended = !g.agent.is_empty()
                && g.agent != "main"
                && Waiter::load(st, &g.session, &g.agent).ended_at > 0;
            if !ours || owner_ended || !session_alive(st, &g.session, now) {
                continue;
            }
            if let Some(snap) = snap {
                if let Some(why) = cannot_arrive_for(st, &g, snap, now) {
                    let key = format!("cannot@{}", g.id);
                    if scope.include_told || !told(st, &key) {
                        let owner = crate::model::agent_label(&g.agent_type, &g.agent);
                        out.push(Finding {
                            kind: Kind::CannotArrive,
                            activity: a,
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
        let session_ended = !g.session.is_empty() && !alive;
        let same_project = current_project.as_deref().is_some_and(|p| {
            !p.is_empty()
                && !g.project.is_empty()
                && crate::paths::same(p, &crate::paths::real(&g.project))
        });
        if !ours && (!same_project || alive) {
            continue;
        }
        let d = Decision::load(st, &g.id);
        if d.kept(now) || d.snoozed(now) {
            continue;
        }
        let mut a = a;
        if ours && !session_ended && a.idle_samples > 0 {
            if busy_relative(st, &g, &a) {
                continue;
            }
            if snap.is_some() && !a.conns.is_empty() && net_probes < 3 {
                net_probes += 1;
                if activity::network_active(st, &mut a, now) {
                    continue;
                }
            }
        }
        let ended = activity::exit_code(&g)
            .map(|c| format!("its shell exited with code {c}"))
            .or_else(|| {
                (!g.finished.is_empty()).then(|| format!("host reported it {}", g.finished))
            });
        let waiters = if ended.is_some() || session_ended {
            Vec::new()
        } else {
            waiters_of_at(st, &g, now)
        };
        let mk = |kind: Kind, reason: String, key: String| Finding {
            kind,
            group: g.clone(),
            activity: a.clone(),
            decision: d.clone(),
            waiters: waiters.clone(),
            reason,
            key,
        };
        if !ours || session_ended {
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
        if ended.is_none() && held_busy(st, &live_groups, &g, now).is_some() {
            continue;
        }
        if let Some(snap) =
            snap.filter(|_| ended.is_none() && shell::is_wait_at(&g.command, &g.project))
        {
            if let Some(why) = cannot_arrive_for(st, &g, snap, now) {
                let key = format!("cannot@{}", g.id);
                if scope.include_told || !told(st, &key) {
                    out.push(mk(Kind::CannotArrive, why, key));
                }
                continue;
            }
        }
        if a.idle_samples == 0 {
            continue;
        }
        if !scope.include_told && told(st, &format!("cannot@{}", g.id)) {
            continue;
        }
        let running = elapsed_secs(now, g.registered);
        let server = !a.listening.is_empty();
        let remote = shell::remote_watch(&g.command)
            .map(|w| {
                format!(
                    "; it watches something on another machine ({w}) and has run past the {} Vigil counts such a watcher busy",
                    fmt_duration(remote_watch_limit())
                )
            })
            .unwrap_or_default();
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
                            "running {}, past the {} you expected, and idle {}{remote}",
                            fmt_duration(running),
                            fmt_duration(d.expect_secs),
                            fmt_duration(a.idle_for(now))
                        )
                    } else {
                        format!(
                            "waited on, and idle {}{remote}",
                            fmt_duration(a.idle_for(now))
                        )
                    };
                    out.push(mk(Kind::PairIdle, why, key));
                }
            }
            continue;
        }
        if ended.is_none() && d.expect_secs > 0 && running >= d.expect_secs && idle_enough(&a, now)
        {
            let key = format!("idle@{}@{}@{}", g.id, a.last_active, d.expect_secs);
            if scope.include_told || !told(st, &key) {
                out.push(mk(
                    Kind::PastExpected,
                    format!(
                        "running {}, past the {} you expected, and idle {}{remote}",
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
            continue;
        }
        if d.expect_secs > 0 && running < d.expect_secs {
            continue;
        }
        let idle = a.idle_for(now);
        if g.owned()
            && idle_enough(&a, now)
            && idle >= LEFTOVER_FIRST_SAMPLES * activity::sample_secs()
        {
            let round = idle / LEFTOVER_REVIEW_SECS;
            let key = format!("leftover@{}@{}@{}", g.id, a.last_active, round);
            if scope.include_told || !told(st, &key) {
                out.push(mk(
                    Kind::Leftover,
                    match &ended {
                        Some(e) => format!(
                            "{e}, and what it started still runs: nobody is waiting on it and it has been idle {}",
                            fmt_duration(idle)
                        ),
                        None => format!(
                            "nobody is waiting on it and it has been idle {}{remote}",
                            fmt_duration(idle)
                        ),
                    },
                    key,
                ));
            }
        }
    }
    out.extend(crate::poll::findings(st, scope, now));
    out.sort_by_key(|f| (f.kind as u8, f.group.registered));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_means_a_minute() {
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
