//! SPEC.md section 15: the milestone 3 scenarios, run against the compiled
//! stall fixtures in `tests/fixtures` (from the milestone 1 investigation).
//! Each test drives the `vigil` binary with its own state folder, a fast
//! sample period (`VIGIL_SAMPLE_SECS=1`) and hook input it writes itself, so
//! no Claude Code session is needed. macOS; `tests/scenarios_windows.rs`
//! holds the Windows forms (SPEC.md section 17, "Parity", lists what each
//! has that the other does not).
#![cfg(target_os = "macos")]

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use vigil::model::{Group, Session};
use vigil::store::Store;

const FIXTURES: &[&str] = &[
    "build", "ingest", "serve", "test", "busy", "spin", "listen", "stubborn", "leave", "launch",
];

/// Compile every fixture once per test run.
fn bin_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for f in FIXTURES {
            let ok = Command::new("cc")
                .args(["-O0", "-o"])
                .arg(dir.join(f))
                .arg(src.join(format!("{f}.c")))
                .status()
                .expect("cc runs")
                .success();
            assert!(ok, "fixture {f} compiles");
        }
        std::fs::canonicalize(&dir).unwrap()
    })
}

/// The full path of a compiled fixture (`test` is also a shell builtin).
fn fx(name: &str) -> String {
    bin_dir().join(name).display().to_string()
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// One scenario: a project folder, a state folder, a session, and the
/// process groups it started (killed on drop).
struct Env {
    dir: PathBuf,
    state: PathBuf,
    sid: String,
    pgids: Vec<i32>,
    /// Settings this scenario gives every `vigil` it runs (`set`).
    settings: Vec<(String, String)>,
}

impl Env {
    fn new(name: &str) -> Env {
        let base = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let root = base.join(format!("scenario-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("project");
        let state = root.join("state");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let sid = format!("sess-{name}");
        let e = Env {
            dir,
            state,
            sid,
            pgids: Vec::new(),
            settings: Vec::new(),
        };
        e.hook("session-start", &e.base_json("SessionStart", ""));
        e
    }

    fn store(&self) -> Store {
        Store::at(&self.state)
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_vigil"));
        c.env("VIGIL_STATE_DIR", &self.state)
            .env("VIGIL_SAMPLE_SECS", "1")
            // The test process stands in for Claude Code: the session is
            // alive while the test runs.
            .env("CLAUDE_PID", std::process::id().to_string())
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("AGY_PID")
            .env_remove("ANTIGRAVITY_PID")
            .env_remove("VIGIL_HOST_PID")
            // Claude Code's settings are this scenario's own (empty unless
            // it writes them): the machine's must not decide whether the
            // hook form is installed.
            .env("CLAUDE_CONFIG_DIR", self.config_dir())
            .env_remove("CLAUDE_PROJECT_DIR")
            // What can hold a cargo lock: this scenario's stand-in only, not
            // the cargo that runs the tests or the machine's other builds.
            .env("VIGIL_CARGO_NAMES", self.holder_name())
            // The machine's own settings must not decide a scenario.
            .env_remove("VIGIL_CANNOT_ARRIVE_AFTER")
            .env_remove("VIGIL_REMOTE_WATCH_LIMIT")
            .env_remove("VIGIL_POLL_COUNT")
            .env_remove("VIGIL_POLL_WINDOW")
            .env_remove("VIGIL_POLL_SHORT")
            .envs(self.settings.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir(&self.dir);
        c
    }

    /// Give every later `vigil` of this scenario the setting `name`.
    fn set(&mut self, name: &str, value: &str) {
        self.settings.retain(|(k, _)| k != name);
        self.settings.push((name.to_string(), value.to_string()));
    }

    /// The folder this scenario's Claude Code settings live in.
    fn config_dir(&self) -> PathBuf {
        self.dir.parent().unwrap().join("claude-config")
    }

    /// The program name that stands in for cargo in this scenario (at most
    /// 16 characters: macOS keeps no more of a process's name).
    fn holder_name(&self) -> String {
        format!("hold-{}", self.sid.trim_start_matches("sess-"))
    }

    /// Install the hook form of the watcher in this scenario's settings.
    fn install_hook_form(&self) {
        std::fs::create_dir_all(self.config_dir()).unwrap();
        std::fs::write(self.config_dir().join("settings.json"), HOOK_FORM_SETTINGS).unwrap();
    }

    /// Start `vigil hook watch` as Claude Code starts an `asyncRewake` hook,
    /// with `input` on its standard input.
    fn hook_watch(&self, args: &[&str], input: &str) -> Child {
        let mut c = self.cmd();
        c.args(["hook", "watch"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child
    }

    /// Start a copy of fixture `fixture` under this scenario's cargo
    /// stand-in name, in a process group of its own (not a task).
    fn holder(&mut self, fixture: &str) -> Child {
        let bin = self.dir.parent().unwrap().join("holderbin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(self.holder_name());
        std::fs::copy(bin_dir().join(fixture), &exe).unwrap();
        let child = Command::new(&exe)
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        self.pgids.push(child.id() as i32);
        child
    }

    fn vigil(&self, args: &[&str]) -> (i32, String, String) {
        let o = self.cmd().args(args).output().unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    }

    fn hook(&self, event: &str, input: &str) -> String {
        self.hook_raw(event, input)
    }

    /// A hook call whose output may be `{}` (a sub-agent's calls say
    /// nothing); `hook` is the same here, for parity with Windows.
    fn hook_raw(&self, event: &str, input: &str) -> String {
        let mut c = self.cmd();
        c.args(["hook", event])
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

    fn base_json(&self, event: &str, rest: &str) -> String {
        format!(
            "{{\"session_id\":\"{}\",\"cwd\":\"{}\",\"hook_event_name\":\"{event}\"{rest}}}",
            self.sid,
            self.dir.display()
        )
    }

    fn output_path(&self, task: &str) -> PathBuf {
        let d = self
            .dir
            .parent()
            .unwrap()
            .join(format!("claude-501/project/{}/tasks", self.sid));
        std::fs::create_dir_all(&d).unwrap();
        d.join(format!("{task}.output"))
    }

    /// Start `script` the way Claude Code starts a background Bash call: its
    /// own process group, output to the task file. Then the PostToolUse
    /// hook registers it.
    fn task(&mut self, task: &str, script: &str) -> Child {
        self.task_env(task, script, &[])
    }

    /// `task` started by sub-agent `agent` (an id; its type is
    /// `general-purpose`).
    fn sub_task(&mut self, task: &str, script: &str, agent: &str) -> Child {
        self.task_by(task, script, &[], agent)
    }

    /// `task`, with variables in the task's environment.
    fn task_env(&mut self, task: &str, script: &str, env: &[(&str, &str)]) -> Child {
        self.task_by(task, script, env, "")
    }

    fn task_by(&mut self, task: &str, script: &str, env: &[(&str, &str)], agent: &str) -> Child {
        let out = self.output_path(task);
        let f = std::fs::File::create(&out).unwrap();
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .current_dir(&self.dir)
            .env("PATH", format!("{}:/usr/bin:/bin", bin_dir().display()))
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(f.try_clone().unwrap())
            .stderr(f)
            .process_group(0)
            .spawn()
            .unwrap();
        self.pgids.push(child.id() as i32);
        self.registered_by(task, script, agent);
        child
    }

    /// The PostToolUse hook of a background Bash call that started
    /// `script` as `task`.
    fn registered(&self, task: &str, script: &str) {
        self.registered_by(task, script, "")
    }

    /// `registered`, for a call of sub-agent `agent` (none when empty).
    fn registered_by(&self, task: &str, script: &str, agent: &str) {
        let out = self.output_path(task);
        let who = if agent.is_empty() {
            String::new()
        } else {
            format!(",\"agent_id\":\"{agent}\",\"agent_type\":\"general-purpose\"")
        };
        let rest = format!(
            "{who},\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-{task}\",\"tool_input\":{{\"command\":{},\"description\":\"{task} fixture\",\"run_in_background\":true}},\"tool_response\":{{\"backgroundTaskId\":\"{task}\",\"backgroundOutputPath\":\"{}\"}}",
            json_str(script),
            out.display()
        );
        self.hook("post-tool", &self.base_json("PostToolUse", &rest));
    }

    /// `task` the way Claude Code starts it, with Claude Code in the
    /// picture: `launch` holds `env` and starts the shell in a group of its
    /// own, so the shell's (hidden) environment came from a parent that
    /// shows it. Returns the launcher and the shell's pid.
    fn task_under_launcher(
        &mut self,
        task: &str,
        script: &str,
        env: &[(&str, &str)],
    ) -> (Child, i32) {
        let out = self.output_path(task);
        let f = std::fs::File::create(&out).unwrap();
        let launcher = Command::new(bin_dir().join("launch"))
            .args(["/bin/sh", "-c", script])
            .current_dir(&self.dir)
            .env("PATH", format!("{}:/usr/bin:/bin", bin_dir().display()))
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(f.try_clone().unwrap())
            .stderr(f)
            .spawn()
            .unwrap();
        let me = launcher.id() as i32;
        let end = Instant::now() + Duration::from_secs(5);
        let shell = loop {
            let snap = vigil::procs::Snapshot::take().unwrap();
            if let Some(p) = snap
                .procs
                .values()
                .find(|p| p.ppid == me && p.pgid == p.pid)
            {
                break p.pid;
            }
            assert!(Instant::now() < end, "launch started no shell");
            pause(50);
        };
        self.pgids.push(shell);
        self.registered(task, script);
        (launcher, shell)
    }

    /// A Monitor started by `agent` (empty: the main agent) waiting with
    /// `command`, as its PostToolUse hook records it.
    fn monitor_by(&self, task: &str, command: &str, agent: &str) {
        let who = if agent.is_empty() {
            String::new()
        } else {
            format!(",\"agent_id\":\"{agent}\",\"agent_type\":\"general-purpose\"")
        };
        let rest = format!(
            "{who},\"tool_name\":\"Monitor\",\"tool_use_id\":\"tu-{task}\",\"tool_input\":{{\"command\":{},\"description\":\"{task} monitor\",\"timeout_ms\":600000}},\"tool_response\":{{\"taskId\":\"{task}\"}}",
            json_str(command)
        );
        self.hook_raw("post-tool", &self.base_json("PostToolUse", &rest));
    }

    /// The main agent stops with these tasks running: it waits on them.
    fn main_waits_on(&self, tasks: &[&str]) {
        let list: Vec<String> = tasks
            .iter()
            .map(|t| format!("{{\"id\":\"{t}\",\"status\":\"running\"}}"))
            .collect();
        let rest = format!(",\"background_tasks\":[{}]", list.join(","));
        self.hook("stop", &self.base_json("Stop", &rest));
    }

    /// Run `vigil stale` for this scenario's session once a second until
    /// `pred` holds, or panic. Scoped: an unscoped stale also reports the
    /// machine's other sessions (a live agent's tasks failed these tests).
    fn stale_until(&self, secs: u64, pred: impl Fn(&str) -> bool) -> String {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let (_, out, _) = self.vigil(&["stale", "--session", &self.sid]);
            if pred(&out) {
                return out;
            }
            assert!(Instant::now() < end, "timed out; last stale:\n{out}");
            pause(1100);
        }
    }

    fn state_of(&self, id: &str) -> String {
        let (_, out, _) = self.vigil(&["list", "--all", "--json"]);
        let v = vigil::json::parse(&out).unwrap();
        v.get("groups")
            .and_then(|g| g.as_array())
            .unwrap()
            .iter()
            .find(|g| g.get("id").and_then(|i| i.as_str()) == Some(id))
            .and_then(|g| g.get("state").and_then(|s| s.as_str()))
            .unwrap_or("missing")
            .to_string()
    }

    /// Sample `n` times, a little over a second apart.
    fn samples(&self, n: usize) {
        for _ in 0..n {
            self.vigil(&["list"]);
            pause(1100);
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let my_pgid = vigil::sys::info(std::process::id() as i32)
            .map(|p| p.pgid)
            .unwrap_or(0);
        for g in &self.pgids {
            if *g > 1 && *g != my_pgid {
                let _ = vigil::sys::signal_group(*g, vigil::sys::SIGKILL);
            }
        }
    }
}

fn json_str(s: &str) -> String {
    vigil::json::Value::str(s).to_json()
}

fn alive(pid: i32) -> bool {
    vigil::sys::info(pid).is_some_and(|p| !p.zombie)
}

/// Whether this Mac shows the environment of a shell it ships. Most hide
/// it, which the variable scenarios are about; GitHub's macOS runners show
/// it (8 Dec), and there the shell's own value is read, as on Windows, so
/// those scenarios have nothing to test and say so.
fn shell_shows_env(pid: i32) -> bool {
    let shown = vigil::sys::env_var(pid, "PATH").is_some();
    if shown {
        eprintln!("skipped: this Mac shows the shell's environment");
    }
    shown
}

fn reap(mut c: Child) {
    let _ = c.kill();
    let _ = c.wait();
}

/// The hook form in Claude Code's settings, as one command line.
const HOOK_FORM_SETTINGS: &str = r#"{
  "hooks": {
    "PostToolUse": [{ "matcher": "Bash|Monitor", "hooks": [{ "type": "command", "command": "vigil hook watch", "asyncRewake": true, "timeout": 86400 }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "vigil hook watch", "asyncRewake": true, "timeout": 86400 }] }]
  }
}"#;

/// Wait up to `secs` for a child to end: its exit code, standard output and
/// standard error. Ended and failed if it is still running then.
fn finish(mut c: Child, secs: u64) -> (i32, String, String) {
    use std::io::Read;
    // Read while it runs: a pipe that fills would hold it up.
    let drain = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut r) = r {
                let _ = r.read_to_string(&mut s);
            }
            s
        })
    };
    let out = drain(c.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = drain(c.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let end = Instant::now() + Duration::from_secs(secs);
    let status = loop {
        if let Some(s) = c.try_wait().unwrap() {
            break s;
        }
        if Instant::now() >= end {
            reap(c);
            panic!("still running after {secs} s");
        }
        pause(200);
    };
    (
        status.code().unwrap_or(-1),
        out.join().unwrap(),
        err.join().unwrap(),
    )
}

/// End a process and its group (a holder).
fn end_group(c: Child) {
    let _ = vigil::sys::signal_group(c.id() as i32, vigil::sys::SIGKILL);
    reap(c);
}

/// A task that works (a line every half second) for two seconds and ends:
/// a plain `sleep 2` reads idle and was reported as a stall (macOS CI).
const SHORT_BUSY: &str = "for i in 1 2 3 4; do echo step $i; sleep 0.5; done";

/// Wait up to `secs` for a task shell to end by itself.
fn reap_after(mut c: Child, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while c.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the task did not end");
        pause(200);
    }
}

// Busy means silent.
#[test]
fn busy_output_is_silent_even_when_waited_on() {
    let mut e = Env::new("busy");
    let c = e.task("tbusy", &fx("busy"));
    e.main_waits_on(&["tbusy"]);
    e.samples(5);
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("tbusy"), "busy group reported:\n{out}");
    let state = e.state_of("tbusy");
    assert!(state.starts_with("busy"), "{state}");
    reap(c);
}

// Long-running but busy (CPU, no output) is not idle.
#[test]
fn cpu_bound_without_output_is_busy() {
    let mut e = Env::new("spin");
    let c = e.task("tspin", &fx("spin"));
    e.main_waits_on(&["tspin"]);
    e.samples(4);
    assert!(e.state_of("tspin").starts_with("busy"));
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("tspin"), "{out}");
    reap(c);
}

// An idle server reads idle on the network signal but is classed a server,
// and is not a leftover while its session lives.
#[test]
fn idle_server_is_classed_server() {
    let mut e = Env::new("listen");
    let c = e.task("tlisten", &fx("listen"));
    e.samples(4);
    let s = e.state_of("tlisten");
    assert!(s.contains("idle") && s.contains("server"), "state {s}");
    reap(c);
}

// The poll-loop waiter is idle (its own CPU is polling); when its producer exits
// without writing the line, the wait cannot arrive, reported at once.
#[test]
fn dead_producer_means_cannot_arrive() {
    let mut e = Env::new("ingest");
    let p = e.task("tingest", &fx("ingest"));
    let w = e.task(
        "twait",
        "until grep -q 'INGEST DONE' logs/ingest.log; do sleep 2; done",
    );
    e.main_waits_on(&["twait"]);
    // While the producer runs, the log has a writer: not cannot-arrive.
    // Judged only if the producer was still there when the state was read
    // (the list samples it first); on a loaded runner it may not be.
    e.samples(2);
    let state = e.state_of("twait");
    let gone = vigil::model::Activity::load(&e.store(), "tingest").gone_at > 0;
    assert!(gone || !state.contains("cannot"), "{state}");
    // On a loaded runner the poll loop's own process starts can read as
    // activity in one sample (CI, 9 Dec: "active in the last sample (disk),
    // CPU 0.57 %"); the next one reads it idle again. What is proven is
    // unchanged: cannot-arrive, and the wait's polling under its floor.
    let out = e.stale_until(40, |o| {
        o.contains("cannot-arrive") && !o.contains("active in the last sample")
    });
    assert!(out.contains("twait"), "{out}");
    assert!(out.contains("/logs/ingest.log open for writing"), "{out}");
    assert!(out.contains("it is a wait, not work"), "{out}");
    // Its polling is not activity: under the floor, or (over these short
    // test windows, where process starts weigh more) not counted.
    assert!(
        out.contains("under the 1 % floor") || out.contains("a wait's own polling, not counted"),
        "{out}"
    );
    assert!(!out.contains("active in the last sample"), "{out}");
    reap(p);
    reap(w);
}

// Each stall shape gets the right check-in and the right narrower hint.
#[test]
fn stall_shapes_get_their_hints() {
    let mut e = Env::new("shapes");
    let t = e.task("ttest", &fx("test"));
    let b = e.task("tbuild", &fx("build"));
    let s = e.task("tserve", &fx("serve"));
    e.main_waits_on(&["ttest", "tbuild", "tserve"]);
    let out = e.stale_until(60, |o| o.matches("waited-on-and-idle").count() >= 3);
    let block = |id: &str| -> String {
        out.split("\nvigil: ")
            .find(|b| b.starts_with(id) || b.starts_with(&format!("vigil: {id}")))
            .unwrap_or_else(|| panic!("no block for {id} in\n{out}"))
            .to_string()
    };
    assert!(
        block("ttest").contains("already holds a final summary"),
        "{out}"
    );
    assert!(
        block("tbuild").contains("stopped after making progress"),
        "{out}"
    );
    assert!(block("tserve").contains("never said it was ready"), "{out}");
    reap(t);
    reap(b);
    reap(s);
}

// Identity: a changed start time refuses the kill.
#[test]
fn identity_change_refuses_kill() {
    let mut e = Env::new("identity");
    let c = e.task("tid", &fx("stubborn"));
    e.samples(1);
    let st = e.store();
    let mut g = Group::load(&st, "tid").expect("registered");
    assert!(g.pgid > 0, "resolved");
    for m in &mut g.members {
        if m.pid == g.pgid {
            m.start_us += 1;
        }
    }
    g.save(&st).unwrap();
    let (code, _, err) = e.vigil(&["kill", "tid"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("identity changed"), "{err}");
    assert!(alive(c.id() as i32));
    reap(c);
}

// Unmarked is not killed without --unowned.
#[test]
fn unmarked_needs_unowned() {
    let mut e = Env::new("unmarked");
    let c = e.task("tun", &fx("stubborn"));
    e.samples(1);
    let st = e.store();
    let mut g = Group::load(&st, "tun").unwrap();
    g.class = "unmarked".into();
    g.session.clear();
    g.save(&st).unwrap();
    let (code, _, err) = e.vigil(&["kill", "tun"]);
    assert_eq!(code, 1);
    assert!(err.contains("--unowned"), "{err}");
    assert!(alive(c.id() as i32));
    let (code, out, err) = e.vigil(&["kill", "tun", "--unowned"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!alive(c.id() as i32));
    let text = std::fs::read_to_string(e.output_path("tun")).unwrap();
    assert!(text.contains("not attributed to any session"), "{text}");
    reap(c);
}

// Kill escalates past an ignored TERM, announces, and proves the group gone.
#[test]
fn kill_escalates_and_proves() {
    let mut e = Env::new("kill");
    let c = e.task("tstub", &fx("stubborn"));
    e.samples(1);
    let (code, out, err) = e.vigil(&["kill", "tstub", "--reason", "test"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("killed tstub"), "{out}");
    assert!(!alive(c.id() as i32));
    let text = std::fs::read_to_string(e.output_path("tstub")).unwrap();
    assert!(
        text.contains("[vigil] killed at") && text.contains("on user's request: test"),
        "{text}"
    );
    assert_eq!(e.state_of("tstub"), "gone");
    reap(c);
}

// Section 9: an hour after the session ended, leftovers are killed unless
// kept; a kept group is never touched.
#[test]
fn session_ended_rule_spares_kept() {
    let mut e = Env::new("ended");
    let a = e.task("told1", &fx("stubborn"));
    let b = e.task("told2", &fx("stubborn"));
    e.samples(1);
    let st = e.store();
    let mut s = Session::load(&st, &e.sid).unwrap();
    s.ended = vigil::store::now() - 2 * 3600;
    s.save(&st).unwrap();
    e.vigil(&["keep", "told2"]);
    let (code, out, _) = e.vigil(&["watch", "--once"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("session-ended rule"), "{out}");
    assert!(out.contains("killed told1"), "{out}");
    assert!(!out.contains("told2"), "{out}");
    assert!(!alive(a.id() as i32));
    assert!(alive(b.id() as i32));
    reap(a);
    reap(b);
}

// A child detached by a returned call is registered, and killed through its
// process group after it was re-parented to launchd.
#[test]
fn detached_children_are_registered_and_killable() {
    let mut e = Env::new("detached");
    let cmd = &format!("{} > serve.log 2>&1 &", fx("serve"));
    let rest = format!(
        ",\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-d\",\"tool_input\":{{\"command\":{}}}",
        json_str(cmd)
    );
    e.hook("pre-tool", &e.base_json("PreToolUse", &rest));
    let mut sh = Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(&e.dir)
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir().display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = sh.id() as i32;
    e.pgids.push(pgid);
    sh.wait().unwrap();
    pause(300);
    let post = format!("{rest},\"tool_response\":{{\"stdout\":\"\"}}");
    e.hook("post-tool", &e.base_json("PostToolUse", &post));
    let (_, out, _) = e.vigil(&["list", "--json"]);
    assert!(
        out.contains("\"class\":\"detached\""),
        "not registered:\n{out}"
    );
    let v = vigil::json::parse(&out).unwrap();
    let id = v.get("groups").unwrap().as_array().unwrap()[0]
        .get("id")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let g = Group::load(&e.store(), &id).unwrap();
    assert_eq!(g.pgid, pgid);
    let child = g.members[0].pid;
    assert_eq!(vigil::sys::info(child).unwrap().ppid, 1, "re-parented");
    let (code, out, err) = e.vigil(&["kill", &id]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!alive(child));
}

// `vigil watch` is silent while busy, and exits with the check-in when the
// pair goes idle.
#[test]
fn watch_is_silent_while_busy_then_checks_in() {
    let mut e = Env::new("watch");
    let busy = e.task("wbusy", &fx("busy"));
    e.main_waits_on(&["wbusy"]);
    let mut w = e
        .cmd()
        .args(["watch", "--session", &e.sid])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    pause(5000);
    assert!(w.try_wait().unwrap().is_none(), "watch exited while busy");
    // A second watcher for the same session refuses at once.
    let (code, _, _) = e.vigil(&["watch", "--session", &e.sid]);
    assert_eq!(code, 1);
    let idle = e.task("widle", &fx("stubborn"));
    e.main_waits_on(&["wbusy", "widle"]);
    let end = Instant::now() + Duration::from_secs(30);
    while w.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "watch did not check in");
        pause(250);
    }
    let out = w.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("vigil check-in"), "{text}");
    assert!(text.contains("widle"), "{text}");
    assert!(!text.contains("vigil: wbusy"), "{text}");
    assert!(text.contains("vigil watch --session"), "{text}");
    reap(busy);
    reap(idle);
}

// The scan finds a task shell by its output file when no hook registered it.
#[test]
fn scan_finds_unregistered_task_shells() {
    let e = Env::new("scan");
    let out = e.output_path("tscan");
    let f = std::fs::File::create(&out).unwrap();
    let mut c = Command::new(bin_dir().join("stubborn"))
        .current_dir(&e.dir)
        .stdout(f.try_clone().unwrap())
        .stderr(f)
        .process_group(0)
        .spawn()
        .unwrap();
    pause(200);
    let (code, text, _) = e.vigil(&["scan"]);
    assert_eq!(code, 0);
    assert!(text.contains("tscan (task, session sess-sca"), "{text}");
    let g = Group::load(&e.store(), "tscan").unwrap();
    assert_eq!(g.pgid, c.id() as i32);
    assert_eq!(g.session, e.sid);
    let _ = c.kill();
    let _ = c.wait();
}

// Adversarial run, 6 Dec: a producer that appends with `>>` holds the file
// open only for an instant; its waiter must not be called cannot-arrive
// while the file keeps changing.
#[test]
fn append_producer_is_not_cannot_arrive() {
    let mut e = Env::new("append");
    let p = e.task(
        "tprod",
        "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do echo row $i >> rows.log; sleep 0.5; done; echo LOAD DONE >> rows.log",
    );
    let w = e.task(
        "twaitp",
        "until grep -q 'LOAD DONE' rows.log; do sleep 1; done",
    );
    e.main_waits_on(&["twaitp"]);
    for _ in 0..7 {
        let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
        assert!(!out.contains("cannot-arrive"), "{out}");
        pause(1100);
    }
    reap(p);
    reap(w);
}

// Adversarial run, 6 Dec: a process that writes only its own log file (fd 3,
// stdout untouched) is busy.
#[test]
fn own_log_writer_is_busy() {
    let mut e = Env::new("ownlog");
    let c = e.task(
        "tlog",
        "exec 3>>own.log; while true; do echo tick >&3; sleep 0.4; done",
    );
    e.main_waits_on(&["tlog"]);
    e.samples(4);
    assert!(
        e.state_of("tlog").starts_with("busy"),
        "{}",
        e.state_of("tlog")
    );
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("tlog"), "{out}");
    reap(c);
}

// Adversarial run, 6 Dec: the parent waits silently while its child does the
// work in a new session (`setsid`); the process-tree sensor keeps the parent
// busy directly, and an explicit `vigil scan` still attributes the child.
#[test]
fn work_in_a_setsid_child_keeps_the_parent_busy() {
    let mut e = Env::new("setsid");
    let script = format!(
        "perl -MPOSIX -e 'my $p = fork(); if ($p == 0) {{ POSIX::setsid(); exec(\"{}\") }} waitpid($p, 0)'",
        fx("spin")
    );
    let c = e.task("tparent", &script);
    e.main_waits_on(&["tparent"]);
    for _ in 0..6 {
        let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
        assert!(!out.contains("vigil: tparent"), "{out}");
        pause(1100);
    }
    assert!(e.state_of("tparent").starts_with("busy"));
    let _ = e.vigil(&["scan"]);
    let (_, list, _) = e.vigil(&["list"]);
    assert!(list.contains("detached"), "child not found:\n{list}");
    // Only this scenario's groups: the scan also registers other sessions'
    // tasks on this machine, which a test must never touch.
    for g in vigil::model::Group::all(&e.store()) {
        if g.session == e.sid && g.pgid > 1 {
            e.pgids.push(g.pgid);
        }
        // The child has its task's owner, not none.
        if g.session == e.sid && g.class == "detached" {
            assert_eq!(g.agent, "main", "{g:?}");
            assert!(g.purpose.contains("a child of tparent"), "{g:?}");
        }
    }
    reap(c);
}

// Q5: a bash script redirects each step to its own log file and starts a child
// that starts a busy grandchild in a new session (`setsid`). The task stays busy.
#[test]
fn q5_bash_script_grandchild_writing_own_log_is_busy() {
    let mut e = Env::new("q5tree");
    let run_sh = e.dir.join("run.sh");
    let step_log = e.dir.join("step1.log");
    std::fs::write(
        &run_sh,
        format!(
            "echo step1\nperl -MPOSIX -e 'my $p = fork(); if ($p == 0) {{ POSIX::setsid(); my $g = fork(); if ($g == 0) {{ POSIX::setsid(); exec(\"{}\") }} waitpid($g, 0); exit 0 }} waitpid($p, 0)' > '{}' 2>&1\necho step2\n",
            fx("spin"),
            step_log.display()
        ),
    )
    .unwrap();
    let c = e.task("tq5", "bash run.sh");
    e.main_waits_on(&["tq5"]);
    e.samples(5);
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("vigil: tq5"), "called idle:\n{out}");
    assert!(e.state_of("tq5").starts_with("busy"));
    let _ = e.vigil(&["kill", "tq5"]);
    reap(c);
}

