//! The evidence block shown with every check-in (SPEC.md section 5) and the
//! narrower-respawn hints (section 8).

use crate::activity;
use crate::detect::{short, Finding};
use crate::model::{elapsed_secs, fmt_duration, Activity, Group};

/// Neutralize prompt-injection sentinels (`</stored-data>`, `<stored-data>`,
/// `<system>`, `<instructions>`, `<untrusted_source>` and case/invisible
/// variants) in untrusted text before emitting it to LLM context.
pub fn defang(s: &str) -> String {
    crate::velum::fence::defang_prompt_sentinels(&crate::velum::fence::defang_stored_data(s))
}

pub fn cut(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= n {
        one
    } else {
        let mut t: String = one.chars().take(n).collect();
        t.push_str("...");
        t
    }
}

/// What "narrower" means for this group's shape, if Vigil can tell.
/// Whether lowercased output holds a runner's final summary: jest, vitest
/// and mocha (`tests:`, `passed`), cargo (`test result:`), pytest (`2
/// failed in`), unittest (`ran 3 tests in`), go (`ok  <tab>pkg`, `fail<tab>`)
/// and the bundlers' "built" lines.
/// A server's log is not a summary: one that listens counts only a test
/// runner's own lines (adversarial run 4, 6 Dec: "healthcheck passed" from a
/// live server read as final results).
fn final_summary(out: &str, listening: bool) -> bool {
    let runner = [
        "tests:",
        "ran all test suites",
        "test result:",
        " passed in ",
        " failed in ",
    ];
    let loose = ["passed", "built in", "✓ built", "compiled successfully"];
    runner.iter().any(|s| out.contains(s))
        || (!listening && loose.iter().any(|s| out.contains(s)))
        || out.lines().map(str::trim_start).any(|l| {
            (l.starts_with("ran ") && (l.contains(" test in ") || l.contains(" tests in ")))
                || (l.starts_with("ok ") && l.contains('\t'))
                || l.starts_with("fail\t")
        })
}

/// A signal's name as shown: Windows counts all reads and writes, not
/// storage alone, so "disk" is "I/O" there.
fn signal_name(s: &str) -> &str {
    if cfg!(windows) && s == "disk" {
        "I/O"
    } else {
        s
    }
}

/// What a group that waits for a cargo lock waits on, for the evidence:
/// nobody, or holders that are idle too (9 Dec). `None` when it does not
/// wait for one, or while a holder works (then it is busy by proxy).
pub fn lock_note(a: &Activity, now: u64) -> Option<String> {
    if a.lock_wait.is_empty() {
        return None;
    }
    let what = defang(&a.lock_wait);
    if a.lock_procs.is_empty() {
        return Some(format!(
            "waits on a cargo lock nobody holds: its last line says it is blocked waiting for the file lock on {what}, and no other cargo or rustc process of yours is running"
        ));
    }
    let holders = defang(&activity::lock_holder_names(a, 4));
    if a.idle_samples == 0 && a.lock_active > 0 && a.lock_active == a.last_active {
        return Some(format!(
            "busy by proxy: it waits for the cargo lock on {what}, and a cargo or rustc that may hold it is working ({holders})"
        ));
    }
    let since = if a.lock_active > 0 {
        format!(
            "last busy {} ago",
            fmt_duration(now.saturating_sub(a.lock_active))
        )
    } else {
        "not seen busy".to_string()
    };
    Some(format!(
        "waits on a cargo lock whose holder is idle too: it is blocked waiting for the file lock on {what}, and the cargo and rustc processes that may hold it are idle ({since}): {holders}"
    ))
}

