//! `vigil hook <event>`: Claude Code hook input on stdin, local file writes
//! only (SPEC.md section 12). A hook never fails Claude: on any problem it
//! prints `{}` and exits 0.
//!
//! The fields `backgroundTaskId`, `backgroundOutputPath` (Bash
//! tool_response) and `background_tasks` (Stop, SubagentStop) are not in
//! Claude Code's public docs; they were seen in 2.1.337. Without them the
//! scan (`vigil scan`) still finds task shells by their output files.

use crate::activity;
use crate::detect::{self, Scope};
use crate::evidence;
use crate::json::{self, Value};
use crate::model::{Group, Member, Session, Waiter};
use crate::procs::{self, Snapshot};
use crate::shell;
use crate::store::{self, s, u, Store};
use crate::sys;

/// Hook-time check-ins for an active main agent: at most this often.
pub const HOOK_CHECK_SECS: u64 = 60;

/// The session start line when the agent starts the watcher by hand.
pub const WATCH_LINE: &str = "Vigil watches the background processes of this session. When you start background work, also run `vigil watch --session {sid}` in the background, once: it stays silent while things are busy or end cleanly, and finishes only with a check-in when something needs your decision (an idle process an agent waits on, a wait that cannot complete, a leftover). Decide, then start it again. While nothing needs you it keeps running, so do not wait for it to end.";

/// The session start line when the hook form starts the watcher.
pub const HOOK_WATCH_LINE: &str = "Vigil watches the background processes of this session. Its watcher starts by itself (a hook) after your shell calls and when you stop, stays silent while things are busy or end cleanly, and wakes you with a check-in only when something needs your decision (an idle process an agent waits on, a wait that cannot complete, a leftover). Do not run `vigil watch` yourself.";

/// How long the hook form's watcher runs before it ends, by default: its
/// hook entry's `timeout` (a day, in the README's snippet) less five
/// minutes, so it ends on its own before Claude Code ends it.
pub const HOOK_WATCH_SECS: u64 = 24 * 3600 - 300;

fn watch_line(by_hook: bool, sid: &str) -> String {
    if by_hook {
        HOOK_WATCH_LINE.to_string()
    } else {
        WATCH_LINE.replace("{sid}", sid)
    }
}

/// Whether Claude Code's settings start the watcher through the hook form:
/// a command hook with `asyncRewake` that runs `vigil hook watch`, in the
/// user's settings (`$CLAUDE_CONFIG_DIR`, else `~/.claude`) or the
/// project's (`.claude/settings.json`, `.claude/settings.local.json` under
/// `$CLAUDE_PROJECT_DIR`, else the hook's `cwd`). Read, never written.
/// Managed settings and plugins are not read: there the agent is told to
/// start the watcher by hand, and a second watcher is refused.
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

/// The settings hold a command hook with `asyncRewake` that runs
/// `vigil hook watch` (as one command line, or a program and its `args`).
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
                    // A path with spaces, split above: the program's last word.
                    let joined = words.join(" ").to_ascii_lowercase();
                    joined.contains("vigil") && joined.contains(" hook watch")
                }
            })
        })
    })
}

/// `vigil hook watch`: the watcher in hook form, run by Claude Code as an
/// `asyncRewake` hook after the main agent's shell calls and at its stop
/// (SPEC.md section 10). It runs while the session's work runs, ends
/// silently (exit 0) when all of it ended with nothing to decide, and exits
/// with `watch::REWAKE` (2) and the check-in when a decision is due, which
/// wakes the main agent at once. A sub-agent's hook call does not start one:
/// check-ins are the main agent's.
pub fn watch_hook(stdin: &str, budget: u64) -> crate::watch::Outcome {
    let quiet = || crate::watch::Outcome {
        text: String::new(),
        code: 0,
    };
    let Ok(v) = json::parse(stdin) else {
        return quiet();
    };
    let sid = s(&v, "session_id");
    if !store::safe_name(&sid) || !s(&v, "agent_id").is_empty() {
        return quiet();
    }
    let st = Store::open();
    std::panic::catch_unwind(|| {
        crate::watch::watch(
            &st,
            &crate::watch::Options {
                session: Some(sid.clone()),
                once: false,
                hook_budget: Some(budget),
            },
        )
    })
    .unwrap_or_else(|_| quiet())
}

fn context(event: &str, text: &str) -> String {
    Value::obj(vec![(
        "hookSpecificOutput",
        Value::obj(vec![
            ("hookEventName", Value::str(event)),
            ("additionalContext", Value::str(text)),
        ]),
    )])
    .to_json()
}

fn is_agy(v: &Value) -> bool {
    v.get("hookEventName").is_some()
        || v.get("conversationId").is_some()
        || v.get("toolCall").is_some()
}

fn agy_inject(text: &str) -> String {
    Value::obj(vec![(
        "injectSteps",
        Value::Array(vec![Value::obj(vec![(
            "systemMessage",
            Value::obj(vec![("systemMessage", Value::str(text))]),
        )])]),
    )])
    .to_json()
}

fn agy_allow() -> String {
    Value::obj(vec![("decision", Value::str("allow"))]).to_json()
}

