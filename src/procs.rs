//! One snapshot of the process table, and what Vigil knows about Claude
//! Code's processes (investigation: "How to see the pair").

use crate::sys::{self, Fd, ProcInfo};
use std::collections::HashMap;

/// Every process of this user, read once.
pub struct Snapshot {
    pub procs: HashMap<i32, ProcInfo>,
    pub uid: u32,
}

impl Snapshot {
    pub fn take() -> std::io::Result<Snapshot> {
        let uid = sys::my_uid();
        let mut procs = HashMap::new();
        for pid in sys::all_pids()? {
            if let Some(p) = sys::info(pid) {
                procs.insert(pid, p);
            }
        }
        Ok(Snapshot { procs, uid })
    }

    /// Processes of this user in process group `pgid`, zombies left out.
    pub fn group(&self, pgid: i32) -> Vec<&ProcInfo> {
        let mut v: Vec<&ProcInfo> = self
            .procs
            .values()
            .filter(|p| p.pgid == pgid && p.uid == self.uid && !p.zombie)
            .collect();
        v.sort_by_key(|p| p.pid);
        v
    }

    pub fn mine(&self) -> impl Iterator<Item = &ProcInfo> {
        self.procs
            .values()
            .filter(move |p| p.uid == self.uid && !p.zombie)
    }

    /// The pid's ancestors, nearest first, ending before pid 1.
    pub fn ancestors(&self, pid: i32) -> Vec<&ProcInfo> {
        let mut out = Vec::new();
        let mut cur = self.procs.get(&pid).map(|p| p.ppid);
        while let Some(pp) = cur {
            if pp <= 1 || out.len() > 64 {
                break;
            }
            match self.procs.get(&pp) {
                Some(p) => {
                    out.push(p);
                    cur = Some(p.ppid);
                }
                None => break,
            }
        }
        out
    }

    /// True when every process of the group has left its starting tree:
    /// the parent of each member is launchd/init or another member.
    pub fn orphaned(&self, pgid: i32) -> bool {
        let g = self.group(pgid);
        !g.is_empty()
            && g.iter()
                .all(|p| p.ppid <= 1 || g.iter().any(|q| q.pid == p.ppid))
    }