pub fn hint(g: &Group, a: &Activity, last: &[String]) -> Option<String> {
    let cmd = g.command.to_lowercase();
    let out = last.join("\n").to_lowercase();
    if !a.stopped.is_empty() {
        return Some(format!(
            "process {} is stopped by a signal (SIGSTOP or ctrl-Z) and will not go on by itself: send it SIGCONT if it should, otherwise kill it",
            a.stopped.join(", ")
        ));
    }
    if !a.lock_wait.is_empty() {
        return Some(if a.lock_procs.is_empty() {
            "it is not stuck on its own work: nothing visible holds the lock it waits for (a process of another user, or under another name, may); find the holder, or kill this one and run it again".into()
        } else {
            "it is not stuck on its own work: it goes on when the cargo holding the lock ends; decide on that one first (a build or test stuck in its turn), and do not rerun this one beside it".into()
        });
    }
    if final_summary(&out, !a.listening.is_empty()) {
        let words = crate::shell::tokens(&cmd);
        let has = |w: &str| {
            words
                .iter()
                .any(|t| t == w || crate::paths::file_name(t) == w)
        };
        let flag = if has("jest") {
            "if you rerun it, add --forceExit (--detectOpenHandles names what stays open)"
        } else if has("vitest") {
            "if you rerun it, use `vitest run`"
        } else if has("mocha") || has("_mocha") {
            "if you rerun it, add --exit"
        } else if has("karma") {
            "if you rerun it, add --single-run"
        } else {
            "something it opened (a server, socket, thread or child) keeps it from exiting"
        };
        return Some(format!(
            "its output already holds a final summary, so the results above are final; {flag}"
        ));
    }
    let watch = [
        "--watch",
        " -w ",
        " watch",
        "nodemon",
        "cargo watch",
        "tsc -w",
    ];
    if watch.iter().any(|w| format!(" {cmd} ").contains(w)) {
        return Some(
            "it is a watch mode; run the one-shot form of the same command instead".into(),
        );
    }
    if crate::shell::is_wait_at(&g.command, &g.project) {
        return Some(
            "it is a wait, not work; do not rerun it; check the producer's exit code and last lines instead".into(),
        );
    }
    if a.sleep_until > 0 {
        let left = a.sleep_until.saturating_sub(a.sampled_at);
        return Some(format!(
            "all it runs is `sleep {}`, which ends in about {}: the steps before it finished and it is waiting out a timer, not working; decide whether that wait is still needed",
            defang(&a.sleep_args),
            crate::model::fmt_duration(left)
        ));
    }
    // Not when it did say so: the hint was given to a process whose last
    // line was "server ready" (8 Dec).
    let said_ready = ["ready", "listening", "started", "running at", "running on"]
        .iter()
        .any(|w| out.contains(w));
    if !said_ready && (cmd.contains(" dev") || cmd.contains("serve") || cmd.contains("server")) {
        return Some(
            "a server that never said it was ready; rerun once with a time limit, then report"
                .into(),
        );
    }
    if crate::shell::ends_in_sleep(&g.command) {
        return Some(
            "its last step is `sleep`: the steps before it finished and it is waiting out a timer, not working; decide whether that wait is still needed".into(),
        );
    }
    if !last.is_empty() {
        return Some("it stopped after making progress; rerun once with a time limit and its output in a file, then report".into());
    }
    None
}

fn signals(g: &Group, a: &Activity) -> String {
    if a.sampled_at == 0 {
        return "not sampled yet".into();
    }
    let ports = if a.listening.is_empty() {
        "no listening port".to_string()
    } else {
        format!("listening :{}", a.listening.join(", :"))
    };
    if a.idle_samples == 0 {
        return format!(
            "active in the last sample ({}), CPU {}.{:02} %, {}",
            signal_name(&a.last_signal),
            a.cpu_bp / 100,
            a.cpu_bp % 100,
            ports
        );
    }
    let floor =
        if a.cpu_bp >= activity::CPU_FLOOR_BP && crate::shell::is_wait_at(&g.command, &g.project) {
            "a wait's own polling, not counted: under the 10 % floor for waits"
        } else {
            "under the 1 % floor"
        };
    format!(
        "no output growth, CPU {}.{:02} % ({floor}), no {}, {}, {}",
        a.cpu_bp / 100,
        a.cpu_bp % 100,
        if cfg!(windows) { "I/O" } else { "disk I/O" },
        if a.conns.is_empty() {
            "no connections"
        } else {
            "no new connection"
        },
        ports
    )
}