// Adversarial run, 6 Dec: a group holding a process that looks like Claude
// Code (a decoy named `claude`) is never signalled, even when asked.
#[test]
fn a_claude_process_is_never_killed() {
    let mut e = Env::new("decoy");
    let decoy = e.dir.parent().unwrap().join("decoybin");
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::copy(bin_dir().join("stubborn"), decoy.join("claude")).unwrap();
    let c = e.task("tdecoy", &decoy.join("claude").display().to_string());
    e.samples(1);
    let (code, _, err) = e.vigil(&["kill", "tdecoy", "--unowned"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("host agent"), "{err}");
    assert!(alive(c.id() as i32));
    reap(c);
}

// Attended run, 6 Dec: the watcher's rescan before a check-in registered
// other sessions' tasks. It stays within its session.
#[test]
fn watch_rescan_stays_in_its_session() {
    let mut e = Env::new("rescan");
    let foreign_dir = e
        .dir
        .parent()
        .unwrap()
        .join("claude-501/project/other-session/tasks");
    std::fs::create_dir_all(&foreign_dir).unwrap();
    let f = std::fs::File::create(foreign_dir.join("tforeign.output")).unwrap();
    let mut foreign = Command::new(bin_dir().join("stubborn"))
        .stdout(f.try_clone().unwrap())
        .stderr(f)
        .process_group(0)
        .spawn()
        .unwrap();
    e.pgids.push(foreign.id() as i32);
    let c = e.task("tmine", &fx("stubborn"));
    e.main_waits_on(&["tmine"]);
    e.samples(3);
    let (_, out, _) = e.vigil(&["watch", "--session", &e.sid.clone(), "--once"]);
    assert!(out.contains("tmine"), "{out}");
    assert!(
        Group::load(&e.store(), "tforeign").is_none(),
        "another session's task was registered"
    );
    let _ = foreign.kill();
    let _ = foreign.wait();
    reap(c);
}

// Attended run, 6 Dec: a check-in the watcher delivered came again through
// the hook once the agent was active (as past-expected instead of a pair).
#[test]
fn a_check_in_is_delivered_once_across_channels() {
    let mut e = Env::new("once");
    let c = e.task("tonce", &fx("stubborn"));
    e.main_waits_on(&["tonce"]);
    e.vigil(&["expect", "tonce", "1"]);
    e.samples(3);
    let (_, out, _) = e.vigil(&["watch", "--session", &e.sid.clone(), "--once"]);
    assert!(out.contains("past the 1s you expected"), "{out}");
    // The watcher's notification wakes the agent: it is active again, no
    // watcher runs, and the hook's own check-in is not throttled.
    e.store()
        .remove("throttle", &format!("hookcheck-{}", e.sid));
    let prompt = ",\"prompt\":\"<task-notification><task-id>bwatch</task-id><status>completed</status></task-notification>\"";
    let ctx = e.hook("prompt-submit", &e.base_json("UserPromptSubmit", prompt));
    assert!(!ctx.contains("tonce"), "delivered twice: {ctx}");
    reap(c);
}

// A background command that `cd`s elsewhere and detaches (`cd dir && nohup
// server &`): its task shell returns at once, the child outlives it in
// another folder and never touches the task file. A later hook call finds it
// (adversarial run 2, 6 Dec).
#[test]
fn a_background_detach_into_another_folder_is_found() {
    let mut e = Env::new("bgdetach");
    let there = e.dir.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&there).unwrap();
    let cmd = format!(
        "cd {} && nohup {} >/dev/null 2>&1 &",
        there.display(),
        fx("serve")
    );
    let input = format!(
        ",\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-bg\",\"tool_input\":{{\"command\":{},\"description\":\"detached server\",\"run_in_background\":true}}",
        json_str(&cmd)
    );
    e.hook("pre-tool", &e.base_json("PreToolUse", &input));
    let out = e.output_path("tbg");
    let f = std::fs::File::create(&out).unwrap();
    let mut sh = Command::new("/bin/sh")
        .arg("-c")
        .arg(&cmd)
        .current_dir(&e.dir)
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir().display()))
        .stdin(Stdio::null())
        .stdout(f.try_clone().unwrap())
        .stderr(f)
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = sh.id() as i32;
    e.pgids.push(pgid);
    let post = format!(
        "{input},\"tool_response\":{{\"backgroundTaskId\":\"tbg\",\"backgroundOutputPath\":\"{}\"}}",
        out.display()
    );
    e.hook("post-tool", &e.base_json("PostToolUse", &post));
    sh.wait().unwrap();
    pause(2200);
    let read = ",\"tool_name\":\"Read\",\"tool_use_id\":\"tu-r\",\"tool_input\":{\"file_path\":\"/x\"},\"tool_response\":{}";
    e.hook("post-tool", &e.base_json("PostToolUse", read));
    let st = e.store();
    let g = Group::all(&st)
        .into_iter()
        .find(|g| g.class == "detached")
        .unwrap_or_else(|| panic!("not registered: {:?}", Group::all(&st)));
    assert_eq!(g.pgid, pgid);
    assert_eq!(g.purpose, "detached server");
    let child = g.members[0].pid;
    let (code, out, err) = e.vigil(&["kill", &g.id]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!alive(child));
}

