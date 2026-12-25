//! The four activity signals and the idle clock (SPEC.md section 4).
//!
//! A group is active in a window if its output grew, its CPU was at least
//! 1 % of one core, its disk counters moved, or it gained a connection. Any
//! one resets the clock. Samples closer than `min_window()` seconds apart are
//! not taken, so a CLI call right after the watcher's sample changes nothing.

use crate::model::{Activity, Group, Member};
use crate::procs::{self, Snapshot};
use crate::store::Store;
use crate::sys::{self, Fd};

/// CPU floor, in hundredths of a percent of one core (1 %).
pub const CPU_FLOOR_BP: u64 = 100;
/// The floor for a wait command: its polling costs about 1 to 3 % of a core
/// (process starts), so CPU under 10 % is the poll, not work. Above it, work
/// runs inside the wait (`make -j & wait`, a build script ending in `wait`):
/// busy (adversarial run 2, 6 Dec: 230 sample scripts read as waits).
pub const WAIT_CPU_FLOOR_BP: u64 = 1000;
/// The byte floor for a wait command on Windows, per sample. The counter
/// there holds all a process read and wrote, and every program Git Bash
/// starts reads a few kilobytes as it loads (measured: 2.4 KiB for a
/// `sleep`), so each round of a poll loop moves it. Under 1 MiB a sample is
/// the poll, not work. Elsewhere the counter is storage only and any byte
/// counts.
pub const WAIT_IO_FLOOR_BYTES: u64 = if cfg!(windows) { 1 << 20 } else { 0 };
/// The byte floor for any group on Windows, per second of the sample's
/// window. The counter there also holds what a process trickles over a
/// socket or a device: a quiet `ping` moves 47 bytes a second (measured, 8
/// Dec) and read as busy for good, so it was never reported as stale.
/// Under 128 bytes a second is not work. Output growth, CPU and new
/// connections count as before. Elsewhere any byte counts.
pub const IO_FLOOR_BYTES_PER_SEC: u64 = if cfg!(windows) { 128 } else { 0 };
/// Shortest window between two samples, seconds.
pub const MIN_WINDOW: u64 = 5;
/// The watcher's sample period, seconds (SPEC.md section 4).
pub const SAMPLE_SECS: u64 = 30;

/// The sample period: `SAMPLE_SECS`, or `VIGIL_SAMPLE_SECS` (tests).
pub fn sample_secs() -> u64 {
    std::env::var("VIGIL_SAMPLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(SAMPLE_SECS)
}

/// The shortest window between samples: never more than the period.
pub fn min_window() -> u64 {
    MIN_WINDOW.min(sample_secs())
}

/// Whether the process writes its output (fd 1 or 2) to `path`.
fn writes_output(pid: i32, path: &str) -> bool {
    sys::fds(pid).is_some_and(|fds| {
        procs::outputs(&fds)
            .iter()
            .any(|(p, _, _)| crate::paths::same(p, path))
    })
}

/// Candidate processes that may write `path`: on Windows, ask the kernel for
/// the pids holding `path` open (one call instead of inspecting every process's
/// handles); elsewhere walk this user's processes.
fn output_candidates<'a>(snap: &'a Snapshot, path: &str) -> Vec<&'a sys::ProcInfo> {
    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        let pids = sys::file_holder_pids(&crate::paths::native(path));
        pids.into_iter()
            .filter_map(|pid| snap.procs.get(&pid))
            .filter(|p| p.uid == snap.uid && !p.zombie)
            .collect()
    }
    #[cfg(not(all(windows, target_pointer_width = "64")))]
    {
        let _ = path;
        snap.mine().collect()
    }
}

fn is_setup_stmt(prog_low: &str) -> bool {
    prog_low.starts_with('$')
        || prog_low.contains('=')
        || matches!(
            prog_low,
            "cd" | "chdir"
                | "set-location"
                | "sl"
                | "push-location"
                | "pushd"
                | "export"
                | "set"
                | "mkdir"
                | "md"
                | "echo"
                | "write-host"
                | "write-output"
                | "out-null"
                | "true"
                | ":"
        )
}