fn agy_cwd(v: &Value) -> String {
    let cwd = s(v, "cwd");
    if !cwd.is_empty() {
        return cwd;
    }
    v.get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Turn an AGY task id (which may look like `<conv-id>/task-56`) into a safe
/// file stem for Vigil's store.
fn sanitize_task_id(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .trim_end_matches(['.', ',', ';', ')', ']', '"'])
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    clean.trim_matches('.').to_string()
}

/// Extract a background task id and optional log path from an AGY tool response
/// (structured object or plain-text output).
fn agy_response_task(v: &Value, tc: &Value) -> (String, String) {
    let resp = v
        .get("toolResponse")
        .or_else(|| v.get("toolResult"))
        .or_else(|| v.get("response"))
        .or_else(|| v.get("result"))
        .or_else(|| tc.get("response"))
        .or_else(|| tc.get("result"));
    let Some(resp) = resp else {
        return (String::new(), String::new());
    };
    let first_str = |keys: &[&str]| {
        keys.iter()
            .map(|k| s(resp, k))
            .find(|v| !v.is_empty())
            .unwrap_or_default()
    };
    let mut task = first_str(&[
        "backgroundTaskId",
        "taskId",
        "TaskId",
        "commandId",
        "CommandId",
    ]);
    let mut path = first_str(&[
        "backgroundOutputPath",
        "outputPath",
        "OutputPath",
        "logPath",
        "LogPath",
    ]);
    let text = resp
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| first_str(&["output", "text", "content", "stdout"]));
    if !text.is_empty() {
        let low = text.to_ascii_lowercase();
        if task.is_empty() {
            if let Some(at) = low.find("task id:") {
                let after = text[at + "task id:".len()..].trim_start();
                if let Some(tok) = after.split_whitespace().next() {
                    task = tok.to_string();
                }
            }
        }
        if path.is_empty() {
            if let Some(at) = text.find("file://") {
                let uri = text[at + "file://".len()..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                let p = if cfg!(windows) {
                    uri.strip_prefix('/').unwrap_or(uri).replace('/', "\\")
                } else {
                    uri.to_string()
                };
                if !p.is_empty() {
                    path = p;
                }
            }
        }
    }
    (sanitize_task_id(&task), path)
}

/// Normalize an AGY camelCase hook payload into the shape Vigil's hook handlers read.
fn normalize_agy(v: &Value) -> Value {
    let mut fields: Vec<(String, Value)> = Vec::new();
    let sid = s(v, "conversationId");
    if !sid.is_empty() {
        fields.push(("session_id".into(), Value::str(&sid)));
    }
    let cwd = agy_cwd(v);
    if !cwd.is_empty() {
        fields.push(("cwd".into(), Value::str(&cwd)));
    }
    let prompt = s(v, "lastUserInput");
    if !prompt.is_empty() {
        fields.push(("prompt".into(), Value::str(&prompt)));
    }
    if let Some(tc) = v.get("toolCall") {
        let name = s(tc, "name");
        if !name.is_empty() {
            fields.push(("tool_name".into(), Value::str(&name)));
        }
        let tid = s(tc, "id");
        if !tid.is_empty() {
            fields.push(("tool_use_id".into(), Value::str(&tid)));
        }
        let mut is_bg = false;
        if let Some(args) = tc.get("args") {
            let mut input_fields = Vec::new();
            let cmd = {
                let c = s(args, "CommandLine");
                if c.is_empty() {
                    s(args, "command")
                } else {
                    c
                }
            };
            if !cmd.is_empty() {
                input_fields.push(("command".into(), Value::str(&cmd)));
            }
            let desc = {
                let d = s(args, "toolSummary");
                if d.is_empty() {
                    s(args, "description")
                } else {
                    d
                }
            };
            if !desc.is_empty() {
                input_fields.push(("description".into(), Value::str(&desc)));
            }
            if store::b(args, "IsDaemon") || store::b(args, "run_in_background") {
                is_bg = true;
                input_fields.push(("run_in_background".into(), Value::Bool(true)));
            }
            fields.push(("tool_input".into(), Value::Object(input_fields)));
        }
        let (mut task_id, out_path) = agy_response_task(v, tc);
        if task_id.is_empty() && is_bg {
            let fallback = if !tid.is_empty() {
                sanitize_task_id(&format!("agy-{tid}"))
            } else {
                String::new()
            };
            if store::safe_name(&fallback) {
                task_id = fallback;
            }
        }
        if !task_id.is_empty() || !out_path.is_empty() {
            let mut resp_fields = Vec::new();
            if !task_id.is_empty() {
                resp_fields.push(("backgroundTaskId".into(), Value::str(&task_id)));
            }
            if !out_path.is_empty() {
                resp_fields.push(("backgroundOutputPath".into(), Value::str(&out_path)));
            }
            fields.push(("tool_response".into(), Value::Object(resp_fields)));
        }
    }
    Value::Object(fields)
}

fn extract_context(reply: &str) -> Option<String> {
    let v = json::parse(reply).ok()?;
    v.get("hookSpecificOutput")
        .and_then(|h| h.get("additionalContext"))
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string)
}

const AGY_QUEUE_DIR: &str = "agy-queue";
const AGY_QUEUE_MAX: usize = 16;

/// Store a `post-tool` context message for an AGY conversation so the next
/// `PreInvocation` hook can deliver it via `injectSteps`.
fn enqueue_agy(st: &Store, sid: &str, text: &str, now: u64) {
    let text = text.trim();
    if text.is_empty() || !store::safe_name(sid) {
        return;
    }
    let mut items = st
        .read(AGY_QUEUE_DIR, sid)
        .map(|v| store::strs(&v, "items"))
        .unwrap_or_default();
    items.push(text.to_string());
    if items.len() > AGY_QUEUE_MAX {
        let drop_n = items.len() - AGY_QUEUE_MAX;
        items.drain(..drop_n);
    }
    let _ = st.write(
        AGY_QUEUE_DIR,
        sid,
        &Value::obj(vec![
            ("at", Value::uint(now)),
            ("items", store::str_array(&items)),
        ]),
    );
}

