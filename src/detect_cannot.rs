//! Cannot-arrive detection for file waits and Monitors, re-exported through
//! [`crate::detect`]. Kept in its own focused module so every detection file
//! stays compact and modular (`<500` executable lines).

use crate::activity;
use crate::detect::{others_busy, owner_task};
use crate::model::{elapsed_secs, Activity, Group};
use crate::procs::Snapshot;
use crate::shell;
use crate::store::Store;
use std::path::Path;

/// A wait that looks hopeless is held back this many samples while another
/// group of its session is busy and may be its producer, then reported with
/// that said (8 Dec: one long busy task hid a dead wait for good).
pub const CANNOT_HOLD_SAMPLES: u64 = 10;

/// A wait younger than this many sample periods (three minutes at the real
/// period) is never reported as one that cannot complete (11 Dec: a lane
/// agent's wait for its own batch's summary file was called cannot-arrive at
/// 11 s and at 1m07s while the batch compiled).
pub const CANNOT_MIN_AGE_SAMPLES: u64 = 6;

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| crate::model::parse_duration(&v))
        .unwrap_or(default)
}

/// The youngest a wait can be and still be reported as cannot-arrive:
/// `VIGIL_CANNOT_ARRIVE_AFTER`, else `CANNOT_MIN_AGE_SAMPLES` periods.
pub fn cannot_min_age() -> u64 {
    setting(
        "VIGIL_CANNOT_ARRIVE_AFTER",
        CANNOT_MIN_AGE_SAMPLES * activity::sample_secs(),
    )
}

/// Why this group's file wait cannot complete, if it cannot: the pattern is
/// absent, nobody holds the file open for writing, the file has been still
/// for two sample periods, and no other group of its session is busy
/// (adversarial run, 6 Dec: an append-only producer was taken for dead).
pub fn cannot_arrive_for(st: &Store, g: &Group, snap: &Snapshot, now: u64) -> Option<String> {
    if elapsed_secs(now, g.registered) < cannot_min_age() {
        return None;
    }
    if owner_task(st, &Group::all(st), g, now).is_some() {
        return None; // busy until its owner's other task ends
    }
    let busy = others_busy(st, g);
    if busy && quiet_for(st, g, now) < CANNOT_HOLD_SAMPLES * activity::sample_secs() {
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
        // (8 Dec). The nearest ancestor that shows its environment is where
        // the shell's came from.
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

/// How long a wait has gone without activity of its own. A Monitor is never
/// sampled, so its clock is its age (guarded by [`elapsed_secs`] against 0).
fn quiet_for(st: &Store, g: &Group, now: u64) -> u64 {
    let a = Activity::load(st, &g.id);
    if g.kind == "monitor" || a.sampled_at == 0 {
        elapsed_secs(now, g.registered)
    } else {
        a.idle_for(now)
    }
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
        if elapsed_secs(now, changed) < still {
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
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while let Some(d) = todo.pop() {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            seen += 1;
            if seen > DIR_ENTRIES || std::time::Instant::now() >= deadline {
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