/// Split a command line into candidate `(prog_stem, args)` tuples across
/// `;`, `|`, `&&`, `||`, and newline boundaries, skipping leading setup
/// statements (`cd`, `Set-Location`, `$env:...`, `FOO=1`) and redirections.
fn command_candidates(cmd: &str) -> Vec<(String, Vec<String>)> {
    let raw = crate::shell_ps::tokens(cmd);
    let mut all = Vec::new();
    let mut non_setup = Vec::new();
    for seg in raw.split(|t| matches!(t.as_str(), "\n" | ";" | "|" | "&&" | "||")) {
        let mut slice: Vec<&str> = seg
            .iter()
            .map(String::as_str)
            .filter(|t| !t.is_empty())
            .collect();
        while slice.first().is_some_and(|w| {
            matches!(
                w.to_ascii_lowercase().as_str(),
                "&" | "." | "env" | "nohup" | "exec" | "command" | "time"
            ) || (w.contains('=') && !w.starts_with('-') && slice.len() > 1)
        }) {
            slice.remove(0);
        }
        let Some(&first) = slice.first() else {
            continue;
        };
        let first_low = first.to_ascii_lowercase();
        let prog = crate::paths::file_name(first).to_ascii_lowercase();
        let prog_stem = prog.strip_suffix(".exe").unwrap_or(&prog).to_string();
        if prog_stem.is_empty() {
            continue;
        }
        let args: Vec<String> = slice
            .iter()
            .skip(1)
            .take_while(|t| {
                !matches!(**t, ">" | ">>" | "<" | "<<" | "2>" | "2>>" | "1>" | "&>")
                    && !t.starts_with('>')
                    && !t.starts_with('<')
            })
            .take(4)
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let entry = (prog_stem, args);
        if !is_setup_stmt(&first_low) {
            non_setup.push(entry.clone());
        }
        all.push(entry);
    }
    if non_setup.is_empty() {
        all
    } else {
        non_setup
    }
}

/// True when `pgid` is Vigil's own process group or contains any host agent
/// (Claude Code / Antigravity) or Vigil process — refusing adoption prevents
/// leaking host-agent logs/ports or adopting a shared host console.
fn is_unsafe_pgid(pgid: i32, snap: &Snapshot, me: i32, my_pgid: i32) -> bool {
    if pgid <= 1 || (my_pgid > 1 && pgid == my_pgid) {
        return true;
    }
    snap.group(pgid)
        .iter()
        .any(|m| m.pid == me || procs::is_host_agent(m) || procs::is_vigil(m))
}

/// Resolve a task registered without an output path (such as an AGY
/// `IsDaemon: true` command) by matching live unclaimed processes started
/// around or after registration whose argv matches `g.command`, preferring
/// processes running inside `g.project`.
fn resolve_by_command(
    g: &mut Group,
    snap: &Snapshot,
    claimed: &std::collections::HashSet<i32>,
) -> bool {
    if g.command.trim().is_empty() || g.registered == 0 {
        return false;
    }
    // Widen lookback to 15s to cover host `WaitMsBeforeAsync` (up to 10s) when
    // PostToolUse arrives without a prior PreToolUse timestamp.
    let min_start_us = g.registered.saturating_sub(15).saturating_mul(1_000_000);
    // Split multi-statement commands on `;`, `|`, `&&`, `||`, `\n` BEFORE
    // checking argv, preserving Windows paths/quotes via `shell_ps::tokens`.
    let candidates = command_candidates(&g.command);
    if candidates.is_empty() {
        return false;
    }
    let want_cmd = g.command.trim().to_ascii_lowercase();
    let project_real = (!g.project.is_empty()).then(|| crate::paths::real(&g.project));
    let me = std::process::id() as i32;
    let my_pgid = snap.procs.get(&me).map(|p| p.pgid).unwrap_or(0);

    let mut best: Option<(&sys::ProcInfo, bool)> = None;
    for p in snap.mine() {
        if p.pid == me
            || p.start_us < min_start_us
            || claimed.contains(&p.pgid)
            || procs::is_vigil(p)
            || procs::is_host_agent(p)
            || is_unsafe_pgid(p.pgid, snap, me, my_pgid)
        {
            continue;
        }
        let Some(av) = sys::argv(p.pid) else {
            continue;
        };
        if av.is_empty() {
            continue;
        }
        let joined = av.join(" ").to_ascii_lowercase();
        let prog = crate::paths::file_name(&av[0]).to_ascii_lowercase();
        let prog_stem = prog.strip_suffix(".exe").unwrap_or(&prog);
        let cmd_match = joined.contains(&want_cmd)
            || candidates.iter().any(|(want_stem, want_args)| {
                prog_stem == *want_stem
                    && want_args.iter().all(|al| {
                        let af = crate::paths::file_name(al);
                        av.iter().skip(1).any(|a| {
                            let low = a.to_ascii_lowercase();
                            low == *al || (!af.is_empty() && crate::paths::file_name(&low) == af)
                        })
                    })
            });
        if !cmd_match {
            continue;
        }
        let cwd_ok = project_real.as_deref().is_some_and(|proj| {
            sys::cwd(p.pid).is_some_and(|c| crate::paths::within(&crate::paths::real(&c), proj))
        });
        let better = match best {
            None => true,
            Some((b, b_cwd)) => (cwd_ok && !b_cwd) || (cwd_ok == b_cwd && p.start_us < b.start_us),
        };
        if better {
            best = Some((p, cwd_ok));
        }
    }
    let Some((mut p, _)) = best else {
        return false;
    };
    for _ in 0..4 {
        match snap.procs.get(&p.ppid) {
            Some(up)
                if up.pid > 1
                    && up.pid != me
                    && up.uid == p.uid
                    && !claimed.contains(&up.pgid)
                    && up.start_us >= min_start_us
                    && up.start_us <= p.start_us
                    && !procs::is_host_agent(up)
                    && !procs::is_vigil(up)
                    && !is_unsafe_pgid(up.pgid, snap, me, my_pgid)
                    && sys::argv(up.pid).is_some_and(|av| {
                        av.join(" ").to_ascii_lowercase().contains(&want_cmd)
                    }) =>
            {
                p = up;
            }
            _ => break,
        }
    }
    g.pgid = p.pgid;
    g.uid = p.uid;
    g.members = snap
        .group(p.pgid)
        .iter()
        .map(|m| Member::from_proc(m))
        .collect();
    if let Some(leader) = snap.procs.get(&p.pgid) {
        if let Some(a) = sys::argv(leader.pid) {
            g.argv_hash = crate::model::argv_hash(&a);
        }
    }
    true
}