/// Drain and delete any queued AGY messages for `sid`.
fn drain_agy(st: &Store, sid: &str) -> Vec<String> {
    if !store::safe_name(sid) {
        return Vec::new();
    }
    let Some(v) = st.read(AGY_QUEUE_DIR, sid) else {
        return Vec::new();
    };
    st.remove(AGY_QUEUE_DIR, sid);
    store::strs(&v, "items")
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Run one hook. Returns what to print.
pub fn run(event: &str, stdin: &str) -> String {
    let st = Store::open();
    let agy_fallback = json::parse(stdin).ok().is_some_and(|v| is_agy(&v));
    let out = std::panic::catch_unwind(|| handle(&st, event, stdin))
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

fn handle(st: &Store, event: &str, stdin: &str) -> Option<String> {
    let raw = json::parse(stdin).ok()?;
    let agy = is_agy(&raw);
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
            let out = session_start(st, &sid, &cwd, now, agy);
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
            if let Some(mut ss) = Session::load(st, &sid) {
                ss.ended = now;
                let _ = ss.save(st);
            }
            crate::poll::clear_session(st, &sid);
            None
        }
        "pre-tool" => {
            active(st, &sid, &agent);
            pre_tool(st, &v, &sid, &agent, &agent_type, now);
            if agy {
                Some(agy_allow())
            } else {
                None
            }
        }
        "post-tool" => {
            active(st, &sid, &agent);
            let out = post_tool(st, &v, &sid, &agent, &agent_type, &cwd, now, agy);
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
            if agy {
                let term = s(&raw, "terminationReason");
                if (!term.is_empty() && term != "NO_TOOL_CALL")
                    || store::b(&raw, "continuationActive")
                {
                    return Some(agy_allow());
                }
            }
            if event == "subagent-stop" && agent_type.is_empty() {
                return None; // Claude Code's own helper agents
            }
            stopped(st, &v, &sid, &agent, &agent_type, now);
            let block = |reason: String| {
                if agy {
                    Value::obj(vec![
                        ("decision", Value::str("continue")),
                        ("reason", Value::str(reason)),
                    ])
                    .to_json()
                } else {
                    Value::obj(vec![
                        ("decision", Value::str("block")),
                        ("reason", Value::str(reason)),
                    ])
                    .to_json()
                }
            };
            if event != "stop" {
                let held = subagent_hold(st, &v, &sid, &agent, now);
                if held.is_none() && agent != "main" {
                    let mut w = Waiter::load(st, &sid, &agent);
                    if !w.waits() {
                        w.ended_at = now;
                        let _ = w.save(st);
                        crate::poll::clear_agent(st, &sid, &agent);
                    }
                }
                return held.map(block);
            }
            // The main agent is about to stop: what is due a decision is
            // said now, once, instead of waiting for someone to look.
            if let Some(t) = hook_checkin(st, &sid, &cwd, now, true, agy) {
                return Some(block(format!(
                    "Before you stop, decide these (kill what is stuck or no longer needed; `vigil expect` or `vigil keep` what should go on):\n\n{t}"
                )));
            }
            // The hook form starts a watcher at this very stop: nothing is
            // left unwatched once the agent is quiet. AGY has no asyncRewake hook.
            if !agy && hook_form(&cwd) {
                return None;
            }
            // Nothing is due yet, but once the agent has stopped no hook
            // runs: only a watcher can say that a task went idle (8 Dec: a
            // shell sat idle for 12 minutes until the user wrote). Asked
            // once for each set of running tasks.
            let mut left: Vec<String> = Waiter::load(st, &sid, "main")
                .waiting_on
                .into_iter()
                .filter(|id| {
                    Group::load(st, id).is_some_and(|g| g.kind == "shell")
                        && !crate::model::Decision::load(st, id).kept(now)
                })
                .collect();
            left.sort();
            if left.is_empty() || watch_running(st, &sid) {
                return if agy { Some(agy_allow()) } else { None };
            }
            let key = format!("nowatch@{sid}@{}", left.join(","));
            if detect::told(st, &key) {
                return if agy { Some(agy_allow()) } else { None };
            }
            detect::mark_told(st, &key, now);
            Some(block(format!(
                "You are stopping with background work still running ({}) and no Vigil watcher: once you stop, nothing tells you if it goes idle or gets stuck. Kill what is no longer needed (`vigil kill <id>`), or run `vigil watch --session {sid}` in the background and then stop: it stays silent while they are busy and finishes with a check-in when one needs your decision.",
                left.join(", ")
            )))
        }
        "prompt-submit" | "pre-invocation" => {
            let mut queued = if agy { drain_agy(st, &sid) } else { Vec::new() };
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
            let prompt = s(&v, "prompt");
            if let Some((task, status)) = notification(&prompt) {
                if store::safe_name(&task) {
                    if let Some(mut g) = Group::load(st, &task) {
                        g.finished = status;
                        g.finished_at = now;
                        let _ = g.save(st);
                    } else if task != "main" {
                        // A sub-agent completion notification: mark the agent
                        // ended so any polling finding dies with it.
                        let mut w = Waiter::load(st, &sid, &task);
                        w.ended_at = now;
                        let _ = w.save(st);
                        crate::poll::clear_agent(st, &sid, &task);
                    }
                }
            }
            active(st, &sid, "main");
            let check = hook_checkin(st, &sid, &cwd, now, false, agy);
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
        _ => None,
    }
}

/// `<task-id>` and `<status>` of a `<task-notification>` prompt.
pub fn notification(prompt: &str) -> Option<(String, String)> {
    if !prompt.trim_start().starts_with("<task-notification>") {
        return None;
    }
    let tag = |name: &str| -> Option<String> {
        let open = format!("<{name}>");
        let close = format!("</{name}>");
        let a = prompt.find(&open)? + open.len();
        let b = prompt[a..].find(&close)? + a;
        Some(prompt[a..b].trim().to_string())
    };
    let task = tag("task-id")?;
    let status = tag("status").unwrap_or_else(|| "event".into());
    Some((task, status))
}

/// The agent is working again: it no longer waits.
fn active(st: &Store, sid: &str, agent: &str) {
    let mut w = Waiter::load(st, sid, agent);
    if w.stopped_at > 0 || w.ended_at > 0 || !w.waiting_on.is_empty() || !w.subagents.is_empty() {
        w.stopped_at = 0;
        w.ended_at = 0;
        w.waiting_on.clear();
        w.subagents.clear();
        let _ = w.save(st);
    }
}

fn claude_ancestor() -> Option<sys::ProcInfo> {
    if let Some(pid) = std::env::var("CLAUDE_PID")
        .ok()
        .and_then(|p| p.parse().ok())
    {
        if let Some(p) = sys::info(pid) {
            return Some(p);
        }
    }
    let mut pid = std::process::id() as i32;
    for _ in 0..8 {
        let p = sys::info(pid)?;
        if p.ppid <= 1 {
            return None;
        }
        let parent = sys::info(p.ppid)?;
        if procs::is_claude(&parent) {
            return Some(parent);
        }
        pid = parent.pid;
    }
    None
}

fn ensure_session(st: &Store, sid: &str, cwd: &str, now: u64) -> Session {
    if let Some(s) = Session::load(st, sid) {
        return s;
    }
    let c = claude_ancestor();
    let s = Session {
        id: sid.to_string(),
        project: cwd.to_string(),
        claude_pid: c.as_ref().map(|p| p.pid).unwrap_or(0),
        claude_start_us: c.as_ref().map(|p| p.start_us).unwrap_or(0),
        claude_start_id: c.as_ref().map(|p| p.identity()).unwrap_or(0),
        started: now,
        ..Session::default()
    };
    let _ = s.save(st);
    s
}

fn session_start(st: &Store, sid: &str, cwd: &str, now: u64, agy: bool) -> Option<String> {
    let c = claude_ancestor();
    let mut s = Session::load(st, sid).unwrap_or(Session {
        id: sid.to_string(),
        started: now,
        ..Session::default()
    });
    s.project = cwd.to_string();
    s.ended = 0;
    if let Some(c) = c {
        s.claude_pid = c.pid;
        s.claude_start_us = c.start_us;
        s.claude_start_id = c.identity();
    }
    let _ = s.save(st);
    // Call records whose call never returned (it was cut off).
    for name in st.list("calls") {
        let at = st.read("calls", &name).map(|c| u(&c, "at")).unwrap_or(0);
        if now.saturating_sub(at) > PENDING_SECS {
            st.remove("calls", &name);
        }
    }
    let mut text = watch_line(!agy && hook_form(cwd), sid);
    // What this session itself still has running, and when this was said:
    // a resumed session needs to know, and Claude Code was seen to leave
    // out a start line identical to one already in the conversation (8
    // Dec: the line was shown on the first start and on no later resume).
    let mine: Vec<String> = Group::all(st)
        .into_iter()
        .filter(|g| g.session == sid && g.kind == "shell")
        .filter(|g| {
            let a = crate::model::Activity::load(st, &g.id);
            a.gone_at == 0 && g.finished.is_empty()
        })
        .map(|g| format!("{} \"{}\"", g.id, g.purpose))
        .collect();
    text.push_str(&format!(
        "\n\nAs of {}: {}",
        crate::kill::utc(now),
        if mine.is_empty() {
            "nothing of this session is being watched.".to_string()
        } else {
            format!(
                "this session still has {} running (`vigil list` shows their state): {}.",
                mine.len(),
                mine.join(", ")
            )
        }
    ));
    // Leftovers of ended sessions in this project, from their last samples.
    let mut left = Vec::new();
    for g in Group::all(st) {
        if g.session == sid || g.project != cwd || g.project.is_empty() {
            continue;
        }
        let a = crate::model::Activity::load(st, &g.id);
        if a.gone_at > 0 || a.sampled_at == 0 {
            continue;
        }
        if detect::session_alive(st, &g.session, now) {
            continue;
        }
        let alive = a.alive.iter().any(|e| {
            let mut it = e.split(':');
            let pid: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let start_us: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let start_id: u64 = it
                .nth(2)
                .and_then(|x| x.parse().ok())
                .filter(|&v| v != 0)
                .unwrap_or(start_us);
            detect::same_process(pid, start_id)
        });
        if alive {
            left.push(format!(
                "- {} \"{}\" ({}, session {} ended), idle {}",
                g.id,
                g.purpose,
                g.class,
                detect::short(&g.session),
                crate::model::fmt_duration(a.idle_for(now))
            ));
        }
    }
    if !left.is_empty() {
        text.push_str("\n\nStill running from earlier sessions in this project; decide whether each is stuck (`vigil show <id>`, then `vigil keep <id>` or `vigil kill <id>`):\n");
        text.push_str(&left.join("\n"));
    }
    Some(context("SessionStart", &text))
}

/// The tools that run a shell command: `Bash` and `PowerShell` (Claude Code)
/// and `run_command` (AGY).
fn shell_tool(tool: &str) -> bool {
    tool == "Bash" || tool == "PowerShell" || tool == "run_command"
}

/// The command leaves a child running that it does not wait for. PowerShell
/// is not read as a shell language: there only `Start-Process` counts.
fn detaches(tool: &str, cmd: &str) -> bool {
    let ps_detach =
        |c: &str| (c.contains("start-process") && !c.contains("-wait")) || c.contains("start-job");
    if tool == "PowerShell" {
        ps_detach(&cmd.to_ascii_lowercase())
    } else if tool == "run_command" && cfg!(windows) {
        ps_detach(&cmd.to_ascii_lowercase()) || shell::detaches_for(tool, cmd)
    } else {
        shell::detaches_for(tool, cmd)
    }
}

/// The pre-tool hook's pid, when pids are handed out in order (Unix). On
/// Windows they are not, so calls are told apart by time alone.
fn pid_mark() -> u64 {
    if cfg!(windows) {
        0
    } else {
        std::process::id() as u64
    }
}

/// Whether a foreground shell call of the session began at or before
/// `started` (seconds) and has not yet returned, by the records the
/// pre-tool hook leaves (`calls/` for a plain call, `pending/` for one that
/// reads as detaching). What started before every such call is not theirs.
pub fn foreground_in_flight(st: &Store, sid: &str, started: u64, now: u64) -> bool {
    let prefix = format!("{sid}-");
    let fresh = |dir: &str, foreground_only: bool| {
        st.list(dir).into_iter().any(|name| {
            name.starts_with(&prefix)
                && st.read(dir, &name).is_some_and(|r| {
                    let at = u(&r, "at");
                    now.saturating_sub(at) <= PENDING_SECS
                        && at <= started.saturating_add(1)
                        && !(foreground_only && store::b(&r, "background"))
                })
        })
    };
    fresh("calls", true) || fresh("pending", true)
}

fn pending_name(sid: &str, tool_use_id: &str) -> String {
    format!("{sid}-{tool_use_id}")
}

fn pre_tool(st: &Store, v: &Value, sid: &str, agent: &str, agent_type: &str, now: u64) {
    let tool = s(v, "tool_name");
    if !shell_tool(&tool) {
        return;
    }
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let cmd = s(&input, "command");
    let tid = s(v, "tool_use_id");
    let background = input
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !detaches(&tool, &cmd) && store::safe_name(&pending_name(sid, &tid)) {
        // When the call began, for the sweep after it returns and for
        // command-based resolution of background daemons after WaitMsBeforeAsync.
        let _ = st.write(
            "calls",
            &pending_name(sid, &tid),
            &Value::obj(vec![
                ("at", Value::uint(now)),
                ("background", Value::Bool(background)),
            ]),
        );
    }
    if detaches(&tool, &cmd) && store::safe_name(&pending_name(sid, &tid)) {
        let _ = st.write(
            "pending",
            &pending_name(sid, &tid),
            &Value::obj(vec![
                ("at", Value::uint(now)),
                // Pids are handed out in order: the call's shell, and so its
                // process group, comes after this hook's pid.
                ("mark", Value::uint(pid_mark())),
                ("session", Value::str(sid)),
                ("agent", Value::str(agent)),
                ("agent_type", Value::str(agent_type)),
                ("cwd", Value::str(s(v, "cwd"))),
                ("command", Value::str(&cmd)),
                ("purpose", Value::str(s(&input, "description"))),
                ("background", Value::Bool(background)),
            ]),
        );
    }
    if !background && shell_tool(&tool) && shell::is_wait_for(&tool, &cmd, &s(v, "cwd")) {
        let mut w = Waiter::load(st, sid, agent);
        w.agent_type = agent_type.to_string();
        w.in_wait_id = tid;
        w.in_wait_command = cmd;
        w.in_wait_since = now;
        let _ = w.save(st);
    }
}

#[allow(clippy::too_many_arguments)]
fn post_tool(
    st: &Store,
    v: &Value,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cwd: &str,
    now: u64,
    agy: bool,
) -> Option<String> {
    let tool = s(v, "tool_name");
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let resp = v.get("tool_response").cloned().unwrap_or(Value::Null);
    let tid = s(v, "tool_use_id");
    let mut registered = false;
    let mut poll_note = None;
    if shell_tool(&tool) {
        // When a plain call began (the pre-tool hook's record).
        let call_rec = st.read("calls", &pending_name(sid, &tid));
        let call_began = call_rec.as_ref().map(|c| u(c, "at")).unwrap_or(0);
        let call_was_bg = call_rec.as_ref().is_some_and(|c| store::b(c, "background"));
        let mut w = Waiter::load(st, sid, agent);
        if !w.in_wait_id.is_empty() && w.in_wait_id == tid {
            w.in_wait_id.clear();
            w.in_wait_command.clear();
            w.in_wait_since = 0;
            let _ = w.save(st);
        }
        let task = s(&resp, "backgroundTaskId");
        let cmd = s(&input, "command");
        if shell::runs_vigil_watch(&cmd) {
            // Vigil's own watcher: not a watched group.
        } else if store::safe_name(&task) {
            let s0 = ensure_session(st, sid, cwd, now);
            let g = Group {
                id: task.clone(),
                class: "task".into(),
                kind: "shell".into(),
                session: sid.to_string(),
                agent: agent.to_string(),
                agent_type: agent_type.to_string(),
                project: if cwd.is_empty() {
                    s0.project
                } else {
                    cwd.to_string()
                },
                purpose: s(&input, "description"),
                command: cmd.clone(),
                output: s(&resp, "backgroundOutputPath"),
                registered: if call_began > 0 { call_began } else { now },
                ..Group::default()
            };
            st.remove("calls", &pending_name(sid, &tid));
            if Group::load(st, &task).is_none() {
                let _ = g.save(st);
                registered = true;
            }
        } else if detaches(&tool, &cmd) {
            let own = pending_name(sid, &tid);
            let records = pending_records(st, sid);
            let window = match records.iter().find(|(n, _)| *n == own) {
                Some((_, p)) => Window::of(p, &records),
                None => Window {
                    pre: now.saturating_sub(600),
                    until: u64::MAX,
                    mark: 0,
                    next_mark: 0,
                    proof_only: false,
                },
            };
            st.remove("pending", &own);
            ensure_session(st, sid, cwd, now);
            registered = register_detached(
                st,
                sid,
                agent,
                agent_type,
                cwd,
                &cmd,
                &s(&input, "description"),
                window,
                now,
            ) > 0;
        } else {
            // A command that does not read as detaching can still leave a
            // process behind (8 Dec: `node -e "spawn(..., {detached: true})"`
            // and `cmd /c "start /b ..."` left a ping each that no hook
            // registered). After every returned call: an orphan started
            // since the call began that carries this session's id and is in
            // no group is this session's leftover. Only since the call
            // began: Claude Code's own helpers (MCP servers) carry the id
            // too, and start with the session.
            let own = pending_name(sid, &tid);
            let began = st.read("calls", &own).map(|c| u(&c, "at")).unwrap_or(0);
            st.remove("calls", &own);
            if began > 0 {
                ensure_session(st, sid, cwd, now);
                registered = register_detached(
                    st,
                    sid,
                    agent,
                    agent_type,
                    cwd,
                    &cmd,
                    &s(&input, "description"),
                    Window {
                        pre: began,
                        until: u64::MAX,
                        mark: 0,
                        next_mark: 0,
                        proof_only: true,
                    },
                    now,
                ) > 0;
            }
        }
        // Polling: a short foreground wait, or a timer put in the
        // background, counted per agent (SPEC.md section 17, 11 Dec).
        let timer_in_background = (store::safe_name(&task)
            || store::b(&input, "run_in_background"))
            && shell::is_timer_for(&tool, &cmd);
        let short_wait = call_began > 0
            && !call_was_bg
            && now.saturating_sub(call_began) < crate::poll::short()
            && shell::is_poll_for(&tool, &cmd, cwd);
        if timer_in_background || short_wait {
            poll_note = crate::poll::count(st, sid, agent, agent_type, &cmd, now);
        }
    } else if tool == "Monitor" {
        let task = s(&resp, "taskId");
        if store::safe_name(&task) && Group::load(st, &task).is_none() {
            let s0 = ensure_session(st, sid, cwd, now);
            let timeout = u(&resp, "timeoutMs").max(u(&input, "timeout_ms"));
            let g = Group {
                id: task,
                class: "task".into(),
                kind: "monitor".into(),
                session: sid.to_string(),
                agent: agent.to_string(),
                agent_type: agent_type.to_string(),
                project: if cwd.is_empty() {
                    s0.project
                } else {
                    cwd.to_string()
                },
                purpose: s(&input, "description"),
                command: s(&input, "command"),
                registered: now,
                expires: if timeout > 0 { now + timeout / 1000 } else { 0 },
                ..Group::default()
            };
            let _ = g.save(st);
        }
    }
    // Older background calls' records after this call's own: what this call
    // left running is its own (adversarial run 3, 6 Dec: a later call's
    // worker was claimed by an earlier record and given its command).
    registered |= settle_pending(st, sid, now) > 0;
    if agent != "main" {
        // A sub-agent is told only about its own polling.
        return poll_note.map(|t| context("PostToolUse", &t));
    }
    let mut lines: Vec<String> = poll_note.into_iter().collect();
    if registered {
        if let Some(mut s0) = Session::load(st, sid) {
            // The hook form starts the watcher beside this hook: nothing to
            // ask of the agent.
            if !s0.nudged && !watch_running(st, sid) && (agy || !hook_form(cwd)) {
                s0.nudged = true;
                let _ = s0.save(st);
                lines.push(WATCH_LINE.replace("{sid}", sid));
            }
        }
    }
    if let Some(t) = hook_checkin(st, sid, cwd, now, false, agy) {
        lines.push(t);
    }
    (!lines.is_empty()).then(|| context("PostToolUse", &lines.join("\n\n")))
}

/// Which processes a detaching call may claim: those started from `pre`
/// (seconds) and before `until`, in a process group numbered from `mark`
/// (the pre-tool hook's pid) and before `next_mark` (the session's next
/// detaching call's). 0 marks are unknown.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub pre: u64,
    pub until: u64,
    pub mark: u64,
    pub next_mark: u64,
    /// Only what carries this session's id is taken: the call's command
    /// does not look as if it leaves anything behind, so the folder alone
    /// proves nothing.
    pub proof_only: bool,
}