    /// `seeds` plus every live descendant of theirs (and any sub-group a
    /// descendant leads), capped at `MAX_TREE_PROCS` to bound work.
    pub fn descendants<'a>(&'a self, seeds: &[&'a ProcInfo]) -> Vec<&'a ProcInfo> {
        if seeds.is_empty() {
            return Vec::new();
        }
        let mut children: HashMap<i32, Vec<&ProcInfo>> = HashMap::new();
        for p in self.mine() {
            if p.ppid > 1 {
                children.entry(p.ppid).or_default().push(p);
            }
        }
        let mut seen = std::collections::HashSet::with_capacity(seeds.len() * 2);
        let mut out: Vec<&ProcInfo> = Vec::with_capacity(seeds.len() * 2);
        for &p in seeds {
            if seen.insert(p.pid) {
                out.push(p);
            }
        }
        let mut i = 0;
        while i < out.len() && out.len() < MAX_TREE_PROCS {
            let parent = out[i];
            if let Some(kids) = children.get(&parent.pid) {
                for &c in kids {
                    if c.start_us >= parent.start_us && seen.insert(c.pid) {
                        out.push(c);
                        if out.len() >= MAX_TREE_PROCS {
                            break;
                        }
                    }
                }
            }
            if out.len() < MAX_TREE_PROCS && parent.pgid > 1 && parent.pgid == parent.pid {
                for m in self.group(parent.pgid) {
                    if m.start_us >= parent.start_us && seen.insert(m.pid) {
                        out.push(m);
                        if out.len() >= MAX_TREE_PROCS {
                            break;
                        }
                    }
                }
            }
            i += 1;
        }
        out.sort_by_key(|p| p.pid);
        out
    }
}

/// Cap on the number of processes walked in one descendant tree.
pub const MAX_TREE_PROCS: usize = 512;

/// A Claude Code process: its executable lives under `.../claude/versions/`
/// or it runs as `claude` (`claude.exe` on Windows, where the program name
/// is kept without `.exe`).
pub fn is_claude(p: &ProcInfo) -> bool {
    if p.comm == "claude" || (cfg!(windows) && p.comm.eq_ignore_ascii_case("claude")) {
        return true;
    }
    match sys::argv(p.pid) {
        Some(a) => a.first().is_some_and(|a0| {
            let a0 = if cfg!(windows) {
                a0.replace('\\', "/").to_ascii_lowercase()
            } else {
                a0.clone()
            };
            a0 == "claude"
                || a0.ends_with("/claude")
                || a0.contains("/claude/versions/")
                || (cfg!(windows) && a0.ends_with("/claude.exe"))
        }),
        None => false,
    }
}

/// An Antigravity (AGY) host process: runs as `agy`, `antigravity`,
/// `antigravity-cli`, or `antigravity-server` (without `.exe` on Windows).
pub fn is_agy(p: &ProcInfo) -> bool {
    let comm = p.comm.to_ascii_lowercase();
    let stem = comm.strip_suffix(".exe").unwrap_or(&comm);
    if matches!(
        stem,
        "agy" | "antigravity" | "antigravity-cli" | "antigravity-server"
    ) {
        return true;
    }
    match sys::argv(p.pid) {
        Some(a) => a.first().is_some_and(|a0| {
            let norm = a0.replace('\\', "/").to_ascii_lowercase();
            let base = norm.rsplit('/').next().unwrap_or(&norm);
            let a_stem = base.strip_suffix(".exe").unwrap_or(base);
            matches!(
                a_stem,
                "agy" | "antigravity" | "antigravity-cli" | "antigravity-server"
            ) || norm.contains("/agy/bin/")
                || norm.contains("/antigravity-cli/")
        }),
        None => false,
    }
}

/// Any recognized coding-assistant host process (Claude Code or Antigravity).
/// Protected from kills and excluded from `vigil scan` attribution.
pub fn is_host_agent(p: &ProcInfo) -> bool {
    is_claude(p) || is_agy(p)
}

/// A Vigil CLI or MCP server process (`vigil`, `vigil-mcp`, `vigil_mcp`, with or
/// without `.exe`). Protected from `vigil kill` and excluded from `resolve_by_command`.
pub fn is_vigil(p: &ProcInfo) -> bool {
    let comm = p.comm.to_ascii_lowercase();
    let stem = comm.strip_suffix(".exe").unwrap_or(&comm);
    if matches!(stem, "vigil" | "vigil-mcp" | "vigil_mcp") {
        return true;
    }
    match sys::argv(p.pid) {
        Some(a) => a.first().is_some_and(|a0| {
            let norm = a0.replace('\\', "/").to_ascii_lowercase();
            let base = norm.rsplit('/').next().unwrap_or(&norm);
            let a_stem = base.strip_suffix(".exe").unwrap_or(base);
            matches!(a_stem, "vigil" | "vigil-mcp" | "vigil_mcp")
        }),
        None => false,
    }
}

/// The parts of a Claude Code task output path:
/// `<tmp>/claude-<uid>/<project-slug>/<session>/tasks/<task>.output`
/// (on Windows `<tmp>\claude\<project-id>\<session>\tasks\<task>.output`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPath {
    pub project_slug: String,
    pub session: String,
    pub task: String,
}

pub fn task_path(path: &str) -> Option<TaskPath> {
    let unix;
    let path = if cfg!(windows) {
        unix = path.replace('\\', "/");
        unix.as_str()
    } else {
        path
    };
    let rest = path.strip_suffix(".output")?;
    let mut parts: Vec<&str> = rest.rsplitn(4, '/').collect();
    if parts.len() < 4 {
        return None;
    }
    parts.reverse();
    // parts: [prefix-with-slug, session, "tasks", task]
    let (prefix, session, tasks, task) = (parts[0], parts[1], parts[2], parts[3]);
    if tasks != "tasks" || task.is_empty() || session.is_empty() {
        return None;
    }
    let slug = prefix.rsplit('/').next().unwrap_or("");
    let above = prefix.rsplit('/').nth(1).unwrap_or("");
    let windows_form = cfg!(windows) && above.eq_ignore_ascii_case("claude");
    if !above.starts_with("claude-") && !windows_form {
        return None;
    }
    Some(TaskPath {
        project_slug: slug.to_string(),
        session: session.to_string(),
        task: task.to_string(),
    })
}