/// Find the group's process group: the recorded one, or (for a task) the
/// group of whoever writes its output file (or, when no output path was
/// supplied, a matching live command started with the task).
pub fn resolve(g: &mut Group, snap: &Snapshot) -> bool {
    resolve_with_claimed(g, snap, &std::collections::HashSet::new())
}

/// Like [`resolve`], excluding process groups already claimed by other live
/// watched groups so concurrent identical daemons map to distinct pids.
pub fn resolve_with_claimed(
    g: &mut Group,
    snap: &Snapshot,
    claimed: &std::collections::HashSet<i32>,
) -> bool {
    if g.pgid > 0 && !snap.group(g.pgid).is_empty() {
        return true;
    }
    if g.pgid > 0 {
        return false;
    }
    if g.output.is_empty() {
        return resolve_by_command(g, snap, claimed);
    }
    let out_real = crate::paths::real(&g.output);
    for p in output_candidates(snap, &out_real) {
        if writes_output(p.pid, &out_real) {
            let mut p = p;
            // At most a few steps up: a chain of parents is short.
            for _ in 0..8 {
                match snap.procs.get(&p.ppid) {
                    Some(up)
                        if up.pid > 1
                            && up.uid == p.uid
                            && up.start_us <= p.start_us
                            && up.pgid != p.pgid
                            && writes_output(up.pid, &out_real) =>
                    {
                        p = up;
                    }
                    _ => break,
                }
            }
            g.pgid = p.pgid;
            g.uid = p.uid;
            g.members = snap
                .group(p.pgid)
                .iter()
                .map(|m| Member::from_proc(m))
                .collect();
            if let Some(leader) = snap.procs.get(&p.pgid) {
                if let Some(a) = sys::argv(leader.pid) {
                    g.argv_hash = crate::model::argv_hash(&a);
                }
            }
            return true;
        }
    }
    false
}

/// Windows: a task found in its first moments can be recorded under a number
/// its group does not keep (Git's `bin\bash.exe` launcher, seen before the
/// shell it starts has made the console, is a group of its own until then).
/// If nothing is left under the recorded number while something still holds
/// the task's output file, find the group again. Returns whether it changed.
pub fn resolve_again(g: &mut Group, snap: &Snapshot) -> bool {
    if !cfg!(windows) || g.pgid == 0 || g.output.is_empty() || !live_members(g, snap).is_empty() {
        return false;
    }
    let mut again = g.clone();
    again.pgid = 0;
    if resolve(&mut again, snap) && again.pgid != g.pgid {
        *g = again;
        return true;
    }
    false
}

/// The live members of the group, if it is still the group that was
/// registered: some recorded member is alive, or the leader is gone (a
/// leaderless group cannot have been re-created under a reused pid).
///
/// In a leaderless group, a process older than every recorded member is not
/// the group's unless it was recorded: on Windows the group number is a console creator's pid,
/// and once that shell has exited an older console whose creator once had
/// the same pid can take the number (11 Dec: a sub-agent's task that had
/// exited with code 0 was reported as idle and waited on 1m27s later, its
/// processes all ended). A group's own later children are younger than it.
/// The live members of the group's own process group (without expanding
/// descendants in other groups), identity-checked against pid reuse.
fn live_group_members<'a>(g: &Group, snap: &'a Snapshot) -> Vec<&'a sys::ProcInfo> {
    if g.pgid <= 1 {
        return Vec::new();
    }
    let all = snap.group(g.pgid);
    let recorded = |p: &sys::ProcInfo| g.members.iter().any(|m| m.matches(p));
    let recorded_alive = all.iter().any(|p| recorded(p));
    if all.iter().any(|p| p.pid == g.pgid) {
        // A leader under the number: the same group only if a recorded
        // member lives (a reused leader pid is another group).
        return if recorded_alive { all } else { Vec::new() };
    }
    if g.members.is_empty() {
        return Vec::new();
    }
    let oldest = g.members.iter().map(|m| m.start_us).min().unwrap_or(0);
    all.into_iter()
        .filter(|p| p.start_us >= oldest || recorded(p))
        .collect()
}

