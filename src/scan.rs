//! `vigil scan` (SPEC.md section 11): find what the hooks did not register,
//! from the OS view alone. Works standalone, with no hooks installed.
//!
//! - A process writing to a Claude Code task file
//!   (`.../claude-<uid>/<slug>/<session>/tasks/<task>.output`) is that task:
//!   registered as `task` under its task id, or, if the task already has
//!   another process group, as `detached` under `g<pgid>-<start>`.
//! - An orphaned process group (parent launchd) running inside a project
//!   folder where an agent session worked, not otherwise known, is
//!   registered as `unmarked`: reported, never killed without `--unowned`.
//!   So is one, wherever it runs, whose program was deleted from disk while
//!   it runs.

use crate::activity;
use crate::detect;
use crate::json::Value;
use crate::model::{argv_hash, Group, Member, Session};
use crate::procs::{self, Snapshot};
use crate::shell;
use crate::store::{self, Store};
use crate::sys::{self, ProcInfo};
use std::collections::{BTreeMap, BTreeSet};

/// What one scan registered, one line each, plus notes.
#[derive(Debug, Default)]
pub struct Report {
    pub registered: Vec<String>,
    pub notes: Vec<String>,
}

fn members(ps: &[&ProcInfo]) -> Vec<Member> {
    ps.iter().map(|p| Member::from_proc(p)).collect()
}

fn command_of(leader: Option<&ProcInfo>, ps: &[&ProcInfo]) -> (String, String) {
    let pid = leader.map(|p| p.pid).unwrap_or(ps[0].pid);
    match sys::argv(pid) {
        Some(a) => (shell::unwrap_claude(&a), argv_hash(&a)),
        None => (
            leader.map(|p| p.comm.clone()).unwrap_or_default(),
            String::new(),
        ),
    }
}

/// The group is Vigil's own watcher, a host agent process, or Vigil itself.
fn excluded(ps: &[&ProcInfo]) -> bool {
    // This process and what started it: the shell of the call that runs
    // the scan is not a task to find.
    let mut own = vec![std::process::id() as i32];
    while let Some(up) = sys::info(*own.last().unwrap()).map(|i| i.ppid) {
        if up <= 1 || own.contains(&up) || own.len() >= 16 {
            break;
        }
        own.push(up);
    }
    ps.iter().any(|p| {
        own.contains(&p.pid)
            || procs::is_host_agent(p)
            || sys::argv(p.pid).is_some_and(|a| {
                // The arguments themselves first: read as a shell line, a
                // Windows path loses its backslashes.
                let prog = a.first().map(|a0| crate::paths::file_name(a0).to_string());
                let direct = prog.is_some_and(|n| n == "vigil" || n == "vigil.exe")
                    && (a.get(1).is_some_and(|w| w == "watch")
                        || (a.get(1).is_some_and(|w| w == "hook")
                            && a.get(2).is_some_and(|w| w == "watch")));
                direct || shell::runs_vigil_watch(&shell::unwrap_claude(&a))
            })
    })
}

/// Windows: a process caught in its first moment is not attached to its
/// console yet and reads as a group of its own. Seen on 8 December 2026:
/// `vigil scan | head -5` registered its own `head` as a task about one
/// run in forty (the call's output is a task file, and `head` held it).
/// Such a group is left for the next scan, when it is in its console's
/// group or still alone and then truly on its own. One second, by the
/// clock: attaching takes milliseconds, and a child that has no console
/// by design must still be found when its parent first reads idle (three
/// seconds hid it from the busy-by-proxy scenario).
fn newborn(ps: &[&ProcInfo], snap: &Snapshot) -> bool {
    const MICROS: u64 = 1_000_000;
    let [p] = ps else { return false };
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    cfg!(windows)
        && p.pgid == p.pid
        && now_us.saturating_sub(p.start_us) < MICROS
        && snap.procs.get(&p.ppid).is_some_and(|up| up.pgid != p.pgid)
}