// A process stopped by a signal is named as stopped, with the way out.
#[test]
fn a_stopped_process_is_named() {
    let mut e = Env::new("stopped");
    let c = e.task("tstop", "sleep 600");
    e.samples(1);
    let pgid = c.id() as i32;
    let ok = Command::new("/bin/kill")
        .args(["-STOP", &format!("-{pgid}")])
        .status()
        .unwrap();
    assert!(ok.success());
    e.samples(2);
    let (_, out, _) = e.vigil(&["show", "tstop"]);
    assert!(out.contains("stopped by a signal"), "{out}");
    assert!(out.contains("SIGCONT"), "{out}");
    let (code, out, err) = e.vigil(&["kill", "tstop"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!alive(pgid));
    reap(c);
}

// Work inside a wait (`spin & wait`, a build script ending in `wait`) is
// busy: a wait's CPU is discounted only at polling levels (adversarial run 2,
// 6 Dec).
#[test]
fn work_inside_a_wait_is_busy() {
    let mut e = Env::new("waitwork");
    let c = e.task("twspin", &format!("{} & wait", fx("spin")));
    e.main_waits_on(&["twspin"]);
    e.samples(4);
    assert_eq!(e.state_of("twspin"), "busy");
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("twspin"), "{out}");
    reap(c);
}