/// The live members of the group AND its entire descendant process tree
/// (including grandchildren that run in another console/process group and
/// redirect output to their own files), identity-checked against pid reuse.
pub fn live_members<'a>(g: &Group, snap: &'a Snapshot) -> Vec<&'a sys::ProcInfo> {
    let seeds = live_group_members(g, snap);
    if seeds.is_empty() {
        return Vec::new();
    }
    snap.descendants(&seeds)
}

fn entry_parts(e: &str) -> Option<(i32, u64, u64, u64, u64)> {
    let mut it = e.split(':');
    let pid = it.next()?.parse().ok()?;
    let start_us = it.next()?.parse().ok()?;
    let cpu = it.next()?.parse().ok()?;
    let disk = it.next()?.parse().ok()?;
    let id = it
        .next()
        .and_then(|x| x.parse().ok())
        .filter(|&v| v != 0)
        .unwrap_or(start_us);
    Some((pid, start_us, cpu, disk, id))
}

/// Take one sample of the group and update its activity record.
pub fn sample(st: &Store, g: &Group, snap: &Snapshot, now: u64) -> Activity {
    let mut a = Activity::load(st, &g.id);
    if a.gone_at > 0 {
        return a;
    }
    let members = live_members(g, snap);
    if members.is_empty() {
        if g.pgid > 0 || a.sampled_at > 0 {
            a.gone_at = now;
            a.alive.clear();
            let _ = a.save(st);
        }
        return a;
    }
    let first = a.sampled_at == 0;
    let window = now.saturating_sub(a.sampled_at);
    if !first && window < min_window() {
        return a;
    }

    let mut cpu_delta = 0u64;
    let mut disk_delta = 0u64;
    let mut alive = Vec::new();
    let mut outputs: Vec<(String, u64, bool)> = Vec::new();
    let mut written: Vec<(String, u64)> = Vec::new();
    let mut conns = Vec::new();
    let mut listening = Vec::new();
    for p in &members {
        let use_ = sys::usage(p.pid).unwrap_or_default();
        let pid_id = p.identity();
        let prev = a
            .alive
            .iter()
            .filter_map(|e| entry_parts(e))
            .find(|(pid, start, _, _, id)| {
                *pid == p.pid && (*id == pid_id || *start == p.start_us)
            });
        match prev {
            Some((_, _, c, d, _)) => {
                cpu_delta += use_.cpu_ns.saturating_sub(c);
                disk_delta += use_.disk_bytes.saturating_sub(d);
            }
            None if !first => {
                cpu_delta += use_.cpu_ns;
                disk_delta += use_.disk_bytes;
            }
            None => {}
        }
        alive.push(if pid_id != p.start_us {
            format!(
                "{}:{}:{}:{}:{}",
                p.pid, p.start_us, use_.cpu_ns, use_.disk_bytes, pid_id
            )
        } else {
            format!(
                "{}:{}:{}:{}",
                p.pid, p.start_us, use_.cpu_ns, use_.disk_bytes
            )
        });
        if let Some(fds) = sys::fds(p.pid) {
            for o in procs::outputs(&fds) {
                if !outputs.iter().any(|(q, _, _)| *q == o.0) {
                    outputs.push(o);
                }
            }
            // Files it writes itself count as output too (adversarial run,
            // 6 Dec: a logger writing only its own file read idle).
            for (path, size) in procs::written(&fds) {
                if !outputs.iter().any(|(q, _, _)| *q == path)
                    && !written.iter().any(|(q, _)| *q == path)
                {
                    written.push((path, size));
                }
            }
            for f in fds {
                if let Fd::Socket {
                    listen,
                    connected,
                    local_port,
                    remote_port,
                    ..
                } = f
                {
                    if listen {
                        let l = local_port.to_string();
                        if !listening.contains(&l) {
                            listening.push(l);
                        }
                    } else if connected {
                        conns.push(format!("{local_port}-{remote_port}"));
                    }
                }
            }
        }
    }
    conns.sort();
    conns.dedup();

    let size_before = |path: &str| -> Option<u64> {
        a.outputs.iter().find_map(|e| {
            let (p, s) = e.rsplit_once('=')?;
            (p == path).then(|| s.parse().ok()).flatten()
        })
    };
    let output_grew = outputs
        .iter()
        .map(|(p, size, _)| (p, size))
        .chain(written.iter().map(|(p, size)| (p, size)))
        .any(|(p, size)| size_before(p).is_some_and(|b| *size > b));
    let new_conn = conns.iter().any(|c| !a.conns.contains(c));
    let cpu_bp = if window > 0 {
        (cpu_delta as u128 * 10_000 / (window as u128 * 1_000_000_000)) as u64
    } else {
        0
    };
    // A wait's own CPU is its polling (on macOS a `grep; sleep 2` loop costs
    // about 0.85 % of a core in process starts alone), not work: for a wait
    // command, CPU counts only above the wait floor (10 % of a core).
    let is_wait = crate::shell::is_wait_at(&g.command, &g.project);
    let floor = if is_wait {
        WAIT_CPU_FLOOR_BP
    } else {
        CPU_FLOOR_BP
    };
    let cpu_busy = cpu_bp >= floor;
    // Two floors, either of which a sample must clear: the wait's own, and
    // the trickle floor for the length of the window.
    let wait_floor = if is_wait { WAIT_IO_FLOOR_BYTES } else { 0 };
    let trickle_floor = IO_FLOOR_BYTES_PER_SEC.saturating_mul(window);
    let disk_busy = disk_delta > wait_floor && disk_delta > trickle_floor;

    if first {
        a.first_seen = now;
        // The first look may come long after the group started (with no
        // watcher, samples come only with hook calls): the idle clock
        // starts at the last thing known to have happened, not at the look
        // (8 Dec: a task idle for 73 s read "active 2 s ago" as the agent
        // stopped). That is its registration, its newest member's start,
        // or the last write to its output, whichever is latest.
        let started = alive
            .iter()
            .filter_map(|e| entry_parts(e))
            .map(|(_, s, _, _, _)| s / 1_000_000)
            .max()
            .unwrap_or(0);
        let written_at = outputs
            .iter()
            .filter_map(|(p, _, _)| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .max()
            .unwrap_or(0);
        let known = g.registered.max(started).max(written_at).min(now);
        a.last_active = if known == 0 { now } else { known };
        a.last_signal = "start".into();
        a.idle_samples = 0;
    } else {
        let mut signal = if output_grew {
            Some("output")
        } else if cpu_busy {
            Some("cpu")
        } else if disk_busy {
            Some("disk")
        } else if new_conn {
            Some("network")
        } else {
            None
        };
        // A cargo that waits for another cargo's lock is quiet but not idle
        // while the holder works (9 Dec: a build blocked on the build
        // directory's lock was reported idle). Read only when it would
        // otherwise be idle.
        let last = if signal.is_none() {
            last_output(g, &a, 1).pop()
        } else {
            None
        };
        let lock = last.as_deref().and_then(cargo_lock_wait);
        match lock {
            Some(what) => {
                let entries: Vec<String> = lock_holders(g, snap)
                    .iter()
                    .map(|p| {
                        let u = sys::usage(p.pid).unwrap_or_default();
                        format!(
                            "{}:{}:{}:{}:{}",
                            p.pid, p.start_us, u.cpu_ns, u.disk_bytes, p.comm
                        )
                    })
                    .collect();
                let first_notice = a.lock_wait.is_empty();
                if lock_busy(&a.lock_procs, &entries, window, first_notice) {
                    a.lock_active = now;
                    signal = Some(LOCK_SIGNAL);
                }
                a.lock_wait = what;
                a.lock_procs = entries;
            }
            None => {
                a.lock_wait.clear();
                a.lock_procs.clear();
            }
        }
        match signal {
            Some(s) => {
                a.last_active = now;
                a.last_signal = s.into();
                a.idle_samples = 0;
            }
            None => a.idle_samples += 1,
        }
    }
    a.cpu_bp = if first { 0 } else { cpu_bp };
    a.sampled_at = now;
    a.cpu_ns = alive
        .iter()
        .filter_map(|e| entry_parts(e))
        .map(|(_, _, c, _, _)| c)
        .sum();
    a.disk_bytes = alive
        .iter()
        .filter_map(|e| entry_parts(e))
        .map(|(_, _, _, d, _)| d)
        .sum();
    a.alive = alive;
    a.output_unlinked = outputs.iter().any(|(_, _, u)| *u);
    a.outputs = outputs
        .iter()
        .map(|(p, s, _)| format!("{p}={s}"))
        .chain(written.iter().map(|(p, s)| format!("{p}={s}")))
        .collect();
    a.conns = conns;
    a.listening = listening;
    a.orphaned = snap.orphaned(g.pgid);
    a.stopped = members
        .iter()
        .filter(|p| p.stopped)
        .map(|p| p.pid.to_string())
        .collect();
    (a.sleep_until, a.sleep_args) = sleeping(&members);
    let _ = a.save(st);
    a
}

/// When the group's `sleep` ends and its arguments, if a `sleep` and the
/// shells around it are all the group runs (adversarial run 3, 6 Dec: a
/// plain `sleep 900` got "rerun with a time limit"). `(0, "")` otherwise.
fn sleeping(members: &[&sys::ProcInfo]) -> (u64, String) {
    const SHELLS: [&str; 10] = [
        "sh",
        "bash",
        "zsh",
        "dash",
        "ksh",
        "nohup",
        "timeout",
        // Windows: the shells Claude Code starts a call with.
        "cmd",
        "powershell",
        "pwsh",
    ];
    let mut until = 0;
    let mut args = String::new();
    for p in members {
        if p.zombie {
            continue;
        }
        if p.stopped || (p.comm != "sleep" && !SHELLS.contains(&p.comm.as_str())) {
            return (0, String::new());
        }
        if p.comm != "sleep" {
            continue;
        }
        let Some(argv) = sys::argv(p.pid) else {
            return (0, String::new());
        };
        let Some(secs) = crate::shell::sleep_secs(&argv[1.min(argv.len())..]) else {
            return (0, String::new());
        };
        let end = (p.start_us / 1_000_000).saturating_add(secs);
        if end > until {
            until = end;
            args = argv[1.min(argv.len())..].join(" ");
        }
    }
    (until, args)
}

/// The signal recorded when a group waiting on a cargo lock is busy by proxy.
pub const LOCK_SIGNAL: &str = "cargo lock holder busy";

/// What a cargo waits for, from its last output line: `Blocking waiting for
/// file lock on build directory` gives `build directory` (also `package
/// cache`, `artifact directory` and the like). Colour codes are ignored.
pub fn cargo_lock_wait(line: &str) -> Option<String> {
    let mut plain = String::new();
    let mut it = line.chars();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            // An escape sequence: up to its final letter.
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    const SAYS: &str = "Blocking waiting for file lock on ";
    let at = plain.find(SAYS)?;
    let what = plain[at + SAYS.len()..].trim().trim_end_matches('.').trim();
    Some(if what.is_empty() {
        "a file".to_string()
    } else {
        what.to_string()
    })
}

/// The programs that can hold a cargo lock: `cargo` and `rustc`, or the
/// comma-separated names in `VIGIL_CARGO_NAMES` (tests: the cargo running
/// the tests holds a lock of its own).
fn lock_names() -> Vec<String> {
    match std::env::var("VIGIL_CARGO_NAMES") {
        Ok(v) if !v.trim().is_empty() => v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => vec!["cargo".into(), "rustc".into()],
    }
}

/// The user's cargo and rustc processes outside the group, and everything
/// they started (build scripts, linkers, test binaries): what may hold the
/// lock the group waits for, and the work done while holding it.
fn lock_holders<'a>(g: &Group, snap: &'a Snapshot) -> Vec<&'a sys::ProcInfo> {
    let names = lock_names();
    let mut out: Vec<&sys::ProcInfo> = snap
        .mine()
        .filter(|p| p.pgid != g.pgid && names.iter().any(|n| p.comm.eq_ignore_ascii_case(n)))
        .collect();
    let mut i = 0;
    while i < out.len() && out.len() < 512 {
        let parent = out[i];
        let children: Vec<&sys::ProcInfo> = snap
            .mine()
            .filter(|c| {
                c.ppid == parent.pid
                    && c.start_us >= parent.start_us
                    && c.pgid != g.pgid
                    && !out.iter().any(|q| q.pid == c.pid)
            })
            .collect();
        out.extend(children);
        i += 1;
    }
    out.sort_by_key(|p| p.pid);
    out
}

