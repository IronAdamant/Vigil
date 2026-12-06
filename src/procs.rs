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
}

/// A Claude Code process: its executable lives under `.../claude/versions/`
/// or it runs as `claude`.
pub fn is_claude(p: &ProcInfo) -> bool {
    if p.comm == "claude" {
        return true;
    }
    match sys::argv(p.pid) {
        Some(a) => a.first().is_some_and(|a0| {
            a0 == "claude" || a0.ends_with("/claude") || a0.contains("/claude/versions/")
        }),
        None => false,
    }
}

/// The parts of a Claude Code task output path:
/// `<tmp>/claude-<uid>/<project-slug>/<session>/tasks/<task>.output`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPath {
    pub project_slug: String,
    pub session: String,
    pub task: String,
}

pub fn task_path(path: &str) -> Option<TaskPath> {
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
    if !above.starts_with("claude-") {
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
                && path.starts_with('/')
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
pub fn holders(snap: &Snapshot, path: &str) -> Vec<(i32, bool)> {
    holders_where(snap, |fp| fp == path)
}

/// Processes of this user that hold a file under the folder `dir` open, and
/// whether for writing (a `grep -r` wait reads a folder; its writers open
/// the files inside it).
pub fn holders_under(snap: &Snapshot, dir: &str) -> Vec<(i32, bool)> {
    let prefix = format!("{}/", dir.trim_end_matches('/'));
    holders_where(snap, |fp| fp.starts_with(&prefix))
}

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
    }
}