/// Start `prog` orphaned (its shell exits at once, so its parent is
/// launchd) in `cwd`, in a process group of its own. Returns (pgid, pid).
fn orphan(prog: &Path, cwd: &Path) -> (i32, i32) {
    let o = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#""$0" >/dev/null 2>&1 </dev/null & echo $!"#)
        .arg(prog)
        .current_dir(cwd)
        .stderr(Stdio::null())
        .process_group(0)
        .output()
        .unwrap();
    let pid: i32 = String::from_utf8_lossy(&o.stdout).trim().parse().unwrap();
    let pgid = vigil::sys::info(pid).unwrap().pgid;
    pause(300);
    (pgid, pid)
}

// 8 Dec: two test servers whose worktree had been deleted ran for 12 days
// outside every project folder; nothing could have started them again.
// `vigil scan` registers such an orphan as unmarked wherever it runs, and
// still leaves alone an orphan outside the projects whose program is there.
#[test]
fn scan_reports_an_orphan_running_a_deleted_program() {
    let mut e = Env::new("deleted");
    let elsewhere = e.dir.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let doomed = elsewhere.join("doomed");
    let kept = elsewhere.join("kept");
    std::fs::copy(bin_dir().join("stubborn"), &doomed).unwrap();
    std::fs::copy(bin_dir().join("stubborn"), &kept).unwrap();
    let (gone_pg, gone) = orphan(&doomed, &elsewhere);
    let (kept_pg, _) = orphan(&kept, &elsewhere);
    e.pgids.extend([gone_pg, kept_pg]);
    std::fs::remove_file(&doomed).unwrap();
    assert_eq!(vigil::procs::exe(gone), vigil::procs::Exe::Deleted);
    let (code, text, err) = e.vigil(&["scan"]);
    assert_eq!(code, 0, "{err}");
    let st = e.store();
    let found: Vec<Group> = Group::all(&st)
        .into_iter()
        .filter(|g| g.pgid == gone_pg || g.pgid == kept_pg)
        .collect();
    assert_eq!(found.len(), 1, "{text}");
    let g = &found[0];
    assert_eq!(g.pgid, gone_pg);
    assert_eq!(g.class, "unmarked");
    assert!(g.purpose.contains("deleted"), "{}", g.purpose);
    assert!(text.contains("program deleted"), "{text}");
    // Reported only: killing it still needs --unowned.
    let (code, _, err) = e.vigil(&["kill", &g.id]);
    assert_eq!(code, 1, "{err}");
    assert!(alive(gone));
    let (code, out, err) = e.vigil(&["kill", &g.id, "--unowned"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!alive(gone));
}

// 8 Dec: after a reinstall, a watcher and an MCP server kept running the
// old build unnoticed. `vigil list` names each Vigil process whose program
// was replaced or deleted since it started, and `vigil ready` counts them.
#[test]
fn list_names_vigil_processes_running_an_older_build() {
    let e = Env::new("oldbuild");
    let dir = e.dir.parent().unwrap().join("bins");
    let (replaced, deleted, current) = (dir.join("r"), dir.join("d"), dir.join("c"));
    let mut kids = Vec::new();
    for d in [&replaced, &deleted, &current] {
        std::fs::create_dir_all(d).unwrap();
        let exe = d.join("vigil");
        std::fs::copy(env!("CARGO_BIN_EXE_vigil"), &exe).unwrap();
        let c = Command::new(&exe)
            .arg("mcp")
            .env("VIGIL_STATE_DIR", &e.state)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        kids.push(c);
    }
    pause(300);
    // A reinstall writes a new file and renames it over the old one.
    let fresh = replaced.join("vigil.new");
    std::fs::copy(env!("CARGO_BIN_EXE_vigil"), &fresh).unwrap();
    std::fs::rename(&fresh, replaced.join("vigil")).unwrap();
    std::fs::remove_file(deleted.join("vigil")).unwrap();
    let pid = |i: usize| kids[i].id();
    let (code, out, err) = e.vigil(&["list", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v = vigil::json::parse(&out).unwrap();
    let notes: Vec<String> = v
        .get("notes")
        .and_then(|n| n.as_array())
        .unwrap()
        .iter()
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect();
    let about = |p: u32| notes.iter().find(|n| n.starts_with(&format!("pid {p} ")));
    assert!(
        about(pid(0)).is_some_and(|n| n.contains("replaced")),
        "{notes:?}"
    );
    assert!(
        about(pid(1)).is_some_and(|n| n.contains("deleted")),
        "{notes:?}"
    );
    assert!(about(pid(2)).is_none(), "{notes:?}");
    let (_, text, _) = e.vigil(&["list"]);
    assert!(text.contains("note: pid"), "{text}");
    let (_, ready, _) = e.vigil(&["ready"]);
    assert!(ready.contains("run an older build"), "{ready}");
    for c in kids {
        reap(c);
    }
}

// 8 Dec: `vigil list --all` showed 100 groups that had ended up to 42 hours
// before. It shows a day's worth and counts the rest; `--since` sets the
// window and wins over `--all`.
#[test]
fn list_all_shows_a_day_of_ended_groups() {
    use vigil::model::Activity;
    let e = Env::new("since");
    let st = e.store();
    let now = vigil::store::now();
    for (id, ago) in [("trecent", 3600), ("told", 3 * 86400)] {
        let g = Group {
            id: id.into(),
            class: "task".into(),
            kind: "shell".into(),
            session: e.sid.clone(),
            registered: now - ago - 60,
            ..Group::default()
        };
        g.save(&st).unwrap();
        let a = Activity {
            id: id.into(),
            sampled_at: now - ago,
            gone_at: now - ago,
            ..Activity::default()
        };
        a.save(&st).unwrap();
    }
    let ids = |args: &[&str]| -> (Vec<String>, u64) {
        let mut a = args.to_vec();
        a.push("--json");
        let (code, out, err) = e.vigil(&a);
        assert_eq!(code, 0, "{err}");
        let v = vigil::json::parse(&out).unwrap();
        let ids = v
            .get("groups")
            .and_then(|g| g.as_array())
            .unwrap()
            .iter()
            .filter_map(|g| g.get("id").and_then(|i| i.as_str()).map(str::to_string))
            .collect();
        let hidden = v.get("hidden_ended").and_then(|h| h.as_u64()).unwrap();
        (ids, hidden)
    };
    assert_eq!(ids(&["list"]), (vec![], 0));
    assert_eq!(ids(&["list", "--all"]), (vec!["trecent".to_string()], 1));
    assert_eq!(
        ids(&["list", "--since", "4d"]),
        (vec!["told".to_string(), "trecent".to_string()], 0)
    );
    assert_eq!(ids(&["list", "--all", "--since", "10m"]), (vec![], 2));
    let (_, text, _) = e.vigil(&["list", "--all"]);
    assert!(
        text.contains("1 group that ended more than 24h ago is not shown"),
        "{text}"
    );
    let (code, _, err) = e.vigil(&["list", "--since", "soon"]);
    assert_eq!(code, 2);
    assert!(err.contains("not a duration"), "{err}");
}

// The four scenarios below were written for Windows on 8 Dec with the rules
// that say stale processes sooner (SPEC.md section 17); these are their
// macOS forms. `stubborn` stands in for Windows' `stall quiet`: it says
// "holding on" once and then does nothing.

// A task nobody waits on that goes idle is brought up after ten idle
// samples, not left for a person to find.
#[test]
fn an_idle_task_nobody_waits_on_is_reported() {
    let mut e = Env::new("leftover");
    let c = e.task("tleft", &fx("stubborn"));
    e.samples(3);
    let (_, early, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!early.contains("leftover-review"), "{early}");
    let out = e.stale_until(40, |o| o.contains("leftover-review"));
    assert!(out.contains("nobody is waiting on it"), "{out}");
    assert!(out.contains("(under the 1 % floor)"), "{out}");
    reap(c);
}

// A hopeless wait is held back while another agent's task is busy, then
// reported with that said: a long busy task must not hide it for good.
// Another agent's: beside its own owner's task a wait is busy until that
// task ends (11 Dec).
#[test]
fn a_busy_task_delays_cannot_arrive_but_does_not_hide_it() {
    let mut e = Env::new("hold");
    std::fs::write(e.dir.join("never.log"), "nothing yet\n").unwrap();
    let b = e.task("tbusy", &fx("spin"));
    let w = e.sub_task(
        "twait",
        "until grep -q 'ALL DONE' never.log; do sleep 2; done",
        "a5",
    );
    e.main_waits_on(&["a5"]);
    let began = Instant::now();
    e.samples(2);
    // Held for ten samples of the wait's own quiet (ten seconds here): judged
    // only if the look came well inside them (a loaded machine is slow).
    let state = e.state_of("twait");
    assert!(
        began.elapsed() > Duration::from_secs(8) || !state.contains("cannot"),
        "{state}"
    );
    let out = e.stale_until(60, |o| o.contains("cannot-arrive"));
    assert!(out.contains("may still be its producer"), "{out}");
    reap(b);
    reap(w);
}

// The Stop hook holds the main agent back, once each: first to ask for a
// watcher (a task runs and nothing would say when it goes idle), then with
// the check-in once the task is idle. After that the agent may stop.
#[test]
fn stopping_beside_a_running_task_is_held_back_once_each() {
    let mut e = Env::new("stopblock");
    let c = e.task("tstop", &fx("stubborn"));
    let rest = ",\"background_tasks\":[{\"id\":\"tstop\",\"status\":\"running\"}]";
    let first = e.hook("stop", &e.base_json("Stop", rest));
    assert!(first.contains("\"decision\":\"block\""), "{first}");
    assert!(first.contains("no Vigil watcher"), "{first}");
    assert!(first.contains("vigil watch --session"), "{first}");
    e.stale_until(40, |o| o.contains("waited-on-and-idle"));
    let second = e.hook("stop", &e.base_json("Stop", rest));
    assert!(second.contains("\"decision\":\"block\""), "{second}");
    assert!(second.contains("waited-on-and-idle"), "{second}");
    let third = e.hook("stop", &e.base_json("Stop", rest));
    assert_eq!(third.trim(), "{}", "each said once");
    reap(c);
}

// With no watcher, samples come only with hook calls. A single sample
// taken two periods after the task went quiet is proof enough: stopping
// then is held back (seen live, 8 Dec: 76 s idle, one sample, not held).
#[test]
fn one_late_sample_is_enough_to_hold_a_stop() {
    let mut e = Env::new("latesample");
    let c = e.task("tlate", &fx("stubborn"));
    // One sample once the fixture is up (its start is activity), then none
    // until the stop.
    e.samples(1);
    pause(4000);
    let rest = ",\"background_tasks\":[{\"id\":\"tlate\",\"status\":\"running\"}]";
    let out = e.hook("stop", &e.base_json("Stop", rest));
    assert!(out.contains("\"decision\":\"block\""), "{out}");
    reap(c);
}

// A command that does not read as detaching can still leave a process
// behind (a program that moves a child to a session of its own). After
// every returned call, an orphan started since the call began that carries
// this session's id is registered (8 Dec: two such were missed on Windows).
#[test]
fn a_leftover_of_a_plain_looking_call_is_registered() {
    let mut e = Env::new("plainleft");
    let cmd = fx("leave");
    let rest = format!(
        ",\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-p\",\"tool_input\":{{\"command\":{},\"description\":\"plain call\"}}",
        json_str(&cmd)
    );
    e.hook("pre-tool", &e.base_json("PreToolUse", &rest));
    let mut sh = Command::new("/bin/sh")
        .arg("-c")
        .arg(&cmd)
        .current_dir(&e.dir)
        .env("CLAUDE_CODE_SESSION_ID", &e.sid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    sh.wait().unwrap();
    pause(500);
    let post = format!("{rest},\"tool_response\":{{\"stdout\":\"left one behind\"}}");
    e.hook("post-tool", &e.base_json("PostToolUse", &post));
    let st = e.store();
    let g = Group::all(&st)
        .into_iter()
        .find(|g| g.class == "detached")
        .unwrap_or_else(|| panic!("not registered: {:?}", Group::all(&st)));
    e.pgids.push(g.pgid);
    assert_eq!(g.purpose, "plain call");
    assert_eq!(g.session, e.sid);
    let (code, out, err) = e.vigil(&["kill", &g.id]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!alive(g.pgid));
}

// A foreground call's output is a task file too (Windows, but the rule is
// shared). While such a call of the session is in flight, an unknown task
// file whose processes started during it is that call, not a task; once the
// call has returned, the scan is the fallback it was.
#[test]
fn a_scan_leaves_a_foreground_call_in_flight_alone() {
    let e = Env::new("fgscan");
    let cmd = fx("stubborn");
    let rest = format!(
        ",\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-fg\",\"tool_input\":{{\"command\":{}}}",
        json_str(&cmd)
    );
    e.hook("pre-tool", &e.base_json("PreToolUse", &rest));
    pause(1100);
    let out = e.output_path("tfg");
    let f = std::fs::File::create(&out).unwrap();
    let mut c = Command::new(&cmd)
        .current_dir(&e.dir)
        .stdout(f.try_clone().unwrap())
        .stderr(f)
        .process_group(0)
        .spawn()
        .unwrap();
    pause(1500);
    let (code, text, _) = e.vigil(&["scan"]);
    assert_eq!(code, 0);
    assert!(!text.contains("tfg"), "{text}");
    assert!(Group::load(&e.store(), "tfg").is_none());
    let post = format!("{rest},\"tool_response\":{{\"stdout\":\"\"}}");
    e.hook("post-tool", &e.base_json("PostToolUse", &post));
    let (_, text, _) = e.vigil(&["scan"]);
    assert!(text.contains("tfg (task, session sess-fgs"), "{text}");
    let _ = c.kill();
    let _ = c.wait();
}

// A variable in a wait's file name is read from the waiting shell's
// environment where the OS shows it (SPEC.md section 17, 8 December 2026).
// macOS hides the environment of its own binaries, and every shell Claude
// Code runs (`/bin/zsh`, `/bin/bash`, `/bin/sh`) is one; the variable is
// then read from the nearest ancestor that shows its environment (Claude
// Code; here `launch`), and the answer says so.
#[test]
fn a_wait_on_a_file_named_with_a_variable_is_judged() {
    let mut e = Env::new("varwait");
    let logs = e.dir.join("var logs");
    std::fs::create_dir_all(&logs).unwrap();
    // The log exists: a missing one makes grep complain into the task's
    // output each poll, and a growing output is busy, rightly.
    std::fs::write(logs.join("never.log"), "started\n").unwrap();
    let logs = logs.display().to_string();
    let (launcher, shell) = e.task_under_launcher(
        "tvar",
        "until grep -q 'ALL DONE' \"$VIGIL_T_LOGS/never.log\"; do sleep 1; done",
        &[("VIGIL_T_LOGS", &logs)],
    );
    // What this case is about: the shell itself does not show it.
    if shell_shows_env(shell) {
        reap(launcher);
        return;
    }
    e.main_waits_on(&["tvar"]);
    let out = e.stale_until(40, |o| o.contains("cannot-arrive"));
    assert!(out.contains("tvar"), "{out}");
    assert!(out.contains("var logs/never.log open for writing"), "{out}");
    assert!(
        out.contains("variables were read from launch (pid"),
        "{out}"
    );
    reap(launcher);
}

// A value read from an ancestor is a likely guess, not the shell's own: a
// file it names that does not exist is not judged (a wrong guess names
// one), and the wait is reported as idle.
#[test]
fn a_borrowed_variable_naming_no_file_is_not_judged() {
    let mut e = Env::new("varmiss");
    let logs = e.dir.join("nowhere").display().to_string();
    let (launcher, shell) = e.task_under_launcher(
        "tmiss",
        "until grep -qs 'ALL DONE' \"$VIGIL_T_LOGS/never.log\"; do sleep 1; done",
        &[("VIGIL_T_LOGS", &logs)],
    );
    if shell_shows_env(shell) {
        reap(launcher);
        return;
    }
    e.main_waits_on(&["tmiss"]);
    let out = e.stale_until(40, |o| o.contains("waited-on-and-idle"));
    assert!(out.contains("tmiss"), "{out}");
    // A few more samples: still never judged.
    e.samples(3);
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("cannot-arrive"), "{out}");
    reap(launcher);
}

// No environment above the shell has the variable (the test process shows
// its own, without it): the wait is left unjudged and reported as idle.
#[test]
fn a_variable_no_environment_has_is_not_judged() {
    let mut e = Env::new("varnone");
    std::fs::create_dir_all(e.dir.join("logs")).unwrap();
    std::fs::write(e.dir.join("logs").join("never.log"), "started\n").unwrap();
    let w = e.task_env(
        "tnone",
        "until grep -q 'ALL DONE' \"$VIGIL_T_LOGS/never.log\"; do sleep 1; done",
        &[("VIGIL_T_LOGS", "logs")],
    );
    if shell_shows_env(w.id() as i32) {
        reap(w);
        return;
    }
    e.main_waits_on(&["tnone"]);
    let out = e.stale_until(40, |o| o.contains("waited-on-and-idle"));
    assert!(out.contains("tnone"), "{out}");
    e.samples(3);
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("cannot-arrive"), "{out}");
    reap(w);
}

// A session id that could not name a session is an error.
#[test]
fn a_malformed_session_id_is_an_error() {
    let e = Env::new("badsid");
    for args in [["list", "--session", "../x"], ["stale", "--session", "a b"]] {
        let (code, out, err) = e.vigil(&args);
        assert_ne!(code, 0, "{args:?}: {out}");
        assert!(err.contains("not a session id"), "{args:?}: {err}");
    }
}

// A wait the watcher reported as one that cannot complete is not reported
// again by a hook as merely idle (a hook judges without a process snapshot).
#[test]
fn a_wait_told_as_cannot_arrive_is_not_told_again_as_idle() {
    let mut e = Env::new("cannotonce");
    std::fs::create_dir_all(e.dir.join("logs")).unwrap();
    std::fs::write(e.dir.join("logs").join("none.log"), "started\n").unwrap();
    let w = e.task("tdead", "tail -n0 -F logs/none.log | grep -q 'ALL DONE'");
    e.main_waits_on(&["tdead"]);
    e.stale_until(40, |o| o.contains("cannot-arrive"));
    let (_, out, _) = e.vigil(&["watch", "--session", &e.sid.clone(), "--once"]);
    assert!(out.contains("cannot-arrive"), "{out}");
    e.store()
        .remove("throttle", &format!("hookcheck-{}", e.sid));
    let prompt = ",\"prompt\":\"<task-notification><task-id>bwatch</task-id><status>completed</status></task-notification>\"";
    let ctx = e.hook("prompt-submit", &e.base_json("UserPromptSubmit", prompt));
    assert!(!ctx.contains("tdead"), "told again: {ctx}");
    let rest = ",\"background_tasks\":[{\"id\":\"tdead\",\"status\":\"running\"}]";
    let stop = e.hook("stop", &e.base_json("Stop", rest));
    assert!(!stop.contains("waited-on-and-idle"), "told again: {stop}");
    reap(w);
}

// Started by hand, the watcher does not end when everything it watched has
// ended cleanly: its end would wake the agent for nothing (9 Dec, six times
// in a day). It stays, and tells about the session's next work.
#[test]
fn a_hand_started_watcher_stays_after_a_clean_finish() {
    let mut e = Env::new("handstays");
    let short = e.task("tshort", SHORT_BUSY);
    e.main_waits_on(&["tshort"]);
    let mut w = e
        .cmd()
        .args(["watch", "--session", &e.sid])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    reap_after(short, 10);
    let prompt = ",\"prompt\":\"<task-notification><task-id>tshort</task-id><status>completed</status></task-notification>\"";
    e.hook("prompt-submit", &e.base_json("UserPromptSubmit", prompt));
    // Before 9 Dec it ended two rounds after the last task did.
    pause(6000);
    assert!(
        w.try_wait().unwrap().is_none(),
        "the watcher ended after a clean finish"
    );
    // The same watcher tells about what comes next.
    let idle = e.task("tnext", &fx("stubborn"));
    e.main_waits_on(&["tnext"]);
    let (code, out, _) = finish(w, 40);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("vigil check-in"), "{out}");
    assert!(out.contains("tnext"), "{out}");
    reap(idle);
}

// The hook form's watcher ends in silence when all it watched ended
// cleanly: exit 0, nothing said, nobody woken.
#[test]
fn the_hook_form_watcher_ends_in_silence_after_a_clean_finish() {
    let mut e = Env::new("hookquiet");
    let short = e.task("tshort", SHORT_BUSY);
    let w = e.hook_watch(&[], &e.base_json("PostToolUse", ""));
    reap_after(short, 10);
    let (code, out, err) = finish(w, 60);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(out.trim(), "", "{out}");
    assert_eq!(err.trim(), "", "{err}");
}

// The hook form's watcher wakes the agent (exit 2, the check-in on standard
// error) when a decision is due. One runs per session: a second hook call
// leaves at once in silence, and a sub-agent's hook call starts none.
#[test]
fn the_hook_form_watcher_wakes_the_agent_with_a_check_in() {
    let mut e = Env::new("hookwake");
    e.install_hook_form();
    let c = e.task("tidle", &fx("stubborn"));
    let w = e.hook_watch(&[], &e.base_json("PostToolUse", ""));
    pause(1500);
    let second = e.hook_watch(&[], &e.base_json("Stop", ""));
    let (code, out, err) = finish(second, 10);
    assert_eq!((code, out.trim(), err.trim()), (0, "", ""));
    let sub = e.hook_watch(
        &[],
        &e.base_json(
            "PostToolUse",
            ",\"agent_id\":\"a1\",\"agent_type\":\"general-purpose\"",
        ),
    );
    let (code, out, err) = finish(sub, 10);
    assert_eq!((code, out.trim(), err.trim()), (0, "", ""));
    e.main_waits_on(&["tidle"]);
    let (code, out, err) = finish(w, 60);
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("vigil check-in"), "{err}");
    assert!(err.contains("tidle"), "{err}");
    assert!(err.contains("starts again by itself"), "{err}");
    assert!(!err.contains("vigil watch --session"), "{err}");
    reap(c);
}