/// Whether the lock's possible holders did work over the window: CPU over
/// the 1 % floor or bytes over the trickle floor, against the last sample's
/// counters (a process new since then counts all it used). When the wait is
/// first noticed there is nothing to compare with, and a holder that exists
/// is given the benefit of the doubt for one sample.
fn lock_busy(before: &[String], now: &[String], window: u64, first_notice: bool) -> bool {
    if now.is_empty() {
        return false;
    }
    if first_notice {
        return true;
    }
    if window == 0 {
        return false;
    }
    let (mut cpu, mut io) = (0u64, 0u64);
    for e in now {
        let Some((pid, start, c, d, _)) = entry_parts(e) else {
            continue;
        };
        match before
            .iter()
            .filter_map(|b| entry_parts(b))
            .find(|(p, s, _, _, _)| *p == pid && *s == start)
        {
            Some((_, _, c0, d0, _)) => {
                cpu += c.saturating_sub(c0);
                io += d.saturating_sub(d0);
            }
            None => {
                cpu += c;
                io += d;
            }
        }
    }
    let cpu_bp = (cpu as u128 * 10_000 / (window as u128 * 1_000_000_000)) as u64;
    cpu_bp >= CPU_FLOOR_BP || io > IO_FLOOR_BYTES_PER_SEC.saturating_mul(window)
}

