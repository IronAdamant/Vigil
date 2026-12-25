//! `vigil stale` and `vigil show` operations with compact-by-default output
//! shaping and safe `idle_secs` reporting, re-exported through [`crate::ops`].

use crate::activity;
use crate::compact::{self, COMPACT_MAX_BYTES, COMPACT_TEXT_MAX_BYTES};
use crate::detect::{self, Finding, Kind, Scope};
use crate::evidence;
use crate::json::Value;
use crate::kill;
use crate::model::{fmt_duration, Activity, Decision, Group};
use crate::ops::{in_scope, owner, resolve_opt_root, sample, session_id, state, Answer, QueryOpts};
use crate::store::{self, str_array, Store};

/// Safe `idle_secs` for a finding: strictly `0` for polling findings, monitors,
/// or unsampled/uninitialized activity clocks so raw epoch numbers never leak.
fn safe_finding_idle_secs(f: &Finding, now: u64) -> u64 {
    if f.kind == Kind::Polling
        || f.group.kind == "monitor"
        || f.activity.sampled_at == 0
        || f.activity.last_active == 0
    {
        0
    } else {
        f.activity.idle_for(now)
    }
}

fn finding_value(f: &Finding, now: u64, verbose: bool, include_evidence: bool) -> Value {
    let last_n = if verbose { 5 } else { 2 };
    let raw_last = activity::last_output(&f.group, &f.activity, last_n);
    let last_lines: Vec<String> = raw_last
        .iter()
        .map(|l| {
            let safe = evidence::defang(l);
            if verbose {
                safe
            } else {
                compact::truncate_utf8(&safe, 100)
            }
        })
        .collect();
    let narrower = match evidence::hint(&f.group, &f.activity, &raw_last) {
        Some(h) if f.kind != Kind::Polling => {
            let safe = evidence::defang(&h);
            Value::String(if verbose {
                safe
            } else {
                compact::truncate_utf8(&safe, 160)
            })
        }
        _ => Value::Null,
    };
    let safe_purpose = evidence::defang(&f.group.purpose);
    let safe_command = evidence::defang(&f.group.command);
    let safe_reason = evidence::defang(&f.reason);
    let safe_owner = evidence::defang(&owner(&f.group));
    let safe_waiters: Vec<String> = f.waiters.iter().map(|w| evidence::defang(w)).collect();
    let mut pairs = vec![
        ("id", Value::str(&f.group.id)),
        ("kind", Value::str(f.kind.name())),
        ("class", Value::str(&f.group.class)),
        ("owner", Value::String(safe_owner)),
        ("session", Value::str(&f.group.session)),
        (
            "purpose",
            Value::String(if verbose {
                safe_purpose
            } else {
                compact::truncate_utf8(&safe_purpose, 60)
            }),
        ),
        (
            "command",
            Value::String(if verbose {
                safe_command
            } else {
                compact::truncate_utf8(&safe_command, 80)
            }),
        ),
        (
            "reason",
            Value::String(if verbose {
                safe_reason
            } else {
                compact::truncate_utf8(&safe_reason, 160)
            }),
        ),
        ("idle_secs", Value::uint(safe_finding_idle_secs(f, now))),
        ("waiters", str_array(&safe_waiters)),
        ("last_output", str_array(&last_lines)),
        ("narrower", narrower),
    ];
    if include_evidence {
        let ev = evidence::block(f, now);
        pairs.push((
            "evidence",
            Value::String(if verbose {
                ev
            } else {
                compact::truncate_utf8(&ev, 1200)
            }),
        ));
    }
    Value::obj(pairs)
}