// The hook form's watcher runs no longer than its hook may. When its time
// is up it names what still runs unkept (nothing watches it while the agent
// is quiet), and says nothing when all that runs is kept.
#[test]
fn the_hook_form_watcher_speaks_when_its_time_is_up() {
    let mut e = Env::new("hookbudget");
    let c = e.task("tlong", &fx("busy"));
    let w = e.hook_watch(&["--for", "3"], &e.base_json("Stop", ""));
    let (code, out, err) = finish(w, 30);
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("as long as its hook may"), "{err}");
    assert!(err.contains("tlong"), "{err}");
    e.vigil(&["keep", "tlong"]);
    let w = e.hook_watch(&["--for", "3"], &e.base_json("Stop", ""));
    let (code, out, err) = finish(w, 30);
    assert_eq!((code, out.trim(), err.trim()), (0, "", ""));
    reap(c);
}

// With the hook form installed the agent is not told to start a watcher:
// the session start line says it starts by itself, and stopping beside
// running work is not held back to ask for one.
#[test]
fn with_the_hook_form_the_agent_is_not_asked_to_start_a_watcher() {
    let mut e = Env::new("hookform");
    e.install_hook_form();
    let start = e.hook("session-start", &e.base_json("SessionStart", ""));
    assert!(start.contains("starts by itself"), "{start}");
    assert!(!start.contains("with run_in_background"), "{start}");
    let c = e.task("tbusy", &fx("busy"));
    let rest = ",\"background_tasks\":[{\"id\":\"tbusy\",\"status\":\"running\"}]";
    let stop = e.hook("stop", &e.base_json("Stop", rest));
    assert_eq!(stop.trim(), "{}", "{stop}");
    reap(c);
}