/// `cargo 4120, rustc 4188` for the evidence: the lock's possible holders by
/// name and pid, at most `n`, and how many more.
pub fn lock_holder_names(a: &Activity, n: usize) -> String {
    let named: Vec<String> = a
        .lock_procs
        .iter()
        .filter_map(|e| {
            let mut it = e.splitn(5, ':');
            let pid = it.next()?;
            let name = it.nth(3)?;
            Some(format!("{name} {pid}"))
        })
        .collect();
    let mut s = named.iter().take(n).cloned().collect::<Vec<_>>().join(", ");
    if named.len() > n {
        s.push_str(&format!(" and {} more", named.len() - n));
    }
    s
}

/// The last `n` lines of the group's output, from its task file or the
/// first output file a member holds.
pub fn last_output(g: &Group, a: &Activity, n: usize) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    if !g.output.is_empty() {
        paths.push(g.output.clone());
    }
    for e in &a.outputs {
        if let Some((p, _)) = e.rsplit_once('=') {
            if !paths.iter().any(|q| q == p) {
                paths.push(p.to_string());
            }
        }
    }
    for p in paths {
        if let Some(lines) = tail(&p, n) {
            if !lines.is_empty() {
                return lines;
            }
        }
    }
    Vec::new()
}

/// How the task's shell exited, from the line Claude Code adds to the end
/// of a task's output file when it does (`[exited with code 0]`): the code.
/// A sub-agent's task gets no notification Vigil can see, so this line is
/// how its end is known while what it started may still run (11 Dec).
pub fn exit_code(g: &Group) -> Option<String> {
    if g.output.is_empty() {
        return None;
    }
    let last = tail(&g.output, 1)?.pop()?;
    let code = last
        .trim()
        .strip_prefix("[exited with code ")?
        .strip_suffix(']')?;
    (!code.is_empty() && code.chars().all(|c| c.is_ascii_digit() || c == '-'))
        .then(|| code.to_string())
}

