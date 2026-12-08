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
            .current_dir(&self.dir);
        c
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

    /// `task`, with variables in the task's environment.
    fn task_env(&mut self, task: &str, script: &str, env: &[(&str, &str)]) -> Child {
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
        self.registered(task, script);
        child
    }

    /// The PostToolUse hook of a background Bash call that started
    /// `script` as `task`.
    fn registered(&self, task: &str, script: &str) {
        let out = self.output_path(task);
        let rest = format!(
            ",\"tool_name\":\"Bash\",\"tool_use_id\":\"tu-{task}\",\"tool_input\":{{\"command\":{},\"description\":\"{task} fixture\",\"run_in_background\":true}},\"tool_response\":{{\"backgroundTaskId\":\"{task}\",\"backgroundOutputPath\":\"{}\"}}",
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
        for g in &self.pgids {
            let _ = vigil::sys::signal_group(*g, vigil::sys::SIGKILL);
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
    e.samples(3);
    assert!(!e.state_of("twait").contains("cannot"));
    let out = e.stale_until(40, |o| o.contains("cannot-arrive"));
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
// work in a new session (`setsid`); the parent is busy by proxy once the
// scan has found the child through the shared output file.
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
    assert!(err.contains("Claude Code"), "{err}");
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

// A hopeless wait is held back while another task is busy, then reported
// with that said: a long busy task must not hide it for good.
#[test]
fn a_busy_task_delays_cannot_arrive_but_does_not_hide_it() {
    let mut e = Env::new("hold");
    std::fs::write(e.dir.join("never.log"), "nothing yet\n").unwrap();
    let b = e.task("tbusy", &fx("spin"));
    let w = e.task(
        "twait",
        "until grep -q 'ALL DONE' never.log; do sleep 2; done",
    );
    e.main_waits_on(&["twait"]);
    e.samples(4);
    assert!(!e.state_of("twait").contains("cannot"));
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