impl Window {
    /// The window of pending record `p` among the session's `records`. With
    /// marks, process groups tell the calls apart (adversarial run 4, 6 Dec:
    /// a background call's `sleep 8 && nohup server &` started its server
    /// during a later call, which took it); without, start times do.
    fn of(p: &Value, records: &[(String, Value)]) -> Window {
        let at = u(p, "at");
        let mark = u(p, "mark");
        let later = |q: &&(String, Value)| {
            let (t, m) = (u(&q.1, "at"), u(&q.1, "mark"));
            if mark > 0 && m > 0 {
                m != mark && pid_after(m, mark)
            } else {
                t > at
            }
        };
        let next_mark = records
            .iter()
            .filter(later)
            .map(|q| u(&q.1, "mark"))
            .filter(|&m| m > 0 && mark > 0)
            .min_by_key(|&m| (m + PID_RANGE - mark % PID_RANGE) % PID_RANGE)
            .unwrap_or(0);
        let until = if mark > 0 {
            u64::MAX
        } else {
            records
                .iter()
                .filter(later)
                .map(|q| u(&q.1, "at"))
                .min()
                .unwrap_or(u64::MAX)
        };
        Window {
            pre: at,
            until,
            mark,
            next_mark,
            proof_only: false,
        }
    }

    fn holds_group(&self, pgid: u64) -> bool {
        (self.mark == 0 || pid_after(pgid, self.mark))
            && (self.next_mark == 0 || !pid_after(pgid, self.next_mark))
    }
}

