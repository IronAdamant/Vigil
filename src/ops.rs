//! The operations the CLI and the MCP tools share (SPEC.md sections 6 and
//! 11): `list` here, `stale`/`show` in [`crate::ops_stale`], and decisions in
//! [`crate::ops_decide`]. Each returns text for a person and compact-by-default
//! JSON for `--json` and MCP.

use crate::activity;
use crate::compact::{self, COMPACT_MAX_BYTES, COMPACT_TEXT_MAX_BYTES};
use crate::detect;
use crate::evidence;
use crate::json::Value;
use crate::model::{elapsed_secs, fmt_duration, parse_duration, Activity, Decision, Group};
use crate::procs::Snapshot;
use crate::root;
use crate::shell;
use crate::store::{self, str_array, Store};

pub use crate::ops_decide::{
    expect, expect_for, keep, keep_for, kill, kill_for, release, release_for, snooze, snooze_for,
};
pub use crate::ops_stale::{show, show_with, stale, stale_with};

/// Text and JSON for one answer.
pub struct Answer {
    pub text: String,
    pub json: Value,
}

/// Shared query options implementing the standalone conventions: optional
/// `project_root` (refusing `$HOME`/roots unless `allow_home_root`), optional
/// `session` scope, and compact-by-default output (`verbose: false`).
#[derive(Debug, Clone, Default)]
pub struct QueryOpts<'a> {
    pub session: Option<&'a str>,
    pub project_root: Option<&'a str>,
    pub allow_home_root: bool,
    pub verbose: bool,
}

/// Who is deciding when the caller does not say: the main agent inside
/// Claude Code or Antigravity (AGY), otherwise the user at a terminal.
pub fn default_by() -> String {
    let is_agent = ["CLAUDECODE", "ANTIGRAVITY_AGENT"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    if is_agent {
        "main".into()
    } else {
        "user".into()
    }
}

pub(crate) fn sample(
    st: &Store,
    session: Option<&str>,
    project_root: Option<&str>,
    now: u64,
) -> Result<Snapshot, String> {
    detect::sample_for_scope(st, session, project_root, now)
        .map_err(|e| format!("vigil: cannot read processes: {e}"))
}

pub(crate) fn owner(g: &Group) -> String {
    crate::model::agent_label(&g.agent_type, &g.agent)
}

pub(crate) fn resolve_opt_root(opts: &QueryOpts<'_>) -> Result<Option<String>, String> {
    match opts.project_root {
        Some(raw) => Ok(Some(root::resolve_project_root(raw, opts.allow_home_root)?)),
        None => Ok(None),
    }
}

/// The state shown by `vigil list`.
pub(crate) fn state(
    st: &Store,
    all: &[Group],
    g: &Group,
    a: &Activity,
    d: &Decision,
    snap: &Snapshot,
    now: u64,
) -> String {
    if g.kind == "monitor" {
        return if !g.finished.is_empty() {
            format!("finished ({})", g.finished)
        } else if g.expires > 0 && now >= g.expires {
            "expired".into()
        } else if monitor_owner_ended(st, g).is_some() {
            "ended (agent stopped)".into()
        } else if monitor_session_ended(st, g, now).is_some() {
            "ended (session ended)".into()
        } else if detect::cannot_arrive_for(st, g, snap, now).is_some() {
            "cannot-arrive".into()
        } else {
            "waiting".into()
        };
    }
    if a.gone_at > 0 {
        return if g.finished.is_empty() {
            "gone".into()
        } else {
            format!("gone ({})", g.finished)
        };
    }
    if a.sampled_at == 0 {
        return "starting".into();
    }
    let mut s = if shell::is_wait_at(&g.command, &g.project)
        && detect::cannot_arrive_for(st, g, snap, now).is_some()
    {
        "cannot-arrive".to_string()
    } else if a.idle_samples == 0 {
        "busy".to_string()
    } else if let Some(why) = detect::held_busy(st, all, g, now) {
        format!("busy, {why}")
    } else {
        "idle".to_string()
    };
    if let Some(code) = activity::exit_code(g) {
        s.push_str(&format!(", shell exited {code}"));
    }
    if !a.listening.is_empty() {
        s.push_str(", server");
    } else if s == "idle" && !a.conns.is_empty() {
        s.push_str(", open connection");
    }
    if d.kept(now) {
        s.push_str(", kept");
    } else if d.snoozed(now) {
        s.push_str(&format!(
            ", snoozed {}",
            fmt_duration(d.snooze_until.saturating_sub(now))
        ));
    }
    s
}

/// A session id that could not name a session is an error, not an empty answer.
pub(crate) fn session_id(session: Option<&str>) -> Result<(), String> {
    match session {
        Some(s) if !store::safe_name(s) => Err(format!("vigil: not a session id: {s:?}")),
        _ => Ok(()),
    }
}

pub(crate) fn in_scope(
    st: &Store,
    g: &Group,
    session: Option<&str>,
    project_root: Option<&str>,
) -> bool {
    if session.is_some_and(|s| s != g.session) {
        return false;
    }
    if let Some(root) = project_root {
        return detect::group_in_project(st, g, root);
    }
    true
}

/// How far back `vigil list --all` shows groups that ended, unless `--since` says otherwise.
pub const ENDED_WINDOW_SECS: u64 = 24 * 3600;

/// Which ended groups `vigil list` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Hidden,
    Within(u64),
}