/// The regular files a process has at fd 1 and 2.
pub fn outputs(fds: &[Fd]) -> Vec<(String, u64, bool)> {
    let mut v = Vec::new();
    for f in fds {
        if let Fd::File {
            fd,
            path,
            size,
            unlinked,
            ..
        } = f
        {
            if (*fd == 1 || *fd == 2) && !v.iter().any(|(p, _, _): &(String, u64, bool)| p == path)
            {
                v.push((path.clone(), *size, *unlinked));
            }
        }
    }
    v
}

/// Regular, still-linked files a process has confirmed open FOR WRITING at fd 1
/// or 2 (stdout/stderr). Used by `kill` so kill notices only ever append to a
/// file a live member actually holds open for writing.
pub fn writable_outputs(fds: &[Fd]) -> Vec<String> {
    let mut v = Vec::new();
    for f in fds {
        if let Fd::File {
            fd,
            path,
            write,
            unlinked,
            ..
        } = f
        {
            if (*fd == 1 || *fd == 2) && *write && !*unlinked && !v.contains(path) {
                v.push(path.clone());
            }
        }
    }
    v
}

/// Regular files a process has open for writing at any fd (a log it keeps
/// itself, not only fd 1 and 2), as (path, size). Device files are left out.
pub fn written(fds: &[Fd]) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = Vec::new();
    for f in fds {
        if let Fd::File {
            path, size, write, ..
        } = f
        {
            if *write
                && crate::paths::is_abs(path)
                && !path.starts_with("/dev/")
                && !v.iter().any(|(p, _)| p == path)
            {
                v.push((path.clone(), *size));
            }
        }
    }
    v
}

/// Processes of this user that hold `path` open, and whether for writing.
#[cfg(not(windows))]
pub fn holders(snap: &Snapshot, path: &str) -> Vec<(i32, bool)> {
    holders_where(snap, |fp| fp == path)
}

/// Processes that hold `path` open, and whether for writing. Windows keeps
/// the list per file, so no process's handles are walked to find them.
#[cfg(windows)]
pub fn holders(_snap: &Snapshot, path: &str) -> Vec<(i32, bool)> {
    sys::file_holders(path)
}

/// Files looked at under a folder for their holders (Windows).
#[cfg(windows)]
const HOLDER_FILES: usize = 2000;

/// Processes that hold a file under the folder `dir` open, and whether for
/// writing: each file is asked for its holders, up to `HOLDER_FILES` files
/// and a short time cap so `list`/`stale` stay bounded.
#[cfg(windows)]
pub fn holders_under(_snap: &Snapshot, dir: &str) -> Vec<(i32, bool)> {
    let mut v = Vec::new();
    let mut todo = vec![std::path::PathBuf::from(dir)];
    let mut seen = 0usize;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while let Some(d) = todo.pop() {
        if std::time::Instant::now() >= deadline {
            return v;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            if std::time::Instant::now() >= deadline {
                return v;
            }
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                todo.push(e.path());
            } else if t.is_file() {
                seen += 1;
                if seen > HOLDER_FILES {
                    return v;
                }
                v.extend(sys::file_holders(&e.path().to_string_lossy()));
            }
        }
    }
    v
}

/// Processes of this user that hold a file under the folder `dir` open, and
/// whether for writing (a `grep -r` wait reads a folder; its writers open
/// the files inside it).
#[cfg(not(windows))]
pub fn holders_under(snap: &Snapshot, dir: &str) -> Vec<(i32, bool)> {
    let prefix = format!("{}/", dir.trim_end_matches('/'));
    holders_where(snap, |fp| fp.starts_with(&prefix))
}

#[cfg(not(windows))]
fn holders_where(snap: &Snapshot, want: impl Fn(&str) -> bool) -> Vec<(i32, bool)> {
    let mut v = Vec::new();
    for p in snap.mine() {
        if let Some(fds) = sys::fds(p.pid) {
            for f in fds {
                if let Fd::File {
                    path: fp, write, ..
                } = f
                {
                    if want(&fp) {
                        v.push((p.pid, write));
                    }
                }
            }
        }
    }
    v
}

/// Whether a process still runs the program file now at its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exe {
    Current,
    /// Another file has its name now (a reinstall).
    Replaced,
    /// Its file was deleted and nothing has its name.
    Deleted,
    /// Not known: the process is gone, or the platform does not say.
    Unknown,
}

