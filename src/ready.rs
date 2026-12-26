//! `vigil ready [--json]`: whether Vigil can answer here, for a host
//! (Mem-Harness) or operator to inspect.
//!
//! Emits the suite-wide unambiguous 5-state `health` enum
//! (`UNINDEXED | INDEXING | READY_EMPTY | READY | ERROR`) alongside Vigil's
//! existing readiness fields (`tool`, `version`, `ready`, `state`, `summary`,
//! `fix`) so an operational-but-empty state store reports `READY_EMPTY` rather
//! than false-green `PASS`.

use crate::detect;
use crate::json::Value;
use crate::model::{Activity, Group, Session, HOST_AGY, HOST_CLAUDE};
use crate::root;
use crate::store::{self, Store};

/// Unambiguous 5-state store/backend readiness enum shared across the suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthState {
    Unindexed,
    Indexing,
    ReadyEmpty,
    Ready,
    Error,
}

impl HealthState {
    pub fn as_str(self) -> &'static str {
        match self {
            HealthState::Unindexed => "UNINDEXED",
            HealthState::Indexing => "INDEXING",
            HealthState::ReadyEmpty => "READY_EMPTY",
            HealthState::Ready => "READY",
            HealthState::Error => "ERROR",
        }
    }
}

/// Default readiness report across all watched groups and live sessions.
pub fn report(st: &Store) -> Value {
    report_with_resolved(st, None)
}

/// Readiness report optionally scoped to a validated `project_root` (refusing
/// `$HOME` and filesystem roots unless `allow_home_root` is true).
pub fn report_for(
    st: &Store,
    project_root: Option<&str>,
    allow_home_root: bool,
) -> Result<Value, String> {
    let resolved = match project_root {
        Some(raw) => Some(root::resolve_project_root(raw, allow_home_root)?),
        None => None,
    };
    Ok(report_with_resolved(st, resolved.as_deref()))
}

/// Scan core state directories for corrupt, unreadable, or non-object JSON
/// files so `vigil ready` never reports false-green on damaged state.
fn scan_corrupt_state(st: &Store) -> Vec<String> {
    let mut corrupt = Vec::new();
    for dir in ["groups", "decisions", "sessions", "activity"] {
        let dir_path = st.root.join(dir);
        let entries = match std::fs::read_dir(&dir_path) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                corrupt.push(format!("{dir} ({e})"));
                continue;
            }
        };
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = fname.strip_suffix(".json") else {
                continue;
            };
            let rel = format!("{dir}/{fname}");
            if store::safe_name(stem) {
                match st.read_checked(dir, stem) {
                    Ok(Some(Value::Object(_))) | Ok(None) => {}
                    Ok(Some(_)) | Err(_) => corrupt.push(rel),
                }
            } else {
                let ok = std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|s| crate::json::parse(&s).ok())
                    .is_some_and(|v| matches!(v, Value::Object(_)));
                if !ok {
                    corrupt.push(rel);
                }
            }
        }
    }
    corrupt.sort();
    corrupt.dedup();
    corrupt
}

