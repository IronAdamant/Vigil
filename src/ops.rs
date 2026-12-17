//! The operations the CLI and the MCP tools share (SPEC.md sections 6 and
//! 11): list, stale, show, and the decisions expect, keep, snooze, release
//! and kill. Each returns text for a person and a JSON value for `--json`
//! and MCP.

use crate::activity;
use crate::detect::{self, Finding, Kind, Scope};
use crate::evidence;
use crate::json::Value;
use crate::kill;
use crate::model::{fmt_duration, parse_duration, Activity, Decision, Group};
use crate::procs::Snapshot;
use crate::shell;
use crate::store::{self, str_array, Store};

/// Text and JSON for one answer.
pub struct Answer {
    pub text: String,
    pub json: Value,
}

/// Who is deciding when the caller does not say: the main agent inside
/// Claude Code, otherwise the user at a terminal.
pub fn default_by() -> String {
    if std::env::var("CLAUDECODE").is_ok_and(|v| !v.is_empty()) {
        "main".into()
    } else {
        "user".into()
    }
}

fn sample(st: &Store, session: Option<&str>, now: u64) -> Result<Snapshot, String> {
    detect::sample_scoped(st, session, now)
        .map_err(|e| format!("vigil: cannot read processes: {e}"))
}

fn owner(g: &Group) -> String {
    match g.agent.as_str() {
        "" => "unknown".into(),
        "main" => "main".into(),
        a => format!("{} {a}", g.agent_type),
    }
}

/// The state shown by `vigil list`.
fn state(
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
        // Quiet, and busy all the same: a wait beside its owner's task, or
        // a remote watcher.
        format!("busy, {why}")
    } else {
        "idle".to_string()
    };
    if let Some(code) = activity::exit_code(g) {
        // Its shell has exited; what is left is what it started.
        s.push_str(&format!(", shell exited {code}"));
    }
    if !a.listening.is_empty() {
        s.push_str(", server");
    } else if s == "idle" && !a.conns.is_empty() {
        // Bytes on a connection are measured only by `stale` and the watcher.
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

/// A session id that could not name a session is an error, not an empty
/// answer (8 Dec: `vigil list --session ../x` said "nothing watched").
fn session_id(session: Option<&str>) -> Result<(), String> {
    match session {
        Some(s) if !store::safe_name(s) => Err(format!("vigil: not a session id: {s:?}")),
        _ => Ok(()),
    }
}

fn in_scope(g: &Group, session: Option<&str>) -> bool {
    session.is_none_or(|s| s == g.session)
}

/// How far back `vigil list --all` shows groups that ended, unless
/// `--since` says otherwise. Their records are kept longer (section 13).
pub const ENDED_WINDOW_SECS: u64 = 24 * 3600;

/// Which ended groups `vigil list` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// None (the default).
    Hidden,
    /// Those that ended within this many seconds (`--all` is
    /// `ENDED_WINDOW_SECS`, `--since` sets it).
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

/// When a group ended, if it has: the moment it was seen gone, or for a
/// Monitor when it finished, expired, or its owning agent/session ended.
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

/// A note for each Vigil process that runs an older build than the one on
/// disk (`vigil list`, `vigil ready`).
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
                "pid {} ({}) runs an older Vigil build: it started {} ago and {when}. A watcher picks up the new build when it is started again; an MCP server when the Claude Code session that runs it restarts.",
                o.pid,
                evidence::cut(&o.command, 60),
                fmt_duration(o.running_secs),
            )
        })
        .collect()
}

