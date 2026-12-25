//! Session liveness, active waiter lookup, project-root membership, and
//! scoped group sampling, re-exported through [`crate::detect`].

use crate::activity;
use crate::model::{elapsed_secs, Activity, Decision, Group, Session, Waiter};
use crate::procs::Snapshot;
use crate::store::{self, Store};
use crate::sys;

/// Groups of an ended session are killed this long after it ended (section 9).
pub const SESSION_ENDED_KILL_SECS: u64 = 60 * 60;

/// Grace for a task whose process group is not found yet, seconds.
pub const RESOLVE_GRACE_SECS: u64 = 60;

/// True when `path` lies inside `project_root`, checking both the raw
/// normalized path and its canonical/real path (handling symlinks and Windows
/// 8.3 short names consistently across `list`, `stale`, `poll`, and `ready`).
pub fn path_in_project(path: &str, project_root: &str) -> bool {
    !path.is_empty()
        && (crate::paths::within(path, project_root)
            || crate::paths::within(&crate::paths::real(path), project_root))
}

/// True when `g` (or its session) belongs to `project_root`.
pub fn group_in_project(st: &Store, g: &Group, project_root: &str) -> bool {
    if !g.project.is_empty() {
        return path_in_project(&g.project, project_root);
    }
    if !g.session.is_empty() {
        if let Some(s) = Session::load(st, &g.session) {
            return path_in_project(&s.project, project_root);
        }
    }
    false
}

/// Is the session still running? Records `ended` the first time its host
/// process (generalized `host_pid` or legacy `claude_pid`) is seen gone.
pub fn session_alive(st: &Store, id: &str, now: u64) -> bool {
    let Some(mut s) = Session::load(st, id) else {
        return true;
    };
    if s.ended > 0 {
        return false;
    }
    let (pid, start_us, start_id) = s.effective_pid();
    if pid > 0 {
        let same = sys::info(pid).is_some_and(|p| {
            if start_id != 0 && p.start_id != 0 {
                p.start_id == start_id
            } else {
                start_us == 0 || p.start_us == start_us
            }
        });
        if !same {
            s.ended = now;
            let _ = s.save(st);
            return false;
        }
    }
    true
}

