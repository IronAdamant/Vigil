//! Antigravity (AGY) hook protocol adapter, host resolution, and host-process
//! ancestor detection, extracted from [`crate::hook`] for modularity (`<500`
//! executable lines per file).

use crate::json::{self, Value};
use crate::model::HostKind;
use crate::procs;
use crate::root;
use crate::store::{self, s, Store};
use crate::sys;

pub const AGY_QUEUE_DIR: &str = "agy-queue";
const AGY_QUEUE_MAX: usize = 16;

/// True when a hook payload carries Antigravity (AGY) camelCase protojson keys.
pub fn is_agy_payload(v: &Value) -> bool {
    v.get("hookEventName").is_some()
        || v.get("conversationId").is_some()
        || v.get("workspacePaths").is_some()
        || v.get("subagentId").is_some()
        || v.get("toolCall").is_some()
}

/// Resolve the effective [`HostKind`] for a hook invocation, honouring an
/// explicit `--host` override first and otherwise auto-detecting from payload
/// shape and host environment variables.
pub fn resolve_host(explicit: Option<HostKind>, raw: &Value) -> HostKind {
    if let Some(h) = explicit {
        return h;
    }
    if is_agy_payload(raw) {
        return HostKind::Agy;
    }
    let has_claude_env = ["CLAUDECODE", "CLAUDE_PID", "CLAUDE_CODE_SESSION_ID"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    let has_agy_env = [
        "ANTIGRAVITY_AGENT",
        "ANTIGRAVITY_CONVERSATION_ID",
        "AGY_PID",
    ]
    .iter()
    .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    if raw.get("session_id").is_some() || raw.get("hook_event_name").is_some() || has_claude_env {
        HostKind::Claude
    } else if has_agy_env {
        HostKind::Agy
    } else {
        HostKind::Generic
    }
}

pub fn agy_inject(text: &str) -> String {
    let safe = crate::evidence::defang(text);
    Value::obj(vec![(
        "injectSteps",
        Value::Array(vec![Value::obj(vec![(
            "systemMessage",
            Value::obj(vec![("systemMessage", Value::String(safe))]),
        )])]),
    )])
    .to_json()
}

pub fn agy_allow() -> String {
    Value::obj(vec![("decision", Value::str("allow"))]).to_json()
}

/// Select the safe working directory for an AGY hook payload:
/// - If `cwd` is present and is NOT `$HOME` / a filesystem root (or NTFS ADS),
///   preserve it directly so relative command paths stay exact.
/// - Otherwise pick the deepest valid git repository root (or first safe
///   workspace directory) from `workspacePaths`, skipping `$HOME` and roots.
pub fn agy_cwd(v: &Value) -> String {
    let cwd = s(v, "cwd");
    if !cwd.trim().is_empty() && !root::is_windows_device_path(&cwd) && !root::has_ntfs_ads(&cwd) {
        let norm = root::normalize_for_guard(&cwd);
        let real = root::normalize_for_guard(&crate::paths::real(&norm));
        if !root::is_disallowed_root(&norm) && !root::is_disallowed_root(&real) {
            return cwd;
        }
    }
    let ws: Vec<String> = v
        .get("workspacePaths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    root::select_workspace_root("", &ws, false)
}

/// Turn an AGY task id (which may look like `<conv-id>/task-56`) into a safe
/// file stem for Vigil's store.
pub fn sanitize_task_id(raw: &str) -> String {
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

/// Extract a background task id and optional log path from an AGY tool response.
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
                } else if uri.len() >= 3
                    && uri.as_bytes()[0] == b'/'
                    && uri.as_bytes()[1].is_ascii_alphabetic()
                    && uri.as_bytes()[2] == b':'
                {
                    uri[1..].to_string()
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

fn first_non_empty(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .map(|k| s(v, k))
        .find(|val| !val.is_empty())
        .unwrap_or_default()
}

/// Normalize an AGY camelCase hook payload (`conversationId`, `cwd`,
/// `workspacePaths`, `subagentId`, `subagentType`, `toolCall`,
/// `backgroundTasks`) into the canonical shape Vigil's hook handlers read.
pub fn normalize_agy(v: &Value) -> Value {
    let mut fields: Vec<(String, Value)> = Vec::new();
    let sid = first_non_empty(v, &["conversationId", "sessionId", "session_id"]);
    if !sid.is_empty() {
        fields.push(("session_id".into(), Value::str(&sid)));
    }
    let cwd = agy_cwd(v);
    if !cwd.is_empty() {
        fields.push(("cwd".into(), Value::str(&cwd)));
    }
    let agent = first_non_empty(v, &["subagentId", "agentId", "agent_id"]);
    if !agent.is_empty() {
        fields.push(("agent_id".into(), Value::str(&agent)));
    }
    let agent_type = first_non_empty(v, &["subagentType", "agentType", "agent_type"]);
    if !agent_type.is_empty() {
        fields.push(("agent_type".into(), Value::str(&agent_type)));
    }
    let prompt = first_non_empty(v, &["lastUserInput", "prompt"]);
    if !prompt.is_empty() {
        fields.push(("prompt".into(), Value::str(&prompt)));
    }
    if let Some(bt) = v
        .get("backgroundTasks")
        .or_else(|| v.get("background_tasks"))
    {
        fields.push(("background_tasks".into(), bt.clone()));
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
            let cmd = first_non_empty(args, &["CommandLine", "command"]);
            if !cmd.is_empty() {
                input_fields.push(("command".into(), Value::str(&cmd)));
            }
            let desc = first_non_empty(args, &["toolSummary", "description"]);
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
    } else {
        for key in ["tool_name", "tool_use_id", "tool_input", "tool_response"] {
            if let Some(val) = v.get(key) {
                fields.push((key.into(), val.clone()));
            }
        }
    }
    Value::Object(fields)
}

pub fn extract_context(reply: &str) -> Option<String> {
    let v = json::parse(reply).ok()?;
    v.get("hookSpecificOutput")
        .and_then(|h| h.get("additionalContext"))
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string)
}

/// Store a `post-tool` context message for an AGY conversation so the next
/// `PreInvocation` hook can deliver it via `injectSteps`. Serialized with
/// `Store::with_lock` so concurrent hook processes never drop queued items.
pub fn enqueue_agy(st: &Store, sid: &str, text: &str, now: u64) {
    let text = text.trim();
    if text.is_empty() || !store::safe_name(sid) {
        return;
    }
    let _ = st.with_lock(AGY_QUEUE_DIR, sid, || {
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
    });
}

/// Drain and delete any queued AGY messages for `sid` under the queue lock.
pub fn drain_agy(st: &Store, sid: &str) -> Vec<String> {
    if !store::safe_name(sid) {
        return Vec::new();
    }
    st.with_lock(AGY_QUEUE_DIR, sid, || {
        let Some(v) = st.read(AGY_QUEUE_DIR, sid) else {
            return Vec::new();
        };
        st.remove(AGY_QUEUE_DIR, sid);
        store::strs(&v, "items")
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// Locate the long-lived host process for `host` (via explicit PID env var or
/// walking up the ancestor chain). Never records a transient shell wrapper PID,
/// which would exit right after the hook returns and falsely mark the session ended.
pub fn host_ancestor(host: HostKind) -> Option<sys::ProcInfo> {
    let env_vars: &[&str] = match host {
        HostKind::Agy => &["AGY_PID", "ANTIGRAVITY_PID", "VIGIL_HOST_PID"],
        HostKind::Claude => &["CLAUDE_PID", "VIGIL_HOST_PID"],
        HostKind::Generic => &["VIGIL_HOST_PID"],
    };
    for var in env_vars {
        if let Some(pid) = std::env::var(var).ok().and_then(|p| p.parse().ok()) {
            if let Some(info) = sys::info(pid) {
                return Some(info);
            }
        }
    }
    let mut pid = std::process::id() as i32;
    for _ in 0..12 {
        let p = sys::info(pid)?;
        if p.ppid <= 1 {
            return None;
        }
        let parent = sys::info(p.ppid)?;
        let matches = match host {
            HostKind::Agy => procs::is_agy(&parent),
            HostKind::Claude => procs::is_claude(&parent),
            HostKind::Generic => procs::is_host_agent(&parent),
        };
        if matches {
            return Some(parent);
        }
        pid = parent.pid;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_queue_enqueues_and_drains_in_order() {
        let dir = std::env::temp_dir().join(format!("vigil-agy-q-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::at(&dir);
        assert!(drain_agy(&st, "conv-1").is_empty());
        enqueue_agy(&st, "conv-1", "first nudge", 100);
        enqueue_agy(&st, "conv-1", "second nudge", 110);
        assert_eq!(
            drain_agy(&st, "conv-1"),
            vec!["first nudge".to_string(), "second nudge".to_string()]
        );
        assert!(drain_agy(&st, "conv-1").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_agy_maps_subagent_and_skips_home_workspace() {
        let base = std::env::temp_dir().join(format!("vigil-agy-norm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("my-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        let raw = Value::obj(vec![
            ("hookEventName", Value::str("PreToolUse")),
            ("conversationId", Value::str("conv-sub-1")),
            ("cwd", Value::str(r"C:\Users\alice")),
            (
                "workspacePaths",
                Value::Array(vec![
                    Value::str(r"C:\Users\alice"),
                    Value::str(repo.to_string_lossy().into_owned()),
                ]),
            ),
            ("subagentId", Value::str("verifier-7")),
            ("subagentType", Value::str("verifier")),
        ]);
        let norm = normalize_agy(&raw);
        assert_eq!(s(&norm, "session_id"), "conv-sub-1");
        assert_eq!(s(&norm, "agent_id"), "verifier-7");
        assert_eq!(s(&norm, "agent_type"), "verifier");
        let want_repo = root::normalize_for_guard(&crate::paths::real(&repo.to_string_lossy()));
        assert!(
            crate::paths::same(&s(&norm, "cwd"), &want_repo),
            "cwd={}",
            s(&norm, "cwd")
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