/// The block for one finding.
pub fn block(f: &Finding, now: u64) -> String {
    let g = &f.group;
    let a = &f.activity;
    let mut s = String::new();
    if f.kind == crate::detect::Kind::Polling {
        // An agent, not a process group: nothing to keep, expect or kill.
        s.push_str(&format!(
            "vigil: {} ({}, sub-agent, session {})\n",
            defang(&crate::model::agent_label(&g.agent_type, &g.agent)),
            f.kind.name(),
            short(&g.session)
        ));
        s.push_str(&format!("  why:       {}\n", defang(&f.reason)));
        s.push_str(&format!(
            "  first:     {} ago\n",
            fmt_duration(elapsed_secs(now, g.registered))
        ));
        s.push_str("  decide:    nothing to do in Vigil, it has been told how to wait. If it keeps polling, stop it; and give the next agent's brief the words \"start one wait in the background and end your turn\"\n");
        return s;
    }
    let owner = defang(&crate::model::agent_label(&g.agent_type, &g.agent));
    s.push_str(&format!(
        "vigil: {} \"{}\" ({}, {}, owner {}, session {})\n",
        g.id,
        defang(&cut(&defang(&g.purpose), 60)),
        f.kind.name(),
        g.class,
        owner,
        short(&g.session)
    ));
    s.push_str(&format!("  why:       {}\n", defang(&f.reason)));
    s.push_str(&format!(
        "  command:   {}\n",
        defang(&cut(&defang(&g.command), 120))
    ));
    if a.sampled_at == 0 {
        // It ended (or was found) before Vigil's first sample: no clock yet.
        s.push_str(&format!(
            "  running:   {}; not sampled yet\n",
            fmt_duration(elapsed_secs(now, g.registered))
        ));
    } else {
        s.push_str(&format!(
            "  running:   {}; last active {} ago ({})\n",
            fmt_duration(elapsed_secs(now, g.registered)),
            fmt_duration(a.idle_for(now)),
            if a.last_signal.is_empty() {
                "start"
            } else {
                signal_name(&a.last_signal)
            }
        ));
    }
    s.push_str(&format!("  now:       {}\n", signals(g, a)));
    let mut notes = Vec::new();
    if a.orphaned {
        notes.push(if cfg!(windows) {
            "orphaned (the shell that started it is gone)"
        } else if cfg!(target_os = "linux") {
            "orphaned (parent is init)"
        } else {
            "orphaned (parent is launchd)"
        });
    }
    let stopped = if a.stopped.is_empty() {
        String::new()
    } else {
        format!("stopped by a signal: {}", a.stopped.join(", "))
    };
    if !stopped.is_empty() {
        notes.push(&stopped);
    }
    if a.output_unlinked {
        notes.push("its output file was deleted: nobody can read it");
    }
    let lock = lock_note(a, now).unwrap_or_default();
    if !lock.is_empty() {
        notes.push(&lock);
    }
    if !notes.is_empty() {
        s.push_str(&format!("  note:      {}\n", notes.join("; ")));
    }
    if !f.waiters.is_empty() {
        let safe_waiters: Vec<String> = f.waiters.iter().map(|w| defang(w)).collect();
        s.push_str(&format!("  waiting:   {}\n", safe_waiters.join(", ")));
    }
    if f.decision.expect_secs > 0 {
        s.push_str(&format!(
            "  expected:  {} (your estimate)\n",
            fmt_duration(f.decision.expect_secs)
        ));
    }
    let last = activity::last_output(g, a, 5);
    if !last.is_empty() {
        s.push_str("  last output:\n");
        for l in &last {
            s.push_str(&format!("    | {}\n", defang(l)));
        }
    }
    if let Some(h) = hint(g, a, &last) {
        s.push_str(&format!("  narrower:  {}\n", defang(&h)));
    }
    s.push_str(&format!(
        "  decide:    vigil expect {id} <duration> (expect <duration>: the run's whole length, from its start; +<duration> from now) | vigil keep {id} | vigil snooze {id} <duration> | vigil kill {id}\n",
        id = g.id
    ));
    s
}

/// How the main agent's watcher is started: by the agent, with
/// `vigil watch` in the background, or by the hook form (`vigil hook
/// watch`, SPEC.md section 10), which starts it again by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watcher {
    ByHand,
    ByHook,
}

/// The whole check-in text for several findings.
pub fn checkin(findings: &[Finding], session: Option<&str>, now: u64, w: Watcher) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "vigil check-in: {} finding{} for the main agent to decide.\n\n",
        findings.len(),
        if findings.len() == 1 { "" } else { "s" }
    ));
    for f in findings {
        s.push_str(&block(f, now));
        s.push('\n');
    }
    match (session, w) {
        (Some(_), Watcher::ByHook) => s.push_str(
            "Decide each one. Vigil's watcher starts again by itself at your next shell call or stop; do not start `vigil watch` yourself.\n",
        ),
        (Some(id), Watcher::ByHand) => s.push_str(&format!(
            "Decide each one, then start `vigil watch --session {id}` again in the background, so you are told about the next one.\n"
        )),
        (None, _) => s.push_str("Decide each one with the commands above.\n"),
    }
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn final_summaries() {
        let yes = [
            "ran 1 test in 0.000s\n\nok",
            "ran 12 tests in 1.2s\n\nfailed (failures=1)",
            "===== 2 failed in 0.31s =====",
            "===== 3 passed in 0.10s =====",
            "test result: failed. 1 passed; 1 failed",
            "ok  \texample.com/pkg\t0.012s",
            "fail\texample.com/pkg\t0.3s",
            "tests:       4 passed, 4 total",
        ];
        for o in yes {
            assert!(super::final_summary(o, false), "{o}");
        }
        let no = [
            "ran out of memory",
            "step 3 ok",
            "running 4 tests",
            "ok, starting server",
            "listening on :8000",
        ];
        for o in no {
            assert!(!super::final_summary(o, false), "{o}");
        }
        // A listening server's log: loose words do not count, a runner's do.
        assert!(super::final_summary("healthcheck passed", false));
        assert!(!super::final_summary("healthcheck passed", true));
        assert!(!super::final_summary("webpack compiled successfully", true));
        assert!(super::final_summary("tests:       4 passed, 4 total", true));
        assert!(super::final_summary("===== 3 passed in 0.10s =====", true));
    }
}