/// The last `n` non-empty lines of a file, reading at most its last 64 KiB.
pub fn tail(path: &str, n: usize) -> Option<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    if crate::velum::root::is_windows_device_path(path) {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(64 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.chars().take(200).collect())
        .collect();
    let keep = lines.len().saturating_sub(n);
    Some(lines.split_off(keep))
}

/// Bytes moved by `pids` over about a second, from macOS `nettop` (no
/// privileges needed). `None` when it cannot be measured. A process start,
/// so it is used only when a group with open connections is about to be
/// reported idle, never per sample (SPEC.md section 17).
pub fn network_bytes_moved(pids: &[i32]) -> Option<u64> {
    if pids.is_empty() || !std::path::Path::new("/usr/bin/nettop").exists() {
        return None;
    }
    let mut cmd = std::process::Command::new("/usr/bin/nettop");
    cmd.args([
        "-P",
        "-L",
        "2",
        "-s",
        "1",
        "-x",
        "-n",
        "-J",
        "bytes_in,bytes_out",
    ]);
    for p in pids {
        cmd.arg("-p").arg(p.to_string());
    }
    let out = cmd.stderr(std::process::Stdio::null()).output().ok()?;
    parse_nettop(&String::from_utf8_lossy(&out.stdout))
}

/// Total bytes of the last block minus the first, from `nettop -P -L 2`.
pub fn parse_nettop(text: &str) -> Option<u64> {
    let mut blocks: Vec<u64> = Vec::new();
    for line in text.lines() {
        if line.starts_with(",bytes_in") {
            blocks.push(0);
            continue;
        }
        let mut cols = line.split(',');
        let _name = cols.next();
        let a: u64 = cols.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
        let b: u64 = cols.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
        if let Some(last) = blocks.last_mut() {
            *last += a + b;
        }
    }
    match blocks.as_slice() {
        [first, .., last] => Some(last.saturating_sub(*first)),
        _ => None,
    }
}