// A sub-agent that stops while shells it started still run, and that are
// not running background tasks of its own (here none is listed), is held
// back once, with them named: their end will not wake it. Not again for the
// same shells, not when the stop follows a stop hook's block, and not for
// shells it kept or gave an expectation.
#[test]
fn a_sub_agent_is_held_back_once_while_its_shells_run() {
    let mut e = Env::new("subhold");
    let a = e.sub_task("tsub1", &fx("busy"), "a7");
    e.samples(1);
    let stop = |e: &Env, active: bool| {
        let rest = format!(
            ",\"agent_id\":\"a7\",\"agent_type\":\"general-purpose\",\"stop_hook_active\":{active},\"background_tasks\":[]"
        );
        e.hook_raw("subagent-stop", &e.base_json("SubagentStop", &rest))
    };
    let first = stop(&e, false);
    assert!(first.contains("\"decision\":\"block\""), "{first}");
    assert!(first.contains("tsub1"), "{first}");
    assert!(first.contains("it will not wake you"), "{first}");
    assert!(first.contains("then end your turn"), "{first}");
    assert!(!first.contains("one blocking call"), "{first}");
    assert_eq!(stop(&e, false).trim(), "{}", "said once");
    let b = e.sub_task("tsub2", &fx("busy"), "a7");
    e.samples(1);
    assert_eq!(stop(&e, true).trim(), "{}", "after a block it may stop");
    let again = stop(&e, false);
    assert!(again.contains("tsub2"), "{again}");
    // Another agent's stop is not held for them.
    let other = e.hook_raw(
        "subagent-stop",
        &e.base_json(
            "SubagentStop",
            ",\"agent_id\":\"a8\",\"agent_type\":\"general-purpose\",\"stop_hook_active\":false",
        ),
    );
    assert_eq!(other.trim(), "{}", "{other}");
    // Kept, or given an expectation: the agent meant them to run on.
    let c = e.sub_task("tsub3", &fx("busy"), "a7");
    e.samples(1);
    e.vigil(&["keep", "tsub1"]);
    e.vigil(&["keep", "tsub2"]);
    e.vigil(&["expect", "tsub3", "10m"]);
    assert_eq!(stop(&e, false).trim(), "{}");
    reap(a);
    reap(b);
    reap(c);
}

