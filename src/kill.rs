//! Kill a group on the main agent's request (SPEC.md section 7): check
//! identity, announce in its output, TERM then KILL the process group, and
//! prove it is gone. Never silent, never a guess.

use crate::activity;
use crate::evidence;
use crate::model::{Activity, Decision, Group};
use crate::procs::{self, Snapshot};
use crate::store::{self, Store};
use crate::sys;
use std::io::Write;
use std::time::Duration;

pub struct Request<'a> {
    pub id: &'a str,
    /// Who asked: `main`, an agent id, `user`, or `rule: ...`.
    pub by: &'a str,
    pub reason: &'a str,
    /// Allow killing a group no session owns.
    pub unowned: bool,
}

#[derive(Debug)]
pub struct Report {
    pub id: String,
    pub killed: Vec<i32>,
    pub survivors: Vec<i32>,
    pub text: String,
}

/// `2026-12-06 13:08:00Z` for a Unix time.
pub fn utc(t: u64) -> String {
    let days = (t / 86400) as i64;
    let rem = t % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `on main's request`, or `by Vigil's rule (session ended 64 min ago)`.
fn who(by: &str) -> String {
    match by.strip_prefix("rule: ") {
        Some(r) => format!("by Vigil's rule ({r})"),
        None => format!("on {by}'s request"),
    }
}

fn refuse(id: &str, why: String) -> Result<Report, String> {
    Err(format!("vigil: not killed {id}: {why}"))
}

/// True if `meta` is a symlink or (on Windows) a reparse point (junction/symlink).
pub(crate) fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// True if any path segment names `.git` or `.sigillum` (case-insensitive,
/// stripping NTFS trailing dots and spaces so `.git.` / `.SIGILLUM ` are caught).
pub(crate) fn has_protected_segment(path: &str) -> bool {
    let stripped = crate::root::strip_verbatim(path);
    stripped.split(['\\', '/']).any(|raw| {
        let seg = raw
            .split(':')
            .next()
            .unwrap_or(raw)
            .trim_end_matches(['.', ' ']);
        seg.eq_ignore_ascii_case(".git") || seg.eq_ignore_ascii_case(".sigillum")
    })
}

/// Validate that `path` is a safe regular file target for appending a kill
/// notice: rejects empty/NUL paths, Windows device paths, NTFS ADS, `.git` and
/// `.sigillum` path segments, symlinks/reparse points on the leaf OR any
/// ancestor, and non-regular files.
pub fn safe_kill_notice_target(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    if crate::velum::root::is_windows_device_path(trimmed)
        || crate::root::has_ntfs_ads(trimmed)
        || has_protected_segment(trimmed)
    {
        return false;
    }
    let p = std::path::Path::new(trimmed);
    let Ok(leaf_meta) = std::fs::symlink_metadata(p) else {
        return false;
    };
    if is_symlink_or_reparse(&leaf_meta) || !leaf_meta.file_type().is_file() {
        return false;
    }
    for anc in p.ancestors().skip(1) {
        if anc.as_os_str().is_empty() {
            continue;
        }
        #[cfg(target_os = "macos")]
        if matches!(anc.to_str(), Some("/tmp" | "/var" | "/etc")) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(anc) else {
            return false;
        };
        if is_symlink_or_reparse(&meta) {
            return false;
        }
    }
    true
}

pub fn kill(st: &Store, req: &Request) -> Result<Report, String> {
    let Some(g) = Group::load(st, req.id) else {
        return Err(format!("vigil: no watched group {}", req.id));
    };
    if !g.owned() && !req.unowned {
        return refuse(
            req.id,
            "it is not attributed to any session; pass --unowned (MCP: unowned=true) if you are sure".into(),
        );
    }
    let now = store::now();
    match Decision::load_checked(st, &g.id) {
        Ok(dec) if dec.kept(now) && req.by.starts_with("rule") => {
            return refuse(req.id, "it is kept".into());
        }
        Err(e) if req.by.starts_with("rule") => {
            return refuse(
                req.id,
                format!("corrupt decision record ({e}); refusing automatic kill"),
            );
        }
        _ => {}
    }
    let snap = Snapshot::take().map_err(|e| format!("vigil: cannot read processes: {e}"))?;
    let members: Vec<sys::ProcInfo> = activity::live_members(&g, &snap)
        .into_iter()
        .cloned()
        .collect();
    let mut a = Activity::load(st, &g.id);
    if members.is_empty() && g.pgid > 1 && !snap.group(g.pgid).is_empty() {
        return refuse(
            req.id,
            format!(
                "identity changed: process group {} now holds processes Vigil did not record (pid reuse)",
                g.pgid
            ),
        );
    }
    if members.is_empty() {
        a.gone_at = now;
        let _ = a.save(st);
        return Ok(Report {
            id: g.id.clone(),
            killed: Vec::new(),
            survivors: Vec::new(),
            text: format!("vigil: {} was already gone; nothing signalled", g.id),
        });
    }

    // Identity (section 3).
    let me = std::process::id() as i32;
    let my_pgid = sys::info(me).map(|p| p.pgid).unwrap_or(0);
    if g.pgid == my_pgid {
        return refuse(req.id, "it is Vigil's own process group".into());
    }
    let ancestors = snap.ancestors(me);
    for p in &members {
        if p.uid != snap.uid {
            return refuse(req.id, format!("pid {} belongs to another user", p.pid));
        }
        if p.pid == me
            || ancestors.iter().any(|a| a.pid == p.pid)
            || procs::is_host_agent(p)
            || procs::is_vigil(p)
        {
            return refuse(
                req.id,
                format!("pid {} is a host agent or Vigil process", p.pid),
            );
        }
    }
    if let Some(leader) = members.iter().find(|p| p.pid == g.pgid) {
        let rec = g.members.iter().find(|m| m.pid == leader.pid);
        if let Some(rec) = rec {
            if !rec.matches(leader) {
                return refuse(
                    req.id,
                    format!(
                        "identity changed: pid {} has a different start time",
                        leader.pid
                    ),
                );
            }
        }
        // pid plus start time is the identity; exec keeps both and changes
        // the argv (`sh -c 'exec node server.js'`), so the argv hash is only
        // checked when the leader's start time was not recorded.
        if rec.is_none() && !g.argv_hash.is_empty() {
            if let Some(av) = sys::argv(leader.pid) {
                if crate::model::argv_hash(&av) != g.argv_hash {
                    return refuse(
                        req.id,
                        format!(
                            "identity changed: pid {} runs a different command",
                            leader.pid
                        ),
                    );
                }
            }
        }
    }

    // Announce ONLY in a regular file confirmed open for writing (fd 1 or 2) by
    // a live member process; never trust unvalidated `g.output` on its own.
    let last = activity::last_output(&g, &a, 5);
    let hint = evidence::defang(&evidence::hint(&g, &a, &last).unwrap_or_default());
    let who = who(req.by);
    let unowned = if g.owned() {
        ""
    } else {
        " (not attributed to any session)"
    };
    let safe_reason = evidence::defang(req.reason);
    let safe_purpose = evidence::defang(&g.purpose);
    let line = format!(
        "\n[vigil] killed at {}{} {}: {}.{}\n",
        utc(now),
        unowned,
        who,
        safe_reason,
        if hint.is_empty() {
            String::new()
        } else {
            format!(" Narrower: {hint}.")
        }
    );
    let mut member_outputs: Vec<String> = Vec::new();
    for p in &members {
        if let Some(fds) = sys::fds(p.pid) {
            for path in procs::writable_outputs(&fds) {
                if !member_outputs.iter().any(|q| crate::paths::same(q, &path)) {
                    member_outputs.push(path);
                }
            }
        }
    }
    let mut targets: Vec<String> = Vec::new();
    if !g.output.is_empty() {
        if let Some(confirmed) = member_outputs
            .iter()
            .find(|p| crate::paths::same(p, &g.output))
        {
            targets.push(confirmed.clone());
        }
    }
    for path in member_outputs {
        if !targets.iter().any(|q| crate::paths::same(q, &path)) {
            targets.push(path);
        }
    }
    let mut announced = false;
    if let Some(t) = targets.iter().find(|t| safe_kill_notice_target(t)) {
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(t) {
            if f.metadata().is_ok_and(|m| m.is_file()) {
                announced = f.write_all(line.as_bytes()).is_ok();
            }
        }
    }

    // TERM, 2 s, KILL, prove.
    let pids: Vec<i32> = members.iter().map(|p| p.pid).collect();
    let still = |pids: &[i32]| -> Vec<i32> {
        members
            .iter()
            .filter(|p| pids.contains(&p.pid))
            .filter(|p| sys::info(p.pid).is_some_and(|q| q.identity() == p.identity() && !q.zombie))
            .map(|p| p.pid)
            .collect()
    };
    let signal_tree = |sig: i32| {
        let _ = sys::signal_group(g.pgid, sig);
        let mut sub_pgids = Vec::new();
        for p in &members {
            if p.pgid != g.pgid && p.pgid > 1 {
                if p.pid == p.pgid && !sub_pgids.contains(&p.pgid) {
                    sub_pgids.push(p.pgid);
                } else {
                    let _ = sys::signal(p.pid, sig);
                }
            }
        }
        for pgid in sub_pgids {
            let _ = sys::signal_group(pgid, sig);
        }
    };
    signal_tree(sys::SIGTERM);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut left = still(&pids);
    while !left.is_empty() && std::time::Instant::now() < deadline {
        sys::wait_exits(&left, Duration::from_millis(250));
        left = still(&left);
    }
    if !left.is_empty() {
        signal_tree(sys::SIGKILL);
        for p in &left {
            let _ = sys::signal(*p, sys::SIGKILL);
        }
        sys::wait_exits(&left, Duration::from_secs(1));
        left = still(&left);
    }
    let killed: Vec<i32> = pids.iter().copied().filter(|p| !left.contains(p)).collect();
    if left.is_empty() {
        a.gone_at = store::now();
        let _ = a.save(st);
    }
    let _ = st.with_lock("decisions", &g.id, || {
        if let Ok(mut d) = Decision::load_checked(st, &g.id) {
            d.log
                .push(format!("{} kill by {}: {}", now, req.by, safe_reason));
            let _ = d.save(st);
        }
    });
    let text = if left.is_empty() {
        format!(
            "vigil: killed {} \"{}\" (process group {}, pids {:?}) {}: {}.{}{}",
            g.id,
            safe_purpose,
            g.pgid,
            killed,
            who,
            safe_reason,
            if announced {
                " Announced in its output."
            } else {
                ""
            },
            if hint.is_empty() {
                String::new()
            } else {
                format!(" Narrower: {hint}.")
            }
        )
    } else {
        format!(
            "vigil: KILL FAILED for {}: pids {:?} are still running after TERM and KILL",
            g.id, left
        )
    };
    Ok(Report {
        id: g.id,
        killed,
        survivors: left,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc(1_796_521_505), "2026-12-06 01:45:05Z");
    }
}