/// Before an idle group with open connections is reported: did it move
/// bytes on them just now? If so, record network activity.
pub fn network_active(st: &Store, a: &mut Activity, now: u64) -> bool {
    if a.conns.is_empty() {
        return false;
    }
    let pids: Vec<i32> = a
        .alive
        .iter()
        .filter_map(|e| entry_parts(e))
        .map(|(pid, _, _, _, _)| pid)
        .collect();
    if network_bytes_moved(&pids).is_some_and(|n| n > 0) {
        a.last_active = now;
        a.last_signal = "network".into();
        a.idle_samples = 0;
        let _ = a.save(st);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    // Windows, 11 Dec: once a task's shell had exited, an older console
    // whose creator once had the same pid took the group number, and its
    // processes were counted as the task's.
    #[test]
    fn an_older_process_under_the_number_is_not_a_member() {
        use crate::model::{Group, Member};
        use crate::procs::Snapshot;
        let p = |pid: i32, start_us: u64| crate::sys::ProcInfo {
            pid,
            ppid: 1,
            pgid: 500,
            uid: 7,
            start_us,
            start_id: start_us,
            comm: "x".into(),
            zombie: false,
            stopped: false,
        };
        let g = Group {
            pgid: 500,
            members: vec![Member {
                pid: 600,
                start_us: 2_000,
                start_id: 0,
            }],
            ..Group::default()
        };
        let older = Snapshot {
            procs: [(700, p(700, 1_000))].into_iter().collect(),
            uid: 7,
        };
        assert!(super::live_members(&g, &older).is_empty());
        let child = Snapshot {
            procs: [(700, p(700, 1_000)), (800, p(800, 3_000))]
                .into_iter()
                .collect(),
            uid: 7,
        };
        let live: Vec<i32> = super::live_members(&g, &child)
            .iter()
            .map(|p| p.pid)
            .collect();
        assert_eq!(live, [800]);
    }

    #[test]
    fn reads_nettop() {
        let t = ",bytes_in,bytes_out,\ncurl.1,1000,10,\n,bytes_in,bytes_out,\ncurl.1,1500,10,\n";
        assert_eq!(super::parse_nettop(t), Some(500));
        assert_eq!(super::parse_nettop(",bytes_in,bytes_out,\n"), None);
    }

    #[test]
    fn reads_cargo_lock_waits() {
        use super::cargo_lock_wait as w;
        assert_eq!(
            w("    Blocking waiting for file lock on build directory").as_deref(),
            Some("build directory")
        );
        assert_eq!(
            w("\u{1b}[1m\u{1b}[36m    Blocking\u{1b}[0m waiting for file lock on package cache")
                .as_deref(),
            Some("package cache")
        );
        assert_eq!(
            w("Blocking waiting for file lock on artifact directory.").as_deref(),
            Some("artifact directory")
        );
        assert_eq!(w("   Compiling vigil v0.1.0"), None);
        assert_eq!(w("waiting for file lock"), None);
    }

    #[test]
    fn a_lock_holder_is_busy_by_its_work() {
        use super::lock_busy;
        let e = |pid: i32, cpu: u64, io: u64| format!("{pid}:7:{cpu}:{io}:cargo");
        // Nobody can hold it: never busy, first notice or not.
        assert!(!lock_busy(&[], &[], 30, true));
        // A holder seen for the first time: given one sample.
        assert!(lock_busy(&[], &[e(1, 0, 0)], 30, true));
        // Against the last sample: a second of CPU in 30 s is over 1 %.
        let before = [e(1, 5_000_000_000, 0)];
        assert!(lock_busy(&before, &[e(1, 6_000_000_000, 0)], 30, false));
        assert!(!lock_busy(&before, &[e(1, 5_000_000_000, 0)], 30, false));
        // A child started since (a rustc) counts all it used.
        assert!(lock_busy(
            &before,
            &[e(1, 5_000_000_000, 0), e(2, 900_000_000, 0)],
            30,
            false
        ));
        // Bytes over the trickle floor count too.
        assert!(lock_busy(
            &before,
            &[e(1, 5_000_000_000, 1 << 20)],
            30,
            false
        ));
    }

    #[test]
    fn unsafe_pgid_rejects_host_agents_vigil_and_own_group() {
        use crate::procs::Snapshot;
        let mk = |pid: i32, pgid: i32, comm: &str| crate::sys::ProcInfo {
            pid,
            ppid: 1,
            pgid,
            uid: 7,
            start_us: 1_000,
            start_id: 1_000,
            comm: comm.into(),
            zombie: false,
            stopped: false,
        };
        let snap = Snapshot {
            procs: [
                (10, mk(10, 100, "antigravity-cli")),
                (11, mk(11, 100, "cmd")),
                (20, mk(20, 200, "claude")),
                (21, mk(21, 200, "sh")),
                (30, mk(30, 300, "vigil-mcp")),
                (31, mk(31, 300, "node")),
                (40, mk(40, 400, "cargo")),
                (50, mk(50, 500, "python")),
            ]
            .into_iter()
            .collect(),
            uid: 7,
        };
        assert!(super::is_unsafe_pgid(100, &snap, 99, 400)); // shared AGY console
        assert!(super::is_unsafe_pgid(200, &snap, 99, 400)); // shared Claude console
        assert!(super::is_unsafe_pgid(300, &snap, 99, 400)); // shared vigil-mcp console
        assert!(super::is_unsafe_pgid(400, &snap, 99, 400)); // Vigil's own pgid
        assert!(!super::is_unsafe_pgid(500, &snap, 99, 400)); // isolated task pgid
    }
}
