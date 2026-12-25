//! `vigil hook [--host agy|claude|generic] <event>`: host hook input on stdin,
//! local file writes only (SPEC.md section 12). A hook never fails its host:
//! on any problem it prints `{}` (or AGY `{"decision":"allow"}`) and exits 0.

use crate::detect;
use crate::hook_agy::{
    agy_allow, agy_inject, drain_agy, enqueue_agy, extract_context, is_agy_payload, normalize_agy,
    resolve_host,
};
use crate::hook_subagent::{active, end_session_waiters, hook_checkin, stopped, subagent_hold};
use crate::hook_tool::{context, ensure_session, post_tool, pre_tool, session_start};
use crate::json::{self, Value};
use crate::model::{Group, HostKind, Session, Waiter};
use crate::store::{self, s, Store};

pub use crate::hook_detach::{foreground_in_flight, register_detached, settle_pending, Window};
pub use crate::hook_subagent::{notification, watch_running, HOLD_TEXT, HOOK_CHECK_SECS};

/// The session start line when the agent starts the watcher by hand.
pub const WATCH_LINE: &str = "Vigil watches the background processes of this session. When you start background work, also run `vigil watch --session {sid}` in the background, once: it stays silent while things are busy or end cleanly, and finishes only with a check-in when something needs your decision (an idle process an agent waits on, a wait that cannot complete, a leftover). Decide, then start it again. While nothing needs you it keeps running, so do not wait for it to end.";

/// The session start line when the hook form starts the watcher.
pub const HOOK_WATCH_LINE: &str = "Vigil watches the background processes of this session. Its watcher starts by itself (a hook) after your shell calls and when you stop, stays silent while things are busy or end cleanly, and wakes you with a check-in only when something needs your decision (an idle process an agent waits on, a wait that cannot complete, a leftover). Do not run `vigil watch` yourself.";

/// How long the hook form's watcher runs before it ends, by default.
pub const HOOK_WATCH_SECS: u64 = 24 * 3600 - 300;

pub(crate) fn watch_line(by_hook: bool, sid: &str) -> String {
    if by_hook {
        HOOK_WATCH_LINE.to_string()
    } else {
        WATCH_LINE.replace("{sid}", sid)
    }
}

/// Whether Claude Code's settings start the watcher through the hook form.
pub fn hook_form(cwd: &str) -> bool {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut files = Vec::new();
    let config = env("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let h = crate::paths::home();
            (!h.is_empty()).then(|| std::path::PathBuf::from(h).join(".claude"))
        });
    if let Some(c) = config {
        files.push(c.join("settings.json"));
    }
    let project = env("CLAUDE_PROJECT_DIR").unwrap_or_else(|| cwd.to_string());
    if !project.is_empty() {
        let p = std::path::PathBuf::from(crate::paths::native(&project)).join(".claude");
        files.push(p.join("settings.json"));
        files.push(p.join("settings.local.json"));
    }
    files.iter().any(|f| {
        std::fs::read_to_string(f)
            .ok()
            .and_then(|t| json::parse(&t).ok())
            .is_some_and(|v| starts_watcher(&v))
    })
}

/// True when settings hold an `asyncRewake` command hook running `vigil hook watch`.
pub fn starts_watcher(settings: &Value) -> bool {
    let Some(Value::Object(events)) = settings.get("hooks") else {
        return false;
    };
    let list = |v: Option<&Value>| v.and_then(Value::as_array).unwrap_or_default().to_vec();
    events.iter().any(|(_, entries)| {
        list(Some(entries)).iter().any(|e| {
            list(e.get("hooks")).iter().any(|h| {
                if !store::b(h, "asyncRewake") {
                    return false;
                }
                let mut words: Vec<String> = s(h, "command")
                    .split_whitespace()
                    .map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_string())
                    .collect();
                words.extend(
                    list(h.get("args"))
                        .iter()
                        .filter_map(|a| a.as_str().map(str::to_string)),
                );
                words.windows(3).any(|w| {
                    let prog = crate::paths::file_name(&w[0]).to_ascii_lowercase();
                    (prog == "vigil" || prog == "vigil.exe") && w[1] == "hook" && w[2] == "watch"
                }) || {
                    let joined = words.join(" ").to_ascii_lowercase();
                    joined.contains("vigil") && joined.contains(" hook watch")
                }
            })
        })
    })
}

