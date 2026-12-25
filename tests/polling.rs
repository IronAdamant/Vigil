//! Polling (SPEC.md section 17, 11 December): an agent that starts short
//! waits again and again is told at its call, and the main agent is told
//! once. Hook input only, with the clock set by `VIGIL_NOW`: no process is
//! started, so this runs on every system CI builds.

use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Env {
    state: PathBuf,
    dir: PathBuf,
    sid: String,
}

impl Env {
    fn new(name: &str) -> Env {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("polling-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        let dir = root.join("project");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        Env {
            state,
            dir,
            sid: format!("sess-{name}"),
        }
    }

    fn hook(&self, event: &str, now: u64, rest: &str) -> String {
        let input = format!(
            "{{\"session_id\":\"{}\",\"cwd\":{}{rest}}}",
            self.sid,
            vigil::json::Value::str(self.dir.display().to_string()).to_json()
        );
        let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
        c.args(["hook", event])
            .env("VIGIL_STATE_DIR", &self.state)
            .env("VIGIL_NOW", now.to_string())
            .env("CLAUDE_CONFIG_DIR", self.dir.join("no-claude-config"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("CLAUDECODE")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("AGY_PID")
            .env_remove("ANTIGRAVITY_PID")
            .env_remove("VIGIL_HOST_PID")
            .env_remove("VIGIL_POLL_COUNT")
            .env_remove("VIGIL_POLL_WINDOW")
            .env_remove("VIGIL_POLL_SHORT")
            .current_dir(&self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = c.spawn().unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let o = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// One foreground Bash call of `agent` (empty: the main agent) that
    /// began at `at` and returned `took` seconds later. Returns what the
    /// PostToolUse hook said.
    fn call(&self, agent: &str, n: usize, cmd: &str, at: u64, took: u64) -> String {
        let who = if agent.is_empty() {
            String::new()
        } else {
            format!(",\"agent_id\":\"{agent}\",\"agent_type\":\"code-reviewer\"")
        };
        let input = format!(
            "{who},\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-{agent}-{n}\",\"tool_input\":{{\"command\":{},\"description\":\"wait for CI\"}}",
            vigil::json::Value::str(cmd).to_json()
        );
        self.hook("pre-tool", at, &input);
        self.hook(
            "post-tool",
            at + took,
            &format!("{input},\"tool_response\":{{\"stdout\":\"\"}}"),
        )
    }

    /// The main agent's prompt-submit hook: where a check-in is said when
    /// no watcher runs.
    fn main_prompt(&self, now: u64) -> String {
        self.hook(
            "prompt-submit",
            now,
            ",\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"go on\"",
        )
    }
}

const T0: u64 = 2_000_000_000;

// A reviewer that waits two and a half minutes at a time, again and again:
// from its fourth short wait it is told, at each call, to wait once in the
// background and end its turn; the main agent is told once.
#[test]
fn short_waits_again_and_again_are_polling() {
    let e = Env::new("reviewer");
    let waits = [
        "sleep 150 && gh pr checks 7",
        "until gh pr checks 7 | grep -q pass; do sleep 30; done",
        "sleep 120; gh run view 99",
        "gh run watch 99",
        "sleep 150 && gh pr checks 7",
    ];
    let mut t = T0;
    let mut said = Vec::new();
    for (n, cmd) in waits.iter().enumerate() {
        said.push(e.call("rev1", n, cmd, t, 140));
        t += 150;
    }
    for s in &said[..3] {
        assert_eq!(s.trim(), "{}", "told too early: {said:?}");
    }
    assert!(
        said[3].contains("this is your 4th short wait"),
        "{}",
        said[3]
    );
    assert!(
        said[3].contains("start one wait in the background")
            && said[3].contains("end your turn")
            && said[3].contains("you will be told when it ends"),
        "{}",
        said[3]
    );
    assert!(
        said[4].contains("this is your 5th short wait"),
        "{}",
        said[4]
    );
    for s in &said {
        assert!(!s.to_lowercase().contains("token"), "{s}");
    }

    // The main agent hears it once, naming the agent and what it ran.
    let first = e.main_prompt(t);
    assert!(first.contains("polling"), "{first}");
    assert!(first.contains("code-reviewer rev1"), "{first}");
    assert!(first.contains("5 short waits within 30m"), "{first}");
    assert!(first.contains("gh pr checks 7"), "{first}");
    assert!(!first.to_lowercase().contains("token"), "{first}");
    e.call("rev1", 9, "sleep 150 && gh pr checks 7", t + 10, 140);
    let again = e.main_prompt(t + 200);
    assert!(!again.contains("polling"), "told twice: {again}");
}

// Waits that are not short, or are spread out, or are not waits at all, are
// not polling; nor is one wait in the background (the way to wait).
#[test]
fn long_or_spread_waits_are_not_polling() {
    let e = Env::new("calm");
    let mut t = T0;
    // Long waits: each ran past the short limit.
    for n in 0..5 {
        let s = e.call(
            "a1",
            n,
            "until grep -q DONE out.log; do sleep 5; done",
            t,
            600,
        );
        assert_eq!(s.trim(), "{}", "{s}");
        t += 700;
    }
    // Short ones, but 20 minutes apart: never four in half an hour.
    for n in 10..15 {
        let s = e.call("a2", n, "sleep 60 && cat out.log", t, 60);
        assert_eq!(s.trim(), "{}", "{s}");
        t += 1200;
    }
    // Plain work, called often.
    for n in 20..30 {
        let s = e.call("a3", n, "cargo test --quiet", t, 30);
        assert_eq!(s.trim(), "{}", "{s}");
        t += 40;
    }
    let main = e.main_prompt(t);
    assert!(!main.contains("polling"), "{main}");
}

// The main agent's own polling is told to it at its call, and not again as
// a finding about itself.
#[test]
fn the_main_agents_own_polling_is_told_at_its_call() {
    let e = Env::new("mainpoll");
    let mut t = T0;
    let mut last = String::new();
    for n in 0..4 {
        last = e.call("", n, "sleep 90; tail -n 5 build.log", t, 90);
        t += 100;
    }
    assert!(last.contains("this is your 4th short wait"), "{last}");
    let main = e.main_prompt(t + 100);
    assert!(!main.contains("(polling"), "{main}");
}

// AGY PostToolUse cannot inject steps directly; Vigil queues the polling
// nudge per conversation and delivers + drains it on the next PreInvocation.
#[test]
fn agy_post_tool_queues_polling_nudge_and_pre_invocation_drains_it() {
    let e = Env::new("agypoll");
    let run_agy = |event: &str, now: u64, payload: &str| -> String {
        let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
        c.args(["hook", event])
            .env("VIGIL_STATE_DIR", &e.state)
            .env("VIGIL_NOW", now.to_string())
            .env("CLAUDE_CONFIG_DIR", e.dir.join("no-claude-config"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("CLAUDECODE")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("AGY_PID")
            .env_remove("ANTIGRAVITY_PID")
            .env_remove("VIGIL_HOST_PID")
            .env_remove("VIGIL_POLL_COUNT")
            .env_remove("VIGIL_POLL_WINDOW")
            .env_remove("VIGIL_POLL_SHORT")
            .current_dir(&e.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = c.spawn().unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let o = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };

    let cwd_json = vigil::json::Value::str(e.dir.display().to_string()).to_json();
    let waits = [
        "Start-Sleep -Seconds 90; Get-Content build.log",
        "while (-not (Select-String -Path build.log -Pattern DONE -Quiet)) { Start-Sleep 5 }",
        "Wait-Process -Name cargo",
        "while (!(Test-Path dist/ready)) { Start-Sleep -Seconds 2 }",
    ];
    let mut t = T0;
    for (n, cmd) in waits.iter().enumerate() {
        let cmd_json = vigil::json::Value::str(*cmd).to_json();
        let pre = format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"{}","cwd":{cwd_json},"toolCall":{{"id":"agy-{n}","name":"run_command","args":{{"CommandLine":{cmd_json},"toolSummary":"wait"}}}}}}"#,
            e.sid
        );
        assert_eq!(run_agy("pre-tool", t, &pre), r#"{"decision":"allow"}"#);
        let post = format!(
            r#"{{"hookEventName":"PostToolUse","conversationId":"{}","cwd":{cwd_json},"toolCall":{{"id":"agy-{n}","name":"run_command","args":{{"CommandLine":{cmd_json},"toolSummary":"wait"}}}}}}"#,
            e.sid
        );
        assert_eq!(run_agy("post-tool", t + 45, &post), "{}");
        t += 60;
    }

    // Mid-turn PreInvocation delivers the queued polling nudge as injectSteps.
    let pre_inv1 = format!(
        r#"{{"hookEventName":"PreInvocation","conversationId":"{}","cwd":{cwd_json},"invocationNum":1}}"#,
        e.sid
    );
    let out1 = run_agy("pre-invocation", t, &pre_inv1);
    let v1 = vigil::json::parse(&out1).unwrap();
    let msg = v1
        .get("injectSteps")
        .and_then(vigil::json::Value::as_array)
        .and_then(|a| a.first())
        .and_then(|s| s.get("systemMessage"))
        .and_then(|s| s.get("systemMessage"))
        .and_then(vigil::json::Value::as_str)
        .unwrap_or("");
    assert!(
        msg.contains("this is your 4th short wait")
            && msg.contains("start one wait in the background"),
        "{out1}"
    );

    // Next PreInvocation sees the queue drained and returns {}.
    let pre_inv2 = format!(
        r#"{{"hookEventName":"PreInvocation","conversationId":"{}","cwd":{cwd_json},"invocationNum":2}}"#,
        e.sid
    );
    assert_eq!(run_agy("pre-invocation", t + 5, &pre_inv2), "{}");
}