/// For a group with no session record (found by a scan): treat the session
/// as ended once the group is orphaned and its output file was deleted.
pub(crate) fn note_unknown_session_end(st: &Store, g: &Group, a: &Activity, now: u64) {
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

/// Active agents waiting on `g` at `now`. Returns empty when `g` has no
/// session or its parent session has already ended, and excludes any waiter
/// whose sub-agent has ended (`ended_at > 0`).
pub fn waiters_of_at(st: &Store, g: &Group, now: u64) -> Vec<String> {
    if g.session.is_empty() || !session_alive(st, &g.session, now) {
        return Vec::new();
    }
    let ws = Waiter::of_session(st, &g.session);
    let name = |w: &Waiter| crate::model::agent_label(&w.agent_type, &w.agent);
    let mut out: Vec<String> = ws
        .iter()
        .filter(|w| w.ended_at == 0 && w.stopped_at > 0 && w.waiting_on.contains(&g.id))
        .map(name)
        .collect();
    if g.agent != "main" && !g.agent.is_empty() {
        let owner_ended = ws
            .iter()
            .find(|w| w.agent == g.agent)
            .is_some_and(|w| w.ended_at > 0);
        if !owner_ended {
            let via = crate::model::agent_label(&g.agent_type, &g.agent);
            for w in &ws {
                if w.ended_at == 0 && w.stopped_at > 0 && w.waiting_on.contains(&g.agent) {
                    let n = format!("{} (through {via})", name(w));
                    if !out.contains(&n) {
                        out.push(n);
                    }
                }
            }
        }
    }
    out
}

pub fn waiters_of(st: &Store, g: &Group) -> Vec<String> {
    waiters_of_at(st, g, store::now())
}

/// Groups of sessions that ended at least an hour ago, still running, not
/// kept (SPEC.md section 9). Returns (group, minutes since the session ended).
pub fn session_ended_due(st: &Store, now: u64) -> Vec<(Group, u64)> {
    session_ended_due_scoped(st, None, None, now)
}

/// Scoped variant of [`session_ended_due`]: when `project_root` is set, only
/// groups inside that project are eligible; when `session` is set without an
/// explicit `project_root`, only groups in that session or its project are
/// eligible. Never crosses project boundaries.
pub fn session_ended_due_scoped(
    st: &Store,
    session: Option<&str>,
    project_root: Option<&str>,
    now: u64,
) -> Vec<(Group, u64)> {
    let session_project = session
        .and_then(|sid| Session::load(st, sid))
        .map(|s| s.project)
        .filter(|p| !p.is_empty());
    let mut out = Vec::new();
    for g in Group::all(st) {
        if !g.owned() {
            continue;
        }
        if let Some(root) = project_root {
            if !group_in_project(st, &g, root) {
                continue;
            }
        } else if let Some(sid) = session {
            if g.session != sid {
                let same_proj = session_project
                    .as_deref()
                    .is_some_and(|p| group_in_project(st, &g, p));
                if !same_proj {
                    continue;
                }
            }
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
        match Decision::load_checked(st, &g.id) {
            Ok(d) if d.kept(now) => continue,
            Err(_) => continue,
            Ok(_) => {}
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
    sample_scoped(st, None, now)
}

/// Sample live groups in `session` (or all sessions when `None`), skipping
/// groups already marked gone.
pub fn sample_scoped(st: &Store, session: Option<&str>, now: u64) -> std::io::Result<Snapshot> {
    sample_for_scope(st, session, None, now)
}

/// Sample live groups matching `session` and/or `project_root`, skipping groups
/// already marked gone or outside the requested project scope.
pub fn sample_for_scope(
    st: &Store,
    session: Option<&str>,
    project_root: Option<&str>,
    now: u64,
) -> std::io::Result<Snapshot> {
    let snap = Snapshot::take()?;
    let current_project = session
        .and_then(|s| Session::load(st, s))
        .map(|s| s.project)
        .filter(|p| !p.is_empty())
        .map(|p| crate::paths::real(&p));
    let mut all = Group::all(st);
    all.sort_by_key(|g| g.registered);
    let mut claimed: std::collections::HashSet<i32> = all
        .iter()
        .filter(|g| g.pgid > 0 && Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    for mut g in all {
        if g.kind == "monitor" || Activity::load(st, &g.id).gone_at > 0 {
            continue;
        }
        if let Some(root) = project_root {
            if !group_in_project(st, &g, root) {
                continue;
            }
        }
        if let Some(sid) = session {
            if g.session != sid {
                let same_project = current_project.as_deref().is_some_and(|p| {
                    !g.project.is_empty() && crate::paths::same(p, &crate::paths::real(&g.project))
                });
                if !same_project || session_alive(st, &g.session, now) {
                    continue;
                }
            }
        }
        if g.pgid == 0 {
            if activity::resolve_with_claimed(&mut g, &snap, &claimed) {
                if g.pgid > 0 {
                    claimed.insert(g.pgid);
                }
                let _ = g.save(st);
            } else {
                unresolved(st, &g, now);
                continue;
            }
        } else if activity::resolve_again(&mut g, &snap) {
            if g.pgid > 0 {
                claimed.insert(g.pgid);
            }
            let _ = g.save(st);
        }
        activity::sample(st, &g, &snap, now);
    }
    Ok(snap)
}

fn unresolved(st: &Store, g: &Group, now: u64) {
    let mut a = Activity::load(st, &g.id);
    if a.gone_at > 0 {
        return;
    }
    if !g.finished.is_empty()
        || (g.registered > 0 && elapsed_secs(now, g.registered) >= RESOLVE_GRACE_SECS)
    {
        a.gone_at = now;
        let _ = a.save(st);
    }
}

/// Whether `pid` with `start` (identity token or `start_us`) is still the same process.
pub fn same_process(pid: i32, start: u64) -> bool {
    sys::info(pid).is_some_and(|p| p.identity() == start || p.start_us == start)
}