/// `vigil hook watch`: the watcher in hook form (`asyncRewake`).
pub fn watch_hook(stdin: &str, budget: u64) -> crate::watch::Outcome {
    let quiet = || crate::watch::Outcome {
        text: String::new(),
        code: 0,
    };
    let Ok(v) = json::parse(stdin) else {
        return quiet();
    };
    let sid = {
        let a = s(&v, "session_id");
        if a.is_empty() {
            s(&v, "conversationId")
        } else {
            a
        }
    };
    let agent = {
        let a = s(&v, "agent_id");
        if a.is_empty() {
            s(&v, "subagentId")
        } else {
            a
        }
    };
    if !store::safe_name(&sid) || !agent.is_empty() {
        return quiet();
    }
    let st = Store::open();
    std::panic::catch_unwind(|| {
        crate::watch::watch(
            &st,
            &crate::watch::Options {
                session: Some(sid.clone()),
                project_root: None,
                once: false,
                hook_budget: Some(budget),
            },
        )
    })
    .unwrap_or_else(|_| quiet())
}

/// Run one hook with automatic host detection.
pub fn run(event: &str, stdin: &str) -> String {
    run_for_host(event, stdin, None)
}

/// Run one hook with an optional explicit `--host <agy|claude|generic>` override.
pub fn run_for_host(event: &str, stdin: &str, explicit_host: Option<HostKind>) -> String {
    let st = Store::open();
    let agy_fallback = explicit_host == Some(HostKind::Agy)
        || json::parse(stdin).ok().is_some_and(|v| is_agy_payload(&v));
    let out = std::panic::catch_unwind(|| handle(&st, event, stdin, explicit_host))
        .ok()
        .flatten();
    out.unwrap_or_else(|| {
        if agy_fallback && matches!(event, "pre-tool" | "stop") {
            agy_allow()
        } else {
            "{}".to_string()
        }
    })
}

