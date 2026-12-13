//! `vigil ready [--json]`: whether Vigil can answer here, for a host
//! (Mem-Harness) to report without knowing Vigil's insides. The line has the
//! shape every Mem-Harness backend prints: tool, version, ready, state,
//! summary, fix.

use crate::json::Value;
use crate::model::{Activity, Group, Session};
use crate::store::Store;

pub fn report(st: &Store) -> Value {
    let procs = crate::procs::Snapshot::take();
    let writable = std::fs::create_dir_all(&st.root).is_ok()
        && crate::store::write_atomic(&st.root.join(".ready"), b"ok").is_ok();
    let _ = std::fs::remove_file(st.root.join(".ready"));
    let (ready, state, summary, fix) = match (&procs, writable) {
        (Err(e), _) => (
            false,
            "unsupported",
            format!("cannot read processes on this system: {e}"),
            Value::str(
                "Vigil reads processes on macOS, Linux and 64-bit Windows (SPEC.md section 14)",
            ),
        ),
        (Ok(_), false) => (
            false,
            "no-store",
            format!("cannot write the state folder {}", st.root.display()),
            Value::str("set VIGIL_STATE_DIR to a writable folder"),
        ),
        (Ok(snap), true) => {
            let old = crate::ops::old_build_notes(snap).len();
            let groups = Group::all(st);
            let live = groups
                .iter()
                .filter(|g| g.kind == "shell" && Activity::load(st, &g.id).gone_at == 0)
                .count();
            let sessions = Session::all(st).iter().filter(|s| s.ended == 0).count();
            (
                true,
                "ready",
                format!(
                    "{live} process group{} watched, {sessions} live session{} seen by the hooks{}",
                    if live == 1 { "" } else { "s" },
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
            )
        }
    };
    Value::obj(vec![
        ("tool", Value::str("vigil")),
        ("version", Value::str(env!("CARGO_PKG_VERSION"))),
        ("ready", Value::Bool(ready)),
        ("state", Value::str(state)),
        ("summary", Value::String(summary)),
        ("fix", fix),
    ])
}