/// Idle groups that are not (yet) a check-in, for `vigil stale`.
/// Excludes groups belonging to ended sessions (classified as PreviousSession).
fn idle_rest(
    st: &Store,
    session: Option<&str>,
    project_root: Option<&str>,
    have: &[Finding],
    now: u64,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let all = Group::all(st);
    for g in all.iter().cloned() {
        if g.kind == "monitor"
            || !in_scope(st, &g, session, project_root)
            || have.iter().any(|f| f.group.id == g.id)
        {
            continue;
        }
        if !g.session.is_empty() && !detect::session_alive(st, &g.session, now) {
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
        let waiters = detect::waiters_of_at(st, &g, now);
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

/// `vigil stale [--session <id>]`: idle, cannot-arrive and leftovers, with evidence.
pub fn stale(st: &Store, session: Option<&str>) -> Result<Answer, String> {
    stale_with(
        st,
        &QueryOpts {
            session,
            ..QueryOpts::default()
        },
    )
}

/// `vigil stale` with standalone conventions (`project_root`, `allow_home_root`, `verbose`).
pub fn stale_with(st: &Store, opts: &QueryOpts<'_>) -> Result<Answer, String> {
    session_id(opts.session)?;
    let resolved_root = resolve_opt_root(opts)?;
    let now = store::now();
    crate::watch::prune_if_due(st, now);
    let snap = sample(st, opts.session, resolved_root.as_deref(), now)?;
    let scope = Scope {
        session: opts.session.map(str::to_string),
        project_root: resolved_root.clone(),
        include_told: true,
    };
    let mut found = crate::watch::findings_checked(st, &scope, &snap, now);
    let rest = idle_rest(st, opts.session, resolved_root.as_deref(), &found, now);
    found.extend(rest);
    let raw_text = if found.is_empty() {
        "vigil: nothing stale.\n".to_string()
    } else {
        let mut t = String::new();
        for f in &found {
            t.push_str(&evidence::block(f, now));
            t.push('\n');
        }
        t
    };
    let items: Vec<Value> = found
        .iter()
        .map(|f| finding_value(f, now, opts.verbose, opts.verbose))
        .collect();
    let mut extra = Vec::new();
    if let Some(root) = &resolved_root {
        extra.push(("project_root", Value::str(root)));
    }
    let (json, omitted) =
        compact::shape_array_response("stale", items, extra, opts.verbose, COMPACT_MAX_BYTES);
    let note = (omitted > 0).then(|| format!("{omitted} more finding(s) omitted"));
    let text = compact::bound_text(
        &raw_text,
        opts.verbose,
        COMPACT_TEXT_MAX_BYTES,
        note.as_deref(),
    );
    Ok(Answer { text, json })
}

/// `vigil show <id>`: the full evidence block for one group.
pub fn show(st: &Store, id: &str) -> Result<Answer, String> {
    show_with(st, id, &QueryOpts::default())
}

/// `vigil show` with standalone conventions (`project_root`, `allow_home_root`, `verbose`).
pub fn show_with(st: &Store, id: &str, opts: &QueryOpts<'_>) -> Result<Answer, String> {
    let resolved_root = resolve_opt_root(opts)?;
    let g = crate::ops_decide::load_in_project(st, id, resolved_root.as_deref())?;
    let now = store::now();
    let snap = sample(
        st,
        Some(g.session.as_str()).filter(|s| !s.is_empty()),
        resolved_root.as_deref(),
        now,
    )?;
    let scope = Scope {
        session: Some(g.session.clone()).filter(|s| !s.is_empty()),
        project_root: None,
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
                waiters: detect::waiters_of_at(st, &g, now),
                group: g.clone(),
                activity: a,
                decision: d,
            }
        });
    let mut raw_text = evidence::block(&f, now);
    let safe_log: Vec<String> = f.decision.log.iter().map(|l| evidence::defang(l)).collect();
    if !safe_log.is_empty() {
        raw_text.push_str("  decisions:\n");
        for l in &safe_log {
            let (t, rest) = l.split_once(' ').unwrap_or(("0", l));
            let when = t.parse().map(kill::utc).unwrap_or_default();
            raw_text.push_str(&format!("    {when} {rest}\n"));
        }
    }
    let mut json = finding_value(&f, now, opts.verbose, true);
    let (mut decisions, mut omitted) = if !opts.verbose && safe_log.len() > 10 {
        let drop_n = safe_log.len() - 10;
        let kept = safe_log[drop_n..]
            .iter()
            .map(|l| compact::truncate_utf8(l, 120))
            .collect();
        (kept, drop_n)
    } else if !opts.verbose {
        (
            safe_log
                .iter()
                .map(|l| compact::truncate_utf8(l, 120))
                .collect(),
            0,
        )
    } else {
        (safe_log, 0)
    };
    let build_show = |base: &Value, decs: &[String], om: usize, ev_cap: Option<usize>| -> Value {
        let mut out = base.clone();
        if let Value::Object(pairs) = &mut out {
            if let Some(cap) = ev_cap {
                if let Some((_, Value::String(ev))) =
                    pairs.iter_mut().find(|(k, _)| k == "evidence")
                {
                    *ev = compact::truncate_utf8(ev, cap);
                }
            }
            pairs.push(("decisions".into(), str_array(decs)));
            pairs.push(("truncated_count".into(), Value::uint(om as u64)));
            if om > 0 {
                pairs.push(("verbose_hint".into(), Value::str(compact::VERBOSE_HINT)));
            }
            if let Some(root) = &resolved_root {
                pairs.push(("project_root".into(), Value::str(root)));
            }
        }
        out
    };
    json = if opts.verbose {
        build_show(&json, &decisions, omitted, None)
    } else {
        let mut candidate = build_show(&json, &decisions, omitted, None);
        // Strictly enforce COMPACT_MAX_BYTES on the final escaped JSON payload:
        // first drop older decisions, then tighten the `evidence` snippet if needed.
        while candidate.to_json().len() > COMPACT_MAX_BYTES && !decisions.is_empty() {
            decisions.remove(0);
            omitted += 1;
            candidate = build_show(&json, &decisions, omitted, None);
        }
        let mut ev_cap = 1000usize;
        while candidate.to_json().len() > COMPACT_MAX_BYTES && ev_cap > 0 {
            let excess = candidate.to_json().len() - COMPACT_MAX_BYTES;
            ev_cap = ev_cap.saturating_sub(excess.max(64));
            omitted = omitted.max(1);
            candidate = build_show(&json, &decisions, omitted, Some(ev_cap));
        }
        candidate
    };
    let text = compact::bound_text(&raw_text, opts.verbose, COMPACT_TEXT_MAX_BYTES, None);
    Ok(Answer { text, json })
}