fn monitor_owner_ended(st: &Store, g: &Group) -> Option<u64> {
    if g.session.is_empty() || g.agent.is_empty() || g.agent == "main" {
        return None;
    }
    let at = crate::model::Waiter::load(st, &g.session, &g.agent).ended_at;
    (at > 0).then_some(at)
}

fn monitor_session_ended(st: &Store, g: &Group, now: u64) -> Option<u64> {
    if g.session.is_empty() || detect::session_alive(st, &g.session, now) {
        return None;
    }
    crate::model::Session::load(st, &g.session)
        .filter(|s| s.ended > 0)
        .map(|s| s.ended)
}

fn ended_at(st: &Store, g: &Group, a: &Activity, now: u64) -> Option<u64> {
    if g.kind == "monitor" {
        if !g.finished.is_empty() {
            return Some(g.finished_at.max(1));
        }
        if g.expires > 0 && now >= g.expires {
            return Some(g.expires);
        }
        if let Some(at) = monitor_owner_ended(st, g) {
            return Some(at);
        }
        return monitor_session_ended(st, g, now);
    }
    (a.gone_at > 0).then_some(a.gone_at)
}

/// A note for each Vigil process that runs an older build than the one on disk.
pub fn old_build_notes(snap: &Snapshot) -> Vec<String> {
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    crate::procs::old_builds(snap, now_us)
        .into_iter()
        .map(|o| {
            let when = if o.exe == crate::procs::Exe::Deleted {
                "its program file has since been deleted"
            } else {
                "its program file has since been replaced (a reinstall)"
            };
            format!(
                "pid {} ({}) runs an older Vigil build: it started {} ago and {when}. A watcher picks up the new build when it is started again; an MCP server when the host session that runs it restarts.",
                o.pid,
                evidence::defang(&evidence::cut(&evidence::defang(&o.command), 60)),
                fmt_duration(o.running_secs),
            )
        })
        .collect()
}

/// `vigil list [--all | --since <duration>] [--session <id>]`.
pub fn list(st: &Store, ended: Ended, session: Option<&str>) -> Result<Answer, String> {
    list_with(
        st,
        ended,
        &QueryOpts {
            session,
            ..QueryOpts::default()
        },
    )
}