/// `vigil list [--all | --since <duration>] [--session <id>]`.
pub fn list(st: &Store, ended: Ended, session: Option<&str>) -> Result<Answer, String> {
    session_id(session)?;
    let now = store::now();
    crate::watch::prune_if_due(st, now);
    let snap = sample(st, session, now)?;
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
    for g in groups.iter().filter(|g| in_scope(g, session)) {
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
        let st_text = state(st, &live_groups, g, &a, &d, &snap, now);
        let waiters = detect::waiters_of(st, g);
        let age = now.saturating_sub(g.registered);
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
            evidence::cut(&owner(g), 14),
            fmt_duration(age),
            fmt_duration(idle),
            st_text,
            evidence::cut(&g.purpose, 40),
            if waiters.is_empty() {
                String::new()
            } else {
                format!("  [waited on by {}]", waiters.join(", "))
            }
        ));
        rows.push(Value::obj(vec![
            ("id", Value::str(&g.id)),
            ("class", Value::str(&g.class)),
            ("kind", Value::str(&g.kind)),
            ("owner", Value::str(owner(g))),
            ("session", Value::str(&g.session)),
            ("purpose", Value::str(&g.purpose)),
            ("command", Value::str(&g.command)),
            ("age_secs", Value::uint(age)),
            ("idle_secs", Value::uint(idle)),
            ("state", Value::str(&st_text)),
            ("pgid", Value::int(g.pgid as i64)),
            ("waiters", str_array(&waiters)),
            ("expect_secs", Value::uint(d.expect_secs)),
        ]));
    }
    let mut notes = Vec::new();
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
    let mut text = if lines.is_empty() {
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
        text.push_str(&format!("note: {n}\n"));
    }
    Ok(Answer {
        text,
        json: Value::obj(vec![
            ("groups", Value::Array(rows)),
            ("hidden_ended", Value::uint(hidden as u64)),
            ("notes", str_array(&notes)),
        ]),
    })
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

fn finding_value(f: &Finding, now: u64) -> Value {
    Value::obj(vec![
        ("id", Value::str(&f.group.id)),
        ("kind", Value::str(f.kind.name())),
        ("class", Value::str(&f.group.class)),
        ("owner", Value::str(owner(&f.group))),
        ("session", Value::str(&f.group.session)),
        ("purpose", Value::str(&f.group.purpose)),
        ("command", Value::str(&f.group.command)),
        ("reason", Value::str(&f.reason)),
        ("idle_secs", Value::uint(f.activity.idle_for(now))),
        ("waiters", str_array(&f.waiters)),
        (
            "last_output",
            str_array(&activity::last_output(&f.group, &f.activity, 5)),
        ),
        (
            "narrower",
            match evidence::hint(
                &f.group,
                &f.activity,
                &activity::last_output(&f.group, &f.activity, 5),
            ) {
                Some(h) if f.kind != Kind::Polling => Value::String(h),
                _ => Value::Null,
            },
        ),
        ("evidence", Value::String(evidence::block(f, now))),
    ])
}

/// Idle groups that are not (yet) a check-in, for `vigil stale`.
fn idle_rest(st: &Store, session: Option<&str>, have: &[Finding], now: u64) -> Vec<Finding> {
    let mut out = Vec::new();
    let all = Group::all(st);
    for g in all.iter().cloned() {
        if g.kind == "monitor" || !in_scope(&g, session) || have.iter().any(|f| f.group.id == g.id)
        {
            continue;
        }
        let a = Activity::load(st, &g.id);
        if a.gone_at > 0 || a.sampled_at == 0 || !detect::idle_enough(&a, now) {
            continue;
        }
        let d = Decision::load(st, &g.id);
        if d.kept(now)
            || d.snoozed(now)
            || detect::busy_relative(st, &g, &a)
            || detect::held_busy(st, &all, &g, now).is_some()
        {
            continue;
        }
        let waiters = detect::waiters_of(st, &g);
        out.push(Finding {
            kind: Kind::Idle,
            reason: format!(
                "idle {}{}",
                fmt_duration(a.idle_for(now)),
                if g.owned() {
                    ""
                } else {
                    "; not attributed to any session"
                }
            ),
            key: String::new(),
            group: g,
            activity: a,
            decision: d,
            waiters,
        });
    }
    out
}

/// `vigil stale [--session <id>]`: idle, cannot-arrive and leftovers, with
/// evidence. A read: marks nothing as told.
pub fn stale(st: &Store, session: Option<&str>) -> Result<Answer, String> {
    session_id(session)?;
    let now = store::now();
    crate::watch::prune_if_due(st, now);
    let snap = sample(st, session, now)?;
    let scope = Scope {
        session: session.map(str::to_string),
        include_told: true,
    };
    let mut found = crate::watch::findings_checked(st, &scope, &snap, now);
    let rest = idle_rest(st, session, &found, now);
    found.extend(rest);
    let text = if found.is_empty() {
        "vigil: nothing stale.\n".to_string()
    } else {
        let mut t = String::new();
        for f in &found {
            t.push_str(&evidence::block(f, now));
            t.push('\n');
        }
        t
    };
    Ok(Answer {
        text,
        json: Value::obj(vec![(
            "stale",
            Value::Array(found.iter().map(|f| finding_value(f, now)).collect()),
        )]),
    })
}