pub fn exe(pid: i32) -> Exe {
    let Some(p) = sys::program(pid) else {
        return Exe::Unknown;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(&p.path) {
            Ok(m) if (m.dev(), m.ino()) == (p.dev, p.ino) => Exe::Current,
            Ok(_) => Exe::Replaced,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && p.links == 0 => Exe::Deleted,
            Err(_) => Exe::Unknown,
        }
    }
    #[cfg(windows)]
    {
        // A running program's file cannot be deleted here, only renamed
        // away. With another file at its name it was replaced; with none
        // (the file or its folder was renamed) nothing is claimed.
        match sys::file_id(&p.path) {
            Some((dev, ino, _)) if (dev, ino) == (p.dev, p.ino) => Exe::Current,
            Some(_) => Exe::Replaced,
            None => Exe::Unknown,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = p;
        Exe::Unknown
    }
}

/// A running Vigil process (a watcher or an MCP server) whose program file
/// was replaced or deleted since it started: it keeps the build it started
/// with until it is restarted, while hooks already run the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldBuild {
    pub pid: i32,
    pub command: String,
    /// Seconds since the process started.
    pub running_secs: u64,
    /// `Exe::Replaced` or `Exe::Deleted`.
    pub exe: Exe,
}

/// Vigil processes of this user running an older build than the one now
/// on disk. This process is left out.
pub fn old_builds(snap: &Snapshot, now_us: u64) -> Vec<OldBuild> {
    let me = std::process::id() as i32;
    let mut v: Vec<OldBuild> = snap
        .mine()
        .filter(|p| p.pid != me && (p.comm == "vigil" || p.comm == "vigil-mcp"))
        .filter_map(|p| {
            let e = exe(p.pid);
            if !matches!(e, Exe::Replaced | Exe::Deleted) {
                return None;
            }
            let command = sys::argv(p.pid)
                .map(|a| a.join(" "))
                .unwrap_or_else(|| p.comm.clone());
            Some(OldBuild {
                pid: p.pid,
                command,
                running_secs: if p.start_us == 0 {
                    0
                } else {
                    now_us.saturating_sub(p.start_us) / 1_000_000
                },
                exe: e,
            })
        })
        .collect();
    v.sort_by_key(|o| o.pid);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_task_paths() {
        let p = "/private/tmp/claude-501/-Users-me-x/21c6e53d-e488/tasks/b3zro7rjq.output";
        assert_eq!(
            task_path(p),
            Some(TaskPath {
                project_slug: "-Users-me-x".into(),
                session: "21c6e53d-e488".into(),
                task: "b3zro7rjq".into()
            })
        );
        assert_eq!(task_path("/tmp/x/tasks/a.output"), None);
        assert_eq!(task_path("/tmp/claude-501/p/s/other/a.output"), None);
        assert_eq!(task_path("/tmp/claude-501/p/s/tasks/a.log"), None);
        if cfg!(windows) {
            let p = r"C:\Users\me\AppData\Local\Temp\claude\19ae47528355d7ea\4ddf5681-e80f\tasks\bjyc7bwmg.output";
            assert_eq!(
                task_path(p),
                Some(TaskPath {
                    project_slug: "19ae47528355d7ea".into(),
                    session: "4ddf5681-e80f".into(),
                    task: "bjyc7bwmg".into()
                })
            );
        }
    }

    #[test]
    fn descendants_walks_children_grandchildren_and_subgroups() {
        let p = |pid: i32, ppid: i32, pgid: i32, start_us: u64| ProcInfo {
            pid,
            ppid,
            pgid,
            uid: 7,
            start_us,
            start_id: start_us,
            comm: format!("p{pid}"),
            zombie: false,
            stopped: false,
        };
        let snap = Snapshot {
            procs: [
                (100, p(100, 1, 100, 1_000)),
                (200, p(200, 100, 200, 2_000)),
                (300, p(300, 200, 300, 3_000)),
                (400, p(400, 300, 300, 4_000)),
                (250, p(250, 1, 200, 2_500)),
                (500, p(500, 100, 500, 500)),
                (900, p(900, 1, 900, 5_000)),
            ]
            .into_iter()
            .collect(),
            uid: 7,
        };
        let seed = [snap.procs.get(&100).unwrap()];
        let pids: Vec<i32> = snap.descendants(&seed).iter().map(|x| x.pid).collect();
        assert_eq!(pids, vec![100, 200, 250, 300, 400]);
    }
}