/// Pids wrap after 99999 on macOS: a pid less than half the range ahead of
/// another, counting around, was handed out after it.
const PID_RANGE: u64 = 100_000;

/// Whether pid `a` was handed out at or after pid `b`.
fn pid_after(a: u64, b: u64) -> bool {
    (a + PID_RANGE - b % PID_RANGE) % PID_RANGE < PID_RANGE / 2
}

/// The session's pending detach records.
fn pending_records(st: &Store, sid: &str) -> Vec<(String, Value)> {
    let prefix = format!("{sid}-");
    st.list("pending")
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .filter_map(|name| st.read("pending", &name).map(|p| (name, p)))
        .collect()
}

/// Register children a returned call left running (maintainer's decision, 6 Dec:
/// `&`, `nohup`, `disown` children are the agent's). Survivors are
/// processes started in the call's window, now orphaned, whose process
/// group leader is gone (or that lead their own group, `setsid`), and that
/// run in the call's folder, write to this session's task files, or carry
/// this session's `CLAUDE_CODE_SESSION_ID`.
#[allow(clippy::too_many_arguments)]
pub fn register_detached(
    st: &Store,
    sid: &str,
    agent: &str,
    agent_type: &str,
    cwd: &str,
    cmd: &str,
    purpose: &str,
    window: Window,
    now: u64,
) -> usize {
    let Ok(snap) = Snapshot::take() else { return 0 };
    let since_us = window.pre.saturating_sub(1) * 1_000_000;
    let until_us = window.until.saturating_mul(1_000_000);
    let real = |p: &std::path::Path| {
        if cfg!(windows) {
            return crate::paths::real(&p.to_string_lossy());
        }
        std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string_lossy().into_owned())
    };
    // The call's folder, and every folder the command `cd`s into.
    let mut folders = vec![cwd.to_string(), real(std::path::Path::new(cwd))];
    for d in shell::cd_dirs(cmd) {
        let p = if let Some(rest) = d.strip_prefix("~/") {
            let h = crate::paths::home();
            if h.is_empty() {
                std::path::PathBuf::new()
            } else {
                std::path::PathBuf::from(h).join(rest)
            }
        } else if cfg!(windows) {
            // Git Bash writes `/c/x` for `C:\x`.
            std::path::PathBuf::from(if crate::paths::is_abs(&d) {
                crate::paths::native(&d)
            } else {
                crate::paths::join(cwd, &d)
            })
        } else {
            std::path::Path::new(cwd).join(&d)
        };
        if !p.as_os_str().is_empty() {
            folders.push(real(&p));
        }
    }
    folders.retain(|f| !f.is_empty());
    let task_marker = format!("/{sid}/tasks/");
    // The sweep after a plain call takes only groups registered under no
    // id. (A call that reads as detaching may take a task's group again:
    // the task's record ends with its notification, its leftover does not.)
    let known: std::collections::BTreeSet<i32> = Group::all(st)
        .into_iter()
        .filter(|g| crate::model::Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    let mut groups: std::collections::BTreeMap<i32, Vec<&sys::ProcInfo>> = Default::default();
    for p in snap.mine() {
        if p.start_us < since_us
            || p.pgid <= 0
            || (window.proof_only && known.contains(&p.pgid))
            || !window.holds_group(p.pgid as u64)
            || (p.ppid > 1 && snap.procs.get(&p.ppid).is_some_and(|pp| pp.pgid != p.pgid))
        {
            continue;
        }
        // This session's id in its environment is proof it came from here.
        // Another id is not proof against: the variable is fixed at exec and
        // need not follow `/clear` or a resume.
        let this_session = sys::env_var(p.pid, "CLAUDE_CODE_SESSION_ID").as_deref() == Some(sid);
        // Without pid marks (Windows) the end of a call's window is the
        // second the next call began, and calls sent together begin in the
        // same second: two detached children were claimed by no call (8
        // Dec). A child carrying this session's id is this session's, so
        // the first call to see it takes it; the others find it registered.
        if p.start_us >= until_us && !(window.mark == 0 && cfg!(windows) && this_session) {
            continue;
        }
        if snap.procs.contains_key(&p.pgid) && !(p.pgid == p.pid && p.ppid == 1 && this_session) {
            // Its group leader is alive: not left behind, unless it is that
            // leader, orphaned, and of this session (a `setsid` daemon).
            continue;
        }
        let here = this_session
            || (!window.proof_only
                && sys::cwd(p.pid)
                    .is_some_and(|c| folders.iter().any(|f| crate::paths::same(f, &c))));
        let ours = sys::fds(p.pid).is_some_and(|f| {
            procs::outputs(&f).iter().any(|(path, _, _)| {
                if cfg!(windows) {
                    path.replace('\\', "/").contains(&task_marker)
                } else {
                    path.contains(&task_marker)
                }
            })
        });
        if here || (ours && !window.proof_only) {
            groups.entry(p.pgid).or_default().push(p);
        }
    }
    let mut n = 0;
    for (pgid, members) in groups {
        let first = members.iter().map(|p| p.start_us).min().unwrap_or(0);
        let id = format!("g{pgid}-{}", first / 1_000_000);
        if Group::load(st, &id).is_some() {
            continue;
        }
        let g = Group {
            id,
            class: "detached".into(),
            kind: "shell".into(),
            session: sid.to_string(),
            agent: agent.to_string(),
            agent_type: agent_type.to_string(),
            project: cwd.to_string(),
            purpose: if purpose.is_empty() {
                "detached by a returned command".into()
            } else {
                purpose.to_string()
            },
            command: cmd.to_string(),
            registered: now,
            pgid,
            uid: snap.uid,
            members: members.iter().map(|p| Member::from_proc(p)).collect(),
            ..Group::default()
        };
        if g.save(st).is_ok() {
            activity::sample(st, &g, &snap, now);
            n += 1;
        }
    }
    n
}