/// A desktop app (an editor, a browser helper), not work an agent left: an
/// app bundle under `/Applications` or anything under `/System`. Homebrew's
/// Python runs from `.../Python.app/Contents/MacOS/Python` and Xcode's from
/// `/Applications/Xcode.app/Contents/Developer/...`; both are interpreters, so
/// a bundle path alone is not enough (adversarial run 2, 6 Dec: an orphaned
/// `python3 -m http.server` was never reported).
pub fn desktop_app(command: &str) -> bool {
    if cfg!(windows) {
        // Windows' own programs. Other windowed programs are never
        // candidates there: only a console's leftovers are (see `scan_in`).
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let c = command.trim_start_matches('"').to_ascii_lowercase();
        return c.starts_with(&format!("{}\\", root.to_ascii_lowercase()));
    }
    // Whole command: an app's own path may hold spaces ("Visual Studio Code.app").
    command.starts_with("/System/")
        || (command.starts_with("/Applications/")
            && command.contains(".app/Contents/")
            && !command.contains("/Contents/Developer/"))
}

fn known_pgids(st: &Store) -> BTreeMap<i32, String> {
    let mut m = BTreeMap::new();
    for g in Group::all(st) {
        if g.pgid > 0 && crate::model::Activity::load(st, &g.id).gone_at == 0 {
            m.insert(g.pgid, g.id.clone());
        }
    }
    m
}

pub fn scan(st: &Store, now: u64) -> Result<Report, String> {
    scan_in(st, now, None)
}

/// Like [`scan`], optionally including a validated `project_root` in the
/// candidate folders scanned for unmarked leftovers.
pub fn scan_with_project(
    st: &Store,
    now: u64,
    project_root: Option<&str>,
) -> Result<Report, String> {
    scan_inner(st, now, None, project_root)
}

/// A scan limited to one session's task files (the watcher's rescan before
/// it reports something idle; adversarial run, 6 Dec: an unscoped rescan
/// registered other sessions' tasks). With a session, unmarked groups are
/// not looked for.
pub fn scan_in(st: &Store, now: u64, session: Option<&str>) -> Result<Report, String> {
    scan_inner(st, now, session, None)
}