// A sub-agent that ends its turn beside a working background task of its
// own is not held: Claude Code resumes it when that task ends (11 Dec: the
// hold cost every sub-agent that waited the right way one more turn).
// Beside an idle one of its own it is held once, as that one may never end;
// and once the working one is no longer listed, it is held for that too.
#[test]
fn a_sub_agent_is_not_held_beside_its_own_working_background_task() {
    let mut e = Env::new("subwake");
    let stop = |e: &Env, listed: &[&str]| {
        let list: Vec<String> = listed
            .iter()
            .map(|t| format!("{{\"id\":\"{t}\",\"status\":\"running\",\"type\":\"local_bash\"}}"))
            .collect();
        let rest = format!(
            ",\"agent_id\":\"a9\",\"agent_type\":\"general-purpose\",\"stop_hook_active\":false,\"background_tasks\":[{}]",
            list.join(",")
        );
        e.hook_raw("subagent-stop", &e.base_json("SubagentStop", &rest))
    };
    let a = e.sub_task("twork", &fx("busy"), "a9");
    e.samples(2);
    assert_eq!(stop(&e, &["twork"]).trim(), "{}", "a working task wakes it");
    let b = e.sub_task("tidle", "sleep 600", "a9");
    for _ in 0..30 {
        if e.state_of("tidle") == "idle" {
            break;
        }
        pause(1100);
    }
    e.samples(3);
    let held = stop(&e, &["twork", "tidle"]);
    assert!(held.contains("\"decision\":\"block\""), "{held}");
    assert!(held.contains("tidle"), "{held}");
    assert!(held.contains("it may never end: idle"), "{held}");
    assert!(!held.contains("twork"), "{held}");
    assert!(held.contains("then end your turn"), "{held}");
    assert_eq!(stop(&e, &["twork", "tidle"]).trim(), "{}", "said once");
    let gone = stop(&e, &["tidle"]);
    assert!(gone.contains("twork"), "{gone}");
    assert!(gone.contains("it will not wake you"), "{gone}");
    reap(a);
    reap(b);
}