/// How long a background command that detaches is watched for children it
/// left behind.
const PENDING_SECS: u64 = 600;

/// Background commands that detach (`cd dir && nohup server & disown` with
/// run_in_background): their task shell returns at once and its children
/// outlive it in a group whose leader is gone, often never touching the task
/// file. Nothing is left to find at PostToolUse, so the pending record stays
/// and each later hook call and watcher round looks again: orphaned groups
/// started since the command, in its folders. Cheap when nothing is pending
/// (one directory read). Returns how many groups it registered.
pub fn settle_pending(st: &Store, sid: &str, now: u64) -> usize {
    let records = pending_records(st, sid);
    let mut n = 0;
    for (name, p) in &records {
        let name = name.as_str();
        let at = u(p, "at");
        let age = now.saturating_sub(at);
        if !store::b(p, "background") {
            // A foreground call's record is settled by its own PostToolUse;
            // one left behind (the call was cut off) is dropped.
            if age > PENDING_SECS {
                st.remove("pending", name);
            }
            continue;
        }
        if age >= 2 {
            n += register_detached(
                st,
                sid,
                &s(p, "agent"),
                &s(p, "agent_type"),
                &s(p, "cwd"),
                &s(p, "command"),
                &s(p, "purpose"),
                Window::of(p, &records),
                now,
            );
        }
        if age > PENDING_SECS {
            st.remove("pending", name);
        }
    }
    n
}

fn stopped(st: &Store, v: &Value, sid: &str, agent: &str, agent_type: &str, now: u64) {
    let tasks = v
        .get("background_tasks")
        .and_then(Value::as_array)
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let running: Vec<String> = tasks
        .iter()
        .filter(|t| s(t, "status") == "running")
        .map(|t| s(t, "id"))
        .filter(|id| store::safe_name(id) && id != agent)
        .filter(|id| {
            // The list is the whole session's; keep what this agent waits on:
            // its own groups, and (for the main agent) its sub-agents.
            match Group::load(st, id) {
                Some(g) => g.agent == agent || (agent == "main" && g.agent.is_empty()),
                None => agent == "main",
            }
        })
        .collect();
    // Sub-agents still running: the shells they start after this stop are
    // the main agent's to hear about, so a watcher keeps going for them.
    let subagents: Vec<String> = tasks
        .iter()
        .filter(|t| s(t, "status") == "running" && s(t, "type") == "subagent")
        .map(|t| s(t, "id"))
        .filter(|id| running.contains(id))
        .collect();
    let mut w = Waiter::load(st, sid, agent);
    w.agent_type = agent_type.to_string();
    if running.is_empty() {
        if w.stopped_at == 0 && w.waiting_on.is_empty() && w.subagents.is_empty() {
            return;
        }
        w.stopped_at = 0;
        w.waiting_on.clear();
        w.subagents.clear();
    } else {
        w.stopped_at = now;
        w.waiting_on = running;
        w.subagents = subagents;
    }
    let _ = w.save(st);
}

/// The hold's instructions, after the shells it names. One way to wait, the
/// same as the polling nudge's (`poll.rs`): one wait in the background, then
/// end the turn.
pub const HOLD_TEXT: &str = "Decide each now: `vigil kill <id>` one you no longer need; `vigil keep <id>` one that must outlive you, and say so in your report; `vigil expect <id> <duration>` one that is only slow. To have the result of one you keep running, start one wait in the background that ends when it does, then end your turn: you will be told when that wait ends. Do not wait in a loop of short waits.";