/// Handle one hook event directly against `st` (used by tests and [`run_for_host`]).
pub fn handle(
    st: &Store,
    event: &str,
    stdin: &str,
    explicit_host: Option<HostKind>,
) -> Option<String> {
    let raw = json::parse(stdin).ok()?;
    let host = resolve_host(explicit_host, &raw);
    let agy = host == HostKind::Agy;
    let v = if agy {
        normalize_agy(&raw)
    } else {
        raw.clone()
    };
    let sid = s(&v, "session_id");
    if !store::safe_name(&sid) {
        return agy.then(|| match event {
            "pre-tool" | "stop" => agy_allow(),
            _ => "{}".to_string(),
        });
    }
    let now = store::now();
    let agent = match s(&v, "agent_id") {
        a if a.is_empty() => "main".to_string(),
        a if store::safe_name(&a) => a,
        _ => return None,
    };
    let agent_type = s(&v, "agent_type");
    let cwd = s(&v, "cwd");
    match event {
        "session-start" => {
            let out = session_start(st, &sid, &cwd, now, host);
            if agy {
                Some(
                    out.as_deref()
                        .and_then(extract_context)
                        .map(|t| agy_inject(&t))
                        .unwrap_or_else(|| "{}".to_string()),
                )
            } else {
                out
            }
        }
        "session-end" => {
            let mut ss = Session::load(st, &sid).unwrap_or(Session {
                id: sid.clone(),
                host: host.as_str().to_string(),
                project: cwd.clone(),
                started: now,
                ..Session::default()
            });
            ss.ended = now;
            let _ = ss.save(st);
            end_session_waiters(st, &sid, now);
            crate::poll::clear_session(st, &sid);
            None
        }
        "pre-tool" => {
            ensure_session(st, &sid, &cwd, now, host);
            active(st, &sid, &agent);
            pre_tool(st, &v, &sid, &agent, &agent_type, now);
            agy.then(agy_allow)
        }
        "post-tool" => {
            ensure_session(st, &sid, &cwd, now, host);
            active(st, &sid, &agent);
            let out = post_tool(st, &v, &sid, &agent, &agent_type, &cwd, now, host);
            if agy {
                if let Some(ctx) = out.as_deref().and_then(extract_context) {
                    enqueue_agy(st, &sid, &ctx, now);
                }
                Some("{}".to_string())
            } else {
                out
            }
        }
        "stop" | "subagent-stop" => {
            ensure_session(st, &sid, &cwd, now, host);
            handle_stop(
                st,
                &raw,
                &v,
                event,
                &sid,
                &agent,
                &agent_type,
                &cwd,
                now,
                agy,
            )
        }
        "prompt-submit" | "pre-invocation" => {
            ensure_session(st, &sid, &cwd, now, host);
            handle_prompt(st, &raw, &v, &sid, &cwd, now, agy)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_stop(
    st: &Store,
    raw: &Value,
    v: &Value,
    event: &str,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cwd: &str,
    now: u64,
    agy: bool,
) -> Option<String> {
    if agy {
        let term = s(raw, "terminationReason");
        if (!term.is_empty() && term != "NO_TOOL_CALL") || store::b(raw, "continuationActive") {
            return Some(agy_allow());
        }
    }
    if event == "subagent-stop" && !agy && agent_type.is_empty() {
        return None;
    }
    stopped(st, v, sid, agent, agent_type, now);
    let block = |reason: String| {
        let safe = crate::evidence::defang(&reason);
        Value::obj(vec![
            (
                "decision",
                Value::str(if agy { "continue" } else { "block" }),
            ),
            ("reason", Value::String(safe)),
        ])
        .to_json()
    };
    if event != "stop" {
        let held = subagent_hold(st, v, sid, agent, now);
        if held.is_none() && agent != "main" {
            let mut w = Waiter::load(st, sid, agent);
            if !w.waits() {
                w.ended_at = now;
                let _ = w.save(st);
                crate::poll::clear_agent(st, sid, agent);
            }
        }
        return held.map(block);
    }
    if let Some(t) = hook_checkin(st, sid, cwd, now, true, agy) {
        return Some(block(format!(
            "Before you stop, decide these (kill what is stuck or no longer needed; `vigil expect` or `vigil keep` what should go on):\n\n{t}"
        )));
    }
    if !agy && hook_form(cwd) {
        return None;
    }
    let mut left: Vec<String> = Waiter::load(st, sid, "main")
        .waiting_on
        .into_iter()
        .filter(|id| {
            Group::load(st, id).is_some_and(|g| g.kind == "shell")
                && !crate::model::Decision::load(st, id).kept(now)
        })
        .collect();
    left.sort();
    if left.is_empty() || watch_running(st, sid) {
        return agy.then(agy_allow);
    }
    let key = format!("nowatch@{sid}@{}", left.join(","));
    if detect::told(st, &key) {
        return agy.then(agy_allow);
    }
    detect::mark_told(st, &key, now);
    Some(block(format!(
        "You are stopping with background work still running ({}) and no Vigil watcher: once you stop, nothing tells you if it goes idle or gets stuck. Kill what is no longer needed (`vigil kill <id>`), or run `vigil watch --session {sid}` in the background and then stop: it stays silent while they are busy and finishes with a check-in when one needs your decision.",
        left.join(", ")
    )))
}

fn handle_prompt(
    st: &Store,
    raw: &Value,
    v: &Value,
    sid: &str,
    cwd: &str,
    now: u64,
    agy: bool,
) -> Option<String> {
    let mut queued = if agy { drain_agy(st, sid) } else { Vec::new() };
    let inv = raw
        .get("invocationNum")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if agy && inv > 0 {
        return Some(if queued.is_empty() {
            "{}".to_string()
        } else {
            agy_inject(&queued.join("\n\n"))
        });
    }
    let prompt = s(v, "prompt");
    if let Some((task, status)) = notification(&prompt) {
        if store::safe_name(&task) {
            if let Some(mut g) = Group::load(st, &task) {
                g.finished = status;
                g.finished_at = now;
                let _ = g.save(st);
            } else if task != "main" {
                let mut w = Waiter::load(st, sid, &task);
                w.ended_at = now;
                let _ = w.save(st);
                crate::poll::clear_agent(st, sid, &task);
            }
        }
    }
    active(st, sid, "main");
    let check = hook_checkin(st, sid, cwd, now, false, agy);
    if agy {
        if let Some(t) = check {
            queued.insert(0, t);
        }
        Some(if queued.is_empty() {
            "{}".to_string()
        } else {
            agy_inject(&queued.join("\n\n"))
        })
    } else {
        check.map(|t| context("UserPromptSubmit", &t))
    }
}

#[cfg(test)]
mod tests {
    use super::starts_watcher;

    #[test]
    fn finds_the_hook_form_in_settings() {
        let yes = [
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook watch","asyncRewake":true,"timeout":86400}]}]}}"#,
            r#"{"hooks":{"PostToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"C:\\Users\\me\\.cargo\\bin\\vigil.exe","args":["hook","watch"],"asyncRewake":true}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"\"/Users/me/My Tools/vigil\" hook watch --for 2h","asyncRewake":true}]}]}}"#,
        ];
        for s in yes {
            assert!(starts_watcher(&crate::json::parse(s).unwrap()), "{s}");
        }
        let no = [
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook watch","async":true}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook stop"}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook stop","asyncRewake":true}]}]}}"#,
            r#"{"permissions":{}}"#,
            r#"{"hooks":[]}"#,
        ];
        for s in no {
            assert!(!starts_watcher(&crate::json::parse(s).unwrap()), "{s}");
        }
    }
}