fn scan_inner(
    st: &Store,
    now: u64,
    session: Option<&str>,
    extra_project: Option<&str>,
) -> Result<Report, String> {
    let snap = Snapshot::take().map_err(|e| format!("vigil: cannot read processes: {e}"))?;
    let mut rep = Report::default();
    let mut known = known_pgids(st);

    // Process groups of this user, by pgid.
    let mut groups: BTreeMap<i32, Vec<&ProcInfo>> = BTreeMap::new();
    for p in snap.mine() {
        if p.pgid > 1 {
            groups.entry(p.pgid).or_default().push(p);
        }
    }
    for ps in groups.values_mut() {
        ps.sort_by_key(|p| p.pid);
    }

    // 1. Task files (time-bounded so `stale` never stalls on huge process tables).
    let scan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut missing_fields: BTreeSet<String> = BTreeSet::new();
    for (&pgid, ps) in &groups {
        if std::time::Instant::now() >= scan_deadline {
            break;
        }
        if known.contains_key(&pgid) {
            continue;
        }
        let mut found = None;
        for p in ps {
            if let Some(fds) = sys::fds(p.pid) {
                for (path, _, _) in procs::outputs(&fds) {
                    if let Some(tp) = procs::task_path(&path) {
                        found = Some((path, tp));
                        break;
                    }
                }
            }
            if found.is_some() {
                break;
            }
        }
        let Some((path, tp)) = found else { continue };
        if !store::safe_name(&tp.task)
            || !store::safe_name(&tp.session)
            || excluded(ps)
            || newborn(ps, &snap)
        {
            continue;
        }
        if session.is_some_and(|s| s != tp.session) {
            continue;
        }
        let leader = snap.procs.get(&pgid);
        let (command, hash) = command_of(leader, ps);
        let cwd = sys::cwd(ps[0].pid).unwrap_or_default();
        let existing = Group::load(st, &tp.task);
        // A foreground call's output is a task file too (Windows). Where
        // the hooks work, a background task is registered by its own hook
        // as it starts, so an unknown task file whose processes started
        // during a foreground call of its session that is still in flight
        // is that call, not a task (8 Dec: a call running beside the scan
        // was listed for a few seconds). What started before the call is
        // still found, so a session whose hooks cannot register tasks
        // keeps this scan as its fallback.
        let began = ps.iter().map(|p| p.start_us).min().unwrap_or(0) / 1_000_000;
        if existing.is_none() && crate::hook::foreground_in_flight(st, &tp.session, began, now) {
            continue;
        }
        let (id, class) = match &existing {
            None => (tp.task.clone(), "task"),
            Some(g) if g.pgid == 0 => (tp.task.clone(), "task"),
            Some(_) => {
                let first = ps.iter().map(|p| p.start_us).min().unwrap_or(0);
                (format!("g{pgid}-{}", first / 1_000_000), "detached")
            }
        };
        if class == "detached" && Group::load(st, &id).is_some() {
            continue;
        }
        // A group that writes a known task's output is that task's child:
        // it has the task's owner, not none (8 Dec: listed as "unknown").
        let parent = existing.clone().filter(|_| class == "detached");
        let mut g = match existing.filter(|g| g.pgid == 0 && class == "task") {
            Some(g) => g,
            None => Group {
                id: id.clone(),
                class: class.into(),
                kind: "shell".into(),
                session: tp.session.clone(),
                agent: parent.as_ref().map(|t| t.agent.clone()).unwrap_or_default(),
                agent_type: parent
                    .as_ref()
                    .map(|t| t.agent_type.clone())
                    .unwrap_or_default(),
                project: cwd,
                purpose: match &parent {
                    Some(t) => format!("found by vigil scan, a child of {}", t.id),
                    None => "found by vigil scan".into(),
                },
                command,
                output: path.clone(),
                registered: now,
                ..Group::default()
            },
        };
        g.pgid = pgid;
        g.uid = snap.uid;
        g.members = members(ps);
        g.argv_hash = hash;
        if g.output.is_empty() {
            g.output = path;
        }
        if g.save(st).is_ok() {
            if class == "task"
                && Session::load(st, &tp.session).is_some()
                && g.purpose == "found by vigil scan"
            {
                missing_fields.insert(tp.session.clone());
            }
            activity::sample(st, &g, &snap, now);
            known.insert(pgid, g.id.clone());
            rep.registered.push(format!(
                "{} ({}, session {}): {}",
                g.id,
                g.class,
                detect::short(&g.session),
                crate::evidence::cut(&g.command, 80)
            ));
        }
    }
    for sid in missing_fields {
        let mark = format!("fields-{sid}");
        if st.read("throttle", &mark).is_none() {
            let _ = st.write(
                "throttle",
                &mark,
                &Value::obj(vec![("at", Value::uint(now))]),
            );
            rep.notes.push(format!(
                "session {}: the hooks did not register a running task; Claude Code's hook input may lack backgroundTaskId (undocumented). Vigil found it by its output file instead.",
                detect::short(&sid)
            ));
        }
    }

    // 2. Unmarked: orphaned groups inside a folder an agent session worked in.
    let mut projects: BTreeSet<String> = BTreeSet::new();
    if let Some(p) = extra_project.filter(|p| !p.is_empty()) {
        projects.insert(p.to_string());
    }
    for s in Session::all(st) {
        if !s.project.is_empty() {
            projects.insert(s.project);
        }
    }
    for g in Group::all(st) {
        if !g.project.is_empty() {
            projects.insert(g.project);
        }
    }
    let projects: Vec<String> = projects
        .into_iter()
        .filter(|p| p.len() > 1)
        .map(|p| {
            if cfg!(windows) {
                return crate::paths::real(&p);
            }
            std::fs::canonicalize(&p)
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or(p)
        })
        .collect();
    if session.is_none() {
        for (&pgid, ps) in &groups {
            if known.contains_key(&pgid) || !snap.orphaned(pgid) || excluded(ps) {
                continue;
            }
            // Windows: every windowed program is a group of its own with no
            // living parent to speak of. Only what a console's creator left
            // behind (a shell that returned) is an agent's leftover.
            if cfg!(windows) && snap.procs.contains_key(&pgid) {
                continue;
            }
            let leader = snap.procs.get(&pgid);
            let (command, hash) = command_of(leader, ps);
            if desktop_app(&command) {
                continue;
            }
            let cwd = sys::cwd(ps[0].pid);
            let in_project = cwd.as_deref().and_then(|c| {
                projects
                    .iter()
                    .find(|p| crate::paths::within(c, p))
                    .cloned()
            });
            // A program deleted while it runs (a test's helper whose worktree
            // was removed, 8 Dec: two such servers ran for 12 days) is
            // reported wherever it runs: nothing can start it again.
            let deleted = ps.iter().any(|p| procs::exe(p.pid) == procs::Exe::Deleted);
            let project = match (in_project, deleted) {
                (Some(p), _) => p,
                (None, true) => cwd.unwrap_or_default(),
                (None, false) => continue,
            };
            let first = ps.iter().map(|p| p.start_us).min().unwrap_or(0);
            let id = format!("g{pgid}-{}", first / 1_000_000);
            if Group::load(st, &id).is_some() {
                continue;
            }
            let g = Group {
                id,
                class: "unmarked".into(),
                kind: "shell".into(),
                project,
                purpose: if deleted {
                    "found by vigil scan, no owner; its program was deleted from disk".into()
                } else {
                    "found by vigil scan, no owner".into()
                },
                command,
                registered: now,
                pgid,
                uid: snap.uid,
                members: members(ps),
                argv_hash: hash,
                ..Group::default()
            };
            if g.save(st).is_ok() {
                activity::sample(st, &g, &snap, now);
                rep.registered.push(format!(
                    "{} (unmarked{}, in {}): {}",
                    g.id,
                    if deleted { ", program deleted" } else { "" },
                    if g.project.is_empty() {
                        "?"
                    } else {
                        &g.project
                    },
                    crate::evidence::cut(&g.command, 80)
                ));
            }
        }
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::desktop_app;

    #[cfg(windows)]
    #[test]
    fn only_windows_own_programs_are_desktop_apps() {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(desktop_app(&format!(r"{root}\System32\notepad.exe x.txt")));
        assert!(desktop_app(&format!(r#""{root}\explorer.exe""#)));
        assert!(!desktop_app(
            r#""C:\Program Files\Git\usr\bin\sleep.exe" 250"#
        ));
        assert!(!desktop_app("node server.js"));
    }

    #[cfg(not(windows))]
    #[test]
    fn interpreters_in_bundles_are_not_desktop_apps() {
        assert!(desktop_app(
            "/Applications/Visual Studio Code.app/Contents/MacOS/Electron ."
        ));
        assert!(desktop_app(
            "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder"
        ));
        assert!(!desktop_app("/opt/homebrew/Cellar/python@3.15/3.15.0_1/Frameworks/Python.framework/Versions/3.15/Resources/Python.app/Contents/MacOS/Python -m http.server 0"));
        assert!(!desktop_app("/Applications/Xcode.app/Contents/Developer/Library/Frameworks/Python3.framework/Versions/3.9/Resources/Python.app/Contents/MacOS/Python x.py"));
        assert!(!desktop_app("node server.js"));
    }
}
