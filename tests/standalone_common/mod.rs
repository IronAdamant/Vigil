//! Shared helpers for Vigil standalone conventions & Pass #1 QA regression tests.

#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use vigil::json::{parse, Value};

pub fn plain(p: &Path) -> PathBuf {
    PathBuf::from(vigil::paths::native(&p.to_string_lossy()))
}

pub fn tmp_root(name: &str) -> PathBuf {
    let base = plain(&std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap())
        .join(format!("p1d-conv-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

pub fn gstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

pub fn gu64(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

pub fn gbool(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(Value::as_bool)
}

pub fn garr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).unwrap()
}

pub fn mcp_text(res: &Value) -> &str {
    res.get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap()
}

pub fn unwrap_stored_data(text: &str) -> &str {
    text.strip_prefix("<stored-data>\n")
        .and_then(|rest| rest.strip_suffix("\n</stored-data>"))
        .unwrap_or_else(|| panic!("expected <stored-data> fence around read tool output: {text}"))
}

pub fn run_cli(
    state: &Path,
    cwd: &Path,
    now: u64,
    extra_env: &[(&str, &str)],
    args: &[&str],
    stdin: Option<&str>,
) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
    c.args(args)
        .env("VIGIL_STATE_DIR", state)
        .env("VIGIL_NOW", now.to_string())
        .env("VIGIL_SAMPLE_SECS", "1")
        .env("CLAUDE_CONFIG_DIR", cwd.join("no-claude-cfg"))
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("AGY_PID")
        .env_remove("ANTIGRAVITY_PID")
        .env_remove("VIGIL_HOST_PID")
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        c.env(k, v);
    }
    if stdin.is_some() {
        c.stdin(Stdio::piped());
    } else {
        c.stdin(Stdio::null());
    }
    let mut child = c.spawn().unwrap();
    if let Some(body) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub fn mcp_tool(state: &Path, cwd: &Path, now: u64, tool: &str, args_json: &str) -> Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{args_json}}}}}"#
    );
    let (code, stdout, stderr) = run_cli(state, cwd, now, &[], &["mcp"], Some(&req));
    assert_eq!(code, 0, "mcp failed: {stderr}");
    parse(stdout.trim()).unwrap_or_else(|e| panic!("bad mcp json ({e}): {stdout}"))
}

pub struct ChildGuard(pub std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn spawn_isolated_sleeper(cwd: &Path) -> ChildGuard {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("ping");
        c.args(["-n", "60", "127.0.0.1"]);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (isolated console pgid)
        c
    };
    #[cfg(unix)]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sleep");
        c.arg("60");
        c.process_group(0);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ChildGuard(cmd.spawn().expect("spawn isolated sleeper"))
}