fn report_with_resolved(st: &Store, project_root: Option<&str>) -> Value {
    let procs = crate::procs::Snapshot::take();
    let writable = if st.root.exists() {
        st.root.is_dir() && {
            let ok = store::write_atomic(&st.root.join(".ready"), b"ok").is_ok();
            let _ = std::fs::remove_file(st.root.join(".ready"));
            ok
        }
    } else {
        let mut cur = st.root.as_path();
        let mut blocked = false;
        while !cur.exists() {
            match cur.parent() {
                Some(p) if !p.as_os_str().is_empty() => cur = p,
                _ => {
                    blocked = true;
                    break;
                }
            }
        }
        !blocked && cur.is_dir() && {
            let probe = cur.join(format!(".vigil-ready-probe-{}", std::process::id()));
            let ok = store::write_atomic(&probe, b"ok").is_ok();
            let _ = std::fs::remove_file(&probe);
            ok
        }
    };
    let now = store::now();
    let mut corrupt = if writable {
        scan_corrupt_state(st)
    } else {
        Vec::new()
    };
    let mut legatus_recorded = 0usize;
    let mut legatus_active = 0usize;
    let mut legatus_live = 0usize;
    let mut legatus_unsafe: Option<String> = None;
    if let (Ok(snap), true) = (&procs, writable) {
        match crate::legatus_groups::load(project_root, snap) {
            Ok(rep) => {
                if rep.malformed_lines > 0 {
                    corrupt.push("vigil-groups.jsonl".into());
                } else {
                    legatus_recorded = rep.groups.len();
                    legatus_active = rep.active_count();
                    legatus_live = rep.live_count();
                }
            }
            Err(why) => {
                legatus_unsafe = Some(why);
            }
        }
    }

    let (ready, health, state, summary, fix, live_groups, live_sessions, agy_n, claude_n, gen_n) =
        match (&procs, writable) {
            (Err(e), _) => (
                false,
                HealthState::Error,
                "unsupported",
                format!("cannot read processes on this system: {e}"),
                Value::str(
                    "Vigil reads processes on macOS, Linux and 64-bit Windows (SPEC.md section 14)",
                ),
                0usize,
                0usize,
                0usize,
                0usize,
                0usize,
            ),
            (Ok(_), false) => (
                false,
                HealthState::Error,
                "no-store",
                format!("cannot write the state folder {}", st.root.display()),
                Value::str("set VIGIL_STATE_DIR to a writable folder"),
                0usize,
                0usize,
                0usize,
                0usize,
                0usize,
            ),
            (Ok(_), true) if legatus_unsafe.is_some() => (
                false,
                HealthState::Error,
                "unsafe-groups-file",
                legatus_unsafe.unwrap_or_default(),
                Value::str(
                    "point VIGIL_GROUPS_FILE / LEGATUS_DIR at a regular non-symlink file outside .git/.sigillum",
                ),
                0usize,
                0usize,
                0usize,
                0usize,
                0usize,
            ),
            (Ok(_), true) if !corrupt.is_empty() => {
                let listed = if corrupt.len() <= 5 {
                    corrupt.join(", ")
                } else {
                    format!(
                        "{}, and {} more",
                        corrupt[..5].join(", "),
                        corrupt.len() - 5
                    )
                };
                (
                    false,
                    HealthState::Error,
                    "corrupt",
                    format!(
                        "corrupt state file{}: {listed}",
                        if corrupt.len() == 1 { "" } else { "s" }
                    ),
                    Value::str(
                        "inspect or remove the corrupt JSON state files under VIGIL_STATE_DIR",
                    ),
                    0usize,
                    0usize,
                    0usize,
                    0usize,
                    0usize,
                )
            }
            (Ok(snap), true) => {
                let old = crate::ops::old_build_notes(snap).len();
                let groups = Group::all(st);
                let live = groups
                    .iter()
                    .filter(|g| {
                        g.kind == "shell"
                            && Activity::load(st, &g.id).gone_at == 0
                            && project_root.is_none_or(|root| detect::group_in_project(st, g, root))
                    })
                    .count();
                let mut agy_n = 0usize;
                let mut claude_n = 0usize;
                let mut gen_n = 0usize;
                for s in Session::all(st) {
                    if s.ended > 0 || !detect::session_alive(st, &s.id, now) {
                        continue;
                    }
                    if let Some(root) = project_root {
                        if !detect::path_in_project(&s.project, root) {
                            continue;
                        }
                    }
                    match s.effective_host() {
                        HOST_AGY => agy_n += 1,
                        HOST_CLAUDE => claude_n += 1,
                        _ => gen_n += 1,
                    }
                }
                let sessions = agy_n + claude_n + gen_n;
                let total_live = live + legatus_live;
                let health = if total_live == 0 && sessions == 0 && legatus_recorded == 0 {
                    HealthState::ReadyEmpty
                } else {
                    HealthState::Ready
                };
                let legatus_note = if legatus_recorded > 0 {
                    format!(
                        ", {legatus_recorded} Legatus group{} recorded ({legatus_active} active)",
                        if legatus_recorded == 1 { "" } else { "s" }
                    )
                } else {
                    String::new()
                };
                (
                    true,
                    health,
                    "ready",
                    format!(
                        "{total_live} process group{} watched, {sessions} live session{} seen by the hooks{legatus_note}{}",
                        if total_live == 1 { "" } else { "s" },
                        if sessions == 1 { "" } else { "s" },
                        match old {
                            0 => String::new(),
                            1 => "; 1 Vigil process runs an older build (vigil list says which)".into(),
                            n => format!(
                                "; {n} Vigil processes run an older build (vigil list says which)"
                            ),
                        }
                    ),
                    Value::Null,
                    total_live,
                    sessions,
                    agy_n,
                    claude_n,
                    gen_n,
                )
            }
        };

    let mut fields = vec![
        ("tool", Value::str("vigil")),
        ("version", Value::str(env!("CARGO_PKG_VERSION"))),
        ("ready", Value::Bool(ready)),
        ("health", Value::str(health.as_str())),
        ("state", Value::str(state)),
        ("live_groups", Value::uint(live_groups as u64)),
        ("live_sessions", Value::uint(live_sessions as u64)),
        (
            "legatus_recorded_groups",
            Value::uint(legatus_recorded as u64),
        ),
        ("legatus_active_groups", Value::uint(legatus_active as u64)),
        (
            "sessions_by_host",
            Value::obj(vec![
                ("agy", Value::uint(agy_n as u64)),
                ("claude", Value::uint(claude_n as u64)),
                ("generic", Value::uint(gen_n as u64)),
            ]),
        ),
        ("summary", Value::String(summary)),
        ("fix", fix),
    ];
    if !corrupt.is_empty() {
        fields.push(("corrupt_files", store::str_array(&corrupt)));
    }
    if let Some(root) = project_root {
        fields.push(("project_root", Value::str(root)));
    }
    Value::obj(fields)
}

#[cfg(test)]
mod tests {
    use super::HealthState;

    #[test]
    fn health_state_serializes_all_five_canonical_names() {
        assert_eq!(HealthState::Unindexed.as_str(), "UNINDEXED");
        assert_eq!(HealthState::Indexing.as_str(), "INDEXING");
        assert_eq!(HealthState::ReadyEmpty.as_str(), "READY_EMPTY");
        assert_eq!(HealthState::Ready.as_str(), "READY");
        assert_eq!(HealthState::Error.as_str(), "ERROR");
    }
}
