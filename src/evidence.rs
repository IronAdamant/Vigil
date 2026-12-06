//! The evidence block shown with every check-in (SPEC.md section 5) and the
//! narrower-respawn hints (section 8).

use crate::activity;
use crate::detect::{short, Finding};
use crate::model::{fmt_duration, Activity, Group};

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
pub fn hint(g: &Group, last: &[String]) -> Option<String> {
    let cmd = g.command.to_lowercase();
    let out = last.join("\n").to_lowercase();
    let summary = [
        "tests:",
        "ran all test suites",
        "test result: ok",
        "passed",
        "built in",
        "✓ built",
        "compiled successfully",
    ];
    if summary.iter().any(|s| out.contains(s)) {
        return Some(
            "its output already holds a final summary, so the results above are final; if you rerun it, add the runner's exit flag (--forceExit, --watch=false, `vitest run`)".into(),
        );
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
    if crate::shell::is_wait(&g.command) {
        return Some(
            "it is a wait, not work; do not rerun it; check the producer's exit code and last lines instead".into(),
        );
    }
    if cmd.contains(" dev") || cmd.contains("serve") || cmd.contains("server") {
        return Some(
            "a server that never said it was ready; rerun once with a time limit, then report"
                .into(),
        );
    }
    if !last.is_empty() {
        return Some("it stopped after making progress; rerun once with a time limit and its output in a file, then report".into());
    }
    None
}

fn signals(g: &Group, a: &Activity) -> String {
    let ports = if a.listening.is_empty() {
        "no listening port".to_string()
    } else {
        format!("listening :{}", a.listening.join(", :"))
    };
    if a.idle_samples == 0 {
        return format!(
            "active in the last sample ({}), CPU {}.{:02} %, {}",
            a.last_signal,
            a.cpu_bp / 100,
            a.cpu_bp % 100,
            ports
        );
    }
    let floor = if a.cpu_bp >= activity::CPU_FLOOR_BP && crate::shell::is_wait(&g.command) {
        "a wait's own polling, not counted"
    } else {
        "under the 1 % floor"
    };
    format!(
        "no output growth, CPU {}.{:02} % ({floor}), no disk I/O, {}, {}",
        a.cpu_bp / 100,
        a.cpu_bp % 100,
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
    let owner = if g.agent.is_empty() {
        "unknown".to_string()
    } else if g.agent == "main" {
        "main".to_string()
    } else {
        format!("{} {}", g.agent_type, g.agent)
    };
    s.push_str(&format!(
        "vigil: {} \"{}\" ({}, {}, owner {}, session {})\n",
        g.id,
        cut(&g.purpose, 60),
        f.kind.name(),
        g.class,
        owner,
        short(&g.session)
    ));
    s.push_str(&format!("  why:       {}\n", f.reason));
    s.push_str(&format!("  command:   {}\n", cut(&g.command, 120)));
    s.push_str(&format!(
        "  running:   {}; last active {} ago ({})\n",
        fmt_duration(now.saturating_sub(g.registered.min(now))),
        fmt_duration(a.idle_for(now)),
        if a.last_signal.is_empty() {
            "start"
        } else {
            &a.last_signal
        }
    ));
    s.push_str(&format!("  now:       {}\n", signals(g, a)));
    let mut notes = Vec::new();
    if a.orphaned {
        notes.push("orphaned (parent is launchd)");
    }
    if a.output_unlinked {
        notes.push("its output file was deleted: nobody can read it");
    }
    if !notes.is_empty() {
        s.push_str(&format!("  note:      {}\n", notes.join("; ")));
    }
    if !f.waiters.is_empty() {
        s.push_str(&format!("  waiting:   {}\n", f.waiters.join(", ")));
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
            s.push_str(&format!("    | {l}\n"));
        }
    }
    if let Some(h) = hint(g, &last) {
        s.push_str(&format!("  narrower:  {h}\n"));
    }
    s.push_str(&format!(
        "  decide:    vigil expect {id} <duration> | vigil keep {id} | vigil snooze {id} <duration> | vigil kill {id}\n",
        id = g.id
    ));
    s
}

/// The whole check-in text for several findings.
pub fn checkin(findings: &[Finding], session: Option<&str>, now: u64) -> String {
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
    match session {
        Some(id) => s.push_str(&format!(
            "Decide each one, then start `vigil watch --session {id}` again with run_in_background, so you are told about the next one.\n"
        )),
        None => s.push_str("Decide each one with the commands above.\n"),
    }
    s
}
