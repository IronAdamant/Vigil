//! Decision operations (`expect`, `keep`, `snooze`, `release`, `kill`) shared
//! between the CLI and MCP tools, re-exported through [`crate::ops`].

use crate::json::Value;
use crate::kill;
use crate::model::{elapsed_secs, fmt_duration, parse_duration, Activity, Decision, Group};
use crate::ops::Answer;
use crate::store::{self, Store};

pub(crate) fn load(st: &Store, id: &str) -> Result<Group, String> {
    if !store::safe_name(id) {
        return Err(format!("vigil: not a group id: {id:?}"));
    }
    Group::load(st, id).ok_or_else(|| format!("vigil: no watched group {id}; see vigil list --all"))
}

/// Load `id` and verify it belongs to `project_root` when one is supplied.
pub(crate) fn load_in_project(
    st: &Store,
    id: &str,
    project_root: Option<&str>,
) -> Result<Group, String> {
    let g = load(st, id)?;
    if let Some(root) = project_root {
        if !crate::ops::in_scope(st, &g, None, Some(root)) {
            return Err(format!("vigil: group {id} is outside project_root {root}"));
        }
    }
    Ok(g)
}

fn attach_project_root(mut ans: Answer, project_root: Option<&str>) -> Answer {
    if let (Some(root), Value::Object(pairs)) = (project_root, &mut ans.json) {
        if !pairs.iter().any(|(k, _)| k == "project_root") {
            pairs.push(("project_root".into(), Value::str(root)));
        }
    }
    ans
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
    expect_for(st, id, dur, by, None)
}

/// Project-scoped variant of [`expect`].
pub fn expect_for(
    st: &Store,
    id: &str,
    dur: &str,
    by: &str,
    project_root: Option<&str>,
) -> Result<Answer, String> {
    let g = load_in_project(st, id, project_root)?;
    let now = store::now();
    let running = elapsed_secs(now, g.registered);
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
        let mut d = Decision::load_checked(st, &g.id)
            .map_err(|e| format!("vigil: corrupt decision record: {e}"))?;
        d.expect_secs = secs;
        d.snooze_until = 0;
        decided(
            st,
            &mut d,
            now,
            format!("expect {} (deadline {clock}) by {by}", fmt_duration(secs)),
        )
    })
    .map_err(|e| format!("vigil: cannot lock decision record: {e}"))??;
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
    Ok(attach_project_root(
        Answer {
            json: Value::obj(vec![
                ("id", Value::str(&g.id)),
                ("done", Value::Bool(true)),
                ("expect_secs", Value::uint(secs)),
                ("deadline", Value::str(&clock)),
                ("deadline_unix", Value::uint(deadline)),
                ("text", Value::str(&text)),
            ]),
            text: text + "\n",
        },
        project_root,
    ))
}

/// `vigil keep <id> [--until <duration>]`.
pub fn keep(st: &Store, id: &str, until: Option<&str>, by: &str) -> Result<Answer, String> {
    keep_for(st, id, until, by, None)
}

/// Project-scoped variant of [`keep`].
pub fn keep_for(
    st: &Store,
    id: &str,
    until: Option<&str>,
    by: &str,
    project_root: Option<&str>,
) -> Result<Answer, String> {
    let g = load_in_project(st, id, project_root)?;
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
        let mut d = Decision::load_checked(st, &g.id)
            .map_err(|e| format!("vigil: corrupt decision record: {e}"))?;
        d.keep = true;
        d.keep_until = keep_until;
        decided(st, &mut d, now, format!("keep {span} by {by}"))
    })
    .map_err(|e| format!("vigil: cannot lock decision record: {e}"))??;
    Ok(attach_project_root(
        done(
            &g.id,
            format!(
                "vigil: {} kept {span}; no automatic step will touch it (release with vigil release {}).",
                g.id, g.id
            ),
        ),
        project_root,
    ))
}

/// `vigil snooze <id> <duration>`.
pub fn snooze(st: &Store, id: &str, dur: &str, by: &str) -> Result<Answer, String> {
    snooze_for(st, id, dur, by, None)
}

/// Project-scoped variant of [`snooze`].
pub fn snooze_for(
    st: &Store,
    id: &str,
    dur: &str,
    by: &str,
    project_root: Option<&str>,
) -> Result<Answer, String> {
    let g = load_in_project(st, id, project_root)?;
    let secs = duration(dur)?;
    let now = store::now();
    let snooze_until = add_secs(now, secs, dur)?;
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load_checked(st, &g.id)
            .map_err(|e| format!("vigil: corrupt decision record: {e}"))?;
        d.snooze_until = snooze_until;
        decided(
            st,
            &mut d,
            now,
            format!("snooze {} by {by}", fmt_duration(secs)),
        )
    })
    .map_err(|e| format!("vigil: cannot lock decision record: {e}"))??;
    Ok(attach_project_root(
        done(
            &g.id,
            format!(
                "vigil: {} snoozed for {}; asked again after that if it is still idle.",
                g.id,
                fmt_duration(secs)
            ),
        ),
        project_root,
    ))
}

/// `vigil release <id>`: drop a keep mark and any snooze.
pub fn release(st: &Store, id: &str, by: &str) -> Result<Answer, String> {
    release_for(st, id, by, None)
}

/// Project-scoped variant of [`release`].
pub fn release_for(
    st: &Store,
    id: &str,
    by: &str,
    project_root: Option<&str>,
) -> Result<Answer, String> {
    let g = load_in_project(st, id, project_root)?;
    let now = store::now();
    st.with_lock("decisions", &g.id, || {
        let mut d = Decision::load_checked(st, &g.id)
            .map_err(|e| format!("vigil: corrupt decision record: {e}"))?;
        d.keep = false;
        d.keep_until = 0;
        d.snooze_until = 0;
        decided(st, &mut d, now, format!("release by {by}"))
    })
    .map_err(|e| format!("vigil: cannot lock decision record: {e}"))??;
    Ok(attach_project_root(
        done(
            &g.id,
            format!("vigil: {} released; it is watched as usual again.", g.id),
        ),
        project_root,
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
    kill_for(st, id, reason, unowned, by, None)
}

/// Project-scoped variant of [`kill`].
pub fn kill_for(
    st: &Store,
    id: &str,
    reason: Option<&str>,
    unowned: bool,
    by: &str,
    project_root: Option<&str>,
) -> Result<(Answer, bool), String> {
    let g = load_in_project(st, id, project_root)?;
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
        attach_project_root(
            Answer {
                text: r.text + "\n",
                json,
            },
            project_root,
        ),
        failed,
    ))
}