fn load(st: &Store, id: &str) -> Result<Group, String> {
    if !store::safe_name(id) {
        return Err(format!("vigil: not a group id: {id:?}"));
    }
    Group::load(st, id).ok_or_else(|| format!("vigil: no watched group {id}; see vigil list --all"))
}

/// `vigil show <id>`: the full evidence block for one group.
pub fn show(st: &Store, id: &str) -> Result<Answer, String> {
    let g = load(st, id)?;
    let now = store::now();
    let snap = sample(st, Some(g.session.as_str()).filter(|s| !s.is_empty()), now)?;
    let scope = Scope {
        session: Some(g.session.clone()).filter(|s| !s.is_empty()),
        include_told: true,
    };
    let f = detect::findings(st, &scope, Some(&snap), now)
        .into_iter()
        .find(|f| f.group.id == g.id)
        .unwrap_or_else(|| {
            let a = Activity::load(st, &g.id);
            let d = Decision::load(st, &g.id);
            let st_text = state(st, &Group::all(st), &g, &a, &d, &snap, now);
            Finding {
                kind: if st_text.starts_with("busy") {
                    Kind::Busy
                } else {
                    Kind::Idle
                },
                reason: st_text,
                key: String::new(),
                waiters: detect::waiters_of(st, &g),
                group: g.clone(),
                activity: a,
                decision: d,
            }
        });
    let mut text = evidence::block(&f, now);
    if !f.decision.log.is_empty() {
        text.push_str("  decisions:\n");
        for l in &f.decision.log {
            let (t, rest) = l.split_once(' ').unwrap_or(("0", l));
            let when = t.parse().map(kill::utc).unwrap_or_default();
            text.push_str(&format!("    {when} {rest}\n"));
        }
    }
    let mut json = finding_value(&f, now);
    if let Value::Object(pairs) = &mut json {
        pairs.push(("decisions".into(), str_array(&f.decision.log)));
    }
    Ok(Answer { text, json })
}

fn decided(st: &Store, d: &mut Decision, now: u64, line: String) -> Result<(), String> {
    d.log.push(format!("{now} {line}"));
    d.save(st)
        .map_err(|e| format!("vigil: cannot record the decision: {e}"))
}

fn duration(text: &str) -> Result<u64, String> {
    parse_duration(text)
        .filter(|d| *d > 0)
        .ok_or_else(|| format!("vigil: not a duration: {text:?} (use 90s, 20m, 1h30m; max 3650d)"))
}

fn add_secs(base: u64, delta: u64, text: &str) -> Result<u64, String> {
    base.checked_add(delta)
        .ok_or_else(|| format!("vigil: duration out of range: {text:?}"))
}

fn done(id: &str, text: String) -> Answer {
    Answer {
        json: Value::obj(vec![
            ("id", Value::str(id)),
            ("done", Value::Bool(true)),
            ("text", Value::str(&text)),
        ]),
        text: text + "\n",
    }
}

/// `vigil expect <id> <duration>`: how long it should take in all (from its
/// start), or `+<duration>` for that long from now.
pub fn expect(st: &Store, id: &str, dur: &str, by: &str) -> Result<Answer, String> {
    let g = load(st, id)?;
    let now = store::now();
    let running = if g.registered > 0 {
        now.saturating_sub(g.registered)
    } else {
        0
    };
    let (secs, deadline) = match dur.trim().strip_prefix('+') {
        Some(rest) => {
            let more = duration(rest)?;
            (add_secs(running, more, dur)?, add_secs(now, more, dur)?)
        }
        None => {
            let total = duration(dur)?;
            let base = if g.registered > 0 { g.registered } else { now };
            (total, add_secs(base, total, dur)?)
        }
    };
    let clock = kill::utc(deadline);
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load(st, &g.id);
        d.expect_secs = secs;
        d.snooze_until = 0;
        decided(
            st,
            &mut d,
            now,
            format!("expect {} (deadline {clock}) by {by}", fmt_duration(secs)),
        )
    })?;
    let text = if running >= secs {
        format!(
            "vigil: {} expected to take {} in all (running {} so far; deadline {}, already reached; use +<duration> for time from now); asked again if it is idle past that.",
            g.id,
            fmt_duration(secs),
            fmt_duration(running),
            clock,
        )
    } else {
        format!(
            "vigil: {} expected to take {} in all (running {} so far; deadline {}); asked again only if it is idle past that.",
            g.id,
            fmt_duration(secs),
            fmt_duration(running),
            clock,
        )
    };
    Ok(Answer {
        json: Value::obj(vec![
            ("id", Value::str(&g.id)),
            ("done", Value::Bool(true)),
            ("expect_secs", Value::uint(secs)),
            ("deadline", Value::str(&clock)),
            ("deadline_unix", Value::uint(deadline)),
            ("text", Value::str(&text)),
        ]),
        text: text + "\n",
    })
}