/// `vigil list` with standalone conventions (`project_root`, `allow_home_root`, `verbose`).
pub fn list_with(st: &Store, ended: Ended, opts: &QueryOpts<'_>) -> Result<Answer, String> {
    session_id(opts.session)?;
    let resolved_root = resolve_opt_root(opts)?;
    let now = store::now();
    crate::watch::prune_if_due(st, now);
    let snap = sample(st, opts.session, resolved_root.as_deref(), now)?;
    let legatus = crate::legatus_groups::load(resolved_root.as_deref(), &snap)
        .map_err(|e| format!("vigil: {e}"))?;
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    let mut hidden = 0usize;
    let mut groups = Group::all(st);
    groups.sort_by_key(|g| g.registered);
    let mut acts = std::collections::HashMap::with_capacity(groups.len());
    let mut live_groups = Vec::new();
    for g in &groups {
        let a = Activity::load(st, &g.id);
        if ended_at(st, g, &a, now).is_none() {
            live_groups.push(g.clone());
        }
        acts.insert(g.id.clone(), a);
    }
    for g in groups
        .iter()
        .filter(|g| in_scope(st, g, opts.session, resolved_root.as_deref()))
    {
        let a = acts.get(&g.id).cloned().unwrap_or_default();
        let d = Decision::load(st, &g.id);
        if let Some(at) = ended_at(st, g, &a, now) {
            match ended {
                Ended::Hidden => continue,
                Ended::Within(w) if now.saturating_sub(at) > w => {
                    hidden += 1;
                    continue;
                }
                Ended::Within(_) => {}
            }
        }
        let st_text = evidence::defang(&state(st, &live_groups, g, &a, &d, &snap, now));
        let waiters: Vec<String> = detect::waiters_of_at(st, g, now)
            .into_iter()
            .map(|w| evidence::defang(&w))
            .collect();
        let safe_owner = evidence::defang(&owner(g));
        let safe_purpose = evidence::defang(&g.purpose);
        let safe_command = evidence::defang(&g.command);
        let age = elapsed_secs(now, g.registered);
        let idle = if a.sampled_at == 0 || a.gone_at > 0 || g.kind == "monitor" {
            0
        } else {
            a.idle_for(now)
        };
        lines.push(format!(
            "{:<18} {:<9} {:<8} {:<14} {:>8} {:>8}  {:<22} {}{}",
            g.id,
            g.class,
            g.kind,
            evidence::defang(&evidence::cut(&safe_owner, 14)),
            fmt_duration(age),
            fmt_duration(idle),
            st_text,
            evidence::defang(&evidence::cut(&safe_purpose, 40)),
            if waiters.is_empty() {
                String::new()
            } else {
                format!("  [waited on by {}]", waiters.join(", "))
            }
        ));
        let purpose = if opts.verbose {
            safe_purpose
        } else {
            compact::truncate_utf8(&safe_purpose, 60)
        };
        let command = if opts.verbose {
            safe_command
        } else {
            compact::truncate_utf8(&safe_command, 80)
        };
        rows.push(Value::obj(vec![
            ("id", Value::str(&g.id)),
            ("class", Value::str(&g.class)),
            ("kind", Value::str(&g.kind)),
            ("owner", Value::String(safe_owner)),
            ("session", Value::str(&g.session)),
            ("purpose", Value::String(purpose)),
            ("command", Value::String(command)),
            ("age_secs", Value::uint(age)),
            ("idle_secs", Value::uint(idle)),
            ("state", Value::str(&st_text)),
            ("pgid", Value::int(g.pgid as i64)),
            ("waiters", str_array(&waiters)),
            ("expect_secs", Value::uint(d.expect_secs)),
        ]));
    }
    let mut legatus_shown = 0usize;
    let mut legatus_active = 0usize;
    for lg in &legatus.groups {
        if opts.session.is_some_and(|s| s != lg.session_id) {
            continue;
        }
        legatus_shown += 1;
        if lg.is_active() {
            legatus_active += 1;
        }
        let owner_s = format!("legatus/{}/{}", lg.host, lg.role);
        let purpose_s = format!("legatus {} ({})", lg.role, lg.host);
        let command_s = format!("legatus {} {}", lg.host, lg.role);
        let age = elapsed_secs(now, lg.timestamp_unix_ms / 1000);
        lines.push(format!(
            "{:<18} {:<9} {:<8} {:<14} {:>8} {:>8}  {:<22} {}",
            lg.id,
            "legatus",
            "legatus",
            evidence::defang(&evidence::cut(&owner_s, 14)),
            fmt_duration(age),
            fmt_duration(0),
            lg.state,
            evidence::defang(&evidence::cut(&purpose_s, 40)),
        ));
        let purpose = if opts.verbose {
            purpose_s
        } else {
            compact::truncate_utf8(&purpose_s, 60)
        };
        let command = if opts.verbose {
            command_s
        } else {
            compact::truncate_utf8(&command_s, 80)
        };
        rows.push(Value::obj(vec![
            ("id", Value::str(&lg.id)),
            ("class", Value::str("legatus")),
            ("kind", Value::str("legatus")),
            ("source", Value::str("legatus")),
            ("owner", Value::String(owner_s)),
            ("session", Value::str(&lg.session_id)),
            ("role", Value::str(&lg.role)),
            ("host", Value::str(&lg.host)),
            ("purpose", Value::String(purpose)),
            ("command", Value::String(command)),
            ("age_secs", Value::uint(age)),
            ("idle_secs", Value::uint(0)),
            ("state", Value::str(&lg.state)),
            ("pgid", Value::int(i64::from(lg.pid_group))),
            ("pid_group", Value::uint(u64::from(lg.pid_group))),
            ("alive", Value::Bool(lg.alive)),
            ("waiters", str_array(&[])),
            ("expect_secs", Value::uint(0)),
            ("timestamp_unix_ms", Value::uint(lg.timestamp_unix_ms)),
        ]));
    }
    let mut notes = Vec::new();
    notes.extend(legatus.warnings);
    if let (Ended::Within(w), true) = (ended, hidden > 0) {
        notes.push(format!(
            "{hidden} group{} that ended more than {} ago {} not shown; --since with a longer time shows {} (records are kept {} after their session ends).",
            if hidden == 1 { "" } else { "s" },
            fmt_duration(w),
            if hidden == 1 { "is" } else { "are" },
            if hidden == 1 { "it" } else { "them" },
            fmt_duration(crate::watch::KEEP_RECORDS_SECS),
        ));
    }
    notes.extend(old_build_notes(&snap));
    let mut raw_text = if lines.is_empty() {
        "vigil: nothing watched.\n".to_string()
    } else {
        let mut t = format!(
            "{:<18} {:<9} {:<8} {:<14} {:>8} {:>8}  {:<22} {}\n",
            "ID", "CLASS", "KIND", "OWNER", "AGE", "IDLE", "STATE", "PURPOSE"
        );
        for l in lines {
            t.push_str(&l);
            t.push('\n');
        }
        t
    };
    for n in &notes {
        raw_text.push_str(&format!("note: {n}\n"));
    }
    let mut extra = vec![
        ("hidden_ended", Value::uint(hidden as u64)),
        ("legatus_groups_count", Value::uint(legatus_shown as u64)),
        ("legatus_active_groups", Value::uint(legatus_active as u64)),
        ("notes", str_array(&notes)),
    ];
    if let Some(root) = &resolved_root {
        extra.push(("project_root", Value::str(root)));
    }
    let (json, omitted) =
        compact::shape_array_response("groups", rows, extra, opts.verbose, COMPACT_MAX_BYTES);
    let note = (omitted > 0).then(|| format!("{omitted} more group(s) omitted"));
    let text = compact::bound_text(
        &raw_text,
        opts.verbose,
        COMPACT_TEXT_MAX_BYTES,
        note.as_deref(),
    );
    Ok(Answer { text, json })
}

/// The `Ended` a caller asked for: `since` (a duration) wins over `all`.
pub fn ended_choice(all: bool, since: Option<&str>) -> Result<Ended, String> {
    match since {
        Some(t) => parse_duration(t)
            .map(Ended::Within)
            .ok_or_else(|| format!("vigil: not a duration: {t:?} (90s, 20m, 1h30m, 7d)")),
        None if all => Ok(Ended::Within(ENDED_WINDOW_SECS)),
        None => Ok(Ended::Hidden),
    }
}