/// A sub-agent that stops while shells it started still run is held back
/// once, for those that will not wake it or will never end (9 Dec: twice a
/// sub-agent ended "waiting on background work" with no report and its
/// runs unfinished). Claude Code 2.1.x resumes a sub-agent when a
/// background task of its own ends, so a shell listed `running` in the
/// stop's `background_tasks` that Vigil does not judge idle or unable to
/// complete is not held for (11 Dec: the hold cost every sub-agent that
/// waited the right way one more turn). Held for: a shell it started that
/// is not listed as running (a detached leftover, or what a task whose
/// shell exited left behind), and a listed one that is idle or cannot
/// complete. Its own groups only, that it did not mark with `vigil keep` or
/// `vigil expect`. Not when the stop already follows a stop hook's block
/// (`stop_hook_active`), and once for each set of shells. Returns the
/// reason to block with.
fn subagent_hold(st: &Store, v: &Value, sid: &str, agent: &str, now: u64) -> Option<String> {
    if agent == "main" || store::b(v, "stop_hook_active") {
        return None;
    }
    let tasks = v
        .get("background_tasks")
        .and_then(Value::as_array)
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let listed_running = |id: &str| {
        tasks
            .iter()
            .any(|t| s(t, "id") == id && s(t, "status") == "running")
    };
    let mine: Vec<Group> = Group::all(st)
        .into_iter()
        .filter(|g| g.session == sid && g.agent == agent && g.kind == "shell")
        .filter(|g| g.finished.is_empty())
        .filter(|g| {
            let d = crate::model::Decision::load(st, &g.id);
            !d.kept(now) && d.expect_secs == 0
        })
        .collect();
    if mine.is_empty() {
        return None;
    }
    let snap = Snapshot::take().ok()?;
    let all = Group::all(st);
    let mut claimed: std::collections::HashSet<i32> = all
        .iter()
        .filter(|g| g.pgid > 0 && crate::model::Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    let mut left: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for mut g in mine {
        if crate::model::Activity::load(st, &g.id).gone_at > 0 && !listed_running(&g.id) {
            continue;
        }
        if g.pgid == 0 && activity::resolve_with_claimed(&mut g, &snap, &claimed) {
            if g.pgid > 0 {
                claimed.insert(g.pgid);
            }
            let _ = g.save(st);
        }
        let alive = !activity::live_members(&g, &snap).is_empty();
        if !alive && !listed_running(&g.id) {
            continue;
        }
        let a = if alive {
            activity::sample(st, &g, &snap, now)
        } else {
            crate::model::Activity::load(st, &g.id)
        };
        let why = if !listed_running(&g.id) || activity::exit_code(&g).is_some() {
            "it will not wake you: it is not a running background task of yours (a detached leftover, or what a task whose shell exited left behind)".to_string()
        } else if let Some(c) = shell::is_wait_at(&g.command, &g.project)
            .then(|| detect::cannot_arrive_for(st, &g, &snap, now))
            .flatten()
        {
            format!("it may never end: {c}")
        } else if alive
            && a.sampled_at > 0
            && a.idle_samples > 0
            && detect::idle_enough(&a, now)
            && detect::held_busy(st, &all, &g, now).is_none()
            && !detect::busy_relative(st, &g, &a)
        {
            format!(
                "it may never end: idle {}",
                crate::model::fmt_duration(a.idle_for(now))
            )
        } else {
            // Running and listed: its end wakes the agent.
            continue;
        };
        ids.push(g.id.clone());
        left.push(format!(
            "{} \"{}\" (running {}): {why}",
            g.id,
            g.purpose,
            crate::model::fmt_duration(now.saturating_sub(g.registered))
        ));
    }
    if left.is_empty() {
        return None;
    }
    left.sort();
    ids.sort();
    let key = format!("subhold@{sid}@{agent}@{}", ids.join(","));
    if !detect::claim_told(st, &key, now) {
        return None;
    }
    Some(format!(
        "You are ending while shells you started still run that will not wake you or may never end: {}. {HOLD_TEXT}",
        left.join("; ")
    ))
}

/// Is a `vigil watch` running for this session?
pub fn watch_running(st: &Store, sid: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(st.file(&format!("watch/{sid}.lock"))) else {
        return false;
    };
    let mut it = text.split_whitespace();
    let pid: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let start: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    detect::same_process(pid, start)
}

/// Check-ins for an active main agent when no watcher is running: sample
/// this session's groups, at most once a minute, and tell what is due.
fn hook_checkin(
    st: &Store,
    sid: &str,
    cwd: &str,
    now: u64,
    at_stop: bool,
    agy: bool,
) -> Option<String> {
    if watch_running(st, sid) {
        return None;
    }
    let mark = format!("hookcheck-{sid}");
    let last = st.read("throttle", &mark).map(|v| u(&v, "at")).unwrap_or(0);
    if !at_stop && now.saturating_sub(last) < HOOK_CHECK_SECS {
        return None;
    }
    let _ = st.write(
        "throttle",
        &mark,
        &Value::obj(vec![("at", Value::uint(now))]),
    );
    let groups: Vec<Group> = Group::all(st)
        .into_iter()
        .filter(|g| g.session == sid && g.kind == "shell")
        .collect();
    // A sub-agent found polling is told with no group to sample.
    let prefix = format!("{sid}-");
    let polling = st.list("polls").iter().any(|n| n.starts_with(&prefix));
    if groups.is_empty() && !polling {
        return None;
    }
    let snap = if groups.is_empty() {
        None
    } else {
        Some(Snapshot::take().ok()?)
    };
    let mut claimed: std::collections::HashSet<i32> = groups
        .iter()
        .filter(|g| g.pgid > 0 && crate::model::Activity::load(st, &g.id).gone_at == 0)
        .map(|g| g.pgid)
        .collect();
    for mut g in groups {
        let Some(snap) = &snap else { break };
        if crate::model::Activity::load(st, &g.id).gone_at > 0 {
            continue;
        }
        if (g.pgid == 0 && activity::resolve_with_claimed(&mut g, snap, &claimed))
            || (g.pgid != 0 && activity::resolve_again(&mut g, snap))
        {
            if g.pgid > 0 {
                claimed.insert(g.pgid);
            }
            let _ = g.save(st);
        }
        activity::sample(st, &g, snap, now);
    }
    let scope = Scope {
        session: Some(sid.to_string()),
        include_told: false,
    };
    let found: Vec<detect::Finding> = detect::findings(st, &scope, None, now)
        .into_iter()
        .filter(|f| detect::claim_told(st, &f.key, now))
        .collect();
    if found.is_empty() {
        return None;
    }
    let form = if !agy && hook_form(cwd) {
        evidence::Watcher::ByHook
    } else {
        evidence::Watcher::ByHand
    };
    Some(evidence::checkin(&found, Some(sid), now, form))
}

#[cfg(test)]
mod tests {
    use super::{notification, Value, Window};

    #[test]
    fn parses_notifications() {
        let p = "<task-notification>\n<task-id>bape5dm9o</task-id>\n<tool-use-id>t</tool-use-id>\n<status>killed</status>\n</task-notification>";
        assert_eq!(notification(p), Some(("bape5dm9o".into(), "killed".into())));
        assert_eq!(notification("hello"), None);
    }

    fn rec(at: u64, mark: u64) -> (String, Value) {
        (
            format!("s-{at}-{mark}"),
            Value::obj(vec![("at", Value::uint(at)), ("mark", Value::uint(mark))]),
        )
    }

    #[test]
    fn calls_own_the_groups_numbered_after_them() {
        let records = vec![rec(100, 23170), rec(101, 23180)];
        let a = Window::of(&records[0].1, &records);
        let b = Window::of(&records[1].1, &records);
        assert_eq!((a.next_mark, b.next_mark), (23180, 0));
        assert_eq!(a.until, u64::MAX); // marks, not times, split them
                                       // A's shell (23176) started A's server during B's call.
        assert!(a.holds_group(23176) && !b.holds_group(23176));
        assert!(!a.holds_group(23182) && b.holds_group(23182));
        assert!(!a.holds_group(23100));
    }

    #[test]
    fn pids_wrap() {
        assert!(super::pid_after(5, 99_990));
        assert!(!super::pid_after(99_990, 5));
        let records = vec![rec(100, 99_990), rec(101, 12)];
        let a = Window::of(&records[0].1, &records);
        assert_eq!(a.next_mark, 12);
        assert!(a.holds_group(99_995) && a.holds_group(3) && !a.holds_group(20));
    }

    #[test]
    fn finds_the_hook_form_in_settings() {
        let yes = [
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook watch","asyncRewake":true,"timeout":86400}]}]}}"#,
            r#"{"hooks":{"PostToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"C:\\Users\\me\\.cargo\\bin\\vigil.exe","args":["hook","watch"],"asyncRewake":true}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"\"/Users/me/My Tools/vigil\" hook watch --for 2h","asyncRewake":true}]}]}}"#,
        ];
        for s in yes {
            assert!(
                super::starts_watcher(&crate::json::parse(s).unwrap()),
                "{s}"
            );
        }
        let no = [
            // Not woken by it: plain async, or no flag at all.
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook watch","async":true}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook stop"}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook stop","asyncRewake":true}]}]}}"#,
            r#"{"permissions":{}}"#,
            r#"{"hooks":[]}"#,
        ];
        for s in no {
            assert!(
                !super::starts_watcher(&crate::json::parse(s).unwrap()),
                "{s}"
            );
        }
    }

    #[test]
    fn without_marks_start_times_split_them() {
        let records = vec![rec(100, 0), rec(130, 0)];
        let a = Window::of(&records[0].1, &records);
        assert_eq!((a.until, a.next_mark), (130, 0));
        assert!(a.holds_group(1));
    }

    #[test]
    fn agy_queue_enqueues_and_drains_in_order() {
        let dir = std::env::temp_dir().join(format!("vigil-agy-q-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = crate::store::Store::at(&dir);
        assert!(super::drain_agy(&st, "conv-1").is_empty());
        super::enqueue_agy(&st, "conv-1", "first nudge", 100);
        super::enqueue_agy(&st, "conv-1", "second nudge", 110);
        assert_eq!(
            super::drain_agy(&st, "conv-1"),
            vec!["first nudge".to_string(), "second nudge".to_string()]
        );
        assert!(super::drain_agy(&st, "conv-1").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_post_tool_queues_polling_nudge_for_pre_invocation() {
        let dir = std::env::temp_dir().join(format!("vigil-agy-poll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = crate::store::Store::at(&dir);
        let cwd = crate::json::Value::str(dir.display().to_string()).to_json();
        // Run four short PowerShell waits via AGY `run_command` hooks.
        for n in 0..4 {
            let call = format!(
                r#"{{"hookEventName":"PreToolUse","conversationId":"conv-poll","cwd":{cwd},"toolCall":{{"id":"c-{n}","name":"run_command","args":{{"CommandLine":"Start-Sleep -Seconds 30; Get-Content out.log","toolSummary":"poll"}}}}}}"#
            );
            assert_eq!(
                super::handle(&st, "pre-tool", &call).as_deref(),
                Some(r#"{"decision":"allow"}"#)
            );
            let post = format!(
                r#"{{"hookEventName":"PostToolUse","conversationId":"conv-poll","cwd":{cwd},"toolCall":{{"id":"c-{n}","name":"run_command","args":{{"CommandLine":"Start-Sleep -Seconds 30; Get-Content out.log","toolSummary":"poll"}}}}}}"#
            );
            assert_eq!(
                super::handle(&st, "post-tool", &post).as_deref(),
                Some("{}")
            );
        }
        // Next PreInvocation (even mid-turn invocationNum > 0) delivers and drains it.
        let pre1 = format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-poll","cwd":{cwd},"invocationNum":1}}"#
        );
        let reply1 = super::handle(&st, "pre-invocation", &pre1).unwrap();
        let parsed = crate::json::parse(&reply1).unwrap();
        let msg = parsed
            .get("injectSteps")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|step| step.get("systemMessage"))
            .and_then(|m| m.get("systemMessage"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(msg.contains("this is your 4th short wait"), "{reply1}");

        // Second PreInvocation sees an empty queue.
        let pre2 = format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-poll","cwd":{cwd},"invocationNum":2}}"#
        );
        assert_eq!(
            super::handle(&st, "pre-invocation", &pre2).as_deref(),
            Some("{}")
        );

        // invocationNum == 0 also drains queued items cleanly.
        super::enqueue_agy(&st, "conv-poll", "queued before user turn", 200);
        let pre0 = format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-poll","cwd":{cwd},"invocationNum":0,"lastUserInput":"next"}}"#
        );
        let reply0 = super::handle(&st, "pre-invocation", &pre0).unwrap();
        assert!(reply0.contains("queued before user turn"), "{reply0}");
        assert_eq!(
            super::handle(&st, "pre-invocation", &pre2).as_deref(),
            Some("{}")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_hooks_follow_protojson_and_detect_run_command() {
        let dir = std::env::temp_dir().join(format!("vigil-agy-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = super::Store::at(&dir);
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let proj_str = proj.display().to_string();

        // Even if a project .claude/settings.json enables Claude's asyncRewake
        // hook form, AGY has no asyncRewake hooks and must not claim it does.
        let claude_dir = proj.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"vigil hook watch","asyncRewake":true}]}]}}"#,
        )
        .unwrap();

        let start_in = Value::obj(vec![
            ("hookEventName", Value::str("SessionStart")),
            ("conversationId", Value::str("conv-agy-1")),
            ("workspacePaths", Value::Array(vec![Value::str(&proj_str)])),
        ])
        .to_json();
        let start_out = super::handle(&st, "session-start", &start_in).unwrap();
        let start_doc = crate::json::parse(&start_out).unwrap();
        let msg = start_doc
            .get("injectSteps")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|s| s.get("systemMessage"))
            .and_then(|s| s.get("systemMessage"))
            .and_then(Value::as_str)
            .expect("double-nested injectSteps.systemMessage.systemMessage");
        assert!(msg.contains("vigil watch --session conv-agy-1"), "{msg}");
        assert!(!msg.contains("Do not run `vigil watch` yourself"), "{msg}");

        // PreToolUse for run_command returns decision: allow and records wait state.
        let pre_in = Value::obj(vec![
            ("hookEventName", Value::str("PreToolUse")),
            ("conversationId", Value::str("conv-agy-1")),
            ("cwd", Value::str(&proj_str)),
            (
                "toolCall",
                Value::obj(vec![
                    ("id", Value::str("call-1")),
                    ("name", Value::str("run_command")),
                    (
                        "args",
                        Value::obj(vec![
                            (
                                "CommandLine",
                                Value::str("until [ -f done ]; do sleep 1; done"),
                            ),
                            ("toolSummary", Value::str("Wait for done")),
                        ]),
                    ),
                ]),
            ),
        ])
        .to_json();
        let pre_out = super::handle(&st, "pre-tool", &pre_in).unwrap();
        assert_eq!(
            crate::json::parse(&pre_out)
                .unwrap()
                .get("decision")
                .and_then(Value::as_str),
            Some("allow")
        );
        let waiter = crate::model::Waiter::load(&st, "conv-agy-1", "main");
        assert_eq!(waiter.in_wait_id, "call-1");

        // PostToolUse returns strict empty protojson `{}` and clears wait state.
        let post_out = super::handle(&st, "post-tool", &pre_in).unwrap();
        assert_eq!(post_out, "{}");
        let waiter = crate::model::Waiter::load(&st, "conv-agy-1", "main");
        assert!(waiter.in_wait_id.is_empty());

        // PreInvocation skips follow-up model calls (`invocationNum > 0`).
        let pre_inv = Value::obj(vec![
            ("hookEventName", Value::str("PreInvocation")),
            ("conversationId", Value::str("conv-agy-1")),
            ("invocationNum", Value::uint(2)),
        ])
        .to_json();
        assert_eq!(
            super::handle(&st, "pre-invocation", &pre_inv).as_deref(),
            Some("{}")
        );

        // Stop allows on USER_CANCELED or continuationActive.
        for extra in [
            ("terminationReason", Value::str("USER_CANCELED")),
            ("continuationActive", Value::Bool(true)),
            ("terminationReason", Value::str("NO_TOOL_CALL")),
        ] {
            let stop_in = Value::obj(vec![
                ("hookEventName", Value::str("Stop")),
                ("conversationId", Value::str("conv-agy-1")),
                ("cwd", Value::str(&proj_str)),
                extra,
            ])
            .to_json();
            let stop_out = super::handle(&st, "stop", &stop_in).unwrap();
            assert_eq!(
                crate::json::parse(&stop_out)
                    .unwrap()
                    .get("decision")
                    .and_then(Value::as_str),
                Some("allow")
            );
        }

        // PowerShell's call operator `&` is not a POSIX background detach.
        assert!(!super::detaches("PowerShell", r#"& "C:\tools\app.exe""#));
        assert!(super::detaches("PowerShell", "Start-Process app.exe"));
        assert!(super::detaches("run_command", "sleep 30 &"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