/// `vigil keep <id> [--until <duration>]`.
pub fn keep(st: &Store, id: &str, until: Option<&str>, by: &str) -> Result<Answer, String> {
    let g = load(st, id)?;
    let now = store::now();
    let keep_until = match until {
        Some(u) => add_secs(now, duration(u)?, u)?,
        None => 0,
    };
    let span = match until {
        Some(_) => format!("for {}", fmt_duration(keep_until - now)),
        None => "until released".into(),
    };
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load(st, &g.id);
        d.keep = true;
        d.keep_until = keep_until;
        decided(st, &mut d, now, format!("keep {span} by {by}"))
    })?;
    Ok(done(
        &g.id,
        format!(
            "vigil: {} kept {span}; no automatic step will touch it (release with vigil release {}).",
            g.id, g.id
        ),
    ))
}

/// `vigil snooze <id> <duration>`.
pub fn snooze(st: &Store, id: &str, dur: &str, by: &str) -> Result<Answer, String> {
    let g = load(st, id)?;
    let secs = duration(dur)?;
    let now = store::now();
    let snooze_until = add_secs(now, secs, dur)?;
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load(st, &g.id);
        d.snooze_until = snooze_until;
        decided(
            st,
            &mut d,
            now,
            format!("snooze {} by {by}", fmt_duration(secs)),
        )
    })?;
    Ok(done(
        &g.id,
        format!(
            "vigil: {} snoozed for {}; asked again after that if it is still idle.",
            g.id,
            fmt_duration(secs)
        ),
    ))
}

/// `vigil release <id>`: drop a keep mark and any snooze.
pub fn release(st: &Store, id: &str, by: &str) -> Result<Answer, String> {
    let g = load(st, id)?;
    let now = store::now();
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load(st, &g.id);
        d.keep = false;
        d.keep_until = 0;
        d.snooze_until = 0;
        decided(st, &mut d, now, format!("release by {by}"))
    })?;
    Ok(done(
        &g.id,
        format!("vigil: {} released; it is watched as usual again.", g.id),
    ))
}

/// `vigil kill <id> [--reason <text>] [--unowned]`. `Err` when refused;
/// `Ok` with `survivors` non-empty when the kill failed.
pub fn kill(
    st: &Store,
    id: &str,
    reason: Option<&str>,
    unowned: bool,
    by: &str,
) -> Result<(Answer, bool), String> {
    let g = load(st, id)?;
    let now = store::now();
    let a = Activity::load(st, &g.id);
    let auto = if a.sampled_at > 0 && a.idle_samples > 0 {
        format!("idle {}", fmt_duration(a.idle_for(now)))
    } else {
        "asked to stop it".into()
    };
    let reason = reason.filter(|r| !r.trim().is_empty()).unwrap_or(&auto);
    let r = kill::kill(
        st,
        &kill::Request {
            id: &g.id,
            by,
            reason,
            unowned,
        },
    )?;
    let failed = !r.survivors.is_empty();
    let json = Value::obj(vec![
        ("id", Value::str(&r.id)),
        (
            "killed",
            Value::Array(r.killed.iter().map(|p| Value::int(*p as i64)).collect()),
        ),
        (
            "survivors",
            Value::Array(r.survivors.iter().map(|p| Value::int(*p as i64)).collect()),
        ),
        ("text", Value::str(&r.text)),
    ]);
    Ok((
        Answer {
            text: r.text + "\n",
            json,
        },
        failed,
    ))
}