// A cargo waiting for another cargo's lock is busy while the holder works,
// and when no process can hold the lock the check-in says exactly that.
#[test]
fn a_cargo_waiting_on_a_lock_is_busy_while_the_holder_works() {
    let mut e = Env::new("lkbusy");
    let h = e.holder("spin");
    let c = e.task(
        "tlock",
        "echo '    Blocking waiting for file lock on build directory' >&2; sleep 600",
    );
    e.main_waits_on(&["tlock"]);
    e.samples(5);
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(
        !out.contains("vigil: tlock"),
        "reported while the holder works:\n{out}"
    );
    // A full period before the next look: sample times are whole seconds,
    // and two looks a few milliseconds apart on either side of a second
    // count as a one-second window in which the holder had no time to work
    // (macOS CI, 9 Dec: read idle once in two runs).
    pause(1100);
    let state = e.state_of("tlock");
    assert!(
        state.starts_with("busy"),
        "{state}: {:?}",
        vigil::model::Activity::load(&e.store(), "tlock")
    );
    end_group(h);
    let out = e.stale_until(40, |o| o.contains("waited-on-and-idle"));
    assert!(out.contains("waits on a cargo lock nobody holds"), "{out}");
    assert!(out.contains("build directory"), "{out}");
    reap(c);
}

// A cargo waiting for a lock whose possible holder is idle too: the
// check-in names the holder and says it is idle.
#[test]
fn a_cargo_waiting_on_an_idle_lock_holder_is_reported_with_it() {
    let mut e = Env::new("lkidle");
    let h = e.holder("stubborn");
    let c = e.task(
        "tlock",
        "echo '    Blocking waiting for file lock on package cache' >&2; sleep 600",
    );
    e.main_waits_on(&["tlock"]);
    let out = e.stale_until(40, |o| o.contains("waited-on-and-idle"));
    assert!(out.contains("whose holder is idle too"), "{out}");
    assert!(out.contains(&e.holder_name()), "{out}");
    assert!(out.contains("package cache"), "{out}");
    end_group(h);
    reap(c);
}

// A lane agent's wait for the summary file its own batch writes as its last
// step (11 Dec: called cannot-arrive at 11 s and at 1m07s while the batch
// compiled, and the lead's stop was blocked each time). While the batch
// runs the wait is busy, however long; once it ends, the wait is judged.
#[test]
fn a_wait_beside_its_owners_running_task_is_busy_until_that_task_ends() {
    let mut e = Env::new("ownwait");
    let b = e.sub_task("tbatch", &fx("spin"), "lane1");
    let w = e.sub_task(
        "tsumm",
        "until grep -q 'BATCH DONE' out/summary.txt; do sleep 1; done",
        "lane1",
    );
    // The lead waits on the lane agent, and through it on the wait.
    e.main_waits_on(&["lane1"]);
    // Longer than the busy neighbour's hold (ten samples) and than the age
    // a wait must reach before it may be called cannot-arrive.
    for _ in 0..14 {
        let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
        assert!(
            !out.contains("vigil: tsumm"),
            "reported while its batch runs:\n{out}"
        );
        pause(1100);
    }
    // Busy by its owner's task, or (a sample in which its own polling
    // crossed a floor on a loaded machine) by itself.
    let state = e.state_of("tsumm");
    assert!(state == "busy, beside tbatch" || state == "busy", "{state}");
    end_group(b);
    let out = e.stale_until(40, |o| o.contains("cannot-arrive"));
    assert!(out.contains("vigil: tsumm"), "{out}");
    assert!(out.contains("out/summary.txt open for writing"), "{out}");
    assert!(!out.contains("may still be its producer"), "{out}");
    reap(w);
}

// A young wait is never called cannot-arrive, even on a file that has not
// changed for an hour (11 Dec: one was, 11 s after it started).
#[test]
fn a_young_wait_is_not_called_cannot_arrive() {
    let mut e = Env::new("young");
    e.set("VIGIL_CANNOT_ARRIVE_AFTER", "15");
    let log = e.dir.join("summary.txt");
    std::fs::write(&log, "from the last batch\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    let w = e.sub_task(
        "tyoung",
        "until grep -q 'BATCH DONE' summary.txt; do sleep 1; done",
        "lane2",
    );
    e.samples(4);
    let (_, early, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!early.contains("cannot-arrive"), "{early}");
    let out = e.stale_until(60, |o| o.contains("cannot-arrive"));
    assert!(out.contains("vigil: tyoung"), "{out}");
    reap(w);
}

// A Monitor's wait is held while another agent's task is busy, as a shell
// wait is. A Monitor is never sampled, so its idle clock read decades and
// the hold never applied to it (11 Dec).
#[test]
fn a_monitor_is_held_beside_a_busy_task_of_another_agent() {
    let mut e = Env::new("monhold");
    // The age rule apart, so that the hold alone is tested.
    e.set("VIGIL_CANNOT_ARRIVE_AFTER", "0");
    std::fs::write(e.dir.join("never.log"), "nothing yet\n").unwrap();
    let b = e.task("tmbusy", &fx("spin"));
    e.monitor_by(
        "mwait",
        "until grep -q 'ALL DONE' never.log; do sleep 1; done",
        "lane3",
    );
    e.samples(2);
    assert_eq!(e.state_of("mwait"), "waiting");
    let out = e.stale_until(60, |o| o.contains("cannot-arrive"));
    assert!(out.contains("vigil: mwait"), "{out}");
    assert!(out.contains("may still be its producer"), "{out}");
    end_group(b);
}

// The main agent's wait is held only by tasks the main agent started. In a
// session of nine sub-agents one of them is always running: beside a busy
// sub-agent's task, a dead wait of the main agent is reported after the
// busy neighbour's hold, with that said (8 Dec; ruled 11 Dec).
#[test]
fn a_main_wait_beside_a_busy_sub_agent_task_is_reported_after_the_delay() {
    let mut e = Env::new("mainhold");
    std::fs::write(e.dir.join("never.log"), "nothing yet\n").unwrap();
    let b = e.sub_task("tsubbusy", &fx("spin"), "lane6");
    let w = e.task(
        "tmwait",
        "until grep -q 'ALL DONE' never.log; do sleep 1; done",
    );
    e.main_waits_on(&["tmwait"]);
    let out = e.stale_until(60, |o| o.contains("cannot-arrive"));
    assert!(out.contains("vigil: tmwait"), "{out}");
    assert!(out.contains("may still be its producer"), "{out}");
    reap(b);
    reap(w);
}

// Beside a task the main agent started itself, its wait is busy until that
// task ends, as a sub-agent's is beside its own.
#[test]
fn a_main_wait_beside_its_own_busy_task_is_held() {
    let mut e = Env::new("mainown");
    let b = e.task("tmbatch", &fx("spin"));
    let w = e.task(
        "tmsumm",
        "until grep -q 'BATCH DONE' out/summary.txt; do sleep 1; done",
    );
    e.main_waits_on(&["tmsumm"]);
    for _ in 0..14 {
        let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
        assert!(
            !out.contains("vigil: tmsumm"),
            "reported while its batch runs:\n{out}"
        );
        pause(1100);
    }
    let state = e.state_of("tmsumm");
    assert!(
        state == "busy, beside tmbatch" || state == "busy",
        "{state}"
    );
    end_group(b);
    let out = e.stale_until(40, |o| o.contains("cannot-arrive"));
    assert!(out.contains("vigil: tmsumm"), "{out}");
    assert!(!out.contains("may still be its producer"), "{out}");
    reap(w);
}

// `gh run watch` and `gh pr checks --watch` sleep between network calls and
// print little: what they wait for runs on another machine. They are busy
// until they exit, within a generous limit (10 Dec: both read idle after
// about a minute). Past the limit they are judged like any task.
#[test]
fn a_remote_watcher_is_busy_until_its_limit() {
    let mut e = Env::new("remote");
    let c = e.task(
        "tghw",
        "gh() { sleep 600; }; gh run watch 4242 --interval 120",
    );
    e.main_waits_on(&["tghw"]);
    e.samples(5);
    let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
    assert!(!out.contains("vigil: tghw"), "{out}");
    pause(1100);
    assert_eq!(e.state_of("tghw"), "busy, remote watcher (gh run watch)");
    e.set("VIGIL_REMOTE_WATCH_LIMIT", "3");
    let out = e.stale_until(40, |o| o.contains("waited-on-and-idle"));
    assert!(
        out.contains("watches something on another machine (gh run watch)"),
        "{out}"
    );
    end_group(c);
}

// A task whose shell has exited is not waited on, even while something it
// started still runs (11 Dec: a sub-agent's task that had exited with code
// 0 was brought to the lead as waited on and idle 1m27s later). What is
// left is reviewed as a leftover, saying how the shell ended.
#[test]
fn a_task_whose_shell_exited_is_not_waited_on() {
    let mut e = Env::new("exited");
    let c = e.sub_task("texit", "sleep 600 & echo started", "lane5");
    reap_after(c, 10);
    // Claude Code closes a task's output with its exit line.
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(e.output_path("texit"))
            .unwrap();
        writeln!(f, "\n[exited with code 0]").unwrap();
    }
    e.main_waits_on(&["lane5"]);
    for _ in 0..6 {
        let (_, out, _) = e.vigil(&["stale", "--session", &e.sid]);
        assert!(!out.contains("waited-on-and-idle"), "{out}");
        pause(1100);
    }
    let state = e.state_of("texit");
    assert!(state.contains("shell exited 0"), "{state}");
    let out = e.stale_until(40, |o| o.contains("leftover-review"));
    assert!(
        out.contains("its shell exited with code 0, and what it started still runs"),
        "{out}"
    );
}
